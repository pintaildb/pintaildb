//! A local disk cache of the blocks of remote database files (`ATTACH 's3://…'`, a server's remote `[[databases]]`),
//! so a database read again, by this process or a later one, reads its blocks from local disk instead of the network.
//! The C++ baseline has no such cache: there a remote database's blocks are read through the file system each time
//! they are not in memory.
//!
//! It is off until `remote_block_cache_directory` names a folder. Blocks then go under
//! `<folder>/pintaildb_remote_blocks/<file>-<version>/`, one file per block, holding the block's bytes as the database
//! file has them (checksum and any encryption on), so a read verifies a cached block as it verifies one read from the
//! file, and a damaged one is dropped and read from the file again. Each version of a file has a folder of its own:
//! a file whose ETag, modification time, size or block size changed is cached afresh, and a process that still reads
//! the old version never reads blocks of the new one. A file whose file system gives neither an ETag nor a
//! modification time is not cached, as a change to it could not be seen.
//!
//! The folder is kept under `remote_block_cache_max_size`: past it, the folders of the files used least recently (the
//! modification time of their `meta`, touched when a file is opened and each minute it is read) are deleted, never
//! that of the file being read. If that file alone fills the limit, its further blocks are not cached.
//!
//! The limit holds for all processes that use the folder together: they share one count of its bytes, the file
//! [`SIZE`], which each changes with the file locked, before it writes. What goes wrong leaves the count too high (a
//! process that ended between counting a block and writing it, files deleted by hand), so the folder is counted anew
//! once the count reaches the limit, at most each minute. Only blocks on their way to the disk during that can be
//! missed by it. A process that can't get the lock soon goes without caching for a while instead of waiting. Where
//! processes set different limits, each keeps the whole folder under its own when it writes.
//!
//! The folder of a database file also holds its write-ahead logs (`wal`, `wal.checkpoint`), each whole, with the URL
//! and version of the log before it and a checksum after it: replay takes a log that ends early for one a crash cut
//! off, so a damaged copy has to be told here. They go and are counted with the blocks of their database.
//!
//! The cache is best effort: an error of the local disk leaves the block to be read from the remote file.

use std::fs::{File, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Mutex, RwLock};
use pintaildb_common::file_system::FileHandle;

use super::checksum::checksum;

/// The folder of the cache under `remote_block_cache_directory`.
pub const FOLDER: &str = "pintaildb_remote_blocks";

/// `remote_block_cache_max_size`'s default, 10 GB.
pub const DEFAULT_MAX_SIZE: u64 = 10_000_000_000;

/// Deleting the least recently used files frees room down to this share of the limit, so the next blocks do not
/// each delete one more.
const EVICT_TO_PERCENT: u64 = 90;

/// The file in the cache's folder with the bytes the folder holds ([`Count`]), locked while it is read and changed.
const SIZE: &str = "size";

/// What the folders being deleted are renamed to start with, so nothing is written to them meanwhile.
const GONE: &str = "gone-";

/// How long to wait for another process to unlock [`SIZE`], and after that in vain, how long not to try again.
const LOCK_WAIT: Duration = Duration::from_millis(200);
const LOCK_PAUSE: Duration = Duration::from_secs(10);

/// How old a count has to be for the folder to be counted anew when it reaches the limit, in seconds.
const RECOUNT_SECONDS: u64 = 60;

/// How often the `meta` of a file being read is touched.
const TOUCH: Duration = Duration::from_secs(60);

/// The bytes of the files in the cache's folder, those about to be written too, as all its processes counted them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Count {
    bytes: u64,
    /// when the folder was last counted, in seconds since 1970
    at: u64,
}

impl Count {
    /// Counts the files in `folder`.
    fn of(folder: &Path) -> Self {
        let bytes = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| folder_size(&entry.path(), true))
            .sum();
        Self { bytes, at: now() }
    }

    /// Whether it is old enough to count again; one from the future is of a clock that was set back.
    fn is_old(&self) -> bool {
        now().checked_sub(self.at).is_none_or(|age| age >= RECOUNT_SECONDS)
    }

    /// The count in `file`; none if there is none yet or it was not written whole.
    fn read(mut file: &File) -> Option<Self> {
        let mut data = [0; 24];
        file.read_exact(&mut data).ok()?;
        let (count, stored) = data.split_last_chunk::<8>()?;
        let (bytes, at) = count.split_first_chunk::<8>()?;
        (checksum(count) == u64::from_le_bytes(*stored)).then_some(Self {
            bytes: u64::from_le_bytes(*bytes),
            at: u64::from_le_bytes(at.try_into().ok()?),
        })
    }

    fn write(&self, mut file: &File) -> std::io::Result<()> {
        let mut data = [0; 24];
        data[..8].copy_from_slice(&self.bytes.to_le_bytes());
        data[8..16].copy_from_slice(&self.at.to_le_bytes());
        let sum = checksum(&data[..16]);
        data[16..].copy_from_slice(&sum.to_le_bytes());
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&data)
    }
}

/// Seconds since 1970.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

/// What the cache holds of one version of one remote database file: a row of `pintaildb_remote_block_cache()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedRemoteFile {
    pub url: String,
    /// its ETag, empty where the file system gave none
    pub etag: String,
    /// the size of the remote file
    pub size: Option<u64>,
    /// how many of its blocks are cached, and their bytes
    pub blocks: u64,
    pub block_bytes: u64,
    /// the bytes of its cached write-ahead logs
    pub log_bytes: u64,
    /// when it was last used, in microseconds since 1970
    pub last_used: Option<i64>,
    pub folder: PathBuf,
}

/// The disk cache of an instance's remote database blocks, which its buffer pool holds.
#[derive(Debug)]
pub struct RemoteBlockCache {
    /// the cache's folder (`remote_block_cache_directory` joined with [`FOLDER`]), none while it is off, and its limit
    config: RwLock<(Option<PathBuf>, u64)>,
    /// held while the shared count is used; the time until which it is not, after it stayed locked by another process
    paused: Mutex<Option<Instant>>,
    /// numbers the folders this process deletes
    deleted: AtomicU64,
}

impl Default for RemoteBlockCache {
    fn default() -> Self {
        Self {
            config: RwLock::new((None, DEFAULT_MAX_SIZE)),
            paused: Mutex::new(None),
            deleted: AtomicU64::new(0),
        }
    }
}

impl RemoteBlockCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// `remote_block_cache_directory` (empty turns the cache off) and `remote_block_cache_max_size`, from now on.
    pub fn configure(&self, directory: &str, max_size: u64) {
        let folder = (!directory.is_empty()).then(|| Path::new(directory).join(FOLDER));
        *self.config.write() = (folder, max_size);
    }

    /// The cache's folder, none while it is off.
    pub fn folder(&self) -> Option<PathBuf> {
        self.config.read().0.clone()
    }

    /// [`Self::file`] of the remote file at `url` that `handle` opened, whose blocks are `block_size` bytes; none
    /// where its file system gives no version of it ([`version_of`]).
    pub fn open(self: &Arc<Self>, url: &str, handle: &dyn FileHandle, block_size: usize) -> Option<RemoteBlockFile> {
        Some(self.file(url, format!("{}\n{block_size}", version_of(handle)?)))
    }

    /// What is in the cache's folder, whichever process put it there, by URL; nothing while the cache is off. What
    /// another process deletes meanwhile is left out.
    pub fn files(&self) -> Vec<CachedRemoteFile> {
        let Some(all) = self.folder() else {
            return Vec::new();
        };
        let mut files: Vec<_> = std::fs::read_dir(all)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with(GONE))
            .filter_map(|entry| cached_file(&entry.path()))
            .collect();
        files.sort_by(|a, b| (&a.url, &a.folder).cmp(&(&b.url, &b.folder)));
        files
    }

    /// The blocks of the remote file at `url`, whose `version` (its ETag, modification time, size and block size)
    /// tells one state of the file from the next.
    pub fn file(self: &Arc<Self>, url: &str, version: String) -> RemoteBlockFile {
        let name = format!("{:016x}-{:016x}", fnv(url.as_bytes()), fnv(version.as_bytes()));
        RemoteBlockFile {
            cache: self.clone(),
            meta: format!("{url}\n{version}\n"),
            name,
            checked: Mutex::new(None),
            written: AtomicU64::new(0),
        }
    }

    /// Runs `change` with the count of `folder` (none while it was never counted), which no other process uses
    /// meanwhile, and writes it back. None where that fails: `folder` is gone, the disk failed, or another process
    /// keeps the count locked.
    fn with_count<R>(&self, folder: &Path, change: impl FnOnce(&mut Option<Count>) -> R) -> Option<R> {
        let mut paused = self.paused.lock();
        if paused.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        // unlocked when it is closed, also where a process ends
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(folder.join(SIZE))
            .ok()?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if started.elapsed() < LOCK_WAIT => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => {
                    *paused = Some(Instant::now() + LOCK_PAUSE);
                    return None;
                }
                // a file system without locks: the count is still shared, if less exactly
                Err(TryLockError::Error(error)) if error.kind() == std::io::ErrorKind::Unsupported => break,
                Err(TryLockError::Error(_)) => return None,
            }
        }
        let before = Count::read(&file);
        let mut count = before;
        let result = change(&mut count);
        if let Some(count) = count
            && before != Some(count)
        {
            count.write(&file).ok()?;
        }
        Some(result)
    }

    /// Makes room for `bytes` in `folder`, deleting the folders of the files used least recently but `keep`: whether
    /// there is room.
    fn reserve(&self, folder: &Path, keep: &Path, bytes: u64) -> bool {
        let limit = self.config.read().1;
        if bytes > limit {
            return false;
        }
        self.with_count(folder, |count| {
            let count = count.get_or_insert_with(|| Count::of(folder));
            if count.bytes.saturating_add(bytes) > limit {
                if count.is_old() {
                    *count = Count::of(folder);
                }
                if count.bytes.saturating_add(bytes) > limit {
                    self.evict(
                        folder,
                        keep,
                        (limit / 100 * EVICT_TO_PERCENT).saturating_sub(bytes),
                        count,
                    );
                }
                if count.bytes.saturating_add(bytes) > limit {
                    return false;
                }
            }
            count.bytes += bytes;
            true
        })
        .unwrap_or(false)
    }

    /// Deletes the folders of the files in `folder` used least recently, but `keep`, until `count` is at most `target`.
    fn evict(&self, folder: &Path, keep: &Path, target: u64, count: &mut Count) {
        let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path != keep && path.is_dir())
            .map(|path| {
                let used = std::fs::metadata(path.join("meta"))
                    .and_then(|meta| meta.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                (used, path)
            })
            .collect();
        files.sort();
        for (_, path) in files {
            if count.bytes <= target {
                break;
            }
            count.bytes = count.bytes.saturating_sub(self.delete(folder, &path));
        }
    }

    /// Deletes the folder `path` in `folder`, with the count locked: the bytes of the files that went. It is renamed
    /// first, so another process's write to it fails and takes its bytes off the count itself.
    fn delete(&self, folder: &Path, path: &Path) -> u64 {
        let gone = folder.join(format!(
            "{GONE}{}-{}",
            pintaildb_common::platform::process_id(),
            self.deleted.fetch_add(1, Ordering::Relaxed)
        ));
        if std::fs::rename(path, &gone).is_err() {
            return 0;
        }
        let size = folder_size(&gone, false);
        match std::fs::remove_dir_all(&gone) {
            Ok(()) => size,
            Err(_) => size.saturating_sub(folder_size(&gone, false)),
        }
    }

    /// Counts `bytes` of `folder` as deleted.
    fn release(&self, folder: &Path, bytes: u64) {
        if bytes > 0 {
            self.with_count(folder, |count| {
                if let Some(count) = count {
                    count.bytes = count.bytes.saturating_sub(bytes);
                }
            });
        }
    }
}

/// The cached blocks of one version of one remote database file.
#[derive(Debug)]
pub struct RemoteBlockFile {
    cache: Arc<RemoteBlockCache>,
    /// what the file's `meta` holds: its URL and version, which tell a file from another whose names hash the same
    meta: String,
    /// the name of its folder: the hashes of its URL and of its version
    name: String,
    checked: Mutex<Option<Checked>>,
    /// numbers the temporary files of this process's writes
    written: AtomicU64,
}

/// The folder of a file as this process last checked it.
#[derive(Debug)]
struct Checked {
    path: PathBuf,
    /// whether it is this file's
    ours: bool,
    /// when its `meta` was touched; none where the folder was found deleted since
    touched: Option<Instant>,
}

impl RemoteBlockFile {
    /// Whether the cache is on (`remote_block_cache_directory` names a folder).
    pub fn enabled(&self) -> bool {
        self.cache.folder().is_some()
    }

    /// The file's folder in the cache, made and its `meta` written if it is new, and its `meta` touched as used when
    /// first seen and each [`TOUCH`] after; none while the cache is off, or where the folder is another file's or the
    /// disk failed.
    fn folder(&self) -> Option<PathBuf> {
        let folder = self.cache.folder()?.join(&self.name);
        let mut checked = self.checked.lock();
        let before = checked.as_ref().filter(|checked| checked.path == folder);
        if let Some(before) = before
            && (!before.ours || before.touched.is_some_and(|touched| touched.elapsed() < TOUCH))
        {
            return before.ours.then_some(folder);
        }
        let ours = self.claim(&folder, before.is_some());
        *checked = Some(Checked {
            path: folder.clone(),
            ours,
            touched: Some(Instant::now()),
        });
        ours.then_some(folder)
    }

    /// Whether `folder` is this file's: it was, or it is made so now. Folders of other versions of the file go; but
    /// where it was this file's before (`again`) and one of another version took its place, that is the newer one.
    fn claim(&self, folder: &Path, again: bool) -> bool {
        let meta = folder.join("meta");
        match std::fs::read(&meta) {
            Ok(found) if found == self.meta.as_bytes() => {
                // touched, so it is used more recently than files not read since
                let _ = File::options()
                    .append(true)
                    .open(&meta)
                    .and_then(|file| file.set_modified(SystemTime::now()));
                return true;
            }
            Ok(_) => return false,
            Err(_) => {}
        }
        let all = folder.parent().unwrap_or(folder);
        let prefix = &self.name[..self.name.find('-').map_or(0, |at| at + 1)];
        let others: Vec<PathBuf> = std::fs::read_dir(all)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(prefix) && name != self.name
            })
            .map(|entry| entry.path())
            .collect();
        if again && !others.is_empty() {
            return false;
        }
        if std::fs::create_dir_all(folder).is_err() || self.write(folder, "meta", self.meta.as_bytes()).is_err() {
            return false;
        }
        // the folders of earlier versions of the file, which nothing reads again once it changed
        if !others.is_empty() {
            self.cache.with_count(all, |count| {
                for other in &others {
                    let size = self.cache.delete(all, other);
                    if let Some(count) = count {
                        count.bytes = count.bytes.saturating_sub(size);
                    }
                }
            });
        }
        true
    }

    /// Writes `bytes`, which are counted, to `name` in `folder`: whether it did. If not, they are counted as deleted,
    /// and the folder is looked at again before its next use, as another process may have deleted it.
    fn write_counted(&self, folder: &Path, name: &str, bytes: &[u8]) -> bool {
        if self.write(folder, name, bytes).is_ok() {
            return true;
        }
        self.cache
            .release(folder.parent().unwrap_or(folder), bytes.len() as u64);
        if let Some(checked) = &mut *self.checked.lock() {
            checked.touched = None;
        }
        false
    }

    /// Blocks `first..first + count`, each `size` bytes, if the cache has every one of them.
    pub fn get(&self, first: u64, count: usize, size: usize) -> Option<Vec<u8>> {
        let folder = self.folder()?;
        let mut run = Vec::with_capacity(size * count);
        for block in first..first + count as u64 {
            let bytes = std::fs::read(folder.join(block.to_string())).ok()?;
            if bytes.len() != size {
                return None;
            }
            run.extend_from_slice(&bytes);
        }
        Some(run)
    }

    /// Caches the blocks of `run`, each `size` bytes, from block `first`, those it does not have yet, while the limit
    /// leaves room.
    pub fn put(&self, first: u64, run: &[u8], size: usize) {
        let Some(folder) = self.folder() else {
            return;
        };
        for (block, bytes) in (first..).zip(run.chunks_exact(size)) {
            let name = block.to_string();
            if folder.join(&name).exists() {
                continue;
            }
            if !self
                .cache
                .reserve(folder.parent().unwrap_or(&folder), &folder, size as u64)
            {
                return;
            }
            if !self.write_counted(&folder, &name, bytes) {
                return;
            }
        }
    }

    /// Drops blocks `first..first + count`, which did not verify.
    pub fn forget(&self, first: u64, count: usize) {
        if let Some(folder) = self.folder() {
            let mut bytes = 0;
            for block in first..first + count as u64 {
                bytes += remove_file(&folder.join(block.to_string()));
            }
            self.cache.release(folder.parent().unwrap_or(&folder), bytes);
        }
    }

    /// The log cached as `name`, if it is that of `url` at `version` and undamaged.
    pub fn get_log(&self, name: &str, url: &str, version: &str) -> Option<Vec<u8>> {
        let mut log = std::fs::read(self.folder()?.join(name)).ok()?;
        let (kept, stored) = log.split_last_chunk::<8>()?;
        if u64::from_le_bytes(*stored) != checksum(kept) {
            return None;
        }
        let head = log_head(url, version);
        if !kept.starts_with(head.as_bytes()) {
            return None;
        }
        log.truncate(kept.len());
        log.drain(..head.len());
        Some(log)
    }

    /// Caches the log `data` of `url` at `version` as `name`, in place of the one before, while the limit leaves
    /// room.
    pub fn put_log(&self, name: &str, url: &str, version: &str, data: &[u8]) {
        let Some(folder) = self.folder() else {
            return;
        };
        let all = folder.parent().unwrap_or(&folder);
        self.cache.release(all, remove_file(&folder.join(name)));
        let mut log = log_head(url, version).into_bytes();
        log.extend_from_slice(data);
        log.extend_from_slice(&checksum(&log).to_le_bytes());
        if self.cache.reserve(all, &folder, log.len() as u64) {
            self.write_counted(&folder, name, &log);
        }
    }

    /// Writes `bytes` to `name` in `folder` whole or not at all: to a temporary file, renamed to it.
    fn write(&self, folder: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let temporary = folder.join(format!(
            "{name}.{}.{}.tmp",
            pintaildb_common::platform::process_id(),
            self.written.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&temporary, bytes)
            .and_then(|()| std::fs::rename(&temporary, folder.join(name)))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&temporary);
            })
    }
}

/// What tells one state of the remote file `handle` opened from the next: its ETag, modification time and size. None
/// where its file system gives neither of the first two, as a change to the file could not be seen.
pub fn version_of(handle: &dyn FileHandle) -> Option<String> {
    let tag = handle.version_tag().unwrap_or_default();
    let modified = handle.last_modified().ok().flatten();
    if tag.is_empty() && modified.is_none() {
        return None;
    }
    let modified = modified.map_or(String::new(), |modified| modified.to_string());
    Some(format!("{tag}\n{modified}\n{}", handle.size().ok()?))
}

/// What `folder` holds, if it is the folder of a file: its `meta` is the URL, ETag, modification time and size of the
/// file, and its block size, a line each ([`version_of`], [`RemoteBlockCache::open`]).
fn cached_file(folder: &Path) -> Option<CachedRemoteFile> {
    let path = folder.join("meta");
    let meta = std::fs::read_to_string(&path).ok()?;
    let mut lines = meta.lines();
    let mut file = CachedRemoteFile {
        url: lines.next()?.to_string(),
        etag: lines.next().unwrap_or_default().to_string(),
        size: lines.nth(1).and_then(|size| size.parse().ok()),
        blocks: 0,
        block_bytes: 0,
        log_bytes: 0,
        last_used: std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|time| i64::try_from(time.as_micros()).ok()),
        folder: folder.to_path_buf(),
    };
    for entry in std::fs::read_dir(folder).ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let bytes = entry.metadata().map_or(0, |meta| meta.len());
        if name.bytes().all(|byte| byte.is_ascii_digit()) {
            file.blocks += 1;
            file.block_bytes += bytes;
        } else if matches!(&*name, "wal" | "wal.checkpoint") {
            file.log_bytes += bytes;
        }
    }
    Some(file)
}

/// What a cached log starts with: which log it is.
fn log_head(url: &str, version: &str) -> String {
    format!("{url}\n{version}\n")
}

/// The bytes of the files in `folder`, those still being written only with `temporary`.
fn folder_size(folder: &Path, temporary: bool) -> u64 {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| temporary || !entry.file_name().to_string_lossy().ends_with(".tmp"))
        .map(|entry| entry.metadata().map_or(0, |meta| meta.len()))
        .sum()
}

/// Deletes the file at `path`: the bytes it had, 0 where there was none.
fn remove_file(path: &Path) -> u64 {
    let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
    if std::fs::remove_file(path).is_ok() { size } else { 0 }
}

/// FNV-1a: a hash that is the same in every process and build, for folder names.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("pintaildb-remote-blocks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn blocks_are_kept_per_version_and_read_back_whole_runs_only() {
        let dir = folder("versions");
        let cache = RemoteBlockCache::new();
        let v1 = cache.file("s3://b/x.db", "\"a\"".to_string());
        // off: nothing is kept
        v1.put(0, &[1; 8], 4);
        assert_eq!(v1.get(0, 1, 4), None);
        cache.configure(dir.to_str().unwrap(), DEFAULT_MAX_SIZE);
        v1.put(3, &[1, 1, 1, 1, 2, 2, 2, 2], 4);
        assert_eq!(v1.get(3, 2, 4), Some(vec![1, 1, 1, 1, 2, 2, 2, 2]));
        assert_eq!(v1.get(4, 1, 4), Some(vec![2; 4]));
        // a run with a block missing is not cached
        assert_eq!(v1.get(4, 2, 4), None);
        // nor a block of another size
        assert_eq!(v1.get(3, 1, 8), None);
        v1.forget(3, 1);
        assert_eq!(v1.get(3, 1, 4), None);
        // the next version of the file starts empty and takes the earlier one's place
        let v2 = cache.file("s3://b/x.db", "\"b\"".to_string());
        assert_eq!(v2.get(4, 1, 4), None);
        v2.put(4, &[7; 4], 4);
        assert_eq!(v2.get(4, 1, 4), Some(vec![7; 4]));
        let folders = std::fs::read_dir(dir.join(FOLDER))
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().path().is_dir())
            .count();
        assert_eq!(folders, 1, "the old version's folder is gone");
        // which a handle of the old version no longer reads
        assert_eq!(v1.get(4, 1, 4), None);
        // another file is apart
        let other = cache.file("s3://b/y.db", "\"a\"".to_string());
        assert_eq!(other.get(4, 1, 4), None);
        // a folder whose meta is another file's is not used
        let clash = RemoteBlockFile {
            name: v2.name.clone(),
            ..cache.file("s3://b/z.db", "\"b\"".to_string())
        };
        assert_eq!(clash.get(4, 1, 4), None);
        clash.put(5, &[9; 4], 4);
        assert_eq!(v2.get(5, 1, 4), None);
        // off again: nothing is read
        cache.configure("", DEFAULT_MAX_SIZE);
        assert_eq!(v2.get(4, 1, 4), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_is_kept_with_its_database_and_checked() {
        let dir = folder("log");
        let cache = RemoteBlockCache::new();
        cache.configure(dir.to_str().unwrap(), 400);
        let db = cache.file("s3://b/x.db", "1".to_string());
        db.put(0, &[1; 20], 20);
        let url = "s3://b/x.db.wal";
        db.put_log("wal", url, "a", &[5; 100]);
        assert_eq!(db.get_log("wal", url, "a"), Some(vec![5; 100]));
        // not another version of it, nor another log
        assert_eq!(db.get_log("wal", url, "b"), None);
        assert_eq!(db.get_log("wal.checkpoint", url, "a"), None);
        // cut short or changed on disk
        let path = dir.join(FOLDER).join(&db.name).join("wal");
        let whole = std::fs::read(&path).unwrap();
        for damaged in [&whole[..whole.len() - 30], &whole[..3], &[]] {
            std::fs::write(&path, damaged).unwrap();
            assert_eq!(db.get_log("wal", url, "a"), None);
        }
        let mut flipped = whole.clone();
        flipped[60] ^= 1;
        std::fs::write(&path, flipped).unwrap();
        assert_eq!(db.get_log("wal", url, "a"), None);
        // the next versions take its place, and its room
        for version in ["b", "c", "d", "e"] {
            db.put_log("wal", url, version, &[6; 100]);
            assert_eq!(db.get_log("wal", url, version), Some(vec![6; 100]));
        }
        // one larger than the limit is not kept, and costs neither these blocks nor another file's
        let other = cache.file("s3://b/y.db", "1".to_string());
        other.put(0, &[2; 20], 20);
        db.put_log("wal", url, "f", &[7; 1000]);
        assert_eq!(db.get_log("wal", url, "f"), None);
        assert!(db.get(0, 1, 20).is_some() && other.get(0, 1, 20).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_files_in_the_folder_are_listed() {
        let dir = folder("list");
        let cache = RemoteBlockCache::new();
        assert_eq!(cache.files(), []);
        cache.configure(dir.to_str().unwrap(), DEFAULT_MAX_SIZE);
        assert_eq!(cache.files(), []);
        let b = cache.file("s3://b/b.db", "\"tag\"\n17\n1000\n20".to_string());
        b.put(3, &[1; 40], 20);
        b.put_log("wal", "s3://b/b.db.wal", "1", &[2; 10]);
        // one without an ETag
        cache
            .file("s3://b/a.db", "\n17\n500\n20".to_string())
            .put(0, &[1; 20], 20);
        // what is being written, and what is no file's folder, is not counted
        std::fs::write(dir.join(FOLDER).join(&b.name).join("9.1.1.tmp"), [0; 20]).unwrap();
        std::fs::create_dir(dir.join(FOLDER).join("other")).unwrap();
        let files = cache.files();
        let seen: Vec<_> = files
            .iter()
            .map(|file| (&*file.url, &*file.etag, file.size, file.blocks, file.block_bytes))
            .collect();
        assert_eq!(
            seen,
            [
                ("s3://b/a.db", "", Some(500), 1, 20),
                ("s3://b/b.db", "\"tag\"", Some(1000), 2, 40)
            ]
        );
        assert_eq!(files[0].log_bytes, 0);
        assert!(files[1].log_bytes > 10 && files[1].last_used.is_some());
        assert_eq!(files[1].folder, dir.join(FOLDER).join(&b.name));
        // another process with the same folder sees them too
        let another = RemoteBlockCache::new();
        another.configure(dir.to_str().unwrap(), DEFAULT_MAX_SIZE);
        assert_eq!(another.files(), files);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn past_the_limit_the_files_used_least_recently_go() {
        let dir = folder("limit");
        let cache = RemoteBlockCache::new();
        // room for 100 bytes: three files' meta and a few blocks of 20
        cache.configure(dir.to_str().unwrap(), 100);
        let old = cache.file("s3://b/old.db", "1".to_string());
        old.put(0, &[1; 40], 20);
        let used = cache.file("s3://b/used.db", "1".to_string());
        used.put(0, &[2; 20], 20);
        assert_eq!(old.get(0, 2, 20), Some(vec![1; 40]));
        // `old` is the least recently used, by its meta's time
        let past = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .append(true)
            .open(dir.join(FOLDER).join(&old.name).join("meta"))
            .unwrap()
            .set_modified(past)
            .unwrap();
        let new = cache.file("s3://b/new.db", "1".to_string());
        new.put(0, &[3; 40], 20);
        assert_eq!(new.get(0, 2, 20), Some(vec![3; 40]));
        assert_eq!(old.get(0, 1, 20), None, "the least recently used file went");
        assert_eq!(used.get(0, 1, 20), Some(vec![2; 20]));
        // a file that alone fills the limit caches what fits, never deleting itself
        let big = cache.file("s3://b/big.db", "1".to_string());
        big.put(0, &[4; 200], 20);
        assert!(big.get(0, 1, 20).is_some());
        assert_eq!(big.get(0, 10, 20), None);
        let size = Count::of(&dir.join(FOLDER)).bytes;
        assert!(size <= 100 + 3 * 40, "{size}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn shared_count(dir: &Path) -> Option<Count> {
        Count::read(&File::open(dir.join(FOLDER).join(SIZE)).ok()?)
    }

    /// Sets when the `meta` of `file` was touched to `seconds` ago.
    fn used_ago(dir: &Path, file: &RemoteBlockFile, seconds: u64) {
        File::options()
            .append(true)
            .open(dir.join(FOLDER).join(&file.name).join("meta"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }

    /// Two caches with one folder are two processes, but for the process id: they share nothing else.
    #[test]
    fn caches_with_one_folder_share_its_limit() {
        let dir = folder("shared");
        let [one, two] = [(); 2].map(|()| {
            let cache = RemoteBlockCache::new();
            cache.configure(dir.to_str().unwrap(), 1000);
            cache
        });
        let a = one.file("s3://b/a.db", "1".to_string());
        let b = two.file("s3://b/b.db", "1".to_string());
        // each has counted the folder before the other writes: 300 bytes each, then 400 more are too many
        a.put(0, &[1; 100], 100);
        b.put(0, &[2; 300], 100);
        a.put(1, &[1; 200], 100);
        assert_eq!(shared_count(&dir).unwrap().bytes, 600 + 14);
        used_ago(&dir, &b, 30);
        a.put(3, &[1; 400], 100);
        assert_eq!(a.get(0, 7, 100), Some(vec![1; 700]));
        assert_eq!(b.get(0, 1, 100), None, "the other's file is the least recently used");
        assert!(Count::of(&dir.join(FOLDER)).bytes <= 1000);
        // whose process caches it again after it finds its folder gone, as no newer version took its place
        used_ago(&dir, &a, 30);
        b.put(0, &[2; 100], 100);
        b.put(0, &[2; 400], 100);
        assert_eq!(b.get(0, 4, 100), Some(vec![2; 400]));
        assert_eq!(a.get(0, 1, 100), None);
        // a newer version of a file takes its place for good
        let newer = one.file("s3://b/b.db", "2".to_string());
        newer.put(0, &[3; 100], 100);
        for _ in 0..3 {
            b.put(0, &[2; 100], 100);
        }
        assert_eq!(b.get(0, 1, 100), None);
        assert_eq!(newer.get(0, 1, 100), Some(vec![3; 100]));
        // what does not verify is counted as deleted
        let before = shared_count(&dir).unwrap().bytes;
        newer.forget(0, 5);
        assert_eq!(shared_count(&dir).unwrap().bytes, before - 100);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wrong_count_is_made_right_once_it_reaches_the_limit() {
        let dir = folder("recount");
        let cache = RemoteBlockCache::new();
        cache.configure(dir.to_str().unwrap(), 1000);
        let a = cache.file("s3://b/a.db", "1".to_string());
        let b = cache.file("s3://b/b.db", "1".to_string());
        a.put(0, &[1; 100], 100);
        b.put(0, &[2; 100], 100);
        used_ago(&dir, &a, 30);
        let size = dir.join(FOLDER).join(SIZE);
        let set = |bytes, age| {
            Count { bytes, at: now() - age }
                .write(&File::options().write(true).open(&size).unwrap())
                .unwrap();
        };
        // too high, as processes that ended while they wrote leave it: counted again, and nothing deleted for it
        set(990, RECOUNT_SECONDS);
        b.put(1, &[2; 100], 100);
        assert!(a.get(0, 1, 100).is_some() && b.get(0, 2, 100).is_some());
        assert_eq!(shared_count(&dir).unwrap().bytes, 300 + 2 * 14);
        // a count written in part, or of something else, is made anew
        for damaged in [&[][..], &[0; 5], &[9; 24]] {
            std::fs::write(&size, damaged).unwrap();
            let next = damaged.len() as u64 + 10;
            b.put(next, &[2; 100], 100);
            assert!(b.get(next, 1, 100).is_some());
            assert_eq!(shared_count(&dir).unwrap().bytes, Count::of(&dir.join(FOLDER)).bytes);
        }
        // just counted: what it says is deleted for, not counted at each block
        set(990, 0);
        b.put(2, &[2; 100], 100);
        assert_eq!(a.get(0, 1, 100), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_count_another_process_keeps_locked_is_not_waited_for() {
        let dir = folder("locked");
        let cache = RemoteBlockCache::new();
        cache.configure(dir.to_str().unwrap(), 1000);
        let a = cache.file("s3://b/a.db", "1".to_string());
        a.put(0, &[1; 100], 100);
        let held = File::open(dir.join(FOLDER).join(SIZE)).unwrap();
        held.lock().unwrap();
        let started = Instant::now();
        for block in 1..200 {
            a.put(block, &[1; 100], 100);
        }
        let waited = started.elapsed();
        assert!(waited >= LOCK_WAIT && waited < LOCK_PAUSE, "{waited:?}");
        // what is cached is read all the same
        assert!(a.get(0, 1, 100).is_some());
        assert_eq!(a.get(1, 1, 100), None);
        drop(held);
        *cache.paused.lock() = None;
        a.put(1, &[1; 100], 100);
        assert!(a.get(1, 1, 100).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    const WRITER: &str = "PINTAILDB_TEST_REMOTE_CACHE_WRITER";
    const LIMIT: u64 = 1_000_000;
    const BLOCK: usize = 4096;

    /// The processes of [`processes_share_the_limit`]: each caches blocks of files of its own, 8 MB in all.
    #[test]
    fn writer_process() {
        let Ok(dir) = std::env::var(WRITER) else {
            return;
        };
        let cache = RemoteBlockCache::new();
        cache.configure(&dir, LIMIT);
        for file in 0..20 {
            let file = cache.file(&format!("s3://b/{}-{file}.db", std::process::id()), "1".to_string());
            for block in 0..100 {
                file.put(block, &[1; BLOCK], BLOCK);
                // what is read is whole, whoever deletes it meanwhile
                assert!(file.get(block, 1, BLOCK).is_none_or(|bytes| bytes == [1; BLOCK]));
            }
        }
    }

    #[test]
    fn processes_share_the_limit() {
        let dir = folder("processes");
        let mut writers: Vec<_> = (0..4)
            .map(|_| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["storage::remote_block_cache::tests::writer_process", "--exact"])
                    .env(WRITER, &dir)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let all = dir.join(FOLDER);
        // the bytes there at one moment, and the count: with it locked, nothing is deleted or added meanwhile but the
        // blocks already on their way. Without the lock, what is seen before it is deleted adds to what replaced it.
        let look = || {
            let file = File::open(all.join(SIZE)).ok()?;
            file.lock().unwrap();
            Some((Count::of(&all).bytes, Count::read(&file)?.bytes))
        };
        // each process may have a block on its way, and the `meta` of its files is not counted
        let slack = 4 * BLOCK as u64 + 80 * 40;
        let (mut looks, mut most) = (0, 0);
        while writers.iter_mut().any(|writer| writer.try_wait().unwrap().is_none()) {
            if let Some((there, counted)) = look() {
                assert!(counted <= LIMIT, "{counted} counted");
                assert!(there <= counted + slack, "{there} there, {counted} counted");
                looks += 1;
                most = most.max(there);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for writer in &mut writers {
            assert!(writer.wait().unwrap().success());
        }
        assert!(most > LIMIT / 2, "{most} at most in {looks} looks");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
