//! The parameters of a query, as `js/values.js` writes them.

use pintaildb::{Result, Timestamp, Value};
use serde_json::Value as Json;

use crate::invalid;

/// A parameter: `null`, `true`, a number or a text as JSON has it, and what JSON has no form for as an object of one
/// member, `{"bigint": "123"}`, `{"bytes": "ab01"}`, `{"date": microseconds since 1970}` or `{"number": "NaN"}`.
pub fn value(json: &Json) -> Result<Value> {
    match json {
        Json::Null => Ok(Value::null(pintaildb::LogicalType::SQLNULL)),
        Json::Bool(value) => Ok(Value::boolean(*value)),
        Json::String(text) => Ok(Value::varchar(text.as_str())),
        Json::Number(number) => Ok(match number.as_i64() {
            Some(whole) => i32::try_from(whole).map_or_else(|_| Value::bigint(whole), Value::integer),
            None => Value::double(number.as_f64().ok_or_else(|| invalid("a number is out of range"))?),
        }),
        Json::Object(members) => {
            let (kind, value) = members.iter().next().ok_or_else(|| invalid("an empty parameter"))?;
            tagged(kind, value).ok_or_else(|| invalid(format!("no parameter can be {json}")))
        }
        Json::Array(_) => Err(invalid("a list cannot be a parameter")),
    }
}

fn tagged(kind: &str, value: &Json) -> Option<Value> {
    match kind {
        "bigint" => {
            let whole: i128 = value.as_str()?.parse().ok()?;
            Some(i64::try_from(whole).map_or_else(|_| Value::hugeint(whole), Value::bigint))
        }
        "bytes" => bytes_of(value.as_str()?).map(Value::blob),
        "date" => value.as_i64().map(|micros| Value::timestamp(Timestamp(micros))),
        "number" => value.as_str()?.parse().ok().map(Value::double),
        _ => None,
    }
}

fn bytes_of(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) || !hex.is_ascii() {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
        .collect()
}
