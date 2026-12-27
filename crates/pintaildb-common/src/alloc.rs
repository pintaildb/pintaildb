//! The allocator of the processes that run PintailDB (the shell declares it as its global allocator). On macOS,
//! blocks below the sizes mapped on their own come from mimalloc ([`configure`]), the rest as follows; elsewhere, the
//! system's. On macOS a block of [`MAPPED_FROM`] bytes or more, or of a storage block's size
//! ([`STORAGE_BLOCK_BYTES`]), is a mapping of its own, given back to the system when it is freed (a few megabytes of
//! them are kept for the next blocks of their sizes). On Linux with glibc, [`configure`] sets how malloc maps and
//! trims (`GLIBC_MMAP_THRESHOLD`), and a GPU that shares the CPU's memory can have storage blocks come from [`regions`].
//!
//! macOS's malloc keeps blocks of up to about a megabyte in its "small" regions, and a freed one stays in its region,
//! dirty, until its neighbours are freed too. A query frees many short-lived buffers of a few hundred kilobytes (a
//! scan's windows, a join build's growing columns, an aggregate's partitions) among blocks that live on (the storage
//! blocks it reads), so what it once used stays in its footprint: up to a third more than it holds at its peak.
//! glibc maps such blocks on Linux by default, which is what this does on macOS.

use std::alloc::{GlobalAlloc, Layout};

/// Where the blocks that are not mappings of their own come from. On macOS, mimalloc: its blocks are cached per
/// thread, where macOS's malloc shares its free lists among threads. A query makes and frees many small blocks per
/// chunk on every thread (vectors and their buffers, selections, chunks), and with the system's malloc their cost
/// doubled from 1 to 8 threads: on TPC-H SF10 Q1 at 8 threads, malloc and free went from 4.5% of the samples at 1
/// thread to 10%, and with mimalloc the query took 147 ms instead of 196 (25% less CPU time).
#[cfg(all(target_os = "macos", not(miri)))]
use mimalloc::MiMalloc as Small;
#[cfg(not(all(target_os = "macos", not(miri))))]
use std::alloc::System as Small;

/// How long mimalloc keeps the pages a thread freed before giving them back, in milliseconds. Its own default, a
/// second, kept a query's freed pages in its footprint: TPC-H SF10 Q9 under a 400 MB `memory_limit` peaked at about
/// 600 MB (the system's malloc: 500), Q13 at 840 MB (730). With 5 ms, 534 and 753 MB; with 1 ms the footprint was
/// about the same, but Q10, Q13 and Q16 lost most of what they gained. But 5 ms is shorter than a query of tens of
/// milliseconds: a thread gave pages back between its chunks and took them again with `madvise` (on SF1 at 8
/// threads, a quarter of Q18's samples). With 50 ms, SF1 at 8 threads took 10% fewer cycles on Q9, Q13 and Q18 and
/// 3-4% on Q10 and Q21, while SF10 under 400 MB peaked as with 5 ms, within 4% (Q9 about 530 MB, Q13 330, Q18 430);
/// 100 ms gained little more and took 3-8% more, a second (mimalloc's default) 12-20% more.
#[cfg(all(target_os = "macos", not(miri)))]
const PURGE_DELAY_MS: std::ffi::c_long = 50;

/// Sets the allocator up: called first thing in `main` by a process that declares [`PintailAllocator`] its global
/// allocator. Without it the allocator works too, keeping freed pages longer. A `MIMALLOC_PURGE_DELAY` in the
/// environment, which mimalloc reads itself, stays in place of [`PURGE_DELAY_MS`].
pub fn configure() {
    #[cfg(all(target_os = "macos", not(miri)))]
    if std::env::var_os("MIMALLOC_PURGE_DELAY").is_none() {
        // `mi_option_t` of mimalloc 3 (`include/mimalloc.h`), which the `mimalloc` crate builds by default
        const MI_OPTION_PURGE_DELAY: std::ffi::c_int = 15;
        unsafe extern "C" {
            fn mi_option_set(option: std::ffi::c_int, value: std::ffi::c_long);
        }
        // SAFETY: `mi_option_set` of the mimalloc that the `mimalloc` crate links, with an option of its
        // `mi_option_t` and a value in range; it only stores the option, which mimalloc reads as it purges.
        unsafe { mi_option_set(MI_OPTION_PURGE_DELAY, PURGE_DELAY_MS) };
    }
    #[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
    if std::env::var_os("GLIBC_TUNABLES").is_none() {
        // SAFETY: `mallopt` of the glibc this process links, with two of its parameters and values in range; it only
        // sets how malloc maps blocks and grows and trims its heaps from then on.
        unsafe {
            libc::mallopt(libc::M_MMAP_THRESHOLD, GLIBC_MMAP_THRESHOLD);
            libc::mallopt(libc::M_TOP_PAD, GLIBC_TOP_PAD);
        }
    }
}

/// From how many bytes glibc's malloc maps a block of its own, which it unmaps when the block is freed, on Linux.
/// glibc starts at 128 KiB and raises it to the largest mapped block freed so far, up to 32 MiB; but it gives the free
/// top of each thread's heap back to the system as the heap shrinks, and grows it again a little at a time, and the
/// next query's blocks fault their pages in again: TPC-H SF1 Q18 at 8 threads took about 20,000 page faults per run
/// (DuckDB 2.0.1: 1,700). Setting any of these parameters turns glibc's own raising off, so this sets the threshold to
/// the most glibc raises it to, and [`GLIBC_TOP_PAD`]. Q18 then takes about 1,600 faults and 13% less time, ClickBench
/// Q14 and Q18 10-20% less, for 2-10% more peak memory (up to a fifth more under a tight `memory_limit`). With a
/// fixed threshold of 1 MiB instead (phase 654), every block above it was mapped anew each time and ClickBench Q29
/// went from 5.7 to 7.5 s. A `GLIBC_TUNABLES` in the environment stays in place of both.
#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
const GLIBC_MMAP_THRESHOLD: std::ffi::c_int = 32 << 20;

/// How many bytes glibc's malloc adds when it grows a heap, and keeps free at its top when it trims it, on Linux; see
/// [`GLIBC_MMAP_THRESHOLD`]. Its default, 128 KiB, grew and trimmed each thread's heap hundreds of times per query; 4
/// and 8 MiB left as many faults as before, 16 MiB 8,600, 32 MiB 5,300 (64 MiB: 5,500).
#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
const GLIBC_TOP_PAD: std::ffi::c_int = 32 << 20;

/// The bytes past which a list that grows ([`grow_list`]) becomes a block that glibc maps on its own, on Linux.
pub const GROWN_LIST_FROM: usize = 1 << 20;

/// The bytes of a list that [`grow_list`] moves to a mapping of its own: as many as glibc's mmap threshold at its
/// highest, from which it maps every block on its own, whether [`configure`] set it or glibc raised it itself.
pub const MAPPED_LIST_BYTES: usize = 32 << 20;

/// Makes room in `list` for `len` items. Past [`GROWN_LIST_FROM`] bytes, on Linux with glibc, it is given at least
/// [`MAPPED_LIST_BYTES`] at once, a block that glibc maps on its own and grows from then on by moving its pages
/// (`mremap`) rather than copying them; pages not yet written take no memory. Below the mmap threshold, glibc's
/// `realloc` copies a block that grows: the sums of a GROUP BY of 500,000 groups were copied each time they doubled
/// (TPC-DS Q78: 7% of its time in that copy). Elsewhere it grows as a `Vec` does.
pub fn grow_list<T>(list: &mut Vec<T>, len: usize) {
    if len <= list.capacity() {
        return;
    }
    let size = std::mem::size_of::<T>().max(1);
    if cfg!(all(target_os = "linux", target_env = "gnu", not(miri)))
        && len.saturating_mul(size) > GROWN_LIST_FROM
        && list.capacity() * size < MAPPED_LIST_BYTES
    {
        list.reserve_exact(MAPPED_LIST_BYTES.div_ceil(size).max(len) - list.len());
    } else {
        list.reserve(len - list.len());
    }
}

/// How many items to make room for so that `len` items of `size` bytes, more than [`GROWN_LIST_FROM`] in all, are a block
/// that glibc maps on its own, on Linux: it goes back to the system when it is freed. Smaller ones, of up to
/// [`MAPPED_LIST_BYTES`], stay with the heap of the thread that made them. Pages not written take no memory. Every such
/// block faults its pages in anew, so this is for blocks that are made seldom and that stay in the way when they are
/// freed, under a `memory_limit`. Elsewhere it is `len`.
pub fn room_apart(len: usize, size: usize) -> usize {
    let apart = cfg!(all(target_os = "linux", target_env = "gnu", not(miri)))
        && (GROWN_LIST_FROM + 1..MAPPED_LIST_BYTES).contains(&len.saturating_mul(size));
    if apart { MAPPED_LIST_BYTES.div_ceil(size) } else { len }
}

/// The bytes that `list` holds: its capacity, but for a list that [`grow_list`] moved to a mapping of its own, of
/// which only the pages written are held, its items.
pub fn list_bytes<T>(list: &Vec<T>) -> usize {
    let size = std::mem::size_of::<T>();
    if list.capacity() * size >= MAPPED_LIST_BYTES {
        list.len() * size
    } else {
        list.capacity() * size
    }
}

/// Gives the memory that was freed but that malloc keeps back to the system, on Linux with glibc; elsewhere it does
/// nothing. glibc returns only the free end of each heap by itself, so what a query frees between blocks that live on
/// stays with the process. This looks through the heaps of all threads, which can wait for it meanwhile: 45 to 130 ms
/// where it gave back 1.1 to 3.6 GB. So it is for a point where much was freed and more is about to be taken, not for
/// work that repeats.
pub fn give_back_freed() {
    #[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
    // SAFETY: `malloc_trim` of the glibc this process links takes no pointers and may be called from any thread at any
    // time: it locks each heap it looks at, and gives back only pages that lie wholly in free blocks.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The bytes from which a block is a mapping of its own: below this, mappings would cost more in system calls than
/// they give back (a scan allocates buffers of 256 KiB per column as it goes).
pub const MAPPED_FROM: usize = 512 * 1024;

/// The bytes of a storage block as the buffer manager reads it in (a block of 256 KiB less its 8-byte checksum), which
/// is a mapping of its own too. Under a `memory_limit` the buffer pool evicts blocks and reads them in again, and in
/// malloc's regions, among buffers that come and go, their freed copies stayed in the footprint (Q9 at 100 MB: about
/// 132 -> 118 MiB). Blocks of other sizes (a file's other block size, a row collection's) are malloc's.
pub const STORAGE_BLOCK_BYTES: usize = 256 * 1024 - 8;

/// The global allocator of a PintailDB process; see the module.
#[derive(Debug, Default, Clone, Copy)]
pub struct PintailAllocator;

/// Whether a block of `size` bytes, of alignment `align`, is a mapping of its own.
#[inline]
fn mapped(size: usize, align: usize) -> bool {
    cfg!(all(target_os = "macos", not(miri)))
        && (size >= MAPPED_FROM || size == STORAGE_BLOCK_BYTES)
        && align <= map::PAGE
}

/// Whether a block of `layout` is or may be in one of the [`regions`].
#[inline]
fn in_region(layout: Layout) -> bool {
    layout.size() == STORAGE_BLOCK_BYTES && layout.align() <= 4096 && regions::on()
}

#[cfg(all(target_os = "macos", not(miri)))]
mod map {
    /// The page size mappings are rounded to: that of Apple silicon, a multiple of Intel's.
    pub const PAGE: usize = 16 * 1024;

    pub fn length(size: usize) -> usize {
        size.div_ceil(PAGE) * PAGE
    }

    /// The bytes of freed mappings that are kept to be given out again rather than given back to the system: a
    /// block freed and another of its size allocated at once (a block the buffer pool evicts for the one it reads
    /// in, a scan's buffers) cost a change to the process's mappings and a page fault for each of the new block's
    /// pages otherwise. A kept mapping's pages are marked reusable (`MADV_FREE_REUSABLE`, as macOS's malloc does
    /// with the large blocks it keeps), so that they don't count in the footprint while it is kept.
    ///
    /// Every worker of a scan frees and allocates a buffer of a megabyte or so per column and batch, so the kept
    /// mappings have to cover them all: with 4 MiB, `SELECT *` of TPC-H SF10 lineitem (16 columns, 8 threads) mapped
    /// most of its buffers anew, about 900k page faults and 3.4 s of system time; with 128 MiB, 590k and 2.7 s, and
    /// its peak resident memory fell from about 5 GB to 3.5 GB.
    pub const KEPT_BYTES: usize = 128 << 20;

    /// The bytes of kept mappings whose pages are not marked reusable: marking a mapping's pages reusable when it is
    /// kept and in use again when it is given out are two system calls, which a group table that grows, or a
    /// collection that is built and dropped, pays for each block it takes. Up to this many bytes are kept as they are,
    /// counting in the footprint, for blocks freed and taken again at once: at threads=1, TPC-H SF1 Q13 took 5.6%
    /// fewer cycles with no mapping marked at all, Q9 4.5%, Q18 4.2%, but Q18's peak footprint grew from 165 to 221 MB.
    pub const HOT_BYTES: usize = 32 << 20;

    /// The mappings kept, as their addresses, lengths and whether they are hot (not marked reusable): at most
    /// [`KEPT_BYTES`] of them, at most [`HOT_BYTES`] hot.
    struct Kept {
        mappings: [(usize, usize, bool); 512],
        count: usize,
        bytes: usize,
        hot: usize,
    }

    static KEPT: std::sync::Mutex<Kept> = std::sync::Mutex::new(Kept {
        mappings: [(0, 0, false); 512],
        count: 0,
        bytes: 0,
        hot: 0,
    });

    fn kept() -> std::sync::MutexGuard<'static, Kept> {
        KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A kept mapping of the length of `size` bytes, if there is one.
    fn take_kept(size: usize) -> Option<*mut u8> {
        let length = length(size);
        let mut kept = kept();
        let count = kept.count;
        // a hot one first: it needs no system call
        let mappings = &kept.mappings[..count];
        let at = mappings
            .iter()
            .position(|&(_, l, hot)| l == length && hot)
            .or_else(|| mappings.iter().position(|&(_, l, _)| l == length))?;
        let (address, _, hot) = kept.mappings[at];
        kept.mappings[at] = kept.mappings[count - 1];
        kept.count -= 1;
        kept.bytes -= length;
        if hot {
            kept.hot -= length;
            return Some(address as *mut u8);
        }
        drop(kept);
        // SAFETY: a kept mapping of `length` bytes that nothing uses, marked reusable when it was kept: its pages
        // count in the footprint again as they are written.
        unsafe { libc::madvise(address as *mut libc::c_void, length, libc::MADV_FREE_REUSE) };
        Some(address as *mut u8)
    }

    /// A mapping of `size` bytes, a kept one or a new one, or null.
    pub fn map(size: usize) -> *mut u8 {
        take_kept(size).unwrap_or_else(|| map_new(size))
    }

    /// A mapping of `size` bytes, zeroed, or null.
    pub fn map_zeroed(size: usize) -> *mut u8 {
        match take_kept(size) {
            Some(p) => {
                // SAFETY: a kept mapping is of `length(size)` writable bytes that nothing uses.
                unsafe { std::ptr::write_bytes(p, 0, size) };
                p
            }
            None => map_new(size),
        }
    }

    /// A new mapping of `size` bytes, zeroed, or null.
    fn map_new(size: usize) -> *mut u8 {
        // SAFETY: an anonymous private mapping at an address of the system's choosing touches no memory of ours;
        // the result is checked for failure.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length(size),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            std::ptr::null_mut()
        } else {
            p.cast()
        }
    }

    /// Frees the mapping of `size` bytes at `p`: keeps it while there is room among the kept ones, and gives it
    /// back otherwise.
    ///
    /// # Safety
    /// `p` is a mapping of `size` bytes from [`map`] or [`map_zeroed`], not freed yet, and nothing uses it after
    /// this.
    pub unsafe fn unmap(p: *mut u8, size: usize) {
        let length = length(size);
        {
            let mut kept = kept();
            let count = kept.count;
            if count < kept.mappings.len() && kept.bytes + length <= KEPT_BYTES {
                let hot = kept.hot + length <= HOT_BYTES;
                if hot {
                    kept.hot += length;
                } else {
                    // SAFETY: by the caller, a live mapping of `length` bytes that nothing uses any more: its pages
                    // stop counting in the footprint, and the system may take them back, until it is given out again.
                    unsafe { libc::madvise(p.cast(), length, libc::MADV_FREE_REUSABLE) };
                }
                kept.mappings[count] = (p as usize, length, hot);
                kept.count += 1;
                kept.bytes += length;
                return;
            }
        }
        // SAFETY: by the caller, `p` and the rounded length are those of one live mapping of `map_new`.
        unsafe { libc::munmap(p.cast(), length) };
    }
}

/// Storage blocks in memory a GPU can be given once and keep (`docs/GPU_DESIGN.md` §5.2). Giving a GPU memory costs about
/// 40 µs on Linux however little it is, so it is done for regions of many blocks, and those have to stay: from when
/// [`keep`](regions::keep) is called, blocks of [`STORAGE_BLOCK_BYTES`] come from such regions, which are never given
/// back to the system; a freed block's place is given out again. Nothing calls it unless a GPU is in use. Only on Linux: macOS
/// gives a GPU any block at little cost, and on Windows blocks are the system allocator's.
pub mod regions {
    /// The bytes of a region: within what every device takes as one buffer (Mesa's lavapipe: 128 MiB).
    pub const REGION_BYTES: usize = 64 << 20;

    /// Where a block is: the region, counted from 0, its first byte, which starts a page, and the block's place in it. All
    /// [`REGION_BYTES`] of a region are readable and writable memory of this process until it ends.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Place {
        pub region: usize,
        pub start: std::ptr::NonNull<u8>,
        pub offset: usize,
    }

    #[cfg(not(all(target_os = "linux", not(miri))))]
    mod system {
        pub fn keep() -> bool {
            false
        }
        pub fn find(_address: usize) -> Option<super::Place> {
            None
        }
        pub fn take() -> Option<(*mut u8, bool)> {
            None
        }
        pub fn on() -> bool {
            false
        }
        /// # Safety
        /// Never called: no block is in a region.
        pub unsafe fn give_back(_p: *mut u8) {
            unreachable!("no block is in a region")
        }
    }

    #[cfg(all(target_os = "linux", not(miri)))]
    mod system {
        use std::ptr::NonNull;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Mutex, MutexGuard, PoisonError};

        use super::{Place, REGION_BYTES};

        /// A block's place: its bytes rounded up to whole pages.
        const SLOT_BYTES: usize = super::super::STORAGE_BLOCK_BYTES.next_multiple_of(4096);
        /// The addresses set aside for regions, which take no memory until a region is made of them.
        const RESERVED: usize = 4096 * REGION_BYTES;

        /// The first address set aside, or 0 before [`keep`].
        static START: AtomicUsize = AtomicUsize::new(0);

        struct Slots {
            /// the place freed last, whose first bytes say which was freed before it; 0 for none
            free: usize,
            /// the places never given out: from here to the end of the last region
            next: usize,
            end: usize,
        }

        static SLOTS: Mutex<Slots> = Mutex::new(Slots {
            free: 0,
            next: 0,
            end: 0,
        });

        fn slots() -> MutexGuard<'static, Slots> {
            SLOTS.lock().unwrap_or_else(PoisonError::into_inner)
        }

        pub fn on() -> bool {
            START.load(Ordering::Acquire) != 0
        }

        pub fn keep() -> bool {
            let mut slots = slots();
            if on() {
                return true;
            }
            // SAFETY: a mapping at an address of the system's choosing, which touches no memory of ours and cannot be
            // read or written yet; the result is checked for failure.
            let start = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    RESERVED + REGION_BYTES,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            if start == libc::MAP_FAILED {
                return false;
            }
            // each region starts on a multiple of its size, whatever pages a GPU's driver counts in
            let start = (start as usize).next_multiple_of(REGION_BYTES);
            (slots.next, slots.end) = (start, start);
            START.store(start, Ordering::Release);
            true
        }

        pub fn find(address: usize) -> Option<Place> {
            let start = START.load(Ordering::Acquire);
            let at = address.checked_sub(start).filter(|&at| start != 0 && at < RESERVED)?;
            let region = at / REGION_BYTES;
            Some(Place {
                region,
                start: NonNull::new((start + region * REGION_BYTES) as *mut u8)?,
                offset: at % REGION_BYTES,
            })
        }

        /// A place for a block, and whether its bytes are 0; `None` before [`keep`], or where there is no more memory.
        pub fn take() -> Option<(*mut u8, bool)> {
            let start = START.load(Ordering::Acquire);
            if start == 0 {
                return None;
            }
            let mut slots = slots();
            if slots.free != 0 {
                let p = slots.free as *mut u8;
                // SAFETY: a freed place, which nothing uses, whose first bytes `give_back` wrote; it starts a page.
                slots.free = unsafe { p.cast::<usize>().read() };
                return Some((p, false));
            }
            if slots.next == slots.end {
                if slots.end == start + RESERVED {
                    return None;
                }
                // SAFETY: the next addresses of those `keep` set aside for this, which nothing uses yet.
                let made = unsafe {
                    libc::mprotect(
                        slots.end as *mut libc::c_void,
                        REGION_BYTES,
                        libc::PROT_READ | libc::PROT_WRITE,
                    )
                };
                if made != 0 {
                    return None;
                }
                slots.end += REGION_BYTES;
            }
            let p = slots.next as *mut u8;
            slots.next += SLOT_BYTES;
            Some((p, true))
        }

        /// # Safety
        /// `p` is a block from [`take`], not given back yet, and nothing uses it after this.
        pub unsafe fn give_back(p: *mut u8) {
            let mut slots = slots();
            // SAFETY: by the caller, a place that nothing uses any more; it is writable and starts a page.
            unsafe { p.cast::<usize>().write(slots.free) };
            slots.free = p as usize;
        }

        const _: () = assert!(REGION_BYTES.is_multiple_of(SLOT_BYTES));
    }

    /// From now on, has storage blocks come from regions, where this process's allocator is
    /// [`PintailAllocator`](super::PintailAllocator); false where the system has none.
    pub fn keep() -> bool {
        system::keep()
    }

    /// Where the block that starts at `address` is, if it is in a region.
    pub fn find(address: *const u8) -> Option<Place> {
        system::find(address.addr())
    }

    pub(super) use system::{give_back, on, take};
}

#[cfg(not(all(target_os = "macos", not(miri))))]
mod map {
    /// Only compared with: nothing is mapped here.
    pub const PAGE: usize = 16 * 1024;

    pub fn map(_size: usize) -> *mut u8 {
        unreachable!("only macOS maps blocks")
    }

    pub fn map_zeroed(_size: usize) -> *mut u8 {
        unreachable!("only macOS maps blocks")
    }

    /// # Safety
    /// Never called: only macOS maps blocks.
    pub unsafe fn unmap(_p: *mut u8, _size: usize) {
        unreachable!("only macOS maps blocks")
    }
}

// SAFETY: every block is either the system allocator's, or in one of the `regions`, which its address tells, or a mapping
// of its own, by its size and alignment alone ([`mapped`]), which `GlobalAlloc` passes back unchanged to `dealloc` and `realloc`; mappings are page-aligned, so
// they meet any alignment up to a page, and `alloc_zeroed` gives them zeroed.
unsafe impl GlobalAlloc for PintailAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if mapped(layout.size(), layout.align()) {
            return map::map(layout.size());
        }
        if in_region(layout)
            && let Some((p, _)) = regions::take()
        {
            return p;
        }
        // SAFETY: the caller's layout, which is non-zero in size, as `GlobalAlloc::alloc` asks.
        unsafe { Small.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if mapped(layout.size(), layout.align()) {
            return map::map_zeroed(layout.size());
        }
        if in_region(layout)
            && let Some((p, zeroed)) = regions::take()
        {
            if !zeroed {
                // SAFETY: a place for a block of this size that nothing uses.
                unsafe { std::ptr::write_bytes(p, 0, layout.size()) };
            }
            return p;
        }
        // SAFETY: the caller's layout, as above.
        unsafe { Small.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        if mapped(layout.size(), layout.align()) {
            // SAFETY: a block of this layout is a mapping of its size (`alloc`, `realloc`), which the caller frees.
            unsafe { map::unmap(p, layout.size()) };
            return;
        }
        if in_region(layout) && regions::find(p).is_some() {
            // SAFETY: only `regions::take` gives out addresses in regions, and the caller frees this one.
            unsafe { regions::give_back(p) };
            return;
        }
        // SAFETY: a block of this layout came from the system allocator, with this layout.
        unsafe { Small.dealloc(p, layout) }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let (old_mapped, new_mapped) = (mapped(layout.size(), layout.align()), mapped(new_size, layout.align()));
        // a block that grows to a storage block's size stays the system's: nothing asks for one that way
        let old_in_region = in_region(layout) && regions::find(p).is_some();
        if !(old_mapped || new_mapped || old_in_region) {
            // SAFETY: the system allocator's block with its layout, and the caller's new size.
            return unsafe { Small.realloc(p, layout, new_size) };
        }
        // SAFETY: `new_size` is non-zero and does not overflow when rounded to the alignment, as
        // `GlobalAlloc::realloc` asks of the caller.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        // SAFETY: a layout of non-zero size.
        let q = unsafe { self.alloc(new_layout) };
        if !q.is_null() {
            // SAFETY: `p` holds `layout.size()` bytes and `q` holds `new_size`, two blocks that do not overlap; the
            // old block is freed with its layout and not used again.
            unsafe {
                std::ptr::copy_nonoverlapping(p, q, layout.size().min(new_size));
                self.dealloc(p, layout);
            }
        }
        q
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_apart_is_for_blocks_between_the_thresholds() {
        assert_eq!(room_apart(0, 8), 0);
        assert_eq!(room_apart(GROWN_LIST_FROM / 8, 8), GROWN_LIST_FROM / 8);
        assert_eq!(room_apart(MAPPED_LIST_BYTES / 8, 8), MAPPED_LIST_BYTES / 8);
        assert_eq!(room_apart(usize::MAX, 8), usize::MAX);
        assert_eq!(room_apart(usize::MAX, 0), usize::MAX);
        let between = room_apart(GROWN_LIST_FROM, 3);
        if cfg!(all(target_os = "linux", target_env = "gnu", not(miri))) {
            assert!(between * 3 >= MAPPED_LIST_BYTES);
        } else {
            assert_eq!(between, GROWN_LIST_FROM);
        }
    }

    #[test]
    fn grow_list_keeps_items_and_jumps_past_the_threshold() {
        let mut list: Vec<u64> = (0..1000).collect();
        grow_list(&mut list, 2000);
        assert!(list.capacity() >= 2000);
        assert!(list.capacity() * 8 < GROWN_LIST_FROM);
        let big = GROWN_LIST_FROM / 8 + 1;
        grow_list(&mut list, big);
        assert!(list.capacity() >= big);
        if cfg!(all(target_os = "linux", target_env = "gnu", not(miri))) {
            assert!(list.capacity() * 8 >= MAPPED_LIST_BYTES);
            assert_eq!(list_bytes(&list), list.len() * 8);
        }
        list.resize(big * 5, 7);
        grow_list(&mut list, big * 9);
        list.resize(big * 9, 9);
        assert!(list[..1000].iter().copied().eq(0..1000));
        assert_eq!(list[big * 5 - 1], 7);
        assert_eq!(list[big * 9 - 1], 9);
    }

    /// Freed blocks between blocks that live on: glibc keeps their pages until it is asked, and the others stay as they
    /// were.
    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
    fn freed_memory_goes_back_to_the_system() {
        let own_memory = || {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find_map(|line| line.strip_prefix("RssAnon:")).unwrap();
            line.split_whitespace().next().unwrap().parse::<usize>().unwrap() * 1024
        };
        // 256 MiB in blocks below any size that glibc maps on its own, of which every 16th stays
        let mut blocks: Vec<Vec<u8>> = (0..4096).map(|i| vec![(i % 251) as u8 + 1; 64 << 10]).collect();
        let mut place = 0;
        blocks.retain(|_| {
            place += 1;
            place % 16 == 0
        });
        let before = own_memory();
        give_back_freed();
        let after = own_memory();
        // other tests run meanwhile, so half of what was freed is enough
        assert!(after + (120 << 20) < before, "{before} bytes before, {after} after");
        for (i, block) in blocks.iter().enumerate() {
            let byte = ((i * 16 + 15) % 251) as u8 + 1;
            assert!(block.iter().all(|&b| b == byte), "block {i}");
        }
    }

    /// Whether every byte of `block` is `byte`. Miri takes minutes to look at megabytes one byte at a time, so there
    /// they are compared 4 KiB at a time, which it does in one step.
    fn all_are(block: &[u8], byte: u8) -> bool {
        if cfg!(miri) {
            block.chunks(4096).all(|part| *part == [byte; 4096][..part.len()])
        } else {
            block.iter().all(|&b| b == byte)
        }
    }

    /// Writes 0, 1, 2 and so on over `block`, from 0 again after 255; under Miri 4 KiB at a time, as [`all_are`].
    fn count_up(block: &mut [u8]) {
        if cfg!(miri) {
            let numbers: [u8; 4096] = std::array::from_fn(|i| i as u8);
            for part in block.chunks_mut(4096) {
                part.copy_from_slice(&numbers[..part.len()]);
            }
        } else {
            for (i, b) in block.iter_mut().enumerate() {
                *b = i as u8;
            }
        }
    }

    /// Whether every byte of `block` is as [`count_up`] wrote it.
    fn counts_up(block: &[u8]) -> bool {
        if cfg!(miri) {
            let numbers: [u8; 4096] = std::array::from_fn(|i| i as u8);
            block.chunks(4096).all(|part| *part == numbers[..part.len()])
        } else {
            block.iter().enumerate().all(|(i, &b)| b == i as u8)
        }
    }

    /// Writes `byte` over `size` bytes at `p` and checks they read back.
    ///
    /// # Safety
    /// `p` holds `size` writable bytes.
    unsafe fn fill(p: *mut u8, size: usize, byte: u8) {
        // SAFETY: by the caller.
        let block = unsafe { std::slice::from_raw_parts_mut(p, size) };
        block.fill(byte);
        assert!(all_are(block, byte));
    }

    #[test]
    fn blocks_of_every_size_come_and_go() {
        let a = PintailAllocator;
        for size in [
            8,
            4096,
            STORAGE_BLOCK_BYTES - 1,
            STORAGE_BLOCK_BYTES,
            MAPPED_FROM - 1,
            MAPPED_FROM,
            MAPPED_FROM + 1,
            3 * MAPPED_FROM,
        ] {
            let layout = Layout::from_size_align(size, 16).unwrap();
            // SAFETY: a layout of non-zero size; the block is written within its size and freed with its layout.
            unsafe {
                let p = a.alloc(layout);
                assert!(!p.is_null());
                fill(p, size, 7);
                a.dealloc(p, layout);
                let z = a.alloc_zeroed(layout);
                assert!(all_are(std::slice::from_raw_parts(z, size), 0));
                a.dealloc(z, layout);
            }
        }
    }

    /// Blocks from before and after [`regions::keep`] come and go, are whole, and are zeroed when asked.
    // There are no regions under Miri, so it would spend minutes on a test of the system allocator.
    #[cfg_attr(miri, ignore)]
    #[test]
    fn blocks_in_regions_come_and_go() {
        let a = PintailAllocator;
        let layout = Layout::from_size_align(STORAGE_BLOCK_BYTES, 1).unwrap();
        // SAFETY: blocks of a non-zero layout, written within their size and freed or reallocated with it.
        unsafe {
            let before = a.alloc(layout);
            fill(before, layout.size(), 1);
            let kept = regions::keep();
            assert_eq!(kept, cfg!(all(target_os = "linux", not(miri))));
            assert_eq!(regions::keep(), kept, "asking again changes nothing");
            assert_eq!(regions::find(before), None);
            // more than a region has
            let count = if kept { 300 } else { 3 };
            let blocks: Vec<*mut u8> = (0..count).map(|_| a.alloc(layout)).collect();
            for (i, &p) in blocks.iter().enumerate() {
                assert!(!p.is_null());
                std::slice::from_raw_parts_mut(p, layout.size()).fill(i as u8);
            }
            for (i, &p) in blocks.iter().enumerate() {
                assert!(
                    std::slice::from_raw_parts(p, layout.size())
                        .iter()
                        .all(|&b| b == i as u8)
                );
                let place = regions::find(p);
                assert_eq!(place.is_some(), kept);
                if let Some(place) = place {
                    assert_eq!(place.start.as_ptr().add(place.offset), p);
                    assert!(place.offset + layout.size() <= regions::REGION_BYTES);
                    assert_eq!(p as usize % 4096, 0);
                }
            }
            for &p in &blocks[1..] {
                a.dealloc(p, layout);
            }
            a.dealloc(before, layout);
            let again = a.alloc_zeroed(layout);
            assert!(std::slice::from_raw_parts(again, layout.size()).iter().all(|&b| b == 0));
            assert_eq!(regions::find(again).is_some(), kept);
            // out of its region and back in malloc's
            let grown = a.realloc(again, layout, layout.size() + 100);
            assert_eq!(regions::find(grown), None);
            assert!(std::slice::from_raw_parts(grown, layout.size()).iter().all(|&b| b == 0));
            a.dealloc(grown, Layout::from_size_align(layout.size() + 100, 1).unwrap());
            assert!(
                std::slice::from_raw_parts(blocks[0], layout.size())
                    .iter()
                    .all(|&b| b == 0)
            );
            a.dealloc(blocks[0], layout);
        }
    }

    #[test]
    fn realloc_keeps_the_bytes_across_the_threshold() {
        let a = PintailAllocator;
        let sizes = [1000, MAPPED_FROM + 10, 2 * MAPPED_FROM, MAPPED_FROM - 10, 64];
        let mut layout = Layout::from_size_align(sizes[0], 8).unwrap();
        // SAFETY: each block is the last one `realloc` gave, with the layout of its size; reads stay within the
        // bytes both sizes hold, which `realloc` keeps.
        unsafe {
            let mut p = a.alloc(layout);
            count_up(std::slice::from_raw_parts_mut(p, layout.size()));
            for &size in &sizes[1..] {
                let kept = layout.size().min(size);
                p = a.realloc(p, layout, size);
                assert!(!p.is_null());
                layout = Layout::from_size_align(size, 8).unwrap();
                let bytes = std::slice::from_raw_parts_mut(p, size);
                assert!(counts_up(&bytes[..kept]));
                count_up(bytes);
            }
            a.dealloc(p, layout);
        }
    }

    #[test]
    fn aligned_blocks_are_aligned() {
        let a = PintailAllocator;
        for align in [64, 4096] {
            let layout = Layout::from_size_align(2 * MAPPED_FROM, align).unwrap();
            // SAFETY: a layout of non-zero size, freed with it.
            unsafe {
                let p = a.alloc(layout);
                assert_eq!(p as usize % align, 0);
                a.dealloc(p, layout);
            }
        }
    }

    #[test]
    // 160 MB written and read a byte at a time: Miri took hours over it, and CI stopped the job. Under Miri every
    // block comes from the system allocator (the mapping code is macOS only, and not built for Miri), so the test
    // would check nothing of this file there.
    #[cfg_attr(miri, ignore)]
    fn blocks_kept_past_the_hot_ones_are_given_out_again_whole() {
        let a = PintailAllocator;
        // more bytes than are kept hot, freed together: the first are kept as they are, the rest marked reusable
        let layout = Layout::from_size_align(2 << 20, 16).unwrap();
        let blocks = 40;
        for round in 0..2u8 {
            // SAFETY: blocks of a non-zero layout, written within their size and freed with it.
            unsafe {
                let taken: Vec<*mut u8> = (0..blocks)
                    .map(|i| {
                        let p = if i % 2 == 0 {
                            a.alloc_zeroed(layout)
                        } else {
                            a.alloc(layout)
                        };
                        assert!(!p.is_null());
                        if i % 2 == 0 {
                            assert!(std::slice::from_raw_parts(p, layout.size()).iter().all(|&b| b == 0));
                        }
                        fill(p, layout.size(), round + 1);
                        p
                    })
                    .collect();
                for p in taken {
                    a.dealloc(p, layout);
                }
            }
        }
    }

    #[test]
    fn a_freed_block_given_out_again_is_zeroed_when_asked() {
        let a = PintailAllocator;
        // a storage block's size: freed, it is kept, and the next block of its size is it (or another test's)
        let layout = Layout::from_size_align(STORAGE_BLOCK_BYTES, 16).unwrap();
        // SAFETY: blocks of a non-zero layout, written within their size and freed with it.
        unsafe {
            let p = a.alloc(layout);
            fill(p, layout.size(), 0xAB);
            a.dealloc(p, layout);
            let q = a.alloc_zeroed(layout);
            assert!(!q.is_null());
            assert!(all_are(std::slice::from_raw_parts(q, layout.size()), 0));
            fill(q, layout.size(), 0xCD);
            a.dealloc(q, layout);
            let r = a.alloc(layout);
            fill(r, layout.size(), 1);
            a.dealloc(r, layout);
        }
    }
}
