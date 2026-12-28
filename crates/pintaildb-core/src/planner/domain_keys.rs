//! What the plan of a flattened subquery does with the distinct values of its correlated columns: whether a column that is
//! equal to one of them can stand for it, and whether rows without such a value may reach what is above.

use super::expression::{BoundExpr, BoundExprKind, ColumnBinding};
use super::logical::{LogicalOperator, LogicalOperatorKind as K};
use pintaildb_common::types::{LogicalType, LogicalTypeId};

/// Whether equal values of a type are the same value. Of floats and intervals, they can differ (`0e0` and `-0e0` by
/// `signbit`, `1 day` and `24 hours` by `datepart`), of VARIANTs (`1` and `1.0` by `variant_typeof`), and of texts with a
/// collation.
pub(crate) fn equal_values_are_identical(ty: &LogicalType) -> bool {
    match ty.id() {
        LogicalTypeId::Float | LogicalTypeId::Double | LogicalTypeId::Interval | LogicalTypeId::Variant => false,
        LogicalTypeId::Varchar => ty.collation().is_none(),
        _ => {
            ty.struct_children()
                .iter()
                .all(|(_, child)| equal_values_are_identical(child))
                && ty.child_type().is_none_or(equal_values_are_identical)
        }
    }
}

fn column_of(expr: &BoundExpr) -> Option<ColumnBinding> {
    match expr.kind {
        BoundExprKind::ColumnRef { binding, depth: 0 } => Some(binding),
        _ => None,
    }
}

/// Whether `expr` reads `column` other than as a side of a comparison, for which equal values are the same.
pub(crate) fn looks_at(expr: &BoundExpr, column: ColumnBinding) -> bool {
    if column_of(expr) == Some(column) {
        return true;
    }
    let compared = matches!(expr.kind, BoundExprKind::Comparison { .. });
    expr.children()
        .into_iter()
        .any(|child| !(compared && column_of(child) == Some(column)) && looks_at(child, column))
}

/// Whether something in `plan` does more with a column than compare it, group by it or pass it on.
pub(crate) fn is_looked_into(plan: &LogicalOperator, column: ColumnBinding) -> bool {
    let mut same = vec![column];
    let mut next = 0;
    while next < same.len() {
        let column = same[next];
        next += 1;
        if looks_into(plan, column, &mut same) {
            return true;
        }
    }
    false
}

/// [`is_looked_into`] for one binding; adds the ones that pass it on to `same`.
fn looks_into(op: &LogicalOperator, column: ColumnBinding, same: &mut Vec<ColumnBinding>) -> bool {
    let is_column = |expr: &BoundExpr| column_of(expr) == Some(column);
    let mut own = LogicalOperator::new(op.kind.clone(), Vec::new());
    let mut pass_on = |table_index: usize, expressions: &[BoundExpr]| {
        for (index, _) in expressions.iter().enumerate().filter(|(_, expr)| is_column(expr)) {
            let binding = ColumnBinding::new(table_index, index);
            if !same.contains(&binding) {
                same.push(binding);
            }
        }
    };
    match &mut own.kind {
        K::Projection {
            table_index,
            expressions,
        } => {
            pass_on(*table_index, expressions);
            expressions.retain(|expr| !is_column(expr));
        }
        K::Aggregate {
            group_index, groups, ..
        } => {
            pass_on(*group_index, groups);
            groups.retain(|expr| !is_column(expr));
        }
        K::Join { conditions, .. } | K::DelimJoin { conditions, .. } | K::MarkJoin { conditions, .. } => {
            let found = conditions.iter().any(|condition| {
                [&condition.left, &condition.right]
                    .into_iter()
                    .any(|side| !is_column(side) && looks_at(side, column))
            });
            if found {
                return true;
            }
        }
        _ => {}
    }
    own.expressions_mut().into_iter().any(|expr| looks_at(expr, column))
        || op.children.iter().any(|child| looks_into(child, column, same))
}

/// Whether `expr` casts a text to another type, which fails for some texts.
pub(crate) fn casts_text(expr: &BoundExpr) -> bool {
    let own = match &expr.kind {
        BoundExprKind::Cast { child, try_cast, .. } => {
            !try_cast
                && child.return_type.id() == LogicalTypeId::Varchar
                && !matches!(expr.return_type.id(), LogicalTypeId::Varchar | LogicalTypeId::Variant)
                && !child.is_foldable()
        }
        _ => false,
    };
    own || expr.children().into_iter().any(casts_text)
}

/// [`casts_text`] for the expressions of `op` itself.
pub(crate) fn operator_casts_text(op: &LogicalOperator) -> bool {
    let mut found = false;
    LogicalOperator::new(op.kind.clone(), Vec::new()).visit_expressions(&mut |expr| found |= casts_text(expr));
    found
}
