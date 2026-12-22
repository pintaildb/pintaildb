//! `DatabaseFilePathManager` (cpp-baseline/src/main/database_file_path_manager.cpp @ rust-port-baseline): the database
//! files this process has open, so that none is open twice.
//!
//! Two databases on one file would each keep their own catalog, free blocks and log, and the one to write its
//! checkpoint last would undo the other's commits. And as a checkpoint ends by deleting the log, a commit that the
//! other one was just writing to it would be confirmed and nowhere on the disk. The file's lock can't tell them apart,
//! as it belongs to the process. So a file is taken here before it is opened, and let go once the database that had it
//! has closed, its last checkpoint included. In C++ only databases of one instance (or one instance cache) share a
//! manager; here all of the process do.

use crate::DatabaseInstance;
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Duration;

/// Who has a file open (`DatabasePathInfo`).
struct Holder {
    id: u64,
    name: String,
    read_only: bool,
    /// the database it is attached to, by [`DatabaseInstance`]'s number
    home: Option<u64>,
    state: State,
    /// the database, once it has been opened
    instance: Weak<DatabaseInstance>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Opening,
    Open,
    /// gone by name, while statements or transactions still use it
    Detached,
    /// a thread writes its last checkpoint
    Closing,
}

impl Holder {
    /// Whether the file is about to be free, with nobody to wait for but the thread that closes it.
    fn is_closing(&self) -> bool {
        self.state == State::Closing || (self.state != State::Opening && self.instance.strong_count() == 0)
    }
}

#[derive(Default)]
struct OpenFiles {
    files: HashMap<PathBuf, Vec<Holder>>,
    next: u64,
}

static FILES: LazyLock<Mutex<OpenFiles>> = LazyLock::new(Mutex::default);
/// a file was let go
static FREED: Condvar = Condvar::new();

fn files() -> MutexGuard<'static, OpenFiles> {
    FILES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `GetCacheKey`: the file's absolute path with links resolved (as far as it exists), in lower case where file names
/// ignore case; a remote path as it is.
pub fn file_key(path: &Path) -> PathBuf {
    if pintaildb_common::file_system::is_remote(&path.to_string_lossy()) {
        return path.to_path_buf();
    }
    let absolute = std::fs::canonicalize(path).unwrap_or_else(|_| {
        // a file that isn't there yet: its folder's path, which is, and its name
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        match (absolute.parent(), absolute.file_name()) {
            (Some(parent), Some(name)) => std::fs::canonicalize(parent)
                .map(|parent| parent.join(name))
                .unwrap_or(absolute),
            _ => absolute,
        }
    });
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(absolute.to_string_lossy().to_lowercase())
    } else {
        absolute
    }
}

/// `DatabaseManager::IsAttachedDatabaseFile`, for all databases of the process: whose file `path` is, as the end of an
/// error message, when it is a database file that is open here, or one of its logs. `home` is the database of the
/// connection that asks. Remote files are not looked for, as none is open to be written.
pub(crate) fn owner(path: &Path, home: &Arc<DatabaseInstance>) -> Option<String> {
    if pintaildb_common::file_system::is_remote(&path.to_string_lossy()) {
        return None;
    }
    let key = file_key(path);
    let mut keys = vec![key.clone()];
    // a log is next to the path its database was opened by, which can be a link to the file; and it can be a link itself
    for log in [path, &key] {
        let name = log.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        for suffix in [".wal", ".wal.checkpoint", ".wal.recovery"] {
            if let Some(database) = name.strip_suffix(suffix).filter(|database| !database.is_empty()) {
                keys.push(file_key(&log.with_file_name(database)));
            }
        }
    }
    let open = files();
    #[cfg(unix)]
    {
        // another name of the same file (a hard link)
        use std::os::unix::fs::MetadataExt;
        let id = |path: &Path| std::fs::metadata(path).ok().map(|file| (file.dev(), file.ino()));
        if let Some(asked) = id(path).filter(|_| !open.files.contains_key(&key)) {
            keys.extend(open.files.keys().filter(|open| id(open) == Some(asked)).cloned());
        }
    }
    let holders = || keys.iter().filter_map(|key| open.files.get(key)).flatten();
    let is_own = |holder: &&Holder| holder.home == Some(home.number) || holder.instance.as_ptr() == Arc::as_ptr(home);
    let holder = holders().find(is_own).or_else(|| holders().next())?;
    Some(if holder.is_closing() || holder.state == State::Detached {
        format!(
            "the file belongs to database \"{}\", which is still being closed. Try again once the statements and \
             transactions that use it have ended.",
            holder.name
        )
    } else if is_own(&holder) {
        "the file belongs to an attached database".to_string()
    } else {
        format!(
            "the file belongs to database \"{}\", which this process has open",
            holder.name
        )
    })
}

/// A database file in `folder`, or in a folder below it, that this process has open.
pub(crate) fn open_below(folder: &Path) -> Option<PathBuf> {
    if pintaildb_common::file_system::is_remote(&folder.to_string_lossy()) {
        return None;
    }
    let folder = file_key(folder);
    files().files.keys().find(|file| file.starts_with(&folder)).cloned()
}

/// A file this process has open, or is opening: nobody else can open it until this goes away.
#[derive(Debug)]
pub(crate) struct OpenFile {
    key: PathBuf,
    id: u64,
}

/// Who asks for a file.
#[derive(Clone, Copy)]
pub(crate) enum Asker {
    /// a database opened on its own
    Open,
    /// `ATTACH` to the database of this number, with IF NOT EXISTS or without
    Attach { home: u64, if_not_exists: bool },
}

/// Why a file can't be had.
#[derive(Debug)]
pub(crate) enum Taken {
    /// `InsertDatabasePathResult::ALREADY_EXISTS`: it is being attached under this very name, or was just now
    Attached,
    Conflict(Error),
}

impl OpenFile {
    /// `DatabaseFilePathManager::InsertDatabasePath`: takes the file at `path` for the database `name`. Several can have
    /// a file that all of them only read. A database opened on its own waits for one that is closing, as
    /// `DBInstanceCache` does; any other conflict is an error.
    pub(crate) fn take(path: &Path, name: &str, read_only: bool, asker: Asker) -> std::result::Result<Self, Taken> {
        // a remote file is never written
        let read_only = read_only || pintaildb_common::file_system::is_remote(&path.to_string_lossy());
        let mut key = file_key(path);
        let mut open = files();
        loop {
            let holders = open.files.get(&key).map_or(&[][..], Vec::as_slice);
            let Some(holder) = holders.iter().find(|holder| !(read_only && holder.read_only)) else {
                break;
            };
            let conflict = |what: String| {
                Err(Taken::Conflict(Error::new(
                    ErrorKind::ResourceInUse,
                    format!(
                        "Unique file handle conflict: Cannot attach {name} - the database file \"{}\" is {what}",
                        path.display()
                    ),
                )))
            };
            match asker {
                Asker::Open if holder.is_closing() => {}
                _ if holder.is_closing() || holder.state == State::Detached => {
                    return conflict(
                        "in the process of being detached. Try again once the statements and transactions that use it \
                         have ended."
                            .into(),
                    );
                }
                Asker::Attach {
                    home,
                    if_not_exists: true,
                } if holder.home == Some(home) && holder.name.eq_ignore_ascii_case(name) => {
                    return Err(Taken::Attached);
                }
                Asker::Attach { .. } => {
                    return conflict(format!(
                        "already attached by database \"{}\". Use that database, or close or detach it first.",
                        holder.name
                    ));
                }
                Asker::Open => {
                    return conflict(format!(
                        "already attached by database \"{}\" in this process. Make another connection to that database \
                         instead of opening the file again, or close it first.",
                        holder.name
                    ));
                }
            }
            // (not for ever, as a database can also stop being closed: by going away)
            open = FREED
                .wait_timeout(open, Duration::from_millis(50))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
            key = file_key(path);
        }
        let id = open.next;
        open.next += 1;
        open.files.entry(key.clone()).or_default().push(Holder {
            id,
            name: name.to_string(),
            read_only,
            home: match asker {
                Asker::Open => None,
                Asker::Attach { home, .. } => Some(home),
            },
            state: State::Opening,
            instance: Weak::new(),
        });
        Ok(Self { key, id })
    }

    fn change(&self, change: impl FnOnce(&mut Holder)) {
        let mut open = files();
        let holders = open.files.get_mut(&self.key);
        if let Some(holder) = holders.and_then(|holders| holders.iter_mut().find(|holder| holder.id == self.id)) {
            change(holder);
        }
    }

    /// `instance` is the database that has the file.
    pub(crate) fn opened(&self, instance: Weak<DatabaseInstance>) {
        self.change(|holder| {
            holder.instance = instance;
            holder.state = State::Open;
        });
    }

    /// `DatabaseFilePathManager::DetachDatabase`: the database is gone by name, but not closed yet.
    pub(crate) fn detached(&self) {
        self.change(|holder| holder.state = State::Detached);
    }

    /// The database is being closed.
    pub(crate) fn closing(&self) {
        self.change(|holder| holder.state = State::Closing);
    }
}

impl Drop for OpenFile {
    /// `DatabaseFilePathManager::EraseDatabasePath`
    fn drop(&mut self) {
        let mut open = files();
        if let Some(holders) = open.files.get_mut(&self.key) {
            holders.retain(|holder| holder.id != self.id);
            if holders.is_empty() {
                open.files.remove(&self.key);
            }
        }
        drop(open);
        FREED.notify_all();
    }
}

/// [`OpenFile::take`] for a database opened on its own.
pub(crate) fn take_to_open(path: &Path, name: &str, read_only: bool) -> Result<OpenFile> {
    OpenFile::take(path, name, read_only, Asker::Open).map_err(|taken| match taken {
        Taken::Conflict(error) => error,
        Taken::Attached => Error::new(
            ErrorKind::Internal,
            "only ATTACH IF NOT EXISTS waits for another ATTACH",
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_of_files() {
        let home = DatabaseInstance::new();
        let path = std::env::temp_dir().join(format!("pintail-owner-{}.db", std::process::id()));
        let log = path.with_extension("db.wal");
        assert_eq!(owner(&path, &home), None);
        let file = take_to_open(&path, "a", false).unwrap();
        assert!(owner(&path, &home).unwrap().contains("this process has open"));
        file.opened(Arc::downgrade(&home));
        assert_eq!(owner(&log, &home).unwrap(), "the file belongs to an attached database");
        // its last checkpoint is being written
        file.closing();
        assert!(owner(&path, &home).unwrap().contains("is still being closed"));
        assert!(owner(&log, &home).unwrap().contains("is still being closed"));
        drop(file);
        assert_eq!(owner(&path, &home), None);
        // a remote file is only read
        let remote = Path::new("s3://bucket/a.db");
        let file = take_to_open(remote, "a", true).unwrap();
        assert_eq!(owner(remote, &home), None);
        drop(file);
    }
}
