// Ported from cpp-baseline-httpfs/src/include/http/http_state.hpp (`HTTPState`, `HTTPFileState`, `CachedFileHandle`)
// @ rust-port-baseline

//! Whole files a remote file system downloaded during one query (`force_download`, small files), by path, so that
//! every handle the query opens on a file shares one download.

use crate::file_system::CachedMetadata;
use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// `CachedFileHandle`: a whole file, and what the response that brought it said of it.
#[derive(Debug, Clone)]
pub struct Download {
    pub body: Bytes,
    pub metadata: CachedMetadata,
}

/// The state of one path: empty until its download is done, which handles of the path wait for.
type DownloadSlot = Arc<Mutex<Option<Arc<Download>>>>;

/// `HTTPState`'s per-path file states: one query's downloads, gone when it ends.
#[derive(Debug, Default)]
pub struct DownloadCache {
    files: Mutex<HashMap<String, DownloadSlot>>,
}

impl DownloadCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// `HTTPFileSystem::FullDownload`: the download of `path` another handle made, or the one `download` makes. A
    /// handle that asks while another downloads the file waits for it (`StartCachedFileDownload`); a download that
    /// fails leaves nothing, and the next handle tries again.
    pub fn get_or_download<E>(
        &self,
        path: &str,
        download: impl FnOnce() -> Result<Download, E>,
    ) -> Result<Arc<Download>, E> {
        let file = self.files.lock().entry(path.to_string()).or_default().clone();
        let mut file = file.lock();
        if let Some(done) = &*file {
            return Ok(done.clone());
        }
        let done = Arc::new(download()?);
        *file = Some(done.clone());
        Ok(done)
    }

    /// The download of `path`, if a handle made one.
    pub fn find(&self, path: &str) -> Option<Arc<Download>> {
        let file = self.files.lock().get(path)?.clone();
        let file = file.lock();
        file.clone()
    }

    /// `EraseFileState`.
    pub fn erase(&self, path: &str) {
        self.files.lock().remove(path);
    }

    pub fn clear(&self) {
        self.files.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn download(body: &'static [u8]) -> Download {
        Download {
            body: Bytes::from_static(body),
            metadata: CachedMetadata {
                size: body.len() as u64,
                last_modified: None,
                etag: String::new(),
                valid_until: None,
                object_version: None,
                region: None,
            },
        }
    }

    #[test]
    fn a_file_is_downloaded_once_and_a_failed_download_is_tried_again() {
        let cache = DownloadCache::new();
        let failed: Result<_, &str> = cache.get_or_download("a", || Err("down"));
        assert_eq!(failed.unwrap_err(), "down");
        assert!(cache.find("a").is_none());
        let mut calls = 0;
        for _ in 0..3 {
            let got = cache
                .get_or_download::<()>("a", || {
                    calls += 1;
                    Ok(download(b"abc"))
                })
                .unwrap();
            assert_eq!(&got.body[..], b"abc");
        }
        assert_eq!(calls, 1);
        assert_eq!(&cache.find("a").unwrap().body[..], b"abc");
        cache.erase("a");
        assert!(cache.find("a").is_none());
    }

    #[test]
    fn handles_that_ask_at_once_share_one_download() {
        let cache = Arc::new(DownloadCache::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let cache = cache.clone();
                let calls = calls.clone();
                std::thread::spawn(move || {
                    cache
                        .get_or_download::<()>("f", || {
                            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            Ok(download(b"xyz"))
                        })
                        .unwrap()
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(&thread.join().unwrap().body[..], b"xyz");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
