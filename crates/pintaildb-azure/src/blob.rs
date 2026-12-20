// Ported from azure-ext/src/azure_blob_filesystem.cpp (`AzureBlobStorageFileSystem`, `AzureBlobStorageFileHandle`)
// and the open and read parts of azure-ext/src/azure_filesystem.cpp, at the commit
// cpp-baseline/.github/config/extensions/azure.cmake pins @ rust-port-baseline
//
//! [`AzureBlobFileSystem`]: `az://` and `azure://` paths, blobs of Blob Storage. A blob opens with its properties
//! (HEAD), reads with range GETs, and is written as block blob: each `azure_write_block_size` bytes become a staged
//! block (`Put Block`), and `sync` commits them all (`Put Block List`), every
//! `azure_write_staged_blocks_per_commit` blocks as well where that is set. A glob lists the container from the
//! pattern's prefix up to its first wildcard (`List Blobs`) and matches the names a segment at a time. Directories
//! do not exist in Blob Storage: a "directory" exists when a blob's name starts with it.

use crate::account::{self, Account};
use crate::glob::{Glob, Listed, Lister, Page};
use crate::rest::{self, RequestFailure};
use crate::url::{BLOB_PREFIXES, ParsedUrl, parse_url};
use crate::{
    Options, Properties, ReadFile, cached_properties, check_flags, http_date_micros, open_error, operation_error,
    remember_listed, strip_etag_quotes,
};
use base64::Engine;
use bytes::Bytes;
use parking_lot::Mutex;
use pintaildb_common::file_system::{FileHandle, FileOpener, FileStats, FileSystem, FoundFiles, GlobFiles, OpenFlags};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_httpfs::client::{Method, Response};
use std::sync::Arc;

const NAME: &str = "AzureBlobStorageFileSystem";

/// `AzureBlobStorageFileSystem`.
#[derive(Debug, Default)]
pub struct AzureBlobFileSystem;

/// `MakeBlockId`: the block's number, big-endian in four bytes, in base64 (the same length for every block).
fn block_id(i: u32) -> String {
    base64::engine::general_purpose::STANDARD.encode(i.to_be_bytes())
}

/// The properties of a `Get Blob Properties` or `Put Block List` answer; `hdi_isfolder` (an ADLS Gen2 account's
/// folder) or a name ending in `/` (the "foo/" convention) is a directory.
fn properties_of(response: &Response, path: &str) -> Properties {
    let is_directory = path.ends_with('/')
        || response
            .header("x-ms-meta-hdi_isfolder")
            .is_some_and(|value| value == "true");
    Properties {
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
    }
}

/// A container client: the account and the container.
struct Container {
    account: Account,
    name: String,
}

impl Container {
    fn connect(opener: &dyn FileOpener, path: &str, url: &ParsedUrl) -> Result<Self> {
        Ok(Self {
            account: account::connect_blob(opener, path, url)?,
            name: url.container.clone(),
        })
    }

    fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, String)],
        body: Bytes,
    ) -> std::result::Result<Response, RequestFailure> {
        self.account.send(method, url, headers, body)
    }

    fn blob_url(&self, blob: &str) -> String {
        self.account.url_of(&self.name, blob)
    }

    /// `Get Blob Properties`.
    fn properties(&self, blob: &str, path: &str) -> std::result::Result<Properties, RequestFailure> {
        let response = self.send(Method::Head, &self.blob_url(blob), &[], Bytes::new())?;
        Ok(properties_of(&response, path))
    }

    /// `CommitBlockList` of `ids`: an empty list creates or empties the blob.
    fn commit(&self, blob: &str, ids: &[String]) -> std::result::Result<Response, RequestFailure> {
        self.send(
            Method::Put,
            &format!("{}?comp=blocklist", self.blob_url(blob)),
            &[("Content-Type", "application/xml".to_string())],
            Bytes::from(crate::xml::block_list(ids)),
        )
    }

    /// `List Blobs` from `prefix`: one page, from `marker`, of every name or (`recursive` false) up to the next `/`.
    fn list(
        &self,
        prefix: &str,
        marker: &str,
        recursive: bool,
    ) -> std::result::Result<crate::xml::Listing, RequestFailure> {
        let mut url = format!(
            "{}?restype=container&comp=list&prefix={}",
            self.account.url_of(&self.name, ""),
            rest::encode_query(prefix)
        );
        if !recursive {
            url += "&delimiter=%2F";
        }
        if !marker.is_empty() {
            url += &format!("&marker={}", rest::encode_query(marker));
        }
        let response = self.send(Method::Get, &url, &[], Bytes::new())?;
        crate::xml::parse_listing(&String::from_utf8_lossy(&response.body))
            .ok_or_else(|| RequestFailure::Other("Azure sent a blob listing that is not XML".to_string()))
    }
}

impl Lister for Container {
    fn page(&self, prefix: &str, marker: &str, recursive: bool) -> std::result::Result<Page, RequestFailure> {
        let page = self.list(prefix, marker, recursive)?;
        let directories = page.prefixes.into_iter().map(|prefix| Listed {
            name: prefix.strip_suffix('/').unwrap_or(&prefix).to_string(),
            properties: Properties {
                is_directory: true,
                ..Properties::default()
            },
        });
        let blobs = page.blobs.into_iter().map(|blob| Listed {
            properties: Properties {
                size: blob.size,
                last_modified: http_date_micros(&blob.last_modified),
                etag: strip_etag_quotes(&blob.etag),
                is_directory: false,
            },
            name: blob.name,
        });
        Ok(Page {
            listed: blobs.chain(directories).collect(),
            next: page.next_marker,
        })
    }
}

/// `AzureBlobStorageFileHandle` opened for writing: the block being filled, and the blocks staged and committed.
struct WriteFile {
    path: String,
    container: Container,
    blob: String,
    options: Options,
    state: Mutex<WriteState>,
}

#[derive(Default)]
struct WriteState {
    buffer: Vec<u8>,
    /// the bytes written so far (`length`, `file_offset`)
    length: u64,
    committed_blocks: u32,
    staged_blocks: u32,
    last_modified: Option<i64>,
}

impl WriteFile {
    /// `StageWriteBuffer`.
    fn stage(&self, state: &mut WriteState) -> Result<()> {
        if state.buffer.is_empty() {
            return Ok(());
        }
        let id = block_id(state.committed_blocks + state.staged_blocks);
        let url = format!(
            "{}?comp=block&blockid={}",
            self.container.blob_url(&self.blob),
            rest::encode_query(&id)
        );
        self.container
            .send(Method::Put, &url, &[], Bytes::from(std::mem::take(&mut state.buffer)))
            .map_err(|failure| operation_error(NAME, "Write to", &format!("'{}'", self.path), failure))?;
        state.staged_blocks += 1;
        Ok(())
    }

    /// `Sync`: the buffer staged, and every block committed.
    fn commit(&self, state: &mut WriteState) -> Result<()> {
        self.stage(state).and_then(|()| {
            if state.staged_blocks == 0 {
                return Ok(());
            }
            let total = state.committed_blocks + state.staged_blocks;
            let ids: Vec<String> = (0..total).map(block_id).collect();
            let response = self
                .container
                .commit(&self.blob, &ids)
                .map_err(|failure| operation_error(NAME, "FileSync of", &format!("'{}'", self.path), failure))?;
            state.last_modified = response.header("last-modified").and_then(http_date_micros);
            state.committed_blocks = total;
            state.staged_blocks = 0;
            Ok(())
        })
    }
}

impl FileHandle for WriteFile {
    fn path(&self) -> &str {
        &self.path
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> Result<usize> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "Unsupported: cannot open an Azure blob in read+write mode",
        ))
    }

    /// `Write`: in order only; a full block is staged.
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
                    && u64::from(state.staged_blocks) >= self.options.write_staged_blocks_per_commit
                {
                    self.commit(&mut state)?;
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

    fn sync(&self) -> Result<()> {
        let mut state = self.state.lock();
        self.commit(&mut state)
    }

    fn truncate(&self, _len: u64) -> Result<()> {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "AzureBlobStorageFileSystem: Truncate is not implemented!",
        ))
    }

    fn on_disk(&self) -> bool {
        false
    }
}

impl AzureBlobFileSystem {
    /// The glob of `pattern`; `None` for a path without `*`, `[` or `\`, which names one blob.
    fn open_glob(pattern: &str, opener: &dyn FileOpener) -> Result<Option<Glob>> {
        let url = parse_url(pattern)?;
        let Some(first_wildcard) = url.path.find(['*', '[', '\\']) else {
            return Ok(None);
        };
        let container = Arc::new(Container::connect(opener, pattern, &url)?);
        Ok(Some(Glob::of_names(
            container,
            opener,
            NAME,
            pattern,
            url.container_url(),
            &url.path,
            first_wildcard,
        )))
    }

    /// `CreateHandle` and `LoadRemoteFileInfo` for reading: the blob's properties, or `None` for a blob that is not
    /// there where `missing_is_none`.
    fn properties(
        path: &str,
        opener: &dyn FileOpener,
        missing_is_none: bool,
    ) -> Result<Option<(Container, String, Properties)>> {
        let url = parse_url(path)?;
        let container = Container::connect(opener, path, &url)?;
        if let Some(properties) = cached_properties(opener, path) {
            return Ok(Some((container, url.path, properties)));
        }
        match container.properties(&url.path, path) {
            Ok(properties) => {
                remember_listed(opener.metadata_cache().as_deref(), path, &properties);
                Ok(Some((container, url.path, properties)))
            }
            Err(RequestFailure::Storage(error)) if error.status == 404 && missing_is_none => Ok(None),
            Err(failure) => Err(open_error(path, failure)),
        }
    }

    /// `LoadRemoteFileInfo` for writing: the blob emptied, or created where it is not there.
    fn open_for_writing(path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        let url = parse_url(path)?;
        let options = Options::from_opener(opener)?;
        let container = Container::connect(opener, path, &url)?;
        if let Some(cache) = opener.metadata_cache() {
            cache.erase(path);
        }
        // a blob that is there is emptied (C++ commits the new blocks over it, which comes to the same)
        match container.properties(&url.path, path) {
            Ok(_) => {}
            Err(RequestFailure::Storage(error)) if error.status == 404 && (flags.create || flags.create_new) => {}
            Err(failure) => return Err(open_error(path, failure)),
        }
        let response = container
            .commit(&url.path, &[])
            .map_err(|failure| open_error(path, failure))?;
        Ok(Box::new(WriteFile {
            path: path.to_string(),
            blob: url.path,
            options,
            state: Mutex::new(WriteState {
                last_modified: response.header("last-modified").and_then(http_date_micros),
                ..WriteState::default()
            }),
            container,
        }))
    }
}

impl FileSystem for AzureBlobFileSystem {
    fn name(&self) -> &str {
        NAME
    }

    /// `CanHandleFile`.
    fn can_handle(&self, path: &str) -> bool {
        BLOB_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
    }

    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        check_flags(flags, "blob")?;
        if flags.write {
            return Self::open_for_writing(path, flags, opener);
        }
        let options = Options::from_opener(opener)?;
        let (container, blob, properties) =
            Self::properties(path, opener, false)?.expect("a missing blob is an error here");
        Ok(Box::new(ReadFile {
            path: path.to_string(),
            url: container.blob_url(&blob),
            account: container.account,
            properties,
            options,
            file_system: NAME,
        }))
    }

    /// `Glob`: a path without `*`, `[` or `\` is itself if it exists; otherwise the container's blobs from the
    /// pattern's prefix that match it.
    fn glob(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Vec<String>> {
        match Self::open_glob(pattern, opener)? {
            Some(glob) => glob.expand(),
            None if self.file_exists(pattern, opener)? => Ok(vec![pattern.to_string()]),
            None => Ok(Vec::new()),
        }
    }

    /// [`FileSystem::glob`], a page at a time.
    fn glob_files(&self, pattern: &str, opener: &dyn FileOpener) -> Result<Box<dyn GlobFiles>> {
        Ok(match Self::open_glob(pattern, opener)? {
            Some(glob) => Box::new(glob),
            None => Box::new(FoundFiles(Some(self.glob(pattern, opener)?))),
        })
    }

    /// `FileExists`: whether it opens (a "directory" marker too, as in C++).
    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        Ok(Self::properties(path, opener, true)?.is_some())
    }

    /// `DirectoryExists`: whether a blob's name starts with `path/`.
    fn directory_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        let slashed = if path.ends_with('/') {
            path.to_string()
        } else {
            format!("{path}/")
        };
        let url = parse_url(&slashed)?;
        let container = Container::connect(opener, path, &url)?;
        let page = container
            .list(&url.path, "", true)
            .map_err(|failure| operation_error(NAME, "Read to", &slashed, failure))?;
        Ok(!page.blobs.is_empty())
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
        let container = Container::connect(opener, path, &url)?;
        if let Some(cache) = opener.metadata_cache() {
            cache.erase(path);
        }
        container
            .send(Method::Delete, &container.blob_url(&url.path), &[], Bytes::new())
            .map(|_| ())
            .map_err(|failure| operation_error(NAME, "Delete of", path, failure))
    }

    /// `CreateDirectory`: nothing to do, Blob Storage has no directories.
    fn create_directory(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_ids_are_eight_characters() {
        assert_eq!(block_id(0), "AAAAAA==");
        assert_eq!(block_id(1), "AAAAAQ==");
        assert_eq!(block_id(49_999).len(), 8);
    }
}
