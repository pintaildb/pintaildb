//! PintailDB as a network service: Postgres clients (`psql`, drivers, BI tools) connect over the Postgres wire
//! protocol and run SQL on the databases of one server process.
//!
//! The network side is async (tokio, pgwire); the engine is not. Each client session owns one
//! [`pintaildb::Connection`], used only on blocking threads. A SELECT's rows stream to the client while the query runs
//! ([`pintaildb::Connection::query_stream`]), so a large result is never all in memory, and a Postgres cancel request
//! interrupts the query through its run's [`pintaildb::InterruptHandle`]. See `docs/PINTAILDB_SERVER_DESIGN.md`.

mod audit;
pub mod backup;
mod compat;
pub mod config;
mod encode;
pub mod flight;
mod flight_catalog;
mod flight_service;
mod flight_session_options;
mod flight_sql_info;
pub mod http;
mod lockout;
pub mod metrics;
pub mod notebook;
mod oidc;
mod pgtypes;
mod quota;
mod runs;
mod session;
mod tls;

pub use config::Config;

use audit::Login;
use futures::Sink;
use metrics::{Metrics, QueryOutcome, Refusal};
use pgwire::api::auth::cleartext::CleartextPasswordAuthStartupHandler;
use pgwire::api::auth::sasl::SASLAuthStartupHandler;
use pgwire::api::auth::sasl::oauth::{Oauth, OauthValidator, ValidatorModuleResult};
use pgwire::api::auth::sasl::scram::{ScramAuth, gen_salted_password};
use pgwire::api::auth::{AuthSource, DefaultServerParameterProvider, LoginInfo, Password, StartupHandler};
use pgwire::api::cancel::CancelHandler;
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::{ClientInfo, PgWireConnectionState};
use pgwire::api::{ErrorHandler, PgWireServerHandlers};
use pgwire::error::{PgWireError, PgWireResult};
use pgwire::messages::cancel::CancelRequest;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use pintaildb::Database;
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

/// What every session of a server shares: its configuration, its open databases, the runs that cancel
/// requests and shutdown interrupt, and the limits on sessions and running queries.
pub struct Server {
    config: Config,
    /// the TLS of `config.tls`
    tls: Option<tls::ServerTls>,
    databases: Mutex<HashMap<String, Arc<Database>>>,
    /// the queries taken and the backup being written, which cancel requests and shutdown interrupt
    runs: Arc<runs::Runs>,
    /// a permit per client session (`limits.max_connections`)
    connections: Arc<Semaphore>,
    /// a permit per running query (`limits.max_running_queries`)
    queries: Arc<Semaphore>,
    metrics: Metrics,
    started: Instant,
    /// whether `serve` takes clients
    serving: AtomicBool,
    /// set when [`Server::shutdown`] starts: `serve` stops taking clients
    stopping: tokio::sync::watch::Sender<bool>,
    /// the tasks of the client connections, which shutdown ends
    clients: Mutex<JoinSet<()>>,
    /// the Flight SQL sessions by their bearer token
    flight_sessions: Mutex<HashMap<String, Arc<flight::FlightSession>>>,
    /// the audit log of `config.audit`
    audit: Option<Arc<audit::AuditLog>>,
    /// the token logins of `config.oidc`
    oidc: Option<Arc<oidc::Verifier>>,
    /// `[cluster]`: the workers that large queries go to
    cluster: Option<Arc<pintaildb_cluster::Cluster>>,
    /// whether the tasks of the server's own (fetching `[oidc]` keys) were started
    background: std::sync::Once,
    /// the quotas of `config.tenants` that hold sessions and queries, by database
    tenants: HashMap<String, TenantSlots>,
    /// the users who may log in: `config.users` until [`Server::reload_users`] takes others
    users: std::sync::RwLock<Arc<[config::User]>>,
    /// the failed logins of each client address, if `limits.max_failed_logins` refuses some
    lockout: Option<lockout::Lockout>,
}

/// A permit per session and per running query of one database, as many as its `[tenants]` quotas, and its storage
/// quota.
struct TenantSlots {
    connections: Option<Arc<Semaphore>>,
    queries: Option<Arc<Semaphore>>,
    storage: Option<Arc<quota::Quota>>,
}

/// A query's turn: one of `limits.max_running_queries`, and one of its database's, if it has a quota. It lets the
/// query run until it is dropped.
pub(crate) struct QueryPermit {
    _tenant: Option<OwnedSemaphorePermit>,
    _server: OwnedSemaphorePermit,
}

/// A database's limits: its `[tenants]` quotas, or `[limits]` where it has none.
struct DatabaseLimits<'a> {
    statement_timeout_ms: u64,
    memory_limit: Option<&'a str>,
    threads: Option<usize>,
}

/// What [`Server::shutdown`] did.
#[derive(Debug, Default)]
pub struct Shutdown {
    /// sessions still open when the grace period ended, whose connections were closed
    pub sessions_closed: usize,
    /// whether every interrupted query had ended before the databases were checkpointed
    pub queries_ended: bool,
    /// the databases checkpointed and closed
    pub databases: Vec<String>,
    /// the databases whose checkpoint failed, with the error
    pub errors: Vec<(String, String)>,
}

/// How long shutdown waits for interrupted queries to stop before it checkpoints anyway.
const QUERY_STOP_WAIT: Duration = Duration::from_secs(10);

impl Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("config", &self.config)
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

/// The settings a client may still change once the configuration is locked: those of its own session that
/// reach neither the server's files nor its resources.
const SESSION_SETTINGS: &[&str] = &[
    "default_order",
    "default_null_order",
    "errors_as_json",
    "search_path",
    "schema",
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Server {
    /// A server of `config`; fails when its TLS certificate or key can't be read, or its audit file opened.
    pub fn new(config: Config) -> Result<Arc<Self>, String> {
        let tls = config.tls.as_ref().map(tls::load).transpose()?;
        let audit = config
            .audit
            .as_ref()
            .map(audit::AuditLog::open)
            .transpose()?
            .map(Arc::new);
        let oidc = config.oidc.as_ref().map(oidc::Verifier::new).transpose()?.map(Arc::new);
        let cluster = config.cluster.as_ref().map(start_cluster).transpose()?;
        let semaphore = |permits: Option<usize>| permits.map(|permits| Arc::new(Semaphore::new(permits)));
        let tenants = config
            .tenants
            .iter()
            .map(|(name, tenant)| {
                let storage = tenant.max_database_size.as_ref().and_then(|size| {
                    let bytes = quota::parse_size(size)?;
                    Some(Arc::new(quota::Quota::new(name, bytes, size)))
                });
                let slots = TenantSlots {
                    connections: semaphore(tenant.max_connections),
                    queries: semaphore(tenant.max_running_queries),
                    storage,
                };
                (name.clone(), slots)
            })
            .collect();
        Ok(Arc::new(Self {
            tls,
            databases: Mutex::default(),
            runs: Arc::default(),
            connections: Arc::new(Semaphore::new(config.limits.max_connections)),
            queries: Arc::new(Semaphore::new(config.limits.max_running_queries)),
            metrics: Metrics::default(),
            started: Instant::now(),
            serving: AtomicBool::new(false),
            stopping: tokio::sync::watch::Sender::new(false),
            clients: Mutex::default(),
            flight_sessions: Mutex::default(),
            audit,
            oidc,
            cluster,
            background: std::sync::Once::new(),
            tenants,
            users: std::sync::RwLock::new(config.users.clone().into()),
            lockout: lockout::Lockout::new(
                config.limits.max_failed_logins,
                Duration::from_secs(config.limits.failed_login_window_secs),
            ),
            config,
        }))
    }

    /// User `name` of `[[users]]`, as the server has them now: those it started with, or those a reload took since.
    pub(crate) fn user(&self, name: &str) -> Option<config::User> {
        let users = self
            .users
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        users.iter().find(|user| user.name == name).cloned()
    }

    /// Takes the `[[users]]` of `config` (read again from its file) in place of the server's: logins from now on
    /// check the new ones, and a session whose user is gone, or may no longer open its database, ends at its next
    /// statement or call. Sessions of users still there go on, whatever their new password. The rest of `config` is
    /// not taken: it needs a restart. Says what changed; on an error the server keeps its users.
    pub fn reload_users(&self, config: &Config) -> Result<String, String> {
        let reload = self.take_users(config);
        if let Some(audit) = &self.audit {
            audit.users_reloaded(reload.as_ref().map_err(String::as_str));
        }
        reload.map(|reload| {
            format!(
                "{} users; added: {}; removed: {}; changed: {}",
                reload.users,
                list_or_none(&reload.added),
                list_or_none(&reload.removed),
                list_or_none(&reload.changed)
            )
        })
    }

    /// [`Server::reload_users`] without its report and audit line.
    fn take_users(&self, config: &Config) -> Result<UsersReload, String> {
        config.check()?;
        if config.users.is_empty() {
            return Err("no [[users]], so nobody could log in".into());
        }
        if self.oidc.is_none()
            && let Some(user) = config.users.iter().find(|user| !user.has_password())
        {
            return Err(format!(
                "user {:?} has no password, and the server started without [oidc]: a token login needs a restart",
                user.name
            ));
        }
        let mut users = self.users.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        let named = |list: &[config::User], name: &str| list.iter().find(|user| user.name == name).cloned();
        let mut reload = UsersReload {
            users: config.users.len(),
            ..UsersReload::default()
        };
        for user in &config.users {
            match named(&users, &user.name) {
                None => reload.added.push(user.name.clone()),
                Some(old) if old != *user => reload.changed.push(user.name.clone()),
                Some(_) => {}
            }
        }
        reload.removed = users
            .iter()
            .filter(|user| named(&config.users, &user.name).is_none())
            .map(|user| user.name.clone())
            .collect();
        *users = config.users.clone().into();
        Ok(reload)
    }

    /// Opens the audit file at its path again, if the server has one: after it was renamed to rotate it, lines go to a
    /// new file there. Says whether there was an audit log to reopen; on an error lines still go to the old file.
    pub fn reopen_audit(&self) -> Result<bool, String> {
        match &self.audit {
            Some(audit) => audit.reopen().map(|()| true),
            None => Ok(false),
        }
    }

    /// Whether logins from `address` are refused for now: it failed `limits.max_failed_logins` in the window.
    pub(crate) fn locked_out(&self, address: std::net::IpAddr) -> bool {
        self.lockout
            .as_ref()
            .is_some_and(|lockout| lockout.locked(address, Instant::now()))
    }

    /// Counts a failed login from `address`.
    pub(crate) fn login_failed(&self, address: std::net::IpAddr) {
        if let Some(lockout) = &self.lockout {
            lockout.failed(address, Instant::now());
        }
    }

    /// Whether a session of user `name` on `database` may go on: its user is in `[[users]]` and may still open the
    /// database, or, logged in by a token's `databases_claim` (`by_claim`), is still not in `[[users]]`.
    pub(crate) fn may_go_on(&self, name: &str, database: &str, by_claim: bool) -> bool {
        match self.user(name) {
            Some(user) => user.may_open(database),
            None => by_claim,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The workers of `[cluster]`, if the server has the section.
    pub fn cluster(&self) -> Option<&Arc<pintaildb_cluster::Cluster>> {
        self.cluster.as_ref()
    }

    /// Starts the server's own tasks, once, on the runtime that serves it: fetching the keys of `[oidc]
    /// jwks_uri`, and measuring the databases with a `max_database_size`.
    fn start_background(self: &Arc<Self>) {
        self.background.call_once(|| {
            if let Some(verifier) = &self.oidc {
                tokio::spawn(oidc::Verifier::refresh(Arc::downgrade(verifier)));
            }
            if self.quotas().next().is_some() {
                tokio::spawn(quota::measure_forever(Arc::downgrade(self)));
            }
        });
    }

    /// The user a token logs in: one of `[[users]]`, or, with `[oidc] databases_claim`, a user the configuration
    /// lacks, who may open the databases its token lists.
    fn token_user(&self, identity: &oidc::Identity) -> Option<config::User> {
        if let Some(user) = self.user(&identity.name) {
            return Some(user);
        }
        let databases = identity.databases.clone()?;
        Some(config::User {
            name: identity.name.clone(),
            salt: String::new(),
            salted_password: String::new(),
            databases,
        })
    }

    /// Whether a token may log in a user `[[users]]` lacks: with `[oidc] databases_claim`.
    fn takes_unlisted_token_users(&self) -> bool {
        self.oidc.is_some()
            && self
                .config
                .oidc
                .as_ref()
                .is_some_and(|oidc| oidc.databases_claim.is_some())
    }

    /// The storage quotas of the databases that have one.
    fn quotas(&self) -> impl Iterator<Item = &Arc<quota::Quota>> {
        self.tenants.values().filter_map(|slots| slots.storage.as_ref())
    }

    /// The storage quota of `database`, if it has one.
    fn quota_of(&self, database: &str) -> Option<Arc<quota::Quota>> {
        self.tenants.get(database).and_then(|slots| slots.storage.clone())
    }

    /// Database `name`, if it is open.
    fn open_database(&self, name: &str) -> Option<Arc<Database>> {
        lock(&self.databases).get(name).cloned()
    }

    /// The WAL file of database `name`, if it has a local file.
    fn wal_path(&self, name: &str) -> Option<std::path::PathBuf> {
        match self.config.database_entry(name) {
            Some(entry) if entry.is_remote() => None,
            Some(entry) => Some(format!("{}.wal", entry.path).into()),
            None => self
                .config
                .data_dir
                .as_ref()
                .map(|dir| dir.join(format!("{name}.db.wal"))),
        }
    }

    /// Writes a login, or a client refused, to the audit log if the server has one.
    #[allow(clippy::too_many_arguments)]
    fn audit_login(
        &self,
        protocol: &str,
        address: &str,
        user: Option<&str>,
        database: Option<&str>,
        session: Option<i32>,
        outcome: audit::Login,
        reason: Option<&str>,
    ) {
        if let Some(audit) = &self.audit {
            let attempt = audit::Attempt {
                protocol,
                address,
                user,
                database,
                session,
            };
            audit.login(&attempt, outcome, reason);
        }
    }

    /// Serves the clients `listener` accepts, until the task is dropped.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> std::io::Result<()> {
        self.start_background();
        /// `serving` is true while the loop runs, also when the task is dropped mid-way
        struct Serving<'a>(&'a AtomicBool);
        impl Drop for Serving<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Relaxed);
            }
        }
        let mut stopping = self.stopping.subscribe();
        if *stopping.borrow() {
            return Ok(());
        }
        self.serving.store(true, Ordering::Relaxed);
        let _serving = Serving(&self.serving);
        loop {
            // shutdown ends the loop, and the listener with it: new clients are refused
            let (socket, _) = tokio::select! {
                accepted = listener.accept() => accepted?,
                _ = stopping.wait_for(|stopping| *stopping) => return Ok(()),
            };
            self.metrics.connection();
            let handlers = Handlers::new(self.clone());
            let tls = self.tls.as_ref().map(|tls| tls.postgres.clone());
            let mut clients = lock(&self.clients);
            // forget the tasks of clients that have gone
            while clients.try_join_next().is_some() {}
            clients.spawn(async move {
                // a client that goes away is no error of the server
                let _ = pgwire::tokio::process_socket(socket, tls, handlers).await;
            });
        }
    }

    /// The database named `name`, opened once and shared by every session that uses it. Blocking: opening a file
    /// reads it.
    fn database(&self, name: &str) -> pintaildb::Result<Arc<Database>> {
        let mut databases = lock(&self.databases);
        if let Some(database) = databases.get(name) {
            return Ok(database.clone());
        }
        let remote_access = |path: &str| {
            self.config.remote_access(path, name).map_err(|error| {
                // the reason names a file of the server, which is not the client's to know
                tracing::error!(target: "pintaildb_server::object_store", database = %name, %error, "no credentials");
                pintaildb::Error::new(
                    pintaildb::ErrorKind::Io,
                    format!("database \"{name}\": the server cannot read its credentials; its log says why"),
                )
            })
        };
        let database = match (self.config.database_entry(name), &self.config.data_dir) {
            // its file is read with the server's `[s3]`, `[r2]`, `[gcs]` or `[azure]`, which no statement sees
            (Some(entry), _) if entry.is_remote() => {
                let mut access = remote_access(&entry.path)?;
                // its blocks are cached on disk from the start, the catalog's included
                access
                    .settings
                    .extend(self.config.remote_block_cache.iter().flat_map(|cache| cache.settings()));
                Database::open_remote_with(&entry.path, entry.read_only, access)?
            }
            (Some(entry), _) => Database::open(&entry.path, entry.read_only)?,
            (None, Some(dir)) => Database::open(dir.join(format!("{name}.db")), false)?,
            (None, None) => Database::open_in_memory()?,
        };
        // its users' statements have no credentials of their own, nor those of this machine; what `[[remote_files]]`
        // lists for the database is read with the server's
        database.refuse_client_credentials();
        for path in self.config.remote_files_of(name) {
            database.grant_remote_files(path, remote_access(path)?)?;
        }
        // Set by SQL, which gives the settings their types: `Database::set_startup_setting` stores text, which
        // `enable_external_access` doesn't read as false.
        let mut settings = vec![
            // Postgres clients cast now() and TIMESTAMPTZ columns to DATE ("the last 30 days"), which takes ICU. UTC is
            // what the server tells them (`SHOW timezone`); ICU would start with the zone of this computer.
            // ICU is always compiled in, whatever the features, so its LOAD reads no file and cannot fail.
            "LOAD icu".to_string(),
            "SET GLOBAL TimeZone = 'UTC'".to_string(),
        ];
        let limits = self.limits_of(name);
        if limits.statement_timeout_ms > 0 {
            settings.push(format!(
                "SET GLOBAL max_execution_time = {}",
                limits.statement_timeout_ms
            ));
        }
        if let Some(memory) = limits.memory_limit {
            // `Config::check` let only letters, digits, dots and spaces into it
            settings.push(format!("SET GLOBAL memory_limit = '{memory}'"));
        }
        if let Some(threads) = limits.threads {
            settings.push(format!("SET GLOBAL threads = {threads}"));
        }
        if !self.config.limits.allow_remote_paths {
            // statements open no remote file; the database's own file was opened above, and its handle reads on
            settings.push(
                "SET GLOBAL disabled_filesystems = 'HTTPFileSystem,S3FileSystem,\
                 AzureBlobStorageFileSystem,AzureDfsStorageFileSystem'"
                    .into(),
            );
        }
        if self.config.database_entry(name).is_some_and(|entry| entry.is_remote())
            && let Some(dir) = &self.config.data_dir
        {
            // a remote database spills next to the local ones, not in the server's working directory
            settings.push(format!(
                "SET GLOBAL temp_directory = '{}'",
                dir.join(format!("{name}.tmp"))
                    .display()
                    .to_string()
                    .replace('\'', "''")
            ));
        }
        // the disk cache its file opened with stays on for its queries, before external access is turned off
        if self.config.database_entry(name).is_some_and(|entry| entry.is_remote())
            && let Some(cache) = &self.config.remote_block_cache
        {
            for (setting, value) in cache.settings() {
                let value = value.try_to_string().unwrap_or_default().replace('\'', "''");
                settings.push(format!("SET GLOBAL {setting} = '{value}'"));
            }
        }
        if !self.config.external_access {
            // no file or URL but those of `[[remote_files]]`, and no SET that would allow one or lift a limit
            let allowed: Vec<String> = (self.config.remote_files_of(name))
                .map(|path| format!("'{}'", path.trim_end_matches('/').replace('\'', "''")))
                .collect();
            if !allowed.is_empty() {
                for setting in ["allowed_paths", "allowed_directories"] {
                    settings.push(format!("SET GLOBAL {setting} = [{}]", allowed.join(", ")));
                }
            }
            settings.push("SET GLOBAL enable_external_access = false".into());
            settings.push(format!(
                "SET GLOBAL allowed_configs = [{}]",
                SESSION_SETTINGS
                    .iter()
                    .map(|name| format!("'{name}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            settings.push("SET GLOBAL lock_configuration = true".into());
        }
        database.connect()?.query(&settings.join("; "))?;
        if let Some(cluster) = &self.cluster {
            database.set_workers(Some(cluster.clone()));
        }
        let database = Arc::new(database);
        databases.insert(name.to_string(), database.clone());
        Ok(database)
    }

    /// The limits of database `name`: its `[tenants]` quotas, or `[limits]` where it has none.
    fn limits_of(&self, name: &str) -> DatabaseLimits<'_> {
        let limits = &self.config.limits;
        let tenant = self.config.tenants.get(name);
        DatabaseLimits {
            statement_timeout_ms: tenant
                .and_then(|tenant| tenant.statement_timeout_ms)
                .unwrap_or(limits.statement_timeout_ms),
            memory_limit: tenant
                .and_then(|tenant| tenant.memory_limit.as_deref())
                .or(limits.memory_limit.as_deref()),
            threads: tenant.and_then(|tenant| tenant.threads).or(limits.threads),
        }
    }

    /// A session's place among those `database`'s quota allows: `Ok(None)` when it has no quota, `Err` when it is
    /// full.
    fn tenant_connection(&self, database: &str) -> Result<Option<OwnedSemaphorePermit>, ()> {
        match self.tenants.get(database).and_then(|slots| slots.connections.as_ref()) {
            None => Ok(None),
            Some(connections) => connections.clone().try_acquire_owned().map(Some).map_err(drop),
        }
    }

    /// Waits for a query of `database` to have its turn, at most `limits.queue_timeout_ms` in all: first among the
    /// database's own `max_running_queries`, if it has a quota, then among the server's, so a database at its quota
    /// holds none of the server's turns while it waits.
    async fn query_permit(&self, database: &str) -> PgWireResult<QueryPermit> {
        let wait = Duration::from_millis(self.config.limits.queue_timeout_ms);
        let tenant = self.tenants.get(database).and_then(|slots| slots.queries.clone());
        let queued = self.metrics.queued();
        let permits = tokio::time::timeout(wait, async {
            let tenant = match tenant {
                Some(queries) => Some(queries.acquire_owned().await.ok()?),
                None => None,
            };
            let server = self.queries.clone().acquire_owned().await.ok()?;
            Some(QueryPermit {
                _tenant: tenant,
                _server: server,
            })
        })
        .await;
        drop(queued);
        if let Ok(Some(permit)) = permits {
            return Ok(permit);
        }
        self.metrics.query(QueryOutcome::Rejected, None);
        let quota = match self
            .config
            .tenants
            .get(database)
            .and_then(|tenant| tenant.max_running_queries)
        {
            Some(quota) => format!("tenants.{database}.max_running_queries = {quota}, "),
            None => String::new(),
        };
        Err(encode::query_error(
            "53000",
            format!(
                "too many queries are running: waited {} ms for one to end ({quota}limits.max_running_queries = {})",
                wait.as_millis(),
                self.config.limits.max_running_queries
            ),
        ))
    }

    /// The server's counters.
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// Whether the server takes clients: `/readyz` of the HTTP listener. `Err` says why not.
    pub fn readiness(&self) -> Result<(), String> {
        if *self.stopping.borrow() {
            return Err("shutting down".into());
        }
        if !self.serving.load(Ordering::Relaxed) {
            return Err("not listening for clients".into());
        }
        if let Some(dir) = &self.config.data_dir
            && !dir.is_dir()
        {
            return Err(format!("data_dir {} is not a directory", dir.display()));
        }
        Ok(())
    }

    /// `/metrics` of the HTTP listener: the counters, and the gauges read now. It asks each open database for its
    /// memory, which blocks: [`Server::render_metrics_with`] takes memory read elsewhere.
    pub fn render_metrics(&self) -> String {
        self.render_metrics_with(self.database_memory())
    }

    /// [`Server::render_metrics`], with the memory of the databases given.
    pub fn render_metrics_with(&self, memory: Vec<metrics::DatabaseMemory>) -> String {
        let limits = &self.config.limits;
        // read before the gauges, which lock the databases again
        let mut remote: Vec<_> = lock(&self.databases)
            .iter()
            .map(|(name, database)| (name.clone(), database.remote_stats()))
            .collect();
        remote.sort_by(|a, b| a.0.cmp(&b.0));
        self.metrics.render(&metrics::Gauges {
            sessions: limits.max_connections - self.connections.available_permits(),
            max_connections: limits.max_connections,
            running: limits.max_running_queries - self.queries.available_permits(),
            max_running_queries: limits.max_running_queries,
            databases: lock(&self.databases).len(),
            uptime: self.started.elapsed(),
            memory,
            remote,
            cluster: self
                .cluster
                .as_ref()
                .map(|cluster| (cluster.worker_count(), cluster.fragments_sent())),
        })
    }

    /// The memory of each open database, by name, as its engine reports it to SQL. A database whose query fails is
    /// left out.
    pub fn database_memory(&self) -> Vec<metrics::DatabaseMemory> {
        let mut databases: Vec<(String, Arc<Database>)> = lock(&self.databases)
            .iter()
            .map(|(name, database)| (name.clone(), database.clone()))
            .collect();
        databases.sort_by(|a, b| a.0.cmp(&b.0));
        databases
            .into_iter()
            .filter_map(|(name, database)| {
                let result = database
                    .connect()
                    .and_then(|mut connection| {
                        connection.query(
                            "SELECT coalesce(sum(memory_usage_bytes), 0)::BIGINT, \
                             coalesce(sum(temporary_storage_bytes), 0)::BIGINT, current_setting('memory_limit') \
                             FROM pintaildb_memory()",
                        )
                    })
                    .ok()?;
                let number = |column| result.value(column, 0).as_i128().map_or(0, |n| n.max(0) as u64);
                let limit = result.value(2, 0).try_to_string().ok();
                Some(metrics::DatabaseMemory {
                    database: name,
                    used: number(0),
                    limit: limit.as_deref().and_then(metrics::parse_bytes),
                    temporary: number(1),
                })
            })
            .collect()
    }

    /// The client sessions open now.
    pub fn session_count(&self) -> usize {
        self.config.limits.max_connections - self.connections.available_permits()
    }

    /// Stops the server: [`Server::serve`] takes no more clients and `/readyz` says so. The sessions get `grace` to
    /// end on their own; then the queries still running are interrupted and the connections left are closed. Last,
    /// each database file is checkpointed, so it holds every committed change without its WAL, and closed.
    pub async fn shutdown(&self, grace: Duration) -> Shutdown {
        self.stopping.send_replace(true);
        for session in lock(&self.flight_sessions).values() {
            session.end(audit::Ended::Shutdown);
        }
        // Flight sessions are logins, not connections: those not running a query (which holds another reference) end
        // now, the others are interrupted with the Postgres sessions below
        lock(&self.flight_sessions).retain(|_, session| Arc::strong_count(session) > 1);
        let deadline = Instant::now() + grace;
        while self.session_count() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut report = Shutdown {
            sessions_closed: self.session_count(),
            ..Shutdown::default()
        };
        // the queries that run, those taken that have not started, and a backup
        self.runs.stop();
        drop(std::mem::take(&mut *lock(&self.flight_sessions)));
        // ending a connection's task drops its session; a query on a blocking thread stops at its next interrupt check
        let mut clients = std::mem::take(&mut *lock(&self.clients));
        clients.abort_all();
        while clients.join_next().await.is_some() {}
        let all = u32::try_from(self.config.limits.max_running_queries).unwrap_or(u32::MAX);
        report.queries_ended = matches!(
            tokio::time::timeout(QUERY_STOP_WAIT, self.queries.acquire_many(all)).await,
            Ok(Ok(_))
        );
        let databases: Vec<(String, Arc<Database>)> = lock(&self.databases).drain().collect();
        let in_files = self.config.data_dir.is_some() || !self.config.databases.is_empty();
        let checkpointed = tokio::task::spawn_blocking(move || {
            let mut names = Vec::new();
            let mut errors = Vec::new();
            for (name, database) in databases {
                // a database in memory, or a read-only one, has nothing to write
                let checkpoint = if in_files && database.path().is_some() && !database.is_read_only() {
                    database
                        .connect()
                        .and_then(|mut connection| connection.query("CHECKPOINT"))
                        .map(drop)
                } else {
                    Ok(())
                };
                match checkpoint {
                    Ok(_) => names.push(name),
                    Err(error) => errors.push((name, error.to_string())),
                }
                // the last reference: the database closes here
                drop(database);
            }
            (names, errors)
        })
        .await;
        match checkpointed {
            Ok((names, errors)) => {
                report.databases = names;
                report.errors = errors;
            }
            Err(error) => report.errors.push(("*".into(), error.to_string())),
        }
        report
    }
}

/// The cluster of `[cluster]`, listening for its workers.
fn start_cluster(config: &config::Cluster) -> Result<Arc<pintaildb_cluster::Cluster>, String> {
    let cluster = pintaildb_cluster::Cluster::listen(config.listen, &config.security()?)
        .map_err(|error| format!("[cluster]: {}", error.message))?;
    cluster.set_profile(Some(config.profile()));
    Ok(cluster)
}

/// The salt and SCRAM-SHA-256 salted password of `password`, as a `[[users]]` entry of the configuration holds them.
pub fn hash_password(password: &str) -> (Vec<u8>, Vec<u8>) {
    let mut salt = vec![0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt).expect("the system has randomness");
    let salted = gen_salted_password(password, &salt, config::SCRAM_ITERATIONS);
    (salt, salted)
}

/// What a reload of `[[users]]` changed: how many users there are now, and the names of those added, removed and
/// changed (a new password, or other databases).
#[derive(Debug, Default)]
pub(crate) struct UsersReload {
    users: usize,
    added: Vec<String>,
    removed: Vec<String>,
    changed: Vec<String>,
}

/// `names` apart by commas, or `none`.
fn list_or_none(names: &[String]) -> String {
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

/// The user a login names, if it may open the database it asks for: as Postgres, the user's name when it names none.
fn login_user(server: &Server, login: &LoginInfo, fail: impl Fn() -> PgWireError) -> PgWireResult<config::User> {
    let name = login.user().unwrap_or_default();
    let user = server.user(name).ok_or_else(&fail)?;
    may_open(&user, login)?;
    Ok(user)
}

/// Whether `user` may open the database `login` asks for.
fn may_open(user: &config::User, login: &LoginInfo) -> PgWireResult<()> {
    may_open_database(user, login.database().unwrap_or(&user.name))
}

/// Whether `user` may open `database`.
fn may_open_database(user: &config::User, database: &str) -> PgWireResult<()> {
    if !config::valid_database_name(database) {
        return Err(encode::server_error(
            "3D000",
            format!("database \"{database}\" is not a valid name"),
        ));
    }
    if !user.may_open(database) {
        return Err(encode::server_error(
            "42501",
            format!("permission denied for database \"{database}\""),
        ));
    }
    Ok(())
}

/// The users of the configuration, for SCRAM: a user may log in only to a database it is allowed to open.
#[derive(Debug)]
struct Users(Arc<Server>);

#[async_trait::async_trait]
impl AuthSource for Users {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<Password> {
        let name = login.user().unwrap_or_default();
        let fail = || encode::server_error("28P01", format!("password authentication failed for user \"{name}\""));
        let user = login_user(&self.0, login, fail)?;
        if !user.has_password() {
            return Err(fail());
        }
        let salt = config::from_hex(&user.salt).ok_or_else(fail)?;
        let salted = config::from_hex(&user.salted_password).ok_or_else(fail)?;
        Ok(Password::new(Some(salt), salted))
    }
}

/// The user `token` logs in as user `name` of a Postgres login, and its identity; refused (`28P01`, saying why) when
/// the token isn't taken or is another user's.
async fn check_token(
    server: &Server,
    verifier: &oidc::Verifier,
    token: &str,
    name: &str,
) -> PgWireResult<(oidc::Identity, config::User)> {
    let refused = |reason: &str| {
        encode::server_error(
            "28P01",
            format!("token authentication failed for user \"{name}\": {reason}"),
        )
    };
    let identity = verifier
        .identity_waiting(token)
        .await
        .map_err(|reason| refused(&reason))?;
    if identity.name != name {
        return Err(refused(&format!("the token is {:?}'s", identity.name)));
    }
    let user = server.token_user(&identity).ok_or_else(|| refused("no such user"))?;
    Ok((identity, user))
}

/// The `OAUTHBEARER` logins of `[oidc] postgres_auth = "oauthbearer"` (PostgreSQL 18's `oauth` method): pgwire runs
/// the SASL exchange (a client without a token is told the issuer, gets one there, and connects again), and this
/// checks the token the client sends, as [`Tokens`] checks one sent as a password.
#[derive(Debug)]
struct BearerTokens {
    server: Arc<Server>,
    /// the database the connection's startup message asks for (the user's name when it names none)
    database: Arc<Mutex<String>>,
    /// when the connection's session ends: when its token stops being taken (seconds since the Unix epoch)
    expires: Arc<std::sync::atomic::AtomicU64>,
    /// set when the token logs in a user `[[users]]` lacks, by its `databases_claim`
    by_claim: Arc<AtomicBool>,
    /// set once a token was checked: a login that fails before has sent none, as a client's first, discovery round
    /// does (it asks where to get a token), and is no failed login
    checked: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl OauthValidator for BearerTokens {
    async fn validate(
        &self,
        token: &str,
        username: &str,
        _issuer: &str,
        _scopes: &str,
    ) -> PgWireResult<ValidatorModuleResult> {
        self.checked.store(true, Ordering::Relaxed);
        let Some(verifier) = &self.server.oidc else {
            return Err(encode::server_error("28P01", "the server takes no tokens"));
        };
        let (identity, user) = check_token(&self.server, verifier, token, username).await?;
        let listed = self.server.user(username).is_some();
        let database = lock(&self.database).clone();
        may_open_database(&user, &database)?;
        self.expires.store(identity.expires.max(1), Ordering::Relaxed);
        self.by_claim.store(!listed, Ordering::Relaxed);
        Ok(ValidatorModuleResult {
            authorized: true,
            authn_id: Some(identity.name),
            metadata: None,
        })
    }
}

/// The token logins of `[oidc]` over the Postgres protocol, for a user without a password: the client sends its JWT
/// as its password (cleartext, inside TLS), and the token's claim must name the user it logs in as.
#[derive(Debug)]
struct Tokens {
    server: Arc<Server>,
    /// when the connection's session ends: when its token stops being taken (seconds since the Unix epoch)
    expires: Arc<std::sync::atomic::AtomicU64>,
    /// set when the token logs in a user `[[users]]` lacks, by its `databases_claim`
    by_claim: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl AuthSource for Tokens {
    async fn get_password(&self, _login: &LoginInfo) -> PgWireResult<Password> {
        Err(encode::server_error("28P01", "this user logs in with a token"))
    }

    async fn verify_password(&self, login: &LoginInfo, presented: &[u8]) -> PgWireResult<Option<()>> {
        let name = login.user().unwrap_or_default();
        let refused = |reason: &str| {
            encode::server_error(
                "28P01",
                format!("token authentication failed for user \"{name}\": {reason}"),
            )
        };
        let verifier = self
            .server
            .oidc
            .as_ref()
            .ok_or_else(|| refused("the server takes no tokens"))?;
        let token = std::str::from_utf8(presented).map_err(|_| refused("not a JWT"))?;
        let (identity, user) = check_token(&self.server, verifier, token.trim(), name).await?;
        let listed = self.server.user(name).is_some();
        may_open(&user, login)?;
        self.expires.store(identity.expires.max(1), Ordering::Relaxed);
        self.by_claim.store(!listed, Ordering::Relaxed);
        Ok(None)
    }
}

/// The handlers of one client socket: pgwire asks for them per connection, so each socket gets its own session.
struct Handlers {
    server: Arc<Server>,
    session: Arc<session::Session>,
}

impl Handlers {
    fn new(server: Arc<Server>) -> Self {
        Self {
            session: session::with_parser(session::Session::new(server.clone())),
            server,
        }
    }
}

impl PgWireServerHandlers for Handlers {
    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        self.session.clone()
    }

    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        self.session.clone()
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        let mut parameters = DefaultServerParameterProvider::default();
        // clients parse this as a Postgres version; what PintailDB is goes after it
        parameters.server_version = format!("{} (PintailDB {})", compat::POSTGRES_VERSION, env!("CARGO_PKG_VERSION"));
        parameters.scram_iterations = config::SCRAM_ITERATIONS;
        let mut scram = ScramAuth::new(Arc::new(Users(self.server.clone())));
        scram.set_iterations(config::SCRAM_ITERATIONS);
        if let Some(tls::ServerTls { certificates, .. }) = &self.server.tls {
            // SCRAM-SHA-256-PLUS: the password exchange is bound to this TLS session. The certificate was read
            // once already, so this can't fail on it; without binding, plain SCRAM still works.
            let _ = scram.configure_certificate(certificates);
        }
        let parameters = Arc::new(parameters);
        let oauth_database = Arc::new(Mutex::new(String::new()));
        let oauth_checked = Arc::new(AtomicBool::new(false));
        let oauth = self
            .server
            .config
            .oidc
            .as_ref()
            .filter(|oidc| oidc.postgres_auth == config::PostgresAuth::Oauthbearer)
            .map(|oidc| {
                let validator = BearerTokens {
                    server: self.server.clone(),
                    database: oauth_database.clone(),
                    expires: self.session.token_expiry(),
                    by_claim: self.session.by_claim(),
                    checked: oauth_checked.clone(),
                };
                let oauth = Oauth::new(oidc.issuer.clone(), oidc.scope.clone(), Arc::new(validator));
                SASLAuthStartupHandler::new(parameters.clone()).with_oauth(oauth)
            });
        Arc::new(Startup {
            server: self.server.clone(),
            session: self.session.clone(),
            sasl: SASLAuthStartupHandler::new(parameters.clone()).with_scram(scram),
            token: CleartextPasswordAuthStartupHandler::new(
                Tokens {
                    server: self.server.clone(),
                    expires: self.session.token_expiry(),
                    by_claim: self.session.by_claim(),
                },
                parameters,
            ),
            by_token: AtomicBool::new(false),
            oauth,
            oauth_database,
            oauth_checked,
        })
    }

    fn cancel_handler(&self) -> Arc<impl CancelHandler> {
        Arc::new(Cancels(self.server.clone()))
    }

    fn error_handler(&self) -> Arc<impl ErrorHandler> {
        Arc::new(pgwire::api::NoopHandler)
    }
}

/// Login: refuses a client without TLS unless `plaintext` allows one, and one past `limits.max_connections`, then
/// SCRAM.
struct Startup {
    server: Arc<Server>,
    session: Arc<session::Session>,
    sasl: SASLAuthStartupHandler<DefaultServerParameterProvider>,
    /// the login of users without a password, with a JWT (`[oidc]`)
    token: CleartextPasswordAuthStartupHandler<Tokens, Arc<DefaultServerParameterProvider>>,
    /// whether this connection's user logs in with a token: chosen at its startup message, from the user it names
    by_token: AtomicBool,
    /// the `OAUTHBEARER` login of token users, in place of `token`, with `[oidc] postgres_auth = "oauthbearer"`
    oauth: Option<SASLAuthStartupHandler<DefaultServerParameterProvider>>,
    /// the database the startup message asks for, for the `OAUTHBEARER` login to check
    oauth_database: Arc<Mutex<String>>,
    /// whether the `OAUTHBEARER` login checked a token, which a discovery round doesn't send
    oauth_checked: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl StartupHandler for Startup {
    async fn on_startup<C>(&self, client: &mut C, message: PgWireFrontendMessage) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let address = client.socket_addr();
        if let PgWireFrontendMessage::Startup(startup) = &message {
            if !client.is_secure() && !self.server.config.plaintext {
                self.server.metrics.refused(Refusal::NoTls);
                tracing::warn!(target: "pintaildb_server::login", client = %address, "client refused: no TLS");
                let client = address.to_string();
                self.server
                    .audit_login("postgres", &client, None, None, None, Login::Refused, Some("no TLS"));
                return Err(encode::server_error(
                    "28000",
                    "this server takes only connections with TLS (sslmode=require)",
                ));
            }
            if self.server.locked_out(address.ip()) {
                self.server.metrics.refused(Refusal::FailedLogins);
                tracing::warn!(target: "pintaildb_server::login", client = %address, "client refused: too many failed logins");
                let reason = Some("too many failed logins");
                let user = startup.parameters.get("user").map(String::as_str);
                self.server.audit_login(
                    "postgres",
                    &address.to_string(),
                    user,
                    None,
                    None,
                    Login::Refused,
                    reason,
                );
                return Err(encode::server_error(
                    "28000",
                    "too many failed logins from this address: try again later",
                ));
            }
            let permit = self.server.connections.clone().try_acquire_owned().map_err(|_| {
                self.server.metrics.refused(Refusal::TooMany);
                tracing::warn!(
                    target: "pintaildb_server::login",
                    client = %address, "client refused: max_connections reached"
                );
                let reason = Some("max_connections reached");
                self.server.audit_login(
                    "postgres",
                    &address.to_string(),
                    None,
                    None,
                    None,
                    Login::Refused,
                    reason,
                );
                encode::server_error("53300", "sorry, too many clients already")
            })?;
            self.session.hold_connection(permit);
            // a user without a password logs in with a token, sent as its password
            let user = startup.parameters.get("user").map(String::as_str);
            let by_token = self.server.oidc.is_some()
                && user.is_some_and(|name| match self.server.user(name) {
                    Some(user) => !user.has_password(),
                    // a user the configuration lacks may still come with a token that lists its databases
                    None => self.server.takes_unlisted_token_users(),
                });
            self.by_token.store(by_token, Ordering::Relaxed);
            // the database's own quota, if it has one: as Postgres, the database is the user's name when not given
            let database = startup
                .parameters
                .get("database")
                .map(String::as_str)
                .or(user)
                .unwrap_or("");
            *lock(&self.oauth_database) = database.to_string();
            match self.server.tenant_connection(database) {
                Ok(Some(permit)) => self.session.hold_connection(permit),
                Ok(None) => {}
                Err(()) => {
                    self.server.metrics.refused(Refusal::TooMany);
                    tracing::warn!(
                        target: "pintaildb_server::login",
                        client = %address, database, "client refused: the database's max_connections reached"
                    );
                    let reason = Some("the database's max_connections reached");
                    let client = address.to_string();
                    self.server
                        .audit_login("postgres", &client, user, Some(database), None, Login::Refused, reason);
                    return Err(encode::server_error(
                        "53300",
                        format!("sorry, too many clients already for database \"{database}\""),
                    ));
                }
            }
        }
        // an unknown user, a database the user may not open, or a wrong password
        let was_ready = matches!(client.state(), PgWireConnectionState::ReadyForQuery);
        let by_token = self.by_token.load(Ordering::Relaxed);
        let result = if by_token && let Some(oauth) = &self.oauth {
            oauth.on_startup(client, message).await
        } else if by_token {
            self.token.on_startup(client, message).await
        } else {
            self.sasl.on_startup(client, message).await
        };
        let metadata = client.metadata();
        let user = metadata.get("user").map(String::as_str);
        let database = metadata.get("database").map(String::as_str).or(user);
        let client_address = address.to_string();
        match &result {
            // an OAUTHBEARER client without a token asked where to get one: it connects again with one
            Err(_) if by_token && self.oauth.is_some() && !self.oauth_checked.load(Ordering::Relaxed) => {
                tracing::debug!(
                    target: "pintaildb_server::login",
                    client = %address, user = user.unwrap_or(""), "OAUTHBEARER discovery: told the client the issuer"
                );
            }
            Err(error) => {
                tracing::warn!(
                    target: "pintaildb_server::login",
                    client = %address,
                    user = user.unwrap_or(""),
                    database = metadata.get("database").map_or("", String::as_str),
                    reason = %error,
                    "login failed"
                );
                self.server.login_failed(address.ip());
                let reason = error.to_string();
                self.server.audit_login(
                    "postgres",
                    &client_address,
                    user,
                    database,
                    None,
                    Login::Failed,
                    Some(&reason),
                );
            }
            // the last step of the login: the password was right
            Ok(()) if !was_ready && matches!(client.state(), PgWireConnectionState::ReadyForQuery) => {
                let session = Some(client.pid_and_secret_key().0);
                self.server
                    .audit_login("postgres", &client_address, user, database, session, Login::Ok, None);
            }
            Ok(()) => {}
        }
        result
    }
}

struct Cancels(Arc<Server>);

#[async_trait::async_trait]
impl CancelHandler for Cancels {
    async fn on_cancel_request(&self, request: CancelRequest) {
        self.0
            .runs
            .cancel(&(request.pid, request.secret_key.to_bytes().to_vec()));
    }
}
