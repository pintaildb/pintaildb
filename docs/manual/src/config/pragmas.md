# PRAGMA statements

A `PRAGMA` statement asks the database about itself (its tables, storage, version) or switches a feature on or
off. This page lists the forms of the statement and every pragma PintailDB has.

## Forms

A pragma is called by name, with arguments in parentheses if it takes any:

```sql,no-run
PRAGMA name;
PRAGMA name(argument, ...);
```

Most pragmas that return rows are also table functions named `pragma_` and the pragma's name, which can be used in
a query like any table: filtered, joined or with only some columns.

```sql,no-run
SELECT column, ... FROM pragma_name(argument, ...);
```

`PRAGMA name = value` sets a setting, like `SET name = value` (see [Settings](settings.md)). It is kept for older
scripts and logs a warning that it is deprecated; use `SET` instead.

Pragma names are not case sensitive. A name PintailDB does not know is an error:

```sql
PRAGMA no_such_pragma;
```

```text
Catalog Error: Pragma Function with name no_such_pragma does not exist!
```

The examples on this page use this table:

```sql
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    name VARCHAR NOT NULL,
    price DECIMAL(8, 2) DEFAULT 0
);
INSERT INTO items VALUES (1, 'pen', 1.50), (2, 'book', 12.00);
```

## Tables and columns

### table_info

`PRAGMA table_info('table')` lists the columns of a table or view: their position, name, type, whether they are
NOT NULL, their default and whether they are part of the primary key. The name can have a schema or database in
front (`'main.items'`). The table function is `pragma_table_info`.

```sql
PRAGMA table_info('items');
```

```text
┌───────┬─────────┬──────────────┬─────────┬────────────┬─────────┐
│  cid  │  name   │     type     │ notnull │ dflt_value │   pk    │
│ int32 │ varchar │   varchar    │ boolean │  varchar   │ boolean │
├───────┼─────────┼──────────────┼─────────┼────────────┼─────────┤
│     0 │ id      │ INTEGER      │ true    │ NULL       │ true    │
│     1 │ name    │ VARCHAR      │ true    │ NULL       │ false   │
│     2 │ price   │ DECIMAL(8,2) │ false   │ 0          │ false   │
└───────┴─────────┴──────────────┴─────────┴────────────┴─────────┘
```

```sql
SELECT name, type FROM pragma_table_info('items') WHERE NOT pk;
```

```text
┌─────────┬──────────────┐
│  name   │     type     │
│ varchar │   varchar    │
├─────────┼──────────────┤
│ name    │ VARCHAR      │
│ price   │ DECIMAL(8,2) │
└─────────┴──────────────┘
```

### show

`PRAGMA "show"('table')` shows the columns as `DESCRIBE` does. `show` is a keyword, so the name must be quoted; the
table function `pragma_show` needs no quotes.

```sql
SELECT * FROM pragma_show('items');
```

```text
┌─────────────┬──────────────┬─────────┬─────────┬─────────┬─────────┐
│ column_name │ column_type  │  null   │   key   │ default │  extra  │
│   varchar   │   varchar    │ varchar │ varchar │ varchar │ varchar │
├─────────────┼──────────────┼─────────┼─────────┼─────────┼─────────┤
│ id          │ INTEGER      │ NO      │ PRI     │ NULL    │ NULL    │
│ name        │ VARCHAR      │ NO      │ NULL    │ NULL    │ NULL    │
│ price       │ DECIMAL(8,2) │ YES     │ NULL    │ 0       │ NULL    │
└─────────────┴──────────────┴─────────┴─────────┴─────────┴─────────┘
```

### show_tables and show_tables_expanded

`PRAGMA show_tables` lists the tables and views of the current schema, as `SHOW TABLES` does.
`PRAGMA show_tables_expanded` lists those of every attached database, with their columns, as `SHOW ALL TABLES` does.

```sql
PRAGMA show_tables;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ items   │
└─────────┘
```

```sql
PRAGMA show_tables_expanded;
```

```text
┌──────────┬─────────┬─────────┬───────────────────┬────────────────────────────────────┬───────────┐
│ database │ schema  │  name   │   column_names    │            column_types            │ temporary │
│ varchar  │ varchar │ varchar │     varchar[]     │             varchar[]              │  boolean  │
├──────────┼─────────┼─────────┼───────────────────┼────────────────────────────────────┼───────────┤
│ memory   │ main    │ items   │ [id, name, price] │ [INTEGER, VARCHAR, 'DECIMAL(8,2)'] │ false     │
└──────────┴─────────┴─────────┴───────────────────┴────────────────────────────────────┴───────────┘
```

### show_databases and database_list

`PRAGMA show_databases` (or `PRAGMA database_list`) lists the attached databases, as `pintaildb_databases()` does.
See [Databases and transactions](../sql/databases.md).

```sql
SELECT database_name, internal, readonly FROM pintaildb_databases();
```

```text
┌───────────────┬──────────┬──────────┐
│ database_name │ internal │ readonly │
│    varchar    │ boolean  │ boolean  │
├───────────────┼──────────┼──────────┤
│ memory        │ false    │ false    │
│ system        │ true     │ false    │
│ temp          │ true     │ false    │
└───────────────┴──────────┴──────────┘
```

### functions

`PRAGMA functions` lists every scalar and aggregate function with its parameter types, return type and whether it
has side effects, one row per signature. It is long; `pintaildb_functions()` has the same and more, and can be
filtered. See the [function reference](../functions/index.html).

```sql,no-run
PRAGMA functions;
```

### collations

`PRAGMA collations` lists the collations that can be used with `COLLATE`. The table function is
`pragma_collations`.

```sql
PRAGMA collations;
```

```text
┌──────────┐
│ collname │
│ varchar  │
├──────────┤
│ nfc      │
│ noaccent │
│ nocase   │
└──────────┘
```

## Storage

### storage_info

`PRAGMA storage_info('table')` lists how a table is stored: for each row group and column, its segments, their
type, row count, compression and statistics, and the block they are in. For a table that has not been written to
a database file yet, `persistent` is false and `block_id` is -1. See [Compression](../storage/compression.md).

```sql
SELECT row_group_id, column_name, segment_type, count, compression
FROM pragma_storage_info('items');
```

```text
┌──────────────┬─────────────┬──────────────┬───────┬──────────────┐
│ row_group_id │ column_name │ segment_type │ count │ compression  │
│    int64     │   varchar   │   varchar    │ int64 │   varchar    │
├──────────────┼─────────────┼──────────────┼───────┼──────────────┤
│            0 │ id          │ INTEGER      │     2 │ Uncompressed │
│            0 │ id          │ VALIDITY     │     2 │ Uncompressed │
│            0 │ name        │ VARCHAR      │     2 │ Uncompressed │
│            0 │ name        │ VALIDITY     │     2 │ Uncompressed │
│            0 │ price       │ DECIMAL(8,2) │     2 │ Uncompressed │
│            0 │ price       │ VALIDITY     │     2 │ Uncompressed │
└──────────────┴─────────────┴──────────────┴───────┴──────────────┘
```

### database_size

`PRAGMA database_size` shows, for each attached database, the size of its file, its block size and blocks (total,
used, free), the size of its write-ahead log, the memory in use and the memory limit. A database in memory has no
file, so its sizes are 0. The table function is `pragma_database_size`.

```sql
SELECT database_name, database_size, block_size, wal_size
FROM pragma_database_size();
```

```text
┌───────────────┬───────────────┬────────────┬──────────┐
│ database_name │ database_size │ block_size │ wal_size │
│    varchar    │    varchar    │   int64    │ varchar  │
├───────────────┼───────────────┼────────────┼──────────┤
│ memory        │ 0 bytes       │          0 │ 0 bytes  │
└───────────────┴───────────────┴────────────┴──────────┘
```

### metadata_info

`PRAGMA metadata_info` lists the metadata blocks of the current database file: each block, how many of its parts
are in use and which are free. `pragma_metadata_info('name')` does this for the attached database `name`. A database
in memory has none.

```sql
SELECT count(*) FROM pragma_metadata_info();
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            0 │
└──────────────┘
```

### Checkpoint on shutdown

`PRAGMA disable_checkpoint_on_shutdown` stops PintailDB from writing a checkpoint when the database is closed, so
the changes stay in the write-ahead log until the next checkpoint; `PRAGMA enable_checkpoint_on_shutdown` turns it
back on (the default). To write a checkpoint now, use the `CHECKPOINT` statement (see
[Other statements](../sql/other.md)).

```sql
PRAGMA disable_checkpoint_on_shutdown;
PRAGMA enable_checkpoint_on_shutdown;
```

### copy_database

`PRAGMA copy_database('from', 'to')` copies the schemas, tables (with their rows), views and macros of
the attached database `from` into the attached database `to`, as `COPY FROM DATABASE from TO to` does.

```sql
ATTACH 'copy.db' AS backup;
PRAGMA copy_database('memory', 'backup');
SELECT * FROM backup.items;
```

```text
┌───────┬─────────┬──────────────┐
│  id   │  name   │    price     │
│ int32 │ varchar │ decimal(8,2) │
├───────┼─────────┼──────────────┤
│     1 │ pen     │         1.50 │
│     2 │ book    │        12.00 │
└───────┴─────────┴──────────────┘
```

```sql
DETACH backup;
```

### import_database

`PRAGMA import_database('folder')` loads a database written by `EXPORT DATABASE 'folder'`, as
`IMPORT DATABASE 'folder'` does. See [COPY, EXPORT and IMPORT DATABASE](../data/copy.md).

```sql,no-run
PRAGMA import_database('my_export');
```

## Version and platform

`PRAGMA version` shows the version of PintailDB, `PRAGMA platform` the platform it was built for (as extensions
name it), and `PRAGMA user_agent` the user agent it sends with HTTP requests. Their table functions are
`pragma_version`, `pragma_platform` and `pragma_user_agent`.

```sql
PRAGMA version;
```

```text,no-check
┌─────────────────┬───────────┬─────────────────┐
│ library_version │ source_id │    codename     │
│     varchar     │  varchar  │     varchar     │
├─────────────────┼───────────┼─────────────────┤
│ v0.2.10         │ pintaildb │ Unknown Version │
└─────────────────┴───────────┴─────────────────┘
```

```sql
PRAGMA platform;
```

```text,no-check
┌───────────┐
│ platform  │
│  varchar  │
├───────────┤
│ osx_arm64 │
└───────────┘
```

```sql
PRAGMA user_agent;
```

```text,no-check
┌──────────────────────────────┐
│          user_agent          │
│           varchar            │
├──────────────────────────────┤
│ pintaildb/v0.2.10(osx_arm64) │
└──────────────────────────────┘
```

## Switches

These pragmas turn a setting on or off. Each is the same as the `SET` statement next to it.

| Pragma | Same as |
|---|---|
| `PRAGMA enable_profiling` (or `enable_profile`) | `SET enable_profiling = 'query_tree'`, unless a format is set already |
| `PRAGMA disable_profiling` (or `disable_profile`) | stops profiling |
| `PRAGMA enable_optimizer` | `SET enable_optimizer = true` |
| `PRAGMA disable_optimizer` | `SET enable_optimizer = false` |
| `PRAGMA enable_progress_bar` | `SET enable_progress_bar = true` |
| `PRAGMA disable_progress_bar` | `SET enable_progress_bar = false` |
| `PRAGMA enable_print_progress_bar` | `SET enable_progress_bar_print = true` |
| `PRAGMA disable_print_progress_bar` | `SET enable_progress_bar_print = false` |

```sql
PRAGMA disable_optimizer;
SELECT current_setting('enable_optimizer') AS optimizer;
```

```text
┌───────────┐
│ optimizer │
│  boolean  │
├───────────┤
│ false     │
└───────────┘
```

```sql
PRAGMA enable_optimizer;
```

The profiler writes what each query took to the file named by the `profiling_output` setting. With
`enable_profiling = 'json'` the file is JSON:

```sql,no-run
SET enable_profiling = 'json';
SET profiling_output = 'profile.json';
SELECT count(*) FROM items;
PRAGMA disable_profiling;
```

## Benchmark queries

`PRAGMA tpch(n)` runs query `n` (1 to 22) of the TPC-H benchmark on the tables `CALL dbgen(sf = ...)` made.
`tpch_queries()` lists the text of the queries. See [Benchmarks](../more/benchmarks.md) for more.

```sql,no-run
CALL dbgen(sf = 0.01);
PRAGMA tpch(1);
```

## Pragmas that do nothing

`enable_verification`, `disable_verification`, `verify_external`, `disable_verify_external`, `verify_serializer`,
`disable_verify_serializer`, `verify_parallelism`, `disable_verify_parallelism`, `enable_object_cache`,
`disable_object_cache` and `force_checkpoint` are accepted so that older scripts run, and have no effect.
Some of them log a warning that they are deprecated.

The logging functions are table functions, not pragmas: call them with `CALL enable_logging()`, not with `PRAGMA`.
