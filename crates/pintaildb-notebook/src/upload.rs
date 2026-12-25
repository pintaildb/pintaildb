//! A data file dropped on the page: the browser sends its bytes, not where it is on disk, so the server keeps a copy in
//! the notebook folder, where a cell can read it by its name (`SELECT * FROM 'sales.csv'`) and the notebook still
//! finds it when it is opened again.
//!
//! A file of that name already there is used as it is when it has the same bytes; else the copy gets the next free
//! name (`sales-2.csv`). Nothing in the folder is ever written over.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The largest file taken: 4 GiB.
pub const MAX_BYTES: u64 = 4 << 30;

/// How much of a refused file is still read, so that the browser gets the answer: 256 MiB.
pub const MAX_DROPPED: u64 = 256 << 20;
/// How long that may take.
pub const DROP_TIME: Duration = Duration::from_secs(10);

/// The kinds of file a cell reads by name.
pub const EXTENSIONS: &[&str] = &["csv", "tsv", "parquet", "json", "jsonl", "ndjson"];

/// Refuses a name that isn't a plain file name of a data file: no folder in it, not hidden, no control characters.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 255 {
        return Err("a file name of 1 to 255 bytes".into());
    }
    if name.starts_with('.') || name.contains(['/', '\\', ':', '\'']) || name.chars().any(char::is_control) {
        return Err(format!("{name:?} is not a plain file name"));
    }
    let extension = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!("only {} files are taken", EXTENSIONS.join(", ")));
    }
    Ok(())
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Where the bytes are written first, hidden in `dir`, so a half-written file is never seen under its name.
pub fn temporary(dir: &Path) -> PathBuf {
    dir.join(format!(
        ".pintail-upload-{}-{}.part",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Keeps `temporary` in `dir` under `name`, or the next free name, or uses the file already there when its bytes are
/// the same; answers the name used. `temporary` is gone afterwards either way.
pub fn place(dir: &Path, temporary: &Path, name: &str) -> std::io::Result<String> {
    let placed = place_inner(dir, temporary, name);
    let _ = std::fs::remove_file(temporary);
    placed
}

fn place_inner(dir: &Path, temporary: &Path, name: &str) -> std::io::Result<String> {
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    for n in 1..=1000 {
        let candidate = if n == 1 {
            name.to_string()
        } else {
            format!("{stem}-{n}.{extension}")
        };
        let target = dir.join(&candidate);
        // a link fails when the name is taken, so two drops at once never write over each other
        match std::fs::hard_link(temporary, &target) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if same_bytes(temporary, &target)? {
                    return Ok(candidate);
                }
            }
            // a file system without links: the name is checked, then taken
            Err(_) if !target.exists() => {
                std::fs::rename(temporary, &target)?;
                return Ok(candidate);
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(format!("no free name like {name} in the folder")))
}

fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    if !b.is_file() || std::fs::metadata(a)?.len() != std::fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(true);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain_data_files() {
        assert!(check_name("sales.csv").is_ok());
        assert!(check_name("Q1 2026.Parquet").is_ok());
        for bad in [
            "",
            ".hidden.csv",
            "a/b.csv",
            "..\\b.csv",
            "notes.txt",
            "a.csv\n",
            "it's.csv",
            "c:x.csv",
        ] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_same_bytes_are_used_and_others_get_the_next_name() {
        let dir = std::env::temp_dir().join(format!("pintail-upload-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let drop = |bytes: &[u8]| {
            let t = temporary(&dir);
            std::fs::write(&t, bytes).unwrap();
            let name = place(&dir, &t, "a.csv").unwrap();
            assert!(!t.exists());
            name
        };
        assert_eq!(drop(b"x\n1\n"), "a.csv");
        assert_eq!(drop(b"x\n1\n"), "a.csv");
        assert_eq!(drop(b"x\n2\n"), "a-2.csv");
        assert_eq!(drop(b"x\n2\n"), "a-2.csv");
        assert_eq!(drop(b"x\n3\n"), "a-3.csv");
        assert_eq!(std::fs::read(dir.join("a.csv")).unwrap(), b"x\n1\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
