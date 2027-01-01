// Ported from cpp-baseline/src/common/local_file_system.cpp
// @ rust-port-baseline
//
//! `LocalFileSystem`: the files of the local disk.

use super::{FileHandle, FileOpener, FileStats, FileSystem, OpenFlags, epoch_micros, glob_match, has_glob, io_error};
use crate::Result;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Arc;

/// `LocalFileSystem`.
#[derive(Debug, Default)]
pub struct LocalFileSystem;

/// An open local file.
#[derive(Debug)]
struct LocalFile {
    path: String,
    file: Arc<File>,
}

/// A local file that is open already and stays open when the handle is dropped, as long as `file` is held elsewhere.
pub fn shared_local_file(path: &str, file: Arc<File>) -> Arc<dyn FileHandle> {
    Arc::new(LocalFile {
        path: path.to_string(),
        file,
    })
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

/// Where the system has no call for it (WASI, as stable Rust has it), by moving the file's position: a WASM build has one
/// thread, so nothing else moves it meanwhile.
#[cfg(not(any(unix, windows)))]
fn read_at(mut file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.read(buf)
}

#[cfg(not(any(unix, windows)))]
fn write_at(mut file: &File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    use std::io::{Seek, SeekFrom, Write};
    file.seek(SeekFrom::Start(offset))?;
    file.write(buf)
}

impl FileHandle for LocalFile {
    fn path(&self) -> &str {
        &self.path
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            match read_at(&self.file, &mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io_error(format!("Cannot read file \"{}\": {e}", self.path))),
            }
        }
        Ok(done)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let mut done = 0;
        while done < buf.len() {
            match write_at(&self.file, &buf[done..], offset + done as u64) {
                Ok(0) => {
                    return Err(io_error(format!(
                        "Could not write file \"{}\": no bytes written",
                        self.path
                    )));
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io_error(format!("Could not write file \"{}\": {e}", self.path))),
            }
        }
        Ok(())
    }

    fn size(&self) -> Result<u64> {
        self.file
            .metadata()
            .map(|m| m.len())
            .map_err(|e| io_error(format!("Failed to get file size for file \"{}\": {e}", self.path)))
    }

    fn last_modified(&self) -> Result<Option<i64>> {
        let modified = self.file.metadata().and_then(|m| m.modified()).map_err(|e| {
            io_error(format!(
                "Failed to get last modified time for file \"{}\": {e}",
                self.path
            ))
        })?;
        Ok(epoch_micros(modified))
    }

    fn sync(&self) -> Result<()> {
        self.file
            .sync_all()
            .map_err(|e| io_error(format!("Could not fsync file \"{}\": {e}", self.path)))
    }

    fn truncate(&self, len: u64) -> Result<()> {
        self.file
            .set_len(len)
            .map_err(|e| io_error(format!("Could not truncate file \"{}\": {e}", self.path)))
    }

    fn on_disk(&self) -> bool {
        true
    }
}

/// An entry of a directory.
struct Entry {
    name: String,
    /// a directory, or a link to one
    is_directory: bool,
    is_link: bool,
}

fn entries(directory: &str) -> Vec<Entry> {
    let path = if directory.is_empty() { "." } else { directory };
    let Ok(listing) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    listing
        .flatten()
        .map(|entry| {
            let file_type = entry.file_type().ok();
            let is_link = file_type.is_some_and(|t| t.is_symlink());
            Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_directory: match file_type {
                    Some(file_type) if !is_link => file_type.is_dir(),
                    _ => entry.path().is_dir(),
                },
                is_link,
            }
        })
        .collect()
}

/// `directory` and `name` joined by one `/`.
pub(crate) fn join(directory: &str, name: &str) -> String {
    match directory {
        "" => name.to_string(),
        d if d.ends_with('/') => format!("{d}{name}"),
        d => format!("{d}/{name}"),
    }
}

fn walk(directory: &str, segments: &[&str], result: &mut Vec<String>) {
    let Some((&segment, rest)) = segments.split_first() else {
        return;
    };
    if segment == "**" {
        // `CrawlDirectoryLevel`: the links in the directories it goes through are passed over, as one to a directory
        // above it would give the same files again and again
        walk(directory, rest, result);
        for entry in entries(directory).into_iter().filter(|entry| !entry.is_link) {
            let path = join(directory, &entry.name);
            if entry.is_directory {
                walk(&path, segments, result);
            } else if rest.is_empty() {
                // a `**` at the end is for all the files
                result.push(path);
            }
        }
        return;
    }
    if !has_glob(segment) {
        let path = join(directory, segment);
        if rest.is_empty() {
            if Path::new(&path).is_file() {
                result.push(path);
            }
        } else {
            walk(&path, rest, result);
        }
        return;
    }
    for Entry { name, is_directory, .. } in entries(directory) {
        if !glob_match(name.as_bytes(), segment.as_bytes()) {
            continue;
        }
        if rest.is_empty() {
            if !is_directory {
                result.push(join(directory, &name));
            }
        } else if is_directory {
            walk(&join(directory, &name), rest, result);
        }
    }
}

/// `EISDIR`, the same number on Linux and macOS.
#[cfg(unix)]
fn is_a_directory() -> std::io::Error {
    std::io::Error::from_raw_os_error(21)
}

#[cfg(not(unix))]
fn is_a_directory() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::IsADirectory)
}

impl FileSystem for LocalFileSystem {
    fn name(&self) -> &str {
        "LocalFileSystem"
    }

    fn can_handle(&self, _path: &str) -> bool {
        false
    }

    fn open(&self, path: &str, flags: OpenFlags, _opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        let file = OpenOptions::new()
            .read(flags.read)
            .write(flags.write || flags.append)
            .append(flags.append)
            .create(flags.create || flags.create_new)
            .truncate(flags.create_new)
            .open(path)
            .map_err(|e| io_error(format!("Cannot open file \"{path}\": {e}")))?;
        // a directory opens on Unix, and fails at its first read: as `std::fs::read`, the open fails
        if flags.read && file.metadata().is_ok_and(|m| m.is_dir()) {
            return Err(io_error(format!("Cannot open file \"{path}\": {}", is_a_directory())));
        }
        Ok(Box::new(LocalFile {
            path: path.to_string(),
            file: Arc::new(file),
        }))
    }

    fn glob(&self, pattern: &str, _opener: &dyn FileOpener) -> Result<Vec<String>> {
        let (root, relative) = match pattern.strip_prefix('/') {
            Some(relative) => ("/", relative),
            None => ("", pattern),
        };
        // `Path`: a backslash separates as a slash does, and empty segments are dropped
        let segments: Vec<&str> = relative.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
        let mut result = Vec::new();
        walk(root, &segments, &mut result);
        result.sort();
        result.dedup();
        Ok(result)
    }

    fn file_exists(&self, path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        Ok(Path::new(path).is_file())
    }

    fn directory_exists(&self, path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        Ok(Path::new(path).is_dir())
    }

    fn stats(&self, path: &str, _opener: &dyn FileOpener) -> Result<Option<FileStats>> {
        let Ok(metadata) = std::fs::metadata(path) else {
            return Ok(None);
        };
        Ok(Some(FileStats {
            size: metadata.len(),
            last_modified: metadata.modified().ok().and_then(epoch_micros),
            is_directory: metadata.is_dir(),
        }))
    }

    fn is_pipe(&self, path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            Ok(std::fs::metadata(path).is_ok_and(|m| m.file_type().is_fifo()))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(false)
        }
    }

    fn remove_file(&self, path: &str, _opener: &dyn FileOpener) -> Result<()> {
        std::fs::remove_file(path).map_err(|e| io_error(format!("Could not remove file \"{path}\": {e}")))
    }

    fn create_directory(&self, path: &str, _opener: &dyn FileOpener) -> Result<()> {
        match std::fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && Path::new(path).is_dir() => Ok(()),
            Err(e) => Err(io_error(format!("Failed to create directory \"{path}\": {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_system::NoOpener;

    fn scratch(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("pintail-local-fs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn writes_and_reads_at_offsets() {
        let dir = scratch("rw");
        let path = format!("{dir}/f.bin");
        let fs = LocalFileSystem;
        let file = fs.open(&path, OpenFlags::WRITE_NEW, &NoOpener).unwrap();
        file.write_at(b"hello world", 0).unwrap();
        file.write_at(b"W", 6).unwrap();
        file.sync().unwrap();
        drop(file);
        let file = fs.open(&path, OpenFlags::READ, &NoOpener).unwrap();
        assert_eq!(file.size().unwrap(), 11);
        let mut buf = [0u8; 5];
        assert_eq!(file.read_at(&mut buf, 6).unwrap(), 5);
        assert_eq!(&buf, b"World");
        // past the end: as many as there are
        let mut buf = [0u8; 8];
        assert_eq!(file.read_at(&mut buf, 8).unwrap(), 3);
        assert_eq!(&buf[..3], b"rld");
        assert!(file.last_modified().unwrap().is_some());
        assert!(file.on_disk());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_errors_name_the_path() {
        let dir = scratch("errors");
        let fs = LocalFileSystem;
        let missing = fs
            .open(&format!("{dir}/missing"), OpenFlags::READ, &NoOpener)
            .err()
            .unwrap();
        assert!(missing.to_string().contains("Cannot open file"), "{missing}");
        let directory = fs.open(&dir, OpenFlags::READ, &NoOpener).err().unwrap();
        assert!(directory.to_string().contains("directory"), "{directory}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn globs_in_segments_and_across_directories() {
        let dir = scratch("glob");
        std::fs::create_dir_all(format!("{dir}/a/b")).unwrap();
        for file in ["x.csv", "y.tsv", "a/z.csv", "a/b/w.csv"] {
            std::fs::write(format!("{dir}/{file}"), "").unwrap();
        }
        let fs = LocalFileSystem;
        assert_eq!(
            fs.glob(&format!("{dir}/*.csv"), &NoOpener).unwrap(),
            vec![format!("{dir}/x.csv")]
        );
        assert_eq!(
            fs.glob(&format!("{dir}/**/*.csv"), &NoOpener).unwrap(),
            vec![
                format!("{dir}/a/b/w.csv"),
                format!("{dir}/a/z.csv"),
                format!("{dir}/x.csv")
            ]
        );
        assert!(fs.file_exists(&format!("{dir}/x.csv"), &NoOpener).unwrap());
        assert!(!fs.file_exists(&format!("{dir}/a"), &NoOpener).unwrap());
        assert!(fs.directory_exists(&format!("{dir}/a"), &NoOpener).unwrap());
        let stats = fs.stats(&format!("{dir}/x.csv"), &NoOpener).unwrap().unwrap();
        assert_eq!((stats.size, stats.is_directory), (0, false));
        assert!(stats.last_modified.is_some());
        assert!(fs.stats(&format!("{dir}/a"), &NoOpener).unwrap().unwrap().is_directory);
        assert_eq!(fs.stats(&format!("{dir}/none"), &NoOpener).unwrap(), None);
        fs.create_directory(&format!("{dir}/c"), &NoOpener).unwrap();
        fs.create_directory(&format!("{dir}/c"), &NoOpener).unwrap();
        fs.remove_file(&format!("{dir}/y.tsv"), &NoOpener).unwrap();
        assert!(!fs.file_exists(&format!("{dir}/y.tsv"), &NoOpener).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A `**` goes into no link, where one to a directory above it would give the same files over and over; the other
    /// segments of a pattern do, and where it starts may be a link.
    #[cfg(unix)]
    #[test]
    fn crawls_pass_over_links() {
        use std::os::unix::fs::symlink;
        let dir = scratch("links");
        std::fs::create_dir_all(format!("{dir}/data/a")).unwrap();
        std::fs::create_dir_all(format!("{dir}/other")).unwrap();
        for file in ["data/x.csv", "data/a/y.csv", "other/z.csv"] {
            std::fs::write(format!("{dir}/{file}"), "").unwrap();
        }
        symlink(format!("{dir}/data"), format!("{dir}/data/loop")).unwrap();
        symlink(format!("{dir}/other"), format!("{dir}/data/other")).unwrap();
        symlink(format!("{dir}/other/z.csv"), format!("{dir}/data/z.csv")).unwrap();
        symlink(format!("{dir}/data"), format!("{dir}/start")).unwrap();
        let glob = |pattern: &str| -> Vec<String> {
            let found = LocalFileSystem.glob(&format!("{dir}/{pattern}"), &NoOpener).unwrap();
            found.iter().map(|path| path[dir.len() + 1..].to_string()).collect()
        };
        // a link to a file is one of the files a name matches, and not one of all the files
        assert_eq!(glob("data/**/*.csv"), ["data/a/y.csv", "data/x.csv", "data/z.csv"]);
        assert_eq!(glob("data/**"), ["data/a/y.csv", "data/x.csv"]);
        assert_eq!(glob("start/**/*.csv"), ["start/a/y.csv", "start/x.csv", "start/z.csv"]);
        assert_eq!(glob("data/other/**"), ["data/other/z.csv"]);
        assert_eq!(
            glob("data/*/*.csv"),
            ["data/a/y.csv", "data/loop/x.csv", "data/loop/z.csv", "data/other/z.csv"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
