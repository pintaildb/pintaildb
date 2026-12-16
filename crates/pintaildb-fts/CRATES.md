# pintaildb-fts

Adds full-text search: index the text of a table, search it for words, and rank the rows with BM25. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## What it adds

- `PRAGMA create_fts_index` and `PRAGMA drop_fts_index`
- `match_bm25(id, query)`, the score of a row, or NULL when it does not match
- `stem(word, stemmer)`, with stemmers for many languages

## Example

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE articles (id INTEGER, body VARCHAR)")?;
    con.query("INSERT INTO articles VALUES (1, 'Foxes are running'), (2, 'Roses bloom early')")?;
    con.query("PRAGMA create_fts_index('articles', 'id', 'body')")?;

    // "run" also finds "running"
    let result = con.query(
        "SELECT id FROM articles WHERE fts_main_articles.match_bm25(id, 'run') IS NOT NULL",
    )?;
    assert_eq!(result.value(0, 0), Value::integer(1));
    Ok(())
}
```

The index is a snapshot of the table. Create it with `incremental = true` to keep it up to date as rows change.

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Full-text search](https://pintaildb.github.io/pintaildb/extensions/built-in/#full-text-search)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-fts)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE). The stemmers come from
[Snowball](https://snowballstem.org), under the licence in `src/snowball/LICENSE`.
