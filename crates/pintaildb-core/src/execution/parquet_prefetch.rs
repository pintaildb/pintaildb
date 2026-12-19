// Ported from cpp-baseline/extension/parquet/include/thrift_tools.hpp (`ReadHead`, `ReadHeadComparator`,
// `ReadAheadBuffer`, `ThriftFileTransport`), cpp-baseline/extension/parquet/parquet_prefetch_cost_model.cpp,
// cpp-baseline/src/storage/external_file_cache/caching_file_system.cpp (`ReadThroughputEstimator`) and the prefetch
// parts of cpp-baseline/extension/parquet/parquet_reader.cpp @ rust-port-baseline
//
//! Prefetching the byte ranges of a row group. The ranges the scan will read are registered first, ranges
//! closer than the accepted gap merging into one read head; the heads are then read whole, each with one read,
//! and the `parquet` crate's page reader is served from them ([`PrefetchFile`]). A head registered but not
//! fetched is read when the page reader first reaches it, so the payload of a row group whose filter columns
//! match nothing is never read.

use super::page_index::ExpectedPage;
use crate::execution::file_system::FileReader as File;
use crate::storage::external_file_cache::{CachedFile, ExternalFileCache};
use bytes::Bytes;
use parking_lot::Mutex;
use parquet::file::reader::{ChunkReader, Length};
use pintaildb_common::{Error, ErrorKind, Result};
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;

/// `ReadHeadComparator::DEFAULT_ACCEPTED_COLUMN_GAP`: 16 KiB.
pub const DEFAULT_ACCEPTED_COLUMN_GAP: u64 = 1 << 14;
/// `PrefetchCostModel::GAP_MIN`: 4 KiB.
pub const GAP_MIN: u64 = 1 << 12;
/// `PrefetchCostModel::GAP_MAX`: 32 MiB.
pub const GAP_MAX: u64 = 32 << 20;

/// `ParquetReaderPrefetchConfig::WHOLE_GROUP_PREFETCH_MINIMUM_SCAN`: the part of a row group's span the scan
/// reads for it to be read whole.
pub const WHOLE_GROUP_PREFETCH_MINIMUM_SCAN: f64 = 0.95;
/// `ParquetReaderPrefetchConfig::PREFETCH_FILTER_MINIMUM_MATCH_RATIO`: the part of the row groups with a row
/// that passes the filters, past which the filters are taken not to be selective.
pub const PREFETCH_FILTER_MINIMUM_MATCH_RATIO: f64 = 0.9;
/// `ParquetReaderPrefetchConfig::FIRST_GROUP_PREFETCH_MAXIMUM_FILTER_SCAN`: before any row group was filtered,
/// the filter columns are read first only if they are at most this part of the span.
pub const FIRST_GROUP_PREFETCH_MAXIMUM_FILTER_SCAN: f64 = 0.05;

/// What reading a range that no head holds reads at once.
const FALLBACK_READ: u64 = 8 << 10;

/// `ParquetPrefetchStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// the whole row group in one read
    WholeGroup,
    /// the filter columns first, the others only if a row passes
    PrefetchFilters,
    /// all the columns read, at once
    ColumnWiseEager,
    PrefetchFiltersPages,
    ColumnWiseEagerPages,
}

impl Strategy {
    /// `ParquetPrefetchStrategyToString`.
    pub fn name(self) -> &'static str {
        match self {
            Strategy::WholeGroup => "whole_group",
            Strategy::PrefetchFilters => "prefetch_filters",
            Strategy::ColumnWiseEager => "column_wise_eager",
            Strategy::PrefetchFiltersPages => "prefetch_filters_pages",
            Strategy::ColumnWiseEagerPages => "column_wise_eager_pages",
        }
    }

    /// Whether the payload columns are read only once a row passes the filters.
    pub fn lazy(self) -> bool {
        matches!(self, Strategy::PrefetchFilters | Strategy::PrefetchFiltersPages)
    }
}

/// `ParquetPrefetchStrategyOption`: the `prefetch_strategy` option of `read_parquet`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum StrategyOption {
    #[default]
    Auto,
    WholeGroup,
}

/// What the scan prefetches with: the settings and options it was bound with.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct PrefetchOptions {
    /// `disable_parquet_prefetching`
    pub disabled: bool,
    pub strategy: StrategyOption,
    /// `parquet_prefetch_column_gap`, if set
    pub column_gap: Option<u64>,
    /// `read_ahead_depth`, `async_threads` and the open file limit: how far the scan reads ahead
    pub read_ahead: crate::execution::scan_read_ahead::ReadAheadConfig,
}

/// `ReadThroughputEstimator`: a least-squares fit of the time of the reads on their sizes.
#[derive(Debug, Default, Clone)]
pub struct ThroughputEstimator {
    samples: u64,
    sum_bytes: f64,
    sum_seconds: f64,
    sum_bytes_sq: f64,
    sum_bytes_seconds: f64,
}

impl ThroughputEstimator {
    pub fn add_sample(&mut self, seconds: f64, bytes: u64) {
        let b = bytes as f64;
        self.samples += 1;
        self.sum_bytes += b;
        self.sum_seconds += seconds;
        self.sum_bytes_sq += b * b;
        self.sum_bytes_seconds += b * seconds;
    }

    /// The latency and the bandwidth, once reads of two sizes give them (`TryEstimate`).
    pub fn estimate(&self) -> Option<(f64, f64)> {
        if self.samples < 2 {
            return None;
        }
        let n = self.samples as f64;
        let variance = self.sum_bytes_sq - self.sum_bytes * self.sum_bytes / n;
        if !positive(variance) {
            return None;
        }
        let slope = (self.sum_bytes_seconds - self.sum_bytes * self.sum_seconds / n) / variance;
        let intercept = (self.sum_seconds - slope * self.sum_bytes) / n;
        if !positive(slope) || !positive(intercept) {
            return None;
        }
        Some((intercept, 1.0 / slope))
    }
}

/// `PrefetchCostModelState`: the latency and bandwidth of the reads, as an average of the estimates.
#[derive(Debug, Default, Clone)]
pub struct CostModel {
    latency: f64,
    bandwidth: f64,
    measured: bool,
}

impl CostModel {
    /// `PrefetchCostModelState::ALPHA`
    const ALPHA: f64 = 0.5;

    /// `RefineFromEstimate`
    pub fn refine(&mut self, (latency, bandwidth): (f64, f64)) {
        if !positive(latency) || !positive(bandwidth) {
            return;
        }
        if !self.measured {
            (self.latency, self.bandwidth, self.measured) = (latency, bandwidth, true);
        } else {
            self.latency = Self::ALPHA * latency + (1.0 - Self::ALPHA) * self.latency;
            self.bandwidth = Self::ALPHA * bandwidth + (1.0 - Self::ALPHA) * self.bandwidth;
        }
    }

    /// `TryGetColumnGapSize`: the bytes a read of its own costs as much time as, within [`GAP_MIN`, `GAP_MAX`].
    pub fn column_gap(&self) -> Option<u64> {
        if !self.measured {
            return None;
        }
        let gap = self.latency * self.bandwidth;
        Some(if !positive(gap) {
            GAP_MIN
        } else if gap >= GAP_MAX as f64 {
            GAP_MAX
        } else {
            (gap as u64).max(GAP_MIN)
        })
    }
}

/// The handle a scan reads a file through (`CachingFileHandle` of a scan): its `FileSystem` OPEN and CLOSE logged
/// where the file is opened with a logger, and `debug_local_file_system_delay_ms` waited before each read.
#[derive(Debug)]
pub struct ScanHandle {
    /// opened at once, or where the external file cache holds the file and does not validate it, on the first read
    /// that misses the cache (`CachingFileHandle::GetFileHandle`)
    file: std::sync::OnceLock<File>,
    path: String,
    logger: Option<Arc<crate::logging::LogTarget>>,
    delay: std::time::Duration,
}

impl ScanHandle {
    fn open(path: &str, logger: Option<Arc<crate::logging::LogTarget>>) -> Result<Self> {
        let delay = crate::execution::file_system::local_delay();
        crate::execution::file_system::apply_local_delay(delay);
        let file = File::open(path)?;
        crate::logging::log_file_system_to(logger.as_ref(), path, "OPEN", None);
        Ok(Self {
            file: std::sync::OnceLock::from(file),
            path: path.to_string(),
            logger,
            delay,
        })
    }

    /// The handle of a file not opened yet.
    fn unopened(path: &str, logger: Option<Arc<crate::logging::LogTarget>>) -> Self {
        Self {
            file: std::sync::OnceLock::new(),
            path: path.to_string(),
            logger,
            delay: crate::execution::file_system::local_delay(),
        }
    }

    /// The file, opened now if it was not.
    fn file(&self) -> Result<&File> {
        if let Some(file) = self.file.get() {
            return Ok(file);
        }
        crate::execution::file_system::apply_local_delay(self.delay);
        let file = File::open(&self.path)?;
        let mut opened = false;
        let file = self.file.get_or_init(|| {
            opened = true;
            file
        });
        if opened {
            crate::logging::log_file_system_to(self.logger.as_ref(), &self.path, "OPEN", None);
        }
        Ok(file)
    }

    /// The size of the file when it was opened.
    fn size(&self) -> Result<u64> {
        Ok(self.file()?.size())
    }
}

impl Drop for ScanHandle {
    fn drop(&mut self) {
        if self.file.get().is_some() {
            crate::logging::log_file_system_to(self.logger.as_ref(), &self.path, "CLOSE", None);
        }
    }
}

/// `ReadHead`: a range of the file read with one read.
#[derive(Debug)]
struct ReadHead {
    location: u64,
    size: u64,
    data: Option<Bytes>,
    /// `absorb_ranges`: where the smaller cached blocks are read again with the gaps around them
    absorb: Vec<(u64, u64)>,
}

impl ReadHead {
    fn end(&self) -> u64 {
        self.location + self.size
    }
}

/// The read of a head on an async thread.
pub type FetchTask = Box<dyn FnOnce() -> Result<()> + Send>;

/// `ReadAndRecord`: reads `[pos, pos + len)` of `file`, logged and timed for the cost model.
fn timed_read(
    file: &ScanHandle,
    logger: Option<&Arc<crate::logging::LogTarget>>,
    estimator: &Mutex<ThroughputEstimator>,
    pos: u64,
    len: u64,
) -> Result<Bytes> {
    crate::execution::file_system::apply_local_delay(file.delay);
    let start = Instant::now();
    let data = read_range(file.file()?, &file.path, pos, len)?;
    crate::logging::log_file_system_to(logger, &file.path, "READ", Some((len as i64, pos)));
    estimator.lock().add_sample(start.elapsed().as_secs_f64(), len);
    Ok(data)
}

/// `ReadAheadBuffer` of a file: its read heads, and those that registered ranges still merge into.
#[derive(Debug)]
pub struct ReadAhead {
    path: String,
    file: Arc<ScanHandle>,
    len: u64,
    /// in the order they were registered (C++ puts each in front: its index from the back)
    heads: Vec<ReadHead>,
    /// `merge_set`: the heads ranges merge into, in the order of the set
    merge: Vec<usize>,
    gap: u64,
    /// the reads timed so far, of every reader of the file a scan reopened it for
    estimator: Arc<Mutex<ThroughputEstimator>>,
    /// what the fetched heads hold of the memory limit
    held: Option<crate::execution::temporary::Held>,
    /// the `FileSystem` log of the reads, kept from when the file was opened
    logger: Option<Arc<crate::logging::LogTarget>>,
    /// the external file cache, where it caches the file (`CachingFileHandle`)
    cache: Option<(Arc<ExternalFileCache>, Arc<CachedFile>)>,
}

impl ReadAhead {
    pub fn new(path: &str, file: Arc<ScanHandle>, len: u64, logger: Option<Arc<crate::logging::LogTarget>>) -> Self {
        Self {
            path: path.to_string(),
            file,
            len,
            heads: Vec::new(),
            merge: Vec::new(),
            gap: DEFAULT_ACCEPTED_COLUMN_GAP,
            estimator: Arc::default(),
            held: None,
            logger,
            cache: None,
        }
    }

    pub fn gap(&self) -> u64 {
        self.gap
    }

    /// `SetAcceptedColumnGap`
    pub fn set_gap(&mut self, gap: u64) {
        debug_assert!(self.merge.is_empty());
        self.gap = gap;
    }

    pub fn estimate(&self) -> Option<(f64, f64)> {
        self.estimator.lock().estimate()
    }

    /// `ReadHeadComparator`: `a` comes before `b`, with the gap between them.
    fn before(&self, (a_start, a_end): (u64, u64), b_start: u64) -> bool {
        let a_end = a_end.checked_add(self.gap).unwrap_or(a_end);
        a_start < b_start && a_end < b_start
    }

    fn span(&self, head: usize) -> (u64, u64) {
        (self.heads[head].location, self.heads[head].end())
    }

    /// `AddReadHead`: registers `[pos, pos + len)`, merged into a head it is within the gap of if `merge`.
    pub fn add(&mut self, pos: u64, len: u64, merge: bool) -> Result<()> {
        self.add_absorbing(pos, len, merge, false)
    }

    /// [`Self::add`], the smaller cached blocks within the range read again with it if `absorb`
    /// (`absorb_cached_blocks`).
    pub fn add_absorbing(&mut self, pos: u64, len: u64, merge: bool, absorb: bool) -> Result<()> {
        let key = (pos, pos + len);
        // `std::set::find`: the first head not before the range, if the range is not before it either
        let at = self.merge.iter().position(|&head| !self.before(self.span(head), pos));
        if merge
            && let Some(at) = at
            && !self.before(key, self.heads[self.merge[at]].location)
        {
            let head = &mut self.heads[self.merge[at]];
            let start = head.location.min(pos);
            head.size = head.end().max(key.1) - start;
            head.location = start;
            if absorb {
                head.absorb.push(key);
            }
            return Ok(());
        }
        if key.1 > self.len {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Prefetch registered for bytes outside file: {}, attempted range: [{pos}, {}), file size: {}",
                    self.path, key.1, self.len
                ),
            ));
        }
        self.heads.push(ReadHead {
            location: pos,
            size: len,
            data: None,
            absorb: if absorb { vec![key] } else { Vec::new() },
        });
        if merge {
            let head = self.heads.len() - 1;
            self.merge.insert(at.unwrap_or(self.merge.len()), head);
        }
        Ok(())
    }

    /// `FinalizeRegistration`: what is registered from now on merges only with what follows.
    pub fn finalize(&mut self) {
        self.merge.clear();
    }

    /// `ClearPrefetch`
    pub fn clear(&mut self) {
        self.heads.clear();
        self.merge.clear();
        if let Some(held) = &mut self.held {
            let _ = held.set(0, String::new);
        }
    }

    pub fn head_count(&self) -> usize {
        self.heads.len()
    }

    /// `GetReadHead`: the head `[pos, pos + len)` is within, a fetched one first, the one registered last first.
    fn find(&self, pos: u64, len: u64) -> Option<usize> {
        let mut unfetched = None;
        for (at, head) in self.heads.iter().enumerate().rev() {
            if pos >= head.location && pos < head.end() && len <= head.end() - pos {
                if head.data.is_some() {
                    return Some(at);
                }
                unfetched.get_or_insert(at);
            }
        }
        unfetched
    }

    /// The end of the head that holds `pos` (a byte of it), if one does.
    pub fn head_end(&self, pos: u64) -> Option<(usize, u64)> {
        self.find(pos, 1).map(|at| (at, self.heads[at].end()))
    }

    /// `ReadHead::Fetch`: reads the head, timing the read for the cost model.
    fn fetch(&mut self, at: usize) -> Result<()> {
        if self.heads[at].data.is_some() {
            return Ok(());
        }
        let (location, size) = (self.heads[at].location, self.heads[at].size);
        if location + size > self.len {
            return Err(Error::new(
                ErrorKind::Io,
                "Prefetch registered requested for bytes outside file",
            ));
        }
        let data = match self.cache.clone() {
            // the cache counts what it keeps itself
            Some((cache, file)) => {
                let absorb = std::mem::take(&mut self.heads[at].absorb);
                let data = cache.read(&file, location, size, &absorb, &mut |pos, len| self.io(pos, len))?;
                crate::execution::file_system::reconcile_after_read(&cache, &file, self.file.file.get());
                data
            }
            None => {
                let held = self.held.get_or_insert_with(|| {
                    crate::execution::temporary::current()
                        .held(pintaildb_common::memory_tag::MemoryTag::ExternalFileCache)
                });
                let bytes = held.bytes() + size as usize;
                held.set(bytes, || crate::execution::temporary::block_error(size as usize))?;
                self.io(location, size)?
            }
        };
        self.heads[at].data = Some(data);
        Ok(())
    }

    /// `ReadAndRecord`: reads `[pos, pos + len)` of the file, logged and timed for the cost model.
    fn io(&mut self, pos: u64, len: u64) -> Result<Bytes> {
        timed_read(&self.file, self.logger.as_ref(), &self.estimator, pos, len)
    }

    /// `CollectIOTasks` of one head: a task that fetches head `at` on an async thread, its bytes charged to the
    /// memory limit here; none where it is fetched already.
    pub fn fetch_task(heads: &Arc<Mutex<ReadAhead>>, at: usize) -> Result<Option<(u64, FetchTask)>> {
        let mut this = heads.lock();
        let head = &mut this.heads[at];
        if head.data.is_some() {
            return Ok(None);
        }
        let (location, size) = (head.location, head.size);
        let absorb = std::mem::take(&mut head.absorb);
        if location + size > this.len {
            return Err(Error::new(
                ErrorKind::Io,
                "Prefetch registered requested for bytes outside file",
            ));
        }
        if this.cache.is_none() {
            let held = this.held.get_or_insert_with(|| {
                crate::execution::temporary::current().held(pintaildb_common::memory_tag::MemoryTag::ExternalFileCache)
            });
            let bytes = held.bytes() + size as usize;
            held.set(bytes, || crate::execution::temporary::block_error(size as usize))?;
        }
        let file = Arc::clone(&this.file);
        let logger = this.logger.clone();
        let estimator = Arc::clone(&this.estimator);
        let cache = this.cache.clone();
        let heads = Arc::clone(heads);
        let task: FetchTask = Box::new(move || {
            let mut io = |pos: u64, len: u64| timed_read(&file, logger.as_ref(), &estimator, pos, len);
            let data = match cache {
                Some((cache, cached)) => {
                    let data = cache.read(&cached, location, size, &absorb, &mut io)?;
                    crate::execution::file_system::reconcile_after_read(&cache, &cached, file.file.get());
                    data
                }
                None => io(location, size)?,
            };
            let mut this = heads.lock();
            // the head is where it was: the heads are only cleared once the job that registered them is done
            if let Some(head) = this.heads.get_mut(at)
                && head.location == location
                && head.data.is_none()
            {
                head.data = Some(data);
            }
            Ok(())
        });
        Ok(Some((size, task)))
    }

    /// Reads `[pos, pos + len)` that no head holds: from the cache where it caches the file.
    fn read_direct(&mut self, pos: u64, len: u64) -> Result<Bytes> {
        match self.cache.clone() {
            Some((cache, file)) => {
                let data = cache.read(&file, pos, len, &[], &mut |pos, len| self.io(pos, len))?;
                crate::execution::file_system::reconcile_after_read(&cache, &file, self.file.file.get());
                Ok(data)
            }
            None => {
                crate::execution::file_system::apply_local_delay(self.file.delay);
                let data = read_range(self.file.file()?, &self.path, pos, len)?;
                crate::logging::log_file_system_to(self.logger.as_ref(), &self.path, "READ", Some((len as i64, pos)));
                Ok(data)
            }
        }
    }

    /// `CountCachedBlocks`: the small blocks the cache holds of `[pos, pos + len)`.
    pub fn count_cached_blocks(&self, pos: u64, len: u64) -> usize {
        match &self.cache {
            Some((cache, file)) if len > 0 => cache.count_small_blocks(file, pos, len),
            _ => 0,
        }
    }

    /// `IsCached`: whether the cache holds all of `[pos, pos + len)`.
    pub fn is_cached(&self, pos: u64, len: u64) -> bool {
        match &self.cache {
            Some((cache, file)) => len == 0 || cache.is_cached(file, pos, len),
            None => false,
        }
    }

    /// Fetches the heads `range` of the order they were registered in (`CollectIOTasks`).
    pub fn fetch_range(&mut self, range: std::ops::Range<usize>) -> Result<()> {
        for at in range {
            self.fetch(at)?;
        }
        Ok(())
    }

    /// The bytes `[pos, pos + len)` from the head that holds them, fetching it if it has not been.
    fn bytes(&mut self, pos: u64, len: u64) -> Result<Option<Bytes>> {
        let Some(at) = self.find(pos, len) else {
            return Ok(None);
        };
        self.fetch(at)?;
        let head = &self.heads[at];
        let from = (pos - head.location) as usize;
        Ok(head.data.as_ref().map(|data| data.slice(from..from + len as usize)))
    }

    /// The bytes `[pos, pos + len)` from the head that holds them, if it has been fetched.
    fn fetched_bytes(&self, pos: u64, len: u64) -> Option<Bytes> {
        let head = &self.heads[self.find(pos, len)?];
        let from = (pos - head.location) as usize;
        head.data.as_ref().map(|data| data.slice(from..from + len as usize))
    }

    /// `ParquetLoggerPrefetchMetrics::GeneratePrefetchGroup`: the columns `requested` by the head they are read
    /// with, in the order of the heads, and with them the chunks of `chunks` the heads read as well
    /// (`*path*`), each group by the offsets in the file.
    pub fn prefetch_groups(
        &self,
        requested: &mut Vec<(String, u64)>,
        chunks: &[(String, u64, u64)],
    ) -> Vec<Vec<String>> {
        if requested.is_empty() {
            return Vec::new();
        }
        let mut order: Vec<usize> = Vec::new();
        let mut buckets: std::collections::HashMap<usize, Vec<(String, u64)>> = std::collections::HashMap::new();
        for (name, offset) in requested.iter() {
            let Some(head) = self.find(*offset, 1) else {
                continue;
            };
            buckets.entry(head).or_insert_with(|| {
                order.push(head);
                Vec::new()
            });
            buckets
                .get_mut(&head)
                .expect("just added")
                .push((name.clone(), *offset));
        }
        for (path, start, size) in chunks {
            if requested.iter().any(|(_, offset)| offset == start) {
                continue;
            }
            let Some(head) = self.find(*start, 1) else {
                continue;
            };
            if start + size > self.heads[head].end() {
                continue;
            }
            if let Some(bucket) = buckets.get_mut(&head) {
                bucket.push((format!("*{path}*"), *start));
            }
        }
        requested.clear();
        order
            .into_iter()
            .map(|head| {
                let mut bucket = buckets.remove(&head).expect("a bucket per head");
                bucket.sort_by_key(|(_, offset)| *offset);
                bucket.into_iter().map(|(name, _)| name).collect()
            })
            .collect()
    }
}

/// Reads `[location, location + size)` of `file`.
fn read_range(file: &File, path: &str, location: u64, size: u64) -> Result<Bytes> {
    let mut data = vec![0u8; size as usize];
    read_exact_at(file, &mut data, location)
        .map_err(|e| Error::new(ErrorKind::Io, format!("Could not read from file \"{path}\": {e}")))?;
    Ok(Bytes::from(data))
}

fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<()> {
    file.read_exact_at(buffer, offset)
}

/// `x > 0`, false for NaN too.
fn positive(x: f64) -> bool {
    x > 0.0
}

/// `ESTIMATED_FOOTER_RATIO`, `MIN_PREFETCH_SIZE` and `MAX_PREFETCH_SIZE` of `LoadMetadata`.
const ESTIMATED_FOOTER_RATIO: u64 = 1000;
const MIN_FOOTER_PREFETCH: u64 = 16384;
const MAX_FOOTER_PREFETCH: u64 = 262144;

/// `ThriftFileTransport`: the file the `parquet` crate reads a row group from, served from the read heads where
/// they hold what it reads, and read directly where they don't.
#[derive(Debug, Clone)]
pub struct PrefetchFile {
    file: Arc<ScanHandle>,
    len: u64,
    pub heads: Arc<Mutex<ReadAhead>>,
    /// the page index as it was read, shared by the readers of the file
    index: Arc<Mutex<IndexBuffers>>,
    /// by where they are in the file, the data pages to check against the OffsetIndex when they are read
    expected: Arc<Mutex<std::collections::HashMap<u64, ExpectedPage>>>,
}

/// The page index of a file as the reader reads it: the whole of it where it fits one read
/// (`TryAttachPageIndexBuffer`), what the row group read now prefetched of it, and the OffsetIndexes parsed so far
/// by where they are in the file.
#[derive(Debug, Default)]
struct IndexBuffers {
    whole: Option<(u64, Bytes)>,
    group: Vec<(u64, Bytes)>,
    offsets: std::collections::HashMap<u64, Option<Arc<Vec<[i64; 3]>>>>,
}

impl PrefetchFile {
    pub fn open(path: &str) -> Result<Self> {
        Self::open_with(path, crate::logging::current_file_logger())
    }

    /// The file at `path` read as [`PrefetchFile::open`] reads it, its reads not logged: for what reads again what a
    /// query reads (the profiler, the functions of a file's metadata), from the external file cache where it holds it.
    pub fn open_unlogged(path: &str) -> Result<Self> {
        Self::open_with(path, None)
    }

    fn open_with(path: &str, logger: Option<Arc<crate::logging::LogTarget>>) -> Result<Self> {
        let cache = crate::execution::file_system::external_file_cache();
        let (file, len, cached) = match cache.open_cached(path) {
            // a cache that does not validate the file and holds blocks of it reads it as it was cached, and opens it
            // only for what it misses
            Some((cached, size)) => (ScanHandle::unopened(path, logger.clone()), size, Some(cached)),
            None => {
                let file = ScanHandle::open(path, logger.clone())?;
                let mut len = file.size()?;
                // the version of a remote file is what its open found (`GetValidationInfo`)
                let cached = cache.open(path, file.file()?.version()).map(|(cached, size)| {
                    len = size;
                    cached
                });
                (file, len, cached)
            }
        };
        let file = Arc::new(file);
        let mut heads = ReadAhead::new(path, Arc::clone(&file), len, logger);
        heads.cache = cached.map(|cached| (cache, cached));
        // `ParquetReader::LoadMetadata`: the end of the file is read ahead, a thousandth of the file, to hold the
        // footer in one read where it fits
        let tail = (len / ESTIMATED_FOOTER_RATIO)
            .clamp(MIN_FOOTER_PREFETCH, MAX_FOOTER_PREFETCH)
            .next_power_of_two()
            .min(len);
        if tail > 0 {
            heads.add(len - tail, tail, false)?;
            heads.finalize();
        }
        Ok(Self {
            heads: Arc::new(Mutex::new(heads)),
            file,
            len,
            index: Arc::default(),
            expected: Arc::default(),
        })
    }

    /// `[pos, pos + len)` of the file, as the reader reads it; `None` where it cannot be read.
    pub fn bytes(&self, pos: u64, len: u64) -> Option<Bytes> {
        if pos.checked_add(len)? > self.len {
            return None;
        }
        self.read(pos, len).ok()
    }

    /// [`PrefetchFile::bytes`] of something apart from the columns, read on its own where nothing holds it: a read head
    /// not fetched yet is not fetched for it (`BloomFilterExcludes`'s `GetReadHead` and `Prefetch`).
    pub fn bytes_apart(&self, pos: u64, len: u64) -> Option<Bytes> {
        if pos.checked_add(len)? > self.len {
            return None;
        }
        let mut heads = self.heads.lock();
        match heads.fetched_bytes(pos, len) {
            Some(bytes) => Some(bytes),
            None => heads.read_direct(pos, len).ok(),
        }
    }

    /// `TryAttachPageIndexBuffer`: the page index of the whole file, `[begin, begin + len)`, read once.
    pub fn attach_page_index(&self, begin: u64, len: u64) {
        if self.index.lock().whole.is_some() {
            return;
        }
        if let Some(data) = self.bytes(begin, len) {
            self.index.lock().whole = Some((begin, data));
        }
    }

    /// Whether the page index of the whole file was read.
    pub fn page_index_attached(&self) -> bool {
        self.index.lock().whole.is_some()
    }

    /// The parts of the page index a row group reads, `[begin, begin + len)`, read in one go; what an earlier row
    /// group read of it goes (`ClearPrefetch`).
    pub fn prefetch_page_index(&self, begin: u64, len: u64) {
        self.index.lock().group.clear();
        if let Some(data) = self.bytes(begin, len) {
            self.index.lock().group.push((begin, data));
        }
    }

    /// `[pos, pos + len)` of the page index: from what was read of it, or else from the file.
    pub fn page_index_bytes(&self, pos: u64, len: u64) -> Option<Bytes> {
        {
            let index = self.index.lock();
            for (begin, data) in index.whole.iter().chain(index.group.iter()) {
                if pos >= *begin && pos + len <= begin + data.len() as u64 {
                    let from = (pos - begin) as usize;
                    return Some(data.slice(from..from + len as usize));
                }
            }
        }
        self.bytes(pos, len)
    }

    /// The OffsetIndex at `offset` of the file as `parse` reads it (offset, compressed size and first row of each
    /// page), parsed once.
    pub fn offset_index(
        &self,
        offset: u64,
        parse: impl FnOnce() -> Option<Vec<[i64; 3]>>,
    ) -> Option<Arc<Vec<[i64; 3]>>> {
        if let Some(parsed) = self.index.lock().offsets.get(&offset) {
            return parsed.clone();
        }
        let parsed = parse().map(Arc::new);
        self.index.lock().offsets.insert(offset, parsed.clone());
        parsed
    }

    /// A reader of the same file, with read heads of its own.
    pub fn reopen(&self) -> Self {
        let (path, logger, cache, estimator) = {
            let heads = self.heads.lock();
            (
                heads.path.clone(),
                heads.logger.clone(),
                heads.cache.clone(),
                Arc::clone(&heads.estimator),
            )
        };
        let mut heads = ReadAhead::new(&path, Arc::clone(&self.file), self.len, logger);
        heads.cache = cache;
        heads.estimator = estimator;
        Self {
            heads: Arc::new(Mutex::new(heads)),
            file: Arc::clone(&self.file),
            len: self.len,
            index: Arc::clone(&self.index),
            expected: Arc::clone(&self.expected),
        }
    }

    /// Has the data pages at these places of the file checked when they are read.
    pub(super) fn expect_pages(&self, pages: impl Iterator<Item = (u64, ExpectedPage)>) {
        self.expected.lock().extend(pages);
    }

    /// Checks `bytes`, read from `pos`, where a page to check starts there: once, as it is first read.
    fn check_page(&self, pos: u64, bytes: &[u8]) -> parquet::errors::Result<()> {
        let expected = self.expected.lock().remove(&pos);
        match expected.and_then(|page| page.mismatch(bytes)) {
            Some(error) => Err(parquet::errors::ParquetError::General(error)),
            None => Ok(()),
        }
    }

    fn read(&self, pos: u64, len: u64) -> parquet::errors::Result<Bytes> {
        let mut heads = self.heads.lock();
        if let Some(bytes) = heads
            .bytes(pos, len)
            .map_err(|e| parquet::errors::ParquetError::External(Box::new(e)))?
        {
            return Ok(bytes);
        }
        let len = len.min(self.len.saturating_sub(pos));
        heads
            .read_direct(pos, len)
            .map_err(|e| parquet::errors::ParquetError::External(Box::new(e)))
    }
}

impl Length for PrefetchFile {
    fn len(&self) -> u64 {
        self.len
    }
}

impl ChunkReader for PrefetchFile {
    type T = PrefetchRead;

    fn get_read(&self, start: u64) -> parquet::errors::Result<PrefetchRead> {
        let mut read = PrefetchRead {
            file: self.clone(),
            pos: start,
            buffer: Bytes::new(),
        };
        let expected = self.expected.lock().contains_key(&start);
        if expected {
            read.fill()?;
            self.check_page(start, &read.buffer)?;
        }
        Ok(read)
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let bytes = self.read(start, length as u64)?;
        self.check_page(start, &bytes)?;
        Ok(bytes)
    }
}

/// A reader from an offset of a [`PrefetchFile`]: from the head that holds it, or else a little at a time from
/// the file.
pub struct PrefetchRead {
    file: PrefetchFile,
    pos: u64,
    buffer: Bytes,
}

impl PrefetchRead {
    /// Reads what comes next into the buffer, which is empty: nothing at the end of the file.
    fn fill(&mut self) -> parquet::errors::Result<()> {
        if self.pos < self.file.len {
            let head = self.file.heads.lock().head_end(self.pos);
            let len = match head {
                Some((_, end)) => end - self.pos,
                None => FALLBACK_READ.min(self.file.len - self.pos),
            };
            self.buffer = self.file.read(self.pos, len)?;
        }
        Ok(())
    }
}

impl Read for PrefetchRead {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.buffer.is_empty() {
            self.fill().map_err(std::io::Error::other)?;
        }
        let n = out.len().min(self.buffer.len());
        out[..n].copy_from_slice(&self.buffer[..n]);
        self.buffer = self.buffer.slice(n..);
        self.pos += n as u64;
        Ok(n)
    }
}

/// The `parquet` crate reads a footer, a bloom filter or a page index from a file opened through the statement's file
/// system as it reads one from a `std::fs::File`.
impl Length for File {
    fn len(&self) -> u64 {
        self.size()
    }
}

impl ChunkReader for File {
    type T = File;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        let mut reader = self.clone();
        std::io::Seek::seek(&mut reader, std::io::SeekFrom::Start(start))?;
        Ok(reader)
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let mut data = vec![0u8; length];
        self.read_exact_at(&mut data, start)?;
        Ok(Bytes::from(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heads(gap: u64) -> ReadAhead {
        let exe = std::env::current_exe().unwrap();
        let file = Arc::new(ScanHandle::open(exe.to_str().unwrap(), None).unwrap());
        let mut heads = ReadAhead::new("test", file, 1 << 30, None);
        heads.set_gap(gap);
        heads
    }

    #[test]
    fn ranges_within_the_gap_merge() {
        let mut heads = heads(100);
        heads.add(0, 10, true).unwrap();
        heads.add(50, 10, true).unwrap();
        heads.add(500, 10, true).unwrap();
        assert_eq!(heads.head_count(), 2);
        assert_eq!(heads.span(0), (0, 60));
        heads.finalize();
        heads.add(60, 10, true).unwrap();
        assert_eq!(heads.head_count(), 3);
    }

    #[test]
    fn groups_name_what_a_head_reads_along() {
        let mut heads = heads(100);
        heads.add(0, 10, true).unwrap();
        heads.add(40, 10, true).unwrap();
        let chunks = vec![
            ("a".to_string(), 0, 10),
            ("b".to_string(), 20, 10),
            ("c".to_string(), 40, 10),
        ];
        let mut requested = vec![("c".to_string(), 40), ("a".to_string(), 0)];
        assert_eq!(
            heads.prefetch_groups(&mut requested, &chunks),
            vec![vec!["a", "*b*", "c"]]
        );
    }

    #[test]
    fn the_cost_model_fits_latency_and_bandwidth() {
        let mut estimator = ThroughputEstimator::default();
        estimator.add_sample(0.001 + 1000.0 / 1e9, 1000);
        estimator.add_sample(0.001 + 1e6 / 1e9, 1_000_000);
        let (latency, bandwidth) = estimator.estimate().unwrap();
        assert!((latency - 0.001).abs() < 1e-9 && (bandwidth - 1e9).abs() < 1.0);
        let mut model = CostModel::default();
        model.refine((latency, bandwidth));
        assert_eq!(model.column_gap(), Some(1_000_000));
    }
}
