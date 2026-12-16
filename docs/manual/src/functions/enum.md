# Enum functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on ENUM types and values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`enum_code`](#enum_code) | Returns the position of `enum` within its enum type, counting from 0. |
| [`enum_first`](#enum_first) | Returns the first value, as `VARCHAR`, of the enum type of `enum`. |
| [`enum_last`](#enum_last) | Returns the last value, as `VARCHAR`, of the enum type of `enum`. |
| [`enum_range`](#enum_range) | Lists every value of the enum type of `enum`, in order, as a `VARCHAR[]`. |
| [`enum_range_boundary`](#enum_range_boundary) | Lists the values of an enum type from `start` to `end`, both included, as a `VARCHAR[]`. |

## enum_code

```text
enum_code(enum ANY) → ANY
```

Returns the position of `enum` within its enum type, counting from 0.

```sql
SELECT enum_code('high'::ENUM('low', 'mid', 'high'));
```

```text
2
```

## enum_first

```text
enum_first(enum ANY) → VARCHAR
```

Returns the first value, as `VARCHAR`, of the enum type of `enum`. Only the type matters, so `enum` may be `NULL`.

```sql
SELECT enum_first(NULL::ENUM('low', 'mid', 'high'));
```

```text
low
```

## enum_last

```text
enum_last(enum ANY) → VARCHAR
```

Returns the last value, as `VARCHAR`, of the enum type of `enum`. Only the type matters, so `enum` may be `NULL`.

```sql
SELECT enum_last(NULL::ENUM('low', 'mid', 'high'));
```

```text
high
```

## enum_range

```text
enum_range(enum ANY) → VARCHAR[]
```

Lists every value of the enum type of `enum`, in order, as a `VARCHAR[]`. Only the type matters, so `enum` may be `NULL`.

```sql
SELECT enum_range(NULL::ENUM('low', 'mid', 'high'));
```

```text
[low, mid, high]
```

## enum_range_boundary

```text
enum_range_boundary(start ANY, end ANY) → VARCHAR[]
```

Lists the values of an enum type from `start` to `end`, both included, as a `VARCHAR[]`. Both must have the same enum type. A `NULL` `start` begins at the first value; a `NULL` `end` stops at the last.

```sql
SELECT enum_range_boundary('mid'::ENUM('low', 'mid', 'high'), NULL);
```

```text
[mid, high]
```
