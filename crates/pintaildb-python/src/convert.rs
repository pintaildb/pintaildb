//! Result columns, as Arrow arrays, to Python objects (`fetchone` / `fetchall`). The Arrow arrays come from the
//! result's typed vectors (`pintaildb::chunk_batch`); the SQL type decides the Python type, since some SQL types share
//! an Arrow type (HUGEINT and DECIMAL(38, 0), VARCHAR and UUID).

use crate::pytypes::{PyTypes, civil_from_days};
use pintaildb::arrow::array::{Array, AsArray};
use pintaildb::arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type,
    IntervalMonthDayNanoType, Time64MicrosecondType, Time64NanosecondType, TimeUnit, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type,
    UInt64Type,
};
use pintaildb::arrow::util::display::{ArrayFormatter, FormatOptions};
use pintaildb::{LogicalType, LogicalTypeId};
use pyo3::IntoPyObjectExt;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Every row of `array`, a column of SQL type `ty`, as Python objects.
pub fn column(t: &PyTypes<'_>, ty: &LogicalType, array: &dyn Array) -> PyResult<Vec<Py<PyAny>>> {
    let py = t.py;
    let rows = array.len();
    macro_rules! primitive {
        ($arrow:ty) => {{
            let values = array.as_primitive::<$arrow>();
            (0..rows)
                .map(|i| {
                    if values.is_null(i) {
                        Ok(py.None())
                    } else {
                        values.value(i).into_py_any(py)
                    }
                })
                .collect()
        }};
    }
    // the common types a column at a time; the rest a value at a time
    match ty.id() {
        LogicalTypeId::Boolean => {
            let values = array.as_boolean();
            (0..rows)
                .map(|i| {
                    if values.is_null(i) {
                        Ok(py.None())
                    } else {
                        values.value(i).into_py_any(py)
                    }
                })
                .collect()
        }
        LogicalTypeId::TinyInt => primitive!(Int8Type),
        LogicalTypeId::SmallInt => primitive!(Int16Type),
        LogicalTypeId::Integer => primitive!(Int32Type),
        LogicalTypeId::BigInt => primitive!(Int64Type),
        LogicalTypeId::UTinyInt => primitive!(UInt8Type),
        LogicalTypeId::USmallInt => primitive!(UInt16Type),
        LogicalTypeId::UInteger => primitive!(UInt32Type),
        LogicalTypeId::UBigInt => primitive!(UInt64Type),
        LogicalTypeId::Float => primitive!(Float32Type),
        LogicalTypeId::Double => primitive!(Float64Type),
        LogicalTypeId::Varchar if matches!(array.data_type(), DataType::Utf8) => {
            let values = array.as_string::<i32>();
            (0..rows)
                .map(|i| {
                    if values.is_null(i) {
                        Ok(py.None())
                    } else {
                        values.value(i).into_py_any(py)
                    }
                })
                .collect()
        }
        _ => (0..rows).map(|i| value(t, ty, array, i)).collect(),
    }
}

/// Row `i` of `array`, a column of SQL type `ty`, as a Python object.
pub fn value(t: &PyTypes<'_>, ty: &LogicalType, array: &dyn Array, i: usize) -> PyResult<Py<PyAny>> {
    let py = t.py;
    if array.is_null(i) && ty.id() != LogicalTypeId::Union {
        return Ok(py.None());
    }
    use LogicalTypeId as L;
    match ty.id() {
        L::SqlNull => Ok(py.None()),
        L::Boolean => array.as_boolean().value(i).into_py_any(py),
        L::TinyInt => array.as_primitive::<Int8Type>().value(i).into_py_any(py),
        L::SmallInt => array.as_primitive::<Int16Type>().value(i).into_py_any(py),
        L::Integer => array.as_primitive::<Int32Type>().value(i).into_py_any(py),
        L::BigInt => array.as_primitive::<Int64Type>().value(i).into_py_any(py),
        L::UTinyInt => array.as_primitive::<UInt8Type>().value(i).into_py_any(py),
        L::USmallInt => array.as_primitive::<UInt16Type>().value(i).into_py_any(py),
        L::UInteger => array.as_primitive::<UInt32Type>().value(i).into_py_any(py),
        L::UBigInt => array.as_primitive::<UInt64Type>().value(i).into_py_any(py),
        L::HugeInt => array.as_primitive::<Decimal128Type>().value(i).into_py_any(py),
        // the bits of the UHUGEINT, as a DECIMAL(38, 0)
        L::UHugeInt => (array.as_primitive::<Decimal128Type>().value(i) as u128).into_py_any(py),
        L::Float => array.as_primitive::<Float32Type>().value(i).into_py_any(py),
        L::Double => array.as_primitive::<Float64Type>().value(i).into_py_any(py),
        L::Decimal => {
            let unscaled = array.as_primitive::<Decimal128Type>().value(i);
            let scale = ty.decimal_properties().map_or(0, |(_, s)| s);
            Ok(t.decimal.call1((decimal_text(unscaled, scale),))?.unbind())
        }
        L::Date => date(t, i64::from(array.as_primitive::<Date32Type>().value(i))),
        L::Time | L::TimeTz => time(t, array.as_primitive::<Time64MicrosecondType>().value(i)),
        L::TimeNs => time(
            t,
            array.as_primitive::<Time64NanosecondType>().value(i).div_euclid(1000),
        ),
        L::Timestamp | L::TimestampSec | L::TimestampMs | L::TimestampNs | L::TimestampTz | L::TimestampTzNs => {
            let micros = match array.data_type() {
                DataType::Timestamp(TimeUnit::Second, _) => array
                    .as_primitive::<TimestampSecondType>()
                    .value(i)
                    .saturating_mul(1_000_000),
                DataType::Timestamp(TimeUnit::Millisecond, _) => array
                    .as_primitive::<TimestampMillisecondType>()
                    .value(i)
                    .saturating_mul(1000),
                DataType::Timestamp(TimeUnit::Nanosecond, _) => array
                    .as_primitive::<TimestampNanosecondType>()
                    .value(i)
                    .div_euclid(1000),
                _ => array.as_primitive::<TimestampMicrosecondType>().value(i),
            };
            timestamp(t, micros, matches!(ty.id(), L::TimestampTz | L::TimestampTzNs))
        }
        L::Interval => {
            let v = array.as_primitive::<IntervalMonthDayNanoType>().value(i);
            let days = i64::from(v.months) * 30 + i64::from(v.days);
            let micros = v.nanoseconds.div_euclid(1000);
            Ok(t.timedelta.call1((days, 0, micros))?.unbind())
        }
        L::Blob | L::Bit => match array.data_type() {
            DataType::LargeBinary => Ok(PyBytes::new(py, array.as_binary::<i64>().value(i)).into_any().unbind()),
            _ => Ok(PyBytes::new(py, array.as_binary::<i32>().value(i)).into_any().unbind()),
        },
        L::List => {
            let items = array.as_list::<i32>().value(i);
            list(t, child(ty), items.as_ref())
        }
        L::Array => {
            let items = array.as_fixed_size_list().value(i);
            list(t, child(ty), items.as_ref())
        }
        L::Struct => {
            let fields = array.as_struct();
            let dict = PyDict::new(py);
            for (j, (name, field_ty)) in ty.struct_children().iter().enumerate() {
                dict.set_item(name, value(t, field_ty, fields.column(j).as_ref(), i)?)?;
            }
            Ok(dict.into_any().unbind())
        }
        L::Map => {
            let entries = array.as_map().value(i);
            let entry_ty = child(ty);
            let children = entry_ty.struct_children();
            let (key_ty, value_ty) = (&children[0].1, &children[1].1);
            let dict = PyDict::new(py);
            for row in 0..entries.len() {
                let key = value(t, key_ty, entries.column(0).as_ref(), row)?;
                let item = value(t, value_ty, entries.column(1).as_ref(), row)?;
                dict.set_item(key, item)?;
            }
            Ok(dict.into_any().unbind())
        }
        L::Union => {
            let union = array.as_union();
            let tag = union.type_id(i);
            let member = &ty.struct_children()[1 + tag as usize].1;
            value(t, member, union.child(tag).as_ref(), union.value_offset(i))
        }
        L::Enum => {
            let dictionary = array.as_any_dictionary();
            let key = dictionary.normalized_keys()[i];
            let values = dictionary.values().as_string::<i32>();
            values.value(key).into_py_any(py)
        }
        L::Uuid => Ok(t.uuid.call1((text(array, i)?,))?.unbind()),
        L::Bignum => Ok(py.get_type::<pyo3::types::PyInt>().call1((text(array, i)?,))?.unbind()),
        _ => text(array, i)?.into_py_any(py),
    }
}

static SQLNULL: LogicalType = LogicalType::SQLNULL;

fn child(ty: &LogicalType) -> &LogicalType {
    ty.child_type().unwrap_or(&SQLNULL)
}

fn list(t: &PyTypes<'_>, ty: &LogicalType, items: &dyn Array) -> PyResult<Py<PyAny>> {
    Ok(PyList::new(t.py, column(t, ty, items)?)?.into_any().unbind())
}

/// The text of row `i` of a column Arrow gets as text (UUID, BIGNUM, ...); another Arrow type in its display form.
fn text(array: &dyn Array, i: usize) -> PyResult<String> {
    match array.data_type() {
        DataType::Utf8 => Ok(array.as_string::<i32>().value(i).to_owned()),
        DataType::LargeUtf8 => Ok(array.as_string::<i64>().value(i).to_owned()),
        DataType::Utf8View => Ok(array.as_string_view().value(i).to_owned()),
        _ => {
            let formatter = ArrayFormatter::try_new(array, &FormatOptions::default())
                .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
            Ok(formatter.value(i).to_string())
        }
    }
}

/// An unscaled DECIMAL as the text `decimal.Decimal` reads.
fn decimal_text(unscaled: i128, scale: u8) -> String {
    let digits = unscaled.unsigned_abs().to_string();
    let sign = if unscaled < 0 { "-" } else { "" };
    let scale = usize::from(scale);
    if scale == 0 {
        return format!("{sign}{digits}");
    }
    let digits = format!("{digits:0>width$}", width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    format!("{sign}{whole}.{fraction}")
}

/// A date `days` from 1970-01-01; outside the years `date` holds (`infinity`, ...), `date.max` or `date.min`.
fn date(t: &PyTypes<'_>, days: i64) -> PyResult<Py<PyAny>> {
    let (year, month, day) = civil_from_days(days);
    if year > 9999 {
        return Ok(t.date.getattr("max")?.unbind());
    }
    if year < 1 {
        return Ok(t.date.getattr("min")?.unbind());
    }
    Ok(t.date.call1((year, month, day))?.unbind())
}

fn time(t: &PyTypes<'_>, micros: i64) -> PyResult<Py<PyAny>> {
    // 24:00:00 is a TIME, but not a `datetime.time`
    let micros = micros.clamp(0, MICROS_PER_DAY - 1);
    let (seconds, micro) = (micros / 1_000_000, micros % 1_000_000);
    Ok(t.time
        .call1((seconds / 3600, seconds / 60 % 60, seconds % 60, micro))?
        .unbind())
}

fn timestamp(t: &PyTypes<'_>, micros: i64, utc: bool) -> PyResult<Py<PyAny>> {
    let days = micros.div_euclid(MICROS_PER_DAY);
    let of_day = micros.rem_euclid(MICROS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    // outside the years `datetime` holds (`infinity`, ...): `datetime.max` or `datetime.min`
    if !(1..=9999).contains(&year) {
        let bound = t.datetime.getattr(if year > 9999 { "max" } else { "min" })?;
        if !utc {
            return Ok(bound.unbind());
        }
        let kwargs = PyDict::new(t.py);
        kwargs.set_item("tzinfo", &t.utc)?;
        return Ok(bound.call_method("replace", (), Some(&kwargs))?.unbind());
    }
    let (seconds, micro) = (of_day / 1_000_000, of_day % 1_000_000);
    let args = (year, month, day, seconds / 3600, seconds / 60 % 60, seconds % 60, micro);
    if utc {
        let kwargs = PyDict::new(t.py);
        kwargs.set_item("tzinfo", &t.utc)?;
        let instant = t.datetime.call(args, Some(&kwargs))?;
        let Some(zone) = &t.zone else {
            return Ok(instant.unbind());
        };
        // in the session's zone, as the C++ baseline gives it; a wall time past the years `datetime` holds stays UTC
        match instant.call_method1("astimezone", (zone,)) {
            Ok(local) => Ok(local.unbind()),
            Err(e) if e.is_instance_of::<pyo3::exceptions::PyOverflowError>(t.py) => Ok(instant.unbind()),
            Err(e) => Err(e),
        }
    } else {
        Ok(t.datetime.call1(args)?.unbind())
    }
}

#[cfg(test)]
mod tests {
    use super::decimal_text;

    #[test]
    fn decimal_texts() {
        assert_eq!(decimal_text(12345, 2), "123.45");
        assert_eq!(decimal_text(-5, 3), "-0.005");
        assert_eq!(decimal_text(7, 0), "7");
        assert_eq!(decimal_text(0, 2), "0.00");
    }
}
