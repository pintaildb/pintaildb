# Expressions and NULL

This page describes the expressions you can write in a query: operators, `CASE`, casts, pattern matching,
subqueries and lambdas. The last section explains how NULL behaves in each of them. Functions are described
in the [function reference](../functions/index.html).

The examples use this table:

```sql
CREATE TABLE items AS
    SELECT * FROM (VALUES
        (1, 'Pen',    3,    1.50),
        (2, 'pencil', 12,   0.80),
        (3, 'Paper',  NULL, 4.20),
        (4, 'eraser', 7,    NULL)
    ) v(id, name, qty, price);
```

## Arithmetic operators

| Operator | Meaning | Example | Result |
|---|---|---|---|
| `+` | addition | `2 + 3` | `5` |
| `-` | subtraction, or negation | `2 - 3`, `-x` | `-1` |
| `*` | multiplication | `2 * 3` | `6` |
| `/` | division | `7 / 2` | `3.5` |
| `//` | integer division | `7 // 2` | `3` |
| `%` | remainder | `7 % 2` | `1` |
| `**`, `^` | power | `2 ** 3` | `8.0` |

`/` gives the exact quotient as a `DOUBLE`, even for two integers. `//` divides and drops the fraction.

```sql
SELECT 7 / 2 AS a, 7 // 2 AS b, -7 // 2 AS c, 7 % 3 AS d, 2 ** 10 AS e;
```

```text
┌────────┬───────┬───────┬───────┬────────┐
│   a    │   b   │   c   │   d   │   e    │
│ double │ int32 │ int32 │ int32 │ double │
├────────┼───────┼───────┼───────┼────────┤
│    3.5 │     3 │    -3 │     1 │ 1024.0 │
└────────┴───────┴───────┴───────┴────────┘
```

Dividing by zero is an error. Wrap the expression in `TRY(...)` to get NULL instead:

```sql
SELECT 1 // 0;
```

```text
Invalid Input Error: Division by zero in expression (1 // 0). Use TRY(...) to return NULL for this expression, or SET error_on_division_by_zero=false to return NULL for all divisions by zero.
```

```sql
SELECT TRY(1 // 0) AS r;
```

```text
┌───────┐
│   r   │
│ int32 │
├───────┤
│  NULL │
└───────┘
```

The [numeric functions](../functions/numeric.md) cover rounding, absolute values, logarithms and the rest.

## Comparison operators

| Operator | Meaning |
|---|---|
| `=` | equal |
| `<>`, `!=` | not equal |
| `<`, `<=`, `>`, `>=` | less than, less or equal, greater than, greater or equal |

Text compares character by character, so upper-case letters sort before lower-case ones. Comparisons cannot
be chained: `1 < 2 = true` is an error; combine them with `AND`.

```sql
SELECT 1 <> 2 AS a, 'B' < 'a' AS b, 1 = 1.0 AS c;
```

```text
┌─────────┬─────────┬─────────┐
│    a    │    b    │    c    │
│ boolean │ boolean │ boolean │
├─────────┼─────────┼─────────┤
│ true    │ true    │ true    │
└─────────┴─────────┴─────────┘
```

## Logical operators

`AND`, `OR` and `NOT` combine boolean values. How they treat NULL is shown in the [NULL](#three-valued-logic)
section below.

```sql
SELECT name FROM items WHERE qty > 5 AND NOT name = 'eraser' OR id = 1;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Pen     │
│ pencil  │
└─────────┘
```

## String concatenation

`||` joins two strings. A value that is not a string is converted to text first. `||` also joins two lists.

```sql
SELECT 'pen' || 'cil' AS a, 'item ' || 42 AS b, [1, 2] || [3] AS c;
```

```text
┌─────────┬─────────┬───────────┐
│    a    │    b    │     c     │
│ varchar │ varchar │  int32[]  │
├─────────┼─────────┼───────────┤
│ pencil  │ item 42 │ [1, 2, 3] │
└─────────┴─────────┴───────────┘
```

`+` does not join strings. See the [text functions](../functions/text.md) for `concat`, which skips NULLs.

## Bitwise operators

| Operator | Meaning | Example | Result |
|---|---|---|---|
| `&` | bitwise AND | `5 & 3` | `1` |
| `\|` | bitwise OR | `5 \| 3` | `7` |
| `~` | bitwise NOT (prefix) | `~5` | `-6` |
| `<<` | shift left | `1 << 3` | `8` |
| `>>` | shift right | `16 >> 2` | `4` |

Bitwise exclusive OR is the function `xor(a, b)`.

```sql
SELECT 5 & 3 AS a, 5 | 3 AS b, ~5 AS c, 1 << 3 AS d, 16 >> 2 AS e,
       xor(5, 3) AS f;
```

```text
┌───────┬───────┬───────┬───────┬───────┬───────┐
│   a   │   b   │   c   │   d   │   e   │   f   │
│ int32 │ int32 │ int32 │ int32 │ int32 │ int32 │
├───────┼───────┼───────┼───────┼───────┼───────┤
│     1 │     7 │    -6 │     8 │     4 │     6 │
└───────┴───────┴───────┴───────┴───────┴───────┘
```

## Operator precedence

Operators bind in this order, tightest first. Operators on the same line are applied left to right; use
parentheses when in doubt.

| Operators |
|---|
| `.` and `[]` (field access, indexing, slicing), `::` (cast) |
| unary `-` and `+`, `~` |
| `**`, `^` |
| `*`, `/`, `//`, `%` |
| binary `+`, `-` |
| `<<`, `>>`, `&`, `\|` |
| `\|\|`, other operators |
| `IN`, `BETWEEN`, `LIKE`, `ILIKE`, `SIMILAR TO`, `GLOB` |
| `<`, `>`, `=`, `<=`, `>=`, `<>` |
| `IS`, `IS NULL`, `IS DISTINCT FROM` |
| `NOT` |
| `AND` |
| `OR` |

Two points that can surprise: unary minus binds tighter than `**`, and `**` is applied left to right.

```sql
SELECT 1 + 2 * 3 AS a, -2 ** 2 AS b, 2 ** 3 ** 2 AS c;
```

```text
┌───────┬────────┬────────┐
│   a   │   b    │   c    │
│ int32 │ double │ double │
├───────┼────────┼────────┤
│     7 │    4.0 │   64.0 │
└───────┴────────┴────────┘
```

## CASE

A searched `CASE` tests conditions in order and returns the result of the first one that is true. Without an
`ELSE`, the result is NULL when no condition is true.

```sql
SELECT name,
       CASE WHEN qty >= 10 THEN 'many'
            WHEN qty >= 5  THEN 'some'
            ELSE 'few'
       END AS stock
FROM items;
```

```text
┌─────────┬─────────┐
│  name   │  stock  │
│ varchar │ varchar │
├─────────┼─────────┤
│ Pen     │ few     │
│ pencil  │ many    │
│ Paper   │ few     │
│ eraser  │ some    │
└─────────┴─────────┘
```

A simple `CASE` compares one value with a list of values:

```sql
SELECT id, CASE id WHEN 1 THEN 'one' WHEN 2 THEN 'two' END AS word FROM items;
```

```text
┌───────┬─────────┐
│  id   │  word   │
│ int32 │ varchar │
├───────┼─────────┤
│     1 │ one     │
│     2 │ two     │
│     3 │ NULL    │
│     4 │ NULL    │
└───────┴─────────┘
```

## Casts

`CAST(x AS type)` and the shorter `x::type` convert a value to another type; a value that cannot be converted
is an error. `TRY_CAST(x AS type)` returns NULL instead. [Casting](types/casting.md) lists which conversions
exist and how they behave.

```sql
SELECT CAST('42' AS INTEGER) AS a, '3.5'::DOUBLE AS b,
       TRY_CAST('abc' AS INTEGER) AS c;
```

```text
┌───────┬────────┬───────┐
│   a   │   b    │   c   │
│ int32 │ double │ int32 │
├───────┼────────┼───────┤
│    42 │    3.5 │  NULL │
└───────┴────────┴───────┘
```

## IN and NOT IN

`x IN (a, b, ...)` is true when `x` equals one of the values. The values can also come from a subquery, which
must return one column. `x IN [list]` tests membership in a list value.

```sql
SELECT name FROM items WHERE id IN (1, 3);
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Pen     │
│ Paper   │
└─────────┘
```

```sql
SELECT name FROM items WHERE id NOT IN (SELECT id FROM items WHERE qty > 5);
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Pen     │
│ Paper   │
└─────────┘
```

```sql
SELECT 2 IN [1, 2, 3] AS found;
```

```text
┌─────────┐
│  found  │
│ boolean │
├─────────┤
│ true    │
└─────────┘
```

`NOT IN` with a NULL among the values is never true; see [NULL in IN](#comparisons-with-null).

## BETWEEN

`x BETWEEN a AND b` is the same as `x >= a AND x <= b`. `NOT BETWEEN` is its negation. The lower bound comes
first: `5 BETWEEN 10 AND 1` is false.

```sql
SELECT name FROM items WHERE price BETWEEN 1 AND 2;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Pen     │
└─────────┘
```

## Pattern matching

| Operator | Matches | Pattern syntax |
|---|---|---|
| `LIKE`, `NOT LIKE` | the whole string, case-sensitive | `%` any characters, `_` one character |
| `ILIKE`, `NOT ILIKE` | the whole string, ignoring case | as `LIKE` |
| `GLOB`, `NOT GLOB` | the whole string, case-sensitive | `*` any characters, `?` one character, `[...]` a set |
| `SIMILAR TO`, `NOT SIMILAR TO` | the whole string | a regular expression |
| `~`, `!~` | any part of the string | a regular expression |
| `~*` | any part of the string, ignoring case | a regular expression |

`LIKE` takes an `ESCAPE` character to match `%` or `_` literally. `~~`, `~~*` and `!~~` are other spellings of
`LIKE`, `ILIKE` and `NOT LIKE`.

```sql
SELECT name,
       name LIKE 'P%'      AS "like",
       name ILIKE 'p%'     AS "ilike",
       name GLOB '*er'     AS "glob",
       name ~ 'en'         AS "regex"
FROM items;
```

```text
┌─────────┬─────────┬─────────┬─────────┬─────────┐
│  name   │  like   │  ilike  │  glob   │  regex  │
│ varchar │ boolean │ boolean │ boolean │ boolean │
├─────────┼─────────┼─────────┼─────────┼─────────┤
│ Pen     │ true    │ true    │ false   │ true    │
│ pencil  │ false   │ true    │ false   │ true    │
│ Paper   │ true    │ true    │ true    │ false   │
│ eraser  │ false   │ false   │ true    │ false   │
└─────────┴─────────┴─────────┴─────────┴─────────┘
```

```sql
SELECT 'abc' SIMILAR TO 'a.c' AS a, '50%' LIKE '50\%' ESCAPE '\' AS b;
```

```text
┌─────────┬─────────┐
│    a    │    b    │
│ boolean │ boolean │
├─────────┼─────────┤
│ true    │ true    │
└─────────┴─────────┘
```

The [text functions](../functions/text.md) include `regexp_matches`, `regexp_replace`, `regexp_extract` and the
other regular expression functions.

## IS DISTINCT FROM

`a IS DISTINCT FROM b` is like `a <> b`, but treats NULL as an ordinary value: two NULLs are not distinct, and
NULL is distinct from any other value. It is never NULL itself. `IS NOT DISTINCT FROM` is its negation.

```sql
SELECT NULL = NULL AS eq, NULL IS NOT DISTINCT FROM NULL AS same,
       1 IS DISTINCT FROM NULL AS differ;
```

```text
┌─────────┬─────────┬─────────┐
│   eq    │  same   │ differ  │
│ boolean │ boolean │ boolean │
├─────────┼─────────┼─────────┤
│ NULL    │ true    │ true    │
└─────────┴─────────┴─────────┘
```

## Subqueries

### Scalar subqueries

A subquery in parentheses that returns one column can be used as a value. It is NULL when it returns no rows,
and an error when it returns more than one. It can refer to columns of the outer query (a correlated
subquery).

```sql
SELECT name, price, (SELECT round(avg(price), 2) FROM items) AS avg_price
FROM items
WHERE id <= 2;
```

```text
┌─────────┬──────────────┬───────────┐
│  name   │    price     │ avg_price │
│ varchar │ decimal(3,2) │  double   │
├─────────┼──────────────┼───────────┤
│ Pen     │         1.50 │      2.17 │
│ pencil  │         0.80 │      2.17 │
└─────────┴──────────────┴───────────┘
```

### EXISTS

`EXISTS (subquery)` is true when the subquery returns at least one row. `NOT EXISTS` is true when it returns
none.

```sql
SELECT name FROM items i
WHERE EXISTS (SELECT 1 FROM items j WHERE j.price > i.price);
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Pen     │
│ pencil  │
└─────────┘
```

### ANY and ALL

`x op ANY (subquery)` is true when the comparison holds for at least one row of the subquery, and
`x op ALL (subquery)` when it holds for every row. `op` is any comparison operator. `SOME` is another name for
`ANY`.

```sql
SELECT 5 > ANY (SELECT qty FROM items) AS any_smaller,
       5 > ALL (SELECT qty FROM items WHERE qty IS NOT NULL) AS all_smaller;
```

```text
┌─────────────┬─────────────┐
│ any_smaller │ all_smaller │
│   boolean   │   boolean   │
├─────────────┼─────────────┤
│ true        │ false       │
└─────────────┴─────────────┘
```

## Lambda functions

Many [list functions](../functions/list.md) take a lambda: a small function written `lambda x: expression`. A
lambda can take a second parameter, which is the element's position (from 1) in `list_transform` and
`list_filter`, and the next element in `list_reduce`.

```sql
SELECT list_transform([1, 2, 3], lambda x: x * 10) AS times_ten,
       list_filter([1, 2, 3, 4], lambda x: x % 2 = 0) AS evens,
       list_reduce([1, 2, 3, 4], lambda acc, x: acc + x) AS total;
```

```text
┌──────────────┬─────────┬───────┐
│  times_ten   │  evens  │ total │
│   int32[]    │ int32[] │ int32 │
├──────────────┼─────────┼───────┤
│ [10, 20, 30] │ [2, 4]  │    10 │
└──────────────┴─────────┴───────┘
```

A parameter hides a column or a table of the same name inside the lambda, also in front of a dot: in
`lambda m: m.a`, `m.a` is the field `a` of the parameter, even if the query has a column `m`. Give the parameter
another name to read the column.

The older arrow form `x -> x + 1` is an error by default. `SET lambda_syntax = 'ENABLE_SINGLE_ARROW'` turns it
on.

A list comprehension is a shorter way to write a transform and a filter together:

```sql
SELECT [x * 10 FOR x IN [1, 2, 3, 4] IF x > 2] AS big;
```

```text
┌──────────┐
│   big    │
│ int32[]  │
├──────────┤
│ [30, 40] │
└──────────┘
```

## COLLATE

`COLLATE` changes how text is compared and sorted. `NOCASE` ignores case and `NOACCENT` ignores accents; they
can be combined as `NOCASE.NOACCENT`. A collation can be given in an expression, in `ORDER BY`, or on a column
when a table is created.

```sql
SELECT 'Hello' COLLATE NOCASE = 'hello' AS a,
       'café' COLLATE NOACCENT = 'cafe' AS b;
```

```text
┌─────────┬─────────┐
│    a    │    b    │
│ boolean │ boolean │
├─────────┼─────────┤
│ true    │ true    │
└─────────┴─────────┘
```

```sql
SELECT name FROM items ORDER BY name COLLATE NOCASE;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ eraser  │
│ Paper   │
│ Pen     │
│ pencil  │
└─────────┘
```

## Parameters

A prepared statement marks the values it takes with `?` (numbered from left to right) or with `$1`, `$2`, ...
The values are given when the statement runs. See `PREPARE` and `EXECUTE` in
[Other statements](other.md); the client libraries bind parameters the same way.

```sql
PREPARE by_id AS SELECT name FROM items WHERE id = $1;
EXECUTE by_id(2);
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ pencil  │
└─────────┘
```

## NULL

NULL stands for a missing or unknown value. It is not a value of its own type: a column of any type can hold
NULL. Most operators and functions return NULL when an input is NULL.

```sql
SELECT qty + 1 AS a, 'qty: ' || qty AS b, qty = qty AS c
FROM items
WHERE name = 'Paper';
```

```text
┌───────┬─────────┬─────────┐
│   a   │    b    │    c    │
│ int32 │ varchar │ boolean │
├───────┼─────────┼─────────┤
│  NULL │ NULL    │ NULL    │
└───────┴─────────┴─────────┘
```

### Three-valued logic

A condition can be true, false or NULL (unknown). `AND` and `OR` give a definite answer when the other side
decides it: `false AND NULL` is false and `true OR NULL` is true. Otherwise the result is NULL.

| `a` | `b` | `a AND b` | `a OR b` |
|---|---|---|---|
| true | true | true | true |
| true | false | false | true |
| true | NULL | NULL | true |
| false | false | false | false |
| false | NULL | false | NULL |
| NULL | NULL | NULL | NULL |

`NOT NULL` is NULL. `WHERE`, `HAVING`, `QUALIFY` and `CASE WHEN` treat NULL as false: a row whose condition is
NULL is left out.

```sql
SELECT name FROM items WHERE qty > 5;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ pencil  │
│ eraser  │
└─────────┘
```

`Paper` has no `qty`, so `qty > 5` is NULL for it, and it is not returned; neither is it returned by
`qty <= 5`.

### Comparisons with NULL

Any comparison with NULL, including `NULL = NULL`, is NULL. To test for NULL, use `IS NULL` and
`IS NOT NULL`, or compare with [`IS DISTINCT FROM`](#is-distinct-from).

```sql
SELECT name FROM items WHERE qty IS NULL OR price IS NULL;
```

```text
┌─────────┐
│  name   │
│ varchar │
├─────────┤
│ Paper   │
│ eraser  │
└─────────┘
```

`x IN (...)` is NULL when no value matches and one of the values is NULL. So `NOT IN` with a NULL in its list
or subquery never returns a row:

```sql
SELECT 1 IN (2, NULL) AS a, 1 NOT IN (2, NULL) AS b;
```

```text
┌─────────┬─────────┐
│    a    │    b    │
│ boolean │ boolean │
├─────────┼─────────┤
│ NULL    │ NULL    │
└─────────┴─────────┘
```

`IS TRUE`, `IS FALSE`, `IS NOT TRUE` and `IS NOT FALSE` test a boolean and are never NULL: `NULL IS NOT TRUE`
is true.

### NULL in aggregates

Aggregate functions skip NULL inputs. `count(*)` counts rows, while `count(x)` counts the rows where `x` is not
NULL. An aggregate over no values, or only NULLs, returns NULL, except `count`, which returns 0.

```sql
SELECT count(*) AS all_rows, count(qty) AS with_qty, sum(qty) AS total,
       round(avg(qty), 2) AS average
FROM items;
```

```text
┌──────────┬──────────┬────────┬─────────┐
│ all_rows │ with_qty │ total  │ average │
│  int64   │  int64   │ int128 │ double  │
├──────────┼──────────┼────────┼─────────┤
│        4 │        3 │     22 │    7.33 │
└──────────┴──────────┴────────┴─────────┘
```

See the [aggregate functions](../functions/aggregate.md).

### NULL in GROUP BY and ORDER BY

`GROUP BY` puts all NULLs in one group. `ORDER BY` puts NULLs last by default, in both ascending and
descending order. Write `NULLS FIRST` or `NULLS LAST` to choose.

```sql
SELECT qty FROM items ORDER BY qty DESC;
```

```text
┌───────┐
│  qty  │
│ int32 │
├───────┤
│    12 │
│     7 │
│     3 │
│  NULL │
└───────┘
```

```sql
SELECT qty FROM items ORDER BY qty NULLS FIRST;
```

```text
┌───────┐
│  qty  │
│ int32 │
├───────┤
│  NULL │
│     3 │
│     7 │
│    12 │
└───────┘
```

### Replacing NULL

`coalesce(a, b, ...)` returns its first argument that is not NULL; `ifnull(a, b)` is the same with two
arguments. `nullif(a, b)` returns NULL when `a = b`, and `a` otherwise, which is useful to turn a placeholder
such as `0` or `''` into NULL. See the [utility functions](../functions/utility.md).

```sql
SELECT name, coalesce(qty, 0) AS qty, ifnull(price, 0) AS price,
       nullif(id, 1) AS id
FROM items;
```

```text
┌─────────┬───────┬───────────────┬───────┐
│  name   │  qty  │     price     │  id   │
│ varchar │ int32 │ decimal(12,2) │ int32 │
├─────────┼───────┼───────────────┼───────┤
│ Pen     │     3 │          1.50 │  NULL │
│ pencil  │    12 │          0.80 │     2 │
│ Paper   │     0 │          4.20 │     3 │
│ eraser  │     7 │          0.00 │     4 │
└─────────┴───────┴───────────────┴───────┘
```
