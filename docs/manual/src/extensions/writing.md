# Writing an extension

An extension adds features to PintailDB without changing PintailDB itself: new scalar functions, table
functions, aggregates, `COPY` formats, settings, and *replacement scans* that let a file name stand for a
table. It is a shared library, written in Rust with PintailDB's extension SDK, that the database loads with
`LOAD`.

This page builds a small extension step by step, `textstats`, then covers each kind of thing an extension
can add. You need Rust 1.95 or newer and a PintailDB shell to load the result in.

To start from a complete project instead, use the [extension template](https://github.com/pintaildb/pintaildb-extension-template) on GitHub. It is `textstats`
in a repository of its own, with a scalar function, a table function and an aggregate, a test, and
workflows that test it on each push and release it for each platform. Click **Use this template** to copy it.

PintailDB extensions use PintailDB's own binary interface. Extensions built for other databases do not load
in PintailDB, and PintailDB extensions do not load elsewhere.

## Create the project

An extension is a Rust library crate of type `cdylib`, which depends on the SDK crate `pintaildb-extension`:

```bash
cargo new --lib textstats
cd textstats
```

Make `Cargo.toml` look like this:

```toml
[package]
name = "textstats"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
pintaildb-extension = "0.1"
```

The SDK, [`pintaildb-extension`](https://crates.io/crates/pintaildb-extension), comes from crates.io, so your
extension can live in a repository of its own. `cargo add pintaildb-extension` adds the same line. To build
against PintailDB's newest unreleased code instead, use
`pintaildb-extension = { git = "https://github.com/pintaildb/pintaildb" }`.

## A first function

Replace `src/lib.rs` with this. It adds one scalar function, `word_count(text)`, which counts the words in a
string:

```rust
use pintaildb_extension::{Chunk, ColumnMut, Extension, LogicalType, Result, Scalar};

fn init(ext: &mut Extension) -> Result<()> {
    ext.scalar(Scalar::new(
        "word_count",
        vec![LogicalType::VARCHAR],
        LogicalType::BIGINT,
        word_count,
    ))
}

fn word_count(args: &Chunk<'_>, out: &mut ColumnMut<'_>) -> Result<()> {
    let text = args.column(0);
    for row in 0..args.len() {
        match text.text_at(row) {
            Some(s) => out.data_mut::<i64>()[row] = s.split_whitespace().count() as i64,
            None => out.set_null(row, true),
        }
    }
    Ok(())
}

pintaildb_extension::export_extension!(name: "textstats", version: "0.1.0", init: init);
```

There are three parts:

- **`init`** runs when the extension is loaded. It registers what the extension adds, here one scalar
  function with its name, the types of its arguments, and the type of its result.
- **`word_count`** does the work. PintailDB calls it with a *chunk* of up to 2,048 rows at a time, not once
  per row: `args.column(0)` is the first argument for every row of the chunk, and `out` is where the results
  go, one per row.
- **`export_extension!`** exports the library's entry point, with the extension's name and version.

The extension has no `unsafe` code: the SDK holds all of it.

## Build and pack it

Build the library in release mode:

```bash
cargo build --release
```

That gives `target/release/libtextstats.dylib` on macOS, `libtextstats.so` on Linux, or `textstats.dll` on
Windows. PintailDB loads a library only once it has a short footer that names the extension, its version, the
platform it was built for and the interface version. The tool `pintaildb-pack` adds the footer. Install it from
crates.io once:

```bash
cargo install pintaildb-ext-host --bin pintaildb-pack
```

Then pack the library, with the same name and version as in `export_extension!`:

```bash
pintaildb-pack target/release/libtextstats.dylib textstats.pintaildb_extension textstats 0.1.0
```

The result, `textstats.pintaildb_extension`, is the file to load and to share with others on the same platform.

## Load it

The file you just packed is not signed, and PintailDB refuses unsigned extensions unless you allow them.
Start the shell with `-unsigned`, or run `SET allow_unsigned_extensions = true` before loading. Then `LOAD`
the file by its path:

```bash
pintaildb -unsigned
```

```sql,no-run
LOAD 'textstats.pintaildb_extension';
SELECT s, word_count(s) AS words
FROM (VALUES ('the quick brown fox'), (NULL), ('  spaced   out  ')) t(s);
```

```text,no-check
┌─────────────────────┬───────┐
│          s          │ words │
│       varchar       │ int64 │
├─────────────────────┼───────┤
│ the quick brown fox │     4 │
│ NULL                │  NULL │
│   spaced   out      │     2 │
└─────────────────────┴───────┘
```

Only allow unsigned extensions that you built yourself or trust: an extension runs with the same rights as
the program that loads it. A signed extension loads without this setting, for users who trust its key: see
[Sign it](#sign-it).

Some things to know about loading:

- `LOAD` checks the footer before it runs any code: the platform and the interface version must match the
  shell's, and the name in the footer must be the name in `export_extension!`. A mismatch is an error that
  says which.
- An extension is loaded once per process and stays loaded. Loading it again does nothing, so to try a new
  build, start a new shell.
- From Python, Rust, C or the server, run the same two statements, `SET allow_unsigned_extensions = true`
  and `LOAD`, on a connection.

## Share it

An extension file is native code, so it loads only on the platform it was built for, and you share one file
for each platform. Build each one on that platform, since `pintaildb-pack` writes the platform it runs on
into the footer, and give the files names that say which is which. Users download the one for their system
and `LOAD` it by its path.

The [extension template](https://github.com/pintaildb/pintaildb-extension-template) does this with GitHub Actions: pushing a tag such as `v0.1.0` builds the
extension for Linux, macOS and Windows and attaches the files to a release, as in
[its first release](https://github.com/pintaildb/pintaildb-extension-template/releases/tag/v0.1.0).

## Sign it

A signature lets users load your extension without allowing unsigned extensions, and tells them that the file
is the one you built: changing any byte of a signed file makes `LOAD` refuse it. Signatures are ed25519, made
with a key pair that you keep.

Make a key pair once. `pintaildb-pack keygen` writes the private key to a file and prints the public key:

```bash
pintaildb-pack keygen textstats.key
```

```text,no-check
3f9c1a0e5b7d24c8e6a1f0b9d3c2e4a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d
```

Keep the private key secret and out of your repository; in a release workflow, keep it in a secret of the CI
service. A key made with `openssl genpkey -algorithm ed25519 -out textstats.key` works too, and
`pintaildb-pack pubkey textstats.key` prints its public key.

Sign while packing with `--sign`, or sign a file you packed already:

```bash
pintaildb-pack target/release/libtextstats.dylib textstats.pintaildb_extension textstats 0.1.0 --sign textstats.key
pintaildb-pack sign textstats.pintaildb_extension textstats.key
```

`pintaildb-pack info` shows a file's name, version, platform and signature:

```bash
pintaildb-pack info textstats.pintaildb_extension
```

```text,no-check
name:        textstats
version:     0.1.0
platform:    osx_arm64
abi version: 1.0
signature:   valid, by the key 3f9c1a0e5b7d24c8e6a1f0b9d3c2e4a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d
```

Publish the public key where users find it, such as your README. A user who trusts it adds it to the setting
`trusted_extension_keys`, and then loads the file with no `-unsigned`:

```sql,no-run
SET trusted_extension_keys = ['3f9c1a0e5b7d24c8e6a1f0b9d3c2e4a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4d'];
LOAD 'textstats.pintaildb_extension';
```

How `LOAD` treats a file:

| The file | Unsigned extensions not allowed (the default) | `allow_unsigned_extensions` on |
|---|---|---|
| signed by a key in `trusted_extension_keys` | loads | loads |
| signed by another key | refused, with the key named | loads |
| not signed | refused | loads |
| signed, but changed after it was signed | refused | refused |

A signature says who built a file, not that its code is safe: trust a key only as far as you trust its owner.
PintailDB loads a signed file from a private copy of the bytes it checked, so the file cannot be swapped
between the check and the load.

## Columns and types

A function sees its arguments as a `Chunk`: `args.len()` rows, and `args.column(i)` for argument `i`. A
`Column` reads one argument for every row of the chunk; a `ColumnMut` writes the result.

**Numbers and other fixed-size values** are read with `data::<T>()`, a slice of the column's values, and
written with `data_mut::<T>()`. The slice is indexed by `column.index(row)`, not by `row` itself: a column
may hold a single value for every row (a constant argument), or only some of its values in a different
order, and `index` maps a row to its value.

```rust
let values = column.data::<f64>();
let value = values[column.index(row)];
```

| SQL type | Rust type `T` |
|---|---|
| `BOOLEAN` | `bool` |
| `TINYINT`, `SMALLINT`, `INTEGER`, `BIGINT`, `HUGEINT` | `i8`, `i16`, `i32`, `i64`, `i128` |
| `UTINYINT` ... `UHUGEINT` | `u8` ... `u128` |
| `FLOAT`, `DOUBLE` | `f32`, `f64` |
| `DATE` | `Date` (days since 1970-01-01) |
| `TIME` | `Time` (microseconds since midnight) |
| `TIMESTAMP` | `Timestamp` (microseconds since 1970-01-01) |
| `INTERVAL` | `Interval` |

**Text and blobs** are read with `text_at(row)` (a `&str`, for `VARCHAR`) or `str_at(row)` (the bytes),
and written with `set_str(row, bytes)` or, for many rows at once, `set_strs(first_row, values)`. Both readers
give `None` for a NULL.

**NULLs** are your function's to handle. `column.is_valid(row)` says whether a row's value is NULL, and
`out.set_null(row, true)` makes a result NULL. A row you neither write nor set to NULL is left with
whatever its slot held, so always do one or the other. PintailDB does skip your function when an argument is
a NULL constant, as in `word_count(NULL)`, and returns NULL; register the function with
`.special_null_handling()` to be called in that case too.

**Lists, structs and arrays** are read with `child(i)`, the column of a struct's field or a list's elements,
and written with `child_mut`, `list_reserve` and `set_list_size`. `get_value(row)` and
`set_value(row, value)` read and write any type as a `Value`; they are simple but slow, so use them for
single values, not for every row.

## Errors and panics

Return an `Err` to fail the query with a message:

```rust
use pintaildb_extension::{Error, ErrorKind};

return Err(Error::new(ErrorKind::InvalidInput, "countdown: step must be positive"));
```

The query stops with `Invalid Input Error: countdown: step must be positive`. The `ErrorKind` sets the
first words of the message: `InvalidInput`, `OutOfRange`, `Conversion`, `Io`, `NotImplemented` and the
others of PintailDB's own errors.

A panic in an extension does not crash the database. The SDK catches it, and the query fails with
`INTERNAL Error: the extension panicked: ...`. The session goes on. This needs the default
`panic = "unwind"`; do not set `panic = "abort"` in the extension's `Cargo.toml`.

## Settings, and a bind for each call

An extension can add settings, which users change with `SET` like any other. A function reads a setting when
a query using it is bound, by giving `Scalar::bind` a function that returns the function to run. Here
`greet(name)` starts with the word in the setting `greeting`:

```rust
use std::sync::Arc;
use pintaildb_extension::{Setting, Value, current_setting};

// in init:
ext.setting(Setting {
    name: "greeting".into(),
    description: "The word greet() starts with".into(),
    default_value: Value::varchar("Hello"),
    global_default: false,
})?;
ext.scalar(
    Scalar::new("greet", vec![LogicalType::VARCHAR], LogicalType::VARCHAR, greeter("Hello".into())).bind(|_| {
        let word = match current_setting("greeting")? {
            Some(value) if !value.is_null() => value.try_to_string()?,
            _ => "Hello".into(),
        };
        Ok(Arc::new(greeter(word)))
    }),
)?;

// outside init:
fn greeter(word: String) -> impl Fn(&Chunk<'_>, &mut ColumnMut<'_>) -> Result<()> + Send + Sync + 'static {
    move |args: &Chunk<'_>, out: &mut ColumnMut<'_>| {
        let names = args.column(0);
        let results: Vec<Option<String>> =
            (0..args.len()).map(|row| names.text_at(row).map(|name| format!("{word}, {name}!"))).collect();
        out.set_strs(0, results.iter().map(|s| s.as_deref().map(str::as_bytes)));
        Ok(())
    }
}
```

```sql,no-run
SELECT greet('Ada');
SET greeting = 'Hi';
SELECT greet('Ada'), current_setting('greeting');
```

```text,no-check
┌──────────────┐
│ greet('Ada') │
│   varchar    │
├──────────────┤
│ Hello, Ada!  │
└──────────────┘
┌──────────────┬─────────────────────────────┐
│ greet('Ada') │ current_setting('greeting') │
│   varchar    │           varchar           │
├──────────────┼─────────────────────────────┤
│ Hi, Ada!     │ Hi                          │
└──────────────┴─────────────────────────────┘
```

The bind also sees the types of the arguments and the value of each one that is a constant
(`ScalarBindInput`), so it can check them, or prepare work once per query rather than once per chunk.

A setting's type is the type of its `default_value`. With `global_default: true`, a `SET` without `SESSION`
or `GLOBAL` changes it for the whole database rather than the session. The setting shows in
`pintaildb_settings()` with its description.

Other options of `Scalar`: `.varargs(type)` accepts any number of further arguments of that type, and
`.volatile()` marks a function whose result can change between calls with the same arguments (such as a
random number), so PintailDB never computes it once and reuses it.

## Table functions

A table function returns rows, and is used in `FROM`. It has three parts, each a trait:

- **`TableFunction::bind`** runs when the query is bound. It reads the parameters, checks them, and returns
  the names and types of the columns, with a `TableScan`.
- **`TableScan::init`** starts a scan.
- **`TableRun::next`** fills the next chunk of rows, and sets how many with `set_len`. Setting no rows ends
  the scan.

`countdown(n, step := 1)` counts down from `n` to 0:

```rust
use pintaildb_extension::{ChunkMut, Error, ErrorKind, Table, TableBindInput, TableBinding, TableFunction,
                        TableRun, TableScan, Value};

// in init:
ext.table(Table::new("countdown", vec![LogicalType::BIGINT], Countdown).named("step", LogicalType::BIGINT))?;

// outside init:
struct Countdown;

struct CountdownScan {
    start: i64,
    step: i64,
}

struct CountdownRun {
    next: i64,
    step: i64,
}

impl TableFunction for Countdown {
    fn bind(&self, input: &TableBindInput) -> Result<TableBinding> {
        let start = input.parameters[0].as_i128().unwrap_or(0) as i64;
        let step = input.named("step").and_then(Value::as_i128).unwrap_or(1) as i64;
        if step <= 0 {
            return Err(Error::new(ErrorKind::InvalidInput, "countdown: step must be positive"));
        }
        Ok(TableBinding {
            names: vec!["n".into()],
            types: vec![LogicalType::BIGINT],
            cardinality: None,
            scan: Box::new(CountdownScan { start, step }),
        })
    }
}

impl TableScan for CountdownScan {
    fn init(&self, _column_ids: &[usize]) -> Result<Box<dyn TableRun>> {
        Ok(Box::new(CountdownRun { next: self.start, step: self.step }))
    }
}

impl TableRun for CountdownRun {
    fn next(&mut self, output: &mut ChunkMut<'_>) -> Result<()> {
        let capacity = output.capacity();
        let column = output.column_mut(0).data_mut::<i64>();
        let mut rows = 0;
        while self.next >= 0 && rows < capacity {
            column[rows] = self.next;
            self.next -= self.step;
            rows += 1;
        }
        output.set_len(rows);
        Ok(())
    }
}
```

```sql,no-run
SELECT * FROM countdown(10, step := 3);
```

```text,no-check
┌───────┐
│   n   │
│ int64 │
├───────┤
│    10 │
│     7 │
│     4 │
│     1 │
└───────┘
```

Two options help PintailDB plan queries over a table function:

- `cardinality: Some((rows, exact))` in the binding says how many rows the scan gives, or about how many
  with `exact` false. The optimizer uses it to order joins.
- `.projection_pushdown()` on the `Table` lets the scan fill only the columns the query reads: `init` then
  gets their numbers in `column_ids`, and `output.column_mut(i)` is the `i`th of those.

## Aggregates

An aggregate function keeps a *state* for each group and implements `AggregateFunction`:

- **`new_state`** makes the state of a new group.
- **`update`** adds a chunk of rows: row `i` belongs to the group whose state is `states[rows[i]]`.
- **`combine`** merges two states of the same group, from threads that worked on different parts of the
  data.
- **`finalize`** writes the result of each state.

`geo_mean(x)`, the geometric mean, keeps the sum of the logarithms and a count:

```rust
use pintaildb_extension::{Aggregate, AggregateFunction};

// in init:
ext.aggregate(Aggregate::new("geo_mean", vec![LogicalType::DOUBLE], LogicalType::DOUBLE, GeoMean))?;

// outside init:
struct GeoMean;

#[derive(Default)]
struct GeoMeanState {
    log_sum: f64,
    count: u64,
}

impl AggregateFunction for GeoMean {
    type State = GeoMeanState;

    fn new_state(&self) -> Result<GeoMeanState> {
        Ok(GeoMeanState::default())
    }

    fn update(&self, input: &Chunk<'_>, states: &mut [&mut GeoMeanState], rows: &[usize]) -> Result<()> {
        let column = input.column(0);
        let values = column.data::<f64>();
        for (row, &group) in rows.iter().enumerate().take(input.len()) {
            if column.is_valid(row) {
                let state = &mut states[group];
                state.log_sum += values[column.index(row)].ln();
                state.count += 1;
            }
        }
        Ok(())
    }

    fn combine(&self, source: &GeoMeanState, target: &mut GeoMeanState) -> Result<()> {
        target.log_sum += source.log_sum;
        target.count += source.count;
        Ok(())
    }

    fn finalize(&self, states: &[&GeoMeanState], result: &mut ColumnMut<'_>) -> Result<()> {
        for (row, state) in states.iter().enumerate() {
            if state.count == 0 {
                result.set_null(row, true);
            } else {
                result.data_mut::<f64>()[row] = (state.log_sum / state.count as f64).exp();
            }
        }
        Ok(())
    }
}
```

```sql,no-run
SELECT g, geo_mean(x)
FROM (VALUES (1, 2.0), (1, 8.0), (2, NULL)) t(g, x)
GROUP BY g
ORDER BY g;
```

```text,no-check
┌───────┬─────────────┐
│   g   │ geo_mean(x) │
│ int32 │   double    │
├───────┼─────────────┤
│     1 │         4.0 │
│     2 │        NULL │
└───────┴─────────────┘
```

The arguments are cast to the types the aggregate was registered with, so `geo_mean` also takes integers
and decimals.

## File formats

Three more kinds of registration let an extension read and write a file format of its own.
[Tutorial: a file format extension](file-format.md) builds one with all of them, step by step:

- **`Extension::copy(Copy)`** adds a `COPY` format: `COPY t TO 'f.ext' (FORMAT name)` calls your `CopyTo`,
  which gets the columns and the options of the statement, then the rows a chunk at a time. `Copy::from`
  names a table function that `COPY t FROM 'f.ext' (FORMAT name)` reads the file with.
- **`Extension::replacement_scan`** is called with each table name a query uses that is not a table. It can
  return a table function to read instead, so `SELECT * FROM 'data.ext'` reads the file.
- **`InputFile`**, **`OutputFile`** and **`glob`** open, create and list files through PintailDB, so your
  format reads from the same places the built-in ones do, including remote ones such as `s3://` paths when
  they are set up.

The `demo` extension in the PintailDB repository, [`extensions/demo`](https://github.com/pintaildb/pintaildb/tree/main/extensions/demo),
shows each of these: a binary format for every column type, with `COPY TO`, `COPY FROM`, a reading
function, and a replacement scan for file names that end in `.demo_bin`.

## Writing an extension in C

The SDK is the easy way to write an extension, but the interface underneath it is plain C, so an extension
can be written in any language that can export a C function. The header is
[`crates/pintaildb-extension-abi/include/pintaildb_extension.h`](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-extension-abi/include/pintaildb_extension.h)
in the repository. A library exports one function:

```c
bool pintaildb_extension_init(const pintaildb_ext_host_api *host, pintaildb_ext_info *info);
```

It checks the host's interface version, fills in its name, version and interface version in `info`, and
registers its functions through the `register_*` functions of `host`, which also has the functions to read
and write vectors. On failure it sets `info->error` and returns false. Pack the library with `pintaildb-pack`
as above.

## Versions

The interface has a version of its own, now 1.0, apart from PintailDB's. A PintailDB release loads extensions
built for the same major interface version and the same or an older minor version. Within a major version
the interface only grows, so an extension keeps loading in newer releases of PintailDB until the major
version changes; then it has to be built again.
