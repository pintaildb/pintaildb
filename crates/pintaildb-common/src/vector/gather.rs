//! Rows gathered from many chunks, in any order.

use super::buffer::DataBuffer;
use super::{DataChunk, StringBuffer, StringCopy, ValidityMask, Vector};
use crate::STANDARD_VECTOR_SIZE;
use crate::types::{Interval, LogicalType, NativeType, PhysicalType};
use rayon::prelude::*;
use std::sync::Arc;

const ROW_BITS: u32 = STANDARD_VECTOR_SIZE.trailing_zeros();

/// How many rows ahead a gather of a column fetches memory: 64 values are few lines of the cache.
const VALUES_AHEAD: usize = 64;

/// Runs `read` on each of `ids` with its place, and `fetch` on the one [`VALUES_AHEAD`] of it: the rows are in no order
/// of memory, so the processor cannot guess what is read next.
#[inline(always)]
fn read_ahead(ids: &[u32], fetch: impl Fn(u32), mut read: impl FnMut(usize, u32)) {
    let fetched = ids.get(VALUES_AHEAD..).unwrap_or(&[]);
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
}

#[derive(Debug)]
struct Column {
    /// the values of each chunk, where they are read from: the vectors themselves are spread over memory, and a gather
    /// of a few rows would look up those of all chunks
    values: Vec<DataBuffer>,
    /// which of them are NULL, if any is
    validity: Option<Vec<ValidityMask>>,
    kind: Kind,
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
            values: {
                let physical = ty.physical_type();
                let values = |chunk: &DataChunk| {
                    let column = chunk.column(index);
                    assert_eq!(column.physical_type(), physical, "a column of another type");
                    column.data_view()
                };
                if parallel {
                    chunks.par_iter().map(values).collect()
                } else {
                    chunks.iter().map(values).collect()
                }
            },
            validity: chunks
                .iter()
                .any(|chunk| chunk.column(index).validity().count_valid(chunk.len()) < chunk.len())
                .then(|| {
                    chunks
                        .iter()
                        .map(|chunk| chunk.column(index).validity().clone())
                        .collect()
                }),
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
        }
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

    /// The rows `ids`, in chunks that are full but for the last.
    pub fn gather(&self, ids: &[u32]) -> Vec<DataChunk> {
        let mut columns: Vec<std::vec::IntoIter<Vector>> = (0..self.types.len())
            .map(|column| self.gather_column(column, ids).into_iter())
            .collect();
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
        let Column { values, validity, kind } = &self.columns[index];
        let ty = &self.types[index];
        let parts = ids.chunks(STANDARD_VECTOR_SIZE);
        let new = |part: &[u32]| Vector::new(ty.clone(), part.len());
        /// Puts the values of the rows `ids` in `out`.
        fn read_rows<T: NativeType>(values: &[DataBuffer], ids: &[u32], out: &mut [T]) {
            let value = |id: u32| {
                let (chunk, row) = ChunkRows::position(id);
                &values[chunk].as_slice::<T>()[row]
            };
            let out = &mut out[..ids.len()];
            read_ahead(ids, |id| crate::prefetch(value(id)), |at, id| out[at] = *value(id));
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
                let gather = |part: &[u32]| {
                    let mut vector = new(part);
                    vector.keep_buffer_alive(buffer);
                    // SAFETY: the strings written are inlined or point into the string buffers of the chunks, all of
                    // which `buffer` keeps alive, which the vector now keeps alive.
                    read_rows(values, part, unsafe { vector.string_data_mut() });
                    vector
                };
                parts.map(gather).collect()
            }
            Kind::Fixed => {
                macro_rules! fixed {
                    ($t:ty) => {{
                        let gather = |part: &[u32]| {
                            let mut vector = new(part);
                            read_rows(values, part, vector.data_mut::<$t>());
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
        if let Some(masks) = validity {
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
    fn gathered_rows_are_those_of_the_chunks() {
        let types = [
            LogicalType::BOOLEAN,
            LogicalType::TINYINT,
            LogicalType::HUGEINT,
            LogicalType::INTERVAL,
            LogicalType::DOUBLE,
            LogicalType::VARCHAR,
            LogicalType::list(LogicalType::INTEGER),
            LogicalType::BIGINT,
        ];
        let lengths = if cfg!(miri) {
            [30, 7, 90]
        } else {
            [STANDARD_VECTOR_SIZE, 700, STANDARD_VECTOR_SIZE]
        };
        let mut chunks = Vec::new();
        for (part, length) in (0u32..).zip(lengths) {
            let mut chunk = DataChunk::with_capacity(&types, length);
            for i in 0..length as u32 {
                let v = (i + part * 7919).wrapping_mul(2_654_435_761);
                let mut row = vec![
                    Value::boolean(v.is_multiple_of(2)),
                    Value::tinyint(v as i8),
                    Value::hugeint(-(i128::from(v) << 70) - 3),
                    Value::interval(Interval {
                        months: -(v as i32 % 40),
                        days: v as i32 % 31,
                        micros: -i64::from(v),
                    }),
                    Value::double(f64::from(v) * 1e-3),
                    Value::varchar(format!("row {v} with a string too long to inline")),
                    Value::list(LogicalType::INTEGER, vec![Value::integer(v as i32); (v % 3) as usize]).unwrap(),
                    Value::bigint(i64::from(i) - 1000),
                ];
                for (c, ty) in types.iter().enumerate() {
                    // the first chunk and the last column have no NULLs
                    if part > 0 && c + 1 < types.len() && (v as usize + c).is_multiple_of(9) {
                        row[c] = Value::null(ty.clone());
                    }
                }
                chunk.append_row(&row).unwrap();
            }
            chunks.push(chunk);
        }
        let all: Vec<u32> = (0..lengths.len())
            .flat_map(|chunk| (0..lengths[chunk]).map(move |row| ChunkRows::id(chunk, row)))
            .collect();
        // every row once, in no order of the chunks
        let ids: Vec<u32> = (0..all.len()).map(|i| all[i * 1009 % all.len()]).collect();
        for parallel in [false, true] {
            let parallel = parallel && !cfg!(miri);
            let rows = ChunkRows::new(chunks.clone(), &types, parallel);
            assert!(rows.columns[0].validity.is_some());
            assert!(rows.columns[7].validity.is_none());
            let mut at = 0;
            for chunk in rows.gather(&ids) {
                for row in 0..chunk.len() {
                    let (from, place) = ChunkRows::position(ids[at]);
                    for column in 0..types.len() {
                        assert_eq!(chunk.get_value(column, row), chunks[from].get_value(column, place));
                    }
                    at += 1;
                }
                assert!(chunk.column(7).validity().all_valid());
            }
            assert_eq!(at, ids.len());
        }
    }

    #[test]
    fn read_ahead_reads_each_row_once_in_order() {
        for len in [0, 1, VALUES_AHEAD - 1, VALUES_AHEAD, VALUES_AHEAD + 1, 3 * VALUES_AHEAD] {
            let ids: Vec<u32> = (0..len as u32).map(|i| i ^ 5).collect();
            let fetched = std::cell::RefCell::new(Vec::new());
            let mut read = Vec::new();
            read_ahead(&ids, |id| fetched.borrow_mut().push(id), |at, id| read.push((at, id)));
            assert_eq!(read, ids.iter().copied().enumerate().collect::<Vec<_>>());
            assert_eq!(fetched.into_inner(), ids.get(VALUES_AHEAD..).unwrap_or(&[]));
        }
    }
}
