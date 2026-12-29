//! Workers that run the fragments of a query (`docs/DISTRIBUTED.md` §7): the coordinator cuts a plan into envelopes
//! (`planner/envelope.rs`) and sends their bytes to workers; a worker checks that it can run one, reads it against
//! its own catalog, binds its placeholders to the exchanges' transport and runs it in a context of its own: its
//! memory, its file system, and the time zone the envelope carries. The coordinator reads the gather.
//!
//! [`Workers`] is what the coordinator sends to. Where a statement runs with workers ([`with_workers`]), the physical
//! planner (`plan.rs`) sends them the envelopes of each cut it can write and whose tables they find as the
//! coordinator planned them; any other cut runs in the coordinator's process as before. [`LocalWorkers`] are workers
//! in this process, on threads of their own, which get nothing of the coordinator's but the bytes.

use super::forced::FORCED_BYTE_CAP;
use super::{
    DEFAULT_BROADCAST_BYTE_CAP, DEFAULT_BYTE_CAP, ExchangeId, ExchangeLocation, ExchangeSpec, ExchangeTransport,
    Fragment, Partitioning, run_fragments_in, skip::fragment_sink,
};
use crate::execution::file_system::{current_file_system, with_file_system};
use crate::execution::file_versions::SeenVersion;
use crate::execution::profiler::{OperatorProfiler, PlanReport, with_profiler};
use crate::execution::temporary::{QueryMemory, with_memory};
use crate::execution::{create_physical, execute_plan_with};
use crate::logging::{current_file_logger, with_file_logger};
use crate::optimizer::distribute_cost::ClusterProfile;
use crate::planner::envelope::{Capabilities, bind_placeholders, envelope_session, read_envelope};
use crate::planner::fragment::{TableLookup, without_verification};
use crate::planner::logical::{ExchangePartitioning, LogicalOperator};
use parking_lot::Mutex;
use pintaildb_common::interrupt::{InterruptState, with_state};
use pintaildb_common::{Error, ErrorKind, Result};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// The workers a coordinator sends the fragments of its queries to.
pub trait Workers: Send + Sync + std::fmt::Debug {
    /// The transport the workers' exchanges are on, which the coordinator reads the gather from.
    fn transport(&self) -> Arc<dyn ExchangeTransport>;

    /// Whether the workers can run a fragment with the plan `plan`: they find each table of it as the coordinator
    /// planned it (not one changed in the coordinator's open transaction, say), and each file. A cut goes to them only
    /// where they can run every fragment of it.
    fn can_run(&self, plan: &LogicalOperator) -> bool;

    /// What a process holds of an exchange with `partitioning` before its producers pause. A broadcast holds a copy of
    /// each row for every reader, and waits for the slowest of them, so it may hold more.
    fn byte_cap(&self, partitioning: &ExchangePartitioning) -> usize {
        match partitioning {
            ExchangePartitioning::Broadcast => DEFAULT_BROADCAST_BYTE_CAP,
            _ => DEFAULT_BYTE_CAP,
        }
    }

    /// What the workers are like, for the cost model to say which queries go to them, and to how many. With none, only
    /// the test modes (forced exchanges, `PINTAILDB_COST_MODEL`) send them any.
    fn profile(&self) -> Option<ClusterProfile> {
        None
    }

    /// Runs the fragments of `work` at once, each on a worker, until each has ended. When one fails, the others stop,
    /// as do the readers of the gather; the first error is the result. `interrupt` is the query's deadline and
    /// interrupt flag, which stop the workers' fragments as they stop the coordinator's.
    ///
    /// An error of the kind [`Connection`](pintaildb_common::ErrorKind::Connection) says that a worker was lost, not that
    /// the query is wrong: the same work, whose exchanges are opened anew, may then be run again on those left.
    ///
    /// With `reports`, the query is profiled: the workers measure what the operators do, and a run to the end leaves there
    /// what each fragment did.
    fn run(&self, work: &Work, interrupt: InterruptState, reports: Option<&Reports>) -> Result<Ran>;
}

/// What the fragments of a [`Work`] did, by their place in it.
#[derive(Debug, Default)]
pub struct Reports(Mutex<Vec<(usize, PlanReport)>>);

impl Reports {
    pub fn add(&self, fragment: usize, report: PlanReport) {
        self.0.lock().push((fragment, report));
    }

    pub(crate) fn into_inner(self) -> Vec<(usize, PlanReport)> {
        self.0.into_inner()
    }
}

/// What became of work given to [`Workers::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Ran {
    /// Workers ran it to its end.
    OnWorkers,
    /// No worker is left that can run it. None was sent any of it, and its exchanges are as the coordinator opened
    /// them, so the coordinator can run it in its own process. Only for work that reads no tables, as that process
    /// finds none for an envelope.
    Nowhere,
}

/// The fragments of one cut, for workers to run.
#[derive(Debug)]
pub struct Work {
    /// which tells the exchanges of this cut from those of every other in this process
    pub query: u64,
    pub fragments: Vec<WorkFragment>,
    /// the exchange that gathers the rows, which the coordinator reads
    pub gather: u32,
    /// every exchange of the cut, the gather too, with how it opens; the coordinator opened them on
    /// [`Workers::transport`]
    pub exchanges: Vec<(ExchangeId, ExchangeSpec)>,
}

impl Work {
    /// How exchange `exchange` of the cut opens.
    pub fn spec(&self, exchange: u32) -> Option<ExchangeSpec> {
        self.exchanges
            .iter()
            .find(|(id, _)| id.exchange == exchange)
            .map(|(_, spec)| *spec)
    }
}

/// One copy of a fragment, for a worker to run.
#[derive(Debug)]
pub struct WorkFragment {
    /// the files it scans, as the coordinator sees them ([`crate::planner::envelope::scanned_paths`])
    pub files: Vec<String>,
    /// the versions of those that the plan was made with, where they are known
    /// ([`crate::planner::envelope::planned_versions`]): a worker that opens another ends the query
    pub planned: Vec<(String, SeenVersion)>,
    /// its envelope
    pub bytes: Vec<u8>,
    /// which of the copies of its fragment it is
    pub copy: usize,
    /// the exchange it writes
    pub writes: u32,
    /// the exchanges it reads, and which partition of each
    pub reads: Vec<(u32, usize)>,
}

/// What the query that a thread plans has in this process. The query's memory does not say it yet, as it is made after
/// the plan.
#[derive(Debug, Clone, Copy)]
pub struct Here {
    pub threads: usize,
    /// its memory limit in bytes, which the queries of its database share
    pub memory: usize,
    /// whether it has somewhere to spill to beyond that
    pub spills: bool,
}

thread_local! {
    static WORKERS: RefCell<(Option<Arc<dyn Workers>>, Here)> = const {
        RefCell::new((None, Here { threads: 1, memory: usize::MAX, spills: true }))
    };
}

/// Runs `f` with `workers` as the workers that the plans it creates send their fragments to, for a query that has
/// `here` in this process.
pub fn with_workers<T>(workers: Option<Arc<dyn Workers>>, here: Here, f: impl FnOnce() -> T) -> T {
    let before = WORKERS.with(|w| std::mem::replace(&mut *w.borrow_mut(), (workers, here)));
    struct Restore(Option<(Option<Arc<dyn Workers>>, Here)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let before = self.0.take().expect("restored once");
            WORKERS.with(|w| *w.borrow_mut() = before);
        }
    }
    let _restore = Restore(Some(before));
    f()
}

/// The workers the plans this thread creates send their fragments to.
pub(crate) fn current() -> Option<Arc<dyn Workers>> {
    WORKERS.with(|w| w.borrow().0.clone())
}

/// What the query that this thread plans has in this process.
pub(crate) fn here() -> Here {
    WORKERS.with(|w| w.borrow().1)
}

/// The most threads the query that this thread plans may use on a worker, 0 for all that the worker has: a session
/// limits them when it set `threads` to less than its own machine has, which is the default.
pub(crate) fn thread_limit() -> usize {
    let threads = here().threads;
    let all = std::thread::available_parallelism().map_or(1, usize::from);
    if threads < all { threads } else { 0 }
}

/// A number for the exchanges of one cut, which tells them from those of every other on a shared transport.
pub(crate) fn next_query() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// How an exchange sink places rows, for the partitioning of a contract.
pub(crate) fn partitioning_of(partitioning: ExchangePartitioning) -> Partitioning {
    match partitioning {
        ExchangePartitioning::Gather => Partitioning::Gather,
        ExchangePartitioning::Hash(keys) => Partitioning::Hash(keys),
        ExchangePartitioning::RoundRobin => Partitioning::RoundRobin,
        ExchangePartitioning::Broadcast => Partitioning::Broadcast,
    }
}

/// One worker: what it can run, where it finds tables, and what its fragments run with.
pub struct Worker {
    pub capabilities: Capabilities,
    pub tables: TableLookup,
    /// the threads each fragment runs on, or fewer where its query may use fewer
    pub threads: usize,
    /// the memory of one fragment's run
    pub memory: Arc<dyn Fn() -> Arc<QueryMemory> + Send + Sync>,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("capabilities", &self.capabilities)
            .field("threads", &self.threads)
            .finish_non_exhaustive()
    }
}

impl Worker {
    /// Runs the envelope `bytes` to its end: checks that this worker can, reads it in the session settings it
    /// carries (the functions of a time zone bind in it), and runs its plan, stopped by `interrupt`. Its placeholders
    /// read exchanges of `input`, and its rows go to the exchange it writes on `output`. With `profiled`, it says what its
    /// operators did.
    pub fn run_envelope(
        &self,
        bytes: &[u8],
        input: &Arc<dyn ExchangeTransport>,
        output: &Arc<dyn ExchangeTransport>,
        interrupt: InterruptState,
        profiled: bool,
    ) -> Result<Option<PlanReport>> {
        self.capabilities.check(bytes)?;
        let session = envelope_session(bytes)?;
        let zone = session.zone()?;
        // the worker's threads, no more than the query may use
        let threads = match session.threads {
            0 => self.threads,
            limit => self.threads.min(limit),
        };
        let memory = (self.memory)();
        memory.set_threads(threads);
        pintaildb_common::timezone::with_zone(zone, || {
            with_state(interrupt, || {
                with_memory(memory, || {
                    let mut envelope = read_envelope(bytes, Arc::clone(&self.tables), &self.capabilities)?;
                    let location = ExchangeLocation::bound(Arc::clone(input), envelope.query);
                    bind_placeholders(&mut envelope.plan, &location);
                    let writes = envelope.output;
                    let plan = envelope.plan;
                    let sink = fragment_sink(
                        plan,
                        // the plan the coordinator prepared, which is not prepared again (split, given join filters)
                        |plan| without_verification(|| create_physical(plan)),
                        Arc::clone(output),
                        ExchangeId {
                            query: envelope.query,
                            exchange: writes.exchange,
                        },
                        partitioning_of(writes.partitioning),
                        writes.partitions,
                    );
                    let profiler = profiled.then(|| Arc::new(OperatorProfiler::default()));
                    with_profiler(profiler.clone(), || execute_plan_with(&sink, threads))?;
                    Ok(profiler.map(|profiler| profiler.report(&sink)))
                })
            })
        })
    }
}

/// Runs all fragments of `work` at once in this process, each on the worker `worker` gives for its place, with
/// `transport` for every exchange. They read files as the calling thread does.
fn run_in_process<'w>(
    work: &Work,
    transport: &Arc<dyn ExchangeTransport>,
    interrupt: &InterruptState,
    reports: Option<&Reports>,
    worker: impl Fn(usize) -> &'w Worker,
) -> Result<()> {
    let exchanges: Vec<ExchangeId> = work.exchanges.iter().map(|(id, _)| *id).collect();
    let files = current_file_system();
    let logger = current_file_logger();
    let fragments: Vec<Fragment<'_>> = work
        .fragments
        .iter()
        .enumerate()
        .map(|(at, fragment)| {
            let worker = worker(at);
            let interrupt = interrupt.clone();
            let files = files.clone();
            let logger = logger.clone();
            Box::new(move || {
                let ran = with_file_system(files, || {
                    with_file_logger(logger, || {
                        let profiled = reports.is_some();
                        let report = worker.run_envelope(&fragment.bytes, transport, transport, interrupt, profiled)?;
                        if let (Some(reports), Some(report)) = (reports, report) {
                            reports.add(at, report);
                        }
                        Ok(())
                    })
                });
                for &(exchange, partition) in &fragment.reads {
                    let query = work.query;
                    transport.leave(ExchangeId { query, exchange }, partition);
                }
                ran
            }) as Fragment<'_>
        })
        .collect();
    run_fragments_in(transport.as_ref(), &exchanges, fragments, None)
}

/// Runs `work`, which no worker is left for ([`Ran::Nowhere`]), in the coordinator's process, with `memory`, the
/// query's own: its limit and its threads.
pub(crate) fn run_here(
    work: &Work,
    transport: &Arc<dyn ExchangeTransport>,
    memory: Arc<QueryMemory>,
    interrupt: &InterruptState,
    reports: Option<&Reports>,
) -> Result<()> {
    let worker = Worker {
        capabilities: Capabilities::of_this_build(Vec::new()),
        tables: Arc::new(|_, _, name| {
            Err(Error::new(
                ErrorKind::Internal,
                format!("a fragment for workers reads the table {name}"),
            ))
        }),
        threads: memory.threads(),
        memory: Arc::new(move || Arc::clone(&memory)),
    };
    run_in_process(work, transport, interrupt, reports, |_| &worker)
}

/// Workers in this process, each on threads of its own, which share one transport with the coordinator. Envelope
/// `i` of a cut goes to worker `i` modulo their number; a worker runs all of its envelopes at once, as they wait on
/// each other through the exchanges.
#[derive(Debug)]
pub struct LocalWorkers {
    workers: Vec<Worker>,
    transport: Arc<dyn ExchangeTransport>,
    /// how many envelopes they were sent
    sent: AtomicUsize,
}

impl LocalWorkers {
    /// `workers`, which share `transport`.
    pub fn new(workers: Vec<Worker>, transport: Arc<dyn ExchangeTransport>) -> Self {
        assert!(!workers.is_empty(), "there is a worker");
        Self {
            workers,
            transport,
            sent: AtomicUsize::new(0),
        }
    }

    /// How many envelopes these workers were sent.
    pub fn envelopes_sent(&self) -> usize {
        self.sent.load(Ordering::Relaxed)
    }
}

impl Workers for LocalWorkers {
    fn transport(&self) -> Arc<dyn ExchangeTransport> {
        Arc::clone(&self.transport)
    }

    /// That of forced exchanges, so that tests exercise backpressure.
    fn byte_cap(&self, _partitioning: &ExchangePartitioning) -> usize {
        FORCED_BYTE_CAP
    }

    fn can_run(&self, plan: &LogicalOperator) -> bool {
        crate::planner::fragment::tables(plan).iter().all(|table| {
            (self.workers[0].tables)(&table.catalog, &table.schema, &table.name)
                .is_ok_and(|found| Arc::ptr_eq(&found, table))
        })
    }

    fn run(&self, work: &Work, interrupt: InterruptState, reports: Option<&Reports>) -> Result<Ran> {
        self.sent.fetch_add(work.fragments.len(), Ordering::Relaxed);
        run_in_process(work, &self.transport, &interrupt, reports, |at| {
            &self.workers[at % self.workers.len()]
        })?;
        Ok(Ran::OnWorkers)
    }
}
