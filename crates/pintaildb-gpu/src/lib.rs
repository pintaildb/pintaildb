//! GPU kernels of PintailDB for GPUs that share memory with the CPU (`docs/GPU_DESIGN.md`).
//!
//! Metal on Apple silicon (`metal`), Vulkan elsewhere (`vulkan`), the bit-packed storage format the kernels read
//! ([`bitpack`]), and since step G1 the scan, filter and grouped sums both backends run ([`query`]): `aggregate` on
//! either device takes a [`query::Plan`] and the regions its columns are in. Step G0's measurements are
//! `examples/g0.rs` and `examples/g0_vulkan.rs`. Step G3's kernels are generated for
//! the query and read storage blocks themselves ([`scan`]), in Metal's language (`metal_scan`) or, since step G4, in WGSL
//! ([`scan_wgsl`], `vulkan_scan`).
//!
//! `unsafe` is allowed here at the FFI boundary only (`CLAUDE.md` §3): calls into Metal and Vulkan, buffers over memory
//! the process already has, and reading what the GPU wrote. Everything else is safe Rust.

pub mod batch;
pub mod bitpack;
pub mod device;
#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(target_os = "macos")]
pub mod metal_scan;
pub mod query;
pub mod scan;
pub mod scan_wgsl;
#[cfg(not(target_os = "macos"))]
pub mod vulkan;
#[cfg(not(target_os = "macos"))]
pub mod vulkan_scan;

/// What runs generated kernels over storage blocks on this platform.
#[cfg(target_os = "macos")]
pub use metal_scan as scanner;
#[cfg(not(target_os = "macos"))]
pub use vulkan_scan as scanner;

/// The page size of Apple silicon, a multiple of x86's: GPU buffers over memory the process has start on a page and
/// cover whole pages.
pub const PAGE: usize = 16 * 1024;

/// `len` elements of `T` in a vector whose slice `[offset..offset + len]` starts on a page and covers whole pages
/// (`len` is rounded up to them), so that a GPU can be given it without a copy. The vector holds a page more than that,
/// so the offset can always be found; it is safe Rust, whatever the allocator.
pub fn page_aligned<T: Copy + Default>(len: usize) -> (Vec<T>, usize, usize) {
    let size = size_of::<T>();
    assert!(size > 0 && PAGE.is_multiple_of(size), "an element divides a page");
    let per_page = PAGE / size;
    let rounded = len.div_ceil(per_page).max(1) * per_page;
    let vec = vec![T::default(); rounded + per_page];
    let offset = vec.as_ptr().align_offset(PAGE);
    assert!(offset < per_page, "a page of slack holds the offset");
    (vec, offset, rounded)
}

#[cfg(test)]
mod send {
    /// The engine keeps the GPU in a static and regions in threads' states.
    #[test]
    fn the_gpu_and_regions_go_between_threads() {
        fn sync<T: Sync + Send>() {}
        fn send<T: Send>() {}
        sync::<crate::device::Gpu>();
        send::<crate::device::Region>();
    }
}
