// Ported from cpp-baseline/src/include/pintaildb.h @ rust-port-baseline

//! The types of `pintaildb.h`, laid out as the header lays them out. `tests/layout.rs` checks the sizes and field
//! offsets against the header itself.

#![allow(non_camel_case_types, non_upper_case_globals)]

use std::ffi::{c_char, c_void};

pub type idx_t = u64;
pub type sel_t = u32;

/// C enums are passed as `int`-sized values; a Rust enum would make any value C passes outside it undefined
/// behaviour, so each enum is a `u32` with its values as constants.
pub type pintaildb_state = u32;
pub const PintailDBSuccess: pintaildb_state = 0;
pub const PintailDBError: pintaildb_state = 1;

pub type pintaildb_type = u32;
pub const PINTAILDB_TYPE_INVALID: pintaildb_type = 0;
pub const PINTAILDB_TYPE_BOOLEAN: pintaildb_type = 1;
pub const PINTAILDB_TYPE_TINYINT: pintaildb_type = 2;
pub const PINTAILDB_TYPE_SMALLINT: pintaildb_type = 3;
pub const PINTAILDB_TYPE_INTEGER: pintaildb_type = 4;
pub const PINTAILDB_TYPE_BIGINT: pintaildb_type = 5;
pub const PINTAILDB_TYPE_UTINYINT: pintaildb_type = 6;
pub const PINTAILDB_TYPE_USMALLINT: pintaildb_type = 7;
pub const PINTAILDB_TYPE_UINTEGER: pintaildb_type = 8;
pub const PINTAILDB_TYPE_UBIGINT: pintaildb_type = 9;
pub const PINTAILDB_TYPE_FLOAT: pintaildb_type = 10;
pub const PINTAILDB_TYPE_DOUBLE: pintaildb_type = 11;
pub const PINTAILDB_TYPE_TIMESTAMP: pintaildb_type = 12;
pub const PINTAILDB_TYPE_DATE: pintaildb_type = 13;
pub const PINTAILDB_TYPE_TIME: pintaildb_type = 14;
pub const PINTAILDB_TYPE_INTERVAL: pintaildb_type = 15;
pub const PINTAILDB_TYPE_HUGEINT: pintaildb_type = 16;
pub const PINTAILDB_TYPE_VARCHAR: pintaildb_type = 17;
pub const PINTAILDB_TYPE_BLOB: pintaildb_type = 18;
pub const PINTAILDB_TYPE_DECIMAL: pintaildb_type = 19;
pub const PINTAILDB_TYPE_TIMESTAMP_S: pintaildb_type = 20;
pub const PINTAILDB_TYPE_TIMESTAMP_MS: pintaildb_type = 21;
pub const PINTAILDB_TYPE_TIMESTAMP_NS: pintaildb_type = 22;
pub const PINTAILDB_TYPE_ENUM: pintaildb_type = 23;
pub const PINTAILDB_TYPE_LIST: pintaildb_type = 24;
pub const PINTAILDB_TYPE_STRUCT: pintaildb_type = 25;
pub const PINTAILDB_TYPE_MAP: pintaildb_type = 26;
pub const PINTAILDB_TYPE_UUID: pintaildb_type = 27;
pub const PINTAILDB_TYPE_UNION: pintaildb_type = 28;
pub const PINTAILDB_TYPE_BIT: pintaildb_type = 29;
pub const PINTAILDB_TYPE_TIME_TZ: pintaildb_type = 30;
pub const PINTAILDB_TYPE_TIMESTAMP_TZ: pintaildb_type = 31;
pub const PINTAILDB_TYPE_UHUGEINT: pintaildb_type = 32;
pub const PINTAILDB_TYPE_ARRAY: pintaildb_type = 33;
pub const PINTAILDB_TYPE_ANY: pintaildb_type = 34;
pub const PINTAILDB_TYPE_BIGNUM: pintaildb_type = 35;
pub const PINTAILDB_TYPE_SQLNULL: pintaildb_type = 36;
pub const PINTAILDB_TYPE_STRING_LITERAL: pintaildb_type = 37;
pub const PINTAILDB_TYPE_INTEGER_LITERAL: pintaildb_type = 38;
pub const PINTAILDB_TYPE_TIME_NS: pintaildb_type = 39;
pub const PINTAILDB_TYPE_GEOMETRY: pintaildb_type = 40;
pub const PINTAILDB_TYPE_VARIANT: pintaildb_type = 41;
pub const PINTAILDB_TYPE_TIMESTAMP_TZ_NS: pintaildb_type = 42;

pub type pintaildb_pending_state = u32;
pub const PINTAILDB_PENDING_RESULT_READY: pintaildb_pending_state = 0;
pub const PINTAILDB_PENDING_RESULT_NOT_READY: pintaildb_pending_state = 1;
pub const PINTAILDB_PENDING_ERROR: pintaildb_pending_state = 2;
pub const PINTAILDB_PENDING_NO_TASKS_AVAILABLE: pintaildb_pending_state = 3;

pub type pintaildb_result_type = u32;
pub const PINTAILDB_RESULT_TYPE_INVALID: pintaildb_result_type = 0;
pub const PINTAILDB_RESULT_TYPE_CHANGED_ROWS: pintaildb_result_type = 1;
pub const PINTAILDB_RESULT_TYPE_NOTHING: pintaildb_result_type = 2;
pub const PINTAILDB_RESULT_TYPE_QUERY_RESULT: pintaildb_result_type = 3;

pub type pintaildb_statement_type = u32;
pub const PINTAILDB_STATEMENT_TYPE_INVALID: pintaildb_statement_type = 0;
pub const PINTAILDB_STATEMENT_TYPE_SELECT: pintaildb_statement_type = 1;
pub const PINTAILDB_STATEMENT_TYPE_INSERT: pintaildb_statement_type = 2;
pub const PINTAILDB_STATEMENT_TYPE_UPDATE: pintaildb_statement_type = 3;
pub const PINTAILDB_STATEMENT_TYPE_EXPLAIN: pintaildb_statement_type = 4;
pub const PINTAILDB_STATEMENT_TYPE_DELETE: pintaildb_statement_type = 5;
pub const PINTAILDB_STATEMENT_TYPE_PREPARE: pintaildb_statement_type = 6;
pub const PINTAILDB_STATEMENT_TYPE_CREATE: pintaildb_statement_type = 7;
pub const PINTAILDB_STATEMENT_TYPE_EXECUTE: pintaildb_statement_type = 8;
pub const PINTAILDB_STATEMENT_TYPE_ALTER: pintaildb_statement_type = 9;
pub const PINTAILDB_STATEMENT_TYPE_TRANSACTION: pintaildb_statement_type = 10;
pub const PINTAILDB_STATEMENT_TYPE_COPY: pintaildb_statement_type = 11;
pub const PINTAILDB_STATEMENT_TYPE_ANALYZE: pintaildb_statement_type = 12;
pub const PINTAILDB_STATEMENT_TYPE_VARIABLE_SET: pintaildb_statement_type = 13;
pub const PINTAILDB_STATEMENT_TYPE_CREATE_FUNC: pintaildb_statement_type = 14;
pub const PINTAILDB_STATEMENT_TYPE_DROP: pintaildb_statement_type = 15;
pub const PINTAILDB_STATEMENT_TYPE_EXPORT: pintaildb_statement_type = 16;
pub const PINTAILDB_STATEMENT_TYPE_PRAGMA: pintaildb_statement_type = 17;
pub const PINTAILDB_STATEMENT_TYPE_VACUUM: pintaildb_statement_type = 18;
pub const PINTAILDB_STATEMENT_TYPE_CALL: pintaildb_statement_type = 19;
pub const PINTAILDB_STATEMENT_TYPE_SET: pintaildb_statement_type = 20;
pub const PINTAILDB_STATEMENT_TYPE_LOAD: pintaildb_statement_type = 21;
pub const PINTAILDB_STATEMENT_TYPE_RELATION: pintaildb_statement_type = 22;
pub const PINTAILDB_STATEMENT_TYPE_EXTENSION: pintaildb_statement_type = 23;
pub const PINTAILDB_STATEMENT_TYPE_LOGICAL_PLAN: pintaildb_statement_type = 24;
pub const PINTAILDB_STATEMENT_TYPE_ATTACH: pintaildb_statement_type = 25;
pub const PINTAILDB_STATEMENT_TYPE_DETACH: pintaildb_statement_type = 26;
pub const PINTAILDB_STATEMENT_TYPE_MULTI: pintaildb_statement_type = 27;
pub const PINTAILDB_STATEMENT_TYPE_COPY_DATABASE: pintaildb_statement_type = 28;
pub const PINTAILDB_STATEMENT_TYPE_UPDATE_EXTENSIONS: pintaildb_statement_type = 29;
pub const PINTAILDB_STATEMENT_TYPE_MERGE_INTO: pintaildb_statement_type = 30;

pub type pintaildb_error_type = u32;
pub const PINTAILDB_ERROR_INVALID: pintaildb_error_type = 0;
pub const PINTAILDB_ERROR_OUT_OF_RANGE: pintaildb_error_type = 1;
pub const PINTAILDB_ERROR_CONVERSION: pintaildb_error_type = 2;
pub const PINTAILDB_ERROR_UNKNOWN_TYPE: pintaildb_error_type = 3;
pub const PINTAILDB_ERROR_DECIMAL: pintaildb_error_type = 4;
pub const PINTAILDB_ERROR_MISMATCH_TYPE: pintaildb_error_type = 5;
pub const PINTAILDB_ERROR_DIVIDE_BY_ZERO: pintaildb_error_type = 6;
pub const PINTAILDB_ERROR_OBJECT_SIZE: pintaildb_error_type = 7;
pub const PINTAILDB_ERROR_INVALID_TYPE: pintaildb_error_type = 8;
pub const PINTAILDB_ERROR_SERIALIZATION: pintaildb_error_type = 9;
pub const PINTAILDB_ERROR_TRANSACTION: pintaildb_error_type = 10;
pub const PINTAILDB_ERROR_NOT_IMPLEMENTED: pintaildb_error_type = 11;
pub const PINTAILDB_ERROR_EXPRESSION: pintaildb_error_type = 12;
pub const PINTAILDB_ERROR_CATALOG: pintaildb_error_type = 13;
pub const PINTAILDB_ERROR_PARSER: pintaildb_error_type = 14;
pub const PINTAILDB_ERROR_PLANNER: pintaildb_error_type = 15;
pub const PINTAILDB_ERROR_SCHEDULER: pintaildb_error_type = 16;
pub const PINTAILDB_ERROR_EXECUTOR: pintaildb_error_type = 17;
pub const PINTAILDB_ERROR_CONSTRAINT: pintaildb_error_type = 18;
pub const PINTAILDB_ERROR_INDEX: pintaildb_error_type = 19;
pub const PINTAILDB_ERROR_STAT: pintaildb_error_type = 20;
pub const PINTAILDB_ERROR_CONNECTION: pintaildb_error_type = 21;
pub const PINTAILDB_ERROR_SYNTAX: pintaildb_error_type = 22;
pub const PINTAILDB_ERROR_SETTINGS: pintaildb_error_type = 23;
pub const PINTAILDB_ERROR_BINDER: pintaildb_error_type = 24;
pub const PINTAILDB_ERROR_NETWORK: pintaildb_error_type = 25;
pub const PINTAILDB_ERROR_OPTIMIZER: pintaildb_error_type = 26;
pub const PINTAILDB_ERROR_NULL_POINTER: pintaildb_error_type = 27;
pub const PINTAILDB_ERROR_IO: pintaildb_error_type = 28;
pub const PINTAILDB_ERROR_INTERRUPT: pintaildb_error_type = 29;
pub const PINTAILDB_ERROR_FATAL: pintaildb_error_type = 30;
pub const PINTAILDB_ERROR_INTERNAL: pintaildb_error_type = 31;
pub const PINTAILDB_ERROR_INVALID_INPUT: pintaildb_error_type = 32;
pub const PINTAILDB_ERROR_OUT_OF_MEMORY: pintaildb_error_type = 33;
pub const PINTAILDB_ERROR_PERMISSION: pintaildb_error_type = 34;
pub const PINTAILDB_ERROR_PARAMETER_NOT_RESOLVED: pintaildb_error_type = 35;
pub const PINTAILDB_ERROR_PARAMETER_NOT_ALLOWED: pintaildb_error_type = 36;
pub const PINTAILDB_ERROR_DEPENDENCY: pintaildb_error_type = 37;
pub const PINTAILDB_ERROR_HTTP: pintaildb_error_type = 38;
pub const PINTAILDB_ERROR_MISSING_EXTENSION: pintaildb_error_type = 39;
pub const PINTAILDB_ERROR_AUTOLOAD: pintaildb_error_type = 40;
pub const PINTAILDB_ERROR_SEQUENCE: pintaildb_error_type = 41;
pub const PINTAILDB_INVALID_CONFIGURATION: pintaildb_error_type = 42;
pub const PINTAILDB_ERROR_DATA_CORRUPTION: pintaildb_error_type = 43;
pub const PINTAILDB_ERROR_RESOURCE_IN_USE: pintaildb_error_type = 44;

pub type pintaildb_cast_mode = u32;
pub const PINTAILDB_CAST_NORMAL: pintaildb_cast_mode = 0;
pub const PINTAILDB_CAST_TRY: pintaildb_cast_mode = 1;

/// `pintaildb_string_t`: the C++ baseline's 16-byte string, the layout of `pintaildb_common::types::StringT`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct pintaildb_string_t {
    pub value: pintaildb_string_t_value,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union pintaildb_string_t_value {
    pub pointer: pintaildb_string_t_pointer,
    pub inlined: pintaildb_string_t_inlined,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pintaildb_string_t_pointer {
    pub length: u32,
    pub prefix: [c_char; 4],
    pub ptr: *mut c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pintaildb_string_t_inlined {
    pub length: u32,
    pub inlined: [c_char; 12],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_date {
    pub days: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_date_struct {
    pub year: i32,
    pub month: i8,
    pub day: i8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_time {
    pub micros: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_time_struct {
    pub hour: i8,
    pub min: i8,
    pub sec: i8,
    pub micros: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_time_ns {
    pub nanos: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_time_tz {
    pub bits: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_time_tz_struct {
    pub time: pintaildb_time_struct,
    pub offset: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_timestamp {
    pub micros: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_timestamp_struct {
    pub date: pintaildb_date_struct,
    pub time: pintaildb_time_struct,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_timestamp_s {
    pub seconds: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_timestamp_ms {
    pub millis: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_timestamp_ns {
    pub nanos: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_hugeint {
    pub lower: u64,
    pub upper: i64,
}

impl pintaildb_hugeint {
    pub fn from_i128(value: i128) -> Self {
        Self {
            lower: value as u64,
            upper: (value >> 64) as i64,
        }
    }

    pub fn to_i128(self) -> i128 {
        (i128::from(self.upper) << 64) | i128::from(self.lower)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_uhugeint {
    pub lower: u64,
    pub upper: u64,
}

impl pintaildb_uhugeint {
    pub fn from_u128(value: u128) -> Self {
        Self {
            lower: value as u64,
            upper: (value >> 64) as u64,
        }
    }

    pub fn to_u128(self) -> u128 {
        (u128::from(self.upper) << 64) | u128::from(self.lower)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_decimal {
    pub width: u8,
    pub scale: u8,
    pub value: pintaildb_hugeint,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct pintaildb_query_progress_type {
    pub percentage: f64,
    pub rows_processed: u64,
    pub total_rows_to_process: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct pintaildb_list_entry {
    pub offset: u64,
    pub length: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pintaildb_column {
    pub deprecated_data: *mut c_void,
    pub deprecated_nullmask: *mut bool,
    pub deprecated_type: pintaildb_type,
    pub deprecated_name: *mut c_char,
    pub internal_data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pintaildb_string {
    pub data: *mut c_char,
    pub size: idx_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pintaildb_blob {
    pub data: *mut c_void,
    pub size: idx_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pintaildb_bit {
    pub data: *mut u8,
    pub size: idx_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pintaildb_bignum {
    pub data: *mut u8,
    pub size: idx_t,
    pub is_negative: bool,
}

/// The older name of `pintaildb_bignum`.
pub type pintaildb_varint = pintaildb_bignum;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pintaildb_result {
    pub deprecated_column_count: idx_t,
    pub deprecated_row_count: idx_t,
    pub deprecated_rows_changed: idx_t,
    pub deprecated_columns: *mut pintaildb_column,
    pub deprecated_error_message: *mut c_char,
    pub internal_data: *mut c_void,
}

impl pintaildb_result {
    /// The all-zero result (`memset(out, 0, sizeof(pintaildb_result))`).
    pub const fn zeroed() -> Self {
        Self {
            deprecated_column_count: 0,
            deprecated_row_count: 0,
            deprecated_rows_changed: 0,
            deprecated_columns: std::ptr::null_mut(),
            deprecated_error_message: std::ptr::null_mut(),
            internal_data: std::ptr::null_mut(),
        }
    }
}

/// The opaque handles: each is a pointer to a struct of one pointer, which C never reads. The pointer C holds
/// is that of the Rust object behind the handle ([`crate::ffi::Handle::Target`]).
macro_rules! handles {
    ($($handle:ident = $object:ident;)*) => {$(
        #[repr(C)]
        pub struct $object {
            pub internal_ptr: *mut c_void,
        }
        pub type $handle = *mut $object;
    )*};
}

handles! {
    pintaildb_instance_cache = _pintaildb_instance_cache;
    pintaildb_database = _pintaildb_database;
    pintaildb_connection = _pintaildb_connection;
    pintaildb_client_context = _pintaildb_client_context;
    pintaildb_prepared_statement = _pintaildb_prepared_statement;
    pintaildb_extracted_statements = _pintaildb_extracted_statements;
    pintaildb_pending_result = _pintaildb_pending_result;
    pintaildb_appender = _pintaildb_appender;
    pintaildb_table_description = _pintaildb_table_description;
    pintaildb_config = _pintaildb_config;
    pintaildb_logical_type = _pintaildb_logical_type;
    pintaildb_data_chunk = _pintaildb_data_chunk;
    pintaildb_value = _pintaildb_value;
    pintaildb_error_data = _pintaildb_error_data;
    pintaildb_vector = _pintaildb_vector;
    pintaildb_selection_vector = _pintaildb_selection_vector;
    pintaildb_expression = _pintaildb_expression;
    pintaildb_function_info = _pintaildb_function_info;
    pintaildb_bind_info = _pintaildb_bind_info;
    pintaildb_init_info = _pintaildb_init_info;
    pintaildb_scalar_function = _pintaildb_scalar_function;
    pintaildb_scalar_function_set = _pintaildb_scalar_function_set;
    pintaildb_aggregate_function = _pintaildb_aggregate_function;
    pintaildb_aggregate_function_set = _pintaildb_aggregate_function_set;
    pintaildb_aggregate_state = _pintaildb_aggregate_state;
    pintaildb_table_function = _pintaildb_table_function;
}

/// The callbacks of the user-defined functions. A null function pointer is `None`.
pub type pintaildb_delete_callback_t = Option<unsafe extern "C" fn(data: *mut c_void)>;
pub type pintaildb_copy_callback_t = Option<unsafe extern "C" fn(data: *mut c_void) -> *mut c_void>;
pub type pintaildb_scalar_function_bind_t = Option<unsafe extern "C" fn(info: pintaildb_bind_info)>;
pub type pintaildb_scalar_function_init_t = Option<unsafe extern "C" fn(info: pintaildb_init_info)>;
pub type pintaildb_scalar_function_t =
    Option<unsafe extern "C" fn(info: pintaildb_function_info, input: pintaildb_data_chunk, output: pintaildb_vector)>;
pub type pintaildb_aggregate_state_size = Option<unsafe extern "C" fn(info: pintaildb_function_info) -> idx_t>;
pub type pintaildb_aggregate_init_t =
    Option<unsafe extern "C" fn(info: pintaildb_function_info, state: pintaildb_aggregate_state)>;
pub type pintaildb_aggregate_destroy_t =
    Option<unsafe extern "C" fn(states: *mut pintaildb_aggregate_state, count: idx_t)>;
pub type pintaildb_aggregate_update_t = Option<
    unsafe extern "C" fn(
        info: pintaildb_function_info,
        input: pintaildb_data_chunk,
        states: *mut pintaildb_aggregate_state,
    ),
>;
pub type pintaildb_aggregate_combine_t = Option<
    unsafe extern "C" fn(
        info: pintaildb_function_info,
        source: *mut pintaildb_aggregate_state,
        target: *mut pintaildb_aggregate_state,
        count: idx_t,
    ),
>;
pub type pintaildb_aggregate_finalize_t = Option<
    unsafe extern "C" fn(
        info: pintaildb_function_info,
        source: *mut pintaildb_aggregate_state,
        result: pintaildb_vector,
        count: idx_t,
        offset: idx_t,
    ),
>;
pub type pintaildb_table_function_bind_t = Option<unsafe extern "C" fn(info: pintaildb_bind_info)>;
pub type pintaildb_table_function_init_t = Option<unsafe extern "C" fn(info: pintaildb_init_info)>;
pub type pintaildb_table_function_t =
    Option<unsafe extern "C" fn(info: pintaildb_function_info, output: pintaildb_data_chunk)>;

handles! {
    pintaildb_replacement_scan_info = _pintaildb_replacement_scan_info;
}

/// The callback of a replacement scan (`pintaildb_add_replacement_scan`).
pub type pintaildb_replacement_callback_t =
    Option<unsafe extern "C" fn(info: pintaildb_replacement_scan_info, table_name: *const c_char, data: *mut c_void)>;

pub type pintaildb_file_flag = u32;
pub const PINTAILDB_FILE_FLAG_INVALID: pintaildb_file_flag = 0;
pub const PINTAILDB_FILE_FLAG_READ: pintaildb_file_flag = 1;
pub const PINTAILDB_FILE_FLAG_WRITE: pintaildb_file_flag = 2;
pub const PINTAILDB_FILE_FLAG_CREATE: pintaildb_file_flag = 3;
pub const PINTAILDB_FILE_FLAG_CREATE_NEW: pintaildb_file_flag = 4;
pub const PINTAILDB_FILE_FLAG_APPEND: pintaildb_file_flag = 5;

pub type pintaildb_config_option_scope = u32;
pub const PINTAILDB_CONFIG_OPTION_SCOPE_INVALID: pintaildb_config_option_scope = 0;
pub const PINTAILDB_CONFIG_OPTION_SCOPE_LOCAL: pintaildb_config_option_scope = 1;
pub const PINTAILDB_CONFIG_OPTION_SCOPE_SESSION: pintaildb_config_option_scope = 2;
pub const PINTAILDB_CONFIG_OPTION_SCOPE_GLOBAL: pintaildb_config_option_scope = 3;

pub type pintaildb_catalog_entry_type = u32;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_INVALID: pintaildb_catalog_entry_type = 0;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_TABLE: pintaildb_catalog_entry_type = 1;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_SCHEMA: pintaildb_catalog_entry_type = 2;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_VIEW: pintaildb_catalog_entry_type = 3;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_INDEX: pintaildb_catalog_entry_type = 4;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_PREPARED_STATEMENT: pintaildb_catalog_entry_type = 5;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_SEQUENCE: pintaildb_catalog_entry_type = 6;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_COLLATION: pintaildb_catalog_entry_type = 7;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_TYPE: pintaildb_catalog_entry_type = 8;
pub const PINTAILDB_CATALOG_ENTRY_TYPE_DATABASE: pintaildb_catalog_entry_type = 9;

handles! {
    pintaildb_config_option = _pintaildb_config_option;
    pintaildb_create_type_info = _pintaildb_create_type_info;
    pintaildb_profiling_info = _pintaildb_profiling_info;
    pintaildb_file_open_options = _pintaildb_file_open_options;
    pintaildb_file_system = _pintaildb_file_system;
    pintaildb_file_handle = _pintaildb_file_handle;
    pintaildb_catalog = _pintaildb_catalog;
    pintaildb_catalog_entry = _pintaildb_catalog_entry;
    pintaildb_cast_function = _pintaildb_cast_function;
    pintaildb_copy_function = _pintaildb_copy_function;
    pintaildb_copy_function_bind_info = _pintaildb_copy_function_bind_info;
    pintaildb_copy_function_global_init_info = _pintaildb_copy_function_global_init_info;
    pintaildb_copy_function_sink_info = _pintaildb_copy_function_sink_info;
    pintaildb_copy_function_finalize_info = _pintaildb_copy_function_finalize_info;
    pintaildb_log_storage = _pintaildb_log_storage;
}

/// `pintaildb_task_state`: an opaque pointer.
pub type pintaildb_task_state = *mut c_void;

pub type pintaildb_cast_function_t = Option<
    unsafe extern "C" fn(
        info: pintaildb_function_info,
        count: idx_t,
        input: pintaildb_vector,
        output: pintaildb_vector,
    ) -> bool,
>;
pub type pintaildb_copy_function_bind_t = Option<unsafe extern "C" fn(info: pintaildb_copy_function_bind_info)>;
pub type pintaildb_copy_function_global_init_t =
    Option<unsafe extern "C" fn(info: pintaildb_copy_function_global_init_info)>;
pub type pintaildb_copy_function_sink_t =
    Option<unsafe extern "C" fn(info: pintaildb_copy_function_sink_info, input: pintaildb_data_chunk)>;
pub type pintaildb_copy_function_finalize_t = Option<unsafe extern "C" fn(info: pintaildb_copy_function_finalize_info)>;
pub type pintaildb_logger_write_log_entry_t = Option<
    unsafe extern "C" fn(
        extra_data: *mut c_void,
        timestamp: *mut pintaildb_timestamp,
        level: *const c_char,
        log_type: *const c_char,
        log_message: *const c_char,
    ),
>;
