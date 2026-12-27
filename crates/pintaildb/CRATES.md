# PintailDB

**[Website](https://pintaildb.github.io/pintaildb/)** |
**[GitHub](https://github.com/pintaildb/pintaildb)** |
**[crates.io](https://crates.io/crates/pintaildb)** |
**[PyPI](https://pypi.org/project/pintaildb/)** |
**[Docker Hub](https://hub.docker.com/r/pintaildb/pintaildb-server)** |
**[Rust API docs](https://docs.rs/pintaildb)** |
**[Release notes](https://pintaildb.github.io/pintaildb/more/release-notes.html)**

PintailDB is a fast analytical SQL database written in Rust, a port of [DuckDB](https://duckdb.org). It runs inside
your program, so there is no server to start: add the crate and query your tables and files with SQL. Work fully in
memory, or save your data to a single file.

## Features

- **Files in place:** read and write Parquet, CSV, JSON, Avro and Excel files without loading them into a database
  first, and read Iceberg tables.
- **Remote files:** read over HTTPS, and read and write S3, Google Cloud Storage and Azure Blob Storage.
- **Results your way:** single values, typed column chunks, or Arrow record batches.
- **In memory or on disk:** a database in memory, or in one file with transactions.
- **Built for analytics:** columnar storage, queries on all CPU cores, and spilling to disk when data outgrows memory.
- **Extensible:** add SQL functions written in Rust, or load extensions.

## Install

```bash
cargo add pintaildb
```

You need Rust 1.95 or later. The first build compiles the whole engine and takes several minutes.

## Quick start

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let db = Database::open_in_memory()?; // or Database::open("shop.db", false)? for a file
    let mut con = db.connect()?;

    con.query("CREATE TABLE sales (city VARCHAR, amount INTEGER)")?;
    con.query("INSERT INTO sales VALUES ('Pune', 10), ('Delhi', 20), ('Pune', 30)")?;

    let result = con.query("SELECT city, sum(amount) AS total FROM sales GROUP BY city ORDER BY city")?;
    for row in 0..result.row_count() {
        // value(column, row)
        println!("{}: {}", result.value(0, row).try_to_string()?, result.value(1, row).try_to_string()?);
    }
    // Delhi: 20
    // Pune: 40

    // With a parameter
    let by_city = con.prepare("SELECT max(amount) FROM sales WHERE city = ?")?;
    let result = con.execute(&by_city, &[Value::varchar("Pune")])?;
    assert_eq!(result.value(0, 0), Value::integer(30));
    Ok(())
}
```

## Examples

### Query a file

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("COPY (SELECT range AS id, range * 2 AS amount FROM range(10)) TO 'sales.parquet'")?;

    let result = con.query("SELECT id, amount FROM 'sales.parquet' WHERE amount > 15 ORDER BY id")?;
    assert_eq!(result.row_count(), 2);
    Ok(())
}
```

CSV and JSON files work the same way, and so do patterns such as `'data/*.parquet'`.

### Add many rows

An appender is much faster than `INSERT` statements:

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE events (id INTEGER, kind VARCHAR)")?;

    let mut appender = con.appender("events")?;
    for id in 0..1000 {
        appender.append_row([Value::integer(id), Value::varchar("click")])?;
    }
    appender.close()?;
    Ok(())
}
```

### Get Arrow record batches

`pintaildb` re-exports the `arrow` crate it uses, so the versions always match:

```rust
use pintaildb::arrow::array::{Array, Int64Array};
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    for batch in con.query_arrow("SELECT range AS n FROM range(5)", 2048)? {
        let n = batch.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
        assert_eq!(n.len(), 5);
    }
    Ok(())
}
```

## Cargo features

| Feature | Default | What it adds |
|---|---|---|
| `linked-excel` | on | Reading and writing Excel files |
| `extensions` | on | The other built-in extensions: remote files (HTTP, S3, Azure), Iceberg, Avro, full-text search, machine learning, `inet` and more encodings |

Parquet, CSV and JSON are always built in.

## Related packages

- [`pintaildb-extension`](https://crates.io/crates/pintaildb-extension): write a loadable extension in Rust.
- [`pintaildb` on PyPI](https://pypi.org/project/pintaildb/): PintailDB for Python.

The other `pintaildb-*` crates are parts of this one, and you don't need to add them yourself.

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Rust guide](https://pintaildb.github.io/pintaildb/interfaces/rust/)
- [PintailDB manual](https://pintaildb.github.io/pintaildb/)
- [API documentation](https://docs.rs/pintaildb)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
