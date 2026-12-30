//! Which version of a file a query reads. A query opens a file more than once: to plan, on each thread, on each worker.
//! What it knows of the file from one of them (where its columns are, how many row groups it has) is wrong for a file
//! that was put in its place since, so the query ends with an error that says so ([`changed`]).

use parking_lot::Mutex;
use pintaildb_common::file_system::{FileHandle, FileSystem, OpenFlags, is_remote};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::BTreeMap;

/// The version of a file as an open of it found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenVersion {
    pub size: u64,
    /// the ETag of a remote file, or what else its store tells versions apart by; "" if it has none, as a local file has:
    /// not every file system gives a file the same inode each time, so that would tell of changes that never were
    pub tag: String,
    /// microseconds since 1970
    pub last_modified: Option<i64>,
}

impl SeenVersion {
    /// Of the file `handle` has open, which had `size` bytes then.
    pub(crate) fn of(handle: &dyn FileHandle, size: u64) -> Self {
        Self {
            size,
            tag: handle.version_tag().unwrap_or_default(),
            last_modified: handle.last_modified().ok().flatten(),
        }
    }

    /// Of the local file at `path` now; none of a remote one, whose server is not asked.
    pub(crate) fn at(path: &str) -> Option<Self> {
        if is_remote(path) {
            return None;
        }
        // (not a `FileReader`, which would be noted in `SeenFiles`)
        let files = super::file_system::file_system();
        let handle = files.open(path, OpenFlags::READ, &*super::file_system::opener()).ok()?;
        let size = handle.size().ok()?;
        Some(Self::of(&*handle, size))
    }

    /// Whether nothing tells `self` and `other` apart, their times included.
    fn looks_like(&self, other: &Self) -> bool {
        let known = |time: Option<i64>| time.filter(|time| *time != 0);
        let times = known(self.last_modified).zip(known(other.last_modified));
        let untagged = self.tag.is_empty() && other.tag.is_empty();
        self.may_be(other) && (!untagged || times.is_none_or(|(one, other)| one == other))
    }

    /// Whether `self` and `other` may have the same content: false only where they surely do not. Times say nothing here:
    /// a file may only have been touched, or be a copy that each machine has of its own.
    fn may_be(&self, other: &Self) -> bool {
        // GCS tells an object by its generation, or where a listing did not say that, by its ETag
        let generation = |tag: &str| tag.starts_with("gcs-generation:");
        match (self.tag.as_str(), other.tag.as_str()) {
            (one, other) if !one.is_empty() && !other.is_empty() && generation(one) == generation(other) => {
                unquoted(one) == unquoted(other)
            }
            _ => self.size == other.size,
        }
    }
}

/// An ETag without its quotes, which not every answer of a server has.
fn unquoted(tag: &str) -> &str {
    tag.strip_prefix('"')
        .and_then(|tag| tag.strip_suffix('"'))
        .unwrap_or(tag)
}

/// The error of a query whose file at `path` is not the one it read before.
pub fn changed(path: &str) -> Error {
    Error::new(
        ErrorKind::Io,
        format!("The file \"{path}\" was changed or replaced while the query was reading it. Run the query again."),
    )
}

/// Whether the client turned the checks of remote files' versions off (`unsafe_disable_etag_checks`).
fn unchecked(path: &str) -> bool {
    is_remote(path)
        && super::file_system::opener()
            .setting("unsafe_disable_etag_checks")
            .and_then(|value| value.try_to_string().ok())
            .is_some_and(|value| value == "true")
}

/// Fails if the file at `path`, seen as `before` and `now`, does not look the same; one of which nothing was seen passes.
/// It may only have been touched: whoever asks looks into the file before the query fails for it.
pub(crate) fn check(path: &str, before: Option<&SeenVersion>, now: Option<&SeenVersion>) -> Result<()> {
    match before.zip(now) {
        Some((before, now)) if !before.looks_like(now) && !unchecked(path) => Err(changed(path)),
        _ => Ok(()),
    }
}

/// Fails if the file at `path`, seen as `before` and `now`, maybe on two machines, surely has another content.
pub fn check_content(path: &str, before: Option<&SeenVersion>, now: &SeenVersion) -> Result<()> {
    match before {
        Some(before) if !before.may_be(now) && !unchecked(path) => Err(changed(path)),
        _ => Ok(()),
    }
}

/// The files the fragments of a run opened, by path, with the version the first open of each found.
#[derive(Debug, Default)]
pub struct SeenFiles(Mutex<BTreeMap<String, SeenVersion>>);

impl SeenFiles {
    /// Notes that the file at `path` was found to be `version`; fails if it was another before.
    pub fn note(&self, path: &str, version: SeenVersion) -> Result<()> {
        let mut files = self.0.lock();
        if let Some(before) = files.get(path) {
            return check_content(path, Some(before), &version);
        }
        files.insert(path.to_string(), version);
        Ok(())
    }

    /// The files noted so far.
    pub fn files(&self) -> Vec<(String, SeenVersion)> {
        let files = self.0.lock();
        files
            .iter()
            .map(|(path, version)| (path.clone(), version.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(size: u64, tag: &str, last_modified: Option<i64>) -> SeenVersion {
        SeenVersion {
            size,
            tag: tag.to_string(),
            last_modified,
        }
    }

    #[test]
    fn versions_differ_where_what_both_know_does() {
        let same = |one: &SeenVersion, other: &SeenVersion| one.looks_like(other) && other.looks_like(one);
        // a tag decides, with its quotes or without
        assert!(same(&seen(1, "\"a\"", Some(1)), &seen(1, "a", Some(2))));
        assert!(!same(&seen(1, "\"a\"", Some(1)), &seen(1, "\"b\"", Some(1))));
        // without one, the size and the time
        assert!(same(&seen(1, "", Some(1)), &seen(1, "", Some(1))));
        assert!(!same(&seen(1, "", Some(1)), &seen(1, "", Some(2))));
        assert!(!same(&seen(1, "", Some(1)), &seen(2, "", Some(1))));
        // a time that is not known says nothing
        assert!(same(&seen(1, "", None), &seen(1, "", Some(2))));
        assert!(same(&seen(1, "", Some(0)), &seen(1, "", Some(2))));
        // nor does a tag against none, or against one of another kind
        assert!(same(&seen(1, "a", Some(1)), &seen(1, "", Some(2))));
        assert!(!same(&seen(1, "a", Some(1)), &seen(2, "", Some(1))));
        assert!(same(&seen(1, "gcs-generation:7", None), &seen(1, "\"a\"", None)));
        assert!(!same(
            &seen(1, "gcs-generation:7", None),
            &seen(1, "gcs-generation:8", None)
        ));
    }

    #[test]
    fn a_time_alone_is_no_other_content() {
        assert!(seen(1, "", Some(1)).may_be(&seen(1, "", Some(2))));
        assert!(!seen(1, "", Some(1)).may_be(&seen(2, "", Some(1))));
        assert!(!seen(1, "a", Some(1)).may_be(&seen(1, "b", Some(1))));
    }

    #[test]
    fn a_file_noted_twice_has_to_be_the_same() {
        let files = SeenFiles::default();
        files.note("a", seen(1, "x", None)).unwrap();
        files.note("a", seen(1, "x", None)).unwrap();
        files.note("b", seen(1, "y", None)).unwrap();
        let error = files.note("a", seen(1, "y", None)).unwrap_err();
        assert!(
            error.message.starts_with("The file \"a\" was changed or replaced"),
            "{error}"
        );
        assert_eq!(files.files().len(), 2);
    }
}
