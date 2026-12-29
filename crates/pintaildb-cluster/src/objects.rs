//! The rights that workers read remote files with. A worker has no credentials: the coordinator signs a URL for each
//! file with those of the session whose query it is ([`grants`]), which reads that file only, for [`GRANTED_FOR`], and
//! gives it to the workers that read the file. So the store lets the query read there what it may read here.
//!
//! Before a query goes to the workers, each opens a file of every host it reads ([`crate::wire::LOOK`]), as a worker
//! may be where the store cannot be reached, or where its name is another server's; what it finds must be the version
//! the coordinator sees ([`same`]).

use crate::wire::{Grant, Seen};
use pintaildb_common::Result;
use pintaildb_common::file_system::{FileSeen, FileSystem, ReadGrant, VirtualFileSystem, is_remote};
use pintaildb_core::execution::file_system::{StatementFiles, file_system, opener};
use pintaildb_core::execution::file_versions::SeenFiles;
use pintaildb_httpfs::GrantedFiles;
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

/// How long a right to read a file is good for. Those of a query that runs longer are renewed.
pub(crate) const GRANTED_FOR: Duration = Duration::from_secs(15 * 60);

/// The remote files of `paths`, each once.
pub(crate) fn remote<'a>(paths: impl Iterator<Item = &'a String>) -> Vec<String> {
    let files: BTreeSet<&String> = paths.filter(|path| is_remote(path)).collect();
    files.into_iter().cloned().collect()
}

/// The rights of this thread's statement to read each of `paths`, for `lifetime`; None where it can't pass them on
/// ([`FileSystem::read_grants`]).
pub(crate) fn grants(paths: &[String], lifetime: Duration, look: bool) -> Result<Option<Vec<ReadGrant>>> {
    file_system().read_grants(paths, lifetime, look, &*opener())
}

impl From<&ReadGrant> for Grant {
    fn from(grant: &ReadGrant) -> Self {
        Self {
            path: grant.path.clone(),
            get: grant.get.clone(),
            // most often the same but for the signature; a web file has none
            head: if grant.head == grant.get {
                String::new()
            } else {
                grant.head.clone()
            },
        }
    }
}

impl From<Grant> for ReadGrant {
    fn from(Grant { path, get, head }: Grant) -> Self {
        Self {
            path,
            head: if head.is_empty() { get.clone() } else { head },
            get,
            seen: None,
        }
    }
}

impl From<FileSeen> for Seen {
    fn from(seen: FileSeen) -> Self {
        Self {
            size: seen.size,
            version: seen.version,
            last_modified: seen.last_modified,
            error: String::new(),
        }
    }
}

/// The files of a run on a worker: those of this machine, and the remote ones it was granted.
/// What they find of a file goes to `seen`.
pub(crate) fn granted_files(
    files: StatementFiles,
    granted: Arc<GrantedFiles>,
    seen: Arc<SeenFiles>,
) -> Result<StatementFiles> {
    let file_system = VirtualFileSystem::new();
    file_system.register(granted)?;
    Ok(StatementFiles {
        file_system: Arc::new(file_system),
        seen: Some(seen),
        ..files
    })
}

/// The server of a URL: its scheme and authority.
pub(crate) fn server(url: &str) -> &str {
    let authority = url.find("://").map_or(0, |at| at + 3);
    url[authority..]
        .find(['/', '?'])
        .map_or(url, |at| &url[..authority + at])
}

/// Whether the server of `url` is named by an address that each machine has for itself: on another, it is another
/// server, such as the one that gives a cloud machine its own credentials.
pub(crate) fn of_this_machine(url: &str) -> bool {
    let server = server(url);
    let authority = server.split_once("://").map_or(server, |(_, authority)| authority);
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    match host.parse::<IpAddr>().map(|address| address.to_canonical()) {
        Ok(IpAddr::V4(v4)) => v4.is_loopback() || v4.is_link_local() || v4.is_unspecified(),
        Ok(IpAddr::V6(v6)) => v6.is_loopback() || v6.is_unicast_link_local() || v6.is_unspecified(),
        Err(_) => name == "localhost" || name.ends_with(".localhost"),
    }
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
    fn addresses_each_machine_has_are_told() {
        assert_eq!(server("https://host:8080/a?b=/c"), "https://host:8080");
        assert_eq!(server("http://host?b=/c"), "http://host");
        for url in [
            "http://127.0.0.1:9000/b/k?X=1",
            "http://LOCALHOST./a",
            "http://s3.localhost:4566/a",
            "http://[::1]:80/a",
            "http://[::ffff:127.0.0.1]/a",
            "http://169.254.169.254/latest/meta-data",
            "http://[fe80::1]/a",
            "http://0.0.0.0/a",
        ] {
            assert!(of_this_machine(url), "{url}");
        }
        for url in [
            "https://b.s3.eu-west-1.amazonaws.com/k",
            "http://192.168.1.4:9000/b/k",
            "https://localhost.example.com/a",
        ] {
            assert!(!of_this_machine(url), "{url}");
        }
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
