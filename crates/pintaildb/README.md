# pintaildb

An analytical SQL database that runs inside your Rust program. There is no server to start: add the crate, open a
database in memory or in a file, and query your tables, Parquet, CSV and JSON files with SQL.

This is the crate to use from Rust. The other `pintaildb-*` crates are parts of it, or programs built on it.

## Add it to your project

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
        // the column comes first, then the row
        println!("{}: {}", result.value(0, row).try_to_string()?, result.value(1, row).try_to_string()?);
    }
    assert_eq!(result.value(0, 0), Value::varchar("Delhi"));
    Ok(())
}
```

## Examples

The examples below continue with a connection `con`, made as above.

### Pass values to a query

```rust
con.query("CREATE TABLE sales AS SELECT 'Pune' AS city, 30 AS amount")?;

let by_city = con.prepare("SELECT max(amount) FROM sales WHERE city = ?")?;
let result = con.execute(&by_city, &[Value::varchar("Pune")])?;
assert_eq!(result.value(0, 0), Value::integer(30));
```

### Query a file

```rust
con.query("COPY (SELECT range AS id, range * 2 AS amount FROM range(10)) TO 'sales.parquet'")?;

let result = con.query("SELECT id, amount FROM 'sales.parquet' WHERE amount > 15 ORDER BY id")?;
assert_eq!(result.row_count(), 2);
```

CSV and JSON files work the same way, and so do patterns such as `'data/*.parquet'`.

### Add many rows

An appender is much faster than `INSERT` statements:

```rust
con.query("CREATE TABLE events (id INTEGER, kind VARCHAR)")?;

let mut appender = con.appender("events")?;
for id in 0..1000 {
    appender.append_row([Value::integer(id), Value::varchar("click")])?;
}
appender.close()?;
```

### Read a large result

`query` keeps the whole result. `query_stream` hands you the rows while the query runs, up to 2,048 at a time:

```rust
use pintaildb::StreamItem;

let mut rows = 0;
con.query_stream("SELECT * FROM range(100000)", |item| {
    if let StreamItem::Chunk(chunk) = item {
        rows += chunk.len();
    }
    Ok(())
})?;
assert_eq!(rows, 100_000);
```

### Get Arrow record batches

The crate re-exports the `arrow` crate it uses, so the versions always match:

```rust
use pintaildb::arrow::array::Int64Array;

for batch in con.query_arrow("SELECT range AS n FROM range(5)", 2048)? {
    let n = batch.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
    assert_eq!(n.value(4), 4);
}
```

### Handle an error

```rust
use pintaildb::ErrorKind;

match con.query("SELECT * FROM no_such_table") {
    Err(error) if error.kind == ErrorKind::Catalog => println!("{}", error.message),
    other => panic!("expected a missing table, got {other:?}"),
}
```

## The main types

| Type | What it is for |
|---|---|
| `Database` | an open database, in memory or in a file; share it between threads in an `Arc` |
| `Connection` | runs SQL, one statement at a time; make one per thread with `Database::connect` |
| `QueryResult` | all the rows of a query: `value(column, row)`, `row_count()`, `names`, `types` |
| `Value` | one SQL value, as a parameter or from a result |
| `Relation`, `frame::Frame` | queries built with method calls in place of SQL text |
| `udf` | the traits for SQL functions of your own |

## Cargo features

| Feature | Default | What it adds |
|---|---|---|
| `linked-excel` | on | reading and writing Excel files |
| `extensions` | on | the other built-in extensions: remote files (HTTP, S3, Azure), Iceberg, Avro, full-text search, machine learning, `inet` and more encodings |

## Learn more

- [The Rust guide](https://pintaildb.github.io/pintaildb/interfaces/rust/) and the
  [API documentation](https://docs.rs/pintaildb)
- [`examples/`](examples/): larger programs, run with `cargo run --release -p pintaildb --example tpch`
- [`DESIGN.md`](DESIGN.md): how the crate works inside, and what each file does
