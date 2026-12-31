// Ported from cpp-baseline/src/storage/buffer/buffer_pool.cpp, cpp-baseline/src/storage/buffer/buffer_pool_reservation.cpp and
// `EvictBlocksOrThrow`, `SetMemoryLimit`, `GetMemoryUsageInfo` and `InMemoryWarning` of
// cpp-baseline/src/storage/standard_buffer_manager.cpp @ rust-port-baseline
//
//! The memory of a database instance, which `memory_limit` bounds: one pool that the files' cached
//! blocks ([`BufferManager`]) and the operators' reservations (`QueryMemory`) all take from, by
//! [`MemoryTag`]. The databases attached to an instance share its pool, as they share C++'s buffer
//! manager, and so do all its connections.
//!
//! C++ keeps every buffer in blocks that the pool can evict. Here the cached blocks of the files can
//! be evicted; what operators hold can't, and they spill it themselves when the pool says no.

use super::external_file_cache::ExternalFileCache;
use super::temporary_memory_manager::{TemporaryMemoryContext, TemporaryMemoryManager};
use parking_lot::{Mutex, RwLock};
use pintaildb_common::memory_tag::{MEMORY_TAG_COUNT, MemoryInformation, MemoryTag, MemoryUsage};
use pintaildb_common::string_util::bytes_to_human_readable;
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

/// Memory that C++ keeps in blocks of the buffer manager, which it writes to a temporary file when the pool needs
/// room, and that Pintail keeps in memory regardless: the rows of an in-memory table, those an operator keeps
/// without spilling, a result. It counts in memory while the pool has room for it within the limit it is set with,
/// and counts as offloaded (`temporary_storage_bytes`) past that, or once something that has to be in memory needs
/// the room ([`BufferPool::try_reserve_within`]). So the pool reports it, and leaves the room to what C++ would have
/// given it to, rather than fail a query that C++ runs.
#[derive(Debug)]
pub struct Offloadable {
    pool: Arc<BufferPool>,
    id: u64,
    tag: MemoryTag,
    bytes: usize,
}

static NEXT_OFFLOADABLE: AtomicU64 = AtomicU64::new(0);

impl Offloadable {
    pub fn new(pool: Arc<BufferPool>, tag: MemoryTag) -> Self {
        Self {
            pool,
            id: NEXT_OFFLOADABLE.fetch_add(1, Ordering::Relaxed),
            tag,
            bytes: 0,
        }
    }

    /// It takes `bytes` now, in memory as far as the pool has room for them within `limit`.
    pub fn set(&mut self, bytes: usize, limit: usize) {
        self.bytes = bytes;
        self.pool.set_offloadable(self.id, self.tag, bytes, limit);
    }

    /// What it takes, in memory or offloaded.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The part of the limit that operators may hold (`MAXIMUM_MEMORY_LIMIT_RATIO`), which leaves the rest for
    /// the blocks that scans pin: the limit to [`Self::set`] with.
    pub fn operators_limit(&self) -> usize {
        (self.pool.max_memory() as f64 * super::temporary_memory_manager::MAXIMUM_MEMORY_LIMIT_RATIO) as usize
    }
}

impl Drop for Offloadable {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.pool.set_offloadable(self.id, self.tag, 0, 0);
        }
    }
}

/// How often a request makes room again after other threads took it: far more often than threads are that fast, and
/// still over in a moment.
const MOST_ROUNDS: usize = 1000;

/// `BufferPool`
#[derive(Debug)]
pub struct BufferPool {
    /// `maximum_memory`
    max_memory: AtomicUsize,
    /// `memory_usage`: all tags together
    total: AtomicUsize,
    /// `memory_usage` by tag
    used: [AtomicUsize; MEMORY_TAG_COUNT],
    /// `evicted_data_per_tag`: what went to temporary files, by tag
    evicted: [AtomicU64; MEMORY_TAG_COUNT],
    /// when cached blocks were last used, across all files, for which goes first
    clock: AtomicU64,
    /// the block caches that take from this pool, which it evicts from: the files' and the external file cache
    caches: Mutex<Vec<Weak<dyn EvictableCache>>>,
    /// `DatabaseInstance::GetExternalFileCache`: made when it is first asked for
    external_file_cache: std::sync::OnceLock<Arc<ExternalFileCache>>,
    /// the disk cache of remote databases' blocks (`remote_block_cache_directory`)
    remote_block_cache: Arc<super::remote_block_cache::RemoteBlockCache>,
    /// `temp_directory`, where it is set: without one, nothing can be offloaded
    temporary_directory: RwLock<Option<PathBuf>>,
    /// `GetTemporaryMemoryManager`: what each operator may hold before it spills
    temporary_memory: Arc<TemporaryMemoryManager>,
    /// `ConnectionManager::GetConnectionCount` of the instance, as its last query saw it
    connections: AtomicUsize,
    /// what C++ keeps in blocks it can write to a temporary file and Pintail can't (in-memory tables, kept rows of
    /// operators, results), by [`Offloadable`]: its tag, what is counted in memory and what counts as offloaded
    offloadable: Mutex<HashMap<u64, (MemoryTag, usize, usize)>>,
    /// `storage_block_prefetch`, as the instance's last statement saw it
    block_prefetch: AtomicU8,
}

/// `StorageBlockPrefetch`: when a scan, or the load of a database, reads the blocks it is about to pin ahead of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum StorageBlockPrefetch {
    /// files that are not on a local disk (the default)
    #[default]
    RemoteOnly = 0,
    Never = 1,
    /// every database file
    AlwaysPrefetch = 2,
    /// every database file, and runs of one block too, for tests
    DebugForceAlways = 3,
}

impl StorageBlockPrefetch {
    /// The value of the setting, as `EnumUtil::FromString` takes it (any case).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "REMOTE_ONLY" => Some(Self::RemoteOnly),
            "NEVER" => Some(Self::Never),
            "ALWAYS_PREFETCH" => Some(Self::AlwaysPrefetch),
            "DEBUG_FORCE_ALWAYS" => Some(Self::DebugForceAlways),
            _ => None,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Never,
            2 => Self::AlwaysPrefetch,
            3 => Self::DebugForceAlways,
            _ => Self::RemoteOnly,
        }
    }
}

impl BufferPool {
    pub fn new(max_memory: usize) -> Arc<Self> {
        Arc::new(Self {
            max_memory: AtomicUsize::new(max_memory),
            total: AtomicUsize::new(0),
            used: std::array::from_fn(|_| AtomicUsize::new(0)),
            evicted: std::array::from_fn(|_| AtomicU64::new(0)),
            clock: AtomicU64::new(0),
            caches: Mutex::default(),
            external_file_cache: std::sync::OnceLock::new(),
            remote_block_cache: super::remote_block_cache::RemoteBlockCache::new(),
            temporary_directory: RwLock::default(),
            temporary_memory: Arc::default(),
            connections: AtomicUsize::new(1),
            offloadable: Mutex::default(),
            block_prefetch: AtomicU8::new(StorageBlockPrefetch::RemoteOnly as u8),
        })
    }

    /// `storage_block_prefetch`, as last set.
    pub fn block_prefetch(&self) -> StorageBlockPrefetch {
        StorageBlockPrefetch::from_u8(self.block_prefetch.load(Ordering::Relaxed))
    }

    /// `storage_block_prefetch` from now on, for every file of the instance.
    pub fn set_block_prefetch(&self, mode: StorageBlockPrefetch) {
        self.block_prefetch.store(mode as u8, Ordering::Relaxed);
    }

    /// `GetMaxMemory`
    pub fn max_memory(&self) -> usize {
        self.max_memory.load(Ordering::Relaxed)
    }

    /// `GetUsedMemory`
    pub fn used_memory(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    /// What `tag` holds in memory now.
    pub fn used_by(&self, tag: MemoryTag) -> usize {
        self.used[tag.index()].load(Ordering::Relaxed)
    }

    /// `SetLimit`: the limit from now on. The cached blocks over it that nobody holds go; when what is
    /// held is over it, the limit is still taken, and what is held goes back under it as it is let go.
    pub fn set_limit(&self, bytes: usize) {
        let old = self.max_memory.swap(bytes, Ordering::Relaxed);
        if bytes < old && !self.evict_blocks(0, bytes) {
            self.offload(0, bytes);
        }
    }

    /// `SetTemporaryDirectory`, for [`Self::in_memory_warning`].
    pub fn set_temporary_directory(&self, directory: Option<PathBuf>) {
        *self.temporary_directory.write() = directory;
    }

    /// `HasTemporaryDirectory`
    pub fn has_temporary_directory(&self) -> bool {
        self.temporary_directory.read().is_some()
    }

    /// The connections of the instance, which the operators' reservations leave room for.
    pub fn set_connection_count(&self, connections: usize) {
        self.connections.store(connections.max(1), Ordering::Relaxed);
    }

    /// `GetTemporaryMemoryManager`
    pub fn temporary_memory(&self) -> &Arc<TemporaryMemoryManager> {
        &self.temporary_memory
    }

    /// What the temporary memory manager reads of the instance (`UpdateConfiguration`), with the threads a
    /// query runs on.
    pub fn temporary_memory_context(&self, threads: usize) -> TemporaryMemoryContext {
        let max_memory = self.max_memory();
        TemporaryMemoryContext {
            max_memory,
            has_temporary_directory: self.has_temporary_directory(),
            threads,
            connections: self.connections.load(Ordering::Relaxed),
            // `GetOperatorMemoryLimit`
            query_max_memory: max_memory,
        }
    }

    /// `InMemoryWarning`: what an out-of-memory error adds when nothing can be offloaded.
    pub fn in_memory_warning(&self) -> &'static str {
        if self.temporary_directory.read().is_some() {
            return "";
        }
        "\nDatabase is launched in in-memory mode and no temporary directory is specified.\nUnused blocks cannot be \
         offloaded to disk.\n\nLaunch the database with a persistent storage back-end\nOr set SET \
         temp_directory='/path/to/tmp.tmp'"
    }

    /// The disk cache of the blocks of the instance's remote databases, which `remote_block_cache_directory` and
    /// `remote_block_cache_max_size` configure.
    pub fn remote_block_cache(&self) -> Arc<super::remote_block_cache::RemoteBlockCache> {
        self.remote_block_cache.clone()
    }

    /// `ExternalFileCache::Get`: the external file cache of the instance.
    pub fn external_file_cache(self: &Arc<Self>) -> Arc<ExternalFileCache> {
        let cache = self.external_file_cache.get_or_init(|| {
            let cache = ExternalFileCache::new(Arc::downgrade(self));
            let evictable: Arc<dyn EvictableCache> = cache.clone();
            self.register(Arc::downgrade(&evictable));
            cache
        });
        Arc::clone(cache)
    }

    /// Counts `bytes` of `tag` whatever the limit, without evicting: what C++ reserves of the pool for bookkeeping
    /// (`TempBufferPoolReservation::Resize`).
    pub fn account(&self, tag: MemoryTag, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.total.fetch_add(bytes, Ordering::Relaxed);
        self.used[tag.index()].fetch_add(bytes, Ordering::Relaxed);
    }

    /// A tick of the clock that orders the use of cached blocks.
    pub(super) fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A block cache takes from this pool from now on.
    pub(super) fn register(&self, cache: Weak<dyn EvictableCache>) {
        let mut caches = self.caches.lock();
        caches.retain(|cache| cache.strong_count() > 0);
        caches.push(cache);
    }

    /// Adds `bytes` of `tag` if that keeps the pool within `limit`.
    fn try_add(&self, tag: MemoryTag, bytes: usize, limit: usize) -> bool {
        let added = self
            .total
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                total.checked_add(bytes).filter(|&total| total <= limit)
            })
            .is_ok();
        if added {
            self.used[tag.index()].fetch_add(bytes, Ordering::Relaxed);
        }
        added
    }

    /// `EvictBlocks`: takes `bytes` of `tag` from the pool, evicting cached blocks for room as needed, while
    /// the pool stays within `limit`. False, with nothing taken, when what is held leaves no room.
    pub fn try_reserve_within(&self, tag: MemoryTag, bytes: usize, limit: usize) -> bool {
        if bytes == 0 || self.try_add(tag, bytes, limit) {
            return true;
        }
        // The room made here is for anyone: another thread may take it first, so this goes on until there is none to make.
        // It ends also where others put back what gives way as fast as it goes, and `bytes` would never fit.
        for _ in 0..MOST_ROUNDS {
            if !(self.evict_blocks(bytes, limit) || self.offload(bytes, limit)) {
                return false;
            }
            if self.try_add(tag, bytes, limit) {
                return true;
            }
        }
        false
    }

    /// [`Offloadable::set`].
    fn set_offloadable(&self, id: u64, tag: MemoryTag, bytes: usize, limit: usize) {
        let mut offloadable = self.offloadable.lock();
        let (_, resident, offloaded) = offloadable.remove(&id).unwrap_or((tag, 0, 0));
        self.release(tag, resident);
        self.remove_evicted(tag, offloaded as u64);
        let room = limit.saturating_sub(self.used_memory());
        let mut resident = bytes.min(room);
        if resident > 0 && !self.try_add(tag, resident, limit) {
            resident = 0;
        }
        let offloaded = bytes - resident;
        self.add_evicted(tag, offloaded as u64);
        if bytes > 0 {
            offloadable.insert(id, (tag, resident, offloaded));
        }
    }

    /// `EvictBlocks` of the blocks C++ could write to a temporary file ([`Offloadable`]): what they count in memory
    /// goes to what they count as offloaded until `bytes` more fit within `limit`. False if they had nothing to give and
    /// there is no room.
    fn offload(&self, bytes: usize, limit: usize) -> bool {
        let mut offloadable = self.offloadable.lock();
        let mut moved = false;
        for (tag, resident, offloaded) in offloadable.values_mut() {
            let over = (self.used_memory() + bytes).saturating_sub(limit);
            if over == 0 {
                // (seen once is enough: whoever asked tries for it, and asks again if another thread was faster)
                return true;
            }
            let take = over.min(*resident);
            if take == 0 {
                continue;
            }
            self.release(*tag, take);
            self.add_evicted(*tag, take as u64);
            *resident -= take;
            *offloaded += take;
            moved = true;
        }
        moved || self.used_memory().saturating_add(bytes) <= limit
    }

    /// [`Self::try_reserve_within`] the limit.
    pub fn try_reserve(&self, tag: MemoryTag, bytes: usize) -> bool {
        self.try_reserve_within(tag, bytes, self.max_memory())
    }

    /// `EvictBlocksOrThrow`: [`Self::try_reserve`], or C++'s out-of-memory error, `what` saying what the
    /// memory was for ("could not allocate block of size 256.0 KiB").
    pub fn reserve(&self, tag: MemoryTag, bytes: usize, what: impl FnOnce() -> String) -> Result<()> {
        if self.try_reserve(tag, bytes) {
            return Ok(());
        }
        Err(self.out_of_memory(&what()))
    }

    /// The out-of-memory error of `EvictBlocksOrThrow`, after `what`, with what a user can do about it
    /// (`ExtendOutOfMemoryError`).
    pub fn out_of_memory(&self, what: &str) -> Error {
        Error::new(
            ErrorKind::OutOfMemory,
            format!(
                "{what} ({}/{} used){}\n\nPossible solutions:\n* Increasing the memory limit (SET \
                 memory_limit='...GB')\n* Reducing the number of threads (SET threads=X)",
                bytes_to_human_readable(self.used_memory() as u64),
                bytes_to_human_readable(self.max_memory() as u64),
                self.in_memory_warning()
            ),
        )
    }

    /// Gives back `bytes` of `tag`.
    pub fn release(&self, tag: MemoryTag, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let saturating_sub = |counter: &AtomicUsize| {
            let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_sub(bytes))
            });
        };
        saturating_sub(&self.used[tag.index()]);
        saturating_sub(&self.total);
    }

    /// `bytes` of `tag` went to a temporary file.
    pub fn add_evicted(&self, tag: MemoryTag, bytes: u64) {
        self.evicted[tag.index()].fetch_add(bytes, Ordering::Relaxed);
    }

    /// `bytes` of `tag` that were in a temporary file are gone from it.
    pub fn remove_evicted(&self, tag: MemoryTag, bytes: u64) {
        let _ = self.evicted[tag.index()].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |evicted| {
            Some(evicted.saturating_sub(bytes))
        });
    }

    /// The caches that are still there.
    fn live_caches(&self) -> Vec<Arc<dyn EvictableCache>> {
        self.caches.lock().iter().filter_map(Weak::upgrade).collect()
    }

    /// Evicts cached blocks that nobody holds, least recently used first across all files, until `bytes` more
    /// fit within `limit`. It goes on to a tenth below that, so that the reservations after this one don't each
    /// look through all blocks again. Whether there was room for `bytes`, which another thread may have taken since:
    /// false only once there are no more blocks to evict.
    fn evict_blocks(&self, bytes: usize, limit: usize) -> bool {
        let fits = |pool: &Self| pool.used_memory().saturating_add(bytes) <= limit;
        if fits(self) {
            return true;
        }
        let caches = self.live_caches();
        let mut victims = Vec::new();
        for (cache, buffer) in caches.iter().enumerate() {
            buffer.evictable(&mut |last_use, block| victims.push((last_use, cache, block)));
        }
        victims.sort_unstable();
        let target = (limit - limit / 10).saturating_sub(bytes);
        for (_, cache, block) in victims {
            if self.used_memory() <= target {
                #[cfg(test)]
                tests::room_was_made(self);
                // (as in `offload`, seen once is enough; more than the limit never fits)
                return bytes <= limit;
            }
            caches[cache].evict(block);
        }
        fits(self)
    }
}

/// A cache of blocks that take from the pool and that it may evict when it needs room.
pub trait EvictableCache: Send + Sync + std::fmt::Debug {
    /// Each block that nobody holds, with when it was last used: `found(last_use, id)`.
    fn evictable(&self, found: &mut dyn FnMut(u64, u64));
    /// Evicts block `id`, if it is still there and nobody holds it.
    fn evict(&self, id: u64);
}

impl MemoryUsage for BufferPool {
    fn used_memory(&self) -> u64 {
        BufferPool::used_memory(self) as u64
    }

    fn max_memory(&self) -> u64 {
        BufferPool::max_memory(self) as u64
    }

    fn memory_usage_info(&self) -> Vec<MemoryInformation> {
        MemoryTag::ALL
            .iter()
            .map(|&tag| MemoryInformation {
                tag,
                size: self.used_by(tag) as u64,
                evicted_data: self.evicted[tag.index()].load(Ordering::Relaxed),
            })
            .collect()
    }
}

/// `BufferPoolReservation`: bytes of a tag taken from the pool, given back when it goes.
#[derive(Debug)]
pub struct BufferPoolReservation {
    pool: Arc<BufferPool>,
    tag: MemoryTag,
    size: usize,
}

impl BufferPoolReservation {
    pub fn new(pool: Arc<BufferPool>, tag: MemoryTag) -> Self {
        Self { pool, tag, size: 0 }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// `Resize` to `size`, if the pool has room for what it grows by; false, with nothing changed, if not.
    pub fn try_resize(&mut self, size: usize) -> bool {
        if size > self.size {
            if !self.pool.try_reserve(self.tag, size - self.size) {
                return false;
            }
        } else {
            self.pool.release(self.tag, self.size - size);
        }
        self.size = size;
        true
    }
}

impl Drop for BufferPoolReservation {
    fn drop(&mut self) {
        self.pool.release(self.tag, self.size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Threads that ask at once each get room as long as an [`Offloadable`] has some to give, also when another thread
    /// takes what was just made.
    #[test]
    fn threads_do_not_take_each_others_room() {
        for _ in 0..200 {
            let pool = BufferPool::new(100_000);
            let mut table = Offloadable::new(pool.clone(), MemoryTag::InMemoryTable);
            table.set(100_000, 100_000);
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        start.wait();
                        for _ in 0..125 {
                            assert!(pool.try_reserve(MemoryTag::HashTable, 100));
                        }
                    });
                }
            });
            assert_eq!(pool.used_by(MemoryTag::HashTable), 100_000);
            assert!(!pool.try_reserve(MemoryTag::HashTable, 1));
        }
    }

    /// Blocks of [`Self::BLOCK`] bytes that nobody holds, as a file's cached blocks are after a scan.
    #[derive(Debug)]
    struct IdleBlocks {
        pool: Arc<BufferPool>,
        blocks: Mutex<std::collections::BTreeSet<u64>>,
    }

    impl IdleBlocks {
        const BLOCK: usize = 100;

        /// A pool of 100,000 bytes that 1000 of these blocks fill.
        fn full_pool() -> (Arc<BufferPool>, Arc<IdleBlocks>) {
            let pool = BufferPool::new(100_000);
            let blocks = Arc::new(IdleBlocks {
                pool: pool.clone(),
                blocks: Mutex::new((0..1000).collect()),
            });
            assert!(pool.try_reserve(MemoryTag::BaseTable, 1000 * Self::BLOCK));
            let cache: Arc<dyn EvictableCache> = blocks.clone();
            pool.register(Arc::downgrade(&cache));
            (pool, blocks)
        }
    }

    thread_local! {
        /// What another thread takes, once, as soon as this one has evicted enough blocks.
        static TAKEN_BY_ANOTHER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Called where `evict_blocks` has made the room it wanted.
    pub(super) fn room_was_made(pool: &BufferPool) {
        pool.account(MemoryTag::Allocator, TAKEN_BY_ANOTHER.take());
    }

    impl EvictableCache for IdleBlocks {
        fn evictable(&self, found: &mut dyn FnMut(u64, u64)) {
            self.blocks.lock().iter().for_each(|&block| found(block, block));
        }
        fn evict(&self, id: u64) {
            // (as the caches do, it gives back the memory before others see that the block is gone)
            let mut blocks = self.blocks.lock();
            if blocks.remove(&id) {
                self.pool.release(MemoryTag::BaseTable, Self::BLOCK);
            }
        }
    }

    /// As above, where the room comes from cached blocks: each time they are evicted makes room for four requests, of
    /// eight threads.
    #[test]
    fn threads_do_not_take_each_others_evicted_blocks() {
        const REQUEST: usize = 2500;
        for _ in 0..200 {
            let (pool, blocks) = IdleBlocks::full_pool();
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        start.wait();
                        for _ in 0..5 {
                            assert!(pool.try_reserve(MemoryTag::HashTable, REQUEST));
                        }
                    });
                }
            });
            assert_eq!(pool.used_by(MemoryTag::HashTable), 100_000);
            assert!(blocks.blocks.lock().is_empty());
            assert!(!pool.try_reserve(MemoryTag::HashTable, 1));
        }
    }

    /// Another thread takes all the room that evicting made before this one can: there are blocks left to evict, so it
    /// goes on with those.
    #[test]
    fn a_request_goes_on_while_there_are_blocks_to_evict() {
        let (pool, blocks) = IdleBlocks::full_pool();
        TAKEN_BY_ANOTHER.set(11_000);
        assert!(pool.try_reserve(MemoryTag::HashTable, 1000));
        assert_eq!(TAKEN_BY_ANOTHER.get(), 0);
        assert_eq!(pool.used_by(MemoryTag::Allocator), 11_000);
        assert!(!blocks.blocks.lock().is_empty());
        assert!(pool.used_memory() <= pool.max_memory());
    }

    /// A request for more than the limit is refused soon, also while another thread keeps filling the room it makes.
    #[test]
    fn a_request_that_never_fits_is_refused() {
        let pool = BufferPool::new(100_000);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut table = Offloadable::new(pool.clone(), MemoryTag::InMemoryTable);
                while !done.load(Ordering::Relaxed) {
                    table.set(100_000, 100_000);
                }
            });
            for _ in 0..100 {
                assert!(!pool.try_reserve(MemoryTag::HashTable, 100_001));
            }
            done.store(true, Ordering::Relaxed);
        });
        assert_eq!(pool.used_memory(), 0);
    }

    #[test]
    fn reservations_share_the_limit_and_come_back() {
        let pool = BufferPool::new(1000);
        assert!(pool.try_reserve(MemoryTag::HashTable, 600));
        assert!(!pool.try_reserve(MemoryTag::OrderBy, 500));
        assert!(pool.try_reserve(MemoryTag::OrderBy, 400));
        assert_eq!(pool.used_memory(), 1000);
        pool.release(MemoryTag::HashTable, 600);
        assert_eq!(pool.used_by(MemoryTag::HashTable), 0);
        assert_eq!(pool.used_by(MemoryTag::OrderBy), 400);
        {
            let mut reservation = BufferPoolReservation::new(pool.clone(), MemoryTag::ColumnData);
            assert!(reservation.try_resize(500));
            assert!(!reservation.try_resize(700));
            assert!(reservation.try_resize(100));
            assert_eq!(pool.used_memory(), 500);
        }
        assert_eq!(pool.used_memory(), 400);
        let error = pool
            .reserve(MemoryTag::HashTable, 2000, || {
                "could not allocate block of size 2.0 KiB".into()
            })
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("could not allocate block of size 2.0 KiB (400 bytes/1000 bytes used)")
        );
        assert_eq!(pool.memory_usage_info().len(), MEMORY_TAG_COUNT);
    }
}
