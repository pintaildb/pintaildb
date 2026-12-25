# Casting

A cast converts a value from one type to another. This page covers the ways to write a cast, the casts
PintailDB makes on its own (implicit casts), how values convert to and from text, how nested values convert,
and what happens when a cast fails.

## Writing a cast

`CAST(x AS type)` and its short form `x::type` do the same thing. A type name followed by a string literal,
as in `DATE '2024-03-15'`, casts the string to that type.

```sql
SELECT CAST('42' AS INTEGER) AS a, '42'::INTEGER AS b, INTEGER '42' AS c,
       42::VARCHAR AS d;
```

```text
┌───────┬───────┬───────┬─────────┐
│   a   │   b   │   c   │    d    │
│ int32 │ int32 │ int32 │ varchar │
├───────┼───────┼───────┼─────────┤
│    42 │    42 │    42 │ 42      │
└───────┴───────┴───────┴─────────┘
```

`::` binds more tightly than the arithmetic operators: `-1::UINTEGER` is `-(1::UINTEGER)`. Use parentheses
when in doubt: `(a + b)::BIGINT`.

## Failed casts

A value that cannot be converted is an error:

```sql
SELECT CAST('x' AS INTEGER);
```

```text
Conversion Error: Could not convert string 'x' to INT32

LINE 1: SELECT CAST('x' AS INTEGER);
               ^^^^^^^^^^^^^^^^^^^^
```

`TRY_CAST` returns NULL instead. In a nested value, only the parts that fail become NULL:

```sql
SELECT TRY_CAST('x' AS INTEGER) AS a, TRY_CAST(300 AS TINYINT) AS b,
       TRY_CAST('2024-13-01' AS DATE) AS c,
       TRY_CAST('[1, x]' AS INTEGER[]) AS d;
```

```text
┌───────┬──────┬──────┬───────────┐
│   a   │  b   │  c   │     d     │
│ int32 │ int8 │ date │  int32[]  │
├───────┼──────┼──────┼───────────┤
│  NULL │ NULL │ NULL │ [1, NULL] │
└───────┴──────┴──────┴───────────┘
```

`TRY(expression)` does the same for any expression, not just a cast.

Some casts are not possible whatever the value. `CAST` reports them as an error, and `TRY_CAST` gives NULL:

```sql
SELECT 1::INTEGER[];
```

```text
Conversion Error: Unimplemented type for cast (INTEGER -> INTEGER[])

LINE 1: SELECT 1::INTEGER[];
                ^^^^^^^^^^^
```

## Between numbers

A cast between number types checks that the value fits; a value out of range is an error. A cast from a
decimal or floating-point number to an integer rounds to the nearest integer. See [Numbers](numeric.md).

```sql
SELECT 1.9::INTEGER AS a, 7::TINYINT::DOUBLE AS b;
```

```text
┌───────┬────────┐
│   a   │   b    │
│ int32 │ double │
├───────┼────────┤
│     2 │    7.0 │
└───────┴────────┘
```

```sql
SELECT 300::SMALLINT::TINYINT;
```

```text
Conversion Error: Type INT16 with value 300 can't be cast because the value is out of range for the destination type INT8

LINE 1: SELECT 300::SMALLINT::TINYINT;
                            ^^^^^^^^^
```

## From text

Every type can be read from text. The text is in the form the type is shown in:

| Type | Accepted text |
|---|---|
| integers | digits with an optional sign; spaces around are allowed; a decimal point or exponent is rounded |
| `DECIMAL`, `DOUBLE` | digits with an optional point and exponent: `-1.5`, `2.5e3`; `inf`, `nan` for floats |
| `BOOLEAN` | `true`, `t`, `yes`, `y`, `1`; `false`, `f`, `no`, `n`, `0` (any case) |
| `DATE`, `TIME`, `TIMESTAMP` | `2024-03-15`, `13:45:30`, `2024-03-15 13:45:30`; see [Dates and times](datetime.md) |
| `INTERVAL` | `3 days`, `1 year 2 months`, `01:30:00` |
| `BLOB` | ASCII characters and `\xHH` escapes |
| `UUID` | `a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11` |
| lists | `[1, 2, 3]` |
| structs | `{a: 1, b: hello}` or `{'a': 1, 'b': 'hello'}` |
| maps | `{k1=1, k2=2}` |

```sql
SELECT ' 42 '::INTEGER AS a, '2.5e3'::DOUBLE AS b, '3 days'::INTERVAL AS c,
       '[1, 2, 3]'::INTEGER[] AS d;
```

```text
┌───────┬────────┬──────────┬───────────┐
│   a   │   b    │    c     │     d     │
│ int32 │ double │ interval │  int32[]  │
├───────┼────────┼──────────┼───────────┤
│    42 │ 2500.0 │ 3 days   │ [1, 2, 3] │
└───────┴────────┴──────────┴───────────┘
```

```sql
SELECT '{a: 1, b: hello}'::STRUCT(a INTEGER, b VARCHAR) AS s,
       '{k1=1, k2=2}'::MAP(VARCHAR, INTEGER) AS m;
```

```text
┌──────────────────────────────┬───────────────────────┐
│              s               │           m           │
│ struct(a integer, b varchar) │ map(varchar, integer) │
├──────────────────────────────┼───────────────────────┤
│ {'a': 1, 'b': hello}         │ {k1=1, k2=2}          │
└──────────────────────────────┴───────────────────────┘
```

Thousands separators and other formats are not accepted. To read dates and times in other formats, use
`strptime` from the [date function reference](../../functions/date.md).

```sql
SELECT '1,000'::INTEGER;
```

```text
Conversion Error: Could not convert string '1,000' to INT32

LINE 1: SELECT '1,000'::INTEGER;
                      ^^^^^^^^^
```

## To text

Every type casts to `VARCHAR`, giving the text the shell shows for the value. That text casts back to the
same value.

```sql
SELECT 3.50::VARCHAR AS a, 1e20::VARCHAR AS b, DATE '2024-01-02'::VARCHAR AS c,
       [1, 2]::VARCHAR AS d, {'a': 1}::VARCHAR AS e, MAP {'k': 1}::VARCHAR AS f;
```

```text
┌─────────┬─────────┬────────────┬─────────┬──────────┬─────────┐
│    a    │    b    │     c      │    d    │    e     │    f    │
│ varchar │ varchar │  varchar   │ varchar │ varchar  │ varchar │
├─────────┼─────────┼────────────┼─────────┼──────────┼─────────┤
│ 3.50    │ 1e+20   │ 2024-01-02 │ [1, 2]  │ {'a': 1} │ {k=1}   │
└─────────┴─────────┴────────────┴─────────┴──────────┴─────────┘
```

To format numbers or dates another way, use `format`, `printf` or `strftime` from the
[text](../../functions/text.md) and [date](../../functions/date.md) function references.

## Between dates and times

A `DATE` casts to a `TIMESTAMP` at midnight. A `TIMESTAMP` casts to its `DATE` or its `TIME`.

```sql
SELECT DATE '2024-01-02'::TIMESTAMP AS a,
       TIMESTAMP '2024-01-02 10:11:12'::DATE AS b,
       TIMESTAMP '2024-01-02 10:11:12'::TIME AS c;
```

```text
┌─────────────────────┬────────────┬──────────┐
│          a          │     b      │    c     │
│      timestamp      │    date    │   time   │
├─────────────────────┼────────────┼──────────┤
│ 2024-01-02 00:00:00 │ 2024-01-02 │ 10:11:12 │
└─────────────────────┴────────────┴──────────┘
```

Casts between `TIMESTAMP` and `TIMESTAMPTZ` are described under
[time zones](datetime.md#time-zones).

## Nested types

A list or array casts to a list or array of another element type, element by element:

```sql
SELECT [1, 2]::BIGINT[] AS a, [1, 2]::VARCHAR[] AS b,
       ['1', '2']::INTEGER[] AS c, [1, 2]::INTEGER[2] AS d;
```

```text
┌─────────┬───────────┬─────────┬────────────┐
│    a    │     b     │    c    │     d      │
│ int64[] │ varchar[] │ int32[] │ integer[2] │
├─────────┼───────────┼─────────┼────────────┤
│ [1, 2]  │ [1, 2]    │ [1, 2]  │ [1, 2]     │
└─────────┴───────────┴─────────┴────────────┘
```

A struct casts to another struct type by field name: fields are matched by name, whatever their order. A
field of the target type that the value does not have becomes NULL, and a field of the value that the
target type does not have is dropped. At least one name must match.

```sql
SELECT {'a': 1, 'b': 'x'}::STRUCT(b VARCHAR, a BIGINT) AS reordered,
       {'a': 1}::STRUCT(a INTEGER, c INTEGER) AS added,
       {'a': 1, 'b': 2}::STRUCT(a INTEGER) AS dropped;
```

```text
┌─────────────────────────────┬──────────────────────────────┬───────────────────┐
│          reordered          │            added             │      dropped      │
│ struct(b varchar, a bigint) │ struct(a integer, c integer) │ struct(a integer) │
├─────────────────────────────┼──────────────────────────────┼───────────────────┤
│ {'b': x, 'a': 1}            │ {'a': 1, 'c': NULL}          │ {'a': 1}          │
└─────────────────────────────┴──────────────────────────────┴───────────────────┘
```

```sql
SELECT {'a': 1}::STRUCT(x INTEGER);
```

```text
Binder Error: STRUCT to STRUCT cast must have at least one matching member, inputs are (STRUCT(a INTEGER)) and (STRUCT(x INTEGER))

LINE 1: SELECT {'a': 1}::STRUCT(x INTEGER);
                       ^^^^^^^^^^^^^^^^^^^
```

An unnamed struct (made with `row(...)`) casts by position instead. A map casts to a map with other key and
value types, key by key and value by value.

## Implicit casts

PintailDB converts values without a written cast where an operator, a function or a statement needs another
type and the conversion is safe.

### Numbers

When an operator or function gets numbers of different types, the smaller type is converted to the larger
one. Integer types widen to larger integer types, integers to `DECIMAL`, `FLOAT` and `DOUBLE`, and `DECIMAL`
to `FLOAT` and `DOUBLE`:

```sql
SELECT typeof(1::TINYINT + 1000) AS a, typeof(1::INTEGER + 1::BIGINT) AS b,
       typeof(1 + 1.5) AS c, typeof(1.5 + 1.5::DOUBLE) AS d;
```

```text
┌─────────┬─────────┬───────────────┬─────────┐
│    a    │    b    │       c       │    d    │
│ varchar │ varchar │    varchar    │ varchar │
├─────────┼─────────┼───────────────┼─────────┤
│ INTEGER │ BIGINT  │ DECIMAL(12,1) │ DOUBLE  │
└─────────┴─────────┴───────────────┴─────────┘
```

`CASE`, `COALESCE`, `UNION` and list literals convert all their values to one type in the same way:

```sql
SELECT typeof(coalesce(1, 2.5)) AS a, typeof([1::TINYINT, 1000]) AS b;
```

```text
┌───────────────┬───────────┐
│       a       │     b     │
│    varchar    │  varchar  │
├───────────────┼───────────┤
│ DECIMAL(11,1) │ INTEGER[] │
└───────────────┴───────────┘
```

### String literals

A string literal in quotes has no fixed type until it is used: it converts to the type the other side of a
comparison or an assignment needs. So you can compare a date column with `'2024-01-01'`, or insert `'5'` into
an integer column:

```sql
CREATE TABLE events (id INTEGER, day DATE);
INSERT INTO events VALUES ('1', '2024-01-02'), (2, '2024-03-04');
SELECT * FROM events WHERE day > '2024-02-01';
```

```text
┌───────┬────────────┐
│  id   │    day     │
│ int32 │    date    │
├───────┼────────────┤
│     2 │ 2024-03-04 │
└───────┴────────────┘
```

Where a function or an operator has several versions and the literal could convert for more than one of
them, it is an error; cast the literal:

```sql
SELECT year('2024-05-06');
```

```text
Binder Error: Could not choose a best candidate function for the function call "year(STRING_LITERAL)". In order to select one, please add explicit type casts.
Candidates:
    year(DATE) -> BIGINT
    year(TIMESTAMP) -> BIGINT
    year(TIMESTAMP WITH TIME ZONE) -> BIGINT
    year(INTERVAL) -> BIGINT
    year(TIMESTAMP_NS) -> BIGINT
        All match the given arguments equally well
```

```sql
SELECT year(DATE '2024-05-06') AS y;
```

```text
┌───────┐
│   y   │
│ int64 │
├───────┤
│  2024 │
└───────┘
```

### Values of type VARCHAR

A `VARCHAR` value that is not a literal, such as a column, converts only where nothing else fits: in a
comparison with another type, where it is read as that type. In arithmetic and in function arguments it is
not converted; cast it.

```sql
CREATE TABLE raw (v VARCHAR);
INSERT INTO raw VALUES ('10');
SELECT v = 10 AS equal FROM raw;
```

```text
┌─────────┐
│  equal  │
│ boolean │
├─────────┤
│ true    │
└─────────┘
```

```sql
SELECT v + 1 FROM raw;
```

```text
Binder Error: No function matches the given name and argument types '+(VARCHAR, INTEGER_LITERAL)'. You might need to add explicit type casts.

LINE 1: SELECT v + 1 FROM raw;
                 ^^^
```

```sql
SELECT v::INTEGER + 1 AS n FROM raw;
```

```text
┌───────┐
│   n   │
│ int32 │
├───────┤
│    11 │
└───────┘
```

Any value converts to `VARCHAR` for the `||` operator, so `id || ': ' || day` joins an integer, a string and a
date into one string:

```sql
SELECT id || ': ' || day AS line FROM events;
```

```text
┌───────────────┐
│     line      │
│    varchar    │
├───────────────┤
│ 1: 2024-01-02 │
│ 2: 2024-03-04 │
└───────────────┘
```
