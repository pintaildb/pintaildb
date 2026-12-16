# Performance tips

This page gathers practical advice for making queries and loads fast: how to choose types, load data, lay
out tables, and find out where a query spends its time. PintailDB is fast without tuning for most work; these
tips are for when it is not, and for data that you query again and again.

## Use the right types

Store each value in the narrowest type that fits it: integers as `INTEGER` or `BIGINT`, dates as `DATE`,
timestamps as `TIMESTAMP`, numbers with a fixed number of decimals as `DECIMAL`, and only text as `VARCHAR`.
Numbers and dates take less space than their text, [compress](compression.md) better, and compare faster.
They also compare correctly; text compares letter by letter:

```sql
SELECT '10' < '9' AS as_text, 10 < 9 AS as_integer,
       '2026-10-01' < '2026-9-30' AS date_as_text,
       DATE '2026-10-01' < DATE '2026-9-30' AS as_date;
```

```text
┌─────────┬────────────┬──────────────┬─────────┐
│ as_text │ as_integer │ date_as_text │ as_date │
│ boolean │  boolean   │   boolean    │ boolean │
├─────────┼────────────┼──────────────┼─────────┤
│ true    │ false      │ true         │ false   │
└─────────┴────────────┴──────────────┴─────────┘
```

When a CSV file gives you text, cast it once while loading (`CAST(col AS DATE)`, or the `types` option of
[read_csv](../data/csv.md)) rather than in every query. See [Data types](../sql/types/index.html) for the types.

For columns with few distinct strings, such as a status or a country, an `ENUM` stores each value as a small
number (see [Other types](../sql/types/other.md)).

## Load data in bulk

Load many rows with one statement: `COPY ... FROM`, `INSERT INTO ... SELECT` from a file or another table, or
`CREATE TABLE ... AS SELECT`. Each of these runs on all cores and writes whole row groups at once.

```sql
COPY (
    SELECT range AS id, range % 100 AS customer,
           DATE '2026-01-01' + (range % 365)::INTEGER AS day
    FROM range(300000)
)
TO 'orders.csv';
CREATE TABLE orders AS SELECT * FROM read_csv('orders.csv');
INSERT INTO orders
SELECT id + 300000, customer, day
FROM read_csv('orders.csv')
WHERE id < 10;
SELECT count(*) FROM orders;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│       300010 │
└──────────────┘
```

One `INSERT` statement per row is far slower: every statement is parsed, planned and committed on its own.
If rows do arrive one at a time:

- put many rows in one `INSERT`: `INSERT INTO t VALUES (1, 'a'), (2, 'b'), ...`;
- run the inserts inside one transaction (`BEGIN` ... `COMMIT`), so that they are committed once;
- from a program, use the appender of the [Rust](../interfaces/rust.md#appending-data) or
  [C](../interfaces/c-api.md#the-appender) API, or `con.append` in [Python](../interfaces/python.md), which
  load rows in bulk without SQL.

See [COPY](../data/copy.md) and [INSERT](../sql/dml.md) for the statements.

## Prefer Parquet to CSV for data you read often

A CSV file has to be parsed in full on every read. A Parquet file is stored by columns, with types and
compression, so a query reads only the columns it uses and can skip parts of the file using the minimum and
maximum each part records. For data you query more than once, convert it once:

```sql
COPY orders TO 'orders.parquet';
SELECT count(*) FROM 'orders.parquet' WHERE customer = 7;
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│         3001 │
└──────────────┘
```

Loading the data into a table of a database file is faster still for repeated queries. See
[Parquet](../data/parquet.md) and [CSV](../data/csv.md).

## Select only the columns and rows you need

PintailDB reads only the columns a query uses and passes filters down to the scan, for tables and for
Parquet, CSV and JSON files alike. So name the columns you need instead of `SELECT *`, and filter as early as
you can. `EXPLAIN` shows what the scan does: `Projections` lists the columns it reads, `Filters` the conditions
it applies while reading.

```sql
EXPLAIN SELECT day FROM 'orders.parquet' WHERE customer = 7;
```

```text,no-check
╭─ Parquet Scan ─────────╮
│ Function: PARQUET_SCAN │
│ Projections: day       │
│ Filters: customer = 7  │
│ ~3,000 rows            │
╰────────────────────────╯
```

## Row groups and zone maps

A table is stored in row groups of 122,880 rows, and for each column of each row group PintailDB keeps the
minimum and the maximum value, its *zone map* (see [The database file](file.md#what-the-file-holds)). A scan
with a filter skips every row group whose range can't match. That works best when rows with close values
are stored together, which happens on its own for data that arrives in order, such as events by time. When
it doesn't, sort the table on the column you filter by most while loading it:

```sql
CREATE TABLE orders_by_day AS SELECT * FROM orders ORDER BY day;
CREATE TABLE orders_shuffled AS SELECT * FROM orders ORDER BY hash(id);
```

`EXPLAIN ANALYZE` reports how many row groups a scan read. On the sorted table, a filter on one day reads one
row group of three:

```sql
EXPLAIN ANALYZE
SELECT count(*)
FROM orders_by_day
WHERE day = DATE '2026-06-01';
```

```text,no-check
╭─ Summary ──────────╮
│ Total Time: 0.372s │
╰────────────────────╯
╭─ Ungrouped Aggregate ─────────────╮
│ Aggregates: count_star()          │
│ 1 row                             │
╰─────────────────┒┎────────────────╯
╭─ Table Scan ────┚┖────────────────╮
│ Table: memory.main.orders_by_day  │
│ Type: Sequential Scan             │
│ Filters: day = '2026-06-01'::DATE │
│ Row Groups Scanned: 1 / 3         │
│ 822 rows                          │
╰───────────────────────────────────╯
```

On the shuffled table the same query has to read all three:

```sql
EXPLAIN ANALYZE
SELECT count(*)
FROM orders_shuffled
WHERE day = DATE '2026-06-01';
```

```text,no-check
╭─ Summary ──────────╮
│ Total Time: 0.202s │
╰────────────────────╯
╭─ Ungrouped Aggregate ──────────────╮
│ Aggregates: count_star()           │
│ 1 row                              │
╰──────────────────┒┎────────────────╯
╭─ Table Scan ─────┚┖────────────────╮
│ Table: memory.main.orders_shuffled │
│ Type: Sequential Scan              │
│ Filters: day = '2026-06-01'::DATE  │
│ Row Groups Scanned: 3 / 3          │
│ 822 rows                           │
╰────────────────────────────────────╯
```

Parquet files have row groups with minimums and maximums too, so the same holds for a file written from
sorted data: `COPY (SELECT * FROM orders ORDER BY day) TO 'orders.parquet'`.

## Joins

For a hash join PintailDB builds a hash table on one side and streams the other side through it. It puts
the smaller side, by its estimate, on the build side, whatever the order of the tables in the query, so the
order in which you write the joins does not matter. With several joins, it also picks the order in which to
join the tables. See [Joins](../sql/joins.md).

```sql
CREATE TABLE customers AS
SELECT range AS id, 'customer ' || range AS name
FROM range(100);
EXPLAIN
SELECT c.name, count(*)
FROM orders o
JOIN customers c ON o.customer = c.id
GROUP BY c.name;
```

In the plan (the lower part is shown here), the build side of the `Hash Join` is the one on the right, here
the scan of `customers`:

```text,no-check
╭─ Hash Join ─────────┴────────────────────╮
│ Join Type: INNER                         │
│ Conditions: customer = id                │
│ ~306,122 rows                            │
╰─────────────────────┬────────────────────╯
                      ├───────────────────────────────────────╮
╭─ Seq Scan ──────────┴────────────────────╮  ╭─ Seq Scan ────┴──────────────╮
│ Table: memory.main.orders                │  │ Table: memory.main.customers │
│ Type: Sequential Scan                    │  │ Type: Sequential Scan        │
│ Projections: customer                    │  │ Projections: id, name        │
│ ~300,000 rows                            │  │ ~100 rows                    │
╰──────────────────────────────────────────╯  ╰──────────────────────────────╯
```

Joins on equality (`=`) of plain columns are the fastest. A join condition with only `<`, `>` or an
expression that is not an equality runs as a slower kind of join, so add an equality condition where the data
allows one.

## Look at the plan

`EXPLAIN` shows the plan PintailDB chooses for a query without running it; `EXPLAIN ANALYZE` runs it and adds
the rows each operator produced and the time taken. They are the first things to look at when a query is
slow: a scan that reads columns or rows you didn't expect, a filter that was not pushed into the scan, or an
operator that produces far more rows than the estimate. See [EXPLAIN](../sql/other.md#explain).

## Profiling

The setting `enable_profiling` profiles every statement of the session. With the value `'json'` and a file
name in `profiling_output`, each statement writes its profile to that file as JSON, replacing the profile of
the previous statement. The profile gives the total time of the query and the time spent in each phase and
optimizer pass. It is itself JSON that you can query:

```sql
SET enable_profiling = 'json';
SET profiling_output = 'profile.json';
SELECT count(*) FROM orders WHERE customer = 7;
RESET enable_profiling;
SELECT query.sql FROM read_json('profile.json');
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│         3001 │
└──────────────┘
┌─────────────────────────────────────────────────┐
│                       sql                       │
│                     varchar                     │
├─────────────────────────────────────────────────┤
│ SELECT count(*) FROM orders WHERE customer = 7; │
└─────────────────────────────────────────────────┘
```

The time is in `query.total_time`, in seconds. For the work of each operator, use `EXPLAIN ANALYZE`.

## Threads and memory

A query runs on all cores of the machine by default. The setting `threads` changes how many it uses, and
`memory_limit` how much memory PintailDB may use before operators such as sorts, aggregates and joins write
part of their data to temporary files:

```sql
SET threads = 4;
SET memory_limit = '4GB';
SELECT current_setting('threads') AS threads;
```

```text
┌─────────┐
│ threads │
│  int64  │
├─────────┤
│       4 │
└─────────┘
```

Lower `threads` when other programs need the machine too, and raise `memory_limit` when large queries spill.
See [Memory, threads and temporary files](../config/resources.md).

## Insertion order

By default a query without `ORDER BY` returns the rows of a table or a file in the order they are stored, and
`COPY ... TO` writes them in that order. Keeping that order costs memory and time in large exports and
loads. When the order does not matter, turn it off:

```sql
SET preserve_insertion_order = false;
COPY orders TO 'orders_any_order.parquet';
SELECT count(*) FROM 'orders_any_order.parquet';
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│       300010 │
└──────────────┘
```

```sql
RESET preserve_insertion_order;
```

An `ORDER BY` in the query still sorts the result either way.

## Prepared statements

A statement that runs many times with different values can be prepared once and executed with parameters.
That saves parsing and planning it each time, and keeps values out of the SQL text:

```sql
PREPARE orders_of AS SELECT count(*) FROM orders WHERE customer = $1;
EXECUTE orders_of(7);
EXECUTE orders_of(8);
```

```text
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│         3001 │
└──────────────┘
┌──────────────┐
│ count_star() │
│    int64     │
├──────────────┤
│         3001 │
└──────────────┘
```

See [PREPARE, EXECUTE and DEALLOCATE](../sql/other.md#prepare-execute-and-deallocate), and the prepared
statements of the [Rust](../interfaces/rust.md#prepared-statements-and-parameters),
[C](../interfaces/c-api.md#prepared-statements) and [Python](../interfaces/python.md) APIs.
