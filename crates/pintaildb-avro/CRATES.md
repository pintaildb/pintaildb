# pintaildb-avro

Reads and writes [Apache Avro](https://avro.apache.org) files with SQL. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## What it adds

- `SELECT * FROM 'file.avro'`, and `read_avro` for a file, a pattern or a list of files
- `COPY ... TO 'file.avro'`

## Example

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("COPY (SELECT 1 AS id, 'login' AS kind) TO 'events.avro'")?;

    let result = con.query("SELECT id, kind FROM 'events.avro'")?;
    assert_eq!(result.row_count(), 1);
    Ok(())
}
```

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Avro files](https://pintaildb.github.io/pintaildb/data/excel-avro/#avro)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-avro)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
