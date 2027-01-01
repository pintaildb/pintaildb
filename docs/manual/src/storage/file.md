# The database file

This page describes where PintailDB keeps a database: in memory or in a file, what the file holds, how
changes reach it, and how to look inside. For the statements that attach, detach and checkpoint databases,
see [Databases and transactions](../sql/databases.md).

## In memory or in a file

A database lives either in memory or in one file on disk. The shell opens a database in memory when it is
started without a file name. Everything in it is lost when the shell exits:

```bash
pintaildb
```

With a file name, the shell opens that file, and creates it if it does not exist. Tables written to it stay
there after the shell exits:

```bash
pintaildb shop.db
```

A running session can open more databases with [ATTACH](../sql/databases.md#attach), files and databases in
memory alike:

```sql
ATTACH 'shop.db';
ATTACH ':memory:' AS scratch;
CREATE TABLE shop.orders AS
SELECT range AS id, range % 100 AS customer,
       DATE '2026-01-01' + (range % 365)::INTEGER AS day
FROM range(300000);
```

A database is one file, plus a second file for its write-ahead log while it has changes that are not yet in
the file itself (see [below](#the-write-ahead-log-and-checkpoints)). Nothing else is needed to move or copy
a database: copy the file once the database is closed.

```sql
SELECT file FROM glob('shop.db*');
```

```text
┌─────────────┐
│    file     │
│   varchar   │
├─────────────┤
│ shop.db     │
│ shop.db.wal │
└─────────────┘
```

## What the file holds

The file starts with three small headers, followed by *blocks* of the same size, 256 KiB by default. Each
block carries a checksum, which PintailDB checks when it reads the block. If one is wrong, see
[A database file that doesn't open](damaged.md).

A table is stored by columns. Its rows are cut into *row groups* of 122,880 rows; in each row group, each
column is stored as one or more *column segments*, and each segment is compressed on its own (see
[Compression](compression.md)). Every segment keeps the minimum and maximum of its values, so a query that
filters on a column can skip whole row groups (see [Performance tips](performance.md#row-groups-and-zone-maps)).
The catalog (schemas, tables, views and the rest) and the list of where each segment is stored are kept in
*metadata* blocks of the same file.

`pragma_storage_info` lists the segments of a table, with their row group, column, number of rows and
compression. Here, the 300,000 rows of `orders` are in three row groups:

```sql
CHECKPOINT shop;
SELECT row_group_id, sum(count) AS rows
FROM pragma_storage_info('shop.orders')
WHERE column_name = 'id' AND segment_type <> 'VALIDITY'
GROUP BY row_group_id
ORDER BY row_group_id;
```

```text
┌──────────────┬────────┐
│ row_group_id │  rows  │
│    int64     │ int128 │
├──────────────┼────────┤
│            0 │ 122880 │
│            1 │ 122880 │
│            2 │  54240 │
└──────────────┴────────┘
```

### Block size and row group size

The block size and the row group size of a new file can be chosen when it is created, with the `BLOCK_SIZE`
and `ROW_GROUP_SIZE` options of `ATTACH`. The block size is a power of two from 16 KiB (16384) to 256 KiB
(262144); the row group size must be a multiple of 2048. Both are fixed once the file exists.

```sql
ATTACH 'small_blocks.db' (BLOCK_SIZE 16384, ROW_GROUP_SIZE 8192);
SELECT database_name, options
FROM pintaildb_databases()
WHERE database_name = 'small_blocks';
```

```text
┌───────────────┬─────────────────────────────────────────┐
│ database_name │                 options                 │
│    varchar    │          map(varchar, varchar)          │
├───────────────┼─────────────────────────────────────────┤
│ small_blocks  │ {block_size=16384, row_group_size=8192} │
└───────────────┴─────────────────────────────────────────┘
```

```sql
ATTACH 'odd.db' (BLOCK_SIZE 10000);
```

```text
Invalid Input Error: the block size must be a power of two, got 10000
```

The setting `default_block_size` sets the block size of new files for the whole session (see
[Settings](../config/settings.md)). The defaults suit almost every use.

## The write-ahead log and checkpoints

A commit first writes its changes to the *write-ahead log*, the file with `.wal` added to the database's
name. If the process stops, the next open replays the log, so committed changes are not lost. A
*checkpoint* then writes the changes into the database file and removes the log.

PintailDB checkpoints on its own when the log grows past the `checkpoint_threshold` setting (16 MiB by
default), and when a database is detached or the session ends. `CHECKPOINT` runs one at once:

```sql
CHECKPOINT shop;
SELECT file FROM glob('shop.db*');
```

```text
┌─────────┐
│  file   │
│ varchar │
├─────────┤
│ shop.db │
└─────────┘
```

A large bulk load (such as `CREATE TABLE ... AS SELECT` or `COPY ... FROM` of many rows) writes its row
groups straight into the database file rather than into the log. See
[Checkpoints and the write-ahead log](../sql/databases.md#checkpoints-and-the-write-ahead-log) for `CHECKPOINT`,
`FORCE CHECKPOINT` and when a checkpoint can't run.

### When a write to the log or a checkpoint fails

If a commit can't be written to the log, for example because the disk is full, the statement fails and the database takes
no more statements: "Database ... has been invalidated because writing its write-ahead log failed". The same happens
after a checkpoint that failed. Everything confirmed before that is safe. Make room, then open the database again, or
`DETACH` it and `ATTACH` it again if it was attached. A [server](../interfaces/server.md) has to be restarted.

The same happens when a commit runs out of memory (`memory_limit`) while it is written to the log, or has a value that
can't be written. Its error says "This change is not confirmed", and nothing of it is saved.

If the disk is still full when the database is opened, it can only be read, and what is in the log stays there.

The same happens when the log has a value that can't be read, which a `VARIANT` can be: every row is there, only reading
that value fails, and a write or `CHECKPOINT` fails with "This database can only be read", the table and the reason. Find
the row, and copy the others to a new database:

<!-- doccheck: sql CREATE TABLE events AS SELECT 1001 AS id, 5::VARIANT AS data; -->
```sql
SELECT id FROM events WHERE data IS NOT NULL AND TRY(data::VARCHAR) IS NULL;
ATTACH 'new.db' AS new;
CREATE TABLE new.events AS FROM events WHERE id <> 1001;
```
<!-- doccheck: sql DETACH new; DROP TABLE events; -->

## Inspect a database

`pintaildb_databases()` lists the attached databases: the file of each, whether it is read-only or
encrypted, and the options it was attached with. `tags` gives the storage format of the file (see
[Storage versions](#storage-versions)).

```sql
SELECT database_name, path, readonly, encrypted, tags
FROM pintaildb_databases()
WHERE NOT internal
ORDER BY database_name;
```

```text
┌───────────────┬─────────────────┬──────────┬───────────┬───────────────────────────┐
│ database_name │      path       │ readonly │ encrypted │           tags            │
│    varchar    │     varchar     │ boolean  │  boolean  │   map(varchar, varchar)   │
├───────────────┼─────────────────┼──────────┼───────────┼───────────────────────────┤
│ memory        │ NULL            │ false    │ false     │ NULL                      │
│ scratch       │ NULL            │ false    │ false     │ NULL                      │
│ shop          │ shop.db         │ false    │ false     │ {storage_version=v2.0.0+} │
│ small_blocks  │ small_blocks.db │ false    │ false     │ {storage_version=v2.0.0+} │
└───────────────┴─────────────────┴──────────┴───────────┴───────────────────────────┘
```

`PRAGMA database_size` (or the table function `pragma_database_size()`) shows the size of each database: the
block size, how many blocks the file has and how many of them are in use or free, and the size of the
write-ahead log.

```sql
SELECT database_name, database_size, block_size, total_blocks, used_blocks,
       free_blocks, wal_size
FROM pragma_database_size()
WHERE database_name = 'shop';
```

```text
┌───────────────┬───────────────┬────────────┬──────────────┬─────────────┬─────────────┬──────────┐
│ database_name │ database_size │ block_size │ total_blocks │ used_blocks │ free_blocks │ wal_size │
│    varchar    │    varchar    │   int64    │    int64     │    int64    │    int64    │ varchar  │
├───────────────┼───────────────┼────────────┼──────────────┼─────────────┼─────────────┼──────────┤
│ shop          │ 1.0 MiB       │     262144 │            4 │           4 │           0 │ 0 bytes  │
└───────────────┴───────────────┴────────────┴──────────────┴─────────────┴─────────────┴──────────┘
```

`pragma_storage_info('table')`, shown [above](#what-the-file-holds), goes down to the segments of one table.
Its columns include `row_group_id`, `column_name`, `segment_type`, `start` (the first row of the segment
within its row group), `count`, `compression`, `persistent` (whether the segment is in the file yet) and
`block_id`.

## Reclaim space

Deleting rows or dropping a table frees the blocks they used at the next checkpoint. The free blocks are
reused for new data, but the file does not shrink:

```sql
DROP TABLE shop.orders;
CHECKPOINT shop;
SELECT database_size, used_blocks, free_blocks
FROM pragma_database_size()
WHERE database_name = 'shop';
```

```text
┌───────────────┬─────────────┬─────────────┐
│ database_size │ used_blocks │ free_blocks │
│    varchar    │    int64    │    int64    │
├───────────────┼─────────────┼─────────────┤
│ 1.0 MiB       │           1 │           3 │
└───────────────┴─────────────┴─────────────┘
```

`VACUUM` is accepted, but does not make the file smaller (see
[VACUUM and ANALYZE](../sql/other.md#vacuum-and-analyze)). To get a compact file, copy the database into a new
file with [COPY FROM DATABASE](../sql/databases.md#copy-from-database), then use the new file:

```sql
ATTACH 'shop_compact.db';
COPY FROM DATABASE shop TO shop_compact;
```

## Storage versions

The layout of the file has versions, named like `v1.2.0` or `v2.0.0`. A new file is written in the newest
one. The `STORAGE_VERSION` option of `ATTACH` creates a file in an older version instead, for programs that
can only read that version; the shell's `-storage-version` option does the same for the file it opens.
`tags` in `pintaildb_databases()` shows the version, as the oldest one that can read the file:

```sql
ATTACH 'portable.db' (STORAGE_VERSION 'v1.1.0');
SELECT database_name, tags
FROM pintaildb_databases()
WHERE database_name = 'portable';
```

```text
┌───────────────┬───────────────────────────┐
│ database_name │           tags            │
│    varchar    │   map(varchar, varchar)   │
├───────────────┼───────────────────────────┤
│ portable      │ {storage_version=v1.0.0+} │
└───────────────┴───────────────────────────┘
```

An older version can mean less compression: some methods only exist in newer versions (see
[Compression](compression.md#storage-versions-and-compression)). PintailDB opens files in every version from
`v0.10.0` on, and keeps the version of a file it opens. A name it doesn't know is an error that lists the
known names.

### Files shared with DuckDB

PintailDB uses the same file format as DuckDB, and the version it is tested with is DuckDB 2.0.1:

- PintailDB opens files that DuckDB 2.0.1 wrote, and the other way round.
- PintailDB also opens files in the older formats listed above, and a file keeps its format when PintailDB changes it.
- A new file has the newest format, which DuckDB 1.x can't open. If such a version has to read the file, create it with
  `STORAGE_VERSION`. Older versions of DuckDB are not tested regularly, so try this with a copy first.

If a file doesn't open in one of the two, please [report it](https://github.com/pintaildb/pintaildb/issues).

## Encryption

A file can be encrypted with AES-256. Give a key with the `ENCRYPTION_KEY` option when the file is created; the
same key is needed every time it is attached. Blocks, metadata and the write-ahead log are all encrypted.

```sql
ATTACH 'secret.db' AS secret (ENCRYPTION_KEY 'my secret key');
CREATE TABLE secret.notes AS SELECT 'hello' AS note;
SELECT database_name, encrypted, cipher
FROM pintaildb_databases()
WHERE database_name = 'secret';
```

```text
┌───────────────┬───────────┬─────────┐
│ database_name │ encrypted │ cipher  │
│    varchar    │  boolean  │ varchar │
├───────────────┼───────────┼─────────┤
│ secret        │ true      │ GCM     │
└───────────────┴───────────┴─────────┘
```

Without the key, or with a wrong one, the file can't be opened:

```sql
DETACH secret;
ATTACH 'secret.db' AS secret;
```

```text
Catalog Error: Cannot open encrypted database "secret.db" without a key
```

```sql
ATTACH 'secret.db' AS secret (ENCRYPTION_KEY 'wrong key');
```

```text
Invalid Input Error: Wrong encryption key used to open the database file
```

```sql
ATTACH 'secret.db' AS secret (ENCRYPTION_KEY 'my secret key');
SELECT * FROM secret.notes;
```

```text
┌─────────┐
│  note   │
│ varchar │
├─────────┤
│ hello   │
└─────────┘
```

The cipher is AES in GCM mode by default; `ENCRYPTION_CIPHER 'CTR'` chooses CTR mode instead. Encryption needs
a storage version of `v1.4.0` or later. The key is a string; keep it outside your scripts, since anyone who
has it can read the file.

## Rescue a damaged table

This is about one kind of damage; for others, see [A database file that doesn't open](damaged.md).

In releases 0.1.0 to 0.1.3, a `CHECKPOINT` of one connection beside a large `INSERT` of another could, in rare cases,
leave a table that can't be read once the file is opened again:

```text,no-check
Data Corruption Error: Corrupt database file: block 4611686018427387905 is past the end of the file, which has 3 blocks
```

Some values of that table are lost, and no option brings them back. The rest can be saved. Open the file read-only and
list what is damaged:

```sql,no-run
ATTACH 'old.db' AS damaged (READ_ONLY);
SELECT table_name, first_row_id, last_row_id, row_count, damaged_columns
FROM pintaildb_damaged_rows('damaged');
```

There is a row for each damaged row group: its table (under the name it had at the last checkpoint), its row ids, how
many rows it had at the last checkpoint, and the columns with lost values. Only this kind of damage is listed. A file
damaged in another way, by a failing disk for example, can have none.

With `SKIP_DAMAGED_ROWS`, the tables read as if those row groups were not there, so the rest can be copied to a new
file. The option needs `READ_ONLY`, and the damaged file is not changed. The result of this `ATTACH` is the list of the
rows left out, in the columns of `pintaildb_damaged_rows`; it is empty if nothing is damaged. A warning goes to the log
as well:

```sql,no-run
ATTACH 'old.db' AS undamaged (READ_ONLY, SKIP_DAMAGED_ROWS);
ATTACH 'new.db';
COPY FROM DATABASE undamaged TO new;
```

If the write-ahead log beside the file has an `UPDATE` of the damaged table, already the first `ATTACH` fails with the
error above. Use this option from the start then. What the log changes in the rows left out is not applied:
`log_changes_left_out` counts the rows of each row group that the log deletes or updates.

The rows left out may still have columns that can be read. Without the option, a query that names only those columns
works, so they can be added with NULL for the lost ones. For a table `t` whose column `price` is lost in the rows with
ids 614400 to 737279:

```sql,no-run
INSERT INTO new.t (id, day)
SELECT id, day FROM damaged.t WHERE rowid BETWEEN 614400 AND 737279;
```

Then load the lost values again from where they came from, or from a backup.

## Several processes

Within one process, any number of connections can read and write the same database at the same time; each
transaction sees its own snapshot (see [Transactions](../sql/databases.md#transactions)).

Between processes, PintailDB locks the file when it opens it:

- A process that opens a file for writing (the default) holds it alone. Another process that tries to open
  the same file, for reading or for writing, gets an IO Error, `Could not set lock on file "shop.db":
  Conflicting lock is held by another process`.
- Processes that open a file read-only share it: any number of them can read it at once. Open it with
  `ATTACH 'shop.db' (READ_ONLY)` or `pintaildb -readonly shop.db`. While they have it open, no process can
  open it for writing.

```bash
pintaildb -readonly shop.db
```

To have several programs write to one database, let one process own the file and have the others send it
their work, for example through the [server](../interfaces/server.md).
