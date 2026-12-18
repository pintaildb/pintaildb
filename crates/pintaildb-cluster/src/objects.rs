//! Whether workers see the objects of a store, or the files of a web server, as the coordinator does. Each process
//! reads them with credentials and settings of its own, so the same path may be refused to one of them, or name an
//! object of another store. Before a query goes to the workers, each opens a file of every place that it reads
//! ([`samples`]), and what it finds must be the version the coordinator's statement sees ([`same`]).

use crate::wire::Seen;
use pintaildb_common::file_system::{FileSystem, OpenFlags, has_glob, is_remote};
use pintaildb_core::execution::file_system::{file_system, opener};
use std::collections::BTreeMap;

/// The types of the secrets that files are read with.
const SECRET_TYPES: [&str; 7] = ["s3", "r2", "gcs", "aws", "azure", "http", "huggingface"];

/// The place of a remote path: its scheme, and its bucket, container or host.
fn place(path: &str) -> &str {
    let authority = path.find("://").map_or(0, |at| at + 3);
    path[authority..].find('/').map_or(path, |at| &path[..authority + at])
}

/// A file of each place that the remote ones of `paths` are in, by place: the first. None where a path is still a
/// pattern.
pub(crate) fn samples<'a>(paths: impl Iterator<Item = &'a String>) -> Option<BTreeMap<&'a str, &'a str>> {
    let mut samples = BTreeMap::new();
    for path in paths.filter(|path| is_remote(path)) {
        // a `?` starts the query of a URL
        let web = path.get(..4).is_some_and(|scheme| scheme.eq_ignore_ascii_case("http"));
        if if web { path.contains('*') } else { has_glob(path) } {
            return None;
        }
        samples.entry(place(path)).or_insert(path.as_str());
    }
    Some(samples)
}

/// Whether this thread's statement reads all of each place with one secret, or none: what a worker finds of one file
/// says nothing of another that has credentials of its own.
pub(crate) fn one_secret_each<'a>(paths: impl Iterator<Item = &'a String>) -> bool {
    let opener = opener();
    let mut secrets: BTreeMap<&str, Option<String>> = BTreeMap::new();
    let mut last = "";
    for path in paths.filter(|path| is_remote(path)) {
        // the files of a directory come one after the other
        let directory = path.rfind('/').map_or(path.as_str(), |at| &path[..at]);
        if directory == last {
            continue;
        }
        last = directory;
        let Ok(secret) = opener.secret(path, &SECRET_TYPES) else {
            return false;
        };
        let secret = secret.map(|secret| secret.name);
        if *secrets.entry(place(path)).or_insert_with(|| secret.clone()) != secret {
            return false;
        }
    }
    true
}

/// What this thread's statement finds of the remote file `path`.
pub(crate) fn look(path: &str) -> Seen {
    let found = || {
        let file = file_system().open(path, OpenFlags::READ, &*opener())?;
        Ok::<_, pintaildb_common::Error>(Seen {
            size: file.size()?,
            version: file.version_tag()?,
            last_modified: file.last_modified()?,
            error: String::new(),
        })
    };
    found().unwrap_or_else(|error| Seen {
        error: match error.message.lines().next() {
            Some(line) if !line.is_empty() => line.to_string(),
            _ => "it cannot be opened".to_string(),
        },
        ..Seen::default()
    })
}

/// Whether `one` and `other` are surely the same version of a file. Without a version tag or a time there is no
/// telling.
pub(crate) fn same(one: &Seen, other: &Seen) -> bool {
    let version = if one.version.is_empty() && other.version.is_empty() {
        one.last_modified.is_some_and(|time| time != 0) && one.last_modified == other.last_modified
    } else {
        one.version == other.version
    };
    one.error.is_empty() && other.error.is_empty() && one.size == other.size && version
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_a_bucket_or_a_host() {
        assert_eq!(place("s3://bucket/dir/a.parquet"), "s3://bucket");
        assert_eq!(place("https://host:8080/a?b=/c"), "https://host:8080");
        assert_eq!(place("s3://bucket"), "s3://bucket");
        let paths = [
            "s3://a/1.csv",
            "/local.csv",
            "s3://a/2.csv",
            "s3://b/3.csv",
            "https://h/x?y=1",
        ]
        .map(str::to_string);
        let found = samples(paths.iter()).unwrap();
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            [
                ("https://h", "https://h/x?y=1"),
                ("s3://a", "s3://a/1.csv"),
                ("s3://b", "s3://b/3.csv")
            ]
        );
        assert!(samples(["s3://a/*.csv".to_string()].iter()).is_none());
    }

    #[test]
    fn only_what_is_surely_the_same_is() {
        let seen = |size, version: &str, last_modified| Seen {
            size,
            version: version.to_string(),
            last_modified,
            error: String::new(),
        };
        assert!(same(&seen(1, "a", None), &seen(1, "a", Some(5))));
        assert!(!same(&seen(1, "a", None), &seen(1, "b", None)));
        assert!(!same(&seen(1, "a", None), &seen(2, "a", None)));
        assert!(!same(&seen(1, "a", Some(5)), &seen(1, "", Some(5))));
        assert!(same(&seen(1, "", Some(5)), &seen(1, "", Some(5))));
        assert!(!same(&seen(1, "", None), &seen(1, "", None)));
        let refused = Seen {
            error: "no".into(),
            ..Seen::default()
        };
        assert!(!same(&refused, &refused));
    }
}
