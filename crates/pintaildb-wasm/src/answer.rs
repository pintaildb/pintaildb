//! A result as JSON, for `js/values.js` to make rows of.

use std::io::Write;

use pintaildb::{Error, ErrorKind, LogicalType, LogicalTypeId, QueryResult, Result, Value};
use pintaildb_common::value::ValueData;
use serde_json::{Value as Json, json};

/// `{"names", "types", "kinds", "rows", "columns"}`: `kinds` says how the values of each column are written, and
/// `columns` has the values of each column. For a large result the Arrow answer is the faster one.
pub fn rows(result: &QueryResult) -> Result<Vec<u8>> {
    let kinds: Vec<Kind> = result.types.iter().map(Kind::of).collect();
    let mut columns: Vec<Vec<u8>> = vec![Vec::new(); kinds.len()];
    let mut rows = 0;
    for chunk in result.collection.chunks() {
        let chunk = chunk?;
        for (index, (kind, out)) in kinds.iter().zip(&mut columns).enumerate() {
            for row in 0..chunk.len() {
                if !out.is_empty() {
                    out.push(b',');
                }
                kind.write(&chunk.get_value(index, row), out)?;
            }
        }
        rows += chunk.len();
    }
    let types: Vec<String> = result.types.iter().map(ToString::to_string).collect();
    let kinds: Vec<Json> = kinds.iter().map(Kind::json).collect();
    let head = json!({ "names": result.names, "types": types, "kinds": kinds, "rows": rows }).to_string();
    let mut out = Vec::with_capacity(head.len() + 16 + columns.iter().map(|c| c.len() + 3).sum::<usize>());
    // the members of `head`, without its closing bracket
    out.extend_from_slice(&head.as_bytes()[..head.len() - 1]);
    out.extend_from_slice(b",\"columns\":[");
    for (index, column) in columns.into_iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.push(b'[');
        out.extend_from_slice(&column);
        out.push(b']');
    }
    out.extend_from_slice(b"]}");
    Ok(out)
}

/// How values of a type are written.
enum Kind {
    /// a JSON number; one that JSON has no form for as text
    Number,
    Bool,
    /// a whole number as text, as JavaScript's numbers are exact up to 2^53 only
    BigInt,
    /// the text SQL shows
    Text,
    /// two hexadecimal digits for each byte
    Bytes,
    List(Box<Kind>),
    /// the members' values in order
    Struct(Vec<(String, Kind)>),
    /// a list of `[key, value]`
    Map(Box<(Kind, Kind)>),
}

impl Kind {
    fn of(ty: &LogicalType) -> Self {
        use LogicalTypeId as Id;
        match ty.id() {
            Id::Boolean => Self::Bool,
            Id::TinyInt | Id::SmallInt | Id::Integer | Id::UTinyInt | Id::USmallInt | Id::UInteger => Self::Number,
            Id::Float | Id::Double => Self::Number,
            Id::BigInt | Id::UBigInt | Id::HugeInt | Id::UHugeInt => Self::BigInt,
            Id::Blob => Self::Bytes,
            Id::List | Id::Array => ty
                .child_type()
                .map_or(Self::Text, |child| Self::List(Box::new(Self::of(child)))),
            Id::Struct => Self::Struct(
                ty.struct_children()
                    .iter()
                    .map(|(name, child)| (name.clone(), Self::of(child)))
                    .collect(),
            ),
            Id::Map => match ty.child_type().map(LogicalType::struct_children) {
                Some([(_, key), (_, value)]) => Self::Map(Box::new((Self::of(key), Self::of(value)))),
                _ => Self::Text,
            },
            _ => Self::Text,
        }
    }

    fn json(&self) -> Json {
        match self {
            Self::Number => "number".into(),
            Self::Bool => "bool".into(),
            Self::BigInt => "bigint".into(),
            Self::Text => "text".into(),
            Self::Bytes => "bytes".into(),
            Self::List(child) => json!({ "list": child.json() }),
            Self::Struct(members) => {
                let members: Vec<Json> = members.iter().map(|(name, kind)| json!([name, kind.json()])).collect();
                json!({ "struct": members })
            }
            Self::Map(kinds) => json!({ "map": [kinds.0.json(), kinds.1.json()] }),
        }
    }

    fn write(&self, value: &Value, out: &mut Vec<u8>) -> Result<()> {
        if value.is_null() {
            out.extend_from_slice(b"null");
            return Ok(());
        }
        match (self, value.data()) {
            (Self::Number, ValueData::Float(number)) if number.is_finite() => json_of(number, out),
            (Self::Number, ValueData::Double(number)) if number.is_finite() => json_of(number, out),
            (Self::Number, ValueData::Float(number)) => json_of(not_finite(f64::from(*number)), out),
            (Self::Number, ValueData::Double(number)) => json_of(not_finite(*number), out),
            (Self::Number | Self::Bool, _) => plain(value, out),
            (Self::Bytes, ValueData::Bytes(bytes)) => {
                out.push(b'"');
                for byte in bytes {
                    write!(out, "{byte:02x}").map_err(|error| failed(&error))?;
                }
                out.push(b'"');
                Ok(())
            }
            (Self::List(child), ValueData::List(items)) => each(items.iter().map(|item| (&**child, item)), out),
            (Self::Struct(members), ValueData::Struct(items)) => {
                each(members.iter().map(|(_, kind)| kind).zip(items), out)
            }
            (Self::Map(kinds), ValueData::List(entries)) => {
                out.push(b'[');
                for (index, entry) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(b',');
                    }
                    let ValueData::Struct(pair) = entry.data() else {
                        return Err(failed(&"a MAP entry has no key"));
                    };
                    each([&kinds.0, &kinds.1].into_iter().zip(pair), out)?;
                }
                out.push(b']');
                Ok(())
            }
            _ => json_of(&value.try_to_string()?, out),
        }
    }
}

/// `[...]` of the values, each written as its kind.
fn each<'a>(items: impl Iterator<Item = (&'a Kind, &'a Value)>, out: &mut Vec<u8>) -> Result<()> {
    out.push(b'[');
    for (index, (kind, item)) in items.enumerate() {
        if index > 0 {
            out.push(b',');
        }
        kind.write(item, out)?;
    }
    out.push(b']');
    Ok(())
}

/// The text JavaScript's `Number()` reads.
fn not_finite(number: f64) -> &'static str {
    if number.is_nan() {
        "NaN"
    } else if number > 0.0 {
        "Infinity"
    } else {
        "-Infinity"
    }
}

fn plain(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    out.extend_from_slice(value.try_to_string()?.as_bytes());
    Ok(())
}

fn json_of(value: impl serde::Serialize, out: &mut Vec<u8>) -> Result<()> {
    serde_json::to_writer(out, &value).map_err(|error| failed(&error))
}

fn failed(error: &dyn std::fmt::Display) -> Error {
    Error::new(ErrorKind::Conversion, error.to_string())
}
