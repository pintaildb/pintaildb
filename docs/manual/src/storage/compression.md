# Compression

PintailDB compresses the tables of a database file column by column. This page lists the compression methods,
explains how PintailDB picks one, and shows how to see and change what a table uses. For the layout of the
file around them, see [The database file](file.md).

## How a method is chosen

Each column of each row group (122,880 rows) is compressed on its own, when a
[checkpoint](file.md#the-write-ahead-log-and-checkpoints) writes it to the file. PintailDB tries every method
that can store the column's type on the values at hand, estimates the size each would give, and keeps the
smallest. So two row groups of one column can use different methods, and a column whose values change
character over the table can change method along the way. Compression needs no setup.

Compression applies to database files. Tables of a database in memory keep their data uncompressed.

To see it at work, attach a file and fill a table with columns of different kinds:

```sql
ATTACH 'sensors.db';
USE sensors;
CREATE TABLE readings AS
SELECT range AS id,
       42 AS sensor,
       range // 10000 AS batch,
       ['north', 'south', 'east', 'west'][range % 4 + 1] AS region,
       'device-' || (range % 1000) AS device,
       md5(range::VARCHAR) AS checksum,
       (range % 997) * 0.01::DOUBLE AS temperature,
       sqrt(range) AS reading,
       range < 100 AS warm_up,
       CASE WHEN range % 1000 = 0 THEN NULL ELSE range END AS sparse_nulls
FROM range(200000);
CHECKPOINT;
```

## See what a table uses

`pragma_storage_info('table')` lists every segment of a table with the method that compressed it, in the
column `compression`. It has one row per segment, so group it by column and method:

```sql
SELECT column_name, compression, count(*) AS segments
FROM pragma_storage_info('readings')
WHERE segment_type <> 'VALIDITY'
GROUP BY column_name, compression
ORDER BY min(column_id), compression;
```

```text
┌──────────────┬─────────────┬──────────┐
│ column_name  │ compression │ segments │
│   varchar    │   varchar   │  int64   │
├──────────────┼─────────────┼──────────┤
│ id           │ BitPacking  │        2 │
│ sensor       │ Constant    │        2 │
│ batch        │ RLE         │        2 │
│ region       │ DICT_FSST   │        2 │
│ device       │ DICT_FSST   │        2 │
│ checksum     │ DICT_FSST   │       15 │
│ temperature  │ ALP         │        2 │
│ reading      │ ALPRD       │        6 │
│ warm_up      │ Constant    │        1 │
│ warm_up      │ RLE         │        1 │
│ sparse_nulls │ BitPacking  │        2 │
└──────────────┴─────────────┴──────────┘
  11 rows                     3 columns
```

The 200,000 rows are in two row groups, so most columns have two segments. `sensor` has one value, stored
once per row group (`Constant`). `batch` changes every 10,000 rows (`RLE`). `id` counts up, so each value
fits in a few bits (`BitPacking`). The strings go into a dictionary (`DICT_FSST`). `temperature` holds
decimals with two digits (`ALP`), and `reading`, square roots, holds arbitrary floating-point numbers
(`ALPRD`). `warm_up` is true only in the first 100 rows: runs in the first row group (`RLE`), one value in the
second (`Constant`).

The rows with `segment_type` `VALIDITY` describe which values are NULL. They are compressed too:

```sql
SELECT column_name, compression, count(*) AS segments
FROM pragma_storage_info('readings')
WHERE segment_type = 'VALIDITY' AND column_name IN ('id', 'sparse_nulls')
GROUP BY column_name, compression
ORDER BY column_name;
```

```text
┌──────────────┬─────────────┬──────────┐
│ column_name  │ compression │ segments │
│   varchar    │   varchar   │  int64   │
├──────────────┼─────────────┼──────────┤
│ id           │ Constant    │        2 │
│ sparse_nulls │ Roaring     │        2 │
└──────────────┴─────────────┴──────────┘
```

## The methods

| Method | Used for | How it works |
|---|---|---|
| `Constant` | any type | the segment holds one value, stored once; for validity, a segment with no NULLs or only NULLs |
| `RLE` | numbers, dates, times, booleans | runs of equal values, stored as value and run length |
| `BitPacking` | integers, dates, times, decimals, booleans | each value in as few bits as its range needs, after subtracting the minimum or the difference to the previous value |
| `ALP` | `FLOAT`, `DOUBLE` | floating-point numbers that are decimals at heart (such as `20.5` or `9.97`), stored as small integers |
| `ALPRD` | `FLOAT`, `DOUBLE` | other floating-point numbers: the shared front bits of the values go into a dictionary |
| `DICT_FSST` | `VARCHAR`, `BLOB` | a dictionary of the distinct strings, with the strings themselves compressed by FSST, a table of frequent substrings |
| `ZSTD` | `VARCHAR`, `BLOB` | general-purpose Zstandard compression of the strings |
| `Dictionary`, `FSST` | `VARCHAR`, `BLOB` | the string methods of storage versions before `v1.3.0`: a dictionary, or FSST on its own |
| `Roaring` | validity, booleans | sets of rows as Roaring bitmaps |
| `Uncompressed` | any type | the values as they are, when no method makes them smaller |

Lists, structs and arrays are stored as a column for each part (the list offsets, the child values, each field),
and each of those is compressed as above. `column_path` tells the parts apart:

```sql
CREATE TABLE nested AS
SELECT [range % 3, 1] AS pair, {'kind': 7, 'n': range} AS info
FROM range(10000);
CHECKPOINT;
SELECT column_name, column_path, segment_type, compression
FROM pragma_storage_info('nested')
WHERE segment_type <> 'VALIDITY'
ORDER BY column_id, column_path;
```

```text
┌─────────────┬─────────────┬──────────────┬─────────────┐
│ column_name │ column_path │ segment_type │ compression │
│   varchar   │   varchar   │   varchar    │   varchar   │
├─────────────┼─────────────┼──────────────┼─────────────┤
│ pair        │ [0, 1]      │ BIGINT       │ BitPacking  │
│ pair        │ [0]         │ BIGINT[]     │ BitPacking  │
│ info        │ [1, 1]      │ INTEGER      │ Constant    │
│ info        │ [1, 2]      │ BIGINT       │ BitPacking  │
└─────────────┴─────────────┴──────────────┴─────────────┘
```

## Force a method

The setting `force_compression` makes later checkpoints use one method wherever it can store the column's
type. Where it can't, PintailDB chooses as usual. `RESET force_compression` (or the value `'auto'`) goes back
to choosing. It is mostly useful to compare methods:

```sql
SET force_compression = 'uncompressed';
CREATE TABLE plain AS SELECT range % 4 AS g FROM range(200000);
CHECKPOINT;
RESET force_compression;
CREATE TABLE chosen AS SELECT range % 4 AS g FROM range(200000);
CHECKPOINT;
SELECT table_name, compression, sum(count) AS rows
FROM (SELECT 'plain' AS table_name, * FROM pragma_storage_info('plain')
      UNION ALL
      SELECT 'chosen', * FROM pragma_storage_info('chosen'))
WHERE segment_type <> 'VALIDITY'
GROUP BY table_name, compression
ORDER BY table_name;
```

```text
┌────────────┬──────────────┬────────┐
│ table_name │ compression  │  rows  │
│  varchar   │   varchar    │ int128 │
├────────────┼──────────────┼────────┤
│ chosen     │ BitPacking   │ 200000 │
│ plain      │ Uncompressed │ 200000 │
└────────────┴──────────────┴────────┘
```

The values are the method names in lower case: `uncompressed`, `rle`, `bitpacking`, `alp`, `alprd`,
`dict_fsst`, `zstd`, `roaring`, and `dictionary` and `fsst` for files of older storage versions. A name that
isn't a method is an error:

```sql
SET force_compression = 'gzip';
```

```text
Not implemented Error: Enum value: unrecognized value "gzip" for enum "CompressionType"

Candidates: "ALP"
```

`constant` and `empty` can't be forced, nor the old floating-point methods `chimp` and `patas`, which
PintailDB no longer writes:

```sql
SET force_compression = 'chimp';
```

```text
Parser Error: Attempted to force a deprecated compression type (Chimp)
```

## Choose a method for a column

`USING COMPRESSION` after a column's type in `CREATE TABLE` fixes the method of that column, in place of
`force_compression`. It is kept with the table, and shown in its `CREATE TABLE` statement:

```sql
CREATE TABLE tagged (
    code INTEGER USING COMPRESSION bitpacking,
    name VARCHAR USING COMPRESSION zstd
);
INSERT INTO tagged SELECT range % 3, 'item-' || (range % 10) FROM range(10000);
CHECKPOINT;
SELECT column_name, compression
FROM pragma_storage_info('tagged')
WHERE segment_type <> 'VALIDITY';
```

```text
┌─────────────┬─────────────┐
│ column_name │ compression │
│   varchar   │   varchar   │
├─────────────┼─────────────┤
│ code        │ BitPacking  │
│ name        │ ZSTD        │
└─────────────┴─────────────┘
```

```sql
SELECT sql FROM pintaildb_tables() WHERE table_name = 'tagged';
```

```text
┌────────────────────────────────────────────────────────────────────────────────────────────────────────┐
│                                                  sql                                                   │
│                                                varchar                                                 │
├────────────────────────────────────────────────────────────────────────────────────────────────────────┤
│ CREATE TABLE tagged(code INTEGER USING COMPRESSION BitPacking, "name" VARCHAR USING COMPRESSION ZSTD); │
└────────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

The methods that the file's storage version no longer writes can't be chosen:

```sql
CREATE TABLE old_style (name VARCHAR USING COMPRESSION dictionary);
```

```text
Binder Error: Can't compress using user-provided compression type 'Dictionary', that type is deprecated and only has decompress support
```

## Turn methods off

The setting `disabled_compression_methods` takes a comma-separated list of methods that PintailDB must not
choose. With bit packing off, the integers of `id` are stored uncompressed, since no other method makes them
smaller:

```sql
SET disabled_compression_methods = 'bitpacking';
CREATE TABLE ids AS SELECT range AS id FROM range(200000);
CHECKPOINT;
RESET disabled_compression_methods;
SELECT column_name, compression, count(*) AS segments
FROM pragma_storage_info('ids')
WHERE segment_type <> 'VALIDITY'
GROUP BY ALL;
```

```text
┌─────────────┬──────────────┬──────────┐
│ column_name │ compression  │ segments │
│   varchar   │   varchar    │  int64   │
├─────────────┼──────────────┼──────────┤
│ id          │ Uncompressed │        7 │
└─────────────┴──────────────┴──────────┘
```

## Storage versions and compression

Files of an older [storage version](file.md#storage-versions) can only use the methods that version knows:

- Strings use `Dictionary` and `FSST` before `v1.3.0`, with `ZSTD` from `v1.2.0`; from `v1.3.0` on they use
  `DICT_FSST` and `ZSTD`.
- Validity uses `Roaring` from `v1.2.0`, booleans from `v1.5.0`.

```sql
ATTACH 'legacy.db' (STORAGE_VERSION 'v1.0.0');
CREATE TABLE legacy.labels AS
SELECT 'device-' || (range % 1000) AS device, md5(range::VARCHAR) AS checksum
FROM range(50000);
CHECKPOINT legacy;
SELECT column_name, compression, count(*) AS segments
FROM pragma_storage_info('legacy.labels')
WHERE segment_type <> 'VALIDITY'
GROUP BY column_name, compression
ORDER BY column_name;
```

```text
┌─────────────┬─────────────┬──────────┐
│ column_name │ compression │ segments │
│   varchar   │   varchar   │  int64   │
├─────────────┼─────────────┼──────────┤
│ checksum    │ FSST        │        4 │
│ device      │ Dictionary  │        1 │
└─────────────┴─────────────┴──────────┘
```
