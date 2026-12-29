//! What a build for WebAssembly does not have, as the rest of the engine asks for it.

use crate::{Error, Result};

/// Whether the build can start no threads: WASM without its threads proposal. Queries then run on the calling thread.
pub const ONE_THREAD: bool = cfg!(all(target_family = "wasm", not(target_feature = "atomics")));

/// Whether the build has the data generators, queries and answers of TPC-H and TPC-DS. A page that loads a WASM build
/// would download 3 MB more for them.
pub const TPC: bool = !cfg!(target_family = "wasm");

/// The error of the functions of TPC-H and TPC-DS where the build is without them ([`TPC`]). They call it first, so that
/// the compiler leaves out all that comes after it.
#[inline(always)]
pub fn needs_tpc() -> Result<()> {
    if TPC {
        Ok(())
    } else {
        Err(Error::not_implemented(
            "This build does not have the data and queries of TPC-H and TPC-DS",
        ))
    }
}

/// [`std::process::id`], which panics in WASM: there it is 1, as there is no other process to tell this one from.
pub fn process_id() -> u32 {
    if cfg!(target_family = "wasm") {
        1
    } else {
        std::process::id()
    }
}
