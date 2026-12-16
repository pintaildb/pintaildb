//! Forced exchanges, a test mode (`docs/DISTRIBUTED.md` §9): with `PINTAILDB_FORCE_EXCHANGE=N` in the environment,
//! every hash aggregate that groups by columns runs as `N` copies, one for each partition of a hash exchange on its
//! group columns, and every hash join as `N` copies over hash exchanges of both sides on its keys, in fragments over
//! the in-memory transport; [`PhysicalFragmentGather`] hands on what they produce as it comes, through a gather
//! exchange. Results must not change: the corpus run in this mode checks the exchange path on real plans before the
//! distributed planner (phase 3) places exchanges itself.

use super::compression::{StreamCompression, gigabits};
use super::{
    ExchangeId, ExchangeSpec, ExchangeTransport, Fragment, FragmentContext, FrameEncoding, InMemoryTransport,
    Partitioning, PhysicalExchangeSink, PhysicalExchangeSource, run_fragments,
};
use crate::execution::execute_plan_with;
use crate::execution::physical::{PhysicalOperator, SourceState};
use crate::function::BuiltinFunctions;
use crate::function::aggregates::export_state;
use crate::function::binder::bind_aggregate_function;
use crate::function::extras::bind_function;
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind};
use crate::planner::logical::JoinCondition;
use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use pintaildb_parser::ast::{ComparisonOp, JoinType};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// The environment variable that turns the mode on, with the number of partitions.
pub const FORCE_EXCHANGE_VARIABLE: &str = "PINTAILDB_FORCE_EXCHANGE";

/// What a forced exchange holds before its producer pauses: small, so that the corpus exercises backpressure, but
/// not so small that pausing dominates: at 64 KiB a join of 100 million rows (pg_lateral.test) took 20 times as long
/// as without exchanges, as the producer's workers paused and resumed every few morsels.
pub const FORCED_BYTE_CAP: usize = 1 << 20;

/// The frames of forced exchanges: encoded, as between machines, so that the corpus exercises the chunk codec on the
/// vectors of real plans. Smaller than the 256 KB of a real transport, so that the corpus's small tables still fill
/// several frames. `PINTAILDB_FORCE_EXCHANGE_LZ4=1` compresses them all; `PINTAILDB_FORCE_EXCHANGE_LINK=G` lets each
/// stream choose, as for a link of `G` Gbit/s ([`StreamCompression::Adaptive`]).
fn forced_encoding() -> FrameEncoding {
    static COMPRESSION: OnceLock<StreamCompression> = OnceLock::new();
    let compression = *COMPRESSION.get_or_init(|| {
        let link = std::env::var("PINTAILDB_FORCE_EXCHANGE_LINK")
            .ok()
            .and_then(|gbit| gbit.trim().parse::<f64>().ok())
            .filter(|gbit| *gbit > 0.0);
        match link {
            Some(gbit) => StreamCompression::Adaptive {
                link_bytes_per_second: gigabits(gbit),
            },
            None if std::env::var("PINTAILDB_FORCE_EXCHANGE_LZ4").is_ok_and(|v| v == "1") => StreamCompression::Lz4,
            None => StreamCompression::None,
        }
    });
    FrameEncoding {
        target_bytes: 64 << 10,
        compression,
    }
}

thread_local! {
    /// what a test sets in place of the environment variable
    static OVERRIDE: Cell<Option<Option<usize>>> = const { Cell::new(None) };
}

/// How many partitions forced exchanges have, or `None` when the mode is off.
pub fn forced_partitions() -> Option<usize> {
    static FROM_ENVIRONMENT: OnceLock<Option<usize>> = OnceLock::new();
    OVERRIDE.with(Cell::get).unwrap_or_else(|| {
        *FROM_ENVIRONMENT.get_or_init(|| {
            std::env::var(FORCE_EXCHANGE_VARIABLE)
                .ok()
                .and_then(|n| n.trim().parse().ok())
                .filter(|&n| n > 0)
        })
    })
}

/// Runs `f` with the mode set to `partitions` on this thread, whatever the environment says.
pub fn with_forced_partitions<T>(partitions: Option<usize>, f: impl FnOnce() -> T) -> T {
    let before = OVERRIDE.with(|o| o.replace(Some(partitions)));
    let result = f();
    OVERRIDE.with(|o| o.set(before));
    result
}

/// The columns a hash aggregate's rows can be partitioned on: its groups, when each is a column of its input and it
/// has one grouping set and no `GROUPING()`. Then every group lands in one partition, and each copy of the aggregate
/// sees all the rows of its groups.
pub fn aggregate_keys(
    groups: &[BoundExpr],
    grouping_sets: &[BTreeSet<usize>],
    grouping_functions: &[Vec<usize>],
) -> Option<Vec<usize>> {
    let one_set = grouping_sets.is_empty() || (grouping_sets.len() == 1 && grouping_sets[0].len() == groups.len());
    if groups.is_empty() || !one_set || !grouping_functions.is_empty() {
        return None;
    }
    groups
        .iter()
        .map(|group| match group.kind {
            BoundExprKind::Reference(column) => Some(column),
            _ => None,
        })
        .collect()
}

/// An aggregate in two phases, as a distributed query runs it: partial copies over pieces of the input export the state
/// of each group, and final copies, one for each partition of the groups, combine the states of a group and finalize
/// them. Built by [`two_phase`].
#[derive(Debug, Clone)]
pub struct TwoPhase {
    /// the aggregates of the partial copies: the same, but each gives its state
    pub partial: Vec<BoundAggregate>,
    /// what the partial copies give: the groups, then the states
    pub partial_types: Vec<LogicalType>,
    /// the groups of the final copies: the group columns of the partial copies
    pub final_groups: Vec<BoundExpr>,
    /// the aggregates of the final copies: `combine_aggr` of each state
    pub combine: Vec<BoundAggregate>,
    /// a projection over a final copy: its groups, then each state finalized
    pub finalize: Vec<BoundExpr>,
}

/// Whether `aggregate` gives the same result whatever order its rows come in, split over several states: of the
/// aggregates C++ marks `NOT_ORDER_DEPENDENT` (as `optimizer/remove_redundant_order.rs` lists them) those whose state
/// is small, `approx_count_distinct` (its sketches merge exactly) and a `sum` or `avg` of integers or decimals, over
/// arguments and a filter that give the same in any order, of types without an alias (a JSON `min` keeps its state as
/// VARCHAR). Sums and averages of floating point values differ in their last digits, `first`, `string_agg`, `list` and
/// the sampling quantiles in what they give, and the exact quantiles keep every row; those run in one phase.
fn order_independent(aggregate: &BoundAggregate) -> bool {
    let volatile = aggregate
        .children
        .iter()
        .chain(&aggregate.filter)
        .any(BoundExpr::is_volatile);
    let aliased =
        aggregate.return_type.alias().is_some() || aggregate.children.iter().any(|c| c.return_type.alias().is_some());
    if volatile || aliased {
        return false;
    }
    let floating = aggregate.children.first().is_some_and(|c| {
        matches!(
            c.return_type.id(),
            pintaildb_common::types::LogicalTypeId::Float | pintaildb_common::types::LogicalTypeId::Double
        )
    });
    match aggregate.function.name.as_str() {
        "count"
        | "count_star"
        | "min"
        | "max"
        | "bool_and"
        | "bool_or"
        | "bit_and"
        | "bit_or"
        | "bit_xor"
        | "approx_count_distinct" => true,
        // not `sum_no_overflow`, which fails when one state adds past BIGINT, as split states don't
        "sum" | "avg" | "mean" => !floating,
        _ => false,
    }
}

/// How a hash aggregate runs in two phases, when it has one grouping set and no `GROUPING()`, and each of its
/// aggregates gives the same result in any order ([`order_independent`]), has no DISTINCT and no ORDER BY, is not
/// itself a state (`EXPORT_STATE`, `combine_aggr`), exports a state, and gives back its result from the state.
pub fn two_phase(
    groups: &[BoundExpr],
    aggregates: &[BoundAggregate],
    grouping_sets: &[BTreeSet<usize>],
    grouping_functions: &[Vec<usize>],
) -> Option<TwoPhase> {
    let one_set = grouping_sets.is_empty() || (grouping_sets.len() == 1 && grouping_sets[0].len() == groups.len());
    if !one_set || !grouping_functions.is_empty() {
        return None;
    }
    let combine_set = BuiltinFunctions::get().aggregate("combine_aggr")?;
    let reference = |column: usize, ty: &LogicalType| BoundExpr::new(BoundExprKind::Reference(column), ty.clone());
    let final_groups: Vec<BoundExpr> = groups
        .iter()
        .enumerate()
        .map(|(i, group)| BoundExpr {
            alias: group.alias.clone(),
            ..reference(i, &group.return_type)
        })
        .collect();
    let mut steps = TwoPhase {
        partial: Vec::with_capacity(aggregates.len()),
        partial_types: groups.iter().map(|g| g.return_type.clone()).collect(),
        final_groups: final_groups.clone(),
        combine: Vec::with_capacity(aggregates.len()),
        finalize: final_groups,
    };
    for (i, aggregate) in aggregates.iter().enumerate() {
        if aggregate.distinct
            || !aggregate.order_by.is_empty()
            || aggregate.function.export.is_some()
            || aggregate.return_type.is_aggregate_state()
            || !order_independent(aggregate)
        {
            return None;
        }
        let arguments: Vec<LogicalType> = aggregate.children.iter().map(|c| c.return_type.clone()).collect();
        // the constants after the first argument (a quantile's fraction, a separator) go into the state, which
        // `finalize` reads them from
        let constants = aggregate
            .children
            .iter()
            .enumerate()
            .map(|(at, child)| match &child.kind {
                BoundExprKind::Constant(value) if at > 0 => Some(value.clone()),
                _ => None,
            })
            .collect();
        let (function, state_type) =
            export_state(&aggregate.function, &aggregate.return_type, &arguments, constants).ok()?;
        if !state_type.is_aggregate_state() {
            return None;
        }
        let state = reference(groups.len() + i, &state_type);
        let combined = bind_aggregate_function(combine_set, vec![state.clone()], None, false).ok()?;
        let finalized = bind_function("finalize", &[], vec![state]).ok()?;
        if combined.return_type != state_type || finalized.return_type != aggregate.return_type {
            return None;
        }
        steps.partial.push(BoundAggregate {
            function: Arc::new(function),
            return_type: state_type.clone(),
            ..aggregate.clone()
        });
        steps.partial_types.push(state_type);
        steps.combine.push(combined);
        steps.finalize.push(finalized);
    }
    Some(steps)
}

/// `child` split by `partitioning` into `partitions`, with `operator` built over each partition.
pub fn partitioned(
    child: Box<dyn PhysicalOperator>,
    partitioning: Partitioning,
    partitions: usize,
    operator: impl Fn(Box<dyn PhysicalOperator>) -> Box<dyn PhysicalOperator>,
) -> Box<dyn PhysicalOperator> {
    partitioned_inputs(vec![(child, partitioning)], partitions, |mut inputs| {
        operator(inputs.remove(0))
    })
}

/// The keys of a hash join that its sides can be partitioned on: the columns of its equality conditions, when the
/// join gives the same rows for each partition of them as for all rows. Not for MARK joins (whether the right side
/// has a NULL decides their NULLs), nor where the join tells a scan below it about its keys (a filter or a bound,
/// which each copy would set from its own partition), nor for keys of different types, which hash differently.
pub fn join_keys(join_type: JoinType, conditions: &[JoinCondition]) -> Option<(Vec<usize>, Vec<usize>)> {
    if matches!(join_type, JoinType::Mark) || conditions.is_empty() {
        return None;
    }
    if conditions.iter().any(|c| c.filter.is_some() || c.bound.is_some()) {
        return None;
    }
    let mut keys = (Vec::new(), Vec::new());
    for condition in conditions {
        if !matches!(
            condition.comparison,
            ComparisonOp::Equal | ComparisonOp::NotDistinctFrom
        ) {
            continue;
        }
        let (BoundExprKind::Reference(left), BoundExprKind::Reference(right)) =
            (&condition.left.kind, &condition.right.kind)
        else {
            continue;
        };
        if condition.left.return_type != condition.right.return_type {
            continue;
        }
        keys.0.push(*left);
        keys.1.push(*right);
    }
    (!keys.0.is_empty()).then_some(keys)
}

/// Each of `inputs` split by its partitioning into `partitions`, through an exchange of its own, with `operator`
/// built over partition `i` of every input, for each `i`.
pub fn partitioned_inputs(
    inputs: Vec<(Box<dyn PhysicalOperator>, Partitioning)>,
    partitions: usize,
    operator: impl Fn(Vec<Box<dyn PhysicalOperator>>) -> Box<dyn PhysicalOperator>,
) -> Box<dyn PhysicalOperator> {
    let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::encoded(forced_encoding()));
    let ids: Vec<ExchangeId> = (0..inputs.len() as u32)
        .map(|exchange| ExchangeId { query: 0, exchange })
        .collect();
    let input_types: Vec<Vec<LogicalType>> = inputs.iter().map(|(child, _)| child.types().to_vec()).collect();
    let producers: Vec<Box<dyn PhysicalOperator>> = inputs
        .into_iter()
        .zip(&ids)
        .map(|((child, partitioning), &id)| {
            Box::new(PhysicalExchangeSink::new(
                child,
                Arc::clone(&transport),
                id,
                partitioning,
                partitions,
            )) as Box<dyn PhysicalOperator>
        })
        .collect();
    let gather = ExchangeId {
        query: 0,
        exchange: ids.len() as u32,
    };
    let consumers: Vec<Box<dyn PhysicalOperator>> = (0..partitions)
        .map(|partition| {
            let sources = ids
                .iter()
                .zip(&input_types)
                .map(|(&id, types)| {
                    Box::new(PhysicalExchangeSource {
                        types: types.clone(),
                        transport: Arc::clone(&transport),
                        id,
                        partition,
                    }) as Box<dyn PhysicalOperator>
                })
                .collect();
            Box::new(PhysicalExchangeSink::new(
                operator(sources),
                Arc::clone(&transport),
                gather,
                Partitioning::Gather,
                1,
            )) as Box<dyn PhysicalOperator>
        })
        .collect();
    let types = consumers[0].types().to_vec();
    Box::new(PhysicalFragmentGather {
        reader: PhysicalExchangeSource {
            types: types.clone(),
            transport: Arc::clone(&transport),
            id: gather,
            partition: 0,
        },
        types,
        transport,
        ids,
        gather,
        partitions,
        producers: Arc::new(producers),
        consumers: Arc::new(consumers),
        running: Arc::new(AtomicBool::new(false)),
    })
}

/// Runs a producer fragment for each input, which writes it into a hash exchange, and one consumer fragment for each
/// partition, which writes what the operator over it gives into a gather exchange; reads the gather exchange as the
/// rows come. The fragments run on a thread of their own while the query reads, so that no more than the exchanges'
/// caps is held at a time. Its children are the producers, which `EXPLAIN` and the profile show; the pipelines of the
/// query stop at it, as it is a source.
#[derive(Debug)]
pub struct PhysicalFragmentGather {
    types: Vec<LogicalType>,
    transport: Arc<dyn ExchangeTransport>,
    /// the hash exchanges, one for each input
    ids: Vec<ExchangeId>,
    /// the exchange the consumers write into, of one partition
    gather: ExchangeId,
    partitions: usize,
    producers: Arc<Vec<Box<dyn PhysicalOperator>>>,
    consumers: Arc<Vec<Box<dyn PhysicalOperator>>>,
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
                "the fragments of a forced exchange were run twice at once",
            ));
        }
        let exchanges: Vec<ExchangeId> = self.ids.iter().copied().chain([self.gather]).collect();
        let mut run = GatherRun {
            handle: None,
            transport: Arc::clone(&self.transport),
            exchanges: Vec::new(),
            running: Arc::clone(&self.running),
        };
        for &id in &self.ids {
            let spec = ExchangeSpec {
                partitions: self.partitions,
                producers: 1,
                byte_cap: FORCED_BYTE_CAP,
            };
            self.transport.open(id, spec)?;
            run.exchanges.push(id);
        }
        let spec = ExchangeSpec {
            partitions: 1,
            producers: self.partitions,
            byte_cap: FORCED_BYTE_CAP,
        };
        self.transport.open(self.gather, spec)?;
        run.exchanges.push(self.gather);
        let threads = crate::execution::temporary::current().threads();
        let context = FragmentContext::capture();
        let (transport, producers, consumers) = (
            Arc::clone(&self.transport),
            Arc::clone(&self.producers),
            Arc::clone(&self.consumers),
        );
        let handle = std::thread::Builder::new()
            .name("pintaildb-fragments".into())
            .spawn(move || {
                context.enter(|| {
                    let fragments: Vec<Fragment<'_>> = producers
                        .iter()
                        .chain(consumers.iter())
                        .map(|fragment| Box::new(move || execute_plan_with(fragment.as_ref(), threads)) as Fragment<'_>)
                        .collect();
                    run_fragments(transport.as_ref(), &exchanges, fragments)
                })
            })
            .map_err(|e| {
                pintaildb_common::Error::new(
                    pintaildb_common::ErrorKind::Internal,
                    format!("could not start the fragments of a forced exchange: {e}"),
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
            format!("Partitions: {}", self.partitions),
            format!("Fragment: {}", self.consumers[0].children()[0].name()),
        ]
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.producers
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
