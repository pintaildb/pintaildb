# pintaildb-fts

Adds full-text search to PintailDB: index the text of a table, search it for words, and rank the rows by how well they
match (BM25).

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. There is nothing to
install or load.

## What it adds

| SQL | What it does |
|---|---|
| `PRAGMA create_fts_index('table', 'id', 'column', ...)` | indexes text columns of a table |
| `fts_main_table.match_bm25(id, 'words')` | the score of a row, or NULL when it does not match |
| `PRAGMA drop_fts_index('table')` | removes the index |
| `stem(word, 'english')` | the stem of a word, in many languages |

## Examples

### In SQL

```sql
CREATE TABLE articles (id INTEGER, title VARCHAR, body VARCHAR);
INSERT INTO articles VALUES
    (1, 'Running wild', 'Foxes and dogs are running through the fields'),
    (2, 'Garden notes', 'The roses are blooming early this year');
PRAGMA create_fts_index('articles', 'id', 'title', 'body');

-- "fox" also finds "Foxes"; the best match comes first
SELECT title, fts_main_articles.match_bm25(id, 'fox') AS score
FROM articles
WHERE score IS NOT NULL
ORDER BY score DESC;

SELECT stem('running', 'english');  -- run
```

The index is a snapshot of the table. Create it with `incremental = true` to keep it up to date as rows change; the id
column must then be `NOT NULL`.

### In Rust

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE notes (id INTEGER, body VARCHAR)")?;
    con.query("INSERT INTO notes VALUES (1, 'Foxes are running'), (2, 'Roses bloom early')")?;
    con.query("PRAGMA create_fts_index('notes', 'id', 'body')")?;

    let result = con.query("SELECT id FROM notes WHERE fts_main_notes.match_bm25(id, 'run') IS NOT NULL")?;
    assert_eq!(result.value(0, 0), Value::integer(1));
    Ok(())
}
```

## Learn more

- [Full-text search in the manual](https://pintaildb.github.io/pintaildb/extensions/built-in/#full-text-search), with
  the options of indexes and searches
- [API documentation](https://docs.rs/pintaildb-fts)

The stemmers come from [Snowball](https://snowballstem.org), under the licence in
[`src/snowball/LICENSE`](src/snowball/LICENSE).
