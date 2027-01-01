# pintaildb-sqlite

Reads SQLite database files with SQL. It never writes them, and needs no SQLite library.

## Do you need this crate?

To query SQLite files, no: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package.

## What it adds

| SQL | What it does |
|---|---|
| `ATTACH 'app.db' (TYPE sqlite)` | makes the tables of the file available, read-only |
| `sqlite_scan('app.db', 'users')` | reads one table |
| `all_varchar = true`, `ALL_VARCHAR` | reads every column as text |

## Example

```sql
ATTACH 'app.db' AS app (TYPE sqlite);
SELECT count(*) FROM app.users;
SELECT * FROM sqlite_scan('app.db', 'users');
```

## Learn more

- [SQLite databases in the manual](https://pintaildb.github.io/pintaildb/data/sqlite/)
- [`DESIGN.md`](DESIGN.md): how files are read, and what each file does
