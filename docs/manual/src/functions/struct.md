# Struct functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on STRUCT values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`remap_struct`](#remap_struct) | Converts `input` to the `STRUCT` type of `target_type`. |
| [`row`](#row) | Builds an unnamed `STRUCT` (a tuple) with one field per argument. |
| [`struct_concat`](#struct_concat) | Joins the fields of all the given `STRUCT`s into one `STRUCT`, in argument order. |
| [`struct_contains`](#struct_contains) | `true` when one of the fields of the unnamed `STRUCT` `struct` equals `entry`. |
| [`struct_extract`](#struct_extract) | Returns the field called `entry` from `struct`. |
| [`struct_extract_at`](#struct_extract_at) | Returns the field of `struct` at the 1-based position `index`. |
| [`struct_insert`](#struct_insert) | Returns `struct` with new fields appended, given as `name := value` arguments. |
| [`struct_keys`](#struct_keys) | The field names of `struct`, as a list of `VARCHAR`. |
| [`struct_pack`](#struct_pack) | Builds a `STRUCT` from `name := value` arguments; each name becomes a field holding its value. |
| [`struct_position`](#struct_position) | The 1-based position of the first field of the unnamed `STRUCT` `struct` that equals `entry`, or `NULL` if none does. |
| [`struct_update`](#struct_update) | Returns `struct` with fields set from `name := value` arguments: existing fields get the new value, and names not yet present are added at the end. |
| [`struct_values`](#struct_values) | The field values of `struct`, as an unnamed `STRUCT` (a tuple) with the names dropped. |

## remap_struct

```text
remap_struct(input ANY, target_type ANY, mapping ANY, defaults ANY) → ANY
```

Converts `input` to the `STRUCT` type of `target_type`. `mapping` says which source field fills each target field (fields can be renamed, reordered and cast), and `defaults` gives values for target fields that have no source; every target field must be covered by one or the other.

```sql
SELECT remap_struct(
    {'x': 1, 'y': 2}, NULL::STRUCT(b INTEGER, a BIGINT, c VARCHAR),
    {'a': 'x', 'b': 'y'}, {'c': 'none'}
);
```

```text
{'b': 2, 'a': 1, 'c': none}
```

## row

```text
row() → TUPLE
```

Builds an unnamed `STRUCT` (a tuple) with one field per argument.

```sql
SELECT row('a', 2, true);
```

```text
(a, 2, true)
```

## struct_concat

```text
struct_concat() → STRUCT
```

Joins the fields of all the given `STRUCT`s into one `STRUCT`, in argument order. A field name that appears twice is an error.

```sql
SELECT struct_concat({'a': 1}, {'b': 'two'}, {'c': 3.5});
```

```text
{'a': 1, 'b': two, 'c': 3.5}
```

## struct_contains

```text
struct_contains(struct TUPLE, entry ANY) → BOOLEAN
```

`true` when one of the fields of the unnamed `STRUCT` `struct` equals `entry`. Named structs are rejected.

Also: `struct_has`.

```sql
SELECT struct_contains(row(1, 2, 3), 2);
```

```text
true
```

## struct_extract

```text
struct_extract(struct STRUCT, entry VARCHAR) → ANY
struct_extract(tuple TUPLE, index BIGINT) → ANY
```

Returns the field called `entry` from `struct`. Field names are matched without regard to case; an unknown name is a binder error.

```sql
SELECT struct_extract({'name': 'ann', 'age': 31}, 'age');
```

```text
31
```

## struct_extract_at

```text
struct_extract_at(struct STRUCT, index BIGINT) → ANY
```

Returns the field of `struct` at the 1-based position `index`. A position out of range is a binder error.

```sql
SELECT struct_extract_at({'name': 'ann', 'age': 31}, 2);
```

```text
31
```

## struct_insert

```text
struct_insert(struct ANY) → STRUCT
```

Returns `struct` with new fields appended, given as `name := value` arguments. A name the struct already has is an error.

```sql
SELECT struct_insert({'id': 7}, tag := 'new', score := 9.5);
```

```text
{'id': 7, 'tag': new, 'score': 9.5}
```

## struct_keys

```text
struct_keys(struct ANY) → VARCHAR[]
```

The field names of `struct`, as a list of `VARCHAR`.

```sql
SELECT struct_keys({'id': 7, 'note': 'a'});
```

```text
[id, note]
```

## struct_pack

```text
struct_pack() → STRUCT
```

Builds a `STRUCT` from `name := value` arguments; each name becomes a field holding its value.

```sql
SELECT struct_pack(city := 'Oslo', zip := '0150');
```

```text
{'city': Oslo, 'zip': 0150}
```

## struct_position

```text
struct_position(struct TUPLE, entry ANY) → INTEGER
```

The 1-based position of the first field of the unnamed `STRUCT` `struct` that equals `entry`, or `NULL` if none does.

Also: `struct_indexof`.

```sql
SELECT struct_position(row('x', 'y', 'x'), 'y');
```

```text
2
```

## struct_update

```text
struct_update(struct ANY) → STRUCT
```

Returns `struct` with fields set from `name := value` arguments: existing fields get the new value, and names not yet present are added at the end.

```sql
SELECT struct_update({'id': 7, 'n': 'a'}, n := 'b');
```

```text
{'id': 7, 'n': b}
```

## struct_values

```text
struct_values(struct STRUCT) → TUPLE
```

The field values of `struct`, as an unnamed `STRUCT` (a tuple) with the names dropped.

```sql
SELECT struct_values({'id': 7, 'note': 'a'});
```

```text
(7, a)
```
