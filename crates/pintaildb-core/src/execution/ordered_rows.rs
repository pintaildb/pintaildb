//! The rows of an operator that gathers its input (a UNION, a window) from all threads, in the order one thread would
//! have given them: each thread keeps the rows of a morsel together, and the morsels are put in order once their
//! pipeline is done. The chunks stay as they are, so that nothing is copied but the rows of small morsels.

use super::physical::{LocalSinkState, SharedSourceState, check_buffered_rows};
use super::temporary::{Buffered, estimated_bytes};
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Morsels with fewer rows than this go together into chunks, so that what reads them gets no small ones.
const SMALL_MORSEL: usize = STANDARD_VECTOR_SIZE / 2;

/// Fewer chunks than this are not worth the threads.
const PARALLEL_CHUNKS: usize = 8;

/// Rows by morsel.
type Batches = Vec<(usize, ColumnDataCollection)>;

/// What a thread gathered.
#[derive(Default)]
struct LocalRows {
    batches: Batches,
    /// the bytes that count already, for the rows it takes next
    ahead: usize,
}

#[derive(Debug)]
struct Gathered {
    chunks: Vec<DataChunk>,
    /// the rows after those of `chunks`: of one thread, or of small morsels
    tail: ColumnDataCollection,
    /// the rows of the threads, until their pipeline is done
    batches: Batches,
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
        batches.sort_by_key(|(batch, _)| *batch);
        for (_, rows) in batches {
            if rows.len() < SMALL_MORSEL {
                rows.chunks().for_each(|chunk| self.tail.append_dense(chunk));
            } else {
                self.end_tail();
                self.chunks.extend(rows.chunks().cloned());
            }
        }
    }
}

#[derive(Debug)]
pub struct OrderedRows {
    types: Vec<LogicalType>,
    /// what the rows take of the memory limit, where they count for it
    buffered: Buffered,
    /// what the operator holds for each row while it works on them, besides the row and a copy of it; `None` if it only
    /// keeps the rows, which then may not be too many
    work: Option<usize>,
    count: AtomicUsize,
    gathered: Mutex<Gathered>,
    /// the rows once the input is done
    finished: Mutex<Arc<Vec<DataChunk>>>,
}

impl OrderedRows {
    /// Rows that count for the memory limit, and may not be too many.
    pub fn new(types: Vec<LogicalType>) -> Self {
        Self {
            work: None,
            ..Self::for_work(types, MemoryTag::ColumnData, 0)
        }
    }

    /// Rows, however many there are, of an operator that works on all of them at once. They count for the memory limit as
    /// `tag` as they come, each with a copy of it and `work` bytes: what the operator will hold in the end.
    pub fn for_work(types: Vec<LogicalType>, tag: MemoryTag, work: usize) -> Self {
        Self {
            buffered: Buffered::new(tag),
            work: Some(work),
            count: AtomicUsize::new(0),
            gathered: Mutex::new(Gathered {
                chunks: Vec::new(),
                tail: ColumnDataCollection::new(types.clone()),
                batches: Vec::new(),
            }),
            finished: Mutex::default(),
            types,
        }
    }

    /// Counts the rows of `chunk` before they are kept. `ahead` is what a thread has counted already for its next rows,
    /// where the operator works on them.
    fn count(&self, chunk: &DataChunk, ahead: Option<&mut usize>) -> Result<()> {
        if let Some(work) = self.work {
            let bytes = 2 * estimated_bytes(chunk) + chunk.len() * work;
            match ahead {
                Some(ahead) if bytes <= *ahead => *ahead -= bytes,
                Some(ahead) => *ahead = self.buffered.add_ahead(bytes - *ahead),
                None => self.buffered.add(bytes),
            }
            return Ok(());
        }
        self.buffered.add_chunk(chunk);
        let rows = self.count.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
        check_buffered_rows(&self.types, rows)
    }

    /// The next rows of a pipeline that runs on one thread.
    pub fn sink(&self, chunk: &DataChunk) -> Result<()> {
        self.count(chunk, None)?;
        let mut gathered = self.gathered.lock();
        // the rows a join matched nothing with come after those its probe gave on threads
        if !gathered.batches.is_empty() {
            gathered.take_batches();
        }
        gathered.tail.append_dense(chunk);
        Ok(())
    }

    pub fn start_thread(&self) -> LocalSinkState {
        Box::new(LocalRows::default())
    }

    /// Rows of morsel `batch`, on the thread of `local`.
    pub fn sink_on_thread(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        let local: &mut LocalRows = local.downcast_mut().expect("local rows");
        self.count(chunk, Some(&mut local.ahead))?;
        let local = &mut local.batches;
        if local.last().is_none_or(|(last, _)| *last != batch) {
            local.push((batch, ColumnDataCollection::new(self.types.clone())));
        }
        local.last_mut().expect("just pushed").1.append_dense(chunk);
        Ok(())
    }

    pub fn end_thread(&self, local: LocalSinkState) {
        let local = *local.downcast::<LocalRows>().expect("local rows");
        self.buffered.give_back(local.ahead);
        self.gathered.lock().batches.extend(local.batches);
    }

    /// The pipelines of one input are done: those of the next count their morsels from the start again.
    pub fn end_input(&self) {
        self.gathered.lock().take_batches();
    }

    /// The input is done: its rows can be read.
    pub fn finish(&self) {
        let mut gathered = self.gathered.lock();
        gathered.take_batches();
        gathered.end_tail();
        *self.finished.lock() = Arc::new(std::mem::take(&mut gathered.chunks));
    }

    /// The rows, once the input is done.
    pub fn chunks(&self) -> Arc<Vec<DataChunk>> {
        self.finished.lock().clone()
    }

    /// The work on the `count` rows is done: a copy of each and `bytes` for each are left, which count until the
    /// operator goes.
    pub fn end_work(&self, count: usize, bytes: usize) {
        *self.finished.lock() = Arc::default();
        let copies = self.buffered.bytes().saturating_sub(count * self.work.unwrap_or(0)) / 2;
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

#[cfg(test)]
mod tests {
    use super::super::temporary::{QueryMemory, with_memory};
    use super::*;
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
            let rows = OrderedRows::for_work(vec![LogicalType::BIGINT], MemoryTag::Window, 24);
            let mut locals: Vec<_> = (0..16).map(|_| rows.start_thread()).collect();
            let mut exact = 0;
            for batch in 0..200 {
                let chunk = chunk(batch * 2048, 2048);
                exact += 2 * estimated_bytes(&chunk) + 2048 * 24;
                rows.sink_on_thread(&mut locals[batch % 16], batch, &chunk).unwrap();
                let counted = rows.buffered.bytes();
                assert!((exact..=exact + limit / 4).contains(&counted), "{counted}, not {exact}");
            }
            locals.into_iter().for_each(|local| rows.end_thread(local));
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
            rows.end_thread(local);
        }
        let mut next: usize = sizes.iter().sum();
        rows.sink(&chunk(next, 100)).unwrap();
        next += 100;
        rows.end_input();
        let mut local = rows.start_thread();
        rows.sink_on_thread(&mut local, 0, &chunk(next, 1200)).unwrap();
        next += 1200;
        rows.end_thread(local);
        rows.finish();
        let mut expected = 0;
        for chunk in rows.chunks().iter() {
            for row in 0..chunk.len() {
                assert_eq!(chunk.get_value(0, row), Value::bigint(expected));
                expected += 1;
            }
        }
        assert_eq!(expected as usize, next);
    }
}
