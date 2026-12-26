//! Groups on many threads whose states take their rows in the order of the input, with the result of one thread: the
//! rows go to partitions by the hash of their group, and each partition takes its rows one thread at a time, in order.
//! Threads split the rows of their morsels, and any thread adds those of a partition once every morsel before is there.

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::{LogicalType, PhysicalType};
use pintaildb_common::vector::{ChunkRows, DataChunk};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};

use super::morsel_order::MorselOrder;
use super::ordered_digests::{FILE_SHARE, Room, Waiting};
use super::temporary::{self, SpillFile};

/// How many rows of a morsel are split at once: about those of a row group, so that a partition gets whole chunks.
const SPLIT_ROWS: usize = 60 * STANDARD_VECTOR_SIZE;

/// What a value of a nested column is taken to be, in bytes.
const NESTED_BYTES: usize = 64;

/// What the partitions do with rows.
pub(super) trait Partitions: Sync {
    type State: Send;

    /// The partition of each row of `chunk`.
    fn partitions_of(&self, chunk: &DataChunk) -> Result<Vec<u8>>;

    /// Adds `chunk`, all of `partition`, to its state.
    fn add(&self, partition: usize, state: &mut Self::State, chunk: &DataChunk) -> Result<()>;
}

/// The rows of a morsel: those in the file, then those split, then the others.
#[derive(Debug)]
pub(super) struct Morsel {
    file: Option<SpillFile>,
    /// by partition, in order
    split: Vec<Vec<DataChunk>>,
    chunks: Vec<DataChunk>,
    /// the partition of each row of `chunks`
    partitions: Vec<u8>,
    room: Room,
}

/// Rows of a partition that wait to be added.
#[derive(Debug)]
struct Rows {
    chunks: Vec<DataChunk>,
    /// that of the morsel they are of
    _room: Arc<Room>,
}

#[derive(Debug)]
struct Partition<S> {
    waiting: Mutex<VecDeque<Rows>>,
    /// locked by the thread that adds rows; `waiting` may be taken meanwhile, not the other way around
    state: Mutex<S>,
}

#[derive(Debug, Default)]
struct Order {
    morsels: MorselOrder<Morsel>,
    /// whether the partitions have the groups, or will have those of the rows to come
    started: bool,
    /// the rows of a pipeline on one thread that are not split yet
    serial: Option<Morsel>,
}

#[derive(Debug)]
pub(super) struct OrderedPartitions<S> {
    /// taken before the locks of partitions
    order: Mutex<Order>,
    partitions: Vec<Partition<S>>,
    /// what the rows that wait take
    waiting: Arc<Waiting>,
}

impl<S: Default> OrderedPartitions<S> {
    pub fn new(count: usize) -> Self {
        assert!(count <= 1 << u8::BITS, "the number of a partition is a byte");
        let partition = |_| Partition {
            waiting: Mutex::default(),
            state: Mutex::default(),
        };
        Self {
            order: Mutex::default(),
            partitions: (0..count).map(partition).collect(),
            waiting: Arc::default(),
        }
    }

    pub fn is_started(&self) -> bool {
        self.order.lock().started
    }

    /// Starts with what `states` gives of the rows before, by partition, unless it has started.
    pub fn start(&self, states: impl FnOnce() -> Result<Vec<S>>) -> Result<()> {
        let mut order = self.order.lock();
        if !order.started {
            for (partition, state) in self.partitions.iter().zip(states()?) {
                *partition.state.lock() = state;
            }
            order.started = true;
        }
        Ok(())
    }

    /// A thread starts on a pipeline, after [`Self::start`].
    pub fn start_thread(&self, partitions: &impl Partitions<State = S>) -> Result<()> {
        let mut order = self.order.lock();
        self.release_serial(&mut order, partitions)?;
        order.morsels.start_thread();
        Ok(())
    }

    /// What a thread collects the rows of a morsel in.
    pub fn collect(&self) -> Morsel {
        Morsel {
            file: None,
            split: Vec::new(),
            chunks: Vec::new(),
            partitions: Vec::new(),
            room: Room::new(&self.waiting),
        }
    }

    /// Whether so many rows wait that threads should take no more for now.
    pub fn is_behind(&self) -> bool {
        self.waiting.is_behind()
    }

    /// All threads that [`Self::is_behind`] stopped are back, and go on.
    pub fn resume(&self) {
        self.waiting.resume();
    }

    /// Takes the rows of the morsel `batch`, all of them, and adds what is there to be added.
    pub fn done(&self, batch: usize, mut morsel: Morsel, partitions: &impl Partitions<State = S>) -> Result<()> {
        morsel.split(self.partitions.len());
        {
            let mut order = self.order.lock();
            for morsel in order.morsels.done(batch, morsel) {
                self.release(morsel, partitions)?;
            }
        }
        self.work(partitions)
    }

    /// A thread is done with a pipeline, every morsel of it given to [`Self::done`].
    pub fn end_thread(&self, partitions: &impl Partitions<State = S>) -> Result<()> {
        let mut order = self.order.lock();
        order.morsels.end_thread();
        if order.morsels.has_threads() {
            return Ok(());
        }
        for morsel in order.morsels.rest() {
            self.release(morsel, partitions)?;
        }
        self.work(partitions)
    }

    /// Takes rows of a pipeline on one thread, after [`Self::start`].
    pub fn add_serial(&self, chunk: &DataChunk, partitions: &impl Partitions<State = S>) -> Result<()> {
        let mut order = self.order.lock();
        let morsel = order.serial.get_or_insert_with(|| self.collect());
        morsel.add(chunk, partitions, self.partitions.len())?;
        match morsel.is_whole() {
            true => self.release_serial(&mut order, partitions),
            false => Ok(()),
        }
    }

    fn release_serial(&self, order: &mut Order, partitions: &impl Partitions<State = S>) -> Result<()> {
        let Some(mut morsel) = order.serial.take() else {
            return Ok(());
        };
        morsel.split(self.partitions.len());
        self.release(morsel, partitions)?;
        self.work(partitions)
    }

    /// The states by partition, once all rows are in them. It has not started then.
    pub fn finish(&self, partitions: &impl Partitions<State = S>) -> Result<Vec<S>> {
        let mut order = self.order.lock();
        self.release_serial(&mut order, partitions)?;
        *order = Order::default();
        let state = |partition: &Partition<S>| std::mem::take(&mut *partition.state.lock());
        Ok(self.partitions.iter().map(state).collect())
    }

    /// Gives the partitions the rows of the morsel that is next.
    fn release(&self, morsel: Morsel, partitions: &impl Partitions<State = S>) -> Result<()> {
        let room = Arc::new(morsel.room);
        if let Some(file) = morsel.file {
            let mut reader = file.into_reader()?;
            let mut read = self.collect();
            while let Some(chunk) = reader.next_chunk()? {
                read.push(&chunk, partitions)?;
                if read.is_whole() {
                    super::interrupt::check()?;
                    read.split(self.partitions.len());
                    self.push(std::mem::take(&mut read.split), &room);
                    // so that no more than this of the file is in memory
                    self.work(partitions)?;
                }
            }
            read.split(self.partitions.len());
            self.push(read.split, &room);
        }
        self.push(morsel.split, &room);
        Ok(())
    }

    fn push(&self, split: Vec<Vec<DataChunk>>, room: &Arc<Room>) {
        for (partition, chunks) in self.partitions.iter().zip(split) {
            if !chunks.is_empty() {
                let rows = Rows {
                    chunks,
                    _room: Arc::clone(room),
                };
                partition.waiting.lock().push_back(rows);
            }
        }
    }

    /// Adds rows until none wait but for a partition another thread is at. That thread looks again after it let go of the
    /// partition, so the last of them leaves nothing.
    fn work(&self, partitions: &impl Partitions<State = S>) -> Result<()> {
        loop {
            let mut worked = false;
            for (index, partition) in self.partitions.iter().enumerate() {
                while !partition.waiting.lock().is_empty() {
                    let Some(mut state) = partition.state.try_lock() else {
                        break;
                    };
                    // (the lock is let go of before the rows are added)
                    let next = || partition.waiting.lock().pop_front();
                    while let Some(rows) = next() {
                        for chunk in &rows.chunks {
                            partitions.add(index, &mut state, chunk)?;
                        }
                        worked = true;
                    }
                }
            }
            if !worked {
                return Ok(());
            }
        }
    }
}

impl Morsel {
    /// Takes the rows of `chunk`, in memory or, where that is too much, in a file.
    pub fn add(&mut self, chunk: &DataChunk, partitions: &impl Partitions, count: usize) -> Result<()> {
        let bytes = row_bytes(chunk);
        self.push(chunk, partitions)?;
        let memory = temporary::current();
        let much = self.is_whole() && self.room.all_waiting() + bytes > memory.limit() / FILE_SHARE;
        if (much && memory.can_spill()) || !self.room.try_grow(bytes) {
            if !memory.can_spill() {
                return self.room.set(self.room.bytes() + bytes);
            }
            self.split(count);
            if self.file.is_none() {
                self.file = Some(memory.spill_file(MemoryTag::HashTable)?);
            }
            if let Some(file) = &mut self.file {
                // (a partition's rows stay in order, which is all that counts)
                for chunk in std::mem::take(&mut self.split).iter().flatten() {
                    file.write(chunk)?;
                }
            }
            return self.room.set(0);
        }
        if self.is_whole() {
            self.split(count);
        }
        Ok(())
    }

    fn push(&mut self, chunk: &DataChunk, partitions: &impl Partitions) -> Result<()> {
        self.partitions.extend(partitions.partitions_of(chunk)?);
        if chunk.len() <= STANDARD_VECTOR_SIZE {
            self.chunks.push(chunk.clone());
            return Ok(());
        }
        for from in (0..chunk.len()).step_by(STANDARD_VECTOR_SIZE) {
            let rows = STANDARD_VECTOR_SIZE.min(chunk.len() - from);
            self.chunks.push(chunk.range(from, rows));
        }
        Ok(())
    }

    /// Whether there are enough rows to split.
    fn is_whole(&self) -> bool {
        self.partitions.len() >= SPLIT_ROWS
    }

    /// Splits the rows that are not yet, into `count` partitions.
    fn split(&mut self, count: usize) {
        if self.partitions.is_empty() {
            self.chunks.clear();
            return;
        }
        let mut rows = vec![0; count];
        for &partition in &self.partitions {
            rows[usize::from(partition)] += 1;
        }
        let mut ids: Vec<Vec<u32>> = rows.into_iter().map(Vec::with_capacity).collect();
        let mut partitions = self.partitions.iter();
        for (index, chunk) in self.chunks.iter().enumerate() {
            for (row, &partition) in partitions.by_ref().take(chunk.len()).enumerate() {
                ids[usize::from(partition)].push(ChunkRows::id(index, row));
            }
        }
        let types: Vec<LogicalType> = self.chunks[0].types().to_vec();
        let rows = ChunkRows::new(std::mem::take(&mut self.chunks), &types, false);
        self.split.resize_with(count, Vec::new);
        for (split, ids) in self.split.iter_mut().zip(ids).filter(|(_, ids)| !ids.is_empty()) {
            split.extend(rows.gather(&ids));
        }
        self.partitions.clear();
    }
}

/// About what the rows of `chunk` take.
fn row_bytes(chunk: &DataChunk) -> usize {
    let bytes = chunk.columns().iter().map(|column| {
        let width = match column.physical_type() {
            PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => NESTED_BYTES,
            physical => physical.size().max(1),
        };
        width * chunk.len() + crate::function::aggregates::text_bytes(column, None, chunk.len())
    });
    bytes.sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::temporary::QueryMemory;
    use pintaildb_common::vector::Vector;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Each partition keeps its rows, which are their own partition's number and their place.
    struct Kept;

    impl Partitions for Kept {
        type State = Vec<i64>;

        fn partitions_of(&self, chunk: &DataChunk) -> Result<Vec<u8>> {
            let values = &chunk.column(0).data::<i64>()[..chunk.len()];
            Ok(values.iter().map(|value| (value * value % 7) as u8).collect())
        }

        fn add(&self, partition: usize, state: &mut Vec<i64>, chunk: &DataChunk) -> Result<()> {
            assert!(
                self.partitions_of(chunk)?
                    .iter()
                    .all(|&of| usize::from(of) == partition)
            );
            state.extend_from_slice(&chunk.column(0).data::<i64>()[..chunk.len()]);
            Ok(())
        }
    }

    fn chunks(values: std::ops::Range<i64>) -> impl Iterator<Item = DataChunk> {
        let step = STANDARD_VECTOR_SIZE as i64 - 100;
        (values.start..values.end).step_by(step as usize).map(move |from| {
            let rows = step.min(values.end - from) as usize;
            let mut column = Vector::new(LogicalType::BIGINT, rows);
            for (at, value) in column.data_mut::<i64>()[..rows].iter_mut().enumerate() {
                *value = from + at as i64;
            }
            DataChunk::from_columns(vec![column], rows)
        })
    }

    /// The rows of the partitions of `0..`, in pipelines of morsels of some sizes, on `threads` threads, with rows on one
    /// thread before, between and after; and whether any went to a file.
    fn split(threads: usize) -> (Vec<Vec<i64>>, i64, bool) {
        let sizes = [0, 5, 2048, 300_000, 1, 0, 122_880, 40_000];
        let all = OrderedPartitions::<Vec<i64>>::new(7);
        let memory = temporary::current();
        let wrote = AtomicUsize::new(0);
        let mut from = 1000;
        let start = (0..7).map(|p| (0..from).filter(|value| value * value % 7 == p).collect());
        all.start(|| Ok(start.collect())).unwrap();
        for _ in 0..2 {
            for chunk in chunks(from..from + 150_000) {
                all.add_serial(&chunk, &Kept).unwrap();
            }
            from += 150_000;
            let morsels: Vec<_> = sizes
                .iter()
                .cycle()
                .take(20)
                .map(|size| {
                    from += size;
                    from - size..from
                })
                .collect();
            let (next, started) = (AtomicUsize::new(0), std::sync::Barrier::new(threads));
            let thread = || {
                all.start_thread(&Kept).unwrap();
                started.wait();
                loop {
                    let batch = next.fetch_add(1, Ordering::Relaxed);
                    let Some(values) = morsels.get(batch) else {
                        break;
                    };
                    let mut morsel = all.collect();
                    for chunk in chunks(values.clone()) {
                        morsel.add(&chunk, &Kept, 7).unwrap();
                    }
                    wrote.fetch_add(usize::from(morsel.file.is_some()), Ordering::Relaxed);
                    all.done(batch, morsel, &Kept).unwrap();
                }
                all.end_thread(&Kept).unwrap();
            };
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| temporary::with_memory(Arc::clone(&memory), thread));
                }
            });
        }
        all.add_serial(&chunks(from..from + 3).next().unwrap(), &Kept).unwrap();
        let states = all.finish(&Kept).unwrap();
        assert!(!all.is_started() && !all.is_behind());
        assert_eq!(all.waiting.bytes(), 0);
        (states, from + 3, wrote.into_inner() > 0)
    }

    fn check(threads: usize) -> bool {
        let (states, rows, wrote) = split(threads);
        for (partition, state) in states.iter().enumerate() {
            let expected = (0..rows).filter(|value| value * value % 7 == partition as i64);
            assert!(
                state.iter().copied().eq(expected),
                "partition {partition} of {threads} threads"
            );
        }
        wrote
    }

    #[test]
    fn partitions_take_their_rows_in_order() {
        for threads in [1, 3, 8] {
            check(threads);
        }
        let directory = std::env::temp_dir().join(format!("ordered_partitions_{}", std::process::id()));
        let pool = crate::storage::buffer_pool::BufferPool::new(6 << 20);
        let memory = QueryMemory::new(pool, Some(directory.clone()), None);
        temporary::with_memory(Arc::clone(&memory), || assert!(check(3), "no rows in files"));
        assert_eq!(memory.pool().used_by(MemoryTag::HashTable), 0);
        let _ = std::fs::remove_dir_all(directory);
    }
}
