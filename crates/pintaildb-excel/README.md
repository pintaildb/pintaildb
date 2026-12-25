# pintaildb-excel

Reads and writes Excel workbooks (`.xlsx`) with SQL.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/) (feature `linked-excel`, on by default), the shell and the
Python package. There is nothing to install or load.

## What it adds

| SQL | What it does |
|---|---|
| `SELECT * FROM 'file.xlsx'` | reads the first sheet |
| `read_xlsx('file.xlsx', ...)` | reads with options: `sheet`, `range`, `header`, `all_varchar`, `ignore_errors` and more |
| `COPY table FROM 'file.xlsx'` | loads a sheet into a table |
| `COPY ... TO 'file.xlsx'` | writes a workbook, or adds or replaces a sheet in one |
| `text(number, format)` | formats a number as Excel does |

## Examples

### In SQL

```sql
CREATE TABLE products AS SELECT * FROM (VALUES ('pen', 1.50), ('bag', 19.99)) t(name, price);

-- Write a workbook with a header row, then add a second sheet
COPY products TO 'products.xlsx' (FORMAT xlsx, HEADER true);
COPY (SELECT count(*) AS n FROM products) TO 'products.xlsx' (FORMAT xlsx, HEADER true, SHEET 'Totals', MODE 'append');

-- Read them back
SELECT * FROM 'products.xlsx';
SELECT * FROM read_xlsx('products.xlsx', sheet = 'Totals');
SELECT * FROM read_xlsx('products.xlsx', range = 'A2:B3', header = false);

SELECT text(1234.5, '#,##0.00');  -- 1,234.50
```

### In Rust

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("COPY (SELECT 'pen' AS name, 1.5 AS price) TO 'prices.xlsx' (FORMAT xlsx, HEADER true)")?;

    let result = con.query("SELECT name, price FROM 'prices.xlsx'")?;
    assert_eq!(result.value(0, 0), Value::varchar("pen"));
    Ok(())
}
```

Excel stores every number as a floating point number, so a number cell is read as DOUBLE. Cast it, or load the sheet
into a table that has the types you want.

## Learn more

- [Excel files in the manual](https://pintaildb.github.io/pintaildb/data/excel-avro/#excel), with every option
- [`DESIGN.md`](DESIGN.md): how workbooks are read and written, and what each file does
