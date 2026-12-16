// Ported from cpp-baseline-httpfs/src/include/http/http_metadata_cache.hpp (`HTTPMetadataCache`) @ rust-port-baseline

//! What remote file systems learned of a file (its size, ETag, last-modified time and object version) kept by its
//! path, so that opening it again needs no HEAD request.

use parking_lot::Mutex;
use std::collections::HashMap;

/// `HTTPObjectVersion`: which version of an object a store said it served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectVersion {
    /// `S3_VERSION_ID`: `x-amz-version-id`, read with `versionId`
    S3VersionId(String),
    /// `GCS_GENERATION`: `x-goog-generation`, a positive decimal
    GcsGeneration(String),
}

/// `HTTPMetadataCacheEntry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedMetadata {
    pub size: u64,
    /// microseconds since 1970
    pub last_modified: Option<i64>,
    pub etag: String,
    /// `cache_valid_until`: until when the server said the answer is fresh, in microseconds since 1970 (exclusive);
    /// `None` where it said nothing of it
    pub valid_until: Option<i64>,
    /// `object_version`: the version the store said it served, where the file system keeps one
    pub object_version: Option<ObjectVersion>,
    /// `properties["s3_region"]`: the region S3 redirected requests of the file to, which opening it again starts in
    pub region: Option<String>,
}

impl CachedMetadata {
    /// `HTTPFileHandle::CanReuseCachedData`: whether the server's answer is still fresh at `now`.
    pub fn is_fresh(&self, now: i64) -> bool {
        self.valid_until.is_none_or(|until| now < until)
    }
}

/// `HTTPMetadataCacheMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataCacheMode {
    /// the database's, across queries, while `enable_http_metadata_cache` is set: it keeps an entry whatever the
    /// server said of its freshness (`OverridesResponseCachePolicy`)
    Global,
    /// one query's, gone when it ends
    QueryLocal,
}

/// `HTTPMetadataCache`.
#[derive(Debug)]
pub struct MetadataCache {
    mode: MetadataCacheMode,
    map: Mutex<HashMap<String, CachedMetadata>>,
}

impl MetadataCache {
    pub fn new(mode: MetadataCacheMode) -> Self {
        Self {
            mode,
            map: Mutex::default(),
        }
    }

    pub fn mode(&self) -> MetadataCacheMode {
        self.mode
    }

    /// `OverridesResponseCachePolicy`.
    pub fn overrides_response_cache_policy(&self) -> bool {
        self.mode == MetadataCacheMode::Global
    }

    pub fn insert(&self, path: &str, entry: CachedMetadata) {
        self.map.lock().insert(path.to_string(), entry);
    }

    pub fn erase(&self, path: &str) {
        self.map.lock().remove(path);
    }

    /// `Find`: the entry of `path`; one of a query's cache that is no longer fresh at `now` goes.
    pub fn find(&self, path: &str, now: i64) -> Option<CachedMetadata> {
        let mut map = self.map.lock();
        let entry = map.get(path)?;
        if !self.overrides_response_cache_policy() && !entry.is_fresh(now) {
            map.remove(path);
            return None;
        }
        Some(entry.clone())
    }

    pub fn clear(&self) {
        self.map.lock().clear();
    }

    pub fn len(&self) -> usize {
        self.map.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The time now, in microseconds since 1970 (`Timestamp::GetCurrentTimestamp`).
pub fn now_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_micros()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(valid_until: Option<i64>) -> CachedMetadata {
        CachedMetadata {
            size: 10,
            last_modified: Some(5),
            etag: "\"e\"".to_string(),
            valid_until,
            object_version: None,
            region: None,
        }
    }

    #[test]
    fn a_query_s_cache_drops_stale_entries_and_the_global_one_keeps_them() {
        let local = MetadataCache::new(MetadataCacheMode::QueryLocal);
        local.insert("a", entry(None));
        local.insert("b", entry(Some(100)));
        assert_eq!(local.find("a", 1_000), Some(entry(None)));
        assert_eq!(local.find("b", 99), Some(entry(Some(100))));
        assert_eq!(local.find("b", 100), None);
        assert_eq!(local.len(), 1);
        let global = MetadataCache::new(MetadataCacheMode::Global);
        global.insert("b", entry(Some(100)));
        assert_eq!(global.find("b", 1_000), Some(entry(Some(100))));
        global.erase("b");
        assert!(global.is_empty());
        assert_eq!(global.find("c", 0), None);
    }
}
