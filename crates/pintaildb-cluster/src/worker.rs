//! A worker: it registers with the coordinator, runs the fragments it is sent, and gives the frames they wrote to the
//! processes that read them.

use crate::io_error;
use crate::objects;
use crate::security::{Security, SecurityOptions};
use crate::service::{Answers, FrameStream, Peer, Service, reason};
use crate::stream::{WAIT_SLICE, pump, serve};
use crate::wire::{
    HEARTBEAT, Heartbeat, HeartbeatAnswer, LOOK, Look, Looked, Outcome, PING, REGISTER, RENEW, RUN, Register,
    Registered, Renew, Run, RunFragment, Seen, StreamTicket,
};
use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use pintaildb_common::file_system::ReadGrant;
use pintaildb_common::interrupt::{InterruptHandle, InterruptState};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::exchange::forced::forced_encoding;
use pintaildb_core::execution::exchange::workers::Worker;
use pintaildb_core::execution::exchange::{
    ExchangeId, ExchangeSpec, ExchangeTransport, FRAME_TARGET_BYTES, FrameEncoding, InMemoryTransport, is_echo,
};
use pintaildb_core::execution::file_system::{StatementFiles, with_file_system};
use pintaildb_core::execution::file_versions::SeenFiles;
use pintaildb_core::execution::profiler::PlanReport;
use pintaildb_database::{ClientContext, DatabaseInstance};
use pintaildb_httpfs::GrantedFiles;
use prost::Message;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tonic::{Code, Status};

/// How a worker runs.
#[derive(Clone)]
pub struct WorkerOptions {
    /// where the coordinator's cluster listens
    pub coordinator: SocketAddr,
    /// where the worker listens; port 0 takes a free one
    pub listen: SocketAddr,
    /// where the coordinator and the other workers call it, if that is not where it listens; with port 0, the port it
    /// listens on
    pub advertise: Option<SocketAddr>,
    /// the secret and the TLS of the cluster
    pub security: SecurityOptions,
    /// the most threads each fragment runs on
    pub threads: usize,
    /// what all the queries it runs may take together
    pub limits: WorkerLimits,
}

/// What a worker may take of its machine, for all the queries it runs together; what is not said is as in any database.
#[derive(Clone, Debug, Default)]
pub struct WorkerLimits {
    /// the memory its queries hold before they spill (`memory_limit`), as `4GB` or `50%` of the machine's
    pub memory_limit: Option<String>,
    /// where they spill to (`temp_directory`): by default `.tmp` in the working directory
    pub temp_directory: Option<PathBuf>,
    /// how much they may spill (`max_temp_directory_size`)
    pub max_temp_directory_size: Option<String>,
}

impl WorkerLimits {
    /// The statements that set them, for the worker's own database, and what each sets.
    fn settings(&self) -> impl Iterator<Item = (&'static str, String)> {
        let directory = self.temp_directory.as_ref().map(|path| path.display().to_string());
        [
            ("memory_limit", self.memory_limit.clone()),
            ("temp_directory", directory),
            ("max_temp_directory_size", self.max_temp_directory_size.clone()),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name, format!("SET GLOBAL {name} = '{}'", value?.replace('\'', "''")))))
    }
}

/// How long a stream waits for the run it asks for, which the coordinator may have sent to the reader first.
const RUN_ARRIVES: Duration = Duration::from_secs(10);

/// How long the worker waits before it calls a coordinator again that it could not reach.
const RETRY: Duration = Duration::from_millis(500);

/// Runs a worker until it fails: the coordinator refused it, say. A coordinator that cannot be reached is called
/// again until it can. `ready` is told where the worker listens, once it does.
pub fn run_worker(options: WorkerOptions, ready: impl FnOnce(SocketAddr)) -> Result<()> {
    let security = Security::read(&options.security)?;
    security.check_address(options.listen)?;
    security.check_address(options.coordinator)?;
    let called_at = options.advertise.unwrap_or(options.listen);
    if called_at.ip().is_unspecified() {
        return Err(Error::new(
            ErrorKind::InvalidConfiguration,
            format!("a worker that listens on {called_at} has to say at which address it is called"),
        ));
    }
    if called_at.ip().is_loopback() && !options.coordinator.ip().is_loopback() {
        // there it would be the coordinator's own machine
        return Err(Error::new(
            ErrorKind::InvalidConfiguration,
            format!(
                "the coordinator at {} may be on another machine, where {called_at} is not this worker: it has to \
                 listen at, or say, an address it can be called at from there",
                options.coordinator
            ),
        ));
    }
    // the worker's own database has no tables: it gives its fragments a file system, memory and a place to spill
    let database = DatabaseInstance::new();
    let mut session = ClientContext::new(Arc::clone(&database));
    // ICU's collations and time zones, which a coordinator's fragments may use
    session.query("LOAD icu")?;
    for (name, statement) in options.limits.settings() {
        session.query(&statement).map_err(|error| {
            Error::new(
                ErrorKind::InvalidConfiguration,
                format!("the worker's {name}: {}", error.message),
            )
        })?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // a thread for each stream it gives, and for each run: one that waited for another to end could wait for ever
        .max_blocking_threads(1 << 14)
        .build()
        .map_err(|error| io_error(format!("starting a worker: {error}")))?;
    // a connection is made within the runtime it runs on
    let within = runtime.enter();
    // the files of the TLS are looked at before anything waits for a connection
    Peer::new(&options.coordinator.to_string(), &security)
        .map_err(|status| Error::new(ErrorKind::InvalidConfiguration, status.message()))?;
    drop(within);
    let directory = std::env::current_dir().map_err(|error| io_error(format!("the working directory: {error}")))?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(options.listen)
            .await
            .map_err(|error| io_error(format!("listening on {}: {error}", options.listen)))?;
        let address = listener
            .local_addr()
            .map_err(|error| io_error(format!("listening on {}: {error}", options.listen)))?;
        let port = match called_at.port() {
            0 => address.port(),
            port => port,
        };
        let called_at = SocketAddr::new(called_at.ip(), port);
        let worker = Arc::new(database.fragment_worker(options.threads.max(1)));
        let memory = (worker.memory)();
        let register = Register {
            address: called_at.to_string(),
            build: worker.capabilities.build.clone(),
            directory: directory.to_string_lossy().into_owned(),
            threads: worker.threads as u64,
            memory: Some(memory.limit() as u64),
            spills: Some(memory.can_spill()),
        };
        let service = Service {
            answers: WorkerAnswers(Arc::new(Shared {
                worker,
                files: session.statement_files(),
                security: security.clone(),
                runs: Mutex::default(),
                arrived: tokio::sync::Notify::new(),
                peers: Mutex::default(),
            })),
            security: security.clone(),
        };
        ready(address);
        tokio::select! {
            served = service.serve(listener) => served.map_err(|error| io_error(format!("serving fragments: {}", reason(&error)))),
            refused = stay_registered(options.coordinator, &security, register) => Err(refused),
        }
    })
}

/// Registers the worker and keeps telling the coordinator that it is alive, until the coordinator refuses it.
async fn stay_registered(coordinator: SocketAddr, security: &Security, register: Register) -> Error {
    let peer = match Peer::new(&coordinator.to_string(), security) {
        Ok(peer) => peer,
        Err(status) => return io_error(status.message()),
    };
    let mut failed = String::new();
    loop {
        let every = match peer.act::<Registered>(REGISTER, &register).await {
            Ok(registered) => Duration::from_millis(registered.heartbeat_milliseconds.max(1)),
            Err(status) if matches!(status.code(), Code::Unauthenticated | Code::FailedPrecondition) => {
                return Error::new(
                    ErrorKind::Connection,
                    format!(
                        "the coordinator at {coordinator} refused this worker: {}",
                        status.message()
                    ),
                );
            }
            Err(status) => {
                let why = reason(&status);
                // said once for each reason, not with each try
                if why != failed {
                    tracing::warn!("could not register with the coordinator at {coordinator}, trying again: {why}");
                    failed = why;
                }
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        failed.clear();
        tracing::info!("registered with the coordinator at {coordinator}");
        let heartbeat = Heartbeat {
            address: register.address.clone(),
        };
        loop {
            tokio::time::sleep(every).await;
            match peer.act::<HeartbeatAnswer>(HEARTBEAT, &heartbeat).await {
                Ok(answer) if answer.known => {}
                _ => break,
            }
        }
    }
}

struct Shared {
    worker: Arc<Worker>,
    /// the files of a session of its own, which has default settings; the remote ones of a run are those it is granted
    files: StatementFiles,
    security: Security,
    /// the runs of this worker, by coordinator and run
    runs: Mutex<HashMap<(u64, u64), Arc<Running>>>,
    /// told of each run that arrives
    arrived: tokio::sync::Notify,
    /// the workers this one reads from, by address
    peers: Mutex<HashMap<String, Peer>>,
}

/// A run and the exchanges its fragments write.
struct Running {
    query: u64,
    /// the remote files its fragments may read
    granted: Arc<GrantedFiles>,
    /// the files its fragments opened
    seen: Arc<SeenFiles>,
    written: Arc<dyn ExchangeTransport>,
    outputs: Vec<(ExchangeId, ExchangeSpec)>,
    interrupt: InterruptHandle,
    /// the partitions of the outputs that were not all taken yet
    untaken: Mutex<usize>,
    taken: Condvar,
    /// the first error, or the first that is not only the echo of another
    error: Mutex<Option<Error>>,
}

impl Running {
    fn state(&self) -> InterruptState {
        InterruptState {
            handle: Some(self.interrupt.clone()),
            ..Default::default()
        }
    }

    /// Notes that a fragment failed, and stops the others.
    fn fail(&self, error: Error) {
        let message = error.message.clone();
        {
            let mut first = self.error.lock();
            // once one failed, the others are interrupted
            let better = first.as_ref().is_some_and(is_echo) && !is_echo(&error) && error.kind != ErrorKind::Interrupt;
            if first.is_none() || better {
                *first = Some(error);
            }
        }
        self.stop(&message);
    }

    fn stop(&self, message: &str) {
        for (id, _) in &self.outputs {
            self.written.fail(*id, message);
        }
        self.interrupt.interrupt();
        self.taken.notify_all();
    }
}

/// Ends a run when its request is answered, or given up by the coordinator.
struct Ends {
    shared: Arc<Shared>,
    key: (u64, u64),
    running: Arc<Running>,
}

impl Drop for Ends {
    fn drop(&mut self) {
        self.running.stop("the query was given up");
        for (id, _) in &self.running.outputs {
            self.running.written.close(*id);
        }
        self.shared.runs.lock().remove(&self.key);
    }
}

struct WorkerAnswers(Arc<Shared>);

#[tonic::async_trait]
impl Answers for WorkerAnswers {
    async fn act(&self, kind: &str, body: Bytes) -> std::result::Result<Vec<u8>, Status> {
        if kind == PING {
            return Ok(Vec::new());
        }
        if kind == LOOK {
            let look =
                Look::decode(body).map_err(|error| Status::invalid_argument(format!("an unreadable look: {error}")))?;
            let shared = Arc::clone(&self.0);
            let files = tokio::task::spawn_blocking(move || {
                let paths: Vec<String> = look.grants.iter().map(|grant| grant.path.clone()).collect();
                let granted = GrantedFiles::new(look.grants.into_iter().map(ReadGrant::from));
                let found = paths
                    .iter()
                    .map(|path| match granted.look(path, &*shared.files.opener) {
                        Ok(seen) => Seen::from(seen),
                        Err(error) => Seen {
                            error: format!("{:?}", error.kind),
                            ..Seen::default()
                        },
                    });
                found.collect()
            })
            .await
            .map_err(|_| Status::internal("a worker's look at files panicked"))?;
            return Ok(Looked { files }.encode_to_vec());
        }
        if kind == RENEW {
            let renew = Renew::decode(body)
                .map_err(|error| Status::invalid_argument(format!("an unreadable renewal: {error}")))?;
            let running = self.0.runs.lock().get(&(renew.coordinator, renew.run)).cloned();
            let running = running.ok_or_else(|| Status::not_found("the worker has no such run"))?;
            running.granted.grant(renew.grants.into_iter().map(ReadGrant::from));
            return Ok(Vec::new());
        }
        if kind != RUN {
            return Err(Status::unimplemented(format!("a worker has no action {kind}")));
        }
        let run = Run::decode(body).map_err(|error| Status::invalid_argument(format!("an unreadable run: {error}")))?;
        let key = (run.coordinator, run.run);
        let running = Arc::new(
            self.0
                .open(&run)
                .map_err(|error| Status::invalid_argument(error.message))?,
        );
        {
            let mut runs = self.0.runs.lock();
            if runs.contains_key(&key) {
                return Err(Status::already_exists("the run was sent twice"));
            }
            runs.insert(key, Arc::clone(&running));
        }
        let ends = Ends {
            shared: Arc::clone(&self.0),
            key,
            running: Arc::clone(&running),
        };
        self.0.arrived.notify_waiters();
        let shared = Arc::clone(&self.0);
        let seen = Arc::clone(&running.seen);
        let result = tokio::task::spawn_blocking(move || shared.run(&running, run))
            .await
            .unwrap_or_else(|_| Err(Error::new(ErrorKind::Internal, "a worker's run panicked")));
        drop(ends);
        Ok(Outcome::of(result.map(|reports| (reports, seen.files()))).encode_to_vec())
    }

    async fn frames(&self, ticket: Bytes) -> std::result::Result<FrameStream, Status> {
        let ticket = StreamTicket::decode(ticket)
            .map_err(|error| Status::invalid_argument(format!("an unreadable ticket: {error}")))?;
        let running = tokio::time::timeout(RUN_ARRIVES, self.0.arrival((ticket.coordinator, ticket.run)))
            .await
            .map_err(|_| Status::not_found("the run of the frames asked for never arrived"))?;
        let id = ExchangeId {
            query: running.query,
            exchange: ticket.exchange,
        };
        let known = running
            .outputs
            .iter()
            .any(|(output, spec)| *output == id && ticket.partition < spec.partitions as u64);
        if !known {
            return Err(Status::not_found("the run does not write the partition asked for"));
        }
        let written = Arc::clone(&running.written);
        Ok(serve(written, id, ticket.partition as usize, move || {
            let mut untaken = running.untaken.lock();
            *untaken = untaken.saturating_sub(1);
            running.taken.notify_all();
        }))
    }
}

impl Shared {
    /// Opens the exchanges that `run` writes.
    fn open(&self, run: &Run) -> Result<Running> {
        let written: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::encoded(FrameEncoding {
            target_bytes: FRAME_TARGET_BYTES,
            ..forced_encoding()
        }));
        let outputs: Vec<(ExchangeId, ExchangeSpec)> = run
            .outputs
            .iter()
            .map(|output| {
                let id = ExchangeId {
                    query: run.query,
                    exchange: output.exchange,
                };
                let spec = ExchangeSpec {
                    partitions: output.partitions as usize,
                    producers: output.producers as usize,
                    byte_cap: output.byte_cap as usize,
                };
                (id, spec)
            })
            .collect();
        for (id, spec) in &outputs {
            written.open(*id, *spec)?;
        }
        Ok(Running {
            query: run.query,
            granted: Arc::new(GrantedFiles::new(run.grants.iter().cloned().map(ReadGrant::from))),
            seen: Arc::default(),
            written,
            untaken: Mutex::new(outputs.iter().map(|(_, spec)| spec.partitions).sum()),
            outputs,
            interrupt: InterruptHandle::new(),
            taken: Condvar::new(),
            error: Mutex::new(None),
        })
    }

    /// The run `key`, once it is here.
    async fn arrival(&self, key: (u64, u64)) -> Arc<Running> {
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            // told of what arrives from here on, also before it is waited for
            arrived.as_mut().enable();
            if let Some(running) = self.runs.lock().get(&key) {
                return Arc::clone(running);
            }
            arrived.await;
        }
    }

    fn peer(&self, address: &str) -> Result<Peer> {
        let mut peers = self.peers.lock();
        if let Some(peer) = peers.get(address) {
            return Ok(peer.clone());
        }
        let peer = Peer::new(address, &self.security).map_err(|status| io_error(status.message()))?;
        peers.insert(address.to_string(), peer.clone());
        Ok(peer)
    }

    /// Runs the fragments of `run` at once, and waits until what they wrote was taken.
    /// Of a profiled run, it says what each did, by its number.
    fn run(&self, running: &Arc<Running>, run: Run) -> Result<Vec<(u64, PlanReport)>> {
        let runtime = tokio::runtime::Handle::current();
        let reports = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for fragment in &run.fragments {
                let (run, runtime, reports) = (&run, &runtime, &reports);
                scope.spawn(move || {
                    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.run_fragment(running, run, fragment, runtime)
                    }));
                    match ran {
                        Ok(Ok(report)) => reports.lock().extend(report.map(|report| (fragment.number, report))),
                        Ok(Err(error)) => running.fail(error),
                        Err(_) => running.fail(Error::new(ErrorKind::Internal, "a query fragment panicked")),
                    }
                });
            }
        });
        if let Some(error) = running.error.lock().take() {
            return Err(error);
        }
        let mut untaken = running.untaken.lock();
        while *untaken > 0 {
            if running.interrupt.is_interrupted() {
                return Err(Error::new(ErrorKind::Interrupt, "Interrupted!"));
            }
            running.taken.wait_for(&mut untaken, WAIT_SLICE);
        }
        Ok(reports.into_inner())
    }

    /// Runs one fragment, with the exchanges it reads taken from the workers that write them.
    fn run_fragment(
        &self,
        running: &Arc<Running>,
        run: &Run,
        fragment: &RunFragment,
        runtime: &tokio::runtime::Handle,
    ) -> Result<Option<PlanReport>> {
        // the streams end with the fragment, however it ends
        struct Streams(Vec<tokio::task::JoinHandle<Result<()>>>);
        impl Drop for Streams {
            fn drop(&mut self) {
                for stream in &self.0 {
                    stream.abort();
                }
            }
        }
        // a connection is made within the runtime it runs on
        let _within = runtime.enter();
        let read: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
        let mut streams = Streams(Vec::new());
        for input in &fragment.inputs {
            let id = ExchangeId {
                query: run.query,
                exchange: input.exchange,
            };
            let spec = ExchangeSpec {
                partitions: input.partitions as usize,
                producers: input.writers.len(),
                byte_cap: input.byte_cap as usize,
            };
            read.open(id, spec)?;
            for writer in &input.writers {
                let ticket = StreamTicket {
                    coordinator: run.coordinator,
                    run: run.run,
                    exchange: input.exchange,
                    partition: input.partition,
                };
                let partition = input.partition as usize;
                let broken = {
                    let (running, writer) = (Arc::clone(running), writer.clone());
                    move |why: &str| {
                        running.fail(Error::new(
                            ErrorKind::Connection,
                            format!("a worker could not read from the worker at {writer}: {why}"),
                        ));
                    }
                };
                let stream = pump(self.peer(writer)?, ticket, Arc::clone(&read), id, partition, 1, broken);
                streams.0.push(runtime.spawn(stream));
            }
        }
        let files = objects::granted_files(
            self.files.clone(),
            Arc::clone(&running.granted),
            Arc::clone(&running.seen),
        )?;
        with_file_system(Some(files), || {
            self.worker.run_envelope(
                &fragment.envelope,
                &read,
                &running.written,
                running.state(),
                run.profiled,
            )
        })
    }
}
