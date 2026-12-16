//! The C ABI between PintailDB and its loadable extensions (version 1.0).
//!
//! Rust has no stable ABI, so an extension never sees PintailDB's Rust types: it and the host talk through the
//! `#[repr(C)]` structs here, which a Rust extension uses through the SDK (`pintaildb-extension`) and a C, C++ or Zig
//! one through `include/pintaildb_extension.h`, generated from this file ([`c_header`]).
//!
//! - A library exports [`ENTRY_POINT`], `bool pintaildb_extension_init(const pintaildb_ext_host_api *host,
//!   pintaildb_ext_info *info)`, which registers what the extension adds through the host's function table.
//! - [`HostApi`] starts with its own size and ABI version and only grows at its end: an extension built for ABI 1.2
//!   runs on a host with ABI 1.5. An extension built for a newer minor version than the host's is refused, and so is
//!   one of another major version. Every struct an extension hands the host starts with its size, so it can grow too.
//! - Data crosses a chunk at a time: a column is a host vector ([`PtVector`]), read and written through a
//!   [`PtColumn`] view of its data, validity and selection. The layouts are those of [`layout`].
//! - The side that allocates frees. Vectors, strings in them, and files belong to the host and are made and freed
//!   through it; extension state (bound functions, scans, aggregate states, sinks) is freed by the destroy function
//!   the extension gives. Messages of errors are copied by whoever receives them ([`PtError`]).
//! - A function returns `true` on success; on failure it reports through its `PtError` and returns `false`.
//!   Nothing may unwind across the boundary.
//! - Functions are called from several threads at once. A loaded library is never unloaded.
//!
//! A `.pintaildb_extension` file is the platform's shared library with a [`FOOTER_SIZE`]-byte footer appended
//! ([`footer`]), which the host reads before it loads any code.
//!
//! This crate has no logic and no `unsafe`: the SDK (`pintaildb-extension`) reads what crosses the ABI and turns it
//! into PintailDB's own types, for extensions and for the host's loader (`pintaildb-ext-host`) alike.

use std::ffi::c_void;

pub mod footer;
pub mod layout;

/// The major version of the ABI: a host loads only extensions of its own major version.
pub const ABI_VERSION_MAJOR: u32 = 1;
/// The minor version of the ABI: a host loads extensions of its minor version or an older one.
pub const ABI_VERSION_MINOR: u32 = 0;
/// `major << 16 | minor`, as [`HostApi::abi_version`], [`ExtensionInfo::abi_version`] and the footer carry it.
pub const ABI_VERSION: u32 = abi_version(ABI_VERSION_MAJOR, ABI_VERSION_MINOR);
/// The symbol a library exports.
pub const ENTRY_POINT: &str = "pintaildb_extension_init";
/// The file name extension of an extension file.
pub const FILE_EXTENSION: &str = "pintaildb_extension";

/// An ABI version as the structs carry it.
pub const fn abi_version(major: u32, minor: u32) -> u32 {
    (major << 16) | (minor & 0xffff)
}

/// The major and minor version of `version`.
pub const fn split_abi_version(version: u32) -> (u32, u32) {
    (version >> 16, version & 0xffff)
}

/// Whether a host of ABI `host` loads an extension built for ABI `extension`.
pub const fn compatible(host: u32, extension: u32) -> bool {
    let (host_major, host_minor) = split_abi_version(host);
    let (major, minor) = split_abi_version(extension);
    host_major == major && minor <= host_minor
}

/// The platform this crate is built for, as a footer names it: `osx_arm64`, `linux_amd64`, `windows_amd64`, ...
pub const fn platform() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "osx_arm64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "osx_amd64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64", target_env = "musl")) {
        "linux_amd64_musl"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux_amd64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux_arm64"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "windows_amd64"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "windows_arm64"
    } else if cfg!(all(target_os = "freebsd", target_arch = "x86_64")) {
        "freebsd_amd64"
    } else {
        "unknown"
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Type ids, error codes and flags
// ----------------------------------------------------------------------------------------------------------------

/// Type ids of [`PtType::id`]. They are PintailDB's own type ids and never change.
pub mod type_id {
    pub const INVALID: u32 = 0;
    pub const SQLNULL: u32 = 1;
    pub const ANY: u32 = 3;
    pub const BOOLEAN: u32 = 10;
    pub const TINYINT: u32 = 11;
    pub const SMALLINT: u32 = 12;
    pub const INTEGER: u32 = 13;
    pub const BIGINT: u32 = 14;
    pub const DATE: u32 = 15;
    pub const TIME: u32 = 16;
    pub const TIMESTAMP_S: u32 = 17;
    pub const TIMESTAMP_MS: u32 = 18;
    pub const TIMESTAMP: u32 = 19;
    pub const TIMESTAMP_NS: u32 = 20;
    pub const DECIMAL: u32 = 21;
    pub const FLOAT: u32 = 22;
    pub const DOUBLE: u32 = 23;
    pub const CHAR: u32 = 24;
    pub const VARCHAR: u32 = 25;
    pub const BLOB: u32 = 26;
    pub const INTERVAL: u32 = 27;
    pub const UTINYINT: u32 = 28;
    pub const USMALLINT: u32 = 29;
    pub const UINTEGER: u32 = 30;
    pub const UBIGINT: u32 = 31;
    pub const TIMESTAMP_TZ: u32 = 32;
    pub const TIMESTAMP_TZ_NS: u32 = 33;
    pub const TIME_TZ: u32 = 34;
    pub const TIME_NS: u32 = 35;
    pub const BIT: u32 = 36;
    pub const BIGNUM: u32 = 39;
    pub const UHUGEINT: u32 = 49;
    pub const HUGEINT: u32 = 50;
    pub const UUID: u32 = 54;
    pub const GEOMETRY: u32 = 60;
    /// children: the members, with their names
    pub const STRUCT: u32 = 100;
    /// one child
    pub const LIST: u32 = 101;
    /// two children: the key and the value
    pub const MAP: u32 = 102;
    /// no children; the names are the values
    pub const ENUM: u32 = 104;
    /// children: the members, with their names (the tag is not one of them)
    pub const UNION: u32 = 107;
    /// one child, and [`super::PtType::array_size`]
    pub const ARRAY: u32 = 108;
    pub const VARIANT: u32 = 109;
}

/// Error codes of [`PtError`]: the kinds of PintailDB's errors, which decide the prefix of the message a query
/// shows ("Binder Error: ...").
pub mod error_code {
    pub const INVALID: u32 = 0;
    pub const OUT_OF_RANGE: u32 = 1;
    pub const CONVERSION: u32 = 2;
    pub const UNKNOWN_TYPE: u32 = 3;
    pub const DECIMAL: u32 = 4;
    pub const MISMATCH_TYPE: u32 = 5;
    pub const DIVIDE_BY_ZERO: u32 = 6;
    pub const OBJECT_SIZE: u32 = 7;
    pub const INVALID_TYPE: u32 = 8;
    pub const SERIALIZATION: u32 = 9;
    pub const TRANSACTION: u32 = 10;
    pub const NOT_IMPLEMENTED: u32 = 11;
    pub const EXPRESSION: u32 = 12;
    pub const CATALOG: u32 = 13;
    pub const PARSER: u32 = 14;
    pub const PLANNER: u32 = 15;
    pub const SCHEDULER: u32 = 16;
    pub const EXECUTOR: u32 = 17;
    pub const CONSTRAINT: u32 = 18;
    pub const INDEX: u32 = 19;
    pub const STAT: u32 = 20;
    pub const CONNECTION: u32 = 21;
    pub const SYNTAX: u32 = 22;
    pub const SETTINGS: u32 = 23;
    pub const BINDER: u32 = 24;
    pub const OPTIMIZER: u32 = 25;
    pub const NULL_POINTER: u32 = 26;
    pub const IO: u32 = 27;
    pub const INTERRUPT: u32 = 28;
    pub const FATAL: u32 = 29;
    pub const INTERNAL: u32 = 30;
    pub const INVALID_INPUT: u32 = 31;
    pub const OUT_OF_MEMORY: u32 = 32;
    pub const PERMISSION: u32 = 33;
    pub const PARAMETER_NOT_RESOLVED: u32 = 34;
    pub const PARAMETER_NOT_ALLOWED: u32 = 35;
    pub const DEPENDENCY: u32 = 36;
    pub const HTTP: u32 = 37;
    pub const MISSING_EXTENSION: u32 = 38;
    pub const AUTOLOAD: u32 = 39;
    pub const SEQUENCE: u32 = 40;
    pub const INVALID_CONFIGURATION: u32 = 41;
    pub const DATA_CORRUPTION: u32 = 42;
    pub const RESOURCE_IN_USE: u32 = 43;
}

/// Bits of [`PtScalarFunction::flags`].
pub mod scalar_flags {
    /// a NULL argument does not make the result NULL by itself: the function sees it
    pub const SPECIAL_NULL_HANDLING: u64 = 1 << 0;
    /// the function may give another result for the same arguments (`random()`)
    pub const VOLATILE: u64 = 1 << 1;
}

/// Bits of [`PtTableFunction::flags`].
pub mod table_flags {
    /// `init` gets the columns the query reads, and the scan outputs only those, in that order
    pub const PROJECTION_PUSHDOWN: u64 = 1 << 0;
}

/// Bits of [`PtSetting::flags`].
pub mod setting_flags {
    /// a `SET` without a scope sets the value for the database, not for the session
    pub const GLOBAL_DEFAULT: u64 = 1 << 0;
}

/// Results of [`PtReplacementScan::scan`].
pub mod replacement_result {
    /// the scan has nothing for the name
    pub const NONE: i32 = 0;
    /// the scan set what to read in place of the table
    pub const REPLACED: i32 = 1;
    /// the scan failed; the error says why
    pub const ERROR: i32 = -1;
}

/// Bits of [`HostApi::keyword_categories`].
pub mod keyword {
    pub const UNRESERVED: u32 = 1 << 0;
    pub const RESERVED: u32 = 1 << 1;
    /// a function-name or type-name keyword
    pub const TYPE_FUNC: u32 = 1 << 2;
    pub const COL_NAME: u32 = 1 << 3;
    pub const TYPE_NAME: u32 = 1 << 4;
    pub const BARE_LABEL: u32 = 1 << 5;
}

// ----------------------------------------------------------------------------------------------------------------
// Structs
// ----------------------------------------------------------------------------------------------------------------

/// The C declaration of each struct, in the order the header gives them.
const STRUCTS: &[(&str, &str)] = &[
    (PtStr::C_NAME, PtStr::C_DECL),
    (PtError::C_NAME, PtError::C_DECL),
    (PtType::C_NAME, PtType::C_DECL),
    (PtColumn::C_NAME, PtColumn::C_DECL),
    (PtChunk::C_NAME, PtChunk::C_DECL),
    (PtScalarBindInput::C_NAME, PtScalarBindInput::C_DECL),
    (PtScalarFunction::C_NAME, PtScalarFunction::C_DECL),
    (PtTableBindInput::C_NAME, PtTableBindInput::C_DECL),
    (PtTableFunction::C_NAME, PtTableFunction::C_DECL),
    (PtAggregateFunction::C_NAME, PtAggregateFunction::C_DECL),
    (PtCopyToBindInput::C_NAME, PtCopyToBindInput::C_DECL),
    (PtCopyFunction::C_NAME, PtCopyFunction::C_DECL),
    (PtReplacementScan::C_NAME, PtReplacementScan::C_DECL),
    (PtSetting::C_NAME, PtSetting::C_DECL),
    (ExtensionInfo::C_NAME, ExtensionInfo::C_DECL),
    (HostApi::C_NAME, HostApi::C_DECL),
];

/// The opaque types: what the host owns and the extension only holds pointers to.
const OPAQUE: &[(&str, &str)] = &[
    ("pintaildb_ext_vector", "a vector of the host: a column of values"),
    (
        "pintaildb_ext_table_binding",
        "what the bind of a table function gives: its columns and cardinality",
    ),
    (
        "pintaildb_ext_replacement",
        "what a replacement scan reads in place of a table",
    ),
    ("pintaildb_ext_file", "a file the host opened"),
];

macro_rules! abi_struct {
    (
        $(#[doc = $doc:literal])*
        $name:ident => $cname:literal {
            $( $(#[doc = $fdoc:literal])* $field:ident [$cdecl:literal] : $ty:ty ),* $(,)?
        }
    ) => {
        $(#[doc = $doc])*
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct $name {
            $( $(#[doc = $fdoc])* pub $field: $ty, )*
        }

        impl $name {
            /// The struct's name in C.
            pub const C_NAME: &'static str = $cname;
            /// The struct's definition in C.
            pub const C_DECL: &'static str = concat!(
                $("//", $doc, "\n",)*
                "struct ", $cname, " {\n",
                $( $("    //", $fdoc, "\n",)* "    ", $cdecl, ";\n", )*
                "};\n"
            );
        }
    };
}

/// An opaque vector of the host.
#[repr(C)]
pub struct PtVector {
    _private: [u8; 0],
}

/// What the bind of a table function gives, which it adds to through [`HostApi::table_binding_add_column`].
#[repr(C)]
pub struct PtTableBinding {
    _private: [u8; 0],
}

/// What a replacement scan sets through [`HostApi::replacement_set_function`].
#[repr(C)]
pub struct PtReplacement {
    _private: [u8; 0],
}

/// A file the host opened for the extension.
#[repr(C)]
pub struct PtFile {
    _private: [u8; 0],
}

abi_struct! {
    /// UTF-8 text (or bytes) that the side that gives it keeps alive for as long as the call that takes it.
    PtStr => "pintaildb_ext_str" {
        ptr ["const uint8_t *ptr"]: *const u8,
        len ["uint64_t len"]: u64,
    }
}

impl PtStr {
    pub const EMPTY: PtStr = PtStr {
        ptr: std::ptr::null(),
        len: 0,
    };

    /// A view of `text`, which must outlive the uses of the view.
    pub fn new(text: &str) -> PtStr {
        PtStr::from_bytes(text.as_bytes())
    }

    /// A view of `bytes`, which must outlive the uses of the view.
    pub fn from_bytes(bytes: &[u8]) -> PtStr {
        PtStr {
            ptr: bytes.as_ptr(),
            len: bytes.len() as u64,
        }
    }
}

/// The function that receives an error: `context` and the code and message of the error, which it copies.
pub type ErrorSetFn = unsafe extern "C" fn(context: *mut c_void, code: u32, message: PtStr);

abi_struct! {
    /// Where a function reports why it failed: it calls `set` with `context`, and the receiver copies the message.
    PtError => "pintaildb_ext_error" {
        context ["void *context"]: *mut c_void,
        set ["void (*set)(void *context, uint32_t code, pintaildb_ext_str message)"]: ErrorSetFn,
    }
}

abi_struct! {
    /// A type. Its children, names and alias live as long as whatever handed it over says.
    PtType => "pintaildb_ext_type" {
        /// a [`type_id`]
        id ["uint32_t id"]: u32,
        /// DECIMAL: the width
        width ["uint8_t width"]: u8,
        /// DECIMAL: the scale
        scale ["uint8_t scale"]: u8,
        reserved ["uint16_t reserved"]: u16,
        /// ARRAY: the number of elements
        array_size ["uint64_t array_size"]: u64,
        /// LIST, ARRAY: 1; MAP: 2 (key and value); STRUCT, UNION: the members; ENUM: the values
        child_count ["uint64_t child_count"]: u64,
        /// the types of the children (none for ENUM)
        children ["const pintaildb_ext_type *children"]: *const PtType,
        /// STRUCT, UNION: the names of the members; ENUM: the values; else null
        child_names ["const pintaildb_ext_str *child_names"]: *const PtStr,
        /// the name of a type known by another name (`CREATE TYPE`); empty if none
        alias ["pintaildb_ext_str alias"]: PtStr,
    }
}

abi_struct! {
    /// A view of a host vector, from [`HostApi::vector_view`]. A function that changes the vector (its strings, its
    /// list size) may move its buffers: take the view again after one.
    PtColumn => "pintaildb_ext_column" {
        /// the vector
        vector ["pintaildb_ext_vector *vector"]: *mut PtVector,
        /// its type, which lives as long as the vector
        type_ ["const pintaildb_ext_type *type"]: *const PtType,
        /// the rows in use: those of the chunk, or of a list's child the list size
        count ["uint64_t count"]: u64,
        /// the rows there is room for
        capacity ["uint64_t capacity"]: u64,
        /// the values, in the layout of [`layout`] for the type; null for a STRUCT
        data ["void *data"]: *mut c_void,
        /// a bit per row, 1 for valid, in 64-bit words; null if every row is valid. Written through
        /// [`HostApi::vector_set_null`], never directly
        validity ["const uint64_t *validity"]: *const u64,
        /// row `i` is at `data[sel[i]]`; null for row `i` at `data[i]`
        sel ["const uint32_t *sel"]: *const u32,
    }
}

abi_struct! {
    /// Rows of several columns.
    PtChunk => "pintaildb_ext_chunk" {
        /// the rows; a table function's `next` sets it
        count ["uint64_t count"]: u64,
        /// room for this many rows in each column
        capacity ["uint64_t capacity"]: u64,
        column_count ["uint64_t column_count"]: u64,
        columns ["pintaildb_ext_vector *const *columns"]: *const *mut PtVector,
    }
}

/// `bind` of a scalar function.
pub type ScalarBindFn = unsafe extern "C" fn(
    data: *mut c_void,
    input: *const PtScalarBindInput,
    bound: *mut *mut c_void,
    error: *const PtError,
) -> bool;
/// `execute` of a scalar function.
pub type ScalarExecuteFn = unsafe extern "C" fn(
    data: *mut c_void,
    bound: *mut c_void,
    arguments: *const PtChunk,
    result: *mut PtVector,
    error: *const PtError,
) -> bool;
/// A destroy function of extension state: `data` is the function's, `state` what it made.
pub type DestroyStateFn = unsafe extern "C" fn(data: *mut c_void, state: *mut c_void);
/// The destroy function of a function's own data.
pub type DestroyFn = unsafe extern "C" fn(data: *mut c_void);

abi_struct! {
    /// What the bind of a scalar function sees.
    PtScalarBindInput => "pintaildb_ext_scalar_bind_input" {
        size ["uint64_t size"]: u64,
        argument_count ["uint64_t argument_count"]: u64,
        /// the types of the arguments, after their casts to the parameters
        argument_types ["const pintaildb_ext_type *argument_types"]: *const PtType,
        /// for each argument, a vector of one row with its value if it is a constant, else null
        constants ["pintaildb_ext_vector *const *constants"]: *const *mut PtVector,
    }
}

abi_struct! {
    /// A scalar function overload, for [`HostApi::register_scalar`]. The host copies what it needs; `data` is the
    /// extension's, given back to each callback, and freed by `destroy` once the host is done with the function.
    PtScalarFunction => "pintaildb_ext_scalar_function" {
        size ["uint64_t size"]: u64,
        name ["pintaildb_ext_str name"]: PtStr,
        argument_count ["uint64_t argument_count"]: u64,
        arguments ["const pintaildb_ext_type *arguments"]: *const PtType,
        /// the type of any number of arguments after `arguments`; null if none
        varargs ["const pintaildb_ext_type *varargs"]: *const PtType,
        return_type ["const pintaildb_ext_type *return_type"]: *const PtType,
        /// [`scalar_flags`]
        flags ["uint64_t flags"]: u64,
        data ["void *data"]: *mut c_void,
        /// optional: binds a call, setting `*bound`, which `execute` gets and `destroy_bound` frees
        bind ["bool (*bind)(void *data, const pintaildb_ext_scalar_bind_input *input, void **bound, const pintaildb_ext_error *error)"]: Option<ScalarBindFn>,
        /// the results of the rows of `arguments` into `result`, a flat vector with room for every row
        execute ["bool (*execute)(void *data, void *bound, const pintaildb_ext_chunk *arguments, pintaildb_ext_vector *result, const pintaildb_ext_error *error)"]: Option<ScalarExecuteFn>,
        destroy_bound ["void (*destroy_bound)(void *data, void *bound)"]: Option<DestroyStateFn>,
        destroy ["void (*destroy)(void *data)"]: Option<DestroyFn>,
    }
}

abi_struct! {
    /// What the bind of a table function sees. Each value is a vector of one row.
    PtTableBindInput => "pintaildb_ext_table_bind_input" {
        size ["uint64_t size"]: u64,
        parameter_count ["uint64_t parameter_count"]: u64,
        /// the positional parameters, cast to the overload's types
        parameters ["pintaildb_ext_vector *const *parameters"]: *const *mut PtVector,
        named_count ["uint64_t named_count"]: u64,
        /// the named parameters the call gives, cast to their types
        named_names ["const pintaildb_ext_str *named_names"]: *const PtStr,
        named_values ["pintaildb_ext_vector *const *named_values"]: *const *mut PtVector,
        /// for COPY FROM: the columns it reads into, which are to be the function's; else none
        expected_count ["uint64_t expected_count"]: u64,
        expected_names ["const pintaildb_ext_str *expected_names"]: *const PtStr,
        expected_types ["const pintaildb_ext_type *expected_types"]: *const PtType,
    }
}

/// `bind` of a table function.
pub type TableBindFn = unsafe extern "C" fn(
    data: *mut c_void,
    input: *const PtTableBindInput,
    binding: *mut PtTableBinding,
    bound: *mut *mut c_void,
    error: *const PtError,
) -> bool;
/// `init` of a table function.
pub type TableInitFn = unsafe extern "C" fn(
    data: *mut c_void,
    bound: *mut c_void,
    column_ids: *const u64,
    column_count: u64,
    run: *mut *mut c_void,
    error: *const PtError,
) -> bool;
/// `next` of a table function.
pub type TableNextFn = unsafe extern "C" fn(
    data: *mut c_void,
    bound: *mut c_void,
    run: *mut c_void,
    output: *mut PtChunk,
    error: *const PtError,
) -> bool;

abi_struct! {
    /// A table function overload, for [`HostApi::register_table`].
    PtTableFunction => "pintaildb_ext_table_function" {
        size ["uint64_t size"]: u64,
        name ["pintaildb_ext_str name"]: PtStr,
        argument_count ["uint64_t argument_count"]: u64,
        arguments ["const pintaildb_ext_type *arguments"]: *const PtType,
        named_count ["uint64_t named_count"]: u64,
        named_names ["const pintaildb_ext_str *named_names"]: *const PtStr,
        named_types ["const pintaildb_ext_type *named_types"]: *const PtType,
        /// [`table_flags`]
        flags ["uint64_t flags"]: u64,
        data ["void *data"]: *mut c_void,
        /// adds the columns to `binding` and sets `*bound`
        bind ["bool (*bind)(void *data, const pintaildb_ext_table_bind_input *input, pintaildb_ext_table_binding *binding, void **bound, const pintaildb_ext_error *error)"]: Option<TableBindFn>,
        /// starts a scan of the columns `column_ids` (all of them without projection pushdown), setting `*run`
        init ["bool (*init)(void *data, void *bound, const uint64_t *column_ids, uint64_t column_count, void **run, const pintaildb_ext_error *error)"]: Option<TableInitFn>,
        /// the next rows into `output`, setting its count; none when the scan is done
        next ["bool (*next)(void *data, void *bound, void *run, pintaildb_ext_chunk *output, const pintaildb_ext_error *error)"]: Option<TableNextFn>,
        destroy_run ["void (*destroy_run)(void *data, void *run)"]: Option<DestroyStateFn>,
        destroy_bound ["void (*destroy_bound)(void *data, void *bound)"]: Option<DestroyStateFn>,
        destroy ["void (*destroy)(void *data)"]: Option<DestroyFn>,
    }
}

/// `state_new` of an aggregate.
pub type AggregateStateNewFn =
    unsafe extern "C" fn(data: *mut c_void, state: *mut *mut c_void, error: *const PtError) -> bool;
/// `update` of an aggregate.
pub type AggregateUpdateFn = unsafe extern "C" fn(
    data: *mut c_void,
    input: *const PtChunk,
    states: *const *mut c_void,
    state_count: u64,
    rows: *const u64,
    error: *const PtError,
) -> bool;
/// `combine` of an aggregate.
pub type AggregateCombineFn = unsafe extern "C" fn(
    data: *mut c_void,
    sources: *const *mut c_void,
    targets: *const *mut c_void,
    count: u64,
    error: *const PtError,
) -> bool;
/// `finalize` of an aggregate.
pub type AggregateFinalizeFn = unsafe extern "C" fn(
    data: *mut c_void,
    states: *const *mut c_void,
    count: u64,
    result: *mut PtVector,
    error: *const PtError,
) -> bool;

abi_struct! {
    /// An aggregate function overload, for [`HostApi::register_aggregate`].
    PtAggregateFunction => "pintaildb_ext_aggregate_function" {
        size ["uint64_t size"]: u64,
        name ["pintaildb_ext_str name"]: PtStr,
        argument_count ["uint64_t argument_count"]: u64,
        arguments ["const pintaildb_ext_type *arguments"]: *const PtType,
        return_type ["const pintaildb_ext_type *return_type"]: *const PtType,
        data ["void *data"]: *mut c_void,
        /// a new state of a group
        state_new ["bool (*state_new)(void *data, void **state, const pintaildb_ext_error *error)"]: Option<AggregateStateNewFn>,
        state_destroy ["void (*state_destroy)(void *data, void *state)"]: Option<DestroyStateFn>,
        /// adds the rows of `input` to the states: row `i` goes to `states[rows[i]]`
        update ["bool (*update)(void *data, const pintaildb_ext_chunk *input, void *const *states, uint64_t state_count, const uint64_t *rows, const pintaildb_ext_error *error)"]: Option<AggregateUpdateFn>,
        /// `sources[i]` into `targets[i]`
        combine ["bool (*combine)(void *data, void *const *sources, void *const *targets, uint64_t count, const pintaildb_ext_error *error)"]: Option<AggregateCombineFn>,
        /// the result of `states[i]` into row `i` of `result`
        finalize ["bool (*finalize)(void *data, void *const *states, uint64_t count, pintaildb_ext_vector *result, const pintaildb_ext_error *error)"]: Option<AggregateFinalizeFn>,
        destroy ["void (*destroy)(void *data)"]: Option<DestroyFn>,
    }
}

abi_struct! {
    /// What the bind of a COPY TO sees: the columns, and the options of the COPY (without FORMAT) as written, each
    /// with its values (vectors of one row).
    PtCopyToBindInput => "pintaildb_ext_copy_to_bind_input" {
        size ["uint64_t size"]: u64,
        column_count ["uint64_t column_count"]: u64,
        names ["const pintaildb_ext_str *names"]: *const PtStr,
        types ["const pintaildb_ext_type *types"]: *const PtType,
        option_count ["uint64_t option_count"]: u64,
        option_names ["const pintaildb_ext_str *option_names"]: *const PtStr,
        /// how many values each option has
        option_value_counts ["const uint64_t *option_value_counts"]: *const u64,
        /// the values of all the options, one after the other
        option_values ["pintaildb_ext_vector *const *option_values"]: *const *mut PtVector,
    }
}

/// `to_bind` of a copy function.
pub type CopyToBindFn = unsafe extern "C" fn(
    data: *mut c_void,
    input: *const PtCopyToBindInput,
    bound: *mut *mut c_void,
    error: *const PtError,
) -> bool;
/// `to_init` of a copy function.
pub type CopyToInitFn = unsafe extern "C" fn(
    data: *mut c_void,
    bound: *mut c_void,
    path: PtStr,
    sink: *mut *mut c_void,
    error: *const PtError,
) -> bool;
/// `to_sink` of a copy function.
pub type CopyToSinkFn = unsafe extern "C" fn(
    data: *mut c_void,
    bound: *mut c_void,
    sink: *mut c_void,
    chunk: *const PtChunk,
    error: *const PtError,
) -> bool;
/// `to_finalize` of a copy function.
pub type CopyToFinalizeFn =
    unsafe extern "C" fn(data: *mut c_void, bound: *mut c_void, sink: *mut c_void, error: *const PtError) -> bool;

abi_struct! {
    /// A copy function, for [`HostApi::register_copy`]: what `COPY ... (FORMAT name)` runs.
    PtCopyFunction => "pintaildb_ext_copy_function" {
        size ["uint64_t size"]: u64,
        name ["pintaildb_ext_str name"]: PtStr,
        data ["void *data"]: *mut c_void,
        /// optional, with the rest of `to_*`: binds a COPY TO, setting `*bound`
        to_bind ["bool (*to_bind)(void *data, const pintaildb_ext_copy_to_bind_input *input, void **bound, const pintaildb_ext_error *error)"]: Option<CopyToBindFn>,
        /// starts writing the file at `path`, setting `*sink`
        to_init ["bool (*to_init)(void *data, void *bound, pintaildb_ext_str path, void **sink, const pintaildb_ext_error *error)"]: Option<CopyToInitFn>,
        to_sink ["bool (*to_sink)(void *data, void *bound, void *sink, const pintaildb_ext_chunk *chunk, const pintaildb_ext_error *error)"]: Option<CopyToSinkFn>,
        /// after the last rows
        to_finalize ["bool (*to_finalize)(void *data, void *bound, void *sink, const pintaildb_ext_error *error)"]: Option<CopyToFinalizeFn>,
        to_destroy_sink ["void (*to_destroy_sink)(void *data, void *sink)"]: Option<DestroyStateFn>,
        to_destroy_bound ["void (*to_destroy_bound)(void *data, void *bound)"]: Option<DestroyStateFn>,
        /// optional: the table function COPY FROM reads the file with (it gets the path as its parameter and the
        /// columns of the table as the expected ones); the host registers it with the copy function, not by name
        copy_from ["const pintaildb_ext_table_function *copy_from"]: *const PtTableFunction,
        destroy ["void (*destroy)(void *data)"]: Option<DestroyFn>,
    }
}

/// `scan` of a replacement scan.
pub type ReplacementScanFn = unsafe extern "C" fn(
    data: *mut c_void,
    table_name: PtStr,
    replacement: *mut PtReplacement,
    error: *const PtError,
) -> i32;

abi_struct! {
    /// A replacement scan, for [`HostApi::register_replacement_scan`]: what to read for a table name the catalog
    /// does not have.
    PtReplacementScan => "pintaildb_ext_replacement_scan" {
        size ["uint64_t size"]: u64,
        data ["void *data"]: *mut c_void,
        /// a [`replacement_result`]; with REPLACED it has called [`HostApi::replacement_set_function`]
        scan ["int32_t (*scan)(void *data, pintaildb_ext_str table_name, pintaildb_ext_replacement *replacement, const pintaildb_ext_error *error)"]: Option<ReplacementScanFn>,
        destroy ["void (*destroy)(void *data)"]: Option<DestroyFn>,
    }
}

abi_struct! {
    /// A setting, for [`HostApi::register_setting`]: `SET name = ...` and `current_setting('name')`.
    PtSetting => "pintaildb_ext_setting" {
        size ["uint64_t size"]: u64,
        name ["pintaildb_ext_str name"]: PtStr,
        description ["pintaildb_ext_str description"]: PtStr,
        /// a vector of one row: the value the setting starts with, whose type is the setting's
        default_value ["pintaildb_ext_vector *default_value"]: *mut PtVector,
        /// [`setting_flags`]
        flags ["uint64_t flags"]: u64,
    }
}

abi_struct! {
    /// What the host gives the entry point, and the extension fills in.
    ExtensionInfo => "pintaildb_ext_info" {
        /// the host's size of this struct
        size ["uint64_t size"]: u64,
        /// the host's, for the registering functions
        context ["void *context"]: *mut c_void,
        /// where the entry point reports why it failed
        error ["pintaildb_ext_error error"]: PtError,
        /// set by the extension: the ABI version it was built for
        abi_version ["uint32_t abi_version"]: u32,
        reserved ["uint32_t reserved"]: u32,
        /// set by the extension: its name and version, which live as long as the library
        name ["pintaildb_ext_str name"]: PtStr,
        version ["pintaildb_ext_str version"]: PtStr,
    }
}

/// [`HostApi::register_scalar`] and the other registering functions.
pub type RegisterFn<T> = unsafe extern "C" fn(info: *mut ExtensionInfo, function: *const T) -> bool;

abi_struct! {
    /// The host's function table. It only grows at its end: check `size` (or `abi_version`) before calling a
    /// function a later minor version added. Valid for as long as the process runs.
    HostApi => "pintaildb_ext_host_api" {
        size ["uint64_t size"]: u64,
        /// the host's ABI version
        abi_version ["uint32_t abi_version"]: u32,
        reserved ["uint32_t reserved"]: u32,
        /// the host's platform and PintailDB version
        platform ["pintaildb_ext_str platform"]: PtStr,
        host_version ["pintaildb_ext_str host_version"]: PtStr,

        // registering, from the entry point only; a failure is in `info->error`
        register_scalar ["bool (*register_scalar)(pintaildb_ext_info *info, const pintaildb_ext_scalar_function *function)"]: RegisterFn<PtScalarFunction>,
        register_table ["bool (*register_table)(pintaildb_ext_info *info, const pintaildb_ext_table_function *function)"]: RegisterFn<PtTableFunction>,
        register_aggregate ["bool (*register_aggregate)(pintaildb_ext_info *info, const pintaildb_ext_aggregate_function *function)"]: RegisterFn<PtAggregateFunction>,
        register_copy ["bool (*register_copy)(pintaildb_ext_info *info, const pintaildb_ext_copy_function *function)"]: RegisterFn<PtCopyFunction>,
        register_replacement_scan ["bool (*register_replacement_scan)(pintaildb_ext_info *info, const pintaildb_ext_replacement_scan *scan)"]: RegisterFn<PtReplacementScan>,
        register_setting ["bool (*register_setting)(pintaildb_ext_info *info, const pintaildb_ext_setting *setting)"]: RegisterFn<PtSetting>,

        /// a flat vector of `capacity` rows, all valid; null for a type the host has no vectors of
        vector_new ["pintaildb_ext_vector *(*vector_new)(const pintaildb_ext_type *type, uint64_t capacity)"]: unsafe extern "C" fn(ty: *const PtType, capacity: u64) -> *mut PtVector,
        /// frees a vector from `vector_new`, `setting_get` or `file_glob`
        vector_free ["void (*vector_free)(pintaildb_ext_vector *vector)"]: unsafe extern "C" fn(vector: *mut PtVector),
        /// a view of the vector's data
        vector_view ["void (*vector_view)(pintaildb_ext_vector *vector, pintaildb_ext_column *view)"]: unsafe extern "C" fn(vector: *mut PtVector, view: *mut PtColumn),
        /// child `index` of a STRUCT or UNION (the tag is child 0 of a UNION), the child of a LIST, MAP or ARRAY;
        /// it lives as long as the vector
        vector_child ["pintaildb_ext_vector *(*vector_child)(pintaildb_ext_vector *vector, uint64_t index)"]: unsafe extern "C" fn(vector: *mut PtVector, index: u64) -> *mut PtVector,
        /// makes row `row` NULL or valid (a NULL STRUCT or ARRAY row also makes its children's rows NULL)
        vector_set_null ["void (*vector_set_null)(pintaildb_ext_vector *vector, uint64_t row, bool null)"]: unsafe extern "C" fn(vector: *mut PtVector, row: u64, null: bool),
        /// copies `count` strings into rows `start..` of a VARCHAR, BLOB or BIT vector; a string with a null pointer
        /// makes its row NULL, any other row valid
        vector_set_strings ["void (*vector_set_strings)(pintaildb_ext_vector *vector, uint64_t start, uint64_t count, const pintaildb_ext_str *strings)"]: unsafe extern "C" fn(vector: *mut PtVector, start: u64, count: u64, strings: *const PtStr),
        /// room for `capacity` rows in the child of a LIST or MAP
        vector_list_reserve ["void (*vector_list_reserve)(pintaildb_ext_vector *vector, uint64_t capacity)"]: unsafe extern "C" fn(vector: *mut PtVector, capacity: u64),
        /// the rows of the child of a LIST or MAP in use
        vector_list_set_size ["void (*vector_list_set_size)(pintaildb_ext_vector *vector, uint64_t size)"]: unsafe extern "C" fn(vector: *mut PtVector, size: u64),
        /// casts `count` rows of `source` into `target`, a vector of the type to cast to; with `try_cast` a row that
        /// does not cast is NULL, else it is the error
        vector_cast ["bool (*vector_cast)(pintaildb_ext_vector *source, pintaildb_ext_vector *target, uint64_t count, bool try_cast, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(source: *mut PtVector, target: *mut PtVector, count: u64, try_cast: bool, error: *const PtError) -> bool,

        /// adds a column to what a table function's bind gives
        table_binding_add_column ["void (*table_binding_add_column)(pintaildb_ext_table_binding *binding, pintaildb_ext_str name, const pintaildb_ext_type *type)"]: unsafe extern "C" fn(binding: *mut PtTableBinding, name: PtStr, ty: *const PtType),
        /// how many rows the scan gives, and whether exactly
        table_binding_set_cardinality ["void (*table_binding_set_cardinality)(pintaildb_ext_table_binding *binding, uint64_t rows, bool exact)"]: unsafe extern "C" fn(binding: *mut PtTableBinding, rows: u64, exact: bool),
        /// what a replacement scan reads: the table function `name` with `parameters` (vectors of one row)
        replacement_set_function ["void (*replacement_set_function)(pintaildb_ext_replacement *replacement, pintaildb_ext_str name, pintaildb_ext_vector *const *parameters, uint64_t count)"]: unsafe extern "C" fn(replacement: *mut PtReplacement, name: PtStr, parameters: *const *mut PtVector, count: u64),

        /// the value of a setting for the query being bound, as a new vector of one row (freed with `vector_free`);
        /// false with no error if there is no such setting
        setting_get ["bool (*setting_get)(pintaildb_ext_str name, pintaildb_ext_vector **value, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(name: PtStr, value: *mut *mut PtVector, error: *const PtError) -> bool,
        /// [`keyword`] bits of a word: whether it is a keyword of PintailDB's SQL, and which kind
        keyword_categories ["uint32_t (*keyword_categories)(pintaildb_ext_str word)"]: unsafe extern "C" fn(word: PtStr) -> u32,

        /// opens a file to read through the query's file system (local, http, s3, ...)
        file_open ["bool (*file_open)(pintaildb_ext_str path, pintaildb_ext_file **file, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(path: PtStr, file: *mut *mut PtFile, error: *const PtError) -> bool,
        /// the size of a file opened to read
        file_size ["uint64_t (*file_size)(pintaildb_ext_file *file)"]: unsafe extern "C" fn(file: *mut PtFile) -> u64,
        /// reads up to `length` bytes from `offset`, setting how many it read (fewer only at the end)
        file_read_at ["bool (*file_read_at)(pintaildb_ext_file *file, uint64_t offset, uint8_t *buffer, uint64_t length, uint64_t *read, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(file: *mut PtFile, offset: u64, buffer: *mut u8, length: u64, read: *mut u64, error: *const PtError) -> bool,
        /// creates a file to write from its start (replacing one that is there)
        file_create ["bool (*file_create)(pintaildb_ext_str path, pintaildb_ext_file **file, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(path: PtStr, file: *mut *mut PtFile, error: *const PtError) -> bool,
        /// appends bytes to a file created to write
        file_write ["bool (*file_write)(pintaildb_ext_file *file, const uint8_t *bytes, uint64_t length, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(file: *mut PtFile, bytes: *const u8, length: u64, error: *const PtError) -> bool,
        /// completes a file created to write (a remote file's upload)
        file_finish ["bool (*file_finish)(pintaildb_ext_file *file, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(file: *mut PtFile, error: *const PtError) -> bool,
        /// closes a file; one created to write and not finished is abandoned
        file_close ["void (*file_close)(pintaildb_ext_file *file)"]: unsafe extern "C" fn(file: *mut PtFile),
        /// the files a glob pattern names, as a new VARCHAR vector (freed with `vector_free`)
        file_glob ["bool (*file_glob)(pintaildb_ext_str pattern, pintaildb_ext_vector **files, const pintaildb_ext_error *error)"]: unsafe extern "C" fn(pattern: PtStr, files: *mut *mut PtVector, error: *const PtError) -> bool,
        /// whether something is at `path`, setting its size
        file_exists ["bool (*file_exists)(pintaildb_ext_str path, uint64_t *size)"]: unsafe extern "C" fn(path: PtStr, size: *mut u64) -> bool,
    }
}

/// The entry point a library exports.
pub type ExtensionInitFn = unsafe extern "C" fn(host: *const HostApi, info: *mut ExtensionInfo) -> bool;

/// The C header, `include/pintaildb_extension.h`.
pub fn c_header() -> String {
    let mut out = String::new();
    out.push_str(
        "// pintaildb_extension.h: the C ABI of PintailDB's loadable extensions.\n\
         // Generated from crates/pintaildb-extension-abi/src/lib.rs by its tests; do not edit.\n\
         // The rules (who frees what, versions, threads) are in that file's documentation.\n\n\
         #ifndef PINTAILDB_EXTENSION_H\n#define PINTAILDB_EXTENSION_H\n\n\
         #include <stdbool.h>\n#include <stdint.h>\n\n\
         #ifdef __cplusplus\nextern \"C\" {\n#endif\n\n",
    );
    out.push_str(&format!(
        "#define PINTAILDB_EXT_ABI_VERSION_MAJOR {ABI_VERSION_MAJOR}\n"
    ));
    out.push_str(&format!(
        "#define PINTAILDB_EXT_ABI_VERSION_MINOR {ABI_VERSION_MINOR}\n"
    ));
    out.push_str("#define PINTAILDB_EXT_ABI_VERSION ((PINTAILDB_EXT_ABI_VERSION_MAJOR << 16) | PINTAILDB_EXT_ABI_VERSION_MINOR)\n");
    out.push_str(&format!(
        "#define PINTAILDB_EXT_FOOTER_SIZE {}\n\n",
        footer::FOOTER_SIZE
    ));
    let consts: &[(&str, &[(&str, i64)])] = &[
        ("PINTAILDB_EXT_TYPE_", TYPE_IDS),
        ("PINTAILDB_EXT_ERROR_", ERROR_CODES),
        ("PINTAILDB_EXT_SCALAR_", SCALAR_FLAGS),
        ("PINTAILDB_EXT_TABLE_", TABLE_FLAGS),
        ("PINTAILDB_EXT_SETTING_", SETTING_FLAGS),
        ("PINTAILDB_EXT_REPLACEMENT_", REPLACEMENT_RESULTS),
        ("PINTAILDB_EXT_KEYWORD_", KEYWORDS),
    ];
    for (prefix, values) in consts {
        for (name, value) in *values {
            out.push_str(&format!("#define {prefix}{name} {value}\n"));
        }
        out.push('\n');
    }
    for (name, doc) in OPAQUE {
        out.push_str(&format!("// {doc}\ntypedef struct {name} {name};\n"));
    }
    for (name, _) in STRUCTS {
        out.push_str(&format!("typedef struct {name} {name};\n"));
    }
    out.push('\n');
    for (_, decl) in STRUCTS {
        out.push_str(decl);
        out.push('\n');
    }
    out.push_str(
        "// The entry point a library exports.\n\
         bool pintaildb_extension_init(const pintaildb_ext_host_api *host, pintaildb_ext_info *info);\n\n\
         #ifdef __cplusplus\n}\n#endif\n\n#endif\n",
    );
    out
}

macro_rules! const_table {
    ($table:ident: $module:ident { $($name:ident),* $(,)? }) => {
        const $table: &[(&str, i64)] = &[$((stringify!($name), $module::$name as i64)),*];
    };
}

const_table!(TYPE_IDS: type_id {
    INVALID, SQLNULL, ANY, BOOLEAN, TINYINT, SMALLINT, INTEGER, BIGINT, DATE, TIME, TIMESTAMP_S, TIMESTAMP_MS,
    TIMESTAMP, TIMESTAMP_NS, DECIMAL, FLOAT, DOUBLE, CHAR, VARCHAR, BLOB, INTERVAL, UTINYINT, USMALLINT, UINTEGER,
    UBIGINT, TIMESTAMP_TZ, TIMESTAMP_TZ_NS, TIME_TZ, TIME_NS, BIT, BIGNUM, UHUGEINT, HUGEINT, UUID, GEOMETRY,
    STRUCT, LIST, MAP, ENUM, UNION, ARRAY, VARIANT,
});
const_table!(ERROR_CODES: error_code {
    INVALID, OUT_OF_RANGE, CONVERSION, UNKNOWN_TYPE, DECIMAL, MISMATCH_TYPE, DIVIDE_BY_ZERO, OBJECT_SIZE,
    INVALID_TYPE, SERIALIZATION, TRANSACTION, NOT_IMPLEMENTED, EXPRESSION, CATALOG, PARSER, PLANNER, SCHEDULER,
    EXECUTOR, CONSTRAINT, INDEX, STAT, CONNECTION, SYNTAX, SETTINGS, BINDER, OPTIMIZER, NULL_POINTER, IO, INTERRUPT,
    FATAL, INTERNAL, INVALID_INPUT, OUT_OF_MEMORY, PERMISSION, PARAMETER_NOT_RESOLVED, PARAMETER_NOT_ALLOWED,
    DEPENDENCY, HTTP, MISSING_EXTENSION, AUTOLOAD, SEQUENCE, INVALID_CONFIGURATION, DATA_CORRUPTION, RESOURCE_IN_USE,
});
const_table!(SCALAR_FLAGS: scalar_flags { SPECIAL_NULL_HANDLING, VOLATILE });
const_table!(TABLE_FLAGS: table_flags { PROJECTION_PUSHDOWN });
const_table!(SETTING_FLAGS: setting_flags { GLOBAL_DEFAULT });
const_table!(REPLACEMENT_RESULTS: replacement_result { NONE, REPLACED, ERROR });
const_table!(KEYWORDS: keyword { UNRESERVED, RESERVED, TYPE_FUNC, COL_NAME, TYPE_NAME, BARE_LABEL });

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/include/pintaildb_extension.h");

    /// The checked-in header is the one this file generates; `PINTAILDB_UPDATE_HEADER=1` writes it.
    #[test]
    fn header_is_current() {
        let header = c_header();
        if std::env::var_os("PINTAILDB_UPDATE_HEADER").is_some() {
            std::fs::write(HEADER_PATH, &header).unwrap();
        }
        let checked_in = std::fs::read_to_string(HEADER_PATH).unwrap_or_default();
        assert!(
            checked_in == header,
            "include/pintaildb_extension.h is stale: run the tests with PINTAILDB_UPDATE_HEADER=1"
        );
    }

    /// The header compiles as C, where a C compiler is at hand.
    #[test]
    fn header_compiles() {
        let dir = std::env::temp_dir().join(format!("pintail-abi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("check.c");
        std::fs::write(
            &source,
            format!(
                "#include \"{HEADER_PATH}\"\n#include <stddef.h>\n\
                 _Static_assert(sizeof(pintaildb_ext_type) == {}, \"type\");\n\
                 _Static_assert(sizeof(pintaildb_ext_column) == {}, \"column\");\n\
                 _Static_assert(sizeof(pintaildb_ext_host_api) == {}, \"host api\");\n\
                 _Static_assert(sizeof(pintaildb_ext_table_function) == {}, \"table function\");\n\
                 _Static_assert(sizeof(pintaildb_ext_info) == {}, \"info\");\n",
                size_of::<PtType>(),
                size_of::<PtColumn>(),
                size_of::<HostApi>(),
                size_of::<PtTableFunction>(),
                size_of::<ExtensionInfo>(),
            ),
        )
        .unwrap();
        let status = std::process::Command::new("cc")
            .args(["-std=c11", "-fsyntax-only", "-Wall", "-Werror"])
            .arg(&source)
            .status();
        std::fs::remove_dir_all(&dir).ok();
        match status {
            Ok(status) => assert!(status.success(), "the header does not compile"),
            Err(_) => eprintln!("no C compiler: the header was not compiled"),
        }
    }

    #[test]
    fn versions() {
        assert!(compatible(abi_version(1, 5), abi_version(1, 2)));
        assert!(!compatible(abi_version(1, 2), abi_version(1, 5)));
        assert!(!compatible(abi_version(2, 0), abi_version(1, 0)));
        assert_eq!(split_abi_version(ABI_VERSION), (ABI_VERSION_MAJOR, ABI_VERSION_MINOR));
    }
}
