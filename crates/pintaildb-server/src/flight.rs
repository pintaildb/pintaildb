//! Arrow Flight SQL (`[flight]`): data tools (ADBC, Polars, pyarrow, Spark) get results as Arrow record batches over
//! gRPC, converted from the engine's typed vectors ([`pintaildb::chunk_batch`]) with no row format in between.
//!
//! A client logs in with the handshake: HTTP Basic credentials of a `[[users]]` entry, checked against its SCRAM
//! salted password, and the database in a `database` header (or the user's only one). The handshake opens a session
//! (one connection, one of `limits.max_connections`) and answers with a bearer token, which every later call sends.
//! A session unused for `flight.session_idle_secs` is closed.
//!
//! It serves queries (`CommandStatementQuery`, its rows streamed by `DoGet` while the query runs), updates
//! (`CommandStatementUpdate`), prepared statements with parameters (a row of values for a query, a row per run for an
//! update; read as ingest reads Arrow, nested types too), and the metadata ADBC and BI clients ask for: `GetSqlInfo`,
//! `GetCatalogs` (the databases), `GetDbSchemas`, `GetTables` (with each table's schema when asked), `GetTableTypes`,
//! the keys (`GetPrimaryKeys`, `GetImportedKeys`, `GetExportedKeys`, `GetCrossReference`) and `GetXdbcTypeInfo`.
//! Queries take their turn under `limits.max_running_queries` as the Postgres ones do, and are counted and logged the
//! same way.
//!
//! A session has at most one transaction (`BeginTransaction`, `EndTransaction`), as its one connection does. While
//! it is open, a statement must name it: one that names none, or another, is refused rather than run inside it.
//! `CancelFlightInfo` (and the older `CancelQuery`) interrupts the session's query if it is the one the ticket of
//! the `FlightInfo` runs.
//!
//! Bulk ingest (`CommandStatementIngest`, ADBC's `adbc_ingest`) creates, appends to or replaces a table from the
//! Arrow stream of a `DoPut`, its batches, nested types too, read into typed vectors ([`pintaildb::arrow_chunks`]) and inserted while
//! more arrive. It is all or nothing: in the session's transaction if it names one, else in one of its own.

use crate::Server;
use crate::audit::{Ended, Login};
use crate::flight_catalog::{self, KeySide};
use crate::flight_session_options as options;
use crate::flight_sql_info;
use crate::metrics::{QueryOutcome, Refusal};
use crate::session::{Who, log_statement};
use arrow_flight::decode::FlightRecordBatchStream;
use arrow_flight::encode::FlightDataEncoderBuilder;
use arrow_flight::error::FlightError;
use arrow_flight::flight_service_server::{FlightService, FlightServiceServer};
use arrow_flight::sql::metadata::{SqlInfoData, XdbcTypeInfoData};
use arrow_flight::sql::server::{FlightSqlService, PeekableFlightDataStream};
use arrow_flight::sql::{
    ActionBeginTransactionRequest, ActionBeginTransactionResult, ActionCancelQueryRequest, ActionCancelQueryResult,
    ActionClosePreparedStatementRequest, ActionCreatePreparedStatementRequest, ActionCreatePreparedStatementResult,
    ActionEndTransactionRequest, CommandGetCatalogs, CommandGetDbSchemas, CommandGetSqlInfo, CommandGetTableTypes,
    CommandGetTables, CommandPreparedStatementQuery, CommandPreparedStatementUpdate, DoPutPreparedStatementResult,
};
use arrow_flight::sql::{
    CommandGetCrossReference, CommandGetExportedKeys, CommandGetImportedKeys, CommandGetPrimaryKeys,
    CommandGetXdbcTypeInfo,
};
use arrow_flight::sql::{CommandStatementIngest, EndTransaction, TableExistsOption, TableNotExistOption};
use arrow_flight::sql::{
    CommandStatementQuery, CommandStatementUpdate, ProstMessageExt, SqlInfo, TicketStatementQuery,
};
use arrow_flight::{
    Action, ActionType, CancelFlightInfoRequest, CancelFlightInfoResult, CancelStatus, FlightDescriptor,
    FlightEndpoint, FlightInfo, HandshakeRequest, HandshakeResponse, Ticket,
};
use base64::Engine;
use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt};
use pintaildb::arrow::datatypes::{Field, Schema, SchemaRef};
use pintaildb::arrow::record_batch::RecordBatch;
use pintaildb::{ArrowStreamItem, Connection, ErrorKind, InterruptHandle, LogicalType, StatementReturnType, Value};
use prost::Message;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::OwnedSemaphorePermit;
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status, Streaming};

/// The Flight action that cancels the query of a `FlightInfo`.
const CANCEL_FLIGHT_INFO: &str = "CancelFlightInfo";

/// The session ids of Flight sessions, as their log lines give them: apart from the Postgres ones.
const FIRST_SESSION: i32 = 1 << 28;

/// One logged-in Flight client: its connection, and what its log lines and metrics need.
pub(crate) struct FlightSession {
    who: Who,
    connection: Mutex<Connection>,
    /// when a call last used the session, as milliseconds since `opened`
    last_used: AtomicU64,
    opened: Instant,
    statements: AtomicU64,
    /// the statements the client prepared, by their handle; handles are the session's own
    prepared: Mutex<HashMap<Vec<u8>, Arc<Prepared>>>,
    next_handle: AtomicU64,
    /// the id of the session's open transaction, if one; it changes only while the connection is held
    transaction: Mutex<Option<Bytes>>,
    /// the ticket of the query the session runs, while it runs, and what interrupts it: what `CancelFlightInfo` looks
    /// for
    running: Mutex<Option<(Bytes, InterruptHandle)>>,
    /// the results of statements run when their `FlightInfo` was asked for, by handle, until their ticket is read
    ran: Mutex<HashMap<u64, Vec<RecordBatch>>>,
    /// whether a token's `databases_claim` logged its user in, the user not in `[[users]]`
    by_claim: bool,
    /// why the session ended, once the server or the client ended it
    ended: std::sync::OnceLock<Ended>,
    /// one of `limits.max_connections`, held while the session is
    _slot: OwnedSemaphorePermit,
    /// one of its database's `[tenants]` `max_connections`, if it has a quota
    _tenant_slot: Option<OwnedSemaphorePermit>,
}

/// A statement a client prepared, and the rows of parameter values it bound last: one for a query, one per run for
/// an update.
struct Prepared {
    sql: String,
    /// the transaction it was prepared in: it runs only in that one
    transaction: Option<Bytes>,
    statement: pintaildb::PreparedStatement,
    parameters: Mutex<Vec<Vec<Value>>>,
}

impl FlightSession {
    fn touch(&self) {
        let now = self.opened.elapsed().as_millis();
        self.last_used
            .store(u64::try_from(now).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    fn idle(&self) -> Duration {
        self.opened
            .elapsed()
            .saturating_sub(Duration::from_millis(self.last_used.load(Ordering::Relaxed)))
    }

    fn prepared(&self, handle: &[u8]) -> Result<Arc<Prepared>, Status> {
        crate::lock(&self.prepared)
            .get(handle)
            .cloned()
            .ok_or_else(|| Status::not_found("no such prepared statement in this session"))
    }

    /// Whether a statement that names transaction `id` (or none) may run now: the one it names must be the session's
    /// open one, and one that names none may not run while a transaction is open.
    fn check_transaction(&self, id: &Option<Bytes>) -> Result<(), Status> {
        match (id, crate::lock(&self.transaction).as_ref()) {
            (Some(id), Some(open)) if id == open => Ok(()),
            (Some(_), _) => Err(Status::not_found(
                "no such transaction in this session: it ended, or is not its",
            )),
            (None, Some(_)) => Err(Status::failed_precondition(
                "the session has a transaction open: name it in the statement, or end it first",
            )),
            (None, None) => Ok(()),
        }
    }

    /// Interrupts the session's query if it runs a ticket of `info`.
    fn cancel(&self, info: &FlightInfo) -> CancelStatus {
        let running = crate::lock(&self.running);
        let named = running.as_ref().filter(|(ticket, _)| {
            info.endpoint
                .iter()
                .any(|endpoint| endpoint.ticket.as_ref().is_some_and(|t| t.ticket == *ticket))
        });
        match named {
            Some((_, interrupt)) => {
                interrupt.interrupt();
                CancelStatus::Cancelling
            }
            None => CancelStatus::NotCancellable,
        }
    }

    /// Records why the session ends; the first reason given is kept.
    pub(crate) fn end(&self, why: Ended) {
        let _ = self.ended.set(why);
    }
}

impl Drop for FlightSession {
    fn drop(&mut self) {
        let ended = self.ended.get().copied().unwrap_or(Ended::Client);
        tracing::info!(
            target: "pintaildb_server::session",
            session = self.who.session, user = %self.who.user, database = %self.who.database,
            statements = self.statements.load(Ordering::Relaxed), seconds = self.opened.elapsed().as_secs_f64(),
            ended = ended.label(), "session closed"
        );
        if let Some(audit) = &self.who.audit {
            let statements = self.statements.load(Ordering::Relaxed);
            audit.session_closed(&self.who, statements, self.opened.elapsed().as_secs_f64(), ended);
        }
    }
}

/// The Flight SQL service of a server.
#[derive(Clone)]
pub struct Flight {
    server: Arc<Server>,
    next_session: Arc<AtomicI32>,
    /// what `GetSqlInfo` answers
    sql_info: Arc<SqlInfoData>,
    /// how query results are written: their compression
    ipc_options: arrow_ipc::writer::IpcWriteOptions,
    /// what `GetXdbcTypeInfo` answers
    xdbc_types: Arc<XdbcTypeInfoData>,
}

/// Serves Flight SQL on `listener` until the task is dropped: with TLS when the server has `[tls]`.
pub async fn serve(server: Arc<Server>, listener: TcpListener) -> Result<(), String> {
    server.start_background();
    let mut builder = tonic::transport::Server::builder();
    if let Some(tls) = &server.config.tls {
        let cert = std::fs::read(&tls.cert).map_err(|error| format!("{}: {error}", tls.cert.display()))?;
        let key = std::fs::read(&tls.key).map_err(|error| format!("{}: {error}", tls.key.display()))?;
        let identity = tonic::transport::Identity::from_pem(cert, key);
        builder = builder
            .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
            .map_err(|error| format!("flight TLS: {error}"))?;
    }
    let sql_info = flight_sql_info::sql_info(server.config.limits.max_connections)?;
    let ipc_options = ipc_options(
        server
            .config
            .flight
            .as_ref()
            .map(|flight| flight.compression)
            .unwrap_or_default(),
    )?;
    // what a client sends: a batch ingested or bound can be one message (Arrow C++'s client does not split it)
    let max_message = server
        .config
        .flight
        .as_ref()
        .map_or(256, |flight| flight.max_message_mb)
        .saturating_mul(1 << 20);
    let flight = Flight {
        server,
        next_session: Arc::new(AtomicI32::new(FIRST_SESSION)),
        sql_info: Arc::new(sql_info),
        ipc_options,
        xdbc_types: Arc::new(flight_catalog::xdbc_type_info()?),
    };
    builder
        .add_service(
            FlightServiceServer::new(crate::flight_service::Service(flight)).max_decoding_message_size(max_message),
        )
        .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener))
        .await
        .map_err(|error| format!("flight: {error}"))
}

/// The status of an engine error: its message, and a code by its kind.
fn status(error: &pintaildb::Error) -> Status {
    let message = error.to_string();
    match error.kind {
        ErrorKind::Interrupt => Status::cancelled(message),
        ErrorKind::Permission => Status::permission_denied(message),
        ErrorKind::Internal | ErrorKind::Fatal => Status::internal(message),
        _ if crate::quota::is_quota_error(error) => Status::resource_exhausted(message),
        _ => Status::invalid_argument(message),
    }
}

/// A string of `metadata`, if it is there and is text.
fn header<'a>(metadata: &'a MetadataMap, name: &str) -> Option<&'a str> {
    metadata.get(name).and_then(|value| value.to_str().ok())
}

/// Whether `a` and `b` are equal, in time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Flight {
    /// The user of `Basic` credentials, if the password is theirs, or of a JWT.
    async fn check_login(&self, metadata: &MetadataMap) -> Result<crate::config::User, Status> {
        if let Some(token) = header(metadata, "authorization").and_then(|value| value.strip_prefix("Bearer "))
            && let Some(verifier) = &self.server.oidc
            && crate::oidc::looks_like_jwt(token)
        {
            let identity = verifier
                .identity_waiting(token)
                .await
                .map_err(|reason| Status::unauthenticated(format!("bearer token refused: {reason}")))?;
            return self.server.token_user(&identity).ok_or_else(|| {
                Status::unauthenticated(format!(
                    "bearer token refused: {:?} is not one of the server's users",
                    identity.name
                ))
            });
        }
        let refused = || Status::unauthenticated("wrong user name or password");
        let credentials = header(metadata, "authorization")
            .and_then(|value| value.strip_prefix("Basic "))
            .and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok())
            .and_then(|decoded| String::from_utf8(decoded).ok())
            .ok_or_else(|| Status::unauthenticated("log in with Basic credentials"))?;
        let (name, password) = credentials.split_once(':').ok_or_else(refused)?;
        let user = self.server.user(name).ok_or_else(refused)?;
        if !user.has_password() {
            return Err(refused());
        }
        let (Some(salt), Some(stored)) = (
            crate::config::from_hex(&user.salt),
            crate::config::from_hex(&user.salted_password),
        ) else {
            return Err(refused());
        };
        let salted =
            pgwire::api::auth::sasl::scram::gen_salted_password(password, &salt, crate::config::SCRAM_ITERATIONS);
        if !same(&salted, &stored) {
            return Err(refused());
        }
        Ok(user)
    }

    /// The session of the call's bearer token: a session token the handshake gave, or, with `[oidc]`, a JWT, whose
    /// first call opens a session for it as a handshake would. A JWT's session lasts while the token is valid.
    /// Closes the sessions idle too long first.
    async fn session<T>(&self, request: &Request<T>) -> Result<Arc<FlightSession>, Status> {
        self.close_idle();
        let metadata = request.metadata();
        let token = header(metadata, "authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or_else(|| Status::unauthenticated("no session: log in with the handshake first"))?;
        let jwt = self.server.oidc.is_some() && crate::oidc::looks_like_jwt(token);
        // a JWT's session is the token's and the database's: the same token sent with another `database` header
        // opens a session of that database (a JWT has no spaces)
        let key = if jwt {
            format!("{token} {}", header(metadata, "database").unwrap_or(""))
        } else {
            token.to_string()
        };
        let found = crate::lock(&self.server.flight_sessions).get(&key).cloned();
        let session = match found {
            Some(session) => {
                if jwt {
                    // a token that has expired since ends its session
                    let verifier = self.server.oidc.as_ref().expect("jwt");
                    if let Err(reason) = verifier.user(token) {
                        session.end(Ended::TokenExpired);
                        crate::lock(&self.server.flight_sessions).remove(&key);
                        return Err(Status::unauthenticated(format!(
                            "the bearer token is no longer valid: {reason}"
                        )));
                    }
                }
                if !self
                    .server
                    .may_go_on(&session.who.user, &session.who.database, session.by_claim)
                {
                    session.end(Ended::AccessRevoked);
                    crate::lock(&self.server.flight_sessions).remove(&key);
                    return Err(Status::unauthenticated(format!(
                        "user {:?} may no longer open database {:?}: the server's users changed",
                        session.who.user, session.who.database
                    )));
                }
                session
            }
            None if jwt => {
                let user = self.login(request).await?;
                self.open_session(user, request, key).await?
            }
            None => {
                return Err(Status::unauthenticated(
                    "no such session, or it was closed: log in again",
                ));
            }
        };
        session.touch();
        Ok(session)
    }

    /// The user a call logs in: its Basic credentials, or its JWT with `[oidc]`. A login refused is logged and
    /// audited.
    async fn login<T>(&self, request: &Request<T>) -> Result<crate::config::User, Status> {
        let metadata = request.metadata();
        let ip = request.remote_addr().map(|address| address.ip());
        if ip.is_some_and(|ip| self.server.locked_out(ip)) {
            let client = client_address(request);
            self.server.metrics.refused(Refusal::FailedLogins);
            tracing::warn!(target: "pintaildb_server::login", client = %client, "client refused: too many failed logins");
            let user = basic_user(metadata);
            let reason = Some("too many failed logins");
            self.server
                .audit_login("flight", &client, user.as_deref(), None, None, Login::Refused, reason);
            return Err(Status::resource_exhausted(
                "too many failed logins from this address: try again later",
            ));
        }
        self.check_login(metadata).await.inspect_err(|error| {
            if let Some(ip) = ip {
                self.server.login_failed(ip);
            }
            let client = client_address(request);
            tracing::warn!(target: "pintaildb_server::login", client = %client, reason = %error.message(), "login failed");
            let user = basic_user(metadata);
            self.server
                .audit_login("flight", &client, user.as_deref(), None, None, Login::Failed, Some(error.message()));
        })
    }

    /// Opens a session of user `name` (logged in already) on the database the call names, or the user's only one,
    /// under `token`, what its calls find it by: the session token the handshake gives, or a JWT and the `database`
    /// header it came with.
    async fn open_session<T>(
        &self,
        user: crate::config::User,
        request: &Request<T>,
        token: String,
    ) -> Result<Arc<FlightSession>, Status> {
        let name = user.name.clone();
        // a user not in `[[users]]` was logged in by its token's `databases_claim`
        let by_claim = self.server.user(&name).is_none();
        let metadata = request.metadata();
        let client = client_address(request);
        let database = match header(metadata, "database") {
            Some(database) => database.to_string(),
            None => match user.databases.as_slice() {
                [only] if only != "*" => only.clone(),
                _ => return Err(Status::invalid_argument("say which database in a `database` header")),
            },
        };
        if !crate::config::valid_database_name(&database) || !user.may_open(&database) {
            tracing::warn!(
                target: "pintaildb_server::login", client = %client, user = %name, database = %database, "login failed"
            );
            if let Some(address) = request.remote_addr() {
                self.server.login_failed(address.ip());
            }
            let reason = "the user may not open the database";
            self.server.audit_login(
                "flight",
                &client,
                Some(&name),
                Some(&database),
                None,
                Login::Failed,
                Some(reason),
            );
            return Err(Status::permission_denied(format!(
                "user {name:?} may not open database {database:?}"
            )));
        }
        if *self.server.stopping.borrow() {
            return Err(Status::unavailable("the server is stopping"));
        }
        let Ok(slot) = self.server.connections.clone().try_acquire_owned() else {
            self.server.metrics.refused(Refusal::TooMany);
            tracing::warn!(target: "pintaildb_server::session", client = %client, "client refused: max_connections reached");
            let reason = "max_connections reached";
            self.server.audit_login(
                "flight",
                &client,
                Some(&name),
                Some(&database),
                None,
                Login::Refused,
                Some(reason),
            );
            return Err(Status::resource_exhausted(
                "too many sessions: limits.max_connections reached",
            ));
        };
        let Ok(tenant_slot) = self.server.tenant_connection(&database) else {
            self.server.metrics.refused(Refusal::TooMany);
            tracing::warn!(
                target: "pintaildb_server::session", client = %client, database = %database,
                "client refused: the database's max_connections reached"
            );
            let reason = Some("the database's max_connections reached");
            self.server.audit_login(
                "flight",
                &client,
                Some(&name),
                Some(&database),
                None,
                Login::Refused,
                reason,
            );
            return Err(Status::resource_exhausted(format!(
                "too many sessions of database {database:?}: tenants.{database}.max_connections reached"
            )));
        };
        let permit = self
            .server
            .query_permit(&database)
            .await
            .map_err(|error| Status::resource_exhausted(error.to_string()))?;
        let server = self.server.clone();
        let opening = database.clone();
        let connection = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            server.database(&opening)?.connect()
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| status(&error))?;
        let session = Arc::new(FlightSession {
            who: Who {
                protocol: "flight",
                session: self.next_session.fetch_add(1, Ordering::Relaxed),
                user: name,
                quota: self.server.quota_of(&database),
                database,
                client,
                audit: self.server.audit.clone(),
            },
            connection: Mutex::new(connection),
            last_used: AtomicU64::new(0),
            opened: Instant::now(),
            statements: AtomicU64::new(0),
            prepared: Mutex::default(),
            next_handle: AtomicU64::new(1),
            transaction: Mutex::default(),
            running: Mutex::default(),
            ran: Mutex::default(),
            by_claim,
            ended: std::sync::OnceLock::new(),
            _slot: slot,
            _tenant_slot: tenant_slot,
        });
        tracing::info!(
            target: "pintaildb_server::session",
            session = session.who.session, user = %session.who.user, database = %session.who.database,
            client = %session.who.client, protocol = "flight", "session opened"
        );
        let who = &session.who;
        self.server.audit_login(
            "flight",
            &who.client,
            Some(&who.user),
            Some(&who.database),
            Some(who.session),
            Login::Ok,
            None,
        );
        crate::lock(&self.server.flight_sessions).insert(token, session.clone());
        Ok(session)
    }

    fn close_idle(&self) {
        let idle = Duration::from_secs(
            self.server
                .config
                .flight
                .as_ref()
                .map_or(u64::MAX, |flight| flight.session_idle_secs),
        );
        // a session that runs a query has another reference, which keeps it until the query ends
        crate::lock(&self.server.flight_sessions).retain(|_, session| {
            let keep = session.idle() < idle;
            if !keep {
                session.end(Ended::Idle);
            }
            keep
        });
    }
}

/// The actions of `DoAction` besides Flight SQL's own: each gives the body of its one result.
impl Flight {
    /// Runs a statement that returns no query rows (DDL, or rows changed) at once, when its `FlightInfo` is asked
    /// for, as clients that read a statement's result only later, or never (ADBC's `execute`), expect: its result is
    /// kept for its ticket's `DoGet`, which gives it once.
    async fn run_now(
        &self,
        session: Arc<FlightSession>,
        sql: String,
        transaction: Option<Bytes>,
        statement: RunNow,
    ) -> Result<(TicketStatementQuery, Schema), Status> {
        let server = self.server.clone();
        let running = session.clone();
        let batches = run(self.server.clone(), session.clone(), move |connection| {
            running.check_transaction(&transaction)?;
            let started = Instant::now();
            running.statements.fetch_add(1, Ordering::Relaxed);
            let result = running
                .who
                .check_growth_of(connection, &sql, false)
                .and_then(|()| statement(connection));
            let kind = result.as_ref().err().map(|error| error.kind);
            server.metrics.query(QueryOutcome::of(kind), Some(started.elapsed()));
            let rows = result.as_ref().map_or(0, |result| result.row_count() as u64);
            log_statement(&running.who, &sql, started, rows, kind);
            let result = result.map_err(|error| status(&error))?;
            pintaildb::record_batches(&result, usize::MAX).map_err(|error| status(&error))
        })
        .await??;
        let schema = batches
            .first()
            .map_or_else(Schema::empty, |batch| batch.schema().as_ref().clone());
        let batches = if batches.is_empty() {
            vec![RecordBatch::new_empty(Arc::new(schema.clone()))]
        } else {
            batches
        };
        let handle = session.next_handle.fetch_add(1, Ordering::Relaxed);
        crate::lock(&session.ran).insert(handle, batches);
        let mut statement_handle = vec![RAN];
        statement_handle.extend_from_slice(&handle.to_le_bytes());
        Ok((
            TicketStatementQuery {
                statement_handle: statement_handle.into(),
            },
            schema,
        ))
    }

    async fn cancel_flight_info(&self, request: Request<Action>) -> Result<Vec<u8>, Status> {
        let session = self.session(&request).await?;
        let cancel = CancelFlightInfoRequest::decode(request.into_inner().body)
            .map_err(|_| Status::invalid_argument("a CancelFlightInfo that is no CancelFlightInfoRequest"))?;
        let info = cancel
            .info
            .ok_or_else(|| Status::invalid_argument("a CancelFlightInfo without its FlightInfo"))?;
        Ok(CancelFlightInfoResult {
            status: session.cancel(&info) as i32,
        }
        .encode_to_vec())
    }

    /// Runs `USE` for the `catalog` and `schema` asked for; an option it can't set is named in the result.
    async fn set_session_options(&self, request: Request<Action>) -> Result<Vec<u8>, Status> {
        let session = self.session(&request).await?;
        let asked = options::SetSessionOptionsRequest::decode(request.into_inner().body)
            .map_err(|_| Status::invalid_argument("a SetSessionOptions that is no SetSessionOptionsRequest"))?;
        let refused = run(self.server.clone(), session, move |connection| {
            let current = connection
                .query("SELECT current_database()")
                .map(|result| result.value(0, 0).try_to_string().unwrap_or_default())
                .unwrap_or_default();
            let (statements, mut refused) = options::use_statements(&asked.session_options, &current, quoted);
            for (name, sql) in statements {
                // a database or schema the session hasn't got
                if connection.query(&sql).is_err() {
                    refused.insert(name, options::SetError::InvalidValue);
                }
            }
            refused
        })
        .await?;
        let errors = refused
            .into_iter()
            .map(|(name, error)| (name, options::SetSessionOptionsError { value: error as i32 }))
            .collect();
        Ok(options::SetSessionOptionsResult { errors }.encode_to_vec())
    }

    async fn get_session_options(&self, request: Request<Action>) -> Result<Vec<u8>, Status> {
        let session = self.session(&request).await?;
        options::GetSessionOptionsRequest::decode(request.into_inner().body)
            .map_err(|_| Status::invalid_argument("a GetSessionOptions that is no GetSessionOptionsRequest"))?;
        let current = run(self.server.clone(), session, |connection| {
            let result = connection.query("SELECT current_database(), current_schema()")?;
            Ok::<_, pintaildb::Error>([0, 1].map(|column| result.value(column, 0).try_to_string().unwrap_or_default()))
        })
        .await?
        .map_err(|error| status(&error))?;
        let [catalog, schema] = current;
        let session_options = HashMap::from([
            (options::CATALOG.to_string(), options::SessionOptionValue::text(catalog)),
            (options::SCHEMA.to_string(), options::SessionOptionValue::text(schema)),
        ]);
        Ok(options::GetSessionOptionsResult { session_options }.encode_to_vec())
    }

    /// Ends the session: its token stops working at once, and its connection (and any transaction it has open,
    /// rolled back) closes when the query it runs, if one, ends.
    async fn close_session(&self, request: Request<Action>) -> Result<Vec<u8>, Status> {
        let session = self.session(&request).await?;
        options::CloseSessionRequest::decode(request.into_inner().body)
            .map_err(|_| Status::invalid_argument("a CloseSession that is no CloseSessionRequest"))?;
        session.end(Ended::Client);
        crate::lock(&self.server.flight_sessions).retain(|_, other| !Arc::ptr_eq(other, &session));
        let status = if crate::lock(&session.running).is_some() {
            options::CloseStatus::Closing
        } else {
            options::CloseStatus::Closed
        };
        Ok(options::CloseSessionResult { status: status as i32 }.encode_to_vec())
    }
}

/// Runs a query on a connection, handing its schema and batches to the reader it is given.
type Execute = Box<
    dyn FnOnce(&mut Connection, &mut dyn FnMut(ArrowStreamItem) -> pintaildb::Result<()>) -> pintaildb::Result<()>
        + Send,
>;

/// Runs a statement that changes rows on a connection: how many it changed.
type Change = Box<dyn FnOnce(&mut Connection) -> pintaildb::Result<i64> + Send>;

impl Flight {
    /// `DoGet` of a query: `execute` runs it on a blocking thread and its batches stream to the client while it runs.
    /// A client that stops reading interrupts the query. `sql` is for the log line, `ticket` what a cancel names it
    /// by, and `transaction` the one the statement names.
    async fn stream_rows(
        &self,
        session: Arc<FlightSession>,
        sql: String,
        ticket: Bytes,
        transaction: Option<Bytes>,
        execute: Execute,
    ) -> Result<Response<DoGetStream>, Status> {
        let (sender, receiver) = tokio::sync::mpsc::channel::<Item>(2);
        let server = self.server.clone();
        let running = session.clone();
        // the blocking side runs until the query ends; the stream below reads what it sends
        let run = run(self.server.clone(), session, move |connection| {
            if let Err(refused) = running.check_transaction(&transaction) {
                let _ = sender.blocking_send(Item::End(Err(refused)));
                return;
            }
            // the handle of this run
            *crate::lock(&running.running) = Some((ticket, connection.interrupt_handle()));
            let started = Instant::now();
            running.statements.fetch_add(1, Ordering::Relaxed);
            let (mut rows, mut bytes) = (0usize, 0usize);
            let checked = running.who.check_growth_of(connection, &sql, false);
            let result = checked.and_then(|()| {
                execute(connection, &mut |item| {
                    let item = match item {
                        ArrowStreamItem::Schema(schema) => Item::Schema(schema),
                        ArrowStreamItem::Batch(batch) => {
                            rows += batch.num_rows();
                            bytes += batch.get_array_memory_size();
                            Item::Batch(batch)
                        }
                    };
                    sender.blocking_send(item).map_err(|_| {
                        pintaildb::Error::new(ErrorKind::Interrupt, "the client stopped reading the result")
                    })
                })
            });
            let kind = result.as_ref().err().map(|error| error.kind);
            server.metrics.query(QueryOutcome::of(kind), Some(started.elapsed()));
            server.metrics.sent(rows, bytes);
            log_statement(&running.who, &sql, started, rows as u64, kind);
            *crate::lock(&running.running) = None;
            let _ = sender.blocking_send(Item::End(result.map_err(|error| status(&error))));
        });
        let run = tokio::spawn(async move {
            if let Err(error) = run.await {
                tracing::warn!(target: "pintaildb_server::statement", %error, "flight query not run");
            }
        });
        let mut results = Results {
            receiver,
            run: Some(run),
        };
        let schema = match results.next().await {
            Some(Item::Schema(schema)) => schema,
            Some(Item::End(Err(error))) => return Err(error),
            Some(Item::End(Ok(()))) => Arc::new(Schema::empty()),
            Some(Item::Batch(_)) => return Err(Status::internal("rows came before their schema")),
            None => return Err(Status::resource_exhausted("the query did not get its turn")),
        };
        let batches = futures::stream::unfold(results, |mut results| async move {
            match results.next().await? {
                Item::Batch(batch) => Some((Ok(batch), results)),
                Item::End(Err(error)) => Some((Err(FlightError::Tonic(Box::new(error))), results)),
                Item::End(Ok(())) | Item::Schema(_) => None,
            }
        });
        let stream = FlightDataEncoderBuilder::new()
            .with_options(self.ipc_options.clone())
            .with_schema(schema)
            .build(batches)
            .map(|item| item.map_err(Status::from));
        Ok(Response::new(Box::pin(stream)))
    }

    /// `DoPut` of a statement that changes rows: `change` runs it on a blocking thread. `sql` is for the log line, and
    /// `transaction` the one the statement names.
    async fn update(
        &self,
        session: Arc<FlightSession>,
        sql: String,
        transaction: Option<Bytes>,
        change: Change,
    ) -> Result<i64, Status> {
        let server = self.server.clone();
        let running = session.clone();
        run(self.server.clone(), session, move |connection| {
            running.check_transaction(&transaction)?;
            let started = Instant::now();
            running.statements.fetch_add(1, Ordering::Relaxed);
            let result = running
                .who
                .check_growth_of(connection, &sql, true)
                .and_then(|()| change(connection));
            let kind = result.as_ref().err().map(|error| error.kind);
            server.metrics.query(QueryOutcome::of(kind), Some(started.elapsed()));
            let rows = result.as_ref().map_or(0, |n| u64::try_from(*n).unwrap_or(0));
            log_statement(&running.who, &sql, started, rows, kind);
            result.map_err(|error| status(&error))
        })
        .await?
    }

    /// Runs `sql` (`BEGIN TRANSACTION`, `COMMIT`, `ROLLBACK`) for a transaction action, counted and logged as a
    /// statement.
    fn transaction_statement(
        &self,
        session: &FlightSession,
        connection: &mut Connection,
        sql: &str,
    ) -> Result<(), Status> {
        let started = Instant::now();
        session.statements.fetch_add(1, Ordering::Relaxed);
        let result = connection.query(sql).map(drop);
        let kind = result.as_ref().err().map(|error| error.kind);
        self.server
            .metrics
            .query(QueryOutcome::of(kind), Some(started.elapsed()));
        log_statement(&session.who, sql, started, 0, kind);
        result.map_err(|error| status(&error))
    }

    /// A key metadata query of the session's connection, as one batch of the command's `schema`.
    async fn key_batch(
        &self,
        session: Arc<FlightSession>,
        sql: String,
        schema: SchemaRef,
    ) -> Result<Response<DoGetStream>, Status> {
        let batches = run(self.server.clone(), session, move |connection| {
            connection
                .query(&sql)
                .and_then(|result| pintaildb::record_batches(&result, usize::MAX))
        })
        .await?
        .map_err(|error| status(&error))?;
        let batch = pintaildb::arrow::compute::concat_batches(&batches[0].schema(), &batches).map_err(arrow_status)?;
        let batch = RecordBatch::try_new(schema, batch.columns().to_vec()).map_err(arrow_status)?;
        Ok(one_batch(batch))
    }

    /// The rows of a catalog query, as text, run on the session's connection.
    async fn rows(&self, session: Arc<FlightSession>, sql: &'static str) -> Result<Vec<Vec<String>>, Status> {
        run(self.server.clone(), session, move |connection| {
            connection.query(sql).map(|result| text_rows(&result))
        })
        .await?
        .map_err(|error| status(&error))
    }
}

/// The databases the session sees, as Flight SQL catalogs.
const CATALOGS: &str = "SELECT database_name FROM pintaildb_databases() WHERE NOT internal ORDER BY 1";
/// Their schemas, but the system ones.
const SCHEMAS: &str = "SELECT database_name, schema_name FROM pintaildb_schemas() \
    WHERE database_name IN (SELECT database_name FROM pintaildb_databases() WHERE NOT internal) \
    AND schema_name NOT IN ('information_schema', 'pg_catalog') ORDER BY 1, 2";
/// Their tables and views, with the table type Flight SQL clients know them by.
const TABLES: &str = "SELECT * FROM (\
    SELECT database_name, schema_name, table_name, 'TABLE' FROM pintaildb_tables() WHERE NOT internal \
    UNION ALL SELECT database_name, schema_name, view_name, 'VIEW' FROM pintaildb_views() WHERE NOT internal) \
    WHERE database_name IN (SELECT database_name FROM pintaildb_databases() WHERE NOT internal) ORDER BY 1, 2, 3";
const TABLE_TYPES: [&str; 2] = ["TABLE", "VIEW"];

/// The values of a result as text, a row at a time: for the catalog's small results.
fn text_rows(result: &pintaildb::QueryResult) -> Vec<Vec<String>> {
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or_default())
                .collect()
        })
        .collect()
}

/// `name` as a quoted SQL identifier.
/// Where a bulk ingest goes, and what it does when the table is there or is not.
struct Ingest {
    /// the table, quoted and qualified as given
    name: String,
    /// whether it exists: a lookup in `pintaildb_tables()`, which can't fail and abort the transaction it runs in
    exists: String,
    temporary: bool,
    if_missing: TableNotExistOption,
    if_exists: TableExistsOption,
}

impl Ingest {
    fn of(ingest: &CommandStatementIngest) -> Result<Self, Status> {
        if ingest.table.is_empty() {
            return Err(Status::invalid_argument("ingest names no table"));
        }
        if ingest.temporary && (ingest.catalog.is_some() || ingest.schema.is_some()) {
            return Err(Status::invalid_argument(
                "a temporary table of an ingest is the session's: name no catalog or schema",
            ));
        }
        let name = match (ingest.temporary, &ingest.catalog, &ingest.schema) {
            (true, _, _) => format!("temp.main.{}", quoted(&ingest.table)),
            (false, Some(catalog), Some(schema)) => {
                format!("{}.{}.{}", quoted(catalog), quoted(schema), quoted(&ingest.table))
            }
            (false, Some(catalog), None) => format!("{}.main.{}", quoted(catalog), quoted(&ingest.table)),
            (false, None, Some(schema)) => format!("{}.{}", quoted(schema), quoted(&ingest.table)),
            (false, None, None) => quoted(&ingest.table),
        };
        let literal = |text: &str| format!("'{}'", text.replace('\'', "''"));
        let (catalog, schema) = match (ingest.temporary, &ingest.catalog, &ingest.schema) {
            (true, _, _) => (literal("temp"), literal("main")),
            (false, catalog, schema) => (
                catalog
                    .as_deref()
                    .map_or_else(|| "current_database()".to_string(), literal),
                schema.as_deref().map_or_else(
                    || {
                        if catalog.is_some() {
                            literal("main")
                        } else {
                            "current_schema()".to_string()
                        }
                    },
                    literal,
                ),
            ),
        };
        let exists = format!(
            "SELECT count(*) FROM pintaildb_tables() WHERE database_name = {catalog} AND schema_name = {schema} \
             AND lower(table_name) = lower({})",
            literal(&ingest.table)
        );
        let options = ingest.table_definition_options.unwrap_or_default();
        Ok(Self {
            name,
            exists,
            temporary: ingest.temporary,
            if_missing: TableNotExistOption::try_from(options.if_not_exist).unwrap_or(TableNotExistOption::Unspecified),
            if_exists: TableExistsOption::try_from(options.if_exists).unwrap_or(TableExistsOption::Unspecified),
        })
    }

    /// Makes the table ready for the first batch's columns, then inserts every batch: how many rows it inserted.
    fn run(
        &self,
        connection: &mut Connection,
        batches: &mut tokio::sync::mpsc::Receiver<Result<RecordBatch, Status>>,
    ) -> pintaildb::Result<i64> {
        let failed = |status: Status| pintaildb::Error::new(ErrorKind::InvalidInput, status.message().to_string());
        let Some(first) = batches.blocking_recv() else {
            return Err(pintaildb::Error::new(
                ErrorKind::InvalidInput,
                "the ingest sent no Arrow stream",
            ));
        };
        let first = first.map_err(failed)?;
        let exists = text_rows(&connection.query(&self.exists)?)
            .first()
            .is_some_and(|row| row.first().is_some_and(|count| count != "0"));
        let refuse = |message: String| Err(pintaildb::Error::new(ErrorKind::Catalog, message));
        match (exists, self.if_exists, self.if_missing) {
            (true, TableExistsOption::Append, _) => {}
            (true, TableExistsOption::Replace, _) => self.create(connection, &first, true)?,
            (true, _, _) => return refuse(format!("Table {} already exists", self.name)),
            (false, _, TableNotExistOption::Create) => self.create(connection, &first, false)?,
            (false, _, _) => return refuse(format!("Table {} does not exist", self.name)),
        }
        let insert = format!("INSERT INTO {} SELECT * FROM appended_data", self.name);
        let mut inserted = 0;
        let mut next = Some(first);
        while let Some(batch) = next {
            if batch.num_rows() > 0 {
                let chunks = pintaildb::arrow_chunks(&batch)?;
                let (names, types) = columns(&batch)?;
                connection.append_query(&insert, "appended_data", names, types, chunks)?;
                inserted += i64::try_from(batch.num_rows()).unwrap_or(i64::MAX);
            }
            next = batches.blocking_recv().transpose().map_err(failed)?;
        }
        Ok(inserted)
    }

    /// `CREATE TABLE` (or `CREATE OR REPLACE`) with the columns of `batch`.
    fn create(&self, connection: &mut Connection, batch: &RecordBatch, replace: bool) -> pintaildb::Result<()> {
        let (names, types) = columns(batch)?;
        let columns = names
            .iter()
            .zip(&types)
            .map(|(name, ty)| format!("{} {ty}", quoted(name)))
            .collect::<Vec<_>>()
            .join(", ");
        let or_replace = if replace { "OR REPLACE " } else { "" };
        let temporary = if self.temporary { "TEMP " } else { "" };
        connection
            .query(&format!(
                "CREATE {or_replace}{temporary}TABLE {} ({columns})",
                self.name
            ))
            .map(drop)
    }
}

/// The names of the columns of `batch`, and the types they are read as.
fn columns(batch: &RecordBatch) -> pintaildb::Result<(Vec<String>, Vec<LogicalType>)> {
    let schema = batch.schema();
    let names = schema.fields().iter().map(|field| field.name().clone()).collect();
    let types = schema
        .fields()
        .iter()
        .map(|field| pintaildb::arrow_logical_type(field.data_type()))
        .collect::<pintaildb::Result<_>>()?;
    Ok((names, types))
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The rows a statement that changes rows says it changed.
fn changed_rows(properties: Option<pintaildb::StatementProperties>, result: &pintaildb::QueryResult) -> i64 {
    let changes = properties.is_some_and(|p| p.return_type == StatementReturnType::ChangedRows);
    if changes && result.row_count() > 0 {
        result.value(0, 0).as_i128().map_or(0, |n| n as i64)
    } else {
        0
    }
}

/// The address of the client of a call.
fn client_address<T>(request: &Request<T>) -> String {
    request
        .remote_addr()
        .map_or_else(|| "unknown".to_string(), |address| address.to_string())
}

/// The user name of a call's Basic credentials, without its password: for the audit line of a failed login.
fn basic_user(metadata: &MetadataMap) -> Option<String> {
    let encoded = header(metadata, "authorization")?.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    text.split_once(':').map(|(name, _)| name.to_string())
}

/// What a statement's `FlightInfo` does: a query runs when its ticket is read; anything else runs at once.
enum Plan {
    Query(Schema),
    RunNow,
}

fn plan(statement: &pintaildb::PreparedStatement) -> Plan {
    if statement.properties().return_type != StatementReturnType::QueryResult {
        return Plan::RunNow;
    }
    Plan::Query(match statement.result_columns() {
        Some((names, types)) => pintaildb::arrow_schema_of(names, types),
        None => Schema::empty(),
    })
}

/// A statement `run_now` runs on the session's connection.
type RunNow = Box<dyn FnOnce(&mut Connection) -> pintaildb::Result<pintaildb::QueryResult> + Send>;

/// The first byte of the handle of a statement run already: no protobuf message (a query's handle) starts with it.
const RAN: u8 = 0xFF;

/// The handle in the session of a result run already, if the ticket's handle is one.
fn ran_handle(statement_handle: &[u8]) -> Option<u64> {
    match statement_handle {
        [RAN, rest @ ..] => Some(u64::from_le_bytes(rest.try_into().ok()?)),
        _ => None,
    }
}

/// The `FlightInfo` of a statement's ticket.
fn ticket_info(
    ticket: TicketStatementQuery,
    schema: &Schema,
    descriptor: FlightDescriptor,
) -> Result<Response<FlightInfo>, Status> {
    let ticket = Ticket {
        ticket: ticket.as_any().encode_to_vec().into(),
    };
    let info = FlightInfo::new()
        .try_with_schema(schema)
        .map_err(arrow_status)?
        .with_endpoint(FlightEndpoint::new().with_ticket(ticket))
        .with_descriptor(descriptor)
        .with_total_records(-1)
        .with_total_bytes(-1);
    Ok(Response::new(info))
}

/// A FlightInfo whose one endpoint's ticket is `command`, of results with `schema`.
fn info(
    command: &arrow_flight::sql::Any,
    schema: &Schema,
    descriptor: FlightDescriptor,
) -> Result<Response<FlightInfo>, Status> {
    let ticket = Ticket {
        ticket: command.encode_to_vec().into(),
    };
    let info = FlightInfo::new()
        .try_with_schema(schema)
        .map_err(arrow_status)?
        .with_endpoint(FlightEndpoint::new().with_ticket(ticket))
        .with_descriptor(descriptor)
        .with_total_records(-1)
        .with_total_bytes(-1);
    Ok(Response::new(info))
}

/// How query results are written, with `[flight] compression`.
fn ipc_options(compression: crate::config::Compression) -> Result<arrow_ipc::writer::IpcWriteOptions, String> {
    use crate::config::Compression;
    use arrow_ipc::CompressionType;
    let codec = match compression {
        Compression::None => None,
        Compression::Lz4 => Some(CompressionType::LZ4_FRAME),
        Compression::Zstd => Some(CompressionType::ZSTD),
    };
    arrow_ipc::writer::IpcWriteOptions::default()
        .try_with_compression(codec)
        .map_err(|error| format!("flight compression: {error}"))
}

/// A `DoGet` answer of one batch.
fn one_batch(batch: RecordBatch) -> Response<DoGetStream> {
    let stream = FlightDataEncoderBuilder::new()
        .with_schema(batch.schema())
        .build(futures::stream::iter([Ok(batch)]))
        .map(|item| item.map_err(Status::from));
    Response::new(Box::pin(stream))
}

/// The status of an Arrow or Flight error the server ran into building an answer.
fn arrow_status(error: impl std::fmt::Display) -> Status {
    Status::internal(error.to_string())
}

/// `schema` as the IPC message Flight SQL sends schemas in.
fn ipc_schema(schema: &Schema) -> Result<bytes::Bytes, Status> {
    let options = arrow_ipc::writer::IpcWriteOptions::default();
    let message: arrow_flight::IpcMessage = arrow_flight::SchemaAsIpc::new(schema, &options)
        .try_into()
        .map_err(arrow_status)?;
    Ok(message.0)
}

/// The rows of parameter values a client sends with `DoPut`, each of `count` values.
async fn parameter_rows(stream: PeekableFlightDataStream, count: usize) -> Result<Vec<Vec<Value>>, Status> {
    // the first message names the command, and a client with no values sends nothing else: no IPC in it to decode
    let data = stream
        .try_filter(|data| std::future::ready(!data.data_header.is_empty()))
        .map(|data| data.map_err(|e| FlightError::Tonic(Box::new(e))));
    let batches: Vec<RecordBatch> = FlightRecordBatchStream::new_from_flight_data(data)
        .try_collect()
        .await
        .map_err(Status::from)?;
    let mut rows = Vec::new();
    for batch in batches {
        if batch.num_columns() != count {
            return Err(Status::invalid_argument(format!(
                "the statement has {count} parameters, and {} values came",
                batch.num_columns()
            )));
        }
        // read as ingest reads Arrow, every type it reads; a row's values are constants the binder takes
        let chunks = pintaildb::arrow_chunks(&batch).map_err(|error| status(&error))?;
        for chunk in &chunks {
            for row in 0..chunk.len() {
                rows.push((0..count).map(|column| chunk.column(column).get_value(row)).collect());
            }
        }
    }
    Ok(rows)
}

/// What a streaming query sends, and the task it runs in.
struct Results {
    receiver: tokio::sync::mpsc::Receiver<Item>,
    run: Option<tokio::task::JoinHandle<()>>,
}

impl Results {
    /// The next item. The end comes once the query has given its turn back, so the client's next query finds it free.
    async fn next(&mut self) -> Option<Item> {
        let item = self.receiver.recv().await;
        if matches!(item, Some(Item::End(_)))
            && let Some(run) = self.run.take()
        {
            let _ = run.await;
        }
        item
    }
}

/// Runs `work` on the session's connection on a blocking thread, once its turn under `max_running_queries` came.
async fn run<T: Send + 'static>(
    server: Arc<Server>,
    session: Arc<FlightSession>,
    work: impl FnOnce(&mut Connection) -> T + Send + 'static,
) -> Result<T, Status> {
    // a client that gives up on the call (its deadline passed, it went away) drops this future: the guard then
    // interrupts the work if it runs, or the work is skipped if it has not started
    let abandoned = Arc::new(AtomicBool::new(false));
    let run = server.runs.begin(None);
    let _abandon = Abandon {
        abandoned: abandoned.clone(),
        interrupt: run.interrupt.clone(),
    };
    let permit = server
        .query_permit(&session.who.database)
        .await
        .map_err(|error| Status::resource_exhausted(error.to_string()))?;
    let done = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut connection = crate::lock(&session.connection);
        if abandoned.load(Ordering::Relaxed) {
            return None;
        }
        Some(connection.with_interrupt(&run.interrupt, work))
    })
    .await
    .map_err(|error| Status::internal(error.to_string()))?;
    done.ok_or_else(|| Status::cancelled("the client gave up on the call"))
}

/// Dropped with the future of a call: interrupts its work, or keeps it from starting. The handle is the call's own, so
/// once the work has ended this stops nothing.
struct Abandon {
    abandoned: Arc<AtomicBool>,
    interrupt: InterruptHandle,
}

impl Drop for Abandon {
    fn drop(&mut self) {
        self.abandoned.store(true, Ordering::Relaxed);
        self.interrupt.interrupt();
    }
}

/// What the blocking side of a query sends the stream of its `DoGet`.
enum Item {
    Schema(SchemaRef),
    Batch(RecordBatch),
    End(Result<(), Status>),
}

type Stream_<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send + 'static>>;
type DoGetStream = <Flight as FlightService>::DoGetStream;

#[tonic::async_trait]
impl FlightSqlService for Flight {
    type FlightService = Flight;

    async fn do_handshake(
        &self,
        request: Request<Streaming<HandshakeRequest>>,
    ) -> Result<Response<Stream_<HandshakeResponse>>, Status> {
        let user = self.login(&request).await?;
        let mut token = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut token)
            .map_err(|_| Status::internal("no randomness for a session token"))?;
        let token = crate::config::to_hex(&token);
        self.open_session(user, &request, token.clone()).await?;
        let answer = HandshakeResponse {
            protocol_version: 0,
            payload: token.clone().into(),
        };
        let mut response: Response<Stream_<HandshakeResponse>> =
            Response::new(Box::pin(futures::stream::iter([Ok(answer)])));
        let bearer = format!("Bearer {token}")
            .parse()
            .map_err(|_| Status::internal("a token that is no header"))?;
        response.metadata_mut().insert("authorization", bearer);
        Ok(response)
    }

    async fn get_flight_info_statement(
        &self,
        query: CommandStatementQuery,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        let session = self.session(&request).await?;
        let checking = session.clone();
        let planned = query.clone();
        let plan = run(
            self.server.clone(),
            session.clone(),
            move |connection| -> Result<Plan, Status> {
                checking.check_transaction(&planned.transaction_id)?;
                let statement = connection.prepare(&planned.query).map_err(|error| status(&error))?;
                Ok(plan(&statement))
            },
        )
        .await??;
        let ticket = match plan {
            Plan::Query(schema) => {
                // the handle carries the statement and its transaction, so `DoGet` checks the transaction again
                let ticket = TicketStatementQuery {
                    statement_handle: query.encode_to_vec().into(),
                };
                (ticket, schema)
            }
            Plan::RunNow => {
                let sql = query.query.clone();
                self.run_now(
                    session,
                    query.query,
                    query.transaction_id,
                    Box::new(move |connection| connection.query(&sql)),
                )
                .await?
            }
        };
        ticket_info(ticket.0, &ticket.1, request.into_inner())
    }

    async fn do_get_statement(
        &self,
        ticket: TicketStatementQuery,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        if let Some(handle) = ran_handle(&ticket.statement_handle) {
            let batches = crate::lock(&session.ran)
                .remove(&handle)
                .ok_or_else(|| Status::not_found("this statement's result was read already, or its session ended"))?;
            let schema = batches[0].schema();
            let stream = FlightDataEncoderBuilder::new()
                .with_schema(schema)
                .build(futures::stream::iter(batches.into_iter().map(Ok)))
                .map(|item| item.map_err(Status::from));
            return Ok(Response::new(Box::pin(stream)));
        }
        let query = CommandStatementQuery::decode(ticket.statement_handle)
            .map_err(|_| Status::invalid_argument("a ticket that is not this server's"))?;
        let sql = query.query;
        let logged = sql.clone();
        self.stream_rows(
            session,
            logged,
            request.into_inner().ticket,
            query.transaction_id,
            Box::new(move |connection, on_item| connection.query_arrow_stream(&sql, on_item)),
        )
        .await
    }

    async fn do_put_statement_update(
        &self,
        update: CommandStatementUpdate,
        request: Request<PeekableFlightDataStream>,
    ) -> Result<i64, Status> {
        let session = self.session(&request).await?;
        let sql = update.query;
        let logged = sql.clone();
        self.update(
            session,
            logged,
            update.transaction_id,
            Box::new(move |connection| {
                let properties = connection.statement_properties(&sql);
                let result = connection.query(&sql)?;
                Ok(changed_rows(properties, &result))
            }),
        )
        .await
    }

    async fn do_action_create_prepared_statement(
        &self,
        query: ActionCreatePreparedStatementRequest,
        request: Request<Action>,
    ) -> Result<ActionCreatePreparedStatementResult, Status> {
        let session = self.session(&request).await?;
        let sql = query.query;
        let transaction = query.transaction_id;
        let checking = session.clone();
        let (statement, dataset, parameters) = run(self.server.clone(), session.clone(), {
            let sql = sql.clone();
            let transaction = transaction.clone();
            move |connection| -> Result<_, Status> {
                checking.check_transaction(&transaction)?;
                let statement = connection.prepare(&sql).map_err(|error| status(&error))?;
                let dataset = match statement.result_columns() {
                    Some((names, types)) => pintaildb::arrow_schema_of(names, types),
                    None => Schema::empty(),
                };
                let parameters = Schema::new(
                    statement
                        .parameter_names()
                        .iter()
                        .map(|name| {
                            let ty = statement.parameter_type(name).cloned().unwrap_or(LogicalType::VARCHAR);
                            Field::new(name, pintaildb::arrow_type(&ty), true)
                        })
                        .collect::<Vec<_>>(),
                );
                Ok((statement, dataset, parameters))
            }
        })
        .await??;
        let handle = session
            .next_handle
            .fetch_add(1, Ordering::Relaxed)
            .to_string()
            .into_bytes();
        crate::lock(&session.prepared).insert(
            handle.clone(),
            Arc::new(Prepared {
                sql,
                transaction,
                statement,
                parameters: Mutex::default(),
            }),
        );
        Ok(ActionCreatePreparedStatementResult {
            prepared_statement_handle: handle.into(),
            dataset_schema: ipc_schema(&dataset)?,
            parameter_schema: ipc_schema(&parameters)?,
        })
    }

    async fn do_action_close_prepared_statement(
        &self,
        query: ActionClosePreparedStatementRequest,
        request: Request<Action>,
    ) -> Result<(), Status> {
        let session = self.session(&request).await?;
        crate::lock(&session.prepared).remove(query.prepared_statement_handle.as_ref());
        Ok(())
    }

    async fn do_put_prepared_statement_query(
        &self,
        query: CommandPreparedStatementQuery,
        request: Request<PeekableFlightDataStream>,
    ) -> Result<DoPutPreparedStatementResult, Status> {
        let session = self.session(&request).await?;
        let prepared = session.prepared(&query.prepared_statement_handle)?;
        // the values of a query, or the rows of an update that comes next (clients bind both this way)
        let rows = parameter_rows(request.into_inner(), prepared.statement.parameter_names().len()).await?;
        *crate::lock(&prepared.parameters) = rows;
        Ok(DoPutPreparedStatementResult {
            prepared_statement_handle: Some(query.prepared_statement_handle),
        })
    }

    async fn get_flight_info_prepared_statement(
        &self,
        query: CommandPreparedStatementQuery,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        let session = self.session(&request).await?;
        let prepared = session.prepared(&query.prepared_statement_handle)?;
        session.check_transaction(&prepared.transaction)?;
        match plan(&prepared.statement) {
            Plan::Query(schema) => info(&query.as_any(), &schema, request.into_inner()),
            Plan::RunNow => {
                let mut rows = crate::lock(&prepared.parameters).clone();
                if rows.len() > 1 {
                    return Err(Status::invalid_argument(
                        "a prepared statement run with its FlightInfo takes one row of parameters; DoPut runs more",
                    ));
                }
                let values = rows.pop().unwrap_or_default();
                let (sql, transaction) = (prepared.sql.clone(), prepared.transaction.clone());
                let (ticket, schema) = self
                    .run_now(
                        session,
                        sql,
                        transaction,
                        Box::new(move |connection| connection.execute(&prepared.statement, &values)),
                    )
                    .await?;
                ticket_info(ticket, &schema, request.into_inner())
            }
        }
    }

    async fn do_get_prepared_statement(
        &self,
        query: CommandPreparedStatementQuery,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let prepared = session.prepared(&query.prepared_statement_handle)?;
        let mut rows = crate::lock(&prepared.parameters).clone();
        // a query runs with one row of values; more would be more results, which one ticket can't give
        if rows.len() > 1 {
            return Err(Status::invalid_argument("a prepared query takes one row of parameters"));
        }
        let values = rows.pop().unwrap_or_default();
        let logged = prepared.sql.clone();
        let transaction = prepared.transaction.clone();
        self.stream_rows(
            session,
            logged,
            request.into_inner().ticket,
            transaction,
            Box::new(move |connection, on_item| connection.execute_arrow_stream(&prepared.statement, &values, on_item)),
        )
        .await
    }

    async fn do_put_prepared_statement_update(
        &self,
        query: CommandPreparedStatementUpdate,
        request: Request<PeekableFlightDataStream>,
    ) -> Result<i64, Status> {
        let session = self.session(&request).await?;
        let prepared = session.prepared(&query.prepared_statement_handle)?;
        let mut rows = parameter_rows(request.into_inner(), prepared.statement.parameter_names().len()).await?;
        if rows.is_empty() {
            rows = crate::lock(&prepared.parameters).clone();
        }
        if rows.is_empty() {
            rows.push(Vec::new());
        }
        let logged = prepared.sql.clone();
        let transaction = prepared.transaction.clone();
        // each row of parameters runs the statement once: a batch insert, say
        self.update(
            session,
            logged,
            transaction,
            Box::new(move |connection| {
                let properties = Some(prepared.statement.properties());
                let mut changed = 0;
                for values in &rows {
                    let result = connection.execute(&prepared.statement, values)?;
                    changed += changed_rows(properties, &result);
                }
                Ok(changed)
            }),
        )
        .await
    }

    async fn get_flight_info_sql_info(
        &self,
        query: CommandGetSqlInfo,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        let schema = self.sql_info.schema();
        info(&query.as_any(), &schema, request.into_inner())
    }

    async fn do_get_sql_info(
        &self,
        query: CommandGetSqlInfo,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        self.session(&request).await?;
        let batch = query.into_builder(&self.sql_info).build().map_err(arrow_status)?;
        Ok(one_batch(batch))
    }

    async fn get_flight_info_catalogs(
        &self,
        query: CommandGetCatalogs,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        let schema = query.into_builder().schema();
        info(&query.as_any(), &schema, request.into_inner())
    }

    async fn do_get_catalogs(
        &self,
        query: CommandGetCatalogs,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let rows = self.rows(session, CATALOGS).await?;
        let mut builder = query.into_builder();
        for row in rows {
            builder.append(&row[0]);
        }
        Ok(one_batch(builder.build().map_err(arrow_status)?))
    }

    async fn get_flight_info_schemas(
        &self,
        query: CommandGetDbSchemas,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        let schema = query.clone().into_builder().schema();
        info(&query.as_any(), &schema, request.into_inner())
    }

    async fn do_get_schemas(
        &self,
        query: CommandGetDbSchemas,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let rows = self.rows(session, SCHEMAS).await?;
        let mut builder = query.into_builder();
        for row in rows {
            builder.append(&row[0], &row[1]);
        }
        Ok(one_batch(builder.build().map_err(arrow_status)?))
    }

    async fn get_flight_info_tables(
        &self,
        query: CommandGetTables,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        let schema = query.clone().into_builder().schema();
        info(&query.as_any(), &schema, request.into_inner())
    }

    async fn do_get_tables(
        &self,
        query: CommandGetTables,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let include_schema = query.include_schema;
        let tables = run(
            self.server.clone(),
            session,
            move |connection| -> pintaildb::Result<_> {
                let result = connection.query(TABLES)?;
                let mut tables = Vec::with_capacity(result.row_count());
                for row in text_rows(&result) {
                    // the columns of each table, as a query of it has them: only when the client asks
                    let schema = if include_schema {
                        let name = row[..3].iter().map(|part| quoted(part)).collect::<Vec<_>>().join(".");
                        match connection.prepare(&format!("SELECT * FROM {name}"))?.result_columns() {
                            Some((names, types)) => pintaildb::arrow_schema_of(names, types),
                            None => Schema::empty(),
                        }
                    } else {
                        Schema::empty()
                    };
                    tables.push((row, schema));
                }
                Ok(tables)
            },
        )
        .await?
        .map_err(|error| status(&error))?;
        let mut builder = query.into_builder();
        for (row, schema) in tables {
            builder
                .append(&row[0], &row[1], &row[2], &row[3], &schema)
                .map_err(arrow_status)?;
        }
        Ok(one_batch(builder.build().map_err(arrow_status)?))
    }

    async fn get_flight_info_table_types(
        &self,
        query: CommandGetTableTypes,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        let schema = query.into_builder().schema();
        info(&query.as_any(), &schema, request.into_inner())
    }

    async fn do_get_table_types(
        &self,
        query: CommandGetTableTypes,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        self.session(&request).await?;
        let mut builder = query.into_builder();
        for table_type in TABLE_TYPES {
            builder.append(table_type);
        }
        Ok(one_batch(builder.build().map_err(arrow_status)?))
    }

    async fn get_flight_info_primary_keys(
        &self,
        query: CommandGetPrimaryKeys,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        info(
            &query.as_any(),
            &flight_catalog::primary_keys_schema(),
            request.into_inner(),
        )
    }

    async fn do_get_primary_keys(
        &self,
        query: CommandGetPrimaryKeys,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let sql = flight_catalog::primary_keys(query.catalog.as_deref(), query.db_schema.as_deref(), &query.table);
        self.key_batch(session, sql, flight_catalog::primary_keys_schema())
            .await
    }

    async fn get_flight_info_imported_keys(
        &self,
        query: CommandGetImportedKeys,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        info(
            &query.as_any(),
            &flight_catalog::foreign_keys_schema(),
            request.into_inner(),
        )
    }

    async fn do_get_imported_keys(
        &self,
        query: CommandGetImportedKeys,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let sql = flight_catalog::foreign_keys(KeySide::Imported {
            catalog: query.catalog.as_deref(),
            schema: query.db_schema.as_deref(),
            table: &query.table,
        });
        self.key_batch(session, sql, flight_catalog::foreign_keys_schema())
            .await
    }

    async fn get_flight_info_exported_keys(
        &self,
        query: CommandGetExportedKeys,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        info(
            &query.as_any(),
            &flight_catalog::foreign_keys_schema(),
            request.into_inner(),
        )
    }

    async fn do_get_exported_keys(
        &self,
        query: CommandGetExportedKeys,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let sql = flight_catalog::foreign_keys(KeySide::Exported {
            catalog: query.catalog.as_deref(),
            schema: query.db_schema.as_deref(),
            table: &query.table,
        });
        self.key_batch(session, sql, flight_catalog::foreign_keys_schema())
            .await
    }

    async fn get_flight_info_cross_reference(
        &self,
        query: CommandGetCrossReference,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        info(
            &query.as_any(),
            &flight_catalog::foreign_keys_schema(),
            request.into_inner(),
        )
    }

    async fn do_get_cross_reference(
        &self,
        query: CommandGetCrossReference,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        let session = self.session(&request).await?;
        let sql = flight_catalog::foreign_keys(KeySide::Cross {
            pk: (
                query.pk_catalog.as_deref(),
                query.pk_db_schema.as_deref(),
                &query.pk_table,
            ),
            fk: (
                query.fk_catalog.as_deref(),
                query.fk_db_schema.as_deref(),
                &query.fk_table,
            ),
        });
        self.key_batch(session, sql, flight_catalog::foreign_keys_schema())
            .await
    }

    async fn get_flight_info_xdbc_type_info(
        &self,
        query: CommandGetXdbcTypeInfo,
        request: Request<FlightDescriptor>,
    ) -> Result<Response<FlightInfo>, Status> {
        self.session(&request).await?;
        info(&query.as_any(), &self.xdbc_types.schema(), request.into_inner())
    }

    async fn do_get_xdbc_type_info(
        &self,
        query: CommandGetXdbcTypeInfo,
        request: Request<Ticket>,
    ) -> Result<Response<<Self as FlightService>::DoGetStream>, Status> {
        self.session(&request).await?;
        let batch = query.into_builder(&self.xdbc_types).build().map_err(arrow_status)?;
        Ok(one_batch(batch))
    }

    async fn do_put_statement_ingest(
        &self,
        ingest: CommandStatementIngest,
        request: Request<PeekableFlightDataStream>,
    ) -> Result<i64, Status> {
        let session = self.session(&request).await?;
        if let Some(option) = ingest.options.keys().next() {
            return Err(Status::invalid_argument(format!("no such ingest option: {option:?}")));
        }
        let target = Ingest::of(&ingest)?;
        let logged = format!("INSERT INTO {} (bulk ingest)", target.name);
        let own_transaction = ingest.transaction_id.is_none();
        // the batches as they come, handed to the blocking side that inserts them
        let (sender, receiver) = tokio::sync::mpsc::channel::<Result<RecordBatch, Status>>(2);
        let stream = request.into_inner();
        let read = async move {
            let data = stream
                .try_filter(|data| std::future::ready(!data.data_header.is_empty()))
                .map(|data| data.map_err(|e| FlightError::Tonic(Box::new(e))));
            let mut batches = FlightRecordBatchStream::new_from_flight_data(data);
            let mut sent = false;
            while let Some(batch) = batches.next().await {
                let failed = batch.is_err();
                if sender.send(batch.map_err(Status::from)).await.is_err() || failed {
                    return;
                }
                sent = true;
            }
            // a stream of no rows still says the columns of the table to create
            if let (false, Some(schema)) = (sent, batches.schema()) {
                let _ = sender.send(Ok(RecordBatch::new_empty(schema.clone()))).await;
            }
        };
        let insert = self.update(
            session,
            logged,
            ingest.transaction_id,
            Box::new(move |connection| {
                let mut receiver = receiver;
                if own_transaction {
                    connection.query("BEGIN TRANSACTION")?;
                }
                let result = target.run(connection, &mut receiver);
                if own_transaction {
                    match &result {
                        Ok(_) => {
                            connection.query("COMMIT")?;
                        }
                        Err(_) => {
                            let _ = connection.query("ROLLBACK");
                        }
                    }
                }
                result
            }),
        );
        let (inserted, ()) = tokio::join!(insert, read);
        inserted
    }

    async fn do_action_begin_transaction(
        &self,
        _query: ActionBeginTransactionRequest,
        request: Request<Action>,
    ) -> Result<ActionBeginTransactionResult, Status> {
        let session = self.session(&request).await?;
        let flight = self.clone();
        let opening = session.clone();
        run(self.server.clone(), session, move |connection| {
            let mut open = crate::lock(&opening.transaction);
            if open.is_some() {
                return Err(Status::failed_precondition(
                    "the session has a transaction open: a session has one at a time",
                ));
            }
            flight.transaction_statement(&opening, connection, "BEGIN TRANSACTION")?;
            let id = Bytes::from(format!("t{}", opening.next_handle.fetch_add(1, Ordering::Relaxed)));
            *open = Some(id.clone());
            Ok(ActionBeginTransactionResult { transaction_id: id })
        })
        .await?
    }

    async fn do_action_end_transaction(
        &self,
        query: ActionEndTransactionRequest,
        request: Request<Action>,
    ) -> Result<(), Status> {
        let session = self.session(&request).await?;
        let sql = match EndTransaction::try_from(query.action) {
            Ok(EndTransaction::Commit) => "COMMIT",
            Ok(EndTransaction::Rollback) => "ROLLBACK",
            _ => return Err(Status::invalid_argument("end a transaction with COMMIT or ROLLBACK")),
        };
        let flight = self.clone();
        let ending = session.clone();
        run(self.server.clone(), session, move |connection| {
            let mut open = crate::lock(&ending.transaction);
            if open.as_ref() != Some(&query.transaction_id) {
                return Err(Status::not_found(
                    "no such transaction in this session: it ended, or is not its",
                ));
            }
            *open = None;
            let result = flight.transaction_statement(&ending, connection, sql);
            if result.is_err() && sql == "COMMIT" {
                // a commit that failed leaves no transaction behind, as the protocol's client expects
                let _ = connection.query("ROLLBACK");
            }
            result
        })
        .await?
    }

    async fn do_action_cancel_query(
        &self,
        query: ActionCancelQueryRequest,
        request: Request<Action>,
    ) -> Result<ActionCancelQueryResult, Status> {
        let session = self.session(&request).await?;
        let info = FlightInfo::decode(query.info)
            .map_err(|_| Status::invalid_argument("a CancelQuery whose info is no FlightInfo"))?;
        // `CancelResult` (which the crate does not export) numbers its answers as `CancelStatus` does
        Ok(ActionCancelQueryResult {
            result: session.cancel(&info) as i32,
        })
    }

    async fn do_action_fallback(
        &self,
        request: Request<Action>,
    ) -> Result<Response<<Self as FlightService>::DoActionStream>, Status> {
        let body = match request.get_ref().r#type.as_str() {
            CANCEL_FLIGHT_INFO => self.cancel_flight_info(request).await?,
            options::SET_SESSION_OPTIONS => self.set_session_options(request).await?,
            options::GET_SESSION_OPTIONS => self.get_session_options(request).await?,
            options::CLOSE_SESSION => self.close_session(request).await?,
            other => return Err(Status::invalid_argument(format!("no such action: {other:?}"))),
        };
        let result = arrow_flight::Result { body: body.into() };
        Ok(Response::new(Box::pin(futures::stream::iter([Ok(result)]))))
    }

    async fn list_custom_actions(&self) -> Option<Vec<Result<ActionType, Status>>> {
        let action = |kind: &str, description: &str| {
            Ok(ActionType {
                r#type: kind.to_string(),
                description: description.to_string(),
            })
        };
        Some(vec![
            action(
                CANCEL_FLIGHT_INFO,
                "Interrupt the query of a FlightInfo, if the session runs it",
            ),
            action(
                options::SET_SESSION_OPTIONS,
                "Set the session's current catalog (database) and schema",
            ),
            action(
                options::GET_SESSION_OPTIONS,
                "The session's current catalog (database) and schema",
            ),
            action(options::CLOSE_SESSION, "End the session now"),
        ])
    }

    async fn register_sql_info(&self, _id: i32, _result: &SqlInfo) {}
}
