// Ported from cpp-baseline/src/function/pragma_function.cpp, the PRAGMA cases of
// cpp-baseline/src/parser/transform/statement/transform_pragma.cpp and PragmaHandler::HandlePragma of
// cpp-baseline/src/main/client_context.cpp @ rust-port-baseline
//
//! The PRAGMAs of functions an extension registered ([`UserPragma`]): their arguments are bound, the function gives
//! the SQL the pragma stands for, and that runs, one statement after the other.

use super::{ClientContext, MaterializedQueryResult, TEMP_SCHEMA};
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::catalog::{Catalog, TableConstraint};
use pintaildb_core::execution::expression_executor::evaluate_scalar;
use pintaildb_core::function::udf::{PragmaColumn, PragmaContext, UserPragma};
use pintaildb_core::planner::binder::bind_constant_expression;
use pintaildb_parser::ast::{Expr, ExprKind, sql_identifier};
use std::sync::Arc;

/// What the pragma function sees of the connection.
struct Context<'a> {
    connection: &'a ClientContext,
}

impl Context<'_> {
    fn catalog(&self, name: &str) -> Option<Arc<Catalog>> {
        if name.is_empty() {
            return Some(self.connection.catalog());
        }
        let database = self.connection.find_database(name)?;
        if Arc::ptr_eq(&database, &self.connection.db) {
            return Some(self.connection.catalog());
        }
        Some(database.catalog.clone())
    }
}

impl PragmaContext for Context<'_> {
    fn default_schema(&self, catalog: &str) -> Option<String> {
        if catalog.is_empty() {
            return Some(self.connection.search_path_for(&self.connection.db.name).default);
        }
        let database = self.connection.find_database(catalog)?;
        Some(self.connection.search_path_for(&database.name).default)
    }

    fn table(&self, catalog: &str, schema: &str, name: &str, must_exist: bool) -> Result<Option<Vec<PragmaColumn>>> {
        let Some(found) = self.catalog(catalog) else {
            if !must_exist {
                return Ok(None);
            }
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Catalog \"{catalog}\" does not exist!"),
            ));
        };
        let table = match found.get_table(Some(schema), name) {
            Ok(table) => table,
            Err(_) if !must_exist => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut columns: Vec<PragmaColumn> = table
            .columns
            .iter()
            .map(|column| PragmaColumn {
                name: column.name.clone(),
                ty: column.ty.clone(),
                not_null: column.not_null,
            })
            .collect();
        for constraint in &table.constraints {
            match constraint {
                TableConstraint::NotNull(index) => columns[*index].not_null = true,
                TableConstraint::Unique {
                    columns: key,
                    primary_key: true,
                    ..
                } => {
                    for index in key {
                        columns[*index].not_null = true;
                    }
                }
                _ => {}
            }
        }
        Ok(Some(columns))
    }

    fn schema_exists(&self, catalog: &str, schema: &str) -> bool {
        self.catalog(catalog)
            .is_some_and(|found| schema.eq_ignore_ascii_case(TEMP_SCHEMA) || found.get_schema(schema).is_some())
    }

    fn supports_triggers(&self, catalog: &str) -> bool {
        self.catalog(catalog).is_some_and(|found| {
            found
                .storage_version()
                .is_none_or(|version| version >= pintaildb_common::serializer::StorageVersion::V2_0_0)
        })
    }

    fn extension_loaded(&self, name: &str) -> bool {
        // what is compiled in is loaded
        ["parquet", "json", "fts"]
            .iter()
            .any(|loaded| loaded.eq_ignore_ascii_case(name))
    }
}

/// `TransformPragma`: a column reference as an argument is its name, as a string (qualified ones as they print).
fn pragma_argument(connection: &ClientContext, argument: &Expr) -> Result<Value> {
    if let ExprKind::ColumnRef(names) = &argument.kind {
        let text = match names.as_slice() {
            [name] => name.clone(),
            names => names
                .iter()
                .map(|name| sql_identifier(name))
                .collect::<Vec<_>>()
                .join("."),
        };
        return Ok(Value::varchar(text));
    }
    evaluate_scalar(&bind_constant_expression(&connection.catalog(), argument)?)
}

/// The value of an argument cast to the type of its parameter (`BindPragmaFunction`).
fn cast_argument(pragma: &str, value: Value, ty: &LogicalType) -> Result<Value> {
    if value.logical_type() == ty {
        return Ok(value);
    }
    pintaildb_core::function::cast::cast_value(&value, ty).map_err(|error| {
        Error::new(
            ErrorKind::Binder,
            format!(
                "No function matches the given name and argument types '{pragma}': {}",
                error.message
            ),
        )
    })
}

impl ClientContext {
    /// `PragmaHandler::HandlePragma` of a pragma function an extension registered: the SQL it gives, run.
    pub(super) fn run_user_pragma(
        &mut self,
        pragma: &UserPragma,
        parameters: &[Expr],
        named_parameters: &[(String, Expr)],
        under_lock: bool,
    ) -> Result<MaterializedQueryResult> {
        let name = pragma.name.as_str();
        let count = parameters.len();
        let arity_matches = match &pragma.varargs {
            Some(_) => count >= pragma.arguments.len(),
            None => count == pragma.arguments.len(),
        };
        if !arity_matches {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("No function matches the given name and argument types '{name}'"),
            ));
        }
        let mut values = Vec::with_capacity(count);
        for (at, parameter) in parameters.iter().enumerate() {
            let ty = pragma
                .arguments
                .get(at)
                .or(pragma.varargs.as_ref())
                .expect("the arity was checked");
            values.push(cast_argument(name, pragma_argument(self, parameter)?, ty)?);
        }
        let mut named = Vec::with_capacity(named_parameters.len());
        for (parameter, expr) in named_parameters {
            let Some((declared, ty)) = pragma
                .named_parameters
                .iter()
                .find(|(declared, _)| declared.eq_ignore_ascii_case(parameter))
            else {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!("Invalid named parameter \"{parameter}\" for function {name}"),
                ));
            };
            let value = pragma_argument(self, expr)?;
            let value = pintaildb_core::function::cast::cast_value(&value, ty).map_err(|error| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "Could not cast value {} to named parameter \"{declared}\" of type {ty}: {}",
                        value.try_to_string().unwrap_or_default(),
                        error.message
                    ),
                )
            })?;
            named.push((declared.clone(), value));
        }
        let sql = pragma.function.query(&Context { connection: self }, &values, &named)?;
        let mut result = Self::success();
        // each statement as if it were written at top level (`PragmaHandler::HandlePragmaStatements`),
        // so that one naming an attached database runs there; `under_lock`, the statement that runs the PRAGMA
        // holds the database's statement lock already
        // its statements let go of the copies of other databases, which no plan of this connection reads now: neither a
        // trigger nor a function can run a PRAGMA on the connection of the query that calls it
        debug_assert!(!self.others.is_read(), "a plan reads the other databases");
        let was_nested = self.nested;
        self.nested = was_nested || under_lock;
        let ran = pintaildb_parser::parse_ast(&sql).and_then(|statements| {
            statements.iter().try_for_each(|statement| {
                let ran = self.run_statement(statement);
                // those of a transaction stay
                self.keep_other_databases();
                self.others.next(self.id, &self.home);
                ran.map(|ran| result = ran)
            })
        });
        self.nested = was_nested;
        ran.map(|()| result)
    }
}
