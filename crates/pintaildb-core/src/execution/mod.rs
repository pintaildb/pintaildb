// Ported from cpp-baseline/src/execution/physical_plan_generator.cpp, cpp-baseline/src/execution/
// physical_plan/plan_*.cpp and cpp-baseline/src/parallel/{pipeline,meta_pipeline,
// pipeline_executor,executor}.cpp @ rust-port-baseline
//
//! Execution: turning a logical plan into physical operators, splitting those into pipelines
//! (a source, streaming operators, a sink) and running the pipelines in dependency order on
//! the calling thread.

pub mod arrivals;
pub mod art;
pub mod asof_join;
pub mod asof_loop_join;
pub mod catalog_scan;
mod conjunction;
pub mod copy_batch;
pub mod csv;
pub mod csv_sniffer;
pub mod csv_state_machine;
mod csv_writer;
mod cte_fanout;
pub mod exchange;
pub mod expression_executor;
pub mod external_sort;
pub mod file_system;
pub mod glob_scan;
pub mod gpu_aggregate;
pub mod gpu_scan;
pub mod group_table;
pub mod gzip_writer;
mod held_rows;
pub mod in_list;
pub mod interrupt;
pub mod join;
pub mod join_filter;
pub mod json_inference;
pub mod json_scan;
mod json_writer;
pub mod kept_rows;
pub mod match_recognize;
pub mod metric_catalog;
mod morsel_order;
pub mod multi_file;
mod ordered_digests;
mod ordered_partitions;
mod ordered_rows;
pub mod parquet;
pub mod parquet_copy;
mod parquet_pages;
pub mod parquet_schema;
mod parquet_typed;
pub mod parquet_variant;
pub mod parquet_writer;
pub mod physical;
pub mod pivot;
pub mod profiler;
pub mod result_collection;
pub mod result_stream;
mod row_spill;
pub mod scan_read_ahead;
mod shared_groups;
pub mod snapshot;
mod sort_spill;
pub mod temporary;
pub mod tpc_generate;
pub mod user_copy;
pub(crate) mod workers;
pub mod zone_map;

use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};
use parking_lot::Mutex;
use physical::*;
use pintaildb_common::Result;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::vector::DataChunk;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub mod alter;
pub mod constraints;
mod merge;
pub mod random_engine;
mod special_joins;
mod streaming_window;
mod text_copy;
mod upsert;
mod window;
pub use window::set_naive as set_naive_windows;
pub use window::set_streaming as set_streaming_windows;

/// A projection does not compute what is dropped right after it.
fn create_column_select(mut op: LogicalOperator) -> Box<dyn PhysicalOperator> {
    let types = op.types();
    let LogicalOperatorKind::ColumnSelect { keep } = &op.kind else {
        unreachable!("the caller checked")
    };
    let mut child = op.children.remove(0);
    let bindings = child.column_bindings();
    let positions: Vec<usize> = keep
        .iter()
        .map(|binding| {
            bindings
                .iter()
                .position(|b| b == binding)
                .expect("a column of the child")
        })
        .collect();
    if let LogicalOperatorKind::Projection { expressions, .. } = &mut child.kind {
        *expressions = positions.iter().map(|&p| expressions[p].clone()).collect();
        return create_physical(child);
    }
    Box::new(PhysicalColumnSelect {
        types,
        positions,
        children: vec![create_physical(child)],
    })
}

/// `targets` as columns of the operator returned: `child`, under a projection that adds the
/// targets that are not its columns (the collated keys of an ORDER BY or DISTINCT), with the
/// number of columns `child` had when one was added.
fn computed_targets(
    child: Box<dyn PhysicalOperator>,
    targets: Vec<crate::planner::expression::BoundExpr>,
) -> (
    Box<dyn PhysicalOperator>,
    Vec<crate::planner::expression::BoundExpr>,
    Option<usize>,
) {
    use crate::planner::expression::{BoundExpr, BoundExprKind};
    if targets.iter().all(|t| matches!(t.kind, BoundExprKind::Reference(_))) {
        return (child, targets, None);
    }
    let input = child.types().to_vec();
    let mut expressions: Vec<BoundExpr> = input
        .iter()
        .enumerate()
        .map(|(i, ty)| BoundExpr::new(BoundExprKind::Reference(i), ty.clone()))
        .collect();
    let mut keys = Vec::with_capacity(targets.len());
    for target in targets {
        if matches!(target.kind, BoundExprKind::Reference(_)) {
            keys.push(target);
        } else {
            let ty = target.return_type.clone();
            keys.push(BoundExpr::new(BoundExprKind::Reference(expressions.len()), ty));
            expressions.push(target);
        }
    }
    let types = expressions.iter().map(|e| e.return_type.clone()).collect();
    let projection = Box::new(PhysicalProjection {
        types,
        expressions,
        children: vec![child],
    });
    (projection, keys, Some(input.len()))
}

/// `op` without the columns [`computed_targets`] added.
fn drop_computed(op: Box<dyn PhysicalOperator>, columns: Option<usize>) -> Box<dyn PhysicalOperator> {
    let Some(columns) = columns else {
        return op;
    };
    Box::new(PhysicalColumnSelect {
        types: op.types()[..columns].to_vec(),
        positions: (0..columns).collect(),
        children: vec![op],
    })
}

/// `PhysicalPlanGenerator::CreatePlan(LogicalDistinct)`: a DISTINCT (ON) as a hash aggregate, grouped by its targets
/// `keys` (columns of `child`), with `first` of the other columns of its output (the first `columns` of `child`, or
/// all of them), ordered by `orders` for DISTINCT ON ... ORDER BY. It keeps each group once in rows rather than a key
/// and a copy of each row, and runs on threads. Several other columns go into one `first` of a STRUCT of them, so
/// that a group keeps one row and one key of its order, rather than one of each per column. Gives the groups, the
/// aggregates, the aggregate's types and, when its columns are not the output as they are, the expressions of the
/// output over them; `None` where `first` does not bind.
#[allow(clippy::type_complexity)]
fn distinct_aggregate(
    keys: &[BoundExpr],
    orders: &[crate::planner::logical::BoundOrderByNode],
    child: &dyn PhysicalOperator,
    columns: Option<usize>,
) -> Option<(
    Vec<BoundExpr>,
    Vec<BoundAggregate>,
    Vec<pintaildb_common::types::LogicalType>,
    Option<Vec<BoundExpr>>,
)> {
    let input = child.types();
    let output = columns.unwrap_or(input.len());
    let first = crate::function::BuiltinFunctions::get().aggregate("first")?;
    let group_of = |i: usize| {
        keys.iter()
            .position(|k| matches!(k.kind, BoundExprKind::Reference(at) if at == i))
    };
    // the columns of the output that are not groups
    let others: Vec<usize> = (0..output).filter(|&i| group_of(i).is_none()).collect();
    let reference = |i: usize| BoundExpr::new(BoundExprKind::Reference(i), input[i].clone());
    let argument = match others.as_slice() {
        [] => None,
        [one] => Some(reference(*one)),
        _ => {
            let names = (0..others.len()).map(|i| format!("c{i}")).collect();
            let fields = others.iter().map(|&i| reference(i)).collect();
            Some(crate::function::nested::bind_struct_pack(names, fields).ok()?)
        }
    };
    let mut types: Vec<pintaildb_common::types::LogicalType> = keys.iter().map(|k| k.return_type.clone()).collect();
    let mut aggregates = Vec::new();
    if let Some(argument) = argument {
        let ty = argument.return_type.clone();
        let mut aggregate =
            crate::function::binder::bind_aggregate_function_unpacked(first, vec![argument], None, false).ok()?;
        aggregate.order_by = orders.iter().map(|o| (o.expr.clone(), o.modifiers)).collect();
        crate::optimizer::optimize_ordered_aggregate(&mut aggregate, keys);
        if aggregate.return_type != ty {
            return None;
        }
        types.push(ty);
        aggregates.push(aggregate);
    }
    // the output: groups as they are, the one other column as it is, or the fields of the STRUCT
    let packed = types
        .get(keys.len())
        .map(|ty| BoundExpr::new(BoundExprKind::Reference(keys.len()), ty.clone()));
    let mut expressions = Vec::with_capacity(output);
    let mut as_is = true;
    for i in 0..output {
        let expression = match group_of(i) {
            Some(group) => BoundExpr::new(BoundExprKind::Reference(group), types[group].clone()),
            None if others.len() == 1 => packed.clone()?,
            None => {
                let field = others.iter().position(|&o| o == i)?;
                crate::function::nested::struct_extract_at_index(packed.clone()?, field)?
            }
        };
        as_is &= matches!(expression.kind, BoundExprKind::Reference(at) if at == i);
        expressions.push(expression);
    }
    let as_is = as_is && expressions.len() == types.len();
    Some((keys.to_vec(), aggregates, types, (!as_is).then_some(expressions)))
}

/// An ORDER BY (or TopN) whose keys may be expressions of its input.
fn order_plan(
    orders: Vec<crate::planner::logical::BoundOrderByNode>,
    top: Option<(u64, u64)>,
    child: Box<dyn PhysicalOperator>,
    dynamic: Option<Arc<join_filter::TopNFilter>>,
) -> Box<dyn PhysicalOperator> {
    let modifiers: Vec<_> = orders.iter().map(|o| o.modifiers).collect();
    let (child, keys, columns) = computed_targets(child, orders.into_iter().map(|o| o.expr).collect());
    let orders = keys
        .into_iter()
        .zip(modifiers)
        .map(|(expr, modifiers)| crate::planner::logical::BoundOrderByNode { modifiers, expr })
        .collect();
    let mut order = PhysicalOrder::new(orders, top, child);
    order.dynamic = dynamic;
    drop_computed(Box::new(order), columns)
}

/// `PhysicalPlanGenerator::CreatePlan`.
pub fn create_plan(op: LogicalOperator) -> Box<dyn PhysicalOperator> {
    create_physical(prepare_plan(op))
}

/// The last steps on the logical plan `op`, whose column bindings are resolved, before its physical plan is made: the
/// filters joins give their probe sides, or with forced exchanges the distributed planner's pass. What
/// [`create_plan`] plans, and what `EXPLAIN` shows of the optimized plan with forced exchanges.
pub fn prepare_plan(mut op: LogicalOperator) -> LogicalOperator {
    // with forced exchanges each copy of a join would set the filter from its own partition: they go without
    use crate::optimizer::distribute_cost::{cluster_profile, plan_nodes};
    let workers = exchange::workers::current();
    let of_this_query = |mut profile: crate::optimizer::distribute_cost::ClusterProfile| {
        let here = exchange::workers::here();
        profile.threads_here = here.threads;
        profile.threads = match exchange::workers::thread_limit() {
            0 => profile.threads,
            limit => profile.threads.min(limit),
        };
        profile.memory_here = here.memory as f64;
        profile.spills_here = here.spills;
        profile
    };
    match exchange::forced::forced_partitions() {
        // the test mode of forced exchanges: the distributed planner's pass splits all it can
        Some(partitions) => op = crate::optimizer::distribute::distribute(op, partitions),
        None => match cluster_profile().or_else(|| workers.as_ref()?.profile().map(of_this_query)) {
            // the cost model says on how many nodes: workers, or without them copies of each fragment in this process
            Some(profile) if op.estimate.is_some() => {
                let (plan, choice) = plan_nodes(op, &profile, |plan| match &workers {
                    // what they can't run goes without exchanges, which would only cost time here
                    Some(workers) if workers.profile().is_some() => {
                        exchange::plan::workers_take(workers.as_ref(), plan)
                    }
                    _ => true,
                });
                op = plan;
                if choice.nodes == 1 {
                    join_filter::push_join_filters(&mut op);
                }
            }
            _ => join_filter::push_join_filters(&mut op),
        },
    }
    op
}

/// Whether plans are made for the distributed planner's pass, which needs their estimates written into them before
/// the column bindings are resolved: with forced exchanges, or when the cost model is on, as it is for workers that
/// come with a profile ([`exchange::workers::with_workers`]).
pub fn distributed_planning() -> bool {
    exchange::forced::forced_partitions().is_some()
        || crate::optimizer::distribute_cost::cluster_profile().is_some()
        || exchange::workers::current().is_some_and(|workers| workers.profile().is_some())
}

/// The physical plan of `op`, as [`prepare_plan`] left it.
pub fn create_prepared_plan(op: LogicalOperator) -> Box<dyn PhysicalOperator> {
    create_physical(op)
}

/// Points the scans of the CTE whose table was `old` at `fresh`, in the plans of subqueries and
/// recursive CTEs too.
fn renew_cte_scans(
    op: &mut LogicalOperator,
    old: *const Mutex<ColumnDataCollection>,
    fresh: &Arc<Mutex<ColumnDataCollection>>,
) {
    match &mut op.kind {
        LogicalOperatorKind::CteRef { data, .. } if Arc::as_ptr(data) == old => *data = fresh.clone(),
        LogicalOperatorKind::RecursiveCte {
            recursive, unresolved, ..
        } => {
            renew_cte_scans(recursive, old, fresh);
            renew_cte_scans(unresolved, old, fresh);
        }
        LogicalOperatorKind::LateralJoin { right, .. } => renew_cte_scans(right, old, fresh),
        _ => {}
    }
    for expr in op.expressions_mut() {
        expr.walk_mut(&mut |e| {
            if let BoundExprKind::Subquery { subquery, .. } = &mut e.kind {
                // the subquery runs again for this table: it has no results yet
                let mut plan = subquery.plan.clone();
                renew_cte_scans(&mut plan, old, fresh);
                let raw = subquery.raw.clone().map(|mut raw| {
                    renew_cte_scans(&mut raw, old, fresh);
                    raw
                });
                *subquery = Arc::new(crate::planner::expression::BoundSubquery {
                    kind: subquery.kind,
                    plan,
                    raw,
                    correlated: subquery.correlated.clone(),
                    levels: subquery.levels,
                    volatile: subquery.volatile,
                    error_on_multiple_rows: subquery.error_on_multiple_rows,
                    row: subquery.row,
                    results: Mutex::default(),
                });
            }
        });
    }
    for child in &mut op.children {
        renew_cte_scans(child, old, fresh);
    }
}

/// `LogicalOperator::EstimateCardinality`: the rows of the tables below, as the operators above
/// them do not reduce them.
fn base_cardinality(op: &LogicalOperator) -> u64 {
    match &op.kind {
        LogicalOperatorKind::Get { table, .. } => table.row_count() as u64,
        LogicalOperatorKind::ExpressionGet { expressions, .. } => expressions.len() as u64,
        LogicalOperatorKind::DummyScan { .. } => 1,
        LogicalOperatorKind::EmptyResult { .. } => 0,
        LogicalOperatorKind::Range { count, .. } => *count,
        LogicalOperatorKind::TopN { limit, .. } => (*limit).min(op.children.first().map_or(0, base_cardinality)),
        LogicalOperatorKind::Limit { limit: Some(limit), .. } => {
            (*limit).min(op.children.first().map_or(0, base_cardinality))
        }
        LogicalOperatorKind::Sample { options } => {
            let child = op.children.first().map_or(0, base_cardinality);
            let size = options.sample_size.parse::<f64>().unwrap_or(0.0);
            if options.is_percentage {
                ((child as f64) * size / 100.0).min(child as f64) as u64
            } else {
                (size as u64).min(child)
            }
        }
        _ => op.children.iter().map(base_cardinality).max().unwrap_or(1),
    }
}

/// `CreatePlan(LogicalProjection)` over a Parquet scan: the scan outputs only the columns read of it
/// (`projection_ids`), so a projection that emits just those in their order, directly over the scan
/// or through a LIMIT, is omitted. Gives the projection's child, the scan narrowed to those columns.
fn omitted_projection(op: &mut LogicalOperator) -> Option<LogicalOperator> {
    use crate::planner::expression::BoundExprKind;
    let LogicalOperatorKind::Projection { expressions, .. } = &op.kind else {
        return None;
    };
    if expressions.is_empty() || op.children.len() != 1 {
        return None;
    }
    let mut scan = &mut op.children[0];
    while matches!(scan.kind, LogicalOperatorKind::Limit { .. }) && scan.children.len() == 1 {
        scan = &mut scan.children[0];
    }
    let LogicalOperatorKind::ParquetScan { scan: data, .. } = &mut scan.kind else {
        return None;
    };
    // a scan that emits only what is read of it (`unused_columns::narrow_parquet_outputs`): the projection forwards
    // all it emits, as it is; otherwise the columns read, of all the scan has, which it then emits
    let (read, types, narrow) = match &data.output {
        Some(output) => ((0..output.len()).collect::<Vec<_>>(), data.emitted_types(), false),
        None => {
            let projected = data.projected.as_ref()?;
            let read: Vec<usize> = (0..projected.len()).filter(|&at| projected[at]).collect();
            (read, data.output_types(), true)
        }
    };
    let forwards = read.len() == expressions.len()
        && expressions.iter().zip(&read).all(|(e, &at)| {
            matches!(e.kind, BoundExprKind::Reference(index) if index == at)
                && e.return_type == types[at]
                && e.return_type.collation() == types[at].collation()
        });
    if !forwards {
        return None;
    }
    if narrow {
        Arc::make_mut(data).output = Some(read);
    }
    Some(op.children.remove(0))
}

/// [`create_plan`] once the join filters are in place.
/// The aggregates C++ updates a state with for a run of rows at once (`GetStateClusterUpdateCallback`), which a
/// partitioned aggregate needs.
const CLUSTER_UPDATE_AGGREGATES: &[&str] = &[
    "count",
    "count_star",
    "min",
    "max",
    "first",
    "last",
    "any_value",
    "arbitrary",
    "sum",
    "sum_no_overflow",
    "product",
    "bit_and",
    "bit_or",
    "bit_xor",
];

/// `CanUsePartitionedAggregate`: one grouping set, no DISTINCT, aggregates of runs of rows, and groups that each
/// file of the scan below has one value of.
fn partitioned_aggregate(op: &LogicalOperator) -> bool {
    let LogicalOperatorKind::Aggregate {
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        ..
    } = &op.kind
    else {
        return false;
    };
    if groups.is_empty() || grouping_sets.len() > 1 || !grouping_functions.is_empty() {
        return false;
    }
    if aggregates
        .iter()
        .any(|a| a.distinct || !CLUSTER_UPDATE_AGGREGATES.contains(&a.function.name.as_str()))
    {
        return false;
    }
    let mut columns = Vec::with_capacity(groups.len());
    for group in groups {
        let crate::planner::expression::BoundExprKind::Reference(at) = group.kind else {
            return false;
        };
        columns.push(at);
    }
    op.children.len() == 1 && single_value_partitions(&op.children[0], columns)
}

/// Has the Parquet scan below the aggregate `op` work out the aggregate by group, for the row groups it can
/// (`docs/PARQUET_DECODER.md`): an aggregate of one grouping set, grouped by columns of the scan, of `count(*)`,
/// `count`, `sum` and `avg` of columns of the scan with nothing else to them, over a scan, through projections of
/// its columns, that gives its rows as they are in the files (no filter, no columns of its own). The scan then gives
/// the totals of a row group by group as rows the aggregate adds into its states; it checks for each file and row
/// group that the columns are as it needs them, and gives the rows otherwise.
///
/// The scan may be split ([`LogicalOperatorKind::ScanSplit`]), as each copy of the aggregate then reads whole row groups;
/// so may the first step of an aggregate in two steps, whose states are the same though it exports them. Not with an
/// exchange between the two: the totals are attached to a chunk by row, and it would deal the rows out without them.
fn aggregate_in_scan(op: &mut LogicalOperator) {
    use crate::planner::expression::BoundExprKind;
    let LogicalOperatorKind::Aggregate {
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        ..
    } = &op.kind
    else {
        return;
    };
    if groups.is_empty() || grouping_sets.len() > 1 || !grouping_functions.is_empty() || op.children.len() != 1 {
        return;
    }
    let reference = |expr: &crate::planner::expression::BoundExpr| match expr.kind {
        BoundExprKind::Reference(at) => Some(at),
        _ => None,
    };
    // a column, or one widened to a larger integer type (as `sum` of a TINYINT is bound), which adds up the same
    let widened_reference = |expr: &crate::planner::expression::BoundExpr| match &expr.kind {
        BoundExprKind::Cast {
            child, try_cast: false, ..
        } => {
            use pintaildb_common::types::PhysicalType::*;
            let width = |ty: &pintaildb_common::types::LogicalType| match (ty.id(), ty.physical_type()) {
                (pintaildb_common::types::LogicalTypeId::Decimal, _) => None,
                (_, Int8) => Some(1),
                (_, Int16) => Some(2),
                (_, Int32) => Some(4),
                (_, Int64) => Some(8),
                _ => None,
            };
            match (width(&child.return_type), width(&expr.return_type)) {
                (Some(from), Some(to)) if from <= to => reference(child),
                _ => None,
            }
        }
        _ => reference(expr),
    };
    let Some(group_columns) = groups.iter().map(reference).collect::<Option<Vec<_>>>() else {
        return;
    };
    let mut inputs = Vec::with_capacity(aggregates.len());
    for aggregate in aggregates {
        let function = &aggregate.function;
        if aggregate.distinct
            || aggregate.filter.is_some()
            || !aggregate.order_by.is_empty()
            || function.user.is_some()
            || !crate::function::aggregates::takes_totals(function.kind)
        {
            return;
        }
        match (function.kind, aggregate.children.as_slice()) {
            (crate::function::aggregates::AggregateKind::CountStar, []) => inputs.push(None),
            (crate::function::aggregates::AggregateKind::CountStar, _) => return,
            (_, [child]) => match widened_reference(child) {
                Some(at) => inputs.push(Some(at)),
                None => return,
            },
            _ => return,
        }
    }
    // down to the scan, through projections of columns, the columns read as those the scan emits
    let mut columns: Vec<usize> = group_columns
        .iter()
        .copied()
        .chain(inputs.iter().flatten().copied())
        .collect();
    let mut below = &mut op.children[0];
    loop {
        match &below.kind {
            LogicalOperatorKind::Projection { expressions, .. } if below.children.len() == 1 => {
                let Some(mapped) = columns
                    .iter()
                    .map(|&at| expressions.get(at).and_then(reference))
                    .collect::<Option<Vec<_>>>()
                else {
                    return;
                };
                columns = mapped;
                below = &mut below.children[0];
            }
            // a share of the row groups, its columns those of the scan
            LogicalOperatorKind::ScanSplit { .. } if below.children.len() == 1 => below = &mut below.children[0],
            LogicalOperatorKind::ParquetScan { .. } => break,
            _ => return,
        }
    }
    let LogicalOperatorKind::ParquetScan { scan, .. } = &mut below.kind else {
        return;
    };
    if !scan.aggregate_in_scan
        || !scan.native_decoder
        || !scan.filters.is_empty()
        || !scan.extracts.is_empty()
        || !scan.byte_lengths.is_empty()
        || scan.schema.is_some()
        || !scan.hive_overrides.is_empty()
    {
        return;
    }
    // the scan's own columns: what it emits, of all it has
    let own: Option<Vec<usize>> = columns
        .iter()
        .map(|&at| {
            let own = scan
                .output
                .as_ref()
                .map_or(Some(at), |output| output.get(at).copied())?;
            (own < scan.types.len()).then_some(own)
        })
        .collect();
    let Some(own) = own else {
        return;
    };
    let (group_own, input_own) = own.split_at(group_columns.len());
    if group_own
        .iter()
        .any(|&column| scan.types[column].id() != pintaildb_common::types::LogicalTypeId::Varchar)
    {
        return;
    }
    let mut values: Vec<usize> = Vec::new();
    let mut input_own = input_own.iter();
    let of_aggregate = inputs
        .iter()
        .map(|input| {
            input.map(|_| {
                let column = *input_own.next().expect("a column for each input");
                match values.iter().position(|&v| v == column) {
                    Some(at) => at,
                    None => {
                        values.push(column);
                        values.len() - 1
                    }
                }
            })
        })
        .collect();
    let integral = values.iter().all(|&column| {
        use pintaildb_common::types::PhysicalType::*;
        matches!(scan.types[column].physical_type(), Int8 | Int16 | Int32 | Int64)
    });
    if !integral {
        return;
    }
    Arc::make_mut(scan).aggregate = Some(Arc::new(parquet::ScanAggregate {
        groups: group_own.to_vec(),
        values,
        of_aggregate,
        rows_only: Default::default(),
    }));
}

/// A value that a projection or an aggregate makes of a column of the Parquet scan below it, a cast from text or a
/// function of it, and that a filter of the scan on that column makes too: the scan puts it out, as it has it for the
/// rows its filter kept, so that it is worked out once for each row. (C++ does so for each comparison of the filter, and
/// again above the scan.)
fn share_filter_values(op: &mut LogicalOperator) {
    if !matches!(
        op.kind,
        LogicalOperatorKind::Projection { .. } | LogicalOperatorKind::Aggregate { .. }
    ) || op.children.len() != 1
    {
        return;
    }
    let LogicalOperatorKind::ParquetScan { scan, .. } = &op.children[0].kind else {
        return;
    };
    if !scan.native_decoder || scan.filters.is_empty() || scan.aggregate.is_some() {
        return;
    }
    // the values of the filters that read one column, of the scan's own columns
    let mut filtered = Vec::new();
    for filter in &scan.filters {
        let mut columns = Vec::new();
        parquet::referenced_columns(filter, &mut columns);
        if let [column] = columns[..]
            && column < scan.types.len()
            && !scan.byte_lengths.contains(&column)
        {
            parquet::values_of_kept_rows(filter, &mut filtered);
        }
    }
    if filtered.is_empty() {
        return;
    }
    let output = scan.output.clone();
    let mut wanted = Vec::new();
    for expr in op.expressions_mut() {
        parquet::shared_values(expr, &mut wanted);
    }
    for value in wanted {
        let at = parquet::shared_value(&value).expect("a shared value");
        let Some(own) = output.as_ref().map_or(Some(at), |output| output.get(at).copied()) else {
            continue;
        };
        let of_scan = parquet::of_column(&value, own);
        if !filtered.iter().any(|other| parquet::same_value(other, &of_scan)) {
            continue;
        }
        // the same value in two places, or within another one: the first put it in the scan, and replaced them all
        let mut left = Vec::new();
        for expr in op.expressions_mut() {
            parquet::shared_values(expr, &mut left);
        }
        if !left.iter().any(|other| parquet::same_value(other, &value)) {
            continue;
        }
        let LogicalOperatorKind::ParquetScan { scan, .. } = &mut op.children[0].kind else {
            unreachable!("checked above");
        };
        let scan = Arc::make_mut(scan);
        let column = scan.output_types().len();
        let name = scan.names.get(own).cloned().unwrap_or_default();
        scan.extracts.push((
            own,
            Arc::new(crate::planner::logical::PushedExtract {
                names: vec![name],
                expression: parquet::of_column(&value, 0),
                variant_path: None,
            }),
        ));
        let to = match &mut scan.output {
            Some(output) => {
                output.push(column);
                output.len() - 1
            }
            None => column,
        };
        for expr in op.expressions_mut() {
            parquet::replace_value(expr, &value, to);
        }
    }
}

/// `HasSingleValuePartitions`: whether each file of the scan below `op` has one value of its output columns
/// `columns`, followed through projections and filters (`MultiFileReader::GetPartitionInfo`: they are hive
/// partitions).
fn single_value_partitions(op: &LogicalOperator, columns: Vec<usize>) -> bool {
    use crate::planner::expression::BoundExprKind;
    match &op.kind {
        LogicalOperatorKind::Projection { expressions, .. } => {
            let mut below = Vec::with_capacity(columns.len());
            for column in columns {
                match expressions.get(column).map(|e| &e.kind) {
                    Some(BoundExprKind::Reference(at)) => below.push(*at),
                    _ => return false,
                }
            }
            op.children.len() == 1 && single_value_partitions(&op.children[0], below)
        }
        LogicalOperatorKind::Filter { .. } => {
            op.children.len() == 1 && single_value_partitions(&op.children[0], columns)
        }
        LogicalOperatorKind::ParquetScan { scan, .. } => columns.iter().all(|&column| {
            let at = match &scan.output {
                Some(output) => output.get(column).copied(),
                None => Some(column),
            };
            at.and_then(|at| scan.hive_column(at)).is_some()
        }),
        _ => false,
    }
}

/// `LogicalOperator::HasSideEffects`
fn has_side_effects(op: &LogicalOperator) -> bool {
    matches!(
        op.kind,
        LogicalOperatorKind::Insert { .. }
            | LogicalOperatorKind::Update { .. }
            | LogicalOperatorKind::Delete { .. }
            | LogicalOperatorKind::MergeInto { .. }
            | LogicalOperatorKind::CopyToFile { .. }
            | LogicalOperatorKind::CopyToParquet { .. }
            | LogicalOperatorKind::UserCopyTo { .. }
    ) || op.children.iter().any(has_side_effects)
}

/// Whether `table` has a foreign key to itself. A row finds the rows that its own statement added in the chunks before
/// its own, so which rows an INSERT takes depends on the size of its chunks, and threads put them into others.
fn references_itself(table: &crate::catalog::TableCatalogEntry) -> bool {
    use crate::catalog::TableConstraint;
    let to_itself = |constraint: &TableConstraint| matches!(constraint, TableConstraint::ForeignKey(key) if key.referenced.is_none());
    table.constraints.iter().any(to_itself)
}

/// The plans that `op` runs while its rows come, once for each round, for each row or value of its input, or when an
/// expression first needs them: they are not among its children.
fn plans_run_later(op: &LogicalOperator) -> Vec<&LogicalOperator> {
    let mut plans = Vec::new();
    match &op.kind {
        LogicalOperatorKind::RecursiveCte { recursive, .. } => plans.push(&**recursive),
        LogicalOperatorKind::LateralJoin { right, .. } => plans.push(&**right),
        _ => {}
    }
    // `expressions` leaves out those of joins
    let conditions = match &op.kind {
        LogicalOperatorKind::Join { conditions, .. }
        | LogicalOperatorKind::DelimJoin { conditions, .. }
        | LogicalOperatorKind::MarkJoin { conditions, .. }
        | LogicalOperatorKind::AsOfJoin { conditions, .. } => conditions.as_slice(),
        _ => &[],
    };
    let sides = conditions
        .iter()
        .flat_map(|condition| [&condition.left, &condition.right]);
    for expr in op.expressions().into_iter().chain(sides) {
        subquery_plans(expr, &mut plans);
    }
    plans
}

/// The plans of the subqueries in `expr`, added to `plans`.
fn subquery_plans<'a>(expr: &'a BoundExpr, plans: &mut Vec<&'a LogicalOperator>) {
    if let BoundExprKind::Subquery { subquery, .. } = &expr.kind {
        plans.push(&subquery.plan);
    }
    for child in expr.children() {
        subquery_plans(child, plans);
    }
}

/// Whether `op` reads `table`, or a transaction's copy of it, in any of its parts.
fn reads_table(op: &LogicalOperator, table: &crate::catalog::TableCatalogEntry) -> bool {
    matches!(&op.kind, LogicalOperatorKind::Get { table: read, .. } if read.lineage == table.lineage)
        || op.children.iter().any(|child| reads_table(child, table))
        || plans_run_later(op).into_iter().any(|plan| reads_table(plan, table))
}

/// Whether `op` reads `table` in a part that can run after its first rows came ([`plans_run_later`]). Its other scans
/// read the rows there were when they started.
fn reads_table_later(op: &LogicalOperator, table: &crate::catalog::TableCatalogEntry) -> bool {
    plans_run_later(op).into_iter().any(|plan| reads_table(plan, table))
        || op.children.iter().any(|child| reads_table_later(child, table))
}

/// Whether `op` writes to a table or a file in any of its parts.
fn writes(op: &LogicalOperator) -> bool {
    has_side_effects(op) || writes_later(op)
}

/// [`writes`] of the plans that `op` and its children run later, which [`has_side_effects`] doesn't look at.
fn writes_later(op: &LogicalOperator) -> bool {
    plans_run_later(op).into_iter().any(writes) || op.children.iter().any(writes_later)
}

/// `ContainsRecursiveCTE` of `CreatePlan(LogicalMaterializedCTE &)`
fn contains_recursive_cte(op: &LogicalOperator) -> bool {
    matches!(op.kind, LogicalOperatorKind::RecursiveCte { .. }) || op.children.iter().any(contains_recursive_cte)
}

/// `EstimateMaterializationSize`: the bytes of the rows of a CTE's definition, by its estimate.
fn materialization_size(definition: &LogicalOperator) -> u64 {
    let width: u64 = definition
        .types()
        .iter()
        .map(|ty| ty.physical_type().size().max(1) as u64)
        .fold(0, u64::saturating_add);
    base_cardinality(definition).saturating_mul(width)
}

/// What [`create_physical`] does with an operator, as [`prepare`] finds it.
enum Prepared {
    /// planned whole, children and all
    Planned(Box<dyn PhysicalOperator>),
    /// a projection that is left out: its child takes its place
    Child(Box<LogicalOperator>),
    /// planned by [`physical_of`] once its children are
    Build(Box<Build>),
}

struct Build {
    kind: LogicalOperatorKind,
    types: Vec<pintaildb_common::types::LogicalType>,
    children: Vec<LogicalOperator>,
    partitioned: bool,
    child_cardinality: u64,
    cte_fanout: Option<(bool, bool, u64)>,
    insert: InsertInput,
}

/// What an INSERT has to know of its query.
#[derive(Clone, Copy, Default)]
struct InsertInput {
    /// whether the query reads the table again while its rows come
    read_again: bool,
    /// whether threads can sink the rows whatever they come from
    on_threads: bool,
}

/// Plans `op` and, first, its children. This is the only frame on the stack for each level of the plan: what is done
/// before and after the children is in [`prepare`], [`gpu_scan::plan`] and [`physical_of`], which are not inlined, as
/// their locals take kilobytes (a chain of 48 EXCEPTs is 237 levels, and the thread of a Rust client has 2 MiB).
pub(crate) fn create_physical(op: LogicalOperator) -> Box<dyn PhysicalOperator> {
    // an aggregate of a table the GPU can scan itself; what it is planned as without one is kept, for where it can't
    let on_gpu = gpu_scan::plan(&op);
    let mut op = op;
    let plan = loop {
        match prepare(op) {
            Prepared::Planned(plan) => break plan,
            Prepared::Child(child) => op = *child,
            Prepared::Build(build) => {
                let Build {
                    kind,
                    types,
                    children,
                    partitioned,
                    child_cardinality,
                    cte_fanout,
                    insert,
                } = *build;
                let mut children: Vec<_> = children.into_iter().map(create_physical).collect();
                tell_columns_read(&kind, &mut children);
                break physical_of(
                    kind,
                    types,
                    children,
                    partitioned,
                    child_cardinality,
                    cte_fanout,
                    insert,
                );
            }
        }
    };
    match on_gpu {
        Some(scan) => scan.over(plan),
        None => plan,
    }
}

/// What [`create_physical`] does with `op` before it plans the children.
#[inline(never)]
fn prepare(mut op: LogicalOperator) -> Prepared {
    if matches!(op.kind, LogicalOperatorKind::ColumnSelect { .. }) {
        return Prepared::Planned(create_column_select(op));
    }
    if matches!(op.kind, LogicalOperatorKind::Exchange { .. }) {
        return Prepared::Planned(exchange::plan::create_exchange(op, create_physical));
    }
    if matches!(op.kind, LogicalOperatorKind::ScanSplit { .. }) {
        return Prepared::Planned(exchange::plan::create_scan_split(op, create_physical));
    }
    // `CreatePlan(LogicalMaterializedCTE &)`: what decides how the CTE hands out its rows
    let cte_fanout = matches!(op.kind, LogicalOperatorKind::MaterializedCte { .. }).then(|| {
        (
            !contains_recursive_cte(&op.children[0]) && !contains_recursive_cte(&op.children[1]),
            has_side_effects(&op.children[0]),
            materialization_size(&op.children[0]),
        )
    });
    if let LogicalOperatorKind::MaterializedCte { data, .. } = &mut op.kind {
        // each run of a plan has a table of its own, as copies of a plan can run at once
        let old = Arc::as_ptr(data);
        let fresh = Arc::new(Mutex::new(ColumnDataCollection::new(data.lock().types().to_vec())));
        *data = fresh.clone();
        renew_cte_scans(&mut op.children[1], old, &fresh);
    }
    if let Some(child) = omitted_projection(&mut op) {
        return Prepared::Child(Box::new(child));
    }
    let types = op.types();
    let partitioned = partitioned_aggregate(&op);
    aggregate_in_scan(&mut op);
    share_filter_values(&mut op);
    // `CreatePlan(LogicalSample)`: a SYSTEM sample of rows keeps them at the rate of their number
    // to the child's estimated rows
    let child_cardinality = match &op.kind {
        LogicalOperatorKind::Sample { .. } => op.children.first().map_or(0, base_cardinality),
        _ => 0,
    };
    let insert = match &op.kind {
        LogicalOperatorKind::Insert {
            table,
            returning,
            on_conflict,
            ..
        } => InsertInput {
            read_again: op.children.iter().any(|child| reads_table_later(child, table)),
            on_threads: !returning
                && on_conflict.is_none()
                && !references_itself(table)
                && !op
                    .children
                    .iter()
                    .any(|child| writes(child) || reads_table(child, table)),
        },
        _ => InsertInput::default(),
    };
    Prepared::Build(Box::new(Build {
        kind: op.kind,
        types,
        children: op.children,
        partitioned,
        child_cardinality,
        cte_fanout,
        insert,
    }))
}

/// Tells the child of a projection or an aggregate which of its columns `kind` reads
/// ([`PhysicalOperator::set_columns_read`]). C++'s `ColumnLifetimeAnalyzer` takes the others out of the joins below.
fn tell_columns_read(kind: &LogicalOperatorKind, children: &mut [Box<dyn PhysicalOperator>]) {
    let [child] = children else {
        return;
    };
    let mut reads = vec![false; child.types().len()];
    let mut read = |expr: &BoundExpr| mark_columns_read(expr, &mut reads);
    match kind {
        LogicalOperatorKind::Projection { expressions, .. } => expressions.iter().for_each(&mut read),
        LogicalOperatorKind::Aggregate { groups, aggregates, .. } => {
            groups.iter().for_each(&mut read);
            for aggregate in aggregates {
                aggregate.children.iter().for_each(&mut read);
                aggregate.filter.iter().for_each(&mut read);
                aggregate.order_by.iter().for_each(|(key, _)| read(key));
                aggregate.distinct_key.iter().for_each(&mut read);
            }
            if groups.is_empty() {
                child.set_columns_summed(&columns_summed(aggregates, child.types()));
            }
        }
        _ => return,
    }
    child.set_columns_read(&reads);
}

/// Which of the columns of `types` nothing but sums and averages of the column itself reads, of `aggregates` without
/// groups: [`crate::function::aggregates::AggregateFunction::update_all`] takes each vector of these at once.
fn columns_summed(
    aggregates: &[crate::planner::expression::BoundAggregate],
    types: &[pintaildb_common::types::LogicalType],
) -> Vec<bool> {
    use crate::function::aggregates::AggregateKind::*;
    use pintaildb_common::types::PhysicalType::{Int16, Int32, Int64};
    let mut summed = vec![false; types.len()];
    let mut read_otherwise = vec![false; types.len()];
    for aggregate in aggregates {
        let plain = aggregate.filter.is_none()
            && !aggregate.distinct
            && aggregate.distinct_key.is_none()
            && aggregate.order_by.is_empty()
            && aggregate.function.user.is_none()
            && matches!(
                aggregate.function.kind,
                SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal
            );
        match aggregate.children.as_slice() {
            [child] if plain && matches!(child.kind, BoundExprKind::Reference(at) if at < types.len()) => {
                mark_columns_read(child, &mut summed);
            }
            children => {
                children.iter().for_each(|e| mark_columns_read(e, &mut read_otherwise));
                aggregate
                    .filter
                    .iter()
                    .chain(&aggregate.distinct_key)
                    .chain(aggregate.order_by.iter().map(|(key, _)| key))
                    .for_each(|e| mark_columns_read(e, &mut read_otherwise));
            }
        }
    }
    (summed.iter().zip(&read_otherwise).zip(types))
        .map(|((&summed, &otherwise), ty)| summed && !otherwise && matches!(ty.physical_type(), Int16 | Int32 | Int64))
        .collect()
}

/// Marks in `reads` the columns `expr` reads of the chunk it is for.
pub(super) fn mark_columns_read(expr: &BoundExpr, reads: &mut [bool]) {
    expr.walk(&mut |e| {
        if let BoundExprKind::Reference(index) = e.kind
            && let Some(read) = reads.get_mut(index)
        {
            *read = true;
        }
    });
}

/// The physical operator of `kind`, over its planned `children`.
#[inline(never)]
fn physical_of(
    kind: LogicalOperatorKind,
    types: Vec<pintaildb_common::types::LogicalType>,
    mut children: Vec<Box<dyn PhysicalOperator>>,
    partitioned: bool,
    child_cardinality: u64,
    cte_fanout: Option<(bool, bool, u64)>,
    insert: InsertInput,
) -> Box<dyn PhysicalOperator> {
    match kind {
        LogicalOperatorKind::Get {
            table,
            column_ids,
            filters,
            zone_filters,
            optional_filters,
            projection,
            index_rows,
            sample,
            extracts,
            ..
        } => {
            let mut filters = filters;
            crate::optimizer::reorder_filter::order_scan_filters(&mut filters);
            // the zones of each vector are checked against a NOT IN list as well
            let filters: Vec<_> = filters.into_iter().map(in_list::with_lookup).collect();
            // a Top-N's filter, whose boundary moves while the scan runs, skips no row groups here
            let all: Vec<_> = filters
                .iter()
                .filter(|f| !matches!(f.kind, crate::planner::expression::BoundExprKind::TopNFilter { .. }))
                .chain(&zone_filters)
                .chain(&optional_filters)
                .cloned()
                .collect();
            Box::new(PhysicalTableScan {
                table: snapshot::ScannedTable::new(table),
                column_ids,
                projection,
                types,
                filter: (!filters.is_empty()).then(|| crate::optimizer::conjunction_of(filters)),
                prune: (!all.is_empty()).then(|| crate::optimizer::conjunction_of(all)),
                index_rows,
                sample,
                extracts,
                rows_read: std::sync::atomic::AtomicU64::new(0),
                groups_read: parking_lot::Mutex::new(None),
                vector_prune: std::sync::OnceLock::new(),
                vector_zones: std::sync::OnceLock::new(),
                summed: Vec::new(),
            })
        }
        LogicalOperatorKind::CsvScan { scan, .. } => Box::new(PhysicalCsvScan { types, scan }),
        LogicalOperatorKind::JsonScan { scan, .. } => Box::new(json_scan::PhysicalJsonScan { types, scan }),
        LogicalOperatorKind::ParquetScan { scan, .. } => {
            // an optional filter only skips row groups (`OptionalFilter`): the rows are filtered elsewhere
            let filter = (!scan.filters.is_empty()).then(|| {
                crate::optimizer::conjunction_of(scan.filters.iter().cloned().map(in_list::with_lookup).collect())
            });
            // the join filters, which have no values yet, skip no row groups here
            let all: Vec<_> = scan
                .filters
                .iter()
                .filter(|f| {
                    !matches!(
                        f.kind,
                        crate::planner::expression::BoundExprKind::JoinFilter { .. }
                            | crate::planner::expression::BoundExprKind::TopNFilter { .. }
                    )
                })
                .chain(&scan.optional_filters)
                .cloned()
                .collect();
            let prune = (!all.is_empty()).then(|| crate::optimizer::conjunction_of(all));
            Box::new(parquet::PhysicalParquetScan {
                types,
                scan,
                filter,
                prune,
                logger: crate::logging::current_file_logger(),
                opened: Default::default(),
                top_n_skipped: Default::default(),
            })
        }
        LogicalOperatorKind::CopyToParquet { path, names, options } => Box::new(
            parquet_copy::PhysicalCopyToParquet::new(types, path, names, options, children),
        ),
        LogicalOperatorKind::UserCopyTo { copy, .. } => Box::new(user_copy::PhysicalUserCopyTo::new(copy, children)),
        LogicalOperatorKind::CopyToFile {
            path,
            names,
            options,
            compression,
        } => Box::new(text_copy::PhysicalCopyToFile::new(
            types,
            path,
            names,
            options,
            children,
            compression,
        )),
        LogicalOperatorKind::Range {
            start,
            increment,
            count,
            ..
        } => Box::new(PhysicalRange {
            types,
            start,
            increment,
            count,
        }),
        LogicalOperatorKind::CreateTableAs {
            schema,
            name,
            columns,
            on_conflict,
        } => {
            let types_of_columns: Vec<_> = columns.iter().map(|c| c.ty.clone()).collect();
            Box::new(PhysicalCreateTableAs {
                types,
                schema,
                table_name: name,
                columns,
                on_conflict,
                children,
                data: Mutex::new(pintaildb_common::column_data::ColumnDataCollection::new(
                    types_of_columns,
                )),
                unlisted: std::sync::OnceLock::new(),
                batches: Default::default(),
                ordered: Mutex::default(),
                parallel_rows: Default::default(),
            })
        }
        LogicalOperatorKind::EmptyResult { .. } => Box::new(PhysicalEmptyResult { types }),
        LogicalOperatorKind::DummyScan { .. } => Box::new(PhysicalDummyScan { types }),
        LogicalOperatorKind::ChunkGet { chunks, .. } => Box::new(PhysicalChunkScan { types, chunks }),
        LogicalOperatorKind::UserTableScan { scan, .. } => Box::new(PhysicalUserTableScan { types, scan }),
        LogicalOperatorKind::ExpressionGet {
            expressions,
            function: None,
            ..
        } if constant_rows(&expressions, &types) => {
            // `CreatePlan(LogicalExpressionGet)`: rows of constants are a collection to scan (`PhysicalColumnDataScan`)
            let mut chunks = Vec::new();
            for rows in expressions.chunks(pintaildb_common::STANDARD_VECTOR_SIZE) {
                let mut columns: Vec<pintaildb_common::vector::Vector> = types
                    .iter()
                    .map(|ty| pintaildb_common::vector::Vector::new(ty.clone(), rows.len()))
                    .collect();
                for (row, expressions) in rows.iter().enumerate() {
                    for (column, expr) in columns.iter_mut().zip(expressions) {
                        let BoundExprKind::Constant(value) = &expr.kind else {
                            unreachable!("checked");
                        };
                        column
                            .set_value(row, value)
                            .expect("a constant fits a vector of its own type");
                    }
                }
                chunks.push(DataChunk::from_columns(columns, rows.len()));
            }
            Box::new(PhysicalChunkScan {
                types,
                chunks: Arc::new(chunks),
            })
        }
        LogicalOperatorKind::ExpressionGet {
            expressions,
            catalog_scan: Some(scan),
            ..
        } => {
            // `SystemCatalogScanner`: the filters keep the rows of what they accept. They can't throw, which the
            // optimizer checked before pushing them, and what fails to evaluate rejects a row.
            let expressions = if scan.filters.is_empty() {
                expressions
            } else {
                catalog_scan::apply(&scan, &expressions).0
            };
            Box::new(PhysicalExpressionScan { types, expressions })
        }
        LogicalOperatorKind::ExpressionGet { expressions, .. } => {
            Box::new(PhysicalExpressionScan { types, expressions })
        }
        LogicalOperatorKind::Filter { expressions } => {
            let mut expressions = expressions;
            // several conditions all have to hold
            let condition = if expressions.len() == 1 {
                expressions.pop().unwrap()
            } else {
                crate::planner::expression::BoundExpr::new(
                    crate::planner::expression::BoundExprKind::Conjunction {
                        and: true,
                        children: expressions,
                    },
                    pintaildb_common::types::LogicalType::BOOLEAN,
                )
            };
            Box::new(PhysicalFilter {
                types,
                test: in_list::equals_with_lookup(condition.clone()),
                condition,
                children,
            })
        }
        LogicalOperatorKind::Aggregate {
            groups,
            aggregates,
            grouping_sets,
            grouping_functions,
            perfect_hash,
            ..
        } => match distinct_in_two_steps(&groups, &aggregates, &grouping_sets, &grouping_functions) {
            Some(argument) => {
                // the groups with each distinct value once, then the aggregates of those
                let mut inner_groups = groups.clone();
                inner_groups.push(argument.clone());
                let inner_types = inner_groups.iter().map(|g| g.return_type.clone()).collect();
                let inner = PhysicalAggregate::new(inner_types, inner_groups, Vec::new(), &[], &[], children);
                let outer_groups = groups
                    .iter()
                    .enumerate()
                    .map(|(i, g)| BoundExpr {
                        alias: g.alias.clone(),
                        ..BoundExpr::new(BoundExprKind::Reference(i), g.return_type.clone())
                    })
                    .collect();
                let value = BoundExpr {
                    alias: argument.alias.clone(),
                    ..BoundExpr::new(BoundExprKind::Reference(groups.len()), argument.return_type.clone())
                };
                let aggregates = aggregates
                    .into_iter()
                    .map(|a| BoundAggregate {
                        children: vec![value.clone()],
                        distinct: false,
                        ..a
                    })
                    .collect();
                Box::new(PhysicalAggregate::new(
                    types,
                    outer_groups,
                    aggregates,
                    &[],
                    &[],
                    vec![Box::new(inner)],
                ))
            }
            None => {
                // `gpu = 'force'`: a GPU adds up the aggregates it can run whole (`gpu_aggregate.rs`)
                let (types, groups, aggregates, children) = if gpu_aggregate::forced()
                    && grouping_sets.len() <= 1
                    && grouping_functions.is_empty()
                    && !partitioned
                {
                    let ranges = perfect_hash.as_ref().filter(|r| r.perfect).map(|r| &r.groups[..]);
                    match gpu_aggregate::plan(types, groups, aggregates, ranges, children) {
                        Ok(gpu) => return gpu,
                        Err(back) => (back.types, back.groups, back.aggregates, back.children),
                    }
                } else {
                    (types, groups, aggregates, children)
                };
                let mut aggregate =
                    PhysicalAggregate::new(types, groups, aggregates, &grouping_sets, &grouping_functions, children);
                match perfect_hash {
                    Some(ranges) if ranges.perfect => aggregate.perfect_hash = Some(ranges.groups),
                    Some(ranges) => {
                        aggregate.dense = Some(ranges.groups);
                        aggregate.most_rows = ranges.most_rows;
                    }
                    None => {}
                }
                aggregate.partitioned = partitioned;
                Box::new(aggregate)
            }
        },
        LogicalOperatorKind::Window { windows, .. } => window::plan(types, windows, children),
        LogicalOperatorKind::Pivot {
            group_count,
            pivot_values,
            aggregates,
            ..
        } => Box::new(pivot::PhysicalPivot::new(
            types,
            group_count,
            &pivot_values,
            &aggregates,
            children,
        )),
        LogicalOperatorKind::MatchRecognize { data, .. } => {
            Box::new(match_recognize::PhysicalMatchRecognize::new(types, data, children))
        }
        LogicalOperatorKind::Order { orders } => order_plan(orders, None, children.remove(0), None),
        LogicalOperatorKind::TopN {
            orders,
            limit,
            offset,
            dynamic,
        } => order_plan(orders, Some((limit, offset)), children.remove(0), dynamic),
        LogicalOperatorKind::Limit { limit, offset, failure } => Box::new(PhysicalLimit {
            types,
            children,
            remaining: Mutex::new((offset, limit)),
            failure: failure.map(|failure| failure.error),
        }),
        LogicalOperatorKind::LimitPercent { percent, offset } => {
            let data = Mutex::new(ColumnDataCollection::new(types.clone()));
            Box::new(PhysicalLimitPercent {
                types,
                percent,
                offset,
                children,
                data,
                buffered: temporary::Buffered::new(pintaildb_common::memory_tag::MemoryTag::ColumnData),
            })
        }
        LogicalOperatorKind::Sample { options } => {
            let rows = (options.method == pintaildb_parser::ast::SampleMethod::System && !options.is_percentage)
                .then(|| options.sample_size.parse::<f64>().unwrap_or(0.0) as u64);
            let mut sample = PhysicalSample::new(options, children.remove(0));
            if let Some(rows) = rows {
                sample.rate = if child_cardinality > 0 {
                    rows as f64 / child_cardinality as f64
                } else {
                    1.0
                };
                // the sample can keep more rows than asked for: a LIMIT stops at them
                let types = sample.types.clone();
                return Box::new(PhysicalLimit {
                    types,
                    children: vec![Box::new(sample)],
                    remaining: Mutex::new((0, Some(rows))),
                    failure: None,
                });
            }
            Box::new(sample)
        }
        // only the optimizer sees the boundary
        LogicalOperatorKind::SecureView {
            view_name,
            pushed_filters,
            ..
        } => Box::new(physical::PhysicalSecureView {
            types,
            view_name,
            pushed_filters,
            children,
        }),
        LogicalOperatorKind::Distinct { targets, orders, .. } => {
            let count = targets.len();
            let modifiers: Vec<_> = orders.iter().map(|o| o.modifiers).collect();
            let expressions = targets.into_iter().chain(orders.into_iter().map(|o| o.expr)).collect();
            let (child, mut keys, columns) = computed_targets(children.remove(0), expressions);
            let orders: Vec<_> = keys
                .split_off(count)
                .into_iter()
                .zip(modifiers)
                .map(|(expr, modifiers)| crate::planner::logical::BoundOrderByNode { modifiers, expr })
                .collect();
            match distinct_aggregate(&keys, &orders, &*child, columns) {
                Some((groups, aggregates, types, expressions)) => {
                    let aggregate = Box::new(PhysicalAggregate::new(types, groups, aggregates, &[], &[], vec![child]));
                    match expressions {
                        Some(expressions) => Box::new(PhysicalProjection {
                            types: expressions.iter().map(|e| e.return_type.clone()).collect(),
                            expressions,
                            children: vec![aggregate],
                        }),
                        None => aggregate,
                    }
                }
                None => drop_computed(Box::new(PhysicalDistinct::new(&keys, &orders, child)), columns),
            }
        }
        LogicalOperatorKind::Delete {
            table,
            returning,
            row_id,
            ..
        } => Box::new(PhysicalDelete::new(types, children, table, returning, *row_id)),
        LogicalOperatorKind::Update {
            table,
            columns,
            returning,
            ..
        } => Box::new(PhysicalUpdate::new(types, children, table, columns, returning)),
        LogicalOperatorKind::MergeInto {
            table,
            actions,
            row_id,
            marker,
            returning,
            ..
        } => {
            let input = Mutex::new(ColumnDataCollection::new(children[0].types().to_vec()));
            let output = Mutex::new(ColumnDataCollection::new(types.clone()));
            Box::new(merge::PhysicalMergeInto {
                types,
                children,
                table,
                actions,
                row_id,
                marker,
                returning,
                input,
                output,
            })
        }
        LogicalOperatorKind::Union { .. } => Box::new(PhysicalUnion::new(types, children)),
        LogicalOperatorKind::RecursiveCte {
            union_all,
            working,
            recurring,
            key,
            recursive,
            ..
        } => Box::new(PhysicalRecursiveCte::new(
            types, children, union_all, working, recurring, key, *recursive,
        )),
        LogicalOperatorKind::WorkingTable { working, .. } => Box::new(PhysicalWorkingTable::new(types, working)),
        LogicalOperatorKind::CteRef { data, .. } => Box::new(PhysicalWorkingTable::new(types, data)),
        LogicalOperatorKind::MaterializedCte {
            name,
            table_index,
            data,
            ..
        } => {
            let mut cte = physical::PhysicalMaterializedCte::new(types, children, name, table_index, data);
            let (exchange, side_effects, estimated_size) = cte_fanout.expect("a materialized CTE");
            cte.exchange = exchange;
            cte.side_effects = side_effects;
            cte.estimated_size = estimated_size;
            Box::new(cte)
        }
        LogicalOperatorKind::DelimGet { delim, .. } => Box::new(PhysicalWorkingTable::new(types, delim)),
        LogicalOperatorKind::DelimJoin {
            join_type,
            conditions,
            predicate,
            delim,
            error_on_multiple_rows,
            ..
        } => Box::new(special_joins::PhysicalDelimJoin::new(
            types,
            join_type,
            conditions,
            predicate,
            delim,
            error_on_multiple_rows,
            children,
        )),
        LogicalOperatorKind::LateralJoin {
            join_type,
            right,
            bindings,
            correlated,
            predicate,
        } => Box::new(PhysicalLateralJoin {
            types,
            children,
            join_type,
            right: *right,
            bindings,
            correlated,
            predicate,
            results: Mutex::default(),
        }),
        LogicalOperatorKind::ExceptIntersect { except, all, keys, .. } => {
            Box::new(PhysicalExceptIntersect::new(types, children, except, all, keys))
        }
        LogicalOperatorKind::Unnest { expressions, .. } => Box::new(PhysicalUnnest {
            types,
            expressions,
            children,
        }),
        LogicalOperatorKind::ColumnSelect { .. } => unreachable!("create_column_select"),
        LogicalOperatorKind::Exchange { .. } => unreachable!("create_exchange"),
        LogicalOperatorKind::ScanSplit { .. } => unreachable!("create_scan_split"),
        // `CreatePlan(LogicalProjection)`: a projection of the child's columns in their order is omitted
        LogicalOperatorKind::Projection { expressions, .. }
            if children[0].types().len() == expressions.len()
                && expressions.iter().enumerate().all(|(at, e)| {
                    matches!(e.kind, BoundExprKind::Reference(index) if index == at)
                        && e.return_type == children[0].types()[at]
                        && e.return_type.collation() == children[0].types()[at].collation()
                }) =>
        {
            children.remove(0)
        }
        LogicalOperatorKind::Projection { expressions, .. } => Box::new(PhysicalProjection {
            types,
            expressions,
            children,
        }),
        LogicalOperatorKind::CrossProduct => Box::new(join::PhysicalCrossProduct::new(types, children)),
        LogicalOperatorKind::Join {
            join_type,
            conditions,
            predicate,
            algorithm,
            error_on_multiple_rows,
        } => {
            let mut join =
                join::PhysicalJoin::for_algorithm(types, join_type, conditions, predicate, algorithm, children);
            join.error_on_multiple_rows = error_on_multiple_rows;
            Box::new(join)
        }
        LogicalOperatorKind::AsOfJoin {
            join_type,
            conditions,
            left,
            op,
            right,
            predicate,
        } => Box::new(asof_join::PhysicalAsOfJoin::new(
            types,
            join_type,
            conditions,
            (left, op, right),
            predicate,
            children,
        )),
        LogicalOperatorKind::PositionalJoin => special_joins::positional_join(types, children),
        LogicalOperatorKind::MarkJoin {
            conditions, predicate, ..
        } if !conditions.is_empty() => Box::new(join::PhysicalJoin::new(
            types,
            pintaildb_parser::ast::JoinType::Mark,
            conditions,
            predicate,
            children,
        )),
        LogicalOperatorKind::MarkJoin { predicate, .. } => {
            Box::new(special_joins::PhysicalMarkJoin::new(types, predicate, children))
        }
        LogicalOperatorKind::Insert {
            table,
            column_index_map,
            returning,
            on_conflict,
            ..
        } => {
            let empty = || Mutex::new(ColumnDataCollection::new(table.types()));
            let (pending, output) = (empty(), empty());
            // an ON CONFLICT keeps them until the end in any case
            let aside =
                (insert.read_again && on_conflict.is_none()).then(|| special_joins::GatheredSide::new(table.types()));
            Box::new(PhysicalInsert {
                types,
                on_threads: insert.on_threads || physical::reads_file(children[0].as_ref()),
                column_index_map,
                children: std::mem::take(&mut children),
                inserted: Mutex::new(0),
                first_new_row: Mutex::new(None),
                returning,
                on_conflict: on_conflict.map(|action| *action),
                aside,
                pending,
                output,
                table,
                batches: Default::default(),
            })
        }
        LogicalOperatorKind::CreateTable {
            schema,
            name,
            columns,
            generated,
            constraints,
            on_conflict,
            type_dependencies,
        } => Box::new(PhysicalCreateTable {
            types,
            schema,
            table_name: name,
            columns,
            generated,
            constraints,
            on_conflict,
            type_dependencies,
        }),
    }
}

/// What a thread of a parallel pipeline had when its sink paused it, to go on with later.
struct Paused {
    local: LocalSinkState,
    states: OperatorStates,
}

/// A pipeline (`Pipeline`): chunks flow from the source through the operators into the sink.
/// Several pipelines can feed one sink, and only the last of them finishes it.
/// `CachingPhysicalOperator::CACHE_THRESHOLD`: output of an operator that caches it, of at most this many rows, is
/// held back.
const CACHE_THRESHOLD: usize = 64;

/// `CachingPhysicalOperator::CanCacheType`: rows of these types can be held back.
fn can_cache_type(ty: &pintaildb_common::types::LogicalType) -> bool {
    use pintaildb_common::types::LogicalTypeId;
    match ty.id() {
        LogicalTypeId::List | LogicalTypeId::Map | LogicalTypeId::Array | LogicalTypeId::Variant => false,
        LogicalTypeId::Struct | LogicalTypeId::Tuple => {
            ty.struct_children().iter().all(|(_, child)| can_cache_type(child))
        }
        _ => true,
    }
}

/// What a pipeline's operators keep from one chunk to the next: each one's state, and for an operator whose
/// output is cached, the rows of its small chunks held back (`CachingOperatorState::cached_chunk`).
struct OperatorStates {
    states: Vec<OperatorState>,
    caches: Vec<Option<OutputCache>>,
}

/// The rows held back of an operator's small chunks of output, copied into a chunk of their own as they come
/// (`AppendToCache`), so that they keep nothing else of the chunks alive.
#[derive(Default)]
struct OutputCache {
    chunk: Option<DataChunk>,
}

impl OutputCache {
    fn rows(&self) -> usize {
        self.chunk.as_ref().map_or(0, DataChunk::len)
    }

    fn append(&mut self, output: &DataChunk) {
        let cache = self.chunk.get_or_insert_with(|| DataChunk::with_room(&output.types()));
        let rows = cache.len();
        for (column, source) in cache.columns_mut().iter_mut().zip(output.columns()) {
            column.copy_range_from(
                source,
                0,
                output.len(),
                rows,
                pintaildb_common::vector::StringCopy::Reference,
            );
        }
        cache.set_len(rows + output.len());
    }

    fn take(&mut self) -> Option<DataChunk> {
        self.chunk.take().filter(|chunk| !chunk.is_empty())
    }
}

struct Pipeline<'a> {
    source: &'a dyn PhysicalOperator,
    operators: Vec<&'a dyn PhysicalOperator>,
    sink: &'a dyn PhysicalOperator,
    /// which of the sink's children this pipeline comes from
    input: usize,
    /// what the batches of its morsels count from: those of a UNION's branches follow one another
    first_batch: usize,
    /// the last pipeline of this input of the sink
    finish_input: bool,
    finalize: bool,
}

impl Pipeline<'_> {
    /// Pushes `chunk` through the operators from `index` on, into `sink`, as many times as each
    /// operator has output for it (`PipelineExecutor::Execute`).
    fn push_into(
        &self,
        chunk: DataChunk,
        index: usize,
        states: &mut OperatorStates,
        sink: &mut dyn FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        interrupt::check()?;
        let profiler = profiler::current();
        let Some(op) = self.operators.get(index) else {
            let (result, time) = profiler::timed(profiler.as_deref(), || sink(&chunk));
            if let Some(profiler) = &profiler {
                profiler.add_time(self.sink, time);
            }
            return result;
        };
        loop {
            let (result, time) = profiler::timed(profiler.as_deref(), || {
                op.execute_stateful(&chunk, &mut states.states[index])
            });
            let (output, result) = result?;
            if let Some(profiler) = &profiler {
                profiler.record(*op, time, &output, false);
            }
            // One input chunk can keep an operator giving output for long, empty chunks too, such as a nested loop
            // join whose pairs all fail its condition, so every call of it is checked (`PipelineExecutor::Execute`
            // checks each time round): a chunk with rows where it goes on, an empty one here.
            if output.is_empty() {
                interrupt::check()?;
            }
            self.pass_on(output, index, states, sink)?;
            // A finished operator wants no more input, which only stops what feeds it: the
            // operators above it still emit the output of the rows it already passed on.
            let finished = self.operators[index + 1..].iter().any(|op| op.is_finished());
            if result == OperatorResult::NeedMoreInput || finished {
                return Ok(());
            }
        }
    }

    fn is_finished(&self) -> bool {
        self.operators.iter().any(|op| op.is_finished())
    }

    /// The states of the operators, with caches of the output of those that cache it where `caching` and the
    /// pipeline allow it (`SelectOperatorCachingMode`): not where something in it can stop before its source is done.
    fn operator_states(&self, caching: bool) -> OperatorStates {
        let caching = caching && !self.operators.iter().any(|op| op.may_stop_early()) && !self.sink.may_stop_early();
        OperatorStates {
            states: self.operators.iter().map(|op| op.operator_state()).collect(),
            caches: self
                .operators
                .iter()
                .map(|op| {
                    (caching && op.caches_output() && op.types().iter().all(can_cache_type)).then(OutputCache::default)
                })
                .collect(),
        }
    }

    /// The output of operator `index` on up. That of an operator whose output is cached, of few rows, is held back
    /// until the rows held back would be more than a vector; a chunk of more rows goes on after them, so that the
    /// rows keep their order (`CachingPhysicalOperator::Execute`, ORDERED).
    fn pass_on(
        &self,
        output: DataChunk,
        index: usize,
        states: &mut OperatorStates,
        sink: &mut dyn FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        if output.is_empty() {
            return Ok(());
        }
        let Some(cache) = states.caches[index].as_mut() else {
            return self.push_into(output, index + 1, states, sink);
        };
        if output.len() <= CACHE_THRESHOLD {
            let full = (cache.rows() + output.len() > pintaildb_common::STANDARD_VECTOR_SIZE)
                .then(|| cache.take())
                .flatten();
            cache.append(&output);
            return match full {
                Some(cached) => self.push_into(cached, index + 1, states, sink),
                None => Ok(()),
            };
        }
        if let Some(cached) = cache.take() {
            self.push_into(cached, index + 1, states, sink)?;
        }
        self.push_into(output, index + 1, states, sink)
    }

    /// The rows the operators hold back, on up, the lowest operator's first.
    fn flush_caches(&self, states: &mut OperatorStates, sink: &mut dyn FnMut(&DataChunk) -> Result<()>) -> Result<()> {
        for index in 0..self.operators.len() {
            if let Some(cached) = states.caches[index].as_mut().and_then(OutputCache::take) {
                self.push_into(cached, index + 1, states, sink)?;
            }
        }
        Ok(())
    }

    /// `PipelineExecutor::FinishProcessing`: what the operators hold back goes on up, into `sink`.
    fn finish_operators(
        &self,
        states: &mut OperatorStates,
        sink: &mut dyn FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        for index in 0..self.operators.len() {
            while !self.is_finished()
                && let Some(chunk) = self.operators[index].final_execute(&mut states.states[index])?
            {
                self.pass_on(chunk, index, states, sink)?;
            }
            // what it held back, after the rest of its output
            if let Some(cached) = states.caches[index].as_mut().and_then(OutputCache::take) {
                self.push_into(cached, index + 1, states, sink)?;
            }
        }
        Ok(())
    }

    /// Pushes a chunk of a CTE's rows through the pipelines of its direct consumers that still want
    /// rows, each into `sink` (`PipelineBroadcastExchange::Push` to direct consumers).
    fn push_direct(
        direct: &[&Pipeline<'_>],
        states: &mut [OperatorStates],
        chunk: &DataChunk,
        sink: &mut dyn FnMut(usize, &Pipeline<'_>, &DataChunk) -> Result<()>,
    ) -> Result<()> {
        let profiler = profiler::current();
        for (position, (consumer, states)) in direct.iter().zip(states.iter_mut()).enumerate() {
            if consumer.is_finished() {
                continue;
            }
            if let Some(profiler) = &profiler {
                profiler.record(consumer.source, std::time::Duration::ZERO, chunk, false);
            }
            consumer.push_into(chunk.clone(), 0, states, &mut |chunk| sink(position, consumer, chunk))?;
        }
        Ok(())
    }

    /// Whether the CTE this pipeline sinks into can stop: none of its rows are kept, and every
    /// consumer it pushes into is finished (`STOP_WHEN_UNCONSUMED`).
    fn unconsumed(&self, direct: &[&Pipeline<'_>]) -> bool {
        !direct.is_empty()
            && self
                .sink
                .as_materialized_cte()
                .is_some_and(|cte| !cte.side_effects && !cte.store.load(Ordering::Relaxed))
            && direct.iter().all(|consumer| consumer.is_finished())
    }

    /// What threads can read, if the whole pipeline can run on them.
    fn parallel_source(&self, threads: usize) -> Option<(SharedSourceState, usize)> {
        if threads < 2
            || !self.sink.parallel_sink_input(self.input)
            || !self.operators.iter().all(|op| op.parallel_operator())
        {
            return None;
        }
        self.source.parallel_source()
    }

    /// `TaskScheduler`: threads claim morsels of the source, and each sinks on its own. Each thread
    /// pushes the rows too through the `direct` consumers of the CTE this pipeline sinks into, with
    /// states of its own; their batches follow those of pipeline `me`.
    ///
    /// A sink can pause its threads (an exchange that holds too many rows, [`PhysicalOperator::pause_local`]): a
    /// thread it asks stops at the end of its morsel and hands back what it has, so that it holds up no worker, and
    /// once every thread of the round is back and the sink can take rows again, the paused ones go on where they
    /// stopped.
    fn run_parallel(
        &self,
        threads: usize,
        shared: SharedSourceState,
        morsels: usize,
        direct: &[&Pipeline<'_>],
        me: usize,
    ) -> Result<()> {
        let base = me << 40;
        // an open-ended source has morsels until one is not there
        let open_ended = self.source.open_ended(&shared);
        let morsels = if open_ended { usize::MAX } else { morsels };
        let exhausted = AtomicBool::new(false);
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let error = Mutex::new(None);
        let memory = temporary::current();
        let query_profiler = profiler::current();
        let interrupt = interrupt::state();
        let paused: Mutex<Vec<Paused>> = Mutex::new(Vec::new());
        let worker = |resume: Option<Paused>| -> Result<()> {
            let (mut local, mut states) = match resume {
                Some(Paused { local, states }) => (local, states),
                None => (self.sink.local_sink_state_input(self.input), self.operator_states(true)),
            };
            let mut consumer_locals: Vec<LocalSinkState> =
                direct.iter().map(|d| d.sink.local_sink_state_input(d.input)).collect();
            let mut consumer_states: Vec<OperatorStates> = direct.iter().map(|d| d.operator_states(false)).collect();
            while !failed.load(Ordering::Relaxed) && !self.unconsumed(direct) && !self.sink.sink_paused() {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= morsels || exhausted.load(Ordering::Relaxed) {
                    break;
                }
                if !open_ended {
                    self.sink.morsel_taken_local(&mut local, morsels - index - 1);
                }
                let profiler = profiler::current();
                let mut started = profiler.as_ref().map(|_| std::time::Instant::now());
                let mut sink = |chunk: &DataChunk| -> Result<()> {
                    self.sink
                        .sink_local_input(self.input, &mut local, self.first_batch + index, chunk)?;
                    Self::push_direct(direct, &mut consumer_states, chunk, &mut |position, d, chunk| {
                        d.sink
                            .sink_local_input(d.input, &mut consumer_locals[position], base + index, chunk)
                    })
                };
                let mut emit = |chunk: DataChunk| -> Result<()> {
                    if let (Some(profiler), Some(started)) = (&profiler, started) {
                        profiler.record(self.source, started.elapsed(), &chunk, profiler::is_scan(self.source));
                    }
                    self.push_into(chunk, 0, &mut states, &mut sink)?;
                    if started.is_some() {
                        started = Some(std::time::Instant::now());
                    }
                    Ok(())
                };
                if open_ended {
                    if !self.source.parallel_morsel(&shared, index, &mut emit)? {
                        exhausted.store(true, Ordering::Relaxed);
                        break;
                    }
                } else {
                    self.source.parallel_chunks(&shared, index, &mut emit)?;
                }
                // the rows held back are of this batch (`PARTITIONED`: a cache spans no two of them)
                self.flush_caches(&mut states, &mut sink)?;
                self.sink.batch_done_local(&mut local, self.first_batch + index)?;
                for (d, consumer_local) in direct.iter().zip(consumer_locals.iter_mut()) {
                    d.sink.batch_done_local(consumer_local, base + index)?;
                }
                // the rows of a CTE's direct consumers follow those of this thread, so only a pipeline without
                // them pauses
                if direct.is_empty() && self.sink.pause_local(&mut local) {
                    paused.lock().push(Paused { local, states });
                    return Ok(());
                }
            }
            if failed.load(Ordering::Relaxed) {
                // another thread failed, or the query was stopped: what this one sank goes with the query, unmerged
                return Ok(());
            }
            // what the consumers' operators hold back, as a batch after all others of this thread (of an open-ended
            // source, after every morsel claimed so far, which are all the morsels there are)
            let last = base
                + if open_ended {
                    next.load(Ordering::Relaxed)
                } else {
                    morsels
                };
            for ((d, mut consumer_local), mut consumer_states) in
                direct.iter().zip(consumer_locals).zip(consumer_states)
            {
                d.finish_operators(&mut consumer_states, &mut |chunk| {
                    d.sink.sink_local_input(d.input, &mut consumer_local, last, chunk)
                })?;
                d.sink.batch_done_local(&mut consumer_local, last)?;
                d.sink.combine_local_input(d.input, consumer_local)?;
            }
            self.sink.combine_local_input(self.input, local)
        };
        let mut round: Vec<Option<Paused>> = (0..threads.min(morsels)).map(|_| None).collect();
        loop {
            let tasks: Vec<_> = round
                .into_iter()
                .map(|resume| {
                    let (worker, failed, error) = (&worker, &failed, &error);
                    let (memory, query_profiler, interrupt) = (&memory, &query_profiler, &interrupt);
                    move || {
                        let run = || {
                            interrupt::with_state(interrupt.clone(), || {
                                temporary::with_memory(Arc::clone(memory), || worker(resume))
                            })
                        };
                        if let Err(failure) = profiler::with_profiler(query_profiler.clone(), run) {
                            failed.store(true, Ordering::Relaxed);
                            error.lock().get_or_insert(failure);
                        }
                    }
                })
                .collect();
            workers::run_all(tasks);
            if failed.load(Ordering::Relaxed) {
                break;
            }
            let waiting = std::mem::take(&mut *paused.lock());
            if !waiting.is_empty() {
                // an exchange that held too many rows paused these threads: they go on where they stopped
                if let Err(failure) = self.sink.wait_resume() {
                    error.lock().get_or_insert(failure);
                    break;
                }
                round = waiting.into_iter().map(Some).collect();
                continue;
            }
            if next.load(Ordering::Relaxed) >= morsels || exhausted.load(Ordering::Relaxed) || self.unconsumed(direct) {
                break;
            }
            // the threads stopped for the reader of a streaming result (`BlockSink`): this thread waits for it, so
            // that the shared threads are free for other queries meanwhile, then gives them the rest
            debug_assert!(direct.is_empty(), "only a result collector pauses its threads");
            self.sink.wait_for_reader()?;
            round = (0..threads.min(morsels)).map(|_| None).collect();
        }
        if let Some(profiler) = &query_profiler {
            profiler.set_rows_scanned(self.source);
        }
        error.into_inner().map_or(Ok(()), Err)
    }

    /// `PipelineExecutor::Execute` + `PipelineFinishEvent` of pipeline `me` of `pipelines`.
    fn run(
        &self,
        threads: usize,
        me: usize,
        pipelines: &[Pipeline<'_>],
        schedule: &cte_fanout::Schedule,
    ) -> Result<()> {
        self.feed(threads, me, pipelines, schedule)?;
        self.finish()
    }

    /// `PipelineFinishEvent`
    fn finish(&self) -> Result<()> {
        if self.finish_input {
            self.sink.finish_input(self.input)?;
        }
        if self.finalize {
            self.sink.finalize()?;
        }
        Ok(())
    }

    /// Whether it can run beside the other branches of a UNION ALL into its sink: a pipeline through a union, of which
    /// nothing has to be built first but a CTE it scans, which runs before all of them. (One through a join would have
    /// the tables of all the branches' joins in memory at once, where each goes once its branch is done.)
    fn is_branch(&self) -> bool {
        !self.source.is_sink()
            && self.operators.iter().any(|op| op.is_union())
            && self
                .operators
                .iter()
                .all(|op| op.parallel_operator() && !op.is_sink() && !op.may_stop_early())
            && self.sink.parallel_sink_input(self.input)
    }

    /// Pipelines into one sink at once, each with what threads share of its source and how many morsels it has: a
    /// thread takes its next morsel from the one of which the fewest were taken, so that those of few large morsels
    /// start first and all end together (C++ has the pipelines of a union in the scheduler at once). Of more branches
    /// than threads, the later ones start as the earlier ones have no more morsels.
    fn run_branches(branches: &[(&Pipeline<'_>, SharedSourceState, usize)], threads: usize) -> Result<()> {
        let Some((first, ..)) = branches.first() else {
            return Ok(());
        };
        let (sink, input) = (first.sink, first.input);
        let total: usize = branches.iter().map(|(_, _, morsels)| morsels).sum();
        let taken = Mutex::new(vec![0_usize; branches.len()]);
        let take = || {
            let mut taken = taken.lock();
            let open = (0..branches.len()).filter(|&at| taken[at] < branches[at].2);
            let at = open.take(threads).min_by_key(|&at| taken[at])?;
            taken[at] += 1;
            Some((at, taken[at] - 1))
        };
        let failed = AtomicBool::new(false);
        let error = Mutex::new(None);
        let memory = temporary::current();
        let query_profiler = profiler::current();
        let interrupt = interrupt::state();
        let worker = || -> Result<()> {
            let mut local = sink.local_sink_state_input(input);
            let mut states: Vec<Option<OperatorStates>> = branches.iter().map(|_| None).collect();
            while !failed.load(Ordering::Relaxed)
                && let Some((at, index)) = take()
            {
                let (branch, shared, _) = &branches[at];
                let states = states[at].get_or_insert_with(|| branch.operator_states(true));
                let batch = branch.first_batch + index;
                let profiler = profiler::current();
                let mut started = profiler.as_ref().map(|_| std::time::Instant::now());
                let mut into_sink =
                    |chunk: &DataChunk| -> Result<()> { sink.sink_local_input(input, &mut local, batch, chunk) };
                let mut emit = |chunk: DataChunk| -> Result<()> {
                    if let (Some(profiler), Some(started)) = (&profiler, started) {
                        profiler.record(
                            branch.source,
                            started.elapsed(),
                            &chunk,
                            profiler::is_scan(branch.source),
                        );
                    }
                    branch.push_into(chunk, 0, states, &mut into_sink)?;
                    if started.is_some() {
                        started = Some(std::time::Instant::now());
                    }
                    Ok(())
                };
                branch.source.parallel_chunks(shared, index, &mut emit)?;
                branch.flush_caches(states, &mut into_sink)?;
                sink.batch_done_local(&mut local, batch)?;
            }
            if failed.load(Ordering::Relaxed) {
                return Ok(());
            }
            sink.combine_local_input(input, local)
        };
        let tasks: Vec<_> = (0..threads.min(total))
            .map(|_| {
                let (worker, failed, error) = (&worker, &failed, &error);
                let (memory, query_profiler, interrupt) = (&memory, &query_profiler, &interrupt);
                move || {
                    let run = || {
                        interrupt::with_state(interrupt.clone(), || temporary::with_memory(Arc::clone(memory), worker))
                    };
                    if let Err(failure) = profiler::with_profiler(query_profiler.clone(), run) {
                        failed.store(true, Ordering::Relaxed);
                        error.lock().get_or_insert(failure);
                    }
                }
            })
            .collect();
        workers::run_all(tasks);
        if let Some(profiler) = &query_profiler {
            branches
                .iter()
                .for_each(|(branch, ..)| profiler.set_rows_scanned(branch.source));
        }
        error.into_inner().map_or(Ok(()), Err)
    }

    /// The rows of pipeline `me` of `pipelines` into its sink. A direct consumer of a CTE got them from the CTE's
    /// pipelines.
    fn feed(
        &self,
        threads: usize,
        me: usize,
        pipelines: &[Pipeline<'_>],
        schedule: &cte_fanout::Schedule,
    ) -> Result<()> {
        let direct: Vec<&Pipeline<'_>> = schedule.direct[me].iter().map(|&j| &pipelines[j]).collect();
        if schedule.fed[me] {
            // fed by the CTE's pipelines
        } else if let Some(source) = self.arriving_source(threads, &direct) {
            self.run_arriving(self.sink.sink_threads(threads), source)?;
        } else if let Some((shared, morsels)) = self.parallel_source(threads) {
            let threads = self.source.source_threads(&shared, self.sink.sink_threads(threads));
            self.run_parallel(threads, shared, morsels, &direct, me)?;
        } else {
            let mut state = self.source.source_state();
            let mut operator_states = self.operator_states(true);
            let mut consumer_states: Vec<OperatorStates> = direct.iter().map(|d| d.operator_states(false)).collect();
            let mut sink = |chunk: &DataChunk| -> Result<()> {
                self.sink.sink_input(self.input, chunk)?;
                Self::push_direct(&direct, &mut consumer_states, chunk, &mut |_, d, chunk| {
                    d.sink.sink_input(d.input, chunk)
                })
            };
            let profiler = profiler::current();
            loop {
                // a source that makes several chunks at a time passes each on as it makes it
                let mut stop = false;
                let mut started = profiler.as_ref().map(|_| std::time::Instant::now());
                let pushed = self.source.push_data(&mut state, &mut |chunk| {
                    if stop {
                        return Ok(());
                    }
                    if let (Some(profiler), Some(started)) = (&profiler, started) {
                        profiler.record(self.source, started.elapsed(), &chunk, profiler::is_scan(self.source));
                    }
                    self.push_into(chunk, 0, &mut operator_states, &mut sink)?;
                    stop = self.is_finished() || self.unconsumed(&direct);
                    if started.is_some() {
                        started = Some(std::time::Instant::now());
                    }
                    Ok(())
                });
                if let Some(more) = pushed {
                    if !more? || stop {
                        break;
                    }
                    continue;
                }
                let (chunk, time) = profiler::timed(profiler.as_deref(), || self.source.get_data(&mut state));
                let Some(chunk) = chunk? else { break };
                if let Some(profiler) = &profiler {
                    profiler.record(self.source, time, &chunk, profiler::is_scan(self.source));
                }
                self.push_into(chunk, 0, &mut operator_states, &mut sink)?;
                if self.is_finished() || self.unconsumed(&direct) {
                    break;
                }
            }
            if let Some(profiler) = &profiler {
                profiler.set_rows_scanned(self.source);
            }
            self.finish_operators(&mut operator_states, &mut sink)?;
            for (d, mut states) in direct.iter().zip(consumer_states) {
                d.finish_operators(&mut states, &mut |chunk| d.sink.sink_input(d.input, chunk))?;
            }
        }
        Ok(())
    }
}

/// Whether the rows of an expression get are constants of its types (`PhysicalExpressionScan::IsFoldable`, of what
/// the binder folded already).
fn constant_rows(rows: &[Vec<BoundExpr>], types: &[pintaildb_common::types::LogicalType]) -> bool {
    !rows.is_empty()
        && rows.iter().all(|row| {
            row.len() == types.len()
                && row.iter().zip(types).all(
                    |(expr, ty)| matches!(&expr.kind, BoundExprKind::Constant(value) if value.logical_type() == ty),
                )
        })
}

/// `MetaPipeline::Build` / `PhysicalOperator::BuildPipelines`: collects, children first, the
/// pipelines that feed `sink` and the ones they depend on.
fn build_pipelines<'a>(sink: &'a dyn PhysicalOperator, pipelines: &mut Vec<Pipeline<'a>>) {
    for input in sink.sink_children() {
        let mut branches = 0;
        build_branch(
            sink,
            input,
            sink.children()[input].as_ref(),
            &[],
            &mut branches,
            pipelines,
        );
        pipelines.last_mut().expect("just added").finish_input = true;
    }
    pipelines.last_mut().expect("just added").finalize = true;
}

/// Whether the rows of a UNION can go on into `sink` through the operators `above` it as its branches give them,
/// rather than being kept: each branch is then a pipeline of its own (`MetaPipeline::CreateUnionPipeline`). It takes a
/// parallel sink that does not depend on the order of its rows (an aggregate), through parallel operators; other sinks
/// get the rows of the branches in their order, from the UNION.
fn streams_union(sink: &dyn PhysicalOperator, input: usize, above: &[&dyn PhysicalOperator]) -> bool {
    use physical::ExternalInput;
    sink.external_input() != ExternalInput::Unsupported
        && sink.parallel_sink_input(input)
        && above
            .iter()
            .all(|op| op.external_input() != ExternalInput::Unsupported && op.parallel_operator())
}

/// The pipelines of the rows of `current`, which go through the operators `above` it, the topmost first, into input
/// `input` of `sink`. `branches` counts the pipelines with a source of their own into that input.
fn build_branch<'a>(
    sink: &'a dyn PhysicalOperator,
    input: usize,
    mut current: &'a dyn PhysicalOperator,
    above: &[&'a dyn PhysicalOperator],
    branches: &mut usize,
    pipelines: &mut Vec<Pipeline<'a>>,
) {
    let mut operators = above.to_vec();
    // walk down through the streaming operators to this pipeline's source
    while !current.is_source() {
        operators.push(current);
        if current.is_sink() {
            // a join: its build side runs first
            build_pipelines(current, pipelines);
        }
        current = current.children()[0].as_ref();
    }
    let pipeline = |source, operators, first_batch| Pipeline {
        source,
        operators,
        sink,
        input,
        first_batch,
        finish_input: false,
        finalize: false,
    };
    if current.is_union() && streams_union(sink, input, &operators) {
        operators.push(current);
        for child in current.children() {
            build_branch(sink, input, child.as_ref(), &operators, branches, pipelines);
        }
    } else {
        if current.is_sink() {
            // the source is also a sink (e.g. INSERT): its own input pipeline runs first
            build_pipelines(current, pipelines);
        }
        let through = operators.iter().rev().copied().collect();
        pipelines.push(pipeline(current, through, *branches << morsel_order::PIPELINE_SHIFT));
        *branches += 1;
    }
    // The rows of RIGHT and FULL joins that nothing matched go through the operators above them, the lowest join's
    // first. Those of a join above a UNION come once, after all its branches.
    for position in (above.len()..operators.len()).rev() {
        if operators[position].has_unmatched_source() {
            let through = operators[..position].iter().rev().copied().collect();
            pipelines.push(pipeline(operators[position], through, 0));
        }
    }
}

/// Runs a plan with resolved column bindings, and returns its rows.
/// The argument of aggregates that are all DISTINCT on the same one, with nothing else that keeps
/// rows apart, which can then run as a grouping by the groups and the argument and then the
/// aggregates without DISTINCT over that: what DISTINCT keeps apart keeps no thread from the work.
pub fn distinct_in_two_steps(
    groups: &[BoundExpr],
    aggregates: &[BoundAggregate],
    grouping_sets: &[BTreeSet<usize>],
    grouping_functions: &[Vec<usize>],
) -> Option<BoundExpr> {
    let all_groups = grouping_sets.is_empty() || (grouping_sets.len() == 1 && grouping_sets[0].len() == groups.len());
    if !all_groups || !grouping_functions.is_empty() || !groups.iter().all(physical::parallel_expression) {
        return None;
    }
    let argument = aggregates.first()?.children.first()?;
    let same = |a: &BoundAggregate| {
        a.distinct
            && a.filter.is_none()
            && a.order_by.is_empty()
            && a.distinct_key.is_none()
            && a.distinct_order.is_empty()
            && a.children.len() == 1
            && format!("{:?}", a.children[0]) == format!("{argument:?}")
    };
    (aggregates.iter().all(same) && physical::parallel_expression(argument)).then(|| argument.clone())
}

/// `OrderPreservationType`: the order the rows of an operator come in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowOrder {
    /// no order at all
    None,
    /// the order of the source, as long as `preserve_insertion_order` is on
    Insertion,
    /// a fixed order, such as that of ORDER BY
    Fixed,
}

/// `PhysicalPlanGenerator::OrderPreservationRecursive` on the logical plan: the first source that does not keep the
/// insertion order decides.
fn row_order(op: &LogicalOperator) -> RowOrder {
    match &op.kind {
        LogicalOperatorKind::Order { .. } | LogicalOperatorKind::TopN { .. } => return RowOrder::Fixed,
        LogicalOperatorKind::Aggregate { groups, .. } if !groups.is_empty() => return RowOrder::None,
        LogicalOperatorKind::Distinct { .. }
        | LogicalOperatorKind::Exchange { .. }
        | LogicalOperatorKind::ScanSplit { .. }
        | LogicalOperatorKind::Join { .. }
        | LogicalOperatorKind::DelimJoin { .. }
        | LogicalOperatorKind::AsOfJoin { .. }
        | LogicalOperatorKind::MarkJoin { .. }
        | LogicalOperatorKind::ExceptIntersect { .. } => return RowOrder::None,
        _ => {}
    }
    // the materialization of a CTE does not count
    let skip = usize::from(matches!(op.kind, LogicalOperatorKind::MaterializedCte { .. }));
    op.children
        .iter()
        .skip(skip)
        .map(row_order)
        .find(|order| *order != RowOrder::Insertion)
        .unwrap_or(RowOrder::Insertion)
}

/// `PhysicalPlanGenerator::CreatePlan(LogicalLimit &)`: whether an OFFSET of the plan skips rows of an order that is
/// not guaranteed, which is worth a warning.
pub fn offset_without_order(op: &LogicalOperator, preserve_insertion_order: bool) -> bool {
    let offset = match &op.kind {
        LogicalOperatorKind::Limit { offset, .. } | LogicalOperatorKind::LimitPercent { offset, .. } => *offset > 0,
        _ => false,
    };
    if offset && let Some(child) = op.children.first() {
        let preserved = match row_order(child) {
            RowOrder::Fixed => true,
            RowOrder::None => false,
            RowOrder::Insertion => preserve_insertion_order,
        };
        if !preserved {
            return true;
        }
    }
    op.children
        .iter()
        .any(|child| offset_without_order(child, preserve_insertion_order))
}

/// What `PhysicalPlanGenerator::CreatePlan` refuses of a logical plan, which nothing before it does: a plan that is
/// only exported (`EXPLAIN (SQL)`) never gets here.
pub fn check_plan(op: &LogicalOperator) -> Result<()> {
    if let LogicalOperatorKind::Sample { options } = &op.kind
        && options.method == pintaildb_parser::ast::SampleMethod::Bernoulli
        && !options.is_percentage
    {
        // `CreatePlan(LogicalSample &)`
        return Err(pintaildb_common::Error::new(
            pintaildb_common::ErrorKind::Parser,
            format!(
                "Sample method {} cannot be used with a discrete sample count, either switch to reservoir sampling \
                 or use a sample_size",
                options.method.name()
            ),
        ));
    }
    op.children.iter().try_for_each(check_plan)
}

pub fn run_plan(plan: LogicalOperator) -> Result<ColumnDataCollection> {
    check_plan(&plan)?;
    let collector = PhysicalResultCollector::new(create_plan(plan));
    // what the statement runs on its own (e.g. statistics) is not part of its profile
    profiler::with_profiler(None, || execute_plan(&collector))?;
    collector.take_result()?.into_memory()
}

/// [`run_plan`] for a plan that is part of the query, on as many threads as the query has.
pub fn run_plan_on_threads(plan: LogicalOperator) -> Result<ColumnDataCollection> {
    check_plan(&plan)?;
    let collector = PhysicalResultCollector::new(create_plan(plan));
    let threads = temporary::current().threads();
    profiler::with_profiler(None, || execute_plan_with(&collector, threads))?;
    collector.take_result()?.into_memory()
}

/// `Executor::Initialize` + `Execute`: runs a plan whose root is a sink.
pub fn execute_plan(root: &dyn PhysicalOperator) -> Result<()> {
    execute_plan_with(root, 1)
}

/// [`execute_plan`], with up to `threads` threads for each pipeline that can use them.
pub fn execute_plan_with(root: &dyn PhysicalOperator, threads: usize) -> Result<()> {
    let mut pipelines = Vec::new();
    build_pipelines(root, &mut pipelines);
    let schedule = cte_fanout::select(&pipelines);
    // `Executor::Initialize`: every sink gets its global state before any pipeline runs; a sink fed by several
    // pipelines is told once for each
    for pipeline in &pipelines {
        pipeline.sink.begin_sink()?;
    }
    let groups = union_branches(&pipelines, &schedule, threads);
    for (at, &index) in schedule.order.iter().enumerate() {
        let Some(group) = groups.iter().find(|group| group.contains(&index)) else {
            pipelines[index].run(threads, index, &pipelines, &schedule)?;
            continue;
        };
        // the branches run where the last of them would have: what each waits for is done by then
        if schedule.order[at + 1..].iter().any(|later| group.contains(later)) {
            continue;
        }
        let mut branches = Vec::new();
        let mut alone = Vec::new();
        for &member in group {
            let branch = &pipelines[member];
            match branch.parallel_source(threads).or_else(|| branch.source.lone_source()) {
                // one that takes fewer threads than there are for the branches runs alone
                Some((shared, morsels))
                    if !branch.source.open_ended(&shared)
                        && branch.source.source_threads(&shared, threads) == threads =>
                {
                    branches.push((member, (branch, shared, morsels)));
                }
                _ => alone.push(member),
            }
        }
        // one alone has nothing to run beside
        if branches.len() < 2 {
            alone.extend(branches.drain(..).map(|(member, _)| member));
            alone.sort_unstable();
        }
        for member in alone {
            pipelines[member].feed(threads, member, &pipelines, &schedule)?;
        }
        let branches: Vec<_> = branches.into_iter().map(|(_, branch)| branch).collect();
        Pipeline::run_branches(&branches, threads)?;
        for &member in group {
            pipelines[member].finish()?;
        }
    }
    Ok(())
}

/// The pipelines that are branches of one UNION ALL and can run at once ([`Pipeline::is_branch`]), two or more each, by
/// index.
fn union_branches(pipelines: &[Pipeline<'_>], schedule: &cte_fanout::Schedule, threads: usize) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    if threads < 2 {
        return groups;
    }
    for (index, pipeline) in pipelines.iter().enumerate() {
        if schedule.fed[index] || !schedule.direct[index].is_empty() || !pipeline.is_branch() {
            continue;
        }
        let same_sink = |group: &&mut Vec<usize>| {
            let first = &pipelines[group[0]];
            std::ptr::addr_eq(first.sink, pipeline.sink) && first.input == pipeline.input
        };
        match groups.iter_mut().find(same_sink) {
            Some(group) => group.push(index),
            None => groups.push(vec![index]),
        }
    }
    groups.retain(|group| group.len() > 1);
    groups
}

pub(crate) use pintaildb_common::prefetch;
