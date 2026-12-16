# pintaildb for Python: design draft

Status, 2026-12-06: phases 1 to 6 (§7) are built, as phases 282, 283, 288, 290, 293 and 299 of the work, and results
stream while their query runs since phase 313 (§6, Results out):
`crates/pintaildb-python`, with its tests in `crates/pintaildb-python/tests`. §8 item 1 is decided
(`pyo3-arrow`). Two parts of phase 2 are simpler than §6 describes; §6 says which. Phase 3 has
`con.append` (the C++ baseline's API) in place of an appender object; §6 says why. Phase 4 has no progress
callback: the engine doesn't track query progress yet (§6, The GIL). Phase 5 has the wheel workflow
(`.github/workflows/python.yml`), checked stubs and the user guide (`docs/PYTHON.md`). It has not yet
published to PyPI. That waits for a `v*` tag, and for PyPI's trusted publisher to be set up for the project (§8 item 2).
Phase 6 (§6, Dataframes in) was measured on 1.6 GB tables rather than 10 GB, which the 16 GB machine it was built on
can't hold twice anyway: there a scan used to add a second 1.6 GB, and now adds nothing measurable.

## 1. Goal

Let Python developers use PintailDB in-process, the way they use the C++ baseline or SQLite: `pip install`,
`import pintaildb`, run SQL against files and dataframes, and get results back as pandas, Polars or
pyarrow without copying.

Out of scope: the remote case. A Python client of `pintaildb-server` uses Arrow Flight SQL
(`adbc_driver_flightsql`) and needs no code from this package (`PINTAILDB_SERVER_DESIGN.md` §4).

## 2. Requirements

**Must have**
- Wheels on PyPI for macOS (arm64, x86_64), Linux (manylinux x86_64, aarch64) and Windows x86_64.
  No Rust toolchain needed to install.
- A DB-API 2.0 (PEP 249) connection and cursor: `execute`, parameters, `fetchone`/`fetchmany`/`fetchall`,
  `description`, transactions.
- Results to pyarrow, pandas and Polars without per-cell Python objects.
- Query pandas, Polars and pyarrow objects by their Python variable name.
- Ctrl-C stops a running query. Other Python threads keep running while a query runs.

**Should have**
- A lazy `Relation` API (`filter`, `project`, `aggregate`, `order`, `limit`, `join`, ...).
- Streaming results larger than memory, a record batch at a time.
- Python scalar UDFs, called once per vector on Arrow arrays.
- An appender for bulk inserts from Python.

**Not in this version**
- Being a drop-in replacement for the `pintaildb` module. The API follows its shape where it can
  (§5), but the module is `pintaildb` and nothing pretends to be the C++ baseline.
- Python table functions, filesystem hooks, extensions written in Python.

## 3. Why not the existing `pintaildb` package on `libpintaildb_capi`

`pintaildb-capi` implements `pintaildb.h` (C API v1), but the `pintaildb` Python package is built on
The C++ baseline's C++ API (`PintailDB`, `Connection`, `Relation` classes, pybind11), not on `pintaildb.h`.
It can't load our library. A native binding over the Rust API is less work than a C++ shim.

## 4. Where it sits in the crate graph

```
common → parser → core (catalog … execution) → main → pintaildb → python
                                                              ↘ cli, capi, server
```

- New crate **`crates/pintaildb-python`**, `crate-type = ["cdylib"]`, built with **maturin**.
  The Python distribution is `pintaildb`; the import name is `pintaildb`.
- It depends on `pintaildb` (the public `Database` / `Connection` / `Relation` API) and never on
  `pintaildb-core` internals, like `pintaildb-server`. Missing API goes into `pintaildb` first. The
  planned crate split (`CLAUDE.md` §1) then doesn't touch this crate.
- `pyo3` (with the `abi3-py39` feature, so one wheel per platform covers every CPython ≥ 3.9)
  is allowed only in this crate. Arrow interchange uses `arrow::ffi_stream` (the `ffi` feature
  `pintaildb-capi` already turns on) or the `pyo3-arrow` crate (§8).
- Layout: Rust in `crates/pintaildb-python/src`, a thin pure-Python layer in
  `crates/pintaildb-python/python/pintaildb/` (`__init__.py`, type stubs `__init__.pyi`, `py.typed`,
  the pandas/Polars helpers), and `pyproject.toml` beside `Cargo.toml`.

## 5. Python API

```python
import pintaildb

con = pintaildb.connect("analytics.db")          # in-memory: pintaildb.connect()
con = pintaildb.connect("analytics.db", read_only=True, config={"threads": 4})

# DB-API 2.0
con.execute("CREATE TABLE t AS SELECT * FROM read_parquet('events/*.parquet')")
con.execute("SELECT count(*) FROM t WHERE kind = ?", ["click"]).fetchone()
con.execute("SELECT * FROM t WHERE id = $id", {"id": 7}).fetchall()
cur = con.cursor()                              # a second connection to the same database

# Relation API: lazy until fetched
rel = con.sql("SELECT user_id, sum(amount) AS total FROM t GROUP BY ALL")
rel.filter("total > 100").order("total DESC").limit(10).show()
rel.create("top_users")                         # CREATE TABLE AS
rel.explain()

# Results
rel.fetchall()                                  # list of tuples
rel.arrow()                                     # pyarrow.Table
rel.df()                                        # pandas.DataFrame
rel.pl()                                        # polars.DataFrame
reader = con.execute("SELECT * FROM t").fetch_record_batch(100_000)   # pyarrow.RecordBatchReader

# Dataframes in scope are tables
import polars as pl
orders = pl.read_csv("orders.csv")
con.sql("SELECT * FROM orders JOIN t USING (user_id)").pl()
con.register("orders_view", orders)             # explicit name, outlives the local variable

# UDFs, vectorized
import pyarrow.compute as pc
con.create_function("first3", lambda s: pc.utf8_slice_codeunits(s, 0, 3), [str], str)

# Bulk insert: a dataframe (columns in order, or by_name=True) or a list of row tuples
con.append("t", frame)
con.append("t", [(1, "a"), (2, "b")])
```

Every result object also implements the Arrow PyCapsule interface (`__arrow_c_stream__`), so any
library that accepts Arrow streams (Polars, pyarrow, the C++ baseline, DataFusion, ...) reads it directly.

### Type mapping (`fetchone` / `fetchall`)

| Pintail | Python |
|---|---|
| BOOLEAN | `bool` |
| TINYINT … BIGINT, HUGEINT, UBIGINT, UHUGEINT | `int` |
| FLOAT, DOUBLE | `float` |
| DECIMAL | `decimal.Decimal` |
| VARCHAR | `str` |
| BLOB, BIT | `bytes` |
| DATE, TIME, TIMESTAMP (all precisions), TIMESTAMP WITH TIME ZONE | `datetime.date` / `time` / `datetime` (aware for TZ) |
| INTERVAL | `datetime.timedelta` (months as 30 days, as the C++ baseline's Python package does) |
| UUID | `uuid.UUID` |
| LIST, ARRAY | `list` |
| STRUCT | `dict` |
| MAP | `dict` |
| UNION | the value of its active member |
| ENUM | `str` |
| NULL | `None` |

The Arrow path uses the Arrow types `arrow_export.rs` already gives (`arrow_type`).

## 6. How it works inside

**Connections.** `pintaildb.connect` opens a `pintaildb::Database` and one `Connection`. The Python
object holds `Arc` handles, and is `Send` but used under a `Mutex` so two Python threads on one
connection take turns (as in the C++ baseline). `con.cursor()` makes another `Connection` on the same database.

**The GIL.** Every engine call (`PyConnection::engine`) runs on a thread of its own, scoped to the
call, while the calling thread waits without the GIL, so other Python threads run meanwhile. Every
50 ms the waiting thread takes the GIL and runs `PyErr_CheckSignals`. When a signal handler raises
(Ctrl-C's `KeyboardInterrupt`), it sets the connection's `InterruptHandle`, waits for the query to
stop, clears the handle and raises the `KeyboardInterrupt`. `con.interrupt()` sets the handle from
another thread; the query then fails with `InterruptException`. The engine looks at the handle
between chunks of its pipelines and in its scans, so a scan, filter or aggregate stops within
about 40 ms of the signal (measured in phase 290). An operator that produces many chunks from one
input chunk (a cross product) doesn't look until it is done with that chunk, so it can take much
longer to stop: an engine limit, not the binding's. The engine doesn't track progress (the
`enable_progress_bar` settings are accepted and do nothing), so there is no progress callback or
`query_progress()` yet.

**Results out.** `execute` returns once the query has its first rows, as C++'s `StreamQueryResult`
does (built in phase 313; up to phase 283's version the result was gathered in full by `execute`):
- The query runs on a thread of its own (`stream.rs`), through `Connection::query_stream` /
  `execute_stream`, which hold the connection while the result is open. Each chunk becomes a
  `RecordBatch` and goes through a channel of 4 batches, so a reader that falls behind holds the
  query back. Fetches wait on the channel with the GIL released, and check for Ctrl-C every 50 ms.
- `execute` waits for the columns and the first batch (or the end, or an error), so a short
  query's error is raised by `execute`, and a later one by the fetch that reaches it.
- The connection runs one statement at a time. A new `execute` closes the channel: the query's next
  send fails with `pintaildb::reader_stopped()`, which ends it without failing its transaction (C++
  closes a pending result the same way; an interrupt would fail the transaction). Any other use of
  the connection (a relation, `begin`, `commit`, `register`, ...) first reads the open result in,
  so it stays fetchable.
- `fetch_record_batch()` gives a reader of the batches still to come. It never takes the GIL: pyarrow
  reads it with the GIL released, and a query with a Python function needs the GIL meanwhile.
  `arrow()`, `df()`, `pl()` and `__arrow_c_stream__` read the whole result first, because Polars
  reads an Arrow stream on a thread of its own while its caller holds the GIL. The batches are
  exported through the Arrow C stream interface (`FFI_ArrowArrayStream`) without copying.
- `$name` parameters go through `run_many`, which isn't streamed; their results are built in full.
- Measured on 50M rows × 3 BIGINT (debug build): `fetch_record_batch` read to the end used +0.99 GB
  built in full and +0.10 GB streamed (6.3 s and 8.7 s: the channel limits how far ahead the
  workers run); `fetchmany` read to the end used +0.34 GB built in full and +0.04 GB streamed.
- `df()` is `arrow().to_pandas()`, `pl()` is `polars.from_arrow(...)`, done in the Python layer.
- `fetchone` / `fetchall` convert from Arrow arrays in Rust, a column at a time, to Python objects.
  No per-row `Value` (`CLAUDE.md` §2): this path is cold, but it is the one people benchmark.

**Dataframes in.** Each connection gets a replacement scan (`Connection::add_replacement_scan`). Before
a statement runs, the connection keeps the Python frame that called it (`sys._getframe(0)`; a call
into Rust pushes no frame). For a table name the catalog doesn't have, the scan looks first at the
names `con.register` gave (in any case), then at the frame's locals, then its globals. The binder
runs on the thread that released the GIL, so the scan takes the GIL back to look. It reads anything
with `__arrow_c_stream__` or `__arrow_c_array__` (pyarrow tables, batches and readers, Polars and
pandas ≥ 2.2 frames), an older pandas frame through `pyarrow.Table.from_pandas`, and a Polars
LazyFrame after `collect()`, and turns its batches into chunks with `arrow_chunks`. Other objects
of that name are ignored, so the query fails as it would without them.

A `pintaildb.Relation` of that name is not read through its Arrow stream: that would run it on its connection, which
may be the one binding, and so wait for itself (it hung until phase 369). As the C++ baseline's `PythonRelationRef`
does, the scan gives `Replacement::Query { sql, scope }`: the relation's SQL, which the binder binds as a subquery of
the name. `scope` is a replacement scan of the objects the relation read when it was made; the binder tries it first,
for the names inside that subquery only (child binders inherit it, `Binder::replacement_scope`), so a name reused for
a relation over the old one keeps its meaning. A relation of another database or of a closed connection is refused
with the baseline's message. Queries nested this way stop at 32 levels with an error, before the stack does.

Up to phase 6 the scan gave `Replacement::Rows`: every row converted to chunks while the query bound, so a
dataframe was in memory twice. Since phase 6 (phase 299 of the work) it gives `Replacement::TableFunction`, a call
of the table function `__pintaildb_python_scan` (`src/scan.rs`) with a number that stands for the object in a
registry; the connection takes its numbers out when the statement ends, and the bound scan keeps the object. The
function's bind reads only the schema: `__arrow_c_stream__` opened for it (and kept, for the first scan, as a
RecordBatchReader can be read only once), `pyarrow.Schema.from_pandas`, a LazyFrame's `head(0)`, a dataset's
`schema`. Its scan opens the stream when the query runs and converts 2048 rows at a time, so a dataframe is never
held twice. It has projection pushdown, which the engine now honours for table functions (it accepted the flag
before and ignored it): `RemoveUnusedColumns` keeps the columns read in the scan's `projection`, `init` gets them,
and the scan outputs NULL constants for the rest, so the plan's columns keep their numbers. With them a pandas
frame converts only those columns, 122,880 rows at a time (`python/pintaildb/_scan.py`); a LazyFrame computes only
those; a pyarrow dataset reads only those from its files; any other object gives all its columns and the scan picks
out those read. A frame or table also gives its row count, which the join order now takes from a table function
(`TableFunction::cardinality`), as it took the count of the chunks before.

**UDFs.** `create_function(name, function, parameters, return_type, *, type, null_handling,
exception_handling, side_effects)` (PintailDB's signature) registers a `udf::ScalarUdfSet`. Types are SQL
type strings or Python types (`int`, `str`, `list[int]`, ...), or come from the function's
annotations; the engine reads the strings (`SELECT NULL::type`). The executor turns the argument
chunk into Arrow (`chunk_batch`) and takes the GIL. A `native` function is called per row with
Python values (rows with a NULL argument are NULL without a call, unless
`null_handling="special"`); its results go to an Arrow array through `pyarrow.array`. An `arrow`
function is called once per chunk with a `pyarrow.Array` per argument and returns an array. The
Arrow result is written into the result vector by `pintaildb::arrow_into_vector` (added for this),
which casts as SQL casts when the Arrow type reads as another SQL type. So UDFs need pyarrow. A
Python exception fails the query (`InvalidInputException`, naming the exception), or makes the
row NULL with `exception_handling="return_null"`. `side_effects=True` makes the function
volatile. The GIL makes Python UDFs effectively single-threaded. The engine has no way to remove a
function, so there is no `remove_function`; registering the same name and arguments again
replaces it.

**Errors.** Each `ErrorKind` maps to a Python exception class, under the PEP 249 hierarchy
(`pintaildb.Error` → `DatabaseError` → `CatalogException`, `BinderException`, `ParserException`,
`ConstraintException`, `ConversionException`, `InterruptException`, ...). Messages are the engine's,
with `with_error_location`.

**Relations.** `pintaildb.Relation` wraps `pintaildb::Relation` (SQL text) and its connection. It is bound
when it is made (`prepare`), so a bad column fails then, and its column names and types are known
without running it. Python objects the binding found in the caller's variables are kept with the
relation and put in reach of the replacement scan whenever it runs, so a relation over a local
dataframe still runs after that function returns. A relation runs on its connection but keeps its
own result: `fetchone` / `fetchmany` read a pending result (run when there is none, dropped when
used up); the other outputs run it again. A join keeps its FROM clause, so the filters, projection,
aggregate or order right after it can name either side's columns by alias (`a.id`). `con.sql` runs
statements that return no rows at once and gives `None`, as the C++ baseline does.

**Bulk inserts.** `con.append(table, data, by_name=False)` (the C++ baseline's name) takes a dataframe, sent as
Arrow chunks through `Connection::append_query` (`INSERT INTO t [BY NAME] SELECT * FROM
appended_data`, so the columns are cast as an INSERT casts them), or a list of row tuples, which go
through `pintaildb::Appender`. An appender object would hold the connection's lock between calls from
Python, so there is none. `executemany` prepares its statement once and runs every row under one
lock.

## 7. Phases

| Phase | Content | Done when |
|---|---|---|
| 1 | Crate, maturin, `pyproject.toml`, `connect`, `execute` with parameters, `fetch*`, `description`, DB-API cursor, errors, type mapping | `pip install -e` works; a PEP 249 compliance test and the type round-trip tests pass |
| 2 | Arrow out (`arrow`, `fetch_record_batch`, `__arrow_c_stream__`, `df`, `pl`); dataframes in by name and `register` | TPC-H SF1 Q1 result into Polars without per-row Python objects; a Polars frame joined in SQL |
| 3 | `Relation` API over `pintaildb::Relation`, prepared statements, appender, `read_csv` / `read_parquet` helpers | relation tests adapted from `cpp-baseline/tools/pythonpkg/tests/fast/relational_api` pass |
| 4 | Python scalar UDFs, interrupt, progress callback | Ctrl-C stops a long query within 100 ms; UDF tests pass |
| 5 | Wheels in CI (`maturin-action`, abi3), type stubs, docs page, PyPI release | `pip install pintaildb` on a clean machine of each platform |
| 6 | `arrow_scan` streaming table function for dataframes, with projection pushdown | scanning a 10 GB Arrow dataset doesn't hold it twice in memory |

Each phase is its own branch, with the next free phase number.

## 8. Open decisions

1. **`unsafe`. Decided 2026-12-06: a, `pyo3-arrow` 0.21 (arrow 60, pyo3 0.30).** `CLAUDE.md` §3 allows new `unsafe` only in `pintaildb-common`,
   storage and `pintaildb-capi`. PyO3 code itself needs almost none, but exporting an Arrow C stream
   inside a PyCapsule and importing one from Python does. Options:
   - a. Use the `pyo3-arrow` crate, which wraps that `unsafe`; the binding stays safe Rust.
     Costs a dependency that must track our `arrow` version (60).
   - b. Add `pintaildb-python` to the allowed list for the FFI boundary only, worded like the
     `pintaildb-capi` entry of 2026-11-26.

   Recommended: a, with b as the fallback if `pyo3-arrow` lags our `arrow` version.
2. **Name on PyPI.** `pintaildb` (import `pintaildb`). Checked 2026-12-09: `pintaildb` is free. The import name
   was `pintail` until 2026-12-10; an unrelated PyPI package (`pintail`, a documentation site builder) has that
   module, so the two couldn't be installed together. To publish:
   - On pypi.org, add a pending trusted publisher for `pintaildb`: repository `pintaildb/PintailDB`, workflow
     `python.yml`, environment `pypi`.
   - Make the `pypi` environment in the GitHub repository's settings, with required reviewers if a person
     should approve each upload.
   - A `v*` tag then builds, tests and uploads the wheels and the sdist.

   Without the trusted publisher, `tools/publish_python.sh` uploads the files of the latest successful run of the
   workflow on main with an API token: `--dry-run` only checks them, `--test` uploads to TestPyPI.
3. **Lowest Python version.** 3.9 (abi3-py39) matches what pandas and Polars still support; 3.10
   drops one wheel tag and nothing else.
4. **Free-threaded CPython (3.13t).** Not in the first release; abi3 wheels don't cover it. Revisit
   once PyO3's support is stable.

## 9. Testing

- `pytest` suite in `crates/pintaildb-python/tests`, run in CI against the built wheel on each platform.
- The C++ baseline's own Python tests (`tests/fast` of its Python package, kept in a repository of their own), run
  unchanged against `pintaildb` as a parity check, by a runner of phase 360 that is no longer in the repository
  (phase 505). The first run (2026-12-08) passed 1,961 of
  7,266 tests; after phases 369 (a relation named in its own connection's query) and 383 (ICU loaded, so `TimeZone`;
  `to_arrow_table` / `to_arrow_reader`), 4,009 of 8,179; after phase 394 (the module-level default connection), 4,112
  of 8,329; after phase 400 (file writers on relations), 4,336 of 8,325; after phase 415 (`sql(params=...)`), 4,424. The
  biggest gaps left are Python objects the scan can't read, more relation and connection methods, the
  `duckdb_tables()` names, and the expression API.
- `cargo clippy --workspace --all-targets -- -D warnings` covers the Rust side; `ruff` and `mypy`
  (against the stubs) cover the Python layer.
