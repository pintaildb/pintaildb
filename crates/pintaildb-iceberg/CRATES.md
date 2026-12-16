# pintaildb-iceberg

Reads [Apache Iceberg](https://iceberg.apache.org) tables with SQL, from local folders and cloud storage. It is part
of [PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program.
PintailDB is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## What it adds

- `iceberg_scan`, which reads a table, with the rows its delete files remove left out
- `iceberg_snapshots` and `iceberg_metadata`, which show a table's snapshots and files

Tables can only be read, and are opened by their path: writing them and connecting to an Iceberg catalog are not
supported yet.

## Example

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SELECT count(*) FROM iceberg_scan('warehouse/orders')")?;
    con.query("SELECT * FROM iceberg_snapshots('warehouse/orders')")?;
    Ok(())
}
```

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Iceberg tables](https://pintaildb.github.io/pintaildb/data/iceberg/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-iceberg)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
