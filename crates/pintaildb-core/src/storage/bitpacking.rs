// Ported from cpp-baseline/src/storage/compression/bitpacking.cpp and
// cpp-baseline/src/include/pintaildb/common/bitpacking.hpp @ rust-port-baseline
//
//! `BitpackingState`: groups of 2048 values, each stored as a constant, a constant delta, packed
//! deltas or packed differences to a frame of reference, as C++ decides it. The same decisions give
//! the size `BitpackingFinalAnalyze` scores a column with and the segments it is written as.
//!
//! Values are kept as their raw bits; `Kind` says how wide their type is and whether it is signed,
//! so the arithmetic of the type (`T`) and of its signed counterpart (`T_S`) can be done on them,
//! with the overflow checks of `TrySubtractOperator`.

use super::encode::Encoded;

/// `BITPACKING_METADATA_GROUP_SIZE`.
pub const GROUP_ROWS: usize = 2048;
/// `BITPACKING_ALGORITHM_GROUP_SIZE`.
const ALGORITHM_GROUP: usize = 32;
/// `BITPACKING_HEADER_SIZE`.
const HEADER_SIZE: usize = 8;
/// `sizeof(bitpacking_metadata_encoded_t)`.
const METADATA_SIZE: usize = 4;
/// `AlignValue(sizeof(bitpacking_width_t))`.
const ALIGNED_WIDTH_SIZE: usize = 8;

const MODE_CONSTANT: u32 = 2;
const MODE_CONSTANT_DELTA: u32 = 3;
const MODE_DELTA_FOR: u32 = 4;
const MODE_FOR: u32 = 5;

/// `BitpackingMode`, as `force_bitpacking_mode` sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Auto,
    Constant,
    ConstantDelta,
    DeltaFor,
    For,
}

impl Mode {
    /// `EnumUtil::FromString<BitpackingMode>`; anything else is AUTO.
    pub fn parse(text: &str) -> Self {
        match text.to_lowercase().as_str() {
            "constant" => Self::Constant,
            "constant_delta" => Self::ConstantDelta,
            "delta_for" => Self::DeltaFor,
            "for" => Self::For,
            _ => Self::Auto,
        }
    }
}

/// The type of the values: its width in bytes, and whether it is signed.
#[derive(Debug, Clone, Copy)]
pub struct Kind {
    pub width: usize,
    pub signed: bool,
}

impl Kind {
    fn bits(self) -> u32 {
        self.width as u32 * 8
    }

    fn mask(self) -> u128 {
        if self.bits() == 128 {
            u128::MAX
        } else {
            (1u128 << self.bits()) - 1
        }
    }

    /// The value of raw bits as a signed number of the width (`T_S`).
    fn as_signed(self, raw: u128) -> i128 {
        let bits = self.bits();
        if bits == 128 {
            return raw as i128;
        }
        let shift = 128 - bits;
        ((raw << shift) as i128) >> shift
    }

    /// Whether `a < b` in the type `T`.
    fn less(self, a: u128, b: u128) -> bool {
        if self.signed {
            self.as_signed(a) < self.as_signed(b)
        } else {
            a < b
        }
    }

    /// The bounds of `T_S`.
    fn signed_bounds(self) -> (i128, i128) {
        let bits = self.bits();
        if bits == 128 {
            (i128::MIN, i128::MAX)
        } else {
            (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
        }
    }

    /// `TrySubtractOperator` in `T_S`.
    fn signed_sub(self, a: i128, b: i128) -> Option<i128> {
        let (low, high) = self.signed_bounds();
        a.checked_sub(b).filter(|result| (low..=high).contains(result))
    }

    /// `TrySubtractOperator` in `T`: the difference as raw bits.
    fn sub(self, a: u128, b: u128) -> Option<u128> {
        if self.signed {
            self.signed_sub(self.as_signed(a), self.as_signed(b))
                .map(|d| d as u128 & self.mask())
        } else {
            a.checked_sub(b)
        }
    }

    /// `GetEffectiveWidth`: a width this close to that of the type takes all of it.
    fn effective_width(self, width: u32) -> u32 {
        if width + self.width as u32 > self.bits() {
            self.bits()
        } else {
            width
        }
    }

    /// `MinimumBitWidth<T, is_signed>` of a single value (both its minimum and maximum).
    fn minimum_bit_width(self, raw: u128, is_signed: bool) -> u32 {
        let mut value: u128 = if is_signed {
            let signed = self.as_signed(raw);
            if signed == self.signed_bounds().0 {
                return self.bits();
            }
            signed.unsigned_abs()
        } else if self.signed {
            // the loop shifts the signed value: a negative one never becomes zero
            let signed = self.as_signed(raw);
            if signed < 0 {
                return self.bits();
            }
            signed as u128
        } else {
            raw
        };
        if value == 0 {
            return 0;
        }
        let mut width = u32::from(is_signed);
        while value != 0 {
            width += 1;
            value >>= 1;
        }
        self.effective_width(width)
    }
}

/// `GetRequiredSize`.
fn required_size(count: usize, width: u32) -> usize {
    count.next_multiple_of(ALGORITHM_GROUP) * width as usize / 8
}

/// `PackBuffer`: `width` bits of each value, after one another from the lowest bit, in groups of
/// 32 values (the last one filled up with zeros).
pub(super) fn pack(values: &[u128], width: u32) -> Vec<u8> {
    if width <= u64::BITS {
        let mut packed = Vec::new();
        pack_words(values.iter().map(|value| *value as u64), width, &mut packed);
        return packed;
    }
    let size = required_size(values.len(), width);
    let width = width as usize;
    let mask = if width >= 128 { u128::MAX } else { (1u128 << width) - 1 };
    // the bits of each value in turn from the lowest, a word at a time: a value spans up to three words
    let mut words = vec![0u64; (values.len() * width).div_ceil(64) + 2];
    for (row, value) in values.iter().enumerate() {
        let value = value & mask;
        let (word, offset) = ((row * width) / 64, (row * width) % 64);
        let low = value << offset;
        words[word] |= low as u64;
        words[word + 1] |= (low >> 64) as u64;
        if offset > 0 {
            words[word + 2] |= (value >> (128 - offset)) as u64;
        }
    }
    let mut packed: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    packed.truncate(size);
    packed.resize(size, 0);
    packed
}

/// `pack` for widths of up to 64 bits, at the end of `out`: the bits gather in a buffer of two words, whose lower one is
/// written when full.
pub(super) fn pack_words(values: impl ExactSizeIterator<Item = u64>, width: u32, out: &mut Vec<u8>) {
    debug_assert!(width <= u64::BITS);
    let end = out.len() + required_size(values.len(), width);
    if width > 0 {
        out.reserve((end - out.len()).next_multiple_of(8));
        let mask = u64::MAX >> (u64::BITS - width);
        let (mut buffer, mut filled) = (0u128, 0);
        for value in values {
            buffer |= u128::from(value & mask) << filled;
            filled += width;
            if filled >= u64::BITS {
                out.extend_from_slice(&(buffer as u64).to_le_bytes());
                buffer >>= u64::BITS;
                filled -= u64::BITS;
            }
        }
        out.extend_from_slice(&(buffer as u64).to_le_bytes()[..filled.div_ceil(8) as usize]);
    }
    out.resize(end, 0);
}

/// A group as it is stored: its mode, its bytes, and what `total_size` counts for it.
#[derive(Debug)]
pub struct Group {
    pub mode: u32,
    pub bytes: Vec<u8>,
    pub analyzed_size: usize,
    pub rows: usize,
}

/// `flush_group` for types of up to 64 bits. A signed value is extended to 64 bits, an unsigned one is its bits.
fn flush_words(values: &[i64], valid: &[bool], kind: Kind, mode: Mode, deltas: &mut Vec<i64>) -> Option<Group> {
    let width = kind.width;
    let raw = |value: i64| value.to_le_bytes()[..width].to_vec();
    let rows = values.len();
    let all_valid = valid.iter().all(|v| *v);
    let all_invalid = !valid.iter().any(|v| *v);
    let (low, high) = kind.signed_bounds();
    let (low, high) = (low as i64, high as i64);
    // the bounds of the valid rows, from the largest value of the type and the smallest
    fn bounds<T: Ord + Copy>(values: impl Iterator<Item = T>, start: (T, T)) -> (T, T) {
        values.fold(start, |(minimum, maximum), value| {
            (minimum.min(value), maximum.max(value))
        })
    }
    let valid_values = || {
        values
            .iter()
            .zip(valid)
            .filter(|(_, valid)| **valid)
            .map(|(value, _)| *value)
    };
    let (minimum, maximum) = if kind.signed {
        if all_valid {
            bounds(values.iter().copied(), (high, low))
        } else {
            bounds(valid_values(), (high, low))
        }
    } else {
        let start = (kind.mask() as u64, 0);
        let (minimum, maximum) = if all_valid {
            bounds(values.iter().map(|value| *value as u64), start)
        } else {
            bounds(valid_values().map(|value| value as u64), start)
        };
        (minimum as i64, maximum as i64)
    };
    if (all_invalid || maximum == minimum) && matches!(mode, Mode::Auto | Mode::Constant) {
        return Some(Group {
            mode: MODE_CONSTANT,
            bytes: raw(maximum),
            analyzed_size: width + METADATA_SIZE,
            rows,
        });
    }
    // `TrySubtractOperator` in `T_S`
    let signed_sub = |a: i64, b: i64| a.checked_sub(b).filter(|result| (low..=high).contains(result));
    // `CalculateFORStats`
    let min_max_diff = if kind.signed {
        signed_sub(maximum, minimum).map(|difference| difference as u64)
    } else {
        (maximum as u64).checked_sub(minimum as u64)
    };
    let can_do_for = min_max_diff.is_some();
    let min_max_diff = min_max_diff.unwrap_or(0);

    // `CalculateDeltaStats`
    let delta = (|| {
        if !kind.signed && maximum as u64 > high as u64 || rows < 2 || !all_valid {
            return None;
        }
        deltas.clear();
        deltas.push(0);
        // below 0 once a difference has left the 64 bits
        let mut overflow = 0;
        deltas.extend(values.iter().zip(&values[1..]).map(|(previous, value)| {
            let difference = value.wrapping_sub(*previous);
            overflow |= (value ^ previous) & (value ^ difference);
            difference
        }));
        let (minimum_delta, maximum_delta) = bounds(deltas[1..].iter().copied(), (i64::MAX, i64::MIN));
        if overflow < 0 || minimum_delta < low || maximum_delta > high {
            return None;
        }
        deltas[0] = minimum_delta;
        let min_max_delta_diff = signed_sub(maximum_delta, minimum_delta)?;
        let delta_offset = signed_sub(values[0], minimum_delta)?;
        Some((minimum_delta, maximum_delta, min_max_delta_diff, delta_offset))
    })();

    if let Some((minimum_delta, maximum_delta, min_max_delta_diff, delta_offset)) = delta {
        if maximum_delta == minimum_delta && !matches!(mode, Mode::For | Mode::DeltaFor) {
            let mut bytes = raw(values[0]);
            bytes.extend(raw(maximum_delta));
            return Some(Group {
                mode: MODE_CONSTANT_DELTA,
                bytes,
                analyzed_size: 2 * width + METADATA_SIZE,
                rows,
            });
        }
        let delta_width = kind.minimum_bit_width(min_max_delta_diff as u128, false);
        let regular_width = kind.minimum_bit_width(u128::from(min_max_diff), kind.signed);
        let prefer_for = can_do_for && delta_width >= regular_width;
        if !prefer_for && mode != Mode::For {
            let mut bytes = raw(minimum_delta);
            bytes.extend(raw(i64::from(delta_width)));
            bytes.extend(raw(delta_offset));
            let packed = deltas.iter().map(|delta| delta.wrapping_sub(minimum_delta) as u64);
            pack_words(packed, delta_width, &mut bytes);
            return Some(Group {
                mode: MODE_DELTA_FOR,
                bytes,
                analyzed_size: width + ALIGNED_WIDTH_SIZE + width + required_size(rows, delta_width),
                rows,
            });
        }
    }
    if can_do_for {
        let for_width = kind.minimum_bit_width(u128::from(min_max_diff), false);
        let mut bytes = raw(minimum);
        bytes.extend(raw(i64::from(for_width)));
        if all_valid {
            let packed = values.iter().map(|value| value.wrapping_sub(minimum) as u64);
            pack_words(packed, for_width, &mut bytes);
        } else {
            // the rows that are NULL hold whatever was there; the minimum packs as nothing
            let packed = values.iter().zip(valid).map(
                |(value, valid)| {
                    if *valid { value.wrapping_sub(minimum) as u64 } else { 0 }
                },
            );
            pack_words(packed, for_width, &mut bytes);
        }
        return Some(Group {
            mode: MODE_FOR,
            bytes,
            analyzed_size: required_size(rows, for_width) + width + ALIGNED_WIDTH_SIZE,
            rows,
        });
    }
    None
}

/// The values of a group for `flush_words`.
fn read_words(data: &[u8], kind: Kind, words: &mut Vec<i64>) {
    macro_rules! read {
        ($t:ty) => {{
            let (values, _) = data.as_chunks::<{ size_of::<$t>() }>();
            words.extend(values.iter().map(|bytes| <$t>::from_le_bytes(*bytes) as i64));
        }};
    }
    words.clear();
    match (kind.width, kind.signed) {
        (1, true) => read!(i8),
        (1, false) => read!(u8),
        (2, true) => read!(i16),
        (2, false) => read!(u16),
        (4, true) => read!(i32),
        (4, false) => read!(u32),
        (8, _) => read!(i64),
        (width, _) => unreachable!("a value of {width} bytes in a word"),
    }
}

/// `BitpackingState::Flush` of one group. `None` where the group can't be bitpacked. Types of up to 64 bits take
/// `flush_words`, which gives the same.
fn flush_group(values: &[u128], valid: &[bool], kind: Kind, mode: Mode) -> Option<Group> {
    let width = kind.width;
    let raw = |value: u128| value.to_le_bytes()[..width].to_vec();
    let rows = values.len();
    let all_valid = valid.iter().all(|v| *v);
    let all_invalid = !valid.iter().any(|v| *v);
    // `Reset`: the minimum starts at the largest value of the type and the maximum at the smallest
    let (type_min, type_max) = if kind.signed {
        let (low, high) = kind.signed_bounds();
        (low as u128 & kind.mask(), high as u128 & kind.mask())
    } else {
        (0, kind.mask())
    };
    let (mut minimum, mut maximum) = (type_max, type_min);
    for (value, _) in values.iter().zip(valid).filter(|(_, valid)| **valid) {
        if kind.less(*value, minimum) {
            minimum = *value;
        }
        if kind.less(maximum, *value) {
            maximum = *value;
        }
    }
    if (all_invalid || maximum == minimum) && matches!(mode, Mode::Auto | Mode::Constant) {
        return Some(Group {
            mode: MODE_CONSTANT,
            bytes: raw(maximum),
            analyzed_size: width + METADATA_SIZE,
            rows,
        });
    }
    // `CalculateFORStats`
    let min_max_diff = kind.sub(maximum, minimum);
    let can_do_for = min_max_diff.is_some();
    let min_max_diff = min_max_diff.unwrap_or(0);

    // `CalculateDeltaStats`
    let delta = (|| {
        if !kind.signed && maximum > kind.signed_bounds().1 as u128 {
            return None;
        }
        if rows < 2 || !all_valid {
            return None;
        }
        let signed: Vec<i128> = values.iter().map(|v| kind.as_signed(*v)).collect();
        let mut deltas = Vec::with_capacity(rows);
        let mut previous = 0i128;
        for value in &signed {
            deltas.push(kind.signed_sub(*value, previous)?);
            previous = *value;
        }
        let maximum_delta = *deltas[1..].iter().max().expect("two rows");
        let minimum_delta = *deltas[1..].iter().min().expect("two rows");
        deltas[0] = minimum_delta;
        let min_max_delta_diff = kind.signed_sub(maximum_delta, minimum_delta)?;
        let delta_offset = kind.signed_sub(signed[0], minimum_delta)?;
        Some((deltas, minimum_delta, maximum_delta, min_max_delta_diff, delta_offset))
    })();

    if let Some((deltas, minimum_delta, maximum_delta, min_max_delta_diff, delta_offset)) = delta {
        if maximum_delta == minimum_delta && !matches!(mode, Mode::For | Mode::DeltaFor) {
            let mut bytes = raw(values[0]);
            bytes.extend(raw(maximum_delta as u128 & kind.mask()));
            return Some(Group {
                mode: MODE_CONSTANT_DELTA,
                bytes,
                analyzed_size: 2 * width + METADATA_SIZE,
                rows,
            });
        }
        let delta_width = kind.minimum_bit_width(min_max_delta_diff as u128 & kind.mask(), false);
        let regular_width = kind.minimum_bit_width(min_max_diff, kind.signed);
        let prefer_for = can_do_for && delta_width >= regular_width;
        if !prefer_for && mode != Mode::For {
            let packed: Vec<u128> = deltas
                .iter()
                .map(|d| (*d as u128).wrapping_sub(minimum_delta as u128) & kind.mask())
                .collect();
            let mut bytes = raw(minimum_delta as u128 & kind.mask());
            bytes.extend(raw(u128::from(delta_width)));
            bytes.extend(raw(delta_offset as u128 & kind.mask()));
            bytes.extend(pack(&packed, delta_width));
            return Some(Group {
                mode: MODE_DELTA_FOR,
                bytes,
                analyzed_size: width + ALIGNED_WIDTH_SIZE + width + required_size(rows, delta_width),
                rows,
            });
        }
    }
    if can_do_for {
        let for_width = kind.minimum_bit_width(min_max_diff, false);
        // the rows that are NULL hold whatever was there; the minimum packs as nothing
        let packed: Vec<u128> = values
            .iter()
            .zip(valid)
            .map(|(value, valid)| {
                if *valid {
                    value.wrapping_sub(minimum) & kind.mask()
                } else {
                    0
                }
            })
            .collect();
        let mut bytes = raw(minimum);
        bytes.extend(raw(u128::from(for_width)));
        bytes.extend(pack(&packed, for_width));
        return Some(Group {
            mode: MODE_FOR,
            bytes,
            analyzed_size: required_size(rows, for_width) + width + ALIGNED_WIDTH_SIZE,
            rows,
        });
    }
    None
}

/// The groups a column is bitpacked as, or `None` where bitpacking can't store it (`BitpackingAnalyze`
/// failing). `data` holds the values of the rows, `width` bytes each.
pub fn groups(data: &[u8], valid: &[bool], kind: Kind, mode: Mode, block_size: usize) -> Option<Vec<Group>> {
    // the groups can be larger than a block: then bitpacking is out, conservatively by a factor 2
    if kind.width * GROUP_ROWS * 2 > block_size {
        return None;
    }
    let width = kind.width;
    let mut result = Vec::with_capacity(valid.len().div_ceil(GROUP_ROWS));
    let (mut words, mut deltas) = (Vec::new(), Vec::new());
    for (chunk, valid) in data.chunks(GROUP_ROWS * width).zip(valid.chunks(GROUP_ROWS)) {
        if width <= 8 {
            read_words(chunk, kind, &mut words);
            result.push(flush_words(&words, valid, kind, mode, &mut deltas)?);
            continue;
        }
        let values: Vec<u128> = chunk
            .chunks_exact(width)
            .map(|bytes| {
                let mut value = [0u8; 16];
                value[..width].copy_from_slice(bytes);
                u128::from_le_bytes(value)
            })
            .collect();
        result.push(flush_group(&values, valid, kind, mode)?);
    }
    Some(result)
}

/// `BitpackingFinalAnalyze`: the `total_size` of the groups.
pub fn analyzed_size(groups: &[Group]) -> usize {
    groups.iter().map(|group| group.analyzed_size).sum()
}

/// `BitpackingCompressionState`: the groups after one another in segments, each with, from the back
/// of the block, where each group starts and its mode; a segment ends where the next group no longer
/// fits (`CanStore`), and is compacted with its metadata next to its data (`FlushSegment`).
pub fn segments(groups: Vec<Group>, block_size: usize) -> Vec<Encoded> {
    let mut segments = Vec::new();
    let mut body = vec![0u8; HEADER_SIZE];
    let mut entries: Vec<u32> = Vec::new();
    let mut rows = 0;
    let finish = |body: &mut Vec<u8>, entries: &mut Vec<u32>, rows: &mut usize, segments: &mut Vec<Encoded>| {
        let metadata_at = body.len().next_multiple_of(8);
        body.resize(metadata_at, 0);
        for entry in entries.iter().rev() {
            body.extend_from_slice(&entry.to_le_bytes());
        }
        let end = body.len() as u64;
        body[..HEADER_SIZE].copy_from_slice(&end.to_le_bytes());
        segments.push((std::mem::replace(body, vec![0u8; HEADER_SIZE]), *rows));
        entries.clear();
        *rows = 0;
    };
    for group in groups {
        // `CanStore`: the data aligned, and one more entry of metadata, below the header
        let free = block_size - entries.len() * METADATA_SIZE - body.len();
        if group.bytes.len().next_multiple_of(8) + METADATA_SIZE + HEADER_SIZE > free && rows > 0 {
            finish(&mut body, &mut entries, &mut rows, &mut segments);
        }
        entries.push(body.len() as u32 | group.mode << 24);
        body.extend_from_slice(&group.bytes);
        rows += group.rows;
    }
    if rows > 0 {
        finish(&mut body, &mut entries, &mut rows, &mut segments);
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes_of(values: &[i64]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    const BIGINT: Kind = Kind { width: 8, signed: true };

    /// Where lists end, as a LIST column stores it: over several segments, and past 2^32 and 2^53 elements.
    #[test]
    fn ends_of_lists_come_back() {
        use crate::storage::compression::{bitpacking_rows, scan_bitpacking, scan_rle};
        use crate::storage::encode::encode_rle;
        const UBIGINT: Kind = Kind {
            width: 8,
            signed: false,
        };
        const BLOCK: usize = 262144 - 8;
        let rows = 122_880u64;
        let ends = |length: &dyn Fn(u64) -> u64| -> Vec<u8> {
            let ends = (0..rows).scan(0u64, |end, row| {
                *end += length(row);
                Some(*end)
            });
            ends.flat_map(u64::to_le_bytes).collect()
        };
        let cases: [(&str, Vec<u8>); 6] = [
            ("short", ends(&|row| row * 7919 % 11)),
            ("equal", ends(&|_| 3)),
            ("empty", ends(&|_| 0)),
            ("one huge", ends(&|row| if row == 70_000 { 1 << 40 } else { row % 2 })),
            ("past 32 bits", ends(&|row| 100_000 + row % 7)),
            ("past 53 bits", ends(&|row| (1 << 37) + row * 791_929 % 1_000_003)),
        ];
        for (what, data) in cases {
            let valid = vec![true; rows as usize];
            let groups = groups(&data, &valid, UBIGINT, Mode::Auto, BLOCK).expect(what);
            let packed = segments(groups, BLOCK);
            assert!(packed.iter().all(|(bytes, _)| bytes.len() <= BLOCK), "{what}");
            let (mut all, mut firsts, mut at) = (Vec::new(), Vec::new(), 0);
            for (bytes, count) in &packed {
                scan_bitpacking(bytes, *count, 8, &mut all).unwrap();
                // the first and the last of each segment, read alone
                firsts.clear();
                bitpacking_rows(bytes, *count, 8, &[0, *count as u32 - 1], &mut firsts).unwrap();
                assert_eq!(firsts[..8], data[at..at + 8], "{what}");
                at += count * 8;
                assert_eq!(firsts[8..], data[at - 8..at], "{what}");
            }
            assert!(all == data, "{what}, packed");
            if what == "past 53 bits" {
                assert!(packed.len() > 1, "one segment");
            }
            let mut all = Vec::new();
            for (bytes, count) in encode_rle(&data, 8, BLOCK) {
                scan_rle(&bytes, count, 8, &mut all).unwrap();
            }
            assert!(all == data, "{what}, run lengths");
        }
    }

    #[test]
    fn selected_rows_read_as_the_segment_decoded() {
        use crate::storage::compression::{scan_bitpacking, select_bitpacking_rows};
        let rows = 5000;
        let columns: Vec<(&str, Vec<i64>)> = vec![
            ("constant", vec![-7; rows]),
            ("constant delta", (0..rows as i64).map(|i| 3 * i - 1000).collect()),
            ("delta for", (0..rows as i64).map(|i| i * 1000 + i % 3).collect()),
            ("for, 4 bits", (0..rows as i64).map(|i| (i * 7919) % 13).collect()),
            (
                "for, 31 bits",
                (0..rows as i64).map(|i| (i * 2654435761) % 1_500_000_000 - 7).collect(),
            ),
            (
                "for, 57 bits",
                (0..rows as i64)
                    .map(|i| (i * 2654435761) % (1 << 56) - (1 << 55))
                    .collect(),
            ),
            (
                "for, 64 bits",
                (0..rows as i64)
                    .map(|i| if i % 2 == 0 { i64::MIN + i } else { i64::MAX - i })
                    .collect(),
            ),
        ];
        let selections: Vec<(&str, Vec<u32>)> = vec![
            ("all", (0..rows as u32).collect()),
            (
                "all but every 70th",
                (0..rows as u32).filter(|row| row % 70 != 5).collect(),
            ),
            ("every 3rd", (0..rows as u32).step_by(3).collect()),
            // fewer than one a run: read one by one
            ("every 37th", (0..rows as u32).step_by(37).collect()),
            ("the edges of the groups", vec![0, 31, 32, 2047, 2048, 4095, 4096, 4999]),
            ("none", vec![]),
        ];
        let mut modes = std::collections::BTreeSet::new();
        for width in [1usize, 2, 4, 8] {
            let kind = Kind { width, signed: true };
            for (name, values) in &columns {
                // the values in the type's range
                let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()[..width].to_vec()).collect();
                let Some(groups) = groups(&bytes, &vec![true; rows], kind, Mode::Auto, 262144) else {
                    continue;
                };
                modes.extend(groups.iter().map(|group| group.mode));
                let segments = segments(groups, 262144);
                assert_eq!(segments.len(), 1, "{name}");
                let (segment, count) = &segments[0];
                let mut decoded = Vec::new();
                scan_bitpacking(segment, *count, width, &mut decoded).unwrap();
                for (selection, keep) in &selections {
                    let mut selected = vec![0u8; keep.len() * width];
                    select_bitpacking_rows(segment, *count, width, keep, 0, &mut selected).unwrap();
                    // the same rows given as offsets from another row
                    let shifted: Vec<u32> = keep.iter().map(|&row| row.wrapping_sub(100)).collect();
                    let mut again = vec![0u8; keep.len() * width];
                    select_bitpacking_rows(segment, *count, width, &shifted, 100, &mut again).unwrap();
                    assert_eq!(again, selected);
                    let expected: Vec<u8> = keep
                        .iter()
                        .flat_map(|&row| decoded[row as usize * width..(row as usize + 1) * width].to_vec())
                        .collect();
                    assert_eq!(selected, expected, "{name} of {width} bytes, {selection}");
                }
            }
        }
        let all = [MODE_CONSTANT, MODE_CONSTANT_DELTA, MODE_DELTA_FOR, MODE_FOR];
        assert!(all.iter().all(|mode| modes.contains(mode)), "modes {modes:?}");
    }

    /// Every value is what [`crate::catalog::PackedVector`] says, added up in 64 bits: of types with and without a sign,
    /// rising and falling, up to the ends of their range.
    #[test]
    fn packed_vectors_say_what_the_values_are() {
        use crate::storage::compression::packed_vectors;
        /// a value by its row
        type Shape = Box<dyn Fn(u64) -> u64>;
        let rows = 5000usize;
        let mut modes = std::collections::BTreeSet::new();
        for width in [1usize, 2, 4, 8] {
            for signed in [true, false] {
                let kind = Kind { width, signed };
                let bits = 8 * width as u32;
                let range = if bits == 64 { u64::MAX } else { (1 << bits) - 1 };
                let lowest = if signed { i64::MIN >> (64 - bits) } else { 0 };
                // places in the type's range, from its lowest value on; of 64 bits without a sign, as far as an i64 goes
                let range = if bits == 64 && !signed { range >> 1 } else { range };
                let step = (range / rows as u64).max(1);
                let shapes: Vec<(&str, Shape)> = vec![
                    ("constant", Box::new(move |_| range / 3)),
                    ("rising", Box::new(move |i| (i * step).min(range))),
                    ("falling", Box::new(move |i| range - (i * step).min(range))),
                    ("rising unevenly", Box::new(move |i| (i * step + i * 7 % 3).min(range))),
                    (
                        "falling unevenly",
                        Box::new(move |i| range - (i * step + i * 7 % 3).min(range)),
                    ),
                    (
                        "anything",
                        Box::new(move |i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) & range),
                    ),
                ];
                for (name, shape) in &shapes {
                    let values: Vec<i64> = (0..rows as u64).map(|i| lowest.wrapping_add(shape(i) as i64)).collect();
                    let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()[..width].to_vec()).collect();
                    for mode in [Mode::Auto, Mode::DeltaFor] {
                        let Some(groups) = groups(&bytes, &vec![true; rows], kind, mode, 262144) else {
                            continue;
                        };
                        modes.extend(groups.iter().map(|group| group.mode));
                        let mut read = Vec::new();
                        for (segment, count) in segments(groups, 262144) {
                            for (at, vector) in packed_vectors(&segment, count, width, signed)
                                .unwrap()
                                .unwrap()
                                .iter()
                                .enumerate()
                            {
                                let mut sum = 0u64;
                                for row in 0..GROUP_ROWS.min(count - at * GROUP_ROWS) {
                                    let packed = (0..vector.bits as usize).fold(0u64, |packed, bit| {
                                        let place = vector.byte * 8 + row * vector.bits as usize + bit;
                                        packed | u64::from(segment[place / 8] >> (place % 8) & 1) << bit
                                    });
                                    sum = if vector.running {
                                        sum.wrapping_add(packed)
                                    } else {
                                        packed
                                    };
                                    let value = vector.base.wrapping_add(vector.delta.wrapping_mul(row as i64));
                                    read.push(value.wrapping_add(sum as i64));
                                }
                            }
                        }
                        assert!(read == values, "{name}, {width} bytes, signed: {signed}");
                    }
                }
            }
        }
        let all = [MODE_CONSTANT, MODE_CONSTANT_DELTA, MODE_DELTA_FOR, MODE_FOR];
        assert!(all.iter().all(|mode| modes.contains(mode)), "modes {modes:?}");
    }

    #[test]
    fn modes_as_cpp_chooses_them() {
        let valid = vec![true; 5];
        let constant = groups(&bytes_of(&[7; 5]), &valid, BIGINT, Mode::Auto, 262144).unwrap();
        assert_eq!(constant[0].mode, MODE_CONSTANT);
        let steps = groups(&bytes_of(&[2, 4, 6, 8, 10]), &valid, BIGINT, Mode::Auto, 262144).unwrap();
        assert_eq!(steps[0].mode, MODE_CONSTANT_DELTA);
        // a sequence with small, varying steps: deltas take fewer bits than the range
        let ramp: Vec<i64> = (0..100).map(|i| i * 1000 + i % 3).collect();
        let ramp = groups(&bytes_of(&ramp), &[true; 100], BIGINT, Mode::Auto, 262144).unwrap();
        assert_eq!(ramp[0].mode, MODE_DELTA_FOR);
        // small steps either way: deltas need 3 bits, the frame of reference 4 with the sign bit
        let wobble = groups(&bytes_of(&[5, 1, 4, 2, 3]), &valid, BIGINT, Mode::Auto, 262144).unwrap();
        assert_eq!(wobble[0].mode, MODE_DELTA_FOR);
        // jumps as wide as the range: the frame of reference wins on equal widths
        let scattered = groups(&bytes_of(&[1, 100, 2, 99, 3]), &valid, BIGINT, Mode::Auto, 262144).unwrap();
        assert_eq!(scattered[0].mode, MODE_FOR);
        // forcing CONSTANT on values that differ still finds a constant delta
        let forced = groups(&bytes_of(&[2, 4, 6, 8, 10]), &valid, BIGINT, Mode::Constant, 262144).unwrap();
        assert_eq!(forced[0].mode, MODE_CONSTANT_DELTA);
    }

    #[test]
    fn widths_round_up_near_the_type_width() {
        assert_eq!(BIGINT.minimum_bit_width(1u128 << 56, false), 64);
        assert_eq!(BIGINT.minimum_bit_width(255, false), 8);
        assert_eq!(BIGINT.minimum_bit_width(255, true), 9);
    }

    /// With 64-bit arithmetic a group is what it is with that of 128 bits: for each type, mode and kind of data, up to
    /// the limits of the type, with and without NULLs.
    #[test]
    fn groups_of_words_are_the_groups_of_any_width() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut seen = std::collections::BTreeSet::new();
        for (width, signed) in [1, 2, 4, 8]
            .into_iter()
            .flat_map(|width| [(width, true), (width, false)])
        {
            let kind = Kind { width, signed };
            let highest = kind.signed_bounds().1 as u64;
            for rows in [1usize, 2, 33, 2048] {
                let patterns: [&mut dyn FnMut(u64) -> u64; 11] = [
                    &mut |_| 7,
                    &mut |_| highest + 1,
                    &mut |row| 3 * row,
                    &mut |row| 0u64.wrapping_sub(5 * row),
                    &mut |row| 1000 * row + row % 3,
                    &mut |row| if row % 2 == 0 { highest } else { highest + 1 },
                    &mut |row| if row % 2 == 0 { 0 } else { highest },
                    &mut |row| if row % 2 == 0 { 0 } else { u64::MAX },
                    &mut |row| highest - row % 9,
                    &mut |row| (row * 7919) % 100,
                    &mut |_| random(),
                ];
                for (pattern, value) in patterns.into_iter().enumerate() {
                    let data: Vec<u8> = (0..rows as u64)
                        .flat_map(|row| value(row).to_le_bytes()[..width].to_vec())
                        .collect();
                    for nulls in [0, 1, 3, rows] {
                        let valid: Vec<bool> = (0..rows)
                            .map(|row| nulls == 0 || row % nulls != 0 && nulls != rows)
                            .collect();
                        let (mut words, mut deltas) = (Vec::new(), Vec::new());
                        read_words(&data, kind, &mut words);
                        let wide: Vec<u128> = data
                            .chunks_exact(width)
                            .map(|bytes| {
                                let mut value = [0u8; 16];
                                value[..width].copy_from_slice(bytes);
                                u128::from_le_bytes(value)
                            })
                            .collect();
                        for mode in [
                            Mode::Auto,
                            Mode::Constant,
                            Mode::ConstantDelta,
                            Mode::DeltaFor,
                            Mode::For,
                        ] {
                            let parts = |group: Option<Group>| {
                                group.map(|group| (group.mode, group.bytes, group.analyzed_size, group.rows))
                            };
                            let narrow = parts(flush_words(&words, &valid, kind, mode, &mut deltas));
                            let message = format!("{kind:?}, {rows} rows, pattern {pattern}, nulls {nulls}, {mode:?}");
                            assert_eq!(narrow, parts(flush_group(&wide, &valid, kind, mode)), "{message}");
                            seen.insert(narrow.map(|group| group.0));
                        }
                    }
                }
            }
        }
        assert_eq!(seen.len(), 5, "each mode, and what can't be packed: {seen:?}");
    }

    /// Both ways of packing set the bits that setting them one at a time does, for up to 64 bits and for more.
    #[test]
    fn pack_matches_bit_by_bit() {
        let bit_by_bit = |values: &[u128], width: u32| {
            let mut packed = vec![0u8; required_size(values.len(), width)];
            for (row, value) in values.iter().enumerate() {
                for bit in 0..width as usize {
                    if value >> bit & 1 != 0 {
                        let at = row * width as usize + bit;
                        packed[at / 8] |= 1 << (at % 8);
                    }
                }
            }
            packed
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15u128;
        for width in 0..=128 {
            for count in [1, 31, 32, 33, 100, 2048] {
                let values: Vec<u128> = (0..count)
                    .map(|_| {
                        seed = seed.wrapping_mul(0x2545_f491_4f6c_dd1d).wrapping_add(1);
                        seed ^ (seed << 64)
                    })
                    .collect();
                let message = format!("width {width}, {count} values");
                assert_eq!(pack(&values, width), bit_by_bit(&values, width), "{message}");
            }
        }
    }
}
