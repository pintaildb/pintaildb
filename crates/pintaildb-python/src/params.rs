//! Python parameters to SQL values: constants for prepared statements, so `Value` is right here.

use crate::error;
use crate::pytypes::{PyTypes, days_from_civil};
use pintaildb::{Date, Interval, LogicalType, Time, Timestamp, Value};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// A Python object as the SQL value it stands for.
pub fn to_value(t: &PyTypes<'_>, obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    let py = t.py;
    if obj.is_none() {
        return Ok(Value::sql_null());
    }
    // bool before int: `True` is an int too
    if obj.is_instance_of::<PyBool>() {
        return Ok(Value::boolean(obj.extract()?));
    }
    if obj.is_instance_of::<PyInt>() {
        if let Ok(v) = obj.extract::<i64>() {
            return Ok(Value::bigint(v));
        }
        if let Ok(v) = obj.extract::<i128>() {
            return Ok(Value::hugeint(v));
        }
        if let Ok(v) = obj.extract::<u128>() {
            return Ok(Value::uhugeint(v));
        }
        return Err(error::raise(
            py,
            "OutOfRangeException",
            format!("{obj} does not fit in a UHUGEINT or HUGEINT"),
        ));
    }
    if obj.is_instance_of::<PyFloat>() {
        return Ok(Value::double(obj.extract()?));
    }
    if obj.is_instance_of::<PyString>() {
        return Ok(Value::varchar(obj.extract::<String>()?));
    }
    if obj.is_instance_of::<PyBytes>() || obj.is_instance_of::<PyByteArray>() {
        return Ok(Value::blob(obj.extract::<Vec<u8>>()?));
    }
    if obj.is_instance(&t.decimal)? {
        return decimal(t, obj);
    }
    // datetime before date: a datetime is a date too
    if obj.is_instance(&t.datetime)? {
        return datetime(t, obj);
    }
    if obj.is_instance(&t.date)? {
        return Ok(Value::date(Date(days(obj)? as i32)));
    }
    if obj.is_instance(&t.time)? {
        return Ok(Value::time(Time(time_micros(obj)?)));
    }
    if obj.is_instance(&t.timedelta)? {
        let days: i32 = obj.getattr("days")?.extract()?;
        let seconds: i64 = obj.getattr("seconds")?.extract()?;
        let micros: i64 = obj.getattr("microseconds")?.extract()?;
        return Ok(Value::interval(Interval {
            months: 0,
            days,
            micros: seconds * 1_000_000 + micros,
        }));
    }
    if obj.is_instance(&t.uuid)? {
        let text: String = obj.str()?.extract()?;
        return cast(py, &Value::varchar(text), &LogicalType::UUID);
    }
    if obj.is_instance_of::<PyList>() || obj.is_instance_of::<PyTuple>() {
        let items = obj
            .try_iter()?
            .map(|item| to_value(t, &item?))
            .collect::<PyResult<Vec<_>>>()?;
        return list(py, items);
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut fields = Vec::with_capacity(dict.len());
        for (key, item) in dict.iter() {
            let name: String = key.str()?.extract()?;
            fields.push((name, to_value(t, &item)?));
        }
        return Ok(Value::struct_value(fields));
    }
    let type_name = obj.get_type().name()?;
    Err(error::not_supported(
        py,
        format!("parameters of type {type_name} are not supported"),
    ))
}

fn cast(py: Python<'_>, value: &Value, ty: &LogicalType) -> PyResult<Value> {
    pintaildb::cast_value(value, ty).map_err(|e| error::engine(py, &e, None))
}

/// A LIST of `items`, typed by its first item that isn't NULL; the other items are cast to that type.
fn list(py: Python<'_>, items: Vec<Value>) -> PyResult<Value> {
    let child = items
        .iter()
        .map(Value::logical_type)
        .find(|ty| **ty != LogicalType::SQLNULL)
        .cloned()
        .unwrap_or(LogicalType::SQLNULL);
    let items = items
        .into_iter()
        .map(|item| {
            if item.logical_type() == &child {
                Ok(item)
            } else if item.is_null() {
                Ok(Value::null(child.clone()))
            } else {
                cast(py, &item, &child)
            }
        })
        .collect::<PyResult<Vec<_>>>()?;
    Value::list(child, items).map_err(|e| error::engine(py, &e, None))
}

/// A `decimal.Decimal` as a DECIMAL, or a DOUBLE when it has more than 38 digits or isn't finite.
fn decimal(t: &PyTypes<'_>, obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    let as_double = || -> PyResult<Value> { Ok(Value::double(obj.call_method0("__float__")?.extract()?)) };
    if !obj.call_method0("is_finite")?.extract::<bool>()? {
        return as_double();
    }
    let parts = obj.call_method0("as_tuple")?;
    let negative: i64 = parts.get_item(0)?.extract()?;
    let digits: Vec<u8> = parts.get_item(1)?.extract()?;
    let exponent: i64 = parts.get_item(2)?.extract()?;
    let mut unscaled: i128 = 0;
    let mut width = 0u32;
    for digit in digits
        .iter()
        .copied()
        .chain(std::iter::repeat_n(0, exponent.max(0) as usize))
    {
        if unscaled != 0 || digit != 0 {
            width += 1;
        }
        unscaled = match unscaled.checked_mul(10).and_then(|v| v.checked_add(i128::from(digit))) {
            Some(v) => v,
            None => return as_double(),
        };
    }
    let scale = (-exponent).max(0) as u32;
    let width = width.max(scale).max(1);
    if width > 38 {
        return as_double();
    }
    if negative != 0 {
        unscaled = -unscaled;
    }
    Value::decimal(unscaled, width as u8, scale as u8).map_err(|e| error::engine(t.py, &e, None))
}

fn days(obj: &Bound<'_, PyAny>) -> PyResult<i64> {
    let year: i64 = obj.getattr("year")?.extract()?;
    let month: i64 = obj.getattr("month")?.extract()?;
    let day: i64 = obj.getattr("day")?.extract()?;
    Ok(days_from_civil(year, month, day))
}

fn time_micros(obj: &Bound<'_, PyAny>) -> PyResult<i64> {
    let hour: i64 = obj.getattr("hour")?.extract()?;
    let minute: i64 = obj.getattr("minute")?.extract()?;
    let second: i64 = obj.getattr("second")?.extract()?;
    let micro: i64 = obj.getattr("microsecond")?.extract()?;
    Ok(((hour * 60 + minute) * 60 + second) * 1_000_000 + micro)
}

/// A naive `datetime` as a TIMESTAMP; an aware one as a TIMESTAMP WITH TIME ZONE, at its instant.
fn datetime(t: &PyTypes<'_>, obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    if obj.getattr("tzinfo")?.is_none() {
        return Ok(Value::timestamp(Timestamp(
            days(obj)? * MICROS_PER_DAY + time_micros(obj)?,
        )));
    }
    let utc = obj.call_method1("astimezone", (&t.utc,))?;
    Ok(Value::timestamp_tz(Timestamp(
        days(&utc)? * MICROS_PER_DAY + time_micros(&utc)?,
    )))
}
