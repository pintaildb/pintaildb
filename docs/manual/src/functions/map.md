# Map functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on MAP values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`cardinality`](#cardinality) | The number of key/value pairs in `map`. |
| [`map`](#map) | Builds a `MAP` by pairing the `keys` list with the `values` list position by position. |
| [`map_concat`](#map_concat) | Merges the maps into one. |
| [`map_contains`](#map_contains) | True when `map` has an entry for `key`, false when it does not. |
| [`map_contains_entry`](#map_contains_entry) | Returns `true` if `map` contains an entry with the key `key` and the value `value`. |
| [`map_contains_value`](#map_contains_value) | Returns `true` if `map` contains `value` as one of its values. |
| [`map_entries`](#map_entries) | Turns `map` into a list of structs, one per entry, each with a `key` and a `value` field. |
| [`map_extract`](#map_extract) | Looks up `key` in `map` and returns a list holding its value, or an empty list when the key is absent. |
| [`map_extract_value`](#map_extract_value) | Looks up `key` in `map` and returns its value directly, or `NULL` when the key is absent. |
| [`map_from_entries`](#map_from_entries) | Builds a `MAP` from a list of two-field structs, taking the first field as the key and the second as the value. |
| [`map_keys`](#map_keys) | Returns a list of the keys of `map`, in entry order. |
| [`map_values`](#map_values) | Returns a list of the values of `map`, in entry order. |
| [`switch`](#switch) | A compact `CASE`: compares `key` with each key of the constant `map` and returns the matching value, or `value` (`NULL` if omitted) when nothing matches. |

## cardinality

```text
cardinality(map ANY) → UBIGINT
```

The number of key/value pairs in `map`.

```sql
SELECT cardinality(MAP {'x': 1, 'y': 2, 'z': 3});
```

```text
3
```

## map

```text
map() → MAP("NULL", "NULL")
map(keys K[], values V[]) → MAP(K, V)
```

Builds a `MAP` by pairing the `keys` list with the `values` list position by position. The lists must be the same length, and keys must be unique and not `NULL`. With no arguments it returns an empty map.

```sql
SELECT map(['red', 'blue'], [10, 20]);
```

```text
{red=10, blue=20}
```

## map_concat

```text
map_concat() → LIST
```

Merges the maps into one. When a key appears in more than one map, the value from the right-most map wins; `NULL` arguments are skipped.

```sql
SELECT map_concat(MAP {'a': 1, 'b': 2}, MAP {'b': 20, 'c': 30});
```

```text
{a=1, b=20, c=30}
```

## map_contains

```text
map_contains(map MAP(K, V), key K) → BOOLEAN
```

True when `map` has an entry for `key`, false when it does not.

```sql
SELECT map_contains(MAP {'apple': 3, 'pear': 5}, 'pear');
```

```text
true
```

## map_contains_entry

```text
map_contains_entry(map, key, value)
```

Returns `true` if `map` contains an entry with the key `key` and the value `value`.

```sql
SELECT map_contains_entry(MAP {'a': 1, 'b': 2}, 'b', 2);
```

```text,no-check
true
```

```sql
SELECT map_contains_entry(MAP {'a': 1, 'b': 2}, 'b', 1);
```

```text,no-check
false
```

## map_contains_value

```text
map_contains_value(map, value)
```

Returns `true` if `map` contains `value` as one of its values.

```sql
SELECT map_contains_value(MAP {'a': 1, 'b': 2}, 2);
```

```text,no-check
true
```

## map_entries

```text
map_entries(map MAP(K, V)) → STRUCT("key" K, "value" V)[]
```

Turns `map` into a list of structs, one per entry, each with a `key` and a `value` field.

```sql
SELECT map_entries(MAP {'a': 1, 'b': 2});
```

```text
[{'key': a, 'value': 1}, {'key': b, 'value': 2}]
```

## map_extract

```text
map_extract(map MAP(K, V), key K) → V[]
```

Looks up `key` in `map` and returns a list holding its value, or an empty list when the key is absent. `key` is cast to the map's key type; if that cast fails, so does the call.

Also: `element_at`.

```sql
SELECT map_extract(MAP {'mon': 1, 'tue': 2}, 'tue');
```

```text
[2]
```

## map_extract_value

```text
map_extract_value(map MAP(K, V), key K) → V
```

Looks up `key` in `map` and returns its value directly, or `NULL` when the key is absent. `key` is cast to the map's key type; if that cast fails, so does the call.

```sql
SELECT map_extract_value(MAP {10: 'ten', 20: 'twenty'}, 20);
```

```text
twenty
```

## map_from_entries

```text
map_from_entries(map TUPLE(K, V)[]) → MAP(K, V)
```

Builds a `MAP` from a list of two-field structs, taking the first field as the key and the second as the value. Duplicate or `NULL` keys are an error.

```sql
SELECT map_from_entries([{k: 'x', v: 1.5}, {k: 'y', v: 2.5}]);
```

```text
{x=1.5, y=2.5}
```

## map_keys

```text
map_keys(map MAP(K, V)) → K[]
```

Returns a list of the keys of `map`, in entry order.

```sql
SELECT map_keys(MAP {'x': 1, 'y': 2});
```

```text
[x, y]
```

## map_values

```text
map_values(map MAP(K, V)) → V[]
```

Returns a list of the values of `map`, in entry order.

```sql
SELECT map_values(MAP {'x': 1, 'y': 2});
```

```text
[1, 2]
```

## switch

```text
switch(key K, map MAP(K, V)) → V
switch(key K, map MAP(K, V), value V) → V
switch(map MAP(K, V), value V) → V
switch(map MAP(K, V)) → V
```

A compact `CASE`: compares `key` with each key of the constant `map` and returns the matching value, or `value` (`NULL` if omitted) when nothing matches. Without `key`, the map's keys are conditions and the first true one picks the result.

```sql
SELECT x, switch(x, MAP {1: 'low', 2: 'mid'}, 'high')
FROM range(1, 4) t(x)
ORDER BY x;
```

```text
1|low
2|mid
3|high
```
