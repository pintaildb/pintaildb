# SQLite databases

PintailDB reads SQLite database files directly, without a copy and without SQLite installed. You can query
their tables, join them with your own, and load them into a PintailDB database. It never writes to them.

Version 0.4.3 doesn't have this yet; it comes with a later version.

The examples use a small SQLite file, made with Python:

```bash,run
python3 -c "
import sqlite3
sqlite3.connect('shop.db').executescript('''
CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, price REAL, added DATE);
INSERT INTO items VALUES (1, 'pen', 1.5, '2024-03-01'), (2, 'notebook', 4.25, '2024-03-02');
CREATE TABLE sales(item INTEGER, amount INTEGER);
INSERT INTO sales VALUES (1, 10), (2, 3), (1, 5);
''')"
```

## Attach a database

`ATTACH` makes the tables of the file available under a name:

```sql
ATTACH 'shop.db' AS shop (TYPE sqlite);
SELECT name, sum(amount) AS sold
FROM shop.items JOIN shop.sales ON item = id
GROUP BY name ORDER BY sold DESC;
```

```text
┌──────────┬────────┐
│   name   │  sold  │
│ varchar  │ int128 │
├──────────┼────────┤
│ pen      │     15 │
│ notebook │      3 │
└──────────┴────────┘
```

`TYPE sqlite` can be left out for a local file, as SQLite files are recognized by how they start. The shell opens
one the same way: `pintaildb shop.db`.

Each table is a view that reads the file when you query it, so new rows show up at once. Tables that were
created after the `ATTACH` need a `DETACH` and a new `ATTACH`.

To copy a table into a PintailDB database, where queries on it are faster, create it from a query:

```sql
CREATE TABLE items AS FROM shop.items;
```

## Read one table

`sqlite_scan` reads a table without attaching the file:

```sql
SELECT * FROM sqlite_scan('shop.db', 'items');
```

```text
┌───────┬──────────┬────────┬────────────┐
│  id   │   name   │ price  │   added    │
│ int64 │ varchar  │ double │    date    │
├───────┼──────────┼────────┼────────────┤
│     1 │ pen      │    1.5 │ 2024-03-01 │
│     2 │ notebook │   4.25 │ 2024-03-02 │
└───────┴──────────┴────────┴────────────┘
```

## Types

The type of a column comes from the type it was declared with. The first line that fits counts:

| Declared type | Read as |
|---|---|
| contains `INT` | `BIGINT` |
| contains `CHAR`, `CLOB` or `TEXT` | `VARCHAR` |
| contains `BLOB`, or no type | `BLOB` |
| contains `REAL`, `FLOA`, `DOUB`, `DEC` or `NUM` | `DOUBLE` |
| starts with `BOOL` | `BOOLEAN` |
| `DATE` | `DATE` |
| starts with `DATETIME` or `TIMESTAMP` | `TIMESTAMP` |
| anything else | `VARCHAR` |

`DECIMAL` and `NUMERIC` columns are read as `DOUBLE`, since SQLite stores their fractions as floating point
numbers. Integers above 2^53 in such a column lose their last digits.

SQLite lets a column hold values of other types than its own. If a row has one, such as a text in an
`INTEGER` column, the query fails and names the column and the value. The same goes for dates stored as numbers,
since these can be seconds, milliseconds or days. Read all columns as text then, and convert them yourself:

```sql
SELECT id::BIGINT AS id, price::DOUBLE AS price
FROM sqlite_scan('shop.db', 'items', all_varchar = true);
```

```text
┌───────┬────────┐
│  id   │ price  │
│ int64 │ double │
├───────┼────────┤
│     1 │    1.5 │
│     2 │   4.25 │
└───────┴────────┘
```

`ATTACH 'shop.db' AS shop (TYPE sqlite, ALL_VARCHAR)` does this for every table.

## While another program writes

You can read a database that another program has open. A query sees the transactions committed when it starts,
also those that are only in the write-ahead log (`shop.db-wal`) so far. Copy that file along with the
database if you move it.

PintailDB does not take SQLite's locks, so it doesn't hold up the other program. If that program changes the file in
the middle of a query, the query fails and asks you to run it again. Two tables in one query can come from
different moments if a transaction is committed between them.

One program can use SQLite and PintailDB on the same database, such as a Python script with `sqlite3` and `pintaildb`.
PintailDB then keeps the file open until the program ends, because SQLite loses its locks when the file is closed in the
same process. Don't read or copy the database file itself in that program while SQLite has a transaction open, for
example with `read_blob`: that does close it, and another program could then write at the same time and damage the
database.

## With file access turned off

With `enable_external_access` off, SQLite files are refused like other files. This includes a database that was
attached before, since each query on it reads the file. To keep one readable, on a server for example, allow its path
first. An attached database needs its full path there, however `ATTACH` wrote it:

```sql,no-run
ATTACH '/srv/data/shop.db' AS shop (TYPE sqlite);
SET allowed_paths = ['/srv/data/shop.db'];
SET enable_external_access = false;
SELECT count(*) FROM shop.items;
```

Its write-ahead log is read along with it and needs no entry of its own.

`allowed_paths` lets queries write to a file as well as read it: `COPY ... TO 'shop.db'` would replace the database. Let
PintailDB run as a system user that may only read the file if others can send it queries.

`pintaildb -safe shop.db` turns file access off after opening the database, so its tables are refused too.

## What is not read

- **Views, virtual tables** (such as FTS5 and R-Tree) **and triggers.** They are not listed.
- **Virtual generated columns**, which are not stored in the file. `STORED` ones are read.
- **Encrypted databases**, such as those of SQLCipher.

Indexes are not used: a query reads the whole table, but only decodes the columns it needs. One thread reads a table,
so copy large tables into a PintailDB database if you query them often.
