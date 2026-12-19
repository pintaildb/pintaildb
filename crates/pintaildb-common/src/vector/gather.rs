//! Rows gathered from many chunks, in any order.

use super::{DataChunk, StringBuffer, StringCopy, ValidityMask, Vector};
use crate::STANDARD_VECTOR_SIZE;
use crate::types::{Interval, LogicalType, PhysicalType, StringT};
use rayon::prelude::*;
use std::sync::Arc;

const ROW_BITS: u32 = STANDARD_VECTOR_SIZE.trailing_zeros();

/// How many rows ahead a gather of one column fetches memory: 64 values are few lines of the cache.
const VALUES_AHEAD: usize = 64;

/// How many rows ahead a gather of whole rows fetches memory: each is a line of the cache or more.
const ROWS_AHEAD: usize = 16;

/// The fewest columns of fixed width, and the fewest rows, that gain from being gathered as whole rows
/// ([`ChunkRows::make_rows`]). With fewer, making the rows costs more than the reads of memory they save: on x86-64, at
/// 8 threads, sorts of 6 million rows took 3 to 6% longer with them, and sorts of 12 million 1 to 10% less.
const LEAST_ROW_COLUMNS: usize = 3;
const LEAST_ROWS: usize = 12_000_000;

/// Runs `read` on each of `ids` with its place, and `fetch` on the one `ahead` of it: the rows are in no order of
/// memory, so the processor cannot guess what is read next.
#[inline(always)]
fn read_ahead(ids: &[u32], ahead: usize, fetch: impl Fn(u32), mut read: impl FnMut(usize, u32)) {
    let fetched = ids.get(ahead..).unwrap_or(&[]);
    for (at, (&id, &next)) in ids.iter().zip(fetched).enumerate() {
        fetch(next);
        read(at, id);
    }
    for (at, &id) in ids.iter().enumerate().skip(fetched.len()) {
        read(at, id);
    }
}

/// The rows of chunks of at most a vector each, which [`Self::gather`] reads in any order.
#[derive(Debug)]
pub struct ChunkRows {
    types: Vec<LogicalType>,
    /// their vectors are flat
    chunks: Vec<DataChunk>,
    columns: Vec<Column>,
    len: usize,
    /// after [`Self::make_rows`]: the values of the columns that have a slot, each row's in `width` words together,
    /// a list for each chunk; and the word whose bits say which of them are NULL, if any can be
    rows: Vec<Vec<u64>>,
    width: usize,
    nulls_word: Option<usize>,
}

#[derive(Debug)]
struct Column {
    has_nulls: bool,
    kind: Kind,
    /// the first of its words in a row of [`ChunkRows::rows`], and its bit in the word of NULLs
    slot: Option<(usize, u32)>,
}

/// A value of a column of fixed width as one or two of the 64-bit words of a row ([`ChunkRows::make_rows`]).
trait Words: Copy {
    fn put(self, to: &mut [u64]);
    fn get(from: &[u64]) -> Self;
}

macro_rules! one_word {
    ($($t:ty => $to:expr, $from:expr;)*) => {$(
        impl Words for $t {
            #[inline(always)]
            fn put(self, to: &mut [u64]) {
                to[0] = $to(self);
            }
            #[inline(always)]
            fn get(from: &[u64]) -> Self {
                $from(from[0])
            }
        }
    )*};
}

one_word! {
    bool => u64::from, |word: u64| word != 0;
    i8 => |v: i8| v as u64, |word: u64| word as i8;
    i16 => |v: i16| v as u64, |word: u64| word as i16;
    i32 => |v: i32| v as u64, |word: u64| word as i32;
    i64 => |v: i64| v as u64, |word: u64| word as i64;
    u8 => u64::from, |word: u64| word as u8;
    u16 => u64::from, |word: u64| word as u16;
    u32 => u64::from, |word: u64| word as u32;
    u64 => |v: u64| v, |word: u64| word;
    f32 => |v: f32| u64::from(v.to_bits()), |word: u64| f32::from_bits(word as u32);
    f64 => f64::to_bits, f64::from_bits;
}

impl Words for u128 {
    #[inline(always)]
    fn put(self, to: &mut [u64]) {
        to[0] = self as u64;
        to[1] = (self >> 64) as u64;
    }
    #[inline(always)]
    fn get(from: &[u64]) -> Self {
        u128::from(from[0]) | u128::from(from[1]) << 64
    }
}

impl Words for i128 {
    #[inline(always)]
    fn put(self, to: &mut [u64]) {
        (self as u128).put(to);
    }
    #[inline(always)]
    fn get(from: &[u64]) -> Self {
        u128::get(from) as i128
    }
}

impl Words for Interval {
    #[inline(always)]
    fn put(self, to: &mut [u64]) {
        to[0] = u64::from(self.months as u32) | u64::from(self.days as u32) << 32;
        to[1] = self.micros as u64;
    }
    #[inline(always)]
    fn get(from: &[u64]) -> Self {
        Interval {
            months: from[0] as u32 as i32,
            days: (from[0] >> 32) as u32 as i32,
            micros: from[1] as i64,
        }
    }
}

/// The words a value of a column of this type takes in a row, where it can have a slot.
fn words_of(physical: PhysicalType) -> Option<usize> {
    Some(match physical {
        PhysicalType::Bool
        | PhysicalType::Int8
        | PhysicalType::Int16
        | PhysicalType::Int32
        | PhysicalType::Int64
        | PhysicalType::UInt8
        | PhysicalType::UInt16
        | PhysicalType::UInt32
        | PhysicalType::UInt64
        | PhysicalType::Float
        | PhysicalType::Double => 1,
        PhysicalType::Int128 | PhysicalType::UInt128 | PhysicalType::Interval => 2,
        _ => return None,
    })
}

/// Calls `$body` with `$t` the Rust type of the values of a column of physical type `$physical`, for the types of
/// [`words_of`].
macro_rules! with_words_type {
    ($physical:expr, $t:ident => $body:expr) => {
        match $physical {
            PhysicalType::Bool => {
                type $t = bool;
                $body
            }
            PhysicalType::Int8 => {
                type $t = i8;
                $body
            }
            PhysicalType::Int16 => {
                type $t = i16;
                $body
            }
            PhysicalType::Int32 => {
                type $t = i32;
                $body
            }
            PhysicalType::Int64 => {
                type $t = i64;
                $body
            }
            PhysicalType::UInt8 => {
                type $t = u8;
                $body
            }
            PhysicalType::UInt16 => {
                type $t = u16;
                $body
            }
            PhysicalType::UInt32 => {
                type $t = u32;
                $body
            }
            PhysicalType::UInt64 => {
                type $t = u64;
                $body
            }
            PhysicalType::Float => {
                type $t = f32;
                $body
            }
            PhysicalType::Double => {
                type $t = f64;
                $body
            }
            PhysicalType::Int128 => {
                type $t = i128;
                $body
            }
            PhysicalType::UInt128 => {
                type $t = u128;
                $body
            }
            PhysicalType::Interval => {
                type $t = Interval;
                $body
            }
            other => unreachable!("{other} has no slot in a row"),
        }
    };
}

#[derive(Debug)]
enum Kind {
    Fixed,
    /// a buffer that keeps those of all the chunks alive
    Strings(Arc<StringBuffer>),
    /// a nested column, whole, and the first row of each chunk in it
    Nested(Vector, Vec<u32>),
}

impl ChunkRows {
    /// The rows of `chunks`, whose vectors are made flat, on the threads of the pool this runs on if `parallel`.
    pub fn new(mut chunks: Vec<DataChunk>, types: &[LogicalType], parallel: bool) -> Self {
        assert!(
            chunks.len() <= 1 << (u32::BITS - ROW_BITS),
            "too many chunks to number their rows"
        );
        let flatten = |chunk: &mut DataChunk| {
            assert!(chunk.len() <= STANDARD_VECTOR_SIZE, "a chunk of more than a vector");
            chunk.flatten();
        };
        if parallel {
            chunks.par_iter_mut().for_each(flatten);
        } else {
            chunks.iter_mut().for_each(flatten);
        }
        let len: usize = chunks.iter().map(DataChunk::len).sum();
        let columns = types.iter().enumerate().map(|(index, ty)| Column {
            slot: None,
            has_nulls: chunks.iter().any(|chunk| !chunk.column(index).validity().all_valid()),
            kind: match ty.physical_type() {
                PhysicalType::Varchar => Kind::Strings(Arc::new(StringBuffer::of_all(
                    chunks.iter().map(|chunk| chunk.column(index).string_buffer()).collect(),
                ))),
                PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => {
                    let mut whole = Vector::new(ty.clone(), len.max(1));
                    let mut starts = Vec::with_capacity(chunks.len());
                    let mut at = 0;
                    for chunk in &chunks {
                        starts.push(at as u32);
                        whole.copy_range_from(chunk.column(index), 0, chunk.len(), at, StringCopy::Reference);
                        at += chunk.len();
                    }
                    Kind::Nested(whole, starts)
                }
                _ => Kind::Fixed,
            },
        });
        Self {
            columns: columns.collect(),
            types: types.to_vec(),
            chunks,
            len,
            rows: Vec::new(),
            width: 0,
            nulls_word: None,
        }
    }

    /// [`Self::make_rows`], if there are columns and rows enough to gain from it.
    pub fn make_rows_if_faster(&mut self, parallel: bool) {
        let fixed = |(column, ty): (&Column, &LogicalType)| {
            matches!(column.kind, Kind::Fixed) && words_of(ty.physical_type()).is_some()
        };
        let columns = self.columns.iter().zip(&self.types);
        if self.len >= LEAST_ROWS && columns.filter(|&c| fixed(c)).count() >= LEAST_ROW_COLUMNS {
            self.make_rows(parallel);
        }
    }

    /// Puts the values of the columns of fixed width of each row side by side, a word or two each, and frees those
    /// columns of the chunks, a chunk at a time. [`Self::gather`] then reads a row's values of them with one or two
    /// reads of memory, not one for each column, which is most of its cost where the rows are in no order of the
    /// chunks, as after a sort. Where fewer than two columns would gain, nothing changes. The chunks' vectors of
    /// those columns are no use after this.
    fn make_rows(&mut self, parallel: bool) {
        let mut width = 0;
        let mut nulls = false;
        let mut slots = Vec::new();
        for (index, (column, ty)) in self.columns.iter().zip(&self.types).enumerate() {
            if !matches!(column.kind, Kind::Fixed) || slots.len() == u64::BITS as usize {
                continue;
            }
            if let Some(words) = words_of(ty.physical_type()) {
                slots.push((index, width));
                width += words;
                nulls |= column.has_nulls;
            }
        }
        if slots.len() < 2 || !self.rows.is_empty() {
            return;
        }
        let nulls_word = nulls.then_some(width);
        width += usize::from(nulls);
        for (bit, &(index, word)) in slots.iter().enumerate() {
            self.columns[index].slot = Some((word, bit as u32));
        }
        let (types, columns) = (&self.types, &self.columns);
        let convert = |chunk: &mut DataChunk| -> Vec<u64> {
            let len = chunk.len();
            let mut rows = vec![0u64; len * width];
            for (bit, &(index, word)) in slots.iter().enumerate() {
                let vector = chunk.column(index);
                with_words_type!(types[index].physical_type(), T => {
                    let data = vector.data::<T>();
                    for (row, value) in rows.chunks_exact_mut(width).zip(&data[..len]) {
                        value.put(&mut row[word..]);
                    }
                });
                if let Some(nulls_word) = nulls_word
                    && columns[index].has_nulls
                {
                    let validity = vector.validity();
                    for (r, row) in rows.chunks_exact_mut(width).enumerate() {
                        row[nulls_word] |= u64::from(!validity.is_valid(r)) << bit;
                    }
                }
                *chunk.column_mut(index) = Vector::new(types[index].clone(), 1);
            }
            rows
        };
        self.rows = if parallel {
            self.chunks.par_iter_mut().map(convert).collect()
        } else {
            self.chunks.iter_mut().map(convert).collect()
        };
        self.width = width;
        self.nulls_word = nulls_word;
    }

    /// The vectors of the columns that have a slot in the rows, for the rows `ids`, by column.
    fn gather_rows(&self, ids: &[u32]) -> Vec<Option<Vector>> {
        let width = self.width;
        let mut taken = vec![0u64; ids.len() * width];
        let values = |id: u32| {
            let (chunk, row) = Self::position(id);
            &self.rows[chunk][row * width..(row + 1) * width]
        };
        // a row can lie across two lines of the cache or more: the first word of each, and the last word
        let fetch = |id: u32| {
            let row = values(id);
            row.iter().step_by(8).for_each(crate::prefetch);
            crate::prefetch(&row[width - 1]);
        };
        read_ahead(ids, ROWS_AHEAD, fetch, |at, id| {
            taken[at * width..(at + 1) * width].copy_from_slice(values(id));
        });
        let column = |(index, column): (usize, &Column)| {
            let (word, bit) = column.slot?;
            let ty = &self.types[index];
            let mut vector = Vector::new(ty.clone(), ids.len());
            with_words_type!(ty.physical_type(), T => {
                for (value, row) in vector.data_mut::<T>().iter_mut().zip(taken.chunks_exact(width)) {
                    *value = T::get(&row[word..]);
                }
            });
            if let Some(nulls_word) = self.nulls_word
                && column.has_nulls
            {
                vector
                    .validity_mut()
                    .set_range(0, ids.len(), |i| taken[i * width + nulls_word] >> bit & 1 == 0);
            }
            Some(vector)
        };
        self.columns.iter().enumerate().map(column).collect()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn chunks(&self) -> &[DataChunk] {
        &self.chunks
    }

    /// The number of a row, which rises with the chunk and the row.
    pub fn id(chunk: usize, row: usize) -> u32 {
        (chunk as u32) << ROW_BITS | row as u32
    }

    /// The chunk and the row of [`Self::id`].
    pub fn position(id: u32) -> (usize, usize) {
        ((id >> ROW_BITS) as usize, id as usize % STANDARD_VECTOR_SIZE)
    }

    /// The rows `ids`, in chunks that are full but for the last. Many at once cost less each: what is looked up of the
    /// chunks is looked up once.
    pub fn gather(&self, ids: &[u32]) -> Vec<DataChunk> {
        let mut columns: Vec<Vec<Vector>> = (0..self.types.len())
            .map(|column| match self.columns[column].slot {
                Some(_) => Vec::new(),
                None => self.gather_column(column, ids),
            })
            .collect();
        if !self.rows.is_empty() {
            for part in ids.chunks(STANDARD_VECTOR_SIZE) {
                for (column, vector) in columns.iter_mut().zip(self.gather_rows(part)) {
                    column.extend(vector);
                }
            }
        }
        let mut columns: Vec<std::vec::IntoIter<Vector>> = columns.into_iter().map(Vec::into_iter).collect();
        ids.chunks(STANDARD_VECTOR_SIZE)
            .map(|part| {
                let vectors = columns
                    .iter_mut()
                    .map(|column| column.next().expect("a vector a chunk"))
                    .collect();
                DataChunk::from_columns(vectors, part.len())
            })
            .collect()
    }

    fn gather_column(&self, index: usize, ids: &[u32]) -> Vec<Vector> {
        let Column { has_nulls, kind, .. } = &self.columns[index];
        let ty = &self.types[index];
        let parts = ids.chunks(STANDARD_VECTOR_SIZE);
        let new = |part: &[u32]| Vector::new(ty.clone(), part.len());
        /// Puts the values of the rows `ids` in `out`.
        fn read_rows<T: Copy>(data: &[&[T]], ids: &[u32], out: &mut [T]) {
            let value = |id: u32| {
                let (chunk, row) = ChunkRows::position(id);
                &data[chunk][row]
            };
            let out = &mut out[..ids.len()];
            read_ahead(
                ids,
                VALUES_AHEAD,
                |id| crate::prefetch(value(id)),
                |at, id| out[at] = *value(id),
            );
        }
        let mut vectors: Vec<Vector> = match kind {
            Kind::Nested(whole, starts) => {
                return parts
                    .map(|part| {
                        let rows = part.iter().map(|&id| {
                            let (chunk, row) = Self::position(id);
                            starts[chunk] + row as u32
                        });
                        let rows = super::SelectionVector::from_vec(rows.collect());
                        let mut vector = new(part);
                        vector.copy_from(whole, &rows, part.len(), 0, StringCopy::Reference);
                        vector
                    })
                    .collect();
            }
            Kind::Strings(buffer) => {
                let data: Vec<&[StringT]> = self.chunks.iter().map(|chunk| chunk.column(index).data()).collect();
                let gather = |part: &[u32]| {
                    let mut vector = new(part);
                    vector.keep_buffer_alive(buffer);
                    // SAFETY: the strings written are inlined or point into the string buffers of the chunks, all of
                    // which `buffer` keeps alive, which the vector now keeps alive.
                    read_rows(&data, part, unsafe { vector.string_data_mut() });
                    vector
                };
                parts.map(gather).collect()
            }
            Kind::Fixed => {
                macro_rules! fixed {
                    ($t:ty) => {{
                        let data: Vec<&[$t]> = self
                            .chunks
                            .iter()
                            .map(|chunk| chunk.column(index).data())
                            .collect();
                        let gather = |part: &[u32]| {
                            let mut vector = new(part);
                            read_rows(&data, part, vector.data_mut::<$t>());
                            vector
                        };
                        parts.map(gather).collect()
                    }};
                }
                match ty.physical_type() {
                    PhysicalType::Bool => fixed!(bool),
                    PhysicalType::Int8 => fixed!(i8),
                    PhysicalType::Int16 => fixed!(i16),
                    PhysicalType::Int32 => fixed!(i32),
                    PhysicalType::Int64 => fixed!(i64),
                    PhysicalType::Int128 => fixed!(i128),
                    PhysicalType::UInt8 => fixed!(u8),
                    PhysicalType::UInt16 => fixed!(u16),
                    PhysicalType::UInt32 => fixed!(u32),
                    PhysicalType::UInt64 => fixed!(u64),
                    PhysicalType::UInt128 => fixed!(u128),
                    PhysicalType::Float => fixed!(f32),
                    PhysicalType::Double => fixed!(f64),
                    PhysicalType::Interval => fixed!(Interval),
                    // a column of NULLs only has no values
                    _ => parts.map(new).collect(),
                }
            }
        };
        if *has_nulls {
            let masks: Vec<&ValidityMask> = self.chunks.iter().map(|chunk| chunk.column(index).validity()).collect();
            for (vector, part) in vectors.iter_mut().zip(ids.chunks(STANDARD_VECTOR_SIZE)) {
                vector.validity_mut().set_range(0, part.len(), |i| {
                    let (chunk, row) = Self::position(part[i]);
                    masks[chunk].is_valid(row)
                });
            }
        }
        vectors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value;

    #[test]
    fn rows_gather_the_values_columns_do() {
        let types = vec![
            LogicalType::BOOLEAN,
            LogicalType::TINYINT,
            LogicalType::HUGEINT,
            LogicalType::UHUGEINT,
            LogicalType::INTERVAL,
            LogicalType::FLOAT,
            LogicalType::DOUBLE,
            LogicalType::VARCHAR,
            LogicalType::USMALLINT,
            LogicalType::UBIGINT,
            LogicalType::list(LogicalType::INTEGER),
            LogicalType::BIGINT,
        ];
        let length = if cfg!(miri) { 30 } else { STANDARD_VECTOR_SIZE };
        let mut chunks = Vec::new();
        for part in 0..3u32 {
            let mut chunk = DataChunk::with_capacity(&types, length);
            for i in 0..length as u32 {
                let v = (i + part * 7919).wrapping_mul(2_654_435_761);
                let mut row = vec![
                    Value::boolean(v.is_multiple_of(2)),
                    Value::tinyint(v as i8),
                    Value::hugeint(-(i128::from(v) << 70) - 3),
                    Value::uhugeint(u128::from(v) << 90 | 5),
                    Value::interval(Interval {
                        months: -(v as i32 % 40),
                        days: v as i32 % 31,
                        micros: -i64::from(v),
                    }),
                    Value::float(v as f32 / -7.0),
                    Value::double(f64::from(v) * 1e-3),
                    Value::varchar(format!("row {v} with a string too long to inline")),
                    Value::usmallint(v as u16),
                    Value::ubigint(u64::from(v) << 31),
                    Value::list(LogicalType::INTEGER, vec![Value::integer(v as i32); (v % 3) as usize]).unwrap(),
                    Value::bigint(i64::from(i) - 1000),
                ];
                for (c, ty) in types.iter().enumerate() {
                    // the last column has no NULLs
                    if c + 1 < types.len() && (v as usize + c).is_multiple_of(9) {
                        row[c] = Value::null(ty.clone());
                    }
                }
                chunk.append_row(&row).unwrap();
            }
            chunks.push(chunk);
        }
        let ids: Vec<u32> = (0..3 * length as u32)
            .map(|i| i.wrapping_mul(2_654_435_761) % (3 * length as u32))
            .map(|i| ChunkRows::id(i as usize / length, i as usize % length))
            .collect();
        let expected: Vec<Vec<Value>> = ChunkRows::new(chunks.clone(), &types, false)
            .gather(&ids)
            .iter()
            .flat_map(|c| {
                (0..c.len())
                    .map(|r| (0..c.column_count()).map(|col| c.get_value(col, r)).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            })
            .collect();
        for parallel in [false, true] {
            let mut rows = ChunkRows::new(chunks.clone(), &types, parallel && !cfg!(miri));
            rows.make_rows(parallel && !cfg!(miri));
            assert_eq!(rows.width, 13 + 1, "a word of NULLs after the slots");
            let gathered: Vec<Vec<Value>> = rows
                .gather(&ids)
                .iter()
                .flat_map(|c| {
                    (0..c.len())
                        .map(|r| (0..c.column_count()).map(|col| c.get_value(col, r)).collect::<Vec<_>>())
                        .collect::<Vec<_>>()
                })
                .collect();
            assert_eq!(gathered.len(), expected.len());
            for (row, (got, want)) in gathered.iter().zip(&expected).enumerate() {
                assert_eq!(got, want, "row {row}");
            }
        }
    }
}
