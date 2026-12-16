//! What the page keeps between visits that isn't a notebook file: the cells of the Untitled notebook. They are kept in
//! the user's data folder, not in the browser, which keeps what a page stores per origin: a notebook on another port,
//! or started again on a free one, would see none of it. (A `history.json` an older notebook left there is not read.)
//!
//! The folder is `PINTAILDB_NOTEBOOK_DATA` when it is set, else `pintaildb/notebook` in the platform's data folder
//! (`~/Library/Application Support` on macOS, `$XDG_DATA_HOME` or `~/.local/share` elsewhere on Unix, `%APPDATA%`
//! on Windows), or `pintail/notebook` there when only that one exists, from before the rename. Two notebooks running at once share it: each write replaces a whole file, so a reader never sees half
//! of one, and the last write wins.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

const UNTITLED: &str = "untitled.json";

/// The data folder of this user, as the module comment says; `None` when there is no home to put it in.
pub fn default_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("PINTAILDB_NOTEBOOK_DATA").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    };
    base.map(|b| dir_in(&b))
}

/// The data folder in `base`: the one from before the rename to pintaildb while it is the only one there is.
fn dir_in(base: &Path) -> PathBuf {
    let dir = base.join("pintaildb").join("notebook");
    let old = base.join("pintail").join("notebook");
    if !dir.is_dir() && old.is_dir() { old } else { dir }
}

/// The Untitled notebook, in the data folder.
pub struct Store {
    dir: PathBuf,
    /// one change at a time within this process
    lock: Mutex<()>,
}

static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

impl Store {
    /// Keeps them in `dir`, made when first written to.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Store {
            dir: dir.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The Untitled notebook as the page last kept it (`{"cells": [...], "at": ms}`); `None` when there is none.
    pub fn untitled(&self) -> Option<Value> {
        let bytes = std::fs::read(self.dir.join(UNTITLED)).ok()?;
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(|v| v.get("cells").is_some_and(Value::is_array))
    }

    /// Keeps the Untitled notebook; `None` forgets it (it was saved to a file).
    pub fn keep_untitled(&self, untitled: Option<&Value>) -> std::io::Result<()> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        match untitled {
            Some(value) => self.write(UNTITLED, &serde_json::to_vec(value).unwrap_or_default()),
            None => match std::fs::remove_file(self.dir.join(UNTITLED)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }

    /// Writes `bytes` beside `name` and moves them there, so a reader never sees half of them. The folder and the
    /// files are the user's alone: the cells may hold what others shouldn't read.
    fn write(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        make_private_dir(&self.dir)?;
        let file = self.dir.join(name);
        let temporary = self.dir.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
        ));
        write_private(&temporary, bytes)?;
        if let Err(e) = std::fs::rename(&temporary, &file) {
            let _ = std::fs::remove_file(&temporary);
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn write_private(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)?;
    out.write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(file, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_from_before_the_rename_is_used_until_there_is_a_new_one() {
        let base = std::env::temp_dir().join(format!("pintaildb-notebook-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (new, old) = (base.join("pintaildb/notebook"), base.join("pintail/notebook"));
        assert_eq!(dir_in(&base), new);
        std::fs::create_dir_all(&old).unwrap();
        assert_eq!(dir_in(&base), old);
        std::fs::create_dir_all(&new).unwrap();
        assert_eq!(dir_in(&base), new);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
