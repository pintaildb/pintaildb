# Tutorial: analyse a dataset

This tutorial walks through a typical analysis: look at the data, filter and aggregate it, join tables, rank
and total with window functions, and save the results. It uses the TPC-H dataset, a set of orders, customers
and suppliers that PintailDB can generate itself, so there is nothing to download.

If you have not used the shell before, read the [Quick start](quick-start.md) first.

## Generate the data

Open the shell with a database in memory:

```bash
pintaildb
```

Then generate the data. `sf` is the scale factor: `0.1` gives about 870,000 rows over eight tables and takes a
few seconds. `sf = 1` is ten times larger.

```sql
CALL dbgen(sf = 0.1);
```

The statement prints nothing when it succeeds.

## Look at the tables

Start by finding out what you have. `SHOW TABLES` lists the tables:

```sql
SHOW TABLES;
```

```text
┌──────────┐
│   name   │
│ varchar  │
├──────────┤
│ customer │
│ lineitem │
│ nation   │
│ orders   │
│ part     │
│ partsupp │
│ region   │
│ supplier │
└──────────┘
```

`DESCRIBE` shows the columns of one table and their types:

```sql
DESCRIBE orders;
```

```text
┌──────────────────────────────────┐
│              orders              │
│                                  │
│ o_orderkey      bigint  not null │
│ o_custkey       bigint  not null │
│ o_orderstatus   varchar not null │
│ o_totalprice    decimal not null │
│ o_orderdate     date    not null │
│ o_orderpriority varchar not null │
│ o_clerk         varchar not null │
│ o_shippriority  integer not null │
│ o_comment       varchar not null │
└──────────────────────────────────┘
```

`SUMMARIZE` goes further and computes statistics for every column: minimum, maximum, number of distinct
values, average, quartiles, count and share of NULLs. Its result is a table like any other, so you can pick
the columns you want:

```sql
SELECT column_name, column_type, min, max, approx_unique
FROM (SUMMARIZE orders)
WHERE column_name <> 'o_comment';
```

```text
┌─────────────────┬───────────────┬─────────────────┬─────────────────┬───────────────┐
│   column_name   │  column_type  │       min       │       max       │ approx_unique │
│     varchar     │    varchar    │     varchar     │     varchar     │     int64     │
├─────────────────┼───────────────┼─────────────────┼─────────────────┼───────────────┤
│ o_orderkey      │ BIGINT        │ 1               │ 600000          │        140000 │
│ o_custkey       │ BIGINT        │ 1               │ 14999           │          9732 │
│ o_orderstatus   │ VARCHAR       │ F               │ P               │             3 │
│ o_totalprice    │ DECIMAL(15,2) │ 833.40          │ 479129.21       │        148501 │
│ o_orderdate     │ DATE          │ 1992-01-01      │ 1998-08-02      │          2313 │
│ o_orderpriority │ VARCHAR       │ 1-URGENT        │ 5-LOW           │             5 │
│ o_clerk         │ VARCHAR       │ Clerk#000000001 │ Clerk#000001000 │          1018 │
│ o_shippriority  │ INTEGER       │ 0               │ 0               │             1 │
└─────────────────┴───────────────┴─────────────────┴─────────────────┴───────────────┘
```

`approx_unique` is an estimate, which is why it shows 140,000 distinct order keys for 150,000 orders.

To look at rows, `SELECT *` works, and `EXCLUDE` drops columns you do not need, such as long comments:

```sql
SELECT * EXCLUDE (r_comment) FROM region;
```

```text
┌─────────────┬─────────────┐
│ r_regionkey │   r_name    │
│    int32    │   varchar   │
├─────────────┼─────────────┤
│           0 │ AFRICA      │
│           1 │ AMERICA     │
│           2 │ ASIA        │
│           3 │ EUROPE      │
│           4 │ MIDDLE EAST │
└─────────────┴─────────────┘
```

## Filter and aggregate

Find the largest orders placed in 1998. `WHERE` filters rows, `ORDER BY` sorts them and `LIMIT` keeps the
first few:

```sql
SELECT o_orderkey, o_orderdate, o_totalprice
FROM orders
WHERE o_orderdate >= DATE '1998-01-01' AND o_totalprice > 400000
ORDER BY o_totalprice DESC
LIMIT 5;
```

```text
┌────────────┬─────────────┬───────────────┐
│ o_orderkey │ o_orderdate │ o_totalprice  │
│   int64    │    date     │ decimal(15,2) │
├────────────┼─────────────┼───────────────┤
│     253639 │ 1998-01-23  │     456532.89 │
│     419878 │ 1998-04-18  │     439729.22 │
│      79331 │ 1998-05-08  │     437284.64 │
│      76647 │ 1998-07-19  │     436135.29 │
│     592167 │ 1998-04-22  │     428166.44 │
└────────────┴─────────────┴───────────────┘
```

`GROUP BY` turns rows into one row per group. Here: how many orders there are of each priority, and their
average price:

```sql
SELECT o_orderpriority, count(*) AS orders,
       round(avg(o_totalprice), 2) AS avg_price
FROM orders
GROUP BY o_orderpriority
ORDER BY o_orderpriority;
```

```text
┌─────────────────┬────────┬───────────┐
│ o_orderpriority │ orders │ avg_price │
│     varchar     │ int64  │  double   │
├─────────────────┼────────┼───────────┤
│ 1-URGENT        │  30111 │ 142427.21 │
│ 2-HIGH          │  30172 │ 142836.65 │
│ 3-MEDIUM        │  29563 │ 142492.97 │
│ 4-NOT SPECIFIED │  29910 │ 141976.78 │
│ 5-LOW           │  30244 │ 142152.42 │
└─────────────────┴────────┴───────────┘
```

## Join tables

Orders know their customer, customers know their nation, and nations know their region. Join the four tables
to get revenue per region:

```sql
SELECT r.r_name AS region, sum(o.o_totalprice) AS revenue
FROM orders o
JOIN customer c ON o.o_custkey = c.c_custkey
JOIN nation n ON c.c_nationkey = n.n_nationkey
JOIN region r ON n.n_regionkey = r.r_regionkey
GROUP BY r.r_name
ORDER BY revenue DESC;
```

```text
┌─────────────┬───────────────┐
│   region    │    revenue    │
│   varchar   │ decimal(38,2) │
├─────────────┼───────────────┤
│ MIDDLE EAST │ 4338901076.26 │
│ ASIA        │ 4285558977.21 │
│ AFRICA      │ 4268786687.39 │
│ EUROPE      │ 4245719844.25 │
│ AMERICA     │ 4217629445.52 │
└─────────────┴───────────────┘
```

The sum of a `DECIMAL` column stays a `DECIMAL`, so money adds up exactly.

## Rank and total with window functions

A window function computes a value for each row from a group of related rows, without collapsing them into
one row as `GROUP BY` does.

`rank()` numbers the customers of each nation by account balance. `PARTITION BY` restarts the numbering for
each nation, and `QUALIFY` filters on the result of the window function, here keeping the top two per nation:

```sql
SELECT n.n_name AS nation, c.c_name AS customer, c.c_acctbal AS balance,
       rank() OVER (PARTITION BY n.n_name ORDER BY c.c_acctbal DESC) AS rank
FROM customer c
JOIN nation n ON c.c_nationkey = n.n_nationkey
QUALIFY rank <= 2
ORDER BY nation, rank
LIMIT 6;
```

```text
┌───────────┬────────────────────┬───────────────┬───────┐
│  nation   │      customer      │    balance    │ rank  │
│  varchar  │      varchar       │ decimal(15,2) │ int64 │
├───────────┼────────────────────┼───────────────┼───────┤
│ ALGERIA   │ Customer#000009753 │       9991.30 │     1 │
│ ALGERIA   │ Customer#000005396 │       9957.09 │     2 │
│ ARGENTINA │ Customer#000012437 │       9994.84 │     1 │
│ ARGENTINA │ Customer#000010339 │       9972.84 │     2 │
│ BRAZIL    │ Customer#000007154 │       9995.94 │     1 │
│ BRAZIL    │ Customer#000004597 │       9943.87 │     2 │
└───────────┴────────────────────┴───────────────┴───────┘
```

A running total is a `sum` over all rows up to the current one. Here it adds up the revenue of each year to the
revenue of the years before it:

```sql
SELECT year(o_orderdate) AS year,
       sum(o_totalprice) AS revenue,
       sum(sum(o_totalprice)) OVER (ORDER BY year(o_orderdate)) AS running_total
FROM orders
GROUP BY year
ORDER BY year;
```

```text
┌───────┬───────────────┬────────────────┐
│ year  │    revenue    │ running_total  │
│ int64 │ decimal(38,2) │ decimal(38,2)  │
├───────┼───────────────┼────────────────┤
│  1992 │ 3249822143.71 │  3249822143.71 │
│  1993 │ 3186680293.06 │  6436502436.77 │
│  1994 │ 3276391729.79 │  9712894166.56 │
│  1995 │ 3269894993.32 │ 12982789159.88 │
│  1996 │ 3227878999.30 │ 16210668159.18 │
│  1997 │ 3212138221.07 │ 19422806380.25 │
│  1998 │ 1933789650.38 │ 21356596030.63 │
└───────┴───────────────┴────────────────┘
```

The window runs after the `GROUP BY`, so `sum(sum(o_totalprice))` sums the yearly sums. 1998 is lower because
the data ends in August of that year.

## Break a query into steps with a CTE

A common table expression (`WITH ... AS`) names an intermediate result, so you can build a query in readable
steps. First total the orders per customer, then join the totals to the customer names:

```sql
WITH customer_totals AS (
    SELECT o_custkey, count(*) AS orders, sum(o_totalprice) AS spent
    FROM orders
    GROUP BY o_custkey
)
SELECT c.c_name AS customer, t.orders, t.spent
FROM customer_totals t
JOIN customer c ON c.c_custkey = t.o_custkey
ORDER BY t.spent DESC
LIMIT 5;
```

```text
┌────────────────────┬────────┬───────────────┐
│      customer      │ orders │     spent     │
│      varchar       │ int64  │ decimal(38,2) │
├────────────────────┼────────┼───────────────┤
│ Customer#000008362 │     35 │    5793605.05 │
│ Customer#000006958 │     30 │    5370682.19 │
│ Customer#000009454 │     35 │    5354381.81 │
│ Customer#000000346 │     33 │    5323350.43 │
│ Customer#000010354 │     34 │    5227957.24 │
└────────────────────┴────────┴───────────────┘
```

## GROUP BY ALL and ORDER BY ALL

Listing every grouping column twice, once in `SELECT` and once in `GROUP BY`, is tedious. `GROUP BY ALL` groups
by every column in `SELECT` that is not an aggregate, and `ORDER BY ALL` sorts by all columns from left to
right:

```sql
SELECT l_returnflag, l_linestatus, count(*) AS items,
       sum(l_quantity) AS quantity, round(avg(l_discount), 4) AS avg_discount
FROM lineitem
GROUP BY ALL
ORDER BY ALL;
```

```text
┌──────────────┬──────────────┬────────┬───────────────┬──────────────┐
│ l_returnflag │ l_linestatus │ items  │   quantity    │ avg_discount │
│   varchar    │   varchar    │ int64  │ decimal(38,2) │    double    │
├──────────────┼──────────────┼────────┼───────────────┼──────────────┤
│ A            │ F            │ 147790 │    3774200.00 │       0.0501 │
│ N            │ F            │   3765 │      95257.00 │       0.0494 │
│ N            │ O            │ 300716 │    7679822.00 │       0.0501 │
│ R            │ F            │ 148301 │    3785523.00 │         0.05 │
└──────────────┴──────────────┴────────┴───────────────┴──────────────┘
```

## Keep a result as a table

When you want to reuse a result, store it with `CREATE TABLE ... AS`. This table holds revenue per region and
year:

```sql
CREATE TABLE region_revenue AS
SELECT r.r_name AS region, year(o.o_orderdate) AS year,
       sum(o.o_totalprice) AS revenue
FROM orders o
JOIN customer c ON o.o_custkey = c.c_custkey
JOIN nation n ON c.c_nationkey = n.n_nationkey
JOIN region r ON n.n_regionkey = r.r_regionkey
GROUP BY ALL;

SELECT * FROM region_revenue ORDER BY ALL LIMIT 5;
```

```text
┌─────────┬───────┬───────────────┐
│ region  │ year  │    revenue    │
│ varchar │ int64 │ decimal(38,2) │
├─────────┼───────┼───────────────┤
│ AFRICA  │  1992 │  638363428.86 │
│ AFRICA  │  1993 │  651729811.37 │
│ AFRICA  │  1994 │  648405947.44 │
│ AFRICA  │  1995 │  665585807.01 │
│ AFRICA  │  1996 │  651689743.24 │
└─────────┴───────┴───────────────┘
```

## Export results

`COPY ... TO` writes a table or a query to a file. A CSV file is the easiest to open in a spreadsheet. Sort
the rows first if their order matters, since a table has no fixed order:

```sql
COPY (SELECT * FROM region_revenue ORDER BY ALL)
TO 'region_revenue.csv' (HEADER, DELIMITER ',');
```

The file starts like this:

```text
region,year,revenue
AFRICA,1992,638363428.86
AFRICA,1993,651729811.37
AFRICA,1994,648405947.44
```

Parquet is better for large results and for passing data to other tools: it is compressed and keeps the column
types. Export the whole `orders` table and query the file:

```sql
COPY orders TO 'orders.parquet' (FORMAT parquet);

SELECT count(*) AS orders, min(o_orderdate) AS first, max(o_orderdate) AS last
FROM 'orders.parquet';
```

```text
┌────────┬────────────┬────────────┐
│ orders │   first    │    last    │
│ int64  │    date    │    date    │
├────────┼────────────┼────────────┤
│ 150000 │ 1992-01-01 │ 1998-08-02 │
└────────┴────────────┴────────────┘
```

A CSV file does not store types. Read back, the `revenue` column becomes a `DOUBLE`, where the table had a
`DECIMAL`:

```sql
SELECT * FROM 'region_revenue.csv' WHERE year = 1998;
```

```text
┌─────────────┬───────┬──────────────┐
│   region    │ year  │   revenue    │
│   varchar   │ int64 │    double    │
├─────────────┼───────┼──────────────┤
│ AFRICA      │  1998 │ 386443438.83 │
│ AMERICA     │  1998 │ 384560865.66 │
│ ASIA        │  1998 │ 395384464.67 │
│ EUROPE      │  1998 │ 373729703.21 │
│ MIDDLE EAST │  1998 │ 393671178.01 │
└─────────────┴───────┴──────────────┘
```

## Save to a database file

Everything so far lives in memory and is lost when you quit. To keep it, attach a database file and copy the
whole in-memory database into it. The in-memory database is called `memory`:

```sql
ATTACH 'tpch.db' AS tpch;
COPY FROM DATABASE memory TO tpch;
DETACH tpch;
```

Now quit the shell and open the file. All the tables are there, including `region_revenue`:

```bash
pintaildb tpch.db
```

```sql
SHOW TABLES;
```

```text
┌────────────────┐
│      name      │
│    varchar     │
├────────────────┤
│ customer       │
│ lineitem       │
│ nation         │
│ orders         │
│ part           │
│ partsupp       │
│ region         │
│ region_revenue │
│ supplier       │
└────────────────┘
```

```sql
SELECT region, sum(revenue) AS revenue
FROM region_revenue
GROUP BY region
ORDER BY revenue DESC
LIMIT 3;
```

```text
┌─────────────┬───────────────┐
│   region    │    revenue    │
│   varchar   │ decimal(38,2) │
├─────────────┼───────────────┤
│ MIDDLE EAST │ 4338901076.26 │
│ ASIA        │ 4285558977.21 │
│ AFRICA      │ 4268786687.39 │
└─────────────┴───────────────┘
```

Next time, you can skip the copy: start with `pintaildb tpch.db` and run `CALL dbgen(sf = 0.1);` there, and the
data is written to the file as it is generated.
