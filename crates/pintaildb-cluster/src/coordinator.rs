//! The coordinator's side of a cluster: the workers that registered, and the runs it sends them.

use crate::io_error;
use crate::security::{Security, SecurityOptions};
use crate::service::{Answers, FrameStream, Peer, Service, is_gone, reason};
use crate::stream::{WAIT_SLICE, pump};
use crate::wire::{
    HEARTBEAT, Heartbeat, HeartbeatAnswer, Input, Outcome, Output, PING, REGISTER, RUN, Register, Registered, Run,
    RunFragment, StreamTicket,
};
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use parking_lot::{Condvar, Mutex};
use pintaildb_common::file_system::{has_glob, is_remote};
use pintaildb_common::interrupt::{self, InterruptState};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::exchange::workers::{Work, Workers};
use pintaildb_core::execution::exchange::{ExchangeId, ExchangeTransport, InMemoryTransport, is_echo};
use pintaildb_core::planner::envelope::{build_id, scanned_paths};
use pintaildb_core::planner::logical::LogicalOperator;
use prost::Message;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tonic::Status;

/// How often the coordinator hears from each worker, and after how long without a word it gives one up.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
const GIVEN_UP_AFTER: Duration = Duration::from_secs(5);

/// Why a part of a run failed.
struct Failed {
    error: Error,
    /// whether another part most likely failed first, and says more
    cause_follows: bool,
}

impl Failed {
    fn itself(error: Error) -> Self {
        Self {
            error,
            cause_follows: false,
        }
    }

    fn of_another(error: Error) -> Self {
        Self {
            error,
            cause_follows: true,
        }
    }
}

/// How long a failure that only repeats another worker's waits for that one to say why.
const CAUSE_ARRIVES: Duration = Duration::from_secs(5);

/// The workers that registered with this process, which the fragments of its queries run on: a connection is given
/// them with `Connection::set_workers`. Copy `i` of each fragment runs on worker `i` modulo their number. They are
/// processes of their own, so they run only cuts that read no tables, and no files but those they see as this process
/// does: regular files on this machine, for now, by an absolute path or from the same working directory. Once a worker
/// that is called at another address than a loopback one has registered, it may be on another machine, so no cut that
/// reads files goes to the workers.
#[derive(Debug)]
pub struct Cluster {
    /// none once the cluster is dropped
    runtime: Option<tokio::runtime::Runtime>,
    members: Arc<Members>,
    address: SocketAddr,
    directory: PathBuf,
    /// tells this coordinator's runs from those of another, or of the one before it at the same address
    coordinator: u64,
    next_run: AtomicU64,
    sent: AtomicUsize,
    /// the gathers, which this process reads
    transport: Arc<InMemoryTransport>,
}

#[derive(Debug, Default)]
struct Members {
    workers: Mutex<BTreeMap<String, Member>>,
    /// told of each worker that registers
    registered: Condvar,
}

#[derive(Debug, Clone)]
struct Member {
    peer: Peer,
    /// whether it surely runs on this machine: it is called at a loopback address
    here: bool,
    directory: PathBuf,
    heard: Instant,
}

impl Members {
    /// The workers heard of lately, by their addresses.
    fn alive(&self) -> BTreeMap<String, Member> {
        let mut workers = self.workers.lock();
        workers.retain(|address, member| {
            let alive = member.heard.elapsed() < GIVEN_UP_AFTER;
            if !alive {
                tracing::warn!("the worker at {address} was not heard of for {GIVEN_UP_AFTER:?}: given up");
            }
            alive
        });
        workers.clone()
    }
}

impl Cluster {
    /// A cluster without workers yet, which register at `listen` (port 0 takes a free one) with the
    /// secret and the TLS of `security`.
    pub fn listen(listen: SocketAddr, security: &SecurityOptions) -> Result<Arc<Self>> {
        let security = Security::read(security)?;
        security.check_address(listen)?;
        if let Some(tls) = security.server() {
            // a listener that failed later would only be missed
            tonic::transport::Server::builder().tls_config(tls).map_err(|error| {
                Error::new(
                    ErrorKind::InvalidConfiguration,
                    format!("the cluster's TLS: {}", reason(&error)),
                )
            })?;
        }
        let directory = std::env::current_dir().map_err(|error| io_error(format!("the working directory: {error}")))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("pintaildb-cluster")
            .enable_all()
            .build()
            .map_err(|error| io_error(format!("starting a cluster: {error}")))?;
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind(listen))
            .map_err(|error| io_error(format!("listening on {listen}: {error}")))?;
        let address = listener
            .local_addr()
            .map_err(|error| io_error(format!("listening on {listen}: {error}")))?;
        let members = Arc::new(Members::default());
        let service = Service {
            answers: CoordinatorAnswers {
                members: Arc::clone(&members),
                security: security.clone(),
            },
            security,
        };
        runtime.spawn(async move {
            if let Err(error) = service.serve(listener).await {
                tracing::error!("the cluster's listener stopped: {}", reason(&error));
            }
        });
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        Ok(Arc::new(Self {
            runtime: Some(runtime),
            members,
            address,
            directory,
            coordinator: started ^ (u64::from(std::process::id()) << 32),
            next_run: AtomicU64::new(0),
            sent: AtomicUsize::new(0),
            transport: Arc::new(InMemoryTransport::new()),
        }))
    }

    /// Where the workers register.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// How many workers it has.
    pub fn worker_count(&self) -> usize {
        self.members.alive().len()
    }

    /// Waits until it has `count` workers, or `timeout` has passed; whether it has them.
    pub fn wait_for_workers(&self, count: usize, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        loop {
            if self.worker_count() >= count {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            let mut workers = self.members.workers.lock();
            self.members
                .registered
                .wait_for(&mut workers, Duration::from_millis(20));
        }
    }

    /// How many fragments it sent to workers.
    pub fn fragments_sent(&self) -> usize {
        self.sent.load(Ordering::Relaxed)
    }

    /// Whether each of `members` sees every file of `paths` as this process does.
    fn all_see<'a>(&self, members: &BTreeMap<String, Member>, mut paths: impl Iterator<Item = &'a String>) -> bool {
        let here = members.values().all(|member| member.here);
        let same_directory = members.values().all(|member| member.directory == self.directory);
        paths.all(|path| here && seen_by_workers(path, same_directory))
    }

    /// The share of `work` of each worker of `members`, by address.
    fn shares(&self, work: &Work, members: &BTreeMap<String, Member>) -> Result<BTreeMap<String, Run>> {
        let addresses: Vec<&String> = members.keys().collect();
        let place = |copy: usize| addresses[copy % addresses.len()];
        let spec = |exchange: u32| {
            work.spec(exchange)
                .ok_or_else(|| Error::new(ErrorKind::Internal, format!("a fragment of no exchange {exchange}")))
        };
        // how many fragments of each worker write each exchange
        let mut writers: BTreeMap<u32, BTreeMap<&String, usize>> = BTreeMap::new();
        for fragment in &work.fragments {
            *writers
                .entry(fragment.writes)
                .or_default()
                .entry(place(fragment.copy))
                .or_default() += 1;
        }
        let run = self.next_run.fetch_add(1, Ordering::Relaxed);
        let mut shares: BTreeMap<String, Run> = BTreeMap::new();
        let empty = || Run {
            coordinator: self.coordinator,
            run,
            query: work.query,
            fragments: Vec::new(),
            outputs: Vec::new(),
        };
        for (&exchange, by_worker) in &writers {
            let spec = spec(exchange)?;
            for (&address, &producers) in by_worker {
                shares
                    .entry(address.clone())
                    .or_insert_with(empty)
                    .outputs
                    .push(Output {
                        exchange,
                        partitions: spec.partitions as u64,
                        producers: producers as u64,
                        byte_cap: spec.byte_cap as u64,
                    });
            }
        }
        for fragment in &work.fragments {
            let inputs = fragment.reads.iter().map(|&(exchange, partition)| {
                let spec = spec(exchange)?;
                let writers = writers.get(&exchange).ok_or_else(|| {
                    Error::new(ErrorKind::Internal, format!("no fragment writes exchange {exchange}"))
                })?;
                Ok(Input {
                    exchange,
                    partition: partition as u64,
                    partitions: spec.partitions as u64,
                    byte_cap: spec.byte_cap as u64,
                    writers: writers.keys().map(|address| (*address).clone()).collect(),
                })
            });
            let inputs = inputs.collect::<Result<Vec<_>>>()?;
            shares
                .get_mut(place(fragment.copy))
                .expect("a worker of a fragment writes its exchange")
                .fragments
                .push(RunFragment {
                    envelope: fragment.bytes.clone(),
                    inputs,
                });
        }
        Ok(shares)
    }

    /// Sends each worker its share, reads the gather, and waits until every share has ended. Returning before that
    /// drops the requests, which stops the workers.
    async fn run_shares(
        &self,
        work: &Work,
        members: &BTreeMap<String, Member>,
        shares: BTreeMap<String, Run>,
        interrupt: &InterruptState,
    ) -> Result<()> {
        let gather = ExchangeId {
            query: work.query,
            exchange: work.gather,
        };
        let transport: Arc<dyn ExchangeTransport> = Arc::<InMemoryTransport>::clone(&self.transport);
        let mut parts: FuturesUnordered<BoxFuture<'_, std::result::Result<(), Failed>>> = FuturesUnordered::new();
        for (address, share) in shares {
            let peer = members[&address].peer.clone();
            if let Some(output) = share.outputs.iter().find(|output| output.exchange == work.gather) {
                let ticket = StreamTicket {
                    coordinator: share.coordinator,
                    run: share.run,
                    exchange: work.gather,
                    partition: 0,
                };
                let producers = output.producers as usize;
                let frames = pump(
                    peer.clone(),
                    ticket,
                    Arc::clone(&transport),
                    gather,
                    0,
                    producers,
                    |_| {},
                );
                // the request of the run ends with the reason
                parts.push(Box::pin(async move { frames.await.map_err(Failed::of_another) }));
            }
            parts.push(Box::pin(async move {
                match peer.act::<Outcome>(RUN, &share).await {
                    Ok(outcome) => outcome.into_result().map_err(|error| {
                        // a worker that could not read from another says less than what became of that one
                        if is_echo(&error) || error.kind == ErrorKind::Connection {
                            Failed::of_another(error)
                        } else {
                            Failed::itself(error)
                        }
                    }),
                    Err(status) => {
                        if is_gone(&status) {
                            self.members.workers.lock().remove(&address);
                        }
                        Err(Failed::itself(Error::new(
                            ErrorKind::Connection,
                            format!("the worker at {address} failed: {}", reason(&status)),
                        )))
                    }
                }
            }));
        }
        let mut tick = tokio::time::interval(WAIT_SLICE);
        // an error that only repeats another, and since when its cause is waited for
        let mut echo: Option<(Error, Instant)> = None;
        loop {
            tokio::select! {
                part = parts.next() => match part {
                    None => return echo.map_or(Ok(()), |(error, _)| Err(error)),
                    Some(Ok(())) => {}
                    Some(Err(Failed { error, cause_follows: false })) => return Err(error),
                    Some(Err(Failed { error, .. })) => match &mut echo {
                        None => echo = Some((error, Instant::now())),
                        Some((first, _)) => {
                            if is_echo(first) && !is_echo(&error) {
                                *first = error;
                            }
                        }
                    },
                },
                _ = tick.tick() => {
                    interrupt::with_state(interrupt.clone(), interrupt::check)?;
                    if let Some((error, _)) = echo.take_if(|(_, since)| since.elapsed() > CAUSE_ARRIVES) {
                        return Err(error);
                    }
                    // whoever reads the gather gave up
                    if echo.is_none() {
                        transport.fetch(gather, 0, u64::MAX)?;
                    }
                }
            }
        }
    }
}

impl Workers for Cluster {
    fn transport(&self) -> Arc<dyn ExchangeTransport> {
        Arc::<InMemoryTransport>::clone(&self.transport)
    }

    fn can_run(&self, plan: &LogicalOperator) -> bool {
        if !pintaildb_core::planner::fragment::tables(plan).is_empty() {
            return false;
        }
        let members = self.members.alive();
        !members.is_empty() && self.all_see(&members, scanned_paths(plan).iter())
    }

    fn run(&self, work: &Work, interrupt: InterruptState) -> Result<()> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("a cluster has a runtime until it is dropped");
        let members = self.members.alive();
        let result = if members.is_empty() {
            Err(Error::new(ErrorKind::Connection, "the cluster has no workers left"))
        } else if !self.all_see(&members, work.fragments.iter().flat_map(|fragment| &fragment.files)) {
            // one came since the query was planned; elsewhere, the same path may be another file
            Err(Error::new(
                ErrorKind::Connection,
                "a worker that does not see the files of the query joined the cluster as it started: run it again",
            ))
        } else {
            self.sent.fetch_add(work.fragments.len(), Ordering::Relaxed);
            self.shares(work, &members)
                .and_then(|shares| runtime.block_on(self.run_shares(work, &members, shares, &interrupt)))
        };
        if let Err(error) = &result {
            for (id, _) in &work.exchanges {
                self.transport.fail(*id, &error.message);
            }
        }
        result
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // also where this is dropped on a thread of another runtime, which must not wait
            runtime.shutdown_background();
        }
    }
}

/// Whether workers on this machine see `path` as this process does: a file of its file system, not one of a service,
/// whose credentials they don't have, nor a pipe or a device, which gives its bytes only once.
fn seen_by_workers(path: &str, same_directory: bool) -> bool {
    !is_remote(path)
        && (same_directory || Path::new(path).is_absolute())
        && (has_glob(path) || std::fs::metadata(path).is_ok_and(|file| file.is_file()))
}

struct CoordinatorAnswers {
    members: Arc<Members>,
    security: Security,
}

#[tonic::async_trait]
impl Answers for CoordinatorAnswers {
    async fn act(&self, kind: &str, body: Bytes) -> std::result::Result<Vec<u8>, Status> {
        let unreadable = |error| Status::invalid_argument(format!("an unreadable message: {error}"));
        match kind {
            REGISTER => {
                let register = Register::decode(body).map_err(unreadable)?;
                self.register(register).await.map(|answer| answer.encode_to_vec())
            }
            HEARTBEAT => {
                let heartbeat = Heartbeat::decode(body).map_err(unreadable)?;
                let mut workers = self.members.workers.lock();
                let member = workers.get_mut(&heartbeat.address);
                let known = member.is_some();
                if let Some(member) = member {
                    member.heard = Instant::now();
                }
                Ok(HeartbeatAnswer { known }.encode_to_vec())
            }
            _ => Err(Status::unimplemented(format!("a coordinator has no action {kind}"))),
        }
    }

    async fn frames(&self, _: Bytes) -> std::result::Result<FrameStream, Status> {
        Err(Status::unimplemented("a coordinator gives no frames"))
    }
}

impl CoordinatorAnswers {
    async fn register(&self, register: Register) -> std::result::Result<Registered, Status> {
        if register.build != build_id() {
            return Err(Status::failed_precondition(format!(
                "its build is {}, and the coordinator's is {}",
                register.build,
                build_id()
            )));
        }
        let address: SocketAddr = register
            .address
            .parse()
            .map_err(|_| Status::failed_precondition(format!("{} is not an address", register.address)))?;
        self.security
            .check_address(address)
            .map_err(|error| Status::failed_precondition(error.message))?;
        let peer = Peer::new(&register.address, &self.security)?;
        // a worker that can call, but cannot be called (behind a firewall, say), would fail every query
        peer.act::<()>(PING, &()).await.map_err(|status| {
            Status::unavailable(format!(
                "the coordinator cannot call the worker at {address}: {}",
                reason(&status)
            ))
        })?;
        let member = Member {
            peer,
            here: address.ip().is_loopback(),
            directory: register.directory.into(),
            heard: Instant::now(),
        };
        tracing::info!("a worker registered: {address}, {} threads", register.threads);
        self.members.workers.lock().insert(register.address, member);
        self.members.registered.notify_all();
        Ok(Registered {
            heartbeat_milliseconds: HEARTBEAT_EVERY.as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_without_tls_takes_only_a_loopback_address() {
        let security = SecurityOptions {
            secret: "0123456789abcdef".to_string(),
            tls: None,
        };
        assert!(Cluster::listen("0.0.0.0:0".parse().unwrap(), &security).is_err());
        let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &security).unwrap();
        assert_eq!(cluster.worker_count(), 0);
        assert!(!cluster.wait_for_workers(1, Duration::from_millis(1)));
    }

    #[test]
    fn workers_see_regular_files_only() {
        let here = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        assert!(seen_by_workers(here, false));
        assert!(seen_by_workers("Cargo.toml", true));
        assert!(!seen_by_workers("Cargo.toml", false));
        assert!(!seen_by_workers("s3://bucket/a.parquet", true));
        assert!(!seen_by_workers("/dev/null", true));
        assert!(!seen_by_workers("/no/such/file.parquet", true));
    }
}
