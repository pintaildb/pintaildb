//! `DBInstanceCache` (cpp-baseline/src/main/db_instance_cache.cpp): the databases this process has open, by file, so
//! that opening a file that is open already gives the same database rather than a second one. Two databases on one
//! file would each keep their own catalog and log, and the one to write its checkpoint last would undo the other's
//! commits; the file's lock can't tell them apart, since it belongs to the process.

use crate::Database;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_main::DatabaseInstance;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};

/// `DatabaseCacheEntry`: a database the cache opened.
struct Entry {
    instance: Weak<DatabaseInstance>,
    /// held by the database until it has gone: while this is alive and `instance` is not, the database is shutting
    /// down (writing its checkpoint), and the file is not to be opened again yet
    alive: Weak<()>,
    read_only: bool,
}

/// The databases, by [`cache_key`].
static CACHE: LazyLock<Mutex<HashMap<PathBuf, Entry>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache() -> MutexGuard<'static, HashMap<PathBuf, Entry>> {
    CACHE.lock().unwrap_or_else(|p| p.into_inner())
}

/// `GetCacheKey`: the file's absolute path with links resolved (as far as it exists), in lower case where file names
/// ignore case; a remote path as it is.
fn cache_key(path: &Path) -> PathBuf {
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

/// `DBInstanceCache::GetOrCreateInstance`: the database open on `path` in this process, or one opened now.
pub(crate) fn open_shared(path: &Path, read_only: bool) -> Result<Database> {
    let key = cache_key(path);
    loop {
        let mut databases = cache();
        if let Some(entry) = databases.get(&key) {
            if let Some(instance) = entry.instance.upgrade() {
                if entry.read_only != read_only {
                    return Err(Error::new(
                        ErrorKind::Connection,
                        "Can't open a connection to same database file with a different configuration than \
                         existing connections",
                    ));
                }
                return Ok(Database::from_instance(instance, path, read_only));
            }
            if entry.alive.strong_count() > 0 {
                // shutting down: wait until it has, as `GetInstanceInternal` does, without holding up other files
                drop(databases);
                std::thread::yield_now();
                continue;
            }
            databases.remove(&key);
        }
        // opened with the cache held, so that two opens of one file don't both open it
        let database = Database::open(path, read_only)?;
        let alive = Arc::new(());
        databases.insert(
            key,
            Entry {
                instance: Arc::downgrade(database.instance()),
                alive: Arc::downgrade(&alive),
                read_only,
            },
        );
        database.instance().set_cache_entry(alive);
        return Ok(database);
    }
}
