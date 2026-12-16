//! The host's function table, and errors and panics at the boundary.

use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension_abi::{HostApi, PtError, PtStr, error_code};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicPtr, Ordering};

static HOST: AtomicPtr<HostApi> = AtomicPtr::new(std::ptr::null_mut());

/// Keeps the host's table for the calls after the entry point. Every host gives the same functions, so a second
/// host (another database loading the extension) changes nothing. The entry point calls it; a test of an extension's
/// code that reaches the host outside a query calls it with `pintaildb_ext_host::host_api()`.
pub fn set_host(host: &'static HostApi) {
    HOST.store(std::ptr::from_ref(host).cast_mut(), Ordering::Release);
}

/// The host's function table.
///
/// Panics if called before the extension was loaded (outside its entry point and the callbacks the host makes).
pub fn host() -> &'static HostApi {
    let host = HOST.load(Ordering::Acquire);
    assert!(!host.is_null(), "the extension was not loaded by a PintailDB host");
    // SAFETY: the pointer was a `&'static HostApi` (`set_host`): the host keeps its table for as long as the process
    // runs.
    unsafe { &*host }
}

/// The text a [`PtStr`] views, as bytes.
///
/// # Safety
///
/// The view must be of `len` readable bytes (or null with length 0) that outlive `'a`.
pub(crate) unsafe fn bytes<'a>(text: PtStr) -> &'a [u8] {
    if text.ptr.is_null() || text.len == 0 {
        return &[];
    }
    // SAFETY: the caller's promise.
    unsafe { std::slice::from_raw_parts(text.ptr, text.len as usize) }
}

/// The text a [`PtStr`] views, which must be UTF-8 (what is not is replaced).
///
/// # Safety
///
/// As [`bytes`].
pub(crate) unsafe fn text(text: PtStr) -> String {
    // SAFETY: the caller's promise.
    String::from_utf8_lossy(unsafe { bytes(text) }).into_owned()
}

/// The ABI code of an error kind.
pub fn error_code_of(kind: ErrorKind) -> u32 {
    use ErrorKind::*;
    use error_code as c;
    match kind {
        Invalid => c::INVALID,
        OutOfRange => c::OUT_OF_RANGE,
        Conversion => c::CONVERSION,
        UnknownType => c::UNKNOWN_TYPE,
        Decimal => c::DECIMAL,
        MismatchType => c::MISMATCH_TYPE,
        DivideByZero => c::DIVIDE_BY_ZERO,
        ObjectSize => c::OBJECT_SIZE,
        InvalidType => c::INVALID_TYPE,
        Serialization => c::SERIALIZATION,
        Transaction => c::TRANSACTION,
        NotImplemented => c::NOT_IMPLEMENTED,
        Expression => c::EXPRESSION,
        Catalog => c::CATALOG,
        Parser => c::PARSER,
        Planner => c::PLANNER,
        Scheduler => c::SCHEDULER,
        Executor => c::EXECUTOR,
        Constraint => c::CONSTRAINT,
        Index => c::INDEX,
        Stat => c::STAT,
        Connection => c::CONNECTION,
        Syntax => c::SYNTAX,
        Settings => c::SETTINGS,
        Binder => c::BINDER,
        Optimizer => c::OPTIMIZER,
        NullPointer => c::NULL_POINTER,
        Io => c::IO,
        Interrupt => c::INTERRUPT,
        Fatal => c::FATAL,
        Internal => c::INTERNAL,
        InvalidInput => c::INVALID_INPUT,
        OutOfMemory => c::OUT_OF_MEMORY,
        Permission => c::PERMISSION,
        ParameterNotResolved => c::PARAMETER_NOT_RESOLVED,
        ParameterNotAllowed => c::PARAMETER_NOT_ALLOWED,
        Dependency => c::DEPENDENCY,
        Http => c::HTTP,
        MissingExtension => c::MISSING_EXTENSION,
        Autoload => c::AUTOLOAD,
        Sequence => c::SEQUENCE,
        InvalidConfiguration => c::INVALID_CONFIGURATION,
        DataCorruption => c::DATA_CORRUPTION,
        ResourceInUse => c::RESOURCE_IN_USE,
    }
}

/// The error kind of an ABI code; an unknown code is an internal error.
pub fn error_kind_of(code: u32) -> ErrorKind {
    use ErrorKind::*;
    use error_code as c;
    match code {
        c::INVALID => Invalid,
        c::OUT_OF_RANGE => OutOfRange,
        c::CONVERSION => Conversion,
        c::UNKNOWN_TYPE => UnknownType,
        c::DECIMAL => Decimal,
        c::MISMATCH_TYPE => MismatchType,
        c::DIVIDE_BY_ZERO => DivideByZero,
        c::OBJECT_SIZE => ObjectSize,
        c::INVALID_TYPE => InvalidType,
        c::SERIALIZATION => Serialization,
        c::TRANSACTION => Transaction,
        c::NOT_IMPLEMENTED => NotImplemented,
        c::EXPRESSION => Expression,
        c::CATALOG => Catalog,
        c::PARSER => Parser,
        c::PLANNER => Planner,
        c::SCHEDULER => Scheduler,
        c::EXECUTOR => Executor,
        c::CONSTRAINT => Constraint,
        c::INDEX => Index,
        c::STAT => Stat,
        c::CONNECTION => Connection,
        c::SYNTAX => Syntax,
        c::SETTINGS => Settings,
        c::BINDER => Binder,
        c::OPTIMIZER => Optimizer,
        c::NULL_POINTER => NullPointer,
        c::IO => Io,
        c::INTERRUPT => Interrupt,
        c::FATAL => Fatal,
        c::INVALID_INPUT => InvalidInput,
        c::OUT_OF_MEMORY => OutOfMemory,
        c::PERMISSION => Permission,
        c::PARAMETER_NOT_RESOLVED => ParameterNotResolved,
        c::PARAMETER_NOT_ALLOWED => ParameterNotAllowed,
        c::DEPENDENCY => Dependency,
        c::HTTP => Http,
        c::MISSING_EXTENSION => MissingExtension,
        c::AUTOLOAD => Autoload,
        c::SEQUENCE => Sequence,
        c::INVALID_CONFIGURATION => InvalidConfiguration,
        c::DATA_CORRUPTION => DataCorruption,
        c::RESOURCE_IN_USE => ResourceInUse,
        _ => Internal,
    }
}

/// Where an error the other side reports lands: the first one, copied.
#[derive(Default)]
pub struct ErrorSlot {
    error: Option<Error>,
}

unsafe extern "C" fn set_slot(context: *mut c_void, code: u32, message: PtStr) {
    let _ = catch_unwind(|| {
        // SAFETY: `context` is the `ErrorSlot` of `ErrorSlot::sink`, borrowed mutably for the call that reports, and
        // the message lives for this call.
        let slot = unsafe { &mut *context.cast::<ErrorSlot>() };
        if slot.error.is_none() {
            // SAFETY: as above.
            slot.error = Some(Error::new(error_kind_of(code), unsafe { text(message) }));
        }
    });
}

impl ErrorSlot {
    /// The [`PtError`] that fills this slot, for one call.
    pub fn sink(&mut self) -> PtError {
        PtError {
            context: std::ptr::from_mut(self).cast(),
            set: set_slot,
        }
    }

    /// The error reported, if any.
    pub fn error(&mut self) -> Option<Error> {
        self.error.take()
    }

    /// The error reported, or `fallback` if the other side failed without saying why.
    pub fn take(&mut self, fallback: &str) -> Error {
        self.error
            .take()
            .unwrap_or_else(|| Error::new(ErrorKind::Internal, fallback.to_string()))
    }
}

/// Calls `f` with a [`PtError`] and turns a `false` it returns into the error reported.
pub(crate) fn call_host(what: &str, f: impl FnOnce(*const PtError) -> bool) -> Result<()> {
    let mut slot = ErrorSlot::default();
    let sink = slot.sink();
    if f(&sink) {
        Ok(())
    } else {
        Err(slot.take(&format!("the host failed to {what}")))
    }
}

/// Reports `error` through `sink`.
///
/// # Safety
///
/// `sink` is null or a [`PtError`] the other side gave for this call.
pub unsafe fn report(sink: *const PtError, error: &Error) {
    // SAFETY: the caller's promise.
    if let Some(sink) = unsafe { sink.as_ref() } {
        let message = PtStr::new(&error.message);
        // SAFETY: the other side's sink, called as the ABI says, with a message that lives for the call.
        unsafe { (sink.set)(sink.context, error_code_of(error.kind), message) };
    }
}

/// The text of a panic's payload.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_string())
}

/// Runs a callback of the host: its error, or a panic in it, is reported through `sink` and gives `false`.
///
/// # Safety
///
/// `sink` is null or a [`PtError`] the host gave for this call.
pub(crate) unsafe fn guard(sink: *const PtError, f: impl FnOnce() -> Result<()>) -> bool {
    let error = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => return true,
        Ok(Err(error)) => error,
        Err(payload) => Error::new(
            ErrorKind::Internal,
            format!("the extension panicked: {}", panic_message(&*payload)),
        ),
    };
    // SAFETY: the caller's promise.
    unsafe { report(sink, &error) };
    false
}

/// Runs a callback that cannot report an error (a destroy function): a panic in it is swallowed.
pub(crate) fn quietly(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}
