# Rust

The `pintaildb` crate is PintailDB's Rust API. The database runs inside your program: there is no server to start.
You open a `Database`, make a `Connection`, and run SQL on it.

## Adding the dependency

Add [`pintaildb`](https://crates.io/crates/pintaildb) from crates.io:

```bash
cargo add pintaildb
```

This adds a line like `pintaildb = "0.1.2"` to your `Cargo.toml`, with the newest version.

You need Rust 1.95 or later. The first build compiles the whole engine and takes several minutes.

`pintaildb` re-exports the types you need (`Value`, `LogicalType`, `DataChunk`, `Error`, `Result`) and the `arrow`
crate its record batches come from, so you don't need to add those yourself.

## A complete example

```rust
use std::sync::Arc;
use std::thread;

use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let db = Database::open("cities.db", false)?;
    let mut con = db.connect()?;

    con.query(
        "CREATE OR REPLACE TABLE cities (
             name VARCHAR, country VARCHAR, population BIGINT
         )",
    )?;

    // Load rows with an appender.
    {
        let mut appender = con.appender("cities")?;
        for (name, country, population) in [
            ("Paris", "FR", 2_100_000),
            ("Lyon", "FR", 520_000),
            ("Berlin", "DE", 3_600_000),
        ] {
            appender.append_row([
                Value::varchar(name),
                Value::varchar(country),
                Value::bigint(population),
            ])?;
        }
        appender.close()?;
    }

    // Query with a parameter.
    let by_country = con.prepare(
        "SELECT name, population
         FROM cities
         WHERE country = $1
         ORDER BY population DESC",
    )?;
    let result = con.execute(&by_country, &[Value::varchar("FR")])?;
    for row in 0..result.row_count() {
        let name = result.value(0, row).try_to_string()?;
        let population = result.value(1, row).as_i128().unwrap_or(0);
        println!("{name}: {population}");
    }

    // Count from several threads, one connection each.
    let db = Arc::new(db);
    let workers: Vec<_> = ["FR", "DE"]
        .into_iter()
        .map(|country| {
            let db = Arc::clone(&db);
            thread::spawn(move || -> Result<String> {
                let mut con = db.connect()?;
                let result = con.query(&format!(
                    "SELECT count(*) FROM cities WHERE country = '{country}'"
                ))?;
                Ok(format!("{country}: {}", result.value(0, 0).try_to_string()?))
            })
        })
        .collect();
    for worker in workers {
        println!("{}", worker.join().expect("worker panicked")?);
    }
    Ok(())
}
```

It prints:

```text
Paris: 2100000
Lyon: 520000
FR: 2
DE: 1
```

The rest of this page goes through each part.

## Opening a database

```rust
use pintaildb::Database;

// In memory: gone when the Database is dropped.
let db = Database::open_in_memory()?;

// A file, made if it does not exist. The second argument is read_only.
let db = Database::open("analytics.db", false)?;

// An existing file, read-only. Writes fail with an error.
let db = Database::open("analytics.db", true)?;
```

A file database keeps its tables in the file. A commit goes to a write-ahead log (`analytics.db.wal`) first, which
survives a crash; the log goes into the file on `CHECKPOINT`, when it gets large, and when the database is
dropped.

To open a database file on remote storage (`s3://`, `https://`, ...), use `Database::open_remote(path, read_only,
settings)`, where `settings` holds the settings for reading that file, such as `s3_region` and
`s3_access_key_id`:

```rust
use pintaildb::{Database, Value};

let db = Database::open_remote(
    "s3://my-bucket/sales.db",
    true,
    vec![("s3_region".to_string(), Value::varchar("eu-west-1"))],
)?;
```

`Database::open_remote_with` takes a `RemoteAccess`: the same settings, and optionally a secret (for R2, Google Cloud
Storage and Azure, which take more from a secret than from settings) and a function that gives the secret as it is
now. The function is called when the store refuses the keys in use, so keys that expire can be replaced while the
database is open.

There is no separate configuration object. Change settings with SQL after you connect, as in any other client:

```rust
con.query("SET threads = 4")?;
con.query("SET memory_limit = '2GB'")?;
```

`SET` changes a setting for the connection; `SET GLOBAL` for the whole database. See the settings pages of the SQL
reference for the list.

## Connections

`Database::connect` makes a connection. Every query runs on a connection, and each connection has its own
transaction, its own session settings and its own prepared statements.

```rust
let mut con = db.connect()?;
```

You can make as many connections to one database as you like. They see the same tables. The methods that run SQL
take `&mut self`, so a connection runs one statement at a time.

## Running queries

`Connection::query` runs one or more statements, separated by `;`, and returns the result of the last one:

```rust
con.query(
    "CREATE TABLE cities (name VARCHAR, country VARCHAR, population BIGINT);
     INSERT INTO cities VALUES
         ('Paris', 'FR', 2100000), ('Lyon', 'FR', 520000)",
)?;

let result = con.query(
    "SELECT name, population FROM cities ORDER BY population DESC",
)?;
```

Any SQL works here: queries, DDL, `INSERT`, `COPY`, `ATTACH`, `SET`, `PRAGMA`, and reading files in place
(`SELECT * FROM 'data/*.parquet'`).

## Reading results

`query` returns a `QueryResult` that holds all the rows. Its fields `names` and `types` describe the columns:

```rust
let result = con.query("SELECT name, population FROM cities")?;
println!("{:?}", result.names);        // ["name", "population"]
println!("{}", result.row_count());    // 2
println!("{}", result.column_count()); // 2
```

### One value at a time

`result.value(column, row)` gives one `Value`. Note the order: column first, then row.

```rust
for row in 0..result.row_count() {
    let name = result.value(0, row);
    let population = result.value(1, row);
    if population.is_null() {
        continue;
    }
    println!("{} {}", name.try_to_string()?, population.as_i128().unwrap());
}
```

What a `Value` gives you:

| Method | Returns |
|---|---|
| `is_null()` | whether it is NULL |
| `logical_type()` | its SQL type, a `&LogicalType` |
| `as_i128()` | an integer value of any width, or a DECIMAL's unscaled integer, as `Option<i128>` |
| `try_to_string()` | the value as text, as `CAST(value AS VARCHAR)` gives it (`NULL` for NULL) |

To get another type, cast in SQL (`SELECT x::DOUBLE`), or cast a value with `pintaildb::cast_value(&value, &ty)`.

If a result was too large for memory, part of it sits in temporary files. `value` gives NULL if such a row can't be
read; `try_value(column, row)` returns the error instead.

`value` is the simple way and fine for small results. For many rows, read chunks or Arrow batches, which give you
whole columns of typed data.

### A chunk at a time

`Connection::stream` gives the rows as `DataChunk`s of up to 2048 rows. It is an iterator. A column of a chunk is a
vector; once the chunk is flattened, `data::<T>()` gives its values as a slice of the native Rust type, and
`is_valid(row)` says whether a row is not NULL:

```rust
let mut total = 0i64;
for chunk in con.stream("SELECT population FROM cities")? {
    let mut chunk = chunk?;
    chunk.flatten();
    let column = chunk.column(0);
    let values = column.data::<i64>();
    for row in 0..chunk.len() {
        if column.is_valid(row) {
            total += values[row];
        }
    }
}
```

The type parameter must match the column's physical type: `i8`, `i16`, `i32`, `i64`, `i128`, the unsigned types,
`f32`, `f64` or `bool`. `DATE` is stored as `i32` days, `TIMESTAMP` as `i64` microseconds, and `DECIMAL` as its
unscaled integer. `chunk.get_value(column, row)` gives a single `Value`.

`stream` runs the query to the end before it returns. To handle rows while the query runs, so that they are never
all in memory, use `query_stream`. It calls your closure with the columns first, then with each chunk:

```rust
use pintaildb::StreamItem;

let mut rows = 0;
con.query_stream("SELECT * FROM 'events/*.parquet'", |item| {
    match item {
        StreamItem::Columns { names, types } => println!("{names:?} {types:?}"),
        StreamItem::Chunk(chunk) => rows += chunk.len(),
    }
    Ok(())
})?;
```

If the closure falls behind, the query waits for it. If the closure returns an error, the query stops and
`query_stream` returns that error. `execute_stream` does the same for a prepared statement.

### Arrow

`query_arrow` returns the rows as Arrow `RecordBatch`es of up to `batch_rows` rows. Use the `arrow` crate that
`pintaildb` re-exports, so the versions match:

```rust
use pintaildb::arrow::array::{Array, Int64Array, StringArray};

let batches = con.query_arrow(
    "SELECT country, sum(population)::BIGINT AS people
     FROM cities
     GROUP BY country
     ORDER BY country",
    2048,
)?;
for batch in &batches {
    let country = batch.column(0).as_any().downcast_ref::<StringArray>().unwrap();
    let people = batch.column(1).as_any().downcast_ref::<Int64Array>().unwrap();
    for i in 0..batch.num_rows() {
        println!("{} {}", country.value(i), people.value(i));
    }
}
```

`query_arrow_stream` gives the schema and then one batch per chunk while the query runs, as `query_stream` does:

```rust
use pintaildb::ArrowStreamItem;

con.query_arrow_stream("SELECT * FROM cities", |item| {
    match item {
        ArrowStreamItem::Schema(schema) => println!("{schema:?}"),
        ArrowStreamItem::Batch(batch) => println!("{} rows", batch.num_rows()),
    }
    Ok(())
})?;
```

To go the other way, `pintaildb::arrow_chunks` turns Arrow record batches into data chunks you can append to a table
with `Connection::append_chunks`.

## Frames

`pintaildb::frame` builds a query as a chain of method calls over typed expressions. See [Frames](frames.md).

## Prepared statements and parameters

`prepare` parses and plans a statement once; `execute` runs it with values for its parameters. Write parameters
as `?` or `$1`, `$2`, ...:

```rust
use pintaildb::Value;

let stmt = con.prepare(
    "SELECT name FROM cities WHERE country = $1 AND population > $2",
)?;
let result = con.execute(&stmt, &[Value::varchar("FR"), Value::bigint(1_000_000)])?;

let insert = con.prepare("INSERT INTO cities VALUES (?, ?, ?)")?;
con.execute(&insert, &[Value::varchar("Bonn"), Value::varchar("DE"), Value::bigint(330_000)])?;
```

Parameters can have names, `$country`, and then you pass them in a map with `execute_named`:

```rust
use std::collections::HashMap;

let stmt = con.prepare("SELECT * FROM cities WHERE country = $country")?;
let mut params = HashMap::new();
params.insert("country".to_string(), Value::varchar("DE"));
let result = con.execute_named(&stmt, params)?;
```

A prepared statement tells you about itself: `parameter_names()` (`["1", "2"]` for positional ones),
`parameter_type(name)` (the type the statement expects there, when it can tell), and `result_columns()` (the names
and types of its result).

Values are made with constructors named after the SQL types: `Value::boolean`, `integer`, `bigint`, `double`,
`varchar`, `blob`, `date`, `timestamp`, `decimal`, `list`, `struct_value`, and `Value::null(ty)` for a NULL of a
given type.

## Appending data

An `Appender` adds many rows to a table much faster than `INSERT` statements:

```rust
use pintaildb::{LogicalType, Value};

con.query("CREATE TABLE events (id INTEGER, kind VARCHAR)")?;

let mut appender = con.appender("events")?;
for id in 0..1000 {
    appender.append(Value::integer(id))?;
    appender.append(Value::varchar(if id % 2 == 0 { "even" } else { "odd" }))?;
    appender.end_row()?;
}
appender.append_row([Value::integer(-1), Value::null(LogicalType::VARCHAR)])?;
appender.close()?;
```

- `append` adds the next value of the current row, cast to its column's type; `end_row` ends the row.
  `append_row` does both for a whole row.
- Values that don't fit the column's type fail with a conversion error.
- Rows are kept until `flush`, which inserts them as one `INSERT` would. It also flushes on its own every 204,800
  rows, and when you call `close` or drop the appender. An error in the flush on drop is lost, so call `close` and
  check its result.
- `appender_in(Some("schema"), "table")` appends to a table outside the default schema.

The appender borrows the connection, so end it (with `close`, or by dropping it) before you run other statements
on that connection.

## Transactions

Each statement runs in its own transaction and commits when it ends, unless you start one. Use SQL:

```rust
con.query("BEGIN TRANSACTION")?;
con.query("UPDATE accounts SET balance = balance - 100 WHERE id = 1")?;
con.query("UPDATE accounts SET balance = balance + 100 WHERE id = 2")?;
con.query("COMMIT")?;   // or ROLLBACK
```

The transaction belongs to the connection. Transactions use snapshot isolation: a transaction sees the database as
it was when it started. If two open transactions change the same row, the second change fails with an error of
kind `ErrorKind::Transaction` ("Conflict on update!"); roll that transaction back and try again.

## Errors

Every fallible call returns `pintaildb::Result<T>`, whose error is `pintaildb::Error`. It has public fields:

| Field | What it holds |
|---|---|
| `kind` | an `ErrorKind`: `Catalog`, `Parser`, `Binder`, `Conversion`, `Constraint`, `Transaction`, `Io`, `Interrupt`, ... |
| `message` | the message, often with the position in the SQL marked |
| `position` | the offset in the SQL the error is about, when there is one |

`Error` implements `Display` (as `<Kind> Error: <message>`) and `std::error::Error`, so it works with `?` and with
crates such as `anyhow`.

```rust
use pintaildb::ErrorKind;

match con.query("SELECT * FROM no_such_table") {
    Ok(result) => println!("{} rows", result.row_count()),
    Err(e) if e.kind == ErrorKind::Catalog => eprintln!("missing table: {}", e.message),
    Err(e) => return Err(e),
}
```

The `Display` form of that error:

```text
Catalog Error: Table with name no_such_table does not exist!
Did you mean "pintaildb_schemas"?

LINE 1: SELECT * FROM no_such_table
                      ^^^^^^^^^^^^^
```

A query can be stopped from another thread: `con.interrupt_handle()` gives a handle whose `interrupt()` makes the
running query fail with an `Interrupt` error. An interrupt that comes before the query starts is not kept for it. When
it should be, make an `InterruptHandle` for the query and run it in `con.with_interrupt(&handle, |con| ...)`.

## Threads

`Database` is `Send` and `Sync`. Share it between threads in an `Arc` and give each thread its own connection:

```rust
use std::sync::Arc;

let db = Arc::new(Database::open("analytics.db", false)?);
let handles: Vec<_> = (0..4)
    .map(|i| {
        let db = Arc::clone(&db);
        std::thread::spawn(move || -> pintaildb::Result<()> {
            let mut con = db.connect()?;
            con.query(&format!("INSERT INTO log VALUES ({i})"))?;
            Ok(())
        })
    })
    .collect();
for handle in handles {
    handle.join().unwrap()?;
}
```

A `Connection` is `Send`, so you can move it to another thread, but its methods take `&mut self`, so only one
thread uses it at a time. A single query already uses all cores (see `SET threads`); several connections let
several queries run at once.

Open a database file once per process and share the `Database`. Opening the same file a second time while it is
open gives a separate instance that does not see the first one's changes.

## Relations

A `Relation` builds a query a step at a time and runs it on a connection:

```rust
use pintaildb::Relation;

let french = Relation::table("cities")
    .filter("country = 'FR'")
    .aggregate(&["count(*) AS n", "sum(population) AS people"], &[]);
let result = french.execute(&mut con)?;
```

Its steps are `filter`, `project`, `aggregate`, `order`, `limit`, `distinct`, `join`, `cross_product`, `union`,
`except` and `intersect`. Start from `Relation::table`, `Relation::from_sql` or `Relation::values`; end with
`execute`, `create_table`, `insert_into`, `create_view` or `explain`. `sql()` shows the SQL a relation stands for.

## More

The crate has more for programs that extend the engine: user-defined scalar, aggregate, table and cast functions
(`register_scalar_functions` and the traits in `pintaildb::udf`), replacement scans that supply a table for an unknown
name (`add_replacement_scan`), and the profile of the last query (`profiling_info`). See the crate's
[`src/lib.rs`](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb/src/lib.rs) and its
[examples](https://github.com/pintaildb/pintaildb/tree/main/crates/pintaildb/examples).
