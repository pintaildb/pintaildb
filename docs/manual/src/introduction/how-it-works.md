# How it works

You don't need this page to use PintailDB. It explains what happens between the SQL you write and the rows you get
back, and the few ideas the engine is built on. They tell you why some queries are fast, and what to look at when one is
not. Each part links to the page that shows how to use it.

![How PintailDB works: SQL goes from the shell, notebook, server, Python, Rust or C to a connection; the engine parses, binds and optimizes it and runs it on every core, and the result goes back. Below the engine are the write-ahead log, memory with the database file and temporary files, other files such as Parquet, and extensions.](../../../images/how-it-works-light.svg)

## A library first

PintailDB is a library that runs inside a program. The [shell](../interfaces/shell.md), the
[notebook](../interfaces/notebook.md), the [server](../interfaces/server.md) and the [Python](../interfaces/python.md),
[Rust](../interfaces/rust.md) and [C](../interfaces/c-api.md) interfaces are thin layers over the same engine, and each
runs it in its own process. So a query gives the same answer wherever you run it, and its result need not travel over a
network to reach your program. Only the clients of a server do that.

A program opens a *database*, in memory or in a file, and one or more *connections* to it. Connections share the data,
the memory and the threads of the database; each has its own transaction and its own session settings.

## The path of a query

This section follows one query. It runs on two small tables, a thousand customers and a million orders:

```sql
CREATE TABLE customers AS
SELECT range AS id, 'customer ' || range AS name,
       CASE WHEN range % 10 = 0 THEN 'IN' ELSE 'DE' END AS country
FROM range(1000);
CREATE TABLE orders AS
SELECT range AS id, range % 1000 AS customer,
       DATE '2024-01-01' + (range // 1000)::INTEGER AS day,
       (range * 7) % 500 AS amount
FROM range(1000000);
```

Which three customers in India ordered the most in 2025?

```sql
SELECT c.name, sum(o.amount) AS total
FROM orders o
JOIN customers c ON o.customer = c.id
WHERE c.country = 'IN' AND year(o.day) = 2025
GROUP BY c.name
ORDER BY total DESC, c.name
LIMIT 3;
```

```text
┌──────────────┬────────┐
│     name     │ total  │
│   varchar    │ int128 │
├──────────────┼────────┤
│ customer 570 │ 178850 │
│ customer 70  │ 178850 │
│ customer 140 │ 175200 │
└──────────────┴────────┘
```

### 1. Parse

The parser turns the text into a syntax tree: a SELECT with a join, a condition, a grouping, an order and a limit. It
knows the grammar and nothing else, so this is where a missing comma is found, but not a misspelled column.

### 2. Bind

The binder looks up every name in the *catalog*, the list of schemas, tables, columns, types and functions. It finds that
`o.day` is a `DATE`, picks the version of `year` that takes one, and works out the type of each expression. Casts that
the query leaves out are added here. An unknown column or a wrong type stops the query now, before any data is read:

```sql
SELECT year(amount) FROM orders;
```

```text
Binder Error: No function matches the given name and argument types 'year(BIGINT)'. You might need to add explicit type casts.

LINE 1: SELECT year(amount) FROM orders;
               ^^^^^^^^^^^^
```

The result is a *logical plan*: a tree of steps that says what to compute.

### 3. Optimize

The plan as written would join all million orders with their customers and only then throw most of the rows away. The
optimizer rewrites it into a plan that gives the same rows with less work. `EXPLAIN` shows the plan it arrives at, to be
read from the bottom up:

```sql
EXPLAIN
SELECT c.name, sum(o.amount) AS total
FROM orders o
JOIN customers c ON o.customer = c.id
WHERE c.country = 'IN' AND year(o.day) = 2025
GROUP BY c.name
ORDER BY total DESC, c.name
LIMIT 3;
```

```text,no-check
╭─ Top N ─────────────────────────────────────────────────────╮
│ Top: 3                                                      │
│ Order By: total DESC, name ASC                              │
│ ~3 rows                                                     │
╰──────────────────────────────┬──────────────────────────────╯
╭─ Projection ─────────────────┴──────────────────────────────╮
│ Projections: name, total                                    │
│ ~492 rows                                                   │
╰──────────────────────────────┬──────────────────────────────╯
╭─ Hash Group By ──────────────┴──────────────────────────────╮
│ Groups: name                                                │
│ Aggregates: sum(amount)                                     │
│ ~492 rows                                                   │
╰──────────────────────────────┬──────────────────────────────╯
╭─ Projection ─────────────────┴──────────────────────────────╮
│ Projections:                                                │
│ #0, #1, #2, __internal_compress_string_uhugeint(#3)         │
│ ~80,064 rows                                                │
╰──────────────────────────────┬──────────────────────────────╯
╭─ Hash Join ──────────────────┴──────────────────────────────╮
│ Join Type: INNER                                            │
│ Conditions: customer = id                                   │
│ ~80,064 rows                                                │
╰──────────────────────────────┬──────────────────────────────╯
                               ├─────────────────────────────────────────────────╮
╭─ Seq Scan ───────────────────┴──────────────────────────────╮  ╭─ Seq Scan ────┴──────────────╮
│ Table: memory.main.orders                                   │  │ Table: memory.main.customers │
│ Type: Sequential Scan                                       │  │ Type: Sequential Scan        │
│ Projections: customer, amount                               │  │ Projections: id, name        │
│ Filters:                                                    │  │ Filters: country = 'IN'      │
│ (day >= '2025-01-01'::DATE) AND (day <= '2025-12-31'::DATE) │  │ ~500 rows                    │
│ ~200,000 rows                                               │  ╰──────────────────────────────╯
╰─────────────────────────────────────────────────────────────╯
```

Compare it with the query:

- `year(o.day) = 2025` has become a range of dates, which can be checked against the smallest and largest date of a part
  of the table, without calling a function for each row.
- Both conditions have moved below the join, into the scans, so the join only sees rows that pass them.
- The scans read only the columns that the query needs. The `id` of the orders is never touched.
- The join builds its hash table on the customers, which are fewer, and looks the orders up in it.
- The names are packed into numbers for the grouping, as numbers are faster to compare than text.
- The order and the limit are one step, *Top N*, which keeps the best three rows and never sorts the rest.

Each of these is the work of a *pass*. There are about forty, always run in the same order, and each has a name. The row
counts with a `~` are the optimizer's estimates, which it uses to choose the order of joins; they can be off, as here,
without making the answer wrong. To see what a pass does for a query, turn it off and look at the plan again:

```sql
SET disabled_optimizers = 'filter_pushdown,top_n';
RESET disabled_optimizers;
```

### 4. Run

Last, each step of the plan gets a *physical operator*, the code that does it, and the plan is cut into *pipelines*. A
pipeline starts at a source of rows, passes them through the steps that can handle them as they come, and ends at a step
that has to see all its input first. Here that gives:

1. Scan `customers`, keep those in India, and build the join's hash table from them.
2. Scan `orders`, keep those of 2025, look each one up in the hash table, and add its amount to the group of its customer.
3. Go over the finished groups and keep the top three.

`EXPLAIN ANALYZE` runs the query and shows what happened. This is its box for the scan of `orders`:

```text,no-check
╭─ Table Scan ─────────────────┚┖─────────────────────────────╮
│ Table: memory.main.orders                                   │
│ Type: Sequential Scan                                       │
│ Projections: customer, amount                               │
│ Filters:                                                    │
│ (day >= '2025-01-01'::DATE) AND (day <= '2025-12-31'::DATE) │
│ Dynamic Filters:                                            │
│ optional: customer IN PRF(id)                               │
│ Row Groups Scanned: 4 / 9                                   │
│ 36,500 rows                                                 │
╰─────────────────────────────────────────────────────────────╯
```

Two more savings show up here. Five of the nine parts of the table were skipped whole, as none of their dates is in 2025.
And the scan has a filter that isn't in the query: once the first pipeline knows the customers in India, it hands their
ids to the scan of `orders`, which drops the other orders at once. Of a million orders, 36,500 reach the join.

See [EXPLAIN](../sql/other.md#explain) for reading plans, and [Performance tips](../storage/performance.md) for what to do
with what they show.

## Columns, in batches of 2048

A table is stored by column: all amounts together, all dates together. A query reads only the columns it names, and values
of one kind next to each other compress well.

The engine computes the same way. Steps don't hand each other single rows but *chunks* of up to 2048 rows, in which each
column is a *vector*, an array of values of one type. Adding two columns is then one short loop over two arrays. That
keeps the data in the processor's fastest memory, and lets it work on several values with one instruction. The cost
of deciding what to do is paid once per chunk, not once per row.

A vector doesn't always hold all its values:

| Kind | What it holds |
|---|---|
| flat | one value per row |
| constant | one value, for every row |
| dictionary | positions in another vector |
| sequence | a start and a step, such as row numbers |

A filter that keeps 300 rows of a chunk can thus pass on a list of 300 positions instead of copying every column, and so
can a join that repeats a customer's name for each order.

## Every core at work

A query runs on all cores, without a hint from you. The source of a pipeline is divided into small pieces called
*morsels*, such as a part of a table or of a Parquet file. Each thread takes the next free morsel, pushes its rows through
the whole pipeline, and comes back for another. A thread that gets an easy piece just takes more of them, so no core waits
for the slowest one.

Each thread collects its results on its own, in a hash table of its own for example, so that threads rarely wait for each
other. When the morsels are used up, the parts are merged, and the next pipeline can start.

The threads are shared by all queries that run at the same time. The [`threads`](../config/resources.md#threads) setting
says how many there are.

## One memory budget

`memory_limit`, by default 80% of the machine's memory, covers two things together: the parts of database files that are
kept in memory for the next query, and what running queries hold, such as hash tables and rows to be sorted. All
connections draw on the same budget.

When it runs out, cached parts of files go first, as they can be read again. After that, sorts, joins and groupings move
some of their data to temporary files and carry on. A query larger than memory becomes slower instead of failing. A few
operators can't do this; [Memory, threads and temporary files](../config/resources.md#when-the-limit-is-reached) lists
them.

## Transactions on snapshots

Every transaction sees the database as it was when it started, plus its own changes. It works on its own copy of the
catalog. That sounds expensive but isn't: the copy points to the same table data, and only what the transaction changes is
new.

- A long report and a bulk load can run side by side, as readers never wait for writers.
- `ROLLBACK` has little to undo: the copy is dropped.
- Two transactions can write to the same table. Only when both change the same row does the second one fail, with a
  conflict error, and has to be tried again.

[Snapshot isolation](../sql/databases.md#snapshot-isolation) has the exact rules and an example.

## One file per database

A database is one file, which you can copy or send like any other once it is closed. Inside, each table is cut into *row
groups* of 122,880 rows. In a row group, each column is compressed on its own, with the method that suits its values, and
its smallest and largest value are noted down. That is how the scan above could skip five row groups without reading
them. The file is divided into blocks, each with a checksum, so that damage is noticed instead of turning into wrong
answers.

Changes reach the file in two steps:

1. A commit writes its changes to the *write-ahead log*, a second file next to the first. If the program stops, the next
   one to open the database finds them there.
2. A *checkpoint* now and then moves them into the database file and removes the log. It writes to blocks that the last
   checkpoint doesn't use, and switches over to them only at the end. A crash halfway leaves the old state in place.

See [The database file](../storage/file.md) and [Compression](../storage/compression.md).

## Files of other formats

Parquet, CSV and JSON files are sources like a table: the same plan runs on them, with the same operators. How much a scan
can skip depends on the format. A Parquet file is stored by column and notes the smallest and largest values of its row
groups, so PintailDB reads only the columns and row groups that a query needs, also over HTTP or from S3. A CSV file has to
be read from start to end. See [Parquet](../data/parquet.md) and [Remote files and secrets](../data/remote.md).

## Extensions

Functions, types, file formats and kinds of remote storage can be added to the engine without changing it. Many
extensions are [built in](../extensions/built-in.md), such as those for S3, Excel and Iceberg. Others are loaded from a
file with `LOAD`, and you can [write your own](../extensions/writing.md).

## Read on

- [How a query runs](/blog/how-a-query-runs/) is a shorter version of the path above, on the blog.
- [How Parquet is read](/blog/how-parquet-is-read/) goes into one kind of scan in depth.
- [Internals for contributors](../more/internals.md) leads to the design documents and the code.
