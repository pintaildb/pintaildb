//! `DBInstanceCache` (cpp-baseline/src/main/db_instance_cache.cpp): the databases this process has open, by file, so
//! that opening a file that is open already gives the same database rather than a second one. Two databases on one
//! file would each keep their own catalog and log, and the one to write its checkpoint last would undo the other's
//! commits; the file's lock can't tell them apart, since it belongs to the process.

use crate::Database;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_database::DatabaseInstance;
use pintaildb_database::open_files::file_key;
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

/// The databases, by [`file_key`].
static CACHE: LazyLock<Mutex<HashMap<PathBuf, Entry>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache() -> MutexGuard<'static, HashMap<PathBuf, Entry>> {
    CACHE.lock().unwrap_or_else(|p| p.into_inner())
}

/// `DBInstanceCache::GetOrCreateInstance`: the database open on `path` in this process, or one opened now.
pub(crate) fn open_shared(path: &Path, read_only: bool) -> Result<Database> {
    let key = file_key(path);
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
