# SELECT

`SELECT` reads data and computes results. This page covers every clause of a query in the order it is
written, from the select list to `WITH`. Joins have their own page, [Joins](joins.md), and so do
[window functions](window.md), [MATCH_RECOGNIZE](match-recognize.md) and [PIVOT and UNPIVOT](pivot.md).

## The overall form

A query has these clauses, in this order. Only the select list is required:

```sql,no-run
[WITH [RECURSIVE] cte_name AS (query) [, ...]]
SELECT [DISTINCT | DISTINCT ON (expr, ...)] select_list
[FROM table_or_query [, ...] | join]
[WHERE condition]
[GROUP BY expr, ... | ALL]
[HAVING condition]
[WINDOW window_name AS (window_definition), ...]
[QUALIFY condition]
[ORDER BY expr [ASC | DESC] [NULLS FIRST | NULLS LAST], ... | ALL]
[LIMIT count [OFFSET skip]]
[USING SAMPLE sample]
```

Two queries can be combined with a set operation (`UNION`, `INTERSECT`, `EXCEPT`). `FROM` can also come
first, before `SELECT`.

The examples on this page use one small table:

```sql
CREATE TABLE emp (
    id INTEGER,
    name VARCHAR,
    dept VARCHAR,
    salary INTEGER,
    mgr INTEGER
);
INSERT INTO emp VALUES
    (1, 'Ann', 'eng',   120, NULL),
    (2, 'Bob', 'eng',   100, 1),
    (3, 'Cid', 'ops',    90, 1),
    (4, 'Dee', 'ops',    95, 3),
    (5, 'Eve', 'sales',  80, 1);
```

## The select list

The select list says which columns the result has. Each item is an expression, optionally followed by
`AS` and a name for the column. Expressions are described in [Expressions](expressions.md), and the
functions you can call in them in the [function reference](../functions/text.md).

```sql
SELECT name, salary * 12 AS yearly, upper(dept) AS dept FROM emp WHERE id <= 2;
```

```text
┌─────────┬────────┬─────────┐
│  name   │ yearly │  dept   │
│ varchar │ int32  │ varchar │
├─────────┼────────┼─────────┤
│ Ann     │   1440 │ ENG     │
│ Bob     │   1200 │ ENG     │
└─────────┴────────┴─────────┘
```

An alias can be used by later items of the same select list, and in `WHERE`, `GROUP BY` and `ORDER BY`:

```sql
SELECT salary / 10 AS tenth, tenth * 2 AS fifth FROM emp WHERE tenth > 10;
```

```text
┌────────┬────────┐
│ tenth  │ fifth  │
│ double │ double │
├────────┼────────┤
│   12.0 │   24.0 │
└────────┴────────┘
```

A `SELECT` with no `FROM` computes one row:

```sql
SELECT 1 + 1 AS two, 'hello' AS greeting;
```

```text
┌───────┬──────────┐
│  two  │ greeting │
│ int32 │ varchar  │
├───────┼──────────┤
│     2 │ hello    │
└───────┴──────────┘
```

### Star: `*`

`*` selects every column. `t.*` selects every column of the table or alias `t`.

```sql
SELECT * FROM emp LIMIT 2;
```

```text
┌───────┬─────────┬─────────┬────────┬───────┐
│  id   │  name   │  dept   │ salary │  mgr  │
│ int32 │ varchar │ varchar │ int32  │ int32 │
├───────┼─────────┼─────────┼────────┼───────┤
│     1 │ Ann     │ eng     │    120 │  NULL │
│     2 │ Bob     │ eng     │    100 │     1 │
└───────┴─────────┴─────────┴────────┴───────┘
```

`* EXCLUDE (...)` selects every column except the ones listed:

```sql
SELECT * EXCLUDE (id, mgr) FROM emp LIMIT 2;
```

```text
┌─────────┬─────────┬────────┐
│  name   │  dept   │ salary │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ Ann     │ eng     │    120 │
│ Bob     │ eng     │    100 │
└─────────┴─────────┴────────┘
```

`* REPLACE (expr AS column, ...)` selects every column, but replaces the value of the named columns with an
expression. The columns keep their position:

```sql
SELECT * REPLACE (salary * 2 AS salary, lower(name) AS name) FROM emp LIMIT 2;
```

```text
┌───────┬─────────┬─────────┬────────┬───────┐
│  id   │  name   │  dept   │ salary │  mgr  │
│ int32 │ varchar │ varchar │ int32  │ int32 │
├───────┼─────────┼─────────┼────────┼───────┤
│     1 │ ann     │ eng     │    240 │  NULL │
│     2 │ bob     │ eng     │    200 │     1 │
└───────┴─────────┴─────────┴────────┴───────┘
```

### COLUMNS

`COLUMNS(...)` expands to several columns, chosen by a regular expression on their names:

```sql
SELECT COLUMNS('^(name|dept)$') FROM emp LIMIT 2;
```

```text
┌─────────┬─────────┐
│  name   │  dept   │
│ varchar │ varchar │
├─────────┼─────────┤
│ Ann     │ eng     │
│ Bob     │ eng     │
└─────────┴─────────┘
```

or by a lambda that gets each column name and returns true for the ones to keep:

```sql
SELECT COLUMNS(lambda c: c LIKE '%a%') FROM emp LIMIT 2;
```

```text
┌─────────┬────────┐
│  name   │ salary │
│ varchar │ int32  │
├─────────┼────────┤
│ Ann     │    120 │
│ Bob     │    100 │
└─────────┴────────┘
```

`COLUMNS(*)` takes the same `EXCLUDE` and `REPLACE` as `*`. An expression around `COLUMNS` is applied to
each column it expands to:

```sql
SELECT max(COLUMNS(* EXCLUDE (name, dept))) FROM emp;
```

```text
┌───────┬────────┬───────┐
│  id   │ salary │  mgr  │
│ int32 │ int32  │ int32 │
├───────┼────────┼───────┤
│     5 │    120 │     3 │
└───────┴────────┴───────┘
```

### DISTINCT

`SELECT DISTINCT` removes duplicate rows from the result:

```sql
SELECT DISTINCT dept FROM emp ORDER BY dept;
```

```text
┌─────────┐
│  dept   │
│ varchar │
├─────────┤
│ eng     │
│ ops     │
│ sales   │
└─────────┘
```

`DISTINCT ON (expr, ...)` keeps one row for each distinct value of the expressions: the first one in the
`ORDER BY` order. This picks the best-paid person of each department:

```sql
SELECT DISTINCT ON (dept) dept, name, salary
FROM emp
ORDER BY dept, salary DESC;
```

```text
┌─────────┬─────────┬────────┐
│  dept   │  name   │ salary │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ eng     │ Ann     │    120 │
│ ops     │ Dee     │     95 │
│ sales   │ Eve     │     80 │
└─────────┴─────────┴────────┘
```

## FROM

`FROM` says where the rows come from. Separate several sources with commas to combine every row of one with
every row of the other (a cross join), or join them as described in [Joins](joins.md).

### Tables and aliases

A table can be given an alias with `AS` (the `AS` is optional). Columns can be renamed too, by listing new
names after the alias:

```sql
SELECT e.name, e.dept FROM emp AS e WHERE e.id = 1;
```

```text
┌─────────┬─────────┐
│  name   │  dept   │
│ varchar │ varchar │
├─────────┼─────────┤
│ Ann     │ eng     │
└─────────┴─────────┘
```

```sql
SELECT a, b FROM emp AS e(a, b) LIMIT 2;
```

```text
┌───────┬─────────┐
│   a   │    b    │
│ int32 │ varchar │
├───────┼─────────┤
│     1 │ Ann     │
│     2 │ Bob     │
└───────┴─────────┘
```

Listing fewer names than the table has columns renames only the first ones; the others keep their names.

### Subqueries

A query in parentheses can be used as a table:

```sql
SELECT dept, total
FROM (SELECT dept, sum(salary) AS total FROM emp GROUP BY dept) AS t
WHERE total > 100
ORDER BY dept;
```

```text
┌─────────┬────────┐
│  dept   │ total  │
│ varchar │ int128 │
├─────────┼────────┤
│ eng     │    220 │
│ ops     │    185 │
└─────────┴────────┘
```

A subquery in `FROM` can refer to columns of tables listed before it when it is marked `LATERAL`; see
[LATERAL joins](joins.md#lateral-joins).

### VALUES

`VALUES` makes a table from literal rows. Give it an alias with column names:

```sql
SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS t(n, letter);
```

```text
┌───────┬─────────┐
│   n   │ letter  │
│ int32 │ varchar │
├───────┼─────────┤
│     1 │ a       │
│     2 │ b       │
└───────┴─────────┘
```

### Table functions

A table function returns a table. `range(start, stop[, step])` and `generate_series(start, stop[, step])`
return a sequence of numbers; `range` leaves out `stop`, `generate_series` includes it:

```sql
SELECT * FROM range(3);
```

```text
┌───────┐
│ range │
│ int64 │
├───────┤
│     0 │
│     1 │
│     2 │
└───────┘
```

```sql
SELECT * FROM generate_series(0, 10, 5) AS s(x);
```

```text
┌───────┐
│   x   │
│ int64 │
├───────┤
│     0 │
│     5 │
│    10 │
└───────┘
```

### Files

A file name in quotes reads the file as a table. The format comes from the extension (`.csv`, `.parquet`,
`.json`, ...). Here a CSV file is written with `COPY` first, then read back:

```sql
COPY emp TO 'emp.csv';
SELECT name, salary FROM 'emp.csv' WHERE salary > 95;
```

```text
┌─────────┬────────┐
│  name   │ salary │
│ varchar │ int64  │
├─────────┼────────┤
│ Ann     │    120 │
│ Bob     │    100 │
└─────────┴────────┘
```

Functions such as `read_csv`, `read_json` and `read_parquet` do the same and take options, for example
`FROM read_csv('emp.csv', header = true)`. `COPY` is described in [Other statements](other.md).

### FROM first

A query can start with `FROM`. The select list then comes after it, or is left out, which means `SELECT *`:

```sql
FROM emp SELECT name WHERE salary > 100;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Ann     │
└─────────┘
```

```sql
FROM emp LIMIT 1;
```

```text
┌───────┬─────────┬─────────┬────────┬───────┐
│  id   │  name   │  dept   │ salary │  mgr  │
│ int32 │ varchar │ varchar │ int32  │ int32 │
├───────┼─────────┼─────────┼────────┼───────┤
│     1 │ Ann     │ eng     │    120 │  NULL │
└───────┴─────────┴─────────┴────────┴───────┘
```

## WHERE

`WHERE` keeps the rows for which a condition is true. Rows where it is false or NULL are left out:

```sql
SELECT name FROM emp WHERE dept = 'ops' AND salary > 90;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Dee     │
└─────────┘
```

The condition can contain subqueries:

```sql
SELECT name, salary
FROM emp
WHERE salary > (SELECT avg(salary) FROM emp)
ORDER BY name;
```

```text
┌─────────┬────────┐
│  name   │ salary │
│ varchar │ int32  │
├─────────┼────────┤
│ Ann     │    120 │
│ Bob     │    100 │
└─────────┴────────┘
```

## GROUP BY

`GROUP BY` puts rows with the same values of the grouping expressions into one group, and the
[aggregate functions](../functions/aggregate.md) in the select list are computed per group:

```sql
SELECT dept, count(*) AS n, avg(salary) AS avg_salary
FROM emp
GROUP BY dept
ORDER BY dept;
```

```text
┌─────────┬───────┬────────────┐
│  dept   │   n   │ avg_salary │
│ varchar │ int64 │   double   │
├─────────┼───────┼────────────┤
│ eng     │     2 │      110.0 │
│ ops     │     2 │       92.5 │
│ sales   │     1 │       80.0 │
└─────────┴───────┴────────────┘
```

An aggregate can take a `FILTER (WHERE ...)` clause, which limits the rows it sees:

```sql
SELECT dept, count(*) FILTER (WHERE salary > 90) AS well_paid
FROM emp
GROUP BY dept
ORDER BY dept;
```

```text
┌─────────┬───────────┐
│  dept   │ well_paid │
│ varchar │   int64   │
├─────────┼───────────┤
│ eng     │         2 │
│ ops     │         1 │
│ sales   │         0 │
└─────────┴───────────┘
```

### GROUP BY ALL

`GROUP BY ALL` groups by every item of the select list that is not an aggregate:

```sql
SELECT dept, mgr IS NULL AS top, count(*) AS n
FROM emp
GROUP BY ALL
ORDER BY ALL;
```

```text
┌─────────┬─────────┬───────┐
│  dept   │   top   │   n   │
│ varchar │ boolean │ int64 │
├─────────┼─────────┼───────┤
│ eng     │ false   │     1 │
│ eng     │ true    │     1 │
│ ops     │ false   │     2 │
│ sales   │ false   │     1 │
└─────────┴─────────┴───────┘
```

### GROUPING SETS, ROLLUP and CUBE

`GROUPING SETS` computes several groupings in one query. Each set in the list is one grouping; `()` is the
grand total. Columns that are not in a row's grouping are NULL:

```sql
SELECT dept, sum(salary) AS total
FROM emp
GROUP BY GROUPING SETS ((dept), ())
ORDER BY dept NULLS LAST;
```

```text
┌─────────┬────────┐
│  dept   │ total  │
│ varchar │ int128 │
├─────────┼────────┤
│ eng     │    220 │
│ ops     │    185 │
│ sales   │     80 │
│ NULL    │    485 │
└─────────┴────────┘
```

`ROLLUP (a, b)` is short for `GROUPING SETS ((a, b), (a), ())`: the groups, then subtotals, then the total.
`CUBE (a, b)` is short for every combination: `GROUPING SETS ((a, b), (a), (b), ())`.

```sql
SELECT dept, mgr, count(*) AS n
FROM emp
GROUP BY ROLLUP (dept, mgr)
ORDER BY ALL;
```

```text
┌─────────┬───────┬───────┐
│  dept   │  mgr  │   n   │
│ varchar │ int32 │ int64 │
├─────────┼───────┼───────┤
│ eng     │     1 │     1 │
│ eng     │  NULL │     1 │
│ eng     │  NULL │     2 │
│ ops     │     1 │     1 │
│ ops     │     3 │     1 │
│ ops     │  NULL │     2 │
│ sales   │     1 │     1 │
│ sales   │  NULL │     1 │
│ NULL    │  NULL │     5 │
└─────────┴───────┴───────┘
```

`grouping(expr, ...)` (also called `grouping_id`) tells you which columns a row was grouped by, so you can
tell a subtotal's NULL from a NULL in the data. It returns a bit for each argument: 1 when that column is
not part of the row's grouping.

```sql
SELECT dept, mgr, grouping(dept, mgr) AS g, count(*) AS n
FROM emp
GROUP BY GROUPING SETS ((dept), (mgr), ())
ORDER BY g, dept, mgr;
```

```text
┌─────────┬───────┬───────┬───────┐
│  dept   │  mgr  │   g   │   n   │
│ varchar │ int32 │ int64 │ int64 │
├─────────┼───────┼───────┼───────┤
│ eng     │  NULL │     1 │     2 │
│ ops     │  NULL │     1 │     2 │
│ sales   │  NULL │     1 │     1 │
│ NULL    │     1 │     2 │     3 │
│ NULL    │     3 │     2 │     1 │
│ NULL    │  NULL │     2 │     1 │
│ NULL    │  NULL │     3 │     5 │
└─────────┴───────┴───────┴───────┘
```

Here `g` is 1 when the row is grouped by `dept` only, 2 when grouped by `mgr` only, and 3 for the total.
The row `NULL, NULL, 2` is the group of people whose `mgr` is NULL, not a total.

## HAVING

`HAVING` filters groups, after the aggregates are computed. It can use aggregates, which `WHERE` cannot:

```sql
SELECT dept, avg(salary) AS avg_salary
FROM emp
GROUP BY dept
HAVING count(*) > 1
ORDER BY dept;
```

```text
┌─────────┬────────────┐
│  dept   │ avg_salary │
│ varchar │   double   │
├─────────┼────────────┤
│ eng     │      110.0 │
│ ops     │       92.5 │
└─────────┴────────────┘
```

## WINDOW

The `WINDOW` clause names a window definition, so that several window functions can share it:

```sql
SELECT name, salary, rank() OVER w AS rnk, sum(salary) OVER w AS running
FROM emp
WINDOW w AS (ORDER BY salary DESC)
ORDER BY salary DESC;
```

```text
┌─────────┬────────┬───────┬─────────┐
│  name   │ salary │  rnk  │ running │
│ varchar │ int32  │ int64 │ int128  │
├─────────┼────────┼───────┼─────────┤
│ Ann     │    120 │     1 │     120 │
│ Bob     │    100 │     2 │     220 │
│ Dee     │     95 │     3 │     315 │
│ Cid     │     90 │     4 │     405 │
│ Eve     │     80 │     5 │     485 │
└─────────┴────────┴───────┴─────────┘
```

Window functions are described in [Window functions](window.md).

## QUALIFY

`QUALIFY` filters rows on the result of window functions, as `HAVING` does for aggregates. This keeps the
best-paid person of each department:

```sql
SELECT name, dept, salary
FROM emp
QUALIFY row_number() OVER (PARTITION BY dept ORDER BY salary DESC) = 1
ORDER BY dept;
```

```text
┌─────────┬─────────┬────────┐
│  name   │  dept   │ salary │
│ varchar │ varchar │ int32  │
├─────────┼─────────┼────────┤
│ Ann     │ eng     │    120 │
│ Dee     │ ops     │     95 │
│ Eve     │ sales   │     80 │
└─────────┴─────────┴────────┘
```

## ORDER BY

`ORDER BY` sorts the result. Each sort key can be followed by `ASC` (the default) or `DESC`, and by
`NULLS FIRST` or `NULLS LAST`. By default NULLs sort last, in both directions:

```sql
SELECT name, mgr FROM emp ORDER BY mgr DESC NULLS FIRST, name;
```

```text
┌─────────┬───────┐
│  name   │  mgr  │
│ varchar │ int32 │
├─────────┼───────┤
│ Ann     │  NULL │
│ Dee     │     3 │
│ Bob     │     1 │
│ Cid     │     1 │
│ Eve     │     1 │
└─────────┴───────┘
```

A sort key can be a column of the result named by its alias, or by its position (starting at 1):

```sql
SELECT name AS who, salary FROM emp ORDER BY 2 DESC, who LIMIT 3;
```

```text
┌─────────┬────────┐
│   who   │ salary │
│ varchar │ int32  │
├─────────┼────────┤
│ Ann     │    120 │
│ Bob     │    100 │
│ Dee     │     95 │
└─────────┴────────┘
```

`ORDER BY ALL` sorts by every column of the result, from left to right:

```sql
SELECT dept, name FROM emp ORDER BY ALL DESC LIMIT 3;
```

```text
┌─────────┬─────────┐
│  dept   │  name   │
│ varchar │ varchar │
├─────────┼─────────┤
│ sales   │ Eve     │
│ ops     │ Dee     │
│ ops     │ Cid     │
└─────────┴─────────┘
```

A collation changes how text is compared. `COLLATE NOCASE` ignores case:

```sql
SELECT s FROM (VALUES ('b'), ('B'), ('a')) AS t(s) ORDER BY s COLLATE NOCASE, s;
```

```text
┌─────────┐
│    s    │
│ varchar │
├─────────┤
│ a       │
│ B       │
│ b       │
└─────────┘
```

See [Text types](types/text.md) for the collations.

## LIMIT and OFFSET

`LIMIT n` returns at most `n` rows. `OFFSET m` skips the first `m` rows first. Without `ORDER BY` which rows
you get is not defined, so use the two together:

```sql
SELECT name FROM emp ORDER BY name LIMIT 2 OFFSET 1;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Bob     │
│ Cid     │
└─────────┘
```

`LIMIT` can also be a percentage of the rows, written with `%` or `PERCENT`:

```sql
SELECT name FROM emp ORDER BY name LIMIT 40 PERCENT;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Ann     │
│ Bob     │
└─────────┘
```

## Samples

`USING SAMPLE` returns a random sample of the rows. The sample is taken from the rows `FROM` produces (after
any joins), before `WHERE`, `GROUP BY` and the rest of the query. It can be a number of rows or a
percentage, with a sampling method and a seed:

```sql,no-run
SELECT ... FROM ... USING SAMPLE 10;      -- 10 rows
SELECT ... FROM ... USING SAMPLE 10 ROWS;
SELECT ... FROM ... USING SAMPLE 10%;     -- about 10% of the rows
SELECT ... FROM ... USING SAMPLE 10 PERCENT (bernoulli);
SELECT ... FROM ... USING SAMPLE reservoir(20%) REPEATABLE (42);
SELECT ... FROM tbl TABLESAMPLE reservoir(5 ROWS) REPEATABLE (1);
```

The methods are:

| Method | What it does |
|---|---|
| `reservoir` | Exactly the number of rows asked for (or that percentage). The default for a row count. |
| `bernoulli` | Each row is kept with the given probability, so the count varies. |
| `system` | Whole blocks of rows are kept or dropped. Fast, but coarse. The default for a percentage. |

`TABLESAMPLE` after a table in `FROM` samples that table before the rest of the query runs. With a fixed
number of rows, the count of the result is known even though the rows are random:

```sql
SELECT count(*) AS n FROM range(1000) USING SAMPLE 10 ROWS;
```

```text
┌───────┐
│   n   │
│ int64 │
├───────┤
│    10 │
└───────┘
```

```sql
SELECT count(*) AS n
FROM range(1000)
TABLESAMPLE reservoir(5 ROWS) REPEATABLE (1);
```

```text
┌───────┐
│   n   │
│ int64 │
├───────┤
│     5 │
└───────┘
```

## Set operations

Set operations combine the results of two queries that have the same number of columns. The columns are
matched by position and named after the first query.

| Operation | Result |
|---|---|
| `UNION` | The rows of both, without duplicates |
| `UNION ALL` | The rows of both, duplicates kept |
| `INTERSECT` | The rows in both, without duplicates |
| `INTERSECT ALL` | The rows in both, each as many times as it appears in both |
| `EXCEPT` | The rows of the first that are not in the second, without duplicates |
| `EXCEPT ALL` | Like `EXCEPT`, but one row of the second removes only one copy from the first |

```sql
SELECT dept FROM emp WHERE salary > 95
UNION
SELECT dept FROM emp WHERE mgr = 3
ORDER BY dept;
```

```text
┌─────────┐
│  dept   │
│ varchar │
├─────────┤
│ eng     │
│ ops     │
└─────────┘
```

```sql
SELECT x FROM (VALUES (1), (1), (2), (3)) AS a(x)
EXCEPT ALL
SELECT x FROM (VALUES (1), (2)) AS b(x)
ORDER BY x;
```

```text
┌───────┐
│   x   │
│ int32 │
├───────┤
│     1 │
│     3 │
└───────┘
```

```sql
SELECT x FROM (VALUES (1), (1), (2), (3)) AS a(x)
INTERSECT ALL
SELECT x FROM (VALUES (1), (1), (2)) AS b(x)
ORDER BY x;
```

```text
┌───────┐
│   x   │
│ int32 │
├───────┤
│     1 │
│     1 │
│     2 │
└───────┘
```

An `ORDER BY` or `LIMIT` at the end applies to the combined result.

### UNION BY NAME

`UNION BY NAME` and `UNION ALL BY NAME` match columns by name instead of position. A column that only one
side has is NULL in the rows of the other:

```sql
SELECT 1 AS a, 2 AS b
UNION ALL BY NAME
SELECT 3 AS b, 4 AS c;
```

```text
┌───────┬───────┬───────┐
│   a   │   b   │   c   │
│ int32 │ int32 │ int32 │
├───────┼───────┼───────┤
│     1 │     2 │  NULL │
│  NULL │     3 │     4 │
└───────┴───────┴───────┘
```

## WITH

`WITH` defines common table expressions (CTEs): named queries that the main query, and later CTEs, can use
like tables. Separate several with commas:

```sql
WITH well_paid AS (
    SELECT * FROM emp WHERE salary >= 95
), per_dept AS (
    SELECT dept, count(*) AS n FROM well_paid GROUP BY dept
)
SELECT * FROM per_dept ORDER BY dept;
```

```text
┌─────────┬───────┐
│  dept   │   n   │
│ varchar │ int64 │
├─────────┼───────┤
│ eng     │     2 │
│ ops     │     1 │
└─────────┴───────┘
```

A CTE can be given column names: `WITH t(a, b) AS (...)`.

### MATERIALIZED

`AS MATERIALIZED` computes the CTE once and stores its result, which helps when the CTE is used several
times and is costly. `AS NOT MATERIALIZED` asks for it to be inlined into the query wherever it is used.
The result is the same either way:

```sql
WITH totals AS MATERIALIZED (
    SELECT dept, sum(salary) AS total FROM emp GROUP BY dept
)
SELECT a.dept, b.dept AS other
FROM totals a, totals b
WHERE a.total < b.total
ORDER BY ALL;
```

```text
┌─────────┬─────────┐
│  dept   │  other  │
│ varchar │ varchar │
├─────────┼─────────┤
│ ops     │ eng     │
│ sales   │ eng     │
│ sales   │ ops     │
└─────────┴─────────┘
```

### WITH RECURSIVE

`WITH RECURSIVE` lets a CTE refer to itself. It is written as a starting query, `UNION` or `UNION ALL`,
and a query that uses the CTE. The second query runs again on the rows the previous step produced, until it
produces none. Counting to 5:

```sql
WITH RECURSIVE cnt(n) AS (
    SELECT 1
    UNION ALL
    SELECT n + 1 FROM cnt WHERE n < 5
)
SELECT * FROM cnt;
```

```text
┌───────┐
│   n   │
│ int32 │
├───────┤
│     1 │
│     2 │
│     3 │
│     4 │
│     5 │
└───────┘
```

Walking a tree, here who reports to whom, starting from the person without a manager:

```sql
WITH RECURSIVE chain AS (
    SELECT id, name, 0 AS depth FROM emp WHERE mgr IS NULL
    UNION ALL
    SELECT e.id, e.name, c.depth + 1
    FROM emp e JOIN chain c ON e.mgr = c.id
)
SELECT * FROM chain ORDER BY depth, name;
```

```text
┌───────┬─────────┬───────┐
│  id   │  name   │ depth │
│ int32 │ varchar │ int32 │
├───────┼─────────┼───────┤
│     1 │ Ann     │     0 │
│     2 │ Bob     │     1 │
│     3 │ Cid     │     1 │
│     5 │ Eve     │     1 │
│     4 │ Dee     │     2 │
└───────┴─────────┴───────┘
```

With `UNION`, rows the CTE already produced are not added again, which stops a walk over a graph with
cycles.

### USING KEY

`WITH RECURSIVE name USING KEY (columns)` keeps one row per key: a row produced later replaces the earlier
row with the same key instead of being added. This keeps the working set small, for example when computing
shortest distances:

```sql
CREATE TABLE edges (src INTEGER, dst INTEGER, len INTEGER);
INSERT INTO edges VALUES (1, 2, 5), (1, 3, 1), (3, 2, 1), (2, 4, 1);

WITH RECURSIVE dist(node, d) USING KEY (node) AS (
    SELECT 1, 0
    UNION
    SELECT e.dst, dist.d + e.len
    FROM dist JOIN edges e ON e.src = dist.node
    LEFT JOIN recurring.dist AS known ON known.node = e.dst
    WHERE known.d IS NULL OR dist.d + e.len < known.d
)
SELECT * FROM dist ORDER BY node;
```

```text
┌───────┬───────┐
│ node  │   d   │
│ int32 │ int32 │
├───────┼───────┤
│     1 │     0 │
│     2 │     2 │
│     3 │     1 │
│     4 │     3 │
└───────┴───────┘
```

Inside the recursive part, `recurring.name` is the table of all keys so far, with their current rows.

## VALUES as a query

`VALUES` on its own is a query. Its columns are named `col0`, `col1`, ...:

```sql
VALUES (1, 'a'), (2, 'b');
```

```text
┌───────┬─────────┐
│ col0  │  col1   │
│ int32 │ varchar │
├───────┼─────────┤
│     1 │ a       │
│     2 │ b       │
└───────┴─────────┘
```
