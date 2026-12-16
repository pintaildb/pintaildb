// Ported from cpp-baseline/src/execution/physical_plan/plan_asof_join.cpp @ rust-port-baseline
//
//! `PhysicalPlanGenerator::PlanAsOfLoopJoin`: an ASOF join of a small left side, or one with a predicate besides its
//! comparisons, as a nested loop join of the right side with the left one numbered by a streaming `row_number`, whose
//! matches an aggregate on that number narrows to the best one for each left row:
//!
//! ```text
//!   ∏ * \ pk
//!   |
//!   Γ pk; first(P), arg_max_null(B, comp)
//!   |
//!   ∏ *, comp: the right side of the inequality
//!   |
//!   ⨝ (inverse join type)
//!  / \
//! B   W pk: row_number
//!     |
//!     P
//! ```
//!
//! Whether a join is planned so needs the estimate of its left side, which reads the bindings of the plan, while the
//! operators are built of positions as C++ builds physical operators. So [`choose`] decides for the joins of a plan
//! before its bindings are resolved, and [`rewrite`] replaces those it chose once they are.

use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind, BoundWindow, WindowFunction};
use crate::planner::logical::{JoinAlgorithm, JoinCondition, LogicalOperator, LogicalOperatorKind};
use pintaildb_common::sort_key::OrderModifiers;
use pintaildb_common::types::{LogicalType, PhysicalType};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_parser::ast::JoinType;
use pintaildb_parser::ast::{ComparisonOp, WindowBoundary, WindowExclude};

/// What [`choose`] decided for an ASOF join, in the order [`rewrite`] meets them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsOfPlan {
    /// the ASOF join operator
    Sorted,
    /// the nested loop join, if its conditions allow it
    Loop,
}

/// The ASOF joins of `plan`, children first, as [`rewrite`] visits them.
fn visit_asof<'a>(op: &'a LogicalOperator, found: &mut Vec<&'a LogicalOperator>) {
    for child in &op.children {
        visit_asof(child, found);
    }
    if matches!(op.kind, LogicalOperatorKind::AsOfJoin { .. }) {
        found.push(op);
    }
}

/// `PlanAsOfJoin`: the plan of each ASOF join of `plan`. A predicate besides the comparisons takes the loop join,
/// as the ASOF operator evaluates only those; so does a left side estimated at fewer than `threshold` rows
/// (`asof_loop_join_threshold`), unless `force_sorted` (`debug_asof_iejoin`).
pub fn choose(plan: &LogicalOperator, threshold: u64, force_sorted: bool) -> Vec<AsOfPlan> {
    let mut joins = Vec::new();
    visit_asof(plan, &mut joins);
    joins
        .into_iter()
        .map(|join| {
            let LogicalOperatorKind::AsOfJoin { predicate, .. } = &join.kind else {
                unreachable!("an ASOF join")
            };
            if predicate.is_some() {
                return AsOfPlan::Loop;
            }
            if force_sorted {
                return AsOfPlan::Sorted;
            }
            let left = crate::optimizer::join_order::estimated_cardinality(&join.children[0]);
            if left < threshold {
                AsOfPlan::Loop
            } else {
                AsOfPlan::Sorted
            }
        })
        .collect()
}

/// Replaces the ASOF joins of `plan`, whose bindings are resolved, that `plans` says to plan as loop joins, in the
/// order of [`choose`]. One with a predicate that the loop join cannot take is an error, as the ASOF operator would
/// leave the predicate out.
pub fn rewrite(plan: &mut LogicalOperator, plans: &[AsOfPlan]) -> Result<()> {
    let mut at = 0;
    rewrite_at(plan, plans, &mut at)
}

fn rewrite_at(op: &mut LogicalOperator, plans: &[AsOfPlan], at: &mut usize) -> Result<()> {
    for child in &mut op.children {
        rewrite_at(child, plans, at)?;
    }
    let LogicalOperatorKind::AsOfJoin { predicate, .. } = &op.kind else {
        return Ok(());
    };
    let plan = plans.get(*at).copied().unwrap_or(AsOfPlan::Sorted);
    *at += 1;
    if plan == AsOfPlan::Sorted {
        return Ok(());
    }
    let has_predicate = predicate.is_some();
    match loop_join(op) {
        Some(planned) => *op = planned,
        None if has_predicate => {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "Unsupported ASOF JOIN: the join predicate cannot be evaluated together with these join conditions",
            ));
        }
        None => {}
    }
    Ok(())
}

/// `PhysicalNestedLoopJoin::IsSupported` of the comparisons of an ASOF join: none of nested values.
fn comparable(ty: &LogicalType) -> bool {
    !matches!(
        ty.physical_type(),
        PhysicalType::Struct | PhysicalType::List | PhysicalType::Array
    )
}

/// The reference to column `index` of type `ty`.
fn reference(index: usize, ty: &LogicalType) -> BoundExpr {
    BoundExpr::new(BoundExprKind::Reference(index), ty.clone())
}

fn aggregate(name: &str, children: Vec<BoundExpr>) -> Option<BoundAggregate> {
    let set = crate::function::BuiltinFunctions::get().aggregate(name)?;
    let bound = crate::function::binder::bind_aggregate_function_unpacked(set, children, None, false).ok()?;
    // the arguments must stay references to the columns (`HasOnlyReferenceChildren`)
    bound
        .children
        .iter()
        .all(|c| matches!(c.kind, BoundExprKind::Reference(_)))
        .then_some(bound)
}

/// `PlanAsOfLoopJoin` of the resolved ASOF join `op`, or `None` where the loop join cannot do it.
fn loop_join(op: &LogicalOperator) -> Option<LogicalOperator> {
    let LogicalOperatorKind::AsOfJoin {
        join_type,
        conditions,
        left,
        op: inequality,
        right,
        predicate,
    } = &op.kind
    else {
        return None;
    };
    // a RIGHT or FULL ASOF join gives all of the right side, which the aggregate would have to group
    let inverse = match join_type {
        JoinType::Inner => JoinType::Inner,
        JoinType::Left => JoinType::Right,
        _ => return None,
    };
    if !conditions.iter().all(|c| comparable(&c.left.return_type)) || !comparable(&left.return_type) {
        return None;
    }
    let arg_best = match inequality {
        ComparisonOp::GreaterThan | ComparisonOp::GreaterThanOrEqual => "arg_max_null",
        ComparisonOp::LessThan | ComparisonOp::LessThanOrEqual => "arg_min_null",
        _ => return None,
    };
    let probe = &op.children[0];
    let build = &op.children[1];
    let probe_types = probe.types();
    let build_types = build.types();
    let (probe_width, build_width) = (probe_types.len(), build_types.len());
    let pk_type = LogicalType::BIGINT;

    // the conditions with the sides swapped: the right side of the ASOF join is the left of the loop join
    let mut join_conditions: Vec<JoinCondition> = conditions
        .iter()
        .map(|c| JoinCondition {
            left: c.right.clone(),
            right: c.left.clone(),
            comparison: crate::optimizer::range_joins::flip(c.comparison),
            filter: None,
            bound: None,
        })
        .collect();
    join_conditions.push(JoinCondition {
        left: right.clone(),
        right: left.clone(),
        comparison: crate::optimizer::range_joins::flip(*inequality),
        filter: None,
        bound: None,
    });
    // the predicate read the left side then the right one: now the right one comes first
    let join_predicate = predicate.clone().map(|mut predicate| {
        predicate.walk_mut(&mut |e| {
            if let BoundExprKind::Reference(index) = &mut e.kind {
                *index = if *index < probe_width {
                    *index + build_width
                } else {
                    *index - probe_width
                };
            }
        });
        predicate
    });

    // the columns of the join: the right side, the left side, its row number
    let mut join_types = build_types.clone();
    join_types.extend(probe_types.iter().cloned());
    join_types.push(pk_type.clone());

    // the aggregates first, so that nothing is built where one does not bind
    let mut aggregates = Vec::with_capacity(probe_width + build_width);
    for (i, ty) in probe_types.iter().enumerate() {
        aggregates.push(aggregate("first", vec![reference(build_width + i, ty)])?);
    }
    // the right side of the inequality, which orders the matches of a left row, is computed after the join
    let comp = reference(join_types.len(), &right.return_type);
    for (i, ty) in build_types.iter().enumerate() {
        aggregates.push(aggregate(arg_best, vec![reference(i, ty), comp.clone()])?);
    }
    if aggregates
        .iter()
        .zip(probe_types.iter().chain(&build_types))
        .any(|(a, ty)| &a.return_type != ty)
    {
        return None;
    }

    // a key for each left row, to group its matches by
    let row_number = BoundWindow {
        function: WindowFunction::RowNumber,
        aggregate: None,
        return_type: pk_type.clone(),
        children: Vec::new(),
        filter: None,
        distinct: false,
        ignore_nulls: false,
        partitions: Vec::new(),
        orders: Vec::<(BoundExpr, OrderModifiers)>::new(),
        arg_orders: Vec::new(),
        start: WindowBoundary::UnboundedPreceding,
        end: WindowBoundary::CurrentRowRows,
        start_expr: None,
        end_expr: None,
        exclude: WindowExclude::NoOther,
    };
    let window = LogicalOperator::new(
        LogicalOperatorKind::Window {
            table_index: 0,
            windows: vec![row_number],
        },
        vec![probe.clone()],
    );
    let join = LogicalOperator::new(
        LogicalOperatorKind::Join {
            join_type: inverse,
            conditions: join_conditions,
            predicate: join_predicate,
            algorithm: JoinAlgorithm::NestedLoop,
            error_on_multiple_rows: false,
        },
        vec![build.clone(), window],
    );
    // the columns of the join and the right side of the inequality, which reads the right side at the same places
    let mut computed: Vec<BoundExpr> = join_types.iter().enumerate().map(|(i, ty)| reference(i, ty)).collect();
    computed.push(right.clone());
    let compared = LogicalOperator::new(
        LogicalOperatorKind::Projection {
            table_index: 0,
            expressions: computed,
        },
        vec![join],
    );
    let grouped = LogicalOperator::new(
        LogicalOperatorKind::Aggregate {
            group_index: 0,
            aggregate_index: 0,
            groupings_index: 0,
            groups: vec![reference(join_types.len() - 1, &pk_type)],
            aggregates,
            grouping_sets: Vec::new(),
            grouping_functions: Vec::new(),
            perfect_hash: None,
            domain_cap: None,
        },
        vec![compared],
    );
    // the columns of the ASOF join, without the key
    let expressions = probe_types
        .iter()
        .chain(&build_types)
        .enumerate()
        .map(|(i, ty)| reference(i + 1, ty))
        .collect();
    Some(LogicalOperator::new(
        LogicalOperatorKind::Projection {
            table_index: 0,
            expressions,
        },
        vec![grouped],
    ))
}
