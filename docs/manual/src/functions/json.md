# JSON functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions that read, build and change JSON values. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`array_to_json`](#array_to_json) | Converts a `LIST` or `ARRAY` to a JSON array. |
| [`json`](#json) | Parses `x` and returns it as minified JSON. |
| [`json_array`](#json_array) | Creates a JSON array from the arguments, converting each value to JSON. |
| [`json_array_length`](#json_array_length) | Returns the number of elements in the JSON array `json`, or in the array at `path` when given; a value that is not an array gives 0. |
| [`json_contains`](#json_contains) | Returns `true` if the JSON `needle` occurs in the JSON `haystack`, at the top level or nested at any depth. |
| [`json_deep_merge`](#json_deep_merge) | Merges the JSON objects from left to right, merging nested objects at every depth. |
| [`json_deserialize_sql`](#json_deserialize_sql) | Converts a document produced by `json_serialize_sql` back into SQL text. |
| [`json_exists`](#json_exists) | Returns `true` if `path` exists in `json`, even if its value is `null`, and `false` otherwise. |
| [`json_extract`](#json_extract) | Extracts the JSON value at `path` from `json`. |
| [`json_extract_string`](#json_extract_string) | Extracts the value at `path` from `json` as `VARCHAR`: strings lose their quotes, other values are returned as JSON text. |
| [`json_group_array`](#json_group_array) | Aggregates the values of `x` into a JSON array, with `NULL` values as JSON `null`. |
| [`json_group_object`](#json_group_object) | Aggregates `key`/`value` pairs into a JSON object, converting keys to text and `NULL` values to JSON `null`. |
| [`json_group_structure`](#json_group_structure) | Returns the combined structure of all `json` documents in the group, as `json_structure` describes it. |
| [`json_insert`](#json_insert) | Inserts `value` at `path` in `json` only if nothing is there yet, creating missing parent objects or arrays; existing values are kept. |
| [`json_keys`](#json_keys) | Returns the keys of the JSON object `json`, or of the object at `path`, as a list; a value that is not an object gives an empty list. |
| [`json_merge_patch`](#json_merge_patch) | Applies the documents from left to right as RFC 7396 merge patches: nested objects are merged, a `null` value removes the key, and any other value replaces it. |
| [`json_merge_patch_diff`](#json_merge_patch_diff) | Returns the merge patch that turns `old` into `new`, so that `json_merge_patch(old, result)` equals `new`. |
| [`json_normalize`](#json_normalize) | Returns `json` as minified text with the keys of every object sorted, so that equal documents give equal text. |
| [`json_object`](#json_object) | Creates a JSON object from `key`/`value` pairs. |
| [`json_pretty`](#json_pretty) | Formats `json` as indented, multi-line text. |
| [`json_remove`](#json_remove) | Removes the values at one or more `path`s from `json`; paths that do not exist are ignored. |
| [`json_replace`](#json_replace) | Replaces the value at `path` in `json` with `value`, only if the path exists; nothing is inserted. |
| [`json_serialize_plan`](#json_serialize_plan) | Plans the `SELECT` statements in `sql` and returns their logical plans as a JSON document. |
| [`json_serialize_sql`](#json_serialize_sql) | Parses the `SELECT` statements in `sql` and returns their syntax trees as a JSON document. |
| [`json_set`](#json_set) | Sets the value at `path` in `json` to `value`, replacing an existing value or inserting a new one and creating missing parent objects or arrays. |
| [`json_strip_nulls`](#json_strip_nulls) | Removes every object member whose value is `null` from `json`, at any depth. |
| [`json_structure`](#json_structure) | Returns the structure of `json`: a JSON document of the same shape whose leaves are type names such as `UBIGINT`, `DOUBLE` or `VARCHAR`. |
| [`json_transform`](#json_transform) | Converts `json` to the SQL type described by `structure`, a constant JSON text whose leaves are type names (for example `'{"a": "INTEGER"}'`). |
| [`json_transform_strict`](#json_transform_strict) | Converts `json` to the SQL type described by `structure`, like `json_transform`, but raises an error when a value does not fit its type, a key is missing or a key appears twice. |
| [`json_type`](#json_type) | Returns the type of `json`, or of the value at `path`: one of `OBJECT`, `ARRAY`, `VARCHAR`, `UBIGINT`, `BIGINT`, `DOUBLE`, `BOOLEAN` or `NULL`. |
| [`json_valid`](#json_valid) | Returns `true` if `json` is valid JSON text and `false` otherwise. |
| [`json_value`](#json_value) | Extracts the scalar JSON value at `path` from `json`. |
| [`row_to_json`](#row_to_json) | Converts a `STRUCT` to a JSON object. |
| [`to_json`](#to_json) | Converts `value` of any type to JSON: structs and maps become objects, lists become arrays and strings are quoted. |

## array_to_json

```text
array_to_json() → JSON
```

Converts a `LIST` or `ARRAY` to a JSON array. Any other argument type is a binder error; `NULL` gives `NULL`.

```sql
SELECT array_to_json([1, 2, 3]);
```

```text
[1,2,3]
```

```sql
SELECT array_to_json(['a', NULL]);
```

```text
["a",null]
```

## json

```text
json(x NULL)
```

Parses `x` and returns it as minified JSON. Raises an error if `x` is not valid JSON; `NULL` gives `NULL`.

```sql
SELECT json('{ "a" : 1 }');
```

```text,no-check
{"a":1}
```

```sql
SELECT json('[1, 2,  3]');
```

```text,no-check
[1,2,3]
```

## json_array

```text
json_array() → JSON
```

Creates a JSON array from the arguments, converting each value to JSON. `NULL` arguments become JSON `null`.

```sql
SELECT json_array(1, 'two', NULL, [3]);
```

```text
[1,"two",null,[3]]
```

## json_array_length

```text
json_array_length(json VARCHAR) → UBIGINT
json_array_length(json VARCHAR, path VARCHAR) → UBIGINT
json_array_length(json JSON) → UBIGINT
json_array_length(json JSON, path VARCHAR) → UBIGINT
json_array_length(json JSON, path VARCHAR[]) → UBIGINT[]
json_array_length(json VARCHAR, path VARCHAR[]) → UBIGINT[]
```

Returns the number of elements in the JSON array `json`, or in the array at `path` when given; a value that is not an array gives 0. Returns `NULL` if `path` does not exist; with a list of paths, returns a list of lengths.

```sql
SELECT json_array_length('[1, 2, 3]');
```

```text
3
```

```sql
SELECT json_array_length('{"a": [1, 2]}', '$.a');
```

```text
2
```

## json_contains

```text
json_contains(haystack VARCHAR, needle VARCHAR) → BOOLEAN
json_contains(haystack VARCHAR, needle JSON) → BOOLEAN
json_contains(haystack JSON, needle VARCHAR) → BOOLEAN
json_contains(haystack JSON, needle JSON) → BOOLEAN
```

Returns `true` if the JSON `needle` occurs in the JSON `haystack`, at the top level or nested at any depth. An object matches if it holds all of `needle`'s keys with matching values, and an array matches if it holds all of `needle`'s elements.

```sql
SELECT json_contains('{"a": 1, "b": 2}', '{"a": 1}');
```

```text
true
```

```sql
SELECT json_contains('{"a": [1, 2]}', '2');
```

```text
true
```

## json_deep_merge

```text
json_deep_merge(json1 JSON, json2 JSON) → JSON
```

Merges the JSON objects from left to right, merging nested objects at every depth. Unlike `json_merge_patch`, a `null` in a later document keeps the earlier value instead of removing the key; a non-object value replaces the earlier one.

```sql
SELECT json_deep_merge('{"a": {"x": 1}}', '{"a": {"y": 2}}');
```

```text
{"a":{"x":1,"y":2}}
```

```sql
SELECT json_deep_merge('{"a": 1, "b": 2}', '{"b": null, "c": 3}');
```

```text
{"a":1,"b":2,"c":3}
```

## json_deserialize_sql

```text
json_deserialize_sql(json JSON) → VARCHAR
```

Converts a document produced by `json_serialize_sql` back into SQL text. Raises an error if `json` is not such a document.

```sql
SELECT json_deserialize_sql(
    json_serialize_sql('SELECT a + 1 FROM t WHERE b > 2')
);
```

```text
SELECT (a + 1) FROM t WHERE (b > 2)
```

## json_exists

```text
json_exists(json VARCHAR, path VARCHAR) → BOOLEAN
json_exists(json JSON, path VARCHAR[]) → BOOLEAN[]
json_exists(json JSON, path VARCHAR) → BOOLEAN
json_exists(json VARCHAR, path VARCHAR[]) → BOOLEAN[]
```

Returns `true` if `path` exists in `json`, even if its value is `null`, and `false` otherwise. With a list of paths, returns a list of booleans.

```sql
SELECT json_exists('{"a": {"b": 1}}', '$.a.b');
```

```text
true
```

```sql
SELECT json_exists('{"a": 1}', ['$.a', '$.b']);
```

```text
[true, false]
```

## json_extract

```text
json_extract(json VARCHAR, path VARCHAR[]) → JSON[]
json_extract(json VARCHAR, path VARCHAR) → JSON
json_extract(json VARCHAR, index BIGINT) → JSON
json_extract(json JSON, path VARCHAR) → JSON
json_extract(json JSON, index BIGINT) → JSON
json_extract(json JSON, path VARCHAR[]) → JSON[]
```

Extracts the JSON value at `path` from `json`. `path` is a JSONPath (`'$.a[0]'`), a JSON pointer (`'/a/0'`), a plain key, or an integer array index; it returns `NULL` if the path does not exist. A list of paths, or a path with wildcards, returns a list of values.

Also: `json_extract_path`.

```sql
SELECT json_extract('{"a": {"b": [1, 2]}}', '$.a.b');
```

```text
[1,2]
```

```sql
SELECT json_extract('{"a": [{"b": 1}, {"b": 2}]}', '$.a[*].b');
```

```text
[1, 2]
```

## json_extract_string

```text
json_extract_string(json JSON, path VARCHAR[]) → VARCHAR[]
json_extract_string(json VARCHAR, path VARCHAR[]) → VARCHAR[]
json_extract_string(json VARCHAR, index BIGINT) → VARCHAR
json_extract_string(json VARCHAR, path VARCHAR) → VARCHAR
json_extract_string(json JSON, index BIGINT) → VARCHAR
json_extract_string(json JSON, path VARCHAR) → VARCHAR
```

Extracts the value at `path` from `json` as `VARCHAR`: strings lose their quotes, other values are returned as JSON text. Returns `NULL` if the path does not exist or holds `null`; a list of paths, or a path with wildcards, returns a list.

Also: `json_extract_path_text`.

```sql
SELECT json_extract_string('{"a": "x"}', '$.a');
```

```text
x
```

```sql
SELECT json_extract_string('{"a": "x", "b": 2}', ['$.a', '$.b']);
```

```text
[x, 2]
```

## json_group_array

```text
json_group_array(x NULL)
```

Aggregates the values of `x` into a JSON array, with `NULL` values as JSON `null`. Returns `NULL` when there are no input rows.

```sql
SELECT json_group_array(x) FROM (VALUES (1), (2), (NULL)) t(x);
```

```text,no-check
[1,2,null]
```

## json_group_object

```text
json_group_object(n NULL)
```

Aggregates `key`/`value` pairs into a JSON object, converting keys to text and `NULL` values to JSON `null`. A `NULL` key raises an error.

```sql
SELECT json_group_object(k, v) FROM (VALUES ('a', 1), ('b', NULL)) t(k, v);
```

```text,no-check
{"a":1,"b":null}
```

## json_group_structure

```text
json_group_structure(x NULL)
```

Returns the combined structure of all `json` documents in the group, as `json_structure` describes it. The input should be of type `JSON`; a `VARCHAR` is treated as a JSON string.

```sql
SELECT json_group_structure(j)
FROM (VALUES ('{"a": 1}'::JSON), ('{"b": "x"}'::JSON)) t(j);
```

```text,no-check
{"a":"UBIGINT","b":"VARCHAR"}
```

## json_insert

```text
json_insert(json JSON, path VARCHAR, value JSON) → JSON
```

Inserts `value` at `path` in `json` only if nothing is there yet, creating missing parent objects or arrays; existing values are kept. Takes further path/value pairs; `'$[#]'` appends to an array. A `NULL` path or value gives `NULL`, and paths may not contain wildcards.

```sql
SELECT json_insert('{"a": 1}', '$.b', 2);
```

```text
{"a":1,"b":2}
```

```sql
SELECT json_insert('[1, 2]', '$[#]', 3);
```

```text
[1,2,3]
```

## json_keys

```text
json_keys(json VARCHAR) → VARCHAR[]
json_keys(json VARCHAR, path VARCHAR) → VARCHAR[]
json_keys(json VARCHAR, path VARCHAR[]) → VARCHAR[][]
json_keys(json JSON) → VARCHAR[]
json_keys(json JSON, path VARCHAR) → VARCHAR[]
json_keys(json JSON, path VARCHAR[]) → VARCHAR[][]
```

Returns the keys of the JSON object `json`, or of the object at `path`, as a list; a value that is not an object gives an empty list. With a list of paths, returns a list of key lists.

```sql
SELECT json_keys('{"a": 1, "b": 2}');
```

```text
[a, b]
```

```sql
SELECT json_keys('{"a": {"x": 1, "y": 2}}', '$.a');
```

```text
[x, y]
```

## json_merge_patch

```text
json_merge_patch(json1 JSON, json2 JSON) → JSON
```

Applies the documents from left to right as RFC 7396 merge patches: nested objects are merged, a `null` value removes the key, and any other value replaces it. A patch that is not an object replaces the whole document.

```sql
SELECT json_merge_patch('{"a": 1, "b": 2}', '{"b": null, "c": 3}');
```

```text
{"a":1,"c":3}
```

```sql
SELECT json_merge_patch('{"a": {"x": 1}}', '{"a": {"y": 2}}');
```

```text
{"a":{"x":1,"y":2}}
```

## json_merge_patch_diff

```text
json_merge_patch_diff(old JSON, new JSON) → JSON
```

Returns the merge patch that turns `old` into `new`, so that `json_merge_patch(old, result)` equals `new`. Removed keys appear as `null`, and identical documents give `{}`; if either is not an object, returns `new`.

```sql
SELECT json_merge_patch_diff('{"a": 1, "b": 2}', '{"a": 1, "b": 3, "c": 4}');
```

```text
{"b":3,"c":4}
```

```sql
SELECT json_merge_patch_diff('{"a": 1, "b": 2}', '{"a": 1}');
```

```text
{"b":null}
```

## json_normalize

```text
json_normalize(json JSON) → VARCHAR
```

Returns `json` as minified text with the keys of every object sorted, so that equal documents give equal text.

```sql
SELECT json_normalize('{"b": 1, "a": {"d": 2, "c": 3}}');
```

```text
{"a":{"c":3,"d":2},"b":1}
```

## json_object

```text
json_object() → JSON
```

Creates a JSON object from `key`/`value` pairs. Keys must be `VARCHAR` and not `NULL`; `NULL` values become JSON `null`.

```sql
SELECT json_object('a', 1, 'b', [true, false]);
```

```text
{"a":1,"b":[true,false]}
```

## json_pretty

```text
json_pretty(json JSON) → VARCHAR
```

Formats `json` as indented, multi-line text.

```sql
SELECT json_pretty('{"a": 1, "b": [1, 2]}');
```

```text
{
    "a": 1,
    "b": [
        1,
        2
    ]
}
```

## json_remove

```text
json_remove(json JSON, path VARCHAR) → JSON
```

Removes the values at one or more `path`s from `json`; paths that do not exist are ignored. A `NULL` path or the root path `'$'` gives `NULL`, and paths may not contain wildcards.

```sql
SELECT json_remove('{"a": 1, "b": 2}', '$.a');
```

```text
{"b":2}
```

```sql
SELECT json_remove('[1, 2, 3]', '$[0]');
```

```text
[2,3]
```

## json_replace

```text
json_replace(json JSON, path VARCHAR, value JSON) → JSON
```

Replaces the value at `path` in `json` with `value`, only if the path exists; nothing is inserted. Takes further path/value pairs; a `NULL` path or value gives `NULL`, and paths may not contain wildcards.

```sql
SELECT json_replace('{"a": 1}', '$.a', 2);
```

```text
{"a":2}
```

```sql
SELECT json_replace('{"a": 1}', '$.b', 2);
```

```text
{"a":1}
```

## json_serialize_plan

```text
json_serialize_plan(sql VARCHAR, skip_null BOOLEAN, skip_empty BOOLEAN, skip_default BOOLEAN, format BOOLEAN, optimize BOOLEAN) → JSON
```

Plans the `SELECT` statements in `sql` and returns their logical plans as a JSON document. The optional boolean named arguments omit `NULL`, empty or default fields, pretty-print the output, or optimize the plan first; on failure, returns a document with `"error": true` and the error message.

## json_serialize_sql

```text
json_serialize_sql(sql VARCHAR, skip_null BOOLEAN, skip_empty BOOLEAN, skip_default BOOLEAN, format BOOLEAN) → JSON
```

Parses the `SELECT` statements in `sql` and returns their syntax trees as a JSON document. The optional boolean named arguments omit `NULL`, empty or default fields or pretty-print the output; a parse error, or a statement other than `SELECT`, returns a document with `"error": true` and the message.

```sql
SELECT json_serialize_sql('SELEC 1');
```

```text
{"error":true,"error_type":"parser","error_message":"syntax error at or near \"SELEC\"\nDid you mean \"SELECT\"?","position":"0"}
```

## json_set

```text
json_set(json JSON, path VARCHAR, value JSON) → JSON
```

Sets the value at `path` in `json` to `value`, replacing an existing value or inserting a new one and creating missing parent objects or arrays. Takes further path/value pairs; `'$[#]'` appends to an array. A `NULL` path or value gives `NULL`, and paths may not contain wildcards.

```sql
SELECT json_set('{"a": 1}', '$.a', 2, '$.b', 3);
```

```text
{"a":2,"b":3}
```

```sql
SELECT json_set('{"a": 1}', '$.b.c', 2);
```

```text
{"a":1,"b":{"c":2}}
```

## json_strip_nulls

```text
json_strip_nulls(json JSON) → JSON
```

Removes every object member whose value is `null` from `json`, at any depth. `null` elements of arrays are kept.

```sql
SELECT json_strip_nulls('{"a": 1, "b": null, "c": {"d": null}}');
```

```text
{"a":1,"c":{}}
```

## json_structure

```text
json_structure(json JSON) → JSON
json_structure(json VARCHAR) → JSON
```

Returns the structure of `json`: a JSON document of the same shape whose leaves are type names such as `UBIGINT`, `DOUBLE` or `VARCHAR`. Array elements are merged into one structure, and values that do not agree become `JSON`.

```sql
SELECT json_structure('{"a": 1, "b": [1.5, 2]}');
```

```text
{"a":"UBIGINT","b":["DOUBLE"]}
```

```sql
SELECT json_structure('[{"a": 1}, {"b": "x"}]');
```

```text
[{"a":"UBIGINT","b":"VARCHAR"}]
```

## json_transform

```text
json_transform(json JSON, structure VARCHAR) → ANY
json_transform(json VARCHAR, structure VARCHAR) → ANY
```

Converts `json` to the SQL type described by `structure`, a constant JSON text whose leaves are type names (for example `'{"a": "INTEGER"}'`). A value that does not fit the type, or a key that is missing, becomes `NULL`; a `NULL` `json` or `structure` gives `NULL`.

Also: `from_json`.

```sql
SELECT json_transform('{"a": 1, "b": "x"}', '{"a": "INTEGER", "b": "VARCHAR"}');
```

```text
{'a': 1, 'b': x}
```

```sql
SELECT json_transform('{"a": [1, 2]}', '{"a": ["DOUBLE"]}');
```

```text
{'a': [1.0, 2.0]}
```

## json_transform_strict

```text
json_transform_strict(json JSON, structure VARCHAR) → ANY
json_transform_strict(json VARCHAR, structure VARCHAR) → ANY
```

Converts `json` to the SQL type described by `structure`, like `json_transform`, but raises an error when a value does not fit its type, a key is missing or a key appears twice.

Also: `from_json_strict`.

```sql
SELECT json_transform_strict('{"a": 1}', '{"a": "INTEGER"}');
```

```text
{'a': 1}
```

```sql
SELECT json_transform_strict('[1, 2]', '["BIGINT"]');
```

```text
[1, 2]
```

## json_type

```text
json_type(json JSON, path VARCHAR[]) → VARCHAR[]
json_type(json VARCHAR) → VARCHAR
json_type(json VARCHAR, path VARCHAR) → VARCHAR
json_type(json VARCHAR, path VARCHAR[]) → VARCHAR[]
json_type(json JSON) → VARCHAR
json_type(json JSON, path VARCHAR) → VARCHAR
```

Returns the type of `json`, or of the value at `path`: one of `OBJECT`, `ARRAY`, `VARCHAR`, `UBIGINT`, `BIGINT`, `DOUBLE`, `BOOLEAN` or `NULL`. Returns `NULL` if the path does not exist; with a list of paths, returns a list of types.

```sql
SELECT json_type('[1, 2]');
```

```text
ARRAY
```

```sql
SELECT json_type('{"a": 1, "b": "x"}', ['$.a', '$.b']);
```

```text
[UBIGINT, VARCHAR]
```

## json_valid

```text
json_valid(json VARCHAR) → BOOLEAN
json_valid(json JSON) → BOOLEAN
```

Returns `true` if `json` is valid JSON text and `false` otherwise. `NULL` gives `NULL`.

```sql
SELECT json_valid('{"a": 1}');
```

```text
true
```

```sql
SELECT json_valid('{"a": }');
```

```text
false
```

## json_value

```text
json_value(json VARCHAR, index BIGINT) → VARCHAR
json_value(json VARCHAR, path VARCHAR) → VARCHAR
json_value(json VARCHAR, path VARCHAR[]) → VARCHAR[]
json_value(json JSON, index BIGINT) → VARCHAR
json_value(json JSON, path VARCHAR) → VARCHAR
json_value(json JSON, path VARCHAR[]) → VARCHAR[]
```

Extracts the scalar JSON value at `path` from `json`. Returns `NULL` if the path does not exist or holds an object, an array or `null`; with a list of paths, returns a list.

```sql
SELECT json_value('{"a": 5}', '$.a');
```

```text
5
```

```sql
SELECT json_value('{"a": 1, "b": [2]}', ['$.a', '$.b']);
```

```text
[1, NULL]
```

## row_to_json

```text
row_to_json() → JSON
```

Converts a `STRUCT` to a JSON object. Any other argument type is a binder error; `NULL` gives `NULL`.

```sql
SELECT row_to_json({'a': 1, 'b': 'x'});
```

```text
{"a":1,"b":"x"}
```

## to_json

```text
to_json() → JSON
```

Converts `value` of any type to JSON: structs and maps become objects, lists become arrays and strings are quoted. `NULL` gives `NULL`.

Also: `json_quote`.

```sql
SELECT to_json({'a': [1, 2], 'b': NULL});
```

```text
{"a":[1,2],"b":null}
```

```sql
SELECT to_json('hello');
```

```text
"hello"
```
