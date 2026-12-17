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
use super::{
    ExchangeId, ExchangeSpec, ExchangeTransport, Fragment, FragmentContext, InMemoryTransport, Partitioning,
    PhysicalExchangeSink, PhysicalExchangeSource, run_fragments,
};
use crate::execution::execute_plan_with;
use crate::execution::physical::{PhysicalOperator, SharedSourceState, SourceState};
use crate::planner::logical::{ExchangePartitioning, ExchangeSource, LogicalOperator, LogicalOperatorKind};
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
        let transport = source
            .location
            .downcast_ref::<Arc<dyn ExchangeTransport>>()
            .expect("a placeholder is bound to the transport of its fragments");
        return Box::new(PhysicalExchangeSource {
            types: source.types.clone(),
            transport: Arc::clone(transport),
            id: ExchangeId {
                query: 0,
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
    let mut fragments = Fragments::new(create);
    let consumers = fragments.instantiate(region);
    if consumers.len() == 1 && fragments.exchanges.is_empty() {
        // nothing below is split: the region runs as it is
        return consumers.into_iter().next().expect("a region has a copy");
    }
    let gather = fragments.open(1, consumers.len());
    fragments.write(consumers, gather, Partitioning::Gather, 1, true);
    let types = fragments.shown[0].types().to_vec();
    let shown = fragments.shown.len();
    let copy_of = fragments
        .rest_writes
        .iter()
        .map(|exchange| {
            let at = fragments.shown_writes.iter().position(|shown| shown == exchange);
            at.expect("every exchange has a shown fragment")
        })
        .collect();
    let mut all = fragments.shown;
    all.extend(fragments.rest);
    Box::new(PhysicalFragmentGather {
        reader: PhysicalExchangeSource {
            types: types.clone(),
            transport: Arc::clone(&fragments.transport),
            id: gather,
            partition: 0,
        },
        types,
        transport: fragments.transport,
        exchanges: fragments.exchanges,
        shown,
        copy_of,
        fragments: Arc::new(all),
        running: Arc::new(AtomicBool::new(false)),
    })
}

/// The fragments of one gather, as they are made.
struct Fragments {
    create: fn(LogicalOperator) -> Box<dyn PhysicalOperator>,
    transport: Arc<dyn ExchangeTransport>,
    /// the transport, as placeholders hold it
    location: Arc<dyn Any + Send + Sync>,
    exchanges: Vec<(ExchangeId, ExchangeSpec)>,
    /// one fragment that writes each exchange, the gather's first: what `EXPLAIN` shows
    shown: Vec<Box<dyn PhysicalOperator>>,
    rest: Vec<Box<dyn PhysicalOperator>>,
    /// the exchange each fragment of `shown` and of `rest` writes
    shown_writes: Vec<u32>,
    rest_writes: Vec<u32>,
}

impl Fragments {
    fn new(create: fn(LogicalOperator) -> Box<dyn PhysicalOperator>) -> Self {
        let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::encoded(forced_encoding()));
        Self {
            create,
            location: Arc::new(Arc::clone(&transport)),
            transport,
            exchanges: Vec::new(),
            shown: Vec::new(),
            rest: Vec::new(),
            shown_writes: Vec::new(),
            rest_writes: Vec::new(),
        }
    }

    fn open(&mut self, partitions: usize, producers: usize) -> ExchangeId {
        let id = ExchangeId {
            query: 0,
            exchange: self.exchanges.len() as u32,
        };
        let spec = ExchangeSpec {
            partitions,
            producers,
            byte_cap: FORCED_BYTE_CAP,
        };
        self.exchanges.push((id, spec));
        id
    }

    /// Makes each of `producers` a fragment that writes exchange `id`.
    fn write(
        &mut self,
        producers: Vec<Box<dyn PhysicalOperator>>,
        id: ExchangeId,
        partitioning: Partitioning,
        partitions: usize,
        first: bool,
    ) {
        for (at, producer) in producers.into_iter().enumerate() {
            let sink = Box::new(PhysicalExchangeSink::new(
                producer,
                Arc::clone(&self.transport),
                id,
                partitioning.clone(),
                partitions,
            ));
            match at {
                0 if first => {
                    self.shown.insert(0, sink);
                    self.shown_writes.insert(0, id.exchange);
                }
                0 => {
                    self.shown.push(sink);
                    self.shown_writes.push(id.exchange);
                }
                _ => {
                    self.rest.push(sink);
                    self.rest_writes.push(id.exchange);
                }
            }
        }
    }

    /// The copies of `region`, one for each partition of the split exchanges at its frontier, or one when there is
    /// none; what those exchanges split becomes fragments that write them.
    fn instantiate(&mut self, mut region: LogicalOperator) -> Vec<Box<dyn PhysicalOperator>> {
        let mut partitions = None;
        self.bind_frontier(&mut region, &mut partitions);
        match partitions {
            None => vec![(self.create)(region)],
            Some(partitions) => (0..partitions)
                .map(|partition| {
                    let mut copy = region.clone();
                    set_partition(&mut copy, partition);
                    (self.create)(copy)
                })
                .collect(),
        }
    }

    /// Replaces each split exchange of the region below `op` with a placeholder of it, which reads partition 0, and
    /// makes the fragments that write it.
    fn bind_frontier(&mut self, op: &mut LogicalOperator, region_partitions: &mut Option<usize>) {
        if let LogicalOperatorKind::ScanSplit { partitions, .. } = op.kind {
            debug_assert!(region_partitions.is_none_or(|p| p == partitions));
            *region_partitions = Some(partitions);
            return;
        }
        let LogicalOperatorKind::Exchange {
            partitioning,
            partitions,
            source: None,
        } = &mut op.kind
        else {
            for child in &mut op.children {
                self.bind_frontier(child, region_partitions);
            }
            return;
        };
        let physical = match partitioning {
            // a gather below starts fragments of its own, which run as one
            ExchangePartitioning::Gather => return,
            ExchangePartitioning::Hash(keys) => Partitioning::Hash(keys.clone()),
            ExchangePartitioning::RoundRobin => Partitioning::RoundRobin,
            ExchangePartitioning::Broadcast => Partitioning::Broadcast,
        };
        let partitions = *partitions;
        debug_assert!(region_partitions.is_none_or(|p| p == partitions));
        *region_partitions = Some(partitions);
        let child = op.children.pop().expect("an exchange has a child");
        let (types, bindings) = (child.types(), child.column_bindings());
        let producers = self.instantiate(child);
        let id = self.open(partitions, producers.len());
        self.write(producers, id, physical, partitions, false);
        if let LogicalOperatorKind::Exchange { source, .. } = &mut op.kind {
            *source = Some(ExchangeSource {
                exchange: id.exchange,
                partition: 0,
                types,
                bindings,
                location: Arc::clone(&self.location),
            });
        }
    }
}

/// Points the placeholders and scan splits of a copy of a region at its partition.
fn set_partition(op: &mut LogicalOperator, partition: usize) {
    match &mut op.kind {
        LogicalOperatorKind::Exchange {
            source: Some(source), ..
        } => source.partition = partition,
        LogicalOperatorKind::ScanSplit { partition: at, .. } => *at = partition,
        _ => {}
    }
    for child in &mut op.children {
        set_partition(child, partition);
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
/// them ([`PhysicalOperator::morsel_unit`]): a run is a row group, or the parts of one. Where they aren't, and where
/// the scan runs on one thread, the first copy reads the whole scan and the others nothing. Every copy decides the
/// same way, as they are copies of one plan.
#[derive(Debug)]
pub struct PhysicalScanSplit {
    scan: Box<dyn PhysicalOperator>,
    partition: usize,
    partitions: usize,
}

/// What the threads of a [`PhysicalScanSplit`] share: the scan's, and the scan's morsel of each of its own.
struct SharedScanSplit {
    scan: SharedSourceState,
    morsels: Vec<usize>,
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
    /// The scan's state for the first copy; none for the others, which read nothing.
    fn source_state(&self) -> SourceState {
        Box::new((self.partition == 0).then(|| self.scan.source_state()))
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let state = state.downcast_mut::<Option<SourceState>>().expect("scan split state");
        match state {
            Some(scan) => self.scan.get_data(scan),
            None => Ok(None),
        }
    }
    fn push_data(
        &self,
        state: &mut SourceState,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Option<Result<bool>> {
        let state = state.downcast_mut::<Option<SourceState>>().expect("scan split state");
        match state {
            Some(scan) => self.scan.push_data(scan, emit),
            None => Some(Ok(false)),
        }
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        let (scan, count) = self.scan.parallel_source()?;
        let unit = self.scan.morsel_unit(&scan)?.max(1);
        let morsels: Vec<usize> = (0..count)
            .filter(|morsel| (morsel / unit) % self.partitions == self.partition)
            .collect();
        let count = morsels.len();
        Some((Box::new(SharedScanSplit { scan, morsels }), count))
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
        let state: &SharedScanSplit = state.downcast_ref().expect("scan split shared state");
        self.scan.parallel_chunks(&state.scan, state.morsels[index], emit)
    }
    fn rows_read(&self) -> Option<u64> {
        self.scan.rows_read()
    }
    fn row_groups_scanned(&self) -> Option<(usize, usize)> {
        self.scan.row_groups_scanned()
    }
    fn files_read(&self) -> Option<usize> {
        self.scan.files_read()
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
    shown: usize,
    /// of each fragment after the first `shown`, the one of those it is a copy of: a profile shows the shown one with
    /// what all of its copies did
    copy_of: Vec<usize>,
    /// reads the gather exchange
    reader: PhysicalExchangeSource,
    /// whether a run has the exchanges open: they are opened by one at a time
    running: Arc<AtomicBool>,
}
/// One run of a [`PhysicalFragmentGather`]'s fragments. Dropped before they are done (the query stopped reading, or
/// failed), it fails the exchanges so that the fragments stop, and waits for them; then it closes the exchanges.
struct GatherRun {
    handle: Option<std::thread::JoinHandle<Result<()>>>,
    transport: Arc<dyn ExchangeTransport>,
    exchanges: Vec<ExchangeId>,
    running: Arc<AtomicBool>,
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
    /// the state of [`PhysicalFragmentGather::reader`]
    reader: SourceState,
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
        let exchanges: Vec<ExchangeId> = self.exchanges.iter().map(|(id, _)| *id).collect();
        if let Some(profiler) = crate::execution::profiler::current() {
            for (copy, &of) in self.fragments[self.shown..].iter().zip(&self.copy_of) {
                profiler.add_copy(self.fragments[of].as_ref(), copy.as_ref());
            }
        }
        let mut run = GatherRun {
            handle: None,
            transport: Arc::clone(&self.transport),
            exchanges: Vec::new(),
            running: Arc::clone(&self.running),
        };
        for (id, spec) in &self.exchanges {
            self.transport.open(*id, *spec)?;
            run.exchanges.push(*id);
        }
        let threads = crate::execution::temporary::current().threads();
        let context = FragmentContext::capture();
        let (transport, fragments) = (Arc::clone(&self.transport), Arc::clone(&self.fragments));
        let handle = std::thread::Builder::new()
            .name("pintaildb-fragments".into())
            .spawn(move || {
                context.enter(|| {
                    let fragments: Vec<Fragment<'_>> = fragments
                        .iter()
                        .map(|fragment| Box::new(move || execute_plan_with(fragment.as_ref(), threads)) as Fragment<'_>)
                        .collect();
                    run_fragments(transport.as_ref(), &exchanges, fragments)
                })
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
        vec![
            format!("Exchanges: {}", self.exchanges.len()),
            format!("Fragments: {}", self.fragments.len()),
        ]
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
        })
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let state = state.downcast_mut::<GatherState>().expect("fragment gather state");
        if state.done {
            return Ok(None);
        }
        if state.run.is_none() {
            state.run = Some(self.start()?);
        }
        let read = self.reader.get_data(&mut state.reader);
        if let Ok(Some(chunk)) = read {
            return Ok(Some(chunk));
        }
        // every consumer is done, or the gather exchange failed: the fragments end, and the one that failed says why;
        // the exchanges close as the run goes
        state.done = true;
        let mut run = state.run.take().expect("started above");
        let ended = run.finish();
        drop(run);
        match (read, ended) {
            (_, Err(failed)) => Err(failed),
            (Err(read), Ok(())) => Err(read),
            (_, Ok(())) => Ok(None),
        }
    }
}
