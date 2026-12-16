//! Compares the chunk codec of exchanges with Arrow IPC (`docs/DISTRIBUTED.md` §5.4): bytes on the wire, encode and
//! decode speed on one thread, with and without LZ4; then what each gives through links of 1, 10, 25 and 100 Gbit.
//!
//! ```text
//! cargo run --release -p pintaildb-server --example chunk_codec -- [rows]
//! ```
//!
//! Arrow's side counts the conversion of chunks to record batches and back, as an exchange over Arrow IPC would pay it.

use pintaildb::arrow::datatypes::SchemaRef;
use pintaildb::{DataChunk, Database, LogicalType, Result, chunk_batch};
use pintaildb_common::vector::codec::{Compression, FrameWriter, decode_frame};
use pintaildb_core::execution::exchange::compression::{SAMPLE_BYTES, gigabits};
use pintaildb_core::execution::exchange::{CompressionChoice, StreamCompression};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Frames of about this many bytes, the top of §5.1's range.
const FRAME_BYTES: usize = 1 << 20;
const ROUNDS: usize = 5;

/// A table shaped like TPC-H's lineitem: keys, decimals, dates, short codes and comments.
const TABLE: &str = "CREATE TABLE t AS SELECT
    i AS orderkey,
    (i * 7919) % 200000 AS partkey,
    (i % 7) + 1 AS linenumber,
    ((i % 50) + 1)::DECIMAL(15, 2) AS quantity,
    ((i * 37) % 10000000 / 100)::DECIMAL(15, 2) AS price,
    DATE '1992-01-01' + (i % 2500)::INTEGER AS shipdate,
    ['A', 'N', 'R'][i % 3 + 1] AS returnflag,
    ['DELIVER IN PERSON', 'COLLECT COD', 'NONE', 'TAKE BACK RETURN'][i % 4 + 1] AS instruct,
    CASE WHEN i % 11 = 0 THEN NULL ELSE 'note ' || md5(i::VARCHAR)[1:(i % 30) + 5] END AS comment
FROM range(ROWS) r(i)";

/// Best of [`ROUNDS`].
fn best(mut run: impl FnMut()) -> Duration {
    (0..ROUNDS)
        .map(|_| {
            let started = Instant::now();
            run();
            started.elapsed()
        })
        .min()
        .expect("rounds")
}

fn encode(chunks: &[DataChunk], compression: Compression) -> Vec<Vec<u8>> {
    let mut writer = FrameWriter::new(compression);
    let mut frames = Vec::new();
    for chunk in chunks {
        writer.append(chunk).expect("encodes");
        if writer.len() >= FRAME_BYTES {
            frames.push(writer.finish().expect("encodes").bytes);
        }
    }
    if !writer.is_empty() {
        frames.push(writer.finish().expect("encodes").bytes);
    }
    frames
}

fn arrow_encode(chunks: &[DataChunk], schema: &SchemaRef, types: &[LogicalType], lz4: bool) -> Vec<u8> {
    let mut options = arrow_ipc::writer::IpcWriteOptions::default();
    if lz4 {
        options = options
            .try_with_compression(Some(arrow_ipc::CompressionType::LZ4_FRAME))
            .expect("LZ4");
    }
    let mut bytes = Vec::new();
    let mut writer =
        arrow_ipc::writer::StreamWriter::try_new_with_options(&mut bytes, schema, options).expect("a writer");
    for chunk in chunks {
        let batch = chunk_batch(&mut chunk.clone(), schema, types).expect("converts");
        writer.write(&batch).expect("writes");
    }
    writer.finish().expect("finishes");
    drop(writer);
    bytes
}

fn arrow_decode(bytes: &[u8]) -> usize {
    let reader = arrow_ipc::reader::StreamReader::try_new(bytes, None).expect("a reader");
    let mut rows = 0;
    for batch in reader {
        for chunk in pintaildb::arrow_chunks(&batch.expect("reads")).expect("converts") {
            rows += chunk.len();
            black_box(chunk);
        }
    }
    rows
}

struct Measured {
    name: &'static str,
    wire: usize,
    encode: Duration,
    decode: Duration,
}

fn main() -> Result<()> {
    let rows: u64 = std::env::args()
        .nth(1)
        .and_then(|r| r.parse().ok())
        .unwrap_or(2_000_000);
    let db = Database::open_in_memory()?;
    let mut con = db.connect()?;
    con.query(&TABLE.replace("ROWS", &rows.to_string()))?;
    let result = con.query("SELECT * FROM t")?;
    let types = result.types.clone();
    let chunks: Vec<DataChunk> = result
        .collection
        .chunks()
        .map(|chunk| chunk.map(|c| c.into_owned()))
        .collect::<Result<_>>()?;
    let schema: SchemaRef = Arc::new(pintaildb::arrow_schema(&result));

    let mut measured = Vec::new();
    for (name, compression) in [("codec", Compression::None), ("codec + LZ4", Compression::Lz4)] {
        let frames = encode(&chunks, compression);
        let encode_time = best(|| {
            black_box(encode(&chunks, compression));
        });
        let decode_time = best(|| {
            for frame in &frames {
                black_box(decode_frame(frame, &types).expect("decodes"));
            }
        });
        let decoded: usize = frames
            .iter()
            .map(|f| {
                decode_frame(f, &types)
                    .expect("decodes")
                    .iter()
                    .map(DataChunk::len)
                    .sum::<usize>()
            })
            .sum();
        assert_eq!(decoded as u64, rows);
        measured.push(Measured {
            name,
            wire: frames.iter().map(Vec::len).sum(),
            encode: encode_time,
            decode: decode_time,
        });
    }
    for (name, lz4) in [("Arrow IPC", false), ("Arrow IPC + LZ4", true)] {
        let bytes = arrow_encode(&chunks, &schema, &types, lz4);
        let encode_time = best(|| {
            black_box(arrow_encode(&chunks, &schema, &types, lz4));
        });
        let decode_time = best(|| {
            black_box(arrow_decode(&bytes));
        });
        assert_eq!(arrow_decode(&bytes) as u64, rows);
        measured.push(Measured {
            name,
            wire: bytes.len(),
            encode: encode_time,
            decode: decode_time,
        });
    }

    // the data's size: what the codec sends without compression
    let data = measured[0].wire as f64;
    println!(
        "{rows} rows of {} columns, {:.1} MB as the codec sends them; one thread, best of {ROUNDS}",
        types.len(),
        data / 1e6
    );
    println!(
        "{:<17} {:>9} {:>7} {:>13} {:>13}",
        "", "wire MB", "ratio", "encode GB/s", "decode GB/s"
    );
    for m in &measured {
        println!(
            "{:<17} {:>9.1} {:>7.2} {:>13.2} {:>13.2}",
            m.name,
            m.wire as f64 / 1e6,
            data / m.wire as f64,
            data / m.encode.as_secs_f64() / 1e9,
            data / m.decode.as_secs_f64() / 1e9
        );
    }

    // one stream with a core at each end: its data moves at the slowest of encoding, the link (carrying the bytes on
    // the wire), and decoding
    println!("\ndata GB/s of one stream, one core encoding and one decoding");
    print!("{:<17}", "");
    let links = [1.0, 10.0, 25.0, 100.0];
    for gbit in links {
        print!(" {:>9}", format!("{gbit} Gbit"));
    }
    println!();
    for m in &measured {
        print!("{:<17}", m.name);
        for gbit in links {
            let link = gbit * 1e9 / 8.0 * (data / m.wire as f64);
            let rate = (data / m.encode.as_secs_f64())
                .min(data / m.decode.as_secs_f64())
                .min(link);
            print!(" {:>9.2}", rate / 1e9);
        }
        println!();
    }

    // a stream that chooses for itself, frame by frame, from what it measures (`StreamCompression::Adaptive`)
    print!("{:<17}", "codec, chosen");
    let mut chosen = Vec::new();
    for gbit in links {
        let encode_time = best(|| {
            black_box(encode_choosing(&chunks, gigabits(gbit)));
        });
        let (frames, lz4_frames) = encode_choosing(&chunks, gigabits(gbit));
        let decode_time = best(|| {
            for frame in &frames {
                black_box(decode_frame(frame, &types).expect("decodes"));
            }
        });
        let wire: usize = frames.iter().map(Vec::len).sum();
        let link = gbit * 1e9 / 8.0 * (data / wire as f64);
        let rate = (data / encode_time.as_secs_f64())
            .min(data / decode_time.as_secs_f64())
            .min(link);
        print!(" {:>9.2}", rate / 1e9);
        chosen.push(format!("{lz4_frames}/{}", frames.len()));
    }
    println!();
    print!("{:<17}", "  frames as LZ4");
    for c in chosen {
        print!(" {c:>9}");
    }
    println!();
    Ok(())
}

/// [`encode`], with each frame compressed or not as a stream over a link of `link` bytes per second chooses; also how
/// many went compressed.
fn encode_choosing(chunks: &[DataChunk], link: u64) -> (Vec<Vec<u8>>, usize) {
    let mut choice = CompressionChoice::new(StreamCompression::Adaptive {
        link_bytes_per_second: link,
    });
    let mut writer = FrameWriter::new(Compression::None);
    let mut frames = Vec::new();
    let mut lz4 = 0;
    // as the exchange sink does (`operators.rs`)
    let mut send = |writer: &mut FrameWriter, frames: &mut Vec<Vec<u8>>| {
        if choice.needs_sample() {
            let (plain, stored, elapsed) = writer.measure_lz4(SAMPLE_BYTES);
            choice.measure(plain, stored, elapsed);
        }
        let compression = choice.next();
        let plain = writer.len();
        writer.set_compression(compression);
        let started = Instant::now();
        let frame = writer.finish().expect("encodes");
        if compression == Compression::Lz4 {
            choice.measure(plain, frame.bytes.len(), started.elapsed());
        }
        choice.sent(compression);
        lz4 += usize::from(compression == Compression::Lz4);
        frames.push(frame.bytes);
    };
    for chunk in chunks {
        writer.append(chunk).expect("encodes");
        if writer.len() >= FRAME_BYTES {
            send(&mut writer, &mut frames);
        }
    }
    if !writer.is_empty() {
        send(&mut writer, &mut frames);
    }
    (frames, lz4)
}
