# pintaildb-common

The SQL types, values and columnar data chunks that the other PintailDB crates share. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. To use the database in your program, add `pintaildb`, which depends on this crate and re-exports what
programs need from it:

```bash
cargo add pintaildb
```

`Value`, `LogicalType`, `DataChunk`, `Error` and `Result` are all in `pintaildb`. Add this crate only to work with the
column data itself, for example with the chunks of [`pintaildb-tpch`](https://crates.io/crates/pintaildb-tpch).

## Example

```rust
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::DataChunk;

let mut chunk = DataChunk::new(&[LogicalType::INTEGER, LogicalType::VARCHAR]);
chunk.append_row(&[Value::integer(1), Value::varchar("Pune")]).unwrap();

assert_eq!(chunk.len(), 1);
assert_eq!(chunk.column(0).data::<i32>()[0], 1);
assert_eq!(chunk.get_value(1, 0), Value::varchar("Pune"));
```

## What's inside

| Module | What it has |
|---|---|
| `types` | SQL types (`LogicalType`), dates, times, intervals |
| `value` | `Value`, one SQL value of any type |
| `vector` | `Vector`, a column of values, and `DataChunk`, up to 2,048 rows of columns |
| `file_system` | The interface that local and remote files are read through |

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Rust guide](https://pintaildb.github.io/pintaildb/interfaces/rust/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-common)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
