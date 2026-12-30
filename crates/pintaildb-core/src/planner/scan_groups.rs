//! Which aggregates a Parquet scan works out by group itself (`docs/PARQUET_DECODER.md`), as the plan shows it: the
//! physical plan has the scan do so, and the distributed planner's cost model counts on it.

use super::expression::{BoundExpr, BoundExprKind};
use super::logical::{LogicalOperator, LogicalOperatorKind as K};
use crate::execution::parquet::ParquetScanData;
use crate::function::aggregates::{AggregateKind, takes_totals};
use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};

/// What a scan works out by group for the aggregate above it: the scan's own columns that it groups by, those whose
/// values it adds up, and by aggregate, the one of those it reads (none for `count(*)`).
#[derive(Debug)]
pub(crate) struct ScanGroups<'a> {
    pub groups: Vec<usize>,
    pub values: Vec<usize>,
    pub of_aggregate: Vec<Option<usize>>,
    /// the `ParquetScan`
    pub scan: &'a LogicalOperator,
    pub data: &'a ParquetScanData,
}

/// What the Parquet scan below the aggregate `op` can work out of it by group: of an aggregate of one grouping set,
/// grouped by VARCHAR columns of the scan, of `count(*)`, `count`, `sum` and `avg` of integer or decimal columns of the
/// scan with nothing else to them, over a scan, through projections of its columns, that gives its rows as they are in
/// the files (no filter, no columns of its own). `None` where it is not such an aggregate, or the setting is off. The
/// scan still checks for each file and row group that the columns are as it needs them, and gives the rows otherwise.
///
/// The scan may be split ([`K::ScanSplit`]), as each copy of the aggregate then reads whole row groups;
/// so may the first step of an aggregate in two steps, whose states are the same though it exports them. Not with an
/// exchange between the two: the totals are attached to a chunk by row, and it would deal the rows out without them.
pub(crate) fn scan_groups(op: &LogicalOperator) -> Option<ScanGroups<'_>> {
    let K::Aggregate {
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        ..
    } = &op.kind
    else {
        return None;
    };
    if groups.is_empty() || grouping_sets.len() > 1 || !grouping_functions.is_empty() || op.children.len() != 1 {
        return None;
    }
    let reference = |expr: &BoundExpr| match expr.kind {
        BoundExprKind::Reference(at) => Some(at),
        _ => None,
    };
    // a column, or one widened to a larger integer type (as `sum` of a TINYINT is bound), which adds up the same
    let widened_reference = |expr: &BoundExpr| match &expr.kind {
        BoundExprKind::Cast {
            child, try_cast: false, ..
        } => {
            use PhysicalType::*;
            let width = |ty: &LogicalType| match (ty.id(), ty.physical_type()) {
                (LogicalTypeId::Decimal, _) => None,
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
    let group_columns = groups.iter().map(reference).collect::<Option<Vec<_>>>()?;
    let mut inputs = Vec::with_capacity(aggregates.len());
    for aggregate in aggregates {
        let function = &aggregate.function;
        if aggregate.distinct
            || aggregate.filter.is_some()
            || !aggregate.order_by.is_empty()
            || function.user.is_some()
            || !takes_totals(function.kind)
        {
            return None;
        }
        match (function.kind, aggregate.children.as_slice()) {
            (AggregateKind::CountStar, []) => inputs.push(None),
            (AggregateKind::CountStar, _) => return None,
            (_, [child]) => inputs.push(Some(widened_reference(child)?)),
            _ => return None,
        }
    }
    // down to the scan, through projections of columns, the columns read as those the scan emits
    let mut columns: Vec<usize> = group_columns
        .iter()
        .copied()
        .chain(inputs.iter().flatten().copied())
        .collect();
    let mut below = &op.children[0];
    let scan = loop {
        match &below.kind {
            K::Projection { expressions, .. } if below.children.len() == 1 => {
                columns = columns
                    .iter()
                    .map(|&at| expressions.get(at).and_then(reference))
                    .collect::<Option<Vec<_>>>()?;
                below = &below.children[0];
            }
            // a share of the row groups, its columns those of the scan
            K::ScanSplit { .. } if below.children.len() == 1 => below = &below.children[0],
            K::ParquetScan { scan, .. } => break scan,
            _ => return None,
        }
    };
    if !scan.aggregate_in_scan
        || !scan.native_decoder
        || !scan.filters.is_empty()
        || !scan.extracts.is_empty()
        || !scan.byte_lengths.is_empty()
        || scan.schema.is_some()
        || !scan.hive_overrides.is_empty()
    {
        return None;
    }
    // the scan's own columns: what it emits, of all it has
    let own: Vec<usize> = columns
        .iter()
        .map(|&at| {
            let own = scan
                .output
                .as_ref()
                .map_or(Some(at), |output| output.get(at).copied())?;
            (own < scan.types.len()).then_some(own)
        })
        .collect::<Option<_>>()?;
    let (group_own, input_own) = own.split_at(group_columns.len());
    if group_own
        .iter()
        .any(|&column| scan.types[column].id() != LogicalTypeId::Varchar)
    {
        return None;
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
        use PhysicalType::*;
        matches!(scan.types[column].physical_type(), Int8 | Int16 | Int32 | Int64)
    });
    if !integral {
        return None;
    }
    Some(ScanGroups {
        groups: group_own.to_vec(),
        values,
        of_aggregate,
        scan: below,
        data: scan,
    })
}
