---
title: "How PintailDB reads a Parquet file"
date: 2027-01-01
summary: "A 2.4 GB file, and a query that reads 1.8 MB of it. What the Parquet reader skips, how it decodes the rest, and what that means for the files you write."
---

The fastest way to read a part of a file is not to read it. Most of the work in PintailDB's Parquet reader goes into finding
out, as early and as cheaply as it can, which parts of the file a query does not need. What is left is decoded straight into
the vectors the query runs on.

This article follows a query through the reader, from the last bytes of the file to the finished rows, and measures each step
on one file. At the end is a short list of what it means for the files you write yourself.

## The file

The examples use `lineitem`, the largest table of the TPC-H benchmark, at scale factor 10: 60 million rows, 16 columns. It is
written twice, once in the order the generator makes it, which is by `l_orderkey`, and once sorted by ship date:

```sql,no-run
CALL dbgen(sf = 10);
COPY lineitem TO 'lineitem.parquet';
COPY (SELECT * FROM lineitem ORDER BY l_shipdate) TO 'sorted.parquet';
```

Each file is 2.4 GB, compressed with Snappy. The first has 489 row groups and the second 485, of at most 122,880 rows each.

All numbers below are from PintailDB 0.4.1 on a laptop with an Apple M1 Pro (8 cores, 16 GB). "Bytes read" is what the reader
asked the file system for, taken from PintailDB's own log. Times are the median of three runs after one that is not counted, so
the file is already in the operating system's cache: they show the work of the reader, not the speed of the disk.

## Step 1: the footer

A Parquet file is read from its end. The footer there lists the row groups, where each column of each row group is, and its
smallest and largest value.

The reader does not know how long the footer is until it has read the last 8 bytes. Instead of asking for those alone, it reads
a thousandth of the file, at least 16 KiB and at most 256 KiB, which holds the whole footer of most files. Ours has an unusually
long one, 0.9 MB, so a second read fetches it. The footer is parsed once per query, and planning and reading both use it.

Some queries end here. The footer knows how many rows there are, so this one reads no data at all:

```sql,no-run
SELECT count(*) FROM 'lineitem.parquet';
```

It makes 2 reads, 1.2 MB together, and takes 7 ms.

## Step 2: only the columns you name

Parquet stores each column of a row group apart from the others, in a *column chunk*. A query that names one column reads one
chunk per row group:

```sql,no-run
SELECT sum(l_quantity) FROM 'lineitem.parquet';
```

That is 47 MB of the 2.4 GB, or 2%. Columns differ a lot in size: `l_comment` alone is a third of this file, so
leaving out one long text column can matter more than leaving out ten short ones.

## Step 3: row groups that cannot match

Before it reads a row group, the reader compares the filter with the smallest and largest values in the footer. If no row can
match, the row group is skipped. How well this works depends on the order of the rows:

```sql,no-run
SELECT sum(l_extendedprice)
FROM 'sorted.parquet'
WHERE l_shipdate = DATE '1995-06-15';
```

| File | Row groups read | Bytes read | Time, 1 thread |
|---|---:|---:|---:|
| `lineitem.parquet` (by order) | 489 of 489 | 489 MB | 439 ms |
| `sorted.parquet` (by ship date) | 1 of 485 | 1.8 MB | 9 ms |

The two files hold the same rows, and the answer is the same. In the first, every row group has orders from all years, so its
smallest and largest dates rule nothing out. In the second, all 24,973 rows of that day are in one row group. `EXPLAIN ANALYZE`
shows the count for your own queries, as `Row Groups Scanned: 1 / 485`.

Filters that are not in your SQL skip row groups too:

- **Joins.** When one side of a join has been read, the range of its keys becomes a filter on the scan of the other side.
- **`ORDER BY ... LIMIT`.** Once ten rows have been found for a `LIMIT 10`, a row group that cannot beat the tenth is skipped.
  For `SELECT *`, the scan first reads only the sort column, and then fetches the other columns for the ten rows it kept.

## Step 4: Bloom filters

Smallest and largest values say little about a column of names or ids in no order: nearly every row group spans nearly every
value. For `=` and `IN`, a Bloom filter helps. It is a small summary of the values in a column chunk, and can say "certainly
not here" without the data being read. PintailDB writes one for every column chunk that it stores with a dictionary.

Here is a file of 20 million rows with 20,000 names in random order, and a search for a name that is not among them, though it
lies between the smallest and the largest:

```sql,no-run
COPY (
    SELECT 'user-' || (hash(range) % 20000) * 2 AS name, range AS n
    FROM range(20000000)
)
TO 'names.parquet';
SELECT sum(n) FROM 'names.parquet' WHERE name = 'user-20001';
```

The smallest and largest values leave all 163 row groups to be read. The Bloom filters rule out all 163. The query reads
5.6 MB, nearly all of it Bloom filters, and not one page of data. The file is 140 MB.

## Step 5: pages

A column chunk is made of *pages*, and a file can carry a *page index* with the smallest and largest value of each page. Where
there is one, the reader uses it to skip pages inside a row group. By default PintailDB writes files without one, each chunk
being usually a single page. You can ask for it, which also makes the pages smaller:

```sql,no-run
COPY (SELECT l_orderkey, l_extendedprice, l_shipdate FROM 'lineitem.parquet')
TO 'pages.parquet' (ROW_GROUP_SIZE 1000000, WRITE_PAGE_INDEX true);
SELECT sum(l_extendedprice)
FROM 'pages.parquet'
WHERE l_orderkey BETWEEN 30000000 AND 30001000;
```

Both ways read one row group of 60. With the page index the query reads 0.8 MB. Without it
(`SET parquet_use_page_index = false`) it reads 7.0 MB. This pays off with large row groups. With row groups of 122,880 rows,
there is less left to skip.

## Step 6: fetching what is left

Now the reader knows which byte ranges it needs. It does not fetch them one by one.

**Nearby ranges become one read.** If two columns are close together, reading the bytes between them costs less than a second
read. How close is close is measured: the reader times its own reads, works out the latency and the bandwidth, and accepts a
gap that takes as long to read as a new request takes to start. On a fast local disk and on a distant server that gives
different answers. You can see it in the table of step 3. The two columns of that query are 405 MB, but the
reader fetched 489 MB. It made about one read per row group, and read through the four small columns that lie between them.

**Filter columns can go first.** When the filters have been dropping whole row groups, the reader fetches only the filter's
columns at first. The others are fetched once a row has passed. It decides this from what the filters did in the row
groups before, so a filter that lets most row groups through does not cost an extra round of reads.

**Reads run ahead of decoding.** While a thread decodes one row group, the next ones are already being fetched on separate
threads, within a share of `memory_limit`. On a local disk this hides the waiting. On S3 it is most of the speed, and
[Reading Parquet files from S3](reading-parquet-from-s3.md) is about that part.

## Step 7: decoding

A page has to be decompressed, and its values turned into vectors of 2,048 rows, the form in which the
[rest of the query](how-a-query-runs.md) works. PintailDB has its own decoder for
this, which writes from the page directly into the vector. Several things make it cheap:

- **Snappy is built in.** Pages compressed with Snappy are decompressed by PintailDB's own code, into memory that is not first
  filled with zeros.
- **Bit widths are known in advance.** Dictionary codes are packed into as few bits as they need. There is one unpacking loop
  for each width from 0 to 32, each compiled for that width alone, so nothing about the width is decided per value.
- **Texts stay in their dictionary.** A column chunk of `l_shipmode` has 7 different texts. They are stored once, and the vector
  holds only the codes. A later `GROUP BY` can work with the codes too.
- **Runs without NULLs are one step.** If a stretch of rows has no NULLs, or only NULLs, the decoder sees that from the run's
  header and does not look at each row.

The decoder handles numbers, booleans, dates, decimals, texts and timestamps in microseconds, with plain or dictionary
encoding. For other files, such as those with lists, structs or delta encoding, the reader falls back to the `parquet` crate,
the Rust library of the Apache Arrow project, and copies its result into vectors. The choice is made for each file, by the
columns that the query reads. Files whose pages are being skipped take that path too.

To see what the decoder is worth, turn it off with `SET parquet_native_decoder = false`. On one thread:

| Query on `lineitem.parquet` | Own decoder | `parquet` crate |
|---|---:|---:|
| `sum(l_quantity)`: dictionary codes | 72 ms | 85 ms |
| `sum(l_extendedprice)`: plain numbers | 365 ms | 438 ms |
| `max(l_comment)`: long texts | 2,207 ms | 2,732 ms |
| `max(l_comment)` of 0.6% of the rows | 1,291 ms | 2,676 ms |

## Step 8: rows that are dropped early

The last line of that table has a filter:

```sql,no-run
SELECT max(l_comment)
FROM 'lineitem.parquet'
WHERE l_shipdate < DATE '1992-03-01';
```

The decoder runs the filter itself. It decodes `l_shipdate` for 2,048 rows, compares, and then builds values of `l_comment` only
for the rows that passed. With several filters, each one looks only at the rows that the filters before it kept.

It also shows the limit of this. 0.6% of the rows are kept, but the query takes 58% of the time of the one without a
filter, because a compressed page has to be decompressed whole, even for one row of it. Skipping rows inside a page saves work.
Skipping the page or the row group saves much more, which is why steps 3 to 5 come first.

## Step 9: groups that never become rows

For one common kind of query, the scan goes a step further:

```sql,no-run
SELECT l_returnflag, l_linestatus, sum(l_quantity), count(*)
FROM 'lineitem.parquet'
GROUP BY ALL;
```

Both group columns are texts with a dictionary, so each row's group is just a pair of small codes. The scan adds up each row
group by those codes and hands on one row per group. For 60 million rows, the `GROUP BY` above it receives 1,956: four for each
of the 489 row groups. `l_quantity` has a dictionary as well, so the scan doesn't even look up its values. It counts how often each
one occurs, and multiplies.

This takes 148 ms on one thread. With `SET parquet_aggregate_in_scan = false`, when all rows are handed on, it takes
311 ms. It applies to `count`, `sum` and `avg` of integers and decimals, grouped by text columns, without a filter.

## All cores

A row group is the unit of work. Each thread takes the next one when it has finished its last, so a file with many row groups
keeps all cores busy, and a file with a single large one keeps one.

| Query | 1 thread | 2 | 4 | 8 |
|---|---:|---:|---:|---:|
| `sum(l_extendedprice)` | 365 ms | 178 ms | 94 ms | 78 ms |
| `max(l_comment)` | 2,207 ms | 1,096 ms | 572 ms | 462 ms |
| TPC-H Q6: filters on three columns, and a sum | 779 ms | 403 ms | 211 ms | 185 ms |

The step from 4 to 8 threads gives less than the ones before it. Two of this processor's eight cores are slower ones,
and all of them share the same memory.

## What this means for your files

- **Sort by the column you filter on most.** Nothing else on this page comes close: 489 MB became 1.8 MB. If a file has
  one natural order, such as time, keep it.
- **Name your columns.** `SELECT *` reads the long texts as well.
- **Keep row groups at the default size** unless you know better. Much larger ones leave less to skip and fewer pieces for the
  threads. If you need them large, add `WRITE_PAGE_INDEX true`.
- **Compare columns as they are stored.** `l_shipdate = DATE '1995-06-15'` reads 1 row group of `sorted.parquet`. The same date
  compared as text, `l_shipdate::VARCHAR = '1995-06-15'`, reads all 485. Functions that keep the order, such as `year`, are fine:
  `year(l_shipdate) = 1995` reads 74.
- **Load what you query all day.** A table in a database file saves the decoding described here. Parquet is at its best for
  data that other tools share, or that is read now and then.

To check a query, run it with `EXPLAIN ANALYZE` and look at `Row Groups Scanned`. To see the reads themselves:

```sql,no-run
CALL enable_logging('FileSystem');
CREATE TEMP TABLE result AS
SELECT sum(l_extendedprice)
FROM 'sorted.parquet'
WHERE l_shipdate = DATE '1995-06-15';
CALL disable_logging();
SELECT count(*) AS reads, sum(bytes) AS bytes
FROM pintaildb_logs_parsed('FileSystem')
WHERE op = 'READ';
```

Run it in a fresh shell: blocks of a file that are already in PintailDB's cache are not read again, and not counted.

## Where to look next

- [Parquet](../data/parquet.md) in the manual has every option for reading and writing.
- [Performance tips](../storage/performance.md) covers tables and queries in general.
- [PARQUET_DECODER.md](https://github.com/pintaildb/pintaildb/blob/main/docs/PARQUET_DECODER.md) is the decoder's design, for
  those who want to read the code.
