# Parquet

This page covers Parquet files: reading them with a query or `read_parquet`, what the scan skips for you,
inspecting a file's metadata, and writing Parquet with `COPY`. Parquet is a column-oriented file format with
types, compression and statistics, so it is usually the best format to keep data in outside the database.

The examples use a small table, written to a Parquet file:

```sql
CREATE TABLE sales AS
SELECT * FROM (VALUES
    (1, 'north', DATE '2024-01-05', 120.50),
    (2, 'south', DATE '2024-01-07',  80.00),
    (3, 'north', DATE '2024-02-11',  42.25),
    (4, 'east',  DATE '2024-02-20', 310.00)
) t(id, region, day, amount);
COPY sales TO 'sales.parquet';
```

## Read a file

Name the file in `FROM`. A file name that ends in `.parquet` is read as Parquet:

```sql
SELECT * FROM 'sales.parquet';
```

```text
┌───────┬─────────┬────────────┬──────────────┐
│  id   │ region  │    day     │    amount    │
│ int32 │ varchar │    date    │ decimal(5,2) │
├───────┼─────────┼────────────┼──────────────┤
│     1 │ north   │ 2024-01-05 │       120.50 │
│     2 │ south   │ 2024-01-07 │        80.00 │
│     3 │ north   │ 2024-02-11 │        42.25 │
│     4 │ east    │ 2024-02-20 │       310.00 │
└───────┴─────────┴────────────┴──────────────┘
```

The table function `read_parquet` does the same and takes options. Use it when the file name has another
extension, or to set an option. `parquet_scan` is another name for it.

```sql
SELECT id, amount FROM read_parquet('sales.parquet') WHERE region = 'north';
```

```text
┌───────┬──────────────┐
│  id   │    amount    │
│ int32 │ decimal(5,2) │
├───────┼──────────────┤
│     1 │       120.50 │
│     3 │        42.25 │
└───────┴──────────────┘
```

The column names and types come from the file, so there is nothing to declare. To keep the data in the
database, create a table from the query:

```sql
CREATE TABLE sales_copy AS SELECT * FROM 'sales.parquet';
```

## Read several files

A glob pattern reads every file it matches as one table. `*` matches any part of a name, `?` one character,
and `**` any number of folders.

```sql
COPY (SELECT * FROM sales WHERE id <= 2) TO 'part1.parquet';
COPY (SELECT * FROM sales WHERE id > 2) TO 'part2.parquet';
SELECT count(*) FROM 'part*.parquet';
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│            4 │
└──────────────┘
```

`read_parquet` also takes a list of files. `filename = true` adds a column `filename` with the file each row
came from (give a string instead of `true` to name the column), and `file_row_number = true` adds the row's
position in its file, counted from 0:

```sql
SELECT id, filename, file_row_number
FROM read_parquet(
    ['part1.parquet', 'part2.parquet'], filename = true, file_row_number = true
);
```

```text
┌───────┬───────────────┬─────────────────┐
│  id   │   filename    │ file_row_number │
│ int32 │    varchar    │      int64      │
├───────┼───────────────┼─────────────────┤
│     1 │ part1.parquet │               0 │
│     2 │ part1.parquet │               1 │
│     3 │ part2.parquet │               0 │
│     4 │ part2.parquet │               1 │
└───────┴───────────────┴─────────────────┘
```

### Files with different columns

By default all files must have the same columns as the first one. With `union_by_name = true` the columns are
matched by name: the result has every column of every file, and a file without a column gives NULL for it.

```sql
COPY (SELECT 1 AS id, 'a' AS name) TO 'v1.parquet';
COPY (SELECT 2 AS id, 3.5 AS score) TO 'v2.parquet';
SELECT * FROM read_parquet('v*.parquet', union_by_name = true);
```

```text
┌───────┬─────────┬──────────────┐
│  id   │  name   │    score     │
│ int32 │ varchar │ decimal(2,1) │
├───────┼─────────┼──────────────┤
│     1 │ a       │         NULL │
│     2 │ NULL    │          3.5 │
└───────┴─────────┴──────────────┘
```

Without it, the second file is an error:

```sql
SELECT * FROM read_parquet('v*.parquet');
```

```text
Invalid Input Error: Failed to read file "v2.parquet": schema mismatch in glob: column "name" was read from the original file "v1.parquet", but could not be found in file "v2.parquet".
Candidate names: id, score
If you are trying to read files with different schemas, try setting union_by_name=True
```

## Hive partitioned folders

A Hive partitioned data set keeps its files in folders named `column=value`, one level per partition column.
`COPY ... (PARTITION_BY ...)` writes such folders (see [Write files](#write-files)):

```sql
COPY (SELECT *, year(day) AS year, month(day) AS month FROM sales)
TO 'by_month' (FORMAT parquet, PARTITION_BY (year, month));
SELECT * FROM glob('by_month/**/*.parquet');
```

```text
┌───────────────────────────────────────────┐
│                   file                    │
│                  varchar                  │
├───────────────────────────────────────────┤
│ by_month/year=2024/month=1/data_0.parquet │
│ by_month/year=2024/month=2/data_0.parquet │
└───────────────────────────────────────────┘
```

When the paths look like this, the folder names become columns. The partition columns are not stored in the
files; their values come from the paths, and their types are detected from the values:

```sql
SELECT id, year, month FROM 'by_month/*/*/*.parquet' ORDER BY id;
```

```text
┌───────┬───────┬───────┐
│  id   │ year  │ month │
│ int32 │ int64 │ int64 │
├───────┼───────┼───────┤
│     1 │  2024 │     1 │
│     2 │  2024 │     1 │
│     3 │  2024 │     2 │
│     4 │  2024 │     2 │
└───────┴───────┴───────┘
```

`hive_partitioning = false` turns this off, and `hive_partitioning = true` turns it on when it is not detected.
`hive_types` gives the partition columns' types yourself, and `hive_types_autocast = false` keeps them all
VARCHAR:

```sql
SELECT id, year, month
FROM read_parquet(
    'by_month/*/*/*.parquet', hive_types = {year: INTEGER, month: VARCHAR}
)
ORDER BY id
LIMIT 2;
```

```text
┌───────┬───────┬─────────┐
│  id   │ year  │  month  │
│ int32 │ int32 │ varchar │
├───────┼───────┼─────────┤
│     1 │  2024 │ 1       │
│     2 │  2024 │ 1       │
└───────┴───────┴─────────┘
```

A filter on a partition column is applied to the paths before any file is opened, so files whose folder does
not match are not read at all. `EXPLAIN` shows it as `File Filters` and how many files are left:

```sql
EXPLAIN SELECT id FROM 'by_month/*/*/*.parquet' WHERE month = 2;
```

```text
╭─ Parquet Scan ──────────╮
│ Function: PARQUET_SCAN  │
│ Projections: id         │
│ File Filters: month = 2 │
│ Scanning Files: 1/2     │
│ ~2 rows                 │
╰─────────────────────────╯
```

## Read options

| Option | Type | Default | Meaning |
|---|---|---|---|
| `binary_as_string` | BOOLEAN | `false` | Read binary columns that have no string annotation as VARCHAR instead of BLOB |
| `filename` | BOOLEAN or VARCHAR | `false` | Add a column with the file name; a string names the column |
| `file_row_number` | BOOLEAN | `false` | Add a column `file_row_number` with the row's position in its file |
| `hive_partitioning` | BOOLEAN | detected | Read `column=value` folder names as columns |
| `hive_types` | STRUCT | | The types of the partition columns, as `{name: TYPE, ...}` |
| `hive_types_autocast` | BOOLEAN | `true` | Detect the partition columns' types; `false` keeps them VARCHAR |
| `union_by_name` | BOOLEAN | `false` | Match the columns of several files by name |
| `allow_empty` | BOOLEAN | `false` | Return no rows instead of an error when a glob matches no file |
| `schema` | MAP | | Read the columns by Parquet field id, with the names and types given (see below) |

`binary_as_string` reads a BLOB column as text:

```sql
COPY (SELECT 'hello'::BLOB AS b) TO 'bin.parquet';
SELECT b, typeof(b) AS type
FROM read_parquet('bin.parquet', binary_as_string = true);
```

```text
┌─────────┬─────────┐
│    b    │  type   │
│ varchar │ varchar │
├─────────┼─────────┤
│ hello   │ VARCHAR │
└─────────┴─────────┘
```

`schema` maps Parquet field ids to columns: each entry is `field_id: {name: ..., type: ..., default_value: ...}`.
A column whose field id is not in the file gets its `default_value`. The file needs field ids, which
[`FIELD_IDS`](#write-options) writes:

```sql
COPY (SELECT 1 AS a, 'x' AS b) TO 'ids.parquet' (FIELD_IDS {a: 0, b: 1});
SELECT * FROM read_parquet('ids.parquet', schema = MAP {
    0: {name: 'id',    type: 'BIGINT',  default_value: NULL},
    1: {name: 'label', type: 'VARCHAR', default_value: NULL},
    5: {name: 'extra', type: 'INTEGER', default_value: 42}
});
```

```text
┌───────┬─────────┬───────┐
│  id   │  label  │ extra │
│ int64 │ varchar │ int32 │
├───────┼─────────┼───────┤
│     1 │ x       │    42 │
└───────┴─────────┴───────┘
```

## What the scan skips

A Parquet scan reads as little of the file as it can:

- **Columns.** Only the columns the query uses are read. Each column is stored apart from the others, so the
  rest of the file is not touched.
- **Filters.** A filter on a column is pushed into the scan and applied as the data is read.
- **Row groups.** A file is split into row groups, and each row group stores the minimum and maximum of every
  column. A row group whose range cannot match the filter is skipped without reading it. For a filter of the
  form `column = constant` or `column IN (...)`, the scan also checks the row group's Bloom filter when the file
  has one.

`EXPLAIN` shows the columns read (`Projections`) and the filters pushed into the scan:

```sql
COPY (SELECT range AS n FROM range(10000))
TO 'numbers.parquet' (ROW_GROUP_SIZE 2048);
EXPLAIN SELECT n FROM 'numbers.parquet' WHERE n BETWEEN 3000 AND 3010;
```

```text
╭─ Parquet Scan ───────────────────────╮
│ Function: PARQUET_SCAN               │
│ Projections: n                       │
│ Filters: (n >= 3000) AND (n <= 3010) │
│ ~2,000 rows                          │
╰──────────────────────────────────────╯
```

`EXPLAIN ANALYZE` runs the query and shows how many row groups were read. Here only one of the five row groups
can hold values between 3000 and 3010:

```sql,no-run
EXPLAIN ANALYZE SELECT n FROM 'numbers.parquet' WHERE n BETWEEN 3000 AND 3010;
```

```text,no-check
╭─ Summary ───────────╮
│ Total Time: 0.0104s │
╰─────────────────────╯
╭─ Table Scan ─────────────────────────╮
│ Function: PARQUET_SCAN               │
│ Projections: n                       │
│ Filters: (n >= 3000) AND (n <= 3010) │
│ Row Groups Scanned: 1 / 5            │
│ Total Files Read: 1                  │
│ 11 rows                              │
╰──────────────────────────────────────╯
```

Row groups are skipped best when the data is sorted, or at least clustered, on the column you filter on.
Write it with `ORDER BY` in the `COPY` query to get that.

## Inspect a file

These table functions read a file's metadata without reading its data. Each takes a file name, a glob or a
list, and returns one or more rows per file.

| Function | Returns |
|---|---|
| `parquet_metadata(files)` | One row per column per row group: types, statistics (`stats_min`, `stats_max`, `stats_null_count`), compression, encodings, sizes and offsets |
| `parquet_schema(files)` | One row per element of the file's schema: Parquet type, converted and logical type, field id, and the SQL type it is read as |
| `parquet_file_metadata(files)` | One row per file: writer, number of rows and row groups, format version, sizes |
| `parquet_kv_metadata(files)` | One row per key–value pair stored in the file footer |
| `parquet_full_metadata(files)` | One row per file, with the results of the four functions above as columns of lists and structs |
| `parquet_bloom_probe(files, column, value)` | One row per row group, with `bloom_filter_excludes` true when the row group's Bloom filter rules the value out |

`parquet_metadata` shows the statistics that row group skipping uses:

```sql
SELECT row_group_id, row_group_num_rows, path_in_schema, type, stats_min,
       stats_max, compression
FROM parquet_metadata('sales.parquet');
```

```text
┌──────────────┬────────────────────┬────────────────┬────────────┬────────────┬────────────┬─────────────┐
│ row_group_id │ row_group_num_rows │ path_in_schema │    type    │ stats_min  │ stats_max  │ compression │
│    int64     │       int64        │    varchar     │  varchar   │  varchar   │  varchar   │   varchar   │
├──────────────┼────────────────────┼────────────────┼────────────┼────────────┼────────────┼─────────────┤
│            0 │                  4 │ id             │ INT32      │ 1          │ 4          │ SNAPPY      │
│            0 │                  4 │ region         │ BYTE_ARRAY │ east       │ south      │ SNAPPY      │
│            0 │                  4 │ day            │ INT32      │ 2024-01-05 │ 2024-02-20 │ SNAPPY      │
│            0 │                  4 │ amount         │ INT32      │ 42.25      │ 310.00     │ SNAPPY      │
└──────────────┴────────────────────┴────────────────┴────────────┴────────────┴────────────┴─────────────┘
```

`parquet_schema` shows how each column is stored and the type it is read as:

```sql
SELECT name, type, converted_type, pintaildb_type
FROM parquet_schema('sales.parquet');
```

```text
┌──────────────────┬────────────┬────────────────┬────────────────┐
│       name       │    type    │ converted_type │ pintaildb_type │
│     varchar      │  varchar   │    varchar     │    varchar     │
├──────────────────┼────────────┼────────────────┼────────────────┤
│ pintaildb_schema │ NULL       │ NULL           │ NULL           │
│ id               │ INT32      │ INT_32         │ INTEGER        │
│ region           │ BYTE_ARRAY │ UTF8           │ VARCHAR        │
│ day              │ INT32      │ DATE           │ DATE           │
│ amount           │ INT32      │ DECIMAL        │ DECIMAL(5,2)   │
└──────────────────┴────────────┴────────────────┴────────────────┘
```

`parquet_file_metadata` gives one row per file:

```sql
SELECT file_name, num_rows, num_row_groups, format_version
FROM parquet_file_metadata('part*.parquet');
```

```text
┌───────────────┬──────────┬────────────────┬────────────────┐
│   file_name   │ num_rows │ num_row_groups │ format_version │
│    varchar    │  int64   │     int64      │     int64      │
├───────────────┼──────────┼────────────────┼────────────────┤
│ part1.parquet │        2 │              1 │              1 │
│ part2.parquet │        2 │              1 │              1 │
└───────────────┴──────────┴────────────────┴────────────────┘
```

`parquet_kv_metadata` returns the keys and values as BLOB; cast them to VARCHAR to read them. The
[`KV_METADATA`](#write-options) option of `COPY` writes them:

```sql
COPY sales
TO 'tagged.parquet' (KV_METADATA {source: 'crm', owner: 'sales team'});
SELECT key::VARCHAR AS key, value::VARCHAR AS value
FROM parquet_kv_metadata('tagged.parquet');
```

```text
┌─────────┬────────────┐
│   key   │   value    │
│ varchar │  varchar   │
├─────────┼────────────┤
│ source  │ crm        │
│ owner   │ sales team │
└─────────┴────────────┘
```

`parquet_bloom_probe` tells whether a value can be in each row group. PintailDB writes a Bloom filter for each
dictionary-encoded column, which most text columns with repeated values are:

```sql
COPY (SELECT 'k' || (range % 50) AS k FROM range(5000)) TO 'keys.parquet';
SELECT * FROM parquet_bloom_probe('keys.parquet', 'k', 'zzz');
```

```text
┌──────────────┬──────────────┬───────────────────────┐
│  file_name   │ row_group_id │ bloom_filter_excludes │
│   varchar    │    int64     │        boolean        │
├──────────────┼──────────────┼───────────────────────┤
│ keys.parquet │            0 │ true                  │
└──────────────┴──────────────┴───────────────────────┘
```

## Write files

`COPY` writes a table or the result of a query to a Parquet file. The format is chosen from the `.parquet`
extension, or set with `FORMAT parquet`:

```sql
COPY sales TO 'sales.parquet';
COPY (SELECT region, sum(amount) AS total FROM sales GROUP BY region)
TO 'totals.data' (FORMAT parquet);
SELECT * FROM read_parquet('totals.data') ORDER BY region;
```

```text
┌─────────┬───────────────┐
│ region  │     total     │
│ varchar │ decimal(38,2) │
├─────────┼───────────────┤
│ east    │        310.00 │
│ north   │        162.75 │
│ south   │         80.00 │
└─────────┴───────────────┘
```

The options that all formats share (`PARTITION_BY`, `OVERWRITE`, `FILENAME_PATTERN`, `RETURN_FILES`, ...) are
described in [COPY, EXPORT and IMPORT DATABASE](copy.md). The options below are for Parquet.

### Compression

`COMPRESSION` sets the codec used for the data pages: `snappy` (the default), `zstd`, `gzip`, `brotli`,
`lz4` (written as LZ4_RAW), `lz4_raw` or `uncompressed`. `COMPRESSION_LEVEL` sets the level for `zstd`.

```sql
COPY sales
TO 'sales_zstd.parquet' (FORMAT parquet, COMPRESSION zstd, COMPRESSION_LEVEL 9);
COPY sales TO 'sales_gzip.parquet' (FORMAT parquet, COMPRESSION gzip);
COPY sales TO 'sales_plain.parquet' (FORMAT parquet, COMPRESSION uncompressed);
SELECT DISTINCT file_name, compression
FROM parquet_metadata('sales_*.parquet')
ORDER BY file_name;
```

```text
┌─────────────────────┬──────────────┐
│      file_name      │ compression  │
│       varchar       │   varchar    │
├─────────────────────┼──────────────┤
│ sales_gzip.parquet  │ GZIP         │
│ sales_plain.parquet │ UNCOMPRESSED │
│ sales_zstd.parquet  │ ZSTD         │
└─────────────────────┴──────────────┘
```

`zstd` usually gives smaller files than `snappy` for a little more time to write.

### Row groups and file size

`ROW_GROUP_SIZE` sets the number of rows per row group (122,880 by default). The rows are written in vectors
of 2,048, so the size is in effect rounded up to a multiple of 2,048. Smaller row groups let filters skip more
precisely; larger ones compress better.

```sql
COPY (SELECT range AS n FROM range(10000))
TO 'groups.parquet' (ROW_GROUP_SIZE 4096);
SELECT row_group_id, row_group_num_rows FROM parquet_metadata('groups.parquet');
```

```text
┌──────────────┬────────────────────┐
│ row_group_id │ row_group_num_rows │
│    int64     │       int64        │
├──────────────┼────────────────────┤
│            0 │               4096 │
│            1 │               4096 │
│            2 │               1808 │
└──────────────┴────────────────────┘
```

`ROW_GROUP_SIZE_BYTES` limits row groups by size instead, for example `'100MB'`. `FILE_SIZE_BYTES` and
`ROW_GROUPS_PER_FILE` split the output into several files; the target is then a folder:

```sql
COPY (SELECT range AS n FROM range(10000))
TO 'split' (FORMAT parquet, ROW_GROUP_SIZE 2048, ROW_GROUPS_PER_FILE 2);
SELECT * FROM glob('split/*');
```

```text
┌──────────────────────┐
│         file         │
│       varchar        │
├──────────────────────┤
│ split/data_0.parquet │
│ split/data_1.parquet │
│ split/data_2.parquet │
└──────────────────────┘
```

### Partitioned output

`PARTITION_BY` writes one folder per value of the given columns, in the Hive layout that the reader
understands. The partition columns are left out of the files, as their values are in the folder names.

```sql
COPY sales TO 'by_region' (FORMAT parquet, PARTITION_BY (region));
SELECT * FROM glob('by_region/*/*');
```

```text
┌───────────────────────────────────────┐
│                 file                  │
│                varchar                │
├───────────────────────────────────────┤
│ by_region/region=east/data_0.parquet  │
│ by_region/region=north/data_0.parquet │
│ by_region/region=south/data_0.parquet │
└───────────────────────────────────────┘
```

```sql
SELECT * FROM 'by_region/*/*.parquet' WHERE region = 'north';
```

```text
┌───────┬────────────┬──────────────┬─────────┐
│  id   │    day     │    amount    │ region  │
│ int32 │    date    │ decimal(5,2) │ varchar │
├───────┼────────────┼──────────────┼─────────┤
│     1 │ 2024-01-05 │       120.50 │ north   │
│     3 │ 2024-02-11 │        42.25 │ north   │
└───────┴────────────┴──────────────┴─────────┘
```

### Metadata and field ids

`KV_METADATA` stores key–value pairs in the file footer (see `parquet_kv_metadata` [above](#inspect-a-file)).
`FIELD_IDS` gives each column a Parquet field id, which some readers use to match columns: a struct of column
names to ids, or `'auto'` to number the columns from 0.

```sql
COPY sales
TO 'with_ids.parquet' (FIELD_IDS {id: 10, region: 11, day: 12, amount: 13});
SELECT name, field_id
FROM parquet_schema('with_ids.parquet')
WHERE field_id IS NOT NULL;
```

```text
┌─────────┬──────────┐
│  name   │ field_id │
│ varchar │  int64   │
├─────────┼──────────┤
│ id      │       10 │
│ region  │       11 │
│ day     │       12 │
│ amount  │       13 │
└─────────┴──────────┘
```

### Return statistics

`RETURN_STATS` makes `COPY` return a row per file written, with its size and the statistics of every column,
instead of nothing:

```sql
COPY (SELECT id FROM sales) TO 'stats.parquet' (RETURN_STATS);
```

```text
┌───────────────┬───────┬─────────────────┬───────────────────┬─────────────────────────────────────────────────────────────────────────────────────────────────────────────────┬───────────────────────┬───────────────────────┐
│   filename    │ count │ file_size_bytes │ footer_size_bytes │                                                column_statistics                                                │    partition_keys     │      extra_info       │
│    varchar    │ int64 │      int64      │       int64       │                                       map(varchar, map(varchar, varchar))                                       │ map(varchar, varchar) │ map(varchar, variant) │
├───────────────┼───────┼─────────────────┼───────────────────┼─────────────────────────────────────────────────────────────────────────────────────────────────────────────────┼───────────────────────┼───────────────────────┤
│ stats.parquet │     4 │             216 │               169 │ {'"id"'={column_size_bytes=35, max=4, max_is_exact=true, min=1, min_is_exact=true, null_count=0, num_values=4}} │ NULL                  │ {row_group_count=1}   │
└───────────────┴───────┴─────────────────┴───────────────────┴─────────────────────────────────────────────────────────────────────────────────────────────────────────────────┴───────────────────────┴───────────────────────┘
```

### Write options

| Option | Default | Meaning |
|---|---|---|
| `COMPRESSION` (or `CODEC`) | `snappy` | `snappy`, `zstd`, `gzip`, `brotli`, `lz4`, `lz4_raw` or `uncompressed` |
| `COMPRESSION_LEVEL` | | The `zstd` level, up to 22 |
| `ROW_GROUP_SIZE` | 122880 | Rows per row group |
| `ROW_GROUP_SIZE_BYTES` | | Bytes per row group, such as `'64MB'` |
| `ROW_GROUPS_PER_FILE` | | Start a new file after this many row groups |
| `FILE_SIZE_BYTES` | | Start a new file after about this many bytes |
| `PER_THREAD_OUTPUT` | `false` | Write one file per thread into a folder |
| `KV_METADATA` | | A struct of key–value pairs for the footer |
| `FIELD_IDS` | | A struct of column names to field ids, or `'auto'` |
| `PARQUET_VERSION` | `v1` | `v1` or `v2` (the newer data page format) |
| `WRITE_BLOOM_FILTER` | `true` | Write Bloom filters for dictionary-encoded columns |
| `BLOOM_FILTER_FALSE_POSITIVE_RATIO` | 0.01 | The false positive rate the Bloom filters are sized for |
| `DICTIONARY_SIZE_LIMIT` | | The largest dictionary per column; `0` turns dictionary encoding off |
| `WRITE_TIMESTAMP_AS_INT96` | `false` | Store timestamps in the legacy INT96 type, for old readers |
| `RETURN_STATS` | `false` | Return the files written with their column statistics |

## Types

Each SQL type is written as the matching Parquet type, and read back as the same SQL type:

| SQL type | Stored as |
|---|---|
| BOOLEAN | BOOLEAN |
| TINYINT, SMALLINT, INTEGER, and the unsigned types up to UBIGINT | INT32 or INT64 with an integer annotation |
| BIGINT | INT64 |
| FLOAT, DOUBLE | FLOAT, DOUBLE |
| DECIMAL | INT32, INT64 or fixed-length bytes, with the decimal annotation |
| HUGEINT, UHUGEINT | 16 bytes of fixed length, with the annotation DECIMAL(38, 0) if no value has more digits |
| VARCHAR | BYTE_ARRAY (UTF8) |
| BLOB | BYTE_ARRAY |
| DATE | INT32 (DATE) |
| TIME | INT64 (TIME, microseconds) |
| TIMESTAMP, TIMESTAMP WITH TIME ZONE | INT64 (TIMESTAMP, microseconds; adjusted to UTC for the time zone type) |
| TIMESTAMP_NS | INT64 (TIMESTAMP, nanoseconds) |
| INTERVAL | 12-byte fixed-length (INTERVAL) |
| UUID | 16-byte fixed-length (UUID) |
| LIST, STRUCT, MAP | Parquet LIST, group, MAP |

Some types have no Parquet equivalent and are written as another type, such as ENUM as VARCHAR.

HUGEINT, which is also the type of a `sum` of integers, and UHUGEINT are read back as what they were, with all their
digits. Other programs read them as DECIMAL(38, 0). If a value of the column has more than 38 digits, they get 16
bytes for each value instead, and so they do for the address of an INET. For a program that needs a DOUBLE, cast the
column: `COPY (SELECT sum(x)::DOUBLE AS total FROM t) TO 'total.parquet'`.

Files of version 0.4 and earlier have a DOUBLE for these types. In a scan of several files the first one decides the type,
so with an old file first all values are read as DOUBLE, and with `union_by_name = true` wherever there is an old file.

Reading converts the other way too: a file's INT96 timestamps are read as TIMESTAMP.

See [Data types](../sql/types/index.html) for the SQL types.
