# pintaildb-avro

Reads and writes [Apache Avro](https://avro.apache.org) files with SQL.

## Do you need this crate?

To query Avro files, no: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. Add it only
to read Avro files from Rust without a database.

## What it adds

| SQL | What it does |
|---|---|
| `SELECT * FROM 'file.avro'` | reads a file |
| `read_avro('data/*.avro', ...)` | reads a file, a pattern or a list, with options such as `filename` and `union_by_name` |
| `COPY table FROM 'file.avro' (FORMAT avro)` | loads a file into a table |
| `COPY ... TO 'file.avro'` | writes a file; `CODEC` picks the compression |

## Examples

### In SQL

```sql
COPY (SELECT 1 AS id, 'login' AS kind) TO 'events.avro' (FORMAT avro, CODEC 'zstandard');

SELECT kind, count(*) FROM 'events.avro' GROUP BY kind;
SELECT * FROM read_avro('*.avro', filename = true);
```

### In Rust

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("COPY (SELECT 1 AS id, 'login' AS kind) TO 'logins.avro' (FORMAT avro)")?;

    let result = con.query("SELECT id, kind FROM 'logins.avro'")?;
    assert_eq!(result.value(1, 0), Value::varchar("login"));
    Ok(())
}
```

### Without a database

`AvroReader` gives the rows of one file as column chunks:

```rust,no_run
use pintaildb_avro::AvroReader;

let mut reader = AvroReader::open("events.avro").unwrap();
while let Some(chunk) = reader.next_chunk().unwrap() {
    println!("{} rows", chunk.len());
}
```

## Learn more

- [Avro files in the manual](https://pintaildb.github.io/pintaildb/data/excel-avro/#avro)
- [`DESIGN.md`](DESIGN.md): how files are decoded, and what each file does
