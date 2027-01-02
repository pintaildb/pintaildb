# Benchmarks

PintailDB has the two standard analytical benchmarks built in: TPC-H and TPC-DS. Each comes with its data
generator, its queries and their expected answers, so you can make realistic data of any size, run the
queries on it and check the results, with nothing to install. This page shows how, and how to time queries
in a way that gives numbers you can compare.

## TPC-H

TPC-H models a wholesale business: 8 tables of parts, suppliers, customers, orders and their line items, and
22 queries that report on them. Its size is set by a *scale factor*: at scale factor 1 the data is about 1 GB
as text files, and `lineitem`, the largest table, has 6 million rows. The other sizes grow in proportion.

### Generate the data

`CALL dbgen(sf = ...)` creates the 8 tables in the current database and fills them. Small scale factors work,
which is handy for trying things out:

```sql
CALL dbgen(sf = 0.01);
SELECT table_name, estimated_size AS rows
FROM pintaildb_tables()
ORDER BY table_name;
```

```text
┌────────────┬───────┐
│ table_name │ rows  │
│  varchar   │ int64 │
├────────────┼───────┤
│ customer   │  1500 │
│ lineitem   │ 60175 │
│ nation     │    25 │
│ orders     │ 15000 │
│ part       │  2000 │
│ partsupp   │  8000 │
│ region     │     5 │
│ supplier   │   100 │
└────────────┴───────┘
```

The generator always makes the same rows for the same scale factor, so two machines generating
`sf = 1` get identical tables.

`dbgen` takes these named options:

| Option | Type | Default | What it does |
|---|---|---|---|
| `sf` | DOUBLE | `0` | the scale factor; `0` creates the tables empty |
| `schema` | VARCHAR | `'main'` | the schema to create the tables in |
| `catalog` | VARCHAR | the current database | the database to create the tables in |
| `suffix` | VARCHAR | none | a suffix for the table names: `lineitem_x`, ... |
| `children` | UINTEGER | `1` | split the data into this many parts ... |
| `step` | UINTEGER | none | ... and make only part `step`, counted from 0; needed with `children` |

Tables that already exist are not replaced: `dbgen` adds its rows to them, as long as they have the columns
it fills. To start again, drop the tables first. That is also what makes `children` and `step` useful: each
call makes one part of the data and appends it, and the parts together are exactly the tables a single call
makes. You can build a large scale factor in pieces, or on several machines, and combine them.

To keep the data, generate it into a database file. Then each later session opens the file and the tables
are there:

```bash
pintaildb tpch_sf1.db -c "CALL dbgen(sf = 1)"
pintaildb tpch_sf1.db
```

### Run the queries

`PRAGMA tpch(n)` runs query `n`, from 1 to 22, on the tables:

```sql
PRAGMA tpch(6);
```

```text
┌───────────────┐
│    revenue    │
│ decimal(38,4) │
├───────────────┤
│  1193053.2253 │
└───────────────┘
```

`tpch_queries()` lists the text of the 22 queries, to read them or run them with changes:

```sql
SELECT query_nr, left(regexp_replace(query, '\s+', ' ', 'g'), 60) AS starts_with
FROM tpch_queries()
WHERE query_nr <= 3;
```

```text
┌──────────┬──────────────────────────────────────────────────────────────┐
│ query_nr │                         starts_with                          │
│  int32   │                           varchar                            │
├──────────┼──────────────────────────────────────────────────────────────┤
│        1 │ SELECT l_returnflag, l_linestatus, sum(l_quantity) AS sum_qt │
│        2 │ SELECT s_acctbal, s_name, n_name, p_partkey, p_mfgr, s_addre │
│        3 │ SELECT l_orderkey, sum(l_extendedprice * (1 - l_discount)) A │
└──────────┴──────────────────────────────────────────────────────────────┘
```

### Check the answers

`tpch_answers()` has the expected result of each query at scale factors 0.01, 0.1 and 1, as pipe-separated
text with a header line. Compare it with what a query gives to check that a change to your setup, or to the
data, did not change the results:

```sql
SELECT unnest(string_split(trim(answer, chr(10)), chr(10))) AS line
FROM tpch_answers()
WHERE query_nr = 6 AND scale_factor = 0.01;
```

```text
┌──────────────┐
│     line     │
│   varchar    │
├──────────────┤
│ revenue      │
│ 1193053.2253 │
└──────────────┘
```

## TPC-DS

TPC-DS models a retailer that sells through stores, a catalog and the web: 24 tables, with sales and returns
for each channel, and 99 queries. Its tables are more varied than TPC-H's, with more NULLs, skewed data and
many more joins, which makes it a harder test of an optimizer.

It works the same way as TPC-H, with its own names:

| | TPC-H | TPC-DS |
|---|---|---|
| generate the tables | `CALL dbgen(sf = ...)` | `CALL dsdgen(sf = ...)` |
| run query `n` | `PRAGMA tpch(n)`, 1 to 22 | `PRAGMA tpcds(n)`, 1 to 99 |
| the queries | `tpch_queries()` | `tpcds_queries()` |
| the answers | `tpch_answers()`: SF 0.01, 0.1, 1 | `tpcds_answers()`, see below |

`dsdgen` takes `sf`, `schema`, `catalog` and `suffix` as `dbgen` does, and two options of its own:
`overwrite = true` replaces tables that exist (without it they are an error), and `keys = true` gives the
tables their primary keys. It has no `children` or `step`.

`tpcds_answers()` has the expected results at scale factors 0.01 and 1, but it also lists scale factor 10, for
which it has none, and reading it fails with an error about that row. Until that is fixed, the TPC-DS answers
cannot be read from SQL. Since both benchmarks have
a `customer` table, put them in different schemas, or databases, to have both at once:

```sql
CREATE SCHEMA tpcds;
CALL dsdgen(sf = 0.01, schema = 'tpcds');
SELECT count(*) AS tables, sum(estimated_size) AS rows
FROM pintaildb_tables()
WHERE schema_name = 'tpcds';
```

```text
┌────────┬────────┐
│ tables │  rows  │
│ int64  │ int128 │
├────────┼────────┤
│     24 │ 278020 │
└────────┴────────┘
```

## Time a query

In the shell, `.timer on` prints how long each statement took, as wall-clock time (`real`) and the CPU time the
process spent in its own code (`user`) and in the operating system (`sys`):

```sql,no-run
.timer on
PRAGMA tpch(1);
```

```text,no-check
Run Time (s): real 0.041 user 0.211024 sys 0.008113
```

`user` is the CPU time of all threads together, so on several cores it is larger than `real`. To see where the
time goes inside a query, use `EXPLAIN ANALYZE`, which shows each operator with its time and row counts (see
[Performance tips](../storage/performance.md)).

For numbers that hold up:

- **Use a release build** and a database file, not `:memory:`, so the data is read the way it will be in use.
- **Run each query several times** and take the best or the median: the first run also reads the file from
  disk and warms the caches.
- **Fix the number of threads** with `SET threads = n`. `SET threads = 1` measures the work a query does,
  without the effect of how many cores the machine has; leave the default to measure how fast results come.
- **Close other work** on the machine, and use the same machine and file when you compare.

This loop times all 22 TPC-H queries five times each on one thread and prints the times:

```bash
for q in $(seq 1 22); do
  for run in 1 2 3 4 5; do
    printf "Q%s run %s: " "$q" "$run"
    pintaildb tpch_sf1.db -c "SET threads = 1" -c ".timer on" -c "PRAGMA tpch($q)" | grep 'Run Time'
  done
done
```

## Results

PintailDB and DuckDB on the 22 queries of TPC-H, at scale factor 10:

<!-- benchmark chart -->

How each number was measured, and the results at scale factor 1, are in the
[Performance section](https://github.com/pintaildb/pintaildb#performance) of the project's README.

## About the TPC material

The generators, queries and answers come from the Transaction Processing Performance Council (TPC) and are
used under the TPC's licence. Timings you measure with them are useful for comparing setups, but they are not
official TPC results, which need an audited run of the full benchmark.
