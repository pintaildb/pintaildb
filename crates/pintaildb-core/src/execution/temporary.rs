// Ported from cpp-baseline/src/storage/temporary_file_manager.cpp, cpp-baseline/src/storage/temporary_memory_manager.cpp,
// `DBConfig::ParseMemoryLimit` of cpp-baseline/src/main/config.cpp and `StringUtil::TryParseFormattedBytes` of
// cpp-baseline/src/common/string_util.cpp @ rust-port-baseline
//
//! Memory and temporary files of a query. C++ tracks every block through the buffer manager and
//! evicts what is not pinned, so any operator spills. Here the data of operators is not in blocks:
//! an operator that can spill asks [`QueryMemory`] for the bytes it is about to hold, and when it
//! gets a no, it writes some of what it holds to a [`SpillFile`] and goes on. What it asks for comes
//! from the instance's [`BufferPool`], which the cached blocks of the files take from too, and which
//! all queries of all connections share, so `memory_limit` bounds them together. The bytes are an
//! estimate ([`estimated_bytes`]). An operator that cannot spill (or has too few rows for it to pay) takes
//! what it holds past its part of the limit, or fails with C++'s out-of-memory error when the pool has no room even
//! without what operators that can spill hold ([`OperatorMemory::grow`]). Rows that operators keep without spilling (a materialized CTE, a result of GEOMETRY)
//! count while the pool has room for them ([`Buffered`]); in-memory tables and results once a query is done are not
//! counted yet.
//!
//! The files go to `temp_directory`, which is made when the first one is and removed when the
//! query is done, if it was made for it. A file is removed once nothing reads it. A process that is killed removes
//! none of its files: the first query of a process that uses a directory deletes what processes that have ended left
//! there ([`remove_stale_spill_files`]).

use crate::storage::block_manager::DEFAULT_BLOCK_ALLOC_SIZE;
use crate::storage::buffer_pool::{BufferPool, Offloadable};
use crate::storage::log_writer::serialize_chunk;
use crate::storage::temporary_memory_manager::TemporaryMemoryState;
use crate::storage::wal::deserialize_chunk;
use parking_lot::{Condvar, Mutex};
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::{MEMORY_TAG_COUNT, MemoryTag};
use pintaildb_common::string_util::bytes_to_human_readable;
use pintaildb_common::sync::SleepingMutex;
use pintaildb_common::types::{LogicalType, PhysicalType, StringT};
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use std::cell::RefCell;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::storage::temporary_memory_manager::MAXIMUM_MEMORY_LIMIT_RATIO;

/// The number of the next spill file of this process. Queries that run at once share the directory, so the
/// number goes on across them, or one would write over another's file.
static NEXT_SPILL_FILE: AtomicUsize = AtomicUsize::new(0);

/// Whose a spill file is, as its name says it: `pintail_temp_storage_<pid>_<place>_<run>_<n>.tmp`. Processes in
/// containers or on several machines may share a directory, where an id alone can be that of two of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpillOwner {
    pid: u32,
    /// where `pid` is the id of one process ([`process_ids_place`]); 0 if that is not known
    place: u64,
    /// a random number of this copy of the engine: a process may have several, and another had its id before
    run: u64,
}

impl SpillOwner {
    /// This process.
    fn own() -> Self {
        static OWN: std::sync::OnceLock<SpillOwner> = std::sync::OnceLock::new();
        *OWN.get_or_init(|| {
            // the keys of a new hasher are random, from the system
            let run = std::hash::BuildHasher::hash_one(
                &std::hash::RandomState::new(),
                pintaildb_common::platform::process_id(),
            );
            Self {
                pid: pintaildb_common::platform::process_id(),
                place: process_ids_place().unwrap_or(0),
                run,
            }
        })
    }

    fn file_name(&self, number: usize) -> String {
        let Self { pid, place, run } = self;
        let prefix = pintaildb_common::SPILL_FILE_PREFIX;
        format!("{prefix}{pid}_{place:016x}_{run:016x}_{number}.tmp")
    }

    /// The owner that `name` says, if it is the name of a spill file.
    fn of_file(name: &str) -> Option<Self> {
        let rest = name.strip_prefix(pintaildb_common::SPILL_FILE_PREFIX)?;
        let parts: Vec<&str> = rest.strip_suffix(".tmp")?.split('_').collect();
        let [pid, place, run, number] = parts[..] else {
            return None;
        };
        let owner = Self {
            pid: pid.parse().ok()?,
            place: u64::from_str_radix(place, 16).ok()?,
            run: u64::from_str_radix(run, 16).ok()?,
        };
        // only a name as this gives it
        (owner.file_name(number.parse().ok()?) == name).then_some(owner)
    }

    /// Whether this owner surely has ended. An id says nothing about a process of another container or machine. And one
    /// with this process's id may be another copy of the engine in it, as a library beside this one.
    fn ended(&self) -> bool {
        let own = Self::own();
        if self.place == 0 || self.place != own.place {
            return false;
        }
        self.pid != own.pid && !process_alive(self.pid)
    }
}

/// A number for where the ids of processes are those this process sees; None where that cannot be told.
///
/// On Linux, this start of the system (its boot id) and the namespace of the ids, which a container has of its own. The
/// namespace alone has the same number on all machines, and the machine's id or name can be that of another made from
/// the same image. So what a power cut left is not found after it: better than to delete what another machine uses.
#[cfg(target_os = "linux")]
fn process_ids_place() -> Option<u64> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot = Some(boot.trim()).filter(|boot| !boot.is_empty())?;
    let namespace = std::fs::read_link("/proc/self/ns/pid").ok()?;
    Some(place_number(&[boot, namespace.to_str()?]))
}

/// Elsewhere, the name of the machine: two with the same name that share a directory are not told apart.
#[cfg(all(unix, not(target_os = "linux")))]
fn process_ids_place() -> Option<u64> {
    let system = rustix::system::uname();
    let name = system.nodename().to_str().ok().filter(|name| !name.is_empty())?;
    Some(place_number(&[name]))
}

#[cfg(not(unix))]
fn process_ids_place() -> Option<u64> {
    None
}

/// The same number for the same `parts` in every process and version (FNV-1a), never 0.
#[cfg(unix)]
fn place_number(parts: &[&str]) -> u64 {
    let bytes = parts.iter().flat_map(|part| part.bytes().chain([0]));
    let hash = bytes.fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    hash.max(1)
}

/// A new spill file of this process in `directory`: never one that is there already.
fn create_spill_file(directory: &Path) -> (PathBuf, std::io::Result<File>) {
    loop {
        let number = NEXT_SPILL_FILE.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(SpillOwner::own().file_name(number));
        match File::create_new(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            created => return (path, created),
        }
    }
}

/// How many spill files of the process have their writer open ([`SpillWriter`]).
static OPEN_SPILL_WRITERS: AtomicUsize = AtomicUsize::new(0);

/// The writer of a [`SpillFile`], counted in [`OPEN_SPILL_WRITERS`] while it is open.
#[derive(Debug)]
struct SpillWriter(BufWriter<File>);

impl SpillWriter {
    fn new(file: File) -> Self {
        OPEN_SPILL_WRITERS.fetch_add(1, Ordering::Relaxed);
        Self(BufWriter::new(file))
    }

    /// Writes out what is buffered, then closes the file.
    fn finish(mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for SpillWriter {
    fn drop(&mut self) {
        OPEN_SPILL_WRITERS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl std::ops::Deref for SpillWriter {
    type Target = BufWriter<File>;
    fn deref(&self) -> &BufWriter<File> {
        &self.0
    }
}

impl std::ops::DerefMut for SpillWriter {
    fn deref_mut(&mut self) -> &mut BufWriter<File> {
        &mut self.0
    }
}

/// Whether spill files written now and again should close between writes ([`SpillFile::park`]): when the open ones
/// pass a quarter of the process's file descriptors, as threads that aggregate partitions at once each spill to
/// as many files, and the rest of the process (scans, the database, clients) needs descriptors too.
fn too_many_open_spill_writers() -> bool {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let budget = *BUDGET.get_or_init(|| {
        crate::storage::file_limits::file_descriptor_limit().map_or(usize::MAX, |limit| (limit / 4) as usize)
    });
    OPEN_SPILL_WRITERS.load(Ordering::Relaxed) > budget
}

/// What a query's spilling operators may hold, and where they spill to (`TemporaryMemoryManager`).
#[derive(Debug)]
pub struct QueryMemory {
    /// the instance's, which every query takes from
    pool: Arc<BufferPool>,
    /// what this query holds of the pool, by tag, given back when it is done
    held: [AtomicUsize; MEMORY_TAG_COUNT],
    /// of `held`, what operators that spill hold ([`OperatorMemory::try_grow`], [`OperatorMemory::try_hold`]): what
    /// C++ could evict of their blocks to make room for what can't spill ([`Self::reserve_beside`], [`Held::set`])
    spillable: AtomicUsize,
    /// `temp_directory`; `None` when it is empty, and nothing can be spilled
    directory: Option<PathBuf>,
    /// whether this query made the directory
    made_directory: Mutex<bool>,
    max_temp_size: Option<u64>,
    temp_size: AtomicU64,
    /// how many threads the query may run a pipeline on, for what it runs on the side (a subquery)
    threads: AtomicUsize,
    /// `MetaTransaction::start_timestamp` of the query's transaction, `i64::MIN` until it is known
    transaction_start: std::sync::atomic::AtomicI64,
    /// `temp_file_encryption`: what goes to temporary files is encrypted
    encrypt_files: std::sync::atomic::AtomicBool,
    /// `debug_force_external`, or the forced-spill test mode ([`FORCE_SPILL_VARIABLE`]): an operator that can spill
    /// holds no more than [`FORCED_SPILL_BYTES`] in memory
    force_spill: std::sync::atomic::AtomicBool,
    /// `gpu`: whether aggregates may run on the GPU, a [`GpuMode`]
    gpu: std::sync::atomic::AtomicU8,
    /// while a query is planned, the `memory_limit` it will have ([`with_gpu`])
    planned_limit: AtomicUsize,
    /// what the query reads its tables by, if others may change them before it ends
    snapshot: std::sync::OnceLock<Arc<super::snapshot::QuerySnapshot>>,
}

/// The `gpu` setting (`docs/GPU_DESIGN.md` §7): whether a query's scans and aggregates run on a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuMode {
    Off,
    /// where that is expected to be faster
    Auto,
    /// wherever it can, for tests
    Force,
}

impl Default for GpuMode {
    /// `auto` on Macs with an Apple chip, the only GPUs it was measured on, and off elsewhere.
    fn default() -> Self {
        if Self::AUTO_BY_DEFAULT { Self::Auto } else { Self::Off }
    }
}

impl GpuMode {
    /// Whether `auto` is the default here, and may choose the GPU at all.
    pub const AUTO_BY_DEFAULT: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

    /// The mode `gpu` was SET to, or where nobody did, that of the environment's `PINTAILDB_GPU`, of the same values, or
    /// else the default.
    pub fn of_setting(text: Option<&str>) -> Self {
        static ENVIRONMENT: std::sync::OnceLock<GpuMode> = std::sync::OnceLock::new();
        text.and_then(Self::parse).unwrap_or_else(|| {
            *ENVIRONMENT.get_or_init(|| {
                let value = std::env::var("PINTAILDB_GPU").ok();
                value.and_then(|v| Self::parse(v.trim())).unwrap_or_default()
            })
        })
    }

    fn parse(text: &str) -> Option<Self> {
        let modes = [("off", Self::Off), ("auto", Self::Auto), ("force", Self::Force)];
        modes
            .into_iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(text))
            .map(|(_, mode)| mode)
    }
}

/// The environment variable of the forced-spill test mode (`docs/DISTRIBUTED.md` §9): with `PINTAILDB_FORCE_SPILL=1`,
/// every query spills as if `debug_force_external` were set.
pub const FORCE_SPILL_VARIABLE: &str = "PINTAILDB_FORCE_SPILL";

/// What an operator that can spill holds in memory when spilling is forced: little, so that the small tables of tests
/// spill too.
pub const FORCED_SPILL_BYTES: usize = 64 << 10;

/// Whether the environment turns the forced-spill test mode on.
pub fn forced_spill_from_environment() -> bool {
    static FROM_ENVIRONMENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FROM_ENVIRONMENT.get_or_init(|| std::env::var(FORCE_SPILL_VARIABLE).is_ok_and(|v| v.trim() == "1"))
}

impl QueryMemory {
    pub fn new(pool: Arc<BufferPool>, directory: Option<PathBuf>, max_temp_size: Option<u64>) -> Arc<Self> {
        if let Some(directory) = &directory {
            remove_stale_spill_files_once(directory);
        }
        pool.set_temporary_directory(directory.clone());
        Arc::new(Self {
            pool,
            held: std::array::from_fn(|_| AtomicUsize::new(0)),
            spillable: AtomicUsize::new(0),
            directory,
            made_directory: Mutex::new(false),
            max_temp_size,
            temp_size: AtomicU64::new(0),
            threads: AtomicUsize::new(1),
            transaction_start: std::sync::atomic::AtomicI64::new(i64::MIN),
            encrypt_files: std::sync::atomic::AtomicBool::new(false),
            force_spill: std::sync::atomic::AtomicBool::new(false),
            gpu: std::sync::atomic::AtomicU8::new(GpuMode::Off as u8),
            planned_limit: AtomicUsize::new(0),
            snapshot: std::sync::OnceLock::new(),
        })
    }

    /// What the plans made while the query runs read their tables by, said once, before it starts.
    pub fn set_snapshot(&self, snapshot: Arc<super::snapshot::QuerySnapshot>) {
        self.snapshot.get_or_init(|| snapshot);
    }

    pub fn snapshot(&self) -> Option<Arc<super::snapshot::QuerySnapshot>> {
        self.snapshot.get().cloned()
    }

    /// `temp_file_encryption`.
    /// Makes the operators of the query that can spill hold no more than [`FORCED_SPILL_BYTES`] in memory, when it has
    /// a directory to spill to (`debug_force_external`).
    pub fn set_force_spill(&self, force: bool) {
        self.force_spill.store(force, Ordering::Relaxed);
    }

    /// Whether operators that can spill must spill past [`FORCED_SPILL_BYTES`]: not when there is nowhere to spill to,
    /// no directory or a `max_temp_directory_size` of 0, where spilling could only fail.
    pub fn forces_spill(&self) -> bool {
        self.can_spill() && self.force_spill.load(Ordering::Relaxed)
    }

    /// Whether there is somewhere to spill to: a directory, and room in it.
    pub fn can_spill(&self) -> bool {
        self.directory.is_some() && self.max_temp_size != Some(0)
    }

    pub fn set_encrypt_files(&self, encrypt: bool) {
        self.encrypt_files.store(encrypt, Ordering::Relaxed);
    }

    pub fn set_transaction_start(&self, micros: i64) {
        self.transaction_start.store(micros, Ordering::Relaxed);
    }

    /// The start of the transaction, in microseconds since the epoch: now if nobody said.
    pub fn transaction_start(&self) -> i64 {
        match self.transaction_start.load(Ordering::Relaxed) {
            i64::MIN => now_micros(),
            micros => micros,
        }
    }

    pub fn set_gpu(&self, mode: GpuMode) {
        self.gpu.store(mode as u8, Ordering::Relaxed);
    }

    /// While a query is planned, the `memory_limit` it will have: [`Self::limit`] is not its own yet.
    pub fn planned_limit(&self) -> usize {
        self.planned_limit.load(Ordering::Relaxed)
    }

    pub fn gpu(&self) -> GpuMode {
        match self.gpu.load(Ordering::Relaxed) {
            mode if mode == GpuMode::Auto as u8 => GpuMode::Auto,
            mode if mode == GpuMode::Force as u8 => GpuMode::Force,
            _ => GpuMode::Off,
        }
    }

    pub fn set_threads(&self, threads: usize) {
        self.threads.store(threads.max(1), Ordering::Relaxed);
    }

    pub fn threads(&self) -> usize {
        self.threads.load(Ordering::Relaxed)
    }

    /// The limit of the settings' defaults, 80% of the machine's memory, in a pool of its own, and `.tmp`:
    /// for what runs outside of a query.
    pub fn with_defaults() -> Arc<Self> {
        Self::new(
            BufferPool::new(default_memory_limit()),
            Some(PathBuf::from(".tmp")),
            None,
        )
    }

    /// `memory_limit`
    pub fn limit(&self) -> usize {
        self.pool.max_memory()
    }

    /// The instance's pool.
    pub fn pool(&self) -> &Arc<BufferPool> {
        &self.pool
    }

    /// Takes `bytes` of `tag` from the pool, if operators together stay within their part of the limit
    /// (`MAXIMUM_MEMORY_LIMIT_RATIO`) once the cached blocks that nobody holds are evicted.
    pub fn try_reserve(&self, tag: MemoryTag, bytes: usize) -> bool {
        let limit = (self.pool.max_memory() as f64 * MAXIMUM_MEMORY_LIMIT_RATIO) as usize;
        if !self.pool.try_reserve_within(tag, bytes, limit) {
            return false;
        }
        self.held[tag.index()].fetch_add(bytes, Ordering::Relaxed);
        true
    }

    /// Takes `bytes` of `tag` from the pool, evicting cached blocks for room; false, with nothing taken, if there is
    /// none.
    fn try_reserve_all(&self, tag: MemoryTag, bytes: usize) -> bool {
        let taken = self.pool.try_reserve(tag, bytes);
        if taken {
            self.held[tag.index()].fetch_add(bytes, Ordering::Relaxed);
        }
        taken
    }

    /// Takes `bytes` of `tag` from the pool, evicting cached blocks for room, or fails with C++'s out-of-memory
    /// error: for what an operator has to hold and cannot spill. C++ allocates such memory in blocks of
    /// `DEFAULT_BLOCK_ALLOC_SIZE` through the buffer manager (`EvictBlocksOrThrow`), and so does the error.
    pub fn reserve(&self, tag: MemoryTag, bytes: usize) -> Result<()> {
        self.reserve_beside(tag, bytes, 0)
    }

    /// [`Self::reserve`] for an operator that holds `own` bytes that count as spillable but that it can't spill now.
    ///
    /// Where C++ would evict blocks of the query's other operators that can spill, those hold their memory here. So
    /// the pool may pass the limit by what they hold: it then refuses them more, and they spill and give room back as
    /// their next rows come in. What can't spill stays within the limit by itself.
    fn reserve_beside(&self, tag: MemoryTag, bytes: usize, own: usize) -> Result<()> {
        if self.try_reserve_all(tag, bytes) {
            return Ok(());
        }
        if self.directory.is_some() && self.max_temp_size != Some(0) {
            let others = self.spillable.load(Ordering::Relaxed).saturating_sub(own);
            let limit = self.pool.max_memory().saturating_add(others);
            if others > 0 && self.pool.try_reserve_within(tag, bytes, limit) {
                self.held[tag.index()].fetch_add(bytes, Ordering::Relaxed);
                return Ok(());
            }
        }
        let block = bytes.clamp(1, DEFAULT_BLOCK_ALLOC_SIZE as usize);
        Err(self.pool.out_of_memory(&format!(
            "could not allocate block of size {}",
            bytes_to_human_readable(block as u64)
        )))
    }

    /// Memory of `tag` that grows through [`Held::grow`] or [`Held::set`], from the pool or C++'s out-of-memory error,
    /// and goes back when it is dropped.
    pub fn held(self: &Arc<Self>, tag: MemoryTag) -> Held {
        Held {
            memory: self.clone(),
            tag,
            bytes: 0,
        }
    }

    /// Gives back what [`Self::try_reserve`] took.
    pub fn release(&self, tag: MemoryTag, bytes: usize) {
        let mut released = 0;
        let _ = self.held[tag.index()].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
            released = bytes.min(held);
            Some(held - released)
        });
        self.pool.release(tag, released);
    }

    /// A new file to spill data of `tag` to.
    pub fn spill_file(self: &Arc<Self>, tag: MemoryTag) -> Result<SpillFile> {
        // without a temporary directory nothing is offloaded, and the memory asked for is refused
        // (`BlockHandle::CanUnload`, then `EvictBlocksOrThrow` with `InMemoryWarning`)
        let Some(directory) = &self.directory else {
            return Err(Error::new(
                ErrorKind::OutOfMemory,
                format!(
                    "could not spill data to disk ({}/{} used)\nDatabase is launched in in-memory mode and no \
                     temporary directory is specified.\nUnused blocks cannot be offloaded to disk.\n\nLaunch the \
                     database with a persistent storage back-end\nOr set SET temp_directory='/path/to/tmp.tmp'",
                    format_bytes(self.pool.used_memory() as u64),
                    format_bytes(self.limit() as u64)
                ),
            ));
        };
        {
            let mut made = self.made_directory.lock();
            if !directory.exists() {
                std::fs::create_dir_all(directory).map_err(|e| {
                    Error::new(
                        ErrorKind::Io,
                        format!(
                            "Failed to create the temporary directory \"{}\": {e}",
                            directory.display()
                        ),
                    )
                })?;
                *made = true;
            }
        }
        let (mut path, mut created) = create_spill_file(directory);
        // another query that made the directory may have removed it, empty, since: once more, with it made again
        if created
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            (path, created) = match std::fs::create_dir_all(directory) {
                Ok(()) => create_spill_file(directory),
                Err(error) => (path, Err(error)),
            };
        }
        let file = created.map_err(|e| {
            Error::new(
                ErrorKind::Io,
                format!("Failed to create the temporary file \"{}\": {e}", path.display()),
            )
        })?;
        let encryption = if self.encrypt_files.load(Ordering::Relaxed) {
            Some(crate::storage::encryption::temp_key()?)
        } else {
            None
        };
        Ok(SpillFile {
            memory: Arc::clone(self),
            tag,
            path,
            writer: Some(SpillWriter::new(file)),
            parked: false,
            chunks: 0,
            bytes: 0,
            encryption,
        })
    }

    fn add_temp_bytes(&self, bytes: u64) -> Result<()> {
        let total = self.temp_size.fetch_add(bytes, Ordering::Relaxed) + bytes;
        match self.max_temp_size {
            Some(max) if total > max => Err(Error::new(
                ErrorKind::OutOfMemory,
                format!(
                    "failed to offload data block of size {} ({}/{} used).\nThis limit was set by the \
                     'max_temp_directory_size' setting.\nYou can adjust this setting, by using (for example) PRAGMA \
                     max_temp_directory_size='10GiB'",
                    format_bytes(bytes),
                    format_bytes(total - bytes),
                    format_bytes(max)
                ),
            )),
            _ => Ok(()),
        }
    }
}

/// What a query holds of the pool for data that cannot spill and that lives for a while (the build side of a
/// spilled partition of a join), given back when it is dropped.
#[derive(Debug)]
pub struct Held {
    memory: Arc<QueryMemory>,
    tag: MemoryTag,
    bytes: usize,
}

impl Held {
    /// `bytes` more, if the pool has room for them.
    pub fn try_grow(&mut self, bytes: usize) -> bool {
        let taken = self.memory.try_reserve_all(self.tag, bytes);
        if taken {
            self.bytes += bytes;
        }
        taken
    }

    /// `bytes` more, if operators have room for them beside the blocks that scans pin ([`QueryMemory::try_reserve`]).
    pub fn try_grow_beside_blocks(&mut self, bytes: usize) -> bool {
        let taken = self.memory.try_reserve(self.tag, bytes);
        if taken {
            self.bytes += bytes;
        }
        taken
    }

    /// `bytes` more, if what is in use then stays below half of the limit once cached blocks are evicted: for what can go to
    /// a file as well, so that the rest is left for what can't.
    pub fn try_grow_to_half(&mut self, bytes: usize) -> bool {
        let limit = self.memory.limit() / 2;
        let taken = self.memory.pool.try_reserve_within(self.tag, bytes, limit);
        if taken {
            self.memory.held[self.tag.index()].fetch_add(bytes, Ordering::Relaxed);
            self.bytes += bytes;
        }
        taken
    }

    /// `bytes` more for `operator`, which has no other way than to hold them, or the out-of-memory error
    /// ([`QueryMemory::reserve_beside`] what the operator holds already).
    pub fn grow(&mut self, bytes: usize, operator: &OperatorMemory) -> Result<()> {
        let own = operator.inner.lock().spillable;
        self.memory.reserve_beside(self.tag, bytes, own)?;
        self.bytes += bytes;
        Ok(())
    }

    /// Holds `bytes` in all: what it grows by from the pool, evicting cached blocks for room, or C++'s
    /// out-of-memory error after `what` ("could not allocate block of size 30.5 MiB"); what it shrinks by back.
    /// For a reader's buffers, which C++ allocates through the buffer manager (`EvictBlocksOrThrow`).
    pub fn set(&mut self, bytes: usize, what: impl FnOnce() -> String) -> Result<()> {
        if bytes <= self.bytes {
            self.memory.release(self.tag, self.bytes - bytes);
        } else {
            let more = bytes - self.bytes;
            if !self.memory.pool.try_reserve(self.tag, more) {
                // C++ evicts blocks of operators that spill for them: here those operators hold their memory, but
                // the pool, now past the limit by these bytes, refuses them more, and they spill what comes
                if self.memory.spillable.load(Ordering::Relaxed) < more {
                    return Err(self.memory.pool.out_of_memory(&what()));
                }
                self.memory.pool.account(self.tag, more);
            }
            self.memory.held[self.tag.index()].fetch_add(more, Ordering::Relaxed);
        }
        self.bytes = bytes;
        Ok(())
    }

    /// What it holds.
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// `could not allocate block of size …`: the error C++ gives when the buffer manager has no room for a block of
/// `bytes` (a CSV buffer).
pub fn block_error(bytes: usize) -> String {
    format!(
        "could not allocate block of size {}",
        bytes_to_human_readable(bytes as u64)
    )
}

/// `failed to allocate data of size …`: the error C++ gives when its buffer allocator has no room for `bytes` (what
/// the Parquet reader reads and decompresses).
pub fn data_error(bytes: usize) -> String {
    format!(
        "failed to allocate data of size {}",
        bytes_to_human_readable(bytes as u64)
    )
}

impl Drop for Held {
    fn drop(&mut self) {
        self.memory.release(self.tag, self.bytes);
    }
}

/// What an operator that keeps rows in memory and cannot spill them (a materialized CTE, a UNION's or ORDER BY's
/// buffer, a result that cannot go to a file) holds of the memory limit: C++ keeps those rows in blocks of the
/// buffer manager, which the pool counts and can write to a temporary file. Here they are an [`Offloadable`]: counted
/// while the pool has room for them, offloaded past that, and never the reason a query fails. Taken as rows come in, given back with
/// the operator, or when its rows are gone ([`Self::clear`]).
#[derive(Debug)]
pub struct Buffered {
    tag: MemoryTag,
    memory: Mutex<Option<Offloadable>>,
}

/// What a thread counts ahead of its next rows within `limit`: little next to it, for each of many threads too.
pub fn step_ahead(limit: usize) -> usize {
    (limit / 64).min(1 << 20)
}

impl Buffered {
    pub fn new(tag: MemoryTag) -> Self {
        Self {
            tag,
            memory: Mutex::new(None),
        }
    }

    /// `bytes` more.
    pub fn add(&self, bytes: usize) {
        let mut memory = self.memory.lock();
        let memory = memory.get_or_insert_with(|| Offloadable::new(current().pool().clone(), self.tag));
        let limit = memory.operators_limit();
        memory.set(memory.bytes() + bytes, limit);
    }

    /// `bytes` more, and some ahead for what a thread adds next, so that the threads don't each wait for the others at
    /// every chunk: how much ahead ([`step_ahead`]).
    pub fn add_ahead(&self, bytes: usize) -> usize {
        let mut memory = self.memory.lock();
        let memory = memory.get_or_insert_with(|| Offloadable::new(current().pool().clone(), self.tag));
        let limit = memory.operators_limit();
        let ahead = step_ahead(limit);
        memory.set(memory.bytes() + bytes + ahead, limit);
        ahead
    }

    /// What is left of [`Self::add_ahead`] goes back.
    pub fn give_back(&self, bytes: usize) {
        if let Some(memory) = self.memory.lock().as_mut().filter(|_| bytes > 0) {
            let limit = memory.operators_limit();
            memory.set(memory.bytes().saturating_sub(bytes), limit);
        }
    }

    /// `bytes` in all, whatever it was before.
    pub fn set(&self, bytes: usize) {
        self.clear();
        self.add(bytes);
    }

    /// [`Self::add`] what `chunk` takes.
    pub fn add_chunk(&self, chunk: &DataChunk) {
        self.add(estimated_bytes(chunk));
    }

    /// The rows are gone: what they held goes back.
    pub fn clear(&self) {
        self.memory.lock().take();
    }

    /// What it holds now, in memory or offloaded.
    pub fn bytes(&self) -> usize {
        self.memory.lock().as_ref().map_or(0, Offloadable::bytes)
    }
}

/// The memory of one operator that can spill (a hash join's build, an aggregate's groups, a sort's rows), shared
/// by the threads that sink into it. Its [`TemporaryMemoryState`] gets the operator its part of the limit among all
/// operators that run at once, of all queries; the operator keeps rows in memory while it stays within that part
/// and the pool has room for them, and spills otherwise.
#[derive(Debug)]
pub struct OperatorMemory {
    tag: MemoryTag,
    inner: SleepingMutex<OperatorMemoryInner>,
}

#[derive(Debug, Default)]
struct OperatorMemoryInner {
    /// the query the operator took memory from, which it goes back to
    query: Option<Arc<QueryMemory>>,
    /// registered when the operator first holds something
    state: Option<TemporaryMemoryState>,
    /// what it holds in memory now
    held: usize,
    /// of `held`, what it took as an operator that spills, which it could have spilled
    spillable: usize,
    /// what it was given in all, also what went to files since: what it would hold if nothing spilled
    seen: usize,
    /// it takes no more ([`OperatorMemory::take_no_more`])
    full: bool,
}

impl OperatorMemory {
    pub fn new(tag: MemoryTag) -> Self {
        Self {
            tag,
            inner: SleepingMutex::default(),
        }
    }

    pub fn tag(&self) -> MemoryTag {
        self.tag
    }

    /// The operator is about to hold `bytes` more: true if it may, and they are taken from the pool; false if it
    /// should spill instead (over its reservation, or no room in the pool).
    pub fn try_grow(&self, bytes: usize) -> bool {
        self.try_grow_ahead(bytes, 0).is_some()
    }

    /// [`Self::try_grow`] that also takes `ahead` bytes for what comes next where there is room for them, so that the
    /// threads of an operator don't each wait for the others at every chunk: what it took, `bytes + ahead` or `bytes`.
    pub fn try_grow_ahead(&self, bytes: usize, ahead: usize) -> Option<usize> {
        self.take(bytes, ahead, true)
    }

    /// [`Self::try_grow_ahead`] of memory that the operator can spill, or can't.
    fn take(&self, bytes: usize, ahead: usize, spillable: bool) -> Option<usize> {
        let mut inner = self.inner.lock();
        let inner = &mut *inner;
        if inner.full {
            return None;
        }
        let memory = Arc::clone(inner.query.get_or_insert_with(current));
        let pool = memory.pool();
        let context = pool.temporary_memory_context(memory.threads());
        let state = inner
            .state
            .get_or_insert_with(|| pool.temporary_memory().register(&context));
        let seen = inner.seen;
        let both = bytes.saturating_add(ahead);
        let forced = memory.forces_spill();
        for take in [both, bytes] {
            inner.seen = seen.saturating_add(take);
            let wanted = inner.held.saturating_add(take);
            if forced && wanted > FORCED_SPILL_BYTES {
                if ahead == 0 {
                    break;
                }
                continue;
            }
            // `SetRemainingSizeAndUpdateReservation` when the reservation no longer covers it
            if wanted > state.reservation() {
                state.set_remaining_size_and_update_reservation(&context, inner.seen.max(wanted));
            }
            if wanted <= state.reservation() && memory.try_reserve(self.tag, take) {
                inner.held = wanted;
                if spillable {
                    inner.spillable += take;
                    memory.spillable.fetch_add(take, Ordering::Relaxed);
                }
                return Some(take);
            }
            if ahead == 0 {
                break;
            }
        }
        None
    }

    /// The operator is about to hold `bytes` more that it cannot spill: they are taken from the pool, past its part
    /// of the limit if need be, or the query fails with C++'s out-of-memory error ([`QueryMemory::reserve_beside`]
    /// what the operator holds already).
    pub fn grow(&self, bytes: usize) -> Result<()> {
        if self.take(bytes, 0, false).is_some() {
            return Ok(());
        }
        let mut inner = self.inner.lock();
        let own = inner.spillable;
        let memory = inner.query.get_or_insert_with(current);
        memory.reserve_beside(self.tag, bytes, own)?;
        inner.held += bytes;
        Ok(())
    }

    /// After [`Self::try_grow`] said no, for an operator that can spill but has too little for it to pay: `bytes` more
    /// past its part of the limit, if the pool has room for them. If not, it should spill after all.
    pub fn try_hold(&self, bytes: usize) -> bool {
        let mut inner = self.inner.lock();
        let inner = &mut *inner;
        let memory = inner.query.get_or_insert_with(current);
        if !memory.try_reserve_all(self.tag, bytes) {
            return false;
        }
        memory.spillable.fetch_add(bytes, Ordering::Relaxed);
        inner.held += bytes;
        inner.spillable += bytes;
        true
    }

    /// The operator let go of `bytes` (they went to a file, or it is done with them).
    pub fn release(&self, bytes: usize) {
        let mut inner = self.inner.lock();
        let released = bytes.min(inner.held);
        inner.held -= released;
        let memory = inner.query.clone().unwrap_or_else(current);
        let spillable = released.min(inner.spillable);
        inner.spillable -= spillable;
        memory.spillable.fetch_sub(spillable, Ordering::Relaxed);
        memory.release(self.tag, released);
    }

    /// The operator hands its rows on to another and keeps no more itself: its part of the limit goes to the others now,
    /// and what it still holds as it lets go of it. [`Self::try_grow`] says no from here on, until [`Self::finish`].
    pub fn take_no_more(&self) {
        let mut inner = self.inner.lock();
        inner.full = true;
        inner.state = None;
        inner.seen = 0;
    }

    /// The operator is done: what it holds goes back, and its part of the limit goes to the others.
    pub fn finish(&self) {
        let mut inner = self.inner.lock();
        let held = std::mem::take(&mut inner.held);
        let memory = inner.query.clone().unwrap_or_else(current);
        memory
            .spillable
            .fetch_sub(std::mem::take(&mut inner.spillable), Ordering::Relaxed);
        memory.release(self.tag, held);
        inner.state = None;
        inner.seen = 0;
        inner.full = false;
    }

    /// What it holds in memory now.
    pub fn held(&self) -> usize {
        self.inner.lock().held
    }
}

/// What an operator still holds goes back to its query when the operator goes: a plan that runs again, as the
/// recursive part of a recursive CTE does each round, would otherwise hold the memory of every run until the query
/// ends.
impl Drop for OperatorMemory {
    fn drop(&mut self) {
        let tag = self.tag;
        let inner = self.inner.get_mut();
        if let Some(memory) = &inner.query {
            memory
                .spillable
                .fetch_sub(std::mem::take(&mut inner.spillable), Ordering::Relaxed);
            memory.release(tag, std::mem::take(&mut inner.held));
        }
    }
}

impl Drop for QueryMemory {
    fn drop(&mut self) {
        // what operators did not give back, on an error say, goes back with the query
        for tag in MemoryTag::ALL {
            self.pool.release(tag, *self.held[tag.index()].get_mut());
        }
        // only when it is empty: another query may be using it
        if *self.made_directory.get_mut()
            && let Some(directory) = &self.directory
        {
            let _ = std::fs::remove_dir(directory);
        }
    }
}

/// Deletes the spill files in `directory` of processes that have ended, and says how many it deleted. Their names
/// say whose they are ([`SpillOwner`]); a process that was killed, by the system when it ran out of memory say, left
/// them, as only a file's owner removes it when done with it. The files of this process and of any that may still run
/// are kept: also those of another container or machine, whose processes this one cannot see, and those of versions up
/// to 0.2.1, which don't say where they are from. So is any other file. Where it cannot tell whether a process runs
/// (not on Unix), it deletes nothing.
pub fn remove_stale_spill_files(directory: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let owner = entry.file_name().to_str().and_then(SpillOwner::of_file);
        if owner.is_some_and(|owner| owner.ended()) && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// [`remove_stale_spill_files`], the first time this process uses `directory`.
fn remove_stale_spill_files_once(directory: &Path) {
    static CLEANED: std::sync::OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = std::sync::OnceLock::new();
    let key = std::path::absolute(directory).unwrap_or_else(|_| directory.to_path_buf());
    if CLEANED.get_or_init(Default::default).lock().insert(key) {
        remove_stale_spill_files(directory);
    }
}

/// Whether process `pid` is running: a signal 0 to it finds it, or finds it is another user's.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw) else {
        return true;
    };
    !matches!(rustix::process::test_kill_process(pid), Err(rustix::io::Errno::SRCH))
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    true
}

/// Microseconds since the epoch.
pub fn now_micros() -> i64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    elapsed.as_micros() as i64
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<QueryMemory>>> = const { RefCell::new(None) };
}

/// The memory of the query this thread runs.
pub fn current() -> Arc<QueryMemory> {
    CURRENT.with(|current| Arc::clone(current.borrow_mut().get_or_insert_with(QueryMemory::with_defaults)))
}

/// Runs `f` with `memory` as this thread's [`current`].
pub fn with_memory<T>(memory: Arc<QueryMemory>, f: impl FnOnce() -> T) -> T {
    let previous = CURRENT.with(|current| current.replace(Some(memory)));
    struct Restore(Option<Arc<QueryMemory>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT.with(|current| *current.borrow_mut() = previous);
        }
    }
    let _restore = Restore(previous);
    f()
}

/// Runs `f` with `threads` threads for what it does on this thread's [`current`]: the planning of a query, which comes
/// before the query has memory of its own.
pub fn with_threads<T>(threads: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Arc<QueryMemory>, usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            self.0.set_threads(self.1);
        }
    }
    let memory = current();
    let _restore = Restore(Arc::clone(&memory), memory.threads());
    memory.set_threads(threads);
    f()
}

/// Runs `f` with `mode` as the `gpu` of this thread's [`current`], and `threads` threads, as [`with_threads`]: how many the
/// CPU has tells whether the GPU is faster. `limit` is the `memory_limit` the query will have.
pub fn with_gpu<T>(mode: GpuMode, threads: usize, limit: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Arc<QueryMemory>, GpuMode, usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            self.0.set_gpu(self.1);
            self.0.planned_limit.store(self.2, Ordering::Relaxed);
        }
    }
    let memory = current();
    let _restore = Restore(Arc::clone(&memory), memory.gpu(), memory.planned_limit());
    memory.set_gpu(mode);
    memory.planned_limit.store(limit, Ordering::Relaxed);
    with_threads(threads, f)
}

/// Chunks written one after another to a temporary file, and read back in that order.
#[derive(Debug)]
pub struct SpillFile {
    memory: Arc<QueryMemory>,
    /// what the data is, for `pintaildb_memory()`'s temporary_storage_bytes
    tag: MemoryTag,
    path: PathBuf,
    writer: Option<SpillWriter>,
    /// the writer was closed between writes ([`Self::park`]): the next write opens the file again
    parked: bool,
    chunks: usize,
    bytes: u64,
    /// of `temp_file_encryption`: each chunk is encrypted, with its nonce and tag (`EncryptTemporaryBuffer`)
    encryption: Option<&'static crate::storage::encryption::FileEncryption>,
}

impl SpillFile {
    fn io_error(&self, e: std::io::Error) -> Error {
        Error::new(
            ErrorKind::Io,
            format!("Failed to write the temporary file \"{}\": {e}", self.path.display()),
        )
    }

    pub fn write(&mut self, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.write_serialized(serialize_chunk(chunk)?)
    }

    /// [`Self::write`] of a chunk [`serialize_chunk`] made, which can be done before the file is at hand.
    pub fn write_serialized(&mut self, mut bytes: Vec<u8>) -> Result<()> {
        if let Some(encryption) = self.encryption {
            bytes = encryption.encrypt_log_entry(crate::storage::checksum::checksum(&bytes), &bytes)?;
        }
        self.memory.add_temp_bytes(bytes.len() as u64 + 8)?;
        if self.parked {
            let file = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.path)
                .map_err(|e| self.io_error(e))?;
            self.writer = Some(SpillWriter::new(file));
            self.parked = false;
        }
        let writer = self
            .writer
            .as_mut()
            .expect("a spill file that is being read takes no writes");
        let result = writer
            .write_all(&(bytes.len() as u64).to_le_bytes())
            .and_then(|()| writer.write_all(&bytes));
        result.map_err(|e| self.io_error(e))?;
        self.chunks += 1;
        self.bytes += bytes.len() as u64 + 8;
        self.memory.pool.add_evicted(self.tag, bytes.len() as u64 + 8);
        Ok(())
    }

    /// Closes the file between writes, so that it holds no file descriptor until the next write opens it again: for
    /// files written a chunk at a time while many are, such as the partitions of a spill on each thread.
    pub fn park(&mut self) -> Result<()> {
        if let Some(writer) = self.writer.take() {
            writer.finish().map_err(|e| self.io_error(e))?;
            self.parked = true;
        }
        Ok(())
    }

    /// Whether no writer has it open.
    #[cfg(test)]
    pub fn is_closed(&self) -> bool {
        self.writer.is_none()
    }

    /// How many chunks went in.
    pub fn chunk_count(&self) -> usize {
        self.chunks
    }

    pub fn is_empty(&self) -> bool {
        self.chunks == 0
    }

    /// Where the next chunk goes in the file: what [`StoredFile::read_at`] reads it at.
    pub fn position(&self) -> u64 {
        self.bytes
    }

    /// Ends the writing: the chunks can be read at their positions from now on.
    pub fn into_stored(mut self) -> Result<StoredFile> {
        if let Some(writer) = self.writer.take() {
            writer.finish().map_err(|e| self.io_error(e))?;
        }
        Ok(StoredFile { file: self })
    }

    /// Ends the writing, for threads that read the chunks at their positions at the same time.
    pub fn into_shared(mut self) -> Result<SharedFile> {
        if let Some(writer) = self.writer.take() {
            writer.finish().map_err(|e| self.io_error(e))?;
        }
        let handle = File::open(&self.path).map_err(|e| self.read_error(e))?;
        Ok(SharedFile { file: self, handle })
    }

    fn read_error(&self, e: std::io::Error) -> Error {
        Error::new(
            ErrorKind::Io,
            format!("Failed to read the temporary file \"{}\": {e}", self.path.display()),
        )
    }

    /// Reads the chunk that `reader` stands at: its length, then its bytes, decrypted if they were encrypted.
    fn read_record(&self, reader: &mut impl Read) -> Result<DataChunk> {
        self.decoded(self.read_bytes(reader)?)
    }

    /// The bytes of the chunk that `reader` stands at, for [`Self::decoded`].
    fn read_bytes(&self, reader: &mut impl Read) -> Result<Vec<u8>> {
        let length = self.read_length(reader)?;
        self.read_rest(reader, length)
    }

    /// How many bytes the chunk that `reader` stands at has, which come next.
    fn read_length(&self, reader: &mut impl Read) -> Result<usize> {
        let mut length = [0; 8];
        reader.read_exact(&mut length).map_err(|e| self.read_error(e))?;
        Ok(u64::from_le_bytes(length) as usize)
    }

    fn read_rest(&self, reader: &mut impl Read, length: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).map_err(|e| self.read_error(e))?;
        Ok(bytes)
    }

    /// The chunk of `bytes` as the file has them, decrypted if they were encrypted.
    fn decoded(&self, bytes: Vec<u8>) -> Result<DataChunk> {
        let bytes = match self.encryption {
            Some(encryption) => {
                let (stored, bytes) = encryption.decrypt_log_entry(&bytes)?;
                if stored != crate::storage::checksum::checksum(&bytes) {
                    return Err(Error::new(
                        ErrorKind::DataCorruption,
                        format!("Corrupt temporary file \"{}\"", self.path.display()),
                    ));
                }
                bytes
            }
            None => bytes,
        };
        deserialize_chunk(&bytes)
    }

    /// Reads the chunks back. The file goes away with the reader.
    pub fn into_reader(mut self) -> Result<SpillReader> {
        if let Some(writer) = self.writer.take() {
            writer.finish().map_err(|e| self.io_error(e))?;
        }
        let file = File::open(&self.path).map_err(|e| self.io_error(e))?;
        Ok(SpillReader {
            reader: BufReader::new(file),
            left: self.chunks,
            file: self,
        })
    }
}

impl SpillFile {
    /// [`Self::into_reader`] for threads that take the chunks one after another.
    pub fn into_queue(self) -> Result<ChunkQueue> {
        let SpillReader { file, reader, left } = self.into_reader()?;
        Ok(ChunkQueue {
            room: file.memory.limit() / QUEUE_SHARE,
            file,
            chunks: left,
            state: Mutex::new(QueueState {
                reader,
                index: 0,
                length: None,
                reading: 0,
            }),
            read: Condvar::new(),
        })
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        self.writer = None;
        let _ = std::fs::remove_file(&self.path);
        self.memory.pool.remove_evicted(self.tag, self.bytes);
        self.memory.temp_size.fetch_sub(
            self.bytes.min(self.memory.temp_size.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
    }
}

/// Reads the chunks of a [`SpillFile`] in order.
#[derive(Debug)]
pub struct SpillReader {
    file: SpillFile,
    reader: BufReader<File>,
    left: usize,
}

impl SpillReader {
    pub fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        if self.left == 0 {
            return Ok(None);
        }
        let chunk = self.file.read_record(&mut self.reader)?;
        self.left -= 1;
        Ok(Some(chunk))
    }
}

/// What of the memory limit the bytes of chunks may take that threads read from a [`ChunkQueue`] at once: a part of it.
const QUEUE_SHARE: usize = 64;

/// Gives the chunks of a [`SpillFile`] to any number of threads, each chunk to one of them.
#[derive(Debug)]
pub struct ChunkQueue {
    file: SpillFile,
    chunks: usize,
    /// how many bytes may be read at once, unless one chunk has more
    room: usize,
    state: Mutex<QueueState>,
    /// a chunk was made of its bytes
    read: Condvar,
}

#[derive(Debug)]
struct QueueState {
    reader: BufReader<File>,
    /// how many chunks were taken
    index: usize,
    /// of the next chunk, once it is read
    length: Option<usize>,
    /// how many bytes threads have that they still make chunks of
    reading: usize,
}

impl ChunkQueue {
    /// The next chunk, and how many were written before it. Threads wait for one another while its bytes are read, and
    /// while there is no room for them. After an error in reading them, no thread gets another chunk.
    pub fn next_chunk(&self) -> Result<Option<(usize, DataChunk)>> {
        /// Gives the room back, also after an error.
        struct Reading<'a>(&'a ChunkQueue, usize);
        impl Drop for Reading<'_> {
            fn drop(&mut self) {
                self.0.state.lock().reading -= self.1;
                self.0.read.notify_all();
            }
        }
        let mut state = self.state.lock();
        let length = loop {
            if state.index == self.chunks {
                return Ok(None);
            }
            let length = match state.length {
                Some(length) => length,
                None => {
                    let length = self.file.read_length(&mut state.reader);
                    let length = length.inspect_err(|_| state.index = self.chunks)?;
                    *state.length.insert(length)
                }
            };
            if state.reading == 0 || state.reading + length <= self.room {
                break length;
            }
            self.read.wait(&mut state);
        };
        // the reader may stand inside a chunk after an error, where the next thread would take any bytes for a length
        let bytes = self.file.read_rest(&mut state.reader, length);
        let bytes = bytes.inspect_err(|_| state.index = self.chunks)?;
        let index = state.index;
        state.index += 1;
        state.length = None;
        state.reading += length;
        drop(state);
        let _reading = Reading(self, length);
        Ok(Some((index, self.file.decoded(bytes)?)))
    }
}

/// A [`SpillFile`] that is done being written, whose chunks are read at their positions
/// ([`SpillFile::position`]), in any order and as often as wanted. The file goes away with it.
#[derive(Debug)]
pub struct StoredFile {
    file: SpillFile,
}

impl StoredFile {
    /// A reader of the file for [`Self::read_at`].
    pub fn reader(&self) -> Result<StoredReader> {
        let file = File::open(&self.file.path).map_err(|e| self.file.read_error(e))?;
        Ok(StoredReader {
            reader: BufReader::new(file),
            position: 0,
        })
    }

    /// The chunk written at `position`, through `reader`, which reads on from there without a seek.
    pub fn read_at(&self, reader: &mut StoredReader, position: u64) -> Result<DataChunk> {
        if reader.position != position {
            reader
                .reader
                .seek(SeekFrom::Start(position))
                .map_err(|e| self.file.read_error(e))?;
            reader.position = position;
        }
        let mut counted = CountingReader {
            inner: &mut reader.reader,
            read: 0,
        };
        let chunk = self.file.read_record(&mut counted);
        reader.position += counted.read;
        if chunk.is_err() {
            // where the reader stands is unknown now
            reader.position = u64::MAX;
        }
        chunk
    }
}

/// A [`SpillFile`] that is done being written and stays open once, for any number of threads that read its chunks at
/// their positions ([`SpillFile::position`]) at the same time. The file goes away with it.
#[derive(Debug)]
pub struct SharedFile {
    file: SpillFile,
    handle: File,
}

impl SharedFile {
    /// The chunk written at `position`; the next one was written at `end`.
    pub fn read_at(&self, position: u64, end: u64) -> Result<DataChunk> {
        let mut bytes = vec![0; (end - position) as usize - 8];
        read_exact_at(&self.handle, &mut bytes, position + 8).map_err(|e| self.file.read_error(e))?;
        self.file.decoded(bytes)
    }
}

/// Reads all of `buffer` at `position`, not where the file stands: threads can do so at once.
#[cfg(unix)]
fn read_exact_at(file: &File, buffer: &mut [u8], position: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, position)
}

/// As in `LocalFileSystem`: a WASM build has one thread, so nothing else moves the file's position meanwhile.
#[cfg(not(any(unix, windows)))]
fn read_exact_at(mut file: &File, buffer: &mut [u8], position: u64) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(position))?;
    file.read_exact(buffer)
}

#[cfg(windows)]
fn read_exact_at(file: &File, buffer: &mut [u8], position: u64) -> std::io::Result<()> {
    let mut done = 0;
    while done < buffer.len() {
        match std::os::windows::fs::FileExt::seek_read(file, &mut buffer[done..], position + done as u64) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => done += read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads a [`StoredFile`], remembering where it stands.
#[derive(Debug)]
pub struct StoredReader {
    reader: BufReader<File>,
    position: u64,
}

/// Counts the bytes read through it.
struct CountingReader<'a, R> {
    inner: &'a mut R,
    read: u64,
}

impl<R: Read> Read for CountingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

/// What the rows of a partition take at most before they are written, though they don't fill a vector: long texts would
/// take hundreds of MB in all partitions.
const MOST_GATHERED_BYTES: usize = 256 << 10;

/// Files for the partitions of spilled rows. The rows of a partition gather until they fill a
/// vector, so that a file gets whole chunks, or take [`MOST_GATHERED_BYTES`].
#[derive(Debug)]
pub struct PartitionedSpill {
    partitions: Vec<Mutex<PartitionWriter>>,
    tag: MemoryTag,
}

#[derive(Debug, Default)]
struct PartitionWriter {
    file: Option<SpillFile>,
    rows: Option<ColumnDataCollection>,
    /// about what `rows` take
    bytes: usize,
}

impl PartitionWriter {
    fn flush(&mut self, tag: MemoryTag) -> Result<()> {
        self.bytes = 0;
        let Some(rows) = self.rows.take() else {
            return Ok(());
        };
        if self.file.is_none() {
            self.file = Some(current().spill_file(tag)?);
        }
        let file = self.file.as_mut().expect("just made");
        for chunk in rows.chunks() {
            file.write(chunk)?;
        }
        // the file waits to be read, maybe among many: it holds no file descriptor meanwhile
        file.park()
    }
}

impl PartitionedSpill {
    /// Files for `partitions` partitions of data of `tag`.
    pub fn new(partitions: usize, tag: MemoryTag) -> Self {
        Self {
            partitions: (0..partitions).map(|_| Mutex::default()).collect(),
            tag,
        }
    }

    /// Adds the rows of `chunk` to `partition`. Rows that fill a vector are serialized by the thread that filled it
    /// while the others go on adding to the partition, which is held again only to write the bytes.
    pub fn write(&self, partition: usize, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let bytes = estimated_bytes(chunk);
        let full = {
            let mut writer = self.partitions[partition].lock();
            writer.bytes += bytes;
            let enough = writer.bytes >= MOST_GATHERED_BYTES;
            let rows = writer
                .rows
                .get_or_insert_with(|| ColumnDataCollection::new(chunk.types().to_vec()));
            rows.append(chunk);
            match enough || rows.len() >= STANDARD_VECTOR_SIZE {
                true => {
                    writer.bytes = 0;
                    writer.rows.take()
                }
                false => None,
            }
        };
        let Some(rows) = full else {
            return Ok(());
        };
        let serialized = rows
            .chunks()
            .filter(|chunk| !chunk.is_empty())
            .map(serialize_chunk)
            .collect::<Result<Vec<_>>>()?;
        drop(rows);
        let mut writer = self.partitions[partition].lock();
        if writer.file.is_none() {
            writer.file = Some(current().spill_file(self.tag)?);
        }
        let file = writer.file.as_mut().expect("just made");
        for bytes in serialized {
            file.write_serialized(bytes)?;
        }
        match too_many_open_spill_writers() {
            true => file.park(),
            false => Ok(()),
        }
    }

    /// Whether any rows went to `partition`, which then has a file once they are taken ([`Self::take`]).
    pub fn has_rows(&self, partition: usize) -> bool {
        let writer = self.partitions[partition].lock();
        writer.file.is_some() || writer.rows.is_some()
    }

    /// The files that rows went to, by partition.
    pub fn take(&self) -> Result<Vec<Option<SpillFile>>> {
        self.partitions
            .iter()
            .map(|writer| {
                let mut writer = writer.lock();
                writer.flush(self.tag)?;
                Ok(writer.file.take())
            })
            .collect()
    }
}

/// Roughly how many bytes `chunk` holds: its fixed-size values, its strings, and a guess for each
/// row of a nested column.
pub fn estimated_bytes(chunk: &DataChunk) -> usize {
    let count = chunk.len();
    chunk
        .columns()
        .iter()
        .map(|column| {
            let ty: &LogicalType = column.logical_type();
            match ty.physical_type() {
                PhysicalType::Varchar => {
                    let mut flat = column.clone();
                    flat.flatten(count);
                    let strings = flat.data::<StringT>();
                    let heap: usize = strings
                        .iter()
                        .take(count)
                        .map(|s| s.len())
                        .filter(|&len| len > StringT::INLINE_LENGTH)
                        .sum();
                    count * std::mem::size_of::<StringT>() + heap
                }
                PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => count * 64,
                physical => count * physical.size().max(1),
            }
        })
        .sum::<usize>()
        + count / 8
}

/// The machine's memory, if it can be found (`FileSystem::GetAvailableMemory`).
pub fn physical_memory() -> Option<u64> {
    #[cfg(unix)]
    {
        // SAFETY: sysconf only reads the configuration value it is asked for
        let (pages, page_size) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
        if pages > 0 && page_size > 0 {
            return Some(pages as u64 * page_size as u64);
        }
    }
    None
}

/// `DBConfig::SetDefaultMaxMemory`: 80% of the machine's memory, or no limit when that is unknown; or what
/// [`FORCE_MEMORY_LIMIT_VARIABLE`] says.
pub fn default_memory_limit() -> usize {
    forced_memory_limit().unwrap_or_else(|| physical_memory().map_or(usize::MAX, |memory| (memory / 10 * 8) as usize))
}

/// The environment variable of the forced-memory-limit test mode (`docs/DISTRIBUTED.md` §9): with
/// `PINTAILDB_FORCE_MEMORY_LIMIT=32MiB`, `memory_limit` defaults to 32 MiB, so that the corpus runs with what spills
/// short of room in the pool, not only short of its own part (`PINTAILDB_FORCE_SPILL`). A test's own `SET memory_limit`
/// still applies.
pub const FORCE_MEMORY_LIMIT_VARIABLE: &str = "PINTAILDB_FORCE_MEMORY_LIMIT";

/// What [`FORCE_MEMORY_LIMIT_VARIABLE`] says, if it says a size.
pub fn forced_memory_limit() -> Option<usize> {
    static FROM_ENVIRONMENT: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *FROM_ENVIRONMENT.get_or_init(|| {
        let text = std::env::var(FORCE_MEMORY_LIMIT_VARIABLE).ok()?;
        pintaildb_common::string_util::parse_formatted_bytes(text.trim())
            .ok()
            .map(|bytes| bytes as usize)
    })
}

/// What `max_temp_directory_size` says by default. pintail puts no limit on it then.
pub const DEFAULT_TEMP_DIRECTORY_SIZE: &str = "90% of available disk space";

/// A size as a setting holds it: what [`format_bytes`] shows, where `PiB` (beyond what
/// [`parse_formatted_bytes`] takes) is no limit. `None` for no limit.
pub fn parse_setting_bytes(text: &str) -> Result<Option<u64>> {
    if text.ends_with(" PiB") || text == DEFAULT_TEMP_DIRECTORY_SIZE {
        return Ok(None);
    }
    parse_memory_limit(text)
}

/// `DBConfig::ParseMemoryLimit`: `None` for no limit.
pub fn parse_memory_limit(text: &str) -> Result<Option<u64>> {
    if text.starts_with('-') || text == "null" || text == "none" {
        return Ok(None);
    }
    match parse_formatted_bytes(text) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(message) if message == "Memory cannot be negative" => Ok(None),
        Err(message) => Err(Error::new(ErrorKind::Parser, message)),
    }
}

pub use pintaildb_common::string_util::parse_formatted_bytes;

/// `StringUtil::BytesToHumanReadableString` with 1024.
pub fn format_bytes(bytes: u64) -> String {
    pintaildb_common::string_util::bytes_to_human_readable(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::value::Value;

    #[test]
    fn memory_limits_parse_like_pintaildb() {
        assert_eq!(parse_formatted_bytes("1GB"), Ok(1_000_000_000));
        assert_eq!(parse_formatted_bytes(" 300 MiB"), Ok(300 << 20));
        assert_eq!(parse_formatted_bytes("1.5kb"), Ok(1500));
        assert!(
            parse_formatted_bytes("100")
                .unwrap_err()
                .starts_with("Unknown unit for memory: ''")
        );
        assert!(parse_formatted_bytes("GB").is_err());
        assert_eq!(parse_memory_limit("-1").unwrap(), None);
        assert_eq!(parse_memory_limit("none").unwrap(), None);
        assert_eq!(format_bytes(300 << 20), "300.0 MiB");
        assert_eq!(format_bytes(1_000_000_000), "953.6 MiB");
        assert_eq!(format_bytes(1), "1 byte");
    }

    #[test]
    fn long_rows_of_a_partition_do_not_gather_until_they_fill_a_vector() {
        // (without a directory for them, writing the rows fails)
        with_memory(QueryMemory::new(BufferPool::new(1 << 30), None, None), || {
            let written_at = |text: &str| {
                let files = PartitionedSpill::new(1, MemoryTag::HashTable);
                let mut chunk = DataChunk::with_capacity(&[LogicalType::VARCHAR], 1);
                chunk.column_mut(0).set_value(0, &Value::varchar(text)).unwrap();
                chunk.set_len(1);
                (1..=2 * STANDARD_VECTOR_SIZE).find(|_| files.write(0, &chunk).is_err())
            };
            assert_eq!(written_at("short"), Some(STANDARD_VECTOR_SIZE));
            let rows = written_at(&"x".repeat(10_000)).unwrap();
            assert!((20..=30).contains(&rows), "{rows}");
        });
    }

    #[test]
    fn memory_that_cannot_spill_is_held_or_fails_like_pintaildb() {
        let memory = QueryMemory::new(BufferPool::new(1 << 20), None, None);
        with_memory(memory.clone(), || {
            let operator = OperatorMemory::new(MemoryTag::HashTable);
            // past the operators' part of the limit (`MAXIMUM_MEMORY_LIMIT_RATIO`), but within the limit
            operator.grow(900 << 10).unwrap();
            assert_eq!(operator.held(), 900 << 10);
            let error = operator.grow(200 << 10).unwrap_err().to_string();
            assert!(error.contains("could not allocate block of size 200.0 KiB"), "{error}");
            assert_eq!(operator.held(), 900 << 10);
            {
                let mut held = memory.held(MemoryTag::HashTable);
                held.grow(100 << 10, &operator).unwrap();
                assert_eq!(memory.pool().used_by(MemoryTag::HashTable), 1000 << 10);
            }
            assert_eq!(memory.pool().used_by(MemoryTag::HashTable), 900 << 10);
            operator.finish();
        });
        assert_eq!(memory.pool().used_memory(), 0);
    }

    #[test]
    fn what_cannot_spill_takes_the_room_of_what_can() {
        const KB: usize = 1 << 10;
        let directory = || Some(std::env::temp_dir());
        let memory = QueryMemory::new(BufferPool::new(1000 * KB), directory(), None);
        with_memory(memory.clone(), || {
            let small_build = OperatorMemory::new(MemoryTag::HashTable);
            assert!(small_build.try_hold(950 * KB));
            let cannot_spill = OperatorMemory::new(MemoryTag::HashTable);
            cannot_spill.grow(600 * KB).unwrap();
            // the one that can spill gets no more, and spills
            assert!(!small_build.try_grow(KB));
            assert!(!small_build.try_hold(KB));
            let mut partition = memory.held(MemoryTag::HashTable);
            assert!(!partition.try_grow(KB));
            // a partition of the join itself doesn't count the join's own rows as room, another's does
            assert!(partition.grow(KB, &small_build).is_err());
            partition.grow(KB, &cannot_spill).unwrap();
            drop(partition);
            // what can't spill doesn't pass the limit by itself, however it took its memory
            cannot_spill.grow(400 * KB).unwrap();
            let error = cannot_spill.grow(KB).unwrap_err().to_string();
            assert!(error.contains("could not allocate block of size 1.0 KiB"), "{error}");
            small_build.release(950 * KB);
            assert!(cannot_spill.grow(KB).is_err());
            assert_eq!(memory.pool().used_memory(), 1000 * KB);
            cannot_spill.finish();
            small_build.finish();
        });
        assert_eq!(memory.pool().used_memory(), 0);
        // with nowhere to spill to, nothing makes room
        for (directory, max_temp_size) in [(None, None), (directory(), Some(0))] {
            let memory = QueryMemory::new(BufferPool::new(1000 * KB), directory, max_temp_size);
            with_memory(memory, || {
                let small_build = OperatorMemory::new(MemoryTag::HashTable);
                assert!(small_build.try_hold(950 * KB));
                assert!(OperatorMemory::new(MemoryTag::HashTable).grow(100 * KB).is_err());
            });
        }
    }

    #[test]
    fn forced_spilling_keeps_little_in_memory_but_holds_what_cannot_spill() {
        let directory = std::env::temp_dir().join(format!("pintail-force-spill-{}", std::process::id()));
        let memory = QueryMemory::new(BufferPool::new(64 << 20), Some(directory), None);
        memory.set_force_spill(true);
        with_memory(memory.clone(), || {
            let operator = OperatorMemory::new(MemoryTag::HashTable);
            assert!(operator.try_grow(FORCED_SPILL_BYTES / 2));
            // past the forced amount: the operator is told to spill, though the pool has room
            assert!(!operator.try_grow(FORCED_SPILL_BYTES));
            assert_eq!(operator.try_grow_ahead(1 << 10, FORCED_SPILL_BYTES), Some(1 << 10));
            // what it must hold, it holds
            operator.grow(1 << 20).unwrap();
            assert_eq!(operator.held(), FORCED_SPILL_BYTES / 2 + (1 << 10) + (1 << 20));
            operator.finish();
        });
        // without a directory to spill to, or no room in it, nothing is forced
        let memory = QueryMemory::new(BufferPool::new(64 << 20), None, None);
        memory.set_force_spill(true);
        assert!(!memory.forces_spill());
        let memory = QueryMemory::new(BufferPool::new(64 << 20), Some(std::env::temp_dir()), Some(0));
        memory.set_force_spill(true);
        assert!(!memory.forces_spill());
    }

    #[test]
    fn memory_taken_ahead_is_only_what_there_is_room_for() {
        let memory = QueryMemory::new(BufferPool::new(1 << 20), None, None);
        with_memory(memory.clone(), || {
            let operator = OperatorMemory::new(MemoryTag::HashTable);
            assert_eq!(operator.try_grow_ahead(100 << 10, 200 << 10), Some(300 << 10));
            assert_eq!(operator.held(), 300 << 10);
            // no room for both: what it needs now
            assert_eq!(operator.try_grow_ahead(100 << 10, 1 << 20), Some(100 << 10));
            assert_eq!(operator.held(), 400 << 10);
            // no room for that either: nothing is taken
            assert_eq!(operator.try_grow_ahead(1 << 20, 1 << 10), None);
            assert_eq!(operator.held(), 400 << 10);
            assert_eq!(memory.pool().used_by(MemoryTag::HashTable), 400 << 10);
            operator.finish();
        });
        assert_eq!(memory.pool().used_memory(), 0);
    }

    /// An operator that hands its rows to a sort leaves the sort as much room as if it had never held any.
    #[test]
    fn who_takes_no_more_leaves_its_part_to_others() {
        const STEP: usize = 1 << 10;
        let next_gets = |takes_no_more: bool| {
            let memory = QueryMemory::new(BufferPool::new(1 << 20), Some(std::env::temp_dir()), None);
            let got = with_memory(memory.clone(), || {
                let first = OperatorMemory::new(MemoryTag::Window);
                while first.try_grow(STEP) {}
                let held = first.held();
                if takes_no_more {
                    first.take_no_more();
                    assert!(!first.try_grow(STEP));
                    // what it still holds counts until it lets go of it
                    assert_eq!(memory.pool().used_memory(), held);
                }
                first.release(held);
                let next = OperatorMemory::new(MemoryTag::OrderBy);
                while next.try_grow(STEP) {}
                let got = next.held();
                next.finish();
                first.finish();
                assert!(first.try_grow(STEP));
                first.finish();
                (held, got)
            });
            assert_eq!(memory.pool().used_memory(), 0);
            got
        };
        let (held, got) = next_gets(true);
        assert_eq!(got, held);
        let (held, got) = next_gets(false);
        assert!(got < held, "{got} of {held}");
    }

    #[test]
    fn buffered_rows_count_while_the_pool_has_room_and_go_back_with_them() {
        let memory = QueryMemory::new(BufferPool::new(1 << 20), None, None);
        with_memory(memory.clone(), || {
            let buffered = Buffered::new(MemoryTag::ColumnData);
            buffered.add(600 << 10);
            // past the operators' part of the limit: offloaded, and no error, as C++ would write blocks to a file
            buffered.add(600 << 10);
            assert_eq!(buffered.bytes(), 1200 << 10);
            let in_memory = memory.pool().used_by(MemoryTag::ColumnData);
            assert_eq!(in_memory, (1 << 20) * 9 / 10);
            // and what has to be in memory takes the room from it
            memory.reserve(MemoryTag::HashTable, 500 << 10).unwrap();
            assert_eq!(memory.pool().used_by(MemoryTag::ColumnData), (1 << 20) - (500 << 10));
            memory.release(MemoryTag::HashTable, 500 << 10);
            buffered.clear();
            assert_eq!(memory.pool().used_memory(), 0);
            buffered.add(100 << 10);
            drop(buffered);
        });
        assert_eq!(memory.pool().used_memory(), 0);
    }

    #[test]
    fn encrypted_spill_files_hold_no_plaintext_and_give_back_their_chunks() {
        let directory = std::env::temp_dir().join(format!("pintail_spill_encrypted_{}", std::process::id()));
        let memory = QueryMemory::new(BufferPool::new(1000), Some(directory.clone()), None);
        memory.set_encrypt_files(true);
        let mut file = memory.spill_file(MemoryTag::OrderBy).unwrap();
        let types = [LogicalType::VARCHAR];
        let mut chunk = DataChunk::new(&types);
        for i in 0..50 {
            chunk
                .append_row(&[Value::varchar(format!("a secret that is not inlined {i}"))])
                .unwrap();
        }
        file.write(&chunk).unwrap();
        file.writer.as_mut().unwrap().flush().unwrap();
        let written = std::fs::read(&file.path).unwrap();
        assert!(!written.windows(6).any(|w| w == b"secret"));
        let mut reader = file.into_reader().unwrap();
        let back = reader.next_chunk().unwrap().unwrap();
        assert_eq!(back.len(), 50);
        assert_eq!(
            back.column(0).get_value(49),
            Value::varchar("a secret that is not inlined 49")
        );
        assert!(reader.next_chunk().unwrap().is_none());
        drop(reader);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn parked_spill_files_open_again_for_the_next_write() {
        let directory = std::env::temp_dir().join(format!("pintail_spill_park_test_{}", std::process::id()));
        let memory = QueryMemory::new(BufferPool::new(1000), Some(directory.clone()), None);
        let mut file = memory.spill_file(MemoryTag::HashTable).unwrap();
        let types = [LogicalType::INTEGER];
        for round in 0..3 {
            let mut chunk = DataChunk::new(&types);
            for i in 0..10 {
                chunk.append_row(&[Value::integer(round * 10 + i)]).unwrap();
            }
            file.write(&chunk).unwrap();
            file.park().unwrap();
            assert!(file.writer.is_none());
        }
        assert_eq!(file.chunk_count(), 3);
        let mut reader = file.into_reader().unwrap();
        for round in 0..3 {
            let back = reader.next_chunk().unwrap().unwrap();
            assert_eq!(back.len(), 10);
            assert_eq!(back.column(0).get_value(9), Value::integer(round * 10 + 9));
        }
        assert!(reader.next_chunk().unwrap().is_none());
        drop(reader);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn spill_files_give_back_their_chunks_and_go_away() {
        let directory = std::env::temp_dir().join(format!("pintail_spill_test_{}", std::process::id()));
        let memory = QueryMemory::new(BufferPool::new(1000), Some(directory.clone()), None);
        assert!(memory.try_reserve(MemoryTag::OrderBy, 600));
        assert!(!memory.try_reserve(MemoryTag::OrderBy, 600));
        memory.release(MemoryTag::OrderBy, 600);
        assert!(memory.try_reserve(MemoryTag::OrderBy, 600));
        let mut file = memory.spill_file(MemoryTag::OrderBy).unwrap();
        let types = [LogicalType::INTEGER, LogicalType::VARCHAR];
        let mut chunk = DataChunk::new(&types);
        for i in 0..100 {
            let text = Value::varchar(format!("a string that is not inlined {i}"));
            chunk.append_row(&[Value::integer(i), text]).unwrap();
        }
        file.write(&chunk).unwrap();
        file.write(&chunk).unwrap();
        let path = file.path.clone();
        let mut reader = file.into_reader().unwrap();
        for _ in 0..2 {
            let read = reader.next_chunk().unwrap().unwrap();
            assert_eq!(read.len(), 100);
            assert_eq!(read.get_value(1, 99), chunk.get_value(1, 99));
        }
        assert!(reader.next_chunk().unwrap().is_none());
        drop(reader);
        assert!(!path.exists());
        drop(memory);
        assert!(!directory.exists());
    }

    #[test]
    fn threads_take_the_chunks_of_a_spill_file_once_each() {
        // with room for the bytes of all threads, and of one at a time
        for limit in [1 << 20, 1000] {
            let directory = std::env::temp_dir().join(format!("pintail_spill_queue_{limit}_{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(limit), Some(directory.clone()), None);
            let mut file = memory.spill_file(MemoryTag::Window).unwrap();
            for i in 0..200 {
                let mut chunk = DataChunk::new(&[LogicalType::INTEGER]);
                chunk.append_row(&[Value::integer(i)]).unwrap();
                file.write(&chunk).unwrap();
            }
            let queue = file.into_queue().unwrap();
            let taken = super::super::workers::scoped(4, |_| {
                let mut taken = Vec::new();
                while let Some((index, chunk)) = queue.next_chunk().unwrap() {
                    assert_eq!(chunk.get_value(0, 0), Value::integer(index as i32));
                    taken.push(index);
                }
                taken
            });
            let mut taken = taken.concat();
            taken.sort_unstable();
            assert_eq!(taken, (0..200).collect::<Vec<_>>());
            assert_eq!(queue.state.lock().reading, 0);
            drop(queue);
            drop(memory);
            assert!(!directory.exists());
        }
    }

    #[test]
    fn a_spill_file_cut_short_ends_its_queue_with_one_error() {
        // inside the bytes of a chunk, and inside its length
        for (name, past) in [("bytes", 12), ("length", 3)] {
            let directory = std::env::temp_dir().join(format!("pintail_spill_cut_{name}_{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(1 << 20), Some(directory), None);
            let mut file = memory.spill_file(MemoryTag::Window).unwrap();
            let mut cut = 0;
            for i in 0..200 {
                if i == 100 {
                    cut = file.position() + past;
                }
                let mut chunk = DataChunk::new(&[LogicalType::INTEGER]);
                chunk.append_row(&[Value::integer(i)]).unwrap();
                file.write(&chunk).unwrap();
            }
            let queue = file.into_queue().unwrap();
            let shorter = std::fs::OpenOptions::new().write(true).open(&queue.file.path).unwrap();
            shorter.set_len(cut).unwrap();
            let ends = super::super::workers::scoped(4, |_| {
                let mut taken = 0;
                loop {
                    match queue.next_chunk() {
                        Ok(Some(_)) => taken += 1,
                        Ok(None) => return (taken, 0),
                        Err(_) => return (taken, 1),
                    }
                }
            });
            assert_eq!(ends.iter().map(|end| end.0).sum::<usize>(), 100, "{name}");
            assert_eq!(ends.iter().map(|end| end.1).sum::<usize>(), 1, "{name}");
            assert_eq!(queue.state.lock().reading, 0);
            assert!(queue.next_chunk().unwrap().is_none());
        }
    }

    #[test]
    fn the_temporary_directory_has_a_limit() {
        let directory = std::env::temp_dir().join(format!("pintail_spill_limit_{}", std::process::id()));
        let memory = QueryMemory::new(BufferPool::new(1000), Some(directory), Some(100));
        let mut file = memory.spill_file(MemoryTag::OrderBy).unwrap();
        let mut chunk = DataChunk::new(&[LogicalType::BIGINT]);
        for i in 0..100 {
            chunk.append_row(&[Value::bigint(i)]).unwrap();
        }
        let error = file.write(&chunk).unwrap_err().to_string();
        assert!(error.contains("max_temp_directory_size"), "{error}");
    }

    /// Whatever has the next names: a process of another container with the same id, say.
    #[test]
    fn a_spill_file_never_takes_the_place_of_another() {
        let directory = std::env::temp_dir().join(format!("pintail-spill-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // other tests take numbers meanwhile, so there are more files than one
        let next = NEXT_SPILL_FILE.load(Ordering::Relaxed);
        let taken: Vec<PathBuf> = (next..next + 1000)
            .map(|number| directory.join(SpillOwner::own().file_name(number)))
            .collect();
        for path in &taken {
            std::fs::write(path, b"another's rows").unwrap();
        }
        let (path, created) = create_spill_file(&directory);
        std::io::Write::write_all(&mut created.unwrap(), b"rows").unwrap();
        assert!(!taken.contains(&path), "{path:?}");
        let kept = taken
            .iter()
            .all(|path| std::fs::read(path).unwrap() == b"another's rows");
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(kept);
    }

    #[cfg(unix)]
    #[test]
    fn stale_spill_files_of_ended_processes_are_removed() {
        let directory = std::env::temp_dir().join(format!("pintail-stale-spill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        // a process that has ended, and one that runs
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        let ended_pid = ended.id();
        ended.wait().unwrap();
        let mut running = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let prefix = pintaildb_common::SPILL_FILE_PREFIX;
        let own = SpillOwner::own();
        assert_ne!(own.place, 0, "the test's machine has an id");
        let of = |pid| SpillOwner { pid, run: 7, ..own };
        let ended_file = of(ended_pid).file_name(0);
        let names = [
            ended_file.clone(),
            of(ended_pid).file_name(17),
            of(running.id()).file_name(0),
            own.file_name(usize::MAX),
            // another copy of the engine in this process
            of(own.pid).file_name(0),
            // of another container or machine, where these ids may be of processes that run
            SpillOwner {
                place: own.place ^ 1,
                ..of(ended_pid)
            }
            .file_name(0),
            SpillOwner {
                place: own.place ^ 1,
                ..of(own.pid)
            }
            .file_name(0),
            SpillOwner {
                place: 0,
                ..of(ended_pid)
            }
            .file_name(0),
            // as versions up to 0.2.1 named them
            format!("{prefix}{ended_pid}_0.tmp"),
            ended_file.replace(".tmp", "x.tmp"),
            ended_file.replace(".tmp", ".txt"),
            "other.tmp".to_string(),
        ];
        for name in &names {
            std::fs::write(directory.join(name), b"spilled").unwrap();
        }
        let removed = remove_stale_spill_files(&directory);
        running.kill().unwrap();
        running.wait().unwrap();
        let mut left: Vec<String> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected = names[2..].to_vec();
        expected.sort();
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(left, expected);
    }
}
