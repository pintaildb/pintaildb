# pintaildb-extension

The kit for writing PintailDB extensions in safe Rust. An extension adds SQL functions, table functions, aggregates,
`COPY` formats or settings, and any PintailDB client loads it from a file with `LOAD`.

## Do you need this crate?

Yes, to write an extension that others can load. To add a function to your own program only, you don't need an
extension: see `pintaildb::udf` in [`pintaildb`](../pintaildb/).

## Write an extension

**1. Make a library project.**

```bash
cargo new --lib textstats
cd textstats
cargo add pintaildb-extension
```

Add this to `Cargo.toml`, so that it builds a shared library:

```toml
[lib]
crate-type = ["cdylib"]
```

**2. Write `src/lib.rs`.** This one adds `word_count(text)`:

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

**3. Build it, and pack it** into an extension file with `pintaildb-pack`. The library is `libtextstats.so` on Linux,
`libtextstats.dylib` on macOS and `textstats.dll` on Windows:

```bash
cargo install pintaildb-ext-host --bin pintaildb-pack
cargo build --release
pintaildb-pack target/release/libtextstats.so textstats.pintaildb_extension textstats 0.1.0
```

**4. Load it** in any PintailDB client:

```sql
SET allow_unsigned_extensions = true;
LOAD 'textstats.pintaildb_extension';
SELECT word_count('the quick brown fox');  -- 4
```

An extension runs with the same rights as the program that loads it, so only load ones you trust.

## Learn more

- [Writing an extension](https://pintaildb.github.io/pintaildb/extensions/writing/): the full guide, with signing
- [An extension template](https://github.com/pintaildb/pintaildb-extension-template) to start from
- [`extensions/demo`](../../extensions/demo/): an extension in this repository that uses each kind of function
- [API documentation](https://docs.rs/pintaildb-extension)
- [`DESIGN.md`](DESIGN.md): what an extension can add, and what each file does
