//! Leaving out manifests and data files by the WHERE of the query (`IcebergMultiFileList`'s pruning): a filter
//! `column op constant` is run through the transform of each partition field of the column, and compared with
//! the bounds a manifest's partition summary gives, or with the partition value of a data file.
//!
//! The filters come from [`TableUdfBindInput::filters`]: the query applies them anyway, so leaving out only what
//! they surely reject keeps the result the same.

use pintaildb_common::types::{LogicalType, LogicalTypeId as Id};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_core::function::udf::{TableUdfFilter, TableUdfFilterOp as Op};

use crate::bounds;
use crate::manifest;
use crate::metadata::{Field, IcebergType, PartitionSpec, logical_type};

/// A value of a column or partition field, as the transforms and bounds compare them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Int(i128),
    Text(String),
}

fn key(value: &Value) -> Option<Key> {
    let number = match value.data() {
        ValueData::Bool(v) => i128::from(*v),
        ValueData::Int8(v) => i128::from(*v),
        ValueData::Int16(v) => i128::from(*v),
        ValueData::Int32(v) => i128::from(*v),
        ValueData::Int64(v) => i128::from(*v),
        ValueData::Int128(v) => *v,
        ValueData::UInt8(v) => i128::from(*v),
        ValueData::UInt16(v) => i128::from(*v),
        ValueData::UInt32(v) => i128::from(*v),
        ValueData::UInt64(v) => i128::from(*v),
        ValueData::Bytes(bytes) if value.logical_type().id() == Id::Varchar => {
            return std::str::from_utf8(bytes).ok().map(|text| Key::Text(text.to_string()));
        }
        _ => return None,
    };
    Some(Key::Int(number))
}

/// A filter on a top-level column, with its values cast to the column's type.
struct ColumnFilter {
    field_id: i32,
    ty: LogicalType,
    op: Op,
    values: Vec<Value>,
}

/// The filters a scan leaves manifests and files out by.
pub struct Pruner {
    filters: Vec<ColumnFilter>,
}

/// `value` as a value of `ty` that compares with the column as `value` does in the query, or `None` where the
/// cast could change what the comparison gives (another type the comparison would cast the column to, a time
/// zone, a collation).
fn column_value(value: &Value, ty: &LogicalType, collated: bool) -> Option<Value> {
    let from = value.logical_type();
    let numeric = |t: &LogicalType| {
        matches!(
            t.id(),
            Id::TinyInt
                | Id::SmallInt
                | Id::Integer
                | Id::BigInt
                | Id::HugeInt
                | Id::UTinyInt
                | Id::USmallInt
                | Id::UInteger
                | Id::UBigInt
                | Id::Decimal
        )
    };
    let castable = match ty.id() {
        Id::Varchar => from.id() == Id::Varchar && !collated,
        // the session's time zone takes part in casts to and from it
        Id::TimestampTz | Id::TimestampTzNs => from == ty,
        _ if from.id() == Id::Varchar => true,
        _ if numeric(ty) => numeric(from),
        Id::Date | Id::Timestamp | Id::TimestampNs => {
            matches!(from.id(), Id::Date | Id::Timestamp | Id::TimestampNs)
        }
        _ => from == ty,
    };
    if !castable {
        return None;
    }
    if from == ty {
        return Some(value.clone());
    }
    let cast = pintaildb_core::function::cast::cast_value(value, ty).ok()?;
    // the cast must lose nothing: `int_column < 5.5` compares as decimals
    let back = pintaildb_core::function::cast::cast_value(&cast, from).ok()?;
    (back == *value).then_some(cast)
}

impl Pruner {
    /// The filters of `filters` on top-level columns of `fields` (named `names`) whose values cast to the
    /// columns' types without changing what they compare as. `collated`: strings compare by a collation.
    pub fn new(filters: &[TableUdfFilter], fields: &[Field], names: &[String], collated: bool) -> Self {
        let mut result = Vec::new();
        for filter in filters {
            let Some(at) = names.iter().position(|name| name.eq_ignore_ascii_case(&filter.column)) else {
                continue;
            };
            let field = &fields[at];
            let IcebergType::Primitive(_) = &field.ty else {
                continue;
            };
            let Ok(ty) = logical_type(&field.ty) else {
                continue;
            };
            if matches!(ty.id(), Id::Float | Id::Double | Id::Blob | Id::Uuid) {
                continue;
            }
            let values: Option<Vec<Value>> = filter.values.iter().map(|v| column_value(v, &ty, collated)).collect();
            let Some(values) = values else {
                continue;
            };
            result.push(ColumnFilter {
                field_id: field.id,
                ty,
                op: filter.op,
                values,
            });
        }
        Self { filters: result }
    }

    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// Whether no row of a manifest of `spec` whose partition summaries are `partitions` passes the filters.
    pub fn skips_manifest(&self, spec: &PartitionSpec, partitions: &Value) -> bool {
        let ValueData::List(summaries) = partitions.data() else {
            return false;
        };
        self.skips(spec, |at, result_type| {
            let summary = summaries.get(at)?;
            let bound = |name: &str| -> Option<Key> {
                let ValueData::Bytes(bytes) = manifest::field(summary, name)?.data() else {
                    return None;
                };
                key(&bounds::deserialize(bytes, result_type))
            };
            Some((bound("lower_bound")?, bound("upper_bound")?))
        })
    }

    /// Whether no row of a data file of `spec` whose partition is `partition` passes the filters.
    pub fn skips_file(&self, spec: &PartitionSpec, partition: &Value) -> bool {
        let ValueData::Struct(values) = partition.data() else {
            return false;
        };
        self.skips(spec, |at, _| {
            let value = values.get(at)?;
            // a NULL partition value: only NULLs, which no filter passes
            if value.is_null() {
                return Some((Key::Int(i128::MAX), Key::Int(i128::MIN)));
            }
            let value = key(value)?;
            Some((value.clone(), value))
        })
    }

    /// Whether a filter rules out all of the range `range` gives of the partition field at each position.
    fn skips(&self, spec: &PartitionSpec, range: impl Fn(usize, &LogicalType) -> Option<(Key, Key)>) -> bool {
        self.filters.iter().any(|filter| {
            spec.fields.iter().enumerate().any(|(at, partition_field)| {
                if partition_field.source_id != filter.field_id {
                    return false;
                }
                let transform = partition_field.transform.as_str();
                let result_type = bounds::transform_serialized_type(transform, &filter.ty);
                let Some((lower, upper)) = range(at, &result_type) else {
                    return false;
                };
                rules_out(filter, transform, &lower, &upper)
            })
        })
    }
}

/// Whether no value whose transform lies in `lower..=upper` passes `filter`.
fn rules_out(filter: &ColumnFilter, transform: &str, lower: &Key, upper: &Key) -> bool {
    let name = bounds::transform_name(transform);
    // the transforms that keep every value apart: `day` of a date is the date
    let identity = name == "identity" || (name == "day" && filter.ty.id() == Id::Date);
    // the transforms that keep the order of the values (a value below another has a transform not above it)
    let ordered = matches!(name, "identity" | "year" | "month" | "day" | "hour" | "truncate");
    let transformed: Option<Vec<Key>> = filter.values.iter().map(|v| apply(transform, &filter.ty, v)).collect();
    let Some(values) = transformed else {
        return false;
    };
    let outside = |v: &Key| v < lower || v > upper;
    match filter.op {
        Op::Equal | Op::In => values.iter().all(outside),
        _ if !ordered => false,
        // column < v: the transform of the column is at most that of v, and below it for the identity
        Op::Less => identity && *lower >= values[0] || *lower > values[0],
        Op::LessOrEqual => *lower > values[0],
        Op::Greater => identity && *upper <= values[0] || *upper < values[0],
        Op::GreaterOrEqual => *upper < values[0],
    }
}

/// The days since 1970-01-01 of a value of a date or timestamp type.
fn days(ty: &LogicalType, value: &Value) -> Option<i64> {
    match (ty.id(), value.data()) {
        (Id::Date, ValueData::Int32(days)) => Some(i64::from(*days)),
        (Id::Timestamp | Id::TimestampTz, ValueData::Int64(micros)) => Some(micros.div_euclid(86_400_000_000)),
        (Id::TimestampNs | Id::TimestampTzNs, ValueData::Int64(nanos)) => Some(nanos.div_euclid(86_400_000_000_000)),
        _ => None,
    }
}

/// The year and month (1 to 12) of a day since 1970-01-01 (`civil_from_days`).
fn year_month(days: i64) -> (i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month)
}

/// The argument of a transform: `16` of `bucket[16]`.
fn argument(transform: &str) -> Option<i128> {
    transform
        .split_once('[')?
        .1
        .strip_suffix(']')?
        .trim()
        .parse()
        .ok()
        .filter(|n| *n > 0)
}

/// What `transform` makes of `value`, of the source type `ty`, as the partition values of it compare.
fn apply(transform: &str, ty: &LogicalType, value: &Value) -> Option<Key> {
    match bounds::transform_name(transform) {
        "identity" => key(value),
        "year" => days(ty, value).map(|d| Key::Int(i128::from(year_month(d).0 - 1970))),
        "month" => days(ty, value).map(|d| {
            let (year, month) = year_month(d);
            Key::Int(i128::from((year - 1970) * 12 + month - 1))
        }),
        "day" => days(ty, value).map(|d| Key::Int(i128::from(d))),
        "hour" => match (ty.id(), value.data()) {
            (Id::Timestamp | Id::TimestampTz, ValueData::Int64(micros)) => {
                Some(Key::Int(i128::from(micros.div_euclid(3_600_000_000))))
            }
            (Id::TimestampNs | Id::TimestampTzNs, ValueData::Int64(nanos)) => {
                Some(Key::Int(i128::from(nanos.div_euclid(3_600_000_000_000))))
            }
            _ => None,
        },
        "truncate" => {
            let width = argument(transform)?;
            match key(value)? {
                Key::Int(n) if matches!(ty.id(), Id::Integer | Id::BigInt | Id::Decimal) => {
                    Some(Key::Int(n - n.rem_euclid(width)))
                }
                Key::Text(text) => Some(Key::Text(text.chars().take(usize::try_from(width).ok()?).collect())),
                Key::Int(_) => None,
            }
        }
        "bucket" => {
            let buckets = argument(transform)?;
            let bytes = match (ty.id(), value.data()) {
                (Id::Integer | Id::Date, ValueData::Int32(v)) => i64::from(*v).to_le_bytes().to_vec(),
                (Id::BigInt | Id::Time | Id::Timestamp | Id::TimestampTz, ValueData::Int64(v)) => {
                    v.to_le_bytes().to_vec()
                }
                (Id::Varchar, ValueData::Bytes(bytes)) => bytes.clone(),
                _ => return None,
            };
            let hash = i128::from(murmur3_32(&bytes) & 0x7FFF_FFFF);
            Some(Key::Int(hash % buckets))
        }
        _ => None,
    }
}

/// MurmurHash3 x86 32-bit with seed 0, as Iceberg's bucket transform hashes.
fn murmur3_32(data: &[u8]) -> u32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    let mut hash: u32 = 0;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        let mut k = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        k = k.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        hash ^= k;
        hash = hash.rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }
    let tail = chunks.remainder();
    if !tail.is_empty() {
        let mut k: u32 = 0;
        for (i, byte) in tail.iter().enumerate() {
            k |= u32::from(*byte) << (8 * i);
        }
        k = k.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        hash ^= k;
    }
    hash ^= u32::try_from(data.len()).unwrap_or(u32::MAX);
    hash ^= hash >> 16;
    hash = hash.wrapping_mul(0x85eb_ca6b);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(0xc2b2_ae35);
    hash ^= hash >> 16;
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_hashes_as_the_spec_says() {
        // the spec's examples (Appendix B): int 34 and long 34 → 2017239379, "iceberg" → 1210000089
        assert_eq!(murmur3_32(&34i64.to_le_bytes()), 2_017_239_379);
        assert_eq!(murmur3_32(b"iceberg"), 1_210_000_089);
        // date 2017-11-16 (17486) → -653330422
        assert_eq!(murmur3_32(&17486i64.to_le_bytes()).cast_signed(), -653_330_422);
    }

    #[test]
    fn dates_split_into_years_and_months() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(17486), (2017, 11));
        assert_eq!(year_month(-1), (1969, 12));
        let month = apply(
            "month",
            &LogicalType::DATE,
            &Value::date(pintaildb_common::types::Date(17486)),
        );
        assert_eq!(month, Some(Key::Int(47 * 12 + 10)));
    }

    #[test]
    fn ranges_rule_out_filters() {
        let filter = |op, value: i64| ColumnFilter {
            field_id: 1,
            ty: LogicalType::BIGINT,
            op,
            values: vec![Value::bigint(value)],
        };
        let (lower, upper) = (Key::Int(10), Key::Int(20));
        assert!(rules_out(&filter(Op::Equal, 5), "identity", &lower, &upper));
        assert!(!rules_out(&filter(Op::Equal, 15), "identity", &lower, &upper));
        assert!(rules_out(&filter(Op::Less, 10), "identity", &lower, &upper));
        assert!(!rules_out(&filter(Op::LessOrEqual, 10), "identity", &lower, &upper));
        assert!(rules_out(&filter(Op::Greater, 20), "identity", &lower, &upper));
        assert!(!rules_out(&filter(Op::GreaterOrEqual, 20), "identity", &lower, &upper));
        // truncate[10] of 25 is 20: `x < 25` may hold where the truncated values are 20
        assert!(!rules_out(
            &filter(Op::Less, 25),
            "truncate[10]",
            &Key::Int(20),
            &Key::Int(30)
        ));
        assert!(rules_out(
            &filter(Op::Less, 15),
            "truncate[10]",
            &Key::Int(20),
            &Key::Int(30)
        ));
        // `day` of a date is exact; of a timestamp `x < 2020-01-02 00:00` may hold on the day before only
        let date = |op, days: i32| ColumnFilter {
            field_id: 1,
            ty: LogicalType::DATE,
            op,
            values: vec![Value::date(pintaildb_common::types::Date(days))],
        };
        assert!(rules_out(
            &date(Op::Less, 18263),
            "day",
            &Key::Int(18263),
            &Key::Int(18263)
        ));
        assert!(!rules_out(
            &date(Op::LessOrEqual, 18263),
            "day",
            &Key::Int(18263),
            &Key::Int(18263)
        ));
        // a bucket only rules out equality
        assert!(!rules_out(
            &filter(Op::Less, 0),
            "bucket[4]",
            &Key::Int(0),
            &Key::Int(0)
        ));
    }
}
