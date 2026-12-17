// Ported from cpp-baseline/src/storage/external_file_cache/external_file_cache.cpp, `CachingFileHandle::Read`,
// `GetFileHandle`, `CountCachedBlocks` and `IsCached` of cpp-baseline/src/storage/external_file_cache/caching_file_system.cpp
// and `LocalFileSystem::Stats` (`VersionTagFromMetadata`) of cpp-baseline/src/common/local_file_system.cpp
// @ rust-port-baseline
//
//! The external file cache of a database instance: the bytes of the files it reads (Parquet), kept in blocks by
//! where they are in the file, so that a later read of them is served from memory. Remote files are always cached,
//! local ones only with `cache_local_files`. The blocks take `EXTERNAL_FILE_CACHE` memory from the instance's pool,
//! which evicts them when it needs room; what the cache knows of its blocks counts as `OBJECT_CACHE`.

use super::buffer_pool::{BufferPool, EvictableCache};
use bytes::Bytes;
use parking_lot::Mutex;
use pintaildb_common::Result;
use pintaildb_common::memory_tag::MemoryTag;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

/// `CacheValidationMode`: whether a cached file is checked against the file before it is read from the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validation {
    All,
    Remote,
    None,
}

impl Validation {
    /// The mode of `validate_external_file_cache`'s value.
    pub fn from_name(name: &str) -> Self {
        match name.to_ascii_uppercase().as_str() {
            "VALIDATE_REMOTE" => Self::Remote,
            "NO_VALIDATION" => Self::None,
            _ => Self::All,
        }
    }
}

/// `ExternalFileCacheRequestSizing`: how the reads of a cached file are sized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestSizing {
    /// as the reader asks: exact for the Parquet reader (`RequestSizing::BY_READER`)
    Auto,
    /// the aligned blocks of the cache block size around each read
    Grid,
    /// exactly the bytes asked for
    Exact,
}

impl RequestSizing {
    pub fn from_name(name: &str) -> Self {
        match name.to_ascii_uppercase().as_str() {
            "GRID" => Self::Grid,
            "EXACT" => Self::Exact,
            _ => Self::Auto,
        }
    }
}

/// The settings of the cache, as the statement that runs now sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheConfig {
    /// `enable_external_file_cache`
    pub enabled: bool,
    /// `cache_local_files`
    pub cache_local_files: bool,
    /// `validate_external_file_cache`
    pub validation: Validation,
    /// `external_file_cache_local_max_block_size`
    pub local_max_block_size: u64,
    /// `external_file_cache_remote_max_block_size`
    pub remote_max_block_size: u64,
    /// `external_file_cache_remote_min_block_size`
    pub remote_min_block_size: u64,
    /// `external_file_cache_request_sizing`
    pub request_sizing: RequestSizing,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cache_local_files: false,
            validation: Validation::All,
            local_max_block_size: 16384,
            remote_max_block_size: 2 << 20,
            remote_min_block_size: 4096,
            request_sizing: RequestSizing::Auto,
        }
    }
}

/// `FileSystem::IsRemoteFile`: a path of a file system other than the local one.
pub fn is_remote(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        "http://", "https://", "s3://", "s3a://", "s3n://", "gcs://", "gs://", "r2://", "hf://", "az://", "abfss://",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// What a cached file is checked against (`CacheValidationInfo`): its size, its version tag (of a local file its
/// device, inode and modification time to the microsecond, `VersionTagFromMetadata`; of a remote one what its file
/// system says, the ETag), its modification time, and until when its file system said it may be reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    pub size: u64,
    tag: String,
    /// microseconds since 1970
    last_modified: Option<i64>,
    /// `cache_valid_until`, in microseconds since 1970: the freshness a server granted (`Cache-Control`, `Expires`);
    /// `i64::MIN` where it may not be reused at all
    valid_until: Option<i64>,
}

impl FileVersion {
    /// The version an open handle of a file gives (`GetValidationInfo`, `Stats` of the handle).
    pub fn of(size: u64, tag: String, last_modified: Option<i64>) -> Self {
        Self {
            size,
            tag,
            last_modified,
            valid_until: None,
        }
    }

    /// The version with the deadline its file system gave (`GetCacheValidUntil`).
    pub fn with_valid_until(self, valid_until: Option<i64>) -> Self {
        Self { valid_until, ..self }
    }

    /// `IsCacheReuseProhibited`: the file system said what was read may not be reused.
    fn prohibited(&self) -> bool {
        self.valid_until == Some(i64::MIN)
    }

    /// `IsExpired`: the freshness the file system granted is over.
    fn expired(&self) -> bool {
        self.valid_until
            .is_some_and(|until| pintaildb_common::file_system::metadata_cache::now_micros() >= until)
    }

    /// `HasValidationMetadata`: a version tag, or a modification time that can be compared.
    fn has_validators(&self) -> bool {
        !self.tag.is_empty() || self.last_modified.is_some_and(|time| time != 0)
    }

    /// `TightenCacheDeadline`: the earlier of the two deadlines.
    fn tighten(&mut self, current: Option<i64>) {
        if let Some(current) = current
            && self.valid_until.is_none_or(|until| current < until)
        {
            self.valid_until = Some(current);
        }
    }

    /// `ExternalFileCache::IsValid` with validation on: whether blocks read from a file of version `self` are still
    /// those of a file of version `current`, by their validators. A version tag on either side decides; else the
    /// modification times, which must be equal and more than ten seconds ago, as some file systems keep them to the
    /// second.
    fn still(&self, current: &FileVersion) -> bool {
        if !self.tag.is_empty() || !current.tag.is_empty() {
            return self.tag == current.tag;
        }
        let usable = |time: Option<i64>| time.is_some_and(|time| time != 0);
        if !usable(self.last_modified) && !usable(current.last_modified) {
            return false;
        }
        if self.last_modified != current.last_modified {
            return false;
        }
        const LAST_MODIFIED_THRESHOLD: i64 = 10 * 1_000_000;
        let Some(modified) = current.last_modified else {
            return false;
        };
        let now = pintaildb_common::file_system::metadata_cache::now_micros();
        now >= modified && now - modified > LAST_MODIFIED_THRESHOLD
    }
}

/// `ExternalFileCache::IsValid`: whether blocks read from a file of version `cached` may be read for a file of version
/// `current`. Never where either said its bytes may not be reused; always where the cache does not `validate`; by
/// the validators where either has one ([`FileVersion::still`]); else while the file has the same size and the
/// freshness its file system granted when the blocks were read lasts.
fn is_valid(validate: bool, cached: &FileVersion, current: &FileVersion) -> bool {
    if cached.prohibited() || current.prohibited() {
        return false;
    }
    if !validate {
        return true;
    }
    if cached.has_validators() || current.has_validators() {
        return cached.still(current);
    }
    cached.size == current.size
        && cached
            .valid_until
            .is_some_and(|until| pintaildb_common::file_system::metadata_cache::now_micros() < until)
}

/// The version of the file at `path` now, if it can be read.
pub fn file_version(path: &str) -> Option<FileVersion> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let tag = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.mtime().saturating_mul(1_000_000) + metadata.mtime_nsec() / 1000,
        )
    };
    #[cfg(not(unix))]
    let tag = {
        let micros = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_micros() as i64);
        (0, 0, micros)
    };
    Some(FileVersion {
        size: metadata.len(),
        tag: format!("{}:{}:{}", tag.0, tag.1, tag.2),
        last_modified: Some(tag.2),
        valid_until: None,
    })
}

/// What the cache counts of `OBJECT_CACHE` for a block it knows of (`UpdateBlockReservation`'s
/// `BLOCK_METADATA_SIZE`) and for a file (`GetEstimatedCacheMemory`).
const BLOCK_METADATA_SIZE: usize = 256;
const FILE_METADATA_SIZE: usize = 256;

#[derive(Debug)]
struct Block {
    size: u64,
    data: Bytes,
    id: u64,
    last_use: u64,
}

#[derive(Debug, Default)]
struct FileState {
    /// by where they start in the file; they don't overlap
    blocks: BTreeMap<u64, Block>,
    /// what the blocks were read from
    version: Option<FileVersion>,
    /// what is counted of `OBJECT_CACHE` for the file
    object_bytes: usize,
    /// what is counted of `EXTERNAL_FILE_CACHE` for the blocks
    data_bytes: usize,
}

/// `ExternalFileCache::CachedFile`: what the cache holds of one file.
#[derive(Debug)]
pub struct CachedFile {
    path: String,
    pool: Weak<BufferPool>,
    state: Mutex<FileState>,
}

impl CachedFile {
    fn new(path: &str, pool: Weak<BufferPool>) -> Self {
        let file = Self {
            path: path.to_string(),
            pool,
            state: Mutex::default(),
        };
        file.update_reservation(&mut file.state.lock());
        file
    }

    /// `UpdateBlockReservation`: what the cache knows of the file and its blocks, counted as `OBJECT_CACHE`.
    fn update_reservation(&self, state: &mut FileState) {
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        let bytes = self.path.len() * 2 + FILE_METADATA_SIZE + state.blocks.len() * BLOCK_METADATA_SIZE;
        if bytes > state.object_bytes {
            pool.account(MemoryTag::ObjectCache, bytes - state.object_bytes);
        } else {
            pool.release(MemoryTag::ObjectCache, state.object_bytes - bytes);
        }
        state.object_bytes = bytes;
    }

    /// `DropBlocks`
    fn drop_blocks(&self, state: &mut FileState) {
        state.blocks.clear();
        if let Some(pool) = self.pool.upgrade() {
            pool.release(MemoryTag::ExternalFileCache, state.data_bytes);
        }
        state.data_bytes = 0;
        self.update_reservation(state);
    }

    fn remove_block(&self, state: &mut FileState, start: u64) {
        if let Some(block) = state.blocks.remove(&start) {
            if let Some(pool) = self.pool.upgrade() {
                pool.release(MemoryTag::ExternalFileCache, block.size as usize);
            }
            state.data_bytes -= block.size as usize;
        }
    }

    /// The size of the file the cache reads.
    pub fn size(&self) -> u64 {
        self.state.lock().version.as_ref().map_or(0, |version| version.size)
    }

    /// The modification time of the file the cache reads, in microseconds since 1970 (`GetLastModifiedTime`).
    pub fn last_modified(&self) -> Option<i64> {
        self.state
            .lock()
            .version
            .as_ref()
            .and_then(|version| version.last_modified)
    }
}

impl Drop for CachedFile {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        if let Some(pool) = self.pool.upgrade() {
            pool.release(MemoryTag::ExternalFileCache, state.data_bytes);
            pool.release(MemoryTag::ObjectCache, state.object_bytes);
        }
    }
}

/// A row of `pintaildb_external_file_cache()` (`CachedFileInformation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedBlockInformation {
    pub path: String,
    pub nr_bytes: u64,
    pub location: u64,
    pub loaded: bool,
    pub spilled: bool,
}

/// `ExternalFileCache` of an instance.
#[derive(Debug)]
pub struct ExternalFileCache {
    pool: Weak<BufferPool>,
    config: Mutex<CacheConfig>,
    files: Mutex<HashMap<String, Arc<CachedFile>>>,
    next_id: AtomicU64,
    clock: AtomicU64,
}

impl ExternalFileCache {
    pub(super) fn new(pool: Weak<BufferPool>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            config: Mutex::new(CacheConfig::default()),
            files: Mutex::default(),
            next_id: AtomicU64::new(0),
            clock: AtomicU64::new(0),
        })
    }

    /// Takes the settings of the statement that runs now. Turning the cache off drops what it holds
    /// (`SetEnabled`).
    pub fn configure(&self, config: CacheConfig) {
        let mut current = self.config.lock();
        if *current == config {
            return;
        }
        let disabled = current.enabled && !config.enabled;
        *current = config;
        drop(current);
        if disabled {
            let files = std::mem::take(&mut *self.files.lock());
            drop(files);
        }
    }

    pub fn config(&self) -> CacheConfig {
        self.config.lock().clone()
    }

    pub fn is_enabled(&self) -> bool {
        self.config.lock().enabled
    }

    /// `ShouldCacheFile`: local files only with `cache_local_files`, the OS caching them otherwise.
    pub fn should_cache(&self, path: &str) -> bool {
        let config = self.config.lock();
        config.enabled && (is_remote(path) || config.cache_local_files)
    }

    /// `GetCacheMaxBlockSize`
    pub fn max_block_size(&self, path: &str) -> u64 {
        let config = self.config.lock();
        if is_remote(path) {
            config.remote_max_block_size
        } else {
            config.local_max_block_size
        }
        .max(1)
    }

    /// `GetCacheMinBlockSize`
    fn min_block_size(&self, path: &str) -> u64 {
        if is_remote(path) {
            self.config.lock().remote_min_block_size.max(1)
        } else {
            1
        }
    }

    /// `CachingFileHandle::Validate`: whether the cached file is checked against the file.
    fn validates(&self, path: &str) -> bool {
        match self.config.lock().validation {
            Validation::All => true,
            Validation::Remote => is_remote(path),
            Validation::None => false,
        }
    }

    /// The `CachingFileHandle` constructor's case where the file is not opened: the cache keeps `path`, does not
    /// validate it and holds blocks of it, so the cached file is read as it was cached, with its size, and the file
    /// is opened only when a read misses the cache. `None` where the file has to be opened ([`Self::open`]).
    pub fn open_cached(&self, path: &str) -> Option<(Arc<CachedFile>, u64)> {
        if !self.should_cache(path) || self.validates(path) {
            return None;
        }
        let file = Arc::clone(self.files.lock().get(path)?);
        let size = {
            let state = file.state.lock();
            let version = state.version.as_ref()?;
            // a file whose freshness is over is opened, which reads it again (`refresh_expired_cache`)
            if state.blocks.is_empty() || version.expired() {
                return None;
            }
            version.size
        };
        Some((file, size))
    }

    /// `CachingFileHandle` of `path`, whose version is `current` now (`GetFileHandle`): the cached file, and the size
    /// of the file to read; `None` where the file is not cached. Where the cache validates the file, its first open,
    /// or the open of a file whose freshness is over, the cached version is checked ([`is_valid`]): the blocks are
    /// dropped where it fails, and the cached version becomes `current`, which keeps the deadline it had where only
    /// that deadline kept the blocks valid.
    pub fn open(&self, path: &str, current: Option<FileVersion>) -> Option<(Arc<CachedFile>, u64)> {
        if !self.should_cache(path) {
            return None;
        }
        let validate = self.validates(path);
        let file = Arc::clone(
            self.files
                .lock()
                .entry(path.to_string())
                .or_insert_with(|| Arc::new(CachedFile::new(path, self.pool.clone()))),
        );
        let size = {
            let mut state = file.state.lock();
            match &current {
                None => {
                    if state.version.is_some() {
                        file.drop_blocks(&mut state);
                        state.version = None;
                    }
                }
                Some(current) => {
                    // a cache without blocks has nothing to keep, so it takes the version as at a first open
                    let first = state.version.is_none() || state.blocks.is_empty();
                    let expired = !validate && state.version.as_ref().is_some_and(FileVersion::expired);
                    if first || validate || expired {
                        let valid = !expired
                            && state
                                .version
                                .as_ref()
                                .is_some_and(|cached| is_valid(validate, cached, current));
                        if !valid {
                            // future reads fetch the file again
                            file.drop_blocks(&mut state);
                        }
                        // a check by validators renews the freshness; without them, the deadline stays
                        let preserved = state.version.as_ref().and_then(|cached| cached.valid_until);
                        let mut next = current.clone();
                        if valid && !current.has_validators() {
                            next.valid_until = preserved;
                        }
                        state.version = Some(next);
                    }
                }
            }
            state.version.as_ref().map(|version| version.size)
        };
        let size = size.or(current.map(|version| version.size))?;
        Some((file, size))
    }

    /// `CanUseCache`: whether reads of `file` may go through the cache. Where the cache does not validate it, while the
    /// freshness its file system granted lasts; where it does, while that lasts, or with no deadline, where the file
    /// has validators to check it by.
    fn can_use(&self, file: &CachedFile) -> bool {
        let validate = self.validates(&file.path);
        let state = file.state.lock();
        let Some(version) = &state.version else {
            return true;
        };
        if validate && version.valid_until.is_none() {
            return version.has_validators();
        }
        !version.expired()
    }

    /// `ReconcileCacheAfterRead`: after a read of `file` by a handle that now knows the file as `current` (whose
    /// deadline the read's answer may have made earlier), the blocks are kept with the earlier deadline where they are
    /// still valid ([`is_valid`]), and dropped where not, the cached version then being `current`.
    pub fn reconcile(&self, file: &CachedFile, current: &FileVersion) {
        let validate = self.validates(&file.path);
        let mut state = file.state.lock();
        let Some(cached) = state.version.as_mut() else {
            return;
        };
        if is_valid(validate, cached, current) {
            cached.tighten(current.valid_until);
            return;
        }
        state.version = Some(current.clone());
        file.drop_blocks(&mut state);
    }

    /// `CachingFileHandle::Read`: the bytes `[location, location + nr_bytes)` of `file`, from the cache where it
    /// holds them and read with `io(pos, len)` where it doesn't, the reads then kept in blocks of at most the
    /// cache block size. `absorb` are ranges whose smaller cached blocks are read again with the gaps around them.
    pub fn read(
        &self,
        file: &CachedFile,
        location: u64,
        nr_bytes: u64,
        absorb: &[(u64, u64)],
        io: &mut dyn FnMut(u64, u64) -> Result<Bytes>,
    ) -> Result<Bytes> {
        let file_size = file.size();
        if nr_bytes == 0 || location >= file_size {
            return Ok(Bytes::new());
        }
        if !self.can_use(file) {
            // `ReadUncached`: read from the file, and kept nowhere
            return io(location, nr_bytes.min(file_size - location));
        }
        let max_block_size = self.max_block_size(&file.path);
        let min_block_size = self.min_block_size(&file.path).min(max_block_size);
        let request_sizing = self.config.lock().request_sizing;
        let (mut fetch_location, mut fetch_end) = (location, location + nr_bytes);
        if file_size <= max_block_size {
            // a file that fits in one block is read whole, so later reads of it hit the cache
            (fetch_location, fetch_end) = (0, file_size);
        } else if request_sizing == RequestSizing::Grid {
            fetch_location -= fetch_location % max_block_size;
            fetch_end = fetch_end.div_ceil(max_block_size) * max_block_size;
        } else {
            fetch_location -= fetch_location % min_block_size;
            fetch_end = fetch_end.div_ceil(min_block_size) * min_block_size;
        }
        fetch_end = fetch_end.min(file_size);
        let mut pieces = {
            let mut state = file.state.lock();
            let pieces = self.acquire(file, &mut state, fetch_location, fetch_end, max_block_size, absorb);
            file.update_reservation(&mut state);
            pieces
        };
        // `FetchBlockTask`: the missing blocks are read, each with a read of its own
        for (start, size, data) in &mut pieces {
            if data.is_none() {
                let bytes = io(*start, *size)?;
                self.keep(file, *start, bytes.clone());
                *data = Some(bytes);
            }
        }
        let end = (location + nr_bytes).min(file_size);
        let mut parts: Vec<Bytes> = Vec::new();
        for (start, size, data) in pieces {
            let data = data.expect("every piece read");
            if start + size <= location || start >= end {
                continue;
            }
            let from = location.saturating_sub(start) as usize;
            let to = ((end - start) as usize).min(data.len());
            if from < to {
                parts.push(data.slice(from..to));
            }
        }
        Ok(match parts.len() {
            0 => Bytes::new(),
            1 => parts.pop().expect("one part"),
            _ => {
                let mut joined = Vec::with_capacity((end - location) as usize);
                for part in &parts {
                    joined.extend_from_slice(part);
                }
                Bytes::from(joined)
            }
        })
    }

    /// `AcquireBlocks`: the blocks of `[location, end)`, those the cache holds with their data and the missing ones
    /// without. The smaller blocks between two gaps are dropped to be read again with them, where that saves a read.
    fn acquire(
        &self,
        file: &CachedFile,
        state: &mut FileState,
        location: u64,
        end: u64,
        max_block_size: u64,
        absorb: &[(u64, u64)],
    ) -> Vec<(u64, u64, Option<Bytes>)> {
        let gap_blocks = |bytes: u64| bytes.div_ceil(max_block_size);
        let absorbable = |start: u64, size: u64| {
            size < max_block_size / 8
                || (size < max_block_size
                    && absorb
                        .iter()
                        .any(|&(begin, finish)| begin <= start && start + size <= finish))
        };
        let next_start = |state: &FileState, after: u64| {
            state
                .blocks
                .range((Bound::Excluded(after), Bound::Unbounded))
                .next()
                .map(|(start, _)| *start)
        };
        let mut result = Vec::new();
        let mut pos = location;
        while pos < end {
            let covering = state
                .blocks
                .range(..=pos)
                .next_back()
                .filter(|(start, block)| *start + block.size > pos)
                .map(|(start, _)| *start);
            if let Some(start) = covering {
                let tick = self.clock.fetch_add(1, Ordering::Relaxed);
                let block = state.blocks.get_mut(&start).expect("just found");
                block.last_use = tick;
                result.push((start, block.size, Some(block.data.clone())));
                pos = start + block.size;
                continue;
            }
            // the missing bytes up to the next cached block
            let mut gap_end = next_start(state, pos).map_or(end, |start| start.min(end));
            while gap_end < end {
                let Some(block) = state.blocks.get(&gap_end) else {
                    break;
                };
                if !absorbable(gap_end, block.size) {
                    break;
                }
                let block_end = gap_end + block.size;
                let next_gap_end = next_start(state, gap_end).map_or(end, |start| start.min(end));
                if block_end >= next_gap_end {
                    break;
                }
                let (gap_before, gap_after) = (gap_end - pos, next_gap_end - block_end);
                if gap_blocks(gap_before + block.size + gap_after) >= gap_blocks(gap_before) + gap_blocks(gap_after) {
                    break;
                }
                file.remove_block(state, gap_end);
                gap_end = next_gap_end;
            }
            while pos < gap_end {
                let size = (gap_end - pos).min(max_block_size);
                result.push((pos, size, None));
                pos += size;
            }
        }
        result
    }

    /// Keeps a block read from the file, if the pool has room for it and no other read kept it meanwhile.
    fn keep(&self, file: &CachedFile, start: u64, data: Bytes) {
        let size = data.len() as u64;
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        // the pool may evict other blocks of the cache for the room, so no lock is held here
        if size == 0 || !pool.try_reserve(MemoryTag::ExternalFileCache, size as usize) {
            return;
        }
        let mut state = file.state.lock();
        let overlaps = state
            .blocks
            .range(..start + size)
            .next_back()
            .is_some_and(|(other, block)| *other + block.size > start);
        if overlaps {
            pool.release(MemoryTag::ExternalFileCache, size as usize);
            return;
        }
        let block = Block {
            size,
            data,
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            last_use: self.clock.fetch_add(1, Ordering::Relaxed),
        };
        state.blocks.insert(start, block);
        state.data_bytes += size as usize;
        file.update_reservation(&mut state);
    }

    /// `CountSmallAvailableBlocks`: the cached blocks smaller than a full block that hold bytes of
    /// `[location, location + nr_bytes)`.
    pub fn count_small_blocks(&self, file: &CachedFile, location: u64, nr_bytes: u64) -> usize {
        let max_block_size = self.max_block_size(&file.path);
        let end = location + nr_bytes;
        let state = file.state.lock();
        let first = state
            .blocks
            .range(..=location)
            .next_back()
            .map_or(location, |(start, _)| *start);
        state
            .blocks
            .range(first..end)
            .filter(|(start, block)| *start + block.size > location && block.size < max_block_size)
            .count()
    }

    /// `IsRangeAvailable`: whether the cache holds all of `[location, location + nr_bytes)`.
    pub fn is_cached(&self, file: &CachedFile, location: u64, nr_bytes: u64) -> bool {
        if !self.can_use(file) {
            return false;
        }
        let end = location + nr_bytes;
        let state = file.state.lock();
        let mut pos = location;
        let first = state
            .blocks
            .range(..=location)
            .next_back()
            .map_or(location, |(start, _)| *start);
        for (start, block) in state.blocks.range(first..end) {
            if start + block.size <= pos {
                continue;
            }
            if *start > pos {
                return false;
            }
            pos = start + block.size;
            if pos >= end {
                break;
            }
        }
        pos >= end
    }

    /// `GetCachedFileInformation`: a row per block the cache holds.
    pub fn information(&self) -> Vec<CachedBlockInformation> {
        let files: Vec<Arc<CachedFile>> = self.files.lock().values().cloned().collect();
        let mut result = Vec::new();
        for file in files {
            let state = file.state.lock();
            for (start, block) in &state.blocks {
                result.push(CachedBlockInformation {
                    path: file.path.clone(),
                    nr_bytes: block.size,
                    location: *start,
                    loaded: true,
                    spilled: false,
                });
            }
        }
        result.sort_by(|a, b| a.path.cmp(&b.path).then(a.location.cmp(&b.location)));
        result
    }
}

impl EvictableCache for ExternalFileCache {
    fn evictable(&self, found: &mut dyn FnMut(u64, u64)) {
        let files: Vec<Arc<CachedFile>> = self.files.lock().values().cloned().collect();
        for file in files {
            for block in file.state.lock().blocks.values() {
                found(block.last_use, block.id);
            }
        }
    }

    fn evict(&self, id: u64) {
        let files: Vec<Arc<CachedFile>> = self.files.lock().values().cloned().collect();
        for file in files {
            let mut state = file.state.lock();
            let start = state
                .blocks
                .iter()
                .find(|(_, block)| block.id == id)
                .map(|(start, _)| *start);
            if let Some(start) = start {
                file.remove_block(&mut state, start);
                file.update_reservation(&mut state);
                return;
            }
        }
    }
}

thread_local! {
    /// The cache of the instance the statement this thread runs is of.
    static CURRENT: RefCell<Option<Arc<ExternalFileCache>>> = const { RefCell::new(None) };
}

/// Runs `f` with `cache` as the cache of the files it reads.
pub fn with_cache<R>(cache: Arc<ExternalFileCache>, f: impl FnOnce() -> R) -> R {
    let previous = CURRENT.with(|current| current.replace(Some(cache)));
    struct Restore(Option<Arc<ExternalFileCache>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT.with(|current| *current.borrow_mut() = previous);
        }
    }
    let _restore = Restore(previous);
    f()
}

/// The cache [`with_cache`] set for this thread, if any.
pub fn current() -> Option<Arc<ExternalFileCache>> {
    CURRENT.with(|current| current.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(block: u64) -> (Arc<BufferPool>, Arc<ExternalFileCache>, Arc<CachedFile>) {
        let pool = BufferPool::new(1 << 30);
        let cache = pool.external_file_cache();
        cache.configure(CacheConfig {
            cache_local_files: true,
            local_max_block_size: block,
            ..CacheConfig::default()
        });
        let version = FileVersion::of(1000, "1".into(), None);
        let (file, size) = cache.open("/tmp/x.parquet", Some(version)).expect("cached");
        assert_eq!(size, 1000);
        (pool, cache, file)
    }

    fn content(pos: u64, len: u64) -> Bytes {
        Bytes::from((pos..pos + len).map(|b| b as u8).collect::<Vec<u8>>())
    }

    #[test]
    fn reads_are_kept_in_blocks() {
        let (pool, cache, file) = cache(100);
        let mut reads = Vec::new();
        let mut io = |pos: u64, len: u64| {
            reads.push((pos, len));
            Ok(content(pos, len))
        };
        assert_eq!(cache.read(&file, 150, 120, &[], &mut io).unwrap(), content(150, 120));
        assert_eq!(reads, vec![(150, 100), (250, 20)]);
        reads.clear();
        let mut io = |pos: u64, len: u64| {
            reads.push((pos, len));
            Ok(content(pos, len))
        };
        // the cached part is served, only the gap is read
        assert_eq!(cache.read(&file, 100, 200, &[], &mut io).unwrap(), content(100, 200));
        assert_eq!(reads, vec![(100, 50), (270, 30)]);
        assert!(cache.is_cached(&file, 100, 200));
        assert!(!cache.is_cached(&file, 90, 20));
        assert_eq!(pool.used_by(MemoryTag::ExternalFileCache), 200);
        assert!(pool.used_by(MemoryTag::ObjectCache) >= 4 * BLOCK_METADATA_SIZE);
        cache.configure(CacheConfig {
            enabled: false,
            ..cache.config()
        });
        drop(file);
        assert_eq!(pool.used_by(MemoryTag::ExternalFileCache), 0);
        assert_eq!(pool.used_by(MemoryTag::ObjectCache), 0);
        assert!(cache.information().is_empty());
    }

    #[test]
    fn small_blocks_are_absorbed() {
        let (_pool, cache, file) = cache(100);
        let mut io = |pos: u64, len: u64| Ok(content(pos, len));
        cache.read(&file, 140, 5, &[], &mut io).unwrap();
        assert_eq!(cache.count_small_blocks(&file, 0, 1000), 1);
        let mut reads = Vec::new();
        let mut io = |pos: u64, len: u64| {
            reads.push((pos, len));
            Ok(content(pos, len))
        };
        // a 5-byte block between two gaps costs a read of its own: it is read again with them
        assert_eq!(cache.read(&file, 100, 100, &[], &mut io).unwrap(), content(100, 100));
        assert_eq!(reads, vec![(100, 100)]);
    }

    #[test]
    fn a_changed_file_is_read_again() {
        let (_pool, cache, file) = cache(100);
        let mut io = |pos: u64, len: u64| Ok(content(pos, len));
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        drop(file);
        let changed = FileVersion::of(500, "2".into(), None);
        let (file, size) = cache.open("/tmp/x.parquet", Some(changed.clone())).unwrap();
        assert_eq!(size, 500);
        assert!(!cache.is_cached(&file, 0, 10));
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        drop(file);
        // without validation the file is read from the cache as it was
        cache.configure(CacheConfig {
            validation: Validation::None,
            ..cache.config()
        });
        let newer = FileVersion::of(20, "3".into(), None);
        let (file, size) = cache.open("/tmp/x.parquet", Some(newer)).unwrap();
        assert_eq!(size, 500);
        assert!(cache.is_cached(&file, 0, 10));
    }

    #[test]
    fn a_file_without_a_tag_is_unchanged_only_if_modified_long_ago() {
        let now = pintaildb_common::file_system::metadata_cache::now_micros();
        let at = |size, modified| FileVersion::of(size, String::new(), modified);
        let old = now - 3_600_000_000;
        assert!(at(10, Some(old)).still(&at(10, Some(old))));
        // another time, a time within ten seconds of now, or none
        assert!(!at(10, Some(old)).still(&at(10, Some(old + 1))));
        assert!(!at(10, Some(now - 1_000_000)).still(&at(10, Some(now - 1_000_000))));
        assert!(!at(10, None).still(&at(10, None)));
        assert!(!at(10, Some(0)).still(&at(10, Some(0))));
        // a tag decides, whatever the times say
        assert!(FileVersion::of(10, "\"a\"".into(), None).still(&FileVersion::of(10, "\"a\"".into(), Some(now))));
        assert!(!FileVersion::of(10, "\"a\"".into(), Some(old)).still(&FileVersion::of(10, "\"b\"".into(), Some(old))));
    }

    /// A cache of remote files (`https://`), validated as `validation` says.
    fn remote_cache(validation: Validation) -> (Arc<BufferPool>, Arc<ExternalFileCache>) {
        let pool = BufferPool::new(1 << 30);
        let cache = pool.external_file_cache();
        cache.configure(CacheConfig {
            validation,
            ..CacheConfig::default()
        });
        (pool, cache)
    }

    const URL: &str = "https://example.com/x.csv";

    #[test]
    fn the_freshness_a_server_granted_decides_for_a_file_without_validators() {
        let now = pintaildb_common::file_system::metadata_cache::now_micros();
        let hour = 3_600_000_000;
        let bare = |size, until| FileVersion::of(size, String::new(), None).with_valid_until(until);
        // `IsValid`: same size, and the deadline of the cached version not over
        assert!(is_valid(true, &bare(10, Some(now + hour)), &bare(10, None)));
        assert!(!is_valid(true, &bare(10, Some(now - 1)), &bare(10, None)));
        assert!(!is_valid(true, &bare(10, Some(now + hour)), &bare(11, None)));
        assert!(!is_valid(true, &bare(10, None), &bare(10, None)));
        // validators decide over a deadline
        let tagged = FileVersion::of(10, "\"a\"".into(), None).with_valid_until(Some(now + hour));
        assert!(!is_valid(true, &tagged, &FileVersion::of(10, "\"b\"".into(), None)));
        // an answer that may not be reused is never valid, validated or not
        assert!(!is_valid(false, &bare(10, Some(i64::MIN)), &bare(10, None)));
        assert!(!is_valid(false, &bare(10, None), &bare(10, Some(i64::MIN))));
        assert!(is_valid(false, &bare(10, None), &bare(99, None)));

        let (_pool, cache) = remote_cache(Validation::All);
        let reads = std::cell::Cell::new(0);
        let mut io = |pos: u64, len: u64| {
            reads.set(reads.get() + 1);
            Ok(content(pos, len))
        };
        // fresh for an hour: read once, then from the cache, and a later open keeps the blocks and the deadline
        let (file, _) = cache.open(URL, Some(bare(100, Some(now + hour)))).unwrap();
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        let (file, _) = cache.open(URL, Some(bare(100, Some(now + 2 * hour)))).unwrap();
        assert!(cache.is_cached(&file, 0, 10));
        assert_eq!(
            file.state.lock().version.as_ref().unwrap().valid_until,
            Some(now + hour)
        );
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        assert_eq!(reads.get(), 1);
        // an open that got no deadline keeps the cached one, which still holds
        let (file, _) = cache.open(URL, Some(bare(100, None))).unwrap();
        assert!(cache.is_cached(&file, 0, 10));
        // a file never cached, without a deadline or a validator: `CanUseCache` fails, every read goes to the file,
        // and nothing is kept
        let (file, _) = cache.open("https://example.com/y.csv", Some(bare(100, None))).unwrap();
        assert!(!cache.is_cached(&file, 0, 10));
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        assert_eq!(reads.get(), 3);
        assert!(cache.information().iter().all(|block| block.path == URL));
    }

    #[test]
    fn a_read_whose_answer_may_not_be_reused_drops_the_blocks() {
        let now = pintaildb_common::file_system::metadata_cache::now_micros();
        let tagged = |until| FileVersion::of(100, "\"a\"".into(), None).with_valid_until(until);
        let (_pool, cache) = remote_cache(Validation::All);
        let mut io = |pos: u64, len: u64| Ok(content(pos, len));
        let (file, _) = cache.open(URL, Some(tagged(None))).unwrap();
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        // `ReconcileCacheAfterRead`: a later deadline is not taken, an earlier one is
        cache.reconcile(&file, &tagged(Some(now + 1_000_000_000)));
        assert!(cache.is_cached(&file, 0, 10));
        assert_eq!(
            file.state.lock().version.as_ref().unwrap().valid_until,
            Some(now + 1_000_000_000)
        );
        cache.reconcile(&file, &tagged(Some(now + 2_000_000_000)));
        assert_eq!(
            file.state.lock().version.as_ref().unwrap().valid_until,
            Some(now + 1_000_000_000)
        );
        // the read's answer said `no-store`: the blocks go, and reads no longer use the cache
        cache.reconcile(&file, &tagged(Some(i64::MIN)));
        assert!(!cache.is_cached(&file, 0, 10));
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        assert!(cache.information().is_empty());
    }

    #[test]
    fn an_unvalidated_file_whose_freshness_is_over_is_opened_and_read_again() {
        let now = pintaildb_common::file_system::metadata_cache::now_micros();
        let (_pool, cache) = remote_cache(Validation::None);
        let mut io = |pos: u64, len: u64| Ok(content(pos, len));
        let version = |size, until| FileVersion::of(size, "\"a\"".into(), None).with_valid_until(until);
        let (file, _) = cache.open(URL, Some(version(100, Some(now + 3_600_000_000)))).unwrap();
        cache.read(&file, 0, 10, &[], &mut io).unwrap();
        assert!(cache.open_cached(URL).is_some());
        // the deadline passed: the file is opened again (`refresh_expired_cache`), its blocks dropped
        file.state.lock().version.as_mut().unwrap().valid_until = Some(now - 1);
        assert!(cache.open_cached(URL).is_none());
        let (file, size) = cache.open(URL, Some(version(50, None))).unwrap();
        assert_eq!(size, 50);
        assert!(!cache.is_cached(&file, 0, 10));
    }
}
