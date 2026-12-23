# pintaildb-gpu

Runs parts of [PintailDB](https://crates.io/crates/pintaildb)'s queries on a GPU that shares its memory with the
processor: Metal on Apple silicon, Vulkan on Linux and Windows. PintailDB is an analytical SQL database that runs
inside your program, and a Rust port of [DuckDB](https://duckdb.org).

## Do I need it?

Usually not. It is built into [`pintaildb`](https://crates.io/crates/pintaildb), where a setting turns it on:

```sql
SET gpu = 'auto';
```

On Apple silicon, large aggregates over a table in a database file then run on the GPU where that is expected to be
faster. The default is `'off'`. On Linux and Windows, only `SET gpu = 'force'` uses the GPU, to try it out.

This crate has the kernels and what runs them. Its interface is for PintailDB's engine and may change with every version.

## Project status

The GPU support is experimental. PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or
later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [How it works](https://github.com/pintaildb/pintaildb/blob/main/docs/GPU_DESIGN.md)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
