//! The distributed planner's pass (`docs/DISTRIBUTED.md` §4): places exchanges in a plan from a distribution
//! property. Each operator gives its rows in one place ([`Distribution::Single`]) or split over the partitions,
//! perhaps by the hash of some of its columns ([`Distribution::Split`]). An operator that needs its input some way
//! gets an exchange below it, an enforcer, only where the input isn't that way already: an aggregate over a join on
//! its groups, or a join of two inputs split on its keys, takes them as they are.
//!
//! - Filters, projections and column selections run where their input is, once for each partition.
//!   So does the MARK join that an IN list of constants becomes ([`in_list`]): each copy has the constants.
//! - An aggregate runs in two phases where its aggregates allow ([`two_phase`]): partial aggregates over a split of its
//!   input, then a shuffle by the groups and one final aggregate for each partition (or a gather and one final
//!   aggregate, without groups). Otherwise, when it groups by columns, one aggregate for each partition of a shuffle
//!   by them. Otherwise it runs in one place.
//! - A join runs either partitioned or broadcast ([`JoinStrategy`] chooses). Partitioned: a hash join with equality
//!   keys ([`join_keys`]) runs once for each partition of a shuffle of both sides by them. Broadcast: a join that keeps
//!   no unmatched rows of its right side ([`broadcastable`]), or a cross product, runs once for each partition of its
//!   left side, and every copy reads all of its right side, which a broadcast exchange copies to each. A join that can
//!   do neither runs in one place.
//! - A Top-N, and a LIMIT of a constant number of rows, over split rows runs in each partition, keeping as many rows as
//!   it gives and skips, and again over their gather. A LIMIT with only filters and projections between it and its
//!   scans reads them whole instead, which gives the first rows of the scan, as without exchanges.
//! - Every other operator runs in one place: its inputs are gathered.
//! - A scan of a table, of Parquet files or of a range is split ([`K::ScanSplit`]): each partition reads a share of
//!   its row groups or morsels, so the operators above it run once for each partition with no exchange below them.
//!   A scan with only filters and projections above it is read whole where its rows are needed in one place.
//!   Not a scan whose rows depend on others (one with a Top-N's or a join's filter), nor one in a plan that writes, as
//!   each copy of the scan would see the table as it is when that copy starts.
//!
//! The pass runs on a plan whose column bindings are resolved, as the physical planner gets it, so the keys of
//! exchanges are positions. Two things turn it on. The test mode of forced exchanges (`PINTAILDB_FORCE_EXCHANGE=N`, §9)
//! splits every operator it can into `N` partitions, and chooses how joins run at random by default
//! (`PINTAILDB_FORCE_JOIN`), so the corpus checks that both ways give the same rows. The cost model
//! ([`super::distribute_cost`], `PINTAILDB_COST_MODEL`) decides whether to distribute, and on how many partitions.

use super::common_subplan::max_table_index;
use crate::function::BuiltinFunctions;
use crate::function::aggregates::export_state;
use crate::function::binder::bind_aggregate_function;
use crate::function::extras::bind_function;
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{
    ExchangePartitioning, JoinAlgorithm, JoinCondition, LogicalOperator, LogicalOperatorKind as K,
};
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::types::LogicalType;
use pintaildb_parser::ast::{ComparisonOp, JoinType};
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

/// The environment variable that turns the mode on, with the number of partitions.
pub const FORCE_EXCHANGE_VARIABLE: &str = "PINTAILDB_FORCE_EXCHANGE";

thread_local! {
    /// what a test sets in place of the environment variable
    static OVERRIDE: Cell<Option<Option<usize>>> = const { Cell::new(None) };
}

/// How many partitions forced exchanges have, or `None` when the mode is off.
pub fn forced_partitions() -> Option<usize> {
    static FROM_ENVIRONMENT: OnceLock<Option<usize>> = OnceLock::new();
    OVERRIDE.with(Cell::get).unwrap_or_else(|| {
        *FROM_ENVIRONMENT.get_or_init(|| {
            std::env::var(FORCE_EXCHANGE_VARIABLE)
                .ok()
                .and_then(|n| n.trim().parse().ok())
                .filter(|&n| n > 0)
        })
    })
}

/// Runs `f` with the mode set to `partitions` on this thread, whatever the environment says.
pub fn with_forced_partitions<T>(partitions: Option<usize>, f: impl FnOnce() -> T) -> T {
    let before = OVERRIDE.with(|o| o.replace(Some(partitions)));
    let result = f();
    OVERRIDE.with(|o| o.set(before));
    result
}

/// The environment variable that chooses how joins run in the mode: [`JoinStrategy::parse`].
pub const FORCE_JOIN_VARIABLE: &str = "PINTAILDB_FORCE_JOIN";

/// What a broadcast join's right side may take, estimated, under [`JoinStrategy::Cap`] without a size: 100 MB, as
/// Trino's default (`docs/DISTRIBUTED.md` §4.3).
pub const BROADCAST_CAP_BYTES: u64 = 100 << 20;

/// How the pass runs a join that can run partitioned or broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinStrategy {
    /// partitioned where it can, else in one place: never broadcast
    Partitioned,
    /// broadcast wherever it can
    Broadcast,
    /// one or the other, at random for each join from this seed: both must give the same rows (§9)
    Random(u64),
    /// broadcast where the right side's estimated size is at most this many bytes, as a cluster plans
    Cap(u64),
}

impl JoinStrategy {
    /// `partitioned`, `broadcast`, `random` or `random:SEED`, `cap` or `cap:BYTES`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (name, value) = match text.split_once(':') {
            Some((name, value)) => (name, Some(value.trim().parse::<u64>().ok()?)),
            None => (text, None),
        };
        match (name, value) {
            ("partitioned", None) => Some(Self::Partitioned),
            ("broadcast", None) => Some(Self::Broadcast),
            ("random", seed) => Some(Self::Random(seed.unwrap_or(0))),
            ("cap", bytes) => Some(Self::Cap(bytes.unwrap_or(BROADCAST_CAP_BYTES))),
            _ => None,
        }
    }
}

thread_local! {
    /// what a test sets in place of [`FORCE_JOIN_VARIABLE`]
    static JOIN_OVERRIDE: Cell<Option<JoinStrategy>> = const { Cell::new(None) };
}

/// How joins run in the mode: what [`FORCE_JOIN_VARIABLE`] says, else at random from seed 0.
pub fn forced_join_strategy() -> JoinStrategy {
    static FROM_ENVIRONMENT: OnceLock<JoinStrategy> = OnceLock::new();
    JOIN_OVERRIDE.with(Cell::get).unwrap_or_else(|| {
        *FROM_ENVIRONMENT.get_or_init(|| {
            std::env::var(FORCE_JOIN_VARIABLE)
                .ok()
                .and_then(|text| JoinStrategy::parse(&text))
                .unwrap_or(JoinStrategy::Random(0))
        })
    })
}

/// Runs `f` with joins run as `strategy` on this thread, whatever the environment says.
pub fn with_forced_join_strategy<T>(strategy: JoinStrategy, f: impl FnOnce() -> T) -> T {
    let before = JOIN_OVERRIDE.with(|o| o.replace(Some(strategy)));
    let result = f();
    JOIN_OVERRIDE.with(|o| o.set(before));
    result
}

/// Whether a copy of `op`, a join, over a share of its left side and all of its right side gives that share's rows of
/// the join: a cross product, or a join that keeps no unmatched rows of its right side (so not RIGHT, FULL, nor the
/// right semi and anti joins), whose conditions tell no scan below about its keys (a join filter or a bound, which the
/// scan would read before every copy has set it).
pub fn broadcastable(op: &LogicalOperator) -> bool {
    match &op.kind {
        K::CrossProduct => true,
        K::Join {
            join_type, conditions, ..
        } => {
            matches!(
                join_type,
                JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti | JoinType::Mark | JoinType::Single
            ) && conditions.iter().all(|c| c.filter.is_none() && c.bound.is_none())
        }
        K::MarkJoin { conditions, .. } => conditions.iter().all(|c| c.filter.is_none() && c.bound.is_none()),
        _ => false,
    }
}

/// Whether `op` is a MARK join with a few constants, as an IN list becomes (`optimizer/in_clause_rewriter.rs`): a filter
/// in all but its form, which every copy of the plan around it can run with the constants of its own.
fn in_list(op: &LogicalOperator) -> bool {
    matches!(op.kind, K::MarkJoin { .. }) && broadcastable(op) && few_constants(&op.children[1])
}

/// Whether `op` gives constants, at most a vector of them: so few that each copy of a fragment holds them rather than
/// read them from an exchange.
fn few_constants(op: &LogicalOperator) -> bool {
    match &op.kind {
        K::ChunkGet { chunks, .. } => chunks.iter().map(|chunk| chunk.len()).sum::<usize>() <= STANDARD_VECTOR_SIZE,
        K::Projection { .. } | K::ColumnSelect { .. } => parallel(op) && op.children.iter().all(few_constants),
        _ => false,
    }
}

/// The estimated bytes of the rows of `op`: its estimated rows times the width of a row in vectors.
pub(crate) fn estimated_bytes(op: &LogicalOperator) -> u64 {
    let width: u64 = op
        .types()
        .iter()
        .map(|ty| ty.physical_type().size().max(1) as u64)
        .sum();
    let rows = op
        .estimate
        .unwrap_or_else(|| super::join_order::estimated_cardinality(op));
    rows.saturating_mul(width.max(1))
}

/// A well-mixed 64 bits of `value` (SplitMix64's finalizer).
fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// The columns a hash aggregate's rows can be partitioned on: its groups, when each is a column of its input and it
/// has one grouping set and no `GROUPING()`. Then every group lands in one partition, and each copy of the aggregate
/// sees all the rows of its groups.
pub fn aggregate_keys(
    groups: &[BoundExpr],
    grouping_sets: &[BTreeSet<usize>],
    grouping_functions: &[Vec<usize>],
) -> Option<Vec<usize>> {
    let one_set = grouping_sets.is_empty() || (grouping_sets.len() == 1 && grouping_sets[0].len() == groups.len());
    if groups.is_empty() || !one_set || !grouping_functions.is_empty() {
        return None;
    }
    groups
        .iter()
        .map(|group| match group.kind {
            BoundExprKind::Reference(column) => Some(column),
            _ => None,
        })
        .collect()
}

/// An aggregate in two phases, as a distributed query runs it: partial copies over pieces of the input export the state
/// of each group, and final copies, one for each partition of the groups, combine the states of a group and finalize
/// them. Built by [`two_phase`].
#[derive(Debug, Clone)]
pub struct TwoPhase {
    /// the aggregates of the partial copies: the same, but each gives its state
    pub partial: Vec<BoundAggregate>,
    /// what the partial copies give: the groups, then the states
    pub partial_types: Vec<LogicalType>,
    /// the groups of the final copies: the group columns of the partial copies
    pub final_groups: Vec<BoundExpr>,
    /// the aggregates of the final copies: `combine_aggr` of each state
    pub combine: Vec<BoundAggregate>,
    /// a projection over a final copy: its groups, then each state finalized
    pub finalize: Vec<BoundExpr>,
}

/// Whether `aggregate` gives the same result whatever order its rows come in, split over several states: of the
/// aggregates C++ marks `NOT_ORDER_DEPENDENT` (as `optimizer/remove_redundant_order.rs` lists them) those whose state
/// is small, `approx_count_distinct` (its sketches merge exactly) and a `sum` or `avg` of integers or decimals, over
/// arguments and a filter that give the same in any order, of types without an alias (a JSON `min` keeps its state as
/// VARCHAR). Sums and averages of floating point values would be rounded in each state and differ in their last digits,
/// `first`, `string_agg`, `list` and the sampling quantiles in what they give, and the exact quantiles keep every row;
/// those run in one phase.
fn order_independent(aggregate: &BoundAggregate) -> bool {
    let volatile = aggregate
        .children
        .iter()
        .chain(&aggregate.filter)
        .any(BoundExpr::is_volatile);
    let aliased =
        aggregate.return_type.alias().is_some() || aggregate.children.iter().any(|c| c.return_type.alias().is_some());
    if volatile || aliased {
        return false;
    }
    let floating = aggregate.children.first().is_some_and(|c| {
        matches!(
            c.return_type.id(),
            pintaildb_common::types::LogicalTypeId::Float | pintaildb_common::types::LogicalTypeId::Double
        )
    });
    match aggregate.function.name.as_str() {
        "count"
        | "count_star"
        | "min"
        | "max"
        | "bool_and"
        | "bool_or"
        | "bit_and"
        | "bit_or"
        | "bit_xor"
        | "approx_count_distinct" => true,
        "sum" | "avg" | "mean" => !floating,
        // where statistics proved that the sum of all rows fits in 64 bits, whatever their signs, so does that of
        // any of them; one a query calls itself fails when a state adds past BIGINT, as split states may not
        "sum_no_overflow" => aggregate.proven_no_overflow,
        _ => false,
    }
}

/// How a hash aggregate runs in two phases, when it has one grouping set and no `GROUPING()`, and each of its
/// aggregates gives the same result in any order ([`order_independent`]), has no DISTINCT and no ORDER BY, is not
/// itself a state (`EXPORT_STATE`, `combine_aggr`), exports a state, and gives back its result from the state.
pub fn two_phase(
    groups: &[BoundExpr],
    aggregates: &[BoundAggregate],
    grouping_sets: &[BTreeSet<usize>],
    grouping_functions: &[Vec<usize>],
) -> Option<TwoPhase> {
    let one_set = grouping_sets.is_empty() || (grouping_sets.len() == 1 && grouping_sets[0].len() == groups.len());
    if !one_set || !grouping_functions.is_empty() {
        return None;
    }
    let combine_set = BuiltinFunctions::get().aggregate("combine_aggr")?;
    let reference = |column: usize, ty: &LogicalType| BoundExpr::new(BoundExprKind::Reference(column), ty.clone());
    let final_groups: Vec<BoundExpr> = groups
        .iter()
        .enumerate()
        .map(|(i, group)| BoundExpr {
            alias: group.alias.clone(),
            ..reference(i, &group.return_type)
        })
        .collect();
    let mut steps = TwoPhase {
        partial: Vec::with_capacity(aggregates.len()),
        partial_types: groups.iter().map(|g| g.return_type.clone()).collect(),
        final_groups: final_groups.clone(),
        combine: Vec::with_capacity(aggregates.len()),
        finalize: final_groups,
    };
    for (i, aggregate) in aggregates.iter().enumerate() {
        if aggregate.distinct
            || !aggregate.order_by.is_empty()
            || aggregate.function.export.is_some()
            || aggregate.return_type.is_aggregate_state()
            || !order_independent(aggregate)
        {
            return None;
        }
        let arguments: Vec<LogicalType> = aggregate.children.iter().map(|c| c.return_type.clone()).collect();
        // the constants after the first argument (a quantile's fraction, a separator) go into the state, which
        // `finalize` reads them from
        let constants = aggregate
            .children
            .iter()
            .enumerate()
            .map(|(at, child)| match &child.kind {
                BoundExprKind::Constant(value) if at > 0 => Some(value.clone()),
                _ => None,
            })
            .collect();
        let (mut function, state_type) =
            export_state(&aggregate.function, &aggregate.return_type, &arguments, constants).ok()?;
        if !state_type.is_aggregate_state() {
            return None;
        }
        // the partial sums add in 64 bits too
        function.proven_no_overflow = aggregate.function.proven_no_overflow;
        let state = reference(groups.len() + i, &state_type);
        let combined = bind_aggregate_function(combine_set, vec![state.clone()], None, false).ok()?;
        let finalized = bind_function("finalize", &[], vec![state]).ok()?;
        if combined.return_type != state_type || finalized.return_type != aggregate.return_type {
            return None;
        }
        steps.partial.push(BoundAggregate {
            function: Arc::new(function),
            return_type: state_type.clone(),
            ..aggregate.clone()
        });
        steps.partial_types.push(state_type);
        steps.combine.push(combined);
        steps.finalize.push(finalized);
    }
    Some(steps)
}

/// The keys of a hash join that its sides can be partitioned on: the columns of its equality conditions, when the
/// join gives the same rows for each partition of them as for all rows. Not for MARK joins (whether the right side
/// has a NULL decides their NULLs), nor where the join tells a scan below it about its keys (a filter or a bound,
/// which each copy would set from its own partition), nor for keys of different types, which hash differently.
pub fn join_keys(join_type: JoinType, conditions: &[JoinCondition]) -> Option<(Vec<usize>, Vec<usize>)> {
    if matches!(join_type, JoinType::Mark) || conditions.is_empty() {
        return None;
    }
    if conditions.iter().any(|c| c.filter.is_some() || c.bound.is_some()) {
        return None;
    }
    let mut keys = (Vec::new(), Vec::new());
    for condition in conditions {
        if !matches!(
            condition.comparison,
            ComparisonOp::Equal | ComparisonOp::NotDistinctFrom
        ) {
            continue;
        }
        let (BoundExprKind::Reference(left), BoundExprKind::Reference(right)) =
            (&condition.left.kind, &condition.right.kind)
        else {
            continue;
        };
        if condition.left.return_type != condition.right.return_type {
            continue;
        }
        keys.0.push(*left);
        keys.1.push(*right);
    }
    (!keys.0.is_empty()).then_some(keys)
}

/// How the rows an operator gives are spread: the distribution property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Distribution {
    /// all in one place
    Single,
    /// split over the partitions, by some of their columns or not
    Split(Option<Keys>),
}

/// The columns rows are split by: the rows with equal values of them are in one partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    pub columns: Vec<usize>,
    /// whether the hash of exactly these values placed them, so that the rows of another input hashed by columns of
    /// the same types meet them; not after a cast, say, which keeps equal values together but hashes differently
    pub hashed: bool,
}

impl Distribution {
    fn hashed(columns: Vec<usize>) -> Self {
        Self::Split(Some(Keys { columns, hashed: true }))
    }

    /// The columns a hash placed the rows by.
    fn hashed_by(&self) -> Option<&[usize]> {
        match self {
            Self::Split(Some(Keys { columns, hashed: true })) => Some(columns),
            _ => None,
        }
    }
}

/// How a column an operator gives comes from a column of its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    /// it is that column
    Same(usize),
    /// a function of it that gives distinct values for distinct inputs (a cast between integer types)
    Distinct(usize),
}

/// `plan` with exchanges placed for `partitions` partitions, its rows gathered at the top, its joins run as forced
/// mode says ([`forced_join_strategy`]).
pub fn distribute(plan: LogicalOperator, partitions: usize) -> LogicalOperator {
    distribute_with(plan, partitions, forced_join_strategy())
}

/// [`distribute`], its joins run as `strategy` says.
pub fn distribute_with(plan: LogicalOperator, partitions: usize, strategy: JoinStrategy) -> LogicalOperator {
    let mut pass = Distribute {
        partitions,
        next_table_index: max_table_index(&plan) + 1,
        split_scans: !writes(&plan),
        strategy,
        joins: 0,
    };
    let estimated = plan.estimate.is_some();
    let (plan, distribution, _) = pass.visit(plan);
    let mut plan = pass.single(plan, distribution);
    if estimated {
        estimate_added(&mut plan, partitions as u64);
    }
    plan
}

/// Gives what the pass added to a plan with estimates ([`LogicalOperator::estimate`]) estimates of its own: the rows of
/// all of an operator's copies, as a profile shows them. An exchange or a split scan gives the rows it reads, and the
/// Top-N or limit in each partition at most its rows in each.
fn estimate_added(op: &mut LogicalOperator, partitions: u64) {
    for child in &mut op.children {
        estimate_added(child, partitions);
    }
    if op.estimate.is_some() {
        return;
    }
    let child = op.children.first().and_then(|child| child.estimate).unwrap_or(0);
    op.estimate = Some(match &op.kind {
        K::TopN { limit, .. } => child.min(limit.saturating_mul(partitions)),
        K::Limit { limit: Some(limit), .. } => child.min(limit.saturating_mul(partitions)),
        _ => child,
    });
}

struct Distribute {
    partitions: usize,
    next_table_index: usize,
    /// whether scans may be split and joins broadcast: not in a plan that writes, where each copy of a scan would see
    /// the table as it is when that copy starts, and dealing rows out would change the order they are written in
    split_scans: bool,
    /// how joins run
    strategy: JoinStrategy,
    /// the joins chosen for so far, which numbers them for [`JoinStrategy::Random`]
    joins: u64,
}

/// Whether `plan` changes a table or writes its rows out (a new table, a file), where they keep the order they come in.
fn writes(plan: &LogicalOperator) -> bool {
    matches!(
        plan.kind,
        K::Insert { .. }
            | K::Delete { .. }
            | K::Update { .. }
            | K::MergeInto { .. }
            | K::CreateTableAs { .. }
            | K::CopyToParquet { .. }
            | K::UserCopyTo { .. }
            | K::CopyToFile { .. }
    ) || plan.children.iter().any(writes)
}

/// Whether `op` is split scans with nothing but filters (IN lists too), projections and column selections above them.
fn only_scans(op: &LogicalOperator) -> bool {
    match op.kind {
        K::ScanSplit { .. } => true,
        K::Filter { .. } | K::Projection { .. } | K::ColumnSelect { .. } => op.children.iter().all(only_scans),
        K::MarkJoin { .. } => in_list(op) && only_scans(&op.children[0]),
        _ => false,
    }
}

/// Puts back the scans of the scan splits of `op`, whole.
fn join_scan_splits(op: &mut LogicalOperator) {
    if matches!(op.kind, K::ScanSplit { .. }) {
        *op = op.children.pop().expect("a scan split has a child");
        return;
    }
    op.children.iter_mut().for_each(join_scan_splits);
}

/// Whether copies of `op` may run at once, each over a share of its rows, as the threads of a pipeline may run it
/// (`parallel_expression` of `execution/physical.rs`): not when an expression of it is volatile, whose results depend
/// on the order of the rows, nor when it has a correlated subquery, which runs a plan for each row, and plans that run
/// at once share their recursive CTEs' working tables.
fn parallel(op: &LogicalOperator) -> bool {
    fn serial(expr: &BoundExpr) -> bool {
        let correlated = match &expr.kind {
            BoundExprKind::Subquery {
                subquery, correlated, ..
            } => subquery.volatile || !correlated.is_empty() || !subquery.correlated.is_empty(),
            _ => false,
        };
        correlated || expr.is_volatile() || expr.children().into_iter().any(serial)
    }
    let mut expressions = op.expressions();
    if let K::Join { conditions, .. }
    | K::DelimJoin { conditions, .. }
    | K::MarkJoin { conditions, .. }
    | K::AsOfJoin { conditions, .. } = &op.kind
    {
        expressions.extend(conditions.iter().flat_map(|c| [&c.left, &c.right]));
    }
    !expressions.into_iter().any(serial)
}

/// Whether `op` is a scan that can be split: one that gives the same chunks each time it runs, whatever runs beside it.
fn splittable(op: &LogicalOperator) -> bool {
    let dynamic = |filters: &[BoundExpr]| {
        filters.iter().any(|filter| {
            let mut found = false;
            filter.walk(&mut |e| {
                found |= matches!(
                    e.kind,
                    BoundExprKind::TopNFilter { .. } | BoundExprKind::JoinFilter { .. }
                );
            });
            found
        })
    };
    match &op.kind {
        K::Get {
            filters,
            index_rows,
            sample,
            ..
        } => index_rows.is_none() && sample.is_none() && !dynamic(filters),
        K::ParquetScan { scan, .. } => !dynamic(&scan.filters),
        K::Range { .. } => true,
        _ => false,
    }
}

/// The columns of operators that the pass replaced, by those that give them now: a column selection above them reads
/// columns by binding.
type Replacements = HashMap<ColumnBinding, ColumnBinding>;

impl Distribute {
    fn exchange(&self, child: LogicalOperator, partitioning: ExchangePartitioning) -> LogicalOperator {
        LogicalOperator::new(
            K::Exchange {
                partitioning,
                partitions: self.partitions,
                source: None,
            },
            vec![child],
        )
    }

    /// `op`'s rows in one place. Split scans with nothing but filters and projections above them are read whole
    /// instead: a gather of them would only add work, and give the rows in another order than the scan, which a
    /// sample or a window without an order depends on.
    fn single(&self, mut op: LogicalOperator, distribution: Distribution) -> LogicalOperator {
        match distribution {
            Distribution::Single => op,
            Distribution::Split(_) if only_scans(&op) => {
                join_scan_splits(&mut op);
                op
            }
            Distribution::Split(_) => self.exchange(op, ExchangePartitioning::Gather),
        }
    }

    /// `op`'s rows split, however.
    fn split(&self, op: LogicalOperator, distribution: &Distribution) -> LogicalOperator {
        match distribution {
            Distribution::Single => self.exchange(op, ExchangePartitioning::RoundRobin),
            Distribution::Split(_) => op,
        }
    }

    /// `op`'s rows split by the hash of `keys`, unless they are already.
    fn hashed(&self, op: LogicalOperator, distribution: &Distribution, keys: &[usize]) -> LogicalOperator {
        if distribution.hashed_by() == Some(keys) {
            op
        } else {
            self.exchange(op, ExchangePartitioning::Hash(keys.to_vec()))
        }
    }

    fn visit(&mut self, mut op: LogicalOperator) -> (LogicalOperator, Distribution, Replacements) {
        let broadcast = broadcastable(&op);
        let in_list = in_list(&op);
        let partition_keys = match &op.kind {
            K::Join {
                join_type,
                conditions,
                algorithm: JoinAlgorithm::Hash,
                ..
            } => join_keys(*join_type, conditions),
            _ => None,
        };
        // the size of the right side, estimated before the pass changes it
        let build_bytes = match self.strategy {
            JoinStrategy::Cap(_) if broadcast => Some(estimated_bytes(&op.children[1])),
            _ => None,
        };
        let mut replaced = Replacements::new();
        let mut children = Vec::with_capacity(op.children.len());
        for child in std::mem::take(&mut op.children) {
            let (child, distribution, replacements) = self.visit(child);
            replaced.extend(replacements);
            children.push((child, distribution));
        }
        if let K::ColumnSelect { keep } = &mut op.kind {
            for binding in keep {
                if let Some(new) = replaced.get(binding) {
                    *binding = *new;
                }
            }
        }
        let (op, distribution) = match &op.kind {
            // in one place, as it runs on one thread without exchanges
            _ if !parallel(&op) => {
                op.children = children.into_iter().map(|(c, d)| self.single(c, d)).collect();
                (op, Distribution::Single)
            }
            _ if self.split_scans && splittable(&op) => {
                let split = LogicalOperator::new(
                    K::ScanSplit {
                        partition: 0,
                        partitions: self.partitions,
                    },
                    vec![op],
                );
                (split, Distribution::Split(None))
            }
            K::Filter { .. } => {
                let (child, distribution) = children.pop().expect("a filter has a child");
                op.children = vec![child];
                (op, distribution)
            }
            K::Projection { expressions, .. } => {
                let columns: Vec<Option<Column>> = expressions.iter().map(column_of).collect();
                let (child, distribution) = children.pop().expect("a projection has a child");
                op.children = vec![child];
                (op, through(distribution, &columns))
            }
            K::ColumnSelect { keep } => {
                let (child, distribution) = children.pop().expect("a column selection has a child");
                let bindings = child.column_bindings();
                let columns: Vec<Option<Column>> = keep
                    .iter()
                    .map(|k| bindings.iter().position(|b| b == k).map(Column::Same))
                    .collect();
                op.children = vec![child];
                (op, through(distribution, &columns))
            }
            K::Aggregate { .. } => {
                let (child, distribution) = children.pop().expect("an aggregate has a child");
                self.aggregate(op, child, distribution, &mut replaced)
            }
            // each copy of its left side with the constants
            _ if in_list => {
                let (constants, _) = children.pop().expect("a join has two children");
                let (left, distribution) = children.pop().expect("a join has two children");
                op.children = vec![left, constants];
                // the left side's columns come first, and its rows stay where they are
                (op, distribution)
            }
            _ if broadcast || partition_keys.is_some() => {
                let (right, right_distribution) = children.pop().expect("a join has two children");
                let (left, left_distribution) = children.pop().expect("a join has two children");
                if self.broadcasts(broadcast, partition_keys.is_some(), &left_distribution, build_bytes) {
                    self.broadcast_join(op, (left, left_distribution), right)
                } else if let Some(keys) = partition_keys {
                    let K::Join { join_type, .. } = op.kind else {
                        unreachable!("only a join has keys")
                    };
                    self.join(
                        op,
                        join_type,
                        keys,
                        (left, left_distribution),
                        (right, right_distribution),
                    )
                } else {
                    op.children = vec![
                        self.single(left, left_distribution),
                        self.single(right, right_distribution),
                    ];
                    (op, Distribution::Single)
                }
            }
            // over split rows: the first rows of each partition, then the first of those at the gather
            K::TopN {
                orders, limit, offset, ..
            } if matches!(children[0].1, Distribution::Split(_)) => {
                let (child, _) = children.pop().expect("a Top-N has a child");
                let local = LogicalOperator::new(
                    K::TopN {
                        orders: orders.clone(),
                        limit: limit.saturating_add(*offset),
                        offset: 0,
                        // the Top-N at the gather sets the scans' filter: what it keeps is the first rows of all
                        dynamic: None,
                    },
                    vec![child],
                );
                op.children = vec![self.exchange(local, ExchangePartitioning::Gather)];
                (op, Distribution::Single)
            }
            K::Limit {
                limit: Some(limit),
                offset,
                failure: None,
            } if matches!(children[0].1, Distribution::Split(_)) && !only_scans(&children[0].0) => {
                let (child, _) = children.pop().expect("a limit has a child");
                let local = LogicalOperator::new(
                    K::Limit {
                        limit: Some(limit.saturating_add(*offset)),
                        offset: 0,
                        failure: None,
                    },
                    vec![child],
                );
                op.children = vec![self.exchange(local, ExchangePartitioning::Gather)];
                (op, Distribution::Single)
            }
            _ => {
                op.children = children.into_iter().map(|(c, d)| self.single(c, d)).collect();
                (op, Distribution::Single)
            }
        };
        (op, distribution, replaced)
    }

    fn aggregate(
        &mut self,
        mut op: LogicalOperator,
        child: LogicalOperator,
        distribution: Distribution,
        replaced: &mut Replacements,
    ) -> (LogicalOperator, Distribution) {
        let K::Aggregate {
            group_index,
            aggregate_index,
            groups,
            aggregates,
            grouping_sets,
            grouping_functions,
            ..
        } = &op.kind
        else {
            unreachable!("the caller checked")
        };
        let (group_index, aggregate_index) = (*group_index, *aggregate_index);
        let one_set = grouping_functions.is_empty()
            && (grouping_sets.is_empty() || (grouping_sets.len() == 1 && grouping_sets[0].len() == groups.len()));
        // split on columns it groups by already: each partition has all the rows of its groups
        if one_set && let Distribution::Split(Some(Keys { columns: by, hashed })) = &distribution {
            let hashed = *hashed;
            let at: Option<Vec<usize>> = by
                .iter()
                .map(|column| {
                    groups
                        .iter()
                        .position(|g| matches!(g.kind, BoundExprKind::Reference(c) if c == *column))
                })
                .collect();
            if let Some(at) = at {
                op.children = vec![child];
                // a group gives the values of its column, of its type
                return (op, Distribution::Split(Some(Keys { columns: at, hashed })));
            }
        }
        if let Some(steps) = two_phase(groups, aggregates, grouping_sets, grouping_functions) {
            let group_count = groups.len();
            let input = self.split(child, &distribution);
            let partial = {
                let K::Aggregate { aggregates, .. } = &mut op.kind else {
                    unreachable!("the caller checked")
                };
                *aggregates = steps.partial.clone();
                let mut partial = LogicalOperator::new(op.kind.clone(), vec![input]);
                // each partition has some of the groups, at most all of them
                partial.estimate = op.estimate.map(|groups| {
                    let rows = partial.children[0].estimate.unwrap_or(u64::MAX);
                    rows.min(groups.saturating_mul(self.partitions as u64))
                });
                partial
            };
            let (partial, distribution) = if group_count == 0 {
                (
                    self.exchange(partial, ExchangePartitioning::Gather),
                    Distribution::Single,
                )
            } else {
                let keys: Vec<usize> = (0..group_count).collect();
                (
                    self.exchange(partial, ExchangePartitioning::Hash(keys.clone())),
                    Distribution::hashed(keys),
                )
            };
            let K::Aggregate { groupings_index, .. } = &op.kind else {
                unreachable!("the caller checked")
            };
            let mut combine = LogicalOperator::new(
                K::Aggregate {
                    group_index,
                    aggregate_index,
                    groupings_index: *groupings_index,
                    groups: steps.final_groups,
                    aggregates: steps.combine,
                    grouping_sets: Vec::new(),
                    grouping_functions: Vec::new(),
                    perfect_hash: None,
                    domain_cap: None,
                },
                vec![partial],
            );
            combine.estimate = op.estimate;
            let table_index = self.next_table_index;
            self.next_table_index += 1;
            let mut finalize = LogicalOperator::new(
                K::Projection {
                    table_index,
                    expressions: steps.finalize,
                },
                vec![combine],
            );
            finalize.estimate = op.estimate;
            // the columns of the aggregate are those of the projection now
            for (at, binding) in finalize.children[0].column_bindings().into_iter().enumerate() {
                replaced.insert(binding, ColumnBinding::new(table_index, at));
            }
            debug_assert!(
                finalize.children[0]
                    .column_bindings()
                    .iter()
                    .all(|b| b.table_index == group_index || b.table_index == aggregate_index)
            );
            return (finalize, distribution);
        }
        if let Some(keys) = aggregate_keys(groups, grouping_sets, grouping_functions) {
            let group_count = keys.len();
            // a shuffle of split scans interleaves their rows: aggregates that depend on the order of the rows (first,
            // last) get them from one producer, in the order of the scan, as without exchanges
            let (mut child, mut distribution) = (child, distribution);
            if !aggregates.iter().all(order_independent) && only_scans(&child) {
                join_scan_splits(&mut child);
                distribution = Distribution::Single;
            }
            op.children = vec![self.hashed(child, &distribution, &keys)];
            return (op, Distribution::hashed((0..group_count).collect()));
        }
        op.children = vec![self.single(child, distribution)];
        (op, Distribution::Single)
    }

    /// Whether a join runs broadcast: whether it can, `partitioned` whether it could run partitioned instead, and
    /// `build_bytes` the estimated size of its right side under [`JoinStrategy::Cap`].
    fn broadcasts(
        &mut self,
        broadcast: bool,
        partitioned: bool,
        left: &Distribution,
        build_bytes: Option<u64>,
    ) -> bool {
        // a plan that writes keeps the order of its rows, which a round-robin left side would lose
        if !broadcast || !self.split_scans {
            return false;
        }
        let ordinal = self.joins;
        self.joins += 1;
        match self.strategy {
            JoinStrategy::Partitioned => false,
            JoinStrategy::Broadcast => true,
            JoinStrategy::Random(seed) => mix(seed ^ mix(ordinal)) & 1 == 1,
            // a left side in one place would have to be dealt out first, for nothing when the join could run there
            JoinStrategy::Cap(cap) => {
                build_bytes.is_some_and(|bytes| bytes <= cap) && (partitioned || matches!(left, Distribution::Split(_)))
            }
        }
    }

    /// The join `op` run once for each partition of its left side, split however, each copy with all of `right`.
    fn broadcast_join(
        &self,
        mut op: LogicalOperator,
        (left, left_distribution): (LogicalOperator, Distribution),
        right: LogicalOperator,
    ) -> (LogicalOperator, Distribution) {
        let left = self.split(left, &left_distribution);
        let distribution = match left_distribution {
            Distribution::Single => Distribution::Split(None),
            // the left side's columns come first, and its rows stay where they are
            split => split,
        };
        op.children = vec![left, self.exchange(right, ExchangePartitioning::Broadcast)];
        (op, distribution)
    }

    fn join(
        &self,
        mut op: LogicalOperator,
        join_type: JoinType,
        (left_keys, right_keys): (Vec<usize>, Vec<usize>),
        (left, left_distribution): (LogicalOperator, Distribution),
        (right, right_distribution): (LogicalOperator, Distribution),
    ) -> (LogicalOperator, Distribution) {
        // the conditions a side is split on already, in the order of its split
        let aligned = |distribution: &Distribution, keys: &[usize]| -> Option<Vec<usize>> {
            let by = distribution.hashed_by()?;
            by.iter().map(|column| keys.iter().position(|k| k == column)).collect()
        };
        let pick =
            |keys: &[usize], conditions: &[usize]| -> Vec<usize> { conditions.iter().map(|&c| keys[c]).collect() };
        let conditions = match (
            aligned(&left_distribution, &left_keys),
            aligned(&right_distribution, &right_keys),
        ) {
            (Some(left), Some(right)) if left == right => left,
            (Some(left), _) => left,
            (_, Some(right)) => right,
            (None, None) => (0..left_keys.len()).collect(),
        };
        let (left_keys, right_keys) = (pick(&left_keys, &conditions), pick(&right_keys, &conditions));
        op.children = vec![
            self.hashed(left, &left_distribution, &left_keys),
            self.hashed(right, &right_distribution, &right_keys),
        ];
        // the left side's columns come first, and its rows keep their keys, unless NULLs fill in for missing ones
        let distribution = match join_type {
            JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti => Distribution::hashed(left_keys),
            _ => Distribution::Split(None),
        };
        (op, distribution)
    }
}

/// How the column `expr` gives comes from a column of its input, if it does.
fn column_of(expr: &BoundExpr) -> Option<Column> {
    match &expr.kind {
        BoundExprKind::Reference(column) => Some(Column::Same(*column)),
        // a cast between integer types gives each value as it is, or fails
        BoundExprKind::Cast {
            child, try_cast: false, ..
        } if child.return_type.is_integral() && expr.return_type.is_integral() => match child.kind {
            BoundExprKind::Reference(column) => Some(Column::Distinct(column)),
            _ => None,
        },
        _ => None,
    }
}

/// The distribution after an operator that gives, as each of its columns, what `columns` says of it.
fn through(distribution: Distribution, columns: &[Option<Column>]) -> Distribution {
    let Distribution::Split(Some(Keys { columns: by, hashed })) = distribution else {
        return distribution;
    };
    let mut keys = Keys {
        columns: Vec::with_capacity(by.len()),
        hashed,
    };
    for column in by {
        // the same column, where there is one, keeps the hash
        let same = columns.iter().position(|c| *c == Some(Column::Same(column)));
        let at = same.or_else(|| {
            keys.hashed = false;
            columns.iter().position(|c| *c == Some(Column::Distinct(column)))
        });
        match at {
            Some(at) => keys.columns.push(at),
            None => return Distribution::Split(None),
        }
    }
    Distribution::Split(Some(keys))
}
