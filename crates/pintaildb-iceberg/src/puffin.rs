//! Deletion vectors (v3): a `deletion-vector-v1` blob of a Puffin file (`IcebergDeletionVectorData::FromBlob`,
//! `VerifyPuffinDeletionVector`, `IcebergPuffinReader::ReadFooter`), decoded into the positions it deletes.

use pintaildb_common::Result;
use pintaildb_common::json::{self, Json};
use pintaildb_core::execution::file_system;

use crate::metadata::{as_i64, as_str, invalid_config, invalid_input, member};

/// `SKIP_PUFFIN_VERIFICATION_CONFIG_VARIABLE`
pub const SKIP_VERIFICATION_SETTING: &str = "iceberg_unsafe_skip_puffin_verification";

const PUFFIN_MAGIC: &[u8; 4] = b"PFA1";
/// payload size, flags, magic
const FOOTER_TRAILER_SIZE: usize = 12;
/// leading magic and the trailer
const FOOTER_FIXED_SIZE: usize = 16;
const DELETION_VECTOR_MAGIC: [u8; 4] = [0xD1, 0xD3, 0x39, 0x64];

fn u32_le(bytes: &[u8], at: usize) -> Result<u32> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| invalid_input("deletion vector is truncated"))
}

fn u16_le(bytes: &[u8], at: usize) -> Result<u16> {
    bytes
        .get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| invalid_input("deletion vector is truncated"))
}

/// `VerifyPuffinDeletionVector`: the file's footer lists a deletion vector blob at `offset` of `length`. An error
/// message if not.
pub fn verify(path: &str, offset: i64, length: i64) -> Result<Option<String>> {
    let Some(size) = file_system::file_size(path) else {
        return Ok(Some(format!("Puffin file '{path}' does not exist")));
    };
    let size = size as usize;
    if size < PUFFIN_MAGIC.len() + FOOTER_FIXED_SIZE {
        return Ok(Some(format!("Puffin file '{path}' is too small to be valid")));
    }
    let trailer = file_system::read_range(path, (size - FOOTER_TRAILER_SIZE) as u64, FOOTER_TRAILER_SIZE)?;
    if &trailer[8..12] != PUFFIN_MAGIC {
        return Ok(Some(format!("Puffin file '{path}' has invalid trailing magic")));
    }
    let flags = u32_le(&trailer, 4)?;
    if flags & 1 != 0 {
        return Ok(Some(format!(
            "Puffin file '{path}' uses a compressed footer payload, which is not supported"
        )));
    }
    let payload_size = i32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    if payload_size < 0 {
        return Ok(Some(format!("Puffin file '{path}' has a negative footer payload size")));
    }
    let payload_size = payload_size as usize;
    if payload_size + FOOTER_FIXED_SIZE > size {
        return Ok(Some(format!(
            "Puffin file '{path}' footer extends past the end of the file"
        )));
    }
    let payload_start = size - FOOTER_TRAILER_SIZE - payload_size;
    if payload_start < PUFFIN_MAGIC.len() {
        return Ok(Some(format!(
            "Puffin file '{path}' has an invalid footer payload offset"
        )));
    }
    let footer = file_system::read_range(path, (payload_start - 4) as u64, payload_size + 4)?;
    if &footer[..4] != PUFFIN_MAGIC {
        return Ok(Some(format!("Puffin file '{path}' has invalid footer leading magic")));
    }
    let text = String::from_utf8_lossy(&footer[4..]).into_owned();
    let root = match json::parse(&text) {
        Ok(root) => root,
        Err(error) => {
            return Ok(Some(format!(
                "Puffin file '{path}' has invalid footer JSON: {}",
                json::parse_error_text(&text, &error)
            )));
        }
    };
    let blobs = match member(&root, "blobs") {
        Some(Json::Array(blobs)) => blobs.as_slice(),
        _ => &[],
    };
    let mut found = false;
    for blob in blobs {
        if member(blob, "type").and_then(as_str) != Some("deletion-vector-v1") {
            return Ok(Some(
                "Deletion vector Puffin blob type mismatch: expected deletion-vector-v1".to_string(),
            ));
        }
        if member(blob, "offset").and_then(as_i64) == Some(offset)
            && member(blob, "length").and_then(as_i64) == Some(length)
        {
            found = true;
        }
    }
    if !found {
        return Ok(Some(format!(
            "Deletion vector blob with offset ({offset}) and length ({length}) not found in Puffin file"
        )));
    }
    Ok(None)
}

/// `IcebergDeletionVectorData::FromBlob`: the row positions a `deletion-vector-v1` blob deletes, in order.
pub fn decode(blob: &[u8]) -> Result<Vec<i64>> {
    if blob.len() < 12 {
        return Err(invalid_config(format!(
            "Blob is too small (length of {} bytes) to be a deletion-vector-v1",
            blob.len()
        )));
    }
    if blob[4..8] != DELETION_VECTOR_MAGIC {
        return Err(invalid_input("Magic bytes mismatch, deletion vector is corrupt!"));
    }
    let body_end = blob.len() - 4;
    let stored = u32::from_be_bytes([
        blob[body_end],
        blob[body_end + 1],
        blob[body_end + 2],
        blob[body_end + 3],
    ]);
    let computed = crc32fast::hash(&blob[4..body_end]);
    if stored != computed {
        return Err(invalid_input(format!(
            "Stored checksum ({stored}) does not match computed checksum ({computed}), the DeletionVector is corrupted"
        )));
    }
    let body = &blob[8..body_end];
    let count = body
        .get(..8)
        .map(|b| i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
        .ok_or_else(|| invalid_input("deletion vector is truncated"))?;
    let mut at = 8;
    let mut positions = Vec::new();
    for _ in 0..count {
        let key = u32_le(body, at)?;
        at += 4;
        at += read_roaring32(&body[at..], |low| {
            positions.push((i64::from(key) << 32) | i64::from(low))
        })?;
    }
    Ok(positions)
}

/// One 32-bit Roaring bitmap in its portable serialization: gives each value to `out`, and how many bytes it took.
fn read_roaring32(bytes: &[u8], mut out: impl FnMut(u32)) -> Result<usize> {
    const SERIAL_COOKIE_NO_RUNCONTAINER: u32 = 12346;
    const SERIAL_COOKIE: u32 = 12347;
    const NO_OFFSET_THRESHOLD: usize = 4;
    let cookie = u32_le(bytes, 0)?;
    let mut at = 4;
    let (size, run_flags) = if cookie & 0xFFFF == SERIAL_COOKIE {
        let size = (cookie >> 16) as usize + 1;
        let flags_len = size.div_ceil(8);
        let flags = bytes
            .get(at..at + flags_len)
            .ok_or_else(|| invalid_input("deletion vector is truncated"))?
            .to_vec();
        at += flags_len;
        (size, Some(flags))
    } else if cookie == SERIAL_COOKIE_NO_RUNCONTAINER {
        let size = u32_le(bytes, at)? as usize;
        at += 4;
        (size, None)
    } else {
        return Err(invalid_input("deletion vector bitmap has an unknown cookie"));
    };
    let mut headers = Vec::with_capacity(size);
    for i in 0..size {
        let key = u16_le(bytes, at + 4 * i)?;
        let cardinality = usize::from(u16_le(bytes, at + 4 * i + 2)?) + 1;
        headers.push((key, cardinality));
    }
    at += 4 * size;
    if run_flags.is_none() || size >= NO_OFFSET_THRESHOLD {
        at += 4 * size;
    }
    for (i, (key, cardinality)) in headers.into_iter().enumerate() {
        let high = u32::from(key) << 16;
        let is_run = run_flags
            .as_ref()
            .is_some_and(|flags| flags[i / 8] & (1 << (i % 8)) != 0);
        if is_run {
            let runs = usize::from(u16_le(bytes, at)?);
            at += 2;
            for r in 0..runs {
                let start = u32::from(u16_le(bytes, at + 4 * r)?);
                let length = u32::from(u16_le(bytes, at + 4 * r + 2)?);
                for value in start..=start + length {
                    out(high | value);
                }
            }
            at += 4 * runs;
        } else if cardinality > 4096 {
            let words = bytes
                .get(at..at + 8192)
                .ok_or_else(|| invalid_input("deletion vector is truncated"))?;
            for (w, word) in words.chunks_exact(8).enumerate() {
                let mut word =
                    u64::from_le_bytes([word[0], word[1], word[2], word[3], word[4], word[5], word[6], word[7]]);
                while word != 0 {
                    let bit = word.trailing_zeros();
                    out(high | (w as u32 * 64 + bit));
                    word &= word - 1;
                }
            }
            at += 8192;
        } else {
            for v in 0..cardinality {
                out(high | u32::from(u16_le(bytes, at + 2 * v)?));
            }
            at += 2 * cardinality;
        }
    }
    Ok(at)
}
