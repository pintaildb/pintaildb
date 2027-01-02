---
title: "Large and messy Parquet files, from first query to production"
date: 2027-01-02
summary: "Columns that were renamed, dates stored as text, repeated rows, damaged files, more data than memory. How to look at such a folder, clean it, and turn the clean-up into a job you can trust."
---

Parquet files have names and types for their columns, so they look tidy. A folder of them often isn't. Someone renamed a column
in September. One export wrote amounts as text. A file was sent twice, another was cut off during the upload, and the whole
folder is larger than your computer's memory.

This article takes one such folder and works through it in three levels. Stop at the one you need:

- **Beginner:** look at the files, and find out what is wrong with them.
- **Intermediate:** make one clean table out of them, without losing rows silently.
- **Professional:** handle damaged files and more data than memory, write files that are fast to query, and run it all as a job.

You need only the [PintailDB shell](../getting-started/install.md). The examples ran on version 0.4.2, and you can type them in
yourself: the first step makes the messy files.

## The folder

Here are the orders of a small online shop in 2025: 1.2 million of them, exported in three parts. Start the shell with a
database file, so that what you define is still there tomorrow. In an empty folder:

```bash,run
mkdir -p raw
```

```bash
pintaildb shop.db
```

<details>
<summary>The SQL that makes the files</summary>

<!-- doccheck: db shop.db -->

```sql
-- pick() gives numbers that look random, but are the same on every run
CREATE MACRO pick(n, salt, k) AS (hash(n * 31 + salt) % k)::BIGINT;

CREATE TEMP TABLE orders AS
SELECT range AS order_id,
       'C' || lpad(pick(range, 1, 50000)::VARCHAR, 5, '0') AS customer,
       ['DE', 'FR', 'IN', 'US', 'BR'][pick(range, 2, 5) + 1] AS country,
       (pick(range, 3, 200000) + 100) / 100 AS amount,
       TIMESTAMP '2025-01-01' + to_seconds(range * 26) AS ordered_at
FROM range(1200000);

-- January to April: as it should be
COPY (SELECT * FROM orders WHERE month(ordered_at) <= 4)
TO 'raw/2025-a.parquet';

-- May to August: amounts and dates are text, and there is a new column
COPY (
    SELECT order_id, customer, country,
           CASE WHEN pick(order_id, 4, 500) = 0 THEN 'N/A'
                ELSE format('{:,.2f}', amount) END AS amount,
           CASE WHEN pick(order_id, 5, 2) = 0
                THEN strftime(ordered_at, '%Y-%m-%d %H:%M:%S')
                ELSE strftime(ordered_at, '%d/%m/%Y %H:%M') END AS ordered_at,
           CASE WHEN pick(order_id, 6, 10) = 0 THEN 'SPRING' END AS coupon
    FROM orders WHERE month(ordered_at) BETWEEN 5 AND 8
) TO 'raw/2025-b.parquet';

-- September to December: a renamed column, and untidy countries
COPY (
    SELECT order_id, customer AS customer_id,
           CASE pick(order_id, 7, 4) WHEN 0 THEN lower(country)
                WHEN 1 THEN country || ' ' WHEN 2 THEN ''
                ELSE country END AS country,
           amount, ordered_at, NULL::VARCHAR AS coupon
    FROM orders WHERE month(ordered_at) >= 9
) TO 'raw/2025-c.parquet';

-- the last days of December, corrected and sent again
COPY (
    SELECT order_id, customer AS customer_id, country, amount, ordered_at,
           NULL::VARCHAR AS coupon
    FROM orders WHERE ordered_at >= '2025-12-20'
) TO 'raw/2025-c-resent.parquet';
```

</details>

## Level 1: look before you load

### Ask a file what it holds

A Parquet file is queried by its name. There is nothing to import and no schema to declare:

```sql
SELECT * FROM 'raw/2025-a.parquet' LIMIT 3;
```

```text
┌──────────┬──────────┬─────────┬─────────┬─────────────────────┐
│ order_id │ customer │ country │ amount  │     ordered_at      │
│  int64   │ varchar  │ varchar │ double  │      timestamp      │
├──────────┼──────────┼─────────┼─────────┼─────────────────────┤
│        0 │ C08352   │ BR      │ 1190.82 │ 2025-01-01 00:00:00 │
│        1 │ C18879   │ IN      │  244.84 │ 2025-01-01 00:00:26 │
│        2 │ C07216   │ US      │  133.04 │ 2025-01-01 00:00:52 │
└──────────┴──────────┴─────────┴─────────┴─────────────────────┘
```

`DESCRIBE` lists the columns and their types:

```sql
DESCRIBE SELECT * FROM 'raw/2025-b.parquet';
```

```text
┌────────────────────┐
│ raw/2025-b.parquet │
│                    │
│ order_id   bigint  │
│ customer   varchar │
│ country    varchar │
│ amount     varchar │
│ ordered_at varchar │
│ coupon     varchar │
└────────────────────┘
```

There is the first problem: `amount` and `ordered_at` are text here.

Always look with `LIMIT`, and name the columns you need in real queries. Parquet stores each column apart, so a query that names
two of fifty columns leaves the other 48 on the disk.

### Ask all files at once

A large file tells you about itself without being read, because its size, columns and row counts are in a small footer at its end.
This takes moments even for a folder of many gigabytes:

```sql
SELECT file_name, num_rows, num_row_groups
FROM parquet_file_metadata('raw/*.parquet');
```

```text
┌───────────────────────────┬──────────┬────────────────┐
│         file_name         │ num_rows │ num_row_groups │
│          varchar          │  int64   │     int64      │
├───────────────────────────┼──────────┼────────────────┤
│ raw/2025-a.parquet        │   398770 │              4 │
│ raw/2025-b.parquet        │   408738 │              4 │
│ raw/2025-c-resent.parquet │    26953 │              1 │
│ raw/2025-c.parquet        │   392492 │              4 │
└───────────────────────────┴──────────┴────────────────┘
```

The most useful query of this article compares the columns of all files:

```sql
SELECT name, list_sort(list(DISTINCT pintaildb_type)) AS types,
       count(DISTINCT file_name) AS files
FROM parquet_schema('raw/*.parquet')
WHERE pintaildb_type IS NOT NULL
GROUP BY name
ORDER BY name;
```

```text
┌─────────────┬──────────────────────┬───────┐
│    name     │        types         │ files │
│   varchar   │      varchar[]       │ int64 │
├─────────────┼──────────────────────┼───────┤
│ amount      │ [DOUBLE, VARCHAR]    │     4 │
│ country     │ [VARCHAR]            │     4 │
│ coupon      │ [VARCHAR]            │     3 │
│ customer    │ [VARCHAR]            │     2 │
│ customer_id │ [VARCHAR]            │     2 │
│ order_id    │ [BIGINT]             │     4 │
│ ordered_at  │ [TIMESTAMP, VARCHAR] │     4 │
└─────────────┴──────────────────────┴───────┘
```

In a tidy folder, each column has one type and is in every file. Here two columns have two types, `coupon` is missing from one
file, and `customer` and `customer_id` are two names for the same thing.

### Read them together

By default, every file has to have the columns of the first one. Ours don't, so this is an error:

```sql
SELECT count(customer) FROM 'raw/*.parquet';
```

```text,no-check
Invalid Input Error: Failed to read file "raw/2025-c.parquet": schema mismatch in glob: column "customer" was read from the original file "raw/2025-a.parquet", but could not be found in file "raw/2025-c.parquet".
Candidate names: order_id, customer_id, country, amount, ordered_at, coupon
If you are trying to read files with different schemas, try setting union_by_name=True
```

`union_by_name = true` matches columns by their name instead, and fills those a file doesn't have with NULL. Where types differ,
it picks one that can hold both, which for a number and a text is text. `filename = true` adds the file each row came from. Use
both whenever you explore an unknown folder:

```sql
SELECT order_id, customer, customer_id, amount, ordered_at, filename
FROM read_parquet('raw/*.parquet', union_by_name = true, filename = true)
WHERE order_id IN (1, 500003, 1000000)
ORDER BY order_id;
```

```text
┌──────────┬──────────┬─────────────┬──────────┬─────────────────────┬────────────────────┐
│ order_id │ customer │ customer_id │  amount  │     ordered_at      │      filename      │
│  int64   │ varchar  │   varchar   │ varchar  │       varchar       │      varchar       │
├──────────┼──────────┼─────────────┼──────────┼─────────────────────┼────────────────────┤
│        1 │ C18879   │ NULL        │ 244.84   │ 2025-01-01 00:00:26 │ raw/2025-a.parquet │
│   500003 │ C09285   │ NULL        │ 1,850.98 │ 31/05/2025 11:07    │ raw/2025-b.parquet │
│  1000000 │ NULL     │ C36489      │ 1270.95  │ 2025-10-28 22:13:20 │ raw/2025-c.parquet │
└──────────┴──────────┴─────────────┴──────────┴─────────────────────┴────────────────────┘
```

One trap: `SELECT count(*)` over the folder works even without `union_by_name`, as it needs no columns. That it runs doesn't mean
that the files fit together.

## Level 2: one clean table

### Profile the values

Correct types don't make correct values, so look at those too. `SUMMARIZE` gives the smallest and largest value, the number of
different ones and the share of NULLs for each column of a file:

```sql,no-run
SUMMARIZE SELECT * FROM 'raw/2025-b.parquet';
```

Then ask about each column that looks odd. Which amounts are not numbers?

```sql
SELECT amount, count(*) AS n
FROM 'raw/2025-b.parquet'
WHERE try_cast(replace(amount, ',', '') AS DECIMAL(12, 2)) IS NULL
GROUP BY amount;
```

```text
┌─────────┬───────┐
│ amount  │   n   │
│ varchar │ int64 │
├─────────┼───────┤
│ N/A     │   829 │
└─────────┴───────┘
```

Which shapes do the dates have? Replacing every digit with a 9 turns 408,738 different texts into a short list:

```sql
SELECT regexp_replace(ordered_at, '[0-9]', '9', 'g') AS shape,
       count(*) AS n, min(ordered_at) AS example
FROM 'raw/2025-b.parquet'
GROUP BY shape
ORDER BY n DESC;
```

```text
┌─────────────────────┬────────┬─────────────────────┐
│        shape        │   n    │       example       │
│       varchar       │ int64  │       varchar       │
├─────────────────────┼────────┼─────────────────────┤
│ 99/99/9999 99:99    │ 204735 │ 01/05/2025 00:00    │
│ 9999-99-99 99:99:99 │ 204003 │ 2025-05-01 00:00:20 │
└─────────────────────┴────────┴─────────────────────┘
```

Is `01/05/2025` the first of May or the fifth of January? Don't guess. If one of the two parts goes above 12, that one is the day:

```sql
SELECT max(left(ordered_at, 2)::INTEGER) AS first_part,
       max(substr(ordered_at, 4, 2)::INTEGER) AS second_part
FROM 'raw/2025-b.parquet'
WHERE ordered_at LIKE '%/%';
```

```text
┌────────────┬─────────────┐
│ first_part │ second_part │
│   int32    │    int32    │
├────────────┼─────────────┤
│         31 │           8 │
└────────────┴─────────────┘
```

The day comes first.

Last, are there repeated orders?

```sql
SELECT count(*) AS n_rows, count(DISTINCT order_id) AS orders
FROM 'raw/*.parquet';
```

```text
┌─────────┬─────────┐
│ n_rows  │ orders  │
│  int64  │  int64  │
├─────────┼─────────┤
│ 1226953 │ 1200000 │
└─────────┴─────────┘
```

26,953 rows too many: exactly the rows of the file that was sent again.

### Write the rules down once

Put every repair in one view. It reads the raw files each time and changes nothing in them:

```sql
CREATE VIEW typed AS
SELECT order_id,
       coalesce(customer_id, customer) AS customer_id,
       nullif(upper(trim(country)), '') AS country,
       try_cast(replace(amount, ',', '') AS DECIMAL(12, 2)) AS amount,
       coalesce(
           try_cast(ordered_at AS TIMESTAMP),
           try_strptime(ordered_at, '%d/%m/%Y %H:%M')
       ) AS ordered_at,
       coupon,
       amount AS raw_amount,
       ordered_at AS raw_ordered_at,
       filename AS source_file
FROM read_parquet('raw/*.parquet', union_by_name = true, filename = true);
```

What each part does:

- **`coalesce`** takes the first value that isn't NULL. That joins the two names of the customer column, and tries one date format
  after the other.
- **`try_cast` and `try_strptime`** give NULL where `CAST` and `strptime` would stop the query. Use them only together with the next
  step, as they also hide what they couldn't read.
- **`nullif(..., '')`** turns an empty country into NULL. "Unknown" is then one thing and not two.
- **`DECIMAL`** holds money exactly. `DOUBLE` doesn't.
- **The raw values and the file name** stay, so each odd row can be traced back to where it came from.

### Count what you could not read

```sql
SELECT source_file, count(*) AS n_rows,
       count(*) FILTER (amount IS NULL) AS no_amount,
       count(*) FILTER (ordered_at IS NULL) AS no_date,
       count(*) FILTER (country IS NULL) AS no_country
FROM typed
GROUP BY source_file
ORDER BY source_file;
```

```text
┌───────────────────────────┬────────┬───────────┬─────────┬────────────┐
│        source_file        │ n_rows │ no_amount │ no_date │ no_country │
│          varchar          │ int64  │   int64   │  int64  │   int64    │
├───────────────────────────┼────────┼───────────┼─────────┼────────────┤
│ raw/2025-a.parquet        │ 398770 │         0 │       0 │          0 │
│ raw/2025-b.parquet        │ 408738 │       829 │       0 │          0 │
│ raw/2025-c-resent.parquet │  26953 │         0 │       0 │          0 │
│ raw/2025-c.parquet        │ 392492 │         0 │       0 │      98265 │
└───────────────────────────┴────────┴───────────┴─────────┴────────────┘
```

All dates were read. 829 amounts were not, and we know from above that each of them says `N/A`. A quarter of one file has no
country. Whether such a row is still useful is a question for the people who use the data. Here, an order without an amount is set
aside, and an order without a country stays.

Set aside means kept, not dropped:

```sql
COPY (SELECT * FROM typed WHERE amount IS NULL OR ordered_at IS NULL)
TO 'rejected.parquet';
```

### Keep one row per order

`SELECT DISTINCT` isn't enough. The file that was sent again has corrected countries, so its rows are not equal to the old ones.
Number the rows of each order with the best one first, and keep number 1:

```sql
COPY (
    SELECT order_id, customer_id, country, amount, ordered_at, coupon,
           source_file
    FROM typed
    WHERE amount IS NOT NULL AND ordered_at IS NOT NULL
    QUALIFY row_number() OVER (
        PARTITION BY order_id
        ORDER BY source_file LIKE '%resent%' DESC, source_file DESC
    ) = 1
    ORDER BY ordered_at
) TO 'clean.parquet' (COMPRESSION zstd);
```

Say which row is the best one; don't leave it to the order of the file names. `2025-c-resent.parquet` sorts *before*
`2025-c.parquet`, so "the last file wins" would have kept the wrong rows. If your files have a load time or a version number, use
that.

### Check that it adds up

```sql
WITH counts AS (
    SELECT (SELECT count(*) FROM typed) AS rows_in,
           (SELECT count(*) FROM 'clean.parquet') AS clean,
           (SELECT count(*) FROM 'rejected.parquet') AS rejected
)
SELECT *, rows_in - clean - rejected AS repeated FROM counts;
```

```text
┌─────────┬─────────┬──────────┬──────────┐
│ rows_in │  clean  │ rejected │ repeated │
│  int64  │  int64  │  int64   │  int64   │
├─────────┼─────────┼──────────┼──────────┤
│ 1226953 │ 1199171 │      829 │    26953 │
└─────────┴─────────┴──────────┴──────────┘
```

Every row that came in is accounted for: 26,953 repeated ones is the number we expected. If you take one habit from this article,
take this one.

## Level 3: production

### Find damaged files first

A complete Parquet file ends with the four letters `PAR1`. An upload that was cut off doesn't. Let's make one, and an empty file:

```bash,run
mkdir -p incoming
cp raw/2025-a.parquet incoming/good.parquet
head -c 5000000 raw/2025-a.parquet > incoming/cut.parquet
touch incoming/empty.parquet

for f in incoming/*.parquet; do
    [ "$(tail -c 4 "$f")" = PAR1 ] || echo "damaged: $f"
done
```

```text
damaged: incoming/cut.parquet
damaged: incoming/empty.parquet
```

One bad file stops a query over the whole folder, so move such files away before the query and ask for them again. The data of a
cut file can't be read in the usual way, as the list of what is where was at its end.

This check is quick, but it sees only the end. We overwrote 200 bytes in the middle of a file to see what happens. `count(*)` still
gave the right number, because it reads only the footer. `SUMMARIZE` reads every column, and stopped with an error. For files from a
source you don't trust, run it once on arrival.

### Stay within memory

Filters, sums and plain copies read a file piece by piece, so the size of the file hardly matters to them. Sorting, joining, removing
repeated rows and grouping into very many groups are different: they have to remember what they have seen. PintailDB writes to disk
what doesn't fit in memory. Give it a limit, and a disk with room:

```sql,no-run
SET memory_limit = '4GB';
SET temp_directory = '/fast-disk/pintail-tmp';
SET threads = 4;
```

On a machine that runs other programs, set the limit yourself: the default is 80% of all memory. Fewer threads also need less
memory at the same time.

How much disk? We removed 6 million repeated rows from 66 million (4 GB of Parquet files, one folder per month), with a
`memory_limit` of 1 GB and two threads:

| | Most temporary disk space |
|---|---:|
| All months in one query | 6.2 GB |
| One query per month | 0.5 GB |

Both give the same 60 million orders. So the limit isn't a wall, but working in parts is the better plan, and a part that fails can
be run again alone. It is only correct if all copies of a row are in the same part. Here they are, as an order keeps its date. If a
date can be corrected later, an order can turn up in two months, and then you need the one large query.

The limit covers the data that PintailDB manages, not every byte of the process: in the large query, the process reached about
1.5 GB. Leave some room above it.

### Write files that are fast to query

Whoever reads your files will pay for how you wrote them, on every query. Three choices matter most.

**Sort by what people filter on.** Each file is divided into row groups, and the footer has the smallest and largest value of each.
A row group that can't match is skipped. `clean.parquet` is sorted by time. Here is a copy that is sorted by customer:

```sql
COPY (SELECT * FROM 'clean.parquet' ORDER BY customer_id, ordered_at)
TO 'by_customer.parquet' (COMPRESSION zstd);
```

`EXPLAIN ANALYZE` shows what a query for the 20 orders of one customer reads:

```sql,no-run
EXPLAIN ANALYZE
SELECT sum(amount) FROM 'by_customer.parquet' WHERE customer_id = 'C01234';
```

| File | Row groups scanned |
|---|---:|
| `clean.parquet`, sorted by time | 10 of 10 |
| `by_customer.parquet` | 1 of 10 |

For a query about one day it is the other way round. A file has one order, so choose the one for the most common question.

**Partition into few, large folders.** With `PARTITION_BY`, each value gets its own folder, and a filter on it leaves the other
folders closed:

```sql
COPY (
    SELECT *, month(ordered_at) AS month
    FROM 'clean.parquet'
    ORDER BY ordered_at
) TO 'orders' (FORMAT parquet, COMPRESSION zstd, PARTITION_BY (month));

EXPLAIN SELECT sum(amount) FROM 'orders/*/*.parquet' WHERE month = 12;
```

```text
╭─ Ungrouped Aggregate ────╮
│ Aggregates: sum(amount)  │
│ ~1 row                   │
╰─────────────┬────────────╯
╭─ Parquet Scan ───────────╮
│ Function: PARQUET_SCAN   │
│ Projections: amount      │
│ File Filters: month = 12 │
│ Scanning Files: 1/12     │
│ ~90,092 rows             │
╰──────────────────────────╯
```

The filter has to name the partition column. `ordered_at >= '2025-12-01'` finds the same rows, but has to
open all twelve files to see that eleven have nothing for it. With more than one year of data, partition by year and month.

**Avoid tiny files.** It is tempting to partition by everything. We wrote the same rows by day and country, and ran the same sum per
country over both:

| | By month | By day and country |
|---|---:|---:|
| Files | 12 | 1,920 |
| Size | 14.8 MB | 16.9 MB |
| Read requests for one query | 35 | 5,759 |
| Bytes read | 4.4 MB | 37.5 MB |

With tiny files the query reads more bytes than the files have, since the footer and its surroundings are fetched again for
each. On a local disk you may not notice. On S3, each request has a delay and a price. Aim for files of some hundred megabytes, and
don't add a partition column that leaves them far smaller. If you were given tiny files, the cure is one `COPY` from all of them
into a few large ones.

### Make it a job

A job that runs every night needs three things the steps so far don't have. It must be safe to run twice, it must stop when something
is wrong, and nobody may ever see a file that is half written. This script rebuilds one month with the view from level 2:

```bash
#!/usr/bin/env bash
# clean_month.sh MONTH: rebuilds orders/month=MONTH from the raw files
set -euo pipefail
month=$1
target="orders/month=$month"
new="$target/.new-$$"            # no .parquet ending: readers don't see it
mkdir -p "$target"
trap 'rm -f "$new"' EXIT

for f in raw/*.parquet; do
    [ "$(tail -c 4 "$f")" = PAR1 ] || { echo "damaged: $f" >&2; exit 1; }
done

pintaildb -bail -readonly shop.db <<SQL
SET memory_limit = '4GB';

COPY (
    SELECT order_id, customer_id, country, amount, ordered_at, coupon,
           source_file
    FROM typed
    WHERE month(ordered_at) = $month AND amount IS NOT NULL
    QUALIFY row_number() OVER (
        PARTITION BY order_id
        ORDER BY source_file LIKE '%resent%' DESC, source_file DESC
    ) = 1
    ORDER BY ordered_at
) TO '$new' (
    FORMAT parquet, COMPRESSION zstd,
    KV_METADATA {job: 'clean_month', version: '1'}
);

SELECT CASE
    WHEN count(*) = 0 THEN error('no rows')
    WHEN count(*) <> count(DISTINCT order_id) THEN error('repeated orders')
    ELSE 'rows are fine' END AS result
FROM read_parquet('$new');

SELECT CASE
    WHEN avg((amount IS NULL)::INTEGER) > 0.01 THEN error('over 1% without amount')
    ELSE 'amounts are fine' END AS result
FROM typed
WHERE month(ordered_at) = $month;

SELECT CASE
    WHEN count(*) > 0 THEN error(count(*) || ' rows without a date')
    ELSE 'dates are fine' END AS result
FROM typed
WHERE ordered_at IS NULL;
SQL

mv "$new" "$target/data_0.parquet"
```

Why it is built this way:

- **The raw files are never changed.** When a rule turns out to be wrong, correct the view and run the job again.
- **It replaces a month instead of adding to it.** Running it twice gives the same result as running it once.
- **Checks come before publishing.** `error()` makes a statement fail, `-bail` stops the shell there, and `set -e` stops the script.
  The old file stays in place, and your scheduler sees a failed job.
- **Publishing is one `mv`.** Within one file system, a rename happens at once: readers get the old file or the new one. Object
  stores such as S3 have no such rename. There, an upload of a single object becomes visible only when it is complete, but a change of
  several files doesn't happen all at once. Table formats such as [Iceberg](../data/iceberg.md) exist for that.
- **Each file says who made it.** `parquet_kv_metadata` shows the job and its version, which helps when somebody asks in a year.

### Notice the next surprise

The files will change again. The query from level 1 that compares columns and types makes a good alarm. Run it on each delivery, and
stop if there is a column or type that you haven't seen:

```sql
SELECT DISTINCT file_name, name, pintaildb_type
FROM parquet_schema('raw/*.parquet')
WHERE pintaildb_type IS NOT NULL
  AND (name, pintaildb_type) NOT IN (
      ('order_id', 'BIGINT'), ('customer_id', 'VARCHAR'),
      ('country', 'VARCHAR'), ('amount', 'DOUBLE'),
      ('ordered_at', 'TIMESTAMP'), ('coupon', 'VARCHAR')
  )
ORDER BY ALL;
```

```text
┌────────────────────┬────────────┬────────────────┐
│     file_name      │    name    │ pintaildb_type │
│      varchar       │  varchar   │    varchar     │
├────────────────────┼────────────┼────────────────┤
│ raw/2025-a.parquet │ customer   │ VARCHAR        │
│ raw/2025-b.parquet │ amount     │ VARCHAR        │
│ raw/2025-b.parquet │ customer   │ VARCHAR        │
│ raw/2025-b.parquet │ ordered_at │ VARCHAR        │
└────────────────────┴────────────┴────────────────┘
```

A renamed column is the most dangerous change. With `union_by_name = true` it isn't an error: the old name just becomes NULL from
that day on, and sums get smaller without a word.

## The short version

| Problem | What to use |
|---|---|
| What is in this file? | `DESCRIBE`, `SUMMARIZE`, `LIMIT` |
| Do the files fit together? | `parquet_schema('raw/*.parquet')`, grouped by name |
| Columns added or renamed | `union_by_name = true`, then `coalesce` |
| Numbers or dates as text | `try_cast`, `try_strptime`, and count the NULLs |
| Rows that can't be repaired | A file of rejected rows, never a silent filter |
| Repeated rows | `QUALIFY row_number() OVER (...) = 1`, with a clear rule for the best row |
| Damaged files | `PAR1` at the end, and `SUMMARIZE` for what is inside |
| More data than memory | `memory_limit`, `temp_directory`, and one part at a time |
| Slow queries | Sort by the filter column, partition coarsely, no tiny files |
| A nightly job | Replace whole parts, check, then rename |

## Where to look next

- [How PintailDB reads a Parquet file](how-parquet-is-read.md) explains why sorting and row groups matter so much.
- [Reading Parquet files from S3](reading-parquet-from-s3.md) is about the same work on remote files.
- [Parquet](../data/parquet.md) in the manual has every option for reading and writing.
- [Memory, threads and temporary files](../config/resources.md) has the details on limits.
