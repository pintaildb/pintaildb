//! Rows in the order of their sort keys. The rows stay in the chunks they came in: what is sorted is an entry per row,
//! its key next to where it is, and the rows are gathered from the chunks when they are asked for.

use super::{KeyColumn, OrderModifiers, OrderType, encode_double, encode_float};
use crate::column_data::ColumnDataCollection;
use crate::types::{LogicalType, PhysicalType, StringT};
use crate::vector::{ChunkRows, DataChunk, Vector};
use crate::{Result, STANDARD_VECTOR_SIZE};
use rayon::prelude::*;
use std::ops::Range;

/// The bits of an entry that say where its row is: as [`ChunkRows::id`] gives them.
const ID_BITS: u32 = 32;
/// The bytes of a key that fit in an entry of one word, and of two.
const ONE_WORD_KEY: usize = 12;
const TWO_WORD_KEY: usize = 28;

/// The keys of the rows of a chunk, one after another, and where each ends.
type ChunkKeys = (Vec<u8>, Vec<usize>);

/// Rows sorted by some of their columns. Rows with equal keys keep the order they came in.
#[derive(Debug)]
pub struct SortedRows {
    rows: ChunkRows,
    /// the rows in order
    order: Vec<u32>,
}

impl SortedRows {
    /// Sorts the rows of `input` by `orders`, on the threads of the pool this runs on if `parallel`.
    pub fn new(
        input: Vec<DataChunk>,
        types: &[LogicalType],
        orders: &[(usize, OrderModifiers)],
        parallel: bool,
    ) -> Result<Self> {
        let rows = ChunkRows::new(input, types, parallel);
        let order = match fixed_key_width(types, orders).filter(|&width| width <= ONE_WORD_KEY) {
            Some(_) => fixed_order(&rows, orders, parallel)?,
            None => encoded_order(&rows, orders, parallel)?,
        };
        Ok(Self { rows, order })
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// The rows at `range` of the order, in chunks that are full but for the last.
    pub fn gather(&self, range: Range<usize>) -> Vec<DataChunk> {
        self.rows.gather(&self.order[range])
    }

    /// Where the rows at `range` of the order came in: the chunk of the input, and the row in it.
    pub fn positions(&self, range: Range<usize>) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.order[range].iter().map(|&id| ChunkRows::position(id))
    }

    /// The bytes that sorting takes for each row besides the row itself. None if that depends on its key, which then
    /// is held whole, next to [`Self::KEYED_ROW_BYTES`].
    pub fn fixed_row_bytes(types: &[LogicalType], orders: &[(usize, OrderModifiers)]) -> Option<usize> {
        fixed_key_width(types, orders)
            .filter(|&width| width <= ONE_WORD_KEY)
            .map(|_| size_of::<u128>() + size_of::<u32>())
    }

    /// The bytes that sorting takes for a row besides the row and its key: its entry, where the key ends, and its place
    /// in the order.
    pub const KEYED_ROW_BYTES: usize = size_of::<(u128, u128)>() + size_of::<usize>() + size_of::<u32>();

    /// All rows, gathered on the threads of the pool this runs on if `parallel`.
    pub fn into_collection(self, types: &[LogicalType], parallel: bool) -> ColumnDataCollection {
        /// what a thread gathers at a time
        const ROWS: usize = 32 * STANDARD_VECTOR_SIZE;
        let gathered: Vec<Vec<DataChunk>> = if parallel {
            self.order.par_chunks(ROWS).map(|ids| self.rows.gather(ids)).collect()
        } else {
            self.order.chunks(ROWS).map(|ids| self.rows.gather(ids)).collect()
        };
        let mut output = ColumnDataCollection::new(types.to_vec());
        for chunk in gathered.iter().flatten() {
            output.append_shared(chunk);
        }
        output
    }
}

/// The bytes of a key of these columns, where every key has as many.
fn fixed_key_width(types: &[LogicalType], orders: &[(usize, OrderModifiers)]) -> Option<usize> {
    orders
        .iter()
        .map(|&(column, _)| KeyColumn::width_of(&types[column]).map(|width| width + 1))
        .sum()
}

/// About how long the keys of the `count` rows of `column`, which is flat, are together.
fn key_bytes(column: &Vector, count: usize) -> usize {
    let ty = column.logical_type();
    match (KeyColumn::width_of(ty), ty.physical_type()) {
        (Some(width), _) => count * (width + 1),
        // a byte for NULL or not, and one for the end
        (None, PhysicalType::Varchar) => {
            let lengths = column.data::<StringT>().iter().take(count).map(|text| text.len() + 2);
            lengths.sum()
        }
        (None, _) => count * 16,
    }
}

fn key_columns(chunk: &DataChunk, orders: &[(usize, OrderModifiers)]) -> Result<Vec<(KeyColumn, bool)>> {
    orders
        .iter()
        .map(|&(column, modifiers)| {
            let keys = KeyColumn::new(chunk.column(column), chunk.len(), modifiers)?;
            Ok((keys, modifiers.order == OrderType::Descending))
        })
        .collect()
}

/// Runs `fill` on each chunk with its entries of `entries`, which has one for each row.
fn fill_entries<T: Send>(
    rows: &ChunkRows,
    entries: &mut [T],
    parallel: bool,
    fill: impl Fn(usize, &DataChunk, &mut [T]) -> Result<()> + Sync,
) -> Result<()> {
    let mut rest = entries;
    let mut parts = Vec::with_capacity(rows.chunks().len());
    for (index, chunk) in rows.chunks().iter().enumerate() {
        let (part, after) = rest.split_at_mut(chunk.len());
        parts.push((index, chunk, part));
        rest = after;
    }
    let fill = |(index, chunk, part): (usize, &DataChunk, &mut [T])| fill(index, chunk, part);
    if parallel {
        parts.into_par_iter().try_for_each(fill)
    } else {
        parts.into_iter().try_for_each(fill)
    }
}

fn sorted<T: Ord + Copy + Send + Sync>(mut entries: Vec<T>, parallel: bool, id: impl Fn(T) -> u32 + Sync) -> Vec<u32> {
    if parallel {
        entries.par_sort_unstable();
        entries.par_iter().map(|&entry| id(entry)).collect()
    } else {
        entries.sort_unstable();
        entries.into_iter().map(id).collect()
    }
}

/// The order of rows whose keys have the same few bytes each: an entry is the key and the row, as one number.
fn fixed_order(rows: &ChunkRows, orders: &[(usize, OrderModifiers)], parallel: bool) -> Result<Vec<u32>> {
    if let Some(order) = packed_order(rows, orders, parallel)? {
        return Ok(order);
    }
    let mut entries = vec![0u128; rows.len()];
    fill_entries(rows, &mut entries, parallel, |index, chunk, entries| {
        for (column, flip) in key_columns(chunk, orders)? {
            column.push_fixed(flip, entries);
        }
        for (row, entry) in entries.iter_mut().enumerate() {
            *entry = *entry << ID_BITS | u128::from(ChunkRows::id(index, row));
        }
        Ok(())
    })?;
    Ok(sorted(entries, parallel, |entry| entry as u32))
}

/// The values of one key column, as [`KeyColumn::for_each_bits`] gives them: the least and the most, and whether any
/// is NULL. (`min > max` where none is valid.)
#[derive(Clone, Copy)]
struct Span {
    min: u64,
    max: u64,
    nulls: bool,
}

impl Span {
    const NONE: Self = Self {
        min: u64::MAX,
        max: 0,
        nulls: false,
    };

    fn with(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
            nulls: self.nulls || other.nulls,
        }
    }
}

/// How a column's values are written into an entry of [`packed_order`]: `bits` bits, a valid value as itself less
/// `min` plus `above`, a NULL as `null`.
#[derive(Clone, Copy)]
struct Packing {
    bits: u32,
    min: u64,
    above: u64,
    null: u64,
}

impl Packing {
    /// Codes for a column of `span` whose NULLs come first or last, with no code between two values left unused at
    /// either end; `None` where they take more than 64 bits.
    fn of(span: Span, nulls_first: bool) -> Option<Self> {
        let values = if span.min <= span.max {
            u128::from(span.max - span.min) + 1
        } else {
            0
        };
        let codes = values + u128::from(span.nulls);
        let bits = 128 - (codes.max(1) - 1).leading_zeros();
        if bits > u64::BITS {
            return None;
        }
        let first = span.nulls && nulls_first;
        let null = if first { 0 } else { values as u64 };
        Some(Self {
            bits,
            min: span.min,
            above: u64::from(first),
            null,
        })
    }

    #[inline(always)]
    fn code(&self, bits: Option<u64>) -> u64 {
        match bits {
            Some(bits) => bits - self.min + self.above,
            None => self.null,
        }
    }
}

/// [`fixed_order`] with an entry of 64 bits where the keys and the rows fit: each column takes as many bits as the
/// values it holds span, not its type's width and a byte for NULL, and the row as many as the last one's place.
/// Sorting half the bytes takes about half the time. `None` where they do not fit.
fn packed_order(rows: &ChunkRows, orders: &[(usize, OrderModifiers)], parallel: bool) -> Result<Option<Vec<u32>>> {
    let Some(last) = rows.chunks().len().checked_sub(1) else {
        return Ok(Some(Vec::new()));
    };
    let spans_of = |chunk: &DataChunk| -> Result<Vec<Span>> {
        let spans = key_columns(chunk, orders)?.into_iter().map(|(column, flip)| {
            let mut span = Span::NONE;
            column.for_each_bits(flip, chunk.len(), |_, bits| match bits {
                Some(bits) => {
                    span.min = span.min.min(bits);
                    span.max = span.max.max(bits);
                }
                None => span.nulls = true,
            });
            span
        });
        Ok(spans.collect())
    };
    let chunk_spans: Vec<Vec<Span>> = if parallel {
        rows.chunks().par_iter().map(spans_of).collect::<Result<_>>()?
    } else {
        rows.chunks().iter().map(spans_of).collect::<Result<_>>()?
    };
    let mut packings = Vec::with_capacity(orders.len());
    for (column, &(_, modifiers)) in orders.iter().enumerate() {
        let span = chunk_spans
            .iter()
            .fold(Span::NONE, |span, spans| span.with(spans[column]));
        let Some(packing) = Packing::of(span, modifiers.nulls == super::NullOrder::NullsFirst) else {
            return Ok(None);
        };
        packings.push(packing);
    }
    let last_id = ChunkRows::id(last, rows.chunks()[last].len().saturating_sub(1));
    let id_bits = u32::BITS - last_id.leading_zeros();
    let high = packings.iter().map(|packing| packing.bits).sum::<u32>() + id_bits;
    if high > u64::BITS {
        return Ok(None);
    }
    let mut entries = vec![0u64; rows.len()];
    fill_entries(rows, &mut entries, parallel, |index, chunk, entries| {
        for ((column, flip), packing) in key_columns(chunk, orders)?.iter().zip(&packings) {
            column.for_each_bits(*flip, chunk.len(), |row, bits| {
                let entry = &mut entries[row];
                *entry = entry.checked_shl(packing.bits).unwrap_or(0) | packing.code(bits);
            });
        }
        for (row, entry) in entries.iter_mut().enumerate() {
            *entry = entry.checked_shl(id_bits).unwrap_or(0) | u64::from(ChunkRows::id(index, row));
        }
        Ok(())
    })?;
    // the entries are in the order of their rows, so a stable sort of the keys' bits alone puts ties in that order
    if parallel {
        radix_sort_parallel(&mut entries, id_bits, high);
    } else {
        radix_sort(&mut entries, &mut vec![0; rows.len()], id_bits, high);
    }
    let mask = u64::MAX.checked_shr(u64::BITS - id_bits).unwrap_or(0);
    let id = |entry: &u64| (entry & mask) as u32;
    Ok(Some(if parallel {
        entries.par_iter().map(id).collect()
    } else {
        entries.iter().map(id).collect()
    }))
}

/// The bits of a digit of [`radix_sort`].
const DIGIT_BITS: u32 = 8;
const DIGITS: usize = 1 << DIGIT_BITS;
/// The fewest entries [`radix_sort`] sorts by digits; fewer, a comparison sort is quicker.
const RADIX_ROWS: usize = 256;

/// Sorts `entries`, whose bits below `low` are in increasing order and whose bits from `high` up are zero, by their
/// bits from `low` up: least significant digit first, one pass over them for each digit that is not the same in all
/// (all the digits counted in one read). `scratch` is as long and is overwritten.
fn radix_sort(entries: &mut [u64], scratch: &mut [u64], low: u32, high: u32) {
    let n = entries.len();
    if n < RADIX_ROWS {
        // the bits below `low` decide ties as the stable sort would leave them
        entries.sort_unstable();
        return;
    }
    let passes = high.saturating_sub(low).div_ceil(DIGIT_BITS) as usize;
    let shift = |pass: usize| low + DIGIT_BITS * pass as u32;
    let mut counts = vec![[0usize; DIGITS]; passes];
    for &entry in entries.iter() {
        for (pass, counts) in counts.iter_mut().enumerate() {
            counts[(entry >> shift(pass)) as usize % DIGITS] += 1;
        }
    }
    let (mut from, mut to) = (entries, scratch);
    let mut moved = false;
    for (pass, counts) in counts.iter().enumerate() {
        if counts.contains(&n) {
            continue;
        }
        let mut at = starts(counts);
        let shift = shift(pass);
        for &entry in from.iter() {
            let digit = (entry >> shift) as usize % DIGITS;
            to[at[digit]] = entry;
            at[digit] += 1;
        }
        std::mem::swap(&mut from, &mut to);
        moved = !moved;
    }
    if moved {
        // the entries are in `scratch`
        to.copy_from_slice(from);
    }
}

/// [`radix_sort`] on the threads of the pool this runs on: the entries are put in buckets by their most significant
/// digit, each part of them on a thread, and each bucket is sorted by the rest on a thread.
fn radix_sort_parallel(entries: &mut [u64], low: u32, high: u32) {
    let n = entries.len();
    let top = high.saturating_sub(DIGIT_BITS).max(low);
    if n < 4 * RADIX_ROWS || top == low {
        return radix_sort(entries, &mut vec![0; n], low, high);
    }
    let digit = |entry: u64| (entry >> top) as usize % DIGITS;
    let mut scratch = vec![0u64; n];
    let part = n.div_ceil(4 * rayon::current_num_threads()).max(1 << 14);
    // each part's entries into its place in `scratch`, in the order of their top digit
    let counts: Vec<[usize; DIGITS]> = entries
        .par_chunks(part)
        .zip(scratch.par_chunks_mut(part))
        .map(|(from, to)| {
            let mut counts = [0usize; DIGITS];
            for &entry in from {
                counts[digit(entry)] += 1;
            }
            let mut at = starts(&counts);
            for &entry in from {
                let digit = digit(entry);
                to[at[digit]] = entry;
                at[digit] += 1;
            }
            counts
        })
        .collect();
    let mut sizes = [0usize; DIGITS];
    for counts in &counts {
        for (size, count) in sizes.iter_mut().zip(counts) {
            *size += count;
        }
    }
    // each bucket from the parts, in their order
    let starts: Vec<[usize; DIGITS]> = counts.iter().map(starts).collect();
    let parts: Vec<&[u64]> = scratch.chunks(part).collect();
    split_at_sizes(entries, &sizes)
        .into_par_iter()
        .enumerate()
        .for_each(|(digit, bucket)| {
            let mut at = 0;
            for ((part, starts), counts) in parts.iter().zip(&starts).zip(&counts) {
                let (start, count) = (starts[digit], counts[digit]);
                bucket[at..at + count].copy_from_slice(&part[start..start + count]);
                at += count;
            }
        });
    split_at_sizes(entries, &sizes)
        .into_par_iter()
        .zip(split_at_sizes(&mut scratch, &sizes))
        .for_each(|(bucket, scratch)| radix_sort(bucket, scratch, low, top));
}

/// Where the entries of each digit start, of a part with these `counts`.
fn starts(counts: &[usize; DIGITS]) -> [usize; DIGITS] {
    let mut starts = [0; DIGITS];
    let mut sum = 0;
    for (start, &count) in starts.iter_mut().zip(counts) {
        *start = sum;
        sum += count;
    }
    starts
}

/// `slice` in pieces of these sizes, one after another.
fn split_at_sizes<'a>(mut slice: &'a mut [u64], sizes: &[usize]) -> Vec<&'a mut [u64]> {
    let mut pieces = Vec::with_capacity(sizes.len());
    for &size in sizes {
        let (piece, rest) = std::mem::take(&mut slice).split_at_mut(size);
        pieces.push(piece);
        slice = rest;
    }
    pieces
}

/// The order of rows by keys of any length. The first bytes of each, zero-padded, are in its entry, which decides most
/// comparisons without reading the keys. (No key is the start of another, so the padding decides nothing.)
fn encoded_order(rows: &ChunkRows, orders: &[(usize, OrderModifiers)], parallel: bool) -> Result<Vec<u32>> {
    let encode = |chunk: &DataChunk| -> Result<ChunkKeys> {
        let columns = key_columns(chunk, orders)?;
        // about as long as they get: growing would leave each chunk up to twice that
        let mut keys = Vec::with_capacity(
            orders
                .iter()
                .map(|&(column, _)| key_bytes(chunk.column(column), chunk.len()))
                .sum(),
        );
        let mut ends = Vec::with_capacity(chunk.len());
        for row in 0..chunk.len() {
            for (column, flip) in &columns {
                column.encode(row, *flip, &mut keys);
            }
            ends.push(keys.len());
        }
        Ok((keys, ends))
    };
    let keys: Vec<ChunkKeys> = if parallel {
        rows.chunks().par_iter().map(encode).collect::<Result<_>>()?
    } else {
        rows.chunks().iter().map(encode).collect::<Result<_>>()?
    };
    let key = |chunk: usize, row: usize| {
        let (bytes, ends) = &keys[chunk];
        let start = if row == 0 { 0 } else { ends[row - 1] };
        &bytes[start..ends[row]]
    };
    let longest_of = |(_, ends): &ChunkKeys| {
        let mut start = 0;
        let lengths = ends.iter().map(|&end| end - std::mem::replace(&mut start, end));
        lengths.max().unwrap_or(0)
    };
    let longest = keys.iter().map(longest_of).max().unwrap_or(0);
    if longest <= ONE_WORD_KEY {
        let mut entries = vec![0u128; rows.len()];
        fill_entries(rows, &mut entries, parallel, |chunk, _, entries| {
            for (row, entry) in entries.iter_mut().enumerate() {
                let key = key(chunk, row);
                let mut bytes = [0; 16];
                bytes[..key.len()].copy_from_slice(key);
                *entry = u128::from_be_bytes(bytes) | u128::from(ChunkRows::id(chunk, row));
            }
            Ok(())
        })?;
        return Ok(sorted(entries, parallel, |entry| entry as u32));
    }
    let mut entries = vec![(0u128, 0u128); rows.len()];
    fill_entries(rows, &mut entries, parallel, |chunk, _, entries| {
        for (row, entry) in entries.iter_mut().enumerate() {
            let key = key(chunk, row);
            let mut bytes = [0; 32];
            let length = key.len().min(TWO_WORD_KEY);
            bytes[..length].copy_from_slice(&key[..length]);
            let (high, low) = bytes.split_at(16);
            let word = |bytes: &[u8]| u128::from_be_bytes(bytes.try_into().expect("16 bytes"));
            *entry = (word(high), word(low) | u128::from(ChunkRows::id(chunk, row)));
        }
        Ok(())
    })?;
    if longest <= TWO_WORD_KEY {
        return Ok(sorted(entries, parallel, |entry| entry.1 as u32));
    }
    // what the entries leave out of the key
    let rest = |id: u32| {
        let (chunk, row) = ChunkRows::position(id);
        key(chunk, row).get(TWO_WORD_KEY..).unwrap_or(&[])
    };
    let compare = |a: &(u128, u128), b: &(u128, u128)| {
        (a.0, a.1 >> ID_BITS)
            .cmp(&(b.0, b.1 >> ID_BITS))
            .then_with(|| rest(a.1 as u32).cmp(rest(b.1 as u32)))
            .then_with(|| (a.1 as u32).cmp(&(b.1 as u32)))
    };
    if parallel {
        entries.par_sort_unstable_by(compare);
        Ok(entries.par_iter().map(|entry| entry.1 as u32).collect())
    } else {
        entries.sort_unstable_by(compare);
        Ok(entries.into_iter().map(|entry| entry.1 as u32).collect())
    }
}

impl KeyColumn {
    /// The bytes [`Self::push_fixed`] writes of a value of this type after the one that says whether it is NULL.
    fn width_of(ty: &LogicalType) -> Option<usize> {
        if ty.id() == crate::types::LogicalTypeId::TimeTz {
            return None;
        }
        Some(match ty.physical_type() {
            PhysicalType::Bool | PhysicalType::Int8 | PhysicalType::UInt8 => 1,
            PhysicalType::Int16 | PhysicalType::UInt16 => 2,
            PhysicalType::Int32 | PhysicalType::UInt32 | PhysicalType::Float => 4,
            PhysicalType::Int64 | PhysicalType::UInt64 | PhysicalType::Double => 8,
            _ => return None,
        })
    }

    /// Calls `each` with each of the first `count` rows and its value's bits as [`Self::push_fixed`] writes them
    /// (flipped where `flip`), or `None` where it is NULL.
    #[inline(always)]
    fn for_each_bits(&self, flip: bool, count: usize, mut each: impl FnMut(usize, Option<u64>)) {
        let format = &self.format;
        macro_rules! each {
            ($t:ty, $bits:ty, $encode:expr) => {{
                let data = format.data::<$t>();
                let encode = $encode;
                let flipped: $bits = if flip { <$bits>::MAX } else { 0 };
                for row in 0..count {
                    let index = format.sel.get(row);
                    let bits = format
                        .validity
                        .is_valid(index)
                        .then(|| u64::from(encode(data[index]) ^ flipped));
                    each(row, bits);
                }
            }};
        }
        match self.physical {
            PhysicalType::Bool => each!(bool, u8, |v: bool| u8::from(v)),
            PhysicalType::Int8 => each!(i8, u8, |v: i8| v as u8 ^ (1 << 7)),
            PhysicalType::Int16 => each!(i16, u16, |v: i16| v as u16 ^ (1 << 15)),
            PhysicalType::Int32 => each!(i32, u32, |v: i32| v as u32 ^ (1 << 31)),
            PhysicalType::Int64 => each!(i64, u64, |v: i64| v as u64 ^ (1 << 63)),
            PhysicalType::UInt8 => each!(u8, u8, |v: u8| v),
            PhysicalType::UInt16 => each!(u16, u16, |v: u16| v),
            PhysicalType::UInt32 => each!(u32, u32, |v: u32| v),
            PhysicalType::UInt64 => each!(u64, u64, |v: u64| v),
            PhysicalType::Float => each!(f32, u32, encode_float),
            PhysicalType::Double => each!(f64, u64, encode_double),
            other => unreachable!("{other} has no fixed key"),
        }
    }

    /// `encode` of each row, put after what is in its entry. A NULL has bytes for a value too, all zero, so that the
    /// columns after it are at the same place in each entry.
    fn push_fixed(&self, flip: bool, entries: &mut [u128]) {
        let format = &self.format;
        macro_rules! push {
            ($t:ty, $bits:ty, $encode:expr) => {{
                let data = format.data::<$t>();
                let encode = $encode;
                let flipped: $bits = if flip { <$bits>::MAX } else { 0 };
                let valid = u128::from(self.valid_byte) << <$bits>::BITS;
                let null = u128::from(self.null_byte) << <$bits>::BITS;
                for (row, entry) in entries.iter_mut().enumerate() {
                    let index = format.sel.get(row);
                    let bits: $bits = encode(data[index]);
                    let key = if format.validity.is_valid(index) {
                        valid | u128::from(bits ^ flipped)
                    } else {
                        null
                    };
                    *entry = *entry << (<$bits>::BITS + 8) | key;
                }
            }};
        }
        match self.physical {
            PhysicalType::Bool => push!(bool, u8, |v: bool| u8::from(v)),
            PhysicalType::Int8 => push!(i8, u8, |v: i8| v as u8 ^ (1 << 7)),
            PhysicalType::Int16 => push!(i16, u16, |v: i16| v as u16 ^ (1 << 15)),
            PhysicalType::Int32 => push!(i32, u32, |v: i32| v as u32 ^ (1 << 31)),
            PhysicalType::Int64 => push!(i64, u64, |v: i64| v as u64 ^ (1 << 63)),
            PhysicalType::UInt8 => push!(u8, u8, |v: u8| v),
            PhysicalType::UInt16 => push!(u16, u16, |v: u16| v),
            PhysicalType::UInt32 => push!(u32, u32, |v: u32| v),
            PhysicalType::UInt64 => push!(u64, u64, |v: u64| v),
            PhysicalType::Float => push!(f32, u32, encode_float),
            PhysicalType::Double => push!(f64, u64, encode_double),
            other => unreachable!("{other} has no fixed key"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort_key::{NullOrder, create_sort_keys};
    use crate::value::Value;
    use crate::vector::Vector;

    /// Chunks of different lengths of every kind of column: numbers, strings short and long, a list; with NULLs.
    fn input(rows: usize) -> (Vec<LogicalType>, Vec<DataChunk>) {
        let types = vec![
            LogicalType::INTEGER,
            LogicalType::DOUBLE,
            LogicalType::VARCHAR,
            LogicalType::list(LogicalType::INTEGER),
            LogicalType::BIGINT,
            LogicalType::SMALLINT,
        ];
        let mut chunks = Vec::new();
        let mut at = 0;
        for length in [7, if cfg!(miri) { 40 } else { STANDARD_VECTOR_SIZE }, 1, rows / 30]
            .into_iter()
            .cycle()
        {
            if at >= rows {
                break;
            }
            let mut chunk = DataChunk::with_capacity(&types, length);
            for i in at..at + length {
                let v = (i * 7919) % 997;
                let mut row = vec![
                    Value::integer((v % 11) as i32 - 5),
                    Value::double((v % 23) as f64 - 11.5),
                    Value::varchar(match v % 3 {
                        0 => format!("s{}", v % 17),
                        _ => format!("a long string that starts as others do {}", v % 17),
                    }),
                    Value::list(LogicalType::INTEGER, vec![Value::integer(v as i32); v % 4]).unwrap(),
                    Value::bigint(i as i64),
                    Value::smallint((v % 5) as i16),
                ];
                for (c, ty) in types.iter().enumerate() {
                    if c != 4 && (i + c) % 13 == 0 {
                        row[c] = Value::null(ty.clone());
                    }
                }
                chunk.append_row(&row).unwrap();
            }
            chunks.push(chunk);
            at += length;
        }
        (types, chunks)
    }

    #[test]
    fn rows_come_in_the_order_of_their_keys_and_ties_as_they_came() {
        let (types, chunks) = input(if cfg!(miri) { 60 } else { 9000 });
        let descending = OrderModifiers::new(OrderType::Descending, NullOrder::NullsFirst);
        let nulls_first = OrderModifiers::new(OrderType::Ascending, NullOrder::NullsFirst);
        let ascending = OrderModifiers::ASC_NULLS_LAST;
        let cases: Vec<Vec<(usize, OrderModifiers)>> = vec![
            vec![(0, ascending)],
            vec![(0, descending), (5, nulls_first)],
            vec![(1, descending)],
            vec![(1, nulls_first), (0, ascending)],
            vec![(2, ascending)],
            vec![(2, descending), (0, descending)],
            vec![(3, ascending)],
            vec![(5, descending), (3, descending), (2, nulls_first)],
        ];
        // (Miri finds fault with the pool itself)
        let pool = (!cfg!(miri)).then(|| rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap());
        for orders in cases {
            // what a stable sort of the keys gives
            let mut expected: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
            for chunk in &chunks {
                let columns: Vec<(&Vector, OrderModifiers)> =
                    orders.iter().map(|&(c, m)| (chunk.column(c), m)).collect();
                let keys = create_sort_keys(&columns, chunk.len()).unwrap();
                for (row, key) in keys.into_iter().enumerate() {
                    expected.push((key, (0..types.len()).map(|c| chunk.get_value(c, row)).collect()));
                }
            }
            expected.sort_by(|a, b| a.0.cmp(&b.0));
            for pool in [None, pool.as_ref()] {
                let parallel = pool.is_some();
                let sort = || {
                    let rows = SortedRows::new(chunks.clone(), &types, &orders, parallel).unwrap();
                    assert_eq!(rows.len(), expected.len());
                    let middle: Vec<DataChunk> = rows.gather(5..9);
                    assert_eq!(middle[0].get_value(4, 0), expected[5].1[4]);
                    rows.into_collection(&types, parallel)
                };
                let sorted = pool.map_or_else(sort, |pool| pool.install(sort));
                assert_eq!(sorted.len(), expected.len());
                for (row, (_, values)) in expected.iter().enumerate() {
                    assert_eq!(&sorted.row(row), values, "row {row} of {orders:?}");
                }
            }
        }
    }

    #[test]
    fn packed_entries_order_as_the_keys_do() {
        // a narrow BIGINT with NULLs, one of the whole range, a column all NULL, a UTINYINT and a DOUBLE
        let types = vec![
            LogicalType::BIGINT,
            LogicalType::BIGINT,
            LogicalType::INTEGER,
            LogicalType::UTINYINT,
            LogicalType::DOUBLE,
        ];
        let length = if cfg!(miri) { 50 } else { 2000 };
        let mut chunks = Vec::new();
        for part in 0..3 {
            let mut chunk = DataChunk::with_capacity(&types, length);
            for i in 0..length {
                let v = ((i + part * length) * 7919) % 1009;
                let row = vec![
                    if v % 7 == 0 {
                        Value::null(LogicalType::BIGINT)
                    } else {
                        Value::bigint(v as i64 - 500)
                    },
                    Value::bigint(match v % 3 {
                        0 => i64::MIN,
                        1 => i64::MAX,
                        _ => v as i64,
                    }),
                    Value::null(LogicalType::INTEGER),
                    Value::utinyint((v % 4) as u8),
                    Value::double(v as f64 / 8.0 - 60.0),
                ];
                chunk.append_row(&row).unwrap();
            }
            chunks.push(chunk);
        }
        let rows = ChunkRows::new(chunks.clone(), &types, false);
        let modifiers = [
            OrderModifiers::ASC_NULLS_LAST,
            OrderModifiers::new(OrderType::Ascending, NullOrder::NullsFirst),
            OrderModifiers::new(OrderType::Descending, NullOrder::NullsFirst),
            OrderModifiers::new(OrderType::Descending, NullOrder::NullsLast),
        ];
        for m in modifiers {
            let cases: Vec<(Vec<(usize, OrderModifiers)>, bool)> = vec![
                (vec![(0, m)], true),
                (vec![(2, m), (0, m)], true),
                (vec![(3, m), (0, m), (4, m)], false),
                (vec![(3, m), (0, OrderModifiers::ASC_NULLS_LAST)], true),
                (vec![(1, m)], false),
            ];
            for (orders, packs) in cases {
                assert_eq!(
                    packed_order(&rows, &orders, false).unwrap().is_some(),
                    packs,
                    "{orders:?}"
                );
                let mut expected: Vec<(Vec<u8>, u32)> = Vec::new();
                for (index, chunk) in chunks.iter().enumerate() {
                    let columns: Vec<(&Vector, OrderModifiers)> =
                        orders.iter().map(|&(c, m)| (chunk.column(c), m)).collect();
                    let keys = create_sort_keys(&columns, chunk.len()).unwrap();
                    expected.extend(
                        keys.into_iter()
                            .enumerate()
                            .map(|(row, key)| (key, ChunkRows::id(index, row))),
                    );
                }
                expected.sort();
                let expected: Vec<u32> = expected.into_iter().map(|(_, id)| id).collect();
                let sorted = SortedRows::new(chunks.clone(), &types, &orders, false).unwrap();
                assert_eq!(sorted.order, expected, "{orders:?}");
            }
        }
    }

    #[test]
    fn radix_sorts_keep_ties_in_order() {
        let pool = (!cfg!(miri)).then(|| rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap());
        let lengths: &[usize] = if cfg!(miri) {
            &[0, 5, 300]
        } else {
            &[0, 5, 255, 300, 5000, 200_000]
        };
        for &n in lengths {
            for (low, high) in [(0, 0), (20, 20), (18, 21), (18, 29), (18, 40), (18, 64), (0, 64)] {
                let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ n as u64;
                let key_mask = u64::MAX.checked_shr(64 - (high - low)).unwrap_or(0);
                let entries: Vec<u64> = (0..n as u64)
                    .map(|row| {
                        state = state
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        // few distinct keys where there are many rows, so that ties are common
                        let key = ((state >> 7) % (n as u64 / 3 + 2)) & key_mask;
                        key.checked_shl(low).unwrap_or(0) | (row % (1 << low.min(63)))
                    })
                    .collect();
                let mut expected = entries.clone();
                expected.sort_by_key(|entry| entry.checked_shr(low).unwrap_or(0));
                let mut sorted = entries.clone();
                radix_sort(&mut sorted, &mut vec![0; n], low, high);
                assert_eq!(sorted, expected, "{n} rows, bits {low}..{high}");
                if let Some(pool) = &pool {
                    let mut sorted = entries.clone();
                    pool.install(|| radix_sort_parallel(&mut sorted, low, high));
                    assert_eq!(sorted, expected, "{n} rows on threads, bits {low}..{high}");
                }
            }
        }
    }

    #[test]
    fn no_rows() {
        let types = [LogicalType::INTEGER];
        let rows = SortedRows::new(Vec::new(), &types, &[(0, OrderModifiers::ASC_NULLS_LAST)], false).unwrap();
        assert!(rows.is_empty());
        assert!(rows.gather(0..0).is_empty());
        assert!(rows.into_collection(&types, false).is_empty());
    }
}
