//! Earlier versions of the notebooks, and the notebooks deleted: what a save replaced or a delete took away can be
//! had back. Both are in a hidden folder of the notebook folder, so whoever shares the one shares the other; a
//! `.gitignore` in it keeps it out of version control.
//!
//! ```text
//! .pintaildb-notebook/
//!   versions/reports/q1.pnb/1797648069872.pnb    reports/q1.pnb as it was saved then (ms since 1970)
//!   trash/1797648069872/entry.json               {"path": "reports/q1.pnb"}, deleted then
//!   trash/1797648069872/notebook.pnb             its file
//!   trash/1797648069872/versions/...             its earlier versions
//! ```
//!
//! The page saves a second after each edit, so not every save is a version worth keeping. A save keeps the file it
//! replaces ([`worth_keeping`]) when that file was left alone for [`APART`], when the newest version is that much
//! older than it, when the save drops a cell, or when someone else wrote it. All versions of the last day are kept,
//! then the last one of each day, [`MAX_VERSIONS`] at most. They leave out the results a notebook keeps: those are
//! large, and can be had again by running it. What is in the trash is removed for good after [`TRASH_DAYS`] days.

use crate::notebooks::{self, Notebook, Refusal};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The folder they are in, in the notebook folder.
const FOLDER: &str = ".pintaildb-notebook";
/// How far apart, in ms, two versions are when nothing else calls for one.
const APART: u64 = 5 * 60 * 1000;
const DAY: u64 = 24 * 60 * 60 * 1000;
/// The most versions kept of a notebook.
const MAX_VERSIONS: usize = 200;
/// How long a deleted notebook can be restored.
pub const TRASH_DAYS: u64 = 30;

/// A notebook in the trash.
#[derive(Serialize, Debug, PartialEq)]
pub struct Trashed {
    /// when it was deleted, in ms since 1970, which also names it
    pub id: u64,
    /// the path it had
    pub path: String,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
}

/// `time` in ms since 1970.
pub fn ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Whether the file a save replaces is a version to keep: it was saved at `saved`, the save comes at `now`, and
/// `newest` is the newest version there is. `lost`: it has something the save alone would lose for good.
fn worth_keeping(saved: u64, now: u64, newest: Option<u64>, lost: bool) -> bool {
    lost || now.saturating_sub(saved) >= APART || newest.is_none_or(|n| saved.saturating_sub(n) >= APART)
}

/// Those of `ids` (oldest first) to remove at `now`: of the versions over a day old, all but the last of each day, and
/// the oldest past [`MAX_VERSIONS`].
fn to_remove(ids: &[u64], now: u64) -> Vec<u64> {
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for (i, &id) in ids.iter().enumerate() {
        let last_of_day = ids.get(i + 1).is_none_or(|next| next / DAY != id / DAY);
        if now.saturating_sub(id) < DAY || last_of_day {
            kept.push(id);
        } else {
            removed.push(id);
        }
    }
    let over = kept.len().saturating_sub(MAX_VERSIONS);
    removed.extend(kept.drain(..over));
    removed
}

/// `notebook` without the results it keeps.
pub fn without_results(mut notebook: Notebook) -> Notebook {
    for cell in &mut notebook.cells {
        cell.output = None;
    }
    notebook
}

/// The versions and the trash of the notebook folder `root`, whose paths are checked by the caller
/// ([`notebooks::Folder`]), which also lets one change at a time through.
pub struct Versions {
    root: PathBuf,
}

impl Versions {
    pub fn new(root: PathBuf) -> Self {
        Versions { root }
    }

    /// The folder `inside` of the hidden one, made if it isn't there; refused when a link leads it elsewhere.
    fn make(&self, inside: &Path) -> std::io::Result<PathBuf> {
        let hidden = self.root.join(FOLDER);
        if !hidden.is_dir() {
            std::fs::create_dir(&hidden)?;
            std::fs::write(hidden.join(".gitignore"), "*\n")?;
        }
        self.check(&hidden)?;
        let dir = hidden.join(inside);
        std::fs::create_dir_all(&dir)?;
        self.check(&dir)?;
        Ok(dir)
    }

    /// Refuses a folder outside the hidden one, where a link can lead. (Not compared whole: a disk that ignores case
    /// answers with the name as it was first written.)
    fn check(&self, dir: &Path) -> std::io::Result<()> {
        if std::fs::canonicalize(dir)?.starts_with(self.root.join(FOLDER)) {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("{} is a link elsewhere", dir.display())))
        }
    }

    fn versions_of(&self, path: &str) -> PathBuf {
        // `a.pnb` is a folder here, so the versions of `a.pnb` and those of `a/b.pnb` don't meet
        Path::new("versions").join(path)
    }

    /// The versions of notebook `path`, oldest first.
    pub fn list(&self, path: &str) -> Vec<u64> {
        numbered(&self.root.join(FOLDER).join(self.versions_of(path)), ".pnb")
    }

    /// Keeps `old`, the file of notebook `path` last saved at `saved`, which a save at `now` replaces, when it is
    /// worth it (see [`worth_keeping`]).
    pub fn keep(&self, path: &str, old: &[u8], saved: u64, now: u64, lost: bool) -> std::io::Result<()> {
        let ids = self.list(path);
        let newest = ids.last().copied();
        if !worth_keeping(saved, now, newest, lost) {
            return Ok(());
        }
        // what isn't a notebook can't be restored as one
        let Ok(old) = notebooks::parse(old) else { return Ok(()) };
        let text = notebooks::to_file(&without_results(old)).map_err(std::io::Error::other)?;
        let dir = self.make(&self.versions_of(path))?;
        if let Some(newest) = newest
            && std::fs::read(dir.join(format!("{newest}.pnb"))).is_ok_and(|kept| kept == text.as_bytes())
        {
            return Ok(());
        }
        // after the newest, also when the file's time was set back
        let id = newest.map_or(saved, |n| saved.max(n + 1));
        notebooks::replace(&dir.join(format!("{id}.pnb")), text.as_bytes()).map_err(|e| match e {
            Refusal::Io(e) => e,
            other => std::io::Error::other(format!("{other:?}")),
        })?;
        let mut ids = ids;
        ids.push(id);
        for old in to_remove(&ids, now) {
            let _ = std::fs::remove_file(dir.join(format!("{old}.pnb")));
        }
        Ok(())
    }

    /// Version `id` of notebook `path`.
    pub fn read(&self, path: &str, id: u64) -> Result<Notebook, Refusal> {
        let dir = self.root.join(FOLDER).join(self.versions_of(path));
        self.check(&dir).map_err(missing)?;
        let bytes = std::fs::read(dir.join(format!("{id}.pnb"))).map_err(missing)?;
        notebooks::parse(&bytes)
    }

    /// Notebook `from` is now `to`: its versions go along, beside any that a notebook named so before left.
    pub fn renamed(&self, from: &str, to: &str) -> std::io::Result<()> {
        if self.list(from).is_empty() {
            return Ok(());
        }
        let old = self.make(&self.versions_of(from))?;
        let new = self.make(&self.versions_of(to))?;
        move_versions(&old, &new)
    }

    /// Moves `file`, notebook `path`, to the trash at `now`, with its versions.
    pub fn delete(&self, path: &str, file: &Path, now: u64) -> std::io::Result<u64> {
        let trash = self.make(Path::new("trash"))?;
        self.sweep(now);
        let mut id = now;
        let dir = loop {
            let dir = trash.join(id.to_string());
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => id += 1,
                Err(e) => return Err(e),
            }
        };
        let entry = serde_json::to_vec(&Entry { path: path.into() })?;
        let moved = std::fs::write(dir.join("entry.json"), entry)
            .and_then(|()| std::fs::rename(file, dir.join("notebook.pnb")));
        if let Err(e) = moved {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        // it is deleted by now: versions that don't come along stay where they were
        if !self.list(path).is_empty() {
            let kept = dir.join("versions");
            let moved = std::fs::create_dir(&kept)
                .and_then(|()| self.make(&self.versions_of(path)))
                .and_then(|old| move_versions(&old, &kept));
            if let Err(e) = moved {
                eprintln!("The earlier versions of {path} didn't go to the trash with it: {e}");
            }
        }
        Ok(id)
    }

    /// What is in the trash, the latest deleted first.
    pub fn trash(&self) -> Vec<Trashed> {
        let dir = self.root.join(FOLDER).join("trash");
        let mut found: Vec<Trashed> = numbered(&dir, "")
            .into_iter()
            .filter_map(|id| {
                let dir = dir.join(id.to_string());
                let entry: Entry = serde_json::from_slice(&std::fs::read(dir.join("entry.json")).ok()?).ok()?;
                dir.join("notebook.pnb")
                    .is_file()
                    .then_some(Trashed { id, path: entry.path })
            })
            .collect();
        found.reverse();
        found
    }

    /// Moves what was deleted as `id` to `file`, the place of notebook `path`, where there is nothing; its versions
    /// come back too.
    pub fn restore(&self, id: u64, path: &str, file: &Path) -> std::io::Result<()> {
        let dir = self.make(Path::new("trash"))?.join(id.to_string());
        self.check(&dir)?;
        std::fs::rename(dir.join("notebook.pnb"), file)?;
        let kept = dir.join("versions");
        // it is back by now, whatever becomes of the rest
        let rest = if kept.is_dir() {
            self.make(&self.versions_of(path))
                .and_then(|to| move_versions(&kept, &to))
        } else {
            Ok(())
        };
        if let Err(e) = rest.and_then(|()| std::fs::remove_dir_all(dir)) {
            eprintln!("The earlier versions of {path} didn't all come back from the trash: {e}");
        }
        Ok(())
    }

    /// Removes what was deleted as `id` for good.
    pub fn remove(&self, id: u64) -> std::io::Result<()> {
        let dir = self.root.join(FOLDER).join("trash").join(id.to_string());
        self.check(&dir)?;
        std::fs::remove_dir_all(dir)
    }

    /// Removes for good what was deleted more than [`TRASH_DAYS`] days before `now`.
    pub fn sweep(&self, now: u64) {
        for id in numbered(&self.root.join(FOLDER).join("trash"), "") {
            if now.saturating_sub(id) > TRASH_DAYS * DAY {
                let _ = self.remove(id);
            }
        }
    }
}

fn missing(e: std::io::Error) -> Refusal {
    match e.kind() {
        std::io::ErrorKind::NotFound => Refusal::Missing,
        _ => Refusal::Io(e),
    }
}

/// The entries of `dir` named by a number and then `end`, in order.
fn numbered(dir: &Path, end: &str) -> Vec<u64> {
    let mut ids: Vec<u64> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id: u64 = name.strip_suffix(end)?.parse().ok()?;
            // only as it is written here: no sign, no zeros before it
            (format!("{id}{end}") == name).then_some(id)
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// Moves the versions in `from` to `to`; one of the same time already there stays.
fn move_versions(from: &Path, to: &Path) -> std::io::Result<()> {
    for id in numbered(from, ".pnb") {
        let name = format!("{id}.pnb");
        if !to.join(&name).exists() {
            std::fs::rename(from.join(&name), to.join(&name))?;
        }
    }
    // gone when nothing is left in it
    let _ = std::fs::remove_dir(from);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: u64 = 60 * 1000;

    #[test]
    fn a_version_is_kept_at_times_and_when_something_would_be_lost() {
        let t = 1_000 * DAY;
        // the first; then one saved a minute after it, and replaced a second later
        assert!(worth_keeping(t, t + 1_000, None, false));
        assert!(!worth_keeping(t + MINUTE, t + MINUTE + 1_000, Some(t), false));
        assert!(worth_keeping(t + 5 * MINUTE, t + 5 * MINUTE + 1_000, Some(t), false));
        // left alone overnight, though the version before it is a minute older
        assert!(worth_keeping(t + MINUTE, t + DAY, Some(t), false));
        assert!(worth_keeping(t + MINUTE, t + MINUTE + 1_000, Some(t), true));
    }

    #[test]
    fn old_versions_thin_out_to_one_a_day() {
        let now = 1_000 * DAY + 12 * 60 * MINUTE;
        let today: Vec<u64> = (0..50).map(|i| now - (50 - i) * 5 * MINUTE).collect();
        let old = [
            997 * DAY + MINUTE,
            997 * DAY + 2 * MINUTE,
            998 * DAY + MINUTE,
            998 * DAY + 9 * MINUTE,
        ];
        let ids: Vec<u64> = old.iter().copied().chain(today).collect();
        assert_eq!(to_remove(&ids, now), [old[0], old[2]]);
        let many: Vec<u64> = (0..300).map(|i| now - (300 - i) * MINUTE).collect();
        assert_eq!(to_remove(&many, now), many[..100]);
    }
}
