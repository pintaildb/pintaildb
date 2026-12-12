//! Frames ([`Frame`]): queries written as method chains over typed expressions ([`Expr`]), as Polars and Spark write
//! them, instead of SQL text.
//!
//! A frame is a description of a query: building one reads no data and needs no connection. Asking for its rows
//! ([`Frame::collect`], [`Frame::to_arrow`], ...) turns it into the parser's own statement ([`ast::SelectStatement`])
//! and runs that as SQL with the same text would run, so the optimizer and executor treat both alike.
//!
//! ```no_run
//! # fn main() -> pintaildb::Result<()> {
//! use pintaildb::frame::{col, lit, Frame};
//! let db = pintaildb::Database::open_in_memory()?;
//! let mut conn = db.connect()?;
//! let revenue = Frame::scan_parquet("orders.parquet")
//!     .filter(col("status").eq(lit("shipped")))
//!     .with_columns([(col("price") * col("qty")).alias("total")])
//!     .group_by(["region"])
//!     .agg([col("total").sum().alias("revenue"), col("id").count().alias("orders")])
//!     .sort([col("revenue").desc()])
//!     .collect(&mut conn)?;
//! # Ok(()) }
//! ```
//!
//! The design is in `docs/DATAFRAME_DESIGN.md`.

mod expr;
mod namespaces;
pub mod selectors;

pub use expr::{Expr, Literalish, SortExpr, Then, When, all, call, col, exclude, len, lit, row_number, sql_expr, when};
pub use namespaces::{DtExpr, ListExpr, StrExpr};
pub use selectors::Selector;

use crate::ast::{
    self, ExprKind, QueryNode, QueryNodeKind, SelectNode, SelectStatement, Statement, TableRef, TableRefKind,
};
use crate::{ArrowStreamItem, Connection, Error, ErrorKind, LogicalType, QueryResult, Result};
use std::sync::Arc;

impl From<&str> for Expr {
    /// A column by name.
    fn from(name: &str) -> Self {
        col(name)
    }
}

impl From<String> for Expr {
    fn from(name: String) -> Self {
        col(&name)
    }
}

/// How [`Frame::join`] matches rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinHow {
    /// Rows with a match on both sides.
    Inner,
    /// Every left row, with its matches or NULLs.
    Left,
    /// Every right row, with its matches or NULLs.
    Right,
    /// Every row of both sides. Both sides' key columns are kept (the right one with the suffix).
    Full,
    /// Left rows that have a match, once each, with only the left columns.
    Semi,
    /// Left rows that have no match, with only the left columns.
    Anti,
}

/// How [`Frame::concat`] puts frames together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConcatHow {
    /// One after the other, columns matched by position (`UNION ALL`).
    Vertical,
    /// Columns matched by name; a column one frame lacks is NULL in its rows (`UNION ALL BY NAME`).
    Diagonal,
}

/// The set operation of [`Frame::union`], [`Frame::intersect`] and [`Frame::except`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetOp {
    Union,
    Intersect,
    Except,
}

/// Which right row [`Frame::join_asof`] matches a left row with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsofStrategy {
    /// The last right row whose key is at most the left key.
    Backward,
    /// The first right row whose key is at least the left key.
    Forward,
}

/// How many rows [`Frame::sample`] keeps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SampleSize {
    /// This many rows, or all when there are fewer.
    Rows(u64),
    /// About this share of the rows, 0 to 1.
    Fraction(f64),
}

/// A query built a step at a time. Cheap to clone; it holds no connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    node: Arc<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    /// A query as the parser gives it: a table, a table function, a SELECT written as SQL.
    Query(QueryNode),
    Filter(Frame, Expr),
    Select(Frame, Vec<Expr>),
    WithColumns(Frame, Vec<Expr>),
    Drop(Frame, Vec<String>),
    Rename(Frame, Vec<(String, String)>),
    Aggregate {
        input: Frame,
        keys: Vec<Expr>,
        aggregates: Vec<Expr>,
        maintain_order: bool,
    },
    Sort(Frame, Vec<SortExpr>),
    Slice {
        input: Frame,
        offset: u64,
        length: Option<u64>,
    },
    Unique(Frame, Option<Vec<String>>),
    Join {
        left: Frame,
        right: Frame,
        left_on: Vec<Expr>,
        right_on: Vec<Expr>,
        how: JoinHow,
        suffix: String,
    },
    CrossJoin {
        left: Frame,
        right: Frame,
        suffix: String,
    },
    Concat(Vec<Frame>, ConcatHow),
    SetOperation(Frame, Frame, SetOp),
    AsofJoin {
        left: Frame,
        right: Frame,
        left_on: String,
        right_on: String,
        by_left: Vec<String>,
        by_right: Vec<String>,
        strategy: AsofStrategy,
        suffix: String,
    },
    Pivot {
        input: Frame,
        on: String,
        index: Vec<String>,
        values: Vec<String>,
        aggregate: String,
    },
    Unpivot {
        input: Frame,
        on: Vec<String>,
        index: Vec<String>,
        variable: String,
        value: String,
    },
    Explode(Frame, Vec<String>),
    FillNull(Frame, Expr, Option<Vec<String>>),
    DropNulls(Frame, Option<Vec<String>>),
    WithRowIndex(Frame, String, u64),
    Tail(Frame, u64),
    Sample {
        input: Frame,
        /// The size as SQL writes it, and whether it is a percentage.
        size: String,
        percent: bool,
        seed: Option<u64>,
    },
}

impl Node {
    /// The frames this step reads.
    fn inputs(&self) -> Vec<&Frame> {
        match self {
            Node::Query(_) => Vec::new(),
            Node::Filter(input, _)
            | Node::Select(input, _)
            | Node::WithColumns(input, _)
            | Node::Drop(input, _)
            | Node::Rename(input, _)
            | Node::Aggregate { input, .. }
            | Node::Sort(input, _)
            | Node::Slice { input, .. }
            | Node::Unique(input, _)
            | Node::Pivot { input, .. }
            | Node::Unpivot { input, .. }
            | Node::Explode(input, _)
            | Node::FillNull(input, ..)
            | Node::DropNulls(input, _)
            | Node::WithRowIndex(input, ..)
            | Node::Tail(input, _)
            | Node::Sample { input, .. } => vec![input],
            Node::Join { left, right, .. }
            | Node::CrossJoin { left, right, .. }
            | Node::AsofJoin { left, right, .. } => {
                vec![left, right]
            }
            Node::Concat(frames, _) => frames.iter().collect(),
            Node::SetOperation(left, right, _) => vec![left, right],
        }
    }

    /// The name of the method that made this step.
    fn step_name(&self) -> &'static str {
        match self {
            Node::Query(_) => "source",
            Node::Filter(..) => "filter",
            Node::Select(..) => "select",
            Node::WithColumns(..) => "with_columns",
            Node::Drop(..) => "drop",
            Node::Rename(..) => "rename",
            Node::Aggregate { .. } => "group_by().agg",
            Node::Sort(..) => "sort",
            Node::Slice { .. } => "slice",
            Node::Unique(..) => "unique",
            Node::Join { .. } => "join",
            Node::CrossJoin { .. } => "cross_join",
            Node::Concat(..) => "concat",
            Node::SetOperation(_, _, SetOp::Union) => "union",
            Node::SetOperation(_, _, SetOp::Intersect) => "intersect",
            Node::SetOperation(_, _, SetOp::Except) => "except",
            Node::AsofJoin { .. } => "join_asof",
            Node::Pivot { .. } => "pivot",
            Node::Unpivot { .. } => "unpivot",
            Node::Explode(..) => "explode",
            Node::FillNull(..) => "fill_null",
            Node::DropNulls(..) => "drop_nulls",
            Node::WithRowIndex(..) => "with_row_index",
            Node::Tail(..) => "tail",
            Node::Sample { .. } => "sample",
        }
    }
}

/// A `group_by` waiting for its aggregates.
#[derive(Debug, Clone)]
pub struct GroupBy {
    frame: Frame,
    keys: Vec<Expr>,
    maintain_order: bool,
}

impl GroupBy {
    /// The groups in the order their first rows come in the input, as Polars' `maintain_order=True`; else in no
    /// set order.
    pub fn maintain_order(mut self) -> Self {
        self.maintain_order = true;
        self
    }

    /// One row per group: the keys, then the aggregates.
    pub fn agg<E: Into<Expr>>(self, aggregates: impl IntoIterator<Item = E>) -> Frame {
        self.frame.wrap(Node::Aggregate {
            input: self.frame.clone(),
            keys: self.keys,
            aggregates: aggregates.into_iter().map(Into::into).collect(),
            maintain_order: self.maintain_order,
        })
    }
}

fn star_select(from_table: TableRef) -> QueryNode {
    SelectNode {
        select_list: vec![ast::Expr::star()],
        from_table,
        ..SelectNode::default()
    }
    .into()
}

impl Frame {
    fn new(node: Node) -> Self {
        Self { node: Arc::new(node) }
    }

    fn wrap(&self, node: Node) -> Self {
        Self::new(node)
    }

    /// The rows of a table or view.
    pub fn table(name: &str) -> Self {
        Self::table_in(&[], name)
    }

    /// The rows of a table or view in a schema (`["main"]`) or a catalog and schema (`["db", "main"]`).
    pub fn table_in(qualification: &[&str], name: &str) -> Self {
        let name = ast::QualifiedName {
            qualification: qualification.iter().map(|q| q.to_string()).collect(),
            name: name.to_string(),
        };
        let table = TableRefKind::BaseTable { name, at_clause: None };
        Self::new(Node::Query(star_select(table.into())))
    }

    /// The rows of a SELECT written as SQL, parsed now with the default parser settings.
    pub fn sql(query: &str) -> Result<Self> {
        let mut statements = pintaildb_parser::parse_ast(query)?;
        match (statements.pop(), statements.is_empty()) {
            (Some(Statement::Select(select)), true) => Ok(Self::from_statement(select)),
            _ => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Frame::sql takes one SELECT, got \"{query}\""),
            )),
        }
    }

    /// The rows of a parsed SELECT.
    pub fn from_statement(statement: SelectStatement) -> Self {
        Self::new(Node::Query(statement.node))
    }

    /// The rows of a table function: `scan("read_csv", [lit("a.csv")], [("header", lit(true))])`.
    pub fn scan<'a>(
        function: &str,
        args: impl IntoIterator<Item = Expr>,
        options: impl IntoIterator<Item = (&'a str, Expr)>,
    ) -> Self {
        let mut call = ast::FunctionExpr::new(function, args.into_iter().map(|a| a.to_ast()).collect());
        call.args
            .extend(options.into_iter().map(|(name, value)| ast::FunctionArgument {
                name: name.to_string(),
                expr: value.to_ast(),
            }));
        let table = TableRefKind::TableFunction {
            function: Box::new(call.into()),
            with_ordinality: false,
        };
        Self::new(Node::Query(star_select(table.into())))
    }

    /// The rows of Parquet files: a path, a glob (`data/*.parquet`) or a URL.
    pub fn scan_parquet(path: &str) -> Self {
        Self::scan("read_parquet", [lit(path)], [])
    }

    /// The rows of CSV files, with the dialect sniffed.
    pub fn scan_csv(path: &str) -> Self {
        Self::scan("read_csv", [lit(path)], [])
    }

    /// The rows of JSON files.
    pub fn scan_json(path: &str) -> Self {
        Self::scan("read_json", [lit(path)], [])
    }

    /// Rows of constants, with the names of their columns (`VALUES`).
    pub fn values(rows: impl IntoIterator<Item = Vec<Expr>>, names: &[&str]) -> Self {
        let rows = rows
            .into_iter()
            .map(|row| row.into_iter().map(|e| e.to_ast()).collect())
            .collect();
        let mut table: TableRef = TableRefKind::ExpressionList(rows).into();
        table.alias = "values".into();
        table.column_name_alias = names.iter().map(|n| n.to_string()).collect();
        Self::new(Node::Query(star_select(table)))
    }

    /// The rows where `predicate` is true (`WHERE`).
    pub fn filter(&self, predicate: Expr) -> Self {
        self.wrap(Node::Filter(self.clone(), predicate))
    }

    /// These expressions as the columns, in this order (`SELECT`). A string is a column by name.
    pub fn select<E: Into<Expr>>(&self, exprs: impl IntoIterator<Item = E>) -> Self {
        self.wrap(Node::Select(self.clone(), exprs.into_iter().map(Into::into).collect()))
    }

    /// Adds columns, or replaces those of the same name where they are. Each expression needs a name (a column it
    /// starts from, or an alias).
    pub fn with_columns(&self, exprs: impl IntoIterator<Item = Expr>) -> Self {
        self.wrap(Node::WithColumns(self.clone(), exprs.into_iter().collect()))
    }

    /// Every column but these (`* EXCLUDE`).
    pub fn drop<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Self {
        self.wrap(Node::Drop(
            self.clone(),
            names.into_iter().map(str::to_string).collect(),
        ))
    }

    /// Renames columns, `(old, new)`, keeping their place (`* RENAME`).
    pub fn rename<'a>(&self, pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let pairs = pairs
            .into_iter()
            .map(|(old, new)| (old.to_string(), new.to_string()))
            .collect();
        self.wrap(Node::Rename(self.clone(), pairs))
    }

    /// Groups the rows by these keys; [`GroupBy::agg`] gives a row per group.
    pub fn group_by<E: Into<Expr>>(&self, keys: impl IntoIterator<Item = E>) -> GroupBy {
        GroupBy {
            frame: self.clone(),
            keys: keys.into_iter().map(Into::into).collect(),
            maintain_order: false,
        }
    }

    /// Sorts by these keys, the first one first (`ORDER BY`). A string or an [`Expr`] sorts ascending;
    /// [`Expr::desc`] descending.
    pub fn sort<S: Into<SortExpr>>(&self, by: impl IntoIterator<Item = S>) -> Self {
        self.wrap(Node::Sort(self.clone(), by.into_iter().map(Into::into).collect()))
    }

    /// The first `n` rows (`LIMIT`).
    pub fn limit(&self, n: u64) -> Self {
        self.slice(0, Some(n))
    }

    /// The first `n` rows (`LIMIT`).
    pub fn head(&self, n: u64) -> Self {
        self.limit(n)
    }

    /// `length` rows (or all) after the first `offset` (`LIMIT ... OFFSET ...`).
    pub fn slice(&self, offset: u64, length: Option<u64>) -> Self {
        self.wrap(Node::Slice {
            input: self.clone(),
            offset,
            length,
        })
    }

    /// The distinct rows (`DISTINCT`), or one row for each distinct value of `subset` (`DISTINCT ON`).
    pub fn unique(&self, subset: Option<&[&str]>) -> Self {
        let subset = subset.map(|names| names.iter().map(|n| n.to_string()).collect());
        self.wrap(Node::Unique(self.clone(), subset))
    }

    /// Joins `other` where `left_on` equals `right_on`, column by column. The right side's key columns are left
    /// out (but for [`JoinHow::Full`]), and a right column whose name the left has gets the suffix `_right`.
    pub fn join(&self, other: &Frame, left_on: &[&str], right_on: &[&str], how: JoinHow) -> Self {
        self.join_with_suffix(other, left_on, right_on, how, "_right")
    }

    /// [`Frame::join`] with another suffix for clashing right columns.
    pub fn join_with_suffix(
        &self,
        other: &Frame,
        left_on: &[&str],
        right_on: &[&str],
        how: JoinHow,
        suffix: &str,
    ) -> Self {
        self.join_on(
            other,
            left_on.iter().map(|n| col(n)),
            right_on.iter().map(|n| col(n)),
            how,
            suffix,
        )
    }

    /// [`Frame::join_with_suffix`] with expressions as keys: `left.join_on(&right,
    /// [col("name").str().to_lowercase()], [col("name")], ...)`. A key that is a bare column of the right side is
    /// left out of the result as a named key is; the columns an expression key reads are kept.
    pub fn join_on(
        &self,
        other: &Frame,
        left_on: impl IntoIterator<Item = Expr>,
        right_on: impl IntoIterator<Item = Expr>,
        how: JoinHow,
        suffix: &str,
    ) -> Self {
        self.wrap(Node::Join {
            left: self.clone(),
            right: other.clone(),
            left_on: left_on.into_iter().collect(),
            right_on: right_on.into_iter().collect(),
            how,
            suffix: suffix.to_string(),
        })
    }

    /// The distinct rows of this frame and `other`, columns matched by position (`UNION`). [`Frame::concat`] keeps
    /// every row.
    pub fn union(&self, other: &Frame) -> Self {
        self.wrap(Node::SetOperation(self.clone(), other.clone(), SetOp::Union))
    }

    /// The distinct rows that are in this frame and in `other` (`INTERSECT`).
    pub fn intersect(&self, other: &Frame) -> Self {
        self.wrap(Node::SetOperation(self.clone(), other.clone(), SetOp::Intersect))
    }

    /// The distinct rows of this frame that aren't in `other` (`EXCEPT`).
    pub fn except(&self, other: &Frame) -> Self {
        self.wrap(Node::SetOperation(self.clone(), other.clone(), SetOp::Except))
    }

    /// Every row of this frame with every row of `other`.
    pub fn cross_join(&self, other: &Frame) -> Self {
        self.wrap(Node::CrossJoin {
            left: self.clone(),
            right: other.clone(),
            suffix: "_right".into(),
        })
    }

    /// These frames' rows one after the other.
    pub fn concat(frames: impl IntoIterator<Item = Frame>, how: ConcatHow) -> Self {
        Self::new(Node::Concat(frames.into_iter().collect(), how))
    }

    /// For each left row, the right row whose `right_on` is nearest `left_on` on the side `strategy` says, among
    /// the right rows whose `by_right` equal the left row's `by_left` (`ASOF LEFT JOIN`). Left rows without one get
    /// NULLs. Columns come as [`Frame::join`] gives them: the right keys are left out.
    #[allow(clippy::too_many_arguments)]
    pub fn join_asof(
        &self,
        other: &Frame,
        left_on: &str,
        right_on: &str,
        by_left: &[&str],
        by_right: &[&str],
        strategy: AsofStrategy,
        suffix: &str,
    ) -> Self {
        self.wrap(Node::AsofJoin {
            left: self.clone(),
            right: other.clone(),
            left_on: left_on.to_string(),
            right_on: right_on.to_string(),
            by_left: by_left.iter().map(|n| n.to_string()).collect(),
            by_right: by_right.iter().map(|n| n.to_string()).collect(),
            strategy,
            suffix: suffix.to_string(),
        })
    }

    /// One row per distinct `index`, one column per distinct value of `on`, holding `aggregate` (`"sum"`,
    /// `"first"`, ...) of `values` (`PIVOT`). With no `index`, every other column is the index. With more than one
    /// value column, the columns are named `{on value}_{value column}`.
    pub fn pivot(&self, on: &str, index: &[&str], values: &[&str], aggregate: &str) -> Self {
        self.wrap(Node::Pivot {
            input: self.clone(),
            on: on.to_string(),
            index: index.iter().map(|n| n.to_string()).collect(),
            values: values.iter().map(|n| n.to_string()).collect(),
            aggregate: aggregate.to_string(),
        })
    }

    /// From wide to long: one row per row and column of `on`, with the column's name in `variable` and its value
    /// in `value`, next to the `index` columns (`UNPIVOT`). With no `on`, every column but the index.
    pub fn unpivot(&self, on: &[&str], index: &[&str], variable: &str, value: &str) -> Self {
        self.wrap(Node::Unpivot {
            input: self.clone(),
            on: on.iter().map(|n| n.to_string()).collect(),
            index: index.iter().map(|n| n.to_string()).collect(),
            variable: variable.to_string(),
            value: value.to_string(),
        })
    }

    /// One row per element of these list columns, the other columns repeated (`unnest`). Lists of one row are
    /// read side by side; the shorter ones give NULLs.
    pub fn explode<'a>(&self, columns: impl IntoIterator<Item = &'a str>) -> Self {
        self.wrap(Node::Explode(
            self.clone(),
            columns.into_iter().map(str::to_string).collect(),
        ))
    }

    /// NULLs replaced by `value` (`coalesce`): in `subset`, or else in every column whose type the value's type
    /// fits (a number fills the numeric columns, a text the text columns).
    pub fn fill_null(&self, value: Expr, subset: Option<&[&str]>) -> Self {
        let subset = subset.map(|names| names.iter().map(|n| n.to_string()).collect());
        self.wrap(Node::FillNull(self.clone(), value, subset))
    }

    /// The rows with no NULL in `subset`, or in any column.
    pub fn drop_nulls(&self, subset: Option<&[&str]>) -> Self {
        let subset = subset.map(|names| names.iter().map(|n| n.to_string()).collect());
        self.wrap(Node::DropNulls(self.clone(), subset))
    }

    /// A first column `name` numbering the rows from `offset`.
    pub fn with_row_index(&self, name: &str, offset: u64) -> Self {
        self.wrap(Node::WithRowIndex(self.clone(), name.to_string(), offset))
    }

    /// The last `n` rows, in order.
    pub fn tail(&self, n: u64) -> Self {
        self.wrap(Node::Tail(self.clone(), n))
    }

    /// A random sample of the rows (`USING SAMPLE`): a number of rows (reservoir sampling) or about a share of them
    /// (each row kept with that chance). A `seed` gives the same sample each run, on one thread.
    pub fn sample(&self, size: SampleSize, seed: Option<u64>) -> Self {
        let (size, percent) = match size {
            SampleSize::Rows(n) => (n.to_string(), false),
            SampleSize::Fraction(f) => (format!("{}", f * 100.0), true),
        };
        self.wrap(Node::Sample {
            input: self.clone(),
            size,
            percent,
            seed,
        })
    }

    /// Runs the query once into a temporary table of `conn`, and gives a frame of that table: later frames built
    /// on it read the rows from memory instead of running the query again. The table lasts as long as the
    /// connection's session.
    pub fn cache(&self, conn: &mut Connection) -> Result<Frame> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = format!(
            "_pintaildb_frame_cache_{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let sql = self.to_sql(conn)?;
        conn.query(&format!(
            "CREATE TEMPORARY TABLE {} AS {sql}",
            ast::sql_quoted_identifier(&name)
        ))
        .map_err(|e| self.locate(conn, e))?;
        Ok(Frame::table_in(&["temp"], &name))
    }

    /// Runs the query into a new table `name` of `conn` (`CREATE TABLE ... AS`).
    pub fn create_table(&self, conn: &mut Connection, name: &str) -> Result<()> {
        let sql = self.to_sql(conn)?;
        conn.query(&format!("CREATE TABLE {} AS {sql}", ast::sql_quoted_identifier(name)))
            .map_err(|e| self.locate(conn, e))?;
        Ok(())
    }

    /// Writes the rows to a Parquet file (`COPY ... TO ... (FORMAT parquet)`).
    pub fn write_parquet(&self, conn: &mut Connection, path: &str) -> Result<()> {
        self.copy_to(conn, path, "parquet")
    }

    /// Writes the rows to a CSV file with a header line.
    pub fn write_csv(&self, conn: &mut Connection, path: &str) -> Result<()> {
        self.copy_to(conn, path, "csv")
    }

    fn copy_to(&self, conn: &mut Connection, path: &str, format: &str) -> Result<()> {
        let sql = self.to_sql(conn)?;
        conn.query(&format!("COPY ({sql}) TO {} (FORMAT {format})", ast::sql_string(path)))
            .map_err(|e| self.locate(conn, e))?;
        Ok(())
    }

    /// The statement this frame stands for. Steps that need the columns of their input (`with_columns`, `join`)
    /// bind it on `conn` to find them. An error names the step it comes from ([`Frame::diagnose`]).
    pub fn to_statement(&self, conn: &mut Connection) -> Result<SelectStatement> {
        self.lower(conn).map_err(|e| self.locate(conn, e))
    }

    fn lower(&self, conn: &mut Connection) -> Result<SelectStatement> {
        let mut lowering = Lowering { conn, next_alias: 0 };
        Ok(SelectStatement {
            node: lowering.query(self)?,
        })
    }

    /// The first step, from the sources on, that doesn't bind, with its error saying which step it is:
    /// ``in `filter` (step 3): Binder Error: ...``. Steps are numbered in the order they were written, the steps of
    /// a joined or concatenated frame before the join. `None` when every step binds: an error that comes only
    /// when the rows are read (a cast of a bad value, say) belongs to no one step.
    pub fn diagnose(&self, conn: &mut Connection) -> Option<Error> {
        let mut step = 0;
        self.first_failing(conn, &mut step)
    }

    fn first_failing(&self, conn: &mut Connection, step: &mut usize) -> Option<Error> {
        for input in self.node.inputs() {
            if let Some(error) = input.first_failing(conn, step) {
                return Some(error);
            }
        }
        *step += 1;
        let error = match self.lower(conn) {
            Ok(statement) => schema_of(conn, statement).err()?,
            Err(error) => error,
        };
        let message = format!("in `{}` (step {step}): {}", self.node.step_name(), error.message);
        Some(Error::new(error.kind, message))
    }

    /// `error`, which running or lowering the frame gave, as [`Frame::diagnose`] words it when it comes from a step.
    fn locate(&self, conn: &mut Connection, error: Error) -> Error {
        if !matches!(
            error.kind,
            ErrorKind::Binder | ErrorKind::Catalog | ErrorKind::InvalidInput | ErrorKind::Parser
        ) {
            return error;
        }
        self.diagnose(conn).unwrap_or(error)
    }

    /// The SQL this frame stands for.
    pub fn to_sql(&self, conn: &mut Connection) -> Result<String> {
        Ok(self.to_statement(conn)?.to_string())
    }

    /// Runs the query.
    pub fn collect(&self, conn: &mut Connection) -> Result<QueryResult> {
        let statement = self.to_statement(conn)?;
        conn.query_statement(Statement::Select(statement))
            .map_err(|e| self.locate(conn, e))
    }

    /// Runs the query and gives its rows as Arrow record batches of up to `batch_rows` rows.
    pub fn to_arrow(&self, conn: &mut Connection, batch_rows: usize) -> Result<Vec<arrow::record_batch::RecordBatch>> {
        let statement = self.to_statement(conn)?;
        conn.query_statement_arrow(Statement::Select(statement), batch_rows)
            .map_err(|e| self.locate(conn, e))
    }

    /// Runs the query and gives `on_item` its schema, then a record batch at a time while it runs.
    pub fn stream_arrow(
        &self,
        conn: &mut Connection,
        on_item: impl FnMut(ArrowStreamItem) -> Result<()>,
    ) -> Result<()> {
        let statement = self.to_statement(conn)?;
        conn.query_statement_arrow_stream(Statement::Select(statement), on_item)
            .map_err(|e| self.locate(conn, e))
    }

    /// The names and types of the columns, found by binding the query, not running it.
    pub fn schema(&self, conn: &mut Connection) -> Result<Vec<(String, LogicalType)>> {
        let statement = self.to_statement(conn)?;
        schema_of(conn, statement).map_err(|e| self.locate(conn, e))
    }

    /// The names of the columns, found by binding the query.
    pub fn columns(&self, conn: &mut Connection) -> Result<Vec<String>> {
        Ok(self.schema(conn)?.into_iter().map(|(name, _)| name).collect())
    }

    /// The optimized plan, as `EXPLAIN` shows it.
    pub fn explain(&self, conn: &mut Connection) -> Result<String> {
        let statement = Statement::Explain {
            statement: Box::new(Statement::Select(self.to_statement(conn)?)),
            explain_type: ast::ExplainType::Standard,
            format: "default".into(),
        };
        let result = conn.query_statement(statement).map_err(|e| self.locate(conn, e))?;
        let column = result.column_count().saturating_sub(1);
        let mut out = String::new();
        for row in 0..result.row_count() {
            out += &result.value(column, row).try_to_string()?;
        }
        Ok(out)
    }
}

fn schema_of(conn: &mut Connection, statement: SelectStatement) -> Result<Vec<(String, LogicalType)>> {
    let prepared = conn.prepare_parsed(Statement::Select(statement))?;
    let (names, types) = prepared
        .result_columns()
        .ok_or_else(|| Error::new(ErrorKind::Internal, "a SELECT has result columns"))?;
    Ok(names.iter().cloned().zip(types.iter().cloned()).collect())
}

/// Turning a frame into a statement.
struct Lowering<'c> {
    conn: &'c mut Connection,
    next_alias: usize,
}

/// A query that is a `SELECT *` of a table, a table function or a subquery, with at most a WHERE: a step over it
/// can change its select list, or add to its WHERE, instead of selecting from it.
fn is_open(query: &QueryNode) -> bool {
    let QueryNodeKind::Select(select) = &query.kind else {
        return false;
    };
    query.modifiers.is_empty()
        && query.cte_map.0.is_empty()
        && select.select_list.len() == 1
        && select.select_list[0].is_empty_star()
        && select.groups.group_expressions.is_empty()
        && select.groups.grouping_sets.is_empty()
        && select.having.is_none()
        && select.qualify.is_none()
        && select.sample.is_none()
        && !select.force_aggregates
}

/// A SELECT whose select list and WHERE a step may set: `query`'s own when it is open, else a new one over it.
fn over(query: QueryNode) -> SelectNode {
    if is_open(&query)
        && let QueryNodeKind::Select(select) = query.kind
    {
        return *select;
    }
    SelectNode {
        select_list: vec![ast::Expr::star()],
        from_table: TableRef::subquery(SelectStatement { node: query }),
        ..SelectNode::default()
    }
}

fn and(left: Option<Box<ast::Expr>>, right: ast::Expr) -> Box<ast::Expr> {
    Box::new(match left {
        None => right,
        Some(left) => ExprKind::Conjunction {
            and: true,
            children: vec![*left, right],
        }
        .into(),
    })
}

fn integer(n: u64) -> Box<ast::Expr> {
    Box::new(ast::Expr::constant(ast::Literal::number(n.to_string())))
}

fn column(qualifier: &str, name: &str) -> ast::Expr {
    ast::Expr::column(vec![qualifier.to_string(), name.to_string()])
}

fn has_name(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// An expression from a selector stands only where its columns can be listed.
fn no_selector(expr: &Expr, step: &str) -> Result<()> {
    match expr.selector() {
        None => Ok(()),
        Some(_) => Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{step}: a selector stands only in select, with_columns and agg"),
        )),
    }
}

/// The column an expression is, if it is a bare column.
fn bare(expr: &Expr) -> Option<String> {
    match &expr.to_ast().kind {
        ExprKind::ColumnRef(names) if names.len() == 1 => Some(names[0].clone()),
        _ => None,
    }
}

/// `expr` with each column it reads taken from the FROM entry `alias`.
fn qualified(expr: &Expr, alias: &str) -> ast::Expr {
    fn qualify(node: &mut ast::Expr, alias: &str) {
        if let ExprKind::ColumnRef(names) = &mut node.kind {
            if names.len() == 1 {
                names.insert(0, alias.to_string());
            }
            return;
        }
        expr::for_each_child_mut(node, &mut |child| qualify(child, alias));
    }
    let mut node = expr.to_ast();
    node.alias.clear();
    qualify(&mut node, alias);
    node
}

fn sql_of(query: QueryNode) -> String {
    SelectStatement { node: query }.to_string()
}

fn quoted_list(names: &[String]) -> String {
    names
        .iter()
        .map(|n| ast::sql_quoted_identifier(n))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The query of a SELECT written as SQL.
fn parse_query(sql: &str) -> Result<QueryNode> {
    let mut statements = pintaildb_parser::parse_ast(sql)?;
    match (statements.pop(), statements.is_empty()) {
        (Some(Statement::Select(select)), true) => Ok(select.node),
        _ => Err(Error::new(ErrorKind::Internal, format!("not one SELECT: {sql}"))),
    }
}

fn star_columns(names: &[String]) -> Vec<ast::QualifiedColumnName> {
    names
        .iter()
        .map(|name| ast::QualifiedColumnName {
            qualification: Vec::new(),
            column: name.clone(),
        })
        .collect()
}

impl Lowering<'_> {
    fn alias(&mut self) -> String {
        let alias = format!("_f{}", self.next_alias);
        self.next_alias += 1;
        alias
    }

    /// The names of `query`'s columns.
    fn names(&mut self, query: &QueryNode) -> Result<Vec<String>> {
        let schema = schema_of(self.conn, SelectStatement { node: query.clone() })?;
        Ok(schema.into_iter().map(|(name, _)| name).collect())
    }

    /// `query` as an entry of a FROM clause, named `alias`: its table or table function when it is a plain scan.
    fn table_ref(query: QueryNode, alias: &str) -> TableRef {
        let plain = is_open(&query)
            && matches!(&query.kind, QueryNodeKind::Select(s) if s.where_clause.is_none()
                && s.from_table.alias.is_empty()
                && matches!(s.from_table.kind, TableRefKind::BaseTable { .. } | TableRefKind::TableFunction { .. }));
        let mut table = match query.kind {
            QueryNodeKind::Select(select) if plain => select.from_table,
            kind => TableRef::subquery(SelectStatement {
                node: QueryNode { kind, ..query },
            }),
        };
        table.alias = alias.to_string();
        table
    }

    fn query(&mut self, frame: &Frame) -> Result<QueryNode> {
        Ok(match &*frame.node {
            Node::Query(query) => query.clone(),
            Node::Filter(input, predicate) => {
                no_selector(predicate, "filter")?;
                let mut select = over(self.query(input)?);
                select.where_clause = Some(and(select.where_clause.take(), predicate.to_ast()));
                select.into()
            }
            Node::Select(input, exprs) => {
                let query = self.query(input)?;
                let exprs = self.expand(&query, exprs)?;
                let mut select = over(query);
                select.select_list = exprs.iter().map(Expr::select_item).collect();
                select.into()
            }
            Node::WithColumns(input, exprs) => {
                let query = self.query(input)?;
                let names = self.names(&query)?;
                let exprs = self.expand(&query, exprs)?;
                let mut star = ast::StarExpr::default();
                let mut added = Vec::new();
                for expr in &exprs {
                    let Some(name) = expr.output_name() else {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            format!("with_columns: \"{expr}\" has no name; give it one with alias()"),
                        ));
                    };
                    match names.iter().find(|n| n.eq_ignore_ascii_case(name)) {
                        Some(existing) => star.replace_list.push((existing.clone(), expr.to_ast())),
                        None => added.push(expr.select_item()),
                    }
                }
                let mut select = over(query);
                select.select_list = std::iter::once(ExprKind::Star(star).into()).chain(added).collect();
                select.into()
            }
            Node::Drop(input, names) => {
                let mut select = over(self.query(input)?);
                let star = ast::StarExpr {
                    exclude_list: star_columns(names),
                    ..ast::StarExpr::default()
                };
                select.select_list = vec![ExprKind::Star(star).into()];
                select.into()
            }
            Node::Rename(input, pairs) => {
                let mut select = over(self.query(input)?);
                let star = ast::StarExpr {
                    rename_list: pairs
                        .iter()
                        .map(|(old, new)| {
                            let old = ast::QualifiedColumnName {
                                qualification: Vec::new(),
                                column: old.clone(),
                            };
                            (old, new.clone())
                        })
                        .collect(),
                    ..ast::StarExpr::default()
                };
                select.select_list = vec![ExprKind::Star(star).into()];
                select.into()
            }
            Node::Aggregate {
                input,
                keys,
                aggregates,
                maintain_order,
            } => {
                keys.iter().try_for_each(|k| no_selector(k, "group_by"))?;
                let query = self.query(input)?;
                let aggregates = self.expand(&query, aggregates)?;
                if *maintain_order {
                    // number the input's rows, keep each group's first number, sort by it and drop it
                    const FIRST: &str = "__pintaildb_first_row";
                    let mut with_first = aggregates;
                    with_first.push(col(FIRST).min().alias(FIRST));
                    let ordered = Frame::new(Node::Query(query))
                        .with_row_index(FIRST, 0)
                        .group_by(keys.clone())
                        .agg(with_first)
                        .sort([FIRST])
                        .drop([FIRST]);
                    return self.query(&ordered);
                }
                let mut select = over(query);
                select.select_list = keys.iter().chain(&aggregates).map(Expr::select_item).collect();
                select.groups.group_expressions = keys.iter().map(Expr::to_ast).collect();
                // one grouping set of every key, as the parser gives `GROUP BY a, b`
                if !keys.is_empty() {
                    select.groups.grouping_sets = vec![(0..keys.len()).collect()];
                }
                select.into()
            }
            Node::Sort(input, by) => {
                by.iter().try_for_each(|k| no_selector(&k.expr, "sort"))?;
                let query = self.query(input)?;
                // ORDER BY binds a bare name to an output column; an expression of output columns needs them as the
                // columns of a FROM, so it sorts a SELECT over the query
                let bare = by
                    .iter()
                    .all(|key| matches!(key.expr.to_ast().kind, ExprKind::ColumnRef(_)));
                let mut query = if query.modifiers.is_empty() && (bare || is_open(&query)) {
                    query
                } else {
                    over(query).into()
                };
                query
                    .modifiers
                    .push(ast::ResultModifier::Order(by.iter().map(SortExpr::to_ast).collect()));
                query
            }
            Node::Slice { input, offset, length } => {
                let query = self.query(input)?;
                let limited = query
                    .modifiers
                    .iter()
                    .any(|m| matches!(m, ast::ResultModifier::Limit { .. }));
                let mut query = if limited { over(query).into() } else { query };
                query.modifiers.push(ast::ResultModifier::Limit {
                    limit: length.map(integer),
                    offset: (*offset > 0).then(|| integer(*offset)),
                    percent: false,
                });
                query
            }
            Node::Unique(input, subset) => {
                let query = self.query(input)?;
                let mut query = if query.modifiers.is_empty() {
                    query
                } else {
                    over(query).into()
                };
                let on = subset
                    .iter()
                    .flatten()
                    .map(|name| ast::Expr::column(vec![name.clone()]))
                    .collect();
                query.modifiers.push(ast::ResultModifier::Distinct(on));
                query
            }
            Node::Join {
                left,
                right,
                left_on,
                right_on,
                how,
                suffix,
            } => self.join(left, right, left_on, right_on, *how, suffix)?,
            Node::CrossJoin { left, right, suffix } => self.cross_join(left, right, suffix)?,
            Node::Concat(frames, how) => {
                let Some((first, rest)) = frames.split_first() else {
                    return Err(Error::new(ErrorKind::InvalidInput, "concat of no frames"));
                };
                if rest.is_empty() {
                    return self.query(first);
                }
                let children = frames.iter().map(|f| self.query(f)).collect::<Result<_>>()?;
                let setop_type = match how {
                    ConcatHow::Vertical => ast::SetOpType::Union,
                    ConcatHow::Diagonal => ast::SetOpType::UnionByName,
                };
                QueryNodeKind::SetOperation(ast::SetOperationNode {
                    setop_type,
                    setop_all: true,
                    children,
                })
                .into()
            }
            Node::SetOperation(left, right, op) => {
                let children = vec![self.query(left)?, self.query(right)?];
                let setop_type = match op {
                    SetOp::Union => ast::SetOpType::Union,
                    SetOp::Intersect => ast::SetOpType::Intersect,
                    SetOp::Except => ast::SetOpType::Except,
                };
                QueryNodeKind::SetOperation(ast::SetOperationNode {
                    setop_type,
                    setop_all: false,
                    children,
                })
                .into()
            }
            Node::AsofJoin {
                left,
                right,
                left_on,
                right_on,
                by_left,
                by_right,
                strategy,
                suffix,
            } => self.join_asof(left, right, left_on, right_on, by_left, by_right, *strategy, suffix)?,
            Node::Pivot {
                input,
                on,
                index,
                values,
                aggregate,
            } => {
                if values.is_empty() {
                    return Err(Error::new(ErrorKind::InvalidInput, "pivot needs a values column"));
                }
                if aggregate.is_empty() || !aggregate.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("pivot: \"{aggregate}\" is not the name of an aggregate function"),
                    ));
                }
                let query = self.query(input)?;
                let names = self.names(&query)?;
                for name in index.iter().chain([on]).chain(values) {
                    if !has_name(&names, name) {
                        return Err(Error::new(ErrorKind::Binder, format!("pivot: no column \"{name}\"")));
                    }
                }
                let index: Vec<String> = if index.is_empty() {
                    names
                        .iter()
                        .filter(|n| !n.eq_ignore_ascii_case(on) && !has_name(values, n))
                        .cloned()
                        .collect()
                } else {
                    index.clone()
                };
                // the columns are the distinct values of `on`, read now (as Polars' pivot reads them)
                let distinct: QueryNode = parse_query(&format!(
                    "SELECT DISTINCT {on} FROM ({}) ORDER BY {on} NULLS LAST",
                    sql_of(query.clone()),
                    on = ast::sql_quoted_identifier(on)
                ))?;
                let found = self
                    .conn
                    .query_statement(Statement::Select(SelectStatement { node: distinct }))?;
                let mut select_list: Vec<ast::Expr> =
                    index.iter().map(|n| ast::Expr::column(vec![n.clone()])).collect();
                for row in 0..found.row_count() {
                    let value = found.value(0, row);
                    let (label, matches) = if value.is_null() {
                        let test = ast::Expr::operator(ast::OperatorType::IsNull, vec![col(on).to_ast()]);
                        ("NULL".to_string(), test)
                    } else {
                        let label = value.try_to_string()?;
                        (label, col(on).eq(lit(value)).to_ast())
                    };
                    for column in values {
                        let mut call = ast::FunctionExpr::new(aggregate, vec![ast::Expr::column(vec![column.clone()])]);
                        call.filter = Some(Box::new(matches.clone()));
                        let name = if values.len() > 1 {
                            format!("{label}_{column}")
                        } else {
                            label.clone()
                        };
                        select_list.push(ast::Expr::from(call).with_alias(name));
                    }
                }
                let mut select = over(query);
                select.select_list = select_list;
                if !index.is_empty() {
                    select.groups.group_expressions =
                        index.iter().map(|n| ast::Expr::column(vec![n.clone()])).collect();
                    select.groups.grouping_sets = vec![(0..index.len()).collect()];
                }
                select.into()
            }
            Node::Unpivot {
                input,
                on,
                index,
                variable,
                value,
            } => {
                let query = sql_of(self.query(input)?);
                let (inner, columns) = if on.is_empty() {
                    let columns = if index.is_empty() {
                        "COLUMNS(*)".to_string()
                    } else {
                        format!("COLUMNS(* EXCLUDE ({}))", quoted_list(index))
                    };
                    (query, columns)
                } else {
                    let kept: Vec<String> = index.iter().chain(on).cloned().collect();
                    (format!("SELECT {} FROM ({query})", quoted_list(&kept)), quoted_list(on))
                };
                parse_query(&format!(
                    "SELECT * FROM (UNPIVOT ({inner}) ON {columns} INTO NAME {} VALUE {})",
                    ast::sql_quoted_identifier(variable),
                    ast::sql_quoted_identifier(value)
                ))?
            }
            Node::Explode(input, columns) => {
                let mut select = over(self.query(input)?);
                let star = ast::StarExpr {
                    replace_list: columns
                        .iter()
                        .map(|c| {
                            let unnest = ast::FunctionExpr::new("unnest", vec![ast::Expr::column(vec![c.clone()])]);
                            (c.clone(), unnest.into())
                        })
                        .collect(),
                    ..ast::StarExpr::default()
                };
                select.select_list = vec![ExprKind::Star(star).into()];
                // lists of one row are read side by side: refuse lengths that differ, as Polars does, rather
                // than pad the shorter ones with NULLs
                if let Some((first, rest)) = columns.split_first()
                    && !rest.is_empty()
                {
                    let differ = rest
                        .iter()
                        .map(|c| {
                            format!(
                                "len({}) <> len({})",
                                ast::sql_quoted_identifier(first),
                                ast::sql_quoted_identifier(c)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" OR ");
                    let message = ast::sql_string(&format!(
                        "explode: the lists of {} differ in length in a row",
                        columns.join(", ")
                    ));
                    let check = pintaildb_parser::parse_expression(&format!(
                        "CASE WHEN {differ} THEN error({message}) ELSE true END"
                    ))?;
                    select.where_clause = Some(and(select.where_clause.take(), check));
                }
                select.into()
            }
            Node::FillNull(input, value, subset) => {
                no_selector(value, "fill_null")?;
                let query = self.query(input)?;
                let schema = schema_of(self.conn, SelectStatement { node: query.clone() })?;
                let value_type = match subset {
                    Some(_) => None,
                    None => {
                        let probe: QueryNode = SelectNode {
                            select_list: vec![value.to_ast()],
                            ..SelectNode::default()
                        }
                        .into();
                        schema_of(self.conn, SelectStatement { node: probe })?
                            .pop()
                            .map(|(_, ty)| ty)
                    }
                };
                let mut star = ast::StarExpr::default();
                for (name, ty) in &schema {
                    let fill = match (subset, &value_type) {
                        (Some(subset), _) => has_name(subset, name),
                        (None, Some(v)) => ty.id() == v.id() || (ty.is_numeric() && v.is_numeric()),
                        (None, None) => false,
                    };
                    if fill {
                        let filled = ast::Expr::operator(
                            ast::OperatorType::Coalesce,
                            vec![
                                ast::Expr::column(vec![name.clone()]),
                                ast::Expr::cast(value.to_ast(), ast::CastType::Resolved(ty.clone())),
                            ],
                        );
                        star.replace_list.push((name.clone(), filled));
                    }
                }
                let mut select = over(query);
                select.select_list = vec![ExprKind::Star(star).into()];
                select.into()
            }
            Node::DropNulls(input, subset) => {
                let query = self.query(input)?;
                let names = match subset {
                    Some(names) => names.clone(),
                    None => self.names(&query)?,
                };
                let mut select = over(query);
                for name in names {
                    let test = ast::Expr::operator(ast::OperatorType::IsNotNull, vec![ast::Expr::column(vec![name])]);
                    select.where_clause = Some(and(select.where_clause.take(), test));
                }
                select.into()
            }
            Node::WithRowIndex(input, name, offset) => {
                let mut select = over(self.query(input)?);
                let index = (row_number() + lit(i64::try_from(*offset).unwrap_or(i64::MAX) - 1)).alias(name);
                select.select_list = vec![index.select_item(), ast::Expr::star()];
                select.into()
            }
            Node::Tail(input, n) => {
                let query = sql_of(self.query(input)?);
                parse_query(&format!(
                    "SELECT * FROM ({query}) LIMIT {n} OFFSET greatest((SELECT count(*) FROM ({query})) - {n}, 0)"
                ))?
            }
            Node::Sample {
                input,
                size,
                percent,
                seed,
            } => {
                let query = self.query(input)?;
                let plain =
                    is_open(&query) && matches!(&query.kind, QueryNodeKind::Select(s) if s.where_clause.is_none());
                let mut select = if plain {
                    over(query)
                } else {
                    SelectNode {
                        select_list: vec![ast::Expr::star()],
                        from_table: TableRef::subquery(SelectStatement { node: query }),
                        ..SelectNode::default()
                    }
                };
                select.sample = Some(ast::SampleOptions {
                    sample_size: size.clone(),
                    is_percentage: *percent,
                    method: if *percent {
                        ast::SampleMethod::Bernoulli
                    } else {
                        ast::SampleMethod::Reservoir
                    },
                    seed: *seed,
                    repeatable: false,
                });
                select.into()
            }
        })
    }

    /// The expressions with each one built from a selector repeated for each column of `query` it picks.
    fn expand(&mut self, query: &QueryNode, exprs: &[Expr]) -> Result<Vec<Expr>> {
        if exprs.iter().all(|e| e.selector().is_none()) {
            return Ok(exprs.to_vec());
        }
        let schema = schema_of(self.conn, SelectStatement { node: query.clone() })?;
        let mut out = Vec::new();
        for expr in exprs {
            match expr.selector() {
                None => out.push(expr.clone()),
                Some(selector) => {
                    for name in selector.resolve(&schema)? {
                        out.push(expr.for_column(&name));
                    }
                }
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn join_asof(
        &mut self,
        left: &Frame,
        right: &Frame,
        left_on: &str,
        right_on: &str,
        by_left: &[String],
        by_right: &[String],
        strategy: AsofStrategy,
        suffix: &str,
    ) -> Result<QueryNode> {
        if by_left.len() != by_right.len() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "join_asof needs as many left by-columns as right ones: got {} and {}",
                    by_left.len(),
                    by_right.len()
                ),
            ));
        }
        let ((left_ref, left_names, la), (right_ref, right_names, ra)) = self.sides(left, right)?;
        let op = match strategy {
            AsofStrategy::Backward => ast::ComparisonOp::GreaterThanOrEqual,
            AsofStrategy::Forward => ast::ComparisonOp::LessThanOrEqual,
        };
        let nearest = ast::Expr::comparison(op, column(&la, left_on), column(&ra, right_on));
        let condition = by_left
            .iter()
            .zip(by_right)
            .map(|(l, r)| ast::Expr::comparison(ast::ComparisonOp::Equal, column(&la, l), column(&ra, r)))
            .chain([nearest])
            .reduce(|a, b| *and(Some(Box::new(a)), b))
            .expect("the nearest condition");
        let mut select_list: Vec<ast::Expr> = left_names.iter().map(|name| column(&la, name)).collect();
        let skip: Vec<String> = by_right.iter().cloned().chain([right_on.to_string()]).collect();
        select_list.extend(Self::right_columns(&ra, &right_names, &skip, &left_names, suffix));
        let join = ast::JoinRef {
            left: Box::new(left_ref),
            right: Box::new(right_ref),
            condition: Some(Box::new(condition)),
            using_columns: Vec::new(),
            join_type: ast::JoinType::Left,
            ref_type: ast::JoinRefType::Asof,
            is_implicit: false,
            nearest_count: 0,
            nearest_descending: false,
            nearest_approx: false,
            ranking_expression: None,
        };
        Ok(SelectNode {
            select_list,
            from_table: TableRefKind::Join(join).into(),
            ..SelectNode::default()
        }
        .into())
    }

    /// The two sides of a join, with their names and aliases.
    #[allow(clippy::type_complexity)]
    fn sides(
        &mut self,
        left: &Frame,
        right: &Frame,
    ) -> Result<((TableRef, Vec<String>, String), (TableRef, Vec<String>, String))> {
        let (left, right) = (self.query(left)?, self.query(right)?);
        let (left_names, right_names) = (self.names(&left)?, self.names(&right)?);
        let (left_alias, right_alias) = (self.alias(), self.alias());
        Ok((
            (Self::table_ref(left, &left_alias), left_names, left_alias),
            (Self::table_ref(right, &right_alias), right_names, right_alias),
        ))
    }

    /// The right side's columns but `skip`, with `suffix` on those whose names the left has.
    fn right_columns(
        alias: &str,
        names: &[String],
        skip: &[String],
        left_names: &[String],
        suffix: &str,
    ) -> Vec<ast::Expr> {
        names
            .iter()
            .filter(|name| !has_name(skip, name))
            .map(|name| {
                let column = column(alias, name);
                if has_name(left_names, name) {
                    column.with_alias(format!("{name}{suffix}"))
                } else {
                    column
                }
            })
            .collect()
    }

    fn join(
        &mut self,
        left: &Frame,
        right: &Frame,
        left_on: &[Expr],
        right_on: &[Expr],
        how: JoinHow,
        suffix: &str,
    ) -> Result<QueryNode> {
        if left_on.len() != right_on.len() || left_on.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "join needs as many left keys as right keys, and one at least: got {} and {}",
                    left_on.len(),
                    right_on.len()
                ),
            ));
        }
        left_on
            .iter()
            .chain(right_on)
            .try_for_each(|k| no_selector(k, "join"))?;
        let ((left_ref, left_names, la), (right_ref, right_names, ra)) = self.sides(left, right)?;
        let condition = left_on
            .iter()
            .zip(right_on)
            .map(|(l, r)| ast::Expr::comparison(ast::ComparisonOp::Equal, qualified(l, &la), qualified(r, &ra)))
            .reduce(|a, b| *and(Some(Box::new(a)), b))
            .expect("one key at least");
        let (join_type, coalesce_keys) = match how {
            JoinHow::Inner => (ast::JoinType::Inner, true),
            JoinHow::Left => (ast::JoinType::Left, true),
            JoinHow::Right => (ast::JoinType::Right, true),
            JoinHow::Full => (ast::JoinType::Outer, false),
            JoinHow::Semi => (ast::JoinType::Semi, true),
            JoinHow::Anti => (ast::JoinType::Anti, true),
        };
        // a pair of bare columns is a named key: the right one is left out, and a right join takes it from the right
        let named: Vec<(Option<String>, Option<String>)> = left_on
            .iter()
            .zip(right_on)
            .map(|(l, r)| match (bare(l), bare(r)) {
                (Some(l), Some(r)) => (Some(l), Some(r)),
                _ => (None, None),
            })
            .collect();
        let mut select_list: Vec<ast::Expr> = left_names
            .iter()
            .map(|name| {
                let key = named
                    .iter()
                    .find(|(l, _)| l.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(name)));
                match key {
                    Some((_, Some(r))) if how == JoinHow::Right => column(&ra, r).with_alias(name.clone()),
                    _ => column(&la, name),
                }
            })
            .collect();
        if !matches!(how, JoinHow::Semi | JoinHow::Anti) {
            let skip: Vec<String> = if coalesce_keys {
                named.iter().filter_map(|(_, r)| r.clone()).collect()
            } else {
                Vec::new()
            };
            select_list.extend(Self::right_columns(&ra, &right_names, &skip, &left_names, suffix));
        }
        let join = ast::JoinRef {
            left: Box::new(left_ref),
            right: Box::new(right_ref),
            condition: Some(Box::new(condition)),
            using_columns: Vec::new(),
            join_type,
            ref_type: ast::JoinRefType::Regular,
            is_implicit: false,
            nearest_count: 0,
            nearest_descending: false,
            nearest_approx: false,
            ranking_expression: None,
        };
        Ok(SelectNode {
            select_list,
            from_table: TableRefKind::Join(join).into(),
            ..SelectNode::default()
        }
        .into())
    }

    fn cross_join(&mut self, left: &Frame, right: &Frame, suffix: &str) -> Result<QueryNode> {
        let ((left_ref, left_names, la), (right_ref, right_names, ra)) = self.sides(left, right)?;
        let mut select_list: Vec<ast::Expr> = left_names.iter().map(|name| column(&la, name)).collect();
        select_list.extend(Self::right_columns(&ra, &right_names, &[], &left_names, suffix));
        let join = ast::JoinRef {
            left: Box::new(left_ref),
            right: Box::new(right_ref),
            condition: None,
            using_columns: Vec::new(),
            join_type: ast::JoinType::Inner,
            ref_type: ast::JoinRefType::Cross,
            is_implicit: false,
            nearest_count: 0,
            nearest_descending: false,
            nearest_approx: false,
            ranking_expression: None,
        };
        Ok(SelectNode {
            select_list,
            from_table: TableRefKind::Join(join).into(),
            ..SelectNode::default()
        }
        .into())
    }
}
