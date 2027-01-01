// Ported from the semantics of cpp-baseline/src/execution/operator/aggregate/physical_window.cpp and
// cpp-baseline/src/function/window/*.cpp @ rust-port-baseline
//
//! `PhysicalWindow`. This operator gathers its input and sorts it per window. Frames are answered by what
//! [`frame_index`] builds over the sorted rows ([`indexed`]), as C++ does with its segment and merge sort trees: for
//! counts, sums, averages, variances, `min`, `max`, `first`, `last`, `any_value`, quantiles and `mad`, the values at a
//! place of a frame and the ranks in it. The other aggregates go through the rows of each frame, which is quadratic
//! where the frames slide and not where they only grow.
//!
//! Many rows are worked on by all threads: ranges of rows for the keys and the arguments, the sort, and then parts of
//! whole partitions ([`Part`]), each with results of its own; all of them work on a partition with most of the rows.
//! Rows with PARTITION BY that are more than the memory limit has room for go to files by a hash of their partition
//! ([`super::row_spill`]), and the rows of a file are worked on by themselves as those of the others wait ([`Spilled`]).
//! Without PARTITION BY a sort puts them in order in files, and the windows are worked out as they come back ([`external`]);
//! so do the rows of one partition that there is no room for.
//! Rows that arrive in their order are not sorted ([`in_order`]). The rows leave in the same order as on one thread.

mod blocks;
mod columns;
mod distinct;
mod external;
mod frame_index;
mod in_order;
mod indexed;
mod moving;
mod packed;

use super::expression_executor::{evaluate_scalar, execute};
use super::ordered_rows::{Finished, OrderedRows, SpillBy};
use super::physical::{LocalSinkState, PhysicalOperator, SharedSourceState, SourceState, parallel_expression};
use super::row_spill::SpilledRows;
use super::sort_spill::{SortSpill, SortedInput};
use super::temporary::Buffered;
use super::{temporary, workers};
use crate::function::aggregates::{AggregateKind, AggregateState, ordered_as_stored, value_key_buffer};
use crate::planner::expression::{BoundExpr, BoundExprKind, BoundWindow, WindowFunction};
use columns::{joined, reordered};
use frame_index::{morsels, written};
use parking_lot::Mutex;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{OrderModifiers, SortKeys};
use pintaildb_common::types::{LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::{WindowBoundary, WindowExclude};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

#[derive(Debug)]
pub struct PhysicalWindow {
    types: Vec<LogicalType>,
    windows: Vec<BoundWindow>,
    children: Vec<Box<dyn PhysicalOperator>>,
    /// `debug_window_mode = 'separate'`: each frame is gone through row by row (`WindowNaiveAggregator`)
    naive: bool,
    rows: OrderedRows,
    output: Mutex<Option<Arc<Output>>>,
    /// in place of `output`, the rows that are in files
    spilled: Mutex<Option<Arc<Spilled>>>,
    /// or without PARTITION BY, the rows in their order, whose results come as they are read
    sorted: Mutex<Option<Arc<SortedInput>>>,
    /// where the rows of one partition can go the same way
    one_partition: Option<OnePartition>,
}

/// Windows without their partitions, and the order they take rows in.
type OnePartition = (Vec<BoundWindow>, Vec<(BoundExpr, OrderModifiers)>);

/// The rows of a window operator that went to files, each with all rows of its partitions.
#[derive(Debug)]
struct Spilled {
    /// in the order that their rows leave
    files: Vec<Mutex<Option<SpilledRows>>>,
    /// how many of them are worked on at once: as many as have room together, whichever they are. So no thread has to wait
    /// for another's rows to leave
    at_once: usize,
    /// a thread's share of the room there is: all threads work on a file that needs more
    share: usize,
    /// The bytes that a file may need: one of a partition that needs more is sorted on disk. Then one thread hands on the
    /// rows of all files, as they come: the rows that a thread gives of a file may be kept until it is done with it. `None`
    /// where there is no such file, or the windows can't go on from row to row
    room: Option<usize>,
}

/// The rows of a file with their results, and what they take of the memory limit until they have left.
struct Evaluated {
    output: Output,
    _memory: Buffered,
}

/// The rows of a window operator for threads.
enum Rows {
    InMemory(Arc<Output>),
    Spilled(Arc<Spilled>),
}

/// Where one thread that reads all rows of a window operator is.
#[derive(Default)]
struct WindowScan {
    /// the next vector of the rows in memory, or of those of a file
    batch: usize,
    /// the next file
    file: usize,
    current: Option<Evaluated>,
    sorted: Option<external::SortedScan>,
}

/// The rows of a window operator, which leave it a vector at a time in the order of one of its windows.
#[derive(Debug)]
struct Output {
    order: Arc<Sorted>,
    input: Input,
    /// the results of each window by its positions, and where its order is another one, the position of each row
    results: Vec<(Vector, Option<Vec<u32>>)>,
}

/// The rows of the input of a window.
#[derive(Debug)]
enum Input {
    /// its columns, by row
    Columns(Vec<Vector>),
    /// the rows as they came, which is their order, and the position of the first of each chunk
    Chunks(Arc<Vec<DataChunk>>, Vec<usize>),
    /// the same of rows in the opposite order: the chunks from the last to the first, whose rows are to be turned around
    Backwards(Vec<DataChunk>, Vec<usize>),
}

impl Output {
    /// How many vectors of rows there are.
    fn batches(&self) -> usize {
        match &self.input {
            Input::Columns(_) => self.order.rows.len().div_ceil(STANDARD_VECTOR_SIZE),
            Input::Chunks(chunks, _) => chunks.len(),
            Input::Backwards(chunks, _) => chunks.len(),
        }
    }

    /// The vector of rows at `batch`, which share the columns; `None` past the last.
    fn chunk(&self, batch: usize) -> Option<DataChunk> {
        if batch >= self.batches() {
            return None;
        }
        let first = match &self.input {
            Input::Columns(_) => batch * STANDARD_VECTOR_SIZE,
            Input::Chunks(_, starts) | Input::Backwards(_, starts) => starts[batch],
        };
        let count = match &self.input {
            Input::Columns(_) => STANDARD_VECTOR_SIZE.min(self.order.rows.len() - first),
            Input::Chunks(chunks, _) => chunks[batch].len(),
            Input::Backwards(chunks, _) => chunks[batch].len(),
        };
        let rows = &self.order.rows[first..first + count];
        let sliced = |column: &Vector, sel: &SelectionVector| {
            let mut column = column.clone();
            column.slice(sel, count);
            column
        };
        let mut columns: Vec<Vector> = match &self.input {
            Input::Columns(columns) => {
                let sel = SelectionVector::from_vec(rows.iter().map(|&row| row as u32).collect());
                columns.iter().map(|column| sliced(column, &sel)).collect()
            }
            Input::Chunks(chunks, _) => {
                let chunk = &chunks[batch];
                (0..chunk.column_count())
                    .map(|column| chunk.column(column).clone())
                    .collect()
            }
            Input::Backwards(chunks, _) => {
                let chunk = &chunks[batch];
                let sel = SelectionVector::from_vec((0..count as u32).rev().collect());
                (0..chunk.column_count())
                    .map(|column| sliced(chunk.column(column), &sel))
                    .collect()
            }
        };
        let in_order = SelectionVector::from_vec((first as u32..(first + count) as u32).collect());
        for (result, positions) in &self.results {
            columns.push(match positions {
                Some(positions) => {
                    let sel = rows.iter().map(|&row| positions[row]).collect();
                    sliced(result, &SelectionVector::from_vec(sel))
                }
                None => sliced(result, &in_order),
            });
        }
        Some(DataChunk::from_columns(columns, count))
    }
}

/// [`pintaildb_common::hash::hash_bytes`] of a key, for a map by keys.
#[derive(Default)]
struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        self.0 ^= pintaildb_common::hash::hash_bytes(bytes);
    }
    fn write_usize(&mut self, _: usize) {
        // the length of the key, which the hash of its bytes takes in
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Fewer rows than this are worked on by one thread.
const PARALLEL_ROWS: usize = 1 << 14;

/// The rows a part has at least, where there are several.
const PART_ROWS: usize = 1 << 12;

/// What the rows of a file may take with the work on them, however little memory there is: less is not worth the files.
const MIN_ROOM: usize = 1 << 20;

/// Vectors of output that a thread takes at a time.
const OUTPUT_MORSEL: usize = 8;

/// `count` things in about two ranges per thread, all of them in one for one thread.
fn ranges(count: usize, threads: usize) -> Vec<Range<usize>> {
    let ranges = if threads < 2 {
        1
    } else {
        (threads * 2).clamp(1, count.max(1))
    };
    (0..ranges)
        .map(|at| count * at / ranges..count * (at + 1) / ranges)
        .collect()
}

/// The place of each row's key among the different keys in their order.
fn key_ranks(keys: &SortKeys, threads: usize) -> Result<Vec<u32>> {
    // the different keys of each range of rows, and which of them each row has
    let ranges = ranges(keys.len(), threads);
    let found = workers::parts(threads, ranges.len(), |range| {
        let mut ids: HashMap<&[u8], u32, std::hash::BuildHasherDefault<KeyHasher>> = HashMap::default();
        let mut distinct: Vec<&[u8]> = Vec::new();
        let rows: Vec<u32> = ranges[range]
            .clone()
            .map(|row| {
                let key = &keys[row];
                *ids.entry(key).or_insert_with(|| {
                    distinct.push(key);
                    distinct.len() as u32 - 1
                })
            })
            .collect();
        Ok((rows, distinct))
    })?;
    let mut all: Vec<&[u8]> = found
        .iter()
        .flat_map(|(_, distinct)| distinct.iter().copied())
        .collect();
    if threads > 1 {
        workers::install(|| all.par_sort_unstable());
    } else {
        all.sort_unstable();
    }
    all.dedup();
    let ranks = workers::parts(threads, found.len(), |range| {
        let (rows, distinct) = &found[range];
        let rank_of: Vec<u32> = distinct
            .iter()
            .map(|key| all.partition_point(|other| other < key) as u32)
            .collect();
        Ok(rows.iter().map(|&id| rank_of[id as usize]).collect::<Vec<u32>>())
    })?;
    Ok(ranks.concat())
}

impl PhysicalWindow {
    pub fn new(types: Vec<LogicalType>, windows: Vec<BoundWindow>, children: Vec<Box<dyn PhysicalOperator>>) -> Self {
        let input = types[..types.len() - windows.len()].to_vec();
        // the windows of an operator have the same partitions ([`plan`]); threads work on the files
        let partitions = &windows[0].partitions;
        let naive = NAIVE.get();
        let spill_by = if partitions.is_empty() {
            external::order(&windows).filter(|_| !naive).map(SpillBy::Order)
        } else {
            (windows.iter().all(parallel_window)).then(|| SpillBy::Partitions(partitions.clone()))
        };
        let one_partition = matches!(spill_by, Some(SpillBy::Partitions(_)))
            .then(|| {
                let mut windows = windows.clone();
                windows.iter_mut().for_each(|window| window.partitions.clear());
                external::order(&windows).map(|order| (windows, order))
            })
            .flatten();
        Self {
            rows: OrderedRows::for_work(input, MemoryTag::Window, work_bytes(&windows), spill_by),
            output: Mutex::new(None),
            spilled: Mutex::new(None),
            sorted: Mutex::new(None),
            one_partition,
            types,
            windows,
            children,
            naive,
        }
    }

    /// The results of the windows for `chunks`, of `count` rows, on up to `threads` threads.
    fn evaluate(&self, chunks: Arc<Vec<DataChunk>>, count: usize, threads: usize) -> Result<Output> {
        let allowed = if self.windows.iter().all(parallel_window) {
            threads
        } else {
            1
        };
        let threads = if count >= PARALLEL_ROWS { allowed } else { 1 };
        // where the rows can't go to files, the window stays within the memory limit or fails
        let memory = temporary::current();
        let mut work = (!memory.can_spill()).then(|| memory.held(MemoryTag::Window));
        if work.is_some() {
            // the rows and their copy in joined columns, which are only counted while nothing else needs the room, and
            // what the output keeps of each
            let rows: usize = chunks.iter().map(temporary::estimated_bytes).sum();
            hold(&mut work, 2 * rows + count * output_bytes(&self.windows))?;
        }
        // windows over the same partitions and orders share their sort
        let mut sorts: HashMap<String, Arc<Sorted>> = HashMap::new();
        let mut results = Vec::with_capacity(self.windows.len());
        // `PhysicalWindow::order_idx`: the rows leave in the order of the window with the most orders
        let mut most_orders = 0;
        for (at, window) in self.windows.iter().enumerate() {
            if window.orders.len() > self.windows[most_orders].orders.len() {
                most_orders = at;
            }
        }
        let mut first_order = None;
        // the frames of RANGE with an offset are searched for in the sort keys
        let searches_keys = self.windows.iter().any(|window| {
            let by_range = |boundary| {
                matches!(
                    boundary,
                    WindowBoundary::ExprPrecedingRange | WindowBoundary::ExprFollowingRange
                )
            };
            by_range(window.start) || by_range(window.end)
        });
        for (at, window) in self.windows.iter().enumerate() {
            let key = format!("{:?}{:?}", window.partitions, window.orders);
            let sorted = match sorts.get(&key) {
                Some(sorted) => sorted.clone(),
                None => {
                    // without sort keys, where nothing is searched for in them
                    let without_keys = if searches_keys {
                        None
                    } else {
                        match in_order::sorted(window, &chunks, count, threads)? {
                            None => packed::sorted(window, &chunks, count, threads)?,
                            sorted => sorted,
                        }
                    };
                    let sorted = match without_keys {
                        Some(sorted) => sorted,
                        None => Sorted::new(window, &chunks, count, threads)?,
                    };
                    hold(&mut work, sorted.memory_bytes())?;
                    let sorted = Arc::new(sorted);
                    sorts.insert(key, sorted.clone());
                    sorted
                }
            };
            crate::execution::interrupt::check()?;
            let inputs = Inputs::new(window, &chunks, count, threads)?;
            // the arguments and the frames' index go once the window is done
            let kept = work.as_ref().map(temporary::Held::bytes);
            hold(&mut work, inputs.memory_bytes(count))?;
            // a part with more rows than a thread's share has one partition, or few: the threads work on it together,
            // and on the others each on its own
            let together = |part: &Part| threads > 1 && part.range.len() >= PARALLEL_ROWS.max(count / threads);
            let evaluate = |part: &Part, share: usize| {
                let mut evaluation = Evaluation::new(window, &sorted, part, &inputs, share)?;
                if threads == 1 {
                    evaluation.allowed = allowed;
                }
                evaluation.run(self.naive)
            };
            let mut parts = workers::parts(threads, sorted.parts.len(), |part| {
                let part = &sorted.parts[part];
                if together(part) {
                    return Ok(Vec::new());
                }
                evaluate(part, 1)
            })?;
            for (part, pieces) in sorted.parts.iter().zip(&mut parts) {
                if together(part) {
                    *pieces = evaluate(part, threads)?;
                }
            }
            let parts: Pieces = parts.into_iter().flatten().collect();
            results.push((sorted.clone(), parts));
            drop(inputs);
            if let (Some(held), Some(kept)) = (&mut work, kept) {
                held.set(kept, String::new)?;
            }
            if at == most_orders {
                first_order = Some(sorted);
            }
        }
        let first_order = first_order.expect("a window operator has windows");
        // the columns of the input, then the results
        let width = self.types.len() - self.windows.len();
        let starts_of = |chunks: &[DataChunk]| {
            let mut starts = Vec::with_capacity(chunks.len());
            let mut first = 0;
            for chunk in chunks {
                starts.push(first);
                first += chunk.len();
            }
            starts
        };
        let has_empty = chunks.iter().any(|chunk| chunk.is_empty());
        let input = if first_order.in_order && !has_empty {
            Input::Chunks(chunks.clone(), starts_of(&chunks))
        } else if first_order.backwards && !has_empty {
            let chunks: Vec<DataChunk> = chunks.iter().rev().cloned().collect();
            let starts = starts_of(&chunks);
            Input::Backwards(chunks, starts)
        } else {
            let columns = self.types[..width].iter().enumerate().map(|(column, ty)| {
                let pieces = chunks
                    .iter()
                    .map(|chunk| (chunk.column(column).clone(), chunk.len()))
                    .collect();
                joined(ty, pieces, count, threads)
            });
            Input::Columns(columns.collect::<Result<_>>()?)
        };
        let evaluated = (results.iter_mut().zip(&self.windows))
            .map(|((_, pieces), window)| joined(&window.return_type, std::mem::take(pieces), count, threads))
            .collect::<Result<Vec<Vector>>>()?;
        let results = evaluated
            .into_iter()
            .zip(results)
            .map(|(result, (sorted, _))| {
                let positions = (!Arc::ptr_eq(&sorted, &first_order)).then(|| {
                    let mut positions = vec![0u32; count];
                    for (position, &row) in sorted.rows.iter().enumerate() {
                        positions[row] = position as u32;
                    }
                    positions
                });
                (result, positions)
            })
            .collect();
        // the columns of the output keep the strings they share with the chunks
        Ok(Output {
            order: first_order,
            input,
            results,
        })
    }

    /// What the rows of `file` take in memory with the work on them, and with their places as they are read.
    fn needed(&self, file: &SpilledRows) -> usize {
        2 * file.bytes() + file.len() * (work_bytes(&self.windows) + size_of::<u128>())
    }

    /// Splits files that need more than a thread's share, where that helps, and says which are worked on at once.
    fn plan_files(&self, files: Vec<SpilledRows>, threads: usize) -> Result<Spilled> {
        // the rest is for the operators that the rows go to
        let room = temporary::current().limit() / 2;
        let share = (room / threads).max(MIN_ROOM);
        let input = &self.types[..self.types.len() - self.windows.len()];
        let split = |file: SpilledRows| {
            let mut done = Vec::new();
            let mut pending = vec![file];
            while let Some(file) = pending.pop() {
                if self.needed(&file) > share && file.can_split() {
                    let mut parts = file.split(input, &self.windows[0].partitions, MemoryTag::Window)?;
                    // popped from the back: the first part goes first
                    parts.reverse();
                    pending.extend(parts);
                } else {
                    done.push(file);
                }
            }
            Ok(done)
        };
        let files: Vec<_> = files.into_iter().map(|file| Mutex::new(Some(file))).collect();
        let files = workers::parts(threads, files.len(), |index| {
            split(files[index].lock().take().expect("each file is taken once"))
        })?;
        // those that need more are of one large partition each. They come last: the rows of the others would have to wait for
        // theirs
        let (mut files, large): (Vec<_>, Vec<_>) =
            files.into_iter().flatten().partition(|file| self.needed(file) <= share);
        files.extend(large);
        // one with more than there is room for goes past it in any case: others may still run beside it
        let mut needed: Vec<usize> = files.iter().map(|file| self.needed(file).min(room / 4 * 3)).collect();
        needed.sort_unstable_by(|a, b| b.cmp(a));
        let mut together = 0;
        let fit = needed.iter().take_while(|&&needed| {
            together += needed;
            together <= room
        });
        let at_once = fit.count().clamp(1, threads);
        // to be tested with few rows, all of one partition
        let forced = temporary::current().forces_spill() && files.len() == 1;
        let most = if forced { 0 } else { room };
        let sorted = self.one_partition.is_some() && files.iter().any(|file| self.is_sorted(file, most));
        Ok(Spilled {
            at_once,
            share,
            room: sorted.then_some(most),
            files: files.into_iter().map(|file| Mutex::new(Some(file))).collect(),
        })
    }

    /// Whether `file` is of one partition that needs more than `most` bytes.
    fn is_sorted(&self, file: &SpilledRows, most: usize) -> bool {
        file.is_one_partition() && self.needed(file) > most
    }

    /// The rows of `file`, all of one partition, with their results as they come from a sort.
    fn sort_file(&self, file: SpilledRows) -> Result<external::SortedScan> {
        let (windows, order) = self.one_partition.as_ref().expect("the windows go on from row to row");
        let width = self.types.len() - self.windows.len();
        let mut types = self.types[..width].to_vec();
        types.push(LogicalType::UHUGEINT);
        // peers in the order they came in
        let mut order = order.clone();
        let place = BoundExpr::new(BoundExprKind::Reference(width), LogicalType::UHUGEINT);
        order.push((place, OrderModifiers::ASC_NULLS_LAST));
        let sort = SortSpill::new(&types, order);
        let chunks = file.into_placed()?;
        // which thread takes which rows doesn't matter: their places tell them apart
        let threads = temporary::current().threads().max(1);
        workers::parts(threads, threads, |_| {
            let mut local = None;
            loop {
                crate::execution::interrupt::check()?;
                let Some((_, chunk)) = chunks.next_chunk()? else {
                    break;
                };
                sort.sink(&mut local, 0, 0, &chunk)?;
            }
            sort.end(local);
            Ok(())
        })?;
        drop(chunks);
        let rows = Arc::new(sort.finish()?);
        Ok(external::SortedScan::new(rows, windows, width))
    }

    /// The results for the rows of `file`, which count for the memory limit until they have left.
    fn evaluate_file(&self, file: SpilledRows, threads: usize) -> Result<Evaluated> {
        crate::execution::interrupt::check()?;
        let count = file.len();
        let kept = file.bytes() + count * output_bytes(&self.windows);
        let memory = Buffered::new(MemoryTag::Window);
        memory.add(self.needed(&file));
        let output = self.evaluate(Arc::new(file.read(threads)?), count, threads)?;
        memory.set(kept);
        Ok(Evaluated {
            output,
            _memory: memory,
        })
    }
}

/// Takes `bytes` more for the work on the rows from the memory limit, or fails with C++'s out-of-memory error. `work`
/// is `None` where the rows can go to files, which keeps them within the limit.
fn hold(work: &mut Option<temporary::Held>, bytes: usize) -> Result<()> {
    match work {
        Some(held) => held.set(held.bytes() + bytes, || temporary::block_error(bytes)),
        None => Ok(()),
    }
}

/// What `keys` take.
fn keys_bytes(keys: &SortKeys) -> usize {
    keys.iter().map(|key| key.len() + size_of::<usize>()).sum()
}

/// The bytes that sorting and evaluating `windows` hold at once for each row, besides the row and its copy in joined
/// columns: what the output keeps, and the larger of what the sort takes for a while and what evaluating a window does.
fn work_bytes(windows: &[BoundWindow]) -> usize {
    let evaluating = |window: &BoundWindow| {
        let arguments: usize = window
            .children
            .iter()
            .map(|child| value_bytes(&child.return_type))
            .sum();
        size_of::<(usize, usize)>() + arguments
    };
    let sorting = size_of::<(u128, usize)>();
    windows.iter().map(evaluating).fold(sorting, usize::max) + output_bytes(windows)
}

/// What the output of `windows` keeps for a row besides its columns: its place in the order, and the results.
fn output_bytes(windows: &[BoundWindow]) -> usize {
    let results = windows.iter().map(|window| value_bytes(&window.return_type));
    size_of::<usize>() + results.sum::<usize>()
}

fn value_bytes(ty: &LogicalType) -> usize {
    ty.physical_type().size().max(1)
}

thread_local! {
    /// `enable_optimizer`: without it, no window streams
    static STREAMING: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

thread_local! {
    static NAIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the windows planned next go through each frame row by row, from `debug_window_mode`.
pub fn set_naive(enabled: bool) {
    NAIVE.set(enabled);
}

/// Whether windows can stream, from `enable_optimizer`.
pub fn set_streaming(enabled: bool) {
    STREAMING.with(|s| s.set(enabled));
}

/// `GetSources`: how many sources feed the pipeline of `op`.
fn sources(op: &dyn PhysicalOperator) -> usize {
    if op.name() == "UNION" {
        return op.children().iter().map(|child| sources(child.as_ref())).sum();
    }
    if op.is_source() || op.children().is_empty() {
        return 1;
    }
    sources(op.children()[op.streamed_child()].as_ref())
}

/// `PhysicalPlanGenerator::CreatePlan(LogicalWindow &)`: the windows that share their partitions
/// and whose orders are prefixes of one another are computed together; each such group is a
/// window operator on top of the one before, and a projection puts the results back in place.
/// Streaming windows go in one operator below the others. The rows leave in the order of the last group, ties in the order the group below left them.
pub fn plan(
    types: Vec<LogicalType>,
    windows: Vec<BoundWindow>,
    mut children: Vec<Box<dyn PhysicalOperator>>,
) -> Box<dyn PhysicalOperator> {
    let input_width = types.len() - windows.len();
    // the streaming windows come first, in one operator, and the others go on top of them
    let can_stream = STREAMING.with(std::cell::Cell::get) && children.len() == 1 && sources(children[0].as_ref()) == 1;
    let streaming: Vec<usize> = if can_stream {
        (0..windows.len())
            .filter(|&at| super::streaming_window::is_streaming(&windows[at]))
            .collect()
    } else {
        Vec::new()
    };
    let text = |expr: &BoundExpr| format!("{expr:?}");
    let partitions_equivalent = |a: &BoundWindow, b: &BoundWindow| {
        a.partitions.len() == b.partitions.len() && {
            let others: Vec<String> = b.partitions.iter().map(text).collect();
            a.partitions.iter().all(|p| others.contains(&text(p)))
        }
    };
    let shared_orders = |a: &BoundWindow, b: &BoundWindow| {
        a.orders
            .iter()
            .zip(&b.orders)
            .take_while(|((x, xm), (y, ym))| xm == ym && text(x) == text(y))
            .count()
    };
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut remaining: Vec<usize> = (0..windows.len()).filter(|at| !streaming.contains(at)).collect();
    while !remaining.is_empty() {
        let mut over = remaining[0];
        let mut matching = Vec::new();
        let mut unprocessed = Vec::new();
        for &at in &remaining {
            if at == over && matching.is_empty() {
                matching.push(at);
                continue;
            }
            let (over_window, window) = (&windows[over], &windows[at]);
            if !partitions_equivalent(over_window, window) {
                unprocessed.push(at);
                continue;
            }
            let prefix = shared_orders(over_window, window);
            if prefix != over_window.orders.len().min(window.orders.len()) {
                unprocessed.push(at);
                continue;
            }
            matching.push(at);
            if prefix < window.orders.len() {
                over = at;
            }
        }
        remaining = unprocessed;
        groups.push(matching);
    }
    let mut slots: Vec<Option<BoundWindow>> = windows.into_iter().map(Some).collect();
    let mut layer_types = types[..input_width].to_vec();
    let mut position = vec![0; slots.len()];
    let mut plan: Option<Box<dyn PhysicalOperator>> = None;
    if !streaming.is_empty() {
        let mut group_windows = Vec::with_capacity(streaming.len());
        for &at in &streaming {
            position[at] = layer_types.len();
            layer_types.push(types[input_width + at].clone());
            group_windows.push(slots[at].take().expect("each window is in one group"));
        }
        plan = Some(Box::new(super::streaming_window::PhysicalStreamingWindow::new(
            layer_types.clone(),
            group_windows,
            std::mem::take(&mut children),
        )));
    }
    for group in groups {
        let mut group_windows = Vec::with_capacity(group.len());
        for at in group {
            position[at] = layer_types.len();
            layer_types.push(types[input_width + at].clone());
            group_windows.push(slots[at].take().expect("each window is in one group"));
        }
        let below = match plan.take() {
            Some(op) => vec![op],
            None => std::mem::take(&mut children),
        };
        plan = Some(Box::new(PhysicalWindow::new(layer_types.clone(), group_windows, below)));
    }
    let expressions = (0..types.len())
        .map(|column| {
            let source = if column < input_width {
                column
            } else {
                position[column - input_width]
            };
            BoundExpr::new(
                crate::planner::expression::BoundExprKind::Reference(source),
                types[column].clone(),
            )
        })
        .collect();
    Box::new(super::physical::PhysicalProjection {
        types,
        expressions,
        children: vec![plan.expect("at least one group")],
    })
}

impl PhysicalOperator for PhysicalWindow {
    fn name(&self) -> &'static str {
        "WINDOW"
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
        self.rows.sink(chunk)
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        self.rows.start_thread()
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        self.rows.sink_on_thread(local, batch, chunk)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        self.rows.end_thread(local)
    }
    fn finalize(&self) -> Result<()> {
        let threads = temporary::current().threads().max(1);
        match self.rows.finish()? {
            Finished::InMemory => {}
            Finished::Files(files) => {
                *self.spilled.lock() = Some(Arc::new(self.plan_files(files, threads)?));
                return Ok(());
            }
            Finished::Sorted(rows) => {
                *self.sorted.lock() = Some(rows);
                return Ok(());
            }
        }
        let chunks = self.rows.chunks();
        let count = chunks.iter().map(DataChunk::len).sum();
        if count == 0 {
            return Ok(());
        }
        *self.output.lock() = Some(Arc::new(self.evaluate(chunks, count, threads)?));
        self.rows.end_work(count, output_bytes(&self.windows));
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(WindowScan::default())
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let scan: &mut WindowScan = state.downcast_mut().expect("window scan state");
        if let Some(sorted) = &mut scan.sorted {
            if let Some(chunk) = sorted.next_chunk()? {
                return Ok(Some(chunk));
            }
            // its files go now
            scan.sorted = None;
            if scan.file == 0 {
                *self.sorted.lock() = None;
            }
        }
        if let Some(rows) = self.sorted.lock().clone() {
            let width = self.types.len() - self.windows.len();
            let sorted = external::SortedScan::new(rows, &self.windows, width);
            return scan.sorted.insert(sorted).next_chunk();
        }
        let spilled = self.spilled.lock().clone();
        let Some(spilled) = spilled else {
            let output = self.output.lock().clone();
            let chunk = output.and_then(|output| output.chunk(scan.batch));
            scan.batch += 1;
            return Ok(chunk);
        };
        let threads = temporary::current().threads().max(1);
        loop {
            if let Some(evaluated) = &scan.current {
                if let Some(chunk) = evaluated.output.chunk(scan.batch) {
                    scan.batch += 1;
                    return Ok(Some(chunk));
                }
                scan.current = None;
            }
            let Some(file) = spilled.files.get(scan.file) else {
                return Ok(None);
            };
            scan.file += 1;
            scan.batch = 0;
            let Some(file) = file.lock().take() else {
                continue;
            };
            if spilled.room.is_some_and(|room| self.is_sorted(&file, room)) {
                return scan.sorted.insert(self.sort_file(file)?).next_chunk();
            }
            scan.current = Some(self.evaluate_file(file, threads)?);
        }
    }
    /// The rows in their order, some vectors a morsel; or those of a file each.
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        let (rows, morsels) = match self.spilled.lock().clone() {
            Some(spilled) if spilled.room.is_some() => return None,
            Some(spilled) => {
                let files = spilled.files.len();
                (Rows::Spilled(spilled), files)
            }
            None => {
                let output = self.output.lock().clone()?;
                let morsels = output.batches().div_ceil(OUTPUT_MORSEL);
                (Rows::InMemory(output), morsels)
            }
        };
        (morsels > 1).then(|| (Box::new(rows) as SharedSourceState, morsels))
    }
    fn source_threads(&self, state: &SharedSourceState, threads: usize) -> usize {
        match state.downcast_ref().expect("the rows of a window") {
            Rows::InMemory(_) => threads,
            Rows::Spilled(spilled) => threads.min(spilled.at_once),
        }
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        match state.downcast_ref().expect("the rows of a window") {
            Rows::InMemory(output) => (index * OUTPUT_MORSEL..(index + 1) * OUTPUT_MORSEL)
                .map_while(|batch| output.chunk(batch))
                .try_for_each(emit),
            Rows::Spilled(spilled) => {
                let Some(file) = spilled.files[index].lock().take() else {
                    return Ok(());
                };
                let all = temporary::current().threads().max(1);
                let threads = if self.needed(&file) > spilled.share {
                    all
                } else {
                    all.div_ceil(spilled.at_once)
                };
                let Evaluated { output, _memory } = self.evaluate_file(file, threads)?;
                (0..output.batches())
                    .map_while(|batch| output.chunk(batch))
                    .try_for_each(emit)
            }
        }
    }
}

/// Whether threads can evaluate what `window` is of.
fn parallel_window(window: &BoundWindow) -> bool {
    let orders = window.orders.iter().chain(&window.arg_orders).map(|(expr, _)| expr);
    window
        .partitions
        .iter()
        .chain(&window.children)
        .chain(orders)
        .chain(&window.filter)
        .chain(&window.start_expr)
        .chain(&window.end_expr)
        .all(parallel_expression)
}

/// The rows a loop has worked on since it last checked the query's interrupt: for loops whose work per step varies
/// (each step a frame, of one row or of all of them), checked every [`CHECK_EVERY`] rows of work.
#[derive(Default)]
pub(super) struct Work(usize);

impl Work {
    /// The work of the result of `state`, which may be far more than that of the rows the state took since the one
    /// before. That of a user-defined aggregate may be any, so it is checked each time.
    pub(super) fn add_result(&mut self, state: &AggregateState) -> Result<()> {
        self.add(state.values_per_result().unwrap_or(CHECK_EVERY))
    }

    fn add(&mut self, rows: usize) -> Result<()> {
        self.0 += rows + 1;
        if self.0 >= CHECK_EVERY {
            self.0 = 0;
            crate::execution::interrupt::check()?;
        }
        Ok(())
    }
}

/// Rows gone through, over all frames, that are worth a range of their own for a thread.
const PARALLEL_WORK: usize = 1 << 16;

/// How many rows `frames` have together.
fn rows_of(frames: &[(usize, usize)]) -> usize {
    frames.iter().map(|frame| frame.1.saturating_sub(frame.0)).sum()
}

/// How many rows a loop over them goes between checks of the query's interrupt.
const CHECK_EVERY: usize = 4096;

/// The query's interrupt (Stop, a deadline), checked at every [`CHECK_EVERY`]th row of a loop over the rows: the
/// operator's work happens in `finalize`, which no pipeline check reaches, and on many rows it takes a while
/// (`InterruptCheck` in the C++ window tasks).
fn check_at(row: usize) -> Result<()> {
    if row.is_multiple_of(CHECK_EVERY) {
        crate::execution::interrupt::check()?;
    }
    Ok(())
}

/// The query's interrupt, checked where the rows of a `frame` are gone through, whether they count or not: frames that
/// are not checked are so short that [`check_at`] each position is enough.
fn check_frame(frame: (usize, usize)) -> Result<()> {
    if frame.1.saturating_sub(frame.0) >= CHECK_EVERY {
        crate::execution::interrupt::check()?;
    }
    Ok(())
}

fn invalid_input(message: &str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

fn out_of_range(message: &str) -> Error {
    Error::new(ErrorKind::OutOfRange, message)
}

/// What `of` is for each of the chunks, which threads go through in ranges.
fn per_chunk<T: Send>(
    chunks: &[DataChunk],
    threads: usize,
    of: impl Fn(&DataChunk) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let ranges = ranges(chunks.len(), threads);
    let parts = workers::parts(threads, ranges.len(), |range| {
        chunks[ranges[range].clone()]
            .iter()
            .map(|chunk| {
                crate::execution::interrupt::check()?;
                of(chunk)
            })
            .collect::<Result<Vec<T>>>()
    })?;
    Ok(parts.into_iter().flatten().collect())
}

/// What `expr` is for each of the rows, by row, in one flat vector.
fn evaluate_vector(expr: &BoundExpr, chunks: &[DataChunk], count: usize, threads: usize) -> Result<Vector> {
    let columns = per_chunk(chunks, threads, |chunk| Ok((execute(expr, chunk)?, chunk.len())))?;
    joined(&expr.return_type, columns, count, threads)
}

/// Results of rows that follow each other, each with how many it has.
type Pieces = Vec<(Vector, usize)>;

/// The results of a window, by position.
struct Results {
    column: Vector,
    len: usize,
    /// states whose results come next: numbers, finalized a vector at a time
    pending: Vec<AggregateState>,
}

impl Results {
    fn new(window: &BoundWindow, count: usize) -> Self {
        Self {
            column: Vector::new(window.return_type.clone(), count.max(1)),
            len: 0,
            pending: Vec::new(),
        }
    }

    fn push(&mut self, value: &Value) -> Result<()> {
        self.column.set_value(self.len, value)?;
        self.len += 1;
        Ok(())
    }

    /// The result of `state`, with those of the states before it once they are a vector's.
    fn push_state(&mut self, state: AggregateState, window: &BoundWindow) -> Result<()> {
        self.pending.push(state);
        if self.pending.len() == STANDARD_VECTOR_SIZE {
            self.flush(window)?;
        }
        Ok(())
    }

    fn flush(&mut self, window: &BoundWindow) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let function = window.aggregate.as_ref().expect("an aggregate window has a function");
        let input_type = window.children.first().map(|c| &c.return_type);
        let count = self.pending.len();
        let mut column = Vector::new(window.return_type.clone(), count);
        function.finalize_into(&self.pending, &window.return_type, input_type, &mut column)?;
        self.column
            .copy_range_from(&column, 0, count, self.len, StringCopy::Deep);
        self.len += count;
        self.pending.clear();
        Ok(())
    }
}

/// The value of `expr` for each of the rows, by row.
fn evaluate(expr: &BoundExpr, chunks: &[DataChunk], threads: usize) -> Result<Vec<Value>> {
    let values = per_chunk(chunks, threads, |chunk| {
        let column = execute(expr, chunk)?;
        Ok((0..chunk.len())
            .map(|row| column.get_value(row))
            .collect::<Vec<Value>>())
    })?;
    Ok(values.into_iter().flatten().collect())
}

/// The sort keys of an order, by row.
struct OrderKeys {
    keys: SortKeys,
    /// how many bytes all of them start with
    common: usize,
    /// the places of the bytes that are not the same in all of them, a key that ends before one having 0 there; `None`
    /// where those are many. No key starts with all of another one, so that these bytes order the keys.
    differing: Option<Vec<usize>>,
}

/// The bytes of keys, each of up to [`Shape::BYTES`], that differ from those of the first one.
struct Shape {
    first: [u8; Self::BYTES],
    differs: [u8; Self::BYTES],
}

impl Shape {
    const BYTES: usize = 64;
    /// the most bytes keys can differ in to be sorted by them
    const DIFFERING: usize = 16;

    /// `None` where a key is longer, or they differ in many bytes.
    fn of(keys: &SortKeys) -> Option<Self> {
        let mut shape = Self {
            first: [0; Self::BYTES],
            differs: [0; Self::BYTES],
        };
        shape.first.get_mut(..keys[0].len())?.copy_from_slice(&keys[0]);
        let first = shape.first;
        let length = keys[0].len();
        for (row, key) in keys.iter().enumerate() {
            let differs = shape.differs.get_mut(..key.len().max(length))?;
            let (with, without) = differs.split_at_mut(key.len());
            for ((differs, byte), first) in with.iter_mut().zip(key).zip(&first) {
                *differs |= byte ^ first;
            }
            for (differs, first) in without.iter_mut().zip(&first[key.len()..]) {
                *differs |= first;
            }
            if row % STANDARD_VECTOR_SIZE == 0 && shape.places().count() > Self::DIFFERING {
                return None;
            }
        }
        Some(shape)
    }

    fn and(mut self, other: &Self) -> Self {
        for at in 0..Self::BYTES {
            self.differs[at] |= other.differs[at] | (self.first[at] ^ other.first[at]);
        }
        self
    }

    fn places(&self) -> impl Iterator<Item = usize> {
        (0..Self::BYTES).filter(|&at| self.differs[at] != 0)
    }
}

/// The sort key of each row in `orders`, by row, and how many bytes all of them start with.
fn order_keys(
    orders: &[(&BoundExpr, OrderModifiers)],
    chunks: &[DataChunk],
    count: usize,
    threads: usize,
) -> Result<OrderKeys> {
    if orders.is_empty() {
        return Ok(OrderKeys {
            keys: SortKeys::empty(count),
            common: 0,
            differing: Some(Vec::new()),
        });
    }
    let ranges = ranges(chunks.len(), threads);
    let parts = workers::parts(threads, ranges.len(), |range| {
        let mut keys = SortKeys::default();
        for chunk in &chunks[ranges[range].clone()] {
            crate::execution::interrupt::check()?;
            let columns = orders
                .iter()
                .map(|(expr, _)| execute(expr, chunk))
                .collect::<Result<Vec<Vector>>>()?;
            let columns: Vec<(&Vector, OrderModifiers)> =
                columns.iter().zip(orders).map(|(c, (_, m))| (c, *m)).collect();
            keys.append(&columns, chunk.len())?;
        }
        let common = keys.common_prefix();
        let shape = if keys.is_empty() { None } else { Shape::of(&keys) };
        Ok((keys, common, shape))
    })?;
    let parts: Vec<_> = parts.into_iter().filter(|(keys, ..)| !keys.is_empty()).collect();
    let (first, common, _) = parts.first().expect("a window has rows");
    let mut common = *common;
    for (keys, part_common, _) in &parts[1..] {
        let shared = first[0].iter().zip(&keys[0]).take_while(|(a, b)| a == b).count();
        common = common.min(*part_common).min(shared);
    }
    let shapes: Option<Vec<&Shape>> = parts.iter().map(|(.., shape)| shape.as_ref()).collect();
    let differing = shapes.and_then(|shapes| {
        let nothing = Shape {
            first: shapes[0].first,
            differs: [0; Shape::BYTES],
        };
        let places: Vec<usize> = shapes.into_iter().fold(nothing, Shape::and).places().collect();
        (places.len() <= Shape::DIFFERING).then_some(places)
    });
    let parts: Vec<SortKeys> = parts.into_iter().map(|(keys, ..)| keys).collect();
    let keys = if threads > 1 {
        workers::install(|| SortKeys::concat(parts))
    } else {
        SortKeys::concat(parts)
    };
    Ok(OrderKeys {
        keys,
        common,
        differing,
    })
}

/// The rows of a window in order, with their partitions and groups of peers.
#[derive(Debug)]
struct Sorted {
    /// position -> row
    rows: Vec<usize>,
    /// whether each row is at its own position
    in_order: bool,
    /// whether the rows are from the last to the first
    backwards: bool,
    /// the sort keys of the order, by row; none where [`in_order::sorted`] or [`packed::sorted`] needed none
    order_keys: SortKeys,
    /// the positions, in parts of whole partitions
    parts: Vec<Part>,
}

impl Sorted {
    /// What the order of the rows takes.
    fn memory_bytes(&self) -> usize {
        let peers = |part: &Part| match &part.peers {
            Peers::Each => 0,
            Peers::Of(peers) => peers.len() * size_of::<(usize, usize)>(),
        };
        self.rows.len() * size_of::<usize>()
            + keys_bytes(&self.order_keys)
            + self.parts.iter().map(peers).sum::<usize>()
    }
}

/// Partitions that follow each other, which one thread evaluates. Its positions count from its first.
#[derive(Debug)]
struct Part {
    /// where its positions are among all
    range: Range<usize>,
    /// where each partition is
    partitions: Vec<(usize, usize)>,
    peers: Peers,
}

/// The first and the end of the peers of each position of a part.
#[derive(Debug)]
enum Peers {
    /// each row is its only one
    Each,
    Of(Vec<(usize, usize)>),
}

impl Peers {
    #[inline]
    fn at(&self, position: usize) -> (usize, usize) {
        match self {
            Self::Each => (position, position + 1),
            Self::Of(peers) => peers[position],
        }
    }
}

thread_local! {
    /// how many pairs a thread compared in sorts, to check the interrupt now and then
    static COMPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Sorted {
    fn new(window: &BoundWindow, chunks: &[DataChunk], count: usize, threads: usize) -> Result<Self> {
        let partitions: Vec<(&BoundExpr, OrderModifiers)> = window
            .partitions
            .iter()
            .map(|p| (p, OrderModifiers::ASC_NULLS_LAST))
            .collect();
        let OrderKeys {
            keys: partition_keys,
            common: partition_common,
            differing: partition_differing,
        } = order_keys(&partitions, chunks, count, threads)?;
        let orders: Vec<(&BoundExpr, OrderModifiers)> = window.orders.iter().map(|(e, m)| (e, *m)).collect();
        let OrderKeys {
            keys,
            common,
            differing,
        } = order_keys(&orders, chunks, count, threads)?;
        // Most comparisons are decided by 16 bytes: the two keys after each other, or where a partition's key would
        // take most of them, its place among the partitions and the key of the order. What all keys start with is left out:
        // of a 128-bit sum, that is most of its bytes.
        let long = match &partition_differing {
            Some(places) => places.len() > 8,
            None => partition_keys.iter().any(|key| key.len() - partition_common > 8),
        };
        let ranks = if long {
            Some(key_ranks(&partition_keys, threads)?)
        } else {
            None
        };
        let prefix = |row: usize| {
            let mut bytes = [0u8; 16];
            let mut taken = 0;
            let mut take = |key: &[u8]| {
                let len = key.len().min(16 - taken);
                bytes[taken..taken + len].copy_from_slice(&key[..len]);
                taken += len;
            };
            match &ranks {
                Some(ranks) => take(&ranks[row].to_be_bytes()),
                None => take(&partition_keys[row][partition_common..]),
            }
            take(&keys[row][common..]);
            u128::from_be_bytes(bytes)
        };
        let compare_partitions = |a: usize, b: usize| match &ranks {
            Some(ranks) => ranks[a].cmp(&ranks[b]),
            None => partition_keys[a].cmp(&partition_keys[b]),
        };
        // a sort can't be left half way: once the query is stopped, every pair compares equal, which ends it soon
        let interrupt = crate::execution::interrupt::state();
        let stopped = AtomicBool::new(false);
        let compare = |(a_prefix, a): &(u128, usize), (b_prefix, b): &(u128, usize)| {
            let compared = COMPARED.get().wrapping_add(1);
            COMPARED.set(compared);
            if compared.is_multiple_of(CHECK_EVERY)
                && crate::execution::interrupt::with_state(interrupt.clone(), crate::execution::interrupt::check)
                    .is_err()
            {
                stopped.store(true, Ordering::Relaxed);
            }
            if stopped.load(Ordering::Relaxed) {
                return std::cmp::Ordering::Equal;
            }
            a_prefix
                .cmp(b_prefix)
                .then_with(|| compare_partitions(*a, *b).then_with(|| keys[*a].cmp(&keys[*b])))
        };
        // keys that differ in few bytes: those order the rows alone, with their row as a sort that keeps order would,
        // and the pairs sort as numbers (the place among the partitions takes the 4 bytes of a rank where the
        // partitions have ranks)
        let partition_bytes = match &ranks {
            Some(_) => Some(std::mem::size_of::<u32>()),
            None => partition_differing.as_ref().map(Vec::len),
        };
        let key_bytes = partition_bytes
            .zip(differing.as_ref())
            .map(|(partition, order)| partition + order.len());
        let differing_bytes = |row: usize| {
            let places = |places: &Option<Vec<usize>>, key: &[u8], bytes: u128| {
                (places.iter().flatten()).fold(bytes, |bytes, &at| bytes << 8 | u128::from(*key.get(at).unwrap_or(&0)))
            };
            let partition = match &ranks {
                Some(ranks) => u128::from(ranks[row]),
                None => places(&partition_differing, &partition_keys[row], 0),
            };
            // to the first bits
            let unused = 16 - key_bytes.unwrap_or(16) as u32;
            places(&differing, &keys[row], partition)
                .checked_shl(unused * 8)
                .unwrap_or(0)
        };
        // the rows in order, and where those bytes order them alone, the bytes at each position: equal ones are equal
        // keys. The last ones may have the row.
        let mut in_order = false;
        let (rows, prefixes): (Vec<usize>, Option<Prefixes>) = match key_bytes {
            Some(bytes) if bytes <= 16 => {
                let partition = partition_bytes.expect("part of the bytes of the keys");
                let rows_inside = bytes <= 12 && u32::try_from(count).is_ok();
                if rows_inside {
                    let entries;
                    (entries, in_order) = sorted(count, threads, |row| differing_bytes(row) | row as u128)?;
                    let rows = written(count, threads, |range, rows: &mut [usize]| {
                        let entries = &entries[range];
                        rows.iter_mut()
                            .zip(entries)
                            .for_each(|(row, entry)| *row = *entry as u32 as usize);
                        Ok(())
                    })?;
                    (rows, Some(Prefixes::new(entries, partition, 32)))
                } else {
                    let entries;
                    (entries, in_order) = sorted(count, threads, |row| (differing_bytes(row), row))?;
                    let (entries, rows) = entries.into_iter().unzip();
                    (rows, Some(Prefixes::new(entries, partition, 0)))
                }
            }
            _ if threads > 1 => workers::install(|| {
                let mut entries: Vec<(u128, usize)> =
                    (0..count).into_par_iter().map(|row| (prefix(row), row)).collect();
                entries.par_sort_by(compare);
                (entries.into_par_iter().map(|(_, row)| row).collect(), None)
            }),
            _ => {
                let mut entries: Vec<(u128, usize)> = (0..count).map(|row| (prefix(row), row)).collect();
                entries.sort_by(compare);
                (entries.into_iter().map(|(_, row)| row).collect(), None)
            }
        };
        crate::execution::interrupt::check()?;
        // whether the rows at a position and at the one before it are of one partition, and where they are, whether
        // they are peers
        let same_partition = |at: usize| match &prefixes {
            Some(prefixes) => prefixes.same_partition(at),
            None => compare_partitions(rows[at], rows[at - 1]).is_eq(),
        };
        let compare_keys = |a: usize, b: usize| match &prefixes {
            Some(prefixes) => prefixes.compare(a, b),
            None => keys[rows[a]].cmp(&keys[rows[b]]),
        };
        let parts = parts_of(count, threads, same_partition, compare_keys)?;
        Ok(Self {
            rows,
            in_order,
            backwards: false,
            order_keys: keys,
            parts,
        })
    }
}

/// The partitions of `count` rows in order, in parts, and their peers: `same_partition` tells whether the row at a
/// position has the partition of the one before it, and `compare` compares the orders of two in one partition.
fn parts_of(
    count: usize,
    threads: usize,
    same_partition: impl Fn(usize) -> bool + Sync,
    compare: impl Fn(usize, usize) -> std::cmp::Ordering + Sync,
) -> Result<Vec<Part>> {
    // where each partition starts, and at last where the last one ends
    let positions = ranges(count, threads);
    let starts = workers::parts(threads, positions.len(), |range| {
        Ok(positions[range]
            .clone()
            .filter(|&at| at == 0 || !same_partition(at))
            .collect::<Vec<usize>>())
    })?;
    let mut starts = starts.concat();
    starts.push(count);
    // the partitions of each part
    let part_rows = if threads > 1 {
        (count / (threads * 4)).max(PART_ROWS)
    } else {
        count
    };
    let mut cuts = vec![0];
    for at in 1..starts.len() {
        if starts[at] - starts[cuts[cuts.len() - 1]] >= part_rows || at + 1 == starts.len() {
            cuts.push(at);
        }
    }
    workers::parts(threads, cuts.len() - 1, |part| {
        let bounds = &starts[cuts[part]..=cuts[part + 1]];
        let first = bounds[0];
        let range = first..bounds[bounds.len() - 1];
        let first_position = first;
        let partitions: Vec<(usize, usize)> = bounds.windows(2).map(|b| (b[0] - first, b[1] - first)).collect();
        let compare = |a: usize, b: usize| compare(first_position + a, first_position + b);
        let are_peers = |at: usize| compare(at - 1, at).is_eq();
        // the first position of `positions`, in order, for which `before` does not hold
        let first_of = |mut positions: Range<usize>, before: &dyn Fn(usize) -> bool| {
            while !positions.is_empty() {
                let middle = positions.start + positions.len() / 2;
                if before(middle) {
                    positions.start = middle + 1;
                } else {
                    positions.end = middle;
                }
            }
            positions.start
        };
        let peers = if let &[(0, end)] = partitions.as_slice()
            && end >= count / threads
        {
            // the keys of a partition are in order: a thread finds where the peers it starts and ends with do
            written(end, threads, |range, peers: &mut [(usize, usize)]| {
                let (first, last) = (range.start, range.end);
                let mut from = first_of(0..first, &|at| compare(at, first).is_lt());
                let mut position = first;
                while position < last {
                    let mut to = position + 1;
                    while to < last && are_peers(to) {
                        to += 1;
                    }
                    let ends = if to == last {
                        first_of(to..end, &|at| compare(at, position).is_le())
                    } else {
                        to
                    };
                    peers[position - first..to - first].fill((from, ends));
                    (position, from) = (to, to);
                }
                Ok(())
            })?
        } else {
            let mut peers = vec![(0, 0); range.len()];
            for &(begin, end) in &partitions {
                let mut peer_start = begin;
                for position in begin + 1..=end {
                    if position == end || !are_peers(position) {
                        peers[peer_start..position].fill((peer_start, position));
                        peer_start = position;
                    }
                }
            }
            peers
        };
        Ok(Part {
            range,
            partitions,
            peers: Peers::Of(peers),
        })
    })
}

/// `count` entries in order, of which `entry` gives that of each row, and whether they came in it.
fn sorted<T: Ord + Copy + Send + Sync>(
    count: usize,
    threads: usize,
    entry: impl Fn(usize) -> T + Sync,
) -> Result<(Vec<T>, bool)> {
    let mut entries: Vec<T> = if threads > 1 {
        workers::install(|| (0..count).into_par_iter().map(&entry).collect())
    } else {
        (0..count).map(entry).collect()
    };
    let in_order = sort_entries(&mut entries, threads)?;
    Ok((entries, in_order))
}

/// Sorts `entries`, no two of which are equal, and tells whether they were in order.
fn sort_entries<T: Ord + Copy + Send + Sync>(entries: &mut [T], threads: usize) -> Result<bool> {
    let in_order = if threads > 1 {
        workers::install(|| entries.par_windows(2).all(|pair| pair[0] <= pair[1]))
    } else {
        entries.is_sorted()
    };
    if in_order {
        return Ok(true);
    }
    sort_by_ranges(entries, threads, T::cmp)?;
    Ok(false)
}

/// Sorts `entries`, no two of which `compare` as equal: threads put them into ranges of values, whose bounds a sample
/// gives, and then sort a range each. All of them work from the start, which those of a parallel quicksort don't: one
/// thread makes its first cut. One thread does so with many entries too, to check the query's interrupt between the
/// ranges: a sort that has started can't be left.
fn sort_by_ranges<T: Copy + Send + Sync>(
    entries: &mut [T],
    threads: usize,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering + Sync,
) -> Result<()> {
    // some ranges a thread, as they are not all of one size, each of many samples, so that they nearly are
    const RANGES: usize = 16;
    const SAMPLES: usize = 32;
    // so many entries are sorted soon
    const SOON: usize = 1 << 20;
    crate::execution::interrupt::check()?;
    let count = entries.len();
    let ranges = (threads * RANGES).max(count.div_ceil(SOON));
    if threads < 2 && count <= SOON {
        entries.sort_unstable_by(compare);
        return Ok(());
    }
    if count < ranges * SAMPLES * 4 {
        workers::install(|| entries.par_sort_unstable_by(&compare));
        return Ok(());
    }
    // the places of the samples are spread by a multiplicative hash: entries may come in a pattern
    let mut samples: Vec<T> = (0..(ranges * SAMPLES) as u64)
        .map(|at| entries[(at.wrapping_mul(0x9E37_79B9_7F4A_7C15) % count as u64) as usize])
        .collect();
    samples.sort_unstable_by(&compare);
    let bounds: Vec<T> = (1..ranges).map(|range| samples[range * SAMPLES]).collect();
    let morsels = morsels(count, threads, 1);
    let shared: &[T] = entries;
    let pieces: Vec<Vec<Vec<T>>> = workers::parts(threads, morsels.len(), |morsel| {
        let entries = &shared[morsels[morsel].clone()];
        let expected = entries.len() / ranges * 5 / 4;
        let mut pieces: Vec<Vec<T>> = (0..ranges).map(|_| Vec::with_capacity(expected)).collect();
        for entries in entries.chunks(1 << 16) {
            crate::execution::interrupt::check()?;
            for entry in entries {
                pieces[bounds.partition_point(|bound| compare(bound, entry).is_le())].push(*entry);
            }
        }
        Ok(pieces)
    })?;
    let mut rest = entries;
    let mut tasks = Vec::with_capacity(ranges);
    for range in 0..ranges {
        let places;
        let len = pieces.iter().map(|pieces| pieces[range].len()).sum();
        (places, rest) = rest.split_at_mut(len);
        let (pieces, compare) = (&pieces, &compare);
        tasks.push(move || {
            crate::execution::interrupt::check()?;
            let mut at = 0;
            for piece in pieces.iter().map(|pieces| &pieces[range]) {
                places[at..at + piece.len()].copy_from_slice(piece);
                at += piece.len();
            }
            places.sort_unstable_by(compare);
            Ok(())
        });
    }
    if threads < 2 {
        return tasks.into_iter().try_for_each(|mut task| task());
    }
    workers::each(tasks)?;
    Ok(())
}

/// The keys of the rows in order, as numbers: that of the partition, that of the order, and bits that are of neither.
struct Prefixes {
    by_position: Vec<u128>,
    /// the bits of the partition
    partition: u128,
    /// those and the bits of the order
    keys: u128,
}

impl Prefixes {
    /// `partition_bytes` are the bytes the partition's key takes; the last `others` bits are not of the keys.
    fn new(by_position: Vec<u128>, partition_bytes: usize, others: u32) -> Self {
        let all = u128::MAX;
        Self {
            by_position,
            partition: !all.checked_shr(partition_bytes as u32 * 8).unwrap_or(0),
            keys: all << others,
        }
    }

    /// Whether the row at `at` has the partition of the one before it.
    #[inline]
    fn same_partition(&self, at: usize) -> bool {
        (self.by_position[at] ^ self.by_position[at - 1]) & self.partition == 0
    }

    /// How the rows at two positions compare.
    #[inline]
    fn compare(&self, a: usize, b: usize) -> std::cmp::Ordering {
        (self.by_position[a] & self.keys).cmp(&(self.by_position[b] & self.keys))
    }
}

/// One boundary of the frame, ready to use: its value by row ([`Inputs`]) or by position ([`Evaluation`]).
enum Boundary {
    /// `ROWS` and `GROUPS` offsets.
    Offsets(Vec<Option<i64>>),
    /// Those where each row has the same.
    Offset(Option<i64>),
    /// The sort keys of the values `RANGE` searches for, by row wherever it is ([`is_null_key`] tells those of NULLs).
    RangeKeys(Arc<SortKeys>),
    Fixed,
}

/// Whether a sort key of one number, date, time or interval is that of NULL: these have a byte for whether they are, and
/// others for the value.
fn is_null_key(key: &[u8]) -> bool {
    key.len() == 1
}

impl Boundary {
    /// The `ROWS` or `GROUPS` offset at a position.
    #[inline]
    fn offset(&self, position: usize) -> Option<i64> {
        match self {
            Self::Offsets(values) => values[position],
            Self::Offset(offset) => *offset,
            _ => unreachable!("the binder gives this boundary an expression"),
        }
    }
}

/// Whether `window` is a `min` or `max` of numbers, dates or times over frames that start with their partition and don't
/// shrink: each result is then one of the values, whose position is all there is to keep ([`Evaluation::running_extreme`]).
fn is_running_extreme(window: &BoundWindow) -> bool {
    use WindowBoundary::*;
    let [argument] = window.children.as_slice() else {
        return false;
    };
    window.aggregate.as_ref().is_some_and(|f| {
        matches!(f.kind, AggregateKind::Min | AggregateKind::Max) && f.export.is_none() && f.user.is_none()
    }) && argument.return_type == window.return_type
        && ordered_as_stored(&argument.return_type)
        && window.arg_orders.is_empty()
        && window.exclude == WindowExclude::NoOther
        && matches!(window.start, UnboundedPreceding | Invalid)
        && matches!(
            window.end,
            CurrentRowRows | CurrentRowRange | CurrentRowGroups | Invalid | UnboundedFollowing
        )
}

/// Whether the result of `function` is the first argument of a row of the frame.
fn gives_value(function: WindowFunction) -> bool {
    use WindowFunction::*;
    matches!(function, FirstValue | LastValue | NthValue)
}

/// What a window is of, by row, for all parts of it.
struct Inputs {
    /// by child; none for an aggregate, which has its argument below, and an empty one for the first of a function
    /// that gives a value of the frame, which is below too
    children: Vec<Vec<Value>>,
    /// an aggregate's argument, or the values of `first_value`, `last_value` and `nth_value`
    input: Option<Vector>,
    /// whether FILTER lets the row in
    filter: Option<Vec<bool>>,
    arg_keys: Option<SortKeys>,
    start: Boundary,
    end: Boundary,
}

impl Inputs {
    /// What the arguments of a window over `count` rows take while it is evaluated, and the index of its frames.
    fn memory_bytes(&self, count: usize) -> usize {
        // a part works on its own copies, by position
        let values: usize = self
            .children
            .iter()
            .map(|child| 2 * child.len() * size_of::<Value>())
            .sum();
        let keys = self.arg_keys.as_ref().map_or(0, |keys| {
            // each copy is a `Vec` of its own
            2 * keys_bytes(keys) + keys.len() * size_of::<Vec<u8>>()
        });
        // the frame of each row, and an order of the rows with the place of each in it
        let index = count * (size_of::<(usize, usize)>() + 4 * size_of::<u32>());
        values + keys + index
    }

    fn new(window: &BoundWindow, chunks: &[DataChunk], count: usize, threads: usize) -> Result<Self> {
        let mut children = Vec::new();
        let mut input = None;
        for (at, child) in window.children.iter().enumerate() {
            if at == 0 && gives_value(window.function) {
                input = Some(evaluate_vector(child, chunks, count, threads)?);
                children.push(Vec::new());
            } else if window.aggregate.is_none() {
                children.push(evaluate(child, chunks, threads)?);
            } else if at == 0 {
                let columns = per_chunk(chunks, threads, |chunk| {
                    let mut column = execute(child, chunk)?;
                    column.flatten(chunk.len());
                    Ok((column, chunk.len()))
                })?;
                // a count looks for the NULLs of its argument alone, and without any counts rows
                let counts = window
                    .aggregate
                    .as_ref()
                    .is_some_and(|f| f.kind == AggregateKind::Count)
                    && !window.distinct
                    && columns.iter().all(|(column, _)| column.validity().all_valid());
                if !counts {
                    input = Some(joined(&child.return_type, columns, count, threads)?);
                }
            } else {
                // not read, but it may fail
                per_chunk(chunks, threads, |chunk| execute(child, chunk).map(|_| ()))?;
            }
        }
        let filter = match &window.filter {
            Some(filter) => {
                let passes = evaluate_vector(filter, chunks, count, threads)?;
                let data = passes.data::<bool>();
                Some((0..count).map(|row| passes.is_valid(row) && data[row]).collect())
            }
            None => None,
        };
        let arg_keys = if window.arg_orders.is_empty() {
            None
        } else {
            let orders: Vec<(&BoundExpr, OrderModifiers)> = window.arg_orders.iter().map(|(e, m)| (e, *m)).collect();
            Some(order_keys(&orders, chunks, count, threads)?.keys)
        };
        let is_range = |b: WindowBoundary| {
            matches!(
                b,
                WindowBoundary::ExprPrecedingRange | WindowBoundary::ExprFollowingRange
            )
        };
        let boundary = |expr: &Option<BoundExpr>, kind: WindowBoundary| -> Result<Boundary> {
            let Some(expr) = expr else {
                return Ok(Boundary::Fixed);
            };
            if !is_range(kind) {
                // the binder casts them to BIGINT
                if let BoundExprKind::Constant(offset) = &expr.kind {
                    let offset = offset.as_i128().and_then(|offset| i64::try_from(offset).ok());
                    return Ok(Boundary::Offset(offset));
                }
                let offsets = evaluate_vector(expr, chunks, count, threads)?;
                let data = offsets.data::<i64>();
                return Ok(Boundary::Offsets(written(count, threads, |range, places| {
                    for (place, row) in places.iter_mut().zip(range) {
                        *place = offsets.is_valid(row).then(|| data[row]);
                    }
                    Ok(())
                })?));
            }
            // evaluated once: the offset may have effects, as `nextval` does
            let modifiers = window.orders[0].1;
            let keys = order_keys(&[(expr, modifiers)], chunks, count, threads)?.keys;
            Ok(Boundary::RangeKeys(Arc::new(keys)))
        };
        let start = boundary(&window.start_expr, window.start)?;
        let end = boundary(&window.end_expr, window.end)?;
        Ok(Self {
            children,
            input,
            filter,
            arg_keys,
            start,
            end,
        })
    }
}

/// The parts of a frame, which follow each other.
#[derive(Default)]
struct SubFrames {
    parts: [(usize, usize); 3],
    len: usize,
}

impl SubFrames {
    /// Adds a part, unless it is empty.
    fn push(&mut self, part: (usize, usize)) {
        if part.0 < part.1 {
            self.parts[self.len] = part;
            self.len += 1;
        }
    }
}

impl std::ops::Deref for SubFrames {
    type Target = [(usize, usize)];

    fn deref(&self) -> &Self::Target {
        &self.parts[..self.len]
    }
}

/// A window over the partitions of a part, whose positions count from its first.
struct Evaluation<'a> {
    window: &'a BoundWindow,
    /// the row at each position
    rows: &'a [usize],
    /// by row
    order_keys: &'a SortKeys,
    partitions: &'a [(usize, usize)],
    peers: &'a Peers,
    /// by child, by position, as [`Inputs::children`]
    children: Vec<Vec<Value>>,
    /// [`Inputs::input`], by position: partitions share it, so it is built once
    input: Option<Vector>,
    /// `input`, to read a row at a time
    unified: Option<UnifiedFormat>,
    /// `value_key_buffer` of `input`, for what compares it: DISTINCT, `min` and `max`. Made when first asked for.
    input_keys: OnceLock<SortKeys>,
    /// by position: whether FILTER lets the row in
    filtered_in: Vec<bool>,
    arg_keys: Option<Vec<Vec<u8>>>,
    start: Boundary,
    end: Boundary,
    /// how many threads work on the part
    threads: usize,
    /// how many may where its frames are wide, though its rows are few
    allowed: usize,
    /// how many rows of the partition come before the part, where it has but some of them ([`blocks`])
    before: u64,
}

impl<'a> Evaluation<'a> {
    fn new(
        window: &'a BoundWindow,
        sorted: &'a Sorted,
        part: &'a Part,
        inputs: &Inputs,
        threads: usize,
    ) -> Result<Self> {
        let rows = &sorted.rows[part.range.clone()];
        let count = rows.len();
        let by_position = |values: &Vec<Value>| -> Vec<Value> {
            if values.is_empty() {
                return Vec::new();
            }
            rows.iter().map(|r| values[*r].clone()).collect()
        };
        let input = match &inputs.input {
            Some(input) if sorted.in_order && count == sorted.rows.len() => Some(input.clone()),
            Some(input) => Some(reordered(input, rows, threads)?),
            None => None,
        };
        let unified = input.as_ref().map(|input| input.to_unified(count));
        let filtered_in = match &inputs.filter {
            Some(filter) => rows.iter().map(|r| filter[*r]).collect(),
            None => vec![true; count],
        };
        let boundary = |boundary: &Boundary| -> Result<Boundary> {
            Ok(match boundary {
                Boundary::Offsets(values) => Boundary::Offsets(written(count, threads, |range, places| {
                    (places.iter_mut().zip(&rows[range])).for_each(|(place, &row)| *place = values[row]);
                    Ok(())
                })?),
                Boundary::Offset(offset) => Boundary::Offset(*offset),
                Boundary::RangeKeys(keys) => Boundary::RangeKeys(keys.clone()),
                Boundary::Fixed => Boundary::Fixed,
            })
        };
        Ok(Self {
            window,
            rows,
            order_keys: &sorted.order_keys,
            partitions: &part.partitions,
            peers: &part.peers,
            children: inputs.children.iter().map(by_position).collect(),
            input,
            unified,
            input_keys: OnceLock::new(),
            filtered_in,
            arg_keys: (inputs.arg_keys.as_ref()).map(|keys| rows.iter().map(|r| keys[*r].to_vec()).collect()),
            start: boundary(&inputs.start)?,
            end: boundary(&inputs.end)?,
            threads,
            allowed: threads,
            before: 0,
        })
    }

    /// What `task` gives for ranges of the positions, which the threads take one after another.
    fn per_range<T: Send>(&self, task: impl Fn(Range<usize>) -> Result<T> + Sync) -> Result<Vec<T>> {
        let ranges = morsels(self.rows.len(), self.threads, 1);
        workers::parts(self.threads, ranges.len(), |range| task(ranges[range].clone()))
    }

    /// [`Self::per_range`] for `work` rows gone through in all, which may be many more than there are positions.
    fn per_work<T: Send>(&self, work: usize, task: impl Fn(Range<usize>) -> Result<T> + Sync) -> Result<Vec<T>> {
        let count = self.rows.len();
        let ranges = (work / PARALLEL_WORK)
            .clamp(1, self.allowed.max(1) * 4)
            .min(count.max(1));
        if ranges <= morsels(count, self.threads, 1).len() {
            return self.per_range(task);
        }
        workers::parts(self.allowed, ranges, |range| {
            task(count * range / ranges..count * (range + 1) / ranges)
        })
    }

    /// The partitions with positions in `range`, each with those.
    fn partitions_in(&self, range: Range<usize>) -> impl Iterator<Item = (usize, usize, Range<usize>)> {
        let first = self.partitions.partition_point(|partition| partition.1 <= range.start);
        (self.partitions[first..].iter())
            .take_while(move |partition| partition.0 < range.end)
            .map(move |&(begin, end)| (begin, end, begin.max(range.start)..end.min(range.end)))
    }

    /// Whether ranges of a partition can be evaluated apart where no index answers the frames: not where the function
    /// is of the partition, which is little work, or an aggregate goes on from the frame before.
    fn splits(&self) -> bool {
        use WindowFunction::*;
        match self.window.function {
            Aggregate => {
                !matches!(
                    self.window.start,
                    WindowBoundary::UnboundedPreceding | WindowBoundary::Invalid
                ) || self.window.exclude != WindowExclude::NoOther
                    || self.window.distinct
                    || self.arg_keys.is_some()
            }
            Lag | Lead | FirstValue | LastValue | NthValue | Ntile => true,
            RowNumber | Rank | PercentRank | CumeDist => self.arg_keys.is_some(),
            DenseRank => false,
            Fill => false,
        }
    }

    /// `value_key_buffer` of the input.
    fn input_keys(&self) -> Result<&SortKeys> {
        if let Some(keys) = self.input_keys.get() {
            return Ok(keys);
        }
        let input = self.input.as_ref().expect("what compares its argument has one");
        let keys = value_key_buffer(input, self.rows.len())?;
        Ok(self.input_keys.get_or_init(|| keys))
    }

    fn run(&self, naive: bool) -> Result<Pieces> {
        if is_running_extreme(self.window) {
            return match self.window.return_type.physical_type() {
                PhysicalType::Int8 => self.running_extreme::<i8>(),
                PhysicalType::Int16 => self.running_extreme::<i16>(),
                PhysicalType::Int32 => self.running_extreme::<i32>(),
                PhysicalType::Int64 => self.running_extreme::<i64>(),
                PhysicalType::Int128 => self.running_extreme::<i128>(),
                PhysicalType::UInt8 => self.running_extreme::<u8>(),
                PhysicalType::UInt16 => self.running_extreme::<u16>(),
                PhysicalType::UInt32 => self.running_extreme::<u32>(),
                PhysicalType::UInt64 => self.running_extreme::<u64>(),
                PhysicalType::UInt128 => self.running_extreme::<u128>(),
                other => unreachable!("{other:?} is not ordered as stored"),
            };
        }
        // a rank goes by the peers alone; offsets are still looked at, for the errors of those that can't be
        let framed = !matches!(
            self.window.function,
            WindowFunction::RowNumber
                | WindowFunction::Rank
                | WindowFunction::DenseRank
                | WindowFunction::PercentRank
                | WindowFunction::CumeDist
        ) || self.arg_keys.is_some()
            || !matches!((&self.start, &self.end), (Boundary::Fixed, Boundary::Fixed));
        let frames = if framed { self.all_frames(0)? } else { Vec::new() };
        self.run_over(&frames, framed, naive)
    }

    /// The frames of the positions from `from` on; those of the others are empty.
    fn all_frames(&self, from: usize) -> Result<Vec<(usize, usize)>> {
        // what GROUPS counts, by partition
        let by_groups = |boundary: WindowBoundary| {
            matches!(
                boundary,
                WindowBoundary::ExprPrecedingGroups | WindowBoundary::ExprFollowingGroups
            )
        };
        let groups: Vec<Vec<(usize, usize)>> = if by_groups(self.window.start) || by_groups(self.window.end) {
            self.partitions
                .iter()
                .map(|&(begin, end)| self.peer_groups(begin, end))
                .collect()
        } else {
            Vec::new()
        };
        written(self.rows.len(), self.threads, |range, frames: &mut [(usize, usize)]| {
            let first = self.partitions.partition_point(|partition| partition.1 <= range.start);
            let start = range.start;
            for (at, (begin, end, positions)) in self.partitions_in(range).enumerate() {
                let positions = positions.start.max(from).min(positions.end)..positions.end;
                let groups = groups.get(first + at).map_or(&[][..], Vec::as_slice);
                let frames = &mut frames[positions.start - start..positions.end - start];
                self.frames(begin, end, groups, positions, frames)?;
            }
            Ok(())
        })
    }

    /// The results for all positions, whose `frames` are given if the window is `framed`.
    fn run_over(&self, frames: &[(usize, usize)], framed: bool, naive: bool) -> Result<Pieces> {
        let count = self.rows.len();
        if framed
            && !naive
            && let Some(result) = self.indexed(frames)?
        {
            return Ok(result);
        }
        if !framed
            && matches!(
                self.window.function,
                WindowFunction::RowNumber
                    | WindowFunction::Rank
                    | WindowFunction::PercentRank
                    | WindowFunction::CumeDist
            )
        {
            return self.per_range(|range| {
                let (first, count) = (range.start, range.len());
                let mut column = Results::new(self.window, count).column;
                for (begin, end, positions) in self.partitions_in(range) {
                    let places = positions.start - first..positions.end - first;
                    self.rank_rows(begin, end, positions, &mut column, places);
                }
                Ok((column, count))
            });
        }
        if !framed && self.window.function == WindowFunction::DenseRank {
            return self.dense_ranks();
        }
        if self.splits() {
            let compares = self.window.distinct || self.extreme();
            if self.window.aggregate.is_some() && self.input.is_some() && compares {
                // once, before the threads need them
                self.input_keys()?;
            }
            return self.per_work(rows_of(frames), |range| {
                let count = range.len();
                let mut result = Results::new(self.window, count);
                for (begin, end, positions) in self.partitions_in(range) {
                    let frames = if framed { &frames[positions.clone()] } else { &[] };
                    self.run_partition(begin, end, positions, &[], frames, &mut result)?;
                }
                result.flush(self.window)?;
                Ok((result.column, count))
            });
        }
        let mut result = Results::new(self.window, count);
        for &(begin, end) in self.partitions {
            check_at(begin)?;
            let frames = if framed { &frames[begin..end] } else { &[] };
            let groups = self.peer_groups(begin, end);
            self.run_partition(begin, end, begin..end, &groups, frames, &mut result)?;
        }
        result.flush(self.window)?;
        Ok(vec![(result.column, count)])
    }

    /// Whether the window is a `min` or `max`.
    fn extreme(&self) -> bool {
        let function = self.window.aggregate.as_ref();
        function.is_some_and(|function| matches!(function.kind, AggregateKind::Min | AggregateKind::Max))
    }

    /// The results of a window that [`is_running_extreme`]: the position of the least or greatest value so far at each
    /// position, then the values there, all at once.
    fn running_extreme<T: NativeType + PartialOrd + Copy + Send + Sync>(&self) -> Result<Pieces> {
        if self.window.end == WindowBoundary::CurrentRowRows
            || (self.window.end != WindowBoundary::UnboundedFollowing && matches!(self.peers, Peers::Each))
        {
            return self.extreme_so_far::<T>();
        }
        let window = self.window;
        let least = window.aggregate.as_ref().is_some_and(|f| f.kind == AggregateKind::Min);
        let input = self.input.as_ref().expect("min and max have an argument");
        let (data, validity) = (input.data::<T>(), input.validity());
        let count = self.rows.len();
        let mut best = vec![0u32; count];
        // positions without a value in their frame whose own is not NULL: FILTER left it out
        let mut empty = Vec::new();
        for &(begin, end) in self.partitions {
            check_at(begin)?;
            let mut extreme: Option<(usize, T)> = None;
            let mut seen = begin;
            let mut at = begin;
            while at < end {
                // the positions that share the frame `begin..frame_end`
                let (next, frame_end) = match window.end {
                    WindowBoundary::CurrentRowRows => (at + 1, at + 1),
                    WindowBoundary::UnboundedFollowing => (end, end),
                    _ => (self.peers.at(at).1, self.peers.at(at).1),
                };
                for (position, &value) in (seen..frame_end).zip(&data[seen..frame_end]) {
                    check_at(position)?;
                    if self.filtered_in[position]
                        && validity.is_valid(position)
                        && extreme.is_none_or(|(_, have)| if least { value < have } else { value > have })
                    {
                        extreme = Some((position, value));
                    }
                }
                seen = frame_end;
                match extreme {
                    Some((position, _)) => best[at..next].fill(position as u32),
                    None => {
                        for (position, slot) in (at..next).zip(&mut best[at..next]) {
                            *slot = position as u32;
                            if validity.is_valid(position) {
                                empty.push(position);
                            }
                        }
                    }
                }
                at = next;
            }
        }
        let mut result = input.clone();
        result.slice(&SelectionVector::from_vec(best), count);
        result.flatten(count);
        empty.into_iter().for_each(|position| result.set_null(position, true));
        Ok(vec![(result, count)])
    }

    /// [`Self::running_extreme`] of frames that each end with their own row: threads find the extremes of ranges of
    /// the positions, and then go through these again from the extreme of the ones before in their partition.
    fn extreme_so_far<T: NativeType + PartialOrd + Copy + Send + Sync>(&self) -> Result<Pieces> {
        let window = self.window;
        let least = window.aggregate.as_ref().is_some_and(|f| f.kind == AggregateKind::Min);
        let input = self.input.as_ref().expect("min and max have an argument");
        let (data, validity) = (input.data::<T>(), input.validity());
        let better = |a: Option<T>, b: Option<T>| match (a, b) {
            (Some(a), Some(b)) => Some(if (least && b < a) || (!least && b > a) { b } else { a }),
            (a, b) => a.or(b),
        };
        let all_count = window.filter.is_none() && validity.all_valid();
        let value = |position: usize| {
            (all_count || (self.filtered_in[position] && validity.is_valid(position))).then(|| data[position])
        };
        let ranges = morsels(self.rows.len(), self.threads, 1);
        // the extreme of the last partition of each range but the last one, and whether that starts in it
        let ends = workers::parts(self.threads, ranges.len() - 1, |range| {
            let (begin, _, positions) = (self.partitions_in(ranges[range].clone()).last()).expect("a range has rows");
            let starts_here = begin == positions.start;
            Ok((positions.map(value).fold(None, better), starts_here))
        })?;
        let mut before: Vec<Option<T>> = vec![None];
        for (extreme, starts_here) in ends {
            let earlier = if starts_here { None } else { before[before.len() - 1] };
            before.push(better(earlier, extreme));
        }
        workers::parts(self.threads, ranges.len(), |range| {
            let (first, count) = (ranges[range].start, ranges[range].len());
            let mut column = Vector::new(window.return_type.clone(), count.max(1));
            let mut nulls = Vec::new();
            let results = &mut column.data_mut::<T>()[..count];
            for (begin, _, positions) in self.partitions_in(ranges[range].clone()) {
                let mut extreme = if begin < first { before[range] } else { None };
                for position in positions {
                    check_at(position)?;
                    extreme = better(extreme, value(position));
                    match extreme {
                        Some(extreme) => results[position - first] = extreme,
                        None => nulls.push(position - first),
                    }
                }
            }
            nulls.into_iter().for_each(|at| column.set_null(at, true));
            Ok((column, count))
        })
    }

    /// The groups of peers of a partition.
    fn peer_groups(&self, begin: usize, end: usize) -> Vec<(usize, usize)> {
        let mut groups = Vec::new();
        let mut at = begin;
        while at < end {
            groups.push(self.peers.at(at));
            at = self.peers.at(at).1;
        }
        groups
    }

    /// Writes the frames of the `positions` of a partition into `frames`, `WindowBoundariesState`. `groups` are its peer
    /// groups, where GROUPS counts them.
    fn frames(
        &self,
        begin: usize,
        end: usize,
        groups: &[(usize, usize)],
        positions: Range<usize>,
        frames: &mut [(usize, usize)],
    ) -> Result<()> {
        let window = self.window;
        // RANGE only looks at the rows with an order
        let is_null = |position: &usize| is_null_key(&self.order_keys[self.rows[*position]]);
        let searches = |boundary: &Boundary| matches!(boundary, Boundary::RangeKeys(_));
        let (valid_begin, valid_end) = if searches(&self.start) || searches(&self.end) {
            let first = (begin..end).find(|p| !is_null(p)).unwrap_or(end);
            let last = (begin..end).rfind(|p| !is_null(p)).map_or(first, |p| p + 1);
            (first, last)
        } else {
            (begin, end)
        };
        let keys = self.order_keys;
        let mut group = groups.partition_point(|group| group.1 <= positions.start);
        for (frame, position) in frames.iter_mut().zip(positions) {
            check_at(position)?;
            let peers = self.peers.at(position);
            if groups.get(group).is_some_and(|group| peers.0 >= group.1) {
                group += 1;
            }
            let offset = |boundary: &Boundary, name: &str, kind: &str| -> Result<i64> {
                let Some(offset) = boundary.offset(position) else {
                    return Err(invalid_input(&format!(
                        "Window {kind} {name} expression cannot be NULL"
                    )));
                };
                if offset < 0 {
                    return Err(invalid_input(&format!(
                        "Window {kind} {name} expression cannot be negative"
                    )));
                }
                Ok(offset)
            };
            let groups_offset = |boundary: &Boundary, name: &str| -> Result<Option<usize>> {
                let Some(offset) = boundary.offset(position) else {
                    return Ok(None);
                };
                if offset < 0 {
                    return Err(out_of_range(&format!("Invalid GROUPS {name} value")));
                }
                Ok(Some(offset as usize))
            };
            let search = |key: &[u8], after_equals: bool| -> usize {
                let rows = &self.rows[valid_begin..valid_end];
                valid_begin
                    + rows.partition_point(|&row| {
                        if after_equals {
                            &keys[row] <= key
                        } else {
                            &keys[row] < key
                        }
                    })
            };
            let frame_begin = match window.start {
                WindowBoundary::UnboundedPreceding | WindowBoundary::Invalid => begin,
                WindowBoundary::CurrentRowRows => position,
                WindowBoundary::CurrentRowRange | WindowBoundary::CurrentRowGroups => peers.0,
                WindowBoundary::ExprPrecedingRows => {
                    position.saturating_sub(offset(&self.start, "PRECEDING", "ROWS")? as usize)
                }
                WindowBoundary::ExprFollowingRows => {
                    position.saturating_add(offset(&self.start, "FOLLOWING", "ROWS")? as usize)
                }
                WindowBoundary::ExprPrecedingRange => match self.range_key(&self.start, position, true)? {
                    Some(key) => search(key, false),
                    None => peers.0,
                },
                WindowBoundary::ExprFollowingRange => match self.range_key(&self.start, position, false)? {
                    Some(key) => search(key, false),
                    None => peers.0,
                },
                WindowBoundary::ExprPrecedingGroups => match groups_offset(&self.start, "PRECEDING")? {
                    Some(n) => group.checked_sub(n).map_or(begin, |g| groups[g].0),
                    None => peers.0,
                },
                WindowBoundary::ExprFollowingGroups => match groups_offset(&self.start, "FOLLOWING")? {
                    Some(n) => groups.get(group.saturating_add(n)).map_or(end, |g| g.0),
                    None => peers.0,
                },
                WindowBoundary::UnboundedFollowing => end,
            };
            let frame_end = match window.end {
                WindowBoundary::UnboundedFollowing => end,
                WindowBoundary::CurrentRowRows => position + 1,
                WindowBoundary::CurrentRowRange | WindowBoundary::CurrentRowGroups | WindowBoundary::Invalid => peers.1,
                WindowBoundary::ExprPrecedingRows => {
                    (position + 1).saturating_sub(offset(&self.end, "PRECEDING", "ROWS")? as usize)
                }
                WindowBoundary::ExprFollowingRows => {
                    (position + 1).saturating_add(offset(&self.end, "FOLLOWING", "ROWS")? as usize)
                }
                WindowBoundary::ExprPrecedingRange => match self.range_key(&self.end, position, true)? {
                    Some(key) => search(key, true),
                    None => peers.1,
                },
                WindowBoundary::ExprFollowingRange => match self.range_key(&self.end, position, false)? {
                    Some(key) => search(key, true),
                    None => peers.1,
                },
                WindowBoundary::ExprPrecedingGroups => match groups_offset(&self.end, "PRECEDING")? {
                    Some(n) => group.checked_sub(n).map_or(begin, |g| groups[g].1),
                    None => peers.1,
                },
                WindowBoundary::ExprFollowingGroups => match groups_offset(&self.end, "FOLLOWING")? {
                    Some(n) => groups.get(group.saturating_add(n)).map_or(end, |g| g.1),
                    None => peers.1,
                },
                WindowBoundary::UnboundedPreceding => begin,
            };
            *frame = (frame_begin.clamp(begin, end), frame_end.clamp(begin, end));
        }
        Ok(())
    }

    /// What a RANGE boundary searches for at `position`, `FindOrderedRangeBound`.
    fn range_key<'b>(&self, boundary: &'b Boundary, position: usize, preceding: bool) -> Result<Option<&'b [u8]>> {
        let Boundary::RangeKeys(values) = boundary else {
            unreachable!("the binder gives this boundary an expression");
        };
        let row = self.rows[position];
        let key = &values[row];
        if is_null_key(key) {
            return Ok(None);
        }
        let own = &self.order_keys[row];
        if preceding && key > own {
            return Err(out_of_range("Invalid RANGE PRECEDING value"));
        }
        if !preceding && key < own {
            return Err(out_of_range("Invalid RANGE FOLLOWING value"));
        }
        Ok(Some(key))
    }

    /// The parts of a frame that EXCLUDE leaves, `WindowAggregator::EvaluateSubFrames`: none of them empty, and three
    /// at most.
    fn sub_frames(&self, frame: (usize, usize), position: usize) -> SubFrames {
        let mut parts = SubFrames::default();
        let (begin, end) = frame;
        if begin >= end {
            return parts;
        }
        let peers = self.peers.at(position);
        let mut cut = |from: usize, to: usize| parts.push((from.clamp(begin, end), to.clamp(begin, end)));
        match self.window.exclude {
            WindowExclude::NoOther => cut(begin, end),
            WindowExclude::CurrentRow => {
                cut(begin, position);
                cut(position + 1, end);
            }
            WindowExclude::Group => {
                cut(begin, peers.0);
                cut(peers.1, end);
            }
            WindowExclude::Ties => {
                cut(begin, peers.0);
                cut(position, position + 1);
                cut(peers.1, end);
            }
        }
        parts
    }

    /// The positions of a frame the function sees, in the order it sees them.
    fn frame_rows(&self, frame: (usize, usize), position: usize, skip_nulls: bool) -> Result<Vec<usize>> {
        check_frame(frame)?;
        let is_null = |p: usize| match &self.input {
            Some(input) => !input.is_valid(p),
            None => self.children.first().is_some_and(|values| values[p].is_null()),
        };
        let mut rows: Vec<usize> = self
            .sub_frames(frame, position)
            .iter()
            .flat_map(|&(from, to)| from..to)
            .filter(|&p| self.filtered_in[p] && !(skip_nulls && is_null(p)))
            .collect();
        if let Some(keys) = &self.arg_keys {
            rows.sort_by(|a, b| keys[*a].cmp(&keys[*b]).then(a.cmp(b)));
        }
        Ok(rows)
    }

    /// Adds the results of the `positions` of a partition, which are all of it unless the function
    /// [splits](Self::splits). `frames` are theirs.
    fn run_partition(
        &self,
        begin: usize,
        end: usize,
        positions: Range<usize>,
        groups: &[(usize, usize)],
        frames: &[(usize, usize)],
        result: &mut Results,
    ) -> Result<()> {
        use WindowFunction::*;
        let window = self.window;
        let null = || Value::null(window.return_type.clone());
        match window.function {
            Aggregate => self.run_aggregate(positions.start, frames, result),
            Fill => self.run_fill(begin, end, result),
            RowNumber | Rank | PercentRank | CumeDist | Ntile if self.arg_keys.is_some() => {
                let mut work = Work::default();
                for (index, position) in positions.enumerate() {
                    let rows = self.frame_rows(frames[index], position, false)?;
                    work.add(rows.len())?;
                    result.push(&self.ranking_in_frame(position, &rows)?)?;
                }
                Ok(())
            }
            Ntile => {
                for position in positions {
                    check_at(position)?;
                    result.push(&ntile(&self.children[0][position], end - begin, position - begin)?)?;
                }
                Ok(())
            }
            DenseRank => {
                let out = &mut result.column.data_mut::<i64>()[begin..end];
                for (index, &(from, to)) in groups.iter().enumerate() {
                    out[from - begin..to - begin].fill(index as i64 + 1);
                }
                result.len = end;
                Ok(())
            }
            RowNumber | Rank | PercentRank | CumeDist => {
                // their frames had to be looked at, for the errors of offsets
                self.rank_rows(begin, end, begin..end, &mut result.column, begin..end);
                result.len = end;
                Ok(())
            }
            Lag | Lead => {
                for (index, position) in positions.enumerate() {
                    check_at(position)?;
                    result.push(&self.lead_lag(position, begin, end, frames[index])?)?;
                }
                Ok(())
            }
            FirstValue | LastValue | NthValue => {
                let mut work = Work::default();
                for (index, position) in positions.enumerate() {
                    let rows = self.frame_rows(frames[index], position, window.ignore_nulls)?;
                    work.add(rows.len())?;
                    let row = match window.function {
                        FirstValue => rows.first(),
                        LastValue => rows.last(),
                        _ => {
                            let n = self.children[1][position].as_i128().filter(|n| *n >= 1);
                            n.and_then(|n| rows.get(usize::try_from(n - 1).ok()?))
                        }
                    };
                    let input = self.input.as_ref().expect("a function of values has an argument");
                    result.push(&row.map_or_else(null, |row| input.get_value(*row)))?;
                }
                Ok(())
            }
        }
    }

    /// `dense_rank`: which group of peers of its partition each row is in.
    fn dense_ranks(&self) -> Result<Pieces> {
        let starts_group = |position: usize| self.peers.at(position).0 == position;
        let ranges = morsels(self.rows.len(), self.threads, 1);
        // how many groups of its last partition start in each range, and whether that partition does too
        let started = workers::parts(self.threads, ranges.len() - 1, |range| {
            let (begin, _, positions) = (self.partitions_in(ranges[range].clone()).last()).expect("a range has rows");
            let starts_here = begin == positions.start;
            Ok((
                positions.filter(|&position| starts_group(position)).count(),
                starts_here,
            ))
        })?;
        // and so how many groups of the partition that goes on into a range start before it
        let mut before = vec![0];
        for (groups, starts_here) in started {
            let earlier = if starts_here { 0 } else { before[before.len() - 1] };
            before.push(earlier + groups);
        }
        workers::parts(self.threads, ranges.len(), |range| {
            let (first, count) = (ranges[range].start, ranges[range].len());
            let mut column = Results::new(self.window, count).column;
            let out = &mut column.data_mut::<i64>()[..count];
            for (begin, _, positions) in self.partitions_in(ranges[range].clone()) {
                let mut rank = if begin < first { before[range] as i64 } else { 0 };
                for position in positions {
                    rank += i64::from(starts_group(position));
                    out[position - first] = rank;
                }
            }
            Ok((column, count))
        })
    }

    /// Writes the numbers or ranks of the `positions` of a partition to the `places` of `column`.
    fn rank_rows(&self, begin: usize, end: usize, positions: Range<usize>, column: &mut Vector, places: Range<usize>) {
        let count = end - begin;
        match self.window.function {
            WindowFunction::RowNumber => {
                let out = &mut column.data_mut::<i64>()[places];
                for (number, position) in out.iter_mut().zip(positions) {
                    *number = (position - begin) as i64 + 1;
                }
            }
            WindowFunction::Rank => {
                let out = &mut column.data_mut::<i64>()[places];
                for (rank, position) in out.iter_mut().zip(positions) {
                    *rank = (self.peers.at(position).0 - begin) as i64 + 1;
                }
            }
            function => {
                let out = &mut column.data_mut::<f64>()[places];
                for (rank, position) in out.iter_mut().zip(positions) {
                    let (from, to) = self.peers.at(position);
                    *rank = match function {
                        WindowFunction::CumeDist => (to - begin) as f64 / count as f64,
                        _ if count > 1 => (from - begin) as f64 / (count - 1) as f64,
                        _ => 0.0,
                    };
                }
            }
        }
    }

    /// RANK and its kind with ORDER BY among their arguments: over the frame, in that order.
    fn ranking_in_frame(&self, position: usize, rows: &[usize]) -> Result<Value> {
        use WindowFunction::*;
        let keys = self.arg_keys.as_ref().expect("checked by the caller");
        let own = &keys[position];
        let count = rows.len();
        let below = rows.iter().filter(|r| keys[**r] < *own).count();
        let own_or_below = rows.iter().filter(|r| keys[**r] <= *own).count();
        let row_number = below + rows.iter().filter(|r| keys[**r] == *own && **r < position).count() + 1;
        Ok(match self.window.function {
            RowNumber => Value::bigint(row_number as i64),
            Rank => Value::bigint(below as i64 + 1),
            PercentRank if count > 1 => Value::double(below as f64 / (count - 1) as f64),
            PercentRank => Value::double(0.0),
            CumeDist if count > 0 => Value::double(own_or_below as f64 / count as f64),
            CumeDist => Value::double(0.0),
            _ if count == 0 => Value::null(LogicalType::BIGINT),
            _ => ntile(&self.children[0][position], count, (row_number - 1).min(count - 1))?,
        })
    }

    fn lead_lag(&self, position: usize, begin: usize, end: usize, frame: (usize, usize)) -> Result<Value> {
        let window = self.window;
        let lead = window.function == WindowFunction::Lead;
        let offset = match self.children.get(1) {
            Some(offsets) => match offsets[position].as_i128() {
                Some(offset) => offset,
                None => return Ok(Value::null(window.return_type.clone())),
            },
            None => 1,
        };
        let forward = if lead { offset } else { -offset };
        let default = || match self.children.get(2) {
            Some(defaults) => defaults[position].clone(),
            None => Value::null(window.return_type.clone()),
        };
        if forward == 0 {
            return Ok(self.children[0][position].clone());
        }
        if let Some(keys) = &self.arg_keys {
            let rows = self.frame_rows(frame, position, window.ignore_nulls)?;
            let own_key = (&keys[position], position);
            // the rows before this one, and if it isn't there, the place where it would go
            let own_row = rows.iter().filter(|r| (&keys[**r], **r) < own_key).count() as i128;
            let mut target = own_row + forward;
            // a row that is not among them comes just before that place, so going forward lands one row earlier
            let has_value = (frame.0..frame.1).contains(&position)
                && !(window.ignore_nulls && self.children[0][position].is_null());
            if !has_value && forward > 0 {
                target -= 1;
            }
            return Ok(usize::try_from(target)
                .ok()
                .and_then(|at| rows.get(at))
                .map_or_else(default, |row| self.children[0][*row].clone()));
        }
        let usable = |p: usize| self.filtered_in[p] && !(window.ignore_nulls && self.children[0][p].is_null());
        let mut remaining = forward.unsigned_abs();
        if window.ignore_nulls || remaining >= CHECK_EVERY as u128 {
            // it may be far to that row, from each row again
            crate::execution::interrupt::check()?;
        }
        let target = if forward > 0 {
            (position + 1..end).find(|p| {
                if usable(*p) {
                    remaining -= 1;
                }
                remaining == 0
            })
        } else {
            (begin..position).rev().find(|p| {
                if usable(*p) {
                    remaining -= 1;
                }
                remaining == 0
            })
        };
        Ok(target.map_or_else(default, |row| self.children[0][row].clone()))
    }

    /// Adds the rows an aggregate takes of a frame to `rows`, each of group 0. `keys` are those of its argument, for
    /// DISTINCT.
    fn aggregated_rows(
        &self,
        frame: (usize, usize),
        position: usize,
        keys: Option<&SortKeys>,
        rows: &mut Vec<(usize, usize)>,
    ) -> Result<()> {
        rows.extend(self.frame_rows(frame, position, false)?.into_iter().map(|p| (p, 0)));
        if let Some(keys) = keys.filter(|_| self.window.distinct) {
            let mut seen = HashSet::new();
            // NULL is a value too: those that don't take any leave it out themselves
            rows.retain(|(p, _)| seen.insert(&keys[*p]));
        }
        Ok(())
    }

    /// The state of a frame from its rows one by one, for the errors of sums that overflow on the way.
    fn naive_state(&self, frame: (usize, usize), position: usize) -> Result<AggregateState> {
        let function = self
            .window
            .aggregate
            .as_ref()
            .expect("an aggregate window has a function");
        let keys = if self.window.distinct {
            Some(self.input_keys()?)
        } else {
            None
        };
        let mut rows = Vec::new();
        self.aggregated_rows(frame, position, keys, &mut rows)?;
        let mut states = [function.kind.initial_state()];
        function.update_keyed(self.input.as_ref(), self.rows.len(), &rows, &mut states, keys)?;
        let [state] = states;
        Ok(state)
    }

    fn run_aggregate(&self, begin: usize, frames: &[(usize, usize)], result: &mut Results) -> Result<()> {
        let window = self.window;
        let function = window.aggregate.as_ref().expect("an aggregate window has a function");
        let count = self.rows.len();
        let input = self.input.as_ref();
        let input_type = window.children.first().map(|c| &c.return_type);
        let keys = match input {
            Some(_) if window.distinct || self.extreme() => Some(self.input_keys()?),
            _ => None,
        };
        let incremental = window.exclude == WindowExclude::NoOther && !window.distinct && self.arg_keys.is_none();
        let mut states = [function.kind.initial_state()];
        let mut previous: Option<(usize, usize)> = None;
        // the result of the frame before, where a state is more than numbers
        let mut last: Option<Value> = None;
        let mut work = Work::default();
        let mut rows: Vec<(usize, usize)> = Vec::new();
        for (index, frame) in frames.iter().enumerate() {
            let position = begin + index;
            let same = incremental && previous == Some(*frame);
            rows.clear();
            if incremental {
                let extends = previous.filter(|(from, to)| *from == frame.0 && *to <= frame.1 && *from < *to);
                let from = match extends {
                    Some((_, to)) => to,
                    None => {
                        states = [function.kind.initial_state()];
                        frame.0
                    }
                };
                check_frame((from, frame.1))?;
                rows.extend((from..frame.1).filter(|p| self.filtered_in[*p]).map(|p| (p, 0)));
                previous = Some(*frame);
            } else {
                states = [function.kind.initial_state()];
                self.aggregated_rows(*frame, position, keys, &mut rows)?;
            }
            // the check goes by the rows summed, not by the frames: a frame that slides is summed again at each row
            work.add(rows.len())?;
            let added = match (rows.as_slice(), &self.unified) {
                ([], _) => true,
                ([(row, _)], Some(input)) => function.update_row(input, *row, &mut states[0]),
                _ => false,
            };
            if !added {
                function.update_keyed(input, count, &rows, &mut states, keys)?;
            }
            if let AggregateState::Count(_)
            | AggregateState::Integer { .. }
            | AggregateState::Double { .. }
            | AggregateState::Deviation(_) = &states[0]
            {
                result.push_state(states[0].clone(), window)?;
                continue;
            }
            // the states before it may have been numbers, as a deviation's are from its first row on
            result.flush(window)?;
            let value = match last.take().filter(|_| same) {
                Some(value) => value,
                None => {
                    work.add_result(&states[0])?;
                    function.finalize(&states[0], &window.return_type, input_type)?
                }
            };
            result.push(&value)?;
            last = Some(value);
        }
        Ok(())
    }

    /// `WindowFillExecutor`: NULLs become what a line through their neighbours says.
    fn run_fill(&self, begin: usize, end: usize, result: &mut Results) -> Result<()> {
        let window = self.window;
        let values = &self.children[0];
        // the order to measure along: the argument's, or else the window's
        let along = &self.children[1];
        let mut rows: Vec<usize> = (begin..end).collect();
        if let Some(keys) = &self.arg_keys {
            rows.sort_by(|a, b| keys[*a].cmp(&keys[*b]).then(a.cmp(b)));
        }
        // `FillValueFunction`: a value counts if it is there and finite
        let finite = |v: &Value| number(v).filter(|n| n.is_finite());
        let points: Vec<(usize, Option<f64>, Option<f64>)> = rows
            .iter()
            .map(|p| (*p, finite(&along[*p]), finite(&values[*p])))
            .collect();
        let mut all = values[begin..end].to_vec();
        // the neighbours with values, up to an order value that does not count
        let neighbours = |side: &mut dyn Iterator<Item = &(usize, Option<f64>, Option<f64>)>| {
            let mut found = Vec::new();
            for (p, x, y) in side {
                let Some(x) = x else { break };
                if let Some(y) = y {
                    found.push(((*x, *y), *p));
                    if found.len() == 2 {
                        break;
                    }
                }
            }
            found
        };
        for (at, (position, x, _)) in points.iter().enumerate() {
            if !values[*position].is_null() {
                continue;
            }
            let Some(x) = *x else {
                continue;
            };
            // the neighbours with values may be far
            crate::execution::interrupt::check()?;
            let before = neighbours(&mut points[..at].iter().rev());
            let after = neighbours(&mut points[at + 1..].iter());
            let line = match (before.as_slice(), after.as_slice()) {
                ([low, ..], [high, ..]) => Some((*low, *high)),
                ([last, previous], []) => Some((*previous, *last)),
                ([], [first, next]) => Some((*first, *next)),
                ([only], []) | ([], [only]) => Some((*only, *only)),
                _ => None,
            };
            let Some((((x0, y0), p0), ((x1, y1), p1))) = line else {
                continue;
            };
            // halved, for orders whose span doesn't fit in a double
            let span = x1 / 2.0 - x0 / 2.0;
            let along_line = if span == 0.0 { 0.0 } else { (x / 2.0 - x0 / 2.0) / span };
            let filled = y0 + (y1 - y0) * along_line;
            // `FillInterpolateFunc`: an interpolated integer lies between the two values, which the
            // double can round past
            let integral = !matches!(
                window.return_type.physical_type(),
                pintaildb_common::types::PhysicalType::Float | pintaildb_common::types::PhysicalType::Double
            );
            let hugeint = window.return_type.physical_type() == pintaildb_common::types::PhysicalType::Int128;
            // beyond the last known values, integers go on along the exact line (`TryExtrapolateInteger`)
            let exact = exact_ratio(&along[*position], &along[p0], &along[p1])
                .filter(|(n, d)| *n < 0 || n.unsigned_abs() > *d)
                .or_else(|| ratio_of(along_line).filter(|_| !(0.0..=1.0).contains(&along_line)));
            let beyond = exact.is_some() || !(0.0..=1.0).contains(&along_line);
            let value = if let Some((low, high)) = ends_of_integers(&values[p0], &values[p1]).filter(|_| beyond) {
                match extrapolated(low, high, exact) {
                    Some(value) => evaluate_scalar(
                        &BoundExpr::constant(Value::new(LogicalType::HUGEINT, ValueData::Int128(value))?)
                            .cast_to(&window.return_type, true),
                    )?,
                    None => Value::null(window.return_type.clone()),
                }
            } else if hugeint && (0.0..=1.0).contains(&along_line) {
                // `InterpolateOperator::Operation(hugeint_t)`: from the exact difference, which can overflow
                let (Some(lo), Some(hi)) = (values[p0].as_i128(), values[p1].as_i128()) else {
                    continue;
                };
                let interpolated = match hi.checked_sub(lo) {
                    Some(delta) => {
                        let offset = (delta as f64 * along_line) as i128;
                        lo.checked_add(offset).ok_or_else(|| {
                            Error::new(
                                ErrorKind::OutOfRange,
                                format!("Overflow in HUGEINT addition: {lo} + {offset}"),
                            )
                        })?
                    }
                    None => (lo as f64 + (hi as f64 - lo as f64) * along_line) as i128,
                };
                Value::new(window.return_type.clone(), ValueData::Int128(interpolated))?
            } else if integral && (0.0..=1.0).contains(&along_line) {
                let ((low, low_at), (high, high_at)) = if y0 <= y1 {
                    ((y0, p0), (y1, p1))
                } else {
                    ((y1, p1), (y0, p0))
                };
                if filled <= low {
                    values[low_at].clone()
                } else if filled >= high {
                    values[high_at].clone()
                } else {
                    like(&window.return_type, filled)?
                }
            } else {
                like(&window.return_type, filled)?
            };
            all[*position - begin] = value;
        }
        all.iter().try_for_each(|value| result.push(value))
    }
}

/// Two integers of at most 64 bits.
fn ends_of_integers(low: &Value, high: &Value) -> Option<(i128, i128)> {
    let of = |value: &Value| {
        let narrow = value.logical_type().is_integral()
            && !matches!(
                value.logical_type().id(),
                LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt
            );
        value.as_i128().filter(|_| narrow)
    };
    Some((of(low)?, of(high)?))
}

/// How far `x` is along the way from `x0` to `x1`, as a numerator and a denominator above 0, for integers of at most 64
/// bits, whose differences a double can round.
fn exact_ratio(x: &Value, x0: &Value, x1: &Value) -> Option<(i128, u128)> {
    let (start, end) = ends_of_integers(x0, x1)?;
    let (at, _) = ends_of_integers(x, x)?;
    let (n, d) = (at - start, end - start);
    (d != 0).then(|| (n * d.signum(), d.unsigned_abs()))
}

/// The same for a finite double, to its last bit; none where its size is 2^64 or more.
fn ratio_of(slope: f64) -> Option<(i128, u128)> {
    if !slope.is_finite() || slope.abs() >= 2f64.powi(64) {
        return None;
    }
    // so small that any distance times it rounds to 0
    if slope.abs() <= 2f64.powi(-65) {
        return Some((0, 1));
    }
    let bits = slope.abs().to_bits();
    let mantissa = i128::from((bits & ((1 << 52) - 1)) | (1 << 52));
    let exponent = (bits >> 52) as i32 - 1075;
    let numerator = if slope < 0.0 { -mantissa } else { mantissa };
    Some(match exponent {
        0.. => (numerator << exponent, 1),
        _ => (numerator, 1 << -exponent),
    })
}

/// `TryExtrapolateInteger`: `low + (high - low) * ratio`, rounded once from the smaller of the two, to even in the middle;
/// none for no ratio, and where the distance to the smaller one does not fit in 64 bits.
fn extrapolated(low: i128, high: i128, ratio: Option<(i128, u128)>) -> Option<i128> {
    let (numerator, denominator) = ratio?;
    if numerator == 0 {
        return Some(low);
    }
    let product = (high - low).unsigned_abs().checked_mul(numerator.unsigned_abs())?;
    let negative = numerator < 0;
    let (mut offset, rest) = (product / denominator, product % denominator);
    let delta = (high - low).unsigned_abs();
    let mut below = negative;
    if low > high {
        offset = if negative {
            delta + offset
        } else {
            offset.checked_sub(delta)?
        };
        below = !negative;
    }
    if rest > denominator - rest || (rest == denominator - rest && offset % 2 == 1) {
        offset += 1;
    }
    let offset = i128::from(u64::try_from(offset).ok()?);
    let anchor = low.min(high);
    Some(if below { anchor - offset } else { anchor + offset })
}

/// The number a value stands for, the unscaled one for DECIMAL.
fn number(value: &Value) -> Option<f64> {
    match value.data() {
        ValueData::Float(v) => Some(f64::from(*v)),
        ValueData::Double(v) => Some(*v),
        _ => value.as_i128().map(|v| v as f64),
    }
}

/// `number` in reverse.
fn like(ty: &LogicalType, number: f64) -> Result<Value> {
    use pintaildb_common::types::PhysicalType as P;
    let rounded = number.round();
    // a value the type cannot hold is NULL: past an integer's range, or a DECIMAL's width
    let range = match ty.physical_type() {
        P::Int8 => Some((f64::from(i8::MIN), f64::from(i8::MAX))),
        P::Int16 => Some((f64::from(i16::MIN), f64::from(i16::MAX))),
        P::Int32 => Some((f64::from(i32::MIN), f64::from(i32::MAX))),
        P::Int64 => Some((i64::MIN as f64, i64::MAX as f64)),
        P::Int128 => Some((i128::MIN as f64, i128::MAX as f64)),
        P::UInt8 => Some((0.0, f64::from(u8::MAX))),
        P::UInt16 => Some((0.0, f64::from(u16::MAX))),
        P::UInt32 => Some((0.0, f64::from(u32::MAX))),
        P::UInt64 => Some((0.0, u64::MAX as f64)),
        P::UInt128 => Some((0.0, u128::MAX as f64)),
        _ => None,
    };
    // (exclusive bounds) a DECIMAL holds fewer digits than its integer, and coarse timestamps have to
    // be timestamps in microseconds, short of the infinities
    let micros = i64::MAX as f64;
    let range = match (ty.decimal_properties(), ty.id()) {
        (Some((width, _)), _) => {
            let limit = 10f64.powi(i32::from(width));
            Some((-limit, limit))
        }
        (None, LogicalTypeId::TimestampSec) => Some((-micros / 1e6, micros / 1e6)),
        (None, LogicalTypeId::TimestampMs) => Some((-micros / 1e3, micros / 1e3)),
        // an integer's minimum is a double, its maximum plus one is the double past it
        (None, _) => range.map(|(low, high)| (low.next_down(), high + 1.0)),
    };
    if let Some((low, high)) = range
        && (!rounded.is_finite() || rounded <= low || rounded >= high)
    {
        return Ok(Value::null(ty.clone()));
    }
    let data = match ty.physical_type() {
        P::Float => ValueData::Float(number as f32),
        P::Double => ValueData::Double(number),
        P::Int8 => ValueData::Int8(rounded as i8),
        P::Int16 => ValueData::Int16(rounded as i16),
        P::Int32 => ValueData::Int32(rounded as i32),
        P::Int64 => ValueData::Int64(rounded as i64),
        P::Int128 => ValueData::Int128(rounded as i128),
        P::UInt8 => ValueData::UInt8(rounded as u8),
        P::UInt16 => ValueData::UInt16(rounded as u16),
        P::UInt32 => ValueData::UInt32(rounded as u32),
        P::UInt64 => ValueData::UInt64(rounded as u64),
        P::UInt128 => ValueData::UInt128(rounded as u128),
        _ => return evaluate_scalar(&BoundExpr::constant(Value::double(number)).cast_to(ty, false)),
    };
    // times stop at the end of the day
    let day = match ty.id() {
        LogicalTypeId::Time => Some(86_400_000_000.0),
        LogicalTypeId::TimeNs => Some(86_400_000_000_000.0),
        _ => None,
    };
    if day.is_some_and(|day| !(0.0..=day).contains(&rounded)) {
        return Ok(Value::null(ty.clone()));
    }
    Value::new(ty.clone(), data)
}

/// `WindowNtileExecutor`, with thanks from SQLite's ntileValueFunc().
fn ntile(buckets: &Value, total: usize, row: usize) -> Result<Value> {
    let Some(buckets) = buckets.as_i128() else {
        return Ok(Value::null(LogicalType::BIGINT));
    };
    if buckets <= 0 {
        return Err(invalid_input("Argument for ntile must be greater than zero"));
    }
    let total = total as i128;
    let buckets = buckets.min(total);
    let size = total / buckets;
    let large = total - buckets * size;
    let small_start = large * (size + 1);
    let row = row as i128;
    let bucket = if row < small_start {
        1 + row / (size + 1)
    } else {
        1 + large + (row - small_start) / size
    };
    Ok(Value::bigint(bucket as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_sort_as_one() {
        let count = 100_000u64;
        let mixed = |at: u64| at.wrapping_mul(0xD134_2543_DE82_EF95) >> 20;
        // spread, falling, few values, most of them one value, and a pattern that repeats: no two are equal, as each
        // has its place
        let values: [&dyn Fn(u64) -> u64; 5] = [
            &mixed,
            &|at| count - at,
            &|at| mixed(at) % 3,
            &|at| if at % 1000 == 0 { mixed(at) } else { 7 },
            &|at| at % 4096,
        ];
        for value in values {
            let entries: Vec<(u64, u64)> = (0..count).map(|at| (value(at), at)).collect();
            let mut expected = entries.clone();
            expected.sort();
            for threads in [2, 8, 1000] {
                let mut sorted = entries.clone();
                sort_by_ranges(&mut sorted, threads, Ord::cmp).unwrap();
                assert!(sorted == expected, "{threads} threads");
            }
        }
        // one thread has ranges for more entries than it sorts soon
        let count = (1 << 20) + 1000;
        for value in [&mixed as &dyn Fn(u64) -> u64, &|at| count - at, &|at| mixed(at) % 3] {
            let mut sorted: Vec<(u64, u64)> = (0..count).map(|at| (value(at), at)).collect();
            let mut expected = sorted.clone();
            expected.sort();
            sort_by_ranges(&mut sorted, 1, Ord::cmp).unwrap();
            assert!(sorted == expected);
        }
    }

    #[test]
    fn a_stopped_query_sorts_no_more() {
        use crate::execution::interrupt::{InterruptHandle, InterruptState, with_state};
        let handle = InterruptHandle::new();
        handle.interrupt();
        let state = InterruptState {
            handle: Some(handle),
            ..Default::default()
        };
        for threads in [1, 8] {
            let mut entries: Vec<u64> = (0..2000).rev().collect();
            let sorted = with_state(state.clone(), || sort_by_ranges(&mut entries, threads, Ord::cmp));
            assert!(sorted.is_err(), "{threads} threads");
        }
    }
}
