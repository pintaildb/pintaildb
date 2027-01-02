// Ported from cpp-baseline/src/planner/{binder,bind_context,table_binding,planner}.cpp @ rust-port-baseline
//
//! The binder: resolves the names in a parsed statement against the catalog, types its
//! expressions and plans it as a tree of logical operators.

mod alter;
mod alter_fields;
mod autocomplete;
mod copy;
pub(crate) use copy::can_we_cast_it;
pub use copy::reader_hive_columns;
mod create_index;
mod expression;
mod external_resources;
/// The rows of `pintaildb_external_file_cache()`: path, nr_bytes, location, loaded, spilled.
pub type ExternalFileCacheRows = Arc<dyn Fn() -> Vec<(String, u64, u64, bool, bool)> + Send + Sync>;

/// A row of `pintaildb_remote_block_cache()`: a remote database file, and what of it is cached on local disk.
#[derive(Debug, Clone)]
pub struct RemoteBlockCacheRow {
    pub path: String,
    /// empty where the file system gave none
    pub etag: String,
    /// the size of the remote file
    pub file_size: Option<u64>,
    pub blocks: u64,
    pub block_bytes: u64,
    pub log_bytes: u64,
    /// in microseconds since 1970
    pub last_used: Option<i64>,
    pub directory: String,
}

/// The rows of `pintaildb_remote_block_cache()`.
pub type RemoteBlockCacheRows = Arc<dyn Fn() -> Vec<RemoteBlockCacheRow> + Send + Sync>;

pub use external_resources::{EXTERNAL_RESOURCE_FUNCTIONS, ExternalResourceRows, ExternalResourceTables};
mod generated;
mod index_key;
mod join;
mod json;
mod json_plan;
mod lambda;
pub use lambda::is_lambda_function;
mod macros;
mod match_recognize;
mod merge;
mod on_conflict;
mod parquet;
mod pivot;
pub use on_conflict::replaced_columns;
pub use pivot::has_subquery;
pub mod read_pintaildb;
mod search_path;
pub use search_path::ambiguous_reference;
mod show;
pub use show::{extension_suggestions, human_readable_bytes};
mod star;
mod statements;
mod table_constraints;
mod table_functions;
pub mod tpc;
mod user_functions;
pub use user_functions::current_setting as user_function_setting;
pub(crate) use user_functions::user_cast_expression;
mod extract_names;
pub use extract_names::ExtractNames;
pub use table_functions::named_argument;
mod window;

use crate::optimizer::OptimizerOptions;
use crate::stack;
pub use alter::{BoundAlter, BoundTableAlter};
pub use expression::{enum_type_from, is_builtin_type, is_system_function};
pub(crate) use statements::range_parameters;
pub use statements::schema_of;

use super::expression::{BoundAggregate, BoundExpr, BoundExprKind, ColumnBinding};
use super::logical::LogicalOperator;
use crate::catalog::{Catalog, MacroCatalogEntry, UsedType, ViewCatalogEntry};
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType};
use pintaildb_common::string_util::{candidates_message, similarity_rating, top_n_strings};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_parser::ast;
use pintaildb_parser::ast::ComparisonOp;
use pintaildb_parser::ast::Statement;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// What a statement returns to the client (`StatementReturnType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementReturnType {
    /// Rows of a query.
    QueryResult,
    /// The number of rows changed, as a single `Count` column.
    ChangedRows,
    /// Nothing.
    Nothing,
}

/// A planned statement (`BoundStatement` + `Planner` output).
#[derive(Debug)]
pub struct BoundStatement {
    pub plan: LogicalOperator,
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    /// what ORDER BY of an enclosing set operation can call the columns
    pub column_aliases: Vec<(String, usize)>,
    pub return_type: StatementReturnType,
}

/// A CTE that runs once (`CTE_MATERIALIZE_ALWAYS`), whose references are `CteRef`s
/// (`CTEBindState`).
#[derive(Debug)]
pub(super) struct MaterializedCteState {
    pub cte_index: usize,
    pub data: Arc<Mutex<ColumnDataCollection>>,
    /// what the first reference bound: the plan, its names, types and column aliases
    #[allow(clippy::type_complexity, reason = "the parts of a bound statement")]
    pub bound: Option<(
        LogicalOperator,
        Vec<String>,
        Vec<LogicalType>,
        Vec<(String, usize)>,
        StatementReturnType,
    )>,
    /// the CTE reads the queries around it: each reference binds it on its own
    pub inline: bool,
    /// `CTE_MATERIALIZE_ALWAYS`
    pub always: bool,
    /// `CTE_MATERIALIZE_NEVER`
    pub never: bool,
}

/// The columns a FROM clause entry makes visible (`TableBinding`).
#[derive(Debug, Clone)]
pub struct Binding {
    pub alias: String,
    /// the schema of a base table that kept its name, which can tell it from another's
    pub schema: Option<String>,
    /// the database of a base table that kept its name (`BindingAlias::catalog`)
    pub catalog: Option<String>,
    pub table_index: usize,
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    /// where a base table scan puts the `rowid` pseudo-column
    pub row_id: Option<usize>,
    /// with `names`, the expressions of the generated columns; empty without any
    pub generated: Vec<Option<ast::Expr>>,
    /// columns a scan offers that `*` leaves out (`GetVirtualColumns`), as name, type and position
    pub virtual_columns: Vec<(String, LogicalType, usize)>,
    /// `names` by name, made the first time a wide binding looks one up; code that changes a name in place, keeping
    /// their number, calls [`Binding::names_changed`]
    pub name_index: NameIndex,
}

/// The positions of a binding's column names, ignoring case: the first of each name, for the number of names it
/// was made for. A copy keeps it, as it copies the names.
#[derive(Debug, Clone, Default)]
pub struct NameIndex(std::sync::OnceLock<(usize, std::collections::HashMap<String, usize>)>);

/// Bindings with fewer columns look a name up by going through them: an index pays only for many lookups in many
/// columns (a `*` over thousands of them looked each one up).
const INDEXED_COLUMNS: usize = 32;

impl Binding {
    /// The schema path of the binding's `BindingAlias`: empty for an alias.
    fn schema_path(&self) -> Vec<&str> {
        self.schema
            .as_deref()
            .map(|schema| schema.split(crate::catalog::SCHEMA_PATH_SEPARATOR).collect())
            .unwrap_or_default()
    }

    /// `BindingAlias::operator==`.
    fn same_alias(&self, other: &Binding) -> bool {
        let same_catalog = match (&self.catalog, &other.catalog) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        };
        let (path, other_path) = (self.schema_path(), other.schema_path());
        same_catalog
            && self.alias.eq_ignore_ascii_case(&other.alias)
            && path.len() == other_path.len()
            && path.iter().zip(&other_path).all(|(a, b)| a.eq_ignore_ascii_case(b))
    }

    /// `BindingAlias::ToString`: the catalog, the schema path and the alias.
    fn alias_text(&self) -> String {
        let mut parts: Vec<String> = self.catalog.iter().map(|c| ast::sql_identifier(c)).collect();
        parts.extend(self.schema_path().iter().map(|s| ast::sql_identifier(s)));
        parts.push(ast::sql_identifier(&self.alias));
        parts.join(".")
    }

    /// `MinimumUniqueAlias`: the alias, qualified by as much of the schema path (innermost first) as
    /// tells it apart from `other`, or by everything if their paths are the same.
    fn minimum_unique_alias(&self, other: &Binding) -> String {
        let mut qualification = ast::sql_identifier(&self.alias);
        if !self.alias.eq_ignore_ascii_case(&other.alias) {
            return qualification;
        }
        let (path, other_path) = (self.schema_path(), other.schema_path());
        for (i, schema) in path.iter().rev().enumerate() {
            qualification = format!("{}.{qualification}", ast::sql_identifier(schema));
            let other_matches =
                i < other_path.len() && other_path[other_path.len() - 1 - i].eq_ignore_ascii_case(schema);
            if !other_matches {
                return qualification;
            }
        }
        self.alias_text()
    }

    fn column_index(&self, name: &str) -> Option<usize> {
        if let Some(position) = name.strip_prefix(generated::POSITIONAL_COLUMN) {
            return position.parse().ok();
        }
        if self.names.len() < INDEXED_COLUMNS {
            return self.names.iter().position(|n| n.eq_ignore_ascii_case(name));
        }
        let (count, index) = self.name_index.0.get_or_init(|| (self.names.len(), self.index_names()));
        if *count != self.names.len() {
            // the names changed after it was made: go through them, as without one
            return self.names.iter().position(|n| n.eq_ignore_ascii_case(name));
        }
        index.get(&name.to_ascii_lowercase()).copied()
    }

    fn index_names(&self) -> std::collections::HashMap<String, usize> {
        let mut index = std::collections::HashMap::with_capacity(self.names.len());
        for (at, name) in self.names.iter().enumerate() {
            index.entry(name.to_ascii_lowercase()).or_insert(at);
        }
        index
    }

    /// Drops the index of the names, which code that renames a column in place calls.
    pub fn names_changed(&mut self) {
        self.name_index = NameIndex::default();
    }

    /// `Binding::HasMatchingBinding`: a column, or a column alias such as the original name of a
    /// set-returning function's column.
    fn matches_column(&self, name: &str) -> bool {
        self.column_index(name).is_some() || self.column_alias(name).is_some()
    }

    /// `Binding::AddColumnAlias`: another name of one of the columns (kept as a hidden column at the
    /// column's own position, which a scan's virtual columns are never at).
    fn column_alias(&self, name: &str) -> Option<usize> {
        self.virtual_column(name)
            .map(|(index, _, _)| index)
            .filter(|index| *index < self.names.len())
    }

    /// `rowid`, for a table that has no column of that name (`TableBinding::Bind`).
    fn row_id_column(&self, name: &str) -> Option<usize> {
        self.row_id.filter(|_| name.eq_ignore_ascii_case("rowid"))
    }

    /// A column by name: its index, type and name as spelled here.
    fn column(&self, name: &str) -> Option<(usize, LogicalType, String)> {
        match self.column_index(name) {
            Some(index) => {
                let stored = self.generated.iter().take(index).filter(|g| g.is_none()).count();
                let position = if self.generated.is_empty() { index } else { stored };
                Some((position, self.types[index].clone(), self.names[index].clone()))
            }
            None => self
                .row_id_column(name)
                .map(|index| (index, LogicalType::BIGINT, "rowid".to_string()))
                .or_else(|| self.virtual_column(name)),
        }
    }

    /// A virtual column of a scan, such as `filename`, by name.
    fn virtual_column(&self, name: &str) -> Option<(usize, LogicalType, String)> {
        self.virtual_columns
            .iter()
            .find(|(n, _, _)| n.eq_ignore_ascii_case(name))
            .map(|(n, ty, index)| (*index, ty.clone(), n.clone()))
    }

    /// Whether `name` is a hidden column here: `rowid` or a virtual column of a scan.
    fn hidden_column(&self, name: &str) -> bool {
        self.row_id_column(name).is_some() || self.virtual_column(name).is_some()
    }
}

/// A column shared by the sides of USING or NATURAL joins (`UsingColumnSet`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsingColumnSet {
    pub column: String,
    /// the table indexes of the bindings that have the column: two tables of different schemas can have one alias
    pub bindings: Vec<usize>,
    /// the binding that always has the value; without one, the column is their COALESCE
    pub primary: Option<usize>,
}

/// The bindings of the current query level (`BindContext`), in FROM clause order.
#[derive(Debug, Default, Clone)]
pub struct BindContext {
    pub bindings: Vec<Binding>,
    pub using_columns: Vec<UsingColumnSet>,
    /// For a subquery: the groups of this query, each with the name of the column that stands for it there.
    groups: Arc<[(ast::Expr, String)]>,
    /// For a subquery: the aggregates in it that are this query's, each with the name of the column that stands for it.
    aggregates: Arc<[(ast::Expr, String)]>,
    /// The left side of a join, for the right side: no query that an aggregate could belong to.
    left_of_lateral: bool,
}

fn binder_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message)
}

impl BindContext {
    /// `BindContext::AddBinding`. Two bindings can have one alias: only a reference that could
    /// mean either of them is an error.
    pub fn add_binding(&mut self, binding: Binding) {
        self.bindings.push(binding);
    }

    /// `BindContext::AddContext`.
    fn add_context(&mut self, other: BindContext) {
        self.bindings.extend(other.bindings);
        self.using_columns.extend(other.using_columns);
    }

    /// `BindContext::RemoveContext`: a USING column goes too when nothing refers to it anymore.
    fn remove_context(&mut self, tables: &[usize]) {
        for table in tables {
            let mut removed: Vec<String> = Vec::new();
            for set in &mut self.using_columns {
                set.bindings.retain(|b| b != table);
                if set.bindings.is_empty() || set.primary.as_ref() == Some(table) {
                    removed.push(set.column.clone());
                }
            }
            self.using_columns
                .retain(|s| !removed.iter().any(|c| c.eq_ignore_ascii_case(&s.column)));
            self.bindings.retain(|b| b.table_index != *table);
        }
    }

    fn table_indexes(&self) -> Vec<usize> {
        self.bindings.iter().map(|b| b.table_index).collect()
    }

    /// `column` of the binding with this table index, as far qualified as it needs among the others.
    fn column_of(&self, table_index: usize, column: &str) -> Vec<String> {
        match self.bindings.iter().find(|b| b.table_index == table_index) {
            Some(binding) => self.qualified_names(binding, column),
            None => vec![column.to_string()],
        }
    }

    /// A USING column as an expression, spelled `column` where the query spelled it that way.
    fn using_set_expression(&self, set: &UsingColumnSet, column: &str) -> ast::Expr {
        let qualified = |table: &usize| ast::Expr::column(self.column_of(*table, column));
        match &set.primary {
            Some(primary) => qualified(primary),
            None => ast::Expr::from(ast::ExprKind::Operator {
                op: ast::OperatorType::Coalesce,
                children: set.bindings.iter().map(qualified).collect(),
            }),
        }
    }

    /// `BindContext::GetMatchingBindings`.
    fn matching_bindings(&self, column: &str) -> Vec<&Binding> {
        self.bindings.iter().filter(|b| b.matches_column(column)).collect()
    }

    /// `BindContext::GetActualColumnName`: the column as its binding spells it.
    fn actual_column_name(&self, table_index: usize, column: &str) -> String {
        self.bindings
            .iter()
            .find(|b| b.table_index == table_index)
            .and_then(|b| b.column_index(column).map(|i| b.names[i].clone()))
            .unwrap_or_else(|| column.to_string())
    }

    /// The expression of the generated column `names` refers to, if it does.
    fn generated_expression(&self, names: &[String]) -> Option<ast::Expr> {
        let (bound, ..) = self.bind_column_ref(names).ok()?;
        let binding = self
            .bindings
            .iter()
            .find(|b| b.table_index == bound.table_index && !b.generated.is_empty())?;
        let mut generated = binding.generated[binding.column_index(names.last()?)?].clone()?;
        // its columns are `alias.column`: as qualified as this binding needs among the others
        pintaildb_parser::transformer::visit_expr_mut(&mut generated, &mut |e| {
            if let ast::ExprKind::ColumnRef(parts) = &mut e.kind
                && let [alias, column] = parts.as_slice()
                && alias.eq_ignore_ascii_case(&binding.alias)
            {
                // by its name if it has one of its own, as the query writes it: `GROUP BY lower(x)` is this column too
                let name = binding.column_index(column).and_then(|at| {
                    let name = binding.names.get(at)?;
                    (binding.column_index(name) == Some(at)).then_some(name)
                });
                *parts = self.qualified_names(binding, name.unwrap_or(column));
            }
        });
        Some(generated)
    }

    /// `BindContext::GetUsingBinding(column)`: the USING set of a column, which has to be unique.
    fn using_binding(&self, column: &str) -> Result<Option<&UsingColumnSet>> {
        let sets: Vec<&UsingColumnSet> = self
            .using_columns
            .iter()
            .filter(|s| s.column.eq_ignore_ascii_case(column))
            .collect();
        if sets.len() > 1 {
            let candidates: String = sets
                .iter()
                .map(|set| {
                    let columns: Vec<String> = set
                        .bindings
                        .iter()
                        .map(|table| {
                            let mut names = self.column_of(*table, column);
                            names.pop();
                            names.push(self.actual_column_name(*table, column));
                            names.join(".")
                        })
                        .collect();
                    format!("[{}]", columns.join(", "))
                })
                .collect();
            return Err(binder_error(format!(
                "Ambiguous column reference: column \"{column}\" can refer to either:\n{candidates}"
            )));
        }
        Ok(sets.first().copied())
    }

    /// `BindContext::GetUsingBinding(column, binding)`: the USING set this binding's column is in.
    fn using_binding_of(&self, column: &str, table_index: usize) -> Option<usize> {
        self.using_columns
            .iter()
            .position(|s| s.column.eq_ignore_ascii_case(column) && s.bindings.contains(&table_index))
    }

    fn remove_using_binding(&mut self, set: Option<&UsingColumnSet>) {
        if let Some(set) = set {
            self.using_columns.retain(|s| s != set);
        }
    }

    /// `ColumnQualifier::QualifyColumnName` for USING columns: what an unqualified column means
    /// if it is one.
    fn using_expression(&self, column: &str) -> Result<Option<ast::Expr>> {
        Ok(self
            .using_binding(column)?
            .map(|set| self.using_set_expression(set, column)))
    }

    /// `BindContext::GetSimilarBindings`: the columns most like `name`, qualified when
    /// ambiguous.
    fn similar_bindings(&self, name: &str) -> Vec<String> {
        let mut scores = Vec::new();
        for binding in &self.bindings {
            for column in &binding.names {
                let score = similarity_rating(column, name);
                let matches = self
                    .bindings
                    .iter()
                    .filter(|b| b.column_index(column).is_some())
                    .count();
                if matches > 1 {
                    scores.push((format!("{}.{column}", binding.alias), score));
                } else {
                    scores.push((column.clone(), score));
                }
            }
        }
        top_n_strings(scores)
    }

    /// `BindContext::GetMatchingBinding`: the one binding with this column, if any.
    fn matching_binding(&self, name: &str) -> Result<Option<(&Binding, usize)>> {
        let mut found: Option<(&Binding, usize)> = None;
        for binding in &self.bindings {
            if let Some(index) = binding.column_index(name) {
                if let Some((previous, _)) = found {
                    let quoted = ast::sql_identifier(name);
                    return Err(binder_error(format!(
                        "Ambiguous reference to column name {} (use: '{}.{quoted}' or '{}.{quoted}')",
                        ast::sql_quoted_identifier(name),
                        previous.minimum_unique_alias(binding),
                        binding.minimum_unique_alias(previous)
                    )));
                }
                found = Some((binding, index));
            }
        }
        Ok(found)
    }

    /// Binds an unqualified column (`BindContext::GetMatchingBinding` + `TableBinding::Bind`).
    fn bind_column(&self, name: &str) -> Result<(ColumnBinding, LogicalType, String)> {
        let found = match self.matching_binding(name)? {
            Some((binding, _)) => Some(binding),
            None => {
                let mut with_row_id = self.bindings.iter().filter(|b| b.hidden_column(name));
                let first = with_row_id.next();
                if let (Some(first), Some(second)) = (first, with_row_id.next()) {
                    return Err(binder_error(format!(
                        "Ambiguous reference to column name {} (use: '{}.{name}' or '{}.{name}')",
                        ast::sql_quoted_identifier(name),
                        first.alias,
                        second.alias
                    )));
                }
                first
            }
        };
        match found {
            Some(binding) => {
                let (index, ty, name) = binding.column(name).expect("the binding has this column");
                Ok((ColumnBinding::new(binding.table_index, index), ty, name))
            }
            None if self.bindings.is_empty() => Err(binder_error(format!(
                "Referenced column \"{name}\" was not found because the FROM clause is missing"
            ))),
            None => Err(binder_error(format!(
                "Referenced column \"{name}\" not found in FROM clause!{}",
                candidates_message(&self.similar_bindings(name), "Candidate bindings")
            ))),
        }
    }

    /// `BindContext::GetBindings`: the bindings with this alias, at least one.
    fn bindings_of(&self, schema: Option<&str>, table: &str) -> Result<Vec<&Binding>> {
        let matching: Vec<&Binding> = self
            .bindings
            .iter()
            .filter(|b| b.alias.eq_ignore_ascii_case(table))
            .filter(|b| match schema {
                Some(schema) => Self::schema_matches(b, schema),
                None => true,
            })
            .collect();
        if matching.is_empty() {
            let name = match schema {
                Some(schema) => format!("{}.{table}", schema.replace(crate::catalog::SCHEMA_PATH_SEPARATOR, ".")),
                None => table.to_string(),
            };
            // `GetCandidateAlias`: a reference with a catalog names candidates as far qualified
            let sep = crate::catalog::SCHEMA_PATH_SEPARATOR;
            let given_path = schema.map_or(0, |schema| schema.split(sep).count());
            let candidate = |b: &Binding| {
                if given_path < 2 {
                    return b.alias.clone();
                }
                let Some(catalog) = &b.catalog else {
                    return b.alias.clone();
                };
                let path = b.schema_path();
                let components = (given_path - 1).min(path.len());
                let mut name = format!("{catalog}.");
                for part in &path[path.len() - components..] {
                    name.push_str(part);
                    name.push('.');
                }
                name.push_str(&b.alias);
                name
            };
            let scores = self
                .bindings
                .iter()
                .map(|b| {
                    let candidate = candidate(b);
                    let score = if given_path < 2 {
                        similarity_rating(&b.alias, table)
                    } else {
                        similarity_rating(&candidate, &name)
                    };
                    (candidate, score)
                })
                .collect();
            return Err(binder_error(format!(
                "Referenced table \"{name}\" not found!{}",
                candidates_message(&top_n_strings(scores), "Candidate tables")
            )));
        }
        Ok(matching)
    }

    /// `BindingAlias::Matches`: whether a qualification names the schema a binding is of. It is the
    /// end of its path: the innermost schema, the path, or the catalog and the path; or the catalog
    /// alone, as in `db.t.c`.
    pub(super) fn schema_matches(binding: &Binding, qualification: &str) -> bool {
        let Some(schema) = &binding.schema else {
            return false;
        };
        let sep = crate::catalog::SCHEMA_PATH_SEPARATOR;
        let catalog = binding.catalog.as_deref().unwrap_or(crate::catalog::DEFAULT_CATALOG);
        if binding.catalog.is_some() && catalog.eq_ignore_ascii_case(qualification) {
            return true;
        }
        let mut full = vec![catalog];
        full.extend(schema.split(sep));
        let given: Vec<&str> = qualification.split(sep).collect();
        given.len() <= full.len()
            && full[full.len() - given.len()..]
                .iter()
                .zip(&given)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }

    /// Whether `names` is a column of this scope, a field of one, or a name that several of its tables have.
    fn has_column(&self, names: &[String]) -> bool {
        self.struct_field_start(names).is_some()
            || self
                .bind_column_ref(names)
                .map_or_else(|error| error.message.starts_with("Ambiguous"), |_| true)
    }

    /// `Binder::QualifyColumnName`: where the struct fields of a dotted name start, if it has
    /// any. What comes before is the column.
    pub(super) fn struct_field_start(&self, names: &[String]) -> Option<usize> {
        let has_table_column = |table: &str, column: &str| {
            self.bindings
                .iter()
                .any(|b| b.alias.eq_ignore_ascii_case(table) && b.matches_column(column))
        };
        let schema_table_column = |schema: &str, table: &str, column: &str| {
            self.bindings.iter().any(|b| {
                b.alias.eq_ignore_ascii_case(table) && Self::schema_matches(b, schema) && b.matches_column(column)
            })
        };
        let has_column = |column: &str| self.bindings.iter().any(|b| b.column_index(column).is_some());
        // `[catalog.]schema path.table.column` of a table in a nested schema, the longest first
        let sep = crate::catalog::SCHEMA_PATH_SEPARATOR.to_string();
        let nested = (2..names.len().saturating_sub(1))
            .rev()
            .find(|&table| schema_table_column(&names[..table].join(&sep), &names[table], &names[table + 1]));
        if let Some(table) = nested {
            return (table + 2 < names.len()).then_some(table + 2);
        }
        let column_parts = match names {
            [schema, table, column, ..] if schema_table_column(schema, table, column) => 3,
            [table, column, ..] if has_table_column(table, column) => 2,
            [column, _, ..] if has_column(column) => 1,
            _ => return None,
        };
        (column_parts < names.len()).then_some(column_parts)
    }

    /// `AmbiguityException`: the bindings `table` names, each by the least that tells it apart
    /// (`MinimumUniqueAlias`), or a duplicate alias if two can't be.
    fn ambiguous_table(table: &str, bindings: &[&Binding]) -> Error {
        let mut result = "(use: ".to_string();
        for (i, binding) in bindings.iter().enumerate() {
            if i > 0 {
                result += if i + 1 == bindings.len() { " or " } else { ", " };
            }
            let mut duplicate = false;
            let mut minimum = String::new();
            for (k, other) in bindings.iter().enumerate() {
                if k == i {
                    continue;
                }
                if binding.same_alias(other) {
                    duplicate = true;
                }
                let candidate = binding.minimum_unique_alias(other);
                if candidate.len() > minimum.len() {
                    minimum = candidate;
                }
            }
            if duplicate {
                result =
                    format!("(duplicate alias \"{table}\", explicitly alias one of the tables using \"AS my_alias\"");
            } else {
                result += &minimum;
            }
        }
        result += ")";
        binder_error(format!("Ambiguous reference to table \"{table}\" {result}"))
    }

    /// Binds `[schema.]table.column` (`BindContext::GetBinding(alias, column)`): of the bindings
    /// with this alias, the one with the column.
    fn bind_qualified_column(
        &self,
        schema: Option<&str>,
        table: &str,
        name: &str,
    ) -> Result<(ColumnBinding, LogicalType, String)> {
        let matching = self.bindings_of(schema, table)?;
        let mut with_column = matching.iter().filter(|b| b.column(name).is_some());
        let Some(binding) = with_column.next() else {
            // `TableBinding::ColumnNotFoundError`
            let names: Vec<String> = matching.iter().flat_map(|b| b.names.iter().cloned()).collect();
            return Err(binder_error(format!(
                "Table {} does not have a column named {}\n{}",
                ast::sql_quoted_identifier(&matching[0].alias),
                ast::sql_quoted_identifier(name),
                pintaildb_common::string_util::candidates_error_message(&names, name, "Candidate bindings: ")
            )));
        };
        if with_column.next().is_some() {
            return Err(Self::ambiguous_table(table, &matching));
        }
        let (index, ty, name) = binding.column(name).expect("filtered above");
        Ok((ColumnBinding::new(binding.table_index, index), ty, name))
    }

    /// Binds a column reference of any qualification.
    fn bind_column_ref(&self, names: &[String]) -> Result<(ColumnBinding, LogicalType, String)> {
        match names {
            [column] => self.bind_column(column),
            [table, column] => self.bind_qualified_column(None, table, column),
            [schema, table, column] => {
                // `table.column.field` needs STRUCT, which `schema.table.column` is not
                let is_field = self.bindings_of(Some(schema), table).is_err()
                    && self
                        .bindings
                        .iter()
                        .any(|b| b.alias.eq_ignore_ascii_case(schema) && b.column_index(table).is_some());
                if is_field {
                    return Err(crate::unported("struct field references"));
                }
                self.bind_qualified_column(Some(schema), table, column)
            }
            // `catalog.schema.table.column[.field]` of a table that has no such column
            [catalog, schema, table, column, rest @ ..]
                if !rest.is_empty()
                    && self
                        .bindings_of(
                            Some(&format!("{catalog}{}{schema}", crate::catalog::SCHEMA_PATH_SEPARATOR)),
                            table,
                        )
                        .is_ok_and(|found| found.iter().all(|b| b.column(column).is_none())) =>
            {
                let qualification = format!("{catalog}{}{schema}", crate::catalog::SCHEMA_PATH_SEPARATOR);
                self.bind_qualified_column(Some(&qualification), table, column)
            }
            // `[catalog.]schema path.table.column` of a table in a nested schema
            [prefix @ .., table, column] if prefix.len() >= 2 => {
                let nested = prefix.join(&crate::catalog::SCHEMA_PATH_SEPARATOR.to_string());
                self.bind_qualified_column(Some(&nested), table, column)
            }
            _ => Err(crate::unported("column references with this qualification")),
        }
    }

    /// `BindContext::BindColumn(PositionalReferenceExpression)`: the column at a position of the
    /// FROM clause; `#0` is the first table's rowid.
    fn position_to_column(&self, position: u64) -> Result<Vec<String>> {
        let mut total = 0;
        let mut current = position.wrapping_sub(1) as usize;
        for binding in &self.bindings {
            if position == 0 {
                return Ok(vec![binding.alias.clone(), "rowid".to_string()]);
            }
            if let Some(name) = binding.names.get(current) {
                return Ok(self.qualified_names(binding, name));
            }
            total += binding.names.len();
            current -= binding.names.len();
        }
        Err(binder_error(format!(
            "Positional reference {position} out of range (total {total} columns)"
        )))
    }

    /// The names that refer to a column of `binding`: with its schema if other bindings share
    /// its alias (`BindContext::CreateColumnReference`).
    pub(super) fn qualified_names(&self, binding: &Binding, column: &str) -> Vec<String> {
        let shared = self
            .bindings
            .iter()
            .filter(|b| b.alias.eq_ignore_ascii_case(&binding.alias))
            .count()
            > 1;
        // and with its catalog if one shares its schema too (`db1.s1.t` and `db2.s1.t`)
        let same_schema = |b: &&Binding| {
            b.alias.eq_ignore_ascii_case(&binding.alias)
                && b.schema.is_some()
                && b.schema_path().len() == binding.schema_path().len()
                && b.schema_path()
                    .iter()
                    .zip(binding.schema_path())
                    .all(|(x, y)| x.eq_ignore_ascii_case(y))
        };
        let catalog_shared = self.bindings.iter().filter(same_schema).count() > 1;
        match (&binding.schema, &binding.catalog) {
            (Some(_), Some(catalog)) if catalog_shared => {
                let mut names = vec![catalog.clone()];
                names.extend(binding.schema_path().iter().map(|s| s.to_string()));
                names.extend([binding.alias.clone(), column.to_string()]);
                names
            }
            (Some(schema), _) if shared => vec![schema.clone(), binding.alias.clone(), column.to_string()],
            _ => vec![binding.alias.clone(), column.to_string()],
        }
    }
}

/// The `default_null_order` setting (`DefaultOrderByNullType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultNullOrder {
    NullsFirst,
    NullsLast,
    NullsFirstOnAscLastOnDesc,
    NullsLastOnAscFirstOnDesc,
}

/// What the session knows that binding can ask for: `current_setting` and `getvariable` are
/// constants by the time they run.
pub struct SessionValues {
    /// the name of the database statements run in, which its catalog does not know
    pub database: String,
    /// the connection's default database, which a statement routed to `database` came from: unqualified
    /// names that `database` does not have are looked up there, as along C++'s search path
    pub default_database: String,
    /// the database the transaction (or else the statement) writes, if any: a sequence of another
    /// that `nextval` or `setval` would write is refused (`MetaTransaction::ModifyDatabase`)
    pub written_database: Option<String>,
    /// the database the sequences that `nextval` and `setval` bound so far write, which the connection
    /// counts as written by the statement's transaction
    pub sequence_writes: Arc<std::sync::Mutex<Option<String>>>,
    /// the databases whose sequences the statement can't write, each with the error of it
    pub sequence_refusals: Vec<(String, Error)>,
    /// whether what is bound now only names the sequences it calls and advances none: a view that is made or listed, a
    /// default that is set, a statement that is prepared
    pub names_sequences: std::sync::atomic::AtomicBool,
    pub variables: HashMap<String, Value>,
    pub setting: SettingLookup,
    /// `pintaildb_logs()`, and the connection's logger for `write_log`
    pub log_manager: crate::logging::SharedLogManager,
    pub log_target: u64,
    /// `current_connection_id()` and `current_query_id()`
    pub connection_id: u64,
    pub query_id: u64,
    /// `default_collation`: the collation of a VARCHAR that has none
    pub default_collation: String,
    /// `pintaildb_settings()`
    pub settings: SettingList,
    /// the secret manager of the database, for `pintaildb_secrets()` and the other secret table
    /// functions (`SecretManager::Get(context)`); `None` where the client has none
    pub secrets: Option<Arc<dyn SecretTables>>,
    /// the instance's buffer pool, for `pragma_database_size()` and `pintaildb_memory()`; `None` where the client
    /// has none
    pub memory: Option<Arc<dyn pintaildb_common::memory_tag::MemoryUsage>>,
    /// the external resource registries of the instance and the connections their callbacks run on, for the
    /// external resource table functions; `None` where the client has none
    pub external_resources: Option<Arc<dyn ExternalResourceTables>>,
    /// `ExternalFileCache::GetCachedFileInformation` of the instance, for `pintaildb_external_file_cache()`: a row per
    /// cached block (path, nr_bytes, location, loaded, spilled); `None` where the client has none
    pub external_file_cache: Option<ExternalFileCacheRows>,
    /// the files in the disk cache of remote database blocks, for `pintaildb_remote_block_cache()`; `None` where the
    /// client has none
    pub remote_block_cache: Option<RemoteBlockCacheRows>,
    /// `CatalogSearchPath::GetSetPaths`: the schemas of the search path that was set
    pub search_path: Vec<String>,
    /// the search path that was set, as (database, schema)
    pub search_databases: Vec<(String, String)>,
    /// whether the statement is the body of a trigger, whose names are those of the trigger's database
    pub trigger_body: bool,
    /// `CatalogSearchPath::GetSetPaths` as (catalog, schema), the catalog empty where it is not given
    pub search_entries: Vec<(String, String)>,
    /// `current_query()`
    pub current_query: String,
    /// `read_pintaildb`: a database file opened read-only for the statement (`AttachDatabase`, hidden)
    pub open_database: OpenDatabase,
    /// the rows an `Appender` flushes: the names and types of its columns, and its chunks
    pub appended: Option<AppendedRows>,
    /// the client's replacement scans, the connection's and then the database's: what to read for a table name the
    /// catalog does not have
    pub replacement_scans: Vec<ReplacementScan>,
    /// `DatabaseManager::IsAttachedDatabaseFile`: for a database file that the process has open, or one of its logs,
    /// whose it is, as the end of an error message
    pub database_file_owner: DatabaseFileLookup<String>,
    /// a database file in the folder, or below it, that the process has open
    pub open_database_below: DatabaseFileLookup<std::path::PathBuf>,
    /// the catalog of an attached database by name (`Catalog::GetCatalogEntry`), committed state
    pub attached_catalog: AttachedCatalogLookup,
    /// the same catalog as the statement reads the tables in it: as it was at one moment, whatever others commit until the
    /// statement has ended. This can wait for who writes to that database, so it is for tables that are read, and not for
    /// looking up a name.
    pub catalog_to_read: AttachedCatalogLookup,
    /// the same catalog as the open transaction sees it, with what it changed, if it has started on that database. This
    /// is for lists of what there is: unlike the two above, it doesn't count as a use of the database.
    pub transaction_catalog: AttachedCatalogLookup,
    /// `pintaildb_prepared_statements()`: the connection's prepared statements
    pub prepared_statements: Vec<PreparedStatementRow>,
    /// `pintaildb_connection_count()`
    pub connection_count: u64,
    /// `pintaildb_approx_database_count()`
    pub approx_database_count: u64,
    /// the functions the client registered (`pintaildb_register_scalar_function`, ...), which the C++ baseline has in its
    /// system catalog
    pub user_functions: Option<Arc<crate::function::udf::UserFunctions>>,
    /// what runs `dbgen(...)` / `dsdgen(...)` in a FROM clause, which the client gives (generating data runs
    /// INSERTs, which the binder can't); `None` where the client has none
    pub tpc_generator: Option<Arc<tpc::TpcGenerator>>,
}

/// A row of `pintaildb_prepared_statements()`.
#[derive(Debug, Clone)]
pub struct PreparedStatementRow {
    pub name: String,
    /// `unbound_statement->ToString()`
    pub statement: String,
    /// how many parameters it has, which are of unknown type until it runs
    pub parameter_count: usize,
    /// the types of its result, where it has a plan to run (`physical_plan`), or `[BIGINT]` of what changes rows
    pub result_types: Option<Vec<String>>,
}

/// [`SessionValues::database_file_owner`] and [`SessionValues::open_database_below`].
pub type DatabaseFileLookup<T> = Box<dyn Fn(&std::path::Path) -> Option<T> + Send + Sync>;

/// [`SessionValues::attached_catalog`], [`SessionValues::catalog_to_read`] and [`SessionValues::transaction_catalog`].
pub type AttachedCatalogLookup = Box<dyn Fn(&str) -> Option<Arc<crate::catalog::Catalog>> + Send + Sync>;

/// The rows of an `Appender`, for `__internal_appender_chunks`.
pub type AppendedRows = (
    Vec<String>,
    Vec<LogicalType>,
    Arc<Vec<pintaildb_common::vector::DataChunk>>,
);

/// What a [`ReplacementScan`] reads in place of a table (the `TableRef` that `ReplacementScan::function` returns).
#[derive(Clone)]
pub enum Replacement {
    /// rows: the names and types of their columns, and their chunks
    Rows(AppendedRows),
    /// `TableFunctionRef`: a call of the table function `name`, with constants for its arguments
    /// (`ConstantExpression::FromValue` of each)
    TableFunction { name: String, parameters: Vec<Value> },
    /// a SELECT, bound in place of the table as a subquery (`SubqueryRef`), as the C++ baseline's Python package
    /// reads a relation of the same database by its SQL. While it binds, a name in it that the catalog doesn't have
    /// is looked up in `scope` first (the objects the relation read when it was made), then in the session's scans.
    Query {
        sql: String,
        scope: Option<ReplacementScan>,
    },
}

impl std::fmt::Debug for Replacement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rows(rows) => f.debug_tuple("Rows").field(rows).finish(),
            Self::TableFunction { name, parameters } => f
                .debug_struct("TableFunction")
                .field("name", name)
                .field("parameters", parameters)
                .finish(),
            Self::Query { sql, scope } => f
                .debug_struct("Query")
                .field("sql", sql)
                .field("scope", &scope.is_some())
                .finish(),
        }
    }
}

/// `ReplacementScan`: for a table name, what to read in its place, if the scan has anything; an error stops the
/// binding.
pub type ReplacementScan = Arc<dyn Fn(&str) -> Option<Result<Replacement>> + Send + Sync>;

/// The replacement scans of a connection.
#[derive(Clone, Default)]
pub struct ReplacementScans(pub Vec<ReplacementScan>);

impl std::fmt::Debug for ReplacementScans {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ReplacementScans({})", self.0.len())
    }
}

/// Opens a database file read-only: its catalog, and what keeps it open.
pub type OpenDatabase = Arc<dyn Fn(&str) -> Result<(Arc<Catalog>, Arc<dyn std::any::Any + Send + Sync>)> + Send + Sync>;

/// `current_setting`.
pub type SettingLookup = Box<dyn Fn(&str) -> Result<Value> + Send + Sync>;

/// `pintaildb_settings()`.
/// A row of `pintaildb_settings()`.
#[derive(Debug, Clone)]
pub struct SettingRow {
    pub name: std::borrow::Cow<'static, str>,
    pub value: Option<Value>,
    pub description: std::borrow::Cow<'static, str>,
    pub input_type: std::borrow::Cow<'static, str>,
    /// `GLOBAL` or `LOCAL`
    pub scope: &'static str,
    pub aliases: &'static [&'static str],
    pub is_debug: bool,
    pub is_deprecated: bool,
}

pub type SettingList = Box<dyn Fn() -> Vec<SettingRow> + Send + Sync>;

/// What the secret table functions read of the client's `SecretManager`: the rows of each, in the
/// order of their columns. The secret manager belongs to the database instance, which the engine
/// does not know, so the client passes this in.
pub trait SecretTables: Send + Sync {
    /// `pintaildb_secrets()`: name, type, provider, persistent, storage, scope and secret_string of each
    /// secret, the secret string redacted unless `redact` is false (`PintailDBSecretsBind` +
    /// `PintailDBSecretsFunction`).
    fn secrets(&self, redact: bool) -> Result<Vec<Vec<Value>>>;
    /// `pintaildb_secret_types()`: type, default_provider and extension of each secret type.
    fn secret_types(&self) -> Result<Vec<Vec<Value>>>;
    /// `pintaildb_secret_type_parameters()`: type, provider, name, parameter_type and description of
    /// each parameter of each provider.
    fn secret_type_parameters(&self) -> Result<Vec<Vec<Value>>>;
    /// `which_secret(path, type)`: name, persistent and storage of the secret a lookup of `path`
    /// finds, if one.
    fn which_secret(&self, path: &str, secret_type: &str) -> Result<Option<Vec<Value>>>;
}

impl std::fmt::Debug for SessionValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionValues")
            .field("variables", &self.variables)
            .finish()
    }
}

/// The settings that change how statements bind.
#[derive(Debug, Clone)]
pub struct BindOptions {
    /// `disabled_filesystems` has `LocalFileSystem`
    pub local_file_system_disabled: bool,
    /// how SQL that binding parses (`query()`) is parsed
    pub parser: pintaildb_parser::ParserOptions,
    /// `txid_current`
    pub transaction_id: u64,
    /// `default_order`
    pub default_order: OrderType,
    /// `default_null_order`
    pub default_null_order: DefaultNullOrder,
    /// `lambda_syntax = ENABLE_SINGLE_ARROW`
    pub single_arrow_lambdas: bool,
    /// `pivot_limit`
    pub pivot_limit: u64,
    /// `pivot_filter_threshold`: up to this many pivot values, a PIVOT is a set of filtered aggregates; past it, a
    /// pivot operator over `list()` aggregates
    pub pivot_filter_threshold: u64,
    /// `scalar_subquery_error_on_multiple_rows`
    pub scalar_subquery_error: bool,
    /// `delim_join_as_cte`
    pub delim_join_as_cte: bool,
    /// `show_behavior`
    pub show_behavior: ShowBehavior,
    /// The optimizer passes for the plans of subqueries.
    pub optimizer: OptimizerOptions,
    /// what files can be read and written, with `enable_external_access` off
    pub file_access: Option<crate::execution::file_system::FileAccess>,
    /// `error_on_division_by_zero`
    pub error_on_division_by_zero: bool,
    /// `ieee_floating_point_ops`
    pub ieee_floating_point_ops: bool,
    /// `order_by_non_integer_literal`
    pub order_by_non_integer_literal: bool,
}

/// What `SHOW name` looks for (`ShowBehaviorType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowBehavior {
    Auto,
    Setting,
    Table,
}

impl Default for BindOptions {
    fn default() -> Self {
        Self {
            local_file_system_disabled: false,
            parser: pintaildb_parser::ParserOptions::default(),
            transaction_id: 0,
            default_order: OrderType::Ascending,
            default_null_order: DefaultNullOrder::NullsLast,
            single_arrow_lambdas: false,
            pivot_limit: 100_000,
            pivot_filter_threshold: 20,
            scalar_subquery_error: true,
            delim_join_as_cte: true,
            show_behavior: ShowBehavior::Auto,
            optimizer: OptimizerOptions::default(),
            file_access: None,
            error_on_division_by_zero: true,
            ieee_floating_point_ops: true,
            order_by_non_integer_literal: false,
        }
    }
}

impl BindOptions {
    /// `DBConfig::ResolveOrder` + `ResolveNullOrder`: an ORDER BY term's order and NULL order,
    /// filling in the defaults.
    pub fn resolve_order(&self, order: ast::OrderType, nulls: ast::NullOrder) -> OrderModifiers {
        let order = match order {
            ast::OrderType::Ascending => OrderType::Ascending,
            ast::OrderType::Descending => OrderType::Descending,
            ast::OrderType::Default => self.default_order,
        };
        let nulls = match nulls {
            ast::NullOrder::NullsFirst => NullOrder::NullsFirst,
            ast::NullOrder::NullsLast => NullOrder::NullsLast,
            ast::NullOrder::Default => match (self.default_null_order, order) {
                (DefaultNullOrder::NullsFirst, _) => NullOrder::NullsFirst,
                (DefaultNullOrder::NullsLast, _) => NullOrder::NullsLast,
                (DefaultNullOrder::NullsFirstOnAscLastOnDesc, OrderType::Ascending)
                | (DefaultNullOrder::NullsLastOnAscFirstOnDesc, OrderType::Descending) => NullOrder::NullsFirst,
                _ => NullOrder::NullsLast,
            },
        };
        OrderModifiers { order, nulls }
    }
}

/// The parameters of the prepared statement being bound (`BoundParameterMap`).
#[derive(Debug, Default)]
pub struct ParameterValues {
    /// lowercase name -> value; without values, parameters bind as NULLs, to check a statement
    /// when it is prepared
    pub values: Option<HashMap<String, Value>>,
    /// the parameters the statement refers to (`named_param_map`), in order of appearance
    pub seen: Mutex<Vec<String>>,
    /// while a statement is prepared, the parameters in its text: one only inside the SQL text of
    /// `query()` never gets a value
    pub declared: Vec<String>,
    /// the parameters whose values EXECUTE gave as other than literals (`BoundParameterData` of the value's own
    /// type): they bind as their type, where a literal adapts to what it is used with
    pub typed: std::collections::HashSet<String>,
    /// while a statement is prepared: parameters bind as `BoundParameterExpression`s of the types their uses give
    /// them (in `types`), not as NULLs
    pub infer_types: bool,
    /// the type of each parameter bound so far, which all its occurrences share (`BoundParameterMap::parameters`
    /// and `BoundParameterData::return_type`): UNKNOWN until a use gives it one, INVALID when uses disagree
    pub types: Mutex<HashMap<String, Arc<Mutex<LogicalType>>>>,
}

impl ParameterValues {
    /// Values for a statement that is being prepared, whose parameters bind with the types their uses give them.
    pub fn inferring(declared: Vec<String>) -> Self {
        Self {
            declared,
            infer_types: true,
            ..Self::default()
        }
    }

    /// `BoundParameterMap::CreateOrGetData`: the type state parameter `key` shares among its occurrences.
    fn type_of(&self, key: &str) -> Arc<Mutex<LogicalType>> {
        self.types
            .lock()
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(LogicalType::new(LogicalTypeId::Unknown))))
            .clone()
    }

    /// The parameters whose types binding found (`Planner::CreatePlan`'s `value_map`): without the ones that got no
    /// type, or uses that disagree.
    pub fn inferred_types(&self) -> HashMap<String, LogicalType> {
        self.types
            .lock()
            .iter()
            .filter_map(|(key, ty)| {
                let ty = ty.lock().clone();
                (!matches!(ty.id(), LogicalTypeId::Invalid | LogicalTypeId::Unknown)).then(|| (key.clone(), ty))
            })
            .collect()
    }
}

/// How column references bind while a select list or HAVING clause is being bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ColumnMode {
    /// Columns bind to the FROM clause, and are noted: with a grouping they are an error.
    #[default]
    SelectList,
    /// Columns that are not groups name aliases or are an error (`HavingBinder`).
    Having,
}

/// The grouping side of `BaseSelectBinder` and `BoundSelectNode`.
#[derive(Debug, Clone, Default)]
struct AggregateBindState {
    group_index: usize,
    aggregate_index: usize,
    groupings_index: usize,
    /// the GROUPING calls, as the groups each one reports on (`grouping_functions`)
    grouping_functions: Vec<Vec<usize>>,
    /// (qualified, alias-free) group expression -> group (`group_map`)
    group_map: Vec<(ast::Expr, usize)>,
    /// alias or select list position -> group (`group_alias_map`)
    group_alias_map: Vec<(String, usize)>,
    groups: Vec<BoundExpr>,
    aggregates: Vec<BoundAggregate>,
    /// identifies each entry of `aggregates`, so that equal aggregates are computed once
    aggregate_keys: Vec<String>,
    inside_aggregate: bool,
    mode: ColumnMode,
    /// the columns bound outside of aggregates (`bound_columns`)
    bound_columns: Vec<String>,
    bound_aggregate: bool,
    /// `GROUP BY ALL`
    force_aggregates: bool,
    /// the groups that are collated, with the `first(x)` aggregate that gives their value as it
    /// was (`collated_groups`)
    collated_groups: Vec<(usize, usize)>,
    /// how many grouping sets there are (`grouping_sets.size()`)
    grouping_set_count: usize,
}

/// Binds statements (`Binder`).
/// The value of a constant, as the binder makes it.
pub(crate) fn literal_value(literal: &pintaildb_parser::ast::Literal) -> Result<Value> {
    expression::literal_to_value(literal)
}

pub struct Binder<'a> {
    catalog: &'a Catalog,
    pub options: BindOptions,
    bind_context: BindContext,
    next_table_index: usize,
    /// The order the columns of the scans with projection pushdown are read in, by table index.
    column_orders: std::collections::HashMap<usize, crate::execution::multi_file::ColumnOrder>,
    /// The COPY being bound is about JSON.
    copy_json: bool,
    /// A COPY FROM is being bound: the file scan it reads through is no call the user made (`bind_info`), so
    /// EXPLAIN (SQL) cannot call it again
    copy_from: bool,
    /// ... and about GeoJSON: newline-delimited (`GEOJSONL`) or not
    copy_geojson: Option<bool>,
    /// Binding what a table function was given: `TableFunctionBinder` reads a name as its text.
    table_function_argument: bool,
    /// `IdentifierConversionPolicy::ALLOW`: a name in a COPY option that lists columns is its text, with no warning
    identifier_conversion_allowed: bool,
    /// binding the body of a macro or view being created: what binding would run (the external resource
    /// functions) only gives its columns
    pub(super) defining: bool,
    /// Numbers the subqueries in FROM without an alias.
    unnamed_subquery_index: usize,
    /// of the query this binder bound last
    entry_columns: statements::EntryColumns,
    /// The grouping of the select node being bound; `None` where aggregates are not allowed.
    aggregates: Option<AggregateBindState>,
    /// The error for an aggregate where it is not allowed (`UnsupportedAggregateMessage`).
    aggregate_error: &'static str,
    pub session: Option<Arc<SessionValues>>,
    lambda_scopes: Vec<lambda::LambdaScope>,
    /// the lambda scopes an aggregate being bound cannot read (`inaccessible_lambda_binding_count`)
    inaccessible_lambdas: usize,
    /// The windows of the SELECT clause being bound, when it may have any here.
    windows: Option<window::WindowBindState>,
    window_error: &'static str,
    inside_window: bool,
    /// The select list aliases the expression being bound may refer to: all of them in WHERE,
    /// the earlier ones in the select list (`ColumnAliasBinder`, `SelectBinder`).
    alias_fallback: Vec<(String, pintaildb_parser::ast::Expr)>,
    /// While a select list entry binds: the aliases of the entries from it on, which it can't
    /// refer to yet (`SelectBinder::TryResolveAliasReference`): those of the whole list from the position given.
    later_select_aliases: Option<(std::sync::Arc<[String]>, usize)>,
    /// The select list aliases of the queries around this subquery, innermost last, with their
    /// columns qualified, and whether they come from a select list (`ExpressionBinder::BindInEnclosingScope`).
    outer_aliases: Vec<(String, pintaildb_parser::ast::Expr, bool)>,
    /// The aliases of the queries around this one that it can't name, with the error that naming one is: those of a
    /// HAVING (`HavingBinder::BindColumnRef`), and all of them in a LIMIT (`BindLimitValue`).
    refused_aliases: Vec<(String, String)>,
    /// The left sides of the joins whose right side is being bound. Their columns are out of
    /// reach until LATERAL exists, which is a missing feature and not a bad column.
    left_of_join: Vec<BindContext>,
    /// the table indexes of the relations an outer join NULL-extends (`Binding::IsNullExtended`)
    pub(super) null_extended: std::collections::HashSet<usize>,
    /// what the SELECT counts by `count(t.*)`, for the relations of its FROM clause
    row_marks: star::RowMarks,
    mark_columns: star::MarkColumns,
    /// whether the SELECT has a GROUP BY, so that a window reads its groups and not its rows
    pub(super) grouped: bool,
    /// binding the argument of a TRY or HAS_ERROR, where aggregates and windows are refused
    pub(super) inside_try: bool,
    /// Binding an entry of a file that is being opened ([`Self::or_unresolved`]).
    loading: bool,
    /// binding the correlated columns of a subquery (`depth > 0` in C++'s binders)
    pub(super) binding_correlated: bool,
    /// rebinding a subquery whose expressions of this query's groups stand for the groups
    pub(super) subquery_group_expressions: bool,
    /// The views being bound, innermost last (`bound_views`).
    bound_views: Vec<Arc<ViewCatalogEntry>>,
    /// The schema unqualified tables are looked up in before the default one: the schema of the
    /// view being bound (`GetSearchPath`).
    search_schema: Option<String>,
    /// The database `catalog` is, where that is not the one the statement runs in: that of a view being bound.
    view_database: Option<String>,
    /// The attached database of the macro whose body is being bound, which names that nothing else has are looked up
    /// in last.
    macro_database: Option<String>,
    /// Whether what is bound was defined before, as a view or the body of a macro: a name in it that a database attached
    /// since makes ambiguous goes on meaning what it did.
    in_definition: bool,
    /// The next table to be bound is the one the statement writes, which is in this database.
    binding_write_target: bool,
    /// The next table to be bound is one the statement writes, whose name was checked as it was written.
    binding_checked_name: bool,
    /// the database files `read_pintaildb` opened, by the names its query gives them
    foreign_databases: Vec<read_pintaildb::ForeignDatabase>,
    /// the tables and views (schema and name) that what is bound reads, for the dependencies of a view
    read_entries: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// the rows of the system tables this statement listed so far
    listed_rows: Arc<std::sync::Mutex<show::ListedRowsByTable>>,
    /// the user types of this catalog that binding types found, by name: those a table's columns name are entries
    /// it depends on (`SetCatalogLookupCallback` of `BindCreateTableInfo`)
    used_types: Arc<std::sync::Mutex<Vec<UsedType>>>,
    /// the table function whose arguments are being bound, for `TableFunctionBinder`'s errors
    table_function_name: String,
    /// `BindingMode::EXTRACT_NAMES`: the statement binds only for the names of its tables
    extract_names: Option<Arc<ExtractNames>>,
    /// how many bodies of system macros are being bound
    system_macro_depth: usize,
    /// the table function being bound was called as `system.main.f`: no macro shadows it
    system_table_function: bool,
    /// the macros (schema, name and kind) that what is bound calls, for the dependencies of a macro
    read_macros: Arc<std::sync::Mutex<Vec<(String, String, bool)>>>,
    /// the subquery being bound is the columns of another, as a row for `(a, b) IN (...)`
    row_subquery: bool,
    /// The table macros being bound, innermost last (`bound_macros`).
    bound_macros: Vec<Arc<MacroCatalogEntry>>,
    /// `Binder::macro_binding`: the parameters of a macro being created, and what they bind as.
    macro_arguments: Vec<(String, ast::Expr)>,
    /// How many scalar macros the expression being bound is nested in.
    macro_depth: usize,
    /// how many queries what is being bound is inside, itself included (`Binder::depth`)
    query_depth: usize,
    /// how many levels of anything nested what is being bound is inside: queries, FROM clauses and expressions
    levels: usize,
    /// the most [`Self::levels`] has been, in the binders of the queries inside of this one too
    deepest: Arc<AtomicUsize>,
    /// how many UNNESTs a user wrote the expression being bound is inside (`UnnestBinder::unnest_level`)
    unnest_level: usize,
    /// The parameters of the prepared statement being bound, if it is one.
    pub parameters: Option<Arc<ParameterValues>>,
    /// The CTEs in scope, innermost last, with how many outer contexts they can see, and for one
    /// that is materialized, what its references read.
    #[allow(clippy::type_complexity, reason = "a CTE in scope, as the comment above says")]
    ctes: Vec<(
        String,
        Arc<ast::CteInfo>,
        usize,
        Option<Arc<Mutex<MaterializedCteState>>>,
    )>,
    /// The CTEs whose definition is being bound, which cannot refer to themselves.
    ctes_being_bound: Vec<String>,
    /// What the queries around a subquery can see, innermost last.
    outer_contexts: Vec<BindContext>,
    /// The columns of those queries this subquery uses. Binders of the queries inside of it that
    /// are not subqueries themselves share the list.
    correlated: Arc<Mutex<Vec<CorrelatedColumn>>>,
    /// The recursive CTEs whose recursive part is being bound, innermost last.
    working_tables: Vec<WorkingTable>,
    /// the scan of the query a replacement scan gave ([`Replacement::Query`]) being bound, and how many such queries
    /// enclose this binder
    replacement_scope: Option<ReplacementScan>,
    replacement_depth: usize,
    /// the WHERE of the SELECT whose only table is being bound, for a table UDF to leave data out by
    /// ([`crate::function::udf::TableUdfBindInput::filters`]); a child binder has none
    where_hint: Option<pintaildb_parser::ast::Expr>,
    /// RETURNING of a MERGE can read `merge_action`
    merge_action_column: bool,
    /// DELETE ... RETURNING: the statement gives the `rowid` of each row after its columns
    returning_row_id: bool,
    /// The aggregate of an outer query's columns that stopped the binding of this subquery. Shared as `correlated` is.
    pending_outer_aggregate: Arc<Mutex<Option<ast::Expr>>>,
}

/// What a recursive CTE is inside of its recursive part.
#[derive(Debug, Clone)]
struct WorkingTable {
    name: String,
    names: Vec<String>,
    types: Vec<LogicalType>,
    rows: Arc<Mutex<ColumnDataCollection>>,
    /// the types of what `recurring.name` reads: those of a USING KEY's aggregates
    recurring_types: Vec<LogicalType>,
    /// what `recurring.name` reads
    recurring: Arc<Mutex<ColumnDataCollection>>,
    /// whether the recursive part reads it
    used: Arc<AtomicBool>,
    /// how many CTEs are visible where its scope starts: one of those after them shadows it
    ctes: usize,
}

/// A column of a query around a subquery (`CorrelatedColumnInfo`).
#[derive(Debug, Clone)]
pub struct CorrelatedColumn {
    pub binding: ColumnBinding,
    /// what the query around it calls the column
    pub names: Vec<String>,
}

impl<'a> Binder<'a> {
    /// `OpenerFileSystem::VerifyCanAccessFile`: with `enable_external_access` off, only the
    /// allowed paths and directories can be read or written.
    pub(crate) fn check_file_access(&self, path: &str) -> Result<()> {
        // `VirtualFileSystem::FindFileSystem`: a local path needs the LocalFileSystem
        if self.options.local_file_system_disabled && !path.contains("://") {
            return Err(Error::new(
                ErrorKind::Permission,
                "File system LocalFileSystem has been disabled by configuration",
            ));
        }
        match &self.options.file_access {
            Some(access) => access.check(path, false),
            None => Ok(()),
        }
    }

    /// [`Self::check_file_access`] of a path that may be a folder, such as that of an Iceberg table: one of
    /// `allowed_directories` may be named itself.
    pub(crate) fn check_named_path(&self, path: &str) -> Result<()> {
        match &self.options.file_access {
            Some(access) if access.can_access(path, true) && !self.options.local_file_system_disabled => Ok(()),
            _ => self.check_file_access(path),
        }
    }

    pub fn new(catalog: &'a Catalog) -> Self {
        Self::with_options(catalog, BindOptions::default())
    }

    pub fn with_options(catalog: &'a Catalog, options: BindOptions) -> Self {
        let mut binder = Self {
            catalog,
            options,
            bind_context: BindContext::default(),
            next_table_index: 0,
            column_orders: std::collections::HashMap::new(),
            copy_json: false,
            copy_from: false,
            copy_geojson: None,
            table_function_argument: false,
            identifier_conversion_allowed: false,
            defining: false,
            unnamed_subquery_index: 1,
            entry_columns: Default::default(),
            aggregates: None,
            aggregate_error: "Aggregate functions are not supported here",
            session: None,
            lambda_scopes: Vec::new(),
            inaccessible_lambdas: 0,
            windows: None,
            window_error: "Window functions are not supported here",
            inside_window: false,
            alias_fallback: Vec::new(),
            later_select_aliases: None,
            outer_aliases: Vec::new(),
            refused_aliases: Vec::new(),
            left_of_join: Vec::new(),
            null_extended: std::collections::HashSet::new(),
            row_marks: Default::default(),
            mark_columns: Default::default(),
            grouped: false,
            inside_try: false,
            loading: false,
            binding_correlated: false,
            subquery_group_expressions: false,
            bound_views: Vec::new(),
            search_schema: None,
            view_database: None,
            macro_database: None,
            in_definition: false,
            binding_write_target: false,
            binding_checked_name: false,
            foreign_databases: Vec::new(),
            read_entries: Arc::default(),
            used_types: Arc::default(),
            listed_rows: Arc::default(),
            read_macros: Arc::default(),
            system_table_function: false,
            system_macro_depth: 0,
            table_function_name: String::new(),
            extract_names: None,
            row_subquery: false,
            bound_macros: Vec::new(),
            macro_arguments: Vec::new(),
            macro_depth: 0,
            query_depth: 0,
            levels: 0,
            deepest: Arc::default(),
            unnest_level: 0,
            parameters: None,
            ctes: Vec::new(),
            ctes_being_bound: Vec::new(),
            outer_contexts: Vec::new(),
            correlated: Arc::default(),
            working_tables: Vec::new(),
            replacement_scope: None,
            replacement_depth: 0,
            where_hint: None,
            merge_action_column: false,
            returning_row_id: false,
            pending_outer_aggregate: Arc::default(),
        };
        // the transition tables of the trigger whose body this binds
        if let Some(scope) = crate::planner::trigger_scope::current() {
            for table in &scope.tables {
                binder.working_tables.push(WorkingTable {
                    name: table.name.clone(),
                    names: table.names.clone(),
                    types: table.types.clone(),
                    recurring_types: table.types.clone(),
                    rows: table.rows.clone(),
                    recurring: table.rows.clone(),
                    used: Arc::new(AtomicBool::new(false)),
                    ctes: 0,
                });
            }
        }
        binder
    }

    /// `Binder::BindView` + `BindCreateViewInfo`: checks the query of a view being created.
    pub fn bind_create_view(
        &mut self,
        query: &ast::SelectStatement,
        aliases: &[String],
        schema: &str,
    ) -> Result<(Vec<(String, String)>, crate::catalog::ViewColumns)> {
        // a DML or COPY body would run each time the view is read
        for (_, cte) in &query.node.cte_map.0 {
            match cte.query.kind {
                ast::QueryNodeKind::Insert(_) | ast::QueryNodeKind::Update(_) | ast::QueryNodeKind::Delete(_) => {
                    return Err(binder_error(
                        "DML statements (INSERT/UPDATE/DELETE) are not allowed as CTE bodies inside a VIEW",
                    ));
                }
                ast::QueryNodeKind::Copy(_) => {
                    return Err(binder_error(
                        "COPY statements are not allowed as CTE bodies inside a VIEW",
                    ));
                }
                _ => {}
            }
        }
        self.search_schema = Some(schema.to_string());
        self.defining = true;
        let bound = self.bind_select_statement(query)?;
        let columns = crate::catalog::ViewColumns {
            names: bound.names.clone(),
            types: bound.types.clone(),
        };
        stack::with_levels(self.levels_below(), || drop(bound));
        if aliases.len() > columns.names.len() {
            return Err(binder_error("More VIEW aliases than columns in query result"));
        }
        let mut read = self.read_entries.lock().expect("not poisoned").clone();
        read.dedup();
        Ok((read, columns))
    }

    /// That what is bound reads the table or view `name` of `schema`.
    fn note_read(&self, schema: &str, name: &str) {
        let mut read = self.read_entries.lock().expect("not poisoned");
        if !read.iter().any(|(s, n)| s == schema && n == name) {
            read.push((schema.to_string(), name.to_string()));
        }
    }

    /// `error`, unless the column it did not find is one a LATERAL join could read.
    fn lateral_error(&self, names: &[String], error: Error) -> Error {
        let names_column = |context: &BindContext| match names {
            [column] => !context.matching_bindings(column).is_empty(),
            [table, column] => context
                .bindings
                .iter()
                .any(|b| b.alias.eq_ignore_ascii_case(table) && b.column_index(column).is_some()),
            _ => false,
        };
        if self.outer_contexts.iter().any(names_column) {
            crate::unported("correlated subqueries")
        } else if self.left_of_join.iter().any(names_column) {
            crate::unported("LATERAL joins")
        } else {
            error
        }
    }

    /// `Binder::CreateBinder` for a query inside of this one: it numbers tables on from here and
    /// knows what is being bound around it, but none of the columns.
    fn child_binder(&self) -> Binder<'a> {
        self.child_binder_in(self.catalog)
    }

    /// [`Self::child_binder`] for what is defined in another catalog.
    fn child_binder_in<'b>(&self, catalog: &'b Catalog) -> Binder<'b> {
        let mut binder = Binder::with_options(catalog, self.options.clone());
        binder.view_database = self.view_database.clone();
        binder.macro_database = self.macro_database.clone();
        binder.in_definition = self.in_definition;
        binder.next_table_index = self.next_table_index;
        binder.query_depth = self.query_depth;
        binder.levels = self.levels;
        binder.deepest = self.deepest.clone();
        binder.bound_views = self.bound_views.clone();
        binder.bound_macros = self.bound_macros.clone();
        binder.macro_arguments = self.macro_arguments.clone();
        binder.search_schema = self.search_schema.clone();
        binder.foreign_databases = self.foreign_databases.clone();
        binder.read_entries = self.read_entries.clone();
        binder.used_types = self.used_types.clone();
        binder.listed_rows = self.listed_rows.clone();
        binder.read_macros = self.read_macros.clone();
        binder.system_macro_depth = self.system_macro_depth;
        binder.table_function_name = self.table_function_name.clone();
        binder.extract_names = self.extract_names.clone();
        binder.defining = self.defining;
        binder.parameters = self.parameters.clone();
        binder.ctes = self.ctes.clone();
        binder.ctes_being_bound = self.ctes_being_bound.clone();
        binder.outer_contexts = self.outer_contexts.clone();
        binder.outer_aliases = self.outer_aliases.clone();
        binder.refused_aliases = self.refused_aliases.clone();
        binder.session = self.session.clone();
        binder.correlated = self.correlated.clone();
        binder.pending_outer_aggregate = self.pending_outer_aggregate.clone();
        binder.working_tables = self.working_tables.clone();
        binder.replacement_scope = self.replacement_scope.clone();
        binder.replacement_depth = self.replacement_depth;
        binder
    }

    /// `Binder::GenerateTableIndex`.
    /// The order of the columns of the scan at `table_index`, kept as the binder reads them.
    fn column_order(&mut self, table_index: usize) -> crate::execution::multi_file::ColumnOrder {
        self.column_orders.entry(table_index).or_default().clone()
    }

    fn generate_table_index(&mut self) -> usize {
        let index = self.next_table_index;
        self.next_table_index += 1;
        index
    }

    /// `Planner::CreatePlan`: binds and plans one statement.
    pub fn bind(&mut self, statement: &Statement) -> Result<BoundStatement> {
        let mut bound = self.bind_statement(statement)?;
        stack::with_levels(self.levels_below(), || {
            crate::planner::subquery::flatten_subqueries(&mut bound.plan, &mut self.next_table_index);
            if self.options.delim_join_as_cte {
                crate::planner::delim_join_cte::rewrite_delim_joins(&mut bound.plan, &mut self.next_table_index);
            }
        });
        Ok(bound)
    }

    /// How many levels what this binder bound nests, for [`stack::with_levels`]: what goes over its plan, or drops it,
    /// recurses for each.
    pub fn levels_below(&self) -> usize {
        self.deepest.load(Ordering::Relaxed).saturating_sub(self.levels)
    }

    /// Binds something one level further inside, with room on the stack for it.
    fn nested<R>(&mut self, bind: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        if self.levels >= stack::MAX_LEVELS {
            return Err(binder_error(format!(
                "The query nests more than {} levels deep",
                stack::MAX_LEVELS
            )));
        }
        if stack::is_full() {
            return Err(binder_error(stack::TOO_DEEP));
        }
        self.levels += 1;
        self.deepest.fetch_max(self.levels, Ordering::Relaxed);
        let result = stack::ensure(|| bind(self));
        self.levels -= 1;
        result
    }

    /// `Binder::IncreaseDepth`: [`Self::nested`] for a query, of which `max_expression_depth` can be in each other.
    fn nested_query<R>(&mut self, bind: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        let limit = self.options.parser.max_expression_depth;
        if self.query_depth >= limit {
            return Err(binder_error(format!(
                "Max expression depth limit of {limit} exceeded. Use \"SET max_expression_depth TO x\" to increase the \
                 maximum expression depth."
            )));
        }
        self.query_depth += 1;
        // two levels, as a query can become an operator for each of its clauses
        self.levels += 1;
        let result = self.nested(bind);
        self.levels -= 1;
        self.query_depth -= 1;
        result
    }

    fn bind_statement(&mut self, statement: &Statement) -> Result<BoundStatement> {
        match statement {
            Statement::Select(select) => self.bind_select_statement(select),
            Statement::Insert(insert) => self.bind_insert(insert),
            Statement::Delete(delete) => self.bind_delete(delete),
            Statement::Update(update) => self.bind_update(update),
            Statement::Merge(merge) => self.bind_merge(merge),
            Statement::CreateTable(info) => self.bind_create_table(info),
            Statement::Copy(info) => self.bind_copy(info),
            // `Binder::Bind(CallStatement)`
            Statement::Call(function) => {
                let select = pintaildb_parser::parse_ast(&format!("SELECT * FROM {function}"))?.remove(0);
                let Statement::Select(select) = select else {
                    unreachable!("this text is a SELECT");
                };
                self.bind_select_statement(&select)
            }
            other => Err(crate::unported(format!("{} statements", statement_kind(other)))),
        }
    }
}

/// A short name for a statement kind, for "not supported" errors.
fn statement_kind(statement: &Statement) -> String {
    let debug = format!("{statement:?}");
    let name: String = debug.chars().take_while(|c| c.is_alphanumeric()).collect();
    name.to_uppercase()
}

/// Binds and resolves an expression that has no columns, e.g. a VALUES entry.
pub fn bind_constant_expression(catalog: &Catalog, expr: &pintaildb_parser::ast::Expr) -> Result<BoundExpr> {
    let mut binder = Binder::new(catalog);
    binder.bind_expression(expr)
}

impl Binder<'_> {
    /// An expression without a FROM clause, as the value of a SET.
    pub fn bind_value_expression(&mut self, expr: &pintaildb_parser::ast::Expr) -> Result<BoundExpr> {
        self.bind_expression(expr)
    }
}

// Ported from `ExpressionBinder::PushCollation` and the collation handling of
// `BoundComparisonExpression::TryBindComparison` @ rust-port-baseline
impl Binder<'_> {
    /// The `default_collation` of the session.
    pub(crate) fn default_collation(&self) -> String {
        self.session
            .as_ref()
            .map(|s| s.default_collation.clone())
            .unwrap_or_default()
    }

    /// `expr` with the collation of `ty` applied (`PushCollation`).
    pub(crate) fn collate(&self, expr: BoundExpr, ty: &LogicalType) -> Result<BoundExpr> {
        let default = self.default_collation();
        Ok(crate::planner::collation::push_collation(
            expr,
            ty,
            &default,
            crate::planner::collation::CollationType::AllCollations,
        )?
        .0)
    }

    /// `ExpressionBinder::CreateBoundComparison`: both sides cast to the type they compare in, with the collation
    /// they compare by.
    pub(super) fn create_bound_comparison(
        &self,
        op: ComparisonOp,
        left: BoundExpr,
        right: BoundExpr,
    ) -> Result<BoundExpr> {
        let originals = [left.return_type.clone(), right.return_type.clone()];
        let mut bound = expression::bind_comparison(op, left, right)?;
        if let BoundExprKind::Comparison { left, right, .. } = &mut bound.kind {
            let sides = vec![(**left).clone(), (**right).clone()];
            let [l, r]: [BoundExpr; 2] = self.collate_compared(&originals, sides)?.try_into().expect("two sides");
            (**left, **right) = (l, r);
        }
        Ok(bound)
    }

    /// The VARCHARs `exprs`, compared with each other, with the collation of their types
    /// (`originals`, before the casts) applied; an error if two of them disagree.
    pub(crate) fn collate_compared(&self, originals: &[LogicalType], exprs: Vec<BoundExpr>) -> Result<Vec<BoundExpr>> {
        // `ComparisonBind`: what is not a VARCHAR compares with the collation of its type (a TIMETZ
        // by its instant, an INTERVAL normalized, the fields and elements of a nested value)
        if exprs
            .iter()
            .any(|e| e.return_type.id() != pintaildb_common::types::LogicalTypeId::Varchar)
        {
            // the collations of the VARCHARs nested in either go to both (the comparison type)
            use crate::planner::collation::{FunctionCollations, apply_collations, extract_collations};
            let mut collations = FunctionCollations::default();
            for ty in originals.iter().chain(exprs.iter().map(|e| &e.return_type)) {
                extract_collations(ty, &mut collations)?;
            }
            return exprs
                .into_iter()
                .map(|e| {
                    let ty = apply_collations(&e.return_type, &collations);
                    self.collate(e, &ty)
                })
                .collect();
        }
        let mut collation: Option<String> = None;
        for ty in originals {
            let combined = crate::planner::collation::combined_collation(
                &LogicalType::VARCHAR.with_collation(collation.as_deref()),
                ty,
            )?;
            collation = combined;
        }
        let ty = LogicalType::VARCHAR.with_collation(collation.as_deref());
        exprs.into_iter().map(|e| self.collate(e, &ty)).collect()
    }
}

impl Binder<'_> {
    /// `storage_compatibility_version`: what serialized objects are written for.
    pub(super) fn storage_compatibility(&self) -> pintaildb_common::serializer::StorageVersion {
        use pintaildb_common::serializer::StorageVersion;
        self.session
            .as_ref()
            .and_then(|session| (session.setting)("storage_compatibility_version").ok())
            .and_then(|value| value.try_to_string().ok())
            .and_then(|name| StorageVersion::from_name(&name))
            .unwrap_or(StorageVersion::DEFAULT)
    }
}
