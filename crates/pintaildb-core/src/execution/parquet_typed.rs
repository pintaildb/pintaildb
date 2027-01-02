// Ported from cpp-baseline/extension/parquet/column_reader.cpp (`ColumnReader::Plain` into the result vector) and
// cpp-baseline/src/function/table/arrow_conversion.cpp (`ColumnArrowToPintailDB`) @ rust-port-baseline
//
//! Whole columns of an Arrow batch into vectors, for the types whose values are the same in both: the numbers,
//! BOOLEAN, DATE, TIMESTAMP in microseconds, DECIMAL and VARCHAR. C++ decodes the pages of a Parquet file into
//! its vectors directly; here the `parquet` crate decodes them into Arrow arrays, and these copy an array's
//! values at once where `parquet::array_value` would make a `Value` of each row. What is not here (nested
//! types, the other temporal units, strings that may not be UTF-8 and need repairing) stays with `array_value`.

use arrow::array::{Array, ArrayRef, AsArray, GenericStringArray, OffsetSizeTrait};
use arrow::datatypes::{self as adt, DataType, TimeUnit};
use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{DictionaryHashes, SelectionVector, Vector};
use std::sync::Arc;

/// The dictionary a column's last batch was read with, as Arrow gave it and as the vector its rows select from:
/// the batches of a column chunk share the chunk's dictionary, which is made into a vector once.
pub(super) struct ScannedDictionary {
    values: ArrayRef,
    child: Vector,
    /// the row of `child` after the values, which is NULL
    null: u32,
    /// the hashes of `child`'s rows, shared by the vectors of every batch, whose id tells them as the same dictionary
    hashes: Arc<DictionaryHashes>,
}

/// The first `count` rows of a dictionary of strings, which the reader returns for a column whose pages are all
/// dictionary-encoded, as a dictionary vector (`ColumnReader` with `dictionary_decoder`: C++ reads such a page
/// into a `DictionaryVector` of the dictionary it read, rather than copying a string per row). The vector selects
/// from the dictionary's values and a NULL after them, which the rows that are NULL select. `None` for a column
/// that is not such a dictionary, or has a string that is not UTF-8.
pub(super) fn dictionary_vector(
    array: &dyn Array,
    ty: &LogicalType,
    count: usize,
    last: &mut Option<ScannedDictionary>,
) -> Option<Vector> {
    if array.len() != count || ty.id() != LogicalTypeId::Varchar {
        return None;
    }
    let dictionary = array.as_dictionary_opt::<adt::Int32Type>()?;
    let values = dictionary.values();
    let (child, null, hashes) = match last {
        Some(scanned) if Arc::ptr_eq(&scanned.values, values) => {
            (scanned.child.clone(), scanned.null, Arc::clone(&scanned.hashes))
        }
        _ => {
            let size = values.len();
            let (bytes, ends) = match values.data_type() {
                DataType::Utf8 => offset_strings(values.as_string::<i32>(), size)?,
                DataType::LargeUtf8 => offset_strings(values.as_string::<i64>(), size)?,
                _ => return None,
            };
            let mut child = Vector::new(ty.clone(), size + 1);
            if size > 0 {
                child.set_strs_shared(Box::new(bytes), &ends);
            }
            let validity = child.validity_mut();
            if let Some(nulls) = values.nulls() {
                for row in (0..size).filter(|row| nulls.is_null(*row)) {
                    validity.set_invalid(row);
                }
            }
            validity.set_invalid(size);
            let null = u32::try_from(size).ok()?;
            let hashes = DictionaryHashes::new(size + 1);
            *last = Some(ScannedDictionary {
                values: Arc::clone(values),
                child: child.clone(),
                null,
                hashes: Arc::clone(&hashes),
            });
            (child, null, hashes)
        }
    };
    let keys = dictionary.keys();
    // the largest key, found as the keys are copied: the reader checks that every key is within the dictionary, and
    // a negative one reads as past it
    let mut largest = 0u32;
    let mut sel: Vec<u32> = keys.values()[..count]
        .iter()
        .map(|&key| {
            largest = largest.max(key as u32);
            key as u32
        })
        .collect();
    if let Some(nulls) = keys.nulls().filter(|nulls| nulls.null_count() > 0) {
        for row in (0..count).filter(|row| nulls.is_null(*row)) {
            sel[row] = null;
        }
        // the key under a NULL is whatever the reader left there
        largest = sel.iter().copied().max().unwrap_or(0);
    }
    if largest > null {
        return None;
    }
    let mut vector = child;
    vector.slice(&SelectionVector::from_vec(sel), count);
    vector.set_dictionary_hashes(hashes);
    Some(vector)
}

/// The first `count` rows of `array` as a flat vector of `ty`, or `None` for a column `array_value` has to read:
/// `ty` is the type the values of the array have as they are, which is the type `array_value` gives them.
pub(super) fn typed_vector(array: &dyn Array, ty: &LogicalType, count: usize) -> Option<Vector> {
    if array.len() != count {
        return None;
    }
    macro_rules! copy {
        ($arrow:ty, $native:ty) => {{
            let values = &array.as_primitive::<$arrow>().values()[..count];
            Vector::from_fn::<$native>(ty.clone(), count, |row| values[row])
        }};
    }
    macro_rules! unscaled {
        ($arrow:ty) => {{
            let values = &array.as_primitive::<$arrow>().values()[..count];
            // `ParquetDecimalUtils::ReadDecimalValue`: a value with more digits than the column's precision is
            // kept as it is, in the column's physical type
            match ty.physical_type() {
                PhysicalType::Int16 => Vector::from_fn::<i16>(ty.clone(), count, |row| values[row] as i16),
                PhysicalType::Int32 => Vector::from_fn::<i32>(ty.clone(), count, |row| values[row] as i32),
                PhysicalType::Int64 => Vector::from_fn::<i64>(ty.clone(), count, |row| values[row] as i64),
                PhysicalType::Int128 => Vector::from_fn::<i128>(ty.clone(), count, |row| i128::from(values[row])),
                _ => return None,
            }
        }};
    }
    let id = ty.id();
    let mut vector = match array.data_type() {
        DataType::Boolean if id == LogicalTypeId::Boolean => {
            let mut vector = Vector::new(ty.clone(), count);
            for (out, value) in vector
                .data_mut::<bool>()
                .iter_mut()
                .zip(array.as_boolean().values().iter())
            {
                *out = value;
            }
            vector
        }
        DataType::Int8 if id == LogicalTypeId::TinyInt => copy!(adt::Int8Type, i8),
        DataType::Int16 if id == LogicalTypeId::SmallInt => copy!(adt::Int16Type, i16),
        DataType::Int32 if id == LogicalTypeId::Integer => copy!(adt::Int32Type, i32),
        DataType::Int64 if id == LogicalTypeId::BigInt => copy!(adt::Int64Type, i64),
        DataType::UInt8 if id == LogicalTypeId::UTinyInt => copy!(adt::UInt8Type, u8),
        DataType::UInt16 if id == LogicalTypeId::USmallInt => copy!(adt::UInt16Type, u16),
        DataType::UInt32 if id == LogicalTypeId::UInteger => copy!(adt::UInt32Type, u32),
        DataType::UInt64 if id == LogicalTypeId::UBigInt => copy!(adt::UInt64Type, u64),
        DataType::Float32 if id == LogicalTypeId::Float => copy!(adt::Float32Type, f32),
        DataType::Float64 if id == LogicalTypeId::Double => copy!(adt::Float64Type, f64),
        DataType::Date32 if id == LogicalTypeId::Date => copy!(adt::Date32Type, i32),
        // `timestamp_value` of microseconds: the value as it is, infinities included
        DataType::Timestamp(TimeUnit::Microsecond, _)
            if matches!(id, LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz) =>
        {
            copy!(adt::TimestampMicrosecondType, i64)
        }
        DataType::Decimal32(..) if id == LogicalTypeId::Decimal => unscaled!(adt::Decimal32Type),
        DataType::Decimal64(..) if id == LogicalTypeId::Decimal => unscaled!(adt::Decimal64Type),
        DataType::Decimal128(..) if id == LogicalTypeId::Decimal => unscaled!(adt::Decimal128Type),
        // a HUGEINT, as the writer stores it ([`super::parquet_writer::WIDE_KEY`])
        DataType::Decimal128(..) if matches!(id, LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt) => {
            let values = &array.as_primitive::<adt::Decimal128Type>().values()[..count];
            // no UHUGEINT: `array_value` says so
            if id == LogicalTypeId::UHugeInt && (0..count).any(|row| values[row] < 0 && array.is_valid(row)) {
                return None;
            }
            match id {
                LogicalTypeId::HugeInt => Vector::from_fn::<i128>(ty.clone(), count, |row| values[row]),
                _ => Vector::from_fn::<u128>(ty.clone(), count, |row| values[row] as u128),
            }
        }
        DataType::FixedSizeBinary(16) if matches!(id, LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt) => {
            let array = array.as_fixed_size_binary();
            let bytes = |row: usize| -> [u8; 16] { array.value(row).try_into().unwrap_or_default() };
            match id {
                LogicalTypeId::HugeInt => {
                    Vector::from_fn::<i128>(ty.clone(), count, |row| i128::from_be_bytes(bytes(row)))
                }
                _ => Vector::from_fn::<u128>(ty.clone(), count, |row| u128::from_be_bytes(bytes(row))),
            }
        }
        // a string read as bytes (to repair what is not UTF-8) stays with `array_value`, and so does a column with
        // a string that is not UTF-8, for its error: the reader does not check every encoding
        DataType::Utf8 if id == LogicalTypeId::Varchar => {
            let (bytes, ends) = offset_strings(array.as_string::<i32>(), count)?;
            let mut vector = Vector::new(ty.clone(), count);
            if count > 0 {
                vector.set_strs_shared(Box::new(bytes), &ends);
            }
            vector
        }
        DataType::LargeUtf8 if id == LogicalTypeId::Varchar => {
            let (bytes, ends) = offset_strings(array.as_string::<i64>(), count)?;
            let mut vector = Vector::new(ty.clone(), count);
            if count > 0 {
                vector.set_strs_shared(Box::new(bytes), &ends);
            }
            vector
        }
        DataType::Utf8View if id == LogicalTypeId::Varchar => {
            let views = array.as_string_view().clone().to_binary_view();
            let valid = |row: usize| views.is_null(row) || std::str::from_utf8(views.value(row)).is_ok();
            if !(0..count).all(valid) {
                return None;
            }
            let mut vector = Vector::new(ty.clone(), count);
            vector.set_strs((0..count).map(|row| views.value(row)));
            vector
        }
        _ => return None,
    };
    if let Some(nulls) = array.nulls().filter(|nulls| nulls.null_count() > 0) {
        let validity = vector.validity_mut();
        for row in (0..count).filter(|row| nulls.is_null(*row)) {
            validity.set_invalid(row);
        }
    }
    Some(vector)
}

/// The strings of rows `0..count` as their bytes one after the other and where each ends, if those that are not
/// NULL are UTF-8: what `Vector::set_strs_owned` takes, so that a column's strings are copied once, all together,
/// and not one at a time into the vector's string buffer.
fn offset_strings<O: OffsetSizeTrait>(
    strings: &GenericStringArray<O>,
    count: usize,
) -> Option<(arrow::buffer::Buffer, Vec<usize>)> {
    let offsets = strings.value_offsets();
    let data = strings.value_data();
    let start = offsets[0].as_usize();
    let all = data.get(start..offsets[count].as_usize())?;
    let mut ends = Vec::with_capacity(count);
    let mut last = start;
    for offset in &offsets[1..=count] {
        let end = offset.as_usize();
        // an array is made with its offsets in order; one that is not goes to `array_value`
        if end < last || end - start > all.len() {
            return None;
        }
        ends.push(end - start);
        last = end;
    }
    // text of only ASCII, which most is, needs no look at each string
    let valid = all.is_ascii()
        || (0..count).all(|row| {
            let from = if row == 0 { 0 } else { ends[row - 1] };
            strings.is_null(row) || std::str::from_utf8(&all[from..ends[row]]).is_ok()
        });
    // the array's own bytes, shared rather than copied: the vector keeps them alive
    valid.then(|| (strings.values().slice_with_length(start, all.len()), ends))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::parquet::field_value;
    use arrow::array::{
        ArrayRef, BooleanArray, Date32Array, Decimal128Array, Float32Array, Float64Array, Int8Array, Int16Array,
        Int32Array, Int64Array, LargeStringArray, StringArray, StringViewArray, TimestampMicrosecondArray,
        TimestampMillisecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
    };
    use std::sync::Arc;

    /// The typed vector of `array` has the values `array_value` gives its rows.
    fn same_as_values(array: ArrayRef, ty: LogicalType) {
        let count = array.len();
        let typed = typed_vector(&array, &ty, count).unwrap_or_else(|| panic!("{ty} is read typed"));
        assert_eq!(typed.logical_type(), &ty);
        for row in 0..count {
            let expected = field_value(&array, row, &ty).expect("the value of a row");
            assert_eq!(typed.get_value(row), expected, "row {row} of {ty}");
        }
    }

    #[test]
    fn numbers_and_booleans() {
        same_as_values(
            Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
            LogicalType::BOOLEAN,
        );
        same_as_values(
            Arc::new(Int8Array::from(vec![Some(i8::MIN), None, Some(7)])),
            LogicalType::TINYINT,
        );
        same_as_values(
            Arc::new(Int16Array::from(vec![Some(i16::MAX), None, Some(-7)])),
            LogicalType::SMALLINT,
        );
        same_as_values(
            Arc::new(Int32Array::from(vec![Some(i32::MIN), None, Some(7)])),
            LogicalType::INTEGER,
        );
        same_as_values(
            Arc::new(Int64Array::from(vec![Some(i64::MAX), None, Some(-7)])),
            LogicalType::BIGINT,
        );
        same_as_values(
            Arc::new(UInt8Array::from(vec![Some(u8::MAX), None, Some(7)])),
            LogicalType::UTINYINT,
        );
        same_as_values(
            Arc::new(UInt16Array::from(vec![Some(u16::MAX), None, Some(7)])),
            LogicalType::USMALLINT,
        );
        same_as_values(
            Arc::new(UInt32Array::from(vec![Some(u32::MAX), None, Some(7)])),
            LogicalType::UINTEGER,
        );
        same_as_values(
            Arc::new(UInt64Array::from(vec![Some(u64::MAX), None, Some(7)])),
            LogicalType::UBIGINT,
        );
        same_as_values(
            Arc::new(Float32Array::from(vec![Some(1.5), None, Some(f32::INFINITY)])),
            LogicalType::FLOAT,
        );
        same_as_values(
            Arc::new(Float64Array::from(vec![Some(-0.0), None, Some(2.25)])),
            LogicalType::DOUBLE,
        );
    }

    #[test]
    fn dates_and_timestamps() {
        same_as_values(
            Arc::new(Date32Array::from(vec![Some(0), None, Some(-719_162)])),
            LogicalType::DATE,
        );
        let micros = vec![Some(1_700_000_000_000_000), None, Some(i64::MAX), Some(-i64::MAX)];
        same_as_values(
            Arc::new(TimestampMicrosecondArray::from(micros.clone())),
            LogicalType::TIMESTAMP,
        );
        same_as_values(
            Arc::new(TimestampMicrosecondArray::from(micros).with_timezone("UTC")),
            LogicalType::new(LogicalTypeId::TimestampTz),
        );
    }

    #[test]
    fn decimals_of_every_width() {
        for (precision, scale) in [(4u8, 2i8), (9, 2), (15, 2), (18, 4), (38, 10)] {
            let array = Decimal128Array::from(vec![Some(12345), None, Some(-1), Some(0)])
                .with_precision_and_scale(precision, scale)
                .expect("a decimal type");
            same_as_values(Arc::new(array), LogicalType::decimal(precision, scale as u8));
        }
    }

    #[test]
    fn strings() {
        let values = vec![
            Some("short"),
            None,
            Some("a string longer than twelve bytes"),
            Some(""),
            Some("ünïcödé"),
        ];
        same_as_values(Arc::new(StringArray::from(values.clone())), LogicalType::VARCHAR);
        same_as_values(Arc::new(LargeStringArray::from(values.clone())), LogicalType::VARCHAR);
        same_as_values(Arc::new(StringViewArray::from(values)), LogicalType::VARCHAR);
    }

    #[test]
    fn dictionaries_of_strings() {
        use arrow::array::DictionaryArray;
        let values: ArrayRef = Arc::new(StringArray::from(vec![
            Some("TAKE BACK RETURN"),
            None,
            Some("AIR"),
            Some("ünïcödé"),
        ]));
        let keys = Int32Array::from(vec![Some(0), Some(2), None, Some(1), Some(3), Some(0)]);
        let array: ArrayRef = Arc::new(DictionaryArray::new(keys, Arc::clone(&values)));
        let mut last = None;
        let vector = dictionary_vector(&array, &LogicalType::VARCHAR, 6, &mut last).expect("a dictionary");
        assert_eq!(vector.vector_type(), pintaildb_common::vector::VectorType::Dictionary);
        for row in 0..6 {
            let expected = field_value(&array, row, &LogicalType::VARCHAR).expect("the value of a row");
            assert_eq!(vector.get_value(row), expected, "row {row}");
        }
        // the next batch of the chunk shares the dictionary, which is made into a vector once
        let keys = Int32Array::from(vec![3, 2]);
        let next: ArrayRef = Arc::new(DictionaryArray::new(keys, Arc::clone(&values)));
        let second = dictionary_vector(&next, &LogicalType::VARCHAR, 2, &mut last).expect("a dictionary");
        use pintaildb_common::value::Value;
        let child = |v: &Vector| v.dictionary().expect("a dictionary vector").1.clone();
        assert!(child(&vector).same_values(&child(&second)));
        assert_eq!(second.get_value(0), Value::varchar("ünïcödé"));
        // a dictionary of other values is a new one
        let other: ArrayRef = Arc::new(DictionaryArray::new(
            Int32Array::from(vec![0]),
            Arc::new(StringArray::from(vec!["MAIL"])) as ArrayRef,
        ));
        let third = dictionary_vector(&other, &LogicalType::VARCHAR, 1, &mut last).expect("a dictionary");
        assert!(!child(&third).same_values(&child(&second)));
        assert_eq!(third.get_value(0), Value::varchar("MAIL"));
        // not a dictionary, or not of text
        assert!(dictionary_vector(&values, &LogicalType::VARCHAR, 4, &mut last).is_none());
        assert!(dictionary_vector(&array, &LogicalType::BLOB, 6, &mut last).is_none());
    }

    #[test]
    fn a_slice_of_an_array() {
        let array: ArrayRef = Arc::new(Int64Array::from(vec![Some(1), None, Some(3), Some(4), None]));
        same_as_values(array.slice(1, 3), LogicalType::BIGINT);
        let strings: ArrayRef = Arc::new(StringArray::from(vec![Some("a"), None, Some("c"), Some("d")]));
        same_as_values(strings.slice(1, 2), LogicalType::VARCHAR);
        let flags: ArrayRef = Arc::new(BooleanArray::from(vec![Some(true), None, Some(false), Some(true)]));
        same_as_values(flags.slice(1, 3), LogicalType::BOOLEAN);
    }

    #[test]
    fn other_columns_stay_with_values() {
        // not the type the values have as they are
        let ints: ArrayRef = Arc::new(Int32Array::from(vec![1, 2]));
        assert!(typed_vector(&ints, &LogicalType::DATE, 2).is_none());
        // milliseconds are scaled, with a range check
        let millis: ArrayRef = Arc::new(TimestampMillisecondArray::from(vec![1, 2]));
        assert!(typed_vector(&millis, &LogicalType::TIMESTAMP, 2).is_none());
        // fewer rows than the array has
        assert!(typed_vector(&ints, &LogicalType::INTEGER, 1).is_none());
    }
}
