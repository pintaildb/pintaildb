//! The C++ baseline's C API symbols that the sqllogictest `reference` engine
//! (`tools/sqllogictest/src/engine.rs`) calls, under the names that file uses.
//!
//! The library linked by `libduckdb-sys` exports them with DuckDB's own names, which the rename
//! of 2026-12-08 must not touch; this file, a module of `tools/sqllogictest/src/lib.rs`, is the
//! only place that spells them. `pintaildb` in a name below
//! is `duckdb` in the library.

pub use libduckdb_sys::{
    DUCKDB_TYPE_DUCKDB_TYPE_BIGINT as PINTAILDB_TYPE_PINTAILDB_TYPE_BIGINT,
    DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN as PINTAILDB_TYPE_PINTAILDB_TYPE_BOOLEAN,
    DUCKDB_TYPE_DUCKDB_TYPE_DECIMAL as PINTAILDB_TYPE_PINTAILDB_TYPE_DECIMAL,
    DUCKDB_TYPE_DUCKDB_TYPE_DOUBLE as PINTAILDB_TYPE_PINTAILDB_TYPE_DOUBLE,
    DUCKDB_TYPE_DUCKDB_TYPE_FLOAT as PINTAILDB_TYPE_PINTAILDB_TYPE_FLOAT,
    DUCKDB_TYPE_DUCKDB_TYPE_HUGEINT as PINTAILDB_TYPE_PINTAILDB_TYPE_HUGEINT,
    DUCKDB_TYPE_DUCKDB_TYPE_INTEGER as PINTAILDB_TYPE_PINTAILDB_TYPE_INTEGER,
    DUCKDB_TYPE_DUCKDB_TYPE_SMALLINT as PINTAILDB_TYPE_PINTAILDB_TYPE_SMALLINT,
    DUCKDB_TYPE_DUCKDB_TYPE_TINYINT as PINTAILDB_TYPE_PINTAILDB_TYPE_TINYINT,
    DUCKDB_TYPE_DUCKDB_TYPE_UBIGINT as PINTAILDB_TYPE_PINTAILDB_TYPE_UBIGINT,
    DUCKDB_TYPE_DUCKDB_TYPE_UHUGEINT as PINTAILDB_TYPE_PINTAILDB_TYPE_UHUGEINT,
    DUCKDB_TYPE_DUCKDB_TYPE_UINTEGER as PINTAILDB_TYPE_PINTAILDB_TYPE_UINTEGER,
    DUCKDB_TYPE_DUCKDB_TYPE_USMALLINT as PINTAILDB_TYPE_PINTAILDB_TYPE_USMALLINT,
    DUCKDB_TYPE_DUCKDB_TYPE_UTINYINT as PINTAILDB_TYPE_PINTAILDB_TYPE_UTINYINT, DuckDBSuccess as PintailDBSuccess,
    duckdb_close as pintaildb_close, duckdb_column_count as pintaildb_column_count,
    duckdb_column_logical_type as pintaildb_column_logical_type, duckdb_column_name as pintaildb_column_name,
    duckdb_column_type as pintaildb_column_type, duckdb_config as pintaildb_config,
    duckdb_connect as pintaildb_connect, duckdb_connection as pintaildb_connection,
    duckdb_create_config as pintaildb_create_config, duckdb_database as pintaildb_database,
    duckdb_decimal_scale as pintaildb_decimal_scale, duckdb_destroy_config as pintaildb_destroy_config,
    duckdb_destroy_logical_type as pintaildb_destroy_logical_type, duckdb_destroy_result as pintaildb_destroy_result,
    duckdb_disconnect as pintaildb_disconnect, duckdb_free as pintaildb_free,
    duckdb_library_version as pintaildb_library_version, duckdb_open_ext as pintaildb_open_ext,
    duckdb_query as pintaildb_query, duckdb_result as pintaildb_result, duckdb_result_error as pintaildb_result_error,
    duckdb_result_statement_type as pintaildb_result_statement_type, duckdb_row_count as pintaildb_row_count,
    duckdb_set_config as pintaildb_set_config,
    duckdb_statement_type_DUCKDB_STATEMENT_TYPE_SELECT as pintaildb_statement_type_PINTAILDB_STATEMENT_TYPE_SELECT,
    duckdb_value_is_null as pintaildb_value_is_null, duckdb_value_string as pintaildb_value_string,
};
