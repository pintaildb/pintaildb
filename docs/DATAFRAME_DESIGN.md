# DataFrame API: design draft

Status, 2026-12-12: phases 1, 2, 4, 5 and 6 (§10) are built: phase 1 on `phase-535-statement-api`, phase 2 on
`phase-536-frame-core` (`crates/pintaildb/src/frame/`), phase 4 on `phase-539-python-frames`, phase 5 on
`phase-540-frame-operations`, phase 6 on `phase-541-frame-step-errors`. Phase 3 is dropped (§14). §13–§16 list where the build differs from this draft.

## 1. Goal

Give PintailDB a way to write queries as method chains over typed expressions, as Polars and Spark
do, alongside SQL:

```python
from pintaildb import col, lit

(pdb.scan_parquet("orders.parquet")
    .filter(col("status") == "shipped")
    .with_columns((col("price") * col("qty")).alias("total"))
    .group_by("region")
    .agg(col("total").sum().alias("revenue"), col("id").count().alias("orders"))
    .sort("revenue", descending=True)
    .collect())
```

```rust
use pintaildb::frame::{col, lit, Frame};

let revenue = Frame::scan_parquet("orders.parquet")
    .filter(col("status").eq(lit("shipped")))
    .with_columns([(col("price") * col("qty")).alias("total")])
    .group_by(["region"])
    .agg([col("total").sum().alias("revenue"), col("id").count().alias("orders")])
    .sort(["revenue"], SortOptions::descending())
    .collect(&mut conn)?;
```

A frame is a description of a query. Building one doesn't read data or open the catalog. The query
runs when the caller asks for rows (`collect`, `to_arrow`, `stream`, `write_parquet`, ...).

The engine itself doesn't change: a frame turns into the same AST the SQL parser produces, and from
there the binder, optimizer and executor handle it as they handle SQL. Filter and projection
pushdown, join ordering, parallel execution and spilling all apply.

Out of scope: running one query on many machines (Spark's cluster side; see `docs/DISTRIBUTED.md`
on `phase-409-forced-exchange`), eager per-step execution as in pandas, and UDFs written in Python
that run per row.

## 2. What exists

| Piece | Where | What it does |
|---|---|---|
| `Relation` (Rust) | `crates/pintaildb/src/relation.rs` | Query built step by step. It holds **SQL text**: each step wraps the previous query as a subquery (`SELECT * FROM (...) WHERE {condition}`). Expressions are strings. |
| `Relation` (Python) | `crates/pintaildb-python/src/relation.rs` | Wraps the Rust `Relation`. Each step is bound when it is built (`bind`), so `.columns` and `.types` are known; it keeps the Python objects (pandas and Arrow frames) the query reads. Has `select`, `sort`, `show`, `fetch*`, `to_csv`, `to_parquet`, `insert_into`, `explain`, `__getattr__` for columns. |
| SQL AST | `crates/pintaildb-parser/src/ast.rs` | `Statement`, `SelectStatement { node: QueryNode }`, `SelectNode` (`select_list`, `from_table`, `where_clause`, `groups`, `having`, `qualify`, `sample`), `SetOperationNode`, `Expr` / `ExprKind`, `FunctionExpr`, `WindowExpr`, `TableRef`, `JoinRef`, `ResultModifier`. Every node implements `Display`, which prints it back as SQL. |
| Running a parsed statement | `crates/pintaildb-database/src/lib.rs` | `prepare_statement(Statement)` and `run_statement(&Statement)` exist, but are private: the public `query` / `prepare` take text only. |
| Input from Python objects | `pintaildb-python`: `from_arrow`, `from_df`, replacement scans | pandas, Arrow and Polars objects read by name. |

What's missing compared with Polars and Spark:

1. **No expression type.** `filter("price > 10")` can't be built in code, checked or completed by an
   editor. A column name that needs quoting has to be quoted by hand.
2. **SQL text in, SQL text out.** Each step formats a string and the engine parses it again.
   Mistakes (bad quoting, an alias clash) show up only when the query runs, with a location in SQL
   the user never wrote.
3. **Operations missing:** `with_columns`, `drop`, `rename`, multi-aggregate `group_by().agg()`,
   window expressions (`.over()`), `when/then/otherwise`, `pivot` / `unpivot`, `explode`,
   `fill_null`, `drop_nulls`, `unique(subset)`, `join_asof`, `head` / `tail`, `sample`, `with_row_index`,
   a schema that can be asked for without running the query, and `to_polars`.

## 3. Requirements

**Must have**
- A typed expression builder (`col`, `lit`, operators, functions, `alias`, `cast`, aggregates, window
  `.over()`, `when/then/otherwise`), in Rust and in Python.
- A lazy frame whose operations cover §5.
- Frames lower to the parser AST, not to SQL text, and run through the same engine path as SQL.
- `schema()` (names and types) without running the query, from binding only.
- Output as `QueryResult`, Arrow record batches (whole and streamed), Parquet / CSV / JSON files, a new
  table or view; in Python also pandas and Polars.
- `explain()` showing the optimized plan, and `to_sql()` showing the SQL the frame stands for.
- Errors name the frame step and the expression they come from.
- SQL strings still accepted wherever an expression goes (`filter("price > 10")`), so the existing
  `Relation` API keeps working.

**Should have**
- Selectors: `all()`, `exclude(...)`, `cs.numeric()`, `cs.by_name(regex)`, the way Polars has them.
  They map to `*`, `* EXCLUDE (...)` and `COLUMNS(...)`, which the binder already supports.
- Expression namespaces: `.str`, `.dt`, `.list`, `.struct_`.
- Frames over each other in one query (`join`, `concat`, `union`), including the same frame twice
  (self-join), with generated aliases that don't clash.
- Common table expressions for a frame used more than once in one query (`cache()`).

**Not in this version**
- Spark's cluster execution, `repartition`, `persist` to a cluster.
- Python lambdas inside expressions (`map_elements`). Python scalar UDFs, which the Python package
  already registers, can be called by name.
- Mutating frames in place.

## 4. Where it sits

```
common → parser → core (catalog … execution) → main → pintaildb (frame) → python, cli, capi
```

- The frame API lives in the facade crate: `crates/pintaildb/src/frame/`. It depends on
  `pintaildb-parser` (the AST) and on `pintaildb-database` (to run). Nothing in `pintaildb-core` changes,
  which keeps it clear of the crate split (CLAUDE.md §1) and of new upward dependencies.
- `pintaildb-database` gains public statement-level entry points (§7.1).
- `pintaildb-python` wraps the Rust types (§9). Python code doesn't build SQL text.
- No `unsafe` anywhere in this work. No per-row `Value` code is added: frames are a front end, and
  the executor's typed kernels do the work.

## 5. Frame operations and what they lower to

A frame is a tree of `FrameNode`s. Each node lowers to an AST `QueryNode` (§6).

| Frame operation | AST it lowers to |
|---|---|
| `Frame::table(name)`, `table_in(schema, name)` | `SelectNode { select_list: [*], from_table: BaseTable }` |
| `scan_parquet / scan_csv / scan_json(path, options)` | `from_table`: `TableFunction` (`read_parquet(...)`) |
| `Frame::sql(text)` | the parsed `SelectStatement` (text parsed once, when the frame is built) |
| `Frame::values(rows, names)` | `TableRefKind::ExpressionList` |
| `from_arrow(batches)` (Rust), `from_df` / `from_arrow` / `from_polars` (Python) | a scan of the registered object (Python: the existing replacement scan; Rust: `arrow_import`) |
| `select(exprs)` | new `SelectNode` over the input, `select_list = exprs` |
| `with_columns(exprs)` | `SELECT * REPLACE (e AS name ...), e AS new_name ...` — a column that exists is replaced in place, a new one goes at the end (Polars' rule) |
| `drop(names)` | `SELECT * EXCLUDE (names)` |
| `rename(map)` | `SELECT * RENAME (old AS new, ...)` |
| `filter(pred)` | `where_clause` of a `SelectNode` over the input; merged into the input's node when the input is a plain `SELECT *` (§6.2) |
| `group_by(keys).agg(exprs)` | `SelectNode { select_list: keys ++ exprs, groups }` |
| `group_by(keys).agg(...)` with `maintain_order` | as above plus `ORDER BY` first appearance (`min(rowid)` of each group) |
| `agg(exprs)` on the whole frame | `SelectNode` with aggregates and no groups |
| `sort(by, descending, nulls_last)` | `ResultModifier::Order` |
| `head(n)` / `limit(n)` / `slice(offset, n)` | `ResultModifier::Limit` |
| `tail(n)` | sort by `row_number()` descending, limit, sort back |
| `unique(subset, keep)` | `ResultModifier::Distinct` (empty: `DISTINCT`; with a subset: `DISTINCT ON`) |
| `join(other, on / left_on / right_on, how)` | `TableRefKind::Join` (`JoinType` `Inner`, `Left`, `Right`, `Outer`, `Semi`, `Anti`; cross product through `JoinRefType`) |
| `join_asof(other, on, by, strategy)` | `ASOF JOIN` |
| `concat([frames], how="vertical" / "diagonal")` | `UNION ALL` / `UNION ALL BY NAME` |
| `union`, `intersect`, `except_` | `SetOperationNode` |
| `pivot(on, index, values, agg)` | `TableRefKind::Pivot` |
| `unpivot(index, on, variable, value)` | `TableRefKind::Pivot` (unpivot) |
| `explode(columns)` | `SELECT * REPLACE (unnest(col) AS col)` |
| `fill_null(value / strategy)` | `REPLACE (coalesce(c, v) AS c)` per column; forward fill: `last_value(c IGNORE NULLS) OVER (ORDER BY ...)` |
| `drop_nulls(subset)` | `WHERE c1 IS NOT NULL AND ...` |
| `with_row_index(name)` | `row_number() OVER () - 1 AS name` |
| `sample(n / fraction, seed)` | `SelectNode.sample` |
| `cache()` | the frame becomes a CTE (`CteMap`) of the query that uses it, `MATERIALIZED` |

Each step that can't merge into its input (§6.2) adds a subquery, as `Relation` does now. The
optimizer already removes those: projections and filters pass through subqueries, and the plan is the
one the equivalent hand-written SQL gets.

## 6. Expressions

### 6.1 Rust types

```rust
pub struct Expr(ExprNode);           // cheap to clone: Arc inside

enum ExprNode {
    Column(Vec<String>),             // col("a"), col("t.a")
    Literal(Value),                  // lit(1), lit("x"), lit(None)
    Sql(Arc<ast::Expr>),             // a string expression, parsed once
    Binary(BinaryOp, Expr, Expr),    // + - * / % == != < <= > >= & | ...
    Not(Expr), Neg(Expr),
    IsNull(Expr), IsNotNull(Expr),
    Cast { expr: Expr, to: LogicalType, strict: bool },
    Function { name: String, args: Vec<Expr>, distinct: bool, filter: Option<Expr>, order_by: Vec<SortExpr> },
    Window { function: Expr, partition_by: Vec<Expr>, order_by: Vec<SortExpr>, frame: Option<WindowFrame> },
    Case { whens: Vec<(Expr, Expr)>, otherwise: Option<Expr> },
    InList { expr: Expr, list: Vec<Expr>, negated: bool },
    Between { expr: Expr, low: Expr, high: Expr },
    Alias(Expr, String),
    Selector(Selector),              // all(), exclude(...), by type, by regex
    Subquery(Box<Frame>, SubqueryKind),  // exists, in, scalar
}
```

The API is methods on `Expr` plus `std::ops` for arithmetic. Comparisons are methods (`eq`, `lt`,
...) in Rust, because `PartialEq` must return `bool`, and operators in Python. Functions not covered
by a method stay available by name: `call("levenshtein", [col("a"), col("b")])`. That way every
engine function, extension function and UDF works without a wrapper.

Lowering is one function, `Expr -> ast::Expr`. It sets `ast::Expr.alias` for `Alias`, maps
`Function` to `FunctionExpr`, `Window` to `WindowExpr`, `Case` to `ExprKind::Case`, and so on. A
`Sql` expression is used as parsed. The parser has no entry for a single expression, so one is
added: `pintaildb_parser::parse_expression(text)`, which parses `SELECT {text}` and returns the one
select item (an error if there is more than one).

### 6.2 Merging steps

Lowering folds a step into its input's `SelectNode` when that keeps the meaning, so that the SQL
`to_sql()` shows and `explain()` prints stays readable:

- `filter` after a scan or another `filter`: `AND` into `where_clause`.
- `filter` after `agg`: into `having`, when the predicate uses only output names.
- `filter` on a window result: into `qualify`.
- `sort`, `limit` at the end: modifiers of the last node.
- `select` after `select` / `with_columns`: a new node (merging needs expression inlining, which the
  optimizer does better).

Merging is a readability step only. Correctness doesn't depend on it, and the plan is the same
with or without it, which the tests check (§11).

### 6.3 Names

- `col("a")` binds to the input frame's column `a`, case-insensitively, as in SQL.
- After a join, a name both sides have needs a qualifier. `join` gives each input a generated alias
  (`_f0`, `_f1`, ...) unless `alias()` gave one, and `col("orders.id")` or `other_frame.col("id")`
  picks a side. Polars' `suffix="_right"` is the default for clashing names in the output.
- An expression without `alias` is named as SQL names it, except a bare column keeps its name
  through functions where Polars keeps it (`col("a").sum()` is named `a`, not `sum(a)`). This
  matters for Polars users, so the Polars rule is followed in the frame API; `Relation` keeps the
  SQL rule.

## 7. Running a frame

### 7.1 New entry points in `pintaildb-database` and the facade

`ClientContext::query_text` parses and then runs each statement, and the parts after parsing
(appended CTEs, profiling, error location, transaction handling) don't need the text. It is split:

```rust
pub fn query_statement(&mut self, statement: Statement) -> Result<MaterializedQueryResult>;
pub fn prepare_parsed(&mut self, statement: Statement) -> Result<Arc<PreparedStatementData>>;
pub fn query_statement_stream(&mut self, statement: Statement, on_item: ...) -> Result<()>;
pub fn parse(&self, sql: &str) -> Result<Vec<Statement>>;      // with the session's parser settings
pub fn parse_expression(&self, text: &str) -> Result<Expr>;
```

`query(sql)` becomes `parse` followed by the same path. The text logged and profiled for a frame's
statement is its `Display` form.

The facade (`crates/pintaildb/src/lib.rs`) gets the matching `Connection` methods, and Arrow
variants (`query_statement_arrow`, `query_statement_arrow_stream`), and re-exports the AST as `pintaildb::ast`.

### 7.2 Frame output methods

| Method | Does |
|---|---|
| `collect(&mut conn)` | runs, returns `QueryResult` |
| `to_arrow(&mut conn, batch_rows)` / `stream_arrow(...)` | Arrow record batches, whole or streamed |
| `schema(&mut conn)` | `prepare_parsed` only: names and types, nothing runs |
| `explain(&mut conn, analyze)` | `Statement::Explain` around the frame |
| `to_sql(&mut conn)` | the AST printed with `Display` (a connection, as `with_columns` and `join` need their input's columns, §13) |
| `write_parquet / write_csv / write_json(path, options)` | `COPY (query) TO path` |
| `create_table(name)` / `create_view(name)` / `insert_into(name)` | `CREATE TABLE AS`, `CREATE VIEW`, `INSERT INTO ... SELECT` |

A frame doesn't hold a connection in Rust: the caller passes one to each output method, so a frame
is plain data (`Clone + Send + Sync`) and can be built on any thread. Python frames do hold their
connection (§9), as `Relation` does now.

### 7.3 Errors

Binder errors carry a location in the statement text. For a frame, the location is mapped back to
the step: each `FrameNode` records the range its node takes in the printed SQL, and the error
reads "in `filter` (step 3): column "pricee" not found. Did you mean "price"?". Without the
mapping (first version), the message shows the generated SQL with the location marked, which is
what `Relation` gives now.

## 8. Relation and Frame

*Dropped: see §14. `Relation` stays SQL text.*

The two APIs stay, with one implementation:

- `Relation` keeps its methods and string arguments; inside, it becomes a `Frame` whose expressions
  are `Expr::Sql`. Its SQL-text field goes away, and so does the string formatting in
  `relation.rs`.
- Existing tests of `Relation` stay as they are and must pass unchanged: they are the check that the
  rewrite kept behaviour.
- `Relation::frame()` and `Frame::relation()` convert both ways.

## 9. Python

- New module `pintaildb.frame` re-exported at the top: `col`, `lit`, `when`, `all`, `exclude`,
  `selectors as cs`, `Frame`, plus top-level `scan_parquet`, `scan_csv`, `scan_json`, `frame(df)`.
- `Expr` and `Frame` are pyo3 classes over the Rust types; operators map to `__add__`, `__eq__`,
  `__and__`, `__invert__` and so on. `__bool__` on an `Expr` raises, as in Polars, so `a == b and c`
  fails loudly instead of silently picking one side.
- A Python frame holds its connection (default connection when none is given) and the Python
  objects it reads (as `PyRelation.objects` does now).
- `.schema` and `.columns` bind on first use and cache the result. Steps don't bind when built, so a
  long chain doesn't prepare a query per step (the Python `Relation` binds every step now; that
  stays for `Relation` only).
- Output: `collect()` returns a PintailDB result, `to_arrow()`, `to_pandas()`, `to_polars()`
  (through Arrow, no copy where Arrow allows), `fetch_record_batches()`, `write_parquet(...)`.
- `.pyi` stubs for `Expr` and `Frame`, so editors complete methods and type checkers see them.
- Polars and Spark compatibility is by method names and argument names, not by importing their
  types: code moved from Polars mostly runs after changing the import. Differences are listed in
  the docs, not hidden.

## 10. Phases

1. **Statement entry points** (§7.1): `query_statement`, `prepare_parsed`, `query_statement_stream`, `parse`, `parse_expression` in
   `pintaildb-database` and the facade; `parse_expression` in the parser. Tests: every statement in
   the sqllogictest corpus run as text and as parsed AST gives the same result (`PINTAILDB_SLT_PARSED=1`).
2. **`Expr` and core frame operations** in `crates/pintaildb/src/frame/`: scans, `select`,
   `with_columns`, `drop`, `rename`, `filter`, `group_by().agg()`, `sort`, `limit`, `unique`, `join`,
   `concat`, `collect`, `schema`, `to_sql`, `explain`.
3. **`Relation` on `Frame`** (§8). `relation.rs` string building goes away.
4. **Python `Expr` and `Frame`**, stubs, `to_polars`, docs page in `docs/manual`.
5. **Remaining operations**: windows, `when/then`, namespaces, selectors, `pivot`, `unpivot`,
   `explode`, `fill_null`, `join_asof`, `tail`, `sample`, `cache`.
6. **Error mapping to steps** (§7.3).

Each phase is its own branch and changelog entry; phases 1–3 change no user-visible behaviour
except the new API.

## 11. Testing

- **Same plan as SQL.** For each frame operation, a test builds the frame and the hand-written SQL,
  and checks the optimized plans (`EXPLAIN`) and the results are equal.
- **Merging (§6.2)** checked by comparing plans with merging on and off.
- **TPC-H as frames.** The 22 queries written with the frame API under `crates/pintaildb/tests/`,
  checked against the SQL answers, and timed: they must run within noise of the SQL versions.
- **Python.** pytest against Polars on the same data for the operations both have, comparing
  results (names, types, rows; row order only where sorted).
- **`Relation` tests unchanged** (§8).

## 12. Open questions

1. **Column order after `with_columns`.** Polars keeps a replaced column in place and appends new
   ones; `SELECT * REPLACE` does the same. Confirm no case (duplicate names in the input) differs.
2. **Naming rule** (§6.3): follow Polars for the frame API, or SQL everywhere? Draft says Polars,
   because that's who this API is for.
3. **Rust comparison syntax.** `col("a").eq(lit(1))` is clumsy. A small macro (`expr!(a == 1)`)
   could help later; not in the first version.
4. **Spark-style names** (`withColumn`, `groupBy`, `where`) as aliases in Python? Cheap to add, but
   doubles the surface. Draft: not now.
5. **Frames that hold a connection in Rust** for convenience (`frame.on(&mut conn).collect()`)
   instead of passing one per call. Draft: pass per call; revisit after phase 2.

## 13. As built in phase 2

Where phase 2 differs from the sections above:

- **`Expr` is the parser's expression and a name** (`node: ast::Expr`, `name: Option<String>`), not a tree of its
  own (§6.1): each method builds the AST node at once, so lowering an expression is a copy. A `Sql` variant isn't
  needed either: `sql_expr(text)` parses into the same type.
- **Lowering needs a connection.** `with_columns` must know whether a name is a column of its input (replace in
  place) or new (append), and `join` must know both sides' columns to leave out right keys and add suffixes. So
  `to_statement`, `to_sql`, `schema` and the output methods take `&mut Connection`, and those steps bind their
  input (`prepare_parsed`) while lowering. Other steps need no binding.
- **Names follow Polars** (§6.3, open question 2): `col("a").sum()` is `a`, `col("a") + col("b")` is `a`, a
  constant is `literal`, `len()` is `len`.
- **Join keys are column names** (`join(other, left_on, right_on, how)`), not expressions; expressions as keys come
  with the qualified columns of phase 5. Output columns are listed explicitly (`_f0.id`, `_f1.name AS name_right`),
  which settles open question 1 for joins: left columns, then the right ones but its keys.
- **`!` replaces `not()`**: an inherent `not` would shadow `std::ops::Not`, which clippy refuses.
- **Merging (§6.2)**: a step over a query that is `SELECT *` of a table, table function or subquery with at most a
  WHERE changes that query (select list, WHERE, GROUP BY) instead of selecting from it. A sort is added to its
  input unless the input has modifiers or the keys are expressions over an input that isn't such a `SELECT *` (an
  expression of output columns isn't valid in ORDER BY). A `HAVING`/`QUALIFY` merge isn't done: a filter after an
  aggregate selects from it, and the optimizer gives the same plan.
- **Not yet:** `write_parquet` / `create_table` and the other writers of §7.2, `cache()`, window expressions,
  selectors beyond `all()` / `exclude()` (phase 5), and error mapping to steps (phase 6).

## 14. Phases 3 and 4

**Phase 3 (Relation on Frame) is dropped** (decided 2026-12-12). The Rust `Relation`'s only real user is the Python
package, which builds its own SQL around `relation.sql()` (joins with aliases, COPY, CREATE, EXPLAIN, `len`) and runs
`?` parameters by position. Rebuilding `Relation` on `Frame` would have meant printing parsed SQL back out for
Python to parse again, and a parser option to renumber `?` so that two relations with parameters still combine;
the string building would mostly have moved into Python, not gone. `Relation` stays the DuckDB-style API over SQL
text, and frames are the typed API next to it.

**Phase 4 (Python) as built:**
- `crates/pintaildb-python/src/frame.rs`: `Frame`, `Expr`, `GroupBy`, `When` / `Then`, and `col`, `lit`, `when`,
  `len`, `all`, `exclude`, `call`, `sql_expr`, `concat`. Expressions take Python values next to them as constants
  (`col("a") == "x"`, `2 * col("a")`); where a column goes, a string is a column name.
- **A Python frame runs as a `Relation` of its SQL.** It lowers on its connection (inside `engine`, so the Python
  objects it reads are in scope), and its outputs call the relation's: `collect()` / `to_arrow()` give a pyarrow
  Table, `to_pandas()`, `to_polars()`, `fetchall()`, `show()`, `write_parquet()`, `write_csv()`,
  `__arrow_c_stream__`, and `relation()` for the rest. So the frame's SQL goes through its printed text: the Rust
  frame tests run both the parsed statement and the printed SQL, which caught GROUP BY not printing until
  `grouping_sets` was filled in.
- Steps don't bind when built (§9): `columns`, `schema`, `sql()` and the outputs do.
- The module is `pintaildb.frames`, not `pintaildb.frame`: the module-level function `pintaildb.frame(source)` would
  hide a submodule of that name from `import pintaildb.frame`.
- `col`, `lit`, `when` and `concat` are also in `pintaildb`; `len` and `all` only in `pintaildb.frames`, so that
  `from pintaildb import *` doesn't hide Python's built-ins.
- A `Relation` with `params=` values can't become a frame (`NotSupportedError`): a frame carries no values.

## 15. Phase 5 as built

- **Windows** are methods that make the expression's aggregate or window function a `WindowExpr`: `over` /
  `over_ordered` (Python: `over(*partition_by, order_by=, descending=)`) set the partitions and order of every
  aggregate at the top of the expression or under its operators, so `(col("x") - col("x").mean()).over("g")`
  works. `rank`, `dense_rank`, `shift`, `diff`, the `cum_*` functions and the fills build windows themselves; the
  cumulative ones and the fills use a `ROWS` frame. Python's `rank(method=)` takes `min`, `dense` and `ordinal`
  (Polars' default, `average`, has no SQL function and is refused).
- **Namespaces** (`str`, `dt`, `list`) are thin: each method is one engine function, named after the column.
- **Selectors are resolved while lowering.** An expression built on a selector holds a placeholder column; the
  step (`select`, `with_columns`, `agg`) binds its input, picks the columns by name and type, and repeats the
  expression once per column with the placeholder replaced. `COLUMNS(...)` was not used because it can't pick by
  type. A selector in `filter`, `sort` or `group_by` is an error.
- **`pivot` reads the distinct values of `on` while lowering** and builds `agg(v) FILTER (WHERE on = value) AS
  "value"` per value, grouped by the index. The SQL `PIVOT` without `IN` becomes several statements (it makes an
  enum type first), which a frame, one SELECT, can't hold. Polars' pivot is eager too.
- `unpivot`, `tail` (`LIMIT n OFFSET greatest(count - n, 0)`) are built as SQL text and parsed; the rest are AST.
- `cache()` runs the query into a temporary table (`_pintaildb_frame_cache_N`) and gives a frame of it: Polars'
  `collect().lazy()`, not the shared-CTE design of §5, which would only help a frame used twice in one query.
- Writers (`create_table`, `write_parquet`, `write_csv`) are in Rust; Python's go through `Relation`.
- The items left out of phase 5 came in phase 542 (§17).

## 16. Phase 6 as built

§7.3 planned to map the error's location in the printed SQL back to the step that printed it. Frames build AST
nodes with no source locations, and merged steps share one SELECT, so ranges would have been both new plumbing
and ambiguous. Instead, on a binder, catalog, parser or invalid-input error, the frame binds its steps one at a
time from the sources on (`Frame::diagnose`): post-order, a join's inputs first, left before right, numbered as
written. The first step that doesn't bind gives the error, its message prefixed with ``in `step` (step N): ``,
its kind unchanged (so Python raises the same exception class). Errors only reading rows gives (a bad cast of a
value) keep the engine's message. The rebinding costs nothing until there is an error.

Python frames run as a `Relation` of their SQL, so their errors come from binding that relation; the frame then
asks `Frame::diagnose` on its connection, with its Python objects in scope.

## 17. Phase 542: the rest

- `union` / `intersect` / `except` (Python `except_`) are `SetOperationNode`s without `ALL`; `concat` stays the
  `UNION ALL`.
- `group_by(...).maintain_order()` lowers as `with_row_index` → aggregate with `min(index)` → sort by it → drop
  it, built from frame steps over the lowered input. It relies on `row_number() OVER ()` numbering rows in scan
  order, which holds (checked on 2M rows over several threads), as Polars' row order does.
- `join_on` takes expressions as keys; each column a key reads is qualified with its side's alias. A key pair of
  two bare columns is a named key (the right one left out, a right join's taken from the right); any other key
  keeps both sides' columns. Python's `on` / `left_on` / `right_on` take names or expressions.
- `explode` of several columns adds `WHERE CASE WHEN len(a) <> len(b) ... THEN error(...) ELSE true END`, so lists
  of different lengths in one row are an error, as in Polars, instead of padded with NULLs. A NULL list matches
  any length.

