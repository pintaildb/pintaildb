# Joins

A join combines the rows of two tables in `FROM`. This page covers the kinds of join PintailDB has and the
ways to write the join condition. The rest of `SELECT` is described in [SELECT](select.md).

The examples use three small tables: customers, their orders, and the countries of some cities.

```sql
CREATE TABLE customers (id INTEGER, name VARCHAR, city VARCHAR);
INSERT INTO customers VALUES
    (1, 'Ann', 'Paris'), (2, 'Bob', 'Oslo'), (3, 'Cid', 'Rome');

CREATE TABLE orders (order_id INTEGER, customer_id INTEGER, amount INTEGER);
INSERT INTO orders VALUES (10, 1, 50), (11, 1, 20), (12, 2, 70), (13, 4, 15);

CREATE TABLE cities (city VARCHAR, country VARCHAR);
INSERT INTO cities VALUES ('Paris', 'France'), ('Oslo', 'Norway');
```

Cid (customer 3) has no orders, and order 13 belongs to a customer (4) who is not in `customers`.

## INNER JOIN

`JOIN`, or `INNER JOIN`, returns the pairs of rows for which the condition after `ON` is true. Rows with no
match on the other side are left out:

```sql
SELECT c.name, o.order_id, o.amount
FROM customers c
JOIN orders o ON o.customer_id = c.id
ORDER BY o.order_id;
```

```text
┌─────────┬──────────┬────────┐
│  name   │ order_id │ amount │
│ varchar │  int32   │ int32  │
├─────────┼──────────┼────────┤
│ Ann     │       10 │     50 │
│ Ann     │       11 │     20 │
│ Bob     │       12 │     70 │
└─────────┴──────────┴────────┘
```

The condition can be any boolean expression, and can test more than equality:

```sql
SELECT c.name, o.order_id
FROM customers c
JOIN orders o ON o.customer_id = c.id AND o.amount > 30
ORDER BY o.order_id;
```

```text
┌─────────┬──────────┐
│  name   │ order_id │
│ varchar │  int32   │
├─────────┼──────────┤
│ Ann     │       10 │
│ Bob     │       12 │
└─────────┴──────────┘
```

## Outer joins

An outer join also keeps the rows that have no match, and fills the columns of the other side with NULL.

`LEFT JOIN` (or `LEFT OUTER JOIN`) keeps every row of the left table:

```sql
SELECT c.name, o.order_id
FROM customers c
LEFT JOIN orders o ON o.customer_id = c.id
ORDER BY c.id, o.order_id;
```

```text
┌─────────┬──────────┐
│  name   │ order_id │
│ varchar │  int32   │
├─────────┼──────────┤
│ Ann     │       10 │
│ Ann     │       11 │
│ Bob     │       12 │
│ Cid     │     NULL │
└─────────┴──────────┘
```

`RIGHT JOIN` keeps every row of the right table:

```sql
SELECT c.name, o.order_id
FROM customers c
RIGHT JOIN orders o ON o.customer_id = c.id
ORDER BY o.order_id;
```

```text
┌─────────┬──────────┐
│  name   │ order_id │
│ varchar │  int32   │
├─────────┼──────────┤
│ Ann     │       10 │
│ Ann     │       11 │
│ Bob     │       12 │
│ NULL    │       13 │
└─────────┴──────────┘
```

`FULL JOIN` (or `FULL OUTER JOIN`) keeps every row of both:

```sql
SELECT c.name, o.order_id
FROM customers c
FULL OUTER JOIN orders o ON o.customer_id = c.id
ORDER BY c.id NULLS LAST, o.order_id;
```

```text
┌─────────┬──────────┐
│  name   │ order_id │
│ varchar │  int32   │
├─────────┼──────────┤
│ Ann     │       10 │
│ Ann     │       11 │
│ Bob     │       12 │
│ Cid     │     NULL │
│ NULL    │       13 │
└─────────┴──────────┘
```

## CROSS JOIN

`CROSS JOIN` pairs every row of the left table with every row of the right one. Listing tables with commas
in `FROM` does the same:

```sql
SELECT c.name, s.size
FROM customers c
CROSS JOIN (VALUES ('S'), ('L')) AS s(size)
ORDER BY c.name, s.size;
```

```text
┌─────────┬─────────┐
│  name   │  size   │
│ varchar │ varchar │
├─────────┼─────────┤
│ Ann     │ L       │
│ Ann     │ S       │
│ Bob     │ L       │
│ Bob     │ S       │
│ Cid     │ L       │
│ Cid     │ S       │
└─────────┴─────────┘
```

```sql
SELECT count(*) AS pairs FROM customers, orders;
```

```text
┌───────┐
│ pairs │
│ int64 │
├───────┤
│    12 │
└───────┘
```

## USING and NATURAL

When the columns to match have the same name on both sides, `USING (columns)` is shorter than `ON`. The
result has each `USING` column once:

```sql
SELECT * FROM customers JOIN cities USING (city) ORDER BY id;
```

```text
┌───────┬─────────┬─────────┬─────────┐
│  id   │  name   │  city   │ country │
│ int32 │ varchar │ varchar │ varchar │
├───────┼─────────┼─────────┼─────────┤
│     1 │ Ann     │ Paris   │ France  │
│     2 │ Bob     │ Oslo    │ Norway  │
└───────┴─────────┴─────────┴─────────┘
```

With `ON`, both columns are kept:

```sql
SELECT * FROM customers c JOIN cities t ON c.city = t.city ORDER BY id;
```

```text
┌───────┬─────────┬─────────┬─────────┬─────────┐
│  id   │  name   │  city   │  city   │ country │
│ int32 │ varchar │ varchar │ varchar │ varchar │
├───────┼─────────┼─────────┼─────────┼─────────┤
│     1 │ Ann     │ Paris   │ Paris   │ France  │
│     2 │ Bob     │ Oslo    │ Oslo    │ Norway  │
└───────┴─────────┴─────────┴─────────┴─────────┘
```

`NATURAL JOIN` joins on every column name the two tables have in common, here `city`:

```sql
SELECT * FROM customers NATURAL JOIN cities ORDER BY id;
```

```text
┌───────┬─────────┬─────────┬─────────┐
│  id   │  name   │  city   │ country │
│ int32 │ varchar │ varchar │ varchar │
├───────┼─────────┼─────────┼─────────┤
│     1 │ Ann     │ Paris   │ France  │
│     2 │ Bob     │ Oslo    │ Norway  │
└───────┴─────────┴─────────┴─────────┘
```

`USING` and `NATURAL` work with every kind of join: `LEFT JOIN ... USING (...)`,
`NATURAL FULL JOIN`, and so on.

## SEMI and ANTI joins

A `SEMI JOIN` returns the rows of the left table that have at least one match on the right, each once, with
only the left table's columns. It is the same as `WHERE EXISTS (...)`:

```sql
SELECT *
FROM customers c
SEMI JOIN orders o ON o.customer_id = c.id
ORDER BY id;
```

```text
┌───────┬─────────┬─────────┐
│  id   │  name   │  city   │
│ int32 │ varchar │ varchar │
├───────┼─────────┼─────────┤
│     1 │ Ann     │ Paris   │
│     2 │ Bob     │ Oslo    │
└───────┴─────────┴─────────┘
```

An `ANTI JOIN` returns the rows of the left table that have no match, like `WHERE NOT EXISTS (...)`:

```sql
SELECT *
FROM customers c
ANTI JOIN orders o ON o.customer_id = c.id
ORDER BY id;
```

```text
┌───────┬─────────┬─────────┐
│  id   │  name   │  city   │
│ int32 │ varchar │ varchar │
├───────┼─────────┼─────────┤
│     3 │ Cid     │ Rome    │
└───────┴─────────┴─────────┘
```

## LATERAL joins

A subquery in `FROM` normally cannot see the tables listed before it. With `LATERAL` it can: it runs once for
each row of the tables to its left, and can use their columns. This finds each customer's largest order:

```sql
SELECT c.name, t.order_id, t.amount
FROM customers c,
LATERAL (
    SELECT *
    FROM orders o
    WHERE o.customer_id = c.id
    ORDER BY amount DESC
    LIMIT 1
) AS t
ORDER BY c.name;
```

```text
┌─────────┬──────────┬────────┐
│  name   │ order_id │ amount │
│ varchar │  int32   │ int32  │
├─────────┼──────────┼────────┤
│ Ann     │       10 │     50 │
│ Bob     │       12 │     70 │
└─────────┴──────────┴────────┘
```

To keep the rows for which the subquery returns nothing, use `LEFT JOIN LATERAL ... ON true`:

```sql
SELECT c.name, t.order_id
FROM customers c
LEFT JOIN LATERAL (
    SELECT *
    FROM orders o
    WHERE o.customer_id = c.id
    ORDER BY amount DESC
    LIMIT 1
) AS t ON true
ORDER BY c.name;
```

```text
┌─────────┬──────────┐
│  name   │ order_id │
│ varchar │  int32   │
├─────────┼──────────┤
│ Ann     │       10 │
│ Bob     │       12 │
│ Cid     │     NULL │
└─────────┴──────────┘
```

A table function can also take columns of the tables to its left:

```sql
SELECT c.name, r.n
FROM customers c, LATERAL range(c.id) AS r(n)
ORDER BY c.name, r.n;
```

```text
┌─────────┬───────┐
│  name   │   n   │
│ varchar │ int64 │
├─────────┼───────┤
│ Ann     │     0 │
│ Bob     │     0 │
│ Bob     │     1 │
│ Cid     │     0 │
│ Cid     │     1 │
│ Cid     │     2 │
└─────────┴───────┘
```

## ASOF joins

An `ASOF JOIN` matches each row of the left table with the nearest row of the right table, rather than an
equal one. It is made for time series: for each trade, find the price that was in force at the time of the
trade, that is the latest price at or before it.

```sql
CREATE TABLE prices (ticker VARCHAR, ts TIMESTAMP, price DOUBLE);
INSERT INTO prices VALUES
    ('A', '2024-01-01 09:00', 10), ('A', '2024-01-01 10:00', 11),
    ('A', '2024-01-01 11:00', 12), ('B', '2024-01-01 09:00', 50);

CREATE TABLE trades (ticker VARCHAR, ts TIMESTAMP, qty INTEGER);
INSERT INTO trades VALUES
    ('A', '2024-01-01 09:30', 5), ('A', '2024-01-01 11:15', 3),
    ('B', '2024-01-01 08:00', 7);
```

The `ON` condition has equality conditions (here on `ticker`) and exactly one inequality (`>=`, `>`, `<=` or
`<`), which says which way to look for the nearest row:

```sql
SELECT t.ticker, t.ts, t.qty, p.price
FROM trades t
ASOF JOIN prices p ON t.ticker = p.ticker AND t.ts >= p.ts
ORDER BY t.ticker, t.ts;
```

```text
┌─────────┬─────────────────────┬───────┬────────┐
│ ticker  │         ts          │  qty  │ price  │
│ varchar │      timestamp      │ int32 │ double │
├─────────┼─────────────────────┼───────┼────────┤
│ A       │ 2024-01-01 09:30:00 │     5 │   10.0 │
│ A       │ 2024-01-01 11:15:00 │     3 │   12.0 │
└─────────┴─────────────────────┴───────┴────────┘
```

The trade of `B` at 08:00 has no price at or before it, so it is left out. `ASOF LEFT JOIN` keeps it, with
NULL for the price:

```sql
SELECT t.ticker, t.ts, t.qty, p.price
FROM trades t
ASOF LEFT JOIN prices p ON t.ticker = p.ticker AND t.ts >= p.ts
ORDER BY t.ticker, t.ts;
```

```text
┌─────────┬─────────────────────┬───────┬────────┐
│ ticker  │         ts          │  qty  │ price  │
│ varchar │      timestamp      │ int32 │ double │
├─────────┼─────────────────────┼───────┼────────┤
│ A       │ 2024-01-01 09:30:00 │     5 │   10.0 │
│ A       │ 2024-01-01 11:15:00 │     3 │   12.0 │
│ B       │ 2024-01-01 08:00:00 │     7 │   NULL │
└─────────┴─────────────────────┴───────┴────────┘
```

With `USING`, the last column listed is the inequality column, matched with `>=`:

```sql
SELECT ticker, ts, qty, price
FROM trades
ASOF JOIN prices USING (ticker, ts)
ORDER BY ticker, ts;
```

```text
┌─────────┬─────────────────────┬───────┬────────┐
│ ticker  │         ts          │  qty  │ price  │
│ varchar │      timestamp      │ int32 │ double │
├─────────┼─────────────────────┼───────┼────────┤
│ A       │ 2024-01-01 09:30:00 │     5 │   10.0 │
│ A       │ 2024-01-01 11:15:00 │     3 │   12.0 │
└─────────┴─────────────────────┴───────┴────────┘
```

## POSITIONAL JOIN

`POSITIONAL JOIN` pairs rows by their position: the first row of the left table with the first row of the
right table, and so on. When one side is shorter, its columns are NULL for the remaining rows:

```sql
SELECT *
FROM (VALUES (1), (2), (3)) AS a(x)
POSITIONAL JOIN (VALUES ('a'), ('b')) AS b(y);
```

```text
┌───────┬─────────┐
│   x   │    y    │
│ int32 │ varchar │
├───────┼─────────┤
│     1 │ a       │
│     2 │ b       │
│     3 │ NULL    │
└───────┴─────────┘
```

The order of a table's rows is the order they were inserted in, so this is useful for putting together
columns that were stored separately.

## Self joins

A table can be joined with itself. Give each use its own alias. This lists each person with their manager:

```sql
CREATE TABLE staff (id INTEGER, name VARCHAR, manager_id INTEGER);
INSERT INTO staff VALUES (1, 'Ann', NULL), (2, 'Bob', 1), (3, 'Cid', 2);

SELECT e.name, m.name AS manager
FROM staff e
LEFT JOIN staff m ON e.manager_id = m.id
ORDER BY e.id;
```

```text
┌─────────┬─────────┐
│  name   │ manager │
│ varchar │ varchar │
├─────────┼─────────┤
│ Ann     │ NULL    │
│ Bob     │ Ann     │
│ Cid     │ Bob     │
└─────────┴─────────┘
```

## Joins on inequalities

A join condition does not have to be an equality. This puts each order into a size band:

```sql
CREATE TABLE bands (lo INTEGER, hi INTEGER, label VARCHAR);
INSERT INTO bands VALUES
    (0, 30, 'small'), (30, 60, 'medium'), (60, 100, 'large');

SELECT o.order_id, o.amount, b.label
FROM orders o
JOIN bands b ON o.amount >= b.lo AND o.amount < b.hi
ORDER BY o.order_id;
```

```text
┌──────────┬────────┬─────────┐
│ order_id │ amount │  label  │
│  int32   │ int32  │ varchar │
├──────────┼────────┼─────────┤
│       10 │     50 │ medium  │
│       11 │     20 │ small   │
│       12 │     70 │ large   │
│       13 │     15 │ small   │
└──────────┴────────┴─────────┘
```

`BETWEEN` works the same way: `ON o.amount BETWEEN b.lo AND b.hi`.
