<div align="center">
  <img src="docs/site/static/favicon.svg" alt="PintailDB logo" width="96">

# PintailDB

[![CI](https://github.com/pintaildb/pintaildb/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/pintaildb/pintaildb/actions/workflows/ci.yml)
[![crates.io version](https://img.shields.io/crates/v/pintaildb.svg)](https://crates.io/crates/pintaildb)
[![Crates.io](https://img.shields.io/crates/d/pintaildb.svg)](https://crates.io/crates/pintaildb)
[![PyPI version](https://img.shields.io/pypi/v/pintaildb.svg)](https://pypi.org/project/pintaildb/)
[![PyPI Downloads](https://static.pepy.tech/personalized-badge/pintaildb?period=total&units=INTERNATIONAL_SYSTEM&left_color=BLACK&right_color=GREEN&left_text=downloads)](https://pepy.tech/projects/pintaildb)
[![Docker image version](https://img.shields.io/docker/v/pintaildb/pintaildb-server.svg?label=docker)](https://hub.docker.com/r/pintaildb/pintaildb-server)


**[Website](https://pintaildb.github.io/pintaildb/)** |
**[GitHub](https://github.com/pintaildb/pintaildb)** |
**[crates.io](https://crates.io/crates/pintaildb)** |
**[PyPI](https://pypi.org/project/pintaildb/)** |
**[Docker Hub](https://hub.docker.com/r/pintaildb/pintaildb-server)** |
**[Rust API docs](https://docs.rs/pintaildb)** |
**[Release notes](https://pintaildb.github.io/pintaildb/more/release-notes.html)**

</div>

PintailDB is an analytical SQL database engine written in Rust. It runs in your process, like SQLite, but is
built for analytics: columnar storage, vectorized execution on all cores, and queries that spill to disk when
they outgrow memory.

PintailDB is a Rust port of [DuckDB](https://github.com/duckdb/duckdb) and keeps its SQL dialect, file format
and C API. DuckDB's code is used under its MIT licence. PintailDB is an independent project, not affiliated
with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Features

- **SQL:** a large analytical dialect: joins of every kind, window functions, CTEs (recursive too),
  correlated subqueries, `PIVOT`/`UNPIVOT`, `QUALIFY`, lambdas, list, struct, map and union types, macros,
  transactions with snapshot isolation, and the usual DDL and DML with `RETURNING`.
- **Files:** read and write Parquet, CSV and JSON, query them in place (`SELECT * FROM 'data/*.parquet'`),
  and read Excel files. Remote files over HTTP(S), S3, Google Cloud Storage and Azure Blob Storage.
- **Storage:** a single-file database with a write-ahead log, checkpoints and compression (RLE, bit-packing,
  dictionaries, FSST and more), or an in-memory database.
- **Interfaces:** the `pintaildb` shell, a notebook in the browser, Rust, Python, a C API, and a server that
  speaks the Postgres wire protocol and Arrow Flight SQL.
- **Distributed queries (experimental):** the server can send large queries over Parquet, CSV and JSON files to
  worker processes, on its own machine or on others, with TLS between them. Local files go to workers only when every
  worker is on the server's machine; otherwise the files must be on S3 or a web server. Queries that read database
  tables run on the server. Two guides set up a cluster step by step: [on your machines](docs/manual/src/interfaces/cluster.md)
  and [with Docker](docs/manual/src/interfaces/cluster-docker.md). The reference is
  [Workers](https://pintaildb.github.io/pintaildb/interfaces/server/#workers) in the manual.
- **Benchmarks built in:** TPC-H and TPC-DS data generators, queries and answers
  (`CALL dbgen(sf = 1)`, `CALL dsdgen(sf = 1)`, `tpch_queries()`, ...).

## Documentation

The user manual is at [pintaildb.github.io/pintaildb](https://pintaildb.github.io/pintaildb/): installing, the shell, the notebook, Python,
Rust, C and the server, with tested examples. Its source is [`docs/manual/`](docs/manual/).

## Performance

TPC-H, all 22 queries, at scale factors 1 and 10 (1 GB and 10 GB of data): PintailDB 0.4.2 against DuckDB 2.0.1 on the
same database files, measured on 2027-01-01. Times are milliseconds on one processor thread, without the GPU
(`SET threads = 1`, `SET gpu = 'off'`), the startup of the shell taken out, on an Apple M1 Pro (8 cores, 16 GB). At
SF1 each query runs ten times in one shell, best of five shells; at SF10 each query runs once in a fresh shell, best
of three. Speed above 1 means PintailDB is faster.

| Query | SF1 PintailDB | SF1 DuckDB 2.0.1 | SF1 speed | SF10 PintailDB | SF10 DuckDB 2.0.1 | SF10 speed |
|---|--:|--:|--:|--:|--:|--:|
| Q1 | 61 | 72 | 1.18× | 718 | 831 | 1.16× |
| Q2 | 4 | 6 | 1.50× | 34 | 53 | 1.56× |
| Q3 | 21 | 33 | 1.57× | 358 | 502 | 1.40× |
| Q4 | 16 | 28 | 1.75× | 267 | 376 | 1.41× |
| Q5 | 25 | 36 | 1.44× | 408 | 513 | 1.26× |
| Q6 | 10 | 19 | 1.90× | 192 | 273 | 1.42× |
| Q7 | 23 | 37 | 1.61× | 406 | 549 | 1.35× |
| Q8 | 19 | 36 | 1.89× | 338 | 525 | 1.55× |
| Q9 | 65 | 118 | 1.82× | 950 | 1,830 | 1.93× |
| Q10 | 47 | 63 | 1.34× | 716 | 856 | 1.20× |
| Q11 | 3 | 6 | 2.00× | 46 | 68 | 1.48× |
| Q12 | 25 | 37 | 1.48× | 335 | 449 | 1.34× |
| Q13 | 77 | 173 | 2.25× | 1,076 | 2,094 | 1.95× |
| Q14 | 13 | 26 | 2.00× | 258 | 471 | 1.83× |
| Q15 | 10 | 22 | 2.20× | 217 | 338 | 1.56× |
| Q16 | 19 | 21 | 1.11× | 191 | 216 | 1.13× |
| Q17 | 14 | 35 | 2.50× | 254 | 474 | 1.87× |
| Q18 | 60 | 137 | 2.28× | 812 | 1,952 | 2.40× |
| Q19 | 13 | 29 | 2.23× | 258 | 413 | 1.60× |
| Q20 | 19 | 40 | 2.11× | 316 | 539 | 1.71× |
| Q21 | 48 | 85 | 1.77× | 635 | 1,019 | 1.60× |
| Q22 | 17 | 21 | 1.24× | 186 | 232 | 1.25× |
| **Total** | **609** | **1,080** | **1.77×** | **8,971** | **14,573** | **1.62×** |

PintailDB takes 44% less time than DuckDB 2.0.1 at SF1 (1.77× faster) and 38% less at SF10 (1.62×). It is faster on
all 22 queries at both sizes, most of all on Q18 (2.3× and 2.4×), Q17 (2.5× and 1.9×) and Q13 (2.2× and 1.9×). The
closest are Q16 (1.11× and 1.13×) and Q1 (1.18× and 1.16×). On Apple silicon, PintailDB uses the GPU by default: Q1 at
SF1 then takes 19 ms once it has run a few times. To run the queries yourself: `CALL dbgen(sf = 1)`, then
`PRAGMA tpch(1)` ... `PRAGMA tpch(22)` in the shell, with `.timer on`.

## Status

Version 0.4.2. 6,042 of the 6,291 files of the SQL test suite that run pass (**96.0%**); the numbers per
directory are in [`docs/STATUS.md`](docs/STATUS.md). What is left is in
[`docs/REMAINING_WORK.md`](docs/REMAINING_WORK.md), and what changed in [`CHANGELOG.md`](CHANGELOG.md). To help, see
[`CONTRIBUTING.md`](CONTRIBUTING.md).

## Install

The shell, on Linux and macOS:

```bash
wget -qO- https://pintaildb.github.io/pintaildb/install.sh | bash
```

or, with curl, `curl -fsSL https://pintaildb.github.io/pintaildb/install.sh | bash`. It installs `pintaildb` to `~/.local/bin`
([options, Windows and the C library](https://pintaildb.github.io/pintaildb/getting-started/install/)).

With [Homebrew](https://brew.sh), on macOS and Linux:

```bash
brew install pintaildb/tap/pintaildb
```

Or build from source with Rust 1.95 or later (`rust-toolchain.toml` selects it):

```bash
cargo build --release -p pintaildb-cli
```

The shell is then `target/release/pintaildb`. For Python:

```bash
pip install pintaildb
```

## Quick start

### Shell

```bash
target/release/pintaildb my.db "
    CREATE TABLE t AS SELECT range AS i FROM range(10);
    SELECT sum(i) FROM t"
target/release/pintaildb                  # an in-memory database, interactively
```

### Notebook

`pintaildb notebook` opens a notebook in the browser: SQL in cells, results as tables, charts and query
plans, saved to `.pnb` files ([the manual](https://pintaildb.github.io/pintaildb/interfaces/notebook.html)).

```bash
target/release/pintaildb notebook my.db
```

The Python package has it too: `python -m pintaildb notebook my.db`, or `con.notebook()` in a program.

### Python

A DB API 2.0 connection, with results as Arrow, pandas or Polars, and dataframes you can query by name
([the manual](https://pintaildb.github.io/pintaildb/interfaces/python.html)):

```python
import pintaildb

con = pintaildb.connect("my.db")
con.execute("SELECT sum(i) FROM range(10) t(i)").fetchone()
```

### Rust

Add the [`pintaildb`](https://crates.io/crates/pintaildb) crate, with Rust 1.95 or later
([the manual](https://pintaildb.github.io/pintaildb/interfaces/rust.html)):

```bash
cargo add pintaildb
```

Then run a query:

```rust
let db = pintaildb::Database::open_in_memory()?;
let mut connection = db.connect()?;
let result = connection.query("SELECT 42 AS answer")?;
assert_eq!(result.value(0, 0), pintaildb::Value::integer(42));
```

### C

Build `cargo build --release -p pintaildb-capi`, include `pintaildb.h` (in `crates/pintaildb-capi/include/`) and link
`-lpintaildb_capi`:

```c
pintaildb_database db;
pintaildb_connection con;
pintaildb_open(NULL, &db);
pintaildb_connect(db, &con);
pintaildb_result result;
if (pintaildb_query(con, "SELECT 42", &result) == PintailDBSuccess) {
    printf("%lld\n", (long long)pintaildb_value_int64(&result, 0, 0));
}
pintaildb_destroy_result(&result);
pintaildb_disconnect(&con);
pintaildb_close(&db);
```

### Server

`pintaildb-server` serves databases to many clients over the Postgres wire protocol (so `psql` and Postgres
drivers can connect) and Arrow Flight SQL. Copy
[`pintaildb-server.example.toml`](crates/pintaildb-server/pintaildb-server.example.toml), set its users and listeners,
and run:

```bash
cargo build --release -p pintaildb-server
echo 'a password' | target/release/pintaildb-server hash-password alice   # prints a [[users]] entry for the file
target/release/pintaildb-server serve --config pintaildb-server.toml
```

## Using it

Query files where they are, without loading them first:

```sql
SELECT * FROM 'data/events.parquet' LIMIT 10;
SELECT city, count(*) FROM read_csv('data/*.csv') GROUP BY city ORDER BY 2 DESC;
SELECT * FROM 's3://my-bucket/logs/2026/*.parquet' WHERE status >= 500;
```

Keep data in a database file, attach others next to it, and write results back out:

```sql
CREATE TABLE events AS SELECT * FROM 'data/events.parquet';
ATTACH 'archive.db' AS archive;
COPY (SELECT * FROM events WHERE day = DATE '2026-12-01')
TO 'day.parquet' (FORMAT parquet);
```

Credentials for remote storage are secrets (`CREATE SECRET (TYPE s3, KEY_ID '...', SECRET '...', REGION '...')`),
and settings are `SET name = value` (`SET memory_limit = '4GB'`, `SET threads = 8`); `SELECT * FROM
pintaildb_settings()` lists them all. In the shell, `.help` lists the dot commands, `.mode` changes how results
are shown, `.timer on` times each statement and `.read file.sql` runs a script.

## How it works

PintailDB is a library first. The shell, the notebook, the server and the Python and C bindings are thin
clients of the same engine, and they all run it in their own process.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/how-it-works-dark.svg">
  <img src="docs/images/how-it-works-light.svg" width="960" alt="How PintailDB works: SQL goes from the shell, notebook, server, Python, Rust or C to a connection; the engine parses, binds and optimizes it and runs it on every core, and the result goes back. Below the engine are the write-ahead log, memory with the database file and temporary files, other files such as Parquet, and extensions.">
</picture>

In the code, connections are `pintaildb-database`, parsing is `pintaildb-parser`, and the rest of the engine is
`pintaildb-core`. [How it works](docs/manual/src/introduction/how-it-works.md) in the manual says more, and
follows a query from the SQL to its result.

A few ideas shape all of it:

- **Columns, in vectors of 2048 values.** Tables are stored by column, and every operator works on a chunk
  of up to 2048 rows at a time with typed, tight loops. A vector can be flat, a single constant, a
  dictionary over another vector or a sequence, so filters and joins often pass rows along without copying
  them.
- **Push-based pipelines on every core.** A query plan is cut into pipelines at every operator that needs
  all its input (a hash table build, an aggregate, a sort). Worker threads claim pieces of a pipeline's
  source and push them through to the end, each into state of its own, merged when the pipeline is done.
- **An optimizer of named passes.** About forty rewrite passes (filter pushdown,
  join ordering by estimated cardinality, statistics propagation, Top-N, late materialization, ...) run in
  a fixed order, each with a name so it can be switched off and timed.
- **One memory budget.** `memory_limit` bounds the cached blocks of database files and the memory of every
  running query together. Sorts, aggregates and joins that outgrow it write to temporary files and finish.
- **Snapshot transactions.** A transaction works on its own copy of the catalog whose tables share their
  data with the database, so readers never block and a rollback is free; conflicting writes are found by
  row id.
- **One file per database.** Row groups of compressed column segments in checksummed blocks, a write-ahead
  log for commits, and checkpoints that never overwrite the blocks the last one uses, so a crash leaves a
  readable file. Scans read only the columns and row groups a query needs.
- **Extensions.** Some are built in (httpfs, Azure, AWS, Excel, Avro, Iceberg, INET, encodings, TPC-H, TPC-DS);
  others are loaded at run time from a `.pintaildb_extension` file through the extension ABI.

Each crate's README shows what it is for and how to use it, with examples, and its `DESIGN.md` how it works inside:

| Crate | What it is |
|---|---|
| [`pintaildb-common`](crates/pintaildb-common/) | vectors, data chunks, types, the row format, sort keys, the file system layer |
| [`pintaildb-parser`](crates/pintaildb-parser/) | the SQL grammar and the syntax tree |
| [`pintaildb-core`](crates/pintaildb-core/) | the engine: catalog, functions, binder, optimizer, execution, storage |
| [`pintaildb-database`](crates/pintaildb-database/) | databases, connections, settings, loading extensions: the client API the others build on |
| [`pintaildb`](crates/pintaildb/) | the Rust API |
| [`pintaildb-cli`](crates/pintaildb-cli/) | the `pintaildb` shell |
| [`pintaildb-notebook`](crates/pintaildb-notebook/) | the browser notebook |
| [`pintaildb-server`](crates/pintaildb-server/) | the Postgres-wire and Flight SQL server |
| [`pintaildb-cluster`](crates/pintaildb-cluster/) | query fragments on worker processes (in development) |
| [`pintaildb-python`](crates/pintaildb-python/) | the Python package |
| [`pintaildb-capi`](crates/pintaildb-capi/) | the C API (`pintaildb.h`) |
| [`pintaildb-httpfs`](crates/pintaildb-httpfs/), [`pintaildb-aws`](crates/pintaildb-aws/), [`pintaildb-azure`](crates/pintaildb-azure/) | remote files and their credentials |
| [`pintaildb-excel`](crates/pintaildb-excel/), [`pintaildb-avro`](crates/pintaildb-avro/), [`pintaildb-sqlite`](crates/pintaildb-sqlite/), [`pintaildb-iceberg`](crates/pintaildb-iceberg/), [`pintaildb-inet`](crates/pintaildb-inet/), [`pintaildb-encodings`](crates/pintaildb-encodings/), [`pintaildb-fts`](crates/pintaildb-fts/) | Excel (.xlsx) and Avro files, SQLite databases, Iceberg tables, the INET type, text encodings for CSV, full-text search |
| [`pintaildb-ml`](crates/pintaildb-ml/) | machine learning in SQL: fitting models, predicting with them, judging the predictions |
| [`pintaildb-gpu`](crates/pintaildb-gpu/) | parts of queries on a GPU that shares memory with the processor (experimental) |
| [`pintaildb-tpch`](crates/pintaildb-tpch/), [`pintaildb-tpcds`](crates/pintaildb-tpcds/) | the TPC-H and TPC-DS generators, queries and answers |
| [`pintaildb-extension`](crates/pintaildb-extension/), [`pintaildb-extension-abi`](crates/pintaildb-extension-abi/), [`pintaildb-ext-host`](crates/pintaildb-ext-host/) | the SDK extensions are written with, the binary interface they use, and the loader behind `LOAD` |
| [`tools/sqllogictest`](tools/sqllogictest/) | the SQL test runner and the CI gate |

## Building from source and contributing

The code is a Cargo workspace: one crate per part of the engine and per extension, under [`crates/`](crates/),
each with a README of its own (see the table above).

```bash
cargo clippy --workspace --all-targets -- -D warnings    # the CI gate
cargo test --workspace
```

The SQL test suite runs with [`tools/sqllogictest`](tools/sqllogictest/); its README explains how.

## License

MIT ([`LICENSE`](LICENSE)), which also carries the copyright notice of the code it is ported from. The
TPC-H and TPC-DS generators come under the TPC's licenses.
