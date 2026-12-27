//! What the page needs around a cell's result: the catalog for the schema tree and autocomplete, a cell's plan, and
//! its whole result written to a file to download.
//!
//! The catalog is read on a connection of its own, so reading it never closes the result a cell has open; the
//! kernel's temporary tables and open transaction are added to it from what the kernel says of its session. The plan and the export run on the kernel, in the
//! notebook's session, and take the cell's last statement: the cell has run, so the statements before it have done
//! their work.

use crate::kernel::{Failure, Kernel};
use pintaildb::arrow::array::{Array, RecordBatch, StringArray};
use pintaildb::{Database, Error, ErrorKind};
use pintaildb_parser::ast::{QueryNodeKind, Statement};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Serialize, Debug)]
pub struct Schema {
    pub tables: Vec<Table>,
    /// the names of the functions, for autocomplete
    pub functions: Vec<String>,
    pub keywords: Keywords,
    /// the notebook's open transaction, if it has one
    pub transaction: Option<Transaction>,
}

/// The transaction a cell began and none has ended.
#[derive(Serialize, Debug)]
pub struct Transaction {
    /// a statement failed in it: it can only be rolled back
    pub aborted: bool,
    /// it wrote to a database
    pub changed: bool,
}

/// The SQL keywords, for autocomplete and for quoting a name the page puts in a cell.
#[derive(Serialize, Debug, Default)]
pub struct Keywords {
    pub all: Vec<String>,
    /// those a table or column name has to be quoted to be (every category but `unreserved`)
    pub reserved: Vec<String>,
}

#[derive(Serialize, Debug)]
pub struct Table {
    pub database: String,
    pub schema: String,
    pub name: String,
    pub view: bool,
    pub columns: Vec<Column>,
    /// a table's row count as the catalog keeps it (no scan); none for a view
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Serialize, Debug, Default)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    /// NULL isn't allowed (`NOT NULL`, or a primary key)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub not_null: bool,
    /// the column is (part of) the table's `primary key`, or of a `unique` one
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl Column {
    fn named(name: String, ty: String) -> Self {
        Column {
            name,
            ty,
            ..Column::default()
        }
    }
}

/// The tables and views of every attached database, with their columns, and the function names. (The catalog is
/// read as text, a cold path.)
pub fn schema(database: &Database) -> pintaildb::Result<Schema> {
    let mut connection = database.connect()?;
    let text = |result: &pintaildb::QueryResult, column: usize, row: usize| {
        result.value(column, row).try_to_string().unwrap_or_default()
    };
    let maybe = |result: &pintaildb::QueryResult, column: usize, row: usize| {
        let value = result.value(column, row);
        (!value.is_null()).then(|| value.try_to_string().unwrap_or_default())
    };
    type Name = (String, String, String);
    // views and their comments; tables with their row counts and comments
    let views = connection
        .query("SELECT database_name, schema_name, view_name, comment FROM pintaildb_views() WHERE NOT internal")?;
    let mut about: HashMap<Name, (bool, Option<u64>, Option<String>)> = HashMap::new();
    for r in 0..views.row_count() {
        let name = (text(&views, 0, r), text(&views, 1, r), text(&views, 2, r));
        about.insert(name, (true, None, maybe(&views, 3, r)));
    }
    let listed = connection.query(
        "SELECT database_name, schema_name, table_name, estimated_size, comment FROM pintaildb_tables() WHERE NOT internal",
    )?;
    for r in 0..listed.row_count() {
        let name = (text(&listed, 0, r), text(&listed, 1, r), text(&listed, 2, r));
        let rows = maybe(&listed, 3, r).and_then(|n| n.parse().ok());
        about.insert(name, (false, rows, maybe(&listed, 4, r)));
    }
    // the columns of a primary or unique key
    let keys = connection.query(
        "SELECT database_name, schema_name, table_name, constraint_type, unnest(constraint_column_names) \
         FROM pintaildb_constraints() WHERE constraint_type IN ('PRIMARY KEY', 'UNIQUE')",
    )?;
    let mut keyed: HashMap<(Name, String), &'static str> = HashMap::new();
    for r in 0..keys.row_count() {
        let name = (text(&keys, 0, r), text(&keys, 1, r), text(&keys, 2, r));
        let key = if text(&keys, 3, r) == "PRIMARY KEY" {
            "primary key"
        } else {
            "unique"
        };
        // a column in both is shown as the primary key's
        let at = keyed.entry((name, text(&keys, 4, r))).or_insert(key);
        if key == "primary key" {
            *at = key;
        }
    }
    let columns = connection.query(
        "SELECT database_name, schema_name, table_name, column_name, data_type, is_nullable, column_default, comment \
         FROM pintaildb_columns() WHERE NOT internal ORDER BY database_name, schema_name, table_name, column_index",
    )?;
    let mut tables: Vec<Table> = Vec::new();
    for r in 0..columns.row_count() {
        let (database, schema, name) = (text(&columns, 0, r), text(&columns, 1, r), text(&columns, 2, r));
        let column_name = text(&columns, 3, r);
        let key = keyed
            .get(&((database.clone(), schema.clone(), name.clone()), column_name.clone()))
            .copied();
        let column = Column {
            name: column_name,
            ty: text(&columns, 4, r),
            not_null: text(&columns, 5, r) == "false" || key == Some("primary key"),
            key,
            default: maybe(&columns, 6, r),
            comment: maybe(&columns, 7, r),
        };
        match tables.last_mut() {
            Some(t) if t.database == database && t.schema == schema && t.name == name => t.columns.push(column),
            _ => {
                let (view, rows, comment) = about
                    .remove(&(database.clone(), schema.clone(), name.clone()))
                    .unwrap_or_default();
                tables.push(Table {
                    database,
                    schema,
                    name,
                    view,
                    columns: vec![column],
                    rows,
                    comment,
                });
            }
        }
    }
    // a pragma is run with PRAGMA, not called in an expression
    let functions = connection
        .query("SELECT DISTINCT function_name FROM pintaildb_functions() WHERE function_type <> 'pragma' ORDER BY 1")?;
    let functions = (0..functions.row_count())
        .map(|r| text(&functions, 0, r))
        // operators (+, ~~, IS DISTINCT FROM) and the hidden helpers (__internal) are no names to complete
        .filter(|f| {
            !f.starts_with("__") && !f.contains(' ') && f.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
        })
        .collect();
    let keywords = connection.query("SELECT keyword_name, keyword_category FROM pintaildb_keywords() ORDER BY 1")?;
    let mut words = Keywords::default();
    for r in 0..keywords.row_count() {
        let name = text(&keywords, 0, r);
        if text(&keywords, 1, r) != "unreserved" {
            words.reserved.push(name.clone());
        }
        words.all.push(name);
    }
    Ok(Schema {
        tables,
        functions,
        keywords: words,
        transaction: None,
    })
}

impl Schema {
    /// The schema with what only the notebook's connection sees: its open transaction, and its temporary tables and
    /// views (a view without its columns, which the page knows of the named cells it ran).
    pub fn with_session(mut self, session: pintaildb::SessionState) -> Self {
        self.transaction = session.transaction.map(|t| Transaction {
            aborted: t.aborted,
            changed: t.changed,
        });
        self.tables.extend(session.temporary.into_iter().map(|entry| {
            Table {
                database: "temp".to_string(),
                schema: "main".to_string(),
                view: entry.rows.is_none(),
                name: entry.name,
                columns: entry
                    .columns
                    .into_iter()
                    .map(|c| Column::named(c.name, c.ty.to_string()))
                    .collect(),
                rows: entry.rows,
                comment: None,
            }
        }));
        self
    }
}

/// The first rows of a table or view, for the page to show without a cell; its row count when it is a table (a view
/// would run its query once more to count).
#[derive(Serialize, Debug)]
pub struct Peek {
    pub columns: Vec<Column>,
    /// the values as text, NULL as null
    pub rows: Vec<Vec<Option<String>>>,
    pub count: Option<u64>,
}

/// The most rows a peek shows.
pub const PEEK_ROWS: usize = 10;

/// The first [`PEEK_ROWS`] rows of `database.schema.name`, read on a connection of its own, so the result a cell has
/// open stays open. Values are shown as text (a cold path: ten rows).
pub fn peek(db: &Database, database: &str, schema: &str, name: &str, view: bool) -> pintaildb::Result<Peek> {
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let table = format!("{}.{}.{}", quote(database), quote(schema), quote(name));
    let mut connection = db.connect()?;
    let result = connection.query(&format!("SELECT * FROM {table} LIMIT {PEEK_ROWS}"))?;
    let columns = result
        .names
        .iter()
        .zip(&result.types)
        .map(|(name, ty)| Column::named(name.clone(), ty.to_string()))
        .collect();
    let rows = (0..result.row_count())
        .map(|r| {
            (0..result.column_count())
                .map(|c| {
                    let value = result.value(c, r);
                    (!value.is_null()).then(|| value.try_to_string().unwrap_or_default())
                })
                .collect()
        })
        .collect();
    let count = if view {
        None
    } else {
        let counted = connection.query(&format!("SELECT count(*) FROM {table}"))?;
        counted.value(0, 0).try_to_string().ok().and_then(|n| n.parse().ok())
    };
    Ok(Peek { columns, rows, count })
}

/// A column's profile, for the page to draw as it draws one of a result's (`profile.ts`): its rows and NULLs, about
/// how many values differ, the smallest and largest, the mean of numbers, and how the values spread (a histogram of
/// numbers with many values, else the commonest values).
#[derive(Serialize, Debug, Default)]
pub struct ColumnProfile {
    #[serde(rename = "type")]
    pub ty: String,
    /// the rows profiled: the table's, or a sample's
    pub rows: u64,
    pub nulls: u64,
    /// about how many values differ (`approx_count_distinct`)
    pub distinct: u64,
    /// numbers for a number column, else the text
    pub min: Option<serde_json::Value>,
    pub max: Option<serde_json::Value>,
    pub mean: Option<f64>,
    pub histogram: Option<Vec<Bin>>,
    pub top: Vec<Count>,
    /// the rows of the values not in `top`
    pub other: u64,
    /// the table's rows, when a sample of them was profiled
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampled_from: Option<u64>,
}

#[derive(Serialize, Debug)]
pub struct Bin {
    pub from: f64,
    pub to: f64,
    pub count: u64,
}

#[derive(Serialize, Debug)]
pub struct Count {
    pub value: String,
    pub count: u64,
}

/// A table with more rows than this is profiled from a sample of [`PROFILE_SAMPLE`] of them.
pub const PROFILE_SAMPLE_ABOVE: u64 = 10_000_000;
pub const PROFILE_SAMPLE: u64 = 1_000_000;
/// The commonest values given, and the bars of a histogram (as `profile.ts` has them).
const TOP: usize = 8;
const BINS: usize = 20;

/// Whether a type (as `pintaildb_columns` names it) holds numbers the histogram can place.
fn numeric(ty: &str) -> bool {
    matches!(
        ty,
        "TINYINT"
            | "SMALLINT"
            | "INTEGER"
            | "BIGINT"
            | "HUGEINT"
            | "UTINYINT"
            | "USMALLINT"
            | "UINTEGER"
            | "UBIGINT"
            | "UHUGEINT"
            | "FLOAT"
            | "DOUBLE"
    ) || ty.starts_with("DECIMAL")
}

/// The profile of `column` of `database.schema.name`, read on a connection of its own, so the result a cell has open
/// stays open. A few aggregates over one column; their answers (a handful of rows) are read as text, a cold path.
pub fn column_profile(
    db: &Database,
    database: &str,
    schema: &str,
    name: &str,
    column: &str,
) -> pintaildb::Result<ColumnProfile> {
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let table = format!("{}.{}.{}", quote(database), quote(schema), quote(name));
    let column = quote(column);
    let mut connection = db.connect()?;
    let number = |result: &pintaildb::QueryResult, c: usize, r: usize| -> Option<String> {
        let value = result.value(c, r);
        (!value.is_null()).then(|| value.try_to_string().unwrap_or_default())
    };
    let count = |result: &pintaildb::QueryResult, c: usize, r: usize| -> u64 {
        number(result, c, r).and_then(|n| n.parse().ok()).unwrap_or(0)
    };

    let typed = connection.query(&format!("SELECT {column} FROM {table} LIMIT 0"))?;
    let ty = typed.types.first().map(|t| t.to_string()).unwrap_or_default();
    let is_number = numeric(&ty);
    let total = connection.query(&format!("SELECT count(*) FROM {table}"))?;
    let total = count(&total, 0, 0);
    // a large table: a sample of its rows, kept on this connection so each question below asks the same rows
    let (source, sampled_from) = if total > PROFILE_SAMPLE_ABOVE {
        connection.query(&format!(
            "CREATE TEMP TABLE profiled AS SELECT {column} AS v FROM {table} \
             USING SAMPLE reservoir({PROFILE_SAMPLE} ROWS) REPEATABLE (1)"
        ))?;
        ("profiled".to_string(), Some(total))
    } else {
        (format!("(SELECT {column} AS v FROM {table})"), None)
    };
    // numbers are compared as numbers; anything else as its text, which orders dates and times too and also works for
    // lists and structs
    let value = if is_number { "v" } else { "v::VARCHAR" };
    let mean = if is_number { "avg(v)::DOUBLE" } else { "NULL::DOUBLE" };
    let stats = connection.query(&format!(
        "SELECT count(*), count(v), approx_count_distinct({value}), min({value})::VARCHAR, max({value})::VARCHAR, \
         {mean} FROM {source}"
    ))?;
    let rows = count(&stats, 0, 0);
    let present = count(&stats, 1, 0);
    // an estimate, which can come out a little above the values there are
    let distinct = count(&stats, 2, 0).min(present);
    let (min, max) = (number(&stats, 3, 0), number(&stats, 4, 0));
    let as_json = |v: Option<String>| {
        v.map(|text| match text.parse::<f64>() {
            Ok(n) if is_number && n.is_finite() => serde_json::json!(n),
            _ => serde_json::Value::String(text),
        })
    };
    let mut profile = ColumnProfile {
        ty,
        rows,
        nulls: rows - present,
        distinct,
        mean: number(&stats, 5, 0).and_then(|m| m.parse().ok()),
        sampled_from,
        ..ColumnProfile::default()
    };
    let low = min.as_deref().and_then(|m| m.parse::<f64>().ok());
    let high = max.as_deref().and_then(|m| m.parse::<f64>().ok());
    profile.min = as_json(min);
    profile.max = as_json(max);
    match (low, high) {
        // numbers with many values: equal-width bars from min to max
        (Some(lo), Some(hi)) if is_number && distinct > (TOP + 4) as u64 && hi > lo => {
            let width = (hi - lo) / BINS as f64;
            let bars = connection.query(&format!(
                "SELECT least({last}, floor((v::DOUBLE - {lo}) / {width}))::INTEGER AS bar, count(*) FROM {source} \
                 WHERE v IS NOT NULL GROUP BY bar",
                last = BINS - 1
            ))?;
            let mut histogram: Vec<Bin> = (0..BINS)
                .map(|b| Bin {
                    from: lo + b as f64 * width,
                    to: lo + (b + 1) as f64 * width,
                    count: 0,
                })
                .collect();
            for r in 0..bars.row_count() {
                let bar = number(&bars, 0, r).and_then(|b| b.parse::<usize>().ok());
                if let Some(bin) = bar.and_then(|b| histogram.get_mut(b)) {
                    bin.count += count(&bars, 1, r);
                }
            }
            profile.histogram = Some(histogram);
        }
        _ if present > 0 => {
            let top = connection.query(&format!(
                "SELECT v::VARCHAR AS value, count(*) AS n FROM {source} WHERE v IS NOT NULL GROUP BY value \
                 ORDER BY n DESC, value LIMIT {TOP}"
            ))?;
            profile.top = (0..top.row_count())
                .map(|r| Count {
                    value: number(&top, 0, r).unwrap_or_default(),
                    count: count(&top, 1, r),
                })
                .collect();
            profile.other = present - profile.top.iter().map(|t| t.count).sum::<u64>();
        }
        _ => {}
    }
    Ok(profile)
}

/// The most values [`choices`] gives.
pub const MAX_CHOICES: usize = 1000;

/// The values of an input's choice: those of the first column of `sql`'s last statement, first seen first, without
/// NULLs or repeats, at most [`MAX_CHOICES`]; and that column's type.
#[derive(Serialize, Debug)]
pub struct Choices {
    pub values: Vec<String>,
    #[serde(rename = "type")]
    pub ty: String,
    /// there were more values than are given
    pub more: bool,
}

/// [`Choices`] of `sql`, run on a connection of its own, so the result a cell has open stays open. (`sql` has its
/// inputs written in: a `SET` on another connection waits while a result is open.) Values are shown as text (a cold
/// path: the values of a picker).
pub fn choices(db: &Database, sql: &str) -> pintaildb::Result<Choices> {
    let mut connection = db.connect()?;
    let result = connection.query(sql)?;
    let ty = result
        .types
        .first()
        .map(|t| t.to_string())
        .ok_or_else(|| Error::new(ErrorKind::Invalid, "the query gives no column to pick from"))?;
    let mut seen = std::collections::HashSet::new();
    let mut values = Vec::new();
    let mut more = false;
    for r in 0..result.row_count() {
        let value = result.value(0, r);
        if value.is_null() {
            continue;
        }
        let text = value.try_to_string().unwrap_or_default();
        if seen.contains(&text) {
            continue;
        }
        if values.len() == MAX_CHOICES {
            more = true;
            break;
        }
        seen.insert(text.clone());
        values.push(text);
    }
    Ok(Choices { values, ty, more })
}

/// The last statement of `sql`, which the plan and the export are of, without the `;` that ends it.
pub fn last_statement(database: &Database, sql: &str) -> pintaildb::Result<String> {
    let mut connection = database.connect()?;
    let statement = connection
        .extract_statements(sql)?
        .pop()
        .ok_or_else(|| Error::new(ErrorKind::Parser, "there is no statement in the cell"))?;
    let mut text = statement.as_str();
    loop {
        let trimmed = text[..significant_end(text)].trim_end_matches(';');
        if trimmed.len() == text.len() {
            break;
        }
        text = trimmed;
    }
    Ok(text.to_string())
}

/// Where `sql` ends once the whitespace and comments after its last token are left out (`SELECT 1; -- done`).
fn significant_end(sql: &str) -> usize {
    let bytes = sql.as_bytes();
    let mut end = 0;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'-' if bytes.get(at + 1) == Some(&b'-') => {
                at = sql[at..].find('\n').map_or(bytes.len(), |n| at + n);
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at = sql[at + 2..].find("*/").map_or(bytes.len(), |n| at + 2 + n + 2);
            }
            quote @ (b'\'' | b'"') => {
                // to the closing quote; a doubled quote inside is part of the text
                at += 1;
                while at < bytes.len() {
                    if bytes[at] == quote {
                        if bytes.get(at + 1) == Some(&quote) {
                            at += 1;
                        } else {
                            break;
                        }
                    }
                    at += 1;
                }
                at = (at + 1).min(bytes.len());
                end = at;
            }
            c if c.is_ascii_whitespace() => at += 1,
            _ => {
                at += 1;
                end = at;
            }
        }
    }
    // a multi-byte character ends past its first byte; `end` stays on a boundary as it follows a whole one
    while !sql.is_char_boundary(end) {
        end += 1;
    }
    end
}

/// The first word of `statement`, upper-cased, after any comments and opening parentheses: `SELECT`, `INSERT`, ...
pub fn first_keyword(statement: &str) -> String {
    let mut rest = statement;
    loop {
        rest = rest.trim_start().trim_start_matches('(');
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, next)| next);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, next)| next);
        } else if rest.starts_with(|c: char| c.is_whitespace() || c == '(') {
            continue;
        } else {
            break;
        }
    }
    rest.chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_uppercase()
}

/// Whether `statement` is a query: one whose rows can be exported, and which `EXPLAIN ANALYZE` can run again without
/// changing anything. Statements that change data or the catalog (INSERT, CREATE, SET, ...) are not.
pub fn is_query(statement: &str) -> bool {
    let keyword = first_keyword(statement);
    // what comes after WITH, or a CTE itself, can write
    if keyword == "WITH" {
        return !writes(statement);
    }
    matches!(
        keyword.as_str(),
        "SELECT" | "FROM" | "VALUES" | "TABLE" | "DESCRIBE" | "DESC" | "SUMMARIZE" | "SHOW" | "PIVOT" | "UNPIVOT"
    )
}

/// Whether `statement`, which starts with WITH, changes data: an INSERT, UPDATE, DELETE, MERGE or COPY after its CTEs
/// or in one of them. One that can't be read counts as writing.
fn writes(statement: &str) -> bool {
    let Ok(parsed) = pintaildb_parser::parse_ast(statement) else {
        return true;
    };
    parsed.iter().any(|statement| match statement {
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_)
        | Statement::Copy(_) => true,
        Statement::Select(select) => select.node.cte_map.0.iter().any(|(_, cte)| {
            matches!(
                cte.query.kind,
                QueryNodeKind::Insert(_)
                    | QueryNodeKind::Update(_)
                    | QueryNodeKind::Delete(_)
                    | QueryNodeKind::Merge(_)
                    | QueryNodeKind::Copy(_)
            )
        }),
        _ => false,
    })
}

/// The refusal of `what` (an export, or a plan that runs) for a statement that isn't a query.
fn not_a_query(what: &str, statement: &str) -> Failure {
    let keyword = first_keyword(statement);
    let named = if keyword.is_empty() {
        "this statement".to_string()
    } else {
        format!("a {keyword} statement")
    };
    Failure::Sql(Error::new(
        ErrorKind::InvalidInput,
        format!("{what} works on a query (SELECT, WITH, FROM, ...); the cell's last statement is {named}"),
    ))
}

/// What a result is filtered and sorted by when its query runs again ([`refined`]): the filter and sort of the grid,
/// on the server, for a result with more rows than the page has read.
#[derive(Deserialize, Debug, Default)]
pub struct Refine {
    #[serde(default)]
    pub filter: Option<FilterBy>,
    #[serde(default)]
    pub sort: Option<SortBy>,
}

/// The rows whose text has `text` in it (case aside) in any of `columns`; NULL never matches.
#[derive(Deserialize, Debug)]
pub struct FilterBy {
    pub text: String,
    pub columns: Vec<String>,
}

/// One column, up or down; NULL last either way, as the grid sorts.
#[derive(Deserialize, Debug)]
pub struct SortBy {
    pub column: String,
    #[serde(default)]
    pub descending: bool,
}

/// `statement`, a query, filtered and sorted as `refine` says: its rows as they are when there is nothing to do.
pub fn refined(statement: &str, refine: &Refine) -> String {
    // on a line of its own: a comment at the statement's end can't take the parenthesis with it
    let mut sql = format!("SELECT * FROM (\n{statement}\n) AS refined");
    if let Some(filter) = &refine.filter {
        let text = filter.text.trim().to_lowercase();
        if !text.is_empty() && !filter.columns.is_empty() {
            let needle = quote_literal(&text);
            let any: Vec<String> = filter
                .columns
                .iter()
                .map(|c| format!("strpos(lower(CAST({} AS VARCHAR)), {needle}) > 0", quote_name(c)))
                .collect();
            sql.push_str(&format!("\nWHERE {}", any.join(" OR ")));
        }
    }
    if let Some(sort) = &refine.sort {
        let way = if sort.descending { "DESC" } else { "ASC" };
        sql.push_str(&format!("\nORDER BY {} {way} NULLS LAST", quote_name(&sort.column)));
    }
    sql
}

/// A chart of a result as the page asks the engine for it: its columns by their place in the result (two may share a
/// name), and what to do with the rows that share an x.
#[derive(Deserialize, Debug)]
pub struct ChartBy {
    pub x: usize,
    #[serde(default)]
    pub y: Vec<usize>,
    /// a column whose values each get a series of their own
    #[serde(default)]
    pub by: Option<usize>,
    /// `none` (every row a point), `sum`, `avg`, `count`, `min` or `max`
    pub aggregate: String,
}

/// The most groups a chart of a result is given: more than any chart draws, which samples or cuts them.
pub const CHART_GROUPS: usize = 100_000;
/// The rows of a sample a chart of every row is drawn from.
pub const CHART_SAMPLE: usize = 50_000;
/// The values of the split column that get a series: the first that come.
pub const CHART_LINES: usize = 12;

/// The query that works out a chart of `source`'s rows in the engine. Its columns are `x`, then `by` when split,
/// then `y0`, `y1`, ... (DOUBLE; one `y0`, the row count, for `count`), in the order the result first has each x;
/// then `pintail_rows`, the rows charted, `pintail_groups`, the groups before [`CHART_GROUPS`] cut them (for `none`,
/// the rows before the sample), and `pintail_lines`, the values of the split column before [`CHART_LINES`] cut them.
/// Every row of the result is read: an aggregate is of them all, and `none` is an even sample of [`CHART_SAMPLE`]
/// rows kept in the result's order.
pub fn chart_sql(source: &str, chart: &ChartBy) -> Result<String, String> {
    let aggregate = match chart.aggregate.as_str() {
        a @ ("none" | "sum" | "avg" | "count" | "min" | "max") => a,
        other => return Err(format!("there is no aggregate {other}")),
    };
    if aggregate != "count" && chart.y.is_empty() {
        return Err("pick a number column to plot, or count the rows".to_string());
    }
    if chart.by == Some(chart.x) {
        return Err("a chart isn't split by the column across".to_string());
    }
    let last = chart.y.iter().chain(chart.by.iter()).fold(chart.x, |a, b| a.max(*b));
    let aliases: Vec<String> = (0..=last).map(|i| format!("c{i}")).collect();
    let mut sql = format!(
        "WITH pintail_numbered AS (\nSELECT *, row_number() OVER () AS pintail_rn, count(*) OVER () AS pintail_all \
         FROM (\n{source}\n) AS pintail_src({})\n)",
        aliases.join(", ")
    );
    let x = format!("c{}", chart.x);
    let mut select = vec![format!("{x} AS x")];
    let mut from = "pintail_numbered".to_string();
    let lines = match chart.by {
        Some(by) => {
            sql.push_str(&format!(
                ",\npintail_lines AS (SELECT c{by} AS v FROM pintail_numbered GROUP BY 1 ORDER BY min(pintail_rn) \
                 LIMIT {CHART_LINES})"
            ));
            from.push_str(&format!(
                " JOIN pintail_lines ON c{by} IS NOT DISTINCT FROM pintail_lines.v"
            ));
            select.push(format!("c{by} AS by"));
            format!("(SELECT count(*) FROM (SELECT DISTINCT c{by} FROM pintail_numbered))")
        }
        None => "1".to_string(),
    };
    if aggregate == "none" {
        for (k, y) in chart.y.iter().enumerate() {
            select.push(format!("CAST(c{y} AS DOUBLE) AS y{k}"));
        }
        select.push("count(*) OVER () AS pintail_rows".to_string());
        select.push("pintail_all AS pintail_groups".to_string());
        select.push(format!("{lines} AS pintail_lines"));
        sql.push_str(&format!(
            "\nSELECT {} FROM (SELECT * FROM {from} USING SAMPLE reservoir({CHART_SAMPLE} ROWS) REPEATABLE (1)) \
             ORDER BY pintail_rn",
            select.join(", ")
        ));
    } else {
        if aggregate == "count" {
            select.push("count(*) AS y0".to_string());
        } else {
            for (k, y) in chart.y.iter().enumerate() {
                select.push(format!("CAST({aggregate}(c{y}) AS DOUBLE) AS y{k}"));
            }
        }
        select.push("CAST(sum(count(*)) OVER () AS BIGINT) AS pintail_rows".to_string());
        select.push("count(*) OVER () AS pintail_groups".to_string());
        select.push(format!("{lines} AS pintail_lines"));
        let group = match chart.by {
            Some(by) => format!("{x}, c{by}"),
            None => x.clone(),
        };
        sql.push_str(&format!(
            "\nSELECT {} FROM {from} GROUP BY {group} ORDER BY min(pintail_rn) LIMIT {CHART_GROUPS}",
            select.join(", ")
        ));
    }
    Ok(sql)
}

/// The refusal of a chart on the server for a statement that isn't a query.
pub fn refuse_chart(statement: &str) -> Option<Failure> {
    (!is_query(statement)).then(|| not_a_query("A chart of the whole result", statement))
}

/// The refusal of a filter or sort on the server for a statement that isn't a query.
pub fn refuse_refine(statement: &str) -> Option<Failure> {
    (!is_query(statement)).then(|| not_a_query("Filtering and sorting on the server", statement))
}

fn quote_name(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Runs `sql` on the kernel and reads its whole result.
pub fn run_to_end(kernel: &Kernel, sql: &str) -> Result<Vec<RecordBatch>, Failure> {
    let mut page = kernel.run(sql, crate::kernel::MAX_PAGE_ROWS)?;
    let mut batches = std::mem::take(&mut page.batches);
    while !page.done {
        page = kernel.page(page.id, crate::kernel::MAX_PAGE_ROWS)?;
        batches.append(&mut page.batches);
    }
    Ok(batches)
}

/// The plan of `statement` (`EXPLAIN`, or `EXPLAIN ANALYZE`, which runs it) as the text tree the shell prints.
pub fn explain(kernel: &Kernel, statement: &str, analyze: bool) -> Result<String, Failure> {
    // EXPLAIN ANALYZE runs the statement: an INSERT would insert again
    if analyze && !is_query(statement) {
        return Err(not_a_query("Explain analyze", statement));
    }
    let sql = format!("EXPLAIN {}\n{statement}\n", if analyze { "ANALYZE " } else { "" });
    let batches = run_to_end(kernel, &sql)?;
    let mut text = String::new();
    for batch in &batches {
        // explain_key, explain_value: the trees are in the values
        let Some(values) = batch
            .columns()
            .get(1)
            .and_then(|c| c.as_any().downcast_ref::<StringArray>())
        else {
            continue;
        };
        for i in 0..values.len() {
            if !values.is_null(i) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(values.value(i));
            }
        }
    }
    Ok(text)
}

/// A file format a result can be exported to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Csv,
    Parquet,
    Json,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Parquet => "parquet",
            Format::Json => "jsonl",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Format::Csv => "text/csv; charset=utf-8",
            Format::Parquet => "application/vnd.apache.parquet",
            Format::Json => "application/x-ndjson; charset=utf-8",
        }
    }

    pub(crate) fn options(self) -> &'static str {
        match self {
            Format::Csv => "FORMAT csv, HEADER",
            Format::Parquet => "FORMAT parquet",
            Format::Json => "FORMAT json",
        }
    }
}

/// A written export, waiting for the browser to fetch it once with its ticket.
pub struct Download {
    pub path: PathBuf,
    pub filename: String,
    pub format: Format,
    made: Instant,
}

/// How long an export waits to be fetched.
const DOWNLOAD_TTL: Duration = Duration::from_secs(120);

/// Exports written and not fetched yet, in a folder of this process's own.
pub struct Exports {
    dir: PathBuf,
    waiting: Mutex<HashMap<String, Download>>,
}

impl Exports {
    pub fn new() -> std::io::Result<Self> {
        sweep_old_folders();
        let dir = std::env::temp_dir().join(format!(
            "{FOLDER_PREFIX}{}-{}",
            std::process::id(),
            crate::new_token().unwrap_or_default()
        ));
        make_private_folder(&dir)?;
        Ok(Exports {
            dir,
            waiting: Mutex::new(HashMap::new()),
        })
    }

    /// Writes the result of `statement` to a file with `COPY`, in the kernel's session; answers with the ticket to
    /// fetch it with and its size.
    pub fn export(
        &self,
        kernel: &Kernel,
        statement: &str,
        format: Format,
        name: &str,
    ) -> Result<(String, u64), Failure> {
        self.forget_old();
        if !is_query(statement) {
            return Err(not_a_query("Export", statement));
        }
        let ticket = crate::new_token().ok_or(Failure::Stopped)?;
        // another server's sweep may have taken the folder of one that was idle a day
        make_private_folder(&self.dir)
            .map_err(|e| Failure::Sql(Error::new(ErrorKind::Io, format!("no folder for the export: {e}"))))?;
        let path = self.dir.join(format!("{ticket}.{}", format.extension()));
        let shown = path.display().to_string();
        let quoted = shown.replace('\'', "''");
        // on lines of its own, so a comment at the statement's end doesn't swallow the closing parenthesis
        let sql = format!("COPY (\n{statement}\n) TO '{quoted}' ({})", format.options());
        if let Err(failure) = run_to_end(kernel, &sql) {
            // a COPY that failed or was stopped may have written part of the file
            let _ = std::fs::remove_file(&path);
            return Err(match failure {
                // the file's place is this process's business, not the cell's
                Failure::Sql(mut e) => {
                    e.message = e.message.replace(&shown, "the export file");
                    Failure::Sql(e)
                }
                other => other,
            });
        }
        let bytes = std::fs::metadata(&path)
            .map_err(|e| Failure::Sql(Error::new(ErrorKind::Io, format!("the export wrote no file: {e}"))))?
            .len();
        let filename = format!("{}.{}", file_stem(name), format.extension());
        self.waiting.lock().unwrap_or_else(|p| p.into_inner()).insert(
            ticket.clone(),
            Download {
                path,
                filename,
                format,
                made: Instant::now(),
            },
        );
        Ok((ticket, bytes))
    }

    /// The export of `ticket`, once: a second fetch finds nothing.
    pub fn take(&self, ticket: &str) -> Option<Download> {
        self.forget_old();
        self.waiting.lock().unwrap_or_else(|p| p.into_inner()).remove(ticket)
    }

    /// Deletes the exports nobody fetched in time.
    fn forget_old(&self) {
        let mut waiting = self.waiting.lock().unwrap_or_else(|p| p.into_inner());
        waiting.retain(|_, d| {
            let keep = d.made.elapsed() < DOWNLOAD_TTL;
            if !keep {
                let _ = std::fs::remove_file(&d.path);
            }
            keep
        });
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Exports {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The start of the names of the export folders, in the system's temporary folder.
const FOLDER_PREFIX: &str = "pintail-notebook-";

/// How old an export folder nothing has changed in is when a server starting removes it: one left by a server that
/// was killed (a server stopped by a signal removes its own).
const OLD_FOLDER: Duration = Duration::from_secs(24 * 60 * 60);

fn make_private_folder(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Removes the export folders of earlier servers that nothing has changed in for a day.
fn sweep_old_folders() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(FOLDER_PREFIX) {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .filter(|m| m.is_dir())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > OLD_FOLDER);
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// A name safe as a download's file name: letters, digits, `-`, `_` and `.`, at most 80 of them.
fn file_stem(name: &str) -> String {
    let stem: String = name
        .trim_end_matches(".pnb")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let stem = stem.trim_matches(['.', '_']);
    if stem.is_empty() {
        "result".into()
    } else {
        stem.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn refined_filters_and_sorts() {
        use super::{FilterBy, Refine, SortBy, refined, refuse_refine};
        let none = Refine::default();
        assert_eq!(refined("SELECT 1", &none), "SELECT * FROM (\nSELECT 1\n) AS refined");
        let both = Refine {
            filter: Some(FilterBy {
                text: "  O'Brien ".into(),
                columns: vec!["name".into(), "a\"b".into()],
            }),
            sort: Some(SortBy {
                column: "n".into(),
                descending: true,
            }),
        };
        assert_eq!(
            refined("FROM t -- all", &both),
            "SELECT * FROM (\nFROM t -- all\n) AS refined\nWHERE strpos(lower(CAST(\"name\" AS VARCHAR)), 'o''brien') > 0 \
             OR strpos(lower(CAST(\"a\"\"b\" AS VARCHAR)), 'o''brien') > 0\nORDER BY \"n\" DESC NULLS LAST"
        );
        // an empty filter, or one in no column, keeps every row
        let blank = Refine {
            filter: Some(FilterBy {
                text: " ".into(),
                columns: vec!["x".into()],
            }),
            sort: None,
        };
        assert!(!refined("SELECT 1", &blank).contains("WHERE"));
        assert!(refuse_refine("SELECT 1").is_none());
        assert!(refuse_refine("INSERT INTO t VALUES (1)").is_some());
    }

    use super::{file_stem, significant_end};

    #[test]
    fn comments_after_the_statement_are_left_out() {
        let cut = |sql: &str| sql[..significant_end(sql)].to_string();
        assert_eq!(cut("SELECT 1;\n-- done\n"), "SELECT 1;");
        assert_eq!(cut("SELECT 1 /* a */ ; /* b */"), "SELECT 1 /* a */ ;");
        assert_eq!(cut("SELECT '--x' AS s -- y"), "SELECT '--x' AS s");
        assert_eq!(cut("SELECT 'it''s'"), "SELECT 'it''s'");
        assert_eq!(cut("SELECT 'é' -- ü"), "SELECT 'é'");
    }

    #[test]
    fn download_names_are_plain() {
        assert_eq!(file_stem("reports/q1.pnb-cell 2"), "reports_q1.pnb-cell_2");
        assert_eq!(file_stem("../../etc/passwd"), "etc_passwd");
        assert_eq!(file_stem("\"; rm -rf"), "rm_-rf");
        assert_eq!(file_stem(""), "result");
    }
}
