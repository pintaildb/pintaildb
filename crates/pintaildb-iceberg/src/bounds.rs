//! Values in Iceberg's single-value binary serialization (the bounds of manifests and data files,
//! `IcebergValue::DeserializeValue`), and partition values as text (`IcebergTransform::PartitionValueToString`).

use pintaildb_common::types::{Date, LogicalType, LogicalTypeId, Time, Timestamp};
use pintaildb_common::value::{Value, ValueData};

/// A bound of type `ty`; NULL where the bytes don't fit it.
pub fn deserialize(bytes: &[u8], ty: &LogicalType) -> Value {
    let int = |n: usize| -> Option<i64> {
        (bytes.len() >= n).then(|| {
            let mut buffer = [0u8; 8];
            buffer[..n].copy_from_slice(&bytes[..n]);
            if n == 4 {
                i64::from(i32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]))
            } else {
                i64::from_le_bytes(buffer)
            }
        })
    };
    let value = match ty.id() {
        LogicalTypeId::Boolean => bytes.first().map(|b| Value::boolean(*b != 0)),
        LogicalTypeId::Integer => int(4).map(|v| Value::integer(v as i32)),
        // a long bound of an int promoted to long has 4 bytes
        LogicalTypeId::BigInt => (if bytes.len() == 4 { int(4) } else { int(8) }).map(Value::bigint),
        LogicalTypeId::Float => {
            (bytes.len() >= 4).then(|| Value::float(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])))
        }
        LogicalTypeId::Double => {
            if bytes.len() == 4 {
                Some(Value::double(f64::from(f32::from_le_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3],
                ]))))
            } else {
                int(8).map(|v| Value::double(f64::from_bits(v as u64)))
            }
        }
        LogicalTypeId::Date => int(4).map(|v| Value::date(Date(v as i32))),
        LogicalTypeId::Time => int(8).map(|v| Value::time(Time(v))),
        LogicalTypeId::Timestamp => int(8).map(|v| Value::timestamp(Timestamp(v))),
        LogicalTypeId::TimestampTz => int(8).map(|v| Value::timestamp_tz(Timestamp(v))),
        LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs => {
            int(8).and_then(|v| Value::new(ty.clone(), ValueData::Int64(v)).ok())
        }
        LogicalTypeId::Varchar => Some(Value::varchar(String::from_utf8_lossy(bytes).into_owned())),
        LogicalTypeId::Blob => Some(Value::blob(bytes.to_vec())),
        LogicalTypeId::Uuid => (bytes.len() == 16).then(|| {
            let mut buffer = [0u8; 16];
            buffer.copy_from_slice(bytes);
            // stored with its first bit flipped, so that UUIDs sort as their text does
            Value::uuid(i128::from_be_bytes(buffer) ^ (1i128 << 127))
        }),
        LogicalTypeId::Decimal => {
            let (width, scale) = ty.decimal_properties().unwrap_or((18, 0));
            if bytes.is_empty() || bytes.len() > 16 {
                None
            } else {
                let negative = bytes[0] & 0x80 != 0;
                let mut buffer = [if negative { 0xFF } else { 0 }; 16];
                buffer[16 - bytes.len()..].copy_from_slice(bytes);
                Value::decimal(i128::from_be_bytes(buffer), width, scale).ok()
            }
        }
        _ => None,
    };
    value.unwrap_or_else(|| Value::null(ty.clone()))
}

/// `IcebergTransform::GetResultType`: what a transform of a column of type `source` gives. `day` gives a date.
pub fn transform_result_type(transform: &str, source: &LogicalType) -> LogicalType {
    match transform_name(transform) {
        "identity" | "truncate" | "void" => source.clone(),
        "day" => LogicalType::DATE,
        _ => LogicalType::INTEGER,
    }
}

/// `IcebergTransform::GetSerializedType`: how the bounds of a transform are serialized. `day` is a date too.
pub fn transform_serialized_type(transform: &str, source: &LogicalType) -> LogicalType {
    transform_result_type(transform, source)
}

/// The transform without its argument: `bucket[16]` is `bucket`.
pub fn transform_name(transform: &str) -> &str {
    transform.split('[').next().unwrap_or(transform)
}

/// `PartitionValueToString`
pub fn partition_value_text(transform: &str, value: &Value) -> String {
    if value.is_null() {
        return "NULL".to_string();
    }
    let number = match value.data() {
        ValueData::Int32(v) => Some(i64::from(*v)),
        ValueData::Int64(v) => Some(*v),
        _ => None,
    };
    match (transform_name(transform), number) {
        ("month", Some(m)) => {
            let year = 1970 + m.div_euclid(12);
            let month = m.rem_euclid(12) + 1;
            format!("{year:04}-{month:02}")
        }
        ("year", Some(y)) => (1970 + y).to_string(),
        ("hour", Some(h)) => Value::timestamp(Timestamp(h * 3_600_000_000))
            .try_to_string()
            .unwrap_or_default(),
        ("day", Some(d)) => Value::date(Date(d as i32)).try_to_string().unwrap_or_default(),
        _ => value.try_to_string().unwrap_or_default(),
    }
}
