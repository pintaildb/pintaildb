//! Notebook files (`.pnb`): JSON with the notebook's cells, kept in one folder (`--dir`, else the folder of the
//! notebook given on the command line, else that of the database file, else the current one).
//!
//! The page names a notebook by its path inside that folder. A path must end in `.pnb`, may not go up (`..`), start
//! from a root, or pass through a hidden folder, and may not lead out of the folder through a link. A save names the
//! version it was made from (the SHA-256 of the file it read): when the file changed since, the save is refused, so
//! an edit made elsewhere is never overwritten without the page knowing.
//!
//! The file is written to diff well under version control ([`to_file`]): each cell's source is a list of its lines,
//! keys come in one order every time, and a cell keeps its id across saves, so a change to a cell is a few lines of
//! one cell. `pintaildb notebook diff` ([`crate::diff`]) shows the changes between two notebooks cell by cell.

use crate::versions::{self, Trashed, Versions};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// The `format` of the notebooks this version writes and reads: a cell's source is a list of its lines.
pub const FORMAT: &str = "pintaildb-notebook/2";
/// The format before: a cell's source is one string. Read as the same, and saved as [`FORMAT`].
const FORMAT_1: &str = "pintaildb-notebook/1";
/// What [`FORMAT`] was called before the rename to pintaildb: read as the same format, and saved under the new name.
const OLD_FORMAT: &str = "pintail-notebook/1";
/// The most notebooks the list gives.
const MAX_LISTED: usize = 500;
/// How deep the list looks into folders.
const MAX_DEPTH: usize = 3;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Notebook {
    pub format: String,
    /// the database the notebook was last saved with: relative to the notebook's folder, absolute, or `:memory:`
    #[serde(default)]
    pub database: Option<String>,
    /// whether the page keeps each SQL cell's result in the file (its first rows, as a cell's `output`); left out
    /// when it doesn't
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub results: bool,
    /// when `pintaildb notebook schedule` runs the notebook: a cron line in UTC ([`crate::schedule`]); left out when
    /// it has none
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// the connections the notebook reads with, by name ([`crate::connections`]): their credentials stay out of the
    /// file; left out when it names none
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<String>,
    pub cells: Vec<Cell>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Cell {
    /// unique in the notebook; a file without one, or with one twice, gets new ones when read
    #[serde(default)]
    pub id: String,
    pub kind: CellKind,
    /// the cell's text; in the file a list of its lines ([`to_file`]), read from that or from one string
    #[serde(deserialize_with = "text_or_lines")]
    pub source: String,
    /// what of the cell is folded away in the page; left out of the file when nothing is
    #[serde(default, skip_serializing_if = "Collapsed::is_none")]
    pub collapsed: Collapsed,
    /// how the page shows a SQL cell's result (the tab open, the chart's columns and kind): the page's to read, kept
    /// as it was written; left out when the result shows as it does by default
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<serde_json::Map<String, serde_json::Value>>,
    /// what a SQL cell expects of its result ([`crate::expect`]): `{"of": "rows" | "value", "op", "value"}`; a result
    /// that doesn't hold to it fails the cell. Left out when it expects nothing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<serde_json::Map<String, serde_json::Value>>,
    /// a SQL cell's name, which a later cell reads its rows by (a temporary view), or an input's, which SQL reads as
    /// `$name`; left out when it has none
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// an input cell's kind (text, number, date, ...), whose value is `source`: the page's to read, kept as written
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Map<String, serde_json::Value>>,
    /// a run cell's values for the inputs of the notebook it runs, by name (a value `$name` is the value of this
    /// notebook's input `name`); the rest keep the values saved there. Left out when it gives none
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub args: std::collections::BTreeMap<String, String>,
    /// a SQL cell's result as the page last showed it (its first rows as Arrow, or its error), kept when the
    /// notebook keeps `results`: the page's to read, kept as it was written
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Map<String, serde_json::Value>>,
}

/// The parts of a cell folded away: its source, its output (a SQL cell's result).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Collapsed {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output: bool,
}

impl Collapsed {
    fn is_none(&self) -> bool {
        !self.source && !self.output
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CellKind {
    Sql,
    Markdown,
    /// a value SQL cells read as `$name`
    Input,
    /// runs another notebook of the folder, whose path is its source ([`crate::chain`])
    Run,
}

#[derive(Serialize, Debug)]
pub struct Listed {
    pub path: String,
    /// seconds since 1970
    pub modified: u64,
    pub size: u64,
}

/// What went wrong with a notebook file, as the API answers it.
#[derive(Debug)]
pub enum Refusal {
    /// a path the page may not use (400)
    BadPath(String),
    /// no such notebook (404)
    Missing,
    /// the file changed since the page read it, or was made meanwhile (409)
    Changed {
        version: Option<String>,
    },
    /// the file isn't a notebook this version reads (422)
    Invalid(String),
    /// a rename or copy to a name that is taken (409)
    Exists,
    Io(std::io::Error),
}

/// The notebook folder.
pub struct Folder {
    root: PathBuf,
    /// held while a file is checked and changed, so two saves from the same version can't both win; by path, the
    /// version of each notebook last written here, which tells a file someone else wrote
    changing: Mutex<HashMap<String, String>>,
    /// the earlier versions, and the trash
    versions: Versions,
}

/// Numbers the temporary files of saves, so two at once never share one.
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

impl Folder {
    pub fn new(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = std::fs::canonicalize(root.into())?;
        Ok(Folder {
            versions: Versions::new(root.clone()),
            root,
            changing: Mutex::new(HashMap::new()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.changing.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The notebooks under the folder, newest first.
    pub fn list(&self) -> Vec<Listed> {
        let mut found = Vec::new();
        walk(&self.root, &self.root, 0, &mut found);
        found.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
        found.truncate(MAX_LISTED);
        found
    }

    /// Reads notebook `path`: the notebook and its version.
    pub fn read(&self, path: &str) -> Result<(Notebook, String), Refusal> {
        let file = self.resolve(path)?;
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refusal::Missing),
            Err(e) => return Err(Refusal::Io(e)),
        };
        let notebook = parse(&bytes)?;
        Ok((notebook, version(&bytes)))
    }

    /// Writes `notebook` to `path` if the file is still at `base` (`None`: if there is no file yet); returns the new
    /// version. The file is written beside its place and moved there, so a reader never sees half of it. What it
    /// replaces is kept as a version when it is worth it ([`crate::versions`]).
    pub fn write(&self, path: &str, notebook: &Notebook, base: Option<&str>) -> Result<String, Refusal> {
        self.save(path, notebook, base, false)
    }

    /// [`Folder::write`]; with `keep`, what is replaced is always kept as a version, and not written over unless it is.
    fn save(&self, path: &str, notebook: &Notebook, base: Option<&str>, keep: bool) -> Result<String, Refusal> {
        let mut written = self.lock();
        self.make_folders(path)?;
        let file = self.resolve(path)?;
        let old = match std::fs::read(&file) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Refusal::Io(e)),
        };
        let current = old.as_deref().map(version);
        if current.as_deref() != base {
            return Err(Refusal::Changed { version: current });
        }
        let text = to_file(notebook).map_err(Refusal::Invalid)?;
        let new = version(text.as_bytes());
        if let Some(old) = old
            && current.as_ref() != Some(&new)
        {
            let lost = keep || written.get(path) != current.as_ref() || drops_a_cell(&old, notebook);
            let saved = std::fs::metadata(&file)
                .and_then(|m| m.modified())
                .map_err(Refusal::Io)?;
            let now = versions::ms(SystemTime::now());
            if let Err(e) = self.versions.keep(path, &old, versions::ms(saved), now, lost) {
                if keep {
                    return Err(Refusal::Io(e));
                }
                // the edit matters more than the version before it
                eprintln!("No earlier version of {path} was kept: {e}");
            }
        }
        replace(&file, text.as_bytes())?;
        written.insert(path.into(), new.clone());
        Ok(new)
    }

    /// When each earlier version of notebook `path` was saved, in ms since 1970, the newest first.
    pub fn versions(&self, path: &str) -> Result<Vec<u64>, Refusal> {
        check_name(path)?;
        let mut ids = self.versions.list(path);
        ids.reverse();
        Ok(ids)
    }

    /// Notebook `path` as it was saved at `id`, without the results it kept.
    pub fn version_at(&self, path: &str, id: u64) -> Result<Notebook, Refusal> {
        check_name(path)?;
        self.versions.read(path, id)
    }

    /// Makes notebook `path` what it was at `id`, if the file is still at version `base`; what it is now is kept as a
    /// version first. Returns the new version.
    pub fn restore_version(&self, path: &str, id: u64, base: &str) -> Result<String, Refusal> {
        let notebook = self.version_at(path, id)?;
        self.save(path, &notebook, Some(base), true)
    }

    /// The notebooks deleted, the latest first; those deleted too long ago are removed for good.
    pub fn trash(&self) -> Vec<Trashed> {
        let _changing = self.lock();
        self.versions.sweep(versions::ms(SystemTime::now()));
        self.versions.trash()
    }

    /// Puts what was deleted as `id` back where it was, or beside it under a free name; returns its path.
    pub fn restore_deleted(&self, id: u64) -> Result<String, Refusal> {
        let _changing = self.lock();
        let was = self.deleted(id)?.path;
        self.make_folders(&was)?;
        let stem = was.strip_suffix(".pnb").unwrap_or(&was);
        let mut path = was.clone();
        let mut n = 1;
        let file = loop {
            let file = self.resolve(&path)?;
            // a link that leads nowhere is something there too
            if std::fs::symlink_metadata(&file).is_err() {
                break file;
            }
            n += 1;
            path = format!("{stem}-{n}.pnb");
        };
        self.versions.restore(id, &path, &file).map_err(Refusal::Io)?;
        Ok(path)
    }

    /// Removes what was deleted as `id` for good.
    pub fn remove_deleted(&self, id: u64) -> Result<(), Refusal> {
        let _changing = self.lock();
        self.deleted(id)?;
        self.versions.remove(id).map_err(Refusal::Io)
    }

    fn deleted(&self, id: u64) -> Result<Trashed, Refusal> {
        let found = self.versions.trash().into_iter().find(|t| t.id == id);
        found.ok_or(Refusal::Missing)
    }

    /// Moves notebook `from` to `to` (with `copy`, copies it), if `from` is still at version `base` and there is no
    /// notebook at `to`; returns the version of `to`.
    pub fn rename(&self, from: &str, to: &str, base: &str, copy: bool) -> Result<String, Refusal> {
        let mut written = self.lock();
        let source = self.resolve(from)?;
        let bytes = match std::fs::read(&source) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refusal::Missing),
            Err(e) => return Err(Refusal::Io(e)),
        };
        if version(&bytes) != base {
            return Err(Refusal::Changed {
                version: Some(version(&bytes)),
            });
        }
        self.make_folders(to)?;
        let target = self.resolve(to)?;
        if target.exists() {
            return Err(Refusal::Exists);
        }
        if copy {
            replace(&target, &bytes)?;
        } else {
            std::fs::rename(&source, &target).map_err(Refusal::Io)?;
            if let Some(last) = written.remove(from) {
                written.insert(to.into(), last);
            }
            if let Err(e) = self.versions.renamed(from, to) {
                eprintln!("The earlier versions of {from} didn't move to {to}: {e}");
            }
        }
        Ok(version(&bytes))
    }

    /// Moves notebook `path` to the trash, if it is still at version `base`; returns what it is called there.
    pub fn delete(&self, path: &str, base: &str) -> Result<u64, Refusal> {
        let mut written = self.lock();
        let file = self.resolve(path)?;
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Refusal::Missing),
            Err(e) => return Err(Refusal::Io(e)),
        };
        if version(&bytes) != base {
            return Err(Refusal::Changed {
                version: Some(version(&bytes)),
            });
        }
        let now = versions::ms(SystemTime::now());
        let id = self.versions.delete(path, &file, now).map_err(Refusal::Io)?;
        written.remove(path);
        Ok(id)
    }

    /// Makes the folders notebook `path` is in, inside the root, where they aren't there yet. Each folder that is
    /// there is checked to be inside the root (it may be a link), before anything is made in it.
    fn make_folders(&self, path: &str) -> Result<(), Refusal> {
        check_name(path)?;
        let mut dir = self.root.clone();
        let components: Vec<_> = Path::new(path).components().collect();
        for component in &components[..components.len().saturating_sub(1)] {
            dir.push(component.as_os_str());
            match std::fs::canonicalize(&dir) {
                Ok(real) if !real.starts_with(&self.root) => {
                    return Err(Refusal::BadPath(format!(
                        "{path}: not a path inside the notebook folder"
                    )));
                }
                Ok(real) => dir = real,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&dir).map_err(Refusal::Io)?;
                }
                Err(e) => return Err(Refusal::Io(e)),
            }
        }
        Ok(())
    }

    /// The file of notebook `path`, checked to be inside the folder.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, Refusal> {
        check_name(path)?;
        let relative = Path::new(path);
        let file = self.root.join(relative);
        // the folder it is in must exist and be inside the root once links are followed
        let parent = file.parent().ok_or_else(|| Refusal::BadPath(path.to_string()))?;
        let real_parent = std::fs::canonicalize(parent).map_err(|_| {
            let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
            Refusal::BadPath(format!("The folder {folder}/ doesn't exist."))
        })?;
        if !real_parent.starts_with(&self.root) {
            return Err(Refusal::BadPath(format!(
                "{path}: not a path inside the notebook folder"
            )));
        }
        let file = real_parent.join(file.file_name().unwrap_or_default());
        // a link in the notebook's own place may not lead out either
        if let Ok(real) = std::fs::canonicalize(&file)
            && !real.starts_with(&self.root)
        {
            return Err(Refusal::BadPath(format!(
                "{path}: not a path inside the notebook folder"
            )));
        }
        Ok(file)
    }

    /// `file` as a path inside the folder, if it is in it.
    pub fn relative(&self, file: &Path) -> Option<String> {
        // a bare file name is in the current folder
        let parent = match file.parent()? {
            p if p.as_os_str().is_empty() => Path::new("."),
            p => p,
        };
        let parent = std::fs::canonicalize(parent).ok()?;
        let inside = parent.strip_prefix(&self.root).ok()?.join(file.file_name()?);
        Some(
            inside
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
        )
    }
}

/// A notebook from the bytes of its file. Cells without an id, or with one an earlier cell has (a file edited or
/// merged by hand), get new ids, so the page can tell every cell apart.
pub fn parse(bytes: &[u8]) -> Result<Notebook, Refusal> {
    let mut notebook: Notebook =
        serde_json::from_slice(bytes).map_err(|e| Refusal::Invalid(format!("not a notebook file: {e}")))?;
    for cell in &mut notebook.cells {
        // an empty view is the default one
        if cell.view.as_ref().is_some_and(serde_json::Map::is_empty) {
            cell.view = None;
        }
    }
    if !readable(&notebook.format) {
        return Err(Refusal::Invalid(format!(
            "a notebook of format {:?}; this version reads {FORMAT} and {FORMAT_1}",
            notebook.format
        )));
    }
    notebook.format = FORMAT.into();
    let mut seen = std::collections::HashSet::new();
    let taken: std::collections::HashSet<String> = notebook.cells.iter().map(|c| c.id.clone()).collect();
    let mut next = 0;
    for cell in &mut notebook.cells {
        if cell.id.is_empty() || !seen.insert(cell.id.clone()) {
            loop {
                next += 1;
                let id = format!("cell-{next}");
                if !taken.contains(&id) && seen.insert(id.clone()) {
                    cell.id = id;
                    break;
                }
            }
        }
    }
    Ok(notebook)
}

/// Whether `old`, a notebook's file, has a cell with text in it that `new` has no more.
fn drops_a_cell(old: &[u8], new: &Notebook) -> bool {
    let ids: HashSet<&str> = new.cells.iter().map(|c| c.id.as_str()).collect();
    parse(old).is_ok_and(|old| {
        old.cells
            .iter()
            .any(|c| !c.source.trim().is_empty() && !ids.contains(c.id.as_str()))
    })
}

/// Whether this version reads notebooks of `format`: its own, the one before, and that under the old name.
pub fn readable(format: &str) -> bool {
    format == FORMAT || format == FORMAT_1 || format == OLD_FORMAT
}

/// A source as one string or as a list of lines (joined by `\n`).
fn text_or_lines<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Text {
        One(String),
        Lines(Vec<String>),
    }
    Ok(match Text::deserialize(deserializer)? {
        Text::One(text) => text,
        Text::Lines(lines) => lines.join("\n"),
    })
}

/// The lines of `text` as the file keeps them: split at each `\n`, none when it is empty. Joined by `\n` they are
/// `text` again.
pub fn lines_of(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

/// `notebook` as its file: [`FORMAT`], two-space JSON with its keys in one order, each cell's source a list of its
/// lines, and a newline at the end; so a change to a cell changes the lines of that cell only.
pub fn to_file(notebook: &Notebook) -> Result<String, String> {
    /// A cell as its file has it: the fields of [`Cell`], in its order, the source as lines.
    #[derive(Serialize)]
    struct FileCell<'a> {
        id: &'a str,
        kind: CellKind,
        source: Vec<&'a str>,
        #[serde(skip_serializing_if = "Collapsed::is_none")]
        collapsed: Collapsed,
        #[serde(skip_serializing_if = "Option::is_none")]
        view: &'a Option<serde_json::Map<String, serde_json::Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expect: &'a Option<serde_json::Map<String, serde_json::Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: &'a Option<serde_json::Map<String, serde_json::Value>>,
        #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        args: &'a std::collections::BTreeMap<String, String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: &'a Option<serde_json::Map<String, serde_json::Value>>,
    }
    #[derive(Serialize)]
    struct File<'a> {
        format: &'a str,
        database: &'a Option<String>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        results: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        schedule: &'a Option<String>,
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        connections: &'a [String],
        cells: Vec<FileCell<'a>>,
    }
    let file = File {
        format: FORMAT,
        database: &notebook.database,
        results: notebook.results,
        schedule: &notebook.schedule,
        connections: &notebook.connections,
        cells: notebook
            .cells
            .iter()
            .map(|c| FileCell {
                id: &c.id,
                kind: c.kind,
                source: lines_of(&c.source),
                collapsed: c.collapsed,
                view: &c.view,
                expect: &c.expect,
                name: &c.name,
                input: &c.input,
                args: &c.args,
                output: &c.output,
            })
            .collect(),
    };
    let mut text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

/// Refuses a notebook path that isn't plain: it must end in `.pnb`, stay inside the folder (no `..`, no root, no
/// hidden part), and have no control characters or backslashes in it.
fn check_name(path: &str) -> Result<(), Refusal> {
    if !path.ends_with(".pnb") || path.len() <= ".pnb".len() {
        return Err(Refusal::BadPath(format!("{path}: a notebook's name ends in .pnb")));
    }
    if path.chars().any(|c| c.is_control() || c == '\\') {
        return Err(Refusal::BadPath(format!(
            "{}: a notebook's name may not have control characters or \\ in it",
            path.escape_debug()
        )));
    }
    for component in Path::new(path).components() {
        match component {
            Component::Normal(name) if !name.to_string_lossy().starts_with('.') => {}
            _ => {
                return Err(Refusal::BadPath(format!(
                    "{path}: not a path inside the notebook folder"
                )));
            }
        }
    }
    Ok(())
}

/// Writes `bytes` to `file` beside it and moves them there, so a reader never sees half of them.
pub(crate) fn replace(file: &Path, bytes: &[u8]) -> Result<(), Refusal> {
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = file.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temporary, bytes).map_err(Refusal::Io)?;
    if let Err(e) = std::fs::rename(&temporary, file) {
        let _ = std::fs::remove_file(&temporary);
        return Err(Refusal::Io(e));
    }
    Ok(())
}

/// The version of a file: the SHA-256 of its bytes, in hex.
pub fn version(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn walk(root: &Path, dir: &Path, depth: usize, found: &mut Vec<Listed>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() && depth < MAX_DEPTH {
            walk(root, &path, depth + 1, found);
        } else if kind.is_file() && name.ends_with(".pnb") {
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let Ok(inside) = path.strip_prefix(root) else { continue };
            let path = inside
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            found.push(Listed {
                path,
                modified,
                size: meta.len(),
            });
        }
        if found.len() >= MAX_LISTED * 2 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> (Folder, PathBuf) {
        let dir = std::env::temp_dir().join(format!("pintail-notebook-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        (Folder::new(&dir).unwrap(), dir)
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    fn notebook(source: &str) -> Notebook {
        Notebook {
            format: FORMAT.into(),
            database: None,
            results: false,
            schedule: None,
            connections: Vec::new(),
            cells: vec![Cell {
                id: "a".into(),
                kind: CellKind::Sql,
                source: source.into(),
                collapsed: Collapsed::default(),
                view: None,
                expect: None,
                name: None,
                input: None,
                args: Default::default(),
                output: None,
            }],
        }
    }

    #[test]
    fn results_and_outputs_are_kept_as_written() {
        let text = r#"{"format":"pintaildb-notebook/1","results":true,"cells":[
            {"id":"a","kind":"sql","source":"SELECT 1","output":{"arrow":"QUJD","rows":1,"done":true,"query":true,"ms":3,"ran":"2026-12-09T06:50:00Z"}},
            {"id":"b","kind":"sql","source":"SELECT 2"}]}"#;
        let read = parse(text.as_bytes()).unwrap();
        assert!(read.results);
        assert_eq!(read.cells[0].output.as_ref().unwrap()["arrow"], "QUJD");
        assert!(read.cells[1].output.is_none());
        let written = serde_json::to_string(&read).unwrap();
        assert!(written.contains(r#""results":true"#), "{written}");
        assert!(written.contains(r#""output":{"arrow":"QUJD""#), "{written}");
        // a notebook that keeps none says nothing of it
        let plain = serde_json::to_string(&notebook("SELECT 1")).unwrap();
        assert!(!plain.contains("results") && !plain.contains("output"), "{plain}");
    }

    #[test]
    fn paths_stay_inside_the_folder() {
        let (folder, dir) = folder();
        for bad in [
            "../x.pnb",
            "/etc/x.pnb",
            "x.txt",
            ".pnb",
            ".hidden/x.pnb",
            "sub/../../x.pnb",
            "missing/x.pnb",
        ] {
            assert!(matches!(folder.resolve(bad), Err(Refusal::BadPath(_))), "{bad}");
        }
        assert!(folder.resolve("a.pnb").is_ok());
        assert!(folder.resolve("sub/b.pnb").is_ok());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("out")).unwrap();
            assert!(matches!(folder.resolve("out/x.pnb"), Err(Refusal::BadPath(_))));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_needs_the_version_it_was_made_from() {
        let (folder, dir) = folder();
        assert!(matches!(folder.read("a.pnb"), Err(Refusal::Missing)));
        let v1 = folder.write("a.pnb", &notebook("SELECT 1"), None).unwrap();
        // a second create of the same file is refused
        assert!(matches!(
            folder.write("a.pnb", &notebook("SELECT 2"), None),
            Err(Refusal::Changed { .. })
        ));
        let v2 = folder.write("a.pnb", &notebook("SELECT 2"), Some(&v1)).unwrap();
        assert!(
            matches!(folder.write("a.pnb", &notebook("SELECT 3"), Some(&v1)), Err(Refusal::Changed { version: Some(v) }) if v == v2)
        );
        let (read, version) = folder.read("a.pnb").unwrap();
        assert_eq!((read, version), (notebook("SELECT 2"), v2));
        folder.write("sub/b.pnb", &notebook("SELECT 4"), None).unwrap();
        let listed: Vec<String> = folder.list().into_iter().map(|l| l.path).collect();
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&"a.pnb".to_string()) && listed.contains(&"sub/b.pnb".to_string()));
        // no temporary files are left behind: there are the notebook, `sub` and the earlier versions
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn earlier_versions_are_kept_and_restored() {
        let (folder, dir) = folder();
        let v1 = folder.write("a.pnb", &notebook("SELECT 1"), None).unwrap();
        assert_eq!(folder.versions("a.pnb").unwrap().len(), 0);
        let v2 = folder.write("a.pnb", &notebook("SELECT 2"), Some(&v1)).unwrap();
        // an edit a moment later makes no version of its own
        let v3 = folder.write("a.pnb", &notebook("SELECT 3"), Some(&v2)).unwrap();
        let kept = folder.versions("a.pnb").unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(folder.version_at("a.pnb", kept[0]).unwrap(), notebook("SELECT 1"));
        // a save that drops a cell keeps it; so does one over a file someone else wrote
        let mut other = notebook("SELECT 4");
        other.cells[0].id = "b".into();
        let v4 = folder.write("a.pnb", &other, Some(&v3)).unwrap();
        assert_eq!(folder.versions("a.pnb").unwrap().len(), 2);
        std::fs::write(dir.join("a.pnb"), to_file(&notebook("SELECT 5")).unwrap()).unwrap();
        assert!(matches!(
            folder.write("a.pnb", &other, Some(&v4)),
            Err(Refusal::Changed { .. })
        ));
        let theirs = folder.read("a.pnb").unwrap().1;
        let v6 = folder.write("a.pnb", &notebook("SELECT 6"), Some(&theirs)).unwrap();
        let now = folder.versions("a.pnb").unwrap();
        assert_eq!(folder.version_at("a.pnb", now[0]).unwrap(), notebook("SELECT 5"));

        // a restore needs the file's version, and keeps what it replaces, so it can be undone
        assert!(matches!(
            folder.restore_version("a.pnb", kept[0], &v1),
            Err(Refusal::Changed { .. })
        ));
        folder.restore_version("a.pnb", kept[0], &v6).unwrap();
        assert_eq!(folder.read("a.pnb").unwrap().0, notebook("SELECT 1"));
        let now = folder.versions("a.pnb").unwrap();
        assert_eq!(folder.version_at("a.pnb", now[0]).unwrap(), notebook("SELECT 6"));

        // they go along with a rename, and aren't listed as notebooks or asked for by another path
        let (_, at) = folder.read("a.pnb").unwrap();
        folder.rename("a.pnb", "sub/c.pnb", &at, false).unwrap();
        assert_eq!(folder.versions("a.pnb").unwrap().len(), 0);
        assert_eq!(folder.versions("sub/c.pnb").unwrap(), now);
        assert_eq!(folder.list().len(), 1);
        assert!(matches!(folder.versions("../a.pnb"), Err(Refusal::BadPath(_))));
        assert!(matches!(folder.version_at("sub/c.pnb", 7), Err(Refusal::Missing)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_version_leaves_out_the_results() {
        let (folder, dir) = folder();
        let mut with = notebook("SELECT 1");
        with.results = true;
        with.cells[0].output = Some(serde_json::Map::from_iter([("arrow".into(), "QUJD".into())]));
        let v1 = folder.write("a.pnb", &with, None).unwrap();
        folder.write("a.pnb", &notebook("SELECT 2"), Some(&v1)).unwrap();
        let id = folder.versions("a.pnb").unwrap()[0];
        let kept = folder.version_at("a.pnb", id).unwrap();
        assert!(kept.results && kept.cells[0].output.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_deleted_notebook_comes_back_from_the_trash() {
        let (folder, dir) = folder();
        let v1 = folder.write("sub/a.pnb", &notebook("SELECT 1"), None).unwrap();
        let v2 = folder.write("sub/a.pnb", &notebook("SELECT 2"), Some(&v1)).unwrap();
        let id = folder.delete("sub/a.pnb", &v2).unwrap();
        assert!(folder.list().is_empty());
        assert_eq!(
            folder.trash(),
            [Trashed {
                id,
                path: "sub/a.pnb".into()
            }]
        );
        // a new notebook of that name has no versions of the old one, and keeps its place
        folder.write("sub/a.pnb", &notebook("SELECT 3"), None).unwrap();
        assert_eq!(folder.versions("sub/a.pnb").unwrap().len(), 0);
        assert_eq!(folder.restore_deleted(id).unwrap(), "sub/a-2.pnb");
        assert_eq!(folder.read("sub/a-2.pnb").unwrap().1, v2);
        assert_eq!(folder.versions("sub/a-2.pnb").unwrap().len(), 1);
        assert!(folder.trash().is_empty());
        // its folder is made again when it is gone
        let id = folder.delete("sub/a-2.pnb", &v2).unwrap();
        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        assert_eq!(folder.restore_deleted(id).unwrap(), "sub/a-2.pnb");
        // removed for good
        let id = folder.delete("sub/a-2.pnb", &v2).unwrap();
        folder.remove_deleted(id).unwrap();
        assert!(matches!(folder.restore_deleted(id), Err(Refusal::Missing)));
        assert!(matches!(folder.remove_deleted(id), Err(Refusal::Missing)));
        // what was deleted long ago goes by itself
        let trash = dir.join(".pintaildb-notebook/trash");
        std::fs::create_dir(trash.join("1000")).unwrap();
        assert!(folder.trash().is_empty() && !trash.join("1000").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join(".pintaildb-notebook/.gitignore")).unwrap(),
            "*\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_delete_and_a_restore_succeed_without_the_versions() {
        let (folder, dir) = folder();
        let v1 = folder.write("a.pnb", &notebook("SELECT 1"), None).unwrap();
        let v2 = folder.write("a.pnb", &notebook("SELECT 2"), Some(&v1)).unwrap();
        let id = folder.delete("a.pnb", &v2).unwrap();
        // a file where the versions would go back to
        let place = dir.join(".pintaildb-notebook/versions/a.pnb");
        let _ = std::fs::remove_dir_all(&place);
        std::fs::write(&place, "in the way").unwrap();
        assert_eq!(folder.restore_deleted(id).unwrap(), "a.pnb");
        assert_eq!(folder.read("a.pnb").unwrap().1, v2);
        assert!(folder.trash().is_empty());
        folder.delete("a.pnb", &v2).unwrap();
        assert!(folder.list().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn versions_and_trash_stay_inside_the_folder() {
        let (folder, dir) = folder();
        let elsewhere = dir.with_extension("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join(".pintaildb-notebook")).unwrap();
        let v1 = folder.write("a.pnb", &notebook("SELECT 1"), None).unwrap();
        // the save goes through without a version; a delete that can't be undone doesn't
        let v2 = folder.write("a.pnb", &notebook("SELECT 2"), Some(&v1)).unwrap();
        assert!(matches!(folder.delete("a.pnb", &v2), Err(Refusal::Io(_))));
        assert!(folder.read("a.pnb").is_ok());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(elsewhere);
    }

    #[test]
    fn other_files_are_not_notebooks() {
        assert!(matches!(parse(b"{}"), Err(Refusal::Invalid(_))));
        assert!(matches!(
            parse(br#"{"format":"x/9","cells":[]}"#),
            Err(Refusal::Invalid(_))
        ));
        assert!(
            parse(br#"{"format":"pintaildb-notebook/1","cells":[{"id":"a","kind":"markdown","source":"hi"}]}"#).is_ok()
        );
    }

    #[test]
    fn a_notebook_from_before_the_rename_is_read_and_saved_under_the_new_name() {
        let read =
            parse(br#"{"format":"pintail-notebook/1","cells":[{"id":"a","kind":"sql","source":"SELECT 1"}]}"#).unwrap();
        assert_eq!(read.format, FORMAT);
        assert_eq!(read.cells[0].source, "SELECT 1");
    }

    #[test]
    fn folds_are_kept_and_left_out_when_none() {
        let read = parse(
            br#"{"format":"pintaildb-notebook/1","cells":[{"id":"a","kind":"sql","source":"SELECT 1","collapsed":{"output":true}},{"id":"b","kind":"sql","source":"SELECT 2"}]}"#,
        )
        .unwrap();
        assert_eq!(
            read.cells[0].collapsed,
            Collapsed {
                source: false,
                output: true
            }
        );
        assert_eq!(read.cells[1].collapsed, Collapsed::default());
        let written = serde_json::to_string(&read).unwrap();
        assert!(written.contains(r#""collapsed":{"output":true}"#), "{written}");
        assert_eq!(written.matches("collapsed").count(), 1, "{written}");
    }

    #[test]
    fn a_view_is_kept_as_written_and_left_out_when_none() {
        let view = r#"{"tab":"chart","chart":{"x":0,"y":[1],"aggregate":"sum","kind":"line","of":"a\u0000b"}}"#;
        let read = parse(
            format!(
                r#"{{"format":"pintaildb-notebook/1","cells":[{{"id":"a","kind":"sql","source":"SELECT 1","view":{view}}},{{"id":"b","kind":"sql","source":"SELECT 2","view":{{}}}}]}}"#
            )
            .as_bytes(),
        )
        .unwrap();
        let kept = read.cells[0].view.as_ref().unwrap();
        assert_eq!(kept["tab"], "chart");
        assert_eq!(kept["chart"]["y"][0], 1);
        assert_eq!(read.cells[1].view, None);
        assert_eq!(read.cells[0].name, None);
        let written = serde_json::to_string(&read).unwrap();
        assert_eq!(written.matches("\"view\"").count(), 1, "{written}");
        // a view that isn't an object is not a notebook file
        assert!(
            parse(br#"{"format":"pintaildb-notebook/1","cells":[{"id":"a","kind":"sql","source":"","view":"chart"}]}"#)
                .is_err()
        );
    }

    #[test]
    fn a_name_is_kept_and_left_out_when_none() {
        let read = parse(
            br#"{"format":"pintaildb-notebook/1","cells":[{"id":"a","kind":"sql","source":"SELECT 1","name":"base"},{"id":"b","kind":"sql","source":"SELECT 2"}]}"#,
        )
        .unwrap();
        assert_eq!(read.cells[0].name.as_deref(), Some("base"));
        let written = serde_json::to_string(&read).unwrap();
        assert_eq!(written.matches("\"name\"").count(), 1, "{written}");
    }
}
