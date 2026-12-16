# Nested types

Nested types hold several values in one: lists, fixed-size arrays, structs with named fields, maps from keys
to values, and unions. This page shows how to write, read and compare them. The functions on them are in
the [list](../../functions/list.md), [struct](../../functions/struct.md), [map](../../functions/map.md) and
[union](../../functions/union.md) function references.

## LIST

A list holds any number of values of one type. Its type is written as the element type followed by `[]`:
`INTEGER[]`, `VARCHAR[]`, `INTEGER[][]` for a list of lists. A list literal is written in square brackets:

```sql
SELECT [1, 2, 3] AS a, ['x', NULL, 'z'] AS b, [[1, 2], [3]] AS c,
       typeof(c) AS type;
```

```text
┌───────────┬──────────────┬───────────────┬─────────────┐
│     a     │      b       │       c       │    type     │
│  int32[]  │  varchar[]   │   int32[][]   │   varchar   │
├───────────┼──────────────┼───────────────┼─────────────┤
│ [1, 2, 3] │ [x, NULL, z] │ [[1, 2], [3]] │ INTEGER[][] │
└───────────┴──────────────┴───────────────┴─────────────┘
```

`ARRAY[1, 2, 3]` and `list_value(1, 2, 3)` make the same list. The elements are converted to one type that
can hold them all:

```sql
SELECT [1, 2.5] AS l, typeof(l) AS type;
```

```text
┌─────────────────┬─────────────────┐
│        l        │      type       │
│ decimal(11,1)[] │     varchar     │
├─────────────────┼─────────────────┤
│ [1.0, 2.5]      │ DECIMAL(11,1)[] │
└─────────────────┴─────────────────┘
```

### Indexing and slicing

Elements are numbered from 1. A negative index counts from the end: `-1` is the last element. An index past
either end gives NULL.

```sql
CREATE TABLE lists AS SELECT [10, 20, 30, 40] AS l;
SELECT l[1] AS first, l[-1] AS last, l[9] AS missing FROM lists;
```

```text
┌───────┬───────┬─────────┐
│ first │ last  │ missing │
│ int32 │ int32 │  int32  │
├───────┼───────┼─────────┤
│    10 │    40 │    NULL │
└───────┴───────┴─────────┘
```

`l[a:b]` is the slice from element `a` to element `b`, both included. Either bound may be left out, and a
third number is a step:

```sql
SELECT l[2:3] AS a, l[:2] AS b, l[3:] AS c, l[1:4:2] AS d FROM lists;
```

```text
┌──────────┬──────────┬──────────┬──────────┐
│    a     │    b     │    c     │    d     │
│ int32[]  │ int32[]  │ int32[]  │ int32[]  │
├──────────┼──────────┼──────────┼──────────┤
│ [20, 30] │ [10, 20] │ [30, 40] │ [10, 30] │
└──────────┴──────────┴──────────┴──────────┘
```

### Lists in tables

```sql
CREATE TABLE tags (id INTEGER, tags VARCHAR[]);
INSERT INTO tags VALUES (1, ['red', 'large']), (2, []), (3, NULL);
SELECT id, tags, len(tags) AS n FROM tags;
```

```text
┌───────┬──────────────┬───────┐
│  id   │     tags     │   n   │
│ int32 │  varchar[]   │ int64 │
├───────┼──────────────┼───────┤
│     1 │ [red, large] │     2 │
│     2 │ []           │     0 │
│     3 │ NULL         │  NULL │
└───────┴──────────────┴───────┘
```

`unnest` turns a list into rows; `list_aggregate`, `list_transform`, `list_filter` and the other list functions
are in the [list function reference](../../functions/list.md).

```sql
SELECT id, unnest(tags) AS tag FROM tags;
```

```text
┌───────┬─────────┐
│  id   │   tag   │
│ int32 │ varchar │
├───────┼─────────┤
│     1 │ red     │
│     1 │ large   │
└───────┴─────────┘
```

## ARRAY

An array holds a fixed number of values of one type. Its type gives the size: `FLOAT[3]`. Every value of the
column must have exactly that many elements, which suits vectors such as embeddings. Write an array value
as a list and cast it, or use `array_value`:

```sql
SELECT [1, 2, 3]::INTEGER[3] AS a, typeof(a) AS type,
       array_value(1.0, 2.0) AS b;
```

```text
┌────────────┬────────────┬─────────────────┐
│     a      │    type    │        b        │
│ integer[3] │  varchar   │ decimal(2,1)[2] │
├────────────┼────────────┼─────────────────┤
│ [1, 2, 3]  │ INTEGER[3] │ [1.0, 2.0]      │
└────────────┴────────────┴─────────────────┘
```

A list of another length does not convert:

```sql
SELECT [1, 2]::INTEGER[3];
```

```text
Conversion Error: Cannot cast list with length 2 to array with length 3

LINE 1: SELECT [1, 2]::INTEGER[3];
                     ^^^^^^^^^^^^
```

Arrays are indexed like lists. The array functions, such as `array_cosine_similarity` and
`array_inner_product`, are in the [list function reference](../../functions/list.md).

```sql
CREATE TABLE embeddings (id INTEGER, v FLOAT[3]);
INSERT INTO embeddings VALUES (1, [1, 0, 0]), (2, [0.6, 0.8, 0]);
SELECT id, v[2] AS second,
       array_cosine_similarity(v, [1, 0, 0]::FLOAT[3]) AS similarity
FROM embeddings;
```

```text
┌───────┬────────┬────────────┐
│  id   │ second │ similarity │
│ int32 │ float  │   float    │
├───────┼────────┼────────────┤
│     1 │    0.0 │        1.0 │
│     2 │    0.8 │        0.6 │
└───────┴────────┴────────────┘
```

## STRUCT

A struct holds a fixed set of named fields, each with its own type. Its type is written
`STRUCT(name type, ...)` (or `ROW(name type, ...)`). A struct literal is written in braces, with the field names
in single quotes:

```sql
SELECT {'name': 'Ann', 'age': 31} AS person, typeof(person) AS type;
```

```text
┌─────────────────────────────────────┬─────────────────────────────────────┐
│               person                │                type                 │
│ struct("name" varchar, age integer) │               varchar               │
├─────────────────────────────────────┼─────────────────────────────────────┤
│ {'name': Ann, 'age': 31}            │ STRUCT("name" VARCHAR, age INTEGER) │
└─────────────────────────────────────┴─────────────────────────────────────┘
```

`struct_pack(name := value, ...)` makes the same struct.

### Fields

Read a field with a dot or with the field name in brackets. `s.*` expands a struct into one column per field:

```sql
CREATE TABLE people (p STRUCT(name VARCHAR, age INTEGER));
INSERT INTO people VALUES
    ({'name': 'Ann', 'age': 31}), ({'age': 40, 'name': 'Bo'});
SELECT p.name, p['age'] AS age FROM people;
```

```text
┌─────────┬───────┐
│  name   │  age  │
│ varchar │ int32 │
├─────────┼───────┤
│ Ann     │    31 │
│ Bo      │    40 │
└─────────┴───────┘
```

```sql
SELECT p.* FROM people;
```

```text
┌─────────┬───────┐
│  name   │  age  │
│ varchar │ int32 │
├─────────┼───────┤
│ Ann     │    31 │
│ Bo      │    40 │
└─────────┴───────┘
```

When a struct is inserted into a struct column, its fields are matched by name, so their order does not
matter (see Bo above). A field the struct type does not have is an error:

```sql
SELECT {'a': 1}.c;
```

```text
Binder Error: Could not find key c in struct

Candidate Entries: "a"
```

### Unnamed structs

`row(...)`, or values in parentheses, makes a struct with unnamed fields, which `typeof` shows as `TUPLE`.
Read its fields by position:

```sql
SELECT r, typeof(r) AS type, r[1] AS first, r[2] AS second
FROM (SELECT row(1, 'a') AS r);
```

```text
┌─────────────────────────┬─────────────────────────┬───────┬─────────┐
│            r            │          type           │ first │ second  │
│ tuple(integer, varchar) │         varchar         │ int32 │ varchar │
├─────────────────────────┼─────────────────────────┼───────┼─────────┤
│ (1, a)                  │ TUPLE(INTEGER, VARCHAR) │     1 │ a       │
└─────────────────────────┴─────────────────────────┴───────┴─────────┘
```

A cast gives the fields names, in order:

```sql
SELECT row(1, 'a')::STRUCT(id INTEGER, code VARCHAR) AS s;
```

```text
┌──────────────────────────────────┐
│                s                 │
│ struct(id integer, code varchar) │
├──────────────────────────────────┤
│ {'id': 1, 'code': a}             │
└──────────────────────────────────┘
```

## MAP

A map holds keys and values, all keys of one type and all values of one type. Its type is written
`MAP(key_type, value_type)`. Write a map with `MAP {key: value, ...}`, or build one from a list of keys and a
list of values, or from a list of key-value pairs:

```sql
SELECT MAP {'a': 1, 'b': 2} AS m1, MAP(['x', 'y'], [10, 20]) AS m2,
       map_from_entries([('k', 1.5)]) AS m3, typeof(m1) AS type;
```

```text
┌───────────────────────┬───────────────────────┬────────────────────────────┬───────────────────────┐
│          m1           │          m2           │             m3             │         type          │
│ map(varchar, integer) │ map(varchar, integer) │ map(varchar, decimal(2,1)) │        varchar        │
├───────────────────────┼───────────────────────┼────────────────────────────┼───────────────────────┤
│ {a=1, b=2}            │ {x=10, y=20}          │ {k=1.5}                    │ MAP(VARCHAR, INTEGER) │
└───────────────────────┴───────────────────────┴────────────────────────────┴───────────────────────┘
```

`m[key]` looks up a key, and gives NULL for a key that is not in the map:

```sql
SELECT m['a'] AS a, m['z'] AS z FROM (SELECT MAP {'a': 1, 'b': 2} AS m);
```

```text
┌───────┬───────┐
│   a   │   z   │
│ int32 │ int32 │
├───────┼───────┤
│     1 │  NULL │
└───────┴───────┘
```

Keys must be unique and not NULL:

```sql
SELECT MAP {'a': 1, 'a': 2};
```

```text
Invalid Input Error: Map keys must be unique.
```

`map_keys`, `map_values`, `map_entries`, `cardinality` and the other map functions are in the
[map function reference](../../functions/map.md).

## UNION

A union holds one value out of several types, each with a name (its tag). Its type is written
`UNION(tag type, ...)`. A value of one of the member types converts to the union; `union_value(tag := value)`
makes one with a given tag.

```sql
CREATE TABLE results (v UNION(num INTEGER, err VARCHAR));
INSERT INTO results VALUES
    (42), ('timeout'), (union_value(err := 'refused')), (NULL);
SELECT v, union_tag(v) AS tag, v.num AS num, v.err AS err FROM results;
```

```text
┌─────────────────────────────────┬────────────────────┬───────┬─────────┐
│                v                │        tag         │  num  │   err   │
│ union(num integer, err varchar) │ enum('num', 'err') │ int32 │ varchar │
├─────────────────────────────────┼────────────────────┼───────┼─────────┤
│ 42                              │ num                │    42 │ NULL    │
│ timeout                         │ err                │  NULL │ timeout │
│ refused                         │ err                │  NULL │ refused │
│ NULL                            │ NULL               │  NULL │ NULL    │
└─────────────────────────────────┴────────────────────┴───────┴─────────┘
```

`union_tag` gives the tag of the value, and `v.tag` (or `union_extract(v, 'tag')`) the value if it has that
tag, NULL otherwise. See the [union function reference](../../functions/union.md).

## Nesting

The nested types nest in each other to any depth: a list of structs, a map to lists, a struct of arrays.

```sql
SELECT [{'k': 'a', 'v': [1, 2]}, {'k': 'b', 'v': []}] AS l, typeof(l) AS type;
```

```text
┌────────────────────────────────────────────┬──────────────────────────────────┐
│                     l                      │               type               │
│      struct(k varchar, v integer[])[]      │             varchar              │
├────────────────────────────────────────────┼──────────────────────────────────┤
│ [{'k': a, 'v': [1, 2]}, {'k': b, 'v': []}] │ STRUCT(k VARCHAR, v INTEGER[])[] │
└────────────────────────────────────────────┴──────────────────────────────────┘
```

```sql
SELECT m['k'][2] AS x FROM (SELECT MAP {'k': [1, 2]} AS m);
```

```text
┌───────┐
│   x   │
│ int32 │
├───────┤
│     2 │
└───────┘
```

## NULL in nested values

A nested value can be NULL as a whole, or hold NULL elements or fields. An empty list and a struct with only
NULL fields are not NULL:

```sql
SELECT [] IS NULL AS empty_list, {'a': NULL} IS NULL AS null_field,
       NULL::INTEGER[] IS NULL AS null_list, len([NULL, NULL]) AS n;
```

```text
┌────────────┬────────────┬───────────┬───────┐
│ empty_list │ null_field │ null_list │   n   │
│  boolean   │  boolean   │  boolean  │ int64 │
├────────────┼────────────┼───────────┼───────┤
│ false      │ false      │ true      │     2 │
└────────────┴────────────┴───────────┴───────┘
```

## Comparing nested values

Lists, arrays and structs compare element by element (field by field, for structs) from the first, the way
words sort in a dictionary: the first difference decides, and a list that is a prefix of another is smaller.
In these comparisons NULL elements are equal to each other and greater than any other value, so nested
values can be sorted and grouped.

```sql
SELECT [1, 2] < [1, 3] AS a, [1, 2] < [1, 2, 0] AS b,
       [1, NULL] = [1, NULL] AS c, {'a': 1, 'b': 2} < {'a': 1, 'b': 3} AS d;
```

```text
┌─────────┬─────────┬─────────┬─────────┐
│    a    │    b    │    c    │    d    │
│ boolean │ boolean │ boolean │ boolean │
├─────────┼─────────┼─────────┼─────────┤
│ true    │ true    │ true    │ true    │
└─────────┴─────────┴─────────┴─────────┘
```
