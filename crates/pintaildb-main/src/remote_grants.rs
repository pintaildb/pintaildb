//! The remote files that a database's connections may read with rights that are not theirs
//! ([`DatabaseInstance::grant_remote_files`]): a server's users read the folders its operator lists with the server's
//! keys. C++ has nothing like it.
//!
//! Each path is asked about where the file system of the database takes it
//! ([`granted`](pintaildb_common::file_system::FileOpener::granted)), so no reader can pass it by. A path under a grant is
//! read with the grant alone: a client's settings could send the keys, or what they sign, to a server of the client
//! (`s3_endpoint`, `http_proxy`, `ca_cert_file`), or show them in its log, so only those of [`CLIENT_SETTINGS`] count.

use crate::{DatabaseInstance, FixedOpener, HttpStates, RemoteAccess, SettingsOpener, with_all_keys};
use parking_lot::Mutex;
use pintaildb_common::file_system::{
    DownloadCache, FileOpener, HttpCounters, HttpLogger, MetadataCache, RemoteStats, SecretRefresher, SecretValues,
};
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

/// The settings of a client that count for files read with a grant: how often and how much is asked, and not where, as
/// whom or who pays.
const CLIENT_SETTINGS: &[&str] = &[
    "http_timeout",
    "http_retries",
    "http_retry_wait_ms",
    "http_retry_backoff",
    "http_keep_alive",
    "force_download",
    "force_download_threshold",
    "auto_fallback_to_full_download",
    "unsafe_disable_etag_checks",
    "validate_external_file_cache",
    "async_threads",
    "s3_allow_recursive_globbing",
    "s3_list_concurrency",
    "s3_version_id_pinning",
    "azure_context_caching",
    "azure_http_stats",
    "azure_read_buffer_size",
    "azure_read_transfer_chunk_size",
    "azure_read_transfer_concurrency",
];

/// A right to read what is at `scope`.
pub(crate) struct Grant {
    /// `s3://bucket` or `s3://bucket/folder`, without a `/` at its end
    scope: String,
    access: RemoteAccess,
    /// the secret the store was last satisfied with, where it refused the one of `access`
    renewed: Mutex<Option<SecretValues>>,
}

impl std::fmt::Debug for Grant {
    /// Without the keys.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl Grant {
    /// Whether `path` is at the scope, or under it.
    fn covers(&self, path: &str) -> bool {
        path.strip_prefix(self.scope.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

/// Whether `path` has a segment `.` or `..`, which what is between here and the store may resolve.
fn has_dot_segments(path: &str) -> bool {
    path.split(['/', '\\', '?', '#']).any(|segment| {
        let plain = segment.to_ascii_lowercase().replace("%2e", ".");
        plain == "." || plain == ".."
    })
}

impl DatabaseInstance {
    /// Lets the connections of this database read the remote files at `scope` and under it (`s3://bucket`,
    /// `s3://bucket/folder`) with `access`, which they never see: not write, and no other file. Whatever they set or
    /// have secrets of does not count there. The longest scope of a path is the one it is read with.
    pub fn grant_remote_files(&self, scope: &str, access: RemoteAccess) -> Result<()> {
        let scope = scope.trim_end_matches('/');
        let place = scope.split_once("://").map_or("", |(_, place)| place);
        if place.is_empty() || place.starts_with('/') || scope.contains(['*', '?', '[', '#']) || has_dot_segments(place)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("\"{scope}\" is not a bucket or a folder of one, such as \"s3://bucket/folder\""),
            ));
        }
        let mut grants = self.remote_grants.write();
        grants.push(Arc::new(Grant {
            scope: scope.to_string(),
            access,
            renewed: Mutex::new(None),
        }));
        grants.sort_by_key(|grant| std::cmp::Reverse(grant.scope.len()));
        Ok(())
    }
}

/// What a statement reads the files of a [`Grant`] with.
struct GrantOpener {
    grant: Arc<Grant>,
    fixed: FixedOpener,
    /// those of [`CLIENT_SETTINGS`]
    settings: Vec<(String, Value)>,
    user_settings: Vec<(String, Value)>,
    metadata_cache: Arc<MetadataCache>,
    downloads: Arc<DownloadCache>,
    http_log: Arc<pintaildb_core::logging::HttpLog>,
    http_states: HttpStates,
}

impl FileOpener for GrantOpener {
    fn setting(&self, name: &str) -> Option<Value> {
        self.fixed.setting(name).or_else(|| {
            self.settings
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        })
    }

    fn user_setting(&self, name: &str) -> Option<Value> {
        self.user_settings
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    fn secret(&self, path: &str, types: &[&str]) -> Result<Option<SecretValues>> {
        match self.grant.renewed.lock().clone() {
            Some(secret) => Ok(Some(secret).filter(|secret| types.contains(&secret.secret_type.as_str()))),
            None => self.fixed.secret(path, types),
        }
    }

    fn takes_credentials(&self) -> bool {
        false
    }

    fn secret_refresher(&self) -> Option<SecretRefresher> {
        let grant = self.grant.clone();
        let refresh = grant.access.refresh.clone()?;
        Some(Arc::new(move |_path: &str, types: &[&str]| {
            let secret = refresh()
                .filter(|secret| types.contains(&secret.secret_type.as_str()))
                .map(with_all_keys);
            if let Some(secret) = &secret {
                // the statements after this one start with it
                *grant.renewed.lock() = Some(secret.clone());
            }
            Ok(secret)
        }))
    }

    fn remote_stats(&self) -> Option<Arc<RemoteStats>> {
        self.fixed.remote_stats()
    }

    fn metadata_cache(&self) -> Option<Arc<MetadataCache>> {
        Some(self.metadata_cache.clone())
    }

    fn download_cache(&self) -> Option<Arc<DownloadCache>> {
        Some(self.downloads.clone())
    }

    fn http_state(&self) -> Option<Arc<HttpCounters>> {
        Some(self.http_states.httpfs.get_or_init(Arc::default).clone())
    }

    fn azure_http_state(&self) -> Option<Arc<HttpCounters>> {
        Some(self.http_states.azure.get_or_init(Arc::default).clone())
    }

    fn http_logger(&self) -> Option<Arc<dyn HttpLogger>> {
        Some(self.http_log.clone())
    }
}

/// The grants of a database as one of its statements has them.
pub(crate) struct Granted(Vec<(Arc<Grant>, Arc<GrantOpener>)>);

impl Granted {
    /// Those of `grants`, for a statement whose own opener is `client`.
    pub(crate) fn new(grants: &[Arc<Grant>], client: &SettingsOpener, stats: &Arc<RemoteStats>) -> Self {
        let opener = |grant: &Arc<Grant>| {
            Arc::new(GrantOpener {
                grant: grant.clone(),
                fixed: FixedOpener {
                    access: grant.access.clone(),
                    stats: stats.clone(),
                },
                settings: (client.settings.iter())
                    .filter(|(name, _)| CLIENT_SETTINGS.contains(&name.as_str()))
                    .cloned()
                    .collect(),
                user_settings: client.user_settings.clone(),
                metadata_cache: client.metadata_cache.clone(),
                downloads: client.downloads.clone(),
                // what a header says is never shown, whatever `redact_http_logs` is
                http_log: Arc::new(pintaildb_core::logging::HttpLog {
                    target: client.http_log.target.clone(),
                    redact: true,
                }),
                http_states: client.http_states.clone(),
            })
        };
        Self(grants.iter().map(|grant| (grant.clone(), opener(grant))).collect())
    }

    /// The opener of the grant of `path`, if it has one.
    pub(crate) fn of(&self, path: &str) -> Result<Option<Arc<dyn FileOpener + Send + Sync>>> {
        let Some((_, opener)) = self.0.iter().find(|(grant, _)| grant.covers(path)) else {
            return Ok(None);
        };
        if has_dot_segments(path) {
            return Err(Error::new(
                ErrorKind::Permission,
                format!("\"{path}\" cannot be read: it has a \".\" or \"..\" in it"),
            ));
        }
        Ok(Some(opener.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(scope: &str) -> Grant {
        Grant {
            scope: scope.into(),
            access: RemoteAccess::default(),
            renewed: Mutex::new(None),
        }
    }

    #[test]
    fn a_scope_covers_itself_and_what_is_under_it() {
        let folder = grant("s3://bucket/dir");
        for path in ["s3://bucket/dir", "s3://bucket/dir/x.csv", "s3://bucket/dir/*/x"] {
            assert!(folder.covers(path), "{path}");
        }
        for path in [
            "s3://bucket/dir2/x.csv",
            "s3://bucket/di*/x.csv",
            "s3://bucket/x.csv",
            "S3://bucket/dir/x.csv",
            "s3a://bucket/dir/x.csv",
            "s3://bucket2/dir/x.csv",
        ] {
            assert!(!folder.covers(path), "{path}");
        }
        assert!(!grant("s3://bucket").covers("s3://bucket-of-others/x.csv"));
    }

    #[test]
    fn dot_segments_are_found_also_encoded() {
        for path in [
            "a/../b",
            "a/./b",
            "a/..",
            "a/%2e%2E/b",
            "a/.%2e/b",
            "a\\..\\b",
            "a/..?x",
        ] {
            assert!(has_dot_segments(path), "{path}");
        }
        for path in ["a/b..c", "a/...", "a/.b/c.", "a//b"] {
            assert!(!has_dot_segments(path), "{path}");
        }
    }

    #[test]
    fn a_scope_must_name_a_bucket() {
        let database = DatabaseInstance::new();
        for scope in [
            "s3://",
            "s3:///x",
            "bucket/x",
            "",
            "s3://b/*",
            "s3://b/../c",
            "s3://b?x=1",
        ] {
            assert!(
                database.grant_remote_files(scope, RemoteAccess::default()).is_err(),
                "{scope}"
            );
        }
        database
            .grant_remote_files("s3://b/x/", RemoteAccess::default())
            .unwrap();
    }
}
