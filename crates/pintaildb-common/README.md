# pintaildb-common

The SQL types, values and columnar data chunks that all PintailDB crates share. Use it to work with column data
directly: read a chunk's columns as Rust slices, fill chunks of your own, or run a function over a whole column.

## Do you need this crate?

To run SQL, no: use [`pintaildb`](../pintaildb/), which re-exports `Value`, `LogicalType`, `DataChunk`, `Error` and
`Result`. Add this crate when you handle vectors yourself, for example with the chunks that
[`pintaildb-tpch`](../pintaildb-tpch/) makes, or in a function you add to the database.

```bash
cargo add pintaildb-common
```

## Examples

### Make a chunk and read it

A `DataChunk` holds up to 2,048 rows, with a `Vector` per column:

```rust
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::DataChunk;

let mut chunk = DataChunk::new(&[LogicalType::INTEGER, LogicalType::VARCHAR]);
chunk.append_row(&[Value::integer(1), Value::varchar("Pune")]).unwrap();
chunk.append_row(&[Value::integer(2), Value::null(LogicalType::VARCHAR)]).unwrap();

assert_eq!(chunk.len(), 2);
assert_eq!(chunk.column(0).data::<i32>()[..2], [1, 2]); // a column as a slice
assert_eq!(chunk.get_value(1, 0), Value::varchar("Pune")); // one value: column, row
assert!(!chunk.column(1).is_valid(1)); // the second name is NULL
```

### Run a function over a column

The functions of `executor` take care of NULLs and of how a vector stores its rows, so you write only the function on
plain Rust values:

```rust
use pintaildb_common::executor;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};

let mut chunk = DataChunk::new(&[LogicalType::INTEGER]);
for i in 1..=3 {
    chunk.append_row(&[Value::integer(i)]).unwrap();
}

let mut squares = Vector::new(LogicalType::INTEGER, chunk.len());
executor::unary(chunk.column(0), &mut squares, chunk.len(), |x: i32| x * x);
assert_eq!(squares.data::<i32>()[..3], [1, 4, 9]);

let (_rows, count) = executor::select(chunk.column(0), chunk.len(), |x: i32| x > 1);
assert_eq!(count, 2);
```

## What's inside

| Module | What it has |
|---|---|
| `types` | SQL types (`LogicalType`), dates, times, intervals |
| `value` | `Value`, one SQL value of any type |
| `vector` | `Vector`, a column of values, and `DataChunk`, rows of columns |
| `executor` | functions over whole vectors: `unary`, `binary`, `select` |
| `row`, `sort_key`, `hash` | rows for hash tables and sorts |
| `file_system` | the interface that local and remote files are read through |

## Learn more

- [API documentation](https://docs.rs/pintaildb-common)
- [`DESIGN.md`](DESIGN.md): how vectors store their rows, and what each file does
