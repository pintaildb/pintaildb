// Ported from cpp-baseline/src/main/{database,client_context,materialized_query_result}.cpp
// @ rust-port-baseline
//
//! Databases and client contexts (the C++ baseline's `src/main`): running SQL text statement by statement through the
//! parser, binder, planner and executor.

#[cfg(test)]
mod ahead_tests;
mod client_credentials;
mod dml_cte;
pub(crate) mod explain;
mod text_tree_renderer;
#[cfg(test)]
mod transaction_ahead_tests;
mod triggers;

mod export;
mod external_resources;
mod logging;
pub mod open_files;
mod other_databases;
mod remote_grants;
mod secret;
mod session;
pub mod settings;
mod statement_lock;
mod statement_type;
pub use session::{OpenTransaction, SessionState, SessionWatch, TemporaryEntry};
pub use statement_type::{StatementProperties, StatementReturnType, StatementType};
mod settings_table;
mod tpc;
mod user_pragma;

use parking_lot::{Mutex, RwLock};
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::serializer::StorageVersion;
use pintaildb_common::sort_key::OrderType;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::catalog::{
    Catalog, DEFAULT_CATALOG, Fork, IndexCatalogEntry, OnCreateConflict, SchemaCatalogEntry, SequenceData, SessionTemp,
    TEMP_SCHEMA, TableOrView, macro_type_name, missing_entry,
};
use pintaildb_core::catalog::{DatabaseList, DatabaseListing};
use pintaildb_core::execution::alter::{execute_alter, execute_create_index};
use pintaildb_core::execution::expression_executor::evaluate_scalar;
use pintaildb_core::execution::physical::PhysicalResultCollector;
pub use pintaildb_core::execution::result_collection::ResultCollection;
use pintaildb_core::execution::result_stream::{ResultSender, StreamItem, result_stream};
use pintaildb_core::execution::{create_plan, execute_plan_with};
use pintaildb_core::optimizer::join_order::estimate_plan;
use pintaildb_core::optimizer::{OptimizerOptions, optimize};
use pintaildb_core::planner::binder::{
    BindOptions, Binder, DefaultNullOrder, ParameterValues, bind_constant_expression, schema_of,
};
use pintaildb_core::planner::binder::{SessionValues, ShowBehavior, enum_type_from, is_builtin_type};
use pintaildb_core::planner::column_binding_resolver::resolve_column_bindings;
use pintaildb_core::planner::statement_names::for_each_table_name;
use pintaildb_core::stack;
use pintaildb_core::storage;
use pintaildb_core::storage::buffer_manager::BufferManager;
use pintaildb_core::storage::log_writer::WriteAheadLog;
use pintaildb_parser::ParserOptions;
use pintaildb_parser::ast::{
    AlterInfo, AlterKind, CreateInfo, CreateKind, CreateTypeKind, DropInfo, ExplainType, Expr, ExprKind, LiteralKind,
    OnCreateConflict as AstConflict, PragmaInfo, QualifiedName, Statement, sql_quoted_identifier,
};
use pintaildb_parser::ast::{TransactionModifier, TransactionType};
use settings::SettingValues;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

/// The variable that makes every connection send its fragments to workers in this process (`PINTAILDB_WORKERS=N`).
pub const WORKERS_VARIABLE: &str = "PINTAILDB_WORKERS";
use std::sync::atomic::{AtomicU64, Ordering};

/// `TableDescription`: a table and its columns, as [`ClientContext::table_info`] finds them.
#[derive(Debug, Clone)]
pub struct TableDescription {
    /// where the table is: its catalog, schema and name
    pub catalog: String,
    pub schema: String,
    pub table: String,
    /// its columns as a query sees them (`ColumnList::Logical`), generated ones too
    pub columns: Vec<TableDescriptionColumn>,
}

/// A column of a [`TableDescription`] (`ColumnDefinition`).
#[derive(Debug, Clone)]
pub struct TableDescriptionColumn {
    pub name: String,
    pub ty: LogicalType,
    /// `ColumnDefinition::HasDefaultValue`
    pub has_default: bool,
}

/// A database (`DatabaseInstance`): its catalog, its global settings and, with Phase 9, its
/// storage.
#[derive(Debug)]
pub struct DatabaseInstance {
    pub catalog: Arc<Catalog>,
    /// Shared with the databases that are attached to this one.
    settings: Arc<RwLock<SettingValues>>,
    transactions: Mutex<OpenTransactions>,
    /// `ConnectionManager::GetConnectionCount`: the connections made to this database that are open
    connections: AtomicU64,
    /// held to read while a SELECT, SET or RESET runs (a SELECT whose result is streamed: until its reader has read it
    /// all, or somebody waits for it), and to write while anything else does
    statements: statement_lock::StatementLock,
    /// for tests: see [`Self::pause_before_log`]
    pause_before_log: AtomicU64,
    /// Set when this database came from a file that takes no writes.
    file_access: Option<FileAccess>,
    /// Whether the file had indexes whose keys could not be bound as it was opened ([`Self::unbound_indexes`]).
    has_unbound_indexes: AtomicBool,
    /// The file of this database, if it has one that checkpoints go to.
    file: Option<DatabaseFile>,
    /// Whether anything changed since the last checkpoint.
    changed: AtomicBool,
    /// `PRAGMA disable_checkpoint_on_shutdown` leaves it to the log.
    checkpoint_on_shutdown: AtomicBool,
    /// `ValidChecker`: why this database takes nothing more until it is opened again.
    invalid: Mutex<Option<String>>,
    /// `WriteAheadLog::sync_failed`: pages may be gone, so the log can't be trusted until reopened.
    log_sync_failed: AtomicBool,
    /// How `USE` and qualified names call this database.
    name: String,
    /// What `ATTACH` added to this database, which connections go to with `USE` or by name.
    attached: RwLock<BTreeMap<String, Arc<DatabaseInstance>>>,
    /// the workers that the connections made from now on send their fragments to
    workers: RwLock<Option<Arc<dyn pintaildb_core::execution::exchange::workers::Workers>>>,
    /// `PINTAILDB_WORKERS`: the workers in this process that every connection's fragments run on, made once
    env_workers: std::sync::OnceLock<Option<Arc<dyn pintaildb_core::execution::exchange::workers::Workers>>>,
    /// tells this database from all others the process has had
    number: u64,
    /// `DETACH` of the database the connections were made to (`DatabaseManager::DetachDatabase` of the
    /// default one): it is gone by name, and only keeps what is attached
    detached: AtomicBool,
    /// set once it was detached and closed: its file may be somebody else's
    closed: AtomicBool,
    /// `DatabaseInstance::GetLogManager`
    log_manager: pintaildb_core::logging::SharedLogManager,
    /// see [`DatabaseInstance::take_warnings`]
    warnings: Mutex<Vec<String>>,
    /// `DBConfig::secret_manager`: the secrets and their storages
    secrets: secret::SecretManager,
    /// What its connections may read with rights that are not theirs ([`DatabaseInstance::grant_remote_files`]), the
    /// longest scope first.
    remote_grants: RwLock<Vec<Arc<remote_grants::Grant>>>,
    /// `DatabaseInstance::GetFileSystem`: the file systems its statements read and write through
    file_system: Arc<pintaildb_common::file_system::VirtualFileSystem>,
    /// `HTTPFileSystem::global_metadata_cache`: what the remote file systems learned of files, kept across queries
    /// while `enable_http_metadata_cache` is set
    http_metadata_cache: Arc<pintaildb_common::file_system::MetadataCache>,
    /// `BufferManager::GetBufferPool`: the memory that `memory_limit` bounds, of all its connections and of
    /// the databases attached to it, which share it
    buffer_pool: Arc<storage::buffer_pool::BufferPool>,
    /// `ExternalResourceTypeRegistry` and `ExternalResourcesManager`
    external_resources: external_resources::ExternalResources,
    /// `DatabaseManager::GetNewQueryNumber`: the queries so far
    query_number: AtomicU64,
    /// `global_transaction_id`: the transactions so far, an auto-commit statement being one
    transaction_number: AtomicU64,
    /// `AttachVisibility::HIDDEN`: the listings of databases and of what is in them leave it out, while names still
    /// reach it
    hidden: bool,
    /// the options of its ATTACH that went to its storage, by name, as given
    attach_options: Vec<(String, String)>,
    /// the functions the client registered (`pintaildb_register_scalar_function`, ...), which the C++ baseline keeps in its
    /// system catalog
    user_functions: Arc<pintaildb_core::function::udf::UserFunctions>,
    /// `DBConfig::replacement_scans`: those the client registered on the database, which every connection to it
    /// consults after its own
    replacement_scans: RwLock<pintaildb_core::planner::binder::ReplacementScans>,
    /// the extension files `LOAD` loaded into it, in order
    loaded_extensions: Mutex<Vec<pintaildb_ext_host::LoadedExtension>>,
    /// what the rows of its tables in memory take of `memory_limit` (IN_MEMORY_TABLE), as of the last statement
    table_memory: Mutex<Option<storage::buffer_pool::Offloadable>>,
    /// `AttachedDatabase::stored_database_path`: its file, which nobody else in this process can open until this goes. It
    /// drops after [`Self::file`], and so after the checkpoint at the end.
    open_file: Mutex<Option<open_files::OpenFile>>,
    /// `DBConfig::db_cache_entry`: what a cache of open databases gave it to hold, which goes only once the database
    /// has gone, its checkpoint at the end included (the last field, so the last to drop)
    cache_entry: Mutex<Option<Arc<dyn std::any::Any + Send + Sync>>>,
}

/// A result of these rows.
fn listing(names: Vec<String>, types: Vec<LogicalType>, rows: &[Vec<Value>]) -> Result<MaterializedQueryResult> {
    let mut collection = ColumnDataCollection::new(types.clone());
    for rows in rows.chunks(pintaildb_common::STANDARD_VECTOR_SIZE) {
        let mut chunk = pintaildb_common::vector::DataChunk::new(&types);
        for row in rows {
            chunk.append_row(row)?;
        }
        collection.append(&chunk);
    }
    Ok(MaterializedQueryResult {
        memory: None,
        names,
        types,
        collection: collection.into(),
    })
}

/// The file stays as it is, so that nothing more is lost, and no checkpoint writes the tables without the rows.
const SKIP_NEEDS_READ_ONLY: &str = "SKIP_DAMAGED_ROWS leaves out rows that can't be read, so it needs READ_ONLY";

/// A checkpoint of what may be wrong would give it a right checksum.
const IGNORE_NEEDS_READ_ONLY: &str =
    "IGNORE_METADATA_CHECKSUMS reads metadata that may be damaged, so it needs READ_ONLY";

/// A SQLite database is only read.
const SQLITE_READ_ONLY: &str = "SQLite databases can only be read. Attach it without READ_WRITE";

/// What `ATTACH` can say of a file.
#[derive(Debug, Default)]
pub struct AttachOptions {
    pub read_only: bool,
    /// `TYPE pintaildb` or a `pintaildb:` prefix: a C++ baseline database, whatever the file looks like
    pub pintaildb_type: bool,
    /// `TYPE sqlite` or a `sqlite:` prefix: a SQLite database. Without it, a local file is one by its first bytes.
    pub sqlite_type: bool,
    /// `ALL_VARCHAR`: every column of a SQLite database is read as text
    pub all_varchar: bool,
    pub block_size: Option<u64>,
    pub row_group_size: Option<u64>,
    /// `STORAGE_VERSION`, as given and as known
    pub storage_version: Option<(String, pintaildb_common::serializer::StorageVersion)>,
    /// `RecoveryMode::NO_WAL_WRITES`: commits don't go into the log, so only checkpoints keep them.
    pub no_wal_writes: bool,
    /// `vacuum_rebuild_indexes`: what this database has rather than the setting
    pub vacuum_rebuild_indexes: Option<u64>,
    /// Those of the database that it is attached to, as a log is replayed with them.
    settings: Option<Arc<RwLock<SettingValues>>>,
    /// Whoever opens it sets what writes appends ahead, once it is done changing it.
    no_write_ahead: bool,
    /// `DEFAULT_TABLE`, by its schema (if given) and name
    pub default_table: Option<(Option<String>, String)>,
    /// `SKIP_DAMAGED_ROWS`: the rows that can't be read are left out of the tables, of a file that is only read
    pub skip_damaged_rows: bool,
    /// `IGNORE_METADATA_CHECKSUMS`: metadata blocks are read although their checksum is wrong, of a file that is only read
    pub ignore_metadata_checksums: bool,
    /// `HIDDEN`
    pub hidden: bool,
    /// `StorageOptions`: the options that go to the storage, by name, as given (`AttachOptions::options`)
    pub listed: Vec<(String, String)>,
    /// `ENCRYPTION_KEY` and what goes with it
    pub encryption: Option<storage::encryption::EncryptionRequest>,
    /// The memory of the database it is attached to, which it takes from too.
    buffer_pool: Option<Arc<storage::buffer_pool::BufferPool>>,
    /// The file system a database opened on its own (not attached) reads its file with, which becomes its own.
    file_system: Option<Arc<pintaildb_common::file_system::VirtualFileSystem>>,
    /// What the database is called in errors about its file being open, if not by the file's name.
    opened_as: Option<&'static str>,
    /// The file, where whoever opens it has taken it already.
    taken: Mutex<Option<open_files::OpenFile>>,
}

/// `StorageOptions::SetEncryptionVersion`: the encryption version a new file gets. Version 1 needs v1.5.0, so an
/// explicit older storage version takes version 0, unless version 1 was asked for; encryption needs v1.4.0.
fn encryption_version_for(
    storage_version: Option<&(String, StorageVersion)>,
    asked: Option<storage::encryption::Version>,
) -> Result<storage::encryption::Version> {
    use storage::encryption::Version;
    if let Some((given, version)) = storage_version {
        if *version < StorageVersion::V1_4_0 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Explicit provided STORAGE_VERSION (\"{given}\") and ENCRYPTION_KEY (storage >= v1.4.0) are not \
                     compatible"
                ),
            ));
        }
        if *version < StorageVersion::V1_5_0 && asked != Some(Version::V0) {
            if asked == Some(Version::V1) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "Explicit provided STORAGE_VERSION (\"{given}\") is not compatible with \
                         'debug_encryption_version = v1' (storage >= v1.5.0)"
                    ),
                ));
            }
            return Ok(Version::V0);
        }
    }
    Ok(asked.unwrap_or(Version::V1))
}

impl AttachOptions {
    /// Whether the file at `path` is to be read as a SQLite database.
    fn is_sqlite(&self, path: &Path) -> bool {
        self.sqlite_type || cfg!(feature = "sqlite") && !self.pintaildb_type && storage::is_sqlite_file(path)
    }
}

/// `BooleanValue::Get(DefaultCastAs(BOOLEAN))` of an ATTACH option: one without a value is true.
fn attach_bool(value: &pintaildb_parser::ast::Literal) -> Result<bool> {
    if value.text.is_empty() {
        return Ok(true);
    }
    pintaildb_core::function::cast::try_cast_string_to_bool(value.text.as_bytes()).ok_or_else(|| {
        Error::new(
            ErrorKind::Conversion,
            format!("Could not convert string '{}' to BOOL", value.text),
        )
    })
}

/// `OptimisticDataWriter` of a database in a file: row groups of appends go to blocks of their own, as the settings say.
#[derive(Debug)]
struct FileAheadWriter {
    db: std::sync::Weak<DatabaseInstance>,
}

impl pintaildb_core::catalog::AheadWriter for FileAheadWriter {
    fn write(
        &self,
        table: &pintaildb_core::catalog::TableCatalogEntry,
        rows: &pintaildb_common::column_data::ColumnDataCollection,
        first: usize,
        first_id: u64,
        final_flush: bool,
    ) -> Result<Vec<storage::writer::WrittenGroup>> {
        let Some(db) = self.db.upgrade() else {
            return Ok(Vec::new());
        };
        db.write_ahead(table, rows, first, first_id, final_flush)
    }

    fn encode(
        &self,
        table: &pintaildb_core::catalog::TableCatalogEntry,
        rows: pintaildb_common::column_data::ColumnDataCollection,
    ) -> Result<Option<storage::writer::EncodingJob>> {
        match self.db.upgrade() {
            Some(db) if db.writes_ahead(table)? => Ok(Some(storage::writer::EncodingJob::of_rows(rows, table))),
            _ => Ok(None),
        }
    }

    fn run(
        &self,
        table: &pintaildb_core::catalog::TableCatalogEntry,
        job: &storage::writer::EncodingJob,
        threads: usize,
    ) -> Result<()> {
        match self.db.upgrade() {
            Some(db) => db.run_encoding(table, job, threads),
            None => Ok(()),
        }
    }

    fn place(
        &self,
        table: &pintaildb_core::catalog::TableCatalogEntry,
        encoded: storage::writer::EncodedAhead,
        first_id: u64,
    ) -> Result<Vec<storage::writer::WrittenGroup>> {
        let Some(db) = self.db.upgrade() else {
            return Ok(Vec::new());
        };
        db.place_ahead(table, encoded, first_id)
    }
}

/// What a checkpoint writes a file with, from the settings: `CheckpointOptions` borrow from it.
struct CheckpointSettings {
    vacuum_rebuild_indexes: u64,
    metadata_reuse: bool,
    force_column_metadata_reuse: bool,
    /// `enable_optimistic_write`
    optimistic_write: bool,
    variant_minimum_shredding_size: i64,
    force_variant_shredding: Option<LogicalType>,
    zstd_min_string_length: usize,
    storage_version: pintaildb_common::serializer::StorageVersion,
    keep_free_blocks: bool,
    force: String,
    /// `disabled_compression_methods`, in lower case
    disabled_compression: Vec<String>,
    bitpacking_mode: String,
    row_group_size: u64,
    vacuum_tasks: usize,
}

impl CheckpointSettings {
    fn options<'a>(&'a self, abort: &'a str) -> storage::writer::CheckpointOptions<'a> {
        storage::writer::CheckpointOptions {
            vacuum_rebuild_indexes: self.vacuum_rebuild_indexes,
            metadata_reuse: self.metadata_reuse,
            force_column_metadata_reuse: self.force_column_metadata_reuse,
            variant_minimum_shredding_size: self.variant_minimum_shredding_size,
            force_variant_shredding: self.force_variant_shredding.as_ref(),
            zstd_min_string_length: self.zstd_min_string_length,
            storage_version: self.storage_version,
            keep_free_blocks: self.keep_free_blocks,
            force_compression: &self.force,
            disabled_compression: &self.disabled_compression,
            bitpacking_mode: &self.bitpacking_mode,
            row_group_size: self.row_group_size,
            vacuum_tasks: self.vacuum_tasks,
            abort,
        }
    }
}

/// Where a checkpoint goes, and the log of what happened since the last one.
#[derive(Debug)]
struct DatabaseFile {
    path: PathBuf,
    name: String,
    buffer: Arc<BufferManager>,
    log: Mutex<WriteAheadLog>,
    /// What this attachment asked for: a file doesn't say.
    row_group_size: u64,
    /// `StorageManager::GetStorageVersion`: what checkpoints write
    storage_version: pintaildb_common::serializer::StorageVersion,
    /// `RecoveryMode::NO_WAL_WRITES`
    no_wal_writes: bool,
    /// `AttachedDatabase::vacuum_rebuild_threshold`
    vacuum_rebuild_indexes: Option<u64>,
}

/// Why a database that came from a file takes no writes.
#[derive(Debug)]
enum FileAccess {
    /// It was opened read-only.
    ReadOnly,
    /// Storing changes is not ported, and they must not get lost silently.
    WritesNotPorted,
    /// What its log has could not be written to it as it was opened, with why.
    NotWritten(String),
    /// What its log has can't be written, not for want of room but as it can't be read or stored: this is why.
    NotStored(String),
    /// The key of an index can't be evaluated, so neither its table nor a checkpoint can be written: this is why.
    UnresolvedIndex(String),
}

/// Which connections have a transaction open.
#[derive(Debug, Default)]
struct OpenTransactions {
    open: HashSet<u64>,
}

/// `ClientContextFileOpener`: the settings of a connection the file systems read, by name, and its secrets.
struct SettingsOpener {
    settings: Vec<(String, Value)>,
    /// those of the settings the file systems ask about that the connection set (`TryGetCurrentUserSetting`)
    user_settings: Vec<(String, Value)>,
    /// the database whose secrets the connection sees; weak, as the opener lives in the statement's thread-locals and
    /// must not keep a closed database alive, nor drop one when the thread ends
    db: std::sync::Weak<DatabaseInstance>,
    secret_settings: secret::SecretSettings,
    connection_secrets: secret::ConnectionSecrets,
    /// `TryGetMetadataCache`: the database's, or the statement's own
    metadata_cache: Arc<pintaildb_common::file_system::MetadataCache>,
    /// `HTTPState`: the statement's whole-file downloads
    downloads: Arc<pintaildb_common::file_system::DownloadCache>,
    /// `HTTPParams::logger`: the connection's, for the requests its statement sends
    http_log: Arc<pintaildb_core::logging::HttpLog>,
    http_states: HttpStates,
    /// not where the database refuses its clients' credentials; its secrets are none then
    takes_credentials: bool,
    /// what the database lets it read with rights of its own; none before it has been asked for them
    granted: std::sync::OnceLock<remote_grants::Granted>,
}

/// The connection's counters of the requests its statements send.
#[derive(Debug, Clone, Default)]
struct HttpStates {
    /// `registered_state["http_state"]`: over HTTP(S) and S3
    httpfs: HttpState,
    /// `registered_state["azure_http_state"]`: to Azure, where `azure_http_stats` asks for them
    azure: HttpState,
}

/// Counters that are there from the first request that was to be counted.
type HttpState = Arc<std::sync::OnceLock<Arc<pintaildb_common::file_system::HttpCounters>>>;

impl pintaildb_common::file_system::FileOpener for SettingsOpener {
    fn setting(&self, name: &str) -> Option<Value> {
        self.settings
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    fn user_setting(&self, name: &str) -> Option<Value> {
        self.user_settings
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    /// `KeyValueSecretReader::Initialize`: the first of `types` with a secret for `path` gives it.
    fn secret(&self, path: &str, types: &[&str]) -> Result<Option<pintaildb_common::file_system::SecretValues>> {
        let Some(db) = self.db.upgrade() else {
            return Ok(None);
        };
        secret_values(&db, path, types, &self.secret_settings, &self.connection_secrets)
    }

    fn takes_credentials(&self) -> bool {
        self.takes_credentials
    }

    fn granted(&self, path: &str) -> Result<Option<Arc<dyn pintaildb_common::file_system::FileOpener + Send + Sync>>> {
        if !path.contains("://") {
            return Ok(None);
        }
        let Some(db) = self.db.upgrade() else {
            return Ok(None);
        };
        self.granted
            .get_or_init(|| remote_grants::Granted::new(&db.remote_grants.read(), self, db.file_system.remote_stats()))
            .of(path)
    }

    fn secret_refresher(&self) -> Option<pintaildb_common::file_system::SecretRefresher> {
        if !self.takes_credentials {
            return None;
        }
        let (db, settings, connection) = (
            self.db.clone(),
            self.secret_settings.clone(),
            self.connection_secrets.clone(),
        );
        Some(Arc::new(move |path: &str, types: &[&str]| {
            let Some(db) = db.upgrade() else {
                return Ok(None);
            };
            if !db.secrets.refresh_secret(path, types, &settings, &connection)? {
                return Ok(None);
            }
            secret_values(&db, path, types, &settings, &connection)
        }))
    }

    fn remote_stats(&self) -> Option<Arc<pintaildb_common::file_system::RemoteStats>> {
        Some(self.db.upgrade()?.file_system.remote_stats().clone())
    }

    fn metadata_cache(&self) -> Option<Arc<pintaildb_common::file_system::MetadataCache>> {
        Some(self.metadata_cache.clone())
    }

    fn download_cache(&self) -> Option<Arc<pintaildb_common::file_system::DownloadCache>> {
        Some(self.downloads.clone())
    }

    fn http_state(&self) -> Option<Arc<pintaildb_common::file_system::HttpCounters>> {
        Some(self.http_states.httpfs.get_or_init(Arc::default).clone())
    }

    fn azure_http_state(&self) -> Option<Arc<pintaildb_common::file_system::HttpCounters>> {
        Some(self.http_states.azure.get_or_init(Arc::default).clone())
    }

    fn http_logger(&self) -> Option<Arc<dyn pintaildb_common::file_system::HttpLogger>> {
        Some(self.http_log.clone())
    }
}

/// The best secret for `path` of the first of `types` that has one, as the file systems read it.
fn secret_values(
    db: &DatabaseInstance,
    path: &str,
    types: &[&str],
    settings: &secret::SecretSettings,
    connection: &secret::ConnectionSecrets,
) -> Result<Option<pintaildb_common::file_system::SecretValues>> {
    for secret_type in types {
        if let Some(entry) = db.secrets.lookup_secret(path, secret_type, settings, connection)? {
            let secret = &entry.secret;
            return Ok(Some(pintaildb_common::file_system::SecretValues {
                name: secret.name.clone(),
                secret_type: secret.secret_type.clone(),
                provider: secret.provider.clone(),
                values: secret
                    .map
                    .iter()
                    .map(|(key, (_, value))| (key.clone(), value.clone()))
                    .collect(),
            }));
        }
    }
    Ok(None)
}

/// Gives the secret a remote database's file is read with as it is now, asked when the store refuses the keys it has;
/// `None` where there is none to be had. It is called by whichever thread was refused, by several at once if so.
pub type RemoteSecretRefresh = Arc<dyn Fn() -> Option<pintaildb_common::file_system::SecretValues> + Send + Sync>;

/// What a remote database's file is read with, in place of a client's settings and secrets.
#[derive(Clone, Default)]
pub struct RemoteAccess {
    /// `s3_region`, `s3_endpoint`, `s3_access_key_id`, ...
    pub settings: Vec<(String, Value)>,
    /// a secret of type `s3`, `r2`, `gcs` or `azure` with the keys and provider `CREATE SECRET` gives one; R2, Google
    /// Cloud Storage and Azure take more from a secret than from settings
    pub secret: Option<pintaildb_common::file_system::SecretValues>,
    /// what replaces the secret, or the keys of the settings, when the store refuses them
    pub refresh: Option<RemoteSecretRefresh>,
}

/// The opener of a database that opens its own file, outside any statement: the access it was given, and the
/// counters of its file system.
struct FixedOpener {
    access: RemoteAccess,
    stats: Arc<pintaildb_common::file_system::RemoteStats>,
}

/// `secret` with all three keys of an S3 one, empty where it lacks them: the file system takes what a secret lacks from
/// the settings and the environment, and the session token or the key of something else is not this secret's.
fn with_all_keys(
    mut secret: pintaildb_common::file_system::SecretValues,
) -> pintaildb_common::file_system::SecretValues {
    if matches!(secret.secret_type.as_str(), "s3" | "r2" | "gcs") {
        for key in ["key_id", "secret", "session_token"] {
            if !secret
                .values
                .iter()
                .any(|(name, value)| name == key && !value.is_null())
            {
                secret.values.push((key.to_string(), Value::varchar("")));
            }
        }
    }
    secret
}

impl pintaildb_common::file_system::FileOpener for FixedOpener {
    fn setting(&self, name: &str) -> Option<Value> {
        self.access
            .settings
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    /// The database's own secret, whatever the path: its file and its log are all that is opened with it.
    fn secret(&self, _path: &str, types: &[&str]) -> Result<Option<pintaildb_common::file_system::SecretValues>> {
        Ok(self
            .access
            .secret
            .clone()
            .filter(|secret| types.contains(&secret.secret_type.as_str()))
            .map(with_all_keys))
    }

    fn secret_refresher(&self) -> Option<pintaildb_common::file_system::SecretRefresher> {
        let refresh = self.access.refresh.clone()?;
        Some(Arc::new(move |_path: &str, types: &[&str]| {
            Ok(refresh()
                .filter(|secret| types.contains(&secret.secret_type.as_str()))
                .map(with_all_keys))
        }))
    }

    fn remote_stats(&self) -> Option<Arc<pintaildb_common::file_system::RemoteStats>> {
        Some(self.stats.clone())
    }
}

/// `storage_block_prefetch` as the buffer pool takes it: its default, `REMOTE_ONLY`, where it is not set.
fn block_prefetch_mode(value: Option<Value>) -> pintaildb_core::storage::buffer_pool::StorageBlockPrefetch {
    value
        .filter(|value| !value.is_null())
        .and_then(|value| value.try_to_string().ok())
        .and_then(|name| pintaildb_core::storage::buffer_pool::StorageBlockPrefetch::from_name(&name))
        .unwrap_or_default()
}

/// `remote_block_cache_directory` and `remote_block_cache_max_size` (as `SET` shows it, a size such as "9.3 GiB"), as
/// the pool's disk cache of remote blocks takes them: off, and 10 GB, where they are not set.
fn configure_remote_block_cache(
    pool: &pintaildb_core::storage::buffer_pool::BufferPool,
    directory: Option<Value>,
    max_size: Option<Value>,
) {
    let text = |value: Option<Value>| {
        value
            .filter(|value| !value.is_null())
            .and_then(|value| value.try_to_string().ok())
    };
    let max_size = text(max_size)
        .and_then(|size| pintaildb_core::execution::temporary::parse_memory_limit(&size).ok())
        .map_or(pintaildb_core::storage::remote_block_cache::DEFAULT_MAX_SIZE, |size| {
            size.unwrap_or(u64::MAX)
        });
    pool.remote_block_cache()
        .configure(&text(directory).unwrap_or_default(), max_size);
}

/// `VirtualFileSystem` of a new database: the local files, with the `httpfs` feature `http(s)://` and S3 ones, and
/// with the `azure` feature `az://`, `azure://` and `abfss://` ones.
fn new_file_system() -> Arc<pintaildb_common::file_system::VirtualFileSystem> {
    let file_system = pintaildb_common::file_system::VirtualFileSystem::new();
    #[cfg(feature = "httpfs")]
    {
        file_system
            .register(Arc::new(pintaildb_httpfs::HttpFileSystem))
            .expect("a new file system has no HTTP file system yet");
        file_system
            .register(Arc::new(pintaildb_httpfs::S3FileSystem::default()))
            .expect("a new file system has no S3 file system yet");
    }
    #[cfg(feature = "azure")]
    {
        file_system
            .register(Arc::new(pintaildb_azure::AzureBlobFileSystem))
            .expect("a new file system has no Azure blob file system yet");
        file_system
            .register(Arc::new(pintaildb_azure::AzureDfsFileSystem))
            .expect("a new file system has no Azure DFS file system yet");
    }
    Arc::new(file_system)
}

/// The functions of a new database that its extensions compiled in give: with the `excel` feature `read_xlsx`, with
/// the `aws` feature `load_aws_credentials`, with the `encodings` feature `pintaildb_encodings()` (and the
/// encodings, for the CSV reader), with the `inet` feature the INET type and its functions, with the `avro`
/// feature `read_avro`, with the `iceberg` feature `iceberg_scan` and the Iceberg metadata functions, with the
/// `sqlite` feature `sqlite_scan`, and with
/// the `fts` feature `stem` and the PRAGMAs of full-text search indexes.
///
/// The extensions built on the extension SDK (excel) register through the extension ABI, as a loaded one does; the
/// replacement scans they add come back with the functions.
fn new_user_functions() -> (
    Arc<pintaildb_core::function::udf::UserFunctions>,
    Vec<pintaildb_core::planner::binder::ReplacementScan>,
) {
    let functions = Arc::new(pintaildb_core::function::udf::UserFunctions::default());
    let scans = Arc::new(Mutex::new(Vec::new()));
    let registrar = pintaildb_ext_host::Registrar {
        functions: functions.clone(),
        add_replacement_scan: Box::new({
            let scans = scans.clone();
            move |scan| scans.lock().push(scan)
        }),
        add_setting: Box::new(|setting: pintaildb_ext_host::ExtensionSetting| {
            Err(Error::new(
                ErrorKind::Internal,
                format!("an extension linked in added the setting {}", setting.name),
            ))
        }),
    };
    #[cfg(feature = "excel")]
    pintaildb_ext_host::load_static(pintaildb_excel::entry(), &registrar).expect("a new database has no read_xlsx yet");
    drop(registrar);
    #[cfg(feature = "aws")]
    pintaildb_aws::functions::register(&functions).expect("a new database has no load_aws_credentials yet");
    #[cfg(feature = "encodings")]
    pintaildb_encodings::register(&functions).expect("a new database has no pintaildb_encodings yet");
    #[cfg(feature = "inet")]
    pintaildb_inet::register(&functions).expect("a new database has no INET yet");
    #[cfg(feature = "avro")]
    pintaildb_avro::register(&functions).expect("a new database has no read_avro yet");
    #[cfg(feature = "iceberg")]
    pintaildb_iceberg::register(&functions).expect("a new database has no iceberg_scan yet");
    #[cfg(feature = "sqlite")]
    pintaildb_sqlite::register(&functions).expect("a new database has no sqlite_scan yet");
    #[cfg(feature = "fts")]
    pintaildb_fts::register(&functions).expect("a new database has no stem yet");
    #[cfg(feature = "ml")]
    pintaildb_ml::register(&functions).expect("a new database has no linear_regression yet");
    let scans = std::mem::take(&mut *scans.lock());
    (functions, scans)
}

/// Whether `LOAD`'s name is the path of an extension file rather than an extension's name.
/// `ExtensionHelper::IsFullPath`: a `LOAD` argument with a dot or a path separator is a file, not a name.
fn is_full_path(name: &str) -> bool {
    name.contains(['.', '/', '\\'])
}

fn is_extension_path(name: &str) -> bool {
    name.contains('/') || name.contains('\\') || name.to_ascii_lowercase().ends_with(pintaildb_ext_host::FILE_SUFFIX)
}

/// `DBConfig::replacement_scans` of a new database: with the `excel` feature, a file ending in ".xlsx";
/// with `avro`, one ending in ".avro".
fn new_replacement_scans(
    extensions: Vec<pintaildb_core::planner::binder::ReplacementScan>,
) -> pintaildb_core::planner::binder::ReplacementScans {
    #[allow(unused_mut)]
    let mut scans = pintaildb_core::planner::binder::ReplacementScans(extensions);
    #[cfg(feature = "avro")]
    scans.0.push(pintaildb_avro::replacement_scan());
    scans
}

impl DatabaseInstance {
    /// What the rows of its tables in memory take, and those of the databases attached to it, counted against
    /// `memory_limit` as IN_MEMORY_TABLE (C++ keeps them in blocks of the buffer manager), within the part of the
    /// limit that operators may hold. What doesn't fit, or what the pool needs room for later, counts as
    /// offloaded, as C++ would write those blocks to a temporary file rather than fail.
    fn count_table_memory(&self) {
        let bytes = self.catalog.bytes_in_memory();
        {
            let mut memory = self.table_memory.lock();
            let memory = memory.get_or_insert_with(|| {
                storage::buffer_pool::Offloadable::new(
                    self.buffer_pool.clone(),
                    pintaildb_common::memory_tag::MemoryTag::InMemoryTable,
                )
            });
            let limit = memory.operators_limit();
            memory.set(bytes, limit);
        }
        for attached in self.attached.read().values() {
            attached.count_table_memory();
        }
    }

    fn with_file_access(file_access: Option<FileAccess>) -> Self {
        pintaildb_common::types::set_keyword_check(pintaildb_parser::keywords::is_keyword);
        // `DBConfig::SetDefaultTempDirectory`: `.tmp` for a database in memory
        let mut settings = SettingValues::default();
        settings::set_database_default("temp_directory", Value::varchar(".tmp"), &mut settings);
        let (user_functions, extension_scans) = new_user_functions();
        Self {
            catalog: Arc::new(Catalog::new(DEFAULT_CATALOG)),
            settings: Arc::new(RwLock::new(settings)),
            transactions: Mutex::new(OpenTransactions::default()),
            connections: AtomicU64::new(0),
            statements: statement_lock::StatementLock::default(),
            pause_before_log: AtomicU64::new(0),
            file_access,
            has_unbound_indexes: AtomicBool::new(false),
            file: None,
            changed: AtomicBool::new(false),
            checkpoint_on_shutdown: AtomicBool::new(true),
            invalid: Mutex::new(None),
            log_sync_failed: AtomicBool::new(false),
            name: DEFAULT_CATALOG.to_string(),
            attached: RwLock::default(),
            workers: RwLock::default(),
            env_workers: std::sync::OnceLock::new(),
            number: {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                NEXT.fetch_add(1, AtomicOrdering::Relaxed)
            },
            detached: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            log_manager: Arc::default(),
            warnings: Mutex::default(),
            secrets: secret::SecretManager::default(),
            remote_grants: RwLock::default(),
            file_system: new_file_system(),
            http_metadata_cache: Arc::new(pintaildb_common::file_system::MetadataCache::new(
                pintaildb_common::file_system::MetadataCacheMode::Global,
            )),
            // until a query sets it from `memory_limit`, its default (`DBConfig::SetDefaultMaxMemory`)
            buffer_pool: storage::buffer_pool::BufferPool::new(
                pintaildb_core::execution::temporary::default_memory_limit(),
            ),
            external_resources: external_resources::ExternalResources::default(),
            query_number: AtomicU64::new(0),
            transaction_number: AtomicU64::new(0),
            hidden: false,
            attach_options: Vec::new(),
            user_functions,
            replacement_scans: RwLock::new(new_replacement_scans(extension_scans)),
            loaded_extensions: Mutex::new(Vec::new()),
            table_memory: Mutex::new(None),
            open_file: Mutex::new(None),
            cache_entry: Mutex::new(None),
        }
    }

    /// Gives the database `entry` to hold until it has gone (`DBConfig::db_cache_entry`): a cache of open databases
    /// keeps a weak reference to it, which tells a database that is shutting down from one that has shut down.
    pub fn set_cache_entry(&self, entry: Arc<dyn std::any::Any + Send + Sync>) {
        *self.cache_entry.lock() = Some(entry);
    }

    pub fn new() -> Arc<Self> {
        pintaildb_core::function::json::register_projjson_parser();
        register_fragment_functions();
        Arc::new(Self::with_file_access(None))
    }

    /// `Catalog::GetCatalogEntry`: the committed catalog of this database, or of a database attached to it, by name.
    pub fn catalog_named(&self, name: &str) -> Option<Arc<pintaildb_core::catalog::Catalog>> {
        if name.eq_ignore_ascii_case(&self.name) && !self.is_detached() {
            return Some(self.catalog.clone());
        }
        self.attached
            .read()
            .get(&name.to_lowercase())
            .map(|database| database.catalog.clone())
    }

    /// The value a setting that can't change while the database runs (`pintaildb_api`, `custom_user_agent`) starts with,
    /// as the configuration a database opens with sets it.
    pub fn set_startup_setting(&self, name: &str, value: Value) {
        settings::store_global(name, value, &mut self.settings.write());
    }

    /// `DBConfig::TryGetCurrentSetting`: the database's value of a setting, or its default.
    pub fn lookup_setting(&self, name: &str) -> Option<(Value, settings::SettingLookupScope)> {
        settings::lookup_setting(name, &self.settings.read(), &SettingValues::default())
    }

    /// Gives every connection made from now on `workers` ([`ClientContext::set_workers`]).
    pub fn set_workers(&self, workers: Option<Arc<dyn pintaildb_core::execution::exchange::workers::Workers>>) {
        *self.workers.write() = workers;
    }

    /// `PINTAILDB_WORKERS=N`: `N` workers in this process ([`Self::local_workers`]) that every connection to this
    /// database sends its fragments to, as a test of the path to workers in other processes.
    fn env_workers(self: &Arc<Self>) -> Option<Arc<dyn pintaildb_core::execution::exchange::workers::Workers>> {
        self.env_workers
            .get_or_init(|| {
                let count = std::env::var(WORKERS_VARIABLE).ok()?.parse::<usize>().ok()?;
                let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
                (count > 0).then(|| {
                    Arc::new(self.local_workers(count, threads))
                        as Arc<dyn pintaildb_core::execution::exchange::workers::Workers>
                })
            })
            .clone()
    }

    /// `count` workers in this process for the fragments of queries on this database (`docs/DISTRIBUTED.md` §7), each
    /// running a fragment on `threads` threads ([`Self::fragment_worker`]).
    pub fn local_workers(
        self: &Arc<Self>,
        count: usize,
        threads: usize,
    ) -> pintaildb_core::execution::exchange::workers::LocalWorkers {
        use pintaildb_core::execution::exchange::{InMemoryTransport, forced::forced_encoding, workers::LocalWorkers};
        let workers = (0..count).map(|_| self.fragment_worker(threads)).collect();
        LocalWorkers::new(workers, Arc::new(InMemoryTransport::encoded(forced_encoding())))
    }

    /// A worker that runs fragments on `threads` threads: it finds tables in the committed catalogs of this database
    /// and those attached to it, reads files as its thread's statement does, takes memory from its buffer pool, and spills
    /// where it spills. It holds the database only weakly, as what uses the worker holds it.
    pub fn fragment_worker(self: &Arc<Self>, threads: usize) -> pintaildb_core::execution::exchange::workers::Worker {
        use pintaildb_core::execution::temporary::{QueryMemory, forced_spill_from_environment, parse_setting_bytes};
        let db = Arc::downgrade(self);
        let tables: pintaildb_core::planner::fragment::TableLookup =
            Arc::new(move |catalog: &str, schema: &str, name: &str| {
                let missing = || {
                    Error::new(
                        ErrorKind::Catalog,
                        format!("Table {catalog}.{schema}.{name} does not exist"),
                    )
                };
                let db = db.upgrade().ok_or_else(missing)?;
                let catalog = db.catalog_named(catalog).ok_or_else(missing)?;
                catalog.get_table(Some(schema), name).map_err(|_| missing())
            });
        let db = Arc::downgrade(self);
        pintaildb_core::execution::exchange::workers::Worker {
            capabilities: pintaildb_core::planner::envelope::Capabilities::of_this_build(Vec::new()),
            tables,
            threads,
            memory: Arc::new(move || {
                let db = db.upgrade().expect("workers run while their database is open");
                let text = |name: &str| {
                    db.lookup_setting(name)
                        .map(|(value, _)| value)
                        .filter(|value| !value.is_null())
                        .and_then(|value| value.try_to_string().ok())
                };
                let directory = text("temp_directory").filter(|d| !d.is_empty()).map(PathBuf::from);
                let max_temp_size =
                    text("max_temp_directory_size").and_then(|size| parse_setting_bytes(&size).ok().flatten());
                let memory = QueryMemory::new(db.buffer_pool.clone(), directory, max_temp_size);
                memory.set_force_spill(forced_spill_from_environment());
                memory
            }),
        }
    }

    /// `FileSystem::GetFileSystem(db)`: the database's file system, with the opener of the statement this thread
    /// runs on it (a callback of a query asks), or with no client (every setting at its default).
    pub fn statement_files(&self) -> pintaildb_core::execution::file_system::StatementFiles {
        use pintaildb_core::execution::file_system::{StatementFiles, current_file_system};
        current_file_system()
            .filter(|files| Arc::ptr_eq(&files.file_system, &self.file_system))
            .unwrap_or_else(|| {
                StatementFiles::new(
                    self.file_system.clone(),
                    Arc::new(pintaildb_common::file_system::NoOpener),
                )
            })
    }

    /// `LogManager::RegisterLogStorage`: a log storage `SET logging_storage` can name; false when one has the name.
    pub fn register_log_storage(
        &self,
        name: &str,
        storage: Arc<dyn pintaildb_core::logging::LogStorageCallback>,
    ) -> bool {
        self.log_manager
            .lock()
            .map(|mut manager| manager.register_storage(name, storage))
            .unwrap_or(false)
    }

    /// The extension files `LOAD` loaded into the database, in order.
    pub fn loaded_extensions(&self) -> Vec<pintaildb_ext_host::LoadedExtension> {
        self.loaded_extensions.lock().clone()
    }

    /// Where an extension's registrations go: this database's functions, replacement scans and settings.
    fn extension_registrar(self: &Arc<Self>) -> pintaildb_ext_host::Registrar {
        let db = Arc::downgrade(self);
        let settings = self.settings.clone();
        pintaildb_ext_host::Registrar {
            functions: self.user_functions.clone(),
            add_replacement_scan: Box::new(move |scan| {
                if let Some(db) = db.upgrade() {
                    db.add_replacement_scan(scan);
                }
            }),
            add_setting: Box::new(move |setting| {
                settings::add_extension_option(
                    settings::ExtensionOption {
                        name: setting.name,
                        description: setting.description,
                        ty: setting.default_value.logical_type().clone(),
                        default_value: setting.default_value,
                        default_scope: if setting.global_default {
                            pintaildb_parser::ast::SetScope::Global
                        } else {
                            pintaildb_parser::ast::SetScope::Automatic
                        },
                        on_set: None,
                    },
                    &mut settings.write(),
                )
            }),
        }
    }

    /// Adds a replacement scan to the database (`DBConfig::replacement_scans.push_back`): every connection to it,
    /// those open now too, consults it for a table name the catalog does not have, after the connection's own.
    pub fn add_replacement_scan(&self, scan: pintaildb_core::planner::binder::ReplacementScan) {
        self.replacement_scans.write().0.push(scan);
    }

    /// A database with what is in the file at `path`. Without a database there it stays in memory
    /// and goes away at the end, as all of them did before storage: a new file is not written yet.
    pub fn open_file(path: &Path, read_only: bool) -> Result<Arc<Self>> {
        // a remote file opened outside a statement has no file system of a statement to read it with
        if pintaildb_common::file_system::is_remote(&path.to_string_lossy())
            && pintaildb_core::execution::file_system::current_file_system().is_none()
        {
            return Self::open_remote_file(path, read_only, RemoteAccess::default());
        }
        let options = AttachOptions {
            read_only,
            block_size: None,
            row_group_size: None,
            storage_version: None,
            no_wal_writes: false,
            vacuum_rebuild_indexes: None,
            settings: None,
            no_write_ahead: false,
            ..AttachOptions::default()
        };
        Self::open_with(path, &options)
    }

    /// A database in the remote file `path` (`s3://`, `https://`, ...), read with a file system of its own and `access`
    /// in place of a client's settings and secrets: what a server opens with credentials that its users' statements
    /// never see. The file's handle keeps them for the blocks it reads later, until the store refuses its keys and
    /// `access.refresh` gives others.
    pub fn open_remote_file(path: &Path, read_only: bool, access: RemoteAccess) -> Result<Arc<Self>> {
        use pintaildb_core::execution::file_system::{StatementFiles, with_file_system};
        let file_system = new_file_system();
        let opener = Arc::new(FixedOpener {
            access,
            stats: file_system.remote_stats().clone(),
        });
        let options = AttachOptions {
            read_only,
            file_system: Some(file_system.clone()),
            ..AttachOptions::default()
        };
        with_file_system(Some(StatementFiles::new(file_system, opener)), || {
            Self::open_with(path, &options)
        })
    }

    /// What whoever uses the database should hear of although no statement failed, such as a damaged log of its file or
    /// of one attached to it: each is given once.
    pub fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.warnings.lock())
    }

    /// The counters of what this database's remote file systems read and wrote.
    pub fn remote_stats(&self) -> &Arc<pintaildb_common::file_system::RemoteStats> {
        self.file_system.remote_stats()
    }

    /// `open_file`, writing a new file in the storage version `version` (`storage_compatibility`
    /// of the config the database starts with, as `StorageCompatibility::FromString` reads it).
    pub fn open_file_with_version(path: &Path, read_only: bool, version: &str) -> Result<Arc<Self>> {
        let Some(known) = StorageVersion::from_name(version) else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "The version string '{version}' is not a known PintailDB version, valid options are: {}",
                    StorageVersion::candidates().join(", ")
                ),
            ));
        };
        let options = AttachOptions {
            read_only,
            block_size: None,
            row_group_size: None,
            storage_version: Some((version.to_string(), known)),
            no_wal_writes: false,
            vacuum_rebuild_indexes: None,
            settings: None,
            no_write_ahead: false,
            ..AttachOptions::default()
        };
        Self::open_with(path, &options)
    }

    /// `OpenFileStorageAttach`: a data file a reader reads (Parquet, CSV, JSON) opens as an in-memory
    /// database with the views `file` and the file's stem, which read it.
    fn open_data_file(path: &Path, options: &AttachOptions) -> Result<Arc<Self>> {
        let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        // `x.csv.gz`: the stem without the format either
        let name = name.split('.').next().unwrap_or(&name).to_string();
        let mut db = Self::with_file_access(None);
        db.name.clone_from(&name);
        if let Some(settings) = &options.settings {
            db.settings = settings.clone();
        }
        let schema = db
            .catalog
            .get_schema(pintaildb_core::catalog::DEFAULT_SCHEMA)
            .ok_or_else(|| Error::new(ErrorKind::Internal, "an in-memory database has a main schema"))?;
        let file = path.to_string_lossy().replace('\'', "''");
        let Some(Statement::Select(query)) = pintaildb_parser::parse_ast(&format!("SELECT * FROM '{file}'"))?.pop()
        else {
            return Err(Error::new(ErrorKind::Internal, "SELECT * FROM a file is a query"));
        };
        let mut views = vec!["file".to_string()];
        if !name.eq_ignore_ascii_case("file") {
            views.push(name);
        }
        for view in views {
            schema.create_view(
                &view,
                query.clone(),
                Vec::new(),
                OnCreateConflict::Error,
                Vec::new(),
                false,
            )?;
        }
        Ok(Arc::new(db))
    }

    /// A SQLite database: a read-only database with a view for each table, which reads the table's rows as they are
    /// when the view is queried.
    #[cfg(feature = "sqlite")]
    fn open_sqlite_file(path: &Path, options: &AttachOptions) -> Result<Arc<Self>> {
        // the views stay right when the process changes its directory
        let path = if pintaildb_common::file_system::is_remote(&path.to_string_lossy()) {
            path.to_path_buf()
        } else {
            std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
        };
        let text = path.to_string_lossy();
        let mut db = Self::with_file_access(Some(FileAccess::ReadOnly));
        db.name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        if let Some(settings) = &options.settings {
            db.settings = settings.clone();
        }
        if let Some(pool) = &options.buffer_pool {
            db.buffer_pool = pool.clone();
        }
        let schema = db
            .catalog
            .get_schema(pintaildb_core::catalog::DEFAULT_SCHEMA)
            .ok_or_else(|| Error::new(ErrorKind::Internal, "an in-memory database has a main schema"))?;
        let quoted = |text: &str| text.replace('\'', "''");
        let more = if options.all_varchar {
            ", all_varchar = true"
        } else {
            ""
        };
        for table in pintaildb_sqlite::table_names(&text)? {
            let sql = format!(
                "SELECT * FROM sqlite_scan('{}', '{}'{more})",
                quoted(&text),
                quoted(&table)
            );
            let Some(Statement::Select(query)) = pintaildb_parser::parse_ast(&sql)?.pop() else {
                return Err(Error::new(ErrorKind::Internal, "SELECT * FROM a function is a query"));
            };
            schema.create_view(&table, query, Vec::new(), OnCreateConflict::Error, Vec::new(), false)?;
        }
        Ok(Arc::new(db))
    }

    /// A database file of a remote file system (`s3://`, `https://`), which is only read: it has to be there, and a
    /// write is the file system's error (C++'s "Cannot open an HTTP file for both reading and writing"). The checks of
    /// a local file go through the file system.
    fn open_remote(path: &Path, options: &AttachOptions) -> Result<Arc<Self>> {
        let text = path.to_string_lossy();
        use pintaildb_common::file_system::FileSystem as _;
        use pintaildb_core::execution::file_system::{file_stats, file_system, opener, with_database_files};
        let exists = if options.read_only {
            // a store that refuses the request has not said that there is no file: its error is the open's
            file_system().stats(&text, &*opener())?
        } else {
            // (ATTACH checked the path)
            with_database_files(|| file_stats(&text))
        };
        if exists.is_none() && options.read_only {
            return Err(Error::new(
                ErrorKind::Io,
                format!("Cannot open database \"{text}\" in read-only mode: database does not exist"),
            ));
        }
        if exists.is_some_and(|stats| stats.size == 0) && options.read_only {
            return Ok(Self::new());
        }
        Self::load_file(path, options)
    }

    /// `open_file` with what `ATTACH` can ask for.
    pub fn open_with(path: &Path, options: &AttachOptions) -> Result<Arc<Self>> {
        pintaildb_core::function::json::register_projjson_parser();
        register_fragment_functions();
        let read_only = options.read_only;
        #[cfg(feature = "sqlite")]
        if options.is_sqlite(path) {
            return Self::open_sqlite_file(path, options);
        }
        if !options.pintaildb_type && storage::is_open_file(path) {
            return Self::open_data_file(path, options);
        }
        // before anything looks at the file, which another database may be writing
        let taken = options.taken.lock().take();
        let open_file = match taken {
            Some(open_file) => open_file,
            None => {
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                open_files::take_to_open(path, options.opened_as.unwrap_or(&stem), read_only)?
            }
        };
        let db = Self::open_taken(path, options)?;
        if db.file.is_some() {
            *db.open_file.lock() = Some(open_file);
        }
        if !options.no_write_ahead {
            Self::finish_opening(&db);
        }
        Ok(db)
    }

    /// [`Self::open_with`] of a database file that nobody else in this process has open.
    fn open_taken(path: &Path, options: &AttachOptions) -> Result<Arc<Self>> {
        let read_only = options.read_only;
        let text = path.to_string_lossy();
        if pintaildb_common::file_system::is_remote(&text) {
            return Self::open_remote(path, options);
        }
        // `SingleFileStorageManager::LoadDatabase`: read-only, there has to be a database to read
        if read_only && !path.exists() {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Cannot open database \"{}\" in read-only mode: database does not exist",
                    path.display()
                ),
            ));
        }
        if read_only && !storage::is_database_file(path) {
            return Ok(Self::new());
        }
        let requested = options.storage_version.as_ref().map(|(_, version)| *version);
        if !storage::is_database_file(path) {
            let mut version = requested.unwrap_or_else(|| default_storage_version(options.settings.as_ref()));
            // `SingleFileStorageManager::LoadDatabase`: the default encryption format needs at least v1.5.0
            if requested.is_none() && options.encryption.is_some() {
                version = version.max(StorageVersion::V1_5_0);
            }
            // checkpoints write v2.1.0 at the newest
            storage::create_database(
                path,
                options.block_size,
                version.min(StorageVersion::V2_1_0),
                options.encryption.as_ref(),
            )?;
        }
        Self::load_file(path, options)
    }

    /// `SingleFileStorageManager::LoadDatabase` of a file that has a database (or is to have one).
    fn load_file(path: &Path, options: &AttachOptions) -> Result<Arc<Self>> {
        let read_only = options.read_only;
        let requested = options.storage_version.as_ref().map(|(_, version)| *version);
        let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let mut db = Self::with_file_access(None);
        db.name.clone_from(&name);
        if let Some(file_system) = &options.file_system {
            db.file_system = file_system.clone();
        }
        match &options.settings {
            Some(settings) => db.settings = settings.clone(),
            // a remote database's temporary files stay local, in the `.tmp` of a database in memory
            None if pintaildb_common::file_system::is_remote(&path.to_string_lossy()) => {}
            // `DBConfig::SetDefaultTempDirectory`: the database file's path with `.tmp`
            None => settings::set_database_default(
                "temp_directory",
                Value::varchar(format!("{}.tmp", path.display())),
                &mut db.settings.write(),
            ),
        }
        // `DBConfig::options.abort_on_wal_failure`
        let abort_on_wal_failure = settings::current_value(
            "debug_abort_on_wal_failure",
            &db.settings.read(),
            &SettingValues::default(),
        )
        .is_some_and(|value| matches!(value.data(), pintaildb_common::value::ValueData::Bool(true)));
        if let Some(pool) = &options.buffer_pool {
            db.buffer_pool = pool.clone();
        }
        // `storage_block_prefetch` decides whether the load reads the metadata blocks ahead
        let prefetch =
            settings::current_value("storage_block_prefetch", &db.settings.read(), &SettingValues::default());
        db.buffer_pool.set_block_prefetch(block_prefetch_mode(prefetch));
        // and where the blocks of a remote file are cached on disk: as set, or as the opener of a remote file says
        // (`open_remote_file`, the server's `[remote_block_cache]`)
        let current = |name| {
            settings::current_value(name, &db.settings.read(), &SettingValues::default())
                .filter(|value| !value.is_null() && value.try_to_string().is_ok_and(|text| !text.is_empty()))
                .or_else(|| pintaildb_core::execution::file_system::opener().setting(name))
        };
        configure_remote_block_cache(
            &db.buffer_pool,
            current("remote_block_cache_directory"),
            current("remote_block_cache_max_size"),
        );
        if options.skip_damaged_rows {
            if !read_only {
                return Err(Error::new(ErrorKind::InvalidInput, SKIP_NEEDS_READ_ONLY));
            }
            *db.catalog.skipped_rows.lock() = Some(Vec::new());
        }
        if options.ignore_metadata_checksums {
            if !read_only {
                return Err(Error::new(ErrorKind::InvalidInput, IGNORE_NEEDS_READ_ONLY));
            }
            *db.catalog.unverified.lock() = Some(Default::default());
        }
        let buffer = storage::load_database(
            path,
            &db.catalog,
            read_only,
            options.encryption.as_ref(),
            abort_on_wal_failure,
            &db.buffer_pool,
        )?;
        // `SingleFileStorageManager::LoadDatabase`: a block size given has to be the file's
        if let Some(size) = options.block_size {
            let file_size = buffer.block_manager().block_alloc_size() as u64;
            if size != file_size {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "block size parameter does not match the file's block size, got {size}, expected {file_size}"
                    ),
                ));
            }
        }
        // `SingleFileBlockManager::Initialize`: an explicit version can go up, not down
        let file_version = buffer.block_manager().storage_version()?;
        let storage_version = match requested {
            Some(requested) if requested < file_version => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "Error opening \"{}\": cannot initialize database with storage version {} - which is lower \
                         than what the database itself uses ({}). The storage version of an existing database cannot \
                         be lowered.",
                        path.display(),
                        requested.0,
                        file_version.0
                    ),
                ));
            }
            Some(requested) => requested,
            None => file_version,
        };
        // a file in a version newer than v2.1.0 is written as v2.1.0, the newest that checkpoints write
        let storage_version = storage_version
            .min(StorageVersion::V2_1_0)
            .max(file_version.min(StorageVersion::V2_1_0));
        if let Some(size) = options.row_group_size
            && size > 122_880
            && storage_version < StorageVersion::V1_2_0
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Unsupported row group size {size} - row group sizes >= 122_880 are only supported with \
                     STORAGE_VERSION '1.2.0' or above.\nExplicitly specify a newer storage version when creating the \
                     database to enable larger row groups"
                ),
            ));
        }
        db.file_access = if read_only {
            Some(FileAccess::ReadOnly)
        } else if !storage::takes_checkpoints(&buffer) || db.has_foreign_indexes() {
            Some(FileAccess::WritesNotPorted)
        } else {
            None
        };
        db.has_unbound_indexes
            .store(!Self::unbound_indexes(&db.catalog).is_empty(), AtomicOrdering::Relaxed);
        // `ROW_GROUP_SIZE`: the row groups the tables get from now on; those in the file keep the size they have
        let group_rows = options
            .row_group_size
            .unwrap_or(pintaildb_core::execution::zone_map::ROW_GROUP_SIZE as u64) as usize;
        db.catalog.set_row_group_rows(group_rows);
        for schema in db.catalog.schemas() {
            for entry in schema.tables_and_views() {
                if let TableOrView::Table(table) = entry {
                    let rows = table
                        .source()
                        .and_then(|source| stored_group_rows(&*source))
                        .unwrap_or(group_rows);
                    table.row_group_rows.store(rows, AtomicOrdering::Relaxed);
                }
            }
        }
        let log = Mutex::new(
            WriteAheadLog::new(&db.catalog)
                .with_version(storage_version)
                .with_encryption(buffer.block_manager().encryption().cloned()),
        );
        db.catalog.set_storage_version(storage_version);
        db.file = Some(DatabaseFile {
            path: path.to_path_buf(),
            name,
            buffer,
            log,
            row_group_size: options
                .row_group_size
                .unwrap_or(pintaildb_core::execution::zone_map::ROW_GROUP_SIZE as u64),
            storage_version,
            no_wal_writes: options.no_wal_writes,
            vacuum_rebuild_indexes: options.vacuum_rebuild_indexes,
        });
        // what follows removes the log, so one with changes that are not in the database is kept
        let mut damaged_logs = std::mem::take(&mut *db.catalog.damaged_logs.lock());
        for log in &mut damaged_logs {
            if db.file_access.is_none()
                && let Err(error) = log.keep()
            {
                db.file_access = Some(FileAccess::NotWritten(error.message));
            }
        }
        *db.warnings.lock() = damaged_logs.iter().map(ToString::to_string).collect();
        // `WriteAheadLog::ReplayInternal` of a log that is in the file already: done with it. Another one is marked
        // where what it committed ends by the checkpoint below.
        if db.file_access.is_none()
            && let Some(file) = &db.file
        {
            match storage::replayed_log_end(path, &file.buffer) {
                // it can be read, and stays as it is
                Err(error) if error.kind == ErrorKind::Io => {
                    db.file_access = Some(FileAccess::NotWritten(error.message));
                }
                Err(error) => return Err(error),
                Ok(storage::wal::ReplayedLog::Checkpointed) => {
                    let mut log = path.as_os_str().to_owned();
                    log.push(".wal");
                    std::fs::remove_file(&log).map_err(|error| {
                        Error::new(ErrorKind::Io, format!("{}: {error}", Path::new(&log).display()))
                    })?;
                }
                Ok(storage::wal::ReplayedLog::Ends(end, version)) => {
                    let mut log = file.log.lock();
                    *log = std::mem::take(&mut *log).with_replayed(Some((end, version)));
                }
                Ok(storage::wal::ReplayedLog::None) => {}
            }
        }
        // a log that was replayed can end in anything a crash leaves, so it isn't added to: its
        // records go to the file, and the next commit starts a new one
        // `RecoveryMode::NO_WAL_WRITES`: the log stays until a checkpoint writes what it replayed
        if db.file_access.is_none() && storage::has_log(path) {
            db.changed.store(true, AtomicOrdering::SeqCst);
            if let Some(reason) = db.checkpoint_refusal() {
                let file = db.file.as_ref().expect("set above");
                match file.log.lock().resume(path) {
                    Ok(true) if !options.no_wal_writes => {}
                    Err(error) => db.file_access = Some(FileAccess::NotWritten(error.message)),
                    Ok(_) => db.file_access = Some(FileAccess::UnresolvedIndex(reason)),
                }
            } else if !options.no_wal_writes
                && let Err(error) = db.write_checkpoint()
            {
                db.changed.store(false, AtomicOrdering::SeqCst);
                db.file_access = Some(match error.kind {
                    ErrorKind::Io => FileAccess::NotWritten(error.message),
                    _ => FileAccess::NotStored(error.message),
                });
            }
        }
        Ok(Arc::new(db))
    }

    /// What refers to a database that was opened, once whoever opened it is done with it (`ATTACH` names it first).
    fn finish_opening(db: &Arc<DatabaseInstance>) {
        if let Some(open_file) = &*db.open_file.lock() {
            open_file.opened(Arc::downgrade(db));
        }
        Self::write_ahead_with(db);
    }

    /// Appends of a database in a file go to blocks of their own ahead of a checkpoint (`OptimisticDataWriter`).
    fn write_ahead_with(db: &Arc<DatabaseInstance>) {
        if db.file.is_some() && db.file_access.is_none() {
            db.catalog
                .set_ahead_writer(Arc::new(FileAheadWriter { db: Arc::downgrade(db) }));
        }
    }

    /// For tests: has each commit wait between its changes and its entry in the log, as a slow thread would.
    #[doc(hidden)]
    pub fn pause_before_log(&self, milliseconds: u64) {
        self.pause_before_log.store(milliseconds, AtomicOrdering::Relaxed);
    }

    /// For tests: the log finds room for so many bytes more on the disk, until a write has failed.
    #[doc(hidden)]
    pub fn leave_room_in_log(&self, bytes: usize, keep_part: bool) {
        if let Some(file) = &self.file {
            file.log.lock().leave_room(bytes, keep_part);
        }
    }

    /// For tests: what was done to the file of the attached `database` since the last call, which starts recording it.
    #[doc(hidden)]
    pub fn record_file_changes(&self, database: &str) -> Vec<storage::block_manager::FileChange> {
        let attached = self.attached.read();
        let file = attached.get(database).and_then(|database| database.file.as_ref());
        file.map(|file| file.buffer.block_manager().record_changes())
            .unwrap_or_default()
    }

    /// For tests: the next sync of the file of the attached `database` fails.
    #[doc(hidden)]
    pub fn fail_next_sync(&self, database: &str) {
        let attached = self.attached.read();
        if let Some(file) = attached.get(database).and_then(|database| database.file.as_ref()) {
            file.buffer.block_manager().fail_next_sync();
        }
    }

    /// Makes a commit durable, in the log of the file, and checkpoints if the log has grown past
    /// `threshold` bytes and nobody is in the middle of a transaction. A checkpoint that fails is the error it
    /// returns, with whether the commit is durable anyway, being in the log (`DuckTransactionManager::CommitTransaction`).
    ///
    /// `held` is the lock of this database, kept since what is committed was written. Nobody may read before the rows it
    /// appended have moved from memory to blocks, which making the entries of the log does. Others may read while those
    /// are written to the disk, but no checkpoint may come before the log has them, as the blocks an append left open
    /// have no place in the file until then. `valid` fails if something has invalidated the database.
    fn log_commit(
        &self,
        mut held: Option<statement_lock::Writing<'_>>,
        threshold: u64,
        entry_limit: u64,
        abort: &str,
        valid: &dyn Fn() -> Result<()>,
    ) -> Result<Option<(Error, bool)>> {
        let Some(file) = self.file.as_ref().filter(|_| self.file_access.is_none()) else {
            return Ok(None);
        };
        let pause = self.pause_before_log.load(AtomicOrdering::Relaxed);
        if pause > 0 {
            std::thread::sleep(std::time::Duration::from_millis(pause));
        }
        // what a statement is in the middle of isn't committed, nor are its rows all there
        let mut reading = held.is_none().then(|| self.statements.read());
        let blocks = file.buffer.block_manager();
        let mut log = file.log.lock();
        // a checkpoint or a commit this one waited for may have failed: what follows in the log could not be told from
        // what is in the file, or would come after a gap
        valid()?;
        let identifier = blocks.main_header().db_identifier;
        // `AutomaticCheckpoint`: what the log held before this commit
        let entries = log.entries();
        // `DuckTransaction::ShouldWriteToWAL`: the changes wait for a checkpoint, which a large enough commit makes
        if file.no_wal_writes {
            self.changed.store(true, AtomicOrdering::SeqCst);
            let size = log.commit_unlogged(&self.catalog, &file.name, blocks.block_size())?;
            let updates = log.last_commit_updates();
            drop(log);
            drop((held, reading));
            if size >= threshold
                && (!updates || self.transactions.lock().open.is_empty())
                && !self.catalog.has_writers()
            {
                let _writing = self.statements.write();
                // one it waited for may have failed: this commit is nowhere but in memory
                valid()?;
                return Ok(self.checkpoint_or_invalidate(abort).err().map(|error| (error, false)));
            }
            return Ok(None);
        }
        // `OptimisticDataWriter`: large appends go to blocks of their own ahead of a checkpoint
        let write_ahead =
            |table: &pintaildb_core::catalog::TableCatalogEntry,
             rows: &pintaildb_common::column_data::ColumnDataCollection,
             first: usize,
             first_id: u64| self.write_ahead(table, rows, first, first_id, true);
        let ahead: Option<storage::log_writer::WriteAhead> = Some(&write_ahead);
        // `before_wal_flush`: the entries are written, and the crash comes before their `WAL_FLUSH`
        let crash = abort == "before_wal_flush";
        let logged = log.commit(
            &file.path,
            &self.catalog,
            &file.name,
            &identifier,
            blocks.header().iteration,
            blocks.block_size(),
            ahead,
            !crash,
            &mut |names_blocks| {
                if let Some(writing) = held.take() {
                    reading = Some(writing.into_reading());
                }
                if names_blocks { blocks.sync_blocks() } else { Ok(()) }
            },
        );
        match logged {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) => {
                // an entry that can't be stored, such as a macro whose type is gone, fails every commit until it is
                // dropped; that is no reason to take the database from everyone
                if !log.is_behind() {
                    return Err(error);
                }
                // the change is in memory, where others may have read it, and not in the log: later ones can't follow.
                // Nor can they after any other error than one of the disk, such as too little memory: the tables
                // before the one that failed count as logged by then, so a replay would give later rows other ids
                self.invalidate(&format!("{LOG_FAILED}: {}", error.message));
                let room = match error.kind {
                    ErrorKind::Io => " If the disk is full, make room first.",
                    _ => "",
                };
                return Err(Error::new(
                    error.kind,
                    format!(
                        "{LOG_FAILED}: {}\nThis change is not confirmed; all that was confirmed before is safe. The \
                         database takes no more statements until it is opened again, or detached and attached (a server \
                         has to be restarted).{room}",
                        error.message
                    ),
                ));
            }
        }
        if crash {
            const CRASH: &str = "Simulated crash before WAL_FLUSH write";
            drop(log);
            drop((held, reading));
            self.invalidate(CRASH);
            return Err(Error::new(ErrorKind::Fatal, CRASH));
        }
        self.changed.store(true, AtomicOrdering::SeqCst);
        let full = log.size() >= threshold || (entry_limit > 0 && entries >= entry_limit);
        // `GetCheckpointType`: with other transactions open, a commit that only added checkpoints concurrently; one
        // that updated, deleted or dropped something does not, as they may need what was there before
        let updates = log.last_commit_updates();
        drop(log);
        drop((held, reading));
        if full && (!updates || self.transactions.lock().open.is_empty()) && !self.catalog.has_writers() {
            let _writing = self.statements.write();
            // one it waited for may have failed, and then the log says what is in the file
            if self.invalid.lock().is_some() {
                return Ok(None);
            }
            return Ok(self.checkpoint_or_invalidate(abort).err().map(|error| (error, true)));
        }
        Ok(None)
    }

    /// `SingleFileStorageManager::GetDatabaseSize`: all zeros in memory.
    fn listing(&self) -> DatabaseListing {
        let mut listing = DatabaseListing {
            name: self.name.clone(),
            path: None,
            read_only: self.file_access.is_some(),
            block_size: 0,
            total_blocks: 0,
            free_blocks: 0,
            wal_size: 0,
            storage_version: None,
            options: self.attach_options.clone(),
            cipher: None,
            metadata_blocks: Vec::new(),
            cached_blocks: None,
        };
        if let Some(file) = &self.file {
            listing.storage_version = Some(file.storage_version.display_name(true));
            let blocks = file.buffer.block_manager();
            listing.path = Some(file.path.display().to_string());
            listing.block_size = blocks.block_alloc_size() as u64;
            listing.total_blocks = blocks.header().block_count;
            listing.free_blocks = blocks.free_list().len() as u64;
            listing.wal_size = storage::log_writer::log_size(&file.path);
            listing.cipher = blocks
                .encryption()
                .map(|encryption| encryption.cipher.name().to_string());
            listing.metadata_blocks = blocks.metadata_blocks().into_iter().collect();
            listing.cached_blocks = Some(file.buffer.eviction_queue());
        }
        listing
    }

    /// The indexes of the file that was opened whose keys can't be evaluated yet, with their tables.
    fn unbound_indexes(
        catalog: &Catalog,
    ) -> Vec<(Arc<pintaildb_core::catalog::TableCatalogEntry>, Arc<IndexCatalogEntry>)> {
        let mut found = Vec::new();
        for entry in catalog.schemas().iter().flat_map(|schema| schema.tables_and_views()) {
            if let TableOrView::Table(table) = entry {
                let indexes = table.indexes.read();
                let unbound = indexes.iter().filter(|index| index.unbound_key().is_some());
                found.extend(unbound.map(|index| (table.clone(), index.clone())));
            }
        }
        found
    }

    /// Why a checkpoint can't be written now, if it can't: it would have to build an index whose key can't be evaluated.
    /// The log goes on meanwhile.
    fn checkpoint_refusal(&self) -> Option<String> {
        if !self.has_unbound_indexes.load(AtomicOrdering::Relaxed) {
            return None;
        }
        let version = self.file.as_ref()?.storage_version;
        Self::unbound_indexes(&self.catalog).iter().find_map(|(table, index)| {
            let key = index.unbound_key()?;
            let has_tree = key.tree.lock().as_ref().is_some_and(|tree| tree.is_of(version));
            (!has_tree).then(|| {
                format!(
                    "The key of index \"{}\" of table \"{}\" can't be evaluated (dropping the index helps): {}",
                    index.name,
                    table.name,
                    key.reason()
                )
            })
        })
    }

    /// Whether an index came with an extension, as only that can build it again.
    fn has_foreign_indexes(&self) -> bool {
        self.catalog.schemas().iter().any(|schema| {
            schema.tables_and_views().iter().any(|entry| match entry {
                TableOrView::Table(table) => table
                    .indexes
                    .read()
                    .iter()
                    .any(|index| !index.index_type.eq_ignore_ascii_case("ART")),
                TableOrView::View(_) => false,
            })
        })
    }

    /// Writes all of the database to its file, if it has one that takes it.
    fn write_checkpoint(&self) -> Result<()> {
        self.write_checkpoint_with("")
    }

    /// A checkpoint while others may wait for the lock of the database, which is held: if it fails, they find the
    /// database invalidated once they have it, as what is on disk can't be vouched for.
    fn checkpoint_or_invalidate(&self, abort: &str) -> Result<()> {
        self.write_checkpoint_with(abort)
            .inspect_err(|error| self.invalidate(&error.message))
    }

    /// `CheckpointOnShutdown`, as a database is closed: once, and not of an invalidated one.
    fn close_checkpoint(&self, abort: &str) -> Result<()> {
        if !self.checkpoint_on_shutdown.swap(false, AtomicOrdering::SeqCst) || self.invalid.lock().is_some() {
            return Ok(());
        }
        let result = self.write_checkpoint_with(abort);
        if let Err(error) = &result {
            self.invalidate(&error.message);
        }
        result
    }

    /// `AttachedDatabase::Invalidate`: what a statement gets of a database that `reason` invalidated.
    fn invalid_error(&self, reason: &str) -> Error {
        let cause = if reason.starts_with(LOG_FAILED) {
            "writing its write-ahead log failed"
        } else {
            "checkpointing failed"
        };
        let recovery = if self.file.is_none() {
            "It is an in-memory database, so its data cannot be recovered."
        } else {
            "Detach and reattach it before using it again."
        };
        Error::new(
            ErrorKind::Io,
            format!(
                "Database \"{}\" has been invalidated because {cause}. {recovery} Original error: {reason}",
                self.name
            ),
        )
    }

    /// What is a crash in a test is one here too: nothing is undone, nor does anything run again.
    fn invalidate(&self, reason: &str) {
        self.invalid.lock().get_or_insert_with(|| reason.to_string());
        for database in self.attached.read().values() {
            database.invalidate(reason);
        }
    }

    /// `OptimisticDataWriter::FlushToDisk`: rows of `table` from position `first` on, whose first has id `first_id`, to
    /// blocks of their own; nothing where `enable_optimistic_write` is off or the database can't be written.
    fn write_ahead(
        &self,
        table: &pintaildb_core::catalog::TableCatalogEntry,
        rows: &pintaildb_common::column_data::ColumnDataCollection,
        first: usize,
        first_id: u64,
        final_flush: bool,
    ) -> Result<Vec<storage::writer::WrittenGroup>> {
        let Some(file) = self
            .file
            .as_ref()
            .filter(|file| self.file_access.is_none() && !file.no_wal_writes)
        else {
            return Ok(Vec::new());
        };
        let settings = self.checkpoint_settings(file)?;
        let mut blocks = table.append_blocks.lock();
        if !settings.optimistic_write && blocks.is_empty() {
            return Ok(Vec::new());
        }
        storage::writer::write_ahead(
            &file.buffer,
            &self.catalog,
            table,
            rows,
            first,
            first_id,
            settings.options(""),
            &mut blocks,
            final_flush,
        )
    }

    /// Whether [`Self::write_ahead`] writes rows of `table`.
    fn writes_ahead(&self, table: &pintaildb_core::catalog::TableCatalogEntry) -> Result<bool> {
        let Some(file) = self
            .file
            .as_ref()
            .filter(|file| self.file_access.is_none() && !file.no_wal_writes)
        else {
            return Ok(false);
        };
        Ok(self.checkpoint_settings(file)?.optimistic_write || !table.append_blocks.lock().is_empty())
    }

    /// The tasks of `job` that nobody took, on this thread, or on `threads` threads until all of it is done; with no
    /// lock held.
    fn run_encoding(
        &self,
        table: &pintaildb_core::catalog::TableCatalogEntry,
        job: &storage::writer::EncodingJob,
        threads: usize,
    ) -> Result<()> {
        let Some(file) = self.file.as_ref() else {
            return Ok(());
        };
        let settings = self.checkpoint_settings(file)?;
        let options = settings.options("");
        if threads > 1 {
            job.run_on(threads, &file.buffer, &self.catalog, table, options);
        } else {
            job.run(&file.buffer, &self.catalog, table, options);
        }
        Ok(())
    }

    /// The placing of [`Self::write_ahead`], of what [`Self::run_encoding`] encoded.
    fn place_ahead(
        &self,
        table: &pintaildb_core::catalog::TableCatalogEntry,
        encoded: storage::writer::EncodedAhead,
        first_id: u64,
    ) -> Result<Vec<storage::writer::WrittenGroup>> {
        let Some(file) = self.file.as_ref() else {
            return Ok(Vec::new());
        };
        let settings = self.checkpoint_settings(file)?;
        let mut blocks = table.append_blocks.lock();
        storage::writer::place_ahead(
            &file.buffer,
            &self.catalog,
            table,
            encoded,
            first_id,
            settings.options(""),
            &mut blocks,
            false,
        )
    }

    /// The settings a checkpoint writes the file with, which a commit writing rows ahead of it uses too.
    fn checkpoint_settings(&self, file: &DatabaseFile) -> Result<CheckpointSettings> {
        let force = settings::current_value("force_compression", &self.settings.read(), &SettingValues::default());
        let force = force.and_then(|value| value.try_to_string().ok()).unwrap_or_default();
        let disabled_compression = settings::current_value(
            "disabled_compression_methods",
            &self.settings.read(),
            &SettingValues::default(),
        );
        let disabled_compression: Vec<String> = disabled_compression
            .and_then(|value| value.try_to_string().ok())
            .unwrap_or_default()
            .split(',')
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        let vacuum_tasks =
            settings::current_value("max_vacuum_tasks", &self.settings.read(), &SettingValues::default());
        let vacuum_tasks = vacuum_tasks
            .and_then(|value| value.as_i128())
            .map_or(100, |tasks| tasks as usize);
        let bitpacking_mode = settings::current_value(
            "debug_force_bitpacking_mode",
            &self.settings.read(),
            &SettingValues::default(),
        );
        let bitpacking_mode = bitpacking_mode
            .and_then(|value| value.try_to_string().ok())
            .unwrap_or_default();
        let zstd_min_string_length = settings::current_value(
            "zstd_min_string_length",
            &self.settings.read(),
            &SettingValues::default(),
        )
        .and_then(|value| value.as_i128())
        .map_or(4096, |length| length as usize);
        let variant_minimum_shredding_size = settings::current_value(
            "variant_minimum_shredding_size",
            &self.settings.read(),
            &SettingValues::default(),
        )
        .and_then(|value| value.as_i128())
        .map_or(30000, |size| size as i64);
        // `ForceVariantShredding::SetGlobal`: the type, each level of which can also hold what does not fit it
        let force_variant_shredding = settings::current_value(
            "debug_force_variant_shredding",
            &self.settings.read(),
            &SettingValues::default(),
        )
        .filter(|value| !value.is_null())
        .and_then(|value| value.try_to_string().ok())
        .filter(|text| !text.is_empty());
        let force_variant_shredding = match force_variant_shredding {
            Some(text) => {
                let ty = pintaildb_core::planner::binder::Binder::new(&self.catalog).type_from_name(&text)?;
                Some(pintaildb_common::variant::shredding::forced_shredded_type(&ty))
            }
            None => None,
        };
        // `AttachedDatabase::GetVacuumRebuildIndexThreshold`
        let vacuum_rebuild_indexes = file.vacuum_rebuild_indexes.unwrap_or_else(|| {
            settings::current_value(
                "vacuum_rebuild_indexes",
                &self.settings.read(),
                &SettingValues::default(),
            )
            .and_then(|value| value.as_i128())
            .map_or(0, |rows| rows as u64)
        });
        let setting = |name: &str| {
            settings::current_value(name, &self.settings.read(), &SettingValues::default()).is_some_and(|value| {
                value
                    .try_to_string()
                    .is_ok_and(|text| text.eq_ignore_ascii_case("true"))
            })
        };
        Ok(CheckpointSettings {
            vacuum_rebuild_indexes,
            metadata_reuse: setting("experimental_metadata_reuse"),
            force_column_metadata_reuse: setting("force_column_metadata_reuse"),
            optimistic_write: settings::current_value(
                "enable_optimistic_write",
                &self.settings.read(),
                &SettingValues::default(),
            )
            .is_none_or(|value| {
                !value
                    .try_to_string()
                    .is_ok_and(|text| text.eq_ignore_ascii_case("false"))
            }),
            variant_minimum_shredding_size,
            force_variant_shredding,
            zstd_min_string_length,
            storage_version: file.storage_version,
            keep_free_blocks: self.catalog.has_forks(),
            force,
            disabled_compression,
            bitpacking_mode,
            row_group_size: file.row_group_size,
            vacuum_tasks: if self.catalog.has_forks() { 0 } else { vacuum_tasks },
        })
    }

    /// `abort` is `debug_checkpoint_abort`, which belongs to the session that asked.
    fn write_checkpoint_with(&self, abort: &str) -> Result<()> {
        pintaildb_core::execution::profiler::time_metric("storage.checkpoint_latency", || {
            self.write_checkpoint_timed(abort)
        })
    }

    fn write_checkpoint_timed(&self, abort: &str) -> Result<()> {
        // `InMemoryCheckpointer`: an in-memory database has nothing to write, and its checkpoint is where
        // `debug_checkpoint_abort` stops one
        if self.file.is_none() && abort == "in_memory_checkpoint" {
            return Err(Error::new(
                ErrorKind::Io,
                "In-memory checkpoint aborted because of PRAGMA debug_checkpoint_abort flag",
            ));
        }
        let Some(file) = self.file.as_ref().filter(|_| self.file_access.is_none()) else {
            return Ok(());
        };
        if !self.changed.swap(false, AtomicOrdering::SeqCst) {
            return Ok(());
        }
        if self.checkpoint_refusal().is_some() {
            self.changed.store(true, AtomicOrdering::SeqCst);
            return Ok(());
        }
        let mut log = file.log.lock();
        let log_ref = &mut *log;
        let mut mark = |root: storage::metadata::MetaBlockPointer| log_ref.mark_checkpoint(&file.path, root);
        let settings = self.checkpoint_settings(file)?;
        let options = settings.options(abort);
        let result =
            storage::writer::write_checkpoint(&file.path, &file.buffer, &self.catalog, &file.name, options, &mut mark);
        match result {
            Ok(()) => {
                log.checkpointed(&self.catalog);
                Ok(())
            }
            Err(error) if error.kind == ErrorKind::Fatal => {
                drop(log);
                self.invalidate(&error.message);
                Err(error)
            }
            Err(error) => {
                self.changed.store(true, AtomicOrdering::SeqCst);
                Err(error)
            }
        }
    }

    /// Fails if this database takes no writes.
    fn check_writable(&self, statement: &Statement) -> Result<()> {
        if let Some(refusal) = self.write_refusal(statement_type_name(statement)) {
            return Err(refusal);
        }
        self.mark_changed();
        Ok(())
    }

    /// The next checkpoint has something to write.
    fn mark_changed(&self) {
        if self.file.is_some() && self.file_access.is_none() {
            self.changed.store(true, AtomicOrdering::SeqCst);
        }
    }

    /// Why a statement of type `statement_type` can't write this database, if it can't.
    fn write_refusal(&self, statement_type: &str) -> Option<Error> {
        Some(match self.file_access.as_ref()? {
            FileAccess::ReadOnly => Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Cannot execute statement of type \"{statement_type}\" on database \"{}\" which is attached in \
                     read-only mode!",
                    self.name
                ),
            ),
            FileAccess::NotWritten(reason) => Error::new(
                ErrorKind::Io,
                format!(
                    "This database can only be read: it could not be written as it was opened, and the changes in its \
                     write-ahead log stay there. If the disk is full, make room, then open it again.\nOriginal error: \
                     \"{reason}\""
                ),
            ),
            FileAccess::NotStored(reason) => Error::new(
                ErrorKind::DataCorruption,
                format!(
                    "This database can only be read: the changes in its write-ahead log can't be written to it, and \
                     stay there. To go on, copy what can be read to a new database.\nOriginal error: \"{reason}\""
                ),
            ),
            FileAccess::UnresolvedIndex(reason) => Error::new(
                ErrorKind::Catalog,
                format!("This database can only be read, as its log can't go on.\n{reason}"),
            ),
            FileAccess::WritesNotPorted => Error::not_implemented(
                "writing to this database file is not yet ported to pintaildb: it is from a version before \
                 v2.0.0, or it has an index of an extension",
            ),
        })
    }
}

/// The part of the memory limit that telling whether a column is unique may take while a query is planned.
const UNIQUE_CHECK_MEMORY_PART: usize = 32;

/// How the reason of a database starts that was invalidated as a commit could not be written to its log.
const LOG_FAILED: &str = "Failed to write the WAL";

/// Pragmas that only switch the C++ baseline's debug verification, profiling, progress output or
/// checkpointing, none of which changes a result; pintail runs them as no-ops.
/// The pragma functions C++ registers (`PragmaFunctions` and `PragmaQueries`).
const PRAGMA_FUNCTIONS: &[&str] = &[
    "table_info",
    "storage_info",
    "metadata_info",
    "show_tables",
    "show_tables_expanded",
    "show_databases",
    "database_list",
    "collations",
    "show",
    "version",
    "extension_versions",
    "platform",
    "database_size",
    "functions",
    "import_database",
    "copy_database",
    "user_agent",
    "enable_profile",
    "enable_profiling",
    "disable_profile",
    "disable_profiling",
    "enable_verification",
    "disable_verification",
    "verify_parallelism",
    "disable_verify_parallelism",
    "enable_object_cache",
    "disable_object_cache",
    "enable_optimizer",
    "disable_optimizer",
    "force_checkpoint",
    "enable_progress_bar",
    "disable_progress_bar",
    "enable_print_progress_bar",
    "disable_print_progress_bar",
    "enable_checkpoint_on_shutdown",
    "disable_checkpoint_on_shutdown",
    "json_execute_serialized_sql",
    "add_parquet_key",
    "tpch",
    "tpcds",
];

/// The PRAGMAs that change the configuration, which `lock_configuration` refuses.
const CONFIGURING_PRAGMAS: &[&str] = &[
    "enable_profiling",
    "enable_profile",
    "disable_profiling",
    "disable_profile",
    "verify_parallelism",
    "disable_verify_parallelism",
    "force_checkpoint",
    "enable_checkpoint_on_shutdown",
    "disable_checkpoint_on_shutdown",
];

/// The table functions that change the configuration, which `lock_configuration` refuses.
const CONFIGURING_CALLS: &[&str] = &[
    "enable_profiling",
    "disable_profiling",
    "enable_logging",
    "disable_logging",
    "add_grammar_extension",
    "remove_grammar_extension",
];

/// The no-op pragmas that warn they are deprecated (`WarnDeprecatedPragma`).
const DEPRECATED_PRAGMAS: &[&str] = &[
    "enable_verification",
    "disable_verification",
    "enable_object_cache",
    "disable_object_cache",
];

/// `Binder::BindPragma`: the error of a PRAGMA no pragma function has (the logging functions are table functions).
fn unknown_pragma(name: &str) -> Option<Error> {
    if ["enable_logging", "disable_logging", "truncate_pintaildb_logs"]
        .iter()
        .any(|f| f.eq_ignore_ascii_case(name))
    {
        return Some(Error::new(
            ErrorKind::Catalog,
            format!(
                "Pragma Function with name \"{name}\" does not exist, but a table function with the same \
                 name exists, try `CALL \"{name}\"(...)`"
            ),
        ));
    }
    if PRAGMA_FUNCTIONS
        .iter()
        .chain(NO_OP_PRAGMAS)
        .any(|f| f.eq_ignore_ascii_case(name))
    {
        return None;
    }
    Some(Error::new(
        ErrorKind::Catalog,
        format!("Pragma Function with name {name} does not exist!"),
    ))
}

/// Lets plan fragments name the functions the optimizer makes (`planner::fragment::register_functions`).
fn register_fragment_functions() {
    pintaildb_core::planner::fragment::register_functions(pintaildb_core::optimizer::internal_function);
}

const NO_OP_PRAGMAS: &[&str] = &[
    "force_checkpoint",
    "enable_verification",
    "disable_verification",
    "verify_external",
    "disable_verify_external",
    "verify_serializer",
    "disable_verify_serializer",
    "verify_parallelism",
    "disable_verify_parallelism",
    "enable_object_cache",
    "disable_object_cache",
];

/// The version new database files are written in: `storage_compatibility_version`, or the default.
fn default_storage_version(settings: Option<&Arc<RwLock<SettingValues>>>) -> StorageVersion {
    settings
        .and_then(|settings| {
            settings::current_value(
                "storage_compatibility_version",
                &settings.read(),
                &SettingValues::default(),
            )
        })
        .and_then(|value| value.try_to_string().ok())
        .and_then(|name| StorageVersion::from_name(&name))
        .unwrap_or(StorageVersion::DEFAULT)
}

/// Fails if an index depends on the macro `name`.
fn macro_is_free(schema: &SchemaCatalogEntry, name: &str) -> Result<()> {
    match schema.index_using_macro(name) {
        Some(index) => Err(Error::new(
            ErrorKind::Dependency,
            format!(
                "Cannot drop entry \"{name}\" because there are entries that depend on it.\nindex \"{index}\" depends on macro function \"{name}\"."
            ),
        )),
        None => Ok(()),
    }
}

/// `Catalog::LookupEntry` of an entry whose schema is missing: a table, or anything in a nested
/// schema, names the schema; another entry is just missing.
fn missing_schema(error: Error, kind: &str, name: &QualifiedName) -> Error {
    if error.kind != ErrorKind::Catalog || !error.message.starts_with("Schema with name") {
        return error;
    }
    let schemas: Vec<&String> = name.qualification.iter().filter(|q| !q.is_empty()).collect();
    if kind == "Table" || schemas.len() > 1 {
        let schema = schemas.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(".");
        return Error::new(
            ErrorKind::Catalog,
            format!(
                "{kind} with name \"{schema}.{}\" does not exist because schema \"{schema}\" does not exist.",
                name.name
            ),
        );
    }
    missing_entry(kind, &name.name)
}

/// The names of the `$name` parameters in the text of a statement, outside of string literals and
/// quoted identifiers, lowercase.
fn parameter_names(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut names = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"') => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        if bytes.get(i + 1) == Some(&quote) {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    i += 1;
                }
            }
            b'$' => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                    end += 1;
                }
                if end > start {
                    names.push(sql[start..end].to_lowercase());
                }
                i = end.max(i + 1) - 1;
            }
            _ => {}
        }
        i += 1;
    }
    names
}

/// The name of the type `e` casts to, if it names one.
fn cast_type_name(e: &Expr) -> Option<&QualifiedName> {
    match &e.kind {
        ExprKind::Cast {
            target: pintaildb_parser::ast::CastType::Parsed(target),
            ..
        } => match &target.kind {
            ExprKind::Type(ty) => Some(&ty.name),
            _ => None,
        },
        _ => None,
    }
}

/// `RemotePushdownOptimizer::StripCatalogName`: `database` taken off the names of `query` that start with it.
fn strip_view_catalog(query: &mut pintaildb_parser::ast::SelectStatement, database: &str, catalog: &Catalog) {
    // (a schema of the same name is what the name is, not the database)
    if database.is_empty() || catalog.get_schema(database).is_some() {
        return;
    }
    let names_database = |qualification: &[String]| {
        qualification
            .first()
            .is_some_and(|first| first.eq_ignore_ascii_case(database))
    };
    pintaildb_core::planner::statement_names::for_each_query_table_name(&mut query.node, &mut |name| {
        if names_database(&name.qualification) {
            name.qualification.remove(0);
        }
    });
    let mut strip = |e: &mut Expr| match &mut e.kind {
        // `db.t.c` and longer: a two-part name is a table's column or a struct's field
        ExprKind::ColumnRef(names) if names.len() >= 3 && names_database(names) => {
            names.remove(0);
        }
        ExprKind::Function(function) if names_database(&function.name.qualification) => {
            function.name.qualification.remove(0);
        }
        ExprKind::Window(window) if names_database(&window.name.qualification) => {
            window.name.qualification.remove(0);
        }
        _ => {}
    };
    pintaildb_parser::transformer::visit_all_query_node_exprs_mut(&mut query.node, &mut |e: &mut Expr| {
        pintaildb_parser::transformer::visit_expr_mut(e, &mut strip);
    });
}

/// The first schema along the search path that `has` what an unqualified DROP names.
fn search_path_schema(catalog: &Catalog, has: impl Fn(&SchemaCatalogEntry) -> bool) -> Option<String> {
    pintaildb_core::catalog::search_schemas()
        .into_iter()
        .find(|schema| catalog.get_schema(schema).is_some_and(|schema| has(&schema)))
}

/// `ErrorData::AddErrorLocation` with `QueryErrorContext::Format`: the message, and the line of `query` the error is
/// at with a caret under it. The position is used up.
/// Runs `run`, and makes a panic in it an internal error (`InternalException`) instead of letting it unwind into the
/// caller: a panic is a bug in the engine, and it fails the statement that hit it rather than the program, or leaves
/// a caller waiting for a result that never comes. The work the threads did for it panics here too, as
/// [`std::thread::scope`] and rayon's scopes pass a panic of their tasks on to the thread that waits for them.
pub(crate) fn catch_panic<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|panic| Err(panic_error(&*panic)))
}

/// The internal error that a panic with `payload` is.
pub fn panic_error(payload: &(dyn std::any::Any + Send)) -> Error {
    let message = payload
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without a message".to_string());
    Error::new(ErrorKind::Internal, message)
}

pub fn with_error_location(error: &Error, query: &str) -> Error {
    let mut error = error.clone();
    let Some(location) = error.position.take() else {
        return error;
    };
    let message = error.message.clone();
    if location >= query.len() {
        return error;
    }
    const MAX_LINE_RENDER_WIDTH: usize = 120;
    let bytes = query.as_bytes();
    let mut start = 0;
    let mut line_number = 1;
    for i in 0..location {
        let newline = match bytes[i] {
            b'\r' => i + 1 >= location || bytes[i + 1] != b'\n',
            b'\n' => true,
            _ => false,
        };
        if newline {
            line_number += 1;
            start = i + 1;
        }
    }
    let end = query[location..]
        .find(['\n', '\r'])
        .map(|p| p + location)
        .unwrap_or(query.len());
    // the characters of the line, with their widths and positions
    let line = &query[start..end];
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let widths: Vec<usize> = chars.iter().map(|(_, c)| char_width(*c)).collect();
    let is_break = |c: char| c.is_ascii_whitespace() || "+-*/%<>=!~^&|,()[]{};:".contains(c);
    let epos = chars
        .iter()
        .position(|(p, _)| *p >= location - start)
        .unwrap_or(chars.len());
    let mut spos = 0;
    let mut render_start = start;
    let mut render_end = end;
    let mut truncate_beginning = false;
    let mut truncate_end = false;
    let mut width = 0;
    let mut i = epos;
    while i > 0 {
        width += widths.get(i).copied().unwrap_or(1);
        if width >= MAX_LINE_RENDER_WIDTH / 2 {
            let scan_start = i.saturating_sub(4);
            let scan_end = (i + 4).min(epos);
            if let Some(k) = (scan_start..scan_end).find(|&k| is_break(chars[k].1)) {
                i = k;
            }
            truncate_beginning = true;
            render_start = start + chars[i].0;
            spos = i;
            break;
        }
        i -= 1;
    }
    width = 0;
    let mut i = epos;
    while i < chars.len() {
        width += widths[i];
        if width >= MAX_LINE_RENDER_WIDTH / 2 {
            let scan_start = if i > epos + 4 { i - 4 } else { epos };
            let scan_end = (i + 4).min(chars.len());
            if let Some(k) = (scan_start..scan_end).find(|&k| is_break(chars[k].1)) {
                i = k;
            }
            truncate_end = true;
            render_end = start + chars[i].0;
            break;
        }
        i += 1;
    }
    let indicator = format!("LINE {line_number}: ");
    let begin = if truncate_beginning { "..." } else { "" };
    let finish = if truncate_end { "..." } else { "" };
    let caret_offset: usize =
        widths[spos..epos.min(widths.len())].iter().sum::<usize>() + indicator.len() + begin.len();
    // the carets span the location's length, within the line, and are at least one
    let error_end = location - start + error.length;
    let line_end = end - start;
    let carets = chars[epos.min(chars.len())..]
        .iter()
        .zip(&widths[epos.min(widths.len())..])
        .take_while(|((position, _), _)| *position < error_end && *position < line_end)
        .map(|(_, width)| width)
        .sum::<usize>()
        .max(1);
    error.length = 0;
    error.message = format!(
        "{message}\n\n{indicator}{begin}{}{finish}\n{}{}",
        &query[render_start..render_end],
        " ".repeat(caret_offset),
        "^".repeat(carets)
    );
    error
}

fn char_width(c: char) -> usize {
    let mut buffer = [0u8; 4];
    pintaildb_common::render_width::render_width(c.encode_utf8(&mut buffer))
}

/// `LogicalCopyToFile::ToSQL`: the COPY with the format of the function that writes it, the options that only that
/// format reads as given, and the sink options again as binding resolved them (`BindCopyTo`'s parse of the options,
/// `ResolveCopyToOptions`), in sorted order.
fn resolved_copy_options(
    copy: &pintaildb_parser::ast::CopyInfo,
    kind: &pintaildb_core::planner::logical::LogicalOperatorKind,
) -> pintaildb_parser::ast::CopyInfo {
    use pintaildb_core::planner::logical::LogicalOperatorKind as K;
    use pintaildb_parser::ast::{Expr, ExprKind, Literal, LiteralKind};
    // the function that writes: the format given, or the one binding fell back to
    let format = match kind {
        _ if copy.format_given && !copy.format.is_empty() => copy.format.to_lowercase(),
        K::CopyToParquet { .. } => "parquet".to_string(),
        K::CopyToFile { options, .. } if options.json_names.is_some() => "json".to_string(),
        _ => "csv".to_string(),
    };
    let extension = format.clone();
    let truthy = |values: &[Literal]| match values.first() {
        None => true,
        Some(literal) => match literal.kind {
            LiteralKind::Boolean | LiteralKind::String => literal.text.eq_ignore_ascii_case("true"),
            LiteralKind::Integer | LiteralKind::Numeric => !literal.text.trim_start_matches('0').is_empty(),
            _ => false,
        },
    };
    let text = |values: &[Literal]| values.first().map(|literal| literal.text.clone()).unwrap_or_default();
    // the names a list option names: columns, or strings
    fn names(expr: &Expr) -> Vec<String> {
        match &expr.kind {
            ExprKind::Function(function) if matches!(function.name.name.as_str(), "row" | "list_value") => function
                .args
                .iter()
                .flat_map(|argument| names(&argument.expr))
                .collect(),
            ExprKind::ColumnRef(parts) => parts.last().cloned().into_iter().collect(),
            ExprKind::Constant(literal) => vec![literal.text.clone()],
            _ => Vec::new(),
        }
    }
    let mut format_options: Vec<(String, Vec<Literal>)> = Vec::new();
    let mut format_parsed: Vec<(String, Option<Expr>)> = Vec::new();
    let mut given: std::collections::HashMap<String, Vec<Literal>> = std::collections::HashMap::new();
    let mut lists: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    const SINK: [&str; 23] = [
        "use_tmp_file",
        "overwrite_or_ignore",
        "overwrite",
        "append",
        "filename_pattern",
        "file_extension",
        "per_thread_output",
        "batch_size",
        "row_group_size",
        "batch_size_bytes",
        "row_group_size_bytes",
        "file_size_bytes",
        "batches_per_file",
        "row_groups_per_file",
        "partition_by",
        "order_by",
        "return_files",
        "preserve_order",
        "return_stats",
        "return_column_types",
        "write_partition_columns",
        "write_empty_file",
        "hive_file_pattern",
    ];
    for (name, values) in &copy.options {
        let name = name.to_lowercase();
        if !SINK.contains(&name.as_str()) {
            format_options.push((name, values.clone()));
            continue;
        }
        if matches!(name.as_str(), "partition_by" | "order_by") {
            lists.insert(name, values.iter().map(|literal| literal.text.clone()).collect());
        } else {
            given.insert(name, values.clone());
        }
    }
    for (name, expr) in &copy.parsed_options {
        let name = name.to_lowercase();
        match expr {
            Some(expr) if matches!(name.as_str(), "partition_by" | "order_by") => {
                lists.insert(name, names(expr));
            }
            _ => format_parsed.push((name, expr.clone())),
        }
    }
    let flag = |name: &str| given.get(name).is_some_and(|values| truthy(values));
    let mut sink: Vec<(String, Vec<Literal>)> = Vec::new();
    let mut set = |name: &str, value: Literal| sink.push((name.to_string(), vec![value]));
    let partitioned = lists.get("partition_by").is_some_and(|names| !names.is_empty());
    let ordered = lists.get("order_by").is_some_and(|names| !names.is_empty());
    let rotates = ["file_size_bytes", "batches_per_file", "row_groups_per_file"]
        .iter()
        .any(|name| given.contains_key(*name));
    // `ResolveUseTmpFile`, which these modes resolve to false
    if !(flag("per_thread_output") || rotates || partitioned || ordered) {
        let remote = copy.file_path.contains("://");
        let use_tmp_file = match given.get("use_tmp_file") {
            _ if remote => false,
            Some(values) => truthy(values),
            None => copy.file_path != "/dev/stdout" && std::path::Path::new(&copy.file_path).exists(),
        };
        set("use_tmp_file", Literal::boolean(use_tmp_file));
    }
    // the last of OVERWRITE_OR_IGNORE, OVERWRITE and APPEND that is true
    let mut filename_pattern = given.get("filename_pattern").map(|values| text(values));
    for name in ["overwrite_or_ignore", "overwrite", "append"] {
        if flag(name) {
            if name == "append" && filename_pattern.is_none() {
                filename_pattern = Some("{uuid}".to_string());
            }
            set(name, Literal::boolean(true));
        }
    }
    if let Some(pattern) = filename_pattern.filter(|pattern| pattern != "data_{i}") {
        set("filename_pattern", Literal::string(pattern));
    }
    if let Some(values) = given.get("file_extension")
        && text(values) != extension
    {
        set("file_extension", Literal::string(text(values)));
    }
    if flag("per_thread_output") {
        set("per_thread_output", Literal::boolean(true));
    }
    for (names_given, name) in [
        (&["row_group_size", "batch_size"][..], "row_group_size"),
        (
            &["row_group_size_bytes", "batch_size_bytes"][..],
            "row_group_size_bytes",
        ),
        (&["row_groups_per_file", "batches_per_file"][..], "row_groups_per_file"),
        (&["file_size_bytes"][..], "file_size_bytes"),
    ] {
        if let Some(values) = names_given.iter().find_map(|n| given.get(*n)) {
            set(name, values[0].clone());
        }
    }
    if partitioned {
        let columns = lists["partition_by"]
            .iter()
            .map(|name| Literal::string(name.clone()))
            .collect();
        sink.push(("partition_by".into(), columns));
        if flag("write_partition_columns") {
            sink.push(("write_partition_columns".into(), vec![Literal::boolean(true)]));
        }
        if given.get("hive_file_pattern").is_some_and(|values| !truthy(values)) {
            sink.push(("hive_file_pattern".into(), vec![Literal::boolean(false)]));
        }
    }
    if given.get("write_empty_file").is_some_and(|values| !truthy(values)) {
        sink.push(("write_empty_file".into(), vec![Literal::boolean(false)]));
    }
    if ordered {
        // `ParseOrderByColumns`: a column, ASC unless DESC, NULLS LAST unless NULLS FIRST
        let entries = lists["order_by"]
            .iter()
            .map(|entry| {
                let words: Vec<String> = entry.split_whitespace().map(str::to_uppercase).collect();
                let column = entry.split_whitespace().next().unwrap_or_default();
                let order = if words.iter().any(|w| w == "DESC") {
                    "DESC"
                } else {
                    "ASC"
                };
                let nulls = if words.windows(2).any(|w| w[0] == "NULLS" && w[1] == "FIRST") {
                    "NULLS FIRST"
                } else {
                    "NULLS LAST"
                };
                Literal::string(format!(
                    "{} {order} {nulls}",
                    pintaildb_parser::ast::sql_identifier(column)
                ))
            })
            .collect();
        sink.push(("order_by".into(), entries));
    }
    if let Some(values) = given.get("preserve_order") {
        sink.push(("preserve_order".into(), vec![Literal::boolean(truthy(values))]));
    }
    // `GetCopyFunctionBaseReturnType`: RETURN_STATS over RETURN_FILES
    if flag("return_stats") {
        sink.push(("return_stats".into(), vec![Literal::boolean(true)]));
    } else if flag("return_files") {
        sink.push(("return_files".into(), vec![Literal::boolean(true)]));
    }
    if flag("return_column_types") {
        sink.push(("return_column_types".into(), vec![Literal::boolean(true)]));
    }
    let mut resolved = copy.clone();
    resolved.format = format;
    resolved.format_given = true;
    format_options.extend(sink);
    resolved.options = format_options;
    resolved.parsed_options = format_parsed;
    resolved
}

/// `StringUtil::ExceptionToJSONMap`: the error as a JSON object, with its position.
fn error_as_json(error: &Error) -> Error {
    if error.message.starts_with('{') {
        return error.clone();
    }
    let text = |s: &str| {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    };
    let mut fields = vec![
        format!("{}:{}", text("exception_type"), text(error.kind.name())),
        format!("{}:{}", text("exception_message"), text(&error.message)),
    ];
    // `Exception::InitializeExtraInfo`: the subtype of the exceptions that set one; each of these messages comes from
    // the one constructor of C++ that sets its subtype
    let message = error.message.as_str();
    let subtype = match error.kind {
        ErrorKind::Parser if message.starts_with("syntax error at") => Some("SYNTAX_ERROR"),
        ErrorKind::Binder if message.starts_with("Referenced column ") && message.contains(" not found") => {
            Some("COLUMN_NOT_FOUND")
        }
        ErrorKind::Binder if message.starts_with("No function matches the given name and argument types") => {
            Some("NO_MATCHING_FUNCTION")
        }
        ErrorKind::Catalog if message.contains(" with name ") && message.contains(" does not exist") => {
            Some("MISSING_ENTRY")
        }
        _ => None,
    };
    if let Some(subtype) = subtype {
        fields.push(format!("{}:{}", text("error_subtype"), text(subtype)));
    }
    if let Some(position) = error.position {
        fields.push(format!("{}:{}", text("position"), text(&position.to_string())));
    }
    let mut converted = error.clone();
    converted.message = format!("{{{}}}", fields.join(","));
    converted.position = None;
    converted
}

/// A fully materialized result (`MaterializedQueryResult`).
#[derive(Debug)]
pub struct MaterializedQueryResult {
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    /// the rows, in memory and, past what `memory_limit` let the query keep there, in temporary files
    pub collection: ResultCollection,
    /// what the rows in memory take of `memory_limit` (COLUMN_DATA) while the result is kept
    memory: Option<storage::buffer_pool::Offloadable>,
}

impl MaterializedQueryResult {
    /// Counts what the rows take in `pool`, as COLUMN_DATA, while the result is kept: C++ keeps a result in blocks
    /// of the buffer manager, which it writes to a temporary file when the pool needs room
    /// ([`storage::buffer_pool::Offloadable`]).
    fn count_memory(&mut self, pool: &Arc<storage::buffer_pool::BufferPool>) {
        let bytes = self.collection.memory_bytes();
        // less than a block goes uncounted, as clients that stream a result (the CLI) keep no more than that
        if bytes < storage::block_manager::DEFAULT_BLOCK_ALLOC_SIZE as usize {
            return;
        }
        let mut memory =
            storage::buffer_pool::Offloadable::new(pool.clone(), pintaildb_common::memory_tag::MemoryTag::ColumnData);
        let limit = memory.operators_limit();
        memory.set(bytes, limit);
        self.memory = Some(memory);
    }

    pub fn row_count(&self) -> usize {
        self.collection.len()
    }

    pub fn column_count(&self) -> usize {
        self.types.len()
    }

    /// The value at `column`, `row` (`GetValue`). A row in a temporary file that can't be read gives NULL; use
    /// [`Self::try_value`] to see why.
    pub fn value(&self, column: usize, row: usize) -> Value {
        self.try_value(column, row)
            .unwrap_or_else(|_| Value::null(self.types[column].clone()))
    }

    /// The value at `column`, `row`, or the error of reading it from a temporary file.
    pub fn try_value(&self, column: usize, row: usize) -> Result<Value> {
        self.collection.get_value(column, row)
    }
}

/// What a call wants of the result of its last statement, if that is a SELECT, other than all its rows.
#[derive(Debug)]
enum ResultRequest {
    /// the rows sent as the query gives them (`ClientContext::PendingQuery` with `allow_stream_result`)
    Stream(ResultSender),
    /// this many rows at each end of the result, and the count of the others
    Ends(usize),
}

/// A connection's state (`ClientContext`).
#[derive(Debug)]
pub struct ClientContext {
    db: Arc<DatabaseInstance>,
    /// What the connection was made to, which holds what is attached.
    home: Arc<DatabaseInstance>,
    /// the default database of a statement running now that was routed to `db`: the names of other
    /// databases left in it are bound there by name, not routed again
    routed_from: Option<String>,
    /// whether the statement that runs is the body of a trigger that is not temporary
    in_trigger_body: bool,
    /// the database the statement being run writes, if it writes one that is not temporary
    statement_writes: Option<String>,
    /// the type of the statement being run, if it advances the sequences it calls (`advances_sequences`)
    sequence_statement: Option<&'static str>,
    /// the database the sequences of the statement being run write (`SessionValues::sequence_writes`)
    sequence_writes: Arc<std::sync::Mutex<Option<String>>>,
    /// identifies the connection among the database's connections
    id: u64,
    /// `ClientContext::interrupt_state`: set from another thread to stop the running query
    interrupt: pintaildb_core::execution::interrupt::InterruptHandle,
    /// whether `interrupt` is the handle of a caller's run, which no statement of the run clears as it starts
    interrupt_of_run: bool,
    /// the statement ran side-effecting CTEs before what is planned now, which its statistics don't see
    after_dml_ctes: bool,
    /// the transaction BEGIN started (`TransactionContext`); without one, each statement is its
    /// own (auto-commit)
    transaction: Option<ActiveTransaction>,
    /// session settings (`ClientConfig`)
    settings: SettingValues,
    /// the statements of PREPARE (`ClientData::prepared_statements`)
    prepared_statements: HashMap<String, Arc<PreparedStatementData>>,
    /// the parameters of the prepared statement running now
    parameters: Option<Arc<ParameterValues>>,
    /// while a prepared statement runs, the `default_collation` it was prepared with
    prepared_collation: Option<String>,
    /// what SET VARIABLE set (`ClientConfig::user_variables`), by lower-case name
    variables: HashMap<String, Value>,
    /// `CatalogSearchPath::set_paths`: what `SET schema`, `SET search_path` and `USE` set
    search_path: Vec<SearchEntry>,
    /// `ClientContext::GetCurrentQuery`: the text of the query that runs
    current_query: String,
    /// when parsing the text of the query started and ended (`parser.total_time`)
    parse_span: Option<(std::time::Instant, std::time::Instant)>,
    /// the bounds of the timing metrics of the statement being profiled, which the `Metrics` log gives
    metric_bounds: Vec<(&'static str, std::time::Instant, std::time::Instant)>,
    /// the rows of an `Appender` that is flushing
    appended: Option<pintaildb_core::planner::binder::AppendedRows>,
    /// the name the statement an appender flushes with reads its rows under (`BaseAppender::ParseStatement`'s CTE)
    appended_name: Option<String>,
    /// `DBConfig::replacement_scans` of this connection
    replacement_scans: pintaildb_core::planner::binder::ReplacementScans,
    /// `ConnectionSecretStorage`: the secrets `CREATE SECRET ... IN connection` made, which only
    /// this connection sees
    connection_secrets: secret::ConnectionSecrets,
    /// an internal connection an external resource callback runs on, within a statement of another connection,
    /// or the statements an extension's PRAGMA runs: that statement holds the locks of the database already
    nested: bool,
    /// what the tables of the `dbgen` and `dsdgen` calls of the statement that runs were before, for it to undo them
    /// if it fails
    generated: pintaildb_core::catalog::GeneratedTables,
    /// of a statement that has the lock to read only: set when binding it finds that it calls `dbgen` or `dsdgen`
    reading_only: Option<Arc<AtomicBool>>,
    /// what a call wants of the result of its last statement other than all its rows, until that statement starts
    result_request: Option<ResultRequest>,
    /// what is wanted of the result of the SELECT running now, until its result collector takes it
    result_target: Option<ResultRequest>,
    /// `MetaTransaction::UseDatabase`: the attached databases that the running statement found by name, which a DETACH
    /// closes only once it has ended
    used: Arc<Mutex<Vec<Arc<DatabaseInstance>>>>,
    /// the other databases that the running statement reads, as they were when it first did
    others: Arc<other_databases::OtherDatabases>,
    /// whether the running statement found the connection's first database by name
    used_home: Arc<AtomicBool>,
    /// what the streamed query that runs reads its tables by
    snapshot: Option<Arc<pintaildb_core::execution::snapshot::QuerySnapshot>>,
    /// its temporary objects, which the `temp` catalog holds in C++
    temp: Arc<SchemaCatalogEntry>,
    /// where a client reads what the connection holds, if it asked to
    session_watch: Option<session::SessionWatch>,
    /// the connection's logger (`ClientContext::logger`), which `write_log` finds by its id
    log_target: Arc<pintaildb_core::logging::LogTarget>,
    log_target_id: u64,
    http_states: HttpStates,
    /// the query running now (`TransactionContext::GetActiveQuery`)
    query_id: u64,
    /// the transaction number of the statement running now
    statement_transaction: u64,
    /// `ClientConfig::enable_profiler`: whether queries are profiled, in the `enable_profiling` format
    profiling: bool,
    /// the tables whose triggers are running, which run no triggers again (`trigger_expanded_tables`)
    trigger_tables: Vec<String>,
    /// what the plan of the statement being profiled did: its phases and its operators
    pending_profile: Option<PendingProfile>,
    /// `QueryProfiler::GetResult` of the last statement profiled with a plan (`HasRoot`), until the next one starts
    last_profile: Option<Arc<pintaildb_core::execution::profiler::ProfileResult>>,
    /// of the statement EXPLAIN ANALYZE ran: its profile tree, what the profiler saw, and how long it took
    analyzed_profile: Option<(
        Option<pintaildb_core::execution::profiler::ProfileNode>,
        Arc<pintaildb_core::execution::profiler::OperatorProfiler>,
        std::time::Duration,
    )>,
    /// EXPLAIN ANALYZE asks the statement it runs to keep the tree of its plan, with what each operator did
    capture_analyzed: bool,
    /// the most levels a plan of the statement EXPLAIN shows has, to make room for on the stack
    /// ([`stack::with_levels`])
    plan_levels: usize,
    analyzed: Option<explain::ExplainNode>,
    /// the workers that the fragments of this connection's queries run on (`docs/DISTRIBUTED.md` §7); none runs
    /// them in this connection's process
    workers: Option<Arc<dyn pintaildb_core::execution::exchange::workers::Workers>>,
}

/// `FileSystem::ExtractExtension`: what follows the last `.` of the file's name.
fn file_extension(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((_, extension)) => extension.to_string(),
        None => String::new(),
    }
}

/// `LookupProfilerPrintFormat`: the formats a profile or plan can be rendered in.
fn check_print_format(given: &str) -> Result<()> {
    const FORMATS: [&str; 11] = [
        "default",
        "text",
        "query_tree",
        "query_tree_optimizer",
        "no_output",
        "json",
        "html",
        "graphviz",
        "yaml",
        "mermaid",
        "compact",
    ];
    if FORMATS.contains(&given.to_lowercase().as_str()) {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::InvalidInput,
        format!(
            "\"{given}\" is not a valid FORMAT argument, valid options are: {}",
            FORMATS.join(", ")
        ),
    ))
}

/// The phases (with their times) and the operator tree of a profiled statement.
type PendingProfile = (
    Vec<(String, std::time::Duration)>,
    Option<pintaildb_core::execution::profiler::ProfileNode>,
);

/// A transaction started with BEGIN.
#[derive(Debug)]
struct ActiveTransaction {
    /// What `txid_current` says (`global_transaction_id`): the number of the BEGIN that started
    /// it, which ran in a transaction of its own that became this one.
    number: u64,
    read_only: bool,
    /// a statement failed in a way that leaves only ROLLBACK (`ValidChecker`)
    invalidated: bool,
    /// the transaction's `TransactionInvalidationPolicy`
    invalidation_policy: String,
    /// What it sees of each database it touched. Going away is what rolls it back.
    forks: Vec<(Arc<DatabaseInstance>, Fork)>,
    /// those of `forks` that a statement of another database read
    only_read: Vec<Arc<DatabaseInstance>>,
    /// the databases it attached, which a rollback detaches again
    attached: Vec<Arc<DatabaseInstance>>,
    /// `MetaTransaction::modified_database`: the one database it wrote to
    modified: Option<Arc<DatabaseInstance>>,
    /// `MetaTransaction::start_timestamp`, in microseconds since the epoch: what `now()` says
    started: i64,
    /// what it changed of the secrets in memory and of the connection, which a rollback undoes
    secret_undo: Vec<secret::SecretUndo>,
}

impl ActiveTransaction {
    /// Whether there is nothing to commit to the database of `forks[at]`: statements of others read it, and that is all.
    /// (The first one has the temporary objects.)
    fn only_read(&self, at: usize) -> bool {
        let (database, fork) = &self.forks[at];
        let is = |other: &Arc<DatabaseInstance>| Arc::ptr_eq(other, database);
        at > 0 && !fork.dirty && !self.modified.as_ref().is_some_and(is) && self.only_read.iter().any(is)
    }

    /// `ClientContext::ApplyInvalidationPolicy`: any error ends a transaction, unless its policy
    /// spares the errors that cannot have changed anything (`Exception::InvalidatesTransaction`).
    fn apply_invalidation_policy(&mut self, kind: ErrorKind) {
        let syntactic = matches!(
            kind,
            ErrorKind::Binder
                | ErrorKind::Catalog
                | ErrorKind::Connection
                | ErrorKind::ParameterNotAllowed
                | ErrorKind::Parser
                | ErrorKind::Permission
                | ErrorKind::ResourceInUse
        );
        if !(syntactic && self.invalidation_policy == "SYNTACTIC_ERRORS_DO_NOT_INVALIDATE") {
            self.invalidated = true;
        }
    }
}

/// Whether `function` is `checkpoint` or `force_checkpoint`, and if so whether it forces, and of
/// which database.
fn checkpoint_call(function: &Expr) -> Option<(bool, Option<&Expr>)> {
    let ExprKind::Function(call) = &function.kind else {
        return None;
    };
    let name = call.name.name.to_lowercase();
    if !matches!(name.as_str(), "checkpoint" | "force_checkpoint") || call.args.len() > 1 {
        return None;
    }
    Some((name == "force_checkpoint", call.args.first().map(|a| &a.expr)))
}

/// Whether a statement changes the database (`StatementProperties::IsReadOnly`).
fn is_write(statement: &Statement) -> bool {
    match statement {
        Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_)
        | Statement::Drop(_)
        | Statement::Alter(_) => true,
        Statement::Copy(info) => info.is_from,
        Statement::CopyDatabase { .. } => true,
        // temporary objects are private to the connection
        Statement::CreateTable(info) => !info.temporary,
        Statement::Create(info) => !info.temporary,
        _ => false,
    }
}

/// `SET` / `RESET` of a setting or a session variable (and the PRAGMAs that are one): they change no database. The
/// settings have a lock of their own, and a session variable is the session's (`ClientConfig::user_variables`).
fn sets_variable(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::SetVariable { .. } | Statement::ResetVariable { .. }
    )
}

/// The name of the table (or other entry) a statement that `is_write` writes, as written.
fn written_name(statement: &Statement) -> Option<&QualifiedName> {
    fn in_table(table: &pintaildb_parser::ast::TableRef) -> Option<&QualifiedName> {
        match &table.kind {
            pintaildb_parser::ast::TableRefKind::BaseTable { name, .. } => Some(name),
            _ => None,
        }
    }
    match statement {
        Statement::Insert(insert) => Some(&insert.table),
        Statement::Update(update) => in_table(&update.table),
        Statement::Delete(delete) => in_table(&delete.table),
        Statement::CreateTable(info) if !info.temporary => Some(&info.name),
        Statement::Merge(merge) => in_table(&merge.target),
        Statement::Copy(info) if info.is_from => Some(&info.table),
        Statement::Explain { statement, .. } => written_name(statement),
        // the name they give first is that of what they write
        Statement::Create(_) | Statement::Drop(_) | Statement::Alter(_) => None,
        // these write no table, or find its database themselves
        Statement::CreateTable(_)
        | Statement::Copy(_)
        | Statement::Select(_)
        | Statement::Vacuum { .. }
        | Statement::Transaction { .. }
        | Statement::Call(_)
        | Statement::SetVariable { .. }
        | Statement::ResetVariable { .. }
        | Statement::Pragma(_)
        | Statement::Prepare { .. }
        | Statement::Execute { .. }
        | Statement::Deallocate(_)
        | Statement::Detach { .. }
        | Statement::CopyDatabase { .. }
        | Statement::Export { .. }
        | Statement::Attach(_)
        | Statement::Load(_)
        | Statement::ExternalResource(_)
        | Statement::Connect(_)
        | Statement::Disconnect
        | Statement::UpdateExtensions(_)
        | Statement::Multi(_) => None,
    }
}

/// Where the entry is that a statement writes: the database that `StatementProperties::RegisterDBModify` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteTarget {
    /// among the temporary entries, which are the connection's own
    Temporary,
    /// in the database the statement runs in
    Stored,
    /// there is no such entry: the statement does nothing (`IF EXISTS`) or fails, and writes no database
    Missing,
}

/// The schema that has the entry of type `entry_type` (as `DROP` and `COMMENT ON` name it) which `name` names: without a
/// schema the first on the search path, which the temporary one comes ahead of.
fn entry_schema(catalog: &Catalog, entry_type: &str, name: &QualifiedName) -> Option<Arc<SchemaCatalogEntry>> {
    let has_entry = |schema: &Arc<SchemaCatalogEntry>| match entry_type {
        "SEQUENCE" => schema.get_sequence(&name.name).is_some(),
        "TYPE" => schema.get_type(&name.name).is_some(),
        "INDEX" => schema.get_index(&name.name).is_some(),
        "MACRO" => schema.get_macro(&name.name, false).is_some(),
        "MACRO TABLE" => schema.get_macro(&name.name, true).is_some(),
        _ => schema.get_entry(&name.name).is_some(),
    };
    let find = |schema: &str| catalog.get_schema(schema).filter(has_entry);
    match schema_of(name).ok()? {
        Some(schema) => find(&schema),
        None => find(TEMP_SCHEMA).or_else(|| {
            pintaildb_core::catalog::search_schemas()
                .iter()
                .find_map(|schema| find(schema))
        }),
    }
}

/// The schema of the entry that a DROP drops: `DROP MACRO` takes a table macro if there is no scalar one.
fn dropped_entry_schema(catalog: &Catalog, info: &DropInfo) -> Option<Arc<SchemaCatalogEntry>> {
    entry_schema(catalog, info.entry_type, &info.name).or_else(|| {
        (info.entry_type == "MACRO")
            .then(|| entry_schema(catalog, "MACRO TABLE", &info.name))
            .flatten()
    })
}

/// Whether running `statement` advances the sequences that it calls with `nextval` or `setval`
/// (`StatementProperties::modified_databases`). A view that is made, a default that is set and a comment only name them.
fn advances_sequences(statement: &Statement) -> bool {
    use pintaildb_parser::ast::CreateKind;
    match statement {
        Statement::Explain { statement, .. } => advances_sequences(statement),
        Statement::Create(info) => !matches!(info.kind, CreateKind::View { .. }),
        Statement::Alter(info) => !matches!(
            info.kind,
            AlterKind::SetDefault { .. } | AlterKind::SetComment { .. } | AlterKind::SetColumnComment { .. }
        ),
        _ => true,
    }
}

/// `StatementTypeToString`, of a statement that `is_write` or that can call a sequence.
fn statement_type_name(statement: &Statement) -> &'static str {
    match statement {
        Statement::Insert(_) => "INSERT",
        Statement::Call(_) => "CALL",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Merge(_) => "MERGE_INTO",
        Statement::Drop(_) => "DROP",
        Statement::Alter(_) => "ALTER",
        Statement::Copy(_) => "COPY",
        Statement::Select(_) => "SELECT",
        Statement::Explain { .. } => "EXPLAIN",
        Statement::SetVariable { .. } => "SET",
        Statement::Pragma(_) => "PRAGMA",
        Statement::Attach(_) => "ATTACH",
        _ => "CREATE",
    }
}

/// A prepared statement (`PreparedStatementData`). It binds anew each time it runs, as C++ does
/// when the catalog changed, so that it always sees the catalog as it is then.
#[derive(Debug)]
pub struct PreparedStatementData {
    statement: Statement,
    /// how long the text of the statement is, to make room for on the stack to run it ([`stack::with_text`])
    text_length: usize,
    /// the parameters, lowercase, in order of appearance
    parameters: Vec<String>,
    /// the type of each parameter that binding found (`value_map` with `TryGetType`), by name; one that has no
    /// type until a value is bound is not in it
    parameter_types: HashMap<String, LogicalType>,
    /// what `pintaildb_prepared_statements()` gives as its result types
    result_types: Option<Vec<String>>,
    /// the names and types of its result, when it bound when it was prepared (`PreparedStatement::GetNames`,
    /// `GetTypes`); a parameter whose type is not known yet leaves the type of its column unknown
    columns: Option<(Vec<String>, Vec<LogicalType>)>,
    /// `default_collation` when it was prepared, which its plan keeps if it was bound then; a statement bound again
    /// when it runs (`RequireRebind`) follows the setting of then
    default_collation: Option<String>,
}

impl PreparedStatementData {
    /// The names of its parameters, lowercase, in the order they appear (`1`, `2`, ... for `?` and `$1`).
    pub fn result_columns(&self) -> Option<(&[String], &[LogicalType])> {
        self.columns
            .as_ref()
            .map(|(names, types)| (names.as_slice(), types.as_slice()))
    }

    pub fn parameter_names(&self) -> &[String] {
        &self.parameters
    }

    /// `PreparedStatement::TryGetParameterType`: the type preparing the statement found for parameter `name`
    /// (lowercase, `1`, `2`, ... for positional ones), if it found one.
    pub fn parameter_type(&self, name: &str) -> Option<&LogicalType> {
        self.parameter_types.get(name)
    }

    /// `PreparedStatement::GetExpectedParameterTypes`: the parameters whose types preparing found, by name.
    pub fn parameter_types(&self) -> &HashMap<String, LogicalType> {
        &self.parameter_types
    }

    /// `PreparedStatement::GetStatementType` and `GetStatementProperties().return_type`.
    pub fn properties(&self) -> StatementProperties {
        statement_type::statement_properties(&self.statement, &|_| None)
    }
}

/// The logical operator a statement that runs outside a plan binds to, as EXPLAIN names it.
fn simple_operator_name(statement: &Statement) -> Option<&'static str> {
    use pintaildb_parser::ast::CreateKind;
    Some(match statement {
        Statement::Pragma(_) => "PRAGMA",
        Statement::Alter(_) => "ALTER",
        Statement::Drop(_) | Statement::Deallocate { .. } => "DROP",
        Statement::Vacuum { .. } => "VACUUM",
        Statement::Transaction { .. } => "TRANSACTION",
        Statement::SetVariable { .. } => "SET",
        Statement::ResetVariable { .. } => "RESET",
        Statement::Load(_) => "LOAD",
        Statement::Attach(_) => "ATTACH",
        Statement::Detach { .. } => "DETACH",
        Statement::UpdateExtensions(_) => "UPDATE_EXTENSIONS",
        Statement::Create(info) => match &info.kind {
            CreateKind::View { .. } => "CREATE_VIEW",
            CreateKind::Schema { .. } => "CREATE_SCHEMA",
            CreateKind::Sequence { .. } => "CREATE_SEQUENCE",
            CreateKind::Index { .. } => "CREATE_INDEX",
            CreateKind::Macro { .. } => "CREATE_MACRO",
            CreateKind::Type(_) => "CREATE_TYPE",
            _ => return None,
        },
        _ => return None,
    })
}

impl ClientContext {
    pub fn new(db: Arc<DatabaseInstance>) -> Self {
        let list: Arc<dyn DatabaseList> = db.clone();
        db.catalog.set_database_list(Arc::downgrade(&list));
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        db.connections.fetch_add(1, AtomicOrdering::SeqCst);
        let given = db.workers.read().clone();
        let workers = given.or_else(|| db.env_workers());
        let log_target = Self::new_log_target(&db, id);
        let log_target_id = pintaildb_core::logging::register_target(&log_target);
        let context = Self {
            home: db.clone(),
            routed_from: None,
            in_trigger_body: false,
            statement_writes: None,
            sequence_statement: None,
            sequence_writes: Arc::default(),
            db,
            id,
            interrupt: Default::default(),
            interrupt_of_run: false,
            after_dml_ctes: false,
            transaction: None,
            settings: SettingValues::default(),
            prepared_statements: HashMap::new(),
            parameters: None,
            prepared_collation: None,
            variables: HashMap::new(),
            search_path: Vec::new(),
            current_query: String::new(),
            parse_span: None,
            metric_bounds: Vec::new(),
            appended: None,
            appended_name: None,
            replacement_scans: Default::default(),
            connection_secrets: Arc::default(),
            nested: false,
            generated: Arc::default(),
            reading_only: None,
            result_request: None,
            result_target: None,
            used: Arc::default(),
            others: Arc::default(),
            used_home: Arc::default(),
            snapshot: None,
            temp: SessionTemp::new_schema(),
            session_watch: None,
            log_target,
            log_target_id,
            http_states: HttpStates::default(),
            query_id: 0,
            statement_transaction: 0,
            profiling: false,
            pending_profile: None,
            last_profile: None,
            analyzed_profile: None,
            trigger_tables: Vec::new(),
            capture_analyzed: false,
            plan_levels: 0,
            workers,
            analyzed: None,
        };
        context.sync_logging_settings();
        context
    }

    /// The current value of a setting (`Settings::Get` / `current_setting`).
    pub fn setting(&self, name: &str) -> Option<Value> {
        settings::current_value(name, &self.home.settings.read(), &self.settings)
    }

    /// `ClientContext::TryGetCurrentSetting`: the current value of a setting and where it comes from.
    pub fn lookup_setting(&self, name: &str) -> Option<(Value, settings::SettingLookupScope)> {
        settings::lookup_setting(name, &self.home.settings.read(), &self.settings)
    }

    /// Sends the fragments of this connection's queries to `workers` (`docs/DISTRIBUTED.md` §7), or, with none, runs
    /// them in this process.
    pub fn set_workers(&mut self, workers: Option<Arc<dyn pintaildb_core::execution::exchange::workers::Workers>>) {
        self.workers = workers;
    }

    /// Lets this connection, and no other, read and write the file `path` while `enable_external_access` is off,
    /// even with `lock_configuration` on: for the embedding program's own work, such as attaching a file to copy a
    /// database into. SQL cannot reach it.
    pub fn allow_path(&mut self, path: &str) {
        settings::allow_session_path(path, &self.home.settings.read(), &mut self.settings);
    }

    /// `DBConfig::AddExtensionOption` of the database: an option SET, RESET, `current_setting` and
    /// `pintaildb_settings()` know from now on, on every connection.
    pub fn add_extension_option(&self, option: settings::ExtensionOption) -> Result<()> {
        settings::add_extension_option(option, &mut self.home.settings.write())
    }

    /// `FileSystem::GetFileSystem(context)`: the database's file system, and this connection's opener, as a statement
    /// starting now would have them.
    pub fn statement_files(&self) -> pintaildb_core::execution::file_system::StatementFiles {
        self.statement_files_with(Arc::new(self.file_opener()))
    }

    /// [`Self::statement_files`] for work that starts now, with the settings the database's file system keeps itself
    /// brought up to date.
    fn start_files(&self) -> pintaildb_core::execution::file_system::StatementFiles {
        // `VirtualFileSystem::SetDisabledFileSystems`: the setting only ever grows, so this takes what it says now
        self.db.file_system.set_disabled(
            self.setting_text("disabled_filesystems")
                .split(',')
                .filter(|name| !name.is_empty())
                .map(str::to_string),
        );
        // what the file systems route by (`s3_url_scheme_aliases`), as the database's settings say now
        let opener = Arc::new(self.file_opener());
        pintaildb_common::file_system::FileSystem::apply_settings(&*self.db.file_system, &*opener);
        // with `FileSystem::GetHomeDirectory` and `file_search_path` of this connection
        self.statement_files_with(opener)
    }

    /// The database's file system with `opener`, and this connection's `home_directory` and `file_search_path`.
    fn statement_files_with(
        &self,
        opener: Arc<dyn pintaildb_common::file_system::FileOpener + Send + Sync>,
    ) -> pintaildb_core::execution::file_system::StatementFiles {
        pintaildb_core::execution::file_system::StatementFiles::new(self.db.file_system.clone(), opener)
            .with_paths(
                &self.setting_text("home_directory"),
                &self.setting_text("file_search_path"),
            )
            .with_access(self.file_access())
    }

    /// `ClientContextFileOpener`: what the file systems read of this connection's settings, as they are when its
    /// statement starts.
    fn file_opener(&self) -> SettingsOpener {
        #[cfg(feature = "httpfs")]
        let names = pintaildb_httpfs::SETTINGS
            .iter()
            .map(|setting| setting.name)
            .chain(pintaildb_httpfs::DATABASE_SETTINGS.iter().copied());
        #[cfg(not(feature = "httpfs"))]
        let names = std::iter::empty::<&str>();
        #[cfg(feature = "azure")]
        let names = names.chain(pintaildb_azure::SETTINGS.iter().map(|setting| setting.name));
        #[cfg(feature = "httpfs")]
        let user_names = pintaildb_httpfs::USER_SETTINGS;
        #[cfg(not(feature = "httpfs"))]
        let user_names: &[&str] = &[];
        let user_settings = {
            let global = self.home.settings.read();
            user_names
                .iter()
                .filter_map(|name| Some((name.to_string(), settings::user_setting(name, &global, &self.settings)?)))
                .collect()
        };
        let takes_credentials = !self.home.refuses_client_credentials();
        SettingsOpener {
            takes_credentials,
            granted: std::sync::OnceLock::new(),
            settings: names
                .filter_map(|name| {
                    let mut value = self.setting(name);
                    if !takes_credentials {
                        value = client_credentials::setting_without_credentials(name, value);
                    }
                    Some((name.to_string(), value?))
                })
                .collect(),
            user_settings,
            db: Arc::downgrade(&self.home),
            secret_settings: self.secret_settings(),
            connection_secrets: self.connection_secrets.clone(),
            metadata_cache: if self.setting_text("enable_http_metadata_cache") == "true" {
                self.home.http_metadata_cache.clone()
            } else {
                Arc::new(pintaildb_common::file_system::MetadataCache::new(
                    pintaildb_common::file_system::MetadataCacheMode::QueryLocal,
                ))
            },
            downloads: Arc::default(),
            http_states: self.http_states.clone(),
            http_log: Arc::new(pintaildb_core::logging::HttpLog {
                target: self.log_target.clone(),
                redact: self.setting_text("redact_http_logs") != "false",
            }),
        }
    }

    /// `LoadInternal` of the httpfs extension (`HTTPSettings::Register`): its settings, once per database. Its file
    /// system is there from the start, as C++ autoloads the extension at the first `http(s)://` path.
    #[cfg(feature = "httpfs")]
    fn load_httpfs(&self) -> Result<()> {
        if self.lookup_setting("http_timeout").is_some() {
            return Ok(());
        }
        for setting in pintaildb_httpfs::SETTINGS {
            // `AWSEnvironmentCredentialsProvider::SetAll`: what the environment says is where the setting starts
            // (but for keys the connections may not use, as they could read them here)
            let environment = pintaildb_httpfs::s3::auth::environment_value(setting.name).filter(|_| {
                !(client_credentials::is_credential(setting.name) && self.home.refuses_client_credentials())
            });
            let default = environment.as_deref().or(setting.default);
            let ty = match setting.ty {
                "UBIGINT" => LogicalType::UBIGINT,
                "FLOAT" => LogicalType::FLOAT,
                "BOOLEAN" => LogicalType::BOOLEAN,
                "MAP(VARCHAR, VARCHAR)" => LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
                "VARCHAR[]" => LogicalType::list(LogicalType::VARCHAR),
                _ => LogicalType::VARCHAR,
            };
            let default_value = match default {
                // a map or a list starts empty (`extra_http_headers`, `s3_url_scheme_aliases`)
                None if setting.ty.starts_with("MAP") || setting.ty.ends_with("[]") => {
                    Value::new(ty.clone(), pintaildb_common::value::ValueData::List(Vec::new()))?
                }
                None => Value::null(ty.clone()),
                Some(text) => match setting.ty {
                    "UBIGINT" => Value::ubigint(text.parse().unwrap_or(0)),
                    "FLOAT" => Value::float(text.parse().unwrap_or(0.0)),
                    "BOOLEAN" => Value::boolean(text.eq_ignore_ascii_case("true")),
                    _ => Value::varchar(text),
                },
            };
            let on_set: Option<fn(pintaildb_parser::ast::SetScope, &Value) -> Result<Value>> = match setting.name {
                // `SetS3URLStyle`: a style C++ does not know is refused when it is set
                "s3_url_style" => Some(|_, value| {
                    if !value.is_null() {
                        pintaildb_httpfs::s3::auth::parse_url_style(&value.try_to_string()?)?;
                    }
                    Ok(value.clone())
                }),
                // `SetCACertFile`: not NULL, and a path is made absolute
                "ca_cert_file" => Some(|_, value| {
                    if value.is_null() {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "NULL is not a valid option for ca_cert_file",
                        ));
                    }
                    let path = value.try_to_string()?;
                    if path.is_empty() {
                        return Ok(Value::varchar(""));
                    }
                    let absolute = std::path::absolute(&path).map_err(|error| {
                        Error::new(ErrorKind::Io, format!("Could not canonicalize \"{path}\": {error}"))
                    })?;
                    Ok(Value::varchar(absolute.to_string_lossy()))
                }),
                // `SetExtraHTTPHeaders`: not NULL, nor any header's value
                "extra_http_headers" => Some(|_, value| {
                    use pintaildb_common::value::ValueData;
                    if value.is_null() {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "NULL is not a valid option for extra_http_headers",
                        ));
                    }
                    if let ValueData::List(entries) = value.data() {
                        for entry in entries {
                            if let ValueData::Struct(pair) = entry.data()
                                && let [key, header] = pair.as_slice()
                                && header.is_null()
                            {
                                return Err(Error::new(
                                    ErrorKind::InvalidInput,
                                    format!(
                                        "extra_http_headers value for \"{}\" must not be NULL",
                                        key.try_to_string()?
                                    ),
                                ));
                            }
                        }
                    }
                    Ok(value.clone())
                }),
                // `s3_list_concurrency`: at least one listing at a time
                "s3_list_concurrency" => Some(|_, value| {
                    if value.is_null() || value.as_i128() == Some(0) {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "s3_list_concurrency must be at least 1",
                        ));
                    }
                    Ok(value.clone())
                }),
                // the scheme aliases are the database's, and checked (the routing reads what is stored)
                "s3_url_scheme_aliases" => Some(|scope, value| {
                    use pintaildb_parser::ast::SetScope;
                    if matches!(scope, SetScope::Session | SetScope::Local) {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "s3_url_scheme_aliases can only be set globally",
                        ));
                    }
                    pintaildb_httpfs::s3::auth::normalize_aliases(value)
                }),
                _ => None,
            };
            self.add_extension_option(settings::ExtensionOption {
                name: setting.name.to_string(),
                description: setting.description.to_string(),
                ty,
                default_value,
                // `extra_http_headers` and the URL parameters are set for the database unless a scope is given
                // (`SetScope::GLOBAL`)
                default_scope: if matches!(
                    setting.name,
                    "extra_http_headers" | "s3_enable_deprecated_url_parameters" | "s3_url_scheme_aliases"
                ) {
                    pintaildb_parser::ast::SetScope::Global
                } else {
                    pintaildb_parser::ast::SetScope::Session
                },
                on_set,
            })?;
        }
        Ok(())
    }

    /// `LoadInternal` of the aws extension, once per database: its settings, and the `aws_default` secret storage
    /// (`AwsDefaultSecretStorage::Register`). Its `credential_chain` provider and `load_aws_credentials` are there
    /// from the start, as C++ autoloads the extension for them.
    #[cfg(feature = "aws")]
    fn load_aws(&self) -> Result<()> {
        self.load_httpfs()?;
        if self
            .lookup_setting(pintaildb_aws::DEFAULT_CREDENTIALS_SETTING)
            .is_some()
        {
            return Ok(());
        }
        let flag = |name: &str, description: &str, default: bool, default_scope| settings::ExtensionOption {
            name: name.to_string(),
            description: description.to_string(),
            ty: LogicalType::BOOLEAN,
            default_value: Value::boolean(default),
            default_scope,
            on_set: None,
        };
        self.add_extension_option(flag(
            "aws_network_calls_via_duckdb",
            "Route all AWS SDK network calls through the HTTP layer (httpfs transport) instead of the AWS SDK's own \
             HTTP client. PintailDB's credential providers always use its own HTTP client, so the setting has no \
             effect.",
            false,
            pintaildb_parser::ast::SetScope::Global,
        ))?;
        self.add_extension_option(flag(
            pintaildb_aws::DEFAULT_CREDENTIALS_SETTING,
            "Use the credentials the default AWS credential chain finds when no secret matches",
            true,
            pintaildb_parser::ast::SetScope::Session,
        ))?;
        self.home.secrets.load_aws_default_storage();
        Ok(())
    }

    /// `LoadInternal` of the azure extension: its settings, once per database. Its file systems and secret type are
    /// there from the start, as C++ autoloads the extension at the first `az://` path or `TYPE azure` secret.
    #[cfg(feature = "azure")]
    fn load_azure(&self) -> Result<()> {
        if self.lookup_setting("azure_endpoint").is_some() {
            return Ok(());
        }
        for setting in pintaildb_azure::SETTINGS {
            let ty = match setting.ty {
                "BOOLEAN" => LogicalType::BOOLEAN,
                "INTEGER" => LogicalType::INTEGER,
                "BIGINT" => LogicalType::BIGINT,
                "UBIGINT" => LogicalType::UBIGINT,
                _ => LogicalType::VARCHAR,
            };
            // `HTTP_PROXY` may have a password in it
            let hidden = client_credentials::is_proxy(setting.name) && self.home.refuses_client_credentials();
            let default_value = match pintaildb_azure::setting_default(setting).filter(|_| !hidden) {
                None => Value::null(ty.clone()),
                Some(text) => match setting.ty {
                    "BOOLEAN" => Value::boolean(text == "true"),
                    "INTEGER" => Value::integer(text.parse().unwrap_or(0)),
                    "BIGINT" => Value::bigint(text.parse().unwrap_or(0)),
                    "UBIGINT" => Value::ubigint(text.parse().unwrap_or(0)),
                    _ => Value::varchar(text),
                },
            };
            self.add_extension_option(settings::ExtensionOption {
                name: setting.name.to_string(),
                description: setting.description.to_string(),
                ty,
                default_value,
                default_scope: pintaildb_parser::ast::SetScope::Session,
                on_set: None,
            })?;
        }
        Ok(())
    }

    /// `IcebergExtension::Load`: its settings, once per database. Its functions are there from the start, as C++
    /// autoloads the extension for them.
    #[cfg(feature = "iceberg")]
    fn load_iceberg(&self) -> Result<()> {
        if self
            .lookup_setting(pintaildb_iceberg::VERSION_GUESSING_SETTING)
            .is_some()
        {
            return Ok(());
        }
        for setting in pintaildb_iceberg::SETTINGS {
            self.add_extension_option(settings::ExtensionOption {
                name: setting.name.to_string(),
                description: setting.description.to_string(),
                ty: LogicalType::BOOLEAN,
                default_value: Value::boolean(setting.default),
                default_scope: pintaildb_parser::ast::SetScope::Session,
                on_set: None,
            })?;
        }
        Ok(())
    }

    /// `LoadInternal` of the ICU extension: the `TimeZone` and `Calendar` options, once per database.
    fn load_icu(&self) -> Result<()> {
        use pintaildb_core::function::icu;
        if self.icu_loaded() {
            return Ok(());
        }
        let option = |name: &str,
                      description: &str,
                      default: String,
                      on_set: fn(pintaildb_parser::ast::SetScope, &Value) -> Result<Value>| {
            settings::ExtensionOption {
                name: name.to_string(),
                description: description.to_string(),
                ty: LogicalType::VARCHAR,
                default_value: Value::varchar(default),
                default_scope: pintaildb_parser::ast::SetScope::Session,
                on_set: Some(on_set),
            }
        };
        // `SetICUTimeZone` and `SetICUCalendar`: the name of a zone or calendar, as it is known
        fn set_time_zone(_: pintaildb_parser::ast::SetScope, value: &Value) -> Result<Value> {
            if value.is_null() {
                return Err(Error::new(ErrorKind::InvalidInput, "TimeZone setting cannot be NULL"));
            }
            Ok(Value::varchar(
                pintaildb_core::function::icu::find_zone(&value.try_to_string()?)?
                    .name
                    .clone(),
            ))
        }
        fn set_calendar(_: pintaildb_parser::ast::SetScope, value: &Value) -> Result<Value> {
            if value.is_null() {
                return Err(Error::new(ErrorKind::InvalidInput, "Calendar setting cannot be NULL"));
            }
            Ok(Value::varchar(pintaildb_core::function::icu::find_calendar(
                &value.try_to_string()?,
            )?))
        }
        self.add_extension_option(option(
            "TimeZone",
            "The current time zone",
            icu::default_zone_name(),
            set_time_zone,
        ))?;
        self.add_extension_option(option(
            "Calendar",
            "The current calendar",
            "gregorian".to_string(),
            set_calendar,
        ))
    }

    /// Whether `LOAD icu` ran on the database.
    fn icu_loaded(&self) -> bool {
        self.lookup_setting("TimeZone").is_some()
    }

    /// Runs `f` as the statements of this connection run: with ICU loaded, TIMESTAMPTZ values turn into text in the
    /// session's time zone, as C++ casts results to VARCHAR with the connection's context.
    pub fn in_session<T>(&self, f: impl FnOnce() -> T) -> T {
        pintaildb_core::function::icu::with_zone(self.icu_zone(), f)
    }

    /// The time zone statements see: the session's `TimeZone`, once ICU is loaded.
    fn icu_zone(&self) -> Option<Arc<pintaildb_core::function::icu::Zone>> {
        let name = self.setting("TimeZone")?.try_to_string().ok()?;
        let mut zone = pintaildb_core::function::icu::find_zone(&name).ok()?;
        pintaildb_core::function::icu::calendared::register();
        let disabled = self.setting_text("disable_timestamptz_casts") == "true";
        let calendar =
            pintaildb_core::function::icu::find_calendar(&self.setting_text("Calendar")).unwrap_or("gregorian");
        if let Some(zone) = Arc::get_mut(&mut zone) {
            zone.disable_timestamptz_casts = disabled;
            zone.calendar = calendar;
        }
        Some(zone)
    }

    /// The instance's external file cache, with the settings of this session (`enable_external_file_cache`,
    /// `cache_local_files`, `validate_external_file_cache` and the block sizes).
    fn external_file_cache(&self) -> Arc<pintaildb_core::storage::external_file_cache::ExternalFileCache> {
        use pintaildb_core::storage::external_file_cache::{CacheConfig, RequestSizing, Validation};
        let defaults = CacheConfig::default();
        let flag = |name: &str, default: bool| match self.setting_text(name).as_str() {
            "true" => true,
            "false" => false,
            _ => default,
        };
        let size = |name: &str, default: u64| {
            self.setting(name)
                .and_then(|value| value.as_i128())
                .and_then(|value| u64::try_from(value).ok())
                .filter(|&value| value > 0)
                .unwrap_or(default)
        };
        let config = CacheConfig {
            enabled: flag("enable_external_file_cache", defaults.enabled),
            cache_local_files: flag("cache_local_files", defaults.cache_local_files),
            validation: Validation::from_name(&self.setting_text("validate_external_file_cache")),
            local_max_block_size: size(
                "external_file_cache_local_max_block_size",
                defaults.local_max_block_size,
            ),
            remote_max_block_size: size(
                "external_file_cache_remote_max_block_size",
                defaults.remote_max_block_size,
            ),
            remote_min_block_size: size(
                "external_file_cache_remote_min_block_size",
                defaults.remote_min_block_size,
            ),
            request_sizing: RequestSizing::from_name(&self.setting_text("external_file_cache_request_sizing")),
        };
        let cache = self.home.buffer_pool.external_file_cache();
        cache.configure(config);
        cache
    }

    /// What the next query has in this process, for its plan. Only the choice between this process and workers asks for
    /// its memory.
    fn here(&self) -> Result<pintaildb_core::execution::exchange::workers::Here> {
        let (memory, spills) = match &self.workers {
            Some(_) => {
                let memory = self.query_memory()?;
                (memory.limit(), memory.can_spill())
            }
            None => (usize::MAX, true),
        };
        Ok(pintaildb_core::execution::exchange::workers::Here {
            threads: self.thread_count(),
            memory,
            spills,
        })
    }

    /// What spilling operators may hold, from `memory_limit`, and where they spill to, from
    /// `temp_directory` (by default `.tmp`, or next to the database file) and `max_temp_directory_size`.
    fn query_memory(&self) -> Result<Arc<pintaildb_core::execution::temporary::QueryMemory>> {
        use pintaildb_core::execution::temporary::{QueryMemory, default_memory_limit, parse_setting_bytes};
        let text = |name: &str| {
            self.setting(name)
                .filter(|v| !v.is_null())
                .and_then(|v| v.try_to_string().ok())
        };
        let shown = text("max_memory");
        // the default shows as its size rounded; its bytes are what the machine has
        let default = pintaildb_core::execution::temporary::format_bytes(default_memory_limit() as u64);
        let limit = match &shown {
            Some(limit) if *limit != default => parse_setting_bytes(limit)?.map_or(usize::MAX, |bytes| bytes as usize),
            _ => default_memory_limit(),
        };
        // the database's default when nobody set one; empty is none (`use_temporary_directory`)
        let directory = text("temp_directory")
            .filter(|directory| !directory.is_empty())
            .map(PathBuf::from);
        let max_temp_size = match text("max_temp_directory_size") {
            Some(size) => parse_setting_bytes(&size)?,
            None => None,
        };
        // the instance's pool, which all queries take from, has the limit SET gave it in bytes; it follows the setting
        // where that changed otherwise (RESET, the default)
        let pool = &self.home.buffer_pool;
        pool.set_connection_count(self.home.connections.load(AtomicOrdering::SeqCst) as usize);
        let unchanged = shown
            .as_deref()
            .is_some_and(|shown| pintaildb_core::execution::temporary::format_bytes(pool.max_memory() as u64) == shown);
        if !unchanged && pool.max_memory() != limit {
            pool.set_limit(limit);
        }
        pool.set_block_prefetch(block_prefetch_mode(self.setting("storage_block_prefetch")));
        configure_remote_block_cache(
            pool,
            self.setting("remote_block_cache_directory"),
            self.setting("remote_block_cache_max_size"),
        );
        let memory = QueryMemory::new(self.home.buffer_pool.clone(), directory, max_temp_size);
        memory.set_encrypt_files(text("temp_file_encryption").is_some_and(|value| value == "true"));
        memory.set_force_spill(
            text("debug_force_external").is_some_and(|value| value == "true")
                || pintaildb_core::execution::temporary::forced_spill_from_environment(),
        );
        memory.set_gpu(self.gpu_mode());
        Ok(memory)
    }

    /// Whether queries may use the GPU: the `gpu` setting, or where nobody set it, the environment's `PINTAILDB_GPU`, which
    /// `current_setting` does not tell.
    pub fn gpu_mode(&self) -> pintaildb_core::execution::temporary::GpuMode {
        let set = settings::user_setting("gpu", &self.home.settings.read(), &self.settings);
        let text = set.and_then(|value| value.try_to_string().ok());
        pintaildb_core::execution::temporary::GpuMode::of_setting(text.as_deref())
    }

    /// The `threads` setting: all the machine has, unless someone said otherwise.
    fn thread_count(&self) -> usize {
        // tasks for more threads than there are could wait for each other
        if pintaildb_common::platform::ONE_THREAD {
            return 1;
        }
        self.setting("threads").and_then(|value| value.as_i128()).map_or_else(
            || std::thread::available_parallelism().map_or(1, usize::from),
            |threads| threads.max(1) as usize,
        )
    }

    /// `LOAD` of an extension file: its footer is checked before any of its code runs, and what it registers goes
    /// to the database. A file the database loaded already is not loaded again.
    fn load_extension_file(&self, filename: &str) -> Result<()> {
        let path = PathBuf::from(pintaildb_core::execution::file_system::expand_path(filename));
        let canonical = path.canonicalize().ok();
        let mut loaded = self.home.loaded_extensions.lock();
        if canonical.is_some() && loaded.iter().any(|extension| extension.path == canonical) {
            return Ok(());
        }
        let mut policy = pintaildb_ext_host::LoadPolicy {
            allow_unsigned: self
                .setting_text("allow_unsigned_extensions")
                .eq_ignore_ascii_case("true"),
            trusted_keys: Vec::new(),
        };
        if let Some(keys) = self.setting("trusted_extension_keys")
            && let pintaildb_common::value::ValueData::List(keys) = keys.data()
        {
            for key in keys.iter().filter(|key| !key.is_null()) {
                policy
                    .trusted_keys
                    .push(pintaildb_ext_host::signing::parse_public_key(&key.try_to_string()?)?);
            }
        }
        let registrar = self.home.extension_registrar();
        let extension = pintaildb_ext_host::load(&path, &registrar, &policy)?;
        loaded.push(pintaildb_ext_host::LoadedExtension {
            path: canonical.or(extension.path),
            ..extension
        });
        Ok(())
    }

    fn setting_text(&self, name: &str) -> String {
        self.setting(name)
            .and_then(|v| v.try_to_string().ok())
            .unwrap_or_default()
    }

    /// `PlanAsOfJoin`'s choice for each ASOF join of `plan`, before its bindings are resolved.
    fn asof_plans(
        &self,
        plan: &pintaildb_core::planner::logical::LogicalOperator,
    ) -> Vec<pintaildb_core::execution::asof_loop_join::AsOfPlan> {
        let threshold = self.setting_text("asof_loop_join_threshold").parse().unwrap_or(64);
        let force = self.setting_text("debug_asof_iejoin").eq_ignore_ascii_case("true");
        pintaildb_core::execution::asof_loop_join::choose(plan, threshold, force)
    }

    /// What `current_setting` and `getvariable` read.
    fn session_values(&self) -> Arc<SessionValues> {
        let (db, session) = (self.home.clone(), self.settings.clone());
        let (list_db, list_session) = (self.home.clone(), self.settings.clone());
        let files_db = self.home.clone();
        let (attached_db, used, used_home) = (self.home.clone(), self.used.clone(), self.used_home.clone());
        let (own_db, others) = (self.db.clone(), self.others.clone());
        let connection = self.id;
        let wait = if self.nested || self.others.is_within() {
            other_databases::Wait::Shortly
        } else if self.transaction.is_some() {
            other_databases::Wait::Here
        } else {
            other_databases::Wait::WithoutLocks
        };
        let transaction_catalogs: Vec<(Arc<Catalog>, Arc<Catalog>)> = self
            .transaction
            .as_ref()
            .map(|transaction| {
                transaction
                    .forks
                    .iter()
                    .map(|(database, fork)| (database.catalog.clone(), fork.catalog.clone()))
                    .collect()
            })
            .unwrap_or_default();
        // (what only binds, without running, keeps nothing)
        let is_running = || pintaildb_core::execution::interrupt::state().is_active();
        // an attached database by name, and its catalog if the transaction has started on it, as the transaction sees it
        let attached = Arc::new(move |name: &str| {
            let database = if name.eq_ignore_ascii_case(&attached_db.name) && !attached_db.is_detached() {
                used_home.store(true, AtomicOrdering::Relaxed);
                attached_db.clone()
            } else {
                let database = attached_db.attached.read().get(&name.to_lowercase()).cloned()?;
                if is_running() {
                    let mut used = used.lock();
                    if !used.iter().any(|other| Arc::ptr_eq(other, &database)) {
                        used.push(database.clone());
                    }
                }
                database
            };
            let seen = transaction_catalogs
                .iter()
                .find(|(catalog, _)| Arc::ptr_eq(catalog, &database.catalog));
            let seen = seen.map(|(_, fork)| fork.clone());
            Some((database, seen))
        });
        Arc::new(SessionValues {
            database: self.db.name.clone(),
            default_database: self.routed_from.clone().unwrap_or_else(|| self.db.name.clone()),
            written_database: self
                .transaction
                .as_ref()
                .and_then(|transaction| transaction.modified.as_ref())
                .map(|database| database.name.clone())
                .or_else(|| self.statement_writes.clone()),
            sequence_writes: self.sequence_writes.clone(),
            sequence_refusals: self.sequence_refusals(),
            names_sequences: AtomicBool::new(self.sequence_statement.is_none()),
            log_manager: self.home.log_manager.clone(),
            log_target: self.log_target_id,
            connection_id: self.id,
            query_id: self.query_id,
            default_collation: self
                .prepared_collation
                .clone()
                .unwrap_or_else(|| self.setting_text("default_collation")),
            variables: self.variables.clone(),
            setting: {
                let (schema, search_path) = (self.default_schema_setting(), SearchEntry::list_text(&self.search_path));
                let profiling = self.profiling;
                Box::new(move |name| match name.to_lowercase().as_str() {
                    "schema" => Ok(Value::varchar(schema.clone())),
                    "search_path" => Ok(Value::varchar(search_path.clone())),
                    // `EnableProfilingSetting::GetSetting`: nothing while profiling is off, which keeps the format
                    "enable_profiling" | "enable_profile" if !profiling => Ok(Value::sql_null()),
                    // `ProfilingModeSetting::GetSetting`: every mode is the standard one, while profiling is on
                    "profiling_mode" => Ok(if profiling {
                        Value::varchar("standard")
                    } else {
                        Value::null(LogicalType::VARCHAR)
                    }),
                    _ => settings::get_setting(name, &db.settings.read(), &session),
                })
            },
            search_path: self.search_path.iter().map(|entry| entry.schema.clone()).collect(),
            trigger_body: self.in_trigger_body,
            search_databases: self
                .search_path
                .iter()
                .map(|entry| (entry.database.clone(), entry.schema.clone()))
                .collect(),
            search_entries: self
                .search_path
                .iter()
                .map(|entry| (entry.catalog.clone(), entry.schema.clone()))
                .collect(),
            current_query: self.current_query.clone(),
            appended: self.appended.clone(),
            // `Binder::BindWithReplacementScan`: the connection's scans first, then the database's
            replacement_scans: self
                .replacement_scans
                .0
                .iter()
                .chain(self.home.replacement_scans.read().0.iter())
                .cloned()
                .collect(),
            user_functions: Some(self.home.user_functions.clone()),
            // `dbgen(...)` / `dsdgen(...)` in a FROM clause generate through the engine's scan
            tpc_generator: Some(Arc::new(pintaildb_core::planner::binder::tpc::TpcGenerator {
                read_only: match &self.db.file_access {
                    Some(FileAccess::ReadOnly) => Some(self.db.name.clone()),
                    _ => None,
                },
                reading_only: self.reading_only.clone(),
                scan: {
                    let generated = self.generated.clone();
                    Box::new(move |generation| {
                        pintaildb_core::execution::tpc_generate::scan(generation, generated.clone())
                    })
                },
            })),
            connection_count: self.home.connections.load(AtomicOrdering::SeqCst),
            // `DatabaseManager::ApproxDatabaseCount`: the system and temporary catalogs with the attached ones
            approx_database_count: 3 + self.home.attached.read().len() as u64,
            prepared_statements: self
                .prepared_statements
                .iter()
                .map(
                    |(name, prepared)| pintaildb_core::planner::binder::PreparedStatementRow {
                        name: name.clone(),
                        statement: prepared.statement.to_string(),
                        parameter_count: prepared.parameters.len(),
                        result_types: prepared.result_types.clone(),
                    },
                )
                .collect(),
            open_database: {
                let home = self.home.clone();
                Arc::new(move |path: &str| {
                    // `DatabaseFilePathManager`: a file that is attached is not attached again
                    let canonical = std::fs::canonicalize(path).ok();
                    let mut databases = vec![home.clone()];
                    databases.extend(home.attached.read().values().cloned());
                    for existing in databases {
                        let Some(file) = &existing.file else { continue };
                        let same = canonical.as_ref().map_or(file.path == Path::new(path), |c| {
                            std::fs::canonicalize(&file.path).is_ok_and(|p| p == *c)
                        });
                        if same {
                            return Err(Error::new(
                                ErrorKind::ResourceInUse,
                                format!(
                                    "Unique file handle conflict: Cannot attach __pintaildb_reader - the database file \
                                     \"{path}\" is already attached by database \"{}\"",
                                    existing.name
                                ),
                            ));
                        }
                    }
                    let options = AttachOptions {
                        read_only: true,
                        settings: Some(home.settings.clone()),
                        buffer_pool: Some(home.buffer_pool.clone()),
                        opened_as: Some("__pintaildb_reader"),
                        ..AttachOptions::default()
                    };
                    let database = DatabaseInstance::open_with(Path::new(path), &options)?;
                    let catalog = database.catalog.clone();
                    Ok((catalog, database as Arc<dyn std::any::Any + Send + Sync>))
                })
            },
            settings: Box::new(move || settings::list_settings(&list_db.settings.read(), &list_session)),
            secrets: Some(self.secret_view()),
            memory: Some(self.home.buffer_pool.clone()),
            external_file_cache: Some({
                let pool = self.home.buffer_pool.clone();
                Arc::new(move || {
                    pool.external_file_cache()
                        .information()
                        .into_iter()
                        .map(|block| (block.path, block.nr_bytes, block.location, block.loaded, block.spilled))
                        .collect()
                })
            }),
            remote_block_cache: Some({
                let db = self.home.clone();
                let directory = self.setting("remote_block_cache_directory");
                let max_size = self.setting("remote_block_cache_max_size");
                let all = settings::external_access_enabled(&self.home.settings.read(), &self.settings);
                Arc::new(move || {
                    // the settings as they are now: the pool has those of the last query that ran
                    configure_remote_block_cache(&db.buffer_pool, directory.clone(), max_size.clone());
                    // the folder may be shared with other databases, whose files a client without external access
                    // is not told of: only those it has attached
                    let attached = |url: &str| {
                        let is = |database: &DatabaseInstance| {
                            database
                                .file
                                .as_ref()
                                .is_some_and(|file| file.path.to_string_lossy() == url)
                        };
                        is(&db) || db.attached.read().values().any(|database| is(database))
                    };
                    db.buffer_pool
                        .remote_block_cache()
                        .files()
                        .into_iter()
                        .filter(|file| all || attached(&file.url))
                        .map(|file| pintaildb_core::planner::binder::RemoteBlockCacheRow {
                            path: file.url,
                            etag: file.etag,
                            file_size: file.size,
                            blocks: file.blocks,
                            block_bytes: file.block_bytes,
                            log_bytes: file.log_bytes,
                            last_used: file.last_used,
                            directory: file.folder.to_string_lossy().into_owned(),
                        })
                        .collect()
                })
            }),
            external_resources: Some(Arc::new(external_resources::ExternalResourceView {
                db: self.home.clone(),
                autoload: self.setting_text("autoload_known_extensions") == "true"
                    && self.setting_text("autoinstall_known_extensions") == "true",
                log: Some(self.log_target.clone()),
                search_path: SearchEntry::list_text(&self.search_path),
            })),
            database_file_owner: Box::new(move |path| open_files::owner(path, &files_db)),
            open_database_below: Box::new(open_files::open_below),
            attached_catalog: Box::new({
                let (attached, others) = (attached.clone(), others.clone());
                move |name: &str| {
                    let (database, seen) = attached(name)?;
                    let seen = seen.or_else(|| others.copy_of(&database));
                    Some(seen.unwrap_or_else(|| database.catalog.clone()))
                }
            }),
            catalog_to_read: Box::new(move |name: &str| {
                let (database, seen) = attached(name)?;
                // the statement has the lock of its own database, and of no other
                let is_other = is_running() && !Arc::ptr_eq(&database, &own_db);
                Some(match seen {
                    Some(seen) => seen,
                    None if is_other => others.catalog_of(&database, connection, wait),
                    None => database.catalog.clone(),
                })
            }),
        })
    }

    /// The settings the binder needs.
    /// `enable_optimizer` and `disabled_optimizers`.
    fn optimizer_options(&self) -> OptimizerOptions {
        let mut options = if self.setting_text("enable_optimizer") == "false" {
            OptimizerOptions::none()
        } else {
            OptimizerOptions::from_disabled(&self.setting_text("disabled_optimizers"))
        };
        if let Ok(percentage) = self.setting_text("index_scan_percentage").parse() {
            options.index_scan_percentage = percentage;
        }
        if let Ok(count) = self.setting_text("index_scan_max_count").parse() {
            options.index_scan_max_count = count;
        }
        if let Ok(threshold) = self.setting_text("dynamic_or_filter_threshold").parse() {
            options.dynamic_or_filter_threshold = threshold;
        }
        pintaildb_core::execution::join_filter::set_in_filter_threshold(options.dynamic_or_filter_threshold);
        pintaildb_core::execution::join_filter::set_enabled(options.join_filter_pushdown);
        pintaildb_core::execution::set_streaming_windows(self.setting_text("enable_optimizer") != "false");
        let window_mode = self.setting_text("debug_window_mode");
        pintaildb_core::execution::set_naive_windows(window_mode.eq_ignore_ascii_case("separate"));
        if let Ok(threshold) = self.setting_text("approximate_join_order_threshold").parse() {
            options.approximate_join_order_threshold = threshold;
        }
        options.force_no_cross_product = self.setting_text("debug_force_no_cross_product") == "true";
        options.threads = self.thread_count();
        options.side_effects = self.after_dml_ctes;
        if let Ok(rows) = self.setting_text("late_materialization_max_rows").parse() {
            options.late_materialization_options.max_rows = rows;
        }
        // the statement has the lock of its database alone, and where it got no copy of another, others may change the tables
        // there as it runs
        let others = self.used.lock().iter().any(|used| !Arc::ptr_eq(used, &self.db))
            || (self.used_home.load(AtomicOrdering::Relaxed) && !Arc::ptr_eq(&self.home, &self.db));
        options.unique_check_bytes = if others {
            0
        } else {
            self.home.buffer_pool.max_memory() / UNIQUE_CHECK_MEMORY_PART
        };
        options.late_materialization_options.preserve_insertion_order =
            self.setting_text("preserve_insertion_order") != "false";
        options.tables_may_change = others;
        if let Ok(threshold) = self.setting_text("scalar_aggregate_merge_threshold").parse() {
            options.scalar_aggregate_merge_threshold = threshold;
        }
        if let Ok(threshold) = self.setting_text("perfect_ht_threshold").parse() {
            options.perfect_ht_threshold = threshold;
        }
        if let Ok(threshold) = self.setting_text("nested_loop_join_threshold").parse() {
            options.range_joins.nested_loop_join_threshold = threshold;
        }
        if let Ok(threshold) = self.setting_text("merge_join_threshold").parse() {
            options.range_joins.merge_join_threshold = threshold;
        }
        options.range_joins.prefer_range_joins = self.setting_text("prefer_range_joins") == "true";
        options
    }

    fn bind_options(&self) -> BindOptions {
        BindOptions {
            local_file_system_disabled: self
                .setting_text("disabled_filesystems")
                .split(',')
                .any(|f| f == "LocalFileSystem"),
            parser: self.parser_options(),
            transaction_id: self
                .transaction
                .as_ref()
                .map_or(self.statement_transaction, |transaction| transaction.number),
            default_order: if self.setting_text("default_order") == "DESC" {
                OrderType::Descending
            } else {
                OrderType::Ascending
            },
            default_null_order: match self.setting_text("default_null_order").as_str() {
                "NULLS_FIRST" => DefaultNullOrder::NullsFirst,
                "NULLS_FIRST_ON_ASC_LAST_ON_DESC" => DefaultNullOrder::NullsFirstOnAscLastOnDesc,
                "NULLS_LAST_ON_ASC_FIRST_ON_DESC" => DefaultNullOrder::NullsLastOnAscFirstOnDesc,
                _ => DefaultNullOrder::NullsLast,
            },
            optimizer: self.optimizer_options(),
            single_arrow_lambdas: self.setting_text("lambda_syntax") == "ENABLE_SINGLE_ARROW",
            pivot_limit: self.setting_text("pivot_limit").parse().unwrap_or(100_000),
            pivot_filter_threshold: self.setting_text("pivot_filter_threshold").parse().unwrap_or(20),
            scalar_subquery_error: self.setting_text("scalar_subquery_error_on_multiple_rows") != "false",
            delim_join_as_cte: self.setting_text("delim_join_as_cte") != "false",
            show_behavior: match self.setting_text("show_behavior").to_uppercase().as_str() {
                "SETTING" => ShowBehavior::Setting,
                "TABLE" => ShowBehavior::Table,
                _ => ShowBehavior::Auto,
            },
            file_access: self.file_access(),
            error_on_division_by_zero: self.setting_text("error_on_division_by_zero") != "false",
            ieee_floating_point_ops: self.setting_text("ieee_floating_point_ops") != "false",
            order_by_non_integer_literal: self.setting_text("order_by_non_integer_literal") == "true",
        }
    }

    /// What files can be read and written, with `enable_external_access` off.
    pub(crate) fn file_access(&self) -> Option<pintaildb_core::execution::file_system::FileAccess> {
        settings::file_access(&self.home.settings.read(), &self.settings)
    }

    /// `ClientContext::GetParserOptions`.
    fn parser_options(&self) -> ParserOptions {
        let mut options = ParserOptions::default();
        if let Some(depth) = self.setting("max_expression_depth").and_then(|v| v.as_i128()) {
            options.max_expression_depth = depth as usize;
        }
        options.integer_division = self.setting_text("integer_division") == "true";
        options.regex_full_match = self
            .setting_text("regex_match_operator_semantics")
            .eq_ignore_ascii_case("full");
        options.identifier_case = match self.setting_text("preserve_identifier_case").to_lowercase().as_str() {
            "lowercase" => pintaildb_parser::matcher::IdentifierCase::Lower,
            "uppercase" => pintaildb_parser::matcher::IdentifierCase::Upper,
            _ => pintaildb_parser::matcher::IdentifierCase::Preserve,
        };
        options
    }

    /// `ClientContext::Query`: runs every statement in `sql` and returns the last result.
    /// `ClientContext::TableInfo`: the name and type of each column of a table, for an `Appender`.
    pub fn table_columns(&self, schema: Option<&str>, table: &str) -> Result<Vec<(String, LogicalType)>> {
        self.table_columns_in(None, schema, table)
    }

    /// The catalog of the database named `catalog` (this connection's own without a name).
    fn catalog_named(&self, catalog: Option<&str>) -> Result<Arc<Catalog>> {
        match catalog {
            Some(name) if !name.is_empty() && !name.eq_ignore_ascii_case(&self.db.name) => self
                .find_database(name)
                .map(|db| db.catalog.clone())
                .ok_or_else(|| Error::new(ErrorKind::Catalog, format!("Catalog \"{name}\" does not exist!"))),
            _ => Ok(self.catalog()),
        }
    }

    /// The table `table` of the database named `catalog`, in the first schema of its search path that has it if there is
    /// no `schema`. A temporary table is found only without the name of a database, as it is in none.
    fn table_named(
        &self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Arc<pintaildb_core::catalog::TableCatalogEntry>> {
        let database = catalog.filter(|name| !name.is_empty());
        let catalog = self.catalog_named(database)?;
        let path = self.search_path_for(database.unwrap_or(&self.db.name));
        if let (Some(_), None) = (database, schema.filter(|schema| !schema.is_empty())) {
            let found = path
                .schemas
                .iter()
                .find_map(|schema| catalog.get_table(Some(schema), table).ok());
            if let Some(found) = found {
                return Ok(found);
            }
            return catalog.get_table(Some(pintaildb_core::catalog::DEFAULT_SCHEMA), table);
        }
        let _search_path = pintaildb_core::catalog::SearchPathGuard::set(path);
        catalog.get_table(schema, table)
    }

    /// [`Self::table_columns`] of a table in the database named `catalog`.
    pub fn table_columns_in(
        &self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Vec<(String, LogicalType)>> {
        self.catalog_named(catalog)?;
        let entry = self.table_named(catalog, schema, table).map_err(|_| {
            Error::new(
                ErrorKind::Catalog,
                format!(
                    "Table \"{}{table}\" could not be found",
                    schema.map(|s| format!("{s}.")).unwrap_or_default()
                ),
            )
        })?;
        Ok(entry
            .columns
            .iter()
            .map(|column| (column.name.to_string(), column.ty.clone()))
            .collect())
    }

    /// `ClientContext::TableInfo`: the columns of the table `catalog.schema.table` (the database the connection uses
    /// without a catalog), or `None` when there is no such table (a view is not one); an error for a catalog there is
    /// none of.
    pub fn table_info(
        &self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Option<TableDescription>> {
        self.catalog_named(catalog)?;
        let Ok(entry) = self.table_named(catalog, schema, table) else {
            return Ok(None);
        };
        let columns = entry
            .logical_columns()
            .iter()
            .map(|column| TableDescriptionColumn {
                name: column.name.to_string(),
                ty: column.ty.clone(),
                // `ColumnDefinition::HasDefaultValue`: a generated column has none
                has_default: column
                    .definition
                    .is_some_and(|definition| definition.default_value.is_some()),
            })
            .collect();
        Ok(Some(TableDescription {
            catalog: entry.catalog.clone(),
            schema: entry.schema.clone(),
            table: entry.name.clone(),
            columns,
        }))
    }

    /// `Appender`'s `default_values`: the DEFAULT of each column of a table folded to a constant, NULL for a column
    /// without one, and `None` for a default that does not fold (as `nextval` or `now()`).
    pub fn table_column_defaults(
        &self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Vec<Option<Value>>> {
        let entry = self.table_named(catalog, schema, table)?;
        Ok(entry
            .columns
            .iter()
            .map(|column| match &column.default_value {
                None => Some(Value::null(column.ty.clone())),
                Some(default) if default.is_foldable() => evaluate_scalar(default).ok(),
                Some(_) => None,
            })
            .collect())
    }

    /// The functions the client registered on the database (`pintaildb_register_scalar_function`, ...), which every
    /// connection to it can call.
    pub fn user_functions(&self) -> Arc<pintaildb_core::function::udf::UserFunctions> {
        self.home.user_functions.clone()
    }

    /// `ClientContext::GetConnectionId`.
    /// `ClientContext::PendingQuery` with `allow_stream_result` + `StreamQueryResult::Fetch`: runs `sql` and gives
    /// `on_item` the columns of the last statement's result, then its rows a chunk at a time. A SELECT hands them
    /// over while it runs, so its rows are never all in memory; any other statement's result is gathered first.
    /// An error from `on_item` stops the query and is what this returns.
    pub fn query_stream(&mut self, sql: &str, on_item: &mut dyn FnMut(StreamItem) -> Result<()>) -> Result<()> {
        self.stream_with(|context| context.query(sql), on_item)
    }

    /// [`Self::query_stream`] for a prepared statement, with values for parameters `1`, `2`, ...
    pub fn execute_prepared_stream(
        &mut self,
        prepared: &PreparedStatementData,
        values: &[Value],
        on_item: &mut dyn FnMut(StreamItem) -> Result<()>,
    ) -> Result<()> {
        self.stream_with(|context| context.execute_prepared(prepared, values), on_item)
    }

    /// Runs `run` on a thread of its own while this thread gives `on_item` what its result collector sends.
    fn stream_with(
        &mut self,
        run: impl FnOnce(&mut Self) -> Result<MaterializedQueryResult> + Send,
        on_item: &mut dyn FnMut(StreamItem) -> Result<()>,
    ) -> Result<()> {
        /// Drops what the query could still send to, even when it panics, so that the reader stops waiting.
        struct EndStream<'a>(&'a mut ClientContext);
        impl Drop for EndStream<'_> {
            fn drop(&mut self) {
                self.0.result_request = None;
                self.0.result_target = None;
            }
        }
        let (sender, receiver) = result_stream();
        self.result_request = Some(ResultRequest::Stream(sender));
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let end = EndStream(self);
                let result = run(&mut *end.0);
                end.0.publish_session();
                result
            });
            let mut streamed = false;
            let mut stopped = None;
            for item in receiver.iter() {
                streamed |= matches!(item, StreamItem::Columns { .. });
                if let Err(error) = on_item(item) {
                    stopped = Some(error);
                    break;
                }
            }
            // a query still sending finds no reader, and stops
            drop(receiver);
            let result = worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            if let Some(error) = stopped {
                return Err(error);
            }
            let result = result?;
            if streamed {
                return Ok(());
            }
            on_item(StreamItem::Columns {
                names: result.names,
                types: result.types,
            })?;
            result.collection.chunks().try_for_each(|chunk| {
                let chunk = chunk?;
                if chunk.is_empty() {
                    return Ok(());
                }
                on_item(StreamItem::Chunk(chunk.into_owned()))
            })
        })
    }

    /// [`Self::query`] for a client that shows only the two ends of a result: of the rows of the last statement, if it
    /// is a SELECT, the result has the first and the last `keep`, and counts the others. Reading one of those is an
    /// error.
    pub fn query_ends(&mut self, sql: &str, keep: usize) -> Result<MaterializedQueryResult> {
        self.result_request = Some(ResultRequest::Ends(keep));
        let result = self.query(sql);
        self.result_request = None;
        self.result_target = None;
        result
    }

    /// Hands what a call asked for of its result ([`ResultRequest`]) to `statement`, if it is a query; any other
    /// statement drops it, and its result is gathered.
    fn arm_result_request(&mut self, statement: &Statement) {
        let request = self.result_request.take();
        self.result_target = request.filter(|_| matches!(statement, Statement::Select(_)));
        // its rows may be read long after it began, and it changes nothing a watch tells
        if self.result_target.is_some() {
            self.publish_session();
        }
    }

    /// `ClientContext::Interrupt`, from another thread: a handle that stops the query the connection runs.
    pub fn interrupt_handle(&self) -> pintaildb_core::execution::interrupt::InterruptHandle {
        self.interrupt.clone()
    }

    /// Has the next statements run under `handle`, the interrupt handle of a run of the caller's. An interrupt that
    /// came before a statement of the run started stops it: only a failed statement clears the handle. Gives back what
    /// [`Self::end_run`] takes to put the handle there was back.
    pub fn begin_run(
        &mut self,
        handle: pintaildb_core::execution::interrupt::InterruptHandle,
    ) -> (pintaildb_core::execution::interrupt::InterruptHandle, bool) {
        (
            std::mem::replace(&mut self.interrupt, handle),
            std::mem::replace(&mut self.interrupt_of_run, true),
        )
    }

    /// Ends the run [`Self::begin_run`] began, which gave `previous`.
    pub fn end_run(&mut self, previous: (pintaildb_core::execution::interrupt::InterruptHandle, bool)) {
        (self.interrupt, self.interrupt_of_run) = previous;
    }

    pub fn connection_id(&self) -> u64 {
        self.id
    }

    /// Adds a replacement scan: tables the catalog does not have that `scan` gives rows for.
    pub fn add_replacement_scan(&mut self, scan: pintaildb_core::planner::binder::ReplacementScan) {
        self.replacement_scans.0.push(scan);
    }

    /// `ClientContext::Append`: rows of the table's types into the table, as an INSERT of them.
    pub fn append(
        &mut self,
        schema: Option<&str>,
        table: &str,
        columns: Vec<(String, LogicalType)>,
        chunks: Vec<pintaildb_common::vector::DataChunk>,
    ) -> Result<()> {
        self.append_in(None, schema, table, columns, chunks)
    }

    /// [`Self::append`] to a table in the database named `catalog`.
    pub fn append_in(
        &mut self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
        columns: Vec<(String, LogicalType)>,
        chunks: Vec<pintaildb_common::vector::DataChunk>,
    ) -> Result<()> {
        use pintaildb_parser::ast::sql_identifier;
        // `Appender::ConstructQuery`: the table by catalog, schema and name (`TableDescription::qualified_name`),
        // with the columns only when the appender chose some (`GetExpectedNames`)
        let description = self.table_info(catalog, schema, table)?;
        let target = match &description {
            Some(found) => format!(
                "{}.{}.{}",
                sql_identifier(catalog.filter(|c| !c.is_empty()).unwrap_or(&found.catalog)),
                sql_identifier(&found.schema),
                sql_identifier(&found.table)
            ),
            None => [catalog, schema, Some(table)]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .map(sql_identifier)
                .collect::<Vec<_>>()
                .join("."),
        };
        let all_columns = self.table_columns_in(catalog, schema, table).ok();
        let every_column = all_columns
            .is_some_and(|all| all.len() == columns.len() && all.iter().zip(&columns).all(|((a, _), (b, _))| a == b));
        let mut query = format!("INSERT INTO {target}");
        if !every_column {
            let list: Vec<String> = columns.iter().map(|(name, _)| sql_identifier(name)).collect();
            query += &format!("({})", list.join(", "));
        }
        const APPENDED: &str = "__pintaildb_internal_appended_data";
        query += &format!(" FROM {APPENDED}");
        let (names, types): (Vec<String>, Vec<LogicalType>) = columns.into_iter().unzip();
        let names = if every_column { Vec::new() } else { names };
        self.append_query(&query, APPENDED, names, types, chunks)
    }

    /// `QueryAppender::FlushInternal` (`BaseAppender::ParseStatement` and `ClientContext::Append`): runs the single
    /// INSERT, DELETE or UPDATE statement of `query`, which reads the rows (of `types`) as the table `table_name`
    /// (`appended_data` without one), a CTE of the statement. The columns are `names`, then `col1`, `col2`, ...
    pub fn append_query(
        &mut self,
        query: &str,
        table_name: &str,
        mut names: Vec<String>,
        types: Vec<LogicalType>,
        chunks: Vec<pintaildb_common::vector::DataChunk>,
    ) -> Result<()> {
        let alias = if table_name.is_empty() {
            "appended_data"
        } else {
            table_name
        };
        // `Binder::Bind(ColumnDataRef &)`
        for i in names.len()..types.len() {
            names.push(format!("col{}", i + 1));
        }
        names.truncate(types.len());
        self.appended = Some((names, types, Arc::new(chunks)));
        self.appended_name = Some(alias.to_string());
        let result = self.query(query);
        self.appended = None;
        self.appended_name = None;
        result.map(drop)
    }

    /// `BaseAppender::ParseStatement`: the appender's rows as a CTE `alias` of the one statement, not materialized.
    fn add_appended_cte(statements: &mut [(Statement, String)], alias: &str) -> Result<()> {
        use pintaildb_parser::ast::{CteInfo, CteMaterialize};
        let [(statement, _)] = statements else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Expected exactly one query for appending data.",
            ));
        };
        let cte_map = match statement {
            Statement::Insert(insert) => &mut insert.cte_map,
            Statement::Delete(delete) => &mut delete.cte_map,
            Statement::Update(update) => &mut update.cte_map,
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "Unsupported statement type for appender: expected INSERT, DELETE, UPDATE or MERGE INTO",
                ));
            }
        };
        let Some(Statement::Select(select)) =
            pintaildb_parser::parse_ast("SELECT * FROM __internal_appender_chunks()")?
                .into_iter()
                .next()
        else {
            return Err(Error::new(ErrorKind::Internal, "the appender's CTE does not parse"));
        };
        let info = CteInfo {
            aliases: Vec::new(),
            query: Box::new(select.node),
            key_targets: Vec::new(),
            materialized: CteMaterialize::Never,
        };
        // first, so that the statement's own CTEs can read it too
        cte_map.0.retain(|(name, _)| !name.eq_ignore_ascii_case(alias));
        cte_map.0.insert(0, (alias.to_string(), info));
        Ok(())
    }

    pub fn query(&mut self, sql: &str) -> Result<MaterializedQueryResult> {
        self.with_room_for(sql, |context| {
            context
                .query_text(sql)
                .map_err(|error| context.process_error(&error, sql))
        })
    }

    /// Runs `work` with room on the stack for the syntax tree of `sql`, which it makes and drops.
    fn with_room_for<R>(&mut self, sql: &str, work: impl FnOnce(&mut Self) -> R) -> R {
        let max_depth = self.parser_options().max_expression_depth;
        stack::with_text(sql.len(), max_depth, || work(self))
    }

    /// `ClientContext::ProcessError`: the error as JSON with `errors_as_json`, or else with the line it is at.
    fn process_error(&self, error: &Error, sql: &str) -> Error {
        if self.setting_text("errors_as_json") == "true" {
            error_as_json(error)
        } else {
            with_error_location(error, sql)
        }
    }

    /// Parses `sql` into statements as running it would: with this session's parser settings
    /// (`integer_division`, `preserve_identifier_case`, ...).
    pub fn parse(&self, sql: &str) -> Result<Vec<Statement>> {
        pintaildb_parser::parse_ast_with(sql, &self.parser_options())
    }

    /// The settings this session parses SQL with: the result changes when one of them is set.
    pub fn parser_settings(&self) -> ParserOptions {
        self.parser_options()
    }

    /// Parses `sql` as [`Self::query`] would before running it: each statement with its text, from where it starts to
    /// where the next one does, and the locations in it counted from where that text starts, as parsing the text alone
    /// gives them. The parse is timed for the profile of the statements run next with
    /// [`Self::query_parsed`], and a parse error aborts an open transaction, as it does when [`Self::query`] parses.
    pub fn parse_with_text(&mut self, sql: &str) -> Result<Vec<(Statement, String)>> {
        let parse_start = std::time::Instant::now();
        let parsed = pintaildb_parser::parse_ast_with_own_text(sql, &self.parser_options());
        self.parse_span = Some((parse_start, std::time::Instant::now()));
        parsed.map_err(|error| {
            if let Some(transaction) = &mut self.transaction {
                transaction.apply_invalidation_policy(error.kind);
            }
            self.process_error(&error, sql)
        })
    }

    /// Runs a statement that [`Self::parse_with_text`] gave, with its `text`, as [`Self::query`] runs `text`; nothing
    /// parses it again.
    pub fn query_parsed(&mut self, statement: Statement, text: &str) -> Result<MaterializedQueryResult> {
        self.with_room_for(text, |context| {
            let _temp = SessionTemp::enter(&context.temp);
            context
                .run_statements(vec![(statement, text.to_string())], text)
                .map_err(|error| context.process_error(&error, text))
        })
    }

    /// [`Self::query_parsed`] with what [`Self::query_ends`] asks for: of a SELECT, the first and last `keep` rows.
    pub fn query_parsed_ends(
        &mut self,
        statement: Statement,
        text: &str,
        keep: usize,
    ) -> Result<MaterializedQueryResult> {
        self.result_request = Some(ResultRequest::Ends(keep));
        let result = self.query_parsed(statement, text);
        self.result_request = None;
        self.result_target = None;
        result
    }

    /// Parses one select-list expression ([`pintaildb_parser::parse_expression`]) with this session's parser
    /// settings.
    pub fn parse_expression(&self, text: &str) -> Result<Expr> {
        pintaildb_parser::parse_expression_with(text, &self.parser_options())
    }

    /// [`Self::query`] for a statement already parsed (or built), as running its text would run it. Its text, for
    /// logs, profiles, `current_query()` and error locations, is the statement printed as SQL.
    pub fn query_statement(&mut self, statement: Statement) -> Result<MaterializedQueryResult> {
        let text = statement.to_string();
        // nothing is parsed: the parser's span is empty, so its timing metrics are 0 with bounds, as for text
        let now = std::time::Instant::now();
        self.parse_span = Some((now, now));
        self.query_parsed(statement, &text)
    }

    /// [`Self::query_stream`] for a statement already parsed (or built).
    pub fn query_statement_stream(
        &mut self,
        statement: Statement,
        on_item: &mut dyn FnMut(StreamItem) -> Result<()>,
    ) -> Result<()> {
        self.stream_with(|context| context.query_statement(statement), on_item)
    }

    fn query_text(&mut self, sql: &str) -> Result<MaterializedQueryResult> {
        let _temp = SessionTemp::enter(&self.temp);
        let parse_start = std::time::Instant::now();
        let parsed = pintaildb_parser::parse_ast_with_text(sql, &self.parser_options());
        self.parse_span = Some((parse_start, std::time::Instant::now()));
        let statements = match parsed {
            Ok(statements) => statements,
            Err(error) => {
                if let Some(transaction) = &mut self.transaction {
                    transaction.apply_invalidation_policy(error.kind);
                }
                return Err(error);
            }
        };
        self.run_statements(statements, sql)
    }

    /// Runs `statements`, each with its text (for logging and profiling), parsed from `sql`; the result is the last
    /// one's.
    fn run_statements(
        &mut self,
        mut statements: Vec<(Statement, String)>,
        sql: &str,
    ) -> Result<MaterializedQueryResult> {
        if let Some(alias) = self.appended_name.take() {
            Self::add_appended_cte(&mut statements, &alias)?;
        }
        let mut result = MaterializedQueryResult {
            memory: None,
            names: Vec::new(),
            types: Vec::new(),
            collection: ResultCollection::new(Vec::new()),
        };
        self.current_query = sql.to_string();
        let last = statements.len().saturating_sub(1);
        for (index, (statement, text)) in statements.iter().enumerate() {
            // what the call asked for is of the result of the last statement, if it is a query
            if index == last {
                self.arm_result_request(statement);
            }
            self.begin_statement_logging(text)?;
            let target = self.log_target.clone();
            // `QueryProfiler::StartQuery`: a statement that starts with profiling on is profiled
            let profiled = self.profiling.then(std::time::Instant::now);
            self.pending_profile = None;
            self.last_profile = None;
            let profiler = profiled.map(|_| Arc::new(pintaildb_core::execution::profiler::OperatorProfiler::default()));
            let outcome = pintaildb_core::execution::profiler::with_profiler(profiler.clone(), || {
                let cache = self.external_file_cache();
                let delay = self
                    .setting("debug_local_file_system_delay_ms")
                    .and_then(|value| value.as_i128())
                    .and_then(|value| u64::try_from(value).ok())
                    .unwrap_or(0);
                pintaildb_core::execution::file_system::with_local_delay(delay, || {
                    pintaildb_core::storage::external_file_cache::with_cache(cache, || {
                        pintaildb_core::logging::with_file_logging(&target, || {
                            let old_casting = pintaildb_core::function::cast_rules::set_old_implicit_casting(
                                self.setting_text("old_implicit_casting") == "true",
                            );
                            let casts = pintaildb_core::function::cast_rules::RegisteredCastsGuard::set(
                                &self.home.user_functions,
                            );
                            let result = match self
                                .verify_no_parameters(statement)
                                .and_then(|()| self.verification_statement(statement))
                            {
                                Ok(Some(replacement)) => self.run_statement(&replacement),
                                Ok(None) => self.run_statement(statement),
                                Err(error) => Err(error),
                            };
                            drop(casts);
                            pintaildb_core::function::cast_rules::set_old_implicit_casting(old_casting);
                            result
                        })
                    })
                })
            });
            self.end_statement_logging();
            // EXPLAIN ANALYZE gives its profile as its result, and leaves `profiling_output` as it is
            let explain_analyze = matches!(
                statement,
                Statement::Explain {
                    explain_type: ExplainType::Analyze,
                    ..
                }
            );
            if let (Some(start), Some(profiler)) = (profiled, &profiler)
                && self.profiling
                && !explain_analyze
            {
                self.write_profile(text.trim(), start.elapsed(), profiler)?;
            }
            result = outcome?;
        }
        Ok(result)
    }

    /// `EnableProfiling` and `DisableProfiling`: the options are the profiling settings, set as SET sets them.
    fn profiling_call(
        &mut self,
        name: &str,
        call: &pintaildb_parser::ast::FunctionExpr,
    ) -> Result<MaterializedQueryResult> {
        if name == "disable_profiling" {
            if !call.args.is_empty() {
                return Err(Error::new(
                    ErrorKind::Binder,
                    "No function matches the given name and argument types 'disable_profiling'",
                ));
            }
            self.profiling = false;
            return Ok(Self::success());
        }
        let catalog = self.catalog();
        let constant = |expr: &Expr| -> Result<Value> {
            match &expr.kind {
                // `TableFunctionBinder`: a bare name is its text
                ExprKind::ColumnRef(names) if names.len() == 1 => Ok(Value::varchar(names[0].clone())),
                _ => evaluate_scalar(&bind_constant_expression(&catalog, expr)?),
            }
        };
        let (mut format, mut coverage, mut save_location, mut mode, mut metrics) = (None, None, None, None, None);
        // one parameter, `metrics`: a second positional argument matches no overload
        if call
            .args
            .iter()
            .filter(|argument| {
                pintaildb_core::planner::binder::named_argument(argument)
                    .name
                    .is_empty()
            })
            .count()
            > 1
        {
            return Err(Error::new(
                ErrorKind::Binder,
                "No function matches the given name and argument types 'enable_profiling(VARCHAR, VARCHAR)'. You might \
                 need to add explicit type casts.",
            ));
        }
        let mut named_seen = false;
        for argument in call.args.iter().map(pintaildb_core::planner::binder::named_argument) {
            if argument.name.is_empty() && named_seen {
                return Err(Error::new(
                    ErrorKind::Invalid,
                    "Unnamed parameters cannot come after named parameters",
                ));
            }
            named_seen |= !argument.name.is_empty();
            let value = constant(&argument.expr)?;
            if value.is_null() {
                continue;
            }
            let text = || value.try_to_string();
            match argument.name.to_lowercase().as_str() {
                // the parameter `metrics`: a pattern, or a list of names
                "" | "metrics" => {
                    let ty = value.logical_type();
                    let varchar = |ty: &LogicalType| {
                        matches!(
                            ty.id(),
                            pintaildb_common::types::LogicalTypeId::Varchar
                                | pintaildb_common::types::LogicalTypeId::StringLiteral
                        )
                    };
                    let list_of_names =
                        ty.id() == pintaildb_common::types::LogicalTypeId::List && ty.child_type().is_some_and(varchar);
                    if !varchar(ty) && !list_of_names {
                        return Err(Error::new(
                            ErrorKind::Binder,
                            format!(
                                "No function matches the given name and argument types 'enable_profiling({ty})'. You \
                                 might need to add explicit type casts.\n\tCandidate functions:\n\tenable_profiling(metrics \
                                 VARCHAR, format VARCHAR, coverage VARCHAR, save_location VARCHAR, mode VARCHAR)\n\t\
                                 enable_profiling(metrics VARCHAR[], format VARCHAR, coverage VARCHAR, save_location \
                                 VARCHAR, mode VARCHAR)"
                            ),
                        ));
                    }
                    metrics = Some(value.clone());
                }
                "format" => format = Some(text()?.to_lowercase()),
                "coverage" => coverage = Some(text()?.to_lowercase()),
                "save_location" => save_location = Some(text()?),
                "mode" => mode = Some(text()?.to_lowercase()),
                other => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("Invalid named parameter \"{other}\" for function enable_profiling"),
                    ));
                }
            }
        }
        let quoted = |text: &str| format!("'{}'", text.replace('\'', "''"));
        let run = |context: &mut Self, sql: String| -> Result<()> {
            let statement = pintaildb_parser::parse_ast(&sql)?.remove(0);
            context.execute_statement(&statement).map(drop)
        };
        if let (Some(format), Some(location)) = (&format, &save_location) {
            let file_type = file_extension(location);
            if file_type != "txt" && &file_type != format {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "EnableProfiling: the save_location must be a .txt file or match the specified format.",
                ));
            }
            run(self, "RESET profiling_output".to_string())?;
        }
        if let Some(format) = &format {
            if check_print_format(format).is_err() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("\"{format}\" is not a valid FORMAT argument"),
                ));
            }
            run(self, format!("SET enable_profiling = {}", quoted(format)))?;
        } else {
            // `client_config.enable_profiler = true`, in the format the setting has
            let current = match self.setting_text("enable_profiling") {
                format if format.is_empty() => "query_tree".to_string(),
                format => format,
            };
            run(self, format!("SET enable_profiling = {}", quoted(&current)))?;
        }
        if let Some(coverage) = &coverage {
            run(self, format!("SET profiling_coverage = {}", quoted(coverage)))?;
        }
        if let Some(location) = &save_location {
            run(self, format!("SET profiling_output = {}", quoted(location)))?;
        }
        if let Some(mode) = &mode {
            run(self, format!("SET profiling_mode = {}", quoted(mode)))?;
        }
        if let Some(metrics) = metrics {
            let list = match metrics.data() {
                pintaildb_common::value::ValueData::List(items) => items
                    .iter()
                    .map(|item| item.try_to_string().map(|text| quoted(&text)))
                    .collect::<Result<Vec<_>>>()?,
                _ => vec![quoted(&metrics.try_to_string()?)],
            };
            run(self, format!("SET tracked_metrics = [{}]", list.join(", ")))?;
        }
        Ok(Self::success())
    }

    /// `SubmitStatementInternal`: a statement run directly has no values for its parameters (`VerifyParameters`);
    /// a named one can read the user variable of its name.
    fn verify_no_parameters(&self, statement: &Statement) -> Result<()> {
        if self.parameters.is_some() || matches!(statement, Statement::Prepare { .. } | Statement::Execute { .. }) {
            return Ok(());
        }
        // `EXPLAIN PREPARE`: the parameters are the prepared statement's
        if let Statement::Explain { statement: inner, .. } = statement
            && matches!(&**inner, Statement::Prepare { .. })
        {
            return Ok(());
        }
        // the statements a PIVOT was rewritten into, a PREPARE among them, each by itself
        if let Statement::Multi(statements) = statement {
            return statements
                .iter()
                .try_for_each(|statement| self.verify_no_parameters(statement));
        }
        let missing: Vec<String> = parameter_names(&statement.to_string())
            .into_iter()
            .filter(|name| name.starts_with(|c: char| c.is_ascii_digit()) || !self.variables.contains_key(name))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Values were not provided for the following parameters: {}",
                missing.join(", ")
            ),
        ))
    }

    /// `ClientContext::Prepare`: checks one statement and keeps it to run later.
    pub fn prepare(&mut self, sql: &str) -> Result<Arc<PreparedStatementData>> {
        self.with_room_for(sql, |context| context.prepare_text(sql))
    }

    fn prepare_text(&mut self, sql: &str) -> Result<Arc<PreparedStatementData>> {
        let _temp = SessionTemp::enter(&self.temp);
        // `QueryProfiler::StartQuery`: preparing starts a query, which has no profile until it runs
        self.last_profile = None;
        let mut statements = pintaildb_parser::parse_ast_with(sql, &self.parser_options())?;
        if statements.len() != 1 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Cannot prepare multiple statements at once!",
            ));
        }
        let _casts = pintaildb_core::function::cast_rules::RegisteredCastsGuard::set(&self.home.user_functions);
        // binds names as running the statement does: with the schemas `USE` and `SET schema` give
        let _search_path = pintaildb_core::catalog::SearchPathGuard::set(self.search_path_for(&self.db.name.clone()));
        self.prepare_with_files(statements.remove(0))
    }

    /// [`Self::prepare`] for a statement already parsed (or built). Binding it gives the names and types of its
    /// result without running it.
    pub fn prepare_parsed(&mut self, statement: Statement) -> Result<Arc<PreparedStatementData>> {
        let _temp = SessionTemp::enter(&self.temp);
        self.last_profile = None;
        let _casts = pintaildb_core::function::cast_rules::RegisteredCastsGuard::set(&self.home.user_functions);
        let _search_path = pintaildb_core::catalog::SearchPathGuard::set(self.search_path_for(&self.db.name.clone()));
        self.prepare_with_files(statement)
    }

    /// [`Self::prepare_statement`] outside of a statement: binding reads the headers of the files the statement names,
    /// with this connection's files. The thread may have none, or still have those of another connection, which may
    /// read what this one may not.
    fn prepare_with_files(&mut self, statement: Statement) -> Result<Arc<PreparedStatementData>> {
        let files = self.start_files();
        pintaildb_core::execution::file_system::with_file_system(Some(files), || self.prepare_statement(statement))
    }

    /// What [`Self::query`] does with the `error` of a statement of `sql`, for a caller that runs no statement after
    /// `error` (preparing it failed, say): an open transaction is aborted, unless its policy spares such errors, and
    /// the error it gives back shows the place in `sql`.
    pub fn fail_statement(&mut self, error: &Error, sql: &str) -> Error {
        if let Some(transaction) = &mut self.transaction {
            transaction.apply_invalidation_policy(error.kind);
        }
        self.process_error(error, sql)
    }

    fn prepare_statement(&mut self, statement: Statement) -> Result<Arc<PreparedStatementData>> {
        // `PragmaHandler::HandlePragmaStatements`: a PRAGMA is expanded, its function looked up, while preparing
        if let Statement::Pragma(PragmaInfo { name, .. }) = &statement
            && self.home.user_functions.pragma(name).is_none()
            && let Some(error) = unknown_pragma(name)
        {
            return Err(error);
        }
        let text = statement.to_string();
        let declared = parameter_names(&text);
        // `BindingMode::PREPARE`: parameters bind as `BoundParameterExpression`s, which take the types their uses
        // give them
        let mut parameters = Arc::new(ParameterValues::inferring(declared.clone()));
        // `Binder::Bind(ExplainStatement &)`: the statement explained is bound, which checks it and gives its
        // parameters their types; the result is `explain_key` and `explain_value` whatever it explains
        let explained = match &statement {
            Statement::Explain { statement, .. } => Some(&**statement),
            _ => None,
        };
        let bound_statement = explained.unwrap_or(&statement);
        // these run without the binder, and have no parameters
        let client_statement = configuring_select(bound_statement).is_some()
            || matches!(
                bound_statement,
                Statement::SetVariable { .. }
                    | Statement::ResetVariable { .. }
                    | Statement::Pragma(_)
                    | Statement::Create(_)
                    | Statement::Drop(_)
                    | Statement::Vacuum { .. }
            )
            // `EXPLAIN EXECUTE name`: the prepared statement it names is bound when it runs
            || (explained.is_some() && matches!(bound_statement, Statement::Execute { .. }));
        let mut bound_at_prepare = false;
        let mut result_types = None;
        let mut columns = None;
        let mut parameter_types = HashMap::new();
        if !client_statement {
            let mut bound = self.bind_to_prepare(bound_statement, &parameters);
            parameter_types = parameters.inferred_types();
            if bound
                .as_ref()
                .is_err_and(|error| error.kind != ErrorKind::ParameterNotResolved)
            {
                // what pintail's binder does not handle yet with parameters of unknown types binds as before, with
                // the parameters as NULLs: a statement it binds is then not refused
                parameters = Arc::new(ParameterValues {
                    declared,
                    ..ParameterValues::default()
                });
                bound = self.bind_to_prepare(bound_statement, &parameters);
            }
            match bound {
                // `ParameterNotResolvedException`: bound again with the values on execution; the parameters after
                // the one that stopped binding are found in the text
                Err(error) if error.kind == ErrorKind::ParameterNotResolved => {
                    let mut seen = parameters.seen.lock();
                    for name in parameter_names(&statement.to_string()) {
                        if !seen.contains(&name) {
                            seen.push(name);
                        }
                    }
                    // `Planner::CreatePlan`: the result is one column `unknown` of type UNKNOWN
                    columns = Some((
                        vec!["unknown".to_string()],
                        vec![LogicalType::new(pintaildb_common::types::LogicalTypeId::Unknown)],
                    ));
                }
                other => {
                    (columns, result_types) = other?;
                    bound_at_prepare = true;
                }
            }
        }
        // `named_param_map` has the parameters of all of the text, also of a CTE nothing reads
        let seen = {
            let mut seen = parameters.seen.lock().clone();
            for name in &parameters.declared {
                if !seen.contains(name) {
                    seen.push(name.clone());
                }
            }
            seen
        };
        let has_parameters = !seen.is_empty();
        // a statement whose parameters have no types until it runs keeps no plan (`bound_all_parameters`); pintail
        // binds a statement with parameters again whenever it runs, so it takes any statement with parameters to be
        // one
        if !bound_at_prepare || has_parameters {
            result_types = None;
        }
        if explained.is_some() {
            columns = Some((
                vec!["explain_key".to_string(), "explain_value".to_string()],
                vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            ));
            // the plan it shows depends on the data, as one that reads the database does
            result_types = None;
        }
        Ok(Arc::new(PreparedStatementData {
            statement,
            text_length: text.len(),
            parameters: seen,
            parameter_types,
            result_types,
            columns,
            // with parameters, `RequireRebind` binds again whenever a value's type is not the one bound, which pintail
            // does not track: such a statement is taken to be bound again
            default_collation: (bound_at_prepare && !has_parameters).then(|| self.setting_text("default_collation")),
        }))
    }

    /// Binds `statement` with `parameters` to prepare it: the names and types of its result, and what
    /// `pintaildb_prepared_statements()` gives as its result types. A column whose type depends on a parameter of a type
    /// not known yet is a `ParameterNotResolvedException` (`ExpressionBinder::Bind` of a root expression).
    #[allow(clippy::type_complexity)]
    fn bind_to_prepare(
        &mut self,
        statement: &Statement,
        parameters: &Arc<ParameterValues>,
    ) -> Result<(Option<(Vec<String>, Vec<LogicalType>)>, Option<Vec<String>>)> {
        if let Some((ctes, rest)) = dml_cte::split(statement) {
            self.bind_dml_ctes(&ctes, &rest, parameters)?;
            return Ok((None, None));
        }
        // in the database it runs in
        if let Some((database, routed)) = self.route_to_database(statement)? {
            let previous = std::mem::replace(&mut self.db, database);
            let was_routed = self.routed_from.replace(previous.name.clone());
            let result = self.bind_to_prepare(&routed, parameters);
            self.routed_from = was_routed;
            self.db = previous;
            return result;
        }
        if is_write(statement) {
            self.bind_index_keys();
        }
        let _search_path = pintaildb_core::catalog::SearchPathGuard::set(self.search_path_for(&self.db.name.clone()));
        let catalog = self.catalog();
        let mut binder = Binder::with_options(&catalog, self.bind_options());
        binder.parameters = Some(parameters.clone());
        binder.session = Some(self.session_values());
        let bound = pintaildb_core::function::binder::while_preparing(|| binder.bind(statement))?;
        stack::with_levels(binder.levels_below(), || {
            // the whole of it moves in, so that its plan is dropped in here
            let bound = bound;
            if bound
                .types
                .iter()
                .any(|ty| ty.contains_id(pintaildb_common::types::LogicalTypeId::Unknown))
            {
                return Err(Error::new(
                    ErrorKind::ParameterNotResolved,
                    "Could not determine the types of the prepared statement parameters",
                ));
            }
            use pintaildb_core::planner::binder::StatementReturnType;
            // `PintailDBPreparedStatementsFunction`: the types of a plan that was kept, which one that reads the data of
            // the database is not (the statistics it was planned with could change)
            let result_types = match bound.return_type {
                StatementReturnType::ChangedRows => Some(vec!["BIGINT".to_string()]),
                StatementReturnType::QueryResult if !reads_database(&bound.plan) => {
                    Some(bound.types.iter().map(ToString::to_string).collect())
                }
                _ => None,
            };
            Ok((Some((bound.names, bound.types)), result_types))
        })
    }

    /// `ClientContext::GetTableNames`: the tables the single statement of `sql` reads, bound in
    /// `BindingMode::EXTRACT_NAMES` (or `EXTRACT_QUALIFIED_NAMES`, which gives them as written), in order.
    pub fn get_table_names(&mut self, sql: &str, qualified: bool) -> Result<Vec<String>> {
        let _temp = SessionTemp::enter(&self.temp);
        let statements = pintaildb_parser::parse_ast_with(sql, &self.parser_options())?;
        let [statement] = statements.as_slice() else {
            return Err(Error::new(ErrorKind::InvalidInput, "Expected a single statement"));
        };
        let catalog = self.catalog();
        let mut binder = Binder::with_options(&catalog, self.bind_options());
        binder.session = Some(self.session_values());
        let names = binder.extract_table_names(qualified);
        // binding reads files, as in `prepare_with_files`
        let bound = pintaildb_core::execution::file_system::with_file_system(Some(self.start_files()), || {
            binder.bind(statement)
        })?;
        stack::with_levels(binder.levels_below(), || drop(bound));
        Ok(names.names())
    }

    /// `StatementProperties` of the last statement of `sql`: its type, and what its result holds. `None` when
    /// `sql` doesn't parse.
    pub fn statement_properties(&self, sql: &str) -> Option<StatementProperties> {
        let statements = pintaildb_parser::parse_ast_with(sql, &self.parser_options()).ok()?;
        Some(self.properties_of(statements.last()?))
    }

    /// `Connection::ExtractStatements`: the text of each statement of `sql`, to prepare one at a time.
    /// A parser error ends the transaction as a query's would (`ApplyInvalidationPolicy`).
    pub fn extract_statements(&mut self, sql: &str) -> Result<Vec<String>> {
        match pintaildb_parser::parse_ast_with_text(sql, &self.parser_options()) {
            Ok(statements) => Ok(statements.into_iter().map(|(_, text)| text).collect()),
            Err(error) => {
                if let Some(transaction) = &mut self.transaction {
                    transaction.apply_invalidation_policy(error.kind);
                }
                Err(self.process_error(&error, sql))
            }
        }
    }

    fn properties_of(&self, statement: &Statement) -> StatementProperties {
        statement_type::statement_properties(statement, &|name| {
            let prepared = self.prepared_statements.get(&name.to_lowercase())?;
            Some(self.properties_of(&prepared.statement))
        })
    }

    /// `PreparedStatement::Execute` with values for parameters by name (`1`, `2`, ... for positional ones). Each
    /// value is of the type it has (`BoundParameterData`), not a literal that may take the type its use asks for.
    pub fn execute_prepared_named(
        &mut self,
        prepared: &PreparedStatementData,
        values: HashMap<String, Value>,
    ) -> Result<MaterializedQueryResult> {
        let _temp = SessionTemp::enter(&self.temp);
        let values: HashMap<String, Value> = values
            .into_iter()
            .map(|(name, value)| (name.to_lowercase(), value))
            .collect();
        let typed = values
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(name, _)| name.clone())
            .collect();
        self.execute_with(prepared, values, typed)
    }

    /// `PreparedStatement::Execute` with values for parameters `1`, `2`, ...
    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedStatementData,
        values: &[Value],
    ) -> Result<MaterializedQueryResult> {
        let _temp = SessionTemp::enter(&self.temp);
        let named = values
            .iter()
            .enumerate()
            .map(|(i, value)| ((i + 1).to_string(), value.clone()))
            .collect();
        self.execute_with(prepared, named, HashSet::new())
    }

    /// `PreparedStatement::VerifyParameters`, then the statement with these values.
    fn execute_with(
        &mut self,
        prepared: &PreparedStatementData,
        values: HashMap<String, Value>,
        typed: HashSet<String>,
    ) -> Result<MaterializedQueryResult> {
        let _casts = pintaildb_core::function::cast_rules::RegisteredCastsGuard::set(&self.home.user_functions);
        let mut excess: Vec<&str> = values
            .keys()
            .filter(|k| !prepared.parameters.contains(*k))
            .map(String::as_str)
            .collect();
        if !excess.is_empty() {
            excess.sort_unstable();
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Parameter argument/count mismatch, identifiers of the excess parameters: {}",
                    excess.join(", ")
                ),
            ));
        }
        let missing: Vec<&str> = prepared
            .parameters
            .iter()
            .filter(|p| !values.contains_key(*p))
            // `MissingValuesException`: a user variable of that name stands in
            .filter(|p| p.starts_with(|c: char| c.is_ascii_digit()) || !self.variables.contains_key(*p))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Values were not provided for the following parameters: {}",
                    missing.join(", ")
                ),
            ));
        }
        self.parameters = Some(Arc::new(ParameterValues {
            values: Some(values),
            typed,
            ..ParameterValues::default()
        }));
        let collation = match &prepared.default_collation {
            Some(collation) => self.prepared_collation.replace(collation.clone()),
            None => self.prepared_collation.take(),
        };
        // `QueryProfiler::StartQuery`: a statement that starts with profiling on is profiled
        let profiled = self.profiling.then(std::time::Instant::now);
        self.pending_profile = None;
        self.last_profile = None;
        let profiler = profiled.map(|_| Arc::new(pintaildb_core::execution::profiler::OperatorProfiler::default()));
        self.arm_result_request(&prepared.statement);
        let max_depth = self.parser_options().max_expression_depth;
        let result = pintaildb_core::execution::profiler::with_profiler(profiler.clone(), || {
            stack::with_text(prepared.text_length, max_depth, || {
                self.run_statement(&prepared.statement)
            })
        });
        self.result_target = None;
        self.prepared_collation = collation;
        self.parameters = None;
        if let (Some(start), Some(profiler)) = (profiled, &profiler)
            && self.profiling
        {
            self.write_profile(&prepared.statement.to_string(), start.elapsed(), profiler)?;
        }
        result
    }

    /// `QueryProfiler::GetResult` of the last statement, if profiling is on and it was profiled with a plan
    /// (`pintaildb_get_profiling_info`).
    pub fn profiling_info(&self) -> Option<Arc<pintaildb_core::execution::profiler::ProfileResult>> {
        if !self.profiling {
            return None;
        }
        self.last_profile.clone()
    }

    /// `ClientContext::RunTransactionStatementInternal`.
    fn run_transaction_statement(
        &mut self,
        transaction_type: TransactionType,
        modifier: TransactionModifier,
    ) -> Result<MaterializedQueryResult> {
        let result = self.change_transaction(transaction_type, modifier);
        // the last to use a database that was detached meanwhile
        let closed = self.close_detached_home();
        result.and_then(|result| closed.map(|()| result))
    }

    fn change_transaction(
        &mut self,
        transaction_type: TransactionType,
        modifier: TransactionModifier,
    ) -> Result<MaterializedQueryResult> {
        let error = |message: &str| Error::new(ErrorKind::Transaction, message);
        match transaction_type {
            TransactionType::Begin => {
                match &self.transaction {
                    Some(transaction) if transaction.invalidated => return Err(error(INVALIDATED_TRANSACTION)),
                    Some(_) => return Err(error("cannot start a transaction within a transaction")),
                    None => {}
                }
                self.db.transactions.lock().open.insert(self.id);
                self.transaction = Some(ActiveTransaction {
                    number: self.statement_transaction,
                    read_only: modifier == TransactionModifier::ReadOnly,
                    invalidated: false,
                    invalidation_policy: self.setting_text("default_transaction_invalidation_policy"),
                    forks: Vec::new(),
                    only_read: Vec::new(),
                    attached: Vec::new(),
                    modified: None,
                    started: pintaildb_core::execution::temporary::now_micros(),
                    secret_undo: Vec::new(),
                });
                if self
                    .setting_text("immediate_transaction_mode")
                    .eq_ignore_ascii_case("true")
                {
                    self.start_on_database();
                }
            }
            TransactionType::Commit => {
                let Some(mut transaction) = self.transaction.take() else {
                    return Err(error("cannot commit - no transaction is active"));
                };
                // `MetaTransaction::Commit`: a transaction that touched an invalidated database fails, and rolls back
                if let Some(error) = self.touched_invalid(&transaction) {
                    self.end_transaction(transaction);
                    return Err(error);
                }
                // COMMIT of an invalidated transaction rolls it back
                let rollback = transaction.invalidated;
                if !rollback
                    && transaction.forks.iter().any(|(_, fork)| fork.dirty)
                    && let Some(error) = self.forced_commit_failure()
                {
                    self.end_transaction(transaction);
                    return Err(error);
                }
                // what is left of large inserts goes to blocks before the lock, and with nothing done if it can't
                if !rollback {
                    let written = pintaildb_core::execution::temporary::with_threads(self.thread_count(), || {
                        let mut forks = transaction.forks.iter().filter(|(_, fork)| fork.dirty);
                        forks.try_for_each(|(_, fork)| fork.write_rest_ahead())
                    });
                    if let Err(error) = written {
                        self.end_transaction(transaction);
                        return Err(pintaildb_core::catalog::failed_commit(error));
                    }
                }
                let databases: Vec<_> = transaction.forks.iter().map(|(database, _)| database.clone()).collect();
                let only_read: Vec<bool> = (0..databases.len()).map(|at| transaction.only_read(at)).collect();
                let modified = transaction.modified.clone();
                let is_modified =
                    |database: &Arc<DatabaseInstance>| modified.as_ref().is_some_and(|db| Arc::ptr_eq(db, database));
                // the one it wrote to comes last, and its lock is kept until the log has what it wrote: with another
                // one to wait for then, two transactions could wait for each other
                let mut held = None;
                if !rollback {
                    let mut order: Vec<usize> = (0..databases.len()).filter(|&at| !only_read[at]).collect();
                    order.sort_by_key(|&at| is_modified(&databases[at]));
                    for at in order {
                        let writing = databases[at].statements.write();
                        let valid = self.check_valid(&databases[at]);
                        if let Err(error) = valid.and_then(|()| transaction.forks[at].1.commit()) {
                            drop(writing);
                            self.end_transaction(transaction);
                            return Err(error);
                        }
                        if is_modified(&databases[at]) {
                            held = Some(writing);
                        }
                    }
                }
                if !rollback {
                    // the secrets it changed stay as they are
                    transaction.secret_undo.clear();
                }
                self.end_transaction(transaction);
                if !rollback {
                    let mut result = Ok(());
                    if let Some(modified) = modified.as_ref().filter(|_| held.is_some()) {
                        result = self.log_commit_of(modified, held.take());
                    }
                    let others = databases.iter().zip(&only_read).filter(|(_, only_read)| !**only_read);
                    for (database, _) in others.filter(|(database, _)| !is_modified(database)) {
                        result = result.and(self.log_commit_of(database, None));
                    }
                    result?;
                }
                // what still refers to one of them would keep it from being closed
                drop(held);
                drop(modified);
                // a database detached while this transaction had it closes now
                for database in databases {
                    if self.is_detached(&database) {
                        self.close_detached(database)?;
                    }
                }
            }
            TransactionType::Rollback => {
                let Some(transaction) = self.transaction.take() else {
                    return Err(error("cannot rollback - no transaction is active"));
                };
                let invalid = self.touched_invalid(&transaction);
                let databases: Vec<_> = transaction.forks.iter().map(|(database, _)| database.clone()).collect();
                // what the transaction attached is not attached any more; what it detached stays detached
                transaction
                    .attached
                    .iter()
                    .for_each(|database| database.mark_detached());
                let mut attached = self.home.attached.write();
                attached.retain(|_, database| !transaction.attached.iter().any(|a| Arc::ptr_eq(a, database)));
                drop(attached);
                self.end_transaction(transaction);
                if let Some(error) = invalid {
                    return Err(error);
                }
                for database in databases {
                    if self.is_detached(&database) {
                        self.close_detached(database)?;
                    }
                }
            }
        }
        Ok(Self::success())
    }

    /// `table` of `database` has its first `rows` rows again, after a statement that adds some failed. Where those can't
    /// be read, nothing more is done to the database until it is opened again, which has them.
    fn undo_append(database: &DatabaseInstance, table: &pintaildb_core::catalog::TableCatalogEntry, rows: usize) {
        if let Err(error) = table.truncate(rows) {
            database.invalidate(&format!(
                "The rows of a statement that failed can't be taken back: {}",
                error.message
            ));
        }
    }

    /// A commit to `database`, as far as this connection can fail one. Its lock is `held` since it was written, if it is.
    fn log_commit_of(&self, database: &Arc<DatabaseInstance>, held: Option<statement_lock::Writing<'_>>) -> Result<()> {
        let abort = self.setting_text("debug_checkpoint_abort").to_lowercase();
        let entry_limit = self
            .setting_text("wal_autocheckpoint_entries")
            .trim()
            .parse()
            .unwrap_or(0);
        let valid = || self.check_valid(database);
        // the row groups that go to blocks with the commit are encoded on threads, as those of the statement were
        let committed = pintaildb_core::execution::temporary::with_threads(self.thread_count(), || {
            database.log_commit(held, self.checkpoint_threshold(), entry_limit, &abort, &valid)
        })?;
        match committed {
            None => Ok(()),
            Some((error, true)) => Err(self.autocheckpoint_error(database, error)),
            // `error.Merge`: with nothing in the log, the commit failed (`TransactionContext::Commit`)
            Some((error, false)) => {
                let failure = self.checkpoint_failure(database, error);
                Err(Error::new(
                    ErrorKind::Transaction,
                    format!("Failed to commit: {}", failure.message),
                ))
            }
        }
    }

    /// `SingleFileStorageManager::CreateCheckpoint` failing: what is on disk can't be vouched for now, and only the
    /// database a connection was made to takes everything down with it.
    fn checkpoint_failure(&self, database: &Arc<DatabaseInstance>, error: Error) -> Error {
        database.invalidate(&error.message);
        if Arc::ptr_eq(database, &self.home) {
            return Error::new(
                ErrorKind::Fatal,
                format!("Failed to create checkpoint because of error: {}", error.message),
            );
        }
        Error::new(
            ErrorKind::Io,
            format!(
                "Checkpoint failed for database \"{}\". The database has been invalidated. Original error: {}",
                database.name, error.message
            ),
        )
    }

    /// `BuildAutocheckpointError`: the commit is durable, its checkpoint failed.
    fn autocheckpoint_error(&self, database: &Arc<DatabaseInstance>, error: Error) -> Error {
        let failure = self.checkpoint_failure(database, error);
        let recovery = if Arc::ptr_eq(database, &self.home) {
            "Reopen the database instance to recover."
        } else {
            "Detach and reattach the database to recover."
        };
        Error::new(
            failure.kind,
            format!(
                "Transaction COMMIT succeeded and is durable, but the autocheckpoint failed. {recovery} {}",
                failure.message
            ),
        )
    }

    /// What `debug_force_commit_failure` and `debug_force_wal_fsync_failure` turn a commit into,
    /// before anything of it reached the log.
    fn forced_commit_failure(&self) -> Option<Error> {
        if self
            .setting_text("debug_force_commit_failure")
            .eq_ignore_ascii_case("true")
        {
            // what can't be reverted leaves nothing to go on with
            if self
                .setting_text("debug_force_commit_revert_failure")
                .eq_ignore_ascii_case("true")
            {
                self.db
                    .invalidate("Forced RevertCommit failure (debug_force_commit_revert_failure)");
            }
            return Some(Error::new(
                ErrorKind::InvalidInput,
                "Forced commit failure (debug_force_commit_failure)",
            ));
        }
        let file = self.db.file.as_ref()?;
        if self.db.log_sync_failed.load(AtomicOrdering::SeqCst) {
            return Some(Error::new(
                ErrorKind::Io,
                format!(
                    "Cannot sync WAL \"{}.wal\": a previous sync of this WAL has failed",
                    file.path.display()
                ),
            ));
        }
        if self
            .setting_text("debug_force_wal_fsync_failure")
            .eq_ignore_ascii_case("true")
        {
            self.db.log_sync_failed.store(true, AtomicOrdering::SeqCst);
            return Some(Error::new(
                ErrorKind::Io,
                "debug_force_wal_fsync_failure: injected WAL fsync failure",
            ));
        }
        // `before_wal_flush` crashes while the log is written (`DatabaseInstance::log_commit`)
        None
    }

    /// What the commit of a statement outside of a transaction may have to go back to, and whether that is for a table
    /// with a DEFERRED key, which the commit checks. Otherwise only a commit that is made to fail needs it. With the
    /// lock to write of the database.
    fn undo_for_commit(&self) -> (bool, Option<pintaildb_core::catalog::CatalogSnapshot>) {
        let deferred = !self.catalog().deferred_tables().is_empty();
        let undo = (deferred || self.commit_may_fail()).then(|| self.catalog().snapshot());
        (deferred, undo)
    }

    fn commit_may_fail(&self) -> bool {
        self.db.log_sync_failed.load(AtomicOrdering::SeqCst)
            || self
                .setting_text("debug_force_commit_failure")
                .eq_ignore_ascii_case("true")
            || self
                .setting_text("debug_force_wal_fsync_failure")
                .eq_ignore_ascii_case("true")
            || self
                .setting_text("debug_checkpoint_abort")
                .eq_ignore_ascii_case("before_wal_flush")
    }

    /// Whether `database` was detached: it is not the connection's, nor attached to it.
    fn is_detached(&self, database: &Arc<DatabaseInstance>) -> bool {
        !Arc::ptr_eq(database, &self.home) && !self.home.attached.read().values().any(|a| Arc::ptr_eq(a, database))
    }

    /// The error of a database the transaction touched that checkpointing invalidated since, if any.
    fn touched_invalid(&self, transaction: &ActiveTransaction) -> Option<Error> {
        transaction
            .forks
            .iter()
            .filter(|(database, _)| !Arc::ptr_eq(database, &self.home))
            .find_map(|(database, _)| self.check_valid(database).err())
    }

    /// `ValidChecker`: a database that had a fatal error takes nothing more, and neither does what
    /// else is attached if it was the one this connection was made to. Nor does one that was detached and closed.
    fn check_valid(&self, database: &DatabaseInstance) -> Result<()> {
        if let Some(reason) = &*self.home.invalid.lock() {
            return Err(Error::new(
                ErrorKind::Fatal,
                format!(
                    "Failed: database has been invalidated because of a previous fatal error. The database must be \
                     restarted prior to being used again.\nOriginal error: \"{reason}\""
                ),
            ));
        }
        if let Some(reason) = &*database.invalid.lock() {
            return Err(database.invalid_error(reason));
        }
        if database.closed.load(AtomicOrdering::SeqCst) {
            return Err(Error::new(
                ErrorKind::Catalog,
                format!("Catalog with name {} does not exist!", database.name),
            ));
        }
        Ok(())
    }

    fn end_transaction(&self, mut transaction: ActiveTransaction) {
        // what a committed transaction changed of the secrets was cleared; anything else rolls back
        self.undo_secret_changes(std::mem::take(&mut transaction.secret_undo));
        for (database, _) in &transaction.forks {
            database.transactions.lock().open.remove(&self.id);
        }
        self.db.transactions.lock().open.remove(&self.id);
        // BEGIN counted it at the database that was the default one then
        self.home.transactions.lock().open.remove(&self.id);
        for database in self.home.attached.read().values() {
            database.transactions.lock().open.remove(&self.id);
        }
    }

    /// `plan` written as a plan fragment and read back (`planner::fragment::round_trip`), each of its tables found by
    /// name in the catalog of this connection that holds it, and the very table the plan had; a plan the format cannot
    /// hold yet stays as it is, and so does one with a table no catalog finds by its name.
    fn verify_fragment(
        &self,
        plan: pintaildb_core::planner::logical::LogicalOperator,
    ) -> Result<pintaildb_core::planner::logical::LogicalOperator> {
        use pintaildb_core::planner::fragment;
        type Key = (String, String, String);
        // the catalogs this connection sees: its transaction's forks, its database's, and those attached
        let mut candidates = vec![self.catalog(), self.db.catalog.clone(), self.home.catalog.clone()];
        if let Some(transaction) = &self.transaction {
            candidates.extend(transaction.forks.iter().map(|(_, fork)| fork.catalog.clone()));
        }
        candidates.extend(self.home.attached.read().values().map(|db| db.catalog.clone()));
        let mut found: HashMap<Key, (Arc<Catalog>, Arc<pintaildb_core::catalog::TableCatalogEntry>)> = HashMap::new();
        for table in fragment::tables(&plan) {
            let key = (table.catalog.clone(), table.schema.clone(), table.name.clone());
            if let Some((_, other)) = found.get(&key) {
                if Arc::ptr_eq(other, &table) {
                    continue;
                }
                // tables of attached databases can share all three names: a fragment can't tell them apart yet
                fragment::not_written(&format!(
                    "{} two tables named {}.{}.{}",
                    fragment::UNSUPPORTED,
                    table.catalog,
                    table.schema,
                    table.name
                ));
                return Ok(plan);
            }
            let holder = candidates.iter().find(|catalog| {
                catalog
                    .get_table(Some(&table.schema), &table.name)
                    .is_ok_and(|entry| Arc::ptr_eq(&entry, &table))
            });
            let Some(holder) = holder else {
                fragment::not_written(&format!(
                    "{} the table {} that no catalog finds by its name",
                    fragment::UNSUPPORTED,
                    table.name
                ));
                return Ok(plan);
            };
            found.insert(key, (holder.clone(), table));
        }
        let lookup: fragment::TableLookup = Arc::new(move |catalog: &str, schema: &str, name: &str| {
            let key = (catalog.to_string(), schema.to_string(), name.to_string());
            let (holder, original) = found
                .get(&key)
                .ok_or_else(|| Error::new(ErrorKind::Catalog, format!("Catalog \"{catalog}\" does not exist!")))?;
            let entry = holder.get_table(Some(schema), name)?;
            if !Arc::ptr_eq(original, &entry) {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("the catalog finds another table than the plan's for {catalog}.{schema}.{name}"),
                ));
            }
            Ok(entry)
        });
        Ok(match fragment::round_trip(&plan, lookup)? {
            fragment::RoundTrip::Read(read) => *read,
            fragment::RoundTrip::Unsupported(_) => plan,
        })
    }

    /// The catalog that statements of this connection use: the fork of the transaction, or the
    /// database's own.
    fn catalog(&self) -> Arc<Catalog> {
        self.catalog_of(&self.db)
    }

    /// The catalog of `database` as this connection sees it, with what its transaction changed.
    fn catalog_of(&self, database: &DatabaseInstance) -> Arc<Catalog> {
        self.fork_of(database)
            .map_or_else(|| database.catalog.clone(), |fork| fork.catalog.clone())
    }

    fn fork(&self) -> Option<&Fork> {
        self.fork_of(&self.db)
    }

    fn fork_of(&self, database: &DatabaseInstance) -> Option<&Fork> {
        let forks = &self.transaction.as_ref()?.forks;
        forks
            .iter()
            .map(|(_, fork)| fork)
            .find(|fork| fork.is_of(&database.catalog))
    }

    /// The catalog of `database` as the transaction sees it.
    fn catalog_in_transaction(&self, database: &DatabaseInstance) -> Arc<Catalog> {
        self.fork_of(database)
            .map_or_else(|| database.catalog.clone(), |fork| fork.catalog.clone())
    }

    /// `DataTable::IsMainTable`: an INSERT, UPDATE, DELETE or CREATE INDEX of a table that another transaction altered or dropped,
    /// and holds or committed after this one started, conflicts. An INSERT or UPDATE as it starts; a DELETE when it
    /// commits (`CommitState`), which outside of a transaction is now and in one is left to the commit.
    fn check_table_conflict(&self, statement: &Statement) -> Result<()> {
        let base = |table: &pintaildb_parser::ast::TableRef| match &table.kind {
            pintaildb_parser::ast::TableRefKind::BaseTable { name, .. } => Some(name.clone()),
            _ => None,
        };
        // `DependencyManager::AlterObject`: an index another transaction is creating depends on the table too
        if let Statement::Alter(info) = statement
            && !matches!(
                info.kind,
                pintaildb_parser::ast::AlterKind::AddColumn { .. }
                    | pintaildb_parser::ast::AlterKind::SetDefault { .. }
                    | pintaildb_parser::ast::AlterKind::SetTableOptions(_)
                    | pintaildb_parser::ast::AlterKind::ResetTableOptions(_)
                    | pintaildb_parser::ast::AlterKind::SetComment { .. }
                    | pintaildb_parser::ast::AlterKind::SetColumnComment { .. }
            )
            && let Ok(table) = self
                .catalog()
                .get_table(schema_of(&info.name).ok().flatten().as_deref(), &info.name.name)
        {
            let pending = match self.fork() {
                Some(fork) => fork.pending_index(&table.schema, &table.name),
                None => self.db.catalog.pending_index(&table.schema, &table.name, 0),
            };
            if pending {
                return Err(Error::new(
                    ErrorKind::Dependency,
                    format!(
                        "Cannot alter entry {} because there are entries that depend on it.",
                        sql_quoted_identifier(&table.name)
                    ),
                ));
            }
        }
        let (name, action) = match statement {
            Statement::Insert(insert) => (Some(insert.table.clone()), "insert"),
            Statement::Update(update) => (base(&update.table), "update"),
            Statement::Delete(delete) if self.transaction.is_none() => (base(&delete.table), "delete"),
            // a key is an index (`PhysicalCreateIndex`)
            Statement::Alter(info)
                if matches!(
                    info.kind,
                    pintaildb_parser::ast::AlterKind::AddConstraint(pintaildb_parser::ast::Constraint::Unique { .. })
                ) =>
            {
                (Some(info.name.clone()), "index")
            }
            Statement::Create(info) => match &info.kind {
                CreateKind::Index { table, .. } => (
                    Some(pintaildb_parser::ast::QualifiedName {
                        qualification: info.name.qualification.clone(),
                        name: table.clone(),
                    }),
                    "index",
                ),
                _ => (None, ""),
            },
            _ => (None, ""),
        };
        let Some(name) = name else { return Ok(()) };
        let Ok(table) = self
            .catalog()
            .get_table(schema_of(&name).ok().flatten().as_deref(), &name.name)
        else {
            return Ok(());
        };
        let conflict = match self.fork() {
            Some(fork) => fork.table_conflict(&table.schema, &table.name),
            None => self.db.catalog.table_conflict(&table.schema, &table.name, 0, u64::MAX),
        };
        let Some(modification) = conflict else { return Ok(()) };
        let message = match action {
            "insert" => format!(
                "Transaction conflict: attempting to insert into table \"{}\" but it has been {modification} by a different \
                 transaction",
                table.name.replace('"', "\"\"")
            ),
            "update" => format!(
                "Transaction conflict: attempting to update table \"{}\" but it has been {modification} by a different \
                 transaction",
                table.name.replace('"', "\"\"")
            ),
            // `PhysicalCreateIndex::GetGlobalSinkState`
            "index" => "Transaction conflict: cannot add an index to a table that has been altered or dropped".into(),
            // (the commit of the statement fails)
            _ => format!(
                "Failed to commit: Attempting to modify table \"{}\" but another transaction has {modification} this table",
                table.name.replace('"', "\"\"")
            ),
        };
        Err(Error::new(ErrorKind::Transaction, message))
    }

    /// Where the entry is that `statement`, which `is_write`, writes.
    fn write_target(&self, statement: &Statement) -> WriteTarget {
        fn table_of(table: &pintaildb_parser::ast::TableRef) -> Option<&QualifiedName> {
            match &table.kind {
                pintaildb_parser::ast::TableRefKind::BaseTable { name, .. } => Some(name),
                _ => None,
            }
        }
        let is_qualified = |name: &QualifiedName| !name.qualification.is_empty();
        let catalog = self.catalog();
        let (qualified, found) = match statement {
            Statement::Drop(info) if info.entry_type == "TRIGGER" => {
                // its table can be in another database, which only running it finds
                let table = info.trigger_table.as_deref().and_then(table_of);
                return Self::trigger_target_of(&catalog, table);
            }
            Statement::Create(info) => match &info.kind {
                CreateKind::Trigger { table, .. } => return Self::trigger_target_of(&catalog, table_of(table)),
                CreateKind::Index { table, .. } => {
                    let table = QualifiedName {
                        qualification: info.name.qualification.clone(),
                        name: table.clone(),
                    };
                    (is_qualified(&table), entry_schema(&catalog, "TABLE", &table))
                }
                _ => return WriteTarget::Stored,
            },
            // there are no temporary schemas
            Statement::Drop(info) if info.entry_type == "SCHEMA" => return WriteTarget::Stored,
            Statement::Drop(info) => (is_qualified(&info.name), dropped_entry_schema(&catalog, info)),
            Statement::Alter(info) => {
                let entry_type = match &info.kind {
                    AlterKind::SetSchemaOptions(_)
                    | AlterKind::ResetSchemaOptions(_)
                    | AlterKind::RenameDatabase(_)
                    | AlterKind::SetComment {
                        entry_type: "SCHEMA" | "DATABASE",
                        ..
                    } => return WriteTarget::Stored,
                    AlterKind::SetComment { entry_type, .. } => *entry_type,
                    AlterKind::ChangeOwnership { .. } => "SEQUENCE",
                    _ => "TABLE",
                };
                (is_qualified(&info.name), entry_schema(&catalog, entry_type, &info.name))
            }
            _ => {
                let table = match statement {
                    Statement::Insert(insert) => Some(&insert.table),
                    Statement::Update(update) => table_of(&update.table),
                    Statement::Delete(delete) => table_of(&delete.table),
                    Statement::Merge(merge) => table_of(&merge.target),
                    Statement::Copy(copy) => Some(&copy.table),
                    _ => None,
                };
                let Some(table) = table else {
                    return WriteTarget::Stored;
                };
                (is_qualified(table), entry_schema(&catalog, "TABLE", table))
            }
        };
        match found {
            Some(schema) if schema.key() == TEMP_SCHEMA => WriteTarget::Temporary,
            Some(_) => WriteTarget::Stored,
            // it may be in another database of the search path
            None if !qualified
                && self
                    .search_path
                    .iter()
                    .any(|entry| !entry.database.eq_ignore_ascii_case(&self.db.name)) =>
            {
                WriteTarget::Stored
            }
            None => WriteTarget::Missing,
        }
    }

    /// [`Self::write_target`] of a trigger on `table`: it is where its table is.
    fn trigger_target_of(catalog: &Catalog, table: Option<&QualifiedName>) -> WriteTarget {
        match table.and_then(|table| entry_schema(catalog, "TABLE", table)) {
            Some(schema) if schema.key() == TEMP_SCHEMA => WriteTarget::Temporary,
            _ => WriteTarget::Stored,
        }
    }

    /// The databases whose sequences the statement being run can't advance, each with the error of it: a query, or a
    /// statement that writes a temporary entry, runs where a database can't be written, but not if it writes that one too.
    fn sequence_refusals(&self) -> Vec<(String, Error)> {
        let Some(statement_type) = self.sequence_statement else {
            return Vec::new();
        };
        let attached = self.home.attached.read();
        [&self.home, &self.db]
            .into_iter()
            .chain(attached.values())
            .filter_map(|database| Some((database.name.clone(), database.write_refusal(statement_type)?)))
            .collect()
    }

    /// `MetaTransaction::GetTransaction`: a transaction starts on a database when it first uses it.
    fn start_on_database(&mut self) {
        self.keep_other_databases();
        if self.fork().is_some() {
            return;
        }
        let db = self.db.clone();
        if let Some(transaction) = &mut self.transaction {
            let mut fork = {
                let _reading = db.statements.read();
                // with the lock, so that a DETACH of the database sees it
                db.transactions.lock().open.insert(self.id);
                db.catalog.fork()
            };
            // the temporary objects the transaction made so far are those of its first database's fork
            if let Some((_, first)) = transaction.forks.first() {
                fork.share_temp(first);
            }
            transaction.forks.push((db, fork));
        }
    }

    /// `MetaTransaction::GetTransaction` of the databases that a statement of the transaction only read: they stay as
    /// they were then to its end.
    fn keep_other_databases(&mut self) {
        let Some(transaction) = &mut self.transaction else {
            return;
        };
        for (database, mut fork) in self.others.take() {
            if let Some((_, first)) = transaction.forks.first() {
                fork.share_temp(first);
            }
            transaction.only_read.push(database.clone());
            transaction.forks.push((database, fork));
        }
    }

    /// Runs a statement of `db`, whose lock to write it has.
    fn execute_writing(
        &mut self,
        db: &Arc<DatabaseInstance>,
        statement: &Statement,
    ) -> Result<MaterializedQueryResult> {
        self.check_valid(db)?;
        db.statements.write_while(|| self.execute_statement(statement))
    }

    /// Runs a statement of a callback, which another statement runs. That one has the lock of its own database, and none
    /// in a transaction. So a query takes the lock here, unless one above it writes to `db`. As this can't wait for good, it
    /// fails if somebody else writes to that for long.
    fn run_nested(&mut self, db: &Arc<DatabaseInstance>, statement: &Statement) -> Result<MaterializedQueryResult> {
        if !matches!(statement, Statement::Select(_)) || db.statements.is_written_above() {
            return self.execute_statement(statement);
        }
        let Some(_reading) = other_databases::OtherDatabases::read_shortly(db)? else {
            return Err(other_databases::OtherDatabases::is_busy(db));
        };
        self.check_valid(db)?;
        self.execute_statement(statement)
    }

    /// Runs a statement that needs the lock of `db` to read only. `None` of any other, and of a query that turns out to
    /// call `dbgen` or `dsdgen`, maybe in a view, once it is bound: nothing of it ran, and it needs the lock to write.
    fn run_reading(
        &mut self,
        db: &Arc<DatabaseInstance>,
        statement: &Statement,
    ) -> Option<Result<MaterializedQueryResult>> {
        // a setting or a session variable is no part of a database, and its value only reads one
        // (`PhysicalSet` and `PhysicalSetVariable` modify no database), so it doesn't wait on another
        // connection's open result, whose reader may be waiting for this one
        if !matches!(statement, Statement::Select(_)) && !sets_variable(statement) {
            return None;
        }
        let generates = Arc::new(AtomicBool::new(false));
        let outer = self.reading_only.replace(generates.clone());
        let result = if let Some(ResultRequest::Stream(sender)) = &mut self.result_target {
            // its reader may take its time, or wait for a statement of another connection
            let reading = statement_lock::StreamedRead::start(db, self.id, sender);
            self.snapshot = Some(reading.snapshot());
            let result = self.check_valid(db).and_then(|()| self.execute_statement(statement));
            self.snapshot = None;
            drop(reading);
            // the last to use a database that was detached meanwhile
            result.and_then(|result| self.close_detached_home().map(|()| result))
        } else {
            let _reading = db.statements.read();
            self.check_valid(db).and_then(|()| self.execute_statement(statement))
        };
        self.reading_only = outer;
        if generates.load(AtomicOrdering::SeqCst) {
            // it gives no rows worth a stream, whose reader could keep the lock to write
            self.result_target = None;
            return None;
        }
        Some(result)
    }

    /// The statement that gave `result` has ended, and with it what it had of other databases.
    fn let_go_of_others(&mut self, result: Result<MaterializedQueryResult>) -> Result<MaterializedQueryResult> {
        self.keep_other_databases();
        if !self.others.let_go(self.id, &self.home) || !self.home.is_detached() || self.nested {
            return result;
        }
        // the last to use the connections' own database, which was detached meanwhile
        let closed = self.close_detached_home();
        result.and_then(|result| closed.map(|()| result))
    }

    /// [`Self::run_reading`], from the start again each time it finds another database that somebody writes to just then.
    fn run_reading_again(
        &mut self,
        db: &Arc<DatabaseInstance>,
        statement: &Statement,
    ) -> Option<Result<MaterializedQueryResult>> {
        loop {
            let result = self.run_reading(db, statement);
            if !matches!(result, Some(Err(_))) || !self.others.is_refused() {
                return result;
            }
            if let Err(error) = self.others.wait_for_refused(self.id) {
                return Some(Err(error));
            }
        }
    }

    /// Runs one statement within the current transaction, or as a transaction of its own
    /// (`ClientContext::PendingStatementOrPreparedStatementInternal` + `CleanupInternal`).
    fn run_statement(&mut self, statement: &Statement) -> Result<MaterializedQueryResult> {
        // `max_execution_time`: the deadline of the statement, which the statements it runs share
        // and the connection's interrupt flag, which a statement it runs for a statement shares, as an internal
        // connection is interrupted with its base client (`ClientContext::IsInterrupted`)
        use pintaildb_core::execution::interrupt;
        if interrupt::state().is_active() {
            // of this connection, or of another whose query runs this one
            let first = self.others.start(true);
            let result = self.run_statement_inner(statement);
            return if first { self.let_go_of_others(result) } else { result };
        }
        self.others.start(false);
        self.interrupt.waits_no_more();
        // `QueryEnd` of the two states; a profile written after the statement still reads its counters
        for counters in [&self.http_states.httpfs, &self.http_states.azure] {
            if let Some(counters) = counters.get() {
                counters.reset();
            }
        }
        // `RunFunctionInTransactionInternal`: a statement that starts a transaction of its own starts uninterrupted,
        // but for an interrupt of the run it is part of
        if self.transaction.is_none() && !self.interrupt_of_run {
            self.interrupt.clear();
        }
        let limit = self.setting_text("max_execution_time").parse::<u64>().unwrap_or(0);
        let deadline = (limit > 0).then(|| std::time::Instant::now() + std::time::Duration::from_millis(limit));
        let state = interrupt::InterruptState {
            deadline,
            handle: Some(self.interrupt.clone()),
            ..Default::default()
        };
        let zone = self.icu_zone();
        // a panic outside of the statement's execution (binding a statement it runs first, say) fails it too
        let mut result = interrupt::with_state(state, || {
            pintaildb_core::function::icu::with_zone(zone, || catch_panic(|| self.run_statement_inner(statement)))
        });
        result = self.let_go_of_others(result);
        // the last statement to use a database that was detached meanwhile closes it
        self.used_home.store(false, AtomicOrdering::Relaxed);
        let used = std::mem::take(&mut *self.used.lock());
        drop(used);
        // `ClientContext::Query`: the statements after a failed one are not bothered by an interruption
        if result.is_err() {
            self.interrupt.clear();
        }
        // what stays in memory after the statement counts against `memory_limit`: its result, while it is kept,
        // and the rows of the tables in memory
        if let Ok(result) = &mut result {
            result.count_memory(&self.db.buffer_pool);
        }
        self.db.count_table_memory();
        result
    }

    /// Runs `statements` as one statement: they go together or not at all. The last one has the result; `told` gives the
    /// error that is shown for one of them.
    fn run_as_one(
        &mut self,
        statements: &[Statement],
        told: fn(&Statement, Error) -> Error,
    ) -> Result<MaterializedQueryResult> {
        let implicit = self.transaction.is_none();
        if implicit {
            self.run_transaction_statement(TransactionType::Begin, TransactionModifier::Default)?;
        }
        let mut result = Ok(Self::success());
        for statement in statements {
            result = self.run_statement(statement).map_err(|error| told(statement, error));
            if result.is_err() {
                break;
            }
        }
        if implicit {
            let end = if result.is_ok() {
                TransactionType::Commit
            } else {
                TransactionType::Rollback
            };
            self.run_transaction_statement(end, TransactionModifier::Default)?;
        }
        result
    }

    fn run_statement_inner(&mut self, statement: &Statement) -> Result<MaterializedQueryResult> {
        pintaildb_core::execution::file_system::set_file_system(Some(self.start_files()));
        // secrets live in the secret manager of the database, not in a catalog
        match statement {
            // a pragma function an extension registered is the statements it gives
            // (`PragmaHandler::HandlePragmaStatements`), which run as statements of their own, each taking the locks
            // of its database
            Statement::Pragma(PragmaInfo {
                name,
                parameters,
                named_parameters,
            }) if let Some(pragma) = self.home.user_functions.pragma(name) => {
                return self.run_user_pragma(&pragma, parameters, named_parameters, false);
            }
            // `PragmaImportDatabase` too: its statements are one, so they go together or not at all
            Statement::Pragma(PragmaInfo { name, parameters, .. })
                if name.eq_ignore_ascii_case("import_database")
                    && let [path] = parameters.as_slice() =>
            {
                if self.transaction.as_ref().is_some_and(|t| t.invalidated) {
                    return Err(Error::new(ErrorKind::Transaction, INVALIDATED_TRANSACTION));
                }
                let path = match &path.kind {
                    pintaildb_parser::ast::ExprKind::Constant(literal) => literal.text.clone(),
                    _ => path.to_string(),
                };
                let statements = self.import_statements(&path).inspect_err(|error| {
                    if let Some(transaction) = &mut self.transaction {
                        transaction.apply_invalidation_policy(error.kind);
                    }
                })?;
                return match statements.as_slice() {
                    [statement] => self
                        .run_statement(statement)
                        .map_err(|error| export::of_copied_index(statement, error)),
                    statements => self.run_as_one(statements, export::of_copied_index),
                };
            }
            Statement::Create(info) if matches!(info.kind, CreateKind::Secret { .. }) => {
                if self.transaction.as_ref().is_some_and(|t| t.invalidated) {
                    return Err(Error::new(ErrorKind::Transaction, INVALIDATED_TRANSACTION));
                }
                return self.create_secret(info);
            }
            // `requires_valid_transaction = false`: a secret can always be dropped
            Statement::Drop(info) if info.entry_type == "SECRET" => {
                self.drop_secret(info)?;
                return Ok(Self::success());
            }
            _ => {}
        }
        // `Binder::BindCreateSchema`: the system catalog (and its pg_catalog and information_schema)
        // takes no entries
        let created = match statement {
            Statement::Create(info) if !info.temporary && !matches!(info.kind, CreateKind::Schema { .. }) => {
                Some(&info.name)
            }
            Statement::CreateTable(info) if !info.temporary => Some(&info.name),
            _ => None,
        };
        if let Some(name) = created {
            let parts: Vec<&String> = name.qualification.iter().filter(|q| !q.is_empty()).collect();
            let system = match parts.as_slice() {
                [catalog, ..] if catalog.eq_ignore_ascii_case("system") => true,
                [schema] => {
                    (schema.eq_ignore_ascii_case("pg_catalog") || schema.eq_ignore_ascii_case("information_schema"))
                        && self.catalog().get_schema(schema).is_none()
                }
                _ => false,
            };
            if system {
                return Err(Error::new(ErrorKind::Binder, "Cannot create entry in system catalog"));
            }
        }
        let routed = match self.route_generator(statement)? {
            Some(routed) => Some(routed),
            None => self.route_to_database(statement)?,
        };
        if let Some((database, routed)) = routed {
            let previous = std::mem::replace(&mut self.db, database);
            let was_routed = self.routed_from.replace(previous.name.clone());
            let result = self.run_statement(&routed);
            self.routed_from = was_routed;
            self.db = previous;
            return result;
        }
        // a trigger is made and dropped in the database of its table
        if let Some((database, statement)) = self.route_trigger(statement) {
            let previous = std::mem::replace(&mut self.db, database);
            let result = self.run_statement(&statement);
            self.db = previous;
            return result;
        }
        let _search_path = pintaildb_core::catalog::SearchPathGuard::set(self.search_path_for(&self.db.name.clone()));
        // the default database can be gone, as when its ATTACH was rolled back
        if (!Arc::ptr_eq(&self.db, &self.home) || self.home.is_detached())
            && !self
                .home
                .attached
                .read()
                .values()
                .any(|database| Arc::ptr_eq(database, &self.db))
            && !matches!(
                statement,
                Statement::SetVariable { .. } | Statement::ResetVariable { .. } | Statement::Transaction { .. }
            )
        {
            // a query binds the default catalog (`Catalog::GetCatalog`); other statements look up
            // a schema of it
            if matches!(statement, Statement::Select(_)) {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!(
                        "Catalog {} does not exist!",
                        pintaildb_parser::ast::sql_quoted_identifier(&self.db.name)
                    ),
                ));
            }
            return Err(Error::new(
                ErrorKind::Catalog,
                format!("Catalog with name {} does not exist!", self.db.name),
            ));
        }
        if is_write(statement) {
            self.bind_index_keys();
        }
        match statement {
            // the statements a PIVOT was rewritten into: the last one has the result
            Statement::Multi(statements) => return self.run_as_one(statements, |_, error| error),
            // `PragmaCopyDatabase`
            Statement::Pragma(pintaildb_parser::ast::PragmaInfo { name, parameters, .. })
                if name.eq_ignore_ascii_case("copy_database") && parameters.len() == 2 =>
            {
                let name = |e: &Expr| {
                    let text = pragma_argument(e);
                    text[1..text.len() - 1].replace("''", "'")
                };
                let copy = |schema_only| Statement::CopyDatabase {
                    from: name(&parameters[0]),
                    to: name(&parameters[1]),
                    schema_only,
                };
                return self.run_statement(&Statement::Multi(vec![copy(true), copy(false)]));
            }
            // it reads one database and writes another: a transaction has what both need, all or nothing of the copy
            // is made, and the log of the target gets it
            Statement::CopyDatabase { .. } if self.transaction.is_none() => {
                self.run_transaction_statement(TransactionType::Begin, TransactionModifier::Default)?;
                let result = self.run_statement(statement);
                let end = if result.is_ok() {
                    TransactionType::Commit
                } else {
                    TransactionType::Rollback
                };
                self.run_transaction_statement(end, TransactionModifier::Default)?;
                return result;
            }
            Statement::CopyDatabase { to, .. }
                if let Some(target) = self.find_database(to).filter(|target| !Arc::ptr_eq(target, &self.db)) =>
            {
                let previous = std::mem::replace(&mut self.db, target);
                let result = self.run_statement(statement);
                self.db = previous;
                return result;
            }
            Statement::Transaction {
                transaction_type,
                modifier,
            } => return self.run_transaction_statement(*transaction_type, *modifier),
            // `PhysicalDisconnect`, which needs no valid transaction: no database PintailDB attaches supports
            // CONNECT, so there is never a connection to end
            Statement::Disconnect => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "DISCONNECT: no active CONNECT (already on LOCAL)",
                ));
            }
            Statement::Connect(info) if info.external_resource.is_none() => {
                if self.transaction.as_ref().is_some_and(|t| t.invalidated) {
                    return Err(Error::new(ErrorKind::Transaction, INVALIDATED_TRANSACTION));
                }
                return self.connect(info).map(|()| Self::success());
            }
            // EXECUTE comes back here with the statement it runs
            Statement::Execute { .. } => {
                let previous = self.sequence_statement.replace("EXECUTE");
                let result = self.execute_statement(statement);
                self.sequence_statement = previous;
                return result;
            }
            Statement::Prepare { .. } | Statement::Deallocate(_) => {
                return self.execute_statement(statement);
            }
            Statement::Select(_)
            | Statement::Copy(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
            | Statement::CreateTable(_) => {
                if let Some((ctes, rest)) = dml_cte::split(statement) {
                    return self.run_with_dml_ctes(&ctes, &rest);
                }
            }
            _ => {}
        }
        if self.transaction.as_ref().is_some_and(|t| t.invalidated) {
            // `CheckIfPreparedStatementIsExecutable` comes after binding
            if matches!(
                statement,
                Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
            ) {
                self.prepare_statement(statement.clone())?;
            }
            return Err(Error::new(ErrorKind::Transaction, INVALIDATED_TRANSACTION));
        }
        self.check_valid(&self.db)?;
        // the triggers of the table it writes run around it
        if let Some(result) = self.run_with_triggers(statement)? {
            return Ok(result);
        }
        // EXPLAIN ANALYZE runs the statement it is about, which writes as it does without
        let running = match statement {
            Statement::Explain {
                statement,
                explain_type: ExplainType::Analyze,
                ..
            } => statement,
            _ => statement,
        };
        let write = is_write(running);
        // (the transaction's fork of the database has its temporary entries)
        self.start_on_database();
        let target = write.then(|| self.write_target(running));
        let writes_database = target == Some(WriteTarget::Stored);
        if writes_database {
            self.db.check_writable(statement)?;
        } else if write {
            self.db.mark_changed();
        }
        if write {
            self.check_table_conflict(running)?;
        }
        // `MetaTransaction::ModifyDatabase`: a transaction writes to one database (and the temporary one)
        if writes_database && let Some(transaction) = &mut self.transaction {
            match &transaction.modified {
                None => transaction.modified = Some(self.db.clone()),
                Some(modified) if !Arc::ptr_eq(modified, &self.db) => {
                    return Err(Error::new(
                        ErrorKind::Transaction,
                        format!(
                            "Attempting to write to database {} in a transaction that has already modified database {} \
                             - a single transaction can only write to a single attached database.",
                            self.db.name, modified.name
                        ),
                    ));
                }
                Some(_) => {}
            }
        }
        // what a failed statement outside of a transaction undoes: INSERT is the one that can
        // fail halfway through
        let mut appending = None;
        let stops_checkpoints = match running {
            Statement::Delete(_) => false,
            Statement::Insert(insert) => insert.on_conflict.as_ref().is_some_and(|c| c.set_info.is_some()),
            _ => true,
        };
        if write {
            match &mut self.transaction {
                Some(transaction) if transaction.read_only && writes_database => {
                    return Err(Error::new(
                        ErrorKind::Transaction,
                        format!(
                            "Cannot write to database {} - transaction is launched in read-only mode",
                            sql_quoted_identifier(DEFAULT_CATALOG)
                        ),
                    ));
                }
                Some(transaction) => {
                    let forks = transaction.forks.iter_mut().map(|(_, fork)| fork);
                    if let Some(fork) = forks.into_iter().find(|fork| fork.is_of(&self.db.catalog)) {
                        fork.mark_dirty(stops_checkpoints);
                    }
                }
                None => {}
            }
            if let Statement::Insert(insert) = running
                && let Ok(table) = self
                    .catalog()
                    .get_table(schema_of(&insert.table).ok().flatten().as_deref(), &insert.table.name)
            {
                appending = Some(table);
            }
        }
        // a statement that another one runs has its lock already; the others take theirs below
        let (mut deferred, mut undo) = if write && self.transaction.is_none() && self.nested {
            self.undo_for_commit()
        } else {
            (false, None)
        };
        // what isn't a change to rows can conflict with what transactions did to the catalog
        let changes_entries = write
            && !matches!(
                running,
                Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)
            );
        // what a sequence of another database it uses is refused for (`NextValModifiedDatabases`)
        let previous_writes = std::mem::replace(
            &mut self.statement_writes,
            writes_database.then(|| self.db.name.clone()),
        );
        // (what EXECUTE runs is refused as an EXECUTE)
        let sequence_statement = advances_sequences(statement).then(|| match self.sequence_statement {
            Some("EXECUTE") => "EXECUTE",
            _ => statement_type_name(statement),
        });
        let previous_sequence_statement = std::mem::replace(&mut self.sequence_statement, sequence_statement);
        let previous_sequence_writes = self.sequence_writes.lock().expect("not poisoned").take();
        let db = self.db.clone();
        // the lock of a statement that writes, until its changes are in the log
        let mut writing = None;
        let result = if self.transaction.is_some() {
            // on a fork of its own, which nobody else writes to
            let before = changes_entries.then(|| self.catalog().snapshot());
            let rows = appending.as_ref().map(|table| table.row_count());
            let result = self.execute_statement(statement);
            if result.is_err()
                && let (Some(table), Some(rows)) = (&appending, rows)
            {
                Self::undo_append(&db, table, rows);
            }
            match (result, before) {
                (Ok(result), Some(before)) => match self.fork().expect("started above").claim_changes() {
                    Ok(()) => Ok(result),
                    Err(error) => {
                        self.catalog().restore(before);
                        Err(error)
                    }
                },
                (result, _) => result,
            }
        } else if self.nested {
            self.run_nested(&db, statement)
        } else if let Some(result) = self.run_reading_again(&db, statement) {
            result
        } else if matches!(statement, Statement::Call(function) if checkpoint_call(function).is_some()) {
            // which takes the lock of the database that it is about
            self.execute_statement(statement)
        } else {
            // UPDATE and DELETE rewrite tables, which would pull the rows from under a scan
            writing = Some(db.statements.write());
            // From here until its changes are in the log or undone, nobody else writes: what a snapshot goes back to is
            // what was there before this statement, without anything that others committed. That goes for `undo` too,
            // which has to know of what others committed while this waited.
            if write {
                (deferred, undo) = self.undo_for_commit();
            }
            let mut before = (changes_entries && db.catalog.has_forks()).then(|| db.catalog.snapshot());
            // what others added stays: this is only known for sure while nobody else can write
            let mut rows = appending.as_ref().map(|table| (table.row_count(), table.row_changes()));
            // it may have been closed while this waited for the lock
            let mut result = self.execute_writing(&db, statement);
            // Somebody writes to another database that it reads, and may wait for this one: it lets go of its own, and
            // starts again. (Nothing of it ran.)
            while result.is_err() && self.others.is_refused() {
                drop(writing.take());
                if let Err(error) = self.others.wait_for_refused(self.id) {
                    // nothing is to be undone, and others may have written since
                    (deferred, undo, before, rows) = (false, None, None, None);
                    result = Err(error);
                    break;
                }
                writing = Some(db.statements.write());
                if write {
                    (deferred, undo) = self.undo_for_commit();
                }
                before = (changes_entries && db.catalog.has_forks()).then(|| db.catalog.snapshot());
                rows = appending.as_ref().map(|table| (table.row_count(), table.row_changes()));
                result = self.execute_writing(&db, statement);
            }
            if result.is_err()
                && let (Some(table), Some((rows, changes))) = (&appending, rows)
            {
                Self::undo_append(&db, table, rows);
                // (ON CONFLICT may have changed the rows before them)
                if !matches!(running, Statement::Insert(insert) if insert.on_conflict.is_some()) {
                    table.changes_undone(changes);
                }
            }
            match (result, before) {
                (Ok(result), Some(before)) => match db.catalog.claim_changes(&before) {
                    Ok(()) => Ok(result),
                    Err(error) => {
                        db.catalog.restore(before);
                        Err(error)
                    }
                },
                (result, _) => result,
            }
        };
        // the tables that `dbgen` and `dsdgen` made or added to, and the rows, go with the statement that failed
        let generated = std::mem::take(&mut *self.generated.lock());
        if result.is_err() {
            generated
                .into_iter()
                .rev()
                .for_each(pintaildb_core::catalog::TablesBefore::restore);
        }
        self.statement_writes = previous_writes;
        self.sequence_statement = previous_sequence_statement;
        // `MetaTransaction::ModifyDatabase` of the database whose sequence the statement advanced
        let sequence_writes = std::mem::replace(
            &mut *self.sequence_writes.lock().expect("not poisoned"),
            previous_sequence_writes,
        );
        let sequence_database = sequence_writes.as_deref().and_then(|name| self.find_database(name));
        if result.is_ok()
            && let Some(database) = &sequence_database
            && let Some(transaction) = &mut self.transaction
            && transaction.modified.is_none()
        {
            transaction.modified = Some(database.clone());
        }
        if let (Some(database), Some(transaction)) = (&sequence_database, &mut self.transaction) {
            transaction.only_read.retain(|other| !Arc::ptr_eq(other, database));
        }
        // COMMIT writes the logs of the databases that the transaction has started on
        if let Some(database) = &sequence_database
            && self.transaction.is_some()
        {
            let previous = std::mem::replace(&mut self.db, database.clone());
            self.start_on_database();
            self.db = previous;
        }
        if let Err(error) = &result {
            // a streaming SELECT whose reader closed its result wrote nothing: the transaction goes on
            // (`CleanupInternal(..., invalidate_transaction = false)` of a closed stream)
            if let Some(transaction) = &mut self.transaction
                && !pintaildb_core::execution::result_stream::is_reader_stopped(error)
            {
                transaction.apply_invalidation_policy(error.kind);
            }
        } else if self.transaction.is_none() {
            if let Some(snapshot) = undo {
                let failure = if deferred {
                    self.catalog()
                        .deferred_tables()
                        .iter()
                        .try_for_each(|table| {
                            pintaildb_core::execution::constraints::check_deferred_keys(table, &*table.rows()?, |_| {
                                true
                            })
                        })
                        .err()
                        .map(pintaildb_core::catalog::failed_commit)
                } else {
                    None
                };
                if let Some(error) = failure.or_else(|| self.forced_commit_failure()) {
                    self.catalog().restore(snapshot);
                    return Err(error);
                }
            }
            // also for a SELECT, as `nextval` is one; not with the lock of a database that `USE` has left
            let held = writing.take().filter(|_| Arc::ptr_eq(&db, &self.db));
            self.log_commit_of(&self.db.clone(), held)?;
            // the sequences of another database the statement advanced commit there
            if let Some(database) = sequence_database.filter(|database| !Arc::ptr_eq(database, &self.db)) {
                self.log_commit_of(&database, None)?;
            }
        }
        result
    }

    /// The database of this name, among those this connection can reach.
    /// `PhysicalConnect`: no database PintailDB attaches supports CONNECT (`RemoteCapability::CONNECT`), so each
    /// form ends in the error C++ gives for it.
    fn connect(&mut self, info: &pintaildb_parser::ast::ConnectInfo) -> Result<()> {
        if info.target_is_local {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "CONNECT LOCAL is not yet implemented",
            ));
        }
        if info.name.is_empty() {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "CONNECT with no target is not yet implemented",
            ));
        }
        if info.name_is_string_literal {
            // the connection string is attached under a hidden name, and detached again
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let name = format!(
                "__connect_{}_{}",
                pintaildb_common::platform::process_id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let attach = pintaildb_parser::ast::AttachInfo {
                on_conflict: pintaildb_parser::ast::OnCreateConflict::Error,
                path: Box::new(pintaildb_parser::ast::Expr::constant(
                    pintaildb_parser::ast::Literal::string(info.name.clone()),
                )),
                name: name.clone(),
                parsed_options: info.parsed_options.clone(),
                options: info.options.clone(),
                external_resource: None,
            };
            self.attach(&attach)?;
            self.detach(&name, true)?;
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "CONNECT '{}': the attached database does not support CONNECT",
                    info.name
                ),
            ));
        }
        let Some(target) = self.find_database(&info.name) else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Database \"{}\" is not attached", info.name),
            ));
        };
        // `ClientContext::ConnectToCatalog`
        Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Database {} does not support CONNECT", target.name),
        ))
    }

    fn find_database(&self, name: &str) -> Option<Arc<DatabaseInstance>> {
        if name.eq_ignore_ascii_case(&self.home.name) && !self.home.is_detached() {
            return Some(self.home.clone());
        }
        if name.eq_ignore_ascii_case(&self.db.name) {
            return Some(self.db.clone());
        }
        self.home.attached.read().get(&name.to_lowercase()).cloned()
    }

    /// A statement that names another database runs there, without that name. The first part of
    /// `a.b` is a schema if this database has one, as in C++.
    fn route_to_database(&self, statement: &Statement) -> Result<Option<(Arc<DatabaseInstance>, Statement)>> {
        if self.routed_from.is_some() {
            return Ok(None);
        }
        let mut names = Vec::new();
        let mut routed = statement.clone();
        for_each_table_name(&mut routed, &mut |name| names.push(name.clone()));
        // `BindSchemaOrCatalog`: a function qualified by an attached database only, as in `db.f()`
        if let Statement::Select(select) = &mut routed {
            pintaildb_parser::transformer::visit_query_node_exprs_mut(&mut select.node, &mut |e: &mut Expr| {
                pintaildb_parser::transformer::visit_expr_mut(e, &mut |e| {
                    if let ExprKind::Function(function) = &e.kind
                        && function.name.qualification.len() == 1
                    {
                        names.push(function.name.clone());
                    }
                    // a type of the database, as in `NULL::db.mood`
                    if let Some(ty) = cast_type_name(e)
                        && !ty.qualification.is_empty()
                    {
                        names.push(ty.clone());
                    }
                })
            });
        }
        // `ResolveCatalog`: the parent of a new schema is a database before it is a schema
        let creates_schema = matches!(
            statement,
            Statement::Create(info) if matches!(info.kind, CreateKind::Schema { .. })
        );
        let database_of = |name: &QualifiedName| {
            let first = name.qualification.first()?;
            let is_schema = name.qualification.len() == 1
                && !(creates_schema && self.find_database(first).is_some())
                && (self.catalog().get_schema(first).is_some() || first.eq_ignore_ascii_case(TEMP_SCHEMA));
            if is_schema {
                return None;
            }
            self.find_database(first)
        };
        let is_schema = creates_schema || matches!(statement, Statement::Drop(info) if info.entry_type == "SCHEMA");
        // (the body of a trigger that is there already means the schema)
        if !is_schema && !self.in_trigger_body {
            names.iter().try_for_each(|name| self.check_ambiguous(name))?;
        }
        let named: Vec<Arc<DatabaseInstance>> = names.iter().filter_map(database_of).collect();
        let Some(first) = named.first().cloned() else {
            return Ok(None);
        };
        // a statement that writes runs in the database it writes, and binds the tables of the others it reads
        // by their names (`Binder::other_database_of`)
        let database = match written_name(statement) {
            Some(written) => match database_of(written) {
                Some(database) => database,
                None => return Ok(None),
            },
            None => first,
        };
        self.name_target_by_schema(&mut routed, &database);
        Ok(Some((database, routed)))
    }

    /// `Binder::BindSchemaOrCatalog`: the only part `name` is qualified by must not be both a database and a schema of
    /// the database that is searched for it.
    fn check_ambiguous(&self, name: &QualifiedName) -> Result<()> {
        use pintaildb_core::catalog::DEFAULT_SCHEMA;
        let [first] = name.qualification.as_slice() else {
            return Ok(());
        };
        if first.eq_ignore_ascii_case(DEFAULT_SCHEMA)
            || first.eq_ignore_ascii_case(TEMP_SCHEMA)
            || self.find_database(first).is_none()
        {
            return Ok(());
        }
        let on_path = self
            .search_path
            .iter()
            .filter(|entry| entry.schema.eq_ignore_ascii_case(first));
        let mut searched: Vec<&str> = on_path.map(|entry| entry.database.as_str()).collect();
        if searched.is_empty() {
            searched.push(&self.db.name);
        }
        for database in searched {
            let has_schema =
                |database: Arc<DatabaseInstance>| self.catalog_in_transaction(&database).get_schema(first).is_some();
            if self.find_database(database).is_some_and(has_schema) {
                return Err(pintaildb_core::planner::binder::ambiguous_reference(database, first));
            }
        }
        Ok(())
    }

    /// The first schema of `database` on the search path that has an entry `name` of any kind.
    fn schema_with_entry(&self, database: &Arc<DatabaseInstance>, name: &str) -> Option<String> {
        let catalog = self.catalog_in_transaction(database);
        let schemas = self.search_path_for(&database.name).schemas;
        schemas.into_iter().find(|schema| {
            catalog.get_schema(schema).is_some_and(|schema| {
                schema.get_entry(name).is_some()
                    || schema.get_sequence(name).is_some()
                    || schema.get_type(name).is_some()
                    || schema.get_index(name).is_some()
                    || schema.get_macro(name, false).is_some()
                    || schema.get_macro(name, true).is_some()
            })
        })
    }

    /// The entry that `statement` writes, creates or drops loses the name of `database`, where the statement runs from
    /// now on. It keeps a schema, as a temporary entry of that name would come first without one. The names a statement
    /// reads stay as they were written: the binder looks them up from the connection's default database.
    fn name_target_by_schema(&self, statement: &mut Statement, database: &Arc<DatabaseInstance>) {
        let name = match statement {
            Statement::Explain { statement, .. } => return self.name_target_by_schema(statement, database),
            Statement::Copy(info) if !info.is_from => return,
            Statement::Select(_) => return,
            _ => {
                let mut first = None;
                for_each_table_name(statement, &mut |name| {
                    first.get_or_insert_with(|| name.clone());
                });
                match first {
                    Some(name) => name,
                    None => return,
                }
            }
        };
        if !(name.qualification.first()).is_some_and(|first| first.eq_ignore_ascii_case(&database.name)) {
            return;
        }
        use pintaildb_parser::ast::AlterKind;
        // the entry that is there already, to find the schema by; what is created goes to the default schema
        let existing = match statement {
            Statement::Create(info) => match &info.kind {
                CreateKind::Index { table, .. } => Some(table.clone()),
                _ => None,
            },
            Statement::CreateTable(_) => None,
            Statement::Drop(info) if info.entry_type == "SCHEMA" => None,
            Statement::Alter(info)
                if matches!(
                    info.kind,
                    AlterKind::SetSchemaOptions(_) | AlterKind::ResetSchemaOptions(_)
                ) || matches!(&info.kind, AlterKind::SetComment { entry_type, .. } if matches!(*entry_type, "SCHEMA" | "DATABASE")) =>
            {
                None
            }
            _ => Some(name.name.clone()),
        };
        let mut qualification = name.qualification[1..].to_vec();
        if qualification.is_empty()
            && let Some(existing) = existing
        {
            let schema = self.schema_with_entry(database, &existing);
            qualification.push(schema.unwrap_or_else(|| pintaildb_core::catalog::DEFAULT_SCHEMA.to_string()));
        }
        let mut is_first = true;
        for_each_table_name(statement, &mut |name| {
            if std::mem::take(&mut is_first) {
                name.qualification.clone_from(&qualification);
            }
        });
    }

    /// `CatalogSearchPath::Set`: the entries of `target` (one for `SET schema`), each a schema of the default
    /// database, a database (its default schema), or both; the first is where unqualified names go.
    fn set_search_path(&mut self, setting: &str, target: &str) -> Result<()> {
        let schema_only = setting.eq_ignore_ascii_case("schema");
        let set = format!("SET {}", setting.to_lowercase());
        let parsed = if schema_only {
            vec![SearchEntry::parse(target)?]
        } else {
            SearchEntry::parse_list(target)?
        };
        // the catalog of an entry that names only a schema: that of the default entry
        let (default_catalog, default_database) = match self.search_path.first() {
            Some(entry) => (entry.catalog.clone(), entry.database.clone()),
            None => (String::new(), self.db.name.clone()),
        };
        let mut entries = Vec::with_capacity(parsed.len());
        for (catalog, schema) in parsed {
            // the catalogs of the temporary and the system schemas, and the schemas of the system catalog
            let internal = ["temp", "system"]
                .iter()
                .find(|name| name.eq_ignore_ascii_case(&schema));
            if catalog.is_empty()
                && let Some(internal) = internal
            {
                entries.push(SearchEntry {
                    catalog: internal.to_string(),
                    database: internal.to_string(),
                    schema: pintaildb_core::catalog::DEFAULT_SCHEMA.to_string(),
                });
                continue;
            }
            let system_schema = ["pg_catalog", "information_schema"]
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&schema));
            if system_schema && (catalog.is_empty() || catalog.eq_ignore_ascii_case("system")) {
                entries.push(SearchEntry {
                    catalog: if catalog.is_empty() {
                        String::new()
                    } else {
                        "system".to_string()
                    },
                    database: "system".to_string(),
                    schema,
                });
                continue;
            }
            if catalog.is_empty() {
                let in_default = self
                    .find_database(&default_database)
                    .is_some_and(|database| self.catalog_of(&database).get_schema(&schema).is_some());
                if in_default {
                    entries.push(SearchEntry {
                        catalog: default_catalog.clone(),
                        database: default_database.clone(),
                        schema,
                    });
                    continue;
                }
                // a database: its default schema
                if let Some(database) = self.find_database(&schema) {
                    entries.push(SearchEntry {
                        catalog: database.name.clone(),
                        database: database.name.clone(),
                        schema: pintaildb_core::catalog::DEFAULT_SCHEMA.to_string(),
                    });
                    continue;
                }
            } else if let Some(database) = self.find_database(&catalog)
                && self.catalog_of(&database).get_schema(&schema).is_some()
            {
                entries.push(SearchEntry {
                    catalog: database.name.clone(),
                    database: database.name.clone(),
                    schema,
                });
                continue;
            }
            let shown = SearchEntry::entry_text(&catalog, &schema);
            if !catalog.is_empty()
                && self
                    .catalog()
                    .get_schema(&pintaildb_core::catalog::schema_key(&[
                        catalog.as_str(),
                        schema.as_str(),
                    ]))
                    .is_some()
            {
                return Err(Error::new(
                    ErrorKind::NotImplemented,
                    format!("{set}: \"{shown}\" is a nested schema - nested schemas cannot be used in the search path"),
                ));
            }
            return Err(Error::new(
                ErrorKind::Catalog,
                format!("{set}: No catalog + schema named \"{shown}\" found."),
            ));
        }
        if schema_only {
            let catalog = &entries[0].catalog;
            if catalog.eq_ignore_ascii_case(TEMP_SCHEMA) || catalog.eq_ignore_ascii_case("system") {
                return Err(Error::new(
                    ErrorKind::Catalog,
                    format!("{set} cannot be set to internal schema \"{catalog}\""),
                ));
            }
        }
        // the default entry's database is the default database (`DatabaseManager::GetDefaultDatabase`)
        if let Some(first) = entries.first()
            && let Some(database) = self.find_database(&first.database)
        {
            self.db = database;
        }
        self.search_path = entries;
        Ok(())
    }

    /// `SchemaSetting::GetSetting`: the schema of the default entry.
    fn default_schema_setting(&self) -> String {
        self.search_path.first().map_or_else(
            || pintaildb_core::catalog::DEFAULT_SCHEMA.to_string(),
            |entry| entry.schema.clone(),
        )
    }

    /// The search path of the database `database`, for the catalog's lookups.
    fn search_path_for(&self, database: &str) -> pintaildb_core::catalog::SearchPath {
        let mut schemas: Vec<String> = self
            .search_path
            .iter()
            .filter(|entry| entry.database.eq_ignore_ascii_case(database))
            .map(|entry| entry.schema.clone())
            .collect();
        let default = match self.search_path.first() {
            Some(entry) if entry.database.eq_ignore_ascii_case(database) => entry.schema.clone(),
            _ => pintaildb_core::catalog::DEFAULT_SCHEMA.to_string(),
        };
        schemas.push(pintaildb_core::catalog::DEFAULT_SCHEMA.to_string());
        pintaildb_core::catalog::SearchPath { default, schemas }
    }

    /// `PhysicalAttach`.
    /// The values of the options of an external resource statement (`BindExternalResourceParams`).
    fn external_resource_values(&mut self, options: &[(String, Expr)]) -> Result<Vec<(String, Value)>> {
        let catalog = self.catalog();
        let mut values = Vec::with_capacity(options.len());
        for (name, expression) in options {
            let mut binder = Binder::with_options(&catalog, self.bind_options());
            binder.session = Some(self.session_values());
            values.push((
                name.to_lowercase(),
                evaluate_scalar(&binder.bind_value_expression(expression)?)?,
            ));
        }
        Ok(values)
    }

    /// CREATE, REGISTER and DESTROY EXTERNAL RESOURCE (`Binder::Bind(ExternalResourceStatement)` +
    /// `PhysicalExternalResource`).
    fn external_resource_statement(
        &mut self,
        statement: &pintaildb_parser::ast::ExternalResourceStatement,
    ) -> Result<()> {
        use pintaildb_parser::ast::ExternalResourceOperation as Operation;
        if statement.name.is_empty() {
            return Err(Error::new(
                ErrorKind::Binder,
                "EXTERNAL RESOURCE requires a name (AS <name>)",
            ));
        }
        let home = self.home.clone();
        let log = Some(self.log_target.clone());
        match statement.operation {
            Operation::Create | Operation::Register => {
                let params = self.external_resource_values(&statement.options)?;
                let handle = match &statement.handle {
                    Some(handle) if statement.operation == Operation::Register => {
                        let value = self.external_resource_values(&[(String::new(), (**handle).clone())])?;
                        let value = value.into_iter().next().map(|(_, v)| v).unwrap_or_else(Value::sql_null);
                        if value.is_null() {
                            return Err(Error::new(
                                ErrorKind::Binder,
                                "REGISTER EXTERNAL RESOURCE: the handle must not be NULL",
                            ));
                        }
                        Some(value)
                    }
                    _ => None,
                };
                external_resources::register_resource(
                    &home,
                    log.as_ref(),
                    &statement.resource_type,
                    &statement.name,
                    &params,
                    handle.as_ref(),
                )
            }
            Operation::Destroy => {
                let borrowers = external_resources::destroy_resource(&home, log.as_ref(), &statement.name)?;
                // the attachments that borrowed it point at nothing now (best effort)
                for database in borrowers {
                    home.external_resources.take_attachment(&database);
                    let _ = self.detach(&database, true);
                }
                Ok(())
            }
            Operation::Show => Err(pintaildb_core::unported("SHOW EXTERNAL RESOURCES here")),
        }
    }

    /// `PhysicalAttach` of ATTACH TO [NEW TEMPORARY] EXTERNAL RESOURCE: provision a resource the attachment owns,
    /// or resolve the endpoint of a registered one it borrows, and attach that.
    fn attach_to_external_resource(&mut self, info: &pintaildb_parser::ast::AttachInfo) -> Result<()> {
        let resource = info.external_resource.as_ref().expect("checked by the caller");
        let home = self.home.clone();
        let log = Some(self.log_target.clone());
        let (launched, attachment) = if resource.reference_name.is_empty() {
            let params = self.external_resource_values(&resource.params)?;
            // the scoped resource is anonymous: its log entries go by the database it backs
            let launched =
                external_resources::provision(&home, log.as_ref(), &resource.provider, &params, &info.name, None)?;
            let owned = launched.deleter(&resource.provider, &info.name);
            (
                launched,
                external_resources::Attachment {
                    owned: Some(owned),
                    borrowed: None,
                },
            )
        } else {
            let Some(instance) = home.external_resources.lookup(&resource.reference_name) else {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "no external resource named \"{}\" is registered",
                        resource.reference_name
                    ),
                ));
            };
            let launched = external_resources::provision(
                &home,
                log.as_ref(),
                &instance.resource_type,
                &[],
                &instance.name,
                Some(&instance.handle),
            )?;
            (
                launched,
                external_resources::Attachment {
                    owned: None,
                    borrowed: Some(instance.name),
                },
            )
        };
        // from here on the resource exists with nothing owning it: any failure reaps one this provisioned
        let attached = (|| -> Result<()> {
            let given: Vec<String> = info
                .parsed_options
                .iter()
                .map(|(name, _)| name.clone())
                .chain(info.options.iter().map(|(name, _)| name.clone()))
                .collect();
            let mut attach = (*info).clone();
            attach.external_resource = None;
            *attach.path = Expr::constant(pintaildb_parser::ast::Literal::string(launched.uri.clone()));
            for (name, value) in launched.attach_options(&given)? {
                let text = value.try_to_string()?;
                attach
                    .parsed_options
                    .push((name, Expr::constant(pintaildb_parser::ast::Literal::string(text))));
            }
            self.attach(&attach).map(|_| ())
        })();
        if let Err(error) = attached {
            if let Some(owned) = &attachment.owned {
                owned.try_delete(&home, log.as_ref());
            }
            return Err(error);
        }
        home.external_resources.set_attachment(&info.name, attachment);
        Ok(())
    }

    /// Says which rows `SKIP_DAMAGED_ROWS` left out of the tables of `database`, attached as `name`.
    fn warn_of_skipped_rows(&self, name: &str, database: &DatabaseInstance) -> Result<()> {
        let skipped = database.catalog.skipped_rows.lock().clone().unwrap_or_default();
        for groups in skipped.chunk_by(|a, b| (&a.schema, &a.table) == (&b.schema, &b.table)) {
            // row groups next to each other as one range
            let ids: Vec<String> = groups
                .chunk_by(|a, b| a.end_row_id == b.first_row_id)
                .map(|run| format!("{} to {}", run[0].first_row_id, run[run.len() - 1].end_row_id - 1))
                .collect();
            let rows: usize = groups.iter().map(|group| group.rows).sum();
            let changes: usize = groups.iter().map(|group| group.log_changes).sum();
            let unapplied = match changes {
                0 => String::new(),
                _ => format!(", with what the write-ahead log changes in {changes} of them"),
            };
            let message = format!(
                "{rows} rows of table \"{}.{}\" in database \"{name}\" can't be read and are left out: those with row \
                 ids {}{unapplied}. See pintaildb_damaged_rows('{}').",
                groups[0].schema,
                groups[0].table,
                ids.join(", "),
                name.replace('\'', "''")
            );
            self.log("", pintaildb_core::logging::LogLevel::Warning, &message)?;
        }
        Ok(())
    }

    /// The result of an `ATTACH` with `SKIP_DAMAGED_ROWS`: the rows it left out, as the log is off unless asked for.
    fn skipped_rows(&self, name: &str) -> Result<MaterializedQueryResult> {
        let (names, types) = storage::damaged::listing_columns();
        let skipped = self
            .find_database(name)
            .and_then(|database| database.catalog.skipped_rows.lock().clone())
            .unwrap_or_default();
        let rows = skipped.into_iter().map(|group| group.listing_row(name, true));
        listing(names, types, &rows.collect::<Result<Vec<_>>>()?)
    }

    /// Says which blocks `IGNORE_METADATA_CHECKSUMS` read of `database`, attached as `name`.
    fn warn_of_unverified_blocks(&self, name: &str, database: &DatabaseInstance) -> Result<()> {
        let unverified = database.catalog.unverified.lock().clone().unwrap_or_default();
        for block in &unverified.blocks {
            let message = format!(
                "The checksum of metadata block {} of database \"{name}\", at byte {} of the file, is wrong ({} is \
                 stored, {} computed), and was ignored.",
                block.block, block.location, block.stored, block.computed
            );
            self.log("", pintaildb_core::logging::LogLevel::Warning, &message)?;
        }
        if let Some(log) = unverified.log
            && log.left_out > 0
        {
            let message = format!(
                "The last {} bytes of the {} of the write-ahead log of database \"{name}\" are not a whole commit, and \
                 were left out.",
                log.left_out, log.bytes
            );
            self.log("", pintaildb_core::logging::LogLevel::Warning, &message)?;
        }
        Ok(())
    }

    /// The result of an `ATTACH` with `IGNORE_METADATA_CHECKSUMS`: the blocks whose checksum it ignored.
    fn unverified_blocks(&self, name: &str) -> Result<MaterializedQueryResult> {
        let (names, types) = storage::unverified::listing_columns();
        let unverified = self
            .find_database(name)
            .and_then(|database| database.catalog.unverified.lock().clone())
            .unwrap_or_default();
        listing(names, types, &unverified.listing(name))
    }

    /// Returns the name the database is attached under.
    fn attach(&mut self, info: &pintaildb_parser::ast::AttachInfo) -> Result<String> {
        use pintaildb_parser::ast::OnCreateConflict as Conflict;
        if info.external_resource.is_some() {
            return Err(pintaildb_core::unported("ATTACH TO EXTERNAL RESOURCE"));
        }
        let path = evaluate_scalar(&bind_constant_expression(&self.catalog(), &info.path)?)?.try_to_string()?;
        let mut options = AttachOptions::default();
        // `DBPathAndType::ExtractExtensionPrefix`: `pintaildb:` names the type of the database
        let path = match path.split_once(':') {
            Some((prefix, rest)) if prefix.eq_ignore_ascii_case("pintaildb") => {
                options.pintaildb_type = true;
                rest.to_string()
            }
            Some((prefix, rest)) if cfg!(feature = "sqlite") && prefix.eq_ignore_ascii_case("sqlite") => {
                options.sqlite_type = true;
                rest.to_string()
            }
            _ => path,
        };
        let path = pintaildb_core::execution::file_system::expand_path(&path);
        let mut mode_given = false;
        let mut compress_given = false;
        let mut encryption_key: Option<Vec<u8>> = None;
        let mut encryption_cipher = None;
        let mut encryption_version = None;
        // the options given as expressions, such as `TYPE getvariable('t')`, by their values
        let mut given: Vec<(String, pintaildb_parser::ast::Literal)> = info.options.clone();
        for (name, expression) in &info.parsed_options {
            let catalog = self.catalog();
            let mut binder = Binder::with_options(&catalog, self.bind_options());
            binder.session = Some(self.session_values());
            let value = evaluate_scalar(&binder.bind_value_expression(expression)?)?;
            given.push((
                name.clone(),
                pintaildb_parser::ast::Literal {
                    kind: pintaildb_parser::ast::LiteralKind::String,
                    text: value.try_to_string()?,
                },
            ));
        }
        for (name, value) in &given {
            let text = value.text.to_lowercase();
            let lower = name.to_lowercase();
            if matches!(
                lower.as_str(),
                "block_size" | "row_group_size" | "storage_version" | "compress" | "io_mode" | "mmap_reserve_size"
            ) {
                options.listed.push((lower.clone(), value.text.clone()));
            }
            match lower.as_str() {
                "readonly" | "read_only" => {
                    options.read_only = text != "false";
                    mode_given = true;
                }
                "readwrite" | "read_write" => {
                    options.read_only = text == "false";
                    mode_given = true;
                }
                "type" if text == "pintaildb" => options.pintaildb_type = true,
                "type" if cfg!(feature = "sqlite") && ["sqlite", "sqlite_scanner"].contains(&text.as_str()) => {
                    options.sqlite_type = true;
                }
                "all_varchar" if cfg!(feature = "sqlite") => options.all_varchar = attach_bool(value)?,
                // `DatabaseManager::GetDatabaseType`: a storage extension of that name
                "type" => {
                    return Err(Error::new(
                        ErrorKind::Io,
                        format!("Extension \"{text}\" not found. A storage extension named {text} is not loaded"),
                    ));
                }
                // `StorageCompatibility::FromString`
                "storage_version" => {
                    let given = value.text.clone();
                    if given.is_empty() {
                        return Err(Error::new(ErrorKind::InvalidInput, "Version string can not be empty"));
                    }
                    let Some(version) = StorageVersion::from_name(&given) else {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "The version string '{given}' is not a known PintailDB version, valid options are: {}",
                                StorageVersion::candidates().join(", ")
                            ),
                        ));
                    };
                    options.storage_version = Some((given, version));
                }
                "block_size" => {
                    let size: u64 = text
                        .parse()
                        .map_err(|_| Error::new(ErrorKind::InvalidInput, "BLOCK_SIZE is not a number"))?;
                    // `Storage::VerifyBlockAllocSize`
                    const MIN_BLOCK_ALLOC_SIZE: u64 = 16384;
                    const MAX_BLOCK_ALLOC_SIZE: u64 = 262144;
                    let invalid = |message: String| Error::new(ErrorKind::InvalidInput, message);
                    if !size.is_power_of_two() {
                        return Err(invalid(format!("the block size must be a power of two, got {size}")));
                    }
                    if size < MIN_BLOCK_ALLOC_SIZE {
                        return Err(invalid(format!(
                            "the block size must be greater or equal than the minimum block size of \
                             {MIN_BLOCK_ALLOC_SIZE}, got {size}"
                        )));
                    }
                    if size > MAX_BLOCK_ALLOC_SIZE {
                        return Err(invalid(format!(
                            "the block size must be lesser or equal than the maximum block size of \
                             {MAX_BLOCK_ALLOC_SIZE}, got {size}"
                        )));
                    }
                    options.block_size = Some(size);
                }
                "row_group_size" => {
                    let size: u64 = text
                        .parse()
                        .map_err(|_| Error::new(ErrorKind::InvalidInput, "ROW_GROUP_SIZE is not a number"))?;
                    let wrong = |why: &str| {
                        Error::new(
                            ErrorKind::NotImplemented,
                            format!("Invalid row group size: {size} - row group size must be {why}"),
                        )
                    };
                    if size == 0 {
                        return Err(wrong("bigger than 0"));
                    }
                    if !size.is_multiple_of(pintaildb_common::STANDARD_VECTOR_SIZE as u64) {
                        return Err(wrong(&format!(
                            "divisible by the vector size ({})",
                            pintaildb_common::STANDARD_VECTOR_SIZE
                        )));
                    }
                    options.row_group_size = Some(size);
                }
                // `AttachOptions::AttachOptions`: a UBIGINT
                "vacuum_rebuild_indexes" => {
                    let threshold: u64 = value.text.trim().parse().map_err(|_| {
                        Error::new(
                            ErrorKind::Conversion,
                            format!("Could not convert string '{}' to UINT64", value.text),
                        )
                    })?;
                    options.vacuum_rebuild_indexes = Some(threshold);
                }
                "recovery_mode" => {
                    // `RecoveryMode`
                    let modes = [(false, "DEFAULT"), (true, "NO_WAL_WRITES")];
                    options.no_wal_writes = pintaildb_core::logging::enum_from(&modes, "RecoveryMode", &value.text)?;
                }
                // `QualifiedName::Parse`
                "default_table" => {
                    // `QualifiedName::FromPath`: the last part is the name and the one before the schema
                    let parts = pintaildb_core::catalog::parse_qualified_name(&value.text)?;
                    options.default_table = match parts.as_slice() {
                        [] => None,
                        [name] => Some((None, name.clone())),
                        [.., schema, name] => Some((Some(schema.clone()), name.clone())),
                    };
                }
                "hidden" => options.hidden = attach_bool(value)?,
                "skip_damaged_rows" => options.skip_damaged_rows = attach_bool(value)?,
                "ignore_metadata_checksums" => options.ignore_metadata_checksums = attach_bool(value)?,
                // `CompressInMemory`: what a database in memory does with its blocks; pintail keeps those of a
                // database in memory as rows either way, so it only checks the value
                "compress" => {
                    attach_bool(value)?;
                    compress_given = true;
                }
                // `FileIOMode`: the file is read the same way whichever it is
                "io_mode" => {
                    if !["BUFFERED_IO", "MMAP", "DIRECT_IO"].contains(&value.text.to_uppercase().as_str()) {
                        return Err(Error::new(
                            ErrorKind::Binder,
                            format!(
                                "Unrecognized IO_MODE \"{}\". Valid values are 'BUFFERED_IO', 'MMAP', or 'DIRECT_IO'.",
                                value.text
                            ),
                        ));
                    }
                }
                // `DBConfig::ParseMemoryLimitOrMaximum`
                "mmap_reserve_size" => {
                    let size = pintaildb_core::execution::temporary::parse_memory_limit(&value.text)?;
                    if size.is_none_or(|size| size > i64::MAX as u64) {
                        return Err(Error::new(
                            ErrorKind::Binder,
                            format!("MMAP_RESERVE_SIZE \"{}\" is out of range", value.text),
                        ));
                    }
                }
                // `StorageOptions::Initialize`
                "encryption_key" => {
                    if value.kind != pintaildb_parser::ast::LiteralKind::String {
                        return Err(Error::new(
                            ErrorKind::Binder,
                            format!("\"{}\" is not a valid key. A key must be of type VARCHAR", value.text),
                        ));
                    }
                    if value.text.is_empty() {
                        return Err(Error::new(ErrorKind::Binder, "Not a valid key. A key cannot be empty"));
                    }
                    encryption_key = Some(value.text.clone().into_bytes());
                }
                "encryption_cipher" => encryption_cipher = Some(storage::encryption::Cipher::parse(&value.text)?),
                "debug_encryption_version" => {
                    encryption_version = Some(storage::encryption::Version::parse(&value.text)?);
                }
                other => {
                    return Err(Error::new(
                        ErrorKind::Binder,
                        format!("Unrecognized option for attach \"{other}\""),
                    ));
                }
            }
        }
        if let Some(key) = encryption_key {
            let version = encryption_version_for(options.storage_version.as_ref(), encryption_version)?;
            options.encryption = Some(storage::encryption::EncryptionRequest {
                key,
                cipher: encryption_cipher,
                version,
                writable: self.setting_text("debug_force_mbedtls_unsafe") == "true" || self.httpfs_crypto()?,
            });
        }
        let in_memory = path.is_empty() || path == ":memory:";
        // `DatabaseManager::AttachDatabase`: a remote file is attached read-only unless a mode is given
        let remote = pintaildb_common::file_system::is_remote(&path);
        if remote && !mode_given {
            options.read_only = true;
        }
        // what looks at the file asks for access first
        if !in_memory && let Some(access) = self.file_access() {
            access.check(&path, false)?;
        }
        let sqlite = options.is_sqlite(Path::new(&path));
        if sqlite {
            if in_memory {
                return Err(Error::new(
                    ErrorKind::Binder,
                    "TYPE sqlite needs the path of a SQLite database",
                ));
            }
            if mode_given && !options.read_only {
                return Err(Error::new(ErrorKind::NotImplemented, SQLITE_READ_ONLY));
            }
            options.read_only = true;
        } else if options.all_varchar {
            return Err(Error::new(
                ErrorKind::Binder,
                "ALL_VARCHAR is an option for SQLite databases",
            ));
        }
        if options.skip_damaged_rows && !options.read_only {
            return Err(Error::new(ErrorKind::InvalidInput, SKIP_NEEDS_READ_ONLY));
        }
        if options.ignore_metadata_checksums && !options.read_only {
            return Err(Error::new(ErrorKind::InvalidInput, IGNORE_NEEDS_READ_ONLY));
        }
        // `StorageManager::Initialize`
        if compress_given && !in_memory {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "COMPRESS can only be set for in-memory databases",
            ));
        }
        // the storage extension opens the file through the opener file system, which refuses to open the file of an extension for writing
        if !in_memory && !options.read_only {
            pintaildb_core::execution::file_system::verify_not_extension(&path)?;
        }
        // `MetricStorageWaitingToAttachLatency`: one instance attaches at a time, so there is no wait.
        if !in_memory {
            pintaildb_core::execution::profiler::add_timing(
                "storage.waiting_to_attach_latency",
                std::time::Duration::ZERO,
            );
        }
        let stem = Path::new(&path)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let name = if !info.name.is_empty() {
            info.name.clone()
        } else if in_memory {
            DEFAULT_CATALOG.to_string()
        } else if ["main", "temp", "system"].iter().any(|r| r.eq_ignore_ascii_case(&stem)) {
            // `AttachedDatabase::ExtractDatabaseName`
            format!("{stem}_db")
        } else {
            stem
        };
        // `AttachedDatabase::NameIsReserved`
        if ["main", "temp", "system"].iter().any(|r| r.eq_ignore_ascii_case(&name)) {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Attached database name \"{name}\" cannot be used because it is a reserved name"),
            ));
        }
        if let Some(existing) = self.find_database(&name) {
            // `DatabaseManager::AttachDatabase`: an attachment of the other access mode is not this one
            let existing_read_only = matches!(existing.file_access, Some(FileAccess::ReadOnly));
            if info.on_conflict != Conflict::Error && mode_given && existing_read_only != options.read_only {
                let mode = |read_only: bool| if read_only { "READ_ONLY" } else { "READ_WRITE" };
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!(
                        "Database {name} is already attached in {} mode, cannot re-attach in {} mode",
                        mode(existing_read_only),
                        mode(options.read_only)
                    ),
                ));
            }
            // nor is one read another way the one asked for
            let ways = [
                (
                    "SKIP_DAMAGED_ROWS",
                    existing.catalog.skipped_rows.lock().is_some(),
                    options.skip_damaged_rows,
                ),
                (
                    storage::unverified::OPTION,
                    existing.catalog.unverified.lock().is_some(),
                    options.ignore_metadata_checksums,
                ),
            ];
            for (option, has, asked) in ways {
                if info.on_conflict != Conflict::Error && has != asked {
                    let mode = |on: bool| if on { "with" } else { "without" };
                    return Err(Error::new(
                        ErrorKind::Binder,
                        format!(
                            "Database {name} is already attached {} {option}, cannot re-attach {} it",
                            mode(has),
                            mode(asked)
                        ),
                    ));
                }
            }
            // `DatabaseManager::AttachDatabase`: the attachment that stays takes the default table given
            if let Some((schema, table)) = options.default_table.clone()
                && info.on_conflict != Conflict::Error
            {
                existing.catalog.set_default_table(schema, table);
            }
            if info.on_conflict == Conflict::Ignore {
                return Ok(name);
            }
            // `HasConflictingAttachOptions`: the same file stays; another one takes its place
            if info.on_conflict == Conflict::Replace {
                let same = match &existing.file {
                    Some(file) => match (std::fs::canonicalize(&file.path), std::fs::canonicalize(&path)) {
                        (Ok(a), Ok(b)) => a == b,
                        _ => file.path == Path::new(&path),
                    },
                    None => in_memory,
                };
                if same {
                    return Ok(name);
                }
                self.detach(&name, false)?;
                return self.attach(&pintaildb_parser::ast::AttachInfo {
                    on_conflict: Conflict::Error,
                    ..info.clone()
                });
            }
            // `DatabaseFilePathManager::InsertDatabasePath` comes first: the same file is that conflict
            if let Some(file) = &existing.file {
                let same = match (std::fs::canonicalize(&file.path), std::fs::canonicalize(&path)) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => file.path == Path::new(&path),
                };
                if same && !in_memory {
                    return Err(Error::new(
                        ErrorKind::ResourceInUse,
                        format!(
                            "Unique file handle conflict: Cannot attach {name} - the database file \"{path}\" is \
                             already attached by database \"{}\"",
                            existing.name
                        ),
                    ));
                }
            }
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Failed to attach database: database with name \"{name}\" already exists"),
            ));
        }
        if in_memory && options.read_only {
            return Err(Error::new(
                ErrorKind::Catalog,
                "Cannot launch in-memory database in read-only mode!",
            ));
        }
        // `DatabaseHandle`: a file that isn't there can't be opened read-only
        if !in_memory && !remote && options.read_only && !Path::new(&path).exists() {
            return Err(Error::new(
                ErrorKind::Io,
                format!("Cannot open database \"{path}\" in read-only mode: database does not exist"),
            ));
        }
        // `DatabaseFilePathManager::InsertDatabasePath`: one file, one read-write attachment, from before it is opened
        // until it has been closed
        if !in_memory && !sqlite && (options.pintaildb_type || !storage::is_open_file(Path::new(&path))) {
            let asker = open_files::Asker::Attach {
                home: self.home.number,
                if_not_exists: info.on_conflict == Conflict::Ignore,
            };
            let taken = loop {
                match open_files::OpenFile::take(Path::new(&path), &name, options.read_only, asker) {
                    Ok(taken) => break taken,
                    Err(open_files::Taken::Conflict(error)) => return Err(error),
                    // `DatabaseManager::AttachDatabase`: another connection attaches it, and may not be done yet
                    Err(open_files::Taken::Attached) => {
                        if self.find_database(&name).is_some() {
                            return Ok(name);
                        }
                        pintaildb_core::execution::interrupt::check()?;
                        std::thread::sleep(std::time::Duration::from_micros(100));
                    }
                }
            };
            *options.taken.lock() = Some(taken);
        }
        let database = if in_memory {
            let mut database = DatabaseInstance::with_file_access(None);
            database.hidden = options.hidden;
            database.attach_options.clone_from(&options.listed);
            database.name.clone_from(&name);
            database.settings = self.home.settings.clone();
            database.buffer_pool = self.home.buffer_pool.clone();
            if let Some(rows) = options.row_group_size {
                database.catalog.set_row_group_rows(rows as usize);
            }
            Arc::new(database)
        } else {
            options.settings = Some(self.home.settings.clone());
            options.buffer_pool = Some(self.home.buffer_pool.clone());
            options.no_write_ahead = true;
            let mut opened = DatabaseInstance::open_with(Path::new(&path), &options)?;
            let Some(database) = Arc::get_mut(&mut opened) else {
                return Err(Error::new(ErrorKind::Internal, "a new database is in use"));
            };
            database.hidden = options.hidden;
            database.attach_options.clone_from(&options.listed);
            database.name.clone_from(&name);
            // `OpenFileStorageAttach`: a data file reads as `file` and as the name it is attached under
            if !options.pintaildb_type
                && !sqlite
                && storage::is_open_file(Path::new(&path))
                && let Some(schema) = database.catalog.get_schema(pintaildb_core::catalog::DEFAULT_SCHEMA)
                && let Some(TableOrView::View(file)) = schema.get_entry("file")
                && schema.get_entry(&name).is_none()
            {
                schema.create_view(
                    &name,
                    file.query.clone(),
                    Vec::new(),
                    OnCreateConflict::Error,
                    Vec::new(),
                    false,
                )?;
            }
            DatabaseInstance::finish_opening(&opened);
            opened
        };
        database.catalog.set_database_list(self.database_list());
        self.warn_of_skipped_rows(&name, &database)?;
        self.warn_of_unverified_blocks(&name, &database)?;
        let warnings = database.take_warnings();
        self.home.warnings.lock().extend(warnings.iter().cloned());
        for warning in &warnings {
            self.log("", pintaildb_core::logging::LogLevel::Warning, warning)?;
        }
        if let Some((schema, table)) = options.default_table.clone() {
            database.catalog.set_default_table(schema, table);
        }
        // `checkpoint_on_shutdown` is an option of the instance, which the attached databases share.
        let on_shutdown = self.home.checkpoint_on_shutdown.load(AtomicOrdering::SeqCst);
        database
            .checkpoint_on_shutdown
            .store(on_shutdown, AtomicOrdering::SeqCst);
        // `DatabaseManager::FinalizeAttach`: another connection may have attached another file by this name meanwhile
        match self.home.attached.write().entry(name.to_lowercase()) {
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(database.clone()),
            std::collections::btree_map::Entry::Occupied(_) => {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!("Failed to attach database: database with name \"{name}\" already exists"),
                ));
            }
        };
        if let Some(transaction) = &mut self.transaction {
            transaction.attached.push(database);
        }
        Ok(name)
    }

    /// Whether an encrypted database is attached that takes writes.
    /// `DatabaseInstance::GetEncryptionUtil`: without `force_mbedtls_unsafe`, encrypted files are written with the
    /// crypto of httpfs, there once httpfs is loaded or autoloading may load it. Without it they are only read.
    fn httpfs_crypto(&self) -> Result<bool> {
        #[cfg(feature = "httpfs")]
        {
            if self.lookup_setting("http_timeout").is_some() {
                return Ok(true);
            }
            if self.setting_text("autoload_known_extensions") == "true" {
                return self.autoload_httpfs();
            }
        }
        Ok(false)
    }

    /// `ExtensionHelper::TryAutoLoadExtension` of httpfs: it is compiled in, so loading it succeeds where
    /// `autoload_known_extensions` lets it (or it is loaded already), unless this build leaves it out.
    fn autoload_httpfs(&self) -> Result<bool> {
        #[cfg(feature = "httpfs")]
        {
            if self.lookup_setting("http_timeout").is_some() {
                return Ok(true);
            }
            if self.setting_text("autoload_known_extensions") != "true" {
                return Ok(false);
            }
            self.load_httpfs()?;
            Ok(true)
        }
        #[cfg(not(feature = "httpfs"))]
        Ok(false)
    }

    fn writable_encrypted_database(&self) -> bool {
        let mut databases = vec![self.home.clone()];
        databases.extend(self.home.attached.read().values().cloned());
        databases.iter().any(|database| {
            database.file_access.is_none()
                && database
                    .file
                    .as_ref()
                    .is_some_and(|file| file.buffer.block_manager().encryption().is_some())
        })
    }

    fn database_list(&self) -> std::sync::Weak<dyn DatabaseList> {
        let list: Arc<dyn DatabaseList> = self.home.clone();
        Arc::downgrade(&list)
    }

    /// `PhysicalDetach`.
    fn detach(&mut self, name: &str, if_exists: bool) -> Result<()> {
        if name.eq_ignore_ascii_case(&self.db.name) {
            return Err(Error::new(
                ErrorKind::Binder,
                format!(
                    "Cannot detach database \"{name}\" because it is the default database. Select a different database using `USE` to allow detaching."
                ),
            ));
        }
        // the database the connection was made to keeps what is attached: it is only gone by name, and closed
        // (`AttachedDatabase::Close`), so that its file can be attached again
        if name.eq_ignore_ascii_case(&self.home.name)
            && !self.home.attached.read().contains_key(&name.to_lowercase())
            && !self.home.detached.swap(true, AtomicOrdering::SeqCst)
        {
            return self.close_detached_home();
        }
        let removed = self.home.attached.write().remove(&name.to_lowercase());
        let Some(database) = removed else {
            if !if_exists {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!("Failed to detach database with name \"{name}\": database not found"),
                ));
            }
            return Ok(());
        };
        // `AttachedDatabase::Close`: the last one to hold it checkpoints it, here or once a statement or a transaction
        // that still has it ends
        database.mark_detached();
        self.close_detached(database)
    }

    /// Closes the database the connections were made to, if it was detached and nobody uses it any more: no transaction
    /// and no open result. The last one to use it calls this again. The connections keep the database, so its file is let
    /// go here, and nothing is written to it from then on ([`Self::check_valid`]).
    fn close_detached_home(&self) -> Result<()> {
        let home = &self.home;
        if !home.is_detached() || home.closed.load(AtomicOrdering::SeqCst) {
            return Ok(());
        }
        home.mark_detached();
        // the statements that run now may write
        let _writing = home.statements.write();
        // (a streamed query that let go of the lock counts as a transaction)
        if !home.transactions.lock().open.is_empty() {
            return Ok(());
        }
        if home.closed.swap(true, AtomicOrdering::SeqCst) {
            return Ok(());
        }
        let open_file = home.open_file.lock().take();
        if let Some(open_file) = &open_file {
            open_file.closing();
        }
        let abort = self.setting_text("debug_checkpoint_abort").to_lowercase();
        home.close_checkpoint(&abort).map_err(|error| {
            Error::new(
                error.kind,
                format!(
                    "Detached database '{}', but CHECKPOINT during DETACH failed. \n{}",
                    home.name, error.message
                ),
            )
        })
    }

    /// `AttachedDatabase::Close(DatabaseCloseAction::CHECKPOINT)` of a detached database nobody else holds.
    fn close_detached(&self, database: Arc<DatabaseInstance>) -> Result<()> {
        if Arc::strong_count(&database) > 1 {
            return Ok(());
        }
        if let Some(open_file) = &*database.open_file.lock() {
            open_file.closing();
        }
        // `InvokeCloseIfLastReference`: `checkpoint_on_detach` decides, and by default `checkpoint_on_shutdown` does
        match self.setting_text("checkpoint_on_detach").to_uppercase().as_str() {
            "ENABLED" => database.checkpoint_on_shutdown.store(true, AtomicOrdering::SeqCst),
            "DISABLED" => database.checkpoint_on_shutdown.store(false, AtomicOrdering::SeqCst),
            _ => {}
        }
        let abort = self.setting_text("debug_checkpoint_abort").to_lowercase();
        database.close_checkpoint(&abort).map_err(|error| {
            Error::new(
                error.kind,
                format!(
                    "Detached database '{}', but CHECKPOINT during DETACH failed. \n{}",
                    database.name, error.message
                ),
            )
        })
    }

    /// `checkpoint_threshold` in bytes: how large the log can get.
    fn checkpoint_threshold(&self) -> u64 {
        const DEFAULT: u64 = 16 << 20;
        let text = self.setting_text("checkpoint_threshold");
        let text = text.trim();
        let digits = text
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(text.len());
        let Ok(number) = text[..digits].parse::<f64>() else {
            return DEFAULT;
        };
        let unit: u64 = match text[digits..].trim().to_lowercase().as_str() {
            "" | "b" | "bytes" => 1,
            "kb" | "kilobytes" => 1000,
            "mb" | "megabytes" => 1000 * 1000,
            "gb" | "gigabytes" => 1000 * 1000 * 1000,
            "tb" | "terabytes" => 1000 * 1000 * 1000 * 1000,
            "kib" => 1 << 10,
            "mib" => 1 << 20,
            "gib" => 1 << 30,
            "tib" => 1 << 40,
            _ => return DEFAULT,
        };
        (number * unit as f64) as u64
    }

    /// `PhysicalExplain`: the plan in text form, as a key and a value per plan.
    /// What `EXECUTE` names, and the values it gives.
    fn bound_execute(&self, name: &str, values: &[(String, Expr)]) -> Result<BoundExecute> {
        let Some(prepared) = self.prepared_statements.get(&name.to_lowercase()).cloned() else {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Prepared statement {} does not exist", sql_quoted_identifier(name)),
            ));
        };
        let mut bound = HashMap::with_capacity(values.len());
        let mut typed = HashSet::new();
        for (parameter, value) in values {
            // `Bind(ExecuteStatement)`: a literal keeps a literal type, anything else the type of its value
            if !matches!(value.kind, pintaildb_parser::ast::ExprKind::Constant(_)) {
                typed.insert(parameter.to_lowercase());
            }
            let value = evaluate_scalar(&bind_constant_expression(&self.catalog(), value)?)?;
            bound.insert(parameter.to_lowercase(), value);
        }
        Ok((prepared, bound, typed))
    }

    /// `COMMENT ON INDEX`: a table of a transaction gets an entry of its own.
    fn comment_on_index(&self, info: &AlterInfo) -> Result<MaterializedQueryResult> {
        let AlterKind::SetComment { value, .. } = &info.kind else {
            unreachable!("checked by the caller");
        };
        let catalog = self.catalog();
        let Some((table, index)) =
            entry_schema(&catalog, "INDEX", &info.name).and_then(|schema| schema.get_index(&info.name.name))
        else {
            // (or its schema is missing)
            catalog.schema_for(schema_of(&info.name)?.as_deref())?;
            return Err(missing_entry("Index", &info.name.name));
        };
        let comment = (!matches!(value.kind, LiteralKind::Null)).then(|| value.text.clone());
        let changed = Arc::new(IndexCatalogEntry {
            comment,
            ..(*index).clone()
        });
        for entry in table
            .indexes
            .write()
            .iter_mut()
            .filter(|entry| Arc::ptr_eq(entry, &index))
        {
            *entry = changed.clone();
        }
        Ok(Self::success())
    }

    /// Whether `info` is a COMMENT ON of an entry that is no table: a view (or a column of one),
    /// a sequence, a type or a macro (`SetCommentInfo`, `SetColumnCommentInfo`).
    fn comments_outside_tables(&self, info: &AlterInfo) -> Result<bool> {
        Ok(match &info.kind {
            AlterKind::SetComment { entry_type, .. } => {
                matches!(*entry_type, "VIEW" | "SEQUENCE" | "TYPE" | "MACRO" | "MACRO TABLE")
            }
            AlterKind::SetColumnComment { .. } => {
                let catalog = self.catalog();
                let schema = schema_of(&info.name)?;
                matches!(
                    catalog.get_entry(schema.as_deref(), None, &info.name.name),
                    Ok(TableOrView::View(_))
                )
            }
            _ => false,
        })
    }

    /// `AlterInfo` of a comment, on an entry that is no table: the entry with it takes its place.
    fn comment_on_entry(&self, info: &AlterInfo) -> Result<MaterializedQueryResult> {
        let catalog = self.catalog();
        let schema_name = schema_of(&info.name)?;
        let name = &info.name.name;
        let text = |value: &pintaildb_parser::ast::Literal| {
            (!matches!(value.kind, LiteralKind::Null)).then(|| value.text.clone())
        };
        let system = || Error::new(ErrorKind::Binder, "Can not comment on System Catalog entries");
        match &info.kind {
            AlterKind::SetColumnComment { column, value } => {
                let entry = catalog.get_entry(schema_name.as_deref(), None, name)?;
                let TableOrView::View(view) = entry else {
                    unreachable!("checked by the caller")
                };
                let schema = catalog.schema_for(Some(&view.schema))?;
                // `ViewCatalogEntry::AlterEntry`: a column of the view by its name
                let names = self.view_column_names(&view)?;
                let Some(found) = names.iter().find(|n| n.eq_ignore_ascii_case(column)) else {
                    return Err(Error::new(
                        ErrorKind::Binder,
                        format!("View \"{name}\" does not have a column with name \"{column}\""),
                    ));
                };
                let mut comments: Vec<(String, String)> = view
                    .column_comments
                    .iter()
                    .filter(|(n, _)| !n.eq_ignore_ascii_case(found))
                    .cloned()
                    .collect();
                if let Some(comment) = text(value) {
                    comments.push((found.clone(), comment));
                }
                schema.set_view_comments(&view.name, view.comment.clone(), comments);
            }
            AlterKind::SetComment { entry_type, value } => {
                let comment = text(value);
                let holder = || match entry_schema(&catalog, entry_type, &info.name) {
                    Some(schema) => Ok(schema),
                    None => catalog.schema_for(schema_name.as_deref()),
                };
                match *entry_type {
                    "VIEW" => {
                        let view = match catalog.get_entry(schema_name.as_deref(), None, name) {
                            Ok(TableOrView::View(view)) => view,
                            _ if pintaildb_core::catalog::defaults::default_view(schema_name.as_deref(), name)
                                .is_some() =>
                            {
                                return Err(system());
                            }
                            _ => return Err(missing_entry("View", name)),
                        };
                        let schema = catalog.schema_for(Some(&view.schema))?;
                        schema.set_view_comments(&view.name, comment, view.column_comments.clone());
                    }
                    "SEQUENCE" => {
                        let schema = holder()?;
                        if !schema.set_sequence_comment(name, comment) {
                            return Err(missing_entry("Sequence", name));
                        }
                    }
                    "TYPE" => {
                        let schema = holder()?;
                        if !schema.set_type_comment(name, comment) {
                            return Err(missing_entry("Type", name));
                        }
                    }
                    _ => {
                        let table_macro = *entry_type == "MACRO TABLE";
                        let schema = holder()?;
                        if !schema.set_macro_comment(name, table_macro, comment) {
                            let builtin = pintaildb_core::function::BuiltinFunctions::get();
                            if builtin.scalar(name).is_some()
                                || builtin.aggregate(name).is_some()
                                || pintaildb_core::catalog::defaults::default_macro(
                                    schema_name.as_deref(),
                                    name,
                                    table_macro,
                                )
                                .is_some()
                            {
                                return Err(system());
                            }
                            let kind = if table_macro {
                                "Table Macro Function"
                            } else {
                                "Macro Function"
                            };
                            return Err(missing_entry(kind, name));
                        }
                    }
                }
            }
            _ => unreachable!("checked by the caller"),
        }
        Ok(Self::success())
    }

    /// The names of the columns of a view, as binding its query gives them.
    fn view_column_names(&self, view: &pintaildb_core::catalog::ViewCatalogEntry) -> Result<Vec<String>> {
        let catalog = self.catalog();
        let mut binder = Binder::with_options(&catalog, self.bind_options());
        binder.session = Some(self.session_values());
        let bound = binder.bind(&Statement::Select(view.query.clone()))?;
        let mut names = bound.names;
        stack::with_levels(binder.levels_below(), || drop(bound.plan));
        for (name, alias) in names.iter_mut().zip(&view.aliases) {
            name.clone_from(alias);
        }
        Ok(names)
    }

    /// `EXPLAIN (SQL)` (`LogicalExplain::CreateSQLResult`).
    fn explain_sql(&mut self, statement: &Statement) -> Result<MaterializedQueryResult> {
        let supported = match statement {
            Statement::Select(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_) => true,
            Statement::Copy(copy) => !copy.is_from,
            Statement::CreateTable(info) => info.query.is_some(),
            _ => false,
        };
        if !supported {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "EXPLAIN (SQL) supports SELECT, VALUES, WITH, INSERT, UPDATE, DELETE, MERGE INTO, CREATE TABLE ... \
                 AS and COPY ... TO statements only",
            ));
        }
        let sql = self
            .export_sql(statement, false)?
            .expect("an unsupported plan is an error");
        let types = vec![LogicalType::VARCHAR, LogicalType::VARCHAR];
        let mut collection = ColumnDataCollection::new(types.clone());
        let mut chunk = pintaildb_common::vector::DataChunk::new(&types);
        chunk.append_row(&[Value::varchar("sql"), Value::varchar(sql)])?;
        collection.append(&chunk);
        Ok(MaterializedQueryResult {
            memory: None,
            names: vec!["explain_key".to_string(), "explain_value".to_string()],
            types,
            collection: collection.into(),
        })
    }

    /// The SQL of the optimized plan of `statement` (`LogicalPlanSQLExporter::Export`), or `None` for a
    /// plan without one when `allow_unsupported`.
    fn export_sql(&mut self, statement: &Statement, allow_unsupported: bool) -> Result<Option<String>> {
        if let Some((database, routed)) = self.route_to_database(statement)? {
            let previous = std::mem::replace(&mut self.db, database);
            let was_routed = self.routed_from.replace(previous.name.clone());
            let result = self.export_sql(&routed, allow_unsupported);
            self.routed_from = was_routed;
            self.db = previous;
            return result;
        }
        // (statement verification exports before the statement runs, and so before its search path is set)
        let _search_path = pintaildb_core::catalog::SearchPathGuard::set(self.search_path_for(&self.db.name.clone()));
        let catalog = self.catalog();
        let mut binder = Binder::with_options(&catalog, self.bind_options());
        binder.parameters = self.parameters.clone();
        binder.session = Some(self.session_values());
        // IF NOT EXISTS of a table that exists plans nothing: the export is of the query it would have run
        let replaced;
        let bind_target = match statement {
            Statement::CreateTable(info)
                if info.query.is_some() && info.on_conflict == pintaildb_parser::ast::OnCreateConflict::Ignore =>
            {
                let mut info = info.clone();
                info.on_conflict = pintaildb_parser::ast::OnCreateConflict::Replace;
                replaced = Statement::CreateTable(info);
                &replaced
            }
            _ => statement,
        };
        let bound = binder.bind(bind_target)?;
        stack::with_levels(binder.levels_below(), || {
            self.export_bound(statement, bound, &catalog, allow_unsupported)
        })
    }

    /// The SQL of what `statement` bound to, once it is optimized.
    fn export_bound(
        &self,
        statement: &Statement,
        bound: pintaildb_core::planner::binder::BoundStatement,
        catalog: &Arc<pintaildb_core::catalog::Catalog>,
        allow_unsupported: bool,
    ) -> Result<Option<String>> {
        let modifies = !matches!(statement, Statement::Select(_));
        let options = OptimizerOptions {
            delete_keeps_columns: true,
            ..self.optimizer_options()
        };
        let plan = optimize(bound.plan, options);
        pintaildb_core::optimizer::join_order::take_error()?;
        let databases: Vec<(String, Arc<pintaildb_core::catalog::Catalog>)> = std::iter::once(self.db.clone())
            .chain(std::iter::once(self.home.clone()))
            .chain(self.home.attached.read().values().cloned())
            .map(|db| {
                (
                    db.name.clone(),
                    if Arc::ptr_eq(&db, &self.db) {
                        catalog.clone()
                    } else {
                        db.catalog.clone()
                    },
                )
            })
            .collect();
        let database_of = |table: &pintaildb_core::catalog::TableCatalogEntry| -> Option<String> {
            let found = |exact: bool| {
                databases.iter().find_map(|(name, catalog)| {
                    let entry = catalog.get_table(Some(&table.schema), &table.name).ok()?;
                    (!exact || std::ptr::eq(entry.as_ref(), table)).then(|| name.clone())
                })
            };
            found(true).or_else(|| found(false))
        };
        let names = bound.names.as_slice();
        let exported = match statement {
            // the statement as written, with the query its plan exports to
            Statement::Copy(_) | Statement::CreateTable(_) => self.export_write(statement, &plan, &database_of),
            _ => pintaildb_core::planner::sql_export::export_plan(
                &plan,
                (!modifies || !names.is_empty()).then_some(names),
                &database_of,
                &pintaildb_core::optimizer::can_throw,
                &pintaildb_core::optimizer::aggregate_can_throw,
            ),
        };
        match exported {
            Ok(sql) => Ok(Some(sql)),
            Err(_) if allow_unsupported => Ok(None),
            Err(reason) => Err(Error::new(
                ErrorKind::NotImplemented,
                format!("EXPLAIN (SQL) cannot render this query: {reason}"),
            )),
        }
    }

    /// COPY ... TO and CREATE TABLE ... AS (`ExportCopyToNode`, `ExportCreateTableAsNode`): the source
    /// query of the plan in place of the statement's, its options as they were given.
    fn export_write(
        &self,
        statement: &Statement,
        plan: &pintaildb_core::planner::logical::LogicalOperator,
        database_of: pintaildb_core::planner::sql_export::DatabaseOf,
    ) -> std::result::Result<String, String> {
        use pintaildb_core::planner::logical::LogicalOperatorKind as K;
        let mut created_in = None;
        let (names, source) = match (&plan.kind, plan.children.first()) {
            (
                K::CopyToFile { names, .. } | K::CopyToParquet { names, .. } | K::UserCopyTo { names, .. },
                Some(child),
            ) => (names.clone(), child),
            (K::CreateTableAs { columns, schema, .. }, Some(child)) => {
                created_in = Some(schema.clone());
                (columns.iter().map(|c| c.name.clone()).collect(), child)
            }
            _ => return Err("The write has no SQL export".into()),
        };
        let query = pintaildb_core::planner::sql_export::export_query(
            source,
            &names,
            database_of,
            &pintaildb_core::optimizer::can_throw,
            &pintaildb_core::optimizer::aggregate_can_throw,
        )?;
        let sql = match statement {
            Statement::Copy(copy) => {
                let mut copy = resolved_copy_options(copy, &plan.kind);
                copy.select = Some(Box::new(query));
                copy.table = Default::default();
                copy.select_list.clear();
                copy.to_string().trim_end_matches(';').to_string()
            }
            Statement::CreateTable(info) => {
                let mut info = info.clone();
                info.query = Some(Box::new(pintaildb_parser::ast::SelectStatement { node: query }));
                info.columns.clear();
                // the bound name: database, schema path and table (`base.GetQualifiedName()`)
                if let Some(schema) = created_in.filter(|_| !info.temporary) {
                    info.name.qualification = std::iter::once(self.db.name.clone())
                        .chain(schema.path.clone())
                        .collect();
                }
                info.to_string()
            }
            _ => unreachable!("checked by the caller"),
        };
        pintaildb_core::planner::sql_export::finish_sql(&sql)
    }

    /// `StatementVerification` with `debug_verify_statement` set to `explain_sql` or
    /// `explain_sql_strict`: the SELECT that the plan of `statement` exports to, which runs instead.
    fn verification_statement(&mut self, statement: &Statement) -> Result<Option<Statement>> {
        if !matches!(statement, Statement::Select(_)) || self.transaction.as_ref().is_some_and(|t| t.invalidated) {
            return Ok(None);
        }
        let strict = match self.setting_text("debug_verify_statement").to_lowercase().as_str() {
            "explain_sql" => false,
            "explain_sql_strict" => true,
            _ => return Ok(None),
        };
        // data-modifying CTEs run as statements of their own (`dml_cte`): their plan is not one to export
        if dml_cte::split(statement).is_some() {
            if strict {
                return Err(Error::new(
                    ErrorKind::NotImplemented,
                    "EXPLAIN (SQL) cannot render this query: data-modifying CTEs have no SQL export",
                ));
            }
            return Ok(None);
        }
        let Some(sql) = self.export_sql(statement, !strict)? else {
            return Ok(None);
        };
        let mut statements = pintaildb_parser::parse_ast_with(&sql, &self.parser_options())?;
        if statements.len() != 1 || !matches!(statements[0], Statement::Select(_)) {
            return Err(Error::new(
                ErrorKind::Internal,
                "SQL export verification did not produce one parameter-free SELECT",
            ));
        }
        Ok(Some(statements.remove(0)))
    }

    /// The logical, optimized logical and physical plans of `statement`, with the names and types
    /// of its result.
    fn explain_trees(
        &mut self,
        statement: &Statement,
        analyze: bool,
    ) -> Result<([explain::ExplainNode; 3], Vec<String>, Vec<LogicalType>)> {
        if let Some((ctes, rest)) = dml_cte::split(statement) {
            return self.explain_dml_ctes(&ctes, &rest, analyze);
        }
        // `LogicalPrepare`: the statement is prepared, not planned; CHECKPOINT is the scan of a table function
        let leaf = match statement {
            Statement::Prepare { .. } => Some("PREPARE"),
            Statement::Call(function) if checkpoint_call(function).is_some() => Some("CHECKPOINT_FUNCTION"),
            _ => None,
        };
        if let Some(name) = leaf {
            let node = || explain::ExplainNode::leaf(name);
            return Ok(([node(), node(), node()], Vec::new(), Vec::new()));
        }
        let catalog = self.catalog();
        let mut binder = Binder::with_options(&catalog, self.bind_options());
        binder.parameters = self.parameters.clone();
        binder.session = Some(self.session_values());
        let bound = match binder.bind(statement) {
            Ok(bound) => bound,
            // a statement the binder plans as one operator with nothing below it (`LogicalSimple`,
            // `LogicalPragma`, `LogicalCreate`, ...), which runs outside a plan here
            Err(error)
                if error.kind == ErrorKind::NotImplemented && error.message.contains(" statements is not yet") =>
            {
                let Some(name) = simple_operator_name(statement) else {
                    return Err(error);
                };
                let node = || explain::ExplainNode::leaf(name);
                return Ok(([node(), node(), node()], Vec::new(), Vec::new()));
            }
            Err(error) => return Err(error),
        };
        let levels = binder.levels_below();
        self.plan_levels = self.plan_levels.max(levels);
        stack::with_levels(levels, || self.explain_bound(bound, analyze))
    }

    /// [`Self::explain_trees`] of what a statement bound to.
    fn explain_bound(
        &mut self,
        bound: pintaildb_core::planner::binder::BoundStatement,
        analyze: bool,
    ) -> Result<([explain::ExplainNode; 3], Vec<String>, Vec<LogicalType>)> {
        let (names, types) = (bound.names.clone(), bound.types.clone());
        let logical = explain::logical_tree(&bound.plan, None, false);
        let mut plan = optimize(bound.plan, self.optimizer_options());
        pintaildb_core::optimizer::join_order::take_error()?;
        let optimized = plan.clone();
        let estimate = estimate_plan(&plan);
        let mut logical_optimized = explain::logical_tree(&plan, Some(&estimate), true);
        pintaildb_core::execution::join_filter::note_probe_estimates(&plan);
        let asof_plans = self.asof_plans(&plan);
        use pintaildb_core::execution::exchange::workers::with_workers;
        let workers = self.workers.clone();
        let here = self.here()?;
        let distributed = with_workers(workers.clone(), here, pintaildb_core::execution::distributed_planning);
        if distributed {
            pintaildb_core::optimizer::join_order::stamp_estimates(&mut plan);
        }
        resolve_column_bindings(&mut plan)?;
        pintaildb_core::execution::asof_loop_join::rewrite(&mut plan, &asof_plans)?;
        pintaildb_core::execution::check_plan(&plan)?;
        // a choice of an earlier plan is not this one's
        pintaildb_core::optimizer::distribute_cost::take_last_choice();
        let plan = with_workers(workers, here, || pintaildb_core::execution::prepare_plan(plan));
        // with forced exchanges or the cost model the optimized plan shows the exchanges and split scans the
        // distributed planner placed, and the cost model's choice above them
        if distributed {
            logical_optimized = explain::logical_tree(&plan, Some(&explain::stamped_estimate(&plan)), true);
            if let Some(choice) = pintaildb_core::optimizer::distribute_cost::take_last_choice() {
                logical_optimized = explain::cost_model_node(&choice, logical_optimized);
            }
        }
        let physical_plan = pintaildb_core::execution::temporary::with_gpu(
            self.gpu_mode(),
            self.thread_count(),
            self.home.buffer_pool.max_memory(),
            || pintaildb_core::execution::create_prepared_plan(plan),
        );
        let physical = explain::physical_tree(physical_plan.as_ref(), Some(&optimized), Some(&estimate), analyze);
        Ok(([logical, logical_optimized, physical], names, types))
    }

    fn explain(
        &mut self,
        statement: &Statement,
        explain_type: ExplainType,
        format: &str,
    ) -> Result<MaterializedQueryResult> {
        if explain_type == ExplainType::Sql {
            return self.explain_sql(statement);
        }
        check_print_format(format)?;
        let upper = self
            .setting_text("profiling_renderer_settings")
            .to_lowercase()
            .replace(['\'', ' '], "")
            .contains("operator_casing=upper");
        let analyze = explain_type == ExplainType::Analyze;
        self.plan_levels = 0;
        // a query that runs keeps the plan it ran, so that it is planned, and its files are opened, once
        let mut planned = match statement {
            Statement::Select(_) if analyze && dml_cte::split(statement).is_none() => None,
            _ => Some(self.explain_trees(statement, analyze)?.0),
        };
        let rows = if analyze {
            // what the joins gave the scans is known once the statement ran
            pintaildb_core::execution::join_filter::start_recording();
            self.capture_analyzed = true;
            self.analyzed = None;
            let ran = self.execute_statement(statement);
            self.capture_analyzed = false;
            let recorded = pintaildb_core::execution::join_filter::take_recorded();
            ran?;
            // the plan that ran, where the statement planned one; else the one planned to show
            let physical = match (self.analyzed.take(), planned.take()) {
                (Some(analyzed), _) => analyzed,
                (None, Some([_, _, physical])) => physical,
                (None, None) => {
                    let [_, _, physical] = self.explain_trees(statement, analyze)?.0;
                    physical
                }
            };
            // drawing a plan and dropping it recurses for each level
            stack::with_levels(self.plan_levels, || {
                vec![("analyzed_plan", self.draw_analyzed(physical, recorded, format, upper))]
            })
        } else {
            let trees = planned.expect("only what is analyzed is planned later");
            stack::with_levels(self.plan_levels, || self.draw_plans(trees, format, upper))
        };
        let names = vec!["explain_key".to_string(), "explain_value".to_string()];
        let types = vec![LogicalType::VARCHAR, LogicalType::VARCHAR];
        let mut collection = ColumnDataCollection::new(types.clone());
        let mut chunk = pintaildb_common::vector::DataChunk::new(&types);
        for (key, value) in rows {
            chunk.append_row(&[Value::varchar(key), Value::varchar(value)])?;
        }
        collection.append(&chunk);
        Ok(MaterializedQueryResult {
            memory: None,
            names,
            types,
            collection: collection.into(),
        })
    }

    /// The plan EXPLAIN ANALYZE ran, with the filters that joins gave its scans, as `format` has it.
    fn draw_analyzed(
        &mut self,
        mut physical: explain::ExplainNode,
        recorded: Vec<Option<String>>,
        format: &str,
        upper: bool,
    ) -> String {
        explain::add_dynamic_filters(&mut physical, &mut recorded.into_iter());
        // without a FORMAT of its own, EXPLAIN ANALYZE prints the profile as `enable_profiling` would
        let profiling = self.setting_text("enable_profiling").to_ascii_lowercase();
        let shown = if format == "default"
            && matches!(
                profiling.as_str(),
                "json" | "html" | "graphviz" | "mermaid" | "yaml" | "compact"
            ) {
            profiling
        } else {
            format.to_ascii_lowercase()
        };
        match self.analyzed_profile.take() {
            // `EXPLAIN (ANALYZE, FORMAT JSON)`: the profile of the run, as `QueryProfiler::ToJSON` gives it
            Some((root, profiler, time)) if shown == "json" => {
                let sql = self.current_query.clone();
                self.profile_json(&sql, time, &profiler, Vec::new(), root)
            }
            // the other formats render the profiling tree (`RenderProfilingNodeTree`)
            Some((root, _, time)) if matches!(shown.as_str(), "html" | "graphviz" | "mermaid" | "yaml" | "compact") => {
                let tree = explain::profile_tree(root);
                let sql = self.current_query.clone();
                explain::render_with_query(&tree, &shown, upper, Some((time, sql.as_str())))
            }
            Some(..) if shown == "no_output" => String::new(),
            // the text profile: the summary box, then the tree (`RenderQueryTree`)
            Some((_, _, time)) => {
                self.state_profile() + &explain::summary_box(time) + &explain::render(&physical, format, upper)
            }
            None => explain::render(&physical, format, upper),
        }
    }

    /// The plans that `explain_output` asks for, of the logical, the optimized and the physical one.
    fn draw_plans(&self, trees: [explain::ExplainNode; 3], format: &str, upper: bool) -> Vec<(&'static str, String)> {
        let [logical, logical_optimized, physical] = trees.map(|tree| explain::render(&tree, format, upper));
        match self.setting_text("explain_output").to_uppercase().as_str() {
            "ALL" => vec![
                ("logical_plan", logical),
                ("logical_opt", logical_optimized),
                ("physical_plan", physical),
            ],
            "OPTIMIZED_ONLY" => vec![("logical_opt", logical_optimized)],
            _ => vec![("physical_plan", physical)],
        }
    }

    /// Binds the keys of the indexes of the database that could not be bound as its file was opened, where this
    /// connection has what they name. The others stay as they are, for a later statement or connection.
    fn bind_index_keys(&mut self) {
        if !self.db.has_unbound_indexes.load(AtomicOrdering::Relaxed) {
            return;
        }
        let _search_path = pintaildb_core::catalog::SearchPathGuard::set(self.search_path_for(&self.db.name.clone()));
        let catalog = self.catalog();
        let mut left = false;
        for (table, index) in DatabaseInstance::unbound_indexes(&catalog) {
            let mut binder = Binder::with_options(&catalog, self.bind_options());
            binder.session = Some(self.session_values());
            let bound = binder.bind_key_again(&table, &index);
            let bound = bound.and_then(|key| pintaildb_core::execution::alter::bind_index_key(&table, &index, key));
            if let Err(error) = bound {
                left = true;
                if let Some(unbound) = index.unbound_key() {
                    unbound.set_reason(error.to_string());
                }
            }
        }
        // a transaction may not see all of them
        if !left && self.transaction.is_none() {
            self.db.has_unbound_indexes.store(false, AtomicOrdering::Relaxed);
        }
    }

    /// `CheckpointFunction`. In memory there is nothing to write, so only its errors are left.
    fn checkpoint(&mut self, function: &Expr) -> Result<MaterializedQueryResult> {
        let (force, argument) = checkpoint_call(function).expect("checked by the caller");
        let mut target = None;
        if let Some(argument) = argument {
            let database = evaluate_scalar(&bind_constant_expression(&self.catalog(), argument)?)?;
            if database.is_null() {
                return Err(Error::new(ErrorKind::Binder, "Database cannot be NULL"));
            }
            let database = database.try_to_string()?;
            if database.eq_ignore_ascii_case("system") || database.eq_ignore_ascii_case("temp") {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!("Cannot checkpoint database {database}: it does not have storage"),
                ));
            }
            target = self.find_database(&database);
            if target.is_none() {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!("Database \"{database}\" not found"),
                ));
            }
        }
        if let Some(transaction) = &self.transaction {
            if force {
                return Err(Error::new(
                    ErrorKind::Transaction,
                    "Cannot FORCE CHECKPOINT: the current transaction has been started for this database",
                ));
            }
            if transaction.forks.iter().any(|(_, fork)| fork.dirty) {
                return Err(Error::new(
                    ErrorKind::Transaction,
                    "Cannot CHECKPOINT: the current transaction has transaction local changes",
                ));
            }
        }
        let database = target.unwrap_or_else(|| self.db.clone());
        self.check_valid(&database)?;
        if matches!(database.file_access, Some(FileAccess::NotStored(_))) {
            database.write_refusal("CHECKPOINT").map_or(Ok(()), Err)?;
        }
        let abort = self.setting_text("debug_checkpoint_abort").to_lowercase();
        if database.has_unbound_indexes.load(AtomicOrdering::Relaxed) {
            let previous = std::mem::replace(&mut self.db, database.clone());
            let was_routed = self.routed_from.replace(previous.name.clone());
            self.bind_index_keys();
            self.routed_from = was_routed;
            self.db = previous;
            if let Some(reason) = database.checkpoint_refusal() {
                return Err(Error::new(ErrorKind::Catalog, format!("Cannot CHECKPOINT: {reason}")));
            }
        }
        let mut writing = database.statements.write();
        while database.catalog.has_writers() {
            if !force {
                return Err(Error::new(
                    ErrorKind::Transaction,
                    "Cannot CHECKPOINT: there are other write transactions active. Try using FORCE CHECKPOINT to \
                     wait until all active transactions are finished",
                ));
            }
            // they need this lock to finish
            drop(writing);
            std::thread::sleep(std::time::Duration::from_millis(1));
            writing = database.statements.write();
        }
        // one it waited for may have failed
        self.check_valid(&database)?;
        // one that was asked for also puts wrong statistics in the file right, which is no change of its own
        if database.file.is_some()
            && database.file_access.is_none()
            && storage::writer::has_repaired_statistics(&database.catalog)
        {
            database.changed.store(true, AtomicOrdering::SeqCst);
        }
        let result = database.checkpoint_or_invalidate(&abort);
        drop(writing);
        // whatever went wrong, what is on disk can't be vouched for now; only the database that a
        // connection was made to takes everything down with it
        let Err(error) = result else {
            return Ok(Self::success());
        };
        Err(self.checkpoint_failure(&database, error))
    }

    /// `ClientContext::PendingStatementOrPreparedStatement` + `ExecutePendingQueryInternal`. A panic in the engine
    /// fails the statement with an internal error (C++'s `InternalException`), so that what a failed statement
    /// undoes is undone, and its transaction is invalidated, as for any other error.
    fn execute_statement(&mut self, statement: &Statement) -> Result<MaterializedQueryResult> {
        catch_panic(|| self.execute_statement_unguarded(statement))
    }

    fn execute_statement_unguarded(&mut self, statement: &Statement) -> Result<MaterializedQueryResult> {
        // `SELECT * FROM enable_logging(...)` is the CALL it is short for, of the functions that configure
        if let Some(call) = configuring_select(statement) {
            return self.execute_statement(&Statement::Call(Box::new(call)));
        }
        // `ExtensionHelper::AutoLoadExtension` from `Catalog::UnrecognizedConfigurationError`: an httpfs setting loads
        // httpfs, which is compiled in
        #[cfg(feature = "httpfs")]
        if let Statement::SetVariable { name, scope, .. } | Statement::ResetVariable { name, scope } = statement
            && *scope != pintaildb_parser::ast::SetScope::Variable
            && pintaildb_httpfs::SETTINGS
                .iter()
                .any(|setting| setting.name.eq_ignore_ascii_case(name))
        {
            self.load_httpfs()?;
        }
        #[cfg(feature = "azure")]
        if let Statement::SetVariable { name, scope, .. } | Statement::ResetVariable { name, scope } = statement
            && *scope != pintaildb_parser::ast::SetScope::Variable
            && pintaildb_azure::SETTINGS
                .iter()
                .any(|setting| setting.name.eq_ignore_ascii_case(name))
        {
            self.load_azure()?;
        }
        // an iceberg setting loads iceberg, which is compiled in
        #[cfg(feature = "iceberg")]
        if let Statement::SetVariable { name, scope, .. } | Statement::ResetVariable { name, scope } = statement
            && *scope != pintaildb_parser::ast::SetScope::Variable
            && pintaildb_iceberg::SETTINGS
                .iter()
                .any(|setting| setting.name.eq_ignore_ascii_case(name))
        {
            self.load_iceberg()?;
        }
        // `DebugDeltaOnlyVariantEncodingEnabledSetting::SetGlobal` and `ResetGlobal`
        if let Statement::SetVariable { name, scope, .. } | Statement::ResetVariable { name, scope } = statement
            && *scope != pintaildb_parser::ast::SetScope::Variable
            && [
                "debug_delta_only_variant_encoding_enabled",
                "__delta_only_variant_encoding_enabled",
            ]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "This setting is not adjustable by a user",
            ));
        }
        match statement {
            Statement::Export { database, info } => return self.export_database(database, info),
            // statistics here are made when they are needed, and in-memory tables have nothing to
            // compact, so this only says whether there is such a table
            Statement::Vacuum { table, columns, .. } => {
                if let Some(table) = table
                    && let pintaildb_parser::ast::TableRefKind::BaseTable { name, .. } = &table.kind
                {
                    let schema = pintaildb_core::planner::binder::schema_of(name)?;
                    let table = match self.catalog().get_entry(schema.as_deref(), None, &name.name)? {
                        pintaildb_core::catalog::TableOrView::View(_) => {
                            return Err(Error::new(ErrorKind::Binder, "Can only vacuum or analyze base tables"));
                        }
                        pintaildb_core::catalog::TableOrView::Table(table) => table,
                    };
                    // `Binder::BindVacuumTable`
                    let mut seen = std::collections::HashSet::new();
                    for column in columns {
                        if !seen.insert(column.to_lowercase()) {
                            return Err(Error::new(
                                ErrorKind::Binder,
                                "cannot vacuum or analyze the same column twice, i.e., there is a duplicate entry \
                                 in the list of column names",
                            ));
                        }
                        if table.is_generated(column) {
                            return Err(Error::new(
                                ErrorKind::Binder,
                                format!(
                                    "cannot vacuum or analyze generated column \"{column}\" - specify non-generated \
                                     columns to vacuum or analyze"
                                ),
                            ));
                        }
                        if !table.columns.iter().any(|c| c.name.eq_ignore_ascii_case(column)) {
                            return Err(Error::new(
                                ErrorKind::Binder,
                                format!("Column with name \"{column}\" does not exist"),
                            ));
                        }
                    }
                    // `PhysicalVacuum`: the distinct statistics of the columns, from all of their rows; none named
                    // is all of them
                    let chosen: Vec<usize> = if columns.is_empty() {
                        (0..table.columns.len()).collect()
                    } else {
                        columns
                            .iter()
                            .filter_map(|name| table.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)))
                            .collect()
                    };
                    for column in chosen {
                        if let Some(state) =
                            pintaildb_core::optimizer::distinct_statistics::analyze_column(&table, column)?
                        {
                            table.set_analyzed(column, state);
                        }
                    }
                }
                return Ok(Self::success());
            }
            Statement::SetVariable { name, value, scope, .. }
                if *scope == pintaildb_parser::ast::SetScope::Variable =>
            {
                // a query, because the value can be a subquery
                let query = pintaildb_parser::parse_ast(&format!("SELECT {value}"))?.remove(0);
                let result = self.execute_statement(&query)?;
                // `PhysicalSetVariable::Sink`
                if result.row_count() > 1 {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "PhysicalSetVariable can only handle a single value",
                    ));
                }
                let value = if result.row_count() == 0 {
                    Value::sql_null()
                } else {
                    result.value(0, 0)
                };
                self.variables.insert(name.to_lowercase(), value);
                return Ok(Self::success());
            }
            Statement::ResetVariable { name, scope } if *scope == pintaildb_parser::ast::SetScope::Variable => {
                self.variables.remove(&name.to_lowercase());
                return Ok(Self::success());
            }
            // `SchemaSetting` / `SearchPathSetting`, and USE, which is SET schema
            Statement::SetVariable { name, value, scope, .. }
                if name.eq_ignore_ascii_case("schema") || name.eq_ignore_ascii_case("search_path") =>
            {
                // `PhysicalSet::GetDataInternal`: both are settings of the session only
                if *scope == pintaildb_parser::ast::SetScope::Global {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!("option {} cannot be set globally", name.to_lowercase()),
                    ));
                }
                // the value can read the session, as `current_setting('search_path')` does
                let catalog = self.catalog();
                let mut binder = Binder::with_options(&catalog, self.bind_options());
                binder.session = Some(self.session_values());
                let target = evaluate_scalar(&binder.bind_value_expression(value)?)?.try_to_string()?;
                self.set_search_path(name, &target)?;
                return Ok(Self::success());
            }
            Statement::ResetVariable { name, scope }
                if name.eq_ignore_ascii_case("schema") || name.eq_ignore_ascii_case("search_path") =>
            {
                // `PhysicalReset::GetDataInternal`
                if *scope == pintaildb_parser::ast::SetScope::Global {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        format!("option \"{}\" cannot be reset globally", name.to_lowercase()),
                    ));
                }
                // `CatalogSearchPath::Reset`
                self.search_path.clear();
                // the default database, or with it detached one that remains
                let remaining = self.home.attached.read().values().next().cloned();
                self.db = match remaining {
                    Some(remaining) if self.home.is_detached() => remaining,
                    _ => self.home.clone(),
                };
                return Ok(Self::success());
            }
            Statement::Attach(info) if info.external_resource.is_some() => {
                self.attach_to_external_resource(info)?;
                return Ok(Self::success());
            }
            Statement::Attach(info) => {
                let name = self.attach(info)?;
                if statement_type::has_option(info, "skip_damaged_rows") {
                    return self.skipped_rows(&name);
                }
                if statement_type::has_option(info, storage::unverified::OPTION) {
                    return self.unverified_blocks(&name);
                }
                return Ok(Self::success());
            }
            Statement::Detach { name, if_exists } => {
                self.detach(name, *if_exists)?;
                // `DetachDatabase`: the resource the database owned goes with it, once it is detached
                if let Some(deleter) = self.home.external_resources.take_attachment(name).and_then(|a| a.owned) {
                    deleter.delete(&self.home, Some(&self.log_target))?;
                }
                return Ok(Self::success());
            }
            Statement::ExternalResource(statement) => {
                self.external_resource_statement(statement)?;
                return Ok(Self::success());
            }
            Statement::SetVariable {
                name,
                value,
                scope,
                pragma,
            } => {
                self.check_credential_setting(name)?;
                // `TransformPragma`: a setting set with PRAGMA warns that it is deprecated
                if *pragma {
                    self.log(
                        "",
                        pintaildb_core::logging::LogLevel::Warning,
                        &format!(
                            "Using \"PRAGMA {name}=...\" to set a setting is deprecated and will be removed in a future \
                             release, use \"SET {name}=...\" instead."
                        ),
                    )?;
                }
                // `Binder::Bind(SetVariableStatement)` + `PhysicalSet`; the value binds with a
                // `ConstantBinder`, where a name that is no SQL value function is refused
                if pintaildb_core::planner::binder::has_subquery(value) {
                    return Err(Error::new(ErrorKind::Binder, "SET value cannot contain subqueries"));
                }
                // the value can read the session, as `current_setting('extra_http_headers')` does
                let catalog = self.catalog();
                let mut binder = Binder::new(&catalog);
                binder.session = Some(self.session_values());
                let bound = binder.bind_value_expression(value).map_err(|error| {
                    if error
                        .message
                        .contains("was not found because the FROM clause is missing")
                    {
                        Error::new(ErrorKind::Binder, "SET value cannot contain column names")
                    } else {
                        error
                    }
                })?;
                let value = evaluate_scalar(&bound)?;
                self.check_proxy_setting(name, &value)?;
                if name.eq_ignore_ascii_case("current_transaction_invalidation_policy")
                    && let Some(transaction) = &mut self.transaction
                {
                    transaction.invalidation_policy = value.try_to_string()?.to_uppercase();
                }
                // `ForceMbedtlsUnsafeSetting::SetGlobal`: without httpfs, nothing else writes an encrypted database
                if (name.eq_ignore_ascii_case("force_mbedtls_unsafe")
                    || name.eq_ignore_ascii_case("debug_force_mbedtls_unsafe"))
                    && !value.is_null()
                    && value.try_to_string()? == "false"
                    && self.writable_encrypted_database()
                    && !self.autoload_httpfs()?
                {
                    return Err(Error::new(
                        ErrorKind::InvalidConfiguration,
                        "Failed to autoload HTTPFS. Cannot disable MbedTLS, HTTPFS extension is required to write \
                         encrypted databases.",
                    ));
                }
                // `ForceVariantShredding::SetGlobal` (`UnboundType::TryParseAndDefaultBind`): a type it can parse, nested
                // in LISTs and STRUCTs only
                if (name.eq_ignore_ascii_case("force_variant_shredding")
                    || name.eq_ignore_ascii_case("debug_force_variant_shredding"))
                    && let Some(text) = (!value.is_null()).then(|| value.try_to_string()).transpose()?
                    && !text.is_empty()
                {
                    let ty = pintaildb_core::planner::binder::Binder::new(&self.catalog())
                        .type_from_name(&text)
                        .map_err(|_| {
                            Error::new(ErrorKind::InvalidInput, format!("Could not parse type string '{text}'"))
                        })?;
                    check_shredding_type(&ty)?;
                }
                // `ProfilingOutputSetting::SetLocal`: a file of the format the profile is in, or text
                if name.eq_ignore_ascii_case("profiling_output") {
                    let output = value.try_to_string()?;
                    let format = match self.setting_text("enable_profiling").to_lowercase() {
                        text if text.is_empty() || text == "null" => "query_tree".to_string(),
                        text => text,
                    };
                    if !output.is_empty() && format != "no_output" {
                        let file_type = file_extension(&output);
                        if file_type != "txt" && check_print_format(&file_type).is_err() {
                            return Err(Error::new(
                                ErrorKind::Parser,
                                format!("Invalid output file type: {file_type}"),
                            ));
                        }
                        if file_type != format && file_type != "txt" {
                            return Err(Error::new(
                                ErrorKind::Parser,
                                format!(
                                    "Profiler file type ({output}) must either have the same file extension as the \
                                     profiling output type ({format}), or be a '.txt' file. Set \"enable_profiling = \
                                     '{file_type}'\" first."
                                ),
                            ));
                        }
                    }
                }
                // `TextTreeRenderer::Configure`: the values of the settings the text renderer knows
                if name.eq_ignore_ascii_case("profiling_renderer_settings")
                    && let pintaildb_common::value::ValueData::List(entries) = value.data()
                {
                    for entry in entries {
                        let pintaildb_common::value::ValueData::Struct(pair) = entry.data() else {
                            continue;
                        };
                        let (Some(key), Some(setting)) = (pair.first(), pair.get(1)) else {
                            continue;
                        };
                        let key = key.try_to_string()?.to_lowercase();
                        let text = setting.try_to_string()?;
                        let invalid = |message: String| Err(Error::new(ErrorKind::InvalidInput, message));
                        match key.as_str() {
                            "thousand_separator" if text.len() > 1 => {
                                return invalid(format!(
                                    "Renderer setting \"{key}\" must be a single character, got \"{text}\""
                                ));
                            }
                            "decimal_separator" if text.len() != 1 => {
                                return invalid(format!(
                                    "Renderer setting \"{key}\" must be a single character, got \"{text}\""
                                ));
                            }
                            "operator_casing" => {
                                let casing = text.to_lowercase();
                                if casing != "upper" && casing != "title" {
                                    return invalid(format!(
                                        "Renderer setting \"{key}\" must be either 'title' or 'upper', got \"{casing}\""
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let profiling_output = self.setting_text("profiling_output");
                let mut global = self.home.settings.write();
                if let Some(setting) = logging::is_logging_setting(name) {
                    // checked as for any setting, and then given to the log manager
                    let (mut checked, mut session) = (global.clone(), self.settings.clone());
                    settings::set_variable(name, *scope, &value, &mut checked, &mut session)?;
                    let value = settings::current_value(setting, &checked, &session).unwrap_or_else(Value::sql_null);
                    drop(global);
                    self.set_logging_setting(setting, &value)?;
                    return Ok(Self::success());
                }
                // `EnableProfilingSetting::SetLocal`: a format the profiler knows, and profiling on
                if name.eq_ignore_ascii_case("enable_profiling") {
                    let given = value.try_to_string()?;
                    let format = given.to_lowercase();
                    check_print_format(&given)?;
                    // the file the profile goes to has to be of its format, or text
                    if format != "no_output" && !profiling_output.is_empty() {
                        let output = &profiling_output;
                        let file_type = file_extension(output);
                        if file_type != format && file_type != "txt" {
                            return Err(Error::new(
                                ErrorKind::Parser,
                                format!(
                                    "Profiler file type ({output}) must either have the same file extension as the \
                                     profiling output type ({format}), or be a '.txt' file. Set 'profiling_output' to \
                                     a '{format}' file or run \"RESET profiling_output\" first."
                                ),
                            ));
                        }
                    }
                    settings::set_variable(name, *scope, &Value::varchar(format), &mut global, &mut self.settings)?;
                    self.profiling = true;
                    return Ok(Self::success());
                }
                // `ProfilingModeSetting::SetLocal`: deprecated, any mode turns profiling on
                if name.eq_ignore_ascii_case("profiling_mode") && !value.is_null() {
                    settings::set_variable(name, *scope, &value, &mut global, &mut self.settings)?;
                    self.profiling = true;
                    return Ok(Self::success());
                }
                let turning_off_access = name.eq_ignore_ascii_case("enable_external_access")
                    && settings::external_access_enabled(&global, &self.settings);
                // what the secret manager read when it started stays, once the value is known to be valid
                if let Err(error) = self.check_secret_setting_change(name) {
                    let (mut checked, mut session) = (global.clone(), self.settings.clone());
                    settings::set_variable(name, *scope, &value, &mut checked, &mut session)?;
                    return Err(error);
                }
                let deprecated = settings::find_setting(name)
                    .filter(|(_, setting)| setting.is_deprecated)
                    .map(|(_, setting)| setting.name);
                let warning =
                    |name: &str| format!("The '{name}' setting is deprecated and will be removed in a future release.");
                if let Err(error) = settings::set_variable(name, *scope, &value, &mut global, &mut self.settings) {
                    // a valid value of a deprecated setting pintail does not honor yet: C++ warns before it applies it
                    if let Some(name) = deprecated
                        && error.kind == ErrorKind::NotImplemented
                        && error.message.contains(&format!("the {name} setting"))
                    {
                        drop(global);
                        self.log("", pintaildb_core::logging::LogLevel::Warning, &warning(name))?;
                    }
                    return Err(error);
                }
                // `MaxMemorySetting::SetGlobal`: `SetMemoryLimit` of the instance's pool, with the bytes as given (the
                // setting keeps them as shown, rounded)
                if settings::find_setting(name).is_some_and(|(_, setting)| setting.name == "max_memory")
                    && !value.is_null()
                {
                    let bytes = settings::max_memory_bytes(&value)?;
                    self.home
                        .buffer_pool
                        .set_limit(usize::try_from(bytes).unwrap_or(usize::MAX));
                }
                // `EnableExternalAccessSetting::OnSet`: the databases attached so far stay reachable
                if turning_off_access && !settings::external_access_enabled(&global, &self.settings) {
                    let mut databases = vec![self.home.clone()];
                    databases.extend(self.home.attached.read().values().cloned());
                    for database in databases {
                        let Some(file) = &database.file else { continue };
                        let path = file.path.display().to_string();
                        for suffix in ["", ".wal", ".wal.checkpoint", ".wal.recovery"] {
                            settings::add_allowed_path(&format!("{path}{suffix}"), &mut global);
                        }
                    }
                }
                drop(global);
                // `SettingCallbackInfo::WarnDeprecated`, once the value is known to be valid
                if let Some(name) = deprecated {
                    self.log("", pintaildb_core::logging::LogLevel::Warning, &warning(name))?;
                }
                return Ok(Self::success());
            }
            Statement::ResetVariable { name, .. } if name.eq_ignore_ascii_case("enable_profiling") => {
                self.profiling = false;
                let mut global = self.home.settings.write();
                settings::reset_variable(
                    name,
                    pintaildb_parser::ast::SetScope::Local,
                    &mut global,
                    &mut self.settings,
                )?;
                return Ok(Self::success());
            }
            Statement::ResetVariable { name, scope } => {
                let mut global = self.home.settings.write();
                if let Some(setting) = logging::is_logging_setting(name) {
                    let (mut checked, mut session) = (global.clone(), self.settings.clone());
                    settings::reset_variable(name, *scope, &mut checked, &mut session)?;
                    drop(global);
                    self.reset_logging_setting(setting)?;
                    return Ok(Self::success());
                }
                self.check_secret_setting_change(name)?;
                settings::reset_variable(name, *scope, &mut global, &mut self.settings)?;
                return Ok(Self::success());
            }
            // `PRAGMA tpch(n)` / `PRAGMA tpcds(n)` run query n of the benchmark
            Statement::Pragma(PragmaInfo {
                parameters,
                named_parameters,
                ..
            }) if let Some(benchmark) = tpc::query_pragma(statement) => {
                return self.run_query_pragma(benchmark, parameters, named_parameters);
            }
            // a pragma function an extension registered (`PragmaFunction::PragmaCall`)
            Statement::Pragma(PragmaInfo {
                name,
                parameters,
                named_parameters,
            }) if let Some(pragma) = self.home.user_functions.pragma(name) => {
                // as the statement of a prepared statement, which holds the locks of the database already
                return self.run_user_pragma(&pragma, parameters, named_parameters, true);
            }
            Statement::Pragma(PragmaInfo {
                name,
                parameters,
                named_parameters,
            }) => {
                // `lock_configuration`: the PRAGMAs that change the configuration are refused, no-ops too
                if parameters.is_empty() && CONFIGURING_PRAGMAS.iter().any(|p| p.eq_ignore_ascii_case(name)) {
                    settings::check_lock(&name.to_lowercase(), &self.home.settings.read(), &self.settings)?;
                }
                if parameters.is_empty()
                    && named_parameters.is_empty()
                    && NO_OP_PRAGMAS.iter().any(|p| p.eq_ignore_ascii_case(name))
                {
                    // `WarnDeprecatedPragma`
                    let lower = name.to_lowercase();
                    if DEPRECATED_PRAGMAS.contains(&lower.as_str()) {
                        self.log(
                            "",
                            pintaildb_core::logging::LogLevel::Warning,
                            &format!(
                                "The '{lower}' pragma no longer has any effect; it is deprecated and will be removed \
                                 in a future release."
                            ),
                        )?;
                    }
                    return Ok(Self::success());
                }
                let lower = name.to_lowercase();
                // `PragmaEnableProfilingStatement` and `PragmaDisableProfiling`
                if parameters.is_empty() && matches!(lower.as_str(), "enable_profiling" | "enable_profile") {
                    let format = match self.setting_text("enable_profiling") {
                        format if format.is_empty() => "query_tree".to_string(),
                        format => format,
                    };
                    let query = pintaildb_parser::parse_ast(&format!("SET enable_profiling = '{format}'"))?.remove(0);
                    return self.execute_statement(&query);
                }
                if parameters.is_empty() && matches!(lower.as_str(), "disable_profiling" | "disable_profile") {
                    self.profiling = false;
                    return Ok(Self::success());
                }
                // (with its parameter it doesn't come here)
                if lower == "import_database" {
                    return Err(Error::new(
                        ErrorKind::Binder,
                        "No function matches the given name and argument types 'import_database'",
                    ));
                }
                // `ExecuteJsonSerializedSqlPragmaFunction`: the statement of the document, run
                if lower == "json_execute_serialized_sql"
                    && let [serialized] = parameters.as_slice()
                {
                    let value = match &serialized.kind {
                        pintaildb_parser::ast::ExprKind::Constant(literal)
                            if literal.kind == pintaildb_parser::ast::LiteralKind::Null =>
                        {
                            pintaildb_common::value::Value::null(LogicalType::VARCHAR)
                        }
                        pintaildb_parser::ast::ExprKind::Constant(literal) => {
                            pintaildb_common::value::Value::varchar(literal.text.clone())
                        }
                        _ => pintaildb_common::value::Value::varchar(serialized.to_string()),
                    };
                    let select = pintaildb_core::function::json_serialize::execute_serialized_statement(&value, true)?;
                    return self.execute_statement(&Statement::Select(select));
                }
                if parameters.is_empty() && lower.ends_with("_checkpoint_on_shutdown") {
                    let enable = lower == "enable_checkpoint_on_shutdown";
                    self.db.checkpoint_on_shutdown.store(enable, AtomicOrdering::SeqCst);
                    for database in self.home.attached.read().values() {
                        database.checkpoint_on_shutdown.store(enable, AtomicOrdering::SeqCst);
                    }
                    return Ok(Self::success());
                }
                let sql = match (lower.as_str(), parameters.as_slice()) {
                    ("enable_optimizer", []) => Some("SET enable_optimizer = true".to_string()),
                    ("disable_optimizer", []) => Some("SET enable_optimizer = false".to_string()),
                    // `PragmaEnableProgressBar` and the rest: settings, under `lock_configuration` like a SET
                    ("enable_progress_bar", []) => Some("SET enable_progress_bar = true".to_string()),
                    ("disable_progress_bar", []) => Some("SET enable_progress_bar = false".to_string()),
                    ("enable_print_progress_bar", []) => Some("SET enable_progress_bar_print = true".to_string()),
                    ("disable_print_progress_bar", []) => Some("SET enable_progress_bar_print = false".to_string()),
                    ("show_tables", []) => Some("SHOW TABLES".to_string()),
                    ("show_tables_expanded", []) => Some("SHOW ALL TABLES".to_string()),
                    ("show_databases" | "database_list", []) => Some("SELECT * FROM pintaildb_databases()".to_string()),
                    // `PragmaCollations`
                    ("collations", []) => Some("SELECT * FROM pragma_collations() ORDER BY 1".to_string()),
                    ("table_info" | "show" | "storage_info", [table]) => {
                        Some(format!("SELECT * FROM pragma_{lower}({})", pragma_argument(table)))
                    }
                    ("version" | "platform" | "database_size" | "metadata_info" | "user_agent", []) => {
                        Some(format!("SELECT * FROM pragma_{lower}()"))
                    }
                    // `PragmaFunctionsQuery`
                    ("functions", []) => Some(
                        "SELECT function_name AS name, upper(function_type) AS type, parameter_types AS parameters, \
                         varargs, return_type, has_side_effects AS side_effects FROM pintaildb_functions() \
                         WHERE function_type IN ('scalar', 'aggregate') ORDER BY 1"
                            .to_string(),
                    ),
                    _ => None,
                };
                if let Some(sql) = sql {
                    let query = pintaildb_parser::parse_ast(&sql)?.remove(0);
                    // `PRAGMA table_info('db.t')` runs in the database it names
                    if let Some((database, routed)) = self.route_to_database(&query)? {
                        let previous = std::mem::replace(&mut self.db, database);
                        let result = self.execute_statement(&routed);
                        self.db = previous;
                        return result;
                    }
                    return self.execute_statement(&query);
                }
                // `Binder::BindPragma`: a name no pragma function has
                if let Some(error) = unknown_pragma(name) {
                    return Err(error);
                }
                // `FunctionBinder::BindPragmaFunction`: a pragma called with the wrong arguments
                let arity = match lower.as_str() {
                    "table_info" | "storage_info" | "show" | "import_database" => Some(1),
                    "copy_database" => Some(2),
                    "metadata_info" | "json_execute_serialized_sql" | "add_parquet_key" | "tpch" | "tpcds" => None,
                    _ => Some(0),
                };
                if arity.is_some_and(|arity| arity != parameters.len()) {
                    return Err(Error::new(
                        ErrorKind::Binder,
                        format!("No function matches the given name and argument types '{lower}'"),
                    ));
                }
                return Err(pintaildb_core::unported(format!("PRAGMA {name}")));
            }
            Statement::Explain {
                statement,
                explain_type,
                format,
            } => {
                let Statement::Execute { name, values } = &**statement else {
                    return self.explain(statement, *explain_type, format);
                };
                if *explain_type == ExplainType::Sql {
                    // `Binder::Bind(ExplainStatement &)`: EXECUTE is not one of the statements
                    return self.explain_sql(statement);
                }
                let (prepared, values, typed) = self.bound_execute(name, values)?;
                let parameters = ParameterValues {
                    values: Some(values),
                    typed,
                    ..ParameterValues::default()
                };
                let saved = self.parameters.replace(Arc::new(parameters));
                let result = self.explain(&prepared.statement, *explain_type, format);
                self.parameters = saved;
                return result;
            }
            Statement::Alter(info) if matches!(&info.kind, AlterKind::SetComment { entry_type, .. } if *entry_type == "INDEX") =>
            {
                return self.comment_on_index(info);
            }
            Statement::Alter(info) if self.comments_outside_tables(info)? => {
                return self.comment_on_entry(info);
            }
            // `ALTER SEQUENCE ... OWNED BY` (`ChangeOwnershipInfo`)
            Statement::Alter(info) if matches!(info.kind, AlterKind::ChangeOwnership { .. }) => {
                let AlterKind::ChangeOwnership { owner_name, .. } = &info.kind else {
                    unreachable!("matched above")
                };
                let catalog = self.catalog();
                let schema = match entry_schema(&catalog, "SEQUENCE", &info.name) {
                    Some(schema) => schema,
                    None => catalog.schema_for(schema_of(&info.name)?.as_deref())?,
                };
                if schema.get_sequence(&info.name.name).is_none() {
                    if info.if_exists {
                        return Ok(Self::success());
                    }
                    return Err(pintaildb_core::catalog::missing_entry("Sequence", &info.name.name));
                }
                schema.alter_ownership(&info.name.name, owner_name)?;
                return Ok(Self::success());
            }
            Statement::Alter(info) => {
                self.check_trigger_alter(info)?;
                let catalog = self.catalog();
                // the views that read an entry keep it from changing, but for these
                let keeps_reads = matches!(
                    info.kind,
                    AlterKind::AddColumn { .. }
                        | AlterKind::SetDefault { .. }
                        | AlterKind::SetComment { .. }
                        | AlterKind::SetColumnComment { .. }
                );
                if !keeps_reads
                    && let Ok(schema) = catalog.schema_with_entry(schema_of(&info.name)?.as_deref(), &info.name.name)
                    && schema.get_entry(&info.name.name).is_some()
                {
                    check_alter_dependents(&catalog, &schema.ident(), &info.name.name)?;
                }
                let mut binder = Binder::with_options(&catalog, self.bind_options());
                binder.session = Some(self.session_values());
                let alter = binder.bind_alter(info)?;
                execute_alter(alter)?;
                self.alter_triggers(info);
                return Ok(Self::success());
            }
            Statement::Call(function) if checkpoint_call(function).is_some() => {
                return self.checkpoint(function);
            }
            // the `tpch` and `tpcds` extensions, compiled in: `CALL dbgen(...)` / `CALL dsdgen(...)` create
            // the benchmark's tables and fill them
            Statement::Call(function) if let Some(benchmark) = tpc::generator_call(function) => {
                return self.run_generator(benchmark, function);
            }
            // `lock_configuration`: what changes the configuration is refused before it runs
            Statement::Call(function)
                if matches!(&function.kind, ExprKind::Function(call) if CONFIGURING_CALLS
                    .iter()
                    .any(|name| call.name.name.eq_ignore_ascii_case(name))) =>
            {
                let ExprKind::Function(call) = &function.kind else {
                    unreachable!("matched above")
                };
                let name = call.name.name.to_lowercase();
                settings::check_lock(&name, &self.home.settings.read(), &self.settings)?;
                if logging::logging_call(function).is_some() {
                    return self.run_logging_call(function);
                }
                if name == "enable_profiling" || name == "disable_profiling" {
                    return self.profiling_call(&name, call);
                }
                return Err(pintaildb_core::unported(format!("the table function {name}")));
            }
            Statement::Call(function) if logging::logging_call(function).is_some() => {
                return self.run_logging_call(function);
            }
            Statement::Prepare { name, statement } => {
                let prepared = self.prepare_statement((**statement).clone())?;
                self.prepared_statements.insert(name.to_lowercase(), prepared);
                return Ok(Self::success());
            }
            Statement::Execute { name, values } => {
                let (prepared, bound, typed) = self.bound_execute(name, values)?;
                return self.execute_with(&prepared, bound, typed);
            }
            // ICU is compiled in, and loading it gives the database its time zone and calendar (`LoadInternal`)
            Statement::Load(info)
                if matches!(
                    info.load_type,
                    pintaildb_parser::ast::LoadType::Load | pintaildb_parser::ast::LoadType::Install
                ) && info.filename.eq_ignore_ascii_case("icu") =>
            {
                if info.load_type == pintaildb_parser::ast::LoadType::Load {
                    self.load_icu()?;
                }
                return Ok(Self::success());
            }
            // httpfs is compiled in; loading it adds its settings
            #[cfg(feature = "httpfs")]
            Statement::Load(info)
                if matches!(
                    info.load_type,
                    pintaildb_parser::ast::LoadType::Load | pintaildb_parser::ast::LoadType::Install
                ) && info.filename.eq_ignore_ascii_case("httpfs") =>
            {
                if info.load_type == pintaildb_parser::ast::LoadType::Load {
                    self.load_httpfs()?;
                }
                return Ok(Self::success());
            }
            // aws is compiled in; loading it adds its settings and its default secrets
            #[cfg(feature = "aws")]
            Statement::Load(info)
                if matches!(
                    info.load_type,
                    pintaildb_parser::ast::LoadType::Load | pintaildb_parser::ast::LoadType::Install
                ) && info.filename.eq_ignore_ascii_case("aws") =>
            {
                if info.load_type == pintaildb_parser::ast::LoadType::Load {
                    self.load_aws()?;
                }
                return Ok(Self::success());
            }
            // azure is compiled in; loading it adds its settings
            #[cfg(feature = "azure")]
            Statement::Load(info)
                if matches!(
                    info.load_type,
                    pintaildb_parser::ast::LoadType::Load | pintaildb_parser::ast::LoadType::Install
                ) && info.filename.eq_ignore_ascii_case("azure") =>
            {
                if info.load_type == pintaildb_parser::ast::LoadType::Load {
                    self.load_azure()?;
                }
                return Ok(Self::success());
            }
            // iceberg is compiled in; loading it adds its settings
            #[cfg(feature = "iceberg")]
            Statement::Load(info)
                if matches!(
                    info.load_type,
                    pintaildb_parser::ast::LoadType::Load | pintaildb_parser::ast::LoadType::Install
                ) && info.filename.eq_ignore_ascii_case("iceberg") =>
            {
                if info.load_type == pintaildb_parser::ast::LoadType::Load {
                    self.load_iceberg()?;
                }
                return Ok(Self::success());
            }
            // what is compiled in needs no loading
            Statement::Load(info)
                if matches!(
                    info.load_type,
                    pintaildb_parser::ast::LoadType::Load | pintaildb_parser::ast::LoadType::Install
                ) && ["parquet", "json"]
                    .iter()
                    .chain(if pintaildb_common::platform::TPC {
                        &["tpch", "tpcds"][..]
                    } else {
                        &[]
                    })
                    .chain(cfg!(feature = "excel").then_some(&"excel"))
                    .chain(cfg!(feature = "encodings").then_some(&"encodings"))
                    .chain(cfg!(feature = "inet").then_some(&"inet"))
                    .chain(cfg!(feature = "avro").then_some(&"avro"))
                    .chain(cfg!(feature = "fts").then_some(&"fts"))
                    .chain(if cfg!(feature = "sqlite") {
                        &["sqlite", "sqlite_scanner", "sqlite3"][..]
                    } else {
                        &[]
                    })
                    .any(|name| info.filename.eq_ignore_ascii_case(name)) =>
            {
                return Ok(Self::success());
            }
            // with external access off, nothing can be loaded, and installing writes outside of what
            // is allowed (`ExtensionHelper::TryInitialLoad`, `ExtensionHelper::InstallExtension`)
            Statement::Load(info)
                if let Some(access) = self.file_access()
                    && matches!(
                        info.load_type,
                        pintaildb_parser::ast::LoadType::Load
                            | pintaildb_parser::ast::LoadType::Install
                            | pintaildb_parser::ast::LoadType::ForceInstall
                    ) =>
            {
                if info.load_type == pintaildb_parser::ast::LoadType::Load {
                    return Err(Error::new(
                        ErrorKind::Permission,
                        "Loading external extensions is disabled through configuration",
                    ));
                }
                let directory = match self.setting_text("extension_directory") {
                    directory if directory.is_empty() => "~/.pintaildb/extensions".to_string(),
                    directory => directory,
                };
                access.check(&pintaildb_core::execution::file_system::expand_path(&directory), true)?;
                return Err(pintaildb_core::unported("INSTALL statements"));
            }
            // a path that is not an extension file (`ExtensionHelper::TryInitialLoad`)
            Statement::Load(info)
                if info.load_type == pintaildb_parser::ast::LoadType::Load
                    && is_full_path(&info.filename)
                    && !info.filename.ends_with(pintaildb_ext_host::FILE_SUFFIX) =>
            {
                return Err(Error::new(
                    ErrorKind::Permission,
                    format!(
                        "PintailDB extensions are files ending with '{suffix}', loading different files is not \
                         possible, error while loading from '{}', consider 'INSTALL <path>; LOAD <name>;'",
                        pintaildb_core::execution::file_system::expand_path(&info.filename),
                        suffix = pintaildb_ext_host::FILE_SUFFIX,
                    ),
                ));
            }
            // an extension file: `LOAD 'path/to/name.pintaildb_extension'`
            Statement::Load(info)
                if info.load_type == pintaildb_parser::ast::LoadType::Load && is_extension_path(&info.filename) =>
            {
                self.load_extension_file(&info.filename)?;
                return Ok(Self::success());
            }
            // a name that is neither built in nor installed: installing is not ported (item 49d), so none is
            Statement::Load(info)
                if info.load_type == pintaildb_parser::ast::LoadType::Load && !is_full_path(&info.filename) =>
            {
                let (mut message, exact) = pintaildb_core::planner::binder::extension_suggestions(&info.filename);
                if exact {
                    message.push_str(&format!("\nInstall it first using \"INSTALL {}\".", info.filename));
                }
                let error = Error::new(
                    ErrorKind::Io,
                    format!("Extension \"{}\" not found.\n{message}", info.filename),
                );
                // `ExtensionActiveLoad::LoadFail`
                self.log(
                    "",
                    pintaildb_core::logging::LogLevel::Info,
                    &format!("Failed to load extension {}: {}", info.filename, error.message),
                )?;
                return Err(error);
            }
            Statement::CopyDatabase { from, to, schema_only } => {
                return self.copy_database(from, to, *schema_only);
            }
            Statement::Deallocate(name) => {
                self.prepared_statements.remove(&name.to_lowercase());
                return Ok(Self::success());
            }
            Statement::Create(info) if matches!(info.kind, CreateKind::Macro { .. }) => {
                self.create_macro(info)?;
                return Ok(Self::success());
            }
            Statement::Create(info) if matches!(info.kind, CreateKind::Sequence { .. }) => {
                self.create_sequence(info)?;
                return Ok(Self::success());
            }
            Statement::Create(info) if matches!(info.kind, CreateKind::Index { .. }) => {
                let catalog = self.catalog();
                let mut binder = Binder::new(&catalog);
                // what the key calls is looked up along the search path of the connection
                binder.session = Some(self.session_values());
                if let Some((table, index)) = binder.bind_create_index(info)? {
                    execute_create_index(&table, index)?;
                }
                return Ok(Self::success());
            }
            Statement::Create(info) if matches!(info.kind, CreateKind::Type(_)) => {
                self.create_type(info)?;
                return Ok(Self::success());
            }
            Statement::Create(info) if matches!(info.kind, CreateKind::Trigger { .. }) => {
                self.create_trigger(info)?;
                return Ok(Self::success());
            }
            Statement::Create(info) if matches!(info.kind, CreateKind::View { .. }) => {
                self.create_view(info)?;
                return Ok(Self::success());
            }
            Statement::Create(info) => {
                let CreateKind::Schema { options } = &info.kind else {
                    return Err(pintaildb_core::unported(create_kind_name(&info.kind)));
                };
                if info.temporary {
                    return Err(Error::new(ErrorKind::Binder, "Temporary schemas are not supported"));
                }
                if !options.is_empty() {
                    return Err(Error::new(
                        ErrorKind::Catalog,
                        "WITH clause is not supported for schemas in a pintaildb catalog",
                    ));
                }
                // `Binder::ResolveCatalog`: the qualification of the new schema is its catalog, or the
                // schemas it is nested in, or both
                let qualification = &info.name.qualification;
                if let Some(first) = qualification.first() {
                    // `PhysicalCreateSchema` and `CatalogSet::CreateEntry`
                    if first.eq_ignore_ascii_case("system") {
                        return Err(Error::new(ErrorKind::Binder, "Cannot create schema in system catalog"));
                    }
                    if first.eq_ignore_ascii_case(TEMP_SCHEMA) {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "Cannot create non-temporary entry \"{}\" in temporary catalog",
                                info.name.name
                            ),
                        ));
                    }
                }
                let catalog = self.catalog();
                let is_schema = |name: &str| catalog.get_schema(name).is_some();
                let mut path = qualification.clone();
                match qualification.as_slice() {
                    [] => {}
                    [first] if is_schema(first) => {}
                    [first, ..] if catalog_qualifier_only(&qualification[..1]) => {
                        path.remove(0);
                    }
                    // a schema of an attached database is created there
                    [first, ..]
                        if !first.eq_ignore_ascii_case(&self.db.name)
                            && let Some(database) = self.find_database(first) =>
                    {
                        let mut routed = info.clone();
                        routed.name.qualification.remove(0);
                        let previous = std::mem::replace(&mut self.db, database);
                        let result = self.run_statement(&Statement::Create(routed));
                        self.db = previous;
                        return result;
                    }
                    _ => {}
                }
                path.push(info.name.name.clone());
                // `BindCreateSchema`: an older file has no place for a nested schema
                if path.len() > 1
                    && catalog
                        .storage_version()
                        .is_some_and(|version| version < pintaildb_common::serializer::StorageVersion::V2_0_0)
                {
                    return Err(Error::new(
                        ErrorKind::Binder,
                        "Nested schemas are only supported for storage versions v2.0.0 and higher.\nUse an in-memory \
                         database, or ATTACH with (STORAGE_VERSION 'v2.0.0')",
                    ));
                }
                catalog.create_schema_path(&path, on_create_conflict(info.on_conflict))?;
                return Ok(Self::success());
            }
            Statement::Drop(info) if info.entry_type == "TRIGGER" => {
                self.drop_trigger(info)?;
                return Ok(Self::success());
            }
            Statement::Drop(info) => {
                self.drop_entry(info)?;
                return Ok(Self::success());
            }
            _ => {}
        }
        let profiling = self.profiling.then(std::time::Instant::now);
        let catalog = self.catalog();
        let mut binder = Binder::with_options(&catalog, self.bind_options());
        binder.parameters = self.parameters.clone();
        binder.session = Some(self.session_values());
        let bound = binder.bind(statement)?;
        let levels = binder.levels_below();
        self.plan_levels = self.plan_levels.max(levels);
        // all that is left recurses over the plan: optimizing it, planning and running it, and dropping it
        stack::with_levels(levels, || self.run_bound(statement, bound, profiling))
    }

    /// Optimizes, plans and runs what `statement` bound to.
    fn run_bound(
        &mut self,
        statement: &Statement,
        bound: pintaildb_core::planner::binder::BoundStatement,
        profiling: Option<std::time::Instant>,
    ) -> Result<MaterializedQueryResult> {
        self.others.check()?;
        let planned = profiling.map(|_| std::time::Instant::now());
        let mut optimizers = Vec::new();
        let options = self.optimizer_options();
        let mut plan = pintaildb_core::execution::temporary::with_threads(self.thread_count(), || {
            pintaildb_core::optimizer::optimize_timed(bound.plan, options, &mut optimizers)
        });
        pintaildb_core::optimizer::join_order::take_error()?;
        let optimized = profiling.map(|_| std::time::Instant::now());
        // EXPLAIN ANALYZE renders this plan once it ran: the optimized plan, its estimates, and what the
        // profiler saw of each operator
        let analyzed = std::mem::take(&mut self.capture_analyzed).then(|| {
            let estimate = estimate_plan(&plan);
            (plan.clone(), estimate)
        });
        pintaildb_core::execution::join_filter::note_probe_estimates(&plan);
        let asof_plans = self.asof_plans(&plan);
        let binding_start = profiling.map(|_| std::time::Instant::now());
        // the distributed planner's pass plans after the bindings are resolved, from the estimates of before
        let workers = self.workers.clone();
        let here = self.here()?;
        if pintaildb_core::execution::exchange::workers::with_workers(
            workers.clone(),
            here,
            pintaildb_core::execution::distributed_planning,
        ) {
            pintaildb_core::optimizer::join_order::stamp_estimates(&mut plan);
        }
        resolve_column_bindings(&mut plan)?;
        let bound_columns = profiling.map(|_| std::time::Instant::now());
        pintaildb_core::execution::asof_loop_join::rewrite(&mut plan, &asof_plans)?;
        pintaildb_core::execution::check_plan(&plan)?;
        if pintaildb_core::execution::offset_without_order(
            &plan,
            self.setting_text("preserve_insertion_order") != "false",
        ) {
            self.log(
                "",
                pintaildb_core::logging::LogLevel::Warning,
                "OFFSET is applied to a query whose row order is not guaranteed - the result may differ between \
                 runs. This happens when the query contains order-breaking operators (e.g. hash joins or \
                 aggregations), reads from a source that does not preserve order, or when \
                 preserve_insertion_order=false. Add an ORDER BY to make the result deterministic.",
            )?;
        }
        // `PINTAILDB_VERIFY_FRAGMENTS`: the plan runs as a worker would read it from its fragment
        let plan = if pintaildb_core::planner::fragment::verify_enabled() {
            self.verify_fragment(plan)?
        } else {
            plan
        };
        let creating = profiling.map(|_| std::time::Instant::now());
        let snapshot = self.snapshot.clone();
        let plan = pintaildb_core::execution::snapshot::planning_with(snapshot.clone(), || {
            pintaildb_core::execution::temporary::with_gpu(
                self.gpu_mode(),
                self.thread_count(),
                self.home.buffer_pool.max_memory(),
                || pintaildb_core::execution::exchange::workers::with_workers(workers, here, || create_plan(plan)),
            )
        });
        let physical = profiling.map(|_| std::time::Instant::now());
        // `PhysicalPlanGenerator::Plan`: the column bindings resolved, the plan created and its types resolved
        let physical_steps = match (binding_start, bound_columns, creating, physical) {
            (Some(a), Some(b), Some(c), Some(d)) => vec![
                ("physical_planner.column_binding".to_string(), b - a),
                ("physical_planner.create_plan".to_string(), d - c),
                ("physical_planner.resolve_types".to_string(), std::time::Duration::ZERO),
            ],
            _ => Vec::new(),
        };
        // the query a streaming call asked for sends its rows as it gives them, unless it is one a trigger runs
        let target = (matches!(statement, Statement::Select(_))
            && pintaildb_core::planner::trigger_scope::current().is_none()
            && plan.types() == bound.types.as_slice())
        .then(|| self.result_target.take())
        .flatten();
        let collector = match target {
            Some(ResultRequest::Ends(keep)) => PhysicalResultCollector::ends(plan, keep),
            Some(ResultRequest::Stream(sender)) => {
                sender.send(StreamItem::Columns {
                    names: bound.names.clone(),
                    types: bound.types.clone(),
                })?;
                PhysicalResultCollector::streaming(plan, sender)
            }
            None => PhysicalResultCollector::new(plan),
        };
        let threads = self.thread_count();
        let analyze_start = std::time::Instant::now();
        let mut operator_profiler = profiling.and_then(|_| pintaildb_core::execution::profiler::current());
        if analyzed.is_some() && operator_profiler.is_none() {
            operator_profiler = Some(Arc::new(
                pintaildb_core::execution::profiler::OperatorProfiler::default(),
            ));
        }
        if let Some(profiler) = &operator_profiler {
            profiler.clear_operators();
        }
        let memory = self.query_memory()?;
        memory.set_threads(threads);
        if let Some(snapshot) = snapshot {
            memory.set_snapshot(snapshot);
        }
        // an auto-commit statement is a transaction of its own, which starts now
        memory.set_transaction_start(
            self.transaction
                .as_ref()
                .map_or_else(pintaildb_core::execution::temporary::now_micros, |t| t.started),
        );
        pintaildb_core::execution::profiler::with_profiler(operator_profiler.clone(), || {
            pintaildb_core::execution::temporary::with_memory(memory, || execute_plan_with(&collector, threads))
        })?;
        pintaildb_core::execution::join_filter::record(&collector);
        if let (Some((logical, estimate)), Some(profiler)) = (&analyzed, &operator_profiler) {
            let (tree, infos) = explain::analyzed_tree_with_infos(
                collector.children[0].as_ref(),
                Some(logical),
                Some(estimate),
                profiler.clone(),
            );
            self.analyzed = Some(tree);
            // `EXPLAIN (ANALYZE, FORMAT JSON)` is the profile of the run
            let select_coverage = !self.setting_text("profiling_coverage").eq_ignore_ascii_case("all");
            let root = pintaildb_core::execution::profiler::ProfileNode::of_with(
                collector.children[0].as_ref(),
                profiler,
                select_coverage,
                Some(&infos),
            )
            .into_iter()
            .next();
            // the statement runs under a materializing collector and EXPLAIN ANALYZE, which the profile shows above it
            let wrap = |name: &str, child: Option<pintaildb_core::execution::profiler::ProfileNode>| {
                pintaildb_core::execution::profiler::ProfileNode {
                    op_type: name.to_string(),
                    name: name.to_string(),
                    extra_info: Vec::new(),
                    metrics: Default::default(),
                    row_groups: (0, 0),
                    bytes_scanned: None,
                    children: child.into_iter().collect(),
                }
            };
            let root = Some(wrap("RESULT_COLLECTOR", Some(wrap("EXPLAIN_ANALYZE", root))));
            self.analyzed_profile = Some((root, profiler.clone(), analyze_start.elapsed()));
        }
        if let (Some(start), Some(planned), Some(optimized), Some(physical), Some(operators)) =
            (profiling, planned, optimized, physical, &operator_profiler)
        {
            let mut phases = vec![
                (
                    "parser.total_time".to_string(),
                    self.parse_span.map_or(std::time::Duration::ZERO, |(a, b)| b - a),
                ),
                ("planner.binding_time".to_string(), planned - start),
                ("planner.total_time".to_string(), planned - start),
                ("optimizer.total_time".to_string(), optimized - planned),
                ("physical_planner.total_time".to_string(), physical - optimized),
            ];
            phases.extend(physical_steps);
            self.metric_bounds = vec![
                ("planner.total_time", start, planned),
                ("optimizer.total_time", planned, optimized),
                ("physical_planner.total_time", optimized, physical),
            ];
            if let Some((a, b)) = self.parse_span {
                self.metric_bounds.push(("parser.total_time", a, b));
            }
            phases.extend(
                optimizers
                    .iter()
                    .map(|(name, time)| (format!("optimizer.{name}"), *time)),
            );
            let select_coverage = !self.setting_text("profiling_coverage").eq_ignore_ascii_case("all");
            let root = pintaildb_core::execution::profiler::ProfileNode::of(
                collector.children[0].as_ref(),
                operators,
                select_coverage,
            )
            .into_iter()
            .next()
            // the profile's root is the collector of the result, which counts no rows of its own
            .map(|root| pintaildb_core::execution::profiler::ProfileNode {
                op_type: "RESULT_COLLECTOR".to_string(),
                name: "RESULT_COLLECTOR".to_string(),
                extra_info: Vec::new(),
                metrics: Default::default(),
                row_groups: (0, 0),
                bytes_scanned: None,
                children: vec![root],
            });
            self.pending_profile = Some((phases, root));
        }
        let collection = collector.take_result()?;
        // the pipelines check the deadline as their chunks go, but not putting the threads' rows together after them
        // (tens of milliseconds for tens of millions of rows): a statement that ran past its deadline still fails
        pintaildb_core::execution::interrupt::check()?;
        // the result has the statement's types, which a collector of e.g. CREATE TABLE lacks
        let collection = if collection.types() == bound.types.as_slice() {
            collection
        } else {
            ResultCollection::new(bound.types.clone())
        };
        Ok(MaterializedQueryResult {
            memory: None,
            names: bound.names,
            types: bound.types,
            collection,
        })
    }
}

impl ClientContext {
    /// `QueryProfiler::EndQuery`: the profile of a statement, to `profiling_output` in the format of
    /// `enable_profiling`, with the metrics of
    /// `FinalizeMetricValues` that pintail doesn't measure as their defaults.
    fn write_profile(
        &mut self,
        sql: &str,
        total: std::time::Duration,
        profiler: &pintaildb_core::execution::profiler::OperatorProfiler,
    ) -> Result<()> {
        let format = self.setting_text("enable_profiling");
        let output = self.setting_text("profiling_output");
        let (phases, root) = self.pending_profile.take().unwrap_or_default();
        let has_root = root.is_some();
        let tree_root = root.clone();
        let (profile, tracked, legacy) = self.profile(sql, total, profiler, phases, root);
        if has_root {
            self.last_profile = Some(Arc::new(profile.to_result_tree(&tracked, legacy)));
        }
        self.log_metrics(&profile, &tracked, total);
        let format = format.to_ascii_lowercase();
        let tree_format = matches!(format.as_str(), "html" | "graphviz" | "mermaid" | "yaml" | "compact");
        let text_format = matches!(format.as_str(), "query_tree" | "query_tree_optimizer");
        if !(format == "json" || tree_format || text_format) || output.is_empty() {
            return Ok(());
        }
        // the profile is written through the opener file system
        if let Some(access) = self.file_access() {
            access.check(&output, false)?;
        }
        let upper = self
            .setting_text("profiling_renderer_settings")
            .to_lowercase()
            .replace(['\'', ' '], "")
            .contains("operator_casing=upper");
        let text = if text_format {
            // `QueryProfiler::QueryTreeToString`: the summary box, then the operators below the result collector
            let operators = tree_root.map(|root| match root.op_type.as_str() {
                "RESULT_COLLECTOR" => root.children,
                _ => vec![root],
            });
            let mut text = self.state_profile() + &explain::summary_box(total);
            for operator in operators.into_iter().flatten() {
                text.push_str(&explain::render_operator_profile(operator, upper));
            }
            text
        } else if tree_format {
            // `QueryProfiler::RenderProfilingNodeTree` in the format of `enable_profiling`
            let bytes = |name: &str| match profile.metrics.get(name) {
                Some(pintaildb_core::execution::profiler::Metric::UBigInt(value)) => *value,
                _ => 0,
            };
            explain::render_profile(
                &explain::profile_tree(tree_root),
                &format,
                upper,
                total,
                sql,
                (bytes("io.total_bytes_read"), bytes("io.total_bytes_written")),
            )
        } else {
            profile.to_json(&tracked, legacy)
        };
        std::fs::write(&output, text)
            .map_err(|error| Error::new(ErrorKind::Io, format!("Cannot open file \"{output}\": {error}")))
    }

    /// `ClientContextState::WriteProfilingInformation` of the connection's states, above a text profile.
    fn state_profile(&self) -> String {
        let httpfs = self
            .http_states
            .httpfs
            .get()
            .map(|counters| explain::httpfs_box(counters));
        let azure = self
            .http_states
            .azure
            .get()
            .map(|counters| explain::azure_http_box(counters));
        httpfs.unwrap_or_default() + &azure.unwrap_or_default()
    }

    /// `GatheredMetrics::WriteMetricsToLog`: a `Metrics` entry for each metric of the query that is tracked, with
    /// the wall-clock bounds of the timing metrics.
    fn log_metrics(
        &mut self,
        profile: &pintaildb_core::execution::profiler::QueryProfile,
        tracked: &pintaildb_core::execution::profiler::TrackedMetrics,
        total: std::time::Duration,
    ) {
        use pintaildb_core::execution::profiler::Metric;
        let bounds = std::mem::take(&mut self.metric_bounds);
        let logger = self.log_target.logger.lock().expect("not poisoned").clone();
        if !logger.should_log("Metrics", pintaildb_core::logging::LogLevel::Info) {
            return;
        }
        let now = std::time::Instant::now();
        let wall_now = std::time::SystemTime::now();
        // an instant as a timestamp of the wall clock
        let wall = |instant: std::time::Instant| {
            let at = wall_now
                .checked_sub(now.saturating_duration_since(instant))
                .unwrap_or(wall_now);
            let micros = at
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_micros() as i64);
            Value::timestamp(pintaildb_common::types::Timestamp(micros))
        };
        let mut names: Vec<&String> = profile.metrics.keys().filter(|name| tracked.is_tracked(name)).collect();
        names.sort();
        for name in names {
            let value = match &profile.metrics[name] {
                Metric::Double(value) => Value::double(*value).try_to_string().unwrap_or_default(),
                Metric::UBigInt(value) => value.to_string(),
                Metric::Text(value) => value.clone(),
                Metric::Map(_) => continue,
            };
            let span = if name == "query.total_time" {
                Some((now.checked_sub(total).unwrap_or(now), now))
            } else {
                bounds
                    .iter()
                    .find(|(metric, ..)| metric == name)
                    .map(|(_, a, b)| (*a, *b))
            };
            let (start, end) = span.map_or(
                (Value::null(LogicalType::TIMESTAMP), Value::null(LogicalType::TIMESTAMP)),
                |(a, b)| (wall(a), wall(b)),
            );
            pintaildb_core::logging::log_struct(
                Some(&self.log_target),
                "Metrics",
                vec![
                    ("metric", Value::varchar(name.as_str())),
                    ("value", Value::varchar(value)),
                    ("start_time", start),
                    ("end_time", end),
                ],
            );
        }
    }

    /// `QueryProfiler::ToJSON`: the profile of a statement with the metrics `tracked_metrics` asks for, in the format
    /// of `legacy_metrics_format`.
    fn profile_json(
        &self,
        sql: &str,
        total: std::time::Duration,
        profiler: &pintaildb_core::execution::profiler::OperatorProfiler,
        phases: Vec<(String, std::time::Duration)>,
        root: Option<pintaildb_core::execution::profiler::ProfileNode>,
    ) -> String {
        let (profile, tracked, legacy) = self.profile(sql, total, profiler, phases, root);
        profile.to_json(&tracked, legacy)
    }

    /// The profile of a statement, with the metrics `tracked_metrics` asks for and whether `legacy_metrics_format`
    /// is set, which `QueryProfiler::ToJSON` renders.
    fn profile(
        &self,
        sql: &str,
        total: std::time::Duration,
        profiler: &pintaildb_core::execution::profiler::OperatorProfiler,
        phases: Vec<(String, std::time::Duration)>,
        root: Option<pintaildb_core::execution::profiler::ProfileNode>,
    ) -> (
        pintaildb_core::execution::profiler::QueryProfile,
        pintaildb_core::execution::profiler::TrackedMetrics,
        bool,
    ) {
        use pintaildb_core::execution::profiler::{Metric, QueryProfile, TrackedMetrics};
        // `QueryMetrics::FinalizeMetrics`: the live counters and the system peaks are always there,
        // the timings and counters only when something recorded them
        let mut metrics = std::collections::BTreeMap::new();
        for name in [
            "system.blocked_thread_time",
            "io.total_read_time",
            "io.total_write_time",
        ] {
            metrics.insert(name.to_string(), Metric::Double(0.0));
        }
        for name in [
            "system.peak_buffer_memory",
            "system.peak_streaming_buffer_size",
            "system.peak_temp_dir_size",
            "system.total_bytes_spilled",
            "system.total_memory_allocated",
            "io.total_bytes_read",
            "io.total_bytes_written",
            "io.total_read_operations",
            "io.total_write_operations",
        ] {
            metrics.insert(name.to_string(), Metric::UBigInt(0));
        }
        let (counters, timings) = profiler.gathered();
        for (name, value) in counters {
            metrics.insert(name.to_string(), Metric::UBigInt(value));
        }
        for (name, time) in timings {
            metrics.insert(name.to_string(), Metric::Double(time.as_secs_f64()));
        }
        metrics.insert("query.sql".to_string(), Metric::Text(sql.to_string()));
        metrics.insert("query.total_time".to_string(), Metric::Double(total.as_secs_f64()));
        for (name, time) in &phases {
            metrics.insert(name.clone(), Metric::Double(time.as_secs_f64()));
        }
        if let Some(root) = &root {
            let totals = root.totals();
            metrics.insert("query.cpu_time".to_string(), Metric::Double(totals.time.as_secs_f64()));
            metrics.insert(
                "query.total_intermediate_rows".to_string(),
                Metric::UBigInt(totals.rows),
            );
            metrics.insert(
                "query.total_rows_scanned".to_string(),
                Metric::UBigInt(totals.rows_scanned),
            );
            metrics.insert(
                "query.total_intermediate_size_bytes".to_string(),
                Metric::UBigInt(totals.size_bytes),
            );
            let (scanned, to_scan) = row_group_totals(root);
            metrics.insert("query.total_row_groups_scanned".to_string(), Metric::UBigInt(scanned));
            metrics.insert("query.total_row_groups_to_scan".to_string(), Metric::UBigInt(to_scan));
            if let Some(bytes) = root.total_bytes_scanned() {
                metrics.insert("query.total_bytes_scanned".to_string(), Metric::UBigInt(bytes));
            }
        }
        let tracked = match self.setting("tracked_metrics").map(|value| value.data().clone()) {
            Some(pintaildb_common::value::ValueData::List(items)) => {
                TrackedMetrics::new(items.iter().filter_map(|item| item.try_to_string().ok()).collect())
            }
            _ => TrackedMetrics::new(vec!["*".to_string()]),
        };
        let legacy = self.setting_text("legacy_metrics_format") == "true";
        (QueryProfile { metrics, root }, tracked, legacy)
    }
}

/// The row groups the scans of a profile scanned, of those they could have.
fn row_group_totals(node: &pintaildb_core::execution::profiler::ProfileNode) -> (u64, u64) {
    node.children
        .iter()
        .map(row_group_totals)
        .fold(node.row_groups, |(a, b), (c, d)| (a + c, b + d))
}

/// The schema a CREATE puts its object in: temporary objects have one of their own.
fn create_schema_of(info: &CreateInfo) -> Result<Option<String>> {
    if info.temporary {
        return Ok(Some(TEMP_SCHEMA.to_string()));
    }
    schema_of(&info.name)
}

/// The argument of a PRAGMA as a string: a bare name counts as one.
fn pragma_argument(argument: &Expr) -> String {
    let text = match &argument.kind {
        ExprKind::ColumnRef(names) => names.join("."),
        ExprKind::Constant(literal) => literal.text.clone(),
        _ => argument.to_string(),
    };
    format!("'{}'", text.replace('\'', "''"))
}

fn on_create_conflict(conflict: AstConflict) -> OnCreateConflict {
    match conflict {
        AstConflict::Error => OnCreateConflict::Error,
        AstConflict::Ignore => OnCreateConflict::Ignore,
        AstConflict::Replace => OnCreateConflict::Replace,
    }
}

impl DatabaseInstance {
    /// `AttachedDatabase::OnDetach`
    fn mark_detached(&self) {
        if let Some(open_file) = &*self.open_file.lock() {
            open_file.detached();
        }
    }

    /// Whether `DETACH` took this database away by name (only the one connections were made to).
    fn is_detached(&self) -> bool {
        self.detached.load(AtomicOrdering::SeqCst)
    }
}

impl DatabaseList for DatabaseInstance {
    fn with_catalog(&self, name: &str, use_it: &mut dyn FnMut(&pintaildb_core::catalog::Catalog)) {
        if name.eq_ignore_ascii_case(&self.name) && !self.is_detached() {
            use_it(&self.catalog);
        } else if let Some(database) = self.attached.read().get(&name.to_lowercase()) {
            use_it(&database.catalog);
        }
    }

    fn databases(&self) -> Vec<DatabaseListing> {
        let attached = self.attached.read();
        std::iter::once(self)
            .filter(|home| !home.is_detached())
            .chain(attached.values().map(Arc::as_ref))
            .filter(|database| !database.hidden)
            .map(DatabaseInstance::listing)
            .collect()
    }
}

impl Drop for DatabaseInstance {
    /// `CheckpointOnShutdown`: leaves nothing for the next open to replay.
    fn drop(&mut self) {
        if !self.checkpoint_on_shutdown.load(AtomicOrdering::SeqCst) || self.invalid.lock().is_some() {
            return;
        }
        if let Err(error) = self.write_checkpoint() {
            eprintln!("pintaildb: failed to write to the database file: {error}");
        }
    }
}

impl Drop for ClientContext {
    /// A connection that goes away rolls back what it did not commit.
    fn drop(&mut self) {
        if let Some(transaction) = self.transaction.take() {
            self.end_transaction(transaction);
            // the last to use a database that was detached meanwhile; an error stays with the log, which has everything
            let _ = self.close_detached_home();
        }
        self.home.connections.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

/// `ErrorType::INVALIDATED_TRANSACTION`.
const INVALIDATED_TRANSACTION: &str = "Current transaction is aborted (please ROLLBACK)";

/// The name of a CREATE statement kind, for the not-ported error.
fn create_kind_name(kind: &CreateKind) -> &'static str {
    match kind {
        CreateKind::View { .. } => "CREATE VIEW",
        CreateKind::Schema { .. } => "CREATE SCHEMA",
        CreateKind::Sequence { .. } => "CREATE SEQUENCE",
        CreateKind::Index { .. } => "CREATE INDEX",
        CreateKind::Macro { .. } => "CREATE MACRO",
        CreateKind::Type(_) => "CREATE TYPE",
        CreateKind::Trigger { .. } => "CREATE TRIGGER",
        CreateKind::Secret { .. } => "CREATE SECRET",
    }
}

/// Whether a schema's qualification names no more than this database's catalog.
fn catalog_qualifier_only(qualification: &[String]) -> bool {
    match qualification {
        [] => true,
        [catalog] => catalog.eq_ignore_ascii_case(DEFAULT_CATALOG),
        _ => false,
    }
}

impl ClientContext {
    /// `CREATE VIEW` (`Binder::BindCreateViewInfo` + `DuckSchemaEntry::CreateView`).
    fn create_view(&mut self, info: &CreateInfo) -> Result<()> {
        let CreateKind::View {
            secure,
            aliases,
            defer_binding,
            query,
        } = &info.kind
        else {
            unreachable!("checked by the caller");
        };
        let with_dependencies = self.setting_text("enable_view_dependencies") == "true";
        let catalog = self.catalog();
        // an older file has no place for it: it would come back as a regular view
        if *secure
            && !info.temporary
            && catalog
                .storage_version()
                .is_some_and(|version| version < pintaildb_common::serializer::StorageVersion::V2_0_0)
        {
            return Err(Error::new(
                ErrorKind::Binder,
                "CREATE SECURE VIEW is only supported for storage versions v2.0.0 and higher.\nUse an in-memory \
                 database, or ATTACH with (STORAGE_VERSION v2.0.0)",
            ));
        }
        let schema = catalog.schema_for(create_schema_of(info)?.as_deref())?;
        let on_conflict = on_create_conflict(info.on_conflict);
        // IF NOT EXISTS for a view that exists does not look at the query
        let exists = matches!(schema.get_entry(&info.name.name), Some(TableOrView::View(_)));
        let skip_binding = *defer_binding || (on_conflict == OnCreateConflict::Ignore && exists);
        let mut dependencies = Vec::new();
        if !skip_binding {
            let mut binder = Binder::with_options(&catalog, self.bind_options());
            binder.session = Some(self.session_values());
            let read = binder.bind_create_view(query, aliases, &schema.ident())?;
            if with_dependencies {
                dependencies = read;
            }
        }
        // `DependencyManager::CreateObject`: a replacement may not read what it replaces
        if on_conflict == OnCreateConflict::Replace
            && dependencies
                .iter()
                .any(|(s, n)| s.eq_ignore_ascii_case(&schema.ident()) && n.eq_ignore_ascii_case(&info.name.name))
        {
            return Err(Error::new(
                ErrorKind::Catalog,
                "CREATE OR REPLACE is not allowed to depend on itself",
            ));
        }
        // `BindCreateViewInfo` (`StripCatalogName`): the view finds its own catalog's entries first anyway, and
        // without the name it keeps working when the database is attached under another one
        let mut query = (**query).clone();
        strip_view_catalog(&mut query, &self.db.name, &catalog);
        if !(info.temporary || schema.key() == TEMP_SCHEMA || on_conflict == OnCreateConflict::Ignore && exists) {
            check_storable_in(&catalog, self.db.file.is_some(), || {
                pintaildb_core::storage::serialization::to_stored::select_statement(&query).map(drop)
            })?;
        }
        schema.create_view(
            &info.name.name,
            query,
            aliases.clone(),
            on_conflict,
            dependencies,
            *secure,
        )
    }

    /// `CREATE MACRO` (`Binder::BindCreateFunctionInfo` + `DuckSchemaEntry::CreateFunction`).
    fn create_macro(&mut self, info: &CreateInfo) -> Result<()> {
        let CreateKind::Macro { table_macro, macros } = &info.kind else {
            unreachable!("checked by the caller");
        };
        let with_dependencies = self.setting_text("enable_macro_dependencies") == "true";
        let catalog = self.catalog();
        let schema = catalog.schema_for(create_schema_of(info)?.as_deref())?;
        let mut binder = Binder::with_options(&catalog, self.bind_options());
        binder.session = Some(self.session_values());
        let read = binder.bind_create_macro(&info.name.name, macros, *table_macro, &schema.ident())?;
        let dependencies = if with_dependencies { read } else { Vec::new() };
        // `DependencyManager::CreateObject`: a replacement may not read what it replaces, nor what reads it
        if on_create_conflict(info.on_conflict) == OnCreateConflict::Replace
            && macro_reaches(&catalog, &dependencies, &schema.ident(), &info.name.name, *table_macro)
        {
            return Err(Error::new(
                ErrorKind::Catalog,
                "CREATE OR REPLACE is not allowed to depend on itself",
            ));
        }
        // `CheckMacroStorageVersion` and `BindCreateFunctionInfo`: what an older file can't hold
        if let Some(version) = catalog.storage_version().filter(|_| !info.temporary) {
            use pintaildb_common::serializer::StorageVersion;
            if version < StorageVersion::V2_1_0 && macros.iter().any(|m| m.return_type.is_some()) {
                return Err(Error::new(
                    ErrorKind::Binder,
                    "Macros with a declared RETURNS type are only supported for storage versions v2.1.0 and \
                     higher.\nUse an in-memory database, ATTACH with (STORAGE_VERSION v2.1.0), or create a TEMP macro",
                ));
            }
            if version < StorageVersion::V1_4_0
                && macros
                    .iter()
                    .any(|m| m.parameters.iter().any(|p| p.parameter_type.is_some()))
            {
                return Err(Error::new(
                    ErrorKind::Binder,
                    "Typed macro parameters are only supported for storage versions v1.4.0 and higher.\nUse an \
                     in-memory database, ATTACH with (STORAGE_VERSION v1.4.0), or create a TEMP macro",
                ));
            }
        }
        if on_create_conflict(info.on_conflict) == OnCreateConflict::Replace {
            macro_is_free(&schema, &info.name.name)?;
            if !*table_macro && schema.get_macro(&info.name.name, false).is_some() {
                let tables = table_dependents(&catalog, &schema.ident(), &info.name.name);
                if !tables.is_empty() {
                    return Err(macro_in_use(&info.name.name, macro_type_name(false), &tables, &[]));
                }
            }
        }
        // what is stored is the parsed body, whose lambdas `LambdaExpression::ToString` writes with the
        // keyword: the arrow it was created with (under `lambda_syntax`) is not checked again
        let mut macros = macros.clone();
        let mut to_keyword = |e: &mut Expr| {
            pintaildb_parser::transformer::visit_expr_mut(e, &mut |e: &mut Expr| {
                // only the lambda of a function that takes one: another arrow is JSON's `->`
                if let ExprKind::Function(function) = &mut e.kind
                    && pintaildb_core::planner::binder::is_lambda_function(&function.name.name)
                {
                    for argument in &mut function.args {
                        if let ExprKind::Lambda { syntax, .. } = &mut argument.expr.kind {
                            *syntax = pintaildb_parser::ast::LambdaSyntax::Keyword;
                        }
                    }
                }
            })
        };
        for function in &mut macros {
            // `BindCreateFunctionInfo` keeps the types, not their names: the macro stays as it is when one of them is
            // dropped or made anew, and it can be saved without what only this session knows
            let types = function.parameters.iter_mut().map(|p| &mut p.parameter_type);
            for ty in types.chain([&mut function.return_type]).flatten() {
                *ty = pintaildb_parser::ast::CastType::Resolved(binder.bind_type(ty)?);
            }
            match &mut function.body {
                pintaildb_parser::ast::MacroBody::Scalar(body) => to_keyword(body),
                pintaildb_parser::ast::MacroBody::Table(body) => {
                    pintaildb_parser::transformer::visit_query_node_exprs_mut(body, &mut to_keyword)
                }
            }
        }
        let stays = on_create_conflict(info.on_conflict) == OnCreateConflict::Ignore
            && schema.get_macro(&info.name.name, *table_macro).is_some();
        if !(info.temporary || schema.key() == TEMP_SCHEMA || stays) {
            use pintaildb_core::storage::serialization::to_stored;
            let catalog = self.catalog();
            check_storable_in(&catalog, self.db.file.is_some(), || {
                macros.iter().try_for_each(|function| match &function.body {
                    pintaildb_parser::ast::MacroBody::Scalar(body) => to_stored::expression(body).map(drop),
                    pintaildb_parser::ast::MacroBody::Table(body) => to_stored::query_node(body).map(drop),
                })
            })?;
        }
        schema.create_macro(
            &info.name.name,
            *table_macro,
            macros,
            on_create_conflict(info.on_conflict),
            dependencies,
        )
    }

    /// `CREATE TYPE` (`Binder::Bind(CreateStatement)` + `PhysicalCreateType`).
    fn create_type(&mut self, info: &CreateInfo) -> Result<()> {
        let CreateKind::Type(kind) = &info.kind else {
            unreachable!("checked by the caller");
        };
        let mut uses = Vec::new();
        let ty = match kind {
            CreateTypeKind::Enum(values) => enum_type_from(values.clone())?,
            CreateTypeKind::EnumQuery(query) => {
                let result = self.execute_statement(&Statement::Select((**query).clone()))?;
                if result.column_count() != 1 {
                    return Err(Error::new(ErrorKind::Binder, "The query must return a single column"));
                }
                // `PhysicalCreateType::Sink`: NULLs and values seen before are skipped
                let mut values = Vec::with_capacity(result.row_count());
                let mut seen = std::collections::HashSet::with_capacity(result.row_count());
                for row in 0..result.row_count() {
                    let value = result.value(0, row);
                    if value.is_null() {
                        continue;
                    }
                    let text = value.try_to_string()?;
                    if seen.insert(text.clone()) {
                        values.push(text);
                    }
                }
                LogicalType::enum_type(values)
            }
            CreateTypeKind::Alias(target) => {
                let catalog = self.catalog();
                let binder = Binder::with_options(&catalog, self.bind_options());
                let ty = binder.bind_type(target)?;
                uses = binder.take_used_types();
                ty
            }
        };
        let schema = self.catalog().schema_for(create_schema_of(info)?.as_deref())?;
        // `DefaultTypeGenerator`: the built-in types are entries of a main schema
        let main = schema.key() == "main" || schema.key() == TEMP_SCHEMA;
        if main && is_builtin_type(&info.name.name) {
            return Err(Error::new(
                ErrorKind::Catalog,
                format!("Type with name \"{}\" already exists!", info.name.name),
            ));
        }
        schema.create_type(&info.name.name, ty, Some(uses), on_create_conflict(info.on_conflict))
    }

    /// `CREATE SEQUENCE`.
    fn create_sequence(&mut self, info: &CreateInfo) -> Result<()> {
        let CreateKind::Sequence {
            increment,
            min_value,
            max_value,
            start_value,
            cycle,
        } = info.kind
        else {
            unreachable!("checked by the caller");
        };
        let data = SequenceData {
            usage_count: 0,
            counter: start_value,
            last_value: None,
            increment,
            min_value,
            max_value,
            cycle,
            start_value,
        };
        let schema = self.catalog().schema_for(create_schema_of(info)?.as_deref())?;
        schema.create_sequence(&info.name.name, data, on_create_conflict(info.on_conflict))
    }

    /// `DROP TABLE`, `VIEW`, `SEQUENCE`, `MACRO` and `SCHEMA` (`Catalog::DropEntry`).
    fn drop_entry(&mut self, info: &DropInfo) -> Result<()> {
        let internal_entry = |name: &str| {
            Error::new(
                ErrorKind::Catalog,
                format!(
                    "Cannot drop internal catalog entry {}!",
                    pintaildb_parser::ast::sql_quoted_identifier(name)
                ),
            )
        };
        let catalog = self.catalog();
        let in_temp = info.name.qualification.is_empty()
            && dropped_entry_schema(&catalog, info).is_some_and(|schema| schema.key() == TEMP_SCHEMA);
        let qualified;
        let info = if in_temp {
            qualified = DropInfo {
                name: QualifiedName {
                    qualification: vec![TEMP_SCHEMA.to_string()],
                    ..info.name.clone()
                },
                ..info.clone()
            };
            &qualified
        } else {
            info
        };
        match info.entry_type {
            kind @ ("TABLE" | "VIEW") => {
                let type_name = if kind == "TABLE" { "Table" } else { "View" };
                let mut schema =
                    schema_of(&info.name).map_err(|_| pintaildb_core::unported(format!("this form of DROP {kind}")))?;
                // an unqualified name is looked up along the search path, as in a query
                if schema.is_none()
                    && let Ok(found) = catalog.get_entry(None, None, &info.name.name)
                {
                    schema = Some(match found {
                        TableOrView::Table(table) => table.schema.clone(),
                        TableOrView::View(view) => view.schema.clone(),
                    });
                }
                let dropped = match catalog.schema_for(schema.as_deref()) {
                    Ok(schema) => {
                        if schema.get_entry(&info.name.name).is_some() {
                            self.drop_trigger_dependents(&catalog, &schema.name, &info.name.name, kind, info.cascade)?;
                            drop_view_dependents(&catalog, &schema.ident(), &info.name.name, kind, info.cascade)?;
                            drop_macro_dependents(
                                &catalog,
                                &schema.ident(),
                                &info.name.name,
                                None,
                                kind,
                                info.cascade,
                            )?;
                        }
                        let dropped = schema.drop_entry(&info.name.name, type_name)?;
                        if dropped && kind == "TABLE" {
                            // the triggers of a table go with it
                            schema.drop_triggers_on(&info.name.name);
                        }
                        dropped
                    }
                    Err(_) if info.if_exists => false,
                    Err(error) => return Err(missing_schema(error, type_name, &info.name)),
                };
                // `Binder::Bind(DropStatement)`: the views of the system catalog are internal
                if !dropped
                    && kind == "VIEW"
                    && pintaildb_core::catalog::defaults::default_view(schema.as_deref(), &info.name.name).is_some()
                {
                    return Err(internal_entry(&info.name.name));
                }
                if !dropped && !info.if_exists {
                    return Err(missing_entry(type_name, &info.name.name));
                }
                Ok(())
            }
            kind @ ("MACRO" | "MACRO TABLE") => {
                let table_macro = kind == "MACRO TABLE";
                let mut schema =
                    schema_of(&info.name).map_err(|_| pintaildb_core::unported("this form of DROP MACRO"))?;
                // an unqualified name is looked up along the search path, as in a call
                if schema.is_none() {
                    let found = |table_macro| {
                        catalog
                            .get_macro_in(None, None, &info.name.name, table_macro)
                            .ok()
                            .flatten()
                    };
                    let found = found(table_macro).or_else(|| if table_macro { None } else { found(true) });
                    schema = found.map(|(schema, _)| schema);
                }
                let dropped = match catalog.schema_for(schema.as_deref()) {
                    // DROP MACRO also drops a table macro, if there is no scalar one
                    Ok(schema) => {
                        macro_is_free(&schema, &info.name.name)?;
                        let kind = if schema.get_macro(&info.name.name, table_macro).is_some() {
                            Some(table_macro)
                        } else {
                            (!table_macro && schema.get_macro(&info.name.name, true).is_some()).then_some(true)
                        };
                        if let Some(kind) = kind {
                            drop_macro_dependents(
                                &catalog,
                                &schema.ident(),
                                &info.name.name,
                                Some(kind),
                                macro_type_name(kind),
                                info.cascade,
                            )?;
                        }
                        schema.drop_macro(&info.name.name, table_macro)
                            || (!table_macro && schema.drop_macro(&info.name.name, true))
                    }
                    Err(_) if info.if_exists => false,
                    Err(error) => return Err(missing_schema(error, macro_type_name(table_macro), &info.name)),
                };
                // a function of the system catalog is an internal entry
                let functions = pintaildb_core::function::BuiltinFunctions::get();
                if !dropped
                    && schema.is_none()
                    && (functions.scalar(&info.name.name).is_some() || functions.aggregate(&info.name.name).is_some())
                {
                    return Err(internal_entry(&info.name.name));
                }
                if !dropped && !info.if_exists {
                    return Err(missing_entry(macro_type_name(table_macro), &info.name.name));
                }
                Ok(())
            }
            "INDEX" => {
                let schema = schema_of(&info.name).map_err(|_| pintaildb_core::unported("this form of DROP INDEX"))?;
                let dropped = match catalog.schema_for(schema.as_deref()) {
                    Ok(schema) => schema.drop_index(&info.name.name),
                    Err(_) if info.if_exists => false,
                    Err(error) => return Err(missing_schema(error, "Index", &info.name)),
                };
                if !dropped && !info.if_exists {
                    return Err(missing_entry("Index", &info.name.name));
                }
                Ok(())
            }
            "SEQUENCE" => {
                let mut schema =
                    schema_of(&info.name).map_err(|_| pintaildb_core::unported("this form of DROP SEQUENCE"))?;
                if schema.is_none() {
                    schema = search_path_schema(&catalog, |s| s.get_sequence(&info.name.name).is_some());
                }
                let dropped = match catalog.schema_for(schema.as_deref()) {
                    Ok(schema) => schema.drop_sequence_checked(&info.name.name, info.cascade, &catalog.schemas())?,
                    Err(_) if info.if_exists => false,
                    Err(error) => return Err(missing_schema(error, "Sequence", &info.name)),
                };
                if !dropped && !info.if_exists {
                    return Err(missing_entry("Sequence", &info.name.name));
                }
                Ok(())
            }
            "TYPE" => {
                let schema = schema_of(&info.name).map_err(|_| pintaildb_core::unported("this form of DROP TYPE"))?;
                let dropped = match catalog.schema_for(schema.as_deref()) {
                    Ok(schema) => catalog.drop_type_checked(&schema, &info.name.name, info.cascade)?,
                    Err(_) if info.if_exists => false,
                    Err(error) => return Err(missing_schema(error, "Type", &info.name)),
                };
                // the built-in types are internal entries of the system catalog
                if !dropped && schema.is_none() && pintaildb_parser::ast::is_builtin_type_name(&info.name.name) {
                    return Err(internal_entry(&info.name.name));
                }
                if !dropped && !info.if_exists {
                    return Err(missing_entry("Type", &info.name.name));
                }
                Ok(())
            }
            "SCHEMA" => {
                // the schemas it is nested in, after the catalog
                let mut path = info.name.qualification.clone();
                if let Some(first) = path.first()
                    && (path.len() > 1 || catalog.get_schema(first).is_none())
                {
                    if catalog_qualifier_only(&path[..1]) || first.eq_ignore_ascii_case(&self.db.name) {
                        path.remove(0);
                    } else if let Some(database) = self.find_database(first) {
                        // `db.schema`: the schema of another database, dropped there
                        let mut routed = info.clone();
                        routed.name.qualification.remove(0);
                        let previous = std::mem::replace(&mut self.db, database);
                        let was_routed = self.routed_from.replace(previous.name.clone());
                        let result = self.run_statement(&Statement::Drop(Box::new(routed)));
                        self.routed_from = was_routed;
                        self.db = previous;
                        return result.map(|_| ());
                    }
                }
                path.push(info.name.name.clone());
                catalog.drop_schema(
                    &pintaildb_core::catalog::schema_key(&path),
                    info.if_exists,
                    info.cascade,
                )?;
                // a dropped schema leaves the search path (`CatalogSearchPath::RefreshSetPaths`)
                let database = self.db.name.clone();
                let dropped = pintaildb_core::catalog::schema_key(&path);
                self.search_path.retain(|entry| {
                    !(entry.database.eq_ignore_ascii_case(&database)
                        && pintaildb_core::catalog::schema_key(&[entry.schema.as_str()]) == dropped)
                });
                Ok(())
            }
            other => Err(pintaildb_core::unported(format!("DROP {other}"))),
        }
    }

    /// The empty result of a statement that returns nothing (`Success` column).
    fn success() -> MaterializedQueryResult {
        MaterializedQueryResult {
            memory: None,
            names: vec!["Success".to_string()],
            types: vec![LogicalType::BOOLEAN],
            collection: ResultCollection::new(vec![LogicalType::BOOLEAN]),
        }
    }
}

/// `ForceVariantShredding::SetGlobal`'s `TypeVisitor::Contains`: the nested types of a shredding are LISTs and STRUCTs.
fn check_shredding_type(ty: &pintaildb_common::types::LogicalType) -> Result<()> {
    use pintaildb_common::types::LogicalTypeId;
    match ty.id() {
        LogicalTypeId::Struct => ty
            .struct_children()
            .iter()
            .try_for_each(|(_, child)| check_shredding_type(child)),
        LogicalTypeId::List => ty.child_type().map_or(Ok(()), check_shredding_type),
        _ if ty.is_nested() => Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Shredding can consist of the nested types LIST (for ARRAY Variant values) or STRUCT (for OBJECT \
                 Variant values), not {ty}"
            ),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows stay up to where a table is cut, also where that is within rows in memory or a row group in blocks.
    #[test]
    fn a_table_is_cut_within_its_parts() {
        let folder = std::env::temp_dir().join(format!("pintaildb-cut-table-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let mut c = ClientContext::new(DatabaseInstance::open_file(&folder.join("cut.db"), false).unwrap());
        c.query("PRAGMA disable_checkpoint_on_shutdown").unwrap();
        // 100 rows in memory, two row groups in blocks and more rows
        for rows in [250_000usize, 122_980, 100, 60, 0] {
            c.query("CREATE OR REPLACE TABLE t (i BIGINT)").unwrap();
            c.query("INSERT INTO t FROM range(100)").unwrap();
            c.query("INSERT INTO t FROM range(100, 300000)").unwrap();
            let table = c.catalog().get_table(None, "t").unwrap();
            assert!(table.source().is_some());
            table.truncate(rows).unwrap();
            assert_eq!(table.row_count(), rows);
            let result = c.query("SELECT count(*), coalesce(sum(i), 0) FROM t").unwrap();
            let sum = rows * rows.saturating_sub(1) / 2;
            assert_eq!(result.value(0, 0).try_to_string().unwrap(), rows.to_string());
            assert_eq!(result.value(1, 0).try_to_string().unwrap(), sum.to_string());
        }
        drop(c);
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// The text of each box of an EXPLAIN, a line per line of a box and the name of the operator
    /// on a line of its own, as the boxes do not matter to what the tests look for.
    fn flat_plan(plan: &str) -> String {
        let mut out = String::new();
        for line in plan.lines() {
            // boxes side by side share lines, with borders between them
            for cell in line.split(['│', '╮', '╯']) {
                let cell = cell.trim();
                if let Some(title) = cell.strip_prefix("╭─ ") {
                    let name = title
                        .split(|c: char| !c.is_ascii() || c == '\n')
                        .next()
                        .unwrap_or(title)
                        .trim_end();
                    out.push_str(name);
                    out.push('\n');
                } else if !cell.is_empty() && !cell.chars().all(|c| "─╭╮╰╯┬┴├┼┤ ┰┸┒┎┚┖┟┧╁┃┠".contains(c))
                {
                    out.push_str(cell);
                    out.push('\n');
                }
            }
        }
        out
    }

    fn run(context: &mut ClientContext, sql: &str) -> Vec<Vec<String>> {
        let result = context.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        (0..result.row_count())
            .map(|row| {
                (0..result.column_count())
                    .map(|col| {
                        let v = result.value(col, row);
                        if v.is_null() {
                            "NULL".into()
                        } else {
                            v.try_to_string().unwrap()
                        }
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn tables_in_memory_and_kept_results_count_against_the_memory_limit() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "SET memory_limit='500MB'");
        run(
            &mut c,
            "CREATE TABLE t AS SELECT i, 'row ' || i AS s FROM range(1000000) r(i)",
        );
        let usage = |c: &mut ClientContext, tag: &str| -> u64 {
            let sql = format!("SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = '{tag}'");
            run(c, &sql)[0][0].parse().unwrap()
        };
        // a BIGINT and a string entry a row, and their validity
        assert_eq!(usage(&mut c, "IN_MEMORY_TABLE"), 1_000_000 * 24 + 1_000_000 * 2 / 8);
        let kept = c.query("SELECT * FROM t").unwrap();
        assert!(usage(&mut c, "COLUMN_DATA") > 16 << 20);
        drop(kept);
        assert_eq!(usage(&mut c, "COLUMN_DATA"), 0);
        // past the limit, the rows count as offloaded, as C++ writes their blocks to a file, and queries still run
        run(&mut c, "SET memory_limit='1MB'");
        run(&mut c, "SELECT count(*), max(s) FROM t");
        assert!(usage(&mut c, "IN_MEMORY_TABLE") < 1 << 20);
        let offloaded = run(
            &mut c,
            "SELECT temporary_storage_bytes FROM pintaildb_memory() WHERE tag = 'IN_MEMORY_TABLE'",
        );
        assert!(offloaded[0][0].parse::<u64>().unwrap() > 20 << 20);
        run(&mut c, "SET memory_limit='500MB'");
        run(&mut c, "DROP TABLE t");
        assert_eq!(usage(&mut c, "IN_MEMORY_TABLE"), 0);
    }

    #[test]
    fn threads_give_the_answers_of_one_thread() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE t AS SELECT i AS a, i % 7 AS g, i % 2 = 0 AS even FROM range(400000) r(i)",
        );
        let queries = [
            "SELECT sum(a), count(*), min(a), max(a), avg(a) FROM t",
            "SELECT g, sum(a), count(*), max(a) FROM t GROUP BY g ORDER BY g",
            "SELECT sum(a * 2) FROM t WHERE even",
            "SELECT count(*) FROM t WHERE a < 0",
            "SELECT g, count(*) FILTER (WHERE even) FROM t GROUP BY g ORDER BY g",
        ];
        for query in queries {
            run(&mut c, "SET threads=1");
            let one = run(&mut c, query);
            run(&mut c, "SET threads=4");
            assert_eq!(run(&mut c, query), one, "{query}");
        }
    }

    #[test]
    fn threads_keep_the_order_of_rows() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE t AS SELECT i AS a, i % 1000 AS k FROM range(400000) r(i)",
        );
        run(
            &mut c,
            "CREATE TABLE d AS SELECT i AS k, i * 3 AS v FROM range(1000) r(i)",
        );
        let queries = [
            "SELECT a FROM t WHERE a % 7 = 0",
            "SELECT t.a, d.v FROM t JOIN d ON t.k = d.k WHERE t.a % 5 = 0",
            "SELECT t.a, d.v FROM t LEFT JOIN d ON t.a = d.k WHERE t.a % 3 = 0",
            "SELECT a FROM t WHERE k IN (SELECT k FROM d WHERE v % 2 = 0)",
        ];
        for query in queries {
            run(&mut c, "SET threads=1");
            let one = run(&mut c, query);
            run(&mut c, "SET threads=4");
            assert_eq!(run(&mut c, query), one, "{query}");
        }
    }

    /// A directory of its own for the temporary files of a test.
    fn temp_directory(c: &mut ClientContext, test: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("pintail_{test}_{}", std::process::id()));
        run(c, &format!("SET temp_directory='{}'", directory.display()));
        directory
    }

    #[test]
    fn a_sort_past_the_memory_limit_spills() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        // more than 32 runs of the smallest size, so that runs are merged into fewer first
        run(
            &mut c,
            "CREATE TABLE t AS SELECT (i * 7919) % 1000 AS k, i AS a, 'row ' || i AS s FROM range(1100000) r(i)",
        );
        let query = "SELECT k, a, s FROM t ORDER BY k DESC, s";
        let ties = "SELECT a FROM t ORDER BY k";
        let expected = run(&mut c, query);
        let expected_ties = run(&mut c, ties);
        let directory = temp_directory(&mut c, "sort_spill");
        run(&mut c, "SET memory_limit='1MB'");
        run(&mut c, "SET threads=4");
        assert_eq!(run(&mut c, query), expected);
        // equal keys keep the order they came in
        assert_eq!(run(&mut c, ties), expected_ties);
        assert!(!directory.exists(), "the temporary directory is removed");
    }

    #[test]
    fn an_aggregate_past_the_memory_limit_spills() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE t AS SELECT (i * 7919) % 300000 AS k, i AS a, 'v' || (i % 13) AS s FROM range(1000000) r(i)",
        );
        let queries = [
            "SELECT k, sum(a), count(*), min(s), max(a) FROM t GROUP BY k ORDER BY k",
            // these depend on the order of the rows of each group
            "SELECT k, list(a), first(s), string_agg(s, ',') FROM t WHERE k % 7 = 0 GROUP BY k ORDER BY k",
            "SELECT k, count(DISTINCT s), list(a ORDER BY a DESC) FROM t GROUP BY k ORDER BY k LIMIT 1000",
            "SELECT s, count(*), sum(k) FROM t GROUP BY s ORDER BY s",
        ];
        let expected: Vec<_> = queries.iter().map(|q| run(&mut c, q)).collect();
        let directory = temp_directory(&mut c, "aggregate_spill");
        // far less than the rows take; at 1MB what cannot spill (a build or groups below the size it pays to
        // spill at) fails with the out-of-memory error, as in C++
        run(&mut c, "SET memory_limit='4MB'");
        for threads in [1, 4] {
            run(&mut c, &format!("SET threads={threads}"));
            for (query, expected) in queries.iter().zip(&expected) {
                assert_eq!(&run(&mut c, query), expected, "{threads} threads: {query}");
            }
        }
        assert!(!directory.exists(), "the temporary directory is removed");
    }

    #[test]
    fn a_join_past_the_memory_limit_spills() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        // keys repeat on both sides, some are NULL, and some match nothing
        run(
            &mut c,
            "CREATE TABLE l AS SELECT CASE WHEN i % 97 = 0 THEN NULL ELSE (i * 7919) % 250000 END AS k, i AS a, \
             'l' || i AS s FROM range(400000) r(i)",
        );
        run(
            &mut c,
            "CREATE TABLE r AS SELECT CASE WHEN i % 89 = 0 THEN NULL ELSE (i * 31) % 300000 END AS k, i AS b, \
             'r' || i AS t FROM range(350000) r(i)",
        );
        let queries = [
            "SELECT count(*), sum(a), sum(b), max(s), max(t) FROM l JOIN r USING (k)",
            "SELECT l.k, a, b, t FROM l JOIN r ON l.k = r.k AND a % 3 <> b % 3 ORDER BY ALL LIMIT 2000",
            "SELECT count(*), count(b), sum(a) FROM l LEFT JOIN r ON l.k = r.k",
            "SELECT count(*), count(a), count(b), sum(b) FROM l RIGHT JOIN r ON l.k = r.k",
            "SELECT count(*), count(a), count(b) FROM l FULL JOIN r ON l.k = r.k",
            "SELECT * FROM l FULL JOIN r ON l.k = r.k ORDER BY a, b LIMIT 1000 OFFSET 200000",
            "SELECT count(*), sum(a) FROM l WHERE k IN (SELECT k FROM r)",
            "SELECT count(*), sum(a) FROM l WHERE k NOT IN (SELECT k FROM r WHERE b % 5 = 0)",
            "SELECT count(*), sum(a) FROM l WHERE NOT EXISTS (SELECT 1 FROM r WHERE r.k = l.k)",
            "SELECT count(*), sum(b) FROM r WHERE EXISTS (SELECT 1 FROM l WHERE r.k = l.k)",
            "SELECT count(*), count(*) FILTER (WHERE m) FROM (SELECT k IN (SELECT k FROM r) AS m FROM l)",
        ];
        let expected: Vec<_> = queries.iter().map(|q| run(&mut c, q)).collect();
        let directory = temp_directory(&mut c, "join_spill");
        // far less than the rows take, so builds spill; C++ needs about 32MB for these joins, and below 16MB
        // what a join holds before it may spill fails here at times, as it does in C++
        run(&mut c, "SET memory_limit='16MB'");
        for threads in [1, 4] {
            run(&mut c, &format!("SET threads={threads}"));
            for (query, expected) in queries.iter().zip(&expected) {
                assert_eq!(&run(&mut c, query), expected, "{threads} threads: {query}");
            }
        }
        assert!(!directory.exists(), "the temporary directory is removed");
    }

    #[test]
    fn an_error_on_a_thread_stops_the_query() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE t AS SELECT CASE WHEN i = 300000 THEN 'x' ELSE i::VARCHAR END AS s FROM range(400000) r(i)",
        );
        run(&mut c, "SET threads=4");
        let error = c.query("SELECT sum(s::BIGINT) FROM t").unwrap_err().to_string();
        assert!(error.contains("Could not convert"), "{error}");
        // the connection goes on
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), vec![vec!["400000".to_string()]]);
    }

    #[test]
    fn a_subquery_in_create_table_as_keeps_its_own_table_index() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE c AS SELECT TIMESTAMP '2023-01-01' s, 1::BIGINT y");
        run(
            &mut c,
            "CREATE TABLE d AS (SELECT * FROM c WHERE y IN (SELECT y FROM c))",
        );
        assert_eq!(run(&mut c, "SELECT count(*) FROM d"), vec![vec!["1".to_string()]]);
    }

    #[test]
    fn single_arrow_lambdas_need_the_setting() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "SET lambda_syntax='DISABLE_SINGLE_ARROW'");
        assert!(error(&mut c, "SELECT list_transform([1], x -> x + 1)").contains("Deprecated lambda arrow"));
        run(&mut c, "SELECT list_transform([1], lambda x: x + 1)");
        run(&mut c, "SET lambda_syntax='ENABLE_SINGLE_ARROW'");
        run(&mut c, "SELECT list_transform([1], x -> x + 1)");
    }

    #[test]
    fn tables_keep_the_sequences_and_types_they_use() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "CREATE SEQUENCE seq");
        run(&mut c, "CREATE TYPE mood AS ENUM ('sad', 'ok')");
        run(&mut c, "CREATE TABLE t(i INTEGER DEFAULT nextval('seq'), m mood)");
        assert!(error(&mut c, "DROP SEQUENCE seq").contains("table \"t\" depends on sequence \"seq\""));
        assert!(error(&mut c, "DROP TYPE mood").contains("table \"t\" depends on type \"mood\""));
        run(&mut c, "DROP SEQUENCE seq CASCADE");
        assert!(error(&mut c, "SELECT * FROM t").contains("does not exist"));
    }

    #[test]
    fn a_missing_table_suggests_the_closest_one() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE hello(i INTEGER)");
        let message = c.query("SELECT * FROM helloo").unwrap_err().to_string();
        assert!(message.contains("Did you mean \"hello\"?"), "{message}");
    }

    #[test]
    fn list_operators_and_temporal_averages() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        assert_eq!(
            run(
                &mut c,
                "SELECT [1, 2] || [3], [1] || NULL, list_append([1], 2), list_prepend(0, [1])"
            ),
            [["[1, 2, 3]", "NULL", "[1, 2]", "[0, 1]"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT avg(i) FROM (VALUES (INTERVAL 1 DAY), (INTERVAL 0 DAY)) t(i)"
            ),
            [["12:00:00"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT avg(t) FROM (VALUES (TIMESTAMP '2000-01-01'), (TIMESTAMP '2000-01-03')) v(t)"
            ),
            [["2000-01-02 00:00:00"]]
        );
    }

    #[test]
    fn simple_projection() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE a (i integer, j integer)");
        assert!(run(&mut context, "SELECT * FROM a").is_empty());
        assert_eq!(run(&mut context, "INSERT INTO a VALUES (42, 84)"), vec![vec!["1"]]);
        assert_eq!(run(&mut context, "SELECT x, y FROM a i1(x, y)"), vec![vec!["42", "84"]]);
        run(&mut context, "CREATE TABLE test (a INTEGER, b INTEGER)");
        run(&mut context, "INSERT INTO test VALUES (11, 22), (12, 21), (13, 22)");
        assert_eq!(
            run(&mut context, "SELECT a + 2, b FROM test WHERE a = 11"),
            vec![vec!["13", "22"]]
        );
        assert_eq!(
            run(&mut context, "SELECT cast(cast(a AS VARCHAR) as INTEGER) FROM test"),
            vec![vec!["11"], vec!["12"], vec!["13"]]
        );
        assert_eq!(
            run(&mut context, "SELECT 1 + 1, NULL + 1, 'a' = 'a'"),
            vec![vec!["2", "NULL", "true"]]
        );
    }

    /// Two small tables with a duplicate key, a NULL key and keys only one side has.
    fn join_tables() -> ClientContext {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE l (k INTEGER, a VARCHAR)");
        run(
            &mut context,
            "INSERT INTO l VALUES (1, 'x'), (2, 'y'), (2, 'z'), (NULL, 'n')",
        );
        run(&mut context, "CREATE TABLE r (k INTEGER, b INTEGER)");
        run(
            &mut context,
            "INSERT INTO r VALUES (2, 20), (2, 21), (3, 30), (NULL, 40)",
        );
        context
    }

    fn rows(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| row.iter().map(|v| v.to_string()).collect())
            .collect()
    }

    #[test]
    fn join_types() {
        let mut c = join_tables();
        let inner = rows(&[&["y", "20"], &["y", "21"], &["z", "20"], &["z", "21"]]);
        for from in [
            "l JOIN r ON l.k = r.k",
            "l, r WHERE l.k = r.k",
            "l JOIN r ON r.k = l.k AND true",
        ] {
            assert_eq!(
                run(&mut c, &format!("SELECT a, b FROM {from} ORDER BY 1, 2")),
                inner,
                "{from}"
            );
        }
        assert_eq!(
            run(&mut c, "SELECT a, b FROM l LEFT JOIN r ON l.k = r.k ORDER BY 1, 2"),
            rows(&[
                &["n", "NULL"],
                &["x", "NULL"],
                &["y", "20"],
                &["y", "21"],
                &["z", "20"],
                &["z", "21"]
            ])
        );
        assert_eq!(
            run(&mut c, "SELECT a, b FROM l RIGHT JOIN r ON l.k = r.k ORDER BY 2, 1"),
            rows(&[
                &["y", "20"],
                &["z", "20"],
                &["y", "21"],
                &["z", "21"],
                &["NULL", "30"],
                &["NULL", "40"]
            ])
        );
        assert_eq!(
            run(&mut c, "SELECT a, b FROM l FULL JOIN r ON l.k = r.k ORDER BY 1, 2").len(),
            8
        );
        assert_eq!(
            run(&mut c, "SELECT a FROM l SEMI JOIN r ON l.k = r.k ORDER BY 1"),
            rows(&[&["y"], &["z"]])
        );
        assert_eq!(
            run(&mut c, "SELECT * FROM l ANTI JOIN r ON l.k = r.k ORDER BY 2"),
            rows(&[&["NULL", "n"], &["1", "x"]])
        );
        // a NULL only finds a NULL with IS NOT DISTINCT FROM
        assert_eq!(
            run(
                &mut c,
                "SELECT a, b FROM l JOIN r ON l.k IS NOT DISTINCT FROM r.k AND a = 'n'"
            ),
            rows(&[&["n", "40"]])
        );
    }

    #[test]
    fn join_predicates() {
        let mut c = join_tables();
        // the predicate decides what counts as a match, not what the join keeps
        assert_eq!(
            run(
                &mut c,
                "SELECT a, b FROM l LEFT JOIN r ON l.k = r.k AND b > 20 ORDER BY 1, 2"
            ),
            rows(&[&["n", "NULL"], &["x", "NULL"], &["y", "21"], &["z", "21"]])
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT a, b FROM l JOIN r ON l.k < r.k AND b < 30 ORDER BY 1, 2"
            ),
            rows(&[&["x", "20"], &["x", "21"]])
        );
        assert_eq!(
            run(&mut c, "SELECT a, b FROM l LEFT JOIN r ON false ORDER BY 1"),
            rows(&[&["n", "NULL"], &["x", "NULL"], &["y", "NULL"], &["z", "NULL"]])
        );
        assert_eq!(
            run(&mut c, "SELECT b FROM l RIGHT JOIN r ON l.k = 1 AND b = 30 ORDER BY 1"),
            rows(&[&["20"], &["21"], &["30"], &["40"]])
        );
    }

    #[test]
    fn using_and_natural() {
        let mut c = join_tables();
        assert_eq!(
            run(&mut c, "SELECT * FROM l JOIN r USING (k) ORDER BY a, b LIMIT 1"),
            rows(&[&["2", "y", "20"]])
        );
        assert_eq!(
            run(&mut c, "SELECT * FROM l NATURAL JOIN r ORDER BY a, b LIMIT 1"),
            rows(&[&["2", "y", "20"]])
        );
        // k is whichever side has it
        assert_eq!(
            run(
                &mut c,
                "SELECT k, a, b FROM l FULL JOIN r USING (k) WHERE b = 30 OR a = 'x' ORDER BY k"
            ),
            rows(&[&["1", "x", "NULL"], &["3", "NULL", "30"]])
        );
        assert_eq!(
            run(&mut c, "SELECT k FROM l RIGHT JOIN r USING (k) WHERE b = 30"),
            rows(&[&["3"]])
        );
        assert_eq!(
            run(&mut c, "SELECT k, count(*) FROM l JOIN r USING (k) GROUP BY k"),
            rows(&[&["2", "4"]])
        );
        run(&mut c, "CREATE TABLE t (k INTEGER, c INTEGER)");
        run(&mut c, "INSERT INTO t VALUES (2, 5)");
        assert_eq!(
            run(
                &mut c,
                "SELECT DISTINCT * FROM l JOIN r USING (k) JOIN t USING (k) WHERE a = 'y' AND b = 20"
            ),
            rows(&[&["2", "y", "20", "5"]])
        );
        // ON only sees the two sides of its join
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().message;
        let message = error(&mut c, "SELECT * FROM (l JOIN r ON t.k = l.k) JOIN t ON true");
        assert!(message.contains("Referenced table \"t\" not found"), "{message}");
        let message = error(&mut c, "SELECT * FROM l JOIN r USING (x)");
        assert_eq!(message, "Column \"x\" does not exist on left side of join!");
        let message = error(&mut c, "SELECT * FROM l NATURAL JOIN (SELECT 1 AS z) u");
        assert!(
            message.starts_with("No columns found to join on in NATURAL JOIN."),
            "{message}"
        );
        let message = error(&mut c, "SELECT * FROM l JOIN r ON sum(l.k) = 1");
        assert_eq!(message, "WHERE clause cannot contain aggregates!");
        // a column of the left side is a LATERAL reference, not a mistake
        let sorted = |c: &mut ClientContext, sql: &str| {
            let mut rows = run(c, sql);
            rows.sort();
            rows
        };
        assert_eq!(
            sorted(&mut c, "SELECT * FROM l, r JOIN t ON a = 'x'"),
            sorted(&mut c, "SELECT * FROM l, r, t WHERE a = 'x'")
        );
        assert_eq!(
            sorted(&mut c, "SELECT * FROM l, (SELECT l.k) s"),
            sorted(&mut c, "SELECT *, k FROM l")
        );
        assert_eq!(
            sorted(&mut c, "SELECT * FROM l, (SELECT 1 FROM r JOIN t ON a = 'x') s"),
            sorted(&mut c, "SELECT l.*, 1 FROM l, r, t WHERE a = 'x'")
        );
        // a duplicate alias only matters to a reference that could mean either table
        assert_eq!(
            run(&mut c, "SELECT t.x, t.y FROM (SELECT 1 x) t, (SELECT 2 y) t"),
            rows(&[&["1", "2"]])
        );
        assert_eq!(run(&mut c, "SELECT count(*) FROM t, t"), rows(&[&["1"]]));
        let message = error(&mut c, "SELECT t.k FROM t, t");
        assert!(message.contains("duplicate alias \"t\""), "{message}");
        // nothing refers to the USING column of a side the join drops
        assert_eq!(
            run(&mut c, "SELECT k FROM t SEMI JOIN (l JOIN r USING (k)) ON true"),
            rows(&[&["2"]])
        );
        // nested loops run in the order of the C++ baseline's cross product
        assert_eq!(
            run(
                &mut c,
                "SELECT x.k, y.k FROM (VALUES (1), (2)) x(k) JOIN (VALUES (1), (2)) y(k) ON x.k <> y.k"
            ),
            rows(&[&["2", "1"], &["1", "2"]])
        );
        let message = error(&mut c, "SELECT k FROM l, r");
        assert!(
            message.contains("Ambiguous reference to column name \"k\""),
            "{message}"
        );
    }

    #[test]
    fn joins_larger_than_a_vector() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        let count = "SELECT count(*), sum(a + b) FROM";
        assert_eq!(
            run(&mut c, &format!("{count} range(3000) x(a), range(5000) y(b)")),
            rows(&[&["15000000", "59985000000"]])
        );
        // one key matching more rows than fit a chunk, and a build side of many chunks
        assert_eq!(
            run(
                &mut c,
                &format!(
                    "{count} (SELECT a, 1 AS k FROM range(3000) t(a)) x JOIN (SELECT b, 1 AS k FROM range(5000) t(b)) y USING (k)"
                )
            ),
            rows(&[&["15000000", "59985000000"]])
        );
        // every row of both sides is unmatched in a chunk of its own
        assert_eq!(
            run(
                &mut c,
                "SELECT count(a), count(b) FROM range(5000) x(a) FULL JOIN range(5000, 12000) y(b) ON a = b"
            ),
            rows(&[&["5000", "7000"]])
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT count(*) FROM range(3000) x(a) JOIN range(3000) y(b) ON a < b"
            ),
            rows(&[&["4498500"]])
        );
        // LIMIT stops a cross product that would never finish
        assert_eq!(
            run(&mut c, "SELECT * FROM range(100000000) x, range(100000000) y LIMIT 2").len(),
            2
        );
    }

    #[test]
    fn views() {
        let mut c = join_tables();
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "CREATE VIEW v AS SELECT k + 1 AS j, a FROM l WHERE k = 1");
        assert_eq!(run(&mut c, "SELECT * FROM v"), rows(&[&["2", "x"]]));
        assert_eq!(run(&mut c, "SELECT x FROM v t(x)"), rows(&[&["2"]]));
        // a view sees later changes, and joins like a table
        run(&mut c, "INSERT INTO l VALUES (1, 'w')");
        assert_eq!(run(&mut c, "SELECT a FROM v ORDER BY a"), rows(&[&["w"], &["x"]]));
        assert_eq!(
            run(
                &mut c,
                "SELECT v.a, r.b FROM v JOIN r ON v.j = r.k AND r.b = 20 ORDER BY 1"
            ),
            rows(&[&["w", "20"], &["x", "20"]])
        );
        // views on views, and the column names of CREATE VIEW v (...)
        run(&mut c, "CREATE VIEW w (p) AS SELECT j, a FROM v");
        assert_eq!(
            run(&mut c, "SELECT p, a FROM w ORDER BY a LIMIT 1"),
            rows(&[&["2", "w"]])
        );
        assert_eq!(run(&mut c, "SELECT q FROM w z(q) LIMIT 1"), rows(&[&["2"]]));
        // tables and views share their names
        assert_eq!(
            error(&mut c, "CREATE TABLE v (i INTEGER)"),
            "Catalog Error: View with name \"v\" already exists!"
        );
        assert_eq!(
            error(&mut c, "CREATE VIEW l AS SELECT 1"),
            "Catalog Error: Table with name \"l\" already exists!"
        );
        assert_eq!(
            error(&mut c, "CREATE TABLE v AS SELECT 1"),
            "Catalog Error: View with name \"v\" already exists!"
        );
        assert_eq!(
            error(&mut c, "CREATE OR REPLACE VIEW l AS SELECT 1"),
            "Catalog Error: Existing object \"l\" is of type Table, trying to replace with type View"
        );
        assert_eq!(
            error(&mut c, "DROP TABLE v"),
            "Catalog Error: Existing object \"v\" is of type View, trying to drop type Table"
        );
        assert_eq!(
            error(&mut c, "DROP VIEW l"),
            "Catalog Error: Existing object \"l\" is of type Table, trying to drop type View"
        );
        assert_eq!(
            error(&mut c, "INSERT INTO v VALUES (1, 'a')"),
            "Catalog Error: v is not an table"
        );
        assert_eq!(
            error(&mut c, "CREATE VIEW b (x, y) AS SELECT 1"),
            "Binder Error: More VIEW aliases than columns in query result"
        );
        // IF NOT EXISTS never looks at the query of a view that exists; a new one must bind
        run(&mut c, "CREATE VIEW IF NOT EXISTS v AS SELECT * FROM nope");
        assert!(error(&mut c, "CREATE VIEW n AS SELECT * FROM nope").contains("does not exist"));
        // replacing a view with one reading itself only fails on use
        run(&mut c, "CREATE OR REPLACE VIEW w AS SELECT * FROM w");
        assert!(error(&mut c, "SELECT * FROM w").contains("infinite recursion detected"));
        run(&mut c, "DROP VIEW w");
        assert_eq!(
            error(&mut c, "DROP VIEW w"),
            "Catalog Error: View with name w does not exist!"
        );
        run(&mut c, "DROP VIEW IF EXISTS w");
        run(&mut c, "SET enable_view_dependencies = true");
        // with dependencies a view holds on to what it reads
        run(&mut c, "CREATE TABLE dep_t (i INTEGER)");
        run(&mut c, "CREATE VIEW d AS SELECT * FROM dep_t");
        assert!(error(&mut c, "DROP TABLE dep_t").contains("view \"d\" depends on table \"dep_t\""));
        run(&mut c, "DROP TABLE dep_t CASCADE");
        assert!(error(&mut c, "SELECT * FROM d").contains("does not exist"));
        run(&mut c, "SET enable_view_dependencies = false");
        // a view looks in its own schema first
        run(&mut c, "CREATE SCHEMA s");
        run(&mut c, "CREATE TABLE s.l (a VARCHAR)");
        run(&mut c, "INSERT INTO s.l VALUES ('in s')");
        run(&mut c, "CREATE VIEW s.sv AS SELECT a FROM l");
        assert_eq!(run(&mut c, "SELECT * FROM s.sv"), rows(&[&["in s"]]));
        assert!(error(&mut c, "DROP SCHEMA s").contains("view \"sv\" depends on schema \"s\""));
        run(&mut c, "DROP SCHEMA s CASCADE");
    }

    #[test]
    fn sequences() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "CREATE SEQUENCE s");
        assert_eq!(
            error(&mut c, "SELECT currval('s')"),
            "Sequence Error: currval: sequence is not yet defined in this session"
        );
        assert_eq!(
            run(&mut c, "SELECT nextval('s'), nextval('\"s\"')"),
            rows(&[&["1", "2"]])
        );
        assert_eq!(run(&mut c, "SELECT currval('main.s')"), rows(&[&["2"]]));
        // one value per row, and never folded away
        assert_eq!(
            run(&mut c, "SELECT nextval('s') FROM range(3) ORDER BY 1"),
            rows(&[&["3"], &["4"], &["5"]])
        );
        assert_eq!(run(&mut c, "SELECT nextval(NULL)"), rows(&[&["NULL"]]));
        assert_eq!(run(&mut c, "SELECT setval('s', 10)"), rows(&[&["10"]]));
        assert_eq!(run(&mut c, "SELECT nextval('s')"), rows(&[&["11"]]));
        assert_eq!(run(&mut c, "SELECT setval('s', 20, false)"), rows(&[&["20"]]));
        assert_eq!(run(&mut c, "SELECT nextval('s')"), rows(&[&["20"]]));
        // as a column default
        run(&mut c, "CREATE TABLE t (i BIGINT DEFAULT nextval('s'), j INTEGER)");
        run(&mut c, "INSERT INTO t (j) VALUES (1), (2)");
        assert_eq!(run(&mut c, "SELECT i FROM t ORDER BY 1"), rows(&[&["21"], &["22"]]));
        // bounds, cycles and negative increments
        run(&mut c, "CREATE SEQUENCE b MAXVALUE 2");
        run(&mut c, "SELECT nextval('b'), nextval('b')");
        assert_eq!(
            error(&mut c, "SELECT nextval('b')"),
            "Sequence Error: nextval: reached maximum value of sequence \"b\" (2)"
        );
        run(&mut c, "CREATE SEQUENCE r INCREMENT BY -1 MINVALUE 1 MAXVALUE 2 CYCLE");
        assert_eq!(
            run(&mut c, "SELECT nextval('r'), nextval('r'), nextval('r')"),
            rows(&[&["2", "1", "2"]])
        );
        assert_eq!(
            error(&mut c, "SELECT setval('b', 9)"),
            "Sequence Error: setval: value 9 is out of bounds for sequence \"b\" (1..2)"
        );
        // names
        assert_eq!(
            error(&mut c, "SELECT nextval('nope')"),
            "Catalog Error: Sequence with name nope does not exist!"
        );
        assert!(error(&mut c, "SELECT nextval('main..s')").contains("Zero-length"));
        assert!(error(&mut c, "SELECT nextval(a) FROM (VALUES ('s')) t(a)").contains("must be a constant expression"));
        assert_eq!(
            error(&mut c, "CREATE SEQUENCE s"),
            "Catalog Error: Sequence with name \"s\" already exists!"
        );
        run(&mut c, "CREATE SEQUENCE IF NOT EXISTS s");
        run(&mut c, "CREATE OR REPLACE SEQUENCE s");
        assert_eq!(run(&mut c, "SELECT nextval('s')"), rows(&[&["1"]]));
        run(&mut c, "DROP SEQUENCE s");
        assert_eq!(
            error(&mut c, "DROP SEQUENCE s"),
            "Catalog Error: Sequence with name s does not exist!"
        );
        run(&mut c, "DROP SEQUENCE IF EXISTS s");
    }

    #[test]
    fn macros() {
        let mut c = join_tables();
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "CREATE MACRO add1(a) AS a + 1");
        assert_eq!(run(&mut c, "SELECT add1(41)"), rows(&[&["42"]]));
        assert_eq!(
            run(&mut c, "SELECT add1(k), a FROM l WHERE add1(k) = 2"),
            rows(&[&["2", "x"]])
        );
        // arguments keep their own meaning: `b` here is the caller's, not the parameter
        run(&mut c, "CREATE MACRO sub(a, b) AS a - b");
        assert_eq!(
            run(&mut c, "SELECT sub(b + 1, 2) FROM r WHERE b = 20"),
            rows(&[&["19"]])
        );
        assert_eq!(run(&mut c, "SELECT sub(b, b) FROM (SELECT 7 AS b) t"), rows(&[&["0"]]));
        // the result is named after the call
        assert_eq!(c.query("SELECT add1(1)").unwrap().names, vec!["add1(1)"]);
        // aggregates and groups see through macros
        run(&mut c, "CREATE MACRO total(x) AS sum(x) + 1");
        assert_eq!(run(&mut c, "SELECT total(b) FROM r"), rows(&[&["112"]]));
        assert_eq!(
            run(
                &mut c,
                "SELECT add1(k), count(*) FROM r GROUP BY add1(k) ORDER BY 1 NULLS LAST"
            ),
            rows(&[&["3", "2"], &["4", "1"], &["NULL", "1"]])
        );
        // defaults, named arguments and overloads
        run(&mut c, "CREATE MACRO d(a, b := 10) AS a + b");
        assert_eq!(
            run(&mut c, "SELECT d(1), d(1, 2), d(1, b := 3)"),
            rows(&[&["11", "3", "4"]])
        );
        assert!(error(&mut c, "SELECT d(b := 6, 3)").contains("positional argument following named argument"));
        run(&mut c, "CREATE MACRO o(a) AS 1, (a, b) AS 2");
        assert_eq!(run(&mut c, "SELECT o(0), o(0, 0)"), rows(&[&["1", "2"]]));
        assert!(error(&mut c, "SELECT o(1, 2, 3)").contains("does not support the supplied arguments"));
        // typed parameters and return types
        run(&mut c, "CREATE MACRO t1(a INTEGER) AS a + 1, (a VARCHAR) AS 0");
        assert_eq!(run(&mut c, "SELECT t1(1), t1('x')"), rows(&[&["2", "0"]]));
        // a macro shadows a built-in function, which stays reachable through its schema
        run(&mut c, "CREATE MACRO \"sum\"(x) AS system.main.sum(x) + 100");
        assert_eq!(run(&mut c, "SELECT sum(b) FROM r"), rows(&[&["211"]]));
        run(&mut c, "DROP MACRO sum");
        // a macro calling itself ends
        run(&mut c, "CREATE MACRO m1(a) AS a");
        run(&mut c, "CREATE OR REPLACE MACRO m1(a) AS m1(a) + 1");
        assert!(error(&mut c, "SELECT m1(1)").contains("Max expression depth limit"));
        // table macros
        run(
            &mut c,
            "CREATE MACRO big(n) AS TABLE SELECT k, b FROM r WHERE b > n ORDER BY b",
        );
        assert_eq!(run(&mut c, "SELECT b FROM big(25)"), rows(&[&["30"], &["40"]]));
        assert_eq!(
            run(&mut c, "SELECT z.x FROM big(35) z(x, y) JOIN l ON true WHERE a = 'x'"),
            rows(&[&["NULL"]])
        );
        assert!(error(&mut c, "SELECT big(1)").contains("is a table function but it was used as a scalar function"));
        assert!(error(&mut c, "SELECT * FROM add1(1)").contains("with name add1 does not exist"));
        run(&mut c, "CREATE OR REPLACE MACRO big(n) AS TABLE SELECT * FROM big(n)");
        assert!(error(&mut c, "SELECT * FROM big(1)").contains("infinite recursion detected"));
        // checked when they are created
        assert!(error(&mut c, "CREATE MACRO bad(a) AS a + z").contains("\"z\" was not found because the FROM clause"));
        assert!(error(&mut c, "CREATE MACRO add1(a) AS a").contains("already exists"));
        assert!(error(&mut c, "CREATE MACRO dup(a) AS 1, (b) AS 2").contains("Ambiguity in macro overloads"));
        assert!(error(&mut c, "CREATE MACRO nc(a := nextval('s')) AS a").contains("does not exist"));
        // dropping
        assert_eq!(
            error(&mut c, "DROP MACRO TABLE add1"),
            "Catalog Error: Table Macro Function with name add1 does not exist!"
        );
        // a scalar and a table macro can share a name, and DROP MACRO takes the scalar one first
        run(&mut c, "CREATE MACRO twin() AS 1");
        run(&mut c, "CREATE MACRO twin() AS TABLE SELECT 2 AS i");
        assert_eq!(run(&mut c, "SELECT twin(), i FROM twin()"), rows(&[&["1", "2"]]));
        run(&mut c, "DROP MACRO twin");
        assert!(error(&mut c, "SELECT twin()").contains("is a table function"));
        assert_eq!(run(&mut c, "SELECT i FROM twin()"), rows(&[&["2"]]));
        run(&mut c, "DROP MACRO twin");
        run(&mut c, "DROP MACRO add1");
        assert_eq!(
            error(&mut c, "DROP MACRO add1"),
            "Catalog Error: Macro Function with name add1 does not exist!"
        );
        run(&mut c, "DROP MACRO IF EXISTS add1");
    }

    #[test]
    fn prepared_statements() {
        let mut c = join_tables();
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "PREPARE p AS SELECT a, $1 + k FROM l WHERE k = $2");
        assert_eq!(run(&mut c, "EXECUTE p(10, 1)"), rows(&[&["x", "11"]]));
        assert_eq!(run(&mut c, "EXECUTE p(20, 1 + 1) ").len(), 2);
        // it sees later changes
        run(&mut c, "INSERT INTO l VALUES (9, 'nine')");
        assert_eq!(run(&mut c, "EXECUTE p(0, 9)"), rows(&[&["nine", "9"]]));
        // through subqueries, and into INSERT
        run(&mut c, "PREPARE q AS SELECT * FROM (SELECT $1 AS x) t");
        assert_eq!(run(&mut c, "EXECUTE q('hi')"), rows(&[&["hi"]]));
        run(&mut c, "PREPARE i AS INSERT INTO l VALUES ($1, $2)");
        run(&mut c, "EXECUTE i(100, 'hundred')");
        assert_eq!(run(&mut c, "SELECT a FROM l WHERE k = 100"), rows(&[&["hundred"]]));
        // a repeated and a named parameter
        run(&mut c, "PREPARE n AS SELECT $v + $v");
        assert_eq!(run(&mut c, "EXECUTE n(v := 21)"), rows(&[&["42"]]));
        // `?` numbers in the order of the text, whichever way around FROM is
        run(
            &mut c,
            "PREPARE t AS SELECT ?::VARCHAR FROM (SELECT ?::INTEGER) x(i) WHERE i > ?::INTEGER",
        );
        assert_eq!(run(&mut c, "EXECUTE t('hello', 2, 1)"), rows(&[&["hello"]]));
        run(
            &mut c,
            "PREPARE f AS FROM (SELECT ?::INTEGER AS i) SELECT i, ?::VARCHAR",
        );
        assert_eq!(run(&mut c, "EXECUTE f(1, 'one')"), rows(&[&["1", "one"]]));
        // in LIMIT and OFFSET
        run(&mut c, "PREPARE o AS SELECT x FROM range(10) t(x) OFFSET ? LIMIT ?");
        assert_eq!(run(&mut c, "EXECUTE o(3, 1)"), rows(&[&["3"]]));
        assert!(error(&mut c, "PREPARE m AS SELECT $1, $name").contains("Mixing named and positional"));
        // without PREPARE there are no values
        assert!(error(&mut c, "SELECT ?").contains("Values were not provided"));
        // what cannot run says so when prepared, not with a confusing error when executed
        run(&mut c, "PREPARE u AS UPDATE l SET k = k + ? WHERE k = 1");
        assert_eq!(run(&mut c, "EXECUTE u(100)"), rows(&[&["1"]]));
        assert_eq!(run(&mut c, "SELECT count(*) FROM l WHERE k = 101"), rows(&[&["1"]]));
        run(&mut c, "UPDATE l SET k = 1 WHERE k = 101");
        // wrong arguments
        assert!(error(&mut c, "EXECUTE p(1)").contains("Values were not provided"));
        assert!(error(&mut c, "EXECUTE p(1, 2, 3)").contains("excess parameters"));
        // checked when prepared
        assert!(error(&mut c, "PREPARE bad AS SELECT * FROM nope").contains("does not exist"));
        // and gone once deallocated
        run(&mut c, "DEALLOCATE p");
        assert_eq!(
            error(&mut c, "EXECUTE p(1, 2)"),
            "Binder Error: Prepared statement \"p\" does not exist"
        );
        // from the API
        let prepared = c.prepare("SELECT b FROM r WHERE b = ?").unwrap();
        let result = c.execute_prepared(&prepared, &[Value::integer(30)]).unwrap();
        assert_eq!(result.value(0, 0), Value::integer(30));
        assert_eq!(
            c.execute_prepared(&prepared, &[Value::integer(1)]).unwrap().row_count(),
            0
        );
    }

    #[test]
    fn prepared_explain() {
        let mut c = join_tables();
        let text = |result: &MaterializedQueryResult, col: usize| result.value(col, 0).try_to_string().unwrap();
        // `Binder::Bind(ExplainStatement &)`: two VARCHAR columns, whatever is explained
        let prepared = c.prepare("EXPLAIN SELECT b FROM r WHERE b = ?").unwrap();
        let (names, types) = prepared.result_columns().unwrap();
        assert_eq!(names, ["explain_key", "explain_value"]);
        assert_eq!(types, [LogicalType::VARCHAR, LogicalType::VARCHAR]);
        assert_eq!(prepared.parameter_names(), ["1"]);
        // the plan is of the statement with the value bound
        let result = c.execute_prepared(&prepared, &[Value::integer(30)]).unwrap();
        assert_eq!(text(&result, 0), "physical_plan");
        assert!(text(&result, 1).contains("30"), "{}", text(&result, 1));
        assert!(
            c.execute_prepared(&prepared, &[])
                .unwrap_err()
                .to_string()
                .contains("Values were not provided")
        );
        // by name, and EXPLAIN ANALYZE, which runs it
        let prepared = c.prepare("EXPLAIN ANALYZE SELECT a FROM l WHERE k = $key").unwrap();
        let values = HashMap::from([("key".to_string(), Value::integer(2))]);
        let result = c.execute_prepared_named(&prepared, values).unwrap();
        assert_eq!(text(&result, 0), "analyzed_plan");
        // without parameters, and with an empty list of values
        let prepared = c.prepare("EXPLAIN SELECT 1").unwrap();
        assert_eq!(c.execute_prepared(&prepared, &[]).unwrap().row_count(), 1);
        // the statement explained is checked when prepared
        assert!(
            c.prepare("EXPLAIN SELECT * FROM nope")
                .unwrap_err()
                .to_string()
                .contains("does not exist")
        );
        // the grammar has no PREPARE ... AS EXPLAIN, as the C++ baseline's hasn't
        let error = c.query("PREPARE e AS EXPLAIN SELECT 1").unwrap_err().to_string();
        assert!(
            error.contains("EXPLAIN_STATEMENT is not a preparable statement"),
            "{error}"
        );
        // EXPLAIN EXECUTE of a prepared statement
        run(&mut c, "PREPARE s AS SELECT a FROM l WHERE k = ?");
        let prepared = c.prepare("EXPLAIN EXECUTE s(1)").unwrap();
        assert_eq!(text(&c.execute_prepared(&prepared, &[]).unwrap(), 0), "physical_plan");
    }

    #[test]
    fn transactions() {
        let db = DatabaseInstance::new();
        let mut c = ClientContext::new(db.clone());
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "CREATE TABLE t (i INTEGER NOT NULL)");
        run(&mut c, "INSERT INTO t VALUES (1)");
        // ROLLBACK takes back rows and catalog changes, and brings back what was dropped
        run(&mut c, "BEGIN TRANSACTION");
        run(&mut c, "INSERT INTO t VALUES (2)");
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["2"]]));
        run(&mut c, "CREATE TABLE gone (i INTEGER)");
        run(&mut c, "CREATE VIEW v AS SELECT 1");
        run(&mut c, "ROLLBACK");
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["1"]]));
        assert!(error(&mut c, "SELECT * FROM gone").contains("does not exist"));
        assert!(error(&mut c, "SELECT * FROM v").contains("does not exist"));
        run(&mut c, "BEGIN");
        run(&mut c, "DROP TABLE t");
        assert!(error(&mut c, "SELECT * FROM t").contains("does not exist"));
        run(&mut c, "ROLLBACK");
        assert_eq!(run(&mut c, "SELECT i FROM t"), rows(&[&["1"]]));
        // rows beyond a chunk go too, and appending goes on from there
        run(&mut c, "BEGIN");
        run(&mut c, "INSERT INTO t SELECT 5 FROM range(5000)");
        run(&mut c, "ROLLBACK");
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["1"]]));
        run(&mut c, "INSERT INTO t VALUES (2)");
        assert_eq!(run(&mut c, "SELECT i FROM t ORDER BY 1"), rows(&[&["1"], &["2"]]));
        // COMMIT keeps them
        run(&mut c, "BEGIN");
        run(&mut c, "INSERT INTO t VALUES (3)");
        run(&mut c, "COMMIT");
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["3"]]));
        // a failed statement outside of a transaction leaves nothing behind
        assert!(
            error(
                &mut c,
                "INSERT INTO t SELECT CASE WHEN x = 3000 THEN NULL ELSE 1 END FROM range(4000) r(x)"
            )
            .contains("NOT NULL")
        );
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["3"]]));
        // any error leaves only ROLLBACK, and COMMIT then rolls back
        for bad in [
            "SELECT * FROM nope",
            "INSER INTO t VALUES (1)",
            "INSERT INTO t VALUES (NULL)",
        ] {
            run(&mut c, "BEGIN");
            run(&mut c, "INSERT INTO t VALUES (4)");
            c.query(bad).unwrap_err();
            assert_eq!(
                error(&mut c, "SELECT 1"),
                "TransactionContext Error: Current transaction is aborted (please ROLLBACK)",
                "{bad}"
            );
            run(&mut c, "COMMIT");
            assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["3"]]));
        }
        // unless the policy spares what cannot have changed anything
        run(
            &mut c,
            "SET default_transaction_invalidation_policy = 'SYNTACTIC_ERRORS_DO_NOT_INVALIDATE'",
        );
        run(&mut c, "BEGIN");
        c.query("SELECT * FROM nope").unwrap_err();
        c.query("INSER INTO t").unwrap_err();
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["3"]]));
        c.query("INSERT INTO t VALUES (NULL)").unwrap_err();
        assert!(error(&mut c, "SELECT 1").contains("Current transaction is aborted"));
        run(&mut c, "ROLLBACK");
        run(&mut c, "RESET default_transaction_invalidation_policy");
        // misuse
        assert_eq!(
            error(&mut c, "COMMIT"),
            "TransactionContext Error: cannot commit - no transaction is active"
        );
        assert_eq!(
            error(&mut c, "ROLLBACK"),
            "TransactionContext Error: cannot rollback - no transaction is active"
        );
        run(&mut c, "BEGIN");
        assert_eq!(
            error(&mut c, "BEGIN"),
            "TransactionContext Error: cannot start a transaction within a transaction"
        );
        run(&mut c, "ROLLBACK");
        run(&mut c, "BEGIN TRANSACTION READ ONLY");
        assert!(error(&mut c, "INSERT INTO t VALUES (9)").contains("transaction is launched in read-only mode"));
        run(&mut c, "COMMIT");
        // a transaction sees what was there when it started, and others don't see what it did
        let mut other = ClientContext::new(db.clone());
        run(&mut c, "BEGIN");
        assert_eq!(run(&mut other, "SELECT count(*) FROM t"), rows(&[&["3"]]));
        run(&mut c, "INSERT INTO t VALUES (10)");
        assert_eq!(run(&mut other, "SELECT count(*) FROM t"), rows(&[&["3"]]));
        run(&mut other, "INSERT INTO t VALUES (9)");
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["4"]]));
        run(&mut c, "COMMIT");
        assert_eq!(run(&mut other, "SELECT count(*) FROM t"), rows(&[&["5"]]));
        run(&mut other, "DELETE FROM t WHERE i = 9");
        // a connection that goes away rolls back
        run(&mut other, "BEGIN");
        run(&mut other, "INSERT INTO t VALUES (11)");
        drop(other);
        assert_eq!(run(&mut c, "SELECT count(*) FROM t"), rows(&[&["4"]]));
        run(&mut c, "INSERT INTO t VALUES (12)");
    }

    #[test]
    fn column_references() {
        let mut c = join_tables();
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "CREATE SCHEMA s");
        run(&mut c, "CREATE TABLE s.l (k INTEGER)");
        run(&mut c, "INSERT INTO s.l VALUES (7)");
        // schema and catalog qualified
        assert_eq!(run(&mut c, "SELECT s.l.k FROM s.l"), rows(&[&["7"]]));
        assert_eq!(run(&mut c, "SELECT memory.s.l.k FROM s.l"), rows(&[&["7"]]));
        assert!(error(&mut c, "SELECT s.l.k FROM s.l t").contains("not found"));
        assert!(error(&mut c, "SELECT x.l.k FROM s.l").contains("not found"));
        // two tables of one name, told apart by their schema
        assert_eq!(
            run(&mut c, "SELECT main.l.a, s.l.k FROM main.l, s.l WHERE main.l.k = 1"),
            rows(&[&["x", "7"]])
        );
        assert_eq!(run(&mut c, "SELECT * FROM s.l, main.l WHERE main.l.k = 1").len(), 1);
        // rowid
        assert_eq!(
            run(&mut c, "SELECT rowid, a FROM l ORDER BY rowid"),
            rows(&[&["0", "x"], &["1", "y"], &["2", "z"], &["3", "n"]])
        );
        assert_eq!(run(&mut c, "SELECT a FROM l WHERE rowid = 2"), rows(&[&["z"]]));
        assert_eq!(run(&mut c, "SELECT l.rowid + 1 FROM l WHERE a = 'y'"), rows(&[&["2"]]));
        assert_eq!(c.query("SELECT * FROM l").unwrap().column_count(), 2);
        assert!(error(&mut c, "SELECT rowid FROM (SELECT 1) t").contains("not found"));
        assert!(error(&mut c, "SELECT rowid FROM l, r").contains("Ambiguous reference"));
        run(&mut c, "CREATE TABLE own (rowid VARCHAR)");
        run(&mut c, "INSERT INTO own VALUES ('mine')");
        assert_eq!(run(&mut c, "SELECT rowid FROM own"), rows(&[&["mine"]]));
        // rows of a later chunk
        run(&mut c, "CREATE TABLE big AS SELECT range AS i FROM range(5000)");
        assert_eq!(
            run(&mut c, "SELECT rowid, i FROM big WHERE i = 4097"),
            rows(&[&["4097", "4097"]])
        );
        // positions
        assert_eq!(run(&mut c, "SELECT #2 FROM l WHERE #1 = 1"), rows(&[&["x"]]));
        assert_eq!(
            run(&mut c, "SELECT #3 FROM (SELECT 1 a, 2 b) x, (SELECT 3 c) y"),
            rows(&[&["3"]])
        );
        assert_eq!(
            run(&mut c, "SELECT #1, count(*) FROM r WHERE #1 = 2 GROUP BY #1"),
            rows(&[&["2", "2"]])
        );
        assert!(error(&mut c, "SELECT #5 FROM l").contains("Positional reference 5 out of range (total 2 columns)"));
        // star modifiers
        assert_eq!(run(&mut c, "SELECT * EXCLUDE (k) FROM l WHERE k = 1"), rows(&[&["x"]]));
        assert_eq!(run(&mut c, "SELECT * EXCLUDE k FROM r WHERE b = 30"), rows(&[&["30"]]));
        assert_eq!(
            run(&mut c, "SELECT * REPLACE (k + 1 AS k) FROM l WHERE a = 'x'"),
            rows(&[&["2", "x"]])
        );
        let renamed = c.query("SELECT * RENAME (k AS key) FROM l").unwrap();
        assert_eq!(renamed.names, vec!["key", "a"]);
        assert_eq!(
            run(
                &mut c,
                "SELECT l.* EXCLUDE (a), r.b FROM l, r WHERE l.k = 1 AND r.b = 30"
            ),
            rows(&[&["1", "30"]])
        );
        assert!(error(&mut c, "SELECT * EXCLUDE (nope) FROM l").contains("in EXCLUDE list not found in FROM clause"));
        assert!(error(&mut c, "SELECT * REPLACE (1 AS nope) FROM l").contains("in REPLACE list not found"));
        assert!(error(&mut c, "SELECT * EXCLUDE (k, a) FROM l").contains("SELECT list is empty"));
        // names in messages
        assert!(error(&mut c, "SELECT k, sum(b) FROM r").contains("column \"k\" must appear in the GROUP BY clause"));
        assert!(error(&mut c, "INSERT INTO r VALUES (1)").contains("table \"r\" has 2 columns but 1 values"));
    }

    #[test]
    fn ordered_aggregates() {
        let mut c = join_tables();
        // the order is what makes this sum exact
        run(&mut c, "CREATE TABLE d (n DOUBLE)");
        run(&mut c, "INSERT INTO d VALUES (9007199254740992), (1), (1), (0)");
        assert_eq!(
            run(&mut c, "SELECT sum(n ORDER BY abs(n))::BIGINT FROM d"),
            rows(&[&["9007199254740994"]])
        );
        assert_eq!(run(&mut c, "SELECT first(b ORDER BY b DESC) FROM r"), rows(&[&["40"]]));
        assert_eq!(run(&mut c, "SELECT last(b ORDER BY b DESC) FROM r"), rows(&[&["20"]]));
        // per group, on another column, with NULLs where they are asked for
        assert_eq!(
            run(
                &mut c,
                "SELECT k, first(b ORDER BY b DESC) FROM r WHERE k = 2 GROUP BY k"
            ),
            rows(&[&["2", "21"]])
        );
        assert_eq!(
            run(&mut c, "SELECT first(b ORDER BY k NULLS FIRST) FROM r"),
            rows(&[&["40"]])
        );
        // with FILTER
        assert_eq!(
            run(
                &mut c,
                "SELECT first(b ORDER BY b) FILTER (WHERE b > 25), count(b ORDER BY b) FROM r"
            ),
            rows(&[&["30", "4"]])
        );
        assert_eq!(run(&mut c, "SELECT count(1 ORDER BY 1)"), rows(&[&["1"]]));
        // two aggregates that differ only in their order are not one
        assert_eq!(
            run(&mut c, "SELECT first(b ORDER BY b), first(b ORDER BY b DESC) FROM r"),
            rows(&[&["20", "40"]])
        );
        // more rows than a chunk
        assert_eq!(
            run(&mut c, "SELECT first(i ORDER BY i DESC) FROM range(5000) t(i)"),
            rows(&[&["4999"]])
        );
    }

    #[test]
    fn math_functions() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        assert_eq!(
            run(
                &mut c,
                "SELECT abs(1), abs(-1), abs(NULL), abs(-1.5), abs(-2.5::DOUBLE)"
            ),
            rows(&[&["1", "1", "NULL", "1.5", "2.5"]])
        );
        assert_eq!(run(&mut c, "SELECT abs(-0.0::DOUBLE)"), rows(&[&["0.0"]]));
        assert_eq!(
            c.query("SELECT abs(-2147483647 - 1)").unwrap_err().to_string(),
            "Out of Range Error: Overflow on abs(-2147483648)"
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT isnan('nan'::DOUBLE), isinf('inf'::DOUBLE), isfinite('inf'::FLOAT), isfinite(1.0::DOUBLE)"
            ),
            rows(&[&["true", "true", "false", "true"]])
        );
    }

    #[test]
    fn concat_operator() {
        let mut c = join_tables();
        assert_eq!(
            run(&mut c, "SELECT 'a' || 'b', 'n' || 1, 1 || 2, 'a' || NULL, NULL || NULL"),
            rows(&[&["ab", "n1", "12", "NULL", "NULL"]])
        );
        assert_eq!(
            run(&mut c, "SELECT a || ':' || k FROM l WHERE k = 1"),
            rows(&[&["x:1"]])
        );
        // a NULL in a column gives NULL for its row alone
        assert_eq!(
            run(&mut c, "SELECT k || a FROM l WHERE a IN ('x', 'n') ORDER BY a"),
            rows(&[&["NULL"], &["1x"]])
        );
        let result = c
            .query("SELECT 'long string past the inline limit ' || i FROM range(3000) t(i)")
            .unwrap();
        assert_eq!(
            result.value(0, 2999).try_to_string().unwrap(),
            "long string past the inline limit 2999"
        );
        assert_eq!(run(&mut c, "SELECT CAST(X'61' || X'62' AS VARCHAR)"), rows(&[&["ab"]]));
        assert_eq!(c.query("SELECT X'61' || X'62'").unwrap().types, vec![LogicalType::BLOB]);
        // OPERATOR() names the same function
        assert_eq!(run(&mut c, "SELECT 1 OPERATOR(main.+) 2"), rows(&[&["3"]]));
    }

    #[test]
    fn order_limit_distinct() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE t (a INTEGER, b VARCHAR)");
        run(
            &mut context,
            "INSERT INTO t VALUES (3, 'c'), (1, 'a'), (NULL, 'n'), (2, 'b'), (1, 'a')",
        );
        let col = |rows: Vec<Vec<String>>| rows.into_iter().map(|r| r.join(",")).collect::<Vec<_>>();
        assert_eq!(
            col(run(&mut context, "SELECT a FROM t ORDER BY a")),
            ["1", "1", "2", "3", "NULL"]
        );
        assert_eq!(
            col(run(&mut context, "SELECT a FROM t ORDER BY 1 DESC")),
            ["3", "2", "1", "1", "NULL"]
        );
        // ORDER BY a column that is not selected, by an alias and by an expression
        assert_eq!(
            col(run(&mut context, "SELECT b FROM t ORDER BY a DESC NULLS FIRST")),
            ["n", "c", "b", "a", "a"]
        );
        assert_eq!(
            col(run(&mut context, "SELECT a * 2 AS x FROM t WHERE x > 2 ORDER BY x")),
            ["4", "6"]
        );
        assert_eq!(
            col(run(&mut context, "SELECT a FROM t ORDER BY a + 1 LIMIT 2 OFFSET 1")),
            ["1", "2"]
        );
        assert_eq!(
            col(run(&mut context, "SELECT DISTINCT a, b FROM t ORDER BY ALL")),
            ["1,a", "2,b", "3,c", "NULL,n"]
        );
        run(&mut context, "SET default_null_order='nulls_first'");
        assert_eq!(
            col(run(&mut context, "SELECT a FROM t ORDER BY a LIMIT 2")),
            ["NULL", "1"]
        );
        run(&mut context, "RESET default_null_order");
        assert_eq!(col(run(&mut context, "SELECT a FROM t ORDER BY a LIMIT 1")), ["1"]);
        // a query reads the rows its table had when it started
        run(&mut context, "CREATE TABLE d (i INTEGER)");
        run(&mut context, "INSERT INTO d VALUES (1), (2)");
        for _ in 0..12 {
            run(&mut context, "INSERT INTO d FROM d");
        }
        assert_eq!(col(run(&mut context, "SELECT i FROM d LIMIT 1 OFFSET 8191")), ["2"]);
        assert!(run(&mut context, "SELECT i FROM d LIMIT 1 OFFSET 8192").is_empty());
        let err = context.query("SELECT a FROM t ORDER BY 3").unwrap_err().to_string();
        assert_eq!(err, "Binder Error: ORDER term out of range - should be between 1 and 1");
        let err = context.query("SELECT a FROM t LIMIT -1").unwrap_err().to_string();
        assert_eq!(err, "Binder Error: LIMIT/OFFSET cannot be negative");
    }

    #[test]
    fn grouping_sets() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE t (a INTEGER, b VARCHAR, v INTEGER)");
        run(
            &mut context,
            "INSERT INTO t VALUES (1, 'x', 10), (1, 'y', 20), (2, 'x', 5), (2, 'x', 5)",
        );
        let rows = |context: &mut ClientContext, sql: &str| {
            run(context, sql).into_iter().map(|r| r.join(",")).collect::<Vec<_>>()
        };
        // groups outside of a set are NULL, and aggregates still see their values
        assert_eq!(
            rows(
                &mut context,
                "SELECT a, b, sum(a), count(*) FROM t GROUP BY GROUPING SETS ((a), (b), ()) \
                 ORDER BY a NULLS LAST, b NULLS LAST"
            ),
            ["1,NULL,2,2", "2,NULL,4,2", "NULL,x,5,3", "NULL,y,1,1", "NULL,NULL,6,4"]
        );
        assert_eq!(
            rows(
                &mut context,
                "SELECT a, b, sum(v) FROM t GROUP BY ROLLUP (a, b) ORDER BY a NULLS LAST, b NULLS LAST"
            ),
            ["1,x,10", "1,y,20", "1,NULL,30", "2,x,10", "2,NULL,10", "NULL,NULL,40"]
        );
        assert_eq!(
            run(&mut context, "SELECT a, b, count(*) FROM t GROUP BY CUBE (a, b)").len(),
            8
        );
        // GROUPING has a bit per argument, the first one highest, set outside of the grouping set
        assert_eq!(
            rows(
                &mut context,
                "SELECT GROUPING(a), GROUPING(b), GROUPING(a, b), GROUPING_ID(b, a), GROUPING(), count(*) \
                 FROM t GROUP BY CUBE (a, b) HAVING a IS NULL OR b IS NULL"
            )
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
            ["0,1,1,2,1,2", "1,0,2,1,2,1", "1,0,2,1,2,3", "1,1,3,3,3,4"]
        );
        // DISTINCT, FILTER and ORDER BY aggregate per set
        assert_eq!(
            rows(
                &mut context,
                "SELECT a, count(DISTINCT v), count(*) FILTER (v > 5), first(v ORDER BY v DESC) \
                 FROM t GROUP BY ROLLUP (a) ORDER BY a NULLS LAST"
            ),
            ["1,2,2,20", "2,1,0,5", "NULL,3,2,20"]
        );
        // equal sets each give their rows
        assert_eq!(
            rows(&mut context, "SELECT count(*) FROM t GROUP BY GROUPING SETS ((), ())"),
            ["4", "4"]
        );
        // the set without groups has a row for no input, the others have none
        assert_eq!(
            rows(
                &mut context,
                "SELECT a, count(*) FROM t WHERE a > 5 GROUP BY ROLLUP (a)"
            ),
            ["NULL,0"]
        );
        assert!(run(&mut context, "SELECT a, count(*) FROM t WHERE a > 5 GROUP BY a").is_empty());
        // a grouping set that is all the groups is a plain GROUP BY
        assert_eq!(
            rows(
                &mut context,
                "SELECT a, GROUPING(a) FROM t GROUP BY GROUPING SETS ((a)) ORDER BY a"
            ),
            ["1,0", "2,0"]
        );
    }

    #[test]
    fn grouping_function_errors() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE t (a INTEGER, b INTEGER)");
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        assert_eq!(
            err(&mut context, "SELECT GROUPING(a) FROM t"),
            "Binder Error: GROUPING statement cannot be used without groups"
        );
        assert!(err(&mut context, "SELECT GROUPING(b) FROM t GROUP BY a").contains("must be a grouping column"));
        assert!(
            err(&mut context, "SELECT a FROM t WHERE GROUPING(a) = 0 GROUP BY a")
                .contains("GROUPING function is not supported here")
        );
        assert!(
            err(&mut context, "SELECT sum(GROUPING(a)) FROM t GROUP BY a")
                .contains("GROUPING function is not supported here")
        );
    }

    #[test]
    fn aggregates() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(
            &mut context,
            "CREATE TABLE t (g INTEGER, v INTEGER, s VARCHAR, d DOUBLE, m DECIMAL(4,1))",
        );
        run(
            &mut context,
            "INSERT INTO t VALUES (1, 10, 'a', 1.5, 1.5), (1, 20, 'b', 2.5, 2.5), (2, NULL, NULL, NULL, NULL), \
             (2, 5, 'c', 0.5, 0.5), (1, 10, 'a', 1.5, 1.5)",
        );
        let rows = |context: &mut ClientContext, sql: &str| {
            run(context, sql).into_iter().map(|r| r.join(",")).collect::<Vec<_>>()
        };
        assert_eq!(
            rows(
                &mut context,
                "SELECT count(*), count(v), sum(v), min(v), max(s), avg(v), sum(d), sum(m), avg(m) FROM t"
            ),
            ["5,4,45,5,c,11.25,6.0,6.0,1.5"]
        );
        assert_eq!(
            rows(
                &mut context,
                "SELECT g, sum(v), count(DISTINCT v) FROM t GROUP BY g ORDER BY g"
            ),
            ["1,40,2", "2,5,1"]
        );
        // groups by position and alias, HAVING, an expression over groups and aggregates
        assert_eq!(
            rows(
                &mut context,
                "SELECT g + 1 AS x, sum(v) * 2 FROM t GROUP BY x HAVING sum(v) > 10"
            ),
            ["2,80"]
        );
        assert_eq!(
            rows(&mut context, "SELECT g + 1, count(*) FROM t GROUP BY 1 ORDER BY 1"),
            ["2,3", "3,2"]
        );
        assert_eq!(
            rows(&mut context, "SELECT g, count(*) AS c FROM t GROUP BY ALL HAVING c > 2"),
            ["1,3"]
        );
        // ORDER BY an aggregate that is not selected
        assert_eq!(
            rows(&mut context, "SELECT g FROM t GROUP BY g ORDER BY count(*)"),
            ["2", "1"]
        );
        // FILTER, NULL groups, and aggregates over nothing
        assert_eq!(
            rows(&mut context, "SELECT count(*) FILTER (WHERE v > 5), first(s) FROM t"),
            ["3,a"]
        );
        assert_eq!(
            rows(&mut context, "SELECT s, count(*) FROM t GROUP BY s ORDER BY s"),
            ["a,2", "b,1", "c,1", "NULL,1"]
        );
        assert_eq!(
            rows(&mut context, "SELECT count(*), sum(v) FROM t WHERE g > 5"),
            ["0,NULL"]
        );
        assert!(run(&mut context, "SELECT g, sum(v) FROM t WHERE g > 5 GROUP BY g").is_empty());
        assert_eq!(rows(&mut context, "SELECT 1 FROM t GROUP BY ()"), ["1"]);
        // names compare case-insensitively, however they are qualified
        assert_eq!(
            rows(
                &mut context,
                "SELECT t.g AS g, count(*) FROM t GROUP BY G ORDER BY \"T\".\"G\""
            ),
            ["1,3", "2,2"]
        );
        assert_eq!(rows(&mut context, "SELECT '1e308'::FLOAT"), ["inf"]);
        context.query("CREATE TABLE c (s VARCHAR COLLATE nocase)").unwrap();
        context.query("INSERT INTO c VALUES ('Hello'), ('hello')").unwrap();
        assert_eq!(rows(&mut context, "SELECT count(*) FROM c WHERE s = 'HELLO'"), ["2"]);
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        assert_eq!(
            err(&mut context, "SELECT v, sum(v) FROM t"),
            "Binder Error: column \"v\" must appear in the GROUP BY clause or must be part of an aggregate function.\n\
             Either add it to the GROUP BY list, or use ANY_VALUE(\"v\") if the exact value of \"v\" is not important."
        );
        assert_eq!(
            err(&mut context, "SELECT g FROM t WHERE sum(v) > 1"),
            "Binder Error: WHERE clause cannot contain aggregates!"
        );
        assert_eq!(
            err(&mut context, "SELECT sum(sum(v)) FROM t"),
            "Binder Error: aggregate function calls cannot be nested"
        );
        assert_eq!(
            err(&mut context, "SELECT g FROM t GROUP BY g HAVING v > 1"),
            "Binder Error: column \"v\" must appear in the GROUP BY clause or be used in an aggregate function"
        );
    }

    #[test]
    fn expressions_and_sources() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let rows = |context: &mut ClientContext, sql: &str| {
            run(context, sql).into_iter().map(|r| r.join(",")).collect::<Vec<_>>()
        };
        assert_eq!(
            rows(&mut context, "SELECT 7 / 2, 7 // 2, 7 % 2, -7 % 2, 1.0 / 0"),
            ["3.5,3,1,-1,inf"]
        );
        assert_eq!(
            rows(
                &mut context,
                "SELECT CASE WHEN 1 > 2 THEN 'a' WHEN 2 > 1 THEN 'b' END, COALESCE(NULL, 2, 3), 2 BETWEEN 1 AND 3"
            ),
            ["b,2,true"]
        );
        assert_eq!(
            rows(&mut context, "SELECT 1 IN (1, 2), 3 NOT IN (1, 2), 1 IN (2, NULL)"),
            ["true,true,NULL"]
        );
        // range, subqueries, and early exit from an endless-looking range
        assert_eq!(
            rows(&mut context, "SELECT count(*), sum(range) FROM range(5)"),
            ["5,10"]
        );
        assert_eq!(
            rows(&mut context, "SELECT * FROM generate_series(1, 7, 3) t(x)"),
            ["1", "4", "7"]
        );
        assert_eq!(
            rows(&mut context, "SELECT i FROM range(100000000000) t(i) LIMIT 2"),
            ["0", "1"]
        );
        assert!(run(&mut context, "SELECT * FROM range(5, 1)").is_empty());
        assert_eq!(
            rows(
                &mut context,
                "SELECT x + 1 FROM (SELECT i * 2 AS x FROM range(3) t(i) ORDER BY i DESC LIMIT 2) s"
            ),
            ["5", "3"]
        );
        assert_eq!(
            rows(&mut context, "SELECT a, a_1 FROM (SELECT 1 AS a, 2 AS a)"),
            ["1,2"]
        );
        // CREATE TABLE AS, including reading the table it replaces
        assert_eq!(
            rows(
                &mut context,
                "CREATE TABLE t AS SELECT i, i % 2 AS odd FROM range(4) r(i)"
            ),
            ["4"]
        );
        assert_eq!(
            rows(&mut context, "SELECT odd, count(*) FROM t GROUP BY odd ORDER BY odd"),
            ["0,2", "1,2"]
        );
        run(
            &mut context,
            "CREATE OR REPLACE TABLE t AS SELECT i FROM t WHERE odd = 1",
        );
        assert_eq!(rows(&mut context, "SELECT i FROM t ORDER BY i"), ["1", "3"]);
        // an existing table is noticed before the query runs, as is LIMIT 0
        run(
            &mut context,
            "CREATE TABLE IF NOT EXISTS t AS SELECT i FROM range(10000000000000000) r(i)",
        );
        assert_eq!(
            context
                .query("CREATE TABLE t AS SELECT i FROM range(10000000000000000) r(i)")
                .unwrap_err()
                .to_string(),
            "Catalog Error: Table with name \"t\" already exists!"
        );
        assert!(
            run(
                &mut context,
                "SELECT * FROM (SELECT sum(i) FROM range(100000000000) r(i)) LIMIT 0"
            )
            .is_empty()
        );
        // an alias wins in HAVING, and a group alias may be used in an aggregate
        assert_eq!(
            rows(
                &mut context,
                "SELECT b, sum(a) AS a FROM (VALUES (1, 0), (1, 1)) v(a, b) GROUP BY b HAVING a > 0 ORDER BY ALL"
            ),
            ["0,1", "1,1"]
        );
        assert_eq!(
            rows(&mut context, "SELECT i % 2 AS k, sum(k) FROM t GROUP BY k"),
            ["1,2"]
        );
        assert_eq!(
            rows(&mut context, "SELECT i AS x FROM t ORDER BY alias.x DESC"),
            ["3", "1"]
        );
        let err = context
            .query("SET debug_window_mode='unknown'")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unrecognized value"), "{err}");
        // defaults, NOT NULL, schemas and DROP
        run(&mut context, "CREATE SCHEMA s");
        run(
            &mut context,
            "CREATE TABLE s.d (a INTEGER NOT NULL, b INTEGER DEFAULT 41 + 1, c INTEGER)",
        );
        run(&mut context, "INSERT INTO s.d (a) VALUES (1)");
        run(&mut context, "INSERT INTO s.d VALUES (2, DEFAULT, 3)");
        assert_eq!(
            rows(&mut context, "SELECT * FROM s.d ORDER BY a"),
            ["1,42,NULL", "2,42,3"]
        );
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        assert_eq!(
            err(&mut context, "INSERT INTO s.d (b) VALUES (1)"),
            "Constraint Error: NOT NULL constraint failed: d.a"
        );
        assert_eq!(
            err(&mut context, "SELECT 1 // 0"),
            "Invalid Input Error: Division by zero in expression (1 // 0). Use TRY(...) to return NULL for this \
             expression, or SET error_on_division_by_zero=false to return NULL for all divisions by zero."
        );
        assert_eq!(
            err(&mut context, "SELECT * FROM range(1, 2, 0)"),
            "Binder Error: interval cannot be 0!"
        );
        assert!(err(&mut context, "DROP SCHEMA s").starts_with("Dependency Error: Cannot drop entry \"s\""));
        run(&mut context, "DROP TABLE s.d");
        run(&mut context, "DROP SCHEMA s");
        run(&mut context, "DROP TABLE IF EXISTS nope");
        assert_eq!(
            err(&mut context, "DROP TABLE nope"),
            "Catalog Error: Table with name nope does not exist!"
        );
    }

    #[test]
    fn filtered_strings_read_the_right_rows() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE t (i INTEGER, s VARCHAR)");
        run(&mut context, "INSERT INTO t VALUES (1, '10'), (2, '20'), (3, '30')");
        // the filter leaves a dictionary vector, whose rows the cast has to follow
        assert_eq!(
            run(&mut context, "SELECT CAST(s AS INTEGER) FROM t WHERE i > 1"),
            vec![vec!["20"], vec!["30"]]
        );
        assert_eq!(
            run(&mut context, "SELECT s IS DISTINCT FROM '30' FROM t WHERE i > 1"),
            vec![vec!["true"], vec!["false"]]
        );
    }

    #[test]
    fn insert_casts_below_order_and_limit() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE t (i INTEGER)");
        // `range` is a BIGINT, and the root of the plan is no projection to put the cast in
        run(
            &mut context,
            "INSERT INTO t SELECT range FROM range(3) ORDER BY range DESC",
        );
        run(&mut context, "INSERT INTO t SELECT range FROM range(5) LIMIT 1");
        assert_eq!(
            run(&mut context, "SELECT i FROM t ORDER BY i"),
            [["0"], ["0"], ["1"], ["2"]]
        );
    }

    #[test]
    fn negative_nan_keeps_its_sign() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        assert_eq!(
            run(
                &mut context,
                "SELECT '-NaN'::DOUBLE::VARCHAR, '-NaN'::FLOAT::VARCHAR, 'NaN'::DOUBLE::VARCHAR, \
                 'NaN'::FLOAT::VARCHAR"
            ),
            [["-nan", "-nan", "nan", "nan"]]
        );
    }

    #[test]
    fn decimal_arithmetic_is_exact() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        assert_eq!(
            run(
                &mut context,
                "SELECT '0.543215432154321'::DECIMAL(15,15) + 10000::DECIMAL(20,15), \
                 '0.3'::DECIMAL(2,1) - '0.1'::DECIMAL(2,1), '0.1'::DECIMAL(2,1) * '0.2'::DECIMAL(2,1), \
                 -'0.5'::DECIMAL(2,1), +'0.5'::DECIMAL(2,1)"
            ),
            [["10000.543215432154321", "0.2", "0.02", "-0.5", "0.5"]]
        );
        assert_eq!(
            run(&mut context, "SELECT 12345678901111111 % 2.0, 10 % 2.4, -10.0 % 2.4"),
            [["1.0", "0.4", "-0.4"]]
        );
        // the required width exceeds the maximum decimal width: modulo falls back to DOUBLE
        let result = context
            .query(
                "SELECT 10000000000000000000000000000000000001::DECIMAL(38,0) % 0.00000000000000000000000000000000004",
            )
            .unwrap();
        assert_eq!(result.types[0], LogicalType::DOUBLE);
        let result = context.query("SELECT 1.5 + 1, 1.5 * 2, NULL + 1.5").unwrap();
        assert_eq!(result.types[0], LogicalType::decimal(12, 1));
        assert_eq!(result.types[1], LogicalType::decimal(12, 1));
    }

    #[test]
    fn decimal_overflow_matches_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let big = "99999999999999999999999999999999999999::DECIMAL(38,0)";
        let err = context.query(&format!("SELECT {big} + {big}")).unwrap_err().to_string();
        assert!(err.contains("Overflow in addition of DECIMAL(38) ("), "{err}");
        let err = context
            .query(&format!("SELECT -{big} - {big}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Overflow in subtract of DECIMAL(38) ("), "{err}");
        let err = context.query(&format!("SELECT {big} * {big}")).unwrap_err().to_string();
        assert!(err.contains("Overflow in multiplication of DECIMAL(38) ("), "{err}");
    }

    #[test]
    fn having_prefers_a_group_to_an_alias() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE t1 (a INTEGER)");
        run(&mut context, "INSERT INTO t1 VALUES (42), (84)");
        assert_eq!(
            run(&mut context, "SELECT a + 1 AS a FROM t1 GROUP BY a HAVING a = 42"),
            [["43"]]
        );
        run(&mut context, "CREATE TABLE t2 (a INTEGER)");
        run(&mut context, "INSERT INTO t2 VALUES (42), (84), (42)");
        assert_eq!(
            run(
                &mut context,
                "SELECT a AS b, sum(a) AS a FROM t2 GROUP BY b HAVING a = 42"
            ),
            [["42", "84"]]
        );
        // a name that is no group stays an alias
        assert_eq!(
            run(
                &mut context,
                "SELECT a, sum(a) AS s FROM t2 GROUP BY a HAVING s = 84 ORDER BY a"
            ),
            [["42", "84"], ["84", "84"]]
        );
    }

    #[test]
    fn scalar_casts_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        for (sql, expected) in [
            ("SELECT '1992-01-01 12:00:00'::DATE", "1992-01-01"),
            ("SELECT DATE '1992-01-01'::TIMESTAMP", "1992-01-01 00:00:00"),
            ("SELECT DATE 'infinity'::TIMESTAMP_MS", "infinity"),
            (
                "SELECT '2000-01-01 00:00:00.5'::TIMESTAMP::TIMESTAMP_S",
                "2000-01-01 00:00:01",
            ),
            ("SELECT '12:30:00+02'::TIMETZ::TIME", "12:30:00"),
            ("SELECT '12:30:00.123456789'::TIME_NS::TIME", "12:30:00.123457"),
            ("SELECT '1 day 2 hours'::INTERVAL", "1 day 02:00:00"),
            ("SELECT 'a\\x00b'::BLOB", "a\\x00b"),
            (
                "SELECT '6ba7b810-9dad-11d1-80b4-00c04fd430c8'::UUID",
                "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            ),
            (
                "SELECT '00000000-0000-0000-0000-000000000001'::UUID::BLOB::UUID",
                "00000000-0000-0000-0000-000000000001",
            ),
            ("SELECT typeof(1::TINYINT)", "TINYINT"),
            ("SELECT typeof(DATE '1992-01-01')", "DATE"),
            ("SELECT TRY_CAST(DATE '1992-01-01' AS INTEGER)", "NULL"),
            ("SELECT CAST(NULL::DATE AS INTEGER)", "NULL"),
            ("SELECT TRY_CAST('nonsense' AS TIMESTAMP)", "NULL"),
        ] {
            assert_eq!(run(&mut context, sql), [[expected]], "{sql}");
        }
        assert_eq!(
            err(&mut context, "SELECT 'nonsense'::DATE"),
            "Conversion Error: invalid date field format: \"nonsense\", expected format is (YYYY-MM-DD)\n\nLINE 1: SELECT 'nonsense'::DATE\n                         ^^^^^^"
        );
        assert_eq!(
            err(&mut context, "SELECT DATE '1992-01-01'::INTEGER"),
            "Conversion Error: Unimplemented type for cast (DATE -> INTEGER)\n\nLINE 1: SELECT DATE '1992-01-01'::INTEGER\n                                ^^^^^^^^^"
        );
        assert_eq!(
            err(&mut context, "SELECT 'nonsense'::UUID"),
            "Conversion Error: Could not convert string 'nonsense' to UUID\n\nLINE 1: SELECT 'nonsense'::UUID\n                         ^^^^^^"
        );
        assert_eq!(
            err(&mut context, "SELECT 'infinity'::TIMESTAMP::TIME"),
            "Conversion Error: Can't get TIME of infinite TIMESTAMP\n\nLINE 1: SELECT 'infinity'::TIMESTAMP::TIME\n                                    ^^^^^^"
        );
    }

    #[test]
    fn nested_types_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        for (sql, expected) in [
            ("SELECT [1, 2, NULL]", "[1, 2, NULL]"),
            ("SELECT ['a b', 'c, d', '']", "[a b, 'c, d', '']"),
            ("SELECT {'a': 1, 'b': 'x'}", "{'a': 1, 'b': x}"),
            ("SELECT row(1, 'x')", "(1, x)"),
            ("SELECT row(1)", "(1,)"),
            ("SELECT MAP {'a': 1}", "{a=1}"),
            ("SELECT array_value(1, 2)", "[1, 2]"),
            ("SELECT [1, 2]::BIGINT[2]", "[1, 2]"),
            ("SELECT '[1, NULL]'::INTEGER[]", "[1, NULL]"),
            ("SELECT '{a: 1}'::STRUCT(a INTEGER, b INTEGER)", "{'a': 1, 'b': NULL}"),
            ("SELECT '{a=1}'::MAP(VARCHAR, INTEGER)", "{a=1}"),
            ("SELECT TRY_CAST(['1', 'x'] AS INTEGER[])", "[1, NULL]"),
            ("SELECT {'a': 1, 'b': 2}::STRUCT(b VARCHAR)", "{'b': 2}"),
            ("SELECT [1, 2, 3][-1]", "3"),
            ("SELECT {'a': 1}['a']", "1"),
            ("SELECT MAP {'a': 1}['a']", "1"),
            ("SELECT typeof([1]::BIGINT[])", "BIGINT[]"),
            ("SELECT typeof({'a': 1})", "STRUCT(a INTEGER)"),
            ("SELECT 1::UNION(a INTEGER, b VARCHAR)", "1"),
            ("SELECT [[1, NULL]] = [[1, NULL]]", "true"),
            ("SELECT [1, 2] < [1, 3]", "true"),
            ("SELECT {'a': 1} = {'a': 2}", "false"),
        ] {
            assert_eq!(run(&mut context, sql), [[expected]], "{sql}");
        }
        run(
            &mut context,
            "CREATE TABLE t (s STRUCT(a INTEGER, b VARCHAR), l INTEGER[])",
        );
        run(&mut context, "INSERT INTO t VALUES ({'a': 1, 'b': 'x'}, [1, 2])");
        assert_eq!(run(&mut context, "SELECT s.a, t.s.b, l[2] FROM t"), [["1", "x", "2"]]);
        assert_eq!(
            err(&mut context, "SELECT [1, 2]::INTEGER[3]"),
            "Conversion Error: Cannot cast list with length 2 to array with length 3\n\nLINE 1: SELECT [1, 2]::INTEGER[3]\n                     ^^^^^^^^^^^^"
        );
        assert_eq!(
            err(&mut context, "SELECT map([1, 1], [2, 3])"),
            "Invalid Input Error: Map keys must be unique."
        );
    }

    #[test]
    fn types_and_enums_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        run(&mut context, "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')");
        run(&mut context, "CREATE TYPE name_t AS VARCHAR");
        run(&mut context, "CREATE TABLE t (m mood, n name_t)");
        run(
            &mut context,
            "INSERT INTO t VALUES ('happy', 'a'), ('sad', 'b'), (NULL, 'c')",
        );
        assert_eq!(
            run(&mut context, "SELECT m, typeof(m), typeof(n) FROM t WHERE m = 'happy'"),
            [["happy", "ENUM('sad', 'ok', 'happy')", "VARCHAR"]]
        );
        assert_eq!(
            run(&mut context, "SELECT m FROM t ORDER BY m DESC NULLS LAST"),
            [["happy"], ["sad"], ["NULL"]]
        );
        for (sql, expected) in [
            ("SELECT enum_first(NULL::mood)", "sad"),
            ("SELECT enum_last(NULL::mood)", "happy"),
            ("SELECT enum_range(NULL::mood)", "[sad, ok, happy]"),
            ("SELECT enum_code('ok'::mood)", "1"),
            ("SELECT enum_range_boundary('ok'::mood, NULL)", "[ok, happy]"),
            ("SELECT 'ok'::mood::VARCHAR", "ok"),
            ("SELECT TRY_CAST('x' AS mood)", "NULL"),
            ("SELECT 'a'::ENUM('a', 'b')", "a"),
            ("SELECT typeof('a'::ENUM('a', 'b'))", "ENUM('a', 'b')"),
            ("SELECT union_tag(1::UNION(a INTEGER, b VARCHAR))", "a"),
        ] {
            assert_eq!(run(&mut context, sql), [[expected]], "{sql}");
        }
        assert_eq!(
            err(&mut context, "SELECT 'x'::mood"),
            "Conversion Error: Could not convert string 'x' to ENUM('sad', 'ok', 'happy')\n\nLINE 1: SELECT 'x'::mood\n                  ^^^^^^"
        );
        assert_eq!(
            err(&mut context, "CREATE TYPE mood AS INTEGER"),
            "Catalog Error: Type with name \"mood\" already exists!"
        );
        assert_eq!(
            err(&mut context, "CREATE TYPE dup AS ENUM ('a', 'a')"),
            "Invalid Input Error: Attempted to create ENUM type with duplicate value a"
        );
        // a table depends on the user types of its columns, an alias of VARCHAR too
        assert!(err(&mut context, "DROP TYPE name_t").starts_with(
            "Dependency Error: Cannot drop entry \"name_t\" because there are entries that depend on it."
        ));
        run(&mut context, "DROP TABLE t");
        run(&mut context, "DROP TYPE name_t");
        assert_eq!(
            err(&mut context, "DROP TYPE name_t"),
            "Catalog Error: Type with name name_t does not exist!"
        );
    }

    #[test]
    fn bit_and_bignum_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        let huge = "340282366920938463463374607431768211456000";
        for (sql, expected) in [
            ("SELECT '0101'::BIT", "0101"),
            ("SELECT 'xFA'::BIT", "11111010"),
            ("SELECT '101'::BIT::INTEGER", "5"),
            ("SELECT 5::TINYINT::BIT", "00000101"),
            ("SELECT '0'::BIT < '10101010'::BIT", "true"),
            ("SELECT '101'::BIT & '110'::BIT", "100"),
            ("SELECT ~'101'::BIT", "010"),
            ("SELECT '1001'::BIT << 1", "0010"),
            ("SELECT bit_count('1101'::BIT)", "3"),
            ("SELECT get_bit('0110'::BIT, 2)", "1"),
            ("SELECT set_bit('0110'::BIT, 0, 1)", "1110"),
            ("SELECT bit_position('10'::BIT, '0010'::BIT)", "3"),
            ("SELECT bitstring('101', 5)", "00101"),
            ("SELECT '-0010'::BIGNUM", "-10"),
            ("SELECT '0.5'::BIGNUM", "1"),
            ("SELECT 1e3::BIGNUM", "1000"),
            (
                "SELECT 170141183460469231731687303715884105728000::BIGNUM // 1000",
                "170141183460469231731687303715884105728",
            ),
            (
                "SELECT 9223372036854775807::BIGNUM + 9223372036854775807::BIGNUM",
                "18446744073709551614",
            ),
            ("SELECT (-7)::BIGNUM % 2::BIGNUM", "-1"),
            ("SELECT 5::BIGNUM * 3", "15"),
            ("SELECT typeof(5::BIGNUM * 3)", "BIGNUM"),
            ("SELECT (-1)::BIGNUM < 1::BIGNUM", "true"),
            ("SELECT 300::BIGNUM::SMALLINT", "300"),
            ("SELECT TRY_CAST(300::BIGNUM AS TINYINT)", "NULL"),
        ] {
            assert_eq!(run(&mut context, sql), [[expected]], "{sql}");
        }
        assert_eq!(run(&mut context, &format!("SELECT {huge}")), [[huge]]);
        run(&mut context, "CREATE TABLE b (x BIGNUM)");
        run(&mut context, "INSERT INTO b VALUES (9223372036854775807), (2), (NULL)");
        assert_eq!(run(&mut context, "SELECT sum(x) FROM b"), [["9223372036854775809"]]);
        assert_eq!(
            err(&mut context, "SELECT '012'::BIT"),
            "Conversion Error: Invalid character encountered in string -> bit conversion: '2'"
        );
        assert_eq!(
            err(&mut context, "SELECT '101'::BIT & '11'::BIT"),
            "Invalid Input Error: Cannot AND bit strings of different sizes"
        );
        assert_eq!(
            err(&mut context, "SELECT 300::BIGNUM::TINYINT"),
            "Conversion Error: BIGNUM value 300 is out of range for type INT8\n\nLINE 1: SELECT 300::BIGNUM::TINYINT\n                          ^^^^^^^^^"
        );
        assert_eq!(
            err(&mut context, "SELECT 'x'::BIGNUM"),
            "Conversion Error: Could not convert string 'x' to BIGNUM\n\nLINE 1: SELECT 'x'::BIGNUM\n                  ^^^^^^^^"
        );
    }

    #[test]
    fn variants_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        for (sql, expected) in [
            ("SELECT VARIANT 'a'", "a"),
            ("SELECT 42::VARIANT::BIGINT", "42"),
            ("SELECT [1, 2]::VARIANT", "[1, 2]"),
            ("SELECT {'b': 1, 'a': 'x, y'}::VARIANT", "{'a': 'x, y', 'b': 1}"),
            ("SELECT ({'a': 42}::VARIANT).a::BIGINT", "42"),
            ("SELECT ([10, 20]::VARIANT)[2]::INTEGER", "20"),
            ("SELECT {'a': 'true'}::VARIANT::STRUCT(a BOOLEAN)", "{'a': true}"),
            ("SELECT '[1, 2]'::VARIANT::INTEGER[]", "[1, 2]"),
            ("SELECT MAP {'k': 1}::VARIANT::MAP(VARCHAR, INTEGER)", "{k=1}"),
            ("SELECT variant_typeof({'o': 1, 'l': 2}::VARIANT)", "OBJECT(l, o)"),
            ("SELECT variant_typeof([1, 2]::VARIANT)", "ARRAY(2)"),
            ("SELECT variant_typeof(1::VARIANT)", "INT32"),
            ("SELECT variant_typeof(1.5::VARIANT)", "DECIMAL(2, 1)"),
            ("SELECT variant_typeof(NULL::VARIANT)", "VARIANT_NULL"),
            ("SELECT variant_keys({'b': 1, 'a': 2}::VARIANT)", "[a, b]"),
            ("SELECT ({'a': NULL}::VARIANT).a IS NULL", "true"),
            ("SELECT TRY_CAST('hello'::VARIANT AS INTEGER)", "NULL"),
            ("SELECT typeof([1::VARIANT, 'a'])", "VARIANT[]"),
        ] {
            assert_eq!(run(&mut context, sql), [[expected]], "{sql}");
        }
        assert_eq!(
            err(&mut context, "SELECT {'a': 'x'}::VARIANT::STRUCT(a BOOLEAN)"),
            "Conversion Error: Can't convert VARIANT(VARCHAR) value 'x' to 'STRUCT(a BOOLEAN)'"
        );
        assert_eq!(
            err(&mut context, "SELECT {'a': 1}::VARIANT::STRUCT(b INTEGER)"),
            "Conversion Error: VARIANT(OBJECT(a)) is missing key 'b' to 'STRUCT(b INTEGER)'"
        );
    }

    #[test]
    fn helpers_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        for (sql, expected) in [
            ("SELECT repeat('ab', 2)", "abab"),
            ("SELECT repeat([1], 2)", "[1, 1]"),
            ("SELECT len([1, 2])", "2"),
            ("SELECT length('héllo')", "5"),
            ("SELECT strlen('héllo')", "6"),
            ("SELECT concat('a', NULL, 1)", "a1"),
            ("SELECT concat_ws(',', 'a', NULL, 'b')", "a,b"),
            ("SELECT list_concat([1], [2, 3])", "[1, 2, 3]"),
            ("SELECT array_to_string([1, NULL, 2], '-')", "1-2"),
            ("SELECT list_sort([3, NULL, 1])", "[1, 3, NULL]"),
            ("SELECT array_sort([3, 1], 'DESC', 'NULLS LAST')", "[3, 1]"),
            ("SELECT map_keys(MAP {'a': 1})", "[a]"),
            ("SELECT map_values(MAP {'a': 1})", "[1]"),
            ("SELECT cardinality(MAP {'a': 1})", "1"),
            ("SELECT map_from_entries([{'k': 'a', 'v': 1}])", "{a=1}"),
            ("SELECT if(1 = 1, 'y', 'n')", "y"),
            ("SELECT upper('ab'), lower('AB')", "AB"),
            ("SELECT 'abc' LIKE 'a%'", "true"),
            ("SELECT 'abc' NOT LIKE 'a_'", "true"),
            ("SELECT 'ABC' ILIKE 'a%'", "true"),
            ("SELECT sign(-5)", "-1"),
            ("SELECT to_days(2)", "2 days"),
            ("SELECT -INTERVAL 1 DAY", "-1 day"),
            ("SELECT [1, 2, 3, 4][2:3]", "[2, 3]"),
            ("SELECT [1, 2, 3][:-1]", "[1, 2, 3]"),
            ("SELECT [1, 2, 3, 4, 5][:-:-2]", "[5, 3, 1]"),
            ("SELECT 'hello'[2:3]", "el"),
            ("SELECT TRY(1 // 0)", "NULL"),
            ("SELECT TRY('x'::INTEGER)", "NULL"),
            ("SELECT TRY(CAST('3' AS INTEGER))", "3"),
        ] {
            assert_eq!(run(&mut context, sql)[0][0], expected, "{sql}");
        }
        run(&mut context, "CREATE TABLE t (i INTEGER, l INTEGER[])");
        run(&mut context, "INSERT INTO t VALUES (1, [10, 20]), (2, NULL), (3, [])");
        assert_eq!(
            run(&mut context, "SELECT i, unnest(l) FROM t ORDER BY 1, 2"),
            [["1", "10"], ["1", "20"]]
        );
        assert_eq!(
            run(&mut context, "SELECT unnest([1, 2]), unnest(['a'])"),
            [["1", "a"], ["2", "NULL"]]
        );
        // an UNNEST of an UNNEST is refused; the levels are asked for with `recursive` (`UnnestBinder`)
        assert_eq!(
            run(&mut context, "SELECT unnest([[1], [2]], recursive := true)"),
            [["1"], ["2"]]
        );
        assert!(context.query("SELECT unnest(unnest([[1], [2]]))").is_err());
        assert_eq!(
            run(&mut context, "SELECT list(i ORDER BY i DESC) FROM t"),
            [["[3, 2, 1]"]]
        );
        assert_eq!(
            err(&mut context, "SELECT 85070591730234615865843651857942052864 * 2"),
            "Out of Range Error: Overflow in multiplication of INT128 (85070591730234615865843651857942052864 * 2)!"
        );
        assert_eq!(
            err(&mut context, "SELECT 1 FROM t WHERE unnest(l) = 1"),
            "Binder Error: UNNEST not supported here"
        );
    }

    #[test]
    fn set_operations_and_ctes_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        run(&mut context, "CREATE TABLE a (x INTEGER)");
        run(&mut context, "CREATE TABLE b (x INTEGER)");
        run(&mut context, "INSERT INTO a VALUES (1), (1), (2), (NULL)");
        run(&mut context, "INSERT INTO b VALUES (1), (3), (NULL)");
        let rows = |context: &mut ClientContext, sql: &str| run(context, &format!("{sql} ORDER BY 1 NULLS LAST"));
        assert_eq!(
            rows(&mut context, "SELECT x FROM a UNION ALL SELECT x FROM b"),
            [["1"], ["1"], ["1"], ["2"], ["3"], ["NULL"], ["NULL"]]
        );
        assert_eq!(
            rows(&mut context, "SELECT x FROM a UNION SELECT x FROM b"),
            [["1"], ["2"], ["3"], ["NULL"]]
        );
        assert_eq!(rows(&mut context, "SELECT x FROM a EXCEPT SELECT x FROM b"), [["2"]]);
        assert_eq!(
            rows(&mut context, "SELECT x FROM a EXCEPT ALL SELECT x FROM b"),
            [["1"], ["2"]]
        );
        assert_eq!(
            rows(&mut context, "SELECT x FROM a INTERSECT SELECT x FROM b"),
            [["1"], ["NULL"]]
        );
        assert_eq!(
            rows(&mut context, "SELECT x FROM a INTERSECT ALL SELECT x FROM a"),
            [["1"], ["1"], ["2"], ["NULL"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT 1 AS p, 'a' AS q UNION ALL BY NAME SELECT 'b' AS q, 2 AS r ORDER BY q"
            ),
            [["1", "a", "NULL"], ["NULL", "b", "2"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT 1 AS v UNION ALL SELECT 2.5 ORDER BY v DESC LIMIT 1"
            ),
            [["2.5"]]
        );
        assert_eq!(
            run(
                &mut context,
                "WITH t(y) AS (SELECT 1), u AS (SELECT y + 1 AS z FROM t) SELECT y, z FROM t, u"
            ),
            [["1", "2"]]
        );
        // a CTE shadows a table, and does not see itself
        assert_eq!(
            run(&mut context, "WITH a AS (SELECT count(*) AS c FROM a) SELECT * FROM a"),
            [["4"]]
        );
        assert_eq!(
            run(
                &mut context,
                "WITH t AS (SELECT 1 AS v) SELECT v FROM (WITH t AS (SELECT 2 AS v) SELECT v FROM t) s"
            ),
            [["2"]]
        );
        assert_eq!(
            err(&mut context, "SELECT 1, 2 UNION ALL SELECT 1"),
            "Binder Error: Set operations can only apply to expressions with the same number of result columns"
        );
        assert_eq!(
            err(&mut context, "SELECT 1 AS a UNION ALL SELECT 2 ORDER BY nope"),
            "Binder Error: Could not ORDER BY column \"nope\": add the expression/function to every SELECT, or move \
             the UNION into a FROM clause."
        );
    }

    #[test]
    fn uncorrelated_subqueries_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        run(&mut context, "CREATE TABLE a (x INTEGER)");
        run(&mut context, "CREATE TABLE b (y INTEGER)");
        run(&mut context, "INSERT INTO a VALUES (1), (2), (3), (NULL)");
        run(&mut context, "INSERT INTO b VALUES (2), (4)");
        for (sql, expected) in [
            ("SELECT (SELECT max(y) FROM b)", "4"),
            ("SELECT (SELECT y FROM b WHERE y > 100)", "NULL"),
            ("SELECT EXISTS (SELECT 1 FROM b)", "true"),
            ("SELECT NOT EXISTS (SELECT 1 FROM b)", "false"),
            ("SELECT EXISTS (SELECT 1 FROM b WHERE y > 100)", "false"),
            ("SELECT 2 IN (SELECT y FROM b)", "true"),
            ("SELECT 3 IN (SELECT y FROM b)", "false"),
            ("SELECT 3 NOT IN (SELECT y FROM b)", "true"),
            ("SELECT NULL IN (SELECT y FROM b)", "NULL"),
            ("SELECT NULL IN (SELECT y FROM b WHERE y > 100)", "false"),
            ("SELECT 7 IN (SELECT x FROM a)", "NULL"),
            ("SELECT 1 IN (SELECT x FROM a)", "true"),
            ("SELECT 5 > ALL (SELECT y FROM b)", "true"),
            ("SELECT 3 > ALL (SELECT y FROM b)", "false"),
            ("SELECT 3 > ANY (SELECT y FROM b)", "true"),
            ("SELECT 5 > ALL (SELECT x FROM a)", "NULL"),
            ("SELECT 1 <> ANY (SELECT y FROM b)", "true"),
            ("SELECT TRY((SELECT y FROM b))", "NULL"),
        ] {
            assert_eq!(run(&mut context, sql), [[expected]], "{sql}");
        }
        assert_eq!(
            run(
                &mut context,
                "SELECT x FROM a WHERE x IN (SELECT y FROM b) OR x = (SELECT min(x) FROM a)"
            ),
            [["1"], ["2"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x FROM a WHERE x NOT IN (SELECT y FROM b) ORDER BY x"
            ),
            [["1"], ["3"]]
        );
        assert_eq!(
            err(&mut context, "SELECT (SELECT y FROM b)"),
            "Invalid Input Error: More than one row returned by a subquery used as an expression - scalar subqueries \
             can only return a single row.\n\nUse \"SET scalar_subquery_error_on_multiple_rows=false\" to revert to \
             previous behavior of returning a random row."
        );
        assert_eq!(
            err(&mut context, "SELECT (SELECT 1, 2)"),
            "Binder Error: Subquery returns 2 columns - expected 1"
        );
        assert_eq!(
            err(&mut context, "SELECT (SELECT nope FROM b) FROM a"),
            "Binder Error: Referenced column \"nope\" not found in FROM clause!\nCandidate bindings: \"x\"\n\nLINE 1: SELECT (SELECT nope FROM b) FROM a\n                       ^^^^"
        );
    }

    #[test]
    fn explain_matches_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE a AS SELECT i AS x FROM range(1000) t(i)");
        run(&mut context, "CREATE TABLE b AS SELECT i AS y FROM range(1000) t(i)");
        let explain =
            |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        let query = "SELECT x FROM a, b WHERE x = y ORDER BY x LIMIT 10";
        // operators are in title case, with their details and estimates
        let plan = explain(&mut context, query);
        for expected in [
            "Hash Join",
            "Join Type: INNER",
            "Conditions: x = y",
            "Order By: x ASC",
            "Top N",
            "Top: 10",
            "Seq Scan",
            "Table: memory.main.a",
            "Type: Sequential Scan",
            "~1,000 rows",
        ] {
            assert!(plan.contains(expected), "{expected} in {plan}");
        }
        assert!(!plan.contains("HASH_JOIN"), "{plan}");
        // one row is no plural
        assert!(explain(&mut context, "SELECT count(*) FROM a").contains("~1 row\n"));
        // the setting asks for the names as they are
        run(
            &mut context,
            "SET profiling_renderer_settings = MAP {'operator_casing': 'upper'}",
        );
        let plan = explain(&mut context, query);
        assert!(plan.contains("HASH_JOIN") && plan.contains("SEQ_SCAN"), "{plan}");
        // JSON has the names as they are, in any case, and a list for what has several lines
        run(&mut context, "RESET profiling_renderer_settings");
        let plan = explain(&mut context, &format!("(FORMAT JSON) {query}"));
        for expected in [
            "\"name\": \"HASH_JOIN\"",
            "\"Join Type\": \"INNER\"",
            "\"Estimated Cardinality\": \"1000\"",
            "\"children\": []",
        ] {
            assert!(plan.contains(expected), "{expected} in {plan}");
        }
        assert!(plan.starts_with('[') && plan.trim_end().ends_with(']'), "{plan}");
        let plan = explain(&mut context, "(FORMAT JSON) SELECT x, x + 1 FROM a");
        assert!(plan.contains("\"Projections\": [\"x\", \"(x + 1)\"]"), "{plan}");
        // the estimates in the logical plan
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        let plan = explain(&mut context, query);
        assert!(
            plan.contains("Comparison Join") && plan.contains("~1,000 rows"),
            "{plan}"
        );
        // what fails in a statement is not the renderer's: DML runs through it as well
        run(&mut context, "EXPLAIN DELETE FROM a WHERE x = 1");
        assert_eq!(run(&mut context, "SELECT count(*) FROM a"), [["1000"]]);
    }

    #[test]
    fn scan_filters_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(&mut context, "CREATE TABLE t (i INTEGER, j INTEGER, s VARCHAR)");
        run(
            &mut context,
            "INSERT INTO t SELECT r, r % 10, r::VARCHAR FROM range(5000) x(r)",
        );
        let explain =
            |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        // one column goes into the scan, and no operator is left
        let plan = explain(&mut context, "SELECT i FROM t WHERE j = 5");
        assert!(plan.contains("Filters: j = 5") && !plan.contains("Filter\n"), "{plan}");
        // each conjunct goes its own way: `i > j` with `j = 5` is `i > 5`, so all three go into the scan, in the
        // order the scan reads the columns
        let plan = explain(&mut context, "SELECT i FROM t WHERE j = 5 AND i > j AND s <> '55'");
        assert!(plan.contains("Filters: i > 5,\nj = 5,\ns != '55'"), "{plan}");
        assert!(!plan.contains("Filter\n"), "{plan}");
        // and an OR on one column is one filter, without parentheses around all of it
        let plan = explain(&mut context, "SELECT i FROM t WHERE j = 5 OR j = 6");
        assert!(!plan.contains("Filter\n"), "{plan}");
        // the answers stay, across the chunks a filter empties
        for (sql, count) in [
            ("SELECT count(*) FROM t WHERE j = 5", "500"),
            ("SELECT count(*) FROM t WHERE i = 4999", "1"),
            ("SELECT count(*) FROM t WHERE i >= 2048 AND i < 2050", "2"),
            ("SELECT count(*) FROM t WHERE i < 0", "0"),
            ("SELECT count(*) FROM t WHERE j = 5 AND i > j", "499"),
            ("SELECT count(*) FROM t WHERE j IS NULL", "0"),
        ] {
            assert_eq!(run(&mut context, sql), [[count]], "{sql}");
        }
        // what the filter does not output still counts, and rowids are those of the table
        assert_eq!(run(&mut context, "SELECT rowid FROM t WHERE i = 3000"), [["3000"]]);
        run(&mut context, "UPDATE t SET j = 100 WHERE i = 4000");
        assert_eq!(run(&mut context, "SELECT i FROM t WHERE j = 100"), [["4000"]]);
        run(&mut context, "DELETE FROM t WHERE i >= 10");
        assert_eq!(run(&mut context, "SELECT count(*) FROM t"), [["10"]]);
        // what can fail goes into the scan only as the one filter there is (`PushdownGet`)
        let plan = explain(&mut context, "SELECT i FROM t WHERE s::INTEGER = 3");
        assert!(!plan.contains("Filter\n") && plan.contains("Filters:"), "{plan}");
        let plan = explain(&mut context, "SELECT i FROM t WHERE s::INTEGER = 3 AND i > j");
        assert!(
            plan.contains("Filter\n") && plan.contains("CAST(s AS INTEGER) = 3"),
            "{plan}"
        );
        // what differs per call, or reads the query around it, stays an operator
        let plan = explain(&mut context, "SELECT i FROM t WHERE i < random() * 100");
        assert!(plan.contains("Filter\n"), "{plan}");
        let rows = run(
            &mut context,
            "SELECT i FROM t t1 WHERE EXISTS (SELECT 1 FROM t t2 WHERE t2.i = t1.i AND t2.j > 8) ORDER BY i",
        );
        assert_eq!(rows, [["9"]]);
        // a filter that keeps all rows leaves the estimate alone
        run(&mut context, "SET disabled_optimizers = 'statistics_propagation'");
        let plan = explain(&mut context, "SELECT i FROM t WHERE i IS NOT NULL");
        assert!(plan.contains("~10 rows"), "{plan}");
    }

    #[test]
    fn date_part_and_equal_or_null_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(&mut context, "CREATE TABLE d (t TIMESTAMP)");
        run(&mut context, "INSERT INTO d VALUES ('2024-03-05 06:07:08.5'), (NULL)");
        let explain =
            |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        // the plan is that of the function, and the value that of date_part
        let plan = explain(&mut context, "SELECT EXTRACT(year FROM t) FROM d");
        assert!(plan.contains("year(t)") && !plan.contains("date_part"), "{plan}");
        for (part, value) in [
            ("year", "2024"),
            ("yr", "2024"),
            ("month", "3"),
            ("day", "5"),
            ("decade", "202"),
            ("century", "21"),
            ("millennium", "3"),
            ("quarter", "1"),
            ("week", "10"),
            ("dow", "2"),
            ("isodow", "2"),
            ("doy", "65"),
            ("hour", "6"),
            ("minute", "7"),
            ("second", "8"),
            ("millisecond", "8500"),
            ("microsecond", "8500000"),
        ] {
            let sql = format!("SELECT date_part('{part}', t) FROM d WHERE t IS NOT NULL");
            assert_eq!(run(&mut context, &sql), [[value]], "{sql}");
        }
        // a type the function has no overload for keeps date_part, as a cast would round it
        let sql = "SELECT date_part('microsecond', TIMESTAMP_NS '2020-01-01 01:23:45.123456789')";
        assert_eq!(run(&mut context, sql), [["45123456"]]);
        run(&mut context, "CREATE TABLE ns (t TIMESTAMP_NS)");
        run(&mut context, "INSERT INTO ns VALUES ('2020-01-01 01:23:45.123456789')");
        // `GetTimePartFunction` has a TIMESTAMP_NS overload, so this is microsecond, exactly
        let sql = "SELECT EXTRACT(microseconds FROM t) FROM ns";
        assert!(explain(&mut context, sql).contains("microsecond(t)"), "{sql}");
        assert_eq!(run(&mut context, sql), [["45123456"]]);
        // NULL stays, and a constant part binds the part's own function, epoch too
        assert_eq!(run(&mut context, "SELECT year(t) FROM d WHERE t IS NULL"), [["NULL"]]);
        let plan = explain(&mut context, "SELECT date_part('epoch', t) FROM d");
        assert!(plan.contains("epoch(t)"), "{plan}");
        // a specifier nobody knows fails as it did
        let error = context.query("SELECT date_part('nonsense', t) FROM d").unwrap_err();
        assert!(error.to_string().contains("not recognized"), "{error}");
        run(&mut context, "CREATE TABLE n (a INTEGER, b INTEGER)");
        run(
            &mut context,
            "INSERT INTO n VALUES (1, 1), (1, 2), (0, NULL), (NULL, NULL)",
        );
        // both orders, and on the conjunct of a filter too
        for sql in [
            "SELECT count(*) FROM n WHERE a = b OR (a IS NULL AND b IS NULL)",
            "SELECT count(*) FROM n WHERE (b IS NULL AND a IS NULL) OR a = b",
        ] {
            assert!(explain(&mut context, sql).contains("IS NOT DISTINCT FROM"), "{sql}");
            assert_eq!(run(&mut context, sql), [["2"]], "{sql}");
        }
        let sql = "SELECT count(*) FROM n WHERE (a = b OR (a IS NULL AND b IS NULL)) AND a IS NULL";
        assert!(explain(&mut context, sql).contains("IS NOT DISTINCT FROM"), "{sql}");
        assert_eq!(run(&mut context, sql), [["1"]]);
        // as a value the two differ, for a value and a NULL
        let sql = "SELECT a = b OR (a IS NULL AND b IS NULL) FROM n";
        assert!(!explain(&mut context, sql).contains("DISTINCT"), "{sql}");
        assert_eq!(run(&mut context, sql), [["true"], ["false"], ["NULL"], ["true"]]);
        // other columns under IS NULL are something else
        let sql = "SELECT count(*) FROM n WHERE a = b OR (a IS NULL AND a IS NULL)";
        assert!(!explain(&mut context, sql).contains("DISTINCT"), "{sql}");
        assert_eq!(run(&mut context, sql), [["2"]]);
        // and between tables it makes a hash join with NULLs as equal
        let sql = "SELECT count(*) FROM n x, n y WHERE x.b = y.b OR (x.b IS NULL AND y.b IS NULL)";
        let plan = explain(&mut context, sql);
        assert!(
            plan.contains("IS NOT DISTINCT FROM") && plan.contains("Comparison Join"),
            "{plan}"
        );
        assert_eq!(run(&mut context, sql), [["6"]]);
    }

    #[test]
    fn zone_maps_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        // five row groups, with values that rise with the row
        run(
            &mut context,
            "CREATE TABLE t AS SELECT i AS x, CASE WHEN i < 122880 THEN NULL ELSE i END AS n, \
             'k' || lpad(i::VARCHAR, 7, '0') AS s, DATE '2000-01-01' + (i // 1000)::INTEGER AS d \
             FROM range(500000) r(i)",
        );
        let scanned = |context: &mut ClientContext, filter: &str| {
            let sql = format!("EXPLAIN ANALYZE SELECT sum(x) FROM t WHERE {filter}");
            let plan = flat_plan(&run(context, &sql)[0][1]);
            let line = plan.lines().find(|line| line.contains("Row Groups Scanned"));
            let line = line.unwrap_or_else(|| panic!("{sql}: {plan}"));
            let count = |c: &mut ClientContext| run(c, &format!("SELECT count(*) FROM t WHERE {filter}"))[0][0].clone();
            (line.trim().replace("Row Groups Scanned: ", ""), count(context))
        };
        // the rows are counted by hand; the groups by which of 122880 they fall in
        for (filter, groups, rows) in [
            ("x < 100", "1 / 5", "100"),
            ("x >= 491520", "1 / 5", "8480"),
            ("x = 250000", "1 / 5", "1"),
            ("x BETWEEN 122880 AND 245759", "1 / 5", "122880"),
            ("x BETWEEN 122879 AND 122880", "2 / 5", "2"),
            ("x = 10 OR x = 400000", "2 / 5", "2"),
            ("x IN (10, 11, 400000)", "2 / 5", "3"),
            ("x > 100 AND x < 200", "1 / 5", "99"),
            ("x <> 5", "5 / 5", "499999"),
            ("x % 7 = 5 OR x = 6", "5 / 5", "71429"),
            // strings, dates, NULLs and functions that keep the order
            ("s = 'k0250000'", "1 / 5", "1"),
            ("s < 'k0000100'", "1 / 5", "100"),
            ("d = DATE '2000-01-02'", "1 / 5", "1000"),
            ("n IS NULL", "1 / 5", "122880"),
            ("n IS NOT NULL", "4 / 5", "377120"),
            ("x::BIGINT > 499990", "1 / 5", "9"),
            ("floor(x::DOUBLE) > 495000", "1 / 5", "4999"),
            ("floor(x::DOUBLE) >= 245760", "3 / 5", "254240"),
            ("year(d) > 2000", "3 / 5", "134000"),
            ("year(d) = 2000", "3 / 5", "366000"),
            ("rowid > 491520", "1 / 5", "8479"),
        ] {
            assert_eq!(
                scanned(&mut context, filter),
                (groups.to_string(), rows.to_string()),
                "{filter}"
            );
        }
        // a change shows at once, in the group it lands in and in the ones it leaves
        run(&mut context, "UPDATE t SET x = -5 WHERE x = 300000");
        assert_eq!(scanned(&mut context, "x < 0"), ("1 / 5".to_string(), "1".to_string()));
        assert_eq!(
            scanned(&mut context, "x = 300000"),
            ("1 / 5".to_string(), "0".to_string())
        );
        run(&mut context, "INSERT INTO t VALUES (9999999, NULL, 'z', NULL)");
        assert_eq!(
            scanned(&mut context, "x = 9999999"),
            ("1 / 5".to_string(), "1".to_string())
        );
        run(&mut context, "BEGIN");
        run(&mut context, "UPDATE t SET x = 7777777 WHERE x = 5");
        // the last group goes up to 9999999 now, so it may hold this value too
        assert_eq!(
            scanned(&mut context, "x = 7777777"),
            ("2 / 5".to_string(), "1".to_string())
        );
        run(&mut context, "ROLLBACK");
        assert_eq!(scanned(&mut context, "x = 7777777").1, "0");
        assert_eq!(scanned(&mut context, "x = 5").1, "1");
        run(&mut context, "DELETE FROM t WHERE x < 491520");
        assert_eq!(
            run(&mut context, "SELECT count(*) FROM t WHERE x >= 491520"),
            [["8481"]]
        );
    }

    #[test]
    fn running_min_and_max_take_time_of_the_order_of_their_rows() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        // encoding all of the input for each frame would never get through this many rows
        let rows = run(
            &mut context,
            "SELECT count(*), min(lo), max(hi), count(s) FROM (
                SELECT min(n) OVER w AS lo, max(n) OVER w AS hi, max(s) OVER w AS s FROM (
                    SELECT i, CASE WHEN i % 5 = 0 THEN NULL ELSE i END AS n,
                           CASE WHEN i < 3 THEN NULL ELSE i::VARCHAR END AS s
                    FROM range(200000) t(i)
                ) WINDOW w AS (ORDER BY i ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW))",
        );
        assert_eq!(rows, [["200000", "1", "199999", "199997"]]);
        // nor could each of many partitions encode all of the input
        let rows = run(
            &mut context,
            "SELECT count(*), sum(hi), count(DISTINCT n) FROM (
                SELECT max(i) OVER w AS hi, count(DISTINCT i % 3) OVER w AS n FROM range(200000) t(i)
                WINDOW w AS (PARTITION BY i // 2 ORDER BY i ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW))",
        );
        assert_eq!(rows, [["200000", "19999900000", "2"]]);
        // a frame that moves still gets the extreme of its own rows, NULLs left out
        let rows = run(
            &mut context,
            "SELECT i, min(n) OVER w, max(n) OVER w, max(n) FILTER (WHERE n < 3) OVER w
             FROM (VALUES (0, 5), (1, NULL), (2, 1), (3, 9), (4, NULL)) t(i, n)
             WINDOW w AS (ORDER BY i ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) ORDER BY i",
        );
        assert_eq!(
            rows,
            [
                ["0", "5", "5", "NULL"],
                ["1", "5", "5", "NULL"],
                ["2", "1", "1", "1"],
                ["3", "1", "9", "1"],
                ["4", "9", "9", "NULL"],
            ]
        );
    }

    #[test]
    fn top_n_gives_the_rows_of_a_sort() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(
            &mut context,
            "CREATE TABLE t AS SELECT i, i % 7 AS g, CASE WHEN i % 5 = 0 THEN NULL ELSE i END AS n FROM range(200000) t(i)",
        );
        let plan = |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        let sorted = |context: &mut ClientContext, order: &str, limit: usize, offset: usize| {
            let rows = run(context, &format!("SELECT i FROM t ORDER BY {order}"));
            rows[offset.min(rows.len())..(offset + limit).min(rows.len())].to_vec()
        };
        // what is limited comes out as from a sort, ties in input order included
        for (order, limit, offset) in [
            ("g, i DESC", 5, 0),
            ("g DESC", 5, 3),
            ("n DESC NULLS FIRST, i", 4, 2),
            ("n NULLS LAST, i", 3, 39990),
            ("g", 3, 199998),
            ("g", 3, 300000),
        ] {
            let sql = format!("SELECT i FROM t ORDER BY {order} LIMIT {limit} OFFSET {offset}");
            assert_eq!(plan(&mut context, &sql).contains("Top N"), offset < 5000, "{sql}");
            assert_eq!(
                run(&mut context, &sql),
                sorted(&mut context, order, limit, offset),
                "{sql}"
            );
        }
        // more rows than it buffers at once, with the first ones arriving last
        let sql = "SELECT i FROM t ORDER BY i DESC LIMIT 2 OFFSET 1";
        assert_eq!(run(&mut context, sql), [["199998"], ["199997"]]);
        // it goes through projections, also of a subquery
        let sql = "SELECT i + 1 FROM (SELECT i, g FROM t ORDER BY i) LIMIT 2";
        assert!(plan(&mut context, sql).contains("Top N"));
        assert_eq!(run(&mut context, sql), [["1"], ["2"]]);
        // these are no Top-N: without a limit, without an order, and a limit too large to gain
        let sql = "SELECT i FROM t ORDER BY i OFFSET 3";
        assert!(!plan(&mut context, sql).contains("Top N"));
        assert!(!plan(&mut context, "SELECT i FROM t LIMIT 3").contains("Top N"));
        assert!(!plan(&mut context, "SELECT i FROM t ORDER BY i LIMIT 100000").contains("Top N"));
        assert_eq!(
            run(&mut context, "SELECT i FROM t ORDER BY i LIMIT 0"),
            Vec::<Vec<String>>::new()
        );
        // a small limit goes below a projection, unless an offset would skip what is volatile
        let below = plan(&mut context, "SELECT i + 1 FROM t LIMIT 2");
        assert!(below.find("Projection") < below.find("Limit"), "{below}");
        let above = plan(&mut context, "SELECT random() FROM t LIMIT 2 OFFSET 1");
        assert!(above.find("Limit") < above.find("Projection"), "{above}");
        assert_eq!(
            run(&mut context, "SELECT i + 1 FROM t LIMIT 2 OFFSET 1"),
            [["2"], ["3"]]
        );
        // count of a column without NULLs reads no column, and with NULLs it still counts them
        run(
            &mut context,
            "CREATE TABLE c (a INTEGER NOT NULL, b INTEGER, s VARCHAR)",
        );
        run(
            &mut context,
            "INSERT INTO c VALUES (1, NULL, 'x'), (2, 2, 'x'), (3, 3, 'y')",
        );
        let sql = "SELECT s, count(a), count(b) FROM c GROUP BY s ORDER BY s";
        assert_eq!(run(&mut context, sql), [["x", "2", "1"], ["y", "1", "1"]]);
        assert!(!plan(&mut context, "SELECT count(a) FROM c").contains("count(a)"));
        let sql = "SELECT count(DISTINCT a), count(a) FILTER (WHERE a > 1) FROM c";
        assert_eq!(run(&mut context, sql), [["3", "2"]]);
        assert_eq!(run(&mut context, "SELECT count(b) FROM c WHERE b > 0"), [["2"]]);
        let sql = "SELECT count(c2.a) FROM c c1 LEFT JOIN c c2 ON c1.a = c2.b";
        assert_eq!(run(&mut context, sql), [["2"]]);
    }

    #[test]
    fn analyze_checks_its_table() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE t (i INTEGER)");
        run(&mut context, "CREATE VIEW v AS SELECT * FROM t");
        for sql in ["ANALYZE", "VACUUM", "VACUUM ANALYZE", "ANALYZE t", "VACUUM t"] {
            run(&mut context, sql);
        }
        assert!(context.query("ANALYZE missing").is_err());
        let error = context.query("ANALYZE v").unwrap_err().to_string();
        assert!(error.contains("Can only vacuum or analyze base tables"), "{error}");
    }

    #[test]
    fn scans_output_only_what_is_read() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(&mut context, "CREATE TABLE a (k INTEGER, x INTEGER, unused VARCHAR)");
        run(
            &mut context,
            "INSERT INTO a VALUES (1, 10, 'u'), (2, 20, 'v'), (3, 30, 'w')",
        );
        run(&mut context, "CREATE TABLE b (k INTEGER, y INTEGER, spare VARCHAR)");
        run(
            &mut context,
            "INSERT INTO b VALUES (1, 5, 's'), (1, 6, 't'), (2, 7, 'r')",
        );
        let plan = |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);

        let sql = "SELECT a.x, b.y FROM a JOIN b ON a.k = b.k ORDER BY a.x, b.y";
        let joined = plan(&mut context, sql);
        assert!(!joined.contains("unused") && !joined.contains("spare"), "{joined}");
        assert_eq!(run(&mut context, sql), [["10", "5"], ["10", "6"], ["20", "7"]]);
        // a column that only a filter of the scan reads stays in the scan
        let sql = "SELECT a.x FROM a JOIN b ON a.k = b.k WHERE b.spare = 'r' AND a.unused = 'v'";
        let filtered = plan(&mut context, sql);
        assert!(!filtered.contains("Projections: spare"), "{filtered}");
        assert!(filtered.contains("Filters: spare = 'r'"), "{filtered}");
        assert_eq!(run(&mut context, sql), [["20"]]);
        // no column is read at all, and the rows still count
        assert_eq!(run(&mut context, "SELECT count(*) FROM a"), [["3"]]);
        assert_eq!(run(&mut context, "SELECT 1 FROM a WHERE x > 15"), [["1"], ["1"]]);
        assert_eq!(run(&mut context, "SELECT count(*) FROM a, b"), [["9"]]);
        assert_eq!(run(&mut context, "SELECT count(*) FROM a WHERE x > 15"), [["2"]]);
        // read above in other ways than a plain column: by position, for order, in other operators
        assert_eq!(run(&mut context, "SELECT * FROM a WHERE k = 2"), [["2", "20", "v"]]);
        assert_eq!(
            run(&mut context, "SELECT x FROM a ORDER BY unused DESC LIMIT 1"),
            [["30"]]
        );
        assert_eq!(run(&mut context, "SELECT DISTINCT k FROM b ORDER BY k"), [["1"], ["2"]]);
        let sql = "SELECT sum(x) OVER (ORDER BY k) FROM a ORDER BY 1";
        assert_eq!(run(&mut context, sql), [["10"], ["30"], ["60"]]);
        assert_eq!(run(&mut context, "SELECT rowid FROM a WHERE x = 20"), [["1"]]);
        let sql = "SELECT k FROM a UNION ALL SELECT y FROM b ORDER BY 1";
        assert_eq!(run(&mut context, sql), [["1"], ["2"], ["3"], ["5"], ["6"], ["7"]]);
        let sql = "WITH c AS MATERIALIZED (SELECT x, unused FROM a) SELECT x FROM c WHERE unused = 'w'";
        assert_eq!(run(&mut context, sql), [["30"]]);
        // read by a subquery of the query around them
        let sql = "SELECT x FROM a WHERE (SELECT sum(y) FROM b WHERE b.k = a.k) > 10 ORDER BY x";
        assert_eq!(run(&mut context, sql), [["10"]]);
        let sql = "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k) ORDER BY x";
        assert_eq!(run(&mut context, sql), [["10"], ["20"]]);
        let sql = "SELECT x FROM a WHERE x > 15 AND NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k)";
        assert_eq!(run(&mut context, sql), [["30"]]);
        let sql = "SELECT x, (SELECT max(y) FROM b WHERE b.k = a.k AND random() >= 0) FROM a WHERE x = 20";
        assert_eq!(run(&mut context, sql), [["20", "7"]]);
        let sql = "SELECT x, y FROM a, LATERAL (SELECT y FROM b WHERE b.k = a.k) ORDER BY y";
        assert_eq!(run(&mut context, sql), [["10", "5"], ["10", "6"], ["20", "7"]]);
        // writes read their rows by position
        run(
            &mut context,
            "CREATE TABLE c AS SELECT a.x FROM a JOIN b ON a.k = b.k WHERE b.y = 7",
        );
        assert_eq!(run(&mut context, "SELECT * FROM c"), [["20"]]);
        run(&mut context, "INSERT INTO c SELECT y FROM b WHERE k = 2");
        run(&mut context, "UPDATE a SET x = 11 WHERE unused = 'u'");
        run(&mut context, "DELETE FROM a WHERE unused = 'v'");
        assert_eq!(
            run(&mut context, "SELECT k, x FROM a ORDER BY k"),
            [["1", "11"], ["3", "30"]]
        );
        assert_eq!(run(&mut context, "SELECT count(*) FROM c"), [["2"]]);
        // columns that a join or a filter read for themselves go before what copies rows next
        run(&mut context, "CREATE TABLE d (y INTEGER, z INTEGER)");
        run(&mut context, "INSERT INTO d VALUES (5, 50), (7, 70), (8, 80)");
        let sql = "SELECT a.x, d.z FROM a JOIN b ON a.k = b.k JOIN d ON b.y = d.y ORDER BY d.z";
        assert_eq!(run(&mut context, sql), [["11", "50"]]);
        let sql = "SELECT b.k FROM b JOIN d ON b.y = d.y WHERE b.y + d.z > 60 AND b.k < d.z ORDER BY 1";
        assert_eq!(run(&mut context, sql), [["2"]]);
        let sql = "SELECT b.k FROM b WHERE b.y + 3 > b.k * 7 AND EXISTS (SELECT * FROM d WHERE d.y = b.y) ORDER BY 1";
        assert_eq!(run(&mut context, sql), [["1"]]);
        let sql = "SELECT k FROM b WHERE y <> k ORDER BY spare";
        assert_eq!(run(&mut context, sql), [["2"], ["1"], ["1"]]);
        let sql = "SELECT b.k, (SELECT max(z) FROM d WHERE d.y = b.y) FROM b WHERE y > k ORDER BY b.y";
        assert_eq!(run(&mut context, sql), [["1", "50"], ["1", "NULL"], ["2", "70"]]);
        let sql = "SELECT count(*) FROM (SELECT y + 1 AS v, z FROM d) WHERE z > 60";
        assert_eq!(run(&mut context, sql), [["2"]]);
        let sql = "SELECT count(*) FROM (SELECT 1 / 0 AS v, z FROM d)";
        assert_eq!(run(&mut context, sql), [["3"]]);
        // the operator that does this stays out of plans, and it shows in the result only
        let sql = "EXPLAIN ANALYZE SELECT a.x FROM a JOIN b ON a.k = b.k JOIN d ON b.y = d.y";
        let analyzed = flat_plan(&run(&mut context, sql)[0][1]);
        assert!(
            !analyzed.contains("COLUMN_SELECT") && !analyzed.contains("Column Select"),
            "{analyzed}"
        );
        // off, a scan outputs everything
        run(&mut context, "SET disabled_optimizers = 'unused_columns'");
        // the logical plan does not list what a scan reads
        run(&mut context, "SET explain_output = 'PHYSICAL_ONLY'");
        let sql = "SELECT a.x FROM a JOIN b ON a.k = b.k";
        assert!(plan(&mut context, sql).contains("unused"));
    }

    #[test]
    fn left_join_on_conditions_of_the_right_side_go_below_it() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(&mut context, "CREATE TABLE a (k INTEGER)");
        run(&mut context, "INSERT INTO a VALUES (1), (2), (3), (NULL)");
        run(&mut context, "CREATE TABLE b (k INTEGER, s VARCHAR)");
        run(
            &mut context,
            "INSERT INTO b VALUES (1, 'keep'), (1, 'drop'), (2, 'drop'), (NULL, 'keep'), (9, NULL)",
        );
        let plan = |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        // the left rows stay, with NULLs where the condition left no partner
        let sql = "SELECT a.k, b.s FROM a LEFT JOIN b ON a.k = b.k AND b.s LIKE 'k%' ORDER BY 1 NULLS LAST, 2";
        let below = plan(&mut context, sql);
        assert!(below.contains("Filters: "), "{below}");
        assert!(!below.contains("Join Type: INNER"), "{below}");
        let rows = [["1", "keep"], ["2", "NULL"], ["3", "NULL"], ["NULL", "NULL"]];
        assert_eq!(run(&mut context, sql), rows);
        // both sides or the left side alone stay on the join, next to one that moves
        let sql =
            "SELECT a.k, b.s FROM a LEFT JOIN b ON a.k = b.k AND b.s LIKE 'k%' AND a.k <> 1 ORDER BY 1 NULLS LAST";
        let rows = [["1", "NULL"], ["2", "NULL"], ["3", "NULL"], ["NULL", "NULL"]];
        assert_eq!(run(&mut context, sql), rows);
        let sql = "SELECT a.k, b.s FROM a LEFT JOIN b ON a.k = b.k AND a.k + length(b.s) = 5 ORDER BY 1 NULLS LAST, 2";
        let rows = [
            ["1", "drop"],
            ["1", "keep"],
            ["2", "NULL"],
            ["3", "NULL"],
            ["NULL", "NULL"],
        ];
        assert_eq!(run(&mut context, sql), rows);
        // NULL is not true either
        let sql = "SELECT count(b.k) FROM a LEFT JOIN b ON a.k = b.k AND b.s NOT LIKE 'k%'";
        assert_eq!(run(&mut context, sql), [["2"]]);
        // what can fail stays on the join, where only rows with a partner reach it
        let sql = "SELECT count(*) FROM (SELECT * FROM a WHERE k = 3) a LEFT JOIN b ON a.k = b.k AND b.s::INTEGER = 1";
        assert_eq!(run(&mut context, sql), [["1"]]);
        let sql = "SELECT count(*) FROM a LEFT JOIN b ON a.k = b.k AND b.s::INTEGER = 1";
        assert!(context.query(sql).is_err(), "a partner reaches the cast");
    }

    #[test]
    fn deliminator_matches_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(&mut context, "CREATE TABLE a (k INTEGER, v INTEGER)");
        run(
            &mut context,
            "INSERT INTO a VALUES (1, 10), (2, 20), (3, 30), (NULL, 40)",
        );
        run(&mut context, "CREATE TABLE b (k INTEGER, w INTEGER)");
        run(
            &mut context,
            "INSERT INTO b VALUES (1, 1), (1, 2), (2, 3), (9, 4), (NULL, 5)",
        );
        let plan = |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        let delim_gets = |plan: &str| plan.lines().filter(|line| line.contains("Delim Get")).count();

        // nothing filters the outer rows, so nothing of the delim join is left, and a key that the
        // outer query does not have (9) goes nowhere
        let sql = "SELECT k, (SELECT sum(w) FROM b WHERE b.k = a.k) FROM a ORDER BY v";
        let unfiltered = plan(&mut context, sql);
        assert!(!unfiltered.contains("Delim"), "{unfiltered}");
        assert!(unfiltered.contains("LEFT"), "{unfiltered}");
        let rows = [["1", "3"], ["2", "3"], ["3", "NULL"], ["NULL", "NULL"]];
        assert_eq!(run(&mut context, sql), rows);
        // a filter keeps the join that is deepest, as a SEMI join with the distinct keys of the left side's CTE
        // (`delim_join_as_cte`), and the one above the aggregate goes
        let sql = "SELECT k, (SELECT sum(w) FROM b WHERE b.k = a.k) FROM a WHERE v > 15 ORDER BY v";
        let filtered = plan(&mut context, sql);
        assert_eq!(delim_gets(&filtered), 0, "{filtered}");
        assert!(filtered.contains("__pintaildb_delim_"), "{filtered}");
        assert!(filtered.contains("Join Type: SEMI"), "{filtered}");
        assert!(
            filtered.contains("Join Type: LEFT") || filtered.contains("Join Type: RIGHT"),
            "{filtered}"
        );
        assert!(!filtered.contains("SINGLE"), "{filtered}");
        assert_eq!(run(&mut context, sql), [["2", "3"], ["3", "NULL"], ["NULL", "NULL"]]);
        // what an empty subquery gives has to survive: no NULL here, or NULL turned into something
        let sql = "SELECT k, (SELECT count(*) FROM b WHERE b.k = a.k) FROM a ORDER BY v";
        assert_eq!(
            run(&mut context, sql),
            [["1", "2"], ["2", "1"], ["3", "0"], ["NULL", "0"]]
        );
        let sql = "SELECT k, (SELECT sum(w) IS NULL FROM b WHERE b.k = a.k) FROM a ORDER BY v";
        let rows = [["1", "false"], ["2", "false"], ["3", "true"], ["NULL", "true"]];
        assert_eq!(run(&mut context, sql), rows);
        let sql = "SELECT k, (SELECT coalesce(sum(w), 7) FROM b WHERE b.k = a.k) + 1 FROM a ORDER BY v";
        assert_eq!(
            run(&mut context, sql),
            [["1", "4"], ["2", "4"], ["3", "8"], ["NULL", "8"]]
        );
        // HAVING can see the row of NULLs that only exists without the delim join
        let sql = "SELECT k, (SELECT 5 FROM b WHERE b.k = a.k HAVING sum(w) IS NULL) FROM a ORDER BY v";
        let rows = [["1", "NULL"], ["2", "NULL"], ["3", "5"], ["NULL", "5"]];
        assert_eq!(run(&mut context, sql), rows);
        // grouped by more than the keys there can be two rows, and that remains an error
        let sql = "SELECT (SELECT w FROM b WHERE b.k = a.k GROUP BY w) FROM a";
        assert!(plan(&mut context, sql).contains("SINGLE"));
        assert!(context.query(sql).is_err());
        // the IS NOT NULL that the join stood for: `=` does not find the NULL of `a`
        let sql = "SELECT k, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) FROM a ORDER BY v";
        let exists = plan(&mut context, sql);
        assert!(!exists.contains("Delim"), "{exists}");
        let rows = [["1", "true"], ["2", "true"], ["3", "false"], ["NULL", "false"]];
        assert_eq!(run(&mut context, sql), rows);
        let sql = "SELECT k, NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k) FROM a ORDER BY v";
        let rows = [["1", "false"], ["2", "false"], ["3", "true"], ["NULL", "true"]];
        assert_eq!(run(&mut context, sql), rows);
        // while IS NOT DISTINCT FROM finds it
        let sql = "SELECT k, EXISTS (SELECT 1 FROM b WHERE b.k IS NOT DISTINCT FROM a.k) FROM a ORDER BY v";
        let rows = [["1", "true"], ["2", "true"], ["3", "false"], ["NULL", "true"]];
        assert_eq!(run(&mut context, sql), rows);
        // a marker that stays as a filter and a join that leaves no duplicates of the outer rows
        let sql = "SELECT v FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k) ORDER BY v";
        assert_eq!(run(&mut context, sql), [["10"], ["20"]]);
        // an ANY keeps its NULL: 30 is unknown next to the NULL of key 3, and no row is false
        run(&mut context, "INSERT INTO b VALUES (3, NULL)");
        let sql = "SELECT k, v = ANY (SELECT w FROM b WHERE b.k = a.k) FROM a ORDER BY v";
        let rows = [["1", "false"], ["2", "false"], ["3", "NULL"], ["NULL", "false"]];
        assert_eq!(run(&mut context, sql), rows);
    }

    #[test]
    fn join_dependent_filters_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(
            &mut context,
            "CREATE TABLE a AS SELECT i AS x, i AS y FROM range(10) t(i)",
        );
        run(
            &mut context,
            "CREATE TABLE b AS SELECT i AS x, i::VARCHAR AS s FROM range(10) t(i)",
        );
        let explain =
            |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        let filters = |plan: &str| plan.lines().filter(|line| line.contains("Filters: ")).count();
        // both tables get what they alone can tell, and the OR stays for the pairs
        let sql = "SELECT count(*) FROM a, b WHERE (a.x = 2 AND b.x = 4) OR (a.x = 0 AND b.x = 2)";
        assert_eq!(filters(&explain(&mut context, sql)), 2, "{sql}");
        assert_eq!(run(&mut context, sql), [["2"]]);
        // with the filters on their own this would be four pairs
        let sql = "SELECT a.x, b.x FROM a, b WHERE (a.x = 2 AND b.x = 4) OR (a.x = 0 AND b.x = 2) ORDER BY 1";
        assert_eq!(run(&mut context, sql), [["0", "2"], ["2", "4"]]);
        // a branch that does not read a table says nothing about it
        let sql = "SELECT count(*) FROM a, b WHERE (a.x = 2 AND b.x = 4) OR b.x = 7";
        assert_eq!(filters(&explain(&mut context, sql)), 1, "{sql}");
        assert_eq!(run(&mut context, sql), [["11"]]);
        // several conditions on a table in one branch stay together
        let sql = "SELECT count(*) FROM a, b WHERE (a.x = 2 AND a.y = 2 AND b.x = 4) OR (a.x = 3 AND b.x = 5)";
        assert_eq!(run(&mut context, sql), [["2"]]);
        // as a value it is not a filter, and NULL has to stay
        let sql = "SELECT count(*) FROM (SELECT (a.x = 2 AND b.x = 4) OR (a.x = 0 AND b.x = 2) AS v FROM a, b) WHERE v";
        assert_eq!(run(&mut context, sql), [["2"]]);
        // nothing that can fail moves: only pairs that reach it may run the cast
        let sql = "SELECT count(*) FROM a, b WHERE (b.s::INTEGER = 4 AND a.x = 2) OR (b.s::INTEGER = 2 AND a.x = 0)";
        let plan = explain(&mut context, sql);
        assert_eq!(filters(&plan), 1, "{plan}");
        assert_eq!(run(&mut context, sql), [["2"]]);
        // and what differs per call neither
        let sql = "SELECT count(*) FROM a, b WHERE (a.x < random() * 0 AND b.x = 1) OR (a.x = 1 AND b.x = 2)";
        assert_eq!(run(&mut context, sql), [["1"]]);
    }

    #[test]
    fn in_subqueries_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(&mut context, "CREATE TABLE l (i INTEGER)");
        run(&mut context, "INSERT INTO l VALUES (1), (2), (NULL)");
        run(&mut context, "CREATE TABLE r (j INTEGER)");
        run(&mut context, "INSERT INTO r VALUES (1), (3)");
        run(&mut context, "CREATE TABLE n (j INTEGER)");
        run(&mut context, "INSERT INTO n VALUES (1), (NULL)");
        run(&mut context, "CREATE TABLE e (j INTEGER)");
        let explain =
            |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        // three-valued: every combination of a NULL on the left, a NULL on the right and no rows
        let marks = |context: &mut ClientContext, right: &str| {
            let sql = format!("SELECT i IN (SELECT j FROM {right}), i NOT IN (SELECT j FROM {right}) FROM l");
            run(context, &sql)
        };
        let rows = marks(&mut context, "r");
        assert_eq!(rows, [["true", "false"], ["false", "true"], ["NULL", "NULL"]]);
        let rows = marks(&mut context, "n");
        assert_eq!(rows, [["true", "false"], ["NULL", "NULL"], ["NULL", "NULL"]]);
        let rows = marks(&mut context, "e");
        assert_eq!(rows, [["false", "true"], ["false", "true"], ["false", "true"]]);
        // a filter on the marker only is a SEMI join, which drops false and NULL alike
        let sql = "SELECT i FROM l WHERE i IN (SELECT j FROM n)";
        let plan = explain(&mut context, sql);
        assert!(plan.contains("Join Type: SEMI"), "{plan}");
        assert_eq!(run(&mut context, sql), [["1"]]);
        // NOT IN needs the NULLs, so stays MARK
        let sql = "SELECT i FROM l WHERE i NOT IN (SELECT j FROM n)";
        let plan = explain(&mut context, sql);
        assert!(plan.contains("MARK"), "{plan}");
        assert_eq!(run(&mut context, sql), Vec::<Vec<String>>::new());
        assert_eq!(
            run(&mut context, "SELECT i FROM l WHERE i NOT IN (SELECT j FROM r)"),
            [["2"]]
        );
        // something else reads the marker: it has to stay
        let sql = "SELECT i, m FROM (SELECT i, i IN (SELECT j FROM r) AS m FROM l) WHERE m";
        let plan = explain(&mut context, sql);
        assert!(!plan.contains("SEMI"), "{plan}");
        assert_eq!(run(&mut context, sql), [["1", "true"]]);
        // OR, CASE and DML go through the marker; positions stay for what reads them
        let rows = run(
            &mut context,
            "SELECT i FROM l WHERE i IN (SELECT j FROM r) OR i IS NULL ORDER BY i NULLS LAST",
        );
        assert_eq!(rows, [["1"], ["NULL"]]);
        let rows = run(
            &mut context,
            "SELECT * FROM l WHERE i IN (SELECT j FROM r) UNION ALL SELECT 7",
        );
        assert_eq!(rows, [["1"], ["7"]]);
        run(&mut context, "DELETE FROM l WHERE i IN (SELECT j FROM r)");
        assert_eq!(run(&mut context, "SELECT count(*) FROM l"), [["2"]]);
        run(&mut context, "UPDATE l SET i = 10 WHERE i IN (SELECT 2)");
        assert_eq!(
            run(&mut context, "SELECT i FROM l ORDER BY i NULLS LAST"),
            [["10"], ["NULL"]]
        );
        // nested, and the same value twice on the right does not double a row
        let rows = run(
            &mut context,
            "SELECT count(*) FROM range(5) t(a) WHERE a IN (SELECT a2 FROM (VALUES (1), (1), (2)) v(a2) \
             WHERE a2 IN (SELECT 1 UNION ALL SELECT 2))",
        );
        assert_eq!(rows, [["2"]]);
    }

    #[test]
    fn join_order_matches_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(
            &mut context,
            "CREATE TABLE big AS SELECT i AS id, i % 500 AS mid_id, i % 20 AS small_id FROM range(20000) t(i)",
        );
        run(&mut context, "CREATE TABLE mid AS SELECT i AS id FROM range(500) t(i)");
        run(&mut context, "CREATE TABLE small AS SELECT i AS id FROM range(20) t(i)");
        // the JSON plan has the children of an operator in order, the left one first, so the table found first is
        // the one furthest left (the boxes of the text plan sit side by side, so their lines don't say that)
        let explain =
            |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        let json = |context: &mut ClientContext, sql: &str| {
            run(context, &format!("EXPLAIN (FORMAT JSON) {sql}"))[0][1].clone()
        };
        let at = |plan: &str, table: &str| {
            let text = format!("\"Table\": \"memory.main.{table}\"");
            plan.find(&text).unwrap_or_else(|| panic!("{table} in {plan}"))
        };
        // written with the cross product first; the smaller tables are built, with no cross product
        let query = "FROM small, mid, big WHERE big.mid_id = mid.id AND big.small_id = small.id";
        let plan = json(&mut context, &format!("SELECT count(*) {query}"));
        assert!(!plan.contains("CROSS_PRODUCT"), "{plan}");
        assert!(
            at(&plan, "big") < at(&plan, "mid") && at(&plan, "big") < at(&plan, "small"),
            "{plan}"
        );
        assert_eq!(run(&mut context, &format!("SELECT count(*) {query}")), [["20000"]]);
        // the smaller side of a join is on the right, however the query has it
        for query in [
            "big, mid WHERE big.mid_id = mid.id",
            "mid, big WHERE big.mid_id = mid.id",
        ] {
            let plan = json(&mut context, &format!("SELECT count(*) FROM {query}"));
            assert!(at(&plan, "big") < at(&plan, "mid"), "{plan}");
        }
        // columns keep their order, also through a set operation, which reads them by position
        run(&mut context, "CREATE TABLE l (a INTEGER)");
        run(&mut context, "CREATE TABLE r AS SELECT i AS b FROM range(100) t(i)");
        run(&mut context, "INSERT INTO l VALUES (1)");
        let rows = run(&mut context, "SELECT * FROM l, r WHERE a = b UNION ALL SELECT 5, 6");
        assert_eq!(rows, [["1", "1"], ["5", "6"]]);
        assert_eq!(run(&mut context, "SELECT * FROM r, l WHERE a = b"), [["1", "1"]]);
        // a filter that reads three relations is on the join that has all of them
        let rows = run(
            &mut context,
            "SELECT count(*) FROM small s1, small s2, small s3 WHERE s1.id = s2.id AND s1.id + s2.id > s3.id",
        );
        assert_eq!(rows, [["290"]]);
        // what cannot move: volatile filters, the sides of outer joins
        let rows = run(
            &mut context,
            "SELECT count(*) FROM (SELECT * FROM small s1, small s2 WHERE s1.id = s2.id AND random() < 2) x",
        );
        assert_eq!(rows, [["20"]]);
        let rows = run(
            &mut context,
            "SELECT count(*), count(m.id) FROM big b LEFT JOIN mid m ON b.mid_id = m.id AND m.id < 10, small s \
             WHERE b.small_id = s.id",
        );
        assert_eq!(rows, [["20000", "400"]]);
        // a SEMI join goes down to what it reads; on both sides of the join it stays on top
        let sql = "SELECT count(*) FROM big, mid WHERE big.mid_id = mid.id AND mid.id IN (SELECT id FROM small)";
        let plan = explain(&mut context, sql);
        let joins: Vec<&str> = plan.lines().filter(|l| l.contains("Join Type")).collect();
        assert!(joins[0].contains("INNER") && joins[1].contains("SEMI"), "{plan}");
        assert_eq!(run(&mut context, sql), [["800"]]);
        let sql =
            "SELECT count(*) FROM big b1, mid WHERE b1.mid_id = mid.id AND b1.id + mid.id IN (SELECT id FROM small)";
        let plan = explain(&mut context, sql);
        let joins: Vec<&str> = plan.lines().filter(|l| l.contains("Join Type")).collect();
        assert!(joins[0].contains("SEMI") && joins[1].contains("INNER"), "{plan}");
        // a join on two keys divides by the rows of the smaller side, not by both of its domains:
        // with the domains multiplied, this one would look like 0 rows and go first
        run(
            &mut context,
            "CREATE TABLE fact AS SELECT i % 400 AS p, i % 50 AS q FROM range(20000) t(i)",
        );
        run(
            &mut context,
            "CREATE TABLE pairs AS SELECT i % 400 AS p, i % 50 AS q, i AS id FROM range(2000) t(i)",
        );
        let plan = explain(
            &mut context,
            "SELECT count(*) FROM fact f, pairs x WHERE f.p = x.p AND f.q = x.q",
        );
        assert!(plan.contains("Conditions: p = p, q = q\n~20,000 rows\n"), "{plan}");
        // the answer does not depend on any of that
        let rows = run(
            &mut context,
            "SELECT count(*) FROM fact f, pairs x WHERE f.p = x.p AND f.q = x.q AND x.id < 400",
        );
        assert_eq!(rows, [["20000"]]);
        // over the limit of the exact search, and without anything to connect two of them
        let many = (0..14).map(|i| format!("small s{i}")).collect::<Vec<_>>().join(", ");
        let joins = (1..14)
            .map(|i| format!("s{}.id = s{i}.id", i - 1))
            .collect::<Vec<_>>()
            .join(" AND ");
        assert_eq!(
            run(&mut context, &format!("SELECT count(*) FROM {many} WHERE {joins}")),
            [["20"]]
        );
        let plan = explain(&mut context, "SELECT * FROM l, r, mid WHERE a = b");
        assert!(plan.contains("Cross Product"), "{plan}");
        // off under the name the C++ baseline has for it: the query stays as it is written
        run(&mut context, "SET disabled_optimizers = 'join_order'");
        let plan = json(&mut context, "SELECT count(*) FROM mid, big WHERE big.mid_id = mid.id");
        assert!(at(&plan, "mid") < at(&plan, "big"), "{plan}");
    }

    #[test]
    fn statistics_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(
            &mut context,
            "SET profiling_renderer_settings = MAP {'operator_casing': 'upper'}",
        );
        run(&mut context, "SET explain_output = 'OPTIMIZED_ONLY'");
        run(&mut context, "CREATE TABLE s (i INTEGER)");
        run(&mut context, "INSERT INTO s VALUES (1), (2), (3)");
        let explain =
            |context: &mut ClientContext, sql: &str| flat_plan(&run(context, &format!("EXPLAIN {sql}"))[0][1]);
        let plan = explain(&mut context, "SELECT * FROM s WHERE i > 10");
        assert!(plan.contains("EMPTY_RESULT"), "{plan}");
        assert_eq!(run(&mut context, "SELECT count(*) FROM s WHERE i > 10"), [["0"]]);
        let plan = explain(&mut context, "SELECT * FROM s WHERE i <= 3");
        assert!(!plan.contains("FILTER"), "{plan}");
        // what a statement writes shows in the next plan
        run(&mut context, "INSERT INTO s VALUES (20)");
        assert_eq!(run(&mut context, "SELECT count(*) FROM s WHERE i > 10"), [["1"]]);
        run(&mut context, "UPDATE s SET i = 100 WHERE i = 1");
        assert_eq!(run(&mut context, "SELECT count(*) FROM s WHERE i >= 100"), [["1"]]);
        run(&mut context, "DELETE FROM s WHERE i = 100");
        assert_eq!(run(&mut context, "SELECT count(*) FROM s WHERE i >= 100"), [["0"]]);
        run(&mut context, "BEGIN");
        run(&mut context, "INSERT INTO s VALUES (500)");
        assert_eq!(run(&mut context, "SELECT count(*) FROM s WHERE i >= 500"), [["1"]]);
        run(&mut context, "ROLLBACK");
        assert_eq!(run(&mut context, "SELECT count(*) FROM s WHERE i >= 500"), [["0"]]);
        // a NULL stays NULL where the comparison is decided, but does not pass a filter
        run(&mut context, "CREATE TABLE n (i INTEGER, l INTEGER, u INTEGER)");
        run(
            &mut context,
            "INSERT INTO n VALUES (1, 5, NULL), (2, NULL, 9), (NULL, 5, 9)",
        );
        assert_eq!(run(&mut context, "SELECT i > 0 FROM n"), [["true"], ["true"], ["NULL"]]);
        assert_eq!(run(&mut context, "SELECT count(*) FROM n WHERE i > 0"), [["2"]]);
        assert_eq!(run(&mut context, "SELECT count(*) FROM n WHERE i < 0"), [["0"]]);
        assert_eq!(run(&mut context, "SELECT count(*) FROM n WHERE i IS NULL"), [["1"]]);
        // FALSE AND NULL is FALSE
        assert_eq!(
            run(&mut context, "SELECT i BETWEEN l AND u FROM n"),
            [["false"], ["NULL"], ["NULL"]]
        );
        // an outer join puts NULLs in a column that has none, and TRY_CAST too
        run(&mut context, "CREATE TABLE t (i INTEGER)");
        run(&mut context, "INSERT INTO t VALUES (1), (2)");
        run(&mut context, "CREATE TABLE r (i INTEGER)");
        run(&mut context, "INSERT INTO r VALUES (2)");
        assert_eq!(
            run(
                &mut context,
                "SELECT t.i, r.i IS NULL FROM t LEFT JOIN r ON t.i = r.i ORDER BY 1"
            ),
            [["1", "true"], ["2", "false"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT t.i, r.i IS NULL FROM r RIGHT JOIN t ON t.i = r.i ORDER BY 1"
            ),
            [["1", "true"], ["2", "false"]]
        );
        run(&mut context, "CREATE TABLE big (i INTEGER)");
        run(&mut context, "INSERT INTO big VALUES (1000)");
        assert_eq!(
            run(&mut context, "SELECT TRY_CAST(i AS TINYINT) IS NULL FROM big"),
            [["true"]]
        );
        // a failing expression keeps failing
        assert!(context.query("SELECT 1 FROM big WHERE (i::TINYINT) IS NULL").is_err());
    }

    #[test]
    fn scalar_subqueries_read_a_delim_cte() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(
            &mut context,
            "SET profiling_renderer_settings = MAP {'operator_casing': 'upper'}",
        );
        run(&mut context, "CREATE TABLE a (x INTEGER, k INTEGER)");
        run(&mut context, "CREATE TABLE b (y INTEGER, k INTEGER)");
        run(
            &mut context,
            "INSERT INTO a VALUES (1, 1), (2, 1), (3, 2), (4, NULL), (5, 4)",
        );
        run(
            &mut context,
            "INSERT INTO b VALUES (10, 1), (20, 1), (30, 2), (40, NULL)",
        );
        let query = "SELECT x, (SELECT min(y) FROM b WHERE b.k = a.k) AS m FROM a WHERE x > 1 ORDER BY x";
        let expected = [["2", "10"], ["3", "30"], ["4", "NULL"], ["5", "NULL"]];
        // the left side is a CTE, read once more for the distinct values of `k`
        let explained = run(&mut context, &format!("EXPLAIN {query}"));
        assert!(explained[0][1].contains("__pintaildb_delim_"), "{explained:?}");
        assert!(!explained[0][1].contains("DELIM_JOIN"), "{explained:?}");
        assert_eq!(run(&mut context, query), expected);
        // a filter on the subquery's value rejects its NULLs: an INNER join
        assert_eq!(
            run(
                &mut context,
                "SELECT x FROM a WHERE x * 10 <= (SELECT min(y) FROM b WHERE b.k = a.k) ORDER BY x"
            ),
            [["1"], ["3"]]
        );
        run(&mut context, "SET delim_join_as_cte = false");
        let explained = run(&mut context, &format!("EXPLAIN {query}"));
        assert!(!explained[0][1].contains("__pintaildb_delim_"), "{explained:?}");
        assert_eq!(run(&mut context, query), expected);
    }

    #[test]
    fn flattened_subqueries_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(
            &mut context,
            "SET profiling_renderer_settings = MAP {'operator_casing': 'upper'}",
        );
        run(&mut context, "CREATE TABLE a (x INTEGER, k INTEGER)");
        run(&mut context, "CREATE TABLE b (y INTEGER, k INTEGER)");
        run(&mut context, "INSERT INTO a VALUES (1, 1), (2, 1), (3, 2), (NULL, 3)");
        run(&mut context, "INSERT INTO b VALUES (10, 1), (20, 1), (30, 2)");
        let explained = run(
            &mut context,
            "EXPLAIN SELECT x FROM a WHERE x > 1 AND EXISTS (SELECT 1 FROM b WHERE b.k = a.k)",
        );
        // `x > 1` filters the left side, and `b.k = a.k` rejects the NULLs of the right side: the marker-only EXISTS
        // is a RIGHT_SEMI join (the delimiter rewrite of `delim_join_as_cte`, which is on by default), no delim join
        assert!(explained[0][1].contains("RIGHT_SEMI"), "{explained:?}");
        assert!(!explained[0][1].contains("DELIM_JOIN"), "{explained:?}");
        // the left rows keep their order
        assert_eq!(
            run(&mut context, "SELECT x, (SELECT sum(y) FROM b WHERE b.k = a.k) FROM a"),
            [["1", "30"], ["2", "30"], ["3", "30"], ["NULL", "NULL"]]
        );
        // a value without rows still gets what the aggregate gives for no rows
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT count(*) FROM b WHERE b.k = a.k) FROM a"
            ),
            [["1", "2"], ["2", "2"], ["3", "1"], ["NULL", "0"]]
        );
        // LIMIT and OFFSET hold per value
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT y FROM b WHERE b.k = a.k ORDER BY y DESC LIMIT 1) FROM a"
            ),
            [["1", "20"], ["2", "20"], ["3", "30"], ["NULL", "NULL"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT y FROM b WHERE b.k = a.k ORDER BY y DESC LIMIT 1 OFFSET 1) FROM a"
            ),
            [["1", "10"], ["2", "10"], ["3", "NULL"], ["NULL", "NULL"]]
        );
        // set operations carry the values along
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT sum(v) FROM (SELECT y AS v FROM b WHERE b.k = a.k UNION ALL SELECT a.x) s) FROM a"
            ),
            [["1", "31"], ["2", "32"], ["3", "33"], ["NULL", "NULL"]]
        );
        // nested: the inner one reads the middle query, or the outer one, which stays row by row
        for inner in ["b2.k = b.k", "b2.k = a.k"] {
            let sql = format!(
                "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND b.y = \
                 (SELECT max(b2.y) FROM b b2 WHERE {inner}))"
            );
            assert_eq!(run(&mut context, &sql), [["1"], ["2"], ["3"]]);
        }
        // NULLs are equal in the domain
        run(&mut context, "CREATE TABLE n (k INTEGER)");
        run(&mut context, "INSERT INTO n VALUES (1), (NULL)");
        assert_eq!(
            run(&mut context, "SELECT k, (SELECT 42 WHERE n.k IS NULL) FROM n"),
            [["1", "NULL"], ["NULL", "42"]]
        );
        // ANY: TRUE, NULL for a NULL among the rows or as the value, and FALSE, also for no rows
        run(&mut context, "CREATE TABLE c (k INTEGER, v INTEGER)");
        run(&mut context, "INSERT INTO c VALUES (1, NULL), (1, 5), (2, 6)");
        run(&mut context, "CREATE TABLE l (x INTEGER, k INTEGER)");
        run(
            &mut context,
            "INSERT INTO l VALUES (5, 1), (7, 1), (7, 2), (NULL, 2), (1, 3)",
        );
        assert_eq!(
            run(&mut context, "SELECT x IN (SELECT v FROM c WHERE c.k = l.k) FROM l"),
            [["true"], ["NULL"], ["false"], ["NULL"], ["false"]]
        );
        // more than one row
        let error = context
            .query("SELECT (SELECT y FROM b WHERE b.k = a.k) FROM a")
            .unwrap_err()
            .to_string();
        assert!(error.contains("More than one row returned by a subquery"), "{error}");
        run(&mut context, "SET scalar_subquery_error_on_multiple_rows = false");
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT y FROM b WHERE b.k = a.k) FROM a WHERE x = 3"
            ),
            [["3", "30"]]
        );
        // an operator that reads its child by position does not see the columns of the join
        run(
            &mut context,
            "DELETE FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND b.y > 20)",
        );
        assert_eq!(run(&mut context, "SELECT x FROM a"), [["1"], ["2"], ["NULL"]]);
    }

    #[test]
    fn correlated_subqueries_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        run(&mut context, "CREATE TABLE a (x INTEGER, k INTEGER)");
        run(&mut context, "CREATE TABLE b (y INTEGER, k INTEGER)");
        run(&mut context, "INSERT INTO a VALUES (1, 1), (2, 1), (3, 2), (NULL, 3)");
        run(&mut context, "INSERT INTO b VALUES (10, 1), (20, 1), (30, 2)");
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT sum(y) FROM b WHERE b.k = a.k) FROM a ORDER BY x NULLS LAST"
            ),
            [["1", "30"], ["2", "30"], ["3", "30"], ["NULL", "NULL"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k) ORDER BY x"
            ),
            [["1"], ["2"], ["3"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k)"
            ),
            [["NULL"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x FROM a WHERE x * 10 IN (SELECT y FROM b WHERE b.k = a.k) ORDER BY x"
            ),
            [["1"], ["2"], ["3"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x FROM a WHERE x * 10 < ALL (SELECT y FROM b WHERE b.k = a.k) ORDER BY x"
            ),
            // ALL over no rows holds, even for NULL
            [["NULL"]]
        );
        // two levels: the innermost query reads the outermost one
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT (SELECT max(y) FROM b WHERE b.k = a.k AND b.y > c.y) FROM b AS c WHERE c.y = 10) \
                 FROM a WHERE x = 1"
            ),
            [["1", "20"]]
        );
        // a correlated column in a query in FROM, and in a set operation
        assert_eq!(
            run(
                &mut context,
                "SELECT x, (SELECT count(*) FROM (SELECT y FROM b WHERE b.k = a.k UNION ALL SELECT a.x)) FROM a \
                 WHERE x = 3"
            ),
            [["3", "2"]]
        );
        // grouped: the correlated column must be a group
        assert_eq!(
            run(
                &mut context,
                "SELECT k, (SELECT count(*) FROM b WHERE b.k = a.k) FROM a GROUP BY k ORDER BY k"
            ),
            [["1", "2"], ["2", "1"], ["3", "0"]]
        );
        assert_eq!(run(&mut context, "SELECT (SELECT sum(a.x)) FROM a").len(), 1);
    }

    #[test]
    fn recursive_ctes_and_lateral_joins_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        assert_eq!(
            run(
                &mut context,
                "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3) SELECT n FROM t ORDER BY n"
            ),
            [["1"], ["2"], ["3"]]
        );
        // UNION stops at what it has seen
        assert_eq!(
            run(
                &mut context,
                "WITH RECURSIVE t(n) AS (SELECT 1 UNION SELECT (n + 1) % 3 FROM t) SELECT n FROM t ORDER BY n"
            ),
            [["0"], ["1"], ["2"]]
        );
        // LIMIT ends recursion that would not end
        assert_eq!(
            run(
                &mut context,
                "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t) SELECT n FROM t LIMIT 2"
            ),
            [["1"], ["2"]]
        );
        // RECURSIVE without a reference to itself is a set operation
        assert_eq!(
            run(
                &mut context,
                "WITH RECURSIVE t AS (SELECT 1 AS n UNION ALL SELECT 2) SELECT n FROM t ORDER BY n"
            ),
            [["1"], ["2"]]
        );
        run(&mut context, "CREATE TABLE a (x INTEGER)");
        run(&mut context, "INSERT INTO a VALUES (1), (2)");
        assert_eq!(
            run(
                &mut context,
                "SELECT x, y FROM a, LATERAL (SELECT x + 10 AS y UNION ALL SELECT x + 20) ORDER BY x, y"
            ),
            [["1", "11"], ["1", "21"], ["2", "12"], ["2", "22"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x, y FROM a LEFT JOIN LATERAL (SELECT x AS y WHERE x > 1) ON true ORDER BY x"
            ),
            [["1", "NULL"], ["2", "2"]]
        );
        assert_eq!(
            run(
                &mut context,
                "SELECT x, y FROM a JOIN LATERAL (SELECT x * 2 AS y) ON y > 2"
            ),
            [["2", "4"]]
        );
        assert_eq!(
            err(
                &mut context,
                "SELECT * FROM a RIGHT JOIN LATERAL (SELECT x AS y) ON true"
            ),
            "Binder Error: The combining JOIN type must be INNER or LEFT for a LATERAL reference"
        );
        // a volatile subquery runs for every row, not for every value
        run(&mut context, "CREATE SEQUENCE s");
        run(&mut context, "CREATE TABLE same (k INTEGER)");
        run(&mut context, "INSERT INTO same VALUES (1), (1), (1)");
        assert_eq!(
            run(&mut context, "SELECT max((SELECT nextval('s') + k - k)) FROM same"),
            [["3"]]
        );
    }

    #[test]
    fn updates_and_deletes_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        run(
            &mut context,
            "CREATE TABLE t (i INTEGER, s VARCHAR DEFAULT 'd', n INTEGER NOT NULL DEFAULT 0)",
        );
        run(
            &mut context,
            "INSERT INTO t VALUES (1, 'a', 1), (2, 'b', 2), (3, 'c', 3), (NULL, NULL, 4)",
        );
        assert_eq!(
            run(&mut context, "UPDATE t SET i = i + 10, s = upper(s) WHERE i >= 2"),
            [["2"]]
        );
        assert_eq!(
            run(&mut context, "SELECT i, s FROM t ORDER BY n"),
            [["1", "a"], ["12", "B"], ["13", "C"], ["NULL", "NULL"]]
        );
        // the right side sees the table as it was
        run(&mut context, "UPDATE t SET i = (SELECT max(n) FROM t) WHERE n = 1");
        assert_eq!(run(&mut context, "SELECT i FROM t WHERE n = 1"), [["4"]]);
        run(&mut context, "UPDATE t SET s = DEFAULT WHERE n = 2");
        assert_eq!(run(&mut context, "SELECT s FROM t WHERE n = 2"), [["d"]]);
        assert_eq!(
            run(
                &mut context,
                "UPDATE t AS o SET i = 0 WHERE n = 3 RETURNING o.n, i + 1 AS next"
            ),
            [["3", "1"]]
        );
        assert_eq!(
            run(&mut context, "DELETE FROM t WHERE i IS NULL RETURNING *"),
            [["NULL", "NULL", "4"]]
        );
        run(&mut context, "CREATE TABLE d (k INTEGER)");
        run(&mut context, "INSERT INTO d VALUES (1), (1), (2)");
        assert_eq!(run(&mut context, "DELETE FROM t USING d WHERE t.n = d.k"), [["2"]]);
        assert_eq!(run(&mut context, "SELECT n FROM t"), [["3"]]);
        assert_eq!(
            run(
                &mut context,
                "WITH c AS (SELECT 3 AS v) DELETE FROM t WHERE n IN (SELECT v FROM c)"
            ),
            [["1"]]
        );
        run(&mut context, "INSERT INTO t VALUES (1, 'x', 1), (2, 'y', 2)");
        // ROLLBACK undoes both, and a chunk's worth of rows keeps row ids right
        run(&mut context, "BEGIN");
        run(&mut context, "DELETE FROM t WHERE n = 1");
        run(&mut context, "UPDATE t SET s = 'z'");
        run(&mut context, "ROLLBACK");
        assert_eq!(
            run(&mut context, "SELECT n, s FROM t ORDER BY n"),
            [["1", "x"], ["2", "y"]]
        );
        run(&mut context, "CREATE TABLE big AS SELECT range AS i FROM range(5000)");
        run(&mut context, "DELETE FROM big WHERE i % 2 = 0");
        run(&mut context, "UPDATE big SET i = -i WHERE i = 4999");
        assert_eq!(
            run(&mut context, "SELECT count(*), min(i), max(i) FROM big"),
            [["2500", "-4999", "4997"]]
        );
        assert_eq!(
            err(&mut context, "UPDATE t SET n = NULL"),
            "Constraint Error: NOT NULL constraint failed: t.n"
        );
        assert_eq!(
            err(&mut context, "UPDATE t SET i = 1, i = 2"),
            "Binder Error: Multiple assignments to same column \"i\""
        );
        run(&mut context, "CREATE VIEW v AS SELECT 1 AS a");
        assert_eq!(
            err(&mut context, "DELETE FROM v"),
            "Binder Error: Can only delete from base table"
        );
        assert_eq!(
            err(&mut context, "UPDATE v SET a = 2"),
            "Binder Error: Can only update base table"
        );
    }

    #[test]
    fn errors_match_pintaildb() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let err = |context: &mut ClientContext, sql: &str| context.query(sql).unwrap_err().to_string();
        assert_eq!(
            err(&mut context, "SELECT x"),
            "Binder Error: Referenced column \"x\" was not found because the FROM clause is missing\n\nLINE 1: SELECT x\n               ^"
        );
        assert_eq!(
            err(&mut context, "SELECT * FROM t"),
            "Catalog Error: Table with name t does not exist!\nDid you mean \"pg_tables\"?\n\nLINE 1: SELECT * FROM t\n                      ^"
        );
        run(&mut context, "SET errors_as_json = true");
        assert_eq!(
            err(&mut context, "SELECT * FROM t"),
            "{\"exception_type\":\"Catalog\",\"exception_message\":\"Table with name t does not exist!\\nDid you mean \\\"pg_tables\\\"?\",\"error_subtype\":\"MISSING_ENTRY\",\"position\":\"14\"}"
        );
        run(&mut context, "SET errors_as_json = false");
        run(&mut context, "CREATE TABLE t (abc INTEGER)");
        assert_eq!(
            err(&mut context, "SELECT abd FROM t"),
            "Binder Error: Referenced column \"abd\" not found in FROM clause!\nCandidate bindings: \"abc\"\n\nLINE 1: SELECT abd FROM t\n               ^^^"
        );
        assert_eq!(
            err(&mut context, "INSERT INTO t VALUES (1, 2)"),
            "Binder Error: table \"t\" has 1 columns but 2 values were supplied"
        );
        assert_eq!(
            err(&mut context, "SELECT 2147483647 + 1"),
            "Out of Range Error: Overflow in addition of INT32 (2147483647 + 1)!"
        );
        assert_eq!(
            err(&mut context, "SELECT CAST('abc' AS INTEGER)"),
            "Conversion Error: Could not convert string 'abc' to INT32\n\nLINE 1: SELECT CAST('abc' AS INTEGER)\n               ^^^^^^^^^^^^^^^^^^^^^^"
        );
    }

    #[test]
    fn table_functions() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        let single = |rows: Vec<Vec<String>>| rows.into_iter().map(|mut r| r.remove(0)).collect::<Vec<_>>();
        assert_eq!(single(run(&mut context, "SELECT * FROM unnest([1, 2])")), ["1", "2"]);
        assert_eq!(
            single(run(&mut context, "SELECT repeat FROM repeat('a', 2)")),
            ["a", "a"]
        );
        assert_eq!(
            run(&mut context, "FROM repeat_row(1, 'b', num_rows = 2)"),
            [["1", "b"], ["1", "b"]]
        );
        run(&mut context, "CREATE TABLE t AS SELECT range AS i FROM range(1, 3)");
        assert_eq!(
            single(run(&mut context, "FROM query('SELECT i * 2 FROM t')")),
            ["2", "4"]
        );
        assert_eq!(single(run(&mut context, "FROM query_table('t')")), ["1", "2"]);
        assert_eq!(
            run(&mut context, "SELECT i, r FROM t, range(i) r(r) ORDER BY ALL"),
            [["1", "0"], ["2", "0"], ["2", "1"]]
        );
        assert_eq!(single(run(&mut context, "SELECT range(3)")), ["[0, 1, 2]"]);
        assert_eq!(single(run(&mut context, "SELECT generate_series(1, 2)")), ["[1, 2]"]);
        assert_eq!(single(run(&mut context, "CALL range(2)")), ["0", "1"]);
        assert_eq!(
            context
                .query("FROM query('INSERT INTO t VALUES (1)')")
                .unwrap_err()
                .to_string(),
            "Parser Error: Expected a single SELECT statement"
        );
        assert_eq!(
            single(run(&mut context, "SELECT count(*) FROM test_all_types()")),
            ["3"]
        );
    }

    #[test]
    fn checkpoints() {
        let mut context = ClientContext::new(DatabaseInstance::new());
        for sql in [
            "CHECKPOINT",
            "FORCE CHECKPOINT",
            "CHECKPOINT memory",
            "CALL checkpoint()",
        ] {
            run(&mut context, sql);
        }
        assert_eq!(
            context.query("CHECKPOINT other").unwrap_err().to_string(),
            "Binder Error: Database \"other\" not found"
        );
        run(&mut context, "CREATE TABLE t (i INTEGER)");
        run(&mut context, "BEGIN");
        run(&mut context, "CHECKPOINT");
        assert_eq!(
            context.query("FORCE CHECKPOINT").unwrap_err().to_string(),
            "TransactionContext Error: Cannot FORCE CHECKPOINT: the current transaction has been started for this database"
        );
    }

    #[test]
    fn table_constraints() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE p (a INTEGER PRIMARY KEY, b VARCHAR UNIQUE, CHECK (a < 10))",
        );
        run(&mut c, "INSERT INTO p VALUES (1, 'x'), (2, NULL), (3, NULL)");
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        assert_eq!(
            error(&mut c, "INSERT INTO p VALUES (1, 'y')"),
            "Constraint Error: Duplicate key \"a: 1\" violates primary key constraint."
        );
        assert_eq!(
            error(&mut c, "INSERT INTO p VALUES (4, 'x')"),
            "Constraint Error: Duplicate key \"b: x\" violates unique constraint."
        );
        assert_eq!(
            error(&mut c, "INSERT INTO p VALUES (NULL, 'z')"),
            "Constraint Error: NOT NULL constraint failed: p.a"
        );
        assert_eq!(
            error(&mut c, "INSERT INTO p VALUES (11, 'z')"),
            "Constraint Error: CHECK constraint failed on table \"p\" with expression CHECK((a < 10))"
        );
        // a failed INSERT leaves nothing behind, and its keys are free
        assert_eq!(
            error(&mut c, "INSERT INTO p VALUES (5, 'a'), (5, 'b')"),
            "Constraint Error: PRIMARY KEY or UNIQUE constraint violation: duplicate key \"5\""
        );
        run(&mut c, "INSERT INTO p VALUES (5, 'a')");
        run(&mut c, "UPDATE p SET a = a + 1");
        assert_eq!(run(&mut c, "SELECT a FROM p ORDER BY a"), [["2"], ["3"], ["4"], ["6"]]);
        assert_eq!(
            error(&mut c, "UPDATE p SET a = 3 WHERE a = 2"),
            "Constraint Error: Duplicate key \"a: 3\" violates primary key constraint."
        );
        run(&mut c, "DELETE FROM p WHERE a = 2");
        run(&mut c, "INSERT INTO p VALUES (2, 'x')");

        run(&mut c, "CREATE TABLE f (i INTEGER REFERENCES p)");
        run(&mut c, "INSERT INTO f VALUES (2), (NULL)");
        assert_eq!(
            error(&mut c, "INSERT INTO f VALUES (7)"),
            "Constraint Error: Violates foreign key constraint because key \"a: 7\" does not exist in the referenced table"
        );
        assert!(error(&mut c, "DELETE FROM p WHERE a = 2").contains("key \"i: 2\" is still referenced"));
        assert!(error(&mut c, "UPDATE p SET a = 8 WHERE a = 2").contains("is still referenced"));
        assert!(error(&mut c, "DROP TABLE p").contains("main key table of the table \"f\""));
        run(&mut c, "DROP TABLE f");
        run(&mut c, "DROP TABLE p");

        // a rollback brings back the keys it took away
        run(&mut c, "CREATE TABLE u (i INTEGER UNIQUE)");
        run(&mut c, "INSERT INTO u VALUES (1)");
        run(&mut c, "BEGIN");
        run(&mut c, "DELETE FROM u");
        run(&mut c, "INSERT INTO u VALUES (2)");
        run(&mut c, "ROLLBACK");
        run(&mut c, "INSERT INTO u VALUES (2)");
        assert!(c.query("INSERT INTO u VALUES (1)").is_err());
    }

    #[test]
    fn upserts() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE t (i INTEGER PRIMARY KEY, j INTEGER DEFAULT 7, k VARCHAR)",
        );
        run(&mut c, "INSERT INTO t VALUES (1, 1, 'a')");
        assert_eq!(
            run(&mut c, "INSERT INTO t (i, k) VALUES (2, 'b') RETURNING i, j"),
            [["2", "7"]]
        );
        assert_eq!(
            run(
                &mut c,
                "INSERT INTO t VALUES (1, 9, 'x'), (3, 3, 'c') ON CONFLICT DO NOTHING"
            ),
            [["1"]]
        );
        assert_eq!(
            run(
                &mut c,
                "INSERT INTO t VALUES (1, 5, 'y'), (4, 4, 'd') ON CONFLICT (i) DO UPDATE SET j = j + excluded.j RETURNING *"
            ),
            [["1", "6", "a"], ["4", "4", "d"]]
        );
        run(
            &mut c,
            "INSERT INTO t VALUES (2, 0, 'z') ON CONFLICT (i) DO UPDATE SET j = 1 WHERE excluded.j > 0",
        );
        run(&mut c, "INSERT OR REPLACE INTO t VALUES (3, 30, 'cc')");
        run(&mut c, "INSERT OR IGNORE INTO t VALUES (3, 31, 'ccc')");
        assert_eq!(
            run(&mut c, "SELECT i, j, k FROM t ORDER BY i"),
            [["1", "6", "a"], ["2", "7", "b"], ["3", "30", "cc"], ["4", "4", "d"]]
        );
        run(&mut c, "CREATE TABLE u (a INTEGER, b INTEGER)");
        run(&mut c, "INSERT INTO u BY NAME SELECT 1 AS b, 2 AS a");
        run(&mut c, "WITH x AS (SELECT 5 AS a) INSERT INTO u SELECT a, a FROM x");
        assert_eq!(run(&mut c, "FROM u ORDER BY a"), [["2", "1"], ["5", "5"]]);
    }

    #[test]
    fn window_functions() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t (g INTEGER, v INTEGER)");
        run(
            &mut c,
            "INSERT INTO t VALUES (1, 10), (1, 20), (1, 20), (2, 5), (2, NULL)",
        );
        let window = |c: &mut ClientContext, over: &str| {
            let sql = format!("SELECT {over} FROM t ORDER BY g, v NULLS LAST, 1");
            run(c, &sql)
                .into_iter()
                .map(|mut r| r.remove(0))
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(
            window(&mut c, "row_number() OVER (PARTITION BY g ORDER BY v)"),
            "1 2 3 1 2"
        );
        assert_eq!(window(&mut c, "rank() OVER (PARTITION BY g ORDER BY v)"), "1 2 2 1 2");
        assert_eq!(window(&mut c, "dense_rank() OVER (ORDER BY g)"), "1 1 1 2 2");
        assert_eq!(
            window(&mut c, "sum(v) OVER (PARTITION BY g ORDER BY v)"),
            "10 50 50 5 5"
        );
        assert_eq!(
            window(
                &mut c,
                "sum(v) OVER (PARTITION BY g ORDER BY v ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)"
            ),
            "10 30 40 5 5"
        );
        assert_eq!(
            window(
                &mut c,
                "count(*) OVER (ORDER BY v RANGE BETWEEN 5 PRECEDING AND 5 FOLLOWING)"
            ),
            "2 2 2 2 1"
        );
        assert_eq!(
            window(&mut c, "lag(v, 1, -1) OVER (PARTITION BY g ORDER BY v)"),
            "-1 10 20 -1 5"
        );
        assert_eq!(
            window(
                &mut c,
                "first_value(v) OVER (PARTITION BY g ORDER BY v DESC NULLS FIRST)"
            ),
            "20 20 20 NULL NULL"
        );
        assert_eq!(window(&mut c, "ntile(2) OVER (ORDER BY g, v)"), "1 1 1 2 2");
        assert_eq!(
            run(
                &mut c,
                "SELECT g FROM t QUALIFY row_number() OVER (ORDER BY v DESC NULLS LAST) = 1 ORDER BY g"
            ),
            [["1"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT g, sum(sum(v)) OVER (ORDER BY g) FROM t GROUP BY g ORDER BY g"
            ),
            [["1", "50"], ["2", "55"]]
        );
        assert_eq!(
            c.query("SELECT 1 FROM t WHERE rank() OVER () = 1")
                .unwrap_err()
                .to_string(),
            "Binder Error: WHERE clause cannot contain window functions!"
        );
    }

    #[test]
    fn alter_table() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t (i INTEGER, j INTEGER, CHECK (i < 10))");
        run(&mut c, "INSERT INTO t VALUES (1, 2), (3, NULL)");
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "ALTER TABLE t ADD COLUMN k VARCHAR DEFAULT 'x'");
        run(&mut c, "ALTER TABLE t RENAME COLUMN i TO a");
        assert_eq!(run(&mut c, "SELECT a, k FROM t ORDER BY a"), [["1", "x"], ["3", "x"]]);
        assert_eq!(
            error(&mut c, "INSERT INTO t (a) VALUES (11)"),
            "Constraint Error: CHECK constraint failed on table \"t\" with expression CHECK((a < 10))"
        );
        run(
            &mut c,
            "ALTER TABLE t ALTER COLUMN j TYPE VARCHAR USING a::VARCHAR || 'z'",
        );
        assert_eq!(run(&mut c, "SELECT j FROM t ORDER BY a"), [["1z"], ["3z"]]);
        run(&mut c, "ALTER TABLE t DROP COLUMN k");
        run(&mut c, "ALTER TABLE t ADD PRIMARY KEY (a)");
        assert!(c.query("INSERT INTO t VALUES (1, 'dup')").is_err());
        run(&mut c, "ALTER TABLE t RENAME TO u");
        assert_eq!(run(&mut c, "SELECT count(*) FROM u"), [["2"]]);
        run(&mut c, "ALTER TABLE IF EXISTS missing RENAME TO other");

        // a rollback brings the old entry back
        run(&mut c, "BEGIN");
        run(&mut c, "ALTER TABLE u ADD COLUMN extra INTEGER");
        run(&mut c, "ALTER TABLE u RENAME TO v");
        run(&mut c, "ROLLBACK");
        assert_eq!(run(&mut c, "SELECT * FROM u ORDER BY a"), [["1", "1z"], ["3", "3z"]]);

        run(&mut c, "CREATE TABLE f (i INTEGER REFERENCES u)");
        assert_eq!(
            error(&mut c, "ALTER TABLE u RENAME TO w"),
            "Dependency Error: Cannot alter entry \"u\" because there are entries that depend on it."
        );
        run(&mut c, "ALTER TABLE u ADD COLUMN extra INTEGER");
        run(&mut c, "INSERT INTO f VALUES (3)");
        assert!(c.query("INSERT INTO f VALUES (5)").is_err());
        run(&mut c, "CREATE VIEW w AS SELECT 1 AS x");
        run(&mut c, "ALTER VIEW w RENAME TO w2");
        assert_eq!(run(&mut c, "FROM w2"), [["1"]]);
    }

    #[test]
    fn indexes() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t (i INTEGER, j VARCHAR)");
        run(
            &mut c,
            "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (NULL, 'c'), (NULL, 'd')",
        );
        let error = |c: &mut ClientContext, sql: &str| c.query(sql).unwrap_err().to_string();
        run(&mut c, "CREATE INDEX plain ON t (j)");
        run(&mut c, "CREATE UNIQUE INDEX u ON t (i)");
        assert_eq!(
            error(&mut c, "INSERT INTO t VALUES (1, 'x')"),
            "Constraint Error: Duplicate key \"i: 1\" violates unique constraint."
        );
        run(&mut c, "INSERT INTO t VALUES (NULL, 'x')");
        assert_eq!(
            error(&mut c, "CREATE UNIQUE INDEX v ON t ((i % 1))"),
            "Constraint Error: Data contains duplicates on indexed column(s)"
        );
        assert_eq!(
            error(&mut c, "CREATE INDEX u ON t (j)"),
            "Catalog Error: Index with name \"u\" already exists!"
        );
        run(&mut c, "CREATE INDEX IF NOT EXISTS u ON t (j)");
        assert!(error(&mut c, "ALTER TABLE t RENAME TO w").contains("Cannot alter entry \"t\""));
        run(
            &mut c,
            "INSERT INTO t VALUES (1, 'y') ON CONFLICT (i) DO UPDATE SET j = excluded.j",
        );
        assert_eq!(run(&mut c, "SELECT j FROM t WHERE i = 1"), [["y"]]);

        run(&mut c, "BEGIN");
        run(&mut c, "DROP INDEX u");
        run(&mut c, "INSERT INTO t VALUES (1, 'z')");
        run(&mut c, "ROLLBACK");
        assert!(c.query("INSERT INTO t VALUES (1, 'z')").is_err());
        run(&mut c, "DROP INDEX u");
        run(&mut c, "INSERT INTO t VALUES (1, 'z')");
        assert_eq!(
            error(&mut c, "DROP INDEX u"),
            "Catalog Error: Index with name u does not exist!"
        );
        run(&mut c, "DROP INDEX IF EXISTS u");
    }

    #[test]
    fn stats_function() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE t AS SELECT range i, CASE WHEN range % 2 = 0 THEN NULL ELSE range::DOUBLE END d FROM range(10)",
        );
        assert_eq!(
            run(&mut c, "SELECT stats(i), stats(d) FROM t LIMIT 1"),
            [[
                // a column of a table has the count of its distinct values
                "{'approx_unique': 10, 'has_no_null': true, 'has_null': false, 'max': 9, 'min': 0}",
                "{'approx_unique': 5, 'has_no_null': true, 'has_null': true, 'max': 9.0, 'min': 1.0}"
            ]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT s.min, s.max FROM (SELECT stats(i + 1) s FROM t WHERE i > 5 LIMIT 1)"
            ),
            [["6", "10"]]
        );
        assert_eq!(
            run(&mut c, "SELECT stats(NULL), stats(42)"),
            [[
                "{'has_no_null': false, 'has_null': true}",
                "{'has_no_null': true, 'has_null': false, 'max': 42, 'min': 42}"
            ]]
        );
        // without the optimizer nothing works the statistics out
        run(&mut c, "SET enable_optimizer = false");
        assert_eq!(run(&mut c, "SELECT stats(i) FROM t LIMIT 1"), [["NULL"]]);
        run(&mut c, "SET enable_optimizer = true");
        assert_eq!(
            run(&mut c, "SELECT stats('abc')"),
            [[
                "{'has_no_null': true, 'has_null': false, 'has_unicode': false, 'max': abc, 'max_string_length': 3, \
                 'min': abc, 'min_string_length': 3}"
            ]]
        );
    }

    #[test]
    fn aggregate_states_of_cpp_layout() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        assert_eq!(
            run(
                &mut c,
                "SELECT count(*) EXPORT_STATE, sum(i::SMALLINT) EXPORT_STATE, sum(i) EXPORT_STATE, \
                 avg(i) EXPORT_STATE, min(i) EXPORT_STATE, first(i) EXPORT_STATE, list(i) EXPORT_STATE \
                 FROM range(1, 4) t(i)"
            ),
            [[
                "3",
                "6",
                "6",
                "{'count': 3, 'value': 6}",
                "1",
                "{'value': 1}",
                "[1, 2, 3]"
            ]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT typeof(sum(1) EXPORT_STATE), sum(i) EXPORT_STATE, first(i) EXPORT_STATE, \
                 any_value(NULL::INTEGER) EXPORT_STATE FROM range(0) t(i)"
            ),
            [["AGGREGATE_STATE", "NULL", "NULL", "NULL"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT finalize(combine(to_aggregate_state([1, 2], 'list', ['INTEGER']), \
                 to_aggregate_state([3], 'list', ['INTEGER']))), \
                 finalize(to_aggregate_state({'count': 2, 'value': 5::HUGEINT}, 'avg', ['BIGINT']))"
            ),
            [["[3, 1, 2]", "2.5"]]
        );
        assert!(error(&mut c, "SELECT to_aggregate_state(1, 'nope', ['INTEGER'])").contains("nope does not exist"));
    }

    #[test]
    fn logging() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        let logs = "SELECT scope, type, log_level, message FROM pintaildb_logs WHERE type = 'QueryLog'";
        assert!(run(&mut c, "FROM pintaildb_logs").is_empty());
        run(&mut c, "SET enable_logging = true");
        run(&mut c, "SELECT 1;");
        // a statement does not see the entry of its own query
        assert_eq!(run(&mut c, logs), [["CONNECTION", "QueryLog", "INFO", "SELECT 1;"]]);
        run(&mut c, "SET enable_logging = false");
        assert_eq!(run(&mut c, logs).len(), 3);
        assert_eq!(
            error(&mut c, "SET logging_storage = 'quack'"),
            "Invalid Input Error: Log storage 'quack' is not yet registered"
        );
        assert_eq!(run(&mut c, "SELECT current_setting('enable_logging')"), [["0"]]);
        run(&mut c, "CALL truncate_pintaildb_logs()");
        run(&mut c, "CALL enable_logging('QueryLog', level = 'debug')");
        assert_eq!(
            run(
                &mut c,
                "SELECT current_setting('logging_mode'), current_setting('enabled_log_types')"
            ),
            [["ENABLE_SELECTED", "QueryLog"]]
        );
        run(&mut c, "CALL enable_logging()");
        run(
            &mut c,
            "SELECT write_log('hello', log_type := 'mine', level := 'warning', return_value := 42)",
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT type, log_level, message FROM pintaildb_logs WHERE type = 'mine'"
            ),
            [["mine", "WARNING", "hello"]]
        );
        assert_eq!(
            error(&mut c, "CALL enable_logging('nope')"),
            "Invalid Input Error: Unknown log type: 'nope'"
        );
        assert!(error(&mut c, "PRAGMA enable_logging").contains("try `CALL \"enable_logging\"(...)`"));
    }

    #[test]
    fn session_values() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "SET profiling_renderer_settings = MAP {'operator_casing': 'upper'}",
        );
        run(&mut c, "SET VARIABLE v = 40 + 2");
        run(&mut c, "SET VARIABLE q = (SELECT 'SELECT 7')");
        assert_eq!(
            run(&mut c, "SELECT getvariable('v'), getvariable('missing')"),
            [["42", "NULL"]]
        );
        assert_eq!(run(&mut c, "FROM query(getvariable('q'))"), [["7"]]);
        run(&mut c, "RESET VARIABLE v");
        assert_eq!(run(&mut c, "SELECT getvariable('v')"), [["NULL"]]);
        assert_eq!(run(&mut c, "SELECT current_setting('default_order')"), [["ASC"]]);
        run(&mut c, "SET null_order = 'postgres'");
        assert_eq!(
            run(
                &mut c,
                "SELECT name, value, scope, aliases FROM pintaildb_settings() WHERE name LIKE '%null_order' ORDER BY name"
            ),
            [
                [
                    "default_null_order",
                    "NULLS_LAST_ON_ASC_FIRST_ON_DESC",
                    "GLOBAL",
                    "[null_order]"
                ],
                ["null_order", "NULLS_LAST_ON_ASC_FIRST_ON_DESC", "GLOBAL", "[]"]
            ]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT count(*) FROM pintaildb_settings(debug := true) WHERE name = 'debug_enable_caching_operators'"
            ),
            [["1"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT count(*) FROM pintaildb_settings(include_all := true) WHERE name IN ('threads', 'debug_enable_caching_operators')"
            ),
            [["2"]]
        );
        assert_eq!(
            error(&mut c, "FROM pintaildb_settings(include_all := NULL)"),
            "Invalid Input Error: Cannot use NULL as argument for include_all"
        );
        assert_eq!(
            error(&mut c, "FROM pintaildb_settings(include_all := true, debug := true)"),
            "Invalid Input Error: Cannot combine include_all := true with the debug or deprecated filters"
        );
        assert!(c.query("SELECT current_setting('nonsense')").is_err());
        assert_eq!(
            run(
                &mut c,
                "SELECT chr(65), contains('abc', 'b'), lpad('a', 3, 'xy'), rpad('abcd', 2, 'x'), nullif(1, 1), nullif(1, 2)"
            ),
            [["A", "true", "xya", "ab", "NULL", "1"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT greatest(1, NULL, 3), least(2.5, 1), greatest('a', 'b'), signbit(-1.0)"
            ),
            [["3", "1.0", "b", "true"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT count(DISTINCT random()), count(DISTINCT uuid()) FROM range(100)"
            ),
            [["100", "100"]]
        );
    }

    #[test]
    fn function_library() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        assert_eq!(
            run(
                &mut c,
                "SELECT substring('hello', 2, 3), replace('aXb', 'X', '-'), trim('  a '), left('abc', 2), \
                 printf('%05.1f|%-3s|%d', 3.14159::DOUBLE, 'a', 7), format('{}-{:03d}', 'x', 5), \
                 md5('abc'), split_part('a,b', ',', 2)"
            ),
            [[
                "ell",
                "a-b",
                "a",
                "ab",
                "003.1|a  |7",
                "x-005",
                "900150983cd24fb0d6963f7d28e17f72",
                "b"
            ]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT regexp_matches('abc', 'b'), regexp_replace('aaa', 'a', 'b', 'g'), \
                 regexp_extract('a1', '([a-z])(\\d)', 2), sqrt(16), round(2.675::DOUBLE, 2), pow(2, 10)"
            ),
            [["true", "bbb", "1", "4.0", "2.67", "1024.0"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT year(DATE '2024-03-15'), date_part('dow', DATE '2024-03-15'), \
                 DATE '2024-01-31' + INTERVAL 1 MONTH, DATE '2024-03-15' + 1, DATE '2024-03-15' - DATE '2024-03-01', \
                 date_trunc('month', TIMESTAMP '2024-03-15 10:00:00'), date_diff('month', DATE '2024-01-31', DATE '2024-03-01'), \
                 strftime(DATE '2024-03-05', '%d/%m/%Y %a'), strptime('05/03/2024', '%d/%m/%Y')"
            ),
            [[
                "2024",
                "5",
                "2024-02-29 00:00:00",
                "2024-03-16",
                "14",
                "2024-03-01 00:00:00",
                "2",
                "05/03/2024 Tue",
                "2024-03-05 00:00:00"
            ]]
        );
    }

    #[test]
    fn aggregates_and_lambdas() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "SET lambda_syntax='ENABLE_SINGLE_ARROW'");
        run(&mut c, "CREATE TABLE t (g INTEGER, v INTEGER, s VARCHAR)");
        run(
            &mut c,
            "INSERT INTO t VALUES (1, 1, 'a'), (1, 3, 'b'), (2, 5, NULL), (2, 7, 'c')",
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT string_agg(s, '-'), median(v), quantile_disc(v, 0.5), quantile_cont(v, [0.0, 1.0]), \
                 mode(g), arg_max(s, v), bool_or(v > 6), stddev_pop(v) > 2, bit_or(v), count_if(v > 2) FROM t"
            ),
            [["a-b-c", "4.0", "3", "[1.0, 7.0]", "1", "c", "true", "true", "7", "3"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT string_agg(s, ',' ORDER BY v DESC) FROM t GROUP BY g ORDER BY g"
            ),
            [["b,a"], ["c"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT list_transform([1, 2], x -> x + 1), list_filter([1, 2, 3], x -> x > 1), \
                 list_reduce([1, 2, 3], (a, b) -> a + b), list_transform([10], (x, i) -> x + i)"
            ),
            [["[2, 3]", "[2, 3]", "6", "[11]"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT g, list_transform([1], x -> x + g) FROM t GROUP BY g ORDER BY g"
            ),
            [["1", "[2]"], ["2", "[3]"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT list_contains([1, 2], 2), list_position([1, 2], 2), list_sum([1, 2]), list_aggr([1, 3], 'max'), \
                 list_reverse([1, 2]), flatten([[1], [2, 3]]), list_has_any([1], [1, 2]), list_resize([1], 2)"
            ),
            [["true", "2", "3", "3", "[2, 1]", "[1, 2, 3]", "true", "[1, NULL]"]]
        );
    }

    fn error(context: &mut ClientContext, sql: &str) -> String {
        context.query(sql).expect_err("the statement fails").to_string()
    }

    #[test]
    fn pivot_and_unpivot() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE s(y INT, q VARCHAR, v INT)");
        run(&mut c, "INSERT INTO s VALUES (1, 'a', 10), (1, 'b', 20), (2, 'a', 30)");
        assert_eq!(
            run(&mut c, "SELECT * FROM s PIVOT (sum(v) FOR q IN ('a', 'b')) ORDER BY y"),
            [["1", "10", "20"], ["2", "30", "NULL"]]
        );
        assert_eq!(
            run(&mut c, "PIVOT s ON q USING sum(v) GROUP BY y ORDER BY y"),
            [["1", "10", "20"], ["2", "30", "NULL"]]
        );
        run(&mut c, "CREATE TABLE w(id INT, a INT, b INT)");
        run(&mut c, "INSERT INTO w VALUES (1, 5, NULL)");
        assert_eq!(run(&mut c, "UNPIVOT w ON a, b INTO NAME n VALUE x"), [["1", "a", "5"]]);
    }

    #[test]
    fn columns_expressions() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t(a1 INT, a2 INT, b INT)");
        run(&mut c, "INSERT INTO t VALUES (1, 2, 3), (4, 5, 6)");
        assert_eq!(run(&mut c, "SELECT max(COLUMNS('a.')) FROM t"), [["4", "5"]]);
        assert_eq!(run(&mut c, "SELECT COLUMNS(['b']) FROM t WHERE a1 = 1"), [["3"]]);
        assert_eq!(run(&mut c, "SELECT * LIKE 'a%' FROM t WHERE a1 = 1"), [["1", "2"]]);
        assert_eq!(run(&mut c, "SELECT count(*) FROM t WHERE COLUMNS('a.') > 1"), [["1"]]);
    }

    #[test]
    fn temporary_objects() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t AS SELECT 1 AS x");
        run(&mut c, "CREATE TEMPORARY TABLE t AS SELECT 2 AS x");
        assert_eq!(run(&mut c, "SELECT x FROM t"), [["2"]]);
        run(&mut c, "DROP TABLE t");
        assert_eq!(run(&mut c, "SELECT x FROM t"), [["1"]]);
    }

    #[test]
    fn generated_columns() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t(a INT, b AS (a + 1), c INT, d AS (b * c))");
        run(&mut c, "INSERT INTO t VALUES (1, 2)");
        assert_eq!(run(&mut c, "SELECT * FROM t"), [["1", "2", "2", "4"]]);
        assert_eq!(run(&mut c, "SELECT s FROM t x(p, q, r, s)"), [["4"]]);
        assert!(error(&mut c, "INSERT INTO t (b) VALUES (1)").contains("generated"));
        assert!(error(&mut c, "ALTER TABLE t DROP COLUMN a").contains("dependency"));
        run(&mut c, "ALTER TABLE t RENAME a TO z");
        assert_eq!(run(&mut c, "SELECT b FROM t"), [["2"]]);
        assert!(error(&mut c, "CREATE TABLE u(x AS (y), y AS (x), z INT)").contains("Circular"));
    }

    #[test]
    fn describe_and_summarize() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t(a INT PRIMARY KEY, b VARCHAR DEFAULT 'x')");
        assert_eq!(
            run(&mut c, "DESCRIBE t"),
            [
                ["a", "INTEGER", "NO", "PRI", "NULL", "NULL"],
                ["b", "VARCHAR", "YES", "NULL", "'x'", "NULL"]
            ]
        );
        assert_eq!(run(&mut c, "SHOW TABLES"), [["t"]]);
        assert_eq!(run(&mut c, "SELECT table_name FROM pintaildb_tables"), [["t"]]);
        assert_eq!(
            run(&mut c, "SELECT column_name, count FROM (SUMMARIZE t)"),
            [["a", "0"], ["b", "0"]]
        );
    }

    #[test]
    fn merge_into() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t(k INT, v INT)");
        run(&mut c, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)");
        let merge = "MERGE INTO t USING (VALUES (1, 11), (4, 44)) s(k, v) USING (k) \
                     WHEN MATCHED THEN UPDATE SET v = s.v \
                     WHEN NOT MATCHED THEN INSERT VALUES (s.k, s.v) \
                     WHEN NOT MATCHED BY SOURCE AND t.k = 3 THEN DELETE";
        assert_eq!(run(&mut c, merge), [["3"]]);
        assert_eq!(
            run(&mut c, "SELECT * FROM t ORDER BY k"),
            [["1", "11"], ["2", "20"], ["4", "44"]]
        );
        assert!(
            error(
                &mut c,
                "MERGE INTO t USING (VALUES (1), (1)) s(k) USING (k) WHEN MATCHED THEN DELETE"
            )
            .contains("more than once")
        );
    }

    #[test]
    fn asof_positional_and_mark_joins() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE p(t INT, v INT)");
        run(&mut c, "INSERT INTO p VALUES (1, 10), (5, 50)");
        run(&mut c, "CREATE TABLE q(t INT)");
        run(&mut c, "INSERT INTO q VALUES (0), (3), (9)");
        assert_eq!(
            run(
                &mut c,
                "SELECT q.t, v FROM q ASOF LEFT JOIN p ON q.t >= p.t ORDER BY q.t"
            ),
            [["0", "NULL"], ["3", "10"], ["9", "50"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT * FROM (VALUES (1), (2)) a(x) POSITIONAL JOIN (VALUES (3)) b(y)"
            ),
            [["1", "3"], ["2", "NULL"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT t, __mark_join_marker FROM q JOIN BY (TYPE MARK) p ON q.t = p.t ORDER BY t"
            ),
            [["0", "false"], ["3", "false"], ["9", "false"]]
        );
    }

    #[test]
    fn recursive_cte_using_key() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        let sql = "WITH RECURSIVE t(k, v) USING KEY (k) AS (SELECT 1, 0 UNION ALL \
                   SELECT k, v + 1 FROM t WHERE v < 3) SELECT * FROM t";
        assert_eq!(run(&mut c, sql), [["1", "3"]]);
    }

    #[test]
    fn samples_and_percent_limits() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        assert_eq!(
            run(
                &mut c,
                "SELECT count(*) FROM range(100) USING SAMPLE 7 ROWS (reservoir, 1)"
            ),
            [["7"]]
        );
        assert_eq!(
            run(&mut c, "SELECT count(*) FROM (SELECT * FROM range(100) LIMIT 10%)"),
            [["10"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT DISTINCT ON (x) x, y FROM (VALUES (1, 2), (1, 1), (2, 3)) t(x, y) ORDER BY x, y"
            ),
            [["1", "1"], ["2", "3"]]
        );
    }

    #[test]
    fn row_subqueries_and_outer_aggregates() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(&mut c, "CREATE TABLE t(a INT, b INT)");
        run(&mut c, "INSERT INTO t VALUES (1, 2), (3, 4)");
        assert_eq!(run(&mut c, "SELECT a FROM t WHERE (a, b) IN (SELECT 3, 4)"), [["3"]]);
        assert_eq!(
            run(
                &mut c,
                "SELECT max(a) > ANY(SELECT a FROM t WHERE a > min(t2.a)) FROM t t2"
            ),
            [["false"]]
        );
    }

    #[test]
    fn explain_names_the_operators() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "SET profiling_renderer_settings = MAP {'operator_casing': 'upper'}",
        );
        run(&mut c, "CREATE TABLE t(a INT)");
        let plan = run(&mut c, "EXPLAIN SELECT a FROM t ORDER BY a");
        assert_eq!(plan[0][0], "physical_plan");
        assert!(plan[0][1].contains("ORDER_BY"));
    }

    #[test]
    fn a_finished_limit_lets_the_operators_above_it_drain() {
        let mut c = ClientContext::new(DatabaseInstance::new());
        run(
            &mut c,
            "CREATE TABLE a AS SELECT i AS id, i % 100 AS k FROM range(10000) t(i)",
        );
        run(&mut c, "CREATE TABLE b AS SELECT 0 AS z, id, k FROM a");
        // the LIMIT is done after its first chunk, with the cross product still on its first output
        assert_eq!(
            run(&mut c, "SELECT count(*) FROM (SELECT id FROM a LIMIT 2) a CROSS JOIN b"),
            [["20000"]]
        );
        assert_eq!(
            run(
                &mut c,
                "SELECT p.k, n FROM (SELECT b.k, count(*) AS n FROM (SELECT id FROM a LIMIT 2) a \
                 CROSS JOIN b GROUP BY b.k) p WHERE p.k = 42"
            ),
            [["42", "200"]]
        );
        // the same for a hash join with more matches than fit in one output chunk
        assert_eq!(
            run(
                &mut c,
                "SELECT count(*) FROM (SELECT 0 AS z FROM a LIMIT 2) a JOIN b ON a.z = b.z"
            ),
            [["20000"]]
        );
        // a LIMIT above the join still ends the pipeline
        assert_eq!(
            run(
                &mut c,
                "SELECT count(*) FROM (SELECT a.id FROM a CROSS JOIN b LIMIT 5000) t"
            ),
            [["5000"]]
        );
    }
}

/// `CatalogSearchEntry`: a schema of the search path, with the catalog it was given (or took from the default
/// entry, empty for the default database) and the database that is.
#[derive(Debug, Clone)]
struct SearchEntry {
    catalog: String,
    database: String,
    schema: String,
}

impl SearchEntry {
    /// `CatalogSearchEntry::ParseInternal`: `[catalog.]schema`, parts optionally double-quoted, up to a comma.
    fn parse_one(input: &[char], at: &mut usize) -> Result<(String, String)> {
        let mut parts: Vec<String> = Vec::new();
        let mut entry = String::new();
        let parser = |message: &str| Error::new(ErrorKind::Parser, message.to_string());
        loop {
            let mut finished = false;
            while *at < input.len() {
                match input[*at] {
                    '"' => {
                        *at += 1;
                        let mut closed = false;
                        while *at < input.len() {
                            if input[*at] == '"' {
                                if input.get(*at + 1) == Some(&'"') {
                                    entry.push('"');
                                    *at += 2;
                                    continue;
                                }
                                *at += 1;
                                closed = true;
                                break;
                            }
                            entry.push(input[*at]);
                            *at += 1;
                        }
                        if !closed {
                            return Err(parser("Unterminated quote in qualified name!"));
                        }
                    }
                    '.' => break,
                    ',' => {
                        finished = true;
                        break;
                    }
                    c => {
                        entry.push(c);
                        *at += 1;
                    }
                }
            }
            if *at >= input.len() {
                finished = true;
            }
            if entry.is_empty() {
                return Err(parser("Unexpected dot - empty CatalogSearchEntry"));
            }
            if parts.len() == 2 {
                return Err(parser(
                    "Too many dots - expected [schema] or [catalog.schema] for CatalogSearchEntry",
                ));
            }
            parts.push(std::mem::take(&mut entry));
            *at += 1;
            if finished {
                break;
            }
        }
        Ok(match parts.len() {
            1 => (String::new(), parts.remove(0)),
            _ => (parts.remove(0), parts.remove(0)),
        })
    }

    /// `CatalogSearchEntry::Parse`.
    fn parse(input: &str) -> Result<(String, String)> {
        let chars: Vec<char> = input.chars().collect();
        let mut at = 0;
        let entry = Self::parse_one(&chars, &mut at)?;
        if at < chars.len() {
            return Err(Error::new(
                ErrorKind::Parser,
                format!("Failed to convert entry \"{input}\" to CatalogSearchEntry - expected a single entry"),
            ));
        }
        Ok(entry)
    }

    /// `CatalogSearchEntry::ParseList`.
    fn parse_list(input: &str) -> Result<Vec<(String, String)>> {
        let chars: Vec<char> = input.chars().collect();
        let mut at = 0;
        let mut entries = Vec::new();
        while at < chars.len() {
            entries.push(Self::parse_one(&chars, &mut at)?);
        }
        Ok(entries)
    }

    /// `CatalogSearchEntry::WriteOptionallyQuoted`.
    fn quoted(name: &str) -> String {
        if name.contains(['.', ',', '"']) {
            format!("\"{}\"", name.replace('"', "\"\""))
        } else {
            name.to_string()
        }
    }

    fn entry_text(catalog: &str, schema: &str) -> String {
        if catalog.is_empty() {
            Self::quoted(schema)
        } else {
            format!("{}.{}", Self::quoted(catalog), Self::quoted(schema))
        }
    }

    /// `CatalogSearchEntry::ListToString`.
    fn list_text(entries: &[SearchEntry]) -> String {
        entries
            .iter()
            .map(|entry| Self::entry_text(&entry.catalog, &entry.schema))
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// The views that read the table or view `name` of `schema`, and those that read them in turn.
fn view_dependents(
    catalog: &Catalog,
    schema: &str,
    name: &str,
) -> Vec<(Arc<pintaildb_core::catalog::SchemaCatalogEntry>, String)> {
    let mut found: Vec<(Arc<pintaildb_core::catalog::SchemaCatalogEntry>, String)> = Vec::new();
    let mut pending = vec![(schema.to_string(), name.to_string())];
    while let Some((schema, name)) = pending.pop() {
        for entry_schema in catalog.schemas() {
            for entry in entry_schema.tables_and_views() {
                let TableOrView::View(view) = entry else { continue };
                if view.depends_on(&schema, &name)
                    && !found
                        .iter()
                        .any(|(s, n)| s.ident() == entry_schema.ident() && *n == view.name)
                {
                    pending.push((view.schema.clone(), view.name.clone()));
                    found.push((entry_schema.clone(), view.name.clone()));
                }
            }
        }
    }
    found
}

/// `DependencyManager::DropObject` for the views that read what is dropped: dropped with CASCADE, an error
/// without.
fn drop_view_dependents(catalog: &Catalog, schema: &str, name: &str, kind: &str, cascade: bool) -> Result<()> {
    let dependents = view_dependents(catalog, schema, name);
    if dependents.is_empty() {
        return Ok(());
    }
    if !cascade {
        let mut message = format!("Cannot drop entry \"{name}\" because there are entries that depend on it.\n");
        for (_, view) in &dependents {
            message += &format!("view \"{view}\" depends on {} \"{name}\".\n", kind.to_lowercase());
        }
        message += "Use DROP...CASCADE to drop all dependents.";
        return Err(Error::new(ErrorKind::Dependency, message));
    }
    for (schema, view) in dependents {
        schema.drop_entry(&view, "View")?;
    }
    Ok(())
}

/// The macros that read the entry `name` of `schema` (a table or view for `None`, else a macro of that
/// kind), and those that call them in turn.
fn macro_dependents(
    catalog: &Catalog,
    schema: &str,
    name: &str,
    kind: Option<bool>,
) -> Vec<(
    Arc<pintaildb_core::catalog::SchemaCatalogEntry>,
    Arc<pintaildb_core::catalog::MacroCatalogEntry>,
)> {
    let mut found: Vec<(
        Arc<pintaildb_core::catalog::SchemaCatalogEntry>,
        Arc<pintaildb_core::catalog::MacroCatalogEntry>,
    )> = Vec::new();
    let mut pending = vec![(schema.to_string(), name.to_string(), kind)];
    while let Some((schema, name, kind)) = pending.pop() {
        for entry_schema in catalog.schemas() {
            for table_macro in [false, true] {
                for entry in entry_schema.macro_entries(table_macro) {
                    let reads = match kind {
                        None => entry.depends_on_entry(&schema, &name),
                        Some(kind) => entry.depends_on_macro(&schema, &name, kind),
                    };
                    if reads
                        && !found.iter().any(|(s, e)| {
                            s.ident() == entry_schema.ident() && e.name == entry.name && e.table_macro == table_macro
                        })
                    {
                        pending.push((entry_schema.ident(), entry.name.clone(), Some(table_macro)));
                        found.push((entry_schema.clone(), entry));
                    }
                }
            }
        }
    }
    found
}

/// Whether `dependencies`, or what they call in turn, include the macro `name` of `schema`.
fn macro_reaches(
    catalog: &Catalog,
    dependencies: &[pintaildb_core::catalog::MacroDependency],
    schema: &str,
    name: &str,
    table_macro: bool,
) -> bool {
    let mut seen: Vec<(String, String, bool)> = Vec::new();
    let mut pending: Vec<pintaildb_core::catalog::MacroDependency> = dependencies.to_vec();
    while let Some(dependency) = pending.pop() {
        let Some(kind) = dependency.table_macro else { continue };
        if dependency.schema.eq_ignore_ascii_case(schema)
            && dependency.name.eq_ignore_ascii_case(name)
            && kind == table_macro
        {
            return true;
        }
        let key = (dependency.schema.to_lowercase(), dependency.name.to_lowercase(), kind);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if let Some(entry) = catalog
            .get_schema(&dependency.schema)
            .and_then(|s| s.get_macro(&dependency.name, kind))
        {
            pending.extend(entry.dependencies.iter().cloned());
        }
    }
    false
}

/// `DependencyManager::DropObject` for the macros that read what is dropped: dropped with CASCADE, an error
/// without.
fn drop_macro_dependents(
    catalog: &Catalog,
    schema: &str,
    name: &str,
    kind: Option<bool>,
    type_name: &str,
    cascade: bool,
) -> Result<()> {
    let dependents = macro_dependents(catalog, schema, name, kind);
    // `ExtractDependencies`: a table depends on the scalar macros its expressions call, also through other macros
    let mut tables = Vec::new();
    if kind == Some(false) {
        tables = table_dependents(catalog, schema, name);
    }
    if dependents.is_empty() && tables.is_empty() {
        return Ok(());
    }
    if !cascade {
        return Err(macro_in_use(name, type_name, &tables, &dependents));
    }
    if let Some(unclear) = tables.iter().find(|table| !table.certain) {
        return Err(Error::new(
            ErrorKind::Dependency,
            format!(
                "Cannot drop entry \"{name}\" with CASCADE because table \"{}\" calls \"{name}\" or a macro that uses it, \
                 and more than one schema has a macro of the name it calls.\nDrop the table first if it is to go too.",
                unclear.table
            ),
        ));
    }
    for (schema, entry) in dependents {
        schema.drop_macro(&entry.name, entry.table_macro);
    }
    for TableDependent { schema, table, .. } in tables {
        schema.drop_entry(&table, "Table")?;
    }
    Ok(())
}

/// The error of dropping or replacing `name`, which `tables` and `macros` use.
fn macro_in_use(
    name: &str,
    type_name: &str,
    tables: &[TableDependent],
    macros: &[(Arc<SchemaCatalogEntry>, Arc<pintaildb_core::catalog::MacroCatalogEntry>)],
) -> Error {
    let type_name = type_name.to_lowercase();
    let mut message = format!("Cannot drop entry \"{name}\" because there are entries that depend on it.\n");
    for TableDependent { table, .. } in tables {
        message += &format!("table \"{table}\" depends on {type_name} \"{name}\".\n");
    }
    for (_, entry) in macros {
        message += &format!(
            "{} \"{}\" depends on {type_name} \"{name}\".\n",
            entry.type_name().to_lowercase(),
            entry.name,
        );
    }
    message += "Use DROP...CASCADE to drop all dependents.";
    Error::new(ErrorKind::Dependency, message)
}

/// A table that calls a macro.
struct TableDependent {
    schema: Arc<SchemaCatalogEntry>,
    table: String,
    /// whether no other macro can be meant, so that CASCADE may drop the table
    certain: bool,
}

/// A scalar macro that is dropped, or one that calls it.
struct CalledMacro {
    schema: String,
    name: String,
    /// as in `TableDependent`
    certain: bool,
}

/// Whether `call`, in an expression of an entry of `owner`, calls one of `macros`, and if so whether that is certain: the
/// expression has only the name as it was written.
fn calls_macro(
    catalog: &Catalog,
    owner: &SchemaCatalogEntry,
    call: &pintaildb_parser::ast::QualifiedName,
    macros: &[CalledMacro],
) -> Option<bool> {
    use pintaildb_core::catalog::{DEFAULT_SCHEMA, TEMP_SCHEMA};
    if !macros.iter().any(|called| called.name.eq_ignore_ascii_case(&call.name)) {
        return None;
    }
    let one_of = |schema: &str| {
        macros
            .iter()
            .find(|called| called.schema.eq_ignore_ascii_case(schema) && called.name.eq_ignore_ascii_case(&call.name))
            .map(|called| called.certain)
    };
    let written: Vec<&String> = call.qualification.iter().filter(|q| !q.is_empty()).collect();
    if let Some(last) = written.last() {
        // `database.macro` is in `main`
        let in_main = written.len() == 1 && catalog.get_schema(last).is_none();
        // (three parts can name another database)
        let certain = written.len() == 1 || written[0].eq_ignore_ascii_case(&catalog.name);
        return one_of(if in_main { DEFAULT_SCHEMA } else { last }).map(|called| called && certain);
    }
    let own = owner.ident();
    let with_name: Vec<String> = catalog
        .schemas()
        .iter()
        .filter(|schema| schema.get_macro(&call.name, false).is_some_and(|entry| !entry.internal))
        .map(|schema| schema.ident())
        // what stays depends on nothing temporary
        .filter(|schema| own.eq_ignore_ascii_case(TEMP_SCHEMA) || !schema.eq_ignore_ascii_case(TEMP_SCHEMA))
        .collect();
    let only = with_name.len() == 1;
    // the schema of the entry comes first, then `main`, and the built-in functions before the other schemas, one of
    // which was on the search path when the entry was created
    let nearest = [own.as_str(), DEFAULT_SCHEMA]
        .into_iter()
        .find(|schema| with_name.iter().any(|with| with.eq_ignore_ascii_case(schema)));
    match nearest {
        Some(schema) => one_of(schema).map(|called| called && only),
        None if pintaildb_core::planner::binder::is_system_function(&call.name) => None,
        None => with_name
            .iter()
            .find_map(|schema| one_of(schema))
            .map(|called| called && only),
    }
}

/// [`calls_macro`] for all calls in `expressions`: certain if one of them is.
fn call_macros(
    catalog: &Catalog,
    owner: &SchemaCatalogEntry,
    expressions: &mut [Expr],
    macros: &[CalledMacro],
) -> Option<bool> {
    let mut certain = None;
    for expression in expressions {
        pintaildb_parser::transformer::visit_expr_mut(expression, &mut |e: &mut Expr| {
            if let pintaildb_parser::ast::ExprKind::Function(function) = &e.kind
                && let Some(sure) = calls_macro(catalog, owner, &function.name, macros)
            {
                certain = Some(sure || certain == Some(true));
            }
        });
    }
    certain
}

/// The tables of `catalog` whose generated columns, defaults or checks call the scalar macro `name` of `schema`, or
/// another one that calls it.
fn table_dependents(catalog: &Catalog, schema: &str, name: &str) -> Vec<TableDependent> {
    let mut macros = vec![CalledMacro {
        schema: schema.to_string(),
        name: name.to_string(),
        certain: true,
    }];
    loop {
        let before = macros.len();
        for owner in catalog.schemas() {
            for entry in owner.macro_entries(false) {
                let schema = owner.ident();
                let known = |called: &CalledMacro| {
                    called.schema.eq_ignore_ascii_case(&schema) && called.name.eq_ignore_ascii_case(&entry.name)
                };
                if entry.internal || macros.iter().any(known) {
                    continue;
                }
                let mut bodies: Vec<Expr> = (entry.macros.iter())
                    .filter_map(|m| match &m.body {
                        pintaildb_parser::ast::MacroBody::Scalar(body) => Some((**body).clone()),
                        _ => None,
                    })
                    .collect();
                if let Some(certain) = call_macros(catalog, &owner, &mut bodies, &macros) {
                    macros.push(CalledMacro {
                        schema,
                        name: entry.name.clone(),
                        certain,
                    });
                }
            }
        }
        if macros.len() == before {
            break;
        }
    }
    let mut found = Vec::new();
    for owner in catalog.schemas() {
        for entry in owner.tables_and_views() {
            let pintaildb_core::catalog::TableOrView::Table(table) = entry else {
                continue;
            };
            let mut expressions: Vec<Expr> = table.generated.iter().map(|column| column.expr.clone()).collect();
            for constraint in &table.constraints {
                if let pintaildb_core::catalog::TableConstraint::Check { parsed, .. } = constraint {
                    expressions.push((**parsed).clone());
                }
            }
            for text in table.columns.iter().filter_map(|column| column.default_text.as_deref()) {
                expressions.extend(pintaildb_parser::parse_expression(text));
            }
            if let Some(certain) = call_macros(catalog, &owner, &mut expressions, &macros) {
                found.push(TableDependent {
                    schema: owner.clone(),
                    table: table.name.clone(),
                    certain,
                });
            }
        }
    }
    found
}

/// `DependencyManager::AlterObject`: an entry that views read changes only in ways that keep what they read.
fn check_alter_dependents(catalog: &Catalog, schema: &str, name: &str) -> Result<()> {
    if view_dependents(catalog, schema, name).is_empty() {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::Dependency,
        format!("Cannot alter entry \"{name}\" because there are entries that depend on it."),
    ))
}

/// The rows of the row groups of a table in a file, if all but the last have the same number.
fn stored_group_rows(source: &dyn pintaildb_core::catalog::TableSource) -> Option<usize> {
    let groups = source.group_count();
    if groups < 2 {
        return None;
    }
    let first = source.group_rows(0);
    // a scan maps chunks to groups, so a group is whole chunks
    if first == 0 || !first.is_multiple_of(pintaildb_common::STANDARD_VECTOR_SIZE) {
        return None;
    }
    ((1..groups - 1).all(|g| source.group_rows(g) == first) && source.group_rows(groups - 1) <= first).then_some(first)
}

/// Whether `plan` reads the data of the database (a table, or a file), which `PreparedStatementData` does not keep
/// a plan of.
fn reads_database(plan: &pintaildb_core::planner::logical::LogicalOperator) -> bool {
    use pintaildb_core::planner::logical::LogicalOperatorKind as K;
    matches!(
        plan.kind,
        K::Get { .. } | K::CsvScan { .. } | K::ParquetScan { .. } | K::JsonScan { .. }
    ) || plan.children.iter().any(reads_database)
}

/// What EXECUTE runs: the statement, the values of its parameters, and those given as other than literals.
type BoundExecute = (Arc<PreparedStatementData>, HashMap<String, Value>, HashSet<String>);

/// The call of a configuring table function that a `SELECT * FROM f(...)` is, and nothing more (CALL f(...) is that
/// SELECT).
fn configuring_select(statement: &Statement) -> Option<Expr> {
    use pintaildb_parser::ast::{QueryNodeKind, TableRefKind};
    let Statement::Select(select) = statement else {
        return None;
    };
    let QueryNodeKind::Select(node) = &select.node.kind else {
        return None;
    };
    if !select.node.modifiers.is_empty() || !select.node.cte_map.0.is_empty() {
        return None;
    }
    let TableRefKind::TableFunction { function, .. } = &node.from_table.kind else {
        return None;
    };
    let ExprKind::Function(call) = &function.kind else {
        return None;
    };
    let plain = node.select_list.len() == 1
        && matches!(&node.select_list[0].kind, ExprKind::Star(star) if star.relation_name.is_empty() && star.expr.is_none())
        && node.where_clause.is_none()
        && node.having.is_none()
        && node.qualify.is_none()
        && node.groups.group_expressions.is_empty();
    let configuring = call.name.qualification.iter().all(String::is_empty)
        && [
            "enable_logging",
            "disable_logging",
            "truncate_pintaildb_logs",
            "enable_profiling",
            "disable_profiling",
        ]
        .iter()
        .any(|name| call.name.name.eq_ignore_ascii_case(name));
    (plain && configuring).then(|| (**function).clone())
}

/// What a database file can't hold is refused before it is created: the log is written from what the catalog has, so an
/// entry that can't be written would keep everything after it out of the file too. An older storage version holds less,
/// as the baseline's serializer has it (`JoinRef::SerializedRefType` of a NEAREST join before v2.0.0); a database in
/// memory (`in_file` is false) refuses only that.
pub(crate) fn check_storable_in(
    catalog: &pintaildb_core::catalog::Catalog,
    in_file: bool,
    check: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use pintaildb_common::serializer::StorageVersion;
    let checked = match catalog.storage_version() {
        Some(version) if in_file || version < StorageVersion::V2_0_0 => {
            pintaildb_core::storage::serialization::to_stored::for_version(version, check)
        }
        None if in_file => check(),
        _ => return Ok(()),
    };
    match checked {
        Err(error) if !in_file && error.kind != ErrorKind::Serialization => Ok(()),
        checked => checked,
    }
}
