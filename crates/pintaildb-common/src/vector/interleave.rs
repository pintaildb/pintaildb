//! Columns woven into one, row by row: the elements of the lists that `[a, b, c]` makes.

use super::{SelectionVector, StringCopy, Vector};
use crate::types::{Interval, NativeType, PhysicalType, StringT};

/// Writes `input[sel.get(row)]` for each row to every `step`th place of `out`, from its first on.
fn write_every<T: NativeType>(out: &mut [T], step: usize, input: &[T], sel: &SelectionVector, rows: usize) {
    let out = out.iter_mut().step_by(step);
    match sel {
        SelectionVector::Identity => out.zip(&input[..rows]).for_each(|(slot, value)| *slot = *value),
        SelectionVector::Zero => out.take(rows).for_each(|slot| *slot = input[0]),
        _ => match sel.indices() {
            Some(indices) => out
                .zip(&indices[..rows])
                .for_each(|(slot, &index)| *slot = input[index as usize]),
            None => out.zip(0..rows).for_each(|(slot, row)| *slot = input[sel.get(row)]),
        },
    }
}

impl Vector {
    /// The first `rows` rows of `columns`, vectors of one type and any [`super::VectorType`], as a flat vector that
    /// has the first row of each, then the second of each, and so on: row `r` of column `c` is its row
    /// `r * columns.len() + c`. Long strings stay in the buffers they are in, which it keeps alive.
    pub fn interleaved(columns: &[Vector], rows: usize) -> Vector {
        let step = columns.len();
        let ty = columns.first().expect("at least one column").logical_type();
        assert!(
            columns.iter().all(|column| column.logical_type() == ty),
            "columns of different types"
        );
        if let [column] = columns {
            let mut column = column.clone();
            column.flatten(rows);
            return column;
        }
        let total = rows * step;
        if rows == 0 {
            return Vector::new(ty.clone(), 0);
        }
        let physical = ty.physical_type();
        if matches!(
            physical,
            PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
        ) {
            // one column after the other, then read across
            let mut stacked = Vector::new(ty.clone(), total);
            for (at, column) in columns.iter().enumerate() {
                stacked.copy_range_from(column, 0, rows, at * rows, StringCopy::Reference);
            }
            let across = (0..rows).flat_map(|row| (0..step).map(move |at| (at * rows + row) as u32));
            stacked.slice(&SelectionVector::from_vec(across.collect()), total);
            stacked.flatten(total);
            return stacked;
        }
        let mut result = Vector::new(ty.clone(), total);
        for (at, column) in columns.iter().enumerate() {
            let u = column.to_unified(rows);
            if !u.validity.all_valid() {
                let validity = result.validity_mut();
                for row in 0..rows {
                    if !u.validity.is_valid(u.sel.get(row)) {
                        validity.set_invalid(row * step + at);
                    }
                }
            }
            macro_rules! write {
                ($t:ty) => {
                    write_every(
                        &mut result.data_mut::<$t>()[at..],
                        step,
                        u.data::<$t>(),
                        &u.sel,
                        rows,
                    )
                };
            }
            match physical {
                PhysicalType::Bool => write!(bool),
                PhysicalType::Int8 => write!(i8),
                PhysicalType::Int16 => write!(i16),
                PhysicalType::Int32 => write!(i32),
                PhysicalType::Int64 => write!(i64),
                PhysicalType::Int128 => write!(i128),
                PhysicalType::UInt8 => write!(u8),
                PhysicalType::UInt16 => write!(u16),
                PhysicalType::UInt32 => write!(u32),
                PhysicalType::UInt64 => write!(u64),
                PhysicalType::UInt128 => write!(u128),
                PhysicalType::Float => write!(f32),
                PhysicalType::Double => write!(f64),
                PhysicalType::Interval => write!(Interval),
                // (stacked and read across, as the nested types above, would need no `unsafe`, but takes half as long again)
                PhysicalType::Varchar => {
                    result.keep_strings_alive(column);
                    // SAFETY: the strings written are inlined or point into the string buffer of `column`, which
                    // keep_strings_alive just registered with this vector.
                    let out = unsafe { result.string_data_mut() };
                    write_every(&mut out[at..], step, u.data::<StringT>(), &u.sel, rows);
                }
                other => unreachable!("vectors of {other} hold no values"),
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LogicalType;
    use crate::value::{Value, ValueData};

    fn value(ty: &LogicalType, i: usize) -> Value {
        if i % 5 == 3 {
            return Value::null(ty.clone());
        }
        let data = match ty.physical_type() {
            PhysicalType::Bool => ValueData::Bool(i.is_multiple_of(2)),
            PhysicalType::Int8 => ValueData::Int8(i as i8),
            PhysicalType::Int16 => ValueData::Int16(i as i16),
            PhysicalType::Int32 => ValueData::Int32(i as i32),
            PhysicalType::Int64 => ValueData::Int64(i as i64),
            PhysicalType::Int128 => ValueData::Int128(i as i128),
            PhysicalType::UInt8 => ValueData::UInt8(i as u8),
            PhysicalType::UInt16 => ValueData::UInt16(i as u16),
            PhysicalType::UInt32 => ValueData::UInt32(i as u32),
            PhysicalType::UInt64 => ValueData::UInt64(i as u64),
            PhysicalType::UInt128 => ValueData::UInt128(i as u128),
            PhysicalType::Float => ValueData::Float(i as f32),
            PhysicalType::Double => ValueData::Double(i as f64),
            PhysicalType::Interval => ValueData::Interval(Interval {
                months: i as i32,
                days: 1,
                micros: 2,
            }),
            PhysicalType::Varchar if i.is_multiple_of(2) => ValueData::Bytes(format!("{i}").into_bytes()),
            PhysicalType::Varchar => ValueData::Bytes(format!("a string not inlined, {i}").into_bytes()),
            PhysicalType::List => {
                let child = ty.child_type().unwrap();
                ValueData::List((0..i % 4).map(|k| value(child, i + k)).collect())
            }
            PhysicalType::Array => {
                let child = ty.child_type().unwrap();
                let size = ty.array_size().unwrap() as usize;
                ValueData::List((0..size).map(|k| value(child, i + k)).collect())
            }
            PhysicalType::Struct => {
                let fields = ty.struct_children().iter().enumerate();
                ValueData::Struct(fields.map(|(k, (_, field))| value(field, i + k)).collect())
            }
            other => unreachable!("{other}"),
        };
        Value::new(ty.clone(), data).unwrap()
    }

    /// Flat, constant, constant NULL and dictionary columns of every kind of type, one to four at a time, read as the
    /// columns do, after these are gone.
    #[test]
    fn interleaved_rows_are_those_of_the_columns() {
        // (Miri takes minutes for all of them)
        const ROWS: usize = if cfg!(miri) { 12 } else { 70 };
        const STEPS: usize = if cfg!(miri) { 2 } else { 4 };
        let pair = LogicalType::struct_type(vec![
            ("a".to_string(), LogicalType::INTEGER),
            ("b".to_string(), LogicalType::list(LogicalType::VARCHAR)),
        ]);
        for ty in [
            LogicalType::BOOLEAN,
            LogicalType::TINYINT,
            LogicalType::SMALLINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::UTINYINT,
            LogicalType::USMALLINT,
            LogicalType::UINTEGER,
            LogicalType::UBIGINT,
            LogicalType::UHUGEINT,
            LogicalType::FLOAT,
            LogicalType::DOUBLE,
            LogicalType::INTERVAL,
            LogicalType::VARCHAR,
            LogicalType::list(LogicalType::INTEGER),
            LogicalType::list(LogicalType::list(LogicalType::VARCHAR)),
            LogicalType::array(LogicalType::VARCHAR, 3),
            LogicalType::list(pair.clone()),
            LogicalType::array(pair.clone(), 2),
            pair,
        ] {
            let mut flat = Vector::new(ty.clone(), ROWS);
            for row in 0..ROWS {
                flat.set_value(row, &value(&ty, row)).unwrap();
            }
            let mut dictionary = flat.clone();
            dictionary.slice(&SelectionVector::from_vec((0..ROWS as u32).rev().collect()), ROWS);
            let mut twice = dictionary.clone();
            twice.slice(&SelectionVector::from_vec(vec![7; ROWS]), ROWS);
            let kinds = [
                flat,
                Vector::constant(&value(&ty, 6)),
                dictionary.range(3, ROWS - 3),
                Vector::constant_null(ty.clone()),
                dictionary,
                twice,
            ];
            for step in 1..=STEPS {
                for first in 0..kinds.len() {
                    for rows in [0, 1, ROWS - 3] {
                        let columns: Vec<Vector> =
                            (0..step).map(|at| kinds[(first + at) % kinds.len()].clone()).collect();
                        let expected: Vec<Value> = (0..rows)
                            .flat_map(|row| columns.iter().map(move |column| column.get_value(row)))
                            .collect();
                        let result = Vector::interleaved(&columns, rows);
                        drop(columns);
                        let read: Vec<Value> = (0..rows * step).map(|i| result.get_value(i)).collect();
                        assert_eq!(read, expected, "{ty}, {step} columns from {first}, {rows} rows");
                    }
                }
            }
        }
    }

    #[test]
    fn interleaved_sequences_and_strings_outlive_their_columns() {
        let sequence = Vector::sequence(LogicalType::BIGINT, 5, 2).unwrap();
        let result = Vector::interleaved(&[sequence.clone(), Vector::constant(&Value::bigint(1)), sequence], 3);
        assert_eq!(result.data::<i64>()[..9], [5, 1, 5, 7, 1, 7, 9, 1, 9]);

        let text = |i: usize| Value::varchar(format!("a string too long to be inlined, {i}"));
        let result = {
            let columns: Vec<Vector> = (0..2)
                .map(|at| {
                    let mut column = Vector::new(LogicalType::VARCHAR, 4);
                    for row in 0..4 {
                        column.set_value(row, &text(row * 2 + at)).unwrap();
                    }
                    column
                })
                .collect();
            Vector::interleaved(&columns, 4)
        };
        for i in 0..8 {
            assert_eq!(result.get_value(i), text(i));
        }
    }
}
