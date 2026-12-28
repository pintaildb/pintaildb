// Ported from the INDEX_ENTRY case of cpp-baseline/src/planner/binder/statement/bind_create.cpp and
// cpp-baseline/src/planner/expression_binder/index_binder.cpp @ rust-port-baseline
//
//! Binds CREATE INDEX.

use super::{Binder, Binding, binder_error};
use crate::catalog::{IndexCatalogEntry, TableCatalogEntry, TableOrView, UnboundKey, missing_entry};
use crate::planner::column_binding_resolver::resolve_expression;
use crate::planner::expression::{BoundExpr, BoundExprKind, ColumnBinding};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_parser::ast::{
    CreateInfo, CreateKind, Expr, ExprKind, OnCreateConflict, sql_identifier, sql_quoted_identifier,
};
use pintaildb_parser::transformer::visit_expr_mut;
use std::sync::Arc;

const SIDE_EFFECTS: &str =
    "Index keys cannot contain expressions with side effects. They also cannot depend on settings such as TimeZone.";

/// What depends on the session or the query, which a key can't: the next one would differ.
const SESSION_FUNCTIONS: [&str; 19] = [
    "now",
    "today",
    "get_current_time",
    "get_current_timestamp",
    "current_date",
    "current_time",
    "current_timestamp",
    "current_localtime",
    "current_localtimestamp",
    "transaction_timestamp",
    "txid_current",
    "current_transaction_id",
    "getvariable",
    "current_setting",
    "current_schema",
    "current_schemas",
    "current_database",
    "current_catalog",
    "current_query",
];

/// Whether an expression reads the session's `TimeZone` or `Calendar` (with ICU loaded), as C++ finds with
/// `RequiresRebind`: a function the ICU extension registers as `CONSISTENT_WITHIN_QUERY`, also in a lambda, or a cast
/// that converts a value into or out of a type with a time zone. Another session would bind the key again under its
/// own settings.
fn reads_time_zone(expr: &BoundExpr) -> bool {
    let here = match &expr.kind {
        BoundExprKind::Function { function, children, .. } => {
            let arguments: Vec<LogicalType> = children.iter().map(|c| c.return_type.clone()).collect();
            match function.name.as_str() {
                // the epoch is read from the instant; any other part, or one that is not constant, from the calendar
                "date_part" | "datepart" if children.len() == 2 => !epoch_parts(&children[0]),
                // `strptime` reads the settings only for a format with a time zone, which makes it TIMESTAMPTZ
                "strptime" | "try_strptime" => zoned_leaf(&expr.return_type),
                name => crate::planner::expression::is_consistent_within_query(name, &arguments, true),
            }
        }
        BoundExprKind::Cast { child, .. } => cast_reads_time_zone(&child.return_type, &expr.return_type),
        BoundExprKind::ListLambda { body, .. } => reads_time_zone(body),
        _ => false,
    };
    here || expr.children().into_iter().any(reads_time_zone)
}

/// Whether an expression reads the time of the transaction, parses with the session, or writes a nested TIMESTAMPTZ in
/// its time zone. Older versions made indexes with such keys, and their files are opened and written as before.
fn reads_session(expr: &BoundExpr) -> bool {
    let here = match &expr.kind {
        BoundExprKind::Function { function, children, .. } => match function.name.as_str() {
            // the age of one timestamp is taken at the start of the transaction
            "age" => children.len() == 1,
            "json_serialize_sql" | "json_serialize_plan" | "json_deserialize_sql" => true,
            // JSON has the texts of its values, also of nested ones, in the time zone of the session
            name if crate::function::json::is_json_function(name) => {
                crate::function::icu::current().is_some() && children.iter().any(|c| zoned(&c.return_type))
            }
            _ => false,
        },
        BoundExprKind::ListLambda { body, .. } => reads_session(body),
        _ => false,
    };
    here || expr.children().into_iter().any(reads_session)
}

/// Whether a `date_part` specifier is the epoch, or a constant list of only epochs (`PartCodeStability`).
fn epoch_parts(specifier: &BoundExpr) -> bool {
    let BoundExprKind::Constant(value) = &specifier.kind else {
        return false;
    };
    let is_epoch = |v: &Value| {
        v.try_to_string()
            .ok()
            .and_then(|p| pintaildb_common::types::DatePart::parse(&p))
            == Some(pintaildb_common::types::DatePart::Epoch)
    };
    match value.data() {
        pintaildb_common::value::ValueData::List(items) => !items.is_empty() && items.iter().all(is_epoch),
        _ => !value.is_null() && is_epoch(value),
    }
}

fn zoned_leaf(ty: &LogicalType) -> bool {
    matches!(ty.id(), LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs)
}

fn zoned(ty: &LogicalType) -> bool {
    ty.contains_id(LogicalTypeId::TimestampTz) || ty.contains_id(LogicalTypeId::TimestampTzNs)
}

/// Whether a cast from `source` to `target` converts some value with ICU's casts, which read the time zone: of
/// nested types, those of the elements, members and fields; of a union, only the member the cast selects.
fn cast_reads_time_zone(source: &LogicalType, target: &LogicalType) -> bool {
    use LogicalTypeId as T;
    if source == target || (!zoned(source) && !zoned(target)) {
        return false;
    }
    match (source.id(), target.id()) {
        // a MAP is a LIST of STRUCT(key, value)
        (T::List | T::Array | T::Map, T::List | T::Array | T::Map) => {
            match (source.child_type(), target.child_type()) {
                (Some(from), Some(to)) => cast_reads_time_zone(from, to),
                _ => true,
            }
        }
        (T::Struct, T::Struct) => {
            let (from, to) = (source.struct_children(), target.struct_children());
            from.len() != to.len()
                || from
                    .iter()
                    .zip(to.iter())
                    .any(|((_, a), (_, b))| cast_reads_time_zone(a, b))
        }
        // the members of a UNION follow its tag
        (from, T::Union) if from != T::Union => {
            let members = &target.struct_children()[1..];
            !members.iter().any(|(_, member)| member == source)
                && members.iter().any(|(_, member)| cast_reads_time_zone(source, member))
        }
        // a timestamp with a time zone in another unit is the same instant
        _ if zoned_leaf(source) && zoned_leaf(target) => false,
        _ => true,
    }
}

/// Whether an unbound key casts a literal to a type with a time zone, which reads the session's `TimeZone` while
/// binding and leaves a constant behind.
fn casts_literal_to_time_zone(expression: &Expr) -> bool {
    let mut found = false;
    visit_expr_mut(&mut expression.clone(), &mut |e: &mut Expr| {
        if let ExprKind::Cast { child, target, .. } = &e.kind
            && matches!(child.kind, ExprKind::Constant(_))
        {
            let name = target.to_string().to_ascii_lowercase();
            if name.starts_with("timestamptz")
                || name.starts_with("timestamp with time zone")
                || name.starts_with("timestamp_tz")
            {
                found = true;
            }
        }
    });
    found
}

/// A type as C++ prints it, which quotes the members of a UNION that are keywords.
fn type_name(ty: &LogicalType) -> String {
    if ty.id() != LogicalTypeId::Union {
        return ty.to_string();
    }
    let members = ty.struct_children().iter().skip(1);
    let members: Vec<String> = members
        .map(|(name, ty)| format!("{} {ty}", sql_identifier(name)))
        .collect();
    format!("UNION({})", members.join(", "))
}

impl Binder<'_> {
    /// [`Self::bind_create_index`] of an index of a file that is being opened.
    pub fn bind_stored_index(
        &mut self,
        info: &CreateInfo,
    ) -> Result<Option<(Arc<TableCatalogEntry>, IndexCatalogEntry)>> {
        self.loading = true;
        self.bind_create_index(info)
    }

    /// The table and the index to add to it; `None` for an IF NOT EXISTS that finds the index.
    pub fn bind_create_index(
        &mut self,
        info: &CreateInfo,
    ) -> Result<Option<(Arc<TableCatalogEntry>, IndexCatalogEntry)>> {
        let CreateKind::Index {
            table,
            unique,
            index_type,
            expressions,
            ..
        } = &info.kind
        else {
            unreachable!("checked by the caller");
        };
        if info.temporary {
            return Err(binder_error("Temporary indexes are not supported"));
        }
        if !index_type.eq_ignore_ascii_case("ART") {
            return Err(binder_error(format!("Unknown index type: {index_type}")));
        }
        let schema = self
            .catalog
            .schema_with_entry(self.schema_of(&info.name)?.as_deref(), table)?;
        let table = match schema.get_entry(table) {
            Some(TableOrView::Table(table)) => table,
            Some(TableOrView::View(_)) => return Err(binder_error("can only create an index on a base table")),
            None => return Err(missing_entry("Table", table)),
        };
        let name = &info.name.name;
        if schema.get_index(name).is_some() {
            if info.on_conflict == OnCreateConflict::Ignore {
                return Ok(None);
            }
            return Err(Error::new(
                ErrorKind::Catalog,
                format!("Index with name {} already exists!", sql_quoted_identifier(name)),
            ));
        }
        let mut bound = Vec::with_capacity(expressions.len());
        let mut names = Vec::with_capacity(expressions.len());
        let mut columns = Vec::new();
        let mut unresolved = None;
        for expression in expressions {
            let (key, display) = match self.bind_index_expression(&table, expression, self.loading) {
                Err(error) if self.loading => {
                    // the columns it reads, which can't be dropped while the index is there
                    visit_expr_mut(&mut expression.clone(), &mut |e: &mut Expr| {
                        if let ExprKind::ColumnRef(names) = &e.kind
                            && let Some(column) = names.last().and_then(|name| table.column_index(name))
                            && !columns.contains(&column)
                        {
                            columns.push(column);
                        }
                    });
                    unresolved.get_or_insert_with(|| error.to_string());
                    let key = self.or_unresolved(Err(error), expression, &LogicalType::VARCHAR)?;
                    (key, expression.to_string())
                }
                bound => bound?,
            };
            key.clone().walk_mut(&mut |e| {
                if let BoundExprKind::Reference(column) = e.kind
                    && !columns.contains(&column)
                {
                    columns.push(column);
                }
            });
            names.push(match &expression.kind {
                ExprKind::ColumnRef(parts) => parts.last().expect("a column has a name").clone(),
                _ if self.calls_macro(&table, expression) => display,
                _ => expression.to_string(),
            });
            bound.push(key);
        }
        if columns.is_empty() {
            return Err(binder_error(
                "CREATE INDEX does not refer to any columns in the base table!",
            ));
        }
        Ok(Some((
            table,
            IndexCatalogEntry {
                name: name.clone(),
                unique: *unique,
                expressions: bound,
                names,
                columns,
                parsed: expressions.clone(),
                index_type: index_type.clone(),
                sql: info.to_string(),
                comment: None,
                storage_version: None,
                unbound: unresolved.map(|reason| Arc::new(UnboundKey::new(reason))),
            },
        )))
    }

    /// The key of `index`, whose file was opened without what it names, as this connection finds that now
    /// (`IndexBinder::BindIndex` of an `UnboundIndex`).
    pub fn bind_key_again(&self, table: &TableCatalogEntry, index: &IndexCatalogEntry) -> Result<Vec<BoundExpr>> {
        index
            .parsed
            .iter()
            .map(|expression| Ok(self.bind_index_expression(table, expression, true)?.0))
            .collect()
    }

    /// That no key of an index of `table` is still to be bound, as the rows of the table then can't change.
    pub(super) fn check_index_keys(&self, table: &TableCatalogEntry) -> Result<()> {
        let indexes = table.indexes.read();
        let unbound = indexes.iter().find_map(|index| Some((index, index.unbound_key()?)));
        let Some((index, key)) = unbound else {
            return Ok(());
        };
        Err(Error::new(
            ErrorKind::Catalog,
            format!(
                "Cannot change table {}, as the key of its index {} can't be evaluated (dropping the index helps): {}",
                sql_quoted_identifier(&table.name),
                sql_quoted_identifier(&index.name),
                key.reason()
            ),
        ))
    }

    /// `IndexBinder::BindExpression`. `stored` if the index is one that a file has already.
    fn bind_index_expression(
        &self,
        table: &TableCatalogEntry,
        expression: &Expr,
        stored: bool,
    ) -> Result<(BoundExpr, String)> {
        let mut error = None;
        visit_expr_mut(&mut expression.clone(), &mut |e: &mut Expr| match &e.kind {
            ExprKind::Function(function) if SESSION_FUNCTIONS.contains(&function.name.name.to_lowercase().as_str()) => {
                error = Some(SIDE_EFFECTS);
            }
            ExprKind::Subquery { .. } => error = Some("cannot use subquery in index expressions"),
            ExprKind::Window(_) => error = Some("window functions are not allowed in index expressions"),
            ExprKind::ColumnRef(names)
                if names.last().is_some_and(|n| n.eq_ignore_ascii_case("rowid"))
                    && table.column_index("rowid").is_none() =>
            {
                error = Some("cannot create an index on the rowid");
            }
            _ => {}
        });
        if let Some(error) = error {
            return Err(binder_error(error));
        }
        let mut binder = Binder::new(self.catalog);
        // the macros of the key are looked up along the connection's search path
        binder.session = self.session.clone();
        // (in another database its own first, where they are found when it is read back)
        if self.is_routed() {
            binder.search_schema = Some(table.schema.clone());
        }
        binder.aggregate_error = "aggregate functions are not allowed in index expressions";
        let table_index = binder.generate_table_index();
        if table.generated.is_empty() {
            binder.bind_context.add_binding(Binding {
                name_index: Default::default(),
                alias: table.name.clone(),
                schema: None,
                catalog: None,
                table_index,
                names: table.columns.iter().map(|c| c.name.clone()).collect(),
                types: table.types(),
                row_id: None,
                virtual_columns: Vec::new(),
                generated: Vec::new(),
            });
        } else {
            // a generated column is its expression over the stored columns (`ExpandGeneratedColumn`)
            let names = table.logical_columns().iter().map(|c| c.name.to_string()).collect();
            let mut binding = super::generated::table_binding(table, table.name.clone(), table_index, names);
            binding.row_id = None;
            binder.bind_context.add_binding(binding);
        }
        let mut bound = binder.bind_expression(expression)?;
        let display = bound.to_string();
        let bindings: Vec<ColumnBinding> = (0..table.columns.len())
            .map(|column| ColumnBinding::new(table_index, column))
            .collect();
        resolve_expression(&mut bound, &bindings)?;
        if bound.is_volatile()
            || (!stored && reads_session(&bound))
            || (crate::function::icu::current().is_some()
                && (reads_time_zone(&bound) || casts_literal_to_time_zone(expression)))
        {
            return Err(binder_error(SIDE_EFFECTS));
        }
        // lambda functions need a ClientContext to execute, which appends and deletes do not have
        let mut lambda = None;
        bound.clone().walk_mut(&mut |e| {
            if let BoundExprKind::ListLambda { kind, .. } = &e.kind {
                lambda.get_or_insert(match kind {
                    crate::planner::expression::LambdaKind::Transform => "list_transform",
                    crate::planner::expression::LambdaKind::Filter => "list_filter",
                    crate::planner::expression::LambdaKind::Reduce => "list_reduce",
                });
            }
        });
        if let Some(name) = lambda {
            return Err(binder_error(format!(
                "Index keys cannot contain lambda functions such as \"{name}\"."
            )));
        }
        if super::table_constraints::invalid_key_type(&bound.return_type) {
            return Err(Error::new(
                ErrorKind::InvalidType,
                format!(
                    "Invalid Type [{}]: Invalid type for index key.",
                    type_name(&bound.return_type)
                ),
            ));
        }
        Ok((bound, display))
    }

    /// Whether what a key was written as isn't what it is: C++ names the expression after expanding.
    fn calls_macro(&self, table: &TableCatalogEntry, expression: &Expr) -> bool {
        let schema = self.catalog.get_schema(&table.schema);
        let mut found = false;
        visit_expr_mut(&mut expression.clone(), &mut |e: &mut Expr| {
            if let ExprKind::Function(function) = &e.kind {
                found |= schema
                    .as_ref()
                    .is_some_and(|schema| schema.get_macro(&function.name.name, false).is_some());
            }
        });
        found
    }
}
