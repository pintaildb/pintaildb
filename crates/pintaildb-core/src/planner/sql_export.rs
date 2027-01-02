// Ported from cpp-baseline/src/planner/sql_export/*.cpp, cpp-baseline/src/parser/expression/value_expression.cpp
// (`ConstantExpression::FromValue`) and cpp-baseline/src/parser/peg/sql_formatter.cpp @ rust-port-baseline
//
//! `EXPLAIN (SQL)`: SQL that computes what an optimized logical plan computes
//! (`LogicalPlanSQLExporter`).
//!
//! Each operator becomes a relation: a SELECT whose columns are the operator's column bindings, in
//! order. A parent reads a relation through its columns. Where the parent's clause can go into the
//! relation's SELECT without changing what it means (a filter into WHERE, a projection into the
//! SELECT list, an aggregate over a plain scan), it does. Otherwise the relation becomes a subquery
//! `(...) AS rN(c0, c1, ...)`, as `CreateSubquery` makes it in C++.
//!
//! The plans differ from those of C++ in places (subqueries can remain plans of their own, there
//! are lateral joins), so this follows the design of the C++ exporter rather than its code.

use super::expression::{
    BoundAggregate, BoundExpr, BoundExprKind, BoundOperator, BoundWindow, ColumnBinding, LambdaKind, SequenceOp,
    SubqueryKind, WindowFunction,
};
use super::logical::{
    BoundOrderByNode, COLUMN_IDENTIFIER_ROW_ID, JoinCondition, LogicalOperator, LogicalOperatorKind as Op,
};
use crate::catalog::TableCatalogEntry;
use pintaildb_common::sort_key::{NullOrder as SortNulls, OrderModifiers, OrderType as SortOrder};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_parser::ast::{
    self, CastType, ComparisonOp, CteInfo, CteMaterialize, Expr, ExprKind, FunctionArgument, FunctionExpr, GroupByNode,
    JoinRef, JoinRefType, JoinType, Literal, NullOrder, OperatorType, OrderByNode, OrderType, QualifiedName, QueryNode,
    QueryNodeKind, RecursiveCteNode, ResultModifier, SelectNode, SelectStatement, SetOpType, SetOperationNode,
    SubqueryType, TableRef, TableRefKind, WindowExpr,
};
use std::collections::{BTreeSet, HashMap};

/// Why a plan has no SQL (an `UNSUPPORTED_*` issue of C++).
pub type Unsupported = String;
type Res<T> = std::result::Result<T, Unsupported>;

/// The name of the database a table is in, to qualify it with.
pub type DatabaseOf<'a> = &'a dyn Fn(&TableCatalogEntry) -> Option<String>;

/// `Expression::CanThrow`, which the optimizer knows: passed in, as the planner sits below it.
pub type CanThrow<'a> = &'a dyn Fn(&BoundExpr) -> bool;

/// Whether an aggregate function can fail on the arguments it binds (`FunctionErrors::CAN_THROW_RUNTIME_ERROR`),
/// which the optimizer knows too.
pub type AggregateCanThrow<'a> = &'a dyn Fn(&crate::function::aggregates::AggregateFunction, &[BoundExpr]) -> bool;

/// `LogicalPlanSQLExporter::Export`: the SQL of `plan`, its result columns named `output_names`
/// when given (they are not for a statement that reports a count).
pub fn export_plan(
    plan: &LogicalOperator,
    output_names: Option<&[String]>,
    database_of: DatabaseOf,
    can_throw: CanThrow,
    aggregate_can_throw: AggregateCanThrow,
) -> Res<String> {
    let mut exporter = Exporter {
        next_alias: 0,
        ctes: Vec::new(),
        working: Vec::new(),
        outer: Vec::new(),
        lambdas: Vec::new(),
        delims: Vec::new(),
        database_of,
        can_throw,
        aggregate_can_throw,
    };
    if let Some(statement) = exporter.statement(plan, output_names)? {
        return finish_sql(&statement);
    }
    let relation = exporter.export(plan)?;
    let mut node = match output_names {
        Some(names) => exporter.named_query(relation, names)?,
        None => exporter.query(relation),
    };
    if !exporter.ctes.is_empty() {
        let mut ctes = std::mem::take(&mut exporter.ctes);
        ctes.append(&mut node.cte_map.0);
        node.cte_map.0 = ctes;
    }
    finish_sql(&node.to_string())
}

/// The query of a plan, its columns named `names`, as a COPY or CREATE TABLE AS takes it.
pub fn export_query(
    plan: &LogicalOperator,
    names: &[String],
    database_of: DatabaseOf,
    can_throw: CanThrow,
    aggregate_can_throw: AggregateCanThrow,
) -> Res<QueryNode> {
    let mut exporter = Exporter {
        next_alias: 0,
        ctes: Vec::new(),
        working: Vec::new(),
        outer: Vec::new(),
        lambdas: Vec::new(),
        delims: Vec::new(),
        database_of,
        can_throw,
        aggregate_can_throw,
    };
    let relation = exporter.export(plan)?;
    let mut node = exporter.named_query(relation, names)?;
    if !exporter.ctes.is_empty() {
        let mut ctes = std::mem::take(&mut exporter.ctes);
        ctes.append(&mut node.cte_map.0);
        node.cte_map.0 = ctes;
    }
    Ok(node)
}

/// The SQL of a statement, checked and formatted.
pub fn finish_sql(sql: &str) -> Res<String> {
    if sql.len() > MAX_SQL_LENGTH {
        return Err("The SQL of the plan is too long".into());
    }
    Ok(pintaildb_parser::sql_formatter::format_sql(
        sql,
        &pintaildb_parser::sql_formatter::FormatterConfig::default(),
    ))
}

// ---------------------------------------------------------------------------------------------------------------
// Relations
// ---------------------------------------------------------------------------------------------------------------

/// What a column of a SELECT is, as far as moving it into another clause goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// A column of the FROM clause or a constant: it can go anywhere.
    Column,
    /// Computed from the row.
    Computed,
    /// An aggregate or a group of a grouped SELECT.
    Aggregate,
    /// The `__mark_join_marker` of a `JOIN BY (TYPE MARK)` in the FROM clause, which is there by
    /// that name only.
    Mark,
    Window,
    Unnest,
}

#[derive(Debug, Clone)]
struct Column {
    expr: Expr,
    kind: Kind,
    volatile: bool,
    /// computed by something that can fail (`CanThrow`): it stays where it was evaluated
    throws: bool,
}

impl Column {
    fn plain(expr: Expr) -> Self {
        Self {
            expr,
            kind: Kind::Column,
            volatile: false,
            throws: false,
        }
    }
}

/// A SELECT being built, the columns over `from`.
#[derive(Debug, Clone)]
struct Select {
    from: TableRef,
    filters: Vec<Expr>,
    /// whether a filter has effects (`HasSafePredicates`): more filters next to it could change
    /// how often it runs
    unsafe_filters: bool,
    /// with a GROUP BY: the group expressions, and the grouping sets over them
    groups: Option<GroupByNode>,
    having: Vec<Expr>,
    columns: Vec<Column>,
    distinct: bool,
    /// DISTINCT ON these, with `distinct`
    distinct_on: Vec<Expr>,
    /// USING SAMPLE, which comes after FROM and before WHERE
    sample: Option<ast::SampleOptions>,
    order: Vec<OrderByNode>,
    /// LIMIT, OFFSET, and whether the limit is a percentage
    limit: Option<(Option<Expr>, Option<Expr>, bool)>,
}

impl Select {
    fn new(from: TableRef, columns: Vec<Column>) -> Self {
        Self {
            from,
            filters: Vec::new(),
            unsafe_filters: false,
            groups: None,
            having: Vec::new(),
            columns,
            distinct: false,
            distinct_on: Vec::new(),
            sample: None,
            order: Vec::new(),
            limit: None,
        }
    }

    /// Without clauses past WHERE: what another clause can be added to.
    fn is_simple(&self) -> bool {
        self.groups.is_none() && !self.distinct && self.order.is_empty() && self.limit.is_none()
    }

    /// `CompositionScope`: a SELECT that what reads it can be merged into, which a sample keeps to itself.
    fn composable(&self) -> bool {
        self.sample.is_none() && self.from.sample.is_none()
    }

    /// `PlainScope`: a SELECT of the columns of its FROM, as they are, with no more than a WHERE.
    fn is_plain_scope(&self) -> bool {
        self.is_simple()
            && self.sample.is_none()
            && self.from.sample.is_none()
            && !matches!(self.from.kind, TableRefKind::Empty)
            && self
                .columns
                .iter()
                .all(|c| matches!(c.expr.kind, ExprKind::ColumnRef(_)))
    }

    /// `PlainScope`: columns of the FROM clause, filtered.
    fn is_plain(&self) -> bool {
        // (a filter that can fail must not see the rows another one removes)
        self.is_simple()
            && self.sample.is_none()
            && self.from.sample.is_none()
            && !self.unsafe_filters
            && self.columns.iter().all(is_leaf)
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
enum Body {
    Select(Select),
    /// A set operation.
    Node(QueryNode),
}

#[derive(Debug, Clone)]
struct Field {
    binding: ColumnBinding,
    ty: LogicalType,
}

/// `LogicalPlanSQLExportRelation`: the SQL of an operator, a column per binding of it.
#[derive(Debug, Clone)]
struct Relation {
    body: Body,
    fields: Vec<Field>,
}

/// What expressions of an operator read: the SQL of the columns of its children.
#[derive(Default)]
struct Scope {
    columns: HashMap<ColumnBinding, (Column, LogicalType)>,
}

impl Scope {
    fn of(select: &Select, fields: &[Field]) -> Self {
        let mut scope = Self::default();
        scope.add(select, fields);
        scope
    }

    fn add(&mut self, select: &Select, fields: &[Field]) {
        for (column, field) in select.columns.iter().zip(fields) {
            self.columns.insert(field.binding, (column.clone(), field.ty.clone()));
        }
    }
}

fn field_name(i: usize) -> String {
    format!("c{i}")
}

fn conjoin(mut predicates: Vec<Expr>) -> Option<Box<Expr>> {
    match predicates.len() {
        0 => None,
        1 => predicates.pop().map(Box::new),
        _ => Some(Box::new(
            ExprKind::Conjunction {
                and: true,
                children: predicates,
            }
            .into(),
        )),
    }
}

fn system_function(name: &str, args: Vec<Expr>) -> Expr {
    let mut function = FunctionExpr::new(name, args);
    function.name.qualification = vec!["system".into(), "main".into()];
    function.into()
}

/// `ExpressionSize`: how many expressions `expr` is, itself and those nested in it.
fn expr_size(expr: &Expr) -> usize {
    let mut copy = expr.clone();
    let mut size = 0;
    pintaildb_parser::transformer::visit_expr_mut(&mut copy, &mut |_| size += 1);
    size
}

/// `IsLeaf`: a column read as it is, which can be written again anywhere; a bare integer cannot, as GROUP BY and
/// ORDER BY would read it as a position.
fn is_leaf(column: &Column) -> bool {
    match &column.expr.kind {
        ExprKind::ColumnRef(_) => true,
        ExprKind::Constant(literal) => literal.kind == ast::LiteralKind::Null,
        _ => false,
    }
}

/// `SQLExportHelpers::IsConstantOrderKey`: a key that sorts nothing, bound or as it exports. Written out, a
/// constant can be a column position, or an error where `order_by_non_integer_literal` is off.
fn constant_key(bound: &BoundExpr, exported: &Expr) -> bool {
    matches!(bound.kind, BoundExprKind::Constant(_)) || matches!(exported.kind, ExprKind::Constant(_))
}

/// The arguments of an aggregate as it was called: a holistic one with several keeps them packed in
/// one STRUCT of fields `a0`, `a1`, ... (`bind_aggregate`), cast to the struct of their types, which SQL spells as
/// the arguments again. The fraction of a quantile is the DOUBLE (or DOUBLE[]) its overloads take, which is C++'s
/// bound child; the exact value its rank arithmetic uses stays in the bind data (the packed struct).
fn holistic_arguments(a: &BoundAggregate) -> Vec<BoundExpr> {
    let unpacked = |packed: &BoundExpr| -> Option<Vec<BoundExpr>> {
        // folded to one STRUCT constant: its fields are the constant arguments
        if let BoundExprKind::Constant(value) = &packed.kind
            && let pintaildb_common::value::ValueData::Struct(values) = value.data()
        {
            let fields = packed.return_type.struct_children();
            let named = fields.iter().enumerate().all(|(i, (name, _))| *name == format!("a{i}"));
            if !named || fields.len() != values.len() || values.len() <= 1 {
                return None;
            }
            return Some(values.iter().map(|value| BoundExpr::constant(value.clone())).collect());
        }
        let (inner, target) = match &packed.kind {
            BoundExprKind::Cast { child, .. } => (&**child, &packed.return_type),
            _ => (packed, &packed.return_type),
        };
        let BoundExprKind::Function { function, children, .. } = &inner.kind else {
            return None;
        };
        let fields = target.struct_children();
        let named = fields.iter().enumerate().all(|(i, (name, _))| *name == format!("a{i}"));
        if function.name != "struct_pack" || children.len() <= 1 || !named || fields.len() != children.len() {
            return None;
        }
        Some(
            children
                .iter()
                .zip(fields)
                .map(|(child, (_, ty))| {
                    if child.return_type == *ty {
                        child.clone()
                    } else {
                        child.clone().cast_to(ty, false)
                    }
                })
                .collect(),
        )
    };
    if !matches!(a.function.kind, crate::function::aggregates::AggregateKind::Holistic(_)) {
        return a.children.clone();
    }
    // the arguments apart, as a plan has them, or packed into one STRUCT
    let mut arguments = match a.children.as_slice() {
        [packed] => match unpacked(packed) {
            Some(arguments) => arguments,
            None => return a.children.clone(),
        },
        children => children.to_vec(),
    };
    if matches!(a.function.name.as_str(), "quantile_disc" | "quantile_cont" | "quantile")
        && let [_, fraction] = arguments.as_mut_slice()
    {
        let target = if matches!(fraction.return_type.id(), LogicalTypeId::List | LogicalTypeId::Array) {
            LogicalType::list(LogicalType::DOUBLE)
        } else {
            LogicalType::DOUBLE
        };
        if fraction.return_type != target {
            // a constant fraction is folded, as the bound child of C++ is
            *fraction = match &fraction.kind {
                BoundExprKind::Constant(value) => match crate::function::cast::cast_value(value, &target) {
                    Ok(cast) => BoundExpr::constant(cast),
                    Err(_) => fraction.clone().cast_to(&target, false),
                },
                _ => fraction.clone().cast_to(&target, false),
            };
        }
    }
    arguments
}

fn order_node(modifiers: OrderModifiers, expr: Expr) -> OrderByNode {
    OrderByNode {
        order: match modifiers.order {
            SortOrder::Ascending => OrderType::Ascending,
            SortOrder::Descending => OrderType::Descending,
        },
        nulls: match modifiers.nulls {
            SortNulls::NullsFirst => NullOrder::NullsFirst,
            SortNulls::NullsLast => NullOrder::NullsLast,
        },
        expr,
    }
}

fn cast(ty: &LogicalType, child: Expr, try_cast: bool) -> Expr {
    ExprKind::Cast {
        child: Box::new(child),
        target: CastType::Resolved(sql_cast_type(ty)),
        try_cast,
    }
    .into()
}

/// `SQLCastType`: a collation goes on with COLLATE, outside of the cast.
fn sql_cast_type(ty: &LogicalType) -> LogicalType {
    if ty.id() == LogicalTypeId::Varchar && ty.alias().is_none() {
        LogicalType::VARCHAR
    } else {
        ty.clone()
    }
}

fn collate(ty: &LogicalType, expr: Expr) -> Expr {
    match ty
        .collation()
        .filter(|c| !c.is_empty() && ty.id() == LogicalTypeId::Varchar)
    {
        Some(collation) => ExprKind::Collate {
            child: Box::new(expr),
            collation: collation.to_string(),
        }
        .into(),
        None => expr,
    }
}

/// Whether a VARCHAR below the top of `ty` has a collation (`HasNestedCollation`), which SQL can't
/// spell for a value.
fn has_nested_collation(ty: &LogicalType) -> bool {
    fn any_collation(ty: &LogicalType) -> bool {
        match ty.id() {
            LogicalTypeId::Varchar => ty.collation().is_some_and(|c| !c.is_empty()),
            LogicalTypeId::Struct => ty.struct_children().iter().any(|(_, t)| any_collation(t)),
            _ => ty.child_type().is_some_and(any_collation),
        }
    }
    ty.id() != LogicalTypeId::Varchar && any_collation(ty)
}

/// Whether evaluating `e` more or less often could be seen: it is volatile or raises errors.
fn has_effects(e: &BoundExpr) -> bool {
    fn raises(e: &BoundExpr) -> bool {
        matches!(&e.kind, BoundExprKind::Function { function, .. } if function.name == "error")
            || e.children().into_iter().any(raises)
    }
    e.is_volatile() || raises(e)
}

/// `HasCompositionBarrier`: an expression that decides whether, or for which rows, its input runs.
fn has_composition_barrier(e: &BoundExpr) -> bool {
    matches!(
        &e.kind,
        BoundExprKind::Case { .. }
            | BoundExprKind::ListLambda { .. }
            | BoundExprKind::Operator {
                op: BoundOperator::Try | BoundOperator::HasError | BoundOperator::Coalesce,
                ..
            }
    ) || e.children().into_iter().any(has_composition_barrier)
}

/// The columns of the FROM clause an expression reads.
fn read_bindings(expr: &BoundExpr, out: &mut Vec<ColumnBinding>) {
    if let BoundExprKind::ColumnRef { binding, depth: 0 } = &expr.kind {
        out.push(*binding);
    }
    for child in expr.children() {
        read_bindings(child, out);
    }
    if let BoundExprKind::Subquery { correlated, .. } = &expr.kind {
        for c in correlated {
            read_bindings(c, out);
        }
    }
}

struct Exporter<'a> {
    next_alias: usize,
    /// WITH entries, which go on the outermost query
    ctes: Vec<(String, CteInfo)>,
    /// the recursive CTEs being exported, by their working table, and how often it was read
    working: Vec<(usize, String, usize)>,
    /// the columns of enclosing queries, for correlated references
    outer: Vec<Scope>,
    /// what `Reference(i)` is in the body of a lambda
    lambdas: Vec<Vec<Expr>>,
    /// the duplicate-eliminated joins being exported, by their `delim`: the key values of a left row
    delims: Vec<(usize, Vec<Column>)>,
    database_of: DatabaseOf<'a>,
    can_throw: CanThrow<'a>,
    aggregate_can_throw: AggregateCanThrow<'a>,
}

impl Exporter<'_> {
    fn table_name(&self, table: &TableCatalogEntry) -> QualifiedName {
        let mut qualification = Vec::new();
        if let Some(database) = (self.database_of)(table) {
            qualification.push(database);
        }
        qualification.push(table.schema.clone());
        QualifiedName {
            qualification,
            name: table.name.clone(),
        }
    }

    fn take_ctes(&mut self) -> ast::CteMap {
        ast::CteMap(std::mem::take(&mut self.ctes))
    }

    /// The SQL of a data-modifying plan (`sql_export_dml.cpp`): INSERT of a query into the physical
    /// columns, UPDATE, DELETE and MERGE INTO of the rows the query finds by their row id. A
    /// projection over one with RETURNING is its RETURNING list (`MatchReturningRoot`).
    fn statement(&mut self, plan: &LogicalOperator, names: Option<&[String]>) -> Res<Option<String>> {
        if let Op::Projection { expressions, .. } = &plan.kind
            && let Some(child) = plan.children.first()
            && matches!(
                child.kind,
                Op::Insert { returning: true, .. }
                    | Op::Delete { returning: true, .. }
                    | Op::Update { returning: true, .. }
                    | Op::MergeInto { returning: true, .. }
            )
        {
            return self.dml(child, Some((expressions, names)));
        }
        self.dml(plan, None)
    }

    /// The RETURNING list: the columns of the table by name, and the column the operator adds after them (`rowid`
    /// of a DELETE, `merge_action` of a MERGE).
    fn returning(
        &mut self,
        table: &TableCatalogEntry,
        table_index: usize,
        returning: Option<(&[BoundExpr], Option<&[String]>)>,
        extra: Option<(&str, LogicalType)>,
    ) -> Res<Vec<Expr>> {
        let Some((expressions, names)) = returning else {
            return Ok(Vec::new());
        };
        let mut scope = Scope::default();
        for (i, column) in table.columns.iter().enumerate() {
            scope.columns.insert(
                ColumnBinding::new(table_index, i),
                (
                    Column::plain(Expr::column(vec![column.name.clone()])),
                    column.ty.clone(),
                ),
            );
        }
        if let Some((name, ty)) = extra {
            scope.columns.insert(
                ColumnBinding::new(table_index, table.columns.len()),
                (Column::plain(Expr::column(vec![name.into()])), ty),
            );
        }
        let mut list = Vec::new();
        for (i, e) in expressions.iter().enumerate() {
            let mut expr = self.expr(&scope, e)?;
            expr.alias = names.and_then(|n| n.get(i).cloned()).unwrap_or_else(|| e.alias.clone());
            list.push(expr);
        }
        Ok(list)
    }

    fn target(&self, table: &TableCatalogEntry) -> TableRef {
        TableRefKind::BaseTable {
            name: self.table_name(table),
            at_clause: None,
        }
        .into()
    }

    fn dml(
        &mut self,
        plan: &LogicalOperator,
        returning: Option<(&[BoundExpr], Option<&[String]>)>,
    ) -> Res<Option<String>> {
        match &plan.kind {
            Op::Insert {
                table,
                column_index_map,
                on_conflict,
                table_index,
                ..
            } => {
                let child = self.export_child(plan, 0)?;
                let types = child.fields.iter().map(|f| f.ty.clone()).collect::<Vec<_>>();
                let source = self.wrap(child);
                let mut columns = Vec::new();
                for (i, slot) in column_index_map.iter().enumerate() {
                    let column = match slot {
                        Some(j) => {
                            let mut column = source.columns[*j].clone();
                            if types[*j] != table.columns[i].ty {
                                column.expr = cast(&table.columns[i].ty, column.expr, false);
                            }
                            column
                        }
                        // what the INSERT gives a column it leaves out: its default
                        None => match &table.columns[i].default_value {
                            Some(default) => {
                                let expr = self.expr(&Scope::default(), default)?;
                                let expr = if default.return_type != table.columns[i].ty {
                                    cast(&table.columns[i].ty, expr, false)
                                } else {
                                    expr
                                };
                                Column::plain(expr)
                            }
                            None => Column::plain(self.constant(&Value::null(table.columns[i].ty.clone()))?),
                        },
                    };
                    columns.push(column);
                }
                let mut select = source;
                select.columns = columns;
                let names: Vec<String> = (0..select.columns.len()).map(field_name).collect();
                let node = finish(select, &names);
                let on_conflict = match on_conflict {
                    Some(conflict) => Some(self.on_conflict(table, conflict)?),
                    None => None,
                };
                let returning = self.returning(table, *table_index, returning, None)?;
                let statement = ast::InsertStatement {
                    cte_map: self.take_ctes(),
                    table: self.table_name(table),
                    table_alias: None,
                    by_name: false,
                    columns: table.columns.iter().map(|c| c.name.clone()).collect(),
                    values: ast::InsertValues::Select(Box::new(SelectStatement { node })),
                    on_conflict,
                    returning,
                };
                Ok(Some(statement.to_string()))
            }
            Op::Delete {
                table,
                table_index,
                row_id,
                ..
            } => {
                // `ExportDeleteNode`: the row id is the source's field of the binding the delete reads, named by its
                // place among the source's fields
                let BoundExprKind::ColumnRef { binding, depth: 0 } = &row_id.kind else {
                    return Err("The deleted row-id column was not found in the plan".into());
                };
                let child = self.export_child(plan, 0)?;
                let Some(index) = child.fields.iter().position(|field| field.binding == *binding) else {
                    return Err("The deleted row-id column was not found in the exported source".into());
                };
                let mut select = self.wrap(child);
                let column = select.columns.swap_remove(index);
                select.columns = vec![column];
                let node = finish(select, &[field_name(index)]);
                let condition = ExprKind::Subquery {
                    subquery: Box::new(SelectStatement { node }),
                    subquery_type: SubqueryType::Any,
                    child: Some(Box::new(Expr::column(vec!["rowid".into()]))),
                    comparison: ComparisonOp::Equal,
                };
                let returning = self.returning(table, *table_index, returning, Some(("rowid", LogicalType::BIGINT)))?;
                let statement = ast::DeleteStatement {
                    cte_map: self.take_ctes(),
                    table: self.target(table),
                    using: Vec::new(),
                    condition: Some(Box::new(condition.into())),
                    returning,
                };
                Ok(Some(statement.to_string()))
            }
            Op::Update {
                table,
                columns,
                table_index,
                ..
            } => {
                let child = self.export_child(plan, 0)?;
                let count = child.fields.len();
                let alias = self.alias();
                let node = self.query(child);
                let mut from = TableRef::subquery(SelectStatement { node });
                from.alias = alias.clone();
                from.column_name_alias = (0..count).map(field_name).collect();
                let set_info = ast::UpdateSetInfo {
                    columns: columns.iter().map(|&c| table.columns[c].name.clone()).collect(),
                    expressions: (0..columns.len())
                        .map(|i| Expr::column(vec![alias.clone(), field_name(i)]))
                        .collect(),
                    condition: Some(Box::new(Expr::comparison(
                        ComparisonOp::Equal,
                        Expr::column(vec![table.name.clone(), "rowid".into()]),
                        Expr::column(vec![alias.clone(), field_name(count - 1)]),
                    ))),
                };
                let returning = self.returning(table, *table_index, returning, None)?;
                let statement = ast::UpdateStatement {
                    cte_map: self.take_ctes(),
                    table: self.target(table),
                    set_info,
                    from_table: Some(from),
                    returning,
                };
                Ok(Some(statement.to_string()))
            }
            Op::MergeInto {
                table,
                table_index,
                actions,
                row_id,
                marker,
                ..
            } => {
                if marker.is_some() {
                    return Err("WHEN NOT MATCHED BY SOURCE actions cannot be keyed by the exported row id".into());
                }
                let child = self.export_child(plan, 0)?;
                let fields = child.fields.clone();
                let count = fields.len();
                let alias = self.alias();
                let node = self.query(child);
                let mut from = TableRef::subquery(SelectStatement { node });
                from.alias = alias.clone();
                from.column_name_alias = (0..count).map(field_name).collect();
                let source_select = Select::new(
                    TableRef::empty(),
                    (0..count)
                        .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
                        .collect(),
                );
                let scope = Scope::of(&source_select, &fields);
                let on = Expr::comparison(
                    ComparisonOp::Equal,
                    Expr::column(vec![table.name.clone(), "rowid".into()]),
                    self.expr(&scope, row_id)?,
                );
                let mut sql_actions = Vec::new();
                for (condition, list) in actions {
                    for action in list {
                        let when = action.condition.as_ref().map(|c| self.expr(&scope, c)).transpose()?;
                        let expressions = action
                            .expressions
                            .iter()
                            .map(|e| self.expr(&scope, e))
                            .collect::<Res<Vec<_>>>()?;
                        let mut sql = ast::MergeAction {
                            action_type: action.action_type,
                            condition: when.map(Box::new),
                            update_info: None,
                            by_name: false,
                            insert_columns: Vec::new(),
                            expressions: Vec::new(),
                            default_values: false,
                        };
                        match action.action_type {
                            ast::MergeActionType::Update => {
                                sql.update_info = Some(ast::UpdateSetInfo {
                                    columns: action.columns.iter().map(|&c| table.columns[c].name.clone()).collect(),
                                    expressions,
                                    condition: None,
                                });
                            }
                            ast::MergeActionType::Insert => {
                                sql.insert_columns = table.columns.iter().map(|c| c.name.clone()).collect();
                                sql.expressions = expressions;
                            }
                            ast::MergeActionType::Error => sql.expressions = expressions,
                            ast::MergeActionType::Delete | ast::MergeActionType::DoNothing => {}
                        }
                        sql_actions.push((*condition, sql));
                    }
                }
                let returning = self.returning(
                    table,
                    *table_index,
                    returning,
                    Some(("merge_action", LogicalType::VARCHAR)),
                )?;
                let statement = ast::MergeStatement {
                    cte_map: self.take_ctes(),
                    target: Box::new(self.target(table)),
                    source: Box::new(from),
                    join_condition: Some(Box::new(on)),
                    using_columns: Vec::new(),
                    actions: sql_actions,
                    returning,
                };
                Ok(Some(statement.to_string()))
            }
            _ => Ok(None),
        }
    }

    /// ON CONFLICT: its SET expressions read the columns of the row, then those of `excluded`.
    fn on_conflict(
        &mut self,
        table: &TableCatalogEntry,
        conflict: &super::logical::OnConflict,
    ) -> Res<ast::OnConflictInfo> {
        let mut slots: Vec<Expr> = table
            .columns
            .iter()
            .map(|c| Expr::column(vec![table.name.clone(), c.name.clone()]))
            .collect();
        slots.extend(
            table
                .columns
                .iter()
                .map(|c| Expr::column(vec!["excluded".into(), c.name.clone()])),
        );
        self.lambdas.push(slots);
        let result = (|| -> Res<ast::OnConflictInfo> {
            let scope = Scope::default();
            let set_info = if conflict.do_update {
                let expressions = conflict
                    .set_expressions
                    .iter()
                    .map(|e| self.expr(&scope, e))
                    .collect::<Res<Vec<_>>>()?;
                let condition = conflict.condition.as_ref().map(|c| self.expr(&scope, c)).transpose()?;
                Some(ast::UpdateSetInfo {
                    columns: conflict
                        .set_columns
                        .iter()
                        .map(|&c| table.columns[c].name.clone())
                        .collect(),
                    expressions,
                    condition: condition.map(Box::new),
                })
            } else {
                None
            };
            let indexed_columns = match conflict.targets.as_slice() {
                [target] => target.iter().map(|&c| table.columns[c].name.clone()).collect(),
                _ => Vec::new(),
            };
            Ok(ast::OnConflictInfo {
                action: if conflict.do_update {
                    ast::OnConflictAction::Update
                } else {
                    ast::OnConflictAction::Nothing
                },
                indexed_columns,
                condition: None,
                set_info,
            })
        })();
        self.lambdas.pop();
        result
    }

    /// `NextRelationAlias`.
    fn alias(&mut self) -> String {
        let name = format!("r{}", self.next_alias);
        self.next_alias += 1;
        name
    }

    /// The SELECT of a relation, its columns `c0`, `c1`, ...
    fn query(&mut self, relation: Relation) -> QueryNode {
        match relation.body {
            Body::Node(node) => node,
            Body::Select(select) => {
                let names = (0..select.columns.len()).map(field_name).collect::<Vec<_>>();
                finish(select, &names)
            }
        }
    }

    /// `ApplyOutputNames`.
    fn named_query(&mut self, relation: Relation, names: &[String]) -> Res<QueryNode> {
        if names.len() != relation.fields.len() {
            return Err("Output name count does not match the exported plan".into());
        }
        let select = match relation.body {
            Body::Select(select) => select,
            body @ Body::Node(_) => self.wrap(Relation {
                body,
                fields: relation.fields,
            }),
        };
        Ok(finish(select, names))
    }

    /// `CreateSubquery`: the relation as a FROM clause, unless it is one already.
    fn wrap(&mut self, relation: Relation) -> Select {
        if let Body::Select(select) = &relation.body
            && select.is_plain()
            && !matches!(select.from.kind, TableRefKind::Empty)
        {
            let Body::Select(select) = relation.body else {
                unreachable!()
            };
            return select;
        }
        self.subquery(relation)
    }

    /// The relation as a subquery, even where it is a plain SELECT.
    fn subquery(&mut self, relation: Relation) -> Select {
        let count = relation.fields.len();
        let alias = self.alias();
        let node = self.query(relation);
        let mut from = TableRef::subquery(SelectStatement { node });
        from.alias = alias.clone();
        from.column_name_alias = (0..count).map(field_name).collect();
        let columns = (0..count)
            .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
            .collect();
        Select::new(from, columns)
    }

    /// The relation as a SELECT that clauses can be added to.
    fn simple(&mut self, relation: Relation) -> Select {
        match relation.body {
            Body::Select(select) if select.is_simple() => select,
            body => self.wrap(Relation {
                body,
                fields: relation.fields,
            }),
        }
    }

    fn export_child(&mut self, op: &LogicalOperator, i: usize) -> Res<Relation> {
        self.export(&op.children[i])
    }

    /// The fields of `op` (`CreateFields`).
    fn fields(op: &LogicalOperator) -> Vec<Field> {
        op.column_bindings()
            .into_iter()
            .zip(op.types())
            .map(|(binding, ty)| Field { binding, ty })
            .collect()
    }

    fn export(&mut self, op: &LogicalOperator) -> Res<Relation> {
        let fields = Self::fields(op);
        let body = match &op.kind {
            Op::Get {
                table,
                column_ids,
                filters,
                projection,
                table_index,
                extracts,
                sample,
                ..
            } => {
                let body = self.get(
                    table,
                    *table_index,
                    column_ids,
                    filters,
                    projection.as_deref(),
                    extracts,
                )?;
                match sample {
                    // `LogicalGet::ToSQL`: a sample the scan takes (`SamplingPushdown`) is that of a SELECT of it
                    Some(sample) => {
                        let mut options = sample.options.clone();
                        if !options.repeatable {
                            options.seed = None;
                        }
                        if options.repeatable && options.seed.is_none() {
                            return Err("SQL sampling seeds imply repeatable sampling".into());
                        }
                        if options.seed.is_some_and(|seed| seed > i64::MAX as u64) {
                            return Err("The sampling seed has no SQL spelling".into());
                        }
                        let mut select = self.subquery(Relation {
                            body,
                            fields: fields.clone(),
                        });
                        select.sample = Some(options);
                        Body::Select(select)
                    }
                    None => body,
                }
            }
            Op::Range {
                start,
                increment,
                count,
                ..
            } => {
                let end = start
                    .checked_add(increment.checked_mul(*count as i128).ok_or("range overflow")?)
                    .ok_or("range overflow")?;
                let fits = |v: i128| i64::try_from(v).is_ok();
                if !fits(*start) || !fits(end) || !fits(*increment) {
                    return Err("The range has no SQL spelling".into());
                }
                let mut bigint = |v: i128| self.constant(&Value::bigint(v as i64));
                let args = vec![bigint(*start)?, bigint(end)?, bigint(*increment)?];
                let alias = self.alias();
                let mut from: TableRef = TableRefKind::TableFunction {
                    function: Box::new(FunctionExpr::new("range", args).into()),
                    with_ordinality: false,
                }
                .into();
                from.alias = alias.clone();
                from.column_name_alias = vec![field_name(0)];
                Body::Select(Select::new(
                    from,
                    vec![Column::plain(Expr::column(vec![alias, field_name(0)]))],
                ))
            }
            Op::EmptyResult { types, .. } => {
                let columns = types
                    .iter()
                    .map(|ty| self.constant(&Value::null(ty.clone())).map(Column::plain))
                    .collect::<Res<Vec<_>>>()?;
                let mut select = Select::new(TableRef::empty(), columns);
                select.filters.push(Expr::constant(Literal::boolean(false)));
                Body::Select(select)
            }
            Op::DummyScan { .. } => Body::Select(Select::new(
                TableRef::empty(),
                vec![Column::plain(Expr::constant(Literal::null()))],
            )),
            // `LogicalGet::ToSQL`: rows computed from a table function while binding are the call of it
            Op::ExpressionGet {
                types,
                call: Some(call),
                ..
            } if op.children.is_empty() => {
                let (name, named) = &**call;
                let mut args = Vec::new();
                for (parameter, value) in named {
                    args.push(pintaildb_parser::ast::FunctionArgument {
                        name: parameter.clone(),
                        expr: self.constant(value)?,
                    });
                }
                let mut function = FunctionExpr::new(name.clone(), Vec::new());
                function.args = args;
                let alias = self.alias();
                let mut from: TableRef = TableRefKind::TableFunction {
                    function: Box::new(function.into()),
                    with_ordinality: false,
                }
                .into();
                from.alias = alias.clone();
                from.column_name_alias = (0..types.len()).map(field_name).collect();
                let columns = (0..types.len())
                    .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
                    .collect();
                Body::Select(Select::new(from, columns))
            }
            Op::ExpressionGet { types, expressions, .. } => {
                if op
                    .children
                    .first()
                    .is_some_and(|c| !matches!(c.kind, Op::DummyScan { .. }))
                {
                    return Err("VALUES over a relation has no SQL export".into());
                }
                // `LogicalExpressionGet::ExportSQLInput`: VALUES that read their input (LATERAL) run once per row
                // of it as SQL, so they must not have effects or fail
                fn reads_columns(e: &BoundExpr) -> bool {
                    matches!(e.kind, BoundExprKind::ColumnRef { .. }) || e.children().into_iter().any(reads_columns)
                }
                let all = || expressions.iter().flatten();
                if all().any(reads_columns) && all().any(|e| has_effects(e) || (self.can_throw)(e)) {
                    return Err("VALUES with input requires nonvolatile, nonthrowing expressions".into());
                }
                let scope = Scope::default();
                let mut rows = Vec::new();
                for row in expressions.iter() {
                    let mut values = Vec::new();
                    for (e, ty) in row.iter().zip(types) {
                        let mut value = self.expr(&scope, e)?;
                        if e.return_type != *ty {
                            value = cast(ty, value, false);
                        }
                        values.push(value);
                    }
                    rows.push(values);
                }
                if rows.is_empty() {
                    // VALUES has a row at least: no rows are those of a SELECT that keeps none
                    let columns = types
                        .iter()
                        .map(|ty| self.constant(&Value::null(ty.clone())).map(Column::plain))
                        .collect::<Res<Vec<_>>>()?;
                    let mut select = Select::new(TableRef::empty(), columns);
                    select.filters.push(Expr::constant(Literal::boolean(false)));
                    Body::Select(select)
                } else {
                    self.values(rows, types.len())
                }
            }
            Op::UserTableScan { .. } => {
                return Err("A table function the client registered has no SQL export".into());
            }
            Op::ChunkGet { types, chunks, .. } => {
                let total: usize = chunks.iter().map(|c| c.len()).sum();
                if total * types.len().max(1) > MAX_INLINE_VALUES {
                    return Err("The rows are too many to spell as VALUES".into());
                }
                let mut rows = Vec::new();
                for chunk in chunks.iter() {
                    for row in 0..chunk.len() {
                        let values = (0..types.len())
                            .map(|column| self.constant(&chunk.get_value(column, row)))
                            .collect::<Res<Vec<_>>>()?;
                        rows.push(values);
                    }
                }
                if rows.is_empty() {
                    let columns = types
                        .iter()
                        .map(|ty| self.constant(&Value::null(ty.clone())).map(Column::plain))
                        .collect::<Res<Vec<_>>>()?;
                    let mut select = Select::new(TableRef::empty(), columns);
                    select.filters.push(Expr::constant(Literal::boolean(false)));
                    Body::Select(select)
                } else {
                    self.values(rows, types.len())
                }
            }
            Op::Filter { expressions } => {
                let child = self.export_child(op, 0)?;
                self.filter(child, expressions)?
            }
            Op::Projection { expressions, .. } => {
                let child = self.export_child(op, 0)?;
                self.projection(child, expressions)?
            }
            Op::ColumnSelect { keep } => {
                let child = self.export_child(op, 0)?;
                let child_fields = child.fields.clone();
                let mut select = match child.body {
                    Body::Select(select) if !select.distinct => select,
                    body => self.wrap(Relation {
                        body,
                        fields: child_fields.clone(),
                    }),
                };
                let mut columns = Vec::new();
                for binding in keep {
                    let position = child_fields
                        .iter()
                        .position(|f| f.binding == *binding)
                        .ok_or("a column of the child")?;
                    columns.push(select.columns[position].clone());
                }
                select.columns = columns;
                Body::Select(select)
            }
            Op::Aggregate {
                groups,
                aggregates,
                grouping_sets,
                grouping_functions,
                ..
            } => {
                let child = self.export_child(op, 0)?;
                self.aggregate(child, groups, aggregates, grouping_sets, grouping_functions)?
            }
            Op::Window { windows, .. } => {
                let child = self.export_child(op, 0)?;
                self.window(child, windows)?
            }
            Op::Pivot {
                group_count,
                pivot_values,
                aggregates,
                ..
            } => {
                let child = self.export_child(op, 0)?;
                self.pivot(child, *group_count, pivot_values, aggregates)?
            }
            Op::Order { orders } => {
                let child = self.export_child(op, 0)?;
                Body::Select(self.order(child, orders, false)?)
            }
            Op::TopN {
                orders, limit, offset, ..
            } => {
                let child = self.export_child(op, 0)?;
                let mut select = self.order(child, orders, true)?;
                select.limit = Some(self.limit_values(Some(*limit), *offset, false)?);
                Body::Select(select)
            }
            Op::Limit { limit, offset, failure } => {
                let child = self.export_child(op, 0)?;
                let mut select = self.limitable(child);
                select.limit = Some(match failure {
                    // `ExportLimitExpression`: a LIMIT that fails when a row reaches it, as it was written
                    Some(failure) => (failure.limit.clone(), failure.offset.clone(), false),
                    None => self.limit_values(*limit, *offset, false)?,
                });
                Body::Select(select)
            }
            Op::LimitPercent { percent, offset } => {
                let child = self.export_child(op, 0)?;
                let mut select = self.limitable(child);
                let limit = self.constant(&Value::double(*percent))?;
                let offset = (*offset > 0)
                    .then(|| self.constant(&Value::bigint(*offset as i64)))
                    .transpose()?;
                select.limit = Some((Some(limit), offset, true));
                Body::Select(select)
            }
            // `LogicalSecureView::ToSQL` names the view, which needs the mapping of its outputs
            Op::SecureView { .. } => return Err("secure view boundaries are not exported yet".into()),
            Op::Sample { options } => {
                let child = self.export_child(op, 0)?;
                let child_fields = child.fields.clone();
                let mut select = self.wrap(child);
                if !select.filters.is_empty() || select.sample.is_some() {
                    select = self.wrap(Relation {
                        body: Body::Select(select),
                        fields: child_fields,
                    });
                }
                select.sample = Some(options.clone());
                Body::Select(select)
            }
            // `LogicalDistinct::ToSQL`: DISTINCT ON its targets, over its input as a subquery; the ORDER BY picks the
            // row of each it keeps
            Op::Distinct { targets, orders, .. } => {
                let child = self.export_child(op, 0)?;
                let child_fields = child.fields.clone();
                let mut select = self.subquery(child);
                let scope = Scope::of(&select, &child_fields);
                let mut on = Vec::new();
                for t in targets {
                    on.push(self.expr(&scope, t)?);
                }
                let mut order = Vec::new();
                for o in orders {
                    let expr = self.expr(&scope, &o.expr)?;
                    if !constant_key(&o.expr, &expr) {
                        order.push(order_node(o.modifiers, expr));
                    }
                }
                select.distinct_on = on;
                select.distinct = true;
                select.order = order;
                Body::Select(select)
            }
            Op::Unnest { expressions, .. } => {
                let child = self.export_child(op, 0)?;
                let child_fields = child.fields.clone();
                // `ExportContextExpressions`, as of a window
                let mut select = match child.body {
                    Body::Select(s) if s.is_plain_scope() => s,
                    body => self.subquery(Relation {
                        body,
                        fields: child_fields.clone(),
                    }),
                };
                let scope = Scope::of(&select, &child_fields);
                for e in expressions {
                    let list = self.expr(&scope, e)?;
                    select.columns.push(Column {
                        expr: system_function("unnest", vec![list]),
                        kind: Kind::Unnest,
                        volatile: false,
                        throws: false,
                    });
                }
                Body::Select(select)
            }
            Op::Union { types, .. } => {
                let mut children = Vec::new();
                for child in &op.children {
                    let relation = self.export(child)?;
                    children.push(self.set_child(relation, types)?);
                }
                Body::Node(QueryNode {
                    kind: QueryNodeKind::SetOperation(SetOperationNode {
                        setop_type: SetOpType::Union,
                        setop_all: true,
                        children,
                    }),
                    modifiers: Vec::new(),
                    cte_map: Default::default(),
                })
            }
            Op::ExceptIntersect {
                types,
                except,
                all,
                keys,
                ..
            } => {
                // the keys are the collations of the column types, which binding the SQL gives again
                let _ = keys;
                let mut children = Vec::new();
                for child in &op.children {
                    let relation = self.export(child)?;
                    children.push(self.set_child(relation, types)?);
                }
                Body::Node(QueryNode {
                    kind: QueryNodeKind::SetOperation(SetOperationNode {
                        setop_type: if *except {
                            SetOpType::Except
                        } else {
                            SetOpType::Intersect
                        },
                        setop_all: *all,
                        children,
                    }),
                    modifiers: Vec::new(),
                    cte_map: Default::default(),
                })
            }
            Op::RecursiveCte {
                types,
                union_all,
                working,
                recurring,
                key,
                unresolved: recursive,
                ..
            } => {
                // USING KEY: the key columns, and the aggregates of the others, but for `last` of
                // a column, which is what a column USING KEY leaves out gets
                let mut key_targets: Vec<Expr> = key.keys.iter().map(|&i| Expr::column(vec![field_name(i)])).collect();
                for (column, aggregate) in &key.payload {
                    let mut arguments = Vec::new();
                    for child in &aggregate.children {
                        let mut child = child;
                        while let BoundExprKind::Cast { child: inner, .. } = &child.kind {
                            child = inner;
                        }
                        let argument = match &child.kind {
                            BoundExprKind::Reference(i) => Expr::column(vec![field_name(*i)]),
                            BoundExprKind::Constant(value) => self.constant(value)?,
                            _ => return Err("an aggregate of USING KEY over an expression has no SQL export".into()),
                        };
                        arguments.push(argument);
                    }
                    let implicit = aggregate.function.name == "last"
                        && matches!(aggregate.children.as_slice(), [c] if matches!(c.kind, BoundExprKind::Reference(i) if i == *column));
                    if implicit {
                        continue;
                    }
                    let mut call: Expr = FunctionExpr::new(aggregate.function.name.clone(), arguments).into();
                    call.alias = field_name(*column);
                    key_targets.push(call);
                }
                let name = self.alias();
                // `recurring.name` reads the rows so far
                self.working.push((
                    std::sync::Arc::as_ptr(recurring) as usize,
                    format!("recurring.{name}"),
                    0,
                ));
                let anchor = self.export_child(op, 0)?;
                let anchor = self.set_child(anchor, types)?;
                self.working
                    .push((std::sync::Arc::as_ptr(working) as usize, name.clone(), 0));
                let step = self.export(recursive);
                let (.., reads) = self.working.pop().expect("pushed above");
                let (.., recurring_reads) = self.working.pop().expect("pushed above");
                let reads = reads + recurring_reads;
                let mut step = step?;
                if reads == 0 {
                    // the optimizer took out the reads of the working table, which make it recursive:
                    // a count of its rows is one row whatever it holds
                    let step_fields = step.fields.clone();
                    let mut select = self.wrap(step);
                    let mut marker = self.named_source(&name, types.len());
                    marker.columns = vec![Column::plain(system_function("count_star", Vec::new()))];
                    marker.groups = Some(GroupByNode::default());
                    let marker = self.wrap(Relation {
                        body: Body::Select(marker),
                        fields: vec![Field {
                            binding: ColumnBinding::new(usize::MAX, 0),
                            ty: LogicalType::INTEGER,
                        }],
                    });
                    select.from = TableRefKind::Join(JoinRef {
                        left: Box::new(select.from),
                        right: Box::new(marker.from),
                        condition: None,
                        using_columns: Vec::new(),
                        join_type: JoinType::Inner,
                        ref_type: JoinRefType::Cross,
                        is_implicit: false,
                        nearest_count: 0,
                        nearest_descending: false,
                        nearest_approx: false,
                        ranking_expression: None,
                    })
                    .into();
                    step = Relation {
                        body: Body::Select(select),
                        fields: step_fields,
                    };
                }
                let step = self.set_child(step, types)?;
                let aliases: Vec<String> = (0..types.len()).map(field_name).collect();
                let cte = QueryNode {
                    kind: QueryNodeKind::RecursiveCte(RecursiveCteNode {
                        ctename: name.clone(),
                        union_all: *union_all,
                        left: Box::new(anchor),
                        right: Box::new(step),
                        aliases: aliases.clone(),
                        key_targets: key_targets.clone(),
                    }),
                    modifiers: Vec::new(),
                    cte_map: Default::default(),
                };
                self.ctes.push((
                    name.clone(),
                    CteInfo {
                        aliases,
                        query: Box::new(cte),
                        key_targets,
                        materialized: CteMaterialize::Default,
                    },
                ));
                Body::Select(self.named_source(&name, types.len()))
            }
            Op::WorkingTable { working, types, .. } => {
                let key = std::sync::Arc::as_ptr(working) as usize;
                let Some(entry) = self.working.iter_mut().find(|(k, ..)| *k == key) else {
                    return Err("A working table outside of its recursive CTE".into());
                };
                entry.2 += 1;
                let name = entry.1.clone();
                Body::Select(self.named_source(&name, types.len()))
            }
            Op::CrossProduct => {
                let left = self.export_child(op, 0)?;
                let right = self.export_child(op, 1)?;
                self.join(left, right, JoinType::Inner, JoinRefType::Cross, &[], None)?
            }
            Op::Join {
                join_type,
                conditions,
                predicate,
                ..
            } => {
                let left = self.export_child(op, 0)?;
                let right = self.export_child(op, 1)?;
                // a SINGLE join is written as one, `JOIN BY (TYPE SINGLE)`
                if *join_type == JoinType::Mark {
                    return Err(format!("A {} join has no SQL export", join_type.name()));
                }
                self.join(
                    left,
                    right,
                    *join_type,
                    JoinRefType::Regular,
                    conditions,
                    predicate.as_ref(),
                )?
            }
            Op::AsOfJoin {
                join_type,
                conditions,
                left: left_expr,
                op: comparison,
                right: right_expr,
                predicate,
            } => {
                let left = self.export_child(op, 0)?;
                let right = self.export_child(op, 1)?;
                let inequality = BoundExpr::new(
                    BoundExprKind::Comparison {
                        op: *comparison,
                        left: Box::new(left_expr.clone()),
                        right: Box::new(right_expr.clone()),
                    },
                    LogicalType::BOOLEAN,
                );
                let predicate = match predicate {
                    Some(p) => BoundExpr::new(
                        BoundExprKind::Conjunction {
                            and: true,
                            children: vec![inequality, p.clone()],
                        },
                        LogicalType::BOOLEAN,
                    ),
                    None => inequality,
                };
                self.join(left, right, *join_type, JoinRefType::Asof, conditions, Some(&predicate))?
            }
            Op::PositionalJoin => {
                let left = self.export_child(op, 0)?;
                let right = self.export_child(op, 1)?;
                self.join(left, right, JoinType::Inner, JoinRefType::Positional, &[], None)?
            }
            Op::MarkJoin {
                conditions, predicate, ..
            } => {
                let left = self.export_child(op, 0)?;
                let right = self.export_child(op, 1)?;
                self.mark_join(left, right, conditions, predicate.as_ref())?
            }
            Op::LateralJoin {
                join_type,
                right,
                bindings,
                correlated,
                predicate,
            } => {
                let left = self.export_child(op, 0)?;
                self.lateral_join(left, right, *join_type, bindings, correlated, predicate.as_ref())?
            }
            Op::DelimJoin {
                join_type,
                conditions,
                predicate,
                delim,
                error_on_multiple_rows,
                ..
            } => {
                let left = self.export_child(op, 0)?;
                self.delim_join(
                    left,
                    op,
                    *join_type,
                    conditions,
                    predicate.as_ref(),
                    delim,
                    *error_on_multiple_rows,
                )?
            }
            Op::DelimGet { delim, .. } => {
                let key = std::sync::Arc::as_ptr(delim) as usize;
                let Some((_, values)) = self.delims.iter().find(|(k, _)| *k == key).cloned() else {
                    return Err("A duplicate-eliminated scan outside of its join".into());
                };
                Body::Select(Select::new(TableRef::empty(), values))
            }
            Op::ParquetScan { scan, table_index } => self.parquet_scan(scan, *table_index)?,
            Op::MatchRecognize { .. } => {
                return Err("MATCH_RECOGNIZE has no SQL export".into());
            }
            // where the rows run changes nothing of what they are
            Op::Exchange { .. } | Op::ScanSplit { .. } => return self.export(&op.children[0]),
            Op::CsvScan { scan, table_index } => self.csv_scan(scan, *table_index)?,
            Op::JsonScan { .. } => {
                return Err("The file scan has no SQL export".into());
            }
            // `ExportMaterializedCTE`: the definition is a WITH entry that runs once
            Op::MaterializedCte { data, .. } => {
                let name = self.alias();
                let types = op.children[0].types();
                let producer = self.export_child(op, 0)?;
                let query = self.set_child(producer, &types)?;
                let aliases: Vec<String> = (0..types.len()).map(field_name).collect();
                let at = self.ctes.len();
                self.ctes.push((
                    name.clone(),
                    CteInfo {
                        aliases,
                        query: Box::new(query),
                        key_targets: Vec::new(),
                        materialized: CteMaterialize::Always,
                    },
                ));
                self.working.push((std::sync::Arc::as_ptr(data) as usize, name, 0));
                let consumer = self.export_child(op, 1);
                let (.., reads) = self.working.pop().expect("pushed above");
                let consumer = consumer?;
                if reads == 0 {
                    self.ctes.remove(at);
                    return Err("SQL would discard the unreferenced CTE producer".into());
                }
                consumer.body
            }
            Op::CteRef { data, types, .. } => {
                let key = std::sync::Arc::as_ptr(data) as usize;
                let Some(entry) = self.working.iter_mut().find(|(k, ..)| *k == key) else {
                    return Err("A materialized CTE has no SQL export".into());
                };
                entry.2 += 1;
                let name = entry.1.clone();
                Body::Select(self.named_source(&name, types.len()))
            }
            Op::Insert { .. }
            | Op::Delete { .. }
            | Op::Update { .. }
            | Op::MergeInto { .. }
            | Op::CreateTableAs { .. }
            | Op::CreateTable { .. }
            | Op::CopyToFile { .. }
            | Op::CopyToParquet { .. }
            | Op::UserCopyTo { .. } => {
                return Err("The data-modifying statement has no SQL export".into());
            }
        };
        let mut relation = Relation { body, fields };
        if let Body::Select(select) = &mut relation.body
            && select.columns.is_empty()
        {
            // `EnsureSQLProjection`: SQL needs a SELECT expression, even of a relation without columns
            select.columns.push(Column::plain(Expr::constant(Literal::null())));
        }
        Ok(relation)
    }

    /// `SELECT c0, ... FROM name`, a WITH entry.
    fn named_source(&mut self, name: &str, count: usize) -> Select {
        let alias = self.alias();
        let name = match name.split_once('.') {
            Some((schema, table)) => QualifiedName {
                qualification: vec![schema.to_string()],
                name: table.to_string(),
            },
            None => QualifiedName::new(name),
        };
        let mut from: TableRef = TableRefKind::BaseTable { name, at_clause: None }.into();
        from.alias = alias.clone();
        let columns = (0..count)
            .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
            .collect();
        Select::new(from, columns)
    }

    /// A child of a set operation: its columns of the set operation's types, without an ORDER BY
    /// or a LIMIT of its own, which would need parentheses.
    fn set_child(&mut self, relation: Relation, types: &[LogicalType]) -> Res<QueryNode> {
        let fields = relation.fields.clone();
        let select = match relation.body {
            Body::Select(s) if s.order.is_empty() && s.limit.is_none() => s,
            body => self.wrap(Relation { body, fields }),
        };
        let mut select = select;
        for ((column, field), ty) in select.columns.iter_mut().zip(&relation.fields).zip(types) {
            if field.ty != *ty {
                column.expr = cast(ty, column.expr.clone(), false);
            }
        }
        let names = (0..select.columns.len()).map(field_name).collect::<Vec<_>>();
        Ok(finish(select, &names))
    }

    fn values(&mut self, rows: Vec<Vec<Expr>>, count: usize) -> Body {
        let alias = self.alias();
        let mut from: TableRef = TableRefKind::ExpressionList(rows).into();
        from.alias = alias.clone();
        from.column_name_alias = (0..count).map(field_name).collect();
        let columns = (0..count)
            .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
            .collect();
        Body::Select(Select::new(from, columns))
    }

    fn get(
        &mut self,
        table: &TableCatalogEntry,
        table_index: usize,
        column_ids: &[usize],
        filters: &[BoundExpr],
        projection: Option<&[usize]>,
        extracts: &[Option<std::sync::Arc<super::logical::PushedExtract>>],
    ) -> Res<Body> {
        let alias = self.alias();
        let mut qualification = Vec::new();
        if let Some(database) = (self.database_of)(table) {
            qualification.push(database);
        }
        qualification.push(table.schema.clone());
        let mut from: TableRef = TableRefKind::BaseTable {
            name: QualifiedName {
                qualification,
                name: table.name.clone(),
            },
            at_clause: None,
        }
        .into();
        from.alias = alias.clone();
        // `ReconstructSQLSource`: the columns of the source go by their positions
        from.column_name_alias = (0..table.columns.len()).map(|i| format!("column{i}")).collect();
        let column_of = |id: usize| {
            // `TableFunctionColumn`: the `row_number` column is the window it stands for
            if id == super::logical::COLUMN_IDENTIFIER_ROW_NUMBER {
                let window = WindowExpr {
                    name: QualifiedName {
                        qualification: vec!["system".into(), "main".into()],
                        name: "row_number".into(),
                    },
                    start: ast::WindowBoundary::UnboundedPreceding,
                    end: ast::WindowBoundary::CurrentRowRange,
                    ..Default::default()
                };
                // a window: a WHERE on the scan goes in a SELECT around it
                return Column {
                    expr: ExprKind::Window(Box::new(window)).into(),
                    kind: Kind::Window,
                    volatile: false,
                    throws: false,
                };
            }
            let name = if id == COLUMN_IDENTIFIER_ROW_ID {
                "rowid".to_string()
            } else {
                format!("column{id}")
            };
            Column::plain(Expr::column(vec![alias.clone(), name]))
        };
        let type_of = |id: usize| {
            if id == COLUMN_IDENTIFIER_ROW_ID || id == super::logical::COLUMN_IDENTIFIER_ROW_NUMBER {
                LogicalType::BIGINT
            } else {
                table.columns[id].ty.clone()
            }
        };
        let mut scope = Scope::default();
        for (position, &id) in column_ids.iter().enumerate() {
            scope
                .columns
                .insert(ColumnBinding::new(table_index, position), (column_of(id), type_of(id)));
        }
        // a pushed field is the extract of its column
        for (position, extract) in extracts.iter().enumerate() {
            let Some(extract) = extract else { continue };
            let base = ColumnBinding::new(table_index, usize::MAX - position);
            let id = column_ids[position];
            scope.columns.insert(base, (column_of(id), type_of(id)));
            let mut expression = extract.expression.clone();
            expression.walk_mut(&mut |e| {
                if matches!(e.kind, BoundExprKind::Reference(0)) {
                    e.kind = BoundExprKind::ColumnRef {
                        binding: base,
                        depth: 0,
                    };
                }
            });
            let ty = expression.return_type.clone();
            let column = Column::plain(self.expr(&scope, &expression)?);
            scope
                .columns
                .insert(ColumnBinding::new(table_index, position), (column, ty));
        }
        let positions: Vec<usize> = match projection {
            Some(p) => p.to_vec(),
            None => (0..column_ids.len()).collect(),
        };
        let mut columns = Vec::with_capacity(positions.len());
        for &p in &positions {
            columns.push(match extracts.get(p) {
                Some(Some(_)) => scope.columns[&ColumnBinding::new(table_index, p)].0.clone(),
                _ => column_of(column_ids[p]),
            });
        }
        let mut select = Select::new(from, columns);
        for filter in filters {
            select.filters.push(self.expr(&scope, filter)?);
        }
        Ok(Body::Select(select))
    }

    /// `read_parquet` of the files it read (`ReconstructSQLSource`), for a scan of only their columns.
    fn parquet_scan(&mut self, scan: &crate::execution::parquet::ParquetScanData, table_index: usize) -> Res<Body> {
        use crate::execution::parquet::Int96As;
        if scan.file_row_number
            || scan.filename
            || (scan.bound && !scan.hive.is_empty())
            || scan.schema.is_some()
            || scan.union_by_name
            || !scan.hive_overrides.is_empty()
            || scan.int96_as != Int96As::Timestamp
            // projections the scan took in (`strlen`, `octet_length`), which a call of it can't say
            || !scan.byte_lengths.is_empty()
        {
            return Err("EXPLAIN (SQL) cannot render table function \"read_parquet\".".into());
        }
        let files = scan
            .files
            .all()
            .map_err(|error| error.message.to_string())?
            .into_iter()
            .map(|f| Expr::constant(Literal::string(f)))
            .collect();
        let mut function = FunctionExpr::new("read_parquet", vec![system_function("list_value", files)]);
        if scan.binary_as_string {
            function.args.push(FunctionArgument {
                name: "binary_as_string".into(),
                expr: Expr::constant(Literal::boolean(true)),
            });
        }
        // a bound schema is what the reconstruction reads too, instead of what the first file has
        if scan.bound {
            let declared = scan
                .names
                .iter()
                .zip(&scan.types)
                .map(|(name, ty)| FunctionArgument {
                    name: name.clone(),
                    expr: Expr::constant(Literal::string(ty.to_string())),
                })
                .collect();
            let mut pack = FunctionExpr::new("struct_pack", Vec::new());
            pack.args = declared;
            function.args.push(FunctionArgument {
                name: "bound_schema".into(),
                expr: pack.into(),
            });
            function.args.push(FunctionArgument {
                name: "hive_partitioning".into(),
                expr: Expr::constant(Literal::boolean(false)),
            });
        }
        // the partitions of the files that are left, of the types they had when all the files were there
        if !scan.hive.is_empty() {
            let mut types = FunctionExpr::new("struct_pack", Vec::new());
            types.args = scan
                .hive
                .iter()
                .map(|(name, ty)| FunctionArgument {
                    name: name.clone(),
                    expr: Expr::constant(Literal::string(ty.to_string())),
                })
                .collect();
            function.args.push(FunctionArgument {
                name: "hive_partitioning".into(),
                expr: Expr::constant(Literal::boolean(true)),
            });
            function.args.push(FunctionArgument {
                name: "hive_types".into(),
                expr: types.into(),
            });
        }
        let count = scan.types.len() + scan.hive.len();
        let alias = self.alias();
        let mut from: TableRef = TableRefKind::TableFunction {
            function: Box::new(function.into()),
            with_ordinality: false,
        }
        .into();
        from.alias = alias.clone();
        from.column_name_alias = (0..count).map(field_name).collect();
        let mut columns: Vec<Column> = (0..count)
            .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
            .collect();
        // the virtual columns are there by name only
        for column in &scan.virtual_columns {
            columns.push(Column::plain(Expr::column(vec![
                alias.clone(),
                column.name().to_string(),
            ])));
        }
        // the filters pushed into the scan (`table_filters`)
        let mut scope = Scope::default();
        for ((position, column), ty) in columns.iter().enumerate().zip(scan.output_types()) {
            scope
                .columns
                .insert(ColumnBinding::new(table_index, position), (column.clone(), ty));
        }
        // a pushed field is the extract of its column
        for (base, extract) in &scan.extracts {
            let binding = ColumnBinding::new(table_index, *base);
            let mut expression = extract.expression.clone();
            expression.walk_mut(&mut |e| {
                if matches!(e.kind, BoundExprKind::Reference(0)) {
                    e.kind = BoundExprKind::ColumnRef { binding, depth: 0 };
                }
            });
            let ty = expression.return_type.clone();
            let column = Column::plain(self.expr(&scope, &expression)?);
            scope
                .columns
                .insert(ColumnBinding::new(table_index, columns.len()), (column.clone(), ty));
            columns.push(column);
        }
        // of a scan that emits some of its columns, those
        if let Some(output) = &scan.output {
            columns = output.iter().map(|&at| columns[at].clone()).collect();
        }
        let mut select = Select::new(from, columns);
        for filter in &scan.filters {
            select.filters.push(self.expr(&scope, filter)?);
        }
        Ok(Body::Select(select))
    }

    /// The table function called again with the arguments the binder evaluated (`ReconstructSQLSource`), for the
    /// columns the scan outputs. A scan no call made (COPY FROM, `bind_info`) is not one EXPLAIN (SQL) can render.
    fn csv_scan(&mut self, scan: &crate::execution::csv::CsvScanData, table_index: usize) -> Res<Body> {
        let Some(call) = &scan.call else {
            return Err(format!(
                "EXPLAIN (SQL) cannot render table function \"{}\".",
                scan.function_name
            ));
        };
        let mut function = FunctionExpr::new(&scan.function_name, Vec::new());
        for (name, value) in call {
            function.args.push(FunctionArgument {
                name: name.clone(),
                expr: constant_expression(value)?,
            });
        }
        // the columns of the files, the file name and the directories, which the call returns in order
        let count = scan.types.len() + usize::from(scan.filename) + scan.hive.len();
        let alias = self.alias();
        let mut from: TableRef = TableRefKind::TableFunction {
            function: Box::new(function.into()),
            with_ordinality: false,
        }
        .into();
        from.alias = alias.clone();
        from.column_name_alias = (0..count).map(field_name).collect();
        let mut all: Vec<Column> = (0..count)
            .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
            .collect();
        // the virtual columns are there by name only
        for column in &scan.virtual_columns {
            all.push(Column::plain(Expr::column(vec![
                alias.clone(),
                column.name().to_string(),
            ])));
        }
        let columns = scan.projected_columns().into_iter().map(|c| all[c].clone()).collect();
        let mut select = Select::new(from, columns);
        // the filters that left files out, which the call that reads all of them needs
        let mut scope = Scope::default();
        for ((position, column), ty) in all.into_iter().enumerate().zip(scan.output_types()) {
            scope
                .columns
                .insert(ColumnBinding::new(table_index, position), (column, ty));
        }
        for filter in &scan.pruned_filters {
            select.filters.push(self.expr(&scope, filter)?);
        }
        Ok(Body::Select(select))
    }

    fn filter(&mut self, child: Relation, expressions: &[BoundExpr]) -> Res<Body> {
        let fields = child.fields.clone();
        let mut select = self.simple(child);
        let mut read = Vec::new();
        for e in expressions {
            read_bindings(e, &mut read);
        }
        let positions: Vec<usize> = read
            .iter()
            .filter_map(|b| fields.iter().position(|f| f.binding == *b))
            .collect();
        // WHERE comes before what a window, an aggregate or UNNEST computes; a filter that has
        // effects or fails runs only on the rows that pass the filters below it
        let effects = expressions.iter().any(|e| has_effects(e) || (self.can_throw)(e));
        let movable = positions.iter().all(|&p| select.columns[p].kind == Kind::Column)
            && select.columns.iter().all(|c| c.kind <= Kind::Computed)
            && (!effects || select.filters.is_empty())
            && select.composable()
            && !select.unsafe_filters;
        if !movable {
            // (a subquery even of a plain SELECT: its WHERE is what the filter must not run beside)
            select = self.subquery(Relation {
                body: Body::Select(select),
                fields: fields.clone(),
            });
        }
        let scope = Scope::of(&select, &fields);
        for e in expressions {
            let predicate = self.expr(&scope, e)?;
            select.filters.push(predicate);
        }
        select.unsafe_filters |= effects;
        Ok(Body::Select(select))
    }

    /// Whether the columns at `positions` can be read again where `positions` says: none that only a SELECT
    /// list can have, and none twice that is computed (`ComposeInput`, `ComposeProjection`: a computation read
    /// twice stays shared), except an aggregate's result, which is the same each time.
    fn substitutable(select: &Select, read: &[usize], allow: Kind) -> bool {
        let mut seen = BTreeSet::new();
        read.iter().all(|&p| {
            let column = &select.columns[p];
            let repeatable = !column.volatile && (is_leaf(column) || column.kind == Kind::Aggregate);
            column.kind <= allow && (repeatable || seen.insert(p))
        })
    }

    fn projection(&mut self, child: Relation, expressions: &[BoundExpr]) -> Res<Body> {
        let fields = child.fields.clone();
        // the projection as SQL over its input read as a subquery `r`, as `ComposeProjection` compares it
        let read_through = Select::new(
            TableRef::empty(),
            (0..fields.len())
                .map(|i| Column::plain(Expr::column(vec!["r".into(), field_name(i)])))
                .collect(),
        );
        let through_scope = Scope::of(&read_through, &fields);
        // (what has no SQL read through a subquery can still have it composed: then it is no identity)
        let through = expressions
            .iter()
            .map(|e| self.expr(&through_scope, e))
            .collect::<Res<Vec<_>>>()
            .ok();
        // `ComposeProjection`: one that passes every column on as it is goes
        let identity = through.as_ref().is_some_and(|through| {
            through.len() == fields.len()
                && through
                    .iter()
                    .enumerate()
                    .all(|(i, e)| *e == Expr::column(vec!["r".into(), field_name(i)]))
        });
        if identity && matches!(&child.body, Body::Select(s) if s.composable()) {
            return Ok(child.body);
        }
        let fromless = matches!(&child.body, Body::Select(s) if matches!(s.from.kind, TableRefKind::Empty) && s.is_simple() && s.filters.is_empty());
        let mut select = match child.body {
            Body::Select(s) if !s.distinct => s,
            body => self.wrap(Relation {
                body,
                fields: fields.clone(),
            }),
        };
        let mut read = Vec::new();
        for e in expressions {
            read_bindings(e, &mut read);
        }
        let positions: Vec<usize> = read
            .iter()
            .filter_map(|b| fields.iter().position(|f| f.binding == *b))
            .collect();
        let pure = expressions.iter().all(|e| {
            matches!(
                e.kind,
                BoundExprKind::ColumnRef { depth: 0, .. } | BoundExprKind::Constant(_)
            )
        });
        // `ComposeProjection`: a CASE, TRY or COALESCE would decide whether a computed column runs, and
        // a column that can fail is only moved where it is read once, as it is
        let computed = |p: &usize| select.columns.get(*p).is_some_and(|c| c.kind != Kind::Column);
        let barrier = expressions.iter().any(has_composition_barrier) && positions.iter().any(computed);
        let failing = positions.iter().any(|&p| {
            select.columns.get(p).is_some_and(|c| c.throws) && {
                let uses = positions.iter().filter(|&&q| q == p).count();
                let forwarded = expressions.iter().any(|e| {
                    matches!(&e.kind, BoundExprKind::ColumnRef { binding, depth: 0 } if fields.get(p).is_some_and(|f| f.binding == *binding))
                });
                // (`HasEffectfulExpressions`: what has effects would see the rows the failure stops)
                uses != 1 || !forwarded || expressions.iter().any(has_effects)
            }
        });
        // an aggregate without groups is one row only while its SELECT keeps an aggregate: one that reads none
        // of them reads that row from a subquery
        let ungrouped = select
            .groups
            .as_ref()
            .is_some_and(|g| g.group_expressions.is_empty() && g.grouping_sets.is_empty());
        // `ComposeProjection`: a computed column nothing reads stays, as what computes it can fail (an aggregate
        // too, whatever its arguments)
        let drops_computed = select
            .columns
            .iter()
            .enumerate()
            .any(|(p, c)| !is_leaf(c) && !positions.contains(&p));
        let ok = (fromless || !matches!(select.from.kind, TableRefKind::Empty) || select.columns.is_empty())
            && select.composable()
            && !(ungrouped && positions.is_empty())
            && !drops_computed
            && (select.limit.is_none() || pure)
            && !barrier
            && !failing
            // (`OutputProperties` knows nothing of what a window or UNNEST computes, so it is not composed)
            && Self::substitutable(&select, &positions, Kind::Aggregate);
        if !ok {
            select = self.wrap(Relation {
                body: Body::Select(select),
                fields: fields.clone(),
            });
        }
        let scope = Scope::of(&select, &fields);
        let mut columns = Vec::new();
        for e in expressions {
            columns.push(self.column(&scope, e)?);
        }
        if let Some(through) = through.as_ref().filter(|_| ok && !select.columns.is_empty()) {
            // `ComposeProjection`: composing must not grow the SQL, as repeating what a column computes would
            let old: usize = select.columns.iter().map(|c| expr_size(&c.expr)).sum::<usize>()
                + through.iter().map(expr_size).sum::<usize>();
            let new: usize = columns.iter().map(|c| expr_size(&c.expr)).sum();
            if new > old {
                select = self.subquery(Relation {
                    body: Body::Select(select),
                    fields: fields.clone(),
                });
                let scope = Scope::of(&select, &fields);
                columns.clear();
                for e in expressions {
                    columns.push(self.column(&scope, e)?);
                }
            }
        }
        select.columns = columns;
        Ok(Body::Select(select))
    }

    /// An expression as a column, with what it reads deciding its kind.
    fn column(&mut self, scope: &Scope, e: &BoundExpr) -> Res<Column> {
        let expr = self.expr(scope, e)?;
        let mut read = Vec::new();
        read_bindings(e, &mut read);
        let mut kind = if matches!(
            e.kind,
            BoundExprKind::ColumnRef { depth: 0, .. } | BoundExprKind::Constant(_)
        ) {
            Kind::Column
        } else {
            Kind::Computed
        };
        let mut volatile = e.is_volatile();
        let mut throws = kind != Kind::Column && (self.can_throw)(e);
        for b in &read {
            if let Some((column, _)) = scope.columns.get(b) {
                kind = kind.max(column.kind);
                volatile |= column.volatile;
                throws |= column.throws;
            }
        }
        Ok(Column {
            expr,
            kind,
            volatile,
            throws,
        })
    }

    fn aggregate(
        &mut self,
        child: Relation,
        groups: &[BoundExpr],
        aggregates: &[BoundAggregate],
        grouping_sets: &[BTreeSet<usize>],
        grouping_functions: &[Vec<usize>],
    ) -> Res<Body> {
        let fields = child.fields.clone();
        let mut select = match child.body {
            Body::Select(mut s) if s.groups.is_none() && !s.distinct && s.limit.is_none() => {
                // the order of the rows of an aggregate's input is not something it keeps
                s.order.clear();
                s
            }
            body => self.wrap(Relation {
                body,
                fields: fields.clone(),
            }),
        };
        let mut read = Vec::new();
        for g in groups {
            // a group key is in the SELECT list and in GROUP BY both
            read_bindings(g, &mut read);
            read_bindings(g, &mut read);
        }
        for a in aggregates {
            for c in a
                .children
                .iter()
                .chain(a.filter.iter())
                .chain(a.order_by.iter().map(|(e, _)| e))
            {
                read_bindings(c, &mut read);
            }
        }
        let positions: Vec<usize> = read
            .iter()
            .filter_map(|b| fields.iter().position(|f| f.binding == *b))
            .collect();
        // `ComposeInput`: a computed input that can fail, or that a CASE, TRY or COALESCE reads, keeps its SELECT
        let failing = positions
            .iter()
            .any(|&p| select.columns.get(p).is_some_and(|c| c.throws));
        let barrier = groups
            .iter()
            .chain(aggregates.iter().flat_map(|a| a.children.iter().chain(a.filter.iter())))
            .any(has_composition_barrier)
            && positions
                .iter()
                .any(|&p| select.columns.get(p).is_some_and(|c| c.kind != Kind::Column));
        if !Self::substitutable(&select, &positions, Kind::Computed)
            || !select.composable()
            || matches!(select.from.kind, TableRefKind::Empty)
            || failing
            || barrier
        {
            select = self.wrap(Relation {
                body: Body::Select(select),
                fields: fields.clone(),
            });
        }
        let mut scope = Scope::of(&select, &fields);
        let mut group_exprs = Vec::new();
        for g in groups {
            group_exprs.push(self.expr(&scope, g)?);
        }
        let texts: BTreeSet<String> = group_exprs.iter().map(|g| g.to_string()).collect();
        if texts.len() != group_exprs.len() && select.columns.len() == fields.len() {
            // `stage_groups`: equal group expressions can still occupy distinct grouping-set positions, so a SELECT
            // below computes each as a column of its own, which the groups read
            let mut staged = select;
            let mut staged_fields = fields.clone();
            for (at, (expr, group)) in group_exprs.iter().zip(groups).enumerate() {
                staged.columns.push(Column {
                    expr: expr.clone(),
                    kind: Kind::Computed,
                    volatile: false,
                    throws: false,
                });
                staged_fields.push(Field {
                    binding: ColumnBinding::new(usize::MAX, at),
                    ty: group.return_type.clone(),
                });
            }
            select = self.subquery(Relation {
                body: Body::Select(staged),
                fields: staged_fields,
            });
            scope = Scope::of(&select, &fields);
            group_exprs = (0..groups.len())
                .map(|at| select.columns[fields.len() + at].expr.clone())
                .collect();
        } else if texts.len() != group_exprs.len() {
            // binding the SQL would make one group of them
            return Err("Distinct groups with the same SQL have no SQL export".into());
        }
        let mut columns: Vec<Column> = group_exprs
            .iter()
            .map(|g| Column {
                expr: g.clone(),
                kind: Kind::Aggregate,
                volatile: false,
                throws: false,
            })
            .collect();
        for a in aggregates {
            let expr = self.aggregate_call(&scope, a)?;
            columns.push(Column {
                expr,
                kind: Kind::Aggregate,
                volatile: false,
                throws: false,
            });
        }
        for function in grouping_functions {
            let children = function.iter().map(|&i| group_exprs[i].clone()).collect();
            columns.push(Column {
                expr: Expr::operator(OperatorType::Grouping, children),
                kind: Kind::Aggregate,
                volatile: false,
                throws: false,
            });
        }
        select.columns = columns;
        let sets = if grouping_sets.is_empty() {
            if groups.is_empty() && !aggregates.is_empty() {
                Vec::new()
            } else if groups.is_empty() {
                // a row even without aggregates: `GROUP BY ()`
                vec![BTreeSet::new()]
            } else {
                vec![(0..groups.len()).collect()]
            }
        } else {
            grouping_sets.to_vec()
        };
        select.groups = Some(GroupByNode {
            group_expressions: group_exprs,
            grouping_sets: sets,
        });
        Ok(Body::Select(select))
    }

    fn aggregate_call(&mut self, scope: &Scope, a: &BoundAggregate) -> Res<Expr> {
        let mut args = Vec::new();
        for c in &holistic_arguments(a) {
            args.push(self.expr(scope, c)?);
        }
        let mut function = FunctionExpr::new(a.function.name.clone(), args);
        function.name.qualification = vec!["system".into(), "main".into()];
        function.distinct = a.distinct;
        // `BuildAggregateCall`: a state the aggregate hands on, as a combine or finalize reads it
        function.export_state = a.function.export.is_some();
        if let Some(filter) = &a.filter {
            function.filter = Some(Box::new(self.expr(scope, filter)?));
        }
        for (e, modifiers) in &a.order_by {
            let expr = self.expr(scope, e)?;
            if !constant_key(e, &expr) {
                function.order_by.push(order_node(*modifiers, expr));
            }
        }
        // `ExportAggregate`: a result type that binding specialized is restored with a cast
        let specialized = !function.export_state
            && a.function.return_type != a.return_type
            && a.return_type.id() == LogicalTypeId::Decimal
            && a.function.return_type.id() == LogicalTypeId::Decimal;
        if specialized {
            return Ok(cast(&a.return_type, function.into(), false));
        }
        Ok(collate(&a.return_type, function.into()))
    }

    /// `ExportPivotDefault`: the aggregate of no rows, which a pivot column takes where its group lacks its key, as
    /// the call of the aggregate on NULL arguments.
    fn pivot_default(&mut self, aggregate: &BoundAggregate) -> Res<Expr> {
        let volatile = crate::planner::expression::VOLATILE_FUNCTIONS.contains(&aggregate.function.name.as_str());
        if volatile || (self.aggregate_can_throw)(&aggregate.function, &aggregate.children) {
            return Err("A volatile or fallible PIVOT default must be evaluated before query execution".into());
        }
        if aggregate.function.export.is_some() {
            return Err("The PIVOT default requires an ordinary aggregate invocation".into());
        }
        let mut copy = aggregate.clone();
        let mut outer_reference = false;
        let mut replace = |e: &mut BoundExpr| {
            e.walk_mut(&mut |e| {
                if let BoundExprKind::ColumnRef { depth, .. } = &e.kind {
                    if *depth != 0 {
                        outer_reference = true;
                    } else {
                        *e = BoundExpr::constant(Value::null(e.return_type.clone()));
                    }
                }
            });
        };
        copy.children.iter_mut().for_each(&mut replace);
        copy.filter.iter_mut().for_each(&mut replace);
        copy.order_by.iter_mut().for_each(|(e, _)| replace(e));
        if outer_reference {
            return Err("The PIVOT default contains an unresolved outer reference".into());
        }
        self.aggregate_call(&Scope::default(), &copy)
    }

    /// `LogicalPivot::ToSQL`: each pivot column is the element of its aggregate's list at the position of its key in
    /// the list of keys, the last one where a key repeats, or the aggregate of no rows, from a CTE of one row.
    fn pivot(
        &mut self,
        child: Relation,
        group_count: usize,
        pivot_values: &[String],
        aggregates: &[BoundAggregate],
    ) -> Res<Body> {
        let aggregate_count = aggregates.len();
        let target_count = pivot_values.len().checked_div(aggregate_count).unwrap_or(0);
        if target_count == 0 {
            return Err("The PIVOT has no output targets".into());
        }
        // the aggregates of no rows: SELECT aggregate(NULL, ...) AS c0, ... WHERE false
        let mut defaults = SelectNode {
            where_clause: Some(Box::new(Expr::constant(Literal::boolean(false)))),
            ..SelectNode::default()
        };
        let defaults_name = self.alias();
        for (i, aggregate) in aggregates.iter().enumerate() {
            let value = self.pivot_default(aggregate)?;
            defaults.select_list.push(value.with_alias(field_name(i)));
        }
        let input = self.subquery(child);
        let column = |i: usize| input.columns[i].expr.clone();
        let keys = column(group_count + aggregate_count);
        let key_name = self.alias();
        let encoded_keys = system_function(
            "list_transform",
            vec![
                keys.clone(),
                Expr::lambda(
                    std::slice::from_ref(&key_name),
                    system_function("encode", vec![Expr::column(vec![key_name.clone()])]),
                ),
            ],
        );
        let reversed_keys = system_function("list_reverse", vec![encoded_keys]);
        let length = system_function("len", vec![keys]);
        let mut columns: Vec<Column> = (0..group_count).map(|i| Column::plain(column(i))).collect();
        let mut seen_keys = std::collections::HashSet::new();
        for target in 0..target_count {
            let key = &pivot_values[target * aggregate_count];
            let first_target = seen_keys.insert(key.clone());
            // the last position of the key, counted from the front
            let position = if first_target {
                system_function(
                    "list_position",
                    vec![
                        reversed_keys.clone(),
                        system_function("encode", vec![Expr::constant(Literal::string(key.clone()))]),
                    ],
                )
            } else {
                cast(&LogicalType::BIGINT, Expr::constant(Literal::null()), false)
            };
            let one = Expr::constant(Literal::integer(1));
            let index = FunctionExpr::operator(
                "-",
                vec![
                    FunctionExpr::operator("+", vec![length.clone(), one]).into(),
                    position.clone(),
                ],
            )
            .into();
            for a in 0..aggregate_count {
                let fallback = Expr::column(vec![defaults_name.clone(), field_name(a)]);
                let expr = if first_target {
                    let element = system_function("list_extract", vec![column(group_count + a), Expr::clone(&index)]);
                    ExprKind::Case {
                        checks: vec![(Expr::operator(OperatorType::IsNull, vec![position.clone()]), fallback)],
                        else_expr: Box::new(element),
                        simple: Default::default(),
                    }
                    .into()
                } else {
                    fallback
                };
                columns.push(Column {
                    expr,
                    kind: Kind::Computed,
                    volatile: false,
                    throws: false,
                });
            }
        }
        let mut source: TableRef = TableRefKind::BaseTable {
            name: QualifiedName::new(defaults_name.clone()),
            at_clause: None,
        }
        .into();
        source.alias = defaults_name.clone();
        let from: TableRef = TableRefKind::Join(JoinRef {
            left: Box::new(input.from),
            right: Box::new(source),
            condition: None,
            using_columns: Vec::new(),
            join_type: JoinType::Inner,
            ref_type: JoinRefType::Cross,
            is_implicit: false,
            nearest_count: 0,
            nearest_descending: false,
            nearest_approx: false,
            ranking_expression: None,
        })
        .into();
        self.ctes.push((
            defaults_name,
            CteInfo {
                aliases: Vec::new(),
                query: Box::new(QueryNode {
                    kind: QueryNodeKind::Select(Box::new(defaults)),
                    modifiers: Vec::new(),
                    cte_map: Default::default(),
                }),
                key_targets: Vec::new(),
                materialized: CteMaterialize::Always,
            },
        ));
        Ok(Body::Select(self.export_row(Select::new(from, columns))))
    }

    /// `ExportRow`: the columns of `select` packed into one struct and unnested again in a subquery, so that the row
    /// is evaluated below what reads it, which can filter or limit the rows, and all of it, whichever of its columns
    /// are read.
    fn export_row(&mut self, mut select: Select) -> Select {
        let count = select.columns.len();
        let mut pack = FunctionExpr::new("struct_pack", Vec::new());
        pack.name.qualification = vec!["system".into(), "main".into()];
        pack.args = select
            .columns
            .drain(..)
            .enumerate()
            .map(|(i, column)| FunctionArgument {
                name: field_name(i),
                expr: column.expr,
            })
            .collect();
        let list = system_function("list_value", vec![pack.into()]);
        select.columns = vec![Column {
            expr: FunctionExpr::new("unnest", vec![list]).into(),
            kind: Kind::Unnest,
            volatile: false,
            throws: false,
        }];
        let alias = self.alias();
        let node = finish(select, &[field_name(0)]);
        let mut from = TableRef::subquery(SelectStatement { node });
        from.alias = alias.clone();
        from.column_name_alias = vec![field_name(0)];
        let columns = (0..count)
            .map(|i| Column {
                expr: system_function(
                    "struct_extract",
                    vec![
                        Expr::column(vec![alias.clone(), field_name(0)]),
                        Expr::constant(Literal::string(field_name(i))),
                    ],
                ),
                kind: Kind::Computed,
                volatile: false,
                throws: false,
            })
            .collect();
        Select::new(from, columns)
    }

    fn window(&mut self, child: Relation, windows: &[BoundWindow]) -> Res<Body> {
        let fields = child.fields.clone();
        // `ExportContextExpressions`: the windows go into the SELECT below only where it is a `PlainScope`, its
        // columns those of its FROM as they are
        let mut select = match child.body {
            Body::Select(s) if s.is_plain_scope() => s,
            body => self.subquery(Relation {
                body,
                fields: fields.clone(),
            }),
        };
        let scope = Scope::of(&select, &fields);
        for w in windows {
            let expr = self.window_call(&scope, w)?;
            select.columns.push(Column {
                expr,
                kind: Kind::Window,
                volatile: false,
                throws: false,
            });
        }
        Ok(Body::Select(select))
    }

    fn window_call(&mut self, scope: &Scope, w: &BoundWindow) -> Res<Expr> {
        use ast::WindowBoundary as B;
        let name = match w.function {
            WindowFunction::Aggregate => w.aggregate.as_ref().ok_or("window aggregate")?.name.clone(),
            WindowFunction::RowNumber => "row_number".into(),
            WindowFunction::Rank => "rank".into(),
            WindowFunction::DenseRank => "dense_rank".into(),
            WindowFunction::PercentRank => "percent_rank".into(),
            WindowFunction::CumeDist => "cume_dist".into(),
            WindowFunction::Ntile => "ntile".into(),
            WindowFunction::Lag => "lag".into(),
            WindowFunction::Lead => "lead".into(),
            WindowFunction::FirstValue => "first_value".into(),
            WindowFunction::LastValue => "last_value".into(),
            WindowFunction::NthValue => "nth_value".into(),
            WindowFunction::Fill => "fill".into(),
        };
        let mut window = WindowExpr {
            name: QualifiedName {
                qualification: vec!["system".into(), "main".into()],
                name,
            },
            ..Default::default()
        };
        for c in &w.children {
            window.args.push(FunctionArgument::positional(self.expr(scope, c)?));
        }
        for p in &w.partitions {
            window.partitions.push(self.expr(scope, p)?);
        }
        // RANGE offsets and GROUPS frames are defined by the ORDER BY
        let order_dependent = |b: &ast::WindowBoundary| {
            matches!(
                b,
                B::ExprPrecedingRange
                    | B::ExprFollowingRange
                    | B::CurrentRowGroups
                    | B::ExprPrecedingGroups
                    | B::ExprFollowingGroups
            )
        };
        let frame_needs_order = order_dependent(&w.start) || order_dependent(&w.end);
        for (e, m) in &w.orders {
            let expr = self.expr(scope, e)?;
            if frame_needs_order || !constant_key(e, &expr) {
                window.orders.push(order_node(*m, expr));
            }
        }
        for (e, m) in &w.arg_orders {
            let expr = self.expr(scope, e)?;
            if !constant_key(e, &expr) {
                window.arg_orders.push(order_node(*m, expr));
            }
        }
        if let Some(filter) = &w.filter {
            window.filter = Some(Box::new(self.expr(scope, filter)?));
        }
        window.distinct = w.distinct;
        window.ignore_nulls = w.ignore_nulls;
        window.has_ignore_nulls = w.ignore_nulls;
        window.start = w.start;
        window.end = w.end;
        window.exclude = w.exclude;
        let range = |b: B| matches!(b, B::ExprPrecedingRange | B::ExprFollowingRange);
        let boundary = |this: &mut Self, b: B, e: &Option<BoundExpr>| -> Res<Option<Box<Expr>>> {
            let Some(e) = e else { return Ok(None) };
            if !range(b) {
                return Ok(Some(Box::new(this.expr(scope, e)?)));
            }
            // RANGE keeps the value at the boundary, the order key plus or minus the offset
            let BoundExprKind::Function { function, children, .. } = &uncast(e).kind else {
                return Err("A RANGE frame without its offset has no SQL export".into());
            };
            let order = w.orders.first().ok_or("RANGE frame without ORDER BY")?;
            let preceding = b == B::ExprPrecedingRange;
            let descending = order.1.order == SortOrder::Descending;
            let expected = if preceding != descending { "-" } else { "+" };
            if function.name != expected || children.len() != 2 || !same_expr(uncast(&children[0]), uncast(&order.0)) {
                return Err("A RANGE frame without its offset has no SQL export".into());
            }
            Ok(Some(Box::new(this.expr(scope, &children[1])?)))
        };
        window.start_expr = boundary(self, w.start, &w.start_expr)?;
        window.end_expr = boundary(self, w.end, &w.end_expr)?;
        Ok(collate(&w.return_type, ExprKind::Window(Box::new(window)).into()))
    }

    /// ORDER BY over a relation: the SELECT, with the order instead of any it had.
    /// An ORDER BY over `child`, with a LIMIT to come where `top_n`.
    fn order(&mut self, child: Relation, orders: &[BoundOrderByNode], top_n: bool) -> Res<Select> {
        let fields = child.fields.clone();
        let mut select = match child.body {
            Body::Select(s) if !s.distinct && s.limit.is_none() => s,
            body => self.wrap(Relation {
                body,
                fields: fields.clone(),
            }),
        };
        let mut read = Vec::new();
        for o in orders {
            read_bindings(&o.expr, &mut read);
        }
        let positions: Vec<usize> = read
            .iter()
            .filter_map(|b| fields.iter().position(|f| f.binding == *b))
            .collect();
        // `ComposeOrder`: the keys go into the SELECT only as columns it reads as they are (a literal key would be a
        // position, or rejected), and a LIMIT only after a SELECT none of whose columns can fail or aggregate
        let plain_keys = orders.iter().all(|o| match &o.expr.kind {
            BoundExprKind::ColumnRef { binding, depth: 0 } => fields
                .iter()
                .position(|f| f.binding == *binding)
                .and_then(|p| select.columns.get(p))
                .is_some_and(|c| matches!(c.expr.kind, ExprKind::ColumnRef(_))),
            _ => false,
        });
        let limit_safe = !top_n || (select.groups.is_none() && select.columns.iter().all(|c| !c.throws));
        if !plain_keys || !limit_safe || !select.composable() {
            select = self.subquery(Relation {
                body: Body::Select(select),
                fields: fields.clone(),
            });
        } else if !Self::substitutable(&select, &positions, Kind::Window)
            || positions.iter().any(|&p| select.columns[p].volatile)
            || (matches!(select.from.kind, TableRefKind::Empty) && select.groups.is_none())
        {
            select = self.wrap(Relation {
                body: Body::Select(select),
                fields: fields.clone(),
            });
        }
        let scope = Scope::of(&select, &fields);
        let mut order = Vec::new();
        for o in orders {
            let expr = self.expr(&scope, &o.expr)?;
            if constant_key(&o.expr, &expr) {
                continue;
            }
            order.push(order_node(o.modifiers, expr));
        }
        select.order = order;
        Ok(select)
    }

    fn limitable(&mut self, child: Relation) -> Select {
        let fields = child.fields.clone();
        match child.body {
            Body::Select(s) if s.limit.is_none() => s,
            body => self.wrap(Relation { body, fields }),
        }
    }

    fn limit_values(
        &mut self,
        limit: Option<u64>,
        offset: u64,
        percent: bool,
    ) -> Res<(Option<Expr>, Option<Expr>, bool)> {
        let as_bigint = |this: &mut Self, v: u64| -> Res<Expr> {
            match i64::try_from(v) {
                Ok(v) => this.constant(&Value::bigint(v)),
                Err(_) => Ok(Expr::constant(Literal::number(v.to_string()))),
            }
        };
        let limit = limit.map(|l| as_bigint(self, l)).transpose()?;
        let offset = (offset > 0).then(|| as_bigint(self, offset)).transpose()?;
        Ok((limit, offset, percent))
    }

    /// A child of a join: what goes into the FROM clause, the filters on it, and its columns.
    fn join_input(&mut self, relation: Relation, keep_filters: bool) -> (TableRef, Vec<Expr>, Vec<Column>) {
        let fields = relation.fields.clone();
        let mut select = match relation.body {
            Body::Select(s)
                if s.is_simple()
                    && s.sample.is_none()
                    && s.columns.iter().all(|c| c.kind <= Kind::Computed && !c.volatile)
                    && !matches!(s.from.kind, TableRefKind::Empty) =>
            {
                s
            }
            body => self.wrap(Relation {
                body,
                fields: fields.clone(),
            }),
        };
        if (!keep_filters || select.unsafe_filters) && !select.filters.is_empty() {
            select = self.wrap(Relation {
                body: Body::Select(select),
                fields,
            });
        }
        (select.from, select.filters, select.columns)
    }

    fn join(
        &mut self,
        left: Relation,
        right: Relation,
        join_type: JoinType,
        ref_type: JoinRefType,
        conditions: &[JoinCondition],
        predicate: Option<&BoundExpr>,
    ) -> Res<Body> {
        let (left_fields, right_fields) = (left.fields.clone(), right.fields.clone());
        // a filter of a side can go into WHERE where it removes rows the join would remove too, or
        // into ON for the side whose missing rows the join makes up
        let (left_keep, right_keep) = match (ref_type, join_type) {
            (JoinRefType::Positional, _) => (false, false),
            (JoinRefType::Asof, _) => (join_type == JoinType::Inner || join_type == JoinType::Left, false),
            (_, JoinType::Inner | JoinType::Semi | JoinType::Anti | JoinType::Left) => (true, true),
            (_, JoinType::Right | JoinType::RightSemi | JoinType::RightAnti) => (true, true),
            _ => (false, false),
        };
        let (left_from, left_filters, left_columns) = self.join_input(left, left_keep);
        let (right_from, right_filters, right_columns) = self.join_input(right, right_keep);
        let left_select = Select::new(TableRef::empty(), left_columns.clone());
        let right_select = Select::new(TableRef::empty(), right_columns.clone());
        let mut scope = Scope::of(&left_select, &left_fields);
        scope.add(&right_select, &right_fields);
        let mut on = Vec::new();
        for c in conditions {
            let op = c.comparison;
            on.push(Expr::comparison(
                op,
                self.expr(&scope, &c.left)?,
                self.expr(&scope, &c.right)?,
            ));
        }
        if let Some(p) = predicate {
            on.push(self.expr(&scope, p)?);
        }
        let mut filters = Vec::new();
        match join_type {
            JoinType::Inner => {
                filters.extend(left_filters);
                filters.extend(right_filters);
            }
            JoinType::Left | JoinType::Semi | JoinType::Anti => {
                filters.extend(left_filters);
                on.extend(right_filters);
            }
            JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => {
                on.extend(left_filters);
                filters.extend(right_filters);
            }
            _ => {}
        }
        let (left_from, right_from, sql_type, columns) = match join_type {
            JoinType::Semi | JoinType::Anti => (left_from, right_from, join_type, left_columns),
            // the left side of a SEMI or ANTI join is the one it keeps
            JoinType::RightSemi => (right_from, left_from, JoinType::Semi, right_columns),
            JoinType::RightAnti => (right_from, left_from, JoinType::Anti, right_columns),
            _ => {
                let mut columns = left_columns;
                columns.extend(right_columns);
                (left_from, right_from, join_type, columns)
            }
        };
        let condition = if ref_type == JoinRefType::Cross || ref_type == JoinRefType::Positional {
            if !on.is_empty() {
                return Err("A condition on a cross product".into());
            }
            None
        } else {
            Some(conjoin(on).unwrap_or_else(|| Box::new(Expr::constant(Literal::boolean(true)))))
        };
        let from: TableRef = TableRefKind::Join(JoinRef {
            left: Box::new(left_from),
            right: Box::new(right_from),
            condition,
            using_columns: Vec::new(),
            join_type: sql_type,
            ref_type,
            is_implicit: false,
            nearest_count: 0,
            nearest_descending: false,
            nearest_approx: false,
            ranking_expression: None,
        })
        .into();
        let mut select = Select::new(from, columns);
        select.filters = filters;
        Ok(Body::Select(select))
    }

    /// A MARK join: the rows of the left side, and whether the right side has a match for each, as
    /// `JOIN BY (TYPE MARK)`, which binds to the same join.
    fn mark_join(
        &mut self,
        left: Relation,
        right: Relation,
        conditions: &[JoinCondition],
        predicate: Option<&BoundExpr>,
    ) -> Res<Body> {
        let (left_fields, right_fields) = (left.fields.clone(), right.fields.clone());
        if !conditions.is_empty() {
            // the ON of `JOIN BY (TYPE MARK)` binds to a predicate, and keys compare NULLs otherwise
            let mut select = self.markable(left);
            let inner = self.wrap(right);
            let mut scope = Scope::of(&select, &left_fields);
            scope.add(&inner, &right_fields);
            let mark = self.mark_value(&scope, &inner, conditions, predicate)?;
            select.columns.push(Column {
                expr: mark,
                kind: Kind::Computed,
                volatile: false,
                throws: false,
            });
            return Ok(Body::Select(select));
        }
        let (left_from, left_filters, left_columns) = self.join_input(left, true);
        let (right_from, _, right_columns) = self.join_input(right, false);
        let mut scope = Scope::of(&Select::new(TableRef::empty(), left_columns.clone()), &left_fields);
        scope.add(&Select::new(TableRef::empty(), right_columns), &right_fields);
        let mut on = Vec::new();
        for c in conditions {
            let op = c.comparison;
            on.push(Expr::comparison(
                op,
                self.expr(&scope, &c.left)?,
                self.expr(&scope, &c.right)?,
            ));
        }
        if let Some(p) = predicate {
            on.push(self.expr(&scope, p)?);
        }
        let from: TableRef = TableRefKind::Join(JoinRef {
            left: Box::new(left_from),
            right: Box::new(right_from),
            condition: Some(conjoin(on).unwrap_or_else(|| Box::new(Expr::constant(Literal::boolean(true))))),
            using_columns: Vec::new(),
            join_type: JoinType::Mark,
            ref_type: JoinRefType::Regular,
            is_implicit: false,
            nearest_count: 0,
            nearest_descending: false,
            nearest_approx: false,
            ranking_expression: None,
        })
        .into();
        let mut columns = left_columns;
        columns.push(Column {
            expr: Expr::column(vec!["__mark_join_marker".into()]),
            kind: Kind::Mark,
            volatile: false,
            throws: false,
        });
        let mut select = Select::new(from, columns);
        select.filters = left_filters;
        Ok(Body::Select(select))
    }

    /// The left side of a MARK or SINGLE join, which gets a column computed from each of its rows.
    fn markable(&mut self, left: Relation) -> Select {
        let fields = left.fields.clone();
        let select = self.simple(left);
        if select.columns.iter().any(|c| c.kind > Kind::Computed || c.volatile)
            || matches!(select.from.kind, TableRefKind::Empty)
        {
            return self.wrap(Relation {
                body: Body::Select(select),
                fields,
            });
        }
        select
    }

    /// `SELECT 1 FROM inner WHERE ...`, as EXISTS.
    fn exists(inner: &Select, predicates: Vec<Expr>) -> Expr {
        let mut sub = Select::new(
            inner.from.clone(),
            vec![Column::plain(Expr::constant(Literal::integer(1)))],
        );
        sub.filters = inner.filters.clone();
        sub.filters.extend(predicates);
        let node = finish(sub, &[]);
        ExprKind::Subquery {
            subquery: Box::new(SelectStatement { node }),
            subquery_type: SubqueryType::Exists,
            child: None,
            comparison: ComparisonOp::Equal,
        }
        .into()
    }

    /// The marker of a MARK join (`PhysicalJoin` with `JoinType::Mark`): TRUE if a right row with
    /// the keys of the left row satisfies the predicate, NULL if none does but for one it is NULL or
    /// a key compared with `=` is NULL while there are right rows, and FALSE otherwise.
    fn mark_value(
        &mut self,
        scope: &Scope,
        inner: &Select,
        conditions: &[JoinCondition],
        predicate: Option<&BoundExpr>,
    ) -> Res<Expr> {
        if let ([condition], None) = (conditions, predicate)
            && condition.comparison == ComparisonOp::Equal
        {
            // IN is exactly that
            let key = self.expr(scope, &condition.right)?;
            let mut sub = Select::new(inner.from.clone(), vec![Column::plain(key)]);
            sub.filters = inner.filters.clone();
            let node = finish(sub, &[]);
            let child = self.expr(scope, &condition.left)?;
            return Ok(ExprKind::Subquery {
                subquery: Box::new(SelectStatement { node }),
                subquery_type: SubqueryType::Any,
                child: Some(Box::new(child)),
                comparison: ComparisonOp::Equal,
            }
            .into());
        }
        let mut keys = Vec::new();
        let mut left_nulls = Vec::new();
        let mut right_nulls = Vec::new();
        for c in conditions {
            let l = self.expr(scope, &c.left)?;
            let r = self.expr(scope, &c.right)?;
            if !c.null_safe() {
                left_nulls.push(Expr::operator(OperatorType::IsNull, vec![l.clone()]));
                right_nulls.push(Expr::operator(OperatorType::IsNull, vec![r.clone()]));
            }
            let op = c.comparison;
            keys.push(Expr::comparison(op, l, r));
        }
        let predicate = predicate.map(|p| self.expr(scope, p)).transpose()?;
        let null = self.constant(&Value::null(LogicalType::BOOLEAN))?;
        let mut checks = Vec::new();
        let mut matched = keys.clone();
        matched.extend(predicate.clone());
        checks.push((Self::exists(inner, matched), Expr::constant(Literal::boolean(true))));
        if let Some(p) = predicate {
            let mut unknown = keys.clone();
            unknown.push(Expr::operator(OperatorType::IsNull, vec![p]));
            checks.push((Self::exists(inner, unknown), null.clone()));
        }
        if !left_nulls.is_empty() {
            let or = |children: Vec<Expr>| -> Expr {
                if children.len() == 1 {
                    children.into_iter().next().expect("one")
                } else {
                    ExprKind::Conjunction { and: false, children }.into()
                }
            };
            let mut any_null = left_nulls;
            any_null.push(Self::exists(inner, vec![or(right_nulls)]));
            let condition = ExprKind::Conjunction {
                and: true,
                children: vec![Self::exists(inner, Vec::new()), or(any_null)],
            }
            .into();
            checks.push((condition, null));
        }
        Ok(ExprKind::Case {
            checks,
            else_expr: Box::new(Expr::constant(Literal::boolean(false))),
            simple: Default::default(),
        }
        .into())
    }

    /// A duplicate-eliminated join: the right side reads the keys of the left rows, so for one left
    /// row it is the right side of only its keys, a correlated subquery.
    #[allow(clippy::too_many_arguments)]
    fn delim_join(
        &mut self,
        left: Relation,
        op: &LogicalOperator,
        join_type: JoinType,
        conditions: &[JoinCondition],
        predicate: Option<&BoundExpr>,
        delim: &std::sync::Arc<parking_lot::Mutex<pintaildb_common::column_data::ColumnDataCollection>>,
        error_on_multiple_rows: bool,
    ) -> Res<Body> {
        let left_fields = left.fields.clone();
        let mut select = self.markable(left);
        let left_scope = Scope::of(&select, &left_fields);
        let mut values = Vec::new();
        for c in conditions {
            values.push(self.column(&left_scope, &c.left)?);
        }
        self.delims.push((std::sync::Arc::as_ptr(delim) as usize, values));
        let right = self.export_child(op, 1);
        self.delims.pop();
        let right = right?;
        let right_fields = right.fields.clone();
        let inner = self.wrap(right);
        let mut scope = Scope::of(&select, &left_fields);
        scope.add(&inner, &right_fields);
        match join_type {
            JoinType::Mark => {
                let mark = self.mark_value(&scope, &inner, conditions, predicate)?;
                select.columns.push(Column {
                    expr: mark,
                    kind: Kind::Computed,
                    volatile: false,
                    throws: false,
                });
            }
            JoinType::Single => {
                let mut keys = Vec::new();
                for c in conditions {
                    let op = c.comparison;
                    keys.push(Expr::comparison(
                        op,
                        self.expr(&scope, &c.left)?,
                        self.expr(&scope, &c.right)?,
                    ));
                }
                if let Some(p) = predicate {
                    keys.push(self.expr(&scope, p)?);
                }
                // a scalar subquery per column: NULL without a row, an error with more than one
                for column in &inner.columns {
                    let mut sub = Select::new(inner.from.clone(), vec![column.clone()]);
                    sub.filters = inner.filters.clone();
                    sub.filters.extend(keys.iter().cloned());
                    if !error_on_multiple_rows {
                        sub.limit = Some(self.limit_values(Some(1), 0, false)?);
                    }
                    let node = finish(sub, &[]);
                    select.columns.push(Column {
                        expr: ExprKind::Subquery {
                            subquery: Box::new(SelectStatement { node }),
                            subquery_type: SubqueryType::Scalar,
                            child: None,
                            comparison: ComparisonOp::Equal,
                        }
                        .into(),
                        kind: Kind::Computed,
                        volatile: false,
                        throws: false,
                    });
                }
            }
            _ => {
                return Err(format!(
                    "A duplicate-eliminated {} join has no SQL export",
                    join_type.name()
                ));
            }
        }
        Ok(Body::Select(select))
    }

    fn lateral_join(
        &mut self,
        left: Relation,
        right: &LogicalOperator,
        join_type: JoinType,
        bindings: &[ColumnBinding],
        correlated: &[BoundExpr],
        predicate: Option<&BoundExpr>,
    ) -> Res<Body> {
        if !matches!(join_type, JoinType::Inner | JoinType::Left) {
            return Err(format!("A lateral {} join has no SQL export", join_type.name()));
        }
        let left_fields = left.fields.clone();
        let (left_from, left_filters, left_columns) = self.join_input(left, true);
        let left_select = Select::new(TableRef::empty(), left_columns.clone());
        let left_scope = Scope::of(&left_select, &left_fields);
        let mut outer = Scope::default();
        for (binding, e) in bindings.iter().zip(correlated) {
            let column = self.column(&left_scope, e)?;
            outer.columns.insert(*binding, (column, e.return_type.clone()));
        }
        self.outer.push(outer);
        let inner = self.export(right);
        self.outer.pop();
        let inner = inner?;
        let right_fields = inner.fields.clone();
        let count = right_fields.len();
        let alias = self.alias();
        let node = self.query(inner);
        let mut right_from = TableRef::subquery(SelectStatement { node });
        right_from.alias = alias.clone();
        right_from.column_name_alias = (0..count).map(field_name).collect();
        let right_columns: Vec<Column> = (0..count)
            .map(|i| Column::plain(Expr::column(vec![alias.clone(), field_name(i)])))
            .collect();
        let mut scope = left_scope;
        scope.add(&Select::new(TableRef::empty(), right_columns.clone()), &right_fields);
        let condition = match predicate {
            Some(p) => self.expr(&scope, p)?,
            None => Expr::constant(Literal::boolean(true)),
        };
        // `LATERAL`: a subquery that reads the columns of the left side
        let lateral = TableRef {
            kind: TableRefKind::Join(JoinRef {
                left: Box::new(left_from),
                right: Box::new(right_from),
                condition: Some(Box::new(condition)),
                using_columns: Vec::new(),
                join_type,
                ref_type: JoinRefType::Regular,
                is_implicit: false,
                nearest_count: 0,
                nearest_descending: false,
                nearest_approx: false,
                ranking_expression: None,
            }),
            alias: String::new(),
            column_name_alias: Vec::new(),
            sample: None,
            query_location: Default::default(),
        };
        let mut columns = left_columns;
        columns.extend(right_columns);
        let mut select = Select::new(lateral, columns);
        select.filters = left_filters;
        Ok(Body::Select(select))
    }

    // -----------------------------------------------------------------------------------------------------------
    // Expressions (`BoundExpressionSQLExporter`)
    // -----------------------------------------------------------------------------------------------------------

    fn lookup(&self, scope: &Scope, binding: ColumnBinding) -> Option<(Expr, LogicalType)> {
        if let Some((column, ty)) = scope.columns.get(&binding) {
            return Some((column.expr.clone(), ty.clone()));
        }
        self.outer
            .iter()
            .rev()
            .find_map(|s| s.columns.get(&binding))
            .map(|(column, ty)| (column.expr.clone(), ty.clone()))
    }

    /// `BoundExpressionSQLExportState::Export`.
    fn expr(&mut self, scope: &Scope, e: &BoundExpr) -> Res<Expr> {
        let expr = match &e.kind {
            BoundExprKind::Constant(value) => return self.constant(value),
            BoundExprKind::Parameter { .. } => {
                return self.constant(&crate::planner::expression::parameter_null(&e.return_type));
            }
            BoundExprKind::ColumnRef { binding, .. } => {
                let Some((mut expr, ty)) = self.lookup(scope, *binding) else {
                    return Err("The SQL column binding resolver has no matching entry".into());
                };
                expr.alias.clear();
                if !e.return_type.equals_including_collation(&ty) && e.return_type.id() == LogicalTypeId::Varchar {
                    if e.return_type.collation().is_none_or(str::is_empty) {
                        return Err("Clearing an input collation requires a SQL representation".into());
                    }
                    expr = collate(&e.return_type, expr);
                }
                return Ok(expr);
            }
            BoundExprKind::JoinFilter { .. } | BoundExprKind::TopNFilter { .. } => {
                return Err("A dynamic filter has no SQL export".into());
            }
            BoundExprKind::InList { .. } => {
                return Err("A filter of a physical scan has no SQL export".into());
            }
            BoundExprKind::Reference(index) => {
                let Some(expr) = self.lambdas.last().and_then(|l| l.get(*index)) else {
                    return Err("A bound reference has no SQL export".into());
                };
                return Ok(expr.clone());
            }
            // `TryExportCompressedMaterialization`: what compressed materialization casts to is the value as it was
            BoundExprKind::Cast {
                child, try_cast: false, ..
            } if e.is_compressed_cast() => self.expr(scope, child)?,
            BoundExprKind::Cast { child, try_cast, .. } => {
                if !representable(&e.return_type) || !representable(&child.return_type) {
                    return Err("The cast type has no SQL type representation".into());
                }
                let ty = &e.return_type;
                if ty.is_aggregate_state() {
                    if *try_cast {
                        return Err("Aggregate state TRY_CAST or custom casts require a SQL representation".into());
                    }
                    let child = self.expr(scope, child)?;
                    let layout = ty.state_layout();
                    let state = if has_nested_collation(&layout) {
                        cast_to_constructed_type(&layout, child)?
                    } else {
                        cast(&layout, child, false)
                    };
                    return state_to_sql(ty, state);
                }
                if has_nested_collation(ty) {
                    if *try_cast || *ty == child.return_type {
                        return Err("This cast cannot preserve nested collations through SQL".into());
                    }
                    let child = self.expr(scope, child)?;
                    return cast_to_constructed_type(ty, child);
                }
                let child = self.expr(scope, child)?;
                cast(ty, child, *try_cast)
            }
            BoundExprKind::Comparison { op, left, right } => {
                Expr::comparison(*op, self.expr(scope, left)?, self.expr(scope, right)?)
            }
            BoundExprKind::Conjunction { and, children } => {
                let children = children.iter().map(|c| self.expr(scope, c)).collect::<Res<Vec<_>>>()?;
                ExprKind::Conjunction { and: *and, children }.into()
            }
            BoundExprKind::Operator { op, children } => {
                let children = children.iter().map(|c| self.expr(scope, c)).collect::<Res<Vec<_>>>()?;
                if *op == BoundOperator::HasError {
                    // spelled out, so that a macro of the same name cannot capture the replay
                    let mut call = FunctionExpr::new("has_error", children);
                    call.name.qualification = vec!["system".to_string(), "main".to_string()];
                    return Ok(Expr::from(ExprKind::Function(call)));
                }
                let op = match op {
                    BoundOperator::Not => OperatorType::Not,
                    BoundOperator::IsNull => OperatorType::IsNull,
                    BoundOperator::IsNotNull => OperatorType::IsNotNull,
                    BoundOperator::Coalesce => OperatorType::Coalesce,
                    BoundOperator::Try => OperatorType::Try,
                    BoundOperator::HasError => unreachable!("exported as a function"),
                    BoundOperator::In => OperatorType::In,
                    BoundOperator::NotIn => OperatorType::NotIn,
                };
                Expr::operator(op, children)
            }
            BoundExprKind::Case { checks, else_expr } => {
                let mut sql = Vec::new();
                for (when, then) in checks {
                    sql.push((self.expr(scope, when)?, self.expr(scope, then)?));
                }
                ExprKind::Case {
                    checks: sql,
                    else_expr: Box::new(self.expr(scope, else_expr)?),
                    simple: Default::default(),
                }
                .into()
            }
            BoundExprKind::Between {
                input,
                lower,
                upper,
                lower_inclusive,
                upper_inclusive,
            } if !(*lower_inclusive && *upper_inclusive) => self.expr(
                scope,
                &BoundExpr::between_comparisons(input, lower, upper, *lower_inclusive, *upper_inclusive),
            )?,
            BoundExprKind::Between {
                input, lower, upper, ..
            } => ExprKind::Between {
                input: Box::new(self.expr(scope, input)?),
                lower: Box::new(self.expr(scope, lower)?),
                upper: Box::new(self.expr(scope, upper)?),
            }
            .into(),
            BoundExprKind::Sequence {
                op,
                sequence,
                arguments,
                ..
            } => {
                let name = match op {
                    SequenceOp::Next => "nextval",
                    SequenceOp::Current => "currval",
                    SequenceOp::Set => "setval",
                };
                let mut args = vec![Expr::constant(Literal::string(sequence.name.clone()))];
                for a in arguments {
                    args.push(self.expr(scope, a)?);
                }
                system_function(name, args)
            }
            BoundExprKind::Function { function, children, .. } => {
                // `TryExportCompressedMaterialization`: SQL has the values as they were, without the
                // optimizer's compression, so a compress or decompress function is its input
                if (function.name.starts_with("__internal_compress_")
                    || function.name.starts_with("__internal_decompress_"))
                    && let Some(input) = children.first()
                {
                    return self.expr(scope, input);
                }
                if let Some(expr) = self.extract_call(scope, &function.name, children)? {
                    return Ok(expr);
                }
                // binding keeps the state only: the other arguments are in its type
                if function.name == "to_aggregate_state"
                    && let [state] = children.as_slice()
                {
                    let state = self.expr(scope, state)?;
                    return state_to_sql(&e.return_type, state);
                }
                // `write_log` binds its named arguments in order after the message and the session's log target
                // (`bind_write_log`): SQL names them again, without the target
                if function.name == "write_log" && (6..=7).contains(&children.len()) {
                    let mut call = FunctionExpr::new("write_log", vec![self.expr(scope, &children[0])?]);
                    call.name.qualification = vec!["system".into(), "main".into()];
                    let names = ["level", "log_type", "scope", "disable_logging", "return_value"];
                    for (name, child) in names.iter().zip(&children[2..]) {
                        let expr = self.expr(scope, child)?;
                        call.args.push(FunctionArgument {
                            name: (*name).into(),
                            expr: expr.with_alias(*name),
                        });
                    }
                    return Ok(call.into());
                }
                // `ListSortUnbind`: a collated sort has the collated values of its elements after its options, which
                // binding the call again computes from the elements' collation or the default one
                let children = match function.name.as_str() {
                    "list_sort" | "array_sort" if children.len() == 4 => &children[..3],
                    _ => &children[..],
                };
                let mut args = Vec::new();
                for (i, c) in children.iter().enumerate() {
                    // what the binder needs as a constant stays a literal of its own type
                    let constant = CONSTANT_ARGUMENTS.iter().any(|(f, a)| *f == function.name && *a == i);
                    match &c.kind {
                        BoundExprKind::Constant(value) if constant && !value.is_null() => {
                            args.push(from_value(value)?.0);
                        }
                        _ => args.push(self.expr(scope, c)?),
                    }
                }
                // an operator is a call of its function too: the exported FunctionExpression is no operator
                if matches!(function.name.as_str(), "struct_pack" | "union_value") {
                    // the names of the arguments are those of the fields
                    let fields = e.return_type.struct_children();
                    let skip = usize::from(function.name == "union_value");
                    let mut call = FunctionExpr::new(function.name.clone(), Vec::new());
                    call.name.qualification = vec!["system".into(), "main".into()];
                    for (arg, (name, _)) in args.into_iter().zip(&fields[skip.min(fields.len())..]) {
                        call.args.push(FunctionArgument {
                            name: name.clone(),
                            expr: arg.with_alias(name.clone()),
                        });
                    }
                    call.into()
                } else {
                    // an alias binds to the function it names (`ArraySliceFun::ALIAS`), whose name is its own
                    let name = match function.name.as_str() {
                        "array_slice" => "list_slice",
                        name => name,
                    };
                    system_function(name, args)
                }
            }
            BoundExprKind::Subquery {
                subquery,
                child,
                correlated,
            } => {
                let Some(raw) = &subquery.raw else {
                    return Err("The subquery does not retain its plan".into());
                };
                if subquery.row || !subquery.error_on_multiple_rows {
                    return Err("The subquery has no SQL export".into());
                }
                let mut outer = Scope::default();
                for (binding, c) in subquery.correlated.iter().zip(correlated) {
                    let column = self.column(scope, c)?;
                    outer.columns.insert(*binding, (column, c.return_type.clone()));
                }
                // correlated columns the plan reads through the bindings of this query
                for (binding, value) in &scope.columns {
                    outer.columns.entry(*binding).or_insert_with(|| value.clone());
                }
                self.outer.push(outer);
                let relation = self.export(raw);
                self.outer.pop();
                let node = self.query(relation?);
                let statement = Box::new(SelectStatement { node });
                match subquery.kind {
                    SubqueryKind::Scalar => ExprKind::Subquery {
                        subquery: statement,
                        subquery_type: SubqueryType::Scalar,
                        child: None,
                        comparison: ComparisonOp::Equal,
                    }
                    .into(),
                    SubqueryKind::Exists => ExprKind::Subquery {
                        subquery: statement,
                        subquery_type: SubqueryType::Exists,
                        child: None,
                        comparison: ComparisonOp::Equal,
                    }
                    .into(),
                    SubqueryKind::Any(op) => {
                        let child = child.as_ref().ok_or("ANY without its child")?;
                        ExprKind::Subquery {
                            subquery: statement,
                            subquery_type: SubqueryType::Any,
                            child: Some(Box::new(self.expr(scope, child)?)),
                            comparison: op,
                        }
                        .into()
                    }
                }
            }
            BoundExprKind::ListLambda {
                kind,
                list,
                initial,
                captures,
                body,
            } => {
                let parameters = match kind {
                    LambdaKind::Transform | LambdaKind::Filter => 1,
                    LambdaKind::Reduce => 2,
                };
                let mut references = Vec::new();
                fn reads(e: &BoundExpr, out: &mut Vec<usize>) {
                    if let BoundExprKind::Reference(i) = e.kind {
                        out.push(i);
                    }
                    if !matches!(e.kind, BoundExprKind::ListLambda { .. }) {
                        for c in e.children() {
                            reads(c, out);
                        }
                    }
                }
                reads(body, &mut references);
                let with_index = references.contains(&parameters);
                let depth = self.lambdas.len();
                let mut names: Vec<String> = (0..parameters).map(|i| format!("l{depth}_{i}")).collect();
                if with_index {
                    names.push(format!("l{depth}_i"));
                }
                let mut slots: Vec<Expr> = names.iter().map(|n| Expr::column(vec![n.clone()])).collect();
                if !with_index {
                    slots.push(Expr::constant(Literal::null()));
                }
                for c in captures {
                    slots.push(self.expr(scope, c)?);
                }
                self.lambdas.push(slots);
                let body = self.expr(scope, body);
                self.lambdas.pop();
                let lambda = Expr::lambda(&names, body?);
                let name = match kind {
                    LambdaKind::Transform => "list_transform",
                    LambdaKind::Filter => "list_filter",
                    LambdaKind::Reduce => "list_reduce",
                };
                let mut args = vec![self.expr(scope, list)?, lambda];
                if let Some(initial) = initial {
                    args.push(self.expr(scope, initial)?);
                }
                system_function(name, args)
            }
        };
        let preserves =
            matches!(e.kind, BoundExprKind::Function { .. }) && e.return_type.id() != LogicalTypeId::Varchar;
        if preserves {
            return Ok(expr);
        }
        // `PreserveCollation`: a value of the type, which the result is cast to
        if has_nested_collation(&e.return_type) && !matches!(e.kind, BoundExprKind::Cast { .. }) {
            return cast_to_constructed_type(&e.return_type, expr);
        }
        Ok(collate(&e.return_type, expr))
    }

    /// `struct_extract` and `union_extract`, which bind the key to the position of the field: the
    /// key again (the unbind callbacks of C++).
    fn extract_call(&mut self, scope: &Scope, name: &str, children: &[BoundExpr]) -> Res<Option<Expr>> {
        if !matches!(name, "struct_extract" | "union_extract") || children.len() != 2 {
            return Ok(None);
        }
        let BoundExprKind::Constant(index) = &children[1].kind else {
            return Ok(None);
        };
        let Some(index) = index.as_i128().and_then(|i| usize::try_from(i).ok()) else {
            return Ok(None);
        };
        let ty = &children[0].return_type;
        let key = match (name, ty.id()) {
            ("struct_extract", LogicalTypeId::Tuple) => Expr::constant(Literal::integer(index as i64 + 1)),
            ("struct_extract", _) => {
                let Some((field, _)) = ty.struct_children().get(index) else {
                    return Ok(None);
                };
                Expr::constant(Literal::string(field.clone()))
            }
            _ => {
                let Some((member, _)) = ty.struct_children().get(index + 1) else {
                    return Ok(None);
                };
                Expr::constant(Literal::string(member.clone()))
            }
        };
        let child = self.expr(scope, &children[0])?;
        Ok(Some(system_function(name, vec![child, key])))
    }

    /// `ExportConstant`: the value, cast to its type.
    fn constant(&mut self, value: &Value) -> Res<Expr> {
        constant_expression(value)
    }
}

/// `ConstantExpression::FromValue` as `ExportConstant` spells it: an expression that binds to the value, of its
/// type.
pub(crate) fn constant_expression(value: &Value) -> Res<Expr> {
    let ty = value.logical_type();
    let (expr, typed) = from_value(value)?;
    if typed || ty.id() == LogicalTypeId::SqlNull {
        return Ok(expr);
    }
    if ty.id() == LogicalTypeId::Varchar && ty.collation().is_some_and(|c| !c.is_empty()) {
        return Ok(expr);
    }
    Ok(cast(ty, expr, false))
}

/// How many values a plan may spell out in its SQL, beyond which it has none.
const MAX_INLINE_VALUES: usize = 100_000;

/// How large a value spelled out in the SQL may be, in its bytes.
const MAX_VALUE_BYTES: usize = 64 << 10;

/// How many values an ENUM type spelled out in the SQL may have.
const MAX_ENUM_VALUES: usize = 4096;

/// How long the SQL of a plan may get.
const MAX_SQL_LENGTH: usize = 4 << 20;

/// The arguments that functions bind as constants (`ConstantSQLInput`): by function and position.
const CONSTANT_ARGUMENTS: &[(&str, usize)] = &[("struct_extract_at", 1), ("array_extract", 1), ("list_extract", 1)];

/// The expression under any casts.
fn uncast(e: &BoundExpr) -> &BoundExpr {
    match &e.kind {
        BoundExprKind::Cast { child, .. } => uncast(child),
        _ => e,
    }
}

/// Two expressions that compute the same.
fn same_expr(a: &BoundExpr, b: &BoundExpr) -> bool {
    format!("{:?}", a.kind) == format!("{:?}", b.kind)
}

/// The SELECT of `select`, its columns named `names`.
fn finish(select: Select, names: &[String]) -> QueryNode {
    let mut node = SelectNode {
        select_list: select
            .columns
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let mut expr = c.expr;
                expr.alias = names.get(i).cloned().unwrap_or_default();
                expr
            })
            .collect(),
        from_table: select.from,
        where_clause: conjoin(select.filters),
        sample: select.sample,
        ..Default::default()
    };
    if let Some(groups) = select.groups {
        node.groups = groups;
    }
    node.having = conjoin(select.having);
    let mut modifiers = Vec::new();
    if select.distinct {
        modifiers.push(ResultModifier::Distinct(select.distinct_on));
    }
    if !select.order.is_empty() {
        modifiers.push(ResultModifier::Order(select.order));
    }
    if let Some((limit, offset, percent)) = select.limit {
        modifiers.push(ResultModifier::Limit {
            limit: limit.map(Box::new),
            offset: offset.map(Box::new),
            percent,
        });
    }
    QueryNode {
        kind: QueryNodeKind::Select(Box::new(node)),
        modifiers,
        cte_map: Default::default(),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Values (`ConstantExpression::FromValue`)
// ---------------------------------------------------------------------------------------------------------------

fn string_cast(value: &Value) -> Res<(Expr, bool)> {
    let text = value.try_to_string().map_err(|e| e.to_string())?;
    Ok((
        cast(value.logical_type(), Expr::constant(Literal::string(text)), false),
        true,
    ))
}

/// A value as SQL, and whether it is cast to its type already.
/// `HasUnsupportedVariantKeys`: a struct literal needs keys that are there and differ ignoring case.
fn unsupported_variant_keys(node: &pintaildb_common::variant::VariantNode) -> bool {
    use pintaildb_common::variant::VariantNode as N;
    match node {
        N::Object(children) => {
            let mut names = BTreeSet::new();
            children.iter().any(|(key, child)| {
                key.is_empty() || !names.insert(key.to_lowercase()) || unsupported_variant_keys(child)
            })
        }
        N::Array(items) => items.iter().any(unsupported_variant_keys),
        _ => false,
    }
}

/// `TypeExpression::CanRepresent`: whether SQL can spell `ty`, which it cannot where it holds an ENUM of no values.
fn representable(ty: &LogicalType) -> bool {
    if ty.id() == LogicalTypeId::Enum && ty.enum_values().is_empty() {
        return false;
    }
    ty.child_type().is_none_or(representable) && ty.struct_children().iter().all(|(_, t)| representable(t))
}

/// `ExportAggregateFunction::StateToSQL`: a state of type `ty` as `to_aggregate_state` of `state`, its values, with
/// the name of its aggregate, the types of its arguments (their names where one is `ANY`, the canonical signature) and
/// the constants they were bound to.
fn state_to_sql(ty: &LogicalType, state: Expr) -> Res<Expr> {
    let unsupported = || Unsupported::from("Aggregate state SQL parameters are not representable");
    let Some((function, _, arguments, _)) = ty.aggregate_state_info() else {
        return Err(unsupported());
    };
    let has_any = arguments.iter().any(|t| t.id() == LogicalTypeId::Any);
    let collated = |t: &LogicalType| t.collation().is_some_and(|c| !c.is_empty()) || has_nested_collation(t);
    let mut signature = Vec::with_capacity(arguments.len());
    let mut constants = Vec::with_capacity(arguments.len());
    for (at, argument) in arguments.iter().enumerate() {
        if has_any && ((argument.id() != LogicalTypeId::Any && !representable(argument)) || collated(argument)) {
            return Err(unsupported());
        }
        signature.push(if has_any {
            Expr::constant(Literal::string(argument.to_string()))
        } else {
            system_function("get_type", vec![cast(argument, Expr::constant(Literal::null()), false)])
        });
        let constant = ty
            .aggregate_state_constants()
            .get(at)
            .cloned()
            .flatten()
            .unwrap_or_else(|| Value::null(LogicalType::SQLNULL));
        let constant = from_value(&constant).map_err(|_| unsupported())?.0;
        constants.push(cast(&LogicalType::new(LogicalTypeId::Variant), constant, false));
    }
    let mut arguments = vec![
        state,
        Expr::constant(Literal::string(function.to_string())),
        system_function("list_value", signature),
        system_function("list_value", constants),
    ];
    if let Some(orders) = ty.aggregate_state_orders_value() {
        arguments.push(from_value(&orders)?.0);
    }
    Ok(system_function("to_aggregate_state", arguments))
}

/// `CastToConstructedType`: `expr` cast to the type of a value of `ty`, which SQL spells with constructors.
fn cast_to_constructed_type(ty: &LogicalType, expr: Expr) -> Res<Expr> {
    let witness = from_value(&Value::null(ty.clone()))?.0;
    Ok(system_function("cast_to_type", vec![expr, witness]))
}

/// `NestedValueExpression`: a value of `ty` built of the constructors of its nested types, whose arguments carry
/// the types inside it; `None` is a value of the type that is only there for its type (a type witness), and a NULL
/// or an empty list takes its type from a witness in a `CASE` branch that never runs.
fn nested_value(ty: &LogicalType, value: Option<&Value>) -> Res<Expr> {
    use LogicalTypeId as T;
    if ty.id() != T::Tuple && representable(ty) && !has_nested_collation(ty) {
        let value = match value {
            Some(value) if value.logical_type() == ty => value.clone(),
            Some(value) => value.reinterpret(ty).unwrap_or_else(|_| value.clone()),
            None => Value::null(ty.clone()),
        };
        return Ok(from_value(&value)?.0);
    }
    let empty_list = value.is_some_and(|v| {
        !v.is_null() && ty.id() == T::List && matches!(v.data(), ValueData::List(items) if items.is_empty())
    });
    if let Some(value) = value
        && (value.is_null() || empty_list)
    {
        let witness = nested_value(ty, None)?;
        let otherwise = if empty_list {
            system_function("list_value", Vec::new())
        } else {
            Expr::constant(Literal::null())
        };
        return Ok(ExprKind::Case {
            checks: vec![(Expr::constant(Literal::boolean(false)), witness)],
            else_expr: Box::new(otherwise),
            simple: Default::default(),
        }
        .into());
    }
    let with_alias = |expr: Expr| {
        if ty.alias().is_some() {
            cast(ty, expr, false)
        } else {
            expr
        }
    };
    let children = |value: Option<&Value>| -> Option<Vec<Value>> {
        match value.map(Value::data) {
            Some(ValueData::List(items)) | Some(ValueData::Struct(items)) => Some(items.clone()),
            _ => None,
        }
    };
    match ty.id() {
        T::Map => {
            let (key_type, value_type) = match ty.struct_children() {
                [(_, key), (_, value)] => (key.clone(), value.clone()),
                _ => match ty.child_type().map(|entry| entry.struct_children().to_vec()) {
                    Some(pair) if pair.len() == 2 => (pair[0].1.clone(), pair[1].1.clone()),
                    _ => return Err("The nested value type has no SQL constructor".into()),
                },
            };
            let (mut keys, mut values) = (Vec::new(), Vec::new());
            for entry in children(value).unwrap_or_default() {
                let ValueData::Struct(pair) = entry.data() else {
                    return Err("A MAP entry that is not a pair".into());
                };
                keys.push(pair[0].clone());
                values.push(pair[1].clone());
            }
            let keys = Value::list(key_type, keys).map_err(|e| e.to_string())?;
            let values = Value::list(value_type, values).map_err(|e| e.to_string())?;
            Ok(with_alias(system_function(
                "map",
                vec![from_value(&keys)?.0, from_value(&values)?.0],
            )))
        }
        // a UNION of one member: that member, by its name
        T::Union if ty.struct_children().len() == 2 => {
            let (name, member_type) = &ty.struct_children()[1];
            let member = children(value).and_then(|fields| fields.get(1).cloned());
            let child = nested_value(member_type, member.as_ref())?;
            let mut function = FunctionExpr::new("union_value", Vec::new());
            function.name.qualification = vec!["system".into(), "main".into()];
            function.args = vec![FunctionArgument {
                name: name.clone(),
                expr: child.with_alias(name.clone()),
            }];
            Ok(with_alias(function.into()))
        }
        T::Struct | T::Tuple => {
            let unnamed = ty.id() == T::Tuple;
            let items = children(value);
            let mut args = Vec::new();
            for (at, (name, child_type)) in ty.struct_children().iter().enumerate() {
                let child = nested_value(child_type, items.as_ref().and_then(|items| items.get(at)))?;
                args.push(if unnamed {
                    FunctionArgument::positional(child)
                } else {
                    FunctionArgument {
                        name: name.clone(),
                        expr: child.with_alias(name.clone()),
                    }
                });
            }
            let mut function = FunctionExpr::new(if unnamed { "row" } else { "struct_pack" }, Vec::new());
            function.name.qualification = vec!["system".into(), "main".into()];
            function.args = args;
            Ok(with_alias(function.into()))
        }
        T::List | T::Array => {
            let child_type = ty.child_type().ok_or("The nested value type has no SQL constructor")?;
            let items: Vec<Option<Value>> = match children(value) {
                Some(items) => items.into_iter().map(Some).collect(),
                None if ty.id() == T::Array => vec![None; ty.array_size().unwrap_or(0) as usize],
                None => vec![None],
            };
            let args = items
                .iter()
                .map(|item| nested_value(child_type, item.as_ref()))
                .collect::<Res<Vec<_>>>()?;
            let name = if ty.id() == T::Array {
                "array_value"
            } else {
                "list_value"
            };
            Ok(with_alias(system_function(name, args)))
        }
        _ => Err("The nested value type has no SQL constructor".into()),
    }
}

fn from_value(value: &Value) -> Res<(Expr, bool)> {
    use LogicalTypeId as T;
    let ty = value.logical_type();
    if !representable(ty) {
        return Err("The nested value type has no SQL constructor".into());
    }
    if let (T::Variant, ValueData::Bytes(bytes)) = (ty.id(), value.data()) {
        let node = pintaildb_common::variant::VariantNode::decode(bytes).map_err(|e| e.to_string())?;
        if unsupported_variant_keys(&node) {
            return Err("VARIANT object keys cannot be represented by a struct literal".into());
        }
    }
    if ty.is_aggregate_state() {
        let storage = value
            .reinterpret(&ty.state_layout())
            .map_err(|_| "Aggregate state SQL parameters are not representable")?;
        return Ok((state_to_sql(ty, from_value(&storage)?.0)?, true));
    }
    if ty.id() == T::Varchar && ty.collation().is_some_and(|c| !c.is_empty()) {
        let plain = value.reinterpret(&LogicalType::VARCHAR).map_err(|e| e.to_string())?;
        let (expr, _) = from_value(&plain)?;
        let expr = cast(&LogicalType::VARCHAR, expr, false);
        return Ok((collate(ty, expr), true));
    }
    // `RequiresTypeWitness`: a cast cannot keep a collation inside the type, so the value is built of constructors
    if has_nested_collation(ty) {
        return Ok((nested_value(ty, Some(value))?, true));
    }
    if let ValueData::Bytes(bytes) = value.data()
        && bytes.len() > MAX_VALUE_BYTES
    {
        return Err("The value is too large to spell".into());
    }
    if value.is_null() && !(ty.id() == T::Geometry && ty.crs().is_some()) {
        if ty.id() == T::SqlNull {
            return Ok((Expr::constant(Literal::null()), true));
        }
        return Ok((cast(ty, Expr::constant(Literal::null()), false), true));
    }
    let number = |text: String| Expr::constant(Literal::number(text));
    match (ty.id(), value.data()) {
        (T::Boolean, ValueData::Bool(b)) => Ok((Expr::constant(Literal::boolean(*b)), false)),
        (T::Varchar, ValueData::Bytes(bytes)) => {
            let text = String::from_utf8(bytes.clone()).map_err(|e| e.to_string())?;
            Ok((Expr::constant(Literal::string(text)), false))
        }
        (T::Float | T::Double, data) => {
            let d = match data {
                ValueData::Float(f) => *f as f64,
                ValueData::Double(d) => *d,
                _ => return string_cast(value),
            };
            if d.is_nan() || (d == 0.0 && d.is_sign_negative()) {
                return string_cast(value);
            }
            if d.is_infinite() {
                return Ok((number(if d < 0.0 { "-1e1000" } else { "1e1000" }.into()), false));
            }
            Ok((number(value.try_to_string().map_err(|e| e.to_string())?), false))
        }
        (
            T::TinyInt
            | T::SmallInt
            | T::Integer
            | T::BigInt
            | T::HugeInt
            | T::UTinyInt
            | T::USmallInt
            | T::UInteger
            | T::UBigInt
            | T::UHugeInt
            | T::Decimal,
            _,
        ) => {
            let text = value.try_to_string().map_err(|e| e.to_string())?;
            Ok((number(text), false))
        }
        (T::Struct, ValueData::Struct(children)) => {
            let names = ty.struct_children();
            let unnamed = names.iter().all(|(n, _)| n.is_empty());
            let mut args = Vec::new();
            for ((name, _), child) in names.iter().zip(children) {
                let (expr, _) = from_value(child)?;
                if unnamed {
                    args.push(FunctionArgument::positional(expr));
                } else {
                    args.push(FunctionArgument {
                        name: name.clone(),
                        expr: expr.with_alias(name.clone()),
                    });
                }
            }
            let mut function = FunctionExpr::new(if unnamed { "row" } else { "struct_pack" }, Vec::new());
            function.name.qualification = vec!["system".into(), "main".into()];
            function.args = args;
            Ok((function.into(), false))
        }
        (T::List | T::Array, ValueData::List(children)) => {
            let items = children
                .iter()
                .map(|c| from_value(c).map(|(e, _)| e))
                .collect::<Res<Vec<_>>>()?;
            let name = if ty.id() == T::Array && !items.is_empty() {
                "array_value"
            } else {
                "list_value"
            };
            Ok((cast(ty, system_function(name, items), false), true))
        }
        (T::Map, ValueData::List(entries)) => {
            let mut keys = Vec::new();
            let mut values = Vec::new();
            for entry in entries {
                let ValueData::Struct(pair) = entry.data() else {
                    return Err("A MAP entry that is not a pair".into());
                };
                keys.push(from_value(&pair[0])?.0);
                values.push(from_value(&pair[1])?.0);
            }
            let map = system_function(
                "map",
                vec![
                    system_function("list_value", keys),
                    system_function("list_value", values),
                ],
            );
            Ok((cast(ty, map, false), true))
        }
        // `GeometryExpression`: the geometry of no CRS with `st_setcrs`, whose result has the CRS
        (T::Geometry, _) if let Some(crs) = ty.crs() => {
            let plain = LogicalType::geometry(None);
            let base = if value.is_null() {
                cast(
                    &plain,
                    Expr::constant(Literal::string("GEOMETRYCOLLECTION EMPTY".to_string())),
                    false,
                )
            } else {
                string_cast(&value.reinterpret(&plain).map_err(|e| e.to_string())?)?.0
            };
            let result = system_function(
                "st_setcrs",
                vec![base, Expr::constant(Literal::string(crs.definition.clone()))],
            );
            if value.is_null() {
                return Ok((
                    ExprKind::Case {
                        checks: vec![(Expr::constant(Literal::boolean(false)), result)],
                        else_expr: Box::new(Expr::constant(Literal::null())),
                        simple: Default::default(),
                    }
                    .into(),
                    true,
                ));
            }
            Ok((result, true))
        }
        (T::Enum, _) if ty.enum_values().is_empty() => Err("The nested value type has no SQL constructor".into()),
        (T::Enum, _) if ty.alias().is_none() && ty.enum_values().len() > MAX_ENUM_VALUES => {
            Err("The ENUM type is too large to spell".into())
        }
        (T::Type | T::Table | T::Pointer | T::Lambda | T::Validity | T::LegacyAggregateState, _) => {
            Err("The value type has no SQL constructor".into())
        }
        // `ConstantExpression::FromValue`: the member its tag selects, by name, as a value of the type
        (T::Union, ValueData::Struct(fields)) => {
            let tag = fields
                .first()
                .and_then(|t| t.as_i128())
                .and_then(|t| usize::try_from(t).ok())
                .ok_or("A UNION value without a tag has no SQL constructor")?;
            let (Some((name, _)), Some(member)) = (ty.struct_children().get(tag + 1), fields.get(tag + 1)) else {
                return Err("A UNION value without its member has no SQL constructor".into());
            };
            let (expr, _) = from_value(member)?;
            let mut function = FunctionExpr::new("union_value", Vec::new());
            function.name.qualification = vec!["system".into(), "main".into()];
            function.args = vec![FunctionArgument {
                name: name.clone(),
                expr: expr.with_alias(name.clone()),
            }];
            Ok((cast(ty, function.into(), false), true))
        }
        (T::Union, _) => Err("A UNION value has no SQL constructor".into()),
        _ => string_cast(value),
    }
}
