---
title: "Reading Parquet files from S3"
date: 2026-12-26
summary: "What PintailDB sends to S3 when a query reads a Parquet file, and how to make that read cheaper."
---

You can query a Parquet file in an S3 bucket as if it were on your disk. PintailDB does not copy the file first. It reads
only the parts the query needs, and it reads several of them at once so that the network is not idle while it waits.

```sql
SELECT region, sum(amount)
FROM read_parquet('s3://my-bucket/sales/2025.parquet')
WHERE year = 2025
GROUP BY region;
```

## What is sent

A Parquet file keeps its index, the footer, at the end, and its data in row groups, one column chunk per column. PintailDB
reads a file in this order:

1. A `HEAD` request for the file's size.
2. Range requests for the footer, which lists the row groups and their statistics.
3. Range requests for the column chunks of the row groups the query can use.

Row groups are skipped before any data is fetched when their statistics or page index show that no row can match the
filter, and bloom filters can rule them out too. Only the columns the query names are fetched. A server that does not
support range requests gets a whole-file download instead, which is kept in memory and read from there.

## Many requests at once

Each request waits for its answer, so reading one row group after another would leave most of the time to the network.
PintailDB reads ahead. It doubles the number of row groups it reads ahead, up to 32, for as long as the query is still
waiting for data and the requests stay about as fast. It goes back when the connection is full, and tries again later. The read-ahead is limited to an eighth of
`memory_limit`, and to 64 MiB for each thread. You can set the number yourself with `read_ahead_depth`, and `0` turns
read-ahead off.

Byte ranges that lie close together are merged into one request, so a row group's columns are not fetched one small
request each. A range that is merged but never reached is not read, which means a row group whose filter columns match
nothing does not have its other columns downloaded.

## Retries

A request that fails is sent again, up to `http_retries` times (3 by default), with a growing wait. A read that stays
silent for 5 seconds is sent again too. If S3 answers that the bucket is in another region, PintailDB sends the request to
that region, so a wrong region costs one extra request rather than an error.

## Globs

A pattern such as `s3://my-bucket/sales/*/*.parquet` lists the bucket. The listing starts at the part of the pattern
before the first wildcard, so a long fixed prefix means less to list. Keys come back a page of up to 1000 at a time, as the
query needs files. A folder named `key=value` (Hive partitioning) is listed to its end, because every value can change the
column's type. In a large bucket, give the types yourself:

```sql
SELECT *
FROM read_parquet(
    's3://my-bucket/sales/**/*.parquet',
    hive_partitioning = true,
    hive_types = {year: INTEGER, month: INTEGER}
);
```

## Making reads cheaper

- **Select only the columns you need.** Every column you name is fetched for every row group it is in.
- **Filter on a column that is sorted or partitioned.** Row groups whose statistics rule out the filter are never fetched.
- **Filter on partition folders.** A filter on a `key=value` folder keeps the listing to the folders that match.
- **Count the requests.** `EXPLAIN ANALYZE` shows the number of requests by method and the bytes received and sent, retries
  included.

## Credentials

The usual way is one S3 secret for the bucket, or the `s3_*` settings and the `AWS_*` environment variables. Each request is
signed with the secret that matches its URL. The full list is in the [remote files](../data/remote.md) page, and the settings
are listed in [settings](../config/settings.md).
