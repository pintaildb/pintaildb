//! The lock a database file is held with while it is open: `FileSystem::OpenFile` with `FileLockType::WRITE_LOCK`
//! (or `READ_LOCK` read-only) in cpp-baseline/src/common/local_file_system.cpp @ rust-port-baseline.
//!
//! Another process can't open the file for writing while it is open here, nor at all while it is open here for
//! writing: two writers would each write blocks the other thinks are free, and the file would be corrupt. C++ takes a
//! POSIX record lock, which belongs to the process, so the same file opened twice in one process doesn't conflict.
//! Here the lock is an advisory whole-file lock ([`File::try_lock`]), which belongs to the open file instead; a
//! process keeps one per file and every open of that file in the process shares it, which gives the same result.
//! A process started from this one has the open file too until it runs its own program, so closing the file isn't
//! enough to let go of the lock: it is unlocked first, which holds for every copy.
//!
//! On Windows a lock is mandatory: a lock on the file's bytes would stop this process's own reads and writes through
//! its other handles. There the lock covers one byte far past the end of any database file instead, as SQLite does,
//! so it excludes other processes' locks without being in the way of I/O.

use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

/// One open of a database file that this process holds the lock of; the lock is let go when the last one ends.
#[derive(Debug)]
pub struct FileLock {
    /// the file's in [`HELD`]
    key: PathBuf,
}

/// A lock this process holds.
struct Held {
    /// the file opened to hold the lock with
    file: File,
    /// how many [`FileLock`]s there are of it
    opens: usize,
}

/// The files this process holds a lock on, by their canonical path. Locks are taken and let go with this locked, so
/// that no open comes between the last one's end and its unlocking.
static HELD: LazyLock<Mutex<HashMap<PathBuf, Held>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn held() -> MutexGuard<'static, HashMap<PathBuf, Held>> {
    HELD.lock().unwrap_or_else(|p| p.into_inner())
}

/// Locks the database file at `path`: shared when `read_only`, else exclusive. Fails when another process holds a
/// lock that conflicts.
pub fn lock(path: &Path, read_only: bool) -> Result<FileLock> {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut held = held();
    if let Some(lock) = held.get_mut(&key) {
        lock.opens += 1;
        return Ok(FileLock { key });
    }
    let file = File::open(path).map_err(|e| Error::new(ErrorKind::Io, format!("{}: {e}", path.display())))?;
    match try_lock(&file, read_only) {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Could not set lock on file \"{}\": Conflicting lock is held by another process. See also \
                     https://duckdb.org/docs/stable/connect/concurrency",
                    path.display()
                ),
            ));
        }
        // a file system without locks (some network ones): open it as before rather than not at all
        Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Unsupported => {}
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(Error::new(
                ErrorKind::Io,
                format!("Could not set lock on file \"{}\": {e}", path.display()),
            ));
        }
    }
    held.insert(key.clone(), Held { file, opens: 1 });
    Ok(FileLock { key })
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let mut held = held();
        let Some(lock) = held.get_mut(&self.key) else {
            return;
        };
        lock.opens -= 1;
        if lock.opens == 0 {
            // (Windows has no copies to think of, and its lock isn't one that `unlock` knows: closing the file lets go)
            #[cfg(not(windows))]
            let _ = lock.file.unlock();
            held.remove(&self.key);
        }
    }
}

#[cfg(target_family = "wasm")]
fn try_lock(_file: &File, _shared: bool) -> std::result::Result<(), std::fs::TryLockError> {
    // no file locks there, and no other process to keep out
    Ok(())
}

/// [`File::try_lock_shared`] when `shared`, else [`File::try_lock`].
#[cfg(not(any(windows, target_family = "wasm")))]
fn try_lock(file: &File, shared: bool) -> std::result::Result<(), std::fs::TryLockError> {
    if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    }
}

/// The byte the lock covers on Windows: past the end of any file, so locking it doesn't block reads or writes.
#[cfg(windows)]
const LOCK_OFFSET: u64 = 1 << 62;

/// `LockFileEx` on the one byte at [`LOCK_OFFSET`], without waiting: shared when `shared`, else exclusive.
#[cfg(windows)]
fn try_lock(file: &File, shared: bool) -> std::result::Result<(), std::fs::TryLockError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut flags = LOCKFILE_FAIL_IMMEDIATELY;
    if !shared {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    // SAFETY: OVERLAPPED is plain data (integers, a pointer union and an event handle), for which all zeroes is the
    // valid "no event" value.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = LOCK_OFFSET as u32;
    overlapped.Anonymous.Anonymous.OffsetHigh = (LOCK_OFFSET >> 32) as u32;
    // SAFETY: the handle is `file`'s, open for the whole call; `overlapped` lives on this stack frame for the whole
    // call, and the file isn't opened for overlapped I/O, so LockFileEx completes before returning and keeps no
    // pointer to it.
    let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut overlapped) };
    if ok != 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Err(std::fs::TryLockError::WouldBlock)
    } else {
        Err(std::fs::TryLockError::Error(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_in_one_process_share_the_lock() {
        let path = std::env::temp_dir().join(format!("pintail-lock-{}.db", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let first = lock(&path, false).unwrap();
        let second = lock(&path, false).unwrap();
        // another open file of it, as another process would have, can't lock it while it is held
        let other = File::open(&path).unwrap();
        assert!(matches!(
            other.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(first);
        assert!(matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        // as a process started now would have it
        let copy = held()[&second.key].file.try_clone().unwrap();
        drop(second);
        other.try_lock().unwrap();
        drop(copy);
        drop(other);
        let _ = std::fs::remove_file(&path);
    }

    /// Locks and lets go `rounds` times on each of `threads` threads, each with a file of its own unless `shared`, and
    /// starts processes meanwhile if `spawning`: how many locks failed.
    fn failed_locks(name: &str, threads: usize, rounds: usize, shared: bool, spawning: bool) -> usize {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let paths: Vec<PathBuf> = (0..threads)
            .map(|i| {
                let file = if shared { 0 } else { i };
                std::env::temp_dir().join(format!("pintail-lock-{name}-{}-{file}.db", std::process::id()))
            })
            .collect();
        for path in &paths {
            std::fs::write(path, b"x").unwrap();
        }
        let (failed, done) = (AtomicUsize::new(0), AtomicBool::new(false));
        std::thread::scope(|scope| {
            if spawning {
                for _ in 0..2 {
                    scope.spawn(|| {
                        while !done.load(Ordering::Relaxed) {
                            std::process::Command::new(std::env::current_exe().unwrap())
                                .arg("--version")
                                .output()
                                .unwrap();
                        }
                    });
                }
            }
            let lockers: Vec<_> = paths
                .iter()
                .map(|path| {
                    scope.spawn(|| {
                        for _ in 0..rounds {
                            if lock(path, false).is_err() {
                                failed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    })
                })
                .collect();
            for locker in lockers {
                locker.join().unwrap();
            }
            done.store(true, Ordering::Relaxed);
        });
        for path in &paths {
            let _ = std::fs::remove_file(path);
        }
        failed.into_inner()
    }

    #[test]
    fn a_process_started_meanwhile_keeps_no_lock() {
        assert_eq!(failed_locks("spawn", 2, 5_000, false, true), 0);
    }

    #[test]
    fn threads_that_open_and_close_one_file_dont_conflict() {
        assert_eq!(failed_locks("threads", 4, 5_000, true, false), 0);
    }
}
