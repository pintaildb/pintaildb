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
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, Weak};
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
