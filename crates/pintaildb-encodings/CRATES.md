# pintaildb-encodings

Reads CSV files in hundreds of text encodings: the Windows code pages, Shift-JIS, EUC-KR, GBK, Big5, KOI8-R and more.
UTF-8, UTF-16 and Latin-1 work without it. It is part of [PintailDB](https://crates.io/crates/pintaildb), an
analytical SQL database that runs inside your program. PintailDB is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## Example

Give the file's encoding with the `encoding` option:

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    std::fs::write("japanese.csv", b"word,meaning\n\x93\xfa\x96\x7b,Japan\n").unwrap();

    let mut con = Database::open_in_memory()?.connect()?;
    let result = con.query("SELECT word FROM read_csv('japanese.csv', encoding := 'shift_jis')")?;
    assert_eq!(result.value(0, 0), Value::varchar("日本"));
    Ok(())
}
```

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Text encodings](https://pintaildb.github.io/pintaildb/extensions/built-in/#text-encodings)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-encodings)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
