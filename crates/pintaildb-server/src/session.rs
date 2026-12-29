//! One client session: its [`pintaildb::Connection`], the simple and extended query protocols on it, and the
//! runs its cancel requests interrupt.

use crate::audit::AuditLog;
use crate::compat::{self, Translated};
use crate::encode;
use crate::metrics::QueryOutcome;
use crate::runs::Run;
use crate::{Server, lock};
use futures::{Sink, StreamExt, stream};
use pgwire::api::portal::{Format, Portal};
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::results::{FieldInfo, QueryResponse, Response, Tag};
use pgwire::api::stmt::QueryParser;
use pgwire::api::store::PortalStore;
use pgwire::api::{ClientInfo, ClientPortalStore, Type};
use pgwire::error::{PgWireError, PgWireResult};
use pgwire::messages::PgWireBackendMessage;
use pgwire::messages::data::DataRow;
use pintaildb::{
    Connection, DataChunk, ErrorKind, LogicalType, PreparedStatement, QueryResult, StatementReturnType, StatementType,
    StreamItem, Value,
};
use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, mpsc};

/// How many messages a query may get ahead of the client by, besides the chunks its stream buffers.
const MESSAGE_BUFFER: usize = 4;

pub struct Session {
    server: Arc<Server>,
    open: tokio::sync::Mutex<Option<Arc<Open>>>,
    parser: OnceLock<Arc<Parser>>,
    /// the session's place among `limits.max_connections`, given back when the client goes
    connection_permit: Mutex<Vec<OwnedSemaphorePermit>>,
    /// for a session a token logged in, when the token stops being taken (seconds since the Unix epoch); 0 for one
    /// a password logged in
    token_expires: Arc<AtomicU64>,
    /// whether a token logged the session's user in by its `databases_claim`, the user not in `[[users]]`
    by_claim: Arc<AtomicBool>,
}

/// Whose a session is, for its log lines.
#[derive(Debug)]
pub(crate) struct Who {
    /// `postgres` or `flight`
    pub(crate) protocol: &'static str,
    /// the session's process id, as clients see it (`pg_backend_pid` in Postgres)
    pub(crate) session: i32,
    pub(crate) user: String,
    pub(crate) database: String,
    pub(crate) client: String,
    /// the server's audit log, if it has one
    pub(crate) audit: Option<Arc<AuditLog>>,
    /// the storage quota of the database, if it has one
    pub(crate) quota: Option<Arc<crate::quota::Quota>>,
}

impl Who {
    /// Refuses a statement of `properties` that could grow the session's database while it is at its storage quota.
    pub(crate) fn check_growth(&self, properties: Option<pintaildb::StatementProperties>) -> pintaildb::Result<()> {
        self.quota.as_ref().map_or(Ok(()), |quota| quota.check(properties))
    }

    /// As [`Who::check_growth`] for `sql`; `sql` that doesn't parse counts as growing it when `unknown_grows`.
    pub(crate) fn check_growth_of(
        &self,
        connection: &Connection,
        sql: &str,
        unknown_grows: bool,
    ) -> pintaildb::Result<()> {
        self.quota
            .as_ref()
            .map_or(Ok(()), |quota| quota.check_sql(connection, sql, unknown_grows))
    }
}

/// Logs a statement that ended: who ran it, its command tag, rows, duration and outcome. Never its text or parameter
/// values, which can hold personal data; nor the error's message, which can quote them: its SQLSTATE says what kind.
/// The audit log, if the server has one, gets its text too.
pub(crate) fn log_statement(who: &Who, sql: &str, started: Instant, rows: u64, error: Option<ErrorKind>) {
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    let command = &*command(sql);
    if let Some(audit) = &who.audit {
        audit.statement(who, sql, command, rows, duration_ms, error);
    }
    let outcome = QueryOutcome::of(error).label();
    match error {
        None => tracing::info!(
            target: "pintaildb_server::statement",
            session = who.session, user = %who.user, database = %who.database, command, rows, duration_ms, outcome,
            "statement"
        ),
        Some(kind) => tracing::info!(
            target: "pintaildb_server::statement",
            session = who.session, user = %who.user, database = %who.database, command, rows, duration_ms, outcome,
            sqlstate = encode::sqlstate(kind), "statement"
        ),
    }
}

/// A session once its first statement came: the database is open and the connection made.
struct Open {
    server: Arc<Server>,
    who: Arc<Who>,
    opened: Instant,
    /// the statements the session ran, for the line logged when it closes
    statements: Arc<AtomicU64>,
    connection: Arc<Mutex<Connection>>,
    /// the rows of the query whose result is still streaming, held by its portal: a portal that `Execute` with
    /// `max_rows` left suspended keeps its query running, and the connection with it
    stream: Mutex<Weak<StreamSlot>>,
    /// the Postgres settings the client has set
    settings: Mutex<compat::Settings>,
    /// why the server ended the session, if it did
    ended: OnceLock<crate::audit::Ended>,
}

impl Drop for Open {
    fn drop(&mut self) {
        let ended = match self.ended.get() {
            Some(ended) => *ended,
            // shutdown ends the connections left
            None if *self.server.stopping.borrow() => crate::audit::Ended::Shutdown,
            None => crate::audit::Ended::Client,
        };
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

impl Open {
    /// `statement` as PintailDB runs it, or the tag of a `SET` the server answers itself.
    fn translate<'a>(&self, statement: &'a str) -> Translated<'a> {
        compat::translate(statement, &mut lock(&self.settings))
    }
}

/// Where the rows of a streaming result come from; closed by a later statement of the session.
struct StreamSlot {
    receiver: tokio::sync::Mutex<Option<mpsc::Receiver<Message>>>,
    closed: std::sync::atomic::AtomicBool,
}

impl StreamSlot {
    fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Open {
    /// Closes the result of a query that still streams, so a new statement can have the connection: as in the C++ baseline,
    /// a connection's new query ends its open result. Its query stops at its next row (sending it fails), and its
    /// portal answers a later `Execute` with an error.
    async fn close_stream(&self) {
        let slot = std::mem::take(&mut *lock(&self.stream)).upgrade();
        if let Some(slot) = slot {
            slot.closed.store(true, std::sync::atomic::Ordering::Relaxed);
            slot.receiver.lock().await.take();
        }
    }
}

impl Session {
    pub fn new(server: Arc<Server>) -> Self {
        Self {
            server,
            open: tokio::sync::Mutex::default(),
            parser: OnceLock::new(),
            connection_permit: Mutex::default(),
            token_expires: Arc::default(),
            by_claim: Arc::default(),
        }
    }

    /// Records why the server ends the session, for its `session closed` lines, if it has opened.
    async fn end(&self, why: crate::audit::Ended) {
        if let Some(open) = &*self.open.lock().await {
            let _ = open.ended.set(why);
        }
    }

    /// Where the login of a token stores whether it logged in a user `[[users]]` lacks.
    pub(crate) fn by_claim(&self) -> Arc<AtomicBool> {
        self.by_claim.clone()
    }

    /// Where the login of a token stores when it stops being taken (seconds since the Unix epoch): the session ends
    /// at its first statement after then.
    pub(crate) fn token_expiry(&self) -> Arc<AtomicU64> {
        self.token_expires.clone()
    }

    /// Keeps `permit` while the session lasts: its place among the server's sessions, and its database's.
    pub fn hold_connection(&self, permit: OwnedSemaphorePermit) {
        lock(&self.connection_permit).push(permit);
    }

    /// Begins the run of a query the client sent, which a cancel request stops from now on: while the session opens
    /// and the query waits for its turn too.
    fn begin_run<C: ClientInfo>(&self, client: &C) -> Run {
        let (pid, secret) = client.pid_and_secret_key();
        self.server.runs.begin(Some((pid, secret.to_bytes().to_vec())))
    }

    /// The session's connection, made on its first statement: the startup handler checked the user may open the
    /// database it asked for.
    async fn open<C: ClientInfo>(&self, client: &C) -> PgWireResult<Arc<Open>> {
        let expires = self.token_expires.load(Ordering::Relaxed);
        if expires != 0 && crate::oidc::now_secs() > expires {
            self.end(crate::audit::Ended::TokenExpired).await;
            // FATAL: the client is told why, and the connection closes
            return Err(encode::server_error(
                "28000",
                "the token this session logged in with has expired: log in again with a new one",
            ));
        }
        let metadata = client.metadata();
        let user = metadata.get("user").cloned().unwrap_or_default();
        let database = metadata.get("database").cloned().unwrap_or_else(|| user.clone());
        if !self
            .server
            .may_go_on(&user, &database, self.by_claim.load(Ordering::Relaxed))
        {
            self.end(crate::audit::Ended::AccessRevoked).await;
            // FATAL, as above: `[[users]]` was reloaded without this user, or without its database
            return Err(encode::server_error(
                "28000",
                format!("user \"{user}\" may no longer open database \"{database}\": the server's users changed"),
            ));
        }
        let mut open = self.open.lock().await;
        if let Some(open) = &*open {
            return Ok(open.clone());
        }
        let (pid, _) = client.pid_and_secret_key();
        let who = Arc::new(Who {
            protocol: "postgres",
            session: pid,
            user,
            quota: self.server.quota_of(&database),
            database,
            client: client.socket_addr().to_string(),
            audit: self.server.audit.clone(),
        });
        let server = self.server.clone();
        // the setup is work for the database like a query: past max_running_queries it waits its turn
        let permit = self.server.query_permit(&who.database).await.inspect_err(|_| {
            tracing::warn!(
                target: "pintaildb_server::session",
                session = who.session, user = %who.user, database = %who.database,
                "session not opened: it waited longer than queue_timeout_ms for its turn"
            );
        })?;
        let name = who.database.clone();
        let opening = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut connection = server.database(&name)?.connect()?;
            // the catalog functions and tables Postgres clients query
            connection.query(&compat::setup(&name))?;
            Ok::<_, pintaildb::Error>(connection)
        })
        .await
        .map_err(|error| PgWireError::ApiError(Box::new(error)))?;
        let connection = opening.map_err(|error| {
            tracing::warn!(
                target: "pintaildb_server::session",
                session = who.session, user = %who.user, database = %who.database,
                sqlstate = encode::sqlstate(error.kind), "session not opened"
            );
            encode::error(&error)
        })?;
        tracing::info!(
            target: "pintaildb_server::session",
            session = who.session, user = %who.user, database = %who.database, client = %who.client,
            "session opened"
        );
        let made = Arc::new(Open {
            server: self.server.clone(),
            who,
            opened: Instant::now(),
            statements: Arc::default(),
            connection: Arc::new(Mutex::new(connection)),
            stream: Mutex::default(),
            settings: Mutex::default(),
            ended: OnceLock::new(),
        });
        *open = Some(made.clone());
        Ok(made)
    }
}

/// What the blocking side of a query tells the client side.
enum Message {
    /// a statement that ran to its end
    Outcome(Outcome),
    /// the result of a query that streams
    Item(StreamItem),
    /// the streaming query finished, with its error if it failed
    End(pintaildb::Result<()>),
}

/// A statement's result, gathered.
enum Outcome {
    Rows {
        names: Vec<String>,
        types: Vec<LogicalType>,
        chunks: Vec<DataChunk>,
    },
    Changed {
        command: String,
        rows: usize,
    },
    Done {
        command: String,
        transaction: Option<bool>,
    },
    Failed(pintaildb::Error),
}

/// The command tag of a statement: its first keyword, or its first two for one that creates, drops or alters.
pub(crate) fn command(sql: &str) -> String {
    let mut words = sql
        .split(|c: char| c.is_whitespace() || c == '(' || c == ';')
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_uppercase);
    let first = words.next().unwrap_or_default();
    match first.as_str() {
        "CREATE" | "DROP" | "ALTER" => {
            match words.find(|w| !matches!(w.as_str(), "OR" | "REPLACE" | "TEMP" | "TEMPORARY")) {
                Some(second) => format!("{first} {second}"),
                None => first,
            }
        }
        _ => first,
    }
}

/// The outcome of a statement that ran to its end.
fn outcome(
    sql: &str,
    properties: Option<pintaildb::StatementProperties>,
    result: pintaildb::Result<QueryResult>,
) -> Outcome {
    let result = match result {
        Ok(result) => result,
        Err(error) => return Outcome::Failed(error),
    };
    let command = command(sql);
    let return_type = properties.map_or(StatementReturnType::QueryResult, |p| p.return_type);
    match return_type {
        StatementReturnType::ChangedRows => {
            let rows = (result.row_count() > 0)
                .then(|| result.value(0, 0).try_to_string().ok())
                .flatten()
                .and_then(|text| text.parse().ok())
                .unwrap_or(0);
            Outcome::Changed { command, rows }
        }
        StatementReturnType::Nothing => {
            let transaction = properties
                .filter(|p| p.statement_type == StatementType::Transaction)
                .map(|_| matches!(command.as_str(), "BEGIN" | "START"));
            Outcome::Done { command, transaction }
        }
        StatementReturnType::QueryResult => {
            let chunks = match result
                .collection
                .chunks()
                .filter(|chunk| chunk.as_ref().is_ok_and(|chunk| !chunk.is_empty()) || chunk.is_err())
                .map(|chunk| chunk.map(std::borrow::Cow::into_owned))
                .collect::<pintaildb::Result<Vec<_>>>()
            {
                Ok(chunks) => chunks,
                Err(error) => return Outcome::Failed(error),
            };
            Outcome::Rows {
                names: result.names,
                types: result.types,
                chunks,
            }
        }
    }
}

/// The rows of `chunk` as `DataRow`s, counted as sent.
fn encoded(server: &Server, chunk: &mut DataChunk, schema: &Arc<Vec<FieldInfo>>) -> PgWireResult<Vec<DataRow>> {
    let rows = encode::rows(chunk, schema)?;
    server
        .metrics()
        .sent(rows.len(), rows.iter().map(|row| row.data.len()).sum());
    Ok(rows)
}

fn response(server: &Server, outcome: Outcome, format: &Format) -> PgWireResult<Response> {
    Ok(match outcome {
        Outcome::Rows { names, types, chunks } => {
            let schema = Arc::new(encode::fields(&names, &types, format));
            let mut rows = Vec::new();
            for mut chunk in chunks {
                rows.extend(encoded(server, &mut chunk, &schema)?.into_iter().map(Ok));
            }
            Response::Query(QueryResponse::new(schema, stream::iter(rows)))
        }
        Outcome::Changed { command, rows } => {
            // `CREATE TABLE ... AS` reports the rows it wrote as Postgres does, as a SELECT
            let command = if command.starts_with("CREATE") {
                "SELECT".to_string()
            } else {
                command
            };
            let tag = Tag::new(&command).with_rows(rows);
            Response::Execution(if command == "INSERT" { tag.with_oid(0) } else { tag })
        }
        Outcome::Done {
            transaction: Some(true),
            ..
        } => Response::TransactionStart(Tag::new("BEGIN")),
        Outcome::Done {
            command,
            transaction: Some(false),
        } => {
            let tag = if matches!(command.as_str(), "ROLLBACK" | "ABORT") {
                "ROLLBACK"
            } else {
                "COMMIT"
            };
            Response::TransactionEnd(Tag::new(tag))
        }
        Outcome::Done { command, .. } => Response::Execution(Tag::new(&command)),
        Outcome::Failed(error) => Response::Error(Box::new(encode::error_info(&error))),
    })
}

/// Runs `job`, the work of `run`, on a blocking thread with the session's connection, once
/// `limits.max_running_queries` lets it, and gives back the messages it sends. The job keeps its turn until it ends, so
/// a query whose rows stream keeps it until the client has them all. It gives back the kind of the error that ended it,
/// if one did, for the metrics.
async fn run_blocking(
    open: &Arc<Open>,
    run: Run,
    job: impl FnOnce(&mut Connection, &mpsc::Sender<Message>) -> Option<ErrorKind> + Send + 'static,
) -> PgWireResult<mpsc::Receiver<Message>> {
    open.close_stream().await;
    let permit = open.server.query_permit(&open.who.database).await.inspect_err(|_| {
        let who = &open.who;
        tracing::warn!(
            target: "pintaildb_server::statement",
            session = who.session, user = %who.user, database = %who.database, outcome = QueryOutcome::Rejected.label(),
            "statement rejected: it waited longer than queue_timeout_ms for its turn"
        );
    })?;
    let (sender, receiver) = mpsc::channel(MESSAGE_BUFFER);
    let connection = open.connection.clone();
    let server = open.server.clone();
    tokio::task::spawn_blocking(move || {
        let mut connection = lock(&connection);
        let started = Instant::now();
        let error = connection.with_interrupt(&run.interrupt, |connection| job(connection, &sender));
        server.metrics().query(QueryOutcome::of(error), Some(started.elapsed()));
        drop(connection);
        drop(permit);
        // last: the client learns of the end when this closes (`closed`), and its next query finds the turn free
        drop(sender);
    });
    Ok(receiver)
}

/// Streams the result of `run` to `sender`, then its end; gives back the kind of its error, and logs it as the
/// statement `sql`.
fn stream_to(
    connection: &mut Connection,
    sender: &mpsc::Sender<Message>,
    who: &Who,
    sql: &str,
    run: impl FnOnce(&mut Connection, &mut dyn FnMut(StreamItem) -> pintaildb::Result<()>) -> pintaildb::Result<()>,
) -> Option<ErrorKind> {
    let started = Instant::now();
    let mut rows = 0u64;
    let result = run(connection, &mut |item| {
        if let StreamItem::Chunk(chunk) = &item {
            rows += chunk.len() as u64;
        }
        sender.blocking_send(Message::Item(item)).map_err(|_| {
            pintaildb::Error::new(pintaildb::ErrorKind::Interrupt, "the client stopped reading the result")
        })
    });
    let error = result.as_ref().err().map(|error| error.kind);
    log_statement(who, sql, started, rows, error);
    let _ = sender.blocking_send(Message::End(result));
    error
}

/// Waits until the job that sends to `receiver` has given its turn back, after its last message.
async fn closed(receiver: &mut mpsc::Receiver<Message>) {
    while receiver.recv().await.is_some() {}
}

/// The rows of a statement's outcome, for its log line: those it gave back or changed.
fn outcome_rows(outcome: &Outcome) -> u64 {
    match outcome {
        Outcome::Rows { chunks, .. } => chunks.iter().map(|chunk| chunk.len() as u64).sum(),
        Outcome::Changed { rows, .. } => *rows as u64,
        Outcome::Done { .. } | Outcome::Failed(_) => 0,
    }
}

/// The kind of the error of a statement that failed.
fn failure(outcome: &Outcome) -> Option<ErrorKind> {
    match outcome {
        Outcome::Failed(error) => Some(error.kind),
        _ => None,
    }
}

/// The responses of the messages `receiver` gives: those of the statements that ran to their end, then the
/// streaming one, whose rows go to the client as the query gives them.
async fn responses(
    open: &Arc<Open>,
    mut receiver: mpsc::Receiver<Message>,
    format: &Format,
) -> PgWireResult<Vec<Response>> {
    let mut responses = Vec::new();
    while let Some(message) = receiver.recv().await {
        match message {
            Message::Outcome(outcome) => {
                let failed = matches!(outcome, Outcome::Failed(_));
                responses.push(response(&open.server, outcome, format)?);
                if failed {
                    closed(&mut receiver).await;
                    break;
                }
            }
            Message::Item(StreamItem::Columns { names, types }) => {
                let schema = Arc::new(encode::fields(&names, &types, format));
                responses.push(Response::Query(QueryResponse::new(
                    schema.clone(),
                    rows(open, receiver, schema),
                )));
                break;
            }
            Message::Item(StreamItem::Chunk(_)) => unreachable!("a stream gives its columns first"),
            Message::End(Ok(())) => {
                closed(&mut receiver).await;
                break;
            }
            Message::End(Err(error)) => {
                closed(&mut receiver).await;
                responses.push(Response::Error(Box::new(encode::error_info(&error))));
                break;
            }
        }
    }
    Ok(responses)
}

/// The rows of a streaming result, as the query gives them; its error, if it fails, ends them.
fn rows(
    open: &Arc<Open>,
    receiver: mpsc::Receiver<Message>,
    schema: Arc<Vec<FieldInfo>>,
) -> impl futures::Stream<Item = PgWireResult<DataRow>> + Send + use<> {
    let slot = Arc::new(StreamSlot {
        receiver: tokio::sync::Mutex::new(Some(receiver)),
        closed: std::sync::atomic::AtomicBool::new(false),
    });
    // the session can close it; the portal owns it, so a portal that goes ends its query
    *lock(&open.stream) = Arc::downgrade(&slot);
    let server = open.server.clone();
    let closed_error = || {
        encode::query_error(
            "34000",
            "this portal's result was closed: a later statement of the session ended its query",
        )
    };
    let watched = slot.clone();
    let rows = stream::unfold(Some(slot), move |slot| {
        let schema = schema.clone();
        let server = server.clone();
        async move {
            let slot = slot?;
            let message = match slot.receiver.lock().await.as_mut() {
                Some(receiver) => {
                    let message = receiver.recv().await;
                    if matches!(message, Some(Message::End(_))) {
                        closed(receiver).await;
                    }
                    message
                }
                None => return Some((vec![Err(closed_error())], None)),
            };
            match message {
                Some(Message::Item(StreamItem::Chunk(mut chunk))) => {
                    let rows = match encoded(&server, &mut chunk, &schema) {
                        Ok(rows) => rows.into_iter().map(Ok).collect(),
                        Err(error) => vec![Err(error)],
                    };
                    Some((rows, Some(slot)))
                }
                Some(Message::End(Err(error))) => Some((vec![Err(encode::error(&error))], None)),
                _ => None,
            }
        }
    })
    .flat_map(stream::iter);
    // the rows of a chunk already read don't outlive a close: the next one is the error, and the last
    rows.scan(false, move |ended, row| {
        let item = if *ended {
            None
        } else if watched.is_closed() {
            *ended = true;
            Some(Err(closed_error()))
        } else {
            Some(row)
        };
        futures::future::ready(item)
    })
}

#[async_trait::async_trait]
impl SimpleQueryHandler for Session {
    async fn do_query<C>(&self, client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let run = self.begin_run(client);
        let open = self.open(client).await?;
        // each statement as PintailDB runs it: `None` for a `SET` of a Postgres setting, answered with its tag
        let statements: Vec<(String, Option<&'static str>)> = compat::split(query)
            .into_iter()
            .map(|statement| match open.translate(statement) {
                Translated::Sql(sql) => (sql.into_owned(), None),
                Translated::Done(tag) => (statement.to_string(), Some(tag)),
            })
            .collect();
        let who = open.who.clone();
        open.statements.fetch_add(statements.len() as u64, Ordering::Relaxed);
        let receiver = run_blocking(&open, run, move |connection, sender| {
            let last = statements.len().saturating_sub(1);
            for (index, (text, answered)) in statements.iter().enumerate() {
                let started = Instant::now();
                if let Some(tag) = answered {
                    log_statement(&who, text, started, 0, None);
                    let done = Outcome::Done {
                        command: (*tag).to_string(),
                        transaction: None,
                    };
                    if sender.blocking_send(Message::Outcome(done)).is_err() {
                        return None;
                    }
                    continue;
                }
                let properties = connection.statement_properties(text);
                let returns_rows = properties.is_none_or(|p| p.return_type == StatementReturnType::QueryResult);
                // the last query streams its rows; the statements before it run to their end first
                if index == last && returns_rows {
                    return stream_to(connection, sender, &who, text, |connection, on_item| {
                        who.check_growth(properties)?;
                        connection.query_stream(text, on_item)
                    });
                }
                let ran = who.check_growth(properties).and_then(|()| connection.query(text));
                let outcome = outcome(text, properties, ran);
                let failed = failure(&outcome);
                log_statement(&who, text, started, outcome_rows(&outcome), failed);
                if failed.is_some() {
                    let _ = sender.blocking_send(Message::Outcome(outcome));
                    return failed;
                }
                if sender.blocking_send(Message::Outcome(outcome)).is_err() {
                    // the client went: the statements after this one don't run
                    return None;
                }
            }
            None
        })
        .await?;
        responses(&open, receiver, &encode::text_format()).await
    }
}

/// A statement of the extended query protocol: its SQL, and what preparing it told.
#[derive(Debug, Clone)]
pub struct Statement {
    sql: String,
    /// `None` for a statement that can't be prepared and returns no rows (several statements, say), which runs as a
    /// simple query
    prepared: Option<Arc<PreparedStatement>>,
    parameter_types: Vec<Type>,
    columns: Option<(Vec<String>, Vec<LogicalType>)>,
    properties: Option<pintaildb::StatementProperties>,
    /// a `SET` of a Postgres setting, which the server answered with this tag when it was parsed
    answered: Option<&'static str>,
}

/// Prepares the statements of `Parse` messages on the session's connection.
pub struct Parser {
    /// weak, as the session holds its parser: a cycle would keep the session, its connection and its place among
    /// `limits.max_connections` after the client went
    session: Weak<Session>,
}

#[async_trait::async_trait]
impl QueryParser for Parser {
    type Statement = Statement;

    async fn parse_sql<C>(&self, client: &C, sql: &str, _types: &[Option<Type>]) -> PgWireResult<Option<Statement>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let session = self
            .session
            .upgrade()
            .ok_or_else(|| encode::query_error("08006", "the session has ended"))?;
        let open = session.open(client).await?;
        let sql = match open.translate(sql) {
            Translated::Sql(sql) => sql.into_owned(),
            Translated::Done(tag) => {
                return Ok(Some(Statement {
                    sql: sql.to_string(),
                    prepared: None,
                    parameter_types: Vec::new(),
                    columns: None,
                    properties: None,
                    answered: Some(tag),
                }));
            }
        };
        open.close_stream().await;
        let opened = open.clone();
        let statement = tokio::task::spawn_blocking(move || {
            let mut connection = lock(&opened.connection);
            let started = Instant::now();
            let properties = connection.statement_properties(&sql);
            match connection.prepare(&sql) {
                Ok(prepared) => {
                    let mut names = prepared.parameter_names().to_vec();
                    names.sort_by_key(|name| name.parse::<usize>().unwrap_or(usize::MAX));
                    let parameter_types = names
                        .iter()
                        .map(|name| encode::parameter_type(prepared.parameter_type(name)))
                        .collect();
                    let columns = prepared
                        .result_columns()
                        .map(|(names, types)| (names.to_vec(), types.to_vec()));
                    Ok(Some(Statement {
                        sql,
                        prepared: Some(Arc::new(prepared)),
                        parameter_types,
                        columns,
                        properties,
                        answered: None,
                    }))
                }
                // nothing but comments: an empty query
                Err(_) if connection.parse(&sql).is_ok_and(|statements| statements.is_empty()) => Ok(None),
                // what can't be prepared runs as a simple query, unless it has parameters to bind
                Err(_)
                    if properties.is_some_and(|p| p.return_type != StatementReturnType::QueryResult)
                        && !sql.contains('$')
                        && !sql.contains('?') =>
                {
                    Ok(Some(Statement {
                        sql,
                        prepared: None,
                        parameter_types: Vec::new(),
                        columns: None,
                        properties,
                        answered: None,
                    }))
                }
                // one that returns rows does not run: the client would get them without having been told their columns.
                // The statement failed, for its transaction, the log and the metrics too
                Err(error) => {
                    let error = connection.fail_statement(&error, &sql);
                    let kind = Some(error.kind);
                    opened.statements.fetch_add(1, Ordering::Relaxed);
                    log_statement(&opened.who, &sql, started, 0, kind);
                    opened
                        .server
                        .metrics()
                        .query(QueryOutcome::of(kind), Some(started.elapsed()));
                    Err(error)
                }
            }
        })
        .await
        .map_err(|error| PgWireError::ApiError(Box::new(error)))?
        .map_err(|error| encode::error(&error))?;
        Ok(statement)
    }

    fn get_parameter_types(&self, statement: &Statement) -> PgWireResult<Vec<Type>> {
        Ok(statement.parameter_types.clone())
    }

    fn get_result_schema(&self, statement: &Statement, format: Option<&Format>) -> PgWireResult<Vec<FieldInfo>> {
        let returns_rows = statement.answered.is_none()
            && statement
                .properties
                .is_none_or(|p| p.return_type == StatementReturnType::QueryResult);
        Ok(match (&statement.columns, returns_rows) {
            (Some((names, types)), true) => encode::fields(names, types, format.unwrap_or(&Format::UnifiedText)),
            _ => Vec::new(),
        })
    }
}

#[async_trait::async_trait]
impl ExtendedQueryHandler for Session {
    type Statement = Statement;
    type QueryParser = Parser;

    fn query_parser(&self) -> Arc<Parser> {
        self.parser
            .get()
            .cloned()
            .expect("the parser is made with the session's handlers")
    }

    async fn do_query<C>(&self, client: &mut C, portal: &Portal<Statement>, _max_rows: usize) -> PgWireResult<Response>
    where
        C: ClientInfo + ClientPortalStore + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: Debug,
        PgWireError: From<<C as Sink<PgWireBackendMessage>>::Error>,
    {
        let run = self.begin_run(client);
        let open = self.open(client).await?;
        let statement = portal.statement.statement.clone();
        if let Some(tag) = statement.answered {
            open.statements.fetch_add(1, Ordering::Relaxed);
            log_statement(&open.who, &statement.sql, Instant::now(), 0, None);
            return Ok(Response::Execution(Tag::new(tag)));
        }
        let values: Vec<Value> = encode::parameters(portal, &statement.parameter_types)?;
        let format = portal.result_column_format.clone();
        let who = open.who.clone();
        open.statements.fetch_add(1, Ordering::Relaxed);
        let receiver = run_blocking(&open, run, move |connection, sender| {
            let started = Instant::now();
            let returns_rows = statement
                .properties
                .is_none_or(|p| p.return_type == StatementReturnType::QueryResult);
            let outcome = match &statement.prepared {
                Some(prepared) if returns_rows => {
                    return stream_to(connection, sender, &who, &statement.sql, |connection, on_item| {
                        who.check_growth(statement.properties)?;
                        connection.execute_stream(prepared, &values, on_item)
                    });
                }
                Some(prepared) => outcome(
                    &statement.sql,
                    statement.properties,
                    who.check_growth(statement.properties)
                        .and_then(|()| connection.execute(prepared, &values)),
                ),
                None => {
                    let ran = who
                        .check_growth(statement.properties)
                        .and_then(|()| connection.query(&statement.sql));
                    outcome(&statement.sql, statement.properties, ran)
                }
            };
            let failed = failure(&outcome);
            log_statement(&who, &statement.sql, started, outcome_rows(&outcome), failed);
            let _ = sender.blocking_send(Message::Outcome(outcome));
            failed
        })
        .await?;
        // with `max_rows`, pgwire keeps the rows in the portal and sends them a part at a time; the query streams on
        // behind them, waiting while the portal is suspended
        let mut responses = responses(&open, receiver, &format).await?;
        Ok(responses.pop().unwrap_or(Response::EmptyQuery))
    }
}

/// The session's parser, which needs the session: made once both exist.
pub fn with_parser(session: Session) -> Arc<Session> {
    let session = Arc::new(session);
    let parser = Arc::new(Parser {
        session: Arc::downgrade(&session),
    });
    let _ = session.parser.set(parser);
    session
}
