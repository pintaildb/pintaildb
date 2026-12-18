//! The bit-packed segments of 32-bit integers that the storage writes (`pintaildb-core/src/storage/bitpacking.rs`,
//! `BitpackedGroups` of `storage/compression.rs`), as far as the GPU reads them:
//!
//! ```text
//! segment:  [u64 end of metadata][group][group]...[pad to 8][entry of the last group]...[entry of group 0]
//! entry:    u32 = offset of the group in the segment | mode << 24
//! FOR:      [i32 frame of reference][u32 bit width w][2048 values of w bits, lowest bit first, in runs of 32]
//! CONSTANT: [i32 value]
//! ```
//!
//! A run of 32 values of `w` bits takes exactly `w` 32-bit words, and every group starts on a 4-byte boundary, so the
//! GPU reads a group as words. This module writes such segments (always FOR, which is what the storage writes for
//! scattered values), finds their groups as the CPU would hand them to the GPU ([`GroupRef`]), and decodes them on the
//! CPU, as the answer the kernels are checked against. Only 32-bit integers, for now.

/// Rows of a group (`BITPACKING_METADATA_GROUP_SIZE`).
pub const GROUP_ROWS: usize = 2048;
/// Values packed together (`BITPACKING_ALGORITHM_GROUP_SIZE`).
const RUN: usize = 32;
const HEADER_SIZE: usize = 8;
const ENTRY_SIZE: usize = 4;

pub const MODE_CONSTANT: u32 = 2;
pub const MODE_FOR: u32 = 5;

/// A group of a segment as the CPU hands it to the GPU: the block it is in, where in the block its bytes start, its
/// rows and its mode. The layout of `GroupRef` in `kernels.metal`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GroupRef {
    pub block: u32,
    pub offset: u32,
    pub rows: u32,
    pub mode: u32,
}

/// The bits `(max - min)` takes, as the storage's `minimum_bit_width` gives them for 32-bit integers.
fn bit_width(range: u32) -> u32 {
    32 - range.leading_zeros()
}

/// A FOR group of up to [`GROUP_ROWS`] values.
fn for_group(values: &[i32]) -> Vec<u8> {
    let minimum = values.iter().copied().min().unwrap_or(0);
    let maximum = values.iter().copied().max().unwrap_or(0);
    let width = bit_width(maximum.wrapping_sub(minimum) as u32);
    let words_len = values.len().next_multiple_of(RUN) * width as usize / 32;
    let mut words = vec![0u32; words_len + 1];
    if width > 0 {
        for (row, value) in values.iter().enumerate() {
            let delta = u64::from(value.wrapping_sub(minimum) as u32);
            let bit = row * width as usize;
            let (word, shift) = (bit / 32, bit % 32);
            let both = delta << shift;
            words[word] |= both as u32;
            words[word + 1] |= (both >> 32) as u32;
        }
    }
    words.truncate(words_len);
    let mut bytes = Vec::with_capacity(8 + words_len * 4);
    bytes.extend_from_slice(&minimum.to_le_bytes());
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
    bytes
}

/// `values` bit-packed into segments of at most `block_size` bytes, as the storage's `segments` cuts them: each with
/// its rows.
pub fn segments(values: &[i32], block_size: usize) -> Vec<(Vec<u8>, usize)> {
    let mut segments = Vec::new();
    let mut body = vec![0u8; HEADER_SIZE];
    let mut entries: Vec<u32> = Vec::new();
    let mut rows = 0;
    let finish = |body: &mut Vec<u8>, entries: &mut Vec<u32>, rows: &mut usize, out: &mut Vec<(Vec<u8>, usize)>| {
        body.resize(body.len().next_multiple_of(8), 0);
        for entry in entries.iter().rev() {
            body.extend_from_slice(&entry.to_le_bytes());
        }
        let end = body.len() as u64;
        body[..HEADER_SIZE].copy_from_slice(&end.to_le_bytes());
        out.push((std::mem::replace(body, vec![0u8; HEADER_SIZE]), *rows));
        entries.clear();
        *rows = 0;
    };
    for chunk in values.chunks(GROUP_ROWS) {
        let group = for_group(chunk);
        let free = block_size - entries.len() * ENTRY_SIZE - body.len();
        if group.len().next_multiple_of(8) + ENTRY_SIZE + HEADER_SIZE > free && rows > 0 {
            finish(&mut body, &mut entries, &mut rows, &mut segments);
        }
        entries.push(body.len() as u32 | MODE_FOR << 24);
        body.extend_from_slice(&group);
        rows += chunk.len();
    }
    if rows > 0 {
        finish(&mut body, &mut entries, &mut rows, &mut segments);
    }
    segments
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| format!("a bitpacked segment ends before byte {}", at + 4))
}

/// The groups of a segment of `count` rows that sits at the start of block `block`, read from its metadata as
/// `BitpackedGroups` reads them.
pub fn group_refs(segment: &[u8], count: usize, block: u32) -> Result<Vec<GroupRef>, String> {
    let group_count = count.div_ceil(GROUP_ROWS);
    let end = u64::from(u32_at(segment, 0)?) | u64::from(u32_at(segment, 4)?) << 32;
    let table = (end as usize)
        .checked_sub(group_count * ENTRY_SIZE)
        .filter(|&start| start >= HEADER_SIZE)
        .ok_or("the metadata of a bitpacked segment is outside it")?;
    (0..group_count)
        .map(|index| {
            let entry = u32_at(segment, table + (group_count - 1 - index) * ENTRY_SIZE)?;
            let (offset, mode) = (entry & 0xFF_FFFF, entry >> 24);
            if !(offset as usize).is_multiple_of(4) || offset as usize >= table {
                return Err(format!("group {index} of a bitpacked segment starts at {offset}"));
            }
            Ok(GroupRef {
                block,
                offset,
                rows: GROUP_ROWS.min(count - index * GROUP_ROWS) as u32,
                mode,
            })
        })
        .collect()
}

/// The values of a group, decoded on the CPU from the block it is in.
pub fn decode(block: &[u8], group: GroupRef) -> Result<Vec<i32>, String> {
    let at = group.offset as usize;
    let first = u32_at(block, at)? as i32;
    match group.mode {
        MODE_CONSTANT => Ok(vec![first; group.rows as usize]),
        MODE_FOR => {
            let width = u32_at(block, at + 4)? as usize;
            if width > 32 {
                return Err(format!("a bit width of {width} for 32-bit values"));
            }
            let mask = if width == 32 {
                u64::from(u32::MAX)
            } else {
                (1u64 << width) - 1
            };
            (0..group.rows as usize)
                .map(|row| {
                    let bit = row * width;
                    let (word, shift) = (at + 8 + bit / 32 * 4, bit % 32);
                    let mut both = u64::from(u32_at(block, word)?);
                    if shift + width > 32 {
                        both |= u64::from(u32_at(block, word + 4)?) << 32;
                    }
                    Ok(first.wrapping_add(((both >> shift) & mask) as u32 as i32))
                })
                .collect()
        }
        mode => Err(format!("bitpacking mode {mode} is not read here")),
    }
}

/// The bytes of a storage block's data (256 KiB less its checksum), which a segment fills at most.
pub const BLOCK_SIZE: usize = 256 * 1024 - 8;
/// The bytes each block takes in [`Blocks`]: whole pages, so a GPU can be given each block on its own.
pub const BLOCK_SLOT: usize = 256 * 1024;

/// Bit-packed segments of a column, one at the start of each block, as the buffer manager would have them pinned:
/// blocks of [`BLOCK_SLOT`] bytes after one another in a page-aligned region, and the groups of all of them.
pub struct Blocks {
    region: Vec<u8>,
    offset: usize,
    count: usize,
    pub groups: Vec<GroupRef>,
    pub rows: usize,
    /// the bytes of the segments, without the rest of their blocks
    pub segment_bytes: usize,
}

impl Blocks {
    pub fn new(values: &[i32]) -> Result<Self, String> {
        let segments = segments(values, BLOCK_SIZE);
        let (mut region, offset, _) = crate::page_aligned::<u8>(segments.len() * BLOCK_SLOT);
        let mut groups = Vec::new();
        let mut segment_bytes = 0;
        for (index, (segment, rows)) in segments.iter().enumerate() {
            let start = offset + index * BLOCK_SLOT;
            region[start..start + segment.len()].copy_from_slice(segment);
            groups.extend(group_refs(segment, *rows, index as u32)?);
            segment_bytes += segment.len();
        }
        Ok(Self {
            region,
            offset,
            count: segments.len(),
            groups,
            rows: values.len(),
            segment_bytes,
        })
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// Every block, after one another: [`Self::count`] times [`BLOCK_SLOT`] bytes, page-aligned.
    pub fn region(&self) -> &[u8] {
        &self.region[self.offset..self.offset + self.count * BLOCK_SLOT]
    }

    /// Block `index`, all [`BLOCK_SLOT`] bytes of it.
    pub fn block(&self, index: usize) -> &[u8] {
        let start = self.offset + index * BLOCK_SLOT;
        &self.region[start..start + BLOCK_SLOT]
    }

    /// The sum of every value, decoded on the CPU by `threads` threads.
    pub fn sum(&self, threads: usize) -> Result<i64, String> {
        let per = self.groups.len().div_ceil(threads.max(1)).max(1);
        std::thread::scope(|scope| {
            let parts: Vec<_> = self
                .groups
                .chunks(per)
                .map(|groups| {
                    scope.spawn(move || {
                        groups
                            .iter()
                            .map(|&g| sum(self.block(g.block as usize), g))
                            .sum::<Result<i64, String>>()
                    })
                })
                .collect();
            parts
                .into_iter()
                .map(|p| p.join().expect("a summing thread panicked"))
                .sum()
        })
    }
}

/// The sum of a group's values, decoded on the CPU without keeping them: the CPU's side of the G0 comparison. The
/// group is checked as [`decode`] checks it.
pub fn sum(block: &[u8], group: GroupRef) -> Result<i64, String> {
    let at = group.offset as usize;
    let first = u32_at(block, at)?;
    let rows = group.rows as usize;
    match group.mode {
        MODE_CONSTANT => Ok(i64::from(first as i32) * rows as i64),
        MODE_FOR => {
            let width = u32_at(block, at + 4)? as usize;
            if width > 32 {
                return Err(format!("a bit width of {width} for 32-bit values"));
            }
            let words_len = rows.next_multiple_of(RUN) * width / 32;
            let packed = block
                .get(at + 8..at + 8 + words_len * 4)
                .ok_or("a bitpacked group ends past its block")?;
            let mask = if width == 32 {
                u64::from(u32::MAX)
            } else {
                (1u64 << width) - 1
            };
            let word = |i: usize| {
                packed
                    .get(i * 4..i * 4 + 4)
                    .map_or(0, |b| u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
            };
            let mut total = 0i64;
            for row in 0..rows {
                let bit = row * width;
                let (index, shift) = (bit / 32, bit % 32);
                let both = word(index) | word(index + 1) << 32;
                total += i64::from(first.wrapping_add(((both >> shift) & mask) as u32) as i32);
            }
            Ok(total)
        }
        mode => Err(format!("bitpacking mode {mode} is not read here")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block size like the storage's (256 KiB less the checksum).
    const BLOCK: usize = 256 * 1024 - 8;

    fn values(n: usize, modulus: i64, offset: i64) -> Vec<i32> {
        (0..n as i64)
            .map(|i| ((i * 104_729 + 13) % modulus + offset) as i32)
            .collect()
    }

    fn round_trip(values: &[i32]) {
        let mut decoded = Vec::new();
        for (block, (segment, rows)) in segments(values, BLOCK).iter().enumerate() {
            assert!(segment.len() <= BLOCK);
            for group in group_refs(segment, *rows, block as u32).unwrap() {
                let values = decode(segment, group).unwrap();
                assert_eq!(
                    sum(segment, group).unwrap(),
                    values.iter().map(|&v| i64::from(v)).sum::<i64>()
                );
                decoded.extend(values);
            }
        }
        assert_eq!(decoded, values);
    }

    #[test]
    fn widths_from_0_to_32_read_back() {
        round_trip(&[7; 5000]);
        for modulus in [2, 3, 100, 1 << 10, 1_000_000, 1 << 30] {
            round_trip(&values(10_000, modulus, -17));
        }
        round_trip(&[i32::MIN, i32::MAX, 0, -1, 1].repeat(1000));
    }

    #[test]
    fn segments_fill_blocks_and_end_on_a_partial_group() {
        let values = values(1_000_000 + 77, 1_000_000, 0);
        let segments = segments(&values, BLOCK);
        assert!(segments.len() > 1);
        assert_eq!(segments.iter().map(|(_, rows)| rows).sum::<usize>(), values.len());
        round_trip(&values);
    }

    #[test]
    fn groups_start_on_words() {
        for (segment, rows) in segments(&values(100_000, 100, 0), BLOCK) {
            for group in group_refs(&segment, rows, 0).unwrap() {
                assert_eq!(group.offset % 4, 0);
                assert_eq!(group.mode, MODE_FOR);
            }
        }
    }

    #[test]
    fn a_broken_table_is_an_error() {
        let (mut segment, rows) = segments(&values(5000, 100, 0), BLOCK).remove(0);
        segment[..8].copy_from_slice(&4u64.to_le_bytes());
        assert!(group_refs(&segment, rows, 0).is_err());
    }
}
