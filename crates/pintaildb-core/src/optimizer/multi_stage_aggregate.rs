// Ported from cpp-baseline/src/optimizer/multi_stage_aggregate_rewriter.cpp and
// cpp-baseline/extension/core_functions/aggregate/holistic/mode.cpp, nested/histogram.cpp @ rust-port-baseline
//
//! `MultiStageAggregateRewriter`: a GROUP BY whose aggregates need more than one aggregate stage becomes branches,
//! each a plan of its own that gives the groups and some of the aggregates, joined on the groups (`IS NOT DISTINCT
//! FROM`, so NULL groups meet), or, without groups, crossed. When there is more than one branch, they read the input
//! from a CTE of it. The branches:
//! - the frequency aggregates (`FrequencyAggregateRewrite`): `histogram`, `mode` and `entropy` of a value are
//!   aggregates of how often each value occurs, so a GROUP BY of the groups and the value counts the rows
//!   (`count_star()`), and an aggregate over those counts finishes them; a projection computes the results. The
//!   aggregates of a GROUP BY share these stages when they read the same value under the same filter
//!   (`TryMergeRewrite`). These are mandatory: they run first, with the optimizer off as well
//!   (`LowerMandatoryAggregateRewrites`).
//! - DISTINCT aggregates, when `distinct_aggregate_rewrite` is on (`CreateDistinctBranch`): a GROUP BY of the
//!   groups and the arguments (and the keys of the ORDER BY and the filter) makes the rows distinct, and the
//!   aggregates without DISTINCT over it finish them. Aggregates with the same arguments, filter and order share one.
//! - the other aggregates, as one GROUP BY of the input (`CreateRegularBranch`).
//!
//! Not ported: staging volatile inputs below the branches (`StageVolatileAggregateInputs`); a GROUP BY with volatile
//! inputs is left as it is.

use super::aggregate_rewriter::{
    bind_aggregate, bind_scalar, bind_with_filter, equals, ordered_sort_key, same_aggregate,
};
use super::common_subplan::{max_table_index, visit_bindings};
use super::grouping_sets::{aggregate_operator, column, cte_ref, identity, rebind, rebind_aggregate};
use crate::function::BuiltinFunctions;
use crate::function::binder::bind_aggregate_function;
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind, BoundOperator, ColumnBinding};
use crate::planner::logical::{JoinAlgorithm, JoinCondition, LogicalOperator, LogicalOperatorKind as K};
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_parser::ast::{ComparisonOp, JoinType};
use std::collections::HashMap;
use std::sync::Arc;

type Replacements = HashMap<ColumnBinding, ColumnBinding>;

/// `Optimizer::LowerMandatoryAggregateRewrites`: the frequency aggregates (`AggregateRewritePolicy::MANDATORY`).
pub(super) fn lower_mandatory_rewrites(plan: LogicalOperator) -> LogicalOperator {
    lower(plan, false)
}

/// The pass of `AggregateRewritePolicy::UNCONDITIONAL`, with the DISTINCT aggregates (`DISTINCT_AGGREGATE_REWRITE`).
pub(super) fn rewrite_distinct_aggregates(plan: LogicalOperator) -> LogicalOperator {
    lower(plan, true)
}

fn lower(mut plan: LogicalOperator, rewrite_distinct: bool) -> LogicalOperator {
    let mut next = max_table_index(&plan) + 1;
    visit(&mut plan, &mut next, rewrite_distinct);
    plan
}

fn fresh(next: &mut usize) -> usize {
    let index = *next;
    *next += 1;
    index
}

fn visit(op: &mut LogicalOperator, next: &mut usize, rewrite_distinct: bool) -> Replacements {
    let mut map = HashMap::new();
    for child in &mut op.children {
        map.extend(visit(child, next, rewrite_distinct));
    }
    if !map.is_empty() {
        visit_bindings(&mut op.kind, &mut |binding, depth| {
            if depth == 0
                && let Some(new) = map.get(binding)
            {
                *binding = *new;
            }
        });
    }
    if matches!(
        op.kind,
        K::Union { .. } | K::ExceptIntersect { .. } | K::MaterializedCte { .. } | K::Projection { .. }
    ) {
        map.clear();
    }
    if matches!(op.kind, K::Aggregate { .. })
        && let Some(rewritten) = try_rewrite(op, next, rewrite_distinct)
    {
        map.extend(rewritten);
    }
    map
}

/// Which frequency aggregate an aggregate is: its finalize, whether it skips NULLs and whether it keeps the order.
#[derive(Clone, Copy, PartialEq)]
enum Frequency {
    Histogram,
    Mode,
    Entropy,
}

fn frequency_kind(aggregate: &BoundAggregate) -> Option<Frequency> {
    // `ShouldRewrite`: a state that is exported is not rewritten
    if aggregate.function.export.is_some() || aggregate.children.len() != 1 {
        return None;
    }
    match aggregate.function.name.as_str() {
        "histogram" => Some(Frequency::Histogram),
        "mode" => Some(Frequency::Mode),
        "entropy" => Some(Frequency::Entropy),
        _ => None,
    }
}

fn same_filter(a: &Option<BoundExpr>, b: &Option<BoundExpr>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => equals(a, b),
        _ => false,
    }
}

/// `DistinctAggregateSet`: DISTINCT aggregates that make their rows distinct in the same way.
struct DistinctSet {
    aggregates: Vec<usize>,
    /// what the rows are told apart by, for each argument: the argument, or its collated value
    keys: Vec<BoundExpr>,
    /// `GetOrderExpressions`: the keys of the ORDER BY that are not arguments
    order: Vec<BoundExpr>,
}

/// `GetOrderExpressions`.
fn order_expressions(aggregate: &BoundAggregate) -> Vec<BoundExpr> {
    let mut result: Vec<BoundExpr> = Vec::new();
    for (expr, _) in &aggregate.order_by {
        if aggregate.children.iter().any(|c| equals(c, expr)) || result.iter().any(|r| equals(r, expr)) {
            continue;
        }
        result.push(expr.clone());
    }
    result
}

/// `ArgumentsEqualIncludingCollation`, `OrderExpressionsEqual` and the same filter.
fn same_distinct(set: &DistinctSet, first: &BoundAggregate, aggregate: &BoundAggregate, keys: &[BoundExpr]) -> bool {
    let order = order_expressions(aggregate);
    first.children.len() == aggregate.children.len()
        && first
            .children
            .iter()
            .zip(&aggregate.children)
            .all(|(a, b)| equals(a, b))
        && set.keys.len() == keys.len()
        && set.keys.iter().zip(keys).all(|(a, b)| equals(a, b))
        && same_filter(&first.filter, &aggregate.filter)
        && order.len() == set.order.len()
        && order.iter().all(|o| set.order.iter().any(|s| equals(s, o)))
}

/// A branch: its plan, which gives the groups and then one column per aggregate it computes.
struct Branch {
    plan: LogicalOperator,
    table_index: usize,
    aggregates: Vec<usize>,
}

/// A stand-in for the input of the one branch that reads it directly, until the branch is built.
fn placeholder() -> LogicalOperator {
    LogicalOperator::new(K::CrossProduct, Vec::new())
}

/// Puts `input` where the branch has its placeholder: at the bottom of its first children.
fn replace_placeholder(plan: &mut LogicalOperator, input: LogicalOperator) {
    let mut current = plan;
    while !current.children.is_empty() {
        current = &mut current.children[0];
    }
    debug_assert!(matches!(current.kind, K::CrossProduct));
    *current = input;
}

/// `MultiStageAggregateRewriter::TryRewrite`: the GROUP BY as its branches, and where its columns went.
fn try_rewrite(op: &mut LogicalOperator, next: &mut usize, rewrite_distinct: bool) -> Option<Replacements> {
    let K::Aggregate {
        group_index,
        aggregate_index,
        groupings_index,
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        ..
    } = &op.kind
    else {
        return None;
    };
    if aggregates.is_empty() || grouping_sets.len() > 1 || op.children.len() != 1 {
        return None;
    }
    if grouping_sets.len() == 1 && grouping_sets[0].len() != groups.len() {
        return None;
    }
    // which branch each aggregate goes to
    let mut frequency_sets: Vec<Vec<usize>> = Vec::new();
    let mut distinct_sets: Vec<DistinctSet> = Vec::new();
    let mut regular: Vec<usize> = Vec::new();
    for (at, aggregate) in aggregates.iter().enumerate() {
        if frequency_kind(aggregate).is_some() {
            // `TryMergeRewrite`: the same value, filter and DISTINCT share the stages
            let shared = frequency_sets.iter_mut().find(|set| {
                let first = &aggregates[set[0]];
                equals(&first.children[0], &aggregate.children[0])
                    && first.distinct == aggregate.distinct
                    && same_filter(&first.filter, &aggregate.filter)
            });
            match shared {
                Some(set) => set.push(at),
                None => frequency_sets.push(vec![at]),
            }
            continue;
        }
        if !rewrite_distinct || !aggregate.distinct || aggregate.function.export.is_some() {
            regular.push(at);
            continue;
        }
        let keys = match &aggregate.distinct_key {
            Some(key) if aggregate.children.len() == 1 => vec![key.clone()],
            Some(_) => return None,
            None => aggregate.children.clone(),
        };
        match distinct_sets
            .iter_mut()
            .find(|set| same_distinct(set, &aggregates[set.aggregates[0]], aggregate, &keys))
        {
            Some(set) => set.aggregates.push(at),
            None => distinct_sets.push(DistinctSet {
                aggregates: vec![at],
                keys,
                order: order_expressions(aggregate),
            }),
        }
    }
    if frequency_sets.is_empty() && distinct_sets.is_empty() {
        return None;
    }
    let branch_count = distinct_sets.len() + frequency_sets.len() + usize::from(!regular.is_empty());
    let needs_cte = branch_count > 1;
    // a volatile input would be worked out more than once: in each branch, or as a key and as a value
    if groups.iter().any(BoundExpr::is_volatile) || aggregates.iter().any(volatile_aggregate) {
        return None;
    }

    // the input of each branch: a reference to the CTE, or the input itself
    let input = &op.children[0];
    let input_types = input.types();
    let input_bindings = input.column_bindings();
    let input_names: Vec<String> = (0..input_types.len())
        .map(|i| format!("__aggregate_input_{i}"))
        .collect();
    let cte_index = if needs_cte { fresh(next) } else { 0 };
    let data = Arc::new(Mutex::new(ColumnDataCollection::new(input_types.clone())));
    let branch_input = |next: &mut usize| -> (LogicalOperator, Replacements) {
        if !needs_cte {
            return (placeholder(), HashMap::new());
        }
        let ref_index = fresh(next);
        let map = input_bindings
            .iter()
            .enumerate()
            .map(|(i, b)| (*b, ColumnBinding::new(ref_index, i)))
            .collect();
        (cte_ref(ref_index, cte_index, &input_types, &input_names, &data), map)
    };
    let rebound_groups = |map: &Replacements| -> Vec<BoundExpr> {
        groups
            .iter()
            .map(|g| {
                let mut g = g.clone();
                rebind(&mut g, map);
                g
            })
            .collect()
    };
    let rebound = |at: usize, map: &Replacements| -> BoundAggregate {
        let mut a = aggregates[at].clone();
        rebind_aggregate(&mut a, map);
        a
    };

    let mut branches: Vec<Branch> = Vec::with_capacity(branch_count);
    for set in &distinct_sets {
        let (input, map) = branch_input(next);
        let set_aggregates: Vec<BoundAggregate> = set.aggregates.iter().map(|&at| rebound(at, &map)).collect();
        let rebind_all = |exprs: &[BoundExpr]| -> Vec<BoundExpr> {
            exprs
                .iter()
                .map(|e| {
                    let mut e = e.clone();
                    rebind(&mut e, &map);
                    e
                })
                .collect()
        };
        let (plan, table_index) = distinct_branch(
            &rebound_groups(&map),
            &set_aggregates,
            &rebind_all(&set.keys),
            &rebind_all(&set.order),
            input,
            next,
        )?;
        branches.push(Branch {
            plan,
            table_index,
            aggregates: set.aggregates.clone(),
        });
    }
    for set in &frequency_sets {
        let (input, map) = branch_input(next);
        let set_aggregates: Vec<BoundAggregate> = set.iter().map(|&at| rebound(at, &map)).collect();
        let (plan, table_index) = frequency_branch(&rebound_groups(&map), &set_aggregates, input, next)?;
        branches.push(Branch {
            plan,
            table_index,
            aggregates: set.clone(),
        });
    }
    if !regular.is_empty() {
        let (input, map) = branch_input(next);
        let set_aggregates: Vec<BoundAggregate> = regular.iter().map(|&at| rebound(at, &map)).collect();
        let (plan, table_index) = regular_branch(rebound_groups(&map), set_aggregates, input, next);
        branches.push(Branch {
            plan,
            table_index,
            aggregates: regular.clone(),
        });
    }

    // every branch is built: the GROUP BY can go
    let group_types: Vec<LogicalType> = groups.iter().map(|g| g.return_type.clone()).collect();
    let aggregate_types: Vec<LogicalType> = aggregates.iter().map(|a| a.return_type.clone()).collect();
    let (old_groups, old_aggregates, old_groupings) = (*group_index, *aggregate_index, *groupings_index);
    let grouping_count = grouping_functions.len();
    let input = op.children.pop().expect("an aggregate has a child");
    let group_count = group_types.len();
    let mut aggregate_bindings = vec![ColumnBinding::new(0, 0); aggregate_types.len()];
    for branch in &branches {
        for (local, &at) in branch.aggregates.iter().enumerate() {
            aggregate_bindings[at] = ColumnBinding::new(branch.table_index, group_count + local);
        }
    }
    let anchor = branches[0].table_index;
    let branch_tables: Vec<usize> = branches.iter().map(|b| b.table_index).collect();
    let mut plans: Vec<LogicalOperator> = branches.into_iter().map(|b| b.plan).collect();
    let definition = if needs_cte {
        Some(identity(fresh(next), input))
    } else {
        replace_placeholder(&mut plans[0], input);
        None
    };
    let joined = join_branches(plans, &branch_tables, anchor, &group_types);

    // `the projection over the branches`: the groups of the first, the aggregates of each, 0 for each GROUPING
    let projection_index = fresh(next);
    let mut map = HashMap::new();
    let mut expressions = Vec::with_capacity(group_count + aggregate_types.len() + grouping_count);
    for (at, ty) in group_types.iter().enumerate() {
        map.insert(
            ColumnBinding::new(old_groups, at),
            ColumnBinding::new(projection_index, at),
        );
        expressions.push(column(ColumnBinding::new(anchor, at), ty));
    }
    for (at, ty) in aggregate_types.iter().enumerate() {
        map.insert(
            ColumnBinding::new(old_aggregates, at),
            ColumnBinding::new(projection_index, group_count + at),
        );
        expressions.push(column(aggregate_bindings[at], ty));
    }
    for at in 0..grouping_count {
        map.insert(
            ColumnBinding::new(old_groupings, at),
            ColumnBinding::new(projection_index, group_count + aggregate_types.len() + at),
        );
        expressions.push(BoundExpr::constant(Value::bigint(0)));
    }
    let projection = LogicalOperator::new(
        K::Projection {
            table_index: projection_index,
            expressions,
        },
        vec![joined],
    );
    *op = match definition {
        // DEFAULT, as C++ makes it, so that the CTE may stream to its readers
        Some(definition) => LogicalOperator::new(
            K::MaterializedCte {
                name: format!("__aggregate_cte_{cte_index}"),
                table_index: cte_index,
                data,
                always: false,
                never: false,
            },
            vec![definition, projection],
        ),
        None => projection,
    };
    Some(map)
}

fn volatile_aggregate(aggregate: &BoundAggregate) -> bool {
    aggregate.children.iter().any(BoundExpr::is_volatile)
        || aggregate.filter.as_ref().is_some_and(BoundExpr::is_volatile)
        || aggregate.order_by.iter().any(|(e, _)| e.is_volatile())
}

/// `JoinBranches`: the branches side by side, joined on their groups, or crossed without groups (each has one row).
fn join_branches(
    plans: Vec<LogicalOperator>,
    tables: &[usize],
    anchor: usize,
    group_types: &[LogicalType],
) -> LogicalOperator {
    let mut plans = plans.into_iter();
    let mut result = plans.next().expect("at least one branch");
    for (plan, &table) in plans.zip(&tables[1..]) {
        let kind = if group_types.is_empty() {
            K::CrossProduct
        } else {
            K::Join {
                join_type: JoinType::Inner,
                conditions: group_types
                    .iter()
                    .enumerate()
                    .map(|(at, ty)| JoinCondition {
                        left: column(ColumnBinding::new(anchor, at), ty),
                        right: column(ColumnBinding::new(table, at), ty),
                        comparison: ComparisonOp::NotDistinctFrom,
                        filter: None,
                        bound: None,
                    })
                    .collect(),
                predicate: None,
                algorithm: JoinAlgorithm::default(),
                error_on_multiple_rows: false,
            }
        };
        result = LogicalOperator::new(kind, vec![result, plan]);
    }
    result
}

/// `CreateProjection`: the groups and the aggregates of a GROUP BY, as a branch gives them.
fn branch_projection(
    child: LogicalOperator,
    group_index: usize,
    aggregate_index: usize,
    group_types: &[LogicalType],
    aggregate_types: &[LogicalType],
    next: &mut usize,
) -> (LogicalOperator, usize) {
    let table_index = fresh(next);
    let mut expressions = Vec::with_capacity(group_types.len() + aggregate_types.len());
    for (at, ty) in group_types.iter().enumerate() {
        expressions.push(column(ColumnBinding::new(group_index, at), ty));
    }
    for (at, ty) in aggregate_types.iter().enumerate() {
        expressions.push(column(ColumnBinding::new(aggregate_index, at), ty));
    }
    let projection = LogicalOperator::new(
        K::Projection {
            table_index,
            expressions,
        },
        vec![child],
    );
    (projection, table_index)
}

/// `CreateRegularBranch`: the aggregates as they are, over the input.
fn regular_branch(
    groups: Vec<BoundExpr>,
    aggregates: Vec<BoundAggregate>,
    input: LogicalOperator,
    next: &mut usize,
) -> (LogicalOperator, usize) {
    let group_types: Vec<LogicalType> = groups.iter().map(|g| g.return_type.clone()).collect();
    let aggregate_types: Vec<LogicalType> = aggregates.iter().map(|a| a.return_type.clone()).collect();
    let (group_index, aggregate_index, groupings_index) = (fresh(next), fresh(next), fresh(next));
    let aggregate = aggregate_operator(group_index, aggregate_index, groupings_index, groups, aggregates, input);
    branch_projection(
        aggregate,
        group_index,
        aggregate_index,
        &group_types,
        &aggregate_types,
        next,
    )
}

/// `CreateDistinctBranch`: a GROUP BY of the groups, the keys, the other keys of the ORDER BY and the filter makes the
/// rows distinct, and the aggregates without DISTINCT over it finish them. Where an argument's key is not the argument
/// (a collation), `first` of the argument gives a value of each key, as for a collated GROUP BY.
fn distinct_branch(
    groups: &[BoundExpr],
    set: &[BoundAggregate],
    keys: &[BoundExpr],
    order: &[BoundExpr],
    input: LogicalOperator,
    next: &mut usize,
) -> Option<(LogicalOperator, usize)> {
    let source = &set[0];
    let (distinct_groups_index, distinct_aggregates_index) = (fresh(next), fresh(next));
    let mut distinct_groups: Vec<BoundExpr> = groups.to_vec();
    let mut distinct_aggregates: Vec<BoundAggregate> = Vec::new();
    let mut values: Vec<ColumnBinding> = Vec::with_capacity(source.children.len());
    for (child, key) in source.children.iter().zip(keys) {
        let mut value = ColumnBinding::new(distinct_groups_index, distinct_groups.len());
        if !equals(child, key) {
            value = ColumnBinding::new(distinct_aggregates_index, distinct_aggregates.len());
            distinct_aggregates.push(bind_aggregate("first", child.clone())?);
        }
        values.push(value);
        distinct_groups.push(key.clone());
    }
    let order_offset = distinct_groups.len();
    distinct_groups.extend(order.iter().cloned());
    // the filter stays a key, so that its arguments are still worked out and groups without its rows still are
    let filter_column = source.filter.as_ref().map(|filter| {
        distinct_groups.push(filter.clone());
        distinct_groups.len() - 1
    });
    let distinct = aggregate_operator(
        distinct_groups_index,
        distinct_aggregates_index,
        fresh(next),
        distinct_groups,
        distinct_aggregates,
        input,
    );
    let final_groups: Vec<BoundExpr> = groups
        .iter()
        .enumerate()
        .map(|(at, g)| column(ColumnBinding::new(distinct_groups_index, at), &g.return_type))
        .collect();
    let mut final_aggregates = Vec::with_capacity(set.len());
    for aggregate in set {
        // `CreateFinalAggregate`
        let mut result = aggregate.clone();
        result.distinct = false;
        result.distinct_key = None;
        result.distinct_order = Vec::new();
        result.children = aggregate
            .children
            .iter()
            .zip(&values)
            .map(|(child, value)| column(*value, &child.return_type))
            .collect();
        for (expr, _) in &mut result.order_by {
            let binding = match aggregate.children.iter().position(|c| equals(c, expr)) {
                Some(at) => values[at],
                None => ColumnBinding::new(
                    distinct_groups_index,
                    order_offset + order.iter().position(|o| equals(o, expr))?,
                ),
            };
            *expr = column(binding, &expr.return_type);
        }
        result.filter =
            filter_column.map(|at| column(ColumnBinding::new(distinct_groups_index, at), &LogicalType::BOOLEAN));
        final_aggregates.push(result);
    }
    let group_types: Vec<LogicalType> = groups.iter().map(|g| g.return_type.clone()).collect();
    let aggregate_types: Vec<LogicalType> = set.iter().map(|a| a.return_type.clone()).collect();
    let (final_group_index, final_aggregate_index) = (fresh(next), fresh(next));
    let final_aggregate = aggregate_operator(
        final_group_index,
        final_aggregate_index,
        fresh(next),
        final_groups,
        final_aggregates,
        distinct,
    );
    Some(branch_projection(
        final_aggregate,
        final_group_index,
        final_aggregate_index,
        &group_types,
        &aggregate_types,
        next,
    ))
}

/// `CreateRewriteBranch` of the frequency aggregates of one value: stage 1 groups by the groups and the value (and
/// the filter), with how many rows and the smallest sort key of each order; stage 2 groups by the groups and finishes
/// each aggregate over the values and their frequencies; a projection computes the results.
fn frequency_branch(
    groups: &[BoundExpr],
    aggregates: &[BoundAggregate],
    input: LogicalOperator,
    next: &mut usize,
) -> Option<(LogicalOperator, usize)> {
    let kinds: Vec<Frequency> = aggregates.iter().map(frequency_kind).collect::<Option<_>>()?;
    let first = &aggregates[0];
    let value = first.children[0].clone();
    let group_count = groups.len();
    // stage 1: the groups and the value (and the filter), with how many rows and the smallest sort key of the order
    let mut frequency_groups: Vec<BoundExpr> = groups.to_vec();
    frequency_groups.push(value.clone());
    let filter_column = first.filter.as_ref().map(|filter| {
        frequency_groups.push(filter.clone());
        frequency_groups.len() - 1
    });
    let mut frequency_aggregates: Vec<BoundAggregate> = Vec::new();
    let count_column = if first.distinct {
        None
    } else {
        let count_star = BuiltinFunctions::get().aggregate("count_star")?;
        frequency_aggregates.push(bind_aggregate_function(count_star, Vec::new(), None, false).ok()?);
        Some(0)
    };
    let (stage1_groups, stage1_aggregates) = (fresh(next), fresh(next));
    let (stage2_groups, stage2_aggregates) = (fresh(next), fresh(next));
    // the order of each mode that keeps it: the smallest sort key of the order among a value's rows
    let mut order_keys: Vec<Option<BoundExpr>> = Vec::with_capacity(aggregates.len());
    for (aggregate, kind) in aggregates.iter().zip(&kinds) {
        if *kind != Frequency::Mode || aggregate.order_by.is_empty() {
            order_keys.push(None);
            continue;
        }
        let key = ordered_sort_key(&aggregate.order_by)?;
        let min = bind_aggregate("min", key)?;
        let at = match frequency_aggregates.iter().position(|a| same_aggregate(a, &min)) {
            Some(at) => at,
            None => {
                frequency_aggregates.push(min);
                frequency_aggregates.len() - 1
            }
        };
        let ty = frequency_aggregates[at].return_type.clone();
        order_keys.push(Some(column(ColumnBinding::new(stage1_aggregates, at), &ty)));
    }
    // stage 2: the groups, with the finalize of each aggregate over the values and their frequencies
    let value_ref = column(ColumnBinding::new(stage1_groups, group_count), &value.return_type);
    let frequency = match count_column {
        Some(at) => column(ColumnBinding::new(stage1_aggregates, at), &LogicalType::BIGINT),
        None => BoundExpr::constant(Value::bigint(1)),
    };
    // all three skip NULLs
    let not_null = BoundExpr::new(
        BoundExprKind::Operator {
            op: BoundOperator::IsNotNull,
            children: vec![value_ref.clone()],
        },
        LogicalType::BOOLEAN,
    );
    let filter = match filter_column {
        Some(at) => BoundExpr::new(
            BoundExprKind::Conjunction {
                and: true,
                children: vec![
                    column(ColumnBinding::new(stage1_groups, at), &LogicalType::BOOLEAN),
                    not_null,
                ],
            },
            LogicalType::BOOLEAN,
        ),
        None => not_null,
    };
    let mut final_aggregates: Vec<BoundAggregate> = Vec::new();
    let mut results = Vec::with_capacity(aggregates.len());
    for ((aggregate, kind), order_key) in aggregates.iter().zip(&kinds).zip(order_keys) {
        let mut add = |bound: BoundAggregate| -> BoundExpr {
            let at = match final_aggregates.iter().position(|a| same_aggregate(a, &bound)) {
                Some(at) => at,
                None => {
                    final_aggregates.push(bound);
                    final_aggregates.len() - 1
                }
            };
            column(
                ColumnBinding::new(stage2_aggregates, at),
                &final_aggregates[at].return_type,
            )
        };
        let result = match kind {
            // `FinalizeHistogramRewrite`
            Frequency::Histogram => {
                let entry = crate::function::nested::bind_nested_function(
                    "row",
                    vec![String::new(), String::new()],
                    vec![
                        value_ref.clone(),
                        frequency.clone().cast_to(&LogicalType::UBIGINT, false),
                    ],
                )
                .ok()?;
                let list = bind_with_filter("list", vec![entry], &filter)?;
                let list = add(list);
                let sorted = bind_scalar("list_sort", vec![list])?;
                bind_scalar("map_from_entries", vec![sorted])?
            }
            // `FinalizeModeRewrite`: the most frequent value, the first of its order among equally frequent ones
            Frequency::Mode => match order_key {
                Some(order_key) => {
                    let key = crate::function::extras::bind_function(
                        "create_sort_key",
                        &[],
                        vec![
                            frequency.clone(),
                            BoundExpr::constant(Value::varchar("DESC NULLS LAST")),
                            order_key,
                            BoundExpr::constant(Value::varchar("ASC NULLS LAST")),
                        ],
                    )
                    .ok()?;
                    add(bind_with_filter("arg_min", vec![value_ref.clone(), key], &filter)?)
                }
                None => add(bind_with_filter(
                    "arg_max",
                    vec![value_ref.clone(), frequency.clone()],
                    &filter,
                )?),
            },
            // `FinalizeEntropyRewrite`: log2(n) - sum(f * log2(f)) / n, 0 without rows
            Frequency::Entropy => {
                let total = add(bind_with_filter("sum", vec![frequency.clone()], &filter)?);
                let log_frequency = bind_scalar("log2", vec![frequency.clone()])?;
                let weighted = bind_scalar("*", vec![frequency.clone(), log_frequency])?;
                let weighted = add(bind_with_filter("sum", vec![weighted], &filter)?);
                let log_total = bind_scalar("log2", vec![total.clone()])?;
                let normalized = bind_scalar("/", vec![weighted, total])?;
                let entropy = bind_scalar("-", vec![log_total, normalized])?;
                BoundExpr::new(
                    BoundExprKind::Operator {
                        op: BoundOperator::Coalesce,
                        children: vec![entropy, BoundExpr::constant(Value::double(0.0))],
                    },
                    LogicalType::DOUBLE,
                )
            }
        };
        if result.return_type != aggregate.return_type {
            return None;
        }
        results.push(result);
    }
    // the operators: stage 1 over the input, stage 2 over stage 1, the projection over stage 2
    let stage1 = aggregate_operator(
        stage1_groups,
        stage1_aggregates,
        fresh(next),
        frequency_groups,
        frequency_aggregates,
        input,
    );
    let stage2_group_refs: Vec<BoundExpr> = groups
        .iter()
        .enumerate()
        .map(|(at, g)| column(ColumnBinding::new(stage1_groups, at), &g.return_type))
        .collect();
    let stage2 = aggregate_operator(
        stage2_groups,
        stage2_aggregates,
        fresh(next),
        stage2_group_refs,
        final_aggregates,
        stage1,
    );
    let projection_index = fresh(next);
    let mut expressions = Vec::with_capacity(group_count + results.len());
    for (at, group) in groups.iter().enumerate() {
        expressions.push(column(ColumnBinding::new(stage2_groups, at), &group.return_type));
    }
    expressions.extend(results);
    Some((
        LogicalOperator::new(
            K::Projection {
                table_index: projection_index,
                expressions,
            },
            vec![stage2],
        ),
        projection_index,
    ))
}
