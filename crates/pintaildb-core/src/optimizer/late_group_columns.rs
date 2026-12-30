//! A Top-N over a GROUP BY of a key and other columns of the key's table groups by the key alone, and reads the other
//! columns for the rows it keeps (TPC-H Q10):
//!
//! ```sql
//! SELECT c_custkey, c_name, c_comment, sum(o_totalprice) AS total FROM customer JOIN orders ON c_custkey = o_custkey
//! GROUP BY c_custkey, c_name, c_comment ORDER BY total DESC LIMIT 20
//! ```
//!
//! The orders are grouped by `o_custkey`, each group finds its customer, whose `rowid` goes along with it, and the 20
//! rows that are left read `c_name` and `c_comment` by that. A group has one customer only if no two of them share a
//! `c_custkey`, so this needs a proof ([`unique_columns`]): without one the plan stays as it is.

use super::common_subplan::max_table_index;
use super::join_order::{estimated_cardinality, relation_stats};
use super::late_materialization::get_or_insert_row_id;
use super::partial_aggregate_pushdown::{
    aggregate_operator, arguments_can_fail, column_of, contains_delim_get, expression_tables,
    fuse_intervening_projections, placeholder,
};
use super::unique_columns;
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{
    BoundOrderByNode, COLUMN_IDENTIFIER_ROW_ID, JoinCondition, LogicalOperator, LogicalOperatorKind as K,
};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_parser::ast::{ComparisonOp, JoinType};
use std::collections::{HashMap, HashSet};

/// The fewest rows that are worth it, as estimated.
const MIN_ROWS: f64 = 2048.0;
/// The most rows of the table with the key for each row to group: telling that the key is unique reads it whole.
const MAX_TABLE_ROWS_PER_ROW: f64 = 2.0;
/// The fewest rows to group that find a row of the key's table: the others are grouped for nothing.
const MIN_JOIN_RETENTION: f64 = 0.7;
/// The fewest distinct values per row, as estimated, of a column that is read to tell whether it is unique.
const MIN_DISTINCT: f64 = 0.8;

/// Rewrites what it can of `plan`, for a LIMIT of at most `max_rows`, with `bytes` of memory to tell what is unique.
pub(super) fn optimize(plan: &mut LogicalOperator, max_rows: u64, bytes: usize) {
    if let Some(rewritten) = rewrite(plan, max_rows, bytes) {
        *plan = rewritten;
        return;
    }
    for child in &mut plan.children {
        optimize(child, max_rows, bytes);
    }
}

/// The columns of a table with the key that are read late.
struct Late {
    /// the table's index in the plan
    table: usize,
    /// by the position of their group, their position in the scan
    columns: Vec<(usize, usize)>,
}

fn rewrite(op: &LogicalOperator, max_rows: u64, bytes: usize) -> Option<LogicalOperator> {
    let K::Limit {
        limit: Some(limit),
        offset,
        failure: None,
    } = &op.kind
    else {
        return None;
    };
    let kept = limit.checked_add(*offset).filter(|&kept| kept <= max_rows)?;
    let order = &op.children[0];
    let K::Order { orders } = &order.kind else {
        return None;
    };
    let projection = &order.children[0];
    let K::Projection {
        table_index: projection_index,
        expressions,
    } = &projection.kind
    else {
        return None;
    };
    if !matches!(projection.children[0].kind, K::Aggregate { .. }) || order.is_volatile() || has_subquery(order) {
        return None;
    }
    let mut aggregate = projection.children[0].clone();
    fuse_intervening_projections(&mut aggregate);
    let K::Aggregate {
        group_index,
        aggregate_index,
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        ..
    } = &aggregate.kind
    else {
        unreachable!("checked above")
    };
    if grouping_sets.len() > 1 || !grouping_functions.is_empty() || !aggregates.iter().all(in_any_order) {
        return None;
    }
    let group_columns: Vec<ColumnBinding> = groups.iter().map(column_of).collect::<Option<_>>()?;
    // the orders, of what the aggregate gives
    let orders_below: Vec<BoundOrderByNode> = orders
        .iter()
        .map(|order| {
            let mut order = order.clone();
            replace(&mut order.expr, &|binding| {
                (binding.table_index == *projection_index).then(|| expressions[binding.column_index].clone())
            });
            order
        })
        .collect();
    let mut ordered = HashSet::new();
    for order in &orders_below {
        collect(&order.expr, &mut ordered);
    }

    let input = &aggregate.children[0];
    if contains_delim_get(input) {
        return None;
    }
    let split = split(input, &group_columns, aggregates)?;
    let key_side = split.key_side(input);
    let late = late_columns(key_side, &split, groups, &group_columns, |at| {
        ordered.contains(&ColumnBinding::new(*group_index, at))
    })?;
    let rows = split.rest(input);
    if !pays(input, &rows, key_side, &split)
        || arguments_can_fail(aggregates, |_| &rows)
        // last, as it may read the columns
        || !is_unique(key_side, split.key, bytes)
    {
        return None;
    }

    // from here on the rewrite does not fail
    let mut next = max_table_index(op).max(max_table_index(&aggregate)) + 1;
    let mut fresh = || {
        next += 1;
        next - 1
    };
    // the rows, grouped by the key
    let (lower_groups, lower_aggregates, lower_groupings) = (fresh(), fresh(), fresh());
    let row_key = BoundExpr::column_ref(ColumnBinding::new(lower_groups, 0), split.key_type.clone(), "");
    let grouped = aggregate_operator(
        lower_groups,
        lower_aggregates,
        lower_groupings,
        vec![BoundExpr::column_ref(split.row_key, split.key_type.clone(), "")],
        aggregates.clone(),
        Vec::new(),
        rows,
    );
    // joined with the table of the key, which gives its row ids too
    let mut key_side = key_side.clone();
    let mut scan = placeholder();
    let row_id = with_scan(&mut key_side, late.table, &mut |get| {
        scan = get.clone();
        ColumnBinding::new(late.table, get_or_insert_row_id(get))
    })
    .expect("the scan was found before");
    let join = LogicalOperator::new(
        inner_join(
            BoundExpr::column_ref(split.key, split.key_type.clone(), ""),
            row_key.clone(),
        ),
        vec![key_side, grouped],
    );
    // what the Top-N reads: the groups that aren't read late, the row id and the aggregates
    let kept_index = fresh();
    let late_index = fresh();
    let mut kept_columns: Vec<BoundExpr> = Vec::new();
    let mut outputs: HashMap<ColumnBinding, BoundExpr> = HashMap::new();
    let mut keep = |from: ColumnBinding, expr: BoundExpr| {
        let at = ColumnBinding::new(kept_index, kept_columns.len());
        outputs.insert(from, BoundExpr::column_ref(at, expr.return_type.clone(), ""));
        kept_columns.push(expr);
    };
    for (at, group) in groups.iter().enumerate() {
        if late.columns.iter().any(|(group, _)| *group == at) {
            continue;
        }
        let is_key = group_columns[at] == split.key || group_columns[at] == split.row_key;
        let expr = if is_key { row_key.clone() } else { group.clone() };
        keep(ColumnBinding::new(*group_index, at), expr);
    }
    for (at, aggregate) in aggregates.iter().enumerate() {
        let value = ColumnBinding::new(lower_aggregates, at);
        keep(
            ColumnBinding::new(*aggregate_index, at),
            BoundExpr::column_ref(value, aggregate.return_type.clone(), ""),
        );
    }
    let kept_row_id = ColumnBinding::new(kept_index, kept_columns.len());
    kept_columns.push(BoundExpr::column_ref(row_id, LogicalType::BIGINT, "rowid"));
    let mut orders_below = orders_below;
    for order in &mut orders_below {
        replace(&mut order.expr, &|binding| outputs.get(&binding).cloned());
    }
    let mut top = LogicalOperator::new(
        K::Projection {
            table_index: kept_index,
            expressions: kept_columns,
        },
        vec![join],
    );
    top = LogicalOperator::new(K::Order { orders: orders_below }, vec![top]);
    top = LogicalOperator::new(
        K::Limit {
            limit: Some(kept),
            offset: 0,
            failure: None,
        },
        vec![top],
    );
    // the late columns of its rows
    let K::Get {
        table_index,
        column_ids,
        filters,
        zone_filters,
        optional_filters,
        projection: scan_projection,
        ..
    } = &mut scan.kind
    else {
        unreachable!("a scan")
    };
    *table_index = late_index;
    *column_ids = late.columns.iter().map(|(_, column)| column_ids[*column]).collect();
    column_ids.push(COLUMN_IDENTIFIER_ROW_ID);
    // (the rows met them already)
    filters.clear();
    zone_filters.clear();
    optional_filters.clear();
    *scan_projection = None;
    for (at, (group, _)) in late.columns.iter().enumerate() {
        let column = ColumnBinding::new(late_index, at);
        outputs.insert(
            ColumnBinding::new(*group_index, *group),
            BoundExpr::column_ref(column, groups[*group].return_type.clone(), ""),
        );
    }
    let with_late = LogicalOperator::new(
        inner_join(
            BoundExpr::column_ref(
                ColumnBinding::new(late_index, late.columns.len()),
                LogicalType::BIGINT,
                "rowid",
            ),
            BoundExpr::column_ref(kept_row_id, LogicalType::BIGINT, "rowid"),
        ),
        vec![scan, top],
    );
    // and the end of the query as it was
    let mut expressions = expressions.clone();
    for expr in &mut expressions {
        replace(expr, &|binding| outputs.get(&binding).cloned());
    }
    let projection = LogicalOperator::new(
        K::Projection {
            table_index: *projection_index,
            expressions,
        },
        vec![with_late],
    );
    let order = LogicalOperator::new(order.kind.clone(), vec![projection]);
    Some(LogicalOperator::new(op.kind.clone(), vec![order]))
}

/// Whether an expression of `plan` has a plan of its own, whose columns this does not look at.
fn has_subquery(plan: &LogicalOperator) -> bool {
    fn of(expr: &BoundExpr) -> bool {
        matches!(expr.kind, BoundExprKind::Subquery { .. }) || expr.children().iter().any(|child| of(child))
    }
    plan.expressions().iter().any(|expr| of(expr)) || plan.children.iter().any(has_subquery)
}

/// Whether an aggregate gives the same whatever order its rows come in, which another join order changes.
fn in_any_order(aggregate: &BoundAggregate) -> bool {
    aggregate.filter.is_none()
        && aggregate.order_by.is_empty()
        && aggregate.function.export.is_none()
        && matches!(
            aggregate.function.name.as_str(),
            "sum" | "sum_no_overflow" | "count" | "count_star" | "avg" | "min" | "max"
        )
}

/// How the joins below an aggregate split at the key: one of them joins the rows to group with what has the key and
/// all other groups.
struct Split {
    /// the way down to that join, by the child
    path: Vec<usize>,
    /// which of its children has the key
    side: usize,
    /// its condition: the column of that child, and of the other
    key: ColumnBinding,
    row_key: ColumnBinding,
    key_type: LogicalType,
}

impl Split {
    fn key_side<'a>(&self, input: &'a LogicalOperator) -> &'a LogicalOperator {
        let join = self.path.iter().fold(input, |op, &child| &op.children[child]);
        &join.children[self.side]
    }

    /// `input` without the side of the key.
    fn rest(&self, input: &LogicalOperator) -> LogicalOperator {
        let mut rest = input.clone();
        let mut join = &mut rest;
        for &child in &self.path {
            join = &mut join.children[child];
        }
        *join = join.children.swap_remove(1 - self.side);
        rest
    }
}

fn split(input: &LogicalOperator, groups: &[ColumnBinding], aggregates: &[BoundAggregate]) -> Option<Split> {
    // the tables that joins and filters above read, and the aggregates
    let mut read = HashSet::new();
    for argument in aggregates.iter().flat_map(|aggregate| &aggregate.children) {
        expression_tables(argument, &mut read);
    }
    let mut path = Vec::new();
    let mut op = input;
    loop {
        match &op.kind {
            K::Filter { expressions } => {
                for expr in expressions {
                    expression_tables(expr, &mut read);
                }
                path.push(0);
                op = &op.children[0];
            }
            K::Join { conditions, .. } if is_inner(op) => {
                let sides = [tables(&op.children[0]), tables(&op.children[1])];
                for (side, side_tables) in sides.iter().enumerate() {
                    if let [condition] = conditions.as_slice()
                        && let Some((left, right)) = column_of(&condition.left).zip(column_of(&condition.right))
                        && condition.left.return_type == condition.right.return_type
                        && condition.left.return_type.is_integral()
                        && side_tables.is_disjoint(&read)
                    {
                        let (key, row_key) = if side == 0 { (left, right) } else { (right, left) };
                        let is_key = |group: &ColumnBinding| *group == key || *group == row_key;
                        if groups.iter().any(is_key)
                            && (groups.iter()).all(|group| is_key(group) || side_tables.contains(&group.table_index))
                        {
                            return Some(Split {
                                path,
                                side,
                                key,
                                row_key,
                                key_type: condition.left.return_type.clone(),
                            });
                        }
                    }
                }
                for condition in conditions {
                    expression_tables(&condition.left, &mut read);
                    expression_tables(&condition.right, &mut read);
                }
                // on to the side that has a group no join above gives
                let child = (0..2).find(|&side| {
                    (groups.iter())
                        .any(|group| sides[side].contains(&group.table_index) && !read.contains(&group.table_index))
                })?;
                path.push(child);
                op = &op.children[child];
            }
            _ => return None,
        }
    }
}

/// Whether `op` is an inner join on equalities alone.
fn is_inner(op: &LogicalOperator) -> bool {
    matches!(&op.kind, K::Join { join_type: JoinType::Inner, conditions, predicate: None, .. }
        if conditions.iter().all(|c| c.comparison == ComparisonOp::Equal && c.filter.is_none() && c.bound.is_none()))
}

fn inner_join(left: BoundExpr, right: BoundExpr) -> K {
    K::Join {
        join_type: JoinType::Inner,
        conditions: vec![JoinCondition {
            left,
            right,
            comparison: ComparisonOp::Equal,
            filter: None,
            bound: None,
        }],
        predicate: None,
        algorithm: Default::default(),
        error_on_multiple_rows: false,
    }
}

fn tables(op: &LogicalOperator) -> HashSet<usize> {
    op.column_bindings().iter().map(|binding| binding.table_index).collect()
}

/// The groups to read late: those of the table with the most texts among them, but for the key and what `is_ordered`
/// says that the Top-N orders by. `None` without a text: reading numbers twice gains nothing.
fn late_columns(
    key_side: &LogicalOperator,
    split: &Split,
    groups: &[BoundExpr],
    group_columns: &[ColumnBinding],
    is_ordered: impl Fn(usize) -> bool,
) -> Option<Late> {
    let mut best: Option<(usize, Late)> = None;
    let mut scans = Vec::new();
    if !collect_scans(key_side, &mut scans) {
        return None;
    }
    for scan in scans {
        let K::Get {
            table_index,
            column_ids,
            index_rows: None,
            sample: None,
            extracts,
            ..
        } = &scan.kind
        else {
            continue;
        };
        if extracts.iter().any(Option::is_some) {
            continue;
        }
        let columns: Vec<(usize, usize)> = (group_columns.iter().enumerate())
            .filter(|(at, column)| {
                column.table_index == *table_index
                    && **column != split.key
                    && column_ids[column.column_index] != COLUMN_IDENTIFIER_ROW_ID
                    && !is_ordered(*at)
            })
            .map(|(at, column)| (at, column.column_index))
            .collect();
        let is_text = |(at, _): &&(usize, usize)| groups[*at].return_type.id() == LogicalTypeId::Varchar;
        let texts = columns.iter().filter(is_text).count();
        if texts > best.as_ref().map_or(0, |(most, _)| *most) {
            let table = *table_index;
            best = Some((texts, Late { table, columns }));
        }
    }
    best.map(|(_, late)| late)
}

/// The scans of tables below filters and inner joins; `false` if there is anything else.
fn collect_scans<'a>(op: &'a LogicalOperator, scans: &mut Vec<&'a LogicalOperator>) -> bool {
    match &op.kind {
        K::Get { .. } => {
            scans.push(op);
            true
        }
        K::Filter { .. } => collect_scans(&op.children[0], scans),
        K::Join { .. } => is_inner(op) && op.children.iter().all(|child| collect_scans(child, scans)),
        _ => false,
    }
}

fn with_scan<T>(op: &mut LogicalOperator, table: usize, f: &mut impl FnMut(&mut LogicalOperator) -> T) -> Option<T> {
    if matches!(&op.kind, K::Get { table_index, .. } if *table_index == table) {
        return Some(f(op));
    }
    op.children.iter_mut().find_map(|child| with_scan(child, table, f))
}

/// Whether the rewrite gains more than it costs, as estimated: many rows to group, most of which the join keeps, next to
/// the rows of the table that are read to tell whether the key is unique, which it should look like.
fn pays(input: &LogicalOperator, rows: &LogicalOperator, key_side: &LogicalOperator, split: &Split) -> bool {
    let joined = estimated_cardinality(input) as f64;
    if joined < MIN_ROWS || joined < MIN_JOIN_RETENTION * estimated_cardinality(rows) as f64 {
        return false;
    }
    let mut scans = Vec::new();
    collect_scans(key_side, &mut scans);
    scans.iter().any(|scan| {
        let stats = relation_stats(scan);
        stats.cardinality <= MAX_TABLE_ROWS_PER_ROW * joined
            && stats
                .columns
                .get(&split.key)
                .is_some_and(|column| column.current.count >= MIN_DISTINCT * stats.cardinality)
    })
}

/// Whether no two rows of `op`, scans below filters and inner joins, have the same value in `column`. It is so where
/// it is in the rows of its table, and each of them finds one row at most in every join.
fn is_unique(op: &LogicalOperator, column: ColumnBinding, bytes: usize) -> bool {
    match &op.kind {
        K::Get {
            table,
            table_index,
            column_ids,
            extracts,
            ..
        } => {
            column.table_index == *table_index
                && extracts.iter().all(Option::is_none)
                && column_ids
                    .get(column.column_index)
                    .is_some_and(|&id| id < table.columns.len() && unique_columns::is_unique(table, id, bytes))
        }
        K::Filter { .. } => is_unique(&op.children[0], column, bytes),
        K::Join { conditions, .. } if is_inner(op) => {
            let side = usize::from(!tables(&op.children[0]).contains(&column.table_index));
            conditions.iter().any(|condition| {
                let other = if side == 0 { &condition.right } else { &condition.left };
                column_of(other).is_some_and(|key| is_unique(&op.children[1 - side], key, bytes))
            }) && is_unique(&op.children[side], column, bytes)
        }
        _ => false,
    }
}

fn collect(expr: &BoundExpr, found: &mut HashSet<ColumnBinding>) {
    if let Some(binding) = column_of(expr) {
        found.insert(binding);
    }
    for child in expr.children() {
        collect(child, found);
    }
}

/// Each column of `expr` that `with` has something for becomes that.
fn replace(expr: &mut BoundExpr, with: &impl Fn(ColumnBinding) -> Option<BoundExpr>) {
    if let BoundExprKind::ColumnRef { binding, depth: 0 } = &expr.kind {
        if let Some(mut new) = with(*binding) {
            if !expr.alias.is_empty() {
                new.alias = std::mem::take(&mut expr.alias);
            }
            *expr = new;
        }
        return;
    }
    for child in expr.children_mut() {
        replace(child, with);
    }
}
