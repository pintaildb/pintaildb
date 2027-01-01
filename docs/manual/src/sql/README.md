# The SQL dialect

This part of the manual describes the SQL that PintailDB understands. This page gives an overview for readers
who already know basic SQL: how statements, comments, names and literals are written, and the shortcuts that
PintailDB adds to standard SQL. The pages listed at the end describe each part in detail.

The examples on this page use a small table:

```sql
CREATE TABLE sales AS
    SELECT * FROM (VALUES
        (1, 'north', 'pen',    3, 1.50),
        (2, 'south', 'pen',    5, 1.50),
        (3, 'north', 'pencil', 2, 0.80),
        (4, 'south', 'paper', 10, 4.20)
    ) v(id, region, item, qty, price);
```

## Statements

A statement ends with a semicolon. You can put several statements on one line, or spread one statement over
many lines:

```sql
SELECT 1 AS a; SELECT 2 AS b;
```

```text
┌───────┐
│   a   │
│ int32 │
├───────┤
│     1 │
└───────┘
┌───────┐
│   b   │
│ int32 │
├───────┤
│     2 │
└───────┘
```

Keywords are not case-sensitive: `SELECT`, `select` and `Select` are the same. This manual writes them in
upper case.

## Comments

`--` starts a comment that runs to the end of the line. `/* ... */` encloses a comment that can span lines:

```sql
SELECT 42 AS answer; -- the rest of this line is ignored
SELECT /* this is ignored too */ 'hi' AS greeting;
```

```text
┌────────┐
│ answer │
│ int32  │
├────────┤
│     42 │
└────────┘
┌──────────┐
│ greeting │
│ varchar  │
├──────────┤
│ hi       │
└──────────┘
```

## Identifiers

Names of tables, columns and other objects are not case-sensitive: `region`, `Region` and `REGION` all refer
to the same column. A name keeps the case it was created with when it is shown.

Put a name in double quotes when it contains spaces or other special characters, or when it is a reserved
keyword. A double quote inside a quoted name is written twice:

```sql
CREATE TABLE "Order Lines" ("Line No" INTEGER, "select" VARCHAR);
INSERT INTO "Order Lines" VALUES (1, 'x');
SELECT "line no", "select" FROM "order lines";
```

```text
┌─────────┬─────────┐
│ Line No │ select  │
│  int32  │ varchar │
├─────────┼─────────┤
│       1 │ x       │
└─────────┴─────────┘
```

Quoted names are matched without regard to case too, so `"line no"` finds the column `"Line No"`.

## Keywords

`pintaildb_keywords()` lists the keywords. Those in the `reserved` category cannot be used as names unless you
quote them:

```sql
SELECT keyword_category, count(*) AS keywords
FROM pintaildb_keywords()
GROUP BY ALL
ORDER BY ALL;
```

```text
┌──────────────────┬──────────┐
│ keyword_category │ keywords │
│     varchar      │  int64   │
├──────────────────┼──────────┤
│ column_name      │       55 │
│ reserved         │       76 │
│ type_function    │       36 │
│ unreserved       │      345 │
└──────────────────┴──────────┘
```

## String literals

A string is written in single quotes. A single quote inside the string is written twice:

```sql
SELECT 'it''s' AS s;
```

```text
┌─────────┐
│    s    │
│ varchar │
├─────────┤
│ it's    │
└─────────┘
```

Two string literals separated only by white space that includes a line break are joined into one:

```sql
SELECT 'first part, '
       'second part' AS s;
```

```text
┌─────────────────────────┐
│            s            │
│         varchar         │
├─────────────────────────┤
│ first part, second part │
└─────────────────────────┘
```

A backslash has no special meaning in an ordinary string. In an escape string, written `E'...'`, a backslash
starts an escape sequence such as `\n` (line break) or `\t` (tab):

```sql
SELECT length('a\tb') AS plain, length(E'a\tb') AS escaped;
```

```text
┌───────┬─────────┐
│ plain │ escaped │
│ int64 │  int64  │
├───────┼─────────┤
│     4 │       3 │
└───────┴─────────┘
```

Dollar quoting writes a string between two `$$`, or between two equal tags such as `$tag$`. Nothing inside
needs escaping, which helps with text that contains quotes:

```sql
SELECT $$it's "quoted"$$ AS a, $x$a $$ b$x$ AS b;
```

```text
┌───────────────┬─────────┐
│       a       │    b    │
│    varchar    │ varchar │
├───────────────┼─────────┤
│ it's "quoted" │ a $$ b  │
└───────────────┴─────────┘
```

A blob (binary string) literal is written `x'...'` with hexadecimal digits; see
[Text and binary](types/text.md).

## Numeric literals

A whole number is an integer; its type is the smallest of `INTEGER`, `BIGINT`, `HUGEINT` that holds it. A
number with a decimal point is a `DECIMAL`, and a number with an exponent is a `DOUBLE`. Underscores can
separate groups of digits:

```sql
SELECT 42 AS a, 1_000_000 AS b, 1.25 AS c, 1.5e3 AS d,
       12345678901234567890 AS e;
```

```text
┌───────┬─────────┬──────────────┬────────┬──────────────────────┐
│   a   │    b    │      c       │   d    │          e           │
│ int32 │  int32  │ decimal(3,2) │ double │        int128        │
├───────┼─────────┼──────────────┼────────┼──────────────────────┤
│    42 │ 1000000 │         1.25 │ 1500.0 │ 12345678901234567890 │
└───────┴─────────┴──────────────┴────────┴──────────────────────┘
```

Other literals:

| Literal | Example |
|---|---|
| Boolean | `TRUE`, `FALSE` |
| NULL | `NULL` |
| Date and time | `DATE '2024-01-31'`, `TIMESTAMP '2024-01-31 12:00:00'`, `INTERVAL 3 DAY` ([Dates and times](types/datetime.md)) |
| List | `[1, 2, 3]` ([Nested types](types/nested.md)) |
| Struct | `{'name': 'pen', 'qty': 3}` |
| Map | `MAP {'a': 1, 'b': 2}` |

## Friendly SQL

PintailDB adds a number of shortcuts to standard SQL. Each is described in detail on the page linked.

### FROM first

A query can start with `FROM`. Without a `SELECT` it returns all columns. See [SELECT](select.md).

```sql
FROM sales LIMIT 2;
```

```text
┌───────┬─────────┬─────────┬───────┬──────────────┐
│  id   │ region  │  item   │  qty  │    price     │
│ int32 │ varchar │ varchar │ int32 │ decimal(3,2) │
├───────┼─────────┼─────────┼───────┼──────────────┤
│     1 │ north   │ pen     │     3 │         1.50 │
│     2 │ south   │ pen     │     5 │         1.50 │
└───────┴─────────┴─────────┴───────┴──────────────┘
```

```sql
FROM sales SELECT item WHERE qty > 4;
```

```text
┌─────────┐
│  item   │
│ varchar │
├─────────┤
│ pen     │
│ paper   │
└─────────┘
```

### SELECT * EXCLUDE, REPLACE and RENAME

`EXCLUDE` leaves columns out of `*`, `REPLACE` swaps a column for an expression, and `RENAME` gives a column a
new name. See [SELECT](select.md).

```sql
SELECT * EXCLUDE (id, price) FROM sales LIMIT 2;
```

```text
┌─────────┬─────────┬───────┐
│ region  │  item   │  qty  │
│ varchar │ varchar │ int32 │
├─────────┼─────────┼───────┤
│ north   │ pen     │     3 │
│ south   │ pen     │     5 │
└─────────┴─────────┴───────┘
```

```sql
SELECT * REPLACE (qty * 10 AS qty) RENAME (item AS product) FROM sales LIMIT 2;
```

```text
┌───────┬─────────┬─────────┬───────┬──────────────┐
│  id   │ region  │ product │  qty  │    price     │
│ int32 │ varchar │ varchar │ int32 │ decimal(3,2) │
├───────┼─────────┼─────────┼───────┼──────────────┤
│     1 │ north   │ pen     │    30 │         1.50 │
│     2 │ south   │ pen     │    50 │         1.50 │
└───────┴─────────┴─────────┴───────┴──────────────┘
```

### COLUMNS

`COLUMNS(...)` stands for every column whose name matches a regular expression (or for which a lambda is
true), and applies the surrounding expression to each. See [SELECT](select.md).

```sql
SELECT max(COLUMNS('qty|price')) FROM sales;
```

```text
┌───────┬──────────────┐
│  qty  │    price     │
│ int32 │ decimal(3,2) │
├───────┼──────────────┤
│    10 │         4.20 │
└───────┴──────────────┘
```

### GROUP BY ALL and ORDER BY ALL

`GROUP BY ALL` groups by every column in the select list that is not an aggregate. `ORDER BY ALL` sorts by
every column, left to right. See [SELECT](select.md).

```sql
SELECT region, sum(qty) AS total FROM sales GROUP BY ALL ORDER BY ALL;
```

```text
┌─────────┬────────┐
│ region  │ total  │
│ varchar │ int128 │
├─────────┼────────┤
│ north   │      5 │
│ south   │     15 │
└─────────┴────────┘
```

### Column aliases in WHERE, GROUP BY and later columns

An alias defined in the select list can be used in `WHERE`, `GROUP BY` and `HAVING`, and in the columns that
follow it in the same select list. See [SELECT](select.md).

```sql
SELECT qty * price AS amount, amount * 2 AS doubled FROM sales WHERE amount > 5;
```

```text
┌───────────────┬───────────────┐
│    amount     │    doubled    │
│ decimal(13,2) │ decimal(18,2) │
├───────────────┼───────────────┤
│          7.50 │         15.00 │
│         42.00 │         84.00 │
└───────────────┴───────────────┘
```

An alias can also be written in front, as `name: expression`:

```sql
SELECT total: qty * price FROM sales LIMIT 1;
```

```text
┌───────────────┐
│     total     │
│ decimal(13,2) │
├───────────────┤
│          4.50 │
└───────────────┘
```

### Trailing commas

A comma after the last item of a select list, a column list, a list literal or a struct literal is allowed:

```sql
SELECT
    item,
    qty,
FROM sales
LIMIT 1;
```

```text
┌─────────┬───────┐
│  item   │  qty  │
│ varchar │ int32 │
├─────────┼───────┤
│ pen     │     3 │
└─────────┴───────┘
```

### String slicing

`s[i]` is the character at position `i` (counting from 1), and `s[i:j]` the characters from `i` to `j`. Either
end can be left out, and a negative position counts from the end. Lists are sliced the same way. See
[Text functions](../functions/text.md) and [List functions](../functions/list.md).

```sql
SELECT 'pintail'[1:3] AS a, 'pintail'[2] AS b, 'pintail'[-4:] AS c,
       [10, 20, 30][2:] AS d;
```

```text
┌─────────┬─────────┬─────────┬──────────┐
│    a    │    b    │    c    │    d     │
│ varchar │ varchar │ varchar │ int32[]  │
├─────────┼─────────┼─────────┼──────────┤
│ pin     │ i       │ tail    │ [20, 30] │
└─────────┴─────────┴─────────┴──────────┘
```

### Function chaining

`x.f(args)` is the same as `f(x, args)`, so calls can be chained left to right:

```sql
SELECT 'Pintail'.upper().reverse() AS a,
       [3, 1, 2].list_sort().list_transform(lambda x: x * 10) AS b;
```

```text
┌─────────┬──────────────┐
│    a    │      b       │
│ varchar │   int32[]    │
├─────────┼──────────────┤
│ LIATNIP │ [10, 20, 30] │
└─────────┴──────────────┘
```

### List comprehensions and lambdas

Lists can be built with a Python-style comprehension, and list functions take lambdas written
`lambda x: ...`. See [Expressions](expressions.md#lambda-functions) and [List functions](../functions/list.md).

```sql
SELECT [x * x FOR x IN [1, 2, 3, 4] IF x % 2 = 0] AS squares;
```

```text
┌─────────┐
│ squares │
│ int32[] │
├─────────┤
│ [4, 16] │
└─────────┘
```

### Nested literals

Lists, structs and maps have their own literal syntax, and their elements are read with `[...]` or `.`. See
[Nested types](types/nested.md).

```sql
SELECT [1, 2, 3] AS l, {'item': 'pen', 'qty': 3} AS s, MAP {'a': 1} AS m,
       {'item': 'pen'}.item AS field;
```

```text
┌───────────┬───────────────────────────────────┬───────────────────────┬─────────┐
│     l     │                 s                 │           m           │  field  │
│  int32[]  │ struct(item varchar, qty integer) │ map(varchar, integer) │ varchar │
├───────────┼───────────────────────────────────┼───────────────────────┼─────────┤
│ [1, 2, 3] │ {'item': pen, 'qty': 3}           │ {a=1}                 │ pen     │
└───────────┴───────────────────────────────────┴───────────────────────┴─────────┘
```

### Integer division and powers

`//` divides and drops the fraction, while `/` always gives the exact quotient. `**` and `^` raise to a power.
See [Expressions](expressions.md#arithmetic-operators).

```sql
SELECT 7 / 2 AS a, 7 // 2 AS b, 2 ** 10 AS c, 2 ^ 3 AS d;
```

```text
┌────────┬───────┬────────┬────────┐
│   a    │   b   │   c    │   d    │
│ double │ int32 │ double │ double │
├────────┼───────┼────────┼────────┤
│    3.5 │     3 │ 1024.0 │    8.0 │
└────────┴───────┴────────┴────────┘
```

### Other shortcuts

| Shortcut | Example | See |
|---|---|---|
| `DISTINCT ON` | `SELECT DISTINCT ON (region) * FROM sales ORDER BY region, qty DESC` | [SELECT](select.md) |
| `QUALIFY` filters on window functions | `... QUALIFY row_number() OVER (PARTITION BY region ORDER BY qty) = 1` | [Window functions](window.md) |
| `LIMIT` as a percentage | `SELECT * FROM sales LIMIT 50%` | [SELECT](select.md) |
| `UNION BY NAME` matches columns by name | `SELECT 1 AS a UNION ALL BY NAME SELECT 2 AS a` | [SELECT](select.md) |
| `FILTER` on aggregates | `count(*) FILTER (WHERE qty > 4)` | [SELECT](select.md) |
| `x IN [list]` | `2 IN [1, 2, 3]` | [Expressions](expressions.md#in-and-not-in) |
| `SELECT` without `FROM` | `SELECT 1 + 1` | [SELECT](select.md) |
| `PIVOT` and `UNPIVOT` | `PIVOT sales ON region USING sum(qty)` | [PIVOT and UNPIVOT](pivot.md) |

## Querying files

A file name in quotes can be used where a table name goes. PintailDB picks the reader from the file's
extension (`.csv`, `.parquet`, `.json` and others):

```sql
COPY sales TO 'sales.csv';
SELECT region, item FROM 'sales.csv' LIMIT 2;
```

```text
┌─────────┬─────────┐
│ region  │  item   │
│ varchar │ varchar │
├─────────┼─────────┤
│ north   │ pen     │
│ south   │ pen     │
└─────────┴─────────┘
```

The reader functions, such as `read_csv` and `read_parquet`, take options for when the defaults do not fit.
The pages on [CSV](../data/csv.md), [JSON](../data/json.md), [Parquet](../data/parquet.md) and
[Excel and Avro](../data/excel-avro.md) describe them.

## The SQL reference

| Page | What it covers |
|---|---|
| [Data types](types/index.html) | The types a column or value can have |
| [Numbers](types/numeric.md) | Integers, decimals and floating-point numbers |
| [Text and binary](types/text.md) | `VARCHAR`, `BLOB` and bit strings |
| [Dates and times](types/datetime.md) | `DATE`, `TIME`, `TIMESTAMP`, `INTERVAL` and time zones |
| [Nested types](types/nested.md) | Lists, arrays, structs, maps and unions |
| [Other types](types/other.md) | Booleans, enums, UUIDs and the remaining types |
| [Casting](types/casting.md) | Converting between types, explicitly and implicitly |
| [Expressions and NULL](expressions.md) | Operators, `CASE`, subqueries, lambdas, and how NULL behaves |
| [SELECT](select.md) | Queries: `FROM`, `WHERE`, `GROUP BY`, `ORDER BY`, `LIMIT`, set operations, CTEs |
| [Joins](joins.md) | Inner, outer, cross, semi, anti, `ASOF` and `LATERAL` joins |
| [Window functions](window.md) | `OVER`, partitions, frames and `QUALIFY` |
| [Patterns across rows](match-recognize.md) | `MATCH_RECOGNIZE`, for runs of rows that follow a pattern |
| [PIVOT and UNPIVOT](pivot.md) | Turning rows into columns and back |
| [INSERT, UPDATE, DELETE and MERGE](dml.md) | Changing the data in tables |
| [CREATE, ALTER and DROP](ddl.md) | Tables, views, indexes, sequences, macros and schemas |
| [Triggers](triggers.md) | Statements that run on their own when rows change |
| [Databases and transactions](databases.md) | `ATTACH`, `USE`, and transactions |
| [Other statements](other.md) | `PREPARE`, `SET`, `DESCRIBE`, `EXPLAIN` and the rest |
