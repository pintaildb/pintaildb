// Ported from cpp-baseline/src/common/sort/{sort,sorted_run_merger}.cpp @ rust-port-baseline
//
//! The rows of an ORDER BY. Each thread gathers its own ([`LocalRows`]), as long as [`OperatorMemory`] gives them
//! room; when it does not, the thread sorts those it has into a run that goes to a temporary file. At the end the rows
//! in memory are sorted, on all threads, and gathered as they are asked for; if there are runs they are merged with
//! them. Ties keep the order the rows came in: the order of their morsels, which the rows of a run have with them as a
//! column after their own. What sorting them will take counts with them as they come. If there are too many runs to merge
//! at once, they are merged into fewer first.

use super::physical::check_buffered_rows;
use super::temporary::{Buffered, OperatorMemory, SpillFile, SpillReader, current, estimated_bytes};
use super::workers;
use crate::storage::file_limits::file_descriptor_limit;
use crate::storage::log_writer::can_serialize;
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{OrderModifiers, PARALLEL_SORT_ROWS, SortedRows, create_sort_keys};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The threads' runs together have at least this many rows, however little memory there is, so that there are not
/// too many of them.
const MIN_RUN_ROWS: usize = 16 * STANDARD_VECTOR_SIZE;

/// How many runs are merged at once, at most and at least. Each has a chunk and its keys in memory: more than
/// [`MIN_MERGE_WIDTH`] only as far as they take [`MERGE_SHARE`] of the memory limit.
const MAX_MERGE_WIDTH: usize = 128;
const MIN_MERGE_WIDTH: usize = 32;
const MERGE_SHARE: usize = 8;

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
    runs: Vec<SpillFile>,
    /// what a row of the runs takes, with its key, in the run where that is the most
    row_bytes: usize,
    /// the pipelines that gave rows so far, and the threads at work on the last
    pipelines: usize,
    threads: usize,
    /// the rows of the pipeline that runs on one thread
    serial: Option<LocalRows>,
    /// the merge of the runs, once the input is done
    merge: Option<Merge>,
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

    /// Sorts the rows of `local` into a run of their own.
    fn spill(&self, local: &mut LocalRows) -> Result<()> {
        let batches = std::mem::take(&mut local.batches);
        let last = batches.last().expect("there are rows to spill");
        let (position, first_row) = (last.position, last.first_row + last.rows.len());
        let mut run = current().spill_file(MemoryTag::OrderBy)?;
        let sorted = self.sorted_run(batches, false)?;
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
        let row_bytes = std::mem::take(&mut local.bytes).div_ceil(local.count.max(1));
        {
            let mut gathered = self.gathered.lock();
            gathered.runs.push(run);
            gathered.row_bytes = gathered.row_bytes.max(row_bytes);
        }
        // the rest of the morsel comes after what went to the run
        local.batches.push(Batch {
            position,
            first_row,
            rows: ColumnDataCollection::new(self.types.clone()),
        });
        local.count = 0;
        local.ahead = 0;
        self.memory.release(std::mem::take(&mut local.reserved));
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
        let merge = self.merge(runs, rows)?;
        self.gathered.lock().merge = Some(merge);
        self.memory.finish();
        Ok(())
    }

    fn merge(&self, mut files: Vec<SpillFile>, rows: SortedRun) -> Result<Merge> {
        let memory = current();
        let orders = self.run_orders();
        let open_files = file_descriptor_limit().map_or(usize::MAX, |limit| limit as usize);
        let width = merge_width(memory.limit(), self.gathered.lock().row_bytes, open_files);
        // only the files of the merge at hand are open
        let open = |files: Vec<SpillFile>| -> Result<Vec<RunInput>> {
            files
                .into_iter()
                .map(|run| Ok(RunInput::File(run.into_reader()?)))
                .collect()
        };
        // the earlier runs into one, until few enough are left
        while files.len() > width {
            let rest = files.split_off(width);
            let mut merge = Merge::new(open(files)?, self.run_types(), &orders)?;
            let mut merged = memory.spill_file(MemoryTag::OrderBy)?;
            while let Some(chunk) = merge.next_chunk()? {
                merged.write(&chunk)?;
            }
            merged.park()?;
            files = rest;
            files.push(merged);
        }
        let mut runs = open(files)?;
        runs.push(RunInput::Memory {
            rows,
            next: 0,
            ready: Vec::new().into_iter(),
        });
        Merge::new(runs, self.types.clone(), &orders)
    }

    /// The sorted rows, if they all fit in memory: else they come from [`Self::next_merged`].
    pub fn sorted(&self) -> Option<Arc<SortedRows>> {
        self.sorted.lock().clone()
    }

    /// The next chunk of the rows of a sort that spilled.
    pub fn next_merged(&self) -> Result<Option<DataChunk>> {
        match &mut self.gathered.lock().merge {
            Some(merge) => merge.next_chunk(),
            None => Ok(None),
        }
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
    fn gather(&self, range: std::ops::Range<usize>) -> Vec<DataChunk> {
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
}

/// Where the rows of a run come from.
#[derive(Debug)]
enum RunInput {
    File(SpillReader),
    Memory {
        rows: SortedRun,
        next: usize,
        ready: std::vec::IntoIter<DataChunk>,
    },
}

impl RunInput {
    fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        match self {
            Self::File(reader) => reader.next_chunk(),
            Self::Memory { rows, next, ready } => {
                if let Some(chunk) = ready.next() {
                    return Ok(Some(chunk));
                }
                let end = rows.rows.len().min(*next + MORSEL_ROWS);
                *ready = rows.gather(*next..end).into_iter();
                *next = end;
                Ok(ready.next())
            }
        }
    }
}

/// A run being merged: its current chunk, the sort keys of its rows, and the next row.
#[derive(Debug)]
struct Source {
    input: RunInput,
    chunk: DataChunk,
    keys: Vec<Vec<u8>>,
    row: usize,
}

/// `SortedRunMerger`: merges runs of rows sorted by the same keys.
#[derive(Debug)]
struct Merge {
    sources: Vec<Source>,
    /// the key of each source's next row, smallest first, then the earliest source
    heap: BinaryHeap<Reverse<(Vec<u8>, usize)>>,
    types: Vec<LogicalType>,
    orders: Vec<(usize, OrderModifiers)>,
}

impl Merge {
    /// Merges `inputs`, whose rows have the columns of `types` and maybe more, into rows of `types`.
    fn new(inputs: Vec<RunInput>, types: Vec<LogicalType>, orders: &[(usize, OrderModifiers)]) -> Result<Self> {
        let mut merge = Self {
            sources: Vec::with_capacity(inputs.len()),
            heap: BinaryHeap::new(),
            types,
            orders: orders.to_vec(),
        };
        for input in inputs {
            let index = merge.sources.len();
            merge.sources.push(Source {
                input,
                chunk: DataChunk::new(&[]),
                keys: Vec::new(),
                row: 0,
            });
            merge.advance(index)?;
        }
        Ok(merge)
    }

    /// Puts the next row of source `index` on the heap, reading its next chunk when it needs to.
    fn advance(&mut self, index: usize) -> Result<()> {
        let source = &mut self.sources[index];
        while source.row >= source.keys.len() {
            let Some(chunk) = source.input.next_chunk()? else {
                return Ok(());
            };
            let columns: Vec<(&Vector, OrderModifiers)> =
                self.orders.iter().map(|(i, m)| (chunk.column(*i), *m)).collect();
            source.keys = create_sort_keys(&columns, chunk.len())?;
            source.chunk = chunk;
            source.row = 0;
        }
        let key = std::mem::take(&mut source.keys[source.row]);
        self.heap.push(Reverse((key, index)));
        Ok(())
    }

    fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        let mut out = DataChunk::with_capacity(&self.types, STANDARD_VECTOR_SIZE);
        let mut count = 0;
        while count < STANDARD_VECTOR_SIZE {
            let Some(Reverse((_, index))) = self.heap.pop() else {
                break;
            };
            let source = &mut self.sources[index];
            let sel = SelectionVector::from_vec(vec![source.row as u32]);
            for (target, column) in out.columns_mut().iter_mut().zip(source.chunk.columns()) {
                target.copy_from(column, &sel, 1, count, StringCopy::Deep);
            }
            source.row += 1;
            count += 1;
            self.advance(index)?;
        }
        if count == 0 {
            return Ok(None);
        }
        out.set_len(count);
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::super::temporary::{QueryMemory, with_memory};
    use super::*;
    use crate::storage::buffer_pool::BufferPool;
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
            assert!(gathered.runs.iter().all(SpillFile::is_closed));
            assert!((2000..2200).contains(&gathered.row_bytes), "{}", gathered.row_bytes);
        });
    }
}
