//! The physical plan of the exchanges the distributed planner placed (`optimizer/distribute.rs`), in one process.
//!
//! A gather exchange is the root of a set of fragments. Below it, the operators down to the split exchanges (hash,
//! round robin, broadcast) at its frontier make a region, which runs once for each partition of those exchanges: each
//! copy reads its partition through a placeholder exchange ([`ExchangeSource`]), bound here to the fragments'
//! transport. What each split exchange splits is planned the same way, as a region of its own, so a plan of several
//! stages (partial aggregates over a split, a shuffle by the groups, final aggregates) makes one set of fragments, every
//! one of which writes one exchange: [`PhysicalFragmentGather`] runs them all at once and reads the gather.
//!
//! A scan the planner split ([`LogicalOperatorKind::ScanSplit`]) makes its region run once for each partition too,
//! each copy reading its share of the scan ([`PhysicalScanSplit`]).

use super::forced::{FORCED_BYTE_CAP, forced_encoding};
use super::skip::fragment_sink;
use super::workers::{Ran, Reports, Work, WorkFragment, Workers, partitioning_of, run_here};
use super::{
    ExchangeId, ExchangeLocation, ExchangeSpec, ExchangeTransport, Fragment, FragmentContext, InMemoryTransport,
    PhysicalExchangeSource, run_fragments,
};
use crate::execution::execute_plan_with;
use crate::execution::file_system::with_file_system;
use crate::execution::physical::{PhysicalOperator, SharedSourceState, SourceState};
use crate::execution::workers;
use crate::logging::with_file_logger;
use crate::planner::envelope::{Cut, CutPlan, ForWorkers, FragmentEnvelope};
use crate::planner::logical::{ExchangePartitioning, LogicalOperator, LogicalOperatorKind};
use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The physical plan of the exchange `op`, with `create` planning what is not an exchange.
pub(crate) fn create_exchange(
    op: LogicalOperator,
    create: fn(LogicalOperator) -> Box<dyn PhysicalOperator>,
) -> Box<dyn PhysicalOperator> {
    let LogicalOperatorKind::Exchange {
        partitioning, source, ..
    } = &op.kind
    else {
        unreachable!("the caller checked")
    };
    if let Some(source) = source {
        let location = source
            .location
            .downcast_ref::<ExchangeLocation>()
            .expect("a placeholder is bound to the transport of its fragments");
        return Box::new(PhysicalExchangeSource {
            types: source.types.clone(),
            transport: Arc::clone(&location.transport),
            id: ExchangeId {
                query: location.query,
                exchange: source.exchange,
            },
            partition: source.partition,
        });
    }
    // a split with no gather above: its rows meet at one too
    let region = match partitioning {
        ExchangePartitioning::Gather => op.children.into_iter().next().expect("an exchange has a child"),
        _ => op,
    };
    let region_types = region.types();
    let query = super::workers::next_query();
    let threads = super::workers::thread_limit();
    let of_this_query = |mut cut: CutPlan| {
        for envelope in &mut cut.fragments {
            envelope.query = query;
            envelope.session.threads = threads;
        }
        cut
    };
    let workers = super::workers::current();
    // what is cut again where the workers can't run all of it, but may run what a gather in the middle of it gathers
    let again = (workers.is_some() && crate::planner::envelope::cuts_gathers(&region)).then(|| region.clone());
    let mut cut = match crate::planner::envelope::cut(region) {
        // nothing below is split: the region runs as it is
        Cut::Whole(region) => return create(*region),
        Cut::Fragments(cut) => of_this_query(cut),
    };
    // with workers, the envelopes they can run go to them as bytes
    let (mut remote, mut late) = (None, None);
    if let Some(workers) = workers {
        match to_workers(workers.as_ref(), &cut.fragments) {
            ToWorkers::Now(fragments) => remote = Some((workers, fragments)),
            ToWorkers::OnceRowsAreThere => late = Some((workers, cut.fragments.clone())),
            ToWorkers::Not => {}
        }
    }
    if remote.is_none()
        && late.is_none()
        && let Some(region) = again
    {
        cut = match crate::planner::envelope::cut_above_gathers(region) {
            Cut::Whole(region) => return create(*region),
            Cut::Fragments(cut) => of_this_query(cut),
        };
    }
    let transport: Arc<dyn ExchangeTransport> = match &remote {
        Some((workers, _)) => workers.transport(),
        None => Arc::new(InMemoryTransport::encoded(forced_encoding())),
    };
    let location: Arc<dyn Any + Send + Sync> = ExchangeLocation::bound(Arc::clone(&transport), query);
    let id = |exchange: u32| ExchangeId { query, exchange };
    let open_with = |workers: Option<&Arc<dyn Workers>>| -> Vec<(ExchangeId, ExchangeSpec)> {
        cut.exchanges
            .iter()
            .map(|contract| {
                let spec = ExchangeSpec {
                    partitions: contract.partitions,
                    producers: contract.producers,
                    byte_cap: workers.map_or(FORCED_BYTE_CAP, |workers| workers.byte_cap(&contract.partitioning)),
                };
                (id(contract.exchange), spec)
            })
            .collect()
    };
    let exchanges = open_with(remote.as_ref().map(|(workers, _)| workers));
    let late = late.map(|(workers, envelopes)| LateWork {
        exchanges: open_with(Some(&workers)),
        workers,
        envelopes,
        query,
        gather: cut.gather,
    });
    // one fragment that writes each exchange is shown, the gather's first; the other copies run beside them
    let mut shown: Vec<FragmentPlan> = Vec::new();
    let mut shown_writes: Vec<u32> = Vec::new();
    let mut rest: Vec<FragmentPlan> = Vec::new();
    let mut rest_writes: Vec<u32> = Vec::new();
    // with verification on, what runs is the envelopes a worker of this build reads back; workers read them anyway
    let envelopes = if remote.is_some() {
        cut.fragments
    } else if crate::planner::fragment::verify_enabled() {
        match crate::planner::envelope::verify_cut(cut.fragments) {
            Ok(envelopes) => envelopes,
            Err(error) => {
                return Box::new(PhysicalFailure {
                    types: region_types,
                    error,
                });
            }
        }
    } else {
        cut.fragments
    };
    for envelope in envelopes {
        let FragmentEnvelope {
            copy, output, mut plan, ..
        } = envelope;
        // with workers, the coordinator plans only the fragments a plan shows; the workers plan what they run
        if remote.is_some() && copy != 0 {
            continue;
        }
        let reads = crate::planner::envelope::placeholder_reads(&plan)
            .into_iter()
            .map(|(exchange, partition)| (id(exchange), partition))
            .collect();
        crate::planner::envelope::bind_placeholders(&mut plan, &location);
        let partitioning = partitioning_of(output.partitioning);
        let sink: Box<dyn PhysicalOperator> = Box::new(fragment_sink(
            plan,
            |plan| crate::planner::fragment::without_verification(|| create(plan)),
            Arc::clone(&transport),
            id(output.exchange),
            partitioning,
            output.partitions,
        ));
        let fragment = FragmentPlan { sink, reads };
        match copy {
            0 if output.exchange == cut.gather => {
                shown.insert(0, fragment);
                shown_writes.insert(0, output.exchange);
            }
            0 => {
                shown.push(fragment);
                shown_writes.push(output.exchange);
            }
            _ => {
                rest.push(fragment);
                rest_writes.push(output.exchange);
            }
        }
    }
    let types = shown[0].sink.types().to_vec();
    let shown_count = shown.len();
    let copy_of = rest_writes
        .iter()
        .map(|exchange| {
            let at = shown_writes.iter().position(|shown| shown == exchange);
            at.expect("every exchange has a shown fragment")
        })
        .collect();
    let (all, reads) = shown.into_iter().chain(rest).map(|f| (f.sink, f.reads)).unzip();
    Box::new(PhysicalFragmentGather {
        reader: PhysicalExchangeSource {
            types: types.clone(),
            transport: Arc::clone(&transport),
            id: id(cut.gather),
            partition: 0,
        },
        types,
        transport,
        shown: shown_count,
        shown_writes: Arc::new(shown_writes),
        copy_of,
        fragments: Arc::new(all),
        reads: Arc::new(reads),
        late,
        remote: remote.map(|(workers, fragments)| {
            let work = Work {
                query,
                fragments,
                gather: cut.gather,
                exchanges: exchanges.clone(),
            };
            (workers, Arc::new(work))
        }),
        exchanges,
        running: Arc::new(AtomicBool::new(false)),
        uncounted: Arc::default(),
    })
}

/// A fragment that runs in this process.
struct FragmentPlan {
    sink: Box<dyn PhysicalOperator>,
    /// the exchanges it reads, and which partition of each
    reads: Vec<(ExchangeId, usize)>,
}

/// Whether `workers` can run all that `plan` splits: the cut of each of its gathers ([`create_exchange`]).
pub(crate) fn workers_take(workers: &dyn Workers, plan: &LogicalOperator) -> bool {
    let LogicalOperatorKind::Exchange { partitioning, .. } = &plan.kind else {
        return plan.children.iter().all(|child| workers_take(workers, child));
    };
    let region = match partitioning {
        ExchangePartitioning::Gather => plan.children[0].clone(),
        _ => plan.clone(),
    };
    match crate::planner::envelope::cut(region) {
        Cut::Whole(_) => true,
        Cut::Fragments(cut) => !matches!(to_workers(workers, &cut.fragments), ToWorkers::Not),
    }
}

/// What of a cut goes to workers.
enum ToWorkers {
    Now(Vec<WorkFragment>),
    /// its fragments, with the rows they read that the plan around the cut makes first
    OnceRowsAreThere,
    Not,
}

/// What of a cut goes to `workers`: nothing where they cannot run one of its fragments, the format cannot hold them,
/// or they make rows that others read ([`crate::planner::envelope::write_for_workers`]).
fn to_workers(workers: &dyn Workers, envelopes: &[FragmentEnvelope]) -> ToWorkers {
    // the copies of a fragment read the same files
    let mut first = envelopes.iter().filter(|envelope| envelope.copy == 0);
    if !first.all(|envelope| workers.can_run(&envelope.plan)) {
        return ToWorkers::Not;
    }
    match crate::planner::envelope::write_for_workers(envelopes) {
        Ok(ForWorkers::Written(written)) => ToWorkers::Now(work_fragments(envelopes, written)),
        Ok(ForWorkers::OnceRowsAreThere) => ToWorkers::OnceRowsAreThere,
        Ok(ForWorkers::Not) | Err(_) => ToWorkers::Not,
    }
}

/// The fragments of `envelopes` for workers, with what was `written` of each.
fn work_fragments(envelopes: &[FragmentEnvelope], written: Vec<Vec<u8>>) -> Vec<WorkFragment> {
    let fragments = envelopes.iter().zip(written).map(|(envelope, bytes)| WorkFragment {
        files: crate::planner::envelope::scanned_paths(&envelope.plan),
        // the copies of a fragment read the same files
        planned: match envelope.copy {
            0 => crate::planner::envelope::planned_versions(&envelope.plan),
            _ => Vec::new(),
        },
        bytes,
        copy: envelope.copy,
        writes: envelope.output.exchange,
        reads: crate::planner::envelope::placeholder_reads(&envelope.plan),
    });
    fragments.collect()
}

/// A cut whose fragments read rows that the plan around it makes: when it runs, they are there, and go to the workers
/// in its envelopes.
#[derive(Debug)]
struct LateWork {
    workers: Arc<dyn Workers>,
    envelopes: Vec<FragmentEnvelope>,
    query: u64,
    gather: u32,
    /// how the exchanges open on the workers' transport
    exchanges: Vec<(ExchangeId, ExchangeSpec)>,
}

impl LateWork {
    /// What the workers run, now that the rows are there; none where those are too many to send.
    fn work(&self) -> Result<Option<Arc<Work>>> {
        let written = crate::planner::envelope::write_with_rows(&self.envelopes)?;
        Ok(written.map(|written| {
            Arc::new(Work {
                query: self.query,
                fragments: work_fragments(&self.envelopes, written),
                gather: self.gather,
                exchanges: self.exchanges.clone(),
            })
        }))
    }
}

/// What runs in place of fragments that verification found wrong ([`crate::planner::envelope::verify`]): their
/// error, once the query reads.
#[derive(Debug)]
struct PhysicalFailure {
    types: Vec<LogicalType>,
    error: pintaildb_common::Error,
}

impl PhysicalOperator for PhysicalFailure {
    fn name(&self) -> &'static str {
        "FRAGMENT_FAILURE"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn get_data(&self, _state: &mut SourceState) -> Result<Option<DataChunk>> {
        Err(self.error.clone())
    }
}

/// The physical plan of the scan split `op`, with `create` planning its scan.
pub(crate) fn create_scan_split(
    mut op: LogicalOperator,
    create: fn(LogicalOperator) -> Box<dyn PhysicalOperator>,
) -> Box<dyn PhysicalOperator> {
    let LogicalOperatorKind::ScanSplit { partition, partitions } = op.kind else {
        unreachable!("the caller checked")
    };
    let scan = create(op.children.pop().expect("a scan split has a child"));
    Box::new(PhysicalScanSplit {
        scan,
        partition,
        partitions,
    })
}

/// Partition `partition` of `partitions` of a scan: each copy of the region above the scan reads every
/// `partitions`-th run of the scan's morsels, starting at its own, where its morsels are the same rows whoever reads
/// them ([`PhysicalOperator::morsel_unit`]): a run is a row group, or the parts of one. A scan that hands its morsels
/// out in turn may give a share of them ([`PhysicalOperator::share_source`]). Where neither does, the first copy reads
/// the whole scan and the others nothing. Every copy has to decide the same way, or rows would be read twice or not at
/// all: so a copy that runs on one thread reads the same share as it would on more, one morsel after another.
#[derive(Debug)]
pub struct PhysicalScanSplit {
    scan: Box<dyn PhysicalOperator>,
    partition: usize,
    partitions: usize,
}

/// What the threads of a [`PhysicalScanSplit`] share: the scan's, and the scan's morsel of each of its own.
enum SharedScanSplit {
    Morsels {
        scan: SharedSourceState,
        morsels: Vec<usize>,
    },
    /// the scan could not say what this copy's share is: its error, which the first morsel gives
    Failed(pintaildb_common::Error),
}

/// Where a copy of a [`PhysicalScanSplit`] that runs on one thread is in its rows.
enum SerialScanSplit {
    /// in its share: the next of its morsels, of how many, and the chunks of the one before not handed on yet
    Share {
        shared: SharedSourceState,
        next: usize,
        count: usize,
        chunks: std::collections::VecDeque<DataChunk>,
    },
    /// in the scan that cannot be split, which the first copy reads
    Whole(SourceState),
    Nothing,
}

impl PhysicalScanSplit {
    /// A profile shows the split with what its scan tells of itself: the bytes it read.
    fn show_scan(&self) {
        if let Some(profiler) = crate::execution::profiler::current() {
            profiler.add_copy(self, self.scan.as_ref());
        }
    }

    /// The runs of the scan's own morsels that are this copy's, where its morsels are the same whoever reads them.
    fn morsels(&self) -> Option<(SharedSourceState, usize)> {
        let (scan, count) = self.scan.parallel_source()?;
        let unit = self.scan.morsel_unit(&scan)?.max(1);
        let morsels: Vec<usize> = (0..count)
            .filter(|morsel| (morsel / unit) % self.partitions == self.partition)
            .collect();
        let count = morsels.len();
        Some((Box::new(SharedScanSplit::Morsels { scan, morsels }), count))
    }
}

impl PhysicalOperator for PhysicalScanSplit {
    fn name(&self) -> &'static str {
        self.scan.name()
    }
    fn explain_details(&self) -> Vec<String> {
        let mut details = self.scan.explain_details();
        // what a profile shows of it is what all splits read: each copy of the region reads one
        details.push(format!("Splits: {}", self.partitions));
        details
    }
    fn types(&self) -> &[LogicalType] {
        self.scan.types()
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(match self.parallel_source() {
            Some((shared, count)) => SerialScanSplit::Share {
                shared,
                next: 0,
                count,
                chunks: std::collections::VecDeque::new(),
            },
            None if self.partition == 0 => SerialScanSplit::Whole(self.scan.source_state()),
            None => SerialScanSplit::Nothing,
        })
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        match state.downcast_mut::<SerialScanSplit>().expect("scan split state") {
            SerialScanSplit::Share {
                shared,
                next,
                count,
                chunks,
            } => {
                while chunks.is_empty() && *next < *count {
                    let index = *next;
                    *next += 1;
                    self.parallel_chunks(shared, index, &mut |chunk| {
                        chunks.push_back(chunk);
                        Ok(())
                    })?;
                }
                Ok(chunks.pop_front())
            }
            SerialScanSplit::Whole(scan) => self.scan.get_data(scan),
            SerialScanSplit::Nothing => Ok(None),
        }
    }
    fn push_data(
        &self,
        state: &mut SourceState,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Option<Result<bool>> {
        match state.downcast_mut::<SerialScanSplit>().expect("scan split state") {
            SerialScanSplit::Share {
                shared, next, count, ..
            } => {
                if *next >= *count {
                    return Some(Ok(false));
                }
                let index = *next;
                *next += 1;
                Some(self.parallel_chunks(shared, index, emit).map(|()| *next < *count))
            }
            SerialScanSplit::Whole(scan) => self.scan.push_data(scan, emit),
            SerialScanSplit::Nothing => Some(Ok(false)),
        }
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        self.show_scan();
        match self.scan.share_source(self.partition, self.partitions) {
            Ok(Some((scan, count))) => {
                let morsels = (0..count).collect();
                Some((Box::new(SharedScanSplit::Morsels { scan, morsels }), count))
            }
            Ok(None) => self.morsels(),
            Err(error) => Some((Box::new(SharedScanSplit::Failed(error)), 1)),
        }
    }
    fn morsel_unit(&self, _state: &SharedSourceState) -> Option<usize> {
        Some(1)
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        match state.downcast_ref().expect("scan split shared state") {
            SharedScanSplit::Morsels { scan, morsels } => self.scan.parallel_chunks(scan, morsels[index], emit),
            SharedScanSplit::Failed(error) => Err(error.clone()),
        }
    }
    fn rows_read(&self) -> Option<u64> {
        self.scan.rows_read()
    }
    fn row_groups_scanned(&self) -> Option<(usize, usize)> {
        self.scan.row_groups_scanned()
    }
    fn files_opened(&self) -> Option<Vec<u32>> {
        self.scan.files_opened()
    }
    fn dynamic_filters(&self) -> Option<String> {
        self.scan.dynamic_filters()
    }
    fn reports_bytes_scanned(&self) -> bool {
        self.scan.reports_bytes_scanned()
    }
    fn planned_filters(&self) -> Vec<String> {
        self.scan.planned_filters()
    }
}

/// Runs a set of fragments, each of which writes one exchange, all at once, and reads the last, a gather, as the rows
/// come. The fragments run on a thread of their own while the query reads, so that no more than the exchanges' caps
/// is held at a time. Its children are one fragment that writes each exchange, which `EXPLAIN` and the profile show;
/// the pipelines of the query stop at it, as it is a source.
#[derive(Debug)]
pub struct PhysicalFragmentGather {
    types: Vec<LogicalType>,
    transport: Arc<dyn ExchangeTransport>,
    /// every exchange of the fragments, with how it opens; the last is the gather
    exchanges: Vec<(ExchangeId, ExchangeSpec)>,
    /// every fragment; the first `shown` write one exchange each
    fragments: Arc<Vec<Box<dyn PhysicalOperator>>>,
    /// the partitions of exchanges that each fragment reads, which nobody reads once it has ended
    reads: Arc<Vec<Vec<(ExchangeId, usize)>>>,
    shown: usize,
    /// the exchange that each shown fragment writes, which says what the work of workers is a copy of
    shown_writes: Arc<Vec<u32>>,
    /// of each fragment after the first `shown`, the one of those it is a copy of: a profile shows the shown one with
    /// what all of its copies did
    copy_of: Vec<usize>,
    /// with workers: they run the envelopes, and `fragments` are only the shown ones, which do not run
    remote: Option<(Arc<dyn Workers>, Arc<Work>)>,
    /// workers that run the fragments unless the rows they read are too many, when `fragments` do
    late: Option<LateWork>,
    /// reads the gather exchange
    reader: PhysicalExchangeSource,
    /// whether a run has the exchanges open: they are opened by one at a time
    running: Arc<AtomicBool>,
    /// whether the last run of a profiled query stopped before its workers said what they did
    uncounted: Arc<AtomicBool>,
}

/// One run of a [`PhysicalFragmentGather`]'s fragments. Dropped before they are done (the query stopped reading, or
/// failed), it fails the exchanges so that the fragments stop, and waits for them; then it closes the exchanges.
struct GatherRun {
    handle: Option<std::thread::JoinHandle<Result<()>>>,
    transport: Arc<dyn ExchangeTransport>,
    exchanges: Vec<ExchangeId>,
    running: Arc<AtomicBool>,
    /// what reads the gather where it is on another transport than that of the plan ([`LateWork`])
    reader: Option<PhysicalExchangeSource>,
    /// whether workers run the fragments
    remote: bool,
}

impl GatherRun {
    /// Waits for the fragments to end, and gives how they went.
    fn finish(&mut self) -> Result<()> {
        match self.handle.take() {
            Some(handle) => handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            None => Ok(()),
        }
    }
}

impl Drop for GatherRun {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            for &id in &self.exchanges {
                self.transport.fail(id, "the rows of the fragments were no longer read");
            }
            // their error is only the echo of the failure above, or one the query no longer asks about
            let _ = handle.join();
        }
        for &id in &self.exchanges {
            self.transport.close(id);
        }
        self.running.store(false, Ordering::Release);
    }
}

/// Where a [`PhysicalFragmentGather`] is in handing on its rows.
struct GatherState {
    run: Option<GatherRun>,
    /// whether the run handed on all its rows
    done: bool,
    /// the state of [`PhysicalFragmentGather::reader`], or of the run's own
    reader: SourceState,
    /// whether it handed on any row, after which the fragments can't run again: their rows come in another order
    given: bool,
    /// how often the fragments ran again because a worker was lost
    retries: usize,
}

/// How often the fragments of a cut run again when a worker is lost. Once: a query that brings down each worker it runs
/// on (it takes all of its memory, say) must not go through the whole cluster, and then this process.
const LOST_WORKER_RETRIES: usize = 1;

impl GatherState {
    /// Whether the fragments, which failed with `error`, may run again: a worker was lost before any row was handed on,
    /// so that nothing above knows of the first run.
    fn may_run_again(&self, run: &GatherRun, error: &pintaildb_common::Error) -> bool {
        run.remote
            && error.kind == pintaildb_common::ErrorKind::Connection
            && !self.given
            && self.retries < LOST_WORKER_RETRIES
    }
}

impl PhysicalFragmentGather {
    /// Opens the exchanges and starts the fragments on a thread of their own.
    fn start(&self) -> Result<GatherRun> {
        if self.running.swap(true, Ordering::AcqRel) {
            return Err(pintaildb_common::Error::new(
                pintaildb_common::ErrorKind::Internal,
                "the fragments of an exchange were run twice at once",
            ));
        }
        let mut run = GatherRun {
            handle: None,
            transport: Arc::clone(&self.transport),
            exchanges: Vec::new(),
            running: Arc::clone(&self.running),
            reader: None,
            remote: false,
        };
        let mut remote = self.remote.clone();
        let mut specs = &self.exchanges;
        if let Some(late) = &self.late
            && let Some(work) = late.work()?
        {
            run.transport = late.workers.transport();
            run.reader = Some(PhysicalExchangeSource {
                types: self.types.clone(),
                transport: Arc::clone(&run.transport),
                id: self.reader.id,
                partition: self.reader.partition,
            });
            specs = &late.exchanges;
            remote = Some((Arc::clone(&late.workers), work));
        }
        run.remote = remote.is_some();
        let exchanges: Vec<ExchangeId> = specs.iter().map(|(id, _)| *id).collect();
        if let Some(profiler) = crate::execution::profiler::current()
            && remote.is_none()
        {
            for (copy, &of) in self.fragments[self.shown..].iter().zip(&self.copy_of) {
                profiler.add_copy(self.fragments[of].as_ref(), copy.as_ref());
            }
        }
        for (id, spec) in specs {
            run.transport.open(*id, *spec)?;
            run.exchanges.push(*id);
        }
        let threads = crate::execution::temporary::current().threads();
        let context = FragmentContext::capture();
        let (transport, fragments) = (Arc::clone(&run.transport), Arc::clone(&self.fragments));
        let reads = Arc::clone(&self.reads);
        let interrupt = pintaildb_common::interrupt::state();
        let own = workers::for_fragments();
        let (shown_writes, uncounted) = (Arc::clone(&self.shown_writes), Arc::clone(&self.uncounted));
        uncounted.store(false, Ordering::Relaxed);
        let handle = std::thread::Builder::new()
            .name("pintaildb-fragments".into())
            .spawn(move || {
                let run = || {
                    if let Some((workers, work)) = remote {
                        // workers in this process read files as the statement does, and log that where it does
                        let profiler = &context.profiler;
                        let reports = profiler.is_some().then(Reports::default);
                        let ran = with_file_system(context.file_system.clone(), || {
                            with_file_logger(context.file_logger.clone(), || {
                                match workers.run(&work, interrupt.clone(), reports.as_ref())? {
                                    Ran::OnWorkers => Ok(()),
                                    Ran::Nowhere => {
                                        let memory = Arc::clone(&context.memory);
                                        run_here(&work, &transport, memory, &interrupt, reports.as_ref())
                                    }
                                }
                            })
                        });
                        if let (Some(profiler), Some(reports)) = (profiler, reports) {
                            // a run that failed may be run again, and would count twice
                            uncounted.store(ran.is_err(), Ordering::Relaxed);
                            for (at, report) in reports.into_inner().iter().filter(|_| ran.is_ok()) {
                                let writes = work.fragments[*at].writes;
                                if let Some(shown) = shown_writes.iter().position(|&shown| shown == writes) {
                                    profiler.add_report(fragments[shown].as_ref(), report);
                                }
                            }
                        }
                        return ran;
                    }
                    context.enter(|| {
                        let fragments: Vec<Fragment<'_>> = fragments
                            .iter()
                            .zip(reads.iter())
                            .map(|(fragment, reads)| {
                                let transport = &transport;
                                Box::new(move || {
                                    let ran = execute_plan_with(fragment.as_ref(), threads);
                                    for &(id, partition) in reads {
                                        transport.leave(id, partition);
                                    }
                                    ran
                                }) as Fragment<'_>
                            })
                            .collect();
                        run_fragments(transport.as_ref(), &exchanges, fragments)
                    })
                };
                workers::with_threads(own, run)
            })
            .map_err(|e| {
                pintaildb_common::Error::new(
                    pintaildb_common::ErrorKind::Internal,
                    format!("could not start the fragments of an exchange: {e}"),
                )
            })?;
        run.handle = Some(handle);
        Ok(run)
    }
}

impl PhysicalOperator for PhysicalFragmentGather {
    fn name(&self) -> &'static str {
        "FRAGMENT_GATHER"
    }
    fn explain_details(&self) -> Vec<String> {
        let mut details = vec![
            format!("Exchanges: {}", self.exchanges.len()),
            format!("Fragments: {}", self.fragments.len()),
        ];
        if self.uncounted.load(Ordering::Relaxed) {
            details.push("Rows Below: not counted, the query ended before the workers".to_string());
        }
        details
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.fragments[..self.shown]
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(GatherState {
            run: None,
            done: false,
            reader: self.reader.source_state(),
            given: false,
            retries: 0,
        })
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let state = state.downcast_mut::<GatherState>().expect("fragment gather state");
        if state.done {
            return Ok(None);
        }
        loop {
            if state.run.is_none() {
                let run = self.start()?;
                state.reader = run.reader.as_ref().unwrap_or(&self.reader).source_state();
                state.run = Some(run);
            }
            let reader = state.run.as_ref().and_then(|run| run.reader.as_ref());
            let read = reader.unwrap_or(&self.reader).read(&mut state.reader);
            if let Ok(Some(chunk)) = read {
                state.given |= !chunk.is_empty();
                return Ok(Some(chunk));
            }
            // every consumer is done, or the gather exchange failed: the fragments end, and the one that failed says
            // why; the exchanges close as the run goes
            let mut run = state.run.take().expect("started above");
            let ended = run.finish();
            if let Err(lost) = &ended
                && state.may_run_again(&run, lost)
            {
                drop(run);
                pintaildb_common::interrupt::check()?;
                state.retries += 1;
                continue;
            }
            state.done = true;
            drop(run);
            return match (read, ended) {
                (_, Err(failed)) => Err(failed),
                (Err(read), Ok(())) => Err(read),
                (_, Ok(())) => Ok(None),
            };
        }
    }
}
