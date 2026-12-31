//! A join whose key is, through the joins below its probe side, also the key of a small filtered part of the plan keeps
//! only the rows of its build side with a key of that part (TPC-H Q5):
//!
//! ```sql
//! ... WHERE c_nationkey = s_nationkey AND s_nationkey = n_nationkey AND n_regionkey = r_regionkey AND r_name = 'ASIA'
//! ```
//!
//! The customers are joined with the nations of Asia, and the suppliers with the result, on `c_nationkey` and the
//! supplier's key: a supplier of another nation finds nothing. With a semi join of the suppliers with a copy of those
//! nations, the join builds from a fifth of them, and the filter of their keys that it gives the scan of its probe side
//! drops four fifths of the lines before their other columns are read.
//!
//! The copy reads its tables again, which must have the same rows then: tables of another database than the statement's
//! own may be changed in between, so this is not done where it reads any (`OptimizerOptions::tables_may_change`).

use super::common_subplan::max_table_index;
use super::cte_inlining::{can_copy, deep_copy};
use super::join_order::estimated_cardinality;
use super::partial_aggregate_pushdown::placeholder;
use crate::planner::expression::{BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{JoinCondition, LogicalOperator, LogicalOperatorKind as K};
use pintaildb_common::types::LogicalType;
use pintaildb_parser::ast::{ComparisonOp, JoinType};

/// The fewest rows of a table that are worth a semi join.
const MIN_ROWS: usize = 10_000;
/// How many rows of the table there are at least for each row that is read twice.
const MIN_ROWS_PER_SOURCE_ROW: usize = 16;
/// The largest share of its table that a filtered part keeps, as estimated, and so of the rows that stay.
const MAX_KEPT: f64 = 0.5;

pub(super) fn optimize(plan: &mut LogicalOperator) {
    if has_candidates(plan) {
        let mut next = max_table_index(plan) + 1;
        visit(plan, &mut next);
    }
}

/// Whether a join builds from a join's or a table's rows and probes with those of another join.
fn has_candidates(op: &LogicalOperator) -> bool {
    (is_inner(op) && passes_through(&op.children[0])) || op.children.iter().any(has_candidates)
}

/// `next` is the first table index that the plan does not use.
fn visit(op: &mut LogicalOperator, next: &mut usize) {
    for child in &mut op.children {
        visit(child, next);
    }
    if !is_inner(op) {
        return;
    }
    let K::Join { conditions, .. } = &op.kind else { return };
    let keys: Vec<_> = conditions.iter().filter_map(plain_equality).collect();
    for (probe, build) in keys {
        let (probe_side, build_side) = op.children.split_at_mut(1);
        if let Some(scan) = scan_of(&mut build_side[0], build.0)
            && let Some((source, key)) = source_of(&probe_side[0], vec![probe], scan)
        {
            let source_columns = source.column_bindings();
            let copy = deep_copy(source, next);
            let at = source_columns.iter().position(|column| *column == key);
            let key = copy.column_bindings()[at.expect("a column of the source")];
            let column = |binding| BoundExpr::column_ref(binding, build.1.clone(), "");
            let table = std::mem::replace(scan, placeholder());
            *scan = LogicalOperator::new(
                K::Join {
                    join_type: JoinType::Semi,
                    conditions: vec![JoinCondition {
                        left: column(build.0),
                        right: column(key),
                        comparison: ComparisonOp::Equal,
                        filter: None,
                        bound: None,
                    }],
                    predicate: None,
                    algorithm: Default::default(),
                    error_on_multiple_rows: false,
                },
                vec![table, copy],
            );
        }
    }
}

/// Whether `op` is an inner join that gives a row for each pair its conditions hold for, and nothing else.
fn is_inner(op: &LogicalOperator) -> bool {
    matches!(
        &op.kind,
        K::Join {
            join_type: JoinType::Inner,
            ..
        }
    )
}

/// Whether each row of `op` has the columns of a row of each of its children.
fn passes_through(op: &LogicalOperator) -> bool {
    is_inner(op) || matches!(op.kind, K::Filter { .. })
}

/// The columns that an equality has on the probe and on the build side, and their type, where it compares two columns of
/// one integer type: those that a join gives the scan of its probe side a filter of, and whose equal values are the same
/// in every comparison, with no collation or rounding between them.
fn plain_equality(condition: &JoinCondition) -> Option<(ColumnBinding, (ColumnBinding, LogicalType))> {
    let column = |expr: &BoundExpr| match expr.kind {
        BoundExprKind::ColumnRef { binding, depth: 0 } => Some(binding),
        _ => None,
    };
    (condition.comparison == ComparisonOp::Equal
        && condition.left.return_type.is_integral()
        && condition.left.return_type == condition.right.return_type)
        .then(|| {
            column(&condition.left)
                .zip(column(&condition.right).map(|build| (build, condition.left.return_type.clone())))
        })
        .flatten()
}

/// The scan of a large table below filters and inner joins that `column` is of.
fn scan_of(op: &mut LogicalOperator, column: ColumnBinding) -> Option<&mut LogicalOperator> {
    if passes_through(op) {
        let child = (op.children.iter()).position(|child| child.column_bindings().contains(&column))?;
        return scan_of(&mut op.children[child], column);
    }
    let K::Get {
        table,
        index_rows: None,
        sample: None,
        ..
    } = &op.kind
    else {
        return None;
    };
    (table.row_count() >= MIN_ROWS && op.column_bindings().contains(&column)).then_some(op)
}

/// A small filtered part of `op` with a column that is equal to all of `keys` in each row of `op`, and that column:
/// without one of its values in the key a row of `scan` finds nothing in `op`.
fn source_of<'a>(
    op: &'a LogicalOperator,
    mut keys: Vec<ColumnBinding>,
    scan: &LogicalOperator,
) -> Option<(&'a LogicalOperator, ColumnBinding)> {
    let K::Get { table: large, .. } = &scan.kind else {
        return None;
    };
    let columns = op.column_bindings();
    keys.retain(|key| columns.contains(key));
    if keys.is_empty() {
        return None;
    }
    let mut read = 0;
    if is_small_part(op, &mut read)
        && read.saturating_mul(MIN_ROWS_PER_SOURCE_ROW) <= large.row_count()
        && let Some((key, rows)) = keys.iter().find_map(|key| Some((*key, rows_of_table(op, *key)?)))
        && estimated_cardinality(op) as f64 <= MAX_KEPT * rows as f64
    {
        return Some((op, key));
    }
    if !passes_through(op) {
        return None;
    }
    if let K::Join { conditions, .. } = &op.kind {
        for (left, (right, _)) in conditions.iter().filter_map(plain_equality) {
            match (keys.contains(&left), keys.contains(&right)) {
                (true, false) => keys.push(right),
                (false, true) => keys.push(left),
                _ => {}
            }
        }
    }
    op.children
        .iter()
        .find_map(|child| source_of(child, keys.clone(), scan))
}

/// Whether `op` is of scans of tables below filters and inner joins, one of them filtered, all of which give the same
/// rows again; and adds the rows of the tables to `read`.
fn is_small_part(op: &LogicalOperator, read: &mut usize) -> bool {
    fn walk(op: &LogicalOperator, read: &mut usize, filtered: &mut bool) -> bool {
        match &op.kind {
            K::Get {
                table,
                filters,
                sample: None,
                index_rows: None,
                ..
            } => {
                *read = read.saturating_add(table.row_count());
                *filtered |= !filters.is_empty();
                true
            }
            K::Filter { .. } => {
                *filtered = true;
                walk(&op.children[0], read, filtered)
            }
            _ => is_inner(op) && op.children.iter().all(|child| walk(child, read, filtered)),
        }
    }
    let mut filtered = false;
    walk(op, read, &mut filtered) && filtered && can_copy(op) && !op.is_volatile()
}

/// How many rows the table of `column` has.
fn rows_of_table(op: &LogicalOperator, column: ColumnBinding) -> Option<usize> {
    if let K::Get { table, table_index, .. } = &op.kind {
        return (*table_index == column.table_index).then(|| table.row_count());
    }
    op.children.iter().find_map(|child| rows_of_table(child, column))
}
