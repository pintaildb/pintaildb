# pintaildb-extension

Write extensions for PintailDB in safe Rust: new SQL functions, table functions, aggregates, `COPY` formats and
settings that a database loads with `LOAD`. It is part of [PintailDB](https://crates.io/crates/pintaildb), an
analytical SQL database that runs inside your program. PintailDB is a Rust port of [DuckDB](https://duckdb.org).

PintailDB has its own extension format: DuckDB extensions do not load in PintailDB, nor the other way round.

## Create an extension

```bash
cargo new --lib textstats
cd textstats
cargo add pintaildb-extension
```

Make it a shared library in `Cargo.toml`:

```toml
[lib]
crate-type = ["cdylib"]
```

And write `src/lib.rs`. This one adds `word_count(text)`:

```rust
use pintaildb_extension::{Chunk, ColumnMut, Extension, LogicalType, Result, Scalar};

fn init(ext: &mut Extension) -> Result<()> {
    ext.scalar(Scalar::new("word_count", vec![LogicalType::VARCHAR], LogicalType::BIGINT, word_count))
}

// Called with up to 2,048 rows at a time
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

## Build and load it

Build the library, then turn it into an extension file with `pintaildb-pack`. The library is `libtextstats.so` on
Linux, `libtextstats.dylib` on macOS and `textstats.dll` on Windows:

```bash
cargo install pintaildb-ext-host --bin pintaildb-pack
cargo build --release
pintaildb-pack target/release/libtextstats.so textstats.pintaildb_extension textstats 0.1.0
```

Load it from SQL, in any PintailDB client:

```sql
SET allow_unsigned_extensions = true;
LOAD 'textstats.pintaildb_extension';
SELECT word_count('the quick brown fox'); -- 4
```

An extension runs with the same rights as the program that loads it, so only load ones you trust.

To add a function to your own program only, you don't need an extension: see `pintaildb::udf` in
[`pintaildb`](https://crates.io/crates/pintaildb).

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Writing an extension](https://pintaildb.github.io/pintaildb/extensions/writing/)
- [An extension template](https://github.com/pintaildb/pintaildb-extension-template): a complete extension in a repository of its own, with tests and releases
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-extension)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
