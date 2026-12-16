# Variant functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions on VARIANT values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`variant_array_length`](#variant_array_length) | Like the single-path form, but for a list of keys: returns one array length per entry of `path`, with `0` for values that are not arrays. |
| [`variant_bytes_to_variant`](#variant_bytes_to_variant) | Decodes `blob`, a value in the binary Parquet Variant encoding (metadata followed by value), into a `VARIANT`. |
| [`variant_comparator`](#variant_comparator) | Encodes `input_variant` as a `BLOB` whose byte order matches the logical sort order of `VARIANT` values. |
| [`variant_contains`](#variant_contains) | True when `variant_needle` occurs somewhere inside `variant_haystack`. |
| [`variant_exists`](#variant_exists) | Checks a list of keys at once: returns a list of booleans, one per entry of `path`, saying whether `input_variant` has that key. |
| [`variant_extract`](#variant_extract) | Takes the element at position `index` (counting from 1) of an array `input_variant`, as a `VARIANT`; `NULL` if the position is past the end or the value is not an array. |
| [`variant_extract_string`](#variant_extract_string) | Like the single-path form, but takes a list of keys and returns a list of strings, one for each entry of `path`. |
| [`variant_group_array`](#variant_group_array) | Collects the values of `x` into a list and returns it as a `VARIANT`. |
| [`variant_keys`](#variant_keys) | The keys of `input_variant` if it is an object, as a sorted list; an empty list for any other value. |
| [`variant_normalize`](#variant_normalize) | Rewrites `input_variant` into its canonical form, for example with object keys in sorted order, so that equal values are stored the same way. |
| [`variant_to_parquet_variant`](#variant_to_parquet_variant) | Encodes `variant` in the binary Parquet Variant encoding, as a struct of `metadata` and `value` blobs. |
| [`variant_type`](#variant_type) | Like the single-path form, but takes a list of keys and returns a list with the kind of value under each. |
| [`variant_typeof`](#variant_typeof) | A detailed description of how `input_variant` is stored: the physical type for scalars (such as `INT32`), and the element count or key names for arrays and objects. |

## variant_array_length

```text
variant_array_length(input_variant VARIANT, path VARCHAR[]) → UBIGINT[]
variant_array_length(input_variant VARIANT, path VARCHAR) → UBIGINT
variant_array_length(input_variant VARIANT) → UBIGINT
```

- `variant_array_length(input_variant VARIANT, path VARCHAR[]) → UBIGINT[]`: Like the single-path form, but for a list of keys: returns one array length per entry of `path`, with `0` for values that are not arrays.
- `variant_array_length(input_variant VARIANT, path VARCHAR) → UBIGINT`: The length of the array found under key `path` of `input_variant`; `0` if that value is not an array, `NULL` if the key is missing. `path` must be a constant.
- `variant_array_length(input_variant VARIANT) → UBIGINT`: The number of elements when `input_variant` is an array, and `0` for any other kind of value.

```sql
SELECT variant_array_length(
    {'ids': [4, 5, 6], 'name': 'box'}::VARIANT, ['ids', 'name']
);
```

```text
[3, 0]
```

```sql
SELECT variant_array_length({'tags': ['red', 'blue']}::VARIANT, 'tags');
```

```text
2
```

```sql
SELECT variant_array_length([10, 20, 30]::VARIANT);
```

```text
3
```

## variant_bytes_to_variant

```text
variant_bytes_to_variant(blob BLOB) → VARIANT
```

Decodes `blob`, a value in the binary Parquet Variant encoding (metadata followed by value), into a `VARIANT`.

```sql
SELECT variant_bytes_to_variant('\x01\x00\x00\x14\x2A\x00\x00\x00'::BLOB);
```

```text
42
```

```sql
SELECT variant_bytes_to_variant(
    '\x01\x01\x00\x01a\x02\x01\x00\x00\x05\x14\x01\x00\x00\x00'::BLOB
);
```

```text
{'a': 1}
```

## variant_comparator

```text
variant_comparator(input_variant VARIANT) → BLOB
```

Encodes `input_variant` as a `BLOB` whose byte order matches the logical sort order of `VARIANT` values. Used internally to compare and sort variants.

```sql
SELECT variant_comparator('b'::VARIANT) > variant_comparator('a'::VARIANT);
```

```text
true
```

## variant_contains

```text
variant_contains(variant_haystack VARIANT, variant_needle VARIANT) → BOOLEAN
```

True when `variant_needle` occurs somewhere inside `variant_haystack`. The search goes down into nested arrays and objects; an object needle matches an object that has the same keys and values, and an array needle matches when all its elements are found.

```sql
SELECT variant_contains(
    {'item': {'sku': 'A1', 'qty': 2}}::VARIANT, {'sku': 'A1'}::VARIANT
);
```

```text
true
```

## variant_exists

```text
variant_exists(input_variant VARIANT, path VARCHAR[]) → BOOLEAN[]
variant_exists(input_variant VARIANT, path VARCHAR) → BOOLEAN
```

- `variant_exists(input_variant VARIANT, path VARCHAR[]) → BOOLEAN[]`: Checks a list of keys at once: returns a list of booleans, one per entry of `path`, saying whether `input_variant` has that key.
- `variant_exists(input_variant VARIANT, path VARCHAR) → BOOLEAN`: True when `input_variant` is an object that has the key `path`. `path` must be a constant.

```sql
SELECT variant_exists({'x': 1, 'y': 2}::VARIANT, ['y', 'z']);
```

```text
[true, false]
```

```sql
SELECT variant_exists({'city': 'Oslo', 'zip': '0150'}::VARIANT, 'zip');
```

```text
true
```

## variant_extract

```text
variant_extract(input_variant VARIANT, index UINTEGER) → VARIANT
variant_extract(input_variant VARIANT, field VARCHAR) → VARIANT
```

- `variant_extract(input_variant VARIANT, index UINTEGER) → VARIANT`: Takes the element at position `index` (counting from 1) of an array `input_variant`, as a `VARIANT`; `NULL` if the position is past the end or the value is not an array. Index `0` is an error.
- `variant_extract(input_variant VARIANT, field VARCHAR) → VARIANT`: Takes the value stored under key `field` of an object `input_variant`, as a `VARIANT`; `NULL` if the key is missing or the value is not an object.

```sql
SELECT variant_extract(['red', 'green', 'blue']::VARIANT, 2);
```

```text
green
```

```sql
SELECT variant_extract(
    {'name': 'Ada', 'langs': ['en', 'fr']}::VARIANT, 'langs'
);
```

```text
[en, fr]
```

## variant_extract_string

```text
variant_extract_string(input_variant VARIANT, path VARCHAR[]) → VARCHAR[]
variant_extract_string(input_variant VARIANT, path VARCHAR) → VARCHAR
```

- `variant_extract_string(input_variant VARIANT, path VARCHAR[]) → VARCHAR[]`: Like the single-path form, but takes a list of keys and returns a list of strings, one for each entry of `path`.
- `variant_extract_string(input_variant VARIANT, path VARCHAR) → VARCHAR`: The value under key `path` of `input_variant`, rendered as text (arrays and objects in JSON form); `NULL` if the key is missing.

```sql
SELECT variant_extract_string(
    {'name': 'Ada', 'langs': ['en', 'fr']}::VARIANT, ['name', 'langs']
);
```

```text
[Ada, '["en","fr"]']
```

```sql
SELECT variant_extract_string(
    {'name': 'Ada', 'langs': ['en', 'fr']}::VARIANT, 'langs'
);
```

```text
["en","fr"]
```

## variant_group_array

```text
variant_group_array(x)
```

Collects the values of `x` into a list and returns it as a `VARIANT`.

```sql
SELECT variant_group_array(x) FROM (VALUES (1), (2), (3)) t(x);
```

```text,no-check
[1, 2, 3]
```

## variant_keys

```text
variant_keys(input_variant VARIANT) → VARCHAR[]
variant_keys(input_variant VARIANT, path VARCHAR[]) → VARCHAR[][]
variant_keys(input_variant VARIANT, path VARCHAR) → VARCHAR[]
```

- `variant_keys(input_variant VARIANT) → VARCHAR[]`: The keys of `input_variant` if it is an object, as a sorted list; an empty list for any other value.
- `variant_keys(input_variant VARIANT, path VARCHAR[]) → VARCHAR[][]`: Like the single-path form, but takes a list of keys and returns one list of keys for each entry of `path`.
- `variant_keys(input_variant VARIANT, path VARCHAR) → VARCHAR[]`: The keys of the object stored under key `path` of `input_variant`, as a sorted list.

```sql
SELECT variant_keys({'width': 3, 'height': 4}::VARIANT);
```

```text
[height, width]
```

```sql
SELECT variant_keys(
    {'p': {'a': 1}, 'q': {'z': 2, 'y': 3}}::VARIANT, ['p', 'q']
);
```

```text
[[a], [y, z]]
```

```sql
SELECT variant_keys({'size': {'w': 3, 'h': 4}}::VARIANT, 'size');
```

```text
[h, w]
```

## variant_normalize

```text
variant_normalize(input_variant VARIANT) → VARIANT
```

Rewrites `input_variant` into its canonical form, for example with object keys in sorted order, so that equal values are stored the same way.

```sql
SELECT variant_normalize({'b': [1,2,3], 'a': 42}::VARIANT);
```

```text
{'a': 42, 'b': [1, 2, 3]}
```

## variant_to_parquet_variant

```text
variant_to_parquet_variant(variant VARIANT) → ANY
```

Encodes `variant` in the binary Parquet Variant encoding, as a struct of `metadata` and `value` blobs.

```sql
SELECT variant_to_parquet_variant(42::VARIANT);
```

```text
{'metadata': '\\x01\\x00\\x00', 'value': '\\x14*\\x00\\x00\\x00'}
```

```sql
SELECT variant_to_parquet_variant({'a': 1}::VARIANT);
```

```text
{'metadata': '\\x01\\x01\\x00\\x01a', 'value': '\\x02\\x01\\x00\\x00\\x05\\x14\\x01\\x00\\x00\\x00'}
```

## variant_type

```text
variant_type(input_variant VARIANT, path VARCHAR[]) → VARCHAR[]
variant_type(input_variant VARIANT) → VARCHAR
variant_type(input_variant VARIANT, path VARCHAR) → VARCHAR
```

- `variant_type(input_variant VARIANT, path VARCHAR[]) → VARCHAR[]`: Like the single-path form, but takes a list of keys and returns a list with the kind of value under each.
- `variant_type(input_variant VARIANT) → VARCHAR`: The kind of value at the top of `input_variant`, such as `OBJECT`, `ARRAY`, `VARCHAR` or `DECIMAL`.
- `variant_type(input_variant VARIANT, path VARCHAR) → VARCHAR`: The kind of value stored under key `path` of `input_variant`; `NULL` if the key is missing. `path` must be a constant.

```sql
SELECT variant_type({'s': 'x', 'l': [1]}::VARIANT, ['s', 'l']);
```

```text
[VARCHAR, ARRAY]
```

```sql
SELECT variant_type([1, 2]::VARIANT);
```

```text
ARRAY
```

```sql
SELECT variant_type({'name': 'kiwi', 'price': 1.25}::VARIANT, 'price');
```

```text
DECIMAL
```

## variant_typeof

```text
variant_typeof(input_variant VARIANT) → VARCHAR
```

A detailed description of how `input_variant` is stored: the physical type for scalars (such as `INT32`), and the element count or key names for arrays and objects.

```sql
SELECT variant_typeof({'a': 42, 'b': [1,2,3]}::VARIANT);
```

```text
OBJECT(a, b)
```
