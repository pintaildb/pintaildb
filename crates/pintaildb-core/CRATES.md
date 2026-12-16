# pintaildb-core

The engine of PintailDB: it plans, optimizes and runs queries, and stores tables. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. To use the database in your program, add `pintaildb`, which depends on this crate and re-exports what
programs need from it:

```bash
cargo add pintaildb
```

This crate is internal. Its API follows the engine's needs and can change in any release.

## What's inside

| Module | What it does |
|---|---|
| `catalog` | Schemas, tables, views, functions and types |
| `function` | The built-in SQL functions, and the traits for your own (`pintaildb::udf`) |
| `planner` | Turns parsed SQL into a query plan |
| `optimizer` | Makes the plan faster: join order, filters, unused columns |
| `execution` | Runs the plan on all cores; reads and writes Parquet, CSV and JSON |
| `storage` | The database file, its compression, the write-ahead log and transactions |

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Rust guide](https://pintaildb.github.io/pintaildb/interfaces/rust/)
- [How PintailDB works](https://pintaildb.github.io/pintaildb/more/internals/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-core)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
