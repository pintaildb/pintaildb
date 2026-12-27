// Ported from cpp-baseline/src/storage/table/row_group.cpp (CheckZonemapSegments) and
// cpp-baseline/src/planner/filter/expression_filter.cpp (CheckStatistics) @ rust-port-baseline
//
//! Zone maps: the smallest and largest value of a column per row group, which tell a scan with
//! filters which groups it need not read. A table in a database file has them in its metadata.
//! Rows in memory change and only the catalog knows when, so for those they are worked out per
//! column when a filter first needs them, and thrown away by `TableCatalogEntry::write_storage`.
//!
//! A group is skipped only if no row of it can pass, so anything not understood keeps it. C++ also
//! prunes through many functions with statistics of their own (`contains`, `substr`, ...); here it
//! is comparisons, `BETWEEN`, NULL checks, AND, OR and functions that keep the order of values.

use super::physical::group_keys;
use crate::catalog::{ColumnZone, TableCatalogEntry, TableCursor};
use crate::execution::expression_executor::try_evaluate_scalar;
use crate::optimizer::statistics::{compare_values, has_ordered_statistics};
use crate::planner::expression::{BoundExpr, BoundExprKind, BoundOperator};
use crate::planner::logical::COLUMN_IDENTIFIER_ROW_ID;
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::Value;
use pintaildb_parser::ast::ComparisonOp;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;

/// `StringStatsData::MAX_STRING_MINMAX_SIZE`: the bytes of the bounds of strings C++ keeps.
pub const STRING_STATISTICS_BYTES: usize = 12;

/// Functions that do not give NULL for a NULL argument (`FunctionNullHandling::SPECIAL_HANDLING`): the one
/// value of a group with NULLs says nothing of their result. Of the others, a NULL gives NULL, which
/// a range leaves out.
pub(crate) const SPECIAL_NULL_HANDLING: &[&str] = &[
    "hash",
    "coalesce",
    "concat",
    "concat_ws",
    "ifnull",
    "nullif",
    "list_value",
    "array_value",
    "struct_pack",
    "row",
    "map",
    "constant_or_null",
    "to_json",
    "json_object",
    "json_array",
    "typeof",
    "error",
    "list_concat",
    "array_concat",
    "map_concat",
    "greatest",
    "least",
    "list_position",
    "list_indexof",
    "array_position",
    "array_indexof",
    "list_contains",
    "list_has",
    "array_contains",
    "array_has",
    "list_filter",
    "list_transform",
    "list_zip",
    "list_resize",
    "list_intersect",
    "array_slice",
    "list_slice",
    "map_entries",
    "map_keys",
    "map_values",
    "map_contains",
    "map_extract",
    "struct_insert",
    "struct_update",
    "struct_contains",
    "remap_struct",
    "string_split",
    "str_split",
    "strftime",
    "invoke",
    "create_sort_key",
    "stats",
    "regexp_matches",
    "regexp_replace",
    "regexp_extract",
];

/// The date part `part` of `value`, if it can be worked out.
pub(crate) fn evaluate_part(part: &str, value: &Value) -> Option<Value> {
    let call = crate::function::dates::bind_date_function(
        "date_part",
        vec![
            BoundExpr::constant(Value::varchar(part)),
            BoundExpr::constant(value.clone()),
        ],
    )
    .ok()?;
    try_evaluate_scalar(&call).filter(|value| !value.is_null())
}

/// `DEFAULT_ROW_GROUP_SIZE`.
pub const ROW_GROUP_SIZE: usize = 122_880;
/// The chunks of a row group, which all but the last chunk of a table fill.
pub const CHUNKS_PER_ROW_GROUP: usize = ROW_GROUP_SIZE / STANDARD_VECTOR_SIZE;

/// The row groups of `rows` rows of `table`.
pub fn row_group_count(table: &TableCatalogEntry, rows: usize) -> usize {
    rows.div_ceil(table.row_group_size().max(1))
}

/// Functions whose result does not go down when their argument goes up.
const MONOTONE_FUNCTIONS: &[&str] = &[
    "floor",
    "ceil",
    "ceiling",
    "year",
    "decade",
    "century",
    "millennium",
    "sign",
];

/// `ArgProperties` of the functions that declare one: the argument whose order the result follows (`true`) or
/// reverses (`false`) while the others are constant (`PropagateMonotoneBounds`).
const MONOTONE_ARGUMENTS: &[(&str, usize, bool)] = &[
    ("atan", 0, true),
    ("asinh", 0, true),
    ("cbrt", 0, true),
    ("degrees", 0, true),
    ("radians", 0, true),
    ("ln", 0, true),
    ("log10", 0, true),
    ("log2", 0, true),
    ("sinh", 0, true),
    ("sqrt", 0, true),
    ("tanh", 0, true),
    ("trunc", 0, true),
    ("round", 0, true),
    ("round_even", 0, true),
    ("roundbankers", 0, true),
    ("epoch", 0, true),
    ("epoch_ms", 0, true),
    ("epoch_us", 0, true),
    ("epoch_ns", 0, true),
    ("era", 0, true),
    ("isoyear", 0, true),
    ("last_day", 0, true),
    ("normalized_interval", 0, true),
    ("to_timestamp", 0, true),
    ("make_date", 0, true),
    ("make_timestamp", 0, true),
    ("make_timestamp_ns", 0, true),
    ("make_timestamp_ms", 0, true),
    ("date_trunc", 1, true),
    ("datetrunc", 1, true),
    ("time_bucket", 1, true),
    ("date_diff", 1, false),
    ("date_diff", 2, true),
    ("datediff", 1, false),
    ("datediff", 2, true),
    ("date_sub", 1, false),
    ("date_sub", 2, true),
    ("datesub", 1, false),
    ("datesub", 2, true),
];

/// The zones of a column, by the keys in which its values sort as they do in a comparison.
fn compute_zones(table: &TableCatalogEntry, column: usize, known: &[ColumnZone]) -> Vec<ColumnZone> {
    // intervals sort by their normalized form, as they compare
    let ty = &table.columns[column].ty;
    if let Some(element) = nested_element_type(ty) {
        return compute_nested_zones(table, column, &element, known);
    }
    // UUIDs and ENUMs keep the statistics of the integers they are stored as
    if !has_ordered_statistics(ty)
        && !matches!(
            ty.id(),
            LogicalTypeId::Interval | LogicalTypeId::Uuid | LogicalTypeId::Enum
        )
    {
        return Vec::new();
    }
    if let Some(source) = table.source() {
        // what the file knows of its row groups: a query need not read those that it doesn't want
        let group_rows = table.row_group_size();
        if TableCursor::is_aligned(&*source, group_rows) {
            return source.zones(column).unwrap_or_default();
        }
        // groups of other sizes (written by several threads): a group of the table takes the bounds of every
        // group of the file that it overlaps, wider than its own but known without reading a value
        let stored_rows: Vec<usize> = (0..source.group_count()).map(|g| source.group_rows(g)).collect();
        if stored_rows.iter().sum::<usize>() == table.row_count()
            && let Ok(stored) = source.zones(column)
            && stored.len() == stored_rows.len()
        {
            return regroup_zones(&stored, &stored_rows, group_rows);
        }
    }
    let mut zones = known.to_vec();
    let chunks_per_group = table.chunks_per_row_group();
    let first_chunk = known.len() * chunks_per_group;
    let read = table.for_each_chunk(column, |index, vector, count| {
        if index < first_chunk {
            return;
        }
        if index % chunks_per_group == 0 {
            zones.push(ColumnZone::default());
        }
        let zone = zones.last_mut().expect("just pushed one");
        add_to_zone(zone, vector, count);
    });
    // with what can't be read there is nothing to go by, which means reading every group
    if read.is_err() {
        return Vec::new();
    }
    zones
}

/// The zones of groups of `group_rows` rows, from `zones` of groups of `rows[i]` rows that hold the same rows in
/// the same order: each takes in every one of `zones` that shares a row with it.
fn regroup_zones(zones: &[ColumnZone], rows: &[usize], group_rows: usize) -> Vec<ColumnZone> {
    let total: usize = rows.iter().sum();
    let group_rows = group_rows.max(1);
    let mut result: Vec<Option<ColumnZone>> = vec![None; total.div_ceil(group_rows)];
    let mut start = 0;
    for (zone, &count) in zones.iter().zip(rows) {
        if count > 0 {
            let groups = start / group_rows..=(start + count - 1) / group_rows;
            for slot in &mut result[groups] {
                match slot {
                    Some(into) => merge_zone(into, zone),
                    slot => *slot = Some(zone.clone()),
                }
            }
        }
        start += count;
    }
    result.into_iter().map(Option::unwrap_or_default).collect()
}

/// What is known of the `count` rows (not 0) from `first_row`, from the zones of the vectors of their table: one of
/// `zones`, or those of both vectors the rows are in, where they don't start on one (a scan takes the rows of each row
/// group of a file in vectors, and a group may start anywhere in a vector of the table). `None` where nothing is.
pub(crate) fn zone_of_rows(zones: &[ColumnZone], first_row: usize, count: usize) -> Option<Cow<'_, ColumnZone>> {
    let last = (first_row + count - 1) / STANDARD_VECTOR_SIZE;
    let (first, others) = zones.get(first_row / STANDARD_VECTOR_SIZE..=last)?.split_first()?;
    let mut zone = Cow::Borrowed(first);
    for other in others {
        merge_zone(zone.to_mut(), other);
    }
    (!zone.unknown).then_some(zone)
}

/// `into` widened to hold the values of `zone` too.
fn merge_zone(into: &mut ColumnZone, zone: &ColumnZone) {
    // a group with no value that is not NULL says nothing of lengths
    let no_values = |z: &ColumnZone| z.min.is_none() && z.max.is_none() && !z.unknown;
    let into_empty = no_values(into);
    let wider = |current: &mut Option<Value>, other: &Option<Value>, op: ComparisonOp| {
        if let Some(other) = other
            && current
                .as_ref()
                .is_none_or(|old| compare_values(op, other, old) == Some(true))
        {
            *current = Some(other.clone());
        }
    };
    wider(&mut into.min, &zone.min, ComparisonOp::LessThan);
    wider(&mut into.max, &zone.max, ComparisonOp::GreaterThan);
    into.has_null |= zone.has_null;
    into.unknown |= zone.unknown;
    into.cut |= zone.cut;
    into.has_unicode |= zone.has_unicode;
    into.lengths = match (into.lengths, zone.lengths) {
        (Some((a, b)), Some((c, d))) => Some((a.min(c), b.max(d))),
        (known, None) if no_values(zone) => known,
        (None, known) if into_empty => known,
        _ => None,
    };
    into.elements = match (into.elements.take(), &zone.elements) {
        (Some(mut a), Some(b)) => {
            merge_zone(&mut a, b);
            Some(a)
        }
        _ => None,
    };
}

/// The zone of all the rows of `vector` from their statistics, `stats`, where that is what [`add_to_zone`] finds: of
/// strings ordered by their bytes, by which both order them, and of numbers that both find with `first_extremes`,
/// the bounds of a flat vector without NULLs. `None` for others.
fn zone_of_stats(
    vector: &pintaildb_common::vector::Vector,
    stats: &crate::catalog::ColumnStatistics,
) -> Option<ColumnZone> {
    use LogicalTypeId::*;
    let ty = vector.logical_type();
    if ty.collation().is_some() {
        return None;
    }
    if ty.id() == Varchar {
        let strings = stats.strings.as_ref();
        return Some(ColumnZone {
            min: stats.min.clone(),
            max: stats.max.clone(),
            has_null: stats.can_be_null,
            unknown: false,
            cut: false,
            lengths: strings
                .filter(|_| stats.can_be_valid)
                .and_then(|strings| Some((strings.min_length?, strings.max_length?))),
            has_unicode: strings.is_some_and(|strings| strings.has_unicode),
            elements: None,
        });
    }
    let numeric = matches!(
        ty.id(),
        TinyInt
            | SmallInt
            | Integer
            | BigInt
            | HugeInt
            | UTinyInt
            | USmallInt
            | UInteger
            | UBigInt
            | UHugeInt
            | Date
            | Time
            | TimeNs
            | TimestampSec
            | TimestampMs
            | Timestamp
            | TimestampNs
            | TimestampTz
            | TimestampTzNs
            | Decimal
            | Float
            | Double
    );
    let flat = vector.vector_type() == pintaildb_common::vector::VectorType::Flat && vector.validity().all_valid();
    if !numeric || !flat || stats.can_be_null || stats.min.is_none() || stats.max.is_none() {
        return None;
    }
    Some(ColumnZone {
        min: stats.min.clone(),
        max: stats.max.clone(),
        ..ColumnZone::default()
    })
}

/// What `count` values of `vector` add to `zone`: their bounds by the keys they sort by, NULLs, and the lengths of
/// strings.
fn add_to_zone(zone: &mut ColumnZone, vector: &pintaildb_common::vector::Vector, count: usize) {
    let validity = vector.to_unified(count);
    // strings ordered by their bytes: bounds and lengths in one pass
    let by_bytes = matches!(vector.logical_type().id(), LogicalTypeId::Varchar | LogicalTypeId::Blob)
        && vector.logical_type().collation().is_none();
    let (smallest, largest) = if by_bytes {
        let strings = string_extremes(&validity, count);
        zone.has_null |= strings.has_null;
        if let Some((low, high)) = strings.lengths {
            let (old_low, old_high) = zone.lengths.unwrap_or((low, high));
            zone.lengths = Some((old_low.min(low), old_high.max(high)));
        }
        zone.has_unicode |= strings.unicode;
        (strings.smallest, strings.largest)
    } else if let Some((smallest, largest, has_null)) = typed_extremes(vector, &validity, count) {
        zone.has_null |= has_null;
        (smallest, largest)
    } else {
        let Ok(keys) = group_keys(&[vector], count) else {
            zone.unknown = true;
            return;
        };
        let (mut smallest, mut largest): (Option<usize>, Option<usize>) = (None, None);
        for (row, key) in keys.iter().enumerate() {
            if !validity.is_valid(row) {
                zone.has_null = true;
                continue;
            }
            if smallest.is_none_or(|at| key < &keys[at]) {
                smallest = Some(row);
            }
            if largest.is_none_or(|at| key > &keys[at]) {
                largest = Some(row);
            }
        }
        (smallest, largest)
    };
    let merge = |current: &mut Option<Value>, row: Option<usize>, keep: Ordering| {
        let Some(value) = row.map(|row| vector.get_value(row)) else {
            return;
        };
        let replace = current.as_ref().is_none_or(|old| {
            let op = match keep {
                Ordering::Less => ComparisonOp::LessThan,
                _ => ComparisonOp::GreaterThan,
            };
            compare_values(op, &value, old) == Some(true)
        });
        if replace {
            *current = Some(value);
        }
    };
    merge(&mut zone.min, smallest, Ordering::Less);
    merge(&mut zone.max, largest, Ordering::Greater);
    // the lengths of strings (`StringStats` keeps the longest and whether there is unicode)
    if vector.logical_type().id() == LogicalTypeId::Varchar && !by_bytes {
        let (mut low, mut high, mut unicode) = (u64::MAX, 0u64, false);
        for row in (0..count).filter(|&row| validity.is_valid(row)) {
            let text = validity.str_at(row);
            let length = text.len() as u64;
            low = low.min(length);
            high = high.max(length);
            unicode |= !text.is_ascii();
        }
        if low <= high {
            let (old_low, old_high) = zone.lengths.unwrap_or((low, high));
            zone.lengths = Some((old_low.min(low), old_high.max(high)));
        }
        zone.has_unicode |= unicode;
    }
}

/// What [`string_extremes`] finds of strings.
struct StringExtremes {
    smallest: Option<usize>,
    largest: Option<usize>,
    has_null: bool,
    /// the fewest and most bytes of a value, if there is one
    lengths: Option<(u64, u64)>,
    unicode: bool,
}

/// Of `count` strings of `format`, ordered by their bytes: the rows of the first smallest and first largest that
/// are not NULL, whether one is NULL, the fewest and most bytes of one and whether one is beyond ASCII. An inlined
/// string compares with another by its bytes read as one number and then its length, without reading it.
fn string_extremes(format: &pintaildb_common::vector::UnifiedFormat, count: usize) -> StringExtremes {
    use pintaildb_common::types::StringT;
    /// A string as it compares: an inlined one by its bytes (zero past its end) as a big-endian number, then by
    /// its length, as a string that has the same bytes and more of them is longer; the others by their bytes.
    #[derive(Clone, Copy)]
    enum Key {
        Inlined(u128, usize),
        Long,
    }
    let data = format.data::<StringT>();
    let key = |row: usize, string: &StringT| -> (Key, bool) {
        match string.inlined_words() {
            Some((head, tail)) => {
                let number = (u128::from(head.swap_bytes()) << 32) | u128::from(tail.swap_bytes());
                let ascii = (head & 0x8080_8080_8080_8080) == 0 && (tail & 0x8080_8080) == 0;
                (Key::Inlined(number, string.len()), ascii)
            }
            None => (Key::Long, format.str_at(row).is_ascii()),
        }
    };
    let bytes_of = |row: usize| format.str_at(row);
    let less = |a: (usize, Key), b: (usize, Key)| match (a.1, b.1) {
        (Key::Inlined(x, m), Key::Inlined(y, n)) => (x, m) < (y, n),
        _ => bytes_of(a.0) < bytes_of(b.0),
    };
    let mut found = StringExtremes {
        smallest: None,
        largest: None,
        has_null: false,
        lengths: None,
        unicode: false,
    };
    let (mut low_len, mut high_len) = (u64::MAX, 0u64);
    // the smallest and the largest so far, each its row and key
    let mut bounds: Option<((usize, Key), (usize, Key))> = None;
    for row in 0..count {
        if !format.is_valid(row) {
            found.has_null = true;
            continue;
        }
        let string = &data[format.sel.get(row)];
        let length = string.len() as u64;
        low_len = low_len.min(length);
        high_len = high_len.max(length);
        let (key, ascii) = key(row, string);
        found.unicode |= !ascii;
        let this = (row, key);
        match &mut bounds {
            None => bounds = Some((this, this)),
            Some((low, high)) => {
                // the smallest is never above the largest: a value below the one is not above the other
                if less(this, *low) {
                    *low = this;
                } else if less(*high, this) {
                    *high = this;
                }
            }
        }
    }
    if let Some((low, high)) = bounds {
        found.smallest = Some(low.0);
        found.largest = Some(high.0);
        found.lengths = Some((low_len, high_len));
    }
    found
}

/// The rows of the smallest and largest of `count` values of `vector` that are not NULL, and whether one is NULL,
/// read as the values they are stored as, for types whose sort keys order as those do (numbers, dates and times,
/// strings by their bytes; a float's NaN above every other value and its zeros equal): what [`add_to_zone`] finds
/// by the sort keys of the values, without making them. `None` for other types.
fn typed_extremes(
    vector: &pintaildb_common::vector::Vector,
    format: &pintaildb_common::vector::UnifiedFormat,
    count: usize,
) -> Option<(Option<usize>, Option<usize>, bool)> {
    use LogicalTypeId::*;
    use pintaildb_common::types::PhysicalType as P;
    if !matches!(
        vector.logical_type().id(),
        TinyInt
            | SmallInt
            | Integer
            | BigInt
            | HugeInt
            | UTinyInt
            | USmallInt
            | UInteger
            | UBigInt
            | UHugeInt
            | Date
            | Time
            | TimeNs
            | TimestampSec
            | TimestampMs
            | Timestamp
            | TimestampNs
            | TimestampTz
            | TimestampTzNs
            | Decimal
            | Float
            | Double
            | Boolean
            | Interval
            | Varchar
    ) || vector.logical_type().collation().is_some()
    {
        return None;
    }
    fn by<T: pintaildb_common::types::NativeType + pintaildb_common::comparison::DuckOrd>(
        format: &pintaildb_common::vector::UnifiedFormat,
        count: usize,
        less: impl Fn(T, T) -> bool,
    ) -> (Option<usize>, Option<usize>, bool) {
        let data = format.data::<T>();
        // a flat vector without NULLs (with a mask or without): its values as they lie
        if format.sel.is_identity() && count > 0 && data.len() >= count && format.validity.count_valid(count) == count {
            // `less` orders as `duck_cmp` does
            let (smallest, largest) = T::first_extremes(&data[..count]);
            return (Some(smallest), Some(largest), false);
        }
        let (mut smallest, mut largest, mut has_null) = (None::<(usize, T)>, None::<(usize, T)>, false);
        for row in 0..count {
            if !format.is_valid(row) {
                has_null = true;
                continue;
            }
            let value = data[format.sel.get(row)];
            if smallest.is_none_or(|(_, at)| less(value, at)) {
                smallest = Some((row, value));
            }
            if largest.is_none_or(|(_, at)| less(at, value)) {
                largest = Some((row, value));
            }
        }
        (smallest.map(|(row, _)| row), largest.map(|(row, _)| row), has_null)
    }
    // NaN above every number, as the sort keys put it (a NaN is the only value not equal to itself); -0 and 0
    // compare equal
    #[inline(always)]
    #[allow(clippy::eq_op, reason = "x == x is false only for NaN")]
    fn float_less<F: PartialOrd + Copy>(a: F, b: F) -> bool {
        a == a && (b != b || a < b)
    }
    Some(match format.physical_type() {
        P::Bool => by::<bool>(format, count, |a, b| !a & b),
        // ordered by their normalized form
        P::Interval => by::<pintaildb_common::types::Interval>(format, count, |a, b| a < b),
        P::Int8 => by::<i8>(format, count, |a, b| a < b),
        P::Int16 => by::<i16>(format, count, |a, b| a < b),
        P::Int32 => by::<i32>(format, count, |a, b| a < b),
        P::Int64 => by::<i64>(format, count, |a, b| a < b),
        P::Int128 => by::<i128>(format, count, |a, b| a < b),
        P::UInt8 => by::<u8>(format, count, |a, b| a < b),
        P::UInt16 => by::<u16>(format, count, |a, b| a < b),
        P::UInt32 => by::<u32>(format, count, |a, b| a < b),
        P::UInt64 => by::<u64>(format, count, |a, b| a < b),
        P::UInt128 => by::<u128>(format, count, |a, b| a < b),
        P::Float => by::<f32>(format, count, float_less::<f32>),
        P::Double => by::<f64>(format, count, float_less::<f64>),
        P::Varchar => {
            let (mut smallest, mut largest, mut has_null) = (None::<(usize, &[u8])>, None::<(usize, &[u8])>, false);
            for row in 0..count {
                if !format.is_valid(row) {
                    has_null = true;
                    continue;
                }
                let value = format.str_at(row);
                match (smallest, largest) {
                    (Some((_, low)), Some((_, high))) => {
                        // the smallest is never above the largest: a value below the one is not above the other
                        if value < low {
                            smallest = Some((row, value));
                        } else if value > high {
                            largest = Some((row, value));
                        }
                    }
                    _ => (smallest, largest) = (Some((row, value)), Some((row, value))),
                }
            }
            (smallest.map(|(row, _)| row), largest.map(|(row, _)| row), has_null)
        }
        _ => return None,
    })
}

/// `ColumnSegment` statistics, which a scan checks per vector (`RowGroup::CheckZonemapSegments`): a zone per vector
/// of a column of a table in memory, or of the field `extract` of a STRUCT column. Bounds where the values have
/// ordered statistics, otherwise only whether there are NULLs. None for tables in files.
pub(crate) fn vector_zones_of(
    table: &TableCatalogEntry,
    column: usize,
    extract: Option<&crate::planner::logical::PushedExtract>,
) -> Arc<Vec<ColumnZone>> {
    let key = (column, extract.map(|e| e.names.join(".")).unwrap_or_default());
    if let Some(source) = table.source() {
        return file_vector_zones(table, &*source, column, extract, key);
    }
    let vectors = table.row_count().div_ceil(pintaildb_common::STANDARD_VECTOR_SIZE);
    let (version, known) = {
        let mut cached = table.statistics.lock();
        if cached.unreported {
            cached.forget();
        }
        let known = cached.vector_zones.get(&key).cloned().unwrap_or_default();
        if known.len() == vectors {
            return known;
        }
        (cached.version, known)
    };
    let mut zones = known.to_vec();
    let first = zones.len();
    let read = table.for_each_chunk(column, |index, vector, count| {
        if index < first {
            return;
        }
        let field;
        let vector = match extract {
            Some(extract) => {
                let input = pintaildb_common::vector::DataChunk::from_columns(vec![vector.clone()], count);
                match crate::execution::expression_executor::execute(&extract.expression, &input) {
                    Ok(result) => {
                        field = result;
                        &field
                    }
                    Err(_) => {
                        zones.push(ColumnZone {
                            unknown: true,
                            ..ColumnZone::default()
                        });
                        return;
                    }
                }
            }
            None => vector,
        };
        let ty = vector.logical_type();
        let mut zone = ColumnZone::default();
        if has_ordered_statistics(ty)
            || matches!(
                ty.id(),
                LogicalTypeId::Interval | LogicalTypeId::Uuid | LogicalTypeId::Enum
            )
        {
            add_to_zone(&mut zone, vector, count);
        } else {
            // values without ordered statistics (nested ones among them): nothing to go by
            zone.unknown = true;
        }
        zones.push(zone);
    });
    if read.is_err() {
        return Arc::default();
    }
    let zones = Arc::new(zones);
    let mut cached = table.statistics.lock();
    if cached.version == version {
        cached.vector_zones.insert(key, zones.clone());
    }
    zones
}

/// The places of the fields of a STRUCT that `expr`, `struct_extract`s of `Reference(0)`, leads through, from the
/// outermost; `None` if it is anything else.
pub(crate) fn struct_path(mut expr: &crate::planner::expression::BoundExpr) -> Option<Vec<usize>> {
    let mut path = Vec::new();
    while let BoundExprKind::Function { function, children, .. } = &expr.kind {
        if function.name != "struct_extract" || children.len() != 2 {
            return None;
        }
        let BoundExprKind::Constant(key) = &children[1].kind else {
            return None;
        };
        let fields = children[0].return_type.struct_children();
        let field = match key.as_i128() {
            Some(index) => usize::try_from(index).ok(),
            None => key
                .try_to_string()
                .ok()
                .and_then(|name| fields.iter().position(|(n, _)| n.eq_ignore_ascii_case(&name))),
        };
        path.push(field.filter(|&f| f < fields.len())?);
        expr = &children[0];
    }
    path.reverse();
    matches!(expr.kind, BoundExprKind::Reference(0)).then_some(path)
}

/// [`vector_zones_of`] of a table in a file: the zones of the segments over each vector, joined.
fn file_vector_zones(
    table: &TableCatalogEntry,
    source: &dyn crate::catalog::TableSource,
    column: usize,
    extract: Option<&crate::planner::logical::PushedExtract>,
    key: (usize, String),
) -> Arc<Vec<ColumnZone>> {
    let version = {
        let cached = table.statistics.lock();
        if let Some(zones) = cached.vector_zones.get(&key) {
            return zones.clone();
        }
        cached.version
    };
    let path = match extract {
        Some(extract) => match struct_path(&extract.expression) {
            Some(path) => path,
            None => return Arc::default(),
        },
        None => Vec::new(),
    };
    let Ok(segments) = source.segment_zones(column, &path) else {
        return Arc::default();
    };
    // a scan numbers the rows that are there, the segments the rows as stored: with rows deleted (holes), a
    // vector's rows are those stored from the first one's row id to the last one's
    let rows = table.row_count();
    let stored_rows = source.row_count();
    let ids = source.row_ids();
    let vectors = rows.div_ceil(pintaildb_common::STANDARD_VECTOR_SIZE);
    let mut zones = Vec::with_capacity(vectors);
    let mut at = 0;
    for vector in 0..vectors {
        let (live_first, live_last) = (
            vector * pintaildb_common::STANDARD_VECTOR_SIZE,
            ((vector + 1) * pintaildb_common::STANDARD_VECTOR_SIZE).min(rows),
        );
        // rows appended to the table since it was read: nothing is known of them here
        if live_last > stored_rows {
            zones.push(ColumnZone {
                unknown: true,
                ..ColumnZone::default()
            });
            continue;
        }
        let (first, last) = (ids.id(live_first) as usize, ids.id(live_last - 1) as usize + 1);
        while at < segments.len() && segments[at].0 + segments[at].1 <= first {
            at += 1;
        }
        let mut zone: Option<ColumnZone> = None;
        let mut covered = first;
        for (start, count, segment) in segments[at..].iter().take_while(|(start, ..)| *start < last) {
            if *start > covered {
                break;
            }
            covered = start + count;
            match &mut zone {
                Some(joined) => merge_zone(joined, segment),
                None => zone = Some(segment.clone()),
            }
        }
        // rows no segment covers: nothing is known of them
        zones.push(zone.filter(|_| covered >= last).unwrap_or(ColumnZone {
            unknown: true,
            ..ColumnZone::default()
        }));
    }
    let zones = Arc::new(zones);
    let mut cached = table.statistics.lock();
    if cached.version == version {
        cached.vector_zones.insert(key, zones.clone());
    }
    zones
}

/// Whether `value` lies outside of the bounds of `elements` (no element at all counts as outside). Of
/// strings and blobs only the 12 bytes C++ keeps of the bounds are compared.
fn outside_elements(value: &Value, elements: &ColumnZone) -> bool {
    let (Some(min), Some(max)) = (&elements.min, &elements.max) else {
        return true;
    };
    let cut = |v: &Value| -> Value {
        match v.data() {
            pintaildb_common::value::ValueData::Bytes(bytes) if bytes.len() > STRING_STATISTICS_BYTES => {
                let mut cut = bytes[..STRING_STATISTICS_BYTES].to_vec();
                // a truncated bound stands for all strings it is a prefix of
                if std::ptr::eq(v, max) {
                    cut.push(0xff);
                }
                Value::new(v.logical_type().clone(), pintaildb_common::value::ValueData::Bytes(cut))
                    .unwrap_or_else(|_| v.clone())
            }
            _ => v.clone(),
        }
    };
    let (min, max) = (cut(min), cut(max));
    compare_values(ComparisonOp::LessThan, value, &min) == Some(true)
        || compare_values(ComparisonOp::GreaterThan, value, &max) == Some(true)
}

/// The type of what the zone of a nested column's `elements` describes: the elements of a LIST or
/// ARRAY, the values of a MAP; `None` for other types, or elements without ordered statistics.
fn nested_element_type(ty: &LogicalType) -> Option<LogicalType> {
    let element = match ty.id() {
        LogicalTypeId::List | LogicalTypeId::Array => ty.child_type()?.clone(),
        LogicalTypeId::Map => ty.child_type()?.struct_children().get(1)?.1.clone(),
        _ => return None,
    };
    (has_ordered_statistics(&element) || matches!(element.id(), LogicalTypeId::Blob | LogicalTypeId::Interval))
        .then_some(element)
}

/// The zones of a nested column: what is NULL, and the bounds of its elements. `known` are those of the first row
/// groups of a table in memory.
fn compute_nested_zones(
    table: &TableCatalogEntry,
    column: usize,
    element: &LogicalType,
    known: &[ColumnZone],
) -> Vec<ColumnZone> {
    let map = table.columns[column].ty.id() == LogicalTypeId::Map;
    let groups = row_group_count(table, table.row_count());
    let mut zones: Vec<Option<ColumnZone>> = match table.source() {
        Some(source) => stored_nested_zones(table, &*source, column, element),
        None => known.iter().cloned().map(Some).collect(),
    };
    zones.resize(groups, None);
    let wanted: Vec<bool> = zones.iter().map(Option::is_none).collect();
    let chunks_per_group = table.chunks_per_row_group();
    let read = table.for_each_chunk_of(
        column,
        |index| wanted.get(index / chunks_per_group) == Some(&true),
        |index, vector, count| {
            let Some(zone) = zones.get_mut(index / chunks_per_group) else {
                return;
            };
            let zone = zone.get_or_insert_with(|| ColumnZone {
                // the elements of the group are known until one is not
                elements: Some(Box::default()),
                ..ColumnZone::default()
            });
            add_nested_to_zone(zone, vector, count, map);
        },
    );
    if read.is_err() {
        return Vec::new();
    }
    // the bounds of the column itself are not known, only its elements' (where those could be told)
    let known = |mut zone: ColumnZone| {
        zone.unknown = zone.elements.is_none();
        zone
    };
    zones.into_iter().flatten().map(known).collect()
}

/// Per row group of `table`, the zone of a nested column that `source` has from the statistics of the file, where they
/// are those of the elements: `None` where the elements have to be read. The bounds of texts can be cut, and those of
/// rows that were deleted since are still in them.
fn stored_nested_zones(
    table: &TableCatalogEntry,
    source: &dyn crate::catalog::TableSource,
    column: usize,
    element: &LogicalType,
) -> Vec<Option<ColumnZone>> {
    let group_rows = table.row_group_size();
    let rows = table.row_count();
    if element.collation().is_some()
        || source.row_count() != rows
        || !group_rows.is_multiple_of(STANDARD_VECTOR_SIZE)
        || !TableCursor::is_aligned(source, group_rows)
        || table.row_ids(rows).has_gaps()
    {
        return Vec::new();
    }
    let zones = source.zones(column).unwrap_or_default();
    let usable = |zone: ColumnZone| {
        let elements = zone.elements.as_ref()?;
        (!zone.unknown && !elements.unknown && !elements.cut).then_some(zone)
    };
    zones.into_iter().map(usable).collect()
}

/// What `count` rows of `vector`, of LISTs, ARRAYs or (with `map`) MAPs, add to `zone`: whether one is NULL, and to
/// the zone of its elements what those of the others are.
fn add_nested_to_zone(zone: &mut ColumnZone, vector: &pintaildb_common::vector::Vector, count: usize, map: bool) {
    use pintaildb_common::types::ListEntry;
    use pintaildb_common::vector::{SelectionVector, Vector, VectorType};
    let rows = vector.to_unified(count);
    let mut stored = vector;
    while let Some((_, inner)) = stored.dictionary() {
        stored = inner;
    }
    let size = vector.logical_type().array_size().map(|size| size as usize);
    let lists = size.is_none().then(|| rows.data::<ListEntry>());
    // where the elements are, in the order of the rows, as few runs as there can be: those of a NULL are none, nor
    // is what lies between two lists
    let mut runs: Vec<std::ops::Range<usize>> = Vec::new();
    let mut last = None;
    for row in 0..count {
        if !rows.is_valid(row) {
            zone.has_null = true;
            continue;
        }
        let at = rows.sel.get(row);
        let (start, length) = match (lists, size) {
            (Some(lists), _) => (lists[at].offset as usize, lists[at].length as usize),
            (None, size) => {
                let size = size.unwrap_or(0);
                (at * size, size)
            }
        };
        // the same list again, as in a constant vector, adds nothing
        if length == 0 || last == Some((start, length)) {
            continue;
        }
        last = Some((start, length));
        match runs.last_mut() {
            Some(run) if run.end == start => run.end += length,
            _ => runs.push(start..start + length),
        }
    }
    let Some(elements) = zone.elements.as_mut().filter(|_| !runs.is_empty()) else {
        return;
    };
    let mut child = Cow::Borrowed(if size.is_some() {
        stored.array_child()
    } else {
        stored.list_child()
    });
    if map {
        // the values of the entries
        if child.vector_type() != VectorType::Flat {
            let end = runs.iter().map(|run| run.end).max().unwrap_or(0);
            child.to_mut().flatten(end);
        }
        if !child.validity().all_valid() && runs.iter().cloned().flatten().any(|at| !child.is_valid(at)) {
            zone.elements = None;
            return;
        }
        child = match child {
            Cow::Borrowed(entries) => Cow::Borrowed(&entries.struct_children()[1]),
            Cow::Owned(entries) => Cow::Owned(entries.struct_children()[1].clone()),
        };
    }
    let total = runs.iter().map(|run| run.len()).sum();
    let child: Cow<'_, Vector> = match &runs[..] {
        [run] if run.start == 0 => child,
        [run] => Cow::Owned(child.range(run.start, total)),
        _ => {
            let of = runs.iter().cloned().flatten().map(|at| at as u32).collect();
            let mut taken = child.into_owned();
            taken.slice(&SelectionVector::from_vec(of), total);
            Cow::Owned(taken)
        }
    };
    add_to_zone(elements, &child, total);
    // of texts, only the bounds are kept
    elements.lengths = None;
    elements.has_unicode = false;
    if elements.unknown {
        zone.elements = None;
    }
}

/// `compute_zones`, once per state of the rows.
pub(crate) fn zones_of(table: &TableCatalogEntry, column: usize) -> Arc<Vec<ColumnZone>> {
    let groups = row_group_count(table, table.row_count());
    let (version, known) = {
        let mut cached = table.statistics.lock();
        if cached.unreported {
            cached.forget();
        }
        let mut known = cached.zones.get(&column).cloned().unwrap_or_default();
        if known.len() == groups {
            return known;
        }
        // more zones than groups: of groups of another size, none of them those of the rows now
        if known.len() > groups {
            known = Arc::default();
        }
        (cached.version, known)
    };
    let zones = Arc::new(compute_zones(table, column, &known));
    let mut cached = table.statistics.lock();
    if cached.version == version {
        cached.zones.insert(column, zones.clone());
    }
    zones
}

/// Whether [`gather_appended_statistics`] finds the zones of a column of type `ty` (the others' are found when asked).
fn gathers_zones(ty: &LogicalType) -> bool {
    (nested_element_type(ty).is_none() && has_ordered_statistics(ty))
        || matches!(
            ty.id(),
            LogicalTypeId::Interval | LogicalTypeId::Uuid | LogicalTypeId::Enum
        )
}

/// The zones and distinct values of some vectors of a morsel of rows that a thread sank, found by that thread while
/// the rows are fresh ([`morsel_statistics`]), for [`gather_appended_statistics`] to take rather than read the rows
/// again: of each full chunk whose first row is a multiple of a vector into the morsel, which is a vector of the table
/// where the morsel starts on one.
#[derive(Debug)]
pub(crate) struct MorselStatistics {
    /// the first rows in the morsel of the chunks these are of
    offsets: Vec<usize>,
    /// per column, the zone of each of those chunks; none for a column whose zones aren't gathered
    zones: Vec<Vec<ColumnZone>>,
    /// per column, the distinct values of those chunks: `None` for a column without a count, or whose values could
    /// not be hashed
    distinct: Vec<Option<crate::optimizer::distinct_statistics::DistinctState>>,
}

/// The [`MorselStatistics`] of `rows`, a morsel that a thread sank. `chunks` are the statistics of each of its chunks
/// (`statistics::chunk_statistics`), if it has them: where they are what [`add_to_zone`] would find, they are the zone.
pub(crate) fn morsel_statistics(
    rows: &pintaildb_common::column_data::ColumnDataCollection,
    chunks: Option<&[Option<Vec<crate::catalog::ColumnStatistics>>]>,
) -> MorselStatistics {
    use crate::optimizer::distinct_statistics::{DistinctState, type_is_supported};
    let types = rows.types();
    let zoned: Vec<bool> = types.iter().map(gathers_zones).collect();
    let mut stats = MorselStatistics {
        offsets: Vec::new(),
        zones: vec![Vec::new(); types.len()],
        distinct: types
            .iter()
            .map(|ty| type_is_supported(ty).then(DistinctState::default))
            .collect(),
    };
    let mut at = 0;
    for (index, chunk) in rows.chunks().enumerate() {
        let known = chunks.and_then(|chunks| chunks.get(index)).and_then(Option::as_ref);
        if chunk.len() == STANDARD_VECTOR_SIZE && at % STANDARD_VECTOR_SIZE == 0 {
            stats.offsets.push(at);
            for (column, ty) in types.iter().enumerate() {
                let vector = chunk.column(column);
                if let Some(state) = &mut stats.distinct[column]
                    && !state.update(ty, vector, chunk.len())
                {
                    stats.distinct[column] = None;
                }
                if zoned[column] {
                    let zone = match known.and_then(|known| zone_of_stats(vector, &known[column])) {
                        Some(zone) => zone,
                        None => {
                            let mut zone = ColumnZone::default();
                            add_to_zone(&mut zone, vector, chunk.len());
                            zone
                        }
                    };
                    stats.zones[column].push(zone);
                }
            }
        }
        at += chunk.len();
    }
    stats
}

/// What a first query of a table in memory whose rows were all just written would otherwise read every value for, on
/// one thread: the zones of its columns per vector and per row group, as [`vector_zones_of`] and [`zones_of`] find
/// them, and the distinct values of each, as `table_distinct_counts` counts them, worked out by `threads` threads at
/// once while the rows are fresh. C++ keeps both in the statistics of its segments as it appends. Columns of nested
/// or unordered values have their zones found when asked.
///
/// `known` are the statistics that threads found of the morsels they sank, each with the row of the table it starts
/// at ([`MorselStatistics`]): the vectors they cover are not read again, which they would be after the load, on fewer
/// threads (by row group), with the rows no longer in the cache. A load of 10M rows from Parquet at 8 threads spent
/// about a quarter of its workers' time in that pass.
pub(crate) fn gather_appended_statistics(
    table: &TableCatalogEntry,
    threads: usize,
    known: &[(usize, MorselStatistics)],
) {
    use crate::optimizer::distinct_statistics::{DistinctState, type_is_supported};
    if table.source().is_some() {
        return;
    }
    let version = {
        let cached = table.statistics.lock();
        if cached.unreported || !cached.analyzed.is_empty() {
            return;
        }
        cached.version
    };
    let types = table.types();
    let zoned: Vec<bool> = types.iter().map(gathers_zones).collect();
    let counted: Vec<bool> = types.iter().map(type_is_supported).collect();
    let (rows, in_source) = table.rows_in_memory_from();
    if in_source != 0 || rows.is_empty() {
        return;
    }
    let chunks = rows.chunk_count();
    // every chunk but the last full, so that chunk `i` is vector `i`
    if (0..chunks.saturating_sub(1)).any(|index| rows.chunk(index).len() != STANDARD_VECTOR_SIZE) {
        return;
    }
    // the morsels that start on a vector, and for each vector they cover, which morsel and which of its chunks
    let known: Vec<(usize, &MorselStatistics)> = known
        .iter()
        .filter(|(start, stats)| {
            start.is_multiple_of(STANDARD_VECTOR_SIZE)
                && stats.zones.len() == types.len()
                && stats
                    .offsets
                    .iter()
                    .all(|offset| (start + offset + STANDARD_VECTOR_SIZE) <= rows.len())
        })
        .map(|(start, stats)| (*start, stats))
        .collect();
    let mut covered: Vec<Option<(usize, usize)>> = vec![None; chunks];
    for (morsel, (start, stats)) in known.iter().enumerate() {
        for (k, offset) in stats.offsets.iter().enumerate() {
            covered[(start + offset) / STANDARD_VECTOR_SIZE] = Some((morsel, k));
        }
    }
    let per_group = table.chunks_per_row_group();
    let groups = chunks.div_ceil(per_group);
    let threads = threads.clamp(1, groups);
    // per thread, per column: the zones of its vectors and of its row groups, and its distinct values
    let part = |thread: usize| {
        let (first, last) = (groups * thread / threads, groups * (thread + 1) / threads);
        (0..types.len())
            .map(|column| {
                let mut vectors = Vec::new();
                let mut row_groups = Vec::with_capacity(last - first);
                let mut distinct = counted[column].then(DistinctState::default);
                for group in first..last {
                    let mut whole: Option<ColumnZone> = None;
                    let vectors_of_group = group * per_group..((group + 1) * per_group).min(chunks);
                    for (index, &at) in covered
                        .iter()
                        .enumerate()
                        .take(vectors_of_group.end)
                        .skip(vectors_of_group.start)
                    {
                        let zone = if let Some((morsel, k)) = at {
                            // counted with its morsel, whose distinct values are merged below
                            if !zoned[column] {
                                continue;
                            }
                            known[morsel].1.zones[column][k].clone()
                        } else {
                            let chunk = rows.chunk(index);
                            let vector = chunk.column(column);
                            if let Some(state) = &mut distinct
                                && !state.update(&types[column], vector, chunk.len())
                            {
                                distinct = None;
                            }
                            if !zoned[column] {
                                continue;
                            }
                            let mut zone = ColumnZone::default();
                            add_to_zone(&mut zone, vector, chunk.len());
                            zone
                        };
                        match &mut whole {
                            Some(whole) => merge_zone(whole, &zone),
                            None => whole = Some(zone.clone()),
                        }
                        vectors.push(zone);
                    }
                    row_groups.push(whole.unwrap_or_default());
                }
                (vectors, row_groups, distinct)
            })
            .collect::<Vec<_>>()
    };
    let parts = if threads == 1 {
        vec![part(0)]
    } else {
        super::workers::scoped(threads, part)
    };
    drop(rows);
    let mut distinct = Vec::with_capacity(types.len());
    let mut cached = table.statistics.lock();
    if cached.version != version || cached.unreported || !cached.analyzed.is_empty() {
        return;
    }
    for column in 0..types.len() {
        if zoned[column] {
            let (mut vectors, mut row_groups) = (Vec::with_capacity(chunks), Vec::with_capacity(groups));
            for part in &parts {
                vectors.extend_from_slice(&part[column].0);
                row_groups.extend_from_slice(&part[column].1);
            }
            cached.vector_zones.insert((column, String::new()), Arc::new(vectors));
            cached.zones.insert(column, Arc::new(row_groups));
        }
        // a column whose values could not be hashed has no count, as `compute_distinct_counts` leaves it
        let mut states = parts
            .iter()
            .map(|part| part[column].2.as_ref())
            .chain(known.iter().map(|(_, stats)| stats.distinct[column].as_ref()));
        distinct.push(states.next().flatten().cloned().and_then(|mut state| {
            for other in states {
                state.merge(other?);
            }
            Some(state.count())
        }));
    }
    cached.distinct = Some(Arc::new(crate::catalog::TableDistinctCounts {
        rows: table.row_count() as u64,
        columns: distinct,
    }));
}

/// The argument of a call of `name` that its result follows, in order or reversed, while the others are constant.
/// Whether a function of one argument follows the order of it (`true`) or reverses it (`false`),
/// where its `ArgProperties` say it does either.
pub(crate) fn unary_monotonicity(name: &str) -> Option<bool> {
    if MONOTONE_FUNCTIONS.contains(&name) {
        return Some(true);
    }
    MONOTONE_ARGUMENTS
        .iter()
        .find(|(function, at, _)| *function == name && *at == 0)
        .map(|&(_, _, increasing)| increasing)
}

fn monotone_argument(name: &str, children: &[BoundExpr]) -> Option<(usize, bool)> {
    MONOTONE_ARGUMENTS
        .iter()
        .find(|(function, at, _)| {
            *function == name
                && *at < children.len()
                && !children[*at].is_foldable()
                && children.iter().enumerate().all(|(i, c)| i == *at || c.is_foldable())
        })
        .map(|&(_, at, increasing)| (at, increasing))
}

/// The values an expression can have in a group.
enum Range {
    /// nothing is known
    Unknown,
    /// only NULL
    Null,
    Bounds(Value, Value),
}

/// The zones of a scan's output columns for one group: what is known of the column at each position.
struct Group<'a> {
    zone: &'a dyn Fn(usize) -> Option<ColumnZone>,
    /// the statistics of the VARIANT columns, where they are known
    variant: Option<&'a dyn Fn(usize) -> Option<crate::catalog::ColumnStatistics>>,
    /// the zones are those of the row groups of a table, which of a LIST, ARRAY or MAP know only its NULLs and its
    /// elements, and may have to read the column for that
    of_table: bool,
}

/// The zone of the output column `index` of a scan of `table` reading `column_ids`, in row group `group`.
fn table_zone(
    table: &TableCatalogEntry,
    column_ids: &[usize],
    group: usize,
    rows: usize,
    index: usize,
) -> Option<ColumnZone> {
    let column = *column_ids.get(index)?;
    if column == COLUMN_IDENTIFIER_ROW_ID {
        let size = table.row_group_size();
        let first = group * size;
        let last = (first + size).min(rows).checked_sub(1)?;
        let ids = table.row_ids(rows);
        return Some(ColumnZone {
            min: Some(Value::bigint(ids.id(first) as i64)),
            max: Some(Value::bigint(ids.id(last) as i64)),
            ..ColumnZone::default()
        });
    }
    let zones = zones_of(table, column);
    let zone = zones.get(group)?;
    (!zone.unknown).then(|| zone.clone())
}

/// Whether no row can make `filter` true, where `zone` gives what is known of the column at each position of
/// the rows `filter` reads (`ExpressionFilter::CheckStatistics`).
pub fn never_true(zone: &dyn Fn(usize) -> Option<ColumnZone>, filter: &BoundExpr) -> bool {
    Group {
        zone,
        variant: None,
        of_table: false,
    }
    .never_true(filter)
}

/// [`never_true`], where `variant` gives the statistics of the VARIANT columns, which the paths of them cast to
/// a type have bounds by (`VariantExtractPropagateStats`, `StatisticsPropagateVariant`).
pub fn never_true_with_variants(
    zone: &dyn Fn(usize) -> Option<ColumnZone>,
    variant: &dyn Fn(usize) -> Option<crate::catalog::ColumnStatistics>,
    filter: &BoundExpr,
) -> bool {
    Group {
        zone,
        variant: Some(variant),
        of_table: false,
    }
    .never_true(filter)
}

impl Group<'_> {
    fn zone(&self, index: usize) -> Option<ColumnZone> {
        (self.zone)(index).filter(|zone| !zone.unknown)
    }

    /// The zone of the values of the column at `index`, of type `ty`: `None` for a nested one of which only the
    /// elements have bounds. Of a table that is known without its zones, so those aren't made for a filter that has no
    /// use for them.
    fn value_zone(&self, ty: &LogicalType, index: usize) -> Option<ColumnZone> {
        if self.of_table && matches!(ty.id(), LogicalTypeId::List | LogicalTypeId::Array | LogicalTypeId::Map) {
            return None;
        }
        self.zone(index).filter(|zone| zone.elements.is_none())
    }

    fn column_range(&self, ty: &LogicalType, index: usize) -> Range {
        match self.value_zone(ty, index) {
            None => Range::Unknown,
            Some(ColumnZone {
                min: Some(min),
                max: Some(max),
                ..
            }) => Range::Bounds(min, max),
            Some(_) => Range::Null,
        }
    }

    fn range(&self, expr: &BoundExpr) -> Range {
        if let Some(variant) = self.variant
            && matches!(expr.kind, BoundExprKind::Cast { try_cast: false, .. })
            && let Some(stats) = crate::optimizer::variant_statistics::variant_path_statistics(expr, variant)
        {
            return match (stats.min, stats.max) {
                _ if !stats.can_be_valid => Range::Null,
                (Some(min), Some(max)) => Range::Bounds(min, max),
                _ => Range::Unknown,
            };
        }
        match &expr.kind {
            BoundExprKind::Reference(index) => self.column_range(&expr.return_type, *index),
            BoundExprKind::Cast { child, .. } if child.return_type == expr.return_type => self.range(child),
            // a timestamp in another unit sorts the same; a value that doesn't fit leaves the range unknown
            BoundExprKind::Cast {
                child, try_cast: false, ..
            } if (is_timestamp(&child.return_type) && is_timestamp(&expr.return_type))
                || (is_timestamp_tz(&child.return_type) && is_timestamp_tz(&expr.return_type)) =>
            {
                // the infinities sort above the smallest values, and a cast to another unit moves those: of bounds
                // that hold one, nothing is known
                let infinite = |value: &Value| value.try_to_string().is_ok_and(|text| text.contains("infinity"));
                // the smallest value sorts below -infinity: bounds from it hold -infinity
                let below_infinity = |value: &Value| matches!(value.data(), pintaildb_common::value::ValueData::Int64(raw) if *raw == i64::MIN);
                match self.through(expr, child) {
                    Range::Bounds(min, max)
                        if [&min, &max].into_iter().any(infinite)
                            || matches!(self.range(child), Range::Bounds(ref a, ref b)
                                if infinite(a) || infinite(b) || below_infinity(a)) =>
                    {
                        Range::Unknown
                    }
                    other => other,
                }
            }
            // a TRY_CAST gives NULL for what doesn't fit, and the order of the rest; of bounds that don't fit
            // nothing is known
            BoundExprKind::Cast { child, .. } if keeps_order(&child.return_type, &expr.return_type) => {
                self.through(expr, child)
            }
            // the date parts of an INTERVAL do not follow its order (1 year and 400 days)
            // ICU's functions on TIMESTAMPTZ that are not monotone are function calls of unknown range
            BoundExprKind::Function { function, children, .. }
                if !crate::planner::expression::icu_monotone(
                    &function.name,
                    children,
                    &children.iter().map(|c| c.return_type.clone()).collect::<Vec<_>>(),
                ) =>
            {
                Range::Unknown
            }
            BoundExprKind::Function { function, children, .. }
                if children.len() == 1
                    && MONOTONE_FUNCTIONS.contains(&function.name.as_str())
                    && children[0].return_type.id() != LogicalTypeId::Interval =>
            {
                self.through(expr, &children[0])
            }
            // what follows the order of a timestamp does not follow that of an INTERVAL: epoch counts 365.25 days
            // a year where the comparison counts 360
            BoundExprKind::Function { function, children, .. }
                if monotone_argument(&function.name, children)
                    .is_some_and(|(at, _)| children[at].return_type.id() != LogicalTypeId::Interval) =>
            {
                let (varying, increasing) = monotone_argument(&function.name, children).expect("checked");
                self.monotone(expr, varying, increasing)
            }
            // a cast of NULL is NULL, whether it could convert the values or not
            BoundExprKind::Cast { child, .. } if matches!(self.range(child), Range::Null) => Range::Null,
            BoundExprKind::Constant(value) if value.is_null() => Range::Null,
            BoundExprKind::Constant(value) => Range::Bounds(value.clone(), value.clone()),
            // `PropagateCaseExpression`: what any branch gives
            BoundExprKind::Case { checks, else_expr } => {
                let branches = checks.iter().map(|(_, then)| then).chain(std::iter::once(&**else_expr));
                self.union(branches)
            }
            BoundExprKind::Function { function, children, .. } => self.function_range(expr, &function.name, children),
            BoundExprKind::Operator {
                op: BoundOperator::Coalesce,
                children,
            } => self.union(children.iter()),
            _ => Range::Unknown,
        }
    }

    /// Whether `x != a AND x != b ...` among `conjuncts` leaves no value of the range of an integer column in
    /// the group (a NOT IN list that covers it).
    fn excludes_every_value(&self, conjuncts: &[BoundExpr]) -> bool {
        let mut excluded: std::collections::HashMap<usize, std::collections::HashSet<i128>> = Default::default();
        for conjunct in conjuncts {
            let BoundExprKind::Comparison {
                op: ComparisonOp::NotEqual,
                left,
                right,
            } = &conjunct.kind
            else {
                continue;
            };
            let (index, constant) = match (&left.kind, &right.kind) {
                (BoundExprKind::Reference(index), BoundExprKind::Constant(c))
                | (BoundExprKind::Constant(c), BoundExprKind::Reference(index)) => (*index, c),
                _ => continue,
            };
            if let Some(value) = constant.as_i128() {
                excluded.entry(index).or_default().insert(value);
            }
        }
        excluded.into_iter().any(|(index, values)| {
            let Some(zone) = self.zone(index) else {
                return false;
            };
            let (Some(min), Some(max)) = (zone.min.as_ref(), zone.max.as_ref()) else {
                return false;
            };
            if !min.logical_type().is_integral() {
                return false;
            }
            let (Some(min), Some(max)) = (min.as_i128(), max.as_i128()) else {
                return false;
            };
            // a range wider than `i128` (HUGEINT values at both ends) is never covered by the excluded values
            let narrow = max
                .checked_sub(min)
                .is_some_and(|width| width >= 0 && width < values.len() as i128);
            narrow && (min..=max).all(|v| values.contains(&v))
        })
    }

    /// The zone of the elements of a LIST or ARRAY column in the group, or of the values of a MAP
    /// (also through `map_values`).
    fn elements(&self, expr: &BoundExpr) -> Option<ColumnZone> {
        match &expr.kind {
            BoundExprKind::Reference(index) => self.zone(*index)?.elements.map(|zone| *zone),
            BoundExprKind::Function { function, children, .. }
                if function.name == "map_values" && children.len() == 1 =>
            {
                self.elements(&children[0])
                    .filter(|_| children[0].return_type.id() == LogicalTypeId::Map)
            }
            // `list_transform(l, x -> f(x))`: f of the elements' range, for a lambda that reads nothing else
            BoundExprKind::ListLambda {
                kind: crate::planner::expression::LambdaKind::Transform,
                list,
                captures,
                body,
                ..
            } if captures.is_empty() => {
                let inner = self.elements(list)?;
                let zone = move |index: usize| (index == 0).then(|| inner.clone());
                let range = Group {
                    zone: &zone,
                    variant: None,
                    of_table: false,
                }
                .range(body);
                match range {
                    Range::Bounds(min, max) => Some(ColumnZone {
                        min: Some(min),
                        max: Some(max),
                        ..ColumnZone::default()
                    }),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The fewest and most bytes of the strings of a column in the group, and whether any is unicode.
    fn lengths(&self, expr: &BoundExpr) -> Option<(u64, u64, bool)> {
        let BoundExprKind::Reference(index) = &expr.kind else {
            return None;
        };
        let zone = self.value_zone(&expr.return_type, *index)?;
        let (low, high) = zone.lengths?;
        Some((low, high, zone.has_unicode))
    }

    /// Whether `expr` can be NULL in the group: a column with NULLs, or anything that is not known never to be.
    fn may_be_null(&self, expr: &BoundExpr) -> bool {
        match &expr.kind {
            BoundExprKind::Constant(value) => value.is_null(),
            BoundExprKind::Reference(index) => self.zone(*index).is_none_or(|zone| zone.has_null),
            BoundExprKind::Cast {
                child, try_cast: false, ..
            } => self.may_be_null(child),
            _ => true,
        }
    }

    /// The range of what is any of `exprs`.
    fn union<'e>(&self, exprs: impl Iterator<Item = &'e BoundExpr>) -> Range {
        let is = |op, a: &Value, b: &Value| compare_values(op, a, b) == Some(true);
        let mut result = Range::Null;
        for expr in exprs {
            result = match (result, self.range(expr)) {
                (Range::Unknown, _) | (_, Range::Unknown) => return Range::Unknown,
                (Range::Null, other) | (other, Range::Null) => other,
                (Range::Bounds(a_min, a_max), Range::Bounds(b_min, b_max)) => Range::Bounds(
                    if is(ComparisonOp::LessThan, &b_min, &a_min) {
                        b_min
                    } else {
                        a_min
                    },
                    if is(ComparisonOp::GreaterThan, &b_max, &a_max) {
                        b_max
                    } else {
                        a_max
                    },
                ),
            };
        }
        result
    }

    /// The statistics of a function of the columns (`FunctionStatistics` of `coalesce`, `greatest`, `least`, the
    /// arithmetic operators and the date parts).
    fn function_range(&self, expr: &BoundExpr, name: &str, children: &[BoundExpr]) -> Range {
        let is = |op, a: &Value, b: &Value| compare_values(op, a, b) == Some(true);
        let constant = |e: &BoundExpr| match &e.kind {
            BoundExprKind::Constant(value) if !value.is_null() => Some(value.clone()),
            _ => None,
        };
        let sign = |value: &Value| -> Option<Ordering> {
            let zero = crate::execution::parquet::try_cast_value(&Value::integer(0), value.logical_type())?;
            if is(ComparisonOp::GreaterThan, value, &zero) {
                Some(Ordering::Greater)
            } else if is(ComparisonOp::LessThan, value, &zero) {
                Some(Ordering::Less)
            } else {
                Some(Ordering::Equal)
            }
        };
        match (name, children) {
            ("coalesce", _) => self.union(children.iter()),
            // `abs` keeps the order of values that are not negative, and reverses that of values that are not positive
            ("abs", [child]) => match self.range(child) {
                Range::Bounds(min, _) if sign(&min).is_some_and(|s| s != Ordering::Less) => {
                    self.monotone(expr, 0, true)
                }
                Range::Bounds(_, max) if sign(&max).is_some_and(|s| s != Ordering::Greater) => {
                    self.monotone(expr, 0, false)
                }
                Range::Bounds(min, max) => {
                    let BoundExprKind::Function { .. } = &expr.kind else {
                        return Range::Unknown;
                    };
                    let at = |value: &Value| {
                        let mut call = expr.clone();
                        if let BoundExprKind::Function { children, .. } = &mut call.kind {
                            children[0] = BoundExpr::constant(value.clone());
                        }
                        try_evaluate_scalar(&call).filter(|result| !result.is_null())
                    };
                    let zero = crate::execution::parquet::try_cast_value(&Value::integer(0), &expr.return_type);
                    match (at(&min), at(&max), zero) {
                        (Some(low), Some(high), Some(zero)) => Range::Bounds(
                            zero,
                            if is(ComparisonOp::GreaterThan, &low, &high) {
                                low
                            } else {
                                high
                            },
                        ),
                        _ => Range::Unknown,
                    }
                }
                other => other,
            },
            // `s || ''` and `replace(s, a, a)` are `s`
            ("||", [input, other]) | ("||", [other, input])
                if constant(other).and_then(|v| v.try_to_string().ok()).as_deref() == Some("") =>
            {
                self.range(input)
            }
            ("replace", [input, from, to])
                if constant(from).is_some()
                    && constant(from).map(|v| v.try_to_string().ok())
                        == constant(to).map(|v| v.try_to_string().ok()) =>
            {
                self.range(input)
            }
            // `PropagateModuloStats` of integers: the bounds of the dividend and the divisor
            ("%", [input, divisor]) if expr.return_type.is_integral() => {
                let (Range::Bounds(lmin, lmax), Range::Bounds(rmin, rmax)) = (self.range(input), self.range(divisor))
                else {
                    return Range::Unknown;
                };
                let null_on_zero =
                    matches!(&expr.kind, BoundExprKind::Function { function, .. } if function.null_on_zero);
                let bounds = match (lmin.as_i128(), lmax.as_i128(), rmin.as_i128(), rmax.as_i128()) {
                    (Some(a), Some(b), Some(c), Some(d)) => crate::optimizer::statistics::integer_modulo_bounds(
                        (a, b),
                        (c, d),
                        &expr.return_type,
                        null_on_zero,
                    ),
                    _ => None,
                };
                let bound = |n: i128| crate::execution::parquet::try_cast_value(&Value::hugeint(n), &expr.return_type);
                match bounds.map(|(min, max)| (bound(min), bound(max))) {
                    Some((Some(min), Some(max))) => Range::Bounds(min, max),
                    _ => Range::Unknown,
                }
            }
            // the lengths of strings (`StringStats`): in bytes, and in characters, which without unicode
            // are bytes and with it at least a quarter of them
            (
                "length" | "len" | "char_length" | "character_length" | "length_grapheme" | "strlen" | "octet_length",
                [input],
            ) if self.lengths(input).is_some() => {
                let (low, high, unicode) = self.lengths(input).expect("checked");
                let bytes = matches!(name, "strlen" | "octet_length");
                let low = if bytes || !unicode {
                    low
                } else if name == "length_grapheme" {
                    0
                } else {
                    low.div_ceil(4)
                };
                let bound =
                    |n: u64| crate::execution::parquet::try_cast_value(&Value::bigint(n as i64), &expr.return_type);
                match (bound(low), bound(high)) {
                    (Some(low), Some(high)) => Range::Bounds(low, high),
                    _ => Range::Unknown,
                }
            }
            // a needle in the prefix that all strings of the group share (of the bytes C++ keeps of the bounds)
            // is in all of them
            ("contains", [input, needle])
                if constant(needle)
                    .and_then(|n| n.try_to_string().ok())
                    .is_some_and(|needle| {
                        let Range::Bounds(min, max) = self.range(input) else {
                            return false;
                        };
                        let (Ok(min), Ok(max)) = (min.try_to_string(), max.try_to_string()) else {
                            return false;
                        };
                        let shared = min
                            .bytes()
                            .zip(max.bytes())
                            .take(STRING_STATISTICS_BYTES)
                            .take_while(|(a, b)| a == b)
                            .count();
                        min.get(..shared).is_some_and(|prefix| prefix.contains(needle.as_str()))
                    }) =>
            {
                Range::Bounds(Value::boolean(true), Value::boolean(true))
            }
            // a needle longer than every string is in none of them
            ("contains" | "suffix" | "ends_with", [input, needle])
                if self.lengths(input).is_some()
                    && constant(needle)
                        .and_then(|n| n.try_to_string().ok())
                        .is_some_and(|n| n.len() as u64 > self.lengths(input).expect("checked").1) =>
            {
                Range::Bounds(Value::boolean(false), Value::boolean(false))
            }
            // `upper` and `lower` work on each character: strings that share a prefix (of the 12 bytes C++
            // keeps of the bounds) give strings that share its converted prefix
            ("upper" | "lower" | "ucase" | "lcase", [input]) => {
                let Range::Bounds(min, max) = self.range(input) else {
                    return self.range(input);
                };
                let (Ok(min), Ok(max)) = (min.try_to_string(), max.try_to_string()) else {
                    return Range::Unknown;
                };
                let shared: String = min
                    .chars()
                    .zip(max.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(a, _)| a)
                    .scan(0, |bytes, c| {
                        *bytes += c.len_utf8();
                        (*bytes <= STRING_STATISTICS_BYTES).then_some(c)
                    })
                    .collect();
                if shared.is_empty() || !shared.is_ascii() {
                    return Range::Unknown;
                }
                let prefix = if matches!(name, "upper" | "ucase") {
                    shared.to_ascii_uppercase()
                } else {
                    shared.to_ascii_lowercase()
                };
                let mut above = prefix.clone();
                above.push(char::MAX);
                Range::Bounds(Value::varchar(prefix), Value::varchar(above))
            }
            // comparisons of intervals go by their normalized form already
            ("normalized_interval", [_]) => self.monotone(expr, 0, true),
            // `substring(s, k)` of strings that share their first k - 1 characters sorts as the strings do
            // `s[:]` is `s`, and `s[:n]` a prefix of it, which sorts as it does
            ("array_slice" | "list_slice", [input, start, end])
                if expr.return_type.id() == LogicalTypeId::Varchar
                    && start.return_type.id() == LogicalTypeId::List
                    && matches!(end.kind, BoundExprKind::Constant(_)) =>
            {
                if end.return_type.id() == LogicalTypeId::List {
                    self.range(input)
                } else {
                    self.monotone(expr, 0, true)
                }
            }
            ("substring" | "substr" | "array_slice" | "list_slice", [input, start, rest @ ..])
                if expr.return_type.id() == LogicalTypeId::Varchar
                    && rest.iter().all(|r| matches!(r.kind, BoundExprKind::Constant(_)))
                    && constant(start).and_then(|v| v.as_i128()).is_some_and(|k| k >= 0)
                    && matches!(self.range(input), Range::Bounds(ref min, ref max) if {
                        let k = (constant(start).and_then(|v| v.as_i128()).expect("checked") as usize).max(1);
                        match (min.try_to_string(), max.try_to_string()) {
                            (Ok(min), Ok(max)) => {
                                let shared = min.chars().zip(max.chars()).take_while(|(a, b)| a == b).count();
                                // C++ knows the shared prefix only within the 12 bytes it keeps
                                shared >= k - 1 && min.chars().count() >= k - 1 && k - 1 <= STRING_STATISTICS_BYTES
                            }
                            _ => false,
                        }
                    }) =>
            {
                self.monotone(expr, 0, true)
            }
            // a time part of values that share the larger units follows them: `hour` within a day,
            // `minute` within an hour, `second` and the smaller ones within a minute
            ("hour" | "minute" | "second" | "millisecond" | "microsecond" | "nanosecond", [input]) => {
                match self.range(input) {
                    Range::Bounds(min, max) => {
                        let larger: &[&str] = match name {
                            "hour" => &["year", "doy"],
                            "minute" => &["year", "doy", "hour"],
                            _ => &["year", "doy", "hour", "minute"],
                        };
                        let same = larger.iter().all(|part| {
                            super::zone_map::evaluate_part(part, &min) == super::zone_map::evaluate_part(part, &max)
                        });
                        if same {
                            self.monotone(expr, 0, true)
                        } else {
                            Range::Unknown
                        }
                    }
                    other => other,
                }
            }
            // `week` of dates in one ISO year follows them
            ("week" | "weekofyear", [input]) => match self.range(input) {
                Range::Bounds(min, max) => {
                    let iso_year = |value: &Value| super::zone_map::evaluate_part("isoyear", value);
                    match (iso_year(&min), iso_year(&max)) {
                        (Some(a), Some(b)) if a == b => self.monotone(expr, 0, true),
                        _ => Range::Unknown,
                    }
                }
                other => other,
            },
            // an element of a LIST or ARRAY, or a value of a MAP, lies within what the group's elements are
            ("array_extract" | "list_extract" | "list_element" | "map_extract_value", [input, _])
                if self.elements(input).is_some()
                    && (input.return_type.id() == LogicalTypeId::Map
                        || expr.return_type == *input.return_type.child_type().expect("a nested type")) =>
            {
                let elements = self.elements(input).expect("checked");
                match (elements.min, elements.max) {
                    (Some(min), Some(max)) => Range::Bounds(min, max),
                    _ => Range::Null,
                }
            }
            // the position of a value outside of the bounds of the elements is NULL
            ("list_position" | "list_indexof" | "array_position" | "array_indexof", [input, value])
                if constant(value).is_some() && self.elements(input).is_some() =>
            {
                let elements = self.elements(input).expect("checked");
                let value = constant(value).expect("checked");
                let outside = outside_elements(&value, &elements);
                if outside { Range::Null } else { Range::Unknown }
            }
            // a list holds no value outside of the bounds of its elements
            ("list_contains" | "list_has" | "array_contains" | "array_has" | "contains", [input, value])
                if constant(value).is_some() && self.elements(input).is_some() =>
            {
                let elements = self.elements(input).expect("checked");
                let value = constant(value).expect("checked");
                let outside = outside_elements(&value, &elements);
                if outside {
                    Range::Bounds(Value::boolean(false), Value::boolean(false))
                } else {
                    Range::Unknown
                }
            }
            // `isnan`: NaN sorts above every number, so the bounds tell
            ("isnan", [input]) => match self.range(input) {
                Range::Bounds(min, max) => {
                    let nan = |v: &Value| match v.data() {
                        pintaildb_common::value::ValueData::Float(f) => Some(f.is_nan()),
                        pintaildb_common::value::ValueData::Double(d) => Some(d.is_nan()),
                        _ => None,
                    };
                    match (nan(&min), nan(&max)) {
                        (Some(low), Some(high)) => Range::Bounds(Value::boolean(low), Value::boolean(high)),
                        _ => Range::Unknown,
                    }
                }
                other => other,
            },
            // `PowerStats`: a power above 0 of what is never negative grows with it
            ("power" | "pow", [base, exponent])
                if constant(exponent).is_some_and(|e| sign(&e) == Some(Ordering::Greater))
                    && matches!(self.range(base), Range::Bounds(min, _) if sign(&min) != Some(Ordering::Less)) =>
            {
                self.monotone(expr, 0, true)
            }
            // `PropagatePowStats`, where the rule above does not apply
            ("pow" | "power" | "**" | "^", [base, exponent]) => {
                let float = |value: &Value| value.try_to_string().ok()?.parse::<f64>().ok();
                let Range::Bounds(exponent_min, exponent_max) = self.range(exponent) else {
                    return Range::Unknown;
                };
                let base = match self.range(base) {
                    Range::Bounds(min, max) => float(&min).zip(float(&max)),
                    _ => None,
                };
                let bounds = float(&exponent_min)
                    .zip(float(&exponent_max))
                    .and_then(|exponent| crate::optimizer::statistics::power_bounds(base, exponent));
                match bounds {
                    Some((min, max)) => Range::Bounds(Value::double(min), Value::double(max)),
                    None => Range::Unknown,
                }
            }
            ("__internal_barrier", [child]) => self.range(child),
            // a prefix of a string sorts as the string does
            ("left" | "substring" | "substr", [_, ..])
                if children[1..].iter().all(|c| constant(c).is_some())
                    // a negative count of `left` drops characters from the end: no prefix
                    && ((name == "left" && constant(&children[1]).and_then(|v| v.as_i128()).is_some_and(|n| n >= 0))
                        || constant(&children[1]).and_then(|v| v.try_to_string().ok()).as_deref() == Some("1")) =>
            {
                self.monotone(expr, 0, true)
            }
            ("greatest" | "least", [_, ..]) => {
                let greatest = name == "greatest";
                // `greatest` and `least` skip NULLs: where an argument can be NULL, the result can be any other one
                if children.iter().any(|child| self.may_be_null(child)) {
                    return self.union(children.iter());
                }
                let mut bounds: Option<(Value, Value)> = None;
                for child in children {
                    let Range::Bounds(min, max) = self.range(child) else {
                        return Range::Unknown;
                    };
                    bounds = Some(match bounds {
                        None => (min, max),
                        Some((a, b)) => {
                            let pick = |x: Value, y: Value| {
                                let op = if greatest {
                                    ComparisonOp::GreaterThan
                                } else {
                                    ComparisonOp::LessThan
                                };
                                if is(op, &y, &x) { y } else { x }
                            };
                            (pick(a, min), pick(b, max))
                        }
                    });
                }
                bounds.map_or(Range::Unknown, |(min, max)| Range::Bounds(min, max))
            }
            // a function of one column and a constant that keeps or reverses the order of values
            // adding months clamps to the end of the month, which does not keep the order of timestamps
            ("+" | "-", [left, right])
                if [left, right].into_iter().any(|side| {
                    constant(side).is_some_and(
                        |c| matches!(c.data(), pintaildb_common::value::ValueData::Interval(i) if i.months != 0),
                    )
                }) =>
            {
                Range::Unknown
            }
            // `PropagateNumericStats` of two varying operands: the sum (or difference) of their bounds, where it
            // cannot overflow
            ("+" | "-", [left, right])
                if constant(left).is_none()
                    && constant(right).is_none()
                    && matches!(
                        expr.return_type.id(),
                        LogicalTypeId::Float
                            | LogicalTypeId::Double
                            | LogicalTypeId::TinyInt
                            | LogicalTypeId::SmallInt
                            | LogicalTypeId::Integer
                            | LogicalTypeId::BigInt
                    ) =>
            {
                let (Range::Bounds(left_min, left_max), Range::Bounds(right_min, right_max)) =
                    (self.range(left), self.range(right))
                else {
                    return Range::Unknown;
                };
                let (low, high) = if name == "+" {
                    ((&left_min, &right_min), (&left_max, &right_max))
                } else {
                    ((&left_min, &right_max), (&left_max, &right_min))
                };
                let combine = |a: &Value, b: &Value| -> Option<Value> {
                    let ty = &expr.return_type;
                    let text = if matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double) {
                        let (a, b) = (
                            a.try_to_string().ok()?.parse::<f64>().ok()?,
                            b.try_to_string().ok()?.parse::<f64>().ok()?,
                        );
                        let result = if name == "+" { a + b } else { a - b };
                        if result.is_nan() {
                            "nan".to_string()
                        } else {
                            result.to_string()
                        }
                    } else {
                        let (a, b) = (a.as_i128()?, b.as_i128()?);
                        (if name == "+" {
                            a.checked_add(b)?
                        } else {
                            a.checked_sub(b)?
                        })
                        .to_string()
                    };
                    // an integer result outside its type is an overflow, which the bounds cannot tell
                    crate::execution::parquet::try_cast_value(&Value::varchar(text), ty)
                };
                match (combine(low.0, low.1), combine(high.0, high.1)) {
                    (Some(min), Some(max)) => Range::Bounds(min, max),
                    _ => Range::Unknown,
                }
            }
            ("+" | "-" | "*" | "/" | "//", [left, right]) => {
                let (varying, increasing) = match (constant(left), constant(right)) {
                    (None, Some(c)) => match (name, sign(&c)) {
                        ("+" | "-", _) => (0, true),
                        ("*" | "/" | "//", Some(Ordering::Greater)) => (0, true),
                        ("*" | "/" | "//", Some(Ordering::Less)) => (0, false),
                        _ => return Range::Unknown,
                    },
                    (Some(c), None) => match (name, sign(&c)) {
                        ("+", _) => (1, true),
                        ("-", _) => (1, false),
                        ("*", Some(Ordering::Greater)) => (1, true),
                        ("*", Some(Ordering::Less)) => (1, false),
                        // a constant that isn't negative over divisors that are all positive, or all negative: the
                        // larger the divisor, the smaller the quotient
                        ("/" | "//", Some(Ordering::Greater | Ordering::Equal)) => {
                            let Range::Bounds(min, max) = self.range(right) else {
                                return Range::Unknown;
                            };
                            if sign(&min) != Some(Ordering::Greater) && sign(&max) != Some(Ordering::Less) {
                                return Range::Unknown;
                            }
                            (1, false)
                        }
                        _ => return Range::Unknown,
                    },
                    _ => return Range::Unknown,
                };
                self.monotone(expr, varying, increasing)
            }
            // `DatePart::MonthOperator` and the like: within one year, the parts of the bounds
            ("month" | "quarter" | "dayofyear" | "doy" | "day" | "dayofmonth", [child]) => match self.range(child) {
                Range::Bounds(min, max) => {
                    // the year of a DATE or TIMESTAMP is the start of its text, the month follows it
                    let within = if matches!(name, "day" | "dayofmonth") { 7 } else { 4 };
                    let year = |value: &Value| {
                        value
                            .try_to_string()
                            .ok()
                            .map(|text| text.chars().take(within).collect::<String>())
                    };
                    if year(&min).is_some() && year(&min) == year(&max) {
                        self.monotone(expr, 0, true)
                    } else {
                        Range::Unknown
                    }
                }
                other => other,
            },
            // a deterministic function of what is one value in the group: that function of it
            _ if !expr.is_volatile() && !children.is_empty() => {
                // a column of the group with one value and no NULL, or a constant (a NULL in the group
                // would give the function of NULL too)
                let mut arguments = Vec::with_capacity(children.len());
                for child in children {
                    match &child.kind {
                        BoundExprKind::Constant(_) => arguments.push(child.clone()),
                        BoundExprKind::Reference(index) => match self.value_zone(&child.return_type, *index) {
                            Some(ColumnZone {
                                min: Some(min),
                                max: Some(max),
                                has_null,
                                ..
                            }) if (!has_null || !SPECIAL_NULL_HANDLING.contains(&name))
                                && compare_values(ComparisonOp::Equal, &min, &max) == Some(true)
                                // C++ keeps 12 bytes of a string bound, which do not tell a longer one
                                && min.try_to_string().map_or(true, |text| {
                                    min.logical_type().id() != LogicalTypeId::Varchar || text.len() <= STRING_STATISTICS_BYTES
                                })
                                // the sign of a floating point zero is not in the statistics
                                && !matches!(min.data(), pintaildb_common::value::ValueData::Float(f) if *f == 0.0 || f.is_nan())
                                && !matches!(min.data(), pintaildb_common::value::ValueData::Double(d) if *d == 0.0 || d.is_nan()) =>
                            {
                                arguments.push(BoundExpr::constant(min))
                            }
                            // a group of only NULLs; a nested column has no bounds of its own, only its elements do
                            Some(ColumnZone {
                                min: None,
                                max: None,
                                has_null: true,
                                elements: None,
                                ..
                            }) => arguments.push(BoundExpr::constant(Value::null(child.return_type.clone()))),
                            _ => return Range::Unknown,
                        },
                        _ => return Range::Unknown,
                    }
                }
                let BoundExprKind::Function {
                    function, is_operator, ..
                } = &expr.kind
                else {
                    return Range::Unknown;
                };
                let call = BoundExpr::new(
                    BoundExprKind::Function {
                        function: function.clone(),
                        children: arguments,
                        is_operator: *is_operator,
                    },
                    expr.return_type.clone(),
                );
                match crate::execution::expression_executor::try_evaluate_scalar(&call) {
                    Some(value) if value.is_null() => Range::Null,
                    Some(value) => Range::Bounds(value.clone(), value),
                    None => Range::Unknown,
                }
            }
            _ => Range::Unknown,
        }
    }

    /// The range of `expr`, whose child `varying` is the one that changes, in or against the order of its values.
    fn monotone(&self, expr: &BoundExpr, varying: usize, increasing: bool) -> Range {
        let BoundExprKind::Function { children, .. } = &expr.kind else {
            return Range::Unknown;
        };
        let at = |value: &Value| {
            let mut call = expr.clone();
            if let BoundExprKind::Function { children, .. } = &mut call.kind {
                children[varying] = BoundExpr::constant(value.clone());
            }
            try_evaluate_scalar(&call).filter(|result| !result.is_null())
        };
        match self.range(&children[varying]) {
            Range::Bounds(min, max) => match (at(&min), at(&max)) {
                (Some(low), Some(high)) if increasing => Range::Bounds(low, high),
                (Some(low), Some(high)) => Range::Bounds(high, low),
                _ => Range::Unknown,
            },
            other => other,
        }
    }

    /// The range of `expr`, a function of `child` that keeps the order of values.
    fn through(&self, expr: &BoundExpr, child: &BoundExpr) -> Range {
        let at = |value: &Value| {
            let mut call = expr.clone();
            for slot in call.children_mut() {
                *slot = BoundExpr::constant(value.clone());
            }
            try_evaluate_scalar(&call).filter(|result| !result.is_null())
        };
        match self.range(child) {
            Range::Bounds(min, max) => match (at(&min), at(&max)) {
                (Some(min), Some(max)) => Range::Bounds(min, max),
                _ => Range::Unknown,
            },
            other => other,
        }
    }

    /// Whether every row of the group is NULL or in `list`, or `list` has a NULL, so that none passes
    /// `child NOT IN (list)`.
    fn all_in_list(&self, child: &BoundExpr, list: &super::in_list::InList) -> bool {
        if list.has_null() {
            return true;
        }
        let BoundExprKind::Reference(index) = child.kind else {
            return self.never_true(&list.expression(child));
        };
        let Some(zone) = self.value_zone(&child.return_type, index).filter(|zone| !zone.unknown) else {
            return false;
        };
        let (Some(min), Some(max)) = (&zone.min, &zone.max) else {
            // no value but NULLs
            return true;
        };
        if min.logical_type().is_integral()
            && let (Some(min), Some(max)) = (min.as_i128(), max.as_i128())
        {
            return list.has_all(min, max);
        }
        // of other types only a group with a single value is known to be in the list
        compare_values(ComparisonOp::Equal, min, max) == Some(true) && self.never_true(&list.expression(child))
    }

    /// Whether no row of the group can make `expr` true.
    fn never_true(&self, expr: &BoundExpr) -> bool {
        match &expr.kind {
            BoundExprKind::InList { child, list } if list.is_negated() => self.all_in_list(child, list),
            BoundExprKind::InList { child, list } => self.never_true(&list.expression(child)),
            // `BarrierStats`: the statistics of what is in it
            BoundExprKind::Function { function, children, .. }
                if function.name == "__internal_barrier" && children.len() == 1 =>
            {
                self.never_true(&children[0])
            }
            // a BOOLEAN column itself: no row of the group is true
            BoundExprKind::Reference(index) if expr.return_type.id() == LogicalTypeId::Boolean => {
                self.zone(*index).is_some_and(|zone| match &zone.max {
                    None => true,
                    Some(max) => max.data() == &pintaildb_common::value::ValueData::Bool(false),
                })
            }
            // `x IN (c1, c2, ..)` of a column: no row is any of the values, checked without making the comparisons,
            // which a scan asks for each vector
            BoundExprKind::Operator {
                op: BoundOperator::In,
                children,
            } if children.len() > 1
                && matches!(children[0].kind, BoundExprKind::Reference(_))
                && children[0].return_type.id() != LogicalTypeId::Boolean
                && children[1..]
                    .iter()
                    .all(|c| matches!(c.kind, BoundExprKind::Constant(_))) =>
            {
                children[1..].iter().all(|c| {
                    let BoundExprKind::Constant(constant) = &c.kind else {
                        unreachable!("checked")
                    };
                    self.comparison_fails(ComparisonOp::Equal, &children[0], constant)
                })
            }
            // an IN list as its comparisons
            BoundExprKind::Operator {
                op: op @ (BoundOperator::In | BoundOperator::NotIn),
                children,
            } if children.len() > 1 => self.never_true(&crate::planner::expression::in_as_comparisons(
                *op == BoundOperator::NotIn,
                children,
            )),
            BoundExprKind::Operator {
                op: BoundOperator::Not,
                children,
            } if children.len() == 1
                && matches!(&children[0].kind, BoundExprKind::Operator { op: BoundOperator::In, children } if children.len() > 1) =>
            {
                let BoundExprKind::Operator { children, .. } = &children[0].kind else {
                    unreachable!("checked")
                };
                self.never_true(&crate::planner::expression::in_as_comparisons(true, children))
            }
            // `NOT prefix(s, 'ab')`: every string of the group starts with it (a NULL gives NULL)
            BoundExprKind::Operator {
                op: BoundOperator::Not,
                children,
            } if children.len() == 1
                && matches!(&children[0].kind, BoundExprKind::Function { function, children, .. }
                    if matches!(function.name.as_str(), "prefix" | "starts_with" | "^@") && children.len() == 2) =>
            {
                let BoundExprKind::Function { children, .. } = &children[0].kind else {
                    unreachable!("checked")
                };
                let BoundExprKind::Constant(prefix) = &children[1].kind else {
                    return false;
                };
                let (Ok(prefix), Range::Bounds(min, max)) = (prefix.try_to_string(), self.range(&children[0])) else {
                    return false;
                };
                let (Ok(min), Ok(max)) = (min.try_to_string(), max.try_to_string()) else {
                    return false;
                };
                // C++'s string statistics keep 12 bytes of the bounds, which prove no longer prefix
                prefix.len() <= STRING_STATISTICS_BYTES && min.starts_with(&prefix) && max.starts_with(&prefix)
            }
            // `NOT f(..)` of a BOOLEAN function that is true for every value of the group (NULL stays NULL)
            BoundExprKind::Operator {
                op: BoundOperator::Not,
                children,
            } if children.len() == 1
                && matches!(children[0].kind, BoundExprKind::Function { .. })
                && children[0].return_type.id() == LogicalTypeId::Boolean
                && matches!(self.range(&children[0]), Range::Bounds(ref min, _) if min.data() == &pintaildb_common::value::ValueData::Bool(true)) =>
            {
                true
            }
            BoundExprKind::Operator {
                op: BoundOperator::Not,
                children,
            } if children.len() == 1 && negated(without_noop_casts(&children[0])).is_some() => {
                self.never_true(&negated(without_noop_casts(&children[0])).expect("checked"))
            }
            BoundExprKind::Conjunction { and: true, children } => {
                children.iter().any(|c| self.never_true(c)) || self.excludes_every_value(children)
            }
            // a join filter, once the build side of its join is done: no key lies within the bounds
            BoundExprKind::JoinFilter {
                child,
                filter,
                keep_null,
            } => {
                let BoundExprKind::Reference(index) = child.kind else {
                    return false;
                };
                // the zones of a table in memory take a pass over the column, so only for a filter that has keys
                filter.is_active()
                    && (self.value_zone(&child.return_type, index)).is_some_and(|zone| match (&zone.min, &zone.max) {
                        (Some(min), Some(max)) => {
                            filter.excludes_rows(&child.return_type, min, max, zone.has_null, *keep_null)
                        }
                        _ => false,
                    })
            }
            BoundExprKind::Conjunction { and: false, children } => children.iter().all(|c| self.never_true(c)),
            // `(x > 5) = true`: the comparison itself
            BoundExprKind::Comparison {
                op: ComparisonOp::Equal | ComparisonOp::NotDistinctFrom,
                left,
                right,
            } if left.return_type.id() == LogicalTypeId::Boolean
                && matches!(
                    without_noop_casts(left).kind,
                    BoundExprKind::Comparison { .. }
                        | BoundExprKind::Between { .. }
                        | BoundExprKind::Conjunction { .. }
                        | BoundExprKind::Reference(_)
                )
                && matches!(&right.kind, BoundExprKind::Constant(value) if value.data() == &pintaildb_common::value::ValueData::Bool(true)) =>
            {
                self.never_true(without_noop_casts(left))
            }
            // `(x > 5) = false` and `(x > 5) IS FALSE`: the comparison never false
            BoundExprKind::Comparison {
                op: ComparisonOp::Equal | ComparisonOp::NotDistinctFrom,
                left,
                right,
            } if left.return_type.id() == LogicalTypeId::Boolean
                && matches!(&right.kind, BoundExprKind::Constant(value) if value.data() == &pintaildb_common::value::ValueData::Bool(false))
                && !matches!(without_noop_casts(left).kind, BoundExprKind::Reference(_))
                && negated(without_noop_casts(left)).is_some() =>
            {
                self.never_true(&negated(without_noop_casts(left)).expect("checked"))
            }
            // `x IS DISTINCT FROM c`: every row of the group is `c`
            BoundExprKind::Comparison {
                op: ComparisonOp::DistinctFrom,
                left,
                right,
            } => match (&left.kind, &right.kind) {
                (_, BoundExprKind::Constant(constant)) | (BoundExprKind::Constant(constant), _)
                    if !constant.is_null() =>
                {
                    let column = if matches!(left.kind, BoundExprKind::Constant(_)) {
                        right
                    } else {
                        left
                    };
                    let zone = match &column.kind {
                        BoundExprKind::Reference(index) => self.value_zone(&column.return_type, *index),
                        _ => None,
                    };
                    let is = |a: &Value| compare_values(ComparisonOp::Equal, a, constant) == Some(true);
                    zone.is_some_and(|zone| {
                        !zone.has_null && zone.min.as_ref().is_some_and(is) && zone.max.as_ref().is_some_and(is)
                    })
                }
                _ => false,
            },
            // `x IS NOT DISTINCT FROM NULL`: a group without NULLs
            BoundExprKind::Comparison {
                op: ComparisonOp::NotDistinctFrom,
                left,
                right,
            } if matches!(&right.kind, BoundExprKind::Constant(value) if value.is_null())
                && matches!(left.kind, BoundExprKind::Reference(_)) =>
            {
                let BoundExprKind::Reference(index) = left.kind else {
                    unreachable!("checked")
                };
                self.zone(index).is_some_and(|zone| !zone.has_null)
            }
            BoundExprKind::Comparison { op, left, right } => match (&left.kind, &right.kind) {
                // `IS NOT DISTINCT FROM` a value is `=` it, but for NULLs
                (_, BoundExprKind::Constant(constant))
                    if *op == ComparisonOp::NotDistinctFrom && !constant.is_null() =>
                {
                    self.comparison_fails(ComparisonOp::Equal, left, constant)
                }
                (_, BoundExprKind::Constant(constant)) => self.comparison_fails(*op, left, constant),
                (BoundExprKind::Constant(constant), _) => self.comparison_fails(flipped(*op), right, constant),
                // two expressions of the columns: their ranges (`PropagateComparison`)
                _ => self.ranges_fail(*op, left, right),
            },
            // `constant_or_null(false, ..)` is false or NULL
            BoundExprKind::Function { function, children, .. }
                if function.name == "constant_or_null"
                    && matches!(&children[0].kind, BoundExprKind::Constant(v) if v.data() == &pintaildb_common::value::ValueData::Bool(false)) =>
            {
                true
            }
            // a BOOLEAN function whose range in the group is only false or NULL
            BoundExprKind::Function { function, .. }
                if expr.return_type.id() == LogicalTypeId::Boolean
                    && !matches!(function.name.as_str(), "prefix" | "starts_with" | "^@")
                    && matches!(self.range(expr), Range::Null | Range::Bounds(_, _))
                    && match self.range(expr) {
                        Range::Null => true,
                        Range::Bounds(_, max) => max.data() == &pintaildb_common::value::ValueData::Bool(false),
                        Range::Unknown => false,
                    } =>
            {
                true
            }
            // `prefix(s, 'ab')` / `starts_with`: s from 'ab' up to what follows all strings that start with it
            BoundExprKind::Function { function, children, .. }
                if matches!(function.name.as_str(), "prefix" | "starts_with" | "^@") && children.len() == 2 =>
            {
                let BoundExprKind::Constant(prefix) = &children[1].kind else {
                    return false;
                };
                let Ok(prefix) = prefix.try_to_string() else {
                    return false;
                };
                if prefix.is_empty() {
                    return false;
                }
                let Range::Bounds(min, max) = self.range(&children[0]) else {
                    return matches!(self.range(&children[0]), Range::Null);
                };
                let (Ok(min), Ok(max)) = (min.try_to_string(), max.try_to_string()) else {
                    return false;
                };
                let (min, max, prefix) = (min.as_bytes(), max.as_bytes(), prefix.as_bytes());
                // every string of the group sorts after the prefix's range, or before it
                let after = min > prefix && !min.starts_with(prefix);
                let before = max < prefix;
                after || before
            }
            BoundExprKind::Between {
                input,
                lower,
                upper,
                lower_inclusive,
                upper_inclusive,
            } => {
                let bound = |bound: &BoundExpr, op| match &bound.kind {
                    BoundExprKind::Constant(constant) => self.comparison_fails(op, input, constant),
                    _ => false,
                };
                let lower_op = if *lower_inclusive {
                    ComparisonOp::GreaterThanOrEqual
                } else {
                    ComparisonOp::GreaterThan
                };
                let upper_op = if *upper_inclusive {
                    ComparisonOp::LessThanOrEqual
                } else {
                    ComparisonOp::LessThan
                };
                bound(lower, lower_op) || bound(upper, upper_op)
            }
            BoundExprKind::Operator { op, children } => {
                let zone = match children.first().map(|c| &c.kind) {
                    Some(BoundExprKind::Reference(index)) => self.zone(*index),
                    _ => None,
                };
                match (op, zone) {
                    (BoundOperator::IsNull, Some(zone)) => !zone.has_null,
                    (BoundOperator::IsNotNull, Some(zone)) => zone.min.is_none() && zone.elements.is_none(),
                    // a function that is only NULL in the group
                    (BoundOperator::IsNotNull, None) if children.len() == 1 => {
                        matches!(children[0].kind, BoundExprKind::Function { .. })
                            && matches!(self.range(&children[0]), Range::Null)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Whether `left op right` can not hold for any two values of their ranges.
    fn ranges_fail(&self, op: ComparisonOp, left: &BoundExpr, right: &BoundExpr) -> bool {
        // `StringStats`: of the bounds of strings C++ keeps a prefix, and prefixes that are the same
        // where one was cut decide nothing
        let cut = |value: &Value| match value.data() {
            pintaildb_common::value::ValueData::Bytes(bytes) if bytes.len() > STRING_STATISTICS_BYTES => {
                Some(bytes[..STRING_STATISTICS_BYTES].to_vec())
            }
            _ => None,
        };
        let is = |op, a: &Value, b: &Value| {
            let (cut_a, cut_b) = (cut(a), cut(b));
            if cut_a.is_some() || cut_b.is_some() {
                let bytes = |v: &Value| match v.data() {
                    pintaildb_common::value::ValueData::Bytes(bytes) => Some(bytes.clone()),
                    _ => None,
                };
                let (Some(x), Some(y)) = (bytes(a), bytes(b)) else {
                    return false;
                };
                let (x, y) = (x.as_slice(), y.as_slice());
                let x = cut_a.as_deref().unwrap_or(x);
                let y = cut_b.as_deref().unwrap_or(y);
                if x == y {
                    return false;
                }
                let order = x.cmp(y);
                return match op {
                    ComparisonOp::LessThan | ComparisonOp::LessThanOrEqual => order.is_lt(),
                    ComparisonOp::GreaterThan | ComparisonOp::GreaterThanOrEqual => order.is_gt(),
                    _ => false,
                };
            }
            compare_values(op, a, b) == Some(true)
        };
        let (Range::Bounds(l_min, l_max), Range::Bounds(r_min, r_max)) = (self.range(left), self.range(right)) else {
            return false;
        };
        match op {
            ComparisonOp::Equal => {
                is(ComparisonOp::LessThan, &l_max, &r_min) || is(ComparisonOp::GreaterThan, &l_min, &r_max)
            }
            ComparisonOp::NotEqual => {
                is(ComparisonOp::Equal, &l_min, &l_max)
                    && is(ComparisonOp::Equal, &r_min, &r_max)
                    && is(ComparisonOp::Equal, &l_min, &r_min)
            }
            ComparisonOp::LessThan => is(ComparisonOp::GreaterThanOrEqual, &l_min, &r_max),
            ComparisonOp::LessThanOrEqual => is(ComparisonOp::GreaterThan, &l_min, &r_max),
            ComparisonOp::GreaterThan => is(ComparisonOp::LessThanOrEqual, &l_max, &r_min),
            ComparisonOp::GreaterThanOrEqual => is(ComparisonOp::LessThan, &l_max, &r_min),
            _ => false,
        }
    }

    /// Whether `expr op constant` can not hold in the group.
    /// `StringStats::CheckZonemap`: whether `constant` equals the cut minimum of the strings of the column `expr`,
    /// with as many bytes, where every string of the group is longer; then the bound is the constant followed by a
    /// 0 byte, above it. A minimum of all the bytes kept, below the fewest bytes of the strings, was cut.
    fn below_cut_min(&self, expr: &BoundExpr, constant: &Value) -> bool {
        let BoundExprKind::Reference(index) = expr.kind else {
            return false;
        };
        let pintaildb_common::value::ValueData::Bytes(constant) = constant.data() else {
            return false;
        };
        let Some(ColumnZone {
            min: Some(min),
            lengths: Some((fewest, _)),
            elements: None,
            ..
        }) = self.zone(index)
        else {
            return false;
        };
        let pintaildb_common::value::ValueData::Bytes(min) = min.data() else {
            return false;
        };
        min.len() == STRING_STATISTICS_BYTES && fewest > min.len() as u64 && *min == *constant
    }

    fn comparison_fails(&self, op: ComparisonOp, expr: &BoundExpr, constant: &Value) -> bool {
        // a column: by its zone, as a scan asks of each vector
        if let BoundExprKind::Reference(index) = expr.kind {
            return zone_comparison_fails(op, self.value_zone(&expr.return_type, index).as_ref(), constant);
        }
        let is = |op, a: &Value, b: &Value| compare_values(op, a, b) == Some(true);
        if matches!(
            op,
            ComparisonOp::Equal | ComparisonOp::LessThan | ComparisonOp::LessThanOrEqual
        ) && self.below_cut_min(expr, constant)
        {
            return true;
        }
        match (op, self.range(expr)) {
            (ComparisonOp::DistinctFrom | ComparisonOp::NotDistinctFrom, _) => false,
            (_, _) if constant.is_null() => true,
            (_, Range::Unknown) => false,
            (_, Range::Null) => true,
            (ComparisonOp::Equal, Range::Bounds(min, max)) => {
                is(ComparisonOp::GreaterThan, &min, constant) || is(ComparisonOp::LessThan, &max, constant)
            }
            (ComparisonOp::NotEqual, Range::Bounds(min, max)) => {
                is(ComparisonOp::Equal, &min, constant) && is(ComparisonOp::Equal, &max, constant)
            }
            (ComparisonOp::LessThan, Range::Bounds(min, _)) => is(ComparisonOp::GreaterThanOrEqual, &min, constant),
            (ComparisonOp::LessThanOrEqual, Range::Bounds(min, _)) => is(ComparisonOp::GreaterThan, &min, constant),
            (ComparisonOp::GreaterThan, Range::Bounds(_, max)) => is(ComparisonOp::LessThanOrEqual, &max, constant),
            (ComparisonOp::GreaterThanOrEqual, Range::Bounds(_, max)) => is(ComparisonOp::LessThan, &max, constant),
        }
    }
}

/// Whether no value of a column whose zone is `zone` (`None`: nothing is known of it) is `op constant`: what
/// [`never_true`] says of the comparison of the column with a constant, without cloning the zone, for a scan that asks
/// it of each vector (a Top-N's boundary).
pub(crate) fn zone_comparison_fails(op: ComparisonOp, zone: Option<&ColumnZone>, constant: &Value) -> bool {
    let is = |op, a: &Value, b: &Value| compare_values(op, a, b) == Some(true);
    let Some(zone) = zone else {
        return !matches!(op, ComparisonOp::DistinctFrom | ComparisonOp::NotDistinctFrom) && constant.is_null();
    };
    // `below_cut_min`: the strings of the zone are longer than its minimum, which is cut to the bytes statistics keep,
    // and equal to the constant: every one of them sorts after it
    if matches!(
        op,
        ComparisonOp::Equal | ComparisonOp::LessThan | ComparisonOp::LessThanOrEqual
    ) && let (
        ColumnZone {
            min: Some(min),
            lengths: Some((fewest, _)),
            elements: None,
            ..
        },
        pintaildb_common::value::ValueData::Bytes(constant),
    ) = (zone, constant.data())
        && let pintaildb_common::value::ValueData::Bytes(min) = min.data()
        && min.len() == STRING_STATISTICS_BYTES
        && *fewest > min.len() as u64
        && *min == *constant
    {
        return true;
    }
    let bounds = match zone {
        // a nested column: only its elements have bounds
        ColumnZone { elements: Some(_), .. } => None,
        ColumnZone {
            min: Some(min),
            max: Some(max),
            ..
        } => Some(Some((min, max))),
        // no value but NULLs
        _ => Some(None),
    };
    match (op, bounds) {
        (ComparisonOp::DistinctFrom | ComparisonOp::NotDistinctFrom, _) => false,
        (_, _) if constant.is_null() => true,
        (_, None) => false,
        (_, Some(None)) => true,
        (ComparisonOp::Equal, Some(Some((min, max)))) => {
            is(ComparisonOp::GreaterThan, min, constant) || is(ComparisonOp::LessThan, max, constant)
        }
        (ComparisonOp::NotEqual, Some(Some((min, max)))) => {
            is(ComparisonOp::Equal, min, constant) && is(ComparisonOp::Equal, max, constant)
        }
        (ComparisonOp::LessThan, Some(Some((min, _)))) => is(ComparisonOp::GreaterThanOrEqual, min, constant),
        (ComparisonOp::LessThanOrEqual, Some(Some((min, _)))) => is(ComparisonOp::GreaterThan, min, constant),
        (ComparisonOp::GreaterThan, Some(Some((_, max)))) => is(ComparisonOp::LessThanOrEqual, max, constant),
        (ComparisonOp::GreaterThanOrEqual, Some(Some((_, max)))) => is(ComparisonOp::LessThan, max, constant),
    }
}

/// A timestamp of any unit, without a time zone.
fn is_timestamp(ty: &LogicalType) -> bool {
    use LogicalTypeId::*;
    matches!(ty.id(), TimestampSec | TimestampMs | Timestamp | TimestampNs)
}

/// A timestamp with a time zone, of any unit.
fn is_timestamp_tz(ty: &LogicalType) -> bool {
    matches!(ty.id(), LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs)
}

/// `expr` without the casts around it that change nothing.
fn without_noop_casts(mut expr: &BoundExpr) -> &BoundExpr {
    while let BoundExprKind::Cast { child, .. } = &expr.kind
        && child.return_type == expr.return_type
    {
        expr = child;
    }
    expr
}

/// `NOT expr` for a comparison of values (true, false or NULL as `expr` is), or a conjunction of them; `None` for
/// anything else.
fn negated(expr: &BoundExpr) -> Option<BoundExpr> {
    let kind = match &expr.kind {
        BoundExprKind::Comparison { op, left, right } => {
            let op = match op {
                ComparisonOp::Equal => ComparisonOp::NotEqual,
                ComparisonOp::NotEqual => ComparisonOp::Equal,
                ComparisonOp::LessThan => ComparisonOp::GreaterThanOrEqual,
                ComparisonOp::GreaterThanOrEqual => ComparisonOp::LessThan,
                ComparisonOp::GreaterThan => ComparisonOp::LessThanOrEqual,
                ComparisonOp::LessThanOrEqual => ComparisonOp::GreaterThan,
                _ => return None,
            };
            BoundExprKind::Comparison {
                op,
                left: left.clone(),
                right: right.clone(),
            }
        }
        BoundExprKind::Reference(_) if expr.return_type.id() == LogicalTypeId::Boolean => BoundExprKind::Comparison {
            op: ComparisonOp::Equal,
            left: Box::new(expr.clone()),
            right: Box::new(BoundExpr::constant(Value::boolean(false))),
        },
        BoundExprKind::Conjunction { and, children } => BoundExprKind::Conjunction {
            and: !and,
            children: children.iter().map(negated).collect::<Option<Vec<_>>>()?,
        },
        _ => return None,
    };
    Some(BoundExpr::new(kind, expr.return_type.clone()))
}

/// `a op b` as `b op a`.
fn flipped(op: ComparisonOp) -> ComparisonOp {
    match op {
        ComparisonOp::LessThan => ComparisonOp::GreaterThan,
        ComparisonOp::GreaterThan => ComparisonOp::LessThan,
        ComparisonOp::LessThanOrEqual => ComparisonOp::GreaterThanOrEqual,
        ComparisonOp::GreaterThanOrEqual => ComparisonOp::LessThanOrEqual,
        other => other,
    }
}

/// Whether a cast of `source` to `target` keeps the order of values and cannot fail on the ones
/// a filter in a scan gets to see, which `can_throw` lets through.
fn keeps_order(source: &LogicalType, target: &LogicalType) -> bool {
    use LogicalTypeId::*;
    (source.is_numeric() && target.is_numeric()) || matches!((source.id(), target.id()), (Date, Timestamp))
}

/// Whether the rows of row group `group` of the table all fail `filter`.
pub fn group_never_true(
    table: &TableCatalogEntry,
    column_ids: &[usize],
    group: usize,
    rows: usize,
    filter: &BoundExpr,
) -> bool {
    Group {
        zone: &|index| table_zone(table, column_ids, group, rows, index),
        variant: None,
        of_table: true,
    }
    .never_true(filter)
}

/// Per row group of the table, whether a scan with `filter` must read it.
pub fn groups_to_scan(
    table: &TableCatalogEntry,
    column_ids: &[usize],
    filter: Option<&BoundExpr>,
    rows: usize,
) -> Vec<bool> {
    let groups = row_group_count(table, rows);
    let Some(filter) = filter else {
        return vec![true; groups];
    };
    if groups < 2 {
        return vec![true; groups];
    }
    (0..groups)
        .map(|group| !group_never_true(table, column_ids, group, rows, filter))
        .collect()
}

/// The zones of the row groups of a table's file as the file has them, for a scan of `source` whose row groups are not
/// those of the table: some have rows deleted, or are smaller. The bounds can be wider than those of the rows that are
/// left, which only means that a group is read that needn't be.
pub(crate) struct SourceZones {
    source: Arc<dyn crate::catalog::TableSource>,
    /// per column of the scan, the one of the source, if its zones say anything
    columns: Vec<Option<usize>>,
    /// where the column of the row ids is in the scan
    row_id: Option<usize>,
    /// the first row of each group
    starts: Vec<usize>,
    ids: Arc<crate::catalog::RowIds>,
    /// how many rows the scan sees
    rows: usize,
    /// per column of the scan, its zones, once a filter asks for them
    zones: Vec<std::sync::OnceLock<Vec<ColumnZone>>>,
}

impl SourceZones {
    /// `starts`: the first row of each group of `source`, whose rows have the `ids`; a scan of the first `rows` of them
    /// reads `column_ids` of `table`.
    pub(crate) fn new(
        table: &TableCatalogEntry,
        source: Arc<dyn crate::catalog::TableSource>,
        column_ids: &[usize],
        starts: Vec<usize>,
        ids: Arc<crate::catalog::RowIds>,
        rows: usize,
    ) -> Self {
        // the columns that `compute_zones` has zones for, too
        let has_zones = |column: usize| {
            let Some(ty) = table.columns.get(column).map(|column| &column.ty) else {
                return false;
            };
            match nested_element_type(ty) {
                Some(element) => element.collation().is_none(),
                None => has_ordered_statistics(ty) || gathers_zones(ty),
            }
        };
        Self {
            columns: column_ids
                .iter()
                .map(|&column| Some(column).filter(|&column| has_zones(column)))
                .collect(),
            row_id: column_ids.iter().position(|&column| column == COLUMN_IDENTIFIER_ROW_ID),
            zones: column_ids.iter().map(|_| std::sync::OnceLock::new()).collect(),
            source,
            starts,
            ids,
            rows,
        }
    }

    fn zone(&self, group: usize, index: usize) -> Option<ColumnZone> {
        if self.row_id == Some(index) {
            let first = *self.starts.get(group)?;
            let last = (first + self.source.group_rows(group)).min(self.rows).checked_sub(1)?;
            if last < first {
                return None;
            }
            return Some(ColumnZone {
                min: Some(Value::bigint(self.ids.id(first) as i64)),
                max: Some(Value::bigint(self.ids.id(last) as i64)),
                ..ColumnZone::default()
            });
        }
        let column = (*self.columns.get(index)?)?;
        // with what can't be read there is nothing to go by
        let zones = self.zones[index].get_or_init(|| self.source.zones(column).unwrap_or_default());
        let zone = zones.get(group).filter(|zone| !zone.unknown)?;
        // the bounds of texts can be cut
        (zone.elements.as_ref())
            .is_none_or(|elements| !elements.unknown && !elements.cut)
            .then(|| zone.clone())
    }

    /// Whether the rows of row group `group` of the source all fail `filter`.
    pub(crate) fn never_true(&self, group: usize, filter: &BoundExpr) -> bool {
        Group {
            zone: &|index| self.zone(group, index),
            variant: None,
            of_table: true,
        }
        .never_true(filter)
    }

    /// Per row group of the source, whether a scan with `filter` must read it.
    pub(crate) fn groups_to_scan(&self, filter: Option<&BoundExpr>) -> Vec<bool> {
        (0..self.source.group_count())
            .map(|group| filter.is_none_or(|filter| !self.never_true(group, filter)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Catalog, ColumnDefinition, DEFAULT_CATALOG, OnCreateConflict};
    use pintaildb_common::column_data::ColumnDataCollection;
    use pintaildb_common::value::ValueData;
    use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};

    fn types() -> Vec<LogicalType> {
        vec![
            LogicalType::BIGINT,
            LogicalType::DOUBLE,
            LogicalType::VARCHAR,
            LogicalType::decimal(15, 2),
        ]
    }

    /// Rows `from..to`, the same values for the same rows wherever they are cut.
    fn rows(from: usize, to: usize) -> ColumnDataCollection {
        let types = types();
        let mut rows = ColumnDataCollection::new(types.clone());
        let mut at = from;
        while at < to {
            let n = (to - at).min(STANDARD_VECTOR_SIZE);
            let mut chunk = DataChunk::new(&types);
            chunk.set_len(n);
            for i in 0..n {
                let row = at + i;
                let values = [
                    if row.is_multiple_of(97) {
                        Value::null(LogicalType::BIGINT)
                    } else {
                        Value::bigint(row as i64)
                    },
                    Value::double(((row * 7919) % 1000) as f64 / 1000.0),
                    if row.is_multiple_of(50) {
                        Value::null(LogicalType::VARCHAR)
                    } else {
                        Value::varchar(format!("item_{}", row % 300))
                    },
                    Value::decimal((row % 1000) as i128, 15, 2).unwrap(),
                ];
                for (column, value) in values.iter().enumerate() {
                    chunk.columns_mut()[column].set_value(i, value).unwrap();
                }
            }
            rows.append(&chunk);
            at += n;
        }
        rows
    }

    /// A table in memory of `rows` rows whose statistics were gathered with `known`.
    fn gathered(name: &str, total: usize, known: &[(usize, MorselStatistics)]) -> Arc<TableCatalogEntry> {
        let catalog = Catalog::new(DEFAULT_CATALOG);
        let schema = catalog.schema_for(None).unwrap();
        let columns = ["i", "d", "s", "m"]
            .iter()
            .zip(types())
            .map(|(name, ty)| ColumnDefinition::new(*name, ty))
            .collect();
        let table = schema
            .create_table(name, columns, Vec::new(), Vec::new(), OnCreateConflict::Error)
            .unwrap()
            .unwrap();
        {
            let mut storage = table.append_storage().unwrap();
            for chunk in rows(0, total).chunks() {
                storage.append(chunk);
            }
        }
        gather_appended_statistics(&table, 4, known);
        table
    }

    #[test]
    fn statistics_of_morsels_are_those_of_the_table() {
        // morsels that start on a vector (0, 6144, 12288, 16384) and that don't (11240), some ending short
        let sizes = [6144, 5096, 1048, 4096, 2500];
        let total: usize = sizes.iter().sum();
        let mut known = Vec::new();
        let mut start = 0;
        for size in sizes {
            let rows = rows(start, start + size);
            let chunks = crate::optimizer::statistics::chunk_statistics(&rows);
            known.push((start, morsel_statistics(&rows, Some(&chunks))));
            start += size;
        }
        assert_eq!(known[0].1.offsets, [0, 2048, 4096]);
        let with = gathered("with", total, &known);
        let without = gathered("without", total, &[]);
        let (with, without) = (with.statistics.lock(), without.statistics.lock());
        for column in 0..types().len() {
            assert_eq!(
                format!("{:?}", with.vector_zones.get(&(column, String::new()))),
                format!("{:?}", without.vector_zones.get(&(column, String::new()))),
                "vector zones of column {column}"
            );
            assert!(without.vector_zones.contains_key(&(column, String::new())));
            assert_eq!(
                format!("{:?}", with.zones.get(&column)),
                format!("{:?}", without.zones.get(&column)),
                "row group zones of column {column}"
            );
        }
        let (with, without) = (with.distinct.as_ref().unwrap(), without.distinct.as_ref().unwrap());
        assert_eq!(with.columns, without.columns);
        assert!(with.columns.iter().all(Option::is_some));
    }

    #[test]
    fn zones_of_statistics_are_those_of_values() {
        let types = vec![
            LogicalType::BIGINT,
            LogicalType::DOUBLE,
            LogicalType::FLOAT,
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::DATE,
            LogicalType::decimal(15, 2),
            LogicalType::TINYINT,
            LogicalType::BIGINT,
        ];
        let value = |chunk: usize, row: usize, column: usize| -> Value {
            let mixed = (row * 7919 + chunk * 31) % 2003;
            match column {
                0 => Value::bigint(mixed as i64 - 1000),
                // NaN, -0 and 0 in some chunks
                1 => match (chunk, row % 500) {
                    (1, 7) => Value::double(f64::NAN),
                    (2, 3) => Value::double(-0.0),
                    (2, 9) => Value::double(0.0),
                    _ => Value::double(mixed as f64 / 3.0 - 300.0),
                },
                2 => match (chunk, row % 400) {
                    (2, 1) => Value::float(-0.0),
                    (2, 2) => Value::float(0.0),
                    (3, 5) => Value::float(f32::NAN),
                    _ => Value::float(mixed as f32 / 7.0),
                },
                // short, long and unicode strings, some NULL
                3 => match row % 13 {
                    0 if chunk != 0 => Value::null(LogicalType::VARCHAR),
                    1 => Value::varchar(format!("a fairly long string of row {mixed} past twelve bytes")),
                    2 => Value::varchar(format!("é{mixed}")),
                    _ => Value::varchar(format!("s{mixed}")),
                },
                4 if chunk == 3 => Value::null(LogicalType::VARCHAR),
                4 => Value::varchar(format!("{:x}", mixed * 977)),
                5 => Value::date(pintaildb_common::types::Date((mixed as i32) * 3 - 2000)),
                6 => Value::decimal(mixed as i128 * 37 - 9000, 15, 2).unwrap(),
                7 => Value::tinyint((mixed % 250) as i8),
                // NULLs in a chunk of numbers
                _ if chunk == 1 && row == 100 => Value::null(LogicalType::BIGINT),
                _ => Value::bigint(mixed as i64),
            }
        };
        let mut rows = ColumnDataCollection::new(types.clone());
        for chunk in 0..4 {
            let mut data = DataChunk::new(&types);
            data.set_len(STANDARD_VECTOR_SIZE);
            for row in 0..STANDARD_VECTOR_SIZE {
                for column in 0..types.len() {
                    data.columns_mut()[column]
                        .set_value(row, &value(chunk, row, column))
                        .unwrap();
                }
            }
            rows.append(&data);
        }
        let chunks = crate::optimizer::statistics::chunk_statistics(&rows);
        let mut derived = 0;
        for (index, chunk) in rows.chunks().enumerate() {
            let known = chunks[index].as_ref().unwrap();
            for (column, stats) in known.iter().enumerate() {
                let vector = chunk.column(column);
                let mut zone = ColumnZone::default();
                add_to_zone(&mut zone, vector, chunk.len());
                if let Some(from_stats) = zone_of_stats(vector, stats) {
                    derived += 1;
                    assert_eq!(
                        format!("{from_stats:?}"),
                        format!("{zone:?}"),
                        "chunk {index} column {column}"
                    );
                }
            }
        }
        // every column of every chunk but the one with a NULL among its numbers
        assert_eq!(derived, 4 * types.len() - 1);
    }

    /// What [`add_nested_to_zone`] did a value at a time.
    fn add_nested_by_value(zone: &mut ColumnZone, vector: &Vector, count: usize, map: bool) {
        for row in 0..count {
            let value = vector.get_value(row);
            if value.is_null() {
                zone.has_null = true;
                continue;
            }
            let ValueData::List(items) = value.data() else {
                zone.elements = None;
                continue;
            };
            let Some(elements) = zone.elements.as_mut() else {
                continue;
            };
            for item in items {
                let item = match (map, item.data()) {
                    (true, ValueData::Struct(fields)) if fields.len() == 2 => &fields[1],
                    (true, _) => {
                        zone.elements = None;
                        break;
                    }
                    (false, _) => item,
                };
                if item.is_null() {
                    elements.has_null = true;
                    continue;
                }
                let beyond = |bound: &Option<Value>, op| {
                    bound
                        .as_ref()
                        .is_none_or(|bound| compare_values(op, item, bound) == Some(true))
                };
                if beyond(&elements.min, ComparisonOp::LessThan) {
                    elements.min = Some(item.clone());
                }
                if beyond(&elements.max, ComparisonOp::GreaterThan) {
                    elements.max = Some(item.clone());
                }
            }
        }
    }

    const NESTED_ROWS: usize = 60;

    /// Element `i` of `ty`: few different ones, also ones that are equal but not the same.
    fn element(ty: &LogicalType, i: usize) -> Value {
        use LogicalTypeId as L;
        let text = |text: &str| crate::execution::parquet::try_cast_value(&Value::varchar(text), ty).unwrap();
        match ty.id() {
            L::Double | L::Float => {
                let special = [0.0, -0.0, 1.5, f64::NAN, -7.0, f64::INFINITY, f64::NEG_INFINITY];
                // stretches of zeros only, without NaN, and with all
                let value = special[i % [2, 3, 7][i / 40 % 3]];
                if ty.id() == L::Float {
                    Value::float(value as f32)
                } else {
                    Value::double(value)
                }
            }
            L::Interval => text(["30 days", "1 month", "720 hours", "2 days", "1 year"][i % 5]),
            L::Varchar => Value::new(
                ty.clone(),
                ValueData::Bytes(
                    [
                        "b",
                        "B",
                        "a text past twelve bytes",
                        "A TEXT past twelve bytes",
                        "é",
                        "",
                        "b\0",
                    ][i % 7]
                        .into(),
                ),
            )
            .unwrap(),
            L::Blob => text(["b", "\\x00", "\\xFF", "a blob past twelve bytes", "b\\x00", ""][i % 6]),
            L::Boolean => Value::boolean(i.is_multiple_of(3)),
            L::Date | L::Timestamp | L::TimestampTz | L::TimestampSec | L::TimestampMs | L::TimestampNs => {
                text(&format!("20{}0-01-02", i % 7 + 1))
            }
            L::Time => text(&format!("1{}:00:00", i % 7)),
            _ => text(&(i % 11).to_string()),
        }
    }

    /// Row `i` of `ty`, a nested type; with `nulls`, some rows and some elements are NULL.
    fn nested_row(ty: &LogicalType, i: usize, nulls: bool) -> Value {
        if nulls && i % 7 == 5 {
            return Value::null(ty.clone());
        }
        let length = ty.array_size().map_or([3, 0, 1, 17, 6][i % 5], |size| size as usize);
        let of = nested_element_type(ty).unwrap();
        let items = (0..length)
            .map(|k| {
                let null = nulls && (i + k) % 5 == 3;
                let item = if null {
                    Value::null(of.clone())
                } else {
                    element(&of, i * 3 + k)
                };
                if ty.id() == LogicalTypeId::Map {
                    let fields = vec![Value::integer(k as i32), item];
                    Value::new(ty.child_type().unwrap().clone(), ValueData::Struct(fields)).unwrap()
                } else {
                    item
                }
            })
            .collect();
        Value::new(ty.clone(), ValueData::List(items)).unwrap()
    }

    /// Vectors of `ty`, a nested type, of each kind, for [`NESTED_ROWS`] rows.
    fn nested_vectors(ty: &LogicalType) -> Vec<(&'static str, Vector)> {
        let array = ty.id() == LogicalTypeId::Array;
        let flat = |nulls| {
            let mut vector = Vector::new(ty.clone(), NESTED_ROWS);
            (0..NESTED_ROWS).for_each(|i| vector.set_value(i, &nested_row(ty, i, nulls)).unwrap());
            vector
        };
        let slice = |vector: &Vector, of: fn(usize) -> usize| {
            let mut sliced = vector.clone();
            let of = (0..NESTED_ROWS).map(|i| of(i) as u32).collect();
            sliced.slice(&SelectionVector::from_vec(of), NESTED_ROWS);
            sliced
        };
        // rows made NULL that keep their elements, which are no elements of the column
        let mut kept = flat(false);
        (0..NESTED_ROWS)
            .step_by(3)
            .for_each(|i| kept.validity_mut().set(i, false));
        // elements that are a dictionary themselves
        let mut inner = flat(true);
        let size = if array {
            NESTED_ROWS * ty.array_size().unwrap() as usize
        } else {
            inner.list_size()
        };
        let backwards = SelectionVector::from_vec((0..size as u32).rev().collect());
        if array {
            inner.array_child_mut().slice(&backwards, size);
        } else {
            inner.list_child_mut().slice(&backwards, size);
        }
        let mut vectors = vec![
            ("no NULLs", flat(false)),
            ("NULLs", flat(true)),
            ("a dictionary", slice(&flat(true), |i| i * 7 % NESTED_ROWS)),
            ("a dictionary of few", slice(&flat(true), |i| 20 + i % 4)),
            ("the later rows", slice(&flat(false), |i| NESTED_ROWS / 2 + i / 2)),
            ("a dictionary of a dictionary", {
                slice(&slice(&flat(true), |i| i * 7 % NESTED_ROWS), |i| i / 3)
            }),
            ("NULLs that keep their elements", kept),
            ("elements in a dictionary", inner),
            ("a constant", Vector::constant(&nested_row(ty, 3, true))),
            ("a constant NULL", Vector::constant_null(ty.clone())),
        ];
        if !array {
            // entries that go backwards
            let mut unordered = flat(false);
            let entries = unordered.data_mut::<pintaildb_common::types::ListEntry>();
            entries[..NESTED_ROWS].reverse();
            let empty = Value::new(ty.clone(), ValueData::List(Vec::new())).unwrap();
            vectors.push(("entries out of order", unordered));
            vectors.push(("no elements", Vector::constant(&empty)));
        }
        vectors
    }

    #[test]
    fn nested_zones_are_those_of_each_value() {
        use LogicalTypeId as L;
        let mut elements: Vec<LogicalType> = [
            L::Boolean,
            L::TinyInt,
            L::SmallInt,
            L::Integer,
            L::BigInt,
            L::HugeInt,
            L::UTinyInt,
            L::USmallInt,
            L::UInteger,
            L::UBigInt,
            L::UHugeInt,
            L::Float,
            L::Double,
            L::Date,
            L::Time,
            L::TimestampSec,
            L::TimestampMs,
            L::Timestamp,
            L::TimestampNs,
            L::TimestampTz,
            L::Interval,
            L::Varchar,
            L::Blob,
        ]
        .map(LogicalType::new)
        .to_vec();
        elements.extend([
            LogicalType::decimal(4, 1),
            LogicalType::decimal(30, 3),
            LogicalType::VARCHAR.with_collation(Some("nocase")),
        ]);
        // no bounds are kept of BIGNUMs
        assert_eq!(
            nested_element_type(&LogicalType::list(LogicalType::new(L::Bignum))),
            None
        );
        for of in elements {
            for ty in [
                LogicalType::list(of.clone()),
                LogicalType::array(of.clone(), 3),
                LogicalType::map(LogicalType::INTEGER, of.clone()),
            ] {
                assert_eq!(nested_element_type(&ty), Some(of.clone()), "{ty}");
                let map = ty.id() == L::Map;
                let empty = ColumnZone {
                    elements: Some(Box::default()),
                    ..ColumnZone::default()
                };
                // each on its own, and all of them in one row group
                let (mut all, mut all_by_value) = (empty.clone(), empty.clone());
                for (kind, vector) in nested_vectors(&ty) {
                    for count in [NESTED_ROWS, 1, 0] {
                        let (mut zone, mut by_value) = (empty.clone(), empty.clone());
                        add_nested_to_zone(&mut zone, &vector, count, map);
                        add_nested_by_value(&mut by_value, &vector, count, map);
                        assert_eq!(
                            format!("{zone:?}"),
                            format!("{by_value:?}"),
                            "{ty}, {kind}, {count} rows"
                        );
                    }
                    add_nested_to_zone(&mut all, &vector, NESTED_ROWS, map);
                    add_nested_by_value(&mut all_by_value, &vector, NESTED_ROWS, map);
                    assert_eq!(format!("{all:?}"), format!("{all_by_value:?}"), "{ty}, up to {kind}");
                }
            }
        }
    }

    /// A function of a column is NULL in all of a row group only where the column is: not where the zone of one with
    /// NULLs has no bounds because it is unknown, or is of a nested column.
    #[test]
    fn nulls_without_bounds_are_not_only_nulls() {
        let list = LogicalType::list(LogicalType::BIGINT);
        let column = BoundExpr::new(BoundExprKind::Reference(0), list);
        let function = crate::function::generic::bind_generic_function("list_reverse", vec![column]).unwrap();
        let filter = BoundExpr::new(
            BoundExprKind::Operator {
                op: BoundOperator::IsNotNull,
                children: vec![function],
            },
            LogicalType::BOOLEAN,
        );
        let nulls = ColumnZone {
            has_null: true,
            ..ColumnZone::default()
        };
        let skips = |zone: &ColumnZone| never_true(&|_| Some(zone.clone()), &filter);
        assert!(skips(&nulls));
        assert!(!skips(&ColumnZone {
            unknown: true,
            ..nulls.clone()
        }));
        assert!(!skips(&ColumnZone {
            elements: Some(Box::default()),
            ..nulls
        }));
    }
}
