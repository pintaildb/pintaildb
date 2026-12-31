# Utility functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions about the system, random values, sequences and types, and other utilities. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`alias`](#alias) | The column name that `expr` would get in the result, as a string. |
| [`assert_true`](#assert_true) | Returns NULL if `condition` is true, and raises an error otherwise (also when it is NULL). |
| [`can_cast_implicitly`](#can_cast_implicitly) | Reports whether a value of the type of `source_type` would be cast to the type of `target_type` automatically. |
| [`cast_to_type`](#cast_to_type) | Casts `param` to whatever type `type` has; the value of `type` itself is ignored. |
| [`combine`](#combine) |  |
| [`constant_or_null`](#constant_or_null) | Returns `NULL` when `arg2` (or any later argument) is `NULL`, and `arg1` otherwise. |
| [`create_sort_key`](#create_sort_key) | Builds one binary sort key from pairs of arguments: a value followed by its order, one of `'ASC NULLS FIRST'`, `'ASC NULLS LAST'`, `'DESC NULLS FIRST'` or `'DESC NULLS LAST'`. |
| [`current_connection_id`](#current_connection_id) | The numeric id of the connection running the query. |
| [`current_database`](#current_database) | The name of the database in use. |
| [`current_query`](#current_query) | The text of the SQL statement currently running. |
| [`current_query_id`](#current_query_id) | The numeric id of the query being run. |
| [`current_schema`](#current_schema) | The name of the schema that unqualified names resolve to, `main` unless changed. |
| [`current_schemas`](#current_schemas) | The schemas in the search path, as a list. |
| [`current_setting`](#current_setting) | Looks up the configuration option `setting_name` and returns the value it has now. |
| [`current_transaction_id`](#current_transaction_id) | The global id of the transaction the query runs in. |
| [`currval`](#currval) | The value the sequence `sequence_name` handed out most recently in this session. |
| [`equi_width_bins`](#equi_width_bins) | Splits the range from `min` to `max` into `bin_count` bins of equal width and returns the upper bound of each. |
| [`error`](#error) | Raises an error whose text is `message`. |
| [`finalize`](#finalize) |  |
| [`get_block_size`](#get_block_size) | Returns the block size in bytes of the attached database `db_name`, as `pragma_database_size()` reports it; 0 for an in-memory database and NULL for an unknown name. |
| [`get_type`](#get_type) | The data type of `expression`, returned as a `TYPE` value rather than a string. |
| [`getvariable`](#getvariable) |  |
| [`greatest`](#greatest) | Picks the maximum of its arguments, skipping `NULL`s; it is `NULL` only if every argument is. |
| [`has_error`](#has_error) | Evaluates `expr` and reports whether doing so raised an error: `true` if it failed, `false` if it gave a value. |
| [`hash`](#hash) | Computes a 64-bit hash of `value` and returns it as a `UBIGINT`. |
| [`if`](#if) | Returns `b` if `a` is true, and `c` otherwise (also when `a` is NULL). |
| [`in_search_path`](#in_search_path) | True when schema `schema_name` of database `database_name` is part of the current search path. |
| [`invoke`](#invoke) | Calls the lambda `lambda` with the remaining arguments as its parameters and returns the result. |
| [`is_histogram_other_bin`](#is_histogram_other_bin) | True when `val` is the placeholder used for the histogram "other" bin, which collects values that fall outside every given bin. |
| [`least`](#least) | Picks the minimum of its arguments, skipping `NULL`s; it is `NULL` only if every argument is. |
| [`make_type`](#make_type) | Builds a `TYPE` value from a type `name` plus any parameters it takes, such as the width and scale of a `DECIMAL`. |
| [`nextval`](#nextval) | Advances the sequence `sequence_name` and returns its new value. |
| [`nullif`](#nullif) | Returns NULL if `a` equals `b`, and `a` otherwise. |
| [`parse_pintaildb_log_message`](#parse_pintaildb_log_message) | Parses a log `message` of the log type `type` and returns its fields as a `STRUCT` whose shape depends on that type. |
| [`random`](#random) | A pseudo-random `DOUBLE` from 0 up to, but not including, 1. |
| [`replace_type`](#replace_type) | Casts `param` so that every part of type `type1`, including fields inside structs and lists, becomes type `type2`. |
| [`setseed`](#setseed) | Seeds the random number generator so that later calls to `random` give a repeatable sequence. |
| [`setval`](#setval) | Moves the sequence `sequence_name` to `value` and returns `value`. |
| [`stats`](#stats) | Describes what the planner knows about `expression` (for example its minimum, maximum and whether it can be `NULL`), returned as a `VARIANT`. |
| [`to_aggregate_state`](#to_aggregate_state) | Turns `data` into the internal state of the aggregate `name` with argument types `signature`, so it can be combined or finalized like a state the aggregate built itself. |
| [`txid_current`](#txid_current) | The id of the running transaction as a number, assigning one if the transaction does not have one yet. |
| [`typeof`](#typeof) | The name of the data type of `expression`, as a `VARCHAR`. |
| [`uuid`](#uuid) | Generates a new random version 4 `UUID`. |
| [`uuid_extract_timestamp`](#uuid_extract_timestamp) | The creation time stored in a version 7 `uuid`, as a `TIMESTAMP WITH TIME ZONE`. |
| [`uuid_extract_version`](#uuid_extract_version) | The version number stored in `uuid`. |
| [`uuidv4`](#uuidv4) | Generates a new random version 4 `UUID`. |
| [`uuidv7`](#uuidv7) | Generates a new version 7 `UUID`: it starts with the current time in milliseconds, so values created later sort after earlier ones. |
| [`version`](#version) | The version string of the running PintailDB build, for example `v0.1.0`. |
| [`write_log`](#write_log) | Sends `string` to the logger and returns `NULL`. |

## alias

```text
alias(expr ANY) → VARCHAR
```

The column name that `expr` would get in the result, as a string.

```sql
SELECT alias(upper('x'));
```

```text
upper('x')
```

## assert_true

```text
assert_true(condition)
assert_true(condition, message)
```

Returns NULL if `condition` is true, and raises an error otherwise (also when it is NULL). The error text includes `message` when given.

```sql
SELECT assert_true(1 < 2);
```

```text,no-check
NULL
```

```sql
SELECT assert_true(1 < 2, 'one must be less than two');
```

```text,no-check
NULL
```

## can_cast_implicitly

```text
can_cast_implicitly(source_type ANY, target_type ANY) → BOOLEAN
```

Reports whether a value of the type of `source_type` would be cast to the type of `target_type` automatically. Only the argument types matter; the values are ignored.

```sql
SELECT can_cast_implicitly(NULL::SMALLINT, NULL::DOUBLE);
```

```text
true
```

## cast_to_type

```text
cast_to_type(param ANY, type ANY) → ANY
```

Casts `param` to whatever type `type` has; the value of `type` itself is ignored.

```sql
SELECT cast_to_type(7, NULL::VARCHAR);
```

```text
7
```

## combine

```text
combine(state1 ANY, state2 ANY) → ANY
```


## constant_or_null

```text
constant_or_null(arg1 ANY, arg2 ANY) → BOOLEAN
constant_or_null(arg1 ANY, arg2 ANY, ANY) → BOOLEAN
constant_or_null(arg1 ANY, arg2 ANY, ANY, ANY) → BOOLEAN
constant_or_null(arg1 ANY, arg2 ANY, ANY, ANY, ANY) → BOOLEAN
```

Returns `NULL` when `arg2` (or any later argument) is `NULL`, and `arg1` otherwise.

```sql
SELECT constant_or_null('ready', 5);
```

```text
ready
```

## create_sort_key

```text
create_sort_key(key1 ANY) → BLOB
```

Builds one binary sort key from pairs of arguments: a value followed by its order, one of `'ASC NULLS FIRST'`, `'ASC NULLS LAST'`, `'DESC NULLS FIRST'` or `'DESC NULLS LAST'`. Comparing keys byte by byte gives the same order as sorting by those values.

```sql
SELECT create_sort_key('pear', 'DESC NULLS LAST', 7, 'ASC NULLS FIRST');
```

```text
\x01\x8E\x99\x9D\x8C\xFF\x02\x80\x00\x00\x07
```

## current_connection_id

```text
current_connection_id() → UBIGINT
```

The numeric id of the connection running the query.

```sql
SELECT current_connection_id();
```

```text,no-check
0
```

## current_database

```text
current_database()
```

The name of the database in use.

```sql
SELECT current_database();
```

```text,no-check
memory
```

## current_query

```text
current_query()
```

The text of the SQL statement currently running.

```sql
SELECT current_query();
```

```text,no-check
SELECT current_query();
```

## current_query_id

```text
current_query_id() → UBIGINT
```

The numeric id of the query being run.

```sql
SELECT current_query_id();
```

```text,no-check
90
```

## current_schema

```text
current_schema()
```

The name of the schema that unqualified names resolve to, `main` unless changed.

```sql
SELECT current_schema();
```

```text,no-check
main
```

## current_schemas

```text
current_schemas(include_implicit)
```

The schemas in the search path, as a list. When `include_implicit` is true, schemas that are searched implicitly (such as `pg_catalog`) are listed too.

```sql
SELECT current_schemas(true);
```

```text,no-check
[main, main, main, pg_catalog]
```

## current_setting

```text
current_setting(setting_name VARCHAR) → ANY
```

Looks up the configuration option `setting_name` and returns the value it has now.

```sql
SELECT current_setting('default_order');
```

```text,no-check
ASC
```

## current_transaction_id

```text
current_transaction_id() → UBIGINT
```

The global id of the transaction the query runs in.

```sql
SELECT current_transaction_id();
```

```text,no-check
95
```

## currval

```text
currval(sequence_name VARCHAR) → BIGINT
```

The value the sequence `sequence_name` handed out most recently in this session. `nextval` has to be called on the sequence first.

```sql,no-run
SELECT currval('order_ids');
```

## equi_width_bins

```text
equi_width_bins(min DOUBLE, max DOUBLE, bin_count BIGINT, nice_rounding BOOLEAN) → ANY[]
equi_width_bins(min TIMESTAMP, max TIMESTAMP, bin_count BIGINT, nice_rounding BOOLEAN) → ANY[]
equi_width_bins(min ANY, max ANY, bin_count BIGINT, nice_rounding BOOLEAN) → ANY[]
equi_width_bins(min BIGINT, max BIGINT, bin_count BIGINT, nice_rounding BOOLEAN) → ANY[]
```

Splits the range from `min` to `max` into `bin_count` bins of equal width and returns the upper bound of each. With `nice_rounding` true the bounds are rounded to tidier numbers, which can change how many bins come back.

```sql
SELECT equi_width_bins(0, 100, 4, false);
```

```text
[25, 50, 75, 100]
```

## error

```text
error(message VARCHAR) → "NULL"
```

Raises an error whose text is `message`. Use it to stop a query on purpose, for example in a `CASE` branch that should never be reached.

```sql
SELECT CASE WHEN 2 > 1 THEN 'ok' ELSE error('unexpected value') END;
```

```text
ok
```

## finalize

```text
finalize(state ANY) → INVALID
```


## get_block_size

```text
get_block_size(db_name)
```

Returns the block size in bytes of the attached database `db_name`, as `pragma_database_size()` reports it; 0 for an in-memory database and NULL for an unknown name.

```sql
SELECT get_block_size(current_database());
```

```text,no-check
0
```

## get_type

```text
get_type(expression ANY) → TYPE
```

The data type of `expression`, returned as a `TYPE` value rather than a string.

```sql
SELECT get_type(DATE '2024-06-01');
```

```text
DATE
```

## getvariable

```text
getvariable(variable_name VARCHAR) → ANY
```


## greatest

```text
greatest(arg1 ANY) → ANY
```

Picks the maximum of its arguments, skipping `NULL`s; it is `NULL` only if every argument is. Strings are compared byte by byte without collations, so lower-case letters sort after upper-case ones.

```sql
SELECT greatest(42, 84);
```

```text
84
```

```sql
SELECT greatest('abc', 'bcd', 'cde', 'EFG');
```

```text
cde
```

## has_error

```text
has_error(expr ANY) → BOOLEAN
```

Evaluates `expr` and reports whether doing so raised an error: `true` if it failed, `false` if it gave a value. The check is made row by row, so it is `true` on exactly the rows where `try(expr)` would give `NULL` because of an error.

```sql
SELECT has_error(CAST('twelve' AS INTEGER));
```

```text
true
```

## hash

```text
hash(value ANY) → UBIGINT
```

Computes a 64-bit hash of `value` and returns it as a `UBIGINT`. Fast but not suitable for cryptography.

```sql
SELECT hash('pintail');
```

```text
11649606124589676489
```

## if

```text
if(a, b, c)
```

Returns `b` if `a` is true, and `c` otherwise (also when `a` is NULL).

```sql
SELECT if(2 > 1, 'yes', 'no');
```

```text,no-check
yes
```

```sql
SELECT if(NULL, 'yes', 'no');
```

```text,no-check
no
```

## in_search_path

```text
in_search_path(database_name VARCHAR, schema_name VARCHAR) → BOOLEAN
```

True when schema `schema_name` of database `database_name` is part of the current search path.

```sql
SELECT in_search_path('system', 'pg_catalog');
```

```text,no-check
true
```

## invoke

```text
invoke(lambda LAMBDA, arg1 ANY) → ANY
```

Calls the lambda `lambda` with the remaining arguments as its parameters and returns the result.

```sql
SELECT invoke((a, b) -> a * b, 6, 7);
```

```text
42
```

## is_histogram_other_bin

```text
is_histogram_other_bin(val ANY) → BOOLEAN
```

True when `val` is the placeholder used for the histogram "other" bin, which collects values that fall outside every given bin.

```sql
SELECT is_histogram_other_bin('');
```

```text
true
```

## least

```text
least(arg1 ANY) → ANY
```

Picks the minimum of its arguments, skipping `NULL`s; it is `NULL` only if every argument is. Strings are compared byte by byte without collations, so upper-case letters sort before lower-case ones.

```sql
SELECT least(42, 84);
```

```text
42
```

```sql
SELECT least('abc', 'bcd', 'cde', 'EFG');
```

```text
EFG
```

## make_type

```text
make_type(name VARCHAR) → TYPE
```

Builds a `TYPE` value from a type `name` plus any parameters it takes, such as the width and scale of a `DECIMAL`.

```sql
SELECT make_type('DECIMAL', 8, 3);
```

```text
DECIMAL(8,3)
```

## nextval

```text
nextval(sequence_name VARCHAR) → BIGINT
```

Advances the sequence `sequence_name` and returns its new value.

```sql,no-run
SELECT nextval('order_ids');
```

## nullif

```text
nullif(a, b)
```

Returns NULL if `a` equals `b`, and `a` otherwise.

```sql
SELECT nullif(1, 1);
```

```text,no-check
NULL
```

```sql
SELECT nullif(1, 2);
```

```text,no-check
1
```

## parse_pintaildb_log_message

```text
parse_pintaildb_log_message(type VARCHAR, message VARCHAR) → ANY
```

Parses a log `message` of the log type `type` and returns its fields as a `STRUCT` whose shape depends on that type.

```sql
SELECT parse_pintaildb_log_message('QueryLog', 'SELECT 1');
```

```text
{'message': SELECT 1}
```

## random

```text
random() → DOUBLE
```

A pseudo-random `DOUBLE` from 0 up to, but not including, 1.

```sql
SELECT random();
```

```text,no-check
0.149081280605621
```

## replace_type

```text
replace_type(param ANY, type1 ANY, type2 ANY) → ANY
```

Casts `param` so that every part of type `type1`, including fields inside structs and lists, becomes type `type2`.

```sql
SELECT replace_type({a: 1, b: [2, 3]}, NULL::INTEGER, NULL::BIGINT);
```

```text
{'a': 1, 'b': [2, 3]}
```

## setseed

```text
setseed(seed DOUBLE) → "NULL"
```

Seeds the random number generator so that later calls to `random` give a repeatable sequence. Returns `NULL`.

```sql
SELECT setseed(0.25);
```

```text,no-check
NULL
```

## setval

```text
setval(sequence_name VARCHAR, value BIGINT) → BIGINT
setval(sequence_name VARCHAR, value BIGINT, is_called BOOLEAN) → BIGINT
```

Moves the sequence `sequence_name` to `value` and returns `value`. With `is_called` true (the default) the next `nextval` returns the value after it; with `is_called` false the next `nextval` returns `value` itself.

```sql,no-run
SELECT setval('order_ids', 500, false);
```

## stats

```text
stats(expression ANY) → VARIANT
```

Describes what the planner knows about `expression` (for example its minimum, maximum and whether it can be `NULL`), returned as a `VARIANT`. `expression` may be a constant, a column or any other expression.

```sql
SELECT stats(2024);
```

```text,no-check
{'has_no_null': true, 'has_null': false, 'max': 2024, 'min': 2024}
```

## to_aggregate_state

```text
to_aggregate_state(data ANY, name VARCHAR, signature ANY[]) → ANY
to_aggregate_state(data ANY, name VARCHAR, signature ANY[], constant_parameters ANY) → ANY
to_aggregate_state(data ANY, name VARCHAR, signature ANY[], constant_parameters ANY, order_by ANY) → ANY
```

Turns `data` into the internal state of the aggregate `name` with argument types `signature`, so it can be combined or finalized like a state the aggregate built itself. `data` must have exactly the layout of that state. The optional `constant_parameters` list gives values for arguments bound to constants (such as a separator), one entry per argument with `NULL` for the others.

```sql
SELECT to_aggregate_state(7::BIGINT, 'count', ['INTEGER']);
```

```text
7
```

## txid_current

```text
txid_current() → UBIGINT
```

The id of the running transaction as a number, assigning one if the transaction does not have one yet.

```sql
SELECT txid_current();
```

```text,no-check
572
```

## typeof

```text
typeof(expression ANY) → VARCHAR
```

The name of the data type of `expression`, as a `VARCHAR`.

```sql
SELECT typeof([1.5, 2.5]);
```

```text
DECIMAL(2,1)[]
```

## uuid

```text
uuid() → UUID
```

Generates a new random version 4 `UUID`.

Also: `gen_random_uuid`.

```sql
SELECT gen_random_uuid();
```

```text,no-check
9b8f5836-2301-4d1d-a985-a9b9a569a500
```

## uuid_extract_timestamp

```text
uuid_extract_timestamp(uuid UUID) → TIMESTAMP WITH TIME ZONE
```

The creation time stored in a version 7 `uuid`, as a `TIMESTAMP WITH TIME ZONE`. Any other UUID version is an error.

```sql
SELECT uuid_extract_timestamp('01937f6a-2c00-7b3e-8a11-4c5d6e7f8091');
```

```text
2024-11-30 23:31:24.8+00
```

## uuid_extract_version

```text
uuid_extract_version(uuid UUID) → UINTEGER
```

The version number stored in `uuid`.

```sql
SELECT uuid_extract_version('3f2a6c1e-8b4d-4e9a-9c3b-1a2b3c4d5e6f');
```

```text
4
```

## uuidv4

```text
uuidv4() → UUID
```

Generates a new random version 4 `UUID`.

```sql
SELECT uuidv4();
```

```text,no-check
7ee53435-632a-4e4b-817e-3d990cc23d21
```

## uuidv7

```text
uuidv7() → UUID
```

Generates a new version 7 `UUID`: it starts with the current time in milliseconds, so values created later sort after earlier ones.

```sql
SELECT uuidv7();
```

```text,no-check
01a25ab2-871f-7781-81d0-e78aec01a1aa
```

## version

```text
version() → VARCHAR
```

The version string of the running PintailDB build, for example `v0.1.0`.

```sql
SELECT version();
```

```text
v0.2.10
```

## write_log

```text
write_log(string VARCHAR) → ANY
```

Sends `string` to the logger and returns `NULL`.

```sql
SELECT write_log('checkpoint reached');
```

```text,no-check
NULL
```
