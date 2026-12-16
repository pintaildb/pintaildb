//! The SDK of PintailDB's loadable extensions.
//!
//! An extension is a `cdylib` that depends on this crate, implements the traits here ([`ScalarFunction`],
//! [`TableFunction`], [`AggregateFunction`], [`CopyTo`]), registers them from an init function, and exports that with
//! [`export_extension!`]:
//!
//! ```ignore
//! use pintaildb_extension::{Extension, Result, Scalar, LogicalType};
//!
//! fn init(ext: &mut Extension) -> Result<()> {
//!     ext.scalar(Scalar::new("twice", vec![LogicalType::BIGINT], LogicalType::BIGINT, |args: &pintaildb_extension::Chunk<'_>, out: &mut pintaildb_extension::ColumnMut<'_>| {
//!         let input = args.column(0).data::<i64>();
//!         let output = out.data_mut::<i64>();
//!         for row in 0..args.len() {
//!             output[row] = input[args.column(0).index(row)] * 2;
//!         }
//!         Ok(())
//!     }))
//! }
//!
//! pintaildb_extension::export_extension!(name: "twice", version: "0.1.0", init: init);
//! ```
//!
//! The library becomes a `.pintaildb_extension` file when `pintaildb-pack` (a binary of `pintaildb-ext-host`) appends its
//! footer: `pintaildb-pack libname.so name.pintaildb_extension name version`.
//!
//! Data crosses a chunk at a time: a [`Column`] reads the host's vector through typed slices ([`Column::data`]) and a
//! [`ColumnMut`] writes one ([`ColumnMut::data_mut`]); strings and NULLs go through the host. PintailDB's own
//! types ([`LogicalType`], [`Value`], [`Error`]) are compiled into the extension and never cross the ABI themselves.
//! Every callback runs inside `catch_unwind`: a panic is an error of the query, never an abort (as long as the
//! extension is built with `panic = "unwind"`, the default).

mod column;
mod files;
mod function;
pub mod host;
mod local;
pub mod types;

pub use column::{Chunk, ChunkMut, Column, ColumnMut, OwnedColumn, cast, cast_into, cast_value};
pub use files::{InputFile, OutputFile, file_size, glob, keyword_categories};
pub use function::{
    Aggregate, AggregateFunction, Copy, CopyTo, CopyToBindInput, CopyToBound, CopyToSink, Extension, Replacement,
    Scalar, ScalarBindInput, ScalarFunction, Setting, Table, TableBindInput, TableBinding, TableFunction, TableRun,
    TableScan, current_setting,
};
pub use local::cast_vector;
pub use pintaildb_common::types::{
    Date, Interval, ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType, Time, Timestamp,
};
pub use pintaildb_common::value::{Value, ValueData};
pub use pintaildb_common::vector::Vector;
pub use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
pub use pintaildb_extension_abi as abi;

use pintaildb_extension_abi::{ExtensionInfo, HostApi, PtStr};

/// What the entry point does, for [`export_extension!`]: checks the host's ABI, records the extension's name and
/// version, and runs `init`. Not for calling directly.
///
/// # Safety
///
/// `host` and `info` are what the host passed to the entry point.
#[doc(hidden)]
pub unsafe fn run_init(
    host: *const HostApi,
    info: *mut ExtensionInfo,
    name: &'static str,
    version: &'static str,
    init: fn(&mut Extension) -> Result<()>,
) -> bool {
    // SAFETY: the host's pointers for the entry point; a null one is refused.
    let (Some(host), Some(info_ref)) = (unsafe { host.as_ref() }, unsafe { info.as_mut() }) else {
        return false;
    };
    let error = std::ptr::from_ref(&info_ref.error);
    // SAFETY: the info's error is the host's sink for the entry point.
    unsafe {
        host::guard(error, || {
            if !abi::compatible(host.abi_version, abi::ABI_VERSION) || (host.size as usize) < size_of::<HostApi>() {
                let (major, minor) = abi::split_abi_version(host.abi_version);
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "the extension {name} was built for the extension ABI {}.{}, and this PintailDB has {major}.{minor}",
                        abi::ABI_VERSION_MAJOR,
                        abi::ABI_VERSION_MINOR
                    ),
                ));
            }
            // SAFETY: the host keeps its table for as long as the process runs.
            host::set_host(&*std::ptr::from_ref(host));
            info_ref.abi_version = abi::ABI_VERSION;
            info_ref.name = PtStr::new(name);
            info_ref.version = PtStr::new(version);
            init(&mut Extension::new(info))
        })
    }
}

/// Exports the entry point of an extension library: `export_extension!(name: "demo", version: "0.1.0", init: init)`
/// with `fn init(ext: &mut Extension) -> Result<()>`.
#[macro_export]
macro_rules! export_extension {
    (name: $name:expr, version: $version:expr, init: $init:path $(,)?) => {
        /// The entry point of the extension.
        ///
        /// # Safety
        ///
        /// Called by a PintailDB host, with its function table and the extension's info.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn pintaildb_extension_init(
            host: *const $crate::abi::HostApi,
            info: *mut $crate::abi::ExtensionInfo,
        ) -> bool {
            // SAFETY: the host's pointers, passed on.
            unsafe { $crate::run_init(host, info, $name, $version, $init) }
        }
    };
}

/// The entry point of an extension as a function pointer, not exported: for linking an extension into PintailDB
/// itself, where it registers through the same ABI as when loaded (`pintaildb_ext_host::load_static`).
#[macro_export]
macro_rules! static_extension {
    (name: $name:expr, version: $version:expr, init: $init:path $(,)?) => {{
        unsafe extern "C" fn entry(host: *const $crate::abi::HostApi, info: *mut $crate::abi::ExtensionInfo) -> bool {
            // SAFETY: the host's pointers, passed on.
            unsafe { $crate::run_init(host, info, $name, $version, $init) }
        }
        entry as $crate::abi::ExtensionInitFn
    }};
}
