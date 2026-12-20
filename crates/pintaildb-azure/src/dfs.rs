// Ported from azure-ext/src/azure_dfs_filesystem.cpp (`AzureDfsStorageFileSystem`, `AzureDfsStorageFileHandle`,
// `Walk`), at the commit cpp-baseline/.github/config/extensions/azure.cmake pins @ rust-port-baseline
//
//! [`AzureDfsFileSystem`]: `abfss://` and `abfs://` paths, files of an ADLS Gen2 (hierarchical namespace) account,
//! on its `dfs` endpoint. A file opens with its properties (HEAD; `x-ms-resource-type` tells a directory), reads
//! with range GETs, and is written by appends at its end (`PATCH ?action=append`) of `azure_write_block_size`
//! bytes each, made visible by a flush (`PATCH ?action=flush`). A glob walks the directories (`List Paths`) the
//! pattern's segments match, and a pattern that ends in `**` lists the rest recursively.

use crate::account::{self, Account};
use crate::glob::{Glob, Listed, Lister, Page};
use crate::rest::{self, RequestFailure};
use crate::url::{DFS_PREFIXES, ParsedUrl, parse_url};
use crate::{
    Options, Properties, ReadFile, cached_properties, check_flags, http_date_micros, open_error, operation_error,
    remember_listed, strip_etag_quotes,
};
use bytes::Bytes;
use parking_lot::Mutex;
use pintaildb_common::file_system::{FileHandle, FileOpener, FileStats, FileSystem, FoundFiles, GlobFiles, OpenFlags};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_httpfs::client::{Method, Response};
use std::sync::Arc;

const NAME: &str = "AzureDfsStorageFileSystem";

/// `AzureDfsStorageFileSystem`.
#[derive(Debug, Default)]
pub struct AzureDfsFileSystem;

/// The `paths` of a `List Paths` answer.
pub fn parse_paths(body: &[u8]) -> Option<Vec<Listed>> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    let text = |value: &serde_json::Value| match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    };
    Some(
        json["paths"]
            .as_array()?
            .iter()
            .map(|path| Listed {
                name: text(&path["name"]),
                properties: Properties {
                    is_directory: text(&path["isDirectory"]) == "true",
                    size: text(&path["contentLength"]).parse().unwrap_or(0),
                    last_modified: http_date_micros(&text(&path["lastModified"])),
                    etag: strip_etag_quotes(&text(&path["etag"])),
                },
            })
            .collect(),
    )
}

/// A file system (container) client.
struct FileSystemClient {
    account: Account,
    name: String,
}

impl FileSystemClient {
    fn connect(opener: &dyn FileOpener, path: &str, url: &ParsedUrl) -> Result<Self> {
        Ok(Self {
            account: account::connect_dfs(opener, path, url)?,
            name: url.container.clone(),
        })
    }

    fn send(&self, method: Method, url: &str, body: Bytes) -> std::result::Result<Response, RequestFailure> {
        self.account.send(method, url, &[], body)
    }

    fn path_url(&self, path: &str) -> String {
        self.account.url_of(&self.name, path)
    }

    /// `GetProperties`.
    fn properties(&self, file: &str, path: &str) -> std::result::Result<Properties, RequestFailure> {
        let response = self.send(Method::Head, &self.path_url(file), Bytes::new())?;
        let is_directory = path.ends_with('/')
            || response
                .header("x-ms-resource-type")
                .is_some_and(|kind| kind == "directory");
        Ok(Properties {
            size: if is_directory {
                0
            } else {
                response
                    .header("content-length")
                    .and_then(|length| length.parse().ok())
                    .unwrap_or(0)
            },
            last_modified: response.header("last-modified").and_then(http_date_micros),
            etag: strip_etag_quotes(response.header("etag").unwrap_or_default()),
            is_directory,
        })
    }

    /// `Create` of a file (emptied where it is there) or a directory.
    fn create(&self, path: &str, resource: &str) -> std::result::Result<Response, RequestFailure> {
        self.send(
            Method::Put,
            &format!("{}?resource={resource}", self.path_url(path)),
            Bytes::new(),
        )
    }
}

impl Lister for FileSystemClient {
    /// `ListPaths`: a page of the directory `prefix`.
    fn page(&self, prefix: &str, marker: &str, recursive: bool) -> std::result::Result<Page, RequestFailure> {
        let mut url = format!(
            "{}?resource=filesystem&recursive={recursive}",
            self.account.url_of(&self.name, "")
        );
        let directory = prefix.strip_suffix('/').unwrap_or(prefix);
        if !directory.is_empty() {
            url += &format!("&directory={}", rest::encode_query(directory));
        }
        if !marker.is_empty() {
            url += &format!("&continuation={}", rest::encode_query(marker));
        }
        let response = self.send(Method::Get, &url, Bytes::new())?;
        Ok(Page {
            listed: parse_paths(&response.body)
                .ok_or_else(|| RequestFailure::Other("Azure sent a path listing that is not JSON".into()))?,
            next: response.header("x-ms-continuation").unwrap_or_default().to_string(),
        })
    }
}

/// `AzureDfsStorageFileHandle` opened for writing: the bytes not yet appended, and where the next append goes.
struct WriteFile {
    path: String,
    client: FileSystemClient,
    file: String,
    options: Options,
    state: Mutex<WriteState>,
}

#[derive(Default)]
struct WriteState {
    buffer: Vec<u8>,
    /// the bytes written (`file_offset`)
    length: u64,
    /// the bytes appended (`staged_offset`)
    appended: u64,
    staged_blocks: u64,
    last_modified: Option<i64>,
}

impl WriteFile {
    fn failure(&self, failure: RequestFailure) -> Error {
        operation_error(NAME, "FileSync of", &format!("'{}'", self.path), failure)
    }

    /// `StageWriteBuffer`: the buffer appended at the end of what was.
    fn stage(&self, state: &mut WriteState) -> Result<()> {
        if state.buffer.is_empty() {
            return Ok(());
        }
        let url = format!(
            "{}?action=append&position={}",
            self.client.path_url(&self.file),
            state.appended
        );
        let body = Bytes::from(std::mem::take(&mut state.buffer));
        let len = body.len() as u64;
        self.client
            .send(Method::Patch, &url, body)
            .map_err(|failure| self.failure(failure))?;
        state.appended += len;
        state.staged_blocks += 1;
        Ok(())
    }

    /// `Sync`: what is buffered appended, and all of it flushed.
    fn flush(&self, state: &mut WriteState, close: bool) -> Result<()> {
        self.stage(state)?;
        if state.staged_blocks == 0 && !close {
            return Ok(());
        }
        let url = format!(
            "{}?action=flush&position={}&close={close}",
            self.client.path_url(&self.file),
            state.appended
        );
        let response = self
            .client
            .send(Method::Patch, &url, Bytes::new())
            .map_err(|failure| self.failure(failure))?;
        state.last_modified = response.header("last-modified").and_then(http_date_micros);
        state.staged_blocks = 0;
        Ok(())
    }
}

impl FileHandle for WriteFile {
    fn path(&self) -> &str {
        &self.path
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> Result<usize> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "Unsupported: cannot open an Azure file in read+write mode",
        ))
    }

    /// `Write`: in order only; a full block is appended.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let mut state = self.state.lock();
        if offset != state.length {
            return Err(Error::new(
                ErrorKind::Internal,
                "Write supported only sequentially or at location=0",
            ));
        }
        let block_size = usize::try_from(self.options.write_block_size).unwrap_or(usize::MAX);
        let mut rest = buf;
        while !rest.is_empty() {
            let space = block_size - state.buffer.len();
            let (now, later) = rest.split_at(space.min(rest.len()));
            state.buffer.extend_from_slice(now);
            rest = later;
            if state.buffer.len() == block_size {
                self.stage(&mut state)?;
                if self.options.write_staged_blocks_per_commit > 0
                    && state.staged_blocks >= self.options.write_staged_blocks_per_commit
                {
                    self.flush(&mut state, false)?;
                }
            }
        }
        state.length += buf.len() as u64;
        Ok(())
    }

    fn size(&self) -> Result<u64> {
        Ok(self.state.lock().length)
    }

    fn last_modified(&self) -> Result<Option<i64>> {
        Ok(self.state.lock().last_modified)
    }

    /// `Close`'s `Sync(true)`: the end of a file written (`OutputFile::finish`, the C API's close).
    fn sync(&self) -> Result<()> {
        let mut state = self.state.lock();
        self.flush(&mut state, true)
    }

    fn truncate(&self, _len: u64) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "AzureDfsStorageFileSystem: Truncate is not implemented!",
        ))
    }

    fn on_disk(&self) -> bool {
        false
    }
}

/// The path a request names: a trailing `/` is a hint of a directory, not part of the name.
fn resource_path(path: &str) -> &str {
    if path.len() > 1 {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    }
}

impl AzureDfsFileSystem {
    /// The glob of `pattern`; `None` for a path without `*`, `[` or `\`, which names one file.
    fn open_glob(pattern: &str, opener: &dyn FileOpener) -> Result<Option<Glob>> {
        let url = parse_url(pattern)?;
        let Some(first_wildcard) = url.path.find(['*', '[', '\\']) else {
            return Ok(None);
        };
        let client = Arc::new(FileSystemClient::connect(opener, pattern, &url)?);
        Ok(Some(Glob::of_directories(
            client,
            opener,
            NAME,
            url.container_url(),
            &url.path,
            first_wildcard,
        )))
    }

    fn properties(
        path: &str,
        opener: &dyn FileOpener,
        missing_is_none: bool,
    ) -> Result<Option<(FileSystemClient, String, Properties)>> {
        let url = parse_url(path)?;
        let client = FileSystemClient::connect(opener, path, &url)?;
        let file = resource_path(&url.path).to_string();
        if let Some(properties) = cached_properties(opener, path) {
            return Ok(Some((client, file, properties)));
        }
        match client.properties(&file, path) {
            Ok(properties) => {
                remember_listed(opener.metadata_cache().as_deref(), path, &properties);
                Ok(Some((client, file, properties)))
            }
            Err(RequestFailure::Storage(error)) if error.status == 404 && missing_is_none => Ok(None),
            Err(failure) => Err(open_error(path, failure)),
        }
    }

    fn open_for_writing(path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        let url = parse_url(path)?;
        let options = Options::from_opener(opener)?;
        let client = FileSystemClient::connect(opener, path, &url)?;
        let file = resource_path(&url.path).to_string();
        if let Some(cache) = opener.metadata_cache() {
            cache.erase(path);
        }
        match client.properties(&file, path) {
            Ok(_) => {}
            Err(RequestFailure::Storage(error)) if error.status == 404 && (flags.create || flags.create_new) => {}
            Err(failure) => return Err(open_error(path, failure)),
        }
        let response = client
            .create(&file, "file")
            .map_err(|failure| open_error(path, failure))?;
        Ok(Box::new(WriteFile {
            path: path.to_string(),
            file,
            options,
            state: Mutex::new(WriteState {
                last_modified: response.header("last-modified").and_then(http_date_micros),
                ..WriteState::default()
            }),
            client,
        }))
    }
}

impl FileSystem for AzureDfsFileSystem {
    fn name(&self) -> &str {
        NAME
    }

    /// `CanHandleFile`.
    fn can_handle(&self, path: &str) -> bool {
        DFS_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
    }

    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        check_flags(flags, "file")?;
        if flags.write {
            return Self::open_for_writing(path, flags, opener);
        }
        let options = Options::from_opener(opener)?;
        let (client, file, properties) =
            Self::properties(path, opener, false)?.expect("a missing file is an error here");
        Ok(Box::new(ReadFile {
            path: path.to_string(),
            url: client.path_url(&file),
            account: client.account,
            properties,
            options,
            // C++'s DFS reads name the blob file system in their errors
            file_system: "AzureBlobStorageFileSystem",
        }))
    }

    /// `Glob`: a path without `*`, `[` or `\` is itself if it is a file; otherwise the files the walk from the
    /// pattern's last directory before its first wildcard finds.
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>> {
        match Self::open_glob(pattern, opener)? {
            Some(glob) => glob.expand(),
            None if self.file_exists(pattern, opener)? => Ok(vec![pattern.to_string()]),
            None => Ok(Vec::new()),
        }
    }

    /// [`FileSystem::glob`], a directory or a page at a time.
    fn glob_files(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Box<dyn GlobFiles>> {
        Ok(match Self::open_glob(pattern, opener)? {
            Some(glob) => Box::new(glob),
            None => Box::new(FoundFiles(Some(self.glob(pattern, opener)?))),
        })
    }

    /// `FileExists`: whether it is a file.
    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        Ok(Self::properties(path, opener, true)?.is_some_and(|(_, _, properties)| !properties.is_directory))
    }

    /// `DirectoryExists`: whether it is a directory.
    fn directory_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        Ok(Self::properties(path, opener, true)?.is_some_and(|(_, _, properties)| properties.is_directory))
    }

    fn stats(&self, path: &str, opener: &dyn FileOpener) -> Result<Option<FileStats>> {
        Ok(
            Self::properties(path, opener, true)?.map(|(_, _, properties)| FileStats {
                size: properties.size,
                last_modified: properties.last_modified,
                is_directory: properties.is_directory,
            }),
        )
    }

    /// `RemoveFile`.
    fn remove_file(&self, path: &str, opener: &dyn FileOpener) -> Result<()> {
        let url = parse_url(path)?;
        let client = FileSystemClient::connect(opener, path, &url)?;
        if let Some(cache) = opener.metadata_cache() {
            cache.erase(path);
        }
        client
            .send(Method::Delete, &client.path_url(&url.path), Bytes::new())
            .map(|_| ())
            .map_err(|failure| operation_error(NAME, "Delete of", path, failure))
    }

    /// `CreateDirectory`.
    fn create_directory(&self, path: &str, opener: &dyn FileOpener) -> Result<()> {
        let url = parse_url(path)?;
        let client = FileSystemClient::connect(opener, path, &url)?;
        client
            .create(resource_path(&url.path), "directory")
            .map(|_| ())
            .map_err(|failure| operation_error(NAME, "CreateDirectory of", path, failure))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_path_listing() {
        let body = br#"{"paths":[{"name":"a/b.csv","contentLength":"12","lastModified":"Thu, 01 Jan 1970 00:00:01 GMT","etag":"0x1"},{"name":"a/c","isDirectory":"true","contentLength":"0"}]}"#;
        let paths = parse_paths(body).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].properties.size, 12);
        assert_eq!(paths[0].properties.last_modified, Some(1_000_000));
        assert!(!paths[0].properties.is_directory && paths[1].properties.is_directory);
        assert_eq!(resource_path("a/"), "a");
        assert_eq!(resource_path("/"), "/");
    }
}
