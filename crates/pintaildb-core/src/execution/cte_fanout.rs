// Ported from cpp-baseline/src/execution/operator/set/physical_cte.cpp,
// cpp-baseline/src/execution/operator/scan/physical_column_data_scan.cpp (`BuildPipelines` of a CTE_SCAN) and
// cpp-baseline/src/parallel/pipeline.cpp (`CanUseExternalInput`, `SelectExternalInputCandidates`,
// `ResolveExternalInputs`) @ rust-port-baseline
//
//! How a materialized CTE hands its rows to the pipelines that scan it. A scan's pipeline that can
//! take rows as they come is a direct consumer: the CTE's own pipelines push each of their chunks
//! through it as well, and its rows are never stored for it. The other scans read the stored rows
//! once the CTE is done (materialized consumers).
//!
//! C++ runs pipelines at once, and a direct consumer runs in the threads of the CTE's pipelines.
//! Pipelines run one after another here, so a direct consumer's pipeline runs inside the CTE's
//! pipelines and, at its own turn, only finishes its sink. What it waits for (a hash join's build)
//! then runs before the CTE's pipelines. A consumer that waits for something that waits for the CTE
//! (a join of the CTE with itself) stays materialized, as C++ keeps a consumer in a cycle of the
//! schedule.
//!
//! Not ported: the broadcast exchange (`PipelineBroadcastExchange`), with its buffered consumers
//! that read a bounded buffer while the CTE runs, as they need pipelines that run at once; the
//! order modes and preferred batch sizes of the exchange; the `PhysicalOperator` log entries.

use super::Pipeline;
use super::physical::{ExternalInput, PhysicalMaterializedCte, PhysicalOperator};
use super::temporary;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// The order the pipelines run in, and which of them are direct consumers.
pub(super) struct Schedule {
    pub order: Vec<usize>,
    /// per pipeline, the direct consumers its chunks go to as well (those of the CTE it sinks into)
    pub direct: Vec<Vec<usize>>,
    /// per pipeline, whether it is a direct consumer: its source is not read at its turn
    pub fed: Vec<bool>,
}

fn same(a: &dyn PhysicalOperator, b: &dyn PhysicalOperator) -> bool {
    std::ptr::addr_eq(a as *const dyn PhysicalOperator, b as *const dyn PhysicalOperator)
}

/// The CTE whose rows `pipeline` scans, if it does.
fn scanned_cte(pipeline: &Pipeline<'_>, ctes: &[&PhysicalMaterializedCte]) -> Option<usize> {
    let scan = pipeline.source.as_working_table()?;
    ctes.iter().position(|cte| Arc::ptr_eq(&scan.working, &cte.data))
}

/// `Pipeline::CanUseExternalInput`: a parallel sink that does not depend on the order of its rows,
/// through parallel operators, all of which can take rows pushed from elsewhere.
fn can_use_external_input(pipeline: &Pipeline<'_>) -> bool {
    pipeline.sink.external_input() != ExternalInput::Unsupported
        && pipeline.sink.parallel_sink_input(pipeline.input)
        && pipeline
            .operators
            .iter()
            .all(|op| op.external_input() != ExternalInput::Unsupported && op.parallel_operator())
}

/// `Pipeline::GetExternalInputCost`
fn serialized_fanout(pipeline: &Pipeline<'_>) -> bool {
    std::iter::once(pipeline.sink)
        .chain(pipeline.operators.iter().copied())
        .any(|op| op.external_input() == ExternalInput::SerializedFanout)
}

/// The scans of `cte` below `op`, in the order `CreatePlan` registers them as consumers.
fn consumer_scans<'a>(
    op: &'a dyn PhysicalOperator,
    cte: &PhysicalMaterializedCte,
    scans: &mut Vec<&'a dyn PhysicalOperator>,
) {
    if let Some(scan) = op.as_working_table()
        && Arc::ptr_eq(&scan.working, &cte.data)
    {
        scans.push(op);
    }
    for child in op.children() {
        consumer_scans(child.as_ref(), cte, scans);
    }
}

/// The pipelines of the definition of `cte`.
fn producers(pipelines: &[Pipeline<'_>], cte: &PhysicalMaterializedCte) -> Vec<usize> {
    (0..pipelines.len())
        .filter(|&j| pipelines[j].input == 0 && same(pipelines[j].sink, cte))
        .collect()
}

/// What each pipeline waits for: the pipelines before it into the same sink, those that build the
/// sinks among its operators (a join's build), those into its source if that is a sink, and the
/// pipelines of the CTE it scans.
fn dependencies(pipelines: &[Pipeline<'_>], ctes: &[&PhysicalMaterializedCte]) -> Vec<Vec<usize>> {
    pipelines
        .iter()
        .enumerate()
        .map(|(i, pipeline)| {
            let mut deps: Vec<usize> = (0..i).filter(|&j| same(pipelines[j].sink, pipeline.sink)).collect();
            for (j, other) in pipelines.iter().enumerate() {
                let builds = pipeline
                    .operators
                    .iter()
                    .any(|op| op.is_sink() && same(*op, other.sink));
                let feeds_source = pipeline.source.is_sink() && same(pipeline.source, other.sink);
                if j != i && (builds || feeds_source) {
                    deps.push(j);
                }
            }
            if let Some(cte) = scanned_cte(pipeline, ctes) {
                deps.extend(producers(pipelines, ctes[cte]));
            }
            deps.sort_unstable();
            deps.dedup();
            deps
        })
        .collect()
}

/// Everything `start` waits for, but the CTE it scans: what must be done before the CTE's
/// pipelines run, for them to push into `start`.
fn waits_for(start: usize, deps: &[Vec<usize>], producers: &[usize]) -> Vec<usize> {
    let mut seen = vec![false; deps.len()];
    let mut stack: Vec<usize> = deps[start].iter().copied().filter(|j| !producers.contains(j)).collect();
    while let Some(j) = stack.pop() {
        if std::mem::replace(&mut seen[j], true) {
            continue;
        }
        stack.extend(deps[j].iter().copied());
    }
    (0..deps.len()).filter(|&j| seen[j]).collect()
}

/// A consumer of a CTE (`PipelineExternalInputCandidate`).
struct Consumer {
    pipeline: usize,
    /// `consumer_idx`
    index: usize,
    candidate: bool,
    serialized: bool,
    direct: bool,
}

/// `PipelineBuildState::ResolveExternalInputs`: picks the direct consumers of the CTEs among
/// `pipelines`, and the order that lets their CTEs push into them.
pub(super) fn select(pipelines: &[Pipeline<'_>]) -> Schedule {
    let count = pipelines.len();
    let mut schedule = Schedule {
        order: (0..count).collect(),
        direct: vec![Vec::new(); count],
        fed: vec![false; count],
    };
    let mut ctes: Vec<&PhysicalMaterializedCte> = Vec::new();
    for pipeline in pipelines {
        if let Some(cte) = pipeline.sink.as_materialized_cte()
            && !ctes.iter().any(|c| same(*c, cte))
        {
            ctes.push(cte);
        }
    }
    if ctes.is_empty() {
        return schedule;
    }
    let deps = dependencies(pipelines, &ctes);
    let mut consumers: Vec<Vec<Consumer>> = Vec::new();
    for cte in &ctes {
        let mut scans = Vec::new();
        consumer_scans(cte.children[1].as_ref(), cte, &mut scans);
        let mut list = Vec::new();
        for (index, scan) in scans.iter().enumerate() {
            if let Some(pipeline) = pipelines.iter().position(|p| same(p.source, *scan)) {
                let candidate = can_use_external_input(&pipelines[pipeline]);
                list.push(Consumer {
                    pipeline,
                    index,
                    candidate,
                    serialized: serialized_fanout(&pipelines[pipeline]),
                    direct: false,
                });
            }
        }
        // what reads the rows other than these scans (a subquery's or a lateral join's plan) reads them stored,
        // so the CTE keeps them for all
        let hidden = Arc::strong_count(&cte.data) != 1 + scans.len() || list.len() != scans.len();
        if !cte.exchange || hidden {
            list.iter_mut().for_each(|c| c.candidate = false);
        }
        consumers.push(list);
    }

    // `SelectExternalInputCandidates`: pipelined candidates take the rows as they come; those through a hash
    // join only for a single consumer, or when storing the CTEs would take more than half the memory
    let mut fanouts = Vec::new();
    for (c, list) in consumers.iter_mut().enumerate() {
        let candidates = list.iter().filter(|c| c.candidate).count();
        let materialized = list.len() - candidates;
        let serialized = list.iter().filter(|c| c.candidate && c.serialized).count();
        let stream_serialized = if ctes[c].side_effects {
            true
        } else if serialized == 0 || materialized > 0 {
            false
        } else if candidates == 1 {
            true
        } else {
            fanouts.push(c);
            false
        };
        for consumer in list.iter_mut().filter(|c| c.candidate) {
            consumer.direct = !consumer.serialized || stream_serialized;
        }
    }
    let budget = (temporary::current().limit() / 2) as u64;
    fanouts.sort_by_key(|&c| ctes[c].estimated_size);
    let mut stored = 0u64;
    for c in fanouts {
        if ctes[c].estimated_size <= budget.saturating_sub(stored) {
            stored += ctes[c].estimated_size;
        } else {
            for consumer in consumers[c].iter_mut().filter(|c| c.candidate) {
                consumer.direct = true;
            }
        }
    }

    // a consumer that waits for what waits for the CTE stays materialized (`MATERIALIZED_CYCLE`); what the
    // others wait for runs before the CTE
    for (c, cte) in ctes.iter().enumerate() {
        let producers = producers(pipelines, cte);
        let mut fanout = super::physical::CteFanout {
            resolved: true,
            ..Default::default()
        };
        for consumer in &mut consumers[c] {
            let before = waits_for(consumer.pipeline, &deps, &producers);
            if consumer.direct && before.iter().any(|j| producers.contains(j)) {
                consumer.direct = false;
            }
            if !consumer.direct {
                fanout.materialized += 1;
                continue;
            }
            fanout.direct += 1;
            let first = schedule
                .order
                .iter()
                .position(|j| producers.contains(j))
                .expect("a CTE has a pipeline");
            let (head, tail) = schedule.order.split_at(first);
            let (moved, rest): (Vec<usize>, Vec<usize>) = tail.iter().partition(|j| before.contains(j));
            schedule.order = head.iter().copied().chain(moved).chain(rest).collect();
            schedule.fed[consumer.pipeline] = true;
            for &producer in &producers {
                schedule.direct[producer].push(consumer.pipeline);
            }
            let scan = pipelines[consumer.pipeline]
                .source
                .as_working_table()
                .expect("a CTE scan");
            *scan.direct.lock() = Some(consumer.index);
        }
        cte.store
            .store(fanout.direct == 0 || fanout.materialized > 0, Ordering::Relaxed);
        *cte.fanout.lock() = fanout;
    }
    schedule
}
