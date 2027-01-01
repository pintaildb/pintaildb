// Ported from cpp-baseline/src/common/file_system.cpp and cpp-baseline/src/common/local_file_system.cpp
// @ rust-port-baseline
//
//! Globbing and whole-file and ranged reads, through the file system of the statement's database
//! ([`file_system`], a `VirtualFileSystem` of `pintaildb-common`), with what C++'s `FileSystem` adds around a file
//! system: `~` and `file:` paths, `file_search_path`, compressed files. The statement's [`opener`] (its client's
//! settings) goes with every call, for the remote file systems (docs/OBJECT_STORAGE_DESIGN.md) to read theirs. A file
//! compressed in a way nothing here reads fails instead of reading as garbage.

use super::file_versions::{SeenFiles, SeenVersion};
use parking_lot::Mutex;
pub use pintaildb_common::file_system::FileStats;
use pintaildb_common::file_system::{
    DirectoryFilter, FileHandle, FileOpener, FileSystem, GlobFiles, NoOpener, OpenFlags, VirtualFileSystem,
};
pub use pintaildb_common::file_system::{glob_match, has_glob};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

/// The files of a statement: the file system of its database, the opener of its client (`FileOpener`), which gives
/// the file systems the client's settings, and the client's `home_directory` and `file_search_path`. A thread that
/// works for the statement (a worker, a fragment, a read-ahead) carries them all there together.
#[derive(Clone)]
pub struct StatementFiles {
    pub file_system: Arc<VirtualFileSystem>,
    pub opener: Arc<dyn FileOpener + Send + Sync>,
    /// The `home_directory` setting, or None for `HOME`.
    pub home_directory: Option<String>,
    /// The directories of the `file_search_path` setting.
    pub search_path: Arc<[String]>,
    /// On a worker, the files the fragments of the run opened: all have to find the same version of a file.
    pub seen: Option<Arc<SeenFiles>>,
    /// The only files the statement may open, list or look up, with `enable_external_access` off; None for all.
    pub access: Option<Arc<FileAccess>>,
    /// The files that the patterns (or folders) of `allowed_paths` found, once the statement named them. The statement
    /// may open them, but not name them by themselves. What opens a file that another file names, such as a manifest of
    /// an Iceberg table, may be given one of these too: the statement reads it anyway.
    listed: Arc<Mutex<HashSet<String>>>,
}

impl StatementFiles {
    /// The files of `file_system` with `opener`, `HOME` the home directory and no `file_search_path`.
    pub fn new(file_system: Arc<VirtualFileSystem>, opener: Arc<dyn FileOpener + Send + Sync>) -> Self {
        Self {
            file_system,
            opener,
            home_directory: None,
            search_path: Arc::from([]),
            seen: None,
            access: None,
            listed: Arc::default(),
        }
    }

    /// These files, of which the statement may only read those of `access`, if there is one.
    pub fn with_access(mut self, access: Option<FileAccess>) -> Self {
        self.access = access.map(Arc::new);
        self.listed = Arc::default();
        self
    }

    /// `OpenerFileSystem::VerifyCanAccessFile`: the error of a file the statement may not open.
    pub fn check_access(&self, path: &str) -> Result<()> {
        match &self.access {
            Some(access)
                if !access.can_access(path, false) && !self.listed.lock().contains(&sanitize_allowed_path(path)) =>
            {
                Err(access.refused(path, false))
            }
            _ => Ok(()),
        }
    }

    /// The error of a path or pattern that the statement may not name.
    fn check_named(&self, name: &str) -> Result<()> {
        self.access.as_ref().map_or(Ok(()), |access| access.check(name, false))
    }

    /// Lets the statement open the files `found`, which `name` stands for, if `allowed_paths` has `name` itself.
    fn note_listed(&self, name: &str, found: &[String]) {
        if let Some(access) = &self.access
            && access.lists(name)
        {
            let found = found.iter().filter(|path| !access.can_access(path, false));
            let found: Vec<String> = found.map(|path| sanitize_allowed_path(path)).collect();
            self.listed.lock().extend(found);
        }
    }

    /// These files with `home` (the `home_directory` setting; empty is `HOME`) and the directories of `search_path`
    /// (the `file_search_path` setting, separated by commas).
    pub fn with_paths(mut self, home: &str, search_path: &str) -> Self {
        self.home_directory = Some(home.to_string()).filter(|home| !home.is_empty());
        self.search_path = search_path
            .split(',')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        self
    }
}

impl std::fmt::Debug for StatementFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatementFiles")
            .field("file_system", &self.file_system)
            .finish_non_exhaustive()
    }
}

thread_local! {
    /// The files of the statement this thread runs.
    static FILE_SYSTEM: std::cell::RefCell<Option<StatementFiles>> = const { std::cell::RefCell::new(None) };
}

/// Sets the files of this thread, for the statement that starts: its database's file system and its client's opener.
pub fn set_file_system(files: Option<StatementFiles>) {
    FILE_SYSTEM.with(|current| *current.borrow_mut() = files);
}

/// The files this thread was given, if any: what a task this thread starts on another thread carries there.
pub fn current_file_system() -> Option<StatementFiles> {
    FILE_SYSTEM.with(|current| current.borrow().clone())
}

/// Runs `f` with `files` the files of this thread, as the thread that started the work had them.
pub fn with_file_system<T>(file_system: Option<StatementFiles>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<StatementFiles>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FILE_SYSTEM.with(|current| *current.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(FILE_SYSTEM.with(|current| current.replace(file_system)));
    f()
}

/// `OpenerFileSystem::VerifyCanAccessFile` of the statement this thread runs. What reads files by the paths a query, a
/// function or another file names asks it first: the binder checks only the paths that stand in the query. The functions
/// here that open, list or look up files do so themselves.
pub fn check_access(path: &str) -> Result<()> {
    restricted_files().map_or(Ok(()), |files| files.check_access(path))
}

/// The files of this thread, if its statement may not read all there are. (A copy: the checks read `home_directory` of
/// the same thread-local.)
fn restricted_files() -> Option<StatementFiles> {
    FILE_SYSTEM.with(|current| {
        current
            .borrow()
            .as_ref()
            .filter(|files| files.access.is_some())
            .cloned()
    })
}

/// Runs `f` without [`check_access`], for the files of a database that may be opened itself: its log has a name of its
/// own, which `allowed_paths` need not list.
pub fn with_database_files<T>(f: impl FnOnce() -> T) -> T {
    let files = current_file_system().map(|files| StatementFiles { access: None, ..files });
    with_file_system(files, f)
}

/// A file opened for reading through the statement's file system, read as a stream (`Read` and `Seek`, each reader
/// with a position of its own) or at offsets. Clones share the open file.
#[derive(Clone)]
pub struct FileReader {
    handle: Arc<dyn FileHandle>,
    size: u64,
    position: u64,
}

impl std::fmt::Debug for FileReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileReader")
            .field("path", &self.handle.path())
            .field("size", &self.size)
            .field("position", &self.position)
            .finish()
    }
}

impl FileReader {
    /// `OpenFile` with `FILE_FLAGS_READ`; the error is C++'s "Cannot open file".
    pub fn open(path: &str) -> Result<Self> {
        check_access(path)?;
        Self::of_handle(path, Arc::from(file_system().open(path, OpenFlags::READ, &*opener())?))
    }

    /// [`FileReader::open`] of a SQLite database, without closing the file afterwards: that would take from SQLite the
    /// locks it holds in this process ([`crate::storage::sqlite_files`]).
    pub fn open_sqlite(path: &str) -> Result<Self> {
        check_access(path)?;
        if pintaildb_common::file_system::is_remote(path) || !std::path::Path::new(path).is_file() {
            return Self::open(path);
        }
        // the file system says whether it may be read at all (`disabled_filesystems`)
        file_system().stats(path, &*opener())?;
        let file = crate::storage::sqlite_files::open(std::path::Path::new(path))
            .map_err(|error| crate::storage::sqlite_files::open_error(path, &error))?;
        Self::of_handle(path, pintaildb_common::file_system::shared_local_file(path, file))
    }

    fn of_handle(path: &str, handle: Arc<dyn FileHandle>) -> Result<Self> {
        let size = handle.size()?;
        let file = Self {
            handle,
            size,
            position: 0,
        };
        let seen = FILE_SYSTEM.with(|current| current.borrow().as_ref().and_then(|files| files.seen.clone()));
        if let Some(seen) = seen {
            seen.note(path, file.seen_version())?;
        }
        Ok(file)
    }

    /// Which version of the file is open.
    pub fn seen_version(&self) -> SeenVersion {
        SeenVersion::of(&*self.handle, self.size)
    }

    /// The size of the file when it was opened.
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn path(&self) -> &str {
        self.handle.path()
    }

    /// `GetLastModifiedTime`, in microseconds since the epoch.
    pub fn last_modified(&self) -> Option<i64> {
        self.handle.last_modified().ok().flatten()
    }

    /// What the external file cache checks its blocks of the file against (`GetValidationInfo`): for a local file
    /// its metadata, for a remote one its size, version tag and time as the open found them.
    pub fn version(&self) -> Option<crate::storage::external_file_cache::FileVersion> {
        let path = self.path();
        if !pintaildb_common::file_system::is_remote(path) {
            return crate::storage::external_file_cache::file_version(path);
        }
        Some(
            crate::storage::external_file_cache::FileVersion::of(
                self.size,
                self.handle.version_tag().unwrap_or_default(),
                self.last_modified(),
            )
            .with_valid_until(self.handle.cache_valid_until()),
        )
    }

    /// Fills `buffer` from `offset`; a file that ends first is the error of `read_exact`.
    pub fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<()> {
        let read = self.handle.read_at(buffer, offset).map_err(std::io::Error::other)?;
        if read < buffer.len() {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

impl std::io::Read for FileReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self
            .handle
            .read_at(buffer, self.position)
            .map_err(std::io::Error::other)?;
        self.position += read as u64;
        Ok(read)
    }
}

impl std::io::Seek for FileReader {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        let position = match to {
            std::io::SeekFrom::Start(offset) => Some(offset),
            std::io::SeekFrom::End(delta) => self.size.checked_add_signed(delta),
            std::io::SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        let Some(position) = position else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid seek to a negative or overflowing position",
            ));
        };
        self.position = position;
        Ok(position)
    }
}

/// `GetStatsIfExists` of the statement's file system: the size and time of what is at `path`, if anything is. Of a file
/// the statement may not open, nothing.
pub fn file_stats(path: &str) -> Option<FileStats> {
    check_access(path).ok()?;
    file_system().stats(path, &*opener()).ok().flatten()
}

/// The size of what is at `path`, if anything is (a pipe's is 0); of a remote file the external file cache holds and
/// does not validate, the size it was cached at ([`cached_file_stats`]).
pub fn file_size(path: &str) -> Option<u64> {
    if let Some((size, _)) = cached_file_stats(path) {
        return Some(size);
    }
    file_stats(path).map(|stats| stats.size)
}

/// `FileSystem::GetFileSystem`: the file system of the statement this thread runs, or, on a thread that runs
/// none, one of the local files only.
pub fn file_system() -> Arc<VirtualFileSystem> {
    static LOCAL: OnceLock<Arc<VirtualFileSystem>> = OnceLock::new();
    FILE_SYSTEM
        .with(|current| current.borrow().as_ref().map(|files| files.file_system.clone()))
        .unwrap_or_else(|| LOCAL.get_or_init(|| Arc::new(VirtualFileSystem::new())).clone())
}

/// `FileOpener` of the statement this thread runs: its client's settings, or none (their defaults).
pub fn opener() -> Arc<dyn FileOpener + Send + Sync> {
    FILE_SYSTEM
        .with(|current| current.borrow().as_ref().map(|files| files.opener.clone()))
        .unwrap_or_else(|| Arc::new(NoOpener))
}

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// A file COPY writes from its start, as a stream: a local file, or one of a remote file system (`s3://`), whose
/// writes go to it in order and which [`OutputFile::finish`] completes (`FileSync`, which for S3 completes the
/// upload). A remote file dropped unfinished is abandoned: its file system aborts what it had begun
/// (`AbortFileWrite`), so a failed COPY leaves nothing behind.
pub struct OutputFile {
    target: Output,
    position: u64,
}

enum Output {
    Local(std::fs::File),
    Remote {
        handle: Box<dyn FileHandle>,
        finished: bool,
    },
}

impl std::fmt::Debug for OutputFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.target {
            Output::Local(_) => "local",
            Output::Remote { .. } => "remote",
        };
        f.debug_struct("OutputFile")
            .field("kind", &kind)
            .field("position", &self.position)
            .finish()
    }
}

impl OutputFile {
    /// `OpenFile` with `FILE_FLAGS_WRITE | FILE_FLAGS_FILE_CREATE_NEW`; a local file's error is C++'s "Cannot open
    /// file".
    pub fn create(path: &str) -> Result<Self> {
        let target = if pintaildb_common::file_system::is_remote(path) {
            Output::Remote {
                handle: file_system().open(path, OpenFlags::WRITE_NEW, &*opener())?,
                finished: false,
            }
        } else {
            Output::Local(
                std::fs::File::create(path).map_err(|e| io_error(format!("Cannot open file \"{path}\": {e}")))?,
            )
        };
        Ok(Self { target, position: 0 })
    }

    /// The bytes written so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Completes the file: for a remote one, its upload. Once; the writes before it must have been flushed.
    pub fn finish(&mut self) -> Result<()> {
        match &mut self.target {
            Output::Local(_) => Ok(()),
            Output::Remote { handle, finished } => {
                if !*finished {
                    *finished = true;
                    handle.sync()?;
                }
                Ok(())
            }
        }
    }
}

impl std::io::Write for OutputFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = match &mut self.target {
            Output::Local(file) => file.write(bytes)?,
            Output::Remote { handle, finished } => {
                if *finished {
                    return Err(std::io::Error::other("write to a finished file"));
                }
                handle.write_at(bytes, self.position).map_err(std::io::Error::other)?;
                bytes.len()
            }
        };
        self.position += written as u64;
        super::profiler::track_write(written);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.target {
            Output::Local(file) => file.flush(),
            Output::Remote { .. } => Ok(()),
        }
    }
}

/// The error of a write to an [`OutputFile`]: the file system's own (an S3 status, say) when it gave one, otherwise
/// `fallback` of the I/O error.
pub fn write_error(error: std::io::Error, fallback: impl FnOnce(std::io::Error) -> Error) -> Error {
    match error.get_ref().and_then(|inner| inner.downcast_ref::<Error>()) {
        Some(inner) => inner.clone(),
        None => fallback(error),
    }
}

/// `CreateDirectory` of the statement's file system, with its parents: a remote one has no directories to make.
pub fn create_directory_all(path: &str) -> Result<()> {
    if pintaildb_common::file_system::is_remote(path) {
        return file_system().create_directory(path, &*opener());
    }
    std::fs::create_dir_all(path).map_err(|e| io_error(format!("Cannot create directory \"{path}\": {e}")))
}

thread_local! {
    static LOCAL_DELAY_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Runs `f` with `debug_local_file_system_delay_ms` the delay of the local files it opens and reads.
pub fn with_local_delay<T>(delay_ms: u64, f: impl FnOnce() -> T) -> T {
    struct Restore(u64);
    impl Drop for Restore {
        fn drop(&mut self) {
            LOCAL_DELAY_MS.with(|delay| delay.set(self.0));
        }
    }
    let _restore = Restore(LOCAL_DELAY_MS.with(|delay| delay.replace(delay_ms)));
    f()
}

/// `GetLocalFileSystemDelay`: of the statement running on this thread.
pub fn local_delay() -> std::time::Duration {
    std::time::Duration::from_millis(LOCAL_DELAY_MS.with(std::cell::Cell::get))
}

/// `ApplyLocalFileSystemDelay`
pub fn apply_local_delay(delay: std::time::Duration) {
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
}

fn join(directory: &str, name: &str) -> String {
    match directory {
        "" => name.to_string(),
        d if d.ends_with('/') => format!("{d}{name}"),
        d => format!("{d}/{name}"),
    }
}

fn is_file(path: &str) -> bool {
    file_system().file_exists(path, &*opener()).unwrap_or(false)
}

/// `FileSystem::Glob`: the files that `pattern` names, sorted.
/// `LocalFileSystem::IsPipe`.
pub fn is_pipe(path: &str) -> bool {
    check_access(path).is_ok() && file_system().is_pipe(path, &*opener()).unwrap_or(false)
}

pub fn glob(pattern: &str) -> Vec<String> {
    try_glob(pattern).unwrap_or_default()
}

/// [`glob`], with the error of a remote file system's `Glob` (a `*` in an `http://` URL).
pub fn try_glob(pattern: &str) -> Result<Vec<String>> {
    glob_for(pattern, pattern)
}

/// [`try_glob`] of a `pattern` that lists what the statement named `name`: the pattern itself, or a folder.
fn glob_for(pattern: &str, name: &str) -> Result<Vec<String>> {
    let files = restricted_files();
    if let Some(files) = &files {
        files.check_named(name)?;
    }
    // a remote file system globs (or not) on its own: `HTTPFileSystem::Glob` gives the URL as it is
    let remote = pintaildb_common::file_system::is_remote(pattern);
    let found = if remote {
        file_system().glob(pattern, &*opener())?
    } else {
        local_glob(pattern)
    };
    if let Some(files) = files
        && let Some(access) = &files.access
    {
        // a directory of `file_search_path` can lead elsewhere than `name` says
        let path = expand_path(pattern);
        let absolute = path.starts_with('/') || std::path::Path::new(&path).is_absolute();
        if remote || absolute || files.search_path.is_empty() {
            files.note_listed(name, &found);
        }
        if !remote && found.iter().any(|path| files.check_access(path).is_err()) {
            return Err(access.refused(name, false));
        }
    }
    Ok(found)
}

/// [`try_glob`] as the files are found (`GlobMultiFileList`): a remote file system's listing a page at a time, the
/// local files at once.
pub fn try_glob_files(pattern: &str) -> Result<Box<dyn GlobFiles>> {
    if !pintaildb_common::file_system::is_remote(pattern) {
        return Ok(Box::new(pintaildb_common::file_system::FoundFiles(Some(try_glob(
            pattern,
        )?))));
    }
    let Some(files) = restricted_files() else {
        return file_system().glob_files(pattern, &*opener());
    };
    files.check_named(pattern)?;
    Ok(Box::new(ListedFiles {
        found: file_system().glob_files(pattern, &*opener())?,
        pattern: pattern.to_string(),
        files,
    }))
}

/// The files of a remote `pattern` as they are found, each noted for the statement that may open them.
struct ListedFiles {
    found: Box<dyn GlobFiles>,
    pattern: String,
    files: StatementFiles,
}

impl GlobFiles for ListedFiles {
    fn next_files(&mut self) -> pintaildb_common::Result<Option<Vec<String>>> {
        let found = self.found.next_files()?;
        self.files
            .note_listed(&self.pattern, found.as_deref().unwrap_or_default());
        Ok(found)
    }

    fn pruned(&self, wanted: &DirectoryFilter) -> Option<Box<dyn GlobFiles>> {
        Some(Box::new(Self {
            found: self.found.pruned(wanted)?,
            pattern: self.pattern.clone(),
            files: self.files.clone(),
        }))
    }

    fn left_out(&self) -> bool {
        self.found.left_out()
    }
}

fn local_glob(pattern: &str) -> Vec<String> {
    let expanded = expand_path(pattern);
    let pattern = expanded.as_str();
    let absolute = pattern.starts_with('/');
    let search_path = if absolute { Arc::from([]) } else { file_search_path() };
    if !has_glob(pattern) {
        // `LocalFileSystem::Glob`: a file that exists, or a pipe (`IsPipe`, e.g. `/dev/stdin`)
        if is_file(pattern) || is_pipe(pattern) {
            return vec![pattern.to_string()];
        }
        // `FetchFileWithoutGlob`: a relative path in each directory of `file_search_path`
        return search_path
            .iter()
            .map(|directory| join(directory, pattern))
            .filter(|path| is_file(path) || is_pipe(path))
            .collect();
    }
    let file_system = file_system();
    let mut result = Vec::new();
    // a relative pattern starts in the directories of `file_search_path`, if it names any
    if search_path.is_empty() {
        result = file_system.glob(pattern, &*opener()).unwrap_or_default();
    } else {
        for directory in search_path.iter() {
            result.extend(
                file_system
                    .glob(&join(directory, pattern), &*opener())
                    .unwrap_or_default(),
            );
        }
        result.sort();
        result.dedup();
    }
    // a file whose name has glob characters in it (#4699)
    if result.is_empty() && is_file(pattern) {
        result.push(pattern.to_string());
    }
    result
}

/// `FileSystem::GlobFileList` with `FALLBACK_GLOB`: a path that is no file and has no glob is read as
/// a directory of files with the reader's extension, as a partitioned COPY writes them.
pub fn glob_or_directory(pattern: &str, extension: &str) -> Vec<String> {
    try_glob_or_directory(pattern, extension).unwrap_or_default()
}

/// [`glob_or_directory`], with the error of a remote file system's `Glob`.
pub fn try_glob_or_directory(pattern: &str, extension: &str) -> Result<Vec<String>> {
    let found = try_glob(pattern)?;
    // a remote path too: a generic http(s) file system's `Glob` gives the path back, so only one that
    // lists (blob storage) gets here
    if !found.is_empty() || has_glob(pattern) {
        return Ok(found);
    }
    glob_for(&join(&join(pattern, "**"), &format!("*.{extension}")), pattern)
}

/// The files of `pattern`, or the file itself when it is taken as it is (`GlobMultiFileList::ExpandNextPath`).
pub fn expand_file(pattern: &str, literal: bool, extension: &str) -> Result<Vec<String>> {
    if !literal {
        return try_glob_or_directory(pattern, extension);
    }
    if let Some(files) = restricted_files() {
        files.check_named(pattern)?;
    }
    if pintaildb_common::file_system::is_remote(pattern) || std::path::Path::new(pattern).is_file() {
        return Ok(vec![pattern.to_string()]);
    }
    Err(Error::new(
        ErrorKind::Io,
        format!("Cannot open file \"{pattern}\": No such file or directory"),
    ))
}

/// `FileCompressionType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Compression {
    Auto,
    Uncompressed,
    Gzip,
    Zstd,
}

impl Compression {
    /// `FileCompressionTypeFromString`.
    pub fn parse(text: &str) -> Result<Self> {
        match text.to_lowercase().as_str() {
            "auto" | "auto_detect" | "infer" => Ok(Self::Auto),
            "none" | "uncompressed" | "" => Ok(Self::Uncompressed),
            "gzip" => Ok(Self::Gzip),
            "zstd" => Ok(Self::Zstd),
            other => Err(Error::new(
                ErrorKind::NotImplemented,
                format!("Unrecognized file compression type \"{other}\""),
            )),
        }
    }

    /// `Auto`, settled by the name of the file.
    pub fn for_path(self, path: &str) -> Self {
        if self != Self::Auto {
            return self;
        }
        let lower = path.to_lowercase();
        if lower.ends_with(".gz") {
            Self::Gzip
        } else if lower.ends_with(".zst") {
            Self::Zstd
        } else {
            Self::Uncompressed
        }
    }
}

/// `VirtualFileSystem::FindCompressionFileSystem`: a name that says the file is compressed in a
/// way no file system here reads (`CompressionFromExtension`) is an error, not plain text.
pub fn check_compression(path: &str, compression: Compression) -> Result<()> {
    if compression != Compression::Auto {
        return Ok(());
    }
    let lower = path.to_lowercase();
    let lower = lower.strip_suffix(".tmp").unwrap_or(&lower);
    let suffixes = [
        (".bz2", "bzip2"),
        (".xz", "xz"),
        (".lz4", "lz4"),
        (".br", "brotli"),
        (".lzma", "lzma"),
        (".zip", "zip"),
    ];
    match suffixes.iter().find(|(suffix, _)| lower.ends_with(suffix)) {
        Some((_, name)) => Err(Error::new(
            ErrorKind::NotImplemented,
            format!(
                "Attempting to open a compressed file, but the compression type is not supported (compression \
                 type \"{name}\")\nThe compression was detected from the name of \"{path}\"; set compression = \
                 'none' to treat it as uncompressed"
            ),
        )),
        None => Ok(()),
    }
}

/// All of a file, decompressed.
/// `CSVBuffer::CSV_BUFFER_SIZE` as the reader options size it: `ROWS_PER_BUFFER` lines of the longest size. A file
/// larger than this is read a buffer at a time where it can be.
pub const BUFFER_ROWS: usize = 16;

/// The size of the file at `path` if it is read as it is, with nothing to decompress: one that can be read a part
/// at a time.
pub fn plain_file_size(path: &str, compression: Compression) -> Option<u64> {
    try_plain_file_size(path, compression).ok().flatten()
}

/// [`plain_file_size`], with the error of opening a remote file, which is what [`read_file`] would fail with: a
/// remote file is opened once to learn its size, not asked whether it exists and then opened (a missing one would be
/// asked for twice, with all the retries of each).
pub fn try_plain_file_size(path: &str, compression: Compression) -> Result<Option<u64>> {
    if check_compression(path, compression).is_err() || compression.for_path(path) != Compression::Uncompressed {
        return Ok(None);
    }
    let path = expand_path(path);
    check_access(&path)?;
    if pintaildb_common::file_system::is_remote(&path) {
        if let Some((size, _)) = cached_file_stats(&path) {
            return Ok(Some(size));
        }
        let file = file_system().open(&path, OpenFlags::READ, &*opener())?;
        return Ok(Some(file.size()?));
    }
    if !is_file(&path) {
        return Ok(None);
    }
    Ok(file_size(&path))
}

/// Bytes `start..start + len` of the file at `path`, or as many of them as it has.
pub fn read_range(path: &str, start: u64, len: usize) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(len);
    read_range_into(path, start, len, &mut data)?;
    Ok(data)
}

/// [`read_range`], after what `data` holds: with room for them reserved by the caller, no other buffer is needed.
pub fn read_range_into(path: &str, start: u64, len: usize, data: &mut Vec<u8>) -> Result<()> {
    read_range_through(path, start, len, data, false)
}

/// [`read_range`] of a reader that keeps the remote files it reads in the external file cache (C++'s
/// `CachingMode::CACHE_REMOTE_ONLY`: the CSV and JSON readers, `read_text` and `read_blob`).
pub fn read_range_cached(path: &str, start: u64, len: usize) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(len);
    read_range_through(path, start, len, &mut data, true)?;
    Ok(data)
}

/// [`read_range_into`] through the external file cache, as [`read_range_cached`].
pub fn read_range_cached_into(path: &str, start: u64, len: usize, data: &mut Vec<u8>) -> Result<()> {
    read_range_through(path, start, len, data, true)
}

fn read_range_through(path: &str, start: u64, len: usize, data: &mut Vec<u8>, cached: bool) -> Result<()> {
    let file = CachingFile::open(&expand_path(path), cached)?;
    let available = usize::try_from(file.size.saturating_sub(start)).unwrap_or(usize::MAX);
    let before = data.len();
    data.resize(before + len.min(available), 0);
    let read = file.read_at(&mut data[before..], start)?;
    data.truncate(before + read);
    crate::execution::profiler::track_read(read);
    Ok(())
}

/// `CachingFileSystem::OpenFile`: the instance's external file cache, of the statement or of the query's pool.
pub(crate) fn external_file_cache() -> Arc<crate::storage::external_file_cache::ExternalFileCache> {
    crate::storage::external_file_cache::current()
        .unwrap_or_else(|| crate::execution::temporary::current().pool().external_file_cache())
}

/// `ReconcileCacheAfterRead` of a read of `entry` through `cache` by a handle whose file is `file` (`None` where it was
/// not opened: the read was all cached). Only a remote file's handle learns anything from its reads (a deadline the
/// server's answer made earlier); a local one's version is what its open found.
pub(crate) fn reconcile_after_read(
    cache: &crate::storage::external_file_cache::ExternalFileCache,
    entry: &crate::storage::external_file_cache::CachedFile,
    file: Option<&FileReader>,
) {
    if let Some(file) = file
        && pintaildb_common::file_system::is_remote(file.path())
        && let Some(current) = file.version()
    {
        cache.reconcile(entry, &current);
    }
}

/// `CachingFileHandle::GetFileSize` and `GetLastModifiedTime` of a remote file that the external file cache holds
/// and does not validate: the size and modification time it was cached at, without opening the file. `None` where
/// the file has to be opened to know them.
pub fn cached_file_stats(path: &str) -> Option<(u64, Option<i64>)> {
    if !pintaildb_common::file_system::is_remote(path) || check_access(path).is_err() {
        return None;
    }
    let (entry, size) = external_file_cache().open_cached(path)?;
    Some((size, entry.last_modified()))
}

/// `CachingFileSystemWrapper` (`CACHE_REMOTE_ONLY`): a file opened for reading, whose reads of a remote file go
/// through the instance's external file cache (`CachingFileHandle::Read`) when the reader asks for it and the cache
/// keeps the file; its blocks are dropped where the file is not the version they were read from. Where the cache
/// does not validate the file and holds blocks of it, the file is opened only when a read misses the cache.
struct CachingFile {
    path: String,
    file: std::sync::OnceLock<FileReader>,
    size: u64,
    cache: Option<(
        Arc<crate::storage::external_file_cache::ExternalFileCache>,
        Arc<crate::storage::external_file_cache::CachedFile>,
    )>,
}

impl CachingFile {
    fn open(path: &str, cached: bool) -> Result<Self> {
        // what the cache holds is not opened again
        check_access(path)?;
        let instance = (cached && pintaildb_common::file_system::is_remote(path)).then(external_file_cache);
        if let Some(instance) = &instance
            && let Some((entry, size)) = instance.open_cached(path)
        {
            return Ok(Self {
                path: path.to_string(),
                file: std::sync::OnceLock::new(),
                size,
                cache: Some((Arc::clone(instance), entry)),
            });
        }
        let file = FileReader::open(path)?;
        let mut size = file.size();
        let mut cache = None;
        if let Some(instance) = instance
            && let Some((entry, cached_size)) = instance.open(path, file.version())
        {
            size = cached_size;
            cache = Some((instance, entry));
        }
        Ok(Self {
            path: path.to_string(),
            file: std::sync::OnceLock::from(file),
            size,
            cache,
        })
    }

    /// `GetFileHandle`: the file, opened now if it was not.
    fn file(&self) -> Result<&FileReader> {
        if let Some(file) = self.file.get() {
            return Ok(file);
        }
        let file = FileReader::open(&self.path)?;
        Ok(self.file.get_or_init(|| file))
    }

    /// Fills `buffer` from `offset`, as far as the file goes; the number of bytes read.
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> Result<usize> {
        let Some((cache, entry)) = &self.cache else {
            return self.file()?.handle.read_at(buffer, offset);
        };
        let data = cache.read(entry, offset, buffer.len() as u64, &[], &mut |pos, len| {
            let mut block = vec![0u8; usize::try_from(len).unwrap_or(usize::MAX)];
            let read = self.file()?.handle.read_at(&mut block, pos)?;
            block.truncate(read);
            Ok(bytes::Bytes::from(block))
        })?;
        reconcile_after_read(cache, entry, self.file.get());
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }
}

/// `GZIP_HEADER_MAXSIZE`: the largest member header the reader takes.
const GZIP_HEADER_MAXSIZE: usize = 1 << 15;

/// `GZipFile::ReadGZIPHeader`, state `EXTRA_LENGTH`: an extra field that makes a member's header
/// larger than `GZIP_HEADER_MAXSIZE` is corruption, for the member that `data` starts with.
fn check_gzip_extra_field(data: &[u8]) -> Result<()> {
    const GZIP_HEADER_MINSIZE: usize = 10;
    const GZIP_FLAG_EXTRA: u8 = 0x04;
    let (Some(&flags), Some(length)) = (data.get(3), data.get(GZIP_HEADER_MINSIZE..GZIP_HEADER_MINSIZE + 2)) else {
        return Ok(());
    };
    let extra = usize::from(u16::from_le_bytes([length[0], length[1]]));
    if flags & GZIP_FLAG_EXTRA != 0 && GZIP_HEADER_MINSIZE + 2 + extra >= GZIP_HEADER_MAXSIZE {
        return Err(Error::new(
            ErrorKind::DataCorruption,
            format!("Extra field resulting in GZIP header larger than defined maximum ({GZIP_HEADER_MAXSIZE})"),
        ));
    }
    Ok(())
}

/// `GZipFileSystem::BUFFER_SIZE`, the input buffer of a GZIP file.
const GZIP_IN_BUFFER_SIZE: usize = 1 << 15;

/// `ZSTD_DStreamInSize`: a block and its header, the input buffer of a ZSTD file.
const ZSTD_IN_BUFFER_SIZE: usize = (1 << 17) + 3;

pub fn read_file(path: &str, compression: Compression) -> Result<Vec<u8>> {
    read_file_through(path, compression, false)
}

/// [`read_file`] of a reader that keeps the remote files it reads in the external file cache, as
/// [`read_range_cached`].
pub fn read_file_cached(path: &str, compression: Compression) -> Result<Vec<u8>> {
    read_file_through(path, compression, true)
}

fn read_file_through(path: &str, compression: Compression, cached: bool) -> Result<Vec<u8>> {
    check_compression(path, compression)?;
    let expanded = expand_path(path);
    check_access(&expanded)?;
    let data = if pintaildb_common::file_system::is_remote(&expanded) || is_file(&expanded) {
        let file = CachingFile::open(&expanded, cached)?;
        let mut data = vec![0; usize::try_from(file.size).unwrap_or(usize::MAX)];
        let read = file.read_at(&mut data, 0)?;
        data.truncate(read);
        // a file that the system makes as it is read (`/proc`) says that it has no bytes
        if data.is_empty() && !pintaildb_common::file_system::is_remote(&expanded) {
            data = std::fs::read(&expanded).unwrap_or_default();
        }
        data
    } else {
        // a pipe or a device (`/dev/stdin`) has no size, and is read to its end as a stream; what is not there
        // fails as it did
        std::fs::read(&expanded).map_err(|e| io_error(format!("Cannot open file \"{path}\": {e}")))?
    };
    let compression = compression.for_path(path);
    crate::logging::log_file_system(path, "OPEN", None);
    // `CompressedFile::ReadData`: a compressed file is read in the input buffers of its codec (`InBufferSize`),
    // a file of no compression at once
    let chunk = match compression {
        Compression::Gzip => GZIP_IN_BUFFER_SIZE,
        Compression::Zstd => ZSTD_IN_BUFFER_SIZE,
        _ => data.len().max(1),
    };
    let mut offset = 0;
    while offset < data.len() || offset == 0 {
        let size = chunk.min(data.len() - offset);
        crate::logging::log_file_system(path, "READ", Some((size as i64, offset as u64)));
        offset += size;
        if size == 0 {
            break;
        }
    }
    crate::execution::profiler::track_read(data.len());
    crate::logging::log_file_system(path, "CLOSE", None);
    match compression {
        Compression::Gzip => {
            if !data.starts_with(&[0x1f, 0x8b]) {
                return Err(io_error(format!("Input is not a GZIP stream: {path}")));
            }
            // member by member, as `GZipFile` reads them, so each member's header is checked
            let mut result = Vec::new();
            let mut rest: &[u8] = &data;
            while !rest.is_empty() {
                check_gzip_extra_field(rest)?;
                let mut member = flate2::bufread::GzDecoder::new(rest);
                std::io::Read::read_to_end(&mut member, &mut result)
                    .map_err(|e| io_error(format!("Failed to decompress GZIP file \"{path}\": {e}")))?;
                rest = member.into_inner();
            }
            Ok(result)
        }
        Compression::Zstd => zstd::stream::decode_all(data.as_slice())
            .map_err(|e| io_error(format!("Failed to decompress ZSTD file \"{path}\": {e}"))),
        _ => Ok(data),
    }
}

fn file_search_path() -> Arc<[String]> {
    FILE_SYSTEM.with(|current| {
        current
            .borrow()
            .as_ref()
            .map_or_else(|| Arc::from([]), |files| files.search_path.clone())
    })
}

/// `FileSystem::GetHomeDirectory`: the `home_directory` setting of the statement this thread works for, else `HOME`.
pub fn home_directory() -> String {
    FILE_SYSTEM
        .with(|current| current.borrow().as_ref().and_then(|files| files.home_directory.clone()))
        .unwrap_or_else(|| std::env::var("HOME").unwrap_or_default())
}

/// `GetFileUrlOffset`: where the path of a `file:` URL starts, or 0.
fn file_url_offset(path: &str) -> usize {
    let bytes = path.as_bytes();
    if !path.starts_with("file:/") {
        return 0;
    }
    if bytes.get(6) != Some(&b'/') {
        return 5;
    }
    if bytes.get(7) == Some(&b'/') {
        return 7;
    }
    if path.get(7..17) == Some("localhost/") {
        return 16;
    }
    0
}

/// `FileSystem::ExpandPath`: a leading `~` is the home directory, and a `file:` URL its path.
pub fn expand_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~') {
        return format!("{}{rest}", home_directory());
    }
    let offset = file_url_offset(path);
    if offset > 0 {
        return path[offset..].to_string();
    }
    path.to_string()
}

/// `FileSystem::IsRemoteFile`, by its scheme.
fn is_remote(path: &str) -> bool {
    path.contains("://")
}

/// `FileSystem::CanonicalizePath`: `.` and empty segments dropped, `..` resolved, without the file
/// system (symbolic links are not followed).
pub fn canonicalize_path(path: &str) -> String {
    if is_remote(path) {
        return path.to_string();
    }
    let mut stack: Vec<&str> = Vec::new();
    for element in path.split('/') {
        match element {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            _ => stack.push(element),
        }
    }
    let mut result = String::new();
    if path.starts_with('/') {
        result.push('/');
    }
    result += &stack.join("/");
    result
}

/// `DBConfig::SanitizeAllowedPath`.
pub fn sanitize_allowed_path(path: &str) -> String {
    canonicalize_path(&expand_path(path))
}

/// What a database with `enable_external_access` off may still read and write
/// (`allowed_paths` and `allowed_directories`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileAccess {
    pub paths: std::collections::BTreeSet<String>,
    /// each ending in `/`
    pub directories: std::collections::BTreeSet<String>,
}

impl FileAccess {
    /// `DBConfig::CanAccessFile`.
    pub fn can_access(&self, input: &str, directory: bool) -> bool {
        let mut path = sanitize_allowed_path(input);
        if self.paths.contains(&path) {
            return true;
        }
        if directory && !path.ends_with('/') {
            path.push('/');
        }
        self.directories
            .iter()
            .any(|allowed| path.starts_with(allowed.as_str()))
    }

    /// Whether `allowed_paths` has `name` itself: a file, or a pattern or folder that stands for what it finds.
    fn lists(&self, name: &str) -> bool {
        self.paths.contains(&sanitize_allowed_path(name))
    }

    /// `OpenerFileSystem::VerifyCanAccessFile` and `VerifyCanAccessDirectory`.
    pub fn check(&self, path: &str, directory: bool) -> Result<()> {
        if self.can_access(path, directory) {
            return Ok(());
        }
        Err(self.refused(path, directory))
    }

    /// The error of `path`, which may not be read or written.
    fn refused(&self, path: &str, directory: bool) -> Error {
        Error::new(
            ErrorKind::Permission,
            format!(
                "Cannot access {} \"{path}\" - file system operations are disabled by configuration",
                if directory { "directory" } else { "file" }
            ),
        )
    }
}

/// `OpenerFileSystem::VerifyCanAccessExtension`: what ends with `.pintaildb_extension`, or has a
/// `.pintaildb_extension.` part, is written only by INSTALL. The file name is matched without case, as
/// the C++ baseline does: macOS and Windows file systems ignore case by default.
pub fn verify_not_extension(path: &str) -> pintaildb_common::Result<()> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_lowercase();
    if name.ends_with(".pintaildb_extension") || name.contains(".pintaildb_extension.") {
        return Err(pintaildb_common::Error::new(
            pintaildb_common::ErrorKind::Permission,
            format!(
                "File '{path}' cannot be opened for writing since files ending with '.pintaildb_extension' are \
                 reserved for PintailDB extensions, and these can only be installed through the INSTALL command"
            ),
        ));
    }
    Ok(())
}
