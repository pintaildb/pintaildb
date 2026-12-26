// Ported from cpp-baseline/src/optimizer/expression_heuristics.cpp @ rust-port-baseline
//
//! `ExpressionHeuristics` (`REORDER_FILTER`): the expressions of a filter and the children of a
//! conjunction run cheapest first, by a cost of what they compute. Nothing moves where one of them
//! can fail or holds a barrier.

use super::rewriter::can_throw;
use crate::planner::expression::{BoundExpr, BoundExprKind, BoundOperator};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind as K};
use pintaildb_common::types::{LogicalTypeId, PhysicalType};

/// `ExpressionHeuristics::Rewrite`.
pub fn reorder_filters(mut plan: LogicalOperator) -> LogicalOperator {
    visit(&mut plan);
    plan
}

fn visit(op: &mut LogicalOperator) {
    if let K::Filter { expressions } = &mut op.kind
        && expressions.len() > 1
    {
        reorder(expressions);
    }
    for child in &mut op.children {
        visit(child);
    }
    // the filters of a scan are its table filters, which are not expressions of an operator in C++
    if matches!(
        op.kind,
        K::Get { .. } | K::ParquetScan { .. } | K::CsvScan { .. } | K::JsonScan { .. }
    ) {
        return;
    }
    for expr in op.expressions_mut() {
        reorder_conjunctions(expr);
    }
}

/// `VisitReplace(BoundConjunctionExpression)`, everywhere in the expression.
fn reorder_conjunctions(expr: &mut BoundExpr) {
    for child in expr.children_mut() {
        reorder_conjunctions(child);
    }
    if let BoundExprKind::Conjunction { children, .. } = &mut expr.kind {
        reorder(children);
    }
}

pub(crate) fn has_barrier(expr: &BoundExpr) -> bool {
    let mut found = false;
    expr.clone().walk_mut(&mut |e| {
        found |= matches!(&e.kind, BoundExprKind::Function { function, .. } if function.name == "__internal_barrier");
    });
    found
}

/// `ReorderExpressions`.
fn reorder(expressions: &mut Vec<BoundExpr>) {
    if expressions.iter().any(|e| can_throw(e) || has_barrier(e)) {
        return;
    }
    let mut costed: Vec<(u64, BoundExpr)> = expressions.drain(..).map(|e| (cost(&e), e)).collect();
    // `std::sort` of so few is an insertion sort, which keeps ties in order
    costed.sort_by_key(|(cost, _)| *cost);
    expressions.extend(costed.into_iter().map(|(_, e)| e));
}

/// `ExpressionHeuristics::GetInitialOrder`, for the filters of a table's scan, which the filter pushdown leaves in any
/// order. Tests of a column of numbers with constants and the filters that joins and Top-Ns make go first, as they are
/// ordered, then the others, cheapest first, so that those see only the rows the cheap ones left. A barrier stays last.
pub(crate) fn order_scan_filters(filters: &mut [BoundExpr]) {
    if filters.len() < 2 || filters.iter().any(stays) {
        return;
    }
    filters.sort_by_cached_key(|filter| {
        if has_barrier(filter) {
            u64::MAX
        } else {
            scan_cost(filter)
        }
    });
}

/// Whether nothing may move around a filter: what can fail may have a guard before it, and what is volatile counts its
/// rows, as in `ReorderExpressions`.
pub(crate) fn stays(filter: &BoundExpr) -> bool {
    !has_barrier(filter) && (can_throw(filter) || filter.is_volatile())
}

/// Whether a filter makes a text for each row, such as a number cast to VARCHAR, which takes longer than reading a
/// column and comparing it.
pub(crate) fn makes_text(filter: &BoundExpr) -> bool {
    let is_made = !matches!(
        filter.kind,
        BoundExprKind::ColumnRef { .. } | BoundExprKind::Reference(_) | BoundExprKind::Constant(_)
    ) && filter.return_type.physical_type() == PhysicalType::Varchar;
    is_made || filter.children().into_iter().any(makes_text)
}

/// 0 for what [`order_scan_filters`] leaves where it is.
fn scan_cost(filter: &BoundExpr) -> u64 {
    let is_number = |expr: &BoundExpr| {
        matches!(expr.kind, BoundExprKind::ColumnRef { .. } | BoundExprKind::Reference(_))
            && expr.return_type.physical_type() != PhysicalType::Varchar
            && !expr.return_type.is_nested()
    };
    let is_constant = |expr: &BoundExpr| matches!(expr.kind, BoundExprKind::Constant(_));
    match &filter.kind {
        BoundExprKind::JoinFilter { .. } | BoundExprKind::TopNFilter { .. } => 0,
        BoundExprKind::Comparison { left, right, .. }
            if is_number(left) && is_constant(right) || is_constant(left) && is_number(right) =>
        {
            0
        }
        BoundExprKind::Between {
            input, lower, upper, ..
        } if is_number(input) && is_constant(lower) && is_constant(upper) => 0,
        BoundExprKind::Operator {
            op: BoundOperator::IsNull | BoundOperator::IsNotNull,
            children,
        } if matches!(
            children[0].kind,
            BoundExprKind::ColumnRef { .. } | BoundExprKind::Reference(_)
        ) =>
        {
            0
        }
        // a list of constants is looked up, which takes the same time however long it is
        BoundExprKind::Operator {
            op: BoundOperator::In | BoundOperator::NotIn,
            children,
        } if children[1..].iter().all(is_constant) => {
            if is_number(&children[0]) {
                0
            } else {
                cost(&children[0]) + 10
            }
        }
        BoundExprKind::Conjunction { children, .. } if children.iter().all(|child| scan_cost(child) == 0) => 0,
        _ => cost(filter),
    }
}

/// `ExpressionCost(PhysicalType, multiplier)`.
fn type_cost(ty: &pintaildb_common::types::LogicalType, multiplier: u64) -> u64 {
    match ty.physical_type() {
        PhysicalType::Varchar => 5 * multiplier,
        PhysicalType::Float | PhysicalType::Double => 2 * multiplier,
        _ => multiplier,
    }
}

/// `ExpressionHeuristics::Cost`.
fn cost(expr: &BoundExpr) -> u64 {
    match &expr.kind {
        BoundExprKind::Case { checks, else_expr } => {
            checks.iter().map(|(when, then)| cost(when) + cost(then)).sum::<u64>() + cost(else_expr)
        }
        BoundExprKind::Conjunction { children, .. } => 5 + children.iter().map(cost).sum::<u64>(),
        BoundExprKind::Between {
            input, lower, upper, ..
        } => cost(input) + cost(lower) + cost(upper) + 10,
        BoundExprKind::Comparison { left, right, .. } => cost(left) + 5 + cost(right),
        BoundExprKind::Cast { child, .. } => {
            let source = &child.return_type;
            let target = &expr.return_type;
            let cast_cost = if target == source {
                0
            } else if [target.id(), source.id()]
                .iter()
                .any(|id| matches!(id, LogicalTypeId::Varchar | LogicalTypeId::Blob))
            {
                200
            } else {
                5
            };
            cost(child) + cast_cost
        }
        BoundExprKind::Function { function, children, .. } => {
            let children_cost: u64 = children.iter().map(cost).sum();
            let own = match function.name.as_str() {
                "+" | "-" | "&" | "#" | ">>" | "<<" | "abs" => 5,
                "*" | "%" => 10,
                "/" => 15,
                "date_part" | "year" => 20,
                "round" => 100,
                "~~" | "!~~" | "regexp_matches" | "||" => 200,
                _ => 1000,
            };
            children_cost + own
        }
        BoundExprKind::Operator { op, children } => {
            let sum: u64 = children.iter().map(cost).sum();
            match op {
                BoundOperator::IsNull | BoundOperator::IsNotNull => sum + 5,
                BoundOperator::In | BoundOperator::NotIn => sum + (children.len() as u64 - 1) * 100,
                BoundOperator::Not => sum + 10,
                _ => sum + 1000,
            }
        }
        BoundExprKind::ColumnRef { .. } | BoundExprKind::Reference(_) => type_cost(&expr.return_type, 8),
        BoundExprKind::Constant(_) => type_cost(&expr.return_type, 1),
        _ => 1000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::types::LogicalType;
    use pintaildb_common::value::Value;
    use pintaildb_parser::ast::ComparisonOp;

    fn column(ty: LogicalType) -> BoundExpr {
        BoundExpr::new(BoundExprKind::Reference(0), ty)
    }

    fn cast(child: BoundExpr, ty: LogicalType) -> BoundExpr {
        let kind = BoundExprKind::Cast {
            child: Box::new(child),
            try_cast: false,
            location: Default::default(),
        };
        BoundExpr::new(kind, ty)
    }

    fn compare(op: ComparisonOp, left: BoundExpr, right: Value) -> BoundExpr {
        let kind = BoundExprKind::Comparison {
            op,
            left: Box::new(left),
            right: Box::new(BoundExpr::constant(right)),
        };
        BoundExpr::new(kind, LogicalType::BOOLEAN)
    }

    fn ordered(filters: &[&BoundExpr]) -> Vec<String> {
        let mut filters: Vec<BoundExpr> = filters.iter().map(|&filter| filter.clone()).collect();
        order_scan_filters(&mut filters);
        filters.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn filters_that_make_texts_are_known() {
        let as_text = cast(column(LogicalType::INTEGER), LogicalType::VARCHAR);
        assert!(makes_text(&compare(ComparisonOp::Equal, as_text, Value::varchar("7"))));
        // reading a text, or comparing a number, makes none
        let text = compare(ComparisonOp::Equal, column(LogicalType::VARCHAR), Value::varchar("a"));
        assert!(!makes_text(&text));
        let wider = cast(column(LogicalType::INTEGER), LogicalType::BIGINT);
        assert!(!makes_text(&compare(ComparisonOp::Equal, wider, Value::bigint(7))));
    }

    #[test]
    fn cheap_filters_of_a_scan_run_first() {
        use ComparisonOp::{Equal, GreaterThan, LessThan};
        let as_text = compare(
            Equal,
            cast(column(LogicalType::INTEGER), LogicalType::VARCHAR),
            Value::varchar("7"),
        );
        let text = compare(Equal, column(LogicalType::VARCHAR), Value::varchar("a"));
        let below = compare(LessThan, column(LogicalType::INTEGER), Value::integer(40));
        let above = compare(GreaterThan, column(LogicalType::DOUBLE), Value::double(1.0));
        let either = BoundExpr::new(
            BoundExprKind::Conjunction {
                and: false,
                children: vec![above.clone(), below.clone()],
            },
            LogicalType::BOOLEAN,
        );
        let names = |filters: &[&BoundExpr]| filters.iter().map(|filter| filter.to_string()).collect::<Vec<_>>();
        // tests of numbers keep their order
        assert_eq!(
            ordered(&[&as_text, &above, &text, &either, &below]),
            names(&[&above, &either, &below, &text, &as_text])
        );
        assert_eq!(ordered(&[&below, &above]), names(&[&below, &above]));
        // nothing moves around a filter that can fail
        let fails = compare(
            Equal,
            cast(column(LogicalType::VARCHAR), LogicalType::INTEGER),
            Value::integer(7),
        );
        assert_eq!(ordered(&[&fails, &below]), names(&[&fails, &below]));
        assert_eq!(ordered(&[&as_text, &below, &fails]), names(&[&as_text, &below, &fails]));
    }
}
