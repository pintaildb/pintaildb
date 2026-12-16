//! The table functions of the C++ baseline's autocomplete extension (`extension/autocomplete`):
//! `check_peg_parser`, `sql_tokenize` and `sql_auto_complete`.

use super::{Binder, binder_error};
use crate::planner::logical::LogicalOperator;
use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_parser::ast::{FunctionExpr, TableRef};
use pintaildb_parser::autocomplete::{Candidate, CandidateType, CatalogProvider, Parameters};
use pintaildb_parser::matcher::SuggestionState;

/// The table functions this module binds.
pub(super) const AUTOCOMPLETE_FUNCTIONS: [&str; 3] = ["check_peg_parser", "sql_auto_complete", "sql_tokenize"];

impl Binder<'_> {
    /// Binds one of [`AUTOCOMPLETE_FUNCTIONS`]; their rows are known at bind time.
    pub(super) fn bind_autocomplete_function(
        &mut self,
        name: &str,
        call: &FunctionExpr,
        table_ref: &TableRef,
    ) -> Result<LogicalOperator> {
        let arguments: Vec<_> = call.args.iter().map(super::table_functions::named_argument).collect();
        let mut sql = None;
        let mut parameters = Parameters::default();
        for argument in &arguments {
            if name == "sql_auto_complete" && !argument.name.is_empty() {
                let value = self.constant_argument(&argument.expr)?;
                if value.is_null() {
                    return Err(binder_error(format!(
                        "sql_auto_complete {} cannot be NULL",
                        argument.name
                    )));
                }
                let count = crate::function::cast::cast_value(&value, &LogicalType::UBIGINT)?
                    .try_to_string()?
                    .parse::<usize>()
                    .unwrap_or(usize::MAX);
                match argument.name.to_lowercase().as_str() {
                    "max_suggestion_count" => parameters.max_suggestion_count = count,
                    "max_file_suggestion_count" => parameters.max_file_suggestion_count = count,
                    "max_exact_suggestion_count" => parameters.max_exact_suggestion_count = count,
                    _ => {
                        return Err(binder_error(format!(
                            "Invalid named parameter \"{}\" for function {name}",
                            argument.name
                        )));
                    }
                }
                continue;
            }
            if !argument.name.is_empty() || sql.is_some() {
                return Err(binder_error(format!(
                    "Function \"{name}\" expects 1 positional argument"
                )));
            }
            sql = Some(self.constant_argument(&argument.expr)?);
        }
        let Some(sql) = sql else {
            return Err(binder_error(format!(
                "Function \"{name}\" expects 1 positional argument, got 0"
            )));
        };
        if sql.is_null() {
            return Err(binder_error("sql_auto_complete first parameter cannot be NULL"));
        }
        let sql = crate::function::cast::cast_value(&sql, &LogicalType::VARCHAR)?.try_to_string()?;
        match name {
            "check_peg_parser" => {
                check_peg_parser(&sql)?;
                self.bind_rows(
                    table_ref,
                    name,
                    vec!["success".to_string()],
                    vec![LogicalType::BOOLEAN],
                    Vec::<Vec<Value>>::new(),
                )
            }
            "sql_auto_complete" => {
                let mut provider = BinderProvider { binder: self };
                let suggestions = pintaildb_parser::autocomplete::auto_complete(&sql, &mut provider, &parameters);
                let rows = suggestions
                    .into_iter()
                    .map(|s| {
                        vec![
                            Value::varchar(s.text),
                            Value::integer(s.start as i32),
                            Value::varchar(s.suggestion_type),
                            Value::ubigint(s.score as u64),
                            s.extra_char
                                .map_or_else(|| Value::null(LogicalType::VARCHAR), |c| Value::varchar(c.to_string())),
                        ]
                    })
                    .collect();
                let columns = [
                    ("suggestion", LogicalType::VARCHAR),
                    ("suggestion_start", LogicalType::INTEGER),
                    ("suggestion_type", LogicalType::VARCHAR),
                    ("suggestion_score", LogicalType::UBIGINT),
                    ("extra_char", LogicalType::VARCHAR),
                ];
                let (names, types) = columns.into_iter().map(|(n, t)| (n.to_string(), t)).unzip();
                self.bind_rows(table_ref, name, names, types, rows)
            }
            "sql_tokenize" => {
                let rows = pintaildb_parser::highlight_tokens(&sql)
                    .into_iter()
                    .map(|(start, kind, word)| {
                        vec![Value::integer(start as i32), Value::varchar(kind), Value::varchar(word)]
                    })
                    .collect();
                let names = vec!["start".to_string(), "token_type".to_string(), "word".to_string()];
                let types = vec![LogicalType::INTEGER, LogicalType::VARCHAR, LogicalType::VARCHAR];
                self.bind_rows(table_ref, name, names, types, rows)
            }
            _ => unreachable!("not an autocomplete function: {name}"),
        }
    }
}

/// `CheckPEGParserBind`: an error naming the token where the grammar stopped matching.
fn check_peg_parser(sql: &str) -> Result<()> {
    let Err(failure) = pintaildb_parser::recognize(sql) else {
        return Ok(());
    };
    let error_token = match failure.tokens.get(failure.position) {
        Some(text) if !text.is_empty() => text.clone(),
        _ => "<eof>".to_string(),
    };
    let token_list = failure
        .tokens
        .iter()
        .enumerate()
        .map(|(i, text)| format!("{}{i}:{text}", if i < 10 { " " } else { "" }))
        .collect::<Vec<_>>()
        .join("\n");
    Err(binder_error(format!(
        "Failed to parse query \"{sql}\" - did not consume all tokens (got to token {} - {error_token})\nTokens:\n{token_list}",
        failure.position
    )))
}

/// The built-in functions of the baseline's catalog, as `set<TAB>name` lines: the scalar set
/// (scalar, aggregate, window functions and macros), the table set (table functions and table
/// macros) and the pragmas. Made with the baseline's `pintaildb_functions()`, plus the four functions of
/// its autocomplete extension (`check_peg_parser`, `sql_auto_complete`, `sql_tokenize`,
/// `pintaildb_format_sql`), which PintailDB has built in and the baseline lists once the extension is loaded.
const BUILTIN_FUNCTION_NAMES: &str = include_str!("builtin_function_names.tsv");

/// `ClientContextCatalogProvider`: the names of the catalog, read from the system tables.
struct BinderProvider<'b, 'a> {
    binder: &'b mut Binder<'a>,
}

/// The rows of a system table, as text by column name; a missing table gives no rows.
struct Listing {
    names: Vec<String>,
    rows: Vec<Vec<Value>>,
}

impl Listing {
    fn text(&self, row: &[Value], column: &str) -> String {
        self.names
            .iter()
            .position(|n| n == column)
            .and_then(|i| row.get(i))
            .filter(|v| !v.is_null())
            .and_then(|v| v.try_to_string().ok())
            .unwrap_or_default()
    }

    fn flag(&self, row: &[Value], column: &str) -> bool {
        self.text(row, column) == "true"
    }
}

impl BinderProvider<'_, '_> {
    fn listing(&mut self, table: &str) -> Listing {
        match self.binder.system_table_rows(table) {
            Ok((names, _, rows)) => Listing { names, rows },
            Err(_) => Listing {
                names: Vec::new(),
                rows: Vec::new(),
            },
        }
    }

    /// `Catalog::GetAllEntries` of a catalog set of functions (`scalar`, `table` or `pragma`):
    /// (name, internal) of each one. The built-in ones are those of the baseline's catalog.
    fn functions(&mut self, kind: &str) -> Vec<(String, bool)> {
        let mut result: Vec<(String, bool)> = BUILTIN_FUNCTION_NAMES
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(k, _)| *k == kind)
            .map(|(_, name)| (name.to_string(), true))
            .collect();
        let listing = self.listing("pintaildb_functions");
        for row in &listing.rows {
            if listing.flag(row, "internal") {
                continue;
            }
            let set = match listing.text(row, "function_type").as_str() {
                "table" | "table_macro" => "table",
                "pragma" => "pragma",
                _ => "scalar",
            };
            if set == kind {
                result.push((listing.text(row, "function_name"), false));
            }
        }
        result
    }

    /// `GetAllTables(for_table_names)`: tables and views, then table functions (for table names) or
    /// scalar functions (for column names); column names leave out internal tables.
    fn table_names(&mut self) -> Vec<Candidate> {
        let mut result = Vec::new();
        for (table, column) in [("pintaildb_tables", "table_name"), ("pintaildb_views", "view_name")] {
            let listing = self.listing(table);
            for row in &listing.rows {
                // prioritize user-defined entries (views & tables)
                let bonus = if listing.flag(row, "internal") { 0 } else { 1 };
                result.push(Candidate::new(
                    listing.text(row, column),
                    SuggestionState::TableName,
                    bonus,
                ));
            }
        }
        for (name, _) in self.functions("table") {
            result.push(Candidate::new(name, SuggestionState::TableName, 0));
        }
        result
    }

    fn column_names(&mut self) -> Vec<Candidate> {
        let mut result = Vec::new();
        let listing = self.listing("pintaildb_columns");
        for row in &listing.rows {
            if listing.flag(row, "internal") {
                continue;
            }
            result.push(Candidate::new(
                listing.text(row, "column_name"),
                SuggestionState::ColumnName,
                3,
            ));
        }
        for (name, internal) in self.functions("scalar") {
            if name.starts_with(|c: char| "+-*/%^&|!<>=~@#".contains(c)) {
                continue;
            }
            let bonus = if internal { 0 } else { 2 };
            result.push(Candidate::new(name, SuggestionState::ColumnName, bonus));
        }
        result
    }

    fn named(&mut self, table: &str, column: &str, state: SuggestionState, extra_char: Option<char>) -> Vec<Candidate> {
        let listing = self.listing(table);
        listing
            .rows
            .iter()
            .map(|row| {
                let mut candidate = Candidate::new(listing.text(row, column), state, 0);
                candidate.extra_char = extra_char;
                candidate
            })
            .collect()
    }
}

impl CatalogProvider for BinderProvider<'_, '_> {
    fn candidates(&mut self, state: SuggestionState) -> Vec<Candidate> {
        match state {
            SuggestionState::CatalogName => self.named("pintaildb_databases", "database_name", state, Some('.')),
            SuggestionState::SchemaName => self.named("pintaildb_schemas", "schema_name", state, Some('.')),
            SuggestionState::TableName => self.table_names(),
            SuggestionState::ColumnName => self.column_names(),
            SuggestionState::TypeName => {
                let listing = self.listing("pintaildb_types");
                listing
                    .rows
                    .iter()
                    .map(|row| {
                        // prioritize user-defined types
                        let bonus = if listing.flag(row, "internal") { 0 } else { 1 };
                        let mut candidate = Candidate::new(listing.text(row, "type_name"), state, bonus);
                        candidate.candidate_type = CandidateType::Keyword;
                        candidate
                    })
                    .collect()
            }
            SuggestionState::ScalarFunctionName | SuggestionState::TableFunctionName | SuggestionState::PragmaName => {
                let kind = match state {
                    SuggestionState::ScalarFunctionName => "scalar",
                    SuggestionState::TableFunctionName => "table",
                    _ => "pragma",
                };
                self.functions(kind)
                    .into_iter()
                    .map(|(name, _)| Candidate::new(name, state, 0))
                    .collect()
            }
            SuggestionState::SettingName => {
                let Some(session) = self.binder.session.clone() else {
                    return Vec::new();
                };
                let mut result = Vec::new();
                let settings = (session.settings)();
                for setting in &settings {
                    result.push(Candidate::new(setting.name.clone(), state, 0));
                }
                for setting in &settings {
                    for alias in setting.aliases.iter() {
                        result.push(Candidate::new(alias.to_string(), state, 0));
                    }
                }
                result
            }
            _ => Vec::new(),
        }
    }

    fn file_candidates(&mut self, prefix: &mut String, start: &mut usize) -> Vec<Candidate> {
        // with `enable_external_access` off the file system is not searched
        if self.binder.options.file_access.is_some() {
            return Vec::new();
        }
        let absolute = prefix.starts_with('/');
        let mut search_dir = String::new();
        *start += prefix.len();
        let bytes = prefix.as_bytes();
        for i in (1..=bytes.len()).rev() {
            if bytes[i - 1] == b'/' || bytes[i - 1] == b'\\' {
                search_dir = prefix[..i - 1].to_string();
                *prefix = prefix[i..].to_string();
                break;
            }
            *start -= 1;
        }
        if search_dir.is_empty() {
            search_dir = if absolute { "/".to_string() } else { ".".to_string() };
        } else if let Some(rest) = search_dir.strip_prefix('~')
            && let Some(home) = std::env::var_os("HOME")
        {
            search_dir = format!("{}{rest}", home.to_string_lossy());
        }
        let Ok(entries) = std::fs::read_dir(&search_dir) else {
            return Vec::new();
        };
        let known = [".parquet", ".csv", ".tsv", ".csv.gz", ".tsv.gz", ".tbl"];
        let mut result = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            let mut score = 0;
            if is_dir && !name.starts_with('.') {
                score = 2;
            }
            if known.iter().any(|ext| name.ends_with(ext)) {
                score = 1;
            }
            let state = if is_dir {
                SuggestionState::Directory
            } else {
                SuggestionState::FileName
            };
            let mut candidate = Candidate::new(name, state, score);
            candidate.extra_char = Some(if is_dir { '/' } else { '\'' });
            candidate.candidate_type = CandidateType::Literal;
            result.push(candidate);
        }
        result
    }
}
