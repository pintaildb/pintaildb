# PIVOT and UNPIVOT

`PIVOT` turns the distinct values of a column into columns of their own, with an aggregate in each cell.
`UNPIVOT` does the reverse: it turns columns into rows. Both come in two forms: a short statement of their
own, and a clause in `FROM` written the SQL-standard way.

The examples use sales per region, year and quarter:

```sql
CREATE TABLE sales (
    region VARCHAR,
    year INTEGER,
    quarter VARCHAR,
    amount INTEGER
);
INSERT INTO sales VALUES
    ('east', 2023, 'Q1', 10), ('east', 2023, 'Q2', 20),
    ('east', 2024, 'Q1', 15), ('west', 2023, 'Q1', 5),
    ('west', 2024, 'Q2', 25), ('west', 2024, 'Q2', 5);
```

## PIVOT

```sql,no-run
PIVOT dataset
ON column_expr [, ...] [IN (value [, ...])]
USING aggregate [AS name] [, ...]
[GROUP BY column [, ...]]
[ORDER BY ...] [LIMIT ...]
```

`dataset` is a table, a view or a query in parentheses. `ON` names the column whose values become column
names, and `USING` the aggregate that fills the cells:

```sql
PIVOT sales ON quarter USING sum(amount);
```

```text
┌─────────┬───────┬────────┬────────┐
│ region  │ year  │   Q1   │   Q2   │
│ varchar │ int32 │ int128 │ int128 │
├─────────┼───────┼────────┼────────┤
│ east    │  2023 │     10 │     20 │
│ east    │  2024 │     15 │   NULL │
│ west    │  2023 │      5 │   NULL │
│ west    │  2024 │   NULL │     30 │
└─────────┴───────┴────────┴────────┘
```

The columns that are in neither `ON` nor `USING` (here `region` and `year`) make the rows: there is one row
for each combination of their values.

### GROUP BY

`GROUP BY` picks the columns that make the rows. The other columns are left out and their rows are
aggregated together:

```sql
PIVOT sales ON quarter USING sum(amount) GROUP BY region ORDER BY region;
```

```text
┌─────────┬────────┬────────┐
│ region  │   Q1   │   Q2   │
│ varchar │ int128 │ int128 │
├─────────┼────────┼────────┤
│ east    │     25 │     20 │
│ west    │      5 │     30 │
└─────────┴────────┴────────┘
```

### IN

By default there is one column for each distinct value of the `ON` column, in sorted order. `IN` lists the
values to make columns for. Values with no rows give NULL columns, and values not in the list are left out:

```sql
PIVOT sales
ON quarter IN ('Q1', 'Q2', 'Q3')
USING sum(amount)
GROUP BY region
ORDER BY region;
```

```text
┌─────────┬────────┬────────┬────────┐
│ region  │   Q1   │   Q2   │   Q3   │
│ varchar │ int128 │ int128 │ int128 │
├─────────┼────────┼────────┼────────┤
│ east    │     25 │     20 │   NULL │
│ west    │      5 │     30 │   NULL │
└─────────┴────────┴────────┴────────┘
```

### Several aggregates

With several aggregates in `USING`, each value gets one column per aggregate, named
`value_alias`:

```sql
PIVOT sales
ON quarter
USING sum(amount) AS total, count(*) AS n
GROUP BY region
ORDER BY region;
```

```text
┌─────────┬──────────┬───────┬──────────┬───────┐
│ region  │ Q1_total │ Q1_n  │ Q2_total │ Q2_n  │
│ varchar │  int128  │ int64 │  int128  │ int64 │
├─────────┼──────────┼───────┼──────────┼───────┤
│ east    │       25 │     2 │       20 │     1 │
│ west    │        5 │     1 │       30 │     2 │
└─────────┴──────────┴───────┴──────────┴───────┘
```

### Several ON columns

With several `ON` columns, there is a column for each combination of their values, named with the values
joined by `_`. An expression works as well:

```sql
PIVOT sales ON year, quarter USING sum(amount) GROUP BY region ORDER BY region;
```

```text
┌─────────┬─────────┬─────────┬─────────┬─────────┐
│ region  │ 2023_Q1 │ 2023_Q2 │ 2024_Q1 │ 2024_Q2 │
│ varchar │ int128  │ int128  │ int128  │ int128  │
├─────────┼─────────┼─────────┼─────────┼─────────┤
│ east    │      10 │      20 │      15 │    NULL │
│ west    │       5 │    NULL │    NULL │      30 │
└─────────┴─────────┴─────────┴─────────┴─────────┘
```

```sql
PIVOT sales ON 'Y' || year USING sum(amount) GROUP BY region ORDER BY region;
```

```text
┌─────────┬────────┬────────┐
│ region  │ Y2023  │ Y2024  │
│ varchar │ int128 │ int128 │
├─────────┼────────┼────────┤
│ east    │     30 │     15 │
│ west    │      5 │     30 │
└─────────┴────────┴────────┘
```

### Without USING

With no `USING`, the cells hold `count(*)`:

```sql
PIVOT sales ON quarter GROUP BY region ORDER BY region;
```

```text
┌─────────┬───────┬───────┐
│ region  │  Q1   │  Q2   │
│ varchar │ int64 │ int64 │
├─────────┼───────┼───────┤
│ east    │     2 │     1 │
│ west    │     1 │     2 │
└─────────┴───────┴───────┘
```

### PIVOT in a query

A `PIVOT` statement in parentheses can be used as a table in `FROM`, or as a CTE:

```sql
WITH wide AS (PIVOT sales ON quarter USING sum(amount) GROUP BY region)
SELECT region, Q1 + Q2 AS total FROM wide ORDER BY region;
```

```text
┌─────────┬────────┐
│ region  │ total  │
│ varchar │ int128 │
├─────────┼────────┤
│ east    │     45 │
│ west    │     35 │
└─────────┴────────┘
```

`PIVOT_WIDER` is another name for `PIVOT`.

## PIVOT in FROM (SQL standard)

The SQL-standard form is a clause after the table in `FROM`:

```sql,no-run
SELECT ... FROM dataset
PIVOT (
    aggregate [AS name] [, ...]
    FOR column IN (value [AS name] [, ...])
    [GROUP BY column [, ...]]
)
```

The `IN` list is required here. Without `GROUP BY`, the rows are grouped by every column not used in the
aggregate or `FOR`, so select only the columns you need first:

```sql
SELECT *
FROM (SELECT region, quarter, amount FROM sales)
PIVOT (sum(amount) FOR quarter IN ('Q1', 'Q2'))
ORDER BY region;
```

```text
┌─────────┬────────┬────────┐
│ region  │   Q1   │   Q2   │
│ varchar │ int128 │ int128 │
├─────────┼────────┼────────┤
│ east    │     25 │     20 │
│ west    │      5 │     30 │
└─────────┴────────┴────────┘
```

The values can be given column names, and there can be several aggregates:

```sql
SELECT *
FROM (SELECT region, quarter, amount FROM sales)
PIVOT (
    sum(amount) AS total, max(amount) AS top
    FOR quarter IN ('Q1' AS first, 'Q2' AS second)
)
ORDER BY region;
```

```text
┌─────────┬─────────────┬───────────┬──────────────┬────────────┐
│ region  │ first_total │ first_top │ second_total │ second_top │
│ varchar │   int128    │   int32   │    int128    │   int32    │
├─────────┼─────────────┼───────────┼──────────────┼────────────┤
│ east    │          25 │        15 │           20 │         20 │
│ west    │           5 │         5 │           30 │         25 │
└─────────┴─────────────┴───────────┴──────────────┴────────────┘
```

A `GROUP BY` inside the parentheses picks the row columns, as in the short form:

```sql
FROM sales
PIVOT (sum(amount) FOR quarter IN ('Q1', 'Q2') GROUP BY region)
ORDER BY region;
```

```text
┌─────────┬────────┬────────┐
│ region  │   Q1   │   Q2   │
│ varchar │ int128 │ int128 │
├─────────┼────────┼────────┤
│ east    │     25 │     20 │
│ west    │      5 │     30 │
└─────────┴────────┴────────┘
```

## UNPIVOT

The examples below unpivot a wide table with one column per quarter:

```sql
CREATE TABLE wide (region VARCHAR, Q1 INTEGER, Q2 INTEGER, Q3 INTEGER);
INSERT INTO wide VALUES ('east', 25, 20, NULL), ('west', 5, 30, 12);
```

```sql,no-run
UNPIVOT dataset
ON column [AS name] [, ...]
INTO NAME name_column VALUE value_column [, ...]
[ORDER BY ...] [LIMIT ...]
```

`ON` lists the columns to turn into rows. Each row of the input gives one row per listed column: the column's
name goes into the `NAME` column and its value into the `VALUE` column. The other columns are copied:

```sql
UNPIVOT wide
ON Q1, Q2, Q3
INTO NAME quarter VALUE amount
ORDER BY region, quarter;
```

```text
┌─────────┬─────────┬────────┐
│ region  │ quarter │ amount │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ east    │ Q1      │     25 │
│ east    │ Q2      │     20 │
│ west    │ Q1      │      5 │
│ west    │ Q2      │     30 │
│ west    │ Q3      │     12 │
└─────────┴─────────┴────────┘
```

Rows where the value is NULL (east's `Q3`) are left out.

Without `INTO`, the two columns are called `name` and `value`:

```sql
UNPIVOT wide ON Q1, Q2, Q3 ORDER BY region, name;
```

```text
┌─────────┬─────────┬───────┐
│ region  │  name   │ value │
│ varchar │ varchar │ int32 │
├─────────┼─────────┼───────┤
│ east    │ Q1      │    25 │
│ east    │ Q2      │    20 │
│ west    │ Q1      │     5 │
│ west    │ Q2      │    30 │
│ west    │ Q3      │    12 │
└─────────┴─────────┴───────┘
```

`AS` sets the name that goes into the `NAME` column:

```sql
UNPIVOT wide
ON Q1 AS first, Q2 AS second, Q3 AS third
INTO NAME quarter VALUE amount
ORDER BY region, amount;
```

```text
┌─────────┬─────────┬────────┐
│ region  │ quarter │ amount │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ east    │ second  │     20 │
│ east    │ first   │     25 │
│ west    │ first   │      5 │
│ west    │ third   │     12 │
│ west    │ second  │     30 │
└─────────┴─────────┴────────┘
```

### COLUMNS

Instead of listing the columns, use `COLUMNS(...)`: `COLUMNS(* EXCLUDE (...))` for every column but some,
or a regular expression on the names:

```sql
UNPIVOT wide
ON COLUMNS(* EXCLUDE (region))
INTO NAME quarter VALUE amount
ORDER BY region, quarter;
```

```text
┌─────────┬─────────┬────────┐
│ region  │ quarter │ amount │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ east    │ Q1      │     25 │
│ east    │ Q2      │     20 │
│ west    │ Q1      │      5 │
│ west    │ Q2      │     30 │
│ west    │ Q3      │     12 │
└─────────┴─────────┴────────┘
```

```sql
UNPIVOT wide
ON COLUMNS('^Q[12]$')
INTO NAME quarter VALUE amount
ORDER BY region, quarter;
```

```text
┌─────────┬───────┬─────────┬────────┐
│ region  │  Q3   │ quarter │ amount │
│ varchar │ int32 │ varchar │ int32  │
├─────────┼───────┼─────────┼────────┤
│ east    │  NULL │ Q1      │     25 │
│ east    │  NULL │ Q2      │     20 │
│ west    │    12 │ Q1      │      5 │
│ west    │    12 │ Q2      │     30 │
└─────────┴───────┴─────────┴────────┘
```

### Several value columns

To unpivot pairs (or larger sets) of columns together, list them in parentheses and give one `VALUE` column
for each column of the set:

```sql
CREATE TABLE budget (
    region VARCHAR,
    q1_sales INTEGER,
    q1_cost INTEGER,
    q2_sales INTEGER,
    q2_cost INTEGER
);
INSERT INTO budget VALUES ('east', 10, 4, 20, 9), ('west', 5, 2, 30, 12);

UNPIVOT budget
ON (q1_sales, q1_cost) AS q1, (q2_sales, q2_cost) AS q2
INTO NAME quarter VALUE sales, cost
ORDER BY region, quarter;
```

```text
┌─────────┬─────────┬───────┬───────┐
│ region  │ quarter │ sales │ cost  │
│ varchar │ varchar │ int32 │ int32 │
├─────────┼─────────┼───────┼───────┤
│ east    │ q1      │    10 │     4 │
│ east    │ q2      │    20 │     9 │
│ west    │ q1      │     5 │     2 │
│ west    │ q2      │    30 │    12 │
└─────────┴─────────┴───────┴───────┘
```

### UNPIVOT in a query

Like `PIVOT`, an `UNPIVOT` statement in parentheses can be used as a table:

```sql
SELECT region, quarter, amount
FROM (UNPIVOT wide ON Q1, Q2, Q3 INTO NAME quarter VALUE amount)
WHERE amount > 15
ORDER BY region, quarter;
```

```text
┌─────────┬─────────┬────────┐
│ region  │ quarter │ amount │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ east    │ Q1      │     25 │
│ east    │ Q2      │     20 │
│ west    │ Q2      │     30 │
└─────────┴─────────┴────────┘
```

## UNPIVOT in FROM (SQL standard)

```sql,no-run
SELECT ... FROM dataset
UNPIVOT [INCLUDE NULLS | EXCLUDE NULLS] (
    value_column
    FOR name_column IN (column [AS name] [, ...])
)
```

```sql
SELECT *
FROM wide
UNPIVOT (amount FOR quarter IN (Q1, Q2, Q3))
ORDER BY region, quarter;
```

```text
┌─────────┬─────────┬────────┐
│ region  │ quarter │ amount │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ east    │ Q1      │     25 │
│ east    │ Q2      │     20 │
│ west    │ Q1      │      5 │
│ west    │ Q2      │     30 │
│ west    │ Q3      │     12 │
└─────────┴─────────┴────────┘
```

`INCLUDE NULLS` keeps the rows where the value is NULL; `EXCLUDE NULLS`, the default, leaves them out:

```sql
SELECT *
FROM wide
UNPIVOT INCLUDE NULLS (amount FOR quarter IN (Q1, Q2, Q3))
ORDER BY region, quarter;
```

```text
┌─────────┬─────────┬────────┐
│ region  │ quarter │ amount │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ east    │ Q1      │     25 │
│ east    │ Q2      │     20 │
│ east    │ Q3      │   NULL │
│ west    │ Q1      │      5 │
│ west    │ Q2      │     30 │
│ west    │ Q3      │     12 │
└─────────┴─────────┴────────┘
```

The `IN` list can use `COLUMNS(...)`, and several value columns are unpivoted together by putting them in
parentheses:

```sql
SELECT *
FROM budget
UNPIVOT (
    (sales, cost)
    FOR quarter IN ((q1_sales, q1_cost) AS q1, (q2_sales, q2_cost) AS q2)
)
ORDER BY region, quarter;
```

```text
┌─────────┬─────────┬───────┬───────┐
│ region  │ quarter │ sales │ cost  │
│ varchar │ varchar │ int32 │ int32 │
├─────────┼─────────┼───────┼───────┤
│ east    │ q1      │    10 │     4 │
│ east    │ q2      │    20 │     9 │
│ west    │ q1      │     5 │     2 │
│ west    │ q2      │    30 │    12 │
└─────────┴─────────┴───────┴───────┘
```
