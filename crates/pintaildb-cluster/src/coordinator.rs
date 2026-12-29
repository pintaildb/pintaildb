//! The coordinator's side of a cluster: the workers that registered, and the runs it sends them.

use crate::io_error;
use crate::objects;
use crate::security::{Security, SecurityOptions};
use crate::service::{Answers, FrameStream, Peer, Service, is_gone, reason};
use crate::stream::{WAIT_SLICE, pump};
use crate::wire::{
    Grant, HEARTBEAT, Heartbeat, HeartbeatAnswer, Input, LOOK, Look, Looked, Outcome, Output, PING, REGISTER, RENEW,
    RUN, Register, Registered, Renew, Run, RunFragment, Seen, StreamTicket,
};
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use parking_lot::{Condvar, Mutex};
use pintaildb_common::file_system::{ReadGrant, has_glob, is_remote};
use pintaildb_common::interrupt::{self, InterruptState};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::exchange::workers::{Ran, Reports, Work, Workers};
use pintaildb_core::execution::exchange::{ExchangeId, ExchangeTransport, InMemoryTransport, is_echo};
use pintaildb_core::execution::file_system::{StatementFiles, current_file_system, with_file_system};
use pintaildb_core::execution::file_versions::{self, SeenFiles, SeenVersion};
use pintaildb_core::optimizer::distribute_cost::ClusterProfile;
use pintaildb_core::planner::envelope::{build_id, find_files, scanned_paths};
use pintaildb_core::planner::logical::LogicalOperator;
use prost::Message;
use std::collections::{BTreeMap, BTreeSet, HashMap};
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

/// How long a look at remote files may take, and how long what it found holds: that a worker sees them as this process
/// does, and that it doesn't.
const LOOK_ENDS: Duration = Duration::from_secs(10);
const SAME_HOLDS: Duration = Duration::from_secs(30);
const OTHER_HOLDS: Duration = Duration::from_secs(5);

/// How long a failure that only repeats another worker's waits for that one to say why.
const CAUSE_ARRIVES: Duration = Duration::from_secs(5);

/// The workers that registered with this process, which the fragments of its queries run on: a connection is given
/// them with `Connection::set_workers`. Copy `i` of each fragment runs on worker `i` modulo their number. They are
/// processes of their own, so they run only cuts that read no tables, and no files but those they see as this process
/// does:
///
/// - Files of object stores (S3 and what speaks it) and web servers. The workers have no credentials: with a query
///   goes, for each file, a URL signed with those of its session, which is good for that file and some minutes, and is
///   renewed while the query runs. A query whose session cannot give such rights (Azure, bearer tokens, a key of the
///   client's own, a proxy) runs here, and so does one that reads a server a worker does not find as this process does.
/// - Regular files on this machine, by an absolute path or from the same working directory, as long as every worker is
///   called at a loopback address: another may be on another machine.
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
    /// how long workers may read what they are granted, in seconds
    granted_for: AtomicU64,
    /// what the cost model plans with ([`Cluster::set_profile`])
    profile: Mutex<Option<ClusterProfile>>,
    /// the gathers, which this process reads
    transport: Arc<InMemoryTransport>,
}

#[derive(Debug, Default)]
struct Members {
    workers: Mutex<BTreeMap<String, Member>>,
    /// told of each worker that registers
    registered: Condvar,
    /// what the workers were last found to see of remote files, by address and server
    looked: Mutex<HashMap<(String, String), LastLook>>,
}

#[derive(Debug, Clone)]
struct LastLook {
    /// whether the worker saw the same as this process
    same: bool,
    at: Instant,
}

impl LastLook {
    fn holds(&self) -> bool {
        self.at.elapsed() < if self.same { SAME_HOLDS } else { OTHER_HOLDS }
    }
}

#[derive(Debug, Clone)]
struct Member {
    peer: Peer,
    /// whether it surely runs on this machine: it is called at a loopback address
    here: bool,
    directory: PathBuf,
    threads: usize,
    /// its memory limit, if it said one, and whether it can spill what is beyond it
    memory: Option<u64>,
    spills: bool,
    heard: Instant,
}

/// The memory limit to plan with for workers that said `limits`: the least, as they get shares of about the same size
/// and the one with the least is the first to spill. One that said none is taken to have `unknown`.
fn least_memory(limits: impl Iterator<Item = Option<u64>>, unknown: f64) -> f64 {
    limits
        .map(|limit| limit.map_or(unknown, |bytes| bytes as f64))
        .fold(f64::INFINITY, f64::min)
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
        let failed = |error: std::io::Error| io_error(format!("listening on {listen}: {error}"));
        // not bound by a task of the runtime: this may be called on a thread of another, which must not wait for one
        let listener = std::net::TcpListener::bind(listen).map_err(failed)?;
        listener.set_nonblocking(true).map_err(failed)?;
        let address = listener.local_addr().map_err(failed)?;
        let listener = {
            let _runtime = runtime.enter();
            tokio::net::TcpListener::from_std(listener).map_err(failed)?
        };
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
            granted_for: AtomicU64::new(objects::GRANTED_FOR.as_secs()),
            profile: Mutex::new(None),
            transport: Arc::new(InMemoryTransport::new()),
        }))
    }

    /// Lets the cost model send queries to the workers, with `profile` for what each is like and how long a query
    /// should take; its `nodes`, `threads` and memory limits are those of the workers there are, and of this process,
    /// when a query is planned. Without a profile, as at first, only the test modes of the distributed planner send them any.
    pub fn set_profile(&self, profile: Option<ClusterProfile>) {
        *self.profile.lock() = profile;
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

    /// The rights of this thread's statement to read the remote files of `paths`, for workers; none where it has no
    /// such files, and None where it can't pass them on to `members`. Each server's files are looked at.
    fn grants(&self, members: &BTreeMap<String, Member>, paths: &[String]) -> Result<Option<Vec<ReadGrant>>> {
        if paths.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let here = members.values().all(|member| member.here);
        let grants = objects::grants(paths, self.granted_for(), true)?;
        Ok(grants.filter(|grants| here || !grants.iter().any(|grant| objects::of_this_machine(&grant.get))))
    }

    fn granted_for(&self) -> Duration {
        Duration::from_secs(self.granted_for.load(Ordering::Relaxed))
    }

    /// Sets how long the rights to read remote files that workers are given are good for, in seconds (15 minutes):
    /// for tests of their renewal, which comes after a third of it.
    #[doc(hidden)]
    pub fn set_granted_seconds(&self, seconds: u64) {
        self.granted_for.store(seconds.max(1), Ordering::Relaxed);
    }

    /// Whether each of `members` finds the files of `grants` as this process does, by one of each server that this
    /// process looked at, which those that did not lately are asked to open.
    fn all_see_remote(&self, members: &BTreeMap<String, Member>, grants: &[ReadGrant]) -> bool {
        let mut samples: BTreeMap<&str, (&ReadGrant, Seen)> = BTreeMap::new();
        for grant in grants {
            if let Some(seen) = &grant.seen {
                samples
                    .entry(objects::server(&grant.get))
                    .or_insert_with(|| (grant, seen.clone().into()));
            }
        }
        let key = |address: &String, server: &str| (address.clone(), server.to_string());
        let asked: Vec<(String, Peer)> = {
            let looked = self.members.looked.lock();
            let knows = |address: &String, server: &str| looked.get(&key(address, server)).is_some_and(LastLook::holds);
            let asked = members
                .iter()
                .filter(|(address, _)| !samples.keys().all(|server| knows(address, server)));
            asked
                .map(|(address, member)| (address.clone(), member.peer.clone()))
                .collect()
        };
        if !asked.is_empty() {
            let look = Look {
                grants: samples.values().map(|(grant, _)| (*grant).into()).collect(),
            };
            // asked on the cluster's runtime, waited for on this thread, which may belong to another runtime
            let (sender, receiver) = std::sync::mpsc::channel();
            let runtime = self
                .runtime
                .as_ref()
                .expect("a cluster has a runtime until it is dropped");
            for (address, peer) in asked {
                let (look, sender) = (look.clone(), sender.clone());
                runtime.spawn(async move {
                    let answer = tokio::time::timeout(LOOK_ENDS, peer.act::<Looked>(LOOK, &look)).await;
                    let _ = sender.send((address, answer));
                });
            }
            drop(sender);
            for (address, answer) in receiver {
                let files = match answer {
                    Ok(Ok(answer)) if answer.files.len() == samples.len() => answer.files,
                    _ => {
                        tracing::warn!("the worker at {address} did not say what it sees of remote files");
                        return false;
                    }
                };
                let mut looked = self.members.looked.lock();
                looked.retain(|_, last| last.at.elapsed() < SAME_HOLDS * 10);
                for ((server, (_, seen)), there) in samples.iter().zip(files) {
                    let same = objects::same(seen, &there);
                    if !same {
                        // not the file, nor an error that may quote a URL: that is a right to read it
                        let why = if there.error.is_empty() {
                            "finds another version of a file"
                        } else {
                            "cannot open a file"
                        };
                        tracing::warn!("the worker at {address} {why} of {server}: queries that read it run here");
                    }
                    let last = LastLook {
                        same,
                        at: Instant::now(),
                    };
                    looked.insert(key(&address, server), last);
                }
            }
        }
        self.all_saw(members, grants)
    }

    /// Whether each of `members` was found to see the files of the servers of `grants` as this process does.
    fn all_saw(&self, members: &BTreeMap<String, Member>, grants: &[ReadGrant]) -> bool {
        members.keys().all(|address| self.saw(address, grants))
    }

    fn saw(&self, address: &str, grants: &[ReadGrant]) -> bool {
        let servers: BTreeSet<&str> = grants.iter().map(|grant| objects::server(&grant.get)).collect();
        let looked = self.members.looked.lock();
        servers.iter().all(|server| {
            looked
                .get(&(address.to_string(), server.to_string()))
                .is_some_and(|last| last.same)
        })
    }

    /// Whether each of `members` sees every file of `paths` that is not remote as this process does.
    fn all_see<'a>(&self, members: &BTreeMap<String, Member>, paths: impl Iterator<Item = &'a String> + Clone) -> bool {
        members.values().all(|member| self.sees(member, paths.clone()))
    }

    fn sees<'a>(&self, member: &Member, paths: impl Iterator<Item = &'a String>) -> bool {
        let same_directory = member.directory == self.directory;
        paths
            .filter(|path| !is_remote(path))
            .all(|path| member.here && seen_by_workers(path, same_directory))
    }

    /// The workers `work` runs on, with the rights to its remote files: those that see its files as this process does,
    /// as others may have joined since the query was planned (one that takes the place of a worker that was lost, say).
    /// None if no worker is left that can run it.
    #[allow(clippy::type_complexity)]
    fn members_for(&self, work: &Work) -> Result<Option<(BTreeMap<String, Member>, Vec<ReadGrant>)>> {
        let nobody = |why| {
            tracing::warn!("{why}: this process runs a part of a query that was for them");
            Ok(None)
        };
        let mut members = self.members.alive();
        if members.is_empty() {
            return nobody("the cluster has no workers left");
        }
        let files = || work.fragments.iter().flat_map(|fragment| &fragment.files);
        let remote = objects::remote(files());
        let grants = match remote.is_empty() {
            true => Some(Vec::new()),
            false => objects::grants(&remote, self.granted_for(), false)?,
        };
        let Some(grants) = grants else {
            return nobody("the workers can no longer be given the rights to the files of a query");
        };
        let of_here = grants.iter().any(|grant| objects::of_this_machine(&grant.get));
        // the copies of a fragment read the same files, each of which is looked at here
        let unique: BTreeSet<&String> = files().collect();
        members.retain(|address, member| {
            (member.here || !of_here) && self.sees(member, unique.iter().copied()) && self.saw(address, &grants)
        });
        if members.is_empty() {
            return nobody("the cluster has no workers left that see the files of a query");
        }
        Ok(Some((members, grants)))
    }

    /// The share of `work` of each worker of `members`, by address.
    /// each with the rights to the files it reads, of `grants`.
    fn shares(
        &self,
        work: &Work,
        members: &BTreeMap<String, Member>,
        grants: &[ReadGrant],
        profiled: bool,
    ) -> Result<BTreeMap<String, Run>> {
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
            grants: Vec::new(),
            profiled,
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
        let mut reads: BTreeMap<&String, BTreeSet<&String>> = BTreeMap::new();
        for (number, fragment) in work.fragments.iter().enumerate() {
            reads.entry(place(fragment.copy)).or_default().extend(&fragment.files);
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
                    number: number as u64,
                });
        }
        for (address, share) in &mut shares {
            let files = reads.get(address);
            let granted = grants
                .iter()
                .filter(|grant| files.is_some_and(|files| files.contains(&grant.path)));
            share.grants = granted.map(Grant::from).collect();
        }
        Ok(shares)
    }

    /// Renews the rights of `shares` while the run goes on: with the credentials the statement's session has then, as
    /// those it began with may have ended too.
    async fn keep_granted(runs: Vec<(Peer, Renew)>, files: Option<StatementFiles>, granted_for: Duration) {
        let paths = objects::remote(
            runs.iter()
                .flat_map(|(_, run)| run.grants.iter().map(|grant| &grant.path)),
        );
        let mut wait = granted_for / 3;
        loop {
            tokio::time::sleep(wait).await;
            let (asked, files) = (paths.clone(), files.clone());
            let signed = tokio::task::spawn_blocking(move || {
                with_file_system(files, || objects::grants(&asked, granted_for, true))
            });
            let Ok(Ok(Some(grants))) = signed.await else {
                // of the error, only that there was one: it may quote what it should not
                tracing::warn!("the rights of a query to its remote files could not be renewed: trying again");
                wait = granted_for / 12;
                continue;
            };
            let by_path: HashMap<&String, &ReadGrant> = grants.iter().map(|grant| (&grant.path, grant)).collect();
            let sent = runs.iter().map(|(peer, run)| {
                let own = run.grants.iter().filter_map(|grant| by_path.get(&grant.path));
                let renew = Renew {
                    grants: own.map(|grant| Grant::from(*grant)).collect(),
                    ..run.clone()
                };
                async move { peer.act::<()>(RENEW, &renew).await }
            });
            let sent = futures::future::join_all(sent).await;
            // a worker whose share has ended knows of no run
            let failed = sent.iter().any(|sent| {
                sent.as_ref()
                    .is_err_and(|status| status.code() != tonic::Code::NotFound)
            });
            wait = if failed { granted_for / 12 } else { granted_for / 3 };
        }
    }

    /// Gives up the workers that no longer answer, once one was lost: others on its machine often went with it, and
    /// what is run again should not go to them. One that was heard of since is there, however long it takes to answer.
    async fn give_up_the_silent(&self, interrupt: &InterruptState) {
        let mut asked: FuturesUnordered<_> = (self.members.alive().into_iter())
            .map(|(address, member)| async move {
                let answer = tokio::time::timeout(GIVEN_UP_AFTER, member.peer.act::<()>(PING, &())).await;
                let gone = answer.map_or(true, |answer| answer.is_err_and(|status| is_gone(&status)));
                (address, member.heard, gone)
            })
            .collect();
        let mut tick = tokio::time::interval(WAIT_SLICE);
        loop {
            tokio::select! {
                answer = asked.next() => match answer {
                    None => return,
                    Some((_, _, false)) => {}
                    Some((address, heard, true)) => {
                        let mut workers = self.members.workers.lock();
                        if workers.get(&address).is_some_and(|member| member.heard == heard) {
                            tracing::warn!("the worker at {address} does not answer either: given up");
                            workers.remove(&address);
                        }
                    }
                },
                _ = tick.tick() => {
                    // the query ends, and nothing runs again
                    if interrupt::with_state(interrupt.clone(), interrupt::check).is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Sends each worker its share, reads the gather, and waits until every share has ended. Returning before that
    /// drops the requests, which stops the workers.
    async fn run_shares(
        &self,
        work: &Work,
        members: &BTreeMap<String, Member>,
        shares: BTreeMap<String, Run>,
        interrupt: &InterruptState,
        reports: Option<&Reports>,
    ) -> Result<()> {
        let gather = ExchangeId {
            query: work.query,
            exchange: work.gather,
        };
        let transport: Arc<dyn ExchangeTransport> = Arc::<InMemoryTransport>::clone(&self.transport);
        let granted: Vec<(Peer, Renew)> = shares
            .iter()
            .filter(|(_, share)| !share.grants.is_empty())
            .map(|(address, share)| {
                let renew = Renew {
                    coordinator: share.coordinator,
                    run: share.run,
                    grants: share.grants.clone(),
                };
                (members[address].peer.clone(), renew)
            })
            .collect();
        // ends with the run, however that ends
        let mut renewals = tokio::task::JoinSet::new();
        if !granted.is_empty() {
            renewals.spawn(Self::keep_granted(granted, current_file_system(), self.granted_for()));
        }
        // every worker has to find the same version of a file, and of a local one that which the plan was made with
        let seen = &SeenFiles::default();
        let planned = &work
            .fragments
            .iter()
            .flat_map(|fragment| &fragment.planned)
            .map(|(path, version)| (path.as_str(), version))
            .collect::<BTreeMap<&str, &SeenVersion>>();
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
                    Ok(outcome) => outcome
                        .into_result()
                        .and_then(|(did, files)| {
                            for (path, version) in files {
                                file_versions::check_content(&path, planned.get(path.as_str()).copied(), &version)?;
                                seen.note(&path, version)?;
                            }
                            for (number, report) in did {
                                let number = usize::try_from(number).unwrap_or(usize::MAX);
                                if let Some(reports) = reports.filter(|_| number < work.fragments.len()) {
                                    reports.add(number, report);
                                }
                            }
                            Ok(())
                        })
                        .map_err(|error| {
                            // a worker that could not read from another says less than what became of that one
                            if is_echo(&error) || error.kind == ErrorKind::Connection {
                                Failed::of_another(error)
                            } else {
                                Failed::itself(error)
                            }
                        }),
                    Err(status) => {
                        if is_gone(&status) {
                            tracing::warn!("the worker at {address} was lost while it ran a query");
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
        let paths = scanned_paths(plan);
        if members.is_empty() || !self.all_see(&members, paths.iter()) {
            return false;
        }
        if !paths.iter().any(|path| is_remote(path)) {
            return true;
        }
        // a listing that fails does so again where the scan asks for its files
        find_files(plan).is_ok()
            && self
                .grants(&members, &objects::remote(paths.iter()))
                // what it may not read is an error here too
                .is_ok_and(|grants| grants.is_some_and(|grants| self.all_see_remote(&members, &grants)))
    }

    fn profile(&self) -> Option<ClusterProfile> {
        let profile = (*self.profile.lock())?;
        // one worker would only do what this process can
        let members = self.members.alive();
        (members.len() > 1).then(|| ClusterProfile {
            nodes: members.len(),
            threads: members.values().map(|member| member.threads).min().unwrap_or(1),
            memory_bytes: least_memory(members.values().map(|member| member.memory), profile.memory_bytes),
            spills: members.values().all(|member| member.spills),
            ..profile
        })
    }

    fn run(&self, work: &Work, interrupt: InterruptState, reports: Option<&Reports>) -> Result<Ran> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("a cluster has a runtime until it is dropped");
        let result = self.members_for(work).and_then(|members| {
            let Some((members, grants)) = members else {
                return Ok(Ran::Nowhere);
            };
            let shares = self.shares(work, &members, &grants, reports.is_some())?;
            self.sent.fetch_add(work.fragments.len(), Ordering::Relaxed);
            runtime.block_on(self.run_shares(work, &members, shares, &interrupt, reports))?;
            Ok(Ran::OnWorkers)
        });
        if let Err(error) = &result {
            if error.kind == ErrorKind::Connection {
                runtime.block_on(self.give_up_the_silent(&interrupt));
            }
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

/// Whether workers on this machine see `path` as this process does: a regular file of its file system, not a pipe or a device, which gives its bytes only once.
fn seen_by_workers(path: &str, same_directory: bool) -> bool {
    (same_directory || Path::new(path).is_absolute())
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
            threads: register.threads.max(1) as usize,
            memory: register.memory,
            // most can
            spills: register.spills.unwrap_or(true),
            heard: Instant::now(),
        };
        let limit = register.memory.map_or_else(
            || "an unknown memory limit".to_string(),
            |bytes| format!("a memory limit of {} MB", bytes / 1_000_000),
        );
        tracing::info!("a worker registered: {address}, {} threads, {limit}", register.threads);
        // it may have started again, elsewhere
        self.members
            .looked
            .lock()
            .retain(|(address, _), _| *address != register.address);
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
    fn plans_with_the_least_memory_of_the_workers() {
        let least = |limits: &[Option<u64>]| least_memory(limits.iter().copied(), 16e9);
        assert_eq!(least(&[Some(3_000), Some(2_000)]), 2e3);
        assert_eq!(least(&[None, Some(2_000)]), 2e3);
        assert_eq!(least(&[None, Some(u64::MAX)]), 16e9);
        assert_eq!(least(&[None, None]), 16e9);
    }

    #[test]
    fn a_worker_of_another_build_is_refused() {
        let options = SecurityOptions {
            secret: "0123456789abcdef".to_string(),
            tls: None,
        };
        let cluster = Cluster::listen("127.0.0.1:0".parse().unwrap(), &options).unwrap();
        let register = Register {
            address: "127.0.0.1:1".to_string(),
            build: "another".to_string(),
            ..Register::default()
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let refused = runtime.block_on(async {
            let security = Security::read(&options).unwrap();
            let peer = Peer::new(&cluster.address().to_string(), &security).unwrap();
            peer.act::<Registered>(REGISTER, &register).await.unwrap_err()
        });
        assert!(
            refused
                .message()
                .contains("its build is another, and the coordinator's is"),
            "{refused}"
        );
        assert_eq!(cluster.worker_count(), 0);
    }

    #[test]
    fn workers_see_regular_files_only() {
        let here = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        assert!(seen_by_workers(here, false));
        assert!(seen_by_workers("Cargo.toml", true));
        assert!(!seen_by_workers("Cargo.toml", false));
        assert!(!seen_by_workers("/dev/null", true));
        assert!(!seen_by_workers("/no/such/file.parquet", true));
    }
}
