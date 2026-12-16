//! PintailDB types, rows and errors as the Postgres wire protocol carries them.
//!
//! Booleans, integers, floats, VARCHAR, BLOB, dates, times, timestamps, intervals, decimals and UUIDs go as their
//! Postgres types, read straight from the chunk's typed vectors ([`crate::pgtypes`] for the ones without a Rust type
//! of their own). The other types (lists, structs, maps, TIME WITH TIME ZONE, ...) go as `text`, the way PintailDB
//! prints them.

use crate::pgtypes::{self, Cell};
use pgwire::api::Type;
use pgwire::api::portal::{Format, Portal};
use pgwire::api::results::{DataRowEncoder, FieldInfo};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use pgwire::messages::data::DataRow;
use pintaildb::{DataChunk, Date, ErrorKind, Interval, LogicalType, LogicalTypeId, Time, Timestamp, Value};
use std::sync::Arc;

/// How a column's values are read and sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    F32,
    F64,
    Text,
    Bytes,
    Date,
    /// TIME, in microseconds
    Time,
    /// TIME_NS, in nanoseconds
    TimeNs,
    /// a TIMESTAMP of the unit in microseconds: 1_000_000 for TIMESTAMP_S, 1000 for _MS, 1 for TIMESTAMP
    Timestamp(i64),
    /// TIMESTAMP_NS
    TimestampNs,
    TimestampTz,
    TimestampTzNs,
    Interval,
    /// a DECIMAL stored in `bytes`-byte integers, with its scale
    Decimal {
        bytes: u8,
        scale: u8,
    },
    U64,
    I128,
    U128,
    Uuid,
    /// any other type, as its text
    Other,
}

fn kind(ty: &LogicalType) -> Kind {
    use LogicalTypeId::*;
    match ty.id() {
        Boolean => Kind::Bool,
        TinyInt => Kind::I8,
        SmallInt => Kind::I16,
        Integer => Kind::I32,
        BigInt => Kind::I64,
        UTinyInt => Kind::U8,
        USmallInt => Kind::U16,
        UInteger => Kind::U32,
        Float => Kind::F32,
        Double => Kind::F64,
        Varchar => Kind::Text,
        Blob => Kind::Bytes,
        Date => Kind::Date,
        Time => Kind::Time,
        TimeNs => Kind::TimeNs,
        TimestampSec => Kind::Timestamp(1_000_000),
        TimestampMs => Kind::Timestamp(1000),
        Timestamp => Kind::Timestamp(1),
        TimestampNs => Kind::TimestampNs,
        TimestampTz => Kind::TimestampTz,
        TimestampTzNs => Kind::TimestampTzNs,
        Interval => Kind::Interval,
        Decimal => match ty.decimal_properties() {
            Some((width, scale)) => Kind::Decimal {
                bytes: match width {
                    0..=4 => 2,
                    5..=9 => 4,
                    10..=18 => 8,
                    _ => 16,
                },
                scale,
            },
            None => Kind::Other,
        },
        UBigInt => Kind::U64,
        HugeInt => Kind::I128,
        UHugeInt => Kind::U128,
        Uuid => Kind::Uuid,
        _ => Kind::Other,
    }
}

/// The Postgres type a column of `ty` is sent as.
pub fn pg_type(ty: &LogicalType) -> Type {
    match kind(ty) {
        Kind::Bool => Type::BOOL,
        Kind::I8 | Kind::I16 | Kind::U8 => Type::INT2,
        Kind::I32 | Kind::U16 => Type::INT4,
        Kind::I64 | Kind::U32 => Type::INT8,
        Kind::F32 => Type::FLOAT4,
        Kind::F64 => Type::FLOAT8,
        Kind::Text => Type::VARCHAR,
        Kind::Bytes => Type::BYTEA,
        Kind::Date => Type::DATE,
        Kind::Time | Kind::TimeNs => Type::TIME,
        Kind::Timestamp(_) | Kind::TimestampNs => Type::TIMESTAMP,
        Kind::TimestampTz | Kind::TimestampTzNs => Type::TIMESTAMPTZ,
        Kind::Interval => Type::INTERVAL,
        Kind::Decimal { .. } | Kind::U64 | Kind::I128 | Kind::U128 => Type::NUMERIC,
        Kind::Uuid => Type::UUID,
        Kind::Other => Type::TEXT,
    }
}

/// Microseconds of a timestamp in `unit` microseconds, keeping ±infinity (`±i64::MAX` in every unit).
fn to_micros(value: i64, unit: i64) -> i64 {
    if value == i64::MAX || value == -i64::MAX {
        value
    } else {
        value.saturating_mul(unit)
    }
}

/// Microseconds of a nanosecond timestamp, keeping ±infinity.
fn nanos_to_micros(value: i64) -> i64 {
    if value == i64::MAX || value == -i64::MAX {
        value
    } else {
        value.div_euclid(1000)
    }
}

/// The row description of a result.
pub fn fields(names: &[String], types: &[LogicalType], format: &Format) -> Vec<FieldInfo> {
    names
        .iter()
        .zip(types)
        .enumerate()
        .map(|(index, (name, ty))| FieldInfo::new(name.clone(), None, None, pg_type(ty), format.format_for(index)))
        .collect()
}

/// The rows of `chunk` as `DataRow` messages of `schema`.
pub fn rows(chunk: &mut DataChunk, schema: &Arc<Vec<FieldInfo>>) -> PgWireResult<Vec<DataRow>> {
    chunk.flatten();
    let kinds: Vec<Kind> = chunk
        .columns()
        .iter()
        .map(|column| kind(column.logical_type()))
        .collect();
    let mut encoder = DataRowEncoder::new(schema.clone());
    let mut rows = Vec::with_capacity(chunk.len());
    for row in 0..chunk.len() {
        for (index, kind) in kinds.iter().enumerate() {
            let column = chunk.column(index);
            if !column.is_valid(row) {
                encoder.encode_field(&None::<i32>)?;
                continue;
            }
            match kind {
                Kind::Bool => encoder.encode_field(&column.data::<bool>()[row])?,
                Kind::I8 => encoder.encode_field(&i16::from(column.data::<i8>()[row]))?,
                Kind::I16 => encoder.encode_field(&column.data::<i16>()[row])?,
                Kind::I32 => encoder.encode_field(&column.data::<i32>()[row])?,
                Kind::I64 => encoder.encode_field(&column.data::<i64>()[row])?,
                Kind::U8 => encoder.encode_field(&i16::from(column.data::<u8>()[row]))?,
                Kind::U16 => encoder.encode_field(&i32::from(column.data::<u16>()[row]))?,
                Kind::U32 => encoder.encode_field(&i64::from(column.data::<u32>()[row]))?,
                Kind::F32 => encoder.encode_field(&column.data::<f32>()[row])?,
                Kind::F64 => encoder.encode_field(&column.data::<f64>()[row])?,
                Kind::Text => {
                    let bytes = column.str_at(row).unwrap_or_default();
                    encoder.encode_field(&String::from_utf8_lossy(bytes).as_ref())?;
                }
                Kind::Bytes => encoder.encode_field(&column.str_at(row).unwrap_or_default())?,
                Kind::Date => encoder.encode_field(&Cell::Date(column.data::<Date>()[row].0))?,
                Kind::Time => encoder.encode_field(&Cell::Time(column.data::<Time>()[row].0))?,
                Kind::TimeNs => encoder.encode_field(&Cell::Time(column.data::<i64>()[row].div_euclid(1000)))?,
                Kind::Timestamp(unit) => {
                    encoder.encode_field(&Cell::Timestamp(to_micros(column.data::<i64>()[row], *unit)))?
                }
                Kind::TimestampNs => {
                    encoder.encode_field(&Cell::Timestamp(nanos_to_micros(column.data::<i64>()[row])))?
                }
                Kind::TimestampTz => encoder.encode_field(&Cell::TimestampTz(column.data::<Timestamp>()[row].0))?,
                Kind::TimestampTzNs => {
                    encoder.encode_field(&Cell::TimestampTz(nanos_to_micros(column.data::<i64>()[row])))?
                }
                Kind::Interval => {
                    let Interval { months, days, micros } = column.data::<Interval>()[row];
                    encoder.encode_field(&Cell::Interval { months, days, micros })?
                }
                Kind::Decimal { bytes, scale } => {
                    let unscaled = match bytes {
                        2 => i128::from(column.data::<i16>()[row]),
                        4 => i128::from(column.data::<i32>()[row]),
                        8 => i128::from(column.data::<i64>()[row]),
                        _ => column.data::<i128>()[row],
                    };
                    encoder.encode_field(&Cell::Numeric {
                        unscaled,
                        scale: *scale,
                    })?
                }
                Kind::U64 => encoder.encode_field(&Cell::Numeric {
                    unscaled: i128::from(column.data::<u64>()[row]),
                    scale: 0,
                })?,
                Kind::I128 => encoder.encode_field(&Cell::Numeric {
                    unscaled: column.data::<i128>()[row],
                    scale: 0,
                })?,
                Kind::U128 => encoder.encode_field(&Cell::BigNumeric(column.data::<u128>()[row]))?,
                // stored with the top bit flipped, so signed order is UUID order
                Kind::Uuid => encoder.encode_field(&Cell::Uuid((column.data::<i128>()[row] as u128) ^ (1 << 127)))?,
                // the types sent as text are read a value at a time, as their text needs the value
                Kind::Other => encoder.encode_field(&text_of(&chunk.get_value(index, row)).as_str())?,
            }
        }
        rows.push(encoder.take_row());
    }
    Ok(rows)
}

fn text_of(value: &Value) -> String {
    value.try_to_string().unwrap_or_default()
}

/// The Postgres type of a parameter of type `ty`: one the client can send. Types sent as text take their text.
pub fn parameter_type(ty: Option<&LogicalType>) -> Type {
    match ty {
        Some(ty) if kind(ty) != Kind::Other => pg_type(ty),
        _ => Type::TEXT,
    }
}

/// The values of a portal's parameters, decoded by the types of its statement.
pub fn parameters<S: Clone>(portal: &Portal<S>, types: &[Type]) -> PgWireResult<Vec<Value>> {
    (0..portal.parameter_len())
        .map(|index| {
            let ty = portal
                .statement
                .parameter_types
                .get(index)
                .cloned()
                .flatten()
                .or_else(|| types.get(index).cloned())
                .unwrap_or(Type::TEXT);
            parameter(portal, index, &ty)
        })
        .collect()
}

fn parameter<S: Clone>(portal: &Portal<S>, index: usize, ty: &Type) -> PgWireResult<Value> {
    let null = || Value::null(LogicalType::SQLNULL);
    // the types without a Rust type of their own, sent in binary: read from their bytes
    let raw = portal.parameters.get(index).and_then(Option::as_deref);
    if let Some(bytes) = raw.filter(|_| portal.parameter_format.is_binary(index)) {
        let invalid =
            || PgWireError::FailedToParseParameter(format!("a binary {ty} parameter of {} bytes", bytes.len()).into());
        let fixed = |n: usize| bytes.get(..n).filter(|_| bytes.len() == n).ok_or_else(invalid);
        let i32_at = |at: usize| i32::from_be_bytes(bytes[at..at + 4].try_into().unwrap_or_default());
        let i64_at = |at: usize| i64::from_be_bytes(bytes[at..at + 8].try_into().unwrap_or_default());
        match *ty {
            Type::DATE => {
                fixed(4)?;
                return Ok(Value::date(Date(pgtypes::date_from_binary(i32_at(0)))));
            }
            Type::TIME => {
                fixed(8)?;
                return Ok(Value::time(Time(i64_at(0))));
            }
            Type::TIMESTAMP => {
                fixed(8)?;
                return Ok(Value::timestamp(Timestamp(pgtypes::timestamp_from_binary(i64_at(0)))));
            }
            Type::TIMESTAMPTZ => {
                fixed(8)?;
                return Ok(Value::timestamp_tz(Timestamp(pgtypes::timestamp_from_binary(i64_at(
                    0,
                )))));
            }
            Type::INTERVAL => {
                fixed(16)?;
                return Ok(Value::interval(Interval {
                    micros: i64_at(0),
                    days: i32_at(8),
                    months: i32_at(12),
                }));
            }
            Type::UUID => {
                let bytes: [u8; 16] = fixed(16)?.try_into().map_err(|_| invalid())?;
                return Ok(Value::uuid((u128::from_be_bytes(bytes) ^ (1 << 127)) as i128));
            }
            // PintailDB casts the number's text to the parameter's DECIMAL
            Type::NUMERIC => {
                return pgtypes::numeric_text(bytes)
                    .map(Value::varchar)
                    .map_err(|error| PgWireError::FailedToParseParameter(error.into()));
            }
            _ => {}
        }
    }
    Ok(match *ty {
        Type::BOOL => portal.parameter::<bool>(index, ty)?.map_or_else(null, Value::boolean),
        Type::INT2 => portal.parameter::<i16>(index, ty)?.map_or_else(null, Value::smallint),
        Type::INT4 => portal.parameter::<i32>(index, ty)?.map_or_else(null, Value::integer),
        Type::INT8 => portal.parameter::<i64>(index, ty)?.map_or_else(null, Value::bigint),
        Type::FLOAT4 => portal.parameter::<f32>(index, ty)?.map_or_else(null, Value::float),
        Type::FLOAT8 => portal.parameter::<f64>(index, ty)?.map_or_else(null, Value::double),
        Type::BYTEA => portal.parameter::<Vec<u8>>(index, ty)?.map_or_else(null, Value::blob),
        // text, and any type the client names that is not one of the above: its text, which PintailDB casts to the
        // parameter's type
        _ => portal
            .parameter::<String>(index, &Type::TEXT)?
            .map_or_else(null, Value::varchar),
    })
}

/// The SQLSTATE of a PintailDB error, as close as Postgres has one.
pub fn sqlstate(kind: ErrorKind) -> &'static str {
    use ErrorKind::*;
    match kind {
        Parser | Syntax => "42601",
        Catalog => "42P01",
        Binder => "42703",
        MismatchType | InvalidType | UnknownType => "42804",
        Conversion => "22P02",
        OutOfRange | Decimal => "22003",
        DivideByZero => "22012",
        Constraint => "23000",
        Transaction => "25000",
        Serialization => "40001",
        Interrupt => "57014",
        OutOfMemory => "53200",
        Permission => "42501",
        NotImplemented => "0A000",
        InvalidInput | Invalid | ParameterNotResolved | ParameterNotAllowed => "22023",
        Io => "58030",
        Settings | InvalidConfiguration => "F0000",
        _ => "XX000",
    }
}

/// A PintailDB error as the client sees it.
pub fn error(error: &pintaildb::Error) -> PgWireError {
    PgWireError::UserError(Box::new(error_info(error)))
}

pub fn error_info(error: &pintaildb::Error) -> ErrorInfo {
    // a database at its storage quota: disk_full, as Postgres says when it can't extend a file
    let code = if crate::quota::is_quota_error(error) {
        "53100"
    } else {
        sqlstate(error.kind)
    };
    ErrorInfo::new("ERROR".to_string(), code.to_string(), error.to_string())
}

/// An error of the server, not of a query.
pub fn server_error(code: &str, message: impl Into<String>) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "FATAL".to_string(),
        code.to_string(),
        message.into(),
    )))
}

/// An error of one query that the server, not PintailDB, raises, such as waiting too long for its turn; the session
/// goes on.
pub fn query_error(code: &str, message: impl Into<String>) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".to_string(),
        code.to_string(),
        message.into(),
    )))
}

/// Text format for every column, as the simple query protocol sends.
pub fn text_format() -> Format {
    Format::UnifiedText
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_map_to_postgres() {
        assert_eq!(pg_type(&LogicalType::BIGINT), Type::INT8);
        assert_eq!(pg_type(&LogicalType::INTEGER), Type::INT4);
        assert_eq!(pg_type(&LogicalType::DATE), Type::DATE);
        assert_eq!(pg_type(&LogicalType::decimal(10, 2)), Type::NUMERIC);
        assert_eq!(pg_type(&LogicalType::UUID), Type::UUID);
        assert_eq!(parameter_type(Some(&LogicalType::DATE)), Type::DATE);
        assert_eq!(pg_type(&LogicalType::list(LogicalType::INTEGER)), Type::TEXT);
        assert_eq!(parameter_type(None), Type::TEXT);
    }

    #[test]
    fn errors_get_their_sqlstate() {
        assert_eq!(sqlstate(ErrorKind::Interrupt), "57014");
        assert_eq!(sqlstate(ErrorKind::Catalog), "42P01");
        assert_eq!(sqlstate(ErrorKind::Fatal), "XX000");
    }
}
