//! Ported from cpp-baseline/src/common/gzip_file_system.cpp and cpp-baseline/third_party/miniz/miniz_wrapper.hpp
//! @ rust-port-baseline, and from cpp-baseline/src/common/gzip/gzip_stream.cpp @ b7012bb2ec9 (C++ main)
//!
//! The gzip the C++ baseline writes: a COPY to a `.gz` file (`MiniZStreamWrapper`, later `GZipStreamWrapper`)
//! and a GZIP Parquet page (`MiniZStream::Compress`, later `GZipStream::Compress`). At `rust-port-baseline` both
//! deflate with miniz at its default level, so the bytes are miniz's: miniz_oxide, its port, with the one place
//! it differs put back (see [`stored_if_expanded`]). C++ main replaced miniz with its own encoder (PR 29654),
//! ported as [`DeflateCompressor`]; [`DEFAULT_DEFLATER`] picks which one writes.

use miniz_oxide::deflate::core::{
    CompressorOxide, TDEFLFlush, TDEFLStatus, compress as deflate, create_comp_flags_from_zip_params,
};
use pintaildb_common::gzip::DeflateCompressor;
use std::io::{self, Write};

/// The DEFLATE encoder of a gzip stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deflater {
    /// miniz at level 6, as the C++ baseline at `rust-port-baseline` (`d4eea3f208d`) writes.
    Miniz,
    /// The C++ baseline's own encoder at level 6, from C++ main `b1464baa23c` (PR 29654) on.
    InHouse,
}

/// The encoder that writes gzip files and pages. Miniz while `rust-port-baseline` is older than PR 29654:
/// switch to [`Deflater::InHouse`] when the marker moves past it (`test/sql/copy/copy_blob.test` then expects
/// 23 bytes for `'foo'` in place of 26).
pub const DEFAULT_DEFLATER: Deflater = Deflater::Miniz;

/// `MiniZStream::InitializeGZIPHeader` / `GZipStream::InitializeGZIPHeader`: no name, no time, the OS
/// unknown.
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];

/// The input of a block that miniz_oxide never sends as stored, which miniz does.
const OXIDE_STORED_MIN: u64 = 33;

/// The level of the gzip the C++ baseline writes (`MZ_DEFAULT_LEVEL`, `GZIP_DEFAULT_LEVEL`).
const LEVEL: i32 = 6;

/// `mz_deflateInit2(MZ_DEFAULT_LEVEL, MZ_DEFLATED, -MZ_DEFAULT_WINDOW_BITS, 1, 0)`: a raw deflate stream at
/// level 6.
fn compressor() -> Box<CompressorOxide> {
    Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(LEVEL, -15, 0)))
}

/// The encoder of a [`GzipWriter`] and its state.
enum Engine {
    Miniz {
        compressor: Box<CompressorOxide>,
        out: Vec<u8>,
        /// The input of the stream while it is short enough to be one stored block, to send it as one.
        head: Vec<u8>,
    },
    InHouse(Box<DeflateCompressor>),
}

/// A gzip file written to `inner`: the header at once, the deflated bytes as the encoder gives them out, and
/// the CRC and size at [`GzipWriter::finish`].
pub struct GzipWriter<W: Write> {
    inner: W,
    engine: Engine,
    crc: flate2::Crc,
    /// The bytes written so far (`Crc::amount` wraps at 4 GiB).
    total: u64,
}

impl<W: Write> std::fmt::Debug for GzipWriter<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GzipWriter")
            .field("in", &self.total)
            .finish_non_exhaustive()
    }
}

impl<W: Write> GzipWriter<W> {
    /// `MiniZStreamWrapper::Initialize` for writing: the header goes out first. Deflated by
    /// [`DEFAULT_DEFLATER`].
    pub fn new(inner: W) -> io::Result<Self> {
        Self::with_deflater(inner, DEFAULT_DEFLATER)
    }

    /// A gzip file deflated by `deflater`.
    pub fn with_deflater(mut inner: W, deflater: Deflater) -> io::Result<Self> {
        inner.write_all(&GZIP_HEADER)?;
        let engine = match deflater {
            Deflater::Miniz => Engine::Miniz {
                compressor: compressor(),
                out: vec![0; 1 << 16],
                head: Vec::new(),
            },
            Deflater::InHouse => Engine::InHouse(Box::new(DeflateCompressor::new(LEVEL))),
        };
        Ok(Self {
            inner,
            engine,
            crc: flate2::Crc::new(),
            total: 0,
        })
    }

    /// The file being written.
    pub fn get_ref(&self) -> &W {
        &self.inner
    }

    /// `MiniZStreamWrapper::FlushStream` and `Close`: the rest of the stream, then the CRC and size.
    pub fn finish(mut self) -> io::Result<W> {
        let total = self.total;
        let body = match &mut self.engine {
            Engine::Miniz { compressor, out, head } => {
                let mut body = miniz_deflate(compressor, out, &[], TDEFLFlush::Finish)?;
                // nothing went out yet: the stream is one block, whose input is `head`
                if total < OXIDE_STORED_MIN
                    && let Some(stored) = stored_if_expanded(&body, head)
                {
                    body = stored;
                }
                body
            }
            Engine::InHouse(compressor) => {
                compressor.finish();
                let body = compressor.output().to_vec();
                compressor.clear_output();
                body
            }
        };
        self.inner.write_all(&body)?;
        // `MiniZStream::InitializeGZIPFooter`
        self.inner.write_all(&self.crc.sum().to_le_bytes())?;
        self.inner.write_all(&self.crc.amount().to_le_bytes())?;
        Ok(self.inner)
    }
}

/// Deflates `input` with `flush`, returning what comes out, until the compressor has taken all of it (and,
/// to finish, given out all it has).
fn miniz_deflate(
    compressor: &mut CompressorOxide,
    out: &mut [u8],
    mut input: &[u8],
    flush: TDEFLFlush,
) -> io::Result<Vec<u8>> {
    let mut produced = Vec::new();
    loop {
        let (status, read, written) = deflate(compressor, input, out, flush);
        produced.extend_from_slice(&out[..written]);
        input = &input[read..];
        match status {
            TDEFLStatus::Done => return Ok(produced),
            TDEFLStatus::Okay if input.is_empty() && flush == TDEFLFlush::None => return Ok(produced),
            TDEFLStatus::Okay => {}
            TDEFLStatus::BadParam | TDEFLStatus::PutBufFailed => {
                return Err(io::Error::other("Failed to compress GZIP block"));
            }
        }
    }
}

impl<W: Write> Write for GzipWriter<W> {
    /// `MiniZStreamWrapper::Write`: `MZ_NO_FLUSH`, so the blocks end where the encoder ends them.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.crc.update(bytes);
        self.total += bytes.len() as u64;
        match &mut self.engine {
            Engine::Miniz { compressor, out, head } => {
                if self.total < OXIDE_STORED_MIN {
                    head.extend_from_slice(bytes);
                } else {
                    *head = Vec::new();
                }
                let produced = miniz_deflate(compressor, out, bytes, TDEFLFlush::None)?;
                self.inner.write_all(&produced)?;
            }
            Engine::InHouse(compressor) => {
                compressor.write(bytes);
                self.inner.write_all(compressor.output())?;
                compressor.clear_output();
            }
        }
        Ok(bytes.len())
    }

    /// The file is flushed; the stream is not, as the baseline only flushes it at the end.
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// `MiniZStream::Compress`: `data` as one gzip member, deflated by [`DEFAULT_DEFLATER`].
pub fn compress(data: &[u8]) -> io::Result<Vec<u8>> {
    compress_with(data, DEFAULT_DEFLATER)
}

/// `data` as one gzip member, deflated by `deflater`. The in-house encoder deflates it in one go
/// (`GZipStream::Compress`), which for large inputs gives other bytes than streaming it does.
pub fn compress_with(data: &[u8], deflater: Deflater) -> io::Result<Vec<u8>> {
    match deflater {
        Deflater::Miniz => {
            let mut writer = GzipWriter::with_deflater(Vec::with_capacity(data.len() / 2 + 32), deflater)?;
            writer.write_all(data)?;
            writer.finish()
        }
        Deflater::InHouse => {
            let body = DeflateCompressor::new(LEVEL).compress(data);
            let mut file = Vec::with_capacity(body.len() + 18);
            file.extend_from_slice(&GZIP_HEADER);
            file.extend_from_slice(&body);
            let mut crc = flate2::Crc::new();
            crc.update(data);
            // `GZipStream::InitializeGZIPFooter`: the size modulo 2^32
            file.extend_from_slice(&crc.sum().to_le_bytes());
            file.extend_from_slice(&(data.len() as u32).to_le_bytes());
            Ok(file)
        }
    }
}

/// `tdefl_flush_block`: miniz sends a block stored when its coded bytes, counted after the first bit and
/// plus one, are as many as its input bytes. miniz_oxide only does so for a block of more than 32 bytes, so
/// the one block of a shorter stream, `deflated` (a static one, as below 48 bytes all are), is checked here.
fn stored_if_expanded(deflated: &[u8], input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() {
        return None;
    }
    let bits = static_block_bits(deflated)?;
    // the bytes that went out of miniz's bit buffer after the block's first bit
    let coded = bits / 8;
    if coded + 1 < input.len() {
        return None;
    }
    // the last block, its type (stored) and padding, then the length, its complement and the bytes
    let len = u16::try_from(input.len()).ok()?;
    let mut stored = vec![1];
    stored.extend_from_slice(&len.to_le_bytes());
    stored.extend_from_slice(&(!len).to_le_bytes());
    stored.extend_from_slice(input);
    Some(stored)
}

/// The bits of a final deflate block with the fixed codes, from its first bit through its end-of-block
/// code; `None` if `deflated` does not start with one.
fn static_block_bits(deflated: &[u8]) -> Option<usize> {
    let mut reader = BitReader { data: deflated, pos: 0 };
    if reader.bits(1)? != 1 || reader.bits(2)? != 1 {
        return None;
    }
    loop {
        // RFC 1951 3.2.6: 7-bit codes for 256-279, 8-bit for 0-143 and 280-287, 9-bit for 144-255
        let mut code = reader.code(7)?;
        let symbol = if code <= 0x17 {
            256 + code
        } else {
            code = (code << 1) | reader.bits(1)?;
            match code {
                0x30..=0xbf => code - 0x30,
                0xc0..=0xc7 => 280 + code - 0xc0,
                _ => 144 + ((code << 1) | reader.bits(1)?) - 0x190,
            }
        };
        match symbol {
            0..=255 => {}
            256 => return Some(reader.pos),
            257..=285 => {
                let length_extra = match symbol {
                    257..=264 | 285 => 0,
                    _ => (symbol - 261) / 4,
                };
                reader.bits(length_extra)?;
                let distance = reader.code(5)?;
                let distance_extra = if distance < 4 { 0 } else { (distance - 2) / 2 };
                reader.bits(distance_extra)?;
            }
            _ => return None,
        }
    }
}

/// The bits of a deflate stream, least significant first.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = (byte >> (self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    /// A number of `n` bits, its least significant bit first.
    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0, |value, i| Some(value | (self.bit()? << i)))
    }

    /// A Huffman code of `n` bits, its most significant bit first.
    fn code(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0, |value, _| Some((value << 1) | self.bit()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn gunzip(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(data)
            .read_to_end(&mut out)
            .expect("valid gzip");
        out
    }

    fn hex(data: &[u8]) -> String {
        data.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn short_input_is_stored_as_the_baseline_stores_it() {
        // `COPY (SELECT 'ab') TO 'x.csv.gz' (HEADER false)` in the baseline: 26 bytes
        let file = compress(b"ab\n").unwrap();
        assert_eq!(hex(&file), "1f8b08000000000000ff010300fcff61620a3e984a0103000000");
    }

    #[test]
    fn deflated_as_the_baseline_deflates() {
        // the body of the baseline's file of "abc" 100 times and a newline: a dynamic block
        let mut data = b"abc".repeat(100);
        data.push(b'\n');
        let file = compress(&data).unwrap();
        assert_eq!(
            hex(&file[10..file.len() - 8]),
            "edc2411100000001c1bf9647ff0e2a08606671b88d0a"
        );
        assert_eq!(gunzip(&file), data);
    }

    #[test]
    fn a_repeated_short_input_stays_compressed() {
        // 30 bytes that a match makes shorter than stored
        let data = b"a".repeat(30);
        let file = compress(&data).unwrap();
        assert!(file.len() < 18 + 5 + data.len());
        assert_eq!(gunzip(&file), data);
    }

    #[test]
    fn in_house_writes_what_cpp_main_writes() {
        // C++ main's `COPY (SELECT 'foo'::BLOB) TO 'test.blob.gz' (FORMAT BLOB)`: 23 bytes (copy_blob.test)
        let file = compress_with(b"foo", Deflater::InHouse).unwrap();
        assert_eq!(hex(&file), "1f8b08000000000000ff4bcbcf07002165738c03000000");
        let mut writer = GzipWriter::with_deflater(Vec::new(), Deflater::InHouse).unwrap();
        writer.write_all(b"foo").unwrap();
        assert_eq!(writer.finish().unwrap(), file);
    }

    #[test]
    fn in_house_round_trips_in_pieces() {
        for size in [0, 1, 3, 1000, 70_000, 300_000, 1_000_000] {
            let data: Vec<u8> = (0..size)
                .map(|i: usize| (i * 7 % 251) as u8 ^ (i / 1000) as u8)
                .collect();
            let mut writer = GzipWriter::with_deflater(Vec::new(), Deflater::InHouse).unwrap();
            for piece in data.chunks(4097) {
                writer.write_all(piece).unwrap();
            }
            let file = writer.finish().unwrap();
            assert_eq!(gunzip(&file), data, "{size} bytes streamed");
            assert_eq!(
                gunzip(&compress_with(&data, Deflater::InHouse).unwrap()),
                data,
                "{size} bytes in one go"
            );
        }
    }

    #[test]
    fn round_trips_in_pieces() {
        for size in [0, 1, 3, 31, 32, 33, 47, 48, 1000, 70_000, 300_000] {
            let data: Vec<u8> = (0..size)
                .map(|i: usize| (i * 7 % 251) as u8 ^ (i / 1000) as u8)
                .collect();
            let mut writer = GzipWriter::new(Vec::new()).unwrap();
            for piece in data.chunks(4097) {
                writer.write_all(piece).unwrap();
            }
            let file = writer.finish().unwrap();
            assert_eq!(gunzip(&file), data, "{size} bytes");
            assert_eq!(file, compress(&data).unwrap(), "{size} bytes in pieces");
        }
    }
}
