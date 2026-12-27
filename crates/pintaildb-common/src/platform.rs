//! What a build for WebAssembly does not have, as the rest of the engine asks for it.

/// Whether the build can start no threads: WASM without its threads proposal. Queries then run on the calling thread.
pub const ONE_THREAD: bool = cfg!(all(target_family = "wasm", not(target_feature = "atomics")));

/// [`std::process::id`], which panics in WASM: there it is 1, as there is no other process to tell this one from.
pub fn process_id() -> u32 {
    if cfg!(target_family = "wasm") {
        1
    } else {
        std::process::id()
    }
}
