//! `pintaildb.Relation`: a query built a step at a time (`pintaildb::Relation`, which is SQL text), bound when made, as
//! The C++ baseline's Python relations are, and run on its connection when its rows are asked for.

use crate::arrow_io;
use crate::error;
use crate::pytypes::PyTypes;
use crate::writers;
use crate::{ARROW_BATCH_ROWS, PyConnection, ResultSet, lock};
use pintaildb::arrow::datatypes::SchemaRef;
use pintaildb::arrow::record_batch::RecordBatch;
use pintaildb::{JoinKind, LogicalType, Relation, Value};
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyDict, PyList, PyString, PyTuple};
use pyo3_arrow::{PyRecordBatchReader, PyTable};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Rows `show` and `repr` print by default.
const SHOW_ROWS: usize = 20;

static UNNAMED: AtomicU64 = AtomicU64::new(1);

/// The alias of a relation that wasn't given one.
pub fn unnamed() -> String {
    format!("unnamed_relation_{}", UNNAMED.fetch_add(1, Ordering::Relaxed))
}

/// The values a relation's query is run with: those given to `sql(query, params=...)`, kept from that call and bound
/// at every read, and those of the relations it was built from.
#[derive(Clone, Default)]
pub enum Values {
    #[default]
    None,
    /// by position; `numbered` when the query has a numbered marker (`$1`, `?1`), which can't be renumbered when two
    /// relations with values combine
    Positional { values: Vec<Value>, numbered: bool },
    /// by name, lower case
    Named(HashMap<String, Value>),
}

impl Values {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    /// The values of a relation built from `left` and `right`, whose query has `left`'s query before `right`'s.
    fn combine(py: Python<'_>, left: &Self, right: &Self) -> PyResult<Self> {
        let refuse = |message: &str| error::raise(py, "InvalidInputException", message);
        Ok(match (left, right) {
            (Self::None, other) | (other, Self::None) => other.clone(),
            (
                Self::Positional {
                    values: a,
                    numbered: na,
                },
                Self::Positional {
                    values: b,
                    numbered: nb,
                },
            ) => {
                if *na || *nb {
                    return Err(refuse(
                        "Two relations made with params= can't be combined when one has a numbered parameter ($1, ?1); \
                         use ? or named parameters",
                    ));
                }
                Self::Positional {
                    values: [a.as_slice(), b.as_slice()].concat(),
                    numbered: false,
                }
            }
            (Self::Named(a), Self::Named(b)) => {
                let mut merged = a.clone();
                for (name, value) in b {
                    match merged.get(name) {
                        Some(existing) if existing != value => {
                            return Err(refuse(&format!(
                                "The parameter ${name} is given different values by the two relations being combined"
                            )));
                        }
                        _ => {
                            merged.insert(name.clone(), value.clone());
                        }
                    }
                }
                Self::Named(merged)
            }
            _ => {
                return Err(refuse(
                    "A relation with parameters by position can't be combined with one with parameters by name",
                ));
            }
        })
    }

    /// Runs `sql` with the values.
    pub fn run(&self, c: &mut pintaildb::Connection, sql: &str) -> pintaildb::Result<pintaildb::QueryResult> {
        match self {
            Self::None => c.query(sql),
            Self::Positional { values, .. } => {
                let statement = c.prepare(sql)?;
                c.execute(&statement, values)
            }
            Self::Named(values) => {
                let statement = c.prepare(sql)?;
                c.execute_named(&statement, values.clone())
            }
        }
    }
}

/// Whether `sql` has a numbered parameter marker (`$1`, `?1`) outside its strings, quoted names and comments.
pub fn has_numbered_marker(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'?' | b'$' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

#[pyclass(frozen, module = "pintaildb", name = "Relation")]
pub struct PyRelation {
    connection: Py<PyConnection>,
    relation: Relation,
    alias: String,
    names: Vec<String>,
    types: Vec<LogicalType>,
    /// the Python objects (dataframes, ...) the query reads, by lowercase name, kept from when it was bound
    objects: HashMap<String, Py<PyAny>>,
    /// the values its query is run with
    values: Values,
    /// the rows `fetchone` / `fetchmany` have not given yet
    result: Mutex<Option<ResultSet>>,
    /// for a join and filters over it: its FROM clause and conditions, so the next step can name the columns of
    /// either side by their alias (`a.id`)
    join: Option<JoinScope>,
}

#[derive(Clone)]
struct JoinScope {
    from: String,
    conditions: Vec<String>,
}

impl JoinScope {
    /// `SELECT {select} FROM ... WHERE ...` and `tail` (GROUP BY, ORDER BY).
    fn sql(&self, select: &str, tail: &str) -> String {
        let mut sql = format!("SELECT {select} FROM {}", self.from);
        if !self.conditions.is_empty() {
            sql.push_str(&format!(" WHERE ({})", self.conditions.join(") AND (")));
        }
        if !tail.is_empty() {
            sql.push(' ');
            sql.push_str(tail);
        }
        sql
    }
}

/// Binds `relation` on `connection`, which checks it and gives the names and types of its columns.
pub fn bind(
    py: Python<'_>,
    connection: &Bound<'_, PyConnection>,
    relation: Relation,
    alias: String,
    mut objects: HashMap<String, Py<PyAny>>,
    values: Values,
) -> PyResult<PyRelation> {
    let sql = relation.sql().to_owned();
    let (outcome, captured) = connection.get().engine(py, Some(&objects), |c| {
        if values.is_none() {
            let statement = c.prepare(&sql)?;
            return Ok(statement
                .result_columns()
                .map(|(names, types)| (names.to_vec(), types.to_vec())));
        }
        // the types of the columns depend on the values: bind them, reading no row
        let result = values.run(c, &format!("SELECT * FROM ({sql}) AS __params LIMIT 0"))?;
        Ok(Some((result.names.clone(), result.types.clone())))
    })?;
    let columns = outcome.map_err(|e| error::engine(py, &e, Some(&sql)))?;
    let Some((names, types)) = columns else {
        return Err(error::programming(py, "A relation must be a query that returns rows"));
    };
    objects.extend(captured);
    Ok(PyRelation {
        connection: connection.clone().unbind(),
        relation,
        alias,
        names,
        types,
        objects,
        values,
        result: Mutex::new(None),
        join: None,
    })
}

/// The SQL keyword of a join of kind `how`.
fn join_kind(py: Python<'_>, how: &str) -> PyResult<JoinKind> {
    Ok(match how.to_lowercase().as_str() {
        "inner" => JoinKind::Inner,
        "left" => JoinKind::Left,
        "right" => JoinKind::Right,
        "outer" | "full" => JoinKind::Outer,
        "semi" => JoinKind::Semi,
        "anti" => JoinKind::Anti,
        _ => {
            return Err(error::raise(
                py,
                "InvalidInputException",
                format!("Unsupported join type \"{how}\": use inner, left, right, outer, semi or anti"),
            ));
        }
    })
}

/// Whether a join condition is a list of column names (`id`, `a, b`), which joins `USING` them.
fn is_using(condition: &str) -> bool {
    condition.split(',').all(|name| {
        let name = name.trim();
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
    })
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Expressions given as one string or a list of strings.
fn expressions(value: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    if value.is_instance_of::<PyString>() {
        let text: String = value.extract()?;
        return Ok(if text.trim().is_empty() { vec![] } else { vec![text] });
    }
    value.try_iter()?.map(|item| item?.extract::<String>()).collect()
}

impl PyRelation {
    /// The names of its columns.
    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    /// The types of its columns.
    pub(crate) fn logical_types(&self) -> &[LogicalType] {
        &self.types
    }

    /// What a query that names this relation reads in its place ([`crate::arrow_io::ScanState`]): the connection it
    /// was made on, its query, and the Python objects the query reads.
    pub(crate) fn source(&self) -> (&Py<PyConnection>, &str, &HashMap<String, Py<PyAny>>, bool) {
        (
            &self.connection,
            self.relation.sql(),
            &self.objects,
            !self.values.is_none(),
        )
    }

    /// A relation over this one's rows, with the same connection and objects.
    fn derive(&self, py: Python<'_>, relation: Relation, objects: Option<&PyRelation>) -> PyResult<PyRelation> {
        let mut all: HashMap<String, Py<PyAny>> =
            self.objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))).collect();
        let mut values = self.values.clone();
        if let Some(other) = objects {
            all.extend(other.objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))));
            values = Values::combine(py, &self.values, &other.values)?;
        }
        bind(py, self.connection.bind(py), relation, unnamed(), all, values)
    }

    /// Runs `sql` (the relation's, or a statement over it) on the connection.
    fn run(&self, py: Python<'_>, sql: &str) -> PyResult<ResultSet> {
        let (outcome, _) = self.connection.get().engine(py, Some(&self.objects), |c| {
            let result = self.values.run(c, sql)?;
            ResultSet::new(&result, crate::time_zone(c))
        })?;
        outcome.map_err(|e| error::engine(py, &e, Some(sql)))
    }

    /// The rows not fetched yet, running the query when no rows are pending; takes them all.
    fn take(&self, py: Python<'_>) -> PyResult<ResultSet> {
        if let Some(result) = lock(&self.result).take() {
            return Ok(result);
        }
        self.run(py, self.relation.sql())
    }

    fn take_arrow(&self, py: Python<'_>, rows: usize) -> PyResult<(SchemaRef, Vec<RecordBatch>)> {
        let (schema, batches) = self.take(py)?.take_remaining(py)?;
        let batches = py
            .detach(|| arrow_io::rechunk(&schema, batches, rows))
            .map_err(|e| error::raise(py, "InvalidInputException", e.to_string()))?;
        Ok((schema, batches))
    }

    /// Up to `limit` rows, from the pending result (run if there is none). A fetch that finds no row left drops the
    /// result, so the one after it runs the query again: the last rows come back, then `[]` (or `None`) once, which
    /// ends a `while rows := rel.fetchmany(n)` loop.
    fn fetch(&self, py: Python<'_>, limit: usize) -> PyResult<Vec<Py<PyAny>>> {
        let mut pending = lock(&self.result);
        if pending.is_none() {
            drop(pending);
            let result = self.run(py, self.relation.sql())?;
            pending = lock(&self.result);
            *pending = Some(result);
        }
        let result = pending.as_mut().expect("a result was just set");
        let rows = result.fetch(&PyTypes::new(py)?, limit)?;
        // not on a short fetch, or the next one would run the query again instead of giving `[]`; not on
        // `fetchmany(0)`, which asks for no row and leaves the result where it was
        if rows.is_empty() && limit > 0 {
            *pending = None;
        }
        Ok(rows)
    }

    /// Runs a statement over the relation, such as `CREATE TABLE ... AS`, for its side effect.
    fn run_statement(&self, py: Python<'_>, sql: &str) -> PyResult<()> {
        self.run(py, sql).map(drop)
    }

    /// `COPY (query) TO 'file_name' (options)`. With `overwrite=False` a single file that is there already is refused
    /// first, which `COPY` would replace.
    fn copy_to(&self, py: Python<'_>, file_name: &Bound<'_, PyAny>, options: writers::CopyOptions<'_>) -> PyResult<()> {
        let path: String = py.import("os")?.call_method1("fspath", (file_name,))?.extract()?;
        let target = writers::string_literal(&path);
        if options.refuse_existing && options.single_file() {
            let mut result = self.run(py, &format!("SELECT count(*) FROM glob({target})"))?;
            let rows = result.fetch(&PyTypes::new(py)?, 1)?;
            let found: i64 = match rows.first() {
                Some(row) => row.bind(py).cast::<PyTuple>()?.get_item(0)?.extract()?,
                None => 0,
            };
            if found > 0 {
                return Err(error::raise(
                    py,
                    "IOException",
                    format!("Cannot write to \"{path}\" - it exists! Pass overwrite=True to overwrite the file"),
                ));
            }
        }
        let sql = format!("COPY ({}) TO {target} ({})", self.relation.sql(), options.listed());
        self.run_statement(py, &sql)
    }

    /// The first `max_rows` rows as a text table, with the names and types of the columns.
    fn render(&self, py: Python<'_>, max_rows: usize) -> PyResult<String> {
        let sql = format!(
            "SELECT * FROM ({}) AS __show LIMIT {}",
            self.relation.sql(),
            max_rows + 1
        );
        let mut result = self.run(py, &sql)?;
        let t = PyTypes::new(py)?;
        let rows = result.fetch(&t, max_rows + 1)?;
        let more = rows.len() > max_rows;
        let mut cells: Vec<Vec<String>> = Vec::new();
        for row in rows.iter().take(max_rows) {
            let row = row.bind(py).cast::<PyTuple>()?;
            cells.push(
                row.iter()
                    .map(|value| {
                        if value.is_none() {
                            Ok("NULL".to_owned())
                        } else {
                            value.str()?.extract::<String>()
                        }
                    })
                    .collect::<PyResult<_>>()?,
            );
        }
        let types: Vec<String> = self.types.iter().map(|ty| ty.to_string().to_lowercase()).collect();
        Ok(text_table(&self.names, &types, &self.types, &cells, more))
    }
}

/// A table in box-drawing characters, as the C++ baseline prints a relation: names and types in the header, numbers aligned
/// right. `more` adds a line saying there are more rows than shown.
fn text_table(names: &[String], types: &[String], logical: &[LogicalType], rows: &[Vec<String>], more: bool) -> String {
    if names.is_empty() {
        return "(no columns)\n".to_owned();
    }
    let width = |s: &str| s.chars().count();
    let widths: Vec<usize> = (0..names.len())
        .map(|c| {
            let cells = rows.iter().map(|row| width(&row[c]));
            cells.chain([width(&names[c]), width(&types[c])]).max().unwrap_or(0)
        })
        .collect();
    let numeric: Vec<bool> = logical.iter().map(|ty| ty.is_numeric()).collect();
    let line = |left: &str, mid: &str, right: &str| {
        let parts: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        format!("{left}{}{right}\n", parts.join(mid))
    };
    let center = |text: &str, w: usize| {
        let pad = w - width(text);
        format!("{}{text}{}", " ".repeat(pad / 2), " ".repeat(pad - pad / 2))
    };
    let mut out = line("┌", "┬", "┐");
    for header in [names, types] {
        let cells: Vec<String> = header
            .iter()
            .zip(&widths)
            .map(|(h, w)| format!(" {} ", center(h, *w)))
            .collect();
        out.push_str(&format!("│{}│\n", cells.join("│")));
    }
    out.push_str(&line("├", "┼", "┤"));
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .zip(&numeric)
            .map(|((cell, w), numeric)| {
                let pad = " ".repeat(w - width(cell));
                if *numeric {
                    format!(" {pad}{cell} ")
                } else {
                    format!(" {cell}{pad} ")
                }
            })
            .collect();
        out.push_str(&format!("│{}│\n", cells.join("│")));
    }
    out.push_str(&line("└", "┴", "┘"));
    if more {
        out.push_str(&format!(
            "(more than {} rows; first {} shown)\n",
            rows.len(),
            rows.len()
        ));
    } else {
        out.push_str(&format!(
            "({} row{})\n",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" }
        ));
    }
    out
}

#[pymethods]
impl PyRelation {
    /// The name the relation goes by in joins.
    #[getter]
    fn alias(&self) -> &str {
        &self.alias
    }

    /// The same relation, named `alias`, which join conditions can use.
    fn set_alias(&self, py: Python<'_>, alias: &str) -> PyResult<PyRelation> {
        let mut relation = self.derive(py, self.relation.clone(), None)?;
        relation.alias = alias.to_owned();
        Ok(relation)
    }

    /// The names of the columns.
    #[getter]
    fn columns(&self) -> Vec<String> {
        self.names.clone()
    }

    /// The SQL types of the columns.
    #[getter]
    fn types(&self) -> Vec<String> {
        self.types.iter().map(ToString::to_string).collect()
    }

    /// The same as `types`.
    #[getter]
    fn dtypes(&self) -> Vec<String> {
        self.types()
    }

    /// The SQL the relation runs.
    fn sql_query(&self) -> &str {
        self.relation.sql()
    }

    /// The rows for which `condition` holds.
    fn filter(&self, py: Python<'_>, condition: &str) -> PyResult<PyRelation> {
        let Some(join) = &self.join else {
            return self.derive(py, self.relation.filter(condition), None);
        };
        let mut join = join.clone();
        join.conditions.push(condition.to_owned());
        let mut relation = self.derive(py, Relation::from_sql(join.sql("*", "")), None)?;
        relation.join = Some(join);
        Ok(relation)
    }

    /// The expressions `exprs` of each row.
    #[pyo3(signature = (*exprs))]
    fn project(&self, py: Python<'_>, exprs: Vec<String>) -> PyResult<PyRelation> {
        if exprs.is_empty() {
            return Err(error::raise(
                py,
                "InvalidInputException",
                "project() needs at least one expression",
            ));
        }
        if let Some(join) = &self.join {
            return self.derive(py, Relation::from_sql(join.sql(&exprs.join(", "), "")), None);
        }
        let exprs: Vec<&str> = exprs.iter().map(String::as_str).collect();
        self.derive(py, self.relation.project(&exprs), None)
    }

    /// The same as `project`.
    #[pyo3(signature = (*exprs))]
    fn select(&self, py: Python<'_>, exprs: Vec<String>) -> PyResult<PyRelation> {
        self.project(py, exprs)
    }

    /// `aggr_expr` (one string, or a list), grouped by `group_expr` (all rows are one group without it).
    #[pyo3(signature = (aggr_expr, group_expr = None))]
    fn aggregate(
        &self,
        py: Python<'_>,
        aggr_expr: &Bound<'_, PyAny>,
        group_expr: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<PyRelation> {
        let aggregates = expressions(aggr_expr)?;
        let groups = group_expr.map(expressions).transpose()?.unwrap_or_default();
        if let Some(join) = &self.join {
            let tail = if groups.is_empty() {
                String::new()
            } else {
                format!("GROUP BY {}", groups.join(", "))
            };
            return self.derive(py, Relation::from_sql(join.sql(&aggregates.join(", "), &tail)), None);
        }
        let aggregates: Vec<&str> = aggregates.iter().map(String::as_str).collect();
        let groups: Vec<&str> = groups.iter().map(String::as_str).collect();
        self.derive(py, self.relation.aggregate(&aggregates, &groups), None)
    }

    /// The rows in the order of `expr` (`a DESC, b`, ...).
    fn order(&self, py: Python<'_>, expr: &str) -> PyResult<PyRelation> {
        self.sort(py, vec![expr.to_owned()])
    }

    /// The rows in the order of the expressions `exprs`.
    #[pyo3(signature = (*exprs))]
    fn sort(&self, py: Python<'_>, exprs: Vec<String>) -> PyResult<PyRelation> {
        if let Some(join) = &self.join {
            let tail = format!("ORDER BY {}", exprs.join(", "));
            return self.derive(py, Relation::from_sql(join.sql("*", &tail)), None);
        }
        let exprs: Vec<&str> = exprs.iter().map(String::as_str).collect();
        self.derive(py, self.relation.order(&exprs), None)
    }

    /// At most `n` rows, after `offset` of them.
    #[pyo3(signature = (n, offset = 0))]
    fn limit(&self, py: Python<'_>, n: u64, offset: u64) -> PyResult<PyRelation> {
        self.derive(py, self.relation.limit(n, offset), None)
    }

    /// Each row once.
    fn distinct(&self, py: Python<'_>) -> PyResult<PyRelation> {
        self.derive(py, self.relation.distinct(), None)
    }

    /// The rows of this relation and `other` joined on `condition`: an expression over both aliases
    /// (`a.id = b.id`), or column names they share (`id`, `a, b`), which joins `USING` them. `how` is `inner`,
    /// `left`, `right`, `outer`, `semi` or `anti`.
    #[pyo3(signature = (other, condition, how = "inner"))]
    fn join(&self, py: Python<'_>, other: &PyRelation, condition: &str, how: &str) -> PyResult<PyRelation> {
        let kind = join_kind(py, how)?;
        if self.alias == other.alias {
            return Err(error::raise(
                py,
                "InvalidInputException",
                format!(
                    "Both relations have the alias \"{}\": give one another with set_alias()",
                    self.alias
                ),
            ));
        }
        let keyword = match kind {
            JoinKind::Inner => "INNER JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Outer => "FULL OUTER JOIN",
            JoinKind::Semi => "SEMI JOIN",
            JoinKind::Anti => "ANTI JOIN",
        };
        let on = if is_using(condition) {
            format!("USING ({condition})")
        } else {
            format!("ON {condition}")
        };
        let join = JoinScope {
            from: format!(
                "({}) AS {} {keyword} ({}) AS {} {on}",
                self.relation.sql(),
                quoted(&self.alias),
                other.relation.sql(),
                quoted(&other.alias)
            ),
            conditions: vec![],
        };
        let mut relation = self.derive(py, Relation::from_sql(join.sql("*", "")), Some(other))?;
        relation.join = Some(join);
        Ok(relation)
    }

    /// Every row of this relation with every row of `other`.
    fn cross(&self, py: Python<'_>, other: &PyRelation) -> PyResult<PyRelation> {
        self.derive(py, self.relation.cross_product(&other.relation), Some(other))
    }

    /// The rows of both (UNION ALL).
    fn union(&self, py: Python<'_>, other: &PyRelation) -> PyResult<PyRelation> {
        self.derive(py, self.relation.union(&other.relation), Some(other))
    }

    /// The rows of this relation that aren't in `other` (EXCEPT).
    fn except_(&self, py: Python<'_>, other: &PyRelation) -> PyResult<PyRelation> {
        self.derive(py, self.relation.except(&other.relation), Some(other))
    }

    /// The rows in both (INTERSECT).
    fn intersect(&self, py: Python<'_>, other: &PyRelation) -> PyResult<PyRelation> {
        self.derive(py, self.relation.intersect(&other.relation), Some(other))
    }

    /// The next row as a tuple, or `None` after the last (then the next fetch runs the query again).
    fn fetchone(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(self.fetch(py, 1)?.pop().unwrap_or_else(|| py.None()))
    }

    /// Up to `size` more rows.
    #[pyo3(signature = (size = 1))]
    fn fetchmany<'py>(&self, py: Python<'py>, size: usize) -> PyResult<Bound<'py, PyList>> {
        PyList::new(py, self.fetch(py, size)?)
    }

    /// The rows (those not fetched yet, after `fetchone` / `fetchmany`) as a list of tuples.
    fn fetchall<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let mut result = self.take(py)?;
        PyList::new(py, result.fetch(&PyTypes::new(py)?, usize::MAX)?)
    }

    /// The rows as a `pyarrow.Table`.
    #[pyo3(signature = (rows_per_batch = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn arrow<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        let (schema, batches) = self.take_arrow(py, rows_per_batch)?;
        PyTable::try_new(batches, schema)?.into_pyarrow(py)
    }

    /// The same as `arrow`.
    #[pyo3(signature = (rows_per_batch = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn fetch_arrow_table<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        self.arrow(py, rows_per_batch)
    }

    /// The same as `arrow` (the C++ baseline's newer name).
    #[pyo3(signature = (batch_size = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn to_arrow_table<'py>(&self, py: Python<'py>, batch_size: usize) -> PyResult<Bound<'py, PyAny>> {
        self.arrow(py, batch_size)
    }

    /// The same as `fetch_record_batch` (the C++ baseline's newer name).
    #[pyo3(signature = (batch_size = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn to_arrow_reader<'py>(&self, py: Python<'py>, batch_size: usize) -> PyResult<Bound<'py, PyAny>> {
        self.fetch_record_batch(py, batch_size)
    }

    /// The rows as a `pyarrow.RecordBatchReader` of batches of `rows_per_batch` rows.
    #[pyo3(signature = (rows_per_batch = 1000000))] // ARROW_BATCH_ROWS, as a literal so the signature Python sees shows it
    fn fetch_record_batch<'py>(&self, py: Python<'py>, rows_per_batch: usize) -> PyResult<Bound<'py, PyAny>> {
        let (schema, batches) = self.take_arrow(py, rows_per_batch)?;
        PyRecordBatchReader::new(arrow_io::reader(schema, batches)).into_pyarrow(py)
    }

    /// The rows as a `pandas.DataFrame`. HUGEINT, UHUGEINT and DECIMAL columns are float64, and DATE columns
    /// `datetime64[us]`.
    fn df<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let mut result = self.take(py)?;
        let (schema, batches) = result.take_remaining(py)?;
        arrow_io::data_frame(py, &result.types, &schema, batches)
    }

    /// The same as `df`.
    fn fetchdf<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.df(py)
    }

    /// The rows as a `polars.DataFrame`.
    fn pl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let polars = py.import("polars")?;
        let (schema, batches) = self.take_arrow(py, ARROW_BATCH_ROWS)?;
        let stream = Bound::new(py, PyRecordBatchReader::new(arrow_io::reader(schema, batches)))?;
        polars.getattr("DataFrame")?.call1((stream,))
    }

    /// The Arrow PyCapsule stream interface, so `polars.DataFrame(relation)` and `pyarrow.table(relation)` work.
    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyCapsule>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (schema, batches) = self.take_arrow(py, ARROW_BATCH_ROWS)?;
        let stream = Bound::new(py, PyRecordBatchReader::new(arrow_io::reader(schema, batches)))?;
        stream.call_method1("__arrow_c_stream__", (requested_schema,))
    }

    /// Prints the first `max_rows` rows as a table.
    #[pyo3(signature = (max_rows = 20))] // SHOW_ROWS, as a literal so the signature Python sees shows it
    fn show(&self, py: Python<'_>, max_rows: usize) -> PyResult<()> {
        let text = self.render(py, max_rows)?;
        py.import("builtins")?.getattr("print")?.call1((text.trim_end(),))?;
        Ok(())
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        self.render(py, SHOW_ROWS)
    }

    fn __str__(&self, py: Python<'_>) -> PyResult<String> {
        self.render(py, SHOW_ROWS)
    }

    /// A new table `table_name` of the rows.
    fn create(&self, py: Python<'_>, table_name: &str) -> PyResult<()> {
        self.run_statement(
            py,
            &format!("CREATE TABLE {} AS {}", quoted(table_name), self.relation.sql()),
        )
    }

    /// A view `view_name` of the query; with `replace`, one of that name is replaced. Returns the relation.
    #[pyo3(signature = (view_name, replace = true))]
    fn create_view<'py>(slf: &Bound<'py, Self>, view_name: &str, replace: bool) -> PyResult<Bound<'py, Self>> {
        let this = slf.get();
        if !this.values.is_none() {
            return Err(error::raise(
                slf.py(),
                "InvalidInputException",
                "A view can't keep the values given with params=; make the view from a query without them",
            ));
        }
        let replace = if replace { "OR REPLACE " } else { "" };
        let sql = format!("CREATE {replace}VIEW {} AS {}", quoted(view_name), this.relation.sql());
        this.run_statement(slf.py(), &sql)?;
        Ok(slf.clone())
    }

    /// The same as `create_view`.
    #[pyo3(signature = (view_name, replace = true))]
    fn to_view<'py>(slf: &Bound<'py, Self>, view_name: &str, replace: bool) -> PyResult<Bound<'py, Self>> {
        Self::create_view(slf, view_name, replace)
    }

    /// Writes the rows to the CSV file `file_name` (`COPY ... TO`); the keyword arguments are `COPY`'s options.
    #[pyo3(signature = (file_name, **kwargs))]
    fn write_csv(
        &self,
        py: Python<'_>,
        file_name: &Bound<'_, PyAny>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        self.copy_to(py, file_name, writers::csv_options(py, "write_csv", kwargs)?)
    }

    /// The same as `write_csv`.
    #[pyo3(signature = (file_name, **kwargs))]
    fn to_csv(&self, py: Python<'_>, file_name: &Bound<'_, PyAny>, kwargs: Option<&Bound<'_, PyDict>>) -> PyResult<()> {
        self.copy_to(py, file_name, writers::csv_options(py, "to_csv", kwargs)?)
    }

    /// Writes the rows to the Parquet file `file_name` (`COPY ... TO`); the keyword arguments are `COPY`'s options.
    #[pyo3(signature = (file_name, **kwargs))]
    fn write_parquet(
        &self,
        py: Python<'_>,
        file_name: &Bound<'_, PyAny>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        self.copy_to(py, file_name, writers::parquet_options(py, "write_parquet", kwargs)?)
    }

    /// The same as `write_parquet`.
    #[pyo3(signature = (file_name, **kwargs))]
    fn to_parquet(
        &self,
        py: Python<'_>,
        file_name: &Bound<'_, PyAny>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        self.copy_to(py, file_name, writers::parquet_options(py, "to_parquet", kwargs)?)
    }

    /// The rows added to the table `table_name`.
    fn insert_into(&self, py: Python<'_>, table_name: &str) -> PyResult<()> {
        self.run_statement(
            py,
            &format!("INSERT INTO {} {}", quoted(table_name), self.relation.sql()),
        )
    }

    /// The query plan, as `EXPLAIN` prints it.
    fn explain(&self, py: Python<'_>) -> PyResult<String> {
        let mut result = self.run(py, &format!("EXPLAIN {}", self.relation.sql()))?;
        let rows = result.fetch(&PyTypes::new(py)?, usize::MAX)?;
        let mut text = String::new();
        for row in rows {
            let row = row.bind(py).cast::<PyTuple>()?.clone();
            let plan: String = row.get_item(row.len() - 1)?.extract()?;
            text.push_str(&plan);
            text.push('\n');
        }
        Ok(text)
    }

    /// The number of rows: runs `count(*)` over the query.
    fn __len__(&self, py: Python<'_>) -> PyResult<usize> {
        let mut result = self.run(py, &format!("SELECT count(*) FROM ({}) AS __len", self.relation.sql()))?;
        let rows = result.fetch(&PyTypes::new(py)?, 1)?;
        rows[0].bind(py).get_item(0)?.extract()
    }

    /// The column `name`, as a relation of that column.
    fn __getattr__(&self, py: Python<'_>, name: &str) -> PyResult<PyRelation> {
        if !self.names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Err(pyo3::exceptions::PyAttributeError::new_err(format!(
                "'Relation' object has no attribute '{name}'"
            )));
        }
        self.derive(py, self.relation.project(&[&quoted(name)]), None)
    }
}

#[cfg(test)]
mod tests {
    use super::{is_using, text_table};
    use pintaildb::LogicalType;

    #[test]
    fn using_lists() {
        assert!(is_using("id"));
        assert!(is_using("a, b_2"));
        assert!(!is_using("a.id = b.id"));
        assert!(!is_using("1"));
        assert!(!is_using(""));
    }

    #[test]
    fn renders_tables() {
        let names = vec!["i".to_owned(), "name".to_owned()];
        let types = vec!["integer".to_owned(), "varchar".to_owned()];
        let logical = vec![LogicalType::INTEGER, LogicalType::VARCHAR];
        let rows = vec![
            vec!["1".to_owned(), "ann".to_owned()],
            vec!["10".to_owned(), "NULL".to_owned()],
        ];
        let text = text_table(&names, &types, &logical, &rows, false);
        assert_eq!(
            text,
            "┌─────────┬─────────┐\n\
             │    i    │  name   │\n\
             │ integer │ varchar │\n\
             ├─────────┼─────────┤\n\
             │       1 │ ann     │\n\
             │      10 │ NULL    │\n\
             └─────────┴─────────┘\n\
             (2 rows)\n"
        );
    }
}
