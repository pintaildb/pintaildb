# pintaildb-excel

Reads and writes Excel workbooks (`.xlsx`) with SQL. It is part of [PintailDB](https://crates.io/crates/pintaildb), an
analytical SQL database that runs inside your program. PintailDB is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

It is the default feature `linked-excel` of `pintaildb`.

## What it adds

- `SELECT * FROM 'file.xlsx'`, and `read_xlsx` with options for the sheet, the range and the header
- `COPY ... TO 'file.xlsx'`, which can also add a sheet to a workbook or replace one
- `text(number, format)`, which formats a number as Excel does

## Example

```rust
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("COPY (SELECT 'pen' AS name, 1.5 AS price) TO 'products.xlsx' (FORMAT xlsx, HEADER true)")?;

    let result = con.query("SELECT name, price FROM read_xlsx('products.xlsx', sheet = 'Sheet1')")?;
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

- [Excel files](https://pintaildb.github.io/pintaildb/data/excel-avro/#excel)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-excel)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
