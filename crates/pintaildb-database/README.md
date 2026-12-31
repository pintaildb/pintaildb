# pintaildb-database

Opens databases and runs SQL on connections. It keeps what lives around a query: settings, transactions, attached
databases, secrets, prepared statements and loaded extensions. It sits between the engine
([`pintaildb-core`](../pintaildb-core/)) and the public API ([`pintaildb`](../pintaildb/)).

## Do you need this crate?

To use the database, no: use [`pintaildb`](../pintaildb/), a stable layer over this crate. This one can change in any
release. Work here when you change a setting, a statement such as `ATTACH` or `CREATE SECRET`, or how connections
behave.

## Example

A `DatabaseInstance` is an open database, and a `ClientContext` is one connection to it:

```rust
use pintaildb_common::Result;
use pintaildb_common::value::Value;
use pintaildb_database::{ClientContext, DatabaseInstance};

fn main() -> Result<()> {
    let database = DatabaseInstance::new(); // in memory
    let mut con = ClientContext::new(database);

    con.query("SET threads = 4")?;
    let result = con.query("SELECT 42 AS answer")?;
    assert_eq!(result.names, ["answer"]);
    assert_eq!(result.value(0, 0), Value::integer(42));
    Ok(())
}
```

The same with the public API:

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET threads = 4")?;
    assert_eq!(con.query("SELECT 42 AS answer")?.value(0, 0), Value::integer(42));
    Ok(())
}
```

## Cargo features

Each links in one built-in extension, and all are on by default:

| Feature | What it adds |
|---|---|
| `httpfs`, `aws`, `azure` | remote files, and the AWS credential chain |
| `excel`, `avro`, `sqlite`, `iceberg` | Excel and Avro files, SQLite databases, Iceberg tables |
| `encodings` | CSV files in other text encodings |
| `inet`, `fts` | the `INET` type, full-text search |

## Learn more

- [Settings](https://pintaildb.github.io/pintaildb/config/settings/)
- [API documentation](https://docs.rs/pintaildb-database)
- [`DESIGN.md`](DESIGN.md): how a statement runs, where to add things, and what each file does
