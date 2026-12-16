//! Rows in the order of their sort keys. The rows stay in the chunks they came in: what is sorted is an entry per row,
//! its key next to where it is, and the rows are gathered from the chunks when they are asked for.

use super::{KeyColumn, OrderModifiers, OrderType, encode_double, encode_float};
use crate::column_data::ColumnDataCollection;
use crate::types::{LogicalType, PhysicalType};
use crate::vector::{ChunkRows, DataChunk};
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

/// The order of rows by keys of any length. The first bytes of each, zero-padded, are in its entry, which decides most
/// comparisons without reading the keys. (No key is the start of another, so the padding decides nothing.)
fn encoded_order(rows: &ChunkRows, orders: &[(usize, OrderModifiers)], parallel: bool) -> Result<Vec<u32>> {
    let encode = |chunk: &DataChunk| -> Result<ChunkKeys> {
        let columns = key_columns(chunk, orders)?;
        let mut keys = Vec::new();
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
    fn no_rows() {
        let types = [LogicalType::INTEGER];
        let rows = SortedRows::new(Vec::new(), &types, &[(0, OrderModifiers::ASC_NULLS_LAST)], false).unwrap();
        assert!(rows.is_empty());
        assert!(rows.gather(0..0).is_empty());
        assert!(rows.into_collection(&types, false).is_empty());
    }
}
