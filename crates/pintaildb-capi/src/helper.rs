// Ported from cpp-baseline/src/main/capi/v1/helper-c.cpp @ rust-port-baseline

//! The small helpers of the library, and the conversions between pintail's enums and those of `pintaildb.h`.

use crate::error::new_error_data;
use crate::ffi;
use crate::types::*;
use pintaildb::{ErrorKind, LogicalTypeId, StatementReturnType, StatementType};
use std::ffi::{c_char, c_void};

/// `LogicalTypeIdFromC`.
pub(crate) fn type_id_from_c(ty: pintaildb_type) -> Option<LogicalTypeId> {
    use LogicalTypeId as L;
    Some(match ty {
        PINTAILDB_TYPE_INVALID => L::Invalid,
        PINTAILDB_TYPE_BOOLEAN => L::Boolean,
        PINTAILDB_TYPE_TINYINT => L::TinyInt,
        PINTAILDB_TYPE_SMALLINT => L::SmallInt,
        PINTAILDB_TYPE_INTEGER => L::Integer,
        PINTAILDB_TYPE_BIGINT => L::BigInt,
        PINTAILDB_TYPE_UTINYINT => L::UTinyInt,
        PINTAILDB_TYPE_USMALLINT => L::USmallInt,
        PINTAILDB_TYPE_UINTEGER => L::UInteger,
        PINTAILDB_TYPE_UBIGINT => L::UBigInt,
        PINTAILDB_TYPE_FLOAT => L::Float,
        PINTAILDB_TYPE_DOUBLE => L::Double,
        PINTAILDB_TYPE_TIMESTAMP => L::Timestamp,
        PINTAILDB_TYPE_DATE => L::Date,
        PINTAILDB_TYPE_TIME => L::Time,
        PINTAILDB_TYPE_INTERVAL => L::Interval,
        PINTAILDB_TYPE_HUGEINT => L::HugeInt,
        PINTAILDB_TYPE_UHUGEINT => L::UHugeInt,
        PINTAILDB_TYPE_VARCHAR => L::Varchar,
        PINTAILDB_TYPE_BLOB => L::Blob,
        PINTAILDB_TYPE_DECIMAL => L::Decimal,
        PINTAILDB_TYPE_TIMESTAMP_S => L::TimestampSec,
        PINTAILDB_TYPE_TIMESTAMP_MS => L::TimestampMs,
        PINTAILDB_TYPE_TIMESTAMP_NS => L::TimestampNs,
        PINTAILDB_TYPE_ENUM => L::Enum,
        PINTAILDB_TYPE_LIST => L::List,
        PINTAILDB_TYPE_STRUCT => L::Struct,
        PINTAILDB_TYPE_MAP => L::Map,
        PINTAILDB_TYPE_ARRAY => L::Array,
        PINTAILDB_TYPE_UUID => L::Uuid,
        PINTAILDB_TYPE_UNION => L::Union,
        PINTAILDB_TYPE_BIT => L::Bit,
        PINTAILDB_TYPE_TIME_TZ => L::TimeTz,
        PINTAILDB_TYPE_TIMESTAMP_TZ => L::TimestampTz,
        PINTAILDB_TYPE_TIMESTAMP_TZ_NS => L::TimestampTzNs,
        PINTAILDB_TYPE_ANY => L::Any,
        PINTAILDB_TYPE_BIGNUM => L::Bignum,
        PINTAILDB_TYPE_SQLNULL => L::SqlNull,
        PINTAILDB_TYPE_STRING_LITERAL => L::StringLiteral,
        PINTAILDB_TYPE_INTEGER_LITERAL => L::IntegerLiteral,
        PINTAILDB_TYPE_TIME_NS => L::TimeNs,
        PINTAILDB_TYPE_GEOMETRY => L::Geometry,
        PINTAILDB_TYPE_VARIANT => L::Variant,
        _ => return None,
    })
}

/// `LogicalTypeIdToC`.
pub(crate) fn type_id_to_c(id: LogicalTypeId) -> pintaildb_type {
    use LogicalTypeId as L;
    match id {
        L::Boolean => PINTAILDB_TYPE_BOOLEAN,
        L::TinyInt => PINTAILDB_TYPE_TINYINT,
        L::SmallInt => PINTAILDB_TYPE_SMALLINT,
        L::Integer => PINTAILDB_TYPE_INTEGER,
        L::BigInt => PINTAILDB_TYPE_BIGINT,
        L::UTinyInt => PINTAILDB_TYPE_UTINYINT,
        L::USmallInt => PINTAILDB_TYPE_USMALLINT,
        L::UInteger => PINTAILDB_TYPE_UINTEGER,
        L::UBigInt => PINTAILDB_TYPE_UBIGINT,
        L::HugeInt => PINTAILDB_TYPE_HUGEINT,
        L::UHugeInt => PINTAILDB_TYPE_UHUGEINT,
        L::Float => PINTAILDB_TYPE_FLOAT,
        L::Double => PINTAILDB_TYPE_DOUBLE,
        L::Timestamp => PINTAILDB_TYPE_TIMESTAMP,
        L::TimestampTz => PINTAILDB_TYPE_TIMESTAMP_TZ,
        L::TimestampTzNs => PINTAILDB_TYPE_TIMESTAMP_TZ_NS,
        L::TimestampSec => PINTAILDB_TYPE_TIMESTAMP_S,
        L::TimestampMs => PINTAILDB_TYPE_TIMESTAMP_MS,
        L::TimestampNs => PINTAILDB_TYPE_TIMESTAMP_NS,
        L::Date => PINTAILDB_TYPE_DATE,
        L::Time => PINTAILDB_TYPE_TIME,
        L::TimeTz => PINTAILDB_TYPE_TIME_TZ,
        L::Varchar | L::Char => PINTAILDB_TYPE_VARCHAR,
        L::Blob => PINTAILDB_TYPE_BLOB,
        L::Bit => PINTAILDB_TYPE_BIT,
        L::Bignum => PINTAILDB_TYPE_BIGNUM,
        L::Interval => PINTAILDB_TYPE_INTERVAL,
        L::Decimal => PINTAILDB_TYPE_DECIMAL,
        L::Enum => PINTAILDB_TYPE_ENUM,
        L::List => PINTAILDB_TYPE_LIST,
        // TUPLE is an unnamed struct, reported as a STRUCT whose children have empty names
        L::Struct | L::Tuple => PINTAILDB_TYPE_STRUCT,
        L::Map => PINTAILDB_TYPE_MAP,
        L::Union => PINTAILDB_TYPE_UNION,
        L::Uuid => PINTAILDB_TYPE_UUID,
        L::Array => PINTAILDB_TYPE_ARRAY,
        L::Any => PINTAILDB_TYPE_ANY,
        L::SqlNull => PINTAILDB_TYPE_SQLNULL,
        L::StringLiteral => PINTAILDB_TYPE_STRING_LITERAL,
        L::IntegerLiteral => PINTAILDB_TYPE_INTEGER_LITERAL,
        L::TimeNs => PINTAILDB_TYPE_TIME_NS,
        L::Geometry => PINTAILDB_TYPE_GEOMETRY,
        L::Variant => PINTAILDB_TYPE_VARIANT,
        _ => PINTAILDB_TYPE_INVALID,
    }
}

/// `GetCTypeSize`: the size of a value of `ty` in the deprecated materialized result, 0 for the types it leaves out.
pub(crate) fn c_type_size(ty: pintaildb_type) -> usize {
    match ty {
        PINTAILDB_TYPE_BOOLEAN | PINTAILDB_TYPE_TINYINT | PINTAILDB_TYPE_UTINYINT => 1,
        PINTAILDB_TYPE_SMALLINT | PINTAILDB_TYPE_USMALLINT => 2,
        PINTAILDB_TYPE_INTEGER
        | PINTAILDB_TYPE_SQLNULL
        | PINTAILDB_TYPE_UINTEGER
        | PINTAILDB_TYPE_FLOAT
        | PINTAILDB_TYPE_DATE => 4,
        PINTAILDB_TYPE_BIGINT
        | PINTAILDB_TYPE_UBIGINT
        | PINTAILDB_TYPE_DOUBLE
        | PINTAILDB_TYPE_TIME
        | PINTAILDB_TYPE_TIME_NS => 8,
        PINTAILDB_TYPE_TIMESTAMP
        | PINTAILDB_TYPE_TIMESTAMP_TZ
        | PINTAILDB_TYPE_TIMESTAMP_S
        | PINTAILDB_TYPE_TIMESTAMP_MS
        | PINTAILDB_TYPE_TIMESTAMP_NS
        | PINTAILDB_TYPE_TIMESTAMP_TZ_NS => size_of::<pintaildb_timestamp>(),
        PINTAILDB_TYPE_UHUGEINT | PINTAILDB_TYPE_HUGEINT | PINTAILDB_TYPE_UUID | PINTAILDB_TYPE_DECIMAL => {
            size_of::<pintaildb_hugeint>()
        }
        PINTAILDB_TYPE_VARCHAR => size_of::<*const c_char>(),
        PINTAILDB_TYPE_BLOB => size_of::<pintaildb_blob>(),
        PINTAILDB_TYPE_INTERVAL => size_of::<pintaildb_interval>(),
        // nested and other types: the deprecated result leaves them NULL; the vector interface reads them
        _ => 0,
    }
}

/// `StatementTypeToC`.
pub(crate) fn statement_type_to_c(ty: StatementType) -> pintaildb_statement_type {
    use StatementType as S;
    match ty {
        S::Invalid => PINTAILDB_STATEMENT_TYPE_INVALID,
        S::Select => PINTAILDB_STATEMENT_TYPE_SELECT,
        S::Insert => PINTAILDB_STATEMENT_TYPE_INSERT,
        S::Update => PINTAILDB_STATEMENT_TYPE_UPDATE,
        S::Explain => PINTAILDB_STATEMENT_TYPE_EXPLAIN,
        S::Delete => PINTAILDB_STATEMENT_TYPE_DELETE,
        S::Prepare => PINTAILDB_STATEMENT_TYPE_PREPARE,
        S::Create => PINTAILDB_STATEMENT_TYPE_CREATE,
        S::Execute => PINTAILDB_STATEMENT_TYPE_EXECUTE,
        S::Alter => PINTAILDB_STATEMENT_TYPE_ALTER,
        S::Transaction => PINTAILDB_STATEMENT_TYPE_TRANSACTION,
        S::Copy => PINTAILDB_STATEMENT_TYPE_COPY,
        S::Analyze => PINTAILDB_STATEMENT_TYPE_ANALYZE,
        S::VariableSet => PINTAILDB_STATEMENT_TYPE_VARIABLE_SET,
        S::CreateFunc => PINTAILDB_STATEMENT_TYPE_CREATE_FUNC,
        S::Drop => PINTAILDB_STATEMENT_TYPE_DROP,
        S::Export => PINTAILDB_STATEMENT_TYPE_EXPORT,
        S::Pragma => PINTAILDB_STATEMENT_TYPE_PRAGMA,
        S::Vacuum => PINTAILDB_STATEMENT_TYPE_VACUUM,
        S::Call => PINTAILDB_STATEMENT_TYPE_CALL,
        S::Set => PINTAILDB_STATEMENT_TYPE_SET,
        S::Load => PINTAILDB_STATEMENT_TYPE_LOAD,
        S::Relation => PINTAILDB_STATEMENT_TYPE_RELATION,
        S::Extension => PINTAILDB_STATEMENT_TYPE_EXTENSION,
        S::LogicalPlan => PINTAILDB_STATEMENT_TYPE_LOGICAL_PLAN,
        S::Attach => PINTAILDB_STATEMENT_TYPE_ATTACH,
        S::Detach => PINTAILDB_STATEMENT_TYPE_DETACH,
        S::Multi => PINTAILDB_STATEMENT_TYPE_MULTI,
        S::CopyDatabase => PINTAILDB_STATEMENT_TYPE_COPY_DATABASE,
        S::UpdateExtensions => PINTAILDB_STATEMENT_TYPE_UPDATE_EXTENSIONS,
        S::MergeInto => PINTAILDB_STATEMENT_TYPE_MERGE_INTO,
    }
}

pub(crate) fn return_type_to_c(ty: StatementReturnType) -> pintaildb_result_type {
    match ty {
        StatementReturnType::ChangedRows => PINTAILDB_RESULT_TYPE_CHANGED_ROWS,
        StatementReturnType::Nothing => PINTAILDB_RESULT_TYPE_NOTHING,
        StatementReturnType::QueryResult => PINTAILDB_RESULT_TYPE_QUERY_RESULT,
    }
}

const ERROR_KINDS: [(ErrorKind, pintaildb_error_type); 44] = [
    (ErrorKind::Invalid, PINTAILDB_ERROR_INVALID),
    (ErrorKind::OutOfRange, PINTAILDB_ERROR_OUT_OF_RANGE),
    (ErrorKind::Conversion, PINTAILDB_ERROR_CONVERSION),
    (ErrorKind::UnknownType, PINTAILDB_ERROR_UNKNOWN_TYPE),
    (ErrorKind::Decimal, PINTAILDB_ERROR_DECIMAL),
    (ErrorKind::MismatchType, PINTAILDB_ERROR_MISMATCH_TYPE),
    (ErrorKind::DivideByZero, PINTAILDB_ERROR_DIVIDE_BY_ZERO),
    (ErrorKind::ObjectSize, PINTAILDB_ERROR_OBJECT_SIZE),
    (ErrorKind::InvalidType, PINTAILDB_ERROR_INVALID_TYPE),
    (ErrorKind::Serialization, PINTAILDB_ERROR_SERIALIZATION),
    (ErrorKind::Transaction, PINTAILDB_ERROR_TRANSACTION),
    (ErrorKind::NotImplemented, PINTAILDB_ERROR_NOT_IMPLEMENTED),
    (ErrorKind::Expression, PINTAILDB_ERROR_EXPRESSION),
    (ErrorKind::Catalog, PINTAILDB_ERROR_CATALOG),
    (ErrorKind::Parser, PINTAILDB_ERROR_PARSER),
    (ErrorKind::Planner, PINTAILDB_ERROR_PLANNER),
    (ErrorKind::Scheduler, PINTAILDB_ERROR_SCHEDULER),
    (ErrorKind::Executor, PINTAILDB_ERROR_EXECUTOR),
    (ErrorKind::Constraint, PINTAILDB_ERROR_CONSTRAINT),
    (ErrorKind::Index, PINTAILDB_ERROR_INDEX),
    (ErrorKind::Stat, PINTAILDB_ERROR_STAT),
    (ErrorKind::Connection, PINTAILDB_ERROR_CONNECTION),
    (ErrorKind::Syntax, PINTAILDB_ERROR_SYNTAX),
    (ErrorKind::Settings, PINTAILDB_ERROR_SETTINGS),
    (ErrorKind::Binder, PINTAILDB_ERROR_BINDER),
    (ErrorKind::Optimizer, PINTAILDB_ERROR_OPTIMIZER),
    (ErrorKind::NullPointer, PINTAILDB_ERROR_NULL_POINTER),
    (ErrorKind::Io, PINTAILDB_ERROR_IO),
    (ErrorKind::Interrupt, PINTAILDB_ERROR_INTERRUPT),
    (ErrorKind::Fatal, PINTAILDB_ERROR_FATAL),
    (ErrorKind::Internal, PINTAILDB_ERROR_INTERNAL),
    (ErrorKind::InvalidInput, PINTAILDB_ERROR_INVALID_INPUT),
    (ErrorKind::OutOfMemory, PINTAILDB_ERROR_OUT_OF_MEMORY),
    (ErrorKind::Permission, PINTAILDB_ERROR_PERMISSION),
    (ErrorKind::ParameterNotResolved, PINTAILDB_ERROR_PARAMETER_NOT_RESOLVED),
    (ErrorKind::ParameterNotAllowed, PINTAILDB_ERROR_PARAMETER_NOT_ALLOWED),
    (ErrorKind::Dependency, PINTAILDB_ERROR_DEPENDENCY),
    (ErrorKind::Http, PINTAILDB_ERROR_HTTP),
    (ErrorKind::MissingExtension, PINTAILDB_ERROR_MISSING_EXTENSION),
    (ErrorKind::Autoload, PINTAILDB_ERROR_AUTOLOAD),
    (ErrorKind::Sequence, PINTAILDB_ERROR_SEQUENCE),
    (ErrorKind::DataCorruption, PINTAILDB_ERROR_DATA_CORRUPTION),
    (ErrorKind::InvalidConfiguration, PINTAILDB_INVALID_CONFIGURATION),
    (ErrorKind::ResourceInUse, PINTAILDB_ERROR_RESOURCE_IN_USE),
];

/// `ErrorTypeToC`.
pub(crate) fn error_type_to_c(kind: ErrorKind) -> pintaildb_error_type {
    ERROR_KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(PINTAILDB_ERROR_INVALID, |(_, c)| *c)
}

/// `ErrorTypeFromC`.
pub(crate) fn error_type_from_c(ty: pintaildb_error_type) -> ErrorKind {
    ERROR_KINDS
        .iter()
        .find(|(_, c)| *c == ty)
        .map_or(ErrorKind::Invalid, |(k, _)| *k)
}

#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_malloc(size: usize) -> *mut c_void {
    // SAFETY: `malloc` may be called with any size.
    unsafe { libc::malloc(size) }
}

#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_free(ptr: *mut c_void) {
    ffi::free(ptr);
}

#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_vector_size() -> idx_t {
    pintaildb_common::STANDARD_VECTOR_SIZE as idx_t
}

#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_library_version() -> *const c_char {
    concat!("v", env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// The length of a `pintaildb_string_t`, which both members of its union start with.
fn string_length(string: &pintaildb_string_t) -> u32 {
    // SAFETY: both members of the union are `repr(C)` structs that start with the `u32` length, so reading it
    // through either is reading the same initialized bytes.
    unsafe { string.value.inlined.length }
}

#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_string_is_inlined(string: pintaildb_string_t) -> bool {
    string_length(&string) as usize <= pintaildb_common::types::StringT::INLINE_LENGTH
}

#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_string_t_length(string: pintaildb_string_t) -> u32 {
    string_length(&string)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_string_t_data(string: *mut pintaildb_string_t) -> *const c_char {
    // SAFETY: C passes a pointer to a string it holds (a vector's or its own).
    let Some(string) = (unsafe { ffi::reference_mut(string) }) else {
        return std::ptr::null();
    };
    if pintaildb_string_is_inlined(*string) {
        // SAFETY: an inlined string's bytes are those of the `inlined` member; taking their address reads nothing.
        unsafe { std::ptr::addr_of!(string.value.inlined.inlined) }.cast()
    } else {
        // SAFETY: a string that is not inlined is the `pointer` member, whose pointer C made or a vector holds.
        unsafe { string.value.pointer.ptr }.cast_const()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pintaildb_valid_utf8_check(text: *const c_char, length: idx_t) -> pintaildb_error_data {
    // SAFETY: C passes `length` bytes at `text`.
    let bytes = unsafe { ffi::bytes(text.cast(), length) };
    match bytes.map(std::str::from_utf8) {
        Some(Ok(_)) => std::ptr::null_mut(),
        _ => new_error_data(
            ErrorKind::InvalidInput,
            "invalid Unicode detected, str must be valid UTF-8",
        ),
    }
}
