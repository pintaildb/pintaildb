//! The rows of an operator that gathers its input (a UNION, a window) from all threads, in the order one thread would
//! have given them: each thread keeps the rows of a morsel together, and the morsels are put in order once their
//! pipeline is done. The chunks stay as they are, so that nothing is copied but the rows of small morsels.

use super::external_sort::LocalRows as SortedLocal;
use super::physical::{LocalSinkState, SharedSourceState, check_buffered_rows};
use super::row_spill::{RowSpill, SpilledRows, WRITTEN_ROWS};
use super::sort_spill::{SortSpill, SortedInput};
use super::temporary::{Buffered, OperatorMemory, current, estimated_bytes, step_ahead};
use crate::planner::expression::BoundExpr;
use crate::storage::log_writer::can_serialize;
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::OrderModifiers;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Morsels with fewer rows than this go together into chunks, so that what reads them gets no small ones.
const SMALL_MORSEL: usize = STANDARD_VECTOR_SIZE / 2;

/// Fewer chunks than this are not worth the threads.
const PARALLEL_CHUNKS: usize = 8;

/// Rows that follow each other in the input.
#[derive(Debug)]
struct Batch {
    /// of the first, see [`place_of`]
    place: u128,
    rows: ColumnDataCollection,
}

/// Where the rows of morsel `batch` start in the input. A stage is what comes before all of the next: the pipelines of one
/// input on threads, or rows from one thread after them. Stage 0 has the rows that were in order before any were spilled.
fn place_of(stage: usize, batch: usize) -> u128 {
    (stage as u128) << 104 | (batch as u128) << 40
}

/// The stage and the morsel of a row at `place`.
fn morsel_of(place: u128) -> (usize, usize) {
    ((place >> 104) as usize, (place >> 40) as u64 as usize)
}

/// What decides where rows go once they are more than there is room for.
#[derive(Debug, Clone)]
pub enum SpillBy {
    /// the operator works on them by partition, those of these columns: they go to files with whole partitions
    Partitions(Vec<BoundExpr>),
    /// it reads them in this order: a sort takes them
    Order(Vec<(BoundExpr, OrderModifiers)>),
}

/// Where the rows of an operator that spills go.
#[derive(Debug)]
enum Spill {
    Files(RowSpill),
    Sort(Box<SortSpill>),
}

/// Where the rows are once the input is done.
#[derive(Debug)]
pub enum Finished {
    /// [`OrderedRows::chunks`] has them
    InMemory,
    Files(Vec<SpilledRows>),
    Sorted(Arc<SortedInput>),
}

/// What a thread gathered.
#[derive(Debug, Default)]
struct LocalRows {
    stage: usize,
    batches: Vec<Batch>,
    /// the morsel of the last rows, and the place of the next one of it
    last: Option<(usize, u128)>,
    /// what it took of the memory limit, and how much of that is for the rows it takes next
    reserved: usize,
    ahead: usize,
    /// the bytes of its rows since the operator spills
    unwritten: usize,
    /// its rows of a stage that go to a sort
    sorting: Option<(usize, SortedLocal)>,
}

impl LocalRows {
    fn push(&mut self, types: &[LogicalType], batch: usize, chunk: &DataChunk) {
        let place = match self.last {
            Some((last, next)) if last == batch => next,
            _ => place_of(self.stage, batch),
        };
        if self.batches.is_empty() || self.last.is_none_or(|(last, _)| last != batch) {
            self.batches.push(Batch {
                place,
                rows: ColumnDataCollection::new(types.to_vec()),
            });
        }
        self.batches.last_mut().expect("just pushed").rows.append_dense(chunk);
        self.last = Some((batch, place + chunk.len() as u128));
    }
}

#[derive(Debug)]
struct Gathered {
    chunks: Vec<DataChunk>,
    /// the rows after those of `chunks`: of one thread, or of small morsels
    tail: ColumnDataCollection,
    /// the rows of the threads, until their pipeline is done
    batches: Vec<Batch>,
    /// where the input is, and whether threads gather
    stage: usize,
    threads: bool,
    /// what the rows here took of the memory limit, where they can spill
    reserved: usize,
    /// the rows of a pipeline that runs on one thread, once the operator spills
    serial: LocalRows,
}

impl Gathered {
    fn end_tail(&mut self) {
        if !self.tail.is_empty() {
            self.chunks.extend(self.tail.chunks().cloned());
            self.tail.reset();
        }
    }

    fn take_batches(&mut self) {
        let mut batches = std::mem::take(&mut self.batches);
        batches.sort_by_key(|batch| batch.place);
        for Batch { rows, .. } in batches {
            if rows.len() < SMALL_MORSEL {
                rows.chunks().for_each(|chunk| self.tail.append_dense(chunk));
            } else {
                self.end_tail();
                self.chunks.extend(rows.chunks().cloned());
            }
        }
    }

    /// The rows of the threads so far come before those that follow.
    fn end_threads(&mut self) {
        if self.threads {
            self.threads = false;
            self.stage += 1;
        }
    }
}

#[derive(Debug)]
pub struct OrderedRows {
    types: Vec<LogicalType>,
    /// what the rows take of the memory limit, where they count for it but can't be spilled
    buffered: Buffered,
    /// what the operator holds for each row while it works on them, besides the row and a copy of it; `None` if it only
    /// keeps the rows, which then may not be too many
    work: Option<usize>,
    count: AtomicUsize,
    gathered: Mutex<Gathered>,
    /// the rows once the input is done
    finished: Mutex<Arc<Vec<DataChunk>>>,
    /// where the rows go past the operator's part of the memory limit, if they can
    spill_by: Option<SpillBy>,
    /// what they may hold of the limit until then, among the operators that run at once
    memory: OperatorMemory,
    spilling: AtomicBool,
    spill: Mutex<Option<Arc<Spill>>>,
}

impl OrderedRows {
    /// Rows that count for the memory limit, and may not be too many.
    pub fn new(types: Vec<LogicalType>) -> Self {
        Self {
            work: None,
            ..Self::for_work(types, MemoryTag::ColumnData, 0, None)
        }
    }

    /// Rows, however many there are, of an operator that works on all of them at once, or as `spill_by` says. They count for the memory limit as `tag` as they come, each with a copy of it and
    /// `work` bytes: what the operator will hold in the end.
    pub fn for_work(types: Vec<LogicalType>, tag: MemoryTag, work: usize, spill_by: Option<SpillBy>) -> Self {
        Self {
            buffered: Buffered::new(tag),
            work: Some(work),
            count: AtomicUsize::new(0),
            gathered: Mutex::new(Gathered {
                chunks: Vec::new(),
                tail: ColumnDataCollection::new(types.clone()),
                batches: Vec::new(),
                stage: 1,
                threads: false,
                reserved: 0,
                serial: LocalRows::default(),
            }),
            finished: Mutex::default(),
            spill_by: spill_by.filter(|by| {
                let keys: Vec<LogicalType> = match by {
                    SpillBy::Partitions(_) => Vec::new(),
                    SpillBy::Order(orders) => orders.iter().map(|(key, _)| key.return_type.clone()).collect(),
                };
                can_serialize(&types) && can_serialize(&keys)
            }),
            memory: OperatorMemory::new(tag),
            spilling: AtomicBool::new(false),
            spill: Mutex::default(),
            types,
        }
    }

    fn is_spilling(&self) -> bool {
        self.spilling.load(Ordering::Acquire)
    }

    /// Counts the rows of `chunk` before they are kept, with some ahead for the next ones of `local`. False if there is no
    /// room for them and they should go to files.
    fn count(&self, chunk: &DataChunk, local: &mut LocalRows) -> Result<bool> {
        let Some(work) = self.work else {
            self.buffered.add_chunk(chunk);
            let rows = self.count.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
            return check_buffered_rows(&self.types, rows).map(|()| true);
        };
        let bytes = 2 * estimated_bytes(chunk) + chunk.len() * work;
        if bytes <= local.ahead {
            local.ahead -= bytes;
            return Ok(true);
        }
        let more = bytes - local.ahead;
        let memory = current();
        if self.spill_by.is_none() || !memory.can_spill() {
            local.ahead = self.buffered.add_ahead(more);
            return Ok(true);
        }
        let Some(taken) = self.memory.try_grow_ahead(more, step_ahead(memory.limit())) else {
            return Ok(false);
        };
        local.reserved += taken;
        local.ahead = taken - more;
        Ok(true)
    }

    /// What `local` counted ahead goes back.
    fn give_back(&self, local: &mut LocalRows) {
        let ahead = std::mem::take(&mut local.ahead);
        if local.reserved > 0 {
            local.reserved -= ahead;
            self.memory.release(ahead);
        } else {
            self.buffered.give_back(ahead);
        }
    }

    /// From now on, rows go to files: first those that are here already.
    fn start_spilling(&self) -> Result<()> {
        let mut gathered = self.gathered.lock();
        if self.is_spilling() {
            return Ok(());
        }
        let memory = current();
        let spill = match self.spill_by.clone().expect("only rows that can be written spill") {
            SpillBy::Partitions(partitions) => Spill::Files(RowSpill::new(
                &self.types,
                partitions,
                self.memory.tag(),
                memory.limit(),
                memory.forces_spill(),
            )),
            SpillBy::Order(orders) => Spill::Sort(Box::new(SortSpill::new(&self.types, orders))),
        };
        let spill = Arc::clone(self.spill.lock().insert(Arc::new(spill)));
        let mut chunks = std::mem::take(&mut gathered.chunks);
        chunks.extend(gathered.tail.chunks().cloned());
        gathered.tail.reset();
        let batches = std::mem::take(&mut gathered.batches);
        let mut reserved = std::mem::take(&mut gathered.reserved);
        reserved += std::mem::take(&mut gathered.serial.reserved);
        gathered.serial.ahead = 0;
        self.spilling.store(true, Ordering::Release);
        drop(gathered);
        let mut place = 0;
        let in_order = chunks.into_iter().map(|chunk| {
            let first = place;
            place += chunk.len() as u128;
            (first, chunk)
        });
        match &*spill {
            Spill::Files(files) => {
                files.write(in_order)?;
                files.write(placed(batches))?;
                self.memory.release(reserved);
            }
            Spill::Sort(sort) => {
                // the sort needs the room now: with less, it writes many small runs, which take long to merge
                self.memory.take_no_more();
                let mut sorting = None;
                let rows = in_order.chain(placed(batches)).collect();
                self.sort(sort, &mut sorting, rows, reserved)?;
                sort.end(sorting);
            }
        }
        Ok(())
    }

    /// Hands `rows`, each chunk with the place of its first, to `sort`, which counts them itself: what they took of the
    /// memory limit here, `reserved`, goes back bit by bit.
    fn sort(
        &self,
        sort: &SortSpill,
        sorting: &mut Option<(usize, SortedLocal)>,
        rows: Vec<(u128, DataChunk)>,
        mut reserved: usize,
    ) -> Result<()> {
        let mut left = rows.len();
        for (place, chunk) in rows {
            let part = reserved / left;
            self.memory.release(part);
            reserved -= part;
            left -= 1;
            let (stage, morsel) = morsel_of(place);
            sort.sink(sorting, stage, morsel, &chunk)?;
        }
        self.memory.release(reserved);
        Ok(())
    }

    /// The rows of `local` go to files.
    fn write(&self, local: &mut LocalRows) -> Result<()> {
        let spill = self.spill.lock().clone().expect("the operator spills");
        let batches = placed(std::mem::take(&mut local.batches));
        let reserved = std::mem::take(&mut local.reserved);
        match &*spill {
            Spill::Files(files) => {
                files.write(batches)?;
                self.memory.release(reserved);
            }
            Spill::Sort(sort) => self.sort(sort, &mut local.sorting, batches.collect(), reserved)?,
        }
        local.ahead = 0;
        local.unwritten = 0;
        Ok(())
    }

    /// Adds the rows of `chunk` to `local`, whose rows go to files now and then once the operator spills.
    fn keep(&self, local: &mut LocalRows, batch: usize, chunk: &DataChunk) -> Result<()> {
        if self.is_spilling() && matches!(self.spill_by, Some(SpillBy::Order(_))) {
            if !local.batches.is_empty() || local.reserved > 0 {
                self.write(local)?;
            }
            let spill = self.spill.lock().clone();
            let Some(Spill::Sort(sort)) = spill.as_deref() else {
                unreachable!("rows in an order go to a sort");
            };
            return sort.sink(&mut local.sorting, local.stage, batch, chunk);
        }
        local.push(&self.types, batch, chunk);
        if !self.is_spilling() {
            return Ok(());
        }
        local.unwritten += estimated_bytes(chunk);
        let rows: usize = local.batches.iter().map(|batch| batch.rows.len()).sum();
        let enough = local.unwritten >= unwritten_at_most() || rows >= WRITTEN_ROWS;
        // what it had in memory when the operator began to spill goes at once
        if enough || local.reserved > 0 {
            self.write(local)?;
        }
        Ok(())
    }

    /// The next rows of a pipeline that runs on one thread.
    pub fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let mut serial = std::mem::take(&mut self.gathered.lock().serial);
        if !self.is_spilling() && !self.count(chunk, &mut serial)? {
            self.gathered.lock().serial = std::mem::take(&mut serial);
            self.start_spilling()?;
            serial = std::mem::take(&mut self.gathered.lock().serial);
        }
        let mut gathered = self.gathered.lock();
        // the rows a join matched nothing with come after those its probe gave on threads
        gathered.end_threads();
        if serial.stage != gathered.stage {
            serial.stage = gathered.stage;
            serial.last = None;
        }
        if self.is_spilling() {
            drop(gathered);
            self.keep(&mut serial, 0, chunk)?;
            self.gathered.lock().serial = serial;
            return Ok(());
        }
        if !gathered.batches.is_empty() {
            gathered.take_batches();
        }
        gathered.tail.append_dense(chunk);
        gathered.serial = serial;
        Ok(())
    }

    pub fn start_thread(&self) -> LocalSinkState {
        let mut gathered = self.gathered.lock();
        if !gathered.threads {
            gathered.threads = true;
            gathered.stage += 1;
        }
        Box::new(LocalRows {
            stage: gathered.stage,
            ..LocalRows::default()
        })
    }

    /// Rows of morsel `batch`, on the thread of `local`.
    pub fn sink_on_thread(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        let local: &mut LocalRows = local.downcast_mut().expect("local rows");
        if !self.is_spilling() && !self.count(chunk, local)? {
            self.start_spilling()?;
        }
        self.keep(local, batch, chunk)
    }

    pub fn end_thread(&self, local: LocalSinkState) -> Result<()> {
        let mut local = *local.downcast::<LocalRows>().expect("local rows");
        let mut gathered = self.gathered.lock();
        if self.is_spilling() {
            drop(gathered);
            self.write(&mut local)?;
            self.end_sorting(&mut local);
            return Ok(());
        }
        self.give_back(&mut local);
        gathered.batches.extend(local.batches);
        gathered.reserved += local.reserved;
        Ok(())
    }

    /// The rows that `local` handed to a sort are complete.
    fn end_sorting(&self, local: &mut LocalRows) {
        if let Some(Spill::Sort(sort)) = self.spill.lock().as_deref() {
            sort.end(local.sorting.take());
        }
    }

    /// The pipelines of one input are done: those of the next count their morsels from the start again.
    pub fn end_input(&self) {
        let mut gathered = self.gathered.lock();
        gathered.take_batches();
        gathered.end_threads();
    }

    /// The input is done: its rows can be read, from where this says.
    pub fn finish(&self) -> Result<Finished> {
        let mut gathered = self.gathered.lock();
        let mut serial = std::mem::take(&mut gathered.serial);
        if self.is_spilling() {
            drop(gathered);
            self.write(&mut serial)?;
            self.end_sorting(&mut serial);
            self.spilling.store(false, Ordering::Release);
            self.memory.finish();
            let spill = self.spill.lock().take().expect("the operator spills");
            let spill = Arc::into_inner(spill).expect("no thread writes any more");
            return match spill {
                Spill::Files(files) => files.finish().map(Finished::Files),
                Spill::Sort(sort) => sort.finish().map(|rows| Finished::Sorted(Arc::new(rows))),
            };
        }
        self.give_back(&mut serial);
        gathered.take_batches();
        gathered.end_tail();
        gathered.reserved = 0;
        *self.finished.lock() = Arc::new(std::mem::take(&mut gathered.chunks));
        Ok(Finished::InMemory)
    }

    /// The rows, once the input is done.
    pub fn chunks(&self) -> Arc<Vec<DataChunk>> {
        self.finished.lock().clone()
    }

    /// The work on the `count` rows is done: a copy of each and `bytes` for each are left, which count until the
    /// operator goes.
    pub fn end_work(&self, count: usize, bytes: usize) {
        *self.finished.lock() = Arc::default();
        let held = self.buffered.bytes() + self.memory.held();
        let copies = held.saturating_sub(count * self.work.unwrap_or(0)) / 2;
        // the results can't be spilled any more
        self.memory.finish();
        self.buffered.set(copies + count * bytes);
    }

    /// The chunks, a morsel each, where there are enough of them.
    pub fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        let chunks = self.chunks();
        let count = chunks.len();
        (count >= PARALLEL_CHUNKS).then(|| (Box::new(chunks) as SharedSourceState, count))
    }

    pub fn parallel_chunk(state: &SharedSourceState, index: usize) -> Option<DataChunk> {
        let chunks: &Arc<Vec<DataChunk>> = state.downcast_ref().expect("chunks of ordered rows");
        chunks.get(index).cloned()
    }
}

/// The bytes of rows that a thread gathers before it writes them: all threads together a small part of the limit.
fn unwritten_at_most() -> usize {
    let memory = current();
    (memory.limit() / 16 / memory.threads().max(1)).clamp(1 << 18, 1 << 22)
}

/// The chunks of `batches` with the place of the first row of each.
fn placed(batches: Vec<Batch>) -> impl Iterator<Item = (u128, DataChunk)> {
    batches.into_iter().flat_map(|Batch { mut place, rows }| {
        let chunks: Vec<DataChunk> = rows.chunks().cloned().collect();
        chunks.into_iter().map(move |chunk| {
            let first = place;
            place += chunk.len() as u128;
            (first, chunk)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::temporary::{QueryMemory, with_memory};
    use super::*;
    use crate::planner::expression::BoundExprKind;
    use crate::storage::buffer_pool::BufferPool;
    use pintaildb_common::value::Value;
    use pintaildb_common::vector::Vector;

    fn chunk(from: usize, count: usize) -> DataChunk {
        let mut column = Vector::new(LogicalType::BIGINT, count);
        for (row, slot) in column.data_mut::<i64>().iter_mut().enumerate() {
            *slot = (from + row) as i64;
        }
        DataChunk::from_columns(vec![column], count)
    }

    /// With a small limit and many threads, the rows count before they are kept, not much more than them does, and
    /// exactly them once the threads are done.
    #[test]
    fn rows_count_before_threads_keep_them() {
        let limit = 4 << 20;
        with_memory(QueryMemory::new(BufferPool::new(limit), None, None), || {
            let rows = OrderedRows::for_work(vec![LogicalType::BIGINT], MemoryTag::Window, 24, None);
            let mut locals: Vec<_> = (0..16).map(|_| rows.start_thread()).collect();
            let mut exact = 0;
            for batch in 0..200 {
                let chunk = chunk(batch * 2048, 2048);
                exact += 2 * estimated_bytes(&chunk) + 2048 * 24;
                rows.sink_on_thread(&mut locals[batch % 16], batch, &chunk).unwrap();
                let counted = rows.buffered.bytes();
                assert!((exact..=exact + limit / 4).contains(&counted), "{counted}, not {exact}");
            }
            locals.into_iter().for_each(|local| rows.end_thread(local).unwrap());
            assert_eq!(rows.buffered.bytes(), exact);
        });
    }

    /// Morsels of any size, taken by threads in any order, then rows of one thread, then another input.
    #[test]
    fn rows_come_in_the_order_of_their_morsels() {
        let rows = OrderedRows::new(vec![LogicalType::BIGINT]);
        let sizes = [3, 2000, 10, 0, 2048, 1, 700, 1024, 1500, 5];
        let starts: Vec<usize> = (0..sizes.len()).map(|at| sizes[..at].iter().sum()).collect();
        let mut locals = [rows.start_thread(), rows.start_thread(), rows.start_thread()];
        for batch in 0..sizes.len() {
            if sizes[batch] > 0 {
                let local = &mut locals[batch * 7 % 3];
                rows.sink_on_thread(local, batch, &chunk(starts[batch], sizes[batch]))
                    .unwrap();
            }
        }
        for local in locals.into_iter().rev() {
            rows.end_thread(local).unwrap();
        }
        let mut next: usize = sizes.iter().sum();
        rows.sink(&chunk(next, 100)).unwrap();
        next += 100;
        rows.end_input();
        let mut local = rows.start_thread();
        rows.sink_on_thread(&mut local, 0, &chunk(next, 1200)).unwrap();
        next += 1200;
        rows.end_thread(local).unwrap();
        assert!(matches!(rows.finish().unwrap(), Finished::InMemory));
        let mut expected = 0;
        for chunk in rows.chunks().iter() {
            for row in 0..chunk.len() {
                assert_eq!(chunk.get_value(0, row), Value::bigint(expected));
                expected += 1;
            }
        }
        assert_eq!(expected as usize, next);
    }

    /// Rows that threads and one thread give, more than there is room for: each file has whole partitions, its rows in the
    /// order of the input, also after it was split again, and nothing stays counted.
    #[test]
    fn rows_past_the_limit_come_back_by_partition_in_order() {
        let directory = std::env::temp_dir().join(format!("pintail-row-spill-{}", std::process::id()));
        let memory = QueryMemory::new(BufferPool::new(1 << 20), Some(directory.clone()), None);
        with_memory(memory.clone(), || {
            // the partition of a row, and where it comes in the input
            let types = vec![LogicalType::BIGINT; 2];
            let by_first = || {
                let row = BoundExpr::new(BoundExprKind::Reference(0), LogicalType::BIGINT);
                vec![row]
            };
            let rows = OrderedRows::for_work(
                types.clone(),
                MemoryTag::Window,
                24,
                Some(SpillBy::Partitions(by_first())),
            );
            // each number is there several times, so that a partition has rows of all inputs
            let numbers = |from: usize, count: usize| {
                let column = |value: &dyn Fn(usize) -> usize| {
                    let mut column = Vector::new(LogicalType::BIGINT, count);
                    for (row, slot) in column.data_mut::<i64>().iter_mut().take(count).enumerate() {
                        *slot = value(from + row) as i64;
                    }
                    column
                };
                DataChunk::from_columns(vec![column(&|row| row % 1000), column(&|row| row)], count)
            };
            let mut next = 0;
            for _ in 0..2 {
                let mut locals: Vec<_> = (0..4).map(|_| rows.start_thread()).collect();
                for batch in 0..60 {
                    let chunk = numbers(next, 1500);
                    rows.sink_on_thread(&mut locals[batch * 7 % 4], batch, &chunk).unwrap();
                    next += 1500;
                }
                locals.into_iter().for_each(|local| rows.end_thread(local).unwrap());
                rows.sink(&numbers(next, 500)).unwrap();
                next += 500;
            }
            let Finished::Files(files) = rows.finish().unwrap() else {
                panic!("there is no room for the rows");
            };
            assert_eq!(files.len(), 16, "the fewest, with so small a limit");
            assert_eq!(files.iter().map(SpilledRows::len).sum::<usize>(), next);
            let mut found = std::collections::HashSet::new();
            for (at, file) in files.into_iter().enumerate() {
                let parts = match at % 2 {
                    0 => vec![file],
                    _ => file.split(&types, &by_first(), MemoryTag::Window).unwrap(),
                };
                for part in parts {
                    let count = part.len();
                    let chunks = part.read(1 + at % 5).unwrap();
                    assert_eq!(chunks.iter().map(DataChunk::len).sum::<usize>(), count);
                    let values = |column: usize| -> Vec<i64> {
                        let of = |chunk: &DataChunk| chunk.column(column).data::<i64>()[..chunk.len()].to_vec();
                        chunks.iter().flat_map(of).collect()
                    };
                    assert!(values(1).is_sorted(), "the order of the input");
                    let mut here = values(0);
                    here.sort_unstable();
                    here.dedup();
                    assert_eq!(count, here.len() * next / 1000);
                    assert!(
                        here.iter().all(|value| found.insert(*value)),
                        "a partition in two files"
                    );
                }
            }
            assert_eq!(found.len(), 1000);
        });
        assert_eq!(memory.pool().used_memory(), 0);
        assert!(std::fs::read_dir(&directory).map_or(true, |mut files| files.next().is_none()));
        drop(memory);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
