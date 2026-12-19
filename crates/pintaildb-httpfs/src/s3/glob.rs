// Ported from cpp-baseline-httpfs/src/s3/s3_list.cpp (`S3GlobResult`, `Match`, `AWSListObjectV2::AppendFileList`), at
// the commit ../cpp-baseline pins (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! `S3GlobResult`: the objects a glob names, found by listing. A glob starts with a flat listing of the keys under
//! the part before its first wildcard. If that takes more than one page and its keys sit in few directories, it lists
//! by directory instead (`delimiter=/`), going only into the directories the pattern can match, several at a time:
//! as many as `async_threads + 1` and `s3_list_concurrency` allow, fewer while S3 throttles (with C++'s warning).
//! `s3_allow_recursive_globbing = false` keeps it flat. The objects it finds start in the region S3 redirected it to.
//!
//! It is lazy (`LazyMultiFileList`): each [`GlobFiles::next_files`] lists one more page (`ExpandNextPath`), so a caller
//! that needs only the first files does not list the rest.
//!
//! Not in C++: a caller that wants only some directories (a filter on hive partitions) goes on with a copy of the glob
//! that leaves out the others ([`GlobFiles::pruned`]). Listing by directory, it doesn't go into them. Listing flat, a
//! page that ends in one is followed by a page that starts after it (`start-after`), which is never more pages than
//! without.

use super::{ListFrom, Requester, xml};
use crate::client::is_throttled_status;
use pintaildb_common::file_system::{DirectoryFilter, FileOpener, GlobFiles, MetadataCache, glob_match};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashSet;
use std::sync::Arc;

/// `S3GlobMatchMode`: whether a key must match the whole pattern, or only start as it may (a directory).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MatchMode {
    Prefix,
    Complete,
}

/// `StringUtil::Split(path, "/")`: the segments of a path, without empty ones (the path itself if none).
pub(super) fn split(path: &str) -> Vec<&str> {
    let segments: Vec<&str> = path.split('/').filter(|segment| !segment.is_empty()).collect();
    if segments.is_empty() { vec![path] } else { segments }
}

/// `Match`: whether the key's segments match the pattern's, `*`, `?` and `[...]` within a segment and `**` any number
/// of them; in [`MatchMode::Prefix`], whether a key below it could.
pub(super) fn segments_match(key: &[&str], pattern: &[&str], mode: MatchMode) -> bool {
    if key.is_empty() && mode == MatchMode::Prefix {
        return true;
    }
    let (mut key, mut pattern) = (key, pattern);
    while let (Some((first, key_rest)), Some((pattern_first, pattern_rest))) =
        (key.split_first(), pattern.split_first())
    {
        if *pattern_first == "**" {
            if pattern_rest.is_empty() {
                return true;
            }
            while !key.is_empty() {
                if segments_match(key, pattern_rest, mode) {
                    return true;
                }
                key = &key[1..];
            }
            return mode == MatchMode::Prefix;
        }
        if !glob_match(first.as_bytes(), pattern_first.as_bytes()) {
            return false;
        }
        key = key_rest;
        pattern = pattern_rest;
    }
    if !pattern.is_empty() && mode == MatchMode::Prefix {
        return true;
    }
    key.is_empty() && pattern.is_empty()
}

/// `S3ListMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListMode {
    Flat,
    Hierarchical,
}

/// `GlobType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobType {
    Hierarchical,
    Listing,
    Unknown,
}

/// A listing that failed, and whether S3 was throttling it.
#[derive(Debug, Clone)]
struct ListError {
    error: Error,
    throttled: bool,
}

/// `PrefixResult`: a page of a directory, with how often S3 throttled it, or why there is none.
type PrefixResult = std::result::Result<(xml::Listing, u32), ListError>;

/// `Prefix`: a directory still to list, from its next page.
#[derive(Debug, Default, Clone)]
struct Prefix {
    continuation_token: String,
    result: Option<PrefixResult>,
    /// a throttled directory is listed once more, alone, before its failure is reported
    reissued: bool,
}

/// `Entry`: an object the listing found, or a directory to list.
#[derive(Debug, Clone)]
struct Entry {
    /// the key, decoded
    key: String,
    object: Option<xml::ListedObject>,
    prefix: Option<Prefix>,
}

/// `S3GlobResult`.
#[derive(Clone)]
pub(super) struct Glob {
    requester: Arc<Requester>,
    /// where the objects found are remembered (`enable_http_metadata_cache`)
    metadata_cache: Option<Arc<MetadataCache>>,
    /// the pattern as it is shown (`glob_pattern`, without URL parameters)
    pattern: String,
    /// the URL up to the first wildcard, which flat listings are of
    shared_path: String,
    /// `prefix + bucket + "/"`: what a directory's listing is of, and what a found key is put after
    bucket_path: String,
    query_string: String,
    /// the key pattern (decoded), whose segments ([`split`]) the keys are matched with
    key_pattern: String,
    main_continuation_token: String,
    entries: Vec<Entry>,
    prefetched_count: usize,
    /// `GetConcurrency`: `async_threads + 1`, at most `s3_list_concurrency`
    concurrency: usize,
    /// the directories listed at once: down by half when S3 throttles, up by one when it does not
    list_window: usize,
    glob_type: GlobType,
    recursive: bool,
    /// `finished`: the last page was listed
    finished: bool,
    /// the directories wanted, where not all are
    wanted: Option<DirectoryFilter>,
    /// directories that are not wanted were not listed
    left_out: bool,
    /// the last key of the last flat page
    last_key: Option<String>,
    /// the server takes `start-after`, as far as is known
    starts_after: bool,
}

/// `S3GlobResult::Request`, of any thread.
fn request(requester: &Requester, url: &str, prefix: Option<&str>, from: ListFrom<'_>, mode: ListMode) -> PrefixResult {
    requester
        .list_page(url, prefix, from, mode == ListMode::Hierarchical)
        .map_err(|(error, status)| ListError {
            error,
            throttled: status.is_some_and(is_throttled_status),
        })
}

/// `ListPrefix`: the next page of the directory `key`.
fn list_prefix(requester: &Requester, bucket_path: &str, key: &str, token: &str) -> PrefixResult {
    request(
        requester,
        bucket_path,
        Some(key),
        ListFrom::Token(token),
        ListMode::Hierarchical,
    )
}

/// `TaskScheduler::NumberOfAsyncThreads`: the setting, or `GetSystemMaxAsyncThreads` (four a core, at most 256).
fn async_threads(opener: &dyn FileOpener) -> usize {
    opener
        .setting("async_threads")
        .and_then(|value| value.as_i128())
        .and_then(|threads| usize::try_from(threads).ok())
        .filter(|threads| *threads > 0)
        .unwrap_or_else(|| (4 * std::thread::available_parallelism().map_or(1, |n| n.get())).min(256))
}

impl Glob {
    /// The glob of the key pattern `key_pattern` (decoded) of `pattern`, whose listings start at `shared_path`.
    pub(super) fn new(
        requester: Requester,
        opener: &dyn FileOpener,
        parsed: &super::url::ParsedUrl,
        pattern: &str,
        shared_path: &str,
        key_pattern: &str,
    ) -> Self {
        let max_list_concurrency = opener
            .setting("s3_list_concurrency")
            .and_then(|value| value.as_i128())
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(256)
            .max(1);
        let recursive = !opener
            .setting("s3_allow_recursive_globbing")
            .is_some_and(|value| matches!(value.data(), pintaildb_common::value::ValueData::Bool(false)));
        Self {
            requester: Arc::new(requester),
            metadata_cache: opener.metadata_cache(),
            pattern: pattern.to_string(),
            shared_path: shared_path.to_string(),
            bucket_path: format!("{}{}/", parsed.prefix, parsed.bucket),
            query_string: parsed.query_string.clone(),
            key_pattern: key_pattern.to_string(),
            main_continuation_token: String::new(),
            entries: Vec::new(),
            prefetched_count: 0,
            concurrency: (async_threads(opener) + 1).min(max_list_concurrency),
            list_window: 0,
            glob_type: GlobType::Unknown,
            recursive,
            finished: false,
            wanted: None,
            left_out: false,
            last_key: None,
            starts_after: true,
        }
    }

    /// `ExpandNextPath` until there is no more: the URLs of the objects that match, in key order.
    pub(super) fn expand(mut self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        while let Some(files) = self.next_files()? {
            found.extend(files);
        }
        Ok(found)
    }

    /// `S3GlobResult::Request`: a page of the keys under the shared path.
    fn request(&self, from: ListFrom<'_>, mode: ListMode) -> Result<xml::Listing> {
        match request(&self.requester, &self.shared_path, None, from, mode) {
            Ok((listing, _)) => Ok(listing),
            Err(error) => Err(error.error),
        }
    }

    /// Whether files below the directory `key` (which ends in `/`) are wanted.
    fn wants(&self, key: &str) -> bool {
        self.wanted
            .as_ref()
            .is_none_or(|wanted| wanted(&format!("{}{key}", self.bucket_path)))
    }

    /// The key that the next flat page can start after, where the last one ended in a directory that is not wanted:
    /// one after every key of that directory, and before every key after it but the one it is itself.
    fn skip_to(&self) -> Option<String> {
        if self.wanted.is_none() || !self.starts_after {
            return None;
        }
        let last = self.last_key.as_ref()?;
        let (end, _) = last.match_indices('/').find(|(at, _)| !self.wants(&last[..=*at]))?;
        // '0' comes right after '/'
        Some(format!("{}0", &last[..end]))
    }

    /// `AWSListObjectV2::AppendFileList`: the objects of a page, decoded, without the "directories" (keys ending in `/`).
    fn files(listing: &xml::Listing) -> Result<Vec<Entry>> {
        let mut result = Vec::new();
        for object in &listing.objects {
            let key = super::url::decode(&object.key).map_err(|error| {
                Error::new(
                    ErrorKind::Io,
                    format!("Malformed S3 list response for key \"{}\": {error}", object.key),
                )
            })?;
            if key.ends_with('/') {
                continue;
            }
            result.push(Entry {
                key,
                object: Some(object.clone()),
                prefix: None,
            });
        }
        Ok(result)
    }

    /// `AppendPage`: a page's objects, and its directories the pattern may match, merged by key before any is listed.
    fn append_page(&mut self, listing: &xml::Listing) -> Result<()> {
        let start = self.entries.len();
        self.entries.extend(Self::files(listing)?);
        for prefix in &listing.common_prefixes {
            let path = super::url::decode(prefix)?;
            if segments_match(&split(&path), &split(&self.key_pattern), MatchMode::Prefix) {
                if !self.wants(&path) {
                    self.left_out = true;
                    continue;
                }
                self.entries.push(Entry {
                    key: path,
                    object: None,
                    prefix: Some(Prefix::default()),
                });
            }
        }
        // the last is taken first: the page sorted backwards
        self.entries[start..].sort_by(|left, right| right.key.cmp(&left.key));
        Ok(())
    }

    /// `AdaptListWindow`: half the window when S3 throttled any of `results`, one more when not, with C++'s warning
    /// when it shrinks.
    fn adapt_list_window(&mut self, results: &[PrefixResult]) -> Result<()> {
        let throttled = results.iter().any(|result| match result {
            Ok((_, throttled_retries)) => *throttled_retries > 0,
            Err(error) => error.throttled,
        });
        let previous = self.list_window;
        self.list_window = if throttled {
            (self.list_window / 2).max(1)
        } else {
            (self.list_window + 1).min(self.concurrency)
        };
        if self.list_window < previous {
            self.requester.http.logger.warn(&format!(
                "S3 throttled listing requests for glob \"{}\" - reducing concurrent list requests from {previous} to {}",
                self.pattern, self.list_window
            ))?;
        }
        Ok(())
    }

    /// `PrefetchPrefixes`: the next pages of the last directories, as many at once as the window has room for.
    fn prefetch_prefixes(&mut self, limit: usize) -> Result<()> {
        if self.list_window == 0 {
            self.list_window = self.concurrency;
        }
        let window = self.list_window.min(limit);
        let available = if window > self.prefetched_count {
            window - self.prefetched_count
        } else {
            1
        };
        let pending: Vec<usize> = (0..self.entries.len())
            .rev()
            .filter(|&i| {
                self.entries[i]
                    .prefix
                    .as_ref()
                    .is_some_and(|prefix| prefix.result.is_none())
            })
            .take(available)
            .collect();
        debug_assert!(!pending.is_empty());
        let jobs: Vec<(&str, &str)> = pending
            .iter()
            .map(|&i| {
                let entry = &self.entries[i];
                let token = entry
                    .prefix
                    .as_ref()
                    .map_or("", |prefix| prefix.continuation_token.as_str());
                (entry.key.as_str(), token)
            })
            .collect();
        let (requester, bucket_path) = (&self.requester, self.bucket_path.as_str());
        let results: Vec<PrefixResult> = if jobs.len() == 1 {
            vec![list_prefix(requester, bucket_path, jobs[0].0, jobs[0].1)]
        } else {
            std::thread::scope(|scope| {
                let tasks: Vec<_> = jobs
                    .iter()
                    .map(|&(key, token)| scope.spawn(move || list_prefix(requester, bucket_path, key, token)))
                    .collect();
                tasks
                    .into_iter()
                    .map(|task| task.join().expect("a listing does not panic"))
                    .collect()
            })
        };
        self.adapt_list_window(&results)?;
        self.prefetched_count += pending.len();
        for (i, result) in pending.into_iter().zip(results) {
            if let Some(prefix) = self.entries[i].prefix.as_mut() {
                prefix.result = Some(result);
            }
        }
        Ok(())
    }

    /// `ScanPrefix`: the next page of the last directory; it stays while it has more.
    fn scan_prefix(&mut self) -> Result<()> {
        if self.last_prefix().result.is_none() {
            self.prefetch_prefixes(self.concurrency)?;
        }
        let throttled = matches!(&self.last_prefix().result, Some(Err(error)) if error.throttled);
        if throttled && !self.last_prefix().reissued {
            // it ran out of retries beside the rest of its wave: one more try, alone, before the glob fails
            let prefix = self.last_prefix();
            prefix.reissued = true;
            prefix.result = None;
            self.prefetched_count -= 1;
            self.prefetch_prefixes(1)?;
        }
        let mut entry = self.entries.pop().expect("a directory");
        self.prefetched_count -= 1;
        let mut prefix = entry.prefix.take().expect("a directory");
        let (listing, _) = match prefix.result.take().expect("listed") {
            Ok(page) => page,
            Err(error) => return Err(error.error),
        };
        if !listing.continuation_token.is_empty() {
            prefix.continuation_token.clone_from(&listing.continuation_token);
            entry.prefix = Some(prefix);
            self.entries.push(entry);
        }
        self.append_page(&listing)
    }

    fn last_prefix(&mut self) -> &mut Prefix {
        self.entries
            .last_mut()
            .and_then(|entry| entry.prefix.as_mut())
            .expect("a directory last")
    }

    /// `ScanTopLevel`: the next page under the shared path, flat unless the glob lists by directory.
    fn scan_top_level(&mut self) -> Result<()> {
        let mode = if self.glob_type == GlobType::Hierarchical {
            ListMode::Hierarchical
        } else {
            ListMode::Flat
        };
        let mut skipped = None;
        if mode == ListMode::Flat
            && !self.main_continuation_token.is_empty()
            && let Some(after) = self.skip_to()
        {
            let listing = self.request(ListFrom::After(&after), mode)?;
            let first = Self::files(&listing)?.into_iter().next();
            if first.is_some_and(|first| first.key <= after) {
                // a server that doesn't know `start-after` began again: it goes on page by page
                self.starts_after = false;
            } else {
                self.left_out = true;
                skipped = Some(listing);
            }
        }
        let mut listing = match skipped {
            Some(listing) => listing,
            None => self.request(ListFrom::Token(&self.main_continuation_token), mode)?,
        };
        if self.glob_type == GlobType::Unknown && self.recursive && !listing.continuation_token.is_empty() {
            self.select_glob_type(&mut listing)?;
        }
        self.main_continuation_token.clone_from(&listing.continuation_token);
        if self.glob_type != GlobType::Hierarchical {
            self.last_key = listing
                .objects
                .last()
                .map(|object| super::url::decode(&object.key))
                .transpose()?;
        }
        self.append_page(&listing)
    }

    /// `SelectGlobType`: a first page of more than one whose keys are dense in their directories is listed again, by
    /// directory.
    fn select_glob_type(&mut self, listing: &mut xml::Listing) -> Result<()> {
        let keys = Self::files(listing)?;
        if !self.contains_dense_directories(&keys) {
            self.glob_type = GlobType::Listing;
            return Ok(());
        }
        *listing = self.request(ListFrom::Token(&self.main_continuation_token), ListMode::Hierarchical)?;
        self.glob_type = GlobType::Hierarchical;
        Ok(())
    }

    /// `ContainsDenseDirectories`: more than a hundred keys a directory, or enough for the listings at once to pay.
    fn contains_dense_directories(&self, keys: &[Entry]) -> bool {
        let directories: HashSet<&str> = keys
            .iter()
            .map(|entry| entry.key.rfind('/').map_or("", |slash| &entry.key[..=slash]))
            .collect();
        if directories.len() * 100 < keys.len() {
            return true;
        }
        !keys.is_empty() && directories.len() * 1000 <= keys.len() * self.concurrency
    }

    /// `AppendMatchingFiles`: a found object, if the whole pattern matches it, as a URL with the pattern's query.
    fn append_matching(&self, entry: Entry, found: &mut Vec<String>) {
        if !segments_match(&split(&entry.key), &split(&self.key_pattern), MatchMode::Complete) {
            return;
        }
        let mut url = format!("{}{}", self.bucket_path, entry.key);
        if !self.query_string.is_empty() {
            url += "?";
            url += &self.query_string;
        }
        if let (Some(cache), Some(object)) = (&self.metadata_cache, &entry.object) {
            super::remember_listed(cache, &url, object, self.requester.redirected_region());
        }
        found.push(url);
    }
}

impl GlobFiles for Glob {
    /// `ExpandNextPath`: the next page under the shared path or of the last directory, and the objects it puts first
    /// that match (none when the page holds only directories, or objects after a directory still to list).
    fn next_files(&mut self) -> Result<Option<Vec<String>>> {
        if self.finished {
            return Ok(None);
        }
        if self.entries.is_empty() {
            self.scan_top_level()?;
        } else if self.entries.last().is_some_and(|entry| entry.prefix.is_some()) {
            self.scan_prefix()?;
        }
        let mut found = Vec::new();
        while self.entries.last().is_some_and(|entry| entry.prefix.is_none()) {
            let entry = self.entries.pop().expect("an entry");
            self.append_matching(entry, &mut found);
        }
        if self.main_continuation_token.is_empty() && self.entries.is_empty() {
            self.finished = true;
        }
        Ok(Some(found))
    }

    fn pruned(&self, wanted: &DirectoryFilter) -> Option<Box<dyn GlobFiles>> {
        let mut glob = self.clone();
        glob.wanted = Some(wanted.clone());
        let (kept, left_out): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut glob.entries)
            .into_iter()
            .partition(|entry| entry.prefix.is_none() || glob.wants(&entry.key));
        glob.entries = kept;
        if !left_out.is_empty() {
            glob.left_out = true;
            glob.prefetched_count -= left_out
                .iter()
                .filter(|entry| entry.prefix.as_ref().is_some_and(|prefix| prefix.result.is_some()))
                .count();
            // nothing is left to list, where an empty glob that is not finished starts over
            glob.finished |= glob.entries.is_empty() && glob.main_continuation_token.is_empty();
        }
        Some(Box::new(glob))
    }

    fn left_out(&self) -> bool {
        self.left_out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(key: &str, pattern: &str, mode: MatchMode) -> bool {
        segments_match(&split(key), &split(pattern), mode)
    }

    #[test]
    fn keys_match_as_cpp_matches_them() {
        use MatchMode::{Complete, Prefix};
        assert!(m("a/b.csv", "a/*.csv", Complete));
        assert!(!m("a/b/c.csv", "a/*.csv", Complete));
        assert!(m("a/b/c.csv", "a/**/*.csv", Complete));
        assert!(m("a/c.csv", "a/**/*.csv", Complete));
        assert!(m("a/b/c/d", "a/**", Complete));
        // `**` matches no segment only before another
        assert!(!m("a", "a/**", Complete));
        // C++ splits without empty segments
        assert!(m("a//b.csv", "a/*.csv", Complete));
        // a directory may hold what the pattern matches
        assert!(m("a", "a/*/c.csv", Prefix));
        assert!(m("a/b", "a/*/c.csv", Prefix));
        assert!(!m("x/b", "a/*/c.csv", Prefix));
        assert!(m("a/b/c/d", "a/**/z.csv", Prefix));
        assert!(m("y=2024/m=1", "y=*/m=1/*.parquet", Prefix));
        assert!(!m("y=2024/m=2", "y=*/m=1/*.parquet", Prefix));
    }
}
