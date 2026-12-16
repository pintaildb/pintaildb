# Tutorial: a file format extension

This tutorial builds an extension that teaches PintailDB a new file format. At the end you can query a file by
its name, load it into a table with `COPY ... FROM` and write one with `COPY ... TO`, as you can with CSV or
Excel files. PintailDB's own Excel support is built from the same parts, and the last section shows how they
match up.

The format is [LTSV](http://ltsv.org/), *labeled tab-separated values*, which some web servers write their logs
in. Each line is a row, and each field has its name in front of it. A field can be missing from a line.

Read [Writing an extension](writing.md) first, at least up to [Load it](writing.md#load-it): it covers the tools
this page uses, `cargo`, `pintaildb-pack` and `LOAD`.

## Create the project

```bash
cargo new --lib ltsv
cd ltsv
```

Make `Cargo.toml` look like this:

```toml
[package]
name = "ltsv"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
pintaildb-extension = "0.1"
```

You also need a file to read. This command writes a small log, `access.ltsv`, with three requests:

```bash
printf 'time:2026-12-01 09:15:02\thost:10.0.0.7\tpath:/\tstatus:200\tms:12
time:2026-12-01 09:15:04\thost:10.0.0.9\tpath:/login\tstatus:302\tms:31\tuser:ada
time:2026-12-01 09:15:09\thost:10.0.0.7\tpath:/report\tstatus:500\tms:840\n' > access.ltsv
```

Only the second line has a `user`.

## Step 1: read the file

Reading a file is the job of a [table function](writing.md#table-functions). `read_ltsv(path)` opens the file
twice: once when the query is bound, to find the names of the columns, and once to read the rows.

Replace `src/lib.rs` with this:

```rust
use std::collections::HashMap;
use std::io::{BufRead, BufReader};

use pintaildb_extension::{
    ChunkMut, Error, ErrorKind, Extension, InputFile, LogicalType, OwnedColumn, Result, Table, TableBindInput,
    TableBinding, TableFunction, TableRun, TableScan, cast_into,
};

fn init(ext: &mut Extension) -> Result<()> {
    ext.table(read_ltsv())?;
    Ok(())
}

pintaildb_extension::export_extension!(name: "ltsv", version: "0.1.0", init: init);

fn read_ltsv() -> Table {
    Table::new("read_ltsv", vec![LogicalType::VARCHAR], ReadLtsv)
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}

/// The `label:value` fields of a line.
fn fields(line: &str) -> impl Iterator<Item = (&str, &str)> {
    line.split('\t').filter_map(|field| field.split_once(':'))
}
```

`split_once` splits at the first colon only, so a value such as `09:15:02` keeps its own.

Next, the bind. Add this below:

```rust
struct ReadLtsv;

impl TableFunction for ReadLtsv {
    fn bind(&self, input: &TableBindInput) -> Result<TableBinding> {
        let path = input.parameters[0].try_to_string()?;
        let (names, types) = if input.expected_names.is_empty() {
            let names = labels(&path)?;
            let types = vec![LogicalType::VARCHAR; names.len()];
            (names, types)
        } else {
            // COPY ... FROM: the columns of the table it fills
            (input.expected_names.clone(), input.expected_types.clone())
        };
        Ok(TableBinding {
            names: names.clone(),
            types,
            cardinality: None,
            scan: Box::new(LtsvScan { path, names }),
        })
    }
}

/// The labels of a file, in the order they first appear.
fn labels(path: &str) -> Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    for line in BufReader::new(InputFile::open(path)?).lines() {
        for (label, _) in fields(&line.map_err(io_error)?) {
            if !names.iter().any(|name| name == label) {
                names.push(label.to_string());
            }
        }
    }
    if names.is_empty() {
        return Err(Error::new(ErrorKind::InvalidInput, format!("read_ltsv: no fields in \"{path}\"")));
    }
    Ok(names)
}
```

- In a query, the columns are the labels in the file, all of type `VARCHAR`. The `else` branch is for step 3.
- `InputFile` opens the file through PintailDB rather than with `std::fs`, so paths such as `https://` and
  `s3://` work too. It implements `Read`, so `BufReader` and `lines()` work on it.

Last, the scan. Add this below:

```rust
struct LtsvScan {
    path: String,
    names: Vec<String>,
}

impl TableScan for LtsvScan {
    fn init(&self, _column_ids: &[usize]) -> Result<Box<dyn TableRun>> {
        let columns = self.names.iter().enumerate().map(|(i, name)| (name.clone(), i)).collect();
        Ok(Box::new(LtsvRun { lines: BufReader::new(InputFile::open(&self.path)?).lines(), columns }))
    }
}

struct LtsvRun {
    lines: std::io::Lines<BufReader<InputFile>>,
    columns: HashMap<String, usize>,
}

impl TableRun for LtsvRun {
    fn next(&mut self, output: &mut ChunkMut<'_>) -> Result<()> {
        // the text of each column, row by row; a label the line does not have is NULL
        let mut text: Vec<Vec<Option<String>>> = vec![Vec::new(); self.columns.len()];
        let mut rows = 0;
        while rows < output.capacity() {
            let Some(line) = self.lines.next() else { break };
            for column in &mut text {
                column.push(None);
            }
            for (label, value) in fields(&line.map_err(io_error)?) {
                if let Some(&column) = self.columns.get(label) {
                    text[column][rows] = Some(value.to_string());
                }
            }
            rows += 1;
        }
        for (column, values) in output.columns_mut().iter_mut().zip(&text) {
            let mut strings = OwnedColumn::new(&LogicalType::VARCHAR, rows.max(1))?;
            strings.writer()?.set_strs(0, values.iter().map(|v| v.as_deref().map(str::as_bytes)));
            cast_into(&strings.column()?, column, rows, false)?;
        }
        output.set_len(rows);
        Ok(())
    }
}
```

`next` collects up to one chunk of lines, then writes each column in one go: the text goes into a `VARCHAR`
column of its own, and `cast_into` converts that to the type of the output column. Here that is `VARCHAR` too;
in step 3 it will be the types of a table.

Build the extension, pack it and start a shell:

```bash
cargo build --release
pintaildb-pack target/release/libltsv.dylib ltsv.pintaildb_extension ltsv 0.1.0
pintaildb -unsigned
```

On Linux the library is `target/release/libltsv.so`, on Windows `target/release/ltsv.dll`.

```sql,no-run
LOAD 'ltsv.pintaildb_extension';
SELECT * FROM read_ltsv('access.ltsv');
```

```text,no-check
┌─────────────────────┬──────────┬─────────┬─────────┬─────────┬─────────┐
│        time         │   host   │  path   │ status  │   ms    │  user   │
│       varchar       │ varchar  │ varchar │ varchar │ varchar │ varchar │
├─────────────────────┼──────────┼─────────┼─────────┼─────────┼─────────┤
│ 2026-12-01 09:15:02 │ 10.0.0.7 │ /       │ 200     │ 12      │ NULL    │
│ 2026-12-01 09:15:04 │ 10.0.0.9 │ /login  │ 302     │ 31      │ ada     │
│ 2026-12-01 09:15:09 │ 10.0.0.7 │ /report │ 500     │ 840     │ NULL    │
└─────────────────────┴──────────┴─────────┴─────────┴─────────┴─────────┘
```

After each of the next steps, build and pack again, and start a new shell: a shell keeps the version it loaded
first.

## Step 2: query the file by its name

A *replacement scan* lets a file name stand for a table. PintailDB calls it with each table name it does not
know, and it answers with the table function to use instead, or `None` for a name that is not its own.

Add `Replacement` and `Value` to the `use pintaildb_extension::{...}` list, and this function at the end of the
file:

```rust
fn ltsv_file(name: &str) -> Option<Result<Replacement>> {
    name.to_lowercase().ends_with(".ltsv").then(|| {
        Ok(Replacement { function: "read_ltsv".into(), parameters: vec![Value::varchar(name)] })
    })
}
```

Then register it in `init`:

```rust
fn init(ext: &mut Extension) -> Result<()> {
    ext.table(read_ltsv())?;
    ext.replacement_scan(ltsv_file)?;
    Ok(())
}
```

Now the file name is enough:

```sql,no-run
LOAD 'ltsv.pintaildb_extension';
SELECT path, ms::INTEGER AS ms FROM 'access.ltsv' WHERE status = '500';
```

```text,no-check
┌─────────┬───────┐
│  path   │  ms   │
│ varchar │ int32 │
├─────────┼───────┤
│ /report │   840 │
└─────────┴───────┘
```

## Step 3: load the file into a table

`COPY ... FROM` needs a *copy format*, and a format reads with a table function. You have one already, so add
`Copy` to the `use` list and register the format in `init`:

```rust
fn init(ext: &mut Extension) -> Result<()> {
    ext.table(read_ltsv())?;
    ext.replacement_scan(ltsv_file)?;
    ext.copy(Copy::new("ltsv").from(read_ltsv()))?;
    Ok(())
}
```

For a `COPY`, the bind gets the columns of the table in `expected_names` and `expected_types`. That is the
`else` branch from step 1: the function returns the table's columns instead of the file's, finds each one by its
label, and `cast_into` turns the text into the column's type.

```sql,no-run
LOAD 'ltsv.pintaildb_extension';
CREATE TABLE requests (
    time TIMESTAMP,
    host VARCHAR,
    path VARCHAR,
    status INTEGER,
    ms INTEGER,
    "user" VARCHAR
);
COPY requests FROM 'access.ltsv' (FORMAT ltsv);
SELECT host, count(*) AS requests, max(ms) AS slowest
FROM requests
GROUP BY host
ORDER BY host;
```

```text,no-check
┌──────────┬──────────┬─────────┐
│   host   │ requests │ slowest │
│ varchar  │  int64   │  int32  │
├──────────┼──────────┼─────────┤
│ 10.0.0.7 │        2 │     840 │
│ 10.0.0.9 │        1 │      31 │
└──────────┴──────────┴─────────┘
```

A value that does not fit its column stops the `COPY` with a conversion error.

## Step 4: write the format

Writing has three parts, each a trait:

- **`CopyTo::bind`** runs when the statement is bound. It gets the names and types of the columns and the
  options in the parentheses, and checks them.
- **`CopyToBound::init`** creates the file.
- **`CopyToSink::sink`** writes a chunk of rows, and **`finalize`** completes the file after the last one.

Add `Chunk`, `CopyTo`, `CopyToBindInput`, `CopyToBound`, `CopyToSink`, `OutputFile` and `cast` to the `use` list,
change the second line of the file to `use std::io::{BufRead, BufReader, Write};`, and add this at the end:

```rust
struct WriteLtsv;

impl CopyTo for WriteLtsv {
    fn bind(&self, input: &CopyToBindInput) -> Result<Box<dyn CopyToBound>> {
        if let Some((option, _)) = input.options.first() {
            return Err(Error::new(ErrorKind::Binder, format!("COPY TO ltsv has no option \"{option}\"")));
        }
        Ok(Box::new(BoundWrite { names: input.names.clone() }))
    }
}

struct BoundWrite {
    names: Vec<String>,
}

impl CopyToBound for BoundWrite {
    fn init(&self, path: &str) -> Result<Box<dyn CopyToSink>> {
        Ok(Box::new(LtsvSink { names: self.names.clone(), file: OutputFile::create(path)? }))
    }
}

struct LtsvSink {
    names: Vec<String>,
    file: OutputFile,
}

impl CopyToSink for LtsvSink {
    fn sink(&mut self, chunk: &Chunk<'_>) -> Result<()> {
        let columns = chunk
            .columns()
            .iter()
            .map(|column| cast(column, chunk.len(), &LogicalType::VARCHAR, false))
            .collect::<Result<Vec<_>>>()?;
        let columns = columns.iter().map(OwnedColumn::column).collect::<Result<Vec<_>>>()?;
        let mut lines = String::new();
        for row in 0..chunk.len() {
            let mut separator = "";
            for (name, column) in self.names.iter().zip(&columns) {
                let Some(value) = column.text_at(row) else { continue };
                if value.contains(['\t', '\n']) {
                    let message = format!("COPY TO ltsv: a value of \"{name}\" has a tab or a line break");
                    return Err(Error::new(ErrorKind::InvalidInput, message));
                }
                lines.push_str(separator);
                lines.push_str(name);
                lines.push(':');
                lines.push_str(value);
                separator = "\t";
            }
            lines.push('\n');
        }
        self.file.write_all(lines.as_bytes()).map_err(io_error)
    }

    fn finalize(&mut self) -> Result<()> {
        self.file.finish()
    }
}
```

This is reading in reverse. `cast` turns each column of the chunk into text, whatever its type, and the loop
writes the rows. A NULL is left out of its line. LTSV has no way to escape a tab or a line break, so a value
with one is an error rather than a broken file.

Give the writer to the format in `init`:

```rust
fn init(ext: &mut Extension) -> Result<()> {
    ext.table(read_ltsv())?;
    ext.replacement_scan(ltsv_file)?;
    ext.copy(Copy::new("ltsv").from(read_ltsv()).to(WriteLtsv))?;
    Ok(())
}
```

```sql,no-run
LOAD 'ltsv.pintaildb_extension';
CREATE TABLE requests (
    time TIMESTAMP,
    host VARCHAR,
    path VARCHAR,
    status INTEGER,
    ms INTEGER,
    "user" VARCHAR
);
COPY requests FROM 'access.ltsv' (FORMAT ltsv);
COPY (SELECT time, path, ms FROM requests WHERE status <> 200)
TO 'problems.ltsv' (FORMAT ltsv);
FROM 'problems.ltsv';
```

```text,no-check
┌─────────────────────┬─────────┬─────────┐
│        time         │  path   │   ms    │
│       varchar       │ varchar │ varchar │
├─────────────────────┼─────────┼─────────┤
│ 2026-12-01 09:15:04 │ /login  │ 31      │
│ 2026-12-01 09:15:09 │ /report │ 840     │
└─────────────────────┴─────────┴─────────┘
```

That is a complete file format in about 170 lines.

## A real example: Excel

PintailDB's [Excel support](../data/excel-avro.md#excel) is an extension written with the same SDK. Its code is
in [`crates/pintaildb-excel`](https://github.com/pintaildb/pintaildb/tree/main/crates/pintaildb-excel), and its `init`,
in `src/lib.rs`, registers the same three things, and the function `text` besides:

| In this tutorial | In the Excel extension | File |
|---|---|---|
| `read_ltsv` | `read_xlsx` | `src/read.rs` |
| `ltsv_file` | the replacement scan for `.xlsx` | `src/lib.rs` |
| `WriteLtsv` | `WriteXlsx`, for `COPY ... TO` | `src/copy.rs` |

It is a good place to look for what this tutorial leaves out:

- **Options.** `read_xlsx` takes named parameters such as `sheet` and `range`, added with `Table::named`.
- **Column types.** It picks a type for each column from the first row of data, where `read_ltsv` makes every
  column `VARCHAR`.
- **Bad values.** With `ignore_errors`, a cell that does not convert becomes NULL instead of an error.

Excel is compiled into PintailDB, so you never need to load it. The same code also builds as an extension file,
from the small crate [`extensions/excel`](https://github.com/pintaildb/pintaildb/tree/main/extensions/excel). To try
that, in a checkout of the repository:

```bash
cargo build --release -p pintaildb-ext-excel
pintaildb-pack target/release/libpintaildb_ext_excel.dylib excel.pintaildb_extension excel 0.1.0
pintaildb -unsigned -c "LOAD 'excel.pintaildb_extension'"
```
