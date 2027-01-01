// Ported from cpp-baseline/src/include/pintaildb/common/file_system.hpp, cpp-baseline/src/common/file_system.cpp,
// cpp-baseline/src/include/pintaildb/common/file_opener.hpp and cpp-baseline/src/common/virtual_file_system.cpp
// @ rust-port-baseline
//
//! The file systems of a database instance (docs/OBJECT_STORAGE_DESIGN.md §4.1): [`FileSystem`] and its open
//! files, [`FileHandle`], the local one ([`LocalFileSystem`]), and [`VirtualFileSystem`], which holds them and
//! gives each path to the one that takes it, as C++'s `VirtualFileSystem` does.
//!
//! Differences from C++, by design: a handle reads and writes at an offset only, with no position of its own, so
//! that one handle can be read from many threads; pipes and compressed files, which C++ reads in sequence, are
//! read by their callers (`execution/file_system.rs`). The [`FileOpener`] is what C++'s is: the client's state
//! (its settings) brought down to the file system, which knows nothing of the client.

pub mod download_cache;
mod local;
pub mod metadata_cache;
mod virtual_fs;

pub use download_cache::{Download, DownloadCache};
pub use local::{LocalFileSystem, shared_local_file};
pub use metadata_cache::{CachedMetadata, MetadataCache, MetadataCacheMode, ObjectVersion};
pub use virtual_fs::VirtualFileSystem;

use crate::value::Value;
use crate::{Error, ErrorKind, Result};

/// What remote servers sent in answer to the requests of this thread, since it started: who times a read compares it
/// before and after, as a read that a cache serves asks no server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteAnswers {
    /// the bytes of their bodies
    pub bytes: u64,
    /// the answers before which, or with which, a server asked for fewer requests
    pub throttled: u64,
}

thread_local! {
    static REMOTE_ANSWERS: std::cell::Cell<RemoteAnswers> = const {
        std::cell::Cell::new(RemoteAnswers { bytes: 0, throttled: 0 })
    };
}

impl RemoteAnswers {
    /// Those of this thread so far.
    pub fn of_this_thread() -> Self {
        REMOTE_ANSWERS.with(std::cell::Cell::get)
    }

    /// Counts an answer with a body of `bytes`, which this thread waited for.
    pub fn count(bytes: u64, throttled: bool) {
        REMOTE_ANSWERS.with(|answers| {
            let Self {
                bytes: all,
                throttled: times,
            } = answers.get();
            answers.set(Self {
                bytes: all.wrapping_add(bytes),
                throttled: times.wrapping_add(u64::from(throttled)),
            });
        });
    }
}

/// `FileOpenFlags`: what an open is for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    /// `FILE_FLAGS_FILE_CREATE`: create the file if it is not there
    pub create: bool,
    /// `FILE_FLAGS_FILE_CREATE_NEW`: create it, emptied if it is there
    pub create_new: bool,
    /// `FILE_FLAGS_APPEND`
    pub append: bool,
}

impl OpenFlags {
    /// `FileFlags::FILE_FLAGS_READ`.
    pub const READ: Self = Self {
        read: true,
        write: false,
        create: false,
        create_new: false,
        append: false,
    };

    /// `FILE_FLAGS_WRITE | FILE_FLAGS_FILE_CREATE_NEW`: a file written from its start.
    pub const WRITE_NEW: Self = Self {
        read: false,
        write: true,
        create: false,
        create_new: true,
        append: false,
    };
}

/// `FileMetadata`: what `Stats` gives of a path without opening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStats {
    pub size: u64,
    /// microseconds since the epoch, if the file system knows it
    pub last_modified: Option<i64>,
    pub is_directory: bool,
}

/// `FileOpener`: the state of the client whose statement opens a file.
pub trait FileOpener {
    /// `TryGetCurrentSetting`: the setting's value for the client, if it has one.
    fn setting(&self, _name: &str) -> Option<Value> {
        None
    }

    /// `TryGetCurrentUserSetting`: the setting's value for the client where it was set (`SET`, locally or globally),
    /// `None` where it has its default.
    fn user_setting(&self, _name: &str) -> Option<Value> {
        None
    }

    /// `KeyValueSecretReader`: the client's secret whose scope matches `path` best, of the first of `types` that has
    /// one for it.
    fn secret(&self, _path: &str, _types: &[&str]) -> crate::Result<Option<SecretValues>> {
        Ok(None)
    }

    /// Whether a URL may have credentials in it: not where the client's database refuses them. Its settings and its
    /// secrets have none then.
    fn takes_credentials(&self) -> bool {
        true
    }

    /// The opener that `path` is read with in place of this one, where the client's database has rights of its own to
    /// it, which are not the client's; an error where the path may not name what it seems to. The file system of the
    /// database asks, for each path, and lets such files only be read.
    fn granted(&self, _path: &str) -> crate::Result<Option<std::sync::Arc<dyn FileOpener + Send + Sync>>> {
        Ok(None)
    }

    /// What refreshes the client's secrets (httpfs's `TryRefreshS3SecretForPath`), for as long as the requests of a
    /// file need it, which can be after the statement that opened it; `None` if its secrets cannot be refreshed.
    fn secret_refresher(&self) -> Option<SecretRefresher> {
        None
    }

    /// The counters the remote file systems add the requests of this client to: those of its database.
    fn remote_stats(&self) -> Option<std::sync::Arc<RemoteStats>> {
        None
    }

    /// `TryGetMetadataCache`: where the remote file systems keep what they learn of files, by
    /// `enable_http_metadata_cache` the database's (across queries) or the query's; `None` for no cache.
    fn metadata_cache(&self) -> Option<std::sync::Arc<MetadataCache>> {
        None
    }

    /// `HTTPState::TryGetState`: the query's whole-file downloads, shared by the handles it opens; `None` for none.
    fn download_cache(&self) -> Option<std::sync::Arc<DownloadCache>> {
        None
    }

    /// `HTTPState::TryGetState`: the counters of the requests this client's statement sends over HTTP(S) and S3, which
    /// its analyzed plans show from now on; `None` for none.
    fn http_state(&self) -> Option<std::sync::Arc<HttpCounters>> {
        None
    }

    /// `AzureHTTPState::TryGetState`: the counters of the requests this client's statement sends to Azure, which its
    /// analyzed plans show from now on; `None` for none.
    fn azure_http_state(&self) -> Option<std::sync::Arc<HttpCounters>> {
        None
    }

    /// `HTTPParams::logger`: where the HTTP client logs the requests of this client's statement; `None` for nowhere.
    fn http_logger(&self) -> Option<std::sync::Arc<dyn HttpLogger>> {
        None
    }
}

/// The logger of a statement as the HTTP client logs to it (`HTTPUtil::LogRequest`): what it lives below cannot name
/// the log manager, so this is what it is given.
pub trait HttpLogger: Send + Sync {
    /// `ShouldLog(HTTPLogType::NAME, HTTPLogType::LEVEL)`: whether requests are logged at all.
    fn should_log(&self) -> bool;
    /// `HTTPParams::ShouldRedactLogs` (`redact_http_logs`): whether header values, user info and query strings are
    /// left out of what is logged.
    fn redact(&self) -> bool;
    /// `WriteLog(HTTPLogType::NAME, HTTPLogType::LEVEL, message)`; failing to log does not fail the request.
    fn log(&self, message: &str);
    /// `PINTAILDB_LOG_WARNING(params.logger, message)`: a warning in the statement's log, an error where
    /// `warnings_as_errors` makes it one.
    fn warn(&self, _message: &str) -> crate::Result<()> {
        Ok(())
    }
}

/// What a database's remote file systems did: bytes and requests over HTTP(S) and S3, counted as they end.
#[derive(Debug, Default)]
pub struct RemoteStats {
    /// bytes of response bodies
    pub bytes_read: std::sync::atomic::AtomicU64,
    /// bytes of request bodies sent
    pub bytes_written: std::sync::atomic::AtomicU64,
    /// requests answered with a status below 400
    pub requests_ok: std::sync::atomic::AtomicU64,
    /// requests that failed: a status of 400 or more, or no answer, after their retries
    pub requests_failed: std::sync::atomic::AtomicU64,
    /// attempts made again (`http_retries`)
    pub retries: std::sync::atomic::AtomicU64,
}

impl RemoteStats {
    /// Counts a request that ended: its answer's status (none without one), the bytes it read and sent, and its
    /// retries.
    pub fn count(&self, status: Option<u16>, read: u64, written: u64, retries: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.bytes_read.fetch_add(read, Relaxed);
        self.bytes_written.fetch_add(written, Relaxed);
        self.retries.fetch_add(retries, Relaxed);
        match status {
            Some(status) if status < 400 => self.requests_ok.fetch_add(1, Relaxed),
            _ => self.requests_failed.fetch_add(1, Relaxed),
        };
    }
}

/// The requests of one statement by method, and the bytes of their bodies (`HTTPState`, `AzureHTTPState`).
#[derive(Debug, Default)]
pub struct HttpCounters {
    pub head: std::sync::atomic::AtomicU64,
    pub get: std::sync::atomic::AtomicU64,
    pub put: std::sync::atomic::AtomicU64,
    pub post: std::sync::atomic::AtomicU64,
    pub delete: std::sync::atomic::AtomicU64,
    pub bytes_received: std::sync::atomic::AtomicU64,
    pub bytes_sent: std::sync::atomic::AtomicU64,
}

impl HttpCounters {
    /// `Reset`, for the next statement.
    pub fn reset(&self) {
        for counter in [
            &self.head,
            &self.get,
            &self.put,
            &self.post,
            &self.delete,
            &self.bytes_received,
            &self.bytes_sent,
        ] {
            counter.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// A secret as a file system reads it (`KeyValueSecret`): its name, type and keys.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SecretValues {
    pub name: String,
    pub secret_type: String,
    /// `GetProvider`
    pub provider: String,
    /// by key, lower case
    pub values: Vec<(String, Value)>,
}

/// Refreshes the best secrets of `types` for `path` that can be (a `credential_chain` secret with `refresh_info`) and
/// gives the best secret for the path then, of the first of `types` that has one; `None` if none was refreshed.
pub type SecretRefresher = std::sync::Arc<dyn Fn(&str, &[&str]) -> crate::Result<Option<SecretValues>> + Send + Sync>;

/// The files of a glob as they are found ([`FileSystem::glob_files`]): `LazyMultiFileList::ExpandNextPath`.
pub trait GlobFiles: Send {
    /// The next files found, in order; `None` once there are no more. A batch may be empty while more may come.
    fn next_files(&mut self) -> Result<Option<Vec<String>>>;

    /// A glob that goes on from where this one is, without listing the directories that `wanted` is false for, where
    /// it can; this one stays as it is. It may still give files of such directories. `None` where every file is listed
    /// whatever is wanted.
    fn pruned(&self, _wanted: &DirectoryFilter) -> Option<Box<dyn GlobFiles>> {
        None
    }

    /// Whether [`GlobFiles::pruned`] has left out directories that were not listed, so that nobody knows their files.
    fn left_out(&self) -> bool {
        false
    }
}

/// Whether files below a directory may be wanted, by its path as the glob gives the files', ending in `/`.
pub type DirectoryFilter = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// [`GlobFiles`] of files found all at once.
#[derive(Debug, Default)]
pub struct FoundFiles(pub Option<Vec<String>>);

impl GlobFiles for FoundFiles {
    fn next_files(&mut self) -> Result<Option<Vec<String>>> {
        Ok(self.0.take())
    }
}

/// The error for `what`, which a client gave where its database takes no credentials from its clients
/// ([`FileOpener::takes_credentials`]).
pub fn credentials_refused(what: &str) -> crate::Error {
    crate::Error::new(
        crate::ErrorKind::Permission,
        format!("{what} is not allowed: this database takes no credentials for remote files from its clients"),
    )
}

/// An opener with no client: every setting at its default.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoOpener;

impl FileOpener for NoOpener {}

/// `FileHandle`: an open file, read and written at an offset.
pub trait FileHandle: Send + Sync {
    /// The path it was opened with.
    fn path(&self) -> &str;

    /// Reads into `buf` from `offset`, until `buf` is full or the file ends: the bytes read.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize>;

    /// Writes all of `buf` at `offset`.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()>;

    /// `GetFileSize`.
    fn size(&self) -> Result<u64>;

    /// `GetLastModifiedTime`, in microseconds since the epoch, if the file system knows it.
    fn last_modified(&self) -> Result<Option<i64>>;

    /// `GetVersionTag`: what changes when the file does (the ETag of a remote file), or "" if there is none.
    fn version_tag(&self) -> Result<String> {
        Ok(String::new())
    }

    /// `GetCacheValidUntil`: until when the file system said the bytes read may be reused by a cache, in microseconds
    /// since 1970 (an HTTP answer's `Cache-Control` or `Expires`); `i64::MIN` where they may not be reused at all,
    /// `None` where it said nothing.
    fn cache_valid_until(&self) -> Option<i64> {
        None
    }

    /// `FileSync`.
    fn sync(&self) -> Result<()>;

    /// `Truncate`.
    fn truncate(&self, len: u64) -> Result<()>;

    /// `OnDiskFile`: whether it is a file of the local disk.
    fn on_disk(&self) -> bool;
}

/// `FileSystem`.
pub trait FileSystem: Send + Sync {
    /// `GetName`, as `disabled_filesystems` names it.
    fn name(&self) -> &str;

    /// `CanHandleFile`: whether `path` is one of this file system's. The local one takes what no other does, and
    /// says no to every path here.
    fn can_handle(&self, path: &str) -> bool;

    /// What the file system keeps of the database's settings that [`FileSystem::can_handle`] depends on, as C++'s
    /// `CanHandleFile` reads them from `DBConfig` (`s3_url_scheme_aliases`): given the settings a statement starts
    /// with, before it routes a path. Nothing by default.
    fn apply_settings(&self, _opener: &dyn FileOpener) {}

    /// `OpenFile`.
    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>>;

    /// `Glob`, of one pattern: the files it names, sorted. `*`, `?` and `[...]` match within one segment of the
    /// path and `**` any number of directories.
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>>;

    /// `GlobFilesExtended`: [`FileSystem::glob`] as the files are found, a batch at a time (`LazyMultiFileList`), for
    /// a caller that may not need them all. A file system that lists a page at a time (S3) asks for the next page
    /// only when the caller wants more; by default the batch is all of [`FileSystem::glob`].
    fn glob_files(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Box<dyn GlobFiles>> {
        Ok(Box::new(FoundFiles(Some(self.glob(pattern, opener)?))))
    }

    /// The right to read each of `paths` for `lifetime`, for another process, with the rights of the client of
    /// `opener`; in the order of `paths`. None where that cannot be given without giving more: credentials, or rights
    /// that do not end. With `look`, the store is asked of one file of each place (bucket or host) and set of
    /// credentials, which says what it found, and finds out what the others need (the region of a bucket).
    fn read_grants(
        &self,
        _paths: &[String],
        _lifetime: std::time::Duration,
        _look: bool,
        _opener: &dyn FileOpener,
    ) -> Result<Option<Vec<ReadGrant>>> {
        Ok(None)
    }

    /// `FileExists`: whether `path` is a file (a directory is not).
    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool>;

    /// `DirectoryExists`.
    fn directory_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool>;

    /// `GetStatsIfExists`: the size and time of the file or directory at `path`, or `None` if there is none.
    fn stats(&self, path: &str, opener: &dyn FileOpener) -> Result<Option<FileStats>>;

    /// `IsPipe`.
    fn is_pipe(&self, _path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        Ok(false)
    }

    /// `RemoveFile`.
    fn remove_file(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;

    /// `RemoveFiles`: each of `paths` removed; a file system that can remove several in one request does.
    fn remove_files(&self, paths: &[String], opener: &dyn FileOpener) -> Result<()> {
        for path in paths {
            self.remove_file(path, opener)?;
        }
        Ok(())
    }

    /// `CreateDirectory`.
    fn create_directory(&self, path: &str, opener: &dyn FileOpener) -> Result<()>;
}

/// The right to read one file, for another process that has no credentials: URLs that need nothing more, and are
/// good for a while only. Whoever has them can read the file, so they are not shown.
#[derive(Clone, PartialEq, Eq)]
pub struct ReadGrant {
    /// the file, as the query names it
    pub path: String,
    /// what a GET of it, or of a range of it, is sent to
    pub get: String,
    /// what a HEAD of it is sent to
    pub head: String,
    /// what its store says of the file, where it was asked
    pub seen: Option<FileSeen>,
}

impl std::fmt::Debug for ReadGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadGrant")
            .field("path", &self.path)
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

/// What a store says of a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileSeen {
    pub size: u64,
    /// its version tag (the ETag), or nothing
    pub version: String,
    /// in microseconds since 1970
    pub last_modified: Option<i64>,
}

/// `FileSystem::HasGlob`.
pub fn has_glob(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

/// `Glob` of `file_system.cpp`: whether `name` matches `pattern` of `*`, `?` and `[...]`, within one path segment.
pub fn glob_match(name: &[u8], pattern: &[u8]) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return name.is_empty();
    };
    match first {
        b'*' => (0..=name.len()).any(|skip| glob_match(&name[skip..], rest)),
        b'?' => !name.is_empty() && glob_match(&name[1..], rest),
        b'[' => {
            let Some(end) = rest.iter().skip(1).position(|&c| c == b']').map(|p| p + 1) else {
                return name.first() == Some(&b'[') && glob_match(&name[1..], rest);
            };
            let Some((&c, tail)) = name.split_first() else {
                return false;
            };
            let (negated, set) = match rest[..end].split_first() {
                Some((b'!', set)) => (true, set),
                _ => (false, &rest[..end]),
            };
            let mut found = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == b'-' {
                    found |= (set[i]..=set[i + 2]).contains(&c);
                    i += 3;
                } else {
                    found |= set[i] == c;
                    i += 1;
                }
            }
            found != negated && glob_match(tail, &rest[end + 1..])
        }
        c => name.first() == Some(&c) && glob_match(&name[1..], rest),
    }
}

/// `FileSystem::IsRemoteFile`, by the scheme of the path: any scheme but `file:`, which is local.
pub fn is_remote(path: &str) -> bool {
    path.contains("://") && !path.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
}

/// A time of the file system, in microseconds since the epoch.
pub(crate) fn epoch_micros(time: std::time::SystemTime) -> Option<i64> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_micros()).ok(),
        Err(before) => i64::try_from(before.duration().as_micros()).ok().map(|m| -m),
    }
}

fn io_error(message: String) -> Error {
    Error::new(ErrorKind::Io, message)
}

#[cfg(test)]
mod tests {
    use super::{glob_match, is_remote};

    #[test]
    fn remote_paths() {
        assert!(is_remote("https://host/a.parquet"));
        assert!(is_remote("s3://bucket/a.parquet"));
        assert!(!is_remote("file:///tmp/a.parquet"));
        assert!(!is_remote("FILE:///tmp/a.parquet"));
        assert!(!is_remote("/tmp/a.parquet"));
    }

    #[test]
    fn patterns() {
        assert!(glob_match(b"a.csv", b"*.csv"));
        assert!(glob_match(b"a1.csv", b"a?.csv"));
        assert!(glob_match(b"a1.csv", b"a[0-9].csv"));
        assert!(!glob_match(b"ab.csv", b"a[!a-z].csv"));
        assert!(!glob_match(b"a.tsv", b"*.csv"));
    }
}
