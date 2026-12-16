# Union functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on UNION values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`union_extract`](#union_extract) | Returns the value of `union` under the member `tag`, or `NULL` when the union currently holds a different member. |
| [`union_tag`](#union_tag) | Returns the name of the member that `union` currently holds, as an `ENUM` of the union's member names. |
| [`union_value`](#union_value) | Wraps one value in a `UNION` with a single member. |

## union_extract

```text
union_extract(union UNION, tag VARCHAR) → ANY
```

Returns the value of `union` under the member `tag`, or `NULL` when the union currently holds a different member.

```sql
SELECT union_extract(union_value(n := 42), 'n');
```

```text
42
```

```sql
SELECT union_extract(
    union_value(txt := 'abc')::UNION(num INT, txt VARCHAR), 'num'
);
```

```text
NULL
```

## union_tag

```text
union_tag(union UNION) → ANY
```

Returns the name of the member that `union` currently holds, as an `ENUM` of the union's member names.

```sql
SELECT union_tag(union_value(price := 9.5));
```

```text
price
```

## union_value

```text
union_value() → UNION
```

Wraps one value in a `UNION` with a single member. Pass it as a named argument: the name becomes the member's tag.

```sql
SELECT union_value(city := 'Lisbon');
```

```text
Lisbon
```
