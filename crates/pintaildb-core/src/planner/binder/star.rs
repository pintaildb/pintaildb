// Ported from cpp-baseline/src/planner/binder/expression/bind_star_expression.cpp @ rust-port-baseline
//
//! `*`, `COLUMNS(...)` and `*COLUMNS(...)`: what they stand for in a select list.

use super::expression::without_aliases;
use super::{Binder, Binding, binder_error};
use crate::catalog::MacroCatalogEntry;
use crate::execution::expression_executor::evaluate_scalar;
use crate::planner::expression::{BoundExpr, ColumnBinding};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};
use pintaildb_common::Result;
use pintaildb_common::string_util::{candidates_message, similarity_rating, top_n_strings};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_parser::ast::{Expr, ExprKind, FunctionExpr, Literal, LiteralKind, OperatorType, StarExpr};
use pintaildb_parser::ast::{JoinRefType, JoinType, MacroBody, ResultModifier, SelectNode, TableRef, TableRefKind};
use pintaildb_parser::transformer::visit_expr_mut;
use regex::Regex;
use std::sync::Arc;

/// Whether the relation has a row id that no column hides (`GetRowIdColumn`). It is only NULL for NULL-extended rows.
fn has_row_id(binding: &Binding) -> bool {
    binding.row_id.is_some() && binding.column_index("rowid").is_none()
}

fn is_plain_star(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Star(star) if !star.columns && star.expr.is_none())
}

/// `TryTransformStarLike`: `* LIKE 'x'` picks columns by name.
fn transform_star_like(root: &mut Expr) -> Result<()> {
    let inverse = matches!(
        &root.kind,
        ExprKind::Operator {
            op: OperatorType::Not,
            ..
        }
    );
    let alias = root.alias.clone();
    let expr = if inverse {
        let ExprKind::Operator { children, .. } = &root.kind else {
            unreachable!("checked above");
        };
        &children[0]
    } else {
        &*root
    };
    let ExprKind::Function(function) = &expr.kind else {
        return Ok(());
    };
    if !(2..=3).contains(&function.args.len()) || !is_plain_star(&function.args[0].expr) {
        return Ok(());
    }
    let ExprKind::Star(star) = &function.args[0].expr.kind else {
        unreachable!("checked above");
    };
    const SUPPORTED: [&str; 12] = [
        "~~",
        "!~~",
        "~~~",
        "!~~~",
        "~~*",
        "!~~*",
        "regexp_full_match",
        "regexp_matches",
        "not_like_escape",
        "ilike_escape",
        "not_ilike_escape",
        "like_escape",
    ];
    let name = function.name.name.as_str();
    if !SUPPORTED.contains(&name) {
        return Err(binder_error(format!(
            "Function {name} cannot be applied to a star expression"
        )));
    }
    let right = &function.args[1].expr;
    if !matches!(right.kind, ExprKind::Constant(_)) {
        return Err(binder_error("Pattern applied to a star expression must be a constant"));
    }
    if !star.rename_list.is_empty() {
        return Err(binder_error(
            "Rename list cannot be combined with a filtering operation",
        ));
    }
    if !star.replace_list.is_empty() {
        return Err(binder_error(
            "Replace list cannot be combined with a filtering operation",
        ));
    }
    let child = if !inverse && name == "regexp_full_match" && function.args.len() == 2 && star.exclude_list.is_empty() {
        let ExprKind::Constant(pattern) = &right.kind else {
            unreachable!("checked above");
        };
        Expr::constant(Literal::string(format!("^(?:{})$", pattern.text)))
    } else {
        let mut body = function.clone();
        body.args[0].expr = Expr::column(vec!["__lambda_col".to_string()]);
        let mut body: Expr = ExprKind::Function(body).into();
        if inverse {
            body = Expr::not_op(body);
        }
        let lambda = Expr::lambda(&["__lambda_col".to_string()], body);
        FunctionExpr::new("list_filter", vec![function.args[0].expr.clone(), lambda]).into()
    };
    let columns = StarExpr {
        relation_name: star.relation_name.clone(),
        columns: true,
        expr: Some(Box::new(child)),
        ..StarExpr::default()
    };
    *root = ExprKind::Star(columns).into();
    root.alias = alias;
    Ok(())
}

/// `GetResolvedColumnExpression`: the column an expanded expression is, if it is one.
fn resolved_column(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::ColumnRef(names) => names.last().cloned(),
        ExprKind::Operator {
            op: OperatorType::Coalesce,
            children,
        } => resolved_column(&children[0]),
        _ => None,
    }
}

/// `GetColumnsStringValue`.
fn columns_string(expr: &Expr) -> String {
    resolved_column(expr)
        .filter(|_| matches!(expr.kind, ExprKind::ColumnRef(_)))
        .or_else(|| (!expr.alias.is_empty()).then(|| expr.alias.clone()))
        .unwrap_or_else(|| expr.to_string())
}

/// `Binder::ReplaceColumnsAlias`.
fn replace_columns_alias(alias: &str, column: &str, regex: Option<&Regex>) -> Result<String> {
    let mut result = String::with_capacity(alias.len());
    let mut chars = alias.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        let Some(code) = chars.next() else {
            return Err(binder_error(format!(
                "Unterminated backslash in COLUMNS(*) \"{alias}\" alias. Backslashes must either be escaped or \
                 followed by a number"
            )));
        };
        match code {
            '\\' => result.push('\\'),
            '0' => result.push_str(column),
            '1'..='9' => {
                let Some(regex) = regex else {
                    return Err(binder_error(
                        "Only the backslash escape code \\0 can be used when no regex is supplied to COLUMNS(*)",
                    ));
                };
                let group = code.to_digit(10).expect("a digit") as usize;
                if let Some(found) = regex.captures(column).and_then(|c| c.get(group)) {
                    result.push_str(found.as_str());
                }
            }
            _ => {
                return Err(binder_error(format!(
                    "Invalid backslash code in COLUMNS(*) \"{alias}\" alias. Backslashes must either be escaped or \
                     followed by a number"
                )));
            }
        }
    }
    Ok(result)
}

/// As the name of a column after the table index of a relation: the column that is `true` in each of its rows, so that it
/// is NULL only in the rows an outer or positional join made up. No other name leads to it.
pub(super) const ROW_MARK: &str = "\u{1}*";

/// The names that a SELECT counts the rows of by `count(name.*)`: relations or STRUCT columns.
#[derive(Default)]
pub(super) struct RowMarks {
    counted: Vec<String>,
    /// whether the relation being bound is on a side of a join that can be NULL-extended
    extended: bool,
}

/// Where the row marks of the relations are, by the table index of the relation.
pub(super) type MarkColumns = std::collections::HashMap<usize, usize>;

/// Whether a FROM clause has an outer or positional join.
fn extends_rows(table: &TableRef) -> bool {
    match &table.kind {
        TableRefKind::Join(join) => {
            join.ref_type == JoinRefType::Positional
                || matches!(
                    join.join_type,
                    JoinType::Left | JoinType::Right | JoinType::Outer | JoinType::Single
                )
                || extends_rows(&join.left)
                || extends_rows(&join.right)
        }
        _ => false,
    }
}

/// The `name` of a `count(name.*)`, with OVER or without.
fn counted_relation(expr: &Expr) -> Option<String> {
    let (name, distinct, args) = match &expr.kind {
        ExprKind::Function(function) => (&function.name.name, function.distinct, &function.args),
        ExprKind::Window(window) => (&window.name.name, window.distinct, &window.args),
        _ => return None,
    };
    match args.as_slice() {
        [argument] if !distinct && name.eq_ignore_ascii_case("count") => qualified_star(&argument.expr).cloned(),
        _ => None,
    }
}

/// The `name` of a plain `name.*`.
fn qualified_star(expr: &Expr) -> Option<&String> {
    match &expr.kind {
        ExprKind::Star(star)
            if !star.columns
                && star.expr.is_none()
                && !star.relation_name.is_empty()
                && star.exclude_list.is_empty()
                && star.replace_list.is_empty()
                && star.rename_list.is_empty() =>
        {
            Some(&star.relation_name)
        }
        _ => None,
    }
}

pub(super) fn is_qualified_count_star(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Function(_)) && counted_relation(expr).is_some()
}

/// The table that a `COLUMNS` selects from: its own (`t.COLUMNS(...)`), or that of the stars in its argument, which are
/// all of one. Empty is a star over all tables, `None` an argument without stars.
fn columns_relation(own: &str, argument: &mut Expr) -> Result<Option<String>> {
    let mut relation = (!own.is_empty()).then(|| own.to_lowercase());
    let mut error = None;
    visit_expr_mut(argument, &mut |e| {
        let ExprKind::Star(star) = &e.kind else {
            return;
        };
        let name = star.relation_name.to_lowercase();
        match &relation {
            Some(first) if *first == name => {}
            Some(first) => {
                error = Some(binder_error(if first.is_empty() || name.is_empty() {
                    "COLUMNS cannot mix qualified and unqualified stars"
                } else {
                    "COLUMNS cannot combine stars from different relations"
                }));
            }
            None => relation = Some(name),
        }
    });
    error.map_or(Ok(relation), Err)
}

impl Binder<'_> {
    /// What the SELECT counts by `count(name.*)`, itself or in a macro it calls: nothing unless its FROM clause has a join
    /// that NULL-extends rows.
    pub(super) fn row_marks_of(&self, node: &SelectNode, modifiers: &[ResultModifier]) -> RowMarks {
        let mut marks = RowMarks::default();
        if !extends_rows(&node.from_table) {
            return marks;
        }
        let mut expressions: Vec<Expr> = node.select_list.clone();
        expressions.extend(node.having.iter().chain(&node.qualify).map(|e| (**e).clone()));
        for modifier in modifiers {
            match modifier {
                ResultModifier::Order(orders) => expressions.extend(orders.iter().map(|order| order.expr.clone())),
                ResultModifier::Distinct(targets) => expressions.extend(targets.iter().cloned()),
                ResultModifier::Limit { .. } => {}
            }
        }
        let mut macros: Vec<Arc<MacroCatalogEntry>> = Vec::new();
        while let Some(mut expression) = expressions.pop() {
            let mut bodies = Vec::new();
            visit_expr_mut(&mut expression, &mut |e| {
                if let Some(relation) = counted_relation(e) {
                    marks.counted.push(relation);
                    return;
                }
                let name = match &e.kind {
                    ExprKind::Function(function) if !function.is_operator => &function.name,
                    ExprKind::Window(window) => &window.name,
                    _ => return,
                };
                // (a name that is an error is one when it is bound)
                if let Ok(Some(entry)) = self.find_macro(name, false)
                    && !macros.iter().any(|seen| Arc::ptr_eq(seen, &entry))
                {
                    bodies.extend(entry.macros.iter().filter_map(|function| match &function.body {
                        MacroBody::Scalar(body) => Some((**body).clone()),
                        _ => None,
                    }));
                    macros.push(entry);
                }
            });
            expressions.append(&mut bodies);
        }
        marks
    }

    /// Binds a side of a join, which the join can NULL-extend or not.
    pub(super) fn bind_join_side(&mut self, side: &TableRef, extended: bool) -> Result<LogicalOperator> {
        let around = self.row_marks.extended;
        self.row_marks.extended |= extended;
        let plan = self.bind_table_ref(side);
        self.row_marks.extended = around;
        plan
    }

    /// `BindRowPresence`: puts a projection with a [`ROW_MARK`] around the relation just bound, if its rows are counted
    /// and it has no row id to count them by.
    pub(super) fn mark_rows(&mut self, plan: LogicalOperator, before: usize) -> LogicalOperator {
        let [binding] = &self.bind_context.bindings[before..] else {
            return plan;
        };
        let counted = |name: &String| binding.alias.eq_ignore_ascii_case(name) || binding.column_index(name).is_some();
        if !self.row_marks.extended || has_row_id(binding) || !self.row_marks.counted.iter().any(counted) {
            return plan;
        }
        let columns = plan.column_bindings();
        let in_order = |(at, column): (usize, &ColumnBinding)| *column == ColumnBinding::new(binding.table_index, at);
        if !columns.iter().enumerate().all(in_order) {
            return plan;
        }
        let mark = columns.len();
        let mut expressions: Vec<BoundExpr> = columns
            .into_iter()
            .zip(plan.types())
            .map(|(column, ty)| {
                let name = binding.names.get(column.column_index).cloned().unwrap_or_default();
                BoundExpr::column_ref(column, ty, name)
            })
            .collect();
        expressions.push(BoundExpr::constant(Value::boolean(true)));
        let table_index = self.generate_table_index();
        let binding = self.bind_context.bindings.last_mut().expect("one was added");
        let inner = std::mem::replace(&mut binding.table_index, table_index);
        self.mark_columns.insert(table_index, mark);
        // a scan that is told which of its columns are read is still told
        if let Some(order) = self.column_orders.get(&inner).cloned() {
            self.column_orders.insert(table_index, order);
        }
        LogicalOperator::new(
            LogicalOperatorKind::Projection {
                table_index,
                expressions,
            },
            vec![plan],
        )
    }

    /// The mark of the relation with this table index, called `t.*` in plans and errors. A name that a query gives leads
    /// to none.
    pub(super) fn bind_row_mark(&self, table_index: &str) -> Option<BoundExpr> {
        let table_index: usize = table_index.parse().ok()?;
        let column = *self.mark_columns.get(&table_index)?;
        let relation = self
            .bind_context
            .bindings
            .iter()
            .find(|b| b.table_index == table_index)?;
        let binding = ColumnBinding::new(table_index, column);
        let name = format!("{}.*", relation.alias);
        Some(BoundExpr::column_ref(binding, LogicalType::BOOLEAN, name))
    }

    /// `Binder::TryRewriteQualifiedCountStar`: `count(t.*)` skips the rows an outer join made up.
    pub(super) fn rewrite_qualified_count_star(&self, expr: &mut Expr) {
        self.rewrite_count_star(expr, true);
    }

    /// The same, for groups without the marks of rows, which are no column of a group.
    fn rewrite_count_star(&self, expr: &mut Expr, by_mark: bool) {
        let name = expr.to_string();
        let ExprKind::Function(function) = &mut expr.kind else {
            return;
        };
        let ExprKind::Star(star) = &function.args[0].expr.kind else {
            return;
        };
        let bindings = &self.bind_context.bindings;
        // `struct.*` counts the rows of the struct's relation
        let binding = bindings
            .iter()
            .find(|b| b.alias.eq_ignore_ascii_case(&star.relation_name))
            .or_else(|| bindings.iter().find(|b| b.column_index(&star.relation_name).is_some()));
        // `GetCountStarArgument`
        let argument = match binding {
            Some(binding) if !self.null_extended.contains(&binding.table_index) => None,
            Some(binding) if has_row_id(binding) => {
                Some(Expr::column(vec![binding.alias.clone(), "rowid".to_string()]))
            }
            Some(binding) if by_mark && self.mark_columns.contains_key(&binding.table_index) => {
                Some(Expr::column(vec![
                    binding.table_index.to_string(),
                    ROW_MARK.to_string(),
                ]))
            }
            // `GetGroupedCountStarArgument`: of a group, the columns it is grouped by tell
            Some(binding) => {
                use pintaildb_parser::ast::OperatorType;
                let children: Vec<Expr> = binding
                    .names
                    .iter()
                    .map(|name| {
                        let column = Expr::column(vec![binding.alias.clone(), name.clone()]);
                        Expr::operator(OperatorType::IsNotNull, vec![column])
                    })
                    .collect();
                let any = Expr::from(ExprKind::Conjunction { and: false, children });
                Some(Expr::from(ExprKind::Case {
                    checks: vec![(any, Expr::constant(Literal::integer(1)))],
                    else_expr: Box::new(Expr::constant(Literal::null())),
                    simple: Default::default(),
                }))
            }
            // no relation of that name: the reference fails to bind
            None => Some(Expr::column(vec![star.relation_name.clone(), "rowid".to_string()])),
        };
        match argument {
            Some(argument) => function.args[0].expr = argument,
            None => {
                function.args.clear();
                function.name.name = "count_star".to_string();
            }
        }
        if expr.alias.is_empty() {
            expr.alias = name;
        }
    }

    /// `count(t.*) OVER (..)`: the window function's arguments rewritten as an aggregate's are.
    pub(super) fn rewrite_window_count_star(&self, expr: &mut Expr) -> bool {
        let name = expr.to_string();
        let ExprKind::Window(window) = &mut expr.kind else {
            return false;
        };
        if window.distinct {
            return false;
        }
        let mut call = FunctionExpr::new(&window.name.name, Vec::new());
        call.args = window.args.clone();
        let mut call = Expr::from(ExprKind::Function(call));
        if !is_qualified_count_star(&call) {
            return false;
        }
        let relation = counted_relation(&call).expect("checked above");
        let bindings = &self.bind_context.bindings;
        let is_struct = !bindings.iter().any(|b| b.alias.eq_ignore_ascii_case(&relation))
            && bindings.iter().any(|b| b.column_index(&relation).is_some());
        self.rewrite_count_star(&mut call, !self.grouped || is_struct);
        let ExprKind::Function(mut function) = call.kind else {
            unreachable!("a function");
        };
        // `GetGroupedStructCountStarArgument`: a group counts if one of its rows is a row of the struct's relation
        if self.grouped && is_struct {
            for argument in &mut function.args {
                let mark = std::mem::replace(&mut argument.expr, Expr::constant(Literal::null()));
                let mut max = FunctionExpr::new("max", vec![mark]);
                max.name.qualification = vec!["system".to_string(), "main".to_string()];
                argument.expr = max.into();
            }
        }
        window.name.name = function.name.name;
        window.args = function.args;
        if expr.alias.is_empty() {
            expr.alias = name;
        }
        true
    }

    /// A `*` inside of `COLUMNS` is the list of the names it stands for.
    fn columns_argument(&self, argument: &mut Expr) -> Result<()> {
        let mut error = None;
        visit_expr_mut(argument, &mut |e| {
            let ExprKind::Star(star) = &e.kind else {
                return;
            };
            if star.columns {
                error = Some(binder_error(
                    "COLUMNS expression is not allowed inside another COLUMNS expression",
                ));
                return;
            }
            if !star.replace_list.is_empty() {
                error = Some(binder_error(
                    "STAR expression with REPLACE list is only allowed as the root element of COLUMNS",
                ));
                return;
            }
            if !star.rename_list.is_empty() {
                error = Some(binder_error(
                    "STAR expression with RENAME list is only allowed as the root element of COLUMNS",
                ));
                return;
            }
            match self.generate_all_columns(star) {
                Ok(columns) => {
                    let names = columns
                        .iter()
                        .map(|c| Expr::constant(Literal::string(columns_string(c))))
                        .collect();
                    *e = FunctionExpr::new("list_value", names).into();
                }
                Err(e) => error = Some(e),
            }
        });
        error.map_or(Ok(()), Err)
    }

    /// `FindStarExpression` below the root: rewrites `count(t.*)` and returns the `COLUMNS` of `expr`.
    fn find_columns(&self, expr: &mut Expr) -> Result<(Option<StarExpr>, bool)> {
        let mut found: Option<StarExpr> = None;
        let mut unpacked = false;
        let mut error = None;
        visit_expr_mut(expr, &mut |e| {
            if error.is_some() {
                return;
            }
            if is_qualified_count_star(e) {
                self.rewrite_qualified_count_star(e);
                return;
            }
            if self.rewrite_window_count_star(e) {
                return;
            }
            if let ExprKind::Operator {
                op: OperatorType::Unpack,
                children,
            } = &e.kind
            {
                // `FindStarExpression`: the child has a star or COLUMNS, and no UNPACK of its own
                let (mut has_star, mut nested) = (false, false);
                if let Some(child) = children.first() {
                    // a COLUMNS argument is checked as one, so the walk stays out of it
                    visit_expr_mut(&mut child.clone(), &mut |c| match &mut c.kind {
                        ExprKind::Star(star) => {
                            has_star = true;
                            star.expr = None;
                        }
                        ExprKind::Operator {
                            op: OperatorType::Unpack,
                            ..
                        } => nested = true,
                        _ => {}
                    });
                }
                if !has_star || nested {
                    error = Some(binder_error(
                        "UNPACK can only be used in combination with a STAR (*) expression or COLUMNS expression",
                    ));
                    return;
                }
                unpacked = true;
                return;
            }
            let ExprKind::Star(star) = &mut e.kind else {
                return;
            };
            if !star.columns {
                error = Some(binder_error(
                    "STAR expression is only allowed as the root element of an expression. Use COLUMNS(*) instead.",
                ));
                return;
            }
            if let Some(argument) = &mut star.expr {
                // before the stars in it become lists of names
                match columns_relation(&star.relation_name, argument) {
                    Ok(Some(relation)) => star.relation_name = relation,
                    Ok(None) => {}
                    Err(e) => {
                        error = Some(e);
                        return;
                    }
                }
                if let Err(e) = self.columns_argument(argument) {
                    error = Some(e);
                    return;
                }
            }
            match &found {
                Some(existing) if existing != star => {
                    error = Some(binder_error(
                        "Multiple different STAR/COLUMNS in the same expression are not supported",
                    ));
                }
                _ => found = Some(star.clone()),
            }
        });
        if let Some(error) = error {
            return Err(error);
        }
        if unpacked && found.is_none() {
            let mut inner_found = None;
            let mut plain_star = None;
            visit_expr_mut(expr, &mut |e| {
                if let ExprKind::Operator {
                    op: OperatorType::Unpack,
                    children,
                } = &mut e.kind
                {
                    if let ExprKind::Star(star) = &mut children[0].kind {
                        if star.columns {
                            inner_found = Some(star.clone());
                        } else {
                            plain_star = Some(star.clone());
                        }
                    } else {
                        error = Some(binder_error(
                            "UNPACK can only be used in combination with a STAR (*) expression or COLUMNS expression",
                        ));
                    }
                }
            });
            if let Some(error) = error {
                return Err(error);
            }
            found = inner_found.or(plain_star);
        }
        Ok((found, unpacked))
    }

    /// The columns a `COLUMNS(expr)` selects of `columns`, and the regex if `expr` is one.
    fn filter_columns(&self, star: &StarExpr, columns: Vec<Expr>) -> Result<(Vec<Expr>, Option<Regex>)> {
        let Some(argument) = &star.expr else {
            return Ok((columns, None));
        };
        // `ParameterNotResolvedException`: a parameter is not foldable while the statement is prepared
        if self.parameters.as_ref().is_some_and(|p| p.values.is_none()) && super::macros::has_parameter(argument) {
            return Err(pintaildb_common::Error::new(
                pintaildb_common::ErrorKind::ParameterNotResolved,
                "Parameter types could not be resolved",
            ));
        }
        // `TableFunctionBinder`: no columns, but the client's variables and settings
        let mut binder = Binder::with_options(self.catalog, self.options.clone());
        self.share_lookup(&mut binder);
        binder.macro_arguments = self.macro_arguments.clone();
        binder.parameters = self.parameters.clone();
        // `BindInEnclosingScope`: a name no lambda has may be a select list alias of an enclosing query
        binder.outer_aliases = self.outer_aliases.clone();
        let bound = match binder.bind_expression(argument) {
            Ok(bound) => bound,
            // `TryBindLambdaOrJson`: an arrow lambda that does not bind is reported as deprecated
            Err(_) if !self.options.single_arrow_lambdas && has_arrow_lambda(argument) => {
                return Err(binder_error(super::lambda::DEPRECATED_ARROW));
            }
            Err(error) => {
                // `TableFunctionBinder::BindColumnReference`: a name that is no lambda parameter
                let name = error
                    .message
                    .strip_prefix("Referenced column \"")
                    .and_then(|rest| rest.strip_suffix("\" was not found because the FROM clause is missing"));
                if let Some(name) = name {
                    return Err(binder_error(format!(
                        "Failed to bind \"{name}\" - COLUMNS expression can only contain lambda parameters"
                    )));
                }
                return Err(error);
            }
        };
        if !bound.is_foldable() {
            return Err(binder_error("Unsupported expression in COLUMNS"));
        }
        let value = evaluate_scalar(&bound)?;
        match value.logical_type().id() {
            LogicalTypeId::Varchar | LogicalTypeId::StringLiteral => {
                if value.is_null() {
                    return Err(binder_error("COLUMNS does not support NULL as regex argument"));
                }
                let pattern = value.try_to_string()?;
                let regex = Regex::new(&pattern)
                    .map_err(|e| binder_error(format!("Failed to compile regex \"{pattern}\": {e}")))?;
                let names: Vec<String> = columns.iter().filter_map(resolved_column).collect();
                let selected: Vec<Expr> = columns
                    .into_iter()
                    .filter(|c| resolved_column(c).is_some_and(|name| regex.is_match(&name)))
                    .collect();
                if selected.is_empty() {
                    let scores = names
                        .into_iter()
                        .map(|name| {
                            let score = similarity_rating(&name, &pattern);
                            (name, score)
                        })
                        .collect();
                    return Err(binder_error(format!(
                        "No matching columns found that match regex \"{pattern}\"{}",
                        candidates_message(&top_n_strings(scores), "Did you mean")
                    )));
                }
                Ok((selected, Some(regex)))
            }
            LogicalTypeId::List
                if value
                    .logical_type()
                    .child_type()
                    .is_some_and(|child| child.id() == LogicalTypeId::Varchar) =>
            {
                let items = match value.data() {
                    ValueData::List(items) => items.as_slice(),
                    _ => &[],
                };
                if value.is_null() || items.is_empty() {
                    return Err(binder_error(format!(
                        "Star expression \"{}\" resulted in an empty set of columns",
                        Expr::from(ExprKind::Star(star.clone()))
                    )));
                }
                let mut wanted = Vec::with_capacity(items.len());
                for item in items {
                    if item.is_null() {
                        return Err(binder_error(
                            "Columns expression does not support NULL input parameters",
                        ));
                    }
                    wanted.push((item.try_to_string()?, false));
                }
                let mut selected = Vec::new();
                for column in columns {
                    let name = columns_string(&column);
                    let matches: Vec<_> = wanted
                        .iter_mut()
                        .filter(|(n, _)| n.eq_ignore_ascii_case(&name))
                        .collect();
                    if matches.is_empty() {
                        continue;
                    }
                    matches.into_iter().for_each(|m| m.1 = true);
                    selected.push(column);
                }
                if let Some((name, _)) = wanted.iter().find(|(_, seen)| !seen) {
                    return Err(binder_error(format!(
                        "Column \"{name}\" was selected but was not found in the FROM clause"
                    )));
                }
                Ok((selected, None))
            }
            _ => Err(binder_error(
                "COLUMNS expects either a VARCHAR argument (regex) or a LIST of VARCHAR (list of columns)",
            )),
        }
    }

    /// `Binder::ExpandStarExpression`.
    pub(super) fn expand_star_expression(&self, expr: &Expr, result: &mut Vec<Expr>) -> Result<()> {
        let mut expr = expr.clone();
        transform_star_like(&mut expr)?;
        if let ExprKind::Star(star) = &expr.kind
            && is_plain_star(&expr)
        {
            // `ReplaceStarExpression`: an alias of the star names every column it stands for
            let alias = &expr.alias;
            result.extend(self.generate_all_columns(star)?.into_iter().map(|mut column| {
                if !alias.is_empty() {
                    column.alias.clone_from(alias);
                }
                column
            }));
            return Ok(());
        }
        let (found, unpacked) = self.find_columns(&mut expr)?;
        let Some(star) = found else {
            result.push(expr);
            return Ok(());
        };
        let (columns, regex) = self.filter_columns(&star, self.generate_all_columns(&star)?)?;
        if unpacked {
            if matches!(
                &expr.kind,
                ExprKind::Operator {
                    op: OperatorType::Unpack,
                    ..
                }
            ) {
                return Err(binder_error(
                    "*COLUMNS not allowed at the root level, use COLUMNS instead",
                ));
            }
            if columns.is_empty() {
                return Err(binder_error(
                    "*COLUMNS() expanded to zero columns, which is not supported in this place",
                ));
            }
            let expanded: Vec<Expr> = columns.iter().map(without_aliases).collect();
            replace_unpacked(&mut expr, &expanded)?;
            result.push(expr);
            return Ok(());
        }
        for column in &columns {
            let mut new_expr = expr.clone();
            visit_expr_mut(&mut new_expr, &mut |e| {
                if matches!(&e.kind, ExprKind::Star(star) if star.columns) {
                    let alias = std::mem::take(&mut e.alias);
                    *e = column.clone();
                    if !alias.is_empty() {
                        e.alias = alias;
                    }
                }
            });
            if star.columns
                && let Some(name) = resolved_column(column)
            {
                if new_expr.alias.is_empty() {
                    new_expr.alias = name;
                } else {
                    new_expr.alias = replace_columns_alias(&new_expr.alias, &name, regex.as_ref())?;
                }
            }
            result.push(new_expr);
        }
        Ok(())
    }

    /// `Binder::NormalizeFilterStarExpression`: a star in the FILTER of an aggregate or a window
    /// expands within the filter, into a conjunction, before the select list expands.
    pub(super) fn normalize_filter_stars(&self, expr: &mut Expr) -> Result<()> {
        let mut error = None;
        visit_expr_mut(expr, &mut |e| {
            let filter = match &mut e.kind {
                ExprKind::Function(function) => function.filter.as_mut(),
                ExprKind::Window(window) => window.filter.as_mut(),
                _ => None,
            };
            if let Some(filter) = filter
                && error.is_none()
            {
                match self.bind_where_star_expression(filter) {
                    Ok(normalized) => **filter = normalized,
                    Err(e) => error = Some(e),
                }
            }
        });
        error.map_or(Ok(()), Err)
    }

    /// `Binder::BindWhereStarExpression`.
    pub(super) fn bind_where_star_expression(&self, expr: &Expr) -> Result<Expr> {
        if let ExprKind::Conjunction { and: true, children } = &expr.kind {
            let children = children
                .iter()
                .map(|c| self.bind_where_star_expression(c))
                .collect::<Result<Vec<_>>>()?;
            return Ok(ExprKind::Conjunction { and: true, children }.into());
        }
        if matches!(&expr.kind, ExprKind::Star(star) if !star.columns) {
            return Err(binder_error(
                "STAR expression is not allowed in the WHERE clause. Use COLUMNS(*) instead.",
            ));
        }
        let mut conditions = Vec::new();
        self.expand_star_expression(expr, &mut conditions)?;
        if conditions.is_empty() {
            return Err(binder_error("COLUMNS expansion resulted in empty set of columns"));
        }
        if conditions.len() == 1 {
            return Ok(conditions.remove(0));
        }
        Ok(ExprKind::Conjunction {
            and: true,
            children: conditions,
        }
        .into())
    }
}

/// `AddChild`: the expression under an UNPACK once for each column, with the column in place
/// of its star.
fn unpacked(unpack: &Expr, columns: &[Expr]) -> Vec<Expr> {
    let ExprKind::Operator { children, .. } = &unpack.kind else {
        return Vec::new();
    };
    let Some(inner) = children.first() else {
        return Vec::new();
    };
    columns
        .iter()
        .map(|column| {
            let mut expr = inner.clone();
            visit_expr_mut(&mut expr, &mut |e| {
                if matches!(&e.kind, ExprKind::Star(_)) {
                    *e = column.clone();
                }
            });
            expr
        })
        .collect()
}

/// `ReplaceUnpackedStarExpression`: `f(*COLUMNS(*))` passes every column.
fn replace_unpacked(expr: &mut Expr, columns: &[Expr]) -> Result<()> {
    fn is_unpack(expr: &Expr) -> bool {
        matches!(
            &expr.kind,
            ExprKind::Operator {
                op: OperatorType::Unpack,
                ..
            }
        )
    }
    let mut error = None;
    visit_expr_mut(expr, &mut |e| match &mut e.kind {
        ExprKind::Operator { op, children }
            if !matches!(op, OperatorType::Coalesce | OperatorType::In | OperatorType::NotIn)
                && children.iter().any(is_unpack) =>
        {
            let name = match op {
                OperatorType::Not => "OPERATOR_NOT",
                OperatorType::IsNull => "OPERATOR_IS_NULL",
                OperatorType::IsNotNull => "OPERATOR_IS_NOT_NULL",
                OperatorType::Unpack => "OPERATOR_UNPACK",
                OperatorType::Try => "OPERATOR_TRY",
                OperatorType::ArrayExtract => "ARRAY_EXTRACT",
                OperatorType::ArraySlice => "ARRAY_SLICE",
                OperatorType::StructExtract => "STRUCT_EXTRACT",
                // `construct_array(...)` and `ARRAY[...]`; a list `[...]` is a call of `list_value`
                OperatorType::ArrayConstructor => "ARRAY_CONSTRUCTOR",
                _ => "GROUPING_FUNCTION",
            };
            error.get_or_insert_with(|| {
                binder_error(format!(
                    "*COLUMNS() can not be used together with the '{name}' operator"
                ))
            });
        }
        // `ReplaceInFunction`
        ExprKind::Function(function)
            if function.args.iter().any(|a| is_unpack(&a.expr))
                || function.order_by.iter().any(|o| is_unpack(&o.expr)) =>
        {
            let mut args = Vec::new();
            for argument in std::mem::take(&mut function.args) {
                if is_unpack(&argument.expr) {
                    args.extend(
                        unpacked(&argument.expr, columns)
                            .into_iter()
                            .map(pintaildb_parser::ast::FunctionArgument::positional),
                    );
                } else {
                    args.push(argument);
                }
            }
            function.args = args;
            for order in &mut function.order_by {
                if !is_unpack(&order.expr) {
                    continue;
                }
                // an ORDER BY key has to stay one key
                let mut keys = unpacked(&order.expr, columns);
                if keys.len() != 1 {
                    error.get_or_insert_with(|| {
                        pintaildb_common::Error::new(
                            pintaildb_common::ErrorKind::NotImplemented,
                            "*COLUMNS(...) is not supported in the order expression",
                        )
                    });
                    return;
                }
                order.expr = keys.remove(0);
            }
        }
        ExprKind::Operator { children, .. } | ExprKind::Conjunction { children, .. }
            if children.iter().any(is_unpack) =>
        {
            let mut result = Vec::new();
            for child in std::mem::take(children) {
                if is_unpack(&child) {
                    result.extend(unpacked(&child, columns));
                } else {
                    result.push(child);
                }
            }
            *children = result;
        }
        _ => {}
    });
    error.map_or(Ok(()), Err)
}

/// `QueryResult::DeduplicateColumns`: repeated names get `_1`, `_2`, ...
pub(super) fn deduplicate_columns(names: &mut [String]) {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for name in names.iter_mut() {
        let key = name.to_lowercase();
        match seen.get(&key).copied() {
            None => {
                seen.insert(key, 1);
            }
            Some(mut count) => {
                let mut candidate = format!("{name}_{count}");
                while seen.contains_key(&candidate.to_lowercase()) {
                    count += 1;
                    candidate = format!("{name}_{count}");
                }
                seen.insert(key, count + 1);
                seen.insert(candidate.to_lowercase(), 1);
                *name = candidate;
            }
        }
    }
}

/// The text of a constant as a value of any type (`Value::ToString`).
pub(super) fn value_text(value: &Value) -> Result<String> {
    if value.is_null() {
        return Ok("NULL".to_string());
    }
    value.try_to_string()
}

pub(super) fn literal_text(literal: &Literal) -> String {
    match literal.kind {
        LiteralKind::Null => "NULL".to_string(),
        _ => literal.text.clone(),
    }
}

/// Whether `expr` has a lambda written with the deprecated arrow.
fn has_arrow_lambda(expr: &Expr) -> bool {
    let mut found = false;
    visit_expr_mut(&mut expr.clone(), &mut |e| {
        found |= matches!(
            e.kind,
            ExprKind::Lambda {
                syntax: pintaildb_parser::ast::LambdaSyntax::Arrow,
                ..
            }
        );
    });
    found
}
