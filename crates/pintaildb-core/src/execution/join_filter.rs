// Ported in spirit from cpp-baseline/src/optimizer/join_filter_pushdown_optimizer.cpp and the min/max and
// Bloom filters of cpp-baseline/src/execution/operator/join/physical_hash_join.cpp @ rust-port-baseline
//
//! Join filters: a hash join whose probe rows without a match go nowhere tells a scan below its
//! probe side which keys its build side has, as a range and a Bloom filter, so that the scan drops
//! the other rows before it reads the rest of their columns, and before they reach the join.

use crate::planner::expression::{BoundExpr, BoundExprKind};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};
use pintaildb_common::simd;
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType, create_sort_keys};
use pintaildb_common::types::{LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{SelectionVector, UnifiedFormat, Vector};
use pintaildb_parser::ast::JoinType;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A build side with more keys than this is not worth a filter: it would take long to fill and be
/// too large to stay in a cache.
const MAX_KEYS: usize = 1 << 24;

/// A table with fewer rows than this is read too fast for a Bloom filter to pay off.
const MIN_BLOOM_TABLE_ROWS: usize = 1 << 16;

/// Bits of the Bloom filter per key.
const BITS_PER_KEY: usize = 16;

/// A filter with a bit per value between the keys takes up to this many times the room of their Bloom filter: its
/// test of a row is one load without a hash, and lets no row through that is not a key.
const EXACT_BLOOM_RATIO: usize = 2;

/// Or up to this many bits, which stay in a core's first cache, however few the keys are.
const CACHED_EXACT_BITS: u128 = 1 << 19;

/// `BF_CHECK_N`: the vectors a Bloom filter checks before it can pause.
const VECTORS_TO_CHECK: u32 = 6;

/// `BF_THRESHOLD`: a Bloom filter that lets this share of the rows through pauses.
const SELECTIVITY_THRESHOLD: f64 = 0.5;

/// `VECTOR_PAUSE`: a paused filter checks again after this many vectors, times how many times in a
/// row it paused.
const VECTOR_PAUSE: u32 = 10;

/// Gives each join filter its own number, which the selectivity of each thread is kept by.
static NEXT_FILTER_ID: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// `dynamic_or_filter_threshold`: a build side of at most this many rows gives an IN filter. Set by the client
    /// for the plans it makes on this thread, as each connection plans its queries on the thread that runs them: a
    /// setting of one connection doesn't reach the plans of another that plans at the same time.
    static IN_FILTER_THRESHOLD: std::cell::Cell<usize> = const { std::cell::Cell::new(50) };
    /// `disabled_optimizers` without `join_filter_pushdown`, as the client plans on this thread.
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub fn set_in_filter_threshold(threshold: usize) {
    IN_FILTER_THRESHOLD.with(|t| t.set(threshold));
}

pub fn set_enabled(enabled: bool) {
    ENABLED.with(|e| e.set(enabled));
}

/// `DynamicFilterData` of a Top-N (`TopN::PushdownDynamicFilters`): the scans below drop the rows whose sort key
/// sorts after the boundary of the rows the Top-N keeps, once it has one.
/// A stamp that no state of a [`TopNFilter`] had before.
fn next_stamp() -> u64 {
    static STAMPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    STAMPS.fetch_add(1, Ordering::Relaxed)
}

pub struct TopNFilter {
    /// the type of the sort key
    pub ty: LogicalType,
    /// how a row's sort key compares to the boundary for the row to pass: `<` or `>`, `<=` or `>=` with
    /// more than one order
    pub comparison: pintaildb_parser::ast::ComparisonOp,
    /// `NULLS FIRST`: a NULL sort key can be among the first rows, and passes
    pub nulls_first: bool,
    /// the first sort key of the last row the Top-N keeps, once it keeps as many as it needs
    boundary: parking_lot::RwLock<Option<Value>>,
    /// Whether rows that sort as the boundary does pass, whatever `comparison` says: for a Top-N on threads, where one
    /// of them may come before the boundary's row in the input
    ties_pass: AtomicBool,
    /// a join's bound of its build keys rather than a Top-N's (`CreateDynamicMinMaxFilters`), which the plan shows
    /// as one of the scan's `Dynamic Filters` once the join has it
    pub join_bound: bool,
    /// a stamp of the state of the boundary and `ties_pass`, which no other state of this filter or any other has:
    /// what is made of the filter holds while this stays
    changes: std::sync::atomic::AtomicU64,
}

impl TopNFilter {
    pub fn new(ty: LogicalType, ascending: bool, single: bool, nulls_first: bool) -> Self {
        use pintaildb_parser::ast::ComparisonOp as C;
        let comparison = match (ascending, single) {
            (true, true) => C::LessThan,
            (true, false) => C::LessThanOrEqual,
            (false, true) => C::GreaterThan,
            (false, false) => C::GreaterThanOrEqual,
        };
        Self {
            ty,
            comparison,
            nulls_first,
            boundary: parking_lot::RwLock::new(None),
            ties_pass: AtomicBool::new(false),
            join_bound: false,
            changes: std::sync::atomic::AtomicU64::new(next_stamp()),
        }
    }

    /// `CreateDynamicMinMaxFilters` of an inequality of a join: the rows of the scan are at least the smallest key
    /// of the build side (`lower`) or at most the largest.
    pub fn join_bound(ty: LogicalType, lower: bool) -> Self {
        let mut filter = Self::new(ty, !lower, false, false);
        filter.join_bound = true;
        filter
    }

    /// The Top-N takes its rows from threads: to be told before it sets a boundary.
    pub fn pass_ties(&self) {
        self.ties_pass.store(true, Ordering::Relaxed);
        self.changes.store(next_stamp(), Ordering::Release);
    }

    /// The stamp of the filter as it is: [`Self::expression_on`] gives the same while this stays, and no other
    /// filter has had it.
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Acquire)
    }

    /// The boundary, once there is one.
    pub fn boundary(&self) -> Option<Value> {
        self.boundary.read().clone()
    }

    /// `DynamicFilterData::SetValue`. A NULL boundary is not one a comparison can use: the filter stays as it was.
    pub fn set(&self, value: Value) {
        if !value.is_null() {
            let mut boundary = self.boundary.write();
            *boundary = Some(value);
            self.changes.store(next_stamp(), Ordering::Release);
        }
    }

    /// `DynamicFilterData::ToExpression` of the input at `Reference(0)`: what a row passes, or `None` while every
    /// row does.
    pub fn expression(&self) -> Option<BoundExpr> {
        self.expression_on(BoundExpr::new(BoundExprKind::Reference(0), self.ty.clone()))
    }

    /// What a row passes, with `input` its sort key, or `None` while every row does.
    pub fn expression_on(&self, input: BoundExpr) -> Option<BoundExpr> {
        use pintaildb_parser::ast::ComparisonOp as C;
        let boundary = self.boundary.read().clone()?;
        let op = match self.comparison {
            C::LessThan if self.ties_pass.load(Ordering::Relaxed) => C::LessThanOrEqual,
            C::GreaterThan if self.ties_pass.load(Ordering::Relaxed) => C::GreaterThanOrEqual,
            op => op,
        };
        let compare = BoundExpr::new(
            BoundExprKind::Comparison {
                op,
                left: Box::new(input.clone()),
                right: Box::new(BoundExpr::constant(boundary)),
            },
            LogicalType::BOOLEAN,
        );
        if !self.nulls_first {
            return Some(compare);
        }
        let is_null = BoundExpr::new(
            BoundExprKind::Operator {
                op: crate::planner::expression::BoundOperator::IsNull,
                children: vec![input],
            },
            LogicalType::BOOLEAN,
        );
        Some(BoundExpr::new(
            BoundExprKind::Conjunction {
                and: false,
                children: vec![is_null, compare],
            },
            LogicalType::BOOLEAN,
        ))
    }
}

impl fmt::Debug for TopNFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TopNFilter({:?} {:?})", self.comparison, self.boundary.read())
    }
}

/// The filter `FindFilterTargets` puts into the scans: a join's, or a Top-N's, which only goes where every scan
/// can take it (`ok`).
enum Pushed<'a> {
    Join(&'a std::sync::Arc<JoinFilter>),
    TopN(&'a std::sync::Arc<TopNFilter>, &'a std::cell::Cell<bool>),
}

impl Pushed<'_> {
    /// The filter on the scan's column at `position`, of type `ty`, reached through `casts`.
    fn on_column(
        &self,
        position: usize,
        ty: &LogicalType,
        name: &str,
        casts: &[(LogicalType, bool)],
    ) -> Option<BoundExpr> {
        match self {
            Pushed::Join(filter) => {
                let (input, keep_null) = filter_input(position, ty, name, casts, filter)?;
                Some(BoundExpr::new(
                    BoundExprKind::JoinFilter {
                        child: Box::new(input),
                        filter: (*filter).clone(),
                        keep_null,
                    },
                    LogicalType::BOOLEAN,
                ))
            }
            // the sort key rebuilt on the column, through casts that keep its order: no TRY_CAST, and none that
            // can fail
            Pushed::TopN(filter, ok) => {
                let mut input =
                    BoundExpr::new(BoundExprKind::Reference(position), ty.clone()).with_alias(name.to_string());
                let mut source = ty.clone();
                for (target, try_cast) in casts {
                    if *try_cast || cast_can_fail(&source, target) {
                        ok.set(false);
                        return None;
                    }
                    if source != *target {
                        input = input.cast_to(target, false);
                    }
                    source = target.clone();
                }
                if source != filter.ty {
                    ok.set(false);
                    return None;
                }
                Some(BoundExpr::new(
                    BoundExprKind::TopNFilter {
                        child: Box::new(input),
                        filter: (*filter).clone(),
                    },
                    LogicalType::BOOLEAN,
                ))
            }
        }
    }

    /// Whether `existing` is this filter on the same input already.
    fn same(&self, existing: &BoundExpr, pushed: &BoundExpr) -> bool {
        match (&existing.kind, &pushed.kind) {
            (
                BoundExprKind::JoinFilter { child, filter, .. },
                BoundExprKind::JoinFilter {
                    child: other_child,
                    filter: other,
                    ..
                },
            ) => std::sync::Arc::ptr_eq(filter, other) && format!("{child:?}") == format!("{other_child:?}"),
            (
                BoundExprKind::TopNFilter { child, filter },
                BoundExprKind::TopNFilter {
                    child: other_child,
                    filter: other,
                },
            ) => std::sync::Arc::ptr_eq(filter, other) && format!("{child:?}") == format!("{other_child:?}"),
            _ => false,
        }
    }
}

/// What a join filter knows of the build keys of its join.
pub struct JoinFilter {
    /// `IS NOT DISTINCT FROM`: a NULL can match
    null_safe: bool,
    /// the type of the keys
    ty: LogicalType,
    /// `dynamic_or_filter_threshold` when the filter was planned
    in_threshold: usize,
    /// the keys once the build side is done, or `None` if they are not something a filter can use
    keys: OnceLock<Option<Keys>>,
    /// what `JoinFilterPushdownInfo::FinalizeFilters` gives the scans, once the build side is done
    published: OnceLock<Option<Published>>,
    /// whether the filter gave up: its join was built twice
    off: AtomicBool,
    /// what the selectivity of the Bloom filter on each thread is kept by
    id: u64,
    /// whether a scan it went to is large enough for the Bloom filter
    bloom: AtomicBool,
    /// what decides on a Bloom or prefix-range filter (`CanUseBloomFilter`)
    shape: JoinShape,
    /// the largest estimated rows of a scan it went to (`estimated_scan_cardinality`)
    scan_estimate: AtomicU64,
    /// the filter of the build keys published next to `published`
    runtime: OnceLock<Option<RuntimeFilter>>,
    /// `published` with its keys cast to the type of a scan's column, by that type
    converted: parking_lot::Mutex<Vec<(LogicalType, Option<Published>)>>,
    /// `PrefixRangeFilter` of strings: a bit per four-byte prefix from the smallest prefix of a key on
    prefixes: OnceLock<Option<(u32, Vec<u64>)>>,
}

/// `GetPrefixIntegerComparable`: the first four bytes of a string, as an integer that sorts as they do.
fn string_prefix(text: &[u8]) -> u32 {
    let mut bytes = [0u8; 4];
    for (at, byte) in text.iter().take(4).enumerate() {
        bytes[at] = *byte;
    }
    u32::from_be_bytes(bytes)
}

/// What of its join decides which filters of the build keys a join filter publishes.
#[derive(Debug, Clone, Default)]
pub struct JoinShape {
    /// the equalities among its conditions
    pub equalities: usize,
    /// the estimated rows of the probe side
    pub probe_estimate: u64,
    /// `build_side_has_filter`
    pub build_filtered: bool,
    /// the build key, as the filter names it
    pub key_name: String,
}

/// `DeferredRuntimeFilterType`: what a scan checks its values against besides `Published`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RuntimeFilter {
    /// `k IN BF(key)`
    Bloom,
    /// `k IN PRF(key)`
    PrefixRange,
}

const BUILD_TO_PROBE_RATIO_THRESHOLD: f64 = 1.0;
const NON_FILTERING_RATIO_THRESHOLD: f64 = 0.1;
const NON_FILTERING_BUILD_SIDE_THRESHOLD: usize = 4_194_304;
/// `SMALL_EXACT_PRF_BITS`
const SMALL_EXACT_PRF_BITS: u128 = 1 << 26;

/// `BloomFilterBitBudget`: `GetNumberOfSectors` of the rows, in bits.
fn bloom_filter_bits(rows: usize) -> u128 {
    let bits = 512usize.max(rows.saturating_mul(12)).next_power_of_two();
    ((bits >> 6).min(1 << 26) * 64) as u128
}

/// The filter of the build keys that a scan applies and shows (`Dynamic Filters`).
#[derive(Debug, Clone)]
enum Published {
    /// one key: `k = v`
    Single(Key),
    /// a few keys that are not a range of all integers between: `k IN (...)`, in order
    In(Vec<Key>),
    /// `k >= min AND k <= max`
    Range(Key, Key),
}

/// A key value, by the bytes that order it among the others of its type.
#[derive(Debug, Clone)]
struct Key {
    order: Vec<u8>,
    value: Value,
    /// the value of an integer type
    int: Option<i64>,
}

const ASCENDING: OrderModifiers = OrderModifiers::new(OrderType::Ascending, NullOrder::NullsLast);

/// The keys of `count` rows of `vector`, `None` for NULL.
fn keys_of(vector: &Vector, count: usize) -> Vec<Option<Key>> {
    let Ok(orders) = create_sort_keys(&[(vector, ASCENDING)], count) else {
        return Vec::new();
    };
    let unified = vector.to_unified(count);
    let integer = supported(vector.logical_type());
    let mut ints = vec![None; count];
    if integer {
        for_each_value(vector, count, |row, value| ints[row] = value);
    }
    orders
        .into_iter()
        .enumerate()
        .map(|(row, order)| {
            unified.is_valid(row).then(|| Key {
                order,
                value: vector.get_value(row),
                int: ints[row],
            })
        })
        .collect()
}

/// [`extreme_rows`] of strings, whose sort keys order as their bytes do, so none are made: the first row of each, found
/// by `threads` threads where there are many.
fn extreme_strings(vector: &Vector, count: usize, threads: usize) -> Option<(usize, usize)> {
    type End<'a> = (&'a [u8], usize);
    /// `ends` and the keys `low` and `high`: the earlier of two that are the same stays.
    fn wider<'a>(ends: Option<(End<'a>, End<'a>)>, low: End<'a>, high: End<'a>) -> Option<(End<'a>, End<'a>)> {
        let (least, most) = ends.unwrap_or((low, high));
        Some((
            if low.0 < least.0 { low } else { least },
            if high.0 > most.0 { high } else { most },
        ))
    }
    let unified = vector.to_unified(count);
    let ends_of = |part: usize| {
        let first = part * PARALLEL_KEYS;
        let mut ends: Option<(End, End)> = None;
        for row in (first..(first + PARALLEL_KEYS).min(count)).filter(|&row| unified.is_valid(row)) {
            let key = (unified.str_at(row), row);
            ends = wider(ends, key, key);
        }
        ends
    };
    let parts = count.div_ceil(PARALLEL_KEYS);
    let ends = if threads > 1 && parts > 1 {
        super::workers::parts(threads, parts, |part| {
            Ok(ends_of(part).map(|(low, high)| (low.1, high.1)))
        })
        .ok()?
        .into_iter()
        .flatten()
        .fold(None, |ends, (low, high)| {
            wider(ends, (unified.str_at(low), low), (unified.str_at(high), high))
        })
    } else {
        (0..parts)
            .filter_map(ends_of)
            .fold(None, |ends, (low, high)| wider(ends, low, high))
    };
    ends.map(|(low, high)| (low.1, high.1))
}

/// The rows of the smallest and the largest key of `count` rows of `vector`, NULLs left out.
fn extreme_rows(vector: &Vector, count: usize, threads: usize) -> Option<(usize, usize)> {
    if vector.physical_type() == PhysicalType::Varchar {
        return extreme_strings(vector, count, threads);
    }
    let mut ends: Option<(usize, usize)> = None;
    if supported(vector.logical_type()) {
        let mut bounds = (i64::MAX, i64::MIN);
        for_each_value(vector, count, |row, value| {
            if let Some(value) = value {
                let (low, high) = ends.get_or_insert((row, row));
                if value < bounds.0 {
                    (bounds.0, *low) = (value, row);
                }
                if value > bounds.1 {
                    (bounds.1, *high) = (value, row);
                }
            }
        });
        return ends;
    }
    let orders = create_sort_keys(&[(vector, ASCENDING)], count).ok()?;
    let unified = vector.to_unified(count);
    for (row, order) in orders.iter().enumerate().filter(|&(row, _)| unified.is_valid(row)) {
        let (low, high) = ends.get_or_insert((row, row));
        if order < &orders[*low] {
            *low = row;
        }
        if order > &orders[*high] {
            *high = row;
        }
    }
    ends
}

/// The name of the column an expression of a scan's column reads.
fn column_name(expr: &BoundExpr) -> String {
    match &expr.kind {
        BoundExprKind::Cast { child, .. } => column_name(child),
        _ => expr.alias.clone(),
    }
}

/// The size and signedness of the integer types a join filter goes through casts of.
fn integral(ty: &LogicalType) -> Option<(u8, bool)> {
    Some(match ty.id() {
        LogicalTypeId::TinyInt => (1, true),
        LogicalTypeId::SmallInt => (2, true),
        LogicalTypeId::Integer => (4, true),
        LogicalTypeId::BigInt => (8, true),
        LogicalTypeId::UTinyInt => (1, false),
        LogicalTypeId::USmallInt => (2, false),
        LogicalTypeId::UInteger => (4, false),
        LogicalTypeId::UBigInt => (8, false),
        _ => return None,
    })
}

/// `RuntimeFilterCastCanFail`.
fn cast_can_fail(source: &LogicalType, target: &LogicalType) -> bool {
    if source == target {
        return false;
    }
    let (Some((source_size, source_signed)), Some((target_size, target_signed))) = (integral(source), integral(target))
    else {
        return true;
    };
    if source_size > target_size {
        return true;
    }
    if source_signed == target_signed {
        return false;
    }
    source_signed || source_size >= target_size
}

/// `PushdownJoinFilterExpressionInternal`: the output column under integer casts, also of a VARIANT to an
/// integer (`IsJoinFilterPushdownVariantIntegralCast`), with the casts from the column outward and whether
/// each was a TRY_CAST.
fn peel_casts(expr: &BoundExpr) -> Option<(usize, Vec<(LogicalType, bool)>)> {
    match &expr.kind {
        BoundExprKind::Reference(column) => Some((*column, Vec::new())),
        BoundExprKind::Cast { child, try_cast, .. }
            if (integral(&child.return_type).is_some() || child.return_type.id() == LogicalTypeId::Variant)
                && integral(&expr.return_type).is_some() =>
        {
            let (column, mut casts) = peel_casts(child)?;
            casts.push((expr.return_type.clone(), *try_cast));
            Some((column, casts))
        }
        _ => None,
    }
}

/// `PushdownJoinFilterExpressionInternal`: no nested types, and no INTERVAL.
pub(crate) fn filterable(ty: &LogicalType) -> bool {
    !ty.is_nested()
        && !matches!(
            ty.id(),
            LogicalTypeId::Interval | LogicalTypeId::Any | LogicalTypeId::Unknown | LogicalTypeId::SqlNull
        )
}

impl fmt::Debug for JoinFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JoinFilter")
    }
}

struct Keys {
    min: i64,
    max: i64,
    /// a Bloom filter of 64-bit blocks, each key setting three bits of one block
    blocks: Vec<u64>,
    /// how many low bits of a hash the block index drops
    shift: u32,
    has_null: bool,
    /// `PrefixRangeFilter` of keys whose span fits its bits: a bit per value from `min` to `max`, which says
    /// exactly whether a value is a key, and one past `max` that is not set
    exact: Option<Vec<u64>>,
}

/// What types a filter can take its keys of: the integers keys of tables are.
fn supported(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::Integer | LogicalTypeId::BigInt | LogicalTypeId::Date
    )
}

#[inline]
fn hash(value: i64) -> u64 {
    // MurmurHash3's finalizer
    let mut h = value as u64;
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 33)
}

#[inline]
fn block_bits(h: u64) -> u64 {
    (1 << (h & 63)) | (1 << ((h >> 6) & 63)) | (1 << ((h >> 12) & 63))
}

impl Keys {
    /// The filter of `count` rows of `vector`, of a type that is [`supported`]: a bit per value between the smallest
    /// and the largest, which no row passes that is not a key, where that takes little room or `prefix_range` asks
    /// for it, and a Bloom filter otherwise.
    #[cfg(test)]
    fn new(vector: &Vector, count: usize, prefix_range: bool) -> Self {
        Self::build(vector, count, prefix_range, None, None)
    }

    /// [`Self::new`], of keys that `parallel` has the smallest and largest of already and whose bits it sets on its
    /// threads, a part of the keys on each; or, without it, of keys without NULLs whose `extremes` were found.
    fn build(
        vector: &Vector,
        count: usize,
        prefix_range: bool,
        parallel: Option<ParallelKeys<'_>>,
        extremes: Option<Extremes>,
    ) -> Self {
        let mut keys = Self {
            min: i64::MAX,
            max: i64::MIN,
            blocks: Vec::new(),
            shift: 64,
            has_null: false,
            exact: None,
        };
        let (mut min, mut max) = (i64::MAX, i64::MIN);
        match (&parallel, extremes) {
            (Some(parallel), _) => {
                (min, max) = (parallel.extremes.min, parallel.extremes.max);
                keys.has_null = parallel.keys.has_null();
            }
            (None, Some(extremes)) => (min, max) = (extremes.min, extremes.max),
            (None, None) => {
                keys.has_null = for_each_key(vector, count, |value| {
                    min = min.min(value);
                    max = max.max(value);
                });
            }
        }
        (keys.min, keys.max) = (min, max);
        let blocks = (count * BITS_PER_KEY / 64).max(1).next_power_of_two();
        let small = ((blocks * 64 * EXACT_BLOOM_RATIO) as u128).max(CACHED_EXACT_BITS);
        let limit = if prefix_range {
            SMALL_EXACT_PRF_BITS
        } else {
            small.min(SMALL_EXACT_PRF_BITS)
        };
        let span = i128::from(max) - i128::from(min) + 1;
        if min <= max && span as u128 <= limit {
            // and one past them, for the values that are not between them
            let words = (span as u64 / 64 + 1) as usize;
            let bit = |value: i64| {
                let at = (value - min) as u64;
                ((at / 64) as usize, 1u64 << (at % 64))
            };
            if let Some(bits) = parallel.and_then(|parallel| parallel.fill(words, bit)) {
                keys.exact = Some(bits);
                return keys;
            }
            let mut bits = vec![0u64; words];
            let mut set = gathered(&mut bits, &bit);
            for_each_key(vector, count, |value| set(0, value));
            drop(set);
            keys.exact = Some(bits);
            return keys;
        }
        keys.shift = 64 - blocks.trailing_zeros();
        let shift = keys.shift;
        let bit = |value: i64| {
            let h = hash(value);
            let block = if shift >= 64 { 0 } else { (h >> shift) as usize };
            (block, block_bits(h))
        };
        if let Some(filled) = parallel.and_then(|parallel| parallel.fill(blocks, bit)) {
            keys.blocks = filled;
            return keys;
        }
        keys.blocks = vec![0; blocks];
        for_each_key(vector, count, |value| {
            let (block, set) = bit(value);
            keys.blocks[block] |= set;
        });
        keys
    }

    #[inline]
    fn block(&self, h: u64) -> usize {
        if self.shift >= 64 {
            0
        } else {
            (h >> self.shift) as usize
        }
    }

    #[inline]
    fn may_contain(&self, value: i64) -> bool {
        if value < self.min || value > self.max {
            return false;
        }
        if let Some(bits) = &self.exact {
            let at = (value - self.min) as u64;
            return bits[(at / 64) as usize] & (1 << (at % 64)) != 0;
        }
        let h = hash(value);
        let bits = block_bits(h);
        self.blocks[self.block(h)] & bits == bits
    }
}

impl Keys {
    /// The rows of `values` that [`Self::may_contain`], into `kept`: 64 rows at a time into a bit each, so that rows
    /// that go nowhere, the usual case, are not written one by one. Compiled for the highest x86-64 level the
    /// processor has ([`simd::dispatch`]): the hash's multiplies and the shifts of the bits by a count in any register
    /// (BMI2) are most of the work, and AVX2 takes several rows at once.
    fn select_flat<T: Copy + Into<i64>>(&self, values: &[T], kept: &mut Vec<u32>) {
        simd::dispatch(|| self.select_flat_in(values, kept))
    }

    #[inline(always)]
    fn select_flat_in<T: Copy + Into<i64>>(&self, values: &[T], kept: &mut Vec<u32>) {
        kept.clear();
        kept.reserve(values.len() + 64);
        if let Some(bits) = &self.exact {
            // the masks of all the values first, in one loop the processor's widest copy of runs
            let mut masks = Vec::new();
            pintaildb_common::vector::bitmap_masks(
                bits,
                self.min,
                self.max.wrapping_sub(self.min) as u64,
                values,
                &mut masks,
            );
            for (n, &mask) in masks.iter().enumerate() {
                push_rows(mask, (n * 64) as u32, kept);
            }
            return;
        }
        for (n, block) in values.chunks(64).enumerate() {
            let mask = match <&[T; 64]>::try_from(block) {
                Ok(block) => self.mask(block),
                Err(_) => block.iter().enumerate().fold(0, |mask, (i, &value)| {
                    mask | (u64::from(self.may_contain(value.into())) << i)
                }),
            };
            push_rows(mask, (n * 64) as u32, kept);
        }
    }

    /// A bit for each of `block` that the filter lets through.
    #[inline]
    fn mask<T: Copy + Into<i64>>(&self, block: &[T; 64]) -> u64 {
        match &self.exact {
            Some(bits) => self.exact_mask(bits, block),
            None => self.bloom_mask(block),
        }
    }

    /// A bit for each of `block` that is a key, by the bits of all values from `min` to `max`.
    #[inline]
    fn exact_mask<T: Copy + Into<i64>>(&self, bits: &[u64], block: &[T; 64]) -> u64 {
        pintaildb_common::vector::bitmap_mask(bits, self.min, self.max.wrapping_sub(self.min) as u64, block)
    }

    /// A bit for each of `block` that the Bloom filter lets through.
    #[inline]
    fn bloom_mask<T: Copy + Into<i64>>(&self, block: &[T; 64]) -> u64 {
        let span = self.max.wrapping_sub(self.min) as u64;
        let mut mask = 0u64;
        for (i, &value) in block.iter().enumerate() {
            let value: i64 = value.into();
            let h = hash(value);
            let bits = block_bits(h);
            let pass = ((value.wrapping_sub(self.min) as u64) <= span) & (self.blocks[self.block(h)] & bits == bits);
            mask |= u64::from(pass) << i;
        }
        mask
    }
}

/// Adds the rows of `0..count` to `kept` that `test` passes, which gets 64 values at a time and gives a bit for each;
/// of NULLs, all where `null_passes`. Compiled for the highest x86-64 level the processor has, as
/// [`Keys::select_flat`] is, `test` with it.
pub(super) fn select_blocks<T: NativeType>(
    unified: &UnifiedFormat,
    count: usize,
    null_passes: bool,
    kept: &mut Vec<u32>,
    test: impl Fn(&[T; 64]) -> u64,
) {
    simd::dispatch(|| select_blocks_in(unified, count, null_passes, kept, test))
}

/// Sets the bits of `marks`, a word for each 64 rows of `0..count`, to those that `test` gives, as [`select_blocks`]
/// does; that of a NULL is 0.
pub(super) fn mark_blocks<T: NativeType>(
    unified: &UnifiedFormat,
    count: usize,
    marks: &mut [u64],
    test: impl Fn(&[T; 64]) -> u64,
) {
    simd::dispatch(|| each_block(unified, count, false, test, |mask, first| marks[first / 64] = mask));
}

#[inline(always)]
fn select_blocks_in<T: NativeType>(
    unified: &UnifiedFormat,
    count: usize,
    null_passes: bool,
    kept: &mut Vec<u32>,
    test: impl Fn(&[T; 64]) -> u64,
) {
    each_block(unified, count, null_passes, test, |mask, first| {
        push_rows(mask, first as u32, kept);
    });
}

/// Calls `emit` with a bit for each of 64 rows, and the first of them.
#[inline(always)]
fn each_block<T: NativeType>(
    unified: &UnifiedFormat,
    count: usize,
    null_passes: bool,
    test: impl Fn(&[T; 64]) -> u64,
    mut emit: impl FnMut(u64, usize),
) {
    let data = unified.data::<T>();
    let identity = matches!(unified.sel, SelectionVector::Identity);
    let indices = unified.sel.indices();
    for first in (0..count).step_by(64) {
        let rows = (count - first).min(64);
        let mut gathered = [T::default(); 64];
        let block = match (identity, indices) {
            (true, _) if rows == 64 => data[first..].first_chunk().expect("64 rows left"),
            (true, _) => {
                gathered[..rows].copy_from_slice(&data[first..first + rows]);
                &gathered
            }
            (_, Some(indices)) => {
                for (slot, &index) in gathered.iter_mut().zip(&indices[first..first + rows]) {
                    *slot = data[index as usize];
                }
                &gathered
            }
            (_, None) => {
                for (i, slot) in gathered[..rows].iter_mut().enumerate() {
                    *slot = data[unified.sel.get(first + i)];
                }
                &gathered
            }
        };
        let mut mask = test(block);
        if let Some(entries) = unified.validity.entries() {
            let valid = match identity {
                true => entries[first / 64],
                false => (0..rows).fold(0, |valid, i| {
                    valid | u64::from(unified.validity.is_valid(unified.sel.get(first + i))) << i
                }),
            };
            mask = (mask & valid) | if null_passes { !valid } else { 0 };
        }
        emit(mask & (u64::MAX >> (64 - rows)), first);
    }
}

/// Adds the rows of the bits of `mask`, from row `first` on, to `kept`: written into room for 64 rows at the end of
/// it, which it is then cut back from, rather than pushed one at a time (a push checks its room and stores its length
/// for each row) or gathered first and copied (TPC-H Q12's range of `l_receiptdate` took 10% of its time in the two).
#[inline(always)]
pub(super) fn push_rows(mut mask: u64, first: u32, kept: &mut Vec<u32>) {
    if mask == 0 {
        return;
    }
    if mask == u64::MAX {
        kept.extend(first..first + 64);
        return;
    }
    let at = kept.len();
    kept.resize(at + 64, 0);
    let rows: &mut [u32; 64] = kept[at..].first_chunk_mut().expect("room for 64 rows");
    let ones = mask.count_ones() as usize;
    if ones <= 8 {
        // few rows: each found in turn
        for slot in &mut rows[..ones] {
            *slot = first + mask.trailing_zeros();
            mask &= mask - 1;
        }
    } else {
        write_many_rows(mask, first, rows);
    }
    kept.truncate(at + ones);
}

/// [`push_rows`] of many bits, apart from it so that those of few stay small where they are used: eight rows at a
/// time, those of a byte's bits written together before the count moves past them.
#[inline(never)]
fn write_many_rows(mask: u64, first: u32, rows: &mut [u32; 64]) {
    let mut at = 0;
    for (n, byte) in mask.to_le_bytes().into_iter().enumerate() {
        let base = first + n as u32 * 8;
        // at most 8 for each byte before this one
        let slots = &mut rows[at..at + 8];
        for (slot, &bit) in slots.iter_mut().zip(&SET_BITS[usize::from(byte)]) {
            *slot = base + u32::from(bit);
        }
        at += byte.count_ones() as usize;
    }
}

/// The positions of the bits set in each byte, lowest first; those past them are not used.
static SET_BITS: [[u8; 8]; 256] = {
    let mut table = [[0; 8]; 256];
    let mut byte = 0;
    while byte < 256 {
        let (mut bit, mut at) = (0, 0);
        while bit < 8 {
            if byte >> bit & 1 == 1 {
                table[byte][at] = bit as u8;
                at += 1;
            }
            bit += 1;
        }
        byte += 1;
    }
    table
};

/// A bit for each of 64 rows, set where `pass` is.
#[inline]
pub(super) fn mask_of(pass: &[bool; 64]) -> u64 {
    let (eights, _) = pass.as_chunks::<8>();
    eights.iter().enumerate().fold(0, |mask, (n, eight)| {
        // each byte 0 or 1: the product has the byte `i`'s at bit `56 + i`
        let bytes = u64::from_le_bytes(eight.map(u8::from));
        mask | ((bytes.wrapping_mul(0x0102_0408_1020_4080) >> 56) << (n * 8))
    })
}

/// Calls `f` with each value of an integer vector of a supported type that is not NULL, and gives whether one is.
fn for_each_key(vector: &Vector, count: usize, mut f: impl FnMut(i64)) -> bool {
    let unified = vector.to_unified(count);
    if matches!(unified.sel, SelectionVector::Identity) && unified.validity.all_valid() {
        if vector.logical_type().id() == LogicalTypeId::BigInt {
            unified.data::<i64>()[..count].iter().for_each(|&value| f(value));
        } else {
            unified.data::<i32>()[..count]
                .iter()
                .for_each(|&value| f(i64::from(value)));
        }
        return false;
    }
    let mut has_null = false;
    for_each_value(vector, count, |_, value| match value {
        Some(value) => f(value),
        None => has_null = true,
    });
    has_null
}

/// Calls `f` with each row's value, or `None` for a NULL, of an integer vector of a supported type.
fn for_each_value(vector: &Vector, count: usize, mut f: impl FnMut(usize, Option<i64>)) {
    let unified = vector.to_unified(count);
    if vector.logical_type().id() == LogicalTypeId::BigInt {
        let data = unified.data::<i64>();
        for row in 0..count {
            f(row, unified.is_valid(row).then(|| data[unified.sel.get(row)]));
        }
    } else {
        let data = unified.data::<i32>();
        for row in 0..count {
            f(
                row,
                unified.is_valid(row).then(|| i64::from(data[unified.sel.get(row)])),
            );
        }
    }
}

/// From how many keys a filter goes over them on several threads, a part of this many on each at a time.
const PARALLEL_KEYS: usize = 1 << 16;

/// Filters of at most this many words are set by each part in words of its own: in shared ones, threads that set
/// bits of the same few lines wait on each other.
const LOCAL_FILL_WORDS: usize = 1 << 13;

/// Larger filters are set by each thread in words of its own where all threads' words are at most this many a key:
/// an atomic `or` into shared words took twice the time of one thread (TPC-DS Q14, 860,000 keys over 140,860
/// words). Sparser filters, where zeroing and joining the words would take longer than the keys, share them.
const THREAD_FILL_WORDS_PER_KEY: usize = 2;

/// How many words of the threads' own a thread joins at a time.
const JOIN_FILL_WORDS: usize = 1 << 14;

/// The keys of a flat vector of a [`supported`] type, as they are stored, and the words of its validity where some
/// are NULL.
#[derive(Clone, Copy)]
struct FlatKeys<'a> {
    values: FlatValues<'a>,
    valid: Option<&'a [u64]>,
}

#[derive(Clone, Copy)]
enum FlatValues<'a> {
    Big(&'a [i64]),
    Small(&'a [i32]),
}

impl<'a> FlatKeys<'a> {
    /// The first `count` keys of `unified`, of type `ty`, where they are flat.
    fn of(unified: &'a UnifiedFormat, ty: &LogicalType, count: usize) -> Option<Self> {
        if !supported(ty) || !matches!(unified.sel, SelectionVector::Identity) {
            return None;
        }
        let valid = match unified.validity.entries() {
            Some(words) if !unified.validity.all_valid() => Some(words.get(..count.div_ceil(64))?),
            _ => None,
        };
        let values = match ty.id() {
            LogicalTypeId::BigInt => FlatValues::Big(unified.data::<i64>().get(..count)?),
            _ => FlatValues::Small(unified.data::<i32>().get(..count)?),
        };
        Some(Self { values, valid })
    }

    fn len(&self) -> usize {
        match self.values {
            FlatValues::Big(keys) => keys.len(),
            FlatValues::Small(keys) => keys.len(),
        }
    }

    /// `f` of each key of part `part` that is not NULL, with its row.
    fn each(&self, part: usize, mut f: impl FnMut(usize, i64)) {
        let first = part * PARALLEL_KEYS;
        let end = (first + PARALLEL_KEYS).min(self.len());
        match (self.values, self.valid) {
            (FlatValues::Big(keys), None) => keys[first..end]
                .iter()
                .enumerate()
                .for_each(|(i, &key)| f(first + i, key)),
            (FlatValues::Small(keys), None) => keys[first..end]
                .iter()
                .enumerate()
                .for_each(|(i, &key)| f(first + i, i64::from(key))),
            (values, Some(valid)) => {
                let key = |row: usize| match values {
                    FlatValues::Big(keys) => keys[row],
                    FlatValues::Small(keys) => i64::from(keys[row]),
                };
                // a part starts on a word of the validity, as `PARALLEL_KEYS` is a multiple of 64
                for (n, &word) in valid[first / 64..end.div_ceil(64)].iter().enumerate() {
                    let base = first + n * 64;
                    let mut word = if base + 64 > end {
                        word & ((1u64 << (end - base)) - 1)
                    } else {
                        word
                    };
                    while word != 0 {
                        let row = base + word.trailing_zeros() as usize;
                        f(row, key(row));
                        word &= word - 1;
                    }
                }
            }
        }
    }

    /// Whether some key is NULL.
    fn has_null(&self) -> bool {
        self.valid.is_some()
    }

    fn parts(&self) -> usize {
        self.len().div_ceil(PARALLEL_KEYS)
    }
}

/// A function that sets the bit of each key it is given (its word and the bit in it, by `bit`) in `bits`, the bits of
/// a word gathered while the keys stay in it (keys in order, as a primary key's often are) so that a key does not wait
/// for the store of the one before; the last word's go in when the function is dropped.
fn gathered<'a>(bits: &'a mut [u64], bit: &'a (impl Fn(i64) -> (usize, u64) + ?Sized)) -> impl FnMut(usize, i64) + 'a {
    struct Gather<'a> {
        bits: &'a mut [u64],
        current: usize,
        gathered: u64,
    }
    impl Drop for Gather<'_> {
        fn drop(&mut self) {
            if let Some(word) = self.bits.get_mut(self.current) {
                *word |= self.gathered;
            }
        }
    }
    let mut state = Gather {
        bits,
        current: 0,
        gathered: 0,
    };
    move |_, key| {
        let (word, set) = bit(key);
        if word != state.current {
            state.bits[state.current] |= state.gathered;
            (state.current, state.gathered) = (word, 0);
        }
        state.gathered |= set;
    }
}

/// The [`Extremes`] of `count` keys of `vector`, of a type that is [`supported`], where they are flat and none is
/// NULL: the smallest and largest in a pass that runs on vectors, then a row of each, looked for from the end where
/// keys in order have it (the row of a key is only read for its value).
fn flat_extremes(vector: &Vector, count: usize) -> Option<Extremes> {
    fn of<T: Copy + Ord + Into<i64>>(keys: &[T]) -> Option<Extremes> {
        let (&first, _) = keys.split_first()?;
        let (min, max) = keys
            .iter()
            .fold((first, first), |(min, max), &key| (min.min(key), max.max(key)));
        Some(Extremes {
            min: min.into(),
            low: keys.iter().position(|&key| key == min)?,
            max: max.into(),
            high: keys.iter().rposition(|&key| key == max)?,
        })
    }
    let unified = vector.to_unified(count);
    if !matches!(unified.sel, SelectionVector::Identity) || !unified.validity.all_valid() {
        return None;
    }
    match vector.logical_type().id() {
        LogicalTypeId::BigInt => of(unified.data::<i64>().get(..count)?),
        LogicalTypeId::Integer | LogicalTypeId::Date => of(unified.data::<i32>().get(..count)?),
        _ => None,
    }
}

/// The smallest and largest key, and the first row of each, as [`extreme_rows`] finds them.
#[derive(Clone, Copy)]
struct Extremes {
    min: i64,
    low: usize,
    max: i64,
    high: usize,
}

/// The keys of a filter that it goes over on several threads: their [`Extremes`], found so already.
#[derive(Clone, Copy)]
struct ParallelKeys<'a> {
    keys: FlatKeys<'a>,
    threads: usize,
    extremes: Extremes,
}

impl<'a> ParallelKeys<'a> {
    /// Where there are enough keys, and more than one thread: each part's extremes on a thread, then those of the
    /// parts in their order, so that a tie keeps the first row as one pass does.
    fn new(keys: FlatKeys<'a>, threads: usize) -> Option<Self> {
        if threads < 2 || keys.len() < 2 * PARALLEL_KEYS {
            return None;
        }
        let parts = super::workers::parts(threads, keys.parts(), |part| {
            let mut ends: Option<Extremes> = None;
            keys.each(part, |row, key| {
                let ends = ends.get_or_insert(Extremes {
                    min: key,
                    low: row,
                    max: key,
                    high: row,
                });
                if key < ends.min {
                    (ends.min, ends.low) = (key, row);
                }
                if key > ends.max {
                    (ends.max, ends.high) = (key, row);
                }
            });
            Ok(ends)
        })
        .ok()?;
        let extremes = parts.into_iter().flatten().reduce(|mut ends, part| {
            if part.min < ends.min {
                (ends.min, ends.low) = (part.min, part.low);
            }
            if part.max > ends.max {
                (ends.max, ends.high) = (part.max, part.high);
            }
            ends
        })?;
        Some(Self {
            keys,
            threads,
            extremes,
        })
    }

    /// `words` words with the bit `bit` gives each key set (its word, and the bit in it), each part's keys on a
    /// thread: as one pass sets them, which order doesn't change.
    fn fill(self, words: usize, bit: impl Fn(i64) -> (usize, u64) + Sync) -> Option<Vec<u64>> {
        if words <= LOCAL_FILL_WORDS {
            // few words, which the threads would all write: each part sets its own, and they are joined after
            let parts = super::workers::parts(self.threads, self.keys.parts(), |part| {
                let mut bits = vec![0u64; words];
                self.keys.each(part, gathered(&mut bits, &bit));
                Ok(bits)
            })
            .ok()?;
            return parts.into_iter().reduce(|mut all, part| {
                all.iter_mut().zip(part).for_each(|(word, part)| *word |= part);
                all
            });
        }
        let parts = self.keys.parts();
        let threads = self.threads.min(parts);
        if words.saturating_mul(threads) <= THREAD_FILL_WORDS_PER_KEY.saturating_mul(self.keys.len()) {
            // each thread sets the parts `thread`, `thread + threads`, ... in words of its own, and the threads then
            // join them a range of words each
            let own = super::workers::parts(threads, threads, |thread| {
                let mut bits = vec![0u64; words];
                for part in (thread..parts).step_by(threads) {
                    self.keys.each(part, gathered(&mut bits, &bit));
                }
                Ok(bits)
            })
            .ok()?;
            let joined = super::workers::parts(self.threads, words.div_ceil(JOIN_FILL_WORDS), |range| {
                let start = range * JOIN_FILL_WORDS;
                let end = (start + JOIN_FILL_WORDS).min(words);
                let mut joined = own[0][start..end].to_vec();
                for bits in &own[1..] {
                    joined
                        .iter_mut()
                        .zip(&bits[start..end])
                        .for_each(|(word, bits)| *word |= bits);
                }
                Ok(joined)
            })
            .ok()?;
            return Some(joined.concat());
        }
        let shared: Vec<AtomicU64> = (0..words).map(|_| AtomicU64::new(0)).collect();
        super::workers::parts(self.threads, parts, |part| {
            self.keys.each(part, |_, key| {
                let (word, set) = bit(key);
                // a key whose bits are all set needs no write, which would take the line from the other threads; only
                // some of them set can be those of other keys
                if shared[word].load(Ordering::Relaxed) & set != set {
                    shared[word].fetch_or(set, Ordering::Relaxed);
                }
            });
            Ok(())
        })
        .ok()?;
        Some(shared.into_iter().map(AtomicU64::into_inner).collect())
    }
}

impl JoinFilter {
    pub fn new(null_safe: bool, ty: LogicalType, shape: JoinShape) -> Self {
        Self {
            shape,
            scan_estimate: AtomicU64::new(0),
            runtime: OnceLock::new(),
            converted: parking_lot::Mutex::new(Vec::new()),
            prefixes: OnceLock::new(),
            null_safe,
            ty,
            in_threshold: IN_FILTER_THRESHOLD.with(std::cell::Cell::get),
            keys: OnceLock::new(),
            published: OnceLock::new(),
            off: AtomicBool::new(false),
            id: NEXT_FILTER_ID.fetch_add(1, Ordering::Relaxed),
            bloom: AtomicBool::new(false),
        }
    }

    /// Takes the keys of the whole build side, `count` rows of `keys`; `complete` is false when some
    /// of the build side is not there (it went to a file), and then the filter lets everything pass.
    /// Keys of a supported type, flat and without NULLs, many of them, it goes over on `threads` threads.
    pub fn set(&self, keys: &Vector, count: usize, complete: bool, threads: usize) {
        let typed = supported(keys.logical_type());
        let usable = complete && count <= MAX_KEYS && typed;
        let unified = (usable && threads > 1 && count >= 2 * PARALLEL_KEYS).then(|| keys.to_unified(count));
        let parallel = unified
            .as_ref()
            .and_then(|unified| FlatKeys::of(unified, keys.logical_type(), count))
            .and_then(|flat| ParallelKeys::new(flat, threads));
        // on one thread, of keys without NULLs, their extremes in one pass, for both the published filter and the bits
        let flat = match parallel {
            None if usable => flat_extremes(keys, count),
            _ => None,
        };
        let extremes = parallel
            .map(|parallel| parallel.extremes)
            .or(flat)
            .map(|extremes| (extremes.low, extremes.high));
        let published = complete
            .then(|| self.finalize_filters(keys, count, extremes, threads))
            .flatten();
        let runtime = match &published {
            Some(Published::In(values)) => self.runtime_filter(values.first(), values.last(), count),
            Some(Published::Range(min, max)) => self.runtime_filter(Some(min), Some(max), count),
            _ => None,
        };
        let value =
            usable.then(|| Keys::build(keys, count, runtime == Some(RuntimeFilter::PrefixRange), parallel, flat));
        // of strings, the prefix-range filter has a bit per prefix of the keys
        let prefixes = (runtime == Some(RuntimeFilter::PrefixRange)
            && complete
            && keys.logical_type().id() == LogicalTypeId::Varchar)
            .then(|| {
                let unified = keys.to_unified(count);
                let prefixes: Vec<u32> = (0..count)
                    .filter(|&row| unified.is_valid(row))
                    .map(|row| string_prefix(unified.str_at(row)))
                    .collect();
                let (min, max) = (*prefixes.iter().min()?, *prefixes.iter().max()?);
                let span = u64::from(max - min) + 1;
                if u128::from(span) > SMALL_EXACT_PRF_BITS {
                    return None;
                }
                let mut bits = vec![0u64; span.div_ceil(64) as usize];
                for prefix in prefixes {
                    let at = u64::from(prefix - min);
                    bits[(at / 64) as usize] |= 1 << (at % 64);
                }
                Some((min, bits))
            })
            .flatten();
        let _ = self.prefixes.set(prefixes);
        if self.keys.set(value).is_err() || self.published.set(published).is_err() || self.runtime.set(runtime).is_err()
        {
            // a join that runs twice would give a scan the keys of the time before
            self.off.store(true, Ordering::Relaxed);
        }
    }

    /// `FinalizeFilters`: one key, an IN list of a few, or their range. NULL keys match no row
    /// with `=`; with `IS NOT DISTINCT FROM` the NULL rows of the scan stay anyway.
    /// `extremes`: the rows of the smallest and largest key, where they were found already.
    fn finalize_filters(
        &self,
        keys: &Vector,
        count: usize,
        extremes: Option<(usize, usize)>,
        threads: usize,
    ) -> Option<Published> {
        if count > MAX_KEYS {
            return None;
        }
        if count > self.in_threshold {
            // `FinalizeMinMax`: too many keys for an IN list, so only the smallest and largest
            let (low, high) = match extremes {
                Some(rows) => rows,
                None => extreme_rows(keys, count, threads)?,
            };
            let mut ends = keys.clone();
            ends.slice(&SelectionVector::from_vec(vec![low as u32, high as u32]), 2);
            let mut ends = keys_of(&ends, 2).into_iter();
            let (min, max) = (ends.next()??, ends.next()??);
            if min.order == max.order {
                return Some(Published::Single(min));
            }
            return Some(Published::Range(min, max));
        }
        let mut values: Vec<Key> = keys_of(keys, count).into_iter().flatten().collect();
        values.sort_by(|a, b| a.order.cmp(&b.order));
        let (min, max) = (values.first()?.clone(), values.last()?.clone());
        if min.order == max.order {
            return Some(Published::Single(min));
        }
        // `PushInFilter`: neither NULL (they are out already) nor every integer of the range
        if count > 1 && count <= self.in_threshold {
            values.dedup_by(|a, b| a.order == b.order);
            let dense = match (min.int, max.int) {
                (Some(low), Some(high)) => (high as i128 - low as i128 + 1) == values.len() as i128,
                _ => false,
            };
            if !dense {
                return Some(Published::In(values));
            }
        }
        Some(Published::Range(min, max))
    }

    /// `CanUseBloomFilter`: the join has one equality, and its build side is not larger than its
    /// probe side, nor large and unfiltered next to it.
    fn can_use_bloom_filter(&self, build_rows: usize) -> bool {
        let mut probe = self.shape.probe_estimate;
        if self.shape.build_filtered {
            probe = probe.max(self.scan_estimate.load(Ordering::Relaxed));
        }
        let ratio = build_rows as f64 / probe as f64;
        self.shape.equalities == 1
            && ratio <= BUILD_TO_PROBE_RATIO_THRESHOLD
            && !(!self.shape.build_filtered
                && ratio > NON_FILTERING_RATIO_THRESHOLD
                && build_rows > NON_FILTERING_BUILD_SIDE_THRESHOLD)
    }

    /// `TryComputeSpan`: how far apart the smallest and largest key are, where the type has that.
    fn span(&self, min: &Key, max: &Key) -> Option<u128> {
        if let (Some(low), Some(high)) = (min.int, max.int) {
            let (lowest, highest): (i128, i128) = match self.ty.id() {
                LogicalTypeId::TinyInt => (i8::MIN.into(), i8::MAX.into()),
                LogicalTypeId::SmallInt => (i16::MIN.into(), i16::MAX.into()),
                LogicalTypeId::Integer | LogicalTypeId::Date => (i32::MIN.into(), i32::MAX.into()),
                _ => (i64::MIN.into(), i64::MAX.into()),
            };
            let span = high as i128 - low as i128;
            return (span >= lowest && span <= highest).then_some(span as u128);
        }
        if self.ty.id() == LogicalTypeId::Varchar {
            // `GetPrefixIntegerComparable`: the first four bytes
            let prefix = |key: &Key| {
                let text = key.value.try_to_string().unwrap_or_default();
                let mut bytes = [0u8; 4];
                for (at, byte) in text.bytes().take(4).enumerate() {
                    bytes[at] = byte;
                }
                u32::from_be_bytes(bytes)
            };
            return prefix(max).checked_sub(prefix(min)).map(u128::from);
        }
        None
    }

    /// The prefix-range filter where the keys are close enough together, else the Bloom filter,
    /// for keys that are not all one (`FinalizeFilters`).
    fn runtime_filter(&self, min: Option<&Key>, max: Option<&Key>, build_rows: usize) -> Option<RuntimeFilter> {
        if !self.can_use_bloom_filter(build_rows) {
            return None;
        }
        let prefix_type = supported(&self.ty)
            || matches!(
                self.ty.id(),
                LogicalTypeId::TinyInt
                    | LogicalTypeId::SmallInt
                    | LogicalTypeId::UTinyInt
                    | LogicalTypeId::USmallInt
                    | LogicalTypeId::UInteger
                    | LogicalTypeId::UBigInt
                    | LogicalTypeId::Varchar
            );
        if prefix_type
            && let (Some(min), Some(max)) = (min, max)
            && let Some(span) = self.span(min, max)
            && (span < SMALL_EXACT_PRF_BITS || span <= bloom_filter_bits(build_rows))
        {
            return Some(RuntimeFilter::PrefixRange);
        }
        Some(RuntimeFilter::Bloom)
    }

    /// Whether the filter has the keys of its join and still drops rows with them.
    pub fn is_active(&self) -> bool {
        if self.off.load(Ordering::Relaxed) {
            return false;
        }
        self.published.get().is_some_and(Option::is_some) || self.keys.get().is_some_and(Option::is_some)
    }

    /// Whether the filter lets every row through on this thread for now, as it dropped too few
    /// (`SelectivityStats::IsActive`).
    pub fn is_paused(&self) -> bool {
        selectivity(self.id, |stats| !stats.is_active())
    }

    /// `DynamicFilter::CheckStatistics` of integers: whether no row of a column of `ty` can match a key the build
    /// published, where its values that are not NULL lie in `min..=max`, and `has_null` tells if it has NULLs.
    pub fn excludes_rows(&self, ty: &LogicalType, min: &Value, max: &Value, has_null: bool, keep_null: bool) -> bool {
        if self.off.load(Ordering::Relaxed) || (has_null && (self.null_safe || keep_null)) || !supported(ty) {
            return false;
        }
        let (Some(low), Some(high)) = (min.as_i128(), max.as_i128()) else {
            return false;
        };
        let excluded = |published: &Published| {
            let int = |key: &Key| key.int.map(i128::from);
            match published {
                Published::Single(key) => int(key).is_some_and(|key| key < low || key > high),
                // the keys of an IN list are in order: the first not below `low` tells
                Published::In(keys) => {
                    keys.iter().all(|key| key.int.is_some())
                        && keys
                            .get(keys.partition_point(|key| int(key) < Some(low)))
                            .is_none_or(|key| int(key) > Some(high))
                }
                Published::Range(first, last) => match (int(first), int(last)) {
                    (Some(first), Some(last)) => last < low || first > high,
                    _ => false,
                },
            }
        };
        if *ty == self.ty {
            return self.published.get().and_then(Option::as_ref).is_some_and(excluded);
        }
        self.published_for(ty).as_ref().is_some_and(excluded)
    }

    /// Whether the keys published rule out `value`, a value every row of a file has (`ConstantFilter` of a hive
    /// partition, which an optional filter is evaluated on too).
    pub fn excludes_value(&self, value: &Value) -> bool {
        if value.is_null() || self.off.load(Ordering::Relaxed) {
            return false;
        }
        let Some(Some(key)) = keys_of(&Vector::constant(value), 1).pop() else {
            return false;
        };
        match self.published_for(value.logical_type()) {
            Some(Published::Single(single)) => single.order != key.order,
            Some(Published::In(keys)) => keys.iter().all(|k| k.order != key.order),
            Some(Published::Range(min, max)) => key.order < min.order || key.order > max.order,
            None => false,
        }
    }

    /// `published` for values of `ty`: a scan whose column the join's key is a cast of that cannot
    /// fail compares the column with the keys cast to its type (`FinalizeFilters`). A key that
    /// does not fit leaves no filter, or the range for an IN list.
    fn published_for(&self, ty: &LogicalType) -> Option<Published> {
        let published = self.published.get()?.as_ref()?;
        if *ty == self.ty {
            return Some(published.clone());
        }
        let mut converted = self.converted.lock();
        if let Some((_, result)) = converted.iter().find(|(t, _)| t == ty) {
            return result.clone();
        }
        let cast = |key: &Key| -> Option<Key> {
            let value = BoundExpr::constant(key.value.clone()).cast_to(ty, true);
            let value = crate::execution::expression_executor::evaluate_scalar(&value).ok()?;
            if value.is_null() {
                return None;
            }
            keys_of(&Vector::constant(&value), 1).pop().flatten()
        };
        let result = match published {
            Published::Single(key) => cast(key).map(Published::Single),
            Published::Range(min, max) => cast(min).zip(cast(max)).map(|(min, max)| Published::Range(min, max)),
            Published::In(keys) => match keys.iter().map(cast).collect::<Option<Vec<_>>>() {
                Some(keys) => Some(Published::In(keys)),
                None => keys
                    .first()
                    .and_then(cast)
                    .zip(keys.last().and_then(cast))
                    .map(|(min, max)| Published::Range(min, max)),
            },
        };
        converted.push((ty.clone(), result.clone()));
        result
    }

    /// `PhysicalTableScan::GetFilterInfo` of what the filter gives the scan through `input`, an
    /// expression of its column. `keep_null`: a NULL of `input` is a value its cast failed on.
    pub fn describe(&self, input: &BoundExpr, keep_null: bool) -> Option<String> {
        if self.off.load(Ordering::Relaxed) {
            return None;
        }
        let column = column_name(input);
        let name = &input.to_string();
        let literal = |key: &Key| BoundExpr::constant(key.value.clone()).to_string();
        // `RetainRuntimeFilterNulls`
        let retain = |filter: String| {
            if self.null_safe || keep_null {
                format!("({name} IS NULL OR {filter})")
            } else {
                filter
            }
        };
        let runtime = self.runtime.get().copied().flatten().map(|runtime| {
            let kind = match runtime {
                RuntimeFilter::Bloom => "BF",
                RuntimeFilter::PrefixRange => "PRF",
            };
            format!("optional: {column} IN {kind}({})", self.shape.key_name)
        });
        let published = match &self.published_for(&input.return_type)? {
            Published::Single(v) => {
                let op = if self.null_safe { "IS NOT DISTINCT FROM" } else { "=" };
                retain(format!("{name} {op} {}", literal(v)))
            }
            Published::In(values) => {
                let list: Vec<String> = values.iter().map(literal).collect();
                format!("optional: {}", retain(format!("{name} IN ({})", list.join(", "))))
            }
            // a prefix-range filter takes the place of the range
            Published::Range(..)
                if runtime.is_some() && self.runtime.get().copied().flatten() == Some(RuntimeFilter::PrefixRange) =>
            {
                return runtime;
            }
            Published::Range(min, max) => format!(
                "(optional: {} AND optional: {})",
                retain(format!("{name} >= {}", literal(min))),
                retain(format!("{name} <= {}", literal(max)))
            ),
        };
        // `TableFilterSet::PushFilter`: the runtime filter comes after, ANDed
        Some(match runtime {
            Some(runtime) => format!("({published} AND {runtime})"),
            None => published,
        })
    }

    /// The rows of `count` of `values` that can match a build key, or `None` if all of them can.
    pub fn select(&self, values: &Vector, count: usize, keep_null: bool) -> Option<Vec<u32>> {
        if self.off.load(Ordering::Relaxed) {
            return None;
        }
        let converted = self.published_for(values.logical_type());
        let published = converted.as_ref();
        // an IN list and a range are optional filters (`CreateOptionalFilterExpression`), which C++
        // only prunes row groups by: only one key drops rows, and then exactly
        let published = published.filter(|p| matches!(p, Published::Single(_)));
        // the Bloom filter where it is complete, and on each thread while it drops enough rows
        // (`BloomFilterSelect`)
        let keys = self
            .keys
            .get()
            .and_then(Option::as_ref)
            .filter(|_| published.is_none() && self.bloom.load(Ordering::Relaxed))
            .filter(|_| {
                selectivity(self.id, |stats| {
                    // a paused filter lets every row through, and only counts the vector
                    let active = stats.is_active();
                    if !active {
                        stats.update(0, 0);
                    }
                    active
                })
            });
        let null_passes = self.null_safe || keep_null;
        // the prefix-range filter of strings: a row passes if a key has its first four bytes
        if published.is_none()
            && keys.is_none()
            && values.logical_type().id() == LogicalTypeId::Varchar
            && self.bloom.load(Ordering::Relaxed)
            && let Some(Some((min, bits))) = self.prefixes.get()
        {
            let mut kept = Vec::with_capacity(count);
            let unified = values.to_unified(count);
            for row in 0..count {
                let pass = if !unified.is_valid(row) {
                    null_passes
                } else {
                    let prefix = string_prefix(unified.str_at(row));
                    prefix >= *min && {
                        let at = u64::from(prefix - min);
                        bits.get((at / 64) as usize)
                            .is_some_and(|word| word & (1 << (at % 64)) != 0)
                    }
                };
                if pass {
                    kept.push(row as u32);
                }
            }
            return Some(kept);
        }
        if published.is_none() && keys.is_none() {
            return None;
        }
        let mut kept = Vec::with_capacity(count + 64); // room for the rows `push_rows` writes past the last
        // the keys' filter alone over a flat vector without NULLs: the values read where they are
        if let (None, Some(keys)) = (published, keys)
            && supported(values.logical_type())
        {
            let unified = values.to_unified(count);
            if matches!(unified.sel, SelectionVector::Identity) && unified.validity.all_valid() {
                if values.logical_type().id() == LogicalTypeId::BigInt {
                    keys.select_flat(&unified.data::<i64>()[..count], &mut kept);
                } else {
                    keys.select_flat(&unified.data::<i32>()[..count], &mut kept);
                }
                selectivity(self.id, |stats| stats.update(kept.len(), count));
                return Some(kept);
            }
        }
        if supported(values.logical_type()) {
            let unified = values.to_unified(count);
            // one key, or the filter of the keys: of those published, only one key is left here
            macro_rules! select {
                ($t:ty) => {
                    match (published, keys) {
                        (Some(Published::Single(key)), _) => {
                            let key = key.int.unwrap_or_default();
                            select_blocks::<$t>(&unified, count, null_passes, &mut kept, |block| {
                                mask_of(&block.map(|value| i64::from(value) == key))
                            })
                        }
                        (_, Some(keys)) => select_blocks::<$t>(&unified, count, null_passes, &mut kept, |block| {
                            keys.mask(block)
                        }),
                        _ => return None,
                    }
                };
            }
            if values.logical_type().id() == LogicalTypeId::BigInt {
                select!(i64)
            } else {
                select!(i32)
            }
        } else {
            let published = published?;
            for (row, key) in keys_of(values, count).into_iter().enumerate() {
                let pass = match key {
                    None => null_passes,
                    Some(key) => match published {
                        Published::Single(single) => key.order == single.order,
                        Published::In(keys) => keys.binary_search_by(|k| k.order.cmp(&key.order)).is_ok(),
                        Published::Range(min, max) => key.order >= min.order && key.order <= max.order,
                    },
                };
                if pass {
                    kept.push(row as u32);
                }
            }
        }
        if keys.is_some() {
            selectivity(self.id, |stats| stats.update(kept.len(), count));
        }
        Some(kept)
    }
}

/// `SelectivityOptionalFilterState::SelectivityStats`: how many rows a filter let through on one
/// thread, which pauses it while it lets most of them through, for longer each time.
#[derive(Debug, Default)]
struct SelectivityStats {
    accepted: usize,
    processed: usize,
    vectors: u32,
    paused: bool,
    pause_multiplier: u32,
}

impl SelectivityStats {
    fn is_active(&self) -> bool {
        !self.paused
    }

    /// `Update`, after a vector: `processed` rows of which `accepted` passed, both 0 while paused.
    fn update(&mut self, accepted: usize, processed: usize) {
        self.vectors += 1;
        self.accepted += accepted;
        self.processed += processed;
        if self.vectors == self.pause_multiplier.max(1) * VECTOR_PAUSE {
            (self.vectors, self.accepted, self.processed) = (0, 0, 0);
            self.paused = false;
        } else if !self.paused && self.vectors >= VECTORS_TO_CHECK {
            let selectivity = if self.processed == 0 {
                0.0
            } else {
                self.accepted as f64 / self.processed as f64
            };
            if selectivity >= SELECTIVITY_THRESHOLD {
                self.paused = true;
                self.pause_multiplier += 1;
            } else {
                self.pause_multiplier = 0;
            }
        }
    }
}

thread_local! {
    /// The selectivity of the Bloom filters this thread ran, by filter: C++ keeps it in the state of
    /// each thread's scan (`BloomFilterLocalState`)
    static SELECTIVITY: std::cell::RefCell<Vec<(u64, SelectivityStats)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Calls `f` with this thread's selectivity of filter `id`.
fn selectivity<T>(id: u64, f: impl FnOnce(&mut SelectivityStats) -> T) -> T {
    SELECTIVITY.with(|all| {
        let mut all = all.borrow_mut();
        let at = match all.iter().position(|(other, _)| *other == id) {
            Some(at) => at,
            None => {
                // the filters of statements that ran before are done with
                if all.len() >= 64 {
                    all.remove(0);
                }
                all.push((id, SelectivityStats::default()));
                all.len() - 1
            }
        };
        f(&mut all[at].1)
    })
}

thread_local! {
    /// The `Dynamic Filters` of the table scans of the statement that runs, by their order in the
    /// plan, for EXPLAIN ANALYZE, which shows a plan of its own.
    static RECORDED: std::cell::RefCell<Option<Vec<Option<String>>>> = const { std::cell::RefCell::new(None) };
}

/// Makes the next statement that runs keep what its table scans were given.
pub fn start_recording() {
    RECORDED.with(|r| *r.borrow_mut() = Some(Vec::new()));
}

/// What the statement since [`start_recording`] gave its table scans.
pub fn take_recorded() -> Vec<Option<String>> {
    RECORDED.with(|r| r.borrow_mut().take()).unwrap_or_default()
}

/// Keeps what the table scans of `op` were given, once, if [`start_recording`] asked for it.
pub fn record(op: &dyn crate::execution::physical::PhysicalOperator) {
    fn collect(op: &dyn crate::execution::physical::PhysicalOperator, list: &mut Vec<Option<String>>) {
        if matches!(op.name(), "TABLE_SCAN" | "READ_PARQUET") {
            list.push(op.dynamic_filters());
        }
        // what is inside a secure view is not shown, so neither are its scans
        if op.name() == "SECURE_VIEW" {
            return;
        }
        for child in op.children() {
            collect(child.as_ref(), list);
        }
    }
    RECORDED.with(|r| {
        if let Some(list) = r.borrow_mut().as_mut()
            && list.is_empty()
        {
            collect(op, list);
            // nothing to show still says the statement ran
            list.push(None);
        }
    });
}

thread_local! {
    /// The estimated rows of the probe side of each join, in pre-order, of the plan about to be
    /// planned: the estimates of the plan before its column bindings were resolved.
    static PROBE_ESTIMATES: std::cell::RefCell<Option<Vec<u64>>> = const { std::cell::RefCell::new(None) };
}

/// Keeps the estimates of the probe sides of the joins of `plan`, which has its column bindings
/// still, for the next [`push_join_filters`].
pub fn note_probe_estimates(plan: &LogicalOperator) {
    let estimates = crate::optimizer::join_order::probe_cardinalities(plan);
    PROBE_ESTIMATES.with(|e| *e.borrow_mut() = Some(estimates));
}

/// `JoinFilterPushdownOptimizer`: gives each hash join that drops the probe rows without a match a
/// filter for each equality on a column of a scan below its probe side, in that scan
/// (`JoinTypeIsSupported`). The range joins of C++ push min and max filters of their keys, which
/// pintail does not.
pub fn push_join_filters(op: &mut LogicalOperator) {
    let estimates = PROBE_ESTIMATES.with(|e| e.borrow_mut().take());
    if !ENABLED.with(std::cell::Cell::get) {
        return;
    }
    let shape = Shape::of(op, &mut 0);
    push_join_filters_with(op, &shape, estimates.as_deref(), &mut 0);
}

/// What [`push_into`] asks of an operator, found once for all the filters that come by. None of it changes as the
/// scans get their filters, and it holds for a copy of the plan too.
struct Shape {
    /// the operator's number in the plan
    id: usize,
    volatile: OnceCell<bool>,
    skippable: OnceCell<bool>,
    left_columns: OnceCell<usize>,
    equal: OnceCell<HashMap<usize, Vec<(usize, usize)>>>,
    children: Vec<Shape>,
}

impl Shape {
    fn of(op: &LogicalOperator, next: &mut usize) -> Self {
        let id = *next;
        *next += 1;
        Self {
            id,
            volatile: OnceCell::new(),
            skippable: OnceCell::new(),
            left_columns: OnceCell::new(),
            equal: OnceCell::new(),
            children: op.children.iter().map(|child| Self::of(child, next)).collect(),
        }
    }

    /// `OperatorHasVolatileExpressions`.
    fn is_volatile(&self, op: &mut LogicalOperator) -> bool {
        *self
            .volatile
            .get_or_init(|| op.expressions_mut().iter().any(|e| e.is_volatile()))
    }

    /// How many columns the first child has.
    fn left_columns(&self, op: &LogicalOperator) -> usize {
        *self
            .left_columns
            .get_or_init(|| op.children.first().map_or(0, |c| c.types().len()))
    }

    /// For the output columns of a join, those its equalities make equal to them: the child and the column of it.
    fn equal(&self, op: &LogicalOperator, left_columns: usize) -> &HashMap<usize, Vec<(usize, usize)>> {
        self.equal.get_or_init(|| {
            let mut equal: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
            if let LogicalOperatorKind::Join { conditions, .. } = &op.kind {
                for condition in conditions {
                    if condition.comparison == pintaildb_parser::ast::ComparisonOp::Equal
                        && condition.left.return_type == condition.right.return_type
                        && let (BoundExprKind::Reference(l), BoundExprKind::Reference(r)) =
                            (&condition.left.kind, &condition.right.kind)
                    {
                        equal.entry(*l).or_default().push((1, *r));
                        equal.entry(left_columns + *r).or_default().push((0, *l));
                    }
                }
            }
            equal
        })
    }
}

/// One filter on its way into the scans.
struct Push<'a> {
    filter: &'a Pushed<'a>,
    /// The columns of the operators, by their number, that the filter has been to, with the casts it came through and
    /// whether it went anywhere from there. The columns that joins make equal lead to the same ones again and again:
    /// without this, twice as often with each join of a chain on one key.
    seen: Seen,
}

type Seen = HashMap<(usize, usize), Vec<(Vec<(LogicalType, bool)>, bool)>>;

/// The filter of a build key of a join, for all its conditions on that key.
struct Given {
    /// the key's column and whether NULLs match, or `None` for a computed key, whose filter is for one condition
    key: Option<(usize, bool)>,
    filter: std::sync::Arc<JoinFilter>,
    seen: Seen,
    /// whether a condition has it
    set: bool,
}

impl<'a> Push<'a> {
    fn new(filter: &'a Pushed<'a>) -> Self {
        Self {
            filter,
            seen: HashMap::new(),
        }
    }
}

fn push_join_filters_with(op: &mut LogicalOperator, shape: &Shape, estimates: Option<&[u64]>, next: &mut usize) {
    let noted = if matches!(op.kind, LogicalOperatorKind::Join { .. }) {
        *next += 1;
        estimates.and_then(|e| e.get(*next - 1).copied())
    } else {
        None
    };
    // the recursive part runs again for each round: only the anchor (`VisitOperator`)
    for (child, shape) in op.children.iter_mut().zip(&shape.children) {
        push_join_filters_with(child, shape, estimates, next);
    }
    if let LogicalOperatorKind::TopN { .. } = op.kind {
        push_top_n_filter(op, shape);
        return;
    }
    let LogicalOperatorKind::Join {
        // a RIGHT_ANTI join gives its build rows without a match, so a probe row that matches no build key changes
        // nothing, as for RIGHT_SEMI (C++ leaves both anti joins out)
        join_type: JoinType::Inner | JoinType::Semi | JoinType::RightSemi | JoinType::RightAnti | JoinType::Right,
        conditions,
        ..
    } = &mut op.kind
    else {
        return;
    };
    // `CanGenerateJoinFilters`
    if conditions.iter().any(|c| c.left.is_volatile()) {
        return;
    }
    let equalities = conditions.iter().filter(|c| c.is_equality()).count();
    let probe_estimate = noted.unwrap_or_else(|| crate::optimizer::join_order::estimated_cardinality(&op.children[0]));
    let build_filtered = is_filtering(&op.children[1]);
    // `CreateDynamicMinMaxFilters` of an inequality: the bound of the build keys on the column of the probe side
    for condition in conditions.iter_mut() {
        use pintaildb_parser::ast::ComparisonOp as C;
        let lower = match condition.comparison {
            C::GreaterThan | C::GreaterThanOrEqual => true,
            C::LessThan | C::LessThanOrEqual => false,
            _ => continue,
        };
        if condition.bound.is_some() || condition.left.return_type != condition.right.return_type {
            continue;
        }
        let Some((column, casts)) = peel_casts(&condition.left) else {
            continue;
        };
        let filter = std::sync::Arc::new(TopNFilter::join_bound(condition.left.return_type.clone(), lower));
        let ok = std::cell::Cell::new(true);
        let mut probe = op.children[0].clone();
        if push_into(
            &mut probe,
            &shape.children[0],
            column,
            &casts,
            &mut Push::new(&Pushed::TopN(&filter, &ok)),
        ) && ok.get()
        {
            op.children[0] = probe;
            condition.bound = Some(filter);
        }
    }
    let mut given: Vec<Given> = Vec::new();
    for condition in conditions.iter_mut() {
        let Some((column, casts)) = peel_casts(&condition.left) else {
            continue;
        };
        if condition.filter.is_some()
            || !condition.is_equality()
            || !filterable(&condition.left.return_type)
            || condition.left.return_type != condition.right.return_type
        {
            continue;
        }
        // the conditions that compare one build key with several columns share its filter, which holds the same keys
        // for each of them: a chain on one key has an equality with every table before
        let key = match condition.right.kind {
            BoundExprKind::Reference(key) => Some((key, condition.null_safe())),
            _ => None,
        };
        let known = given.iter().position(|other| key.is_some() && other.key == key);
        let at = known.unwrap_or_else(|| {
            let filter = std::sync::Arc::new(JoinFilter::new(
                condition.null_safe(),
                condition.left.return_type.clone(),
                JoinShape {
                    equalities,
                    probe_estimate,
                    build_filtered,
                    key_name: condition.right.to_string(),
                },
            ));
            given.push(Given {
                key,
                filter,
                seen: Seen::new(),
                set: false,
            });
            given.len() - 1
        });
        let given = &mut given[at];
        let pushed = Pushed::Join(&given.filter);
        let mut push = Push {
            filter: &pushed,
            seen: std::mem::take(&mut given.seen),
        };
        let went = push_into(&mut op.children[0], &shape.children[0], column, &casts, &mut push);
        given.seen = push.seen;
        // one condition fills it
        if went && !given.set {
            given.set = true;
            condition.filter = Some(given.filter.clone());
        }
    }
}

/// `TopN::PushdownDynamicFilters`: a Top-N on a column of numbers or strings gives the scans its values come from
/// a filter of its boundary, where each of them can rebuild the sort key on its column.
fn push_top_n_filter(op: &mut LogicalOperator, shape: &Shape) {
    let LogicalOperatorKind::TopN { orders, dynamic, .. } = &op.kind else {
        return;
    };
    if dynamic.is_some() {
        return;
    }
    let Some(first) = orders.first() else {
        return;
    };
    let BoundExprKind::Reference(column) = first.expr.kind else {
        return;
    };
    let ty = first.expr.return_type.clone();
    // `TypeIsNumeric` of its physical type, or VARCHAR
    use pintaildb_common::types::PhysicalType as P;
    let numeric = matches!(
        ty.physical_type(),
        P::Int8
            | P::Int16
            | P::Int32
            | P::Int64
            | P::Int128
            | P::UInt8
            | P::UInt16
            | P::UInt32
            | P::UInt64
            | P::UInt128
            | P::Float
            | P::Double
    );
    if !(numeric || ty.id() == LogicalTypeId::Varchar) {
        return;
    }
    let filter = std::sync::Arc::new(TopNFilter::new(
        ty,
        first.modifiers.order == OrderType::Ascending,
        orders.len() == 1,
        first.modifiers.nulls == NullOrder::NullsFirst,
    ));
    // all scans or none
    let ok = std::cell::Cell::new(true);
    let mut child = op.children[0].clone();
    if !push_into(
        &mut child,
        &shape.children[0],
        column,
        &[],
        &mut Push::new(&Pushed::TopN(&filter, &ok)),
    ) || !ok.get()
    {
        return;
    }
    op.children[0] = child;
    if let LogicalOperatorKind::TopN { dynamic, .. } = &mut op.kind {
        *dynamic = Some(filter);
    }
}

/// `JoinFilterPushdownOptimizer::IsFiltering`.
fn is_filtering(op: &LogicalOperator) -> bool {
    use LogicalOperatorKind as K;
    match &op.kind {
        K::Get { filters, .. } => !filters.is_empty(),
        K::Filter { .. } | K::TopN { .. } => true,
        _ => op.children.iter().any(is_filtering),
    }
}

/// `CanSkipSubtree`: what an empty build side lets the join skip.
fn can_skip(op: &mut LogicalOperator, shape: &Shape) -> bool {
    use LogicalOperatorKind as K;
    if let Some(known) = shape.skippable.get() {
        return *known;
    }
    let own = !matches!(
        op.kind,
        K::Insert { .. }
            | K::Update { .. }
            | K::Delete { .. }
            | K::MergeInto { .. }
            | K::CopyToFile { .. }
            | K::CopyToParquet { .. }
            | K::UserCopyTo { .. }
            | K::CteRef { .. }
            | K::RecursiveCte { .. }
    ) && !shape.is_volatile(op);
    let skippable = own
        && op
            .children
            .iter_mut()
            .zip(&shape.children)
            .all(|(child, shape)| can_skip(child, shape));
    *shape.skippable.get_or_init(|| skippable)
}

/// `CreateRuntimeFilterInputExpression`: what a join filter on the scan's column at `position`, of type `ty`, reads
/// through `casts`, and whether a row whose cast fails stays for the query's own cast to fail on. None where the
/// casts do not lead to the filter's type.
fn filter_input(
    position: usize,
    ty: &LogicalType,
    name: &str,
    casts: &[(LogicalType, bool)],
    filter: &JoinFilter,
) -> Option<(BoundExpr, bool)> {
    if casts.last().map_or(ty, |(ty, _)| ty) != &filter.ty {
        return None;
    }
    // a cast that can fail is a TRY_CAST, and where the query's own cast would have failed the row
    // stays for it (`preserves_cast_errors`)
    let column_ref = BoundExpr::new(BoundExprKind::Reference(position), ty.clone()).with_alias(name.to_string());
    let mut input = column_ref.clone();
    let (mut reconstruct, mut keep_null) = (false, false);
    let mut source = ty.clone();
    for (target, try_cast) in casts {
        let can_fail = cast_can_fail(&source, target);
        if source != *target {
            input = input.cast_to(target, *try_cast || can_fail);
        }
        reconstruct |= can_fail;
        keep_null |= !try_cast && can_fail;
        source = target.clone();
    }
    // `RequiresRuntimeFilterExpressionReconstruction`: without a cast that can fail the column itself is
    // compared, with the keys cast to its type
    let input = if reconstruct || filter.null_safe {
        input
    } else {
        column_ref
    };
    Some((input, keep_null))
}

/// `FindFilterTargets`: puts `filter` on output column `column` of `op` into the scans its values
/// come from, where the way there keeps them as they are and drops no row that a row of the scan
/// would make. Gives whether it went anywhere.
fn push_into(
    op: &mut LogicalOperator,
    shape: &Shape,
    column: usize,
    casts: &[(LogicalType, bool)],
    push: &mut Push<'_>,
) -> bool {
    let place = (shape.id, column);
    if let Some(visits) = push.seen.get(&place)
        && let Some((_, went)) = visits.iter().find(|(through, _)| through == casts)
    {
        return *went;
    }
    let went = push_into_new(op, shape, column, casts, push);
    push.seen.entry(place).or_default().push((casts.to_vec(), went));
    went
}

/// [`push_into`] where the filter has not been yet.
fn push_into_new(
    op: &mut LogicalOperator,
    shape: &Shape,
    column: usize,
    casts: &[(LogicalType, bool)],
    push: &mut Push<'_>,
) -> bool {
    use LogicalOperatorKind as K;
    if shape.is_volatile(op) {
        return false;
    }
    let filter = push.filter;
    match &mut op.kind {
        // `FindScanFilterTargets`
        K::Get {
            table,
            column_ids,
            filters,
            projection,
            index_rows: None,
            sample: None,
            ..
        } => {
            let position = match projection {
                Some(projection) => match projection.get(column) {
                    Some(position) => *position,
                    None => return false,
                },
                None => column,
            };
            let Some(column_id) = column_ids.get(position) else {
                return false;
            };
            // the row id, which the scan's vectors know without reading anything
            let row_id = (*column_id == crate::planner::logical::COLUMN_IDENTIFIER_ROW_ID)
                .then(|| (LogicalType::BIGINT, "rowid".to_string()));
            let Some((ty, name)) =
                row_id.or_else(|| table.columns.get(*column_id).map(|d| (d.ty.clone(), d.name.clone())))
            else {
                return false;
            };
            let Some(pushed) = filter.on_column(position, &ty, &name, casts) else {
                return false;
            };
            if let Pushed::Join(filter) = filter {
                if table.row_count() >= MIN_BLOOM_TABLE_ROWS {
                    filter.bloom.store(true, Ordering::Relaxed);
                }
                filter
                    .scan_estimate
                    .fetch_max(table.row_count() as u64, Ordering::Relaxed);
            }
            if !filters.iter().any(|f| filter.same(f, &pushed)) {
                filters.push(pushed);
            }
            true
        }
        // `FindScanFilterTargets` of a `read_parquet` scan: a column of the files, before the fields pushed into it
        K::ParquetScan { scan, .. } => {
            let position = match &scan.output {
                Some(output) => match output.get(column) {
                    Some(position) => *position,
                    None => return false,
                },
                None => column,
            };
            // a column of the files, or a hive partition, whose files the filter can rule out before they are opened
            // or the row numbers, by which the row groups outside the rows a semi join keeps are skipped
            let row_number = LogicalType::BIGINT;
            let (ty, name) = match (scan.types.get(position), scan.names.get(position)) {
                (Some(ty), Some(name)) => (ty, name.as_str()),
                _ => match scan.hive_column(position) {
                    Some((name, ty)) => (ty, name),
                    None if scan.is_file_row_number(position) => (&row_number, "file_row_number"),
                    None => return false,
                },
            };
            let Some(pushed) = filter.on_column(position, ty, name, casts) else {
                return false;
            };
            if !scan.filters.iter().any(|f| filter.same(f, &pushed)) {
                std::sync::Arc::make_mut(scan).filters.push(pushed);
            }
            true
        }
        // a SECURE VIEW takes a join filter as it takes a pushed WHERE filter: it cannot fail
        K::Filter { .. } | K::Order { .. } | K::Distinct { on: false, .. } | K::SecureView { .. } => {
            push_into(&mut op.children[0], &shape.children[0], column, casts, push)
        }
        K::ColumnSelect { keep } => {
            let Some(kept) = keep.get(column).copied() else {
                return false;
            };
            match op.children[0]
                .column_bindings()
                .iter()
                .position(|binding| *binding == kept)
            {
                Some(child_column) => push_into(&mut op.children[0], &shape.children[0], child_column, casts, push),
                None => false,
            }
        }
        // `PushdownProjectionColumns`: through integer casts too
        K::Projection { expressions, .. } => match expressions.get(column).and_then(peel_casts) {
            Some((child_column, mut inner)) => {
                inner.extend_from_slice(casts);
                push_into(&mut op.children[0], &shape.children[0], child_column, &inner, push)
            }
            None => false,
        },
        // `PushdownAggregateColumns`: a group of every grouping set
        K::Aggregate {
            groups, grouping_sets, ..
        } => {
            if !grouping_sets.iter().all(|set| set.contains(&column)) {
                return false;
            }
            match groups.get(column).and_then(peel_casts) {
                Some((child_column, mut inner)) => {
                    inner.extend_from_slice(casts);
                    push_into(&mut op.children[0], &shape.children[0], child_column, &inner, push)
                }
                None => false,
            }
        }
        // `FindWindowFilterTargets`: a column all windows partition by
        K::Window { .. } => {
            let left_columns = shape.left_columns(op);
            let K::Window { windows, .. } = &op.kind else {
                return false;
            };
            let shared = column < left_columns
                && windows.iter().all(|window| {
                    window
                        .partitions
                        .iter()
                        .any(|p| matches!(p.kind, BoundExprKind::Reference(c) if c == column))
                });
            shared && push_into(&mut op.children[0], &shape.children[0], column, casts, push)
        }
        // `FindSetOperationFilterTargets`: EXCEPT keeps the rows of its first child
        K::Union { .. } | K::ExceptIntersect { except: false, .. } => {
            let mut any = false;
            for (child, shape) in op.children.iter_mut().zip(&shape.children) {
                any |= push_into(child, shape, column, casts, push);
            }
            any
        }
        K::ExceptIntersect { except: true, .. } => {
            push_into(&mut op.children[0], &shape.children[0], column, casts, push)
        }
        // the columns of its input, not those it unnests
        K::Unnest { .. } => {
            column < shape.left_columns(op) && push_into(&mut op.children[0], &shape.children[0], column, casts, push)
        }
        K::MaterializedCte { .. } => {
            can_skip(&mut op.children[0], &shape.children[0])
                && push_into(&mut op.children[1], &shape.children[1], column, casts, push)
        }
        // `FindJoinFilterTargets`: an INNER join takes the filter on either side, and to the columns
        // its equalities make equal; a filtered build side makes the probe side's rows go
        K::CrossProduct
        | K::Join {
            join_type: JoinType::Inner,
            ..
        } => {
            let left_columns = shape.left_columns(op);
            let own = if column < left_columns {
                (0, column)
            } else {
                (1, column - left_columns)
            };
            let equal = shape.equal(op, left_columns).get(&column);
            let left_skippable = can_skip(&mut op.children[0], &shape.children[0]);
            let mut any = false;
            for &(side, at) in std::iter::once(&own).chain(equal.into_iter().flatten()) {
                if side == 1 && !left_skippable {
                    continue;
                }
                any |= push_into(&mut op.children[side], &shape.children[side], at, casts, push);
            }
            any
        }
        // `FilterTargetPreservesLeftInput`
        K::Join {
            join_type: JoinType::Left | JoinType::Semi | JoinType::Anti | JoinType::Single,
            ..
        }
        | K::MarkJoin { .. } => {
            column < shape.left_columns(op) && push_into(&mut op.children[0], &shape.children[0], column, casts, push)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bigints(values: &[i64]) -> Vector {
        let mut vector = Vector::new(LogicalType::BIGINT, values.len().max(1));
        vector.data_mut::<i64>()[..values.len()].copy_from_slice(values);
        vector
    }

    /// The extremes of flat keys found in one pass are those [`extreme_rows`] finds, at rows that hold them.
    #[test]
    fn flat_extremes_are_those_of_extreme_rows() {
        let spread: Vec<i64> = (0..5000).map(|i| (i * 7919) % 1013 - 500).collect();
        let sorted: Vec<i64> = (0..5000).collect();
        for keys in [vec![5], vec![3, -7, 9, 9, -7, 0], spread, sorted] {
            let vector = bigints(&keys);
            let flat = flat_extremes(&vector, keys.len()).expect("flat keys without NULLs");
            let (low, high) = extreme_rows(&vector, keys.len(), 1).expect("keys");
            assert_eq!((flat.min, flat.max), (keys[low], keys[high]));
            assert_eq!((keys[flat.low], keys[flat.high]), (flat.min, flat.max));
        }
    }

    /// The extremes of strings are the first rows of those their sort keys give, on one thread and on several: inlined
    /// strings and longer ones, an empty one, bytes of 0 and 1, one a prefix of another, ties, and NULLs.
    #[test]
    fn extremes_of_strings_are_those_of_their_sort_keys() {
        let n = 3 * PARALLEL_KEYS + 11;
        let spread = |row: usize| (row * 7919) % n;
        let long: Vec<String> = (0..n)
            .map(|row| format!("a longer key #{:09}", spread(row) / 2))
            .collect();
        let short: Vec<String> = (0..n).map(|row| format!("{}", spread(row) / 3)).collect();
        let odd = ["b", "a\u{1}", "a", "a\0", "zz\0", "zz", "é", "a", "é"];
        let odd_with_empty: Vec<&str> = odd.iter().copied().chain(["", "b", ""]).collect();
        let lists: Vec<Vec<&str>> = vec![
            long.iter().map(String::as_str).collect(),
            short.iter().map(String::as_str).collect(),
            odd.to_vec(),
            odd_with_empty,
            vec!["x"],
        ];
        for strings in lists {
            for nulls in [false, true] {
                let count = strings.len();
                let mut vector = Vector::new(LogicalType::VARCHAR, count);
                for (row, text) in strings.iter().enumerate() {
                    vector.set_str(row, text.as_bytes());
                }
                if nulls {
                    for row in (0..count).step_by(5) {
                        vector.set_null(row, true);
                    }
                }
                let orders = create_sort_keys(&[(&vector, ASCENDING)], count).expect("sort keys");
                let valid = || (0..count).filter(|row| !nulls || row % 5 != 0);
                let low = valid().min_by(|&a, &b| orders[a].cmp(&orders[b]));
                let high = valid().rev().max_by(|&a, &b| orders[a].cmp(&orders[b]));
                for threads in [1, 4] {
                    assert_eq!(extreme_rows(&vector, count, threads), low.zip(high));
                }
            }
        }
        let empty = Vector::new(LogicalType::VARCHAR, 1);
        assert_eq!(extreme_rows(&empty, 0, 4), None);
    }

    /// The rows a block at a time are those a value at a time, for the filter of `keys`.
    fn check(keys: &[i64], values: &[i64], exact: bool) {
        let filter = Keys::new(&bigints(keys), keys.len(), false);
        assert_eq!(filter.exact.is_some(), exact);
        let mut kept = Vec::new();
        filter.select_flat(values, &mut kept);
        let expected: Vec<u32> = (0..values.len() as u32)
            .filter(|&row| filter.may_contain(values[row as usize]))
            .collect();
        assert_eq!(kept, expected);
        // the copy for each x86-64 level the processor has, not only the highest, which `select_flat` runs; and
        // `select_blocks` with the filter as its test
        let vector = bigints(values);
        let unified = vector.to_unified(values.len());
        for level in [simd::Level::Any, simd::Level::V3, simd::Level::V4] {
            let mut at_level = Vec::new();
            simd::dispatch_at(level, || filter.select_flat_in(values, &mut at_level));
            assert_eq!(at_level, expected, "select_flat at {level:?}");
            let mut blocks = Vec::new();
            simd::dispatch_at(level, || {
                select_blocks_in::<i64>(&unified, values.len(), false, &mut blocks, |block| filter.mask(block))
            });
            assert_eq!(blocks, expected, "select_blocks at {level:?}");
        }
        // every key passes, and with a bit per value nothing else does
        for (row, value) in values.iter().enumerate() {
            let passed = kept.binary_search(&(row as u32)).is_ok();
            assert!(passed || !keys.contains(value));
            assert!(!exact || passed == keys.contains(value));
        }
    }

    /// On several threads, the extremes and the bits of a filter are those of one pass: of a bit per value, of a
    /// Bloom filter, with ties at the extremes, of BIGINT and INTEGER keys, with NULLs and without (one of them on the
    /// first row of the smallest key, and on the last row of a part).
    #[test]
    fn keys_on_threads_are_those_of_one_pass() {
        let n = 5 * PARALLEL_KEYS + 123;
        let dense: Vec<i64> = (0..n as i64).map(|i| (i * 7919) % n as i64 + 1000).collect();
        let spread: Vec<i64> = (0..n as i64)
            .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64) >> 8)
            .collect();
        let mut ties = vec![5i64; n];
        for (row, value) in [(3, 1), (n - 10, 1), (PARALLEL_KEYS + 2, 9), (n - 1, 9)] {
            ties[row] = value;
        }
        let mut integers = Vector::new(LogicalType::INTEGER, n);
        for (slot, &value) in integers.data_mut::<i32>().iter_mut().zip(&ties) {
            *slot = value as i32;
        }
        let vectors = [bigints(&dense), bigints(&spread), bigints(&ties), integers];
        let with_nulls = vectors.clone().map(|mut vector| {
            for row in (0..n).step_by(13).chain([3, PARALLEL_KEYS - 1, n - 1]) {
                vector.set_null(row, true);
            }
            vector
        });
        for vector in vectors.into_iter().chain(with_nulls) {
            let unified = vector.to_unified(n);
            let flat = FlatKeys::of(&unified, vector.logical_type(), n).expect("flat");
            let parallel = ParallelKeys::new(flat, 4).expect("enough keys");
            let extremes = parallel.extremes;
            assert_eq!(Some((extremes.low, extremes.high)), extreme_rows(&vector, n, 1));
            for prefix_range in [false, true] {
                let one = Keys::new(&vector, n, prefix_range);
                let many = Keys::build(&vector, n, prefix_range, Some(parallel), None);
                assert_eq!(
                    (one.min, one.max, one.shift, one.has_null),
                    (many.min, many.max, many.shift, many.has_null)
                );
                assert_eq!(one.exact, many.exact);
                assert_eq!(one.blocks, many.blocks);
            }
        }
        // the spread keys take a Bloom filter, the others a bit per value
        let unified = bigints(&spread).to_unified(n);
        let spread_keys = ParallelKeys::new(FlatKeys::of(&unified, &LogicalType::BIGINT, n).expect("flat"), 4);
        let bloom = Keys::build(&bigints(&spread), n, false, spread_keys, None);
        assert!(bloom.exact.is_none() && !bloom.blocks.is_empty());
    }

    /// The words set on several threads are those of one pass, whether each part, each thread or all threads at once
    /// have them (few words, about as many as the keys, many more), with NULLs and without, for a bit a key and for
    /// the three bits a key has in a word of a Bloom filter, of which another key may have set some.
    #[test]
    fn words_set_on_threads_are_those_of_one_pass() {
        let n = 5 * PARALLEL_KEYS + 123;
        let keys: Vec<i64> = (0..n as i64)
            .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64))
            .collect();
        let mut with_nulls = bigints(&keys);
        for row in (0..n).step_by(11) {
            with_nulls.set_null(row, true);
        }
        for vector in [bigints(&keys), with_nulls] {
            let unified = vector.to_unified(n);
            for words in [LOCAL_FILL_WORDS / 2, n / 3, 4 * n] {
                let threads = 4;
                // the per-part, per-thread and shared ways, in that order
                assert_eq!(
                    (
                        words <= LOCAL_FILL_WORDS,
                        words * threads <= THREAD_FILL_WORDS_PER_KEY * n
                    ),
                    match words {
                        w if w == LOCAL_FILL_WORDS / 2 => (true, true),
                        w if w == n / 3 => (false, true),
                        _ => (false, false),
                    }
                );
                let one_bit = |key: i64| {
                    let at = (key as u64) % (words as u64 * 64);
                    ((at / 64) as usize, 1u64 << (at % 64))
                };
                let three_bits = |key: i64| {
                    let h = hash(key);
                    ((h >> 32) as usize % words, block_bits(h))
                };
                let bits: [&(dyn Fn(i64) -> (usize, u64) + Sync); 2] = [&one_bit, &three_bits];
                for (bit, per_key) in bits.into_iter().zip([1, 3]) {
                    let flat = FlatKeys::of(&unified, &LogicalType::BIGINT, n).expect("flat");
                    let parallel = ParallelKeys::new(flat, threads).expect("enough keys");
                    let mut one = vec![0u64; words];
                    for (row, &key) in keys.iter().enumerate() {
                        if unified.is_valid(row) {
                            let (word, set) = bit(key);
                            one[word] |= set;
                        }
                    }
                    // not `assert_eq!`, which would print all the words
                    assert!(
                        parallel.fill(words, bit) == Some(one),
                        "{words} words, {per_key} bits a key"
                    );
                }
            }
        }
    }

    /// Rows tested 64 at a time are those tested alone, of a flat vector and of rows of one, with NULLs and without.
    #[test]
    fn rows_in_blocks_are_those_one_by_one() {
        for rows in [0usize, 1, 63, 64, 65, 200, 2048] {
            for (nulls, sliced) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut vector = bigints(&(0..rows as i64).map(|row| row * 37 % 101).collect::<Vec<_>>());
                if nulls {
                    (0..rows).step_by(7).for_each(|row| vector.set_null(row, true));
                }
                let mut count = rows;
                if sliced {
                    let picked: Vec<u32> = (0..rows as u32).rev().filter(|row| row % 3 != 0).collect();
                    count = picked.len();
                    vector.slice(&SelectionVector::from_vec(picked), count);
                }
                for null_passes in [false, true] {
                    let mut kept = Vec::new();
                    select_blocks::<i64>(&vector.to_unified(count), count, null_passes, &mut kept, |block| {
                        mask_of(&block.map(|value| value < 50))
                    });
                    let mut expected = Vec::new();
                    for_each_value(&vector, count, |row, value| {
                        if value.map_or(null_passes, |value| value < 50) {
                            expected.push(row as u32);
                        }
                    });
                    assert_eq!(kept, expected, "{rows} rows, nulls {nulls}, sliced {sliced}");
                }
            }
        }
    }

    #[test]
    fn rows_of_a_mask_are_those_of_its_bits() {
        let mut state = 1u64;
        let mut masks = vec![0, 1, 1 << 63, u64::MAX, u64::MAX - 1, u64::MAX >> 1];
        for _ in 0..1000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let other = state.rotate_left(29);
            masks.extend([
                state,
                state & other,
                state | other,
                state & other & state.rotate_left(11),
            ]);
        }
        for mask in masks {
            let pass: [bool; 64] = std::array::from_fn(|bit| mask >> bit & 1 == 1);
            assert_eq!(mask_of(&pass), mask);
            let mut rows = vec![7];
            push_rows(mask, 128, &mut rows);
            let expected: Vec<u32> = (0..64).filter(|&bit| pass[bit as usize]).map(|bit| 128 + bit).collect();
            assert_eq!((rows[0], &rows[1..]), (7, expected.as_slice()));
        }
    }

    #[test]
    fn blocks_select_what_values_do() {
        let edges = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX];
        let mut values: Vec<i64> = (-300..1000).collect();
        values.extend(edges);
        // few, some and all of a block pass; the last key is the last bit of a word, and the first of one
        check(&[5, 700], &values, true);
        check(&(0..64).collect::<Vec<_>>(), &values, true);
        check(&(0..65).collect::<Vec<_>>(), &values, true);
        check(&(-300..1000).step_by(3).collect::<Vec<_>>(), &values, true);
        check(&[i64::MAX - 1, i64::MAX], &values, true);
        check(&[i64::MIN, i64::MIN + 1], &values, true);
        // too far apart for a bit per value
        check(&[i64::MIN, 7, i64::MAX], &values, false);
        check(&[0, 7, 1 << 40], &values, false);
        check(&[3, 4], &[], true);
    }
}
