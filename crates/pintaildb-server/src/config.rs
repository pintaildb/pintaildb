//! The server's configuration: where it listens, where the databases live, and who may log in to which.

use pintaildb_cluster::{ClusterProfile, SecurityOptions, TlsFiles};
use serde::Deserialize;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// SCRAM-SHA-256 iterations of a stored password (PostgreSQL's default).
pub const SCRAM_ITERATIONS: usize = 4096;

/// What `pintaildb-server.toml` holds.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address to listen on, as `host:port`.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Directory of the database files: database `sales` is `<data_dir>/sales.db`. Without one, each database is in
    /// memory and gone when the server stops.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// Whether SQL may read and write files and URLs on the server (`enable_external_access`). Off by default: a
    /// client must not reach the server's files.
    #[serde(default)]
    pub external_access: bool,
    /// The certificate and key clients get TLS with. A server without one must say `plaintext = true`.
    #[serde(default)]
    pub tls: Option<Tls>,
    /// Whether clients may connect without TLS: for local use, where the network is the machine. Off by default.
    #[serde(default)]
    pub plaintext: bool,
    /// What one client, and all of them, may use of the server.
    #[serde(default)]
    pub limits: Limits,
    /// How long a stopping server waits for its sessions to end on their own, in milliseconds, before it interrupts
    /// their queries and closes them. Under the 10 s a container gets to stop by default.
    #[serde(default = "default_shutdown_grace_ms")]
    pub shutdown_grace_ms: u64,
    /// The HTTP listener of health checks and metrics; none without the section.
    #[serde(default)]
    pub http: Option<Http>,
    /// What the server logs, and how.
    #[serde(default)]
    pub log: Log,
    /// The Arrow Flight SQL listener; none without the section.
    #[serde(default)]
    pub flight: Option<Flight>,
    /// The notebook, served to the users in the browser; none without the section.
    #[serde(default)]
    pub notebook: Option<Notebook>,
    /// Backups of the database files on a schedule; none without the section.
    #[serde(default)]
    pub backup: Option<Backup>,
    /// A local disk cache of the blocks of the remote databases, which a restarted server reads instead of the
    /// network; none without the section.
    #[serde(default)]
    pub remote_block_cache: Option<RemoteBlockCache>,
    /// The audit log of logins, sessions and statements; none without the section.
    #[serde(default)]
    pub audit: Option<Audit>,
    /// Token logins with JWTs of an OpenID Connect provider; none without the section.
    #[serde(default)]
    pub oidc: Option<Oidc>,
    /// Quotas of a database (a tenant), by its name: `[tenants.sales]`. What one leaves out is `[limits]`'s.
    #[serde(default)]
    pub tenants: std::collections::BTreeMap<String, Tenant>,
    /// Worker processes that run parts of large queries (`pintaildb-server worker`); none without the section.
    #[serde(default)]
    pub cluster: Option<Cluster>,
    /// Databases at paths of their own, local or remote (`s3://`, `https://`), in place of `<data_dir>/<name>.db`:
    /// `[[databases]]`.
    #[serde(default)]
    pub databases: Vec<DatabaseEntry>,
    /// Folders on object storage that statements may read with the server's credentials: `[[remote_files]]`.
    #[serde(default)]
    pub remote_files: Vec<RemoteFiles>,
    /// How the server reaches S3 for its remote databases; none without the section.
    #[serde(default)]
    pub s3: Option<S3>,
    /// How `r2://` databases are reached; without it, as `[s3]` says.
    #[serde(default)]
    pub r2: Option<R2>,
    /// How `gs://` and `gcs://` databases are reached; without it, with the keys of `[s3]`.
    #[serde(default)]
    pub gcs: Option<Gcs>,
    /// How `az://`, `azure://` and `abfss://` databases are reached.
    #[serde(default)]
    pub azure: Option<Azure>,
    /// Who may log in.
    #[serde(default)]
    pub users: Vec<User>,
}

/// A database at a path of its own (`[[databases]]`). A remote one is read-only.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseEntry {
    /// What clients name it, as a database of `data_dir` is named.
    pub name: String,
    /// Its file: a local path, or `s3://`, `gs://`, `r2://`, `http://` or `https://`.
    pub path: String,
    /// Whether it takes no writes; a remote database must say so.
    #[serde(default)]
    pub read_only: bool,
}

impl DatabaseEntry {
    /// Whether its file is reached over HTTP or S3.
    pub fn is_remote(&self) -> bool {
        pintaildb::is_remote(&self.path)
    }
}

/// Folders on object storage that the statements of some databases may read, and only read, with the credentials of
/// their store's section (`[s3]`, `[r2]`, `[gcs]`, `[azure]`). Whoever may open one of the databases reads all that is in
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteFiles {
    /// `s3://bucket`, `s3://bucket/folder`, `az://container/folder`, ...: what is there and under it.
    pub paths: Vec<String>,
    /// The databases whose statements may read them.
    pub databases: Vec<String>,
}

/// How the server reaches S3 (`[s3]`) for its remote databases and the folders of [`RemoteFiles`]: nothing else that a
/// statement of its users reads is read with these. The keys are not in the TOML: they come from `credentials_file`, or the environment
/// (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3 {
    /// `s3_region`
    pub region: Option<String>,
    /// `s3_endpoint`, as `host:port`, for an S3 other than AWS's (MinIO, R2)
    pub endpoint: Option<String>,
    /// `s3_url_style`: `vhost` (the default) or `path`
    pub url_style: Option<String>,
    /// `s3_use_ssl`; true by default
    pub use_ssl: Option<bool>,
    /// A TOML file of `access_key_id`, `secret_access_key` and, optionally, `session_token`, which only its owner
    /// may read (as 0600). Without one, the environment's keys. It is read again when S3 refuses its keys, so keys
    /// that expire can be replaced while the server runs.
    pub credentials_file: Option<PathBuf>,
}

/// The text of the file `path` that `what` names, which holds credentials, so others must not be able to read it.
fn private_file(what: &str, path: &Path) -> Result<String, String> {
    let shown = path.display();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|error| format!("{what} {shown}: {error}"))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "{what} {shown} may be read by others (mode {:o}): make it 0600",
                mode & 0o777
            ));
        }
    }
    std::fs::read_to_string(path).map_err(|error| format!("{what} {shown}: {error}"))
}

/// The TOML file `path` that `what` names, which holds credentials. What is wrong with it is said by its line alone, as
/// TOML's own message quotes the file.
fn credentials<T: serde::de::DeserializeOwned>(what: &str, path: &Path) -> Result<T, String> {
    let text = private_file(what, path)?;
    toml::from_str(&text).map_err(|error| {
        let at = error.span().map_or(0, |span| span.start.min(text.len()));
        let line = text.as_bytes()[..at].iter().filter(|byte| **byte == b'\n').count() + 1;
        format!(
            "{what} {}: line {line} is not as expected, or a key is missing",
            path.display()
        )
    })
}

/// A secret of those of `values` there are.
fn secret<const N: usize>(
    secret_type: &str,
    provider: &str,
    values: [(&str, Option<String>); N],
) -> pintaildb::SecretValues {
    pintaildb::SecretValues {
        name: format!("the server's {secret_type} credentials"),
        secret_type: secret_type.to_string(),
        provider: provider.to_string(),
        values: values
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_string(), pintaildb::Value::varchar(value?))))
            .collect(),
    }
}

/// What reads the secret of the section `[store]` again, by `read`, when the store refuses the credentials of the
/// database named `database`. A file that cannot be read, as where it is being replaced, leaves them as they are: the
/// statement gets the store's refusal, and the log the reason, once.
fn refresh(
    store: &'static str,
    database: &str,
    read: impl Fn() -> Result<pintaildb::SecretValues, String> + Send + Sync + 'static,
) -> pintaildb::RemoteSecretRefresh {
    let database = database.to_string();
    // what was found the last time, to log what is new
    let last = std::sync::Mutex::new(read());
    std::sync::Arc::new(move || {
        let now = read();
        let mut last = last.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *last != now {
            match &now {
                Ok(_) => tracing::info!(
                    target: "pintaildb_server::object_store",
                    store,
                    database = %database,
                    "the store refused the credentials: read new ones from the credentials file"
                ),
                Err(error) => tracing::warn!(
                    target: "pintaildb_server::object_store",
                    store,
                    database = %database,
                    %error,
                    "the store refused the credentials, and the credentials file cannot be read"
                ),
            }
            last.clone_from(&now);
        }
        now.ok()
    })
}

/// How the server reaches Cloudflare R2 (`[r2]`) for its remote databases at `r2://` paths. As for [`S3`], their files
/// alone are read with it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct R2 {
    /// The account, whose endpoint is `<account_id>.r2.cloudflarestorage.com`.
    pub account_id: Option<String>,
    /// The endpoint, in place of `account_id`: one of a jurisdiction (`<account>.eu.r2.cloudflarestorage.com`).
    pub endpoint: Option<String>,
    /// Whether it is reached over TLS; true by default.
    pub use_ssl: Option<bool>,
    /// A file of the R2 token's keys, as [`S3::credentials_file`]. Without one, requests are not signed.
    pub credentials_file: Option<PathBuf>,
}

impl R2 {
    fn check(&self) -> Result<(), String> {
        if self.account_id.is_some() == self.endpoint.is_some() {
            return Err("[r2] needs account_id or endpoint, and not both".into());
        }
        self.secret().map(|_| ())
    }

    fn secret(&self) -> Result<pintaildb::SecretValues, String> {
        let keys: Option<S3Keys> = (self.credentials_file.as_deref())
            .map(|path| credentials("r2.credentials_file", path))
            .transpose()?;
        let endpoint = (self.endpoint.clone()).or_else(|| {
            self.account_id
                .as_ref()
                .map(|account| format!("{account}.r2.cloudflarestorage.com"))
        });
        // all that the environment's AWS_* would otherwise give
        Ok(secret(
            "r2",
            "config",
            [
                ("endpoint", endpoint),
                ("region", Some("auto".into())),
                ("url_style", Some("path".into())),
                ("use_ssl", Some(self.use_ssl.unwrap_or(true).to_string())),
                ("key_id", keys.as_ref().map(|keys| keys.access_key_id.clone())),
                ("secret", keys.as_ref().map(|keys| keys.secret_access_key.clone())),
                ("session_token", keys.and_then(|keys| keys.session_token)),
            ],
        ))
    }
}

/// How the server reaches Google Cloud Storage (`[gcs]`) for its remote databases at `gs://` and `gcs://` paths. As for
/// [`S3`], their files alone are read with it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gcs {
    /// The endpoint, where it is not `storage.googleapis.com`.
    pub endpoint: Option<String>,
    /// Whether it is reached over TLS; true by default.
    pub use_ssl: Option<bool>,
    /// The project billed for the requests, of a bucket whose requester pays.
    pub user_project: Option<String>,
    /// A file of an HMAC key (`access_key_id` and `secret_access_key`) or an OAuth `bearer_token`, which only its owner
    /// may read. Without one, requests are not signed. It is read again when the store refuses it.
    pub credentials_file: Option<PathBuf>,
}

/// What the `credentials_file` of [`Gcs`] holds.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GcsKeys {
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    bearer_token: Option<String>,
}

impl Gcs {
    fn secret(&self) -> Result<pintaildb::SecretValues, String> {
        let keys = match &self.credentials_file {
            None => GcsKeys::default(),
            Some(path) => {
                let what = "gcs.credentials_file";
                let keys: GcsKeys = credentials(what, path)?;
                let hmac = keys.access_key_id.is_some() && keys.secret_access_key.is_some();
                let half = keys.access_key_id.is_some() != keys.secret_access_key.is_some();
                if half || hmac == keys.bearer_token.is_some() {
                    return Err(format!(
                        "{what} {} needs access_key_id and secret_access_key, or bearer_token",
                        path.display()
                    ));
                }
                keys
            }
        };
        Ok(secret(
            "gcs",
            "config",
            [
                ("endpoint", self.endpoint.clone()),
                ("region", Some(String::new())),
                ("url_style", Some("path".into())),
                ("use_ssl", Some(self.use_ssl.unwrap_or(true).to_string())),
                ("user_project", self.user_project.clone()),
                ("key_id", keys.access_key_id),
                ("secret", keys.secret_access_key),
                ("bearer_token", keys.bearer_token),
            ],
        ))
    }
}

/// How the server reaches Azure Storage (`[azure]`) for its remote databases at `az://`, `azure://` and `abfss://`
/// paths. As for [`S3`], their files alone are read with it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Azure {
    /// The storage account, where neither the path nor a connection string names it.
    pub account_name: Option<String>,
    /// The endpoint, where it is not `blob.core.windows.net` (`dfs.core.windows.net` for `abfss://`).
    pub endpoint: Option<String>,
    /// Where the server gets tokens by itself: `managed_identity`, `workload_identity`, `env`, `cli` or `default`, or
    /// several of them, tried in order, with `;` between.
    pub credential_chain: Option<String>,
    /// The client ID of a user-assigned managed identity that the server gets tokens as.
    pub managed_identity_client_id: Option<String>,
    /// A file of a `connection_string`, an `access_token`, or a service principal's `tenant_id`, `client_id` and
    /// `client_secret`, which only its owner may read. It is read again when the store refuses it.
    pub credentials_file: Option<PathBuf>,
}

/// What the `credentials_file` of [`Azure`] holds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AzureKeys {
    connection_string: Option<String>,
    access_token: Option<String>,
    tenant_id: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
}

impl Azure {
    /// The sources of `credential_chain`.
    const CHAIN: [&str; 5] = ["cli", "workload_identity", "managed_identity", "env", "default"];

    fn check(&self) -> Result<(), String> {
        let given = [
            self.credential_chain.is_some(),
            self.managed_identity_client_id.is_some(),
            self.credentials_file.is_some(),
        ];
        if given.into_iter().filter(|given| *given).count() > 1 {
            return Err(
                "[azure] takes one of credential_chain, managed_identity_client_id and credentials_file".into(),
            );
        }
        if let Some(chain) = &self.credential_chain
            && let Some(unknown) = chain.split(';').find(|source| !Self::CHAIN.contains(source))
        {
            return Err(format!(
                "azure.credential_chain: {unknown:?} is not one of {}",
                Self::CHAIN.join(", ")
            ));
        }
        self.secret().map(|_| ())
    }

    fn secret(&self) -> Result<pintaildb::SecretValues, String> {
        let mut provider = "config";
        let mut keys = AzureKeys {
            connection_string: None,
            access_token: None,
            tenant_id: None,
            client_id: None,
            client_secret: None,
        };
        if self.credential_chain.is_some() {
            provider = "credential_chain";
        } else if self.managed_identity_client_id.is_some() {
            provider = "managed_identity";
            keys.client_id.clone_from(&self.managed_identity_client_id);
        } else if let Some(path) = &self.credentials_file {
            let what = "azure.credentials_file";
            keys = credentials(what, path)?;
            let principal = [&keys.tenant_id, &keys.client_id, &keys.client_secret].map(|key| key.is_some());
            provider = match (keys.connection_string.is_some(), keys.access_token.is_some(), principal) {
                (true, false, [false, false, false]) => "config",
                (false, true, [false, false, false]) => "access_token",
                (false, false, [true, true, true]) => "service_principal",
                _ => {
                    return Err(format!(
                        "{what} {} needs connection_string, or access_token, or tenant_id, client_id and client_secret",
                        path.display()
                    ));
                }
            };
        }
        Ok(secret(
            "azure",
            provider,
            [
                ("account_name", self.account_name.clone()),
                ("endpoint", self.endpoint.clone()),
                ("chain", self.credential_chain.clone()),
                ("connection_string", keys.connection_string),
                ("access_token", keys.access_token),
                ("tenant_id", keys.tenant_id),
                ("client_id", keys.client_id),
                ("client_secret", keys.client_secret),
            ],
        ))
    }
}

impl Config {
    /// What the file of a remote database at `path`, or those of a folder, are read with for the database `name`: the
    /// section of its store, or `[s3]` where that has none (an R2 or Google Cloud Storage reached as an S3 with an
    /// endpoint of its own).
    pub fn remote_access(&self, path: &str, name: &str) -> Result<pintaildb::RemoteAccess, String> {
        let scheme = path.split("://").next().unwrap_or_default().to_ascii_lowercase();
        let mut access = pintaildb::RemoteAccess::default();
        match scheme.as_str() {
            "r2" if self.r2.is_some() => {
                if let Some(r2) = self.r2.clone() {
                    access.secret = Some(r2.secret()?);
                    access.refresh = (r2.credentials_file.is_some()).then(|| refresh("r2", name, move || r2.secret()));
                }
            }
            "gs" | "gcs" if self.gcs.is_some() => {
                if let Some(gcs) = self.gcs.clone() {
                    access.secret = Some(gcs.secret()?);
                    access.refresh =
                        (gcs.credentials_file.is_some()).then(|| refresh("gcs", name, move || gcs.secret()));
                }
            }
            "az" | "azure" | "abfs" | "abfss" => {
                if let Some(azure) = self.azure.clone() {
                    access.secret = Some(azure.secret()?);
                    access.refresh =
                        (azure.credentials_file.is_some()).then(|| refresh("azure", name, move || azure.secret()));
                }
            }
            _ => {
                if let Some(s3) = self.s3.clone() {
                    access.settings = s3.settings()?;
                    // the environment does not change while the server runs
                    access.refresh = (s3.credentials_file.is_some()).then(|| refresh("s3", name, move || s3.secret()));
                }
            }
        }
        Ok(access)
    }
}

/// The keys of [`S3`], as its `credentials_file` holds them.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3Keys {
    pub access_key_id: String,
    pub secret_access_key: String,
    #[serde(default)]
    pub session_token: Option<String>,
}

impl std::fmt::Debug for S3Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Keys")
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

impl S3 {
    /// The keys: those of `credentials_file`, which must not be readable by others, or the environment's, or none
    /// (a public bucket).
    pub fn keys(&self) -> Result<Option<S3Keys>, String> {
        let Some(path) = &self.credentials_file else {
            let variable = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
            return Ok(
                match (variable("AWS_ACCESS_KEY_ID"), variable("AWS_SECRET_ACCESS_KEY")) {
                    (Some(access_key_id), Some(secret_access_key)) => Some(S3Keys {
                        access_key_id,
                        secret_access_key,
                        session_token: variable("AWS_SESSION_TOKEN"),
                    }),
                    _ => None,
                },
            );
        };
        credentials("s3.credentials_file", path).map(Some)
    }

    /// The keys as they are now, as a secret.
    fn secret(&self) -> Result<pintaildb::SecretValues, String> {
        let keys = self.keys()?;
        Ok(secret(
            "s3",
            "config",
            [
                ("key_id", keys.as_ref().map(|keys| keys.access_key_id.clone())),
                ("secret", keys.as_ref().map(|keys| keys.secret_access_key.clone())),
                ("session_token", keys.and_then(|keys| keys.session_token)),
            ],
        ))
    }

    /// The settings a remote database's file is read with: `[s3]` and its keys.
    pub fn settings(&self) -> Result<Vec<(String, pintaildb::Value)>, String> {
        let mut settings = Vec::new();
        let mut text = |name: &str, value: &Option<String>| {
            if let Some(value) = value {
                settings.push((name.to_string(), pintaildb::Value::varchar(value.clone())));
            }
        };
        text("s3_region", &self.region);
        text("s3_endpoint", &self.endpoint);
        text("s3_url_style", &self.url_style);
        if let Some(keys) = self.keys()? {
            text("s3_access_key_id", &Some(keys.access_key_id));
            text("s3_secret_access_key", &Some(keys.secret_access_key));
            text("s3_session_token", &keys.session_token);
        }
        if let Some(use_ssl) = self.use_ssl {
            settings.push(("s3_use_ssl".to_string(), pintaildb::Value::boolean(use_ssl)));
        }
        Ok(settings)
    }
}

fn default_shutdown_grace_ms() -> u64 {
    5_000
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 5433))
}

/// The `[cluster]` section: the server sends the queries that would take it long to workers, which read their files
/// with the rights of the session.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cluster {
    /// Where the workers register. Without `[cluster.tls]`, an address of this machine.
    #[serde(default = "default_cluster_listen")]
    pub listen: SocketAddr,
    /// A file with the secret the workers show, which only its owner may read; without one, the secret is in
    /// `PINTAILDB_CLUSTER_SECRET`.
    #[serde(default)]
    pub secret_file: Option<PathBuf>,
    /// The TLS between the processes of the cluster, which is not that of the clients.
    #[serde(default)]
    pub tls: Option<ClusterTls>,
    /// A query that the server expects to take longer than this on its own goes to the workers, in milliseconds.
    #[serde(default = "default_cluster_target_ms")]
    pub target_ms: u64,
    /// The network between the processes of the cluster, in Gbit/s: the slower it is, the fewer queries are worth
    /// sending to the workers.
    #[serde(default = "default_cluster_network_gbps")]
    pub network_gbps: f64,
    /// What one machine gets from the store of remote files, in Gbit/s: the slower it is, the more it is worth to read
    /// them on several.
    #[serde(default = "default_cluster_storage_gbps")]
    pub storage_gbps: f64,
}

/// The `[cluster.tls]` section, as PEM files: every process of the cluster has a certificate of the cluster's CA.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterTls {
    /// The CA that signs the certificates of the cluster's processes, and of nothing else.
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    /// The name those certificates are for (default: the address each process is called at).
    #[serde(default)]
    pub name: Option<String>,
}

fn default_cluster_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 31338))
}

fn default_cluster_target_ms() -> u64 {
    1000
}

fn default_cluster_network_gbps() -> f64 {
    ClusterProfile::default().network_bytes_per_second * 8.0 / 1e9
}

fn default_cluster_storage_gbps() -> f64 {
    ClusterProfile::default().storage_bytes_per_second * 8.0 / 1e9
}

/// The environment variable with the secret of a cluster: arguments show in the list of processes.
pub const CLUSTER_SECRET: &str = "PINTAILDB_CLUSTER_SECRET";

impl Cluster {
    /// The secret and the TLS of the cluster.
    pub fn security(&self) -> Result<SecurityOptions, String> {
        let secret = match &self.secret_file {
            Some(path) => private_file("cluster.secret_file", path)?.trim().to_string(),
            None => std::env::var(CLUSTER_SECRET)
                .map_err(|_| format!("[cluster] needs secret_file, or {CLUSTER_SECRET} in the environment"))?,
        };
        let tls = self
            .tls
            .clone()
            .map(|ClusterTls { ca, cert, key, name }| TlsFiles { ca, cert, key, name });
        Ok(SecurityOptions { secret, tls })
    }

    /// What the cost model takes the cluster to be like; the workers and their threads it counts itself.
    pub fn profile(&self) -> ClusterProfile {
        ClusterProfile {
            target_seconds: self.target_ms as f64 / 1e3,
            network_bytes_per_second: self.network_gbps * 1e9 / 8.0,
            storage_bytes_per_second: self.storage_gbps * 1e9 / 8.0,
            ..ClusterProfile::default()
        }
    }
}

/// The server's TLS certificate chain and private key, as PEM files.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// The `[http]` section: where `/healthz`, `/readyz` and `/metrics` are served. They need no login, so the address
/// is best one only the operators' network reaches.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http {
    #[serde(default = "default_http_listen")]
    pub listen: SocketAddr,
}

fn default_http_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 9187))
}

/// The `[notebook]` section: the notebook in the browser, for the server's users, with the TLS of `[tls]` when there
/// is one. Each user logs in with their password (or is named by a trusted proxy) and gets a kernel of their own on a
/// database they may open; the notebooks are one folder they all share.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notebook {
    #[serde(default = "default_notebook_listen")]
    pub listen: SocketAddr,
    /// The notebooks, which every user reads and saves.
    pub dir: PathBuf,
    /// Each user's own files (their Untitled notebook); `<data_dir>/notebook` when left out.
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// How long a user's kernel is kept without a request.
    #[serde(default = "default_notebook_idle")]
    pub idle_minutes: u64,
    /// How long a login lasts.
    #[serde(default = "default_notebook_session")]
    pub session_hours: u64,
    /// A header naming the user, set by the proxy in front of the notebook once it has logged them in (single
    /// sign-on); taken only from `trusted_proxies`.
    #[serde(default)]
    pub trusted_header: Option<String>,
    #[serde(default)]
    pub trusted_proxies: Vec<std::net::IpAddr>,
}

fn default_notebook_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8766))
}

fn default_notebook_idle() -> u64 {
    30
}

fn default_notebook_session() -> u64 {
    12
}

impl Notebook {
    /// Where each user's own files go.
    pub fn state_dir(&self, data_dir: Option<&Path>) -> Option<PathBuf> {
        self.state_dir.clone().or_else(|| data_dir.map(|d| d.join("notebook")))
    }
}

/// The `[flight]` section: where Arrow Flight SQL clients connect, with the TLS of `[tls]` when there is one, and how
/// long a session may go unused before it is closed.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flight {
    #[serde(default = "default_flight_listen")]
    pub listen: SocketAddr,
    #[serde(default = "default_session_idle_secs")]
    pub session_idle_secs: u64,
    /// The largest message a client may send, in MiB: gRPC's usual 4 MiB is less than a batch Arrow C++'s Flight
    /// client sends as one message (C++'s Flight server takes any size).
    #[serde(default = "default_max_message_mb")]
    pub max_message_mb: usize,
    /// How query results are compressed, buffer by buffer, as Arrow IPC compresses them.
    #[serde(default)]
    pub compression: Compression,
}

/// The compression of the Arrow IPC buffers of query results: what a client must be able to read. Every Arrow
/// implementation that reads IPC compression reads both codecs (pyarrow, Arrow C++'s ADBC driver, arrow-rs with
/// `ipc_compression`); a client that reads none needs `none`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    /// uncompressed: fastest on a local network, and what every client reads
    #[default]
    None,
    /// LZ4 frames: cheap to compress, about half the bytes of typical results
    Lz4,
    /// Zstandard: fewer bytes than LZ4 for more CPU, for slow links
    Zstd,
}

fn default_flight_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 31337))
}

fn default_session_idle_secs() -> u64 {
    600
}

fn default_max_message_mb() -> usize {
    256
}

/// The `[remote_block_cache]` section: the blocks of every remote database are cached in `directory`
/// (`remote_block_cache_directory`), up to `max_size` (`remote_block_cache_max_size`, as `"10GB"`, its default).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteBlockCache {
    pub directory: PathBuf,
    #[serde(default)]
    pub max_size: Option<String>,
}

impl RemoteBlockCache {
    /// The settings that turn the cache on.
    pub fn settings(&self) -> Vec<(String, pintaildb::Value)> {
        let mut settings = vec![(
            "remote_block_cache_directory".to_string(),
            pintaildb::Value::varchar(self.directory.display().to_string()),
        )];
        if let Some(size) = &self.max_size {
            settings.push((
                "remote_block_cache_max_size".to_string(),
                pintaildb::Value::varchar(size.clone()),
            ));
        }
        settings
    }
}

/// The `[backup]` section: every `interval_minutes`, each database file changed since its last backup is copied,
/// consistently, to `<dir>/<name>/<name>-<UTC time>.db`, and the newest `keep` of them are kept.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    pub dir: PathBuf,
    #[serde(default = "default_backup_interval")]
    pub interval_minutes: u64,
    #[serde(default = "default_backup_keep")]
    pub keep: usize,
}

fn default_backup_interval() -> u64 {
    60
}

fn default_backup_keep() -> usize {
    24
}

/// The `[audit]` section: a file of JSON lines, one per login (or client refused), session closed and statement,
/// with the statement's SQL text. Apart from `[log]`, which never has the text.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audit {
    /// the file, created readable by its owner only if it is not there, and appended to
    pub path: PathBuf,
    #[serde(default)]
    pub statements: AuditStatements,
}

/// Which statements the audit log has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditStatements {
    /// every statement
    #[default]
    All,
    /// all but those that only read (`SELECT`, `SHOW`, `EXPLAIN`, ...)
    Changes,
    /// none: logins and sessions only
    None,
}

/// The `[log]` section. The server logs to standard error: its start and stop, sessions, refused clients and failed
/// logins, and one line per statement with its session, user, database, command, rows, duration and outcome. Never
/// the SQL text or its parameter values, which can hold personal data.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Log {
    pub format: LogFormat,
    pub level: LogLevel,
}

/// How a log line looks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// one line of text per event, for people
    #[default]
    Text,
    /// one JSON object per line, for log collectors
    Json,
}

/// The least severe events logged: `info` has the statements, `warn` only refusals and failures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
}

/// The `[oidc]` section: a client may log in with a JWT that `issuer` signed for `audience`, checked with the
/// provider's public keys, from `jwks_uri` or the file `jwks_path`. Its `user_claim` names one of `[[users]]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oidc {
    /// the `iss` a token must have, exactly
    pub issuer: String,
    /// an `aud` a token must have
    pub audience: String,
    /// the provider's JWKS document as a file: this or `jwks_uri`
    #[serde(default)]
    pub jwks_path: Option<PathBuf>,
    /// the provider's JWKS document (its discovery document's `jwks_uri`), an `https://` URL fetched every
    /// `jwks_refresh_secs`: this or `jwks_path`
    #[serde(default)]
    pub jwks_uri: Option<String>,
    /// the CA certificates (PEM) `jwks_uri`'s server is checked with, in place of the Mozilla roots
    #[serde(default)]
    pub jwks_ca_path: Option<PathBuf>,
    /// how often the keys of `jwks_uri` are fetched again, in seconds
    #[serde(default = "default_jwks_refresh")]
    pub jwks_refresh_secs: u64,
    /// the claim that names the user (`sub` by default; `email` or `preferred_username` are common)
    #[serde(default = "default_user_claim")]
    pub user_claim: String,
    /// how far past `exp` (or before `nbf`) a token is still taken, in seconds, for clocks apart
    #[serde(default = "default_leeway")]
    pub leeway_secs: u64,
    /// the claim that lists the databases a token's user may open, for users that are not in `[[users]]`: a JSON
    /// array of names, or one string of names apart by spaces or commas. Without it, a token's user must be one of
    /// `[[users]]`; a user that is keeps its `databases`, whatever its token says.
    #[serde(default)]
    pub databases_claim: Option<String>,
    /// How a Postgres client logs in with a token: as its password (the default; any client), or with SASL
    /// `OAUTHBEARER` (libpq 18's `oauth_issuer` and `oauth_client_id`, which run the provider's device flow).
    #[serde(default)]
    pub postgres_auth: PostgresAuth,
    /// The scopes an `OAUTHBEARER` client asks the provider for, apart by spaces.
    #[serde(default = "default_scope")]
    pub scope: String,
}

/// How a Postgres client of a user without a password logs in with a token (`[oidc] postgres_auth`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostgresAuth {
    /// the token is sent as the password, in cleartext password authentication (inside TLS)
    #[default]
    Password,
    /// SASL `OAUTHBEARER` (RFC 7628), as PostgreSQL 18's `oauth` method: the server tells the client its issuer,
    /// and the client gets a token there
    Oauthbearer,
}

fn default_scope() -> String {
    "openid".into()
}

fn default_user_claim() -> String {
    "sub".into()
}

fn default_leeway() -> u64 {
    60
}

fn default_jwks_refresh() -> u64 {
    300
}

/// The quotas of one database, its tenant (`[tenants.<database>]`), each in place of `[limits]`'s for it. The
/// server-wide `max_connections` and `max_running_queries` still hold too: a tenant's are at most a share of them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tenant {
    /// Sessions of the database at once; a client past them is refused (`53300`).
    pub max_connections: Option<usize>,
    /// Queries of the database running at once; one past them waits its turn, as for `[limits]`.
    pub max_running_queries: Option<usize>,
    /// How long one of its statements may run, in milliseconds; 0 is no limit.
    pub statement_timeout_ms: Option<u64>,
    /// The memory its queries may hold (`memory_limit`).
    pub memory_limit: Option<String>,
    /// The threads one of its queries runs on.
    pub threads: Option<usize>,
    /// The space its file may use (`"10GB"`): past it, statements that could grow it are refused (`53100`).
    pub max_database_size: Option<String>,
}

/// The limits of the `[limits]` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Client sessions at once; a client past them is refused (`53300`).
    pub max_connections: usize,
    /// Queries running at once over all sessions; one past them waits for a running one to end.
    pub max_running_queries: usize,
    /// How long a query waits for its turn, in milliseconds, before it fails (`53000`).
    pub queue_timeout_ms: u64,
    /// How long a statement may run, in milliseconds (`max_execution_time`); 0 is no limit.
    pub statement_timeout_ms: u64,
    /// The memory the queries of one database may hold before they spill (`memory_limit`, as `"4GB"`); by default
    /// what PintailDB takes, most of the machine's.
    pub memory_limit: Option<String>,
    /// The threads one query of a database runs on (`threads`); by default all the machine has.
    pub threads: Option<usize>,
    /// Failed logins from one client address, over both protocols, within `failed_login_window_secs`, past which
    /// its logins are refused until the oldest leaves the window; 0 is no limit.
    pub max_failed_logins: u32,
    /// The window of `max_failed_logins`, in seconds.
    pub failed_login_window_secs: u64,
    /// Whether SQL may read remote files (`http(s)://`, `s3://`) where `external_access` lets it read files at all.
    /// Off, the HTTP and S3 file systems are disabled for statements; the server's own remote databases are read
    /// as before.
    pub allow_remote_paths: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 100,
            max_running_queries: std::thread::available_parallelism().map_or(4, usize::from),
            queue_timeout_ms: 30_000,
            statement_timeout_ms: 0,
            memory_limit: None,
            threads: None,
            max_failed_logins: 20,
            failed_login_window_secs: 60,
            allow_remote_paths: true,
        }
    }
}

/// A user, with the SCRAM-SHA-256 salted password `pintaildb-server hash-password` prints. The server never sees the
/// password itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// The salt, in hex. Left out, with `salted_password`, for a user who logs in with a token only (`[oidc]`).
    #[serde(default)]
    pub salt: String,
    /// `SaltedPassword` of RFC 5802 (PBKDF2-HMAC-SHA-256 over the password and salt), in hex.
    #[serde(default)]
    pub salted_password: String,
    /// The databases the user may open; `"*"` is all of them.
    pub databases: Vec<String>,
}

impl User {
    /// Whether the user may log in with a password: a user without one logs in with a token only.
    pub fn has_password(&self) -> bool {
        !self.salted_password.is_empty()
    }

    pub fn may_open(&self, database: &str) -> bool {
        self.databases
            .iter()
            .any(|allowed| allowed == "*" || allowed == database)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let config: Config = toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        config.check()?;
        Ok(config)
    }

    /// Checks what parsing can't: that clients get TLS unless plain connections are asked for, that the limits allow
    /// a query, and that user names are unique and their keys are hex.
    pub fn check(&self) -> Result<(), String> {
        if self.tls.is_none() && !self.plaintext {
            return Err("no [tls] certificate: give one, or set plaintext = true for connections without TLS".into());
        }
        if self.limits.max_connections == 0 || self.limits.max_running_queries == 0 {
            return Err("limits.max_connections and limits.max_running_queries must be at least 1".into());
        }
        if self.flight.as_ref().is_some_and(|flight| flight.max_message_mb == 0) {
            return Err("flight.max_message_mb must be at least 1".into());
        }
        if self.limits.threads == Some(0) {
            return Err("limits.threads must be at least 1".into());
        }
        if let Some(cluster) = &self.cluster {
            for (name, gbps) in [
                ("network_gbps", cluster.network_gbps),
                ("storage_gbps", cluster.storage_gbps),
            ] {
                if !(gbps.is_finite() && gbps > 0.0) {
                    return Err(format!("cluster.{name} must be a number above 0"));
                }
            }
        }
        if let Some(notebook) = &self.notebook {
            if notebook.state_dir(self.data_dir.as_deref()).is_none() {
                return Err("[notebook] needs state_dir, as the server has no data_dir".into());
            }
            if notebook.idle_minutes == 0 || notebook.session_hours == 0 {
                return Err("notebook.idle_minutes and notebook.session_hours must be at least 1".into());
            }
            match (&notebook.trusted_header, notebook.trusted_proxies.is_empty()) {
                (Some(_), true) => {
                    return Err("notebook.trusted_header needs trusted_proxies: the addresses it is taken from".into());
                }
                (None, false) => return Err("notebook.trusted_proxies is for trusted_header".into()),
                _ => {}
            }
        }
        if let Some(limit) = &self.limits.memory_limit
            && !is_size(limit)
        {
            return Err(format!("limits.memory_limit {limit:?} is not a size such as \"4GB\""));
        }
        if let Some(size) = self
            .remote_block_cache
            .as_ref()
            .and_then(|cache| cache.max_size.as_ref())
            && !is_size(size)
        {
            return Err(format!(
                "remote_block_cache.max_size {size:?} is not a size such as \"10GB\""
            ));
        }
        if let Some(oidc) = &self.oidc {
            match (&oidc.jwks_path, &oidc.jwks_uri) {
                (Some(_), None) if oidc.jwks_ca_path.is_some() => {
                    return Err("oidc.jwks_ca_path is for jwks_uri".into());
                }
                (None, Some(uri)) if !uri.starts_with("https://") => {
                    return Err(format!("oidc.jwks_uri {uri:?} is not an https:// URL"));
                }
                (None, Some(_)) if oidc.jwks_refresh_secs == 0 => {
                    return Err("oidc.jwks_refresh_secs must be at least 1".into());
                }
                (Some(_), None) | (None, Some(_)) => {}
                _ => return Err("[oidc] takes one of jwks_path and jwks_uri".into()),
            }
        }
        for (name, tenant) in &self.tenants {
            if !valid_database_name(name) {
                return Err(format!("[tenants.{name}]: {name:?} is not a database name"));
            }
            if tenant.max_connections == Some(0) || tenant.max_running_queries == Some(0) || tenant.threads == Some(0) {
                return Err(format!(
                    "tenants.{name}: max_connections, max_running_queries and threads must be at least 1"
                ));
            }
            if let Some(limit) = &tenant.memory_limit
                && !is_size(limit)
            {
                return Err(format!(
                    "tenants.{name}.memory_limit {limit:?} is not a size such as \"4GB\""
                ));
            }
            if let Some(size) = &tenant.max_database_size {
                if crate::quota::parse_size(size).is_none() {
                    return Err(format!(
                        "tenants.{name}.max_database_size {size:?} is not a size such as \"10GB\""
                    ));
                }
                if self.data_dir.is_none() && self.database_entry(name).is_none() {
                    return Err(format!(
                        "tenants.{name}.max_database_size needs data_dir: databases in memory have no file"
                    ));
                }
            }
        }
        if let Some(backup) = &self.backup {
            let Some(data_dir) = &self.data_dir else {
                return Err("[backup] needs data_dir: databases in memory have no file to back up".into());
            };
            if backup.interval_minutes == 0 || backup.keep == 0 {
                return Err("backup.interval_minutes and backup.keep must be at least 1".into());
            }
            // a backup inside data_dir could be opened as a database of its own
            if backup.dir.starts_with(data_dir) || data_dir.starts_with(&backup.dir) {
                return Err("backup.dir must be outside data_dir, and data_dir outside it".into());
            }
        }
        for (index, entry) in self.databases.iter().enumerate() {
            let name = &entry.name;
            if !valid_database_name(name) {
                return Err(format!("[[databases]] {name:?} is not a database name"));
            }
            if self.databases[..index].iter().any(|other| &other.name == name) {
                return Err(format!("database {name:?} is listed twice in [[databases]]"));
            }
            if entry.path.is_empty() {
                return Err(format!("database {name:?}: path is empty"));
            }
            if entry.is_remote() && !entry.read_only {
                return Err(format!(
                    "database {name:?}: a remote path ({}) must have read_only = true",
                    entry.path
                ));
            }
            if entry.is_remote()
                && self
                    .tenants
                    .get(name)
                    .is_some_and(|tenant| tenant.max_database_size.is_some())
            {
                return Err(format!(
                    "tenants.{name}.max_database_size: database {name:?} is remote and read-only"
                ));
            }
        }
        if let Some(s3) = &self.s3 {
            if let Some(style) = &s3.url_style
                && style != "path"
                && style != "vhost"
            {
                return Err(format!("s3.url_style {style:?} is not \"path\" or \"vhost\""));
            }
            s3.keys()?;
        }
        if let Some(r2) = &self.r2 {
            r2.check()?;
        }
        if let Some(gcs) = &self.gcs {
            gcs.secret()?;
        }
        if let Some(azure) = &self.azure {
            azure.check()?;
        }
        self.check_remote_files()?;
        for (index, user) in self.users.iter().enumerate() {
            if self.users[..index].iter().any(|other| other.name == user.name) {
                return Err(format!("user {:?} is listed twice", user.name));
            }
            for (field, value) in [("salt", &user.salt), ("salted_password", &user.salted_password)] {
                if from_hex(value).is_none() {
                    return Err(format!("user {:?}: {field} is not hex", user.name));
                }
            }
            if user.salt.is_empty() != user.salted_password.is_empty() {
                return Err(format!(
                    "user {:?}: give both salt and salted_password, or neither",
                    user.name
                ));
            }
            if !user.has_password() && self.oidc.is_none() {
                return Err(format!(
                    "user {:?} has no password, and without [oidc] no token logs it in",
                    user.name
                ));
            }
        }
        Ok(())
    }

    /// That each of `[[remote_files]]` names folders of a store that has a section, and databases.
    fn check_remote_files(&self) -> Result<(), String> {
        if !self.remote_files.is_empty() && !self.limits.allow_remote_paths {
            return Err("[[remote_files]] needs limits.allow_remote_paths = true".into());
        }
        for files in &self.remote_files {
            if files.paths.is_empty() || files.databases.is_empty() {
                return Err("[[remote_files]] needs paths and databases".into());
            }
            for name in &files.databases {
                if !valid_database_name(name) {
                    return Err(format!("[[remote_files]]: {name:?} is not a database name"));
                }
            }
            for path in &files.paths {
                let section = match path.split_once("://").map(|(scheme, _)| scheme) {
                    Some("s3" | "s3a" | "s3n") => self.s3.is_some().then_some(()).ok_or("[s3]"),
                    Some("r2") => (self.r2.is_some() || self.s3.is_some()).then_some(()).ok_or("[r2]"),
                    Some("gs" | "gcs") => (self.gcs.is_some() || self.s3.is_some()).then_some(()).ok_or("[gcs]"),
                    Some("az" | "azure" | "abfs" | "abfss") => self.azure.is_some().then_some(()).ok_or("[azure]"),
                    _ => return Err(format!("[[remote_files]]: {path:?} is not on object storage")),
                };
                if let Err(section) = section {
                    return Err(format!("[[remote_files]]: {path:?} needs {section}, to read it with"));
                }
                // what else a path must be, the database says
                pintaildb::Database::open_in_memory()
                    .and_then(|database| database.grant_remote_files(path, pintaildb::RemoteAccess::default()))
                    .map_err(|error| format!("[[remote_files]]: {}", error.message))?;
            }
        }
        Ok(())
    }

    /// The folders of `[[remote_files]]` that the statements of database `name` may read.
    pub fn remote_files_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a String> {
        self.remote_files
            .iter()
            .filter(move |files| files.databases.iter().any(|database| database == name))
            .flat_map(|files| &files.paths)
    }

    /// Database `name` of `[[databases]]`, if it is listed there.
    pub fn database_entry(&self, name: &str) -> Option<&DatabaseEntry> {
        self.databases.iter().find(|entry| entry.name == name)
    }

    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.iter().find(|user| user.name == name)
    }
}

/// Whether `limit` looks like a size (`"4GB"`, `"1.5 GiB"`): it is put in a `SET`, so it holds only letters, digits,
/// dots and spaces.
fn is_size(limit: &str) -> bool {
    !limit.is_empty() && limit.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == ' ')
}

/// Whether `name` can be a database name: it becomes a file name, so it can't hold a path.
pub fn valid_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !name.starts_with('-')
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_names_hold_no_paths() {
        for name in ["sales", "a_b-1", "X"] {
            assert!(valid_database_name(name), "{name}");
        }
        for name in ["", "../etc", "a/b", "a.db", "-x", "a b", &"x".repeat(64)] {
            assert!(!valid_database_name(name), "{name}");
        }
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(from_hex(&to_hex(&[0, 1, 254, 255])), Some(vec![0, 1, 254, 255]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn config_parses_and_rejects_duplicates() {
        let text = r#"
            listen = "0.0.0.0:6000"
            plaintext = true
            [[users]]
            name = "alice"
            salt = "00ff"
            salted_password = "abcd"
            databases = ["sales"]
        "#;
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        assert_eq!(config.listen.port(), 6000);
        assert!(config.user("alice").unwrap().may_open("sales"));
        assert!(!config.user("alice").unwrap().may_open("hr"));
        assert!(!config.external_access);
        assert_eq!(config.limits.max_connections, 100);
        assert!(config.http.is_none());
        let config: Config = toml::from_str("plaintext = true\n[http]").unwrap();
        assert_eq!(config.http.unwrap().listen.port(), 9187);
        assert_eq!(config.limits.statement_timeout_ms, 0);
        let twice =
            format!("{text}\n[[users]]\nname = \"alice\"\nsalt = \"00\"\nsalted_password = \"00\"\ndatabases = []");
        let config: Config = toml::from_str(&twice).unwrap();
        assert!(config.check().is_err());
    }

    #[test]
    fn a_server_needs_tls_unless_plaintext_is_asked_for() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.check().unwrap_err().contains("plaintext"));
        let config: Config = toml::from_str("[tls]\ncert = \"a.crt\"\nkey = \"a.key\"").unwrap();
        config.check().unwrap();
        assert!(!config.plaintext);
    }

    #[test]
    fn a_cluster_has_a_secret_that_only_the_server_reads() {
        let config: Config = toml::from_str("plaintext = true\n[cluster]").unwrap();
        let cluster = config.cluster.unwrap();
        assert!(cluster.listen.ip().is_loopback() && cluster.target_ms == 1000 && cluster.tls.is_none());
        let file = std::env::temp_dir().join(format!("pintaildb-cluster-secret-{}", std::process::id()));
        std::fs::write(&file, "a-secret-of-a-cluster\n").unwrap();
        let text = format!(
            "[cluster]\nsecret_file = {file:?}\n[cluster.tls]\nca = \"ca.crt\"\ncert = \"a.crt\"\nkey = \"a.key\""
        );
        let cluster = toml::from_str::<Config>(&text).unwrap().cluster.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(cluster.security().unwrap_err().contains("may be read by others"));
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let security = cluster.security().unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(security.secret, "a-secret-of-a-cluster");
        assert_eq!(security.tls.unwrap().ca, PathBuf::from("ca.crt"));
    }

    #[test]
    fn a_cluster_has_the_rates_of_its_configuration() {
        let config = |more: &str| toml::from_str::<Config>(&format!("plaintext = true\n[cluster]\n{more}")).unwrap();
        let default = config("").cluster.unwrap().profile();
        assert_eq!(default, ClusterProfile::default());
        // 1 Gbit/s is 125 MB/s
        for (text, bytes) in [("1", 1.25e8), ("2.5", 3.125e8), ("100", 1.25e10)] {
            let config = config(&format!(
                "network_gbps = {text}\nstorage_gbps = {text}\ntarget_ms = 250"
            ));
            config.check().unwrap();
            let profile = config.cluster.unwrap().profile();
            assert_eq!(profile.network_bytes_per_second, bytes);
            assert_eq!(profile.storage_bytes_per_second, bytes);
            assert_eq!(profile.target_seconds, 0.25);
            assert_eq!(profile.rows_per_second, default.rows_per_second);
        }
        for text in ["0", "0.0", "-1", "nan", "inf"] {
            for name in ["network_gbps", "storage_gbps"] {
                let error = config(&format!("{name} = {text}")).check().unwrap_err();
                assert!(error.contains(&format!("cluster.{name}")), "{text}: {error}");
            }
        }
    }

    #[test]
    fn the_example_configurations_parse() {
        for example in [
            include_str!("../pintaildb-server.example.toml"),
            include_str!("../docker/pintaildb-server.toml"),
        ] {
            let config: Config = toml::from_str(example).unwrap();
            // the placeholders of `[[users]]` are no hex; everything else passes
            assert!(config.check().unwrap_err().contains("is not hex"));
            assert!(config.tls.is_some() && config.http.is_some());
        }
        // the image serves the notebook, its notebooks in the data volume
        let docker: Config = toml::from_str(include_str!("../docker/pintaildb-server.toml")).unwrap();
        let notebook = docker.notebook.expect("the image's configuration has [notebook]");
        assert_eq!(notebook.listen.port(), 8766);
        assert!(notebook.dir.starts_with(docker.data_dir.unwrap()));
    }

    #[test]
    fn a_user_without_a_password_needs_oidc() {
        let user = "[[users]]\nname = \"carol\"\ndatabases = [\"sales\"]";
        let config: Config = toml::from_str(&format!("plaintext = true\n{user}")).unwrap();
        assert!(config.check().unwrap_err().contains("no password"));
        let oidc = "[oidc]\nissuer = \"https://id.example\"\naudience = \"pintaildb\"\njwks_path = \"jwks.json\"";
        let config: Config = toml::from_str(&format!("plaintext = true\n{oidc}\n{user}")).unwrap();
        config.check().unwrap();
        let oidc = config.oidc.unwrap();
        assert_eq!((oidc.user_claim.as_str(), oidc.leeway_secs), ("sub", 60));
        assert!(!config.users[0].has_password());
        let half = "plaintext = true\n[[users]]\nname = \"x\"\nsalt = \"00\"\ndatabases = []";
        assert!(
            toml::from_str::<Config>(half)
                .unwrap()
                .check()
                .unwrap_err()
                .contains("or neither")
        );
    }

    #[test]
    fn oidc_takes_one_source_of_keys() {
        let base = "plaintext = true\n[oidc]\nissuer = \"i\"\naudience = \"a\"\n";
        let check = |rest: &str| toml::from_str::<Config>(&format!("{base}{rest}")).unwrap().check();
        check("jwks_path = \"k.json\"").unwrap();
        check("jwks_uri = \"https://id.example/keys\"\njwks_ca_path = \"ca.crt\"").unwrap();
        for (rest, wrong) in [
            ("", "one of jwks_path and jwks_uri"),
            (
                "jwks_path = \"k\"\njwks_uri = \"https://x/k\"",
                "one of jwks_path and jwks_uri",
            ),
            ("jwks_uri = \"http://id.example/keys\"", "not an https://"),
            ("jwks_path = \"k\"\njwks_ca_path = \"ca.crt\"", "is for jwks_uri"),
            ("jwks_uri = \"https://x/k\"\njwks_refresh_secs = 0", "at least 1"),
        ] {
            assert!(check(rest).unwrap_err().contains(wrong), "{rest}");
        }
    }

    #[test]
    fn tenants_parse_and_are_checked() {
        let text = "plaintext = true\n[tenants.sales]\nmax_connections = 5\nmemory_limit = \"1GB\"\nthreads = 2";
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        let sales = &config.tenants["sales"];
        assert_eq!(
            (sales.max_connections, sales.max_running_queries, sales.threads),
            (Some(5), None, Some(2))
        );
        for (text, wrong) in [
            ("[tenants.\"../x\"]\nthreads = 1", "not a database name"),
            ("[tenants.sales]\nmax_running_queries = 0", "at least 1"),
            ("[tenants.sales]\nmemory_limit = \"1GB'; SET x = 1; --\"", "not a size"),
        ] {
            let config: Config = toml::from_str(&format!("plaintext = true\n{text}")).unwrap();
            assert!(config.check().unwrap_err().contains(wrong), "{text}");
        }
        assert!(toml::from_str::<Config>("[tenants.sales]\nmax_sessions = 1").is_err());
    }

    #[test]
    fn the_audit_section_parses() {
        let config: Config = toml::from_str("plaintext = true\n[audit]\npath = \"a.jsonl\"").unwrap();
        let audit = config.audit.unwrap();
        assert_eq!(
            (audit.path, audit.statements),
            (PathBuf::from("a.jsonl"), AuditStatements::All)
        );
        for (text, statements) in [("changes", AuditStatements::Changes), ("none", AuditStatements::None)] {
            let toml = format!("[audit]\npath = \"a\"\nstatements = \"{text}\"");
            assert_eq!(
                toml::from_str::<Config>(&toml).unwrap().audit.unwrap().statements,
                statements
            );
        }
        assert!(toml::from_str::<Config>("[audit]\npath = \"a\"\nstatements = \"reads\"").is_err());
        assert!(
            toml::from_str::<Config>("[audit]\nstatements = \"all\"").is_err(),
            "path is needed"
        );
    }

    #[test]
    fn limits_parse_and_are_checked() {
        let text =
            "plaintext = true\n[limits]\nmax_running_queries = 2\nstatement_timeout_ms = 500\nmemory_limit = \"1GB\"";
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        assert_eq!(config.limits.max_running_queries, 2);
        assert_eq!(config.limits.queue_timeout_ms, 30_000);
        for bad in [
            "max_running_queries = 0",
            "threads = 0",
            "memory_limit = \"1GB'; SET x = 1\"",
        ] {
            let config: Config = toml::from_str(&format!("plaintext = true\n[limits]\n{bad}")).unwrap();
            assert!(config.check().is_err(), "{bad}");
        }
    }
}
