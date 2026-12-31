//! `count(DISTINCT x)` of an integer by group, above a join (TPC-H Q16):
//!
//! ```sql
//! SELECT p_brand, p_type, p_size, count(DISTINCT ps_suppkey) FROM partsupp JOIN part ON p_partkey = ps_partkey
//! GROUP BY ALL
//! ```
//!
//! The plan has two aggregates for it: one groups by the groups and `x`, which leaves each value of a group once, and
//! the other counts those. Each row then has its texts hashed, compared and copied with every value of `x`.
//! [`PhysicalDistinctCounts`] does both at once: a thread numbers its groups, which it finds by the join's build row
//! ([`GroupTable::find_or_create_joined`]), and keeps of each row the number of its group and its value in 64 bits. These
//! lie in partitions by the hash of the group, so that at the end each partition's are told apart on their own, in a
//! table that fits the caches, by whichever thread takes it.
//!
//! What this is not for goes to the two aggregates, which can spill, also half way through: many groups
//! ([`MAX_GROUPS`]), values too large for their bits, and more rows than there is memory for ([`Ordinary`]).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::{LogicalType, PhysicalType};
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};

use super::expression_executor::execute;
use super::group_table::{GroupTable, partition_of_hash};
use super::physical::{
    LocalSinkState, PhysicalAggregate, PhysicalOperator, SharedSourceState, SourceState, parallel_expression,
};
use super::temporary::{self, OperatorMemory};
use super::{create_physical, execute_plan_with, mark_columns_read, profiler, tell_columns_read};
use crate::function::aggregates::AggregateKind;
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};
use pintaildb_parser::ast::JoinType;

/// How many partitions the groups go into, a power of two: a million rows are some 8,000 in each.
const PARTITIONS: usize = 128;
/// How many groups a thread numbers at most: past the caches, tables that spill or that the threads share do better.
const MAX_GROUPS: usize = 1 << 16;
/// The bits of a key that a value takes, those above them being the number of its group in its partition.
const VALUE_BITS: u32 = 42;
/// What is added to a value to make it one of [`VALUE_BITS`]; 0 stands for NULL.
const VALUE_BIAS: i64 = 1 << (VALUE_BITS - 1);
/// The groups of a partition, those of all threads together, have to be fewer than this. So no key is the largest number
/// there is, as [`Seen`] keeps a key plus one.
const MAX_PARTITION_GROUPS: usize = 1 << (u64::BITS - VALUE_BITS);
/// From how many keys on a thread leaves out those it has twice.
const COMPACT_FROM: usize = 1 << 21;
/// A filtered table has about one row in this many left.
const FILTERED_PART: usize = 5;
/// By how many rows of a chunk it is told whether rows come with those of the same groups side by side.
const REPEATED_SAMPLE: usize = 256;
/// How many bytes a thread takes from the limit ahead of what it needs.
const AHEAD: usize = 256 << 10;
/// With fewer keys than this, one thread puts out the groups.
const PARALLEL_KEYS: usize = 20_000;

/// The two aggregates of a plan that [`PhysicalDistinctCounts`] can take the place of.
pub(super) struct Shape {
    /// how many projections are between them
    between: usize,
    /// by the groups of the upper one, then `x`: the position of the group of the lower one
    order: Vec<usize>,
}

/// Whether `op` is a count of distinct integers by group, above a join. Not inlined: `create_physical` has a frame on
/// the stack for each level of the plan.
#[inline(never)]
pub(super) fn shape_of(op: &LogicalOperator) -> Option<Shape> {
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
    // few groups of small integers are found by their values alone
    if groups.is_empty()
        || aggregates.is_empty()
        || grouping_sets.len() > 1
        || !grouping_functions.is_empty()
        || perfect_hash.as_ref().is_some_and(|ranges| ranges.perfect)
    {
        return None;
    }
    let mut projections = Vec::new();
    let mut below = op.children.first()?;
    while let LogicalOperatorKind::Projection { expressions, .. } = &below.kind {
        projections.push(expressions);
        below = below.children.first()?;
    }
    let LogicalOperatorKind::Aggregate {
        groups: values,
        aggregates: none,
        grouping_sets,
        grouping_functions,
        ..
    } = &below.kind
    else {
        return None;
    };
    if !none.is_empty()
        || grouping_sets.len() > 1
        || !grouping_functions.is_empty()
        || values.len() != groups.len() + 1
        || !values.iter().all(parallel_expression)
        || !is_joined(below.children.first()?)
    {
        return None;
    }
    let position = |expr: &BoundExpr| {
        let mut expr = expr;
        for expressions in &projections {
            let BoundExprKind::Reference(at) = expr.kind else {
                return None;
            };
            expr = expressions.get(at)?;
        }
        match expr.kind {
            BoundExprKind::Reference(at) => Some(at),
            _ => None,
        }
    };
    let mut order = groups.iter().map(position).collect::<Option<Vec<_>>>()?;
    let mut left = (0..values.len()).filter(|at| !order.contains(at));
    let value = left.next()?;
    // (a group that is there twice leaves two)
    if left.next().is_some() || !is_integer(&values[value].return_type) {
        return None;
    }
    order.push(value);
    let types: Vec<LogicalType> = order[..groups.len()]
        .iter()
        .map(|&at| values[at].return_type.clone())
        .collect();
    let counts = |a: &BoundAggregate| {
        a.function.export.is_none()
            && !a.distinct
            && a.filter.is_none()
            && a.order_by.is_empty()
            && a.return_type == LogicalType::BIGINT
            && match (a.function.kind, a.children.as_slice()) {
                (AggregateKind::CountStar, []) => true,
                (AggregateKind::Count, [argument]) => position(argument) == Some(value),
                _ => false,
            }
    };
    (GroupTable::supports(&types) && aggregates.iter().all(counts)).then_some(Shape {
        between: projections.len(),
        order,
    })
}

/// Whether the rows of `op` come out of a join, whose build rows tell the groups.
fn is_joined(op: &LogicalOperator) -> bool {
    match &op.kind {
        LogicalOperatorKind::Join { .. } => true,
        LogicalOperatorKind::Projection { .. }
        | LogicalOperatorKind::Filter { .. }
        | LogicalOperatorKind::ColumnSelect { .. }
        | LogicalOperatorKind::MarkJoin { .. } => op.children.first().is_some_and(is_joined),
        _ => false,
    }
}

/// How many rows of the probe side of the join that `op` gives the rows of ([`is_joined`]) there are for each row of its
/// build side, about: by the sizes of the largest tables on both sides, as filters of the build side drop the rows of the
/// other too, and those of the probe side drop most rows, as the optimizer takes it. 0 where that is not known. The
/// optimizer's own estimate does not do here: once a plan is about to run, it takes filters that drop nothing, such as
/// those of joins, for ones that drop most rows.
fn rows_per_build_row(op: &LogicalOperator) -> u64 {
    fn largest_table(op: &LogicalOperator, filtered: bool) -> usize {
        let own = match &op.kind {
            LogicalOperatorKind::Get { table, filters, .. } => {
                if filtered && filters.iter().any(drops_rows) {
                    table.row_count() / FILTERED_PART
                } else {
                    table.row_count()
                }
            }
            _ => 0,
        };
        op.children
            .iter()
            .map(|child| largest_table(child, filtered))
            .fold(own, usize::max)
    }
    match &op.kind {
        LogicalOperatorKind::Join {
            join_type: JoinType::Inner | JoinType::Left,
            ..
        } => {
            let (probe, build) = (
                largest_table(&op.children[0], true),
                largest_table(&op.children[1], false),
            );
            probe.checked_div(build).unwrap_or(0) as u64
        }
        _ => op.children.first().map_or(0, rows_per_build_row),
    }
}

/// Whether the query itself has the filter: not one that joins made of their keys, or that leaves out NULLs alone.
fn drops_rows(filter: &BoundExpr) -> bool {
    !matches!(
        filter.kind,
        BoundExprKind::JoinFilter { .. } | BoundExprKind::TopNFilter { .. }
    ) && filter.alias != crate::optimizer::statistics::JOIN_STATS_FILTER
}

fn is_integer(ty: &LogicalType) -> bool {
    use PhysicalType::*;
    matches!(
        ty.physical_type(),
        Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64
    )
}

/// The operator for `op`, whose [`shape_of`] is `shape`.
#[inline(never)]
pub(super) fn plan(op: LogicalOperator, shape: &Shape) -> Box<dyn PhysicalOperator> {
    let types = op.types();
    let LogicalOperatorKind::Aggregate { aggregates, .. } = op.kind else {
        unreachable!("an aggregate, by its shape");
    };
    let mut below = op.children;
    for _ in 0..shape.between {
        below = below.remove(0).children;
    }
    let lower = below.remove(0);
    let repeats = rows_per_build_row(&lower.children[0]);
    let mut children: Vec<_> = lower.children.into_iter().map(create_physical).collect();
    tell_columns_read(&lower.kind, &mut children);
    if let LogicalOperatorKind::Aggregate { groups, .. } = &lower.kind {
        let (_, groups_of) = shape.order.split_last().expect("a value");
        let mut joined = vec![false; children[0].types().len()];
        for &at in groups_of {
            mark_columns_read(&groups[at], &mut joined);
        }
        children[0].set_groups_joined(&joined, repeats);
    }
    let LogicalOperatorKind::Aggregate { groups, .. } = lower.kind else {
        unreachable!("an aggregate, by its shape");
    };
    let values: Vec<BoundExpr> = shape.order.iter().map(|&at| groups[at].clone()).collect();
    Box::new(PhysicalDistinctCounts {
        types,
        values,
        aggregates,
        children,
        ordinary: OnceLock::new(),
        is_ordinary: AtomicBool::new(false),
        memory: OperatorMemory::new(MemoryTag::HashTable),
        lone: Mutex::new(None),
        numbered: RwLock::default(),
        partitions_left: AtomicUsize::new(PARTITIONS),
    })
}

pub struct PhysicalDistinctCounts {
    types: Vec<LogicalType>,
    /// the groups, then the value that is counted
    values: Vec<BoundExpr>,
    aggregates: Vec<BoundAggregate>,
    children: Vec<Box<dyn PhysicalOperator>>,
    ordinary: OnceLock<Ordinary>,
    /// whether the rows go to `ordinary`, those of every thread
    is_ordinary: AtomicBool,
    memory: OperatorMemory,
    /// what a pipeline on one thread sank
    lone: Mutex<Option<Local>>,
    /// what the threads that are done have
    numbered: RwLock<Vec<Numbered>>,
    /// how many partitions are not put out yet; not set back, as a plan runs once (each round of a recursive CTE has its own)
    partitions_left: AtomicUsize,
}

impl std::fmt::Debug for PhysicalDistinctCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicalDistinctCounts")
            .field("values", &self.values)
            .field("aggregates", &self.aggregates)
            .finish_non_exhaustive()
    }
}

/// The two aggregates of the plan, for the rows that this operator is not for.
struct Ordinary {
    /// groups the values, given to it as columns
    lower: Arc<PhysicalAggregate>,
    /// counts what `lower` gives
    upper: PhysicalAggregate,
}

/// What a thread sank: numbered, until the rows go to the two aggregates.
struct Local {
    numbered: Numbered,
    ordinary: Option<LocalSinkState>,
}

/// The groups of a thread, and the keys of its rows.
struct Numbered {
    table: GroupTable,
    /// by the id of a group: its partition, and its number there
    places: Vec<(u8, u32)>,
    /// by partition, the ids of its groups by their number
    groups: Vec<Vec<usize>>,
    /// by partition, of each row the number of its group above [`VALUE_BITS`] of its value
    keys: Vec<Vec<u64>>,
    /// how many keys there are, and with how many the next look for those that are there twice is due
    count: usize,
    compact_at: usize,
    /// what it took from the limit
    held: usize,
    /// of the rows of a chunk, their values in [`VALUE_BITS`]
    codes: Vec<u64>,
}

impl Numbered {
    fn new(types: Vec<LogicalType>) -> Result<Self> {
        Ok(Self {
            table: GroupTable::new(types)?,
            places: Vec::new(),
            groups: vec![Vec::new(); PARTITIONS],
            keys: vec![Vec::new(); PARTITIONS],
            count: 0,
            compact_at: COMPACT_FROM,
            held: 0,
            codes: Vec::new(),
        })
    }

    /// Adds `rows`, the groups and the value; or false, with nothing added, where they are not for it.
    fn add(&mut self, rows: &DataChunk) -> Result<bool> {
        let count = rows.len();
        let (value, groups) = rows.columns().split_last().expect("a value");
        if self.table.len() + count > MAX_GROUPS || !codes_of(value, count, &mut self.codes) {
            return Ok(false);
        }
        let groups = DataChunk::from_columns(groups.to_vec(), count);
        let mut found = self.table.find_or_create_joined(&groups)?;
        if found.is_none() {
            found = self.table.find_or_create_learned(&groups)?;
        }
        let ids = match found {
            Some((ids, _)) => ids,
            None => self.look_up(&groups)?,
        };
        for id in self.places.len()..self.table.len() {
            let partition = partition_of_hash(self.table.hashes()[id], PARTITIONS);
            let members = &mut self.groups[partition];
            self.places.push((partition as u8, members.len() as u32));
            members.push(id);
        }
        for (&id, &code) in ids.iter().zip(&self.codes) {
            let (partition, number) = self.places[id];
            self.keys[partition as usize].push(u64::from(number) << VALUE_BITS | code);
        }
        self.count += count;
        if self.count >= self.compact_at {
            let mut seen = Seen::default();
            for keys in &mut self.keys {
                seen.start(keys.len());
                keys.retain(|&key| seen.insert(key));
                if keys.len() < keys.capacity() / 4 {
                    keys.shrink_to(keys.len() * 2);
                }
            }
            self.count = self.keys.iter().map(Vec::len).sum();
            self.compact_at = COMPACT_FROM.max(self.count * 2);
        }
        Ok(true)
    }

    /// The group of each row of `groups`. Rows of a join often come with those of the same build row side by side: then
    /// only the first of rows that are the same is looked up.
    fn look_up(&mut self, groups: &DataChunk) -> Result<Vec<usize>> {
        // whether they do is told by some of them
        let mut some = vec![true; groups.len().min(REPEATED_SAMPLE)];
        for column in groups.columns() {
            keep_repeated(column, &mut some);
        }
        if some.iter().skip(1).filter(|&&same| same).count() < some.len() / 4 {
            return Ok(self.table.find_or_create(groups, &GroupTable::hash(groups)?)?.0);
        }
        let mut same = vec![true; groups.len()];
        for column in groups.columns() {
            keep_repeated(column, &mut same);
        }
        let firsts: Vec<u32> = (0..groups.len() as u32).filter(|&row| !same[row as usize]).collect();
        let mut rows = groups.clone();
        let count = firsts.len();
        rows.slice(&SelectionVector::from_vec(firsts), count);
        let hashes = GroupTable::hash(&rows)?;
        let mut found = self.table.find_or_create(&rows, &hashes)?.0.into_iter();
        let mut id = 0;
        let ids = same.iter().map(|&same| {
            if !same {
                id = found.next().expect("a group for each first row");
            }
            id
        });
        Ok(ids.collect())
    }

    fn bytes(&self) -> usize {
        let keys: usize = self.keys.iter().map(|keys| keys.capacity() * size_of::<u64>()).sum();
        self.table.size_in_bytes() + self.places.len() * (size_of::<(u8, u32)>() + size_of::<usize>()) + keys
    }

    /// Takes what it has now from the limit, or says that there is no room for it.
    fn charge(&mut self, memory: &OperatorMemory) -> bool {
        let bytes = self.bytes();
        if bytes <= self.held {
            return true;
        }
        match memory.try_grow_ahead(bytes - self.held, AHEAD) {
            Some(taken) => {
                self.held += taken;
                true
            }
            None => false,
        }
    }

    /// Its rows, as chunks of the groups and the value of type `ty`, of which it keeps nothing.
    fn give(&mut self, ty: &LogicalType, mut sink: impl FnMut(&DataChunk) -> Result<()>) -> Result<()> {
        for (keys, groups) in self.keys.iter_mut().zip(&self.groups) {
            for keys in std::mem::take(keys).chunks(STANDARD_VECTOR_SIZE) {
                let ids: Vec<usize> = keys.iter().map(|key| groups[(key >> VALUE_BITS) as usize]).collect();
                let mut columns = self.table.gather(&ids).columns().to_vec();
                columns.push(values_of(keys, ty));
                sink(&DataChunk::from_columns(columns, keys.len()))?;
            }
        }
        self.count = 0;
        Ok(())
    }
}

/// Clears the first row of `same`, and those whose value of `column` is not that of the row before; all of them for a type it does not
/// compare.
fn keep_repeated(column: &Vector, same: &mut [bool]) {
    if let Some(first) = same.first_mut() {
        *first = false;
    }
    let format = column.to_unified(same.len());
    let all_valid = format.validity.all_valid();
    macro_rules! compare_by {
        ($value:expr) => {{
            let value = |row: usize| (all_valid || format.validity.is_valid(format.sel.get(row))).then(|| $value(row));
            for (row, same) in same.iter_mut().enumerate().skip(1) {
                *same = *same && value(row) == value(row - 1);
            }
        }};
    }
    macro_rules! compare {
        ($t:ty) => {{
            let data = format.data::<$t>();
            compare_by!(|row: usize| data[format.sel.get(row)])
        }};
    }
    match column.physical_type() {
        PhysicalType::Bool => compare!(bool),
        PhysicalType::Int8 => compare!(i8),
        PhysicalType::Int16 => compare!(i16),
        PhysicalType::Int32 => compare!(i32),
        PhysicalType::Int64 => compare!(i64),
        PhysicalType::Int128 => compare!(i128),
        PhysicalType::UInt8 => compare!(u8),
        PhysicalType::UInt16 => compare!(u16),
        PhysicalType::UInt32 => compare!(u32),
        PhysicalType::UInt64 => compare!(u64),
        PhysicalType::UInt128 => compare!(u128),
        PhysicalType::Varchar => compare_by!(|row: usize| format.str_at(row)),
        _ => same.fill(false),
    }
}

/// The values of `column` in [`VALUE_BITS`], or false where one does not fit.
fn codes_of(column: &Vector, count: usize, codes: &mut Vec<u64>) -> bool {
    let format = column.to_unified(count);
    let all_valid = format.validity.all_valid();
    codes.clear();
    let mut fits = true;
    macro_rules! codes {
        ($t:ty) => {{
            let data = format.data::<$t>();
            codes.extend((0..count).map(|row| {
                let index = format.sel.get(row);
                if !all_valid && !format.validity.is_valid(index) {
                    return 0;
                }
                match i64::try_from(data[index]) {
                    Ok(value) if value > -VALUE_BIAS && value < VALUE_BIAS => (value + VALUE_BIAS) as u64,
                    _ => {
                        fits = false;
                        0
                    }
                }
            }));
        }};
    }
    match column.physical_type() {
        PhysicalType::Int8 => codes!(i8),
        PhysicalType::Int16 => codes!(i16),
        PhysicalType::Int32 => codes!(i32),
        PhysicalType::Int64 => codes!(i64),
        PhysicalType::UInt8 => codes!(u8),
        PhysicalType::UInt16 => codes!(u16),
        PhysicalType::UInt32 => codes!(u32),
        PhysicalType::UInt64 => codes!(u64),
        _ => return false,
    }
    fits
}

/// The values that `keys` have, of type `ty`: the inverse of [`codes_of`].
fn values_of(keys: &[u64], ty: &LogicalType) -> Vector {
    const MASK: u64 = (1 << VALUE_BITS) - 1;
    let mut column = Vector::new(ty.clone(), keys.len().max(1));
    macro_rules! values {
        ($t:ty) => {{
            for (value, key) in column.data_mut::<$t>().iter_mut().zip(keys) {
                // (a NULL's is never read)
                *value = ((key & MASK) as i64 - VALUE_BIAS) as $t;
            }
        }};
    }
    match ty.physical_type() {
        PhysicalType::Int8 => values!(i8),
        PhysicalType::Int16 => values!(i16),
        PhysicalType::Int32 => values!(i32),
        PhysicalType::Int64 => values!(i64),
        PhysicalType::UInt8 => values!(u8),
        PhysicalType::UInt16 => values!(u16),
        PhysicalType::UInt32 => values!(u32),
        PhysicalType::UInt64 => values!(u64),
        other => unreachable!("a distinct count of {other}"),
    }
    for (row, key) in keys.iter().enumerate() {
        if key & MASK == 0 {
            column.validity_mut().set_invalid(row);
        }
    }
    column
}

/// The keys seen so far, in a table of at most half as many as it has room for.
#[derive(Default)]
struct Seen {
    /// a key plus one; 0 where there is none
    slots: Vec<u64>,
    shift: u32,
}

impl Seen {
    /// Forgets all, for up to `keys` keys.
    fn start(&mut self, keys: usize) {
        let size = (keys * 2).next_power_of_two().max(16);
        self.slots.clear();
        self.slots.resize(size, 0);
        self.shift = u64::BITS - size.trailing_zeros();
    }

    /// Whether `key` was not there.
    fn insert(&mut self, key: u64) -> bool {
        let mask = self.slots.len() - 1;
        let mut at = (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> self.shift) as usize;
        loop {
            match self.slots[at & mask] {
                0 => {
                    self.slots[at & mask] = key + 1;
                    return true;
                }
                slot if slot == key + 1 => return false,
                _ => at += 1,
            }
        }
    }
}

impl PhysicalDistinctCounts {
    fn local(&self) -> Result<Local> {
        let (_, groups) = self.values.split_last().expect("a value");
        Ok(Local {
            numbered: Numbered::new(groups.iter().map(|group| group.return_type.clone()).collect())?,
            ordinary: None,
        })
    }

    fn ordinary(&self) -> &Ordinary {
        self.ordinary.get_or_init(|| {
            let column = |(at, expr): (usize, &BoundExpr)| BoundExpr {
                alias: expr.alias.clone(),
                ..BoundExpr::new(BoundExprKind::Reference(at), expr.return_type.clone())
            };
            let columns: Vec<BoundExpr> = self.values.iter().enumerate().map(column).collect();
            let types: Vec<LogicalType> = columns.iter().map(|column| column.return_type.clone()).collect();
            let (value, groups) = columns.split_last().expect("a value");
            let lower = Arc::new(PhysicalAggregate::new(
                types.clone(),
                columns.clone(),
                Vec::new(),
                &[],
                &[],
                vec![Box::new(Given(types))],
            ));
            let aggregates = self.aggregates.iter().map(|aggregate| BoundAggregate {
                children: aggregate.children.iter().map(|_| value.clone()).collect(),
                ..aggregate.clone()
            });
            let upper = PhysicalAggregate::new(
                self.types.clone(),
                groups.to_vec(),
                aggregates.collect(),
                &[],
                &[],
                vec![Box::new(Finished(Arc::clone(&lower)))],
            );
            Ordinary { lower, upper }
        })
    }

    fn is_ordinary(&self) -> bool {
        self.is_ordinary.load(Ordering::Acquire)
    }

    /// Hands the rows of `numbered` to the lower aggregate, by the thread's `state` of it.
    fn hand_over(&self, numbered: &mut Numbered, state: &mut LocalSinkState) -> Result<()> {
        let lower = &self.ordinary().lower;
        let ty = &self.values.last().expect("a value").return_type;
        // what is given goes from the limit first, as the aggregate takes it from there again
        self.memory.release(std::mem::take(&mut numbered.held));
        numbered.give(ty, |rows| lower.sink_local(state, 0, rows))
    }

    /// The thread's rows, those it has and those to come, go to the two aggregates from here on.
    fn make_ordinary(&self, local: &mut Local) -> Result<()> {
        self.is_ordinary.store(true, Ordering::Release);
        let mut state = self.ordinary().lower.local_sink_state();
        self.hand_over(&mut local.numbered, &mut state)?;
        local.numbered = self.local()?.numbered;
        local.ordinary = Some(state);
        Ok(())
    }

    fn add(&self, local: &mut Local, batch: usize, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        let columns = self
            .values
            .iter()
            .map(|value| execute(value, chunk))
            .collect::<Result<Vec<_>>>()?;
        let rows = DataChunk::from_columns(columns, chunk.len());
        if local.ordinary.is_none() {
            if !self.is_ordinary() && local.numbered.add(&rows)? {
                if !local.numbered.charge(&self.memory) {
                    self.make_ordinary(local)?;
                }
                return Ok(());
            }
            self.make_ordinary(local)?;
        }
        let state = local.ordinary.as_mut().expect("set above");
        self.ordinary().lower.sink_local(state, batch, &rows)
    }

    fn combine(&self, local: Local) -> Result<()> {
        match local.ordinary {
            Some(state) => self.ordinary().lower.combine_local(state),
            None => {
                self.numbered.write().push(local.numbered);
                Ok(())
            }
        }
    }

    /// Whether the partitions can be told apart by number, with room for the tables of as many as threads take at once.
    fn fits(&self, numbered: &[Numbered]) -> bool {
        let of_partition = |partition: usize| {
            let keys: usize = numbered.iter().map(|n| n.keys[partition].len()).sum();
            let groups: usize = numbered.iter().map(|n| n.groups[partition].len()).sum();
            (keys, groups)
        };
        let (mut keys, mut groups) = (0, 0);
        for (k, g) in (0..PARTITIONS).map(of_partition) {
            (keys, groups) = (keys.max(k), groups.max(g));
        }
        // of a group with its texts, on average
        let bytes: usize = numbered.iter().map(|n| n.table.size_in_bytes()).sum();
        let group = bytes / numbered.iter().map(|n| n.table.len()).sum::<usize>().max(1);
        let one = (keys * 2).next_power_of_two() * size_of::<u64>() + groups * (group + 4 * size_of::<u64>());
        let threads = temporary::current().threads().clamp(1, PARTITIONS);
        groups < MAX_PARTITION_GROUPS && self.memory.try_grow(one * threads)
    }

    /// Puts out the groups of `partition` with their counts.
    fn count(&self, partition: usize, emit: &mut dyn FnMut(DataChunk) -> Result<()>) -> Result<()> {
        let numbered = self.numbered.read();
        let threads: Vec<&Numbered> = numbered.iter().filter(|n| !n.groups[partition].is_empty()).collect();
        let Some(first) = threads.first() else {
            return Ok(());
        };
        // the groups of several threads get new numbers, one for each group
        let mut together = match threads.len() {
            1 => None,
            _ => Some(GroupTable::new(self.types[..self.values.len() - 1].to_vec())?),
        };
        let mut seen = Seen::default();
        seen.start(threads.iter().map(|n| n.keys[partition].len()).sum());
        let mut counts: Vec<i64> = vec![0; first.groups[partition].len()];
        let mut nulls: Vec<bool> = Vec::new();
        let mut numbers: Vec<usize> = Vec::new();
        for thread in &threads {
            let groups = &thread.groups[partition];
            numbers.clear();
            match &mut together {
                None => numbers.extend(0..groups.len()),
                Some(table) => {
                    for ids in groups.chunks(STANDARD_VECTOR_SIZE) {
                        let hashes: Vec<u64> = ids.iter().map(|&id| thread.table.hashes()[id]).collect();
                        let groups = thread.table.gather(ids);
                        // a group is in the same partition for every thread, however each found it
                        debug_assert_eq!(GroupTable::hash(&groups)?, hashes);
                        numbers.extend(table.find_or_create(&groups, &hashes)?.0);
                    }
                    counts.resize(table.len(), 0);
                }
            }
            nulls.resize(counts.len(), false);
            for &key in &thread.keys[partition] {
                let number = numbers[(key >> VALUE_BITS) as usize];
                let value = key & ((1 << VALUE_BITS) - 1);
                if seen.insert((number as u64) << VALUE_BITS | value) {
                    match value {
                        0 => nulls[number] = true,
                        _ => counts[number] += 1,
                    }
                }
            }
        }
        let mut from = 0;
        let mut put = |groups: DataChunk| {
            let range = from..from + groups.len();
            from = range.end;
            let mut columns = groups.columns().to_vec();
            for aggregate in &self.aggregates {
                // a NULL is a row of its own to `count(*)`
                let rows = aggregate.function.kind == AggregateKind::CountStar;
                let mut column = Vector::new(LogicalType::BIGINT, range.len().max(1));
                let counted = counts[range.clone()].iter().zip(&nulls[range.clone()]);
                for (count, (&values, &null)) in column.data_mut::<i64>().iter_mut().zip(counted) {
                    *count = values + i64::from(rows && null);
                }
                columns.push(column);
            }
            emit(DataChunk::from_columns(columns, range.len()))
        };
        match &together {
            Some(table) => table.scan().try_for_each(&mut put),
            None => first.groups[partition]
                .chunks(STANDARD_VECTOR_SIZE)
                .try_for_each(|ids| put(first.table.gather(ids))),
        }
    }

    /// [`Self::count`]; the last partition to be done lets go of the memory.
    fn count_once(&self, partition: usize, emit: &mut dyn FnMut(DataChunk) -> Result<()>) -> Result<()> {
        self.count(partition, emit)?;
        if self.partitions_left.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.numbered.write().clear();
            self.memory.finish();
        }
        Ok(())
    }
}

/// How far the one thread that reads the groups is.
#[derive(Default)]
struct Reading {
    partition: usize,
    ready: VecDeque<DataChunk>,
}

impl PhysicalOperator for PhysicalDistinctCounts {
    fn name(&self) -> &'static str {
        "HASH_GROUP_BY"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_sink(&self) -> bool {
        true
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let mut lone = self.lone.lock();
        if lone.is_none() {
            *lone = Some(self.local()?);
        }
        self.add(lone.as_mut().expect("set above"), 0, chunk)
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        // (a failure is told with the first rows, as there is no other way from here)
        Box::new(self.local())
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        let local = local.downcast_mut::<Result<Local>>().expect("distinct count state");
        match local {
            Ok(local) => self.add(local, batch, chunk),
            Err(error) => Err(error.clone()),
        }
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        self.combine((*local.downcast::<Result<Local>>().expect("distinct count state"))?)
    }
    fn finalize(&self) -> Result<()> {
        if let Some(lone) = self.lone.lock().take() {
            self.combine(lone)?;
        }
        let mut numbered = self.numbered.write();
        if !self.is_ordinary() && self.fits(&numbered) {
            return Ok(());
        }
        // what other threads were done with before one found that the rows are not for this operator
        self.is_ordinary.store(true, Ordering::Release);
        let ordinary = self.ordinary();
        let mut state = ordinary.lower.local_sink_state();
        for mut numbered in numbered.drain(..) {
            self.hand_over(&mut numbered, &mut state)?;
        }
        ordinary.lower.combine_local(state)?;
        self.memory.finish();
        ordinary.lower.finalize()?;
        let threads = temporary::current().threads();
        profiler::with_profiler(None, || execute_plan_with(&ordinary.upper, threads))
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        match self.is_ordinary() {
            true => self.ordinary().upper.source_state(),
            false => Box::new(Reading::default()),
        }
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        if self.is_ordinary() {
            return self.ordinary().upper.parallel_source();
        }
        let keys: usize = self.numbered.read().iter().map(|n| n.count).sum();
        (keys >= PARALLEL_KEYS).then(|| (Box::new(()) as SharedSourceState, PARTITIONS))
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        match self.is_ordinary() {
            true => self.ordinary().upper.parallel_chunks(state, index, emit),
            false => self.count_once(index, emit),
        }
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        // (a state from before the rows came is not one of the aggregate's)
        if self.is_ordinary() {
            if state.is::<Reading>() {
                *state = self.ordinary().upper.source_state();
            }
            return self.ordinary().upper.get_data(state);
        }
        let reading = state.downcast_mut::<Reading>().expect("distinct count scan state");
        while reading.ready.is_empty() && reading.partition < PARTITIONS {
            let partition = reading.partition;
            reading.partition += 1;
            self.count_once(partition, &mut |chunk| {
                reading.ready.push_back(chunk);
                Ok(())
            })?;
        }
        Ok(reading.ready.pop_front())
    }
}

/// What stands for the input of an aggregate that is given its rows: it only tells their types.
#[derive(Debug)]
struct Given(Vec<LogicalType>);

impl PhysicalOperator for Given {
    fn name(&self) -> &'static str {
        "DISTINCT_COUNT_ROWS"
    }
    fn types(&self) -> &[LogicalType] {
        &self.0
    }
}

/// The groups of an aggregate that is done, as the source of another.
#[derive(Debug)]
struct Finished(Arc<PhysicalAggregate>);

impl PhysicalOperator for Finished {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn types(&self) -> &[LogicalType] {
        self.0.types()
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        self.0.source_state()
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        self.0.parallel_source()
    }
    fn source_threads(&self, state: &SharedSourceState, threads: usize) -> usize {
        self.0.source_threads(state, threads)
    }
    fn parallel_chunk(&self, state: &SharedSourceState, index: usize) -> Result<Option<DataChunk>> {
        self.0.parallel_chunk(state, index)
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        self.0.parallel_chunks(state, index, emit)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        self.0.get_data(state)
    }
}
