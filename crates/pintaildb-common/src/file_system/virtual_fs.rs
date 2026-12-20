// Ported from cpp-baseline/src/common/virtual_file_system.cpp
// @ rust-port-baseline
//
//! `VirtualFileSystem`: the file system of a database instance, which gives each path to the file system that
//! takes it.

use super::{FileHandle, FileOpener, FileStats, FileSystem, LocalFileSystem, OpenFlags};
use crate::{Error, ErrorKind, Result};
use parking_lot::RwLock;
use std::collections::BTreeSet;
use std::sync::Arc;

/// `VirtualFileSystem`.
pub struct VirtualFileSystem {
    /// `sub_systems`, in the order they were registered
    sub_systems: RwLock<Vec<Arc<dyn FileSystem>>>,
    /// `default_fs`
    local: Arc<dyn FileSystem>,
    /// `disabled_file_systems`
    disabled: RwLock<BTreeSet<String>>,
    /// what the remote file systems did for the database
    remote_stats: Arc<super::RemoteStats>,
}

impl std::fmt::Debug for VirtualFileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualFileSystem")
            .field("sub_systems", &self.sub_system_names())
            .field("disabled", &*self.disabled.read())
            .finish()
    }
}

impl Default for VirtualFileSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualFileSystem {
    /// The local file system, and no other.
    pub fn new() -> Self {
        Self {
            sub_systems: RwLock::new(Vec::new()),
            local: Arc::new(LocalFileSystem),
            disabled: RwLock::new(BTreeSet::new()),
            remote_stats: Arc::default(),
        }
    }

    /// The counters of the database's remote reads and writes, which its openers give the remote file systems.
    pub fn remote_stats(&self) -> &Arc<super::RemoteStats> {
        &self.remote_stats
    }

    /// `RegisterSubSystem`.
    pub fn register(&self, file_system: Arc<dyn FileSystem>) -> Result<()> {
        let mut sub_systems = self.sub_systems.write();
        if sub_systems.iter().any(|fs| fs.name() == file_system.name()) {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                format!(
                    "Filesystem with name {} has already been registered, cannot re-register!",
                    file_system.name()
                ),
            ));
        }
        sub_systems.push(file_system);
        Ok(())
    }

    /// `ListSubSystems`.
    pub fn sub_system_names(&self) -> Vec<String> {
        self.sub_systems.read().iter().map(|fs| fs.name().to_string()).collect()
    }

    /// `SetDisabledFileSystems`: the file systems whose files may no longer be opened.
    pub fn set_disabled(&self, names: impl IntoIterator<Item = String>) {
        *self.disabled.write() = names.into_iter().collect();
    }

    /// `FindFileSystemInternal`: the file system of `path`, unless it is disabled.
    pub fn find(&self, path: &str) -> Result<Arc<dyn FileSystem>> {
        let found = self
            .sub_systems
            .read()
            .iter()
            .find(|fs| fs.can_handle(path))
            .cloned()
            .unwrap_or_else(|| self.local.clone());
        if self.disabled.read().contains(found.name()) {
            return Err(Error::new(
                ErrorKind::Permission,
                format!("File system {} has been disabled by configuration", found.name()),
            ));
        }
        Ok(found)
    }

    /// Runs `f` with the file system of `path` and the opener to read it with: the client's, or what its database has
    /// rights to the path with ([`FileOpener::granted`]).
    fn reading<T>(
        &self,
        path: &str,
        opener: &dyn FileOpener,
        f: impl FnOnce(Arc<dyn FileSystem>, &dyn FileOpener) -> Result<T>,
    ) -> Result<T> {
        let system = self.find(path)?;
        match opener.granted(path)? {
            Some(granted) => f(system, &*granted),
            None => f(system, opener),
        }
    }

    /// The file system of `path`, to write there with the client's opener: refused where the database has rights of its
    /// own, which are to read.
    fn writing(&self, path: &str, opener: &dyn FileOpener) -> Result<Arc<dyn FileSystem>> {
        let system = self.find(path)?;
        if opener.granted(path)?.is_some() {
            return Err(Error::new(
                ErrorKind::Permission,
                format!("\"{path}\" cannot be written: this database may only read the files there"),
            ));
        }
        Ok(system)
    }
}

impl FileSystem for VirtualFileSystem {
    fn name(&self) -> &str {
        "VirtualFileSystem"
    }

    fn can_handle(&self, _path: &str) -> bool {
        false
    }

    fn apply_settings(&self, opener: &dyn FileOpener) {
        for file_system in self.sub_systems.read().iter() {
            file_system.apply_settings(opener);
        }
    }

    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        if flags.write || flags.append || flags.create || flags.create_new {
            return self.writing(path, opener)?.open(path, flags, opener);
        }
        self.reading(path, opener, |system, opener| system.open(path, flags, opener))
    }

    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>> {
        self.reading(pattern, opener, |system, opener| system.glob(pattern, opener))
    }

    fn glob_files(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Box<dyn super::GlobFiles>> {
        self.reading(pattern, opener, |system, opener| system.glob_files(pattern, opener))
    }

    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        self.reading(path, opener, |system, opener| system.file_exists(path, opener))
    }

    fn directory_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        self.reading(path, opener, |system, opener| system.directory_exists(path, opener))
    }

    fn stats(&self, path: &str, opener: &dyn FileOpener) -> Result<Option<FileStats>> {
        self.reading(path, opener, |system, opener| system.stats(path, opener))
    }

    fn is_pipe(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        self.reading(path, opener, |system, opener| system.is_pipe(path, opener))
    }

    fn remove_file(&self, path: &str, opener: &dyn FileOpener) -> Result<()> {
        self.writing(path, opener)?.remove_file(path, opener)
    }

    /// `VirtualFileSystem::RemoveFiles`: each file system given its own files, in one call.
    fn remove_files(&self, paths: &[String], opener: &dyn FileOpener) -> Result<()> {
        let mut by_system: Vec<(Arc<dyn FileSystem>, Vec<String>)> = Vec::new();
        for path in paths {
            let system = self.writing(path, opener)?;
            match by_system.iter_mut().find(|(found, _)| Arc::ptr_eq(found, &system)) {
                Some((_, files)) => files.push(path.clone()),
                None => by_system.push((system, vec![path.clone()])),
            }
        }
        for (system, files) in by_system {
            system.remove_files(&files, opener)?;
        }
        Ok(())
    }

    /// Each file system asked for its own files, in one call for each opener they are read with.
    fn read_grants(
        &self,
        paths: &[String],
        lifetime: std::time::Duration,
        look: bool,
        opener: &dyn FileOpener,
    ) -> Result<Option<Vec<super::ReadGrant>>> {
        type Group = (
            Arc<dyn FileSystem>,
            Option<Arc<dyn FileOpener + Send + Sync>>,
            Vec<usize>,
        );
        let mut groups: Vec<Group> = Vec::new();
        for (at, path) in paths.iter().enumerate() {
            let (system, granted) = (self.find(path)?, opener.granted(path)?);
            let same = |found: &&mut Group| {
                Arc::ptr_eq(&found.0, &system)
                    && match (&found.1, &granted) {
                        (Some(found), Some(granted)) => Arc::ptr_eq(found, granted),
                        (None, None) => true,
                        _ => false,
                    }
            };
            match groups.iter_mut().find(same) {
                Some((_, _, files)) => files.push(at),
                None => groups.push((system, granted, vec![at])),
            }
        }
        let mut grants = vec![None; paths.len()];
        for (system, granted, files) in groups {
            let own: Vec<String> = files.iter().map(|&at| paths[at].clone()).collect();
            let opener = match &granted {
                Some(granted) => &**granted as &dyn FileOpener,
                None => opener,
            };
            let Some(granted) = system.read_grants(&own, lifetime, look, opener)? else {
                return Ok(None);
            };
            for (at, grant) in files.into_iter().zip(granted) {
                grants[at] = Some(grant);
            }
        }
        Ok(grants.into_iter().collect())
    }

    fn create_directory(&self, path: &str, opener: &dyn FileOpener) -> Result<()> {
        self.writing(path, opener)?.create_directory(path, opener)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_system::NoOpener;

    /// A file system of `mem://` paths that has one file of each name, holding its name.
    struct Names;

    struct NameFile(String);

    impl FileHandle for NameFile {
        fn path(&self) -> &str {
            &self.0
        }
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
            let data = self.0.as_bytes();
            let start = (offset as usize).min(data.len());
            let n = buf.len().min(data.len() - start);
            buf[..n].copy_from_slice(&data[start..start + n]);
            Ok(n)
        }
        fn write_at(&self, _buf: &[u8], _offset: u64) -> Result<()> {
            Err(Error::new(ErrorKind::Io, "read-only"))
        }
        fn size(&self) -> Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn last_modified(&self) -> Result<Option<i64>> {
            Ok(None)
        }
        fn sync(&self) -> Result<()> {
            Ok(())
        }
        fn truncate(&self, _len: u64) -> Result<()> {
            Ok(())
        }
        fn on_disk(&self) -> bool {
            false
        }
    }

    impl FileSystem for Names {
        fn name(&self) -> &str {
            "NamesFileSystem"
        }
        fn can_handle(&self, path: &str) -> bool {
            path.starts_with("mem://")
        }
        fn open(&self, path: &str, _flags: OpenFlags, _opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
            Ok(Box::new(NameFile(path.to_string())))
        }
        fn glob(&self, pattern: &str, _opener: &dyn FileOpener) -> Result<Vec<String>> {
            Ok(vec![pattern.to_string()])
        }
        fn file_exists(&self, _path: &str, _opener: &dyn FileOpener) -> Result<bool> {
            Ok(true)
        }
        fn directory_exists(&self, _path: &str, _opener: &dyn FileOpener) -> Result<bool> {
            Ok(false)
        }
        fn stats(&self, path: &str, _opener: &dyn FileOpener) -> Result<Option<FileStats>> {
            Ok(Some(FileStats {
                size: path.len() as u64,
                last_modified: None,
                is_directory: false,
            }))
        }
        fn remove_file(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
            Ok(())
        }
        fn create_directory(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_path_goes_to_the_file_system_that_takes_it() {
        let vfs = VirtualFileSystem::new();
        vfs.register(Arc::new(Names)).unwrap();
        assert!(vfs.register(Arc::new(Names)).is_err());
        assert_eq!(vfs.find("mem://x").unwrap().name(), "NamesFileSystem");
        assert_eq!(vfs.find("/tmp/x").unwrap().name(), "LocalFileSystem");
        let file = vfs.open("mem://abc", OpenFlags::READ, &NoOpener).unwrap();
        let mut buf = [0u8; 16];
        let n = file.read_at(&mut buf, 6).unwrap();
        assert_eq!(&buf[..n], b"abc");
        assert_eq!(vfs.sub_system_names(), vec!["NamesFileSystem".to_string()]);
    }

    #[test]
    fn a_disabled_file_system_opens_nothing() {
        let vfs = VirtualFileSystem::new();
        vfs.register(Arc::new(Names)).unwrap();
        vfs.set_disabled(["LocalFileSystem".to_string()]);
        let error = vfs.open("/tmp/x", OpenFlags::READ, &NoOpener).err().unwrap();
        assert_eq!(error.kind, ErrorKind::Permission);
        assert!(
            error
                .to_string()
                .contains("File system LocalFileSystem has been disabled by configuration")
        );
        assert!(vfs.open("mem://x", OpenFlags::READ, &NoOpener).is_ok());
    }
}
