//! A small version of cpp-baseline/src/storage/standard_buffer_manager.cpp @ rust-port-baseline.
//!
//! Keeps blocks read from a file in memory while the instance's [`BufferPool`] has room for them, and lets the
//! pool evict those that nobody holds, least recently used first across all files. A pinned block is an
//! `Arc`, so a block in use stays valid; reading one in when the pool has no room left is C++'s
//! "failed to pin block" error.

use super::block_manager::SingleFileBlockManager;
use super::buffer_pool::{BufferPool, StorageBlockPrefetch};
use parking_lot::Mutex;
use pintaildb_common::Result;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::string_util::bytes_to_human_readable;
use pintaildb_common::sync::SleepingMutex;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug)]
pub struct BufferManager {
    blocks: Arc<SingleFileBlockManager>,
    pool: Arc<BufferPool>,
    state: SleepingMutex<State>,
    /// Blocks an append fills ahead of a checkpoint that have no id of the file yet (`PartialBlock` of
    /// `APPEND_TO_TABLE`), by the provisional id their segments have, and those that got one since.
    provisional: Mutex<HashMap<u64, Provisional>>,
}

/// Where the ids of blocks start that have none of the file yet.
pub const PROVISIONAL_BLOCK: u64 = 1 << 62;

/// `RegisterPrefetch`: the sorted ids of `blocks` of `size` bytes in runs of adjacent ids, as (first, count). Each run
/// is one read of at most 32 MiB (`MAX_PREFETCH_RUN_SIZE`), except that a lone block at the end of adjacent ids joins
/// the run before it rather than being a run of its own, when that run is not over 32 MiB already.
fn prefetch_runs(blocks: &[u64], size: usize) -> Vec<(u64, usize)> {
    const MAX_PREFETCH_RUN_SIZE: usize = 32 * 1024 * 1024;
    let mut runs: Vec<(u64, usize)> = Vec::new();
    for (index, &id) in blocks.iter().enumerate() {
        let new_run = match runs.last() {
            Some(&(first, count)) if first + count as u64 == id => {
                let run_size = count * size;
                let last_of_region = blocks.get(index + 1).is_none_or(|&next| next != id + 1);
                run_size + size > MAX_PREFETCH_RUN_SIZE && !(last_of_region && run_size <= MAX_PREFETCH_RUN_SIZE)
            }
            _ => true,
        };
        if new_run {
            runs.push((id, 1));
        } else if let Some(run) = runs.last_mut() {
            run.1 += 1;
        }
    }
    runs
}

#[derive(Debug, Clone)]
pub enum Provisional {
    /// still filling, in memory
    Open(Arc<Mutex<Vec<u8>>>),
    /// written to the file as this block
    Flushed(u64),
}

#[derive(Debug, Default)]
struct State {
    cached: HashMap<u64, Cached>,
    /// the bytes in `cached`
    used: usize,
    /// how many blocks went into `cached`, ever
    insertions: u64,
}

#[derive(Debug)]
struct Cached {
    block: Arc<Vec<u8>>,
    last_use: u64,
    tag: MemoryTag,
    /// what the pool counts for it: the block as allocated, with its header (`GetMemoryUsage`)
    size: usize,
}

impl BufferManager {
    /// The block cache of `blocks`, which takes from `pool`.
    pub fn new(blocks: Arc<SingleFileBlockManager>, pool: Arc<BufferPool>) -> Arc<Self> {
        let buffer = Arc::new(Self {
            blocks,
            pool: pool.clone(),
            state: SleepingMutex::default(),
            provisional: Mutex::default(),
        });
        let evictable: Arc<dyn super::buffer_pool::EvictableCache> = buffer.clone();
        pool.register(Arc::downgrade(&evictable));
        buffer
    }

    /// The pool of the instance, which the blocks take from.
    pub fn pool(&self) -> &Arc<BufferPool> {
        &self.pool
    }

    /// A block an append is filling, which segments in it are read from until it is written.
    pub fn open_provisional(&self, id: u64, bytes: Arc<Mutex<Vec<u8>>>) {
        self.provisional.lock().insert(id, Provisional::Open(bytes));
    }

    /// The block `id` is now block `block` of the file.
    pub fn flushed_provisional(&self, id: u64, block: u64) {
        self.provisional.lock().insert(id, Provisional::Flushed(block));
    }

    /// Block `id` of an append went: nothing reads it by this id any more.
    pub fn drop_provisional(&self, id: u64) {
        let gone = self.provisional.lock().remove(&id);
        drop(gone);
    }

    /// For tests: how many blocks of appends it knows by an id of their own.
    #[doc(hidden)]
    pub fn provisional_blocks(&self) -> usize {
        self.provisional.lock().len()
    }

    /// The block of the file that `id` is, where it is one an append wrote; `id` itself otherwise or while it isn't
    /// written yet.
    pub fn resolve(&self, id: u64) -> u64 {
        if id < PROVISIONAL_BLOCK {
            return id;
        }
        match self.provisional.lock().get(&id) {
            Some(Provisional::Flushed(block)) => *block,
            _ => id,
        }
    }

    /// `BufferPool::GetEvictionQueueInfo` of the one queue there is here: the blocks cached now and how many went in.
    /// Evicted blocks leave it at once, so it has no dead nodes.
    pub fn eviction_queue(&self) -> (u64, u64) {
        let state = self.state.lock();
        (state.cached.len() as u64, state.insertions)
    }

    pub fn block_manager(&self) -> &Arc<SingleFileBlockManager> {
        &self.blocks
    }

    /// The bytes of this file's blocks in memory.
    pub fn used_memory(&self) -> usize {
        self.state.lock().used
    }

    /// Writes block `block_id`, and forgets what was in it before: it was free, but a transaction may have read it since
    /// the checkpoint that freed it.
    pub fn write_block(&self, block_id: u64, data: &[u8]) -> Result<()> {
        self.blocks.write_block(block_id, data)?;
        self.forget(block_id);
        Ok(())
    }

    /// Drops block `block_id` from memory, if it is there.
    pub fn forget(&self, block_id: u64) {
        let mut state = self.state.lock();
        if let Some(cached) = state.cached.remove(&block_id) {
            state.used -= cached.size;
            self.pool.release(cached.tag, cached.size);
        }
    }

    /// Forgets all blocks, after a checkpoint that changed what they hold.
    pub fn clear(&self) {
        let mut state = self.state.lock();
        for (_, cached) in state.cached.drain() {
            self.pool.release(cached.tag, cached.size);
        }
        state.used = 0;
    }

    /// Whether a block is in memory.
    pub fn is_cached(&self, block_id: u64) -> bool {
        self.state.lock().cached.contains_key(&block_id)
    }

    /// `Pin`: what the block holds.
    pub fn pin(&self, block_id: u64) -> Result<Arc<Vec<u8>>> {
        self.pin_tagged(block_id, MemoryTag::BaseTable)
    }

    /// [`Self::pin`] of a block of overflow strings or ZSTD pages, which the pool counts as `OVERFLOW_STRINGS`
    /// (`WriteOverflowStringsToDisk`, `RegisterBlock`).
    pub fn pin_overflow(&self, block_id: u64) -> Result<Arc<Vec<u8>>> {
        self.pin_tagged(block_id, MemoryTag::OverflowStrings)
    }

    /// [`Self::pin`] of a block of the metadata, which the pool counts as that.
    pub fn pin_metadata(&self, block_id: u64) -> Result<Arc<Vec<u8>>> {
        self.pin_tagged(block_id, MemoryTag::Metadata)
    }

    /// `SingleFileBlockManager::Prefetch`: whether reads of this file are prefetched, by `storage_block_prefetch`:
    /// a remote file's by default (`REMOTE_ONLY`), every file's (`ALWAYS_PREFETCH`, `DEBUG_FORCE_ALWAYS`), or none.
    pub fn prefetch_enabled(&self) -> bool {
        match self.pool.block_prefetch() {
            StorageBlockPrefetch::Never => false,
            StorageBlockPrefetch::AlwaysPrefetch | StorageBlockPrefetch::DebugForceAlways => true,
            StorageBlockPrefetch::RemoteOnly => self.blocks.is_remote(),
        }
    }

    /// `Prefetch` of the blocks a scan is about to pin, where [`Self::prefetch_enabled`]: those not in memory, in
    /// runs of adjacent blocks of up to 32 MiB (`RegisterPrefetch`), each run read with one request and its blocks put
    /// in the cache (`BatchRead`). A run of one block is left to its pin, which is one request anyway, unless
    /// `DEBUG_FORCE_ALWAYS`. Best effort: a run the pool has no room for, or whose read fails, is left for the scan
    /// to pin on demand, which reports the error.
    pub fn prefetch(&self, blocks: &mut Vec<u64>) {
        self.prefetch_tagged(blocks, MemoryTag::BaseTable);
    }

    /// [`Self::prefetch`] of metadata blocks, which the pool counts as that: `SingleFileCheckpointReader::
    /// LoadFromStorage` reads them all before the catalog.
    pub fn prefetch_metadata(&self) {
        if !self.prefetch_enabled() {
            return;
        }
        let mut blocks: Vec<u64> = self.blocks.metadata_blocks().into_keys().collect();
        self.prefetch_tagged(&mut blocks, MemoryTag::Metadata);
    }

    fn prefetch_tagged(&self, blocks: &mut Vec<u64>, tag: MemoryTag) {
        if !self.prefetch_enabled() {
            return;
        }
        blocks.sort_unstable();
        blocks.dedup();
        {
            let state = self.state.lock();
            blocks.retain(|id| *id < PROVISIONAL_BLOCK && !state.cached.contains_key(id));
        }
        let size = self.blocks.block_alloc_size();
        let single = self.pool.block_prefetch() == StorageBlockPrefetch::DebugForceAlways;
        for (first, count) in prefetch_runs(blocks, size) {
            if (count > 1 || single) && self.batch_read(first, count, size, tag).is_err() {
                return;
            }
        }
    }

    /// `BatchRead`: blocks `first..first + count` read at once and cached, each with its room in the pool.
    fn batch_read(&self, first: u64, count: usize, size: usize, tag: MemoryTag) -> Result<()> {
        // room for all of them first, as C++ reserves before it reads; none, and the run is the scan's to pin
        self.pool.reserve(tag, size * count, || {
            format!(
                "failed to prefetch {count} blocks of size {}",
                bytes_to_human_readable(size as u64)
            )
        })?;
        let read = match self.blocks.read_blocks(first, count) {
            Ok(read) => read,
            Err(error) => {
                self.pool.release(tag, size * count);
                return Err(error);
            }
        };
        let clock = self.pool.tick();
        let mut state = self.state.lock();
        for (id, block) in (first..).zip(read) {
            if state.cached.contains_key(&id) {
                // a scan pinned it in the meantime
                self.pool.release(tag, size);
                continue;
            }
            state.used += size;
            state.insertions += 1;
            state.cached.insert(
                id,
                Cached {
                    block: Arc::new(block),
                    last_use: clock,
                    tag,
                    size,
                },
            );
        }
        Ok(())
    }

    fn pin_tagged(&self, block_id: u64, tag: MemoryTag) -> Result<Arc<Vec<u8>>> {
        if block_id >= PROVISIONAL_BLOCK {
            let found = self.provisional.lock().get(&block_id).cloned();
            match found {
                Some(Provisional::Open(bytes)) => return Ok(Arc::new(bytes.lock().clone())),
                Some(Provisional::Flushed(block)) => return self.pin_tagged(block, tag),
                None => {}
            }
        }
        let clock = self.pool.tick();
        if let Some(cached) = self.state.lock().cached.get_mut(&block_id) {
            cached.last_use = clock;
            // rows are never read from a block whose checksum was passed over for its metadata
            if (cached.tag == MemoryTag::Metadata) == (tag == MemoryTag::Metadata)
                || !self.blocks.ignores_metadata_checksums()
            {
                return Ok(cached.block.clone());
            }
        }
        // room first, as C++ evicts before it loads: a block the pool evicts for it is freed before this one is
        // read in, so that its memory is used again rather than the allocator's growing by a block. Outside of the
        // lock: others can use what is in memory during the read, and the pool can evict from this file
        let size = self.blocks.block_alloc_size();
        self.pool.reserve(tag, size, || {
            format!("failed to pin block of size {}", bytes_to_human_readable(size as u64))
        })?;
        let read = match tag {
            MemoryTag::Metadata => self.blocks.read_metadata_block(block_id),
            _ => self.blocks.read_block(block_id),
        };
        let block = match read {
            Ok(block) => Arc::new(block),
            Err(error) => {
                self.pool.release(tag, size);
                return Err(error);
            }
        };
        let mut state = self.state.lock();
        state.used += size;
        let previous = state.cached.insert(
            block_id,
            Cached {
                block: block.clone(),
                last_use: clock,
                tag,
                size,
            },
        );
        if let Some(previous) = previous {
            // somebody else read it in the meantime
            state.used -= previous.size;
            self.pool.release(previous.tag, previous.size);
        } else {
            state.insertions += 1;
        }
        Ok(block)
    }
}

impl super::buffer_pool::EvictableCache for BufferManager {
    /// The blocks in memory that nobody holds, with when each was last used.
    fn evictable(&self, found: &mut dyn FnMut(u64, u64)) {
        for (&id, cached) in &self.state.lock().cached {
            if Arc::strong_count(&cached.block) == 1 {
                found(cached.last_use, id);
            }
        }
    }

    /// Evicts block `id` if it is in memory and nobody holds it.
    fn evict(&self, id: u64) {
        let mut state = self.state.lock();
        if state
            .cached
            .get(&id)
            .is_some_and(|cached| Arc::strong_count(&cached.block) == 1)
        {
            let cached = state.cached.remove(&id).expect("just found");
            state.used -= cached.size;
            self.pool.release(cached.tag, cached.size);
        }
    }
}

impl Drop for BufferManager {
    fn drop(&mut self) {
        // the file is closed: what it had in memory goes back to the pool
        for (_, cached) in self.state.get_mut().cached.drain() {
            self.pool.release(cached.tag, cached.size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_what_nobody_holds_least_recently_used_first() {
        let directory = std::env::temp_dir().join(format!("pintail-buffer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let blocks = Arc::new(
            SingleFileBlockManager::create(
                &directory.join("b.db"),
                16384,
                pintaildb_common::serializer::StorageVersion::DEFAULT,
                None,
            )
            .unwrap(),
        );
        let size = blocks.block_size();
        for id in 0..4 {
            blocks.write_block(id, &vec![id as u8; size]).unwrap();
        }
        // the pool counts blocks as allocated
        let alloc = blocks.block_alloc_size();
        let pool = BufferPool::new(2 * alloc);
        let buffer = BufferManager::new(blocks, pool.clone());

        let held = buffer.pin(0).unwrap();
        buffer.pin(1).unwrap();
        buffer.pin(2).unwrap();
        // block 1 went, and held block 0 stayed
        assert_eq!(buffer.used_memory(), 2 * alloc);
        assert_eq!(pool.used_memory(), 2 * alloc);
        assert!(buffer.state.lock().cached.contains_key(&0));
        assert!(!buffer.state.lock().cached.contains_key(&1));

        // what is held does not go: with all of the pool held, a block can't be read in
        let also_held = buffer.pin(3).unwrap();
        let error = buffer.pin(1).unwrap_err().to_string();
        assert!(error.contains("failed to pin block of size"), "{error}");
        assert_eq!(pool.used_memory(), 2 * alloc);
        drop(also_held);
        let third = buffer.pin(1).unwrap();
        assert_eq!((held[0], third[0]), (0, 1));
        assert_eq!(pool.used_by(MemoryTag::BaseTable), 2 * alloc);
        // room is made before a block is read in (block 1 goes for it), and a block that can't be read gives it back
        drop(third);
        let error = buffer.pin(99).unwrap_err().to_string();
        assert!(!error.contains("failed to pin block"), "{error}");
        assert_eq!(pool.used_memory(), alloc);
        assert!(!buffer.state.lock().cached.contains_key(&1));
        drop(buffer);
        assert_eq!(pool.used_memory(), 0);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// By itself this keeps old values from being read as new ones, and saved as them.
    #[test]
    fn a_block_written_to_is_read_again() {
        let directory = std::env::temp_dir().join(format!("pintail-buffer-written-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let version = pintaildb_common::serializer::StorageVersion::DEFAULT;
        let blocks = SingleFileBlockManager::create(&directory.join("b.db"), 16384, version, None).unwrap();
        let (size, alloc) = (blocks.block_size(), blocks.block_alloc_size());
        let pool = BufferPool::new(4 * alloc);
        let buffer = BufferManager::new(Arc::new(blocks), pool.clone());
        buffer.write_block(0, &vec![1; size]).unwrap();
        let old = buffer.pin(0).unwrap();
        buffer.write_block(0, &vec![2; size]).unwrap();
        assert!(!buffer.state.lock().cached.contains_key(&0));
        assert_eq!(pool.used_memory(), 0);
        let new = buffer.pin(0).unwrap();
        assert_eq!((old[0], new[0]), (1, 2));
        assert_eq!(pool.used_memory(), alloc);
        drop(buffer);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn prefetch_runs_are_adjacent_blocks_of_up_to_32_mib() {
        let mib = 1024 * 1024;
        // gaps start new runs
        assert_eq!(prefetch_runs(&[1, 2, 3, 7, 9, 10], mib), vec![(1, 3), (7, 1), (9, 2)]);
        // 40 adjacent blocks of 1 MiB: 32 and 8
        let blocks: Vec<u64> = (0..40).collect();
        assert_eq!(prefetch_runs(&blocks, mib), vec![(0, 32), (32, 8)]);
        // 33: the lone last block joins the full run rather than being read alone
        let blocks: Vec<u64> = (0..33).collect();
        assert_eq!(prefetch_runs(&blocks, mib), vec![(0, 33)]);
        // blocks of 3 MiB: 10 make 30 MiB; an 11th that is last joins them, one that is not starts the next run
        let blocks: Vec<u64> = (0..11).collect();
        assert_eq!(prefetch_runs(&blocks, 3 * mib), vec![(0, 11)]);
        let blocks: Vec<u64> = (0..12).collect();
        assert_eq!(prefetch_runs(&blocks, 3 * mib), vec![(0, 10), (10, 2)]);
        assert_eq!(prefetch_runs(&[], mib), vec![]);
    }
}
