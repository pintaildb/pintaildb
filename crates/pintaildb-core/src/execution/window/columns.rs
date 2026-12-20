//! Columns of all the rows of a window, made by all threads where their values have a fixed size.

use super::frame_index::{morsels, written};
use crate::execution::workers;
use pintaildb_common::Result;
use pintaildb_common::types::{LogicalType, PhysicalType};
use pintaildb_common::vector::{SelectionVector, StringCopy, Vector};

/// Runs `$body` with `$t` as the type `$ty` stores its values as, where that has a fixed size; otherwise `$other`.
macro_rules! with_fixed {
    ($ty:expr, $t:ident => $body:expr, $other:expr) => {
        match $ty.physical_type() {
            PhysicalType::Bool => with_fixed!(@ $t, bool, $body),
            PhysicalType::Int8 => with_fixed!(@ $t, i8, $body),
            PhysicalType::Int16 => with_fixed!(@ $t, i16, $body),
            PhysicalType::Int32 => with_fixed!(@ $t, i32, $body),
            PhysicalType::Int64 => with_fixed!(@ $t, i64, $body),
            PhysicalType::Int128 => with_fixed!(@ $t, i128, $body),
            PhysicalType::UInt8 => with_fixed!(@ $t, u8, $body),
            PhysicalType::UInt16 => with_fixed!(@ $t, u16, $body),
            PhysicalType::UInt32 => with_fixed!(@ $t, u32, $body),
            PhysicalType::UInt64 => with_fixed!(@ $t, u64, $body),
            PhysicalType::UInt128 => with_fixed!(@ $t, u128, $body),
            PhysicalType::Float => with_fixed!(@ $t, f32, $body),
            PhysicalType::Double => with_fixed!(@ $t, f64, $body),
            PhysicalType::Interval => with_fixed!(@ $t, pintaildb_common::types::Interval, $body),
            _ => $other,
        }
    };
    (@ $t:ident, $native:ty, $body:expr) => {{
        type $t = $native;
        $body
    }};
}

pub(super) use with_fixed;

/// The first rows of each of `columns`, as many as it comes with, in one flat vector.
fn concatenate(ty: &LogicalType, columns: impl Iterator<Item = (Vector, usize)>, count: usize) -> Vector {
    let mut all = Vector::new(ty.clone(), count.max(1));
    let mut at = 0;
    for (column, len) in columns {
        all.copy_range_from(&column, 0, len, at, StringCopy::Reference);
        at += len;
    }
    all
}

/// The values of `columns`, each with how many it has, one after another: `count` in all.
pub(super) fn joined(
    ty: &LogicalType,
    mut columns: Vec<(Vector, usize)>,
    count: usize,
    threads: usize,
) -> Result<Vector> {
    if let [(column, len)] = columns.as_mut_slice() {
        column.flatten(*len);
        return Ok(column.clone());
    }
    if threads < 2 {
        return Ok(concatenate(ty, columns.into_iter(), count));
    }
    with_fixed!(
        ty,
        T => {
            let mut all = Vector::new(ty.clone(), count.max(1));
            let mut rest = all.data_mut::<T>();
            // about as many columns for each task
            let mut tasks = Vec::new();
            let share = columns.len().div_ceil(threads * 4).max(1);
            for columns in columns.chunks_mut(share) {
                let places;
                let len: usize = columns.iter().map(|(_, len)| len).sum();
                (places, rest) = rest.split_at_mut(len);
                tasks.push(move || {
                    let mut places = places;
                    for (column, len) in columns {
                        let to;
                        (to, places) = places.split_at_mut(*len);
                        column.flatten(*len);
                        to.copy_from_slice(&column.data::<T>()[..*len]);
                    }
                    Ok(())
                });
            }
            workers::each(tasks)?;
            let mut first = 0;
            for (column, len) in &columns {
                if !column.validity().all_valid() {
                    (0..*len)
                        .filter(|&row| !column.is_valid(row))
                        .for_each(|row| all.set_null(first + row, true));
                }
                first += len;
            }
            Ok(all)
        },
        Ok(concatenate(ty, columns.into_iter(), count))
    )
}

/// The values of `column`, which is flat, at `rows`.
pub(super) fn reordered(column: &Vector, rows: &[usize], threads: usize) -> Result<Vector> {
    let count = rows.len();
    if morsels(count, threads, 1).len() > 1 {
        with_fixed!(
            column.logical_type(),
            T => {
                let data = column.data::<T>();
                let mut all = Vector::new(column.logical_type().clone(), count);
                let mut rest = &mut all.data_mut::<T>()[..count];
                let mut tasks = Vec::new();
                for range in morsels(count, threads, 1) {
                    let places;
                    (places, rest) = rest.split_at_mut(range.len());
                    tasks.push(move || {
                        places.iter_mut().zip(&rows[range]).for_each(|(value, &row)| *value = data[row]);
                        Ok(())
                    });
                }
                workers::each(tasks)?;
                if !column.validity().all_valid() {
                    for (position, &row) in rows.iter().enumerate() {
                        if !column.is_valid(row) {
                            all.set_null(position, true);
                        }
                    }
                }
                return Ok(all);
            },
            {}
        );
    }
    let sel = written(count, threads, |range, sel: &mut [u32]| {
        sel.iter_mut().zip(&rows[range]).for_each(|(to, &row)| *to = row as u32);
        Ok(())
    })?;
    let mut column = column.clone();
    column.slice(&SelectionVector::from_vec(sel), count);
    column.flatten(count);
    Ok(column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::value::Value;

    fn column(values: &[Value], ty: &LogicalType) -> Vector {
        let mut column = Vector::new(ty.clone(), values.len().max(1));
        for (row, value) in values.iter().enumerate() {
            column.set_value(row, value).unwrap();
        }
        column
    }

    #[test]
    fn threads_make_the_same_columns() {
        let count = 70_000;
        for ty in [LogicalType::BIGINT, LogicalType::VARCHAR] {
            let value = |row: usize| match row {
                _ if row.is_multiple_of(7) => Value::null(ty.clone()),
                _ if ty == LogicalType::BIGINT => Value::bigint(row as i64),
                _ => Value::varchar(format!("the value of row {row}")),
            };
            let values: Vec<Value> = (0..count).map(value).collect();
            let pieces: Vec<(Vector, usize)> = (values.chunks(999))
                .map(|values| (column(values, &ty), values.len()))
                .collect();
            let rows: Vec<usize> = (0..count).map(|at| at * 31 % count).collect();
            for threads in [1, 8] {
                let all = joined(&ty, pieces.clone(), count, threads).unwrap();
                assert!((0..count).all(|row| all.get_value(row) == values[row]));
                let ordered = reordered(&all, &rows, threads).unwrap();
                assert!((0..count).all(|at| ordered.get_value(at) == values[rows[at]]));
            }
        }
    }
}
