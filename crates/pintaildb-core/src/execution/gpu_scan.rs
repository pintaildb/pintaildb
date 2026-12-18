//! `PhysicalGpuScan` (`docs/GPU_DESIGN.md`, step G3): a scan, its filter, projections and aggregate that a GPU runs whole
//! over the storage's blocks where they are, without the CPU decoding a row.
//!
//! [`plan`] looks at an aggregate over projections and filters of a table and writes what the GPU has to do as a
//! [`ScanQuery`], or gives up, and the aggregate is planned as ever. What it takes is what `gpu_aggregate.rs` takes
//! (sums the optimizer proved to fit 64 bits, counts, small integer groups), and besides that filters that compare
//! integers, decimals and dates, and groups of a string column, or of any expression of one, by its dictionary.
//!
//! Running it, the CPU walks the row groups the zone maps leave and tells the GPU for each vector of each column where
//! its packed values are ([`crate::catalog::PackedVector`]). Columns stored in a way the GPU does not read (deltas, RLE)
//! and rows in memory are decoded by the CPU into memory the GPU shares. A batch of row groups goes to the GPU while
//! the CPU gathers the next.
//!
//! What only the data tells can still rule the GPU out: NULLs, a string column without a small dictionary, more groups
//! than it has sums for. Then nothing has been given out yet, and the plan made without the GPU runs instead
//! ([`PhysicalGpuScan::fallback`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE, interrupt};
use pintaildb_gpu::device::Gpu;
use pintaildb_gpu::metal_scan::{Batch, Pending, Place};
use pintaildb_gpu::query::{Op, Program};
use pintaildb_gpu::scan::{self, ScanQuery};
use pintaildb_parser::ast::ComparisonOp;

use super::expression_executor::execute;
use super::gpu_aggregate::{compile, copy_i64s, readable, scale, vector_of};
use super::physical::{PhysicalOperator, PhysicalResultCollector, SourceState};
use super::{execute_plan_with, profiler, temporary, workers, zone_map};
use crate::catalog::{PackedColumn, TableCatalogEntry, TableCursor, TableSource};
use crate::planner::expression::{BoundExpr, BoundExprKind};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};

/// Row groups of a batch: about four million rows, over which the cost of a command buffer is small.
const BATCH_GROUPS: usize = 32;
/// Batches the GPU has at once: it runs one while the next waits, and the CPU gathers another.
const IN_FLIGHT: usize = 3;
/// The most strings of a dictionary whose codes are groups.
const MAX_ENTRIES: usize = 256;
/// The most bits of a code of such a dictionary.
const CODE_BITS: u32 = MAX_ENTRIES.ilog2() + 1;
/// What a code no row should have is in a lookup table: a group that is not there, which the counts tell.
const NO_GROUP: u32 = u32::MAX;

/// A column the GPU reads.
#[derive(Debug, Clone)]
struct Input {
    /// of the table
    column: usize,
    /// of a string column, what is grouped by: an expression of the string (`Reference(0)`)
    of_entry: Option<BoundExpr>,
}

/// A group column.
#[derive(Debug, Clone)]
enum Key {
    /// integers from `min`, of this many
    Range { min: i128, count: u32 },
    /// the values of the lookup at this place of [`PhysicalGpuScan::inputs`]
    Entries(usize),
}

#[derive(Debug, Clone, Copy)]
enum Aggregate {
    /// the group's rows: no column has a NULL
    Count,
    /// the sum at this place of [`ScanQuery::sums`]
    Sum(usize),
}

/// What [`plan`] found, over the plan made without a GPU.
pub(super) struct GpuScanPlan {
    types: Vec<LogicalType>,
    table: Arc<TableCatalogEntry>,
    column_ids: Vec<usize>,
    prune: Option<BoundExpr>,
    inputs: Vec<Input>,
    query: ScanQuery,
    keys: Vec<Key>,
    aggregates: Vec<Aggregate>,
    gpu: &'static Gpu,
}

/// `expr`, an expression of the columns `op` gives, as one of the table's columns that `op` scans.
fn of_table(expr: &BoundExpr, op: &LogicalOperator) -> Option<BoundExpr> {
    let mut expr = expr.clone();
    if let BoundExprKind::Reference(at) = expr.kind {
        return match &op.kind {
            LogicalOperatorKind::Projection { expressions, .. } => of_table(expressions.get(at)?, op.children.first()?),
            LogicalOperatorKind::Filter { .. } => of_table(&expr, op.children.first()?),
            LogicalOperatorKind::Get {
                column_ids, projection, ..
            } => {
                let at = match projection {
                    Some(projection) => *projection.get(at)?,
                    None => at,
                };
                expr.kind = BoundExprKind::Reference(*column_ids.get(at)?);
                Some(expr)
            }
            _ => None,
        };
    }
    for child in expr.children_mut() {
        *child = of_table(child, op)?;
    }
    Some(expr)
}

/// A side of a comparison: a column or a constant, or a widening cast of one. Arithmetic is left to the CPU, which
/// fails where it overflows.
fn operand(expr: &BoundExpr, inputs: &mut Vec<usize>, ops: &mut Vec<Op>) -> Option<()> {
    let mut inner = expr;
    while let BoundExprKind::Cast { child, .. } = &inner.kind {
        inner = child;
    }
    if !matches!(inner.kind, BoundExprKind::Reference(_) | BoundExprKind::Constant(_)) || !readable(&expr.return_type) {
        return None;
    }
    compile(expr, inputs, ops)
}

fn compare(op: Op, left: &BoundExpr, right: &BoundExpr, inputs: &mut Vec<usize>, ops: &mut Vec<Op>) -> Option<()> {
    if left.return_type.id() != right.return_type.id() || scale(&left.return_type) != scale(&right.return_type) {
        return None;
    }
    operand(left, inputs, ops)?;
    operand(right, inputs, ops)?;
    ops.push(op);
    Some(())
}

/// A condition as ops that leave 0 or 1.
fn condition(expr: &BoundExpr, inputs: &mut Vec<usize>, ops: &mut Vec<Op>) -> Option<()> {
    match &expr.kind {
        BoundExprKind::Conjunction { and, children } if !children.is_empty() => {
            for (at, child) in children.iter().enumerate() {
                condition(child, inputs, ops)?;
                if at > 0 {
                    ops.push(if *and { Op::And } else { Op::Or });
                }
            }
            Some(())
        }
        BoundExprKind::Comparison { op, left, right } => {
            let op = match op {
                ComparisonOp::Equal => Op::Eq,
                ComparisonOp::NotEqual => Op::Ne,
                ComparisonOp::LessThan => Op::Lt,
                ComparisonOp::GreaterThan => Op::Gt,
                ComparisonOp::LessThanOrEqual => Op::Le,
                ComparisonOp::GreaterThanOrEqual => Op::Ge,
                ComparisonOp::DistinctFrom | ComparisonOp::NotDistinctFrom => return None,
            };
            compare(op, left, right, inputs, ops)
        }
        BoundExprKind::Between {
            input,
            lower,
            upper,
            lower_inclusive,
            upper_inclusive,
        } => {
            compare(
                if *lower_inclusive { Op::Ge } else { Op::Gt },
                input,
                lower,
                inputs,
                ops,
            )?;
            compare(
                if *upper_inclusive { Op::Le } else { Op::Lt },
                input,
                upper,
                inputs,
                ops,
            )?;
            ops.push(Op::And);
            Some(())
        }
        _ => None,
    }
}

/// The only column `expr` reads, if it reads one.
fn only_column(expr: &BoundExpr, found: &mut Option<usize>) -> bool {
    if let BoundExprKind::Reference(column) = expr.kind {
        return *found.get_or_insert(column) == column;
    }
    expr.children().into_iter().all(|child| only_column(child, found))
}

/// `expr` with the column it reads as `Reference(0)`.
fn of_first(mut expr: BoundExpr) -> BoundExpr {
    if let BoundExprKind::Reference(column) = &mut expr.kind {
        *column = 0;
    }
    for child in expr.children_mut() {
        *child = of_first(child.clone());
    }
    expr
}

/// An integer group column as a program: the column, or what the optimizer made of it to take fewer bytes (its
/// distance from its smallest value).
fn integer_key(expr: &BoundExpr, inputs: &mut Vec<usize>, ops: &mut Vec<Op>) -> Option<()> {
    if let BoundExprKind::Function { function, children, .. } = &expr.kind
        && function.name.starts_with("__internal_compress_integral_")
        && let [value, min] = children.as_slice()
    {
        operand(value, inputs, ops)?;
        operand(min, inputs, ops)?;
        ops.push(Op::Sub);
        return Some(());
    }
    matches!(expr.kind, BoundExprKind::Reference(_)).then_some(())?;
    operand(expr, inputs, ops)
}

/// What the GPU would do in place of `op`, if it is an aggregate it can run over a table, and there is a GPU.
pub(super) fn plan(op: &LogicalOperator) -> Option<Box<GpuScanPlan>> {
    let LogicalOperatorKind::Aggregate {
        groups,
        aggregates,
        grouping_sets,
        grouping_functions,
        perfect_hash,
        ..
    } = &op.kind
    else {
        return None;
    };
    if grouping_sets.len() > 1 || !grouping_functions.is_empty() {
        return None;
    }
    let below = op.children.first()?;
    // conditions of filters above the scan, then the scan's own
    let mut conditions = Vec::new();
    let mut scan = below;
    loop {
        match &scan.kind {
            LogicalOperatorKind::Projection { .. } => {}
            LogicalOperatorKind::Filter { expressions } => {
                for expression in expressions {
                    conditions.push(of_table(expression, scan.children.first()?)?);
                }
            }
            LogicalOperatorKind::Get { .. } => break,
            _ => return None,
        }
        scan = scan.children.first()?;
    }
    let LogicalOperatorKind::Get {
        table,
        column_ids,
        filters,
        zone_filters,
        optional_filters,
        index_rows: None,
        sample: None,
        extracts,
        ..
    } = &scan.kind
    else {
        return None;
    };
    // rows in memory are the CPU's to scan, for `gpu_aggregate.rs` to add up
    if extracts.iter().any(Option::is_some) || table.source().is_none() {
        return None;
    }
    // the row id and other columns a table does not store come after those it has
    let is_column = |column: usize| column < table.columns.len();
    for filter in filters {
        // a scan's filters are on its `column_ids`, whatever of them it gives
        let mut filter = filter.clone();
        scan_columns(&mut filter, column_ids)?;
        conditions.push(filter);
    }

    let mut inputs = Vec::new();
    let mut query = ScanQuery::default();
    let mut filter = Vec::new();
    for (at, each) in conditions.iter().enumerate() {
        condition(each, &mut inputs, &mut filter)?;
        if at > 0 {
            filter.push(Op::And);
        }
    }
    query.filter = (!filter.is_empty()).then_some(Program(filter));
    let mut made = Vec::new();
    for aggregate in aggregates {
        if aggregate.distinct || aggregate.filter.is_some() || !aggregate.order_by.is_empty() {
            return None;
        }
        made.push(
            match (aggregate.function.name.as_str(), aggregate.children.as_slice()) {
                ("count_star", []) => Aggregate::Count,
                ("count", [child]) if matches!(child.kind, BoundExprKind::Reference(_)) => {
                    // the GPU reads no NULLs: reading the column is what tells that it has none
                    let child = of_table(child, below)?;
                    matches!(child.kind, BoundExprKind::Reference(_)).then_some(())?;
                    compile(&child, &mut inputs, &mut Vec::new())?;
                    Aggregate::Count
                }
                ("sum_no_overflow", [child]) if aggregate.proven_no_overflow => {
                    let mut ops = Vec::new();
                    compile(&of_table(child, below)?, &mut inputs, &mut ops)?;
                    query.sums.push(Program(ops));
                    Aggregate::Sum(query.sums.len() - 1)
                }
                _ => return None,
            },
        );
    }
    // integer groups, then strings, whose columns come after all the others
    let mut keys: Vec<Option<(Key, Program)>> = vec![None; groups.len()];
    let mut entries = Vec::new();
    for (at, group) in groups.iter().enumerate() {
        let expr = of_table(group, below)?;
        let mut ops = Vec::new();
        if integer_key(&expr, &mut inputs, &mut ops).is_some() {
            let range = perfect_hash.as_ref()?.get(at)?;
            if range.bits > 10 {
                return None;
            }
            ops.extend([Op::Constant(i64::try_from(range.min).ok()?), Op::Sub]);
            let key = Key::Range {
                min: range.min,
                count: 1 << range.bits,
            };
            keys[at] = Some((key, Program(ops)));
        } else {
            entries.push((at, expr));
        }
    }
    let mut all: Vec<Input> = inputs.iter().map(|&column| Input { column, of_entry: None }).collect();
    for (at, expr) in entries {
        let mut column = None;
        if !only_column(&expr, &mut column) || expr.is_volatile() {
            return None;
        }
        let column = column.filter(|&c| is_column(c))?;
        if table.columns[column].ty.id() != pintaildb_common::types::LogicalTypeId::Varchar {
            return None;
        }
        let place = u8::try_from(all.len()).ok()?;
        keys[at] = Some((Key::Entries(all.len()), Program(vec![Op::Column(place)])));
        all.push(Input {
            column,
            of_entry: Some(of_first(expr)),
        });
    }
    if all.is_empty() || !all.iter().all(|input| is_column(input.column)) {
        return None;
    }
    let (keys, programs): (Vec<Key>, Vec<Program>) = keys.into_iter().collect::<Option<Vec<_>>>()?.into_iter().unzip();
    query.keys = programs;
    query.columns = all.len();
    query.lookup = all.iter().map(|input| input.of_entry.is_some()).collect();
    query.check().ok()?;
    let known: usize = keys
        .iter()
        .map(|key| match key {
            Key::Range { count, .. } => *count as usize,
            Key::Entries(_) => 1,
        })
        .product();
    if query.slots(known) > scan::MAX_SLOTS {
        return None;
    }
    let skips: Vec<BoundExpr> = filters
        .iter()
        .chain(zone_filters)
        .chain(optional_filters)
        .cloned()
        .collect();
    Some(Box::new(GpuScanPlan {
        types: op.types(),
        table: table.clone(),
        column_ids: column_ids.clone(),
        prune: (!skips.is_empty()).then(|| crate::optimizer::conjunction_of(skips)),
        inputs: all,
        query,
        keys,
        aggregates: made,
        gpu: Gpu::get()?,
    }))
}

/// Makes the positions in `column_ids` that `expr` reads the table's columns.
fn scan_columns(expr: &mut BoundExpr, column_ids: &[usize]) -> Option<()> {
    if let BoundExprKind::Reference(at) = &mut expr.kind {
        *at = *column_ids.get(*at)?;
    }
    for child in expr.children_mut() {
        scan_columns(child, column_ids)?;
    }
    Some(())
}

impl GpuScanPlan {
    /// The operator, with the plan made without a GPU to run where the data rules it out.
    pub(super) fn over(self: Box<Self>, fallback: Box<dyn PhysicalOperator>) -> Box<dyn PhysicalOperator> {
        Box::new(PhysicalGpuScan {
            plan: *self,
            fallback: Mutex::new(Some(fallback)),
            result: Mutex::new(None),
        })
    }
}

pub struct PhysicalGpuScan {
    plan: GpuScanPlan,
    fallback: Mutex<Option<Box<dyn PhysicalOperator>>>,
    /// the aggregate's rows, once it ran: a plan may read it again
    result: Mutex<Option<Arc<Vec<DataChunk>>>>,
}

impl std::fmt::Debug for PhysicalGpuScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicalGpuScan")
            .field("table", &self.plan.table.name)
            .field("inputs", &self.plan.inputs)
            .field("query", &self.plan.query)
            .finish()
    }
}

/// The values of a string group column met so far, whose places are the GPU's group numbers.
#[derive(Default)]
struct Entries {
    values: Vec<Value>,
}

impl Entries {
    fn number(&mut self, value: Value) -> u32 {
        let found = self.values.iter().position(|v| *v == value);
        found.unwrap_or_else(|| {
            self.values.push(value);
            self.values.len() - 1
        }) as u32
    }
}

/// A column of a row group as the CPU found it.
enum Found {
    Packed(PackedColumn),
    /// decoded by the CPU
    Values(Vec<i64>),
}

/// A column of a row group, as the batch has it.
enum Placed {
    Packed {
        column: PackedColumn,
        places: Vec<Place>,
        /// per dictionary, where its lookup table is
        tables: Vec<u32>,
    },
    /// decoded by the CPU
    Values(Place),
}

/// What a GPU's error is here.
fn failed(message: String) -> Error {
    Error::new(ErrorKind::Internal, format!("GPU scan: {message}"))
}

impl GpuScanPlan {
    /// The aggregate's rows; `None` where the GPU can't have them.
    fn run(&self) -> Result<Option<DataChunk>> {
        let Some(source) = self.table.source() else {
            return Ok(None);
        };
        let scanner = self.gpu.scanner();
        scanner.forget_dead_blocks();
        let mut entries: Vec<Entries> = self.inputs.iter().map(|_| Entries::default()).collect();
        // by each key's number (its place in the key's range or values), the group's rows and sums
        let mut totals: BTreeMap<Vec<u32>, Vec<i128>> = BTreeMap::new();
        let mut pending: VecDeque<(Vec<u32>, Pending<'_>)> = VecDeque::new();
        let threads = temporary::current().threads();
        for groups in self.groups(&*source).chunks(BATCH_GROUPS) {
            interrupt::check()?;
            // where the values are is in the blocks, so finding it reads a little of each: on all threads, as it takes
            // the CPU longer than adding up takes the GPU
            let found = workers::parts(threads, groups.len(), |at| self.find(&*source, groups[at]))?;
            let mut batch = Batch::new(self.inputs.len());
            for (&group, found) in groups.iter().zip(found) {
                let Some(found) = found else { return Ok(None) };
                self.add_group(source.group_rows(group), found, &mut batch, &mut entries)?;
            }
            if batch.vectors() == 0 {
                continue;
            }
            let dims: Vec<u32> = self
                .keys
                .iter()
                .map(|key| match key {
                    Key::Range { count, .. } => *count,
                    Key::Entries(input) => entries[*input].values.len().max(1) as u32,
                })
                .collect();
            let numbers: usize = dims.iter().map(|&d| d as usize).product();
            if self.query.slots(numbers) > scan::MAX_SLOTS {
                return Ok(None);
            }
            if pending.len() >= IN_FLIGHT
                && let Some((dims, done)) = pending.pop_front()
                && !self.add_up(&dims, done, &mut totals)?
            {
                return Ok(None);
            }
            let running = scanner.submit(&self.query, dims.clone(), batch).map_err(failed)?;
            pending.push_back((dims, running));
        }
        while let Some((dims, done)) = pending.pop_front() {
            if !self.add_up(&dims, done, &mut totals)? {
                return Ok(None);
            }
        }
        self.rows_of(totals, &entries).map(Some)
    }

    /// The row groups to read: those the zone maps do not rule out.
    fn groups(&self, source: &dyn TableSource) -> Vec<usize> {
        let size = self.table.row_group_size();
        let aligned = size.is_multiple_of(STANDARD_VECTOR_SIZE) && TableCursor::is_aligned(source, size);
        let wanted = if aligned {
            zone_map::groups_to_scan(
                &self.table,
                &self.column_ids,
                self.prune.as_ref(),
                self.table.row_count(),
            )
        } else {
            Vec::new()
        };
        (0..source.group_count())
            .filter(|&g| wanted.get(g).is_none_or(|w| *w))
            .collect()
    }

    /// The columns of a row group; `None` where the GPU can't read one of them.
    fn find(&self, source: &dyn TableSource, group: usize) -> Result<Option<Vec<Found>>> {
        let rows = source.group_rows(group);
        let mut columns = Vec::with_capacity(self.inputs.len());
        for input in &self.inputs {
            if let Some(column) = source.packed_column(group, input.column, MAX_ENTRIES)?
                && column.vectors.len() == rows.div_ceil(STANDARD_VECTOR_SIZE)
                && (input.of_entry.is_none() || column.vectors.iter().all(|v| v.bits <= CODE_BITS))
            {
                columns.push(Found::Packed(column));
                continue;
            }
            if input.of_entry.is_some() {
                return Ok(None);
            }
            let chunk = source.read_group(group, &[input.column])?;
            let format = chunk.column(0).to_unified(rows);
            if !format.validity.all_valid() && (0..rows).any(|row| !format.is_valid(row)) {
                return Ok(None);
            }
            let mut values = vec![0i64; rows];
            copy_i64s(&format, rows, &mut values)?;
            columns.push(Found::Values(values));
        }
        Ok(Some(columns))
    }

    /// Adds the vectors of a row group of `rows` rows to `batch`.
    fn add_group(&self, rows: usize, found: Vec<Found>, batch: &mut Batch, entries: &mut [Entries]) -> Result<()> {
        let columns = self.inputs.iter().zip(entries).zip(found);
        let columns = columns.map(|((input, entries), found)| self.place(input, found, batch, entries));
        let columns = columns.collect::<Result<Vec<_>>>()?;
        for (v, first) in (0..rows).step_by(STANDARD_VECTOR_SIZE).enumerate() {
            batch.vector(STANDARD_VECTOR_SIZE.min(rows - first)).map_err(failed)?;
            for column in &columns {
                match column {
                    Placed::Packed { column, places, tables } => {
                        let at = column.vectors[v];
                        let place = (at.bits > 0).then(|| places[at.block]);
                        let table = tables.get(at.dictionary).copied().unwrap_or(0);
                        batch.tile(place, at.byte, at.bits, at.base, at.delta, table)
                    }
                    Placed::Values(place) => batch.tile(Some(*place), first * 8, 64, 0, 0, 0),
                }
                .map_err(failed)?;
            }
        }
        Ok(())
    }

    /// Makes `batch` hold a column of a row group.
    fn place(&self, input: &Input, found: Found, batch: &mut Batch, entries: &mut Entries) -> Result<Placed> {
        let scanner = self.gpu.scanner();
        let column = match found {
            Found::Packed(column) => column,
            Found::Values(values) => return Ok(Placed::Values(scanner.values(batch, &values).map_err(failed)?)),
        };
        let places = column.blocks.iter().map(|block| scanner.block(batch, block));
        let places = places.collect::<std::result::Result<Vec<_>, _>>().map_err(failed)?;
        let mut tables = Vec::new();
        if let Some(of_entry) = &input.of_entry {
            for dictionary in &column.dictionaries {
                tables.push(self.lookup_table(dictionary, of_entry, batch, entries)?);
            }
        }
        Ok(Placed::Packed { column, places, tables })
    }

    /// The group numbers of a dictionary's entries as a lookup table of the batch, and where that starts.
    fn lookup_table(
        &self,
        dictionary: &DataChunk,
        of_entry: &BoundExpr,
        batch: &mut Batch,
        entries: &mut Entries,
    ) -> Result<u32> {
        // entry 0 is the NULL's, which no row has; codes past the last entry are in the table too, as the GPU does
        // not check them
        let count = dictionary.len();
        let mut table = vec![NO_GROUP; 1 << CODE_BITS];
        let values = execute(of_entry, dictionary)?;
        for (code, number) in table.iter_mut().enumerate().take(count).skip(1) {
            *number = entries.number(values.get_value(code));
        }
        Ok(batch.table(&table))
    }

    /// Adds a batch's sums to the totals; `false` where rows that passed the filter are in no group.
    fn add_up(&self, dims: &[u32], done: Pending<'_>, totals: &mut BTreeMap<Vec<u32>, Vec<i128>>) -> Result<bool> {
        let (sums, _) = done.wait().map_err(failed)?;
        let (passed, groups) = sums.split_last().ok_or_else(|| failed("no sums".into()))?;
        let mut counted = 0;
        for (group, sums) in groups.chunks(self.query.per_group()).enumerate() {
            if sums[0] == 0 {
                continue;
            }
            counted += sums[0];
            let mut rest = group;
            let mut numbers = vec![0u32; dims.len()];
            for (number, &dim) in numbers.iter_mut().zip(dims).rev() {
                *number = (rest % dim as usize) as u32;
                rest /= dim as usize;
            }
            let totals = totals.entry(numbers).or_insert_with(|| vec![0; sums.len()]);
            for (total, sum) in totals.iter_mut().zip(sums) {
                *total += sum;
            }
        }
        Ok(counted == *passed)
    }

    /// The aggregate's rows.
    fn rows_of(&self, mut totals: BTreeMap<Vec<u32>, Vec<i128>>, entries: &[Entries]) -> Result<DataChunk> {
        if self.keys.is_empty() && totals.is_empty() {
            // no groups give a row of no rows too
            totals.insert(Vec::new(), vec![0; self.query.per_group()]);
        }
        let mut columns = Vec::with_capacity(self.types.len());
        for (at, (key, ty)) in self.keys.iter().zip(&self.types).enumerate() {
            columns.push(match key {
                Key::Range { min, .. } => {
                    let values: Vec<_> = totals.keys().map(|k| Some(min + i128::from(k[at]))).collect();
                    vector_of(ty, &values)?
                }
                Key::Entries(input) => {
                    let mut vector = Vector::new(ty.clone(), totals.len().max(1));
                    for (row, numbers) in totals.keys().enumerate() {
                        vector.set_value(row, &entries[*input].values[numbers[at] as usize])?;
                    }
                    vector
                }
            });
        }
        for (aggregate, ty) in self.aggregates.iter().zip(&self.types[self.keys.len()..]) {
            let values: Vec<_> = totals
                .values()
                .map(|sums| match aggregate {
                    Aggregate::Count => Some(sums[0]),
                    Aggregate::Sum(at) => (sums[0] > 0).then(|| sums[1 + at]),
                })
                .collect();
            columns.push(vector_of(ty, &values)?);
        }
        Ok(DataChunk::from_columns(columns, totals.len()))
    }
}

impl PhysicalGpuScan {
    fn result(&self) -> Result<Arc<Vec<DataChunk>>> {
        let mut result = self.result.lock();
        if let Some(chunks) = &*result {
            return Ok(chunks.clone());
        }
        let chunks = match self.plan.run()? {
            Some(chunk) => vec![chunk],
            None => self.run_fallback()?,
        };
        Ok(result.insert(Arc::new(chunks)).clone())
    }

    /// Runs the plan made without this operator.
    fn run_fallback(&self) -> Result<Vec<DataChunk>> {
        let plan = self.fallback.lock().take();
        let plan = plan.ok_or_else(|| failed("its plan for the CPU ran already".into()))?;
        let collector = PhysicalResultCollector::new(plan);
        let threads = temporary::current().threads();
        profiler::with_profiler(None, || execute_plan_with(&collector, threads))?;
        Ok(collector.take_result()?.into_memory()?.chunks().cloned().collect())
    }
}

impl PhysicalOperator for PhysicalGpuScan {
    fn name(&self) -> &'static str {
        "GPU_SCAN_AGGREGATE"
    }
    fn explain_details(&self) -> Vec<String> {
        vec![
            format!("GPU: {}", self.plan.gpu.name()),
            format!("Table: {}", self.plan.table.name),
        ]
    }
    fn types(&self) -> &[LogicalType] {
        &self.plan.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().expect("GPU scan state");
        let chunk = self.result()?.get(*next).cloned();
        *next += 1;
        // a source's chunks have rows
        Ok(chunk.filter(|chunk| !chunk.is_empty()))
    }
}
