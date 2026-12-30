//! Reading files with the rights of a client of another process. Who has the credentials signs a URL for each file
//! ([`pintaildb_common::file_system::FileSystem::read_grants`]): it reads that one object, for minutes, and says
//! nothing of the keys. Who reads them has a [`GrantedFiles`], which opens the files it was granted, and no other.

use crate::client::{self, HttpParams, Method};
use crate::{
    FileInfo, Freshness, HttpFileSystem, RANGE_NOT_SUPPORTED, ReadCheck, ignored_range, request_error, s3::xml,
    status_error,
};
use bytes::Bytes;
use parking_lot::RwLock;
use pintaildb_common::file_system::metadata_cache::now_micros;
use pintaildb_common::file_system::{
    FileHandle, FileOpener, FileSeen, FileStats, FileSystem, OpenFlags, ReadGrant, is_remote,
};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::sync::Arc;

/// The remote files a process was granted to read, by path: a file system that has no other remote files.
#[derive(Default)]
pub struct GrantedFiles {
    urls: Arc<RwLock<HashMap<String, Arc<Urls>>>>,
}

/// The URLs of a grant. They are a right to read, so no error and no log shows them.
struct Urls {
    get: String,
    head: String,
}

impl GrantedFiles {
    pub fn new(grants: impl IntoIterator<Item = ReadGrant>) -> Self {
        let files = Self::default();
        files.grant(grants);
        files
    }

    /// Adds `grants`; a file that has one is read with the new one from here on, also by handles opened before.
    pub fn grant(&self, grants: impl IntoIterator<Item = ReadGrant>) {
        let mut urls = self.urls.write();
        for ReadGrant { path, get, head, .. } in grants {
            urls.insert(path, Arc::new(Urls { get, head }));
        }
    }

    fn urls(&self, path: &str) -> Result<Arc<Urls>> {
        self.urls.read().get(path).cloned().ok_or_else(|| {
            Error::new(
                ErrorKind::Permission,
                format!("'{path}' cannot be read here: the query was given no right to it"),
            )
        })
    }

    /// What the store says of the file at `path`.
    pub fn look(&self, path: &str, opener: &dyn FileOpener) -> Result<FileSeen> {
        Ok(file_info(path, &*self.urls(path)?, &HttpFileSystem::params(opener))?.seen())
    }
}

/// The error of an answer about `path`, with the code S3 gives; the rest of what S3 says may quote the signature.
fn refused(path: &str, method: Method, response: &client::Response) -> Error {
    let mut error = status_error(response, method, path);
    if let Some(said) = xml::parse_error(&String::from_utf8_lossy(&response.body))
        && !said.code.is_empty()
    {
        error.message = format!("{}: {}", error.message, said.code);
    }
    error
}

fn get(path: &str, urls: &Urls, headers: &[(String, String)], params: &HttpParams) -> Result<client::Response> {
    client::request(Method::Get, &urls.get, headers, params).map_err(|error| request_error(error, Method::Get, path))
}

/// What the store says of `path`: by a HEAD, or the first bytes where it refuses that; with the whole file where it
/// sent that, or gave no size.
fn file_info(path: &str, urls: &Urls, params: &HttpParams) -> Result<FileInfo> {
    let request_time = now_micros();
    let head = client::request(Method::Head, &urls.head, &[], params)
        .map_err(|error| request_error(error, Method::Head, path))?;
    if head.status == 200 {
        let info = FileInfo::from_response(&head, false, request_time, now_micros(), params);
        if info.size > 0 {
            return Ok(info);
        }
    } else if head.status == 404 || crate::retry::is_throttled(&head) {
        return Err(refused(path, Method::Head, &head));
    }
    let range = match head.status {
        200 => Vec::new(),
        _ => vec![("Range".to_string(), "bytes=0-1".to_string())],
    };
    let request_time = now_micros();
    let response = get(path, urls, &range, params)?;
    match response.status {
        200 | 206 | 202 => {
            let mut info =
                FileInfo::from_response(&response, response.status == 200, request_time, now_micros(), params);
            if let Some(whole) = &info.body {
                info.size = whole.len() as u64;
            }
            Ok(info)
        }
        _ => Err(refused(path, Method::Get, &response)),
    }
}

/// An open file that was granted.
struct GrantedFile {
    path: String,
    urls: Arc<RwLock<HashMap<String, Arc<Urls>>>>,
    /// the object read, without the signature
    object: String,
    params: HttpParams,
    info: FileInfo,
    check: ReadCheck,
    /// the whole file, where the store sent it all
    whole: RwLock<Option<Bytes>>,
    freshness: Freshness,
}

impl std::fmt::Debug for GrantedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrantedFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn not_written() -> Error {
    Error::new(ErrorKind::NotImplemented, "a granted file is only read")
}

fn part(data: &[u8], buf: &mut [u8], offset: u64) -> usize {
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(data.len());
    let count = buf.len().min(data.len() - start);
    buf[..count].copy_from_slice(&data[start..start + count]);
    count
}

impl FileHandle for GrantedFile {
    fn path(&self) -> &str {
        &self.path
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        if offset >= self.info.size || buf.is_empty() {
            return Ok(0);
        }
        let len = buf
            .len()
            .min(usize::try_from(self.info.size - offset).unwrap_or(usize::MAX));
        if let Some(whole) = &*self.whole.read() {
            return Ok(part(whole, &mut buf[..len], offset));
        }
        let mut headers = vec![(
            "Range".to_string(),
            format!("bytes={offset}-{}", offset + len as u64 - 1),
        )];
        headers.extend(self.check.headers());
        // the grant may have been renewed since the file was opened
        let urls = self.urls.read().get(&self.path).cloned();
        let urls = urls.ok_or_else(|| Error::new(ErrorKind::Internal, "an open file lost its grant"))?;
        let request_time = now_micros();
        let mut response = get(&self.path, &urls, &headers, &self.params)?;
        // a store that asked to wait may have answered after the grant ran out: once more with a newer one
        if response.status == 403 {
            let renewed = self.urls.read().get(&self.path).cloned();
            if let Some(renewed) = renewed.filter(|renewed| !Arc::ptr_eq(renewed, &urls)) {
                response = get(&self.path, &renewed, &headers, &self.params)?;
            }
        }
        self.check.check(&self.path, &response)?;
        self.freshness.apply(&response, request_time);
        match response.status {
            200 if response.body.len() as u64 == self.info.size => {
                let read = part(&response.body, &mut buf[..len], offset);
                *self.whole.write() = Some(response.body);
                Ok(read)
            }
            200 | 206 | 202 if ignored_range(&response, len) => Err(Error::new(ErrorKind::Http, RANGE_NOT_SUPPORTED)),
            200 | 206 | 202 => Ok(part(&response.body, &mut buf[..len], 0)),
            _ => Err(refused(&self.path, Method::Get, &response)),
        }
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> Result<()> {
        Err(not_written())
    }

    fn size(&self) -> Result<u64> {
        Ok(self.info.size)
    }

    fn last_modified(&self) -> Result<Option<i64>> {
        Ok(self.info.last_modified)
    }

    /// The ETag, and the object it is of: for another query, the same path may name an object of another store, whose
    /// blocks in a cache must not be taken for this one's.
    fn version_tag(&self) -> Result<String> {
        Ok(match self.info.etag.as_str() {
            "" => String::new(),
            etag => format!("{etag} {}", self.object),
        })
    }

    fn cache_valid_until(&self) -> Option<i64> {
        self.freshness.get()
    }

    fn sync(&self) -> Result<()> {
        Err(not_written())
    }

    fn truncate(&self, _len: u64) -> Result<()> {
        Err(not_written())
    }

    fn on_disk(&self) -> bool {
        false
    }
}

impl FileSystem for GrantedFiles {
    fn name(&self) -> &str {
        "GrantedFileSystem"
    }

    fn can_handle(&self, path: &str) -> bool {
        is_remote(path)
    }

    fn open(&self, path: &str, flags: OpenFlags, opener: &dyn FileOpener) -> Result<Box<dyn FileHandle>> {
        if flags.write || flags.append || flags.create || flags.create_new {
            return Err(not_written());
        }
        let urls = self.urls(path)?;
        let params = HttpFileSystem::params(opener);
        let mut info = file_info(path, &urls, &params)?;
        let whole = info.body.take();
        let check = match whole {
            Some(_) => ReadCheck::default(),
            None => ReadCheck::new(&info.etag, opener),
        };
        Ok(Box::new(GrantedFile {
            path: path.to_string(),
            urls: Arc::clone(&self.urls),
            object: object(&urls.get).to_string(),
            freshness: Freshness::new(&info, &params),
            params,
            info,
            check,
            whole: RwLock::new(whole),
        }))
    }

    /// A path names itself: who grants the files has listed them.
    fn glob(&self, pattern: &str, _opener: &dyn FileOpener) -> Result<Vec<String>> {
        self.urls(pattern).map(|_| vec![pattern.to_string()])
    }

    fn file_exists(&self, path: &str, opener: &dyn FileOpener) -> Result<bool> {
        Ok(self.stats(path, opener).is_ok())
    }

    fn directory_exists(&self, _path: &str, _opener: &dyn FileOpener) -> Result<bool> {
        Ok(false)
    }

    fn stats(&self, path: &str, opener: &dyn FileOpener) -> Result<Option<FileStats>> {
        let seen = self.look(path, opener)?;
        Ok(Some(FileStats {
            size: seen.size,
            last_modified: seen.last_modified,
            is_directory: false,
        }))
    }

    fn remove_file(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
        Err(not_written())
    }

    fn create_directory(&self, _path: &str, _opener: &dyn FileOpener) -> Result<()> {
        Err(not_written())
    }
}

/// The object a granted URL reads: the URL without its query, where the signature is.
pub fn object(url: &str) -> &str {
    url.split_once('?').map_or(url, |(object, _)| object)
}

/// Whether another process can be given what `params` ask for: a proxy, certificates or headers of the client, which
/// may hold secrets, stay with it.
pub(crate) fn grantable(params: &HttpParams) -> bool {
    params.proxy.is_none()
        && params.extra_headers.is_empty()
        && params.bearer_token.is_empty()
        && params.ca_cert_file.is_empty()
        && params.verify_ssl
}

impl HttpFileSystem {
    /// The grants of web files: their URLs, where nothing but the URL is needed to read them. `look` asks the server of
    /// one file of each host.
    pub(crate) fn grants(paths: &[String], look: bool, opener: &dyn FileOpener) -> Result<Option<Vec<ReadGrant>>> {
        let mut hosts = std::collections::HashSet::new();
        let mut grants = Vec::with_capacity(paths.len());
        for path in paths {
            crate::url_credentials::check(path, opener)?;
            // what a secret adds to the requests of this path has no end of its own
            if opener.secret(path, &["http"])?.is_some() {
                return Ok(None);
            }
            let authority = path.split("://").nth(1).unwrap_or_default();
            let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
            let mut seen = None;
            if hosts.insert(authority) {
                let params = Self::params_for(path, opener, &["http"])?;
                if authority.contains('@') || !grantable(&params) {
                    return Ok(None);
                }
                if look {
                    let Some(info) = crate::file_info(path, &params)? else {
                        return Ok(None);
                    };
                    seen = Some(info.seen());
                }
            }
            grants.push(ReadGrant {
                path: path.clone(),
                get: path.clone(),
                head: path.clone(),
                seen,
            });
        }
        Ok(Some(grants))
    }
}

impl FileInfo {
    pub(crate) fn seen(&self) -> FileSeen {
        FileSeen {
            size: self.size,
            version: self.etag.clone(),
            last_modified: self.last_modified,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::file_system::NoOpener;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn grant(name: &str, port: u16) -> ReadGrant {
        let url = format!("http://127.0.0.1:{port}/{name}");
        ReadGrant {
            path: "s3://bucket/f".to_string(),
            get: url.clone(),
            head: url,
            seen: None,
        }
    }

    /// As for a file that is read without a grant.
    #[test]
    fn a_throttled_head_is_the_answer() {
        let server = crate::test_server::TestServer::start();
        server.put("f", b"i\n1\n".to_vec());
        let b = &server.behaviour;
        let url = server.url("f");
        let urls = Urls {
            get: url.clone(),
            head: url,
        };
        let params = HttpParams {
            retries: 1,
            retry_wait_ms: 1,
            retry_backoff: 1.0,
            ..HttpParams::default()
        };
        let info = |status: &'static str, left: usize| {
            *b.refuse_heads.lock().unwrap() = Some((status, "", left));
            b.heads.store(0, Ordering::SeqCst);
            b.gets.store(0, Ordering::SeqCst);
            let info = file_info("s3://bucket/f", &urls, &params);
            let size = info.map(|info| info.size).map_err(|e| e.to_string());
            (size, b.heads.load(Ordering::SeqCst), b.gets.load(Ordering::SeqCst))
        };
        // the first try, one retry and five more
        let (size, heads, gets) = info("429 Too Many Requests", usize::MAX);
        let error = size.unwrap_err();
        assert!(
            error.contains("(HTTP 429 ") && error.contains("asked for fewer requests: "),
            "{error}"
        );
        assert_eq!((heads, gets), (7, 0));
        assert_eq!(info("429 Too Many Requests", 3), (Ok(4), 4, 0));
        assert_eq!(info("405 Method Not Allowed", usize::MAX), (Ok(4), 1, 1));
    }

    /// Reads a file whose URL (`/old`) the store refuses, after the right was renewed (`/new`) if `renewed`: what the
    /// read gave, and the GETs of the two URLs.
    fn read(renewed: bool) -> (Result<String>, usize, usize) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let files = Arc::new(GrantedFiles::new([grant("old", port)]));
        let gets = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        std::thread::spawn({
            let (files, gets) = (Arc::clone(&files), Arc::clone(&gets));
            move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut request = String::new();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    while reader.read_line(&mut request).unwrap() > 2 {}
                    let answer = if request.starts_with("HEAD") {
                        "200 OK\r\nContent-Length: 5\r\nAccept-Ranges: bytes\r\n\r\n"
                    } else if request.starts_with("GET /new") {
                        gets[1].fetch_add(1, Ordering::SeqCst);
                        "206 Partial Content\r\nContent-Range: bytes 0-4/5\r\nContent-Length: 5\r\n\r\nhello"
                    } else {
                        gets[0].fetch_add(1, Ordering::SeqCst);
                        if renewed {
                            files.grant([grant("new", port)]);
                        }
                        "403 Forbidden\r\nContent-Length: 0\r\n\r\n"
                    };
                    let answer = answer.replacen("\r\n", "\r\nConnection: close\r\n", 1);
                    stream.write_all(format!("HTTP/1.1 {answer}").as_bytes()).unwrap();
                }
            }
        });
        let file = files.open("s3://bucket/f", OpenFlags::READ, &NoOpener).unwrap();
        let mut data = [0; 5];
        let read = file
            .read_at(&mut data, 0)
            .map(|count| String::from_utf8_lossy(&data[..count]).into_owned());
        (read, gets[0].load(Ordering::SeqCst), gets[1].load(Ordering::SeqCst))
    }

    #[test]
    fn a_refused_read_is_tried_with_a_right_renewed_meanwhile() {
        let (read_, old, new) = read(true);
        assert_eq!((read_.unwrap().as_str(), old, new), ("hello", 1, 1));
        let (read_, old, new) = read(false);
        let error = read_.unwrap_err().to_string();
        assert!(
            error.contains("403") && error.contains("s3://bucket/f") && !error.contains("127.0.0.1"),
            "{error}"
        );
        assert_eq!((old, new), (1, 0));
    }
}
