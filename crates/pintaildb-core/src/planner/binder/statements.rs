// Ported from cpp-baseline/src/planner/binder/query_node/{bind_select_node,plan_select_node}.cpp,
// cpp-baseline/src/planner/binder/tableref/{bind_basetableref,bind_expressionlistref,
// bind_emptytableref}.cpp, cpp-baseline/src/planner/binder/statement/{bind_select,bind_insert,
// bind_create_table}.cpp and cpp-baseline/src/planner/bind_context.cpp (alias and star expansion)
// @ rust-port-baseline
//
//! Binding SELECT (one table or VALUES, WHERE, a select list, ORDER BY, LIMIT/OFFSET and
//! DISTINCT), INSERT and CREATE TABLE.

use super::expression::{checked_cast, without_aliases};
use super::generated::{physical_constraints, table_binding};
use super::window::WindowBindState;
use super::{
    AggregateBindState, BindContext, Binder, Binding, BoundStatement, ColumnMode, StatementReturnType, WorkingTable,
    binder_error,
};
use crate::catalog::{
    ColumnDefinition, DEFAULT_CATALOG, OnCreateConflict, SchemaCatalogEntry, TEMP_SCHEMA, TableCatalogEntry,
    TableOrView, ViewCatalogEntry,
};
use crate::execution::expression_executor::evaluate_scalar;
use crate::function::binder::expression_return_type;
use crate::function::combine_types::{force_max_logical_type, normalize_type, try_max_logical_type};
use crate::function::generic::is_unnest_call;
use crate::optimizer::optimize;
use crate::planner::column_binding_resolver::resolve_column_bindings;
use crate::planner::expression::{BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{
    BoundOrderByNode, COLUMN_IDENTIFIER_ROW_ID, CteKey, LogicalOperator, LogicalOperatorKind,
};
use crate::stack;
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::sort_key::OrderModifiers;
use pintaildb_common::string_util::{candidates_message, similarity_rating, top_n_strings};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_parser::ast::UpdateStatement;
use pintaildb_parser::ast::{
    CreateTableInfo, CteMap, DeleteStatement, Expr, ExprKind, InsertStatement, InsertValues, LiteralKind,
    OnCreateConflict as AstConflict, OrderByNode, QualifiedName, QueryNode, QueryNodeKind, RecursiveCteNode,
    ResultModifier, SelectNode, SelectStatement, SetOpType, SetOperationNode, TableRef, TableRefKind,
    sql_quoted_identifier, values_list,
};
use pintaildb_parser::transformer::visit_expr_mut;
use pintaildb_parser::{ast, parse_ast};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn excluded_in_returning() -> Error {
    Error::new(
        ErrorKind::NotImplemented,
        "'excluded' qualified columns are not supported in the RETURNING clause yet",
    )
}

pub(super) fn not_implemented(what: &str) -> Error {
    crate::unported(what)
}

/// `ParsedExpression::GetName`: the alias, a column's own name, or the expression's SQL.
pub(super) fn expression_name(expr: &Expr) -> String {
    if !expr.alias.is_empty() {
        return expr.alias.clone();
    }
    match &expr.kind {
        ExprKind::ColumnRef(names) => names.last().cloned().unwrap_or_default(),
        _ => expr.to_string(),
    }
}

/// What binding the select list needs to know about it (`SelectBindState`).
#[derive(Default)]
struct SelectBindState {
    /// alias -> select list index
    alias_map: Vec<(String, usize)>,
    /// (qualified, alias-free) select list entry -> index; the last one wins
    projection_map: Vec<(Expr, usize)>,
    /// the select list as written (qualified)
    original_expressions: Vec<Expr>,
    /// the alias of an UNNEST of a struct -> its first field
    unnest_aliases: Vec<(String, usize)>,
}

impl SelectBindState {
    /// The select list index of a position (from 1) in ORDER BY or DISTINCT ON, which are those of the columns of the
    /// result: the entries that other ORDER BY expressions add behind them have none.
    fn select_position(&self, position: usize) -> Result<usize> {
        let columns = self.original_expressions.len();
        if position == 0 || position > columns {
            return Err(binder_error(format!(
                "ORDER term out of range - should be between 1 and {columns}"
            )));
        }
        Ok(position - 1)
    }
}

/// `GroupBinder::ReplaceSelectRef`: a group naming a select list entry (by alias or position)
/// takes that entry's expression, and the entry becomes a reference to the group. Gives the earlier group that
/// already took the same entry, if any.
fn replace_select_ref(
    group: &mut Expr,
    group_index: usize,
    select_list: &mut [Expr],
    state: &SelectBindState,
    aggregates: &mut AggregateBindState,
    used_select_entries: &mut Vec<(usize, usize)>,
) -> Result<Option<usize>> {
    let select_index = match &group.kind {
        ExprKind::ColumnRef(names) if names.len() == 1 || (names.len() == 2 && names[0] == "alias") => {
            let name = names.last().expect("checked above");
            let Some((alias, index)) = state.alias_map.iter().find(|(a, _)| a.eq_ignore_ascii_case(name)) else {
                return Ok(None);
            };
            aggregates.group_alias_map.push((alias.clone(), group_index));
            *index
        }
        ExprKind::Constant(literal) if literal.kind == LiteralKind::Integer => {
            let Ok(position) = literal.text.replace('_', "").parse::<i64>() else {
                return Ok(None);
            };
            (position - 1) as usize
        }
        ExprKind::Parameter(_) => {
            return Err(Error::new(
                ErrorKind::ParameterNotAllowed,
                "Parameter not supported in GROUP BY clause",
            ));
        }
        _ => return Ok(None),
    };
    if let Some((_, earlier)) = used_select_entries.iter().find(|(entry, _)| *entry == select_index) {
        return Ok(Some(*earlier));
    }
    if select_index >= select_list.len() {
        return Err(binder_error(format!(
            "GROUP BY term out of range - should be between 1 and {}",
            select_list.len()
        )));
    }
    // the entry becomes a reference to the group, named after its position. It is found by its place in the select
    // list, never by that name, which an alias or a column can have too
    *group = std::mem::replace(
        &mut select_list[select_index],
        ExprKind::ColumnRef(vec![select_index.to_string()]).into(),
    );
    used_select_entries.push((select_index, group_index));
    Ok(None)
}

/// Where the entries of the select lists of a query are among the columns of its result: a star, or an UNNEST of a struct,
/// is more than one column.
#[derive(Debug, Default)]
pub(super) enum EntryColumns {
    #[default]
    Unknown,
    /// the first column of each entry
    Select(Vec<usize>),
    /// those of the children of a set operation, as columns of its result
    SetOperation(Vec<EntryColumns>),
}

impl EntryColumns {
    fn renumber(&mut self, column: &dyn Fn(usize) -> Option<usize>) {
        match self {
            EntryColumns::Unknown => {}
            EntryColumns::Select(columns) => columns
                .iter_mut()
                .for_each(|at| *at = column(*at).unwrap_or(usize::MAX)),
            EntryColumns::SetOperation(children) => children.iter_mut().for_each(|child| child.renumber(column)),
        }
    }
}

/// `OrderBinder` over the binders of the leaves: the columns of the result that are `expr` in the select list of one.
fn selected_columns(expr: &Expr, node: &QueryNode, entries: &EntryColumns, found: &mut Vec<usize>) {
    match (&node.kind, entries) {
        (QueryNodeKind::SetOperation(operation), EntryColumns::SetOperation(children)) => {
            for (child, entries) in operation.children.iter().zip(children) {
                selected_columns(expr, child, entries, found);
            }
        }
        (QueryNodeKind::Select(select), EntryColumns::Select(columns)) => {
            let wanted = without_aliases(expr);
            for (entry, &column) in select.select_list.iter().zip(columns) {
                let matches = match (&entry.kind, &wanted.kind) {
                    // `t.x` is the entry `x` too
                    (ExprKind::ColumnRef(entry), ExprKind::ColumnRef(wanted)) if entry.len() == 1 => {
                        entry[0].eq_ignore_ascii_case(wanted.last().expect("a name"))
                    }
                    _ => without_aliases(entry) == wanted,
                };
                if matches && column != usize::MAX && !found.contains(&column) {
                    found.push(column);
                }
            }
        }
        _ => {}
    }
}

/// The column of the result of a set operation that `expr` of its ORDER BY is: the one with that name, or the one that is
/// this expression in a select list.
fn set_operation_column(
    expr: &Expr,
    operation: &SetOperationNode,
    entries: &EntryColumns,
    aliases: &[(String, usize)],
) -> Result<usize> {
    let name = match &expr.kind {
        ExprKind::ColumnRef(names) => names.last().expect("a name").clone(),
        _ => expression_name(expr),
    };
    let by_alias = || {
        aliases
            .iter()
            .find(|(a, _)| a.eq_ignore_ascii_case(&name))
            .map(|(_, i)| *i)
    };
    // `IsPotentialAlias`: only a plain name may name an alias first
    let plain = matches!(&expr.kind, ExprKind::ColumnRef(names) if names.len() == 1);
    // `projection_map`: an expression at different positions is ambiguous
    let mut selected = Vec::new();
    if let EntryColumns::SetOperation(children) = entries {
        for (child, entries) in operation.children.iter().zip(children) {
            selected_columns(expr, child, entries, &mut selected);
        }
    }
    let by_expression = match selected.as_slice() {
        [index] => Some(*index),
        [] => None,
        _ if !plain => return Err(binder_error("Ambiguous reference to column")),
        _ => None,
    };
    let found = if plain {
        by_alias().or(by_expression)
    } else {
        by_expression.or_else(by_alias)
    };
    found.ok_or_else(|| {
        binder_error(format!(
            "Could not ORDER BY column \"{expr}\": add the expression/function to every SELECT, or move the UNION into a \
             FROM clause."
        ))
    })
}

/// `GroupBinder::FindDuplicateGroup`: the last earlier group with the same expression as the group at `index`.
fn find_duplicate_group(
    aggregates: &AggregateBindState,
    used_select_entries: &[(usize, usize)],
    index: usize,
    key: &Expr,
) -> Option<usize> {
    let (_, earlier) = aggregates.group_map.iter().rev().find(|(group, _)| group == key)?;
    // two select list entries are two columns of the result, also when they have the same expression
    let has_entry = |group: usize| used_select_entries.iter().any(|(_, g)| *g == group);
    (!has_entry(index) || !has_entry(*earlier)).then_some(*earlier)
}

/// `GroupBinder::FoldDuplicateGroup`: what referred to the group at `index`, which goes, refers to `earlier`.
fn fold_duplicate_group(
    groups: &mut pintaildb_parser::ast::GroupByNode,
    aggregates: &mut AggregateBindState,
    used_select_entries: &mut [(usize, usize)],
    index: usize,
    earlier: usize,
) {
    groups.group_expressions.remove(index);
    for set in &mut groups.grouping_sets {
        *set = set
            .iter()
            .map(|&group| match group.cmp(&index) {
                std::cmp::Ordering::Less => group,
                std::cmp::Ordering::Equal => earlier,
                std::cmp::Ordering::Greater => group - 1,
            })
            .collect();
    }
    for (_, group) in &mut aggregates.group_alias_map {
        if *group == index {
            *group = earlier;
        }
    }
    for (_, group) in used_select_entries {
        if *group == index {
            *group = earlier;
        }
    }
}

/// `Binder::BuildUnionByNameInfo`: the names and types of the result, and for each child the
/// child's column that makes each result column.
#[allow(clippy::type_complexity)]
fn union_by_name_columns(
    children: &[BoundStatement],
) -> Result<(Vec<String>, Vec<LogicalType>, Vec<Vec<Option<usize>>>)> {
    let mut names: Vec<String> = Vec::new();
    for child in children {
        for (i, name) in child.names.iter().enumerate() {
            if child.names[..i].iter().any(|n| n.eq_ignore_ascii_case(name)) {
                return Err(binder_error(format!(
                    "UNION (ALL) BY NAME operation doesn't support duplicate names in the SELECT list - the name \
                     \"{name}\" occurs multiple times"
                )));
            }
            if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                names.push(name.clone());
            }
        }
    }
    let position =
        |child: &BoundStatement, name: &String| child.names.iter().position(|n| n.eq_ignore_ascii_case(name));
    let mut types = Vec::with_capacity(names.len());
    for name in &names {
        let mut ty: Option<LogicalType> = None;
        for child in children {
            if let Some(i) = position(child, name) {
                ty = Some(match ty {
                    Some(ty) => set_operation_type(&ty, &child.types[i])?,
                    None => child.types[i].clone(),
                });
            }
        }
        types.push(ty.expect("a name comes from a child"));
    }
    let sources = children
        .iter()
        .map(|child| names.iter().map(|name| position(child, name)).collect())
        .collect();
    Ok((names, types, sources))
}

/// A result modifier with its targets resolved to select list indexes.
enum PreparedModifier {
    Distinct,
    /// `DISTINCT ON`: the indexes of its targets
    DistinctOn(Vec<usize>),
    /// `LIMIT x%`
    LimitPercent {
        percent: f64,
        offset: u64,
    },
    /// with the collation a position of a set operation is sorted by
    Order(Vec<(OrderModifiers, usize, Option<String>)>),
    OrderAll(OrderModifiers),
    Limit {
        limit: Option<u64>,
        offset: u64,
        failure: Option<Box<crate::planner::logical::LimitFailure>>,
    },
}

/// `GenerateRangeParameters`: the first value, the number of values and the increment.
pub(crate) fn range_parameters(values: &[i128], generate_series: bool) -> Result<(i128, u64, i128)> {
    let (start, mut end) = match values {
        [end] => (0, *end),
        [start, end, ..] => (*start, *end),
        [] => unreachable!("checked by the caller"),
    };
    let increment = values.get(2).copied().unwrap_or(1);
    if increment == 0 {
        return Err(binder_error("interval cannot be 0!"));
    }
    if (start > end && increment > 0) || (start < end && increment < 0) {
        return Ok((start, 0, increment));
    }
    if generate_series {
        // generate_series has inclusive bounds on the RHS
        end += if increment < 0 { -1 } else { 1 };
    }
    let difference = end - start;
    let mut count = difference / increment;
    if difference % increment != 0 {
        count += 1;
    }
    Ok((start, u64::try_from(count).unwrap_or(u64::MAX), increment))
}

/// `BindContext::AliasColumnNames`: column aliases first, and duplicate names made unique.
pub(super) fn alias_column_names(table: &str, names: &[String], aliases: &[String]) -> Result<Vec<String>> {
    if aliases.len() > names.len() {
        return Err(binder_error(format!(
            "table {} has {} columns available but {} columns specified",
            sql_quoted_identifier(table),
            names.len(),
            aliases.len()
        )));
    }
    let mut result: Vec<String> = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let base = aliases.get(i).unwrap_or(name);
        let mut candidate = base.clone();
        let mut index = 1;
        while result.iter().any(|n| n.eq_ignore_ascii_case(&candidate)) {
            candidate = format!("{base}_{index}");
            index += 1;
        }
        result.push(candidate);
    }
    Ok(result)
}

/// The schema of a qualified table name, checking that its catalog is ours.
/// The schema a name is qualified with (`Binder::BindTableName`): the key of a nested one when
/// the qualification is a path of schemas. A leading component that is the catalog goes.
pub fn schema_of(name: &QualifiedName) -> Result<Option<String>> {
    match name.qualification.as_slice() {
        [] => Ok(None),
        [schema] => Ok(Some(schema.clone())),
        [catalog, _] if catalog.eq_ignore_ascii_case(TEMP_SCHEMA) => Ok(Some(TEMP_SCHEMA.to_string())),
        [catalog, schema] if catalog.eq_ignore_ascii_case(DEFAULT_CATALOG) => Ok(Some(schema.clone())),
        [catalog, path @ ..] if catalog.eq_ignore_ascii_case(DEFAULT_CATALOG) => Ok(Some(schema_path(path))),
        path => Ok(Some(schema_path(path))),
    }
}

/// A path of schemas as the catalog looks it up, which ignores case, with the names as they were written, so an
/// error about a missing schema names it the way the statement did.
fn schema_path(path: &[String]) -> String {
    path.join(&crate::catalog::SCHEMA_PATH_SEPARATOR.to_string())
}

/// The alias of a COLLATE that an ORDER BY position applies to its select list entry.
pub(super) const ORDER_POSITION_COLLATE: &str = "\u{1}order position";

/// Refuses a CTE that writes or copies. The client runs those of a top-level statement before it (`dml_cte`), so one
/// that comes here is somewhere it would not run.
fn check_cte_reads(cte: &ast::CteInfo) -> Result<()> {
    match &cte.query.kind {
        QueryNodeKind::Select(_) | QueryNodeKind::SetOperation(_) | QueryNodeKind::RecursiveCte(_) => Ok(()),
        QueryNodeKind::Copy(_) => Err(binder_error(
            "WITH clause containing a COPY statement must be at the top level",
        )),
        _ => Err(binder_error(
            "WITH clause containing a data-modifying statement must be at the top level",
        )),
    }
}

/// If a table of this name is a file that `read_csv`, `read_json` or `read_parquet` reads.
fn names_a_file_to_read(name: &str) -> bool {
    let lower = name.to_lowercase();
    let lower = lower.trim_end_matches(".gz").trim_end_matches(".zst");
    [
        ".csv",
        ".tsv",
        ".json",
        ".jsonl",
        ".ndjson",
        ".parquet",
        ".geojson",
        ".geojsonl",
    ]
    .iter()
    .any(|end| lower.ends_with(end))
}

impl Binder<'_> {
    /// `schema_of` in this binder's catalog, which a qualification can name by its own name, as
    /// the body of a view of an attached database does.
    pub(super) fn schema_of(&self, name: &QualifiedName) -> Result<Option<String>> {
        let database = self.database().unwrap_or(&self.catalog.name);
        if name.qualification.len() >= 2
            && name.qualification[0].eq_ignore_ascii_case(database)
            && !name.qualification[0].eq_ignore_ascii_case(DEFAULT_CATALOG)
        {
            let mut rest = name.clone();
            rest.qualification[0] = DEFAULT_CATALOG.to_string();
            return schema_of(&rest);
        }
        // `db.t`: the database's default schema, unless it has a schema of that name
        if let [first] = name.qualification.as_slice()
            && first.eq_ignore_ascii_case(database)
            && self.session.is_some()
            && self.catalog.get_schema(first).is_none()
        {
            return Ok(None);
        }
        schema_of(name)
    }

    /// The table or view `name` in `schema` of the connection's default database, when this binder binds in another one
    /// and `name` does not say which. A name written with a database is looked up in that one and nowhere else. The
    /// target of a statement (`is_target`) was written with this database, and lost it when the statement was sent here.
    fn default_database_entry(
        &self,
        schema: Option<&str>,
        name: &QualifiedName,
        is_target: bool,
    ) -> Option<(TableOrView, Arc<crate::catalog::Catalog>, String)> {
        let session = self.session.as_ref()?;
        let schema = schema?;
        let names_this_database = matches!(name.qualification.as_slice(), [first, _, ..]
            if self.database().is_some_and(|own| own.eq_ignore_ascii_case(first)));
        if is_target || names_this_database {
            return None;
        }
        if self.database()?.eq_ignore_ascii_case(&session.default_database) {
            return None;
        }
        let catalog = (session.attached_catalog)(&session.default_database)?;
        let entry = catalog.get_entry(Some(schema), None, &name.name).ok()?;
        Some((entry, catalog, session.default_database.clone()))
    }

    /// The catalog of an attached database other than this binder's that `name` is qualified by, the schema in it
    /// and the name of that database. The first part of `a.b` is a schema if one on the
    /// search path has that name, as in C++.
    pub(super) fn other_database_of(
        &self,
        name: &QualifiedName,
    ) -> Option<(Arc<crate::catalog::Catalog>, String, String)> {
        let first = name.qualification.first()?;
        let session = self.session.as_ref()?;
        if let Some(database) = self.definition_database_of(name) {
            if self.database().is_some_and(|own| own.eq_ignore_ascii_case(database)) {
                return None;
            }
            return Some((
                (session.attached_catalog)(database)?,
                first.clone(),
                database.to_string(),
            ));
        }
        if self
            .database()
            .is_some_and(|database| first.eq_ignore_ascii_case(database))
            || first.is_empty()
            || first.eq_ignore_ascii_case(TEMP_SCHEMA)
            || first.eq_ignore_ascii_case("system")
        {
            return None;
        }
        let attached = (session.attached_catalog)(first);
        if name.qualification.len() == 1 || attached.is_none() {
            let schema = crate::catalog::schema_key(&name.qualification);
            match self.database_of_schema(&schema, attached.is_some()) {
                Some((Some(catalog), database)) => return Some((catalog, schema, database)),
                Some((None, _)) => return None,
                None => {}
            }
        }
        // (a statement sent here from another database does not mean a schema of this one)
        let own_schemas_first = self.search_schema.is_some() || !self.is_routed();
        if own_schemas_first && name.qualification.len() == 1 && self.catalog.get_schema(first).is_some() {
            return None;
        }
        let catalog = attached?;
        if std::ptr::eq(Arc::as_ptr(&catalog), self.catalog) {
            return None;
        }
        let schema = match &name.qualification[1..] {
            [] => Self::default_schema_of(session, first),
            [schema] => schema.clone(),
            path => crate::catalog::schema_key(path),
        };
        Some((catalog, schema, first.clone()))
    }

    /// `Binder::Bind(SelectStatement)`.
    pub(super) fn bind_select_statement(&mut self, select: &SelectStatement) -> Result<BoundStatement> {
        self.bind_query_node(&select.node)
    }

    /// `Binder::BindNode(QueryNode)`: the CTEs of a query are visible for what the query binds.
    /// A CTE of a SELECT or set operation is planned once, as a `MaterializedCte` around the query
    /// (`FinishCTE`), whatever its materialization hint; one that reads the queries around it is
    /// bound again at each reference.
    pub(super) fn bind_query_node(&mut self, node: &QueryNode) -> Result<BoundStatement> {
        self.nested_query(|binder| {
            binder.bind_query_node_with(node, |binder| match &node.kind {
                QueryNodeKind::Select(select) => binder.bind_select_node(select, &node.modifiers),
                QueryNodeKind::SetOperation(operation) => binder.bind_set_operation(operation, &node.modifiers),
                _ => Err(not_implemented("this kind of query")),
            })
        })
    }

    /// [`Self::bind_query_node`], with `body` binding what the CTEs of `node` are visible to.
    fn bind_query_node_with(
        &mut self,
        node: &QueryNode,
        body: impl FnOnce(&mut Self) -> Result<BoundStatement>,
    ) -> Result<BoundStatement> {
        let scope = self.ctes.len();
        for (name, cte) in &node.cte_map.0 {
            check_cte_reads(cte)?;
            // `PrepareCTE`: a CTE runs once, and `CTEInlining` puts its query back where that is
            // better, unless it says MATERIALIZED. A NOT MATERIALIZED one is planned the same way, and
            // `CTEInlining` inlines it wherever it can (and not at all when it is disabled).
            // A recursive one is inlined unless it says MATERIALIZED or inlining is off, and then it runs to the end
            // however little is read
            let materialized = (matches!(
                cte.query.kind,
                QueryNodeKind::Select(_) | QueryNodeKind::SetOperation(_)
            ) || matches!(cte.query.kind, QueryNodeKind::RecursiveCte(_))
                && (cte.materialized == ast::CteMaterialize::Always || !self.options.optimizer.cte_inlining))
                .then(|| {
                    Arc::new(Mutex::new(super::MaterializedCteState {
                        cte_index: self.generate_table_index(),
                        data: Arc::new(Mutex::new(ColumnDataCollection::new(Vec::new()))),
                        bound: None,
                        inline: false,
                        always: cte.materialized == ast::CteMaterialize::Always,
                        never: cte.materialized == ast::CteMaterialize::Never,
                    }))
                });
            self.ctes.push((
                name.clone(),
                Arc::new(cte.clone()),
                self.outer_contexts.len(),
                materialized,
            ));
        }
        let result = body(self);
        let pushed = self.ctes.split_off(scope);
        let mut result = result?;
        // `FinishCTE`: a materialized CTE that was referenced runs before the query, the first one
        // outermost
        for (name, _, _, state) in pushed.into_iter().rev() {
            let Some(state) = state else {
                continue;
            };
            let mut state = state.lock();
            if state.inline {
                continue;
            }
            let Some((plan, ..)) = state.bound.take() else {
                continue;
            };
            let query = std::mem::replace(
                &mut result.plan,
                LogicalOperator::new(LogicalOperatorKind::CrossProduct, Vec::new()),
            );
            result.plan = LogicalOperator::new(
                LogicalOperatorKind::MaterializedCte {
                    name,
                    table_index: state.cte_index,
                    data: state.data.clone(),
                    always: state.always,
                    never: state.never,
                },
                vec![plan, query],
            );
        }
        Ok(result)
    }

    /// A reference to the CTE at `index` of the visible ones (`Binder::Bind(BaseTableRef)`).
    fn bind_cte_reference(&mut self, table_ref: &TableRef, index: usize) -> Result<LogicalOperator> {
        let (name, cte, outer_depth, materialized) = self.ctes[index].clone();
        if cte.aliases.iter().any(String::is_empty) {
            return Err(binder_error("column alias cannot be empty"));
        }
        // C++ flattens subqueries before `CTEInlining`, which then inlines a NOT MATERIALIZED CTE
        // read in one; that pass here does not reach into subqueries, so such a reference binds
        // the definition itself when the pass is on
        let inline_here = materialized.as_ref().is_some_and(|state| state.lock().never)
            && self.options.optimizer.cte_inlining
            && self.outer_contexts.len() > outer_depth;
        if let Some(state) = &materialized
            && !inline_here
            && !state.lock().inline
        {
            let bound_already = state.lock().bound.is_some();
            if !bound_already {
                let before = self.correlated.lock().len();
                let bound = self.bind_cte_definition(&name, &cte, index, outer_depth)?;
                // a CTE defined in a subquery can read the queries around it
                let correlated = self.correlated.lock().len() != before || outer_depth > 0;
                let mut state = state.lock();
                if correlated {
                    state.inline = true;
                    drop(state);
                    return self.finish_cte_reference(table_ref, name, &cte, bound);
                }
                state.data = Arc::new(Mutex::new(ColumnDataCollection::new(bound.types.clone())));
                state.bound = Some((
                    bound.plan,
                    bound.names,
                    bound.types,
                    bound.column_aliases,
                    bound.return_type,
                ));
            }
            let state = state.lock();
            let (_, names, types, column_aliases, return_type) = state.bound.as_ref().expect("bound above");
            let reference = LogicalOperator::new(
                LogicalOperatorKind::CteRef {
                    table_index: self.generate_table_index(),
                    cte_index: state.cte_index,
                    types: types.clone(),
                    names: names.clone(),
                    data: state.data.clone(),
                },
                Vec::new(),
            );
            let bound = BoundStatement {
                plan: reference,
                names: names.clone(),
                types: types.clone(),
                column_aliases: column_aliases.clone(),
                return_type: *return_type,
            };
            drop(state);
            return self.finish_cte_reference(table_ref, name, &cte, bound);
        }
        let bound = self.bind_cte_definition(&name, &cte, index, outer_depth)?;
        self.finish_cte_reference(table_ref, name, &cte, bound)
    }

    /// The query of the CTE at `index`, bound as at its definition.
    fn bind_cte_definition(
        &mut self,
        name: &str,
        cte: &ast::CteInfo,
        index: usize,
        outer_depth: usize,
    ) -> Result<BoundStatement> {
        let name = name.to_string();
        let mut binder = self.child_binder();
        // a CTE sees the ones before it, and not itself
        binder.ctes.truncate(index);
        binder.ctes_being_bound.push(name.clone());
        // a CTE sees what is around its definition, and not what is around a reference to it
        binder.outer_contexts.truncate(outer_depth);
        let bound = match &cte.query.kind {
            // the WITH of the recursive CTE's own query is visible to both its parts
            QueryNodeKind::RecursiveCte(node) => {
                binder.bind_query_node_with(&cte.query, |b| b.bind_recursive_cte(&name, node, &cte.aliases))?
            }
            _ => binder.bind_query_node(&cte.query)?,
        };
        self.next_table_index = binder.next_table_index;
        Ok(bound)
    }

    fn finish_cte_reference(
        &mut self,
        table_ref: &TableRef,
        name: String,
        cte: &ast::CteInfo,
        bound: BoundStatement,
    ) -> Result<LogicalOperator> {
        // the aliases of the reference override the ones of the CTE
        let mut column_aliases = cte.aliases.clone();
        for (i, alias) in table_ref.column_name_alias.iter().enumerate() {
            match column_aliases.get_mut(i) {
                Some(column) => column.clone_from(alias),
                None => column_aliases.push(alias.clone()),
            }
        }
        let alias = if table_ref.alias.is_empty() {
            name
        } else {
            table_ref.alias.clone()
        };
        self.add_query_binding(alias, bound, &column_aliases)
    }

    /// What this binder evaluates while binding runs before any CTE has: its references bind the
    /// CTE's query in place.
    fn inline_ctes(&mut self) {
        for cte in &mut self.ctes {
            cte.3 = None;
        }
    }

    /// `Binder::BindNode(RecursiveCTENode)`: the recursive part sees the CTE as the rows of the
    /// last round, of the types of the anchor.
    fn bind_recursive_cte(
        &mut self,
        name: &str,
        node: &RecursiveCteNode,
        aliases: &[String],
    ) -> Result<BoundStatement> {
        let mut anchor_binder = self.child_binder();
        let anchor = anchor_binder.bind_query_node(&node.left)?;
        self.next_table_index = anchor_binder.next_table_index;
        let types = anchor.types.clone();
        let mut names = anchor.names.clone();
        for (column, alias) in names.iter_mut().zip(aliases) {
            column.clone_from(alias);
        }
        let (key, result_types) = self.bind_cte_key(name, &node.key_targets, &names, &types)?;
        // with USING KEY and UNION, the recursive part reads the finalized rows of the keys that
        // changed, and `recurring.name` reads those of all keys
        let recursive_types = if !key.is_empty() && !node.union_all {
            result_types.clone()
        } else {
            types.clone()
        };
        let working = Arc::new(Mutex::new(ColumnDataCollection::new(recursive_types.clone())));
        let recurring = Arc::new(Mutex::new(ColumnDataCollection::new(result_types.clone())));
        let used = Arc::new(AtomicBool::new(false));
        let mut binder = self.child_binder();
        binder.working_tables.push(WorkingTable {
            name: name.to_string(),
            names: names.clone(),
            types: recursive_types,
            recurring_types: result_types.clone(),
            rows: working.clone(),
            recurring: recurring.clone(),
            used: used.clone(),
            ctes: self.ctes.len(),
        });
        let recursive = binder.bind_query_node(&node.right)?;
        self.next_table_index = binder.next_table_index;
        if recursive.types.len() != types.len() {
            return Err(binder_error(
                "Set operations can only apply to expressions with the same number of result columns",
            ));
        }
        for (from, to) in recursive.types.iter().zip(&types) {
            if !crate::function::aggregates::is_state_cast(from, to) {
                return Err(states_error(from, to));
            }
        }
        let columns = (0..types.len()).map(Some).collect();
        let recursive = self.cast_plan(recursive, &types, columns);
        let mut key = key;
        key.once = !key.is_empty() && !used.load(Ordering::Relaxed);
        let plan = if used.load(Ordering::Relaxed) || !key.is_empty() {
            // `recursive_cte_tables` has the CTE while its recursive part is planned
            let mut options = self.options.optimizer;
            options.range_joins.in_recursive_cte = true;
            let mut recursive = stack::with_levels(self.levels_below(), || optimize(recursive, options));
            let unresolved = Box::new(recursive.clone());
            resolve_column_bindings(&mut recursive)?;
            LogicalOperator::new(
                LogicalOperatorKind::RecursiveCte {
                    name: name.to_string(),
                    table_index: self.generate_table_index(),
                    types: result_types.clone(),
                    union_all: node.union_all,
                    working,
                    recurring,
                    key,
                    recursive: Box::new(recursive),
                    unresolved,
                },
                vec![anchor.plan],
            )
        } else {
            // WITH RECURSIVE that does not recurse is a plain set operation
            let table_index = self.generate_table_index();
            let plan = LogicalOperator::new(
                LogicalOperatorKind::Union {
                    table_index,
                    types: types.clone(),
                },
                vec![anchor.plan, recursive],
            );
            let distinct = if node.union_all {
                Vec::new()
            } else {
                vec![PreparedModifier::Distinct]
            };
            self.apply_modifiers(plan, distinct, table_index, &names, &types, types.len())?
        };
        let column_aliases = names.iter().cloned().zip(0..).collect();
        Ok(BoundStatement {
            plan,
            names,
            types: result_types,
            column_aliases,
            return_type: StatementReturnType::QueryResult,
        })
    }

    /// `Binder::BindNode(RecursiveCTENode)`: the USING KEY clause. The columns it names are the
    /// keys; each other column is given by an aggregate of the rows of its key, the one USING KEY
    /// calls on it or else `last`. Returns the key, and the types of the CTE, which are those of
    /// the aggregates.
    fn bind_cte_key(
        &mut self,
        name: &str,
        targets: &[Expr],
        names: &[String],
        types: &[LogicalType],
    ) -> Result<(CteKey, Vec<LogicalType>)> {
        if targets.is_empty() {
            return Ok((CteKey::default(), types.to_vec()));
        }
        let cant_be_used = |target: &Expr| {
            binder_error(format!(
                "'{target}' can't be used in the USING KEY clause.\nIt has to be either a column name as a key or a \
                 direct call to an aggregate function."
            ))
        };
        let subquery_error = || binder_error("Subqueries are not yet supported for aggregates in USING KEY");
        // the aggregates read the rows of the CTE, and nothing around it
        let mut binder = self.child_binder();
        binder.outer_contexts.clear();
        binder.outer_aliases.clear();
        binder.working_tables.clear();
        binder.correlated = Arc::default();
        let table_index = binder.generate_table_index();
        binder.bind_context.add_binding(Binding {
            name_index: Default::default(),
            alias: name.to_string(),
            schema: None,
            catalog: None,
            table_index,
            names: names.to_vec(),
            types: types.to_vec(),
            row_id: None,
            virtual_columns: Vec::new(),
            generated: Vec::new(),
        });
        let column_of = |bound: &BoundExpr| match &bound.kind {
            BoundExprKind::ColumnRef { binding, .. } if binding.table_index == table_index => {
                Some(binding.column_index)
            }
            _ => None,
        };
        let mut keys: Vec<usize> = Vec::new();
        let mut payload: Vec<(usize, crate::planner::expression::BoundAggregate)> = Vec::new();
        let mut return_types = types.to_vec();
        for target in targets {
            match &target.kind {
                ExprKind::ColumnRef(_) => {
                    if !target.alias.is_empty() {
                        return Err(binder_error(
                            "In USING KEY, only direct calls to an aggregate function can have an alias.",
                        ));
                    }
                    let bound = binder.bind_expression(target)?;
                    let column = column_of(&bound).ok_or_else(|| cant_be_used(target))?;
                    if !keys.contains(&column) {
                        keys.push(column);
                    }
                }
                ExprKind::Function(call) => {
                    if call.filter.is_some() {
                        return Err(binder_error(
                            "FILTER clause is not yet supported for aggregates in USING KEY",
                        ));
                    }
                    if !call.order_by.is_empty() {
                        return Err(binder_error(
                            "ORDER BY clause is not yet supported for aggregates in USING KEY",
                        ));
                    }
                    if call.distinct {
                        return Err(binder_error(
                            "DISTINCT is not yet supported for aggregates in USING KEY",
                        ));
                    }
                    let set = super::expression::qualified_aggregate(&call.name).ok_or_else(|| cant_be_used(target))?;
                    let mut children = Vec::with_capacity(call.args.len());
                    for argument in &call.args {
                        // nothing plans a subquery over the rows of the CTE: one written here is refused
                        // before binding, and one that a macro expands to after it
                        let mut subquery = false;
                        visit_expr_mut(&mut argument.expr.clone(), &mut |e| {
                            subquery |= matches!(e.kind, ExprKind::Subquery { .. });
                        });
                        if subquery {
                            return Err(subquery_error());
                        }
                        let bound = binder.bind_expression(&argument.expr)?;
                        let mut subquery = false;
                        bound.clone().walk_mut(&mut |e| {
                            subquery |= matches!(e.kind, BoundExprKind::Subquery { .. });
                        });
                        if subquery {
                            return Err(subquery_error());
                        }
                        children.push(bound);
                    }
                    // the column the alias names, or else the column of the first argument
                    let column = if !target.alias.is_empty() {
                        names.iter().position(|n| *n == target.alias).ok_or_else(|| {
                            binder_error(format!(
                                "Could not find column with name {} to bind aggregate to.",
                                target.alias
                            ))
                        })?
                    } else {
                        children.first().and_then(column_of).ok_or_else(|| {
                            binder_error("In USING KEY, an aggregate must either have a column reference or an alias.")
                        })?
                    };
                    let aggregate = crate::function::binder::bind_aggregate_function(set, children, None, false)
                        .map_err(|error| {
                            if error.message.starts_with("No function matches") {
                                binder_error(format!("No matching aggregate function\n{}", error.message))
                            } else {
                                error
                            }
                        })?;
                    if payload.iter().any(|(c, _)| *c == column) {
                        return Err(binder_error(format!(
                            "Column {} referenced multiple times in USING KEY clause.\nTry using an alias for one \
                             of the aggregates.",
                            names[column]
                        )));
                    }
                    return_types[column] = aggregate.return_type.clone();
                    payload.push((column, aggregate));
                }
                _ => return Err(cant_be_used(target)),
            }
        }
        self.next_table_index = binder.next_table_index;
        // once all are known: a key may come after the aggregate
        if let Some((column, _)) = payload.iter().find(|(column, _)| keys.contains(column)) {
            return Err(binder_error(format!(
                "Column {} cannot be used as both key and aggregate in USING KEY clause.\nTry using an alias for the \
                 aggregation.",
                names[*column]
            )));
        }
        if keys.is_empty() {
            return Err(binder_error("USING KEY clause requires at least one key column."));
        }
        // every column that is neither a key nor aggregated keeps the value of its last row
        let last = crate::function::BuiltinFunctions::get()
            .aggregate("last")
            .expect("last is an aggregate");
        let mut aggregates = Vec::new();
        for (column, ty) in types.iter().enumerate() {
            if keys.contains(&column) {
                continue;
            }
            let aggregate = match payload.iter().position(|(c, _)| *c == column) {
                Some(at) => payload.swap_remove(at).1,
                None => {
                    let reference = BoundExpr::column_ref(ColumnBinding::new(table_index, column), ty.clone(), "");
                    crate::function::binder::bind_aggregate_function(last, vec![reference], None, false)?
                }
            };
            aggregates.push((column, aggregate));
        }
        // the aggregates read the rows of the CTE by position
        for (_, aggregate) in &mut aggregates {
            for child in &mut aggregate.children {
                child.walk_mut(&mut |e| {
                    if let BoundExprKind::ColumnRef { binding, .. } = &e.kind
                        && binding.table_index == table_index
                    {
                        e.kind = BoundExprKind::Reference(binding.column_index);
                    }
                });
            }
        }
        // `PlanRecursiveCTE`: collated keys group by their collated values, and collated results
        // compare by theirs
        let collation = self.default_collation();
        let collated = |source: BoundExpr, ty: &LogicalType| -> Result<Option<BoundExpr>> {
            let (collated, pushed) = crate::planner::collation::push_collation(
                source,
                ty,
                &collation,
                crate::planner::collation::CollationType::AllCollations,
            )?;
            Ok(pushed.then_some(collated))
        };
        let key_normalizers = keys
            .iter()
            .map(|&c| collated(BoundExpr::new(BoundExprKind::Reference(c), types[c].clone()), &types[c]))
            .collect::<Result<_>>()?;
        let payload_comparisons = aggregates
            .iter()
            .map(|(_, a)| {
                collated(
                    BoundExpr::new(BoundExprKind::Reference(0), a.return_type.clone()),
                    &a.return_type,
                )
            })
            .collect::<Result<_>>()?;
        let key = CteKey {
            keys,
            payload: aggregates,
            internal_types: types.to_vec(),
            key_normalizers,
            payload_comparisons,
            once: false,
        };
        Ok((key, return_types))
    }

    /// `Binder::BindNode(SetOperationNode)`.
    fn bind_set_operation(&mut self, node: &SetOperationNode, modifiers: &[ResultModifier]) -> Result<BoundStatement> {
        // `SetOpNeedsOrderWrap`: an ORDER BY expression over the result's columns that no leaf
        // selects is evaluated over the result: SELECT * FROM (set operation) ORDER BY ...
        fn simple(expr: &Expr) -> bool {
            match &expr.kind {
                ExprKind::ColumnRef(_)
                | ExprKind::Positional(_)
                | ExprKind::Constant(_)
                | ExprKind::Parameter(_)
                | ExprKind::Star(_) => true,
                ExprKind::Collate { child, .. } => simple(child),
                _ => false,
            }
        }
        fn provided(expr: &Expr, node: &QueryNode) -> bool {
            match &node.kind {
                QueryNodeKind::SetOperation(operation) => operation.children.iter().any(|c| provided(expr, c)),
                QueryNodeKind::Select(select) => {
                    let wanted = without_aliases(expr);
                    select.select_list.iter().any(|e| without_aliases(e) == wanted)
                }
                _ => true,
            }
        }
        let needs_wrap = modifiers.iter().any(|modifier| match modifier {
            ResultModifier::Order(orders) => orders
                .iter()
                .any(|order| !simple(&order.expr) && !node.children.iter().any(|child| provided(&order.expr, child))),
            _ => false,
        });
        if needs_wrap {
            let (distinct, outer): (Vec<ResultModifier>, Vec<ResultModifier>) = modifiers
                .iter()
                .cloned()
                .partition(|modifier| matches!(modifier, ResultModifier::Distinct(_)));
            let inner = QueryNode {
                kind: QueryNodeKind::SetOperation(node.clone()),
                modifiers: distinct,
                cte_map: Default::default(),
            };
            // the other expressions are columns of the result, by their position
            let is_column = |expr: &Expr| match &expr.kind {
                ExprKind::ColumnRef(names) => names.len() > 1,
                _ => !simple(expr) && node.children.iter().any(|child| provided(expr, child)),
            };
            let mut outer = outer;
            let mut columns: Vec<&mut Expr> = outer
                .iter_mut()
                .filter_map(|modifier| match modifier {
                    ResultModifier::Order(orders) => Some(orders),
                    _ => None,
                })
                .flatten()
                .map(|order| &mut order.expr)
                .filter(|expr| is_column(expr))
                .collect();
            if !columns.is_empty() {
                let mut binder = self.child_binder();
                binder.ctes = self.ctes.clone();
                let bound = binder.bind_query_node(&inner)?;
                for expr in &mut columns {
                    let index = set_operation_column(expr, node, &binder.entry_columns, &bound.column_aliases)?;
                    **expr = Expr::from(ExprKind::Positional(index as u64 + 1));
                }
            }
            let select = SelectNode {
                select_list: vec![Expr::star()],
                from_table: TableRef::subquery(SelectStatement { node: inner }),
                ..SelectNode::default()
            };
            return self.bind_select_node(&select, &outer);
        }
        let mut children = Vec::with_capacity(node.children.len());
        let mut entry_columns = Vec::with_capacity(node.children.len());
        for child in &node.children {
            let mut binder = self.child_binder();
            binder.ctes = self.ctes.clone();
            let bound = binder.bind_query_node(child)?;
            self.next_table_index = binder.next_table_index;
            children.push(bound);
            entry_columns.push(binder.entry_columns);
        }
        let by_name = node.setop_type == SetOpType::UnionByName;
        let (names, types, sources) = if by_name {
            union_by_name_columns(&children)?
        } else {
            let columns = children[0].types.len();
            if children.iter().any(|c| c.types.len() != columns) {
                return Err(binder_error(
                    "Set operations can only apply to expressions with the same number of result columns",
                ));
            }
            let types = (0..columns)
                .map(|i| {
                    children[1..]
                        .iter()
                        .try_fold(children[0].types[i].clone(), |ty, child| {
                            set_operation_type(&ty, &child.types[i])
                        })
                })
                .collect::<Result<Vec<_>>>()?;
            let sources = children.iter().map(|_| (0..columns).map(Some).collect()).collect();
            (children[0].names.clone(), types, sources)
        };
        if by_name {
            for (columns, child) in entry_columns.iter_mut().zip(&children) {
                columns.renumber(&|column| {
                    let name = child.names.get(column)?;
                    names.iter().position(|n| n.eq_ignore_ascii_case(name))
                });
            }
        }
        self.entry_columns = EntryColumns::SetOperation(entry_columns);
        // an alias of any of the children can name a column in ORDER BY
        let mut aliases: Vec<(String, usize)> = Vec::new();
        for child in &children {
            for (name, i) in &child.column_aliases {
                let index = if by_name {
                    names.iter().position(|n| n == name).unwrap_or(*i)
                } else {
                    *i
                };
                if !aliases.iter().any(|(a, _)| a.eq_ignore_ascii_case(name)) {
                    aliases.push((name.clone(), index));
                }
            }
        }
        let mut plans = Vec::with_capacity(children.len());
        for (child, columns) in children.into_iter().zip(sources) {
            plans.push(self.cast_plan(child, &types, columns));
        }
        let table_index = self.generate_table_index();
        let kind = match node.setop_type {
            SetOpType::Union | SetOpType::UnionByName => LogicalOperatorKind::Union {
                table_index,
                types: types.clone(),
            },
            operation => {
                // `CreateSetOperationJoin`: EXCEPT is an ANTI join and INTERSECT a SEMI join on all
                // columns, by their collations, with NULLs equal
                let mut plans = plans.into_iter();
                let (left, right) = (plans.next().expect("two children"), plans.next().expect("two children"));
                let plan = self.set_operation_join(
                    operation == SetOpType::Except,
                    node.setop_all,
                    &types,
                    left,
                    right,
                    table_index,
                )?;
                return self.finish_set_operation(plan, node, modifiers, &aliases, &types, table_index, names);
            }
        };
        let plan = LogicalOperator::new(kind, plans);
        self.finish_set_operation(plan, node, modifiers, &aliases, &types, table_index, names)
    }

    /// `VisitQueryNode` of a set operation: DISTINCT unless ALL, and the modifiers.
    #[allow(clippy::too_many_arguments)]
    fn finish_set_operation(
        &mut self,
        plan: LogicalOperator,
        node: &SetOperationNode,
        modifiers: &[ResultModifier],
        aliases: &[(String, usize)],
        types: &[LogicalType],
        table_index: usize,
        names: Vec<String>,
    ) -> Result<BoundStatement> {
        let mut prepared = Vec::with_capacity(modifiers.len() + 1);
        if !node.setop_all {
            prepared.push(PreparedModifier::Distinct);
        }
        for modifier in modifiers {
            prepared.push(self.prepare_set_operation_modifier(modifier, aliases, types, node)?);
        }
        let plan = self.apply_modifiers(plan, prepared, table_index, &names, types, types.len())?;
        Ok(BoundStatement {
            plan,
            column_aliases: aliases.to_vec(),
            names,
            types: types.to_vec(),
            return_type: StatementReturnType::QueryResult,
        })
    }

    /// `CreateSetOperationJoin`: the left rows with (EXCEPT: without) an equal right row, as a
    /// projection `table_index` of the left columns; with ALL the n-th copies of a row match.
    fn set_operation_join(
        &mut self,
        except: bool,
        all: bool,
        types: &[LogicalType],
        mut left: LogicalOperator,
        mut right: LogicalOperator,
        table_index: usize,
    ) -> Result<LogicalOperator> {
        let mut compared = types.to_vec();
        if all {
            left = self.add_row_number(types, left)?;
            right = self.add_row_number(types, right)?;
            compared.push(LogicalType::BIGINT);
        }
        let (left_bindings, right_bindings) = (left.column_bindings(), right.column_bindings());
        let collation = self.default_collation();
        let collate = |expr: BoundExpr, ty: &LogicalType| -> Result<BoundExpr> {
            Ok(crate::planner::collation::push_collation(
                expr,
                ty,
                &collation,
                crate::planner::collation::CollationType::AllCollations,
            )?
            .0)
        };
        let mut conditions = Vec::with_capacity(compared.len());
        for (i, ty) in compared.iter().enumerate() {
            conditions.push(crate::planner::logical::JoinCondition {
                bound: None,
                left: collate(BoundExpr::column_ref(left_bindings[i], ty.clone(), ""), ty)?,
                right: collate(BoundExpr::column_ref(right_bindings[i], ty.clone(), ""), ty)?,
                comparison: pintaildb_parser::ast::ComparisonOp::NotDistinctFrom,
                filter: None,
            });
        }
        let join = LogicalOperator::new(
            LogicalOperatorKind::Join {
                join_type: if except {
                    pintaildb_parser::ast::JoinType::Anti
                } else {
                    pintaildb_parser::ast::JoinType::Semi
                },
                conditions,
                predicate: None,
                algorithm: Default::default(),
                error_on_multiple_rows: false,
            },
            vec![left, right],
        );
        let expressions = types
            .iter()
            .enumerate()
            .map(|(i, ty)| BoundExpr::column_ref(left_bindings[i], ty.clone(), ""))
            .collect();
        Ok(LogicalOperator::new(
            LogicalOperatorKind::Projection {
                table_index,
                expressions,
            },
            vec![join],
        ))
    }

    /// `AddRowNumber`: the rows numbered within the groups of rows equal in all columns.
    fn add_row_number(&mut self, types: &[LogicalType], child: LogicalOperator) -> Result<LogicalOperator> {
        use crate::planner::expression::{BoundWindow, WindowFunction};
        use pintaildb_parser::ast::{WindowBoundary, WindowExclude};
        let bindings = child.column_bindings();
        let collation = self.default_collation();
        let mut partitions = Vec::with_capacity(types.len());
        for (i, ty) in types.iter().enumerate() {
            let column = BoundExpr::column_ref(bindings[i], ty.clone(), "");
            partitions.push(
                crate::planner::collation::push_collation(
                    column,
                    ty,
                    &collation,
                    crate::planner::collation::CollationType::AllCollations,
                )?
                .0,
            );
        }
        let window = BoundWindow {
            function: WindowFunction::RowNumber,
            aggregate: None,
            return_type: LogicalType::BIGINT,
            children: Vec::new(),
            filter: None,
            distinct: false,
            ignore_nulls: false,
            partitions,
            orders: Vec::new(),
            arg_orders: Vec::new(),
            start: WindowBoundary::UnboundedPreceding,
            end: WindowBoundary::UnboundedFollowing,
            start_expr: None,
            end_expr: None,
            exclude: WindowExclude::NoOther,
        };
        Ok(LogicalOperator::new(
            LogicalOperatorKind::Window {
                table_index: self.generate_table_index(),
                windows: vec![window],
            },
            vec![child],
        ))
    }

    /// `CastLogicalOperatorToTypes`: a projection of a child of a set operation. `columns[i]` is
    /// the child's column that makes column `i`, or `None` for NULL.
    pub(super) fn cast_plan(
        &mut self,
        child: BoundStatement,
        types: &[LogicalType],
        columns: Vec<Option<usize>>,
    ) -> LogicalOperator {
        let in_order = columns.iter().enumerate().all(|(i, c)| *c == Some(i)) && columns.len() == child.types.len();
        if in_order && child.types == types {
            return child.plan;
        }
        let bindings = child.plan.column_bindings();
        let expressions = columns
            .iter()
            .zip(types)
            .map(|(column, ty)| match column {
                Some(i) => BoundExpr::column_ref(bindings[*i], child.types[*i].clone(), child.names[*i].clone())
                    .cast_to(ty, false),
                None => BoundExpr::constant(Value::null(ty.clone())),
            })
            .collect();
        LogicalOperator::new(
            LogicalOperatorKind::Projection {
                table_index: self.generate_table_index(),
                expressions,
            },
            vec![child.plan],
        )
    }

    /// `Binder::PrepareModifiers` for a set operation, whose ORDER BY can only name its columns.
    fn prepare_set_operation_modifier(
        &mut self,
        modifier: &ResultModifier,
        aliases: &[(String, usize)],
        types: &[LogicalType],
        node: &SetOperationNode,
    ) -> Result<PreparedModifier> {
        let operation = node;
        let ResultModifier::Order(nodes) = modifier else {
            let mut unused = Vec::new();
            return self.prepare_modifier(modifier, &mut unused, &mut SelectBindState::default());
        };
        if matches!(nodes.as_slice(), [node] if matches!(&node.expr.kind, ExprKind::Star(star) if star.expr.is_none()))
        {
            let node = &nodes[0];
            return Ok(PreparedModifier::OrderAll(
                self.options.resolve_order(node.order, node.nulls),
            ));
        }
        let mut orders = Vec::with_capacity(nodes.len());
        for node in nodes {
            // `COLUMNS('regex')`: each column of the set operation whose name matches
            if let ExprKind::Star(star) = &node.expr.kind
                && let Some(pattern) = &star.expr
            {
                let ExprKind::Constant(literal) = &pattern.kind else {
                    return Err(not_implemented(
                        "COLUMNS of a set operation's ORDER BY other than a regex",
                    ));
                };
                let regex =
                    regex::Regex::new(&literal.text).map_err(|e| Error::new(ErrorKind::InvalidInput, e.to_string()))?;
                let mut matched: Vec<usize> = aliases
                    .iter()
                    .filter(|(a, _)| regex.is_match(a))
                    .map(|(_, i)| *i)
                    .collect();
                matched.sort_unstable();
                matched.dedup();
                if matched.is_empty() {
                    return Err(binder_error(format!(
                        "No matching columns found that match regex \"{}\"",
                        literal.text
                    )));
                }
                for index in matched {
                    orders.push((self.options.resolve_order(node.order, node.nulls), index, None));
                }
                continue;
            }
            // `OrderBinder::TryGetProjectionReference`: another constant has no effect
            if let ExprKind::Constant(literal) = &node.expr.kind
                && literal.kind != LiteralKind::Integer
            {
                if self.options.order_by_non_integer_literal {
                    continue;
                }
                return Err(binder_error(
                    "ORDER BY non-integer literal has no effect.\n* SET order_by_non_integer_literal=true to allow \
                     this behavior.",
                ));
            }
            // `BindSelectNode`: a position or the name of a column with a collation
            let (order_expr, collation) = match &node.expr.kind {
                ExprKind::Collate { child, collation }
                    if matches!(&child.kind, ExprKind::Constant(l) if l.kind == LiteralKind::Integer)
                        || matches!(&child.kind, ExprKind::Positional(_))
                        || matches!(&child.kind, ExprKind::ColumnRef(names)
                            if matches!(names.as_slice(), [name] if aliases.iter().any(|(a, _)| a.eq_ignore_ascii_case(name)))) =>
                {
                    (&**child, Some(collation.clone()))
                }
                _ => (&node.expr, None),
            };
            let index = match &order_expr.kind {
                ExprKind::Constant(literal) if literal.kind == LiteralKind::Integer => {
                    let value: i64 = literal.text.replace('_', "").parse().unwrap_or(i64::MAX);
                    if value <= 0 || value as usize > types.len() {
                        return Err(binder_error(format!(
                            "ORDER term out of range - should be between 1 and {}",
                            types.len()
                        )));
                    }
                    value as usize - 1
                }
                ExprKind::Positional(index) => *index as usize - 1,
                _ => set_operation_column(order_expr, operation, &self.entry_columns, aliases)?,
            };
            if collation.is_some() && types.get(index).is_some_and(|t| t.id() != LogicalTypeId::Varchar) {
                return Err(binder_error("COLLATE can only be applied to varchar columns"));
            }
            orders.push((self.options.resolve_order(node.order, node.nulls), index, collation));
        }
        Ok(PreparedModifier::Order(orders))
    }

    /// `VisitQueryNode`: the modifiers in the order they were written, on top of `plan`, whose
    /// columns are numbered by `table_index`.
    fn apply_modifiers(
        &mut self,
        mut plan: LogicalOperator,
        prepared: Vec<PreparedModifier>,
        table_index: usize,
        names: &[String],
        types: &[LogicalType],
        column_count: usize,
    ) -> Result<LogicalOperator> {
        let column = |i: usize| -> Result<BoundExpr> {
            if i >= types.len() {
                return Err(binder_error(format!(
                    "ORDER term out of range - should be between 1 and {}",
                    types.len()
                )));
            }
            let name = names.get(i).cloned().unwrap_or_default();
            Ok(BoundExpr::column_ref(
                ColumnBinding::new(table_index, i),
                types[i].clone(),
                name,
            ))
        };
        // DISTINCT ON comes before the ORDER BY, which it takes over to keep the first row of each group as the ORDER
        // BY sees them (`LogicalDistinct::order_by`)
        let mut prepared = prepared;
        if let Some(distinct) = prepared
            .iter()
            .position(|m| matches!(m, PreparedModifier::DistinctOn(_)))
            && let Some(order) = prepared
                .iter()
                .position(|m| matches!(m, PreparedModifier::Order(_) | PreparedModifier::OrderAll(_)))
            && order < distinct
        {
            prepared.swap(distinct, order);
        }
        let mut kinds = Vec::with_capacity(prepared.len());
        // ORDER BY and DISTINCT see the values as their collation does
        let default_collation = self.default_collation();
        let collated_column = |i: usize| -> Result<BoundExpr> {
            let expr = column(i)?;
            let ty = expr.return_type.clone();
            let kind = crate::planner::collation::CollationType::AllCollations;
            Ok(crate::planner::collation::push_collation(expr, &ty, &default_collation, kind)?.0)
        };
        for modifier in prepared {
            let kind = match modifier {
                PreparedModifier::Distinct => LogicalOperatorKind::Distinct {
                    targets: (0..column_count).map(collated_column).collect::<Result<_>>()?,
                    on: false,
                    orders: Vec::new(),
                },
                PreparedModifier::DistinctOn(indexes) => LogicalOperatorKind::Distinct {
                    targets: indexes.into_iter().map(collated_column).collect::<Result<_>>()?,
                    on: true,
                    orders: Vec::new(),
                },
                PreparedModifier::LimitPercent { percent, offset } => {
                    LogicalOperatorKind::LimitPercent { percent, offset }
                }
                PreparedModifier::Order(orders) => LogicalOperatorKind::Order {
                    orders: orders
                        .into_iter()
                        .map(|(modifiers, index, collation)| {
                            let expr = match collation {
                                Some(collation) => {
                                    let mut expr = column(index)?;
                                    expr.return_type = LogicalType::varchar_collation(&collation);
                                    let ty = expr.return_type.clone();
                                    let kind = crate::planner::collation::CollationType::AllCollations;
                                    crate::planner::collation::push_collation(expr, &ty, &default_collation, kind)?.0
                                }
                                None => collated_column(index)?,
                            };
                            Ok(BoundOrderByNode { modifiers, expr })
                        })
                        .collect::<Result<_>>()?,
                },
                PreparedModifier::OrderAll(modifiers) => LogicalOperatorKind::Order {
                    orders: (0..column_count)
                        .map(|i| {
                            Ok(BoundOrderByNode {
                                modifiers,
                                expr: collated_column(i)?,
                            })
                        })
                        .collect::<Result<_>>()?,
                },
                // LIMIT 0 needs nothing from its input, however expensive that is
                // (`LimitPushdown`/`EmptyResultPullup` in the optimizer)
                PreparedModifier::Limit { limit: Some(0), .. } => LogicalOperatorKind::EmptyResult {
                    types: plan.types(),
                    bindings: plan.column_bindings(),
                },
                PreparedModifier::Limit { limit, offset, failure } => {
                    LogicalOperatorKind::Limit { limit, offset, failure }
                }
            };
            kinds.push(kind);
        }
        if let Some(distinct) = kinds
            .iter()
            .position(|k| matches!(k, LogicalOperatorKind::Distinct { on: true, .. }))
            && let Some(LogicalOperatorKind::Order { orders }) = kinds[distinct + 1..]
                .iter()
                .find(|k| matches!(k, LogicalOperatorKind::Order { .. }))
        {
            let orders = orders.clone();
            if let LogicalOperatorKind::Distinct { orders: taken, .. } = &mut kinds[distinct] {
                *taken = orders;
            }
        }
        for kind in kinds {
            let children = if matches!(kind, LogicalOperatorKind::EmptyResult { .. }) {
                vec![]
            } else {
                vec![plan]
            };
            plan = LogicalOperator::new(kind, children);
        }
        // prune the entries ORDER BY added to the select list
        if types.len() > column_count {
            let prune_index = self.generate_table_index();
            // `BoundColumnRefExpression` without an alias: the names are the statement's
            let expressions = (0..column_count)
                .map(|i| column(i).map(|c| c.with_alias(String::new())))
                .collect::<Result<_>>()?;
            plan = LogicalOperator::new(
                LogicalOperatorKind::Projection {
                    table_index: prune_index,
                    expressions,
                },
                vec![plan],
            );
        }
        Ok(plan)
    }

    /// `Binder::BindNode(SelectNode)` + `CreatePlan(BoundSelectNode)` + `VisitQueryNode`.
    /// `PlanUnnest`: takes the `unnest` calls out of `expressions` and puts a `LogicalUnnest` on
    /// top of `plan` for them. An unnest of an unnest needs another one below.
    fn plan_unnests(&mut self, expressions: &mut [BoundExpr], plan: LogicalOperator) -> LogicalOperator {
        let table_index = self.generate_table_index();
        let mut lists: Vec<BoundExpr> = Vec::new();
        for expression in expressions.iter_mut() {
            expression.walk_mut(&mut |e| {
                if !is_unnest_call(e) {
                    return;
                }
                let BoundExprKind::Function { children, .. } = &mut e.kind else {
                    unreachable!("an unnest is a function");
                };
                let list = children.pop().expect("unnest has an argument");
                let binding = ColumnBinding::new(table_index, lists.len());
                lists.push(list);
                let alias = std::mem::take(&mut e.alias);
                *e = BoundExpr::column_ref(binding, e.return_type.clone(), alias);
            });
        }
        if lists.is_empty() {
            return plan;
        }
        let plan = self.plan_unnests(&mut lists, plan);
        LogicalOperator::new(
            LogicalOperatorKind::Unnest {
                table_index,
                expressions: lists,
            },
            vec![plan],
        )
    }

    fn bind_select_node(&mut self, node: &SelectNode, modifiers: &[ResultModifier]) -> Result<BoundStatement> {
        // a table function that is the only table, unsampled, may leave out what the WHERE filters out
        let hint = match (&node.from_table.kind, &node.where_clause) {
            (pintaildb_parser::ast::TableRefKind::TableFunction { .. }, Some(where_clause))
                if node.sample.is_none() && node.from_table.sample.is_none() =>
            {
                Some((**where_clause).clone())
            }
            _ => None,
        };
        let outer_hint = std::mem::replace(&mut self.where_hint, hint);
        let marks = self.row_marks_of(node, modifiers);
        let outer_marks = std::mem::replace(&mut self.row_marks, marks);
        let plan = self.bind_table_ref(&node.from_table);
        self.row_marks = outer_marks;
        self.where_hint = outer_hint;
        let mut plan = plan?;
        self.grouped = !node.groups.grouping_sets.is_empty() || !node.groups.group_expressions.is_empty();
        let mut select_list = Vec::new();
        // the columns of a struct UNNEST, whose names are its fields' rather than aliases of the select list
        let mut unnested_fields = Vec::new();
        // `NormalizeFilterStarExpressions`: before the expansion, so that a FILTER's star does not
        // repeat the expression around it
        let mut normalized = node.select_list.clone();
        for expr in &mut normalized {
            self.normalize_filter_stars(expr)?;
        }
        let mut state = SelectBindState::default();
        let mut entry_columns = Vec::with_capacity(normalized.len());
        for entry in &normalized {
            entry_columns.push(select_list.len());
            for expr in self.expand_star_expressions(std::slice::from_ref(entry))? {
                match self.struct_unnest_fields(&expr) {
                    Some(fields) if fields.is_empty() => {
                        return Err(binder_error("UNNEST of an empty struct is not supported"));
                    }
                    Some(fields) => {
                        if !expr.alias.is_empty() {
                            state.unnest_aliases.push((expr.alias.clone(), select_list.len()));
                        }
                        unnested_fields.extend(select_list.len()..select_list.len() + fields.len());
                        select_list.extend(fields);
                    }
                    None => select_list.push(expr),
                }
            }
        }
        if select_list.is_empty() {
            return Err(binder_error("SELECT list is empty after resolving * expressions!"));
        }
        // SelectBindState: names, aliases and the (qualified) select list entries
        let mut names = Vec::with_capacity(select_list.len());
        for (i, expr) in select_list.iter_mut().enumerate() {
            // `BindPositionalReference`: the reference binds as the column, and is named after it
            if let ExprKind::Positional(position) = expr.kind
                && expr.alias.is_empty()
                && let Ok(column) = self.bind_context.position_to_column(position)
            {
                names.push(column.last().cloned().unwrap_or_default());
            } else {
                names.push(expression_name(expr));
            }
            let written = match (&expr.kind, expr.alias.is_empty()) {
                (ExprKind::ColumnRef(parts), true) => parts.last().cloned(),
                _ => None,
            };
            self.qualify_column_names(expr);
            // `ColumnQualifier::QualifyColumnName`: a column is named as the table spells it
            if let (Some(written), ExprKind::ColumnRef(parts)) = (written, &expr.kind)
                && let Some(column) = parts.last()
                && column.eq_ignore_ascii_case(&written)
            {
                *names.last_mut().expect("just pushed") = column.clone();
            }
            if !expr.alias.is_empty() && !unnested_fields.contains(&i) {
                state.alias_map.push((expr.alias.clone(), i));
            }
            state.projection_map.push((without_aliases(expr), i));
            state.original_expressions.push(expr.clone());
        }
        let column_count = select_list.len();
        // qualify the groups, and swap the ones naming a select list entry with that entry
        let group_index = self.generate_table_index();
        let aggregate_index = self.generate_table_index();
        let groupings_index = self.generate_table_index();
        let mut aggregates = AggregateBindState {
            group_index,
            aggregate_index,
            groupings_index,
            grouping_functions: Vec::new(),
            group_map: Vec::new(),
            group_alias_map: Vec::new(),
            groups: Vec::new(),
            aggregates: Vec::new(),
            aggregate_keys: Vec::new(),
            inside_aggregate: false,
            mode: ColumnMode::SelectList,
            bound_columns: Vec::new(),
            bound_aggregate: false,
            force_aggregates: node.force_aggregates,
            collated_groups: Vec::new(),
            grouping_set_count: node.groups.grouping_sets.len(),
        };
        let mut group_node = node.groups.clone();
        let mut used_select_entries = Vec::new();
        let mut i = 0;
        while i < group_node.group_expressions.len() {
            let group = &mut group_node.group_expressions[i];
            self.qualify_column_names(group);
            let earlier = replace_select_ref(
                group,
                i,
                &mut select_list,
                &state,
                &mut aggregates,
                &mut used_select_entries,
            )?;
            let key = without_aliases(group);
            if let Some(earlier) = earlier.or_else(|| find_duplicate_group(&aggregates, &used_select_entries, i, &key))
            {
                // the same select list entry again (GROUP BY 1, k), or the same expression (GROUP BY 1, a % 2)
                fold_duplicate_group(&mut group_node, &mut aggregates, &mut used_select_entries, i, earlier);
                continue;
            }
            aggregates.group_map.push((key, i));
            i += 1;
        }
        let pintaildb_parser::ast::GroupByNode {
            group_expressions,
            grouping_sets,
        } = group_node;
        // PrepareModifiers: ORDER BY and DISTINCT targets refer to select list entries,
        // appending the ones that are not there yet
        let mut prepared = Vec::new();
        for modifier in modifiers {
            // `NormalizeFilterStarExpressions`: the DISTINCT ON and ORDER BY targets too
            let mut modifier = modifier.clone();
            match &mut modifier {
                ResultModifier::Order(orders) => {
                    for order in orders {
                        self.normalize_filter_stars(&mut order.expr)?;
                    }
                }
                ResultModifier::Distinct(targets) => {
                    for target in targets {
                        self.normalize_filter_stars(target)?;
                    }
                }
                ResultModifier::Limit { .. } => {}
            }
            prepared.push(self.prepare_modifier(&modifier, &mut select_list, &mut state)?);
        }
        let where_clause = node
            .where_clause
            .as_deref()
            .map(|condition| self.bind_where_star_expression(condition))
            .transpose()?;
        // `BindSelectNode`: the sample is of the FROM clause, before the WHERE clause
        if let Some(options) = &node.sample {
            plan = bind_sample(options, plan)?;
        }
        if let Some(condition) = &where_clause {
            // the WHERE clause may refer to aliases of the select list (`ColumnAliasBinder`)
            self.alias_fallback = state
                .alias_map
                .iter()
                .map(|(alias, i)| (alias.clone(), state.original_expressions[*i].clone()))
                .collect();
            self.aggregate_error = "WHERE clause cannot contain aggregates!";
            self.window_error = "WHERE clause cannot contain window functions!";
            let condition = self.bind_expression(condition);
            self.alias_fallback.clear();
            let condition = condition?.cast_to(&LogicalType::BOOLEAN, false);
            plan = LogicalOperator::new(
                LogicalOperatorKind::Filter {
                    expressions: vec![condition],
                },
                vec![plan],
            );
        }
        self.aggregate_error = "GROUP BY clause cannot contain aggregates!";
        self.window_error = "GROUP BY clause cannot contain window functions!";
        for group in &group_expressions {
            let mut alias_in_expression = None;
            visit_expr_mut(&mut group.clone(), &mut |e| {
                if let ExprKind::ColumnRef(names) = &e.kind
                    && let [name] = names.as_slice()
                    && state.alias_map.iter().any(|(a, _)| a.eq_ignore_ascii_case(name))
                {
                    alias_in_expression = Some(name.clone());
                }
            });
            if let Some(alias) = alias_in_expression {
                return Err(binder_error(format!(
                    "Alias with name {alias} exists, but aliases cannot be used as part of an expression in the \
                     GROUP BY"
                )));
            }
            let bound = self.bind_expression(group)?;
            // a collated group groups by its collated value, and a `first(x)` gives x as it was
            let ty = bound.return_type.clone();
            let (collated, requires_collation) = crate::planner::collation::push_collation(
                bound.clone(),
                &ty,
                &self.default_collation(),
                crate::planner::collation::CollationType::AllCollations,
            )?;
            if requires_collation {
                let set = crate::function::BuiltinFunctions::get()
                    .aggregate("first")
                    .expect("first is an aggregate");
                let first = crate::function::binder::bind_aggregate_function(set, vec![bound], None, false)?;
                let index = aggregates.aggregates.len();
                aggregates
                    .aggregate_keys
                    .push(format!("collated group {}", aggregates.groups.len()));
                aggregates.aggregates.push(first);
                aggregates.collated_groups.push((aggregates.groups.len(), index));
            }
            aggregates.groups.push(collated);
        }
        self.aggregates = Some(aggregates);
        let window_index = self.generate_table_index();
        self.windows = Some(WindowBindState {
            window_index,
            windows: Vec::new(),
        });
        // a select list entry may refer to the aliases of the entries before it
        let mut expressions = Vec::with_capacity(select_list.len());
        let mut group_by_all = Vec::new();
        // the aliases before an entry are a prefix of `alias_map`, which is in select list order: they grow by those of
        // the entry before it, where copying them all for each entry took longer than the query for thousands of
        // columns. Binding an expression leaves them as it found them.
        let all_aliases: Arc<[String]> = state.alias_map.iter().map(|(alias, _)| alias.clone()).collect();
        self.alias_fallback.clear();
        for (i, expr) in select_list.iter().enumerate() {
            let before = state.alias_map.partition_point(|(_, j)| *j < i);
            if self.alias_fallback.len() > before {
                self.alias_fallback.clear();
            }
            for (alias, j) in &state.alias_map[self.alias_fallback.len()..before] {
                self.alias_fallback
                    .push((alias.clone(), state.original_expressions[*j].clone()));
            }
            self.later_select_aliases = Some((all_aliases.clone(), before));
            let windows_before = self.windows.as_ref().map_or(0, |state| state.windows.len());
            let bound = match used_select_entries.iter().find(|(entry, _)| *entry == i) {
                Some((_, group)) => Ok(self.bind_group(*group, expression_name(expr))),
                None => self.bind_expression(expr),
            };
            self.later_select_aliases = None;
            if bound.is_err() {
                self.alias_fallback.clear();
            }
            // `ExpressionBinder::Bind` keeps the alias of what it binds
            let mut bound = bound?;
            if !expr.alias.is_empty() {
                bound.alias = expr.alias.clone();
            }
            expressions.push(bound);
            let aggregates = self.aggregates.as_mut().expect("set above");
            if node.force_aggregates && i < column_count {
                // GROUP BY ALL: an entry with columns becomes a group
                if !aggregates.bound_columns.is_empty() {
                    if aggregates.bound_aggregate {
                        self.alias_fallback.clear();
                        return Err(binder_error("Cannot mix aggregates with non-aggregated columns!"));
                    }
                    // a window over aggregates is fine, a window over a group is not, also inside another expression
                    if self.windows.as_ref().map_or(0, |state| state.windows.len()) > windows_before {
                        self.alias_fallback.clear();
                        return Err(binder_error("Cannot group on a window clause"));
                    }
                    group_by_all.push(i);
                }
                aggregates.bound_columns.clear();
                aggregates.bound_aggregate = false;
            }
        }
        self.alias_fallback.clear();
        {
            let default_collation = self.default_collation();
            let aggregates = self.aggregates.as_mut().expect("set above");
            for i in group_by_all {
                let ty = expressions[i].return_type.clone();
                let group = aggregates.groups.len();
                let reference =
                    BoundExpr::column_ref(ColumnBinding::new(group_index, group), ty.clone(), names[i].clone());
                let original = std::mem::replace(&mut expressions[i], reference);
                // a collated group: grouped by the collated value, selected as `first(x)`; a volatile one is
                // grouped as it is, so that it is evaluated once
                let (collated, requires_collation) = if volatile_with_subqueries(&original) {
                    (original.clone(), false)
                } else {
                    crate::planner::collation::push_collation(
                        original.clone(),
                        &ty,
                        &default_collation,
                        crate::planner::collation::CollationType::AllCollations,
                    )?
                };
                if requires_collation {
                    let set = crate::function::BuiltinFunctions::get()
                        .aggregate("first")
                        .expect("first is an aggregate");
                    let first = crate::function::binder::bind_aggregate_function(set, vec![original], None, false)?;
                    let index = aggregates.aggregates.len();
                    aggregates.aggregate_keys.push(format!("collated group {group}"));
                    aggregates.aggregates.push(first);
                    aggregates.collated_groups.push((group, index));
                    expressions[i] =
                        BoundExpr::column_ref(ColumnBinding::new(aggregate_index, index), ty, names[i].clone());
                    aggregates.groups.push(collated);
                } else {
                    aggregates.groups.push(original);
                }
                aggregates
                    .group_map
                    .push((without_aliases(&state.original_expressions[i]), group));
            }
        }
        // the HAVING clause binds after the select list and its groups
        let having = match &node.having {
            Some(having) => {
                // an alias of the select list wins over a column of the FROM clause, unless that
                // column is a group (`ColumnQualifier::QualifyColumnName`)
                let mut having = having.clone();
                self.normalize_filter_stars(&mut having)?;
                let having = self.qualified_with_aliases(&having, &state);
                self.aggregates.as_mut().expect("set above").mode = ColumnMode::Having;
                let windows = self.windows.take();
                self.window_error = "HAVING clause cannot contain window functions!";
                let bound = self.bind_expression(&having);
                self.windows = windows;
                self.alias_fallback.clear();
                self.aggregates.as_mut().expect("set above").mode = ColumnMode::SelectList;
                Some(bound?.cast_to(&LogicalType::BOOLEAN, false))
            }
            None => None,
        };
        let qualify = match &node.qualify {
            Some(_) if node.force_aggregates => {
                return Err(binder_error("Combining QUALIFY with GROUP BY ALL is not supported yet"));
            }
            Some(qualify) => {
                let mut qualify = qualify.clone();
                self.normalize_filter_stars(&mut qualify)?;
                let qualify = self.qualified_with_aliases(&qualify, &state);
                let (columns_before, aggregate_before) = {
                    let aggregates = self.aggregates.as_mut().expect("set above");
                    (
                        aggregates.bound_columns.len(),
                        std::mem::replace(&mut aggregates.bound_aggregate, false),
                    )
                };
                let bound = self.bind_expression(&qualify);
                self.alias_fallback.clear();
                // `QualifyBinder`: a QUALIFY that reads columns can't aggregate too
                {
                    let aggregates = self.aggregates.as_mut().expect("set above");
                    if bound.is_ok() && aggregates.bound_columns.len() > columns_before && aggregates.bound_aggregate {
                        return Err(binder_error("Cannot mix aggregates with non-aggregated columns!"));
                    }
                    aggregates.bound_aggregate |= aggregate_before;
                }
                // `QualifyBinder::BindColumnRef`: a column that is neither in FROM nor an alias
                let bound = bound.map_err(|error| {
                    let missing = error
                        .message
                        .strip_prefix("Referenced column \"")
                        .and_then(|rest| rest.split_once("\" not found in FROM clause!"))
                        .map(|(name, _)| name.to_string());
                    match missing {
                        Some(name) => binder_error(format!(
                            "Referenced column {} not found in FROM clause and can't find in alias map.",
                            ast::sql_identifier(&name)
                        )),
                        None => error,
                    }
                });
                Some(bound?.cast_to(&LogicalType::BOOLEAN, false))
            }
            None => None,
        };
        let windows = self.windows.take().expect("set above").windows;
        let aggregates = self.aggregates.take().expect("set above");
        let has_groups = !aggregates.groups.is_empty();
        let has_aggregates = !aggregates.aggregates.is_empty();
        let has_grouping_sets = !node.groups.grouping_sets.is_empty();
        if has_groups || has_aggregates || having.is_some() || has_grouping_sets {
            // a column outside of the groups and aggregates has no single value per group
            if let Some(column) = aggregates.bound_columns.first() {
                let column = sql_quoted_identifier(column);
                let mut error = format!(
                    "column {column} must appear in the GROUP BY clause or must be part of an aggregate function."
                );
                if node.force_aggregates {
                    error += "\nGROUP BY ALL will only group entries in the SELECT list. Add it to the SELECT list or \
                              GROUP BY this entry explicitly.";
                } else {
                    error += &format!(
                        "\nEither add it to the GROUP BY list, or use ANY_VALUE({column}) if the exact value of \
                         {column} is not important."
                    );
                }
                return Err(binder_error(error));
            }
        }
        // after the columns outside the groups (`BindSelectNode`)
        if qualify.is_some() && windows.is_empty() {
            return Err(binder_error(
                "at least one window function must appear in the SELECT column or QUALIFY clause",
            ));
        }
        if has_groups || has_aggregates || having.is_some() || grouping_sets.len() > 1 {
            plan = LogicalOperator::new(
                LogicalOperatorKind::Aggregate {
                    group_index,
                    aggregate_index,
                    groupings_index,
                    groups: aggregates.groups,
                    aggregates: aggregates.aggregates,
                    grouping_sets,
                    grouping_functions: aggregates.grouping_functions,
                    perfect_hash: None,
                    domain_cap: None,
                },
                vec![plan],
            );
        } else if has_grouping_sets {
            // a single empty grouping set without aggregates gives one row: `SELECT 1 FROM t GROUP BY ()`
            plan = LogicalOperator::new(
                LogicalOperatorKind::DummyScan {
                    table_index: group_index,
                },
                vec![],
            );
        }
        if let Some(having) = having {
            plan = LogicalOperator::new(
                LogicalOperatorKind::Filter {
                    expressions: vec![having],
                },
                vec![plan],
            );
        }
        if !windows.is_empty() {
            plan = LogicalOperator::new(
                LogicalOperatorKind::Window {
                    table_index: window_index,
                    windows,
                },
                vec![plan],
            );
        }
        if let Some(qualify) = qualify {
            plan = LogicalOperator::new(
                LogicalOperatorKind::Filter {
                    expressions: vec![qualify],
                },
                vec![plan],
            );
        }
        let plan = self.plan_unnests(&mut expressions, plan);
        let types: Vec<LogicalType> = expressions.iter().map(|e| e.return_type.clone()).collect();
        // the hidden entries that ORDER BY and DISTINCT ON add are called what they compute
        let mut modifier_names = names.clone();
        modifier_names.extend(expressions.iter().skip(names.len()).map(|e| {
            if e.alias.is_empty() {
                e.to_string()
            } else {
                e.alias.clone()
            }
        }));
        let projection_index = self.generate_table_index();
        let plan = LogicalOperator::new(
            LogicalOperatorKind::Projection {
                table_index: projection_index,
                expressions,
            },
            vec![plan],
        );
        let plan = self.apply_modifiers(plan, prepared, projection_index, &modifier_names, &types, column_count)?;
        let mut column_aliases: Vec<(String, usize)> = names.iter().cloned().zip(0..).collect();
        column_aliases.truncate(column_count);
        self.entry_columns = EntryColumns::Select(entry_columns);
        Ok(BoundStatement {
            plan,
            types: types[..column_count].to_vec(),
            names,
            column_aliases,
            return_type: StatementReturnType::QueryResult,
        })
    }

    /// A HAVING or QUALIFY clause with its columns qualified, and `alias_fallback` set for it: an
    /// alias of the select list wins over a column of the FROM clause, unless that column is a
    /// group (`ColumnQualifier::QualifyColumnName`).
    fn qualified_with_aliases(&mut self, clause: &Expr, state: &SelectBindState) -> Expr {
        let mut clause = clause.clone();
        let alias_names = state
            .alias_map
            .iter()
            .map(|(alias, _)| alias.clone())
            .filter(|alias| {
                let mut column = Expr::column(vec![alias.clone()]);
                self.qualify_column_names(&mut column);
                self.try_bind_group(&column).is_none()
            })
            .collect::<Vec<_>>();
        self.qualify_column_names_except(&mut clause, &alias_names);
        self.alias_fallback = state
            .alias_map
            .iter()
            .map(|(alias, i)| (alias.clone(), state.original_expressions[*i].clone()))
            .collect();
        clause
    }

    /// `ExpressionBinder::QualifyColumnNames`: qualifies the column references that bind to a
    /// table with that table's alias, so that equal expressions compare equal.
    pub(super) fn qualify_column_names(&self, expr: &mut Expr) {
        self.qualify_column_names_except(expr, &[]);
    }

    /// [`Self::qualify_column_names`], leaving the unqualified `aliases` alone
    /// (`BaseSelectBinder::ClaimsAlias`).
    fn qualify_column_names_except(&self, expr: &mut Expr, aliases: &[String]) {
        // the parameters of lambdas are no columns; they come before their bodies in this walk
        let mut parameters: Vec<String> = Vec::new();
        visit_expr_mut(expr, &mut |e| {
            if let ExprKind::Lambda { lhs, .. } = &e.kind {
                let mut lhs = (**lhs).clone();
                visit_expr_mut(&mut lhs, &mut |p| {
                    if let ExprKind::ColumnRef(names) = &p.kind {
                        parameters.extend(names.iter().map(|n| n.to_lowercase()));
                    }
                });
                return;
            }
            if let ExprKind::ColumnRef(names) = &e.kind
                && (parameters.contains(&names[0].to_lowercase())
                    || names.last().is_some_and(|name| name == super::star::ROW_MARK))
            {
                return;
            }
            // `ColumnQualifier::CreateStructExtract`: of the field of a struct, the column is qualified
            if let ExprKind::ColumnRef(names) = &mut e.kind
                && let Some(start) = self.bind_context.struct_field_start(names)
            {
                let mut column = Expr::column(names[..start].to_vec());
                self.qualify_column_names(&mut column);
                // (a USING column of a FULL join is an expression, which has no name to put before the field's)
                if let ExprKind::ColumnRef(column) = column.kind {
                    let mut qualified = column.clone();
                    qualified.extend_from_slice(&names[start..]);
                    // with a schema, table, column and field of one name, `t.t.t.t` would become `t.t.t`, the column:
                    // both names are bound, and one that would mean something else stays as it is written
                    let bind = |column: &[String]| self.bind_context.bind_column_ref(column).ok().map(|bound| bound.0);
                    let written = (bind(&column), &names[start..]);
                    let fields = self
                        .bind_context
                        .struct_field_start(&qualified)
                        .unwrap_or(qualified.len());
                    if written.0.is_some() && written == (bind(&qualified[..fields]), &qualified[fields..]) {
                        *names = qualified;
                    }
                }
                return;
            }
            let using = match &e.kind {
                ExprKind::ColumnRef(names) => match names.as_slice() {
                    [name] if !aliases.iter().any(|a| a.eq_ignore_ascii_case(name)) => {
                        self.bind_context.using_expression(name).ok().flatten()
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(using) = using {
                e.kind = using.kind;
                return;
            }
            if let ExprKind::Positional(position) = e.kind
                && let Ok(names) = self.bind_context.position_to_column(position)
            {
                e.kind = ExprKind::ColumnRef(names);
            }
            if let ExprKind::ColumnRef(names) = &mut e.kind
                && !matches!(names.as_slice(), [name] if aliases.iter().any(|a| a.eq_ignore_ascii_case(name)))
                && let Ok((binding, _, column)) = self.bind_context.bind_column_ref(names)
                && let Some(table) = self
                    .bind_context
                    .bindings
                    .iter()
                    .find(|b| b.table_index == binding.table_index)
            {
                *names = self.bind_context.qualified_names(table, &column);
            }
        });
    }

    /// `Binder::PrepareModifiers` for one modifier.
    fn prepare_modifier(
        &mut self,
        modifier: &ResultModifier,
        select_list: &mut Vec<Expr>,
        state: &mut SelectBindState,
    ) -> Result<PreparedModifier> {
        Ok(match modifier {
            ResultModifier::Distinct(targets) if targets.is_empty() => PreparedModifier::Distinct,
            ResultModifier::Distinct(targets) => {
                let mut indexes = Vec::with_capacity(targets.len());
                for target in targets {
                    // `BindModifiers`: a star or COLUMNS stands for each of its columns
                    let mut has_star = false;
                    pintaildb_parser::transformer::visit_expr_mut(&mut target.clone(), &mut |e: &mut Expr| {
                        has_star |= matches!(e.kind, ExprKind::Star(_));
                    });
                    let expanded = if has_star {
                        let mut expanded = Vec::new();
                        self.expand_star_expression(target, &mut expanded)?;
                        expanded
                    } else {
                        vec![target.clone()]
                    };
                    for target in &expanded {
                        indexes.push(self.bind_order_expression(target, select_list, state, "DISTINCT ON")?);
                    }
                }
                PreparedModifier::DistinctOn(indexes)
            }
            ResultModifier::Order(nodes) => {
                if let [OrderByNode { expr, order, nulls }] = nodes.as_slice()
                    && let ExprKind::Star(star) = &expr.kind
                    && star.exclude_list.is_empty()
                    && star.replace_list.is_empty()
                    && star.expr.is_none()
                {
                    // ORDER BY ALL
                    return Ok(PreparedModifier::OrderAll(self.options.resolve_order(*order, *nulls)));
                }
                let mut orders = Vec::with_capacity(nodes.len());
                for node in nodes {
                    // `BindModifiers`: a star or COLUMNS orders by each column it stands for
                    let mut has_star = false;
                    pintaildb_parser::transformer::visit_expr_mut(&mut node.expr.clone(), &mut |e: &mut Expr| {
                        has_star |= matches!(e.kind, ExprKind::Star(_));
                    });
                    let targets = if has_star {
                        let mut expanded = Vec::new();
                        self.expand_star_expression(&node.expr, &mut expanded)?;
                        expanded
                    } else {
                        vec![node.expr.clone()]
                    };
                    for target in &targets {
                        let index = self.bind_order_expression(target, select_list, state, "ORDER BY")?;
                        orders.push((self.options.resolve_order(node.order, node.nulls), index, None));
                    }
                }
                PreparedModifier::Order(orders)
            }
            ResultModifier::Limit { limit, offset, percent } => {
                if *percent {
                    let offset = match offset {
                        // the OFFSET of a LIMIT % is read when it runs, a parameter's too (`BoundLimitNode`)
                        Some(offset) => self.bind_limit_value(offset, true, true)??.unwrap_or(0),
                        None => 0,
                    };
                    let Some(limit) = limit else {
                        return Ok(PreparedModifier::Limit {
                            limit: None,
                            offset,
                            failure: None,
                        });
                    };
                    return self.bind_limit_percent(limit, offset);
                }
                // a LIMIT or OFFSET that fails to evaluate fails once a row reaches it
                let mut failure = None;
                let mut value = |expr: &Option<Box<Expr>>, is_offset: bool| -> Result<Option<u64>> {
                    let Some(expr) = expr else {
                        return Ok(None);
                    };
                    match self.bind_limit_value(expr, is_offset, false)? {
                        Err(error) if !matches!(error.kind, ErrorKind::Binder | ErrorKind::Parser) => {
                            failure.get_or_insert(error);
                            Ok(None)
                        }
                        result => result,
                    }
                };
                let (limit_sql, offset_sql) = (limit, offset);
                let limit = value(limit_sql, false)?;
                let offset = value(offset_sql, true)?.unwrap_or(0);
                let failure = failure.map(|error| {
                    Box::new(crate::planner::logical::LimitFailure {
                        error,
                        limit: limit_sql.as_deref().cloned(),
                        offset: offset_sql.as_deref().cloned(),
                    })
                });
                PreparedModifier::Limit { limit, offset, failure }
            }
        })
    }

    /// `Binder::BindLimitValue` for a percentage.
    fn bind_limit_percent(&mut self, expr: &Expr, offset: u64) -> Result<PreparedModifier> {
        let mut binder = self.child_binder();
        binder.inline_ctes();
        let bound = binder.bind_expression(expr)?;
        // a subquery's value is read by the operator (`Value::GetValue`), whose cast fails as invalid input
        let mut has_subquery = false;
        bound.clone().walk_mut(&mut |e| {
            has_subquery |= matches!(e.kind, BoundExprKind::Subquery { .. });
        });
        let value = evaluate_scalar(&bound.cast_to(&LogicalType::DOUBLE, false)).map_err(|error| {
            if has_subquery && error.kind == ErrorKind::Conversion {
                Error::new(ErrorKind::InvalidInput, error.message)
            } else {
                error
            }
        })?;
        // NULL is all of the rows
        let percent: f64 = if value.is_null() {
            100.0
        } else {
            value.try_to_string()?.parse().unwrap_or(f64::NAN)
        };
        if percent.is_nan() || !(0.0..=100.0).contains(&percent) {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                "Limit percent out of range, should be between 0% and 100%",
            ));
        }
        Ok(PreparedModifier::LimitPercent { percent, offset })
    }

    /// `Binder::BindLimitValue` for constant values: NULL means no limit (or no offset).
    /// `BindLimitValue`: the value of a LIMIT or OFFSET; the outer error is one a subquery of it raised when it ran,
    /// which fails the statement, the inner one an error of the value, which fails it once a row reaches the limit.
    fn bind_limit_value(
        &mut self,
        expr: &Expr,
        is_offset: bool,
        runtime_parameter: bool,
    ) -> Result<Result<Option<u64>>> {
        let mut eager = None;
        let result = self.limit_value(expr, is_offset, runtime_parameter, &mut eager);
        match eager {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    fn limit_value(
        &mut self,
        expr: &Expr,
        is_offset: bool,
        runtime_parameter: bool,
        eager: &mut Option<Error>,
    ) -> Result<Option<u64>> {
        let mut binder = self.child_binder();
        binder.inline_ctes();
        binder.correlated = Arc::default();
        // an alias of a query around it whose expression reads its columns or aggregates is a correlated column too
        // (one of a constant just binds again)
        let correlated_alias = |aliased: &Expr| {
            let mut reads = false;
            visit_expr_mut(&mut aliased.clone(), &mut |e| match &e.kind {
                ExprKind::ColumnRef(_) => reads = true,
                ExprKind::Function(f) if !f.is_operator => {
                    reads |= crate::function::BuiltinFunctions::get()
                        .aggregate(&f.name.name)
                        .is_some();
                }
                _ => {}
            });
            reads
        };
        let (refused, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut binder.outer_aliases)
            .into_iter()
            .partition(|(_, aliased, _)| correlated_alias(aliased) && !super::pivot::has_subquery(aliased));
        binder.outer_aliases = kept;
        for (alias, ..) in refused {
            binder
                .refused_aliases
                .push((alias, "Correlated columns not supported in LIMIT/OFFSET".to_string()));
        }
        let bound = binder.bind_expression(expr)?;
        if !binder.correlated.lock().is_empty() {
            return Err(binder_error("Correlated columns not supported in LIMIT/OFFSET"));
        }
        // `BindLimitValue`: a subquery is evaluated by the LIMIT operator, whose
        // `GetLimitValue` reads its value as an idx_t (`Value::GetValue`); so is a parameter where it is read then
        let mut has_subquery = runtime_parameter && super::macros::has_parameter(expr);
        bound.clone().walk_mut(&mut |e| {
            has_subquery |= matches!(e.kind, BoundExprKind::Subquery { .. });
        });
        if has_subquery {
            // the subqueries run with the statement (`PhysicalLimit`'s child pipeline): their errors are not the
            // value's; each runs once, and its value stands in for it
            let mut bound = bound;
            let mut failed = None;
            bound.walk_mut(&mut |e| {
                if failed.is_none() && matches!(e.kind, BoundExprKind::Subquery { .. }) {
                    match evaluate_scalar(e) {
                        Ok(value) => *e = BoundExpr::constant(value).cast_to(&e.return_type, false),
                        Err(error) => failed = Some(error),
                    }
                }
            });
            if let Some(error) = failed {
                *eager = Some(error.clone());
                return Err(error);
            }
            const MAX_LIMIT_VALUE: u64 = 1 << 62;
            // `Value::GetValueInternal`: a DECIMAL is read as a DOUBLE
            let bound = if bound.return_type.id() == LogicalTypeId::Decimal {
                bound.cast_to(&LogicalType::DOUBLE, false)
            } else {
                bound
            };
            let value = evaluate_scalar(&bound.cast_to(&LogicalType::UBIGINT, false)).map_err(|error| {
                if error.kind == ErrorKind::Conversion {
                    Error::new(ErrorKind::InvalidInput, error.message)
                } else {
                    error
                }
            })?;
            if value.is_null() {
                return Ok(if is_offset { Some(0) } else { None });
            }
            let value = value.as_i128().expect("a UBIGINT") as u64;
            if value > MAX_LIMIT_VALUE {
                return Err(binder_error(format!(
                    "Max value {value} for LIMIT/OFFSET is {MAX_LIMIT_VALUE}"
                )));
            }
            return Ok(Some(value));
        }
        let value = evaluate_scalar(&bound.cast_to(&LogicalType::BIGINT, false))?;
        if value.is_null() {
            return Ok(if is_offset { Some(0) } else { None });
        }
        let value = value.as_i128().expect("a BIGINT");
        if value < 0 {
            return Err(binder_error("LIMIT/OFFSET cannot be negative"));
        }
        Ok(Some(value as u64))
    }

    /// `OrderBinder::Bind`: the select list entry an ORDER BY expression refers to, appending
    /// the expression to the select list when it is not there.
    fn bind_order_expression(
        &mut self,
        expr: &Expr,
        select_list: &mut Vec<Expr>,
        state: &mut SelectBindState,
        component: &str,
    ) -> Result<usize> {
        // `OrderBinder::Bind(CollateExpression)`: a collation over a position or alias applies to
        // the select list entry it names, which is sorted by as a hidden entry
        let rewritten;
        let expr = match &expr.kind {
            ExprKind::Collate { child, collation }
                if matches!(
                    &child.kind,
                    ExprKind::Constant(_) | ExprKind::Positional(_) | ExprKind::ColumnRef(_)
                ) =>
            {
                let index = self.bind_order_expression(child, select_list, state, component)?;
                match state.original_expressions.get(index) {
                    Some(entry) => {
                        let mut target = entry.clone();
                        target.alias.clear();
                        rewritten = Expr::from(ExprKind::Collate {
                            child: Box::new(target),
                            collation: collation.clone(),
                        })
                        .with_alias(
                            if matches!(&child.kind, ExprKind::Constant(_) | ExprKind::Positional(_)) {
                                ORDER_POSITION_COLLATE
                            } else {
                                ""
                            },
                        );
                        &rewritten
                    }
                    None => expr,
                }
            }
            _ => expr,
        };
        match &expr.kind {
            // with `order_by_non_integer_literal`, another constant orders by itself: no effect
            ExprKind::Constant(literal)
                if literal.kind != LiteralKind::Integer && self.options.order_by_non_integer_literal => {}
            // a parameter of a table macro being created, which is no literal
            ExprKind::Constant(literal) if literal.text == super::macros::CREATE_PARAMETER_MARK => {}
            ExprKind::Constant(literal) => {
                // ORDER BY an integer refers to a select list entry; other constants are an error
                if literal.kind != LiteralKind::Integer {
                    return Err(binder_error(format!(
                        "{component} non-integer literal has no effect.\n* SET order_by_non_integer_literal=true to \
                         allow this behavior."
                    )));
                }
                let value: i64 = literal.text.replace('_', "").parse().unwrap_or(i64::MAX);
                return state.select_position(usize::try_from(value).unwrap_or(0));
            }
            ExprKind::Positional(index) => return state.select_position(*index as usize),
            // `IsPotentialAlias`: a plain name, or one qualified with the word "alias"
            ExprKind::ColumnRef(names) if names.len() == 1 || (names.len() == 2 && names[0] == "alias") => {
                let name = names.last().expect("checked above");
                // an alias of the select list
                if let Some((_, i)) = state.alias_map.iter().find(|(a, _)| a.eq_ignore_ascii_case(name)) {
                    return Ok(*i);
                }
                // the alias of a struct UNNEST is its first field
                if let Some((_, i)) = state.unnest_aliases.iter().find(|(a, _)| a.eq_ignore_ascii_case(name)) {
                    return Ok(*i);
                }
                // a column the select list names without an alias
                let matching: Vec<usize> = state
                    .original_expressions
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        e.alias.is_empty()
                            && matches!(&e.kind, ExprKind::ColumnRef(n) if n.last().is_some_and(|c| c == name))
                    })
                    .map(|(i, _)| i)
                    .collect();
                if let [i] = matching.as_slice() {
                    return Ok(*i);
                }
            }
            ExprKind::Parameter(_) => {
                return Err(Error::new(
                    ErrorKind::ParameterNotAllowed,
                    format!("Parameter not supported in {component} clause"),
                ));
            }
            _ => {}
        }
        // the general case: an expression of the select list, or a new entry
        let mut qualified = expr.clone();
        self.qualify_column_names(&mut qualified);
        let key = without_aliases(&qualified);
        if let Some((_, i)) = state.projection_map.iter().rev().find(|(e, _)| *e == key) {
            return Ok(*i);
        }
        // `BindSelectNode`: a struct UNNEST expands only as an entry of the select list itself
        if self.struct_unnest_fields(&qualified).is_some() {
            return Err(binder_error(
                "UNNEST of struct cannot be used in ORDER BY/DISTINCT ON clause",
            ));
        }
        let index = select_list.len();
        state.projection_map.push((key, index));
        select_list.push(qualified);
        Ok(index)
    }

    /// Binds a select list entry only for its type, before the groups are bound: aggregates and windows may be in it.
    fn bind_for_type(&mut self, expr: &Expr) -> Result<BoundExpr> {
        let aggregates = self.aggregates.replace(AggregateBindState::default());
        let windows = self.windows.replace(WindowBindState::default());
        let bound = self.bind_expression(expr);
        self.aggregates = aggregates;
        self.windows = windows;
        bound
    }

    /// The `BoundExpandedExpression` of `BindSelectNode`: an UNNEST of a STRUCT in the select list
    /// stands for a column per field of the struct.
    fn struct_unnest_fields(&mut self, expr: &Expr) -> Option<Vec<Expr>> {
        let ExprKind::Function(call) = &expr.kind else {
            return None;
        };
        if !crate::function::generic::is_unnest(&call.name.name)
            || !call.name.qualification.is_empty()
            || call.args.is_empty()
            || !call.args[0].name.is_empty()
        {
            return None;
        }
        let (max_depth, keep_parent_names) = self.unnest_options(call).ok()?;
        let argument = &call.args[0].expr;
        // inside the UNNEST, where another is refused
        self.unnest_level += 1;
        let bound = self.bind_for_type(argument);
        self.unnest_level -= 1;
        let bound = bound.ok()?;
        let (list_unnests, struct_unnests) = unnest_depths(&bound.return_type, max_depth);
        if struct_unnests == 0 {
            return None;
        }
        // the list unnests, then a struct_extract per field of each struct, as far as the depth goes
        let mut base = argument.clone();
        for _ in 0..list_unnests {
            let mut unnest = call.clone();
            unnest.name.name = UNNEST_LEVEL.into();
            unnest.args = vec![ast::FunctionArgument::positional(base)];
            base = Expr::from(ExprKind::Function(unnest));
        }
        let mut expressions: Vec<(Expr, LogicalType, bool)> = {
            let ty = self.bind_for_type(&base).ok()?.return_type;
            vec![(base, ty, false)]
        };
        for _ in 0..struct_unnests {
            let mut next = Vec::new();
            let mut expanded = false;
            for (expr, ty, extracted) in expressions {
                // an empty struct at the top expands to no columns at all
                if !extracted
                    && matches!(ty.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple)
                    && ty.struct_children().is_empty()
                {
                    return Some(Vec::new());
                }
                if !matches!(ty.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple) || ty.struct_children().is_empty() {
                    next.push((expr, ty, extracted));
                    continue;
                }
                expanded = true;
                let tuple = ty.id() == LogicalTypeId::Tuple;
                for (at, (name, child)) in ty.struct_children().iter().enumerate() {
                    let mut extract = call.clone();
                    extract.name.name = "struct_extract".into();
                    let key = if tuple {
                        Expr::constant(ast::Literal::integer((at + 1) as i64))
                    } else {
                        Expr::constant(ast::Literal::string(name.clone()))
                    };
                    let mut parent = expr.clone();
                    let parent_alias = std::mem::take(&mut parent.alias);
                    extract.args = vec![
                        ast::FunctionArgument::positional(parent),
                        ast::FunctionArgument::positional(key),
                    ];
                    let mut field = Expr::from(ExprKind::Function(extract));
                    field.alias = if tuple {
                        format!("element{}", at + 1)
                    } else if keep_parent_names && extracted {
                        format!("{parent_alias}.{name}")
                    } else {
                        name.clone()
                    };
                    next.push((field, child.clone(), true));
                }
            }
            expressions = next;
            if !expanded {
                break;
            }
        }
        Some(expressions.into_iter().map(|(e, _, _)| e).collect())
    }

    /// The options of `UNNEST(x, recursive := ..., max_depth := ..., keep_parent_names := ...)`: how many levels
    /// it unnests, and whether the columns of a struct keep the names of the structs they are in.
    pub(super) fn unnest_options(&mut self, call: &ast::FunctionExpr) -> Result<(usize, bool)> {
        let mut max_depth = 1usize;
        let mut keep_parent_names = false;
        if call.args.len() == 1 {
            return Ok((max_depth, keep_parent_names));
        }
        let mut supported = false;
        for argument in &call.args[1..] {
            if argument.name.is_empty() {
                break;
            }
            let alias = &argument.name;
            let bound = self.bind_expression(&argument.expr)?;
            let mut unnests = false;
            bound.clone().walk_mut(&mut |e| unnests |= is_unnest_call(e));
            if !bound.is_foldable() || unnests {
                return Err(binder_error(format!("UNNEST parameter \"{alias}\" must be a constant")));
            }
            let value = evaluate_scalar(&bound)?;
            if value.is_null() {
                return Err(binder_error(format!("UNNEST parameter \"{alias}\" cannot be NULL")));
            }
            let as_bool = |value: &Value| -> Result<bool> {
                let cast = crate::execution::parquet::cast_value(value, &LogicalType::BOOLEAN)?;
                Ok(matches!(cast.data(), pintaildb_common::value::ValueData::Bool(true)))
            };
            match alias.to_lowercase().as_str() {
                "recursive" => {
                    if as_bool(&value)? {
                        max_depth = usize::MAX;
                    }
                }
                "max_depth" => {
                    let cast = crate::execution::parquet::cast_value(&value, &LogicalType::UINTEGER)?;
                    max_depth = match cast.data() {
                        pintaildb_common::value::ValueData::UInt32(depth) => *depth as usize,
                        _ => 0,
                    };
                    if max_depth == 0 {
                        return Err(binder_error("UNNEST cannot have a max depth of 0"));
                    }
                }
                "keep_parent_names" => keep_parent_names = as_bool(&value)?,
                _ => return Err(binder_error(format!("Unsupported parameter \"{alias}\" for unnest"))),
            }
            supported = true;
        }
        if !supported {
            return Err(binder_error(
                "UNNEST - unsupported extra argument, unnest only supports recursive := [true/false], max_depth := # \
                 or keep_parent_names := [true/false]",
            ));
        }
        Ok((max_depth, keep_parent_names))
    }

    /// `BindContext::GenerateAllColumnExpressions`: replaces `*` and `t.*` with the columns of
    /// the bindings they stand for.
    fn expand_star_expressions(&self, select_list: &[Expr]) -> Result<Vec<Expr>> {
        let mut result = Vec::new();
        for expr in select_list {
            self.expand_star_expression(expr, &mut result)?;
        }
        Ok(result)
    }

    /// `BindContext::GenerateAllColumnExpressions` for one star.
    pub(super) fn generate_all_columns(&self, star: &ast::StarExpr) -> Result<Vec<Expr>> {
        let mut result = Vec::new();
        // `t.*` of a table of a query around this one (a LATERAL's left side), or `s.*` of a STRUCT column of one:
        // its columns or fields, as correlated columns, with the star's modifiers
        if !star.relation_name.is_empty()
            && !self
                .bind_context
                .bindings
                .iter()
                .any(|b| b.alias.eq_ignore_ascii_case(&star.relation_name))
            && self
                .bind_context
                .matching_binding(&star.relation_name)
                .ok()
                .flatten()
                .is_none()
        {
            let mut columns: Option<Vec<(String, Vec<String>)>> = None;
            for context in self.outer_contexts.iter().rev() {
                if let Some(binding) = context
                    .bindings
                    .iter()
                    .find(|b| b.alias.eq_ignore_ascii_case(&star.relation_name))
                {
                    columns = Some(
                        binding
                            .names
                            .iter()
                            .map(|name| (name.clone(), vec![binding.alias.clone(), name.clone()]))
                            .collect(),
                    );
                    break;
                }
                if let Some((binding, index)) = context.matching_binding(&star.relation_name)?
                    && binding.types[index].id() == LogicalTypeId::Struct
                {
                    columns = Some(
                        binding.types[index]
                            .struct_children()
                            .iter()
                            .map(|(field, _)| {
                                (
                                    field.clone(),
                                    vec![binding.alias.clone(), binding.names[index].clone(), field.clone()],
                                )
                            })
                            .collect(),
                    );
                    break;
                }
            }
            if let Some(columns) = columns {
                let mut excluded = vec![false; star.exclude_list.len()];
                for (name, path) in columns {
                    if let Some(position) = star
                        .exclude_list
                        .iter()
                        .position(|e| e.column.eq_ignore_ascii_case(&name))
                    {
                        excluded[position] = true;
                        continue;
                    }
                    let mut column = Expr::column(path);
                    column.alias = name.clone();
                    if let Some((alias, replacement)) =
                        star.replace_list.iter().find(|(n, _)| n.eq_ignore_ascii_case(&name))
                    {
                        column = replacement.clone();
                        column.alias = alias.clone();
                    }
                    if let Some((_, alias)) = star
                        .rename_list
                        .iter()
                        .find(|(n, _)| n.column.eq_ignore_ascii_case(&name))
                    {
                        column.alias = alias.clone();
                    }
                    result.push(column);
                }
                if let Some(position) = excluded.iter().position(|e| !e) {
                    return Err(binder_error(format!(
                        "Column \"{}\" in EXCLUDE list not found in FROM clause",
                        star.exclude_list[position].column
                    )));
                }
                return Ok(result);
            }
        }
        if self.bind_context.bindings.is_empty() {
            return Err(binder_error("SELECT * expression without FROM clause!"));
        }
        let bindings: Vec<&Binding> = if star.relation_name.is_empty() {
            self.bind_context.bindings.iter().collect()
        } else {
            let found: Vec<&Binding> = self
                .bind_context
                .bindings
                .iter()
                .filter(|b| b.alias.eq_ignore_ascii_case(&star.relation_name))
                .collect();
            if found.is_empty() {
                // `struct.*`: the fields of a STRUCT column
                if let Some((binding, index)) = self.bind_context.matching_binding(&star.relation_name)? {
                    let ty = &binding.types[index];
                    if ty.id() != LogicalTypeId::Struct {
                        return Err(binder_error(format!(
                            "Cannot extract field from expression \"{}\" because it is not a struct",
                            Expr::from(ExprKind::Star(star.clone()))
                        )));
                    }
                    let mut excluded = vec![false; star.exclude_list.len()];
                    for (field, _) in ty.struct_children() {
                        if let Some(position) = star
                            .exclude_list
                            .iter()
                            .position(|e| e.qualification.is_empty() && e.column.eq_ignore_ascii_case(field))
                        {
                            excluded[position] = true;
                            continue;
                        }
                        let mut column =
                            Expr::column(vec![binding.alias.clone(), binding.names[index].clone(), field.clone()]);
                        column.alias = field.clone();
                        // HandleRename
                        if let Some((name, replacement)) =
                            star.replace_list.iter().find(|(n, _)| n.eq_ignore_ascii_case(field))
                        {
                            column = replacement.clone();
                            column.alias = name.clone();
                        }
                        if let Some((_, alias)) = star
                            .rename_list
                            .iter()
                            .find(|(n, _)| n.qualification.is_empty() && n.column.eq_ignore_ascii_case(field))
                        {
                            column.alias = alias.clone();
                        }
                        result.push(column);
                    }
                    if let Some(position) = excluded.iter().position(|e| !e) {
                        return Err(binder_error(format!(
                            "Column \"{}\" in EXCLUDE list not found in FROM clause",
                            star.exclude_list[position].column
                        )));
                    }
                    return Ok(result);
                }
                return Err(binder_error(format!(
                    "Referenced table \"{}\" not found!",
                    star.relation_name
                )));
            }
            if found.len() > 1 {
                return Err(BindContext::ambiguous_table(&star.relation_name, &found));
            }
            found
        };
        let in_scope = |qualification: &[String], binding: &Binding| match qualification.split_last() {
            Some((table, schema)) => {
                table.eq_ignore_ascii_case(&binding.alias)
                    && (schema.is_empty() || {
                        let path = schema.join(&crate::catalog::SCHEMA_PATH_SEPARATOR.to_string());
                        super::BindContext::schema_matches(binding, &path)
                    })
            }
            None => true,
        };
        // a USING column appears once, as `*` and not `t.*` would have it
        let mut handled_using_columns = Vec::new();
        let mut excluded = vec![false; star.exclude_list.len()];
        let mut replaced = vec![false; star.replace_list.len()];
        for binding in &bindings {
            for name in &binding.names {
                // CheckExclusionList
                let exclusion = star
                    .exclude_list
                    .iter()
                    .position(|e| e.column.eq_ignore_ascii_case(name) && in_scope(&e.qualification, binding));
                if let Some(position) = exclusion {
                    excluded[position] = true;
                    continue;
                }
                let set = if star.relation_name.is_empty() {
                    self.bind_context.using_binding_of(name, binding.table_index)
                } else {
                    None
                };
                let mut column: Expr = match set {
                    Some(set) if handled_using_columns.contains(&set) => continue,
                    Some(set) => {
                        handled_using_columns.push(set);
                        self.bind_context
                            .using_set_expression(&self.bind_context.using_columns[set], name)
                    }
                    None => ExprKind::ColumnRef(self.bind_context.qualified_names(binding, name)).into(),
                };
                column.alias = name.clone();
                // HandleRename
                if let Some(position) = star.replace_list.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) {
                    if replaced[position] {
                        continue;
                    }
                    replaced[position] = true;
                    let (replaced_name, replacement) = &star.replace_list[position];
                    column = replacement.clone();
                    column.alias = replaced_name.clone();
                }
                let rename = star
                    .rename_list
                    .iter()
                    .position(|(n, _)| n.column.eq_ignore_ascii_case(name) && in_scope(&n.qualification, binding));
                if let Some(position) = rename {
                    column.alias = star.rename_list[position].1.clone();
                }
                result.push(column);
            }
        }
        let scope = if star.relation_name.is_empty() {
            "FROM clause"
        } else {
            star.relation_name.as_str()
        };
        let candidates = |missing: &str| {
            let mut unique: Vec<&String> = Vec::new();
            for name in bindings.iter().flat_map(|b| &b.names) {
                if !unique.iter().any(|u| u.eq_ignore_ascii_case(name)) {
                    unique.push(name);
                }
            }
            let scores = unique
                .into_iter()
                .map(|name| (name.clone(), similarity_rating(name, missing)))
                .collect();
            candidates_message(&top_n_strings(scores), "Candidate bindings")
        };
        if let Some((name, _)) = star.exclude_list.iter().zip(&excluded).find(|(_, found)| !**found) {
            let display: Vec<String> = name
                .qualification
                .iter()
                .chain([&name.column])
                .filter(|part| !part.is_empty())
                .map(|part| sql_quoted_identifier(part))
                .collect();
            return Err(binder_error(format!(
                "Column {} in EXCLUDE list not found in {scope}{}",
                display.join("."),
                candidates(&name.column)
            )));
        }
        if let Some(((name, _), _)) = star.replace_list.iter().zip(&replaced).find(|(_, found)| !**found) {
            return Err(binder_error(format!(
                "Column {} in REPLACE list not found in {scope}{}",
                sql_quoted_identifier(name),
                candidates(name)
            )));
        }
        Ok(result)
    }

    /// Applies a table reference's column aliases (`t(a, b)`) to its column names.
    pub(super) fn alias_columns(table_ref: &TableRef, alias: &str, mut names: Vec<String>) -> Result<Vec<String>> {
        if table_ref.column_name_alias.len() > names.len() {
            return Err(binder_error(format!(
                "table {} has {} columns available but {} columns specified",
                sql_quoted_identifier(alias),
                names.len(),
                table_ref.column_name_alias.len()
            )));
        }
        for (name, alias) in names.iter_mut().zip(&table_ref.column_name_alias) {
            *name = alias.clone();
        }
        Ok(names)
    }

    /// `Binder::Bind(TableRef)` + `CreatePlan`: the FROM clause.
    pub(super) fn bind_table_ref(&mut self, table_ref: &TableRef) -> Result<LogicalOperator> {
        if table_ref.column_name_alias.iter().any(String::is_empty) {
            return Err(binder_error("column alias cannot be empty"));
        }
        let before = self.bind_context.bindings.len();
        let plan = self.nested(|binder| binder.bind_unsampled_table_ref(table_ref))?;
        self.apply_setof_alias(table_ref, before);
        let plan = match &table_ref.sample {
            Some(options) => bind_sample(options, plan)?,
            None => plan,
        };
        match &table_ref.kind {
            TableRefKind::Join(_) => Ok(plan),
            _ => Ok(self.mark_rows(plan, before)),
        }
    }

    /// `ApplyPostgresSetofAliasCompatibility` and `AddPostgresSetofColumnAlias`: the one column of a
    /// set-returning function under an alias takes the alias as its name, and keeps the original
    /// name bindable (but out of `*`).
    fn apply_setof_alias(&mut self, table_ref: &TableRef, before: usize) {
        let TableRefKind::TableFunction {
            function,
            with_ordinality,
        } = &table_ref.kind
        else {
            return;
        };
        let ExprKind::Function(call) = &function.kind else {
            return;
        };
        let set_returning = call.name.qualification.is_empty()
            && matches!(
                call.name.name.to_lowercase().as_str(),
                "range" | "generate_series" | "unnest"
            );
        if !set_returning
            || table_ref.alias.is_empty()
            || !table_ref.column_name_alias.is_empty()
            || self.bind_context.bindings.len() != before + 1
        {
            return;
        }
        let binding = self.bind_context.bindings.last_mut().expect("just added");
        // the ordinality column comes after the function's own
        if binding.names.len() != 1 + usize::from(*with_ordinality) || !binding.generated.is_empty() {
            return;
        }
        let original = std::mem::replace(&mut binding.names[0], table_ref.alias.clone());
        binding.names_changed();
        if !original.eq_ignore_ascii_case(&table_ref.alias) {
            binding.virtual_columns.push((original, binding.types[0].clone(), 0));
        }
    }

    /// `WITH ORDINALITY`: the rows of the function, numbered from 1 in the order it makes them (per
    /// input row, for a lateral call), in a column `ordinality` (or `ordinality0`, ... when the
    /// function has a column of that name already).
    fn bind_with_ordinality(&mut self, function: &Expr, table_ref: &TableRef) -> Result<LogicalOperator> {
        let probe = parse_ast(&format!("SELECT * FROM {function}"))?.remove(0);
        let ast::Statement::Select(probe) = probe else {
            unreachable!("this text is a SELECT");
        };
        let mut binder = self.child_binder();
        binder.left_of_join = self.left_of_join.clone();
        let names = binder.bind_select_statement(&probe)?.names;
        let taken = |name: &str| {
            names
                .iter()
                .chain(&table_ref.column_name_alias)
                .any(|n| n.eq_ignore_ascii_case(name))
        };
        let mut ordinality = "ordinality".to_string();
        let mut suffix = 0;
        while taken(&ordinality) {
            ordinality = format!("ordinality{suffix}");
            suffix += 1;
        }
        // the hidden columns of `json_each` and `json_tree` stay hidden columns after the ordinality
        let json_table = matches!(&function.kind, ExprKind::Function(call)
            if call.name.qualification.is_empty()
                && matches!(call.name.name.to_lowercase().as_str(), "json_each" | "json_tree"));
        let hidden = if json_table { ", \"json\", \"root\"" } else { "" };
        let select = parse_ast(&format!(
            "SELECT *, row_number() OVER () AS {}{hidden} FROM {function}",
            ast::sql_identifier(&ordinality)
        ))?
        .remove(0);
        let ast::Statement::Select(select) = select else {
            unreachable!("this text is a SELECT");
        };
        let name = match &function.kind {
            ExprKind::Function(call) => call.name.name.clone(),
            _ => "ordinality".to_string(),
        };
        let plan = self.bind_rewritten(&select, table_ref, &name)?;
        if json_table {
            let binding = self.bind_context.bindings.last_mut().expect("just bound");
            let visible = binding.names.len() - 2;
            binding.virtual_columns = vec![
                ("json".to_string(), binding.types[visible].clone(), visible),
                ("root".to_string(), binding.types[visible + 1].clone(), visible + 1),
            ];
            binding.names.truncate(visible);
            binding.names_changed();
            binding.types.truncate(visible);
        }
        Ok(plan)
    }

    pub(super) fn bind_unsampled_table_ref(&mut self, table_ref: &TableRef) -> Result<LogicalOperator> {
        let TableRefKind::TableFunction { function, .. } = &table_ref.kind else {
            return self.bind_unsampled_table_ref_inner(table_ref);
        };
        let name = match &function.kind {
            ExprKind::Function(call) => call.name.name.to_lowercase(),
            _ => String::new(),
        };
        // `FunctionBindError::DuplicateArgument`: a named parameter given twice
        if let ExprKind::Function(call) = &function.kind {
            let named: Vec<String> = call
                .args
                .iter()
                .map(|a| super::table_functions::named_argument(a).name)
                .filter(|n| !n.is_empty())
                .collect();
            for (at, argument) in named.iter().enumerate() {
                if named[..at].iter().any(|n| n.eq_ignore_ascii_case(argument)) {
                    return Err(binder_error(format!(
                        "Duplicate named argument \"{argument}\" in '{}'",
                        call.name.name
                    )));
                }
            }
        }
        let saved = std::mem::replace(&mut self.table_function_name, name);
        let bound = self.bind_unsampled_table_ref_inner(table_ref);
        self.table_function_name = saved;
        bound
    }

    fn bind_unsampled_table_ref_inner(&mut self, table_ref: &TableRef) -> Result<LogicalOperator> {
        let bound = self.bind_unsampled_table_ref_kind(table_ref);
        // `Binder::Bind(BaseTableRef)`: a table that does not exist is reported at the reference
        match (&table_ref.kind, table_ref.query_location.0, bound) {
            (TableRefKind::BaseTable { name, .. }, Some(_), Err(error))
                if error.position.is_none()
                    && error.kind == ErrorKind::Catalog
                    && error
                        .message
                        .starts_with(&format!("Table with name {} does not exist", name.name)) =>
            {
                Err(table_ref.query_location.apply(error))
            }
            // `BinderException(ref, ...)` of `Binder::Bind(PivotRef)`
            (TableRefKind::Pivot(_), Some(_), Err(error))
                if error.position.is_none() && error.kind == ErrorKind::Binder =>
            {
                Err(table_ref.query_location.apply(error))
            }
            // `BinderException(ref, ...)` of `Binder::Bind(JoinRef)`
            (TableRefKind::Join(_), Some(_), Err(error))
                if error.position.is_none()
                    && error.message.starts_with("No columns found to join on in NATURAL JOIN") =>
            {
                Err(table_ref.query_location.apply(error))
            }
            (_, _, bound) => bound,
        }
    }

    /// `Binder::BindAtClause`: a constant (`ConstantBinder` for the clause "AT clause").
    fn bind_at_clause(&mut self, at: &pintaildb_parser::ast::AtClause) -> Result<Value> {
        let mut unsupported = None;
        visit_expr_mut(&mut (*at.expr).clone(), &mut |e| {
            let message = match &e.kind {
                ExprKind::ColumnRef(_) => "AT clause cannot contain column names",
                ExprKind::Subquery { .. } => "AT clause cannot contain subqueries",
                _ => return,
            };
            unsupported.get_or_insert(message);
        });
        if let Some(message) = unsupported {
            return Err(binder_error(message));
        }
        let mut binder = Binder::with_options(self.catalog, self.options.clone());
        self.share_lookup(&mut binder);
        binder.parameters = self.parameters.clone();
        let bound = binder.bind_expression(&at.expr)?;
        evaluate_scalar(&bound)
    }

    fn bind_unsampled_table_ref_kind(&mut self, table_ref: &TableRef) -> Result<LogicalOperator> {
        match &table_ref.kind {
            TableRefKind::Empty => {
                let table_index = self.generate_table_index();
                Ok(LogicalOperator::new(
                    LogicalOperatorKind::DummyScan { table_index },
                    vec![],
                ))
            }
            TableRefKind::BaseTable { name, at_clause } => {
                if let Some(at) = at_clause {
                    self.bind_at_clause(at)?;
                    // `Catalog::TryLookupEntryInternal`
                    return Err(binder_error("Catalog type does not support time travel"));
                }
                // `ReplacementScan`: a file named like a table, once the catalog has no such table
                // `ReplacementScan::GetFullPath`: every component of the name, as a file name
                let full_path: String = name
                    .qualification
                    .iter()
                    .filter(|q| !q.is_empty())
                    .chain(std::iter::once(&name.name))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(".");
                let lower = full_path.to_lowercase();
                // a name a file reader would read is a file: with the local file system off, that is the error
                if self.options.local_file_system_disabled && names_a_file_to_read(&full_path) {
                    self.check_file_access(&full_path)?;
                }
                if [".csv", ".tsv", ".csv.gz", ".tsv.gz", ".csv.zst", ".tsv.zst"]
                    .iter()
                    .any(|end| lower.ends_with(end))
                    && (crate::execution::file_system::has_glob(&full_path)
                        || pintaildb_common::file_system::is_remote(&full_path)
                        || !crate::execution::file_system::glob_or_directory(&full_path, "csv").is_empty())
                {
                    let call = ast::FunctionExpr::new(
                        "read_csv_auto",
                        vec![Expr::constant(ast::Literal::string(full_path.clone()))],
                    );
                    let mut file_ref = table_ref.clone();
                    if file_ref.alias.is_empty() {
                        let file = full_path.rsplit('/').next().unwrap_or(&full_path);
                        file_ref.alias = file.split('.').next().unwrap_or(file).to_string();
                    }
                    return self.bind_read_csv(&call, &file_ref);
                }
                if [
                    ".json",
                    ".jsonl",
                    ".ndjson",
                    ".json.gz",
                    ".jsonl.gz",
                    ".ndjson.gz",
                    ".json.zst",
                    ".jsonl.zst",
                    ".ndjson.zst",
                    ".geojson",
                    ".geojsonl",
                    ".geojson.gz",
                    ".geojsonl.gz",
                    ".geojson.zst",
                    ".geojsonl.zst",
                ]
                .iter()
                .any(|end| lower.ends_with(end))
                    && (pintaildb_common::file_system::is_remote(&full_path)
                        || !crate::execution::file_system::glob_or_directory(&full_path, "json").is_empty())
                {
                    let call = ast::FunctionExpr::new(
                        "read_json_auto",
                        vec![Expr::constant(ast::Literal::string(full_path.clone()))],
                    );
                    let mut file_ref = table_ref.clone();
                    if file_ref.alias.is_empty() {
                        let file = full_path.rsplit('/').next().unwrap_or(&full_path);
                        file_ref.alias = file.split('.').next().unwrap_or(file).to_string();
                    }
                    return self.bind_read_json(&call, &file_ref);
                }
                // `ReadPintailDBTableFunction::ReplacementScan`
                if name.qualification.is_empty()
                    && [".db", ".ddb", ".pintaildb"]
                        .iter()
                        .any(|ext| lower.ends_with(ext) || lower.contains(&format!("{ext}?")))
                {
                    let call = ast::FunctionExpr::new(
                        "read_pintaildb",
                        vec![Expr::constant(ast::Literal::string(name.name.clone()))],
                    );
                    let mut file_ref = table_ref.clone();
                    if file_ref.alias.is_empty() && !name.name.contains(['*', '?', '[']) {
                        file_ref.alias = name.name.rsplit('/').next().unwrap_or(&name.name).to_string();
                    }
                    return self.bind_read_pintaildb(&call, &file_ref);
                }
                // a remote file is scanned whatever its file system says of it, whose errors the scan then gives
                if lower.ends_with(".parquet")
                    && (pintaildb_common::file_system::is_remote(&full_path)
                        || !crate::execution::file_system::glob_or_directory(&full_path, "parquet").is_empty())
                {
                    // `ParquetScanReplacement`
                    let call = ast::FunctionExpr::new(
                        "parquet_scan",
                        vec![Expr::constant(ast::Literal::string(full_path.clone()))],
                    );
                    let mut file_ref = table_ref.clone();
                    if file_ref.alias.is_empty() {
                        let file = full_path.rsplit('/').next().unwrap_or(&full_path);
                        file_ref.alias = file.split('.').next().unwrap_or(file).to_string();
                    }
                    return self.bind_read_parquet(&call, &file_ref);
                }
                let recurring = matches!(name.qualification.as_slice(), [q] if q.eq_ignore_ascii_case("recurring"));
                if (name.qualification.is_empty() || recurring)
                    && let Some(working) = self
                        .working_tables
                        .iter()
                        .rev()
                        .filter(|w| {
                            let mut inner = self.ctes.iter().skip(w.ctes);
                            !inner.any(|(n, ..)| n.eq_ignore_ascii_case(&w.name))
                        })
                        .find(|w| w.name.eq_ignore_ascii_case(&name.name))
                {
                    let mut working = working.clone();
                    working.used.store(true, Ordering::Relaxed);
                    if recurring {
                        working.rows = working.recurring.clone();
                        working.types = working.recurring_types.clone();
                    }
                    let alias = if table_ref.alias.is_empty() {
                        working.name.clone()
                    } else {
                        table_ref.alias.clone()
                    };
                    let names = if table_ref.column_name_alias.is_empty() {
                        working.names
                    } else {
                        alias_column_names(&alias, &working.names, &table_ref.column_name_alias)?
                    };
                    let table_index = self.generate_table_index();
                    self.bind_context.add_binding(Binding {
                        name_index: Default::default(),
                        alias,
                        schema: None,
                        catalog: None,
                        table_index,
                        names,
                        types: working.types.clone(),
                        row_id: None,
                        virtual_columns: Vec::new(),
                        generated: Vec::new(),
                    });
                    return Ok(LogicalOperator::new(
                        LogicalOperatorKind::WorkingTable {
                            table_index,
                            types: working.types,
                            working: working.rows,
                        },
                        vec![],
                    ));
                }
                if name.qualification.is_empty()
                    && let Some(index) = self.ctes.iter().rposition(|(n, ..)| n.eq_ignore_ascii_case(&name.name))
                {
                    return self.bind_cte_reference(table_ref, index);
                }
                // a table of a database file that `read_pintaildb` opened
                let foreign = name.qualification.first().and_then(|first| {
                    self.foreign_databases
                        .iter()
                        .find(|f| f.name.eq_ignore_ascii_case(first))
                        .cloned()
                });
                // `Catalog::GetEntry` of another attached database: a statement that writes one database
                // reads the others by their names
                let is_target = std::mem::take(&mut self.binding_write_target);
                if !std::mem::take(&mut self.binding_checked_name) && foreign.is_none() && !is_target {
                    self.check_ambiguous(name)?;
                }
                let other = match &foreign {
                    Some(_) => None,
                    None if is_target => None,
                    None => self.other_database_of(name),
                };
                // the attached database it is found in, if not this one: that it is qualified by, or one on the
                // search path
                let mut found_in = other
                    .as_ref()
                    .map(|(catalog, _, database)| (catalog.clone(), database.clone()));
                let entry = match (&foreign, &other) {
                    (Some(foreign), _) => {
                        foreign
                            .catalog
                            .get_entry(name.qualification.get(1).map(String::as_str), None, &name.name)
                    }
                    (None, Some((catalog, schema, _))) => catalog.get_entry(Some(schema), None, &name.name),
                    (None, None) if name.qualification.is_empty() => self.table_on_path(&name.name).map(|found| {
                        found_in = found.other;
                        found.entry
                    }),
                    (None, None) => {
                        let schema = self.schema_of(name)?;
                        let entry = match &schema {
                            Some(schema) => self.catalog.get_entry(Some(schema), None, &name.name),
                            None => self
                                .find_in_own_database(|schema| schema.get_entry(&name.name))
                                .map(|found| found.entry)
                                .ok_or_else(|| self.catalog.missing_table(None, None, &name.name)),
                        };
                        match entry {
                            // a schema path is looked for in the default database too
                            Err(error) => match self.default_database_entry(schema.as_deref(), name, is_target) {
                                Some((entry, catalog, database)) => {
                                    found_in = Some((catalog, database));
                                    Ok(entry)
                                }
                                None => Err(error),
                            },
                            entry => entry,
                        }
                    }
                };
                // a table of another database, with all that the binder and the optimizer know of it, is the one of the
                // catalog that the statement reads: only its name comes from where it was found
                let entry = match (entry, &mut found_in, &self.session) {
                    (Ok(found), Some((catalog, database)), Some(session)) => {
                        if let Some(to_read) = (session.catalog_to_read)(database) {
                            *catalog = to_read;
                        }
                        let (schema, name) = match &found {
                            TableOrView::Table(table) => (&table.schema, &table.name),
                            TableOrView::View(view) => (&view.schema, &view.name),
                        };
                        catalog.get_entry(Some(schema), None, name)
                    }
                    (entry, ..) => entry,
                };
                let entry_catalog = found_in
                    .as_ref()
                    .map_or_else(|| self.catalog.name.clone(), |(_, database)| database.clone());
                // `BindingMode::EXTRACT_NAMES`: a table, or a name the catalog lacks, is only noted
                if let Some(dummy) = self.extract_base_table(table_ref, name, &entry) {
                    return Ok(dummy);
                }
                // `Catalog::TryLookupDefaultTable`: the bare name of a database that has a default table stands for
                // that table, once it is there; an entry of that name as well makes the name ambiguous
                if name.qualification.is_empty()
                    && foreign.is_none()
                    && let Some(session) = &self.session
                    && let Some(database) = (session.attached_catalog)(&name.name)
                    && let Some((schema, table)) = database.default_table()
                    && database.get_entry(Some(&schema), None, &table).is_ok()
                {
                    // (the catalog of an attached file goes by the name it was attached under, which only the
                    // database knows)
                    let default_name = [name.name.as_str(), &schema, &table].map(ast::sql_identifier).join(".");
                    if let Ok(found) = &entry {
                        let (kind, found_schema, found_name) = match found {
                            TableOrView::Table(table) => ("Table", &table.schema, &table.name),
                            TableOrView::View(view) => ("View", &view.schema, &view.name),
                        };
                        // (a nested schema is written as its path)
                        let found_qualified = std::iter::once(entry_catalog.as_str())
                            .chain(found_schema.split(crate::catalog::SCHEMA_PATH_SEPARATOR))
                            .chain(std::iter::once(found_name.as_str()))
                            .map(ast::sql_identifier)
                            .collect::<Vec<_>>()
                            .join(".");
                        let n = &name.name;
                        return Err(Error::new(
                            ErrorKind::Catalog,
                            format!(
                                "Ambiguity detected for '{n}': this could either refer to the '{kind}' '{n}', or the \
                                 attached catalog '{n}' which has a default table. To avoid this error, either detach \
                                 the catalog and reattach under a different name, or use a fully qualified name for \
                                 the '{kind}': '{found_qualified}' or for the Catalog Default Table: '{default_name}'."
                            ),
                        ));
                    }
                    let mut rewritten = table_ref.clone();
                    rewritten.kind = TableRefKind::BaseTable {
                        name: ast::QualifiedName {
                            qualification: vec![name.name.clone(), schema],
                            name: table,
                        },
                        at_clause: None,
                    };
                    return self.bind_unsampled_table_ref(&rewritten);
                }
                if entry.is_err()
                    && name.qualification.is_empty()
                    && self
                        .ctes_being_bound
                        .iter()
                        .any(|cte| cte.eq_ignore_ascii_case(&name.name))
                {
                    return Err(binder_error(format!(
                        "Circular reference to CTE {}, use WITH RECURSIVE to use recursive CTEs.",
                        name.name
                    )));
                }
                // the replacement scans the client registered (`DBConfig::replacement_scans`)
                if entry.is_err() && name.qualification.is_empty() && foreign.is_none() {
                    let scans = self
                        .session
                        .as_ref()
                        .map(|session| session.replacement_scans.clone())
                        .unwrap_or_default();
                    // the scope of the query being bound, if a replacement scan gave it, comes first
                    for scan in self.replacement_scope.iter().cloned().chain(scans) {
                        match scan(&name.name).transpose()? {
                            None => {}
                            Some(super::Replacement::Rows((names, types, chunks))) => {
                                return self.bind_chunks(table_ref, &name.name, names, types, chunks);
                            }
                            Some(super::Replacement::TableFunction {
                                name: function,
                                parameters,
                            }) => {
                                return self.bind_replacement_function(table_ref, &name.name, &function, &parameters);
                            }
                            Some(super::Replacement::Query { sql, scope }) => {
                                return self.bind_replacement_query(table_ref, &name.name, &sql, scope);
                            }
                        }
                    }
                }
                // a file that may not be read, whether it is there or not (one that may be read was found above)
                if entry.is_err()
                    && name.qualification.is_empty()
                    && foreign.is_none()
                    && names_a_file_to_read(&name.name)
                {
                    self.check_file_access(&name.name)?;
                }
                // a bare name of a system table function binds the function, unless a view of the system
                // catalog has that name (`pintaildb_databases` hides the internal databases)
                if entry.is_err()
                    && Self::is_system_table(&name.name)
                    && crate::catalog::defaults::default_view(None, &name.name).is_none()
                    && self.system_qualification(name).is_empty()
                {
                    return self
                        .bind_system_table(table_ref, &name.name)
                        .map(|op| table_function_rows(op, &name.name));
                }
                // `BindBaseTableRef`: a file that is there, but that no reader is for
                if entry.is_err()
                    && name.qualification.is_empty()
                    && name.name.contains(['.', '/', '\\'])
                    && if pintaildb_common::file_system::is_remote(&name.name) {
                        // (the server of a URL that may not be read is not asked)
                        self.check_file_access(&name.name)?;
                        // `FileSystem::FileExists` of the remote file system, whose errors (a URL it cannot
                        // read) are the statement's
                        let file_system = crate::execution::file_system::file_system();
                        pintaildb_common::file_system::FileSystem::file_exists(
                            &*file_system,
                            &name.name,
                            &*crate::execution::file_system::opener(),
                        )?
                    } else {
                        // (a session that may not see the file is not told that it is there)
                        self.check_file_access(&name.name).is_ok() && std::path::Path::new(&name.name).is_file()
                    }
                {
                    return Err(binder_error(format!(
                        "No extension found that is capable of reading the file \"{}\"\n* If this file is a \
                         supported file format you can explicitly use the reader functions, such as read_csv, \
                         read_json or read_parquet",
                        name.name
                    )));
                }
                // a folder is not read by its name alone: say which pattern reads it
                if entry.is_err()
                    && name.qualification.is_empty()
                    && name.name.contains(['.', '/', '\\'])
                    && !pintaildb_common::file_system::is_remote(&name.name)
                    && self.check_file_access(&name.name).is_ok()
                    && std::path::Path::new(&name.name).is_dir()
                {
                    let folder = name.name.trim_end_matches(['/', '\\']).replace('\'', "''");
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!(
                            "Table with name {} does not exist!\nIt is a folder. To read the files in it, give a \
                             pattern such as FROM '{folder}/*.parquet'",
                            name.name
                        ),
                    ));
                }
                // the `pintaildb_logs` view of `default_views.cpp`
                if entry.is_err()
                    && name.name.eq_ignore_ascii_case("pintaildb_logs")
                    && self.system_qualification(name).is_empty()
                {
                    return self
                        .bind_log_table("pintaildb_logs", true, table_ref)
                        .map(|op| table_function_rows(op, "pintaildb_logs"));
                }
                // the other views of the system catalog (`DefaultViewGenerator`), by their query
                if entry.is_err() {
                    let schema = match self.system_qualification(name).as_slice() {
                        [] => Some(None),
                        [schema] => Some(Some(*schema)),
                        [catalog, schema] if catalog.eq_ignore_ascii_case("system") => Some(Some(*schema)),
                        _ => None,
                    };
                    if let Some(schema) = schema
                        && let Some((schema, sql)) = crate::catalog::defaults::default_view_entry(schema, &name.name)
                    {
                        let select = super::table_functions::parse_select(sql, "Expected a single SELECT statement")?;
                        let mut table_ref = table_ref.clone();
                        let kept_name = table_ref.alias.is_empty();
                        if kept_name {
                            table_ref.alias = name.name.clone();
                        }
                        let plan = self.bind_rewritten(&select, &table_ref, &name.name)?;
                        // `BindingAlias(view)`: a view that kept its name is `system.schema.name`, so
                        // `pg_catalog.pg_namespace.nspname` and `system.pg_catalog.pg_namespace.nspname`
                        // reach its columns
                        if kept_name {
                            let binding = self.bind_context.bindings.last_mut().expect("just added");
                            binding.schema = Some(schema.to_string());
                            binding.catalog = Some(crate::catalog::SYSTEM_CATALOG.to_string());
                        }
                        return Ok(plan);
                    }
                }
                let table = match entry? {
                    TableOrView::Table(table) => {
                        self.note_read(&table.schema, &table.name);
                        table
                    }
                    TableOrView::View(view) => return self.bind_view(table_ref, view, found_in),
                };
                let alias = if table_ref.alias.is_empty() {
                    table.name.clone()
                } else {
                    table_ref.alias.clone()
                };
                let mut names: Vec<String> = table.logical_columns().iter().map(|c| c.name.to_string()).collect();
                // a column whose name an alias takes gets another: `t(j)` of the columns i and j is j and j_1
                if !table_ref.column_name_alias.is_empty() {
                    names = alias_column_names(&alias, &names, &table_ref.column_name_alias)?;
                }
                let table_index = self.generate_table_index();
                let mut binding = table_binding(&table, alias, table_index, names);
                match &found_in {
                    Some((catalog, database)) => self.name_own_entries(&mut binding, &table, catalog, database),
                    None => self.name_entries_of_this_database(&mut binding, &table),
                }
                binding.schema = table_ref.alias.is_empty().then(|| table.schema.clone());
                if table_ref.alias.is_empty() && foreign.is_none() {
                    binding.catalog = match found_in {
                        Some((_, database)) => Some(database),
                        None => self.database().map(str::to_string),
                    };
                }
                self.bind_context.add_binding(binding);
                // the scan also outputs the rowid, past the columns
                let column_ids = (0..table.columns.len()).chain([COLUMN_IDENTIFIER_ROW_ID]).collect();
                Ok(LogicalOperator::new(
                    LogicalOperatorKind::Get {
                        table,
                        table_index,
                        column_ids,
                        filters: Vec::new(),
                        projection: None,
                        zone_filters: Vec::new(),
                        optional_filters: Vec::new(),
                        index_rows: None,
                        sample: None,
                        extracts: Vec::new(),
                    },
                    vec![],
                ))
            }
            TableRefKind::ExpressionList(rows) => {
                let (types, expressions) = self.bind_values(rows, None, &[])?;
                let alias = if table_ref.alias.is_empty() {
                    "valueslist".to_string()
                } else {
                    table_ref.alias.clone()
                };
                let names = (0..types.len()).map(|i| format!("col{i}")).collect();
                let names = Self::alias_columns(table_ref, &alias, names)?;
                let table_index = self.generate_table_index();
                self.bind_context.add_binding(Binding {
                    name_index: Default::default(),
                    alias,
                    schema: None,
                    catalog: None,
                    table_index,
                    names,
                    types: types.clone(),
                    row_id: None,
                    virtual_columns: Vec::new(),
                    generated: Vec::new(),
                });
                Ok(LogicalOperator::new(
                    LogicalOperatorKind::ExpressionGet {
                        function: None,
                        volatile: false,
                        materialized: false,
                        table_index,
                        types,
                        expressions: expressions.into(),
                        catalog_scan: None,
                        call: None,
                        pruned: None,
                    },
                    vec![],
                ))
            }
            TableRefKind::Join(join) => self.bind_join(table_ref, join),
            TableRefKind::Subquery(select) => {
                // `Binder::Bind(SubqueryRef)`
                let mut binder = self.child_binder();
                binder.left_of_join = std::mem::take(&mut self.left_of_join);
                let bound = binder.bind_select_statement(select)?;
                self.left_of_join = binder.left_of_join;
                self.next_table_index = binder.next_table_index;
                let alias = if table_ref.alias.is_empty() {
                    let index = self.unnamed_subquery_index;
                    self.unnamed_subquery_index += 1;
                    match index {
                        1 => "unnamed_subquery".to_string(),
                        index => format!("unnamed_subquery{index}"),
                    }
                } else {
                    table_ref.alias.clone()
                };
                self.add_query_binding(alias, bound, &table_ref.column_name_alias)
            }
            TableRefKind::TableFunction {
                function,
                with_ordinality,
            } => {
                if *with_ordinality {
                    return self.bind_with_ordinality(function, table_ref);
                }
                // `Binder::BindTableFunctionParameters`
                if let ExprKind::Function(call) = &function.kind {
                    let named: Vec<bool> = call
                        .args
                        .iter()
                        .map(|a| !super::table_functions::named_argument(a).name.is_empty())
                        .collect();
                    if named.windows(2).any(|pair| pair[0] && !pair[1]) {
                        return Err(binder_error("Unnamed parameters cannot come after named parameters"));
                    }
                }
                // a call `system.main.f` became: the built-in, whatever macro has its name
                let system = std::mem::take(&mut self.system_table_function);
                if let ExprKind::Function(call) = &function.kind
                    && !system
                    && let Some(entry) = self.find_macro(&call.name, true)?
                {
                    return self.bind_table_macro(table_ref, call, entry);
                }
                // `system.main.f`: a table function of the system catalog, as an unqualified call that no
                // macro can shadow
                if let ExprKind::Function(call) = &function.kind
                    && let [catalog, schema] = call.name.qualification.as_slice()
                    && catalog.eq_ignore_ascii_case("system")
                    && (schema.eq_ignore_ascii_case(crate::catalog::DEFAULT_SCHEMA)
                        || schema.eq_ignore_ascii_case("pg_catalog"))
                    && crate::catalog::defaults::default_macro(Some(schema), &call.name.name, true).is_none()
                    && CPP_TABLE_FUNCTIONS.contains(&call.name.name.to_lowercase().as_str())
                {
                    let mut unqualified = table_ref.clone();
                    if let TableRefKind::TableFunction { function, .. } = &mut unqualified.kind
                        && let ExprKind::Function(call) = &mut function.kind
                    {
                        call.name.qualification.clear();
                    }
                    let saved = std::mem::replace(&mut self.system_table_function, true);
                    let bound = self.bind_unsampled_table_ref(&unqualified);
                    self.system_table_function = saved;
                    return bound;
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(
                        call.name.name.to_lowercase().as_str(),
                        "read_single_csv_file" | "read_single_parquet_file"
                    )
                {
                    return self.bind_read_single_file(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(call.name.name.to_lowercase().as_str(), "read_csv" | "read_csv_auto")
                {
                    return self.bind_read_csv(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(
                        call.name.name.to_lowercase().as_str(),
                        "read_json"
                            | "read_json_auto"
                            | "read_ndjson"
                            | "read_ndjson_auto"
                            | "read_json_objects"
                            | "read_json_objects_auto"
                            | "read_ndjson_objects"
                            | "read_single_json_file"
                    )
                {
                    return self.bind_read_json(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(call.name.name.to_lowercase().as_str(), "read_parquet" | "parquet_scan")
                {
                    return self.bind_read_parquet(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && call.name.name.eq_ignore_ascii_case("read_pintaildb")
                {
                    return self.bind_read_pintaildb(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(
                        call.name.name.to_lowercase().as_str(),
                        "parquet_metadata"
                            | "parquet_schema"
                            | "parquet_kv_metadata"
                            | "parquet_file_metadata"
                            | "parquet_bloom_probe"
                            | "parquet_page_index"
                            | "parquet_full_metadata"
                    )
                {
                    return self.bind_parquet_metadata(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(call.name.name.to_lowercase().as_str(), "json_each" | "json_tree")
                {
                    return self.bind_json_table_in_out(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(call.name.name.to_lowercase().as_str(), "read_text" | "read_blob")
                {
                    return self.bind_read_file(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && call.name.name.eq_ignore_ascii_case("sniff_csv")
                {
                    return self.bind_sniff_csv(call, table_ref);
                }
                if let ExprKind::Function(call) = &function.kind
                    && let Some(plan) = self.bind_rewritten_function(function, call, table_ref)?
                {
                    return Ok(plan);
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && matches!(
                        call.name.name.to_lowercase().as_str(),
                        "pragma_table_info" | "pragma_show"
                    )
                    && let [argument] = call.args.as_slice()
                {
                    let value = self.constant_argument(&argument.expr)?;
                    let text = value.try_to_string()?;
                    // `PragmaTableInfoBind`
                    let mut parts = super::expression::parse_qualified_name(&text)?;
                    let table = QualifiedName {
                        name: parts.pop().unwrap_or_default(),
                        qualification: parts,
                    };
                    return self
                        .bind_pragma_table_info(table_ref, &call.name.name, &table)
                        .map(|op| table_function_rows(op, &call.name.name));
                }
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && call.args.is_empty()
                    && Self::is_system_table(&call.name.name)
                {
                    return self
                        .bind_system_table(table_ref, &call.name.name)
                        .map(|op| table_function_rows(op, &call.name.name));
                }
                // a table function the client registered (`pintaildb_register_table_function`)
                if let ExprKind::Function(call) = &function.kind
                    && call.name.qualification.is_empty()
                    && let Some(set) = self.user_table(&call.name.name)
                {
                    return self.bind_user_table(call, &set, table_ref);
                }
                self.bind_range(function, table_ref)
            }
            TableRefKind::Pivot(pivot) => self.bind_pivot(table_ref, pivot),
            TableRefKind::Show(show) => self.bind_show_ref(table_ref, show),
            TableRefKind::MatchRecognize(mr) => self.bind_match_recognize(table_ref, mr),
        }
    }

    /// `BindContext::AddSubquery`: makes the columns of a bound query visible under `alias`.
    pub(super) fn add_query_binding(
        &mut self,
        alias: String,
        bound: BoundStatement,
        column_aliases: &[String],
    ) -> Result<LogicalOperator> {
        let names = alias_column_names(&alias, &bound.names, column_aliases)?;
        let table_index = bound.plan.column_bindings()[0].table_index;
        self.bind_context.add_binding(Binding {
            name_index: Default::default(),
            alias,
            schema: None,
            catalog: None,
            table_index,
            names,
            types: bound.types,
            row_id: None,
            virtual_columns: Vec::new(),
            generated: Vec::new(),
        });
        Ok(bound.plan)
    }

    /// The view branch of `Binder::Bind(BaseTableRef)`: a view is a subquery with the view's
    /// query, bound on its own, so that it sees nothing of this query, and looking in the view's
    /// schema first.
    /// The query a replacement scan gave for `name` ([`super::Replacement::Query`]), bound as a subquery of that
    /// name, with names in it looked up in its `scope` first.
    fn bind_replacement_query(
        &mut self,
        table_ref: &TableRef,
        name: &str,
        sql: &str,
        scope: Option<super::ReplacementScan>,
    ) -> Result<LogicalOperator> {
        // a query whose names lead back to itself would bind until the stack ran out
        const MAX_DEPTH: usize = 32;
        if self.replacement_depth >= MAX_DEPTH {
            return Err(binder_error(format!(
                "Replacement scan of \"{name}\": more than {MAX_DEPTH} queries read in one another"
            )));
        }
        let select = super::table_functions::parse_select(sql, "Expected exactly one SELECT statement")?;
        let outer = std::mem::replace(&mut self.replacement_scope, scope);
        self.replacement_depth += 1;
        let bound = self.bind_rewritten(&select, table_ref, name);
        self.replacement_depth -= 1;
        self.replacement_scope = outer;
        bound
    }

    /// `found_in` is the attached database the view is in, if not this binder's.
    fn bind_view(
        &mut self,
        table_ref: &TableRef,
        view: Arc<ViewCatalogEntry>,
        found_in: Option<(Arc<crate::catalog::Catalog>, String)>,
    ) -> Result<LogicalOperator> {
        self.note_read(&view.schema, &view.name);
        if self.bound_views.iter().any(|bound| Arc::ptr_eq(bound, &view)) {
            return Err(binder_error(format!(
                "infinite recursion detected: attempting to recursively bind view {}",
                sql_quoted_identifier(&view.name)
            )));
        }
        // the aliases of the reference override the ones of the view
        let mut column_aliases = view.aliases.clone();
        for (i, alias) in table_ref.column_name_alias.iter().enumerate() {
            match column_aliases.get_mut(i) {
                Some(column) => column.clone_from(alias),
                None => column_aliases.push(alias.clone()),
            }
        }
        let mut binder = match &found_in {
            Some((catalog, database)) => {
                let mut binder = self.child_binder_in(catalog);
                binder.view_database = Some(database.clone());
                binder
            }
            None => self.child_binder(),
        };
        binder.macro_database = None;
        binder.in_definition = true;
        binder.ctes.clear();
        binder.outer_contexts.clear();
        binder.bound_views.push(view.clone());
        // (a temporary view is in no database: its names are those of the connection)
        binder.search_schema = (view.schema != TEMP_SCHEMA).then(|| view.schema.clone());
        let mut bound = stack::with_text(view.text_length(), self.options.parser.max_expression_depth, || {
            binder.bind_select_statement(&view.query)
        })?;
        // (all transactions share the view, and one may see tables that are not committed)
        let seen_by_all = match &found_in {
            Some((catalog, _)) => !catalog.is_of_transaction(),
            None => !self.catalog.is_of_transaction(),
        };
        if seen_by_all {
            view.update_columns(&bound.names, &bound.types);
        }
        self.next_table_index = binder.next_table_index;
        if view.secure {
            // the boundary that keeps the optimizer out of the view
            let plan = std::mem::replace(
                &mut bound.plan,
                LogicalOperator::new(LogicalOperatorKind::CrossProduct, vec![]),
            );
            bound.plan = LogicalOperator::new(
                LogicalOperatorKind::SecureView {
                    view_name: view.name.clone(),
                    pushed_filters: Vec::new(),
                    propagate_statistics: false,
                    estimate: None,
                },
                vec![plan],
            );
        }
        let alias = if table_ref.alias.is_empty() {
            view.name.clone()
        } else {
            table_ref.alias.clone()
        };
        let schema = table_ref.alias.is_empty().then(|| view.schema.clone());
        let plan = self.add_query_binding(alias, bound, &column_aliases)?;
        self.bind_context.bindings.last_mut().expect("just added").schema = schema;
        Ok(plan)
    }

    /// The `range` and `generate_series` table functions over constant integers.
    fn bind_range(&mut self, function: &Expr, table_ref: &TableRef) -> Result<LogicalOperator> {
        let ExprKind::Function(call) = &function.kind else {
            return Err(not_implemented("table functions"));
        };
        let name = call.name.name.to_lowercase();
        if name == "pintaildb_settings" {
            return self
                .bind_pintaildb_settings(call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        if matches!(
            name.as_str(),
            "pintaildb_secrets" | "pintaildb_secret_types" | "pintaildb_secret_type_parameters" | "which_secret"
        ) {
            return self
                .bind_secret_function(&name, call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        if super::EXTERNAL_RESOURCE_FUNCTIONS.contains(&name.as_str()) {
            return self
                .bind_external_resource_function(&name, call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        if super::autocomplete::AUTOCOMPLETE_FUNCTIONS.contains(&name.as_str()) {
            return self
                .bind_autocomplete_function(&name, call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        if name == "pintaildb_logs" || name == "pintaildb_log_contexts" {
            return self
                .bind_pintaildb_logs(&name, call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        if name == "pragma_metadata_info" {
            return self
                .bind_metadata_info(call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        if name == "pintaildb_damaged_rows" && call.name.qualification.iter().all(String::is_empty) {
            return self
                .bind_damaged_rows(call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        if name == "pragma_storage_info" {
            return self
                .bind_storage_info(call, table_ref)
                .map(|op| table_function_rows(op, &name));
        }
        // `PintailDBMemoryFunction`: a row per `MemoryTag` of the instance's buffer pool (`GetMemoryUsageInfo`)
        if name == "pintaildb_memory" && call.args.is_empty() && call.name.qualification.iter().all(String::is_empty) {
            use pintaildb_common::memory_tag::{MemoryInformation, MemoryTag};
            let entries = match self.session.as_ref().and_then(|session| session.memory.as_ref()) {
                Some(memory) => memory.memory_usage_info(),
                None => MemoryTag::ALL
                    .iter()
                    .map(|&tag| MemoryInformation {
                        tag,
                        size: 0,
                        evicted_data: 0,
                    })
                    .collect(),
            };
            // `ClampReportedMemory`
            let clamp = |bytes: u64| i64::try_from(bytes).unwrap_or(0);
            let rows = entries
                .into_iter()
                .map(|entry| {
                    vec![
                        Value::varchar(entry.tag.name()),
                        Value::bigint(clamp(entry.size)),
                        Value::bigint(clamp(entry.evicted_data)),
                    ]
                })
                .collect();
            let names = ["tag", "memory_usage_bytes", "temporary_storage_bytes"]
                .map(str::to_string)
                .to_vec();
            let types = vec![LogicalType::VARCHAR, LogicalType::BIGINT, LogicalType::BIGINT];
            return self
                .bind_rows(table_ref, &name, names, types, rows)
                .map(|op| table_function_rows(op, &name));
        }
        // `PintailDBExternalFileCacheFunction`: a row per block the instance's external file cache holds
        if name == "pintaildb_external_file_cache"
            && call.args.is_empty()
            && call.name.qualification.iter().all(String::is_empty)
        {
            let entries = self
                .session
                .as_ref()
                .and_then(|session| session.external_file_cache.as_ref())
                .map(|rows| rows())
                .unwrap_or_default();
            let rows = entries
                .into_iter()
                .map(|(path, nr_bytes, location, loaded, spilled)| {
                    vec![
                        Value::varchar(path),
                        Value::bigint(nr_bytes as i64),
                        Value::bigint(location as i64),
                        Value::boolean(loaded),
                        Value::boolean(spilled),
                    ]
                })
                .collect();
            let names = ["path", "nr_bytes", "location", "loaded", "spilled"]
                .map(str::to_string)
                .to_vec();
            let types = vec![
                LogicalType::VARCHAR,
                LogicalType::BIGINT,
                LogicalType::BIGINT,
                LogicalType::BOOLEAN,
                LogicalType::BOOLEAN,
            ];
            return self
                .bind_rows(table_ref, &name, names, types, rows)
                .map(|op| table_function_rows(op, &name));
        }
        // PintailDB's own: a row per remote database file in the disk cache (`remote_block_cache_directory`)
        if name == "pintaildb_remote_block_cache"
            && call.args.is_empty()
            && call.name.qualification.iter().all(String::is_empty)
        {
            let bytes = |bytes: u64| Value::bigint(i64::try_from(bytes).unwrap_or(i64::MAX));
            let rows = self
                .session
                .as_ref()
                .and_then(|session| session.remote_block_cache.as_ref())
                .map(|rows| rows())
                .unwrap_or_default()
                .into_iter()
                .map(|file| {
                    vec![
                        Value::varchar(file.path),
                        match file.etag.as_str() {
                            "" => Value::null(LogicalType::VARCHAR),
                            etag => Value::varchar(etag),
                        },
                        file.file_size.map_or_else(|| Value::null(LogicalType::BIGINT), bytes),
                        bytes(file.blocks),
                        bytes(file.block_bytes),
                        bytes(file.log_bytes),
                        file.last_used.map_or_else(
                            || Value::null(LogicalType::new(LogicalTypeId::TimestampTz)),
                            |micros| Value::timestamp_tz(pintaildb_common::types::Timestamp(micros)),
                        ),
                        Value::varchar(file.directory),
                    ]
                })
                .collect();
            let (names, types) = [
                ("path", LogicalType::VARCHAR),
                ("etag", LogicalType::VARCHAR),
                ("file_size", LogicalType::BIGINT),
                ("blocks", LogicalType::BIGINT),
                ("block_bytes", LogicalType::BIGINT),
                ("log_bytes", LogicalType::BIGINT),
                ("last_used", LogicalType::new(LogicalTypeId::TimestampTz)),
                ("directory", LogicalType::VARCHAR),
            ]
            .into_iter()
            .map(|(name, ty)| (name.to_string(), ty))
            .unzip();
            return self
                .bind_rows(table_ref, &name, names, types, rows)
                .map(|op| table_function_rows(op, &name));
        }
        // `PintailDBTemporaryFilesFunction` (`StandardBufferManager::GetTemporaryFiles`): the files in
        // `temp_directory` that hold spilled data, those of queries running now (pintail removes a query's
        // when it is done) and the `.block` files
        if name == "pintaildb_temporary_files"
            && call.args.is_empty()
            && call.name.qualification.iter().all(String::is_empty)
        {
            let directory = self
                .session
                .as_ref()
                .and_then(|session| (session.setting)("temp_directory").ok())
                .filter(|value| !value.is_null())
                .and_then(|value| value.try_to_string().ok())
                .unwrap_or_default();
            let mut files = Vec::new();
            if !directory.is_empty()
                && let Ok(entries) = std::fs::read_dir(&directory)
            {
                for entry in entries.flatten() {
                    let file_name = entry.file_name().to_string_lossy().into_owned();
                    let spilled =
                        file_name.ends_with(".block") || file_name.starts_with(pintaildb_common::SPILL_FILE_PREFIX);
                    // another query can remove its file before its size is read
                    let Ok(metadata) = entry.metadata() else { continue };
                    if spilled && metadata.is_file() {
                        let path = std::path::Path::new(&directory).join(&file_name);
                        files.push((path.to_string_lossy().into_owned(), metadata.len()));
                    }
                }
            }
            files.sort();
            let rows = files
                .into_iter()
                .map(|(path, size)| vec![Value::varchar(path), Value::bigint(size as i64)])
                .collect();
            let names = vec!["path".to_string(), "size".to_string()];
            let types = vec![LogicalType::VARCHAR, LogicalType::BIGINT];
            return self
                .bind_rows(table_ref, &name, names, types, rows)
                .map(|op| table_function_rows(op, &name));
        }
        let generate_series = name == "generate_series";
        if !(generate_series || name == "range") || !call.name.qualification.is_empty() {
            // the table macros of the system catalog (`DefaultTableFunctionGenerator`)
            let schema = call
                .name
                .qualification
                .iter()
                .rfind(|q| !q.is_empty())
                .map(String::as_str);
            if let Some(entry) = crate::catalog::defaults::default_macro(schema, &call.name.name, true) {
                return self.bind_table_macro(table_ref, call, entry);
            }
            // `Catalog::GetEntry`: a name that is no table function of C++ either
            if !CPP_TABLE_FUNCTIONS.contains(&name.as_str()) {
                let mut best: Option<(f64, String)> = None;
                let candidates = CPP_TABLE_FUNCTIONS.iter().map(|n| n.to_string()).chain(
                    crate::catalog::defaults::default_macro_names()
                        .filter(|(_, _, table_macro)| *table_macro)
                        .map(|(_, n, _)| n.to_string()),
                );
                for candidate in candidates {
                    let score = pintaildb_common::string_util::similarity_rating(&candidate, &call.name.name);
                    if score > best.as_ref().map_or(0.0, |(b, _)| *b) {
                        best = Some((score, candidate));
                    }
                }
                let hint = best.map_or_else(String::new, |(_, n)| format!("\nDid you mean \"{n}\"?"));
                return Err(Error::new(
                    ErrorKind::Catalog,
                    format!("Table Function with name {} does not exist!{hint}", call.name.name),
                ));
            }
            return Err(not_implemented(&format!("the table function {name}")));
        }
        if call.args.is_empty() || call.args.len() > 3 || call.args.iter().any(|a| !a.name.is_empty()) {
            return Err(not_implemented("this call of a range function"));
        }
        let mut arguments = Vec::with_capacity(call.args.len());
        for argument in &call.args {
            let mut binder = self.child_binder();
            binder.left_of_join = std::mem::take(&mut self.left_of_join);
            let bound = binder.bind_expression(&argument.expr);
            self.left_of_join = binder.left_of_join;
            arguments.push(bound?);
        }
        let mut values = Vec::with_capacity(call.args.len());
        let integral = arguments
            .iter()
            .all(|a| a.return_type.is_integral() || a.return_type.id() == LogicalTypeId::SqlNull);
        // `TableFunctionBinder`: the constant inputs of a table function are values when it is bound, so an input
        // that does not convert fails then, also under EXPLAIN
        if !integral && arguments.iter().all(BoundExpr::is_foldable) {
            for bound in &arguments {
                evaluate_scalar(bound)?;
            }
        }
        for bound in arguments {
            if !bound.is_foldable() || !integral {
                // what depends on the row around it, and dates: a list per row that unnests
                let select = parse_ast(&format!("SELECT unnest({function}) AS {name}"))?.remove(0);
                let ast::Statement::Select(select) = select else {
                    unreachable!("this text is a SELECT");
                };
                return self.bind_rewritten(&select, table_ref, &name);
            }
            let value = evaluate_scalar(&bound.cast_to(&LogicalType::BIGINT, false))?;
            values.push(value.as_i128());
        }
        // any NULL argument makes the range empty
        let (start, count, increment) = match values.iter().copied().collect::<Option<Vec<i128>>>() {
            Some(values) => range_parameters(&values, generate_series)?,
            None => (0, 0, 1),
        };
        let alias = if table_ref.alias.is_empty() {
            name.clone()
        } else {
            table_ref.alias.clone()
        };
        // `BindTableFunctionInternal`: aliases past the function's columns are ignored
        let mut names = vec![name];
        for (name, alias) in names.iter_mut().zip(&table_ref.column_name_alias) {
            name.clone_from(alias);
        }
        let table_index = self.generate_table_index();
        self.bind_context.add_binding(Binding {
            name_index: Default::default(),
            alias,
            schema: None,
            catalog: None,
            table_index,
            names,
            types: vec![LogicalType::BIGINT],
            row_id: None,
            virtual_columns: Vec::new(),
            generated: Vec::new(),
        });
        Ok(LogicalOperator::new(
            LogicalOperatorKind::Range {
                table_index,
                generate_series,
                start,
                increment,
                count,
            },
            vec![],
        ))
    }

    /// `Binder::Bind(ExpressionListRef)`: binds the rows of a VALUES list. With
    /// `expected_types`, every value is cast to its column's type; without, each column gets
    /// the type all its values can be cast to.
    fn bind_values(
        &mut self,
        rows: &[Vec<Expr>],
        expected_types: Option<&[LogicalType]>,
        defaults: &[Option<BoundExpr>],
    ) -> Result<(Vec<LogicalType>, Vec<Vec<BoundExpr>>)> {
        let column_count = rows.first().map_or(0, Vec::len);
        if rows.iter().any(|row| row.len() != column_count) {
            return Err(binder_error("VALUES lists must all be the same length"));
        }
        let mut bound = Vec::with_capacity(rows.len());
        for row in rows {
            let mut list = Vec::with_capacity(row.len());
            for (i, expr) in row.iter().enumerate() {
                let value = match (&expr.kind, expected_types) {
                    (ExprKind::Default, Some(types)) => defaults
                        .get(i)
                        .cloned()
                        .flatten()
                        .unwrap_or_else(|| BoundExpr::constant(Value::null(types[i].clone()))),
                    (ExprKind::Default, None) => {
                        return Err(binder_error("DEFAULT is not allowed here!"));
                    }
                    _ => self.bind_expression(expr)?,
                };
                list.push(value);
            }
            bound.push(list);
        }
        let types = match expected_types {
            Some(types) => types.to_vec(),
            None => {
                let mut types = vec![LogicalType::SQLNULL; column_count];
                for list in &bound {
                    for (ty, value) in types.iter_mut().zip(list) {
                        let next = expression_return_type(value);
                        *ty = try_max_logical_type(ty, &next).ok_or_else(|| {
                            Error::new(
                                ErrorKind::NotImplemented,
                                format!("Cannot combine types {ty} and {next} - an explicit cast is required"),
                            )
                        })?;
                    }
                }
                types.iter().map(normalize_type).collect()
            }
        };
        for list in &mut bound {
            for (value, ty) in list.iter_mut().zip(&types) {
                check_cast(&value.return_type, ty)?;
                *value = std::mem::replace(value, BoundExpr::constant(Value::sql_null())).cast_to(ty, false);
            }
        }
        Ok((types, bound))
    }

    /// `Binder::Bind(InsertStatement)`.
    /// Makes the CTEs of a statement visible, for what `bind` binds.
    pub(super) fn with_ctes<T>(&mut self, cte_map: &CteMap, bind: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let scope = self.ctes.len();
        for (name, cte) in &cte_map.0 {
            check_cte_reads(cte)?;
            self.ctes
                .push((name.clone(), Arc::new(cte.clone()), self.outer_contexts.len(), None));
        }
        let result = bind(self);
        self.ctes.truncate(scope);
        result
    }

    /// The target of an UPDATE or DELETE, with what it binds to: only a base table will do.
    pub(super) fn bind_write_target(
        &mut self,
        table_ref: &TableRef,
        error: &str,
    ) -> Result<(LogicalOperator, Arc<TableCatalogEntry>, ColumnBinding)> {
        if !matches!(table_ref.kind, TableRefKind::BaseTable { .. }) {
            return Err(binder_error(error));
        }
        self.binding_write_target = self.is_routed();
        self.binding_checked_name = true;
        let plan = self.bind_table_ref(table_ref);
        self.binding_write_target = false;
        self.binding_checked_name = false;
        let plan = plan?;
        let LogicalOperatorKind::Get { table, table_index, .. } = &plan.kind else {
            return Err(binder_error(error));
        };
        let table = table.clone();
        self.check_index_keys(&table)?;
        let row_id = ColumnBinding::new(*table_index, table.columns.len());
        Ok((plan, table, row_id))
    }

    /// `Binder::BindReturning`: the expressions over the rows a statement changed.
    pub(super) fn bind_returning(
        &mut self,
        plan: LogicalOperator,
        returning: &[Expr],
        table: &TableCatalogEntry,
        table_index: usize,
        alias: String,
    ) -> Result<BoundStatement> {
        self.bind_context = BindContext::default();
        // the generated columns too, computed from the stored ones the statement returns (not with
        // MERGE, whose `merge_action` comes after the stored columns)
        let logical = !table.generated.is_empty();
        if logical {
            let names = table.logical_columns().iter().map(|c| c.name.to_string()).collect();
            let mut binding = super::generated::table_binding(table, alias, table_index, names);
            self.name_entries_of_this_database(&mut binding, table);
            binding.schema = Some(table.schema.clone());
            // past the logical columns, and moved after the stored ones below
            binding.row_id =
                (self.returning_row_id && !self.merge_action_column).then(|| table.logical_columns().len());
            self.bind_context.add_binding(binding);
        } else {
            self.bind_context.add_binding(Binding {
                name_index: Default::default(),
                alias,
                // `schema.table.column` reads it too
                schema: Some(table.schema.clone()),
                catalog: None,
                table_index,
                names: table.columns.iter().map(|c| c.name.clone()).collect(),
                types: table.types(),
                row_id: self.returning_row_id.then_some(table.columns.len()),
                virtual_columns: Vec::new(),
                generated: Vec::new(),
            });
        }
        let excluded_star =
            |e: &Expr| matches!(&e.kind, ExprKind::Star(s) if s.relation_name.eq_ignore_ascii_case("excluded"));
        if returning.iter().any(excluded_star) {
            return Err(excluded_in_returning());
        }
        let list = self.expand_star_expressions(returning)?;
        if list.is_empty() {
            return Err(binder_error("RETURNING list is empty!"));
        }
        // `VerifyNotExcluded`
        for expr in &list {
            let mut excluded = false;
            let mut subquery = false;
            visit_expr_mut(&mut expr.clone(), &mut |e| {
                subquery |= matches!(e.kind, ExprKind::Subquery { .. });
                if let ExprKind::ColumnRef(names) = &e.kind
                    && names.len() > 1
                    && names[names.len() - 2].eq_ignore_ascii_case("excluded")
                {
                    excluded = true;
                }
            });
            if excluded {
                return Err(excluded_in_returning());
            }
            // `ReturningBinder::BindExpression`
            if subquery {
                return Err(binder_error("SUBQUERY is not supported in returning statements"));
            }
        }
        let names: Vec<String> = list.iter().map(expression_name).collect();
        if self.merge_action_column {
            // a virtual column: `*` left it out. Past the logical columns, if the binding has those.
            let columns = if logical {
                table.logical_columns().len()
            } else {
                table.columns.len()
            };
            let mut hidden: Vec<String> = (0..columns).map(|i| format!("\u{1}{i}")).collect();
            hidden.push("merge_action".to_string());
            let mut types = vec![LogicalType::SQLNULL; columns];
            types.push(LogicalType::VARCHAR);
            self.bind_context.add_binding(Binding {
                name_index: Default::default(),
                alias: "\u{1}merge".to_string(),
                schema: None,
                catalog: None,
                table_index,
                names: hidden,
                types,
                row_id: None,
                virtual_columns: Vec::new(),
                generated: Vec::new(),
            });
        }
        let mut expressions = list
            .iter()
            .map(|e| self.bind_expression(e))
            .collect::<Result<Vec<_>>>()?;
        if logical {
            // a stored column by its position among the stored ones, which is what the statement returns
            let columns = table.logical_columns();
            let stored: Vec<Option<usize>> = columns
                .iter()
                .scan(0, |next, c| {
                    Some(c.generated.is_none().then(|| {
                        *next += 1;
                        *next - 1
                    }))
                })
                .collect();
            let row_id = columns.len();
            for e in &mut expressions {
                e.walk_mut(&mut |e| {
                    if let BoundExprKind::ColumnRef { binding, depth: 0 } = &mut e.kind
                        && binding.table_index == table_index
                    {
                        if binding.column_index == row_id {
                            binding.column_index = table.columns.len();
                        } else if let Some(Some(position)) = stored.get(binding.column_index) {
                            binding.column_index = *position;
                        }
                    }
                });
            }
        }
        let types: Vec<LogicalType> = expressions.iter().map(|e| e.return_type.clone()).collect();
        let plan = LogicalOperator::new(
            LogicalOperatorKind::Projection {
                table_index: self.generate_table_index(),
                expressions,
            },
            vec![plan],
        );
        let column_aliases = names.iter().cloned().zip(0..).collect();
        Ok(BoundStatement {
            plan,
            names,
            types,
            column_aliases,
            return_type: StatementReturnType::QueryResult,
        })
    }

    fn changed_rows(plan: LogicalOperator) -> BoundStatement {
        BoundStatement {
            plan,
            names: vec!["Count".to_string()],
            types: vec![LogicalType::BIGINT],
            column_aliases: Vec::new(),
            return_type: StatementReturnType::ChangedRows,
        }
    }

    /// The alias of the target of an UPDATE or DELETE.
    pub(super) fn write_alias(table_ref: &TableRef, table: &TableCatalogEntry) -> String {
        if table_ref.alias.is_empty() {
            table.name.clone()
        } else {
            table_ref.alias.clone()
        }
    }

    /// `Binder::Bind(DeleteStatement)`.
    pub(super) fn bind_delete(&mut self, delete: &DeleteStatement) -> Result<BoundStatement> {
        self.with_ctes(&delete.cte_map, |binder| {
            let (mut plan, table, row_id) =
                binder.bind_write_target(&delete.table, "Can only delete from base table")?;
            for using in &delete.using {
                let mut context = std::mem::take(&mut binder.bind_context);
                let right = binder.bind_table_ref(using)?;
                context.add_context(std::mem::take(&mut binder.bind_context));
                binder.bind_context = context;
                plan = LogicalOperator::new(LogicalOperatorKind::CrossProduct, vec![plan, right]);
            }
            if let Some(condition) = &delete.condition {
                let condition = binder.bind_expression(condition)?.cast_to(&LogicalType::BOOLEAN, false);
                plan = LogicalOperator::new(
                    LogicalOperatorKind::Filter {
                        expressions: vec![condition],
                    },
                    vec![plan],
                );
            }
            // `Binder::Bind(DeleteStatement)`: the delete reads the row id from its source, which it has as one of its
            // expressions
            let table_index = binder.generate_table_index();
            let returning = !delete.returning.is_empty();
            let plan = LogicalOperator::new(
                LogicalOperatorKind::Delete {
                    table: table.clone(),
                    table_index,
                    returning,
                    row_id: Box::new(BoundExpr::column_ref(row_id, LogicalType::BIGINT, "rowid")),
                },
                vec![plan],
            );
            if returning {
                let alias = Self::write_alias(&delete.table, &table);
                // `rowid` is a virtual column a DELETE can return
                binder.returning_row_id = true;
                let result = binder.bind_returning(plan, &delete.returning, &table, table_index, alias);
                binder.returning_row_id = false;
                return result;
            }
            Ok(Self::changed_rows(plan))
        })
    }

    /// `Binder::Bind(UpdateStatement)`.
    pub(super) fn bind_update(&mut self, update: &UpdateStatement) -> Result<BoundStatement> {
        self.with_ctes(&update.cte_map, |binder| {
            let (mut plan, table, row_id) = binder.bind_write_target(&update.table, "Can only update base table")?;
            binder.note_default_sequences(&table)?;
            // the defaults of a table of a nested schema are bound in that schema
            if table.schema.contains(crate::catalog::SCHEMA_PATH_SEPARATOR) && binder.search_schema.is_none() {
                binder.search_schema = Some(table.schema.clone());
            }
            if let Some(from) = &update.from_table {
                let mut context = std::mem::take(&mut binder.bind_context);
                let right = binder.bind_table_ref(from)?;
                context.add_context(std::mem::take(&mut binder.bind_context));
                binder.bind_context = context;
                plan = LogicalOperator::new(LogicalOperatorKind::CrossProduct, vec![plan, right]);
            }
            let info = &update.set_info;
            if let Some(condition) = &info.condition {
                let condition = binder.bind_expression(condition)?.cast_to(&LogicalType::BOOLEAN, false);
                plan = LogicalOperator::new(
                    LogicalOperatorKind::Filter {
                        expressions: vec![condition],
                    },
                    vec![plan],
                );
            }
            let mut columns = Vec::with_capacity(info.columns.len());
            let mut expressions = Vec::with_capacity(info.columns.len() + 1);
            for (name, value) in info.columns.iter().zip(&info.expressions) {
                if table.is_generated(name) {
                    return Err(binder_error(format!(
                        "Cant update column \"{name}\" because it is a generated column!"
                    )));
                }
                let Some(index) = table.column_index(name) else {
                    return Err(binder_error(format!(
                        "Referenced update column {name} not found in table!\n{}",
                        candidates_message(
                            &top_n_strings(
                                table
                                    .columns
                                    .iter()
                                    .map(|c| (c.name.clone(), similarity_rating(&c.name, name)))
                                    .collect()
                            ),
                            "Candidate bindings"
                        )
                    )));
                };
                if columns.contains(&index) {
                    return Err(binder_error(format!("Multiple assignments to same column \"{name}\"")));
                }
                columns.push(index);
                let column = &table.columns[index];
                let bound = if matches!(value.kind, ExprKind::Default) {
                    match &column.default_value {
                        Some(default) => default.clone(),
                        None => BoundExpr::constant(Value::null(column.ty.clone())),
                    }
                } else {
                    // `UpdateBinder`
                    let errors = (
                        std::mem::replace(&mut binder.window_error, "window functions are not allowed in UPDATE"),
                        std::mem::replace(
                            &mut binder.aggregate_error,
                            "aggregate functions are not allowed in UPDATE",
                        ),
                    );
                    let bound = binder.bind_expression(value);
                    (binder.window_error, binder.aggregate_error) = errors;
                    bound?
                };
                expressions.push(checked_cast(bound, &column.ty)?);
            }
            expressions.push(BoundExpr::column_ref(row_id, LogicalType::BIGINT, "rowid"));
            let projection = LogicalOperator::new(
                LogicalOperatorKind::Projection {
                    table_index: binder.generate_table_index(),
                    expressions,
                },
                vec![plan],
            );
            let table_index = binder.generate_table_index();
            let returning = !update.returning.is_empty();
            let plan = LogicalOperator::new(
                LogicalOperatorKind::Update {
                    table: table.clone(),
                    table_index,
                    columns,
                    returning,
                },
                vec![projection],
            );
            if returning {
                let alias = Self::write_alias(&update.table, &table);
                return binder.bind_returning(plan, &update.returning, &table, table_index, alias);
            }
            Ok(Self::changed_rows(plan))
        })
    }

    /// `Binder::BindNode(InsertQueryNode)`.
    pub(super) fn bind_insert(&mut self, insert: &InsertStatement) -> Result<BoundStatement> {
        self.with_ctes(&insert.cte_map, |binder| binder.bind_insert_body(insert))
    }

    fn bind_insert_body(&mut self, insert: &InsertStatement) -> Result<BoundStatement> {
        let table = self
            .catalog
            .get_table(self.schema_of(&insert.table)?.as_deref(), &insert.table.name)?;
        self.check_index_keys(&table)?;
        self.note_default_sequences(&table)?;
        // the defaults of a table of a nested schema are bound in that schema
        if table.schema.contains(crate::catalog::SCHEMA_PATH_SEPARATOR) && self.search_schema.is_none() {
            self.search_schema = Some(table.schema.clone());
        }
        if insert.by_name {
            // the columns are the names of the query
            let InsertValues::Select(select) = &insert.values else {
                return Err(binder_error(
                    "INSERT BY NAME cannot be combined with with DEFAULT VALUES",
                ));
            };
            if values_list(select).is_some() {
                return Err(binder_error(
                    "INSERT BY NAME can only be used when inserting from a SELECT statement",
                ));
            }
            if !insert.columns.is_empty() {
                return Err(binder_error(
                    "INSERT BY NAME cannot be combined with an explicit column list",
                ));
            }
            let mut binder = self.child_binder();
            let names = binder.bind_select_statement(select)?.names;
            let mut by_position = insert.clone();
            by_position.by_name = false;
            by_position.columns = names;
            return self.bind_insert_body(&by_position);
        }
        let on_conflict = insert
            .on_conflict
            .as_ref()
            .map(|info| self.bind_on_conflict(insert, info, &table))
            .transpose()?;
        // BindInsertColumnList: which table column each inserted column fills
        let mut expected_types = Vec::new();
        let mut column_index_map: Vec<Option<usize>>;
        if insert.columns.is_empty() {
            expected_types = table.types();
            column_index_map = (0..table.columns.len()).map(Some).collect();
        } else {
            let mut named = Vec::new();
            for (i, name) in insert.columns.iter().enumerate() {
                if insert.columns[..i].iter().any(|n| n.eq_ignore_ascii_case(name)) {
                    return Err(binder_error(format!(
                        "Duplicate column name {} in INSERT",
                        sql_quoted_identifier(name)
                    )));
                }
                if table.is_generated(name) {
                    return Err(binder_error("Cannot insert into a generated column"));
                }
                let Some(index) = table.column_index(name) else {
                    return Err(binder_error(format!(
                        "Table {} does not have a column with name {}",
                        sql_quoted_identifier(&table.name),
                        sql_quoted_identifier(name)
                    )));
                };
                expected_types.push(table.columns[index].ty.clone());
                named.push(index);
            }
            column_index_map = vec![None; table.columns.len()];
            for (position, &index) in named.iter().enumerate() {
                column_index_map[index] = Some(position);
            }
        }
        let columns_provided = !insert.columns.is_empty();
        let mismatch = |expected: usize, supplied: usize| {
            binder_error(if columns_provided {
                format!(
                    "Column name/value mismatch for insert on {}: expected {expected} columns but {supplied} values \
                     were supplied",
                    sql_quoted_identifier(&table.name)
                )
            } else {
                format!(
                    "table {} has {expected} columns but {supplied} values were supplied",
                    sql_quoted_identifier(&table.name)
                )
            })
        };
        let source = match &insert.values {
            InsertValues::DefaultValues => {
                // a single row of defaults
                column_index_map = vec![None; table.columns.len()];
                let table_index = self.generate_table_index();
                LogicalOperator::new(LogicalOperatorKind::DummyScan { table_index }, vec![])
            }
            InsertValues::Select(select) => match values_list(select) {
                Some(rows) => {
                    if let Some(row) = rows.first()
                        && row.len() != expected_types.len()
                    {
                        return Err(mismatch(expected_types.len(), row.len()));
                    }
                    let defaults: Vec<Option<BoundExpr>> = if insert.columns.is_empty() {
                        table.columns.iter().map(|c| c.default_value.clone()).collect()
                    } else {
                        insert
                            .columns
                            .iter()
                            .map(|name| {
                                table
                                    .column_index(name)
                                    .and_then(|i| table.columns[i].default_value.clone())
                            })
                            .collect()
                    };
                    // `InsertBinder`
                    let errors = (
                        std::mem::replace(
                            &mut self.window_error,
                            "INSERT statement cannot contain window functions!",
                        ),
                        std::mem::replace(&mut self.aggregate_error, "INSERT statement cannot contain aggregates!"),
                    );
                    let bound = self.bind_values(rows, Some(&expected_types), &defaults);
                    (self.window_error, self.aggregate_error) = errors;
                    let (types, expressions) = bound?;
                    let table_index = self.generate_table_index();
                    LogicalOperator::new(
                        LogicalOperatorKind::ExpressionGet {
                            table_index,
                            types,
                            expressions: expressions.into(),
                            function: None,
                            volatile: false,
                            materialized: false,
                            catalog_scan: None,
                            call: None,
                            pruned: None,
                        },
                        vec![],
                    )
                }
                None => {
                    let mut binder = self.child_binder();
                    let bound = binder.bind_select_statement(select)?;
                    self.next_table_index = binder.next_table_index;
                    if bound.types.len() != expected_types.len() {
                        return Err(mismatch(expected_types.len(), bound.types.len()));
                    }
                    // `ResolveInputProjection`: a projection of the query is only inlined when it
                    // forwards columns; otherwise the casts go in a projection of their own
                    let plan = self.resolve_input_projection(bound.plan, &bound.types, &expected_types);
                    // cast the query's columns to the column types, each cast where its column is in the query
                    let locations = select_list_locations(select);
                    self.cast_logical_operator_to_types(&bound.types, &expected_types, plan, &locations)?
                }
            },
        };
        let table_index = self.generate_table_index();
        let plan = LogicalOperator::new(
            LogicalOperatorKind::Insert {
                table: table.clone(),
                column_index_map,
                table_index,
                returning: !insert.returning.is_empty(),
                on_conflict: on_conflict.map(Box::new),
            },
            vec![source],
        );
        if !insert.returning.is_empty() {
            let alias = insert.table_alias.clone().unwrap_or_else(|| table.name.clone());
            return self.bind_returning(plan, &insert.returning, &table, table_index, alias);
        }
        Ok(BoundStatement {
            plan,
            names: vec!["Count".to_string()],
            types: vec![LogicalType::BIGINT],
            column_aliases: Vec::new(),
            return_type: StatementReturnType::ChangedRows,
        })
    }

    /// `Binder::ResolveInputProjection`, of where the casts of an INSERT go: a projection at the root
    /// that computes more than column references gets a projection of its columns on top.
    fn resolve_input_projection(
        &mut self,
        op: LogicalOperator,
        source_types: &[LogicalType],
        target_types: &[LogicalType],
    ) -> LogicalOperator {
        let LogicalOperatorKind::Projection { expressions, .. } = &op.kind else {
            return op;
        };
        let inlinable = expressions
            .iter()
            .all(|e| matches!(e.kind, BoundExprKind::ColumnRef { .. }));
        if inlinable || source_types == target_types {
            return op;
        }
        let expressions = op
            .column_bindings()
            .into_iter()
            .zip(source_types)
            .map(|(binding, ty)| BoundExpr::column_ref(binding, ty.clone(), String::new()))
            .collect();
        let table_index = self.generate_table_index();
        LogicalOperator::new(
            LogicalOperatorKind::Projection {
                table_index,
                expressions,
            },
            vec![op],
        )
    }

    /// `Binder::CastLogicalOperatorToTypes`: casts inside a projection at the root of the plan,
    /// or else pushes a new projection to hold the casts.
    /// `locations` are where the columns are in the query, if known, which the casts keep (`AddCastToType`).
    fn cast_logical_operator_to_types(
        &mut self,
        source_types: &[LogicalType],
        target_types: &[LogicalType],
        mut op: LogicalOperator,
        locations: &[pintaildb_parser::ast::QueryLocation],
    ) -> Result<LogicalOperator> {
        let locate = |mut cast: BoundExpr, index: usize| {
            if let BoundExprKind::Cast { location, .. } = &mut cast.kind
                && let Some(known) = locations.get(index)
            {
                *location = *known;
            }
            cast
        };
        for (source, target) in source_types.iter().zip(target_types) {
            check_cast(source, target)?;
        }
        if source_types == target_types {
            return Ok(op);
        }
        if let LogicalOperatorKind::Projection { expressions, .. } = &mut op.kind {
            for (index, (expr, target)) in expressions.iter_mut().zip(target_types).enumerate() {
                let cast = std::mem::replace(expr, BoundExpr::constant(Value::sql_null())).cast_to(target, false);
                *expr = locate(cast, index);
            }
            return Ok(op);
        }
        // found a non-projection operator: push a new projection containing the casts
        let expressions = op
            .column_bindings()
            .into_iter()
            .zip(source_types.iter().zip(target_types))
            .enumerate()
            .map(|(index, (binding, (source, target)))| {
                locate(
                    BoundExpr::column_ref(binding, source.clone(), String::new()).cast_to(target, false),
                    index,
                )
            })
            .collect();
        let table_index = self.generate_table_index();
        Ok(LogicalOperator::new(
            LogicalOperatorKind::Projection {
                table_index,
                expressions,
            },
            vec![op],
        ))
    }

    /// `Binder::BindCreateTableInfo`.
    /// Binds a table of a database file, whose types are known. `search_schema` is where its names
    /// are looked up, as C++ binds them in the schema of the table.
    pub fn bind_stored_table(&mut self, info: &CreateTableInfo, search_schema: &str) -> Result<LogicalOperator> {
        self.search_schema = Some(search_schema.to_string());
        self.loading = true;
        self.bind_create_table(info).map(|bound| bound.plan)
    }

    /// What a table of a file being opened says as `expression`, which was bound to `bound`. Where that failed, as what
    /// it names is gone or was only found along the search path of who made the table, the C++ baseline opens the file
    /// all the same, as it binds the expression only when a statement needs it. So this is an expression that fails when
    /// it is evaluated; a checkpoint writes what was parsed.
    pub(super) fn or_unresolved(
        &self,
        bound: Result<BoundExpr>,
        expression: &Expr,
        ty: &LogicalType,
    ) -> Result<BoundExpr> {
        let error = match bound {
            Err(error) if self.loading => error,
            bound => return bound,
        };
        let functions = crate::function::BuiltinFunctions::get();
        let set = functions.scalar("error").expect("a function of its own");
        let message = format!("Cannot evaluate \"{expression}\", which the table has: {error}");
        let message = vec![BoundExpr::constant(Value::varchar(message))];
        let mut unresolved = crate::function::binder::bind_scalar_function(set, message, false, &|_| None)?;
        unresolved.return_type = ty.clone();
        Ok(unresolved)
    }

    pub(super) fn bind_create_table(&mut self, info: &CreateTableInfo) -> Result<BoundStatement> {
        // `Catalog::SupportsCreateTable`
        let unsupported = if !info.partition_keys.is_empty() {
            Some("PARTITIONED BY")
        } else if !info.sort_keys.is_empty() {
            Some("SORTED BY")
        } else if !info.options.is_empty() {
            Some("WITH clause")
        } else {
            None
        };
        if let Some(clause) = unsupported {
            return Err(Error::new(
                ErrorKind::Catalog,
                format!("{clause} is not supported for tables in a pintaildb catalog"),
            ));
        }
        if !info.temporary
            && info
                .name
                .qualification
                .first()
                .is_some_and(|first| first.eq_ignore_ascii_case(TEMP_SCHEMA))
        {
            return Err(Error::new(
                ErrorKind::Parser,
                format!("Only TEMPORARY table names can use the \"{TEMP_SCHEMA}\" catalog"),
            ));
        }
        let schema_name = match info.temporary {
            true => Some(TEMP_SCHEMA.to_string()),
            false => self.schema_of(&info.name)?,
        };
        let schema = self.catalog.schema_for(schema_name.as_deref())?;
        // the names of a table of a nested schema are looked up in that schema
        if schema.path.len() > 1 && self.search_schema.is_none() {
            self.search_schema = Some(schema.ident());
        }
        let on_conflict = match info.on_conflict {
            AstConflict::Error => OnCreateConflict::Error,
            AstConflict::Ignore => OnCreateConflict::Ignore,
            AstConflict::Replace => OnCreateConflict::Replace,
        };
        if let Some(query) = &info.query {
            return self.bind_create_table_as(info, query, schema, on_conflict);
        }
        // the types, defaults and constraints are the table's, which finds them in its database when it is read back
        if self.is_routed() && self.search_schema.is_none() {
            self.search_schema = Some(schema.ident());
        }
        let mut columns = Vec::with_capacity(info.columns.len());
        let mut type_dependencies = Vec::new();
        self.take_used_types();
        for (position, column) in info.columns.iter().enumerate() {
            if info.columns[..position]
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&column.name))
            {
                return Err(Error::new(
                    ErrorKind::Catalog,
                    format!(
                        "Column with name {} already exists!",
                        sql_quoted_identifier(&column.name)
                    ),
                ));
            }
            if column.generated.is_some() {
                if column.compression.is_some() {
                    return Err(binder_error(format!(
                        "Can't set a compression type on generated column {}, generated columns are not stored",
                        sql_quoted_identifier(&column.name)
                    )));
                }
                continue;
            }
            let Some(ty) = &column.column_type else {
                return Err(not_implemented("columns without a type"));
            };
            let mut definition = ColumnDefinition::new(column.name.clone(), self.bind_type(ty)?);
            type_dependencies.extend(self.take_used_types().into_iter().map(|t| (column.name.clone(), t)));
            definition.compression = self.column_compression(column, &definition.ty)?;
            if let Some(default) = &column.default_value {
                // `Binder::BindCreateTableInfo`: a stored DEFAULT can't refer to parameters
                // (unnamed `?` parameters are found missing before binding, as in C++)
                let mut named = false;
                pintaildb_parser::transformer::visit_expr_mut(&mut default.clone(), &mut |e: &mut Expr| {
                    named |= matches!(&e.kind, ExprKind::Parameter(id) if !id.chars().all(|c| c.is_ascii_digit()));
                });
                if named {
                    return Err(binder_error("DEFAULT values cannot contain parameters"));
                }
                if !self.loading {
                    super::generated::no_positions(default, "DEFAULT value cannot contain positional references")?;
                    super::generated::no_subqueries_in_default(default)?;
                }
                let mut binder = Binder::new(self.catalog);
                binder.aggregate_error = "DEFAULT value cannot contain aggregates!";
                binder.search_schema = self.search_schema.clone();
                // the sequences of `nextval` are those of the statement's databases
                binder.session = self.session.clone();
                let bound = (binder.bind_expression(default)).and_then(|bound| checked_cast(bound, &definition.ty));
                definition.default_value = Some(self.or_unresolved(bound, default, &definition.ty)?);
                definition.default_text = Some(default.to_string());
            }
            columns.push(definition);
        }
        let generated = self.bind_generated_columns(&info.name.name, &info.columns, &columns)?;
        if columns.is_empty() {
            return Err(binder_error(
                "Creating a table without physical (non-generated) columns is not supported",
            ));
        }
        let physical = CreateTableInfo {
            columns: info.columns.iter().filter(|c| c.generated.is_none()).cloned().collect(),
            constraints: physical_constraints(info)?,
            ..info.clone()
        };
        let constraints = self.bind_table_constraints(&physical, &mut columns, &schema)?;
        if !info.temporary {
            for column in &columns {
                self.catalog.check_column_type(&column.ty)?;
            }
        }
        let plan = LogicalOperator::new(
            LogicalOperatorKind::CreateTable {
                schema,
                name: info.name.name.clone(),
                columns,
                generated,
                constraints,
                on_conflict,
                type_dependencies,
            },
            vec![],
        );
        Ok(BoundStatement {
            plan,
            names: vec!["Count".to_string()],
            types: vec![LogicalType::BIGINT],
            column_aliases: Vec::new(),
            return_type: StatementReturnType::Nothing,
        })
    }

    /// CREATE TABLE ... AS: the columns come from the query, with the names listed if any.
    fn bind_create_table_as(
        &mut self,
        info: &CreateTableInfo,
        query: &SelectStatement,
        schema: Arc<SchemaCatalogEntry>,
        on_conflict: OnCreateConflict,
    ) -> Result<BoundStatement> {
        if !info.constraints.is_empty() {
            return Err(not_implemented("table constraints"));
        }
        // the conflict is checked before the query runs
        if let Some(existing) = schema.get_entry(&info.name.name) {
            match on_conflict {
                OnCreateConflict::Error => {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!(
                            "{} with name \"{}\" already exists!",
                            existing.type_name(),
                            info.name.name
                        ),
                    ));
                }
                OnCreateConflict::Ignore => {
                    let plan = LogicalOperator::new(
                        LogicalOperatorKind::CreateTable {
                            schema,
                            name: info.name.name.clone(),
                            columns: Vec::new(),
                            generated: Vec::new(),
                            constraints: Vec::new(),
                            on_conflict,
                            type_dependencies: Vec::new(),
                        },
                        vec![],
                    );
                    return Ok(BoundStatement {
                        plan,
                        names: vec!["Count".to_string()],
                        types: vec![LogicalType::BIGINT],
                        column_aliases: Vec::new(),
                        return_type: StatementReturnType::ChangedRows,
                    });
                }
                OnCreateConflict::Replace => {}
            }
        }
        let mut binder = self.child_binder();
        let bound = binder.bind_select_statement(query)?;
        // what flattens subqueries later takes its table indexes from here
        self.next_table_index = binder.next_table_index;
        if info.columns.len() > bound.types.len() {
            return Err(binder_error("Target table has more column names than query result."));
        }
        let mut columns: Vec<ColumnDefinition> = Vec::with_capacity(bound.names.len());
        // `ColumnList::SetAllowDuplicates`: without target names, a name taken becomes `name_1`, ...
        let allow_duplicates = info.columns.is_empty();
        let taken =
            |columns: &[ColumnDefinition], name: &str| columns.iter().any(|c| c.name.eq_ignore_ascii_case(name));
        for (i, (name, ty)) in bound.names.iter().zip(&bound.types).enumerate() {
            let mut name = info.columns.get(i).map_or(name, |c| &c.name).clone();
            if allow_duplicates {
                let base = name.clone();
                let mut index = 1;
                while taken(&columns, &name) {
                    name = format!("{base}_{index}");
                    index += 1;
                }
            } else if taken(&columns, &name) {
                return Err(Error::new(
                    ErrorKind::Catalog,
                    format!("Column with name {} already exists!", sql_quoted_identifier(&name)),
                ));
            }
            let name = &name;
            // a column of untyped NULLs becomes an INTEGER column
            let ty = if ty.id() == LogicalTypeId::SqlNull {
                LogicalType::INTEGER
            } else {
                ty.clone()
            };
            columns.push(ColumnDefinition::new(name.clone(), ty));
        }
        if !info.temporary {
            for column in &columns {
                self.catalog.check_column_type(&column.ty)?;
            }
        }
        let plan = LogicalOperator::new(
            LogicalOperatorKind::CreateTableAs {
                schema,
                name: info.name.name.clone(),
                columns,
                on_conflict,
            },
            vec![bound.plan],
        );
        Ok(BoundStatement {
            plan,
            names: vec!["Count".to_string()],
            types: vec![LogicalType::BIGINT],
            column_aliases: Vec::new(),
            return_type: StatementReturnType::ChangedRows,
        })
    }
}

/// Fails like the C++ baseline would for a cast that is not implemented here yet.
/// `LogicalSample` (the physical plan refuses a BERNOULLI sample of a count: `execution::check_plan`).
fn bind_sample(options: &ast::SampleOptions, plan: LogicalOperator) -> Result<LogicalOperator> {
    Ok(LogicalOperator::new(
        LogicalOperatorKind::Sample {
            options: options.clone(),
        },
        vec![plan],
    ))
}

/// The type of a column of a set operation whose children give it `left` and `right`.
fn set_operation_type(left: &LogicalType, right: &LogicalType) -> Result<LogicalType> {
    if crate::function::aggregates::states_conflict(left, right) {
        return Err(states_error(left, right));
    }
    Ok(force_max_logical_type(left, right))
}

/// The error of `TryCombineStateTypes` for states that don't go together.
fn states_error(left: &LogicalType, right: &LogicalType) -> pintaildb_common::Error {
    use pintaildb_common::{Error, ErrorKind};
    if let (Some((name, _, arguments, _)), Some((of, _, others, _))) =
        (left.aggregate_state_info(), right.aggregate_state_info())
        && name == of
        && left.aggregate_state_orders() == right.aggregate_state_orders()
        // (types that differ in their collations are equal)
        && arguments == others
    {
        return Error::new(
            ErrorKind::MismatchType,
            "Cannot cast an aggregate state to a state of the same aggregate that was created with different collations",
        );
    }
    crate::function::aggregates::other_aggregate()
}

fn check_cast(from: &LogicalType, to: &LogicalType) -> Result<()> {
    if !crate::function::aggregates::is_state_cast(from, to) {
        // (states that earlier versions saved have an error of their own)
        return Err(match crate::function::aggregates::check_state_cast(from, to) {
            Err(error) if error.kind == pintaildb_common::ErrorKind::Conversion => error,
            _ => states_error(from, to),
        });
    }
    if crate::function::cast::has_cast(from, to) {
        Ok(())
    } else {
        Err(crate::unported(format!("casting {from} to {to}")))
    }
}

/// The name of an UNNEST the binder writes for one level of a deeper one, which may sit inside another.
pub(super) const UNNEST_LEVEL: &str = "__unnest_level";

/// How many levels of lists, then of structs, an UNNEST of `ty` that goes `max_depth` deep takes apart.
pub(super) fn unnest_depths(ty: &LogicalType, max_depth: usize) -> (usize, usize) {
    if ty.id() == LogicalTypeId::SqlNull {
        return (1, 0);
    }
    let mut ty = ty.clone();
    let mut lists = 0;
    while matches!(ty.id(), LogicalTypeId::List | LogicalTypeId::Array) {
        ty = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
        lists += 1;
        if lists >= max_depth {
            break;
        }
    }
    let structs = if matches!(ty.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple) {
        max_depth - lists
    } else {
        0
    };
    (lists, structs)
}

/// The table functions of C++ (the core and the json, parquet and icu extensions). A name outside
/// this list is unknown to C++ as well, not merely unported.
pub(super) const CPP_TABLE_FUNCTIONS: &[&str] = &[
    "add_grammar_extension",
    "arrow_scan",
    "arrow_scan_dumb",
    "check_peg_parser",
    "checkpoint",
    "create_external_resource",
    "deregister_external_resource",
    "destroy_external_resource",
    "disable_logging",
    "disable_peg_parser",
    "disable_profiling",
    "pintaildb_approx_database_count",
    "pintaildb_available_metrics",
    "pintaildb_columns",
    "pintaildb_connection_count",
    "pintaildb_constraints",
    "pintaildb_coordinate_systems",
    "pintaildb_damaged_rows",
    "pintaildb_databases",
    "pintaildb_dependencies",
    "pintaildb_dialects",
    "pintaildb_eviction_queues",
    "pintaildb_extension_repositories",
    "pintaildb_extensions",
    "pintaildb_external_file_cache",
    "pintaildb_external_resource_types",
    "pintaildb_external_resources",
    "pintaildb_functions",
    "pintaildb_grammar_extensions",
    "pintaildb_indexes",
    "pintaildb_keywords",
    "pintaildb_live_query_metrics",
    "pintaildb_log_contexts",
    "pintaildb_logs",
    "pintaildb_memory",
    "pintaildb_optimizers",
    "pintaildb_prepared_statements",
    "pintaildb_remote_block_cache",
    "pintaildb_schemas",
    "pintaildb_secret_type_parameters",
    "pintaildb_secret_types",
    "pintaildb_secrets",
    "pintaildb_sequences",
    "pintaildb_settings",
    "pintaildb_table_sample",
    "pintaildb_tables",
    "pintaildb_temporary_files",
    "pintaildb_triggers",
    "pintaildb_types",
    "pintaildb_variables",
    "pintaildb_views",
    "enable_logging",
    "enable_peg_parser",
    "enable_profiling",
    "force_checkpoint",
    "generate_series",
    "glob",
    "icu_calendar_names",
    "json_each",
    "json_execute_serialized_sql",
    "json_tree",
    "parquet_bloom_probe",
    "parquet_file_metadata",
    "parquet_full_metadata",
    "parquet_kv_metadata",
    "parquet_metadata",
    "parquet_page_index",
    "parquet_scan",
    "parquet_schema",
    "pg_timezone_names",
    "pragma_collations",
    "pragma_database_size",
    "pragma_metadata_info",
    "pragma_platform",
    "pragma_show",
    "pragma_storage_info",
    "pragma_table_info",
    "pragma_user_agent",
    "pragma_version",
    "query",
    "query_table",
    "range",
    "read_blob",
    "read_csv",
    "read_csv_auto",
    "read_pintaildb",
    "read_json",
    "read_json_auto",
    "read_json_objects",
    "read_json_objects_auto",
    "read_ndjson",
    "read_ndjson_auto",
    "read_ndjson_objects",
    "read_parquet",
    "read_single_csv_file",
    "read_single_json_file",
    "read_single_parquet_file",
    "read_text",
    "register_external_resource",
    "register_external_resource_type",
    "remove_grammar_extension",
    "repeat",
    "repeat_row",
    "seq_scan",
    "sniff_csv",
    "sql_auto_complete",
    "summary",
    "test_all_types",
    "test_vector_types",
    "truncate_pintaildb_logs",
    "unnest",
    "which_secret",
];

/// Rows a table function computed while binding: EXPLAIN shows them as a scan of `name`.
fn table_function_rows(mut op: LogicalOperator, name: &str) -> LogicalOperator {
    if let LogicalOperatorKind::ExpressionGet { function, .. } = &mut op.kind {
        *function = Some(name.to_lowercase());
    }
    op
}

impl Binder<'_> {
    /// `VerifyCompressionType`: the method `USING COMPRESSION` names for a column of a new table, if one, which the
    /// database's storage version has and which can store the column's type.
    pub(super) fn column_compression(&self, column: &ast::ColumnDefinition, ty: &LogicalType) -> Result<Option<u8>> {
        use crate::storage::compression::{compression_availability, compression_of_name, compression_supports};
        let Some(name) = column.compression else {
            return Ok(None);
        };
        // the parser gives none other, but a damaged file can
        let compression = compression_of_name(name)
            .ok_or_else(|| binder_error(format!("Unrecognized option for column compression: '{name}'")))?;
        if let Err(deprecated) = compression_availability(compression, self.catalog.storage_version()) {
            return Err(binder_error(if deprecated {
                format!(
                    "Can't compress using user-provided compression type '{name}', that type is deprecated and only \
                     has decompress support"
                )
            } else {
                format!("Can't compress using user-provided compression type '{name}', that type is not available yet")
            }));
        }
        let physical = ty.physical_type();
        if !compression_supports(compression, physical) {
            return Err(binder_error(format!(
                "Can't compress column {} with type '{ty}' (physical: {}) using compression type '{name}'",
                sql_quoted_identifier(&column.name),
                physical.name()
            )));
        }
        Ok(Some(compression))
    }
}

/// `BoundSubqueryExpression::IsVolatile`: volatile, also through what the plans of its subqueries compute.
fn volatile_with_subqueries(expr: &BoundExpr) -> bool {
    fn plan_is_volatile(op: &LogicalOperator) -> bool {
        let mut probe = LogicalOperator::new(op.kind.clone(), Vec::new());
        probe.expressions_mut().into_iter().any(|e| volatile_with_subqueries(e))
            || op.children.iter().any(plan_is_volatile)
    }
    if expr.is_volatile() {
        return true;
    }
    if let BoundExprKind::Subquery { subquery, .. } = &expr.kind
        && plan_is_volatile(&subquery.plan)
    {
        return true;
    }
    expr.children().into_iter().any(volatile_with_subqueries)
}

/// Where the columns of a SELECT are in the query, in order; none for a query whose columns its select list doesn't
/// spell out one by one (a star, a set operation).
fn select_list_locations(select: &SelectStatement) -> Vec<pintaildb_parser::ast::QueryLocation> {
    match &select.node.kind {
        pintaildb_parser::ast::QueryNodeKind::Select(node)
            if !node
                .select_list
                .iter()
                .any(|expr| matches!(expr.kind, ExprKind::Star(_))) =>
        {
            node.select_list.iter().map(|expr| expr.location).collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;

    fn bind(catalog: &Catalog, sql: &str) -> Result<BoundStatement> {
        let select = super::super::table_functions::parse_select(sql, "Expected a single SELECT statement")?;
        Binder::new(catalog).bind_select_statement(&select)
    }

    /// `BindingAlias(view)`: a view of the system catalog that kept its name is `system.schema.name`,
    /// as C++ binds it, so its columns can be qualified with the schema and the catalog.
    #[test]
    fn system_views_take_their_schema_and_catalog() {
        let catalog = Catalog::new(DEFAULT_CATALOG);
        for sql in [
            "SELECT pg_catalog.pg_namespace.nspname FROM pg_catalog.pg_namespace",
            "SELECT pg_catalog.pg_namespace.nspname FROM pg_namespace",
            "SELECT system.pg_catalog.pg_namespace.nspname FROM pg_namespace",
            "SELECT system.pg_namespace.nspname FROM pg_namespace",
            "SELECT pg_namespace.nspname FROM system.pg_catalog.pg_namespace",
            "SELECT information_schema.schemata.schema_name FROM information_schema.schemata",
            "SELECT system.information_schema.schemata.schema_name FROM information_schema.schemata",
            "SELECT main.pintaildb_tables.table_name FROM pintaildb_tables",
        ] {
            if let Err(error) = bind(&catalog, sql) {
                panic!("{sql}: {error}");
            }
        }
        for sql in [
            // the view is not in `main`, nor in the database's catalog
            "SELECT main.pg_namespace.nspname FROM pg_namespace",
            "SELECT memory.pg_catalog.pg_namespace.nspname FROM pg_namespace",
            // an alias hides the schema
            "SELECT pg_catalog.p.nspname FROM pg_namespace p",
        ] {
            assert!(bind(&catalog, sql).is_err(), "{sql}");
        }
    }
}
