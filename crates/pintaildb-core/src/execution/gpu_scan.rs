//! `PhysicalGpuScan` (`docs/GPU_DESIGN.md`, step G3): a scan, its filter, projections and aggregate that a GPU runs whole
//! over the storage's blocks where they are, without the CPU decoding a row.
//!
//! [`plan`] looks at an aggregate over projections and filters of a table and writes what the GPU has to do as a
//! [`ScanQuery`], or gives up, and the aggregate is planned as ever. What it takes is what `gpu_aggregate.rs` takes
//! (sums the optimizer proved to fit 64 bits, counts, small integer groups), and besides that the `min` and `max` of a
//! column whose values are within 32 bits of each other ([`Distance`]), filters that compare
//! integers, decimals and dates, and groups of a string column, or of any expression of one, by its dictionary.
//!
//! Running it, the CPU walks the row groups the zone maps leave and tells the GPU for each vector of each column where
//! its packed values are ([`crate::catalog::PackedVector`]). Of a column stored as runs of
//! equal values it reads the runs' lengths, and tells the GPU where they start. Columns stored in a way the GPU does not read
//! and rows in memory are decoded by the CPU into memory the GPU shares. A batch of row groups goes to the GPU while
//! the CPU gathers the next.
//!
//! A column that can have NULLs comes with another, of 1 where it has a value and 0 where not ([`VALIDITY`]): a condition
//! on it holds only where both do, a sum adds 0 for a NULL and has the count of the others beside it, and the NULLs of a
//! group column are a group of their own. So the kernel knows nothing of NULLs.
//!
//! With few groups each batch gives its sums, which the CPU adds up. With more, all batches add into one table in memory
//! that the CPU shares ([`GroupTable`]), with a place for every value the keys' ranges have: so those may have as many as
//! the table has rows. Threads then read the groups out of it, as morsels of a parallel source. Where the ranges have more,
//! as those of two wide keys together do, the table is a hash table, which grows between batches ([`Filling`]).
//!
//! What only the data tells can still rule the GPU out: a string column without a small dictionary, more groups
//! than there is memory for. Then nothing has been given out yet, and the plan made without the GPU runs instead
//! ([`PhysicalGpuScan::fallback`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::{
    Date, DatePart, LogicalType, LogicalTypeId, MICROS_PER_DAY, MICROS_PER_HOUR, MICROS_PER_MINUTE, MICROS_PER_SEC,
    PhysicalType,
};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE, interrupt};
use pintaildb_gpu::device::Gpu;
use pintaildb_gpu::query::{Op, Program};
use pintaildb_gpu::scan::{self, DOUBLE_ROWS, Form, Largest, Running, ScanQuery, Scramble, Shape, Size};
use pintaildb_gpu::scanner::{Batch, FilledTable, GroupTable, Pending, Place, Scanner};
use pintaildb_parser::ast::ComparisonOp;

use super::expression_executor::execute;
use super::gpu_aggregate::{
    arithmetic, compile, copy_i64s, integer_of, magnitude, readable, scale, vector_of, widening,
};
use super::physical::{PhysicalOperator, PhysicalResultCollector, SharedSourceState, SourceState, groups_of_rows};
use super::snapshot::ScannedTable;
use super::temporary::{GpuMode, Held};
use super::{execute_plan_with, profiler, temporary, workers, zone_map};
use crate::catalog::{ColumnPlace, ColumnStatistics, PackedColumn, PackedForm, PackedVector, TableCursor, TableSource};
use crate::function::aggregates::AggregateKind;
use crate::function::cast::int_to_double;
use crate::optimizer::in_clause_rewriter::IN_CLAUSE_REWRITE_THRESHOLD;
use crate::optimizer::rewriter::expressions_equal;
use crate::optimizer::statistics::table_distinct_counts;
use crate::planner::expression::{BoundExpr, BoundExprKind, BoundOperator, in_as_comparisons};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};

/// Row groups of a batch: about four million rows, over which the cost of a command buffer is small.
const BATCH_GROUPS: usize = 32;
/// Batches the GPU has at once: it runs one while the next waits, and the CPU gathers another.
const IN_FLIGHT: usize = 3;
/// Row groups of the first batch where the groups go into a hash table: how many groups it has tells how large the table
/// has to be for the next.
const FIRST_BATCH_GROUPS: usize = 4;
/// How many of a hash table's places may have a group, in tenths: with more, a few groups are far from their place.
const MAX_LOAD_TENTHS: usize = 6;
/// Groups of a [`GroupTable`] that a thread reads at a time.
const MORSEL_GROUPS: usize = 1 << 16;
/// The most strings of a dictionary whose codes are groups.
const MAX_ENTRIES: usize = 256;
/// The most strings of an `IN` that the CPU compares each entry of a dictionary with.
const MAX_LISTED_STRINGS: usize = 100;
/// The most bits of a code of such a dictionary.
const CODE_BITS: u32 = MAX_ENTRIES.ilog2() + 1;
/// `gpu = 'auto'`: the fewest rows worth the GPU, and where the CPU takes long for few rows, as it has few threads or many
/// groups (§12.21).
const AUTO_MIN_ROWS: usize = 4_000_000;
const AUTO_MIN_SLOW_ROWS: usize = 1_000_000;
/// The fewest where [`AUTO_MANY_THREADS`] or more do little a row, and the fewest rows that a filter leaves where the groups are
/// many: below, starting the GPU takes longer than it saves (§12.32).
const AUTO_MIN_CHEAP_ROWS: usize = 20_000_000;
const AUTO_MIN_GROUPED_ROWS: usize = 150_000;
/// With so many threads or fewer, the GPU is faster however many groups there are, and rows a filter leaves.
const AUTO_FEW_THREADS: usize = 2;
/// With more, where groups are too many for a threadgroup, the fewest of one column; where they go into a hash table, the
/// most sums of a group.
const AUTO_MIN_GROUPS: usize = 1 << 17;
const AUTO_MAX_HASHED_SUMS: usize = 2;
/// Fewer groups than that are the GPU's too if a filter leaves no more than this share of the rows; and the share for a CPU of
/// many threads, with groups that its caches hold.
const AUTO_MAX_PASSING: f64 = 0.75;
const AUTO_MAX_PASSING_CACHED: f64 = 0.4;
const AUTO_CACHED_GROUPS: usize = 1 << 15;
const AUTO_MANY_THREADS: usize = 5;
/// The most places a [`GroupTable`] may have for each row that a filter leaves, with one thread and with more (§12.33).
const AUTO_MAX_PLACES_ONE_THREAD: f64 = 10.0;
const AUTO_MAX_PLACES: f64 = 2.5;
/// For a hash table with one thread, the fewest rows of the scan and of those a filter leaves.
const AUTO_MIN_HASHED_ROWS: usize = 2_000_000;
const AUTO_MIN_HASHED_LEFT: usize = 800_000;
/// With two and with more: how many groups count as few; for others the fewest rows that a filter leaves; and the fewest of
/// those for each group.
const AUTO_HASHED_TWO_THREADS: (usize, usize, f64) = (350_000, 4_000_000, 3.0);
const AUTO_HASHED: (usize, usize, f64) = (150_000, 5_500_000, 3.0);
/// With more than two threads, from this many groups on each needs more rows: how many.
const AUTO_MOST_HASHED: (usize, f64) = (2_500_000, 4.5);
/// The least share of the rows a filter leaves for the sample to say how many those are.
const AUTO_MIN_PASSING_TOLD: f64 = 0.1;
/// How many row groups are looked at to tell whether the GPU can read them, and of how many of their columns the CPU may have
/// to decode one.
const SAMPLE_GROUPS: usize = 8;
/// Of each of those, the rows the filter is tried on.
const SAMPLE_ROWS: usize = 512;
const MAX_UNREADABLE: usize = 16;
/// A first run, whose blocks are on disk: the milliseconds it takes the GPU to start, open or not; how many times as long the
/// CPU has to take; the least `memory_limit`, as the batches under way keep their blocks in memory; and how long the CPU waits
/// for a GPU that is still not ready when all blocks are read, in nanoseconds of a thread for each row: about half as long as
/// it would take for the query (§12.34).
const FIRST_RUN_OPENED: f64 = 25.0;
const FIRST_RUN_CLOSED: f64 = 62.0;
const FIRST_RUN_MARGIN: f64 = 1.15;
const FIRST_RUN_MIN_MEMORY: usize = 1 << 30;
const FIRST_RUN_WAIT: usize = 6;
/// What a code no row should have is in a lookup table: a group that is not there, which the counts tell.
const NO_GROUP: u32 = u32::MAX;

/// In a list of the columns the GPU reads, marks one that says which rows of the column are not NULL.
const VALIDITY: usize = 1 << (usize::BITS - 1);
/// And one that says which rows a condition on a string column holds for: the one at this place of [`Lookups::tests`].
const TEST: usize = 1 << (usize::BITS - 2);

/// What conditions look up: those on string columns, which the CPU works out per entry of their dictionaries, and lists of
/// integers.
struct Lookups {
    /// which of the table's columns are strings
    are: Vec<bool>,
    /// each a column and an expression of it, as `Reference(0)`
    tests: Vec<(usize, BoundExpr)>,
    /// what will be [`ScanQuery::lists`]
    lists: Vec<Vec<i64>>,
}

impl Lookups {
    /// `list` as what the GPU looks a value up in, where it has values.
    fn list(&mut self, mut list: Vec<i64>) -> Option<Op> {
        list.sort_unstable();
        list.dedup();
        let at = self.lists.iter().position(|l| *l == list).unwrap_or_else(|| {
            self.lists.push(list);
            self.lists.len() - 1
        });
        Some(Op::In(u8::try_from(at).ok()?))
    }

    /// The place in `inputs` of `expr`, if it is a condition on a string column and nothing else: 1 where it holds, 0 where
    /// it does not or is NULL.
    fn test(&mut self, expr: &BoundExpr, inputs: &mut Vec<usize>) -> Option<Op> {
        let mut column = None;
        if expr.return_type.id() != LogicalTypeId::Boolean || !only_column(expr, &mut column) {
            return None;
        }
        let column = column.filter(|&column| self.are.get(column) == Some(&true))?;
        if expr.is_volatile() || longest_list(expr) > MAX_LISTED_STRINGS {
            return None;
        }
        let test = of_first(expr.clone());
        let same = |(of, t): &(usize, BoundExpr)| *of == column && expressions_equal(t, &test);
        let at = self.tests.iter().position(same).unwrap_or_else(|| {
            self.tests.push((column, test));
            self.tests.len() - 1
        });
        input_at(TEST | at, inputs)
    }
}

/// A column the GPU reads.
#[derive(Debug, Clone)]
struct Input {
    /// of the table
    column: usize,
    /// not its values, but 1 where it has one and 0 where it is NULL
    validity: bool,
    /// whether it can be NULL: then what it has there says nothing, and another input says where
    nullable: bool,
    /// of a string column, what is grouped by: an expression of the string (`Reference(0)`)
    of_entry: Option<BoundExpr>,
    /// whether that is a condition, and what the GPU looks up 1 where it holds, not a group
    test: bool,
    /// whether its values are `DOUBLE`s
    double: bool,
    /// and one of them is given out, as a `min` or `max`: then the CPU has to do it where there is a -0.0, as it gives the zero it
    /// meets first, and the GPU does not tell them apart
    shown: bool,
}

/// A group column.
#[derive(Debug, Clone)]
enum Key {
    /// integers from `min`, of this many, and after them NULL if there can be one
    Range {
        min: i128,
        count: u64,
        nullable: bool,
        shown: Shown,
    },
    /// the values of the lookup at this place of [`PhysicalGpuScan::inputs`]
    Entries(usize),
}

#[derive(Debug, Clone, Copy)]
enum Aggregate {
    /// the group's rows
    Rows,
    /// the rows with a value, as the sum at this place of [`ScanQuery::sums`]
    Count(usize),
    /// a sum, and if there can be NULLs, how many rows have a value
    Sum(usize, Option<usize>),
    /// an average: the sum and the count of a [`Self::Sum`], and the digits after the point of what is summed
    Average(usize, Option<usize>, u32),
    /// a `min` or `max`, from what is at this place of [`ScanQuery::largest`]
    Extreme(usize, Distance),
}

/// What the GPU keeps the largest of, to know a column's smallest or largest value: how far each is from the other end of
/// the column's range, plus 1, as 0 is for no value. So it takes 32 bits where the range does, which the GPU is faster with.
#[derive(Debug, Clone, Copy)]
enum Distance {
    /// for `max`: from the range's smallest value
    From(i64),
    /// for `min`: to its largest
    To(i64),
}

impl Distance {
    /// The value at distance `largest`.
    fn value(self, largest: i128) -> Option<i128> {
        (largest > 0).then(|| match self {
            Distance::From(least) => i128::from(least) + largest - 1,
            Distance::To(most) => i128::from(most) - (largest - 1),
        })
    }
}

/// What the GPU has to do in place of an aggregate and all below it.
struct Scan {
    types: Vec<LogicalType>,
    table: ScannedTable,
    column_ids: Vec<usize>,
    prune: Option<BoundExpr>,
    inputs: Vec<Input>,
    query: ScanQuery,
    keys: Vec<Key>,
    aggregates: Vec<Aggregate>,
}

/// What [`plan`] found.
pub(super) struct GpuScanPlan {
    scan: Scan,
    /// where a thread still opens it, what tells when it is ready
    opening: Mutex<Option<Receiver<()>>>,
    start: Start,
    /// `gpu = 'auto'`: where the GPU fails, the CPU runs the query
    auto: bool,
}

/// What a scan starts from: nothing, or what a sample of its row groups needs, so that its batches run the kernel that
/// was compiled for those.
struct Start {
    /// the values of string groups met so far, per input
    entries: Vec<Entries>,
    shape: Shape,
    /// the share of the rows that the filter leaves, as far as it is known; otherwise all
    passing: f64,
}

/// A GPU that a thread opens: where that waits for the shape to compile the kernel for, and tells when it has.
struct Opening {
    shape: Sender<Shape>,
    ready: Receiver<()>,
}

/// Rows a filter was tried on.
#[derive(Default)]
struct Tried {
    rows: usize,
    passed: usize,
}

impl Tried {
    /// Tries `filter` on `rows` rows of `columns`, of which those it does not read are empty.
    fn add(&mut self, filter: &Program, lists: &[Vec<i64>], columns: &[Vec<i64>], rows: usize) {
        let mut row = vec![0; columns.len()];
        for at in 0..rows {
            for (value, column) in row.iter_mut().zip(columns) {
                *value = column.get(at).copied().unwrap_or(0);
            }
            self.passed += usize::from(filter.eval_with(&row, lists) != 0);
        }
        self.rows += rows;
    }

    fn passing(&self) -> Option<f64> {
        (self.rows > 0).then(|| self.passed as f64 / self.rows as f64)
    }
}

/// What the MARK join `op` marks, as the `IN` with constants that the optimizer made it of (`in_clause_rewriter.rs`), of the
/// columns its first child gives.
fn marked(op: &LogicalOperator) -> Option<BoundExpr> {
    let LogicalOperatorKind::MarkJoin {
        conditions,
        predicate: None,
        ..
    } = &op.kind
    else {
        return None;
    };
    let ([condition], [_, right]) = (conditions.as_slice(), op.children.as_slice()) else {
        return None;
    };
    let LogicalOperatorKind::ChunkGet { types, chunks, .. } = &right.kind else {
        return None;
    };
    let [ty] = types.as_slice() else { return None };
    if condition.comparison != ComparisonOp::Equal
        || !matches!(condition.right.kind, BoundExprKind::Reference(0))
        || !(1..=scan::MAX_LISTED).contains(&chunks.iter().map(DataChunk::len).sum())
    {
        return None;
    }
    let mut children = vec![condition.left.clone()];
    for chunk in chunks.iter() {
        let value = |row| BoundExpr::new(BoundExprKind::Constant(chunk.get_value(0, row)), ty.clone());
        children.extend((0..chunk.len()).map(value));
    }
    let op = BoundOperator::In;
    Some(BoundExpr::new(
        BoundExprKind::Operator { op, children },
        LogicalType::BOOLEAN,
    ))
}

/// `expr`, an expression of the columns `op` gives, as one of the table's columns that `op` scans.
fn of_table(expr: &BoundExpr, op: &LogicalOperator) -> Option<BoundExpr> {
    let mut expr = expr.clone();
    if let BoundExprKind::Reference(at) = expr.kind {
        return match &op.kind {
            LogicalOperatorKind::Projection { expressions, .. } => of_table(expressions.get(at)?, op.children.first()?),
            LogicalOperatorKind::Filter { .. } => of_table(&expr, op.children.first()?),
            LogicalOperatorKind::ColumnSelect { keep } => {
                let child = op.children.first()?;
                let kept = keep.get(at)?;
                let at = child.column_bindings().iter().position(|binding| binding == kept)?;
                expr.kind = BoundExprKind::Reference(at);
                of_table(&expr, child)
            }
            LogicalOperatorKind::MarkJoin { .. } => {
                let child = op.children.first()?;
                // the marker comes after the child's columns
                if at < child.types().len() {
                    of_table(&expr, child)
                } else {
                    of_table(&marked(op)?, child)
                }
            }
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

/// The most values an `IN` of strings has.
fn longest_list(expr: &BoundExpr) -> usize {
    let own = match &expr.kind {
        BoundExprKind::Operator { op, children } if op.is_in() => children.len() - 1,
        _ => 0,
    };
    let children = expr.children().into_iter().map(longest_list);
    children.fold(own, usize::max)
}

/// The place of `column` in `inputs`, where it is added if it is not there yet.
fn input_at(column: usize, inputs: &mut Vec<usize>) -> Option<Op> {
    let at = inputs.iter().position(|c| *c == column).unwrap_or_else(|| {
        inputs.push(column);
        inputs.len() - 1
    });
    Some(Op::Column(u8::try_from(at).ok()?))
}

/// Ops that leave 1 where all the columns `ops` reads have a value and 0 elsewhere; none where they cannot be NULL.
/// `nullable` is of the table's columns: `None` where `ops` reads one the table does not store.
fn valid(ops: &[Op], nullable: &[bool], inputs: &mut Vec<usize>) -> Option<Vec<Op>> {
    let mut columns: Vec<usize> = Vec::new();
    for op in ops {
        if let Op::Column(at) = op {
            let column = inputs[usize::from(*at)];
            if column & (VALIDITY | TEST) == 0 && *nullable.get(column)? && !columns.contains(&column) {
                columns.push(column);
            }
        }
    }
    let mut all = Vec::new();
    for (at, column) in columns.into_iter().enumerate() {
        all.push(input_at(column | VALIDITY, inputs)?);
        if at > 0 {
            all.push(Op::And);
        }
    }
    Some(all)
}

/// The place in `inputs` of the validity of the column `expr` is. A string's NULLs are in its dictionary.
fn validity_of(expr: &BoundExpr, nullable: &[bool], inputs: &mut Vec<usize>) -> Option<Op> {
    let BoundExprKind::Reference(column) = expr.kind else {
        return None;
    };
    use PhysicalType::{
        Bool, Double, Float, Int8, Int16, Int32, Int64, Int128, UInt8, UInt16, UInt32, UInt64, UInt128,
    };
    let apart = matches!(
        expr.return_type.physical_type(),
        Bool | Int8 | Int16 | Int32 | Int64 | Int128 | UInt8 | UInt16 | UInt32 | UInt64 | UInt128 | Float | Double
    );
    if column >= nullable.len() || !apart {
        return None;
    }
    input_at(column | VALIDITY, inputs)
}

/// `IN` of `children`, the input and then its values, or with `negated` `NOT IN`, for more values than are worth a comparison
/// each: ops that leave 1 where it holds, and 0 where it does not or is NULL.
fn listed(
    children: &[BoundExpr],
    negated: bool,
    nullable: &[bool],
    lookups: &mut Lookups,
    inputs: &mut Vec<usize>,
    ops: &mut Vec<Op>,
) -> Option<()> {
    let (input, values) = children.split_first()?;
    let mut list = Vec::with_capacity(values.len());
    let mut with_null = false;
    for value in values {
        let ty = &value.return_type;
        let BoundExprKind::Constant(constant) = &value.kind else {
            return None;
        };
        if ty.id() != input.return_type.id() || scale(ty) != scale(&input.return_type) || !readable(ty) {
            return None;
        }
        if constant.is_null() {
            with_null = true;
        } else {
            list.push(integer_of(constant)?);
        }
    }
    let start = ops.len();
    operand(input, inputs, ops)?;
    let valid = valid(&ops[start..], nullable, inputs)?;
    if list.is_empty() || (negated && with_null) {
        // it is false or NULL whatever the input is
        ops.truncate(start);
        ops.extend(NEVER);
        return Some(());
    }
    ops.push(lookups.list(list)?);
    if negated {
        ops.push(Op::Not);
    }
    if !valid.is_empty() {
        ops.extend(valid);
        ops.push(Op::And);
    }
    Some(())
}

fn compare(
    op: Op,
    left: &BoundExpr,
    right: &BoundExpr,
    nullable: &[bool],
    inputs: &mut Vec<usize>,
    ops: &mut Vec<Op>,
) -> Option<()> {
    if left.return_type.id() != right.return_type.id() || scale(&left.return_type) != scale(&right.return_type) {
        return None;
    }
    let start = ops.len();
    operand(left, inputs, ops)?;
    operand(right, inputs, ops)?;
    ops.push(op);
    // a condition that is NULL does not hold
    let valid = valid(&ops[start..], nullable, inputs)?;
    if !valid.is_empty() {
        ops.extend(valid);
        ops.push(Op::And);
    }
    Some(())
}

/// A condition that columns' statistics or a NULL settled: whether it holds where none of the others is NULL, and
/// them, columns and constants.
fn settled(expr: &BoundExpr) -> Option<(bool, &[BoundExpr])> {
    let holds = |value: &Value| matches!(value.data(), ValueData::Bool(true));
    match &expr.kind {
        BoundExprKind::Constant(value) if expr.return_type.id() == LogicalTypeId::Boolean => Some((holds(value), &[])),
        BoundExprKind::Function { function, children, .. } if function.name == "constant_or_null" => {
            let (value, others) = children.split_first()?;
            let (holds, []) = settled(value)? else { return None };
            let simple = |e: &BoundExpr| matches!(e.kind, BoundExprKind::Reference(_) | BoundExprKind::Constant(_));
            others.iter().all(simple).then_some((holds, others))
        }
        _ => None,
    }
}

/// Where the `BOOLEAN` column `expr` is `wanted`, and so not NULL.
fn truth(expr: &BoundExpr, wanted: bool, nullable: &[bool], inputs: &mut Vec<usize>, ops: &mut Vec<Op>) -> Option<()> {
    if expr.return_type.id() != LogicalTypeId::Boolean || !matches!(expr.kind, BoundExprKind::Reference(_)) {
        return None;
    }
    let start = ops.len();
    operand(expr, inputs, ops)?;
    let valid = valid(&ops[start..], nullable, inputs)?;
    if !wanted {
        ops.push(Op::Not);
    }
    if !valid.is_empty() {
        ops.extend(valid);
        ops.push(Op::And);
    }
    Some(())
}

/// A condition that holds where `expr` is false, so not where that is NULL; `None` where `expr` is a column or something
/// the GPU has no ops for.
fn opposite(expr: &BoundExpr) -> Option<BoundExpr> {
    let of = |kind| BoundExpr::new(kind, LogicalType::BOOLEAN);
    let not = |child: &BoundExpr| {
        of(BoundExprKind::Operator {
            op: BoundOperator::Not,
            children: vec![child.clone()],
        })
    };
    let compared = |op, left: &BoundExpr, right: &BoundExpr| {
        of(BoundExprKind::Comparison {
            op,
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
        })
    };
    Some(match &expr.kind {
        BoundExprKind::Conjunction { and, children } => of(BoundExprKind::Conjunction {
            and: !and,
            children: children
                .iter()
                .map(|child| opposite(child).unwrap_or_else(|| not(child)))
                .collect(),
        }),
        BoundExprKind::Comparison { op, left, right } => {
            let op = match op {
                ComparisonOp::Equal => ComparisonOp::NotEqual,
                ComparisonOp::NotEqual => ComparisonOp::Equal,
                ComparisonOp::LessThan => ComparisonOp::GreaterThanOrEqual,
                ComparisonOp::GreaterThan => ComparisonOp::LessThanOrEqual,
                ComparisonOp::LessThanOrEqual => ComparisonOp::GreaterThan,
                ComparisonOp::GreaterThanOrEqual => ComparisonOp::LessThan,
                ComparisonOp::DistinctFrom | ComparisonOp::NotDistinctFrom => return None,
            };
            compared(op, left, right)
        }
        BoundExprKind::Between {
            input,
            lower,
            upper,
            lower_inclusive,
            upper_inclusive,
        } => {
            let below = if *lower_inclusive {
                ComparisonOp::LessThan
            } else {
                ComparisonOp::LessThanOrEqual
            };
            let above = if *upper_inclusive {
                ComparisonOp::GreaterThan
            } else {
                ComparisonOp::GreaterThanOrEqual
            };
            of(BoundExprKind::Conjunction {
                and: false,
                children: vec![compared(below, input, lower), compared(above, input, upper)],
            })
        }
        BoundExprKind::Operator { op, children } => {
            let op = match op {
                BoundOperator::Not => return children.first().cloned(),
                BoundOperator::IsNull => BoundOperator::IsNotNull,
                BoundOperator::IsNotNull => BoundOperator::IsNull,
                BoundOperator::In => BoundOperator::NotIn,
                BoundOperator::NotIn => BoundOperator::In,
                _ => return None,
            };
            let children = children.clone();
            of(BoundExprKind::Operator { op, children })
        }
        // NULL stays NULL
        BoundExprKind::Constant(value) => match value.data() {
            ValueData::Bool(holds) => BoundExpr::constant(Value::boolean(!holds)),
            _ => expr.clone(),
        },
        BoundExprKind::Function { children, .. } if settled(expr).is_some() => {
            let (value, others) = children.split_first()?;
            let mut children = vec![opposite(value)?];
            children.extend_from_slice(others);
            crate::function::constant_or_null(children)
        }
        _ => return None,
    })
}

/// Adds to `all` the conditions of an `AND` or an `OR`, and those of the same in it: the optimizer nests them.
fn flatten(and: bool, conditions: &[BoundExpr], all: &mut Vec<BoundExpr>) {
    for condition in conditions {
        match &condition.kind {
            BoundExprKind::Conjunction { and: inner, children } if *inner == and && !children.is_empty() => {
                flatten(and, children, all)
            }
            _ => all.push(condition.clone()),
        }
    }
}

/// The conditions of an `AND` or an `OR`, with those that compare the same with constants as one `IN` (or `NOT IN`), where
/// they are as many as are worth a list: what an `IN` in an aggregate's `FILTER` or argument was.
fn with_lists(and: bool, nested: &[BoundExpr]) -> Vec<BoundExpr> {
    let mut conditions = Vec::with_capacity(nested.len());
    flatten(and, nested, &mut conditions);
    let (comparison, op) = if and {
        (ComparisonOp::NotEqual, BoundOperator::NotIn)
    } else {
        (ComparisonOp::Equal, BoundOperator::In)
    };
    // each what is compared and its constants, and the conditions they are of
    let mut lists: Vec<(Vec<BoundExpr>, Vec<usize>)> = Vec::new();
    if conditions.len() + 1 >= IN_CLAUSE_REWRITE_THRESHOLD {
        for (at, condition) in conditions.iter().enumerate() {
            if let BoundExprKind::Comparison { op, left, right } = &condition.kind
                && *op == comparison
                && matches!(right.kind, BoundExprKind::Constant(_))
            {
                match lists.iter_mut().find(|(list, _)| expressions_equal(&list[0], left)) {
                    Some((list, of)) => {
                        list.push((**right).clone());
                        of.push(at);
                    }
                    None => lists.push((vec![(**left).clone(), (**right).clone()], vec![at])),
                }
            }
        }
        lists.retain(|(list, _)| list.len() >= IN_CLAUSE_REWRITE_THRESHOLD);
    }
    let mut listed = vec![false; conditions.len()];
    for &at in lists.iter().flat_map(|(_, of)| of) {
        listed[at] = true;
    }
    let others = conditions.iter().zip(listed).filter(|(_, listed)| !listed);
    let mut all: Vec<BoundExpr> = others.map(|(condition, _)| condition.clone()).collect();
    all.extend(
        lists
            .into_iter()
            .map(|(children, _)| BoundExpr::new(BoundExprKind::Operator { op, children }, LogicalType::BOOLEAN)),
    );
    all
}

/// All or any of `conditions`, of which there are some, as [`condition`]: one half and then the other, as the GPU's
/// compilers take only so many brackets in each other.
fn all_or_any(
    and: bool,
    conditions: &[BoundExpr],
    nullable: &[bool],
    lookups: &mut Lookups,
    inputs: &mut Vec<usize>,
    ops: &mut Vec<Op>,
) -> Option<()> {
    if let [only] = conditions {
        return condition(only, nullable, lookups, inputs, ops);
    }
    let (first, second) = conditions.split_at(conditions.len() / 2);
    all_or_any(and, first, nullable, lookups, inputs, ops)?;
    all_or_any(and, second, nullable, lookups, inputs, ops)?;
    ops.push(if and { Op::And } else { Op::Or });
    Some(())
}

/// A condition as ops that leave 1 where it holds, and 0 where it does not or is NULL. (Nothing here turns the ops
/// around, which would have to tell those two apart: [`opposite`] turns the condition.)
fn condition(
    expr: &BoundExpr,
    nullable: &[bool],
    lookups: &mut Lookups,
    inputs: &mut Vec<usize>,
    ops: &mut Vec<Op>,
) -> Option<()> {
    if let Some(test) = lookups.test(expr, inputs) {
        ops.push(test);
        return Some(());
    }
    if let Some((holds, others)) = settled(expr) {
        ops.push(Op::Constant(i64::from(holds)));
        for other in others.iter().filter(|_| holds) {
            ops.push(match &other.kind {
                BoundExprKind::Constant(value) => Op::Constant(i64::from(!value.is_null())),
                _ => validity_of(other, nullable, inputs)?,
            });
            ops.push(Op::And);
        }
        return Some(());
    }
    match &expr.kind {
        BoundExprKind::Conjunction { and, children } if !children.is_empty() => {
            all_or_any(*and, &with_lists(*and, children), nullable, lookups, inputs, ops)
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
            compare(op, left, right, nullable, inputs, ops)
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
                nullable,
                inputs,
                ops,
            )?;
            compare(
                if *upper_inclusive { Op::Le } else { Op::Lt },
                input,
                upper,
                nullable,
                inputs,
                ops,
            )?;
            ops.push(Op::And);
            Some(())
        }
        BoundExprKind::Operator {
            op: op @ (BoundOperator::IsNull | BoundOperator::IsNotNull),
            children,
        } => {
            let [child] = children.as_slice() else { return None };
            ops.push(validity_of(child, nullable, inputs)?);
            if *op == BoundOperator::IsNull {
                ops.push(Op::Not);
            }
            Some(())
        }
        BoundExprKind::Operator {
            op: op @ (BoundOperator::In | BoundOperator::NotIn),
            children,
        } => {
            if children.len() >= IN_CLAUSE_REWRITE_THRESHOLD {
                return listed(children, *op == BoundOperator::NotIn, nullable, lookups, inputs, ops);
            }
            let is_in = in_as_comparisons(false, children);
            if *op == BoundOperator::In {
                condition(&is_in, nullable, lookups, inputs, ops)
            } else {
                condition(&opposite(&is_in)?, nullable, lookups, inputs, ops)
            }
        }
        BoundExprKind::Operator {
            op: BoundOperator::Not,
            children,
        } => {
            let [child] = children.as_slice() else { return None };
            match opposite(child) {
                Some(opposite) => condition(&opposite, nullable, lookups, inputs, ops),
                None => truth(child, false, nullable, inputs, ops),
            }
        }
        BoundExprKind::Reference(_) => truth(expr, true, nullable, inputs, ops),
        _ => None,
    }
}

/// Where `program` is in `sums`, to which it is added if it is not there yet.
fn sum_at(program: Vec<Op>, sums: &mut Vec<Program>) -> usize {
    let program = Program(program);
    sums.iter().position(|sum| *sum == program).unwrap_or_else(|| {
        sums.push(program);
        sums.len() - 1
    })
}

/// Two conditions as one, where none of ops is one that always holds.
fn both(mut left: Vec<Op>, right: &[Op]) -> Vec<Op> {
    let joined = !left.is_empty() && !right.is_empty();
    left.extend(right);
    if joined {
        left.push(Op::And);
    }
    left
}

/// The condition that never holds: what a NULL has in place of [`Valued::valid`].
const NEVER: [Op; 1] = [Op::Constant(0)];

/// An expression as ops.
struct Valued {
    /// its value, or anything where it is NULL
    value: Vec<Op>,
    /// 1 where it is not NULL and 0 where it is; none where it never is, [`NEVER`] where it always is
    valid: Vec<Op>,
}

/// Where a `CASE` that has `then` where `when` holds and else `otherwise` is not NULL, from where those two are not.
fn valid_of_case(when: &[Op], then: &[Op], otherwise: Vec<Op>) -> Vec<Op> {
    if then.is_empty() && otherwise.is_empty() {
        return Vec::new();
    }
    if otherwise == NEVER {
        return if then == NEVER {
            otherwise
        } else {
            both(when.to_vec(), then)
        };
    }
    if then == NEVER {
        return both([when, &[Op::Not]].concat(), &otherwise);
    }
    let or_always = |valid: &[Op]| match valid {
        [] => vec![Op::Constant(1)],
        valid => valid.to_vec(),
    };
    [&or_always(&otherwise), &or_always(then), when, &[Op::Select][..]].concat()
}

fn has_case(expr: &BoundExpr) -> bool {
    matches!(expr.kind, BoundExprKind::Case { .. }) || expr.children().into_iter().any(has_case)
}

/// A number, with any `CASE`s in it. The GPU computes all of their branches for every row, and wraps where the CPU would
/// fail, so the caller has to know that those the CPU computes do not overflow.
fn valued(expr: &BoundExpr, nullable: &[bool], lookups: &mut Lookups, inputs: &mut Vec<usize>) -> Option<Valued> {
    let ty = &expr.return_type;
    match &expr.kind {
        BoundExprKind::Constant(value) if value.is_null() => Some(Valued {
            value: NEVER.to_vec(),
            valid: NEVER.to_vec(),
        }),
        BoundExprKind::Case { checks, else_expr } => {
            let branch = |expr: &BoundExpr, lookups: &mut Lookups, inputs: &mut Vec<usize>| {
                let of = &expr.return_type;
                if of.id() != ty.id() || scale(of) != scale(ty) {
                    return None;
                }
                valued(expr, nullable, lookups, inputs)
            };
            let mut all = branch(else_expr, lookups, inputs)?;
            for (when, then) in checks.iter().rev() {
                let then = branch(then, lookups, inputs)?;
                let mut holds = Vec::new();
                condition(when, nullable, lookups, inputs, &mut holds)?;
                all.value = if all.valid == NEVER {
                    then.value
                } else if then.valid == NEVER {
                    all.value
                } else {
                    [&all.value, &then.value, &holds, &[Op::Select][..]].concat()
                };
                all.valid = valid_of_case(&holds, &then.valid, all.valid);
            }
            Some(all)
        }
        BoundExprKind::Cast {
            child, try_cast: false, ..
        } if has_case(child) => {
            let widened = widening(&child.return_type, ty)?;
            let mut child = valued(child, nullable, lookups, inputs)?;
            child.value.extend(widened);
            Some(child)
        }
        BoundExprKind::Function { function, children, .. } if has_case(expr) => {
            let op = arithmetic(&function.name, children, ty)?;
            let mut all = Valued {
                value: Vec::new(),
                valid: Vec::new(),
            };
            for child in children {
                let child = valued(child, nullable, lookups, inputs)?;
                all.value.extend(child.value);
                all.valid = both(all.valid, &child.valid);
            }
            all.value.push(op);
            Some(all)
        }
        _ => {
            let mut value = Vec::new();
            compile(expr, inputs, &mut value)?;
            let valid = valid(&value, nullable, inputs)?;
            Some(Valued { value, valid })
        }
    }
}

/// Where `expr` is not NULL, as in [`Valued::valid`]: a column, a constant or a `CASE` of those. The CPU computes what it
/// counts, and fails where that does, so other expressions are left to it.
fn has_value(expr: &BoundExpr, nullable: &[bool], lookups: &mut Lookups, inputs: &mut Vec<usize>) -> Option<Vec<Op>> {
    match &expr.kind {
        BoundExprKind::Constant(value) => Some(if value.is_null() { NEVER.to_vec() } else { Vec::new() }),
        BoundExprKind::Case { checks, else_expr } => {
            let mut all = has_value(else_expr, nullable, lookups, inputs)?;
            for (when, then) in checks.iter().rev() {
                let then = has_value(then, nullable, lookups, inputs)?;
                let mut holds = Vec::new();
                condition(when, nullable, lookups, inputs, &mut holds)?;
                all = valid_of_case(&holds, &then, all);
            }
            Some(all)
        }
        BoundExprKind::Reference(_) => Some(vec![match validity_of(expr, nullable, inputs) {
            Some(valid) => valid,
            // a string's NULLs are in its dictionary
            None => {
                let op = BoundOperator::IsNotNull;
                let children = vec![expr.clone()];
                let has_value = BoundExpr::new(BoundExprKind::Operator { op, children }, LogicalType::BOOLEAN);
                lookups.test(&has_value, inputs)?
            }
        }]),
        _ => None,
    }
}

/// The sum of `of` where it has a value and `filter` holds, and how many rows those are if not all: places in `sums`.
fn sum_of_values(of: Valued, filter: &[Op], sums: &mut Vec<Program>) -> (usize, Option<usize>) {
    let valid = both(of.valid, filter);
    if valid.is_empty() {
        return (sum_at(of.value, sums), None);
    }
    let sum = [&NEVER[..], &of.value, &valid, &[Op::Select]].concat();
    (sum_at(sum, sums), Some(sum_at(valid, sums)))
}

/// The bounds `statistics` know of a column's values, as integers.
fn bounds(statistics: Option<&[ColumnStatistics]>, column: usize) -> Option<(i64, i64)> {
    let of_column = statistics?.get(column)?;
    let bound = |value: &Option<Value>| i64::try_from(value.as_ref()?.as_i128()?).ok();
    bound(&of_column.min).zip(bound(&of_column.max))
}

/// The bounds of the values of `expr`, a column, a constant or a `CASE` of those; `None` inside for a NULL, which has none.
fn bounds_of(expr: &BoundExpr, statistics: Option<&[ColumnStatistics]>) -> Option<Option<(i64, i64)>> {
    Some(match &expr.kind {
        BoundExprKind::Reference(column) => Some(bounds(statistics, *column)?),
        BoundExprKind::Constant(value) if value.is_null() => None,
        BoundExprKind::Constant(value) => {
            let value = integer_of(value)?;
            Some((value, value))
        }
        BoundExprKind::Case { checks, else_expr } => {
            let mut all = bounds_of(else_expr, statistics)?;
            for (_, then) in checks {
                all = match (all, bounds_of(then, statistics)?) {
                    (Some((least, most)), Some((from, to))) => Some((least.min(from), most.max(to))),
                    (all, then) => all.or(then),
                };
            }
            all
        }
        _ => return None,
    })
}

/// Whether a constant in `expr` is -0.0, which its key does not tell.
fn has_negative_zero(expr: &BoundExpr) -> bool {
    let negative = |value: &Value| matches!(value.data(), ValueData::Double(v) if *v == 0.0 && v.is_sign_negative());
    matches!(&expr.kind, BoundExprKind::Constant(value) if negative(value))
        || expr.children().into_iter().any(has_negative_zero)
}

/// What to keep the largest of for the `min` or `max` of `expr` in the rows `filter` holds for, if `statistics` say what its
/// values are between. The kernel tells where one is not.
fn extreme(
    expr: &BoundExpr,
    max: bool,
    filter: &[Op],
    statistics: Option<&[ColumnStatistics]>,
    nullable: &[bool],
    lookups: &mut Lookups,
    inputs: &mut Vec<usize>,
) -> Option<(Largest, Distance)> {
    // keys of numbers need all the 64 bits there are
    let double = expr.return_type.id() == LogicalTypeId::Double;
    if double && has_negative_zero(expr) {
        return None;
    }
    let (least, most) = if double {
        (i64::MIN, i64::MAX)
    } else {
        bounds_of(expr, statistics)??
    };
    // The GPU subtracts modulo 2^64. A value past `least` or `most`, which it has to tell, must not come out as a distance below
    // 2^62: `-infinity` less a timestamp after 1970 would, with a higher limit than that.
    const MOST: i64 = 1 << 62;
    let size = if double {
        Size::Full
    } else {
        let range = most.checked_sub(least).filter(|&range| range < MOST - 1)?;
        if least > MOST || most < -MOST {
            return None;
        }
        if range >= i64::from(u32::MAX) {
            Size::Wide
        } else {
            Size::Narrow
        }
    };
    let Valued { value: mut ops, valid } = valued(expr, nullable, lookups, inputs)?;
    let valid = both(valid, filter);
    let distance = if max {
        ops.extend([Op::Constant(least), Op::Sub]);
        Distance::From(least)
    } else {
        ops.insert(0, Op::Constant(most));
        ops.push(Op::Sub);
        Distance::To(most)
    };
    ops.extend([Op::Constant(1), Op::Add]);
    let largest = Largest {
        value: Program(ops),
        valid: (!valid.is_empty()).then_some(Program(valid)),
        size,
    };
    Some((largest, distance))
}

/// Whether `expr`, a column, a constant, or a widening cast or `CASE` of those, adds up to 64 bits over `rows` rows, by the
/// columns' statistics. The optimizer proves that of a `sum` (`sum_no_overflow`), but not above a MARK join, of
/// narrower integers than INTEGER, or of an `avg`.
fn sum_fits(expr: &BoundExpr, statistics: Option<&[ColumnStatistics]>, rows: usize) -> bool {
    let fits = |value: i64| i64::try_from(i128::from(value) * rows as i128).is_ok();
    match &expr.kind {
        // a cast to more digits after the point would make the values larger
        BoundExprKind::Cast { child, .. } => {
            scale(&child.return_type) == scale(&expr.return_type) && sum_fits(child, statistics, rows)
        }
        BoundExprKind::Case { checks, else_expr } => {
            let mut branches = checks.iter().map(|(_, then)| then).chain([&**else_expr]);
            branches.all(|branch| sum_fits(branch, statistics, rows))
        }
        _ => match bounds_of(expr, statistics) {
            Some(Some((least, most))) => fits(least) && fits(most),
            Some(None) => true,
            None => false,
        },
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
/// distance from its smallest value, or a cast to a narrower type). `most` is the largest value that is in a group.
fn integer_key(expr: &BoundExpr, most: Option<i128>, inputs: &mut Vec<usize>, ops: &mut Vec<Op>) -> Option<()> {
    if let BoundExprKind::Cast {
        child, try_cast: false, ..
    } = &expr.kind
        && matches!(child.kind, BoundExprKind::Reference(_))
        && let (Some(from), Some(to)) = (magnitude(&child.return_type), magnitude(&expr.return_type))
        && to < from
        && scale(&expr.return_type) == 0
        && scale(&child.return_type) == 0
        && most.is_some_and(|most| most <= to)
    {
        // a value the narrower type does not have is in no group, which sends the query to the CPU, whose cast fails
        return operand(child, inputs, ops);
    }
    if let BoundExprKind::Function { function, children, .. } = &expr.kind
        && function.name.starts_with("__internal_compress_integral_")
        && let [value, min] = children.as_slice()
    {
        operand(value, inputs, ops)?;
        operand(min, inputs, ops)?;
        ops.push(Op::Sub);
        return Some(());
    }
    // the CPU groups by a number
    let number = expr.return_type.id() == LogicalTypeId::Double;
    (matches!(expr.kind, BoundExprKind::Reference(_)) && !number).then_some(())?;
    operand(expr, inputs, ops)
}

/// The smallest value of an integer group column that [`integer_key`] takes, and how many there are up to its largest, by
/// the column's statistics.
fn key_range(expr: &BoundExpr, statistics: Option<&[ColumnStatistics]>) -> Option<(i128, u64)> {
    let of_column = |expr: &BoundExpr| match &expr.kind {
        BoundExprKind::Reference(column) => bounds(statistics, *column),
        _ => None,
    };
    match expr.return_type.id() {
        LogicalTypeId::Boolean => return Some((0, 2)),
        LogicalTypeId::Enum => return Some((0, expr.return_type.enum_values().len().max(1) as u64)),
        _ => {}
    }
    let ((least, most), from) = match &expr.kind {
        BoundExprKind::Function { children, .. } => {
            let [value, min] = children.as_slice() else { return None };
            let BoundExprKind::Constant(min) = &min.kind else {
                return None;
            };
            (of_column(value)?, min.as_i128()?)
        }
        BoundExprKind::Cast { child, .. } => (of_column(child)?, 0),
        _ => (of_column(expr)?, 0),
    };
    let count = u64::try_from(i128::from(most) - i128::from(least) + 1).ok()?;
    Some((i128::from(least) - from, count))
}

/// What the number of a group stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// the number times `by`, and `from` more
    Steps { by: i64, from: i64 },
    /// the first day of a month: the number times `months` is how many months that is after January of the year 0, and
    /// `unit` what a day is: 1 in a `DATE`, its microseconds in a `TIMESTAMP`
    Months { months: i64, unit: i64 },
}

impl Shown {
    const NUMBER: Shown = Shown::Steps { by: 1, from: 0 };

    fn value(self, number: i128) -> Option<i128> {
        match self {
            Shown::Steps { by, from } => Some(number * i128::from(by) + i128::from(from)),
            Shown::Months { months, unit } => {
                let month = i32::try_from(number * i128::from(months)).ok()?;
                let first = Date::from_ymd(month.div_euclid(12), month.rem_euclid(12) + 1, 1)?;
                Some(i128::from(first.0) * i128::from(unit))
            }
        }
    }
}

/// Dates or timestamps grouped by a part of the calendar or the clock that they are in.
struct OfTime<'a> {
    /// the column
    of: &'a BoundExpr,
    /// what makes a group's number of its value, on the stack
    ops: Vec<Op>,
    /// the first group's number, and how many there are
    first: i64,
    count: u64,
    shown: Shown,
}

/// The days of the years 1 to 9999, which [`Op::Month`] and its like take.
const CALENDAR_DAYS: std::ops::RangeInclusive<i64> = -719_162..=2_932_896;

/// Whether `op` takes a day of the calendar.
fn of_calendar(op: &Op) -> bool {
    matches!(op, Op::Month | Op::DayOfMonth | Op::DayOfYear)
}

/// `expr` as [`OfTime`], if it is a part of a `DATE` or `TIMESTAMP` column whose bounds `statistics` know: `date_trunc`
/// down to the second, a cast to `DATE` of that or of the column, or a function such as `year` or `hour`.
fn of_time<'a>(expr: &'a BoundExpr, statistics: Option<&[ColumnStatistics]>) -> Option<OfTime<'a>> {
    let returned = expr.return_type.id();
    let mut inner = expr;
    if let BoundExprKind::Cast {
        child, try_cast: false, ..
    } = &expr.kind
    {
        if returned != LogicalTypeId::Date || child.return_type.id() != LogicalTypeId::Timestamp {
            return None;
        }
        inner = child;
    }
    let is_cast = !std::ptr::eq(inner, expr);
    // the part, and whether the value is truncated to it
    let (part, truncates, of) = match &inner.kind {
        BoundExprKind::Reference(_) if is_cast => (DatePart::Day, true, inner),
        BoundExprKind::Function { function, children, .. } => match (function.name.as_str(), children.as_slice()) {
            ("date_trunc" | "datetrunc", [part, of]) => {
                let BoundExprKind::Constant(part) = &part.kind else {
                    return None;
                };
                (DatePart::parse(&part.try_to_string().ok()?)?, true, of)
            }
            (name, [of]) if !is_cast => {
                let part = match name {
                    "year" => DatePart::Year,
                    "quarter" => DatePart::Quarter,
                    "month" => DatePart::Month,
                    "dayofweek" | "weekday" => DatePart::Dow,
                    "isodow" => DatePart::IsoDow,
                    "day" | "dayofmonth" => DatePart::Day,
                    "dayofyear" => DatePart::Doy,
                    "week" | "weekofyear" => DatePart::Week,
                    "yearweek" => DatePart::YearWeek,
                    "isoyear" => DatePart::IsoYear,
                    "decade" => DatePart::Decade,
                    "hour" => DatePart::Hour,
                    "minute" => DatePart::Minute,
                    _ => return None,
                };
                (part, false, of)
            }
            _ => return None,
        },
        _ => return None,
    };
    let BoundExprKind::Reference(column) = of.kind else {
        return None;
    };
    let is_date = match of.return_type.id() {
        LogicalTypeId::Date => true,
        LogicalTypeId::Timestamp => false,
        _ => return None,
    };
    let (least, most) = bounds(statistics, column)?;
    // infinity is in no part of the calendar
    if is_date && (least <= -i64::from(i32::MAX) || most >= i64::from(i32::MAX)) {
        return None;
    }
    if !is_date && (least <= -i64::MAX || most == i64::MAX) {
        return None;
    }
    let by = |unit: i64| if unit == 1 { Vec::new() } else { vec![Op::DivBy(unit)] };
    // programs of the column, which stands as `Op::Column(0)`
    let column = [Op::Column(0)];
    let days = [&column[..], &by(if is_date { 1 } else { MICROS_PER_DAY })].concat();
    let months = [&days[..], &[Op::Month]].concat();
    let plus = |ops: &[Op], more: i64| [ops, &[Op::Constant(more), Op::Add]].concat();
    // the rest of a division, and `from` more
    let within = |ops: Vec<Op>, size: i64, from: i64| {
        let rest = [&ops[..], &ops, &[Op::DivBy(size), Op::Constant(size), Op::Mul, Op::Sub]].concat();
        if from == 0 { rest } else { plus(&rest, from) }
    };
    // a day as the expression gives it
    let unit = match returned {
        LogicalTypeId::Date => 1,
        LogicalTypeId::Timestamp => MICROS_PER_DAY,
        LogicalTypeId::BigInt if !truncates => 0,
        _ => return None,
    };
    let clock = |size: i64| {
        (!is_date && unit != 1).then(|| {
            let ops = [&column[..], &by(size)].concat();
            (ops, Shown::Steps { by: size, from: 0 }, None)
        })
    };
    // the program, what its numbers stand for, and how many there are if they start over again
    let (ops, shown, starts_over) = if truncates {
        let calendar = |size: i64| {
            let ops = [&months[..], &by(size)].concat();
            (ops, Shown::Months { months: size, unit }, None)
        };
        match part {
            DatePart::Decade => calendar(120),
            DatePart::Year => calendar(12),
            DatePart::Quarter => calendar(3),
            DatePart::Month => calendar(1),
            // weeks start on Mondays, and 1970-01-01 was a Thursday
            DatePart::Week => {
                let ops = [&plus(&days, 3)[..], &by(7)].concat();
                let shown = Shown::Steps {
                    by: 7 * unit,
                    from: -3 * unit,
                };
                (ops, shown, None)
            }
            DatePart::Day => (days, Shown::Steps { by: unit, from: 0 }, None),
            DatePart::Hour => clock(MICROS_PER_HOUR)?,
            DatePart::Minute => clock(MICROS_PER_MINUTE)?,
            DatePart::Second => clock(MICROS_PER_SEC)?,
            _ => return None,
        }
    } else {
        let of_clock = |every: i64| (!is_date).then(|| [&column[..], &by(every)].concat());
        // an ISO week is the one of its Thursday, and the year's first is that of its first Thursday
        let thursday = [&plus(&days, 3)[..], &[Op::DivBy(7), Op::Constant(7), Op::Mul]].concat();
        let iso_year = [&thursday[..], &[Op::Month, Op::DivBy(12)]].concat();
        let week = plus(
            &[&plus(&[&thursday[..], &[Op::DayOfYear]].concat(), -1)[..], &by(7)].concat(),
            1,
        );
        let (ops, starts_over) = match part {
            DatePart::Decade => ([&months[..], &by(120)].concat(), None),
            DatePart::IsoYear => (iso_year, None),
            DatePart::YearWeek => {
                let hundreds = [&iso_year[..], &[Op::Constant(100), Op::Mul]].concat();
                ([&hundreds[..], &week, &[Op::Add]].concat(), None)
            }
            DatePart::Week => (week, Some((1, 53))),
            DatePart::Day => ([&days[..], &[Op::DayOfMonth]].concat(), Some((1, 31))),
            DatePart::Doy => ([&days[..], &[Op::DayOfYear]].concat(), Some((1, 366))),
            DatePart::Year => ([&months[..], &by(12)].concat(), None),
            DatePart::Quarter => (within([&months[..], &by(3)].concat(), 4, 1), Some((1, 4))),
            DatePart::Month => (within(months, 12, 1), Some((1, 12))),
            DatePart::Dow => (within(plus(&days, 4), 7, 0), Some((0, 7))),
            DatePart::IsoDow => (within(plus(&days, 3), 7, 1), Some((1, 7))),
            DatePart::Hour => (within(of_clock(MICROS_PER_HOUR)?, 24, 0), Some((0, 24))),
            DatePart::Minute => (within(of_clock(MICROS_PER_MINUTE)?, 60, 0), Some((0, 60))),
            _ => return None,
        };
        (ops, Shown::NUMBER, starts_over)
    };
    if ops.iter().any(of_calendar) || part == DatePart::Week {
        let day = |value: i64| {
            if is_date {
                value
            } else {
                value.div_euclid(MICROS_PER_DAY)
            }
        };
        if !CALENDAR_DAYS.contains(&day(least)) || !CALENDAR_DAYS.contains(&day(most)) {
            return None;
        }
    }
    let (first, count) = match starts_over {
        Some(all) => all,
        None => {
            // numbers rise with the column's values
            let program = Program(ops);
            let first = program.eval(&[least]);
            let count = u64::try_from(program.eval(&[most]) - first + 1).ok()?;
            return Some(OfTime {
                of,
                ops: program.0,
                first,
                count,
                shown,
            });
        }
    };
    Some(OfTime {
        of,
        ops,
        first,
        count,
        shown,
    })
}

/// Whether no value of the column that `expr` casts is below `min` or past what the cast's type holds, by the column's
/// statistics: one that is has to make the cast fail, and could pass for a NULL here.
fn casts_fit(expr: &BoundExpr, statistics: Option<&[ColumnStatistics]>, min: i128) -> bool {
    let mut column = None;
    let of_column = only_column(expr, &mut column)
        .then(|| statistics?.get(column?))
        .flatten();
    let bound = |value: &Option<Value>| value.as_ref().and_then(Value::as_i128);
    let Some((least, most)) = of_column.and_then(|s| bound(&s.min).zip(bound(&s.max))) else {
        return false;
    };
    least >= min && magnitude(&expr.return_type).is_some_and(|to| most <= to)
}

/// What the GPU does in place of `op`, if it is an aggregate it can run over a table, there is a GPU, and the `gpu`
/// setting wants it to. Not inlined: `create_physical` has a frame on the stack for each level of the plan.
#[inline(never)]
pub(super) fn plan(op: &LogicalOperator) -> Option<Box<GpuScanPlan>> {
    let auto = match temporary::current().gpu() {
        GpuMode::Off => return None,
        GpuMode::Auto => true,
        GpuMode::Force => false,
    };
    let scan = scan_of(op)?;
    let (opening, start) = if auto {
        scan.where_faster()?
    } else {
        Gpu::get()?;
        (None, scan.start())
    };
    Some(Box::new(GpuScanPlan {
        scan,
        opening: Mutex::new(opening),
        start,
        auto,
    }))
}

/// What a GPU would have to do in place of `op`, if it is an aggregate over a table that it can run.
fn scan_of(op: &LogicalOperator) -> Option<Scan> {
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
            LogicalOperatorKind::Projection { .. } | LogicalOperatorKind::ColumnSelect { .. } => {}
            LogicalOperatorKind::MarkJoin { .. } => {
                marked(scan)?;
            }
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
    // what the query reads of it, also where others changed it since: a subquery can be planned while its query runs
    let table = ScannedTable::new(table.clone());
    // rows in memory are the CPU's to scan, for `gpu_aggregate.rs` to add up
    if extracts.iter().any(Option::is_some) || table.source().is_none() {
        return None;
    }
    let statistics = table.source()?.column_statistics();
    let nullable: Vec<bool> = (0..table.columns.len())
        .map(|column| {
            let of_column = statistics.as_ref().and_then(|s| s.get(column));
            of_column.is_none_or(|s| s.can_be_null)
        })
        .collect();
    let mut lookups = Lookups {
        are: (table.columns.iter())
            .map(|column| column.ty.id() == LogicalTypeId::Varchar)
            .collect(),
        tests: Vec::new(),
        lists: Vec::new(),
    };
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
        condition(each, &nullable, &mut lookups, &mut inputs, &mut filter)?;
        if at > 0 {
            filter.push(Op::And);
        }
    }
    query.filter = (!filter.is_empty()).then_some(Program(filter));
    let mut made = Vec::new();
    for aggregate in aggregates {
        if aggregate.function.export.is_some() || aggregate.distinct || !aggregate.order_by.is_empty() {
            return None;
        }
        // none where every row counts
        let mut filter = Vec::new();
        if let Some(of) = &aggregate.filter {
            condition(&of_table(of, below)?, &nullable, &mut lookups, &mut inputs, &mut filter)?;
        }
        made.push(
            match (aggregate.function.name.as_str(), aggregate.children.as_slice()) {
                ("count_star", []) if filter.is_empty() => Aggregate::Rows,
                ("count_star", []) => Aggregate::Count(sum_at(filter, &mut query.sums)),
                ("count", [child]) => {
                    let valid = has_value(&of_table(child, below)?, &nullable, &mut lookups, &mut inputs)?;
                    match both(valid, &filter) {
                        valid if valid.is_empty() => Aggregate::Rows,
                        valid => Aggregate::Count(sum_at(valid, &mut query.sums)),
                    }
                }
                ("sum" | "sum_no_overflow", [child])
                    if matches!(
                        aggregate.function.kind,
                        AggregateKind::SumInteger | AggregateKind::SumNoOverflow | AggregateKind::SumDecimal
                    ) =>
                {
                    let child = of_table(child, below)?;
                    if !aggregate.proven_no_overflow && !sum_fits(&child, statistics.as_deref(), table.row_count()) {
                        return None;
                    }
                    let of = valued(&child, &nullable, &mut lookups, &mut inputs)?;
                    let (sum, values) = sum_of_values(of, &filter, &mut query.sums);
                    Aggregate::Sum(sum, values)
                }
                ("avg" | "mean", [child])
                    if matches!(
                        aggregate.function.kind,
                        AggregateKind::AvgInteger | AggregateKind::AvgDecimal
                    ) =>
                {
                    let child = of_table(child, below)?;
                    if !sum_fits(&child, statistics.as_deref(), table.row_count()) {
                        return None;
                    }
                    let of = valued(&child, &nullable, &mut lookups, &mut inputs)?;
                    let (sum, values) = sum_of_values(of, &filter, &mut query.sums);
                    Aggregate::Average(sum, values, scale(&child.return_type))
                }
                ("min" | "max", [child]) => {
                    let child = of_table(child, below)?;
                    let max = aggregate.function.name == "max";
                    let (largest, distance) = extreme(
                        &child,
                        max,
                        &filter,
                        statistics.as_deref(),
                        &nullable,
                        &mut lookups,
                        &mut inputs,
                    )?;
                    let at = query.largest.iter().position(|l| *l == largest).unwrap_or_else(|| {
                        query.largest.push(largest);
                        query.largest.len() - 1
                    });
                    Aggregate::Extreme(at, distance)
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
        let range = perfect_hash.as_ref().and_then(|ranges| ranges.groups.get(at));
        let most = match range {
            Some(range) if range.bits <= 10 => Some(range.min + (1i128 << range.bits) - 1),
            _ => key_range(&expr, statistics.as_deref()).map(|(min, count)| min + i128::from(count) - 1),
        };
        let of_time = of_time(&expr, statistics.as_deref());
        let integers = match &of_time {
            Some(of_time) => {
                let mut column = Vec::new();
                operand(of_time.of, &mut inputs, &mut column)?;
                let [column] = column[..] else { return None };
                ops.extend(of_time.ops.iter().map(|op| match op {
                    Op::Column(_) => column,
                    op => *op,
                }));
                true
            }
            None => integer_key(&expr, most, &mut inputs, &mut ops).is_some(),
        };
        if integers {
            let (min, count) = match (&of_time, range) {
                (Some(of_time), _) => (of_time.first.into(), of_time.count),
                (None, Some(range)) if range.bits <= 10 => (range.min, 1u64 << range.bits),
                _ => key_range(&expr, statistics.as_deref())?,
            };
            ops.extend([Op::Constant(i64::try_from(min).ok()?), Op::Sub]);
            let valid = valid(&ops, &nullable, &mut inputs)?;
            let nullable = !valid.is_empty();
            if nullable {
                if of_time.is_none()
                    && matches!(expr.kind, BoundExprKind::Cast { .. })
                    && !casts_fit(&expr, statistics.as_deref(), min)
                {
                    return None;
                }
                // a NULL's place is after the values'
                ops.extend(&valid);
                ops.push(Op::Mul);
                ops.extend(&valid);
                ops.extend([Op::Not, Op::Constant(i64::try_from(count).ok()?), Op::Mul, Op::Add]);
            }
            let key = Key::Range {
                min,
                count,
                nullable,
                shown: of_time.map_or(Shown::NUMBER, |of_time| of_time.shown),
            };
            keys[at] = Some((key, Program(ops)));
        } else {
            entries.push((at, expr));
        }
    }
    let mut all: Vec<Input> = Vec::with_capacity(inputs.len());
    for &input in &inputs {
        if input & VALIDITY == 0 && input & TEST != 0 {
            let (column, expr) = lookups.tests[input & !TEST].clone();
            all.push(Input {
                column,
                validity: false,
                nullable: nullable[column],
                of_entry: Some(expr),
                test: true,
                double: false,
                shown: false,
            });
            continue;
        }
        let column = input & !VALIDITY;
        all.push(Input {
            column,
            validity: input & VALIDITY != 0,
            nullable: input & VALIDITY == 0 && *nullable.get(column)?,
            of_entry: None,
            test: false,
            double: input & VALIDITY == 0 && table.columns.get(column)?.ty.id() == LogicalTypeId::Double,
            shown: false,
        });
    }
    for (at, expr) in entries {
        let mut column = None;
        if !only_column(&expr, &mut column) || expr.is_volatile() {
            return None;
        }
        let column = column.filter(|&c| is_column(c))?;
        if !lookups.are[column] {
            return None;
        }
        let place = u8::try_from(all.len()).ok()?;
        keys[at] = Some((Key::Entries(all.len()), Program(vec![Op::Column(place)])));
        all.push(Input {
            column,
            validity: false,
            nullable: nullable[column],
            of_entry: Some(of_first(expr)),
            test: false,
            double: false,
            shown: false,
        });
    }
    if all.is_empty() || !all.iter().all(|input| is_column(input.column)) {
        return None;
    }
    for (at, input) in all.iter_mut().enumerate().filter(|(_, input)| input.double) {
        let mut shown = query.largest.iter().flat_map(|l| &l.value.0);
        input.shown = shown.any(|op| matches!(op, Op::Column(c) if usize::from(*c) == at));
    }
    let (keys, programs): (Vec<Key>, Vec<Program>) = keys.into_iter().collect::<Option<Vec<_>>>()?.into_iter().unzip();
    query.keys = programs;
    query.columns = all.len();
    query.lookup = all.iter().map(|input| input.of_entry.is_some()).collect();
    query.doubles = all.iter().map(|input| input.double).collect();
    query.lists = lookups.lists;
    query.check().ok()?;
    let known = keys.iter().map(|key| match key {
        Key::Range { count, nullable, .. } => (*count as usize).saturating_add(usize::from(*nullable)),
        Key::Entries(_) => 1,
    });
    let known = known.into_iter().try_fold(1usize, usize::checked_mul)?;
    if !fits(&query, known, table.row_count()) {
        return None;
    }
    let skips: Vec<BoundExpr> = filters
        .iter()
        .chain(zone_filters)
        .chain(optional_filters)
        .cloned()
        .collect();
    Some(Scan {
        types: op.types(),
        table,
        column_ids: column_ids.clone(),
        prune: (!skips.is_empty()).then(|| crate::optimizer::conjunction_of(skips)),
        inputs: all,
        query,
        keys,
        aggregates: made,
    })
}

/// Whether a GPU can have `groups` groups of `query` for a table of `rows` rows: those a threadgroup has memory for, or
/// no more than the table has rows (a table of them would be mostly empty, and reading it out takes the CPU longer than
/// the GPU takes to fill it), or those whose numbers a hash table takes. A [`GroupTable`] counts rows in 32 bits.
fn fits(query: &ScanQuery, groups: usize, rows: usize) -> bool {
    query.slots(groups) <= scan::MAX_SLOTS
        || (u32::try_from(rows).is_ok() && (has_places(query, groups, rows) || number_bits(groups).is_some()))
}

/// Whether a [`GroupTable`] has a place for each of `groups` groups, for a table of `rows` rows.
fn has_places(query: &ScanQuery, groups: usize, rows: usize) -> bool {
    groups / 2 <= rows && query.shared_table(groups).is_some()
}

/// The bits a hash table takes the numbers of `groups` groups as, if it can.
fn number_bits(groups: usize) -> Option<u32> {
    let bits = groups.checked_next_power_of_two()?.ilog2();
    (bits <= *Scramble::BITS.end()).then_some(bits.max(*Scramble::BITS.start()))
}

/// Whether the GPU is expected to be faster with a hash table (§12.33), for `rows` rows of which a filter leaves `left`, with
/// about `groups` groups. It adds to a group it has sooner than the CPU's threads do, but reading the groups out is the CPU's
/// work, so each has to have some rows; and starting takes longer than few rows save.
fn hashed_is_faster(rows: usize, left: usize, groups: usize) -> bool {
    let (few, least, rows_each) = match temporary::current().threads() {
        0 | 1 => return rows >= AUTO_MIN_HASHED_ROWS && left >= AUTO_MIN_HASHED_LEFT,
        2 => AUTO_HASHED_TWO_THREADS,
        _ if groups >= AUTO_MOST_HASHED.0 => (AUTO_HASHED.0, AUTO_HASHED.1, AUTO_MOST_HASHED.1),
        _ => AUTO_HASHED,
    };
    let enough = if groups <= few {
        left as f64 >= rows as f64 * AUTO_MIN_PASSING_TOLD
    } else {
        left >= least
    };
    enough && left as f64 >= groups as f64 * rows_each
}

/// Set once the GPU fails a query of `gpu = 'auto'`: the process goes on without it.
static GPU_FAILED: AtomicBool = AtomicBool::new(false);
/// From how many bytes on a database file may have tables whose first query is worth the GPU: 256 MiB are some 10 million
/// rows of ten columns.
const OPEN_AHEAD_BYTES: u64 = 256 << 20;

/// Opens the GPU on a thread of its own, for the queries on a database file of `bytes` bytes, if one may be worth it; tells
/// whether it does. A query that comes before it is open waits for the rest only. For programs that people type queries into:
/// a process that forks meanwhile could crash, as Apple's libraries do not allow a fork while they start.
pub fn open_ahead(bytes: u64) -> bool {
    if !GpuMode::AUTO_BY_DEFAULT || bytes < OPEN_AHEAD_BYTES || Gpu::opened().is_some() {
        return false;
    }
    std::thread::Builder::new()
        .name("pintail-gpu-open".into())
        .spawn(|| {
            Gpu::get();
        })
        .is_ok()
}
/// Whether a thread is compiling a kernel for a query to come.
static PREPARING: AtomicBool = AtomicBool::new(false);

/// `gpu = 'auto'`: whether to run a scan on the GPU. Measured (`docs/GPU_DESIGN.md` §12.6), it is as fast as the CPU's
/// threads or faster from [`AUTO_MIN_ROWS`] rows on, where it can read the columns as they are stored, the blocks are in
/// memory, and the kernel is compiled; it is much slower where the CPU has to decode a column for it.
impl Scan {
    /// The GPU and what the scan starts from, where it is expected to be faster; `None` where it is not. Where only the
    /// kernel is missing, a thread compiles it meanwhile, for the next time: no query waits for that.
    fn where_faster(&self) -> Option<(Option<Receiver<()>>, Start)> {
        // the GPUs that Vulkan ran on so far are slower than the CPU beside them (§12.11), and those of Intel Macs not measured
        if !GpuMode::AUTO_BY_DEFAULT {
            return None;
        }
        if GPU_FAILED.load(Ordering::Relaxed) || self.table.row_count() < AUTO_MIN_SLOW_ROWS {
            return None;
        }
        let source = self.table.source()?;
        let groups = self.groups(&*source);
        let rows = groups.iter().map(|&g| source.group_rows(g)).sum::<usize>();
        let few_threads = temporary::current().threads() <= AUTO_FEW_THREADS;
        if rows < AUTO_MIN_SLOW_ROWS || (rows < AUTO_MIN_ROWS && !few_threads && !self.has_many_groups()) {
            return None;
        }
        let cold = self.is_cold(&*source, &groups).ok()??;
        // opening it takes long, and hardly any of the CPU's time: it goes on while the sample is read
        let opening = if cold {
            if temporary::current().planned_limit() < FIRST_RUN_MIN_MEMORY || !self.first_run_is_faster(rows, 1.0) {
                return None;
            }
            let opening = self.open()?;
            // the blocks of the sample, which one thread would take long to read; an error is the query's to find
            let sampled = SAMPLE_GROUPS.min(groups.len());
            let threads = temporary::current().threads();
            let group = |at: usize| groups[at * groups.len() / sampled];
            workers::parts(threads, sampled, |at| self.find(&*source, group(at)).map(|_| ())).ok()?;
            Some(opening)
        } else {
            None
        };
        // an error is the query's to find
        let start = self.sample(&*source, &groups).ok()??;
        let passing_rows = (rows as f64 * start.passing) as usize;
        let many_groups = start.shape.hashed.is_some() || start.shape.groups() >= AUTO_MIN_GROUPS;
        if !few_threads && many_groups && passing_rows < AUTO_MIN_GROUPED_ROWS {
            return None;
        }
        if rows < AUTO_MIN_CHEAP_ROWS
            && temporary::current().threads() >= AUTO_MANY_THREADS
            && !many_groups
            && !self.takes_long(&start.shape)
        {
            return None;
        }
        let faster = match start.shape.hashed {
            // the CPU has a hash table to fill too, and adds more to a group it found for less
            Some(_) => {
                (few_threads || self.query.sums.len() <= AUTO_MAX_HASHED_SUMS)
                    && hashed_is_faster(rows, passing_rows, self.expected_groups(&start.entries, passing_rows))
            }
            None => !start.shape.shared || self.shared_is_faster(&start, passing_rows),
        };
        if !faster {
            return None;
        }
        if let Some(Opening { shape, ready }) = opening {
            return (self.first_run_is_faster(rows, start.passing) && shape.send(start.shape.clone()).is_ok())
                .then_some((Some(ready), start));
        }
        match Gpu::opened() {
            Some(gpu) if gpu.scanner().is_compiled(&self.query, &start.shape).ok()? => Some((None, start)),
            _ => {
                let _ = self.open()?.shape.send(start.shape);
                None
            }
        }
    }

    /// Whether some of the row groups [`Self::sample`] looks at are on disk; `None` where they are on a network.
    fn is_cold(&self, source: &dyn TableSource, groups: &[usize]) -> Result<Option<bool>> {
        let mut cold = false;
        let sampled = SAMPLE_GROUPS.min(groups.len());
        for at in 0..sampled {
            for input in &self.inputs {
                match source.column_place(groups[at * groups.len() / sampled], input.column)? {
                    ColumnPlace::Memory => {}
                    ColumnPlace::Disk => cold = true,
                    ColumnPlace::Remote => return Ok(None),
                }
            }
        }
        Ok(Some(cold))
    }

    /// Whether the GPU is expected to be faster than the CPU though it has to read the blocks from disk, and to be opened or
    /// have the kernel compiled meanwhile: by about how long both take, in
    /// milliseconds, for `rows` rows, of which `passing` pass the filter. Nanoseconds a row for one thread: 1 to read a column
    /// (less where the filter leaves few rows), 0.8 for a sum, 1 to 12 to find the group (§12.34).
    fn first_run_is_faster(&self, rows: usize, passing: f64) -> bool {
        let filter = self.query.filter.as_ref();
        let tested = |c: usize| filter.is_some_and(|f| f.0.contains(&Op::Column(c as u8)));
        let inputs = self.inputs.len();
        let read = (0..inputs)
            .map(|c| if tested(c) { 1.0 } else { 0.4 + 0.6 * passing })
            .sum::<f64>();
        let group = if self.has_computed_key() {
            12.0
        } else if self.has_many_groups() {
            8.0
        } else {
            self.keys.len().min(2) as f64
        };
        let cpu = read + passing * (0.8 * self.query.sums.len() as f64 + group);
        // four fast cores, and others that do less than half as much beside them
        let threads = temporary::current().threads() as f64;
        let working = threads.min(4.0) + 0.4 * (threads - 4.0).max(0.0);
        let cpu = rows as f64 * cpu / working / 1e6;
        let start = if Gpu::opened().is_some() {
            FIRST_RUN_OPENED
        } else {
            FIRST_RUN_CLOSED
        };
        let gpu = start + rows as f64 * inputs as f64 * (0.1 + 0.3 / threads) / 1e6;
        cpu > FIRST_RUN_MARGIN * gpu
    }

    /// Whether its keys alone tell of many groups: strings are not known yet.
    fn has_many_groups(&self) -> bool {
        let dims = self.dims(&self.start().entries).into_iter();
        dims.fold(1u64, u64::saturating_mul) >= AUTO_MIN_GROUPS as u64
    }

    /// About how many groups `rows` rows have, or more: by the distinct values that the table's statistics count for a column,
    /// or as many as a key can have where they count none or the key has several columns. Two keys count as independent.
    fn expected_groups(&self, entries: &[Entries], rows: usize) -> usize {
        let distinct = table_distinct_counts(&self.table);
        let of_column = |key: &Program| {
            let mut columns = key.0.iter().filter_map(|op| match op {
                Op::Column(c) => Some(self.inputs[*c as usize].column),
                _ => None,
            });
            let column = columns.next().filter(|first| columns.all(|c| c == *first))?;
            // and NULL
            Some(distinct.as_ref()?.columns.get(column).copied()??.saturating_add(1))
        };
        let keys = self.dims(entries).into_iter().zip(&self.query.keys);
        let groups = keys.map(|(dim, key)| of_column(key).map_or(dim, |distinct| distinct.min(dim)));
        groups_of_rows(groups.fold(1, u64::saturating_mul) as f64, rows as f64) as usize
    }

    /// Whether the GPU is expected to be faster with a [`GroupTable`] of `groups` groups, where the filter leaves `passing` of
    /// the rows (§12.21). The CPU's threads do well with all rows by columns of few values, and about as well where
    /// the table has few rows a group, but not where those need tables too large for their caches (§12.33).
    fn shared_is_faster(&self, start: &Start, passing_rows: usize) -> bool {
        let (groups, passing) = (start.shape.groups(), start.passing);
        let threads = temporary::current().threads();
        if groups >= AUTO_MIN_GROUPS {
            let most = if threads == 1 {
                AUTO_MAX_PLACES_ONE_THREAD
            } else {
                AUTO_MAX_PLACES
            };
            // keys in order, as unique ones mostly are, take the CPU little time
            if groups as f64 > passing_rows as f64 * most
                || (groups > self.table.row_count() / 2 && self.has_ordered_key(&start.shape))
            {
                return false;
            }
        }
        let cached = threads >= AUTO_MANY_THREADS && groups < AUTO_CACHED_GROUPS;
        let most = if cached {
            AUTO_MAX_PASSING_CACHED
        } else {
            AUTO_MAX_PASSING
        };
        threads <= AUTO_FEW_THREADS
            || passing <= most
            || (self.keys.len() > 1 && !cached)
            || groups >= AUTO_MIN_GROUPS
            || self.has_computed_key()
    }

    /// Whether a key's column is stored as steps from one row to the next.
    fn has_ordered_key(&self, shape: &Shape) -> bool {
        let ordered = |op: &Op| {
            matches!(op, Op::Column(c)
            if shape.delta[*c as usize] || shape.running[*c as usize] != Running::No)
        };
        self.query.keys.iter().any(|key| key.0.iter().any(ordered))
    }

    /// Whether the CPU has to compute a key, as that is of a time.
    fn has_computed_key(&self) -> bool {
        let computed = |key: &Program| key.0.iter().any(|op| matches!(op, Op::DivBy(_)) || of_calendar(op));
        self.query.keys.iter().any(computed)
    }

    /// Whether the CPU's threads take long for a row, with few groups: for keys to compute, or for a table of groups that a
    /// threadgroup has memory for. With none it only adds up, and a [`GroupTable`] costs the GPU more than such a row saves.
    fn takes_long(&self, shape: &Shape) -> bool {
        self.has_computed_key() || (!self.keys.is_empty() && !shape.shared)
    }

    /// What a few of the row groups `groups`, spread over them, need, if they are in memory and the GPU can read nearly all their
    /// columns as they are. Where they are not, the query has to read them first, and nothing is known of a next one: neither
    /// this nor compiling a kernel would be of use to it.
    fn sample(&self, source: &dyn TableSource, groups: &[usize]) -> Result<Option<Start>> {
        let mut start = self.start();
        let mut tried = Tried::default();
        let filter = self.query.filter.as_ref();
        let reads = |c: usize| filter.is_some_and(|f| f.0.contains(&Op::Column(c as u8)));
        let sampled = SAMPLE_GROUPS.min(groups.len());
        let mut unreadable = 0;
        for at in 0..sampled {
            let group = groups[at * groups.len() / sampled];
            // the vector in the middle: the first of a row group is where a value starts, if they are sorted
            let vector = source.group_rows(group) / STANDARD_VECTOR_SIZE / 2;
            let rows = SAMPLE_ROWS.min(source.group_rows(group) - vector * STANDARD_VECTOR_SIZE);
            let mut columns: Vec<Option<Vec<i64>>> = vec![Some(Vec::new()); self.inputs.len()];
            for (c, input) in self.inputs.iter().enumerate() {
                let column = if input.validity {
                    Some(validity(source, group, input.column)?)
                } else {
                    self.packed(source, group, input)?
                };
                let Some(column) = column else {
                    unreadable += 1;
                    if input.of_entry.is_some() || unreadable * MAX_UNREADABLE > sampled * self.inputs.len() {
                        return Ok(None);
                    }
                    start.shape.add_tile(c, 64, 0, false);
                    if reads(c) {
                        columns[c] = None;
                    }
                    continue;
                };
                if input.shown && column.negative_zero {
                    return Ok(None);
                }
                for vector in &column.vectors {
                    start.shape.add_tile(c, vector.bits, vector.delta, vector.running);
                }
                let mut tables = Vec::new();
                for dictionary in &column.dictionaries {
                    tables.push(lookup_table(dictionary, input, column.nulls, &mut start.entries[c])?);
                }
                if reads(c) {
                    let vector = if input.double { 2 * vector } else { vector };
                    columns[c] = column.values(vector, rows);
                    if input.of_entry.is_some() {
                        let table = column.vectors.get(vector).and_then(|v| tables.get(v.dictionary));
                        let look_up = |code: i64| table?.get(usize::try_from(code).ok()?).map(|&v| i64::from(v));
                        columns[c] = columns[c]
                            .take()
                            .and_then(|codes| codes.into_iter().map(look_up).collect());
                    }
                }
            }
            if let Some(filter) = filter
                && let Some(columns) = columns.into_iter().collect::<Option<Vec<_>>>()
            {
                tried.add(filter, &self.query.lists, &columns, rows);
            }
        }
        self.lay_out(&start.entries, &mut start.shape);
        start.passing = tried.passing().unwrap_or(1.0);
        Ok(fits(&self.query, start.shape.groups(), self.table.row_count()).then_some(start))
    }

    /// Opens the GPU on a thread of its own, one at a time, which then compiles the kernel for batches of the shape it is
    /// sent. Another GPU than an Apple chip's, such as a virtual machine's, counts as one that failed.
    fn open(&self) -> Option<Opening> {
        if PREPARING.swap(true, Ordering::Acquire) {
            return None;
        }
        let (shape, shapes) = channel::<Shape>();
        let (done, ready) = channel();
        let query = self.query.clone();
        let started = std::thread::Builder::new()
            .name("pintail-gpu-compile".into())
            .spawn(move || {
                let gpu = Gpu::get().filter(|gpu| gpu.is_apple_silicon());
                // none comes where the sample rules the GPU out
                let shape = shapes.recv();
                let failed = match (gpu, shape) {
                    (Some(gpu), Ok(shape)) => gpu.scanner().compile(&query, &shape).is_err(),
                    (gpu, _) => gpu.is_none(),
                };
                if failed {
                    GPU_FAILED.store(true, Ordering::Relaxed);
                }
                PREPARING.store(false, Ordering::Release);
                if !failed {
                    // the query may be gone
                    let _ = done.send(());
                }
            });
        if started.is_err() {
            PREPARING.store(false, Ordering::Release);
            return None;
        }
        Some(Opening { shape, ready })
    }

    /// The column of `input` in a row group as it is stored, where the GPU can read it.
    fn packed(&self, source: &dyn TableSource, group: usize, input: &Input) -> Result<Option<PackedColumn>> {
        let rows = if input.double {
            DOUBLE_ROWS
        } else {
            STANDARD_VECTOR_SIZE
        };
        let vectors = source.group_rows(group).div_ceil(rows);
        let column = source.packed_column(group, input.column, MAX_ENTRIES)?;
        Ok(column.filter(|column| {
            column.vectors.len() == vectors
                && (input.nullable || !column.nulls)
                && (input.of_entry.is_none() || column.vectors.iter().all(|v| v.bits <= CODE_BITS))
        }))
    }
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
            ran: Mutex::new(None),
            failed: Mutex::new(None),
        })
    }
}

pub struct PhysicalGpuScan {
    plan: GpuScanPlan,
    fallback: Mutex<Option<Box<dyn PhysicalOperator>>>,
    /// the aggregate's rows, once it ran: a plan may read it again
    result: Mutex<Option<Arc<Output>>>,
    /// how that went, for `EXPLAIN ANALYZE`
    ran: Mutex<Option<Ran>>,
    /// the error it ended with, where [`PhysicalOperator::parallel_source`] could not give it
    failed: Mutex<Option<Error>>,
}

enum Ran {
    OnGpu {
        batches: usize,
        /// of the GPU's clock
        seconds: f64,
    },
    /// by the plan made without a GPU, and why
    OnCpu(String),
}

impl std::fmt::Debug for PhysicalGpuScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicalGpuScan")
            .field("table", &self.plan.scan.table.name)
            .field("inputs", &self.plan.scan.inputs)
            .field("query", &self.plan.scan.query)
            .finish()
    }
}

/// The values of a string group column met so far, whose places are the GPU's group numbers.
#[derive(Debug, Clone, Default)]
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

impl Found {
    /// What a batch copies of it.
    fn decoded_bytes(&self) -> usize {
        let values = match self {
            Self::Packed(column) => &column.made,
            Self::Values(values) => values,
        };
        size_of_val(values.as_slice())
    }
}

/// A column of a row group, as the batch has it.
enum Placed {
    Packed {
        column: PackedColumn,
        places: Vec<Place>,
        /// of the values no block has
        made: Option<Place>,
        /// per dictionary, where its lookup table is
        tables: Vec<u32>,
    },
    /// decoded by the CPU
    Values(Place),
}

/// Why a scan has no result of the GPU.
enum Stop {
    /// the query fails
    Error(Error),
    /// the data is not for the GPU
    Unfit(&'static str),
    /// a hash table of so many bits of places had too few
    Full(u32),
    /// the GPU failed
    Gpu(String),
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Stop::Error(error)
    }
}

type Scanned<T> = std::result::Result<T, Stop>;

const NOT_FOR_GPU: &str = "a string column without a small dictionary, a NULL the statistics do not know of, or a -0.0";
const NO_PLACE: &str = "rows in no group the GPU knows";
const NO_MEMORY: &str = "no memory for the table of its groups";
const NO_ROOM_FOR_BLOCKS: &str = "no memory for the blocks of its batches";
const NOT_READY: &str = "the GPU was not ready in time";
const NO_ROOM: &str = "no memory for the values the CPU decodes for it";
const MANY_GROUPS: &str = "more groups than the GPU has sums for";

impl Scan {
    /// Every scan's start that knows nothing of the data.
    fn start(&self) -> Start {
        Start {
            entries: vec![Entries::default(); self.inputs.len()],
            shape: Shape::new(self.inputs.len()),
            passing: 1.0,
        }
    }

    /// How many values each key has, with the strings met so far.
    fn dims(&self, entries: &[Entries]) -> Vec<u64> {
        let dims = self.keys.iter().map(|key| match key {
            Key::Range { count, nullable, .. } => count.saturating_add(u64::from(*nullable)),
            Key::Entries(input) => entries[*input].values.len().max(1) as u64,
        });
        dims.collect()
    }

    /// Gives `shape` the groups the strings met so far make. Where they are too many for a threadgroup, all batches share a
    /// table of them, which cannot grow: so it has room for a few strings more.
    fn lay_out(&self, entries: &[Entries], shape: &mut Shape) {
        shape.dims = self.dims(entries);
        shape.shared = self.query.slots(shape.groups()) > scan::MAX_SLOTS;
        if shape.shared {
            for (dim, key) in shape.dims.iter_mut().zip(&self.keys) {
                if let Key::Entries(_) = key {
                    *dim = (*dim + 1).next_power_of_two();
                }
            }
            let groups = shape.groups();
            if !has_places(&self.query, groups, self.table.row_count()) {
                shape.hashed = number_bits(groups);
            }
        }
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
            if input.validity {
                columns.push(Found::Packed(validity(source, group, input.column)?));
                continue;
            }
            if let Some(column) = self.packed(source, group, input)? {
                if input.shown && column.negative_zero {
                    return Ok(None);
                }
                columns.push(Found::Packed(column));
                continue;
            }
            if input.of_entry.is_some() {
                return Ok(None);
            }
            let chunk = source.read_group(group, &[input.column])?;
            let format = chunk.column(0).to_unified(rows);
            if !input.nullable && !format.validity.all_valid() && (0..rows).any(|row| !format.is_valid(row)) {
                return Ok(None);
            }
            if input.shown {
                let values = format.data::<f64>();
                let negative = |row| values[format.sel.get(row)].to_bits() == (-0.0f64).to_bits();
                if (0..rows).any(|row| format.is_valid(row) && negative(row)) {
                    return Ok(None);
                }
            }
            let mut values = vec![0i64; rows];
            copy_i64s(&format, rows, &mut values)?;
            columns.push(Found::Values(values));
        }
        Ok(Some(columns))
    }

    /// Adds a batch's sums to the totals.
    fn add_up(&self, dims: &[u64], sums: &[i128], totals: &mut BTreeMap<Vec<u64>, Vec<i128>>) -> Scanned<()> {
        let (passed, groups) = sums.split_last().ok_or_else(|| Stop::Gpu("no sums".into()))?;
        let mut counted = 0;
        for (group, sums) in groups.chunks(self.query.per_group()).enumerate() {
            if sums[0] == 0 {
                continue;
            }
            counted += sums[0];
            let mut rest = group;
            let mut numbers = vec![0u64; dims.len()];
            for (number, &dim) in numbers.iter_mut().zip(dims).rev() {
                *number = (rest % dim as usize) as u64;
                rest /= dim as usize;
            }
            let totals = totals.entry(numbers).or_insert_with(|| vec![0; sums.len()]);
            for (slot, (total, sum)) in totals.iter_mut().zip(sums).enumerate() {
                *total = self.query.combine(slot, *total, *sum);
            }
        }
        if counted != *passed {
            return Err(Stop::Unfit(NO_PLACE));
        }
        Ok(())
    }

    /// The aggregate's rows.
    fn rows_of(&self, mut totals: BTreeMap<Vec<u64>, Vec<i128>>, entries: &[Entries]) -> Result<DataChunk> {
        if self.keys.is_empty() && totals.is_empty() {
            // no groups give a row of no rows too
            totals.insert(Vec::new(), vec![0; self.query.per_group()]);
        }
        let groups: Vec<_> = totals.into_iter().collect();
        self.chunk_of(
            groups.len(),
            entries,
            |row, key| groups[row].0[key],
            |row, slot| groups[row].1[slot],
        )
    }

    /// The aggregate's rows of `count` groups: `number` gives the number of a group's key, and `slot` its rows (slot 0), sums
    /// and largest values.
    fn chunk_of(
        &self,
        count: usize,
        entries: &[Entries],
        number: impl Fn(usize, usize) -> u64,
        slot: impl Fn(usize, usize) -> i128,
    ) -> Result<DataChunk> {
        let mut columns = Vec::with_capacity(self.types.len());
        for (at, (key, ty)) in self.keys.iter().zip(&self.types).enumerate() {
            columns.push(match key {
                Key::Range {
                    min,
                    count: values,
                    shown,
                    ..
                } => vector_of(ty, count, |row| {
                    let number = number(row, at);
                    if number >= *values {
                        return None;
                    }
                    shown.value(min + i128::from(number))
                })?,
                Key::Entries(input) => {
                    let values = &entries[*input].values;
                    let mut vector = Vector::new(ty.clone(), values.len().max(1));
                    for (place, value) in values.iter().enumerate() {
                        vector.set_value(place, value)?;
                    }
                    let places: Vec<u32> = (0..count).map(|row| number(row, at) as u32).collect();
                    vector.slice(&SelectionVector::from_vec(places), count);
                    vector
                }
            });
        }
        // how many rows have a value, where not all do
        let valued = |row: usize, values: Option<usize>| slot(row, values.map_or(0, |values| 1 + values));
        for (aggregate, ty) in self.aggregates.iter().zip(&self.types[self.keys.len()..]) {
            columns.push(match *aggregate {
                Aggregate::Rows => vector_of(ty, count, |row| Some(slot(row, 0)))?,
                Aggregate::Count(at) => vector_of(ty, count, |row| Some(slot(row, 1 + at)))?,
                Aggregate::Sum(at, values) => {
                    vector_of(ty, count, |row| (valued(row, values) > 0).then(|| slot(row, 1 + at)))?
                }
                Aggregate::Extreme(at, distance) => {
                    let at = 1 + self.query.sums.len() + at;
                    vector_of(ty, count, |row| distance.value(slot(row, at)))?
                }
                Aggregate::Average(at, values, scale) => {
                    let power = 10u128.pow(scale) as f64;
                    let mut averages = Vector::new(ty.clone(), count.max(1));
                    for row in 0..count {
                        let values = valued(row, values);
                        if values > 0 {
                            // as the CPU's aggregate does, to the last bit
                            averages.data_mut::<f64>()[row] =
                                int_to_double(slot(row, 1 + at)) / (values as f64 * power);
                        } else {
                            averages.set_null(row, true);
                        }
                    }
                    averages
                }
            });
        }
        Ok(DataChunk::from_columns(columns, count))
    }
}

/// The aggregate's rows, for a plan to read more than once.
enum Output {
    Chunks(Vec<DataChunk>),
    Groups(Box<Groups>),
}

/// The groups a [`GroupTable`] has, of which those with rows are the aggregate's.
struct Groups {
    table: FilledTable,
    /// how many values each key has
    dims: Vec<u64>,
    entries: Vec<Entries>,
    /// the table's bytes of `memory_limit`
    _held: Held,
}

impl Groups {
    /// Gives `emit` the aggregate's rows of morsel `index`.
    fn emit(&self, scan: &Scan, index: usize, emit: &mut dyn FnMut(DataChunk) -> Result<()>) -> Result<()> {
        let view = self.table.view();
        let first = index * MORSEL_GROUPS;
        let last = (first + MORSEL_GROUPS).min(self.table.places());
        let mut strides = vec![1u64; self.dims.len()];
        for at in (1..strides.len()).rev() {
            strides[at - 1] = strides[at] * self.dims[at];
        }
        let sums = scan.query.sums.len();
        // their places and numbers
        let mut groups: Vec<(usize, u64)> = Vec::with_capacity(STANDARD_VECTOR_SIZE);
        let mut next = first;
        while next < last {
            groups.clear();
            while next < last && groups.len() < STANDARD_VECTOR_SIZE {
                if view.rows(next) > 0 {
                    groups.push((next, view.number(next)));
                }
                next += 1;
            }
            if groups.is_empty() {
                break;
            }
            emit(scan.chunk_of(
                groups.len(),
                &self.entries,
                |row, key| groups[row].1 / strides[key] % self.dims[key],
                |row, slot| match slot {
                    0 => view.rows(groups[row].0).into(),
                    slot if slot <= sums => view.sum(groups[row].0, slot - 1).into(),
                    slot => view.largest(groups[row].0, slot - 1 - sums).into(),
                },
            )?)?;
        }
        Ok(())
    }

    fn morsels(&self) -> usize {
        self.table.places().div_ceil(MORSEL_GROUPS)
    }
}

/// The [`GroupTable`] of a scan, while batches add into it.
struct Filling {
    table: GroupTable,
    held: Held,
    /// the bits of a hash table's places; 0 where every group has one
    places: u32,
    /// groups and rows of the batches that are done, and the rows of those the GPU has
    groups: usize,
    rows: usize,
    under_way: usize,
    /// in a thousand rows of the last of them, how many groups the table did not have, and some more
    fresh: usize,
}

impl Filling {
    /// How many groups it may have once batches of `rows` rows more are done.
    fn expected(&self, rows: usize) -> usize {
        self.groups + (self.under_way + rows) * self.fresh / 1000
    }

    fn has_room(&self, rows: usize) -> bool {
        self.places == 0 || self.expected(rows) <= (1 << self.places) / 10 * MAX_LOAD_TENTHS
    }

    /// Takes what the kernel counted of a batch of `rows` rows.
    fn count(&mut self, counts: &[i128], rows: usize) -> Scanned<()> {
        self.under_way -= rows;
        if self.places == 0 {
            return Ok(());
        }
        let &[fresh, outside, full] = counts else {
            return Err(Stop::Gpu("a batch without counts".into()));
        };
        if outside > 0 {
            return Err(Stop::Unfit(NO_PLACE));
        }
        if full > 0 {
            return Err(Stop::Full(self.places));
        }
        let fresh = fresh as usize;
        self.groups += fresh;
        self.rows += rows;
        self.fresh = (fresh * 1250 / rows.max(1) + 1).min(1000);
        Ok(())
    }
}

/// What a scan did so far.
#[derive(Default)]
struct Progress {
    /// by each key's number (its place in the key's range or values), the group's rows and sums
    totals: BTreeMap<Vec<u64>, Vec<i128>>,
    /// where there are too many of them for that
    table: Option<Filling>,
    batches: usize,
    /// the GPU took
    seconds: f64,
}

/// A batch the GPU has: how many values each key had, its rows, and what its copies hold of the query's memory.
type UnderWay<'a> = (Vec<u64>, usize, Pending<'a>, Held);

/// Has the scanner let go of what it keeps, however the scan ends.
struct LetGo<'a>(&'a Scanner);

impl Drop for LetGo<'_> {
    fn drop(&mut self) {
        self.0.let_go();
    }
}

impl Progress {
    /// Waits for a batch and adds it up.
    fn finish(&mut self, scan: &Scan, (dims, rows, pending, _held): UnderWay<'_>) -> Scanned<()> {
        let (sums, seconds) = pending.wait().map_err(Stop::Gpu)?;
        self.seconds += seconds;
        match &mut self.table {
            Some(table) => table.count(&sums, rows),
            None => scan.add_up(&dims, &sums, &mut self.totals),
        }
    }
}

impl GpuScanPlan {
    /// The aggregate's rows, and the batches and seconds it took the GPU.
    fn run(&self) -> Scanned<(Output, usize, f64)> {
        let mut places = 0;
        loop {
            match self.run_with(places) {
                // rare, as it takes many more new groups in a batch than in the one before: from the start, with more room
                Err(Stop::Full(had)) => places = had + 2,
                done => return done,
            }
        }
    }

    /// The GPU, once it is open.
    fn gpu() -> Scanned<&'static Gpu> {
        Gpu::opened().ok_or(Stop::Unfit(NOT_READY))
    }

    /// Where a thread still opens the GPU, reads what the scan needs into memory meanwhile. Waits no longer than
    /// the CPU would take for a good part of the query: that then finds the blocks in memory.
    fn read_until_open(&self, source: &dyn TableSource, groups: &[usize], threads: usize) -> Scanned<()> {
        let Some(opening) = self.opening.lock().take() else {
            return Ok(());
        };
        for groups in groups.chunks(threads.max(1)) {
            interrupt::check()?;
            match opening.try_recv() {
                Ok(()) => return Ok(()),
                Err(TryRecvError::Disconnected) => return Err(Stop::Gpu("it did not open".into())),
                Err(TryRecvError::Empty) => {}
            }
            workers::parts(threads, groups.len(), |at| {
                self.scan.find(source, groups[at]).map(|_| ())
            })?;
        }
        let rows: usize = groups.iter().map(|&group| source.group_rows(group)).sum();
        let until = Instant::now() + Duration::from_nanos((rows * FIRST_RUN_WAIT / threads.max(1)) as u64);
        loop {
            interrupt::check()?;
            match opening.recv_timeout(Duration::from_millis(5).min(until.saturating_duration_since(Instant::now()))) {
                Ok(()) => return Ok(()),
                Err(RecvTimeoutError::Disconnected) => return Err(Stop::Gpu("it did not open".into())),
                Err(RecvTimeoutError::Timeout) if Instant::now() >= until => return Err(Stop::Unfit(NOT_READY)),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// [`Self::run`], where a hash table has at least `1 << places` places.
    fn run_with(&self, places: u32) -> Scanned<(Output, usize, f64)> {
        let scan = &self.scan;
        let source = scan.table.source().ok_or(Stop::Unfit("the rows are in memory"))?;
        let threads = temporary::current().threads();
        let groups = scan.groups(&*source);
        self.read_until_open(&*source, &groups, threads)?;
        let scanner = Self::gpu()?.scanner();
        // dropped after the batches under way, which give their buffers back to the scanner
        let _let_go = LetGo(scanner);
        let mut entries = self.start.entries.clone();
        let mut shape = self.start.shape.clone();
        let mut progress = Progress::default();
        let mut pending: VecDeque<UnderWay<'_>> = VecDeque::new();
        let first = {
            let mut shape = shape.clone();
            scan.lay_out(&entries, &mut shape);
            shape.hashed.map_or(0, |_| FIRST_BATCH_GROUPS.min(groups.len()))
        };
        let (first, rest) = groups.split_at(first);
        for groups in first.chunks(FIRST_BATCH_GROUPS).chain(rest.chunks(BATCH_GROUPS)) {
            interrupt::check()?;
            // where the values are is in the blocks, so finding it reads a little of each: on all threads, as it takes
            // the CPU longer than adding up takes the GPU
            let found = workers::parts(threads, groups.len(), |at| scan.find(&*source, groups[at]))?;
            let mut held = temporary::current().held(MemoryTag::ColumnData);
            let decoded: usize = found.iter().flatten().flatten().map(Found::decoded_bytes).sum();
            while !held.try_grow(decoded) {
                // the batches under way have some
                let done = pending.pop_front().ok_or(Stop::Unfit(NO_ROOM))?;
                progress.finish(scan, done)?;
            }
            let mut batch = Batch::of(&scan.query);
            for (&group, found) in groups.iter().zip(found) {
                let found = found.ok_or(Stop::Unfit(NOT_FOR_GPU))?;
                self.add_group(source.group_rows(group), found, &mut batch, &mut entries)?;
            }
            if batch.vectors() == 0 {
                continue;
            }
            // buffers are of whole powers of two, and a GPU without the process's memory has copies of the blocks too
            while !held.try_grow(batch.copied_bytes().saturating_sub(held.bytes())) {
                let done = pending.pop_front().ok_or(Stop::Unfit(NO_ROOM))?;
                progress.finish(scan, done)?;
            }
            let rows: usize = groups.iter().map(|&group| source.group_rows(group)).sum();
            if progress.table.is_some() {
                let outgrown = scan.dims(&entries).iter().zip(&shape.dims).any(|(now, had)| now > had);
                if outgrown {
                    return Err(Stop::Unfit(MANY_GROUPS));
                }
            } else {
                scan.lay_out(&entries, &mut shape);
                if shape.shared {
                    if progress.batches > 0 {
                        return Err(Stop::Unfit(MANY_GROUPS));
                    }
                    let places = shape.hashed.map_or(0, |bits| {
                        let rows = rows * 10 / MAX_LOAD_TENTHS;
                        places
                            .max(rows.next_power_of_two().ilog2())
                            .clamp(Scramble::new(bits).min_places(), bits)
                    });
                    progress.table = Some(self.table(&shape, places)?);
                }
            }
            if !scanner.takes(&scan.query, &shape, &batch) {
                return Err(Stop::Unfit(MANY_GROUPS));
            }
            while let Some(table) = &progress.table
                && !table.has_room(rows)
                && let Some(done) = pending.pop_front()
            {
                progress.finish(scan, done)?;
            }
            if progress.table.as_ref().is_some_and(|table| !table.has_room(rows)) {
                progress.table = progress.table.take().map(|t| self.grown(t, &shape, rows)).transpose()?;
            }
            if pending.len() >= IN_FLIGHT
                && let Some(done) = pending.pop_front()
            {
                progress.finish(scan, done)?;
            }
            let into = progress.table.as_ref().map(|filling| &filling.table);
            let running = scanner.submit_into(&scan.query, &mut shape, batch, into);
            let running = running.map_err(Stop::Gpu)?;
            if let Some(table) = &mut progress.table {
                table.under_way += rows;
            }
            progress.batches += 1;
            pending.push_back((shape.dims.clone(), rows, running, held));
        }
        for done in pending {
            progress.finish(scan, done)?;
        }
        let Progress {
            totals,
            table,
            batches,
            seconds,
        } = progress;
        let Some(Filling { table, held, .. }) = table else {
            return Ok((Output::Chunks(vec![scan.rows_of(totals, &entries)?]), batches, seconds));
        };
        let table = table.filled().map_err(Stop::Gpu)?;
        if table.lost() > 0 {
            return Err(Stop::Unfit(NO_PLACE));
        }
        let groups = Groups {
            table,
            dims: shape.dims,
            entries,
            _held: held,
        };
        Ok((Output::Groups(Box::new(groups)), batches, seconds))
    }

    /// A table for all batches of `shape`, and what it holds of the query's memory. A hash table has `1 << places` places.
    fn table(&self, shape: &Shape, places: u32) -> Scanned<Filling> {
        let query = &self.scan.query;
        let scanner = Self::gpu()?.scanner();
        let bytes = GroupTable::bytes(query, shape, places).unwrap_or(usize::MAX);
        if !fits(query, shape.groups(), self.scan.table.row_count()) || bytes > scanner.max_table_bytes() {
            return Err(Stop::Unfit(MANY_GROUPS));
        }
        let mut held = temporary::current().held(MemoryTag::HashTable);
        if !held.try_grow(bytes) {
            // the CPU's plan can spill
            return Err(Stop::Unfit(NO_MEMORY));
        }
        Ok(Filling {
            table: scanner.table(query, shape, places).map_err(Stop::Gpu)?,
            held,
            places,
            groups: 0,
            rows: 0,
            under_way: 0,
            fresh: 1000,
        })
    }

    /// A larger hash table with what is in `filling`, which no batch adds into now, with room for `rows` rows more.
    fn grown(&self, filling: Filling, shape: &Shape, rows: usize) -> Scanned<Filling> {
        let needed = filling.expected(rows) * 10 / MAX_LOAD_TENTHS;
        let places = needed.next_power_of_two().ilog2().max(filling.places + 1);
        let mut grown = self.table(shape, places)?;
        (grown.groups, grown.rows, grown.fresh) = (filling.groups, filling.rows, filling.fresh);
        let threads = temporary::current().threads();
        filling.table.move_to(&mut grown.table, threads).map_err(Stop::Gpu)?;
        Ok(grown)
    }

    /// Adds the vectors of a row group of `rows` rows to `batch`.
    fn add_group(&self, rows: usize, found: Vec<Found>, batch: &mut Batch, entries: &mut [Entries]) -> Scanned<()> {
        let columns = self.scan.inputs.iter().zip(entries).zip(found);
        let columns = columns.map(|((input, entries), found)| self.place(input, found, batch, entries));
        let columns = columns.collect::<Scanned<Vec<_>>>()?;
        for (v, first) in (0..rows).step_by(STANDARD_VECTOR_SIZE).enumerate() {
            batch
                .vector(STANDARD_VECTOR_SIZE.min(rows - first))
                .map_err(Stop::Gpu)?;
            for (input, column) in self.scan.inputs.iter().zip(&columns) {
                if input.double {
                    add_doubles(column, v, rows - first, batch)?;
                    continue;
                }
                match column {
                    Placed::Packed {
                        column,
                        places,
                        made,
                        tables,
                    } => {
                        let at = column.vectors[v];
                        let place = match at.block {
                            _ if at.bits == 0 => None,
                            PackedVector::MADE => *made,
                            block => Some(places[block]),
                        };
                        if let Some(runs) = at.runs {
                            let values = place.zip(Some(at.byte));
                            let (Some(values), Some(made)) = (values, *made) else {
                                return Err(internal("runs that are nowhere").into());
                            };
                            let tile = batch.runs(values, at.bits, runs.values, (made, runs.byte));
                            tile.map_err(|_| Stop::Unfit("a block is not as its header says"))?;
                            continue;
                        }
                        let table = tables.get(at.dictionary).copied().unwrap_or(0);
                        batch.tile(place, at.byte, at.bits, at.base, at.delta, at.running, table)
                    }
                    Placed::Values(place) => batch.tile(Some(*place), first * 8, 64, 0, 0, false, 0),
                }
                // the GPU is not to blame: the CPU says what is wrong with the block
                .map_err(|_| Stop::Unfit("a block is not as its header says"))?;
            }
        }
        Ok(())
    }

    /// Makes `batch` hold a column of a row group.
    fn place(&self, input: &Input, found: Found, batch: &mut Batch, entries: &mut Entries) -> Scanned<Placed> {
        let scanner = Self::gpu()?.scanner();
        let column = match found {
            Found::Packed(column) => column,
            Found::Values(values) => return Ok(Placed::Values(scanner.values(batch, &values).map_err(Stop::Gpu)?)),
        };
        let places = column.blocks.iter().map(|block| scanner.block(batch, block));
        let places = places.collect::<std::result::Result<Vec<_>, _>>().map_err(Stop::Gpu)?;
        let made = (!column.made.is_empty()).then(|| scanner.values(batch, &column.made));
        let made = made.transpose().map_err(Stop::Gpu)?;
        let mut tables = Vec::new();
        for dictionary in &column.dictionaries {
            // the string it fails for may be in no row the filter leaves: the CPU tells
            let table = lookup_table(dictionary, input, column.nulls, entries);
            tables.push(
                batch.table(&table.map_err(|_| Stop::Unfit("an expression fails for a string of a dictionary"))?),
            );
        }
        Ok(Placed::Packed {
            column,
            places,
            made,
            tables,
        })
    }
}

/// Adds the two halves of vector `v` of a `DOUBLE` column to `batch`, where the row group has `rows` rows from it on.
fn add_doubles(column: &Placed, v: usize, rows: usize, batch: &mut Batch) -> Scanned<()> {
    for half in 0..2 {
        let first = 2 * v + half;
        let added = match column {
            _ if rows <= half * DOUBLE_ROWS => batch.tile(None, 0, 0, 0, 0, false, 0),
            Placed::Values(place) => batch.tile(Some(*place), first * DOUBLE_ROWS * 8, 64, 0, 0, false, 0),
            Placed::Packed {
                column, places, made, ..
            } => {
                let at = column.vectors[first];
                let place = match at.block {
                    _ if at.bits == 0 => None,
                    PackedVector::MADE => *made,
                    block => Some(places[block]),
                };
                let nowhere = || internal("numbers that are nowhere");
                if let Some(runs) = at.runs {
                    let values = (place.ok_or_else(nowhere)?, at.byte);
                    batch.runs(values, at.bits, runs.values, (made.ok_or_else(nowhere)?, runs.byte))
                } else {
                    let (form, exceptions) = match at.form {
                        PackedForm::Values => (Form::Keys, None),
                        PackedForm::Bits => (Form::Bits, None),
                        PackedForm::Decimals {
                            factor,
                            exponent,
                            exceptions,
                        } => (Form::Decimals { factor, exponent }, exceptions),
                    };
                    let exceptions = match exceptions {
                        Some(of) => Some((made.ok_or_else(nowhere)?, of.byte, of.values)),
                        None => None,
                    };
                    batch.double((place, at.byte), at.bits, at.base, form, exceptions)
                }
            }
        };
        added.map_err(|_| Stop::Unfit("a block is not as its header says"))?;
    }
    Ok(())
}

/// Which rows of a column of a row group are not NULL, as 1 and 0: as the storage has it, or as the CPU reads it.
fn validity(source: &dyn TableSource, group: usize, column: usize) -> Result<PackedColumn> {
    let rows = source.group_rows(group);
    let vectors = rows.div_ceil(STANDARD_VECTOR_SIZE);
    if let Some(packed) = source.packed_validity(group, column)?
        && packed.vectors.len() == vectors
    {
        return Ok(packed);
    }
    let chunk = source.read_group(group, &[column])?;
    let format = chunk.column(0).to_unified(rows);
    let word = |at: usize| {
        let rows = (64 * at..rows.min(64 * at + 64)).enumerate();
        rows.fold(0, |word, (bit, row)| word | i64::from(format.is_valid(row)) << bit)
    };
    let of_vector = |v: usize| PackedVector {
        block: PackedVector::MADE,
        byte: v * STANDARD_VECTOR_SIZE / 8,
        bits: 1,
        ..PackedVector::default()
    };
    Ok(PackedColumn {
        made: (0..rows.div_ceil(64)).map(word).collect(),
        vectors: (0..vectors).map(of_vector).collect(),
        ..PackedColumn::default()
    })
}

/// What the GPU looks up for the entries of a dictionary of `input`, by code: their group numbers, or whether they pass its
/// test.
fn lookup_table(dictionary: &DataChunk, input: &Input, nulls: bool, entries: &mut Entries) -> Result<Vec<u32>> {
    let Some(of_entry) = &input.of_entry else {
        return Err(internal("a dictionary of no strings"));
    };
    // entry 0 is the NULL's; codes past the last entry are in the table too, as the GPU does not check them
    let mut table = vec![if input.test { 0 } else { NO_GROUP }; 1 << CODE_BITS];
    let values = execute(of_entry, dictionary)?;
    let codes = usize::from(!nulls)..dictionary.len();
    if input.test {
        let format = values.to_unified(dictionary.len());
        let holds = format.data::<bool>();
        for code in codes {
            table[code] = (format.is_valid(code) && holds[format.sel.get(code)]).into();
        }
    } else {
        for code in codes {
            table[code] = entries.number(values.get_value(code));
        }
    }
    Ok(table)
}

fn internal(message: &str) -> Error {
    Error::new(ErrorKind::Internal, format!("GPU scan: {message}"))
}

impl PhysicalGpuScan {
    fn result(&self) -> Result<Arc<Output>> {
        if let Some(error) = self.failed.lock().take() {
            return Err(error);
        }
        let mut result = self.result.lock();
        if let Some(output) = &*result {
            return Ok(output.clone());
        }
        let (output, ran) = match self.plan.run() {
            Ok((output, batches, seconds)) => (output, Ran::OnGpu { batches, seconds }),
            // the batches under way kept their blocks in memory, which the CPU's plan does without
            Err(Stop::Error(error)) if error.kind == ErrorKind::OutOfMemory => {
                (self.run_fallback()?, Ran::OnCpu(NO_ROOM_FOR_BLOCKS.into()))
            }
            Err(Stop::Error(error)) => return Err(error),
            Err(Stop::Full(_)) => (self.run_fallback()?, Ran::OnCpu(MANY_GROUPS.into())),
            Err(Stop::Unfit(why)) => (self.run_fallback()?, Ran::OnCpu(why.into())),
            // a GPU that failed once is not tried again
            Err(Stop::Gpu(why)) if self.plan.auto => {
                GPU_FAILED.store(true, Ordering::Relaxed);
                (self.run_fallback()?, Ran::OnCpu(format!("the GPU failed: {why}")))
            }
            Err(Stop::Gpu(why)) => return Err(internal(&why)),
        };
        *self.ran.lock() = Some(ran);
        Ok(result.insert(Arc::new(output)).clone())
    }

    /// Runs the plan made without this operator.
    fn run_fallback(&self) -> Result<Output> {
        let plan = self.fallback.lock().take();
        let plan = plan.ok_or_else(|| internal("its plan for the CPU ran already"))?;
        let collector = PhysicalResultCollector::new(plan);
        let threads = temporary::current().threads();
        profiler::with_profiler(None, || execute_plan_with(&collector, threads))?;
        let chunks = collector.take_result()?.into_memory()?.chunks().cloned().collect();
        Ok(Output::Chunks(chunks))
    }
}

impl PhysicalOperator for PhysicalGpuScan {
    fn name(&self) -> &'static str {
        "GPU_SCAN_AGGREGATE"
    }
    fn explain_details(&self) -> Vec<String> {
        let mut details = vec![
            format!("GPU: {}", Gpu::opened().map_or("not open yet", Gpu::name)),
            format!("Table: {}", self.plan.scan.table.name),
        ];
        match &*self.ran.lock() {
            Some(Ran::OnGpu { batches, seconds }) => {
                details.push(format!("Batches: {batches}"));
                details.push(format!("GPU Time: {:.1} ms", seconds * 1e3));
            }
            Some(Ran::OnCpu(why)) => details.push(format!("Ran on the CPU: {why}")),
            None => {}
        }
        details
    }
    fn types(&self) -> &[LogicalType] {
        &self.plan.scan.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(Reading::default())
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let reading = state.downcast_mut::<Reading>().expect("GPU scan state");
        let output = self.result()?;
        while reading.ready.is_empty() {
            let next = reading.next;
            reading.next += 1;
            match &*output {
                // a source's chunks have rows
                Output::Chunks(chunks) => match chunks.get(next) {
                    Some(chunk) => reading.ready.extend((!chunk.is_empty()).then(|| chunk.clone())),
                    None => return Ok(None),
                },
                Output::Groups(groups) if next < groups.morsels() => {
                    groups.emit(&self.plan.scan, next, &mut |chunk| {
                        reading.ready.push_back(chunk);
                        Ok(())
                    })?;
                }
                Output::Groups(_) => return Ok(None),
            }
        }
        Ok(reading.ready.pop_front())
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        let output = match self.result() {
            Ok(output) => output,
            Err(error) => {
                // for `get_data`, which comes next, to give
                *self.failed.lock() = Some(error);
                return None;
            }
        };
        let morsels = match &*output {
            Output::Chunks(chunks) => chunks.len(),
            Output::Groups(groups) => groups.morsels(),
        };
        (morsels > 1).then(|| (Box::new(output) as SharedSourceState, morsels))
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        match &**state.downcast_ref::<Arc<Output>>().expect("GPU scan output") {
            Output::Chunks(chunks) => match chunks.get(index) {
                Some(chunk) if !chunk.is_empty() => emit(chunk.clone()),
                _ => Ok(()),
            },
            Output::Groups(groups) => groups.emit(&self.plan.scan, index, emit),
        }
    }
}

/// How far a single thread is with the rows.
#[derive(Default)]
struct Reading {
    /// the next chunk, or morsel of groups
    next: usize,
    ready: VecDeque<DataChunk>,
}

#[cfg(test)]
mod tests {
    use pintaildb_gpu::query::{day_of_month, day_of_year, month_of};

    use super::*;

    #[test]
    fn the_gpu_is_not_opened_ahead_for_a_small_file() {
        assert!(!open_ahead(0));
        assert!(!open_ahead(OPEN_AHEAD_BYTES - 1));
    }

    #[test]
    fn months_and_days_are_those_of_the_calendar() {
        let mut of_year = 0;
        for days in CALENDAR_DAYS {
            let (year, month, day) = Date(days as i32).to_ymd();
            let number = month_of(days);
            assert_eq!(number, i64::from(year) * 12 + i64::from(month) - 1, "day {days}");
            assert_eq!(day_of_month(days), i64::from(day), "day {days}");
            of_year = if (month, day) == (1, 1) { 1 } else { of_year + 1 };
            assert_eq!(day_of_year(days), of_year, "day {days}");
            if day == 1 {
                let shown = Shown::Months { months: 1, unit: 1 };
                assert_eq!(shown.value(number.into()), Some(days.into()), "day {days}");
            }
        }
    }
}
