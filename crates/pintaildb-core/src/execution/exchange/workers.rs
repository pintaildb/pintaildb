//! Workers that run the fragments of a query (`docs/DISTRIBUTED.md` §7): the coordinator cuts a plan into envelopes
//! (`planner/envelope.rs`) and sends their bytes to workers; a worker checks that it can run one, reads it against
//! its own catalog, binds its placeholders to the exchanges' transport and runs it in a context of its own: its
//! memory, its file system, and the time zone the envelope carries. The coordinator reads the gather.
//!
//! [`Workers`] is what the coordinator sends to. Where a statement runs with workers ([`with_workers`]), the physical
//! planner (`plan.rs`) sends them the envelopes of each cut it can write and whose tables they find as the
//! coordinator planned them; any other cut runs in the coordinator's process as before. [`LocalWorkers`] are workers
//! in this process, on threads of their own, which get nothing of the coordinator's but the bytes.

use super::{
    ExchangeId, ExchangeLocation, ExchangeTransport, Fragment, Partitioning, PhysicalExchangeSink, run_fragments_in,
};
use crate::catalog::TableCatalogEntry;
use crate::execution::file_system::{StatementFiles, with_file_system};
use crate::execution::temporary::{QueryMemory, with_memory};
use crate::execution::{create_physical, execute_plan_with};
use crate::planner::envelope::{Capabilities, bind_placeholders, envelope_session, read_envelope};
use crate::planner::fragment::{TableLookup, without_verification};
use crate::planner::logical::ExchangePartitioning;
use pintaildb_common::Result;
use pintaildb_common::interrupt::{InterruptState, with_state};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// The workers a coordinator sends the fragments of its queries to.
pub trait Workers: Send + Sync + std::fmt::Debug {
    /// The transport the workers' exchanges are on, which the coordinator reads the gather from.
    fn transport(&self) -> Arc<dyn ExchangeTransport>;

    /// The table the workers find by this name. A cut goes to them only where they find each table of it as the
    /// coordinator planned it, the same entry: not a table changed in the coordinator's open transaction, say.
    fn table(&self, catalog: &str, schema: &str, name: &str) -> Option<Arc<TableCatalogEntry>>;

    /// Runs the envelopes `envelopes` at once, each on a worker, until each has ended. When one fails, the exchanges
    /// `exchanges` fail too, so that the others stop; the first error is the result. `interrupt` is the query's
    /// deadline and interrupt flag, which stop the workers' fragments as they stop the coordinator's.
    fn run(&self, envelopes: &[Arc<[u8]>], exchanges: &[ExchangeId], interrupt: InterruptState) -> Result<()>;
}

thread_local! {
    static WORKERS: RefCell<Option<Arc<dyn Workers>>> = const { RefCell::new(None) };
}

/// Runs `f` with `workers` as the workers that the plans it creates send their fragments to.
pub fn with_workers<T>(workers: Option<Arc<dyn Workers>>, f: impl FnOnce() -> T) -> T {
    let before = WORKERS.with(|w| std::mem::replace(&mut *w.borrow_mut(), workers));
    struct Restore(Option<Option<Arc<dyn Workers>>>);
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
    WORKERS.with(|w| w.borrow().clone())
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

/// One worker: what it can run, where it finds tables and exchanges, and what its fragments run with.
pub struct Worker {
    pub capabilities: Capabilities,
    pub tables: TableLookup,
    pub transport: Arc<dyn ExchangeTransport>,
    /// the threads each fragment runs on, or fewer where its query may use fewer
    pub threads: usize,
    /// the memory of one fragment's run
    pub memory: Arc<dyn Fn() -> Arc<QueryMemory> + Send + Sync>,
    pub files: Option<StatementFiles>,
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
    /// carries (the functions of a time zone bind in it), and runs its plan into the exchange it writes, stopped by
    /// `interrupt`.
    pub fn run_envelope(&self, bytes: &[u8], interrupt: InterruptState) -> Result<()> {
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
        with_file_system(self.files.clone(), || {
            pintaildb_common::timezone::with_zone(zone, || {
                with_state(interrupt, || {
                    with_memory(memory, || {
                        let mut envelope = read_envelope(bytes, Arc::clone(&self.tables), &self.capabilities)?;
                        let location = ExchangeLocation::bound(Arc::clone(&self.transport), envelope.query);
                        bind_placeholders(&mut envelope.plan, &location);
                        let output = envelope.output;
                        let plan = envelope.plan;
                        let sink = PhysicalExchangeSink::new(
                            // the plan the coordinator prepared, which is not prepared again (split, given join filters)
                            without_verification(|| create_physical(plan)),
                            Arc::clone(&self.transport),
                            ExchangeId {
                                query: envelope.query,
                                exchange: output.exchange,
                            },
                            partitioning_of(output.partitioning),
                            output.partitions,
                        );
                        execute_plan_with(&sink, threads)
                    })
                })
            })
        })
    }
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

    fn table(&self, catalog: &str, schema: &str, name: &str) -> Option<Arc<TableCatalogEntry>> {
        (self.workers[0].tables)(catalog, schema, name).ok()
    }

    fn run(&self, envelopes: &[Arc<[u8]>], exchanges: &[ExchangeId], interrupt: InterruptState) -> Result<()> {
        self.sent.fetch_add(envelopes.len(), Ordering::Relaxed);
        let fragments: Vec<Fragment<'_>> = envelopes
            .iter()
            .enumerate()
            .map(|(at, bytes)| {
                let worker = &self.workers[at % self.workers.len()];
                let interrupt = interrupt.clone();
                Box::new(move || worker.run_envelope(bytes, interrupt)) as Fragment<'_>
            })
            .collect();
        run_fragments_in(self.transport.as_ref(), exchanges, fragments, None)
    }
}
