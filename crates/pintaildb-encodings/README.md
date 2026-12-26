# pintaildb-encodings

Lets PintailDB read CSV files in hundreds of text encodings: the Windows code pages, Shift-JIS, EUC-KR, GBK, Big5,
KOI8-R and more. UTF-8, UTF-16 and Latin-1 work without it.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. There is nothing to
install or load.

## Examples

### In SQL

Give the file's encoding with the `encoding` option of `read_csv`:

```sql
SELECT * FROM read_csv('japanese.csv', encoding = 'shift_jis');

-- Convert a file to UTF-8
COPY (SELECT * FROM read_csv('old.csv', encoding = 'windows-1252')) TO 'new.csv';
```

### In Rust

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    std::fs::write("japanese.csv", b"word,meaning\n\x93\xfa\x96\x7b,Japan\n").unwrap();

    let mut con = Database::open_in_memory()?.connect()?;
    let result = con.query("SELECT word FROM read_csv('japanese.csv', encoding = 'shift_jis')")?;
    assert_eq!(result.value(0, 0), Value::varchar("日本"));
    Ok(())
}
```

## Learn more

- [Text encodings in the manual](https://pintaildb.github.io/pintaildb/extensions/built-in/#text-encodings)
- [`DESIGN.md`](DESIGN.md): how a file is decoded, how to add an encoding, and what each file does
