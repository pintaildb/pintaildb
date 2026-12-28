// Ported from cpp-baseline/src/planner/subquery/delim_join_cte_rewriter.cpp @ rust-port-baseline
//
//! `DelimJoinCTERewriter` (`delim_join_as_cte`): a flattened subquery's duplicate eliminated join
//! becomes a materialized CTE of its left side, `__pintaildb_delim_N`, around a CTE of the distinct
//! correlated values read from it, `__pintaildb_delim_dedup_N`, around a plain join of a reference to
//! the first with the right side, whose `DelimGet`s now read the second. The left side then runs
//! once, and the optimizer sees the subquery as joins it can rewrite: TPC-H Q2 reads `partsupp`
//! once, as `materialized_aggregate_reuse` computes the subquery from the CTE.
//!
//! `GeneratedDedupRefEliminator` then takes the references to the distinct values out of the right
//! side where a column there equals them: the join with them goes, or, below an aggregate when the
//! left side filters its rows, stays as a SEMI join that keeps the aggregate to those values.
//! `SingleJoinRHSIsDeduplicated` makes the SINGLE join an INNER one, or a LEFT one.
//!
//! This covers less than C++, and the delim joins it does not cover stay as they are, for the
//! deliminator: only SINGLE joins (scalar subqueries) whose right side, once rewritten, is grouped
//! by the correlated columns, in plans without subquery expressions left and of the operators
//! `supported` lists. The references it removes are bare `CteRef`s, not ones under a filter or a
//! projection, with conditions that are equalities. `GeneratedDomainJoinEliminator`,
//! `CTEFilterDependency` and the evidence side cases of marker joins are not ported.

use super::domain_keys::{equal_values_are_identical, is_looked_into, operator_casts_text};
use super::expression::{BoundExpr, BoundExprKind, BoundOperator, ColumnBinding};
use super::logical::{JoinCondition, LogicalOperator, LogicalOperatorKind as K};
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::types::LogicalType;
use pintaildb_parser::ast::{ComparisonOp, JoinType};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// `BindingReplacementGraph`: what a column the plan below no longer has is now.
type Map = HashMap<ColumnBinding, ColumnBinding>;

/// The plan cannot be rewritten after all.
struct Skip;

type Step<T> = Result<T, Skip>;

fn take_index(next_table_index: &mut usize) -> usize {
    let index = *next_table_index;
    *next_table_index += 1;
    index
}

/// `DelimJoinCTERewriter::Rewrite`. The plan's output keeps its columns in their places.
pub fn rewrite_delim_joins(plan: &mut LogicalOperator, next_table_index: &mut usize) {
    if !has_candidate(plan) || !supported(plan) {
        return;
    }
    let mut copy = plan.clone();
    let mut next = *next_table_index;
    let bindings = plan.column_bindings();
    let types = plan.types();
    let Ok(map) = visit(&mut copy, &mut next, false) else {
        return;
    };
    if copy.column_bindings() != bindings && wrap(&mut copy, &bindings, &types, &map, &mut next).is_err() {
        return;
    }
    *plan = copy;
    *next_table_index = next;
}

fn has_candidate(op: &LogicalOperator) -> bool {
    candidate(op) || op.children.iter().any(has_candidate)
}

/// The operators whose bindings this pass knows how to follow, without subquery expressions,
/// whose plans read columns of this one.
fn supported(op: &LogicalOperator) -> bool {
    let known = matches!(
        op.kind,
        K::Get { .. }
            | K::EmptyResult { .. }
            | K::DummyScan { .. }
            | K::ExpressionGet { .. }
            | K::Filter { .. }
            | K::Window { .. }
            | K::Aggregate { .. }
            | K::Order { .. }
            | K::TopN { .. }
            | K::Limit { .. }
            | K::Distinct { .. }
            | K::Union { .. }
            | K::ExceptIntersect { .. }
            | K::MaterializedCte { .. }
            | K::CteRef { .. }
            | K::DelimGet { .. }
            | K::DelimJoin { .. }
            | K::Projection { .. }
            | K::CrossProduct
            | K::Join { .. }
    );
    if !known {
        return false;
    }
    let mut own = LogicalOperator::new(op.kind.clone(), Vec::new());
    let mut subquery = false;
    for_each_expression(&mut own, &mut |expr| {
        expr.walk_mut(&mut |e| subquery |= matches!(e.kind, BoundExprKind::Subquery { .. }));
    });
    !subquery && op.children.iter().all(supported)
}

/// The expressions of this operator, its join conditions too.
fn for_each_expression(op: &mut LogicalOperator, f: &mut impl FnMut(&mut BoundExpr)) {
    for expr in op.expressions_mut() {
        f(expr);
    }
    if let K::Join { conditions, .. } | K::DelimJoin { conditions, .. } = &mut op.kind {
        for condition in conditions {
            f(&mut condition.left);
            f(&mut condition.right);
        }
    }
}

/// The columns of this operator's expressions that `map` has, replaced.
fn replace_bindings(op: &mut LogicalOperator, map: &Map) {
    for_each_expression(op, &mut |expr| {
        expr.walk_mut(&mut |e| {
            if let BoundExprKind::ColumnRef { binding, depth: 0 } = &mut e.kind
                && let Some(new) = map.get(binding)
            {
                *binding = *new;
            }
        })
    });
}

/// `BindingReplacementGraph::Merge` of a replacement made after those in `map`.
fn merge(map: &mut Map, later: Map) {
    for value in map.values_mut() {
        if let Some(new) = later.get(value) {
            *value = *new;
        }
    }
    map.extend(later);
}

/// Whether `op` reads child `at` through bindings rather than by position.
fn reads_by_binding(op: &LogicalOperator, at: usize) -> bool {
    match op.kind {
        K::Filter { .. }
        | K::Window { .. }
        | K::Aggregate { .. }
        | K::Order { .. }
        | K::TopN { .. }
        | K::Limit { .. }
        | K::Distinct { .. }
        | K::Projection { .. }
        | K::CrossProduct
        | K::Join { .. }
        | K::DelimJoin { .. } => true,
        K::MaterializedCte { .. } => at == 1,
        _ => false,
    }
}

/// `ColumnBindingRewrite::ApplyToChild` for an operator that reads `child` by position: a
/// projection puts the columns `bindings` were back in their places.
fn wrap(
    child: &mut LogicalOperator,
    bindings: &[ColumnBinding],
    types: &[LogicalType],
    map: &Map,
    next_table_index: &mut usize,
) -> Step<()> {
    let present: HashSet<ColumnBinding> = child.column_bindings().into_iter().collect();
    let expressions = bindings
        .iter()
        .zip(types)
        .map(|(binding, ty)| {
            let binding = map.get(binding).copied().unwrap_or(*binding);
            if present.contains(&binding) {
                Ok(BoundExpr::column_ref(binding, ty.clone(), ""))
            } else {
                Err(Skip)
            }
        })
        .collect::<Step<Vec<_>>>()?;
    let inner = std::mem::replace(child, LogicalOperator::new(K::CrossProduct, Vec::new()));
    *child = LogicalOperator::new(
        K::Projection {
            table_index: take_index(next_table_index),
            expressions,
        },
        vec![inner],
    );
    Ok(())
}

/// The column `expr` is, if it is a column of this query.
fn column_of(expr: &BoundExpr) -> Option<ColumnBinding> {
    match expr.kind {
        BoundExprKind::ColumnRef { binding, depth: 0 } => Some(binding),
        _ => None,
    }
}

fn split_conjunction(expr: BoundExpr, out: &mut Vec<BoundExpr>) {
    match expr.kind {
        BoundExprKind::Conjunction { and: true, children } => {
            for child in children {
                split_conjunction(child, out);
            }
        }
        _ => out.push(expr),
    }
}

fn conjunction_of(mut expressions: Vec<BoundExpr>) -> BoundExpr {
    if expressions.len() == 1 {
        return expressions.remove(0);
    }
    BoundExpr::new(
        BoundExprKind::Conjunction {
            and: true,
            children: expressions,
        },
        LogicalType::BOOLEAN,
    )
}

/// `AddFilterToOperator`.
fn add_filters(op: &mut LogicalOperator, mut filters: Vec<BoundExpr>) {
    if filters.is_empty() {
        return;
    }
    if let K::Filter { expressions } = &mut op.kind {
        expressions.append(&mut filters);
        return;
    }
    let child = std::mem::replace(op, LogicalOperator::new(K::CrossProduct, Vec::new()));
    *op = LogicalOperator::new(
        K::Filter {
            expressions: vec![conjunction_of(filters)],
        },
        vec![child],
    );
}

fn reads_only(expr: &BoundExpr, bindings: &HashSet<ColumnBinding>) -> bool {
    let mut only = true;
    let mut any = false;
    let mut expr = expr.clone();
    expr.walk_mut(&mut |e| match &e.kind {
        BoundExprKind::ColumnRef { binding, depth } => {
            any = true;
            only &= *depth == 0 && bindings.contains(binding);
        }
        BoundExprKind::Subquery { .. } => only = false,
        _ => {}
    });
    any && only && !expr.is_volatile()
}

fn reads_any(expr: &BoundExpr, bindings: &HashSet<ColumnBinding>) -> bool {
    let mut found = false;
    let mut expr = expr.clone();
    expr.walk_mut(&mut |e| {
        if let BoundExprKind::ColumnRef { binding, depth: 0 } = &e.kind {
            found |= bindings.contains(binding);
        }
    });
    found
}

/// A delim join this pass rewrites: a scalar subquery, correlated on columns of its left side.
fn candidate(op: &LogicalOperator) -> bool {
    let K::DelimJoin {
        join_type: JoinType::Single,
        conditions,
        predicate: None,
        mark_index: None,
        delim,
        ..
    } = &op.kind
    else {
        return false;
    };
    let left: HashSet<ColumnBinding> = op.children[0].column_bindings().into_iter().collect();
    let right: HashSet<ColumnBinding> = op.children[1].column_bindings().into_iter().collect();
    !conditions.is_empty()
        && conditions.iter().all(|c| {
            c.comparison == ComparisonOp::NotDistinctFrom
                && column_of(&c.left).is_some_and(|b| left.contains(&b))
                && column_of(&c.right).is_some_and(|b| right.contains(&b))
        })
        && count_delim_gets(&op.children[0], delim) == 0
        && count_delim_gets(&op.children[1], delim) > 0
}

fn count_delim_gets(op: &LogicalOperator, delim: &Arc<Mutex<ColumnDataCollection>>) -> usize {
    let own = matches!(&op.kind, K::DelimGet { delim: d, .. } if Arc::ptr_eq(d, delim));
    usize::from(own) + op.children.iter().map(|c| count_delim_gets(c, delim)).sum::<usize>()
}

/// `RewriteDelimJoinsToCTEs`, children first. `null_rejecting`: a filter right above `op` drops
/// the rows whose right side columns are NULL (`FilterNullRejectsDelimJoinRHS`).
fn visit(op: &mut LogicalOperator, next: &mut usize, null_rejecting: bool) -> Step<Map> {
    let mut null_rejecting = null_rejecting;
    let mut child_null_rejecting = false;
    if matches!(op.kind, K::Filter { .. }) && candidate(&op.children[0]) {
        let rejecting = filter_null_rejects(op);
        push_filters(op);
        if matches!(op.kind, K::DelimJoin { .. }) {
            null_rejecting = rejecting;
        } else {
            child_null_rejecting = rejecting;
        }
    }
    let mut result = Map::new();
    for at in 0..op.children.len() {
        let bindings = op.children[at].column_bindings();
        let types = op.children[at].types();
        let map = visit(&mut op.children[at], next, at == 0 && child_null_rejecting)?;
        if map.is_empty() {
            continue;
        }
        if reads_by_binding(op, at) {
            replace_bindings(op, &map);
            merge(&mut result, map);
        } else if op.children[at].column_bindings() != bindings {
            wrap(&mut op.children[at], &bindings, &types, &map, next)?;
        }
    }
    if candidate(op) {
        let map = materialize(op, next, null_rejecting)?;
        merge(&mut result, map);
    }
    Ok(result)
}

/// `FilterNullRejectsDelimJoinRHS`: a conjunct compares a column of the right side, so is not
/// true for NULL there.
fn filter_null_rejects(filter: &LogicalOperator) -> bool {
    let K::Filter { expressions } = &filter.kind else {
        return false;
    };
    let join = &filter.children[0];
    let right: HashSet<ColumnBinding> = join.children[1].column_bindings().into_iter().collect();
    let mut conjuncts = Vec::new();
    for expr in expressions {
        split_conjunction(expr.clone(), &mut conjuncts);
    }
    conjuncts.iter().any(|conjunct| match &conjunct.kind {
        BoundExprKind::Comparison { op, left, right: other } => {
            !matches!(op, ComparisonOp::NotDistinctFrom | ComparisonOp::DistinctFrom)
                && [left, other]
                    .iter()
                    .any(|side| column_of(side).is_some_and(|b| right.contains(&b)))
        }
        _ => false,
    })
}

/// `PushEligibleFilterExpressionsIntoDelimJoinInputs`: the conjuncts of the filter `op` over a
/// delim join that read only its left side go below it, so the CTE holds fewer rows.
fn push_filters(op: &mut LogicalOperator) {
    let K::Filter { expressions } = &mut op.kind else {
        return;
    };
    let left: HashSet<ColumnBinding> = op.children[0].children[0].column_bindings().into_iter().collect();
    let mut conjuncts = Vec::new();
    for expr in std::mem::take(expressions) {
        split_conjunction(expr, &mut conjuncts);
    }
    let (pushed, kept): (Vec<_>, Vec<_>) = conjuncts.into_iter().partition(|c| reads_only(c, &left));
    add_filters(&mut op.children[0].children[0], pushed);
    if kept.is_empty() {
        let child = op.children.remove(0);
        *op = child;
    } else {
        *expressions = kept;
    }
}

/// `HasSelection`: the left side drops rows, so the domain is not every value.
fn has_selection(op: &LogicalOperator) -> bool {
    let own = match &op.kind {
        K::Get { filters, .. } => filters.iter().any(|f| {
            !matches!(
                f.kind,
                BoundExprKind::Operator {
                    op: BoundOperator::IsNotNull,
                    ..
                }
            )
        }),
        K::Filter { expressions } => {
            let mut conjuncts = Vec::new();
            for expr in expressions {
                split_conjunction(expr.clone(), &mut conjuncts);
            }
            conjuncts.iter().any(|c| !is_column_equality(c))
        }
        _ => false,
    };
    own || op.children.iter().any(has_selection)
}

/// `IsNonSelectiveJoinPredicate`: an equality of two columns.
fn is_column_equality(expr: &BoundExpr) -> bool {
    matches!(
        &expr.kind,
        BoundExprKind::Comparison { op: ComparisonOp::Equal | ComparisonOp::NotDistinctFrom, left, right }
            if column_of(left).is_some() && column_of(right).is_some()
    )
}

/// `MaterializeDelimJoinAsCTE`. Leaves `op` as it is where the right side does not come out
/// grouped by the correlated columns.
fn materialize(op: &mut LogicalOperator, next: &mut usize, null_rejecting: bool) -> Step<Map> {
    let K::DelimJoin { conditions, delim, .. } = &op.kind else {
        return Ok(Map::new());
    };
    let mut conditions = conditions.clone();
    let delim = delim.clone();
    let dedup_types: Vec<LogicalType> = conditions.iter().map(|c| c.left.return_type.clone()).collect();
    let dedup_cte_index = *next;
    let mut rewrite_next = *next + 1;
    let dedup_data = Arc::new(Mutex::new(ColumnDataCollection::new(dedup_types.clone())));

    // `RewriteDelimScanReferences`
    let mut right = op.children[1].clone();
    replace_delim_gets(&mut right, &delim, dedup_cte_index, &dedup_data);
    let preserve = has_selection(&op.children[0]);
    if !can_eliminate(&right, &right, dedup_cte_index, preserve) {
        return Ok(Map::new());
    }
    let mut eliminator = Eliminator {
        dedup_cte_index,
        preserve,
        next: &mut rewrite_next,
    };
    let Ok(right_map) = eliminator.rewrite(&mut right, false) else {
        return Ok(Map::new());
    };
    for condition in &mut conditions {
        condition.right.walk_mut(&mut |e| {
            if let BoundExprKind::ColumnRef { binding, depth: 0 } = &mut e.kind
                && let Some(new) = right_map.get(binding)
            {
                *binding = *new;
            }
        });
    }
    if !deduplicated(&right, &conditions) {
        return Ok(Map::new());
    }
    *next = rewrite_next;
    let join_type = if null_rejecting {
        JoinType::Inner
    } else {
        JoinType::Left
    };
    let left = op.children.remove(0);
    if count_dedup_refs(&right, dedup_cte_index) == 0 {
        *op = LogicalOperator::new(
            K::Join {
                join_type,
                conditions,
                predicate: None,
                algorithm: Default::default(),
                error_on_multiple_rows: false,
            },
            vec![left, right],
        );
        return Ok(right_map);
    }

    let left_bindings = left.column_bindings();
    let left_types = left.types();
    let names: Vec<String> = (0..left_types.len())
        .map(|i| format!("__pintaildb_delim_col_{i}"))
        .collect();
    let cte_index = take_index(next);
    let cte_data = Arc::new(Mutex::new(ColumnDataCollection::new(left_types.clone())));
    let cte_source = LogicalOperator::new(
        K::Projection {
            table_index: take_index(next),
            expressions: left_bindings
                .iter()
                .zip(&left_types)
                .map(|(binding, ty)| BoundExpr::column_ref(*binding, ty.clone(), ""))
                .collect(),
        },
        vec![left],
    );
    let cte_ref = |table_index: usize| {
        LogicalOperator::new(
            K::CteRef {
                table_index,
                cte_index,
                types: left_types.clone(),
                names: names.clone(),
                data: cte_data.clone(),
            },
            Vec::new(),
        )
    };
    let left_ref_index = take_index(next);
    let mut map: Map = left_bindings
        .iter()
        .enumerate()
        .map(|(i, binding)| (*binding, ColumnBinding::new(left_ref_index, i)))
        .collect();
    let mut groups = Vec::with_capacity(conditions.len());
    let dedup_child_index = take_index(next);
    for condition in &mut conditions {
        let Some(at) = column_of(&condition.left).and_then(|b| left_bindings.iter().position(|l| *l == b)) else {
            return Err(Skip);
        };
        let binding = ColumnBinding::new(left_ref_index, at);
        groups.push(BoundExpr::column_ref(
            ColumnBinding::new(dedup_child_index, at),
            condition.left.return_type.clone(),
            condition.left.alias.clone(),
        ));
        condition.left = BoundExpr::column_ref(
            binding,
            condition.left.return_type.clone(),
            condition.left.alias.clone(),
        );
    }
    let dedup = LogicalOperator::new(
        K::Aggregate {
            group_index: take_index(next),
            aggregate_index: take_index(next),
            groupings_index: take_index(next),
            grouping_sets: vec![(0..groups.len()).collect::<BTreeSet<_>>()],
            groups,
            aggregates: Vec::new(),
            grouping_functions: Vec::new(),
            perfect_hash: None,
            domain_cap: None,
        },
        vec![cte_ref(dedup_child_index)],
    );
    let consumer = LogicalOperator::new(
        K::Join {
            join_type,
            conditions,
            predicate: None,
            algorithm: Default::default(),
            error_on_multiple_rows: false,
        },
        vec![cte_ref(left_ref_index), right],
    );
    // `CreateIdentityProjection`: the CTE's output is not the columns of its readers, which pruning renumbers
    let consumer_bindings = consumer.column_bindings();
    let consumer_types = consumer.types();
    let projection_index = take_index(next);
    let consumer_map: Map = consumer_bindings
        .iter()
        .enumerate()
        .map(|(i, binding)| (*binding, ColumnBinding::new(projection_index, i)))
        .collect();
    let consumer = LogicalOperator::new(
        K::Projection {
            table_index: projection_index,
            expressions: consumer_bindings
                .iter()
                .zip(consumer_types)
                .map(|(binding, ty)| BoundExpr::column_ref(*binding, ty, ""))
                .collect(),
        },
        vec![consumer],
    );
    let dedup_cte = LogicalOperator::new(
        K::MaterializedCte {
            name: format!("__pintaildb_delim_dedup_{dedup_cte_index}"),
            table_index: dedup_cte_index,
            data: dedup_data,
            always: false,
            never: false,
        },
        vec![dedup, consumer],
    );
    *op = LogicalOperator::new(
        K::MaterializedCte {
            name: format!("__pintaildb_delim_{cte_index}"),
            table_index: cte_index,
            data: cte_data,
            always: false,
            never: false,
        },
        vec![cte_source, dedup_cte],
    );
    merge(&mut map, right_map);
    merge(&mut map, consumer_map);
    Ok(map)
}

/// `RewriteDelimScanReferences`: the `DelimGet`s of `delim` read the CTE `cte_index`, with the
/// same columns.
fn replace_delim_gets(
    op: &mut LogicalOperator,
    delim: &Arc<Mutex<ColumnDataCollection>>,
    cte_index: usize,
    data: &Arc<Mutex<ColumnDataCollection>>,
) {
    if let K::DelimGet {
        table_index,
        types,
        delim: d,
    } = &op.kind
        && Arc::ptr_eq(d, delim)
    {
        let names = (0..types.len())
            .map(|i| format!("__pintaildb_delim_dedup_col_{i}"))
            .collect();
        op.kind = K::CteRef {
            table_index: *table_index,
            cte_index,
            types: types.clone(),
            names,
            data: data.clone(),
        };
        return;
    }
    for child in &mut op.children {
        replace_delim_gets(child, delim, cte_index, data);
    }
}

/// Whether the columns of `plan` that equal the distinct values below `op` can stand for them, and nothing above fails
/// for the rows that only the join with them drops. With `preserve` that join stays as a SEMI join.
fn can_eliminate(plan: &LogicalOperator, op: &LogicalOperator, dedup_cte_index: usize, preserve: bool) -> bool {
    if let K::CteRef {
        cte_index,
        table_index,
        types,
        ..
    } = &op.kind
        && *cte_index == dedup_cte_index
    {
        return types.iter().enumerate().all(|(index, ty)| {
            equal_values_are_identical(ty) || !is_looked_into(plan, ColumnBinding::new(*table_index, index))
        });
    }
    let above_join = op
        .children
        .iter()
        .any(|child| count_dedup_refs(child, dedup_cte_index) > 0 && !matches!(child.kind, K::CteRef { .. }));
    !(above_join && !preserve && operator_casts_text(op))
        && op
            .children
            .iter()
            .all(|child| can_eliminate(plan, child, dedup_cte_index, preserve))
}

fn count_dedup_refs(op: &LogicalOperator, dedup_cte_index: usize) -> usize {
    let own = matches!(op.kind, K::CteRef { cte_index, .. } if cte_index == dedup_cte_index);
    usize::from(own)
        + op.children
            .iter()
            .map(|c| count_dedup_refs(c, dedup_cte_index))
            .sum::<usize>()
}

/// `SingleJoinRHSIsDeduplicated`: the right side is an aggregate grouped by exactly the columns
/// the conditions compare, so each left row matches at most one row.
fn deduplicated(right: &LogicalOperator, conditions: &[JoinCondition]) -> bool {
    let Some(mut keys) = conditions
        .iter()
        .map(|c| column_of(&c.right))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let mut op = right;
    loop {
        match &op.kind {
            K::Aggregate {
                group_index,
                groups,
                grouping_sets,
                grouping_functions,
                ..
            } => {
                return grouping_functions.is_empty()
                    && grouping_sets.len() <= 1
                    && !groups.is_empty()
                    && (0..groups.len()).all(|i| keys.contains(&ColumnBinding::new(*group_index, i)));
            }
            K::Projection {
                table_index,
                expressions,
            } => {
                for key in &mut keys {
                    if key.table_index != *table_index {
                        return false;
                    }
                    let Some(input) = expressions.get(key.column_index).and_then(column_of) else {
                        return false;
                    };
                    *key = input;
                }
            }
            K::Filter { .. } => {}
            _ => return false,
        }
        op = &op.children[0];
    }
}

/// `GeneratedDedupRefEliminator`.
struct Eliminator<'a> {
    dedup_cte_index: usize,
    /// `preserve_selected_domain`
    preserve: bool,
    next: &'a mut usize,
}

/// A side of a join or a cross product that is a reference to the distinct values.
struct DedupRef {
    at: usize,
    table_index: usize,
    count: usize,
}

impl Eliminator<'_> {
    fn dedup_ref(&self, op: &LogicalOperator) -> Option<DedupRef> {
        let found = |at: usize| match &op.children[at].kind {
            K::CteRef {
                table_index,
                cte_index,
                types,
                ..
            } if *cte_index == self.dedup_cte_index => Some(DedupRef {
                at,
                table_index: *table_index,
                count: types.len(),
            }),
            _ => None,
        };
        if op.children.len() != 2 {
            return None;
        }
        match (found(0), found(1)) {
            (Some(r), None) | (None, Some(r)) => Some(r),
            _ => None,
        }
    }

    /// `RewriteSubtree`.
    fn rewrite(&mut self, op: &mut LogicalOperator, under_aggregate: bool) -> Step<Map> {
        let mut result = Map::new();
        let child_under_aggregate = under_aggregate || matches!(op.kind, K::Aggregate { .. });
        // a delim join left for the deliminator: only its left side is this one's
        let children = if matches!(op.kind, K::DelimJoin { .. }) {
            1
        } else {
            op.children.len()
        };
        for at in 0..children {
            let bindings = op.children[at].column_bindings();
            let types = op.children[at].types();
            let map = self.rewrite(&mut op.children[at], child_under_aggregate)?;
            if map.is_empty() {
                continue;
            }
            if reads_by_binding(op, at) {
                replace_bindings(op, &map);
                merge(&mut result, map);
            } else if op.children[at].column_bindings() != bindings {
                wrap(&mut op.children[at], &bindings, &types, &map, self.next)?;
            }
        }
        let semi = self.preserve && under_aggregate;
        let local = match op.kind {
            K::Join { .. } if semi => self.join_as_semi(op),
            K::Join { .. } => self.remove_join(op),
            K::Filter { .. } if matches!(op.children[0].kind, K::CrossProduct) => self.filter_cross_product(op, semi),
            _ => None,
        };
        if let Some(map) = local {
            merge(&mut result, map);
        }
        Ok(result)
    }

    /// The conditions of a join with `dedup`, each an equality of one of its columns with a
    /// column of the other side, all of its columns once: what each of its columns becomes, and
    /// which conditions compared with `=`, which drops NULLs.
    fn match_conditions<'c>(
        dedup: &DedupRef,
        conditions: impl Iterator<Item = (ComparisonOp, &'c BoundExpr, &'c BoundExpr)>,
    ) -> Option<(Map, Vec<ColumnBinding>)> {
        let mut map = Map::new();
        let mut not_null = Vec::new();
        for (comparison, left, right) in conditions {
            if !matches!(comparison, ComparisonOp::Equal | ComparisonOp::NotDistinctFrom) {
                return None;
            }
            let (left, right) = (column_of(left)?, column_of(right)?);
            let (generated, other) = match (
                left.table_index == dedup.table_index,
                right.table_index == dedup.table_index,
            ) {
                (true, false) => (left, right),
                (false, true) => (right, left),
                _ => return None,
            };
            if map.insert(generated, other).is_some() {
                return None;
            }
            if comparison == ComparisonOp::Equal {
                not_null.push(other);
            }
        }
        (map.len() == dedup.count).then_some((map, not_null))
    }

    /// `RemoveJoin`: an INNER join with the distinct values, or a SEMI join with them on the right,
    /// is its other side, where the columns it compares are not NULL.
    fn remove_join(&mut self, op: &mut LogicalOperator) -> Option<Map> {
        let dedup = self.dedup_ref(op)?;
        let K::Join {
            join_type,
            conditions,
            predicate: None,
            ..
        } = &op.kind
        else {
            return None;
        };
        if !(*join_type == JoinType::Inner || (*join_type == JoinType::Semi && dedup.at == 1)) {
            return None;
        }
        let (map, not_null) =
            Self::match_conditions(&dedup, conditions.iter().map(|c| (c.comparison, &c.left, &c.right)))?;
        let filters = not_null_filters(&op.children[1 - dedup.at], &not_null)?;
        let mut other = op.children.swap_remove(1 - dedup.at);
        add_filters(&mut other, filters);
        *op = other;
        Some(map)
    }

    /// `PreserveJoinAsSemi`: the join with the distinct values becomes a SEMI join with them, which
    /// keeps the rows to them.
    fn join_as_semi(&mut self, op: &mut LogicalOperator) -> Option<Map> {
        let dedup = self.dedup_ref(op)?;
        let K::Join {
            join_type,
            conditions,
            predicate: None,
            ..
        } = &mut op.kind
        else {
            return None;
        };
        if !(*join_type == JoinType::Inner || (*join_type == JoinType::Semi && dedup.at == 1)) {
            return None;
        }
        let (map, _) = Self::match_conditions(&dedup, conditions.iter().map(|c| (c.comparison, &c.left, &c.right)))?;
        let semi_conditions = semi_conditions(&map, conditions.iter().map(|c| (c.comparison, &c.left, &c.right)));
        *join_type = JoinType::Semi;
        *conditions = semi_conditions;
        if dedup.at == 0 {
            op.children.swap(0, 1);
        }
        Some(map)
    }

    /// `RemoveFilterCrossProduct`, or `PreserveFilterCrossProductAsSemi` for `semi`: a filter over
    /// a cross product with the distinct values whose conjuncts compare all of their columns.
    fn filter_cross_product(&mut self, op: &mut LogicalOperator, semi: bool) -> Option<Map> {
        let dedup = self.dedup_ref(&op.children[0])?;
        let K::Filter { expressions } = &op.kind else {
            return None;
        };
        let mut conjuncts = Vec::new();
        for expr in expressions {
            split_conjunction(expr.clone(), &mut conjuncts);
        }
        let generated: HashSet<ColumnBinding> = (0..dedup.count)
            .map(|i| ColumnBinding::new(dedup.table_index, i))
            .collect();
        let is_condition = |expr: &BoundExpr| match &expr.kind {
            BoundExprKind::Comparison { op, left, right } => {
                matches!(op, ComparisonOp::Equal | ComparisonOp::NotDistinctFrom)
                    && match (column_of(left), column_of(right)) {
                        (Some(left), Some(right)) => generated.contains(&left) != generated.contains(&right),
                        _ => false,
                    }
            }
            _ => false,
        };
        let (matched, rest): (Vec<_>, Vec<_>) = conjuncts.into_iter().partition(|c| is_condition(c));
        if rest.iter().any(|c| reads_any(c, &generated)) {
            return None;
        }
        let comparisons = || {
            matched.iter().map(|c| match &c.kind {
                BoundExprKind::Comparison { op, left, right } => (*op, &**left, &**right),
                _ => unreachable!(),
            })
        };
        let (map, not_null) = Self::match_conditions(&dedup, comparisons())?;
        let not_null = not_null_filters(&op.children[0].children[1 - dedup.at], &not_null)?;
        let mut cross_product = op.children.remove(0);
        let replacement = if semi {
            let conditions = semi_conditions(&map, comparisons());
            let generated_side = cross_product.children.swap_remove(dedup.at);
            let other = cross_product.children.remove(0);
            let mut join = LogicalOperator::new(
                K::Join {
                    join_type: JoinType::Semi,
                    conditions,
                    predicate: None,
                    algorithm: Default::default(),
                    error_on_multiple_rows: false,
                },
                vec![other, generated_side],
            );
            add_filters(&mut join, rest);
            join
        } else {
            let mut other = cross_product.children.swap_remove(1 - dedup.at);
            let mut filters = rest;
            filters.extend(not_null);
            add_filters(&mut other, filters);
            other
        };
        *op = replacement;
        Some(map)
    }
}

/// The conditions of a SEMI join of the other side with the distinct values, on the right.
fn semi_conditions<'c>(
    map: &Map,
    comparisons: impl Iterator<Item = (ComparisonOp, &'c BoundExpr, &'c BoundExpr)>,
) -> Vec<JoinCondition> {
    comparisons
        .map(|(comparison, left, right)| {
            let (generated, other) = if column_of(left).is_some_and(|b| map.contains_key(&b)) {
                (left, right)
            } else {
                (right, left)
            };
            JoinCondition {
                left: other.clone(),
                right: generated.clone(),
                comparison,
                filter: None,
                bound: None,
            }
        })
        .collect()
}

/// `column IS NOT NULL` for each of `columns` of `op`.
fn not_null_filters(op: &LogicalOperator, columns: &[ColumnBinding]) -> Option<Vec<BoundExpr>> {
    let bindings = op.column_bindings();
    let types = op.types();
    columns
        .iter()
        .map(|column| {
            let at = bindings.iter().position(|b| b == column)?;
            Some(BoundExpr::new(
                BoundExprKind::Operator {
                    op: BoundOperator::IsNotNull,
                    children: vec![BoundExpr::column_ref(*column, types[at].clone(), "")],
                },
                LogicalType::BOOLEAN,
            ))
        })
        .collect()
}
