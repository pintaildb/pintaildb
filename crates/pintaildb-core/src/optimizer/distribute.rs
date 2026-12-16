//! The distributed planner's pass (`docs/DISTRIBUTED.md` §4): places exchanges in a plan from a distribution
//! property. Each operator gives its rows in one place ([`Distribution::Single`]) or split over the partitions,
//! perhaps by the hash of some of its columns ([`Distribution::Split`]). An operator that needs its input some way
//! gets an exchange below it, an enforcer, only where the input isn't that way already: an aggregate over a join on
//! its groups, or a join of two inputs split on its keys, takes them as they are.
//!
//! - Filters, projections and column selections run where their input is, once for each partition.
//! - An aggregate runs in two phases where its aggregates allow ([`two_phase`]): partial aggregates over a split of its
//!   input, then a shuffle by the groups and one final aggregate for each partition (or a gather and one final
//!   aggregate, without groups). Otherwise, when it groups by columns, one aggregate for each partition of a shuffle
//!   by them. Otherwise it runs in one place.
//! - A hash join with equality keys ([`join_keys`]) runs once for each partition of a shuffle of both sides by them.
//! - Every other operator runs in one place: its inputs are gathered.
//! - A scan of a table, of Parquet files or of a range is split ([`K::ScanSplit`]): each partition reads a share of
//!   its row groups or morsels, so the operators above it run once for each partition with no exchange below them.
//!   A scan with only filters and projections above it is read whole where its rows are needed in one place.
//!   Not a scan whose rows depend on others (one with a Top-N's or a join's filter), nor one in a plan that writes, as
//!   each copy of the scan would see the table as it is when that copy starts.
//!
//! The pass runs on a plan whose column bindings are resolved, as the physical planner gets it, so the keys of
//! exchanges are positions. For now only the test mode of forced exchanges turns it on (`PINTAILDB_FORCE_EXCHANGE=N`,
//! §9): it splits every operator it can into `N` partitions. The cost model that decides whether to distribute, and on
//! how many partitions, comes later in phase 3.

use super::common_subplan::max_table_index;
use crate::function::BuiltinFunctions;
use crate::function::aggregates::export_state;
use crate::function::binder::bind_aggregate_function;
use crate::function::extras::bind_function;
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{
    ExchangePartitioning, JoinAlgorithm, JoinCondition, LogicalOperator, LogicalOperatorKind as K,
};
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
/// VARCHAR). Sums and averages of floating point values differ in their last digits, `first`, `string_agg`, `list` and
/// the sampling quantiles in what they give, and the exact quantiles keep every row; those run in one phase.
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
        // not `sum_no_overflow`, which fails when one state adds past BIGINT, as split states don't
        "sum" | "avg" | "mean" => !floating,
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
        let (function, state_type) =
            export_state(&aggregate.function, &aggregate.return_type, &arguments, constants).ok()?;
        if !state_type.is_aggregate_state() {
            return None;
        }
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

/// `plan` with exchanges placed for `partitions` partitions, its rows gathered at the top.
pub fn distribute(plan: LogicalOperator, partitions: usize) -> LogicalOperator {
    let mut pass = Distribute {
        partitions,
        next_table_index: max_table_index(&plan) + 1,
        split_scans: !writes(&plan),
    };
    let (plan, distribution, _) = pass.visit(plan);
    pass.single(plan, distribution)
}

struct Distribute {
    partitions: usize,
    next_table_index: usize,
    /// whether scans may be split: not in a plan that writes
    split_scans: bool,
}

/// Whether `plan` changes a table.
fn writes(plan: &LogicalOperator) -> bool {
    matches!(
        plan.kind,
        K::Insert { .. } | K::Delete { .. } | K::Update { .. } | K::MergeInto { .. }
    ) || plan.children.iter().any(writes)
}

/// Whether `op` is split scans with nothing but filters, projections and column selections above them.
fn only_scans(op: &LogicalOperator) -> bool {
    match op.kind {
        K::ScanSplit { .. } => true,
        K::Filter { .. } | K::Projection { .. } | K::ColumnSelect { .. } => op.children.iter().all(only_scans),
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
            K::Join {
                join_type,
                conditions,
                algorithm: JoinAlgorithm::Hash,
                ..
            } if let Some(keys) = join_keys(*join_type, conditions) => {
                let join_type = *join_type;
                let (right, right_distribution) = children.pop().expect("a join has two children");
                let (left, left_distribution) = children.pop().expect("a join has two children");
                self.join(
                    op,
                    join_type,
                    keys,
                    (left, left_distribution),
                    (right, right_distribution),
                )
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
                LogicalOperator::new(op.kind.clone(), vec![input])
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
            let combine = LogicalOperator::new(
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
            let table_index = self.next_table_index;
            self.next_table_index += 1;
            let finalize = LogicalOperator::new(
                K::Projection {
                    table_index,
                    expressions: steps.finalize,
                },
                vec![combine],
            );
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
