//! pintail: an analytical SQL database engine, ported from the C++ baseline.
//!
//! A [`Database`] is in memory or in a file; a [`Connection`] runs SQL on it ([`Connection::query`],
//! [`Connection::prepare`]), adds rows with an [`Appender`], gives results as Arrow record batches
//! ([`Connection::query_arrow`]) or a chunk at a time ([`Connection::stream`]), and runs [`Relation`]s, queries built a
//! step at a time.

/// The Arrow crate the record batches of [`Connection::query_arrow`] are of.
pub use ::arrow;
pub use pintaildb_common::file_system::{RemoteStats, SecretValues, is_remote};
pub use pintaildb_common::interrupt::InterruptHandle;
pub use pintaildb_common::types::{Date, Interval, LogicalType, LogicalTypeId, Time, Timestamp};
pub use pintaildb_common::value::Value;
pub use pintaildb_common::vector::DataChunk;
pub use pintaildb_common::{Error, ErrorKind, Result};
pub use pintaildb_core::execution::file_system::StatementFiles;
pub use pintaildb_core::execution::result_stream::{STREAM_BUFFER_CHUNKS, StreamItem, reader_stopped};
/// What a replacement scan reads in place of a table ([`Database::add_replacement_scan`]).
pub use pintaildb_core::planner::binder::{Replacement, ReplacementScan};
pub use pintaildb_database::MaterializedQueryResult as QueryResult;
pub use pintaildb_database::{panic_error, with_error_location};
/// The parsed form of SQL ([`Connection::parse`]): statements and expressions that
/// [`Connection::query_statement`] runs, built from parts or changed after parsing.
pub use pintaildb_parser::ast;

/// Whether `path` is a data file (Parquet, CSV, JSON, compressed or not) that opens as views over it rather than as a
/// database.
pub fn is_data_file(path: &std::path::Path) -> bool {
    pintaildb_core::storage::is_open_file(path)
}
pub use pintaildb_database::{OpenTransaction, SessionState, SessionWatch, TemporaryEntry};
pub use pintaildb_database::{RemoteAccess, RemoteSecretRefresh};
pub use pintaildb_database::{StatementProperties, StatementReturnType, StatementType};
pub use pintaildb_database::{TableDescription, TableDescriptionColumn};

/// The configuration options (`DBConfig::GetOptionByIndex` / `GetOptionByName`).
pub mod settings {
    pub use pintaildb_database::settings::SetScope;
    pub use pintaildb_database::settings::{
        ExtensionOption, SettingDefinition, SettingLookupScope, all_settings, find_setting,
    };
}

/// `Value::DefaultCastAs`: `value` cast to `ty`, as a SQL `CAST` would.
pub fn cast_value(value: &Value, ty: &LogicalType) -> Result<Value> {
    pintaildb_core::function::cast::cast_value(value, ty)
}

/// `VectorOperations::Cast`: the first `count` rows of `source` cast to `ty`, as a SQL `CAST` would.
pub fn cast_vector(
    source: &pintaildb_common::vector::Vector,
    ty: &LogicalType,
    count: usize,
) -> Result<pintaildb_common::vector::Vector> {
    let mut result = pintaildb_common::vector::Vector::new(ty.clone(), count);
    pintaildb_core::function::cast::cast_vector(
        source,
        &mut result,
        count,
        pintaildb_core::function::cast::CastMode::Strict,
    )?;
    Ok(result)
}

/// User-defined functions: scalar, aggregate and table functions a client registers on a database
/// ([`Connection::register_scalar_functions`], ...) and implements through the traits here, which the engine calls
/// on whole chunks.
/// Log storages a client registers.
pub mod logging {
    pub use pintaildb_core::logging::{LogLevel, LogStorageCallback};
}

/// The profile of a statement (`QueryProfileResult`), as `pintaildb_get_profiling_info` walks it.
pub mod profiling {
    pub use pintaildb_core::execution::profiler::{ProfileResult, ProfileResultKind};
}

pub mod udf {
    pub use pintaildb_common::vector::Vector;
    pub use pintaildb_core::function::udf::*;
    /// A bound expression, as a scalar function's bind sees its arguments (`pintaildb_expression`).
    pub use pintaildb_core::planner::expression::BoundExpr as Expression;

    /// `ExpressionExecutor::EvaluateScalar`: the value of a foldable expression.
    pub fn fold(expression: &Expression) -> crate::Result<crate::Value> {
        pintaildb_core::execution::expression_executor::evaluate_scalar(expression)
    }
}

mod arrow_export;
mod arrow_import;

/// What [`Connection::query_arrow_stream`] gives: the result's schema, then its rows.
#[derive(Debug)]
pub enum ArrowStreamItem {
    Schema(arrow::datatypes::SchemaRef),
    Batch(arrow::record_batch::RecordBatch),
}

/// A [`StreamItem`] reader that hands `on_item` the schema and a record batch per chunk.
fn arrow_stream(mut on_item: impl FnMut(ArrowStreamItem) -> Result<()>) -> impl FnMut(StreamItem) -> Result<()> {
    let mut columns: Option<(arrow::datatypes::SchemaRef, Vec<LogicalType>)> = None;
    move |item| match item {
        StreamItem::Columns { names, types } => {
            let schema = std::sync::Arc::new(arrow_schema_of(&names, &types));
            on_item(ArrowStreamItem::Schema(schema.clone()))?;
            columns = Some((schema, types));
            Ok(())
        }
        StreamItem::Chunk(mut chunk) => {
            let Some((schema, types)) = &columns else {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "a result chunk came before its columns",
                ));
            };
            on_item(ArrowStreamItem::Batch(chunk_batch(&mut chunk, schema, types)?))
        }
    }
}
pub use arrow_export::{arrow_schema, arrow_schema_of, arrow_type, chunk_batch, chunk_batches, record_batches};
pub use arrow_import::{arrow_chunks, arrow_into_vector, arrow_logical_type};
pub mod frame;
mod instance_cache;
mod relation;
pub use relation::{JoinKind, Relation};

use pintaildb_database::{ClientContext, DatabaseInstance, PreparedStatementData};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A database instance (`PintailDB` / `DatabaseInstance` in C++).
#[derive(Debug)]
pub struct Database {
    instance: Arc<DatabaseInstance>,
    path: Option<PathBuf>,
    read_only: bool,
}

impl Database {
    pub fn open_in_memory() -> Result<Self> {
        Ok(Self {
            instance: DatabaseInstance::new(),
            path: None,
            read_only: false,
        })
    }

    /// Opens a database file, or makes it if there is none and `read_only` isn't set. Tables stay in
    /// the file. A commit goes to its write-ahead log, which survives a crash, and the log goes
    /// into the file on `CHECKPOINT`, when it gets large and when the database goes away.
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> Result<Self> {
        Ok(Self {
            instance: DatabaseInstance::open_file(path.as_ref(), read_only)?,
            path: Some(path.as_ref().to_path_buf()),
            read_only,
        })
    }

    /// [`Database::open`], unless this process has the file open already: then that database, so that every
    /// connection to the file sees the same tables and commits (`DBInstanceCache`, which the C++ baseline's Python
    /// package opens files through). Asking for it with another `read_only` than it was opened with is an error.
    pub fn open_shared(path: impl AsRef<Path>, read_only: bool) -> Result<Self> {
        instance_cache::open_shared(path.as_ref(), read_only)
    }

    fn from_instance(instance: Arc<DatabaseInstance>, path: &Path, read_only: bool) -> Self {
        Self {
            instance,
            path: Some(path.to_path_buf()),
            read_only,
        }
    }

    fn instance(&self) -> &Arc<DatabaseInstance> {
        &self.instance
    }

    /// Opens the remote database file `path` (`s3://`, `https://`, ...) with `settings` (`s3_region`,
    /// `s3_access_key_id`, ...) given to that file alone: its blocks are read with them, while the statements run on
    /// the database see only their own settings and secrets. [`Database::open`] of a remote path is this with none.
    pub fn open_remote(path: &str, read_only: bool, settings: Vec<(String, Value)>) -> Result<Self> {
        Self::open_remote_with(
            path,
            read_only,
            RemoteAccess {
                settings,
                ..RemoteAccess::default()
            },
        )
    }

    /// [`Database::open_remote`] with a secret as well, as R2, Google Cloud Storage and Azure need, and with credentials
    /// that are replaced while the database is open, such as session tokens: when the store refuses the keys the file
    /// is read with, `access.refresh` is asked for the secret as it is now, and the request is sent once more with it.
    pub fn open_remote_with(path: &str, read_only: bool, access: RemoteAccess) -> Result<Self> {
        Ok(Self {
            instance: DatabaseInstance::open_remote_file(Path::new(path), read_only, access)?,
            path: Some(PathBuf::from(path)),
            read_only,
        })
    }

    /// Warnings since the last call, which gives each of them once. So far there is one: a part of the
    /// write-ahead log of the file, or of a database attached to this one, could not be read when it was opened, and the
    /// changes in it were left out.
    /// Ask after opening a database and after an `ATTACH`.
    pub fn take_warnings(&self) -> Vec<String> {
        self.instance.take_warnings()
    }

    /// What the database's remote file systems read and wrote, and their requests, so far.
    pub fn remote_stats(&self) -> Arc<RemoteStats> {
        self.instance.remote_stats().clone()
    }

    /// [`Database::open`], making a new file in the storage version named `version` (e.g. `v1.0.0`),
    /// as the `storage_compatibility_version` of C++'s config does.
    pub fn open_with_storage_version(path: impl AsRef<Path>, read_only: bool, version: &str) -> Result<Self> {
        Ok(Self {
            instance: DatabaseInstance::open_file_with_version(path.as_ref(), read_only, version)?,
            path: Some(path.as_ref().to_path_buf()),
            read_only,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Whether `self` and `other` are the same database: one opened, or opened again while it was open.
    pub fn same_database(&self, other: &Database) -> bool {
        Arc::ptr_eq(&self.instance, &other.instance)
    }

    /// `count` workers in this process for the fragments of queries on this database (`docs/DISTRIBUTED.md` §7),
    /// each running a fragment on `threads` threads: a connection given them with [`Connection::set_workers`] sends
    /// them each fragment it can as an envelope, which they read and run apart from it.
    pub fn local_workers(
        &self,
        count: usize,
        threads: usize,
    ) -> pintaildb_core::execution::exchange::workers::LocalWorkers {
        self.instance.local_workers(count, threads)
    }

    /// From now on, no connection to this database can give credentials for remote files (`CREATE SECRET`, the settings
    /// and URL parameters with keys), nor use or see those of this machine (stored secrets, the environment): remote
    /// files are read anonymously. For a server, whose users' statements get no rights but those its operator
    /// configures. It cannot be undone; call it before the first connection.
    pub fn refuse_client_credentials(&self) {
        self.instance.refuse_client_credentials();
    }

    /// Lets every connection of this database read the remote files at `scope` and under it (`s3://bucket`,
    /// `s3://bucket/folder`) with `access`: not write them, and no other file. A connection never sees the keys, and its
    /// own settings and secrets don't count for those files. For a server, whose operator lists what its users'
    /// statements may read with the server's keys ([`Database::refuse_client_credentials`]).
    pub fn grant_remote_files(&self, scope: &str, access: RemoteAccess) -> Result<()> {
        self.instance.grant_remote_files(scope, access)
    }

    /// Gives every connection made from now on `workers`, as [`Connection::set_workers`] gives them to one.
    pub fn set_workers(
        &self,
        workers: Option<std::sync::Arc<dyn pintaildb_core::execution::exchange::workers::Workers>>,
    ) {
        self.instance.set_workers(workers);
    }

    pub fn connect(&self) -> Result<Connection> {
        Ok(Connection {
            context: ClientContext::new(self.instance.clone()),
        })
    }

    /// Adds a replacement scan to the database (`DBConfig::replacement_scans`): for a table name the catalog does
    /// not have, `scan` may give what to read instead, rows or a table function call. Every connection to the
    /// database, those open now too, consults it after the scans of its own
    /// ([`Connection::add_replacement_scan`]); an error from it fails the query.
    pub fn add_replacement_scan(&self, scan: impl Fn(&str) -> Option<Result<Replacement>> + Send + Sync + 'static) {
        self.instance.add_replacement_scan(Arc::new(scan));
    }

    /// Whether the database, or a database attached to it, has the name `name` (`Catalog::GetCatalogEntry`).
    pub fn has_catalog(&self, name: &str) -> bool {
        self.instance.catalog_named(name).is_some()
    }

    /// `Catalog::GetEntry` with `OnEntryNotFound::RETURN_NULL`: the kind and the name of the entry `name` of `kind`
    /// in schema `schema` of the catalog `catalog` (a table's lookup finds views too, as their entries are in one
    /// set); `None` when there is none.
    pub fn catalog_entry(
        &self,
        catalog: &str,
        kind: CatalogEntryKind,
        schema: &str,
        name: &str,
    ) -> Option<(CatalogEntryKind, String)> {
        use pintaildb_core::catalog::TableOrView;
        let catalog = self.instance.catalog_named(catalog)?;
        match kind {
            CatalogEntryKind::Schema => catalog
                .get_schema(name)
                .map(|schema| (CatalogEntryKind::Schema, schema.name.clone())),
            CatalogEntryKind::Table | CatalogEntryKind::View => {
                catalog.get_schema(schema)?;
                match catalog.get_entry(Some(schema), None, name).ok()? {
                    TableOrView::Table(table) => Some((CatalogEntryKind::Table, table.name.clone())),
                    TableOrView::View(view) => Some((CatalogEntryKind::View, view.name.clone())),
                }
            }
            CatalogEntryKind::Sequence => catalog
                .get_schema(schema)?
                .get_sequence(name)
                .map(|sequence| (CatalogEntryKind::Sequence, sequence.name.clone())),
            CatalogEntryKind::Type => catalog
                .get_schema(schema)?
                .get_type(name)
                .map(|_| (CatalogEntryKind::Type, name.to_string())),
            _ => None,
        }
    }

    /// A handle that does not keep the database alive (`weak_ptr<DatabaseInstance>`, as `DBInstanceCache` holds it):
    /// [`WeakDatabase::upgrade`] gives the database back while anything (a [`Database`], a [`Connection`]) still has
    /// it.
    pub fn downgrade(&self) -> WeakDatabase {
        WeakDatabase {
            instance: Arc::downgrade(&self.instance),
            path: self.path.clone(),
            read_only: self.read_only,
        }
    }

    /// The value of a setting that can't change while the database runs (`pintaildb_api`, `custom_user_agent`), as the
    /// configuration it opens with gives it.
    pub fn set_startup_setting(&self, name: &str, value: &str) {
        self.instance.set_startup_setting(name, Value::varchar(value));
    }

    /// `DBConfig::TryGetCurrentSetting`: the database's value of setting `name` (not that of a connection), or its
    /// default.
    pub fn lookup_setting(&self, name: &str) -> Option<(Value, settings::SettingLookupScope)> {
        self.instance.lookup_setting(name)
    }

    /// The database's file system, with the opener of the statement this thread runs on it, if any.
    pub fn statement_files(&self) -> StatementFiles {
        self.instance.statement_files()
    }

    /// Registers a log storage (`pintaildb_register_log_storage`) under `name`, which `SET logging_storage` can then
    /// select: each log entry goes to it. False when a storage has the name already.
    pub fn register_log_storage(&self, name: &str, storage: Arc<dyn logging::LogStorageCallback>) -> bool {
        self.instance.register_log_storage(name, storage)
    }
}

/// The kind of a catalog entry (`CatalogType`), as `pintaildb_catalog_entry_type` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogEntryKind {
    Table,
    Schema,
    View,
    Index,
    PreparedStatement,
    Sequence,
    Collation,
    Type,
    Database,
}

/// [`Database::downgrade`].
#[derive(Debug, Clone)]
pub struct WeakDatabase {
    instance: std::sync::Weak<DatabaseInstance>,
    path: Option<PathBuf>,
    read_only: bool,
}

impl WeakDatabase {
    /// The database, if it is still open.
    pub fn upgrade(&self) -> Option<Database> {
        Some(Database {
            instance: self.instance.upgrade()?,
            path: self.path.clone(),
            read_only: self.read_only,
        })
    }
}

/// A connection to a [`Database`].
#[derive(Debug)]
pub struct Connection {
    context: ClientContext,
}

impl Connection {
    /// Runs one or more `;`-separated statements and returns the result of the last one.
    pub fn query(&mut self, sql: &str) -> Result<QueryResult> {
        self.context.query(sql)
    }

    /// [`Self::query`] for showing only the two ends of a result: the result of a SELECT has its first and its last
    /// `keep` rows, and counts the others, which take no memory. Reading one of those is an error
    /// (`try_value` and the chunks of the collection; `value` gives NULL).
    pub fn query_ends(&mut self, sql: &str, keep: usize) -> Result<QueryResult> {
        self.context.query_ends(sql, keep)
    }

    /// Whether queries choose by themselves to run on the GPU: `gpu` is `auto`, by the setting or by the environment. For the
    /// shell, which then opens it ahead.
    #[doc(hidden)]
    pub fn gpu_is_automatic(&self) -> bool {
        self.context.gpu_mode() == pintaildb_core::execution::temporary::GpuMode::Auto
    }

    /// Parses `sql` as [`Self::query`] would before running it: each statement with its text, from where it starts to
    /// where the next one does. Run them with [`Self::query_parsed`], which parses nothing again. A parse error is
    /// what [`Self::query`] gives for it, and aborts an open transaction as that does.
    pub fn parse_with_text(&mut self, sql: &str) -> Result<Vec<(ast::Statement, String)>> {
        self.context.parse_with_text(sql)
    }

    /// The settings this session parses SQL with (`integer_division`, `preserve_identifier_case`, ...). Statements
    /// parsed before one of them changed may parse differently now.
    pub fn parser_settings(&self) -> pintaildb_parser::ParserOptions {
        self.context.parser_settings()
    }

    /// Runs a statement [`Self::parse_with_text`] gave, with its text, as [`Self::query`] runs that text.
    pub fn query_parsed(&mut self, statement: ast::Statement, text: &str) -> Result<QueryResult> {
        self.context.query_parsed(statement, text)
    }

    /// [`Self::query_parsed`] as [`Self::query_ends`] runs: of a SELECT, only the first and last `keep` rows.
    pub fn query_parsed_ends(&mut self, statement: ast::Statement, text: &str, keep: usize) -> Result<QueryResult> {
        self.context.query_parsed_ends(statement, text, keep)
    }

    /// Runs `f` in the session of this connection: with ICU loaded, TIMESTAMPTZ values turn into text in its time
    /// zone.
    pub fn in_session<T>(&self, f: impl FnOnce() -> T) -> T {
        self.context.in_session(f)
    }

    /// Prepares one statement, with `?` or `$1` for values given when it runs.
    pub fn prepare(&mut self, sql: &str) -> Result<PreparedStatement> {
        Ok(PreparedStatement {
            data: self.context.prepare(sql)?,
        })
    }

    /// Fails a statement of `sql` that [`Self::prepare`] gave `error` for as [`Self::query`] would have failed it: an
    /// open transaction is aborted, so that only ROLLBACK runs in it (`default_transaction_invalidation_policy` can spare
    /// some errors), and the error it gives back shows the place in `sql`. Preparing alone leaves the transaction as it
    /// was. A server whose clients were told that their statement failed calls this.
    pub fn fail_statement(&mut self, error: &Error, sql: &str) -> Error {
        self.context.fail_statement(error, sql)
    }

    /// Parses `sql` into statements as [`Self::query`] would, with this session's parser settings. A statement can be
    /// changed or built from parts, then run with [`Self::query_statement`].
    pub fn parse(&self, sql: &str) -> Result<Vec<ast::Statement>> {
        self.context.parse(sql)
    }

    /// Parses one expression as it may stand in a select list (`price * qty`, `a AS b`, `* EXCLUDE (c)`), with this
    /// session's parser settings.
    pub fn parse_expression(&self, text: &str) -> Result<ast::Expr> {
        self.context.parse_expression(text)
    }

    /// [`Self::query`] for one statement already parsed or built: it runs as its text would.
    pub fn query_statement(&mut self, statement: ast::Statement) -> Result<QueryResult> {
        self.context.query_statement(statement)
    }

    /// [`Self::prepare`] for one statement already parsed or built. The prepared statement's
    /// [`PreparedStatement::result_columns`] are the names and types of its result, found without running it.
    pub fn prepare_parsed(&mut self, statement: ast::Statement) -> Result<PreparedStatement> {
        Ok(PreparedStatement {
            data: self.context.prepare_parsed(statement)?,
        })
    }

    /// [`Self::query_arrow`] for one statement already parsed or built.
    pub fn query_statement_arrow(
        &mut self,
        statement: ast::Statement,
        batch_rows: usize,
    ) -> Result<Vec<arrow::record_batch::RecordBatch>> {
        let result = self.query_statement(statement)?;
        record_batches(&result, batch_rows)
    }

    /// [`Self::query_stream`] for one statement already parsed or built.
    pub fn query_statement_stream(
        &mut self,
        statement: ast::Statement,
        mut on_item: impl FnMut(StreamItem) -> Result<()>,
    ) -> Result<()> {
        self.context.query_statement_stream(statement, &mut on_item)
    }

    /// [`Self::query_arrow_stream`] for one statement already parsed or built.
    pub fn query_statement_arrow_stream(
        &mut self,
        statement: ast::Statement,
        on_item: impl FnMut(ArrowStreamItem) -> Result<()>,
    ) -> Result<()> {
        let mut on_chunk = arrow_stream(on_item);
        self.context.query_statement_stream(statement, &mut on_chunk)
    }

    /// Runs `sql` and gives its rows as Arrow record batches of up to `batch_rows` rows
    /// (`QueryResult::FetchArrowTable`).
    pub fn query_arrow(&mut self, sql: &str, batch_rows: usize) -> Result<Vec<arrow::record_batch::RecordBatch>> {
        let result = self.query(sql)?;
        record_batches(&result, batch_rows)
    }

    /// [`Self::query_stream`] as Arrow: `on_item` gets the schema of the last statement's result
    /// ([`ArrowStreamItem::Schema`], once), then a record batch per chunk of its rows, converted from the
    /// chunk's typed vectors ([`chunk_batch`]). A SELECT's batches come while it runs.
    pub fn query_arrow_stream(&mut self, sql: &str, on_item: impl FnMut(ArrowStreamItem) -> Result<()>) -> Result<()> {
        let mut on_chunk = arrow_stream(on_item);
        self.context.query_stream(sql, &mut on_chunk)
    }

    /// [`Self::query_arrow_stream`] for a prepared statement, with values for its parameters `1`, `2`, ...
    pub fn execute_arrow_stream(
        &mut self,
        statement: &PreparedStatement,
        values: &[Value],
        on_item: impl FnMut(ArrowStreamItem) -> Result<()>,
    ) -> Result<()> {
        let mut on_chunk = arrow_stream(on_item);
        self.context
            .execute_prepared_stream(&statement.data, values, &mut on_chunk)
    }

    /// Runs `sql` and gives `on_item` the columns of the last statement's result ([`StreamItem::Columns`], once),
    /// then its rows a chunk at a time ([`StreamItem::Chunk`]), as C++'s `StreamQueryResult` does. A SELECT hands its
    /// rows over while it runs, so they are never all in memory: the query waits while `on_item` is
    /// [`STREAM_BUFFER_CHUNKS`] chunks behind. Any other statement's result is gathered first, then given the same way.
    /// An error from `on_item` stops the query, and is what this returns.
    pub fn query_stream(&mut self, sql: &str, mut on_item: impl FnMut(StreamItem) -> Result<()>) -> Result<()> {
        self.context.query_stream(sql, &mut on_item)
    }

    /// [`Self::query_stream`] for a prepared statement, with values for its parameters `1`, `2`, ...
    pub fn execute_stream(
        &mut self,
        statement: &PreparedStatement,
        values: &[Value],
        mut on_item: impl FnMut(StreamItem) -> Result<()>,
    ) -> Result<()> {
        self.context
            .execute_prepared_stream(&statement.data, values, &mut on_item)
    }

    /// Runs `sql` and gives its rows a chunk at a time ([`ChunkedResult::fetch`], as C++'s `QueryResult::Fetch`).
    /// The rows are all there when it returns: the chunks are those of the materialized result.
    pub fn stream(&mut self, sql: &str) -> Result<ChunkedResult> {
        Ok(ChunkedResult {
            result: self.query(sql)?,
            next: 0,
        })
    }

    /// Adds a replacement scan (`DBConfig::replacement_scans`): for a table name the catalog does not have,
    /// `scan` may give the rows to read instead, as column names, types and chunks.
    pub fn add_replacement_scan(
        &mut self,
        scan: impl Fn(&str) -> Option<Result<(Vec<String>, Vec<LogicalType>, std::sync::Arc<Vec<DataChunk>>)>>
        + Send
        + Sync
        + 'static,
    ) {
        self.context
            .add_replacement_scan(std::sync::Arc::new(move |name: &str| {
                scan(name).map(|rows| rows.map(Replacement::Rows))
            }));
    }

    /// Adds a replacement scan that can give either rows or a call of a table function to read instead
    /// ([`Replacement`]), as C++'s replacement scans give a `TableRef`: a table function reads its rows when the
    /// query runs, rather than all of them while it binds.
    pub fn add_replacement(&mut self, scan: impl Fn(&str) -> Option<Result<Replacement>> + Send + Sync + 'static) {
        self.context.add_replacement_scan(std::sync::Arc::new(scan));
    }

    /// Lets this connection, and no other, read and write the file `path` (and its WAL files) while
    /// `enable_external_access` is off, even with `lock_configuration` on. For the program's own work, such as a
    /// backup through `ATTACH`; SQL cannot reach it, and other connections keep the database's `allowed_paths`.
    pub fn allow_path(&mut self, path: &str) {
        self.context.allow_path(path);
    }

    /// Sends the fragments of this connection's queries to `workers` (`docs/DISTRIBUTED.md` §7), or, with none, runs
    /// them in this process. [`Database::local_workers`] makes workers in this process.
    pub fn set_workers(
        &mut self,
        workers: Option<std::sync::Arc<dyn pintaildb_core::execution::exchange::workers::Workers>>,
    ) {
        self.context.set_workers(workers);
    }

    /// The current value of setting `name` for this connection (`current_setting`), or `None` for no such setting.
    pub fn setting(&self, name: &str) -> Option<Value> {
        self.context.setting(name)
    }

    /// `ClientContext::TryGetCurrentSetting`: the current value of setting `name` for this connection and whether it
    /// is the connection's own (`Local`) or the database's or the default (`Global`).
    pub fn lookup_setting(&self, name: &str) -> Option<(Value, settings::SettingLookupScope)> {
        self.context.lookup_setting(name)
    }

    /// The database's file system and this connection's opener (`FileSystem::GetFileSystem(context)`).
    pub fn statement_files(&self) -> StatementFiles {
        self.context.statement_files()
    }

    /// Registers a configuration option on the database (`DBConfig::AddExtensionOption`,
    /// `pintaildb_register_config_option`); one of that name registered before is an error.
    pub fn register_config_option(&self, option: settings::ExtensionOption) -> Result<()> {
        self.context.add_extension_option(option)
    }

    /// `Connection::Interrupt`, from another thread: a handle whose [`InterruptHandle::interrupt`] stops the query
    /// this connection runs with an `INTERRUPT` error ("Interrupted!"). Interrupting while nothing runs stops the next
    /// statement inside an open transaction; a statement that starts a transaction of its own clears it first.
    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.context.interrupt_handle()
    }

    /// A watch on what the connection holds that no other one sees, its open transaction and its temporary tables,
    /// which another thread can read while a [`Self::query_stream`] has the connection. The streamed calls keep it up
    /// to date.
    pub fn watch_session(&mut self) -> SessionWatch {
        self.context.watch_session()
    }

    /// Runs `body`, whose statements `handle` interrupts in place of the connection's own handle. An interrupt that
    /// comes before they start counts too: it stops the first of them, where a statement clears one left on the
    /// connection's own handle. With a new handle for each piece of work, an interrupt is neither lost nor left for the
    /// next piece. A statement that fails clears the handle, so `body` can still clean up.
    pub fn with_interrupt<T>(&mut self, handle: &InterruptHandle, body: impl FnOnce(&mut Connection) -> T) -> T {
        /// Puts the handle there was back, also when `body` panics.
        struct Restore<'a>(&'a mut Connection, Option<(InterruptHandle, bool)>);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                if let Some(previous) = self.1.take() {
                    self.0.context.end_run(previous);
                }
            }
        }
        let previous = self.context.begin_run(handle.clone());
        let run = Restore(self, Some(previous));
        body(&mut *run.0)
    }

    /// `ClientContext::GetConnectionId`: what tells this connection apart from the others of the process.
    pub fn connection_id(&self) -> u64 {
        self.context.connection_id()
    }

    /// Registers scalar functions under one name (`pintaildb_register_scalar_function_set`): each overload joins
    /// those registered before, taking the place of one with the same parameters. Every connection to the database
    /// can call them.
    pub fn register_scalar_functions(&mut self, set: udf::ScalarUdfSet) -> Result<()> {
        self.context.user_functions().register_scalar(set)
    }

    /// Registers aggregate functions under one name (`pintaildb_register_aggregate_function_set`); a name that has
    /// them already is an error.
    pub fn register_aggregate_functions(&mut self, set: udf::AggregateFunctionSet) -> Result<()> {
        self.context.user_functions().register_aggregate(set)
    }

    /// Registers table functions under one name (`pintaildb_register_table_function`): each overload joins those
    /// registered before, taking the place of one with the same parameters.
    pub fn register_table_functions(&mut self, set: udf::TableUdfSet) -> Result<()> {
        self.context.user_functions().register_table(set)
    }

    /// Registers a cast (`CastFunctionSet::RegisterCastFunction`, `pintaildb_register_cast_function`): an explicit
    /// CAST or TRY_CAST from its source type to its target type runs it. A pair of types that has a registered cast
    /// keeps that one.
    pub fn register_cast(&mut self, cast: udf::UserCast) {
        self.context.user_functions().register_cast(cast)
    }

    /// `Connection::GetTableNames` (`pintaildb_get_table_names`): the tables the single statement of `sql` reads, by
    /// name, or as written with `qualified`; tables the catalog does not have count too.
    pub fn get_table_names(&mut self, sql: &str, qualified: bool) -> Result<Vec<String>> {
        self.context.get_table_names(sql, qualified)
    }

    /// The profile of the last statement (`QueryProfiler::GetResult`), while profiling is on and that statement was
    /// profiled with a plan; `None` else.
    pub fn profiling_info(&self) -> Option<Arc<profiling::ProfileResult>> {
        self.context.profiling_info()
    }

    /// Registers a copy function (`pintaildb_register_copy_function`): COPY TO and COPY FROM with its name as the FORMAT
    /// run it. It takes the place of one registered before under its name.
    pub fn register_copy_function(&mut self, function: udf::UserCopyFunction) {
        self.context.user_functions().register_copy(function)
    }

    /// Registers a type under `name` in the system catalog (`pintaildb_register_logical_type`); a name that has a type
    /// there already is an error.
    pub fn register_type(&mut self, name: &str, ty: LogicalType) -> Result<()> {
        self.context.user_functions().register_type(name, ty)
    }

    /// Runs a prepared statement with values for its parameters, in order.
    pub fn execute(&mut self, statement: &PreparedStatement, values: &[Value]) -> Result<QueryResult> {
        self.context.execute_prepared(&statement.data, values)
    }

    /// Runs a prepared statement with values for its parameters by name ([`PreparedStatement::parameter_names`]).
    pub fn execute_named(
        &mut self,
        statement: &PreparedStatement,
        values: std::collections::HashMap<String, Value>,
    ) -> Result<QueryResult> {
        self.context.execute_prepared_named(&statement.data, values)
    }

    /// The type of the last statement of `sql`, and what its result holds (`StatementProperties`); `None` when it
    /// doesn't parse.
    pub fn statement_properties(&self, sql: &str) -> Option<StatementProperties> {
        self.context.statement_properties(sql)
    }

    /// The text of each statement of `sql` (`Connection::ExtractStatements`), to prepare them one at a time.
    pub fn extract_statements(&mut self, sql: &str) -> Result<Vec<String>> {
        self.context.extract_statements(sql)
    }

    /// The names and types of the columns of `catalog.schema.table` (`ClientContext::TableInfo`); without a catalog,
    /// of the database the connection uses.
    pub fn table_columns(
        &self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Vec<(String, LogicalType)>> {
        self.context.table_columns_in(catalog, schema, table)
    }

    /// The DEFAULT of each column of `schema.table` folded to a constant (NULL without one), or `None` for a
    /// default that does not fold, as `Appender::AppendDefault` reads them.
    pub fn table_column_defaults(
        &self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Vec<Option<Value>>> {
        self.context.table_column_defaults(catalog, schema, table)
    }

    /// The transaction that BEGIN opened, if there is one.
    pub fn open_transaction(&self) -> Option<OpenTransaction> {
        self.context.open_transaction()
    }

    /// The names of the database and the schema the connection uses (`current_database()`, `current_schema()`), also
    /// in a transaction that failed, where no query runs.
    pub fn current_names(&self) -> (String, String) {
        self.context.current_names()
    }

    /// `ClientContext::TableInfo`: the table `catalog.schema.table` and its columns (without a catalog, in the
    /// database the connection uses), or `None` when there is no such table, a view not being one.
    pub fn table_info(
        &self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Result<Option<TableDescription>> {
        self.context.table_info(catalog, schema, table)
    }

    /// `ClientContext::Append`: inserts `chunks`, whose columns are `columns` of `schema.table` (names and types,
    /// as [`Connection::table_columns`] gives them), as one INSERT would.
    pub fn append_chunks(
        &mut self,
        catalog: Option<&str>,
        schema: Option<&str>,
        table: &str,
        columns: Vec<(String, LogicalType)>,
        chunks: Vec<DataChunk>,
    ) -> Result<()> {
        self.context.append_in(catalog, schema, table, columns, chunks)
    }

    /// `QueryAppender::FlushInternal`: runs `query`, a single INSERT, DELETE or UPDATE, which reads `chunks` (of
    /// `types`) as the table `table_name` (`appended_data` when empty), with the columns `names` (`col1`, `col2`, ...
    /// for those not named).
    pub fn append_query(
        &mut self,
        query: &str,
        table_name: &str,
        names: Vec<String>,
        types: Vec<LogicalType>,
        chunks: Vec<DataChunk>,
    ) -> Result<()> {
        self.context.append_query(query, table_name, names, types, chunks)
    }
}

impl Connection {
    /// An [`Appender`] that adds rows to the table `table` of the default schema.
    pub fn appender(&mut self, table: &str) -> Result<Appender<'_>> {
        self.appender_in(None, table)
    }

    /// An [`Appender`] that adds rows to `schema.table`.
    pub fn appender_in(&mut self, schema: Option<&str>, table: &str) -> Result<Appender<'_>> {
        let columns = self.context.table_columns(schema, table)?;
        Ok(Appender {
            connection: self,
            schema: schema.map(str::to_string),
            table: table.to_string(),
            columns,
            rows: Vec::new(),
            row: Vec::new(),
        })
    }
}

/// Adds rows to a table, many at a time (`Appender`): rows are kept until [`Appender::flush`], which inserts them
/// as one INSERT would, and which happens on its own when enough have been added and when it goes away.
pub struct Appender<'c> {
    connection: &'c mut Connection,
    schema: Option<String>,
    table: String,
    columns: Vec<(String, LogicalType)>,
    rows: Vec<Vec<Value>>,
    row: Vec<Value>,
}

/// `Appender::FLUSH_COUNT`: the rows it keeps before it flushes them.
const APPENDER_FLUSH_ROWS: usize = 204_800;

impl Appender<'_> {
    /// The types of the columns, in order.
    pub fn types(&self) -> Vec<LogicalType> {
        self.columns.iter().map(|(_, ty)| ty.clone()).collect()
    }

    /// The next value of the current row, cast to the type of its column.
    pub fn append(&mut self, value: impl Into<Value>) -> Result<()> {
        let value = value.into();
        let Some((_, ty)) = self.columns.get(self.row.len()) else {
            return Err(Error::new(ErrorKind::InvalidInput, "Too many appends for chunk!"));
        };
        let cast = if value.is_null() {
            Value::null(ty.clone())
        } else if value.logical_type() == ty {
            value
        } else {
            pintaildb_core::execution::parquet::try_cast_value(&value, ty).ok_or_else(|| {
                Error::new(
                    ErrorKind::Conversion,
                    format!(
                        "Could not convert '{}' to {ty}",
                        value.try_to_string().unwrap_or_default()
                    ),
                )
            })?
        };
        self.row.push(cast);
        Ok(())
    }

    /// `Appender::EndRow`: the current row is complete.
    pub fn end_row(&mut self) -> Result<()> {
        if self.row.len() != self.columns.len() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Call to EndRow before all columns have been appended to!",
            ));
        }
        self.rows.push(std::mem::take(&mut self.row));
        if self.rows.len() >= APPENDER_FLUSH_ROWS {
            self.flush()?;
        }
        Ok(())
    }

    /// A whole row at once.
    pub fn append_row(&mut self, values: impl IntoIterator<Item = Value>) -> Result<()> {
        for value in values {
            self.append(value)?;
        }
        self.end_row()
    }

    /// `Appender::Flush`: inserts the rows added so far.
    pub fn flush(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let types = self.types();
        let rows = std::mem::take(&mut self.rows);
        let mut chunks = Vec::new();
        for batch in rows.chunks(pintaildb_common::STANDARD_VECTOR_SIZE) {
            let mut columns = Vec::with_capacity(types.len());
            for (column, ty) in types.iter().enumerate() {
                let mut vector = pintaildb_common::vector::Vector::new(ty.clone(), batch.len());
                for (at, row) in batch.iter().enumerate() {
                    vector.set_value(at, &row[column])?;
                }
                columns.push(vector);
            }
            chunks.push(pintaildb_common::vector::DataChunk::from_columns(columns, batch.len()));
        }
        self.connection
            .context
            .append(self.schema.as_deref(), &self.table, self.columns.clone(), chunks)
    }

    /// `Appender::Close`: flushes what is left.
    pub fn close(mut self) -> Result<()> {
        self.flush()
    }
}

impl Drop for Appender<'_> {
    /// Like C++'s destructor, a last flush whose error goes nowhere.
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// The rows of a query, a chunk of up to `STANDARD_VECTOR_SIZE` rows at a time.
#[derive(Debug)]
pub struct ChunkedResult {
    result: QueryResult,
    next: usize,
}

impl ChunkedResult {
    pub fn names(&self) -> &[String] {
        &self.result.names
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.result.types
    }

    /// `QueryResult::Fetch`: the next chunk, or `None` after the last, or the error of reading it from the
    /// temporary file it went to.
    pub fn fetch(&mut self) -> Result<Option<DataChunk>> {
        let collection = &self.result.collection;
        while self.next < collection.chunk_count() {
            let chunk = collection.chunk(self.next)?;
            self.next += 1;
            if !chunk.is_empty() {
                return Ok(Some(chunk.into_owned()));
            }
        }
        Ok(None)
    }
}

impl Iterator for ChunkedResult {
    type Item = Result<DataChunk>;

    fn next(&mut self) -> Option<Result<DataChunk>> {
        self.fetch().transpose()
    }
}

/// A statement prepared on a [`Connection`].
#[derive(Debug, Clone)]
pub struct PreparedStatement {
    data: Arc<PreparedStatementData>,
}

impl PreparedStatement {
    /// The names of its parameters, lowercase, in the order they appear: `1`, `2`, ... for `?` and `$1`.
    pub fn parameter_names(&self) -> &[String] {
        self.data.parameter_names()
    }

    /// The type that preparing found for parameter `name` (as [`PreparedStatement::parameter_names`] gives it), from
    /// what the statement does with it (`TryGetParameterType`): `i = $1` with an INTEGER `i`, `CAST($1 AS BIGINT)`,
    /// an INSERT into a column. `None` when its type is only known once a value is bound.
    pub fn parameter_type(&self, name: &str) -> Option<&LogicalType> {
        self.data.parameter_type(name)
    }

    /// The parameters whose types preparing found, by name (`GetExpectedParameterTypes`).
    pub fn parameter_types(&self) -> &std::collections::HashMap<String, LogicalType> {
        self.data.parameter_types()
    }

    /// The names and types of its result columns (`GetNames`, `GetTypes`), when it was bound as it was prepared.
    pub fn result_columns(&self) -> Option<(&[String], &[LogicalType])> {
        self.data.result_columns()
    }

    /// Its type, and what its result holds (`GetStatementType`, `GetStatementProperties`).
    pub fn properties(&self) -> StatementProperties {
        self.data.properties()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_casts_cast_implicitly() {
        /// BOOLEAN to VARCHAR as `yes` / `no`.
        struct YesNo;
        impl udf::CastUdf for YesNo {
            fn cast(
                &self,
                source: &pintaildb_common::vector::Vector,
                result: &mut pintaildb_common::vector::Vector,
                count: usize,
                _try_cast: bool,
            ) -> Result<()> {
                for row in 0..count {
                    let value = match source.get_value(row).data() {
                        pintaildb_common::value::ValueData::Bool(true) => Value::varchar("yes"),
                        pintaildb_common::value::ValueData::Bool(false) => Value::varchar("no"),
                        _ => Value::null(LogicalType::VARCHAR),
                    };
                    result.set_value(row, &value)?;
                }
                Ok(())
            }
        }
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        // BOOLEAN does not cast to VARCHAR implicitly by the rules
        assert!(con.query("SELECT strlen(true)").is_err());
        con.register_cast(udf::UserCast {
            source: LogicalType::BOOLEAN,
            target: LogicalType::VARCHAR,
            implicit_cast_cost: 1,
            function: Arc::new(YesNo),
        });
        // the registered cast's cost lets strlen(VARCHAR) and upper(VARCHAR) take a BOOLEAN, and the cast is the registered one
        let result = con.query("SELECT strlen(true), upper(false), true::VARCHAR").unwrap();
        assert_eq!(result.value(0, 0), Value::bigint(3));
        assert_eq!(result.value(1, 0), Value::varchar("NO"));
        assert_eq!(result.value(2, 0), Value::varchar("yes"));
        let prepared = con.prepare("SELECT strlen(true)").unwrap();
        assert_eq!(con.execute(&prepared, &[]).unwrap().value(0, 0), Value::bigint(3));
    }

    #[test]
    fn append_chunks_and_query_appender() {
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        let dir = std::env::temp_dir().join(format!("pintail_append_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("other.db");
        let _ = std::fs::remove_file(&path);
        con.query(&format!("ATTACH '{}' AS other", path.display())).unwrap();
        con.query("CREATE TABLE other.tbl (i INTEGER, j VARCHAR DEFAULT 'x'); CREATE TABLE t (i INTEGER PRIMARY KEY, v VARCHAR)")
            .unwrap();
        let chunk = |values: &[i32]| {
            let mut chunk = DataChunk::new(&[LogicalType::INTEGER]);
            for (row, value) in values.iter().enumerate() {
                chunk.column_mut(0).data_mut::<i32>()[row] = *value;
            }
            chunk.set_len(values.len());
            chunk
        };
        let columns = vec![("i".to_string(), LogicalType::INTEGER)];
        con.append_chunks(Some("other"), Some("main"), "tbl", columns, vec![chunk(&[1, 2])])
            .unwrap();
        let result = con.query("SELECT sum(i)::BIGINT, min(j) FROM other.tbl").unwrap();
        assert_eq!(result.value(0, 0), Value::bigint(3));
        assert_eq!(result.value(1, 0), Value::varchar("x"));
        // a query appender: the rows as the named table of the one statement, unnamed columns as col1, ...
        con.append_query(
            "INSERT INTO t SELECT col1, 'v' || col1 FROM rows",
            "rows",
            Vec::new(),
            vec![LogicalType::INTEGER],
            vec![chunk(&[5, 6])],
        )
        .unwrap();
        con.append_query(
            "INSERT OR REPLACE INTO t SELECT k, 'w' FROM appended_data",
            "",
            vec!["k".to_string()],
            vec![LogicalType::INTEGER],
            vec![chunk(&[6])],
        )
        .unwrap();
        let result = con.query("SELECT string_agg(v, ',' ORDER BY i) FROM t").unwrap();
        assert_eq!(result.value(0, 0), Value::varchar("v5,w"));
        let err = con
            .append_query(
                "SELECT 1",
                "",
                Vec::new(),
                vec![LogicalType::INTEGER],
                vec![chunk(&[1])],
            )
            .unwrap_err();
        assert!(err.message.contains("Unsupported statement type for appender"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queries_run() {
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        let result = con.query("SELECT 42 AS answer").unwrap();
        assert_eq!(result.names, vec!["answer"]);
        assert_eq!(result.types, vec![LogicalType::INTEGER]);
        assert_eq!(result.value(0, 0), Value::integer(42));
        // connections share the database
        con.query("CREATE TABLE t (i INTEGER); INSERT INTO t VALUES (1), (2)")
            .unwrap();
        let mut other = db.connect().unwrap();
        assert_eq!(other.query("SELECT i FROM t").unwrap().row_count(), 2);
        assert_eq!(con.query("SELECT * FROM t, t AS u").unwrap().row_count(), 4);
        let prepared = con.prepare("SELECT i FROM t WHERE i = $1").unwrap();
        let result = con.execute(&prepared, &[Value::integer(2)]).unwrap();
        assert_eq!(result.value(0, 0), Value::integer(2));
        let result = con.query("SELECT * FROM t WHERE i IN (SELECT i FROM t)").unwrap();
        assert_eq!(result.row_count(), 2);
        // an extension that is neither built in nor installed is not found
        let err = con.query("LOAD spatial").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Io);
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[test]
    fn prepared_parameters_take_types_from_their_uses() {
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        con.query("CREATE TABLE a (i INTEGER, s VARCHAR)").unwrap();
        let type_of = |con: &mut Connection, sql: &str, name: &str| {
            con.prepare(sql)
                .unwrap()
                .parameter_type(name)
                .map(LogicalType::to_string)
        };
        let integer = Some("INTEGER".to_string());
        assert_eq!(type_of(&mut con, "INSERT INTO a VALUES (?, 'x')", "1"), integer);
        assert_eq!(type_of(&mut con, "SELECT sum(i) FROM a WHERE i > ?", "1"), integer);
        assert_eq!(
            type_of(&mut con, "SELECT * FROM a WHERE s = $1", "1"),
            Some("VARCHAR".to_string())
        );
        assert_eq!(
            type_of(&mut con, "SELECT CAST($v AS BIGINT)", "v"),
            Some("BIGINT".to_string())
        );
        assert_eq!(
            type_of(&mut con, "SELECT CAST(CAST($1 AS INTEGER) AS VARCHAR)", "1"),
            integer
        );
        // uses that disagree leave the parameter without a type, as does a use that gives none
        assert_eq!(type_of(&mut con, "SELECT $1::INTEGER + $1::BIGINT", "1"), None);
        let prepared = con.prepare("SELECT $1::INTEGER, $2").unwrap();
        assert_eq!(prepared.parameter_type("1"), Some(&LogicalType::INTEGER));
        assert_eq!(prepared.parameter_type("2"), None);
        // a result column of a parameter of no type is `unknown` (`ParameterNotResolvedException`)
        let (names, types) = prepared.result_columns().unwrap();
        assert_eq!(names, ["unknown"]);
        assert_eq!(types[0].id(), LogicalTypeId::Unknown);
        // values are still bound when it runs
        let result = con
            .execute(&prepared, &[Value::integer(1), Value::varchar("b")])
            .unwrap();
        assert_eq!(result.value(1, 0), Value::varchar("b"));
    }

    #[test]
    fn results_become_record_batches() {
        use arrow::array::{Array, AsArray};
        use arrow::datatypes::DataType;
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        let batches = con
            .query_arrow(
                "SELECT i::INTEGER AS i, 'v' || i AS s, (i * 1.5)::DECIMAL(9, 2) AS d, DATE '2024-01-01' + i::INTEGER AS \
                 day, [i, NULL] AS l, {'a': i, 'b': 'x'} AS st, MAP {'k': i} AS m, CASE WHEN i % 2 = 0 THEN NULL ELSE \
                 i::HUGEINT END AS h, INTERVAL 1 MONTH AS iv FROM range(5) t(i)",
                3,
            )
            .unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].num_rows(), 3);
        assert_eq!(batches[1].num_rows(), 2);
        let schema = batches[0].schema();
        let types: Vec<&DataType> = schema.fields().iter().map(|f| f.data_type()).collect();
        assert_eq!(types[0], &DataType::Int32);
        assert_eq!(types[1], &DataType::Utf8);
        assert_eq!(types[2], &DataType::Decimal128(9, 2));
        assert_eq!(types[3], &DataType::Date32);
        assert!(matches!(types[4], DataType::List(_)));
        assert!(matches!(types[5], DataType::Struct(_)));
        assert!(matches!(types[6], DataType::Map(_, _)));
        assert_eq!(types[7], &DataType::Decimal128(38, 0));
        let ints = batches[1].column(0).as_primitive::<arrow::datatypes::Int32Type>();
        assert_eq!(ints.values().to_vec(), vec![3, 4]);
        assert_eq!(batches[0].column(1).as_string::<i32>().value(2), "v2");
        assert_eq!(
            batches[0]
                .column(2)
                .as_primitive::<arrow::datatypes::Decimal128Type>()
                .value(1),
            150
        );
        assert!(batches[0].column(7).is_null(0) && !batches[0].column(7).is_null(1));
        let list = batches[0].column(4).as_list::<i32>();
        assert_eq!(list.value(1).len(), 2);
        // an empty result is one empty batch
        let empty = con.query_arrow("SELECT 1 AS x WHERE false", 10).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].num_rows(), 0);
    }

    #[test]
    fn relations_run_their_queries() {
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        con.query("CREATE TABLE t AS SELECT i, i % 3 AS g FROM range(10) r(i)")
            .unwrap();
        let rel = Relation::table("t")
            .filter("i >= 2")
            .aggregate(&["g", "count(*) AS n", "sum(i) AS total"], &["g"])
            .order(&["g"]);
        let result = rel.execute(&mut con).unwrap();
        assert_eq!(result.row_count(), 3);
        assert_eq!(result.names, vec!["g", "n", "total"]);
        // g = 0 holds 3, 6 and 9
        assert_eq!(result.value(1, 0), Value::bigint(3));
        let joined = Relation::table("t")
            .join(
                &Relation::values(&[&["0", "'zero'"], &["1", "'one'"]], &["k", "name"]),
                "a",
                "b",
                "a.g = b.k",
                JoinKind::Inner,
            )
            .project(&["name", "i"])
            .order(&["i"])
            .limit(2, 1);
        let result = joined.execute(&mut con).unwrap();
        // the rows of g 0 and 1 by i, past the first: 1 ('one'), then 3 ('zero')
        assert_eq!(result.value(0, 0), Value::varchar("one"));
        assert_eq!(result.value(1, 0), Value::bigint(1));
        assert_eq!(result.value(0, 1), Value::varchar("zero"));
        assert_eq!(result.value(1, 1), Value::bigint(3));
        let distinct = Relation::table("t")
            .project(&["g"])
            .distinct()
            .union(&Relation::from_sql("SELECT 7"));
        assert_eq!(distinct.execute(&mut con).unwrap().row_count(), 4);
        Relation::table("t")
            .filter("i < 3")
            .create_table(&mut con, "small")
            .unwrap();
        assert_eq!(
            con.query("SELECT count(*) FROM small").unwrap().value(0, 0),
            Value::bigint(3)
        );
        assert!(Relation::table("missing").execute(&mut con).is_err());
    }

    #[test]
    fn results_come_in_chunks() {
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        let mut result = con.stream("SELECT i FROM range(5000) t(i)").unwrap();
        assert_eq!(result.names(), ["i"]);
        let sizes: Vec<usize> = std::iter::from_fn(|| result.fetch().unwrap())
            .map(|chunk| chunk.len())
            .collect();
        assert_eq!(sizes.iter().sum::<usize>(), 5000);
        assert!(sizes.iter().all(|size| *size <= pintaildb_common::STANDARD_VECTOR_SIZE));
        assert!(result.fetch().unwrap().is_none());
        assert_eq!(con.stream("SELECT 1 WHERE false").unwrap().count(), 0);
    }

    #[test]
    fn appenders_add_rows() {
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        con.query("CREATE TABLE t (i INTEGER, s VARCHAR, d DOUBLE)").unwrap();
        let mut appender = con.appender("t").unwrap();
        for i in 0..5000 {
            appender.append(Value::bigint(i)).unwrap();
            appender.append(Value::varchar(format!("row {i}"))).unwrap();
            appender.append(Value::null(LogicalType::DOUBLE)).unwrap();
            appender.end_row().unwrap();
        }
        appender
            .append_row([Value::integer(-1), Value::varchar("last"), Value::double(1.5)])
            .unwrap();
        // a row of too few or too many values is an error
        appender.append(Value::integer(1)).unwrap();
        assert_eq!(
            appender.end_row().unwrap_err().message,
            "Call to EndRow before all columns have been appended to!"
        );
        appender.append(Value::varchar("x")).unwrap();
        appender.append(Value::double(0.0)).unwrap();
        assert_eq!(
            appender.append(Value::integer(1)).unwrap_err().message,
            "Too many appends for chunk!"
        );
        appender.end_row().unwrap();
        appender.close().unwrap();
        let result = con.query("SELECT count(*), sum(i), count(d), max(s) FROM t").unwrap();
        assert_eq!(result.value(0, 0), Value::bigint(5002));
        assert_eq!(result.value(1, 0), Value::hugeint(12_497_500));
        assert_eq!(result.value(2, 0), Value::bigint(2));
        assert_eq!(result.value(3, 0), Value::varchar("x"));
        // a value that doesn't cast, and a table that isn't there
        let mut appender = con.appender("t").unwrap();
        assert_eq!(
            appender.append(Value::varchar("abc")).unwrap_err().kind,
            ErrorKind::Conversion
        );
        drop(appender);
        assert!(con.appender("nope").is_err());
        // a constraint fails the flush, and nothing of it stays
        con.query("CREATE TABLE k (i INTEGER PRIMARY KEY)").unwrap();
        let mut appender = con.appender("k").unwrap();
        appender.append_row([Value::integer(1)]).unwrap();
        appender.append_row([Value::integer(1)]).unwrap();
        assert!(appender.flush().is_err());
        drop(appender);
        assert_eq!(
            con.query("SELECT count(*) FROM k").unwrap().value(0, 0),
            Value::bigint(0)
        );
    }
}
