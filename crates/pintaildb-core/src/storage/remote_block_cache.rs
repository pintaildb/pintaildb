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
//! modification time of their `meta`, which each open touches) are deleted, never that of the file being read. If
//! that file alone fills the limit, its further blocks are not cached. The size is what this process counted when it
//! first used the folder, plus what it wrote since; other processes' writes are seen at the next count.
//!
//! The folder of a database file also holds its write-ahead logs (`wal`, `wal.checkpoint`), each whole, with the URL
//! and version of the log before it and a checksum after it: replay takes a log that ends early for one a crash cut
//! off, so a damaged copy has to be told here. They go and are counted with the blocks of their database.
//!
//! The cache is best effort: an error of the local disk leaves the block to be read from the remote file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// when it was last opened, in microseconds since 1970
    pub last_used: Option<i64>,
    pub folder: PathBuf,
}

/// The disk cache of an instance's remote database blocks, which its buffer pool holds.
#[derive(Debug)]
pub struct RemoteBlockCache {
    /// the cache's folder (`remote_block_cache_directory` joined with [`FOLDER`]), none while it is off, and its limit
    config: RwLock<(Option<PathBuf>, u64)>,
    /// the bytes in which folder, as this process counted them; none until it first writes there
    used: Mutex<Option<(PathBuf, u64)>>,
}

impl Default for RemoteBlockCache {
    fn default() -> Self {
        Self {
            config: RwLock::new((None, DEFAULT_MAX_SIZE)),
            used: Mutex::new(None),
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

    /// Makes room for `bytes` in `folder`, deleting the folders of the files used least recently but `keep`: whether
    /// there is room.
    fn reserve(&self, folder: &Path, keep: &Path, bytes: u64) -> bool {
        let limit = self.config.read().1;
        if bytes > limit {
            return false;
        }
        let mut used = self.used.lock();
        if !matches!(&*used, Some((counted, _)) if counted == folder) {
            *used = Some((folder.to_path_buf(), folder_size(folder)));
        }
        let count = &mut used.as_mut().expect("counted just now").1;
        if *count + bytes > limit {
            let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(folder)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path != keep && path.is_dir())
                .map(|path| {
                    let used = std::fs::metadata(path.join("meta"))
                        .and_then(|meta| meta.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    (used, path)
                })
                .collect();
            files.sort();
            let target = limit / 100 * EVICT_TO_PERCENT;
            for (_, path) in files {
                if *count + bytes <= target {
                    break;
                }
                let size = folder_size(&path);
                if std::fs::remove_dir_all(&path).is_ok() {
                    *count = count.saturating_sub(size);
                }
            }
        }
        if *count + bytes > limit {
            return false;
        }
        *count += bytes;
        true
    }

    /// Counts `bytes` of `folder` as deleted.
    fn release(&self, folder: &Path, bytes: u64) {
        if let Some((counted, count)) = &mut *self.used.lock()
            && counted == folder
        {
            *count = count.saturating_sub(bytes);
        }
    }

    /// Forgets the count of `folder`, to count it again before the next write.
    fn recount(&self) {
        *self.used.lock() = None;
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
    /// the folder this process last checked, and whether it is this file's
    checked: Mutex<Option<(PathBuf, bool)>>,
    /// numbers the temporary files of this process's writes
    written: AtomicU64,
}

impl RemoteBlockFile {
    /// Whether the cache is on (`remote_block_cache_directory` names a folder).
    pub fn enabled(&self) -> bool {
        self.cache.folder().is_some()
    }

    /// The file's folder in the cache, made and its `meta` written if it is new, and its `meta` touched as used when
    /// first seen; none while the cache is off, or where the folder is another file's or the disk failed.
    fn folder(&self) -> Option<PathBuf> {
        let folder = self.cache.folder()?.join(&self.name);
        let mut checked = self.checked.lock();
        if let Some((path, ours)) = &*checked
            && *path == folder
        {
            return ours.then_some(folder);
        }
        let ours = self.claim(&folder);
        *checked = Some((folder.clone(), ours));
        ours.then_some(folder)
    }

    /// Whether `folder` is this file's: it was, or it is made so now. Folders of other versions of the file go.
    fn claim(&self, folder: &Path) -> bool {
        let meta = folder.join("meta");
        match std::fs::read(&meta) {
            Ok(found) if found == self.meta.as_bytes() => {
                // touched, so it is used more recently than files not read since
                let _ = std::fs::File::options()
                    .append(true)
                    .open(&meta)
                    .and_then(|file| file.set_modified(std::time::SystemTime::now()));
                return true;
            }
            Ok(_) => return false,
            Err(_) => {}
        }
        if std::fs::create_dir_all(folder).is_err() || self.write(folder, "meta", self.meta.as_bytes()).is_err() {
            return false;
        }
        // the folders of earlier versions of the file, which nothing reads again once it changed
        let prefix = &self.name[..self.name.find('-').map_or(0, |at| at + 1)];
        let parent = folder.parent().map(Path::to_path_buf);
        let mut removed = false;
        for entry in parent.iter().flat_map(std::fs::read_dir).flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(prefix) && name != self.name && std::fs::remove_dir_all(entry.path()).is_ok() {
                removed = true;
            }
        }
        if removed {
            self.cache.recount();
        }
        true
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
            if self.write(&folder, &name, bytes).is_err() {
                return;
            }
        }
    }

    /// Drops blocks `first..first + count`, which did not verify.
    pub fn forget(&self, first: u64, count: usize) {
        if let Some(folder) = self.folder() {
            for block in first..first + count as u64 {
                let _ = std::fs::remove_file(folder.join(block.to_string()));
            }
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
        let path = folder.join(name);
        if let Ok(old) = std::fs::metadata(&path)
            && std::fs::remove_file(&path).is_ok()
        {
            self.cache.release(all, old.len());
        }
        let mut log = log_head(url, version).into_bytes();
        log.extend_from_slice(data);
        log.extend_from_slice(&checksum(&log).to_le_bytes());
        if self.cache.reserve(all, &folder, log.len() as u64) {
            let _ = self.write(&folder, name, &log);
        }
    }

    /// Writes `bytes` to `name` in `folder` whole or not at all: to a temporary file, renamed to it.
    fn write(&self, folder: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let temporary = folder.join(format!(
            "{name}.{}.{}.tmp",
            std::process::id(),
            self.written.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, folder.join(name)).inspect_err(|_| {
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

/// The bytes of the files in `folder` and the folders in it.
fn folder_size(folder: &Path) -> u64 {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => folder_size(&entry.path()),
            Ok(_) => entry.metadata().map_or(0, |meta| meta.len()),
            Err(_) => 0,
        })
        .sum()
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
        let folders = std::fs::read_dir(dir.join(FOLDER)).unwrap().count();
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
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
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
        assert!(
            folder_size(&dir.join(FOLDER)) <= 100 + 3 * 40,
            "{}",
            folder_size(&dir.join(FOLDER))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
