# COPY, EXPORT and IMPORT DATABASE

This page covers the statements that move data between the database and files: `COPY ... TO` writes a table or
a query result to a file, `COPY ... FROM` loads a file into a table, and `EXPORT DATABASE` and
`IMPORT DATABASE` write and read a whole database as a folder of files. The options of each file format are on
the format's own page: [CSV](csv.md), [JSON](json.md), [Parquet](parquet.md) and [Excel and Avro](excel-avro.md).

The examples run in a database file, `shop.db` (opened with `pintaildb shop.db`), and use this table:

<!-- doccheck: db shop.db -->

```sql
CREATE TABLE items AS
SELECT *
FROM (
    VALUES (1, 'pen', 1.50), (2, 'notebook', 4.25), (3, 'bag', 19.99)
) t(id, name, price);
```

## COPY ... TO

```sql,no-run
COPY table_name [(column, ...)] TO 'file' [(option value, ...)];
COPY (query) TO 'file' [(option value, ...)];
```

`COPY` writes a whole table, some of its columns, or the result of any query. It prints nothing when it
succeeds. An existing file of the same name is replaced.

```sql
COPY items TO 'items.csv';
COPY (SELECT name, price FROM items WHERE price > 2 ORDER BY price)
TO 'expensive.parquet';
COPY items (id, name) TO 'names.json';
SELECT * FROM 'expensive.parquet';
```

```text
┌──────────┬──────────────┐
│   name   │    price     │
│ varchar  │ decimal(4,2) │
├──────────┼──────────────┤
│ notebook │         4.25 │
│ bag      │        19.99 │
└──────────┴──────────────┘
```

The options go in parentheses after the file name, as `NAME value` pairs separated by commas. `WITH` before the
parentheses is allowed. An option without a value, such as `HEADER`, means `true`.

```bash,run
cat items.csv names.json
```

```text
id,name,price
1,pen,1.50
2,notebook,4.25
3,bag,19.99
{"id":1,"name":"pen"}
{"id":2,"name":"notebook"}
{"id":3,"name":"bag"}
```

### The file format

The format is chosen from the file name's extension, or set with the `FORMAT` option, which wins over the
extension:

| Extension | Format |
|---|---|
| `.csv`, `.tsv` (tab separated), any other extension | `csv` |
| `.json`, `.jsonl`, `.ndjson` | `json` (one object per line) |
| `.parquet` | `parquet` |
| `.xlsx` | `xlsx` |
| `.avro` | `avro` |

For CSV and JSON, a `.gz` or `.zst` after the extension compresses the file with gzip or Zstandard:

```sql
COPY items TO 'items.csv.gz';
COPY items TO 'items.data' (FORMAT parquet);
SELECT count(*) FROM 'items.csv.gz';
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            3 │
└──────────────┘
```

`STDOUT` as the file name writes to the standard output, which is handy in scripts:

```sql
COPY items TO STDOUT (FORMAT csv, HEADER false);
```

```text
1,pen,1.50
2,notebook,4.25
3,bag,19.99
```

## Options for all formats

These options work with every format that `COPY ... TO` writes, unless the table says otherwise.

| Option | Default | Meaning |
|---|---|---|
| `FORMAT` | from the extension | `csv`, `json`, `parquet`, `xlsx` or `avro` |
| `PARTITION_BY (column, ...)` | | Write one folder per value of the columns ([below](#partitioned-writes)); not for `avro` |
| `WRITE_PARTITION_COLUMNS` | `false` | Also write the partition columns into the files |
| `OVERWRITE` | `false` | Delete what is in the target folder first |
| `OVERWRITE_OR_IGNORE` | `false` | Write into a folder that is not empty, replacing files of the same name |
| `APPEND` | `false` | Add new files, with new names, to a folder that is not empty |
| `FILENAME_PATTERN` | `'data_{i}'` | The name of the files in a folder; `{i}` is a number, `{uuid}` a random UUID |
| `FILE_EXTENSION` | the format's | The extension of the files in a folder |
| `PER_THREAD_OUTPUT` | `false` | Write a folder of files, one per thread, instead of one file |
| `FILE_SIZE_BYTES` | | Write a folder of files, starting a new one after about this size, such as `'100MB'` |
| `RETURN_FILES` | `false` | Return the number of rows and the list of files written |
| `RETURN_STATS` | `false` | Return each file with column statistics (`parquet` only, see [Parquet](parquet.md#return-statistics)) |
| `WRITE_EMPTY_FILE` | `true` | With `false`, a query that returns no rows writes no file |

`RETURN_FILES` turns the statement into a query that tells what was written:

```sql
COPY items TO 'items.parquet' (RETURN_FILES);
```

```text
┌───────┬─────────────────┐
│ Count │      Files      │
│ int64 │    varchar[]    │
├───────┼─────────────────┤
│     3 │ [items.parquet] │
└───────┴─────────────────┘
```

`FILE_SIZE_BYTES` and `PER_THREAD_OUTPUT` write a folder of files rather than one file. The name given is the
folder's:

```sql
COPY (SELECT range AS n FROM range(20000))
TO 'chunks' (FORMAT csv, FILE_SIZE_BYTES '30KB');
SELECT * FROM glob('chunks/*');
```

```text
┌───────────────────┐
│       file        │
│      varchar      │
├───────────────────┤
│ chunks/data_0.csv │
│ chunks/data_1.csv │
│ chunks/data_2.csv │
└───────────────────┘
```

## Partitioned writes

`PARTITION_BY` splits the rows by the values of one or more columns, and writes each group to its own folder,
named `column=value`. This is the Hive layout, which `read_parquet`, `read_csv` and the other readers turn back
into columns (see [Hive partitioned folders](parquet.md#hive-partitioned-folders)).

```sql
CREATE TABLE sales AS
SELECT * FROM (VALUES
    (1, 'north', 2023, 120.50),
    (2, 'south', 2023,  80.00),
    (3, 'north', 2024,  42.25),
    (4, 'east',  2024, 310.00)
) t(id, region, year, amount);
COPY sales TO 'sales' (FORMAT parquet, PARTITION_BY (year, region));
SELECT * FROM glob('sales/*/*/*');
```

```text
┌─────────────────────────────────────────────┐
│                    file                     │
│                   varchar                   │
├─────────────────────────────────────────────┤
│ sales/year=2023/region=north/data_0.parquet │
│ sales/year=2023/region=south/data_0.parquet │
│ sales/year=2024/region=east/data_0.parquet  │
│ sales/year=2024/region=north/data_0.parquet │
└─────────────────────────────────────────────┘
```

```sql
SELECT * FROM 'sales/*/*/*.parquet' WHERE year = 2024 ORDER BY id;
```

```text
┌───────┬──────────────┬─────────┬───────┐
│  id   │    amount    │ region  │ year  │
│ int32 │ decimal(5,2) │ varchar │ int64 │
├───────┼──────────────┼─────────┼───────┤
│     3 │        42.25 │ north   │  2024 │
│     4 │       310.00 │ east    │  2024 │
└───────┴──────────────┴─────────┴───────┘
```

### Writing into a folder that has files

Writing into a folder that is not empty is an error, so that a second `COPY` does not mix its files with the
first one's:

```sql
COPY sales TO 'sales' (FORMAT parquet, PARTITION_BY (year, region));
```

```text
IO Error: Directory "sales" is not empty! Enable OVERWRITE option to overwrite files
```

Choose what to do with one of three options:

- `OVERWRITE` deletes everything in the folder, then writes.
- `APPEND` keeps the files there and writes new ones beside them, with a UUID in their names so they cannot
  clash. Use it to add new data to a partitioned data set.
- `OVERWRITE_OR_IGNORE` writes the files with their usual names, replacing files of the same name and leaving
  the others.

```sql
COPY (SELECT 5 AS id, 'south' AS region, 2024 AS year, 15.00 AS amount)
TO 'sales' (FORMAT parquet, PARTITION_BY (year, region), APPEND);
SELECT year, region, count(*) AS files
FROM glob('sales/*/*/*') t(file), LATERAL (SELECT
    regexp_extract(file, 'year=(\d+)', 1) AS year,
    regexp_extract(file, 'region=(\w+)', 1) AS region)
GROUP BY ALL ORDER BY ALL;
```

```text
┌─────────┬─────────┬───────┐
│  year   │ region  │ files │
│ varchar │ varchar │ int64 │
├─────────┼─────────┼───────┤
│ 2023    │ north   │     1 │
│ 2023    │ south   │     1 │
│ 2024    │ east    │     1 │
│ 2024    │ north   │     1 │
│ 2024    │ south   │     1 │
└─────────┴─────────┴───────┘
```

### File names

`FILENAME_PATTERN` names the files in each folder. `{i}` is replaced by a number and `{uuid}` by a random UUID;
a pattern with neither gets the number at the end. `FILE_EXTENSION` sets the extension:

```sql
COPY sales
TO 'named' (
    FORMAT csv, PARTITION_BY (region), FILENAME_PATTERN 'sales_{i}',
    FILE_EXTENSION 'txt'
);
SELECT * FROM glob('named/*/*');
```

```text
┌────────────────────────────────┐
│              file              │
│            varchar             │
├────────────────────────────────┤
│ named/region=east/sales_0.txt  │
│ named/region=north/sales_0.txt │
│ named/region=south/sales_0.txt │
└────────────────────────────────┘
```

The partition columns are not written into the files, as their values are in the folder names.
`WRITE_PARTITION_COLUMNS` writes them too. A `COPY` whose columns are all partition columns needs it, as there
would be nothing left to write.

## COPY ... FROM

```sql,no-run
COPY table_name [(column, ...)] FROM 'file' [(option value, ...)];
```

`COPY ... FROM` appends the rows of a file to a table that exists. The format is chosen from the extension or
`FORMAT`, as for `COPY ... TO`, and each column of the file is converted to the type of the table's column. The
file name can be a glob pattern, to load several files.

```sql
CREATE TABLE items_copy (id INTEGER, name VARCHAR, price DECIMAL(6,2));
COPY items_copy FROM 'items.csv';
COPY items_copy FROM 'items.parquet';
SELECT count(*) FROM items_copy;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            6 │
└──────────────┘
```

With a column list, the file's columns go into those columns in order, and the other columns get their default
value (NULL if they have none):

```sql
COPY (SELECT 7 AS id, 'cup' AS name) TO 'new_items.csv';
COPY items_copy (id, name) FROM 'new_items.csv';
SELECT * FROM items_copy WHERE id = 7;
```

```text
┌───────┬─────────┬──────────────┐
│  id   │  name   │    price     │
│ int32 │ varchar │ decimal(6,2) │
├───────┼─────────┼──────────────┤
│     7 │ cup     │         NULL │
└───────┴─────────┴──────────────┘
```

The options are the read options of the format, such as `HEADER` or `DELIMITER` for CSV. To change the data on
the way in, use `INSERT INTO ... SELECT ... FROM 'file'` instead (see [INSERT](../sql/dml.md)).

## EXPORT DATABASE

```sql,no-run
EXPORT DATABASE 'folder' [(FORMAT csv | parquet | json, option value, ...)];
```

`EXPORT DATABASE` writes the whole database into a folder: a `schema.sql` file with the statements that create
its schemas, tables, views, sequences, types, macros and triggers, a `load.sql` file with a `COPY ... FROM` per table, and
one data file per table. The folder is created if it does not exist.

```sql
CREATE TABLE orders (
    order_id INTEGER PRIMARY KEY,
    item_id INTEGER,
    qty INTEGER
);
INSERT INTO orders VALUES (10, 1, 3), (11, 3, 1);
CREATE VIEW big_orders AS SELECT * FROM orders WHERE qty > 1;
EXPORT DATABASE 'backup';
SELECT * FROM glob('backup/*');
```

```text
┌───────────────────────┐
│         file          │
│        varchar        │
├───────────────────────┤
│ backup/items.csv      │
│ backup/items_copy.csv │
│ backup/load.sql       │
│ backup/orders.csv     │
│ backup/sales.csv      │
│ backup/schema.sql     │
└───────────────────────┘
```

```bash,run
cat backup/schema.sql backup/load.sql
```

```text
CREATE TABLE items(id INTEGER, "name" VARCHAR, price DECIMAL(4,2));
CREATE TABLE items_copy(id INTEGER, "name" VARCHAR, price DECIMAL(6,2));
CREATE TABLE orders(order_id INTEGER PRIMARY KEY, item_id INTEGER, qty INTEGER);
CREATE TABLE sales(id INTEGER, region VARCHAR, "year" INTEGER, amount DECIMAL(5,2));
CREATE VIEW big_orders AS SELECT * FROM orders WHERE (qty > 1);

COPY items FROM 'backup/items.csv' (FORMAT 'csv', allow_quoted_nulls false, header 1, delimiter ',', quote '"');
COPY items_copy FROM 'backup/items_copy.csv' (FORMAT 'csv', allow_quoted_nulls false, header 1, delimiter ',', quote '"');
COPY orders FROM 'backup/orders.csv' (FORMAT 'csv', allow_quoted_nulls false, header 1, delimiter ',', quote '"', force_not_null 'order_id');
COPY sales FROM 'backup/sales.csv' (FORMAT 'csv', allow_quoted_nulls false, header 1, delimiter ',', quote '"');
```

The data files are CSV by default. `FORMAT parquet` or `FORMAT json` writes those instead, and the other options
are passed to the format, for example `COMPRESSION zstd` for Parquet or `DELIMITER '|'` for CSV:

```sql
EXPORT DATABASE 'backup_parquet' (FORMAT parquet, COMPRESSION zstd);
SELECT * FROM glob('backup_parquet/*.parquet');
```

```text
┌───────────────────────────────────┐
│               file                │
│              varchar              │
├───────────────────────────────────┤
│ backup_parquet/items.parquet      │
│ backup_parquet/items_copy.parquet │
│ backup_parquet/orders.parquet     │
│ backup_parquet/sales.parquet      │
└───────────────────────────────────┘
```

A table in a schema other than `main` is written to a file named `schema_table`.

## IMPORT DATABASE

```sql,no-run
IMPORT DATABASE 'folder';
```

`IMPORT DATABASE` runs the `schema.sql` and then the `load.sql` of a folder written by `EXPORT DATABASE`, which
recreates the database's objects and loads their data. Triggers are created at the end, so they don't run for the
rows that are loaded. Import into an empty database: a table that already
exists is an error. The import is one statement: if anything in the two files fails, nothing of the import stays, and
between `BEGIN` and `COMMIT` it is part of that transaction. The files cannot have a `BEGIN`, `COMMIT` or
`ROLLBACK` of their own.

```sql
IMPORT DATABASE 'backup';
```

```text
Catalog Error: Table with name "items" already exists!
```

Here the export is imported into a new database attached in memory (see [Databases](../sql/databases.md)):

```sql
ATTACH ':memory:' AS restored;
USE restored;
IMPORT DATABASE 'backup';
SELECT * FROM big_orders;
```

```text
┌──────────┬─────────┬───────┐
│ order_id │ item_id │  qty  │
│  int32   │  int32  │ int32 │
├──────────┼─────────┼───────┤
│       10 │       1 │     3 │
└──────────┴─────────┴───────┘
```

From the command line, the same makes a database file from an export:

```bash,run
pintaildb restored.db -c "IMPORT DATABASE 'backup'" \
    -c "SELECT count(*) AS n FROM items"
```

```text
┌───────┐
│   n   │
│ int64 │
├───────┤
│     3 │
└───────┘
```

## COPY FROM DATABASE

`COPY FROM DATABASE` copies every object and all the data of one attached database into another, without going
through files. `(SCHEMA)` copies only the objects, and `(DATA)` only the data, into tables that exist already.
See [Databases](../sql/databases.md) for `ATTACH`.

```sql
USE shop;
ATTACH ':memory:' AS copy_db;
COPY FROM DATABASE shop TO copy_db;
SELECT * FROM copy_db.items;
```

```text
┌───────┬──────────┬──────────────┐
│  id   │   name   │    price     │
│ int32 │ varchar  │ decimal(4,2) │
├───────┼──────────┼──────────────┤
│     1 │ pen      │         1.50 │
│     2 │ notebook │         4.25 │
│     3 │ bag      │        19.99 │
└───────┴──────────┴──────────────┘
```
