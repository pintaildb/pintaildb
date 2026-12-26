# pintaildb-core

The engine of PintailDB. It takes a parsed SQL statement, turns it into a plan, makes the plan faster, runs it on all
CPU cores, and stores tables in the database file. The built-in SQL functions and the Parquet, CSV and JSON readers are
here too.

## Do you need this crate?

To use the database, no: use [`pintaildb`](../pintaildb/), the public API over the engine. This crate's API follows
the engine's needs and can change in any release. Work here when you change the engine itself: a SQL function, an
optimizer rule, an operator or the storage.

## Examples

### See what the engine does with a query

`EXPLAIN` shows the plan, and `EXPLAIN ANALYZE` also runs the query and shows the rows and time of each step:

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE sales AS SELECT range AS id, range % 5 AS city FROM range(1000)")?;

    let plan = con.query("EXPLAIN SELECT city, count(*) FROM sales WHERE id > 10 GROUP BY city")?;
    println!("{}", plan.value(1, 0).try_to_string()?);
    Ok(())
}
```

### Call a part of it directly

For example, the casts behind `CAST(... AS ...)`:

```rust
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_core::function::cast::cast_value;

let number = cast_value(&Value::varchar("42"), &LogicalType::INTEGER).unwrap();
assert_eq!(number, Value::integer(42));
assert!(cast_value(&Value::varchar("forty"), &LogicalType::INTEGER).is_err());
```

### Run its tests

```bash
cargo test -p pintaildb-core
```

## What's inside

| Module | What it does |
|---|---|
| `catalog` | schemas, tables, views, functions and types |
| `function` | the built-in SQL functions, and the traits for your own (`pintaildb::udf`) |
| `planner` | turns parsed SQL into a query plan |
| `optimizer` | makes the plan faster: join order, filters, unused columns |
| `execution` | runs the plan; reads and writes Parquet, CSV and JSON |
| `storage` | the database file, its compression, the write-ahead log and transactions |

## Learn more

- [How PintailDB works](https://pintaildb.github.io/pintaildb/more/internals/)
- [`DESIGN.md`](DESIGN.md): how a statement runs, where to add things, and what each file does
