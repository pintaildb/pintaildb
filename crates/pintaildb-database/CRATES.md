# pintaildb-database

The layer of PintailDB that opens databases, runs SQL on connections, and holds settings and secrets. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. To use the database in your program, add `pintaildb`, which depends on this crate and re-exports what
programs need from it:

```bash
cargo add pintaildb
```

This crate is internal: `pintaildb` is the public API over it, and this one can change in any release. For example,
with `pintaildb`:

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET threads = 4")?;
    let result = con.query("SELECT 42 AS answer")?;
    assert_eq!(result.value(0, 0), Value::integer(42));
    Ok(())
}
```

## Cargo features

Each links in one built-in extension, and all are on by default: `httpfs`, `aws`, `azure`, `excel`, `avro`, `iceberg`,
`encodings`, `inet`, `fts` and `ml`.

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Rust guide](https://pintaildb.github.io/pintaildb/interfaces/rust/)
- [Settings](https://pintaildb.github.io/pintaildb/config/settings/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-database)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
