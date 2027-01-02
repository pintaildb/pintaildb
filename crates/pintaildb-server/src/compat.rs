//! What Postgres clients ask of a Postgres server that PintailDB doesn't have: the catalog functions and tables that
//! `psql`'s `\d` commands, drivers and BI tools query, and the session settings they `SET` and `SHOW`.
//!
//! None of this is the C++ baseline's: the C++ baseline has `pg_catalog` views but not `pg_get_userbyid`, `pg_roles` or the newer columns
//! of `pg_database`, and no `application_name`. So it lives in the server, not the engine:
//! - [`SETUP`] makes TEMP macros in each session: functions, and table macros in place of the tables. TEMP keeps them
//!   out of the database, and macros keep them out of `pg_class` and `\dv`.
//! - [`translate`] rewrites a statement to use them (`pg_catalog.pg_roles` → `pg_roles()`), drops what PintailDB
//!   can't parse (`COLLATE pg_catalog.default`, `OPERATOR(pg_catalog.~)`), and answers `SET` and `SHOW` of the
//!   settings only Postgres has.
//!
//! The rewrite works on tokens, so text in strings, quoted names and comments is never touched.

use std::borrow::Cow;
use std::collections::HashMap;

/// The Postgres version clients are told (`server_version`, `version()`); what PintailDB is goes after it.
pub const POSTGRES_VERSION: &str = "16.0";

/// The TEMP macros of a session. The arguments of a macro are put into its text as the client wrote them, so a table in
/// a macro that takes arguments needs an alias no client uses: with `c`, a client's `c.table_name` would mean it.
pub const SETUP: &str = r#"
CREATE OR REPLACE TEMP MACRO pg_get_userbyid(role_oid) AS 'pintaildb';
CREATE OR REPLACE TEMP MACRO pg_encoding_to_char(encoding) AS 'UTF8';
CREATE OR REPLACE TEMP MACRO pg_char_to_encoding(name) AS 6;
CREATE OR REPLACE TEMP MACRO pg_get_function_result(func_oid) AS
    (SELECT f.return_type FROM pintaildb_functions() f WHERE f.function_oid = func_oid LIMIT 1);
CREATE OR REPLACE TEMP MACRO pg_get_function_arguments(func_oid) AS
    (SELECT array_to_string(f.parameter_types, ', ') FROM pintaildb_functions() f WHERE f.function_oid = func_oid LIMIT 1);
CREATE OR REPLACE TEMP MACRO pg_get_function_identity_arguments(func_oid) AS
    (SELECT array_to_string(f.parameter_types, ', ') FROM pintaildb_functions() f WHERE f.function_oid = func_oid LIMIT 1);
CREATE OR REPLACE TEMP MACRO pg_get_expr(expression, relation) AS pg_catalog.pg_get_expr(expression, relation),
    (expression, relation, pretty) AS pg_catalog.pg_get_expr(expression, relation);
CREATE OR REPLACE TEMP MACRO quote_ident(ident) AS
    CASE WHEN regexp_full_match(ident, '[a-z_][a-z0-9_$]*') THEN ident ELSE '"' || replace(ident, '"', '""') || '"' END;
CREATE OR REPLACE TEMP MACRO parse_ident(ident) AS
    list_transform(regexp_extract_all(ident, '"(?:[^"]|"")*"|[^."]+'), lambda pintail_x:
        CASE WHEN pintail_x LIKE '"%' THEN replace(pintail_x[2:-2], '""', '"') ELSE lower(trim(pintail_x)) END);
CREATE OR REPLACE TEMP MACRO pintail_indexes() AS TABLE
    SELECT index_oid AS oid, table_oid, schema_oid, index_name, is_unique, is_primary, expressions::VARCHAR[] AS parts,
        NULL::INTEGER[] AS positions, sql
    FROM pintaildb_indexes()
    UNION ALL
    -- Postgres has an index for each primary key and unique constraint
    SELECT table_oid * 1000000 + constraint_index, table_oid, schema_oid, constraint_name, true,
        constraint_type = 'PRIMARY KEY', constraint_column_names,
        list_transform(constraint_column_indexes, lambda pintail_x: (pintail_x + 1)::INTEGER),
        'CREATE UNIQUE INDEX ' || quote_ident(constraint_name) || ' ON ' || quote_ident(table_name) || ' USING art ('
            || array_to_string(list_transform(constraint_column_names, lambda pintail_x: quote_ident(pintail_x)), ', ') || ')'
    FROM pintaildb_constraints() WHERE constraint_type IN ('PRIMARY KEY', 'UNIQUE');
CREATE OR REPLACE TEMP MACRO pg_get_indexdef(idx_oid) AS
        (SELECT pintail_i.sql FROM pintail_indexes() pintail_i WHERE pintail_i.oid = idx_oid),
    (idx_oid, column_no, pretty) AS
        (SELECT CASE WHEN column_no = 0 THEN pintail_i.sql
                WHEN pintail_i.parts[column_no] LIKE '(%' THEN pintail_i.parts[column_no]
                ELSE quote_ident(pintail_i.parts[column_no]) END
            FROM pintail_indexes() pintail_i WHERE pintail_i.oid = idx_oid);
CREATE OR REPLACE TEMP MACRO pg_regclass(rel_name) AS
    coalesce(TRY_CAST(rel_name AS BIGINT), (SELECT c.oid FROM pg_catalog.pg_class c
        WHERE c.relname = trim(regexp_extract(rel_name, '([^.]+)$', 1), '"')
        -- that of the connected database, where an attached one has the name too
        ORDER BY c.relnamespace IN (SELECT n.oid FROM pg_catalog.pg_namespace n) DESC LIMIT 1));
CREATE OR REPLACE TEMP MACRO pg_regclass_in_schema(rel_name) AS
    (SELECT min(pintail_r.oid) FROM (
            SELECT database_name, schema_name, table_name, table_oid AS oid FROM pintaildb_tables()
            UNION ALL SELECT database_name, schema_name, view_name, view_oid FROM pintaildb_views()) pintail_r
        WHERE pintail_r.database_name = pg_catalog.current_database()
            AND quote_ident(pintail_r.schema_name) || '.' || quote_ident(pintail_r.table_name) = rel_name);
CREATE OR REPLACE TEMP MACRO pg_format_value(kind, value) AS
    CASE kind WHEN '%I' THEN quote_ident(value::VARCHAR)
        WHEN '%L' THEN coalesce('''' || replace(value::VARCHAR, '''', '''''') || '''', 'NULL')
        ELSE coalesce(value::VARCHAR, '') END;
CREATE OR REPLACE TEMP MACRO pg_format(pattern, a) AS
        string_split_regex(pattern, '%[sIL]')[1] || pg_format_value(regexp_extract_all(pattern, '%[sIL]')[1], a)
        || coalesce(string_split_regex(pattern, '%[sIL]')[2], ''),
    (pattern, a, b) AS
        string_split_regex(pattern, '%[sIL]')[1] || pg_format_value(regexp_extract_all(pattern, '%[sIL]')[1], a)
        || coalesce(string_split_regex(pattern, '%[sIL]')[2], '')
        || pg_format_value(regexp_extract_all(pattern, '%[sIL]')[2], b)
        || coalesce(string_split_regex(pattern, '%[sIL]')[3], '');
CREATE OR REPLACE TEMP MACRO col_description(relation, column_no) AS
    (SELECT min(pintail_c.comment) FROM pintaildb_columns() pintail_c
        WHERE pintail_c.comment IS NOT NULL AND pintail_c.table_oid = relation AND pintail_c.column_index = column_no);
CREATE OR REPLACE TEMP MACRO pg_column_type(data_type) AS
    CASE WHEN data_type LIKE '%]' THEN 'list' -- not text: a client would use text functions on it
        WHEN data_type LIKE 'STRUCT(%' OR data_type LIKE 'MAP(%' OR data_type LIKE 'UNION(%'
            THEN lower(regexp_extract(data_type, '^[A-Z]+'))
        WHEN data_type LIKE 'DECIMAL%' OR data_type IN ('UBIGINT', 'HUGEINT', 'UHUGEINT') THEN 'numeric'
        WHEN data_type IN ('TINYINT', 'SMALLINT', 'UTINYINT') THEN 'int2'
        WHEN data_type IN ('INTEGER', 'USMALLINT') THEN 'int4'
        WHEN data_type IN ('BIGINT', 'UINTEGER') THEN 'int8'
        WHEN data_type = 'BOOLEAN' THEN 'bool'
        WHEN data_type = 'FLOAT' THEN 'float4'
        WHEN data_type = 'DOUBLE' THEN 'float8'
        WHEN data_type = 'BLOB' THEN 'bytea'
        WHEN data_type = 'TIMESTAMP WITH TIME ZONE' THEN 'timestamptz'
        WHEN data_type IN ('TIMESTAMP', 'TIMESTAMP_S', 'TIMESTAMP_MS', 'TIMESTAMP_NS') THEN 'timestamp'
        WHEN data_type IN ('VARCHAR', 'DATE', 'TIME', 'INTERVAL', 'UUID') THEN lower(data_type)
        ELSE 'text' END;
CREATE OR REPLACE TEMP MACRO pg_type_oid(data_type) AS
    CASE WHEN data_type IS NULL OR data_type LIKE 'ANY%' OR data_type = 'T' THEN 2283
        ELSE CASE pg_column_type(data_type) WHEN 'bool' THEN 16 WHEN 'bytea' THEN 17 WHEN 'int8' THEN 20 WHEN 'int2' THEN 21
            WHEN 'int4' THEN 23 WHEN 'float4' THEN 700 WHEN 'float8' THEN 701 WHEN 'varchar' THEN 1043 WHEN 'date' THEN 1082
            WHEN 'time' THEN 1083 WHEN 'timestamp' THEN 1114 WHEN 'timestamptz' THEN 1184 WHEN 'interval' THEN 1186
            WHEN 'numeric' THEN 1700 WHEN 'uuid' THEN 2950 ELSE 25 END END;
CREATE OR REPLACE TEMP MACRO format_type(type_oid, typemod) AS
    CASE type_oid WHEN 19 THEN 'name' WHEN 25 THEN 'text' WHEN 2283 THEN 'anyelement'
        ELSE pg_catalog.format_type(type_oid, typemod) END;
CREATE OR REPLACE TEMP MACRO pg_partition_ancestors(relation) AS NULL::BIGINT;
CREATE OR REPLACE TEMP MACRO pg_get_triggerdef(trigger_oid) AS NULL, (trigger_oid, pretty) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_get_viewdef(view_oid) AS
        regexp_replace(pg_catalog.pg_get_viewdef(view_oid), '^\s*CREATE\s+.*?\bVIEW\s+.*?\s+AS\s+', '', 'is'),
    (view_oid, pretty) AS
        regexp_replace(pg_catalog.pg_get_viewdef(view_oid), '^\s*CREATE\s+.*?\bVIEW\s+.*?\s+AS\s+', '', 'is');
CREATE OR REPLACE TEMP MACRO array_upper(arr, dimension) AS CASE WHEN dimension = 1 AND len(arr) > 0 THEN len(arr) END;
CREATE OR REPLACE TEMP MACRO array_lower(arr, dimension) AS CASE WHEN dimension = 1 AND len(arr) > 0 THEN 1 END;
CREATE OR REPLACE TEMP MACRO array_remove(arr, element) AS list_filter(arr, lambda pintail_x: pintail_x IS DISTINCT FROM element);
CREATE OR REPLACE TEMP MACRO _pg_expandarray(arr) AS
    unnest(list_transform(range(1, len(arr) + 1), lambda pintail_i: {'x': arr[pintail_i], 'n': pintail_i}));
CREATE OR REPLACE TEMP MACRO pg_stat_get_numscans(relation) AS 0;
CREATE OR REPLACE TEMP MACRO pg_regtype(type_name) AS
    coalesce(TRY_CAST(type_name AS BIGINT), (SELECT t.oid FROM pg_catalog.pg_type t
        WHERE t.typname = trim(regexp_extract(type_name, '([^.]+)$', 1), '"') LIMIT 1));
CREATE OR REPLACE TEMP MACRO pg_get_ruledef(rule_oid) AS NULL, (rule_oid, pretty) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_get_functiondef(func_oid) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_get_partition_constraintdef(table_oid) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_relation_is_publishable(table_oid) AS false;
CREATE OR REPLACE TEMP MACRO pg_statistics_obj_is_visible(statistics_oid) AS true;
CREATE OR REPLACE TEMP MACRO pg_describe_object(class_oid, object_oid, sub_id) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_tablespace_size(tablespace) AS 0;
CREATE OR REPLACE TEMP MACRO pg_get_statisticsobjdef_columns(statistics_oid) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_get_partkeydef(table_oid) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_get_serial_sequence(table_name, column_name) AS NULL;
CREATE OR REPLACE TEMP MACRO pg_tablespace_location(tablespace_oid) AS '';
CREATE OR REPLACE TEMP MACRO pg_total_relation_size(table_oid) AS 0;
CREATE OR REPLACE TEMP MACRO pg_relation_size(table_oid) AS 0;
CREATE OR REPLACE TEMP MACRO pg_table_size(table_oid) AS 0;
CREATE OR REPLACE TEMP MACRO pg_database_size(database_name) AS 0;
CREATE OR REPLACE TEMP MACRO pg_backend_pid() AS 0;
CREATE OR REPLACE TEMP MACRO pg_is_in_recovery() AS false;
CREATE OR REPLACE TEMP MACRO pg_client_database() AS __DATABASE__;
CREATE OR REPLACE TEMP MACRO pg_postgres_version() AS
    '__VERSION__';
CREATE OR REPLACE TEMP MACRO pg_roles() AS TABLE
    SELECT 10::BIGINT AS oid, 'pintaildb' AS rolname, true AS rolsuper, true AS rolinherit, true AS rolcreaterole,
        true AS rolcreatedb, true AS rolcanlogin, false AS rolreplication, -1 AS rolconnlimit,
        '********' AS rolpassword, NULL::TIMESTAMPTZ AS rolvaliduntil, true AS rolbypassrls, NULL::VARCHAR[] AS rolconfig;
CREATE OR REPLACE TEMP MACRO pg_user() AS TABLE
    SELECT 'pintaildb' AS usename, 10::BIGINT AS usesysid, true AS usecreatedb, true AS usesuper, false AS userepl,
        true AS usebypassrls, '********' AS passwd, NULL::TIMESTAMPTZ AS valuntil, NULL::VARCHAR[] AS useconfig;
CREATE OR REPLACE TEMP MACRO pg_database() AS TABLE
    SELECT d.oid, CASE WHEN d.datname = pg_catalog.current_database() THEN pg_client_database() ELSE d.datname END AS datname,
        10::BIGINT AS datdba, 6 AS encoding, 'c' AS datlocprovider, d.datistemplate,
        d.datallowconn, -1 AS datconnlimit, 0::BIGINT AS datfrozenxid, 0::BIGINT AS datminmxid,
        0::BIGINT AS dattablespace, 'C' AS datcollate, 'C' AS datctype, NULL::VARCHAR AS daticulocale,
        NULL::VARCHAR AS datlocale, NULL::VARCHAR AS daticurules, NULL::VARCHAR AS datcollversion,
        NULL::VARCHAR[] AS datacl
    FROM pg_catalog.pg_database d
    WHERE d.datname NOT IN ('system', 'temp');
CREATE OR REPLACE TEMP MACRO pg_class() AS TABLE
    SELECT * REPLACE (CASE WHEN relkind = 'i' THEN relam END AS relam, coalesce(nullif(relreplident, ''), 'd') AS relreplident),
        false AS relforcerowsecurity
    FROM pg_catalog.pg_class
    UNION ALL BY NAME
    SELECT table_oid * 1000000 + constraint_index AS oid, constraint_name AS relname, schema_oid AS relnamespace,
        0 AS reltype, 0 AS reloftype, 0 AS relowner, 0 AS relam, 0 AS relfilenode, 0 AS reltablespace, 0 AS relpages,
        0 AS reltuples, 0 AS relallvisible, 0 AS reltoastrelid, false AS relhasindex, false AS relisshared,
        'p' AS relpersistence, 'i' AS relkind, len(constraint_column_names) AS relnatts, 0 AS relchecks,
        false AS relhasrules, false AS relhastriggers, false AS relhassubclass, false AS relrowsecurity,
        true AS relispopulated, 'd' AS relreplident, false AS relispartition, false AS relforcerowsecurity
    FROM pintaildb_constraints() WHERE constraint_type IN ('PRIMARY KEY', 'UNIQUE');
CREATE OR REPLACE TEMP MACRO pg_namespace() AS TABLE
    SELECT * FROM pg_catalog.pg_namespace
    UNION ALL BY NAME
    SELECT 4294960000 AS oid, 'pg_catalog' AS nspname, 0 AS nspowner;
CREATE OR REPLACE TEMP MACRO pg_type() AS TABLE
    SELECT * REPLACE (CASE WHEN typtype = 'e' THEN typnamespace ELSE 4294960000 END AS typnamespace, 0 AS typrelid,
        0 AS typbasetype, false AS typnotnull, -1 AS typtypmod, ',' AS typdelim, 0 AS typelem, 0 AS typarray)
    FROM pg_catalog.pg_type WHERE oid IS NOT NULL
    UNION ALL BY NAME
    -- the types Postgres doesn't have, by the numbers pg_attribute and format_type have for them
    SELECT DISTINCT type_oid + 16384 AS oid, lower(logical_type) AS typname, 4294960000 AS typnamespace, 0 AS typowner,
        coalesce(type_size, -1) AS typlen, 'b' AS typtype, 'U' AS typcategory, true AS typisdefined, 0 AS typrelid,
        0 AS typbasetype, false AS typnotnull, -1 AS typtypmod, ',' AS typdelim, 0 AS typelem, 0 AS typarray
    FROM pintaildb_types() WHERE internal AND type_oid IS NOT NULL AND map_type_id_to_pg_oid(type_oid) IS NULL
    UNION ALL BY NAME
    SELECT unnest([19, 25, 2283]) AS oid, unnest(['name', 'text', 'anyelement']) AS typname, 4294960000 AS typnamespace,
        0 AS typowner, unnest([64, -1, 4]) AS typlen, unnest(['b', 'b', 'p']) AS typtype, unnest(['S', 'S', 'P']) AS typcategory,
        true AS typisdefined, 0 AS typrelid, 0 AS typbasetype, false AS typnotnull, -1 AS typtypmod, ',' AS typdelim,
        0 AS typelem, 0 AS typarray;
CREATE OR REPLACE TEMP MACRO pg_proc() AS TABLE
    SELECT * REPLACE (
        CASE WHEN pronamespace IN (SELECT oid FROM pg_catalog.pg_namespace) THEN pronamespace ELSE 4294960000 END AS pronamespace,
        pg_type_oid(prorettype) AS prorettype,
        array_to_string(list_transform(proargtypes, lambda pintail_x: pg_type_oid(pintail_x)), ' ') AS proargtypes,
        -- an array as Postgres writes it
        '{' || array_to_string(list_transform(proargnames,
            lambda pintail_x: '"' || replace(pintail_x, '"', '') || '"'), ',') || '}' AS proargnames)
    FROM pg_catalog.pg_proc;
CREATE OR REPLACE TEMP MACRO pg_attribute() AS TABLE
    SELECT * REPLACE (coalesce(nullif(attstorage, ''), 'p') AS attstorage, NULL::INTEGER AS attstattarget)
    FROM pg_catalog.pg_attribute;
CREATE OR REPLACE TEMP MACRO pg_settings() AS TABLE
    WITH known AS (
        SELECT name, setting, short_desc, vartype FROM pg_catalog.pg_settings
        UNION ALL
        SELECT name, setting, NULL, 'string' FROM (VALUES __SETTINGS__) postgres(name, setting)
        WHERE name NOT IN (SELECT lower(name) FROM pg_catalog.pg_settings))
    SELECT s.name, s.setting, NULL::VARCHAR AS unit, NULL::VARCHAR AS category, s.short_desc, NULL::VARCHAR AS extra_desc,
        'user' AS context, s.vartype, 'default' AS source, NULL::VARCHAR AS min_val, NULL::VARCHAR AS max_val,
        NULL::VARCHAR[] AS enumvals, s.setting AS boot_val, s.setting AS reset_val, NULL::VARCHAR AS sourcefile,
        NULL::INTEGER AS sourceline, false AS pending_restart
    FROM known s;
CREATE OR REPLACE TEMP MACRO pg_get_keywords() AS TABLE
    SELECT keyword_name AS word,
        CASE keyword_category WHEN 'reserved' THEN 'R' WHEN 'unreserved' THEN 'U' WHEN 'column_name' THEN 'C' ELSE 'T' END AS catcode,
        keyword_category <> 'reserved' AS barelabel,
        replace(keyword_category, '_', ' ') AS catdesc,
        CASE WHEN keyword_category <> 'reserved' THEN 'can be bare label' ELSE 'requires AS' END AS baredesc
    FROM pintaildb_keywords();
CREATE OR REPLACE TEMP MACRO pg_index() AS TABLE
    SELECT i.oid AS indexrelid, i.table_oid AS indrelid, len(i.parts) AS indnatts, len(i.parts) AS indnkeyatts,
        i.is_unique AS indisunique, i.is_primary AS indisprimary, false AS indisexclusion, true AS indimmediate,
        false AS indisclustered, true AS indisvalid, false AS indcheckxmin, true AS indisready, true AS indislive,
        false AS indisreplident, coalesce(i.positions, list_transform(i.parts,
            lambda pintail_x: coalesce(list_position(c.names, lower(pintail_x)), 0)::INTEGER)) AS indkey,
        list_transform(i.parts, lambda pintail_x: 0::BIGINT) AS indcollation,
        list_transform(i.parts, lambda pintail_x: 0::BIGINT) AS indclass,
        list_transform(i.parts, lambda pintail_x: 0) AS indoption,
        nullif(array_to_string(list_filter(i.parts, lambda pintail_x: pintail_x LIKE '(%'), ', '), '') AS indexprs,
        NULL::VARCHAR AS indpred, false AS indnullsnotdistinct
    FROM pintail_indexes() i
    -- (pintaildb_columns() would read every column of every table)
    LEFT JOIN (SELECT x.index_oid, list_transform(t.column_names, lambda pintail_x: lower(pintail_x)) AS names
        FROM pintaildb_indexes() x JOIN (SHOW ALL TABLES) t
            ON t.database = x.database_name AND t.schema = x.schema_name AND t.name = x.table_name) c ON c.index_oid = i.oid;
CREATE OR REPLACE TEMP MACRO pg_constraint() AS TABLE
    WITH known AS (
        SELECT *, table_oid * 1000000 + constraint_index AS oid, constraint_type IN ('PRIMARY KEY', 'UNIQUE') AS is_key,
            list_transform(constraint_column_names, lambda pintail_x: lower(pintail_x)) AS names,
            list_transform(referenced_column_names, lambda pintail_x: lower(pintail_x)) AS referenced_names
        FROM pintaildb_constraints()),
    -- A foreign key references the columns of a primary key or a unique constraint, which stands in the same partition.
    -- (a join of the constraints with themselves takes several times as long to plan)
    r AS (
        SELECT *, min(table_oid) FILTER (is_key) OVER same AS key_table, min(oid) FILTER (is_key) OVER same AS key_oid,
            arg_min({'names': names, 'indexes': constraint_column_indexes}, oid) FILTER (is_key) OVER same AS key_columns
        FROM known
        WINDOW same AS (PARTITION BY database_oid, schema_oid,
            lower(CASE WHEN constraint_type = 'FOREIGN KEY' THEN referenced_table ELSE table_name END),
            list_sort(CASE WHEN constraint_type = 'FOREIGN KEY' THEN referenced_names ELSE names END))),
    k AS (
        SELECT *, CASE WHEN constraint_type = 'FOREIGN KEY' THEN key_table END AS confrelid,
            CASE WHEN constraint_type = 'FOREIGN KEY' THEN key_oid END AS conindid,
            CASE WHEN constraint_type = 'FOREIGN KEY' THEN list_transform(referenced_names,
                lambda pintail_x: key_columns.indexes[list_position(key_columns.names, pintail_x)] + 1) END AS confkey
        FROM r)
    SELECT k.oid, k.constraint_name AS conname, k.schema_oid AS connamespace,
        CASE k.constraint_type WHEN 'CHECK' THEN 'c' WHEN 'UNIQUE' THEN 'u' WHEN 'PRIMARY KEY' THEN 'p'
            WHEN 'FOREIGN KEY' THEN 'f' ELSE 'x' END AS contype,
        k.constraint_check_mode = 'DEFERRED' AS condeferrable, k.constraint_check_mode = 'DEFERRED' AS condeferred,
        true AS convalidated, k.table_oid AS conrelid, 0 AS contypid,
        CASE WHEN k.constraint_type IN ('PRIMARY KEY', 'UNIQUE') THEN k.oid ELSE coalesce(k.conindid, 0) END AS conindid, 0 AS conparentid,
        coalesce(k.confrelid, 0) AS confrelid, CASE WHEN k.constraint_type = 'FOREIGN KEY' THEN 'a' END AS confupdtype,
        CASE WHEN k.constraint_type = 'FOREIGN KEY' THEN 'a' END AS confdeltype,
        CASE WHEN k.constraint_type = 'FOREIGN KEY' THEN 's' END AS confmatchtype,
        true AS conislocal, 0 AS coninhcount, false AS connoinherit,
        list_transform(k.constraint_column_indexes, lambda pintail_x: pintail_x + 1) AS conkey, k.confkey,
        NULL AS conpfeqop, NULL AS conppeqop, NULL AS conffeqop, NULL AS conexclop, k.expression AS conbin
    FROM k;
CREATE OR REPLACE TEMP MACRO pg_description() AS TABLE
    SELECT * REPLACE (pg_regclass('pg_class') AS classoid) FROM pg_catalog.pg_description WHERE description IS NOT NULL;
CREATE OR REPLACE TEMP MACRO pg_stat_user_tables() AS TABLE
    SELECT t.table_oid AS relid, t.schema_name AS schemaname, t.table_name AS relname, 0::BIGINT AS seq_scan,
        0::BIGINT AS seq_tup_read, 0::BIGINT AS idx_scan, 0::BIGINT AS idx_tup_fetch, 0::BIGINT AS n_tup_ins,
        0::BIGINT AS n_tup_upd, 0::BIGINT AS n_tup_del, t.estimated_size::BIGINT AS n_live_tup, 0::BIGINT AS n_dead_tup,
        NULL::TIMESTAMPTZ AS last_vacuum, NULL::TIMESTAMPTZ AS last_autovacuum, NULL::TIMESTAMPTZ AS last_analyze,
        NULL::TIMESTAMPTZ AS last_autoanalyze
    FROM pintaildb_tables() t WHERE NOT t.internal AND t.database_name = pg_catalog.current_database();
CREATE OR REPLACE TEMP MACRO information_schema_columns() AS TABLE
    SELECT * REPLACE ('pg_catalog' AS udt_schema, pg_column_type(data_type) AS udt_name, 'NO' AS is_identity)
    FROM information_schema.columns WHERE table_catalog IN (pg_catalog.current_database(), 'temp', 'system');
CREATE OR REPLACE TEMP MACRO information_schema_postgres_columns() AS TABLE
    SELECT * REPLACE (CASE udt_name WHEN 'bool' THEN 'boolean' WHEN 'int2' THEN 'smallint' WHEN 'int4' THEN 'integer'
        WHEN 'int8' THEN 'bigint' WHEN 'float4' THEN 'real' WHEN 'float8' THEN 'double precision'
        WHEN 'varchar' THEN 'character varying' WHEN 'time' THEN 'time without time zone'
        WHEN 'timestamp' THEN 'timestamp without time zone' WHEN 'timestamptz' THEN 'timestamp with time zone'
        ELSE udt_name END AS data_type)
    FROM information_schema_columns();
CREATE OR REPLACE TEMP MACRO pg_stat_activity() AS TABLE
    SELECT NULL::BIGINT AS datid, NULL::VARCHAR AS datname, NULL::INTEGER AS pid, NULL::VARCHAR AS usename,
        NULL::VARCHAR AS application_name, NULL::VARCHAR AS state, NULL::VARCHAR AS query
    WHERE false;
"#;

/// The tables of [`SETUP`], as table macros: a reference to one becomes a call.
const TABLES: &[&str] = &[
    "pg_roles",
    "pg_user",
    "pg_database",
    "pg_class",
    "pg_attribute",
    "pg_index",
    "pg_namespace",
    "pg_proc",
    "pg_settings",
    "pg_type",
    "pg_constraint",
    "pg_description",
    "pg_stat_activity",
    "pg_stat_user_tables",
];

/// The views of `information_schema` besides `columns`, each with its column that names the database. PintailDB lists every
/// attached database there, and Postgres only the connected one: its clients don't look at that column, and would take
/// two tables of the same name for one. The session's temporary tables are in the database `temp`.
const INFORMATION_SCHEMA: &[(&str, &str)] = &[
    ("check_constraints", "constraint_catalog"),
    ("constraint_column_usage", "table_catalog"),
    ("constraint_table_usage", "table_catalog"),
    ("key_column_usage", "table_catalog"),
    ("referential_constraints", "constraint_catalog"),
    ("schemata", "catalog_name"),
    ("table_constraints", "table_catalog"),
    ("tables", "table_catalog"),
    ("views", "table_catalog"),
];

/// The catalog tables PintailDB has nothing for, with their Postgres columns: each is an empty table macro, so the
/// queries that join them still bind. OIDs are BIGINT, `name` and `text` VARCHAR.
const EMPTY_TABLES: &[(&str, &str)] = &[
    (
        "pg_policy",
        "oid BIGINT, polname VARCHAR, polrelid BIGINT, polcmd VARCHAR, polpermissive BOOLEAN, polroles BIGINT[], polqual VARCHAR, polwithcheck VARCHAR",
    ),
    (
        "pg_extension",
        "oid BIGINT, extname VARCHAR, extowner BIGINT, extnamespace BIGINT, extrelocatable BOOLEAN, extversion VARCHAR, extconfig BIGINT[], extcondition VARCHAR[]",
    ),
    (
        "pg_available_extensions",
        "name VARCHAR, default_version VARCHAR, installed_version VARCHAR, comment VARCHAR",
    ),
    (
        "pg_available_extension_versions",
        "name VARCHAR, version VARCHAR, installed BOOLEAN, superuser BOOLEAN, trusted BOOLEAN, relocatable BOOLEAN, schema VARCHAR, requires VARCHAR[], comment VARCHAR",
    ),
    (
        "pg_statistic_ext",
        "oid BIGINT, stxrelid BIGINT, stxname VARCHAR, stxnamespace BIGINT, stxowner BIGINT, stxstattarget INTEGER, stxkeys SMALLINT[], stxkind VARCHAR[], stxexprs VARCHAR",
    ),
    (
        "pg_publication",
        "oid BIGINT, pubname VARCHAR, pubowner BIGINT, puballtables BOOLEAN, pubinsert BOOLEAN, pubupdate BOOLEAN, pubdelete BOOLEAN, pubtruncate BOOLEAN, pubviaroot BOOLEAN",
    ),
    (
        "pg_publication_rel",
        "oid BIGINT, prpubid BIGINT, prrelid BIGINT, prqual VARCHAR, prattrs SMALLINT[]",
    ),
    ("pg_publication_namespace", "oid BIGINT, pnpubid BIGINT, pnnspid BIGINT"),
    (
        "pg_subscription",
        "oid BIGINT, subdbid BIGINT, subname VARCHAR, subowner BIGINT, subenabled BOOLEAN, subbinary BOOLEAN, substream VARCHAR, subconninfo VARCHAR, subslotname VARCHAR, subsynccommit VARCHAR, subpublications VARCHAR[]",
    ),
    (
        "pg_inherits",
        "inhrelid BIGINT, inhparent BIGINT, inhseqno INTEGER, inhdetachpending BOOLEAN",
    ),
    (
        "pg_trigger",
        "oid BIGINT, tgrelid BIGINT, tgparentid BIGINT, tgname VARCHAR, tgfoid BIGINT, tgtype SMALLINT, tgenabled VARCHAR, tgisinternal BOOLEAN, tgconstrrelid BIGINT, tgconstrindid BIGINT, tgconstraint BIGINT, tgdeferrable BOOLEAN, tginitdeferred BOOLEAN, tgnargs SMALLINT, tgattr SMALLINT[], tgargs BLOB, tgqual VARCHAR, tgoldtable VARCHAR, tgnewtable VARCHAR",
    ),
    (
        "pg_event_trigger",
        "oid BIGINT, evtname VARCHAR, evtevent VARCHAR, evtowner BIGINT, evtfoid BIGINT, evtenabled VARCHAR, evttags VARCHAR[]",
    ),
    (
        "pg_rewrite",
        "oid BIGINT, rulename VARCHAR, ev_class BIGINT, ev_type VARCHAR, ev_enabled VARCHAR, is_instead BOOLEAN, ev_qual VARCHAR, ev_action VARCHAR",
    ),
    (
        "pg_matviews",
        "schemaname VARCHAR, matviewname VARCHAR, matviewowner VARCHAR, tablespace VARCHAR, hasindexes BOOLEAN, ispopulated BOOLEAN, definition VARCHAR",
    ),
    (
        "pg_rules",
        "schemaname VARCHAR, tablename VARCHAR, rulename VARCHAR, definition VARCHAR",
    ),
    (
        "pg_foreign_table",
        "ftrelid BIGINT, ftserver BIGINT, ftoptions VARCHAR[]",
    ),
    (
        "pg_foreign_server",
        "oid BIGINT, srvname VARCHAR, srvowner BIGINT, srvfdw BIGINT, srvtype VARCHAR, srvversion VARCHAR, srvacl VARCHAR[], srvoptions VARCHAR[]",
    ),
    (
        "pg_foreign_data_wrapper",
        "oid BIGINT, fdwname VARCHAR, fdwowner BIGINT, fdwhandler BIGINT, fdwvalidator BIGINT, fdwacl VARCHAR[], fdwoptions VARCHAR[]",
    ),
    (
        "pg_user_mappings",
        "umid BIGINT, srvid BIGINT, srvname VARCHAR, umuser BIGINT, usename VARCHAR, umoptions VARCHAR[]",
    ),
    (
        "pg_auth_members",
        "oid BIGINT, roleid BIGINT, member BIGINT, grantor BIGINT, admin_option BOOLEAN, inherit_option BOOLEAN, set_option BOOLEAN",
    ),
    (
        "pg_db_role_setting",
        "setdatabase BIGINT, setrole BIGINT, setconfig VARCHAR[]",
    ),
    (
        "pg_default_acl",
        "oid BIGINT, defaclrole BIGINT, defaclnamespace BIGINT, defaclobjtype VARCHAR, defaclacl VARCHAR[]",
    ),
    (
        "pg_language",
        "oid BIGINT, lanname VARCHAR, lanowner BIGINT, lanispl BOOLEAN, lanpltrusted BOOLEAN, lanplcallfoid BIGINT, laninline BIGINT, lanvalidator BIGINT, lanacl VARCHAR[]",
    ),
    (
        "pg_cast",
        "oid BIGINT, castsource BIGINT, casttarget BIGINT, castfunc BIGINT, castcontext VARCHAR, castmethod VARCHAR",
    ),
    (
        "pg_conversion",
        "oid BIGINT, conname VARCHAR, connamespace BIGINT, conowner BIGINT, conforencoding INTEGER, contoencoding INTEGER, conproc BIGINT, condefault BOOLEAN",
    ),
    (
        "pg_operator",
        "oid BIGINT, oprname VARCHAR, oprnamespace BIGINT, oprowner BIGINT, oprkind VARCHAR, oprcanmerge BOOLEAN, oprcanhash BOOLEAN, oprleft BIGINT, oprright BIGINT, oprresult BIGINT, oprcom BIGINT, oprnegate BIGINT, oprcode BIGINT, oprrest BIGINT, oprjoin BIGINT",
    ),
    (
        "pg_opclass",
        "oid BIGINT, opcmethod BIGINT, opcname VARCHAR, opcnamespace BIGINT, opcowner BIGINT, opcfamily BIGINT, opcintype BIGINT, opcdefault BOOLEAN, opckeytype BIGINT",
    ),
    (
        "pg_opfamily",
        "oid BIGINT, opfmethod BIGINT, opfname VARCHAR, opfnamespace BIGINT, opfowner BIGINT",
    ),
    (
        "pg_largeobject_metadata",
        "oid BIGINT, lomowner BIGINT, lomacl VARCHAR[]",
    ),
    (
        "pg_cursors",
        "name VARCHAR, statement VARCHAR, is_holdable BOOLEAN, is_binary BOOLEAN, is_scrollable BOOLEAN, creation_time TIMESTAMPTZ",
    ),
    (
        "pg_ts_config",
        "oid BIGINT, cfgname VARCHAR, cfgnamespace BIGINT, cfgowner BIGINT, cfgparser BIGINT",
    ),
    (
        "pg_ts_dict",
        "oid BIGINT, dictname VARCHAR, dictnamespace BIGINT, dictowner BIGINT, dicttemplate BIGINT, dictinitoption VARCHAR",
    ),
    (
        "pg_ts_parser",
        "oid BIGINT, prsname VARCHAR, prsnamespace BIGINT, prsstart BIGINT, prstoken BIGINT, prsend BIGINT, prsheadline BIGINT, prslextype BIGINT",
    ),
    (
        "pg_ts_template",
        "oid BIGINT, tmplname VARCHAR, tmplnamespace BIGINT, tmplinit BIGINT, tmpllexize BIGINT",
    ),
];

/// What a Postgres type without a PintailDB one is cast to: an OID is a number here.
fn pg_type(name: &str) -> Option<&'static str> {
    match name {
        "regclass" | "regtype" | "regproc" | "regprocedure" | "regnamespace" | "regrole" | "regoper" => Some("BIGINT"),
        "name" => Some("VARCHAR"),
        _ => None,
    }
}

/// The PintailDB function that does what a Postgres one of another name does.
fn renamed(name: &str) -> Option<&'static str> {
    match name {
        "json_build_object" | "jsonb_build_object" => Some("json_object"),
        // the TEMP macros may not be called current_database and version: the views of pg_catalog call those
        "current_database" => Some("pg_client_database"),
        "version" => Some("pg_postgres_version"),
        _ => None,
    }
}

/// The words that may follow a table in FROM and are not its alias.
const CLAUSE_WORDS: &[&str] = &[
    "where",
    "join",
    "left",
    "right",
    "inner",
    "outer",
    "full",
    "cross",
    "natural",
    "on",
    "using",
    "group",
    "order",
    "limit",
    "offset",
    "having",
    "union",
    "except",
    "intersect",
    "window",
    "qualify",
    "lateral",
    "for",
    "fetch",
    "returning",
    "tablesample",
];

/// Whether `name` is one of the table macros of [`setup`].
fn is_table(name: &str) -> bool {
    TABLES.contains(&name) || EMPTY_TABLES.iter().any(|(table, _)| *table == name)
}

/// The settings only Postgres has: `SET` keeps them for `SHOW`, and changes nothing. With what `SHOW` says before a
/// `SET`; keys are lowercase.
const POSTGRES_SETTINGS: &[(&str, &str)] = &[
    ("application_name", ""),
    ("bytea_output", "hex"),
    ("client_encoding", "UTF8"),
    ("client_min_messages", "notice"),
    ("datestyle", "ISO, MDY"),
    ("default_transaction_isolation", "repeatable read"),
    ("default_transaction_read_only", "off"),
    ("extra_float_digits", "1"),
    ("geqo", "on"),
    ("idle_in_transaction_session_timeout", "0"),
    ("integer_datetimes", "on"),
    ("intervalstyle", "postgres"),
    ("is_superuser", "on"),
    ("jit", "off"),
    ("lc_collate", "C"),
    ("lc_ctype", "C"),
    ("lc_messages", "C"),
    ("lc_monetary", "C"),
    ("lc_numeric", "C"),
    ("lc_time", "C"),
    ("lock_timeout", "0"),
    ("max_identifier_length", "63"),
    ("max_index_keys", "32"),
    ("row_security", "on"),
    ("server_encoding", "UTF8"),
    ("server_version", POSTGRES_VERSION),
    ("server_version_num", "160000"),
    ("standard_conforming_strings", "on"),
    ("statement_timeout", "0"),
    ("synchronous_commit", "on"),
    ("timezone", "UTC"),
    ("transaction_isolation", "repeatable read"),
    ("transaction_read_only", "off"),
];

/// What the server does with a statement.
#[derive(Debug, PartialEq)]
pub enum Translated<'a> {
    /// run this SQL instead
    Sql(Cow<'a, str>),
    /// a `SET` or `RESET` of a Postgres setting, answered with this command tag and not run
    Done(&'static str),
}

/// The Postgres settings a session has set.
#[derive(Debug, Default)]
pub struct Settings(HashMap<String, String>);

/// `statement` as PintailDB can run it: a `SET`, `RESET` or `SHOW` of a Postgres setting is answered here, and a
/// query of the catalog uses the session's macros.
pub fn translate<'a>(statement: &'a str, settings: &mut Settings) -> Translated<'a> {
    let tokens = tokenize(statement);
    let words: Vec<&Token> = tokens.iter().filter(|t| !t.is_blank()).collect();
    if let Some(answer) = setting(statement, &words, settings) {
        return answer;
    }
    if let Some(level) = session_isolation(statement, &words) {
        return level;
    }
    Translated::Sql(rewrite(statement, &tokens, settings))
}

/// The statements of `sql`: split at the semicolons outside strings, quoted names and comments, without the empty
/// ones. PintailDB's own splitter would need to parse them, and Postgres clients send what it can't parse until
/// [`translate`] rewrites it.
pub fn split(sql: &str) -> Vec<&str> {
    let mut statements = Vec::new();
    let mut start = 0;
    for token in tokenize(sql) {
        if !token.blank && token.text(sql) == ";" {
            statements.push(&sql[start..token.end]);
            start = token.end;
        }
    }
    statements.push(&sql[start..]);
    statements
        .into_iter()
        .filter(|statement| tokenize(statement).iter().any(|t| !t.blank && t.text(statement) != ";"))
        .map(str::trim)
        .collect()
}

/// `SET`, `RESET` and `SHOW` of a Postgres setting.
fn setting<'a>(statement: &str, words: &[&Token], settings: &mut Settings) -> Option<Translated<'a>> {
    let word = |i: usize| words.get(i).map(|t| t.text(statement).to_ascii_lowercase());
    let first = word(0)?;
    match first.as_str() {
        "set" => {
            // SET [SESSION | LOCAL] name {TO | =} value, and SET TIME ZONE value
            let mut at = 1;
            if matches!(word(1).as_deref(), Some("session" | "local")) {
                at = 2;
            }
            let (name, value_at) = if word(at).as_deref() == Some("time") && word(at + 1).as_deref() == Some("zone") {
                ("timezone".to_string(), at + 2)
            } else {
                let name = word(at)?;
                match word(at + 1).as_deref() {
                    Some("to" | "=") => (name, at + 2),
                    _ => return None,
                }
            };
            known(&name)?;
            let start = words.get(value_at)?.start;
            let end = words.last()?.end;
            let value = statement[start..end].trim_end_matches(';').trim();
            settings.0.insert(name, unquote(value));
            Some(Translated::Done("SET"))
        }
        "reset" => {
            let name = word(1)?;
            if name == "all" {
                settings.0.clear();
                return Some(Translated::Done("RESET"));
            }
            known(&name)?;
            settings.0.remove(&name);
            Some(Translated::Done("RESET"))
        }
        "show" => {
            let rest: Vec<String> = (1..words.len()).filter_map(word).filter(|w| w != ";").collect();
            // the column is named as Postgres names it
            let (name, column) = match rest.join(" ").as_str() {
                "transaction isolation level" => {
                    ("transaction_isolation".to_string(), "transaction_isolation".to_string())
                }
                "time zone" => ("timezone".to_string(), "TimeZone".to_string()),
                one if rest.len() == 1 => (
                    one.to_string(),
                    words.get(1)?.text(statement).trim_matches('"').to_string(),
                ),
                _ => return None,
            };
            let default = known(&name)?;
            let value = settings.0.get(&name).map_or(default, String::as_str);
            Some(Translated::Sql(Cow::Owned(format!(
                "SELECT {} AS {}",
                quote_literal(value),
                quote_identifier(&column)
            ))))
        }
        _ => None,
    }
}

/// `SET SESSION CHARACTERISTICS AS TRANSACTION ...`, as JDBC's `setTransactionIsolation` sends it. Every transaction
/// reads one snapshot, which is Postgres' REPEATABLE READ and keeps what the weaker levels ask for. What a session
/// can't keep to is an error.
fn session_isolation<'a>(statement: &str, words: &[&Token]) -> Option<Translated<'a>> {
    let words: Vec<String> = words
        .iter()
        .map(|t| t.text(statement).to_ascii_lowercase())
        .filter(|w| w != ";")
        .collect();
    let words = words.join(" ");
    let modes = words.strip_prefix("set session characteristics as transaction ")?;
    for mode in modes.split(',').map(str::trim) {
        let refused = match mode {
            "isolation level read uncommitted"
            | "isolation level read committed"
            | "isolation level repeatable read"
            | "read write" => continue,
            "isolation level serializable" => {
                "the isolation level SERIALIZABLE is not supported: the strongest is REPEATABLE READ"
            }
            "read only" => {
                "a session cannot be made read-only: begin each transaction with BEGIN TRANSACTION READ ONLY"
            }
            // a syntax error, which the parser reports
            _ => return None,
        };
        return Some(Translated::Sql(Cow::Owned(format!(
            "SELECT error({})",
            quote_literal(refused)
        ))));
    }
    Some(Translated::Done("SET"))
}

/// The default of a Postgres setting, if `name` is one.
fn known(name: &str) -> Option<&'static str> {
    POSTGRES_SETTINGS
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, default)| *default)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        value[1..value.len() - 1].replace("''", "'")
    } else {
        value.to_string()
    }
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `statement` with its catalog references pointed at the session's macros.
fn rewrite<'a>(statement: &'a str, tokens: &[Token], settings: &Settings) -> Cow<'a, str> {
    // the significant tokens, by their index in `tokens`
    let significant: Vec<usize> = (0..tokens.len()).filter(|&i| !tokens[i].is_blank()).collect();
    let text = |k: usize| significant.get(k).map_or("", |&i| tokens[i].text(statement));
    let lower = |k: usize| text(k).to_ascii_lowercase();
    // a name as the catalog has it: tools such as Metabase quote every one ("pg_catalog"."pg_class")
    let ident = |k: usize| match text(k).strip_prefix('"').and_then(|name| name.strip_suffix('"')) {
        Some(name) => name.to_string(),
        None => lower(k),
    };
    // a view keeps its text, and must work where the TEMP macros are not
    let keeps_text = lower(0) == "create";
    // Whether token `at` starts an item of a FROM clause: looking back past the other items, the clause is FROM.
    let in_from = |at: usize| {
        let mut depth = 0;
        (0..at).rev().find_map(|j| {
            match lower(j).as_str() {
                ")" => depth += 1,
                "(" if depth == 0 => return Some(false),
                "(" => depth -= 1,
                "from" | "join" if depth == 0 => return Some(true),
                "select" | "on" | "where" | "by" | "having" | "limit" | "values" | "set" | "returning"
                    if depth == 0 =>
                {
                    return Some(false);
                }
                _ => {}
            }
            None
        }) == Some(true)
    };
    // the ")" of the "(" at `open`
    let closing = |open: usize| {
        let mut depth = 0;
        (open..significant.len()).find(|&j| {
            depth += i32::from(text(j) == "(") - i32::from(text(j) == ")");
            depth == 0
        })
    };
    // The alias of the function at `at`, as in `FROM string_to_array(...) AS s`, with the ")" before it
    let function_alias = |at: usize| {
        let close = closing(at + 1)?;
        let alias = if lower(close + 1) == "as" { close + 2 } else { close + 1 };
        let named = text(alias).starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || c == '"');
        (named && !CLAUSE_WORDS.contains(&lower(alias).as_str()) && text(alias + 1) != "(").then_some((close, alias))
    };
    // string_to_array in FROM, which only Postgres has: there, the alias of a function is its column too
    let arrays_in_from = (0..significant.len()).any(|k| {
        lower(k) == "string_to_array"
            && text(k + 1) == "("
            && in_from(k)
            && text(k - 1) != "."
            && function_alias(k).is_some()
    });
    // what goes behind a token further on
    let mut behind: HashMap<usize, String> = HashMap::new();
    // parse_ident, which only Postgres has, comes with Postgres' names of types
    let postgres_types = (0..significant.len()).any(|k| lower(k) == "parse_ident" && text(k + 1) == "(");
    // the AS of each CAST(format(...) AS regclass), which goes with its type
    let mut casts: Vec<usize> = Vec::new();
    // (start, end, replacement) in `statement`, in order
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let span = |from: usize, to: usize| (tokens[significant[from]].start, tokens[significant[to]].end);
    let mut k = 0;
    while k < significant.len() {
        let word = lower(k);
        if let Some(added) = behind.remove(&k) {
            let (_, end) = span(k, k);
            edits.push((end, end, added));
            k += 1;
            continue;
        }
        // FROM generate_series(1, 2) AS i, string_to_array(x, ',') s
        // → FROM generate_series(1, 2) AS i(i), (SELECT string_to_array(x, ',')) s(s)
        if arrays_in_from
            && matches!(word.as_str(), "string_to_array" | "generate_series")
            && text(k - 1) != "."
            && text(k + 1) == "("
            && in_from(k)
            && let Some((close, alias)) = function_alias(k)
        {
            if word == "string_to_array" {
                let (start, _) = span(k, k);
                edits.push((start, start, "(SELECT ".into()));
                behind.insert(close, ")".into());
            }
            behind.insert(alias, format!("({})", text(alias)));
            k += 1;
            continue;
        }
        // ::pg_catalog.text → ::text; ::regclass → ::BIGINT (an OID is a number here)
        if word == ":" && text(k + 1) == ":" {
            // 'orders'::regclass and 'int4'::regtype are looked up by name; 'array_in'::regproc has no OID here
            let type_at = if lower(k + 2) == "pg_catalog" && text(k + 3) == "." {
                k + 4
            } else {
                k + 2
            };
            let literal = k > 0 && text(k - 1).starts_with('\'');
            let lookup = match lower(type_at).as_str() {
                "regclass" => Some("pg_regclass"),
                "regtype" => Some("pg_regtype"),
                "regproc" | "regprocedure" | "regnamespace" | "regrole" | "regoper" => Some("TRY_CAST"),
                _ => None,
            };
            if let (true, Some(lookup)) = (literal, lookup) {
                let (start, end) = span(k - 1, type_at);
                let call = if lookup == "TRY_CAST" {
                    format!("TRY_CAST({} AS BIGINT)", text(k - 1))
                } else {
                    format!("{lookup}({})", text(k - 1))
                };
                edits.push((start, end, call));
                k = type_at + 1;
                continue;
            }
            let qualified = lower(k + 2) == "pg_catalog" && text(k + 3) == ".";
            let name_at = if qualified { k + 4 } else { k + 2 };
            let name = lower(name_at);
            let replacement = match pg_type(&name) {
                Some(mapped) => Some(mapped.to_string()),
                None if qualified => Some(text(name_at).to_string()),
                None => None,
            };
            if let Some(replacement) = replacement {
                let (start, end) = span(k + 2, name_at);
                edits.push((start, end, replacement));
                k = name_at + 1;
                continue;
            }
        }
        // current_setting('server_version_num') → '160000', what SHOW says; current_setting('x', true) is NULL without x
        let setting_at = if ident(k) == "pg_catalog" && text(k + 1) == "." {
            k + 2
        } else {
            k
        };
        if ident(setting_at) == "current_setting"
            && (k == 0 || text(k - 1) != ".")
            && text(setting_at + 1) == "("
            && text(setting_at + 2).starts_with('\'')
        {
            let name = unquote(text(setting_at + 2)).to_ascii_lowercase();
            let missing_ok = text(setting_at + 3) == "," && text(setting_at + 5) == ")";
            let end = if missing_ok { setting_at + 5 } else { setting_at + 3 };
            let value = match known(&name) {
                // the engine has a time zone of its own
                Some(default) if name != "timezone" => {
                    Some(quote_literal(settings.0.get(&name).map_or(default, String::as_str)))
                }
                // empty where nobody set it; Postgres names its default
                _ if name == "search_path" => {
                    Some("coalesce(nullif(current_setting('search_path'), ''), current_schema())".into())
                }
                _ if missing_ok && lower(setting_at + 4) == "true" => Some(format!(
                    "(SELECT min(value) FROM pintaildb_settings() WHERE lower(name) = {})",
                    quote_literal(&name)
                )),
                _ if missing_ok => Some(format!("current_setting({})", text(setting_at + 2))),
                _ => None,
            };
            if let (Some(value), ")") = (value, text(end)) {
                let (start, end_at) = span(k, end);
                edits.push((start, end_at, value));
                k = end + 1;
                continue;
            }
        }
        // COLLATE pg_catalog.default, COLLATE "default", COLLATE pg_catalog."default"
        if word == "collate" {
            let qualified = lower(k + 1) == "pg_catalog" && text(k + 2) == ".";
            let name = if qualified { k + 3 } else { k + 1 };
            if matches!(text(name), "default" | "\"default\"" | "DEFAULT") {
                let (start, end) = span(k, name);
                edits.push((start, end, String::new()));
                k = name + 1;
                continue;
            }
        }
        // OPERATOR(pg_catalog.~) → ~
        if word == "operator"
            && text(k + 1) == "("
            && lower(k + 2) == "pg_catalog"
            && text(k + 3) == "."
            && let Some(close) = (k + 4..significant.len()).find(|&j| text(j) == ")")
        {
            let operator: String = (k + 4..close).map(text).collect();
            let (start, end) = span(k, close);
            edits.push((start, end, operator));
            k = close + 1;
            continue;
        }
        // CAST(format('%I.%I', schema, name) AS regclass) → pg_regclass_in_schema(format(...))
        if word == "cast"
            && !keeps_text
            && text(k + 1) == "("
            && lower(k + 2) == "format"
            && let Some(close) = closing(k + 1)
            && lower(close - 1) == "regclass"
            && lower(close - 2) == "as"
        {
            let (start, end) = span(k, k);
            edits.push((start, end, "pg_regclass_in_schema".into()));
            casts.push(close - 2);
            k += 1;
            continue;
        }
        if casts.last() == Some(&k) {
            casts.pop();
            let (start, end) = span(k, k + 1);
            edits.push((start, end, String::new()));
            k += 2;
            continue;
        }
        // format('%s', x) → pg_format('%s', x): PintailDB's own format has {} where Postgres has %s, %I and %L
        if word == "format"
            && !keeps_text
            && text(k + 1) == "("
            && (k == 0 || text(k - 1) != ".")
            && text(k + 2).starts_with('\'')
            && ["%s", "%I", "%L"].iter().any(|kind| text(k + 2).contains(kind))
            && !text(k + 2).contains('{')
        {
            let (start, end) = span(k, k);
            edits.push((start, end, "pg_format".into()));
            k += 1;
            continue;
        }
        // CAST(x AS pg_catalog.text) → CAST(x AS text); CAST(x AS regclass) → CAST(x AS BIGINT)
        if word == "as" {
            let qualified = lower(k + 1) == "pg_catalog" && text(k + 2) == ".";
            let type_at = if qualified { k + 3 } else { k + 1 };
            // the type of a CAST is followed by its ")"; an alias called name is left alone
            let cast_type = text(type_at + 1) == ")";
            let replacement = match cast_type.then(|| pg_type(&lower(type_at))).flatten() {
                Some(mapped) => Some(mapped.to_string()),
                None if qualified && type_at < significant.len() => Some(text(type_at).to_string()),
                None => None,
            };
            if let Some(replacement) = replacement {
                let (start, end) = span(k + 1, type_at);
                edits.push((start, end, replacement));
                k = type_at + 1;
                continue;
            }
        }
        let qualified = ident(k) == "pg_catalog" && text(k + 1) == "." && k + 2 < significant.len();
        let (name_at, from) = if qualified { (k + 2, k) } else { (k, k) };
        let name = ident(name_at);
        let after_dot = !qualified && k > 0 && text(k - 1) == ".";
        let called = text(name_at + 1) == "(";
        // pg_catalog.pg_class.relname → pg_class.relname: the table may have become pg_class()
        if qualified && text(name_at + 1) == "." {
            let (start, end) = span(from, name_at);
            edits.push((start, end, text(name_at).to_string()));
            k = name_at + 1;
            continue;
        }
        // information_schema._pg_expandarray( → _pg_expandarray(
        let in_information_schema = ident(k) == "information_schema" && text(k + 1) == ".";
        if in_information_schema && ident(k + 2) == "_pg_expandarray" {
            let (start, end) = span(k, k + 2);
            edits.push((start, end, "_pg_expandarray".into()));
            k += 3;
            continue;
        }
        if qualified && called {
            // pg_catalog.f( → f(: the search path has pg_catalog, and also finds the TEMP macros of SETUP and the
            // functions in main (unnest)
            let (start, end) = span(from, name_at);
            edits.push((start, end, renamed(&name).unwrap_or(text(name_at)).to_string()));
            k = name_at + 1;
            continue;
        }
        // current_catalog, a word without parentheses
        if !after_dot && !qualified && !called && name == "current_catalog" {
            let (start, end) = span(k, k);
            edits.push((start, end, "pg_client_database()".into()));
            k += 1;
            continue;
        }
        if !after_dot
            && !qualified
            && called
            && let Some(renamed) = renamed(&name)
        {
            let (start, end) = span(k, k);
            edits.push((start, end, renamed.to_string()));
            k += 1;
            continue;
        }
        // information_schema.tables → information_schema_tables(), and columns, which also names the Postgres types
        let view = (in_information_schema && !keeps_text && !after_dot).then(|| ident(k + 2));
        let view = view.filter(|view| view == "columns" || INFORMATION_SCHEMA.iter().any(|(known, _)| known == view));
        let of_information_schema = view.is_some();
        let (name_at, name, function) = match view {
            Some(view) if view == "columns" && postgres_types => {
                (k + 2, view, "information_schema_postgres_columns".to_string())
            }
            Some(view) => {
                let function = format!("information_schema_{view}");
                (k + 2, view, function)
            }
            None => (name_at, name.clone(), name),
        };
        if !after_dot
            && (of_information_schema || is_table(&name))
            && text(name_at + 1) != "("
            && text(name_at + 1) != "."
        {
            // a table, where a FROM or JOIN names one
            let previous = if from > 0 { lower(from - 1) } else { String::new() };
            // after a comma, a quoted name alone is rather a column of the client's
            let column = previous == "," && from == name_at && text(name_at).starts_with('"');
            if matches!(previous.as_str(), "from" | "join" | ",") && !column {
                // a call has no name of its own: pg_catalog.pg_class.relname needs one
                let next = lower(name_at + 1);
                let aliased = next == "as"
                    || (next.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || c == '"')
                        && !CLAUSE_WORDS.contains(&next.as_str()));
                let (start, end) = span(from, name_at);
                let call = if aliased {
                    format!("{function}()")
                } else {
                    format!("{function}() AS {name}")
                };
                edits.push((start, end, call));
                k = name_at + 1;
                continue;
            }
        }
        k += 1;
    }
    debug_assert!(behind.is_empty(), "not written: {behind:?} in {statement}");
    if edits.is_empty() {
        return Cow::Borrowed(statement);
    }
    let mut out = String::with_capacity(statement.len() + 16);
    let mut at = 0;
    for (start, end, replacement) in edits {
        out.push_str(&statement[at..start]);
        out.push_str(&replacement);
        at = end;
    }
    out.push_str(&statement[at..]);
    Cow::Owned(out)
}

/// A token of SQL text, by its byte range.
#[derive(Debug, Clone, Copy)]
struct Token {
    start: usize,
    end: usize,
    blank: bool,
}

impl Token {
    fn text<'a>(&self, sql: &'a str) -> &'a str {
        &sql[self.start..self.end]
    }

    /// whitespace or a comment
    fn is_blank(&self) -> bool {
        self.blank
    }
}

/// Splits SQL into words, numbers, strings (`'...'`, `E'...'`, `$tag$...$tag$`), quoted names, comments, whitespace
/// and single characters. Enough to tell what is a name and what is text; not a parser.
fn tokenize(sql: &str) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    let token = |start: usize, end: usize, blank: bool| Token { start, end, blank };
    while i < bytes.len() {
        let start = i;
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            tokens.push(token(start, i, true));
        } else if c == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            tokens.push(token(start, i, true));
        } else if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            tokens.push(token(start, i, true));
        } else if c == b'\'' || ((c == b'e' || c == b'E') && bytes.get(i + 1) == Some(&b'\'')) {
            // a string; E'...' takes backslash escapes
            let escapes = c != b'\'';
            i += if escapes { 2 } else { 1 };
            while i < bytes.len() {
                if escapes && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(token(start, i.min(bytes.len()), false));
        } else if c == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(token(start, i.min(bytes.len()), false));
        } else if c == b'$'
            && let Some(len) = dollar_tag(&bytes[i..])
        {
            // $tag$ ... $tag$
            let tag = &sql[i..i + len];
            let body = i + len;
            i = sql[body..].find(tag).map_or(bytes.len(), |at| body + at + len);
            tokens.push(token(start, i, false));
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$' || bytes[i] >= 0x80)
            {
                i += 1;
            }
            tokens.push(token(start, i, false));
        } else if c.is_ascii_digit() {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                i += 1;
            }
            tokens.push(token(start, i, false));
        } else {
            // one character; a multi-byte one is whole
            i += sql[i..].chars().next().map_or(1, char::len_utf8);
            tokens.push(token(start, i, false));
        }
    }
    tokens
}

/// The length of a `$tag$` at the start of `bytes`, if one is there.
fn dollar_tag(bytes: &[u8]) -> Option<usize> {
    let end = bytes[1..].iter().position(|&b| b == b'$')? + 1;
    bytes[1..end]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .then_some(end + 1)
        .filter(|_| !bytes.get(1).is_some_and(u8::is_ascii_digit))
}

/// [`SETUP`] with the version clients are told, and the name of the database they connected to.
pub fn setup(database: &str) -> String {
    let mut sql = SETUP
        .replace(
            "__VERSION__",
            &format!(
                "PostgreSQL {POSTGRES_VERSION} (PintailDB {}), compiled by Rust, 64-bit",
                env!("CARGO_PKG_VERSION")
            ),
        )
        // an in-memory database is `memory` in the catalog: clients look for the name they connected with
        .replace("__DATABASE__", &quote_literal(database))
        .replace(
            "__SETTINGS__",
            &POSTGRES_SETTINGS
                .iter()
                .map(|(name, value)| format!("({}, {})", quote_literal(name), quote_literal(value)))
                .collect::<Vec<_>>()
                .join(", "),
        );
    for (view, database) in INFORMATION_SCHEMA {
        sql.push_str(&format!(
            "CREATE OR REPLACE TEMP MACRO information_schema_{view}() AS TABLE SELECT * FROM information_schema.{view} \
             WHERE {database} IN (pg_catalog.current_database(), 'temp', 'system');\n"
        ));
    }
    for (name, columns) in EMPTY_TABLES {
        let columns: Vec<String> = columns
            .split(", ")
            .map(|column| {
                let (column, kind) = column.split_once(' ').expect("a column and its type");
                format!("NULL::{kind} AS {column}")
            })
            .collect();
        sql.push_str(&format!(
            "CREATE OR REPLACE TEMP MACRO {name}() AS TABLE SELECT {} WHERE false;\n",
            columns.join(", ")
        ));
    }
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(statement: &str) -> String {
        match translate(statement, &mut Settings::default()) {
            Translated::Sql(sql) => sql.into_owned(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn catalog_references_point_at_the_session_macros() {
        assert_eq!(
            sql("SELECT pg_catalog.pg_get_userbyid(c.relowner) FROM pg_catalog.pg_roles r, pg_user u"),
            "SELECT pg_get_userbyid(c.relowner) FROM pg_roles() r, pg_user() u"
        );
        assert_eq!(
            sql("SELECT * FROM pg_catalog.pg_database d JOIN pg_database e ON true"),
            "SELECT * FROM pg_database() d JOIN pg_database() e ON true"
        );
        assert_eq!(
            sql("WHERE c.relname OPERATOR(pg_catalog.~) '^(orders)$' COLLATE pg_catalog.default AND x"),
            "WHERE c.relname ~ '^(orders)$'  AND x"
        );
        assert_eq!(
            sql("SELECT pg_catalog.version(), version()"),
            "SELECT pg_postgres_version(), pg_postgres_version()"
        );
        assert_eq!(
            sql("SELECT pg_catalog.format_type(1, 2), pg_catalog.unnest(x), current_database(), current_catalog"),
            "SELECT format_type(1, 2), unnest(x), pg_client_database(), pg_client_database()"
        );
        // a table that becomes a call keeps its name for the columns that use it
        assert_eq!(
            sql("SELECT pg_catalog.pg_class.relname FROM pg_catalog.pg_class JOIN pg_catalog.pg_namespace ON true"),
            "SELECT pg_class.relname FROM pg_class() AS pg_class JOIN pg_namespace() AS pg_namespace ON true"
        );
        assert_eq!(sql("DESCRIBE pg_catalog.pg_class"), "DESCRIBE pg_catalog.pg_class");
        // what is not a catalog name stays as it is
        for unchanged in [
            "SELECT 'pg_catalog.pg_roles', \"pg_roles\" FROM t",
            "SELECT version, s.pg_roles FROM s -- pg_catalog.pg_roles",
            "SELECT $$ FROM pg_roles $$, E'it\\'s pg_roles'",
            "SELECT x COLLATE nocase",
        ] {
            assert_eq!(sql(unchanged), unchanged);
        }
    }

    #[test]
    fn quoted_catalog_names_are_found() {
        assert_eq!(
            sql(
                r#"SELECT "pg_catalog"."pg_get_expr"(a, b) FROM "pg_catalog"."pg_class" AS "c" JOIN "pg_constraint" ON true"#
            ),
            r#"SELECT "pg_get_expr"(a, b) FROM pg_class() AS "c" JOIN pg_constraint() AS pg_constraint ON true"#
        );
        assert_eq!(
            sql(r#"SELECT ("information_schema"."_pg_expandarray"(k))."n" FROM "information_schema"."columns" AS "c""#),
            r#"SELECT (_pg_expandarray(k))."n" FROM information_schema_columns() AS "c""#
        );
        assert_eq!(
            sql("SELECT columns.udt_name FROM information_schema.columns WHERE true"),
            "SELECT columns.udt_name FROM information_schema_columns() AS columns WHERE true"
        );
        assert_eq!(
            sql("CREATE VIEW v AS SELECT CAST(format('%I.%I', a, b) AS regclass)"),
            "CREATE VIEW v AS SELECT CAST(format('%I.%I', a, b) AS BIGINT)"
        );
        assert_eq!(
            sql(r#"SELECT t.table_name FROM "information_schema"."tables" t JOIN information_schema.schemata ON true"#),
            "SELECT t.table_name FROM information_schema_tables() t JOIN information_schema_schemata() AS schemata ON true"
        );
        for unchanged in [
            r#"SELECT "PG_CLASS" FROM "PG_CLASS""#,
            "SELECT * FROM information_schema.character_sets",
            "CREATE VIEW v AS SELECT * FROM information_schema.tables",
            "CREATE VIEW v AS SELECT format('%s', column_name) FROM information_schema.columns",
        ] {
            assert_eq!(sql(unchanged), unchanged);
        }
    }

    #[test]
    fn functions_in_from_name_their_column_by_their_alias() {
        assert_eq!(
            sql("SELECT s[i] FROM generate_series(1, 2) as i, string_to_array('a,b', ',') s WHERE true"),
            "SELECT s[i] FROM generate_series(1, 2) as i(i), (SELECT string_to_array('a,b', ',')) s(s) WHERE true"
        );
        // what is rewritten inside the brackets doesn't swallow the one that closes them
        for (argument, rewritten) in [
            (
                "current_setting('search_path')",
                "coalesce(nullif(current_setting('search_path'), ''), current_schema())",
            ),
            ("current_setting('server_version_num')", "'160000'"),
            ("x::pg_catalog.text", "x::text"),
            ("'t'::regclass", "pg_regclass('t')"),
            ("pg_catalog.pg_get_userbyid(10)", "pg_get_userbyid(10)"),
            (
                "(SELECT max(relname) FROM pg_class)",
                "(SELECT max(relname) FROM pg_class() AS pg_class)",
            ),
        ] {
            assert_eq!(
                sql(&format!("SELECT s[1] FROM string_to_array({argument}, ',') s")),
                format!("SELECT s[1] FROM (SELECT string_to_array({rewritten}, ',')) s(s)")
            );
            assert_eq!(
                sql(&format!("SELECT s[1] FROM string_to_array(',', {argument}) AS s, t")),
                format!("SELECT s[1] FROM (SELECT string_to_array(',', {rewritten})) AS s(s), t")
            );
        }
        for unchanged in [
            "SELECT s FROM main.string_to_array('a', ',') s",
            "SELECT generate_series FROM generate_series(1, 2) AS i",
            "SELECT 1, string_to_array('a,b', ',') s FROM t",
            "SELECT * FROM t JOIN u ON t.a = u.a WHERE x IN (1, 2) ORDER BY 1, string_to_array(b, ',') s",
            "SELECT * FROM string_to_array('a', ',') AS s(x)",
        ] {
            assert_eq!(sql(unchanged), unchanged);
        }
        assert_eq!(
            sql("SELECT data_type FROM information_schema.columns WHERE table_name = (parse_ident('a.b'))[2]"),
            "SELECT data_type FROM information_schema_postgres_columns() AS columns WHERE table_name = (parse_ident('a.b'))[2]"
        );
    }

    #[test]
    fn current_setting_knows_the_postgres_settings() {
        assert_eq!(
            sql("SELECT current_setting('server_version_num')::int, pg_catalog.current_setting('Max_Index_Keys')"),
            "SELECT '160000'::int, '32'"
        );
        assert_eq!(
            sql("SELECT current_setting('nope', true), current_setting('threads', false), current_setting('threads')"),
            "SELECT (SELECT min(value) FROM pintaildb_settings() WHERE lower(name) = 'nope'), current_setting('threads'), \
             current_setting('threads')"
        );
        let mut settings = Settings::default();
        translate("SET application_name = 'it''s'", &mut settings);
        assert_eq!(
            translate("SELECT current_setting('application_name')", &mut settings),
            Translated::Sql(Cow::Borrowed("SELECT 'it''s'"))
        );
        // the engine's own
        assert_eq!(
            sql("SELECT current_setting('TimeZone')"),
            "SELECT current_setting('TimeZone')"
        );
    }

    #[test]
    fn a_session_keeps_to_the_isolation_levels_up_to_repeatable_read() {
        let run = |statement: &str| translate(statement, &mut Settings::default()) == Translated::Done("SET");
        for level in ["READ UNCOMMITTED", "READ COMMITTED", "REPEATABLE READ"] {
            assert!(run(&format!(
                "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL {level};"
            )));
        }
        assert!(run(
            "set session characteristics as transaction isolation level read committed, read write"
        ));
        assert!(!run(
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE"
        ));
        assert!(!run("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"));
        assert!(!run("SET SESSION CHARACTERISTICS AS TRANSACTION READ COMMITTED"));
    }

    #[test]
    fn format_with_percent_signs_is_postgres_s() {
        assert_eq!(
            sql("SELECT FORMAT('%I.%I', a, b), format('{} %s', a), format('{}', a), s.format('%s')"),
            "SELECT pg_format('%I.%I', a, b), format('{} %s', a), format('{}', a), s.format('%s')"
        );
        assert_eq!(
            sql("SELECT CAST(CAST(format('%I.%I', CAST(s AS TEXT), t) AS REGCLASS) AS OID), x"),
            "SELECT CAST(pg_regclass_in_schema(pg_format('%I.%I', CAST(s AS TEXT), t) ) AS OID), x"
        );
    }

    #[test]
    fn postgres_types_become_pintail_types() {
        assert_eq!(
            sql("SELECT c.reloftype::pg_catalog.regtype::pg_catalog.text, a::name, x::int4"),
            "SELECT c.reloftype::BIGINT::text, a::VARCHAR, x::int4"
        );
        assert_eq!(
            sql("WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND t = 'int4'::regtype"),
            "WHERE d.classid = pg_regclass('pg_catalog.pg_class') AND t = pg_regtype('int4')"
        );
        assert_eq!(
            sql("SELECT typinput='array_in'::regproc"),
            "SELECT typinput=TRY_CAST('array_in' AS BIGINT)"
        );
        assert_eq!(
            sql("SELECT CAST('*' AS pg_catalog.text), CAST(CAST(a AS REGCLASS) AS TEXT), x AS name, y AS regclass"),
            "SELECT CAST('*' AS text), CAST(CAST(a AS BIGINT) AS TEXT), x AS name, y AS regclass"
        );
        assert_eq!(
            sql("SELECT json_build_object('a', 1), (information_schema._pg_expandarray(i.indkey)).n"),
            "SELECT json_object('a', 1), (_pg_expandarray(i.indkey)).n"
        );
    }

    #[test]
    fn setup_makes_the_empty_tables_and_names_the_database() {
        let sql = setup("it's");
        assert!(sql.contains("pg_client_database() AS 'it''s';"), "{sql}");
        assert!(sql.contains(
            "CREATE OR REPLACE TEMP MACRO pg_inherits() AS TABLE SELECT NULL::BIGINT AS inhrelid, NULL::BIGINT AS \
             inhparent, NULL::INTEGER AS inhseqno, NULL::BOOLEAN AS inhdetachpending WHERE false;"
        ));
        assert!(!sql.contains("__"), "a placeholder is left");
        assert_eq!(
            translate("SELECT * FROM pg_trigger t", &mut Settings::default()),
            Translated::Sql(Cow::Borrowed("SELECT * FROM pg_trigger() t"))
        );
    }

    #[test]
    fn statements_split_at_their_semicolons() {
        assert_eq!(
            split("SELECT ';'; -- a; comment\nSELECT $$;$$;;  SELECT \"a;b\""),
            ["SELECT ';';", "-- a; comment\nSELECT $$;$$;", "SELECT \"a;b\""]
        );
        assert!(split("  ;  -- nothing\n").is_empty());
    }

    #[test]
    fn postgres_settings_are_kept_for_show() {
        let mut settings = Settings::default();
        let mut run = |statement: &str| match translate(statement, &mut settings) {
            Translated::Sql(sql) => sql.into_owned(),
            Translated::Done(tag) => tag.to_string(),
        };
        assert_eq!(run("SHOW application_name"), "SELECT '' AS \"application_name\"");
        assert_eq!(run("SET application_name = 'PostgreSQL JDBC Driver'"), "SET");
        assert_eq!(run("SET SESSION extra_float_digits TO 3"), "SET");
        assert_eq!(run("SET TIME ZONE 'UTC';"), "SET");
        assert_eq!(
            run("show APPLICATION_NAME"),
            "SELECT 'PostgreSQL JDBC Driver' AS \"APPLICATION_NAME\""
        );
        assert_eq!(run("SHOW extra_float_digits"), "SELECT '3' AS \"extra_float_digits\"");
        assert_eq!(
            run("SHOW TRANSACTION ISOLATION LEVEL"),
            "SELECT 'repeatable read' AS \"transaction_isolation\""
        );
        assert_eq!(run("RESET application_name"), "RESET");
        assert_eq!(run("SHOW application_name"), "SELECT '' AS \"application_name\"");
        // PintailDB's own settings go to PintailDB
        assert_eq!(run("SET default_order = 'DESC'"), "SET default_order = 'DESC'");
        assert_eq!(run("SHOW TABLES"), "SHOW TABLES");
    }
}
