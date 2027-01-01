//! The scans of cpp-baseline/src/storage/compression/*.cpp @ rust-port-baseline: how a column segment's
//! bytes become values. Everything here comes from a file, so it is bounds-checked and reports a
//! damaged file as an error, as C++ does since `CompressionSegmentReader`.
//!
//! These decode a whole segment. Scanning part of one, and doing so vectorized, comes with
//! scanning tables in place.

use super::block_manager::{corrupt, corrupted};
use super::statistics::BaseStatistics;
use pintaildb_common::serializer::StorageVersion;
use pintaildb_common::types::PhysicalType;
use pintaildb_common::{Error, ErrorKind, Result};
use std::ops::Range;

/// `CompressionType`.
pub const COMPRESSION_UNCOMPRESSED: u8 = 1;
pub const COMPRESSION_CONSTANT: u8 = 2;
pub const COMPRESSION_RLE: u8 = 3;
pub const COMPRESSION_DICTIONARY: u8 = 4;
pub const COMPRESSION_PFOR_DELTA: u8 = 5;
pub const COMPRESSION_BITPACKING: u8 = 6;
pub const COMPRESSION_FSST: u8 = 7;
pub const COMPRESSION_CHIMP: u8 = 8;
pub const COMPRESSION_PATAS: u8 = 9;
pub const COMPRESSION_ALP: u8 = 10;
pub const COMPRESSION_ALPRD: u8 = 11;
pub const COMPRESSION_ROARING: u8 = 13;
pub const COMPRESSION_ZSTD: u8 = 12;
pub const COMPRESSION_EMPTY: u8 = 14;
pub const COMPRESSION_DICT_FSST: u8 = 15;

/// `BITPACKING_ALGORITHM_GROUP_SIZE`.
const ALGORITHM_GROUP_SIZE: usize = 32;
/// A selection of fewer rows than one in this many of a range reads each row's packed value where it
/// is, rather than unpacking the whole range.
const SPARSE_KEEP_RATIO: usize = 8;
/// `BITPACKING_METADATA_GROUP_SIZE`.
const METADATA_GROUP_SIZE: usize = 2048;

pub fn compression_name(compression: u8) -> &'static str {
    match compression {
        COMPRESSION_CHIMP => "Chimp",
        COMPRESSION_PATAS => "Patas",
        12 => "ZSTD",
        _ => "this",
    }
}

/// `CompressionTypeToString`.
pub fn storage_name(compression: u8) -> &'static str {
    match compression {
        COMPRESSION_UNCOMPRESSED => "Uncompressed",
        COMPRESSION_CONSTANT => "Constant",
        COMPRESSION_RLE => "RLE",
        COMPRESSION_DICTIONARY => "Dictionary",
        COMPRESSION_PFOR_DELTA => "PFOR",
        COMPRESSION_BITPACKING => "BitPacking",
        COMPRESSION_FSST => "FSST",
        COMPRESSION_CHIMP => "Chimp",
        COMPRESSION_PATAS => "Patas",
        COMPRESSION_ALP => "ALP",
        COMPRESSION_ALPRD => "ALPRD",
        12 => "ZSTD",
        COMPRESSION_ROARING => "Roaring",
        COMPRESSION_EMPTY => "Empty Validity",
        COMPRESSION_DICT_FSST => "DICT_FSST",
        _ => "Unknown",
    }
}

/// The `CompressionType` that `CompressionTypeToString` names `name`.
pub fn compression_of_name(name: &str) -> Option<u8> {
    (COMPRESSION_UNCOMPRESSED..=COMPRESSION_DICT_FSST).find(|compression| storage_name(*compression) == name)
}

/// `CompressionTypeIsAvailable` in a file of `version` (any, of none): `Err` with whether the method is
/// deprecated, else not available yet.
pub fn compression_availability(compression: u8, version: Option<StorageVersion>) -> std::result::Result<(), bool> {
    let (minimum, maximum) = match compression {
        COMPRESSION_PATAS | COMPRESSION_CHIMP => return Err(true),
        COMPRESSION_DICTIONARY | COMPRESSION_FSST => (StorageVersion::V0_10_2, Some(StorageVersion::V1_2_0)),
        COMPRESSION_ROARING | COMPRESSION_ZSTD => (StorageVersion::V1_2_0, None),
        COMPRESSION_DICT_FSST => (StorageVersion::V1_3_0, None),
        // not implemented: after every version
        COMPRESSION_PFOR_DELTA => return if version.is_some() { Err(false) } else { Ok(()) },
        _ => return Ok(()),
    };
    let Some(version) = version else { return Ok(()) };
    if minimum > version {
        return Err(false);
    }
    if maximum.is_some_and(|maximum| maximum < version) {
        return Err(true);
    }
    Ok(())
}

/// `DBConfig::TryGetCompressionFunction`: whether a method can store a physical type (`TypeIsSupported` of
/// each in `internal_compression_methods`).
pub fn compression_supports(compression: u8, physical: PhysicalType) -> bool {
    use PhysicalType::*;
    let integer = matches!(
        physical,
        Bool | Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64 | Int128 | UInt128
    );
    let float = matches!(physical, Float | Double);
    match compression {
        COMPRESSION_CONSTANT => integer || float || physical == Bit,
        COMPRESSION_UNCOMPRESSED => integer || float || matches!(physical, List | Interval | Bit | Varchar),
        COMPRESSION_RLE => integer || float || physical == List,
        COMPRESSION_BITPACKING => integer || physical == List,
        COMPRESSION_DICTIONARY | COMPRESSION_FSST | COMPRESSION_ZSTD | COMPRESSION_DICT_FSST => physical == Varchar,
        COMPRESSION_CHIMP | COMPRESSION_PATAS | COMPRESSION_ALP | COMPRESSION_ALPRD => float,
        COMPRESSION_ROARING => matches!(physical, Bit | Bool),
        COMPRESSION_EMPTY => physical == Bit,
        _ => false,
    }
}

pub fn not_ported(compression: u8) -> Error {
    Error::not_implemented(format!(
        "reading {} compression from a database file is not yet ported to pintaildb",
        compression_name(compression)
    ))
}

fn out_of_bounds(what: &str) -> Error {
    corrupt(format!("{what} is out of bounds"))
}

/// A sub-slice, which fails rather than panics if the file is damaged.
pub(super) fn bytes<'a>(data: &'a [u8], offset: usize, size: usize, what: &str) -> Result<&'a [u8]> {
    offset
        .checked_add(size)
        .and_then(|end| data.get(offset..end))
        .ok_or_else(|| out_of_bounds(what))
}

fn u32_at(data: &[u8], offset: usize, what: &str) -> Result<u32> {
    let b = bytes(data, offset, 4, what)?;
    Ok(u32::from_le_bytes(b.try_into().expect("4 bytes")))
}

fn u64_at(data: &[u8], offset: usize, what: &str) -> Result<u64> {
    let b = bytes(data, offset, 8, what)?;
    Ok(u64::from_le_bytes(b.try_into().expect("8 bytes")))
}

/// The `count` values of `width` bytes of an uncompressed segment.
pub fn uncompressed_values(segment: &[u8], count: usize, width: usize) -> Result<&[u8]> {
    count
        .checked_mul(width)
        .and_then(|size| segment.get(..size))
        .ok_or_else(|| corrupted("Corrupted fixed-size segment: array count extends past the end of the segment"))
}

/// `FixedSizeScan`.
pub fn scan_uncompressed(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    out.extend_from_slice(uncompressed_values(segment, count, width)?);
    Ok(())
}

/// `ConstantScanFunction`: the value of the segment is in its statistics. A segment of NULLs only
/// has none there, and its rows are NULL by the validity column whatever they hold.
pub fn scan_constant(stats: &BaseStatistics, count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    let value = stats.min.map_or([0u8; 16], |min| min);
    for _ in 0..count {
        out.extend_from_slice(&value[..width]);
    }
    Ok(())
}

/// The words of an uncompressed validity segment of `count` rows, as bytes.
pub fn validity_words(segment: &[u8], count: usize) -> Result<&[u8]> {
    segment
        .get(..count.div_ceil(64) * 8)
        .ok_or_else(|| corrupted("Corrupted validity segment: array count extends past the end of the segment"))
}

/// `ValidityScan`: a set bit means a value.
pub fn scan_validity(segment: &[u8], count: usize, out: &mut Vec<bool>) -> Result<()> {
    let words = validity_words(segment, count)?;
    out.reserve(count);
    for &byte in &words[..count / 8] {
        out.extend_from_slice(&BITS_OF[usize::from(byte)]);
    }
    if !count.is_multiple_of(8) {
        out.extend_from_slice(&BITS_OF[usize::from(words[count / 8])][..count % 8]);
    }
    Ok(())
}

/// The bits of each byte, the lowest first.
static BITS_OF: [[bool; 8]; 256] = {
    let mut bits = [[false; 8]; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut bit = 0;
        while bit < 8 {
            bits[byte][bit] = byte >> bit & 1 != 0;
            bit += 1;
        }
        byte += 1;
    }
    bits
};

/// `RLEScan`: a table of values and one of how often each repeats.
pub fn scan_rle(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    let counts_at = u64_at(segment, 0, "the header of an RLE segment")? as usize;
    if counts_at < RLE_HEADER_SIZE || counts_at > segment.len() {
        return Err(Error::new(
            ErrorKind::DataCorruption,
            "Corrupted RLE segment: rle_count_offset is corrupted",
        ));
    }
    let entries = ((counts_at - RLE_HEADER_SIZE) / width).min((segment.len() - counts_at) / 2);
    let mut remaining = count;
    let mut entry = 0;
    while remaining > 0 {
        if entry >= entries {
            return Err(uncovered_rows());
        }
        let run = bytes(segment, counts_at + entry * 2, 2, "an RLE run count")?;
        let run = usize::from(u16::from_le_bytes(run.try_into().expect("2 bytes")));
        if run > remaining {
            return Err(corrupt("an RLE run exceeds the rows of the segment"));
        }
        let value = bytes(segment, RLE_HEADER_SIZE + entry * width, width, "an RLE value")?;
        let at = out.len();
        out.resize(at + run * width, 0);
        fill_value(&mut out[at..], value);
        remaining -= run;
        entry += 1;
    }
    Ok(())
}

const RLE_HEADER_SIZE: usize = 8;

/// Fills `out` with `value` over and over.
fn fill_value(out: &mut [u8], value: &[u8]) {
    macro_rules! fill {
        ($size:literal) => {
            out.as_chunks_mut::<$size>()
                .0
                .fill(value.try_into().expect("a value of the width"))
        };
    }
    match value.len() {
        1 => out.fill(value[0]),
        2 => fill!(2),
        4 => fill!(4),
        8 => fill!(8),
        16 => fill!(16),
        width => out.chunks_exact_mut(width).for_each(|slot| slot.copy_from_slice(value)),
    }
}

/// How an RLE segment of `count` rows has its runs: where in it their values are, one after another, and words that say
/// which run a row is in ([`crate::catalog::PackedRuns`]). `None` for a run of no rows, which those cannot say.
pub fn rle_runs(segment: &[u8], count: usize, width: usize) -> Result<Option<(Range<usize>, Vec<i64>)>> {
    let counts_at = u64_at(segment, 0, "the header of an RLE segment")? as usize;
    if counts_at < RLE_HEADER_SIZE || counts_at > segment.len() {
        return Err(corrupted("Corrupted RLE segment: rle_count_offset is corrupted"));
    }
    let entries = (counts_at - RLE_HEADER_SIZE) / width;
    let mut words = vec![0i64; count.div_ceil(32)];
    let (mut row, mut runs) = (0, 0);
    for run in segment[counts_at..].as_chunks::<2>().0.iter().take(entries) {
        if row >= count {
            break;
        }
        let run = usize::from(u16::from_le_bytes(*run));
        if run == 0 {
            return Ok(None);
        }
        words[row / 32] |= 1 << (row % 32);
        row += run;
        runs += 1;
    }
    if row < count {
        return Err(uncovered_rows());
    }
    if row > count {
        return Err(corrupt("an RLE run exceeds the rows of the segment"));
    }
    let mut before = 0i64;
    for word in &mut words {
        let starts = i64::from(word.count_ones());
        *word |= before << 32;
        before += starts;
    }
    Ok(Some((RLE_HEADER_SIZE..RLE_HEADER_SIZE + runs * width, words)))
}

/// `RLEScanState`: the rows of an RLE segment read a vector at a time, from the run the last ones ended in.
pub struct RleSegment {
    block: std::sync::Arc<Vec<u8>>,
    /// where the segment is in its block, and where its run counts are in the segment
    offset: usize,
    counts_at: usize,
    width: usize,
    entries: usize,
    count: usize,
    /// the run the segment is at, its first row, and the row past its last
    entry: usize,
    start: usize,
    end: usize,
}

impl RleSegment {
    pub fn open(block: std::sync::Arc<Vec<u8>>, offset: usize, count: usize, width: usize) -> Result<Self> {
        let segment = block
            .get(offset..)
            .ok_or_else(|| corrupt("an RLE segment past its block"))?;
        let counts_at = u64_at(segment, 0, "the header of an RLE segment")? as usize;
        if counts_at < RLE_HEADER_SIZE || counts_at > segment.len() {
            return Err(corrupted("Corrupted RLE segment: rle_count_offset is corrupted"));
        }
        let entries = ((counts_at - RLE_HEADER_SIZE) / width).min((segment.len() - counts_at) / 2);
        let mut opened = Self {
            block,
            offset,
            counts_at,
            width,
            entries,
            count,
            entry: 0,
            start: 0,
            end: 0,
        };
        opened.end = opened.run(0)?;
        Ok(opened)
    }

    /// How many rows run `entry` has.
    fn run(&self, entry: usize) -> Result<usize> {
        if entry >= self.entries {
            return Err(uncovered_rows());
        }
        let at = self.offset + self.counts_at + entry * 2;
        Ok(usize::from(u16::from_le_bytes([self.block[at], self.block[at + 1]])))
    }

    /// Whether rows `rows`, just scanned, are all of one run (`CanEmitConstantVector`).
    pub fn one_run(&self, rows: &std::ops::Range<usize>) -> bool {
        self.start <= rows.start && rows.end <= self.end
    }

    /// Rows `rows` into `out`.
    pub fn scan(&mut self, rows: std::ops::Range<usize>, out: &mut [u8]) -> Result<()> {
        match self.width {
            1 => self.scan_of::<1>(rows, out),
            2 => self.scan_of::<2>(rows, out),
            4 => self.scan_of::<4>(rows, out),
            8 => self.scan_of::<8>(rows, out),
            _ => self.scan_of::<16>(rows, out),
        }
    }

    /// Rows `rows` (ascending; `delta` added, wrapping) into `out`.
    pub fn select(&mut self, rows: &[u32], delta: u32, out: &mut [u8]) -> Result<()> {
        match self.width {
            1 => self.select_of::<1>(rows, delta, out),
            2 => self.select_of::<2>(rows, delta, out),
            4 => self.select_of::<4>(rows, delta, out),
            8 => self.select_of::<8>(rows, delta, out),
            _ => self.select_of::<16>(rows, delta, out),
        }
    }

    /// The rows up to `last` from `first` on are read next: they are the segment's, and the run it is at isn't past
    /// them.
    fn read_from(&mut self, first: usize, last: usize) -> Result<()> {
        if last >= self.count {
            return Err(corrupt("rows past the rows of an RLE segment"));
        }
        if first < self.start {
            (self.entry, self.start, self.end) = (0, 0, self.run(0)?);
        }
        Ok(())
    }

    /// The values of the runs and how many rows each has.
    fn runs<const W: usize>(&self) -> (&[[u8; W]], &[[u8; 2]]) {
        let segment = &self.block[self.offset..];
        let values = segment[RLE_HEADER_SIZE..self.counts_at].as_chunks::<W>().0;
        let counts = segment[self.counts_at..].as_chunks::<2>().0;
        (&values[..self.entries], &counts[..self.entries])
    }

    /// Keeps the run the rows read ended in, which is within the segment's rows.
    fn stay_at(&mut self, (entry, start, end): (usize, usize, usize)) -> Result<()> {
        if end > self.count {
            return Err(corrupt("an RLE run exceeds the rows of the segment"));
        }
        (self.entry, self.start, self.end) = (entry, start, end);
        Ok(())
    }

    fn scan_of<const W: usize>(&mut self, rows: std::ops::Range<usize>, out: &mut [u8]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.read_from(rows.start, rows.end - 1)?;
        let (values, counts) = self.runs::<W>();
        let slots = &mut out.as_chunks_mut::<W>().0[..rows.len()];
        let (mut entry, mut start, mut end) = (self.entry, self.start, self.end);
        let mut row = rows.start;
        loop {
            let to = end.min(rows.end);
            if row < to {
                slots[row - rows.start..to - rows.start].fill(values[entry]);
                row = to;
            }
            if row == rows.end {
                break;
            }
            entry += 1;
            let &run = counts.get(entry).ok_or_else(uncovered_rows)?;
            start = end;
            end += usize::from(u16::from_le_bytes(run));
        }
        self.stay_at((entry, start, end))
    }

    fn select_of<const W: usize>(&mut self, rows: &[u32], delta: u32, out: &mut [u8]) -> Result<()> {
        let at = |row: u32| row.wrapping_add(delta) as usize;
        let (Some(&first), Some(&last)) = (rows.first(), rows.last()) else {
            return Ok(());
        };
        self.read_from(at(first), at(last))?;
        let (values, counts) = self.runs::<W>();
        let slots = &mut out.as_chunks_mut::<W>().0[..rows.len()];
        let (mut entry, mut start, mut end) = (self.entry, self.start, self.end);
        for (slot, &row) in slots.iter_mut().zip(rows) {
            while at(row) >= end {
                entry += 1;
                let &run = counts.get(entry).ok_or_else(uncovered_rows)?;
                start = end;
                end += usize::from(u16::from_le_bytes(run));
            }
            *slot = values[entry];
        }
        self.stay_at((entry, start, end))
    }
}

fn uncovered_rows() -> Error {
    corrupted("Corrupted RLE segment: run counts do not cover the segment row count")
}

/// The `width`-bit value at bit `position`. The packed layouts are one stream of bits, least
/// significant first, whatever the integer type.
fn read_bits(data: &[u8], position: usize, width: usize) -> u128 {
    let mut result = 0u128;
    let mut read = 0;
    while read < width {
        let bit = position + read;
        let take = (8 - bit % 8).min(width - read);
        let byte = u128::from(data[bit / 8] >> (bit % 8)) & ((1 << take) - 1);
        result |= byte << read;
        read += take;
    }
    result
}

/// The number of bytes the groups of `count` values at `width` bits take.
fn packed_size(count: usize, width: usize) -> usize {
    count.div_ceil(ALGORITHM_GROUP_SIZE) * (ALGORITHM_GROUP_SIZE * width / 8)
}

/// `count` packed values.
fn unpack(data: &[u8], count: usize, width: usize, what: &str) -> Result<Vec<u128>> {
    bytes(data, 0, packed_size(count, width), what)?;
    if width <= 57 {
        let mut values = Vec::with_capacity(count);
        unpack_groups(data, count, width, |group| {
            values.extend(group.iter().map(|&value| u128::from(value)))
        });
        return Ok(values);
    }
    Ok((0..count).map(|i| read_bits(data, i * width, width)).collect())
}

/// [`unpack`] of values of at most 32 bits, as `u32`s.
fn unpack_u32(data: &[u8], count: usize, width: usize, what: &str) -> Result<Vec<u32>> {
    let mut values = Vec::with_capacity(count);
    unpack_u32_into(data, 0, count, width, what, &mut values)?;
    Ok(values)
}

/// [`unpack_u32`] of the `count` values after the first `skip`, added to `out`.
fn unpack_u32_into(data: &[u8], skip: usize, count: usize, width: usize, what: &str, out: &mut Vec<u32>) -> Result<()> {
    debug_assert!(width <= 32);
    bytes(data, 0, packed_size(skip + count, width), what)?;
    out.reserve(count);
    let mut position = 0;
    if width <= MAX_LANE_WIDTH {
        unpack_groups_u32(data, skip + count, width, |group| {
            let from = skip.saturating_sub(position).min(group.len());
            out.extend_from_slice(&group[from..]);
            position += group.len();
        });
        return Ok(());
    }
    unpack_groups(data, skip + count, width, |group| {
        let from = skip.saturating_sub(position).min(group.len());
        out.extend(group[from..].iter().map(|&value| value as u32));
        position += group.len();
    });
    Ok(())
}

// The bit-unpacking loops have copies for x86-64-v3 (AVX2's shifts of each lane by its own count unpack eight values at
// once; TPC-H Q1 at one thread: 54 ms without, 44 ms with), which the compiler vectorizes as it does the NEON code of
// ARM, and hand-written kernels for AVX-512 VBMI (`vpermb`). Copies the compiler made for AVX-512 without VBMI gained
// nothing on Zen 5 (TPC-H SF1 at one thread 5% slower) and are gone.
#[cfg(target_arch = "x86_64")]
use pintaildb_common::simd::{has_avx512_vbmi, has_x86_64_v3};

/// The most bits [`unpack_groups`] takes: a value and the bits before it in its first byte fit one `u64`.
const MAX_GROUP_WIDTH: usize = 57;

/// Calls `each` with `count` packed values of `width` bits (at most [`MAX_GROUP_WIDTH`]), 32 at a time and
/// fewer the last time, each group unpacked by code for its width (`BitpackingPrimitives::UnPackBlock`).
/// `data` must hold the [`packed_size`] of `count` values.
fn unpack_groups(data: &[u8], count: usize, width: usize, each: impl FnMut(&[u64])) {
    #[cfg(target_arch = "x86_64")]
    if has_avx512_vbmi() {
        // SAFETY: the processor has the AVX-512 and VBMI features `unpack_groups_vbmi` is compiled for.
        return unsafe { unpack_groups_vbmi(data, count, width, each) };
    }
    #[cfg(target_arch = "x86_64")]
    if has_x86_64_v3() {
        // SAFETY: the processor has x86-64-v3, all that `unpack_groups_v3` is compiled for.
        return unsafe { unpack_groups_v3(data, count, width, each) };
    }
    unpack_groups_any(data, count, width, each)
}

/// [`unpack_groups`] compiled for x86-64-v3, whose AVX2 shifts of each lane by its own count unpack eight values at once.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt")]
fn unpack_groups_v3(data: &[u8], count: usize, width: usize, each: impl FnMut(&[u64])) {
    unpack_groups_any(data, count, width, each)
}

/// [`unpack_groups`] with AVX-512 VBMI: eight values from a `vpermb`, a shift of each lane and a mask
/// ([`unpack_32_vbmi`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
fn unpack_groups_vbmi(data: &[u8], count: usize, width: usize, mut each: impl FnMut(&[u64])) {
    macro_rules! widths {
        ($($width:literal)*) => {
            match width {
                $($width => unpack_groups_of::<$width>(data, count, &mut each, |group, values| {
                    unpack_32_vbmi::<$width>(group, values)
                }),)*
                _ => unreachable!("a bit width past {MAX_GROUP_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37
        38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57)
}

#[inline(always)]
fn unpack_groups_any(data: &[u8], count: usize, width: usize, mut each: impl FnMut(&[u64])) {
    macro_rules! widths {
        ($($width:literal)*) => {
            match width {
                $($width => unpack_groups_of::<$width>(data, count, &mut each, unpack_32::<$width>),)*
                _ => unreachable!("a bit width past {MAX_GROUP_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37
        38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57)
}

#[inline(always)]
fn unpack_groups_of<const W: usize>(
    data: &[u8],
    count: usize,
    each: &mut impl FnMut(&[u64]),
    lanes: impl Fn(&[u8], &mut [u64; ALGORITHM_GROUP_SIZE]),
) {
    // a group's values read 8 bytes from their first one, up to 8 bytes past the group: the last groups
    // read a copy with room for that
    let group_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let mut padded = [0u8; ALGORITHM_GROUP_SIZE * MAX_GROUP_WIDTH / 8 + 8];
    let mut values = [0u64; ALGORITHM_GROUP_SIZE];
    for start in (0..count).step_by(ALGORITHM_GROUP_SIZE) {
        let at = start / ALGORITHM_GROUP_SIZE * group_bytes;
        let group = match data.get(at..at + group_bytes + 8) {
            Some(group) => group,
            None => {
                let available = &data[at..at + group_bytes];
                padded[..group_bytes].copy_from_slice(available);
                &padded[..group_bytes + 8]
            }
        };
        lanes(group, &mut values);
        each(&values[..ALGORITHM_GROUP_SIZE.min(count - start)]);
    }
}

/// The most bits [`unpack_groups_u32`] takes: a value and the bits before it in its first byte fit one `u32`.
const MAX_LANE_WIDTH: usize = 25;

/// How many bytes past a group [`unpack_lanes`] may read.
const LANE_PADDING: usize = 16;

/// [`unpack_groups`] of values of at most [`MAX_LANE_WIDTH`] bits, as `u32`s: four at a time where the machine can
/// shuffle bytes.
fn unpack_groups_u32(data: &[u8], count: usize, width: usize, each: impl FnMut(&[u32])) {
    #[cfg(target_arch = "x86_64")]
    if has_avx512_vbmi() {
        // SAFETY: the processor has the AVX-512 and VBMI features `unpack_groups_u32_vbmi` is compiled for.
        return unsafe { unpack_groups_u32_vbmi(data, count, width, each) };
    }
    #[cfg(target_arch = "x86_64")]
    if has_x86_64_v3() {
        // SAFETY: the processor has x86-64-v3, all that `unpack_groups_u32_v3` is compiled for.
        return unsafe { unpack_groups_u32_v3(data, count, width, each) };
    }
    unpack_groups_u32_any(data, count, width, each)
}

/// [`unpack_groups_u32`] compiled for x86-64-v3.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt")]
fn unpack_groups_u32_v3(data: &[u8], count: usize, width: usize, each: impl FnMut(&[u32])) {
    unpack_groups_u32_any(data, count, width, each)
}

/// [`unpack_groups_u32`] with AVX-512 VBMI: sixteen values from a `vpermb`, a shift of each lane and a mask
/// ([`unpack_lanes_vbmi`]), as the NEON code of ARM does four.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
fn unpack_groups_u32_vbmi(data: &[u8], count: usize, width: usize, mut each: impl FnMut(&[u32])) {
    macro_rules! widths {
        ($($width:literal)*) => {
            match width {
                $($width => unpack_groups_u32_of::<$width>(data, count, &mut each, |group, values| {
                    unpack_lanes_vbmi::<$width>(group, values)
                }),)*
                _ => unreachable!("a bit width past {MAX_LANE_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25)
}

#[inline(always)]
fn unpack_groups_u32_any(data: &[u8], count: usize, width: usize, mut each: impl FnMut(&[u32])) {
    macro_rules! widths {
        ($($width:literal)*) => {
            match width {
                $($width => unpack_groups_u32_of::<$width>(data, count, &mut each, unpack_lanes::<$width>),)*
                _ => unreachable!("a bit width past {MAX_LANE_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25)
}

/// The groups of 32 values of `W` bits in `data`, each unpacked by `lanes` from a slice with [`LANE_PADDING`] bytes past
/// it.
#[inline(always)]
fn unpack_groups_u32_of<const W: usize>(
    data: &[u8],
    count: usize,
    each: &mut impl FnMut(&[u32]),
    lanes: impl Fn(&[u8], &mut [u32; ALGORITHM_GROUP_SIZE]),
) {
    let group_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let mut padded = [0u8; ALGORITHM_GROUP_SIZE * MAX_LANE_WIDTH / 8 + LANE_PADDING];
    let mut values = [0u32; ALGORITHM_GROUP_SIZE];
    for start in (0..count).step_by(ALGORITHM_GROUP_SIZE) {
        let at = start / ALGORITHM_GROUP_SIZE * group_bytes;
        let group = match data.get(at..at + group_bytes + LANE_PADDING) {
            Some(group) => group,
            None => {
                let available = &data[at..at + group_bytes];
                padded[..group_bytes].copy_from_slice(available);
                &padded[..group_bytes + LANE_PADDING]
            }
        };
        lanes(group, &mut values);
        each(&values[..ALGORITHM_GROUP_SIZE.min(count - start)]);
    }
}

/// How many runs of 32 of `rows` packed values of `packed_width` bits [`unpack_runs`] can unpack to `width` bytes
/// each: those with [`LANE_PADDING`] bytes past them.
fn direct_runs(packed: &[u8], rows: usize, packed_width: usize, width: usize) -> usize {
    // ARM's NEON, and on x86-64 AVX-512 with VBMI ([`unpack_runs_vbmi`])
    #[cfg(target_arch = "x86_64")]
    let available = has_avx512_vbmi();
    #[cfg(not(target_arch = "x86_64"))]
    let available = cfg!(target_arch = "aarch64");
    if !available || packed_width > MAX_LANE_WIDTH || !matches!(width, 4 | 8) {
        return 0;
    }
    let Some(bytes) = packed.len().checked_sub(LANE_PADDING) else {
        return 0;
    };
    let run_bytes = ALGORITHM_GROUP_SIZE * packed_width / 8;
    (rows / ALGORITHM_GROUP_SIZE).min(bytes.checked_div(run_bytes).unwrap_or(usize::MAX))
}

/// Unpacks runs of 32 values of `packed_width` bits, as many as `out` has room for at `width` bytes each, no more
/// than [`direct_runs`]: with `frame` added, and given a `carry`, added up from it (DELTA_FOR). Gives the last sum.
#[cfg(target_arch = "aarch64")]
fn unpack_runs(
    packed: &[u8],
    packed_width: usize,
    frame: u64,
    carry: Option<u64>,
    width: usize,
    out: &mut [u8],
) -> u64 {
    macro_rules! widths {
        ($($bits:literal)*) => {
            match (packed_width, width, carry) {
                $(($bits, 4, None) => unpack_runs_of::<$bits, 4>(packed, frame, out),
                ($bits, _, None) => unpack_runs_of::<$bits, 8>(packed, frame, out),
                ($bits, 4, Some(carry)) => return unpack_delta_runs_of::<$bits, 4>(packed, frame, carry, out),
                ($bits, _, Some(carry)) => return unpack_delta_runs_of::<$bits, 8>(packed, frame, carry, out),)*
                _ => unreachable!("a bit width past {MAX_LANE_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25);
    0
}

#[cfg(target_arch = "x86_64")]
fn unpack_runs(
    packed: &[u8],
    packed_width: usize,
    frame: u64,
    carry: Option<u64>,
    width: usize,
    out: &mut [u8],
) -> u64 {
    assert!(
        has_avx512_vbmi(),
        "`direct_runs` gives runs only where the processor has VBMI"
    );
    // SAFETY: the processor has the AVX-512 and VBMI features `unpack_runs_vbmi` is compiled for, as just checked.
    unsafe { unpack_runs_vbmi(packed, packed_width, frame, carry, width, out) }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn unpack_runs(_: &[u8], _: usize, _: u64, _: Option<u64>, _: usize, _: &mut [u8]) -> u64 {
    unreachable!("`direct_runs` gives none")
}

/// [`unpack_runs`] with AVX-512 VBMI: sixteen values at a time as [`unpack_lanes_vbmi`] unpacks them, with the frame
/// added, and for DELTA_FOR added up across the lanes in four steps (eight values in three, in 64-bit lanes, where
/// they are 8 bytes) rather than one value after the other.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
fn unpack_runs_vbmi(
    packed: &[u8],
    packed_width: usize,
    frame: u64,
    carry: Option<u64>,
    width: usize,
    out: &mut [u8],
) -> u64 {
    macro_rules! widths {
        ($($bits:literal)*) => {
            match (packed_width, width, carry) {
                $(($bits, 4, None) => unpack_runs_vbmi_of::<$bits, 4, false>(packed, frame, 0, out),
                ($bits, _, None) => unpack_runs_vbmi_of::<$bits, 8, false>(packed, frame, 0, out),
                ($bits, 4, Some(carry)) => unpack_runs_vbmi_of::<$bits, 4, true>(packed, frame, carry, out),
                ($bits, _, Some(carry)) => unpack_runs_vbmi_of::<$bits, 8, true>(packed, frame, carry, out),)*
                _ => unreachable!("a bit width past {MAX_LANE_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25)
}

/// [`unpack_runs_vbmi`] of values of `W` bits to `SIZE` bytes (4 or 8), with `frame` added; where `DELTA`, each the
/// sum of `carry`, the values up to it and `frame` for each of them, and the last sum given (else 0).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
#[inline]
fn unpack_runs_vbmi_of<const W: usize, const SIZE: usize, const DELTA: bool>(
    packed: &[u8],
    frame: u64,
    carry: u64,
    out: &mut [u8],
) -> u64 {
    use std::arch::x86_64::*;
    let run_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let (runs, _) = out.as_chunks_mut::<SIZE>();
    let (runs, _) = runs.as_chunks_mut::<ALGORITHM_GROUP_SIZE>();
    assert!(W <= MAX_LANE_WIDTH && matches!(SIZE, 4 | 8) && packed.len() >= runs.len() * run_bytes + LANE_PADDING);
    let (bytes, shifts) = const { vbmi_shuffle::<W>() };
    let read = const { 15 * W / 8 + 4 };
    let load: u64 = (1 << read) - 1;
    // the values added up, 16 of at most 25 bits at a time, for the last sum where `SIZE` is 4: the lanes add up only
    // its low 32 bits
    let mut total = 0u64;
    // SAFETY: the processor has AVX-512 F, BW, DQ and VBMI, as this function is compiled for. Run `r` reads as
    // `unpack_lanes_vbmi` reads a group, from byte `r * run_bytes`: the last byte read is before
    // `r * run_bytes + 4 * W + 16`, within `packed` by the assertion. It writes 32 values of `SIZE` bytes, the array
    // `run`, sixteen 4-byte or eight 8-byte lanes at a time; neither the loads nor the stores need alignment.
    unsafe {
        let zero = _mm512_setzero_si512();
        let index = _mm512_loadu_si512(bytes.as_ptr().cast());
        let shift = _mm512_loadu_si512(shifts.as_ptr().cast());
        let mask = _mm512_set1_epi32(((1u64 << W) - 1) as i32);
        let (frame_32, frame_64) = (_mm512_set1_epi32(frame as i32), _mm512_set1_epi64(frame as i64));
        // the sum before the next lane, in each lane
        let (mut carry_32, mut carry_64) = (_mm512_set1_epi32(carry as i32), _mm512_set1_epi64(carry as i64));
        let (last_32, last_64) = (_mm512_set1_epi32(15), _mm512_set1_epi64(7));
        for (r, run) in runs.iter_mut().enumerate() {
            let source = packed.as_ptr().add(r * run_bytes);
            let target = run.as_mut_ptr().cast::<u8>();
            for half in 0..2 {
                let packed = _mm512_maskz_loadu_epi8(load, source.add(2 * W * half).cast());
                let values = _mm512_and_si512(_mm512_srlv_epi32(_mm512_permutexvar_epi8(index, packed), shift), mask);
                let target = target.add(16 * half * SIZE);
                if SIZE == 4 {
                    let mut lanes = _mm512_add_epi32(values, frame_32);
                    if DELTA {
                        total = total.wrapping_add(u64::from(_mm512_reduce_add_epi32(values) as u32));
                        lanes = _mm512_add_epi32(lanes, _mm512_alignr_epi32::<15>(lanes, zero));
                        lanes = _mm512_add_epi32(lanes, _mm512_alignr_epi32::<14>(lanes, zero));
                        lanes = _mm512_add_epi32(lanes, _mm512_alignr_epi32::<12>(lanes, zero));
                        lanes = _mm512_add_epi32(lanes, _mm512_alignr_epi32::<8>(lanes, zero));
                        lanes = _mm512_add_epi32(lanes, carry_32);
                        carry_32 = _mm512_permutexvar_epi32(last_32, lanes);
                    }
                    _mm512_storeu_si512(target.cast(), lanes);
                } else {
                    let halves = [_mm512_castsi512_si256(values), _mm512_extracti64x4_epi64::<1>(values)];
                    for (k, values) in halves.into_iter().enumerate() {
                        let mut lanes = _mm512_add_epi64(_mm512_cvtepu32_epi64(values), frame_64);
                        if DELTA {
                            lanes = _mm512_add_epi64(lanes, _mm512_alignr_epi64::<7>(lanes, zero));
                            lanes = _mm512_add_epi64(lanes, _mm512_alignr_epi64::<6>(lanes, zero));
                            lanes = _mm512_add_epi64(lanes, _mm512_alignr_epi64::<4>(lanes, zero));
                            lanes = _mm512_add_epi64(lanes, carry_64);
                            carry_64 = _mm512_permutexvar_epi64(last_64, lanes);
                        }
                        _mm512_storeu_si512(target.add(64 * k).cast(), lanes);
                    }
                }
            }
        }
        if !DELTA {
            return 0;
        }
        if SIZE == 8 {
            return _mm_cvtsi128_si64(_mm512_castsi512_si128(carry_64)) as u64;
        }
    }
    let count = (runs.len() * ALGORITHM_GROUP_SIZE) as u64;
    carry.wrapping_add(total).wrapping_add(frame.wrapping_mul(count))
}

/// [`unpack_runs`] of values of `W` bits to `SIZE` bytes (4 or 8), with `frame` added.
#[cfg(target_arch = "aarch64")]
fn unpack_runs_of<const W: usize, const SIZE: usize>(packed: &[u8], frame: u64, out: &mut [u8]) {
    use std::arch::aarch64::*;
    let run_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let (runs, _) = out.as_chunks_mut::<SIZE>();
    let (runs, _) = runs.as_chunks_mut::<ALGORITHM_GROUP_SIZE>();
    assert!(W <= MAX_LANE_WIDTH && matches!(SIZE, 4 | 8) && packed.len() >= runs.len() * run_bytes + LANE_PADDING);
    let shuffles = const { [lane_shuffle::<W>(0), lane_shuffle::<W>((4 * W) % 8)] };
    // SAFETY: NEON is part of every aarch64 target. Run `r` reads 16 bytes from byte `r * run_bytes + 28 * W / 8` at
    // most, which end before `(r + 1) * run_bytes + LANE_PADDING`: the assertion checked that for the last run. It
    // writes 32 values of `SIZE` bytes, the array `run`, with stores of bytes, which need no alignment.
    unsafe {
        let mask = vdupq_n_u32((1u32 << W) - 1);
        let bytes = [vld1q_u8(shuffles[0].0.as_ptr()), vld1q_u8(shuffles[1].0.as_ptr())];
        let shifts = [vld1q_s32(shuffles[0].1.as_ptr()), vld1q_s32(shuffles[1].1.as_ptr())];
        let (frame_4, frame_8) = (vdupq_n_u32(frame as u32), vdupq_n_u64(frame));
        for (r, run) in runs.iter_mut().enumerate() {
            let source = packed.as_ptr().add(r * run_bytes);
            let target = run.as_mut_ptr().cast::<u8>();
            for n in 0..ALGORITHM_GROUP_SIZE / 4 {
                let words = vreinterpretq_u32_u8(vqtbl1q_u8(vld1q_u8(source.add(n * 4 * W / 8)), bytes[n % 2]));
                let values = vandq_u32(vshlq_u32(words, shifts[n % 2]), mask);
                let target = target.add(n * 4 * SIZE);
                if SIZE == 4 {
                    vst1q_u8(target, vreinterpretq_u8_u32(vaddq_u32(values, frame_4)));
                } else {
                    let low = vaddw_u32(frame_8, vget_low_u32(values));
                    let high = vaddw_high_u32(frame_8, values);
                    vst1q_u8(target, vreinterpretq_u8_u64(low));
                    vst1q_u8(target.add(16), vreinterpretq_u8_u64(high));
                }
            }
        }
    }
}

/// The runs of 32 integers of `packed_width` bits at the start of `packed` (no more than [`direct_runs`] gives), one
/// for each 32 of `out`: with `frame` added and turned into doubles as [`AlpFloat::decode`] does, times `factor`
/// and then `fraction`.
#[cfg(target_arch = "aarch64")]
fn unpack_alp_runs(packed: &[u8], packed_width: usize, frame: u64, factor: f64, fraction: f64, out: &mut [f64]) {
    macro_rules! widths {
        ($($bits:literal)*) => {
            // a factor of 1 leaves each value as it is (exactly), and its product is left out
            match (packed_width, factor == 1.0) {
                $(($bits, true) => unpack_alp_runs_of::<$bits, false>(packed, frame, factor, fraction, out),
                ($bits, false) => unpack_alp_runs_of::<$bits, true>(packed, frame, factor, fraction, out),)*
                _ => unreachable!("a bit width past {MAX_LANE_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25);
}

/// [`unpack_alp_runs`] of values of `W` bits: as [`unpack_runs_of`] to 8 bytes, with the conversion and the two
/// products done on the lanes before they are stored, in the order [`AlpFloat::decode`] does them; without the
/// product by `factor` where it is 1 (not `FACTOR`).
#[cfg(target_arch = "aarch64")]
fn unpack_alp_runs_of<const W: usize, const FACTOR: bool>(
    packed: &[u8],
    frame: u64,
    factor: f64,
    fraction: f64,
    out: &mut [f64],
) {
    use std::arch::aarch64::*;
    let run_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let (runs, _) = out.as_chunks_mut::<ALGORITHM_GROUP_SIZE>();
    assert!(W <= MAX_LANE_WIDTH && packed.len() >= runs.len() * run_bytes + LANE_PADDING);
    let shuffles = const { [lane_shuffle::<W>(0), lane_shuffle::<W>((4 * W) % 8)] };
    // SAFETY: NEON is part of every aarch64 target. The reads are those of `unpack_runs_of`, which the assertion
    // checked the same way. Run `r` writes its 32 doubles, the array `run`, two at a time from `n * 4` and
    // `n * 4 + 2` with `n` below 8: they end at 32 at most.
    unsafe {
        let mask = vdupq_n_u32((1u32 << W) - 1);
        let bytes = [vld1q_u8(shuffles[0].0.as_ptr()), vld1q_u8(shuffles[1].0.as_ptr())];
        let shifts = [vld1q_s32(shuffles[0].1.as_ptr()), vld1q_s32(shuffles[1].1.as_ptr())];
        let (frame, factor, fraction) = (vdupq_n_u64(frame), vdupq_n_f64(factor), vdupq_n_f64(fraction));
        for (r, run) in runs.iter_mut().enumerate() {
            let source = packed.as_ptr().add(r * run_bytes);
            let target = run.as_mut_ptr();
            for n in 0..ALGORITHM_GROUP_SIZE / 4 {
                let words = vreinterpretq_u32_u8(vqtbl1q_u8(vld1q_u8(source.add(n * 4 * W / 8)), bytes[n % 2]));
                let values = vandq_u32(vshlq_u32(words, shifts[n % 2]), mask);
                let low = vreinterpretq_s64_u64(vaddw_u32(frame, vget_low_u32(values)));
                let high = vreinterpretq_s64_u64(vaddw_high_u32(frame, values));
                let (mut low, mut high) = (vcvtq_f64_s64(low), vcvtq_f64_s64(high));
                if FACTOR {
                    (low, high) = (vmulq_f64(low, factor), vmulq_f64(high, factor));
                }
                let (low, high) = (vmulq_f64(low, fraction), vmulq_f64(high, fraction));
                vst1q_f64(target.add(n * 4), low);
                vst1q_f64(target.add(n * 4 + 2), high);
            }
        }
    }
}

/// [`unpack_alp_runs`] with AVX-512 VBMI: sixteen values from a `vpermb` as [`unpack_runs_vbmi`] unpacks them, with
/// the frame added in 64-bit lanes, turned into doubles (AVX-512 DQ) and multiplied by `factor` (where it is not 1)
/// and then `fraction`, in the order [`AlpFloat::decode`] does them, eight at a time.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
fn unpack_alp_runs_vbmi(packed: &[u8], packed_width: usize, frame: u64, factor: f64, fraction: f64, out: &mut [f64]) {
    macro_rules! widths {
        ($($bits:literal)*) => {
            match (packed_width, factor == 1.0) {
                $(($bits, true) => unpack_alp_runs_vbmi_of::<$bits, false>(packed, frame, factor, fraction, out),
                ($bits, false) => unpack_alp_runs_vbmi_of::<$bits, true>(packed, frame, factor, fraction, out),)*
                _ => unreachable!("a bit width past {MAX_LANE_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25);
}

/// [`unpack_alp_runs_vbmi`] of values of `W` bits; without the product by `factor` where it is 1 (not `FACTOR`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
#[inline]
fn unpack_alp_runs_vbmi_of<const W: usize, const FACTOR: bool>(
    packed: &[u8],
    frame: u64,
    factor: f64,
    fraction: f64,
    out: &mut [f64],
) {
    use std::arch::x86_64::*;
    let run_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let (runs, _) = out.as_chunks_mut::<ALGORITHM_GROUP_SIZE>();
    assert!(W <= MAX_LANE_WIDTH && packed.len() >= runs.len() * run_bytes + LANE_PADDING);
    let (bytes, shifts) = const { vbmi_shuffle::<W>() };
    let read = const { 15 * W / 8 + 4 };
    let load: u64 = (1 << read) - 1;
    // SAFETY: the processor has AVX-512 F, BW, DQ and VBMI, as this function is compiled for. The reads are those of
    // `unpack_runs_vbmi_of`, which the assertion checked the same way. Run `r` writes its 32 doubles, the array
    // `run`, eight at a time from `16 * half + 8 * k` with `half` and `k` 0 or 1: they end at 32 at most. Neither the
    // loads nor the stores need alignment.
    unsafe {
        let index = _mm512_loadu_si512(bytes.as_ptr().cast());
        let shift = _mm512_loadu_si512(shifts.as_ptr().cast());
        let mask = _mm512_set1_epi32(((1u64 << W) - 1) as i32);
        let frame = _mm512_set1_epi64(frame as i64);
        let (factor, fraction) = (_mm512_set1_pd(factor), _mm512_set1_pd(fraction));
        for (r, run) in runs.iter_mut().enumerate() {
            let source = packed.as_ptr().add(r * run_bytes);
            let target = run.as_mut_ptr();
            for half in 0..2 {
                let packed = _mm512_maskz_loadu_epi8(load, source.add(2 * W * half).cast());
                let values = _mm512_and_si512(_mm512_srlv_epi32(_mm512_permutexvar_epi8(index, packed), shift), mask);
                let halves = [_mm512_castsi512_si256(values), _mm512_extracti64x4_epi64::<1>(values)];
                for (k, values) in halves.into_iter().enumerate() {
                    let encoded = _mm512_add_epi64(_mm512_cvtepu32_epi64(values), frame);
                    let mut doubles = _mm512_cvtepi64_pd(encoded);
                    if FACTOR {
                        doubles = _mm512_mul_pd(doubles, factor);
                    }
                    _mm512_storeu_pd(target.add(16 * half + 8 * k), _mm512_mul_pd(doubles, fraction));
                }
            }
        }
    }
}

/// [`unpack_alp_runs_vbmi`] to floats: the frame added in 64-bit lanes, turned into floats eight at a time
/// (`vcvtqq2ps`, one rounding, as `as f32`), and multiplied by `factor` (where it is not 1) and then `fraction` in
/// sixteen 32-bit lanes, in the order [`AlpFloat::decode`] does them for `f32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
fn unpack_alp_runs_vbmi_f32(
    packed: &[u8],
    packed_width: usize,
    frame: u64,
    factor: f32,
    fraction: f32,
    out: &mut [f32],
) {
    macro_rules! widths {
        ($($bits:literal)*) => {
            match (packed_width, factor == 1.0) {
                $(($bits, true) => unpack_alp_runs_vbmi_f32_of::<$bits, false>(packed, frame, factor, fraction, out),
                ($bits, false) => unpack_alp_runs_vbmi_f32_of::<$bits, true>(packed, frame, factor, fraction, out),)*
                _ => unreachable!("a bit width past {MAX_LANE_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25);
}

/// [`unpack_alp_runs_vbmi_f32`] of values of `W` bits; without the product by `factor` where it is 1 (not `FACTOR`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
#[inline]
fn unpack_alp_runs_vbmi_f32_of<const W: usize, const FACTOR: bool>(
    packed: &[u8],
    frame: u64,
    factor: f32,
    fraction: f32,
    out: &mut [f32],
) {
    use std::arch::x86_64::*;
    let run_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let (runs, _) = out.as_chunks_mut::<ALGORITHM_GROUP_SIZE>();
    assert!(W <= MAX_LANE_WIDTH && packed.len() >= runs.len() * run_bytes + LANE_PADDING);
    let (bytes, shifts) = const { vbmi_shuffle::<W>() };
    let read = const { 15 * W / 8 + 4 };
    let load: u64 = (1 << read) - 1;
    // SAFETY: the processor has AVX-512 F, BW, DQ and VBMI, as this function is compiled for. The reads are those of
    // `unpack_runs_vbmi_of`, which the assertion checked the same way. Run `r` writes its 32 floats, the array `run`,
    // sixteen at a time from `16 * half` with `half` 0 or 1: they end at 32. Neither the loads nor the stores need
    // alignment.
    unsafe {
        let index = _mm512_loadu_si512(bytes.as_ptr().cast());
        let shift = _mm512_loadu_si512(shifts.as_ptr().cast());
        let mask = _mm512_set1_epi32(((1u64 << W) - 1) as i32);
        let frame = _mm512_set1_epi64(frame as i64);
        let (factor, fraction) = (_mm512_set1_ps(factor), _mm512_set1_ps(fraction));
        for (r, run) in runs.iter_mut().enumerate() {
            let source = packed.as_ptr().add(r * run_bytes);
            let target = run.as_mut_ptr();
            for half in 0..2 {
                let packed = _mm512_maskz_loadu_epi8(load, source.add(2 * W * half).cast());
                let values = _mm512_and_si512(_mm512_srlv_epi32(_mm512_permutexvar_epi8(index, packed), shift), mask);
                let low = _mm512_add_epi64(_mm512_cvtepu32_epi64(_mm512_castsi512_si256(values)), frame);
                let high = _mm512_add_epi64(_mm512_cvtepu32_epi64(_mm512_extracti64x4_epi64::<1>(values)), frame);
                let low = _mm512_castps256_ps512(_mm512_cvtepi64_ps(low));
                let mut floats = _mm512_insertf32x8::<1>(low, _mm512_cvtepi64_ps(high));
                if FACTOR {
                    floats = _mm512_mul_ps(floats, factor);
                }
                _mm512_storeu_ps(target.add(16 * half), _mm512_mul_ps(floats, fraction));
            }
        }
    }
}

/// [`unpack_runs`] of values of `W` bits to `SIZE` bytes (4 or 8), each the sum of `carry`, the values up to it and
/// `frame` for each of them. Gives the last one.
#[cfg(target_arch = "aarch64")]
fn unpack_delta_runs_of<const W: usize, const SIZE: usize>(
    packed: &[u8],
    frame: u64,
    mut carry: u64,
    out: &mut [u8],
) -> u64 {
    use std::arch::aarch64::*;
    let run_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let (runs, _) = out.as_chunks_mut::<SIZE>();
    let (runs, _) = runs.as_chunks_mut::<ALGORITHM_GROUP_SIZE>();
    assert!(W <= MAX_LANE_WIDTH && matches!(SIZE, 4 | 8) && packed.len() >= runs.len() * run_bytes + LANE_PADDING);
    let shuffles = const { [lane_shuffle::<W>(0), lane_shuffle::<W>((4 * W) % 8)] };
    // a frame within 2^25 either way is added to each value before they are added up, in 32 bits: a value of at most
    // 25 bits with it stays within 2^26 either way, and 32 of them within 2^31
    let small = (frame as i64).unsigned_abs() < 1 << 25;
    if small {
        return unpack_small_delta_runs_of::<W, SIZE>(packed, frame as i32, carry, runs, run_bytes, shuffles);
    }
    // what the frames add up to at each value of a run
    let frames: [u64; ALGORITHM_GROUP_SIZE] = std::array::from_fn(|i| frame.wrapping_mul(i as u64 + 1));
    // SAFETY: as in `unpack_runs_of`; the loads of `frames` from `n * 4` and `n * 4 + 2` on, two values each, end at
    // 32 at most, its length.
    unsafe {
        let mask = vdupq_n_u32((1u32 << W) - 1);
        let zero = vdupq_n_u32(0);
        let bytes = [vld1q_u8(shuffles[0].0.as_ptr()), vld1q_u8(shuffles[1].0.as_ptr())];
        let shifts = [vld1q_s32(shuffles[0].1.as_ptr()), vld1q_s32(shuffles[1].1.as_ptr())];
        for (r, run) in runs.iter_mut().enumerate() {
            let source = packed.as_ptr().add(r * run_bytes);
            let target = run.as_mut_ptr().cast::<u8>();
            let start = vdupq_n_u64(carry);
            // 32 values of at most 25 bits add up to fewer than 31
            let mut before = zero;
            for n in 0..ALGORITHM_GROUP_SIZE / 4 {
                let words = vreinterpretq_u32_u8(vqtbl1q_u8(vld1q_u8(source.add(n * 4 * W / 8)), bytes[n % 2]));
                let values = vandq_u32(vshlq_u32(words, shifts[n % 2]), mask);
                let pairs = vaddq_u32(values, vextq_u32::<3>(zero, values));
                let sums = vaddq_u32(vaddq_u32(pairs, vextq_u32::<2>(zero, pairs)), before);
                before = vdupq_laneq_u32::<3>(sums);
                let base = vaddq_u64(start, vld1q_u64(frames.as_ptr().add(n * 4)));
                let next_base = vaddq_u64(start, vld1q_u64(frames.as_ptr().add(n * 4 + 2)));
                let low = vaddw_u32(base, vget_low_u32(sums));
                let high = vaddw_high_u32(next_base, sums);
                let target = target.add(n * 4 * SIZE);
                if SIZE == 4 {
                    let narrow = vmovn_high_u64(vmovn_u64(low), high);
                    vst1q_u8(target, vreinterpretq_u8_u32(narrow));
                } else {
                    vst1q_u8(target, vreinterpretq_u8_u64(low));
                    vst1q_u8(target.add(16), vreinterpretq_u8_u64(high));
                }
            }
            carry = carry
                .wrapping_add(frames[ALGORITHM_GROUP_SIZE - 1])
                .wrapping_add(u64::from(vgetq_lane_u32::<0>(before)));
        }
    }
    carry
}

/// [`unpack_delta_runs_of`] of `runs`, whose frame `frame` is within 2^25 either way: added to each value before they
/// are added up, in 32 bits, and the sums widened with their sign onto `carry`. Gives the last one.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn unpack_small_delta_runs_of<const W: usize, const SIZE: usize>(
    packed: &[u8],
    frame: i32,
    mut carry: u64,
    runs: &mut [[[u8; SIZE]; ALGORITHM_GROUP_SIZE]],
    run_bytes: usize,
    shuffles: [([u8; 16], [i32; 4]); 2],
) -> u64 {
    use std::arch::aarch64::*;
    assert!(W <= MAX_LANE_WIDTH && matches!(SIZE, 4 | 8) && packed.len() >= runs.len() * run_bytes + LANE_PADDING);
    assert!(frame.unsigned_abs() < 1 << 25);
    // SAFETY: as in `unpack_delta_runs_of`, whose reads and writes these are, checked by the same assertion.
    unsafe {
        let mask = vdupq_n_u32((1u32 << W) - 1);
        let zero = vdupq_n_s32(0);
        let frame = vdupq_n_s32(frame);
        let bytes = [vld1q_u8(shuffles[0].0.as_ptr()), vld1q_u8(shuffles[1].0.as_ptr())];
        let shifts = [vld1q_s32(shuffles[0].1.as_ptr()), vld1q_s32(shuffles[1].1.as_ptr())];
        for (r, run) in runs.iter_mut().enumerate() {
            let source = packed.as_ptr().add(r * run_bytes);
            let target = run.as_mut_ptr().cast::<u8>();
            let start = vdupq_n_s64(carry as i64);
            let mut before = zero;
            for n in 0..ALGORITHM_GROUP_SIZE / 4 {
                let words = vreinterpretq_u32_u8(vqtbl1q_u8(vld1q_u8(source.add(n * 4 * W / 8)), bytes[n % 2]));
                let values = vaddq_s32(
                    vreinterpretq_s32_u32(vandq_u32(vshlq_u32(words, shifts[n % 2]), mask)),
                    frame,
                );
                let pairs = vaddq_s32(values, vextq_s32::<3>(zero, values));
                let sums = vaddq_s32(vaddq_s32(pairs, vextq_s32::<2>(zero, pairs)), before);
                before = vdupq_laneq_s32::<3>(sums);
                let low = vaddw_s32(start, vget_low_s32(sums));
                let high = vaddw_high_s32(start, sums);
                let target = target.add(n * 4 * SIZE);
                if SIZE == 4 {
                    let narrow = vmovn_high_s64(vmovn_s64(low), high);
                    vst1q_u8(target, vreinterpretq_u8_s32(narrow));
                } else {
                    vst1q_u8(target, vreinterpretq_u8_s64(low));
                    vst1q_u8(target.add(16), vreinterpretq_u8_s64(high));
                }
            }
            carry = carry.wrapping_add(i64::from(vgetq_lane_s32::<0>(before)) as u64);
        }
    }
    carry
}

/// For each value of four that start `first` bits into a byte, `W` bits each: the four bytes it is in, as the
/// indexes of a byte shuffle, and how far to shift them right (negative, as `USHL` takes it).
#[cfg(target_arch = "aarch64")]
const fn lane_shuffle<const W: usize>(first: usize) -> ([u8; 16], [i32; 4]) {
    let mut bytes = [0u8; 16];
    let mut shifts = [0i32; 4];
    let mut lane = 0;
    while lane < 4 {
        let bit = first + lane * W;
        shifts[lane] = -((bit % 8) as i32);
        let mut byte = 0;
        while byte < 4 {
            bytes[lane * 4 + byte] = (bit / 8 + byte) as u8;
            byte += 1;
        }
        lane += 1;
    }
    (bytes, shifts)
}

/// The 32 values of `W` bits (at most [`MAX_LANE_WIDTH`]) at the start of `group`, which has [`LANE_PADDING`] bytes
/// past them.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn unpack_lanes<const W: usize>(group: &[u8], values: &mut [u32; ALGORITHM_GROUP_SIZE]) {
    use std::arch::aarch64::{vandq_u32, vdupq_n_u32, vld1q_s32, vld1q_u8, vqtbl1q_u8, vreinterpretq_u32_u8};
    use std::arch::aarch64::{vshlq_u32, vst1q_u32};
    assert!(W <= MAX_LANE_WIDTH && group.len() >= ALGORITHM_GROUP_SIZE * W / 8 + LANE_PADDING);
    // eight values take `W` bytes, so the first four of each eight start at a bit of a byte that is the same for
    // all, and so do the other four
    let shuffles = const { [lane_shuffle::<W>(0), lane_shuffle::<W>((4 * W) % 8)] };
    // SAFETY: NEON is part of every aarch64 target. Four values from value `i` on are read from byte `i * W / 8`,
    // with `i` at most 28: 16 bytes from there end before `group`'s `32 * W / 8 + 16`, which the assertion checked.
    // The four lanes written from `i` on end at 32 at most, the length of `values`.
    unsafe {
        let mask = vdupq_n_u32((1u32 << W) - 1);
        for (n, lanes) in values.chunks_exact_mut(4).enumerate() {
            let (bytes, shifts) = &shuffles[n % 2];
            let packed = vld1q_u8(group.as_ptr().add(n * 4 * W / 8));
            let words = vreinterpretq_u32_u8(vqtbl1q_u8(packed, vld1q_u8(bytes.as_ptr())));
            let shifted = vshlq_u32(words, vld1q_s32(shifts.as_ptr()));
            vst1q_u32(lanes.as_mut_ptr(), vandq_u32(shifted, mask));
        }
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn unpack_lanes<const W: usize>(group: &[u8], values: &mut [u32; ALGORITHM_GROUP_SIZE]) {
    assert!(W <= MAX_LANE_WIDTH && group.len() >= ALGORITHM_GROUP_SIZE * W / 8 + LANE_PADDING);
    let mask = (1u32 << W) - 1;
    for (i, value) in values.iter_mut().enumerate() {
        let bit = i * W;
        let word = u32::from_le_bytes(group[bit / 8..bit / 8 + 4].try_into().expect("4 bytes"));
        *value = (word >> (bit % 8)) & mask;
    }
}

/// For each of sixteen values of `W` bits from the start of a byte: the four bytes it is in, as the indexes of a
/// `vpermb`, and how far to shift them right. Sixteen values take `2 * W` bytes, so every sixteen start so.
#[cfg(target_arch = "x86_64")]
const fn vbmi_shuffle<const W: usize>() -> ([u8; 64], [u32; 16]) {
    let mut bytes = [0u8; 64];
    let mut shifts = [0u32; 16];
    let mut lane = 0;
    while lane < 16 {
        let bit = lane * W;
        shifts[lane] = (bit % 8) as u32;
        let mut byte = 0;
        while byte < 4 {
            bytes[lane * 4 + byte] = (bit / 8 + byte) as u8;
            byte += 1;
        }
        lane += 1;
    }
    (bytes, shifts)
}

/// The 32 values of `W` bits (at most [`MAX_LANE_WIDTH`]) at the start of `group`, which has [`LANE_PADDING`] bytes
/// past them, sixteen at a time: the bytes of each value moved into its lane by one `vpermb`, shifted and masked.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
#[inline]
fn unpack_lanes_vbmi<const W: usize>(group: &[u8], values: &mut [u32; ALGORITHM_GROUP_SIZE]) {
    use std::arch::x86_64::{
        _mm512_and_si512, _mm512_loadu_si512, _mm512_maskz_loadu_epi8, _mm512_permutexvar_epi8, _mm512_set1_epi32,
        _mm512_srlv_epi32, _mm512_storeu_si512,
    };
    assert!(W <= MAX_LANE_WIDTH && group.len() >= ALGORITHM_GROUP_SIZE * W / 8 + LANE_PADDING);
    let (bytes, shifts) = const { vbmi_shuffle::<W>() };
    // the bytes sixteen values are in: four from the last one's first byte (50 at most)
    let read = const { 15 * W / 8 + 4 };
    let load: u64 = (1 << read) - 1;
    // SAFETY: the processor has AVX-512 F, BW and VBMI, as this function is compiled for. Half `h` (0 or 1) reads
    // `read` bytes from byte `2 * W * h`: those past them are masked off, and a masked load reads none of them. The
    // last byte read is before `2 * W + 15 * W / 8 + 4`, at most `4 * W + 16`, the length the assertion checked.
    // It writes sixteen `u32`s from value `16 * h`, which end at 32 at most, the length of `values`; neither the
    // loads nor the stores need alignment.
    unsafe {
        let index = _mm512_loadu_si512(bytes.as_ptr().cast());
        let shift = _mm512_loadu_si512(shifts.as_ptr().cast());
        let mask = _mm512_set1_epi32(((1u64 << W) - 1) as i32);
        for half in 0..2 {
            let packed = _mm512_maskz_loadu_epi8(load, group.as_ptr().add(2 * W * half).cast());
            let lanes = _mm512_and_si512(_mm512_srlv_epi32(_mm512_permutexvar_epi8(index, packed), shift), mask);
            _mm512_storeu_si512(values.as_mut_ptr().add(16 * half).cast(), lanes);
        }
    }
}

/// For each of eight values of `W` bits from the start of a byte: the eight bytes it is in, as the indexes of a
/// `vpermb`, and how far to shift them right. Eight values take `W` bytes, so every eight start so.
#[cfg(target_arch = "x86_64")]
const fn vbmi_shuffle_64<const W: usize>() -> ([u8; 64], [u64; 8]) {
    let mut bytes = [0u8; 64];
    let mut shifts = [0u64; 8];
    let mut lane = 0;
    while lane < 8 {
        let bit = lane * W;
        shifts[lane] = (bit % 8) as u64;
        let mut byte = 0;
        while byte < 8 {
            bytes[lane * 8 + byte] = (bit / 8 + byte) as u8;
            byte += 1;
        }
        lane += 1;
    }
    (bytes, shifts)
}

/// [`unpack_32`] with AVX-512 VBMI: eight values at a time, the bytes of each moved into its lane by one `vpermb`,
/// shifted and masked.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
#[inline]
fn unpack_32_vbmi<const W: usize>(group: &[u8], values: &mut [u64; ALGORITHM_GROUP_SIZE]) {
    use std::arch::x86_64::{
        _mm512_and_si512, _mm512_loadu_si512, _mm512_maskz_loadu_epi8, _mm512_permutexvar_epi8, _mm512_set1_epi64,
        _mm512_srlv_epi64, _mm512_storeu_si512,
    };
    assert!(W <= MAX_GROUP_WIDTH && group.len() >= ALGORITHM_GROUP_SIZE * W / 8 + 8);
    let (bytes, shifts) = const { vbmi_shuffle_64::<W>() };
    // the bytes eight values are in: eight from the last one's first byte (57 at most)
    let read = const { 7 * W / 8 + 8 };
    let load: u64 = (1 << read) - 1;
    let mask = if W == 0 { 0 } else { u64::MAX >> (64 - W) };
    // SAFETY: the processor has AVX-512 F, BW and VBMI, as this function is compiled for. Quarter `q` (0 to 3) reads
    // `read` bytes from byte `W * q`: those past them are masked off, and a masked load reads none of them. The last
    // byte read is before `3 * W + 7 * W / 8 + 8`, at most `4 * W + 8`, the length the assertion checked. It writes
    // eight `u64`s from value `8 * q`, which end at 32 at most, the length of `values`; neither the loads nor the
    // stores need alignment.
    unsafe {
        let index = _mm512_loadu_si512(bytes.as_ptr().cast());
        let shift = _mm512_loadu_si512(shifts.as_ptr().cast());
        let mask = _mm512_set1_epi64(mask as i64);
        for quarter in 0..4 {
            let packed = _mm512_maskz_loadu_epi8(load, group.as_ptr().add(W * quarter).cast());
            let lanes = _mm512_and_si512(_mm512_srlv_epi64(_mm512_permutexvar_epi8(index, packed), shift), mask);
            _mm512_storeu_si512(values.as_mut_ptr().add(8 * quarter).cast(), lanes);
        }
    }
}

/// The 32 values of `W` bits at the start of `group`, which has 8 bytes past them.
#[inline(always)]
fn unpack_32<const W: usize>(group: &[u8], values: &mut [u64; ALGORITHM_GROUP_SIZE]) {
    // one check here, so that the constant offsets below need none
    assert!(group.len() >= ALGORITHM_GROUP_SIZE * W / 8 + 8);
    let mask = if W == 0 { 0 } else { u64::MAX >> (64 - W) };
    for (i, value) in values.iter_mut().enumerate() {
        let bit = i * W;
        let word = u64::from_le_bytes(group[bit / 8..bit / 8 + 8].try_into().expect("8 bytes"));
        *value = (word >> (bit % 8)) & mask;
    }
}

/// The bits from `bit` on that `mask` keeps (at most 57 of them): one load of the 8 bytes there.
fn load_bits(data: &[u8], bit: usize, mask: u64) -> u64 {
    let at = bit / 8;
    let word = match data.get(at..at + 8) {
        Some(word) => u64::from_le_bytes(word.try_into().expect("8 bytes")),
        None => {
            let mut word = [0u8; 8];
            let available = data.len().saturating_sub(at).min(8);
            word[..available].copy_from_slice(&data[at..at + available]);
            u64::from_le_bytes(word)
        }
    };
    (word >> (bit % 8)) & mask
}

/// Where a decoder puts the bytes of its values, in order: a buffer that grows, or a vector's own memory.
pub trait ByteSink {
    fn push(&mut self, bytes: &[u8]);

    /// The next `bytes` bytes to write in place, which count as pushed, where the sink has them all.
    fn room(&mut self, bytes: usize) -> Option<&mut [u8]>;
}

impl ByteSink for Vec<u8> {
    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }

    fn room(&mut self, bytes: usize) -> Option<&mut [u8]> {
        let written = self.len();
        self.resize(written + bytes, 0);
        Some(&mut self[written..])
    }
}

/// A [`ByteSink`] of memory of a given size: what is pushed past its end is dropped, as a column's values past its
/// rows are.
pub struct SliceSink<'a> {
    target: &'a mut [u8],
    written: usize,
}

impl<'a> SliceSink<'a> {
    pub fn new(target: &'a mut [u8]) -> Self {
        Self { target, written: 0 }
    }
}

impl ByteSink for SliceSink<'_> {
    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        let fits = bytes.len().min(self.target.len() - self.written);
        self.target[self.written..self.written + fits].copy_from_slice(&bytes[..fits]);
        self.written += fits;
    }

    fn room(&mut self, bytes: usize) -> Option<&mut [u8]> {
        let room = self.target.get_mut(self.written..self.written + bytes)?;
        self.written += bytes;
        Some(room)
    }
}

/// [`unpack`] of values of at most 57 bits into values of at most 8 bytes, with the frame (and for
/// DELTA_FOR the running sum) added, written at their width 32 at a time.
#[allow(clippy::too_many_arguments, reason = "the parts of a FOR group")]
fn unpack_narrow(
    packed: &[u8],
    rows: usize,
    packed_width: usize,
    frame: u64,
    delta: bool,
    mut carry: u64,
    width: usize,
    out: &mut impl ByteSink,
) {
    // the runs of 32 that can be unpacked where they go, and then what is left of the rows
    let runs = direct_runs(packed, rows, packed_width, width);
    let (packed, rows) = match out.room(runs * ALGORITHM_GROUP_SIZE * width) {
        Some(target) if runs > 0 => {
            carry = unpack_runs(packed, packed_width, frame, delta.then_some(carry), width, target);
            (
                &packed[runs * ALGORITHM_GROUP_SIZE * packed_width / 8..],
                rows - runs * ALGORITHM_GROUP_SIZE,
            )
        }
        _ => (packed, rows),
    };
    macro_rules! write_group {
        ($ty:ty, $values:ident) => {{
            const SIZE: usize = std::mem::size_of::<$ty>();
            let mut group = [0 as $ty; ALGORITHM_GROUP_SIZE];
            if delta {
                for (slot, &value) in group.iter_mut().zip($values) {
                    carry = u64::from(value).wrapping_add(frame).wrapping_add(carry);
                    *slot = carry as $ty;
                }
            } else {
                for (slot, &value) in group.iter_mut().zip($values) {
                    *slot = u64::from(value).wrapping_add(frame) as $ty;
                }
            }
            if cfg!(target_endian = "little") {
                // SAFETY: an integer has no padding, so its memory is `SIZE` initialized bytes, which on a
                // little-endian machine are those of the file
                let bytes = unsafe { &*std::ptr::from_ref(&group).cast::<[u8; ALGORITHM_GROUP_SIZE * SIZE]>() };
                out.push(&bytes[..$values.len() * SIZE]);
            } else {
                for value in &group[..$values.len()] {
                    out.push(&value.to_le_bytes());
                }
            }
        }};
    }
    macro_rules! write_all {
        ($ty:ty) => {{
            if packed_width <= MAX_LANE_WIDTH {
                unpack_groups_u32(packed, rows, packed_width, |values| write_group!($ty, values));
            } else {
                unpack_groups(packed, rows, packed_width, |values| write_group!($ty, values));
            }
        }};
    }
    match width {
        1 => write_all!(u8),
        2 => write_all!(u16),
        4 => write_all!(u32),
        _ => write_all!(u64),
    }
}

/// `BitpackingFetchRow` for many rows: the values of `rows` (ascending, from the segment's start) of a
/// bit-packed segment, read one by one where the mode allows (CONSTANT, CONSTANT_DELTA and FOR of up to
/// 57 bits); otherwise the segment is decoded once and the rows taken from it.
pub fn bitpacking_rows(segment: &[u8], count: usize, width: usize, rows: &[u32], out: &mut Vec<u8>) -> Result<()> {
    const HEADER_SIZE: usize = 8;
    const CONSTANT: u32 = 2;
    const CONSTANT_DELTA: u32 = 3;
    const FOR: u32 = 5;
    // a group whose values depend on those before them (DELTA_FOR, CONSTANT_DELTA's kin): that group decoded, once
    let mut decoded: Option<(usize, Vec<u8>)> = None;
    let mut take_decoded = |row: usize, out: &mut Vec<u8>| -> Result<()> {
        let group = row / METADATA_GROUP_SIZE;
        if decoded.as_ref().is_none_or(|(at, _)| *at != group) {
            let mut values = Vec::with_capacity(METADATA_GROUP_SIZE * width);
            scan_bitpacking_groups(segment, count, width, group..group + 1, &mut values)?;
            decoded = Some((group, values));
        }
        let (_, values) = decoded.as_ref().expect("just decoded");
        let at = (row % METADATA_GROUP_SIZE) * width;
        out.extend_from_slice(bytes(values, at, width, "a bitpacked value")?);
        Ok(())
    };
    let group_count = count.div_ceil(METADATA_GROUP_SIZE);
    let metadata_end = u64_at(segment, 0, "the header of a bitpacked segment")? as usize;
    let table_start = metadata_end
        .checked_sub(group_count * 4)
        .filter(|&start| start >= HEADER_SIZE)
        .ok_or_else(|| corrupted("Corrupted bitpacking segment: offset is outside the segment"))?;
    let bits = width * 8;
    let mask = if bits == 128 { u128::MAX } else { (1 << bits) - 1 };
    let number = |data: &[u8], at: usize| -> Result<u128> {
        let mut value = [0; 16];
        value[..width].copy_from_slice(bytes(data, at, width, "a value of a bitpacking group")?);
        Ok(u128::from_le_bytes(value))
    };
    // the FOR group of the last row: its index, frame, width, the mask of its values and its packed values
    let mut current: Option<(usize, u64, usize, u64, &[u8])> = None;
    out.reserve(rows.len() * width);
    for &row in rows {
        let row = row as usize;
        if row >= count {
            return Err(out_of_bounds("a bitpacked row"));
        }
        let index = row / METADATA_GROUP_SIZE;
        let local = row % METADATA_GROUP_SIZE;
        if let Some((group, frame, packed_width, packed_mask, packed)) = current
            && group == index
        {
            // a FOR group holds values of at most 8 bytes, which wrap as those of their width do
            let value = load_bits(packed, local * packed_width, packed_mask).wrapping_add(frame);
            push_le(out, value, width);
            continue;
        }
        let encoded = u32_at(
            segment,
            table_start + (group_count - 1 - index) * 4,
            "bitpacking metadata",
        )?;
        let (offset, mode) = ((encoded & 0xFFFFFF) as usize, encoded >> 24);
        let end = if index + 1 < group_count {
            (u32_at(
                segment,
                table_start + (group_count - 2 - index) * 4,
                "bitpacking metadata",
            )? & 0xFFFFFF) as usize
        } else {
            table_start
        };
        if offset < HEADER_SIZE || offset > end || end > table_start {
            return Err(corrupted(
                "Corrupted bitpacking segment: group offsets do not describe a range in the data region",
            ));
        }
        let data = &segment[offset..end];
        let value = match mode {
            CONSTANT => number(data, 0)?,
            CONSTANT_DELTA => {
                let (frame, delta) = (number(data, 0)?, number(data, width)?);
                delta.wrapping_mul(local as u128).wrapping_add(frame)
            }
            FOR if width <= 8 => {
                let frame = number(data, 0)?;
                let packed_width = number(data, width)? as usize;
                if packed_width > 57 {
                    take_decoded(row, out)?;
                    continue;
                }
                let packed = data
                    .get(width * 2..)
                    .ok_or_else(|| out_of_bounds("a bitpacking group"))?;
                let rows_here = METADATA_GROUP_SIZE.min(count - index * METADATA_GROUP_SIZE);
                bytes(packed, 0, packed_size(rows_here, packed_width), "a bitpacking group")?;
                let packed_mask = if packed_width == 0 {
                    0
                } else {
                    u64::MAX >> (64 - packed_width)
                };
                current = Some((index, frame as u64, packed_width, packed_mask, packed));
                u128::from(load_bits(packed, local * packed_width, packed_mask)).wrapping_add(frame)
            }
            _ => {
                take_decoded(row, out)?;
                continue;
            }
        };
        out.extend_from_slice(&(value & mask).to_le_bytes()[..width]);
    }
    Ok(())
}

/// Appends the low `width` bytes of `value`, little-endian: a store of the width's size for those of integers.
#[inline]
fn push_le(out: &mut Vec<u8>, value: u64, width: usize) {
    match width {
        1 => out.push(value as u8),
        2 => out.extend_from_slice(&(value as u16).to_le_bytes()),
        4 => out.extend_from_slice(&(value as u32).to_le_bytes()),
        8 => out.extend_from_slice(&value.to_le_bytes()),
        _ => out.extend_from_slice(&value.to_le_bytes()[..width]),
    }
}

/// `BitpackingScanPartial`. A segment is groups of 2048 values, each with its own mode, and a table
/// at the end of where they are, last group first.
pub fn scan_bitpacking(segment: &[u8], count: usize, width: usize, out: &mut impl ByteSink) -> Result<()> {
    scan_bitpacking_groups(segment, count, width, 0..count.div_ceil(METADATA_GROUP_SIZE), out)
}

/// [`scan_bitpacking`] of rows `rows` of the segment only (`BitpackingScanPartial` after `BitpackingSkip`): the groups
/// of [`METADATA_GROUP_SIZE`] rows they are in are decoded into `scratch`, and the rows copied to `out`.
pub fn scan_bitpacking_rows(
    segment: &[u8],
    count: usize,
    width: usize,
    rows: std::ops::Range<usize>,
    scratch: &mut Vec<u8>,
    decoded: &mut std::ops::Range<usize>,
    out: &mut [u8],
) -> Result<()> {
    const GROUP: usize = METADATA_GROUP_SIZE;
    if rows.end > count || out.len() < rows.len() * width {
        return Err(corrupt("rows past the rows of a bitpacked segment"));
    }
    let (mut row, mut written) = (rows.start, 0);
    while row < rows.end {
        let group = row / GROUP;
        let group_end = ((group + 1) * GROUP).min(count);
        let cached = decoded.start <= group && group < decoded.end;
        if !cached && row == group * GROUP && group_end <= rows.end {
            // groups all of whose rows are wanted are decoded where they go
            let mut last = group + 1;
            while last * GROUP < rows.end && ((last + 1) * GROUP).min(count) <= rows.end {
                last += 1;
            }
            let end = (last * GROUP).min(count);
            let target = &mut out[written..written + (end - row) * width];
            scan_bitpacking_groups(segment, count, width, group..last, &mut SliceSink::new(target))?;
            written += (end - row) * width;
            row = end;
            continue;
        }
        // a group of which only some rows are wanted: decoded once, as the rows after these go on in it
        if !cached {
            scratch.clear();
            scan_bitpacking_groups(segment, count, width, group..group + 1, scratch)?;
            *decoded = group..group + 1;
        }
        let to = group_end.min(rows.end);
        let skip = (row - group * GROUP) * width;
        let values = scratch
            .get(skip..skip + (to - row) * width)
            .ok_or_else(|| corrupted("Corrupted bitpacking segment: a group has fewer values than its rows"))?;
        out[written..written + values.len()].copy_from_slice(values);
        written += values.len();
        row = to;
    }
    Ok(())
}

/// The modes of a bitpacked segment's groups.
const BITPACKING_CONSTANT: u32 = 2;
const BITPACKING_CONSTANT_DELTA: u32 = 3;
const BITPACKING_DELTA_FOR: u32 = 4;
const BITPACKING_FOR: u32 = 5;

/// The groups of [`METADATA_GROUP_SIZE`] rows of a bitpacked segment of `count` rows: each with its own mode, and a
/// table at the end of the segment of where they are, last group first.
struct BitpackedGroups<'a> {
    segment: &'a [u8],
    count: usize,
    group_count: usize,
    table_start: usize,
}

impl<'a> BitpackedGroups<'a> {
    fn new(segment: &'a [u8], count: usize) -> Result<Self> {
        const HEADER_SIZE: usize = 8;
        let group_count = count.div_ceil(METADATA_GROUP_SIZE);
        let metadata_end = u64_at(segment, 0, "the header of a bitpacked segment")? as usize;
        let table_start = metadata_end
            .checked_sub(group_count * 4)
            .filter(|&start| start >= HEADER_SIZE)
            .ok_or_else(|| corrupted("Corrupted bitpacking segment: offset is outside the segment"))?;
        bytes(
            segment,
            table_start,
            group_count * 4,
            "the metadata of a bitpacked segment",
        )?;
        Ok(Self {
            segment,
            count,
            group_count,
            table_start,
        })
    }

    fn entry(&self, index: usize) -> Result<(usize, u32)> {
        let encoded = u32_at(
            self.segment,
            self.table_start + (self.group_count - 1 - index) * 4,
            "bitpacking metadata",
        )?;
        Ok(((encoded & 0xFFFFFF) as usize, encoded >> 24))
    }

    /// The mode of group `index`, its bytes, and its rows.
    fn group(&self, index: usize) -> Result<(u32, &'a [u8], usize)> {
        const HEADER_SIZE: usize = 8;
        let (offset, mode) = self.entry(index)?;
        let end = if index + 1 < self.group_count {
            self.entry(index + 1)?.0
        } else {
            self.table_start
        };
        if offset < HEADER_SIZE || offset > end || end > self.table_start {
            return Err(corrupted(
                "Corrupted bitpacking segment: group offsets do not describe a range in the data region",
            ));
        }
        let rows = METADATA_GROUP_SIZE.min(self.count - index * METADATA_GROUP_SIZE);
        Ok((mode, &self.segment[offset..end], rows))
    }
}

/// Per group of [`METADATA_GROUP_SIZE`] rows of a bitpacked segment of `count` integers of `width` bytes, where its
/// values are, as a [`crate::catalog::PackedVector`] whose `byte` is in the segment (its block and dictionary are the
/// caller's to set); `None` where a group is of a mode not known here.
pub fn packed_vectors(
    segment: &[u8],
    count: usize,
    width: usize,
    signed: bool,
) -> Result<Option<Vec<crate::catalog::PackedVector>>> {
    let groups = BitpackedGroups::new(segment, count)?;
    let extend = |value: u64, signed: bool| -> i64 {
        let shift = 64 - 8 * width as u32;
        if signed {
            ((value << shift) as i64) >> shift
        } else {
            ((value << shift) >> shift) as i64
        }
    };
    let raw = |data: &[u8], at: usize| -> Result<u64> {
        let mut value = [0u8; 8];
        value[..width].copy_from_slice(bytes(data, at * width, width, "a bitpacked group")?);
        Ok(u64::from_le_bytes(value))
    };
    let mut vectors = Vec::with_capacity(groups.group_count);
    for index in 0..groups.group_count {
        let (mode, data, rows) = groups.group(index)?;
        let mut vector = crate::catalog::PackedVector {
            base: extend(raw(data, 0)?, signed),
            ..Default::default()
        };
        // the group's numbers before its packed values
        let header = if mode == BITPACKING_DELTA_FOR { 3 } else { 2 };
        match mode {
            BITPACKING_CONSTANT => {}
            // differences have a sign in every type
            BITPACKING_CONSTANT_DELTA => vector.delta = extend(raw(data, 1)?, true),
            BITPACKING_FOR | BITPACKING_DELTA_FOR => {
                let bits = extend(raw(data, 1)?, false) as u64;
                if bits > 8 * width as u64 {
                    return Err(corrupted(
                        "Corrupted bitpacking segment: bit width exceeds the physical type width",
                    ));
                }
                bytes(
                    data,
                    header * width,
                    packed_size(rows, bits as usize),
                    "a bitpacking group",
                )?;
                vector.bits = bits as u32;
                vector.byte = groups.entry(index)?.0 + header * width;
                if mode == BITPACKING_DELTA_FOR {
                    // value `row` is the offset, `row + 1` times the frame, and the packed values up to `row`, at the
                    // type's width: what is added to the first value's is set so that it comes out in 64 bits too, and
                    // the differences to the next ones are right at any width
                    let packed = &data[header * width..];
                    let mut first = [0u8; 8];
                    let known = packed.len().min(8);
                    first[..known].copy_from_slice(&packed[..known]);
                    let first = match bits {
                        64 => u64::from_le_bytes(first),
                        bits => u64::from_le_bytes(first) & ((1 << bits) - 1),
                    };
                    let frame = raw(data, 0)?;
                    let value = extend(raw(data, 2)?.wrapping_add(frame).wrapping_add(first), signed);
                    vector.base = value.wrapping_sub(first as i64);
                    vector.delta = extend(frame, true);
                    vector.running = true;
                }
            }
            _ => return Ok(None),
        }
        vectors.push(vector);
    }
    Ok(Some(vectors))
}

/// The entries of a DICT_FSST segment's dictionary (entry 0 a NULL's), and where in the segment the rows' places in it
/// are packed, with how many bits each; `None` where rows have no places (`FSST_ONLY`) or there are more than
/// `max_entries` entries.
pub fn dict_fsst_codes(
    segment: &[u8],
    count: usize,
    max_entries: usize,
) -> Result<Option<(StringRows, std::ops::Range<usize>, usize)>> {
    if u32_at(segment, 4, "a DICT_FSST segment")? as usize > max_entries {
        return Ok(None);
    }
    let parsed = parse_dict_fsst_as(segment, count, false)?;
    let Some((packed, width)) = parsed.packed_indices.clone() else {
        return Ok(None);
    };
    let mut strings = StringRows::with_capacity(parsed.ends.len());
    for index in 0..parsed.ends.len() {
        parsed.entry(index, &mut strings)?;
    }
    Ok(Some((strings, packed, width)))
}

/// `BitpackingSelect`: the values of rows `rows` (ascending; row `row` is the segment's row `row + delta`, wrapping)
/// of a bitpacked segment of `count` values of `width` bytes, one after another into `out`. A FOR group is unpacked 32
/// values at a time and only the rows wanted written, rather than all of them first and the rows taken from there.
pub fn select_bitpacking_rows(
    segment: &[u8],
    count: usize,
    width: usize,
    rows: &[u32],
    delta: u32,
    out: &mut [u8],
) -> Result<()> {
    let at = |row: u32| row.wrapping_add(delta) as usize;
    if rows.first().is_some_and(|&row| at(row) >= count)
        || rows.last().is_some_and(|&row| at(row) >= count)
        || out.len() < rows.len() * width
    {
        return Err(corrupt("rows past the rows of a bitpacked segment"));
    }
    let groups = BitpackedGroups::new(segment, count)?;
    let number = |data: &[u8], at: usize| -> Result<u64> {
        let mut value = [0; 8];
        value[..width].copy_from_slice(bytes(data, at, width, "a value of a bitpacking group")?);
        Ok(u64::from_le_bytes(value))
    };
    let mut scratch = Vec::new();
    let mut first = 0;
    while first < rows.len() {
        let index = at(rows[first]) / METADATA_GROUP_SIZE;
        let base = index * METADATA_GROUP_SIZE;
        let taken = rows[first..].partition_point(|&row| at(row) < base + METADATA_GROUP_SIZE);
        // the rows of this group, and what makes them rows from its start
        let local = &rows[first..first + taken];
        let local_delta = delta.wrapping_sub(base as u32);
        let target = &mut out[first * width..(first + taken) * width];
        first += taken;
        let (mode, data, group_rows) = groups.group(index)?;
        if width <= 8 {
            match mode {
                BITPACKING_CONSTANT => {
                    let value = number(data, 0)?.to_le_bytes();
                    for slot in target.chunks_exact_mut(width) {
                        slot.copy_from_slice(&value[..width]);
                    }
                    continue;
                }
                BITPACKING_CONSTANT_DELTA => {
                    let (frame, step) = (number(data, 0)?, number(data, width)?);
                    for (slot, &row) in target.chunks_exact_mut(width).zip(local) {
                        let row = row.wrapping_add(local_delta);
                        let value = step.wrapping_mul(u64::from(row)).wrapping_add(frame);
                        slot.copy_from_slice(&value.to_le_bytes()[..width]);
                    }
                    continue;
                }
                BITPACKING_FOR => {
                    let frame = number(data, 0)?;
                    let packed_width = number(data, width)? as usize;
                    if packed_width > width * 8 {
                        return Err(corrupted(
                            "Corrupted bitpacking segment: bit width exceeds the physical type width",
                        ));
                    }
                    if packed_width <= MAX_GROUP_WIDTH {
                        let packed = data
                            .get(width * 2..)
                            .ok_or_else(|| out_of_bounds("a bitpacking group"))?;
                        bytes(packed, 0, packed_size(group_rows, packed_width), "a bitpacking group")?;
                        // on to the segment's end: the last run of a group is read with the bytes after it
                        let packed = &segment[groups.entry(index)?.0 + width * 2..];
                        select_narrow(packed, packed_width, frame, local, local_delta, width, target);
                        continue;
                    }
                }
                _ => {}
            }
        }
        // DELTA_FOR, whose values build on those before them, and values past 8 bytes: the group decoded, and the
        // rows taken from it
        scratch.clear();
        scan_bitpacking_groups(segment, count, width, index..index + 1, &mut scratch)?;
        if !take_rows(&scratch, local, local_delta, width, target) {
            return Err(corrupted(
                "Corrupted bitpacking segment: a group has fewer values than its rows",
            ));
        }
    }
    Ok(())
}

/// Puts the values of `rows` (`delta` added) of `values`, of `width` bytes each, in `out`: whether each row is one of
/// them. Each copied as an array of its width, a load and a store, where a copy of a width known only as it runs is a
/// call (TPC-H Q12 spent 3% of its time in those).
fn take_rows(values: &[u8], rows: &[u32], delta: u32, width: usize, out: &mut [u8]) -> bool {
    fn take<const W: usize>(values: &[u8], rows: &[u32], delta: u32, out: &mut [u8]) -> bool {
        let (values, _) = values.as_chunks::<W>();
        let (slots, _) = out.as_chunks_mut::<W>();
        for (slot, &row) in slots.iter_mut().zip(rows) {
            match values.get(row.wrapping_add(delta) as usize) {
                Some(value) => *slot = *value,
                None => return false,
            }
        }
        true
    }
    match width {
        1 => take::<1>(values, rows, delta, out),
        2 => take::<2>(values, rows, delta, out),
        4 => take::<4>(values, rows, delta, out),
        8 => take::<8>(values, rows, delta, out),
        16 => take::<16>(values, rows, delta, out),
        _ => {
            for (slot, &row) in out.chunks_exact_mut(width).zip(rows) {
                let at = row.wrapping_add(delta) as usize * width;
                match values.get(at..at + width) {
                    Some(value) => slot.copy_from_slice(value),
                    None => return false,
                }
            }
            true
        }
    }
}

/// Puts the value of each of `rows` (`delta` added), all within a group and each past the one before, in `out`. Where most rows of
/// those they span are there, eight in a row are often next to each other, and are copied together.
#[inline]
fn gather_rows<T: Copy>(values: &[T; METADATA_GROUP_SIZE], rows: &[u32], delta: u32, out: &mut [T]) {
    debug_assert!(rows.is_sorted_by(|a, b| a.wrapping_add(delta) < b.wrapping_add(delta)));
    let at = |row: u32| row.wrapping_add(delta) as usize % METADATA_GROUP_SIZE;
    let out = &mut out[..rows.len()];
    let span = match (rows.first(), rows.last()) {
        (Some(&first), Some(&last)) => last.wrapping_sub(first) as usize + 1,
        _ => return,
    };
    let mut done = 0;
    if rows.len() * 8 >= span * 7 {
        let (eights, _) = rows.as_chunks::<8>();
        let (slots, _) = out.as_chunks_mut::<8>();
        for (slots, rows) in slots.iter_mut().zip(eights) {
            match values[at(rows[0])..].first_chunk::<8>() {
                Some(values) if rows[7].wrapping_sub(rows[0]) == 7 => *slots = *values,
                _ => *slots = rows.map(|row| values[at(row)]),
            }
        }
        done = eights.len() * 8;
    }
    for (slot, &row) in out[done..].iter_mut().zip(&rows[done..]) {
        *slot = values[at(row)];
    }
}

/// Rows that are at least one in this many of those from the first to the last are dense: see [`select_narrow`].
const DENSE_SHARE: usize = 6;

thread_local! {
    /// What [`select_narrow`] unpacks the rows of a group into, for this thread's calls in turn.
    static UNPACKED: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; METADATA_GROUP_SIZE * 8]);
}

/// The values of rows `rows` (ascending; row `row` is the group's row `row + delta`, wrapping) of a FOR group whose
/// values are `packed_width` bits, the frame added, into `out` at their `width`: those of each run of 32 unpacked
/// together.
fn select_narrow(
    packed: &[u8],
    packed_width: usize,
    frame: u64,
    rows: &[u32],
    delta: u32,
    width: usize,
    out: &mut [u8],
) {
    // most rows of the runs they are in: all of those unpacked, which takes less than finding the rows of each, and
    // the rows taken from them
    if let (Some(&first), Some(&last)) = (rows.first(), rows.last()) {
        let first = first.wrapping_add(delta) as usize / ALGORITHM_GROUP_SIZE;
        let runs = last.wrapping_add(delta) as usize / ALGORITHM_GROUP_SIZE + 1 - first;
        let packed = &packed[first * ALGORITHM_GROUP_SIZE * packed_width / 8..];
        let span = runs * ALGORITHM_GROUP_SIZE;
        if span <= METADATA_GROUP_SIZE
            && rows.len() * DENSE_SHARE >= span
            && direct_runs(packed, span, packed_width, width) == runs
        {
            let delta = delta.wrapping_sub((first * ALGORITHM_GROUP_SIZE) as u32);
            if rows.len() == span {
                unpack_runs(packed, packed_width, frame, None, width, &mut out[..span * width]);
                return;
            }
            UNPACKED.with_borrow_mut(|unpacked| {
                unpack_runs(packed, packed_width, frame, None, width, &mut unpacked[..span * width]);
                macro_rules! take {
                    ($size:literal) => {{
                        let (values, _) = unpacked.as_chunks::<$size>();
                        let values: &[[u8; $size]; METADATA_GROUP_SIZE] = values[..METADATA_GROUP_SIZE]
                            .try_into()
                            .expect("the values of a group");
                        gather_rows(values, rows, delta, out.as_chunks_mut::<$size>().0);
                    }};
                }
                match width {
                    4 => take!(4),
                    _ => take!(8),
                }
            });
            return;
        }
    }
    macro_rules! write_all {
        ($ty:ty) => {{
            const SIZE: usize = std::mem::size_of::<$ty>();
            let (slots, _) = out.as_chunks_mut::<SIZE>();
            // few rows to each run of 32 (the 2048 rows a group spans at most): each read where it is packed, as unpacking
            // its whole run would cost more than it saves
            let span = match (rows.first(), rows.last()) {
                (Some(&first), Some(&last)) => last.wrapping_sub(first) as usize + 1,
                _ => 0,
            };
            if rows.len() * ALGORITHM_GROUP_SIZE < span * SPARSE_RUN {
                // at most [`MAX_GROUP_WIDTH`] bits
                let mask = (1u64 << packed_width) - 1;
                for (slot, &row) in slots.iter_mut().zip(rows) {
                    let value = load_bits(packed, row.wrapping_add(delta) as usize * packed_width, mask);
                    *slot = (value.wrapping_add(frame) as $ty).to_le_bytes();
                }
                return;
            }
            let mut written = 0;
            select_groups(packed, packed_width, rows, delta, move |start, values, kept| {
                // `frame` the closure's own: a value it keeps in a register, not one read again past each store
                if kept.len() == ALGORITHM_GROUP_SIZE {
                    let run: &mut [[u8; SIZE]; ALGORITHM_GROUP_SIZE] = (&mut slots
                        [written..written + ALGORITHM_GROUP_SIZE])
                        .try_into()
                        .expect("32 slots");
                    for (slot, &value) in run.iter_mut().zip(values) {
                        *slot = (value.wrapping_add(frame) as $ty).to_le_bytes();
                    }
                } else {
                    for (slot, &row) in slots[written..written + kept.len()].iter_mut().zip(kept) {
                        let value = values[(row.wrapping_add(delta) as usize - start) % ALGORITHM_GROUP_SIZE];
                        *slot = (value.wrapping_add(frame) as $ty).to_le_bytes();
                    }
                }
                written += kept.len();
            });
        }};
    }
    match width {
        1 => write_all!(u8),
        2 => write_all!(u16),
        4 => write_all!(u32),
        _ => write_all!(u64),
    }
}

/// Calls `each` for each run of 32 packed values of `width` bits (at most [`MAX_GROUP_WIDTH`]) that has rows of
/// `rows` (ascending; row `row` is value `row + delta`, wrapping): the run's first value, its values unpacked, and the
/// rows of `rows` in it.
fn select_groups(
    data: &[u8],
    width: usize,
    rows: &[u32],
    delta: u32,
    each: impl FnMut(usize, &[u64; ALGORITHM_GROUP_SIZE], &[u32]),
) {
    #[cfg(target_arch = "x86_64")]
    if has_avx512_vbmi() {
        // SAFETY: the processor has the AVX-512 and VBMI features `select_groups_vbmi` is compiled for.
        return unsafe { select_groups_vbmi(data, width, rows, delta, each) };
    }
    #[cfg(target_arch = "x86_64")]
    if has_x86_64_v3() {
        // SAFETY: the processor has x86-64-v3, all that `select_groups_v3` is compiled for.
        return unsafe { select_groups_v3(data, width, rows, delta, each) };
    }
    select_groups_any(data, width, rows, delta, each)
}

/// [`select_groups`] compiled for x86-64-v3.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt")]
fn select_groups_v3(
    data: &[u8],
    width: usize,
    rows: &[u32],
    delta: u32,
    each: impl FnMut(usize, &[u64; ALGORITHM_GROUP_SIZE], &[u32]),
) {
    select_groups_any(data, width, rows, delta, each)
}

/// [`select_groups`] with AVX-512 VBMI ([`unpack_32_vbmi`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl,avx512vbmi")]
fn select_groups_vbmi(
    data: &[u8],
    width: usize,
    rows: &[u32],
    delta: u32,
    mut each: impl FnMut(usize, &[u64; ALGORITHM_GROUP_SIZE], &[u32]),
) {
    macro_rules! widths {
        ($($width:literal)*) => {
            match width {
                $($width => select_groups_of::<$width>(data, rows, delta, &mut each, |group, values| {
                    unpack_32_vbmi::<$width>(group, values)
                }),)*
                _ => unreachable!("a bit width past {MAX_GROUP_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37
        38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57)
}

#[inline(always)]
fn select_groups_any(
    data: &[u8],
    width: usize,
    rows: &[u32],
    delta: u32,
    mut each: impl FnMut(usize, &[u64; ALGORITHM_GROUP_SIZE], &[u32]),
) {
    macro_rules! widths {
        ($($width:literal)*) => {
            match width {
                $($width => select_groups_of::<$width>(data, rows, delta, &mut each, unpack_32::<$width>),)*
                _ => unreachable!("a bit width past {MAX_GROUP_WIDTH}"),
            }
        };
    }
    widths!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37
        38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57)
}

/// Fewer rows than this to a run of 32 packed values, on average, are read one by one, not by unpacking runs.
const SPARSE_RUN: usize = 8;

#[inline(always)]
fn select_groups_of<const W: usize>(
    data: &[u8],
    rows: &[u32],
    delta: u32,
    each: &mut impl FnMut(usize, &[u64; ALGORITHM_GROUP_SIZE], &[u32]),
    lanes: impl Fn(&[u8], &mut [u64; ALGORITHM_GROUP_SIZE]),
) {
    let at = |row: u32| row.wrapping_add(delta) as usize;
    // as [`unpack_groups_of`]: the last runs read a copy with room for the 8 bytes past them
    let group_bytes = ALGORITHM_GROUP_SIZE * W / 8;
    let mut padded = [0u8; ALGORITHM_GROUP_SIZE * MAX_GROUP_WIDTH / 8 + 8];
    let mut values = [0u64; ALGORITHM_GROUP_SIZE];
    let mut first = 0;
    while first < rows.len() {
        let start = at(rows[first]) / ALGORITHM_GROUP_SIZE * ALGORITHM_GROUP_SIZE;
        // ascending and distinct: 32 rows from the run's first to its last are all of it
        let taken = match rows.get(first + ALGORITHM_GROUP_SIZE - 1) {
            Some(&last) if at(rows[first]) == start && at(last) == start + ALGORITHM_GROUP_SIZE - 1 => {
                ALGORITHM_GROUP_SIZE
            }
            // at most 32 rows are in it
            _ => {
                let next = &rows[first..rows.len().min(first + ALGORITHM_GROUP_SIZE)];
                next.partition_point(|&row| at(row) < start + ALGORITHM_GROUP_SIZE)
            }
        };
        let at = start / ALGORITHM_GROUP_SIZE * group_bytes;
        let group = match data.get(at..at + group_bytes + 8) {
            Some(group) => group,
            None => {
                padded[..group_bytes].copy_from_slice(&data[at..at + group_bytes]);
                &padded[..group_bytes + 8]
            }
        };
        lanes(group, &mut values);
        each(start, &values, &rows[first..first + taken]);
        first += taken;
    }
}

/// The groups `groups` of a bitpacked segment of `count` rows.
fn scan_bitpacking_groups(
    segment: &[u8],
    count: usize,
    width: usize,
    groups: std::ops::Range<usize>,
    out: &mut impl ByteSink,
) -> Result<()> {
    const CONSTANT: u32 = BITPACKING_CONSTANT;
    const CONSTANT_DELTA: u32 = BITPACKING_CONSTANT_DELTA;
    const DELTA_FOR: u32 = BITPACKING_DELTA_FOR;
    const FOR: u32 = BITPACKING_FOR;
    let segment_groups = BitpackedGroups::new(segment, count)?;

    let bits = width * 8;
    let mask = if bits == 128 { u128::MAX } else { (1 << bits) - 1 };
    let number = |data: &[u8], at: usize| -> Result<u128> {
        let mut value = [0; 16];
        value[..width].copy_from_slice(bytes(data, at, width, "a value of a bitpacking group")?);
        Ok(u128::from_le_bytes(value))
    };

    macro_rules! push {
        ($value:expr) => {
            out.push(&($value & mask).to_le_bytes()[..width])
        };
    }
    for index in groups {
        let (mode, data, rows) = segment_groups.group(index)?;
        match mode {
            CONSTANT => {
                let value = number(data, 0)?;
                if width <= 8
                    && let Some(target) = out.room(rows * width)
                {
                    fill_sequence(target, width, value as u64, 0);
                    continue;
                }
                for _ in 0..rows {
                    push!(value);
                }
            }
            CONSTANT_DELTA => {
                let (frame, delta) = (number(data, 0)?, number(data, width)?);
                // of values of 8 bytes or fewer, the low 64 bits of the sum are all that is kept
                if width <= 8
                    && let Some(target) = out.room(rows * width)
                {
                    fill_sequence(target, width, frame as u64, delta as u64);
                    continue;
                }
                for row in 0..rows {
                    push!(delta.wrapping_mul(row as u128).wrapping_add(frame));
                }
            }
            FOR | DELTA_FOR => {
                let frame = number(data, 0)?;
                let packed_width = number(data, width)? as usize;
                if packed_width > bits {
                    return Err(corrupted(
                        "Corrupted bitpacking segment: bit width exceeds the physical type width",
                    ));
                }
                let (mut carry, header) = if mode == DELTA_FOR {
                    (number(data, width * 2)?, width * 3)
                } else {
                    (0, width * 2)
                };
                let packed = data.get(header..).ok_or_else(|| out_of_bounds("a bitpacking group"))?;
                if packed_width <= 57 && width <= 8 {
                    // the common case: each value is in the 8 bytes at its first byte
                    bytes(packed, 0, packed_size(rows, packed_width), "a bitpacking group")?;
                    unpack_narrow(
                        packed,
                        rows,
                        packed_width,
                        frame as u64,
                        mode == DELTA_FOR,
                        carry as u64,
                        width,
                        out,
                    );
                    continue;
                }
                for value in unpack(packed, rows, packed_width, "a bitpacking group")? {
                    let value = value.wrapping_add(frame);
                    if mode == DELTA_FOR {
                        carry = value.wrapping_add(carry);
                        push!(carry);
                    } else {
                        push!(value);
                    }
                }
            }
            other => return Err(corrupt(format!("unknown bitpacking mode {other}"))),
        }
    }
    Ok(())
}

/// `target`, values of `width` bytes (1, 2, 4 or 8), filled with `first`, `first + delta`, `first + 2 * delta`, ...
/// cut to the width: a constant for a `delta` of 0.
fn fill_sequence(target: &mut [u8], width: usize, first: u64, delta: u64) {
    macro_rules! fill {
        ($t:ty) => {{
            const SIZE: usize = std::mem::size_of::<$t>();
            let (values, _) = target.as_chunks_mut::<SIZE>();
            for (row, value) in values.iter_mut().enumerate() {
                *value = (delta.wrapping_mul(row as u64).wrapping_add(first) as $t).to_le_bytes();
            }
        }};
    }
    match width {
        1 => fill!(u8),
        2 => fill!(u16),
        4 => fill!(u32),
        _ => fill!(u64),
    }
}

/// The strings a segment scan gives, in one buffer: their bytes one after another, and where each ends.
#[derive(Debug, Default)]
pub struct StringRows {
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl StringRows {
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(rows * 8),
            ends: Vec::with_capacity(rows),
        }
    }

    /// Room for `rows` strings and `bytes` bytes of them.
    pub fn with_capacities(rows: usize, bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(bytes),
            ends: Vec::with_capacity(rows),
        }
    }

    pub fn push(&mut self, string: impl AsRef<[u8]>) {
        self.bytes.extend_from_slice(string.as_ref());
        self.ends.push(self.bytes.len());
    }

    /// A string that `write` puts at the end of the buffer.
    pub fn push_with(&mut self, write: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> Result<()> {
        write(&mut self.bytes)?;
        self.ends.push(self.bytes.len());
        Ok(())
    }

    /// `count` empty strings (the rows of NULLs).
    pub fn push_empty(&mut self, count: usize) {
        let end = self.bytes.len();
        self.ends.extend(std::iter::repeat_n(end, count));
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// The bytes of the strings so far.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// Room for `bytes` bytes of strings in all, so that those still to come don't grow the buffer a step at a time.
    pub fn reserve_bytes_total(&mut self, bytes: usize) {
        self.bytes.reserve(bytes.saturating_sub(self.bytes.len()));
    }

    pub fn get(&self, row: usize) -> &[u8] {
        let start = if row == 0 { 0 } else { self.ends[row - 1] };
        &self.bytes[start..self.ends[row]]
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.len()).map(|row| self.get(row))
    }

    /// The bytes of the strings, and where each ends.
    pub fn into_parts(self) -> (Vec<u8>, Vec<usize>) {
        (self.bytes, self.ends)
    }
}

/// Reads the block of an overflow string.
pub type PinBlock<'a> = dyn Fn(u64) -> Result<std::sync::Arc<Vec<u8>>> + 'a;

/// `ReadOverflowString`: a length, and the string, over as many blocks as it takes. The last 8
/// bytes of such a block say which block is next.
fn read_overflow_string(pin: &PinBlock<'_>, block: i64, offset: i32) -> Result<Vec<u8>> {
    let (Ok(mut block_id), Ok(mut position)) = (u64::try_from(block), usize::try_from(offset)) else {
        return Err(out_of_bounds("an overflow string"));
    };
    let mut handle = pin(block_id)?;
    let space = handle.len() - 8;
    let length = u32_at(&handle[..space], position, "the length of an overflow string")? as usize;
    position += 4;
    let mut result = Vec::with_capacity(length.min(1 << 20));
    while result.len() < length {
        let take = (length - result.len()).min(space.saturating_sub(position));
        result.extend_from_slice(bytes(&handle[..space], position, take, "an overflow string")?);
        if result.len() < length {
            block_id = u64_at(&handle, space, "the next block of an overflow string")?;
            handle = pin(block_id)?;
            position = 0;
        }
    }
    Ok(result)
}

/// `ZSTD_VECTOR_SIZE`.
const ZSTD_VECTOR_ROWS: usize = 2048;

fn zstd_corrupt(message: &str) -> Error {
    corrupted(&format!("ZSTD Decompression failed: {message}"))
}

/// `ZSTDStorage::StringScan`: per vector of 2048 strings their lengths and one zstd frame of them, on the page
/// of the segment or a page of its own, and on from there through pages whose last 8 bytes say which is next.
/// `segment` is the segment to the end of its block, and `packed` says whether others share that block. `memory` is
/// what the buffer manager holds and may hold: the strings of a vector are allocated within it.
pub fn scan_zstd(
    segment: &[u8],
    count: usize,
    packed: bool,
    pin: &PinBlock<'_>,
    memory: (usize, usize),
    out: &mut StringRows,
) -> Result<()> {
    const INVALID_BLOCK: i64 = -1;
    let vectors = count.div_ceil(ZSTD_VECTOR_ROWS);
    let what = "the metadata of a ZSTD segment";
    // `GetVectorMetadataSize`: the arrays, each aligned to its own width
    let ids_at = 0;
    let offsets_at = (ids_at + 8 * vectors).next_multiple_of(4);
    let uncompressed_at = (offsets_at + 4 * vectors).next_multiple_of(8);
    let compressed_at = uncompressed_at + 8 * vectors;
    for vector in 0..vectors {
        let rows = (count - vector * ZSTD_VECTOR_ROWS).min(ZSTD_VECTOR_ROWS);
        let block_id = u64_at(segment, ids_at + 8 * vector, what)? as i64;
        let offset = u32_at(segment, offsets_at + 4 * vector, what)? as usize;
        let uncompressed = u64_at(segment, uncompressed_at + 8 * vector, what)? as usize;
        let compressed = u64_at(segment, compressed_at + 8 * vector, what)? as usize;
        let mut visited = std::collections::HashSet::new();
        let first_page;
        let page: &[u8] = if block_id == INVALID_BLOCK {
            // `ZSTDScanState::LoadVector`: the data on the segment's page comes after the vectors' directory
            // (`ReadLayout`'s `data_offset`), and its offset is from there
            let data_offset = compressed_at + 8 * vectors;
            if offset < data_offset || offset > segment.len() {
                return Err(corrupted("Corrupted ZSTD segment data: offset is outside the segment"));
            }
            segment
        } else {
            first_page = pin(block_id as u64)?;
            visited.insert(block_id as u64);
            &first_page
        };
        let mut position = offset.next_multiple_of(4);
        let lengths: Vec<usize> = (0..rows)
            .map(|row| u32_at(page, position + 4 * row, "the string lengths of a ZSTD vector").map(|l| l as usize))
            .collect::<Result<_>>()?;
        position += 4 * rows;
        // what the first page holds of the frame: all but the id of the next page, unless others share it
        let chained = block_id != INVALID_BLOCK || !packed;
        let room = if chained {
            page.len().saturating_sub(position).saturating_sub(8)
        } else {
            page.len().saturating_sub(position)
        };
        if chained && room == 0 && compressed > 0 {
            return Err(zstd_corrupt("the page is too small for the vector"));
        }
        let mut frame = bytes(page, position, compressed.min(room), "a ZSTD frame")?.to_vec();
        let mut next_at = position + compressed.min(room);
        let mut current: Option<std::sync::Arc<Vec<u8>>> = None;
        while frame.len() < compressed {
            if !chained {
                return Err(zstd_corrupt("the compressed data was exhausted"));
            }
            let holder = current.as_deref().map_or(page, |p| p.as_slice());
            let next = u64_at(holder, next_at, "the next page of a ZSTD vector")?;
            if !visited.insert(next) {
                return Err(zstd_corrupt("the pages of a vector form a cycle"));
            }
            let next_page = pin(next)?;
            let room = next_page.len().saturating_sub(8);
            let take = (compressed - frame.len()).min(room);
            frame.extend_from_slice(bytes(&next_page, 0, take, "a ZSTD frame")?);
            next_at = take;
            current = Some(next_page);
        }
        // `DecompressString`: as many bytes as the strings take, streamed from the frame
        let wanted = lengths
            .iter()
            .fold(0usize, |total, &length| total.saturating_add(length));
        let _ = uncompressed;
        // `StringVector::AllocateShrinkableBuffer`: the strings' arena, whose blocks double until they hold
        // them (`ArenaAllocator::AllocateNewBlock`), asks the buffer manager for them within `memory_limit` (the
        // blocks it holds can be evicted)
        let (used, limit) = memory;
        let block = wanted.checked_next_power_of_two().unwrap_or(usize::MAX);
        if block > limit {
            use pintaildb_common::string_util::bytes_to_human_readable as human;
            return Err(Error::new(
                ErrorKind::OutOfMemory,
                format!(
                    "failed to allocate data of size {} ({}/{} used)",
                    human(block as u64),
                    human(used as u64),
                    human(limit as u64)
                ),
            ));
        }
        let mut data = vec![0u8; wanted];
        let mut decoder =
            zstd::stream::read::Decoder::with_buffer(frame.as_slice()).map_err(|e| zstd_corrupt(&e.to_string()))?;
        let mut filled = 0;
        while filled < wanted {
            match std::io::Read::read(&mut decoder, &mut data[filled..]) {
                Ok(0) => {
                    return Err(corrupted(
                        "Corrupted ZSTD vector: frame ended before producing the requested bytes",
                    ));
                }
                Ok(read) => filled += read,
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Err(corrupted(
                        "Corrupted ZSTD vector: compressed data ended before decompression finished",
                    ));
                }
                Err(error) => return Err(zstd_corrupt(&error.to_string())),
            }
        }
        let mut at = 0;
        for length in lengths {
            out.push(&data[at..at + length]);
            at += length;
        }
    }
    Ok(())
}

/// `StringScan`: offsets, counted back from the end of the dictionary. A negative one is a marker
/// of a string that didn't fit, or NULL.
pub fn scan_string_uncompressed(segment: &[u8], count: usize, pin: &PinBlock<'_>, out: &mut StringRows) -> Result<()> {
    const HEADER_SIZE: usize = 8;
    const BIG_STRING_MARKER_SIZE: usize = 12;
    let dictionary_end = u32_at(segment, 4, "the header of a string segment")? as usize;
    let offsets = bytes(
        segment,
        HEADER_SIZE,
        count.checked_mul(4).ok_or_else(|| out_of_bounds("a segment"))?,
        "string offsets",
    )?;
    let dictionary_start = HEADER_SIZE + count * 4;
    if dictionary_end < dictionary_start || dictionary_end > segment.len() {
        return Err(out_of_bounds("a string dictionary"));
    }
    let dictionary = &segment[dictionary_start..dictionary_end];
    let mut previous = 0u32;
    for offset in offsets.chunks_exact(4) {
        let offset = i32::from_le_bytes(offset.try_into().expect("4 bytes"));
        let current = offset.unsigned_abs();
        let length = current
            .checked_sub(previous)
            .ok_or_else(|| corrupt("string offsets decrease"))? as usize;
        previous = current;
        let start = dictionary
            .len()
            .checked_sub(current as usize)
            .ok_or_else(|| out_of_bounds("a string offset"))?;
        let entry = bytes(dictionary, start, length, "a string")?;
        if offset >= 0 || length == 0 {
            out.push(entry);
        } else if length == BIG_STRING_MARKER_SIZE {
            let block = i64::from_le_bytes(entry[..8].try_into().expect("8 bytes"));
            let at = i32::from_le_bytes(entry[8..].try_into().expect("4 bytes"));
            out.push(read_overflow_string(pin, block, at)?);
        } else {
            return Err(corrupt("an invalid marker of an overflow string"));
        }
    }
    Ok(())
}

/// `CompressedStringScanState`: per row a packed index of a table of offsets into a dictionary,
/// where index 0 is NULL.
pub fn scan_dictionary(segment: &[u8], count: usize, out: &mut StringRows) -> Result<()> {
    const HEADER_SIZE: usize = 20;
    // `CompressionSegmentReader` of "dictionary segment"
    let range = || corrupted("Corrupted dictionary segment: requested range extends past the end of the segment");
    let read = |offset: usize| -> Result<usize> {
        segment
            .get(offset..offset + 4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
            .ok_or_else(|| corrupted("Corrupted dictionary segment: attempted to read past the end of the segment"))
    };
    let dict_size = read(0)?;
    let dict_end = read(4)?;
    let index_offset = read(8)?;
    let index_count = read(12)?;
    let width = read(16)?;
    // `CompressedStringScanState::ReadLayout`
    let dictionary_range = || {
        corrupted(
            "Failed to scan dictionary string - dictionary was out of range. Database file appears to be corrupted.",
        )
    };
    let selection_range = || {
        corrupted(
            "Failed to scan dictionary string - selection buffer was out of range. Database file appears to be \
             corrupted.",
        )
    };
    // index 0 is NULL, so even a segment of only NULLs has one offset
    if index_count == 0 {
        return Err(dictionary_range());
    }
    // selections refer to entries of the offset table, so its last index says how wide they are
    if width != (usize::BITS - (index_count - 1).leading_zeros()) as usize {
        return Err(corrupted(
            "Failed to scan dictionary string - bitpacking width was invalid. Database file appears to be corrupted.",
        ));
    }
    if index_offset < HEADER_SIZE {
        return Err(selection_range());
    }
    let selection = segment.get(HEADER_SIZE..index_offset).ok_or_else(range)?;
    // exactly the whole groups of bits the rows need
    if selection.len() != packed_size(count, width) {
        return Err(selection_range());
    }
    let table = index_count
        .checked_mul(4)
        .and_then(|size| segment.get(index_offset..index_offset.checked_add(size)?))
        .ok_or_else(|| corrupted("Corrupted dictionary segment: array count extends past the end of the segment"))?;
    let table_end = index_offset + table.len();
    // the dictionary grows backwards from its end, and must not overlap the offset table
    if dict_size > dict_end || dict_end - dict_size < table_end {
        return Err(dictionary_range());
    }
    let dictionary = segment.get(dict_end - dict_size..dict_end).ok_or_else(range)?;
    let table: Vec<u32> = table
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
        .collect();
    // `ValidateIndexBuffer`: the offsets grow, and the last is within the dictionary
    if table.windows(2).any(|pair| pair[1] < pair[0]) || table[table.len() - 1] as usize > dictionary.len() {
        return Err(corrupted(
            "Failed to scan dictionary string - dictionary offset was out of range. Database file appears to be corrupted.",
        ));
    }
    for index in unpack(selection, count, width, "dictionary selections")? {
        let index = index as usize;
        if index == 0 {
            out.push_empty(1);
            continue;
        }
        let (&current, &previous) = table.get(index).zip(table.get(index - 1)).ok_or_else(|| {
            corrupted(
                "Failed to scan dictionary string - dictionary index was out of range. Database file appears to \
                     be corrupted.",
            )
        })?;
        let (from, length) = (dictionary.len() - current as usize, (current - previous) as usize);
        out.push(&dictionary[from..from + length]);
    }
    Ok(())
}

/// `pintaildb_fsst_decoder_t`.
struct FsstDecoder {
    symbols: [[u8; 8]; 255],
    lengths: [u8; 255],
    /// `pintaildb_fsst_import`'s result: the size of the table.
    size: usize,
}

/// `pintaildb_fsst_import`: `None` if there is no table, which is how a segment of only empty strings
/// goes, as `FSST_VERSION` doesn't match then.
fn fsst_import(data: &[u8]) -> Result<Option<FsstDecoder>> {
    const FSST_VERSION: u64 = 20190218;
    let what = "an FSST symbol table";
    if data.len() < 17 {
        return Err(out_of_bounds(what));
    }
    if u64_at(data, 0, what)? >> 32 != FSST_VERSION {
        return Ok(None);
    }
    let zero_terminated = usize::from(data[8] & 1);
    let mut histogram: [u8; 8] = data[9..17].try_into().expect("8 bytes");
    let mut decoder = FsstDecoder {
        symbols: [*b"corrupt\0"; 255],
        lengths: [8; 255],
        size: 17,
    };
    decoder.symbols[0] = [0; 8];
    decoder.lengths[0] = 1;
    let mut code = zero_terminated;
    if zero_terminated == 1 {
        histogram[0] = histogram[0].wrapping_sub(1);
    }
    for l in 1..=8 {
        for _ in 0..histogram[l & 7] {
            if code >= 255 {
                return Err(out_of_bounds(what));
            }
            let length = (l & 7) + 1;
            let symbol = bytes(data, decoder.size, length, what)?;
            decoder.symbols[code] = [0; 8];
            decoder.symbols[code][..length].copy_from_slice(symbol);
            decoder.lengths[code] = length as u8;
            decoder.size += length;
            code += 1;
        }
    }
    Ok(Some(decoder))
}

fn no_byte_after_escape() -> Error {
    corrupted("Failed to decompress FSST string - escape code has no following byte")
}

impl FsstDecoder {
    /// `pintaildb_fsst_decompress`.
    #[cfg(test)]
    fn decompress(&self, input: &[u8]) -> Result<Vec<u8>> {
        let mut result = Vec::with_capacity(input.len() * 2);
        self.decompress_into(input, &mut result)?;
        Ok(result)
    }

    /// What [`Self::decompress_into`] gives for the strings of `input` one after another, up to each of `ends` in
    /// turn, onto `out`: as one stream, as a string's codes say nothing of those of the next, so that the decoder
    /// doesn't stop for each string. `decoded` and `offsets` are room to work in.
    fn decompress_strings(
        &self,
        input: &[u8],
        ends: impl Iterator<Item = usize>,
        decoded: &mut Vec<u8>,
        offsets: &mut Vec<usize>,
        out: &mut StringRows,
    ) -> Result<()> {
        const ESCAPE: u8 = 255;
        /// the offset of the byte after an escape, where no string may end
        const WITHIN: usize = usize::MAX;
        // each code gives at most 8 bytes, but mostly far fewer: not `out`, which would keep all that room
        decoded.clear();
        decoded.reserve(input.len() * 8 + 8);
        // where in the result each code's bytes start: all are written before they are read
        if offsets.len() <= input.len() {
            offsets.resize(input.len() + 1, 0);
        }
        let base = decoded.as_mut_ptr();
        let mut length = 0;
        let mut at = 0;
        while at < input.len() {
            if let (Some(codes), Some(starts)) = (input[at..].first_chunk::<4>(), offsets[at..].first_chunk_mut::<4>())
                && !codes.contains(&ESCAPE)
            {
                for (&code, start) in codes.iter().zip(starts) {
                    *start = length;
                    let code = usize::from(code);
                    // SAFETY: `length` + 8 is within the capacity reserved above (8 bytes per code, and 8 more), and
                    // a symbol is 8 bytes, of which the first `lengths[code]`, at most 8, count.
                    unsafe { std::ptr::copy_nonoverlapping(self.symbols[code].as_ptr(), base.add(length), 8) };
                    length += usize::from(self.lengths[code]);
                }
                at += 4;
                continue;
            }
            offsets[at] = length;
            let code = input[at];
            if code == ESCAPE {
                let literal = input.get(at + 1).copied().ok_or_else(no_byte_after_escape)?;
                // SAFETY: `length` + 1 is within the capacity reserved above (8 bytes per code).
                unsafe { base.add(length).write(literal) };
                length += 1;
                offsets[at + 1] = WITHIN;
                at += 2;
            } else {
                let code = usize::from(code);
                // SAFETY: as for four codes above.
                unsafe { std::ptr::copy_nonoverlapping(self.symbols[code].as_ptr(), base.add(length), 8) };
                length += usize::from(self.lengths[code]);
                at += 1;
            }
        }
        offsets[input.len()] = length;
        // SAFETY: the bytes up to `length` were written above, within the capacity.
        unsafe { decoded.set_len(length) };
        let before = out.bytes.len();
        out.bytes.extend_from_slice(decoded);
        for end in ends {
            match offsets[..=input.len()].get(end) {
                Some(&WITHIN) | None => return Err(no_byte_after_escape()),
                Some(&offset) => out.ends.push(before + offset),
            }
        }
        Ok(())
    }

    /// [`Self::decompress`], onto the end of `result`.
    fn decompress_into(&self, input: &[u8], result: &mut Vec<u8>) -> Result<()> {
        const ESCAPE: u8 = 255;
        // every code gives at most 8 bytes: room for all of them, and whole symbols are written
        // (8 bytes at a time) with only their length kept
        result.reserve(input.len() * 8 + 8);
        let base = result.as_mut_ptr();
        let mut length = result.len();
        let mut bytes = input.iter();
        while let Some(&code) = bytes.next() {
            if code == ESCAPE {
                let &literal = bytes.next().ok_or_else(|| {
                    // SAFETY: the bytes up to `length` were written below, within the capacity.
                    unsafe { result.set_len(length) };
                    no_byte_after_escape()
                })?;
                // SAFETY: `length` + 1 is within the capacity reserved above (8 bytes per code).
                unsafe { base.add(length).write(literal) };
                length += 1;
            } else {
                let code = usize::from(code);
                // SAFETY: `length` + 8 is within the capacity reserved above (8 bytes per code, and
                // 8 more), and a symbol is 8 bytes, of which the first `lengths[code]` count.
                unsafe { std::ptr::copy_nonoverlapping(self.symbols[code].as_ptr(), base.add(length), 8) };
                length += usize::from(self.lengths[code]);
            }
        }
        // SAFETY: the bytes up to `length` were written above, within the capacity.
        unsafe { result.set_len(length) };
        Ok(())
    }
}

/// What `compressed` is, through a table that `export` wrote.
#[cfg(test)]
pub fn fsst_roundtrip(table: &[u8], compressed: &[u8]) -> Vec<u8> {
    let decoder = fsst_import(table).unwrap().unwrap();
    decoder.decompress(compressed).unwrap()
}

/// `DEFAULT_STRING_BLOCK_LIMIT`, the most `StringUncompressed::GetStringBlockLimit` gives.
const STRING_BLOCK_LIMIT: usize = 4096;

/// `ThrowInvalidFSSTSegment`.
fn invalid_fsst(message: &str) -> Error {
    Error::new(
        ErrorKind::DataCorruption,
        format!("Failed to read FSST string segment - {message}. Database file appears to be corrupted."),
    )
}

/// `FSSTStorage::StringScan`: packed lengths of strings compressed with a table of up to 255
/// symbols of up to 8 bytes. The strings are stored from the end of the segment down.
pub fn scan_fsst(segment: &[u8], count: usize, out: &mut StringRows) -> Result<()> {
    const HEADER_SIZE: usize = 16;
    let what = "the header of an FSST segment";
    let dict_end = u32_at(segment, 4, what)? as usize;
    let width = u32_at(segment, 8, what)? as usize;
    let table_offset = u32_at(segment, 12, what)? as usize;
    if width > 32 {
        return Err(invalid_fsst("bitpacking width was invalid"));
    }
    if table_offset != HEADER_SIZE + packed_size(count, width) {
        return Err(invalid_fsst("bitpacking width did not match the stored layout"));
    }
    if dict_end < table_offset {
        return Err(invalid_fsst("dictionary was out of range"));
    }
    let packed = bytes(segment, HEADER_SIZE, packed_size(count, width), "FSST lengths")?;
    let lengths = unpack(packed, count, width, "FSST lengths")?;
    let table = bytes(segment, table_offset, dict_end - table_offset, "an FSST symbol table")?;
    let Some(decoder) = fsst_import(table)? else {
        if lengths.iter().any(|&length| length != 0) {
            return Err(corrupt("a nonempty FSST string has no symbol table"));
        }
        out.push_empty(count);
        return Ok(());
    };
    let dictionary = &table[decoder.size..];
    let mut offset = 0usize;
    for length in lengths {
        let length = length as usize;
        offset += length;
        let from = dictionary
            .len()
            .checked_sub(offset)
            .ok_or_else(|| out_of_bounds("an FSST string"))?;
        out.push_with(|bytes| {
            let start = bytes.len();
            decoder.decompress_into(&dictionary[from..from + length], bytes)?;
            // what's longer goes to overflow blocks, so no valid segment has one of these
            if bytes.len() - start > STRING_BLOCK_LIMIT {
                return Err(corrupted(
                    "Failed to decompress FSST string - decoded size exceeds the output buffer",
                ));
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// `get_segment_info`: `DictFSSTGetSegmentInfo` and `BitpackingGetSegmentInfo`.
pub fn segment_info(compression: u8, segment: &[u8], count: usize) -> Result<Option<String>> {
    match compression {
        COMPRESSION_DICT_FSST => {
            let mode = bytes(segment, 8, 1, "a DICT_FSST segment")?[0];
            let name = ["DICTIONARY", "DICT_FSST", "FSST_ONLY"]
                .get(usize::from(mode))
                .ok_or_else(|| corrupt(format!("unrecognized DICT_FSST compression mode {mode}")))?;
            Ok(Some(format!("{name}: {count}")))
        }
        COMPRESSION_BITPACKING => {
            let groups = count.div_ceil(METADATA_GROUP_SIZE);
            let what = "the metadata of a bitpacked segment";
            let end = u64_at(segment, 0, what)? as usize;
            let start = end.checked_sub(groups * 4).ok_or_else(|| out_of_bounds(what))?;
            let mut counts = [0usize; 6];
            for group in bytes(segment, start, groups * 4, what)?.chunks_exact(4) {
                if let Some(mode) = counts.get_mut(usize::from(group[3])) {
                    *mode += 1;
                }
            }
            let names = [(2, "CONSTANT"), (3, "CONSTANT_DELTA"), (4, "DELTA_FOR"), (5, "FOR")];
            let modes = names.iter().filter(|(mode, _)| counts[*mode] > 0);
            let info: Vec<String> = modes.map(|(mode, name)| format!("{name}: {}", counts[*mode])).collect();
            Ok(Some(info.join(", ")))
        }
        _ => Ok(None),
    }
}

/// `AlpConstants::ALP_VECTOR_SIZE`.
/// The fixed part of an ALPRD segment.
const ALPRD_HEADER: usize = 7;
pub(crate) const ALP_VECTOR_SIZE: usize = 1024;

/// The bytes [`decode_alp_vector`] unpacks a vector's integers into.
pub(crate) const ALP_VECTOR_BYTES: usize = ALP_VECTOR_SIZE * 8;
/// `AlpConstants::MAX_BIT_WIDTH`: the encoded values are 64 bits wide.
const ALP_MAX_BIT_WIDTH: usize = 64;
/// What is reported of a damaged vector.
const ALP_CODEC: &str = "ALP";
const ALP_VECTOR: &str = "ALP vector";

/// The table at the end of an ALP or ALPRD segment: where each vector starts, last vector first.
/// Yields the bytes of each vector. `codec` names it in what's reported, as the C++ baseline does.
fn alp_vectors<'a>(
    segment: &'a [u8],
    count: usize,
    data_start: usize,
    codec: &'static str,
) -> Result<impl Iterator<Item = Result<(usize, &'a [u8])>> + 'a> {
    let metadata_end = alp_metadata_end(segment, data_start.min(ALPRD_HEADER), codec)?;
    let vector_count = count.div_ceil(ALP_VECTOR_SIZE);
    let metadata_start = metadata_end
        .checked_sub(vector_count * 4)
        .filter(|&start| start >= data_start)
        .ok_or_else(|| alp_corrupt(codec, "metadata offset table exceeds the segment"))?;
    let table = &segment[metadata_start..metadata_end];
    let offset = move |index: usize| {
        let at = (vector_count - 1 - index) * 4;
        u32::from_le_bytes(table[at..at + 4].try_into().expect("4 bytes")) as usize
    };
    Ok((0..vector_count).map(move |index| {
        let start = offset(index);
        let end = if index + 1 < vector_count {
            offset(index + 1)
        } else {
            metadata_start
        };
        if start < data_start || end < data_start {
            return Err(alp_corrupt(codec, "vector offset is outside the data region"));
        }
        if start > end || end > metadata_start {
            return Err(alp_corrupt(codec, "vector offsets do not describe a data range"));
        }
        let rows = ALP_VECTOR_SIZE.min(count - index * ALP_VECTOR_SIZE);
        Ok((rows, &segment[start..end]))
    }))
}

/// `CompressionSegmentReader::ThrowForwardReadOutOfBounds`.
fn read_past(context: &str) -> Error {
    corrupted(&format!(
        "Corrupted {context}: attempted to read past the end of the segment"
    ))
}

/// `Corrupted ALP segment: ...`, from the checks in alp.cpp and alprd.cpp.
fn alp_corrupt(codec: &str, message: &str) -> Error {
    corrupted(&format!("Corrupted {codec} segment: {message}"))
}

/// Where the metadata of a segment ends, which is the end of what's in it.
fn alp_metadata_end(segment: &[u8], header: usize, codec: &str) -> Result<usize> {
    const READ_PAST: &str = "attempted to read past the end of the segment";
    let end = segment
        .first_chunk::<4>()
        .ok_or_else(|| alp_corrupt(codec, READ_PAST))?;
    let end = u32::from_le_bytes(*end) as usize;
    if end < header {
        return Err(alp_corrupt(codec, "metadata ends before the segment header"));
    }
    if end > segment.len() {
        return Err(alp_corrupt(
            codec,
            "requested range extends past the end of the segment",
        ));
    }
    Ok(end)
}

/// Takes `size` bytes off the front of `data`, which `context` names as C++ does.
fn advance<'a>(data: &mut &'a [u8], size: usize, context: &str) -> Result<&'a [u8]> {
    let (head, tail) = data.split_at_checked(size).ok_or_else(|| read_past(context))?;
    *data = tail;
    Ok(head)
}

/// The exceptions at the end of a vector: their values, and where they go as an iterator over the positions that
/// sit after them, each checked to be in the vector. Nothing is allocated: a vector has these on every read.
fn alp_exceptions<'a>(
    vector: &mut &'a [u8],
    count: usize,
    width: usize,
    rows: usize,
    codec: &str,
    context: &str,
) -> Result<(&'a [u8], impl Iterator<Item = usize> + 'a)> {
    if count > rows {
        return Err(alp_corrupt(
            codec,
            &format!("exception count {count} exceeds vector size {rows}"),
        ));
    }
    let values = advance(vector, count * width, context)?;
    let positions = advance(vector, count * 2, context)?;
    let read = |b: &[u8]| usize::from(u16::from_le_bytes([b[0], b[1]]));
    if let Some(position) = positions.chunks_exact(2).map(read).find(|&position| position >= rows) {
        return Err(alp_corrupt(
            codec,
            &format!("exception position {position} is outside vector size {rows}"),
        ));
    }
    Ok((values, positions.chunks_exact(2).map(read)))
}

/// `AlpTypedConstants<double>::FRAC_ARR`.
pub const ALP_FRAC_F64: [f64; 21] = [
    1.0,
    0.1,
    0.01,
    0.001,
    0.0001,
    0.00001,
    0.000001,
    0.0000001,
    0.00000001,
    0.000000001,
    0.0000000001,
    0.00000000001,
    0.000000000001,
    0.0000000000001,
    0.00000000000001,
    0.000000000000001,
    0.0000000000000001,
    0.00000000000000001,
    0.000000000000000001,
    0.0000000000000000001,
    0.00000000000000000001,
];
/// `AlpTypedConstants<float>::FRAC_ARR`.
pub const ALP_FRAC_F32: [f32; 11] = [
    1.0,
    0.1,
    0.01,
    0.001,
    0.0001,
    0.00001,
    0.000001,
    0.0000001,
    0.00000001,
    0.000000001,
    0.0000000001,
];

/// `AlpScanState`: floats written as decimals. Each vector of 1024 has an exponent and a factor,
/// and packed integers with a frame of reference; what doesn't round trip is an exception.
pub fn scan_alp(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    fn scan<F: AlpFloat>(segment: &[u8], count: usize, out: &mut Vec<u8>) -> Result<()> {
        let mut values = [F::default(); ALP_VECTOR_SIZE];
        let mut encoded = vec![0; ALP_VECTOR_BYTES];
        for vector in alp_vectors(segment, count, 4, "ALP")? {
            let (rows, vector) = vector?;
            decode_alp_vector(vector, rows, &mut values[..rows], &mut encoded)?;
            for value in &values[..rows] {
                value.write_le(out);
            }
        }
        Ok(())
    }
    if width == 8 {
        scan::<f64>(segment, count, out)
    } else {
        scan::<f32>(segment, count, out)
    }
}

/// Of an ALP segment of `count` values, each vector's rows and where its bytes are in the segment, in order: what
/// [`decode_alp_vector`] decodes one at a time.
pub(crate) fn alp_vector_ranges(segment: &[u8], count: usize) -> Result<Vec<(usize, Range<usize>)>> {
    vector_ranges(segment, count, 4, ALP_CODEC)
}

/// The rows and the bytes of each of [`alp_vectors`].
fn vector_ranges(
    segment: &[u8],
    count: usize,
    data_start: usize,
    codec: &'static str,
) -> Result<Vec<(usize, Range<usize>)>> {
    let base = segment.as_ptr() as usize;
    alp_vectors(segment, count, data_start, codec)?
        .map(|vector| {
            let (rows, bytes) = vector?;
            let start = bytes.as_ptr() as usize - base;
            Ok((rows, start..start + bytes.len()))
        })
        .collect()
}

/// The floats an ALP segment holds: DOUBLE and FLOAT.
pub(crate) trait AlpFloat: Copy + Default {
    const WIDTH: usize;
    /// `AlpTypedConstants::MAX_EXPONENT`
    const MAX_EXPONENT: u8;
    /// `AlpDecompression::DecompressValue`: the order of the operations is part of the format, as they round
    fn decode(encoded: i64, factor: i64, exponent: usize) -> Self;
    /// The runs of 32 integers of `bit_width` bits at the start of `packed`, one for each 32 of `out`: with `frame`
    /// added and [`Self::decode`]d into `out` in one pass. False, with nothing written, for a type it doesn't do.
    fn decode_runs(
        _packed: &[u8],
        _bit_width: usize,
        _frame: u64,
        _factor: i64,
        _exponent: usize,
        _out: &mut [Self],
    ) -> bool {
        false
    }
    fn from_le(bytes: &[u8]) -> Self;
    /// The float of these bits, the lowest of `bits` as many as it has.
    fn of_bits(bits: u64) -> Self;
    fn bits(self) -> u64;
    fn write_le(self, out: &mut Vec<u8>);
}

impl AlpFloat for f64 {
    const WIDTH: usize = 8;
    const MAX_EXPONENT: u8 = 18;
    fn decode(encoded: i64, factor: i64, exponent: usize) -> Self {
        encoded as f64 * factor as f64 * ALP_FRAC_F64[exponent]
    }
    #[cfg(target_arch = "aarch64")]
    fn decode_runs(
        packed: &[u8],
        bit_width: usize,
        frame: u64,
        factor: i64,
        exponent: usize,
        out: &mut [Self],
    ) -> bool {
        unpack_alp_runs(packed, bit_width, frame, factor as f64, ALP_FRAC_F64[exponent], out);
        true
    }
    #[cfg(target_arch = "x86_64")]
    fn decode_runs(
        packed: &[u8],
        bit_width: usize,
        frame: u64,
        factor: i64,
        exponent: usize,
        out: &mut [Self],
    ) -> bool {
        if !has_avx512_vbmi() {
            return false;
        }
        // SAFETY: the processor has the AVX-512 and VBMI features `unpack_alp_runs_vbmi` is compiled for, as just
        // checked.
        unsafe { unpack_alp_runs_vbmi(packed, bit_width, frame, factor as f64, ALP_FRAC_F64[exponent], out) };
        true
    }
    fn from_le(bytes: &[u8]) -> Self {
        f64::from_le_bytes(bytes.try_into().expect("8 bytes"))
    }
    fn of_bits(bits: u64) -> Self {
        f64::from_bits(bits)
    }
    fn bits(self) -> u64 {
        self.to_bits()
    }
    fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
}

impl AlpFloat for f32 {
    const WIDTH: usize = 4;
    const MAX_EXPONENT: u8 = 10;
    fn decode(encoded: i64, factor: i64, exponent: usize) -> Self {
        encoded as f32 * factor as f32 * ALP_FRAC_F32[exponent]
    }
    #[cfg(target_arch = "x86_64")]
    fn decode_runs(
        packed: &[u8],
        bit_width: usize,
        frame: u64,
        factor: i64,
        exponent: usize,
        out: &mut [Self],
    ) -> bool {
        if !has_avx512_vbmi() {
            return false;
        }
        // SAFETY: the processor has the AVX-512 and VBMI features `unpack_alp_runs_vbmi_f32` is compiled for, as
        // just checked.
        unsafe { unpack_alp_runs_vbmi_f32(packed, bit_width, frame, factor as f32, ALP_FRAC_F32[exponent], out) };
        true
    }
    fn from_le(bytes: &[u8]) -> Self {
        f32::from_le_bytes(bytes.try_into().expect("4 bytes"))
    }
    fn of_bits(bits: u64) -> Self {
        f32::from_bits(bits as u32)
    }
    fn bits(self) -> u64 {
        u64::from(self.to_bits())
    }
    fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
}

/// What a vector of an ALP segment starts with, unless its values are stored as they are.
struct AlpHeader {
    exponent: u8,
    factor: u8,
    exceptions: usize,
    frame: u64,
    bit_width: usize,
}

/// Takes the header off a vector of `rows` rows; `None` where its values, as they are, are what follows.
#[inline]
fn alp_header<F: AlpFloat>(vector: &mut &[u8], rows: usize) -> Result<Option<AlpHeader>> {
    const UNCOMPRESSED_MODE: u8 = 255;
    let exponent = advance(vector, 1, ALP_VECTOR)?[0];
    if exponent == UNCOMPRESSED_MODE {
        return Ok(None);
    }
    if exponent > F::MAX_EXPONENT {
        return Err(alp_corrupt(
            ALP_CODEC,
            &format!("exponent {exponent} exceeds the maximum {}", F::MAX_EXPONENT),
        ));
    }
    let factor = advance(vector, 1, ALP_VECTOR)?[0];
    let exceptions = u16::from_le_bytes(advance(vector, 2, ALP_VECTOR)?.try_into().expect("2 bytes"));
    if usize::from(exceptions) > rows {
        return Err(alp_corrupt(
            ALP_CODEC,
            &format!("exception count {exceptions} exceeds vector size {rows}"),
        ));
    }
    if factor > exponent {
        return Err(alp_corrupt(
            ALP_CODEC,
            &format!("factor {factor} exceeds exponent {exponent}"),
        ));
    }
    let frame = u64::from_le_bytes(advance(vector, 8, ALP_VECTOR)?.try_into().expect("8 bytes"));
    let bit_width = usize::from(advance(vector, 1, ALP_VECTOR)?[0]);
    if bit_width > ALP_MAX_BIT_WIDTH {
        return Err(alp_corrupt(
            ALP_CODEC,
            &format!("bit width {bit_width} exceeds {ALP_MAX_BIT_WIDTH}"),
        ));
    }
    Ok(Some(AlpHeader {
        exponent,
        factor,
        exceptions: exceptions.into(),
        frame,
        bit_width,
    }))
}

/// Where the `DOUBLE`s of a vector of an ALP segment are.
pub(crate) enum AlpDoubles {
    /// as they are, from this byte of the segment on
    Bits(usize),
    Decimals {
        /// where the packed integers start
        byte: usize,
        bits: usize,
        frame: u64,
        factor: u8,
        exponent: u8,
        /// rows with another value, and that
        exceptions: Vec<(usize, f64)>,
    },
}

/// Where the values of each vector of [`ALP_VECTOR_SIZE`] rows of an ALP segment of `count` `DOUBLE`s are, checked to be in the
/// segment.
pub(crate) fn alp_doubles(segment: &[u8], count: usize) -> Result<Vec<AlpDoubles>> {
    let vectors = alp_vector_ranges(segment, count)?.into_iter().map(|(rows, range)| {
        let mut vector = &segment[range.clone()];
        let at = |rest: &[u8]| range.end - rest.len();
        let Some(header) = alp_header::<f64>(&mut vector, rows)? else {
            let byte = at(vector);
            advance(&mut vector, rows * 8, ALP_VECTOR)?;
            return Ok(AlpDoubles::Bits(byte));
        };
        let byte = at(vector);
        advance(&mut vector, packed_size(rows, header.bit_width), ALP_VECTOR)?;
        let (values, positions) = alp_exceptions(&mut vector, header.exceptions, 8, rows, ALP_CODEC, ALP_VECTOR)?;
        Ok(AlpDoubles::Decimals {
            byte,
            bits: header.bit_width,
            frame: header.frame,
            factor: header.factor,
            exponent: header.exponent,
            exceptions: positions.zip(values.chunks_exact(8).map(f64::from_le)).collect(),
        })
    });
    vectors.collect()
}

/// One vector of an ALP segment (`AlpScanState::LoadVector`, `AlpDecompression::Decompress`): its values into `out`,
/// which has room for exactly its rows. The integers are unpacked first, frame added, into `encoded` (8 bytes each,
/// [`ALP_VECTOR_BYTES`] in all), and then turned into floats in a loop of nothing else.
pub(crate) fn decode_alp_vector<F: AlpFloat>(
    vector: &[u8],
    rows: usize,
    out: &mut [F],
    encoded: &mut [u8],
) -> Result<()> {
    decode_alp_vector_runs(vector, rows, out, encoded, true)
}

/// [`decode_alp_vector`], with the runs of 32 unpacked in one pass only where `runs` (all of them one by one where
/// not, as on machines without NEON).
fn decode_alp_vector_runs<F: AlpFloat>(
    mut vector: &[u8],
    rows: usize,
    out: &mut [F],
    encoded: &mut [u8],
    runs: bool,
) -> Result<()> {
    if out.len() != rows || rows > ALP_VECTOR_SIZE || encoded.len() < rows * 8 {
        return Err(alp_corrupt(ALP_CODEC, &format!("vector of {rows} rows")));
    }
    let width = F::WIDTH;
    let Some(header) = alp_header::<F>(&mut vector, rows)? else {
        let values = advance(&mut vector, rows * width, ALP_VECTOR)?;
        for (value, bytes) in out.iter_mut().zip(values.chunks_exact(width)) {
            *value = F::from_le(bytes);
        }
        return Ok(());
    };
    let AlpHeader {
        exponent,
        factor,
        exceptions,
        frame,
        bit_width,
    } = header;
    // the packed integers and what follows them in the vector: the runs of 32 with room to read past them are
    // unpacked with the frame added in one pass, where they go
    let after = vector;
    let packed = advance(&mut vector, packed_size(rows, bit_width), ALP_VECTOR)?;
    let (values, positions) = alp_exceptions(&mut vector, exceptions, width, rows, ALP_CODEC, ALP_VECTOR)?;

    let encoded = &mut encoded[..rows * 8];
    let direct = if runs {
        direct_runs(after, rows, bit_width, 8) * ALGORITHM_GROUP_SIZE
    } else {
        0
    };
    let factor = 10i64.wrapping_pow(u32::from(factor));
    let exponent = usize::from(exponent);
    // the runs decoded straight into `out` where the type has a kernel for it, the rest through `encoded`
    let decoded = direct > 0 && F::decode_runs(after, bit_width, frame, factor, exponent, &mut out[..direct]);
    if direct > 0 && !decoded {
        unpack_runs(after, bit_width, frame, None, 8, &mut encoded[..direct * 8]);
    }
    let (rest, rest_rows) = (&packed[direct * bit_width / 8..], rows - direct);
    let slots = encoded[direct * 8..].as_chunks_mut::<8>().0;
    if bit_width <= 57 {
        // the slots of a group at a time: one iterator over all of them would be kept in memory from value to value
        let mut slots = slots.chunks_mut(ALGORITHM_GROUP_SIZE);
        unpack_groups(rest, rest_rows, bit_width, |group| {
            for (&value, slot) in group.iter().zip(slots.next().unwrap_or_default()) {
                *slot = value.wrapping_add(frame).to_le_bytes();
            }
        });
    } else {
        for (slot, value) in slots
            .iter_mut()
            .zip(unpack(rest, rest_rows, bit_width, "an ALP vector")?)
        {
            *slot = (value as u64).wrapping_add(frame).to_le_bytes();
        }
    }
    let from = if decoded { direct } else { 0 };
    for (value, encoded) in out[from..].iter_mut().zip(encoded[from * 8..].as_chunks::<8>().0) {
        *value = F::decode(u64::from_le_bytes(*encoded) as i64, factor, exponent);
    }
    for (value, position) in values.chunks_exact(width).zip(positions) {
        out[position] = F::from_le(value);
    }
    Ok(())
}

/// `AlpRDScanState`: floats cut in two, the bits on the left an index of a small dictionary.
pub fn scan_alprd(segment: &[u8], count: usize, width: usize, out: &mut Vec<u8>) -> Result<()> {
    fn scan<F: AlpFloat>(segment: &[u8], count: usize, out: &mut Vec<u8>) -> Result<()> {
        let header = AlprdHeader::of::<F>(segment)?;
        let mut values = [F::default(); ALP_VECTOR_SIZE];
        for vector in alp_vectors(segment, count, header.data_start, ALPRD_CODEC)? {
            let (rows, vector) = vector?;
            decode_alprd_vector(vector, &header, &mut values[..rows])?;
            for value in &values[..rows] {
                value.write_le(out);
            }
        }
        Ok(())
    }
    if width == 8 {
        scan::<f64>(segment, count, out)
    } else {
        scan::<f32>(segment, count, out)
    }
}

/// What is reported of a damaged ALPRD segment.
const ALPRD_CODEC: &str = "ALPRD";
const ALPRD_VECTOR: &str = "ALPRD vector";
const ALPRD_MAX_DICTIONARY_SIZE: usize = 8;

/// What an ALPRD segment starts with: how its floats are cut, and the left parts most of them have.
pub(crate) struct AlprdHeader {
    right_width: usize,
    left_width: usize,
    /// an index past the stored entries reads zero, which exceptions rely on
    dictionary: [u16; ALPRD_MAX_DICTIONARY_SIZE],
    /// where the segment's vectors start
    data_start: usize,
}

impl AlprdHeader {
    /// That of a segment of `F`s.
    pub(crate) fn of<F: AlpFloat>(segment: &[u8]) -> Result<Self> {
        const MAX_LEFT_WIDTH: usize = 3;
        alp_metadata_end(segment, ALPRD_HEADER, ALPRD_CODEC)?;
        let header = bytes(segment, 4, 3, "the header of an ALPRD segment")?;
        let (right_width, left_width, entries) =
            (usize::from(header[0]), usize::from(header[1]), usize::from(header[2]));
        let max_right_width = F::WIDTH * 8 - 1;
        if right_width > max_right_width {
            return Err(alp_corrupt(
                ALPRD_CODEC,
                &format!("right bit width {right_width} exceeds {max_right_width}"),
            ));
        }
        if left_width > MAX_LEFT_WIDTH {
            return Err(alp_corrupt(
                ALPRD_CODEC,
                &format!("left bit width {left_width} exceeds {MAX_LEFT_WIDTH}"),
            ));
        }
        if entries > ALPRD_MAX_DICTIONARY_SIZE {
            return Err(corrupted(
                "Corrupt database file: ALPRD dictionary size exceeds maximum",
            ));
        }
        let stored = bytes(segment, ALPRD_HEADER, entries * 2, "the dictionary of an ALPRD segment")?;
        let mut dictionary = [0u16; ALPRD_MAX_DICTIONARY_SIZE];
        for (entry, b) in dictionary.iter_mut().zip(stored.chunks_exact(2)) {
            *entry = u16::from_le_bytes(b.try_into().expect("2 bytes"));
        }
        Ok(Self {
            right_width,
            left_width,
            dictionary,
            data_start: ALPRD_HEADER + entries * 2,
        })
    }

    /// [`alp_vector_ranges`] of the segment of `count` values this is the header of.
    pub(crate) fn vector_ranges(&self, segment: &[u8], count: usize) -> Result<Vec<(usize, Range<usize>)>> {
        vector_ranges(segment, count, self.data_start, ALPRD_CODEC)
    }
}

/// One vector of an ALPRD segment (`AlpRDScanState::LoadVector`, `AlpRDDecompression::Decompress`): its values into
/// `out`, which has room for exactly its rows.
pub(crate) fn decode_alprd_vector<F: AlpFloat>(mut vector: &[u8], header: &AlprdHeader, out: &mut [F]) -> Result<()> {
    const UNCOMPRESSED_MODE: u16 = u16::MAX;
    let rows = out.len();
    if rows > ALP_VECTOR_SIZE {
        return Err(alp_corrupt(ALPRD_CODEC, &format!("vector of {rows} rows")));
    }
    let exceptions = u16::from_le_bytes(advance(&mut vector, 2, ALPRD_VECTOR)?.try_into().expect("2 bytes"));
    if exceptions == UNCOMPRESSED_MODE {
        let values = advance(&mut vector, rows * F::WIDTH, ALPRD_VECTOR)?;
        for (value, bytes) in out.iter_mut().zip(values.chunks_exact(F::WIDTH)) {
            *value = F::from_le(bytes);
        }
        return Ok(());
    }
    if usize::from(exceptions) > rows {
        return Err(alp_corrupt(
            ALPRD_CODEC,
            &format!("exception count {exceptions} exceeds vector size {rows}"),
        ));
    }
    let (right_width, left_width) = (header.right_width, header.left_width);
    let left = advance(&mut vector, packed_size(rows, left_width), ALPRD_VECTOR)?;
    let right = advance(&mut vector, packed_size(rows, right_width), ALPRD_VECTOR)?;
    let (values, positions) = alp_exceptions(&mut vector, usize::from(exceptions), 2, rows, ALPRD_CODEC, ALPRD_VECTOR)?;

    // the left part of each value where it goes, then the right ones as they are unpacked
    let dictionary = header.dictionary.map(|left| u64::from(left) << right_width);
    let mut lefts = [0u64; ALP_VECTOR_SIZE];
    let mut slots = lefts[..rows].chunks_mut(ALGORITHM_GROUP_SIZE);
    unpack_groups(left, rows, left_width, |group| {
        for (slot, &index) in slots.next().unwrap_or_default().iter_mut().zip(group) {
            *slot = dictionary[index as usize % ALPRD_MAX_DICTIONARY_SIZE];
        }
    });
    if right_width <= MAX_GROUP_WIDTH {
        let mut slots = (out.chunks_mut(ALGORITHM_GROUP_SIZE)).zip(lefts.chunks(ALGORITHM_GROUP_SIZE));
        unpack_groups(right, rows, right_width, |group| {
            let Some((out, lefts)) = slots.next() else { return };
            for ((value, &left), &right) in out.iter_mut().zip(lefts).zip(group) {
                *value = F::of_bits(left | right);
            }
        });
    } else {
        for (row, (value, &left)) in out.iter_mut().zip(&lefts).enumerate() {
            *value = F::of_bits(left | read_bits(right, row * right_width, right_width) as u64);
        }
    }
    // an exception has another left part, in full
    let right_bits = (1u64 << right_width) - 1;
    for (left, position) in values.chunks_exact(2).zip(positions) {
        let left = u64::from(u16::from_le_bytes(left.try_into().expect("2 bytes")));
        out[position] = F::of_bits(left << right_width | out[position].bits() & right_bits);
    }
    Ok(())
}

/// `ROARING_CONTAINER_SIZE`, `COMPRESSED_SEGMENT_COUNT` and the rest of roaring.hpp.
const ROARING_CONTAINER_SIZE: usize = 2048;
const COMPRESSED_SEGMENT_COUNT: usize = 8;
const COMPRESSED_SEGMENT_SIZE: usize = 256;
const COMPRESSED_ARRAY_THRESHOLD: usize = 8;
const COMPRESSED_RUN_THRESHOLD: usize = 4;
const BITSET_CONTAINER_SENTINEL: usize = 249;

/// `ContainerSegmentScan`: positions kept as a byte, each 256 of them under a count of how many
/// are there.
struct ContainerSegments<'a> {
    counts: &'a [u8],
    index: usize,
    count: u8,
}

impl ContainerSegments<'_> {
    /// The base of the next position.
    fn next_base(&mut self) -> usize {
        while self.index < COMPRESSED_SEGMENT_COUNT && self.count >= self.counts[self.index] {
            self.count = 0;
            self.index += 1;
        }
        self.count = self.count.wrapping_add(1);
        self.index * COMPRESSED_SEGMENT_SIZE
    }
}

/// The positions of an array or run container, which are absolute or kept by 256 at a time.
fn compressed_positions(data: &[u8], stored: usize, compressed: bool, wide: usize) -> Result<Vec<usize>> {
    let what = "a Roaring container";
    if compressed {
        let counts = bytes(data, 0, COMPRESSED_SEGMENT_COUNT, what)?;
        let low = bytes(data, COMPRESSED_SEGMENT_COUNT, stored, what)?;
        let mut segments = ContainerSegments {
            counts,
            index: 0,
            count: 0,
        };
        Ok(low.iter().map(|&low| segments.next_base() + usize::from(low)).collect())
    } else {
        Ok(bytes(data, 0, stored * wide, what)?
            .chunks_exact(2)
            .map(|b| usize::from(u16::from_le_bytes(b.try_into().expect("2 bytes"))))
            .collect())
    }
}

/// Aligns `position`, an offset from the start of the data, to `to` bytes.
fn align(position: usize, to: usize) -> usize {
    position.div_ceil(to) * to
}

/// Where [`scan_roaring`] writes which rows are valid: a `bool` each, or a bit.
pub trait ValidityRows {
    fn rows(&self) -> usize;
    /// `rows` more, all valid or all not.
    fn grow(&mut self, rows: usize, valid: bool) -> Result<()>;
    /// `rows` more, as the bits from the first of `bytes` on.
    fn grow_by_bits(&mut self, bytes: &[u8], rows: usize) -> Result<()>;
    fn set(&mut self, row: usize, valid: bool);
    fn clear(&mut self, rows: Range<usize>);
}

impl ValidityRows for Vec<bool> {
    fn rows(&self) -> usize {
        self.len()
    }
    fn grow(&mut self, rows: usize, valid: bool) -> Result<()> {
        self.resize(self.len() + rows, valid);
        Ok(())
    }
    fn grow_by_bits(&mut self, bytes: &[u8], rows: usize) -> Result<()> {
        scan_validity(bytes, rows, self)
    }
    fn set(&mut self, row: usize, valid: bool) {
        self[row] = valid;
    }
    fn clear(&mut self, rows: Range<usize>) {
        self[rows].fill(false);
    }
}

/// A bit a row, lowest first, set for the valid ones. Rows are added at a word's start: after a multiple of 64.
#[derive(Debug, Default)]
pub struct ValidityBits {
    pub words: Vec<i64>,
    rows: usize,
}

impl ValidityBits {
    fn add_rows(&mut self, rows: usize) -> Result<()> {
        if !self.rows.is_multiple_of(64) {
            return Err(corrupted("Corrupted validity segment: it ends within a vector"));
        }
        self.rows += rows;
        Ok(())
    }
}

impl ValidityRows for ValidityBits {
    fn rows(&self) -> usize {
        self.rows
    }
    fn grow(&mut self, rows: usize, valid: bool) -> Result<()> {
        self.add_rows(rows)?;
        self.words.resize(self.rows.div_ceil(64), if valid { -1 } else { 0 });
        Ok(())
    }
    fn grow_by_bits(&mut self, bytes: &[u8], rows: usize) -> Result<()> {
        let words = validity_words(bytes, rows)?;
        self.add_rows(rows)?;
        let words = words.chunks_exact(8);
        self.words
            .extend(words.map(|word| i64::from_le_bytes(word.try_into().expect("8 bytes"))));
        Ok(())
    }
    fn set(&mut self, row: usize, valid: bool) {
        let bit = 1i64 << (row % 64);
        let word = &mut self.words[row / 64];
        *word = if valid { *word | bit } else { *word & !bit };
    }
    fn clear(&mut self, rows: Range<usize>) {
        let mut row = rows.start;
        while row < rows.end {
            let (word, from) = (row / 64, row % 64);
            let bits = (64 - from).min(rows.end - row);
            let mask = (u64::MAX >> (64 - bits)) << from;
            self.words[word] &= !(mask as i64);
            row += bits;
        }
    }
}

/// `RoaringScanState`: containers of 2048 bits, each a list of NULL runs, of positions that are
/// (or aren't) NULL, or a bitset, whichever is the smallest. A set bit is a value.
pub fn scan_roaring(segment: &[u8], count: usize, out: &mut impl ValidityRows) -> Result<()> {
    const IS_RUN: u8 = 2;
    const IS_INVERTED: u8 = 1;
    const METADATA: &str = "Roaring metadata";
    const DATA: &str = "Roaring container data";
    let invalid_run = || corrupted("Corrupted Roaring segment: invalid run bounds or ordering");
    let what = "a Roaring segment";
    let metadata_offset = u64_at(segment, 0, what)? as usize;
    let body = segment.get(8..).ok_or_else(|| out_of_bounds(what))?;
    let mut metadata = body
        .get(metadata_offset..)
        .ok_or_else(|| corrupted("Corrupted Roaring segment body: offset is outside the segment"))?;
    // `RoaringScanState::ReadLayout`: the containers' data is what comes before the metadata
    let body = &body[..metadata_offset];
    // each container's data has to fit in it (`data.Skip` of the constructor)
    let fits = |position: usize, size: usize| {
        if position.checked_add(size).is_none_or(|end| end > body.len()) {
            return Err(read_past(DATA));
        }
        Ok(())
    };

    let containers = count.div_ceil(ROARING_CONTAINER_SIZE);
    let types = advance(&mut metadata, packed_size(containers, 2), METADATA)?;
    let types = unpack(types, containers, 2, what)?;
    let runs = types.iter().filter(|&&t| t as u8 & IS_RUN != 0).count();
    let run_counts = advance(&mut metadata, packed_size(runs, 7), METADATA)?;
    let mut run_counts = unpack(run_counts, runs, 7, what)?.into_iter();
    let mut cardinalities = advance(&mut metadata, containers - runs, METADATA)?.iter();

    let mut position = 0;
    for (index, &container_type) in types.iter().enumerate() {
        let container_type = container_type as u8;
        let size = ROARING_CONTAINER_SIZE.min(count - index * ROARING_CONTAINER_SIZE);
        let start = out.rows();
        if container_type & IS_RUN != 0 {
            let number = run_counts.next().expect("one count per run container") as usize;
            let compressed = number >= COMPRESSED_RUN_THRESHOLD;
            if !compressed {
                position = align(position, 4);
            }
            let size_in_bytes = if compressed {
                COMPRESSED_SEGMENT_COUNT + number * 2
            } else {
                number * 4
            };
            fits(position, size_in_bytes)?;
            let values = compressed_positions(&body[position..], number * 2, compressed, 2)?;
            position += size_in_bytes;
            out.grow(size, true)?;
            let mut previous_end = 0;
            for pair in values.chunks_exact(2) {
                // compressed runs store their end, the others their length less one
                let end = if compressed { pair[1] } else { pair[0] + 1 + pair[1] };
                if pair[0] < previous_end || end <= pair[0] {
                    return Err(invalid_run());
                }
                previous_end = end;
                // finalizing can make the last run end one past the container
                let end = end.min(size);
                if pair[0] >= size {
                    return Err(invalid_run());
                }
                out.clear(start + pair[0]..start + end);
            }
            continue;
        }
        let cardinality = usize::from(*cardinalities.next().expect("one count per other container"));
        if cardinality == BITSET_CONTAINER_SENTINEL {
            position = align(position, 8);
            let stored = size.div_ceil(64) * 8;
            fits(position, stored)?;
            out.grow_by_bits(&body[position..], size)?;
            position += stored;
            continue;
        }
        let compressed = cardinality >= COMPRESSED_ARRAY_THRESHOLD;
        if !compressed {
            position = align(position, 2);
        }
        let size_in_bytes = if compressed {
            COMPRESSED_SEGMENT_COUNT + cardinality
        } else {
            cardinality * 2
        };
        fits(position, size_in_bytes)?;
        let values = compressed_positions(&body[position..], cardinality, compressed, 2)?;
        position += size_in_bytes;
        // inverted arrays list the NULLs, and the others the values
        let listed_valid = container_type & IS_INVERTED == 0;
        out.grow(size, !listed_valid)?;
        for &value in &values {
            if value >= size {
                return Err(corrupted(
                    "Corrupted Roaring segment: invalid array position or ordering",
                ));
            }
            out.set(start + value, listed_valid);
        }
    }
    Ok(())
}

/// `dict_fsst::CompressedStringScanState`: a dictionary, whose strings can be compressed with FSST
/// as a whole, and per row an index of it. Index 0 is NULL, and the rows that have it go to `nulls`:
/// such a segment takes care of NULLs by itself, and its validity is an empty segment that says
/// nothing.
pub fn scan_dict_fsst(segment: &[u8], count: usize, out: &mut StringRows, nulls: &mut Vec<usize>) -> Result<()> {
    let (strings, indices) = decode_dict_fsst(segment, count)?;
    for index in indices {
        if index == 0 {
            nulls.push(out.len());
        }
        out.push(strings.get(index as usize));
    }
    Ok(())
}

/// The header, symbol table, lengths and indices of a DICT_FSST segment, checked as C++ checks them.
fn parse_dict_fsst(segment: &[u8], count: usize) -> Result<DictFsst<'_>> {
    parse_dict_fsst_as(segment, count, true)
}

/// [`parse_dict_fsst`], with the indices of the rows unpacked only if `unpack_indices`.
fn parse_dict_fsst_as(segment: &[u8], count: usize, unpack_indices: bool) -> Result<DictFsst<'_>> {
    const HEADER_SIZE: usize = 16;
    const DICTIONARY: u8 = 0;
    const DICT_FSST: u8 = 1;
    const FSST_ONLY: u8 = 2;
    let what = "a DICT_FSST segment";
    let dict_size = u32_at(segment, 0, what)? as usize;
    let dict_count = u32_at(segment, 4, what)? as usize;
    let header = bytes(segment, 8, 3, what)?;
    let (mode, lengths_width, indices_width) = (header[0], usize::from(header[1]), usize::from(header[2]));
    let table_size = u32_at(segment, 12, what)? as usize;
    if mode > FSST_ONLY {
        return Err(corrupt(format!("unrecognized DICT_FSST compression mode {mode}")));
    }
    if dict_count == 0 || (mode == FSST_ONLY && count > dict_count - 1) {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: dictionary index is out of range",
        ));
    }
    let invalid_width = || {
        corrupted(
            "Failed to scan dictionary string - bitpacking width was invalid. Database file appears to be corrupted.",
        )
    };
    if indices_width > 32 || lengths_width > 32 || (lengths_width == 0 && mode != DICTIONARY) {
        return Err(invalid_width());
    }
    if lengths_width == 0 && dict_count > 2 {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: zero-width lengths allow at most two dictionary entries",
        ));
    }
    let mut position = HEADER_SIZE;
    let dictionary_at = position;
    let dictionary = bytes(segment, position, dict_size, what)?;
    position = align(position + dict_size, 8);
    let table = bytes(segment, position, table_size, what)?;
    position = align(position + table_size, 8);
    let packed = bytes(segment, position, packed_size(dict_count, lengths_width), what)?;
    let lengths = unpack_u32(packed, dict_count, lengths_width, what)?;
    position = align(position + packed.len(), 8);
    let packed = bytes(segment, position, packed_size(count, indices_width), what)?;
    let packed_indices = (mode != FSST_ONLY).then(|| (position..position + packed.len(), indices_width));
    let indices = (mode != FSST_ONLY && unpack_indices)
        .then(|| unpack_u32(packed, count, indices_width, what))
        .transpose()?;

    if lengths[0] != 0 {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: string lengths exceed the dictionary size",
        ));
    }
    let decoder = if mode == DICT_FSST || mode == FSST_ONLY {
        Some(fsst_import(table)?.ok_or_else(|| corrupted("Failed to scan DICT_FSST string segment: invalid FSST symbol table. Database file appears to be corrupted."))?)
    } else {
        None
    };
    // where each entry ends
    let mut ends = Vec::with_capacity(lengths.len());
    let mut offset = 0usize;
    for &length in &lengths {
        offset = offset.saturating_add(length as usize);
        ends.push(offset);
    }
    // checked for all of them here (`LoadStringLengths`), as a reader of some of the rows may not come to the entry
    // that is past the dictionary, and those before it are then not to be trusted either
    if offset > dictionary.len() {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: string lengths exceed the dictionary size",
        ));
    }
    Ok(DictFsst {
        dictionary,
        ends,
        decoder,
        indices,
        dictionary_at,
        packed_indices,
    })
}

/// A DICT_FSST segment, read as far as its entries: where each ends in the dictionary, and per row its entry
/// (`None` of `FSST_ONLY`, where row `i` has entry `i + 1`).
struct DictFsst<'a> {
    dictionary: &'a [u8],
    ends: Vec<usize>,
    decoder: Option<FsstDecoder>,
    indices: Option<Vec<u32>>,
    /// where in the segment the dictionary starts, and the packed indices with their width (none for FSST_ONLY)
    dictionary_at: usize,
    packed_indices: Option<(std::ops::Range<usize>, usize)>,
}

impl DictFsst<'_> {
    fn entry(&self, index: usize, out: &mut StringRows) -> Result<()> {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        let entry = self
            .dictionary
            .get(start..self.ends[index])
            .ok_or_else(|| corrupted("Corrupted DICT_FSST segment: string lengths exceed the dictionary size"))?;
        match &self.decoder {
            Some(decoder) => out.push_with(|out| decoder.decompress_into(entry, out)),
            None => {
                out.push(entry);
                Ok(())
            }
        }
    }

    /// The entry of row `row`, which must be one of the dictionary.
    fn index_of(&self, row: usize) -> Result<u32> {
        let index = match &self.indices {
            Some(indices) => indices[row],
            None => row as u32 + 1,
        };
        if index as usize >= self.ends.len() {
            return Err(corrupted(
                "Corrupted DICT_FSST segment: dictionary index is out of range",
            ));
        }
        Ok(index)
    }
}

/// `DictFSSTCompressionState` read back: the entries of the dictionary, and per row its entry (0 the empty string
/// a NULL has).
pub fn decode_dict_fsst(segment: &[u8], count: usize) -> Result<(StringRows, Vec<u32>)> {
    let parsed = parse_dict_fsst(segment, count)?;
    let mut strings = StringRows::with_capacity(parsed.ends.len().min(1 << 16));
    for index in 0..parsed.ends.len() {
        parsed.entry(index, &mut strings)?;
    }
    let indices = match parsed.indices {
        Some(indices) => indices,
        None => return Ok((strings, (1..=count as u32).collect())),
    };
    if indices.iter().any(|&index| index as usize >= strings.len()) {
        return Err(corrupted(
            "Corrupted DICT_FSST segment: dictionary index is out of range",
        ));
    }
    Ok((strings, indices))
}

/// The entries of `dictionary` but entry 0 onto `out`, each up to its place in `ends` from the one before: as streams of
/// up to [`STREAM_CODES`] codes rather than one call per entry.
fn decode_entries(decoder: &FsstDecoder, dictionary: &[u8], ends: &[usize], out: &mut StringRows) -> Result<()> {
    let (mut decoded, mut offsets) = (Vec::new(), Vec::new());
    let mut first = 1;
    while first < ends.len() {
        let start = ends[first - 1];
        let mut last = first;
        while last + 1 < ends.len() && ends[last + 1].saturating_sub(start) <= STREAM_CODES {
            last += 1;
        }
        let input = dictionary
            .get(start..ends[last])
            .ok_or_else(|| corrupted("Corrupted DICT_FSST segment: string lengths exceed the dictionary size"))?;
        let ends = ends[first..=last].iter().map(|end| end - start);
        decoder.decompress_strings(input, ends, &mut decoded, &mut offsets, out)?;
        first = last + 1;
    }
    Ok(())
}

/// [`decode_dict_fsst`] with the entries but entry 0 (the empty string a NULL has) onto `entries`: per row where in
/// `entries` its entry went, or 0 for a NULL (whose entry 0 of `entries` must stand for).
pub fn decode_dict_fsst_onto(segment: &[u8], count: usize, entries: &mut StringRows) -> Result<Vec<u32>> {
    let parsed = parse_dict_fsst(segment, count)?;
    let dict_count = parsed.ends.len();
    let base = entries.len() as u32;
    match &parsed.decoder {
        Some(decoder) if dict_count > 0 => {
            // text is mostly at least twice as long as its codes: room for that at once saves some of the copies that a
            // growing buffer makes
            entries.bytes.reserve(parsed.dictionary.len() * 2);
            entries.ends.reserve(dict_count);
            decode_entries(decoder, parsed.dictionary, &parsed.ends, entries)?;
        }
        _ => {
            for index in 1..dict_count {
                parsed.entry(index, entries)?;
            }
        }
    }
    let shift = |index: u32| if index == 0 { 0 } else { base + index - 1 };
    match parsed.indices {
        Some(mut indices) => {
            if indices.iter().any(|&index| index as usize >= dict_count) {
                return Err(corrupted(
                    "Corrupted DICT_FSST segment: dictionary index is out of range",
                ));
            }
            for index in &mut indices {
                *index = shift(*index);
            }
            Ok(indices)
        }
        None => Ok((1..=count as u32).map(shift).collect()),
    }
}

/// The strings of rows `rows` (ascending) of a DICT_FSST segment of `count` rows, onto a dictionary: each entry the
/// rows use goes into `entries` once, the first time a row has it, and each row's place in `entries` goes into
/// `selection`. Entry 0 of the segment, which a NULL has, is `entries`' 0. A column of few strings so decodes each
/// of them once, rather than once for each row.
pub fn decode_dict_fsst_rows_onto(
    segment: &[u8],
    count: usize,
    rows: &[u32],
    entries: &mut StringRows,
    selection: &mut Vec<u32>,
) -> Result<()> {
    let parsed = parse_dict_fsst(segment, count)?;
    // by entry of the segment, where it is in `entries`; `u32::MAX` for one not decoded yet
    let mut position = vec![u32::MAX; parsed.ends.len()];
    position[0] = 0;
    selection.reserve(rows.len());
    for &row in rows {
        if row as usize >= count {
            return Err(corrupt("a row past the rows of a column"));
        }
        let index = parsed.index_of(row as usize)? as usize;
        if position[index] == u32::MAX {
            position[index] = entries.len() as u32;
            parsed.entry(index, entries)?;
        }
        selection.push(position[index]);
    }
    Ok(())
}

/// The places of a range's entries, borrowed from a [`DictFsstSegment`] so that the loop over its rows keeps them in
/// registers.
struct Places<'a> {
    slots: &'a mut [u64],
    new: &'a mut Vec<u32>,
    /// the range's epoch, in the high half
    epoch: u64,
    before: u32,
}

impl Places<'_> {
    /// Where entry `index` is in the entries of this range: the first time it is asked for, after those there before
    /// and those of `new`, for [`DictFsstSegment::new_entries`] to decode there.
    #[inline(always)]
    fn of(&mut self, index: u32) -> u32 {
        let slot = &mut self.slots[index as usize];
        if *slot & !u64::from(u32::MAX) != self.epoch {
            *slot = self.epoch | u64::from(self.before + self.new.len() as u32);
            self.new.push(index);
        }
        *slot as u32
    }
}

/// The most codes [`DictFsstSegment::new_entries`] decodes as one stream, so that what they decode to, up to 8 bytes
/// each, stays in a core's first cache until it is copied.
const STREAM_CODES: usize = 4096;

/// A DICT_FSST segment read a vector at a time (`DictFSSTCompressionStorage::StringScanPartial`): its block stays
/// pinned, its dictionary lengths and symbol table are read once, and for each range of rows only their indices are
/// unpacked and only the entries they use are decoded.
pub struct DictFsstSegment {
    block: std::sync::Arc<Vec<u8>>,
    /// the rows of the segment
    count: usize,
    dictionary: std::ops::Range<usize>,
    ends: Vec<usize>,
    decoder: Option<FsstDecoder>,
    packed_indices: Option<(std::ops::Range<usize>, usize)>,
    /// by entry: in the high half the epoch of the range it was last placed in, in the low half its place in that
    /// range's entries; one load per row where two arrays took two
    slots: Vec<u64>,
    epoch: u32,
    indices: Vec<u32>,
    /// the entries of the current range that are still to be decoded, in the order of their positions
    new: Vec<u32>,
    /// what [`FsstDecoder::decompress_strings`] works in
    scratch: (Vec<u8>, Vec<usize>),
}

impl std::fmt::Debug for DictFsstSegment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DictFsstSegment")
            .field("count", &self.count)
            .field("entries", &self.ends.len())
            .finish()
    }
}

impl DictFsstSegment {
    pub fn open(block: std::sync::Arc<Vec<u8>>, offset: usize, count: usize) -> Result<Self> {
        let segment = block
            .get(offset..)
            .ok_or_else(|| corrupted("Corrupted fixed-size segment: block offset exceeds the block size"))?;
        let parsed = parse_dict_fsst_as(segment, count, false)?;
        let dictionary = offset + parsed.dictionary_at..offset + parsed.dictionary_at + parsed.dictionary.len();
        let packed_indices = parsed
            .packed_indices
            .map(|(range, width)| (offset + range.start..offset + range.end, width));
        let entries = parsed.ends.len();
        Ok(Self {
            dictionary,
            ends: parsed.ends,
            decoder: parsed.decoder,
            packed_indices,
            block,
            count,
            slots: vec![0; entries],
            epoch: 0,
            indices: Vec::new(),
            new: Vec::new(),
            scratch: Default::default(),
        })
    }

    /// The rows of the segment.
    pub fn count(&self) -> usize {
        self.count
    }

    /// At most about the bytes of text `rows` of rows like the segment's take, decoded, if they are mostly distinct:
    /// its dictionary's codes over its rows, four times over (TPC-H o_comment's text is 3.2 times its codes). Room for
    /// more than is used costs only address space, room for less a copy of what was decoded.
    pub fn text_estimate(&self, rows: usize) -> usize {
        self.dictionary.len() * 4 * rows / self.count.max(1)
    }

    /// The strings of rows `rows` onto a dictionary, as [`decode_dict_fsst_rows_onto`]: each entry the rows use goes
    /// into `entries` once, and each row's place in `entries` into `selection`; entry 0 (a NULL's) is `entries`' 0.
    ///
    /// With `keep`, only those rows (ascending offsets in `rows`) go onto `selection`, and only their entries are
    /// decoded.
    pub fn rows_onto(
        &mut self,
        rows: std::ops::Range<usize>,
        keep: Option<&[u32]>,
        entries: &mut StringRows,
        selection: &mut Vec<u32>,
    ) -> Result<()> {
        if let (Some(keep), Some((packed, width))) = (keep, &self.packed_indices)
            && keep.len() * SPARSE_KEEP_RATIO < rows.len()
        {
            // few rows of many: each one's index read where it is, rather than unpacking them all
            let (packed, width) = (packed.clone(), *width);
            if rows.end > self.count {
                return Err(corrupt("a row past the rows of a column"));
            }
            let data = &self.block[packed];
            bytes(data, 0, packed_size(rows.end, width), "a DICT_FSST segment")?;
            let mask = if width == 0 { 0 } else { u64::MAX >> (64 - width) };
            let mut indices = std::mem::take(&mut self.indices);
            indices.clear();
            for &i in keep {
                if i as usize >= rows.len() {
                    self.indices = indices;
                    return Err(corrupt("a row past the rows of a column"));
                }
                indices.push(load_bits(data, (rows.start + i as usize) * width, mask) as u32);
            }
            if indices.iter().any(|&index| index as usize >= self.ends.len()) {
                self.indices = indices;
                return Err(corrupted(
                    "Corrupted DICT_FSST segment: dictionary index is out of range",
                ));
            }
            self.next_epoch();
            let mut places = self.places(entries.len());
            selection.extend(indices.iter().map(|&index| places.of(index)));
            self.indices = indices;
            return self.new_entries(entries);
        }
        self.unpack_indices(rows.clone())?;
        self.next_epoch();
        let indices = std::mem::take(&mut self.indices);
        let mut places = self.places(entries.len());
        let result = match keep {
            Some(keep) => {
                selection.reserve(keep.len());
                keep.iter().try_for_each(|&i| {
                    let index = *indices
                        .get(i as usize)
                        .ok_or_else(|| corrupt("a row past the rows of a column"))?;
                    selection.push(places.of(index));
                    Ok(())
                })
            }
            None => {
                selection.extend(indices.iter().map(|&index| places.of(index)));
                Ok(())
            }
        };
        self.indices = indices;
        result.and_then(|()| self.new_entries(entries))
    }

    /// A new range: the entries decoded for the last one are not in `entries` any more. Entry 0, a NULL's, is
    /// always at 0 and never decoded.
    fn next_epoch(&mut self) {
        self.new.clear();
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.slots.fill(0);
            self.epoch = 1;
        }
        self.slots[0] = u64::from(self.epoch) << 32;
    }

    /// Where the entries of this range go, of which `before` are in the entries already: see [`Places::of`].
    fn places(&mut self, before: usize) -> Places<'_> {
        Places {
            slots: &mut self.slots,
            new: &mut self.new,
            epoch: u64::from(self.epoch) << 32,
            before: before as u32,
        }
    }

    /// Decodes the entries [`Places::of`] was asked for the first time onto `entries`: those next to each other
    /// in the dictionary, as those of strings that are mostly distinct are, as one stream.
    fn new_entries(&mut self, entries: &mut StringRows) -> Result<()> {
        let new = std::mem::take(&mut self.new);
        let (mut decoded, mut offsets) = std::mem::take(&mut self.scratch);
        // the codes of entries `first` to `last`; entry 0 is the NULL's, which is never asked for
        let codes = |first: u32, last: u32| self.ends[first as usize - 1]..self.ends[last as usize];
        // text takes about twice the room of its codes
        let total: usize = new.iter().map(|&index| codes(index, index).len()).sum();
        entries.bytes.reserve(total.min(self.dictionary.len()) * 2);
        let mut rest = new.as_slice();
        let mut result = Ok(());
        while let (Some(&first), Ok(())) = (rest.first(), &result) {
            let taken = 1 + rest
                .windows(2)
                .take_while(|pair| pair[0] + 1 == pair[1] && codes(first, pair[1]).len() <= STREAM_CODES)
                .count();
            let (run, after) = rest.split_at(taken);
            rest = after;
            result = match &self.decoder {
                Some(decoder) if taken > 1 => {
                    let last = run[taken - 1];
                    let range = codes(first, last);
                    let ends = self.ends[first as usize..=last as usize]
                        .iter()
                        .map(|end| end - range.start);
                    match self.block[self.dictionary.clone()].get(range.clone()) {
                        Some(input) => decoder.decompress_strings(input, ends, &mut decoded, &mut offsets, entries),
                        None => Err(corrupted(
                            "Corrupted DICT_FSST segment: string lengths exceed the dictionary size",
                        )),
                    }
                }
                _ => run.iter().try_for_each(|&index| self.entry(index as usize, entries)),
            };
        }
        self.scratch = (decoded, offsets);
        self.new = new;
        self.new.clear();
        result
    }

    /// The entries of the dictionary, the NULL's (0) included.
    pub fn entry_count(&self) -> usize {
        self.ends.len()
    }

    /// The entries of the dictionary of rows `keep` (ascending offsets) of rows `rows` (`GetSelVec`): of few rows of
    /// many, each one's index read where it is, rather than unpacking them all.
    pub fn kept_indices(&mut self, rows: std::ops::Range<usize>, keep: &[u32]) -> Result<Vec<u32>> {
        if keep.last().is_some_and(|&last| last as usize >= rows.len()) || rows.end > self.count {
            return Err(corrupt("a row past the rows of a column"));
        }
        let indices: Vec<u32> = match &self.packed_indices {
            Some((packed, width)) if keep.len() * SPARSE_KEEP_RATIO < rows.len() => {
                let width = *width;
                let data = &self.block[packed.clone()];
                bytes(data, 0, packed_size(rows.end, width), "a DICT_FSST segment")?;
                let mask = if width == 0 { 0 } else { u64::MAX >> (64 - width) };
                keep.iter()
                    .map(|&i| load_bits(data, (rows.start + i as usize) * width, mask) as u32)
                    .collect()
            }
            _ => {
                self.unpack_indices(rows)?;
                if let Ok(indices) = <&[u32; METADATA_GROUP_SIZE]>::try_from(self.indices.as_slice()) {
                    let mut kept = vec![0; keep.len()];
                    gather_rows(indices, keep, 0, &mut kept);
                    return Ok(kept);
                }
                return Ok(keep.iter().map(|&i| self.indices[i as usize]).collect());
            }
        };
        if indices.iter().any(|&index| index as usize >= self.ends.len()) {
            return Err(corrupted(
                "Corrupted DICT_FSST segment: dictionary index is out of range",
            ));
        }
        Ok(indices)
    }

    /// The entries of the dictionary of rows `rows` (`BitpackingPrimitives::UnPackBuffer` of the selection buffer).
    pub fn indices(&mut self, rows: std::ops::Range<usize>) -> Result<&[u32]> {
        self.unpack_indices(rows)?;
        Ok(&self.indices)
    }

    fn unpack_indices(&mut self, rows: std::ops::Range<usize>) -> Result<()> {
        if rows.end > self.count {
            return Err(corrupt("a row past the rows of a column"));
        }
        self.indices.clear();
        match &self.packed_indices {
            Some((packed, width)) => {
                let first_group = rows.start / ALGORITHM_GROUP_SIZE;
                let skip = rows.start - first_group * ALGORITHM_GROUP_SIZE;
                let data = &self.block[packed.start + first_group * (ALGORITHM_GROUP_SIZE * width / 8)..packed.end];
                unpack_u32_into(data, skip, rows.len(), *width, "a DICT_FSST segment", &mut self.indices)?;
            }
            None => self.indices.extend((rows.start as u32 + 1)..(rows.end as u32 + 1)),
        }
        // the largest; none is checked where the bits of an index can't go past the dictionary
        let in_range = match &self.packed_indices {
            Some((_, width)) => *width < 32 && 1usize << width <= self.ends.len(),
            None => false,
        };
        if !in_range && pintaildb_common::vector::max_index(&self.indices) as usize >= self.ends.len() {
            return Err(corrupted(
                "Corrupted DICT_FSST segment: dictionary index is out of range",
            ));
        }
        Ok(())
    }

    /// Every entry of the dictionary, the NULL's (0) first (`DictFSSTCompressionStorage::StringInitScan` decoding the
    /// dictionary): what the rows of a range point into when most of them are read.
    pub fn all_entries(&self) -> Result<StringRows> {
        let count = self.ends.len();
        let Some(decoder) = &self.decoder else {
            let mut entries = StringRows::with_capacities(count, self.dictionary.len());
            entries.push_empty(1);
            for index in 1..count {
                self.entry(index, &mut entries)?;
            }
            return Ok(entries);
        };
        // room for the text at once (see [`Self::text_estimate`]), and the entries decoded as streams of up to
        // [`STREAM_CODES`] codes, as [`Self::new_entries`] decodes those next to each other, rather than one call per
        // entry (TPC-H Q9's filter on p_name decodes every entry of its segments)
        let mut entries = StringRows::with_capacities(count, self.dictionary.len() * 4);
        entries.push_empty(1);
        decode_entries(decoder, &self.block[self.dictionary.clone()], &self.ends, &mut entries)?;
        Ok(entries)
    }

    fn entry(&self, index: usize, out: &mut StringRows) -> Result<()> {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        let dictionary = &self.block[self.dictionary.clone()];
        let entry = dictionary
            .get(start..self.ends[index])
            .ok_or_else(|| corrupted("Corrupted DICT_FSST segment: string lengths exceed the dictionary size"))?;
        match &self.decoder {
            Some(decoder) => out.push_with(|out| decoder.decompress_into(entry, out)),
            None => {
                out.push(entry);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Roaring segments read as bits as they read as `bool`s: containers of runs, of listed NULLs or values, of bits,
    /// all valid or none, and a last one in part.
    #[test]
    fn roaring_segments_read_as_bits() {
        type Shape = fn(usize) -> bool;
        let rows = 7 * 2048 + 777;
        let shapes: [(&str, Shape); 8] = [
            ("all", |_| true),
            ("none", |_| false),
            ("few NULLs", |i| i % 1000 != 63),
            ("few values", |i| i % 700 == 64),
            ("long runs", |i| i / 300 % 2 == 0),
            ("runs at the words' ends", |i| {
                !(i % 512).is_multiple_of(192) && i % 512 > 63
            }),
            ("half", |i| (i * 7919) % 13 < 6),
            ("each container another", |i| match i / 2048 % 4 {
                0 => i % 2 == 0,
                1 => i % 2048 < 5,
                2 => i % 2048 > 2040,
                _ => i % 130 != 0,
            }),
        ];
        for (name, shape) in shapes {
            let valid: Vec<bool> = (0..rows).map(shape).collect();
            let mut bits = ValidityBits::default();
            let mut read = Vec::new();
            for (segment, count) in crate::storage::encode::encode_roaring(&valid, 262_144) {
                scan_roaring(&segment, count, &mut read).unwrap();
                scan_roaring(&segment, count, &mut bits).unwrap();
            }
            assert!(read == valid, "{name}");
            let bit = |row: usize| bits.words[row / 64] >> (row % 64) & 1 != 0;
            assert!((0..rows).all(|row| bit(row) == valid[row]), "{name} as bits");
            assert_eq!((bits.rows(), bits.words.len()), (rows, rows.div_ceil(64)));
            // the last segment ended within a word, where no other can go on
            assert!(!rows.is_multiple_of(64) && bits.grow(1, true).is_err());
        }
    }

    /// ALPRD segments the writer makes scan back to the same bits, wherever they are cut and with exceptions; damaged ones
    /// don't crash.
    #[test]
    fn alprd_segments_scan_back_to_their_floats() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut wide, mut narrow, mut plain, mut with_exceptions) = (false, false, false, false);
        for rows in [1usize, 31, 32, 33, 1000, 1024, 1056, 3000, 40_000] {
            // numbers of many digits; some far from the others, or not finite; any bits at all, which are cut far left
            let digits: Vec<f64> = (0..rows).map(|i| (i as f64 + 1.0).sqrt()).collect();
            let far: Vec<f64> = (digits.iter().enumerate())
                .map(|(i, &value)| match i % 97 {
                    13 => f64::NAN,
                    41 => -value * 1e300,
                    60 => -0.0,
                    _ => value,
                })
                .collect();
            let any: Vec<f64> = (0..rows).map(|_| f64::from_bits(random())).collect();
            for values in [digits, far, any] {
                let doubles: Vec<u8> = values.iter().flat_map(|value| value.to_le_bytes()).collect();
                let floats: Vec<u8> = (values.iter())
                    .flat_map(|value| ((value.to_bits() >> 32) as u32).to_le_bytes())
                    .collect();
                for (data, width) in [(doubles, 8), (floats, 4)] {
                    for fallback in [true, false] {
                        let mut scanned = Vec::new();
                        for (segment, count) in crate::storage::encode::encode_alprd(&data, width, 262_144, fallback) {
                            scan_alprd(&segment, count, width, &mut scanned).unwrap();
                            let header = match width {
                                8 => AlprdHeader::of::<f64>(&segment).unwrap(),
                                _ => AlprdHeader::of::<f32>(&segment).unwrap(),
                            };
                            wide |= header.right_width > MAX_GROUP_WIDTH;
                            narrow |= header.right_width <= MAX_GROUP_WIDTH;
                            for (_, vector) in header.vector_ranges(&segment, count).unwrap() {
                                let exceptions = u16::from_le_bytes(segment[vector][..2].try_into().unwrap());
                                plain |= exceptions == u16::MAX;
                                with_exceptions |= (1..u16::MAX).contains(&exceptions);
                            }
                            // a damaged segment is an error or gives other floats, whichever byte is damaged
                            for _ in 0..20 {
                                let mut damaged = segment.clone();
                                let at = random() as usize % damaged.len();
                                damaged[at] ^= 1 << (random() % 8);
                                let _ = scan_alprd(&damaged, count, width, &mut Vec::new());
                                let _ = scan_alprd(&segment[..at], count, width, &mut Vec::new());
                            }
                        }
                        assert!(scanned == data, "{rows} floats of {width} bytes");
                    }
                }
            }
        }
        assert!(wide && narrow && plain && with_exceptions);
    }

    /// ALP segments the writer makes scan back to the same floats, bit for bit: vectors whose runs of 32 are unpacked
    /// where they go and those whose rest goes value by value, at bit widths around the 25 of the fast unpacking,
    /// with exceptions, a last vector in part, and FLOATs.
    #[test]
    fn alp_segments_scan_back_to_their_floats() {
        let mut cases: Vec<Vec<f64>> = Vec::new();
        for digits in [1u32, 4, 6, 7, 8, 9, 12] {
            let modulus = 10f64.powi(digits as i32);
            for rows in [1usize, 31, 33, 1000, 1024, 1056, 3000] {
                cases.push(
                    (0..rows)
                        .map(|i| match i % 97 {
                            13 => f64::NAN,
                            41 => 1e300,
                            _ => ((i as f64 * 7919.0) % modulus) / 100.0,
                        })
                        .collect(),
                );
            }
        }
        for values in cases {
            let data: Vec<u8> = values.iter().flat_map(|value| value.to_le_bytes()).collect();
            let mut scanned = Vec::new();
            let mut one_by_one = Vec::new();
            for (segment, count) in crate::storage::encode::encode_alp(&data, 8, 262_144, true) {
                scan_alp(&segment, count, 8, &mut scanned).unwrap();
                // and every vector without the runs that NEON or VBMI unpack at once, as other machines decode them
                let mut doubles = [0f64; ALP_VECTOR_SIZE];
                let mut encoded = vec![0; ALP_VECTOR_BYTES];
                for vector in alp_vectors(&segment, count, 4, "ALP").unwrap() {
                    let (rows, vector) = vector.unwrap();
                    decode_alp_vector_runs(vector, rows, &mut doubles[..rows], &mut encoded, false).unwrap();
                    one_by_one.extend(doubles[..rows].iter().flat_map(|value| value.to_le_bytes()));
                }
            }
            assert_eq!(scanned, data, "{} doubles", values.len());
            assert_eq!(one_by_one, data, "{} doubles one by one", values.len());
            let floats: Vec<u8> = values.iter().flat_map(|&value| (value as f32).to_le_bytes()).collect();
            let mut scanned = Vec::new();
            let mut one_by_one = Vec::new();
            for (segment, count) in crate::storage::encode::encode_alp(&floats, 4, 262_144, true) {
                scan_alp(&segment, count, 4, &mut scanned).unwrap();
                // as the doubles: without the runs that VBMI unpacks at once
                let mut singles = [0f32; ALP_VECTOR_SIZE];
                let mut encoded = vec![0; ALP_VECTOR_BYTES];
                for vector in alp_vectors(&segment, count, 4, "ALP").unwrap() {
                    let (rows, vector) = vector.unwrap();
                    decode_alp_vector_runs(vector, rows, &mut singles[..rows], &mut encoded, false).unwrap();
                    one_by_one.extend(singles[..rows].iter().flat_map(|value| value.to_le_bytes()));
                }
            }
            assert_eq!(scanned, floats, "{} floats", values.len());
            assert_eq!(one_by_one, floats, "{} floats one by one", values.len());
        }
    }

    /// A sequence of each width is the 128-bit `frame + delta * row` cut to the width, wrapping, as the scan of a
    /// CONSTANT_DELTA group pushes it value by value; a delta of 0 is a constant.
    #[test]
    fn filled_sequences_are_the_values_cut_to_their_width() {
        for width in [1usize, 2, 4, 8] {
            for (first, delta) in [
                (0u128, 0u128),
                (5, 3),
                (u128::MAX - 2, 1),
                (100, u128::MAX),
                (7, 1 << 40),
            ] {
                let rows = 300;
                let mut filled = vec![0u8; rows * width];
                fill_sequence(&mut filled, width, first as u64, delta as u64);
                let expected: Vec<u8> = (0..rows)
                    .flat_map(|row| delta.wrapping_mul(row as u128).wrapping_add(first).to_le_bytes()[..width].to_vec())
                    .collect();
                assert_eq!(filled, expected, "width {width}, {first} + {delta} * row");
            }
        }
    }

    /// Runs of DELTA_FOR values unpack as the values read one bit at a time and added up: at every width, to 4 and 8
    /// bytes, with frames on both sides of the small ones added before the sum (2^25 either way).
    #[test]
    fn delta_runs_add_up_as_the_values_one_by_one() {
        // ARM, and x86-64 with VBMI: elsewhere there are no direct runs
        #[cfg(target_arch = "x86_64")]
        if !has_avx512_vbmi() {
            return;
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        return;
        let runs = 5;
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let frames = [
            0i64,
            1,
            -1,
            81,
            -81,
            (1 << 25) - 1,
            -(1 << 25) + 1,
            1 << 25,
            -(1 << 25),
            i64::MIN,
            1 << 40,
        ];
        for width in 0..=MAX_LANE_WIDTH {
            let mut packed: Vec<u8> = (0..runs * ALGORITHM_GROUP_SIZE * width / 8)
                .map(|_| next() as u8)
                .collect();
            packed.extend([0; LANE_PADDING]);
            let bit = |i: usize| u64::from(packed[i / 8] >> (i % 8) & 1);
            let values: Vec<u64> = (0..runs * ALGORITHM_GROUP_SIZE)
                .map(|value| (0..width).map(|b| bit(value * width + b) << b).sum())
                .collect();
            for frame in frames {
                for size in [4usize, 8] {
                    let carry = next();
                    let mut out = vec![0u8; runs * ALGORITHM_GROUP_SIZE * size];
                    let last = unpack_runs(&packed, width, frame as u64, Some(carry), size, &mut out);
                    let mut sum = carry;
                    let mut expected = Vec::new();
                    for &value in &values {
                        sum = sum.wrapping_add(value).wrapping_add(frame as u64);
                        expected.extend_from_slice(&sum.to_le_bytes()[..size]);
                    }
                    assert_eq!(out, expected, "width {width}, frame {frame}, size {size}");
                    assert_eq!(last, sum, "width {width}, frame {frame}, size {size}");
                }
            }
        }
    }

    #[test]
    fn rows_of_runs_read_in_pieces_are_those_of_the_segment() {
        let runs: Vec<u16> = (0..400).map(|run| [1, 5, 1, 0, 300, 2][run % 6]).collect();
        let count: usize = runs.iter().map(|&run| usize::from(run)).sum();
        for width in [1usize, 2, 4, 8, 16] {
            // some bytes of another segment before it
            let mut block = vec![9; 24];
            block.extend((8 + runs.len() * width).to_le_bytes());
            for run in 0..runs.len() {
                block.extend((0..width).map(|byte| (run * 31 + byte) as u8));
            }
            runs.iter().for_each(|run| block.extend(run.to_le_bytes()));
            let mut whole = Vec::new();
            scan_rle(&block[24..], count, width, &mut whole).unwrap();
            let mut segment = RleSegment::open(std::sync::Arc::new(block), 24, count, width).unwrap();
            for start in (0..count).step_by(777) {
                let rows = start..(start + 777).min(count);
                let mut out = vec![0; rows.len() * width];
                segment.scan(rows.clone(), &mut out).unwrap();
                assert_eq!(out, whole[rows.start * width..rows.end * width]);
                // some of those again, given as offsets
                let picked: Vec<u32> = (0..rows.len() as u32).filter(|row| row % 5 != 2).collect();
                let mut out = vec![0; picked.len() * width];
                segment.select(&picked, start as u32, &mut out).unwrap();
                let expected: Vec<u8> = picked
                    .iter()
                    .flat_map(|&row| whole[(start + row as usize) * width..][..width].to_vec())
                    .collect();
                assert_eq!(out, expected);
            }
            assert!(segment.scan(count..count + 1, &mut vec![0; width]).is_err());
        }
    }

    #[test]
    fn rows_gathered_together_are_those_one_by_one() {
        let values: [u64; METADATA_GROUP_SIZE] = std::array::from_fn(|row| row as u64 * 3 + 1);
        let base = 5 * METADATA_GROUP_SIZE as u32;
        // every row, all but one of some, every other, the rows of an end, and few
        let skips: [&dyn Fn(u32) -> bool; 6] = [
            &|_| false,
            &|row| row % 50 == 49,
            &|row| row % 9 == 0,
            &|row| row % 2 == 0,
            &|row| row < 2037,
            &|row| row % 100 != 3,
        ];
        for skip in skips {
            let rows: Vec<u32> = (0..METADATA_GROUP_SIZE as u32)
                .filter(|&row| !skip(row))
                .map(|row| base + row)
                .collect();
            let mut out = vec![0; rows.len()];
            gather_rows(&values, &rows, base.wrapping_neg(), &mut out);
            let expected: Vec<u64> = rows.iter().map(|&row| values[(row - base) as usize]).collect();
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn groups_unpack_as_bits_read_one_by_one() {
        // bytes that aren't a pattern of any width, and counts that end inside a group and on one
        let data: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        for width in 0..=MAX_GROUP_WIDTH {
            for count in [0, 1, 31, 32, 33, 100] {
                let packed = &data[..packed_size(count, width)];
                let mut unpacked = Vec::new();
                unpack_groups(packed, count, width, |group| unpacked.extend_from_slice(group));
                let expected: Vec<u64> = (0..count).map(|i| read_bits(packed, i * width, width) as u64).collect();
                assert_eq!(unpacked, expected, "{count} values of {width} bits");
                if width <= MAX_LANE_WIDTH {
                    let mut lanes = Vec::new();
                    unpack_groups_u32(packed, count, width, |group| {
                        lanes.extend(group.iter().map(|&value| u64::from(value)));
                    });
                    assert_eq!(lanes, expected, "{count} values of {width} bits in lanes");
                }
            }
        }
    }

    /// Each copy of the unpacking loops the processor runs, not only the one the dispatch picks, unpacks as the plain
    /// one.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn unpacking_copies_agree() {
        type Groups = Vec<u64>;
        type Selected = Vec<(usize, Vec<u64>, Vec<u32>)>;
        let data: Vec<u8> = (0..8192u32).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
        let run = |copy: &str, packed: &[u8], count: usize, width: usize, rows: &[u32]| -> (Groups, Groups, Selected) {
            let (mut wide, mut lanes, mut selected) = (Vec::new(), Vec::new(), Vec::new());
            let wide_each = |group: &[u64]| wide.extend_from_slice(group);
            let lanes_each = |group: &[u32]| lanes.extend(group.iter().map(|&value| u64::from(value)));
            let select_each = |start: usize, values: &[u64; ALGORITHM_GROUP_SIZE], kept: &[u32]| {
                selected.push((start, values.to_vec(), kept.to_vec()))
            };
            let narrow = width <= MAX_LANE_WIDTH;
            match copy {
                "any" => {
                    unpack_groups_any(packed, count, width, wide_each);
                    if narrow {
                        unpack_groups_u32_any(packed, count, width, lanes_each);
                    }
                    select_groups_any(packed, width, rows, 0, select_each);
                }
                // SAFETY: `copies` has "v3" only where the processor has x86-64-v3.
                "v3" => unsafe {
                    unpack_groups_v3(packed, count, width, wide_each);
                    if narrow {
                        unpack_groups_u32_v3(packed, count, width, lanes_each);
                    }
                    select_groups_v3(packed, width, rows, 0, select_each);
                },
                // SAFETY: `copies` has "vbmi" only where the processor has the features of `has_avx512_vbmi`.
                _ => unsafe {
                    unpack_groups_vbmi(packed, count, width, wide_each);
                    if narrow {
                        unpack_groups_u32_vbmi(packed, count, width, lanes_each);
                    }
                    select_groups_vbmi(packed, width, rows, 0, select_each);
                },
            }
            (wide, lanes, selected)
        };
        let mut copies = Vec::new();
        if has_x86_64_v3() {
            copies.push("v3");
        }
        if has_avx512_vbmi() {
            copies.push("vbmi");
        }
        for width in 0..=MAX_GROUP_WIDTH {
            for count in [1, 31, 32, 33, 100, 1000] {
                let packed = &data[..packed_size(count, width)];
                // every row, and a sparse few
                let every: Vec<u32> = (0..count as u32).collect();
                let few: Vec<u32> = (0..count as u32).step_by(37).collect();
                for rows in [&every, &few] {
                    let expected = run("any", packed, count, width, rows);
                    for &copy in &copies {
                        assert!(
                            run(copy, packed, count, width, rows) == expected,
                            "{copy}: {count} values of {width} bits"
                        );
                    }
                }
            }
        }
    }

    /// Whole runs unpacked where they go, the rest after them, and rows selected from them are the values one by one.
    #[test]
    fn values_unpack_in_place() {
        let data: Vec<u8> = (0..METADATA_GROUP_SIZE * 8 + 64)
            .map(|i| (i * 167 + i / 7) as u8)
            .collect();
        for packed_width in 0..=32 {
            for rows in [0, 1, 31, 32, 33, 100, 2016, METADATA_GROUP_SIZE] {
                // with and without bytes past the last run
                for padding in [0, 40] {
                    let packed = &data[..packed_size(rows, packed_width) + padding];
                    for (frame, width) in [(0, 4), (77, 4), (u64::MAX - 5, 8), (1 << 40, 8), (3, 2)] {
                        let bytes_of = |values: &[u64]| -> Vec<u8> {
                            values.iter().flat_map(|v| v.to_le_bytes()[..width].to_vec()).collect()
                        };
                        let raw = |i| read_bits(packed, i * packed_width, packed_width) as u64;
                        let plain: Vec<u64> = (0..rows).map(|i| raw(i).wrapping_add(frame)).collect();
                        let mut sum = 99u64;
                        let sums: Vec<u64> = plain
                            .iter()
                            .map(|&value| {
                                sum = sum.wrapping_add(value);
                                sum
                            })
                            .collect();
                        for (delta, expected) in [(false, &plain), (true, &sums)] {
                            let what = format!("{rows} rows, {packed_width} bits to {width} bytes, delta {delta}");
                            let mut out = Vec::new();
                            unpack_narrow(packed, rows, packed_width, frame, delta, 99, width, &mut out);
                            assert_eq!(out, bytes_of(expected), "{what}");
                            let mut target = vec![0; rows * width];
                            let sink = &mut SliceSink::new(&mut target);
                            unpack_narrow(packed, rows, packed_width, frame, delta, 99, width, sink);
                            assert_eq!(target, bytes_of(expected), "{what}, in a slice");
                        }
                        for step in [1, 2, 5, 40] {
                            for start in [0, 3, 64] {
                                let selected: Vec<usize> = (start..rows).step_by(step).collect();
                                let expected: Vec<u64> = selected.iter().map(|&row| plain[row]).collect();
                                // rows from 1000 on, which `delta` takes back
                                let selected: Vec<u32> = selected.iter().map(|&row| row as u32 + 1000).collect();
                                let delta = 0u32.wrapping_sub(1000);
                                let mut out = vec![0; selected.len() * width];
                                select_narrow(packed, packed_width, frame, &selected, delta, width, &mut out);
                                assert_eq!(out, bytes_of(&expected), "{rows} rows from {start} by {step}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn strings_decode_as_one_stream() {
        let mut decoder = FsstDecoder {
            symbols: [[0; 8]; 255],
            lengths: [0; 255],
            size: 0,
        };
        for code in 0..200usize {
            decoder.symbols[code] = std::array::from_fn(|i| (code + i * 31) as u8);
            decoder.lengths[code] = (code % 8 + 1) as u8;
        }
        // strings of codes and escaped bytes, empty ones among them
        let strings: Vec<Vec<u8>> = (0..50usize)
            .map(|n| {
                (0..n * 7 % 23)
                    .flat_map(|i| match (n + i) % 5 {
                        0 => vec![255, (n * i) as u8],
                        _ => vec![((n * 13 + i * 7) % 200) as u8],
                    })
                    .collect()
            })
            .collect();
        let mut end = 0;
        let ends: Vec<usize> = strings
            .iter()
            .map(|string| {
                end += string.len();
                end
            })
            .collect();
        let (mut one_by_one, mut stream) = (StringRows::default(), StringRows::default());
        one_by_one.push(b"before");
        stream.push(b"before");
        for string in &strings {
            one_by_one
                .push_with(|out| decoder.decompress_into(string, out))
                .unwrap();
        }
        let (mut decoded, mut offsets) = (Vec::new(), Vec::new());
        decoder
            .decompress_strings(
                &strings.concat(),
                ends.into_iter(),
                &mut decoded,
                &mut offsets,
                &mut stream,
            )
            .unwrap();
        assert_eq!(one_by_one.into_parts(), stream.into_parts());
        // a string may not end between an escape and its byte, nor may the stream
        let mut out = StringRows::default();
        assert!(
            decoder
                .decompress_strings(&[1, 255, 2], [2, 3].into_iter(), &mut decoded, &mut offsets, &mut out)
                .is_err()
        );
        assert!(
            decoder
                .decompress_strings(&[1, 255], [2].into_iter(), &mut decoded, &mut offsets, &mut out)
                .is_err()
        );
    }

    fn fsst_segment(dict_end: u32, width: u32, table_offset: u32) -> Vec<u8> {
        let mut segment = vec![0; 256];
        for (i, value) in [0, dict_end, width, table_offset].iter().enumerate() {
            segment[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        segment
    }

    #[test]
    fn fsst_layouts_must_add_up_exactly() {
        let error = |segment: &[u8]| {
            scan_fsst(segment, 32, &mut StringRows::default())
                .unwrap_err()
                .to_string()
        };
        // 32 lengths of 8 bits end at 48: a table anywhere else means the width is wrong
        for table_offset in [47, 49, 60] {
            assert_eq!(
                error(&fsst_segment(200, 8, table_offset)),
                "Data Corruption Error: Failed to read FSST string segment - bitpacking width did not match the \
                 stored layout. Database file appears to be corrupted."
            );
        }
        assert!(error(&fsst_segment(200, 33, 48)).contains("bitpacking width was invalid"));
        assert!(error(&fsst_segment(47, 8, 48)).contains("dictionary was out of range"));
    }

    fn dictionary_segment(dict_size: u32, dict_end: u32, index_offset: u32, index_count: u32, width: u32) -> Vec<u8> {
        let mut segment = vec![0; 256];
        for (i, value) in [dict_size, dict_end, index_offset, index_count, width]
            .iter()
            .enumerate()
        {
            segment[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        segment
    }

    #[test]
    fn dictionary_layouts_must_add_up_exactly() {
        let scan = |segment: Vec<u8>| scan_dictionary(&segment, 32, &mut StringRows::default());
        // two entries take one bit, and 32 selections of one bit take 4 bytes
        assert!(scan(dictionary_segment(0, 100, 24, 2, 1)).is_ok());
        assert!(scan(dictionary_segment(0, 100, 24, 2, 2)).is_err(), "too wide");
        assert!(
            scan(dictionary_segment(0, 100, 28, 2, 1)).is_err(),
            "selections too long"
        );
        assert!(
            scan(dictionary_segment(0, 28, 24, 2, 1)).is_err(),
            "table past the dictionary"
        );
        assert!(
            scan(dictionary_segment(90, 100, 24, 2, 1)).is_err(),
            "dictionary over the table"
        );
    }

    /// A DICT_FSST segment read a range at a time puts each entry a range uses into the entries once, and each kept
    /// row's place in them into the selection, over ranges that follow each other on the same entries: with all rows,
    /// most of them and few of them, of strings that are mostly distinct, of a few values, and NULLs, with and
    /// without FSST.
    #[test]
    fn dict_fsst_ranges_point_each_row_at_its_string() {
        let distinct: Vec<Vec<u8>> = (0..5000)
            .map(|i| format!("comment {i} of {}", i * 7919 % 997).into_bytes())
            .collect();
        let few: Vec<Vec<u8>> = (0..5000)
            .map(|i| format!("TYPE {}", i * 31 % 13).into_bytes())
            .collect();
        for (strings, fsst_limit) in [(&distinct, 1 << 20), (&few, 1 << 20), (&distinct, 1), (&few, 1)] {
            let valid: Vec<bool> = (0..strings.len()).map(|i| i % 11 != 3).collect();
            let rows: Vec<&[u8]> = strings
                .iter()
                .zip(&valid)
                .map(|(s, &v)| if v { &s[..] } else { &[][..] })
                .collect();
            let mut first = 0;
            for (segment, count) in crate::storage::dict_fsst_compress::compress(&rows, &valid, 262_144, fsst_limit) {
                let (dictionary, indices) = decode_dict_fsst(&segment, count).unwrap();
                let mut reader = DictFsstSegment::open(std::sync::Arc::new(segment), 0, count).unwrap();
                for keep_every in [None, Some(2), Some(17)] {
                    let mut entries = StringRows::default();
                    entries.push_empty(1);
                    let (mut selection, mut wanted) = (Vec::new(), Vec::new());
                    let mut start = 0;
                    while start < count {
                        let range = start..(start + 2048).min(count);
                        let keep: Option<Vec<u32>> =
                            keep_every.map(|every| (0..range.len() as u32).filter(|i| i % every == 1).collect());
                        if keep.as_ref().is_some_and(|keep| keep.is_empty()) {
                            start = range.end;
                            continue;
                        }
                        reader
                            .rows_onto(range.clone(), keep.as_deref(), &mut entries, &mut selection)
                            .unwrap();
                        match &keep {
                            Some(keep) => wanted.extend(keep.iter().map(|&i| range.start + i as usize)),
                            None => wanted.extend(range.clone()),
                        }
                        start = range.end;
                    }
                    assert_eq!(selection.len(), wanted.len());
                    let mut used = vec![false; entries.len()];
                    for (&place, &row) in selection.iter().zip(&wanted) {
                        assert_eq!(
                            entries.get(place as usize),
                            dictionary.get(indices[row] as usize),
                            "row {}",
                            first + row
                        );
                        assert_eq!(valid[first + row], indices[row] != 0);
                        assert_eq!(place == 0, indices[row] == 0);
                        used[place as usize] = true;
                    }
                    // every entry decoded is used: none twice in a range
                    assert!(used[1..].iter().all(|&used| used), "{keep_every:?}");
                }
                first += count;
            }
            assert_eq!(first, strings.len());
        }
    }

    /// A segment whose lengths add up to more than its dictionary holds is refused by every reader, also one of rows
    /// whose own strings are within it.
    #[test]
    fn dict_fsst_lengths_must_fit_the_dictionary() {
        let strings: Vec<Vec<u8>> = (0..3000).map(|i| format!("comment {i}").into_bytes()).collect();
        let rows: Vec<&[u8]> = strings.iter().map(|s| &s[..]).collect();
        let valid = vec![true; rows.len()];
        for fsst_limit in [1 << 20, 1] {
            let (mut segment, count) =
                crate::storage::dict_fsst_compress::compress(&rows, &valid, 262_144, fsst_limit).swap_remove(0);
            assert!(DictFsstSegment::open(std::sync::Arc::new(segment.clone()), 0, count).is_ok());
            // a dictionary one byte shorter, with what follows it where it was
            let size = u32::from_le_bytes(segment[..4].try_into().unwrap());
            assert_eq!(align(size as usize - 1, 8), align(size as usize, 8), "the layout moves");
            segment[..4].copy_from_slice(&(size - 1).to_le_bytes());
            let message = "string lengths exceed the dictionary size";
            let refused = |result: Result<()>| assert!(result.unwrap_err().to_string().contains(message));
            refused(decode_dict_fsst(&segment, count).map(|_| ()));
            let mut entries = StringRows::default();
            entries.push_empty(1);
            refused(decode_dict_fsst_onto(&segment, count, &mut entries).map(|_| ()));
            // only the first row
            refused(decode_dict_fsst_rows_onto(
                &segment,
                count,
                &[0],
                &mut entries,
                &mut Vec::new(),
            ));
            refused(DictFsstSegment::open(std::sync::Arc::new(segment), 0, count).map(|_| ()));
        }
    }

    #[test]
    fn a_stream_of_bits_crosses_bytes() {
        assert_eq!(read_bits(&[0b1010_0000, 0b0000_0101], 5, 6), 0b101101);
        assert_eq!(read_bits(&[0xFF; 17], 3, 128), u128::MAX);
    }

    #[test]
    fn fsst_decodes_symbols_and_escapes() {
        let mut table = vec![0; 17];
        table[..8].copy_from_slice(&(20190218u64 << 32).to_le_bytes());
        // lengths 1, 2 and 1 again: the histogram has lengths 2..8 first and 1 last
        table[9] = 1;
        table[10] = 1;
        table.extend_from_slice(b"abc");
        let decoder = fsst_import(&table).unwrap().unwrap();
        assert_eq!(decoder.size, 20);
        assert_eq!(decoder.decompress(&[0, 1, 255, b'z']).unwrap(), b"abcz");
        assert!(decoder.decompress(&[255]).is_err());
    }

    /// The words of an RLE segment lead each row to the value the scan gives it.
    #[test]
    fn rle_runs_say_which_run_a_row_is_in() {
        let lengths: [fn(usize) -> u16; 4] = [|_| 1, |i| (i * 7919 % 50) as u16 + 1, |i| 32 << (i % 3), |_| 65535];
        for length in lengths {
            let counts: Vec<u16> = (0..700).map(length).collect();
            let rows: usize = counts.iter().map(|&c| usize::from(c)).sum();
            let mut segment = (8 + 700 * 4u64).to_le_bytes().to_vec();
            segment.extend((0..700i32).flat_map(|i| (i * 31 - 900).to_le_bytes()));
            segment.extend(counts.iter().flat_map(|c| c.to_le_bytes()));
            let mut scanned = Vec::new();
            scan_rle(&segment, rows, 4, &mut scanned).unwrap();
            let (values, words) = rle_runs(&segment, rows, 4).unwrap().unwrap();
            assert_eq!((values.clone(), words.len()), (8..8 + 700 * 4, rows.div_ceil(32)));
            let values = segment[values].as_chunks::<4>().0;
            for (row, value) in scanned.as_chunks::<4>().0.iter().enumerate() {
                let word = words[row / 32] as u64;
                let starts = (word as u32) << (31 - row % 32);
                let run = (word >> 32) as usize + starts.count_ones() as usize - 1;
                assert_eq!(values[run], *value, "row {row}");
            }
            // as the scan, it ignores runs after the last row
            let past = counts[699] > 1;
            assert_eq!(rle_runs(&segment, rows - 1, 4).is_err(), past, "a run past the rows");
            assert!(rle_runs(&segment, rows + 1, 4).is_err(), "rows past the runs");
        }
        let empty = [&12u64.to_le_bytes()[..], &[0; 4], &[0; 2]].concat();
        assert!(rle_runs(&empty, 1, 4).unwrap().is_none(), "a run of no rows");
    }

    #[test]
    fn rle_runs_must_cover_the_rows_exactly() {
        let mut segment = 12u64.to_le_bytes().to_vec();
        segment.extend_from_slice(&5i32.to_le_bytes());
        segment.extend_from_slice(&3u16.to_le_bytes());
        let mut out = Vec::new();
        scan_rle(&segment, 3, 4, &mut out).unwrap();
        assert_eq!(out, [5, 0, 0, 0].repeat(3));
        assert!(
            scan_rle(&segment, 2, 4, &mut Vec::new()).is_err(),
            "a run past the rows"
        );
        assert!(scan_rle(&segment, 4, 4, &mut Vec::new()).is_err(), "rows past the runs");
    }
}
