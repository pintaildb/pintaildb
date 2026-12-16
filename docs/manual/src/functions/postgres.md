# PostgreSQL compatibility functions

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers off -->

Functions that PostgreSQL has, so that PostgreSQL tools and drivers work with PintailDB. Many return a fixed value, as PintailDB has no such object. The result of each example is shown under it.

| Function | Description |
|---|---|
| [`col_description`](#col_description) | Returns NULL: PintailDB keeps no PostgreSQL-style column comments. |
| [`current_catalog`](#current_catalog) | Returns the name of the current database, the same as `current_database()`. |
| [`current_user`](#current_user) | Returns the constant user name `'pintaildb'`: PintailDB has no users. |
| [`format_pg_type`](#format_pg_type) | Returns the PostgreSQL name of the PintailDB type `logical_type` (for example `int4` for `INTEGER`); for an `ENUM` it returns `type_name` in lower case. |
| [`format_type`](#format_type) | Returns the PostgreSQL name of the type with the OID `type_oid`, with `(precision,scale)` appended when `typemod` is positive. |
| [`has_any_column_privilege`](#has_any_column_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on any column of the table `table`. |
| [`has_column_privilege`](#has_column_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on every column. |
| [`has_database_privilege`](#has_database_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the database `database`. |
| [`has_foreign_data_wrapper_privilege`](#has_foreign_data_wrapper_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the foreign-data wrapper `fdw`. |
| [`has_function_privilege`](#has_function_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the function `function`. |
| [`has_language_privilege`](#has_language_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the language `language`. |
| [`has_schema_privilege`](#has_schema_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the schema `schema`. |
| [`has_sequence_privilege`](#has_sequence_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the sequence `sequence`. |
| [`has_server_privilege`](#has_server_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the foreign server `server`. |
| [`has_table_privilege`](#has_table_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the table `table`. |
| [`has_tablespace_privilege`](#has_tablespace_privilege) | Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the tablespace `tablespace`. |
| [`inet_client_addr`](#inet_client_addr) | Returns NULL in place of the client's address: PintailDB runs in-process, with no network connection. |
| [`inet_client_port`](#inet_client_port) | Returns NULL in place of the client's port: PintailDB runs in-process, with no network connection. |
| [`inet_server_addr`](#inet_server_addr) | Returns NULL in place of the server's address: PintailDB runs in-process, with no network connection. |
| [`inet_server_port`](#inet_server_port) | Returns NULL in place of the server's port: PintailDB runs in-process, with no network connection. |
| [`map_to_pg_oid`](#map_to_pg_oid) | Returns the PostgreSQL type OID for the internal type name `type_name` (such as `int` or `double`), or NULL when there is none. |
| [`map_type_id_to_pg_oid`](#map_type_id_to_pg_oid) | Returns the PostgreSQL type OID for the internal type id `type_id`, or NULL when there is none. |
| [`obj_description`](#obj_description) | Returns NULL: PintailDB keeps no PostgreSQL-style object comments. |
| [`pg_collation_is_visible`](#pg_collation_is_visible) | Returns `true`: PintailDB treats every collation as visible in the search path, whatever `collation_oid` is. |
| [`pg_conf_load_time`](#pg_conf_load_time) | Returns the current timestamp, as PintailDB has no configuration file load time. |
| [`pg_conversion_is_visible`](#pg_conversion_is_visible) | Returns `true`: PintailDB treats every conversion as visible in the search path, whatever `conversion_oid` is. |
| [`pg_function_is_visible`](#pg_function_is_visible) | Returns `true`: PintailDB treats every function as visible in the search path, whatever `function_oid` is. |
| [`pg_get_constraintdef`](#pg_get_constraintdef) | Returns the definition of the constraint with the OID `constraint_oid`, as `pintaildb_constraints()` shows it, or NULL when there is none. |
| [`pg_get_expr`](#pg_get_expr) | Returns `pg_node_tree` unchanged; `relation_oid` is ignored. |
| [`pg_get_viewdef`](#pg_get_viewdef) | Returns the SQL that defines the view with the OID `oid`, as `pintaildb_views()` shows it, or NULL when there is none. |
| [`pg_has_role`](#pg_has_role) | Returns `true`: PintailDB has no roles, so every user has every `privilege` on every `role`. |
| [`pg_is_other_temp_schema`](#pg_is_other_temp_schema) | Returns `false`: PintailDB has no temporary schemas of other sessions. |
| [`pg_my_temp_schema`](#pg_my_temp_schema) | Returns 0: PintailDB has no OID for the session's temporary schema. |
| [`pg_opclass_is_visible`](#pg_opclass_is_visible) | Returns `true`: PintailDB treats every operator class as visible in the search path, whatever `opclass_oid` is. |
| [`pg_operator_is_visible`](#pg_operator_is_visible) | Returns `true`: PintailDB treats every operator as visible in the search path, whatever `operator_oid` is. |
| [`pg_opfamily_is_visible`](#pg_opfamily_is_visible) | Returns `true`: PintailDB treats every operator family as visible in the search path, whatever `opclass_oid` is. |
| [`pg_postmaster_start_time`](#pg_postmaster_start_time) | Returns the current timestamp, as PintailDB has no server start time. |
| [`pg_size_pretty`](#pg_size_pretty) | Converts `bytes` to a human-readable size in powers of 2 (KiB, MiB, GiB, ...), the same as `format_bytes`. |
| [`pg_sleep`](#pg_sleep) | Sleeps for `seconds` (fractions allowed) and returns NULL. |
| [`pg_table_is_visible`](#pg_table_is_visible) | Returns `true`: PintailDB treats every table as visible in the search path, whatever `table_oid` is. |
| [`pg_ts_config_is_visible`](#pg_ts_config_is_visible) | Returns `true`: PintailDB treats every text search configuration as visible in the search path, whatever `config_oid` is. |
| [`pg_ts_dict_is_visible`](#pg_ts_dict_is_visible) | Returns `true`: PintailDB treats every text search dictionary as visible in the search path, whatever `dict_oid` is. |
| [`pg_ts_parser_is_visible`](#pg_ts_parser_is_visible) | Returns `true`: PintailDB treats every text search parser as visible in the search path, whatever `parser_oid` is. |
| [`pg_ts_template_is_visible`](#pg_ts_template_is_visible) | Returns `true`: PintailDB treats every text search template as visible in the search path, whatever `template_oid` is. |
| [`pg_type_is_visible`](#pg_type_is_visible) | Returns `true`: PintailDB treats every type as visible in the search path, whatever `type_oid` is. |
| [`pg_typeof`](#pg_typeof) | Returns the name of the type of `expression` in lower case, as `typeof` does. |
| [`shobj_description`](#shobj_description) | Returns NULL: PintailDB keeps no comments on shared objects. |

## col_description

```text
col_description(table_oid, column_number)
```

Returns NULL: PintailDB keeps no PostgreSQL-style column comments. For PostgreSQL compatibility.

```sql
SELECT col_description(1234, 1);
```

```text,no-check
NULL
```

## current_catalog

```text
current_catalog()
```

Returns the name of the current database, the same as `current_database()`. For PostgreSQL compatibility.

```sql
SELECT current_catalog;
```

```text,no-check
memory
```

## current_user

```text
current_user()
```

Returns the constant user name `'pintaildb'`: PintailDB has no users. For PostgreSQL compatibility.

Also: `current_role`, `session_user`, `user`.

```sql
SELECT current_user;
```

```text,no-check
pintaildb
```

## format_pg_type

```text
format_pg_type(logical_type, type_name)
```

Returns the PostgreSQL name of the PintailDB type `logical_type` (for example `int4` for `INTEGER`); for an `ENUM` it returns `type_name` in lower case. For PostgreSQL compatibility.

```sql
SELECT format_pg_type('INTEGER', NULL);
```

```text,no-check
int4
```

```sql
SELECT format_pg_type('BLOB', NULL);
```

```text,no-check
bytea
```

## format_type

```text
format_type(type_oid, typemod)
```

Returns the PostgreSQL name of the type with the OID `type_oid`, with `(precision,scale)` appended when `typemod` is positive. For PostgreSQL compatibility.

```sql
SELECT format_type(23, NULL);
```

```text,no-check
int4
```

```sql
SELECT format_type(1700, 10002);
```

```text,no-check
numeric(10,2)
```

## has_any_column_privilege

```text
has_any_column_privilege(table, privilege)
has_any_column_privilege(user, table, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on any column of the table `table`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_any_column_privilege('my_table', 'SELECT');
```

```text,no-check
true
```

## has_column_privilege

```text
has_column_privilege(table, column, privilege)
has_column_privilege(user, table, column, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on every column. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_column_privilege('my_table', 'my_column', 'SELECT');
```

```text,no-check
true
```

## has_database_privilege

```text
has_database_privilege(database, privilege)
has_database_privilege(user, database, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the database `database`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_database_privilege('memory', 'CONNECT');
```

```text,no-check
true
```

## has_foreign_data_wrapper_privilege

```text
has_foreign_data_wrapper_privilege(fdw, privilege)
has_foreign_data_wrapper_privilege(user, fdw, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the foreign-data wrapper `fdw`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_foreign_data_wrapper_privilege('my_fdw', 'USAGE');
```

```text,no-check
true
```

## has_function_privilege

```text
has_function_privilege(function, privilege)
has_function_privilege(user, function, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the function `function`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_function_privilege('abs(integer)', 'EXECUTE');
```

```text,no-check
true
```

## has_language_privilege

```text
has_language_privilege(language, privilege)
has_language_privilege(user, language, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the language `language`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_language_privilege('sql', 'USAGE');
```

```text,no-check
true
```

## has_schema_privilege

```text
has_schema_privilege(schema, privilege)
has_schema_privilege(user, schema, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the schema `schema`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_schema_privilege('main', 'USAGE');
```

```text,no-check
true
```

## has_sequence_privilege

```text
has_sequence_privilege(sequence, privilege)
has_sequence_privilege(user, sequence, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the sequence `sequence`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_sequence_privilege('my_seq', 'USAGE');
```

```text,no-check
true
```

## has_server_privilege

```text
has_server_privilege(server, privilege)
has_server_privilege(user, server, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the foreign server `server`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_server_privilege('my_server', 'USAGE');
```

```text,no-check
true
```

## has_table_privilege

```text
has_table_privilege(table, privilege)
has_table_privilege(user, table, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the table `table`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_table_privilege('my_table', 'SELECT');
```

```text,no-check
true
```

```sql
SELECT has_table_privilege('pintaildb', 'my_table', 'SELECT');
```

```text,no-check
true
```

## has_tablespace_privilege

```text
has_tablespace_privilege(tablespace, privilege)
has_tablespace_privilege(user, tablespace, privilege)
```

Returns `true`: PintailDB has no privileges, so every user has every `privilege` on the tablespace `tablespace`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT has_tablespace_privilege('pg_default', 'CREATE');
```

```text,no-check
true
```

## inet_client_addr

```text
inet_client_addr()
```

Returns NULL in place of the client's address: PintailDB runs in-process, with no network connection. For PostgreSQL compatibility.

```sql
SELECT inet_client_addr();
```

```text,no-check
NULL
```

## inet_client_port

```text
inet_client_port()
```

Returns NULL in place of the client's port: PintailDB runs in-process, with no network connection. For PostgreSQL compatibility.

```sql
SELECT inet_client_port();
```

```text,no-check
NULL
```

## inet_server_addr

```text
inet_server_addr()
```

Returns NULL in place of the server's address: PintailDB runs in-process, with no network connection. For PostgreSQL compatibility.

```sql
SELECT inet_server_addr();
```

```text,no-check
NULL
```

## inet_server_port

```text
inet_server_port()
```

Returns NULL in place of the server's port: PintailDB runs in-process, with no network connection. For PostgreSQL compatibility.

```sql
SELECT inet_server_port();
```

```text,no-check
NULL
```

## map_to_pg_oid

```text
map_to_pg_oid(type_name)
```

Returns the PostgreSQL type OID for the internal type name `type_name` (such as `int` or `double`), or NULL when there is none. For PostgreSQL compatibility.

```sql
SELECT map_to_pg_oid('int');
```

```text,no-check
23
```

```sql
SELECT map_to_pg_oid('double');
```

```text,no-check
701
```

## map_type_id_to_pg_oid

```text
map_type_id_to_pg_oid(type_id)
```

Returns the PostgreSQL type OID for the internal type id `type_id`, or NULL when there is none. For PostgreSQL compatibility.

```sql
SELECT map_type_id_to_pg_oid(13);
```

```text,no-check
23
```

## obj_description

```text
obj_description(object_oid, catalog_name)
```

Returns NULL: PintailDB keeps no PostgreSQL-style object comments. For PostgreSQL compatibility.

```sql
SELECT obj_description(1234, 'pg_class');
```

```text,no-check
NULL
```

## pg_collation_is_visible

```text
pg_collation_is_visible(collation_oid)
```

Returns `true`: PintailDB treats every collation as visible in the search path, whatever `collation_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_collation_is_visible(1);
```

```text,no-check
true
```

## pg_conf_load_time

```text
pg_conf_load_time()
```

Returns the current timestamp, as PintailDB has no configuration file load time. For PostgreSQL compatibility.

```sql
SELECT pg_conf_load_time();
```

```text,no-check
2026-12-09 12:06:15.703649+00
```

## pg_conversion_is_visible

```text
pg_conversion_is_visible(conversion_oid)
```

Returns `true`: PintailDB treats every conversion as visible in the search path, whatever `conversion_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_conversion_is_visible(1);
```

```text,no-check
true
```

## pg_function_is_visible

```text
pg_function_is_visible(function_oid)
```

Returns `true`: PintailDB treats every function as visible in the search path, whatever `function_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_function_is_visible(1);
```

```text,no-check
true
```

## pg_get_constraintdef

```text
pg_get_constraintdef(constraint_oid)
pg_get_constraintdef(constraint_oid, pretty_bool)
```

Returns the definition of the constraint with the OID `constraint_oid`, as `pintaildb_constraints()` shows it, or NULL when there is none. `pretty_bool` is optional and ignored. For PostgreSQL compatibility.

```sql
SELECT pg_get_constraintdef(1);
```

```text,no-check
NULL
```

## pg_get_expr

```text
pg_get_expr(pg_node_tree, relation_oid)
```

Returns `pg_node_tree` unchanged; `relation_oid` is ignored. For PostgreSQL compatibility.

```sql
SELECT pg_get_expr('a + 1', 0);
```

```text,no-check
a + 1
```

## pg_get_viewdef

```text
pg_get_viewdef(oid)
```

Returns the SQL that defines the view with the OID `oid`, as `pintaildb_views()` shows it, or NULL when there is none. For PostgreSQL compatibility.

```sql
SELECT pg_get_viewdef(1);
```

```text,no-check
NULL
```

## pg_has_role

```text
pg_has_role(user, role, privilege)
pg_has_role(role, privilege)
```

Returns `true`: PintailDB has no roles, so every user has every `privilege` on every `role`. `user` is optional. For PostgreSQL compatibility.

```sql
SELECT pg_has_role('pintaildb', 'MEMBER');
```

```text,no-check
true
```

```sql
SELECT pg_has_role('pintaildb', 'pintaildb', 'MEMBER');
```

```text,no-check
true
```

## pg_is_other_temp_schema

```text
pg_is_other_temp_schema(schema_id)
```

Returns `false`: PintailDB has no temporary schemas of other sessions. For PostgreSQL compatibility.

```sql
SELECT pg_is_other_temp_schema(1);
```

```text,no-check
false
```

## pg_my_temp_schema

```text
pg_my_temp_schema()
```

Returns 0: PintailDB has no OID for the session's temporary schema. For PostgreSQL compatibility.

```sql
SELECT pg_my_temp_schema();
```

```text,no-check
0
```

## pg_opclass_is_visible

```text
pg_opclass_is_visible(opclass_oid)
```

Returns `true`: PintailDB treats every operator class as visible in the search path, whatever `opclass_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_opclass_is_visible(1);
```

```text,no-check
true
```

## pg_operator_is_visible

```text
pg_operator_is_visible(operator_oid)
```

Returns `true`: PintailDB treats every operator as visible in the search path, whatever `operator_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_operator_is_visible(1);
```

```text,no-check
true
```

## pg_opfamily_is_visible

```text
pg_opfamily_is_visible(opclass_oid)
```

Returns `true`: PintailDB treats every operator family as visible in the search path, whatever `opclass_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_opfamily_is_visible(1);
```

```text,no-check
true
```

## pg_postmaster_start_time

```text
pg_postmaster_start_time()
```

Returns the current timestamp, as PintailDB has no server start time. For PostgreSQL compatibility.

```sql
SELECT pg_postmaster_start_time();
```

```text,no-check
2026-12-09 12:06:15.995739+00
```

## pg_size_pretty

```text
pg_size_pretty(bytes)
```

Converts `bytes` to a human-readable size in powers of 2 (KiB, MiB, GiB, ...), the same as `format_bytes`. For PostgreSQL compatibility.

```sql
SELECT pg_size_pretty(16000);
```

```text,no-check
15.6 KiB
```

```sql
SELECT pg_size_pretty(1073741824);
```

```text,no-check
1.0 GiB
```

## pg_sleep

```text
pg_sleep(seconds)
```

Sleeps for `seconds` (fractions allowed) and returns NULL. For PostgreSQL compatibility.

```sql
SELECT pg_sleep(0.1);
```

```text,no-check
NULL
```

## pg_table_is_visible

```text
pg_table_is_visible(table_oid)
```

Returns `true`: PintailDB treats every table as visible in the search path, whatever `table_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_table_is_visible(1);
```

```text,no-check
true
```

## pg_ts_config_is_visible

```text
pg_ts_config_is_visible(config_oid)
```

Returns `true`: PintailDB treats every text search configuration as visible in the search path, whatever `config_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_ts_config_is_visible(1);
```

```text,no-check
true
```

## pg_ts_dict_is_visible

```text
pg_ts_dict_is_visible(dict_oid)
```

Returns `true`: PintailDB treats every text search dictionary as visible in the search path, whatever `dict_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_ts_dict_is_visible(1);
```

```text,no-check
true
```

## pg_ts_parser_is_visible

```text
pg_ts_parser_is_visible(parser_oid)
```

Returns `true`: PintailDB treats every text search parser as visible in the search path, whatever `parser_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_ts_parser_is_visible(1);
```

```text,no-check
true
```

## pg_ts_template_is_visible

```text
pg_ts_template_is_visible(template_oid)
```

Returns `true`: PintailDB treats every text search template as visible in the search path, whatever `template_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_ts_template_is_visible(1);
```

```text,no-check
true
```

## pg_type_is_visible

```text
pg_type_is_visible(type_oid)
```

Returns `true`: PintailDB treats every type as visible in the search path, whatever `type_oid` is. For PostgreSQL compatibility.

```sql
SELECT pg_type_is_visible(23);
```

```text,no-check
true
```

## pg_typeof

```text
pg_typeof(expression)
```

Returns the name of the type of `expression` in lower case, as `typeof` does. For PostgreSQL compatibility.

```sql
SELECT pg_typeof(42);
```

```text,no-check
integer
```

```sql
SELECT pg_typeof([1, 2]);
```

```text,no-check
integer[]
```

## shobj_description

```text
shobj_description(object_oid, catalog_name)
```

Returns NULL: PintailDB keeps no comments on shared objects. For PostgreSQL compatibility.

```sql
SELECT shobj_description(1, 'pg_database');
```

```text,no-check
NULL
```
