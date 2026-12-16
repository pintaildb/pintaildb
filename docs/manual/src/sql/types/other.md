# Other types

This page covers the types that are not numbers, text, dates or nested values: `BOOLEAN`, `UUID`, `ENUM`,
`JSON`, `VARIANT`, `GEOMETRY` and the type of `NULL`, and how to give a type a name of your own with
`CREATE TYPE`.

## BOOLEAN

`BOOLEAN` (aliases `BOOL`, `LOGICAL`) is `true` or `false`, or NULL for unknown. `false` sorts before `true`.

`AND`, `OR` and `NOT` follow three-valued logic: a NULL operand gives NULL unless the other operand decides
the result on its own.

```sql
SELECT true AND NULL AS a, false AND NULL AS b, true OR NULL AS c,
       NOT NULL::BOOLEAN AS d;
```

```text
┌─────────┬─────────┬─────────┬─────────┐
│    a    │    b    │    c    │    d    │
│ boolean │ boolean │ boolean │ boolean │
├─────────┼─────────┼─────────┼─────────┤
│ NULL    │ false   │ true    │ NULL    │
└─────────┴─────────┴─────────┴─────────┘
```

Strings cast to `BOOLEAN` are read without regard to case: `true`, `t`, `yes`, `y` and `1` are true; `false`,
`f`, `no`, `n` and `0` are false. A number casts to `true` unless it is 0.

```sql
SELECT 'yes'::BOOLEAN AS a, 'F'::BOOLEAN AS b, 2::BOOLEAN AS c,
       true::INTEGER AS d;
```

```text
┌─────────┬─────────┬─────────┬───────┐
│    a    │    b    │    c    │   d   │
│ boolean │ boolean │ boolean │ int32 │
├─────────┼─────────┼─────────┼───────┤
│ true    │ false   │ true    │     1 │
└─────────┴─────────┴─────────┴───────┘
```

## UUID

`UUID` (alias `GUID`) holds a 128-bit universally unique identifier. It is read from the usual form with
hyphens, from 32 hex digits without them, or with braces around, and always shown in lower case with hyphens.
`gen_random_uuid()` (or `uuid()`) makes a random one.

```sql
SELECT 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'::UUID AS a,
       'a0eebc999c0b4ef8bb6d6bb9bd380a11'::UUID AS b,
       typeof(gen_random_uuid()) AS c;
```

```text
┌──────────────────────────────────────┬──────────────────────────────────────┬─────────┐
│                  a                   │                  b                   │    c    │
│                 uuid                 │                 uuid                 │ varchar │
├──────────────────────────────────────┼──────────────────────────────────────┼─────────┤
│ a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11 │ a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11 │ UUID    │
└──────────────────────────────────────┴──────────────────────────────────────┴─────────┘
```

A `UUID` takes 16 bytes, less than half the space of the same value as text, and compares faster.

## ENUM

An `ENUM` type holds one value out of a fixed list of strings. Create it with `CREATE TYPE ... AS ENUM`:

```sql
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE TABLE diary (day INTEGER, feeling mood);
INSERT INTO diary VALUES (1, 'happy'), (2, 'sad'), (3, 'ok'), (4, NULL);
SELECT * FROM diary ORDER BY feeling;
```

```text
┌───────┬────────────────────────────┐
│  day  │          feeling           │
│ int32 │ enum('sad', 'ok', 'happy') │
├───────┼────────────────────────────┤
│     2 │ sad                        │
│     3 │ ok                         │
│     1 │ happy                      │
│     4 │ NULL                       │
└───────┴────────────────────────────┘
```

Enum values sort in the order the type declares them, not alphabetically, as the result above shows. `min`
and `max` follow the same order. A string that is not in the list is an error:

```sql
INSERT INTO diary VALUES (5, 'angry');
```

```text
Conversion Error: Could not convert string 'angry' to ENUM('sad', 'ok', 'happy')
```

A comparison between an enum column and a plain string compares them as strings. To compare in the
declared order, cast the string to the enum type:

```sql
SELECT day, feeling FROM diary WHERE feeling > 'sad'::mood ORDER BY day;
```

```text
┌───────┬────────────────────────────┐
│  day  │          feeling           │
│ int32 │ enum('sad', 'ok', 'happy') │
├───────┼────────────────────────────┤
│     1 │ happy                      │
│     3 │ ok                         │
└───────┴────────────────────────────┘
```

An enum type can also be written inline, as `ENUM('a', 'b')`. `enum_range`, `enum_first`, `enum_last` and
`enum_code` are in the [enum function reference](../../functions/enum.md).

```sql
SELECT enum_range(NULL::mood) AS all_values, enum_code('ok'::mood) AS code;
```

```text
┌──────────────────┬───────┐
│    all_values    │ code  │
│    varchar[]     │ uint8 │
├──────────────────┼───────┤
│ [sad, ok, happy] │     1 │
└──────────────────┴───────┘
```

## JSON

`JSON` holds a JSON document, kept as text. A string cast to `JSON` is checked, but kept as it was written
(spaces included). Other values cast to `JSON` are converted to their JSON form.

```sql
SELECT '{"a": [1, 2], "b": "x"}'::JSON AS j,
       {'a': 1, 'b': [1, 2]}::JSON AS from_struct;
```

```text
┌─────────────────────────┬───────────────────┐
│            j            │    from_struct    │
│          json           │       json        │
├─────────────────────────┼───────────────────┤
│ {"a": [1, 2], "b": "x"} │ {"a":1,"b":[1,2]} │
└─────────────────────────┴───────────────────┘
```

```sql
SELECT '{bad'::JSON;
```

```text
Conversion Error: Malformed JSON at byte 1 of input: unexpected character, expected a string for object key.  Input: "{bad"

LINE 1: SELECT '{bad'::JSON;
                     ^^^^^^
```

`->` extracts a part as `JSON` and `->>` as `VARCHAR`. A JSON value casts to a nested type with the same
shape:

```sql
SELECT j -> 'a' AS a, j ->> 'b' AS b, (j -> 'a')::INTEGER[] AS list
FROM (SELECT '{"a": [1, 2], "b": "x"}'::JSON AS j);
```

```text
┌───────┬─────────┬─────────┐
│   a   │    b    │  list   │
│ json  │ varchar │ int32[] │
├───────┼─────────┼─────────┤
│ [1,2] │ x       │ [1, 2]  │
└───────┴─────────┴─────────┘
```

The JSON functions and the full path syntax are in the [JSON function reference](../../functions/json.md).

## VARIANT

`VARIANT` holds a value of any type and remembers which type it is. A column of type `VARIANT` can hold an
integer in one row, a string in the next and a list in a third. `variant_typeof` gives the type of the value
inside:

```sql
CREATE TABLE anything (v VARIANT);
INSERT INTO anything VALUES (1), ('x'), ([1, 2]), (NULL);
SELECT v, variant_typeof(v) AS type FROM anything;
```

```text
┌─────────┬──────────────┐
│    v    │     type     │
│ variant │   varchar    │
├─────────┼──────────────┤
│ 1       │ INT32        │
│ x       │ VARCHAR      │
│ [1, 2]  │ ARRAY(2)     │
│ NULL    │ VARIANT_NULL │
└─────────┴──────────────┘
```

Cast a variant to a type to use its value:

```sql
SELECT 42::VARIANT::INTEGER + 1 AS n;
```

```text
┌───────┐
│   n   │
│ int32 │
├───────┤
│    43 │
└───────┘
```

See the [variant function reference](../../functions/variant.md).

## GEOMETRY

`GEOMETRY` holds a geometric shape: a point, a line string, a polygon or a collection of them. A string in the
Well-Known Text format casts to it, and it is shown in that format:

```sql
SELECT 'POINT(1 2)'::GEOMETRY AS p, 'LINESTRING(0 0, 1 1)'::GEOMETRY AS l;
```

```text
┌─────────────┬───────────────────────┐
│      p      │           l           │
│  geometry   │       geometry        │
├─────────────┼───────────────────────┤
│ POINT (1 2) │ LINESTRING (0 0, 1 1) │
└─────────────┴───────────────────────┘
```

A cast to `BLOB` gives the Well-Known Binary form. The functions are in the
[geometry function reference](../../functions/geometry.md).

## The NULL type

A bare `NULL` has the type `"NULL"`, which converts to any other type. In an expression it takes the type the
expression needs, and a column created from a bare `NULL` is an `INTEGER`.

```sql
SELECT typeof(NULL) AS a, typeof(NULL + 1) AS b, NULL::DATE AS c;
```

```text
┌─────────┬─────────┬──────┐
│    a    │    b    │  c   │
│ varchar │ varchar │ date │
├─────────┼─────────┼──────┤
│ "NULL"  │ INTEGER │ NULL │
└─────────┴─────────┴──────┘
```

## User-defined types

`CREATE TYPE name AS type` gives a name to any type. The name can then be used wherever a type is expected.

```sql
CREATE TYPE money AS DECIMAL(12, 2);
CREATE TYPE point2d AS STRUCT(x DOUBLE, y DOUBLE);
SELECT 3.14159::money AS m, {'x': 1, 'y': 2}::point2d AS p;
```

```text
┌───────────────┬────────────────────────────┐
│       m       │             p              │
│ decimal(12,2) │ struct(x double, y double) │
├───────────────┼────────────────────────────┤
│          3.14 │ {'x': 1.0, 'y': 2.0}       │
└───────────────┴────────────────────────────┘
```

`DROP TYPE name` removes the type. `pintaildb_types()` lists the types you created, with `internal` set to
`false`:

```sql
SELECT type_name, logical_type
FROM pintaildb_types()
WHERE NOT internal
ORDER BY type_name;
```

```text
┌───────────┬──────────────┐
│ type_name │ logical_type │
│  varchar  │   varchar    │
├───────────┼──────────────┤
│ money     │ DECIMAL      │
│ mood      │ ENUM         │
│ point2d   │ STRUCT       │
└───────────┴──────────────┘
```
