//! `approx_quantile` without groups on many threads, with the result of one: a digest takes its values in the order of
//! the input, a block of [`DIGEST_BLOCK`] at a time, which it sorts and folds in. Where the blocks start depends only on
//! how many values come before them. So threads collect the values of their morsels, any thread sorts the blocks once it
//! is known where they start, and one thread at a time folds sorted blocks, in order.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::Mutex;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};

use super::morsel_order::MorselOrder;
use super::temporary::{self, Held, QueryMemory, SpillFile};
use crate::function::holistic_states::{DigestInput, Folding, OpenDigest};
use crate::function::tdigest::{DIGEST_BLOCK, sort_block};

/// How many blocks a thread sorts or folds at once.
const RUN_BLOCKS: usize = DigestInput::PIECE / DIGEST_BLOCK;

/// From how many values on those of a morsel go to a file when they take too much memory; fewer do when there is none.
const FILE_VALUES: usize = 1 << 16;

/// Values that wait to be folded may take this part of the memory limit before those of morsels go to files.
pub(super) const FILE_SHARE: usize = 4;

/// Threads stop taking morsels while the values that wait take more than this part of the memory limit, or
/// [`PAUSE_BYTES`].
const PAUSE_SHARE: usize = 8;
const PAUSE_BYTES: usize = 32 << 20;

/// What the values of a morsel take of the memory limit, given back once they are folded.
#[derive(Debug)]
pub(super) struct Room {
    held: Held,
    waiting: Arc<Waiting>,
}

/// What the values take that wait to be folded.
#[derive(Debug, Default)]
pub(super) struct Waiting {
    bytes: AtomicUsize,
    /// whether threads stop until all of them have ([`Self::resume`])
    pausing: AtomicBool,
}

impl Waiting {
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Whether threads should take no more for now, as too much waits. Once one is told so, every thread is: a pipeline
    /// has those that stopped go on only when all others are back, which would be at its end if they did not stop too.
    pub fn is_behind(&self) -> bool {
        let limit = temporary::current().limit() / PAUSE_SHARE;
        if self.bytes() > limit.min(PAUSE_BYTES) {
            self.pausing.store(true, Ordering::Relaxed);
        }
        self.pausing.load(Ordering::Relaxed)
    }

    /// All threads stopped: they go on.
    pub fn resume(&self) {
        self.pausing.store(false, Ordering::Relaxed);
    }
}

impl Room {
    /// None yet, of all that is counted in `waiting`.
    pub fn new(waiting: &Arc<Waiting>) -> Self {
        Self {
            held: temporary::current().held(MemoryTag::HashTable),
            waiting: Arc::clone(waiting),
        }
    }

    pub fn bytes(&self) -> usize {
        self.held.bytes()
    }

    /// What all that is counted with it takes.
    pub fn all_waiting(&self) -> usize {
        self.waiting.bytes()
    }

    /// `bytes` more, if there is room for them.
    pub fn try_grow(&mut self, bytes: usize) -> bool {
        let taken = self.held.try_grow_beside_blocks(bytes);
        if taken {
            self.waiting.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        taken
    }

    /// `bytes` in all, or the out-of-memory error.
    pub fn set(&mut self, bytes: usize) -> Result<()> {
        let before = self.held.bytes();
        self.held.set(bytes, || temporary::block_error(bytes))?;
        self.waiting.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.waiting.bytes.fetch_sub(before, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.waiting.bytes.fetch_sub(self.held.bytes(), Ordering::Relaxed);
    }
}

/// The values of a morsel, in order: those in the file, then the others.
#[derive(Debug)]
pub(super) struct Collected {
    file: Option<SpillFile>,
    pieces: Vec<Vec<f64>>,
    room: Room,
}

/// Whole blocks of values that follow each other. The values stay where a thread collected them, but for those of a block
/// that is of two pieces.
#[derive(Debug)]
struct Run {
    /// the first block, if a part of it was left from the piece before
    joined: Vec<f64>,
    values: Vec<f64>,
    /// where the other blocks are in `values`
    blocks: Range<usize>,
    /// that of the morsel the last of them are of
    _room: Arc<Room>,
}

#[derive(Debug, Default)]
struct Order {
    morsels: MorselOrder<Collected>,
    /// the threads at work on a pipeline
    threads: usize,
    /// the fractions, from the first row on
    fractions: Option<Value>,
    /// the values after the last whole block
    tail: Vec<f64>,
    /// the runs made so far
    runs: usize,
    /// the values so far, also those of the state the digest goes on from
    count: u64,
}

#[derive(Debug, Default)]
struct Work {
    unsorted: VecDeque<(usize, Run)>,
    sorted: BTreeMap<usize, Run>,
    /// the run to fold next
    next: usize,
    /// what the runs before `next` were folded into; `None` while a thread folds one
    digest: Option<OpenDigest>,
}

/// The digest of one `approx_quantile` as threads make it.
#[derive(Debug, Default)]
pub(super) struct OrderedDigest {
    /// taken before `work`, never while `work` is locked
    order: Mutex<Order>,
    work: Mutex<Work>,
    /// what the values that wait take, also those of the other digests of the query's SELECT
    waiting: Arc<Waiting>,
}

impl OrderedDigest {
    /// `waiting` is that of all digests made together.
    pub fn new(waiting: Arc<Waiting>) -> Self {
        Self {
            waiting,
            ..Self::default()
        }
    }

    /// A thread starts on a pipeline. `state` gives the digest of the rows before the pipeline, if there were any.
    pub fn start_thread(&self, state: impl FnOnce() -> Option<Folding>) {
        let mut order = self.order.lock();
        if order.threads == 0 {
            *order = Order::default();
            let mut digest = OpenDigest::default();
            if let Some(state) = state() {
                (digest, order.tail, order.count, order.fractions) =
                    state.open_digest().expect("a digest of rows, not of other digests");
            }
            *self.work.lock() = Work {
                digest: Some(digest),
                ..Work::default()
            };
        }
        order.threads += 1;
        order.morsels.start_thread();
    }

    /// What a thread collects the values of a morsel in.
    pub fn collect(&self) -> Collected {
        Collected {
            file: None,
            pieces: Vec::new(),
            room: Room::new(&self.waiting),
        }
    }

    /// Whether so many values wait that threads should take no more for now.
    pub fn is_behind(&self) -> bool {
        self.waiting.is_behind()
    }

    /// All threads that [`Self::is_behind`] stopped are back, and go on.
    pub fn resume(&self) {
        self.waiting.resume();
    }

    /// Takes what a thread collected of the morsel `batch`, all of it, and sorts and folds what is there to be.
    pub fn done(&self, batch: usize, mut input: DigestInput, mut collected: Collected) -> Result<()> {
        collected.pieces = input.take_pieces();
        {
            let mut order = self.order.lock();
            if order.fractions.is_none() {
                order.fractions = input.fractions;
            }
            for morsel in order.morsels.done(batch, collected) {
                self.release(&mut order, morsel)?;
            }
        }
        self.work()
    }

    /// A thread is done with a pipeline, every morsel of it given to [`Self::done`]. The last one gets the digest of all
    /// rows so far, if there were any.
    pub fn end_thread(&self) -> Result<Option<Folding>> {
        let mut order = self.order.lock();
        order.morsels.end_thread();
        order.threads = order.threads.saturating_sub(1);
        if order.threads > 0 {
            return Ok(None);
        }
        for morsel in order.morsels.rest() {
            self.release(&mut order, morsel)?;
        }
        // (the other threads are done with their part of the work, as they left after it)
        self.work()?;
        let digest = self.work.lock().digest.take();
        let (Some(digest), Some(fractions)) = (digest, order.fractions.take()) else {
            return Ok(None);
        };
        let tail = std::mem::take(&mut order.tail);
        Ok(Some(digest.close(&tail, order.count, fractions)))
    }

    /// Cuts the values of the morsel that is next into blocks.
    fn release(&self, order: &mut Order, morsel: Collected) -> Result<()> {
        let room = Arc::new(morsel.room);
        if let Some(file) = morsel.file {
            let mut reader = file.into_reader()?;
            let mut read = Vec::with_capacity(RUN_BLOCKS * DIGEST_BLOCK + STANDARD_VECTOR_SIZE);
            while let Some(mut chunk) = reader.next_chunk()? {
                chunk.flatten();
                read.extend_from_slice(&chunk.column(0).data::<f64>()[..chunk.len()]);
                if read.len() >= RUN_BLOCKS * DIGEST_BLOCK {
                    super::interrupt::check()?;
                    let more = Vec::with_capacity(read.capacity());
                    self.cut(order, std::mem::replace(&mut read, more), &room);
                    // so that no more than some runs of the file are in memory
                    self.work()?;
                }
            }
            self.cut(order, read, &room);
        }
        for piece in morsel.pieces {
            self.cut(order, piece, &room);
        }
        Ok(())
    }

    /// Makes a run of `values` and those left before them.
    fn cut(&self, order: &mut Order, values: Vec<f64>, room: &Arc<Room>) {
        order.count += values.len() as u64;
        debug_assert!(order.tail.len() < DIGEST_BLOCK);
        let (mut joined, mut from) = (Vec::new(), 0);
        if !order.tail.is_empty() {
            from = (DIGEST_BLOCK - order.tail.len()).min(values.len());
            order.tail.extend_from_slice(&values[..from]);
            if order.tail.len() < DIGEST_BLOCK {
                return;
            }
            joined = std::mem::take(&mut order.tail);
        }
        let to = from + (values.len() - from) / DIGEST_BLOCK * DIGEST_BLOCK;
        order.tail.extend_from_slice(&values[to..]);
        if joined.is_empty() && from == to {
            return;
        }
        let run = Run {
            joined,
            values,
            blocks: from..to,
            _room: Arc::clone(room),
        };
        self.work.lock().unsorted.push_back((order.runs, run));
        order.runs += 1;
    }

    /// Sorts and folds runs until there is none left that no other thread works on. A thread that sorts a run looks
    /// again after it, and so does one that folds: the last of them leaves nothing.
    fn work(&self) -> Result<()> {
        let mut work = self.work.lock();
        loop {
            let next = work.next;
            if work.digest.is_some()
                && let Some(run) = work.sorted.remove(&next)
                && let Some(mut digest) = work.digest.take()
            {
                drop(work);
                for values in [&run.joined, &run.values[run.blocks.clone()]] {
                    values
                        .chunks_exact(DIGEST_BLOCK)
                        .for_each(|block| digest.fold_block(block));
                }
                drop(run);
                work = self.work.lock();
                work.digest = Some(digest);
                work.next += 1;
            } else if let Some((at, mut run)) = work.unsorted.pop_front() {
                drop(work);
                for values in [&mut run.joined, &mut run.values[run.blocks.clone()]] {
                    values.chunks_exact_mut(DIGEST_BLOCK).for_each(sort_block);
                }
                work = self.work.lock();
                work.sorted.insert(at, run);
            } else {
                return Ok(());
            }
        }
    }
}

impl Collected {
    /// Counts what `input`, the values of the morsel so far, takes; puts them in a file when that is too much.
    pub fn count(&mut self, input: &mut DigestInput) -> Result<()> {
        let bytes = input.bytes();
        let held = self.room.held.bytes();
        if bytes <= held {
            return Ok(());
        }
        let memory = temporary::current();
        let more = bytes - held;
        let many = input.count() >= FILE_VALUES && self.room.waiting.bytes() + more > memory.limit() / FILE_SHARE;
        if !(many && memory.can_spill()) && self.room.try_grow(more) {
            return Ok(());
        }
        if !memory.can_spill() {
            return self.room.set(bytes);
        }
        for piece in input.take_pieces() {
            self.write(&memory, &piece)?;
        }
        self.room.set(0)
    }

    fn write(&mut self, memory: &Arc<QueryMemory>, values: &[f64]) -> Result<()> {
        if self.file.is_none() {
            self.file = Some(memory.spill_file(MemoryTag::HashTable)?);
        }
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        for part in values.chunks(STANDARD_VECTOR_SIZE) {
            let mut column = Vector::new(LogicalType::DOUBLE, part.len());
            column.data_mut::<f64>()[..part.len()].copy_from_slice(part);
            file.write(&DataChunk::from_columns(vec![column], part.len()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The digest of `morsels` as `threads` threads make it.
    fn digest(morsels: &[Vec<f64>], threads: usize, before: Option<Folding>) -> (Vec<u8>, bool) {
        let digest = OrderedDigest::default();
        let next = AtomicUsize::new(0);
        let (before, wrote, result) = (Mutex::new(before), AtomicUsize::new(0), Mutex::new(None));
        let started = std::sync::Barrier::new(threads);
        let memory = temporary::current();
        let thread = || {
            digest.start_thread(|| before.lock().take());
            started.wait();
            loop {
                let batch = next.fetch_add(1, Ordering::Relaxed);
                let Some(morsel) = morsels.get(batch) else {
                    break;
                };
                let (mut input, mut collected) = (DigestInput::default(), digest.collect());
                for part in morsel.chunks(STANDARD_VECTOR_SIZE) {
                    input.fractions = Some(Value::float(0.5));
                    input.extend_from_slice(part);
                    collected.count(&mut input).unwrap();
                }
                wrote.fetch_add(usize::from(collected.file.is_some()), Ordering::Relaxed);
                digest.done(batch, input, collected).unwrap();
            }
            if let Some(folding) = digest.end_thread().unwrap() {
                assert!(result.lock().replace(folding).is_none());
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| temporary::with_memory(Arc::clone(&memory), thread));
            }
        });
        assert_eq!(digest.waiting.bytes(), 0);
        let state = result.into_inner().expect("the state of the last thread");
        (state.sketch_bytes().unwrap(), wrote.into_inner() > 0)
    }

    /// The values of a morsel take hardly more than they need, and lie in pieces that go one after another.
    #[test]
    fn collected_values_lie_in_pieces() {
        for (count, step) in [
            (0, 1),
            (3, 1),
            (5000, 7),
            (200_000, 2048),
            (DigestInput::PIECE, 100),
            (300_000, 150_001),
        ] {
            let values: Vec<f64> = (0..count).map(|at| at as f64).collect();
            let mut input = DigestInput::default();
            for part in values.chunks(step) {
                input.extend_from_slice(part);
                let (count, bytes) = (input.count(), input.bytes());
                let piece = DigestInput::PIECE * size_of::<f64>();
                assert!(bytes >= count * 8 && bytes <= 2 * count * 8, "{bytes} for {count}");
                assert!(bytes <= count * 8 + piece, "{bytes} for {count}");
            }
            assert_eq!(input.count(), count);
            let pieces = input.take_pieces();
            assert_eq!(input.bytes(), 0);
            let whole = pieces.len().saturating_sub(1);
            assert!(pieces[..whole].iter().all(|piece| piece.len() == DigestInput::PIECE));
            assert_eq!(pieces.concat(), values);
        }
    }

    /// What waits for one digest pauses the threads of all that are made together, until it is folded.
    #[test]
    fn digests_wait_within_one_limit() {
        let waiting = Arc::default();
        let [one, other] = [0; 2].map(|_| OrderedDigest::new(Arc::clone(&waiting)));
        let limit = PAUSE_BYTES.min(temporary::current().limit() / PAUSE_SHARE);
        let collect = |count: usize| {
            let mut input = DigestInput::default();
            input.extend_from_slice(&vec![1.5; count]);
            input.fractions = Some(Value::float(0.5));
            let mut collected = one.collect();
            collected.count(&mut input).unwrap();
            (input, collected)
        };
        one.start_thread(|| None);
        // the second morsel waits for the first
        let (input, collected) = collect(limit / size_of::<f64>() + DigestInput::PIECE);
        one.done(1, input, collected).unwrap();
        assert!(one.is_behind() && other.is_behind());
        let (input, collected) = collect(10);
        one.done(0, input, collected).unwrap();
        // every thread stops, also one that asks when nothing waits any more
        assert!(one.is_behind() && other.is_behind());
        one.resume();
        assert!(!one.is_behind() && !other.is_behind());
        assert!(one.end_thread().unwrap().is_some());
        assert_eq!(waiting.bytes(), 0);
    }

    #[test]
    fn threads_make_the_digest_of_one() {
        let value = |at: usize| ((at * 7919) % 100_003) as f64 / 7.0 - 5000.0;
        // morsels of many sizes, some without values
        let sizes = [0, 5, 800, 801, 802, 0, 40_000, 300_000, 1, 0, 2403, 200_000, 122_880, 3];
        let mut from = 0;
        let morsels: Vec<Vec<f64>> = (0..3)
            .flat_map(|_| sizes)
            .map(|size| {
                from += size;
                (from - size..from).map(value).collect()
            })
            .collect();
        let start = || {
            let mut start = Folding::digest(Arc::new(vec![None, Some(Value::float(0.5))]));
            (0..1000).for_each(|at| start.push_number(value(at) * 3.0));
            start
        };
        let mut one = Folding::digest(Arc::default());
        let mut later = start();
        for &value in morsels.iter().flatten() {
            one.push_number(value);
            later.push_number(value);
        }
        let (one, later) = (one.sketch_bytes().unwrap(), later.sketch_bytes().unwrap());
        for threads in [1, 3, 8] {
            assert_eq!(digest(&morsels, threads, None), (one.clone(), false));
            assert_eq!(digest(&morsels, threads, Some(start())), (later.clone(), false));
        }
        let directory = std::env::temp_dir().join(format!("ordered_digests_{}", std::process::id()));
        let pool = crate::storage::buffer_pool::BufferPool::new(8 << 20);
        let memory = QueryMemory::new(pool, Some(directory.clone()), None);
        temporary::with_memory(Arc::clone(&memory), || {
            assert_eq!(digest(&morsels, 3, None), (one, true));
        });
        assert_eq!(memory.pool().used_by(MemoryTag::HashTable), 0);
        let _ = std::fs::remove_dir_all(directory);
    }
}
