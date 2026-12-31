//! Avro object container files: the header (magic, metadata, sync marker), then blocks of rows, each compressed
//! with the file's codec. The extension reads and writes them with avro-c (`datafile.c`, `codec.c`); this is that
//! format in Rust, with the codecs avro-c is built with there: null, deflate, snappy, zstandard and bzip2.

use std::borrow::Cow;
use std::io::{Read, Write};

use pintaildb_common::{Error, ErrorKind, Result};

use crate::decode::Cursor;
use crate::schema::{Schema, invalid};

pub const MAGIC: &[u8; 4] = b"Obj\x01";
pub const SYNC_SIZE: usize = 16;

/// The compression codec of a container (`avro.codec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Null,
    Deflate,
    Snappy,
    Zstandard,
    Bzip2,
}

impl Codec {
    /// `avro_codec`: the codec of a name, as the specification spells it.
    pub fn from_name(name: &str) -> Result<Codec> {
        Ok(match name {
            "null" => Codec::Null,
            "deflate" => Codec::Deflate,
            "snappy" => Codec::Snappy,
            "zstandard" => Codec::Zstandard,
            "bzip2" => Codec::Bzip2,
            other => return Err(invalid(format!("Unknown codec {other}"))),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Null => "null",
            Codec::Deflate => "deflate",
            Codec::Snappy => "snappy",
            Codec::Zstandard => "zstandard",
            Codec::Bzip2 => "bzip2",
        }
    }

    /// The rows of a block, uncompressed.
    pub fn decompress<'a>(self, data: &'a [u8]) -> Result<Cow<'a, [u8]>> {
        let failed = |what: &str, e: &dyn std::fmt::Display| invalid(format!("Cannot decompress {what} block: {e}"));
        Ok(match self {
            Codec::Null => Cow::Borrowed(data),
            Codec::Deflate => {
                let mut out = Vec::with_capacity(data.len() * 4);
                flate2::read::DeflateDecoder::new(data)
                    .read_to_end(&mut out)
                    .map_err(|e| failed("deflate", &e))?;
                Cow::Owned(out)
            }
            Codec::Snappy => {
                // the compressed data, then the CRC32 of the uncompressed data, big-endian
                if data.len() < 4 {
                    return Err(invalid("Cannot decompress snappy block: too short"));
                }
                let (compressed, crc) = data.split_at(data.len() - 4);
                let out = snap::raw::Decoder::new()
                    .decompress_vec(compressed)
                    .map_err(|e| failed("snappy", &e))?;
                if crc32fast::hash(&out).to_be_bytes() != crc {
                    return Err(invalid("Crc32 is not the same after decompression"));
                }
                Cow::Owned(out)
            }
            Codec::Zstandard => Cow::Owned(zstd::stream::decode_all(data).map_err(|e| failed("zstandard", &e))?),
            Codec::Bzip2 => {
                let mut out = Vec::with_capacity(data.len() * 4);
                bzip2::read::BzDecoder::new(data)
                    .read_to_end(&mut out)
                    .map_err(|e| failed("bzip2", &e))?;
                Cow::Owned(out)
            }
        })
    }

    /// The rows of a block, compressed.
    pub fn compress(self, data: &[u8]) -> Result<Vec<u8>> {
        let failed = |what: &str, e: &dyn std::fmt::Display| invalid(format!("Cannot compress {what} block: {e}"));
        Ok(match self {
            Codec::Null => data.to_vec(),
            Codec::Deflate => {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::with_capacity(data.len()), flate2::Compression::default());
                encoder.write_all(data).map_err(|e| failed("deflate", &e))?;
                encoder.finish().map_err(|e| failed("deflate", &e))?
            }
            Codec::Snappy => {
                let mut out = snap::raw::Encoder::new()
                    .compress_vec(data)
                    .map_err(|e| failed("snappy", &e))?;
                out.extend_from_slice(&crc32fast::hash(data).to_be_bytes());
                out
            }
            Codec::Zstandard => zstd::bulk::compress(data, 0).map_err(|e| failed("zstandard", &e))?,
            Codec::Bzip2 => {
                let mut encoder =
                    bzip2::write::BzEncoder::new(Vec::with_capacity(data.len()), bzip2::Compression::default());
                encoder.write_all(data).map_err(|e| failed("bzip2", &e))?;
                encoder.finish().map_err(|e| failed("bzip2", &e))?
            }
        })
    }
}

/// A block of rows of a container.
#[derive(Debug)]
pub struct Block<'a> {
    /// how many rows (objects) it holds
    pub count: u64,
    /// the rows, uncompressed
    pub data: Cow<'a, [u8]>,
}

/// Where a block of a container is.
#[derive(Debug, Clone, Copy)]
pub struct BlockInfo {
    /// how many rows it holds
    pub count: u64,
    /// its compressed rows
    pub start: usize,
    pub end: usize,
    /// where the next block starts
    pub next: usize,
}

/// An Avro object container file, read into memory (`AvroFile`).
#[derive(Debug, Clone)]
pub struct AvroFile {
    pub path: String,
    data: Vec<u8>,
    pub schema: Schema,
    /// the text of the schema
    pub schema_json: String,
    /// the key-value metadata of the header, in its order
    pub metadata: Vec<(String, Vec<u8>)>,
    pub codec: Codec,
    sync: [u8; SYNC_SIZE],
    /// where the first block starts
    first_block: usize,
}

impl AvroFile {
    /// Reads the file at `path` through the database's file system (local, HTTP, S3, ...), and through the external
    /// file cache of the database where it caches the file (`CachingFileSystem`).
    pub fn open(path: &str) -> Result<AvroFile> {
        use pintaildb_core::storage::external_file_cache;
        // what the cache holds is not opened again
        pintaildb_core::execution::file_system::check_access(path)?;
        let read = || {
            pintaildb_core::execution::file_system::read_file(
                path,
                pintaildb_core::execution::file_system::Compression::Uncompressed,
            )
        };
        if let Some(cache) = external_file_cache::current()
            && let Some((file, size)) = cache.open(path, external_file_cache::file_version(path))
        {
            let mut whole: Option<bytes::Bytes> = None;
            let data = cache.read(&file, 0, size, &[], &mut |position, length| {
                let all = match &whole {
                    Some(all) => all.clone(),
                    None => whole.insert(bytes::Bytes::from(read()?)).clone(),
                };
                let start = usize::try_from(position).unwrap_or(usize::MAX).min(all.len());
                let end = usize::try_from(position.saturating_add(length))
                    .unwrap_or(usize::MAX)
                    .min(all.len());
                Ok(all.slice(start..end))
            })?;
            return Self::from_bytes(path, data.to_vec());
        }
        Self::from_bytes(path, read()?)
    }

    /// The file whose bytes are `data`; `path` is only its name.
    pub fn from_bytes(path: &str, data: Vec<u8>) -> Result<AvroFile> {
        let (metadata, sync, first_block) = read_header(&data)?;
        let schema_json = metadata
            .iter()
            .find(|(k, _)| k == "avro.schema")
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
            .ok_or_else(|| invalid("Cannot read file schema: avro.schema is missing"))?;
        let codec = match metadata.iter().find(|(k, _)| k == "avro.codec") {
            Some((_, v)) => Codec::from_name(&String::from_utf8_lossy(v))?,
            None => Codec::Null,
        };
        let schema = Schema::parse(&schema_json)?;
        Ok(AvroFile {
            path: path.to_string(),
            data,
            schema,
            schema_json,
            metadata,
            codec,
            sync,
            first_block,
        })
    }

    /// The value of a metadata key.
    pub fn metadata_value(&self, key: &str) -> Option<&[u8]> {
        self.metadata.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_slice())
    }

    /// The offset of the first block, for [`Self::read_block`].
    pub fn first_block(&self) -> usize {
        self.first_block
    }

    /// Where the block at `offset` is, without reading its rows; `None` at the end of the file.
    pub fn block_at(&self, offset: usize) -> Result<Option<BlockInfo>> {
        if offset >= self.data.len() {
            return Ok(None);
        }
        let mut cursor = Cursor::new(&self.data[offset..]);
        let count = cursor.long()?;
        let size = cursor.long()?;
        let (Ok(count), Ok(size)) = (u64::try_from(count), usize::try_from(size)) else {
            return Err(invalid("Cannot read file block count: negative count or size"));
        };
        let start = offset + cursor.position();
        cursor.take(size)?;
        let sync = cursor.take(SYNC_SIZE)?;
        if sync != self.sync {
            return Err(invalid("Incorrect sync bytes"));
        }
        Ok(Some(BlockInfo {
            count,
            start,
            end: start + size,
            next: offset + cursor.position(),
        }))
    }

    /// The compressed rows of a block.
    pub fn block_bytes(&self, block: &BlockInfo) -> &[u8] {
        &self.data[block.start..block.end]
    }

    /// The block at `offset`, and the offset of the next; `None` at the end of the file.
    pub fn read_block(&self, offset: usize) -> Result<Option<(Block<'_>, usize)>> {
        let Some(info) = self.block_at(offset)? else {
            return Ok(None);
        };
        let data = self.codec.decompress(self.block_bytes(&info))?;
        Ok(Some((
            Block {
                count: info.count,
                data,
            },
            info.next,
        )))
    }

    /// The row count of every block, without decompressing them (`avro_file_reader_get_block_count`).
    pub fn block_counts(&self) -> Result<Vec<u64>> {
        let mut result = Vec::new();
        let mut offset = self.first_block;
        while let Some(block) = self.block_at(offset)? {
            result.push(block.count);
            offset = block.next;
        }
        Ok(result)
    }
}

/// The metadata and sync marker of a container, and where its first block starts.
#[allow(clippy::type_complexity)]
fn read_header(data: &[u8]) -> Result<(Vec<(String, Vec<u8>)>, [u8; SYNC_SIZE], usize)> {
    if data.len() < MAGIC.len() || &data[..MAGIC.len()] != MAGIC {
        return Err(invalid("Incorrect Avro container file magic number"));
    }
    let mut cursor = Cursor::new(&data[MAGIC.len()..]);
    let mut metadata = Vec::new();
    let header_error = |e: Error| invalid(format!("Cannot read file header: {}", e.message));
    loop {
        let count = cursor.long().map_err(header_error)?;
        if count == 0 {
            break;
        }
        if count < 0 {
            cursor.long().map_err(header_error)?;
        }
        for _ in 0..count.unsigned_abs() {
            let key = cursor.bytes().map_err(header_error)?;
            let value = cursor.bytes().map_err(header_error)?;
            metadata.push((String::from_utf8_lossy(key).into_owned(), value.to_vec()));
        }
    }
    let sync: [u8; SYNC_SIZE] = cursor
        .take(SYNC_SIZE)
        .map_err(header_error)?
        .try_into()
        .expect("16 bytes");
    Ok((metadata, sync, MAGIC.len() + cursor.position()))
}

/// Appends a zig-zag varint (`write_long`).
pub fn write_long(out: &mut Vec<u8>, value: i64) {
    let mut v = ((value << 1) ^ (value >> 63)) as u64;
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Appends a length and the bytes.
pub fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    write_long(out, bytes.len() as i64);
    out.extend_from_slice(bytes);
}

/// A sync marker: 16 bytes that differ from file to file.
pub fn new_sync_marker() -> [u8; SYNC_SIZE] {
    use std::hash::{BuildHasher, Hasher};
    let mut marker = [0u8; SYNC_SIZE];
    for (i, chunk) in marker.chunks_mut(8).enumerate() {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_usize(i);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
        );
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    marker
}

/// The header of a container (`write_header` of avro-c): the codec, the schema, then the other metadata.
pub fn header(schema_json: &str, codec: Codec, metadata: &[(String, String)], sync: &[u8; SYNC_SIZE]) -> Vec<u8> {
    let mut out = Vec::with_capacity(schema_json.len() + 64);
    out.extend_from_slice(MAGIC);
    write_long(&mut out, 2 + metadata.len() as i64);
    write_bytes(&mut out, b"avro.codec");
    write_bytes(&mut out, codec.name().as_bytes());
    write_bytes(&mut out, b"avro.schema");
    write_bytes(&mut out, schema_json.as_bytes());
    for (key, value) in metadata {
        write_bytes(&mut out, key.as_bytes());
        write_bytes(&mut out, value.as_bytes());
    }
    write_long(&mut out, 0);
    out.extend_from_slice(sync);
    out
}

/// A block of `count` rows whose encoded bytes are `rows` (`file_write_block`).
pub fn block(count: usize, rows: &[u8], codec: Codec, sync: &[u8; SYNC_SIZE]) -> Result<Vec<u8>> {
    let compressed = codec.compress(rows)?;
    let mut out = Vec::with_capacity(compressed.len() + 32);
    write_long(&mut out, count as i64);
    write_long(&mut out, compressed.len() as i64);
    out.extend_from_slice(&compressed);
    out.extend_from_slice(sync);
    Ok(out)
}

pub(crate) fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codecs_round_trip() {
        let data: Vec<u8> = (0..5000u32).flat_map(|i| (i % 251).to_le_bytes()).collect();
        for codec in [
            Codec::Null,
            Codec::Deflate,
            Codec::Snappy,
            Codec::Zstandard,
            Codec::Bzip2,
        ] {
            let compressed = codec.compress(&data).unwrap();
            assert_eq!(
                codec.decompress(&compressed).unwrap().as_ref(),
                data.as_slice(),
                "{codec:?}"
            );
        }
    }

    #[test]
    fn header_round_trips() {
        let sync = new_sync_marker();
        let schema = r#"{"type":"record","name":"root","fields":[{"type":["null","long"],"name":"a"}]}"#;
        let mut bytes = header(schema, Codec::Deflate, &[("k".into(), "v".into())], &sync);
        let mut rows = Vec::new();
        write_long(&mut rows, 1);
        write_long(&mut rows, 42);
        bytes.extend(block(1, &rows, Codec::Deflate, &sync).unwrap());
        let file = AvroFile::from_bytes("x", bytes).unwrap();
        assert_eq!(file.codec, Codec::Deflate);
        assert_eq!(file.metadata_value("k"), Some(&b"v"[..]));
        let (block, _) = file.read_block(file.first_block()).unwrap().unwrap();
        assert_eq!(block.count, 1);
        assert_eq!(block.data.as_ref(), rows.as_slice());
        // the baseline writes 138 bytes for the header of `COPY (SELECT 1 a) TO 'x.avro'`
        let int_schema = r#"{"type":"record","name":"root","fields":[{"name":"a","type":["null",{"type":"int"}]}]}"#;
        assert_eq!(header(int_schema, Codec::Null, &[], &sync).len(), 138);
    }
}
