//! The SQLite databases this process has opened, each kept open until the process ends.
//!
//! SQLite holds its locks as POSIX record locks. A process loses all of those it has on a file as soon as it closes
//! any descriptor of that file (<https://www.sqlite.org/howtocorrupt.html>, section 2.2). Where a program uses SQLite
//! and PintailDB on one database, a read that opened and closed the file would so drop the lock of a transaction that
//! SQLite is in the middle of, and another process could write at the same time and damage the database. So a SQLite
//! file is opened once, by whichever of the functions here comes first, and every later look at it uses that file.
//!
//! A file is known by its device and inode, so one that replaced another under the same path is opened anew. Files
//! that were deleted meanwhile are closed when the next one is opened. Windows has no such rule, and an open file there
//! is in the way of who wants to delete it, so nothing is kept.

use std::fs::File;
use std::io::{Error, Result};
use std::path::Path;
use std::sync::Arc;

const MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// The first bytes of a file, and how many it has of them.
type FirstBytes = ([u8; 16], usize);
/// Files by device and inode.
#[cfg(unix)]
type Files = std::collections::HashMap<(u64, u64), Arc<File>>;

/// Opens the SQLite database at `path`, or gives the file that is open already. What it opens it keeps if it is a
/// SQLite database, or empty: SQLite may be writing the first pages.
pub fn open(path: &Path) -> Result<Arc<File>> {
    open_file(path, true).map(|(file, _)| file)
}

/// The first bytes of the file at `path`, up to 16, without closing a SQLite database. `None` if it cannot be read.
///
/// An empty file is closed again, though SQLite may hold a lock on it until its first transaction is committed: a new
/// PintailDB database starts as an empty file too, and each of those would stay open.
pub(super) fn first_bytes(path: &Path) -> Option<FirstBytes> {
    open_file(path, false).ok().map(|(_, first)| first)
}

pub(super) fn is_sqlite(first: &FirstBytes) -> bool {
    first.1 == MAGIC.len() && &first.0 == MAGIC
}

fn read_first(mut file: &File) -> Result<FirstBytes> {
    use std::io::Read;
    let mut first = [0u8; 16];
    let mut read = 0;
    while read < first.len() {
        match file.read(&mut first[read..]) {
            Ok(0) => break,
            Ok(bytes) => read += bytes,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok((first, read))
}

#[cfg(unix)]
fn open_file(path: &Path, keep_empty: bool) -> Result<(Arc<File>, FirstBytes)> {
    use std::collections::hash_map::Entry;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::sync::{LazyLock, Mutex};

    static KEPT: LazyLock<Mutex<Files>> = LazyLock::new(|| Mutex::new(Files::new()));

    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() {
        // opening a pipe waits for its writer, so not with the files locked
        let file = File::open(path)?;
        let first = read_first(&file)?;
        return Ok((Arc::new(file), first));
    }
    // locked until a new file is kept: two threads that open the same one must not close either
    let mut kept = KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(file) = kept.get(&(metadata.dev(), metadata.ino())) {
        let mut first = [0u8; 16];
        // (one read at an offset: the threads that share the file share its position too)
        let read = file.read_at(&mut first, 0)?;
        return Ok((file.clone(), (first, read)));
    }
    let file = Arc::new(File::open(path)?);
    let first = read_first(&file);
    let keep = match &first {
        Ok(first) => is_sqlite(first) || keep_empty && first.1 == 0,
        // it may be one
        Err(_) => true,
    };
    if keep {
        // no path leads to a deleted file any more, so nobody new can come to write to it
        kept.retain(|_, file| file.metadata().map_or(true, |metadata| metadata.nlink() > 0));
        let metadata = file.metadata()?;
        match kept.entry((metadata.dev(), metadata.ino())) {
            Entry::Vacant(place) => {
                place.insert(file.clone());
            }
            // another file took the path since the look above, one that is kept already: this second descriptor of it
            // must not be closed either
            Entry::Occupied(_) => std::mem::forget(file.clone()),
        }
    }
    Ok((file, first?))
}

#[cfg(not(unix))]
fn open_file(path: &Path, _keep_empty: bool) -> Result<(Arc<File>, FirstBytes)> {
    let file = File::open(path)?;
    let first = read_first(&file)?;
    Ok((Arc::new(file), first))
}

/// The error of [`open`] as the local file system words it.
pub fn open_error(path: &str, error: &Error) -> pintaildb_common::Error {
    pintaildb_common::Error::new(
        pintaildb_common::ErrorKind::Io,
        format!("Cannot open file \"{path}\": {error}"),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn sqlite_files_stay_open_and_others_do_not() {
        let directory = std::env::temp_dir().join(format!("pintail-kept-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let (one, other) = (directory.join("one.db"), directory.join("other.db"));
        std::fs::write(&one, b"SQLite format 3\0 and more").unwrap();
        assert!(is_sqlite(&first_bytes(&one).unwrap()));
        let first = open(&one).unwrap();
        // under another name it is the same file
        std::fs::hard_link(&one, &other).unwrap();
        assert!(Arc::ptr_eq(&first, &open(&other).unwrap()));
        // a file that takes the path is another one
        std::fs::write(directory.join("new"), b"SQLite format 3\0 and new").unwrap();
        std::fs::rename(directory.join("new"), &one).unwrap();
        assert!(!Arc::ptr_eq(&first, &open(&one).unwrap()));
        assert!(Arc::ptr_eq(&first, &open(&other).unwrap()));
        // deleted: let go with the next file that is kept
        std::fs::remove_file(&other).unwrap();
        assert!(Arc::strong_count(&first) > 1);
        std::fs::write(&other, b"SQLite format 3\0 again").unwrap();
        open(&other).unwrap();
        assert_eq!(Arc::strong_count(&first), 1);

        let text = directory.join("text");
        std::fs::write(&text, "a,b").unwrap();
        assert_eq!(first_bytes(&text).unwrap().1, 3);
        assert_eq!(Arc::strong_count(&open(&text).unwrap()), 1);
        assert!(first_bytes(&directory.join("none")).is_none());
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
