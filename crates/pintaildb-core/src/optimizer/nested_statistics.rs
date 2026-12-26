//! The statistics of LIST, ARRAY, MAP and STRUCT columns, with those of what is in them, from typed vectors: what
//! merging the statistics of each value gives.

use super::statistics::{empty_stats, has_ordered_statistics, list_type, union, unknown, value_stats};
use crate::catalog::{ColumnStatistics, ListLengths, StringStatistics};
use crate::execution::{temporary, workers};
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::comparison::DuckOrd;
use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType, StringT};
use pintaildb_common::vector::{UnifiedFormat, Vector, VectorType};
use std::cmp::Ordering;

type Stats = ColumnStatistics;

/// A thread works on no fewer chunks than this.
const LEAST_CHUNKS: usize = 8;

/// The statistics of `column` of `rows`, which is of type `ty`; `None` of no rows.
pub(super) fn column_stats(rows: &ColumnDataCollection, column: usize, ty: &LogicalType) -> Option<Stats> {
    let chunks = rows.chunk_count();
    let threads = temporary::current().threads().min(chunks / LEAST_CHUNKS).max(1);
    let part = |thread: usize| {
        (chunks * thread / threads..chunks * (thread + 1) / threads)
            .map(|index| rows.chunk(index))
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| {
                let all: Vec<u32> = (0..chunk.len() as u32).collect();
                vector_stats(chunk.column(column), ty, &all)
            })
            .reduce(union)
    };
    let parts = if threads == 1 {
        vec![part(0)]
    } else {
        workers::scoped(threads, part)
    };
    parts.into_iter().flatten().reduce(union)
}

/// The statistics of each column (of `types`) of the rows of `rows` from row `first` on, ties going to the first, as a
/// table's columns have them: a string's bounds whole, and the total of its lengths. `None` of no rows.
pub(super) fn appended_stats(
    rows: &ColumnDataCollection,
    first: usize,
    types: &[LogicalType],
    threads: usize,
) -> Option<Vec<Stats>> {
    // each chunk with rows past `first`, and the first of those
    let mut pieces = Vec::new();
    let mut start = 0;
    for index in 0..rows.chunk_count() {
        let len = rows.chunk(index).len();
        if start + len > first && len > 0 {
            pieces.push((index, first.saturating_sub(start)));
        }
        start += len;
    }
    let threads = threads.min(pieces.len() / LEAST_CHUNKS).max(1);
    let part = |thread: usize| {
        pieces[pieces.len() * thread / threads..pieces.len() * (thread + 1) / threads]
            .iter()
            .map(|&(index, from)| {
                let chunk = rows.chunk(index);
                let all: Vec<u32> = (from as u32..chunk.len() as u32).collect();
                types
                    .iter()
                    .enumerate()
                    .map(|(column, ty)| table_column_stats(chunk.column(column), ty, &all))
                    .collect::<Vec<_>>()
            })
            .reduce(|a, b| a.into_iter().zip(b).map(|(a, b)| union(a, b)).collect())
    };
    let parts = if threads == 1 {
        vec![part(0)]
    } else {
        workers::scoped(threads, part)
    };
    parts
        .into_iter()
        .flatten()
        .reduce(|a, b| a.into_iter().zip(b).map(|(a, b)| union(a, b)).collect())
}

/// The statistics of each column (of `types`) of each chunk of `rows`, as [`appended_stats`] finds and merges them;
/// `None` for an empty chunk.
pub(super) fn chunk_stats(rows: &ColumnDataCollection, types: &[LogicalType]) -> Vec<Option<Vec<Stats>>> {
    rows.chunks()
        .map(|chunk| {
            let all: Vec<u32> = (0..chunk.len() as u32).collect();
            (!chunk.is_empty()).then(|| {
                types
                    .iter()
                    .enumerate()
                    .map(|(column, ty)| table_column_stats(chunk.column(column), ty, &all))
                    .collect()
            })
        })
        .collect()
}

/// [`vector_stats`] of a column of a table, whose strings have the total of their lengths.
fn table_column_stats(vector: &Vector, ty: &LogicalType, rows: &[u32]) -> Stats {
    if rows.is_empty()
        || matches!(
            ty.id(),
            LogicalTypeId::List | LogicalTypeId::Map | LogicalTypeId::Array | LogicalTypeId::Struct
        )
    {
        return vector_stats(vector, ty, rows);
    }
    leaf_stats(vector, ty, rows)
}

/// The statistics of the values of `vector` at `rows`.
pub(super) fn vector_stats(vector: &Vector, ty: &LogicalType, rows: &[u32]) -> Stats {
    use LogicalTypeId as T;
    if rows.is_empty() {
        return empty_stats(ty);
    }
    if !matches!(ty.id(), T::List | T::Map | T::Array | T::Struct) {
        // the lengths of strings in a nested value have no total
        let mut stats = leaf_stats(vector, ty, rows);
        if let Some(strings) = &mut stats.strings {
            strings.total_length = None;
        }
        return stats;
    }
    // the rows of a nested vector live in its children: through to the vector that has them
    if let Some((sel, child)) = vector.dictionary() {
        let inner: Vec<u32> = rows.iter().map(|row| sel.get(*row as usize) as u32).collect();
        return vector_stats(child, ty, &inner);
    }
    let constant = vector.vector_type() == VectorType::Constant;
    let valid: Vec<u32> = rows
        .iter()
        .map(|row| if constant { 0 } else { *row })
        .filter(|row| vector.validity().is_valid(*row as usize))
        .collect();
    // A NULL has no children and neither has an empty list, whose statistics merge with those of the others.
    let with_empty =
        |stats: Stats, ty: &LogicalType, any: bool| if any { union(stats, empty_stats(ty)) } else { stats };
    let nulls = valid.len() < rows.len();
    let mut lists = list_type(ty).then(ListLengths::empty);
    let children = if ty.id() == T::Struct {
        ty.struct_children()
            .iter()
            .zip(vector.struct_children())
            .map(|((_, ty), child)| with_empty(vector_stats(child, ty, &valid), ty, nulls))
            .collect()
    } else {
        let child_type = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
        let mut inner = Vec::new();
        let mut any_empty = nulls;
        let child = if ty.id() == T::Array {
            let size = ty.array_size().unwrap_or(0);
            inner.reserve(valid.len() * size as usize);
            for row in &valid {
                inner.extend(row * size..(row + 1) * size);
            }
            vector.array_child()
        } else {
            let entries = vector.data::<ListEntry>();
            for row in &valid {
                let entry = entries[*row as usize];
                any_empty |= entry.length == 0;
                inner.extend((entry.offset..entry.offset + entry.length).map(|child| child as u32));
                lists = lists.map(|lists| lists.merge(&ListLengths::of_length(entry.length), true));
            }
            vector.list_child()
        };
        vec![with_empty(
            vector_stats(child, &child_type, &inner),
            &child_type,
            any_empty,
        )]
    };
    Stats {
        can_be_null: nulls,
        can_be_valid: !valid.is_empty(),
        children,
        lists,
        ..unknown()
    }
}

/// [`vector_stats`] of a type without children.
fn leaf_stats(vector: &Vector, ty: &LogicalType, rows: &[u32]) -> Stats {
    use PhysicalType as P;
    let strings = matches!(ty.id(), LogicalTypeId::Varchar | LogicalTypeId::Blob);
    let ordered = has_ordered_statistics(ty);
    if ty.id() == LogicalTypeId::Geometry || (strings && ty.collation().is_some()) {
        // these have an order, or statistics, of their own
        return rows
            .iter()
            .map(|row| value_stats(&vector.get_value(*row as usize), ty))
            .reduce(union)
            .unwrap_or_else(|| empty_stats(ty));
    }
    if !strings
        && ordered
        && let Some(stats) = flat_leaf_stats(vector, rows)
    {
        return stats;
    }
    let end = rows.iter().max().map_or(0, |row| *row as usize + 1);
    let unified = &vector.to_unified(end);
    let valid: std::borrow::Cow<'_, [u32]> = if unified.validity.all_valid() {
        rows.into()
    } else {
        rows.iter()
            .copied()
            .filter(|row| unified.is_valid(*row as usize))
            .collect::<Vec<_>>()
            .into()
    };
    let mut stats = Stats {
        can_be_null: valid.len() < rows.len(),
        can_be_valid: !valid.is_empty(),
        ..unknown()
    };
    if valid.is_empty() {
        return stats;
    }
    let bounds = if strings {
        let (bounds, found) = string_stats(unified, &valid, ty.id() == LogicalTypeId::Varchar);
        stats.strings = Some(found);
        Some(bounds)
    } else {
        match vector.physical_type() {
            _ if !ordered => None,
            P::Bool => Some(bounds_of::<bool>(unified, &valid)),
            P::Int8 => Some(bounds_of::<i8>(unified, &valid)),
            P::Int16 => Some(bounds_of::<i16>(unified, &valid)),
            P::Int32 => Some(bounds_of::<i32>(unified, &valid)),
            P::Int64 => Some(bounds_of::<i64>(unified, &valid)),
            P::Int128 => Some(bounds_of::<i128>(unified, &valid)),
            P::UInt8 => Some(bounds_of::<u8>(unified, &valid)),
            P::UInt16 => Some(bounds_of::<u16>(unified, &valid)),
            P::UInt32 => Some(bounds_of::<u32>(unified, &valid)),
            P::UInt64 => Some(bounds_of::<u64>(unified, &valid)),
            P::UInt128 => Some(bounds_of::<u128>(unified, &valid)),
            P::Float => Some(bounds_of::<f32>(unified, &valid)),
            P::Double => Some(bounds_of::<f64>(unified, &valid)),
            _ => None,
        }
    };
    if let Some((min, max)) = bounds.filter(|_| ordered) {
        stats.min = Some(vector.get_value(min as usize));
        stats.max = Some(vector.get_value(max as usize));
    }
    stats
}

/// [`leaf_stats`] of a type with bounds, read from the data of a flat vector without NULLs at rows that follow each
/// other, as most rows of a table are; `None` for others.
fn flat_leaf_stats(vector: &Vector, rows: &[u32]) -> Option<Stats> {
    use PhysicalType as P;
    let (first, last) = (*rows.first()? as usize, *rows.last()? as usize);
    if vector.vector_type() != VectorType::Flat || !vector.validity().all_valid() || last + 1 - first != rows.len() {
        return None;
    }
    let range = first..last + 1;
    let (min, max) = match vector.physical_type() {
        P::Bool => slice_bounds(&vector.data::<bool>()[range]),
        P::Int8 => slice_bounds(&vector.data::<i8>()[range]),
        P::Int16 => slice_bounds(&vector.data::<i16>()[range]),
        P::Int32 => slice_bounds(&vector.data::<i32>()[range]),
        P::Int64 => slice_bounds(&vector.data::<i64>()[range]),
        P::Int128 => slice_bounds(&vector.data::<i128>()[range]),
        P::UInt8 => slice_bounds(&vector.data::<u8>()[range]),
        P::UInt16 => slice_bounds(&vector.data::<u16>()[range]),
        P::UInt32 => slice_bounds(&vector.data::<u32>()[range]),
        P::UInt64 => slice_bounds(&vector.data::<u64>()[range]),
        P::UInt128 => slice_bounds(&vector.data::<u128>()[range]),
        P::Float => slice_bounds(&vector.data::<f32>()[range]),
        P::Double => slice_bounds(&vector.data::<f64>()[range]),
        _ => return None,
    };
    Some(Stats {
        can_be_null: false,
        can_be_valid: true,
        min: Some(vector.get_value(first + min)),
        max: Some(vector.get_value(first + max)),
        ..unknown()
    })
}

/// [`bounds_of`] all of `values`, by their index. There is one.
fn slice_bounds<T: DuckOrd>(values: &[T]) -> (usize, usize) {
    T::first_extremes(values)
}

/// The rows of the smallest and of the largest value, the first of those that are equal. There is a row.
fn bounds_of<T: NativeType + DuckOrd>(unified: &UnifiedFormat, rows: &[u32]) -> (u32, u32) {
    let data = unified.data::<T>();
    let at = |row: u32| data[unified.sel.get(row as usize)];
    let (mut min, mut max) = ((rows[0], at(rows[0])), (rows[0], at(rows[0])));
    for &row in &rows[1..] {
        let value = at(row);
        if value.duck_cmp(&min.1) == Ordering::Less {
            min = (row, value);
        } else if value.duck_cmp(&max.1) == Ordering::Greater {
            max = (row, value);
        }
    }
    (min.0, max.0)
}

/// [`bounds_of`] strings, and the statistics only strings have.
fn string_stats(unified: &UnifiedFormat, rows: &[u32], varchar: bool) -> ((u32, u32), StringStatistics) {
    let headers = unified.data::<StringT>();
    let header = |row: u32| &headers[unified.sel.get(row as usize)];
    // The first bytes of a string order it where they differ (the padding of a short one is zeros, which no byte
    // orders before), and all of those of an inlined string with its length do: only the others are read to compare.
    let order = |header: &StringT| {
        let words = header
            .inlined_words()
            .map(|(head, tail)| (head.swap_bytes(), tail.swap_bytes(), header.len()));
        (u32::from_be_bytes(header.prefix()), words)
    };
    let compare = |a: (u32, StringOrder), b: (u32, StringOrder)| match (a.1.1, b.1.1) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => {
            a.1.0
                .cmp(&b.1.0)
                .then_with(|| unified.str_at(a.0 as usize).cmp(unified.str_at(b.0 as usize)))
        }
    };
    let first = (rows[0], order(header(rows[0])));
    let (mut min, mut max) = (first, first);
    let length = header(rows[0]).len();
    let (mut shortest, mut longest, mut ascii, mut total) = (length, length, true, 0u64);
    for &row in rows {
        let header = header(row);
        let current = (row, order(header));
        if compare(current, min) == Ordering::Less {
            min = current;
        } else if compare(current, max) == Ordering::Greater {
            max = current;
        }
        let length = header.len();
        shortest = shortest.min(length);
        longest = longest.max(length);
        total += length as u64;
        // an inlined string is ASCII if no byte of its words has the high bit, which the padding hasn't either
        ascii = ascii
            && match current.1.1 {
                Some((head, tail, _)) => (head | u64::from(tail)) & 0x8080_8080_8080_8080 == 0,
                None => unified.str_at(row as usize).is_ascii(),
            };
    }
    let strings = StringStatistics {
        bounds: Some((
            unified.str_at(min.0 as usize).to_vec(),
            unified.str_at(max.0 as usize).to_vec(),
        )),
        has_unicode: varchar && !ascii,
        min_length: Some(shortest as u64),
        max_length: Some(longest as u64),
        total_length: Some(total),
    };
    ((min.0, max.0), strings)
}

/// How [`string_stats`] orders a string before reading it: its first four bytes, and of an inlined string, all of
/// them and its length.
type StringOrder = (u32, Option<(u64, u32, usize)>);

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::value::{Value, ValueData};
    use pintaildb_common::vector::{DataChunk, SelectionVector};

    fn list(ty: &LogicalType, items: Vec<Value>) -> Value {
        Value::list(ty.clone(), items).unwrap()
    }

    /// What [`column_stats`] has to give: the statistics of each value, merged.
    fn of_each(rows: &ColumnDataCollection, ty: &LogicalType) -> Option<ColumnStatistics> {
        (0..rows.len())
            .map(|row| value_stats(&rows.get_value(0, row), ty))
            .reduce(union)
    }

    fn check(ty: &LogicalType, value: impl Fn(usize) -> Value) {
        const ROWS: usize = 500;
        let mut vector = Vector::new(ty.clone(), ROWS);
        for row in 0..ROWS {
            vector.set_value(row, &value(row)).unwrap();
        }
        for picked in [
            (0..ROWS).collect::<Vec<_>>(),
            (0..ROWS).rev().step_by(3).collect(),
            vec![7],
            vec![0, 0, 0],
            vec![11, 22],
        ] {
            let sel = SelectionVector::from_vec(picked.iter().map(|row| *row as u32).collect());
            let mut chunk = DataChunk::from_columns(vec![vector.clone()], ROWS);
            chunk.slice(&sel, picked.len());
            for flat in [false, true] {
                if flat {
                    chunk.flatten();
                }
                let mut rows = ColumnDataCollection::new(vec![ty.clone()]);
                for _ in 0..3 {
                    rows.append_shared(&chunk);
                }
                assert_eq!(
                    format!("{:?}", column_stats(&rows, 0, ty)),
                    format!("{:?}", of_each(&rows, ty)),
                    "{ty}, {} rows",
                    picked.len()
                );
            }
        }
    }

    #[test]
    fn typed_statistics_are_those_of_each_value() {
        let null = |ty: &LogicalType| Value::null(ty.clone());
        let doubles = [1.5, -0.0, 0.0, f64::NAN, f64::NEG_INFINITY, f64::INFINITY, -3.25];
        check(&LogicalType::list(LogicalType::DOUBLE), |row| match row % 11 {
            0 => null(&LogicalType::list(LogicalType::DOUBLE)),
            n => list(
                &LogicalType::DOUBLE,
                (1..n)
                    .map(|at| match (row + at) % 8 {
                        7 => null(&LogicalType::DOUBLE),
                        at => Value::double(doubles[at]),
                    })
                    .collect(),
            ),
        });
        for ty in [LogicalType::VARCHAR, LogicalType::BLOB] {
            let texts = [
                "",
                "a",
                "é",
                "a string too long to be inline",
                "a string too long to be in",
                "Z",
            ];
            let of = |text: &str| match ty.id() {
                LogicalTypeId::Blob => Value::blob(text.as_bytes().to_vec()),
                _ => Value::varchar(text),
            };
            let lists = LogicalType::list(ty.clone());
            check(&LogicalType::list(lists.clone()), |row| {
                let inner = (0..row % 4).map(|at| of(texts[(row * 7 + at) % texts.len()])).collect();
                match row % 11 {
                    0 => null(&LogicalType::list(lists.clone())),
                    1 => list(&lists, vec![null(&lists)]),
                    _ => list(&lists, vec![list(&ty, inner), list(&ty, vec![null(&ty)])]),
                }
            });
        }
        let pair = LogicalType::struct_type(vec![
            ("i".to_string(), LogicalType::INTEGER),
            ("l".to_string(), LogicalType::list(LogicalType::BOOLEAN)),
            ("v".to_string(), LogicalType::INTERVAL),
        ]);
        check(&pair, |row| match row % 11 {
            0 => null(&pair),
            n => Value::struct_value(vec![
                (
                    "i".to_string(),
                    match n {
                        3 => null(&LogicalType::INTEGER),
                        _ => Value::integer(row as i32 * 37 % 101 - 50),
                    },
                ),
                (
                    "l".to_string(),
                    list(&LogicalType::BOOLEAN, vec![Value::boolean(row % 2 == 0); n % 3]),
                ),
                ("v".to_string(), null(&LogicalType::INTERVAL)),
            ]),
        });
        let triple = LogicalType::array(LogicalType::BIGINT, 3);
        check(&triple, |row| match row % 11 {
            0 => null(&triple),
            n => {
                let items = (0..3).map(|at| match (n + at) % 5 {
                    0 => null(&LogicalType::BIGINT),
                    _ => Value::bigint((row * 31 + at) as i64 % 97 - 40),
                });
                Value::new(triple.clone(), ValueData::List(items.collect())).unwrap()
            }
        });
    }
}
