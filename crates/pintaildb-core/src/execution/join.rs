// Ported from cpp-baseline/src/execution/operator/join/{physical_cross_product,physical_hash_join,
// physical_blockwise_nl_join,physical_nested_loop_join,physical_piecewise_merge_join,
// physical_iejoin,physical_range_join,physical_comparison_join}.cpp and
// cpp-baseline/src/execution/physical_plan/plan_comparison_join.cpp @ rust-port-baseline
//
//! Joins. The right child is the build side: it is gathered first (sink), and then the left
//! child's chunks stream through the join (operator). RIGHT and FULL joins emit the build rows
//! nothing matched once the left child is done (source).
//!
//! Execution is in memory. Threads can sink the build side at once, each keeping its chunks and
//! their keys until it is done. The keys go into partitions by their hash, and threads look up
//! the keys of each partition in a table of its own once all of them are there
//! (`JoinHashTable::Finalize` over radix partitions). Then threads probe the finished build side
//! at once: it no longer changes, apart from the flags of the build rows that found a match,
//! which are atomic.
//!
//! A hash join past `memory_limit` spills (`JoinHashTable` with external partitions): the largest
//! partitions of the build side go to temporary files, and so do their rows that come later. A
//! probe row whose key is in a spilled partition goes to a file of its partition too. Once the
//! probe is done, the join is a source: each spilled partition is read back and joined on its own,
//! the same way, with the build rows nothing matched for RIGHT and FULL joins. The rows of spilled
//! partitions come after the others, and a spilled partition is joined in memory whatever its size.
//! The build side is looked up by the sort key of its join keys, like grouping; `JoinHashTable`
//! over the row format replaces that when performance gets its turn (Phase 13).
//!
//! The joins on comparisons that are not equalities run the same way, with what finds the build
//! rows of a probe row in place of the hash table. `PhysicalPiecewiseMergeJoin` sorts the build
//! side by its first comparison, so the rows a probe row matches are a run of them that a binary
//! search finds. `PhysicalIEJoin` does that for two comparisons: the runs of the first one are
//! cut into nodes of a merge sort tree whose nodes are sorted by the second one, where binary
//! searches find the rows that match both. `PhysicalNestedLoopJoin` checks every pair, as
//! `PhysicalBlockwiseNLJoin` does. The comparisons the lookups do not cover are checked on the
//! pairs, with the rest of the predicate. C++ merges sorted runs of both sides instead of looking
//! up each probe row, so rows come out in another order.

use super::expression_executor::{MULTIPLE_ROWS, execute, select};
use super::in_list::{KeyLookup, has_bit};
use super::physical::{
    ExternalInput, LocalSinkState, OperatorResult, OperatorState, PhysicalOperator, SourceState, check_buffered,
    check_buffered_rows, parallel_expression,
};
use super::temporary::{Buffered, Held, OperatorMemory, PartitionedSpill, SpillFile, current, estimated_bytes};
use crate::optimizer::range_joins::{range_order, reorder_conditions};
use crate::planner::expression::{BoundExpr, BoundExprKind};
use crate::planner::logical::{JoinAlgorithm, JoinCondition};
use crate::storage::log_writer::can_serialize;
use hashbrown::HashSet;
use parking_lot::{Condvar, Mutex};
use pintaildb_common::alloc::{grow_list, room_apart};
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{KeyHasher, RowKey, create_row_keys};
use pintaildb_common::sync::SleepingMutex;
use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType, StringT};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, DictionaryHashes, SelectionVector, StringCopy, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::ComparisonOp;
use pintaildb_parser::ast::JoinType;
use std::cell::Cell;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// A chunk without rows, for when an operator has nothing to output this time.
fn empty_chunk() -> DataChunk {
    DataChunk::from_columns(Vec::new(), 0)
}

/// `PhysicalCrossProduct`.
#[derive(Debug)]
pub struct PhysicalCrossProduct {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    right: Mutex<ColumnDataCollection>,
    /// the right rows once all of them are there, for the threads to read without a lock
    finished: OnceLock<ColumnDataCollection>,
    /// what the right rows take of the memory limit
    buffered: Buffered,
}

/// `CrossProductExecutor`: walks one chunk row by row against the whole of the other one.
#[derive(Default)]
struct CrossProductState {
    /// the current chunk of the right side, and the next one
    current: Option<usize>,
    next: usize,
    position: usize,
    /// walk the input against the right chunk, not the other way around
    scan_input: bool,
}

impl PhysicalCrossProduct {
    pub fn new(types: Vec<LogicalType>, children: Vec<Box<dyn PhysicalOperator>>) -> Self {
        let right = ColumnDataCollection::new(children[1].types().to_vec());
        Self {
            types,
            children,
            right: Mutex::new(right),
            finished: OnceLock::new(),
            buffered: Buffered::new(MemoryTag::ColumnData),
        }
    }

    fn right_rows(&self) -> &ColumnDataCollection {
        self.finished
            .get()
            .expect("the right side of a cross product is done before its left side runs")
    }
}

impl PhysicalOperator for PhysicalCrossProduct {
    fn caches_output(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "CROSS_PRODUCT"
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
    fn sink_child(&self) -> usize {
        1
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        self.buffered.add_chunk(chunk);
        let mut right = self.right.lock();
        right.append(chunk);
        check_buffered(&right)
    }
    fn finalize(&self) -> Result<()> {
        let mut right = self.right.lock();
        let types = right.types().to_vec();
        let rows = std::mem::replace(&mut *right, ColumnDataCollection::new(types));
        self.finished.set(rows).expect("the right side is done once");
        Ok(())
    }
    /// Each thread walks its own chunks against the right rows.
    fn parallel_operator(&self) -> bool {
        true
    }
    fn operator_state(&self) -> OperatorState {
        Box::new(CrossProductState::default())
    }
    /// Without right rows nothing comes out, whatever the input (`CrossProductExecutor::Execute` returns
    /// `FINISHED` on an empty RHS), so the input stops: a source without end is not read to its end.
    fn is_finished(&self) -> bool {
        self.right_rows().is_empty()
    }
    fn execute_stateful(&self, input: &DataChunk, state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let state = state.downcast_mut::<CrossProductState>().expect("cross product state");
        let right = self.right_rows();
        // NextValue
        state.position += 1;
        let size = match state.current {
            Some(_) if state.scan_input => input.len(),
            Some(current) => right.chunk(current).len(),
            None => 0,
        };
        if state.position >= size {
            if state.next >= right.chunk_count() {
                *state = CrossProductState::default();
                return Ok((empty_chunk(), OperatorResult::NeedMoreInput));
            }
            state.current = Some(state.next);
            state.next += 1;
            state.position = 0;
            // the larger chunk is the one output whole, for larger output chunks
            state.scan_input = input.len() < right.chunk(state.next - 1).len();
        }
        let right_chunk = right.chunk(state.current.expect("just set"));
        let constants = |chunk: &DataChunk| -> Vec<Vector> {
            (0..chunk.column_count())
                .map(|column| chunk.columns()[column].constant_row(state.position))
                .collect()
        };
        let (mut columns, right_columns, count) = if state.scan_input {
            (constants(input), right_chunk.columns().to_vec(), right_chunk.len())
        } else {
            (input.columns().to_vec(), constants(right_chunk), input.len())
        };
        columns.extend(right_columns);
        Ok((DataChunk::from_columns(columns, count), OperatorResult::HaveMoreOutput))
    }
}

/// `PhysicalHashJoin` with join keys, and `PhysicalBlockwiseNLJoin` without: every pair of a
/// left row and the build rows with its keys (all of them, without keys) is checked against the
/// predicate.
#[derive(Debug)]
pub struct PhysicalJoin {
    pub types: Vec<LogicalType>,
    pub join_type: JoinType,
    pub conditions: Vec<JoinCondition>,
    pub predicate: Option<BoundExpr>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub build: SleepingMutex<JoinBuild>,
    /// the build side once all of it is there, until nothing reads it any more ([`Self::let_go`])
    finished: Mutex<Option<Arc<FinishedBuild>>>,
    /// what the spilled partitions need to know of the whole build side
    facts: OnceLock<BuildFacts>,
    /// SINGLE: a left row with two matches fails, instead of taking the first one
    pub error_on_multiple_rows: bool,
    /// where the partitions of a hash join past the memory limit go
    spill: Option<JoinSpill>,
    /// what the build side holds of the limit, among the operators that run at once: past its part of it only
    /// while it cannot spill
    memory: OperatorMemory,
    /// the comparisons a range join looks the build rows up by: one for a piecewise merge join,
    /// two for an IE join
    range: Vec<JoinCondition>,
    /// the bounds of the build keys that the inequalities give the scans of the probe side, with the key each is of
    bounds: Vec<(BoundExpr, std::sync::Arc<super::join_filter::TopNFilter>)>,
    /// the name of the operator, if it is not a hash join or a blockwise nested loop join
    operator_name: Option<&'static str>,
    /// the logger of the statement, which a hash join tells whether it spilled
    logger: Option<Arc<crate::logging::LogTarget>>,
    /// the build columns that neither the operator above nor the predicate reads
    /// ([`PhysicalOperator::set_columns_read`])
    unread: Vec<bool>,
    /// how many rows there are, about, for each build row by which the operator above finds its groups
    /// ([`PhysicalOperator::set_groups_joined`]); 0 where it finds none that way
    group_repeats: u64,
}

/// How many positions of the sorted build side a leaf of [`SecondIndex`] has.
const RANGE_BLOCK: usize = 64;

/// How many nodes of one level of [`SecondIndex`] a node of the next one spans.
const RANGE_FANOUT: usize = 4;

/// What a range join looks the build rows up by: the build rows without a NULL key, sorted by
/// the key of the first comparison (`PhysicalRangeJoin::GlobalSortedTable`). Keys are words that
/// order as the keys do ([`RangeWords`]), so lookups compare integers.
#[derive(Debug)]
struct RangeIndex {
    /// the build row at each position
    rows: Vec<u32>,
    /// the key of the first comparison at each position, ascending
    first: Vec<u64>,
    /// IE join: the second comparison
    second: Option<SecondIndex>,
    /// how the keys of each comparison become words
    words: Vec<RangeWords>,
}

/// How the keys of a comparison of a range join become words that order as they do.
#[derive(Debug)]
pub(super) enum RangeWords {
    /// integers of one physical type on both sides ([`direct_words`]): the value, with the sign bit flipped if signed
    Direct,
    /// any other keys: twice the rank of the key among the distinct sort keys of the build side,
    /// plus one; a probe key between two build keys gets the even word between theirs
    Ranks(Vec<RowKey>),
}

/// The keys of the second comparison of an IE join, at each position, in a merge sort tree: in
/// level `k`, each node of `RANGE_BLOCK * RANGE_FANOUT^k` positions sorted by their key, with
/// the keys beside the positions so that a search reads them in a row.
#[derive(Debug)]
struct SecondIndex {
    /// the key at each position
    keys: Vec<u64>,
    /// per level, the keys and positions of its nodes
    levels: Vec<(Vec<u64>, Vec<u32>)>,
}

/// Whether `left op right`.
fn compare_words(op: ComparisonOp, left: u64, right: u64) -> bool {
    match op {
        ComparisonOp::LessThan => left < right,
        ComparisonOp::LessThanOrEqual => left <= right,
        ComparisonOp::GreaterThan => left > right,
        ComparisonOp::GreaterThanOrEqual => left >= right,
        _ => unreachable!("range joins look up ranges"),
    }
}

/// The positions of `keys`, ascending, with `left op key`: a suffix for `<` and `<=`, a prefix
/// for `>` and `>=`.
fn matching_run(keys: &[u64], op: ComparisonOp, left: u64) -> std::ops::Range<usize> {
    match op {
        ComparisonOp::LessThan => keys.partition_point(|&k| k <= left)..keys.len(),
        ComparisonOp::LessThanOrEqual => keys.partition_point(|&k| k < left)..keys.len(),
        ComparisonOp::GreaterThan => 0..keys.partition_point(|&k| k < left),
        ComparisonOp::GreaterThanOrEqual => 0..keys.partition_point(|&k| k <= left),
        _ => unreachable!("range joins look up ranges"),
    }
}

impl SecondIndex {
    fn new(keys: Vec<u64>) -> Self {
        let count = keys.len();
        let mut pairs: Vec<(u64, u32)> = keys.iter().enumerate().map(|(p, &k)| (k, p as u32)).collect();
        let mut levels = Vec::new();
        let mut size = RANGE_BLOCK;
        loop {
            // a stable sort merges the sorted nodes of the level below, keeping equal keys in position order
            for node in pairs.chunks_mut(size) {
                node.sort_by_key(|pair| pair.0);
            }
            levels.push(pairs.iter().copied().unzip());
            if size >= count {
                break;
            }
            size *= RANGE_FANOUT;
        }
        Self { keys, levels }
    }

    /// Adds the positions in `range` whose keys `k` have `left op k` to `out`.
    fn find(&self, range: std::ops::Range<usize>, op: ComparisonOp, left: u64, out: &mut Vec<u32>) {
        let (mut position, end) = (range.start, range.end);
        while position < end {
            if position % RANGE_BLOCK != 0 || position + RANGE_BLOCK > end {
                let stop = end.min((position / RANGE_BLOCK + 1) * RANGE_BLOCK);
                for (p, &key) in self.keys[position..stop].iter().enumerate() {
                    if compare_words(op, left, key) {
                        out.push((position + p) as u32);
                    }
                }
                position = stop;
                continue;
            }
            let mut level = 0;
            let mut size = RANGE_BLOCK;
            while level + 1 < self.levels.len()
                && position % (size * RANGE_FANOUT) == 0
                && position + size * RANGE_FANOUT <= end
            {
                level += 1;
                size *= RANGE_FANOUT;
            }
            let (keys, positions) = &self.levels[level];
            let run = matching_run(&keys[position..position + size], op, left);
            out.extend_from_slice(&positions[position + run.start..position + run.end]);
            position += size;
        }
    }
}

/// Whether keys of these types are [`RangeWords::Direct`]: integers of one physical type that order by their value,
/// which a TIMETZ does not (`dtime_tz_t::sort_key`).
pub(super) fn direct_words(left: &LogicalType, right: &LogicalType) -> bool {
    let physical = left.physical_type();
    physical == right.physical_type()
        && word_type(physical)
        && [left, right].iter().all(|ty| ty.id() != LogicalTypeId::TimeTz)
}

/// The words of the keys of `vector`, as `words` makes them ([`RangeWords`]), `None` for a NULL.
pub(super) fn key_words(vector: &Vector, count: usize, words: &RangeWords) -> Result<Vec<Option<u64>>> {
    match words {
        RangeWords::Direct => Ok(ordered_words_of(vector, count)),
        RangeWords::Ranks(distinct) => {
            let unified = vector.to_unified(count);
            let row_keys = create_row_keys(&[vector], count)?;
            Ok(row_keys
                .into_iter()
                .enumerate()
                .map(|(row, key)| unified.is_valid(row).then(|| rank_word(distinct, key.as_bytes())))
                .collect())
        }
    }
}

/// The word of the sort key `key` among the `distinct` keys of a build side, ascending: twice its rank plus one if it
/// is one of them, else twice the rank of the first that is greater.
pub(super) fn rank_word(distinct: &[RowKey], key: &[u8]) -> u64 {
    match distinct.binary_search_by(|d| d.as_bytes().cmp(key)) {
        Ok(rank) => 2 * rank as u64 + 1,
        Err(rank) => 2 * rank as u64,
    }
}

/// The value of each row of an integer `vector` as a word that orders as the values do, or `None` for a NULL.
pub(super) fn ordered_words_of(vector: &Vector, count: usize) -> Vec<Option<u64>> {
    let format = vector.to_unified(count);
    macro_rules! words {
        ($t:ty, $flip:expr) => {{
            let data = format.data::<$t>();
            (0..count)
                .map(|row| {
                    let index = format.sel.get(row);
                    format.validity.is_valid(index).then(|| (data[index] as u64) ^ $flip)
                })
                .collect()
        }};
    }
    const SIGN: u64 = 1 << 63;
    match vector.physical_type() {
        PhysicalType::Bool => words!(bool, 0),
        PhysicalType::Int8 => words!(i8, SIGN),
        PhysicalType::Int16 => words!(i16, SIGN),
        PhysicalType::Int32 => words!(i32, SIGN),
        PhysicalType::Int64 => words!(i64, SIGN),
        PhysicalType::UInt8 => words!(u8, 0),
        PhysicalType::UInt16 => words!(u16, 0),
        PhysicalType::UInt32 => words!(u32, 0),
        PhysicalType::UInt64 => words!(u64, 0),
        other => unreachable!("{other} keys are not words"),
    }
}

/// The temporary files of a hash join past the memory limit.
#[derive(Debug)]
struct JoinSpill {
    build: PartitionedSpill,
    probe: PartitionedSpill,
    /// the build rows of each spilled partition, once the build side is done
    build_files: Mutex<Vec<Option<SpillFile>>>,
    /// how many spilled partitions threads read back or have in memory now ([`Loading`])
    loading: Mutex<usize>,
    /// one of them is gone, with its memory
    unloaded: Condvar,
}

/// What of the memory limit a partition that is read back takes beside others, in times of what its rows and keys
/// count: while its table is made, the chunks it came in, its keys, its columns and the table are there together, and
/// malloc keeps some of what is freed. With 1, 16 threads that joined partitions of 114 MB at a limit of 2 GB took
/// 3.3 GB; with 2, and columns and tables that go back to the system ([`room_apart`]), 2.4 GB, in the same time.
const LOADING_SHARE: usize = 2;

/// The longest a thread waits for others to be done with their partitions before it reads its own regardless.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

thread_local! {
    /// how many partitions this thread has in memory: one that has one does not wait for others, who may wait for it
    static OWN_PARTITIONS: Cell<usize> = const { Cell::new(0) };
}

/// What the rows and keys of the partition in `file` count at most ([`PhysicalJoin::load_partition`]).
fn loading_bytes(file: &SpillFile) -> usize {
    file.position() as usize + file.chunk_count() * STANDARD_VECTOR_SIZE * BYTES_PER_KEY
}

/// A spilled partition that this thread reads back or has in memory, counted in its [`JoinSpill`] until it is dropped,
/// after what the partition holds.
struct Loading<'a>(&'a JoinSpill);

impl<'a> Loading<'a> {
    /// Takes memory from the pool for a partition whose rows and keys count `bytes`: [`LOADING_SHARE`] times that beside
    /// partitions of other threads, now or when some of them are done; without others `bytes`, so that a lone partition
    /// leaves the rest to the operators after the join. If there is no room for that either, or after
    /// [`LONGEST_WAIT`], it goes on with nothing taken: the partition takes what it needs as its rows come, and is
    /// split when that does not fit.
    fn start(spill: &'a JoinSpill, memory: &mut Held, bytes: usize) -> Result<Self> {
        let has_own = OWN_PARTITIONS.get() > 0;
        let start = Instant::now();
        let mut loading = spill.loading.lock();
        loop {
            let alone = has_own || *loading == 0;
            let share = if alone { 1 } else { LOADING_SHARE };
            if memory.try_grow(bytes * share) || alone || start.elapsed() >= LONGEST_WAIT {
                break;
            }
            pintaildb_common::interrupt::check()?;
            // (other queries give memory back too, which nobody tells)
            spill.unloaded.wait_for(&mut loading, Duration::from_millis(10));
        }
        *loading += 1;
        OWN_PARTITIONS.set(OWN_PARTITIONS.get() + 1);
        Ok(Self(spill))
    }
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        *self.0.loading.lock() -= 1;
        OWN_PARTITIONS.set(OWN_PARTITIONS.get() - 1);
        self.0.unloaded.notify_all();
    }
}

/// A build side has at least this many rows in memory before it spills.
const MIN_SPILL_ROWS: usize = 16 * STANDARD_VECTOR_SIZE;

/// Roughly what a build row takes besides its values: its key and its hash, its place in a chain, and its two slots
/// in the table of its partition.
const BYTES_PER_KEY: usize = 64;

/// A thread of the build side adds its rows once it has this many chunks, so that what threads
/// hold apart stays small next to the memory limit.
const LOCAL_BUILD_CHUNKS: usize = 64;

/// The most rows of a block of the rows a thread sinks into the build side ([`BuildBlock`]).
const BUILD_BLOCK_ROWS: usize = 32 * STANDARD_VECTOR_SIZE;

/// How many partitions the keys of the build side go into.
const PARTITIONS: usize = 64;

/// How many times a spilled partition whose build rows don't fit in the pool is split again, each time into
/// [`PARTITIONS`] parts by the next bits of its keys' hash (C++ repartitions with more radix bits). Past that the join
/// fails with the out-of-memory error: the rows of one key don't fit.
const MAX_SPLITS: u32 = 4;

/// With forced spilling (`debug_force_external`), a spilled partition whose build rows pass this is split as if the
/// pool had no room for it, so that splitting runs in tests (below [`MAX_SPLITS`]).
const FORCED_SPLIT_BYTES: usize = 256 << 10;

/// How many build rows a morsel of the rows nothing matched looks at.
const UNMATCHED_MORSEL_ROWS: usize = 4 * STANDARD_VECTOR_SIZE;

/// How many build rows it takes to put them together and look up their keys on more than one thread.
const MIN_PARALLEL_BUILD_ROWS: usize = 16_384;

/// From how many build rows a join that spilled gives freed memory back to the system
/// ([`pintaildb_common::alloc::give_back_freed`]): before its tables are made, and once the probe is over
/// and they go. With fewer it frees too little for the time that takes.
const GIVE_BACK_ROWS: usize = 1_000_000;

/// A key of a hash join. A single integer key column (not `IS NOT DISTINCT FROM`, so never NULL) is its value as
/// a word, which hashes and compares at once, and two such columns are a pair of words; a single VARCHAR key column is the bytes of its string; other keys are
/// the bytes of [`create_row_keys`]. All keys of a join are of one kind, the one [`key_kind`] picks from the
/// conditions.
#[derive(Debug, Clone, PartialEq, Eq)]
enum JoinKey {
    Word(u64),
    Pair(u64, u64),
    /// a [`KeyKind::Packed`] key of more than 128 bits, or a string of 8 to 31 bytes ([`pack_string`])
    Quad([u64; 4]),
    Row(RowKey),
}

/// Keys of a join in a list, each of [`JoinKey::Word`]s and [`JoinKey::Pair`]s as its words only (8 and 16 bytes a
/// key, not the 32 of a [`JoinKey`]), as C++ keeps a key in the row by its type. A list starts as one of words and
/// takes the form of the first key of another kind; a VARCHAR key is a word or a row by its length, so a list that
/// has both holds [`JoinKey`]s.
#[derive(Debug)]
enum KeyList {
    Words(Vec<u64>),
    Pairs(Vec<(u64, u64)>),
    Quads(Vec<[u64; 4]>),
    Keys(Vec<JoinKey>),
}

/// The room for `len` items of `size` bytes: [`room_apart`] with `apart`.
fn room(len: usize, size: usize, apart: bool) -> usize {
    if apart { room_apart(len, size) } else { len }
}

/// Pushes `item` to `list`, which past a megabyte grows by moving its pages rather than copying them
/// ([`grow_list`]): the keys of a large build side would be copied each time their list doubled.
#[inline]
fn push_grown<T>(list: &mut Vec<T>, item: T) {
    if list.len() == list.capacity() {
        grow_list(list, list.len() + 1);
    }
    list.push(item);
}

impl Default for KeyList {
    fn default() -> Self {
        Self::Words(Vec::new())
    }
}

impl KeyList {
    fn len(&self) -> usize {
        match self {
            Self::Words(words) => words.len(),
            Self::Pairs(pairs) => pairs.len(),
            Self::Quads(quads) => quads.len(),
            Self::Keys(keys) => keys.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn reserve(&mut self, additional: usize) {
        match self {
            Self::Words(words) => grow_list(words, words.len() + additional),
            Self::Pairs(pairs) => grow_list(pairs, pairs.len() + additional),
            Self::Quads(quads) => grow_list(quads, quads.len() + additional),
            Self::Keys(keys) => grow_list(keys, keys.len() + additional),
        }
    }

    /// Lets go of the room of keys that did not come, when it is more than the keys.
    fn shrink(&mut self) {
        macro_rules! shrink {
            ($list:expr) => {
                if $list.len() * 2 < $list.capacity() {
                    $list.shrink_to_fit();
                }
            };
        }
        match self {
            Self::Words(words) => shrink!(words),
            Self::Pairs(pairs) => shrink!(pairs),
            Self::Quads(quads) => shrink!(quads),
            Self::Keys(keys) => shrink!(keys),
        }
    }

    /// Always inlined: the key of each build row goes through here, and one handed over in memory is read back in other
    /// pieces than it was written in, which can take longer than all the rest.
    #[inline(always)]
    fn push(&mut self, key: JoinKey) {
        match (&mut *self, key) {
            (Self::Words(words), JoinKey::Word(word)) => push_grown(words, word),
            (Self::Pairs(pairs), JoinKey::Pair(first, second)) => push_grown(pairs, (first, second)),
            (Self::Quads(quads), JoinKey::Quad(words)) => push_grown(quads, words),
            (Self::Keys(keys), key) => push_grown(keys, key),
            (list, key) => list.push_other(key),
        }
    }

    /// [`Self::push`] of a key of another kind than those the list is of.
    #[cold]
    #[inline(never)]
    fn push_other(&mut self, key: JoinKey) {
        *self = self.take_as(&key);
        self.push(key);
    }

    /// The keys, in the form that holds `key` too: of its kind when there are none yet, with the room they had.
    fn take_as(&mut self, key: &JoinKey) -> Self {
        let room = match self {
            Self::Words(words) => words.capacity(),
            Self::Pairs(pairs) => pairs.capacity(),
            Self::Quads(quads) => quads.capacity(),
            Self::Keys(keys) => keys.capacity(),
        };
        if self.is_empty() {
            return match key {
                JoinKey::Word(_) => Self::Words(Vec::with_capacity(room)),
                JoinKey::Pair(..) => Self::Pairs(Vec::with_capacity(room)),
                JoinKey::Quad(_) => Self::Quads(Vec::with_capacity(room)),
                JoinKey::Row(_) => Self::Keys(Vec::with_capacity(room)),
            };
        }
        let mut keys = Vec::with_capacity(room.max(self.len() + 1));
        keys.extend(std::mem::take(self));
        Self::Keys(keys)
    }

    /// Whether the key at `index` is `key`.
    #[inline]
    fn is_at(&self, index: usize, key: &JoinKey) -> bool {
        match (self, key) {
            (Self::Words(words), JoinKey::Word(word)) => words[index] == *word,
            (Self::Pairs(pairs), JoinKey::Pair(first, second)) => pairs[index] == (*first, *second),
            (Self::Quads(quads), JoinKey::Quad(words)) => quads[index] == *words,
            (Self::Keys(keys), key) => keys[index] == *key,
            _ => false,
        }
    }

    /// The keys, when all are [`JoinKey::Word`]s.
    fn words(&self) -> Option<&[u64]> {
        match self {
            Self::Words(words) => Some(words),
            _ => None,
        }
    }

    /// Asks for the key at `index`.
    #[inline]
    fn prefetch(&self, index: usize) {
        match self {
            Self::Words(words) => super::prefetch(&words[index]),
            Self::Pairs(pairs) => super::prefetch(&pairs[index]),
            Self::Quads(quads) => super::prefetch(&quads[index]),
            Self::Keys(keys) => super::prefetch(&keys[index]),
        }
    }
}

impl IntoIterator for KeyList {
    type Item = JoinKey;
    type IntoIter = KeyListIter;

    fn into_iter(self) -> KeyListIter {
        match self {
            Self::Words(words) => KeyListIter::Words(words.into_iter()),
            Self::Pairs(pairs) => KeyListIter::Pairs(pairs.into_iter()),
            Self::Quads(quads) => KeyListIter::Quads(quads.into_iter()),
            Self::Keys(keys) => KeyListIter::Keys(keys.into_iter()),
        }
    }
}

/// The keys of a [`KeyList`], as [`JoinKey`]s.
enum KeyListIter {
    Words(std::vec::IntoIter<u64>),
    Pairs(std::vec::IntoIter<(u64, u64)>),
    Quads(std::vec::IntoIter<[u64; 4]>),
    Keys(std::vec::IntoIter<JoinKey>),
}

impl Iterator for KeyListIter {
    type Item = JoinKey;

    #[inline]
    fn next(&mut self) -> Option<JoinKey> {
        match self {
            Self::Words(words) => words.next().map(JoinKey::Word),
            Self::Pairs(pairs) => pairs.next().map(|(first, second)| JoinKey::Pair(first, second)),
            Self::Quads(quads) => quads.next().map(JoinKey::Quad),
            Self::Keys(keys) => keys.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Words(words) => words.size_hint(),
            Self::Pairs(pairs) => pairs.size_hint(),
            Self::Quads(quads) => quads.size_hint(),
            Self::Keys(keys) => keys.size_hint(),
        }
    }
}

/// Keys of build rows, their hashes and their rows, in the order they came in. The hash is taken once, when the key
/// is made, for the partition; the partition's table takes it from here.
#[derive(Debug, Default)]
struct KeyRows {
    keys: KeyList,
    hashes: Vec<u64>,
    rows: Vec<u32>,
}

impl KeyRows {
    fn len(&self) -> usize {
        self.rows.len()
    }

    fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    #[inline(always)]
    fn push(&mut self, key: JoinKey, hash: u64, row: u32) {
        self.keys.push(key);
        push_grown(&mut self.hashes, hash);
        push_grown(&mut self.rows, row);
    }

    fn reserve(&mut self, additional: usize) {
        self.keys.reserve(additional);
        let len = self.rows.len();
        grow_list(&mut self.hashes, len + additional);
        grow_list(&mut self.rows, len + additional);
    }

    fn into_iter(self) -> impl Iterator<Item = (JoinKey, u64, u32)> {
        self.keys
            .into_iter()
            .zip(self.hashes)
            .zip(self.rows)
            .map(|((key, hash), row)| (key, hash, row))
    }
}

/// What the keys of a join's equality conditions are made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    /// [`JoinKey::Word`]s: one equality, not null-safe, on both sides of the same type, whose values are integers of
    /// at most 64 bits that are equal only when their bits are (not TIMETZ, which compares by instant, and not
    /// floats, whose -0.0 and NaNs are not)
    Word,
    /// [`JoinKey::Pair`]s: two equalities that would each be [`KeyKind::Word`]
    Pair,
    /// [`JoinKey::Pair`]s, or past 128 bits [`JoinKey::Quad`]s, of the values of the conditions packed into their bits
    /// ([`packed_keys_of`]): equalities on integers of the same type on both sides, as for [`KeyKind::Word`], null-safe
    /// ones too, whose bits (each type's width, and one for whether a null-safe one is NULL) are at most 256, where
    /// [`KeyKind::Word`] and [`KeyKind::Pair`] are not
    Packed,
    /// the bytes of the strings, as [`JoinKey::Word`]s, [`JoinKey::Quad`]s or [`JoinKey::Row`]s by their length
    /// ([`string_keys_of`]): one equality, not null-safe, of VARCHARs on both sides
    String,
    /// [`JoinKey::Row`]s of [`create_row_keys`]
    Row,
}

fn key_kind(conditions: &[JoinCondition]) -> KeyKind {
    if let [first, second] = conditions
        && word_condition(first)
        && word_condition(second)
    {
        return KeyKind::Pair;
    }
    let packed = |conditions: &[JoinCondition]| {
        conditions.iter().all(packed_condition)
            && conditions.iter().map(packed_bits).sum::<u32>() <= 256
            && !conditions.is_empty()
    };
    let [condition] = conditions else {
        return if packed(conditions) {
            KeyKind::Packed
        } else {
            KeyKind::Row
        };
    };
    let ty = &condition.left.return_type;
    if condition.null_safe() && packed(conditions) {
        KeyKind::Packed
    } else if condition.null_safe() || *ty != condition.right.return_type {
        KeyKind::Row
    } else if word_condition(condition) {
        KeyKind::Word
    } else if ty.id() == LogicalTypeId::Varchar {
        KeyKind::String
    } else {
        KeyKind::Row
    }
}

/// An equality whose keys can be words: not null-safe, of one integer type on both sides.
fn word_condition(condition: &JoinCondition) -> bool {
    let ty = &condition.left.return_type;
    !condition.null_safe()
        && *ty == condition.right.return_type
        && ty.id() != LogicalTypeId::TimeTz
        && word_type(ty.physical_type())
}

/// An equality, null-safe or not, whose keys can be packed ([`KeyKind::Packed`]): of one integer type on both sides.
fn packed_condition(condition: &JoinCondition) -> bool {
    let ty = &condition.left.return_type;
    *ty == condition.right.return_type && ty.id() != LogicalTypeId::TimeTz && word_type(ty.physical_type())
}

/// The bits of a [`packed_condition`] in a packed key: its type's, and one for NULL if it is null-safe.
fn packed_bits(condition: &JoinCondition) -> u32 {
    let value = match condition.left.return_type.physical_type() {
        PhysicalType::Bool => 1,
        PhysicalType::Int8 | PhysicalType::UInt8 => 8,
        PhysicalType::Int16 | PhysicalType::UInt16 => 16,
        PhysicalType::Int32 | PhysicalType::UInt32 => 32,
        _ => 64,
    };
    value + u32::from(condition.null_safe())
}

/// The [`KeyKind::Packed`] key of each row of `vectors`, the values of `conditions`: each value in its bits after
/// those of the conditions before it, then for a null-safe condition a bit that is set for NULL (whose value is 0);
/// `None` where the value of a condition that is not null-safe is NULL. Two rows have equal keys exactly where each
/// condition holds of their values, as no two values of a type have the same bits.
fn packed_keys_of(vectors: &[Vector], conditions: &[JoinCondition], count: usize) -> Vec<Option<JoinKey>> {
    let mut keys = vec![[0u64; 4]; count];
    let mut valid = vec![true; count];
    // `value`, of `bits` bits, at bit `at` of `words`, from the lowest bit of the first word
    fn put(words: &mut [u64; 4], at: u32, value: u64, bits: u32) {
        let (word, shift) = ((at / 64) as usize, at % 64);
        words[word] |= value << shift;
        if shift + bits > 64 {
            words[word + 1] |= value >> (64 - shift);
        }
    }
    let mut at = 0;
    for (vector, condition) in vectors.iter().zip(conditions) {
        let null_safe = condition.null_safe();
        let bits = packed_bits(condition) - u32::from(null_safe);
        let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let format = vector.to_unified(count);
        macro_rules! pack {
            ($t:ty) => {{
                let data = format.data::<$t>();
                for (row, (key, valid)) in keys.iter_mut().zip(valid.iter_mut()).enumerate() {
                    let index = format.sel.get(row);
                    let present = format.validity.is_valid(index);
                    if present {
                        put(key, at, data[index] as u64 & mask, bits);
                    } else if null_safe {
                        put(key, at + bits, 1, 1);
                    } else {
                        *valid = false;
                    }
                }
            }};
        }
        match vector.physical_type() {
            PhysicalType::Bool => pack!(bool),
            PhysicalType::Int8 => pack!(i8),
            PhysicalType::Int16 => pack!(i16),
            PhysicalType::Int32 => pack!(i32),
            PhysicalType::Int64 => pack!(i64),
            PhysicalType::UInt8 => pack!(u8),
            PhysicalType::UInt16 => pack!(u16),
            PhysicalType::UInt32 => pack!(u32),
            PhysicalType::UInt64 => pack!(u64),
            other => unreachable!("{other} keys are not packed"),
        }
        at += bits + u32::from(null_safe);
    }
    let wide = at > 128;
    keys.into_iter()
        .zip(valid)
        .map(|(key, valid)| {
            valid.then_some(if wide {
                JoinKey::Quad(key)
            } else {
                JoinKey::Pair(key[1], key[0])
            })
        })
        .collect()
}

fn word_type(physical: PhysicalType) -> bool {
    matches!(
        physical,
        PhysicalType::Bool
            | PhysicalType::Int8
            | PhysicalType::Int16
            | PhysicalType::Int32
            | PhysicalType::Int64
            | PhysicalType::UInt8
            | PhysicalType::UInt16
            | PhysicalType::UInt32
            | PhysicalType::UInt64
    )
}

/// Whether `contains` has the key of each of the first `count` rows of `vector`, a column of [`KeyKind::Word`]s, and
/// the rows whose key is NULL.
fn found_words(vector: &Vector, count: usize, contains: impl Fn(u64) -> bool) -> (Vec<bool>, Vec<u32>) {
    let format = vector.to_unified(count);
    let mut found = vec![false; count];
    let mut nulls = Vec::new();
    macro_rules! found {
        ($t:ty) => {{
            let data = format.data::<$t>();
            let all_valid = format.validity.all_valid();
            match format.sel.indices() {
                Some(indices) if all_valid => {
                    for (found, &index) in found.iter_mut().zip(&indices[..count]) {
                        *found = contains(data[index as usize] as u64);
                    }
                }
                None if all_valid && format.sel.is_identity() => {
                    for (found, &value) in found.iter_mut().zip(&data[..count]) {
                        *found = contains(value as u64);
                    }
                }
                _ => {
                    for (row, found) in found.iter_mut().enumerate() {
                        let index = format.sel.get(row);
                        if format.validity.is_valid(index) {
                            *found = contains(data[index] as u64);
                        } else {
                            nulls.push(row as u32);
                        }
                    }
                }
            }
        }};
    }
    match vector.physical_type() {
        PhysicalType::Bool => found!(bool),
        PhysicalType::Int8 => found!(i8),
        PhysicalType::Int16 => found!(i16),
        PhysicalType::Int32 => found!(i32),
        PhysicalType::Int64 => found!(i64),
        PhysicalType::UInt8 => found!(u8),
        PhysicalType::UInt16 => found!(u16),
        PhysicalType::UInt32 => found!(u32),
        PhysicalType::UInt64 => found!(u64),
        other => unreachable!("{other} keys are not words"),
    }
    (found, nulls)
}

/// [`found_words`] of a column of [`KeyKind::String`]s, by the word of each string of up to 7 bytes
/// ([`pack_short_string`]): a longer one is no key that `contains` has.
fn found_strings(vector: &Vector, count: usize, contains: impl Fn(u64) -> bool) -> (Vec<bool>, Vec<u32>) {
    let format = vector.to_unified(count);
    let strings = format.data::<StringT>();
    let all_valid = format.validity.all_valid();
    let mut found = vec![false; count];
    let mut nulls = Vec::new();
    for (row, found) in found.iter_mut().enumerate() {
        let index = format.sel.get(row);
        if all_valid || format.validity.is_valid(index) {
            let string = &strings[index];
            // the bytes of an inlined string are zero past its length, as those of the packed word are
            *found = match string.inlined_words() {
                Some((bytes, _)) if string.len() <= 7 => contains((bytes << 8) | string.len() as u64),
                _ => false,
            };
        } else {
            nulls.push(row as u32);
        }
    }
    (found, nulls)
}

/// Adds the keys of rows `first..` of a build, `words`, to `lists`: to the partitions of their hash where
/// `partitioned`, or else to the first, straight into its words while it holds them. Whether a key was NULL.
fn push_words(lists: &mut [KeyRows], words: &[Option<u64>], first: usize, partitioned: bool) -> bool {
    let mut has_null = false;
    if !partitioned
        && let KeyRows {
            keys: KeyList::Words(keys),
            hashes,
            rows,
        } = &mut lists[0]
    {
        grow_list(keys, keys.len() + words.len());
        grow_list(hashes, hashes.len() + words.len());
        grow_list(rows, rows.len() + words.len());
        for (row, word) in words.iter().enumerate() {
            match *word {
                Some(word) => {
                    keys.push(word);
                    hashes.push(hash_word(word));
                    rows.push((first + row) as u32);
                }
                None => has_null = true,
            }
        }
        return has_null;
    }
    for (row, word) in words.iter().enumerate() {
        match *word {
            Some(word) => {
                let hash = hash_word(word);
                let partition = if partitioned { partition_of_hash(hash) } else { 0 };
                lists[partition].push(JoinKey::Word(word), hash, (first + row) as u32);
            }
            None => has_null = true,
        }
    }
    has_null
}

/// The [`JoinKey::Word`] of each row of `vector`, or `None` for a NULL.
fn word_keys_of(vector: &Vector, count: usize) -> Vec<Option<JoinKey>> {
    words_of(vector, count)
        .into_iter()
        .map(|word| word.map(JoinKey::Word))
        .collect()
}

/// The [`JoinKey::Pair`] of each row of `first` and `second`, or `None` where either is NULL.
fn pair_keys_of(first: &Vector, second: &Vector, count: usize) -> Vec<Option<JoinKey>> {
    words_of(first, count)
        .into_iter()
        .zip(words_of(second, count))
        .map(|(a, b)| Some(JoinKey::Pair(a?, b?)))
        .collect()
}

/// The value of each row of an integer `vector` as a word, or `None` for a NULL.
fn words_of(vector: &Vector, count: usize) -> Vec<Option<u64>> {
    let format = vector.to_unified(count);
    // flat values without NULLs, the usual keys: no selection or validity to look at per row
    let plain = format.validity.all_valid() && matches!(format.sel, SelectionVector::Identity);
    macro_rules! words {
        ($t:ty) => {{
            let data = format.data::<$t>();
            if plain {
                return data[..count].iter().map(|&value| Some(value as u64)).collect();
            }
            (0..count)
                .map(|row| {
                    let index = format.sel.get(row);
                    format.validity.is_valid(index).then(|| data[index] as u64)
                })
                .collect()
        }};
    }
    match vector.physical_type() {
        PhysicalType::Bool => words!(bool),
        PhysicalType::Int8 => words!(i8),
        PhysicalType::Int16 => words!(i16),
        PhysicalType::Int32 => words!(i32),
        PhysicalType::Int64 => words!(i64),
        PhysicalType::UInt8 => words!(u8),
        PhysicalType::UInt16 => words!(u16),
        PhysicalType::UInt32 => words!(u32),
        PhysicalType::UInt64 => words!(u64),
        other => unreachable!("{other} keys are not words"),
    }
}

/// The rows of an integer `vector` whose values are in an array of build rows plus one by value from `min` on
/// ([`DenseKeys::rows`]), and the build row of each: `None` for the rows where every row has one, in order (a
/// foreign key probing its primary key), as a probe chunk may be large and its rows need not be written then.
fn unique_matches(vector: &Vector, count: usize, min: i64, build_rows: &[u32]) -> (Option<Vec<u32>>, Vec<u32>) {
    let format = vector.to_unified(count);
    let all_valid = format.validity.all_valid();
    // the build row of each row, or `u32::MAX` where it has none: the array holds rows plus one, and 0 for none
    let mut right: Vec<u32> = Vec::with_capacity(count);
    macro_rules! find {
        ($t:ty) => {{
            let data = format.data::<$t>();
            let build_row = |value: $t| {
                let at = (value as u64 as i64).wrapping_sub(min) as u64 as usize;
                build_rows.get(at).copied().unwrap_or(0).wrapping_sub(1)
            };
            if all_valid && matches!(format.sel, SelectionVector::Identity) {
                // flat keys without NULLs, the usual probe: no selection or validity to look at per row
                // a block's places first, then its reads, which go out together
                for block in data[..count].chunks(16) {
                    let places: [usize; 16] = std::array::from_fn(|i| {
                        block.get(i).map_or(usize::MAX, |&value| {
                            (value as u64 as i64).wrapping_sub(min) as u64 as usize
                        })
                    });
                    right.extend(
                        places[..block.len()]
                            .iter()
                            .map(|&at| build_rows.get(at).copied().unwrap_or(0).wrapping_sub(1)),
                    );
                }
            } else {
                right.extend((0..count).map(|row| {
                    let index = format.sel.get(row);
                    if format.validity.is_valid(index) {
                        build_row(data[index])
                    } else {
                        u32::MAX
                    }
                }));
            }
        }};
    }
    match vector.physical_type() {
        PhysicalType::Bool => find!(bool),
        PhysicalType::Int8 => find!(i8),
        PhysicalType::Int16 => find!(i16),
        PhysicalType::Int32 => find!(i32),
        PhysicalType::Int64 => find!(i64),
        PhysicalType::UInt8 => find!(u8),
        PhysicalType::UInt16 => find!(u16),
        PhysicalType::UInt32 => find!(u32),
        PhysicalType::UInt64 => find!(u64),
        other => unreachable!("{other} keys are not words"),
    }
    matched_rows(right)
}

/// The probe rows with a build row, `None` for all of them in order, and the build row of each.
type MatchedRows = (Option<Vec<u32>>, Vec<u32>);

/// The rows that have a build row in `right`, which holds `u32::MAX` for one without, and those build rows: `None` for
/// the rows where every row has one.
fn matched_rows(mut right: Vec<u32>) -> MatchedRows {
    if !right.contains(&u32::MAX) {
        return (None, right);
    }
    let left: Vec<u32> = (0..right.len() as u32)
        .filter(|&row| right[row as usize] != u32::MAX)
        .collect();
    right.retain(|&build_row| build_row != u32::MAX);
    (Some(left), right)
}

/// The key of the bytes of each string of `vector`, or `None` for a NULL. For one column, the bytes alone tell the
/// keys apart. A string of up to 7 bytes is a [`JoinKey::Word`] of its length and bytes, one of up to 31 a
/// [`JoinKey::Quad`] of them, and a longer one a [`JoinKey::Row`]: equal strings have the same length, so both sides
/// make the same kind of key of them, and most strings are hashed and compared as words.
fn string_keys_of(vector: &Vector, count: usize) -> Vec<Option<JoinKey>> {
    let format = vector.to_unified(count);
    (0..count)
        .map(|row| format.is_valid(row).then(|| string_key(format.str_at(row))))
        .collect()
}

/// The key of the string of `bytes`; see [`string_keys_of`].
#[inline]
fn string_key(bytes: &[u8]) -> JoinKey {
    match pack_short_string(bytes) {
        Some(word) => JoinKey::Word(word),
        None => pack_string(bytes).map_or_else(|| JoinKey::Row(RowKey::from_bytes(bytes)), JoinKey::Quad),
    }
}

/// Adds the keys of rows `first..` of a build, the first `count` strings of `vector`, to the partitions of their hash
/// in `lists`, each straight from its string, as [`push_words`] does with words. Whether a key was NULL.
fn push_strings(lists: &mut [KeyRows], vector: &Vector, count: usize, first: usize) -> bool {
    let format = vector.to_unified(count);
    let mut has_null = false;
    for row in 0..count {
        if !format.is_valid(row) {
            has_null = true;
            continue;
        }
        let key = string_key(format.str_at(row));
        let hash = key_hash(&key);
        lists[partition_of_hash(hash)].push(key, hash, (first + row) as u32);
    }
    has_null
}

/// A string of at most 7 bytes as one word: its length in the low byte and its bytes above it, so that two such
/// strings are equal when their words are.
#[inline]
fn pack_short_string(bytes: &[u8]) -> Option<u64> {
    if bytes.len() > 7 {
        return None;
    }
    let mut word = [0u8; 8];
    word[0] = bytes.len() as u8;
    word[1..=bytes.len()].copy_from_slice(bytes);
    Some(u64::from_le_bytes(word))
}

/// A string of 8 to 31 bytes as four words: its bytes, and its length in the last one, so that two such strings are
/// equal when their words are. Most string keys are no longer, and words compare and hash without a loop over bytes.
#[inline]
fn pack_string(bytes: &[u8]) -> Option<[u64; 4]> {
    let (first, rest) = bytes.split_first_chunk::<8>()?;
    let mut packed = [0u8; 24];
    if rest.len() >= packed.len() {
        return None;
    }
    packed[..rest.len()].copy_from_slice(rest);
    packed[23] = bytes.len() as u8;
    let word = |at: usize| u64::from_le_bytes(packed[at..at + 8].try_into().expect("8 bytes"));
    Some([u64::from_le_bytes(*first), word(0), word(8), word(16)])
}

/// The row of the smallest (`lower`) or largest valid value of the first `count` of `keys`, for keys of a type ordered
/// as the integers it stores (integers, dates, times, timestamps, DECIMALs); `Some(None)` when all are NULL, and
/// `None` for keys of other types.
fn extreme_row(keys: &Vector, count: usize, lower: bool) -> Option<Option<usize>> {
    use pintaildb_common::types::LogicalTypeId::*;
    if !matches!(
        keys.logical_type().id(),
        TinyInt
            | SmallInt
            | Integer
            | BigInt
            | HugeInt
            | UTinyInt
            | USmallInt
            | UInteger
            | UBigInt
            | UHugeInt
            | Date
            | Time
            | TimeNs
            | TimestampSec
            | TimestampMs
            | Timestamp
            | TimestampNs
            | TimestampTz
            | TimestampTzNs
            | Decimal
    ) {
        return None;
    }
    let format = keys.to_unified(count);
    macro_rules! extreme {
        ($t:ty) => {{
            let data = format.data::<$t>();
            let mut best: Option<(usize, $t)> = None;
            for row in 0..count {
                let index = format.sel.get(row);
                if !format.validity.is_valid(index) {
                    continue;
                }
                let value = data[index];
                let better = best.is_none_or(|(_, b)| if lower { value < b } else { value > b });
                if better {
                    best = Some((row, value));
                }
            }
            Some(best.map(|(row, _)| row))
        }};
    }
    match keys.physical_type() {
        PhysicalType::Int8 => extreme!(i8),
        PhysicalType::Int16 => extreme!(i16),
        PhysicalType::Int32 => extreme!(i32),
        PhysicalType::Int64 => extreme!(i64),
        PhysicalType::Int128 => extreme!(i128),
        PhysicalType::UInt8 => extreme!(u8),
        PhysicalType::UInt16 => extreme!(u16),
        PhysicalType::UInt32 => extreme!(u32),
        PhysicalType::UInt64 => extreme!(u64),
        PhysicalType::UInt128 => extreme!(u128),
        _ => None,
    }
}

/// Which rows of a UNION column hold a member that is NULL: `=` gives NULL for those, so a join on it matches them with
/// nothing. `None` for a column of another type.
fn null_union_members(keys: &Vector, count: usize) -> Option<Vec<bool>> {
    if keys.logical_type().id() != LogicalTypeId::Union {
        return None;
    }
    let mut keys = keys.clone();
    keys.flatten(count);
    let members = keys.struct_children();
    let tags = members[0].to_unified(count);
    let values: Vec<_> = members[1..].iter().map(|member| member.to_unified(count)).collect();
    Some(
        (0..count)
            .map(|row| tags.is_valid(row) && !values[usize::from(tags.data::<u8>()[tags.sel.get(row)])].is_valid(row))
            .collect(),
    )
}

/// The partition of a key. The tables read the low and the high bits of the hash, so the
/// partition is in the middle ones.
fn partition_of(key: &JoinKey) -> usize {
    partition_of_hash(key_hash(key))
}

fn partition_of_hash(hash: u64) -> usize {
    (hash >> 32) as usize % PARTITIONS
}

/// The part of `hash` in a partition split for the `splits`th time: the bits above those that chose the partition
/// and the earlier parts.
fn split_of_hash(hash: u64, splits: u32) -> usize {
    (hash >> (32 + PARTITIONS.trailing_zeros() * splits)) as usize % PARTITIONS
}

/// The hash of a key, which picks both its partition and its slot in the partition's table.
#[inline]
fn key_hash(key: &JoinKey) -> u64 {
    match key {
        JoinKey::Word(word) => hash_word(*word),
        JoinKey::Pair(first, second) => hash_word(hash_word(*first) ^ *second),
        JoinKey::Quad(words) => {
            let mut hasher = KeyHasher::default();
            for word in words {
                hasher.write_u64(*word);
            }
            hasher.finish()
        }
        JoinKey::Row(key) => {
            let mut hasher = KeyHasher::default();
            key.hash(&mut hasher);
            hasher.finish()
        }
    }
}

/// The finalizer of MurmurHash3 (`MurmurHash64`), which spreads every bit of a word over the hash.
fn hash_word(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// A key of the build side, with its partition (0 when the build is not in partitions) and its hash, or `None` when a
/// key that is not null-safe is NULL.
type BuildKey = Option<(usize, u64, JoinKey)>;

/// The build side, while it comes in.
#[derive(Debug)]
pub struct JoinBuild {
    /// the build rows
    columns: Vec<Vector>,
    count: usize,
    /// per partition, the keys of the build rows and their rows, in the order they came in;
    /// rows with a NULL key that is not null-safe are not in there
    keys: Vec<KeyRows>,
    /// per partition, keys that threads handed over after `keys`, with their rows among the thread's and where
    /// those rows start: put after `keys` when the partitions are built, on threads ([`Self::settle_keys`])
    segments: Vec<Vec<KeySegment>>,
    /// whether a key that is not null-safe was NULL
    has_null_key: bool,
    /// whether the keys are in the partitions of their hash: threads put them there, and so does
    /// spilling
    partitioned: bool,
    /// the partitions whose rows are in a file
    spilled: Vec<bool>,
    /// how many rows went to files
    spilled_rows: usize,
    /// what the rows in memory took of the memory limit
    reserved: usize,
    /// per column, the vectors of the chunks that came in and are not in `columns` yet, each with the row it starts
    /// at and its rows: threads hand their chunks over while they hold the build, and the copying waits for
    /// [`Self::materialize`], which does it a column per thread
    pending: Vec<Vec<(Vector, usize, usize)>>,
    /// the keys sent by [`PhysicalJoin::sink`], the build of one thread, as [`LocalBuild::distinct`]
    distinct: Option<DistinctKeys>,
    /// what the threads of a join that can spill handed over, until the build is done
    lots: Lots,
    /// whether its columns and tables are blocks that go back to the system when they are freed ([`room_apart`]): those
    /// of a partition that is read back, which the next one follows
    apart: bool,
}

/// What the threads that sink a join that can spill handed over, each lot apart (as C++ keeps the rows of each thread
/// by partition until `Finalize`): when partitions go to files, the threads take the lots one after another and write
/// the rows of those partitions from them ([`PhysicalJoin::route`]) without holding the build, so that they all work
/// at it, and go on sinking meanwhile.
#[derive(Debug)]
struct Lots {
    lots: Vec<LocalBuild>,
    /// the partitions whose rows go to files, a bit each; they only grow in number, and only while no lot still has
    /// rows of them
    spilled: u64,
    /// how many lots threads are writing from
    routing: usize,
    /// the rows of the lots
    rows: usize,
    /// per partition, the keys of the lots
    keys: [usize; PARTITIONS],
    /// what the rows take of the memory limit, and how much of it the join took from the limit
    bytes: usize,
    charged: usize,
}

impl Default for Lots {
    fn default() -> Self {
        Self {
            lots: Vec::new(),
            spilled: 0,
            routing: 0,
            rows: 0,
            keys: [0; PARTITIONS],
            bytes: 0,
            charged: 0,
        }
    }
}

impl Lots {
    fn add(&mut self, lot: LocalBuild) {
        self.rows += lot.rows;
        self.bytes += lot.bytes;
        self.charged += lot.charged;
        for (count, keys) in self.keys.iter_mut().zip(&lot.keys) {
            *count += keys.len();
        }
        self.lots.push(lot);
    }

    /// Takes a lot that may have rows of partitions that go to files.
    fn take_unrouted(&mut self) -> Option<LocalBuild> {
        let position = self.lots.iter().position(|lot| lot.spilled != self.spilled)?;
        let lot = self.lots.swap_remove(position);
        self.rows -= lot.rows;
        self.bytes -= lot.bytes;
        self.charged -= lot.charged;
        for (count, keys) in self.keys.iter_mut().zip(&lot.keys) {
            *count -= keys.len();
        }
        Some(lot)
    }

    /// The join took from the limit all that the rows take.
    fn charge(&mut self) {
        for lot in &mut self.lots {
            lot.charged = lot.bytes;
        }
        self.charged = self.bytes;
    }

    /// Whether every row of the partitions that go to files is in them.
    fn routed(&self) -> bool {
        self.routing == 0 && self.lots.iter().all(|lot| lot.spilled == self.spilled)
    }

    /// Has the largest partitions, about half of the rows with keys, go to files.
    fn spill_largest(&mut self) {
        let keyed: usize = self.keys.iter().sum();
        let mut order: Vec<usize> = (0..PARTITIONS).filter(|&p| self.keys[p] > 0).collect();
        order.sort_by_key(|&p| std::cmp::Reverse(self.keys[p]));
        let mut moved = 0;
        for partition in order {
            if moved * 2 >= keyed {
                break;
            }
            moved += self.keys[partition];
            self.spilled |= 1 << partition;
        }
    }
}

impl JoinBuild {
    fn new(types: &[LogicalType]) -> Self {
        Self {
            columns: types
                .iter()
                .map(|t| Vector::new(t.clone(), STANDARD_VECTOR_SIZE))
                .collect(),
            count: 0,
            keys: (0..PARTITIONS).map(|_| KeyRows::default()).collect(),
            segments: (0..PARTITIONS).map(|_| Vec::new()).collect(),
            has_null_key: false,
            partitioned: false,
            spilled: vec![false; PARTITIONS],
            spilled_rows: 0,
            reserved: 0,
            pending: types.iter().map(|_| Vec::new()).collect(),
            distinct: None,
            lots: Lots::default(),
            apart: false,
        }
    }

    /// The keys threads handed over, in `keys` after those there, in the order they came in.
    fn settle_keys(&mut self) {
        for (keys, segments) in self.keys.iter_mut().zip(&mut self.segments) {
            for segment in segments.drain(..) {
                segment.append_to(keys);
            }
        }
    }

    /// Copies the chunks that came in into `columns`. Once the build is `done`, into room for its rows only, each
    /// column on a thread of its own when there are many rows and the query has more than one of `threads`. Not before: while threads sink, a thread waiting for
    /// the copies may take up another sink's task, which waits for the build this thread holds; and more rows come,
    /// so the columns get twice the room, not to be copied each time.
    fn materialize(&mut self, done: bool, threads: usize) {
        let rows: usize = self
            .pending
            .first()
            .map_or(0, |column| column.iter().map(|&(_, _, len)| len).sum());
        if rows == 0 {
            return;
        }
        let count = self.count;
        let room_for = if done { count } else { count.next_power_of_two() };
        let apart = self.apart;
        let copy = |target: &mut Vector, sources: Vec<(Vector, usize, usize)>| {
            let physical = target.physical_type();
            // (vectors of other types are made with the rows they have room for)
            let apart = apart && (physical.is_constant_size() || physical == PhysicalType::Varchar);
            let room = room(room_for, physical.size(), apart);
            if sources.first().is_some_and(|&(_, offset, _)| offset == 0) {
                // no row yet
                *target = Vector::with_room(target.logical_type().clone(), room);
            } else if target.capacity() < count {
                target.reserve(room);
            }
            // each chunk's rows in order: a flat chunk is copied as it is (`copy_range_from`), others row by row
            for (source, offset, len) in sources {
                target.copy_range_from(&source, 0, len, offset, StringCopy::Reference);
            }
        };
        let pending: Vec<_> = self.pending.iter_mut().map(std::mem::take).collect();
        if !done || threads < 2 || rows < MIN_PARALLEL_BUILD_ROWS || self.columns.len() < 2 {
            for (target, sources) in self.columns.iter_mut().zip(pending) {
                copy(target, sources);
            }
            return;
        }
        let copy = &copy;
        super::workers::run_all(
            self.columns
                .iter_mut()
                .zip(pending)
                .map(|(target, sources)| move || copy(target, sources))
                .collect(),
        );
    }

    /// The build rows listed in `rows`, as a chunk of their own with room for `room` rows.
    fn rows_of(&self, rows: &[u32], room: usize) -> DataChunk {
        let sel = SelectionVector::from_vec(rows.to_vec());
        let columns = self
            .columns
            .iter()
            .map(|source| {
                let mut column = Vector::new(source.logical_type().clone(), room.max(rows.len()).max(1));
                column.copy_from(source, &sel, rows.len(), 0, StringCopy::Deep);
                column
            })
            .collect();
        DataChunk::from_columns(columns, rows.len())
    }
}

/// Where the groups of a partition are by the hash of their keys: an array of slots, a group going in the first free one
/// from where its hash points on. A slot is the group plus one, or 0 for none, with the upper half of the hash above it,
/// so that a key is compared only with those it is likely to be. It is sized for its groups at the start, and half of it
/// stays free (as `JoinHashTable::PointerTableCapacity` has it), so a probe key that is not there, the usual case, finds
/// a free slot soon. What a lookup reads first is known from the hash alone, so it can be asked for ahead.
#[derive(Debug, Default)]
struct Slots {
    /// a power of two of them, or none
    slots: Vec<u64>,
}

impl Slots {
    const GROUP: u64 = u32::MAX as u64;

    fn with_capacity(groups: usize, apart: bool) -> Self {
        let count = (groups * 2).next_power_of_two();
        let room = room(count, size_of::<u64>(), apart);
        if room == count {
            return Self { slots: vec![0; count] };
        }
        let mut slots = Vec::with_capacity(room);
        slots.resize(count, 0);
        Self { slots }
    }

    /// Asks for the slots a lookup of `hash` starts at.
    #[inline]
    fn prefetch(&self, hash: u64) {
        if let Some(slot) = self.slots.get(hash as usize & self.slots.len().wrapping_sub(1)) {
            super::prefetch(slot);
        }
    }

    /// The group with `hash` that `is_key` accepts, or the free slot where the search ended (`None` of no slots).
    #[inline]
    fn find(&self, hash: u64, mut is_key: impl FnMut(usize) -> bool) -> std::result::Result<usize, Option<usize>> {
        let mask = self.slots.len().wrapping_sub(1);
        let mut at = hash as usize & mask;
        loop {
            let Some(&slot) = self.slots.get(at) else {
                return Err(None);
            };
            if slot == 0 {
                return Err(Some(at));
            }
            if (slot ^ hash) & !Self::GROUP == 0 {
                let group = (slot & Self::GROUP) as usize - 1;
                if is_key(group) {
                    return Ok(group);
                }
            }
            at = (at + 1) & mask;
        }
    }

    /// Puts `group`, whose key has `hash`, in the free slot `at` that [`Self::find`] gave.
    #[inline]
    fn insert(&mut self, at: usize, hash: u64, group: u32) {
        self.slots[at] = (hash & !Self::GROUP) | (u64::from(group) + 1);
    }
}

/// The keys of a partition of the build side: a table of the distinct keys by their hash, and the
/// build rows of each in one array (those of key `g` at `offsets[g]..offsets[g + 1]`, in order). Where each key has
/// one row, as a primary key's do, there are no `offsets`: the row of key `g` is at `g`.
#[derive(Debug, Default)]
struct Partition {
    /// the group of each distinct key, found by its hash
    table: Slots,
    keys: KeyList,
    offsets: Vec<u32>,
    rows: Vec<u32>,
}

impl Partition {
    /// The partition of the keys of the build, `keys`, and of those threads handed over after them, `segments`.
    /// Each list goes once it is read: copying them into one first would take the room of all of them again.
    /// With `apart`, its lists and table are blocks that go back to the system when they are freed ([`room_apart`]).
    fn new((keys, segments): PartitionKeys, apart: bool) -> Self {
        macro_rules! of_one_kind {
            ($kind:ident) => {{
                let is_kind = |list: &KeyRows| list.is_empty() || matches!(list.keys, KeyList::$kind(_));
                if is_kind(&keys) && segments.iter().all(|segment| is_kind(&segment.keys)) {
                    let lists = std::iter::once((keys, 0))
                        .chain(segments.into_iter().map(|segment| (segment.keys, segment.first)))
                        .filter_map(|(list, first)| match list.keys {
                            KeyList::$kind(keys) => Some((keys, list.hashes, list.rows, first)),
                            _ => None,
                        })
                        .collect();
                    return Self::of_items(lists, KeyList::$kind, apart);
                }
            }};
        }
        // the kind of the first keys there are: an empty list may be of any
        let some = std::iter::once(&keys)
            .chain(segments.iter().map(|segment| &segment.keys))
            .find(|list| !list.is_empty())
            .map(|list| &list.keys);
        match some {
            Some(KeyList::Words(_)) => of_one_kind!(Words),
            Some(KeyList::Pairs(_)) => of_one_kind!(Pairs),
            Some(KeyList::Quads(_)) => of_one_kind!(Quads),
            Some(KeyList::Keys(_)) | None => {}
        }
        let count = keys.len() + segments.iter().map(|segment| segment.keys.len()).sum::<usize>();
        let keys = keys.into_iter().chain(segments.into_iter().flat_map(|segment| {
            let first = segment.first;
            segment
                .keys
                .into_iter()
                .map(move |(key, hash, row)| (key, hash, row + first))
        }));
        let mut partition = Self {
            table: Slots::with_capacity(count, apart),
            keys: KeyList::Words(Vec::with_capacity(count)),
            ..Self::default()
        };
        let mut group_of = Vec::with_capacity(room(count, size_of::<u32>(), apart));
        let mut sizes: Vec<u32> = Vec::new();
        let mut rows_in_order = Vec::with_capacity(room(count, size_of::<u32>(), apart));
        // a window of keys at a time, whose slots are asked for first
        const WINDOW: usize = 32;
        let mut keys = keys.peekable();
        let mut window: Vec<(JoinKey, u64, u32)> = Vec::with_capacity(WINDOW);
        while keys.peek().is_some() {
            window.extend(
                keys.by_ref()
                    .take(WINDOW)
                    .inspect(|&(_, hash, _)| partition.table.prefetch(hash)),
            );
            for (key, hash, row) in window.drain(..) {
                let group = match partition.table.find(hash, |group| partition.keys.is_at(group, &key)) {
                    Ok(group) => group as u32,
                    Err(slot) => {
                        let group = partition.keys.len() as u32;
                        partition
                            .table
                            .insert(slot.expect("there are slots for every key"), hash, group);
                        partition.keys.push(key);
                        sizes.push(0);
                        group
                    }
                };
                sizes[group as usize] += 1;
                group_of.push(group);
                rows_in_order.push(row);
            }
        }
        // room for every row's key was taken; most of it unused when keys repeat
        if partition.keys.len() * 2 < count {
            partition.keys.shrink();
        }
        partition.arrange(&sizes, group_of, rows_in_order);
        partition
    }

    /// [`Self::new`] of `lists` of keys of one size, with the hashes and the rows of each and where its rows start: the
    /// keys are read where they are, with no [`JoinKey`] made of each. While every key is new (a primary key), a row's
    /// group is its place, and no group is kept for it, as in [`Self::new_dense`].
    fn of_items<K: Copy + PartialEq>(lists: Vec<ItemList<K>>, list_of: fn(Vec<K>) -> KeyList, apart: bool) -> Self {
        const AHEAD: usize = 16;
        let count = lists.iter().map(|(keys, ..)| keys.len()).sum::<usize>();
        let mut table = Slots::with_capacity(count, apart);
        let mut found: Vec<K> = Vec::with_capacity(room(count, size_of::<K>(), apart));
        let mut rows_in_order = Vec::with_capacity(room(count, size_of::<u32>(), apart));
        let mut repeated: Option<(Vec<u32>, Vec<u32>)> = None;
        for (keys, hashes, rows, first) in lists {
            for (at, ((key, &hash), row)) in keys.iter().zip(&hashes).zip(rows).enumerate() {
                if let Some(&ahead) = hashes.get(at + AHEAD) {
                    table.prefetch(ahead);
                }
                match table.find(hash, |group| found[group] == *key) {
                    Ok(group) => {
                        let (sizes, group_of) = repeated
                            .get_or_insert_with(|| (vec![1; found.len()], (0..rows_in_order.len() as u32).collect()));
                        sizes[group] += 1;
                        group_of.push(group as u32);
                    }
                    Err(slot) => {
                        let group = found.len() as u32;
                        table.insert(slot.expect("there are slots for every key"), hash, group);
                        found.push(*key);
                        if let Some((sizes, group_of)) = &mut repeated {
                            sizes.push(1);
                            group_of.push(group);
                        }
                    }
                }
                rows_in_order.push(row + first);
            }
        }
        // room for every row's key was taken; most of it unused when keys repeat
        if found.len() * 2 < count {
            found.shrink_to_fit();
        }
        let mut partition = Self {
            table,
            keys: list_of(found),
            ..Self::default()
        };
        match repeated {
            Some((sizes, group_of)) => partition.arrange(&sizes, group_of, rows_in_order),
            None => partition.rows = rows_in_order,
        }
        partition
    }

    /// The partition `index` of keys of a [`DenseKeys::range`] from `min` on, whose groups go in `slots` as they are
    /// found (C++'s perfect hash join): a key's slot in the array is where to look for it, so there is no hash table.
    /// Each key is in one partition, so the threads that build the partitions write different slots.
    fn new_dense((keys, segments): PartitionKeys, index: usize, min: i64, slots: &[AtomicU32]) -> Self {
        let group_bits = 32 - DENSE_PARTITION_BITS;
        let count = keys.len() + segments.iter().map(|segment| segment.keys.len()).sum::<usize>();
        let mut partition = Self::default();
        // the keys of the groups, in the order they were found
        let mut found: Vec<u64> = Vec::with_capacity(count);
        let mut rows_in_order = Vec::with_capacity(count);
        // once a key comes again, the number of rows of each group and the group of each row; while every key is new
        // (a primary key), a row's group is its place, and its rows need no arranging
        let mut repeated: Option<(Vec<u32>, Vec<u32>)> = None;
        let lists = std::iter::once((keys, 0)).chain(segments.into_iter().map(|segment| (segment.keys, segment.first)));
        for (list, first) in lists {
            // a list without keys may be of any form; [`DenseKeys::range`] saw that the others are of words
            let words = list.keys.words().unwrap_or_default();
            for (&word, &row) in words.iter().zip(&list.rows) {
                let slot = &slots[(word as i64).wrapping_sub(min) as usize];
                match slot.load(Ordering::Relaxed) {
                    0 => {
                        let group = found.len() as u32;
                        slot.store(((index as u32) << group_bits) | (group + 1), Ordering::Relaxed);
                        found.push(word);
                        if let Some((sizes, group_of)) = &mut repeated {
                            sizes.push(1);
                            group_of.push(group);
                        }
                    }
                    slot => {
                        let group = (slot & ((1 << group_bits) - 1)) - 1;
                        let (sizes, group_of) = repeated
                            .get_or_insert_with(|| (vec![1; found.len()], (0..rows_in_order.len() as u32).collect()));
                        sizes[group as usize] += 1;
                        group_of.push(group);
                    }
                }
                rows_in_order.push(row + first);
            }
        }
        if found.len() * 2 < count {
            found.shrink_to_fit();
        }
        partition.keys = KeyList::Words(found);
        match repeated {
            Some((sizes, group_of)) => partition.arrange(&sizes, group_of, rows_in_order),
            None => partition.rows = rows_in_order,
        }
        partition
    }

    /// Puts the rows of each group together, in the order they came in: `group_of` and `rows_in_order` give the group
    /// and the row of each key in turn, and `sizes` the number of rows of each group.
    #[inline(always)]
    fn arrange(&mut self, sizes: &[u32], group_of: Vec<u32>, rows_in_order: Vec<u32>) {
        // keys that all differ, as those of a key column: each group is a row, in the order they came
        if sizes.len() == rows_in_order.len() {
            self.rows = rows_in_order;
            return;
        }
        let mut offsets = Vec::with_capacity(sizes.len() + 1);
        let mut total = 0u32;
        offsets.push(0);
        for size in sizes {
            total += size;
            offsets.push(total);
        }
        let mut next: Vec<u32> = offsets[..sizes.len()].to_vec();
        let mut rows = vec![0u32; rows_in_order.len()];
        for (group, row) in group_of.into_iter().zip(rows_in_order) {
            rows[next[group as usize] as usize] = row;
            next[group as usize] += 1;
        }
        self.offsets = offsets;
        self.rows = rows;
    }

    /// The group of `key`, whose hash is `hash`.
    #[inline]
    fn group(&self, hash: u64, key: &JoinKey) -> Option<usize> {
        self.table.find(hash, |group| self.keys.is_at(group, key)).ok()
    }

    /// The build rows of a group.
    fn rows(&self, group: usize) -> &[u32] {
        if self.offsets.is_empty() {
            return std::slice::from_ref(&self.rows[group]);
        }
        &self.rows[self.offsets[group] as usize..self.offsets[group + 1] as usize]
    }

    /// Asks for where the rows of `group` are.
    #[inline]
    fn prefetch_offsets(&self, group: usize) {
        if let Some(offset) = self.offsets.get(group) {
            super::prefetch(offset);
        } else if let Some(row) = self.rows.get(group) {
            super::prefetch(row);
        }
    }

    /// Asks for the rows of `group`, reading where they are.
    #[inline]
    fn prefetch_rows(&self, group: usize) {
        if let Some(row) = self
            .offsets
            .get(group)
            .and_then(|&offset| self.rows.get(offset as usize))
        {
            super::prefetch(row);
        }
    }
}

/// What stays known of the build side of a join after its rows are gone.
#[derive(Debug, Clone, Copy)]
struct BuildFacts {
    /// the build rows, those in files included
    total_count: usize,
    has_null_key: bool,
    /// whether it is large and some of it in files, so that freed memory goes back to the system ([`GIVE_BACK_ROWS`])
    gives_back: bool,
}

/// The build side once all of it is there, which threads probe at once.
#[derive(Debug)]
struct FinishedBuild {
    /// the build rows, in one chunk
    data: DataChunk,
    count: usize,
    /// per column of a build side of at most [`DICTIONARY_ROWS`] or [`GROUPED_DICTIONARY_ROWS`] rows, what stands for it
    /// in the dictionaries it is given as; empty for a larger one
    dictionaries: Vec<Arc<DictionaryHashes>>,
    partitions: Vec<Partition>,
    /// whether the keys are in the partitions of their hash, which threads sinking does
    partitioned: bool,
    has_null_key: bool,
    /// whether each build row found a match
    matched: Vec<AtomicBool>,
    /// of a join that only asks of each build row whether it found a match, by one integer key: the keys the probe came
    /// by, from which `matched` is set once the probe is done ([`Self::settle_marks`])
    marks: Option<KeyMarks>,
    /// the partitions whose rows are in a file, which probe rows of theirs go to as well
    spilled: Vec<bool>,
    /// the build rows, those in files included
    total_count: usize,
    /// a range join: what finds the build rows of a probe row
    range: Option<RangeIndex>,
    /// whether the tables are small enough to stay in the caches, so that looking a window of keys up twice, once to
    /// fetch what the lookups read, only costs
    cached: bool,
    /// a MARK join of a row `=`: the right sides of the conditions of every build row, and whether one of them can
    /// compare as unknown (`uncorrelated_condition_rows`, `uncorrelated_has_null`)
    mark_keys: OnceLock<(DataChunk, bool)>,
    /// of integer keys close together, the group of each key by its value, which a probe key finds without a hash
    dense: Option<DenseKeys>,
    /// of at most [`FEW_KEYS`] keys, all [`JoinKey::Word`]s (integers or short strings), a lookup of those words, which
    /// says whether a probe key is one of them without a key or a group of it: made by the first probe that asks only
    /// that ([`Self::few`])
    few: OnceLock<Option<KeyLookup>>,
}

/// The groups of a build side's [`JoinKey::Word`] keys by their value, from the least on (as C++'s perfect hash
/// join has the build rows by their key): a probe row's key is a place in an array, not a hash to look up.
#[derive(Debug)]
struct DenseKeys {
    min: i64,
    /// per value from `min` on, its partition (the top [`DENSE_PARTITION_BITS`]) and group plus one, or 0
    slots: Vec<u32>,
    /// of keys with one build row each (a primary key), per value from `min` on, its build row plus one, or 0: as
    /// large as `slots`, so a probe row's match is one read whatever the size of the build
    rows: Option<Vec<u32>>,
}

/// Which values of the span of a [`DenseKeys`] the probe side has: a bit each, so that a probe row costs one write at most,
/// in memory that stays in the caches where an array of the build rows would not.
#[derive(Debug)]
struct KeyMarks {
    min: i64,
    words: Vec<AtomicU64>,
    /// whether the build rows have what the bits say
    settled: OnceLock<()>,
}

impl KeyMarks {
    fn new(dense: &DenseKeys) -> Self {
        Self {
            min: dense.min,
            words: (0..dense.slots.len().div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            settled: OnceLock::new(),
        }
    }

    /// The word of the bit of `key` and the bit, if the key is in the span (or not far past its end).
    #[inline]
    fn at(&self, key: u64) -> Option<(&AtomicU64, u64)> {
        let at = (key as i64).wrapping_sub(self.min) as u64;
        Some((self.words.get((at / 64) as usize)?, 1 << (at % 64)))
    }

    #[inline]
    fn mark(&self, key: u64) {
        // a load first, so that threads do not keep writing the same cache line
        if let Some((word, bit)) = self.at(key)
            && word.load(Ordering::Relaxed) & bit == 0
        {
            word.fetch_or(bit, Ordering::Relaxed);
        }
    }

    fn has(&self, key: u64) -> bool {
        self.at(key)
            .is_some_and(|(word, bit)| word.load(Ordering::Relaxed) & bit != 0)
    }
}

/// The most rows of a build side whose strings are given as dictionaries (`MAX_DICTIONARY_SIZE_THRESHOLD`, to which C++
/// looks groups and join keys up by dictionary entry): they stay in the caches, and few enough to have many rows each.
const DICTIONARY_ROWS: usize = 20_000;

/// [`DICTIONARY_ROWS`] where the operator above finds its groups by the build row, and so reads the columns only once for
/// most rows ([`PhysicalOperator::set_groups_joined`]): its thread's list of groups by build row takes 4 MB of these.
const GROUPED_DICTIONARY_ROWS: usize = 1 << 20;

/// The most distinct keys of a build that [`FinishedBuild::few`] holds: their lookup takes at most 256 KiB, which stays
/// in the caches.
const FEW_KEYS: usize = 1 << 14;

/// A lookup of the keys of `partitions`, when there are at most [`FEW_KEYS`] and all are [`JoinKey::Word`]s.
fn few_words(partitions: &[Partition]) -> Option<KeyLookup> {
    let mut words = HashSet::new();
    for partition in partitions {
        let keys = partition.keys.words()?;
        if words.len() + keys.len() > FEW_KEYS {
            return None;
        }
        words.extend(keys.iter().copied());
    }
    (!words.is_empty()).then(|| KeyLookup::new(&words))
}

/// The most values a [`DenseKeys`] spans, whatever the keys (4 bytes each).
const DENSE_MAX_SPAN: u64 = 1 << 23;

/// The values a [`DenseKeys`] may span per key: a slot of 4 bytes each, 64 bytes a key at most, about what a key
/// takes in the hash table.
const DENSE_SPAN_PER_KEY: u64 = 16;

/// The values a [`DenseKeys`] may span whatever its keys are: 256 KiB of slots, so that a few keys far apart (the
/// suppliers a NOT IN names) are looked up in an array too, as C++'s perfect hash join takes any build of a range
/// that small.
const DENSE_MIN_SPAN: u64 = 1 << 16;

/// The values a [`DenseKeys`] may span per key past [`DENSE_MAX_SPAN`]: its slots and its rows then take at most 32
/// bytes a key, less than the hash table it stands for, so a large build of keys close together (a primary key of
/// 20M rows) is looked up in an array too.
const DENSE_LARGE_SPAN_PER_KEY: u64 = 4;

/// The most values a [`DenseKeys`] spans at all: 4 GiB of slots.
const DENSE_LARGEST_SPAN: u64 = 1 << 30;

/// Whether `keys` keys that span `span` values go in a [`DenseKeys`].
fn dense_span_fits(span: u128, keys: u64) -> bool {
    span <= u128::from((keys * DENSE_SPAN_PER_KEY).clamp(DENSE_MIN_SPAN, DENSE_MAX_SPAN))
        || span <= u128::from((keys * DENSE_LARGE_SPAN_PER_KEY).min(DENSE_LARGEST_SPAN))
}

/// The bits of a [`DenseKeys`] slot that hold the partition, of [`PARTITIONS`].
const DENSE_PARTITION_BITS: u32 = PARTITIONS.trailing_zeros();

impl DenseKeys {
    /// The first value and the span of the keys of a build, before its partitions are made, when they can be looked
    /// up in an array ([`Partition::new_dense`]): all [`JoinKey::Word`]s, spanning at most [`DENSE_SPAN_PER_KEY`]
    /// values per row (and at least [`DENSE_MIN_SPAN`]) and at most [`DENSE_MAX_SPAN`], or past that
    /// [`DENSE_LARGE_SPAN_PER_KEY`] ([`dense_span_fits`]), with fewer rows in each partition than its groups can number.
    fn range(lists: &[PartitionKeys]) -> Option<(i64, usize)> {
        let group_bits = 32 - DENSE_PARTITION_BITS;
        let mut count = 0u64;
        let (mut min, mut max) = (i64::MAX, i64::MIN);
        for (keys, segments) in lists {
            let mut rows = 0u64;
            for list in std::iter::once(&keys.keys).chain(segments.iter().map(|segment| &segment.keys.keys)) {
                if list.is_empty() {
                    continue;
                }
                let words = list.words()?;
                for &word in words {
                    min = min.min(word as i64);
                    max = max.max(word as i64);
                }
                rows += words.len() as u64;
            }
            if rows >= (1u64 << group_bits) - 1 {
                return None;
            }
            count += rows;
        }
        if count == 0 {
            return None;
        }
        let span = (i128::from(max) - i128::from(min) + 1) as u128;
        if !dense_span_fits(span, count) {
            return None;
        }
        Some((min, span as usize))
    }

    /// Of the keys of `partitions`, all [`JoinKey::Word`]s, spanning at most [`DENSE_SPAN_PER_KEY`] values per key
    /// (and at least [`DENSE_MIN_SPAN`]) and at most [`DENSE_MAX_SPAN`], or past that [`DENSE_LARGE_SPAN_PER_KEY`].
    fn new(partitions: &[Partition]) -> Option<Self> {
        let group_bits = 32 - DENSE_PARTITION_BITS;
        let mut keys = 0u64;
        let (mut min, mut max) = (i64::MAX, i64::MIN);
        for partition in partitions {
            if partition.keys.len() as u64 >= (1u64 << group_bits) - 1 {
                return None;
            }
            // a list without keys is one of words
            let words = partition.keys.words()?;
            for word in words {
                let value = *word as i64;
                min = min.min(value);
                max = max.max(value);
                keys += 1;
            }
        }
        if keys == 0 {
            return None;
        }
        let span = (i128::from(max) - i128::from(min) + 1) as u128;
        if !dense_span_fits(span, keys) {
            return None;
        }
        let mut slots = vec![0u32; span as usize];
        for (index, partition) in partitions.iter().enumerate() {
            for (group, word) in partition.keys.words().unwrap_or_default().iter().enumerate() {
                slots[(*word as i64).wrapping_sub(min) as usize] = ((index as u32) << group_bits) | (group as u32 + 1);
            }
        }
        Some(Self { min, slots, rows: None })
    }

    /// Fills [`Self::rows`] from `partitions`, if each key has one build row.
    fn find_unique_rows(&mut self, partitions: &[Partition]) {
        if partitions
            .iter()
            .any(|partition| partition.rows.len() != partition.keys.len())
        {
            return;
        }
        let mut rows = vec![0u32; self.slots.len()];
        for partition in partitions {
            for (group, word) in partition.keys.words().unwrap_or_default().iter().enumerate() {
                rows[(*word as i64).wrapping_sub(self.min) as usize] = partition.rows(group)[0] + 1;
            }
        }
        self.rows = Some(rows);
    }

    /// Whether a build row has `word` as its key.
    #[inline]
    fn contains(&self, word: u64) -> bool {
        let at = (word as i64).wrapping_sub(self.min) as u64;
        self.slots.get(at as usize).is_some_and(|&slot| slot != 0)
    }

    #[inline]
    fn find(&self, word: u64) -> Option<(usize, usize)> {
        let group_bits = 32 - DENSE_PARTITION_BITS;
        let at = (word as i64).wrapping_sub(self.min) as u64;
        match self.slots.get(at as usize) {
            Some(&slot) if slot != 0 => Some((
                (slot >> group_bits) as usize,
                ((slot & ((1 << group_bits) - 1)) - 1) as usize,
            )),
            _ => None,
        }
    }
}

/// The distinct keys of the tables of a build side up to which [`FinishedBuild::find_all`] does not fetch ahead.
const CACHED_KEYS: usize = 1 << 16;

impl FinishedBuild {
    /// Gives the rows of a build side of at most `rows` as dictionaries from here on.
    fn make_dictionaries(&mut self, rows: usize) {
        // a cache stands for the rows of a dictionary's child, so the columns must be those themselves
        let columns = self.data.columns();
        if self.dictionaries.is_empty()
            && (1..=rows).contains(&self.count)
            && columns.iter().all(|column| column.vector_type() == VectorType::Flat)
        {
            self.dictionaries = columns.iter().map(|_| DictionaryHashes::new(self.count)).collect();
        }
    }

    /// The lookup of a build of few keys ([`FEW_KEYS`]).
    fn few(&self) -> Option<&KeyLookup> {
        self.few.get_or_init(|| few_words(&self.partitions)).as_ref()
    }

    /// Rows `rows` of the build side, as dictionaries of the build columns. Of a small build side those have a cache,
    /// by which what reads them above works once per build row. The VARCHAR columns of a larger one are gathered into
    /// vectors of their own (`TupleDataCollection::Gather`), so that what reads the strings, such as a grouping that
    /// hashes, matches and copies them, reads them in order rather than all over the build side. Those of `unread`
    /// stay dictionaries: nothing reads them, and gathering them reads the build side at a random place for each row.
    fn build_rows(&self, rows: Vec<u32>, unread: &[bool]) -> DataChunk {
        let mut chunk = PhysicalJoin::rows_of(&self.data, rows);
        let count = chunk.len();
        if !self.dictionaries.is_empty() {
            for (column, cache) in chunk.columns_mut().iter_mut().zip(&self.dictionaries) {
                column.set_dictionary_hashes(cache.clone());
            }
            return chunk;
        }
        for (at, column) in chunk.columns_mut().iter_mut().enumerate() {
            if column.physical_type() == PhysicalType::Varchar && !unread.get(at).is_some_and(|&unread| unread) {
                column.flatten(count);
            }
        }
        chunk
    }

    fn find_hashed(&self, hash: u64, key: &JoinKey) -> Option<(usize, usize)> {
        // the hash picks the partition and the slot in its table both
        let partition = if self.partitioned { partition_of_hash(hash) } else { 0 };
        self.partitions[partition]
            .group(hash, key)
            .map(|group| (partition, group))
    }

    /// The build row of each string of `vector`, `u32::MAX` for one without, of a build whose keys have one row each:
    /// each string is looked up as it is read, with no key, hash or group of it kept.
    fn unique_string_rows(&self, vector: &Vector, count: usize) -> Vec<u32> {
        let format = vector.to_unified(count);
        let strings = format.data::<StringT>();
        let find = |row: usize| {
            let index = format.sel.get(row);
            if !format.validity.is_valid(index) {
                return None;
            }
            let string = &strings[index];
            let key = match string.inlined_words() {
                // [`pack_short_string`], from the words the string is
                Some((head, _)) if string.len() <= 7 => JoinKey::Word((head << 8) | string.len() as u64),
                _ => {
                    let bytes = format.str_at(row);
                    pack_string(bytes).map_or_else(|| JoinKey::Row(RowKey::from_bytes(bytes)), JoinKey::Quad)
                }
            };
            // short strings whose words are close together are in an array, and then in no table
            if let (Some(dense), JoinKey::Word(word)) = (&self.dense, &key) {
                let (partition, group) = dense.find(*word)?;
                return Some(self.partitions[partition].rows[group]);
            }
            let hash = key_hash(&key);
            let partition = &self.partitions[if self.partitioned { partition_of_hash(hash) } else { 0 }];
            partition.group(hash, &key).map(|group| partition.rows[group])
        };
        (0..count).map(|row| find(row).unwrap_or(u32::MAX)).collect()
    }

    /// [`Self::find`] of each key, a window of them at a time: the slots of a window's keys, then the keys of
    /// its candidate groups, are fetched for all of its rows first, so that their reads from memory overlap rather than wait one by one.
    fn find_all(&self, keys: &[Option<JoinKey>]) -> Vec<Option<(usize, usize)>> {
        const WINDOW: usize = 32;
        if let Some(dense) = &self.dense {
            return keys
                .iter()
                .map(|key| match key {
                    Some(JoinKey::Word(word)) => dense.find(*word),
                    Some(key) => self.find_hashed(key_hash(key), key),
                    None => None,
                })
                .collect();
        }
        let hashes: Vec<u64> = keys.iter().map(|key| key.as_ref().map_or(0, key_hash)).collect();
        if self.cached {
            return keys
                .iter()
                .zip(hashes)
                .map(|(key, hash)| key.as_ref().and_then(|key| self.find_hashed(hash, key)))
                .collect();
        }
        let partition_of = |hash| &self.partitions[if self.partitioned { partition_of_hash(hash) } else { 0 }];
        let mut groups = Vec::with_capacity(keys.len());
        for (keys, hashes) in keys.chunks(WINDOW).zip(hashes.chunks(WINDOW)) {
            for (key, &hash) in keys.iter().zip(hashes) {
                if key.is_some() {
                    partition_of(hash).table.prefetch(hash);
                }
            }
            for (key, &hash) in keys.iter().zip(hashes) {
                if key.is_some() {
                    let partition = partition_of(hash);
                    // the first candidate is fetched, and taken to end the search
                    let _ = partition.table.find(hash, |group| {
                        partition.keys.prefetch(group);
                        true
                    });
                }
            }
            groups.extend(
                keys.iter()
                    .zip(hashes)
                    .map(|(key, &hash)| key.as_ref().and_then(|key| self.find_hashed(hash, key))),
            );
        }
        groups
    }

    /// [`Self::find_all`] of integer keys as their words, of a build whose keys are [`JoinKey::Word`]s that are not in
    /// an array ([`DenseKeys`]): gives `each` the partition and the group of each row's key in turn, with no
    /// [`JoinKey`] made. The reads of a block of rows go out together: first those of their slots, then those of the
    /// keys and the rows of the groups the slots name.
    fn find_words(&self, words: &[Option<u64>], mut each: impl FnMut(Option<(usize, usize)>)) {
        const BLOCK: usize = 64;
        let partition_of = |hash| if self.partitioned { partition_of_hash(hash) } else { 0 };
        let find = |partition: usize, hash: u64, word: u64| {
            let Partition { table, keys, .. } = &self.partitions[partition];
            let keys = keys.words().unwrap_or_default();
            table.find(hash, |group| keys[group] == word).ok()
        };
        if self.cached {
            for word in words {
                each(word.and_then(|word| {
                    let hash = hash_word(word);
                    let partition = partition_of(hash);
                    find(partition, hash, word).map(|group| (partition, group))
                }));
            }
            return;
        }
        let mut hashes = [0; BLOCK];
        // the group whose slot has the hash's upper half: nearly always that of the key, if it has one
        let mut likely = [None; BLOCK];
        for words in words.chunks(BLOCK) {
            for (hash, word) in hashes.iter_mut().zip(words) {
                if let Some(word) = word {
                    *hash = hash_word(*word);
                    self.partitions[partition_of(*hash)].table.prefetch(*hash);
                }
            }
            for ((likely, &hash), word) in likely.iter_mut().zip(&hashes).zip(words) {
                *likely = word.and_then(|_| {
                    let partition = &self.partitions[partition_of(hash)];
                    let group = partition.table.find(hash, |_| true).ok()?;
                    partition.keys.prefetch(group);
                    partition.prefetch_offsets(group);
                    Some(group)
                });
            }
            for ((&likely, &hash), word) in likely.iter().zip(&hashes).zip(words) {
                each(word.zip(likely).and_then(|(word, group)| {
                    let partition = partition_of(hash);
                    let keys = self.partitions[partition].keys.words().unwrap_or_default();
                    if keys[group] == word {
                        return Some((partition, group));
                    }
                    find(partition, hash, word).map(|group| (partition, group))
                }));
            }
        }
    }

    /// Asks for what [`Partition::rows`] reads for the probe rows ahead of `row`, whose groups are `groups`: where
    /// the rows of the group of a row further on are, and the rows of the group of one nearer, whose place was asked
    /// for before. Probe rows find groups all over the table, and the reads overlap so.
    #[inline]
    fn prefetch_chains(&self, groups: &[Option<(usize, usize)>], row: usize) {
        const AHEAD: usize = 16;
        if let Some(&Some((partition, group))) = groups.get(row + 2 * AHEAD) {
            self.partitions[partition].prefetch_offsets(group);
        }
        if let Some(&Some((partition, group))) = groups.get(row + AHEAD) {
            self.partitions[partition].prefetch_rows(group);
        }
    }

    /// Once the probe is done: flags the build rows whose keys it marked, on up to `threads` threads the first time.
    fn settle_marks(&self, threads: usize) -> Result<()> {
        let Some(marks) = &self.marks else { return Ok(()) };
        if marks.settled.get().is_some() {
            return Ok(());
        }
        let threads = if self.count < MIN_PARALLEL_BUILD_ROWS {
            1
        } else {
            threads
        };
        super::workers::parts(threads, self.partitions.len(), |index| {
            let partition = &self.partitions[index];
            for (group, &word) in partition.keys.words().unwrap_or_default().iter().enumerate() {
                if marks.has(word) {
                    partition.rows(group).iter().for_each(|&row| self.set_matched(row));
                }
            }
            Ok(())
        })?;
        // (another thread that did the same meanwhile set the same flags)
        let _ = marks.settled.set(());
        Ok(())
    }

    fn set_matched(&self, row: u32) {
        let flag = &self.matched[row as usize];
        // a load first, so that threads do not keep writing the same cache line
        if !flag.load(Ordering::Relaxed) {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

/// The keys of a partition: those in the build, and those threads handed over after them.
type PartitionKeys = (KeyRows, Vec<KeySegment>);

/// Keys of one size, the hash and the row of each, and where the rows of the list start.
type ItemList<K> = (Vec<K>, Vec<u64>, Vec<u32>, u32);

/// The keys of a partition that one thread handed over, by their row among its rows, which start at `first`.
#[derive(Debug)]
struct KeySegment {
    keys: KeyRows,
    first: u32,
}

impl KeySegment {
    fn append_to(self, keys: &mut KeyRows) {
        let first = self.first;
        keys.reserve(self.keys.len());
        for (key, hash, row) in self.keys.into_iter() {
            keys.push(key, hash, row + first);
        }
    }
}

/// What a thread sinks into the build side: its rows, and their keys already in the partitions of their hash, each
/// with its row among the thread's, so that handing them over to the build only adds where the rows start.
#[derive(Debug)]
struct LocalBuild {
    /// the rows, copied in as they come, as C++ appends them to the blocks of its rows: not the chunks, which would
    /// keep what they slice, and be freed together at the end, leaving room the allocator does not give back. They are
    /// in blocks, as they are copied once more anyway, to the columns of the build: a column that grew would be copied
    /// each time it does
    blocks: Vec<BuildBlock>,
    /// how many chunks came
    chunks: usize,
    rows: usize,
    /// what its rows take of the memory limit
    bytes: usize,
    /// of `bytes`, what the join took from the limit already, as the chunks came in
    charged: usize,
    keys: Vec<KeyRows>,
    has_null_key: bool,
    /// the keys this thread sent, for a join whose build rows only say that their key is there
    /// ([`PhysicalJoin::keys_only`]): a row of a key it sent before is left out
    distinct: Option<DistinctKeys>,
    /// the partitions whose rows went to files, a bit each, and how many rows did ([`PhysicalJoin::route`])
    spilled: u64,
    spilled_rows: usize,
}

/// Some of the rows of a [`LocalBuild`], one after another.
#[derive(Debug)]
struct BuildBlock {
    columns: Vec<Vector>,
    /// the first of them among the rows of the build
    first: usize,
    rows: usize,
    /// how many rows it has room for
    room: usize,
}

impl LocalBuild {
    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            chunks: 0,
            rows: 0,
            bytes: 0,
            charged: 0,
            keys: (0..PARTITIONS).map(|_| KeyRows::default()).collect(),
            has_null_key: false,
            distinct: None,
            spilled: 0,
            spilled_rows: 0,
        }
    }

    fn push(&mut self, chunk: &DataChunk, keys: Vec<BuildKey>) {
        let first = self.push_rows(chunk);
        for (row, key) in keys.into_iter().enumerate() {
            match key {
                Some((partition, hash, key)) => self.keys[partition].push(key, hash, (first + row) as u32),
                None => self.has_null_key = true,
            }
        }
    }

    /// Copies the rows of `chunk`, whose keys the caller adds, and gives the first's place.
    fn push_rows(&mut self, chunk: &DataChunk) -> usize {
        self.bytes += estimated_bytes(chunk) + chunk.len() * BYTES_PER_KEY;
        let first = self.rows;
        let full = |block: &BuildBlock| block.room - block.rows < chunk.len();
        if self.blocks.last().is_none_or(full) {
            // as many rows as there are, so that few rows take little room and many come in few blocks
            let room = first.clamp(STANDARD_VECTOR_SIZE, BUILD_BLOCK_ROWS).max(chunk.len());
            let with_room = |column: &Vector| Vector::with_room(column.logical_type().clone(), room);
            self.blocks.push(BuildBlock {
                columns: chunk.columns().iter().map(with_room).collect(),
                first,
                rows: 0,
                room,
            });
        }
        let block = self.blocks.last_mut().expect("just pushed");
        for (target, source) in block.columns.iter_mut().zip(chunk.columns()) {
            target.copy_range_from(source, 0, chunk.len(), block.rows, StringCopy::Reference);
        }
        block.rows += chunk.len();
        self.rows += chunk.len();
        self.chunks += 1;
        first
    }

    /// Takes the rows, as one chunk.
    fn take_rows(&mut self) -> DataChunk {
        let mut blocks = std::mem::take(&mut self.blocks);
        if blocks.len() == 1 {
            return DataChunk::from_columns(blocks.remove(0).columns, self.rows);
        }
        let types = blocks.first().map_or(&[][..], |block| &block.columns);
        let mut columns: Vec<Vector> = types
            .iter()
            .map(|column| Vector::with_room(column.logical_type().clone(), self.rows))
            .collect();
        for block in &blocks {
            for (target, source) in columns.iter_mut().zip(&block.columns) {
                target.copy_range_from(source, 0, block.rows, block.first, StringCopy::Reference);
            }
        }
        DataChunk::from_columns(columns, self.rows)
    }
}

/// The keys a thread sent to the build of a SEMI, ANTI or MARK join on equalities, whose probe only asks whether a
/// key is there: a row of a key that was sent adds nothing but the copy of its row and its key. Q14's INTERSECT builds
/// from 860,000 rows of a few thousand keys. Keys that repeat little would only cost the lookups: it stops once a
/// sample of rows has more than half of them distinct, or there are many keys.
#[derive(Debug, Default)]
struct DistinctKeys {
    table: hashbrown::HashTable<JoinKey>,
    /// the rows looked at
    rows: usize,
    off: bool,
}

impl DistinctKeys {
    /// The rows looked at before it may stop for keys that repeat little.
    const SAMPLE: usize = 4 * STANDARD_VECTOR_SIZE;
    /// The most keys it keeps.
    const MAX_KEYS: usize = 1 << 16;

    /// The rows of `keys` whose key was not sent before, which then counts as sent; `None` for all of them.
    fn new_rows(&mut self, keys: &[BuildKey]) -> Option<Vec<u32>> {
        if self.off {
            return None;
        }
        let mut rows = Vec::with_capacity(keys.len());
        for (row, key) in keys.iter().enumerate() {
            let new = match key {
                // all of them: a multi-column MARK join compares each with the probe rows it found no match for, a
                // column at a time (`refine_marks`), and rows with a NULL key differ in their other columns
                None => true,
                Some((_, hash, key)) => {
                    let hash = *hash;
                    match self.table.entry(hash, |sent| sent == key, key_hash) {
                        hashbrown::hash_table::Entry::Occupied(_) => false,
                        hashbrown::hash_table::Entry::Vacant(slot) => {
                            slot.insert(key.clone());
                            true
                        }
                    }
                }
            };
            if new {
                rows.push(row as u32);
            }
        }
        self.rows += keys.len();
        if self.table.len() > Self::MAX_KEYS || (self.rows >= Self::SAMPLE && self.table.len() * 2 > self.rows) {
            self.off = true;
            self.table = hashbrown::HashTable::new();
        }
        (rows.len() < keys.len()).then_some(rows)
    }
}

/// What a thread probing a join keeps between calls.
#[derive(Default)]
struct JoinProbeState {
    /// the build side, which the thread asks the join for once and not for each chunk
    build: Option<Arc<FinishedBuild>>,
    probe: Option<Probe>,
    /// the rows of the input chunk that are probed now, when others went to a file
    input: Option<DataChunk>,
}

/// Where the join is as a source.
#[derive(Default)]
struct JoinSource {
    /// the next build row in memory to look at for being unmatched
    next: usize,
    /// whether the build rows in memory are done
    memory_done: bool,
    /// the spilled partitions still to join
    pending: Option<Vec<PendingPartition>>,
    active: Option<ActivePartition>,
}

/// A spilled partition still to join: its build rows and probe rows, and how many times it was split
/// ([`MAX_SPLITS`]). A part of a split partition may have probe rows and no build rows.
struct PendingPartition {
    build: Option<SpillFile>,
    probe: Option<SpillFile>,
    splits: u32,
}

/// The morsels of a join as a parallel source: ranges of the build rows in memory, then the spilled partitions.
struct SpilledMorsels {
    /// how many morsels the build rows in memory are
    memory: usize,
    /// how many of them are not done yet
    memory_left: AtomicUsize,
    /// each spilled partition and its build rows, until a thread takes them
    spilled: Vec<(usize, Mutex<Option<SpillFile>>)>,
    /// the probe rows of each partition, taken from their files by the first thread that joins a partition
    probes: Mutex<Option<Vec<Option<SpillFile>>>>,
}

/// What [`PhysicalHashJoin::load_partition`] made of a partition's build rows: them in memory, or, when the pool had
/// no room for them all, the chunks it read and the rest of the file, to split the partition.
enum LoadedPartition {
    Whole(Box<FinishedBuild>, Held),
    TooLarge(Vec<DataChunk>, super::temporary::SpillReader),
}

/// A spilled partition being joined.
struct ActivePartition {
    build: FinishedBuild,
    probe: Option<super::temporary::SpillReader>,
    input: Option<DataChunk>,
    state: JoinProbeState,
    /// the next build row to look at for being unmatched
    next: usize,
    /// what the build side takes of the memory limit
    _memory: Held,
}

/// Where probing the current input chunk is.
struct Probe {
    /// per input row, the partition and the group of its key (empty without keys)
    groups: Vec<Option<(usize, usize)>>,
    row: usize,
    /// the next candidate of `row`
    candidate: usize,
    /// whether each input row found a match
    found: Vec<bool>,
    /// MARK: whether the predicate was NULL for a pair of each input row
    nulls: Vec<bool>,
    /// SINGLE: the build row of each input row
    single: Vec<Option<u32>>,
    /// a range join: the keys of each input row
    range_keys: Vec<Option<[u64; 2]>>,
    /// a range join: the build rows `row` matches, once looked up: positions of the sorted
    /// build side for a piecewise merge join, build rows for an IE join
    current: Vec<u32>,
    current_run: std::ops::Range<usize>,
    current_row: Option<usize>,
}

impl PhysicalJoin {
    pub fn new(
        types: Vec<LogicalType>,
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        predicate: Option<BoundExpr>,
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        let build = JoinBuild::new(children[1].types());
        // the keys are computed again for rows that come back from a file
        let spill = (!conditions.is_empty()
            && conditions
                .iter()
                .all(|c| parallel_expression(&c.left) && parallel_expression(&c.right))
            && can_serialize(children[0].types())
            && can_serialize(children[1].types()))
        .then(|| JoinSpill {
            build: PartitionedSpill::new(PARTITIONS, MemoryTag::HashTable),
            probe: PartitionedSpill::new(PARTITIONS, MemoryTag::HashTable),
            build_files: Mutex::default(),
            loading: Mutex::default(),
            unloaded: Condvar::new(),
        });
        Self {
            types,
            join_type,
            conditions,
            predicate,
            children,
            build: SleepingMutex::new(build),
            finished: Mutex::default(),
            facts: OnceLock::new(),
            error_on_multiple_rows: false,
            spill,
            memory: OperatorMemory::new(MemoryTag::HashTable),
            range: Vec::new(),
            bounds: Vec::new(),
            operator_name: None,
            logger: crate::logging::current_file_logger(),
            unread: Vec::new(),
            group_repeats: 0,
        }
    }

    /// `PlanComparisonJoin` for the operator the optimizer picked: the comparisons each operator
    /// does not run itself are checked on the pairs, with the predicate.
    pub fn for_algorithm(
        types: Vec<LogicalType>,
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        predicate: Option<BoundExpr>,
        algorithm: JoinAlgorithm,
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        let bounds: Vec<_> = conditions
            .iter()
            .filter_map(|c| c.bound.clone().map(|bound| (c.right.clone(), bound)))
            .collect();
        let mut join = Self::for_algorithm_unbounded(types, join_type, conditions, predicate, algorithm, children);
        join.bounds = bounds;
        join
    }

    fn for_algorithm_unbounded(
        types: Vec<LogicalType>,
        join_type: JoinType,
        mut conditions: Vec<JoinCondition>,
        predicate: Option<BoundExpr>,
        algorithm: JoinAlgorithm,
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        let left_width = children[0].types().len();
        // `RewriteJoinCondition`: the right side of a pair comes after its left side
        let pair_predicate = |conditions: Vec<JoinCondition>, predicate: Option<BoundExpr>| {
            let mut expressions: Vec<BoundExpr> = conditions
                .into_iter()
                .map(|c| {
                    let mut right = c.right;
                    right.walk_mut(&mut |e| {
                        if let BoundExprKind::Reference(index) = &mut e.kind {
                            *index += left_width;
                        }
                    });
                    BoundExpr::new(
                        BoundExprKind::Comparison {
                            op: c.comparison,
                            left: Box::new(c.left),
                            right: Box::new(right),
                        },
                        LogicalType::BOOLEAN,
                    )
                })
                .collect();
            expressions.extend(predicate);
            (!expressions.is_empty()).then(|| crate::optimizer::conjunction_of(expressions))
        };
        match algorithm {
            JoinAlgorithm::Hash => {
                reorder_conditions(&mut conditions);
                let (keys, others): (Vec<_>, Vec<_>) = conditions.into_iter().partition(JoinCondition::is_equality);
                let predicate = pair_predicate(others, predicate);
                Self::new(types, join_type, keys, predicate, children)
            }
            JoinAlgorithm::NestedLoop => {
                reorder_conditions(&mut conditions);
                let predicate = pair_predicate(conditions, predicate);
                let mut join = Self::new(types, join_type, Vec::new(), predicate, children);
                join.operator_name = Some("NESTED_LOOP_JOIN");
                join
            }
            JoinAlgorithm::PiecewiseMerge | JoinAlgorithm::IeJoin => {
                range_order(&mut conditions);
                let looked_up = if algorithm == JoinAlgorithm::IeJoin { 2 } else { 1 };
                let rest = conditions.split_off(looked_up);
                let predicate = pair_predicate(rest, predicate);
                let mut join = Self::new(types, join_type, Vec::new(), predicate, children);
                join.range = conditions;
                join.operator_name = Some(if algorithm == JoinAlgorithm::IeJoin {
                    "IE_JOIN"
                } else {
                    "PIECEWISE_MERGE_JOIN"
                });
                join
            }
        }
    }

    /// The words of the keys of one comparison of a range join for `side` of the rows of `chunk`,
    /// `None` for a NULL.
    fn condition_words(
        condition: &JoinCondition,
        words: &RangeWords,
        chunk: &DataChunk,
        right: bool,
    ) -> Result<Vec<Option<u64>>> {
        let vector = execute(if right { &condition.right } else { &condition.left }, chunk)?;
        key_words(&vector, chunk.len(), words)
    }

    /// The words of the keys of the comparisons of a range join for the probe rows of `chunk`
    /// ([`RangeIndex::words`]), or `None` for a row with a NULL key, which matches nothing.
    fn range_keys(&self, index: Option<&RangeIndex>, chunk: &DataChunk) -> Result<Vec<Option<[u64; 2]>>> {
        match index {
            Some(index) => self.row_words(&index.words, chunk, false),
            None => Ok(vec![None; chunk.len()]),
        }
    }

    /// The words of the keys of every comparison of a range join for each row of `chunk`, of the build side if
    /// `right`, or `None` for a row with a NULL key.
    fn row_words(&self, words: &[RangeWords], chunk: &DataChunk, right: bool) -> Result<Vec<Option<[u64; 2]>>> {
        let mut keys = vec![Some([0; 2]); chunk.len()];
        for (at, (condition, words)) in self.range.iter().zip(words).enumerate() {
            for (key, word) in keys
                .iter_mut()
                .zip(Self::condition_words(condition, words, chunk, right)?)
            {
                match (key.as_mut(), word) {
                    (Some(key), Some(word)) => key[at] = word,
                    _ => *key = None,
                }
            }
        }
        Ok(keys)
    }

    /// The range index of the build rows of `data`.
    fn range_index(&self, data: &DataChunk, count: usize) -> Result<RangeIndex> {
        let chunks = || {
            (0..count).step_by(STANDARD_VECTOR_SIZE).map(move |start| {
                let end = (start + STANDARD_VECTOR_SIZE).min(count);
                Self::rows_of(data, (start as u32..end as u32).collect())
            })
        };
        let mut words = Vec::with_capacity(self.range.len());
        for condition in &self.range {
            if direct_words(&condition.left.return_type, &condition.right.return_type) {
                words.push(RangeWords::Direct);
                continue;
            }
            let mut distinct = Vec::new();
            for chunk in chunks() {
                let vector = execute(&condition.right, &chunk)?;
                let unified = vector.to_unified(chunk.len());
                let row_keys = create_row_keys(&[&vector], chunk.len())?;
                distinct.extend(
                    row_keys
                        .into_iter()
                        .enumerate()
                        .filter(|(row, _)| unified.is_valid(*row))
                        .map(|(_, key)| key),
                );
            }
            distinct.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            distinct.dedup_by(|a, b| a.as_bytes() == b.as_bytes());
            words.push(RangeWords::Ranks(distinct));
        }
        // the words of a build key are its odd rank, or the value itself
        let mut entries: Vec<(u64, u64, u32)> = Vec::with_capacity(count);
        let mut start = 0u32;
        for chunk in chunks() {
            let len = chunk.len();
            let keys = self.row_words(&words, &chunk, true)?;
            for (row, key) in keys.into_iter().enumerate() {
                if let Some([first, second]) = key {
                    entries.push((first, second, start + row as u32));
                }
            }
            start += len as u32;
        }
        entries.sort_unstable_by_key(|&(first, _, row)| (first, row));
        let rows = entries.iter().map(|e| e.2).collect();
        let first = entries.iter().map(|e| e.0).collect();
        let second = (self.range.len() > 1).then(|| SecondIndex::new(entries.iter().map(|e| e.1).collect()));
        Ok(RangeIndex {
            rows,
            first,
            second,
            words,
        })
    }

    /// The build rows that `keys`, the words of a probe row, match: the positions of the sorted
    /// build side it gives for one comparison, and in `out` for two.
    fn range_candidates(&self, index: &RangeIndex, keys: &[u64; 2], out: &mut Vec<u32>) -> std::ops::Range<usize> {
        out.clear();
        let run = matching_run(&index.first, self.range[0].comparison, keys[0]);
        match &index.second {
            None => run,
            Some(second) => {
                second.find(run, self.range[1].comparison, keys[1], out);
                for position in out.iter_mut() {
                    *position = index.rows[*position as usize];
                }
                0..0
            }
        }
    }

    /// Whether the join emits build rows after the probe: those nothing matched, or for RIGHT
    /// SEMI those something did.
    fn emits_build_rows(&self) -> bool {
        matches!(
            self.join_type,
            JoinType::Right | JoinType::Outer | JoinType::RightSemi | JoinType::RightAnti
        )
    }

    fn finished(&self) -> Result<Arc<FinishedBuild>> {
        let finished = self.finished.lock().clone();
        finished.ok_or_else(|| Error::new(ErrorKind::Internal, "a join has no build side to probe"))
    }

    /// The probe is over, and the build rows in memory that come after it are out: they go, and so does what they take
    /// of the memory limit. The spilled partitions, which threads read back next, then have all of it (as C++'s
    /// `PrepareExternalFinalize` resets the hash table before the next partitions).
    fn let_go(&self) {
        let finished = self.finished.lock().take();
        if finished.is_some() {
            drop(finished);
            self.memory.finish();
            if self.facts.get().is_some_and(|facts| facts.gives_back) {
                pintaildb_common::alloc::give_back_freed();
            }
        }
    }

    /// Whether a build row only says that its key is there: the join emits no build rows, and its conditions are all
    /// equalities that make its key, with nothing else to compare a probe row with.
    fn keys_only(&self) -> bool {
        matches!(self.join_type, JoinType::Semi | JoinType::Anti | JoinType::Mark)
            && !self.conditions.is_empty()
            && self.conditions.iter().all(JoinCondition::is_equality)
            && self.range.is_empty()
            && self.predicate.is_none()
            && !self.error_on_multiple_rows
    }

    /// The keys of the build rows of `chunk`.
    fn build_keys(&self, chunk: &DataChunk, partitioned: bool) -> Result<Vec<BuildKey>> {
        if self.conditions.is_empty() {
            return Ok(Vec::new());
        }
        let keys = self.keys(chunk, |c| &c.right)?;
        Ok(keys
            .into_iter()
            .map(|key| {
                key.map(|key| {
                    let hash = key_hash(&key);
                    (if partitioned { partition_of_hash(hash) } else { 0 }, hash, key)
                })
            })
            .collect())
    }

    /// Adds `chunk`, whose keys are `keys`, to the build side: in partitions of their hash if
    /// `partitioned`. Past the memory limit, partitions go to files.
    fn append(
        &self,
        build: &mut JoinBuild,
        chunk: &DataChunk,
        mut keys: Vec<BuildKey>,
        partitioned: bool,
    ) -> Result<()> {
        if build.partitioned && !partitioned {
            for (partition, hash, _) in keys.iter_mut().flatten() {
                *partition = partition_of_hash(*hash);
            }
        }
        let Some(spill) = &self.spill else {
            let bytes = estimated_bytes(chunk) + chunk.len() * BYTES_PER_KEY;
            Self::append_rows(build, chunk, keys);
            return self.charge(build, bytes);
        };
        let mut kept = None;
        if build.spilled.iter().any(|&spilled| spilled) {
            // the rows of spilled partitions go to their files
            let mut spilled: Vec<Vec<u32>> = vec![Vec::new(); PARTITIONS];
            let mut stay = Vec::new();
            let mut stay_keys = Vec::new();
            for (row, key) in keys.into_iter().enumerate() {
                match key {
                    Some((partition, _, _)) if build.spilled[partition] => spilled[partition].push(row as u32),
                    key => {
                        stay.push(row as u32);
                        stay_keys.push(key);
                    }
                }
            }
            for (partition, rows) in spilled.into_iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
                build.spilled_rows += rows.len();
                spill.build.write(partition, &Self::rows_of(chunk, rows))?;
            }
            keys = stay_keys;
            kept = Some(Self::rows_of(chunk, stay));
        }
        let chunk = kept.as_ref().unwrap_or(chunk);
        let bytes = estimated_bytes(chunk) + chunk.len() * BYTES_PER_KEY;
        Self::append_rows(build, chunk, keys);
        self.charge(build, bytes)
    }

    /// The build rows in memory grew by `bytes`: they are taken from the limit, or partitions go to their files
    /// when the join can spill and has enough rows for it to pay; otherwise the build holds them past its part of
    /// the limit. When the pool has no room for them either, a join that can spill spills however few rows it has
    /// (the pool may be full of other data, or the build split among the partitions of an exchange); one that can't
    /// fails with the out-of-memory error.
    fn charge(&self, build: &mut JoinBuild, bytes: usize) -> Result<()> {
        match &self.spill {
            Some(_) if bytes == 0 => {}
            Some(spill) => {
                if self.memory.try_grow(bytes) {
                    build.reserved += bytes;
                } else if build.count >= MIN_SPILL_ROWS {
                    self.spill_partitions(build, spill)?;
                } else if self.memory.try_hold(bytes) {
                    build.reserved += bytes;
                } else {
                    // the pool is full: the rows, this chunk's among them, go to files instead
                    self.spill_partitions(build, spill)?;
                }
            }
            None => {
                self.memory.grow(bytes)?;
                build.reserved += bytes;
                check_buffered_rows(self.children[1].types(), build.count)?;
            }
        }
        Ok(())
    }

    /// Adds what a thread sank to the build side: its keys are in their partitions already, so while the build is held
    /// only where its rows start is added to them. Gives what its rows take of the memory limit that the join has not
    /// taken yet.
    fn hand_over(build: &mut JoinBuild, local: LocalBuild) -> usize {
        let first = build.count as u32;
        build.reserved += local.charged;
        for block in local.blocks.into_iter().filter(|block| block.rows > 0) {
            for (pending, source) in build.pending.iter_mut().zip(block.columns) {
                pending.push((source, build.count + block.first, block.rows));
            }
        }
        build.count += local.rows;
        // the keys wait to be put after the others until the build is done, on its threads
        for (segments, keys) in build.segments.iter_mut().zip(local.keys) {
            if !keys.is_empty() {
                segments.push(KeySegment { keys, first });
            }
        }
        build.has_null_key |= local.has_null_key;
        local.bytes - local.charged
    }

    /// Adds what a thread sank to the lots of a build that can spill, and, while partitions go to files, writes their
    /// rows from the lots that still have some. The build is held only to take a lot and to put it back.
    fn hand_over_lot(&self, spill: &JoinSpill, mut local: LocalBuild) -> Result<()> {
        loop {
            let spilled = self.build.lock().lots.spilled;
            local = self.route(spill, local, spilled)?;
            let mut build = self.build.lock();
            if build.lots.spilled == spilled {
                build.lots.add(local);
                self.charge_lots(&mut build.lots);
                break;
            }
        }
        loop {
            let (lot, spilled) = {
                let lots = &mut self.build.lock().lots;
                let Some(lot) = lots.take_unrouted() else {
                    return Ok(());
                };
                lots.routing += 1;
                (lot, lots.spilled)
            };
            let lot = self.route(spill, lot, spilled);
            let lots = &mut self.build.lock().lots;
            lots.routing -= 1;
            lots.add(lot?);
            self.charge_lots(lots);
        }
    }

    /// Takes what the rows of `lots` take of the memory limit from it, or has partitions go to files, as
    /// [`Self::charge`] does; not while rows of the partitions that go there are still in memory, as they give theirs
    /// back.
    fn charge_lots(&self, lots: &mut Lots) {
        let bytes = lots.bytes - lots.charged;
        if bytes == 0 || !lots.routed() {
            return;
        }
        if self.memory.try_grow(bytes) || (lots.rows < MIN_SPILL_ROWS && self.memory.try_hold(bytes)) {
            lots.charge();
        } else {
            lots.spill_largest();
        }
    }

    /// Writes the rows of `lot` in the partitions `spilled` to their files, and gives the lot with the others, their
    /// strings copied, so that what the lot held is free.
    fn route(&self, spill: &JoinSpill, mut lot: LocalBuild, spilled: u64) -> Result<LocalBuild> {
        let new = spilled & !lot.spilled;
        lot.spilled |= spilled;
        if (0..PARTITIONS).all(|p| new >> p & 1 == 0 || lot.keys[p].is_empty()) {
            return Ok(lot);
        }
        let rows = lot.take_rows();
        let mut gone = vec![false; lot.rows];
        for partition in (0..PARTITIONS).filter(|p| new >> p & 1 == 1) {
            let keys = std::mem::take(&mut lot.keys[partition]);
            for part in keys.rows.chunks(STANDARD_VECTOR_SIZE) {
                spill.build.write(partition, &Self::rows_of(&rows, part.to_vec()))?;
            }
            for &row in &keys.rows {
                gone[row as usize] = true;
            }
            lot.spilled_rows += keys.len();
        }
        let live: Vec<u32> = (0..lot.rows as u32).filter(|&row| !gone[row as usize]).collect();
        let mut new_row = vec![0u32; lot.rows];
        for (new, &old) in live.iter().enumerate() {
            new_row[old as usize] = new as u32;
        }
        for keys in &mut lot.keys {
            for row in &mut keys.rows {
                *row = new_row[*row as usize];
            }
        }
        let count = live.len();
        let bytes = (lot.bytes as u128 * count as u128 / lot.rows as u128) as usize;
        let sel = SelectionVector::from_vec(live);
        let columns = rows
            .columns()
            .iter()
            .map(|source| {
                let mut column = Vector::new(source.logical_type().clone(), count.max(1));
                column.copy_from(source, &sel, count, 0, StringCopy::Deep);
                column
            })
            .collect();
        lot.blocks = vec![BuildBlock {
            columns,
            first: 0,
            rows: count,
            room: count,
        }];
        lot.rows = count;
        lot.bytes = bytes;
        let charged = lot.charged.min(bytes);
        self.memory.release(lot.charged - charged);
        lot.charged = charged;
        Ok(lot)
    }

    /// Puts the lots of threads into `build`, once all are there.
    fn settle_lots(&self, build: &mut JoinBuild, spill: &JoinSpill) -> Result<()> {
        let lots = std::mem::take(&mut build.lots);
        if lots.lots.is_empty() {
            return Ok(());
        }
        // rows that came one chunk at a time ([`Self::sink`]) may be in the build too, with partitions of their own
        // in files: the partitions of both are then
        if lots.spilled != 0 {
            let spilled = (0..PARTITIONS).filter(|p| lots.spilled >> p & 1 == 1).collect();
            self.spill_these(build, spill, spilled)?;
        }
        let spilled = (0..PARTITIONS)
            .filter(|&p| build.spilled[p])
            .fold(0, |mask, p| mask | 1 << p);
        for lot in lots.lots {
            let lot = self.route(spill, lot, spilled)?;
            build.spilled_rows += lot.spilled_rows;
            Self::hand_over(build, lot);
        }
        Ok(())
    }

    /// Adds `chunk` to the build rows in memory, to be copied into the build columns later
    /// ([`JoinBuild::materialize`]): copying is what threads would take turns at here. Its strings stay where they
    /// are, in the buffers of the chunk, which the build columns keep.
    fn append_rows(build: &mut JoinBuild, chunk: &DataChunk, keys: Vec<BuildKey>) {
        let offset = Self::append_columns(build, chunk);
        for (row, key) in keys.into_iter().enumerate() {
            match key {
                Some((partition, hash, key)) => build.keys[partition].push(key, hash, (offset + row) as u32),
                None => build.has_null_key = true,
            }
        }
    }

    /// Adds the rows of `chunk` to the build rows in memory, as [`Self::append_rows`] does, and gives the first's
    /// place.
    fn append_columns(build: &mut JoinBuild, chunk: &DataChunk) -> usize {
        build.settle_keys();
        let offset = build.count;
        if !chunk.is_empty() {
            for (pending, source) in build.pending.iter_mut().zip(chunk.columns()) {
                pending.push((source.clone(), offset, chunk.len()));
            }
        }
        build.count += chunk.len();
        offset
    }

    /// The keys of the build rows of `chunk` as words, or `None` for a NULL, where the join is on one integer key and
    /// keeps every build row: [`Self::build_keys`] without a [`JoinKey`] and partition made for each.
    fn build_words(&self, chunk: &DataChunk) -> Result<Option<Vec<Option<u64>>>> {
        if self.conditions.is_empty() || self.keys_only() || key_kind(&self.conditions) != KeyKind::Word {
            return Ok(None);
        }
        let keys = execute(&self.conditions[0].right, chunk)?;
        Ok(Some(words_of(&keys, chunk.len())))
    }

    /// Writes the largest partitions in memory to their files, about half of the rows with keys,
    /// and keeps the rest of the build rows in their order.
    fn spill_partitions(&self, build: &mut JoinBuild, spill: &JoinSpill) -> Result<()> {
        build.materialize(false, 1);
        build.settle_keys();
        if !build.partitioned {
            for (key, hash, row) in std::mem::take(&mut build.keys[0]).into_iter() {
                build.keys[partition_of_hash(hash)].push(key, hash, row);
            }
            build.partitioned = true;
        }
        let keyed: usize = build.keys.iter().map(KeyRows::len).sum();
        let mut order: Vec<usize> = (0..PARTITIONS)
            .filter(|&p| !build.spilled[p] && !build.keys[p].is_empty())
            .collect();
        order.sort_by_key(|&p| std::cmp::Reverse(build.keys[p].len()));
        let mut moved = 0;
        order.retain(|&partition| {
            let goes = moved * 2 < keyed;
            if goes {
                moved += build.keys[partition].len();
            }
            goes
        });
        self.spill_these(build, spill, order)
    }

    /// Writes `partitions` to their files, and keeps the rest of the build rows in their order.
    fn spill_these(&self, build: &mut JoinBuild, spill: &JoinSpill, partitions: Vec<usize>) -> Result<()> {
        build.materialize(false, 1);
        build.settle_keys();
        let mut dead = vec![false; build.count];
        let mut moved = 0;
        for partition in partitions {
            let keys = std::mem::take(&mut build.keys[partition]);
            let rows = keys.rows;
            for part in rows.chunks(STANDARD_VECTOR_SIZE) {
                spill.build.write(partition, &build.rows_of(part, part.len()))?;
            }
            for &row in &rows {
                dead[row as usize] = true;
            }
            moved += rows.len();
            build.spilled[partition] = true;
            build.spilled_rows += rows.len();
        }
        if moved == 0 {
            return Ok(());
        }
        // what is left, in its order, with the rows of the keys moved to match
        let live: Vec<u32> = (0..build.count as u32).filter(|&row| !dead[row as usize]).collect();
        let mut new_row = vec![0u32; build.count];
        for (new, &old) in live.iter().enumerate() {
            new_row[old as usize] = new as u32;
        }
        let old_count = build.count;
        // more rows come in after these
        build.columns = build
            .rows_of(&live, live.len().max(STANDARD_VECTOR_SIZE))
            .columns()
            .to_vec();
        build.count = live.len();
        for keys in &mut build.keys {
            for row in keys.rows.iter_mut() {
                *row = new_row[*row as usize];
            }
        }
        let keep = (build.reserved as u128 * live.len() as u128 / old_count.max(1) as u128) as usize;
        self.memory.release(build.reserved - keep);
        build.reserved = keep;
        Ok(())
    }

    /// The build side, done.
    /// The build side with its tables. `marks_keys`: the probe only marks the keys it has ([`Self::marks_keys`]).
    fn finish_build(
        build: &mut JoinBuild,
        threads: usize,
        total_count: usize,
        has_null_key: bool,
        marks_keys: bool,
    ) -> FinishedBuild {
        build.materialize(true, threads);
        let apart = build.apart;
        let count = build.count;
        let keys = std::mem::take(&mut build.keys);
        let segments = std::mem::replace(&mut build.segments, (0..PARTITIONS).map(|_| Vec::new()).collect());
        let lists: Vec<PartitionKeys> = keys.into_iter().zip(segments).collect();
        let (partitions, mut dense) = match DenseKeys::range(&lists) {
            Some((min, span)) => {
                let slots: Vec<AtomicU32> = (0..span).map(|_| AtomicU32::new(0)).collect();
                let partitions = Self::partitions(lists, threads, |index, keys| {
                    Partition::new_dense(keys, index, min, &slots)
                });
                let slots = slots.into_iter().map(AtomicU32::into_inner).collect();
                let dense = DenseKeys { min, slots, rows: None };
                (partitions, Some(dense))
            }
            None => {
                let partitions = Self::partitions(lists, threads, |_, keys| Partition::new(keys, apart));
                let dense = DenseKeys::new(&partitions);
                (partitions, dense)
            }
        };
        let keys: usize = partitions.iter().map(|partition| partition.keys.len()).sum();
        let marks = dense.as_ref().filter(|_| marks_keys).map(KeyMarks::new);
        if let Some(dense) = &mut dense
            && marks.is_none()
        {
            dense.find_unique_rows(&partitions);
        }
        let data = DataChunk::from_columns(std::mem::take(&mut build.columns), count);
        let mut finished = FinishedBuild {
            data,
            count,
            dictionaries: Vec::new(),
            partitions,
            cached: keys <= CACHED_KEYS,
            partitioned: build.partitioned,
            has_null_key,
            matched: (0..count).map(|_| AtomicBool::new(false)).collect(),
            marks,
            spilled: std::mem::take(&mut build.spilled),
            total_count,
            range: None,
            mark_keys: OnceLock::new(),
            dense,
            few: OnceLock::new(),
        };
        finished.make_dictionaries(DICTIONARY_ROWS);
        finished
    }

    /// Reads a spilled partition's build rows into memory and builds its table: [`LoadedPartition::Whole`]; or, when
    /// the pool has no room for them and the partition may be split again, gives back what it read
    /// ([`LoadedPartition::TooLarge`]). No build file is a partition with probe rows only, whose table is empty.
    /// `memory` is what was taken for it already ([`Loading::start`]).
    fn load_partition(&self, file: Option<SpillFile>, splits: u32, mut memory: Held) -> Result<LoadedPartition> {
        let may_split = splits < MAX_SPLITS && !self.conditions.is_empty();
        let forced = may_split && current().forces_spill();
        let mut chunks = Vec::new();
        let mut counted = 0;
        if let Some(file) = file {
            let mut reader = file.into_reader()?;
            while let Some(chunk) = reader.next_chunk()? {
                counted += estimated_bytes(&chunk) + chunk.len() * BYTES_PER_KEY;
                chunks.push(chunk);
                let bytes = counted.saturating_sub(memory.bytes());
                let too_large = if may_split {
                    !memory.try_grow(bytes) || (forced && counted > FORCED_SPLIT_BYTES)
                } else {
                    memory.grow(bytes, &self.memory)?;
                    false
                };
                if too_large {
                    // what it read goes to files again, and its memory back to the pool meanwhile
                    drop(memory);
                    return Ok(LoadedPartition::TooLarge(chunks, reader));
                }
            }
        }
        let mut build = JoinBuild::new(self.children[1].types());
        build.apart = true;
        for chunk in chunks {
            let keys = self.build_keys(&chunk, false)?;
            Self::append_rows(&mut build, &chunk, keys);
        }
        let facts = self.facts.get().expect("the build side was finished");
        let mut finished = Self::finish_build(&mut build, 1, facts.total_count, facts.has_null_key, self.marks_keys());
        finished.spilled = vec![false; PARTITIONS];
        Ok(LoadedPartition::Whole(Box::new(finished), memory))
    }

    /// Splits a partition whose build rows don't fit in the pool into [`PARTITIONS`] parts by the next bits of its
    /// keys' hash, both its build rows (`loaded`, then the rest of the file) and its probe rows, so that each part
    /// joins on its own: rows of different parts have different keys. Rows that can match nothing (a NULL key) go
    /// to the first part, where they are emitted as they would have been.
    fn split_partition(
        &self,
        loaded: Vec<DataChunk>,
        mut rest: super::temporary::SpillReader,
        probe: Option<SpillFile>,
        splits: u32,
    ) -> Result<Vec<PendingPartition>> {
        let split = |chunk: &DataChunk, keys: Vec<Option<JoinKey>>, files: &PartitionedSpill| -> Result<()> {
            let mut parts: Vec<Vec<u32>> = vec![Vec::new(); PARTITIONS];
            for (row, key) in keys.iter().enumerate() {
                let part = key.as_ref().map_or(0, |key| split_of_hash(key_hash(key), splits + 1));
                parts[part].push(row as u32);
            }
            for (part, rows) in parts.into_iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
                files.write(part, &Self::rows_of(chunk, rows))?;
            }
            Ok(())
        };
        let builds = PartitionedSpill::new(PARTITIONS, MemoryTag::HashTable);
        for chunk in loaded {
            split(&chunk, self.keys(&chunk, |c| &c.right)?, &builds)?;
        }
        while let Some(chunk) = rest.next_chunk()? {
            split(&chunk, self.keys(&chunk, |c| &c.right)?, &builds)?;
        }
        let probes = PartitionedSpill::new(PARTITIONS, MemoryTag::HashTable);
        if let Some(probe) = probe {
            let mut reader = probe.into_reader()?;
            while let Some(chunk) = reader.next_chunk()? {
                split(&chunk, self.keys(&chunk, |c| &c.left)?, &probes)?;
            }
        }
        Ok(builds
            .take()?
            .into_iter()
            .zip(probes.take()?)
            .filter(|(build, probe)| build.is_some() || probe.is_some())
            .map(|(build, probe)| PendingPartition {
                build,
                probe,
                splits: splits + 1,
            })
            .collect())
    }

    /// Whether the join gives the build rows by whether they found a match, on one integer key and nothing else: all it
    /// needs of a probe row is its key.
    fn marks_keys(&self) -> bool {
        matches!(self.join_type, JoinType::RightSemi | JoinType::RightAnti)
            && self.predicate.is_none()
            && self.range.is_empty()
            && !self.conditions.is_empty()
            && key_kind(&self.conditions) == KeyKind::Word
    }

    /// The next build rows of `build` to emit after the probe from row `next` on: those nothing
    /// matched, or for RIGHT SEMI those something did.
    fn build_rows_chunk(&self, build: &FinishedBuild, next: &mut usize) -> Result<Option<DataChunk>> {
        build.settle_marks(1)?;
        Ok(self.build_rows_chunk_until(build, next, build.count))
    }

    /// [`Self::build_rows_chunk`] of the build rows before `end`.
    fn build_rows_chunk_until(&self, build: &FinishedBuild, next: &mut usize, end: usize) -> Option<DataChunk> {
        let wanted = self.join_type == JoinType::RightSemi;
        let mut rows = Vec::new();
        while *next < end && rows.len() < STANDARD_VECTOR_SIZE {
            if build.matched[*next].load(Ordering::Relaxed) == wanted {
                rows.push(*next as u32);
            }
            *next += 1;
        }
        if rows.is_empty() {
            return None;
        }
        let count = rows.len();
        let right = build.build_rows(rows, &self.unread);
        if matches!(self.join_type, JoinType::RightSemi | JoinType::RightAnti) {
            return Some(right);
        }
        let mut columns: Vec<Vector> = self.children[0]
            .types()
            .iter()
            .map(|t| Vector::constant_null(t.clone()))
            .collect();
        columns.extend_from_slice(right.columns());
        Some(DataChunk::from_columns(columns, count))
    }

    /// Joins spilled partition `position` of `state` on this thread, giving what it outputs to `emit`.
    fn join_spilled_morsel(
        &self,
        state: &SpilledMorsels,
        position: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        let spill = self.spill.as_ref().expect("spilled partitions come from spilling");
        let (partition, build) = &state.spilled[position];
        let build = build.lock().take();
        let probe = {
            let mut probes = state.probes.lock();
            if probes.is_none() {
                *probes = Some(spill.probe.take()?);
            }
            probes.as_mut().expect("just taken")[*partition].take()
        };
        let mut pending = vec![PendingPartition {
            build,
            probe,
            splits: 0,
        }];
        while let Some(PendingPartition { build, probe, splits }) = pending.pop() {
            pintaildb_common::interrupt::check()?;
            if probe.is_none() && !self.emits_build_rows() {
                continue;
            }
            // (dropped after what the partition holds, in reverse order)
            let mut memory = current().held(MemoryTag::HashTable);
            let _loading = Loading::start(spill, &mut memory, build.as_ref().map_or(0, loading_bytes))?;
            let (build, _memory) = match self.load_partition(build, splits, memory)? {
                LoadedPartition::Whole(build, memory) => (*build, memory),
                LoadedPartition::TooLarge(loaded, rest) => {
                    let mut parts = self.split_partition(loaded, rest, probe, splits)?;
                    // popped from the back: the first part goes first
                    parts.reverse();
                    pending.extend(parts);
                    continue;
                }
            };
            if let Some(probe) = probe {
                let mut reader = probe.into_reader()?;
                let mut probing = JoinProbeState::default();
                while let Some(input) = reader.next_chunk()? {
                    pintaildb_common::interrupt::check()?;
                    loop {
                        let (chunk, result) = self.probe_with(&build, &input, &mut probing, false)?;
                        if !chunk.is_empty() {
                            emit(chunk)?;
                        }
                        if result == OperatorResult::NeedMoreInput {
                            break;
                        }
                    }
                }
            }
            if self.emits_build_rows() {
                let mut next = 0;
                while let Some(chunk) = self.build_rows_chunk(&build, &mut next)? {
                    emit(chunk)?;
                }
            }
        }
        Ok(())
    }

    /// The next output of the spilled partitions.
    fn next_spilled(&self, source: &mut JoinSource) -> Result<Option<DataChunk>> {
        let Some(spill) = &self.spill else {
            return Ok(None);
        };
        loop {
            // a partition's probe can give nothing for chunk after chunk, which the pipeline would not see
            pintaildb_common::interrupt::check()?;
            if source.active.is_none() {
                let pending = match &mut source.pending {
                    Some(pending) => pending,
                    None => {
                        let builds = std::mem::take(&mut *spill.build_files.lock());
                        let mut probes = spill.probe.take()?;
                        let mut pending = Vec::new();
                        for (partition, build) in builds.into_iter().enumerate() {
                            if let Some(build) = build {
                                pending.push(PendingPartition {
                                    build: Some(build),
                                    probe: probes[partition].take(),
                                    splits: 0,
                                });
                            }
                        }
                        // popped from the back, so the first partition goes first
                        pending.reverse();
                        source.pending.insert(pending)
                    }
                };
                let Some(PendingPartition { build, probe, splits }) = pending.pop() else {
                    return Ok(None);
                };
                if probe.is_none() && !self.emits_build_rows() {
                    continue;
                }
                let (build, memory) = match self.load_partition(build, splits, current().held(MemoryTag::HashTable))? {
                    LoadedPartition::Whole(build, memory) => (*build, memory),
                    LoadedPartition::TooLarge(loaded, rest) => {
                        let mut parts = self.split_partition(loaded, rest, probe, splits)?;
                        // popped from the back: the first part goes first
                        parts.reverse();
                        pending.extend(parts);
                        continue;
                    }
                };
                source.active = Some(ActivePartition {
                    build,
                    _memory: memory,
                    probe: probe.map(SpillFile::into_reader).transpose()?,
                    input: None,
                    state: JoinProbeState::default(),
                    next: 0,
                });
            }
            let active = source.active.as_mut().expect("just set");
            if let Some(input) = &active.input {
                let (chunk, result) = self.probe_with(&active.build, input, &mut active.state, false)?;
                if result == OperatorResult::NeedMoreInput {
                    active.input = None;
                }
                if !chunk.is_empty() {
                    return Ok(Some(chunk));
                }
                continue;
            }
            if let Some(reader) = &mut active.probe {
                match reader.next_chunk()? {
                    Some(chunk) => active.input = Some(chunk),
                    None => active.probe = None,
                }
                continue;
            }
            if self.emits_build_rows()
                && let Some(chunk) = self.build_rows_chunk(&active.build, &mut active.next)?
            {
                return Ok(Some(chunk));
            }
            source.active = None;
        }
    }

    /// The key of each row of `chunk`, or `None` for a row that can match nothing because a key
    /// that is not null-safe is NULL.
    fn keys(&self, chunk: &DataChunk, side: impl Fn(&JoinCondition) -> &BoundExpr) -> Result<Vec<Option<JoinKey>>> {
        let vectors = self
            .conditions
            .iter()
            .map(|c| execute(side(c), chunk))
            .collect::<Result<Vec<_>>>()?;
        match key_kind(&self.conditions) {
            KeyKind::Word => return Ok(word_keys_of(&vectors[0], chunk.len())),
            KeyKind::Pair => return Ok(pair_keys_of(&vectors[0], &vectors[1], chunk.len())),
            KeyKind::Packed => return Ok(packed_keys_of(&vectors, &self.conditions, chunk.len())),
            KeyKind::String => return Ok(string_keys_of(&vectors[0], chunk.len())),
            KeyKind::Row => {}
        }
        let references: Vec<&Vector> = vectors.iter().collect();
        let keys = create_row_keys(&references, chunk.len())?;
        let nulls: Vec<_> = self
            .conditions
            .iter()
            .zip(&vectors)
            .filter(|(c, _)| !c.null_safe())
            .map(|(_, v)| (v.to_unified(chunk.len()), null_union_members(v, chunk.len())))
            .collect();
        let compares = |row: usize| {
            nulls
                .iter()
                .all(|(format, members)| format.is_valid(row) && !members.as_ref().is_some_and(|null| null[row]))
        };
        Ok(keys
            .into_iter()
            .enumerate()
            .map(|(row, key)| compares(row).then_some(JoinKey::Row(key)))
            .collect())
    }

    /// The rows of `input` with a build row and that of each, as [`unique_matches`] gives them, where the keys are of a
    /// kind that is looked up one by one and each has one build row; `None` for the others.
    fn unique_pairs(&self, build: &FinishedBuild, kind: KeyKind, input: &DataChunk) -> Result<Option<MatchedRows>> {
        match (kind, &build.dense) {
            (KeyKind::Word, None) if build.partitions.iter().all(|partition| partition.offsets.is_empty()) => {
                let words = words_of(&execute(&self.conditions[0].left, input)?, input.len());
                let mut right = Vec::with_capacity(words.len());
                build.find_words(&words, |found| {
                    right.push(found.map_or(u32::MAX, |(partition, group)| build.partitions[partition].rows[group]));
                });
                Ok(Some(matched_rows(right)))
            }
            (KeyKind::Word, Some(dense)) => {
                let Some(build_rows) = &dense.rows else {
                    return Ok(None);
                };
                let keys = execute(&self.conditions[0].left, input)?;
                Ok(Some(unique_matches(&keys, input.len(), dense.min, build_rows)))
            }
            // (larger tables are read a window of keys at a time, [`FinishedBuild::find_all`])
            (KeyKind::String, _)
                if build.cached && build.partitions.iter().all(|partition| partition.offsets.is_empty()) =>
            {
                let keys = execute(&self.conditions[0].left, input)?;
                Ok(Some(matched_rows(build.unique_string_rows(&keys, input.len()))))
            }
            _ => Ok(None),
        }
    }

    /// Probes `build` with `input`: `PhysicalJoin::ExecuteInternal`. With `defer`, the rows whose
    /// keys are in spilled partitions go to the files of their partitions instead.
    fn probe_with(
        &self,
        build: &FinishedBuild,
        input: &DataChunk,
        state: &mut JoinProbeState,
        defer: bool,
    ) -> Result<(DataChunk, OperatorResult)> {
        let JoinProbeState {
            probe: slot,
            input: kept,
            build: _,
        } = state;
        // `EmptyResultIfRHSIsEmpty`: without build rows these joins give nothing, and the keys of the probe rows are
        // not evaluated (a cast of them that would fail does not)
        if build.total_count == 0
            && slot.is_none()
            && kept.is_none()
            && matches!(
                self.join_type,
                JoinType::Inner | JoinType::Right | JoinType::Semi | JoinType::RightSemi | JoinType::RightAnti
            )
        {
            return Ok((empty_chunk(), OperatorResult::NeedMoreInput));
        }
        // a join that only tells which rows found a match, on one integer or short string key whose build keys are in
        // an array or are few: the rows look their keys up there, with no key or group of each kept
        let kind = key_kind(&self.conditions);
        if slot.is_none()
            && kept.is_none()
            && matches!(self.join_type, JoinType::Mark | JoinType::Semi | JoinType::Anti)
            && self.predicate.is_none()
            && build.range.is_none()
            && matches!(kind, KeyKind::Word | KeyKind::String)
            && !(defer && build.spilled.iter().any(|&spilled| spilled))
            && !self.refines_marks(build)
            && (build.dense.is_some() || build.few().is_some())
        {
            let count = input.len();
            let keys = execute(&self.conditions[0].left, input)?;
            let few = if build.dense.is_some() { None } else { build.few() };
            let (found, null_keys) = match (&build.dense, few, kind) {
                (Some(dense), _, KeyKind::Word) => found_words(&keys, count, |word| dense.contains(word)),
                (Some(dense), _, _) => found_strings(&keys, count, |word| dense.contains(word)),
                (None, Some(KeyLookup::Bits { min, words }), KeyKind::Word) => {
                    found_words(&keys, count, |word| has_bit(*min, words, word))
                }
                (None, Some(KeyLookup::Table(table)), KeyKind::Word) => {
                    found_words(&keys, count, |word| table.contains(word))
                }
                (None, Some(KeyLookup::Bits { min, words }), _) => {
                    found_strings(&keys, count, |word| has_bit(*min, words, word))
                }
                (None, Some(KeyLookup::Table(table)), _) => found_strings(&keys, count, |word| table.contains(word)),
                (None, None, _) => unreachable!("a dense or a few keys"),
            };
            let result = match self.join_type {
                JoinType::Mark => {
                    let mut mark = Vector::new(LogicalType::BOOLEAN, count.max(1));
                    mark.prepare_flat(count.max(1));
                    mark.data_mut::<bool>()[..count].copy_from_slice(&found);
                    // a comparison with NULL is NULL, but there is no comparison without right rows
                    if build.total_count > 0 {
                        if build.has_null_key {
                            for (row, &found) in found.iter().enumerate() {
                                if !found {
                                    mark.set_null(row, true);
                                }
                            }
                        } else {
                            for row in null_keys {
                                mark.set_null(row as usize, true);
                            }
                        }
                    }
                    let mut columns = input.columns().to_vec();
                    columns.push(mark);
                    DataChunk::from_columns(columns, count)
                }
                join_type => {
                    let wanted = join_type == JoinType::Semi;
                    let rows: Vec<u32> = (0..count as u32).filter(|&row| found[row as usize] == wanted).collect();
                    Self::rows_of(input, rows)
                }
            };
            return Ok((result, OperatorResult::NeedMoreInput));
        }
        // a join that gives the build rows by whether they found a match, on one integer key: a probe row's key is marked,
        // and the build rows with marked keys are found once the probe is done
        if slot.is_none()
            && kept.is_none()
            && !(defer && build.spilled.iter().any(|&spilled| spilled))
            && let Some(marks) = &build.marks
        {
            let keys = execute(&self.conditions[0].left, input)?;
            found_words(&keys, input.len(), |word| {
                marks.mark(word);
                true
            });
            return Ok((empty_chunk(), OperatorResult::NeedMoreInput));
        }
        // an INNER join on one integer or string key that each has one build row: a row gives at most one, so the pairs
        // of the chunk are found at once, and where every row has one, the chunk's columns stay as they are
        if slot.is_none()
            && kept.is_none()
            && self.join_type == JoinType::Inner
            && self.predicate.is_none()
            && build.range.is_none()
            && !(defer && build.spilled.iter().any(|&spilled| spilled))
            && let Some((left, right)) = self.unique_pairs(build, kind, input)?
        {
            let count = right.len();
            if count == 0 {
                return Ok((empty_chunk(), OperatorResult::NeedMoreInput));
            }
            let mut columns = match left {
                None => input.columns().to_vec(),
                Some(left) => Self::rows_of(input, left).columns().to_vec(),
            };
            columns.extend_from_slice(build.build_rows(right, &self.unread).columns());
            return Ok((DataChunk::from_columns(columns, count), OperatorResult::NeedMoreInput));
        }
        let probe = match slot {
            Some(probe) => probe,
            None => {
                let mut nulls = vec![false; input.len()];
                let groups = if self.conditions.is_empty() {
                    Vec::new()
                } else if kind == KeyKind::Word && !(defer && build.spilled.iter().any(|&spilled| spilled)) {
                    // one integer key: each row's word looks its group up, with no key of it made
                    let words = words_of(&execute(&self.conditions[0].left, input)?, input.len());
                    if self.join_type == JoinType::Mark && build.total_count > 0 && !self.refines_marks(build) {
                        for (null, word) in nulls.iter_mut().zip(&words) {
                            *null = word.is_none() || build.has_null_key;
                        }
                    }
                    match &build.dense {
                        Some(dense) => words
                            .iter()
                            .map(|word| word.and_then(|word| dense.find(word)))
                            .collect(),
                        None => {
                            let mut groups = Vec::with_capacity(words.len());
                            build.find_words(&words, |found| groups.push(found));
                            groups
                        }
                    }
                } else {
                    let mut keys = self.keys(input, |c| &c.left)?;
                    if defer && build.spilled.iter().any(|&spilled| spilled) {
                        keys = self.defer_rows(build, input, keys, kept, &mut nulls)?;
                    }
                    // a comparison with NULL is NULL, but there is no comparison without right rows; of a row `=`, only
                    // where a row is not decisively unequal ([`Self::refine_marks`])
                    if self.join_type == JoinType::Mark && build.total_count > 0 && !self.refines_marks(build) {
                        for (null, key) in nulls.iter_mut().zip(&keys) {
                            *null = key.is_none() || build.has_null_key;
                        }
                    }
                    build.find_all(&keys)
                };
                let count = kept.as_ref().map_or(input.len(), DataChunk::len);
                let range_keys = if self.range.is_empty() {
                    Vec::new()
                } else {
                    self.range_keys(build.range.as_ref(), input)?
                };
                slot.insert(Probe {
                    groups,
                    row: 0,
                    candidate: 0,
                    found: vec![false; count],
                    nulls,
                    single: vec![None; count],
                    range_keys,
                    current: Vec::new(),
                    current_run: 0..0,
                    current_row: None,
                })
            }
        };
        let input = kept.as_ref().unwrap_or(input);
        let data = &build.data;
        let emit_pairs = matches!(
            self.join_type,
            JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Outer
        );
        // a join that only tells which rows found a match, on keys alone: a row did when its key has a group, which
        // the table only has with build rows, and no build row needs its flag (only RIGHT and FULL joins read those)
        if matches!(self.join_type, JoinType::Mark | JoinType::Semi | JoinType::Anti)
            && self.predicate.is_none()
            && build.range.is_none()
            && !self.conditions.is_empty()
            && self.conditions.iter().all(JoinCondition::is_equality)
        {
            for (found, group) in probe.found.iter_mut().zip(&probe.groups) {
                *found = group.is_some();
            }
            if self.refines_marks(build) {
                self.refine_marks(build, input, probe)?;
            }
            let result = self.finish_probe(input, probe, data)?;
            *slot = None;
            *kept = None;
            return Ok((result, OperatorResult::NeedMoreInput));
        }
        loop {
            // a join that does not give its pairs (SEMI, ANTI, MARK) goes through all of them for one input chunk
            // here: the query can stop between vectors of them
            pintaildb_common::interrupt::check()?;
            let (left, right) = if let Some(index) = &build.range {
                self.next_range_pairs(index, probe)
            } else if self.conditions.is_empty() {
                self.next_pairs(build, probe)
            } else {
                self.next_key_pairs(build, probe)
            };
            if left.is_empty() {
                if self.refines_marks(build) {
                    self.refine_marks(build, input, probe)?;
                }
                let result = self.finish_probe(input, probe, data)?;
                *slot = None;
                *kept = None;
                return Ok((result, OperatorResult::NeedMoreInput));
            }
            let count = left.len();
            // the pairs' rows, which a join that only marks its rows needs for a predicate only
            let pairs_of = || {
                let mut columns = Self::rows_of(input, left.clone()).columns().to_vec();
                columns.extend_from_slice(build.build_rows(right.clone(), &self.unread).columns());
                DataChunk::from_columns(columns, count)
            };
            let mut pairs = (emit_pairs || self.predicate.is_some()).then(pairs_of);
            let matches = match &self.predicate {
                Some(predicate) if self.join_type == JoinType::Mark => {
                    let pairs = pairs.as_ref().expect("made for the predicate");
                    let result = super::expression_executor::as_join_condition(|| execute(predicate, pairs))?;
                    let mut selected = Vec::new();
                    for (row, left) in left.iter().enumerate() {
                        match result.get_value(row).data() {
                            ValueData::Bool(true) => selected.push(row as u32),
                            ValueData::Bool(false) => {}
                            _ => probe.nulls[*left as usize] = true,
                        }
                    }
                    let matched = selected.len();
                    Some((SelectionVector::from_vec(selected), matched))
                }
                Some(predicate) => {
                    let pairs = pairs.as_ref().expect("made for the predicate");
                    let (sel, matched) = super::expression_executor::as_join_condition(|| select(predicate, pairs))?;
                    (matched != count).then_some((sel, matched))
                }
                None => None,
            };
            // only the joins that give build rows by whether they matched ([`Self::emits_build_rows`]) read their flags:
            // the others don't write a byte at a random place of the build for each pair
            let mark_build = self.emits_build_rows();
            match &matches {
                Some((sel, matched)) => {
                    for i in 0..*matched {
                        probe.found[left[sel.get(i)] as usize] = true;
                        if mark_build {
                            build.set_matched(right[sel.get(i)]);
                        }
                    }
                }
                None if mark_build => {
                    for (left, right) in left.iter().zip(&right) {
                        probe.found[*left as usize] = true;
                        build.set_matched(*right);
                    }
                }
                None => {
                    for left in &left {
                        probe.found[*left as usize] = true;
                    }
                }
            }
            if self.join_type == JoinType::Single {
                let pairs_found: Vec<(u32, u32)> = match &matches {
                    Some((sel, matched)) => (0..*matched).map(|i| (left[sel.get(i)], right[sel.get(i)])).collect(),
                    None => left.iter().copied().zip(right.iter().copied()).collect(),
                };
                // the baseline's chains put the last row built first, so the match it keeps is the last one
                for (left, right) in pairs_found {
                    let slot = &mut probe.single[left as usize];
                    if slot.is_some() && self.error_on_multiple_rows {
                        return Err(Error::new(ErrorKind::InvalidInput, MULTIPLE_ROWS));
                    }
                    *slot = Some(right);
                }
            }
            if !emit_pairs {
                continue;
            }
            let mut pairs = pairs.take().expect("made for the pairs to emit");
            if let Some((sel, matched)) = matches {
                pairs.slice(&sel, matched);
            }
            return Ok((pairs, OperatorResult::HaveMoreOutput));
        }
    }

    /// Writes the rows of `input` whose keys are in spilled partitions to the files of their
    /// partitions, and keeps the others in `kept`. Gives the keys of those that stay.
    fn defer_rows(
        &self,
        build: &FinishedBuild,
        input: &DataChunk,
        mut keys: Vec<Option<JoinKey>>,
        kept: &mut Option<DataChunk>,
        nulls: &mut Vec<bool>,
    ) -> Result<Vec<Option<JoinKey>>> {
        let spill = self.spill.as_ref().expect("spilled partitions come from spilling");
        // the spilled partition of each row, `PARTITIONS` for a row that stays, and how many rows each has
        let mut counts = [0; PARTITIONS + 1];
        let places: Vec<usize> = keys
            .iter()
            .map(|key| {
                let place = match key {
                    Some(key) => Some(partition_of(key)).filter(|&partition| build.spilled[partition]),
                    None => None,
                }
                .unwrap_or(PARTITIONS);
                counts[place] += 1;
                place
            })
            .collect();
        if counts[PARTITIONS] == input.len() {
            return Ok(keys);
        }
        let mut lists: Vec<Vec<u32>> = counts.iter().map(|&count| Vec::with_capacity(count)).collect();
        for (row, &place) in places.iter().enumerate() {
            lists[place].push(row as u32);
        }
        let stay = lists.pop().expect("the rows that stay");
        for (partition, rows) in lists.into_iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
            spill.probe.write(partition, &Self::rows_of(input, rows))?;
        }
        let mut place = places.iter();
        keys.retain(|_| place.next() == Some(&PARTITIONS));
        nulls.truncate(stay.len());
        *kept = Some(Self::rows_of(input, stay));
        Ok(keys)
    }

    /// Whether a left row is done at its first match.
    fn first_match_only(&self) -> bool {
        matches!(self.join_type, JoinType::Semi | JoinType::Anti | JoinType::Mark)
    }

    /// Looks up the keys of each partition, on up to `threads` threads.
    fn partitions(
        keys: Vec<PartitionKeys>,
        threads: usize,
        settled: impl Fn(usize, PartitionKeys) -> Partition + Sync,
    ) -> Vec<Partition> {
        if threads < 2 {
            return keys
                .into_iter()
                .enumerate()
                .map(|(index, keys)| settled(index, keys))
                .collect();
        }
        let keys: Vec<Mutex<PartitionKeys>> = keys.into_iter().map(Mutex::new).collect();
        let partitions: Vec<Mutex<Partition>> = (0..keys.len()).map(|_| Mutex::default()).collect();
        let next = AtomicUsize::new(0);
        super::workers::scoped(threads.min(keys.len()), |_| {
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(keys) = keys.get(index) else {
                    break;
                };
                *partitions[index].lock() = settled(index, std::mem::take(&mut *keys.lock()));
            }
        });
        partitions.into_iter().map(Mutex::into_inner).collect()
    }

    /// The next pairs of a left row and a build row its range keys match, at most a vector of them.
    fn next_range_pairs(&self, index: &RangeIndex, probe: &mut Probe) -> (Vec<u32>, Vec<u32>) {
        let mut left = Vec::new();
        let mut right = Vec::new();
        while left.len() < STANDARD_VECTOR_SIZE && probe.row < probe.found.len() {
            let row = probe.row;
            if probe.current_row != Some(row) {
                probe.current.clear();
                probe.current_run = 0..0;
                if !(self.first_match_only() && probe.found[row])
                    && let Some(keys) = &probe.range_keys[row]
                {
                    probe.current_run = self.range_candidates(index, keys, &mut probe.current);
                }
                probe.current_row = Some(row);
            }
            let candidates = match index.second {
                None => &index.rows[probe.current_run.clone()],
                Some(_) => &probe.current[..],
            };
            // a SEMI or ANTI row is done at its first match, which the pairs so far may have; without
            // a predicate every build row the lookup finds is a match (`ResolveSimpleJoin`)
            let done = self.first_match_only() && probe.found[row];
            let chain = if done {
                &[][..]
            } else if self.first_match_only() && self.predicate.is_none() {
                &candidates[..candidates.len().min(1)]
            } else {
                candidates
            };
            let take = chain
                .len()
                .saturating_sub(probe.candidate)
                .min(STANDARD_VECTOR_SIZE - left.len());
            left.extend(std::iter::repeat_n(row as u32, take));
            if take > 0 {
                right.extend_from_slice(&chain[probe.candidate..probe.candidate + take]);
            }
            probe.candidate += take;
            if probe.candidate >= chain.len() {
                probe.row += 1;
                probe.candidate = 0;
            }
        }
        (left, right)
    }

    /// The next pairs of a left and a build row with equal keys, at most a vector of them.
    fn next_key_pairs(&self, build: &FinishedBuild, probe: &mut Probe) -> (Vec<u32>, Vec<u32>) {
        if matches!(self.join_type, JoinType::RightSemi | JoinType::RightAnti) {
            return Self::next_unmatched_pairs(build, probe);
        }
        let mut left = Vec::with_capacity(STANDARD_VECTOR_SIZE);
        let mut right = Vec::with_capacity(STANDARD_VECTOR_SIZE);
        while left.len() < STANDARD_VECTOR_SIZE && probe.row < probe.found.len() {
            let row = probe.row;
            build.prefetch_chains(&probe.groups, row);
            let chain: &[u32] = match probe.groups[row] {
                Some((partition, group)) if !(self.first_match_only() && probe.found[row]) => {
                    build.partitions[partition].rows(group)
                }
                _ => &[],
            };
            let take = chain
                .len()
                .saturating_sub(probe.candidate)
                .min(STANDARD_VECTOR_SIZE - left.len());
            left.extend(std::iter::repeat_n(row as u32, take));
            if take > 0 {
                right.extend_from_slice(&chain[probe.candidate..probe.candidate + take]);
            }
            probe.candidate += take;
            if probe.candidate >= chain.len() {
                probe.row += 1;
                probe.candidate = 0;
            }
        }
        (left, right)
    }

    /// [`Self::next_key_pairs`] of a join that gives the build rows that match or those that do not: a build row
    /// that matched already is done, so it pairs with no more probe rows. A flag only ever turns true, so one that
    /// another thread sets meanwhile only costs a pair.
    fn next_unmatched_pairs(build: &FinishedBuild, probe: &mut Probe) -> (Vec<u32>, Vec<u32>) {
        let mut left = Vec::with_capacity(STANDARD_VECTOR_SIZE);
        let mut right = Vec::with_capacity(STANDARD_VECTOR_SIZE);
        while left.len() < STANDARD_VECTOR_SIZE && probe.row < probe.found.len() {
            let row = probe.row;
            build.prefetch_chains(&probe.groups, row);
            let chain: &[u32] = match probe.groups[row] {
                Some((partition, group)) => build.partitions[partition].rows(group),
                None => &[],
            };
            while probe.candidate < chain.len() && left.len() < STANDARD_VECTOR_SIZE {
                let candidate = chain[probe.candidate];
                if !build.matched[candidate as usize].load(Ordering::Relaxed) {
                    left.push(row as u32);
                    right.push(candidate);
                }
                probe.candidate += 1;
            }
            if probe.candidate >= chain.len() {
                probe.row += 1;
                probe.candidate = 0;
            }
        }
        (left, right)
    }

    /// The next pairs without join keys. They come in the order of `CrossProductExecutor`, which
    /// `PhysicalBlockwiseNLJoin` runs on: per vector of the build side, a row of the smaller
    /// chunk against all of the larger one. `probe.row` counts those vectors.
    fn next_pairs(&self, build: &FinishedBuild, probe: &mut Probe) -> (Vec<u32>, Vec<u32>) {
        let input_count = probe.found.len();
        loop {
            let start = probe.row * STANDARD_VECTOR_SIZE;
            if start >= build.count {
                return (Vec::new(), Vec::new());
            }
            let size = (build.count - start).min(STANDARD_VECTOR_SIZE);
            let scan_input = input_count < size;
            if probe.candidate >= if scan_input { input_count } else { size } {
                probe.row += 1;
                probe.candidate = 0;
                continue;
            }
            let position = probe.candidate;
            probe.candidate += 1;
            let skip = |row: usize| self.first_match_only() && probe.found[row];
            let (left, right): (Vec<u32>, Vec<u32>) = if scan_input {
                if skip(position) {
                    continue;
                }
                (
                    vec![position as u32; size],
                    (start..start + size).map(|row| row as u32).collect(),
                )
            } else {
                let left: Vec<u32> = (0..input_count)
                    .filter(|&row| !skip(row))
                    .map(|row| row as u32)
                    .collect();
                let right = vec![(start + position) as u32; left.len()];
                (left, right)
            };
            if !left.is_empty() {
                return (left, right);
            }
        }
    }

    /// `InitializeUncorrelatedMarkJoin`: whether this is a MARK join of a row `=`, of several columns or of one
    /// tuple, whose rows that find no match are NULL only where a build row is not decisively unequal to them. With
    /// spilled partitions not all build rows are at hand, and any NULL key makes those rows NULL.
    fn refines_marks(&self, build: &FinishedBuild) -> bool {
        self.join_type == JoinType::Mark
            && self.predicate.is_none()
            && self.range.is_empty()
            && build.total_count > 0
            && !build.spilled.iter().any(|&spilled| spilled)
            && self.conditions.iter().all(|c| c.comparison == ComparisonOp::Equal)
            && (self.conditions.len() > 1
                || self
                    .conditions
                    .first()
                    .is_some_and(|c| c.left.return_type.id() == LogicalTypeId::Tuple))
    }

    /// `ConstructMarkJoinResult` of a row `=`: a row of `input` that found no match is NULL where some build row
    /// compares to it as unknown, neither equal nor unequal in a column (`MarkJoinChunkHasUnknown`), which only a
    /// NULL key on either side can make.
    fn refine_marks(&self, build: &FinishedBuild, input: &DataChunk, probe: &mut Probe) -> Result<()> {
        // `left column i = right column i` for all i, of the columns of two chunks side by side
        let width = self.conditions.len();
        let reference = |at: usize, ty: &LogicalType| BoundExpr::new(BoundExprKind::Reference(at), ty.clone());
        let comparison = |left: &dyn Fn(&JoinCondition) -> &LogicalType,
                          right: &dyn Fn(&JoinCondition) -> &LogicalType| {
            let children = self
                .conditions
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    BoundExpr::new(
                        BoundExprKind::Comparison {
                            op: ComparisonOp::Equal,
                            left: Box::new(reference(i, left(c))),
                            right: Box::new(reference(width + i, right(c))),
                        },
                        LogicalType::BOOLEAN,
                    )
                })
                .collect();
            BoundExpr::new(BoundExprKind::Conjunction { and: true, children }, LogicalType::BOOLEAN)
        };
        // the rows that can compare as unknown to some row: those that are not equal to themselves, as a NULL key or
        // a UNION of NULL is not (NULLs within a list, an array, a map or a struct compare as values)
        let unknown_rows = |chunk: &DataChunk, side: &dyn Fn(&JoinCondition) -> &LogicalType| -> Result<Vec<bool>> {
            let mut columns = chunk.columns().to_vec();
            columns.extend_from_slice(chunk.columns());
            let pairs = DataChunk::from_columns(columns, chunk.len());
            let result = execute(&comparison(side, side), &pairs)?.to_unified(chunk.len());
            Ok((0..chunk.len()).map(|row| !result.is_valid(row)).collect())
        };
        fn left_type(c: &JoinCondition) -> &LogicalType {
            &c.left.return_type
        }
        fn right_type(c: &JoinCondition) -> &LogicalType {
            &c.right.return_type
        }
        let count = input.len();
        let left = DataChunk::from_columns(
            self.conditions
                .iter()
                .map(|c| execute(&c.left, input))
                .collect::<Result<Vec<_>>>()?,
            count,
        );
        let (right, build_unknown) = match build.mark_keys.get() {
            Some(keys) => keys,
            None => {
                let keys = DataChunk::from_columns(
                    self.conditions
                        .iter()
                        .map(|c| execute(&c.right, &build.data))
                        .collect::<Result<Vec<_>>>()?,
                    build.data.len(),
                );
                let unknown = unknown_rows(&keys, &right_type)?.into_iter().any(|unknown| unknown);
                build.mark_keys.get_or_init(|| (keys, unknown))
            }
        };
        let probe_unknown = unknown_rows(&left, &left_type)?;
        let candidates: Vec<usize> = (0..count)
            .filter(|&row| !probe.found[row] && (*build_unknown || probe_unknown[row]))
            .collect();
        let predicate = comparison(&left_type, &right_type);
        let total = right.len();
        for row in candidates {
            let mut start = 0;
            while start < total {
                pintaildb_common::interrupt::check()?;
                let run = (total - start).min(pintaildb_common::STANDARD_VECTOR_SIZE);
                let mut columns = Self::rows_of(&left, vec![row as u32; run]).columns().to_vec();
                columns
                    .extend_from_slice(Self::rows_of(right, (start as u32..(start + run) as u32).collect()).columns());
                let pairs = DataChunk::from_columns(columns, run);
                let result = execute(&predicate, &pairs)?.to_unified(run);
                if (0..run).any(|i| !result.is_valid(i)) {
                    probe.nulls[row] = true;
                    break;
                }
                start += run;
            }
        }
        Ok(())
    }

    /// The rows of `chunk` listed in `rows`.
    fn rows_of(chunk: &DataChunk, rows: Vec<u32>) -> DataChunk {
        let mut result = chunk.clone();
        let count = rows.len();
        result.slice(&SelectionVector::from_vec(rows), count);
        result
    }

    /// The columns of `chunk`, then a NULL column of each of `types`.
    fn with_nulls(chunk: DataChunk, types: &[LogicalType]) -> DataChunk {
        let mut columns = chunk.columns().to_vec();
        columns.extend(types.iter().map(|t| Vector::constant_null(t.clone())));
        DataChunk::from_columns(columns, chunk.len())
    }

    /// What the input chunk adds now that all its pairs are done (`NextLeftJoin` and friends).
    fn finish_probe(&self, input: &DataChunk, probe: &Probe, data: &DataChunk) -> Result<DataChunk> {
        let found = &probe.found;
        let rows = |wanted: bool| -> Vec<u32> {
            (0..found.len() as u32)
                .filter(|&r| found[r as usize] == wanted)
                .collect()
        };
        Ok(match self.join_type {
            JoinType::Mark => {
                let count = input.len();
                let mut mark = Vector::new(LogicalType::BOOLEAN, count.max(1));
                mark.prepare_flat(count.max(1));
                // a row that found a match is true, one that compared with a NULL NULL, the others false
                for (slot, &found) in mark.data_mut::<bool>().iter_mut().zip(found.iter()) {
                    *slot = found;
                }
                for (row, (&found, &null)) in found.iter().zip(&probe.nulls).enumerate() {
                    if !found && null {
                        mark.set_null(row, true);
                    }
                }
                let mut columns = input.columns().to_vec();
                columns.push(mark);
                DataChunk::from_columns(columns, count)
            }
            JoinType::Single if data.is_empty() => Self::with_nulls(input.clone(), self.children[1].types()),
            JoinType::Single => {
                let count = input.len();
                let sel = SelectionVector::from_vec(probe.single.iter().map(|row| row.unwrap_or(0)).collect());
                let mut columns = input.columns().to_vec();
                for source in data.columns() {
                    let mut column = Vector::new(source.logical_type().clone(), count.max(1));
                    column.prepare_flat(count.max(1));
                    column.copy_from(source, &sel, count, 0, StringCopy::Deep);
                    for (row, _) in probe.single.iter().enumerate().filter(|(_, row)| row.is_none()) {
                        column.validity_mut().set_invalid(row);
                    }
                    columns.push(column);
                }
                DataChunk::from_columns(columns, count)
            }
            JoinType::Left | JoinType::Outer => {
                Self::with_nulls(Self::rows_of(input, rows(false)), self.children[1].types())
            }
            JoinType::Semi => Self::rows_of(input, rows(true)),
            JoinType::Anti => Self::rows_of(input, rows(false)),
            _ => empty_chunk(),
        })
    }
}

impl PhysicalOperator for PhysicalJoin {
    fn set_groups_joined(&mut self, groups: &[bool], repeats: u64) {
        let left = self.children[0].types().len();
        let (of_left, of_right) = groups.split_at(left.min(groups.len()));
        let any = |groups: &[bool]| groups.iter().any(|&group| group);
        match self.join_type {
            JoinType::Inner | JoinType::Left if any(of_right) && !any(of_left) => self.group_repeats = repeats,
            // these give the rows of their left side as they are, with a marker after them at most
            JoinType::Semi | JoinType::Anti | JoinType::Mark if !any(of_right) => {
                self.children[0].set_groups_joined(of_left, repeats);
            }
            _ => {}
        }
    }
    fn set_columns_read(&mut self, reads: &[bool]) {
        // the joins that give the columns of both sides; the others have none of the build side, or work it out
        if !matches!(
            self.join_type,
            JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Outer
        ) {
            return;
        }
        let left = self.children[0].types().len();
        let mut reads = reads.to_vec();
        self.predicate
            .iter()
            .for_each(|predicate| super::mark_columns_read(predicate, &mut reads));
        self.unread = reads.iter().skip(left).map(|read| !read).collect();
        // a join below gives its columns to this one, which reads those of its conditions too
        reads.truncate(left);
        for condition in self.conditions.iter().chain(&self.range) {
            super::mark_columns_read(&condition.left, &mut reads);
        }
        self.children[0].set_columns_read(&reads);
    }
    /// `PhysicalJoin` is a `CachingPhysicalOperator`
    fn caches_output(&self) -> bool {
        true
    }

    /// `PhysicalHashJoin`: its probe and its build can take a CTE's rows as they come, one pushed
    /// chunk at a time
    fn external_input(&self) -> ExternalInput {
        if self.name() == "HASH_JOIN" {
            ExternalInput::SerializedFanout
        } else {
            ExternalInput::Unsupported
        }
    }
    fn explain_details(&self) -> Vec<String> {
        vec![format!("Join Type: {}", self.join_type.name())]
    }
    fn name(&self) -> &'static str {
        if let Some(name) = self.operator_name {
            name
        } else if self.conditions.is_empty() {
            "BLOCKWISE_NL_JOIN"
        } else {
            "HASH_JOIN"
        }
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
    fn sink_child(&self) -> usize {
        1
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        if let Some(words) = self.build_words(chunk)? {
            let mut build = self.build.lock();
            if build.spilled.iter().all(|&spilled| !spilled) {
                // [`Self::append`] where no partition is in a file
                let bytes = estimated_bytes(chunk) + chunk.len() * BYTES_PER_KEY;
                let offset = Self::append_columns(&mut build, chunk);
                let partitioned = build.partitioned;
                build.has_null_key |= push_words(&mut build.keys, &words, offset, partitioned);
                return self.charge(&mut build, bytes);
            }
            let keys = words
                .into_iter()
                .map(|word| word.map(|word| (0, hash_word(word), JoinKey::Word(word))))
                .collect();
            return self.append(&mut build, chunk, keys, false);
        }
        // in the partitions of their hash, as the threads of a parallel build put them: one table of all the keys
        // outgrows the caches, and each key put in it or looked up there waits on memory (a join on 300,000 unique
        // keys: 105 -> 80 M cycles in 64 partitions)
        let mut keys = self.build_keys(chunk, true)?;
        let mut build = self.build.lock();
        build.partitioned = true;
        let distinct = if self.keys_only() {
            build.distinct.get_or_insert_with(DistinctKeys::default).new_rows(&keys)
        } else {
            None
        };
        match distinct {
            Some(rows) => {
                keys = rows.iter().map(|&row| keys[row as usize].take()).collect();
                self.append(&mut build, &Self::rows_of(chunk, rows), keys, true)
            }
            None => self.append(&mut build, chunk, keys, true),
        }
    }
    fn parallel_sink(&self) -> bool {
        self.conditions
            .iter()
            .chain(&self.range)
            .all(|c| parallel_expression(&c.right))
    }
    fn local_sink_state(&self) -> LocalSinkState {
        self.build.lock().partitioned = true;
        let mut local = LocalBuild::new();
        if self.keys_only() {
            local.distinct = Some(DistinctKeys::default());
        }
        Box::new(local)
    }
    fn sink_local(&self, local: &mut LocalSinkState, _batch: usize, chunk: &DataChunk) -> Result<()> {
        let local: &mut LocalBuild = local.downcast_mut().expect("join local state");
        let before = local.bytes;
        match self.build_words(chunk)? {
            Some(words) => {
                let first = local.push_rows(chunk);
                local.has_null_key |= push_words(&mut local.keys, &words, first, true);
            }
            None if !self.keys_only() && key_kind(&self.conditions) == KeyKind::String => {
                let keys = execute(&self.conditions[0].right, chunk)?;
                let first = local.push_rows(chunk);
                local.has_null_key |= push_strings(&mut local.keys, &keys, chunk.len(), first);
            }
            None => {
                let mut keys = self.build_keys(chunk, true)?;
                match local.distinct.as_mut().and_then(|distinct| distinct.new_rows(&keys)) {
                    Some(rows) => {
                        keys = rows.iter().map(|&row| keys[row as usize].take()).collect();
                        local.push(&Self::rows_of(chunk, rows), keys);
                    }
                    None => local.push(chunk, keys),
                }
            }
        }
        let bytes = local.bytes - before;
        // the rows a thread holds count as they come in; a join that can spill hands them over once it may not
        // hold more, for the build to spill, and every so often, for its partitions to be sized by all of them
        let full = match &self.spill {
            None => {
                self.memory.grow(bytes)?;
                false
            }
            Some(_) => !self.memory.try_grow(bytes),
        };
        if !full {
            local.charged += bytes;
        }
        if let Some(spill) = &self.spill
            && (full || local.chunks >= LOCAL_BUILD_CHUNKS)
        {
            let mut handed = std::mem::replace(local, LocalBuild::new());
            local.distinct = handed.distinct.take();
            self.hand_over_lot(spill, handed)?;
        }
        Ok(())
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        let local = *local.downcast::<LocalBuild>().expect("join local state");
        if let Some(spill) = &self.spill {
            return self.hand_over_lot(spill, local);
        }
        let mut build = self.build.lock();
        let bytes = Self::hand_over(&mut build, local);
        self.charge(&mut build, bytes)
    }
    fn finalize(&self) -> Result<()> {
        let mut build = self.build.lock();
        if let Some(spill) = &self.spill {
            self.settle_lots(&mut build, spill)?;
        }
        // the query's threads for a build side that is large enough, whether or not threads built it (one that came
        // from another join's rows after its probe was built on one)
        let threads = if build.count < MIN_PARALLEL_BUILD_ROWS {
            1
        } else {
            super::temporary::current().threads().max(1)
        };
        let total_count = build.count + build.spilled_rows;
        let has_null_key = build.has_null_key;
        if let Some(spill) = &self.spill {
            *spill.build_files.lock() = spill.build.take()?;
        }
        let complete = build.spilled_rows == 0;
        if self.name() == "HASH_JOIN" {
            crate::logging::log_operator(
                self.logger.as_ref(),
                "HASH_JOIN",
                "PhysicalHashJoin",
                "Finalize",
                &[("external", (!complete).to_string())],
            );
        }
        // what the rows in files took lies free between blocks that stay, and the columns and tables made next take new
        // memory on top of it. A build that is all in memory freed little so far.
        let gives_back = !complete && total_count >= GIVE_BACK_ROWS;
        if gives_back {
            pintaildb_common::alloc::give_back_freed();
        }
        let mut finished = Self::finish_build(&mut build, threads, total_count, has_null_key, self.marks_keys());
        // Where each thread meets a build row twice or more, on average. A cache has 8 bytes per row; what functions give for
        // the rows is not counted, a column of 16 MB at most for each that is called on one.
        if self.group_repeats >= 2 * super::temporary::current().threads().max(1) as u64
            && (DICTIONARY_ROWS + 1..=GROUPED_DICTIONARY_ROWS).contains(&finished.count)
            && self
                .memory
                .try_grow(finished.count * finished.data.columns().len() * size_of::<u64>())
        {
            finished.make_dictionaries(GROUPED_DICTIONARY_ROWS);
        }
        if !self.range.is_empty() {
            finished.range = Some(self.range_index(&finished.data, finished.count)?);
        }
        // `CreateDynamicMinMaxFilters`: the smallest or largest key of the build side, where it is all there
        for (key, bound) in &self.bounds {
            if !complete || finished.count == 0 || key.is_volatile() {
                continue;
            }
            let Ok(keys) = crate::execution::expression_executor::execute(key, &finished.data) else {
                continue;
            };
            let lower = bound.comparison == pintaildb_parser::ast::ComparisonOp::GreaterThanOrEqual;
            // keys of a type ordered as the integers it stores: the row of the extreme found on the typed values, and
            // only its value read
            if let Some(row) = extreme_row(&keys, finished.count, lower) {
                if let Some(row) = row {
                    bound.set(keys.get_value(row));
                }
                continue;
            }
            let mut extreme: Option<Value> = None;
            for row in 0..finished.count {
                let value = keys.get_value(row);
                if value.is_null() {
                    continue;
                }
                let op = if lower {
                    pintaildb_parser::ast::ComparisonOp::LessThan
                } else {
                    pintaildb_parser::ast::ComparisonOp::GreaterThan
                };
                if extreme
                    .as_ref()
                    .is_none_or(|e| crate::optimizer::statistics::compare_values(op, &value, e) == Some(true))
                {
                    extreme = Some(value);
                }
            }
            if let Some(extreme) = extreme {
                bound.set(extreme);
            }
        }
        for condition in &self.conditions {
            if let Some(filter) = &condition.filter {
                match condition.right.kind {
                    BoundExprKind::Reference(column) => {
                        filter.set(finished.data.column(column), finished.count, complete, threads)
                    }
                    // a key that is computed, of the build rows (`CAST(b AS INTEGER)`), which computing again
                    // must not change
                    _ if condition.right.is_volatile() => {
                        filter.set(&Vector::constant(&Value::boolean(true)), 0, false, 1)
                    }
                    _ => match crate::execution::expression_executor::execute(&condition.right, &finished.data) {
                        Ok(keys) => filter.set(&keys, finished.count, complete, threads),
                        Err(_) => filter.set(&Vector::constant(&Value::boolean(true)), 0, false, 1),
                    },
                }
            }
        }
        let facts = BuildFacts {
            total_count,
            has_null_key,
            gives_back,
        };
        self.facts
            .set(facts)
            .map_err(|_| Error::new(ErrorKind::Internal, "a join build side was finished twice"))?;
        *self.finished.lock() = Some(Arc::new(finished));
        Ok(())
    }
    fn parallel_operator(&self) -> bool {
        self.conditions
            .iter()
            .chain(&self.range)
            .all(|c| parallel_expression(&c.left))
            && self.predicate.as_ref().is_none_or(parallel_expression)
    }
    fn operator_state(&self) -> OperatorState {
        Box::new(JoinProbeState::default())
    }
    fn execute_stateful(&self, input: &DataChunk, state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let state = state.downcast_mut::<JoinProbeState>().expect("join state");
        let build = match state.build.take() {
            Some(build) => build,
            None => self.finished()?,
        };
        let output = self.probe_with(&build, input, state, true);
        state.build = Some(build);
        output
    }
    fn has_unmatched_source(&self) -> bool {
        // a join that can spill may have partitions to join after the probe
        self.emits_build_rows() || self.spill.is_some()
    }
    fn source_state(&self) -> SourceState {
        Box::new(JoinSource::default())
    }
    /// `PhysicalHashJoin::GetData` of the build rows in memory on threads (`HashJoinFullOuterScan` of ranges of the
    /// hash table): a morsel is a range of them, whose rows nothing matched, or for RIGHT SEMI that something did,
    /// it gives in order. A join with partitions in files gives them after these, one after another, as it does.
    ///
    /// A join with partitions in files has a morsel for each of them after those (`HashJoinRepartitionEvent` and the
    /// external partitions that threads join at once): a thread reads the partition's build rows, builds its table,
    /// probes it with the partition's probe rows and gives the build rows nothing matched.
    fn parallel_source(&self) -> Option<(super::SharedSourceState, usize)> {
        let build = self.finished.lock().clone()?;
        let count = build.count;
        // (stopped: the first morsel or chunk finds that out as well)
        let _ = build.settle_marks(super::temporary::current().threads());
        drop(build);
        let memory = match self.emits_build_rows() {
            true => count.div_ceil(UNMATCHED_MORSEL_ROWS),
            false => 0,
        };
        let spilled: Vec<_> = match &self.spill {
            Some(spill) => std::mem::take(&mut *spill.build_files.lock())
                .into_iter()
                .enumerate()
                .filter_map(|(partition, build)| build.map(|build| (partition, Mutex::new(Some(build)))))
                .collect(),
            None => Vec::new(),
        };
        if spilled.is_empty() && (memory == 0 || count < MIN_PARALLEL_BUILD_ROWS) {
            return None;
        }
        if memory == 0 {
            self.let_go();
        }
        let morsels = memory + spilled.len();
        let state = SpilledMorsels {
            memory,
            memory_left: AtomicUsize::new(memory),
            spilled,
            probes: Mutex::new(None),
        };
        Some((Box::new(state), morsels))
    }
    fn parallel_chunks(
        &self,
        state: &super::SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        let state = state.downcast_ref::<SpilledMorsels>().expect("join morsels");
        if index >= state.memory {
            return self.join_spilled_morsel(state, index - state.memory, emit);
        }
        let build = self.finished()?;
        build.settle_marks(1)?;
        let mut next = index * UNMATCHED_MORSEL_ROWS;
        let end = (next + UNMATCHED_MORSEL_ROWS).min(build.count);
        while let Some(chunk) = self.build_rows_chunk_until(&build, &mut next, end) {
            emit(chunk)?;
        }
        drop(build);
        if state.memory_left.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.let_go();
        }
        Ok(())
    }
    /// The build rows nothing matched, or for RIGHT SEMI the ones something did, and then what
    /// the spilled partitions give.
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let source = state.downcast_mut::<JoinSource>().expect("join source state");
        if !source.memory_done {
            if self.emits_build_rows()
                && let Some(chunk) = self.build_rows_chunk(&*self.finished()?, &mut source.next)?
            {
                return Ok(Some(chunk));
            }
            source.memory_done = true;
            self.let_go();
        }
        self.next_spilled(source)
    }
}

#[cfg(test)]
mod tests {
    use super::super::temporary::QueryMemory;
    use super::*;
    use crate::storage::buffer_pool::BufferPool;

    #[test]
    fn a_partition_waits_for_those_of_other_threads() {
        const KB: usize = 1 << 10;
        let memory = QueryMemory::new(BufferPool::new(1000 * KB), None, None);
        let spill = JoinSpill {
            build: PartitionedSpill::new(PARTITIONS, MemoryTag::HashTable),
            probe: PartitionedSpill::new(PARTITIONS, MemoryTag::HashTable),
            build_files: Mutex::default(),
            loading: Mutex::default(),
            unloaded: Condvar::new(),
        };
        let mut first = memory.held(MemoryTag::HashTable);
        let loading = Loading::start(&spill, &mut first, 600 * KB).unwrap();
        // alone, it takes what it counts, not more
        assert_eq!(first.bytes(), 600 * KB);
        // this thread has one, which others may wait for: its next one does not wait
        let mut own = memory.held(MemoryTag::HashTable);
        drop(Loading::start(&spill, &mut own, 500 * KB).unwrap());
        assert_eq!(own.bytes(), 0);

        let first_done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            // 250 KB fit beside the first, but not twice that
            let second = scope.spawn(|| {
                let mut second = memory.held(MemoryTag::HashTable);
                let _loading = Loading::start(&spill, &mut second, 250 * KB).unwrap();
                assert!(first_done.load(Ordering::Acquire));
                assert!(second.bytes() >= 250 * KB);
            });
            std::thread::sleep(Duration::from_millis(50));
            first_done.store(true, Ordering::Release);
            drop(first);
            drop(loading);
            second.join().unwrap();
        });
        assert_eq!(*spill.loading.lock(), 0);
        assert_eq!(memory.pool().used_memory(), 0);
    }

    #[test]
    fn key_list_takes_the_form_of_its_keys() {
        let mut words = KeyList::default();
        words.push(JoinKey::Word(7));
        words.push(JoinKey::Word(9));
        assert_eq!(words.words(), Some(&[7, 9][..]));
        assert!(words.is_at(1, &JoinKey::Word(9)));
        assert!(!words.is_at(1, &JoinKey::Word(7)));

        let mut pairs = KeyList::default();
        pairs.push(JoinKey::Pair(1, 2));
        assert!(matches!(pairs, KeyList::Pairs(_)));
        assert!(pairs.is_at(0, &JoinKey::Pair(1, 2)));
        assert!(!pairs.is_at(0, &JoinKey::Pair(2, 1)));

        // a short string is a word and a long one a row: the list then holds both as keys, in order
        let row = JoinKey::Row(RowKey::from_bytes(b"a string longer than seven bytes"));
        words.push(row.clone());
        assert!(words.words().is_none());
        assert_eq!(words.len(), 3);
        assert!(words.is_at(0, &JoinKey::Word(7)));
        assert!(words.is_at(2, &row));
        assert_eq!(
            words.into_iter().collect::<Vec<_>>(),
            vec![JoinKey::Word(7), JoinKey::Word(9), row]
        );
    }

    fn chunk_of(numbers: &[i64], strings: &[&str]) -> DataChunk {
        let mut first = Vector::new(LogicalType::BIGINT, numbers.len());
        let mut second = Vector::new(LogicalType::VARCHAR, strings.len());
        for (row, (number, string)) in numbers.iter().zip(strings).enumerate() {
            first.set_value(row, &Value::bigint(*number)).unwrap();
            second.set_value(row, &Value::varchar(*string)).unwrap();
        }
        DataChunk::from_columns(vec![first, second], numbers.len())
    }

    #[test]
    fn local_build_keeps_its_rows_in_blocks() {
        const LEN: usize = 1500;
        let mut local = LocalBuild::new();
        for chunk in 0..8 {
            let numbers: Vec<i64> = (chunk * LEN..(chunk + 1) * LEN).map(|row| row as i64).collect();
            let strings: Vec<String> = numbers.iter().map(|row| format!("the string of row {row}")).collect();
            let strings: Vec<&str> = strings.iter().map(String::as_str).collect();
            assert_eq!(local.push_rows(&chunk_of(&numbers, &strings)), chunk * LEN);
        }
        let blocks: Vec<_> = local.blocks.iter().map(|b| (b.first, b.rows)).collect();
        assert_eq!(
            blocks,
            vec![(0, LEN), (LEN, LEN), (2 * LEN, 2 * LEN), (4 * LEN, 4 * LEN)]
        );
        let rows = local.take_rows();
        assert_eq!((rows.len(), local.blocks.len()), (8 * LEN, 0));
        for row in 0..rows.len() {
            assert_eq!(rows.columns()[0].get_value(row), Value::bigint(row as i64));
            let string = format!("the string of row {row}");
            assert_eq!(rows.columns()[1].get_value(row), Value::varchar(string.as_str()));
        }
    }

    #[test]
    fn local_build_copies_its_rows_in() {
        let mut local = LocalBuild::new();
        local.push(
            &chunk_of(&[1, 2], &["a", "a string longer than inline"]),
            vec![Some((3, key_hash(&JoinKey::Word(1)), JoinKey::Word(1))), None],
        );
        // a slice of a larger chunk: only its rows are copied
        let mut sliced = chunk_of(&[7, 8, 9], &["x", "y", "z"]);
        sliced.slice(&SelectionVector::from_vec(vec![2]), 1);
        local.push(&sliced, vec![Some((5, key_hash(&JoinKey::Word(9)), JoinKey::Word(9)))]);
        assert_eq!((local.rows, local.chunks), (3, 2));
        assert!(local.has_null_key);
        let column = |c: usize| {
            (0..3)
                .map(|row| local.blocks[0].columns[c].get_value(row))
                .collect::<Vec<_>>()
        };
        assert_eq!(column(0), vec![Value::bigint(1), Value::bigint(2), Value::bigint(9)]);
        assert_eq!(
            column(1),
            vec![
                Value::varchar("a"),
                Value::varchar("a string longer than inline"),
                Value::varchar("z")
            ]
        );
        // the keys are in their partitions, each with its row
        assert_eq!(
            (local.keys[3].keys.words(), &local.keys[3].rows),
            (Some(&[1][..]), &vec![0])
        );
        assert_eq!(
            (local.keys[5].keys.words(), &local.keys[5].rows),
            (Some(&[9][..]), &vec![2])
        );
    }

    /// Groups whose hashes point at one slot go in the next ones, past the end of the array at its start, and are told
    /// apart by the upper half of the hash first and by the key then.
    #[test]
    fn slots_find_groups_that_collide() {
        let mut slots = Slots::with_capacity(4, false);
        assert_eq!(slots.slots.len(), 8);
        // all point at the last slot; the first two have the same upper half
        let hashes = [(1 << 32) | 7, (1 << 32) | 15, (2 << 32) | 7, 7];
        for (group, &hash) in hashes.iter().enumerate() {
            let free = slots.find(hash, |found| found == group).unwrap_err().unwrap();
            assert_eq!(free, (7 + group) % 8);
            slots.insert(free, hash, group as u32);
        }
        for (group, &hash) in hashes.iter().enumerate() {
            assert_eq!(slots.find(hash, |found| found == group), Ok(group));
        }
        // a key that is not there is compared only with the groups of its upper half
        let mut compared = Vec::new();
        let missing = slots.find((1 << 32) | 7, |group| {
            compared.push(group);
            false
        });
        assert_eq!((missing, compared), (Err(Some(3)), vec![0, 1]));
        Slots::default().prefetch(7);
        assert_eq!(Slots::default().find(7, |_| true), Err(None));
    }

    #[test]
    fn lots_choose_more_partitions_once_the_others_are_routed() {
        let lot = |partition: usize, count: u32| {
            let mut lot = LocalBuild::new();
            for row in 0..count {
                lot.keys[partition].push(JoinKey::Word(row.into()), 0, row);
            }
            (lot.rows, lot.bytes) = (count as usize, 10 * count as usize);
            lot
        };
        let mut lots = Lots::default();
        lots.add(lot(3, 5));
        lots.add(lot(7, 4));
        assert_eq!((lots.rows, lots.bytes, lots.keys[3], lots.keys[7]), (9, 90, 5, 4));
        assert!(lots.routed() && lots.take_unrouted().is_none());
        lots.charge();
        lots.spill_largest();
        assert_eq!(lots.spilled, 1 << 3);
        assert!(!lots.routed());
        while let Some(mut lot) = lots.take_unrouted() {
            assert_eq!((lot.charged, lots.charged), (lot.bytes, lots.bytes));
            lot.spilled = lots.spilled;
            lots.add(lot);
        }
        assert!(lots.routed());
        assert_eq!((lots.rows, lots.bytes, lots.lots.len()), (9, 90, 2));
    }

    #[test]
    fn partition_reads_handed_over_segments_in_place() {
        let mut build = KeyRows::default();
        build.push(JoinKey::Word(5), key_hash(&JoinKey::Word(5)), 0);
        let mut first = KeyRows::default();
        first.push(JoinKey::Word(5), key_hash(&JoinKey::Word(5)), 0);
        first.push(JoinKey::Word(6), key_hash(&JoinKey::Word(6)), 1);
        let mut second = KeyRows::default();
        second.push(JoinKey::Word(6), key_hash(&JoinKey::Word(6)), 0);
        let segments = vec![
            KeySegment { keys: first, first: 1 },
            KeySegment { keys: second, first: 3 },
        ];
        let partition = Partition::new((build, segments), false);
        let five = partition
            .group(key_hash(&JoinKey::Word(5)), &JoinKey::Word(5))
            .expect("5 is a key");
        let six = partition
            .group(key_hash(&JoinKey::Word(6)), &JoinKey::Word(6))
            .expect("6 is a key");
        assert_eq!(partition.rows(five), &[0, 1]);
        assert_eq!(partition.rows(six), &[2, 3]);
        assert!(
            partition
                .group(key_hash(&JoinKey::Word(8)), &JoinKey::Word(8))
                .is_none()
        );
    }

    #[test]
    fn strings_go_to_the_partitions_their_keys_go_to_one_by_one() {
        let strings = [
            "",
            "short",
            "eighteen bytes: 01",
            "a string of more than thirty-one bytes",
            "short",
        ];
        let chunk = chunk_of(&[0; 5], &strings);
        let mut vector = chunk.columns()[1].clone();
        vector.flatten(5);
        vector.set_null(1, true);
        let mut lists: Vec<KeyRows> = (0..PARTITIONS).map(|_| KeyRows::default()).collect();
        assert!(push_strings(&mut lists, &vector, 5, 10));
        let mut pushed: Vec<_> = lists
            .into_iter()
            .enumerate()
            .flat_map(|(partition, list)| {
                list.into_iter()
                    .map(move |(key, hash, row)| (row, partition, hash, key))
            })
            .collect();
        pushed.sort_by_key(|&(row, ..)| row);
        let expected: Vec<_> = string_keys_of(&vector, 5)
            .into_iter()
            .enumerate()
            .filter_map(|(row, key)| key.map(|key| (row as u32 + 10, partition_of(&key), key_hash(&key), key)))
            .collect();
        assert_eq!(expected.len(), 4);
        assert_eq!(pushed, expected);
    }

    #[test]
    fn partitions_of_one_kind_of_keys_group_their_rows() {
        let quad = |n: u64| JoinKey::Quad([n, 0, n, 9]);
        let list = |keys: &[JoinKey]| {
            let mut list = KeyRows::default();
            for (row, key) in keys.iter().enumerate() {
                list.push(key.clone(), key_hash(key), row as u32);
            }
            list
        };
        let segment = |keys: &[JoinKey], first| KeySegment {
            keys: list(keys),
            first,
        };
        // all different, then a key again in a later list and one within it; an empty list of words is no other kind
        for (second, rows) in [
            (vec![quad(3), quad(4)], vec![vec![0], vec![1], vec![2], vec![3]]),
            (
                vec![quad(1), quad(3), quad(3)],
                vec![vec![0, 2], vec![1], vec![3, 4], vec![]],
            ),
            // one of another kind among them
            (
                vec![JoinKey::Word(1), quad(1)],
                vec![vec![0, 3], vec![1], vec![], vec![]],
            ),
        ] {
            let segments = vec![segment(&[quad(1), quad(2)], 0), segment(&[], 2), segment(&second, 2)];
            let partition = Partition::new((KeyRows::default(), segments), false);
            for (n, rows) in (1..).zip(rows) {
                let key = quad(n);
                let found = partition
                    .group(key_hash(&key), &key)
                    .map(|group| partition.rows(group).to_vec());
                assert_eq!(found.unwrap_or_default(), rows, "key {n}");
            }
        }
    }

    #[test]
    fn build_columns_nothing_reads_are_not_gathered() {
        let strings: Vec<String> = (0..DICTIONARY_ROWS + 1)
            .map(|n| format!("a string of row {n}"))
            .collect();
        let strings: Vec<&str> = strings.iter().map(String::as_str).collect();
        let chunk = chunk_of(&vec![7; strings.len()], &strings);
        let mut build = JoinBuild::new(&[LogicalType::BIGINT, LogicalType::VARCHAR]);
        PhysicalJoin::append_rows(&mut build, &chunk, Vec::new());
        let finished = PhysicalJoin::finish_build(&mut build, 1, strings.len(), false, false);
        for (unread, kind) in [
            (&[][..], VectorType::Flat),
            (&[true, false], VectorType::Flat),
            (&[false, true], VectorType::Dictionary),
        ] {
            let rows = finished.build_rows(vec![9, 3], unread);
            assert_eq!(rows.columns()[1].vector_type(), kind);
            // whatever its form, the column has its values
            assert_eq!(rows.columns()[1].get_value(0), Value::varchar("a string of row 9"));
            assert_eq!(rows.columns()[1].get_value(1), Value::varchar("a string of row 3"));
        }
    }

    #[test]
    fn a_dense_build_finds_its_keys_in_an_array() {
        let keys = |words: &[(i64, u32)]| {
            let mut keys = KeyRows::default();
            for &(word, row) in words {
                keys.push(JoinKey::Word(word as u64), key_hash(&JoinKey::Word(word as u64)), row);
            }
            keys
        };
        let lists = || -> Vec<PartitionKeys> {
            vec![
                (
                    keys(&[(-3, 0), (4, 1)]),
                    vec![KeySegment {
                        keys: keys(&[(-3, 0)]),
                        first: 2,
                    }],
                ),
                (keys(&[(10, 3)]), Vec::new()),
            ]
        };
        let (min, span) = DenseKeys::range(&lists()).expect("14 values apart");
        assert_eq!((min, span), (-3, 14));
        let slots: Vec<AtomicU32> = (0..span).map(|_| AtomicU32::new(0)).collect();
        let partitions: Vec<Partition> = lists()
            .into_iter()
            .enumerate()
            .map(|(index, keys)| Partition::new_dense(keys, index, min, &slots))
            .collect();
        let dense = DenseKeys {
            min,
            slots: slots.into_iter().map(AtomicU32::into_inner).collect(),
            rows: None,
        };
        let rows = |word: i64| {
            dense
                .find(word as u64)
                .map(|(partition, group)| partitions[partition].rows(group).to_vec())
        };
        assert_eq!(rows(-3), Some(vec![0, 2]));
        assert_eq!(rows(4), Some(vec![1]));
        assert_eq!(rows(10), Some(vec![3]));
        assert_eq!(rows(5), None);
        assert_eq!(rows(11), None);
        // the hash tables, which [`DenseKeys::new`] builds the slots from, give the same groups
        let hashed: Vec<Partition> = lists().into_iter().map(|keys| Partition::new(keys, false)).collect();
        assert_eq!(DenseKeys::new(&hashed).expect("dense").slots, dense.slots);

        // a long string is not a word, and keys far apart span too many values
        let mut row = KeyRows::default();
        let key = JoinKey::Row(RowKey::from_bytes(b"a string longer than seven bytes"));
        row.push(key.clone(), key_hash(&key), 0);
        assert!(DenseKeys::range(&[(row, Vec::new())]).is_none());
        assert!(DenseKeys::range(&[(keys(&[(0, 0), (1 << 40, 1)]), Vec::new())]).is_none());
    }

    /// Integer keys looked up as words find the groups that they find as [`JoinKey`]s: keys that are there and that are
    /// not, NULLs, keys with one row and with several, in builds of few keys and of more than [`CACHED_KEYS`], in
    /// partitions or not, and keys whose slots cannot be told apart.
    #[test]
    fn words_find_the_groups_of_their_keys() {
        // the word of a hash: the steps of [`hash_word`] backwards
        fn word_of(mut hash: u64) -> u64 {
            let inverse = |x: u64| (0..6).fold(x, |y, _| y.wrapping_mul(2u64.wrapping_sub(x.wrapping_mul(y))));
            hash ^= hash >> 33;
            hash = hash.wrapping_mul(inverse(0xc4ce_b9fe_1a85_ec53));
            hash ^= hash >> 33;
            hash = hash.wrapping_mul(inverse(0xff51_afd7_ed55_8ccd));
            hash ^ (hash >> 33)
        }
        assert_eq!(word_of(hash_word(12_345)), 12_345);
        // hashes with the same upper half and the same last bits: same partition, first slot and slot contents
        let alike = |i: u64| word_of((0x1234_5678 << 32) | (i << 24) | 77);
        for count in [0usize, 1, 3000, CACHED_KEYS + 5000] {
            for (repeats, partitioned) in [(1, false), (1, true), (3, false), (3, true)] {
                let spread = |i: u64| hash_word(i + 1);
                let mut words: Vec<u64> = (0..count as u64).map(|i| spread(i / repeats)).collect();
                if count > 1 {
                    words.extend((0..20).map(alike));
                }
                let mut build = JoinBuild::new(&[]);
                build.partitioned = partitioned;
                build.count = words.len();
                for (row, &word) in words.iter().enumerate() {
                    let hash = hash_word(word);
                    let partition = if partitioned { partition_of_hash(hash) } else { 0 };
                    build.keys[partition].push(JoinKey::Word(word), hash, row as u32);
                }
                let build = PhysicalJoin::finish_build(&mut build, 1, words.len(), false, false);
                assert!(count < 2 || build.dense.is_none());
                assert_eq!(build.cached, count <= 3000 || repeats == 3);
                let probe: Vec<Option<u64>> = (0..5000u64)
                    .map(|i| match i % 7 {
                        0 => None,
                        1 => Some(alike(i % 40)),
                        2 => Some(i),
                        _ => Some(spread(i * 31 % (count as u64 + 100))),
                    })
                    .collect();
                let keys: Vec<Option<JoinKey>> = probe.iter().map(|word| word.map(JoinKey::Word)).collect();
                if build.dense.is_none() {
                    let mut found = Vec::new();
                    build.find_words(&probe, |group| found.push(group));
                    assert_eq!(found, build.find_all(&keys), "{count} keys, {repeats} each");
                    for (word, group) in probe.iter().zip(&found) {
                        let rows: Vec<u32> = group.map_or(Vec::new(), |(p, g)| build.partitions[p].rows(g).to_vec());
                        if let Some(&row) = rows.first() {
                            assert_eq!(Some(words[row as usize]), *word);
                        } else {
                            assert!(word.is_none_or(|word| count > 3000 || !words.contains(&word)));
                        }
                    }
                }
            }
        }
    }
}
