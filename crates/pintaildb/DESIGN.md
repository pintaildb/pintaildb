# pintaildb: design

For people working on the crate. To use it, see [`README.md`](README.md).

The public Rust API of PintailDB, an analytical SQL database engine. A `Database` lives in memory or in a file
(local or remote); a `Connection` runs SQL on it, prepares statements, appends rows with an `Appender`, gives
results whole, a chunk at a time or as Arrow record batches, runs `Relation`s (queries built a step at a time),
and registers the functions, casts, copy functions and types a program brings. It is a thin layer over
`pintaildb-database`, and re-exports what its users need from `pintaildb-common` and `pintaildb-core` (`Value`,
`LogicalType`, `DataChunk`, `Error`, the user-function traits) and the `arrow` crate, so they depend on this crate
alone. The C API (`pintaildb-capi`), the shell (`pintaildb-cli`), the notebook, the server and the Python package are
built on it.

## How it fits together

```
Database  ── connect() ──►  Connection  ── query(sql) ─────────────────►  QueryResult (all rows)
(Arc<DatabaseInstance>)     (ClientContext)  ├─ prepare(sql) ─► PreparedStatement ── execute(&p, values)
                                             ├─ stream / query_stream / execute_stream ─► chunks
                                             ├─ query_arrow / query_arrow_stream ─► RecordBatches
                                             └─ appender(table) ─► Appender ── flush ─► rows inserted
Relation (SQL text) ── execute(&mut Connection) ──► QueryResult
```

## Design

**`Database` and `Connection` are handles on the client layer.** A `Database` holds an `Arc` of a
`pintaildb-database` `DatabaseInstance` plus the path and read-only flag it was opened with; a `Connection` owns one
`ClientContext`. The methods that run something take `&mut self`, so a connection runs one statement at a time;
work in parallel uses more connections to the same `Database`. `Database::downgrade` gives a `WeakDatabase` for
holders (a cache, a callback) that must not keep a database open, and `same_database` tells whether two handles
are one instance. Startup settings and log storages are set on the database; replacement scans can be added to
the database, for every connection, or to one connection.

**A result is materialized unless you ask for a stream.** `query` runs one or more `;`-separated statements and
returns the last one's `QueryResult`, with every row (kept in memory or, past `memory_limit`, in a temporary
file). `stream` is an iterator over the chunks of such a result, whose rows are already all there.
`query_stream`, `execute_stream` and their Arrow forms give a callback the columns and then the rows a chunk at a
time while a SELECT runs; the query waits when the callback is `STREAM_BUFFER_CHUNKS` chunks behind, and an error
the callback returns stops it.

**Arrow conversion works on whole vectors.** `chunk_batch` turns a chunk into a `RecordBatch` column by column,
copying numbers, dates and times, decimals, intervals, strings, blobs and the nested types built of them from the
typed vectors. A type Arrow has no equivalent of goes as text, through a cast of the whole column to VARCHAR; only
what that cast refuses goes through single values. The mapping (`arrow_type`) is fixed: HUGEINT as
DECIMAL(38, 0), ENUM as a dictionary, ARRAY as a fixed-size list, UNION as a sparse union, UUID as text. The other
way, `arrow_chunks` reads a record batch into chunks of 2048 rows, each column copied into a typed vector of the
type `arrow_logical_type` picks: a timestamp with a time zone as TIMESTAMP WITH TIME ZONE, a dictionary as its
values, a run-end encoded array as its values, decimals of up to 38 digits as DECIMAL. A type it cannot read is an
error, not a silent conversion.

**A prepared statement is a cheap, shareable handle.** `PreparedStatement` wraps an `Arc` of the client's prepared
data and is `Clone`. Parameters are `?` or `$1` (named `1`, `2`, ...) or named ones, run with `execute` or
`execute_named`. Preparing reports the parameter types it could infer and the result columns; each execution
binds the statement again, so it sees tables created or altered since it was prepared.

**A `Relation` is just SQL text.** Each step (`filter`, `project`, `aggregate`, `order`, `limit`, `distinct`,
joins, set operations) wraps the previous query as a subquery and returns a new `Relation`. It belongs to no
connection: it is checked only when it runs, on the connection passed to `execute`, `insert_into`, `create_table`,
`create_view` or `explain`.

**The appender collects rows and inserts them in batches.** `Appender::append` casts each value to its column's
type as it comes; complete rows are kept until `flush`, which builds chunks of 2048 rows and inserts them through
the connection as one INSERT would. It flushes by itself every 204,800 rows and when it is dropped (where an error
has nowhere to go, so call `close` to see it).

**Functions a program brings are traits the engine calls on whole chunks.** `pintaildb::udf` re-exports the traits
of the engine's function registry: scalar, aggregate and table functions, casts and copy functions. A
`Connection::register_*` call puts them in the database's registry, so every connection to the database can call
them.

## Where to add things

| To add | Start in |
|---|---|
| a `Database` or `Connection` method | `src/lib.rs`, forwarding to a `ClientContext` or `DatabaseInstance` method of `pintaildb-database` |
| an Arrow type mapping | `arrow_type` and `typed_array` / `nested_array` in `src/arrow_export.rs`; `arrow_logical_type` and `column_vector` in `src/arrow_import.rs` |
| a `Relation` step | `src/relation.rs` |
| a `Frame` step | a `Node` variant and `Frame` method in `src/frame/mod.rs`, and its case in `Lowering::query` |
| an `Expr` method | `src/frame/expr.rs` |
| a re-export for users | the `pub use` lines and the `settings`, `udf`, `logging` and `profiling` modules at the top of `src/lib.rs` |

## Files

Every source file.

| File | What it does |
|---|---|
| `src/lib.rs` | `Database` (`open_in_memory`, `open`, `open_remote`, `connect`), `Connection` (`query`, `prepare`, `execute`, `stream`, `query_arrow`, `appender`, function and type registration), `Appender`, `PreparedStatement`, `ChunkedResult`, `WeakDatabase`, and the re-exports of the public types. |
| `src/relation.rs` | `Relation`: a query built step by step (`table`, `from_sql`, `values`, then `filter`, `project`, `aggregate`, `order`, `limit`, `distinct`, joins) that runs on a connection. |
| `src/frame/mod.rs` | `Frame`: a query written as a method chain (`table`, `scan_parquet`, `sql`, then `filter`, `select`, `with_columns`, `drop`, `rename`, `group_by().agg()`, `sort`, `slice`, `unique`, `join`, `concat`, `join_asof`, `pivot`, `unpivot`, `explode`, `fill_null`, `tail`, `sample`, `cache`, ...), turned into a parsed statement (`Lowering`) and run with `Connection::query_statement` (`collect`, `to_arrow`, `schema`, `explain`, `to_sql`). |
| `src/frame/expr.rs` | `Expr`: typed expressions (`col`, `lit`, operators, `when/then/otherwise`, casts, aggregates, windows with `over`, ranks, `shift`, cumulative functions, `call` for any function), named as Polars names them. |
| `src/frame/namespaces.rs` | `Expr::str()`, `dt()` and `list()`: string, date and list functions grouped as Polars groups them. |
| `src/frame/selectors.rs` | Selectors (`numeric()`, `by_name(...)`, `matches(...)`, ...): columns picked by name or type while lowering, each expression built on one repeated for every column it picks. |
| `src/arrow_export.rs` | Results as Arrow: `arrow_type`, `arrow_schema`, `arrow_array`, `record_batches` and `chunk_batch` convert result types and rows to Arrow `Schema`s and `RecordBatch`es. |
| `src/arrow_import.rs` | Arrow as data chunks: `arrow_logical_type`, `arrow_into_vector` and `arrow_chunks` read Arrow record batches (for example a Flight SQL bulk ingest) into typed vectors. |

The integration tests are in `tests/` (with the database files and expected results they use in
`tests/fixtures/`), runnable examples in `examples/` and the benchmarks in `benches/kernels.rs`.

## Example

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let db = Database::open_in_memory()?;
    let mut con = db.connect()?;
    con.query(
        "CREATE TABLE t (i INTEGER, s VARCHAR);
         INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    )?;

    let result = con.query("SELECT i, s FROM t ORDER BY i")?;
    assert_eq!(result.names, ["i", "s"]);

    let prepared = con.prepare("SELECT s FROM t WHERE i = $1")?;
    let result = con.execute(&prepared, &[Value::integer(2)])?;
    assert_eq!(result.value(0, 0), Value::varchar("b"));
    Ok(())
}
```
