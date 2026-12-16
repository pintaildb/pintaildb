// Ported from cpp-baseline/third_party/snappy/snappy.cc and snappy-internal.h (Snappy 1.2.1, the version the C++
// baseline builds with clang) @ rust-port-baseline
// Snappy is Copyright 2005 and 2011 Google Inc., under the 3-clause BSD licence in
// cpp-baseline/third_party/snappy/LICENSE.

//! Snappy compression of Parquet pages, as Snappy 1.2.1 compresses them at its default level 1.
//!
//! The `snap` crate is a port of Snappy 1.1.7. Its output is valid Snappy, but Snappy 1.2.1 looks for matches
//! differently and finds a few more of them, so pages come out about 0.4% smaller. This port gives the same bytes
//! as the C++ baseline. Decompression is the same for both versions and stays with `snap`.

/// `kBlockSize`: input is compressed in fragments of this size, each with a fresh hash table.
const BLOCK_SIZE: usize = 1 << 16;
/// `CompressionOptions::kMaxHashTableBits`: 15 in Snappy 1.2.1, where 1.1.7 had 14.
const MAX_HASH_TABLE_BITS: u32 = 15;
/// `CompressionOptions::kMaxHashTableSize`.
const MAX_HASH_TABLE_SIZE: usize = 1 << MAX_HASH_TABLE_BITS;
/// `CompressionOptions::kMinHashTableSize`.
const MIN_HASH_TABLE_SIZE: usize = 1 << 8;
/// `kInputMarginBytes`: the main loop stops this far from the end of a fragment.
const INPUT_MARGIN_BYTES: usize = 15;

const LITERAL: u8 = 0;
const COPY_1_BYTE_OFFSET: u8 = 1;
const COPY_2_BYTE_OFFSET: u8 = 2;

/// `snappy::RawCompress` with the default options. Returns `None` for input of 4 GiB or more, which Snappy's
/// 32-bit length header cannot describe.
pub fn compress(input: &[u8]) -> Option<Vec<u8>> {
    let length = u32::try_from(input.len()).ok()?;
    let mut out = Vec::with_capacity(max_compressed_length(input.len()));
    super::encoding::varint(&mut out, u64::from(length));
    let mut table = Box::new([0u16; MAX_HASH_TABLE_SIZE]);
    for fragment in input.chunks(BLOCK_SIZE) {
        let table_size = hash_table_size(fragment.len());
        table[..table_size].fill(0);
        compress_fragment(fragment, &mut table, table_size, &mut out);
    }
    Some(out)
}

/// `MaxCompressedLength`.
fn max_compressed_length(source_bytes: usize) -> usize {
    32 + source_bytes + source_bytes / 6
}

/// `CalculateTableSize`: the smallest power of two that holds the fragment, within the limits.
fn hash_table_size(input_size: usize) -> usize {
    input_size
        .clamp(MIN_HASH_TABLE_SIZE, MAX_HASH_TABLE_SIZE)
        .next_power_of_two()
}

/// `TableEntry` without a CRC instruction (the baseline leaves `SNAPPY_HAVE_NEON` off): the index of `bytes` in a
/// table of `table_size` entries.
#[inline(always)]
fn table_index(bytes: u32, table_size: usize) -> usize {
    let hash = 0x1e35_a7bd_u32.wrapping_mul(bytes) >> (31 - MAX_HASH_TABLE_BITS);
    // The last mask changes nothing (`table_size` is at most the maximum) but lets the compiler drop bounds checks.
    (hash as usize >> 1) & (table_size - 1) & (MAX_HASH_TABLE_SIZE - 1)
}

#[inline(always)]
fn load32(src: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(src[at..at + 4].try_into().expect("four bytes"))
}

#[inline(always)]
fn load64(src: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(src[at..at + 8].try_into().expect("eight bytes"))
}

/// `internal::CompressFragment`: compresses one fragment of at most [`BLOCK_SIZE`] bytes into `out`.
/// Only the first `table_size` entries of `table` are used; they must be zero.
fn compress_fragment(src: &[u8], table: &mut [u16; MAX_HASH_TABLE_SIZE], table_size: usize, out: &mut Vec<u8>) {
    debug_assert!(src.len() <= BLOCK_SIZE);
    let mut ip = 0;
    if src.len() >= INPUT_MARGIN_BYTES {
        let ip_limit = src.len() - INPUT_MARGIN_BYTES;
        'fragment: loop {
            // Look for a 4-byte match, starting one byte after where the last copy ended.
            let next_emit = ip;
            ip += 1;
            let mut skip: usize = 32;
            let mut found = None;
            // Right after a match, every one of the next 16 positions is tried.
            if ip + 16 <= ip_limit {
                for i in 0..16 {
                    let bytes = load32(src, ip + i);
                    let entry = &mut table[table_index(bytes, table_size)];
                    let candidate = usize::from(*entry);
                    *entry = (ip + i) as u16;
                    if load32(src, candidate) == bytes {
                        found = Some((ip + i, candidate));
                        break;
                    }
                }
                if found.is_none() {
                    ip += 16;
                    skip += 16;
                }
            }
            // Heuristic match skipping: the step grows by one for every 32 positions without a match.
            let candidate = match found {
                Some((at, candidate)) => {
                    ip = at;
                    candidate
                }
                None => loop {
                    let bytes = load32(src, ip);
                    let index = table_index(bytes, table_size);
                    let step = skip >> 5;
                    skip += step;
                    let next_ip = ip + step;
                    if next_ip > ip_limit {
                        ip = next_emit;
                        break 'fragment;
                    }
                    let candidate = usize::from(table[index]);
                    table[index] = ip as u16;
                    if load32(src, candidate) == bytes {
                        break candidate;
                    }
                    ip = next_ip;
                },
            };
            emit_literal(out, &src[next_emit..ip]);

            // Emit copies for as long as the bytes right after the last one match again.
            let mut candidate = candidate;
            loop {
                let base = ip;
                let matched = 4 + match_length(src, candidate + 4, ip + 4);
                ip += matched;
                emit_copy(out, base - candidate, matched);
                if ip >= ip_limit {
                    break 'fragment;
                }
                table[table_index(load32(src, ip - 1), table_size)] = (ip - 1) as u16;
                let bytes = load32(src, ip);
                let entry = &mut table[table_index(bytes, table_size)];
                candidate = usize::from(*entry);
                *entry = ip as u16;
                if bytes != load32(src, candidate) {
                    break;
                }
            }
        }
    }
    // emit_remainder
    if ip < src.len() {
        emit_literal(out, &src[ip..]);
    }
}

/// `FindMatchLength`: how many bytes at `s2` repeat those at `s1`, up to the end of `src`.
#[inline(always)]
fn match_length(src: &[u8], s1: usize, s2: usize) -> usize {
    let mut matched = 0;
    while s2 + matched + 8 <= src.len() {
        let diff = load64(src, s1 + matched) ^ load64(src, s2 + matched);
        if diff != 0 {
            return matched + (diff.trailing_zeros() / 8) as usize;
        }
        matched += 8;
    }
    while s2 + matched < src.len() && src[s1 + matched] == src[s2 + matched] {
        matched += 1;
    }
    matched
}

/// `EmitLiteral`.
fn emit_literal(out: &mut Vec<u8>, literal: &[u8]) {
    debug_assert!(!literal.is_empty());
    let n = literal.len() - 1;
    if n < 60 {
        out.push(LITERAL | ((n as u8) << 2));
    } else {
        let count = (n.ilog2() as usize >> 3) + 1;
        out.push(LITERAL | (((59 + count) as u8) << 2));
        out.extend_from_slice(&(n as u32).to_le_bytes()[..count]);
    }
    out.extend_from_slice(literal);
}

/// `EmitCopy`: copies longer than 64 bytes are split so that the last one is at least 4 bytes long.
fn emit_copy(out: &mut Vec<u8>, offset: usize, mut len: usize) {
    while len >= 68 {
        emit_copy_at_most_64(out, offset, 64);
        len -= 64;
    }
    if len > 64 {
        emit_copy_at_most_64(out, offset, 60);
        len -= 60;
    }
    emit_copy_at_most_64(out, offset, len);
}

/// `EmitCopyAtMost64`.
fn emit_copy_at_most_64(out: &mut Vec<u8>, offset: usize, len: usize) {
    debug_assert!((4..=64).contains(&len) && offset < 65536);
    if len < 12 && offset < 2048 {
        out.push(COPY_1_BYTE_OFFSET + (((len - 4) as u8) << 2) + (((offset >> 8) as u8) << 5));
        out.push(offset as u8);
    } else {
        out.push(COPY_2_BYTE_OFFSET + (((len - 1) as u8) << 2));
        out.extend_from_slice(&(offset as u16).to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::compress;

    fn round_trip(input: &[u8]) -> Vec<u8> {
        let compressed = compress(input).unwrap();
        let back = snap::raw::Decoder::new().decompress_vec(&compressed).unwrap();
        assert_eq!(back, input);
        compressed
    }

    /// A deterministic mix of text and numbers, like a Parquet page of strings.
    fn sample(len: usize) -> Vec<u8> {
        let words = [
            &b"furiously "[..],
            b"quickly ",
            b"regular ",
            b"deposits ",
            b"ironic ",
            b"carefully ",
        ];
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            if state.is_multiple_of(3) {
                out.extend_from_slice(&(state as u32).to_le_bytes());
            } else {
                out.extend_from_slice(words[(state >> 8) as usize % words.len()]);
            }
        }
        out.truncate(len);
        out
    }

    #[test]
    fn round_trips() {
        for len in (0..40).chain([255, 256, 257, 4096, 65535, 65536, 65537, 200_000]) {
            round_trip(&sample(len));
            round_trip(&vec![7u8; len]);
        }
    }

    /// Bytes the C++ baseline's Snappy 1.2.1 gives for the same input (`duckdb_snappy::RawCompress`). Snappy 1.1.7
    /// and the `snap` crate give 1697 bytes here.
    #[test]
    fn matches_snappy_1_2_1() {
        let compressed = round_trip(&sample(4000));
        assert_eq!(compressed.len(), GOLDEN_LEN);
        assert_eq!(fnv1a(&compressed), GOLDEN_FNV1A);
    }

    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        })
    }

    const GOLDEN_LEN: usize = 1693;
    const GOLDEN_FNV1A: u64 = 0xa77f_3bb3_9246_58e1;
}
