// What C++ refuses in the pages of a Parquet file (cpp-baseline/extension/parquet/column_reader.cpp,
// include/parquet_dbp_decoder.hpp and decoder/delta_byte_array_decoder.cpp), for the files the crate fails to read:
// its own errors don't say which of these it ran into.

use super::parquet::{ThriftReader, ThriftValue, raw_footer};
use crate::execution::file_system::FileReader as File;
use pintaildb_common::{Error, ErrorKind};
use std::io::{Read, Seek, SeekFrom};

const DELTA_BINARY_PACKED: i64 = 5;
const DELTA_LENGTH_BYTE_ARRAY: i64 = 6;
const DELTA_BYTE_ARRAY: i64 = 7;

/// The first error C++ would give reading the pages of the file at `path`, in the order of its row groups and
/// columns, or `None` where it would give none of these (or the file isn't one this can walk).
pub(super) fn page_error(path: &str) -> Option<Error> {
    let footer = raw_footer(path)?;
    let levels = leaf_levels(footer.field(2)?.items())?;
    let mut file = File::open(path).ok()?;
    let size = file.seek(SeekFrom::End(0)).ok()?;
    for group in footer.field(4)?.items() {
        for (column, chunk) in group.field(1)?.items().iter().enumerate() {
            let meta = chunk.field(3)?;
            let codec = meta.field(4)?.int()?;
            let total = u64::try_from(meta.field(7)?.int()?).ok()?;
            // `ColumnReader::PrepareRead`: the dictionary page only from offset 4
            let start = meta
                .field(11)
                .and_then(ThriftValue::int)
                .filter(|offset| *offset >= 4)
                .or_else(|| meta.field(9).and_then(ThriftValue::int))?;
            let start = u64::try_from(start).ok()?;
            if start.checked_add(total)? > size {
                return None;
            }
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut bytes = vec![0u8; usize::try_from(total).ok()?];
            file.read_exact(&mut bytes).ok()?;
            let (max_define, max_repeat) = *levels.get(column)?;
            if let Some(error) = chunk_error(path, &bytes, codec, max_define, max_repeat) {
                return Some(error);
            }
        }
    }
    None
}

/// The pages of one column chunk.
fn chunk_error(path: &str, bytes: &[u8], codec: i64, max_define: u32, max_repeat: u32) -> Option<Error> {
    let mut at = 0usize;
    while at < bytes.len() {
        let mut reader = ThriftReader {
            bytes: &bytes[at..],
            at: 0,
        };
        let header = reader.structure()?;
        at += reader.at;
        let uncompressed = usize::try_from(header.field(2)?.int()?).ok()?;
        let compressed = usize::try_from(header.field(3)?.int()?).ok()?;
        let page = bytes.get(at..at.checked_add(compressed)?)?;
        at += compressed;
        match header.field(1)?.int()? {
            // DICTIONARY_PAGE
            2 => {
                let count = header.field(7)?.field(1)?.int()?;
                if count < 0 {
                    return Some(Error::new(
                        ErrorKind::InvalidInput,
                        format!("Failed to read file \"{path}\": Invalid dictionary page header (num_values < 0)"),
                    ));
                }
            }
            // DATA_PAGE: the levels are in the compressed data, each with its length in front
            0 => {
                let data_header = header.field(5)?;
                let encoding = data_header.field(2)?.int()?;
                if !is_delta(encoding) {
                    continue;
                }
                let data = decompress(codec, page, uncompressed)?;
                let mut values = data.as_slice();
                for present in [max_repeat > 0, max_define > 0] {
                    if present {
                        let length = u32::from_le_bytes(values.get(..4)?.try_into().ok()?) as usize;
                        values = values.get(4usize.checked_add(length)?..)?;
                    }
                }
                if let Some(error) = values_error(encoding, values) {
                    return Some(error);
                }
            }
            // DATA_PAGE_V2: the levels come first, never compressed
            3 => {
                let v2 = header.field(8)?;
                let encoding = v2.field(4)?.int()?;
                if !is_delta(encoding) {
                    continue;
                }
                let define = usize::try_from(v2.field(5)?.int()?).ok()?;
                let repeat = usize::try_from(v2.field(6)?.int()?).ok()?;
                let levels = define.checked_add(repeat)?;
                let values = page.get(levels..)?;
                let compressed = !matches!(v2.field(7), Some(ThriftValue::Bool(false)));
                let data = if compressed {
                    decompress(codec, values, uncompressed.checked_sub(levels)?)?
                } else {
                    values.to_vec()
                };
                if let Some(error) = values_error(encoding, &data) {
                    return Some(error);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_delta(encoding: i64) -> bool {
    matches!(
        encoding,
        DELTA_BINARY_PACKED | DELTA_LENGTH_BYTE_ARRAY | DELTA_BYTE_ARRAY
    )
}

/// `DbpDecoder`'s checks of the values of a page, and those of `DeltaByteArrayDecoder::InitializePage`.
fn values_error(encoding: i64, values: &[u8]) -> Option<Error> {
    let invalid = |text: &str| Some(Error::new(ErrorKind::InvalidInput, text));
    match encoding {
        DELTA_BINARY_PACKED | DELTA_LENGTH_BYTE_ARRAY => match Dbp::header(values) {
            Ok(_) => None,
            Err(DbpError::Invalid(text)) => invalid(text),
            Err(DbpError::Unknown) => None,
        },
        DELTA_BYTE_ARRAY => {
            let (prefixes, rest) = match Dbp::decode(values) {
                Ok(decoded) => decoded,
                Err(DbpError::Invalid(text)) => return invalid(text),
                Err(DbpError::Unknown) => return None,
            };
            let (suffixes, _) = match Dbp::decode(rest) {
                Ok(decoded) => decoded,
                Err(DbpError::Invalid(text)) => return invalid(text),
                Err(DbpError::Unknown) => return None,
            };
            if prefixes.len() != suffixes.len() {
                return Some(Error::new(
                    ErrorKind::Invalid,
                    "DELTA_BYTE_ARRAY - prefix and suffix counts are different - corrupt file?",
                ));
            }
            // the lengths are `uint32_t`s, added as `idx_t`s
            let too_long = prefixes
                .iter()
                .zip(&suffixes)
                .any(|(prefix, suffix)| u64::from(*prefix as u32) + u64::from(*suffix as u32) >= u64::from(u32::MAX));
            too_long.then(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    "DELTA_BYTE_ARRAY - value length is out of range - corrupt file?",
                )
            })
        }
        _ => None,
    }
}

enum DbpError {
    /// what C++ says of the stream
    Invalid(&'static str),
    /// a stream this can't follow: no error to report
    Unknown,
}

/// DELTA_BINARY_PACKED, as `DbpDecoder` reads it.
struct Dbp<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Dbp<'_> {
    fn varint(&mut self) -> Result<u64, DbpError> {
        let mut result = 0u64;
        let mut shift = 0;
        loop {
            let byte = *self.bytes.get(self.at).ok_or(DbpError::Unknown)?;
            self.at += 1;
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift > 63 {
                return Err(DbpError::Unknown);
            }
        }
    }

    fn zigzag(&mut self) -> Result<i64, DbpError> {
        let z = self.varint()?;
        Ok(((z >> 1) as i64) ^ -((z & 1) as i64))
    }

    /// `<block size in values> <number of miniblocks in a block> <total value count> <first value>`, checked as the
    /// constructor of `DbpDecoder` does: (block size, values per miniblock, total count, first value).
    fn header(bytes: &[u8]) -> Result<(Dbp<'_>, u64, u64, u64, i64), DbpError> {
        let mut dbp = Dbp { bytes, at: 0 };
        let block = dbp.varint()?;
        let miniblocks = dbp.varint()?;
        if miniblocks == 0 {
            return Err(DbpError::Invalid(
                "Parquet file has invalid number of miniblocks per block for DELTA_BINARY_PACKED",
            ));
        }
        let per_miniblock = block / miniblocks;
        let total = dbp.varint()?;
        let first = dbp.zigzag()?;
        if !(block % miniblocks == 0 && per_miniblock > 0 && per_miniblock % 32 == 0) {
            return Err(DbpError::Invalid(
                "Parquet file has invalid block sizes for DELTA_BINARY_PACKED",
            ));
        }
        Ok((dbp, miniblocks, per_miniblock, total, first))
    }

    /// The values of a stream, and what follows it.
    fn decode(bytes: &[u8]) -> Result<(Vec<i64>, &[u8]), DbpError> {
        let (mut dbp, miniblocks, per_miniblock, total, first) = Dbp::header(bytes)?;
        let total = usize::try_from(total).map_err(|_| DbpError::Unknown)?;
        // a count the bytes can't hold is one this can't follow
        if total > bytes.len().saturating_mul(8).saturating_add(1) {
            return Err(DbpError::Unknown);
        }
        let mut values = Vec::with_capacity(total);
        if total == 0 {
            return Ok((values, &bytes[dbp.at..]));
        }
        values.push(first);
        let mut previous = first;
        while values.len() < total {
            let min_delta = dbp.zigzag()?;
            let widths_end = dbp.at.checked_add(miniblocks as usize).ok_or(DbpError::Unknown)?;
            let widths = dbp.bytes.get(dbp.at..widths_end).ok_or(DbpError::Unknown)?.to_vec();
            dbp.at = widths_end;
            for width in widths {
                if values.len() >= total {
                    break;
                }
                if width > 64 {
                    return Err(DbpError::Unknown);
                }
                let bits = per_miniblock as usize * usize::from(width);
                let end = dbp.at.checked_add(bits.div_ceil(8)).ok_or(DbpError::Unknown)?;
                let packed = dbp.bytes.get(dbp.at..end).ok_or(DbpError::Unknown)?;
                for index in 0..per_miniblock as usize {
                    if values.len() >= total {
                        break;
                    }
                    let delta = unpack(packed, index * usize::from(width), width);
                    previous = previous.wrapping_add(min_delta.wrapping_add(delta as i64));
                    values.push(previous);
                }
                dbp.at = end;
            }
        }
        Ok((values, &dbp.bytes[dbp.at..]))
    }
}

/// The `width` bits at bit `offset`, least significant first.
fn unpack(packed: &[u8], offset: usize, width: u8) -> u64 {
    let mut value = 0u64;
    for bit in 0..usize::from(width) {
        let at = offset + bit;
        if packed[at / 8] >> (at % 8) & 1 == 1 {
            value |= 1 << bit;
        }
    }
    value
}

/// The data of a page, decompressed by the column's codec; `None` for a codec this doesn't read.
fn decompress(codec: i64, data: &[u8], uncompressed: usize) -> Option<Vec<u8>> {
    match codec {
        0 => Some(data.to_vec()),
        1 => snap::raw::Decoder::new().decompress_vec(data).ok(),
        2 => {
            let mut out = Vec::with_capacity(uncompressed);
            flate2::read::MultiGzDecoder::new(data).read_to_end(&mut out).ok()?;
            Some(out)
        }
        4 => {
            let mut out = Vec::with_capacity(uncompressed);
            brotli::Decompressor::new(data, 4096).read_to_end(&mut out).ok()?;
            Some(out)
        }
        6 => zstd::bulk::decompress(data, uncompressed).ok(),
        7 => lz4_flex::block::decompress(data, uncompressed).ok(),
        _ => None,
    }
}

/// The definition and repetition levels of each leaf of a schema, in the order of the column chunks.
fn leaf_levels(schema: &[ThriftValue]) -> Option<Vec<(u32, u32)>> {
    let children = |element: &ThriftValue| element.field(5).and_then(ThriftValue::int).unwrap_or(0);
    let mut leaves = Vec::new();
    // the children left to visit of each open group, with its levels
    let mut open = vec![(children(schema.first()?), 0u32, 0u32)];
    for element in schema.get(1..)? {
        while open.last()?.0 <= 0 {
            open.pop();
        }
        let parent = open.last_mut()?;
        parent.0 -= 1;
        // `FieldRepetitionType`: REQUIRED, OPTIONAL, REPEATED
        let repetition = element.field(3).and_then(ThriftValue::int).unwrap_or(0);
        let define = parent.1 + u32::from(repetition != 0);
        let repeat = parent.2 + u32::from(repetition == 2);
        match children(element) {
            0 => leaves.push((define, repeat)),
            count => open.push((count, define, repeat)),
        }
    }
    Some(leaves)
}

/// The dictionary errors of the crate, which are the conditions of `DictionaryDecoder`: no dictionary page before a
/// page of dictionary indexes, and an index past the end of the dictionary.
pub(super) fn dictionary_error(message: &str) -> Option<Error> {
    let text = if message.contains("Missing dictionary page header") {
        "Parquet file is likely corrupted, missing dictionary"
    } else if message.contains("dictionary index out of bounds") {
        "Parquet file is likely corrupted, dictionary offset out of range"
    } else {
        return None;
    };
    Some(Error::new(ErrorKind::Invalid, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(out: &mut Vec<u8>, value: u64) {
        let mut value = value;
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    /// A DELTA_BINARY_PACKED stream of `values`, in one block of one miniblock of 32 values, 8 bits each.
    fn stream(values: &[i64]) -> Vec<u8> {
        let mut out = Vec::new();
        varint(&mut out, 32);
        varint(&mut out, 1);
        varint(&mut out, values.len() as u64);
        let zigzag = |v: i64| ((v << 1) ^ (v >> 63)) as u64;
        varint(&mut out, zigzag(values[0]));
        if values.len() > 1 {
            let deltas: Vec<i64> = values.windows(2).map(|w| w[1] - w[0]).collect();
            let min = *deltas.iter().min().unwrap();
            varint(&mut out, zigzag(min));
            out.push(8);
            let mut packed = vec![0u8; 32];
            for (i, delta) in deltas.iter().enumerate() {
                packed[i] = (delta - min) as u8;
            }
            out.extend(packed);
        }
        out
    }

    #[test]
    fn decodes_a_delta_stream_and_what_follows_it() {
        let mut bytes = stream(&[5, 7, 6, 10]);
        bytes.extend_from_slice(b"rest");
        let Ok((values, rest)) = Dbp::decode(&bytes) else {
            panic!("a valid stream");
        };
        assert_eq!(values, vec![5, 7, 6, 10]);
        assert_eq!(rest, b"rest");
    }

    #[test]
    fn refuses_block_sizes_as_cpp_does() {
        // 64 values in 4 miniblocks: 16 per miniblock, not a multiple of 32
        let mut bytes = Vec::new();
        for value in [64, 4, 1, 0] {
            varint(&mut bytes, value);
        }
        assert!(matches!(
            Dbp::header(&bytes),
            Err(DbpError::Invalid(
                "Parquet file has invalid block sizes for DELTA_BINARY_PACKED"
            ))
        ));
        let mut none = Vec::new();
        for value in [128, 0, 1, 0] {
            varint(&mut none, value);
        }
        assert!(matches!(Dbp::header(&none), Err(DbpError::Invalid(text)) if text.contains("number of miniblocks")));
    }

    #[test]
    fn a_delta_byte_array_of_too_long_values_is_refused() {
        let mut bytes = stream(&[0, -1]);
        bytes.extend(stream(&[1, 1]));
        let error = values_error(DELTA_BYTE_ARRAY, &bytes).expect("an error");
        assert!(error.to_string().contains("value length is out of range"));
        let mut fine = stream(&[0, 1]);
        fine.extend(stream(&[3, 2]));
        assert!(values_error(DELTA_BYTE_ARRAY, &fine).is_none());
    }

    #[test]
    fn leaves_get_the_levels_of_their_groups() {
        let element = |repetition: i64, children: i64| {
            ThriftValue::Struct(vec![(3, ThriftValue::Int(repetition)), (5, ThriftValue::Int(children))])
        };
        // root { required a; optional group g { repeated b; } ; optional c }
        let schema = vec![
            element(0, 3),
            element(0, 0),
            element(1, 1),
            element(2, 0),
            element(1, 0),
        ];
        assert_eq!(leaf_levels(&schema), Some(vec![(0, 0), (2, 1), (1, 0)]));
    }
}
