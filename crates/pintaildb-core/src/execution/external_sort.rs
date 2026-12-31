// Ported from cpp-baseline/src/common/sort/{sort,sorted_run_merger}.cpp @ rust-port-baseline
//
//! The rows of an ORDER BY. Each thread gathers its own ([`LocalRows`]), as long as [`OperatorMemory`] gives them
//! room; when it does not, the thread sorts those it has into a run that goes to a temporary file. At the end the rows
//! in memory are sorted, on all threads, and gathered as they are asked for; if there are runs they are merged with
//! them ([`Merge`]), in parts that threads do at once. Ties keep the order the rows came in: the order of their morsels,
//! which the rows of a run have with them as a column after their own. What sorting them will take counts with them as
//! they come. Once there are as many runs as can be merged at once, threads write long ones together ([`shared`]); if
//! there are still too many in the end, the shortest are merged into one first.

mod shared;

use super::physical::check_buffered_rows;
use super::temporary::{Buffered, OperatorMemory, SharedFile, SpillFile, current, estimated_bytes};
use super::workers;
use crate::storage::file_limits::file_descriptor_limit;
use crate::storage::log_writer::can_serialize;
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{OrderModifiers, PARALLEL_SORT_ROWS, SortedRows, create_sort_keys};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use shared::SharedRuns;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The threads' runs together have at least this many rows, however little memory there is, so that there are not
/// too many of them.
const MIN_RUN_ROWS: usize = 16 * STANDARD_VECTOR_SIZE;

/// With forced spilling ([`QueryMemory::forces_spill`]), a run has at least this many rows, and threads write runs
/// together once there are this many: so that small sorts do all of it, too.
///
/// [`QueryMemory::forces_spill`]: super::temporary::QueryMemory::forces_spill
const FORCED_RUN_ROWS: usize = 64;
const FORCED_OWN_RUNS: usize = 2;

/// How many runs are merged at once, at most and at least. Each has a chunk and its keys in memory: more than
/// [`MIN_MERGE_WIDTH`] only as far as they take [`MERGE_SHARE`] of the memory limit.
const MAX_MERGE_WIDTH: usize = 128;
const MIN_MERGE_WIDTH: usize = 32;
const MERGE_SHARE: usize = 8;

/// The runs of a merge are few enough for this many threads to have room for a part each, if there are so many threads.
const MERGE_THREADS: usize = 8;

/// What the parts of a merge that are done at once may hold of the memory limit: the rows they read, and those rows
/// again in their order.
const PARTS_SHARE: usize = 4;

/// The chunks of a part of a merge, at most (a row group, unless there are more runs than that) and at least.
const MAX_PART_CHUNKS: usize = 60;
const MIN_PART_CHUNKS: usize = 8;

/// What a thread takes of the memory limit ahead of its next rows.
const RESERVE_AHEAD: usize = 1 << 20;

/// The sorted rows a thread gathers at a time: a row group's, for a sink that writes them.
pub const MORSEL_ROWS: usize = 60 * STANDARD_VECTOR_SIZE;

/// The rows of a run that are gathered at a time to be written: they are held twice meanwhile.
const WRITE_ROWS: usize = 16 * STANDARD_VECTOR_SIZE;

/// How many runs to merge at once within `limit`, where a row takes `row_bytes` with its key, in a process that may
/// open `files` files: the rest of it, other sorts among it, needs some too.
fn merge_width(limit: usize, row_bytes: usize, files: usize) -> usize {
    let run_bytes = row_bytes.max(1).saturating_mul(STANDARD_VECTOR_SIZE);
    let width = (limit / MERGE_SHARE / run_bytes).min(files / 4);
    width.clamp(MIN_MERGE_WIDTH, MAX_MERGE_WIDTH)
}

/// How many of up to `width` runs to merge at once so that threads have room for their parts, of `room` chunks: each part
/// holds some of every run, so that with many runs few threads work, and merging some of them before is faster.
fn threaded_width(room: usize, width: usize, threads: usize) -> usize {
    let runs = room / (4 * threads.clamp(1, MERGE_THREADS));
    runs.clamp(MIN_MERGE_WIDTH.min(width), width)
}

/// How many of `runs` runs to merge into one next, so that `width` are left in the end and as few rows as can be are
/// written again.
fn next_merge(runs: usize, width: usize) -> usize {
    (runs - width + 1).min(width)
}

/// How many files each of `width` runs may have open at once, in a process that may open `files`.
fn run_files(files: usize, width: usize) -> usize {
    (files / 4 / width.max(1)).max(1)
}

/// How many chunks the parts of a merge that are done at once may hold, of rows that take `row_bytes`.
fn parts_room(limit: usize, row_bytes: usize) -> usize {
    limit / PARTS_SHARE / row_bytes.max(1).saturating_mul(STANDARD_VECTOR_SIZE)
}

/// Where rows come in the input: those of an earlier pipeline first, then those of an earlier morsel.
type Position = (usize, usize);

/// Rows of a morsel that follow each other.
#[derive(Debug)]
struct Batch {
    position: Position,
    /// how many rows of the morsel come before them
    first_row: usize,
    rows: ColumnDataCollection,
}

/// The rows one thread gathered.
#[derive(Debug, Default)]
pub struct LocalRows {
    /// the pipeline the thread is on
    pipeline: usize,
    batches: Vec<Batch>,
    count: usize,
    /// what they take with what sorting them does, whether or not the limit had room for it
    bytes: usize,
    /// what it took of the memory limit, and how much of that is for rows to come
    reserved: usize,
    ahead: usize,
}

#[derive(Debug, Default)]
struct Gathered {
    batches: Vec<Batch>,
    runs: Vec<StoredRun>,
    /// what a row of the runs takes, with its key, in the run where that is the most
    row_bytes: usize,
    /// the pipelines that gave rows so far, and the threads at work on the last
    pipelines: usize,
    threads: usize,
    /// the rows of the pipeline that runs on one thread
    serial: Option<LocalRows>,
    /// the merge of the runs, once the input is done, and how far a reader on one thread is in it
    merge: Option<Arc<Merge>>,
    scan: MergeScan,
}

/// The rows of a sort, from all threads.
#[derive(Debug)]
pub struct SortRows {
    types: Vec<LogicalType>,
    orders: Vec<(usize, OrderModifiers)>,
    can_spill: bool,
    /// what sorting takes for a row, if that is the same for all ([`SortedRows::fixed_row_bytes`])
    row_bytes: Option<usize>,
    /// what the sort may hold of the limit, among the operators that run at once
    memory: OperatorMemory,
    /// what rows that cannot spill hold of it, and how many there are
    buffered: Buffered,
    buffered_rows: AtomicUsize,
    gathered: Mutex<Gathered>,
    /// the runs that threads write together
    shared: SharedRuns,
    /// the rows of a sort that fit in memory, once the input is done
    sorted: Mutex<Option<Arc<SortedRows>>>,
}

impl SortRows {
    pub fn new(types: Vec<LogicalType>, orders: Vec<(usize, OrderModifiers)>) -> Self {
        Self {
            can_spill: can_serialize(&types),
            row_bytes: SortedRows::fixed_row_bytes(&types, &orders),
            types,
            orders,
            memory: OperatorMemory::new(MemoryTag::OrderBy),
            buffered: Buffered::new(MemoryTag::OrderBy),
            buffered_rows: AtomicUsize::new(0),
            gathered: Mutex::default(),
            shared: SharedRuns::default(),
            sorted: Mutex::default(),
        }
    }

    /// A thread starts on a pipeline. The first one finds no other at work: its pipeline comes after those before it,
    /// and counts its morsels from the start again.
    pub fn start_thread(&self) -> LocalRows {
        let mut gathered = self.gathered.lock();
        if gathered.threads == 0 {
            Self::end_serial(&mut gathered);
            gathered.pipelines += 1;
        }
        gathered.threads += 1;
        LocalRows {
            pipeline: gathered.pipelines,
            ..LocalRows::default()
        }
    }

    /// A thread is done with a pipeline.
    pub fn end_thread(&self, local: LocalRows) {
        self.memory.release(local.ahead);
        let mut gathered = self.gathered.lock();
        gathered.threads -= 1;
        gathered.batches.extend(local.batches);
    }

    /// For rows of pipeline `pipeline` that come from elsewhere, with their morsels: [`Self::add`] takes them. The rows of
    /// a morsel all go through the same one, one after another.
    pub fn rows_of(&self, pipeline: usize) -> LocalRows {
        // the pipelines that `start_thread` and `sink` number come after it
        let mut gathered = self.gathered.lock();
        gathered.pipelines = gathered.pipelines.max(pipeline);
        drop(gathered);
        LocalRows {
            pipeline,
            ..LocalRows::default()
        }
    }

    /// The rows of `local`, which [`Self::rows_of`] made, are complete.
    pub fn add(&self, local: LocalRows) {
        self.memory.release(local.ahead);
        self.gathered.lock().batches.extend(local.batches);
    }

    fn end_serial(gathered: &mut Gathered) {
        if let Some(local) = gathered.serial.take() {
            gathered.batches.extend(local.batches);
        }
    }

    /// The next rows of a pipeline that runs on one thread.
    pub fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let mut gathered = self.gathered.lock();
        let mut local = match gathered.serial.take() {
            Some(local) => local,
            None => {
                gathered.pipelines += 1;
                LocalRows {
                    pipeline: gathered.pipelines,
                    ..LocalRows::default()
                }
            }
        };
        drop(gathered);
        let result = self.sink_local(&mut local, 0, chunk, MIN_RUN_ROWS);
        self.gathered.lock().serial = Some(local);
        result
    }

    /// The next rows of morsel `batch` from one of several threads.
    pub fn sink_on_thread(&self, local: &mut LocalRows, batch: usize, chunk: &DataChunk) -> Result<()> {
        let run_rows = (MIN_RUN_ROWS / current().threads().max(1)).max(2 * STANDARD_VECTOR_SIZE);
        self.sink_local(local, batch, chunk, run_rows)
    }

    fn sink_local(&self, local: &mut LocalRows, batch: usize, chunk: &DataChunk, run_rows: usize) -> Result<()> {
        let position = (local.pipeline, batch);
        if local.batches.last().is_none_or(|last| last.position != position) {
            local.batches.push(Batch {
                position,
                first_row: 0,
                rows: ColumnDataCollection::new(self.types.clone()),
            });
        }
        local.batches.last_mut().expect("just pushed").rows.append(chunk);
        local.count += chunk.len();
        if !self.can_spill {
            self.buffered.add_chunk(chunk);
            let rows = self.buffered_rows.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
            return check_buffered_rows(&self.types, rows);
        }
        let bytes = estimated_bytes(chunk) + self.sorting_bytes(chunk);
        local.bytes += bytes;
        if bytes <= local.ahead {
            local.ahead -= bytes;
            return Ok(());
        }
        if let Some(taken) = self.memory.try_grow_ahead(bytes, RESERVE_AHEAD) {
            local.reserved += taken;
            local.ahead += taken - bytes;
            return Ok(());
        }
        let run_rows = match current().forces_spill() {
            true => run_rows.min(FORCED_RUN_ROWS),
            false => run_rows,
        };
        if local.count < run_rows {
            return Ok(());
        }
        self.spill(local)
    }

    /// What sorting the rows of `chunk` takes besides them.
    fn sorting_bytes(&self, chunk: &DataChunk) -> usize {
        if let Some(bytes) = self.row_bytes {
            return chunk.len() * bytes;
        }
        let keys = self.orders.iter().map(|&(column, _)| chunk.column(column).clone());
        // a value takes about what its key does
        let keys = DataChunk::from_columns(keys.collect(), chunk.len());
        chunk.len() * SortedRows::KEYED_ROW_BYTES + estimated_bytes(&keys)
    }

    /// How many runs of rows that take `row_bytes` are merged at once, and how many files each may have open meanwhile.
    fn width(row_bytes: usize) -> (usize, usize) {
        let memory = current();
        let open_files = file_descriptor_limit().map_or(usize::MAX, |limit| limit as usize);
        let width = merge_width(memory.limit(), row_bytes, open_files);
        let width = threaded_width(parts_room(memory.limit(), row_bytes), width, memory.threads());
        (width, run_files(open_files, width))
    }

    /// Sorts the rows of `local` into a run of their own, or gives them to one of all threads once there are as many
    /// runs as are merged at once.
    fn spill(&self, local: &mut LocalRows) -> Result<()> {
        let row_bytes = std::mem::take(&mut local.bytes).div_ceil(local.count.max(1));
        let (runs, row_bytes) = {
            let mut gathered = self.gathered.lock();
            gathered.row_bytes = gathered.row_bytes.max(row_bytes);
            (gathered.runs.len(), gathered.row_bytes)
        };
        let (width, files) = Self::width(row_bytes);
        let own_runs = match current().forces_spill() {
            true => FORCED_OWN_RUNS,
            false => width,
        };
        let own = match runs < own_runs {
            true => Some(StoredRun::new(&self.run_orders())?),
            false => None,
        };
        let batches = std::mem::take(&mut local.batches);
        let last = batches.last().expect("there are rows to spill");
        // the rest of the morsel comes after what goes to the run
        local.batches.push(Batch {
            position: last.position,
            first_row: last.first_row + last.rows.len(),
            rows: ColumnDataCollection::new(self.types.clone()),
        });
        local.count = 0;
        local.ahead = 0;
        let bytes = std::mem::take(&mut local.reserved);
        let sorted = self.sorted_run(batches, false)?;
        let done = |run| self.gathered.lock().runs.push(run);
        let Some(mut run) = own else {
            let (types, orders) = (self.run_types(), self.run_orders());
            return self
                .shared
                .add(sorted, bytes, &self.memory, (&types, &orders), files, done);
        };
        let mut at = 0;
        while at < sorted.rows.len() {
            let end = sorted.rows.len().min(at + WRITE_ROWS);
            for chunk in sorted.gather(at..end) {
                run.write(&chunk)?;
            }
            at = end;
        }
        drop(sorted);
        // there may be hundreds of runs before they are merged: none of them keeps its file open
        run.park()?;
        done(run);
        self.memory.release(bytes);
        Ok(())
    }

    /// The types of the rows of a run: their own, then their place in the input.
    fn run_types(&self) -> Vec<LogicalType> {
        let mut types = self.types.clone();
        types.push(LogicalType::UHUGEINT);
        types
    }

    /// The order of the rows of a run, which no two have the same place in.
    fn run_orders(&self) -> Vec<(usize, OrderModifiers)> {
        let mut orders = self.orders.clone();
        orders.push((self.types.len(), OrderModifiers::ASC_NULLS_LAST));
        orders
    }

    /// The rows of `batches` as those of a run, sorted.
    fn sorted_run(&self, mut batches: Vec<Batch>, parallel: bool) -> Result<SortedRun> {
        batches.sort_by_key(|batch| (batch.position, batch.first_row));
        let mut chunks = Vec::new();
        let mut places = Vec::new();
        for batch in batches {
            let (pipeline, morsel) = batch.position;
            let mut place = (pipeline as u128) << 96 | (morsel as u128) << 40 | batch.first_row as u128;
            for chunk in batch.rows.chunks() {
                places.push(place);
                place += chunk.len() as u128;
                chunks.push(chunk.clone());
            }
        }
        let rows = SortedRows::new(chunks, &self.types, &self.orders, parallel)?;
        Ok(SortedRun { rows, places })
    }

    /// The input is done: sorts what is in memory, and starts merging it with the runs if there are any.
    pub fn finish(&self) -> Result<()> {
        let (mut batches, runs) = {
            let mut gathered = self.gathered.lock();
            Self::end_serial(&mut gathered);
            (
                std::mem::take(&mut gathered.batches),
                std::mem::take(&mut gathered.runs),
            )
        };
        let count: usize = batches.iter().map(|batch| batch.rows.len()).sum();
        // on the workers, the sort uses them all; a query on one thread sorts on its own thread
        let parallel = count >= PARALLEL_SORT_ROWS && current().threads() > 1;
        if runs.is_empty() {
            batches.sort_by_key(|batch| (batch.position, batch.first_row));
            let chunks = batches.iter().flat_map(|batch| batch.rows.chunks().cloned()).collect();
            drop(batches);
            let sort = || SortedRows::new(chunks, &self.types, &self.orders, parallel);
            let sorted = if parallel { workers::install(sort) } else { sort() }?;
            *self.sorted.lock() = Some(Arc::new(sorted));
            return Ok(());
        }
        let sort = || self.sorted_run(batches, parallel);
        let rows = if parallel { workers::install(sort) } else { sort() }?;
        let mut in_memory = self.shared.rest();
        in_memory.push(rows);
        let merge = self.merge(runs, in_memory)?;
        self.gathered.lock().merge = Some(Arc::new(merge));
        self.memory.finish();
        Ok(())
    }

    /// The merge of the runs in `files` and of those of `rows`.
    fn merge(&self, mut files: Vec<StoredRun>, rows: Vec<SortedRun>) -> Result<Merge> {
        let orders = self.run_orders();
        let row_bytes = self.gathered.lock().row_bytes;
        let (width, _) = Self::width(row_bytes);
        // only the files of the merge at hand are open
        let open = |files: Vec<StoredRun>| files.into_iter().map(StoredRun::open).collect::<Result<Vec<Run>>>();
        // the smallest runs into one, until few enough are left
        while files.len() > width {
            files.sort_by_key(|run| run.keys.len());
            let rest = files.split_off(next_merge(files.len(), width));
            let merge = Merge::new(open(files)?, self.run_types(), orders.clone(), row_bytes);
            let mut merged = StoredRun::new(&orders)?;
            let mut scan = MergeScan::default();
            while let Some(chunk) = scan.next_chunk(&merge)? {
                merged.write(&chunk)?;
            }
            merged.park()?;
            files = rest;
            files.push(merged);
        }
        let mut runs = open(files)?;
        for rows in rows.into_iter().filter(|rows| !rows.rows.is_empty()) {
            runs.push(Run::in_memory(rows, &orders)?);
        }
        let mut merge = Merge::new(runs, self.run_types(), orders, row_bytes);
        merge.columns = self.types.len();
        Ok(merge)
    }

    /// The sorted rows, if they all fit in memory: else they come from [`Self::next_merged`].
    pub fn sorted(&self) -> Option<Arc<SortedRows>> {
        self.sorted.lock().clone()
    }

    /// The merge that gives the rows of a sort that spilled, once the input is done.
    pub fn merged(&self) -> Option<Arc<Merge>> {
        self.gathered.lock().merge.clone()
    }

    /// The next chunk of the rows of a sort that spilled.
    pub fn next_merged(&self) -> Result<Option<DataChunk>> {
        let Some(merge) = self.merged() else {
            return Ok(None);
        };
        let mut scan = std::mem::take(&mut self.gathered.lock().scan);
        let chunk = scan.next_chunk(&merge);
        self.gathered.lock().scan = scan;
        chunk
    }
}

/// Reads sorted rows on one thread, which has the others gather them a few morsels ahead.
#[derive(Debug, Default)]
pub struct SortedScan {
    next: usize,
    ready: std::vec::IntoIter<DataChunk>,
}

impl SortedScan {
    pub fn next_chunk(&mut self, rows: &SortedRows) -> Option<DataChunk> {
        /// what a thread gathers at a time
        const ROWS: usize = 32 * STANDARD_VECTOR_SIZE;
        if let Some(chunk) = self.ready.next() {
            return Some(chunk);
        }
        let threads = current().threads().max(1);
        let start = self.next;
        self.next = rows.len().min(start + threads * ROWS);
        let parts = (self.next - start).div_ceil(ROWS);
        let gather = |part: usize| {
            let from = start + part * ROWS;
            rows.gather(from..self.next.min(from + ROWS))
        };
        let gathered = if parts > 1 {
            workers::scoped(parts, gather)
        } else {
            (0..parts).map(gather).collect()
        };
        self.ready = gathered.into_iter().flatten().collect::<Vec<_>>().into_iter();
        self.ready.next()
    }
}

/// The rows of a run in memory, sorted. Those with equal keys are in the order they came in without their places, which
/// are put with them as they are gathered.
#[derive(Debug)]
struct SortedRun {
    rows: SortedRows,
    /// the place in the input of the first row of each chunk that was sorted: its others follow
    places: Vec<u128>,
}

impl SortedRun {
    /// The rows at `range` of the order, as those of a run.
    fn gather(&self, range: Range<usize>) -> Vec<DataChunk> {
        let mut positions = self.rows.positions(range.clone());
        let with_places = |chunk: DataChunk| {
            let mut places = Vector::new(LogicalType::UHUGEINT, chunk.len().max(1));
            let values = places.data_mut::<u128>().iter_mut().take(chunk.len());
            for (value, (chunk, row)) in values.zip(&mut positions) {
                *value = self.places[chunk] + row as u128;
            }
            let mut columns = chunk.columns().to_vec();
            columns.push(places);
            DataChunk::from_columns(columns, chunk.len())
        };
        self.rows.gather(range).into_iter().map(with_places).collect()
    }

    /// The key of row `row` of the order.
    fn key(&self, row: usize, orders: &[(usize, OrderModifiers)]) -> Result<Vec<u8>> {
        key_of(&self.gather(row..row + 1)[0], 0, orders)
    }
}

/// Where a chunk of a run is: in which of its files, and from where to where in it.
#[derive(Debug, Clone, Copy)]
struct ChunkPlace {
    file: usize,
    start: u64,
    end: u64,
}

/// A run that is written to its files: one, unless threads wrote it together.
#[derive(Debug)]
struct StoredRun {
    files: Vec<SpillFile>,
    orders: Vec<(usize, OrderModifiers)>,
    /// the key of the first row of each chunk, and where the chunk is
    keys: Vec<Vec<u8>>,
    places: Vec<ChunkPlace>,
}

impl StoredRun {
    /// A run of rows in the order of `orders`, none yet.
    fn new(orders: &[(usize, OrderModifiers)]) -> Result<Self> {
        Ok(Self {
            files: vec![current().spill_file(MemoryTag::OrderBy)?],
            orders: orders.to_vec(),
            keys: Vec::new(),
            places: Vec::new(),
        })
    }

    fn write(&mut self, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.keys.push(key_of(chunk, 0, &self.orders)?);
        let file = &mut self.files[0];
        let start = file.position();
        file.write(chunk)?;
        let end = file.position();
        self.places.push(ChunkPlace { file: 0, start, end });
        Ok(())
    }

    /// Closes its files until the run is read.
    fn park(&mut self) -> Result<()> {
        self.files.iter_mut().try_for_each(|file| file.park())
    }

    fn open(self) -> Result<Run> {
        let files = self.files.into_iter().map(SpillFile::into_shared);
        Ok(Run {
            keys: self.keys,
            rows: RunRows::File {
                files: files.collect::<Result<_>>()?,
                places: self.places,
            },
        })
    }
}

/// The key of row `row` of `chunk`.
fn key_of(chunk: &DataChunk, row: usize, orders: &[(usize, OrderModifiers)]) -> Result<Vec<u8>> {
    let sel = SelectionVector::from_vec(vec![row as u32]);
    let columns: Vec<(Vector, OrderModifiers)> = orders
        .iter()
        .map(|&(column, modifiers)| {
            let mut column = chunk.column(column).clone();
            column.slice(&sel, 1);
            (column, modifiers)
        })
        .collect();
    let columns: Vec<(&Vector, OrderModifiers)> = columns.iter().map(|(column, m)| (column, *m)).collect();
    Ok(create_sort_keys(&columns, 1)?.remove(0))
}

/// A run being merged, which threads read at once.
#[derive(Debug)]
struct Run {
    /// the key of the first row of each chunk
    keys: Vec<Vec<u8>>,
    rows: RunRows,
}

#[derive(Debug)]
enum RunRows {
    /// where each chunk is
    File {
        files: Vec<SharedFile>,
        places: Vec<ChunkPlace>,
    },
    /// chunks that are full but for the last
    Memory(SortedRun),
}

impl Run {
    fn in_memory(rows: SortedRun, orders: &[(usize, OrderModifiers)]) -> Result<Self> {
        let keys = (0..rows.rows.len())
            .step_by(STANDARD_VECTOR_SIZE)
            .map(|row| key_of(&rows.gather(row..row + 1)[0], 0, orders))
            .collect::<Result<_>>()?;
        Ok(Self {
            keys,
            rows: RunRows::Memory(rows),
        })
    }

    fn chunk(&self, index: usize) -> Result<DataChunk> {
        match &self.rows {
            RunRows::File { files, places } => {
                let ChunkPlace { file, start, end } = places[index];
                files[file].read_at(start, end)
            }
            RunRows::Memory(rows) => {
                let start = index * STANDARD_VECTOR_SIZE;
                let end = rows.rows.len().min(start + STANDARD_VECTOR_SIZE);
                Ok(rows.gather(start..end).remove(0))
            }
        }
    }

    /// Adds the rows with keys from `from` on that are below `to` to `chunks`.
    fn read(
        &self,
        from: Option<&[u8]>,
        to: Option<&[u8]>,
        orders: &[(usize, OrderModifiers)],
        chunks: &mut Vec<DataChunk>,
    ) -> Result<()> {
        // the rows before the first chunk that starts at `from` or later may be in the one before it
        let first = from.map_or(0, |from| {
            self.keys.partition_point(|key| key.as_slice() < from).saturating_sub(1)
        });
        let last = to.map_or(self.keys.len(), |to| {
            self.keys.partition_point(|key| key.as_slice() < to)
        });
        for index in first..last {
            let mut chunk = self.chunk(index)?;
            let start = match from {
                Some(from) if index == first => rows_below(&chunk, from, orders)?,
                _ => 0,
            };
            let end = match to {
                Some(to) if index + 1 == last => rows_below(&chunk, to, orders)?,
                _ => chunk.len(),
            };
            if start >= end {
                continue;
            }
            if end - start < chunk.len() {
                let sel = SelectionVector::from_vec((start as u32..end as u32).collect());
                chunk.slice(&sel, end - start);
                // the rows of the parts beside this one go now, not when all runs are read
                chunk.flatten();
            }
            chunks.push(chunk);
        }
        Ok(())
    }
}

/// How many rows of `chunk`, which is sorted, have a key below `key`.
fn rows_below(chunk: &DataChunk, key: &[u8], orders: &[(usize, OrderModifiers)]) -> Result<usize> {
    let mut rows = Range {
        start: 0,
        end: chunk.len(),
    };
    while !rows.is_empty() {
        let middle = rows.start + rows.len() / 2;
        if key_of(chunk, middle, orders)?.as_slice() < key {
            rows.start = middle + 1;
        } else {
            rows.end = middle;
        }
    }
    Ok(rows.start)
}

/// Merges runs of rows sorted by the same keys, no two of which are equal. The merge is cut into parts by some of the
/// keys, and each part is done on its own, whichever thread does it when: the rows of the part are read from all runs
/// and sorted.
#[derive(Debug)]
pub struct Merge {
    runs: Vec<Run>,
    /// the first key of each part but the first
    cuts: Vec<Vec<u8>>,
    /// how many parts may be done at once
    at_once: usize,
    types: Vec<LogicalType>,
    orders: Vec<(usize, OrderModifiers)>,
    /// how many of the columns the merged rows have, the first ones
    columns: usize,
}

/// How many chunks the parts of a merge of `runs` runs have, and how many of the parts `threads` threads do at once,
/// so that they hold at most `room` chunks if they can. A part reads up to a chunk more of each run at either end.
fn merge_parts(room: usize, runs: usize, threads: usize) -> (usize, usize) {
    let most = MAX_PART_CHUNKS.max(runs);
    let least = MIN_PART_CHUNKS.max(runs);
    let chunks = (room / threads / 2).saturating_sub(runs).clamp(least, most);
    let at_once = (room / (2 * (chunks + runs))).clamp(1, threads);
    (chunks, at_once)
}

impl Merge {
    /// Merges `runs`, whose rows have the columns of `types` and take `row_bytes` bytes.
    fn new(runs: Vec<Run>, types: Vec<LogicalType>, orders: Vec<(usize, OrderModifiers)>, row_bytes: usize) -> Self {
        let memory = current();
        let room = parts_room(memory.limit(), row_bytes);
        let (chunks, at_once) = merge_parts(room, runs.len(), memory.threads().max(1));
        let mut keys: Vec<&Vec<u8>> = runs.iter().flat_map(|run| &run.keys).collect();
        keys.sort_unstable();
        let cuts = keys.into_iter().step_by(chunks).skip(1).cloned().collect();
        Self {
            runs,
            cuts,
            at_once,
            columns: types.len(),
            types,
            orders,
        }
    }

    pub fn parts(&self) -> usize {
        self.cuts.len() + 1
    }

    /// How many parts may be done at once.
    pub fn at_once(&self) -> usize {
        self.at_once
    }

    /// The rows of part `index`, in order.
    pub fn part(&self, index: usize) -> Result<Vec<DataChunk>> {
        let from = index.checked_sub(1).map(|cut| self.cuts[cut].as_slice());
        let to = self.cuts.get(index).map(Vec::as_slice);
        let mut chunks = Vec::new();
        for run in &self.runs {
            run.read(from, to, &self.orders, &mut chunks)?;
        }
        let sorted = SortedRows::new(chunks, &self.types, &self.orders, false)?;
        let mut chunks = sorted.gather(0..sorted.len());
        if self.columns < self.types.len() {
            for chunk in &mut chunks {
                *chunk = DataChunk::from_columns(chunk.columns()[..self.columns].to_vec(), chunk.len());
            }
        }
        Ok(chunks)
    }
}

/// Reads a merge on one thread, which has others do the parts, as many ahead as may be done at once.
#[derive(Debug, Default)]
struct MergeScan {
    next: usize,
    ready: std::vec::IntoIter<DataChunk>,
}

impl MergeScan {
    fn next_chunk(&mut self, merge: &Merge) -> Result<Option<DataChunk>> {
        loop {
            if let Some(chunk) = self.ready.next() {
                return Ok(Some(chunk));
            }
            let start = self.next;
            self.next = merge.parts().min(start + merge.at_once());
            if start == self.next {
                return Ok(None);
            }
            let parts = workers::parts(merge.at_once(), self.next - start, |part| merge.part(start + part))?;
            self.ready = parts.into_iter().flatten().collect::<Vec<_>>().into_iter();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::temporary::{QueryMemory, with_memory};
    use super::*;
    use crate::storage::buffer_pool::BufferPool;
    use pintaildb_common::sort_key::{NullOrder, OrderType};
    use pintaildb_common::value::Value;

    #[test]
    fn as_many_runs_are_merged_at_once_as_the_limit_has_room_for() {
        let files = usize::MAX;
        assert_eq!(merge_width(1_000_000_000, 170, files), MAX_MERGE_WIDTH);
        assert_eq!(merge_width(100_000_000, 170, files), 35);
        assert_eq!(merge_width(50_000_000, 170, files), MIN_MERGE_WIDTH);
        assert_eq!(merge_width(100_000_000, 2_000, files), MIN_MERGE_WIDTH);
        assert_eq!(merge_width(usize::MAX, 0, files), MAX_MERGE_WIDTH);
        // what a process may open by default on macOS, and hardly any
        assert_eq!(merge_width(1_000_000_000, 170, 256), 64);
        assert_eq!(merge_width(1_000_000_000, 170, 64), MIN_MERGE_WIDTH);
        // the files of those runs, too, are at most a quarter of what it may open
        assert_eq!(run_files(256, 64), 1);
        assert_eq!(run_files(1024, 64), 4);
        assert_eq!(run_files(64, MIN_MERGE_WIDTH), 1);
    }

    #[test]
    fn few_enough_runs_are_merged_for_threads_to_have_room() {
        // as many as may be, with room for the parts of all threads
        assert_eq!(threaded_width(10_000, 128, 16), 128);
        assert_eq!(threaded_width(1_500, 128, 16), 46);
        assert_eq!(merge_parts(1_500, 46, 8).1, 8);
        assert_eq!(threaded_width(1_500, 128, 4), 93);
        assert_eq!(threaded_width(1_500, 128, 1), 128);
        assert_eq!(threaded_width(10, 128, 16), MIN_MERGE_WIDTH);
        assert_eq!(threaded_width(10, 20, 16), 20);
        // those that are too many go into one, or as many as can
        assert_eq!(next_merge(47, 46), 2);
        assert_eq!(next_merge(60, 46), 15);
        assert_eq!(next_merge(161, 46), 46);
    }

    /// The size of the rows of a run is known although the limit had room for none of them, and no run keeps its file
    /// open.
    #[test]
    fn runs_without_memory_know_the_size_of_their_rows() {
        let directory = std::env::temp_dir().join(format!("pintail-sort-runs-{}", std::process::id()));
        let memory = QueryMemory::new(BufferPool::new(1000), Some(directory), None);
        with_memory(memory, || {
            let types = vec![LogicalType::VARCHAR];
            let rows = SortRows::new(types.clone(), vec![(0, OrderModifiers::ASC_NULLS_LAST)]);
            let text = Vector::constant(&Value::varchar("x".repeat(1000)));
            let chunk = DataChunk::from_columns(vec![text], STANDARD_VECTOR_SIZE);
            for _ in 0..2 * MIN_RUN_ROWS / STANDARD_VECTOR_SIZE {
                rows.sink(&chunk).unwrap();
            }
            let gathered = rows.gathered.lock();
            assert_eq!(gathered.runs.len(), 2);
            let mut files = gathered.runs.iter().flat_map(|run| &run.files);
            assert!(files.all(SpillFile::is_closed));
            assert!((2000..2200).contains(&gathered.row_bytes), "{}", gathered.row_bytes);
        });
    }

    /// Rows with equal keys come in the order of their pipelines and morsels, whichever way they were handed over, from
    /// memory and from runs.
    #[test]
    fn ties_of_rows_from_elsewhere_keep_their_place() {
        const CHUNKS: usize = 4 * MIN_RUN_ROWS / STANDARD_VECTOR_SIZE;
        for limit in [1 << 30, 1000] {
            let directory = std::env::temp_dir().join(format!("pintail-sort-ties-{limit}-{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(limit), Some(directory), None);
            with_memory(memory, || {
                let rows = SortRows::new(
                    vec![LogicalType::BIGINT, LogicalType::BIGINT],
                    vec![(0, OrderModifiers::ASC_NULLS_LAST)],
                );
                let chunk = |number: usize| {
                    let key = Vector::constant(&Value::bigint(7));
                    let mut place = Vector::new(LogicalType::BIGINT, STANDARD_VECTOR_SIZE);
                    for (row, place) in place.data_mut::<i64>().iter_mut().enumerate() {
                        *place = (number * STANDARD_VECTOR_SIZE + row) as i64;
                    }
                    DataChunk::from_columns(vec![key, place], STANDARD_VECTOR_SIZE)
                };
                // the later pipeline first, and its later morsel before the other
                for (pipeline, morsel) in [(2, 1), (2, 0), (1, 0)] {
                    let mut local = rows.rows_of(pipeline);
                    let first = ((pipeline - 1) * 2 + morsel) * CHUNKS;
                    for number in first..first + CHUNKS {
                        rows.sink_on_thread(&mut local, morsel, &chunk(number)).unwrap();
                    }
                    rows.add(local);
                }
                let mut local = rows.start_thread();
                for number in 4 * CHUNKS..5 * CHUNKS {
                    rows.sink_on_thread(&mut local, 0, &chunk(number)).unwrap();
                }
                rows.end_thread(local);
                rows.finish().unwrap();
                assert_eq!(rows.merged().is_some(), limit == 1000);
                let mut places = Vec::new();
                let mut take =
                    |chunk: DataChunk| places.extend_from_slice(&chunk.column(1).data::<i64>()[..chunk.len()]);
                match rows.sorted() {
                    Some(sorted) => sorted.gather(0..sorted.len()).into_iter().for_each(&mut take),
                    None => {
                        while let Some(chunk) = rows.next_merged().unwrap() {
                            take(chunk)
                        }
                    }
                }
                // pipeline 1 has one morsel
                let chunks = (0..CHUNKS).chain(2 * CHUNKS..5 * CHUNKS);
                let expected =
                    chunks.flat_map(|number| number * STANDARD_VECTOR_SIZE..(number + 1) * STANDARD_VECTOR_SIZE);
                assert!(expected.map(|place| place as i64).eq(places), "limit {limit}");
            });
        }
    }

    const MORSELS: usize = 60;
    const MORSEL_CHUNKS: usize = 10;

    /// The input of [`rows_on_threads`]: five keys, and the place of each row.
    fn chunk_of(morsel: usize, number: usize) -> DataChunk {
        let first = (morsel * MORSEL_CHUNKS + number) * STANDARD_VECTOR_SIZE;
        let mut key = Vector::new(LogicalType::BIGINT, STANDARD_VECTOR_SIZE);
        let mut place = Vector::new(LogicalType::BIGINT, STANDARD_VECTOR_SIZE);
        for row in 0..STANDARD_VECTOR_SIZE {
            key.data_mut::<i64>()[row] = ((first + row) * 7919 % 5) as i64;
            place.data_mut::<i64>()[row] = (first + row) as i64;
        }
        DataChunk::from_columns(vec![key, place], STANDARD_VECTOR_SIZE)
    }

    /// Gives a sort the morsels from `threads` threads, each to whoever is free, and calls `each` before each. The last
    /// thread takes one only, so that the others don't wait for it.
    fn rows_on_threads(threads: usize, each: impl Fn(&SortRows) + Sync) -> (SortRows, Result<Vec<()>>) {
        let types = vec![LogicalType::BIGINT, LogicalType::BIGINT];
        let rows = SortRows::new(types, vec![(0, OrderModifiers::ASC_NULLS_LAST)]);
        let next = AtomicUsize::new(0);
        let result = workers::parts(threads, threads, |thread| {
            let mut local = rows.rows_of(1);
            loop {
                let morsel = next.fetch_add(1, Ordering::Relaxed);
                if morsel >= MORSELS {
                    break;
                }
                each(&rows);
                for number in 0..MORSEL_CHUNKS {
                    rows.sink_on_thread(&mut local, morsel, &chunk_of(morsel, number))?;
                }
                if threads > 1 && thread + 1 == threads {
                    break;
                }
            }
            rows.add(local);
            Ok(())
        });
        (rows, result)
    }

    /// Whether the rows of [`rows_on_threads`] come out complete and in order.
    fn is_sorted_input(rows: &SortRows) -> bool {
        rows.finish().unwrap();
        let mut found = Vec::new();
        while let Some(chunk) = rows.next_merged().unwrap() {
            let (keys, places) = (chunk.column(0).data::<i64>(), chunk.column(1).data::<i64>());
            found.extend((0..chunk.len()).map(|row| (keys[row], places[row])));
        }
        let mut expected: Vec<(i64, i64)> = (0..MORSELS * MORSEL_CHUNKS * STANDARD_VECTOR_SIZE)
            .map(|place| ((place * 7919 % 5) as i64, place as i64))
            .collect();
        expected.sort_unstable();
        found == expected
    }

    /// A run is complete only when all threads have handed over what they wrote, however late they do.
    #[test]
    fn a_shared_run_has_the_parts_of_slow_threads() {
        for threads in [2, 16] {
            let directory = std::env::temp_dir().join(format!("pintail-sort-slow-{threads}-{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(1000), Some(directory), None);
            memory.set_threads(threads);
            with_memory(memory, || {
                let (rows, result) = rows_on_threads(threads, |rows| rows.shared.hand_over_late());
                result.unwrap();
                assert!(rows.shared.runs() > 0, "{threads} threads");
                assert!(is_sorted_input(&rows), "{threads} threads");
            });
        }
    }

    /// Rows with equal keys keep their place in runs that threads write together, too.
    #[test]
    fn threads_write_runs_together_once_there_are_many() {
        for (threads, limit) in [(1, 1000), (2, 1000), (4, 1 << 20), (16, 4 << 20), (16, 1000)] {
            let directory =
                std::env::temp_dir().join(format!("pintail-sort-shared-{threads}-{limit}-{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(limit), Some(directory), None);
            memory.set_threads(threads);
            with_memory(memory, || {
                let (rows, result) = rows_on_threads(threads, |_| ());
                result.unwrap();
                assert!(rows.shared.runs() > 0, "{threads} threads, limit {limit}");
                assert!(is_sorted_input(&rows), "{threads} threads, limit {limit}");
            });
        }
    }

    /// Forced spilling has small sorts write runs together, on one thread and on several.
    #[test]
    fn forced_spilling_writes_runs_together() {
        for threads in [1, 4] {
            let directory = std::env::temp_dir().join(format!("pintail-sort-forced-{threads}-{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(1 << 30), Some(directory), None);
            memory.set_threads(threads);
            memory.set_force_spill(true);
            with_memory(memory, || {
                let types = vec![LogicalType::BIGINT, LogicalType::BIGINT];
                let rows = SortRows::new(types, vec![(0, OrderModifiers::ASC_NULLS_LAST)]);
                for number in 0..12 {
                    rows.sink(&chunk_of(0, number)).unwrap();
                }
                assert!(rows.shared.runs() > 0, "{threads} threads");
                rows.finish().unwrap();
                let mut found = Vec::new();
                while let Some(chunk) = rows.next_merged().unwrap() {
                    found.extend_from_slice(&chunk.column(1).data::<i64>()[..chunk.len()]);
                }
                let mut expected: Vec<i64> = (0..12 * STANDARD_VECTOR_SIZE as i64).collect();
                expected.sort_by_key(|place| place * 7919 % 5);
                assert!(found == expected, "{threads} threads");
            });
        }
    }

    /// A query that is cancelled, or past its time, writes no run to its end, and no thread waits on.
    #[test]
    fn a_stopped_query_writes_no_more_shared_runs() {
        use crate::execution::interrupt::{InterruptHandle, InterruptState, with_state};
        for (threads, late) in [(1, false), (2, false), (16, false), (1, true), (16, true)] {
            let directory =
                std::env::temp_dir().join(format!("pintail-sort-stop-{threads}-{late}-{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(1000), Some(directory.clone()), None);
            memory.set_threads(threads);
            let handle = InterruptHandle::new();
            let state = InterruptState {
                deadline: late.then(std::time::Instant::now),
                handle: Some(handle.clone()),
                ..Default::default()
            };
            with_memory(memory, || {
                let (rows, result) = with_state(state, || {
                    rows_on_threads(threads, |rows| {
                        if rows.shared.runs() > 0 {
                            handle.interrupt();
                        }
                    })
                });
                let error = result.unwrap_err();
                assert_eq!(error.kind, pintaildb_common::ErrorKind::Interrupt, "{error}");
                assert!(rows.shared.failed(), "{threads} threads");
                assert_eq!(rows.shared.runs() == 0, late, "{threads} threads");
                drop(rows);
            });
            let left = std::fs::read_dir(&directory).map_or(0, |files| files.count());
            assert_eq!(left, 0, "{threads} threads");
        }
    }

    /// When a run that threads write together cannot be written to its end, all of them stop with that error, and the
    /// files are gone.
    #[test]
    fn a_shared_run_without_room_on_disk_ends_all_threads() {
        // room for the runs that threads write on their own, which are longer with fewer threads, and for some after them
        for (threads, room) in [(1, 35 << 20), (4, 24 << 20), (16, 24 << 20)] {
            let directory = std::env::temp_dir().join(format!("pintail-sort-full-{threads}-{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(1000), Some(directory.clone()), Some(room));
            memory.set_threads(threads);
            with_memory(memory, || {
                let (rows, result) = rows_on_threads(threads, |_| ());
                let error = result.unwrap_err().to_string();
                assert!(error.contains("max_temp_directory_size"), "{error}");
                assert!(rows.shared.failed(), "{threads} threads: {error}");
                drop(rows);
            });
            let left = std::fs::read_dir(&directory).map_or(0, |files| files.count());
            assert_eq!(left, 0, "{threads} threads");
        }
    }

    #[test]
    fn parts_are_as_large_as_there_is_room_for() {
        // plenty of room: a row group each, on all threads
        assert_eq!(merge_parts(10_000, 16, 8), (60, 8));
        // less: smaller parts, then fewer at once, which stay larger than what is read of the parts beside them
        assert_eq!(merge_parts(500, 16, 8), (16, 7));
        assert_eq!(merge_parts(100, 16, 8), (16, 1));
        assert_eq!(merge_parts(0, 0, 1), (MIN_PART_CHUNKS, 1));
        assert_eq!(merge_parts(100, 128, 8), (128, 1));
        assert_eq!(merge_parts(usize::MAX, 2, 1), (60, 1));
    }

    /// The rows of all runs come in order from the parts, whichever is done when, and one after another: those a sort
    /// in memory gives, with ties as they came in, also where all keys are equal.
    #[test]
    fn parts_of_a_merge_have_the_rows_of_a_sort_in_memory() {
        const MORSELS: usize = 130;
        let directory = std::env::temp_dir().join(format!("pintail-sort-parts-{}", std::process::id()));
        let types = vec![LogicalType::INTEGER, LogicalType::VARCHAR, LogicalType::BIGINT];
        let morsel = |morsel: usize| {
            let mut chunk = DataChunk::with_capacity(&types, STANDARD_VECTOR_SIZE);
            // not all chunks are full
            let count = STANDARD_VECTOR_SIZE - morsel % 5 * 100;
            for row in 0..count {
                let number = morsel * STANDARD_VECTOR_SIZE + row;
                let mixed = number * 7919 % 10_007;
                let key = if mixed.is_multiple_of(50) {
                    Value::null(LogicalType::INTEGER)
                } else {
                    Value::integer((mixed % 300) as i32)
                };
                chunk.columns_mut()[0].set_value(row, &key).unwrap();
                chunk.columns_mut()[1]
                    .set_value(row, &Value::varchar(format!("a text of some length {}", mixed % 999)))
                    .unwrap();
                chunk.columns_mut()[2]
                    .set_value(row, &Value::bigint(number as i64))
                    .unwrap();
            }
            chunk.set_len(count);
            chunk
        };
        let input: Vec<DataChunk> = (0..MORSELS).map(morsel).collect();
        let rows_of = |chunks: &[DataChunk]| -> Vec<i64> {
            let numbers = |chunk: &DataChunk| chunk.column(2).data::<i64>()[..chunk.len()].to_vec();
            chunks.iter().flat_map(numbers).collect()
        };
        let up = OrderModifiers::ASC_NULLS_LAST;
        let down = OrderModifiers::new(OrderType::Descending, NullOrder::NullsFirst);
        // the last has the same key for all rows
        for (orders, encrypt) in [
            (vec![(0, down)], false),
            (vec![(1, up), (0, up)], true),
            (vec![(1, down), (2, down)], false),
            (vec![], false),
        ] {
            let memory = QueryMemory::new(BufferPool::new(1000), Some(directory.clone()), None);
            memory.set_threads(8);
            memory.set_encrypt_files(encrypt);
            with_memory(memory, || {
                let expected = SortedRows::new(input.clone(), &types, &orders, false).unwrap();
                let expected = rows_of(&expected.gather(0..expected.len()));
                let rows = SortRows::new(types.clone(), orders.clone());
                let mut threads: Vec<LocalRows> = (0..3).map(|_| rows.start_thread()).collect();
                for (index, chunk) in input.iter().enumerate() {
                    rows.sink_on_thread(&mut threads[index * 7 % 3], index, chunk).unwrap();
                }
                threads.into_iter().for_each(|local| rows.end_thread(local));
                // more than are merged at once
                assert!(rows.gathered.lock().runs.len() > MIN_MERGE_WIDTH);
                rows.finish().unwrap();
                let merge = rows.merged().unwrap();
                assert!(merge.parts() > 1);
                let mut parts: Vec<Vec<i64>> = vec![Vec::new(); merge.parts()];
                for index in (0..merge.parts()).rev() {
                    let chunks = merge.part(index).unwrap();
                    assert!(chunks.iter().all(|chunk| chunk.column_count() == types.len()));
                    parts[index] = rows_of(&chunks);
                    let most = (MIN_PART_CHUNKS.max(merge.runs.len()) + merge.runs.len()) * STANDARD_VECTOR_SIZE;
                    assert!((1..=most).contains(&parts[index].len()), "{}", parts[index].len());
                }
                assert!(parts.concat() == expected, "{orders:?}");
                let mut chunks = Vec::new();
                while let Some(chunk) = rows.next_merged().unwrap() {
                    chunks.push(chunk);
                }
                assert!(rows_of(&chunks) == expected, "{orders:?}, on one thread");
            });
        }
    }
}
