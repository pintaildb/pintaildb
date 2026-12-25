# pintaildb-python: design

For people working on the crate. To use it, see [`README.md`](README.md).

PintailDB is a fast analytical SQL database written in Rust. This package runs it inside Python, with no server to
start, through a DB API 2.0 (PEP 249) connection, with results as Python values or as Arrow for pyarrow, pandas and
Polars, dataframes read as tables by name, relations built a step at a time, and Python functions callable from
SQL. The native part is written in Rust over the `pintaildb` crate with PyO3 and `pyo3-arrow`, and built with
maturin.

```bash
pip install pintaildb
```

```python
import pintaildb

con = pintaildb.connect("analytics.db")          # pintaildb.connect() for a database in memory
con.execute("CREATE TABLE t AS SELECT * FROM range(10) t(i)")
con.execute("SELECT sum(i) FROM t WHERE i > ?", [4]).fetchone()   # (35,)

# results as pyarrow, pandas or Polars, through Arrow
con.execute("SELECT * FROM t").arrow()      # also .df(), .pl(), .fetch_record_batch(n)

# relations: queries built a step at a time, run when their rows are asked for
rel = con.table("t").filter("i > 2").aggregate("i % 2 AS odd, count(*) AS n", "i % 2")
rel.show()
```

The full guide is [the Python page of the manual](https://pintaildb.github.io/pintaildb/interfaces/python.html).

## How it works

```
Python                         native module pintaildb._pintaildb (Rust, PyO3)          pintaildb
───────────────────────        ─────────────────────────────────────────────        ─────────────────────────
pintaildb.connect(path)    ──►   connect: Database + Connection, LOAD icu      ──►    Database, Connection
con.execute(sql, params) ──►   params.rs: Python values ─► Value                    query_stream /
                               stream.rs: query on its own thread, GIL let go ──►   execute_stream
                               chunks ─► RecordBatches (chunk_batch)          ◄──   DataChunks
con.fetchall()           ◄──   convert.rs: Arrow columns ─► Python objects
con.arrow() / .df() / .pl()◄── pyo3-arrow: batches as a pyarrow Table / stream
SELECT * FROM my_df      ──►   scan.rs: replacement scan ─► table function reading my_df as Arrow
```

The Python layer in `python/pintaildb/` is small: it defines the exceptions, the default connection and the
module-level functions, and re-exports `Connection`, `Relation` and `connect` from the native module.

## Design

**The connection is its own cursor.** `pintaildb.Connection` has `execute`, `executemany`, the `fetch*` methods,
`description` and `rowcount`, as PEP 249 gives a cursor, and keeps the result of its last statement until the
next one. `cursor()` opens a new connection to the same database, which runs independently. Parameters are a
sequence (`?`, `$1`) or a dict (`$name`); names ignore case. `begin`, `commit` and `rollback` run the SQL
statements, and `commit` or `rollback` without a transaction does nothing. The module-level functions
(`pintaildb.execute`, `pintaildb.sql`, ...) run on a default connection to a database in memory, opened when first
needed, or on the one passed as `connection=`.

**Results stream while the query runs, and Python is never blocked on the engine.** `execute` starts the
statement on a thread of its own and returns once the columns and first rows are there; the rest arrives as
record batches through a channel that holds a few batches, so a reader that falls behind holds the query back and
a result larger than memory can be read through with `fetchmany`, iteration or `fetch_record_batch`. While Rust
waits it lets go of the GIL and checks for Ctrl-C every 50 ms; a signal interrupts the query and raises
`KeyboardInterrupt`. A new `execute` stops a result that is still streaming; other calls that need the
connection (binding a relation, `append`, ...) first read in what is left of it, so it can still be fetched.
`abort()` drops it.

**Everything crosses the boundary as Arrow.** Results come from the engine as record batches built from its typed
vectors. `arrow()` gives a `pyarrow.Table`, `fetch_record_batch()` a `pyarrow.RecordBatchReader`, `df()` the
pandas frame pyarrow makes of that table, and `pl()` a Polars frame read from the Arrow stream without pyarrow;
the connection and relations also implement `__arrow_c_stream__`, so any library that reads Arrow streams can
read them directly. `fetchone` and `fetchall` turn the Arrow columns into Python objects (`int`, `Decimal`,
`datetime`, `UUID`, ...) column by column, choosing by the SQL type, since some SQL types share an Arrow type.
There is no NumPy-specific path: NumPy data comes in and goes out through pandas or pyarrow.

**Dataframes are read by name, a chunk at a time, while the query runs.** Each connection has a replacement
scan: a table name the catalog does not know is looked up in the objects given to `register`, then in the
variables of the Python code that called into the connection. A pandas frame, a Polars frame or LazyFrame, a
pyarrow table or dataset, or anything with an Arrow PyCapsule method becomes a call of a table function that opens
an Arrow stream of the object when the query runs and converts 2048 rows at a time. Only the columns the query
reads are asked for, so a pandas frame converts only those and a LazyFrame computes only those. A `Relation`
named in SQL is bound as its query.

**A relation is SQL text that is checked when it is made.** `pintaildb.Relation` wraps a `pintaildb::Relation` (SQL
text) together with its connection, the Python objects it read and the parameter values it was given. Each step
(`filter`, `project`, `aggregate`, `join`, `order`, `limit`, ...) builds a new relation and binds it at once, so a
mistake raises where it is made and the column names and types are known; the rows are computed only when they
are asked for (`fetch*`, `arrow`, `df`, `show`, `write_csv`, `write_parquet`, ...).

**Python functions run on whole chunks.** `create_function` registers a Python function as a SQL scalar
function. The engine calls it a chunk at a time and the chunk goes to Python as Arrow: a `native` function is
called once per row with Python values, an `arrow` function once per chunk with `pyarrow` arrays. Results come
back as Arrow and are copied into the result vector.

**The notebook is served from the same process.** `Connection.notebook` starts `pintaildb_notebook::server::Server` on
the connection's `Database`, on threads of its own, so cells and Python work on the same tables without a file lock
between them. It goes on until `stop()`, which is also registered with `atexit` so the database file is closed
properly. The web app is in the wheel only when `pintaildb-notebook/web/dist` was built before it.

**Engine errors keep their kind.** `pintaildb.exceptions` has the PEP 249 classes and one class per kind of engine
error (`CatalogException`, `BinderException`, `ConstraintException`, `ConversionException`, ...), each derived
from the PEP 249 class it belongs under, so `except pintaildb.ProgrammingError` catches a binder error.

## Where to add things

| To add | Start in |
|---|---|
| a `Connection` method | the `#[pymethods]` block in `src/lib.rs`, and its stub in `python/pintaildb/_pintaildb.pyi` |
| a module-level function | `python/pintaildb/_default.py`, exported from `python/pintaildb/__init__.py` |
| a `Relation` method | `src/relation.rs`, and its stub |
| a `Frame` or `Expr` method | `src/frame.rs` (over `pintaildb::frame` in the Rust crate), and its stub |
| a Python type as a parameter | `to_value` in `src/params.rs` |
| a SQL type as a Python value | `column` in `src/convert.rs` |
| an exception | `python/pintaildb/exceptions.py`, mapped from the engine's error kind in `src/error.rs` |

## Files

Every source file, by part.

### Python package (`python/pintaildb/`)

| File | What it does |
|---|---|
| `python/pintaildb/__init__.py` | The `pintaildb` module: re-exports `Connection` and `Relation` from the native module, `connect` and the module-level functions from `_default`, and the exceptions. |
| `python/pintaildb/frames.py` | `pintaildb.frames`: the frame API's names (`col`, `lit`, `when`, `len`, `all`, `exclude`, `call`, `sql_expr`, `concat`, `Frame`, `Expr`) from the native module. |
| `python/pintaildb/selectors.py` | `pintaildb.selectors`: `numeric()`, `string()`, `by_name(...)`, ... as `Selector`s, made by the native `_selector`. |
| `python/pintaildb/_default.py` | The default connection (an in-memory database opened when first needed): `connect`, `default_connection`, `set_default_connection`, `notebook`, and module-level `execute`, `fetchone`, `fetchall`, ... that run on it or on `connection=`. |
| `python/pintaildb/__main__.py` | `python -m pintaildb notebook`: the shell's `notebook` command, run with the package. |
| `python/pintaildb/exceptions.py` | The exceptions: the PEP 249 classes (`Error`, `DatabaseError`, `ProgrammingError`, ...) and the engine's own errors, which derive from them. |
| `python/pintaildb/_scan.py` | `pandas_schema` and `pandas_reader`: a pandas frame's schema and an Arrow stream of some of its columns, a batch at a time, for the scan in `src/scan.rs`. |
| `python/pintaildb/_pintaildb.pyi` | Type stubs of the native module (`Connection`, `Relation`, `Notebook`, `connect`). |
| `python/pintaildb/py.typed` | Marks the package as typed (PEP 561). |

### Native module (`src/`)

| File | What it does |
|---|---|
| `src/lib.rs` | The `pintaildb._pintaildb` module: `PyConnection` (`Connection`), the DB-API connection that is its own cursor, with `execute`, the `fetch*` methods, Arrow results, `register`, `append`, `create_function` and `interrupt`. |
| `src/relation.rs` | `PyRelation` (`Relation`): a query built a step at a time (`filter`, `aggregate`, `join`, ...), bound when made and run when its rows are asked for. |
| `src/frame.rs` | `PyFrame` (`Frame`), `PyExpr` (`Expr`), `PyGroupBy`, `PyWhen` / `PyThen`, the `str` / `dt` / `list` namespaces, `PySelector` and the functions `col`, `lit`, `when`, `concat`, ...: the Rust frame API for Python. A frame turns into SQL on its connection when its rows are asked for and runs as a `PyRelation` of it. |
| `src/stream.rs` | Streamed results: `start` runs the query on a thread of its own and sends record batches through a `Channel`, so `fetchmany`, iteration and record batch readers read a result larger than memory. |
| `src/arrow_io.rs` | Arrow across the Python boundary through `pyo3-arrow`: results out to pyarrow, pandas and Polars, and Python dataframes in (`read`, `ScanState`). |
| `src/scan.rs` | Python dataframes read as a table function while the query runs: `register` adds the function, `replacement` maps an object's name to it, and only the columns the query reads are converted. |
| `src/convert.rs` | `column` and `value`: result columns, as Arrow arrays, to Python objects for `fetchone` / `fetchall`, by SQL type. |
| `src/params.rs` | `to_value`: Python parameters to SQL values for prepared statements. |
| `src/pytypes.rs` | `PyTypes`: the standard-library classes (datetime, Decimal, UUID, ...) that results and parameters use, looked up once per call; date helpers. |
| `src/udf.rs` | Python functions as SQL scalar functions (`create_function`): `PythonFunction` called per row (`native`) or per chunk with pyarrow arrays (`arrow`), results written back through Arrow. |
| `src/notebook.rs` | `PyNotebook` (`Notebook`): the notebook web app served in the background, with `url`, `stop` and `wait`; `open_notebook` for files, and `notebook_main` for `python -m pintaildb notebook`. |
| `src/writers.rs` | `Relation.write_csv` / `to_csv` and `write_parquet` / `to_parquet`: `CopyOptions` turns keyword arguments into `COPY ... TO` options. |
| `src/error.rs` | Engine errors as the exceptions of `pintaildb.exceptions` (`engine`, `programming`, `closed`, `not_supported`). |

The tests are in `tests/` and run with pytest.
