//! Runs that threads write together.
//!
//! A thread's own run is as long as its part of the memory limit, so that with many threads there are many short runs,
//! and most rows are written again to have few enough for the last merge. Once there are that many runs, a thread
//! that has no more room gives its sorted rows, a [`Piece`], to [`SharedRuns`]. The pieces of all threads become one
//! run, about as long as the whole limit: the threads merge it and write it in parts, each part on one thread, and go on
//! with their input when it is done and its rows are gone from memory.

use super::super::interrupt;
use super::super::temporary::{OperatorMemory, SpillFile, current};
use super::{ChunkPlace, SortedRun, StoredRun, key_of};
use parking_lot::{Condvar, Mutex};
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{OrderModifiers, SortedRows};
use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The files of a run, at most: threads write to different ones at once.
const MAX_FILES: usize = 4;

/// The chunks of a part of a run.
const PART_CHUNKS: usize = 8;

/// How long a thread waits for the pieces of others before it starts a run without them.
const WAIT: Duration = Duration::from_millis(20);

/// The sorted rows of a thread.
#[derive(Debug)]
struct Piece {
    rows: SortedRun,
    /// the key of the first row of each chunk
    keys: Vec<Vec<u8>>,
}

impl Piece {
    fn new(rows: SortedRun, orders: &[(usize, OrderModifiers)]) -> Result<Self> {
        let keys = (0..rows.rows.len())
            .step_by(STANDARD_VECTOR_SIZE)
            .map(|row| rows.key(row, orders))
            .collect::<Result<_>>()?;
        Ok(Self { rows, keys })
    }

    /// The first row with a key not below `key`.
    fn row_of(&self, key: &[u8], orders: &[(usize, OrderModifiers)]) -> Result<usize> {
        let chunk = self.keys.partition_point(|first| first.as_slice() < key);
        let mut from = chunk.saturating_sub(1) * STANDARD_VECTOR_SIZE;
        let mut to = self.rows.rows.len().min(chunk * STANDARD_VECTOR_SIZE);
        while from < to {
            let middle = from + (to - from) / 2;
            if self.rows.key(middle, orders)?.as_slice() < key {
                from = middle + 1;
            } else {
                to = middle;
            }
        }
        Ok(from)
    }
}

/// The key of the first row of a chunk of a run, and where the chunk is.
type Written = (Vec<u8>, ChunkPlace);

/// A run that threads are writing.
#[derive(Debug)]
struct Writing {
    pieces: Vec<Piece>,
    /// the keys that part `1` and those after it start with
    cuts: Vec<Vec<u8>>,
    files: Vec<Mutex<SpillFile>>,
}

#[derive(Debug, Default)]
struct State {
    /// pieces for the next run, and what they hold of the memory limit
    pieces: Vec<Piece>,
    bytes: usize,
    /// the run that is being written, and what its pieces hold
    writing: Option<Arc<Writing>>,
    writing_bytes: usize,
    /// its next part, how many threads are at one, and what they wrote, by part
    next: usize,
    busy: usize,
    written: Vec<Vec<Written>>,
    written_rows: usize,
    /// the runs that are complete
    done: usize,
    /// why a thread could not write its part: all others end with it too
    error: Option<Error>,
}

impl State {
    fn fail(&mut self, error: Error) {
        self.error.get_or_insert(error);
        // the files go when the last thread that writes to them is done
        self.writing = None;
        self.pieces.clear();
    }
}

/// See the [module](self).
#[derive(Debug, Default)]
pub(super) struct SharedRuns {
    state: Mutex<State>,
    /// there are more pieces, there is a run to write, or it is done
    changed: Condvar,
    /// see [`Self::hand_over_late`]
    #[cfg(test)]
    late: std::sync::atomic::AtomicBool,
}

/// A thread that writes a part. Dropped before [`Self::end`], as when it panics, it ends the others, too, rather than
/// have them wait for it.
struct Part<'a>(&'a SharedRuns);

impl Part<'_> {
    /// The thread is no longer busy with the part. It stores what it wrote before it lets go of `state`.
    fn end(self, state: &mut State) {
        state.busy -= 1;
        std::mem::forget(self);
    }
}

impl Drop for Part<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.busy -= 1;
        state.fail(Error::new(
            ErrorKind::Internal,
            "a thread ended while it wrote a sorted run",
        ));
        self.0.changed.notify_all();
    }
}

impl SharedRuns {
    /// Takes the sorted `rows`, which hold `bytes` of `memory`, and has the thread help with runs until there is room
    /// again. Gives `done` each run it completes, whose rows have the columns of `types` in the order of `orders`. A run
    /// has up to `files` files.
    pub(super) fn add(
        &self,
        rows: SortedRun,
        bytes: usize,
        memory: &OperatorMemory,
        (types, orders): (&[LogicalType], &[(usize, OrderModifiers)]),
        files: usize,
        done: impl Fn(StoredRun),
    ) -> Result<()> {
        let piece = Piece::new(rows, orders)?;
        let mut state = self.state.lock();
        state.pieces.push(piece);
        state.bytes += bytes;
        self.changed.notify_all();
        let (before, begun) = (state.done, Instant::now());
        loop {
            if let Some(error) = &state.error {
                return Err(error.clone());
            }
            // the others end, too, and nobody writes the run to its end
            if let Err(error) = interrupt::check() {
                state.fail(error);
                self.changed.notify_all();
                continue;
            }
            if let Some(writing) = state.writing.clone() {
                if state.next > writing.cuts.len() {
                    // others are at the last parts
                    drop(writing);
                    self.changed.wait_for(&mut state, WAIT);
                    continue;
                }
                let index = state.next;
                state.next += 1;
                state.busy += 1;
                drop(state);
                let part = Part(self);
                let written = writing.write(index, types, orders);
                drop(writing);
                #[cfg(test)]
                self.wait_if_late();
                // what it wrote is stored under the same lock: once no thread is busy, the run is complete
                state = self.state.lock();
                part.end(&mut state);
                let failed = state.error.is_some();
                match written {
                    Ok((written, rows)) if !failed => {
                        state.written[index] = written;
                        state.written_rows += rows;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        state.fail(error);
                        self.changed.notify_all();
                    }
                }
                let parts = state.writing.as_ref().map(|writing| writing.cuts.len() + 1);
                if state.busy == 0 && Some(state.next) == parts {
                    let result = Self::complete(&mut state, orders).map(&done);
                    match result {
                        Ok(()) => memory.release(std::mem::take(&mut state.writing_bytes)),
                        Err(error) => state.fail(error),
                    }
                    self.changed.notify_all();
                }
                continue;
            }
            if state.done > before || state.pieces.is_empty() {
                return Ok(());
            }
            // the other threads come with theirs soon, unless they are done or slow
            if 2 * state.bytes >= memory.held() || begun.elapsed() >= WAIT {
                if let Err(error) = Self::start(&mut state, files) {
                    state.fail(error);
                }
                self.changed.notify_all();
                continue;
            }
            self.changed.wait_for(&mut state, WAIT / 4);
        }
    }

    /// The pieces that are in no run, once the input is done.
    pub(super) fn rest(&self) -> Vec<SortedRun> {
        let pieces = std::mem::take(&mut self.state.lock().pieces);
        pieces.into_iter().map(|piece| piece.rows).collect()
    }

    /// Has threads wait a little between writing a part and handing it over.
    #[cfg(test)]
    pub(super) fn hand_over_late(&self) {
        self.late.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    fn wait_if_late(&self) {
        if self.late.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// How many runs are complete.
    #[cfg(test)]
    pub(super) fn runs(&self) -> usize {
        self.state.lock().done
    }

    /// Whether a run could not be written.
    #[cfg(test)]
    pub(super) fn failed(&self) -> bool {
        self.state.lock().error.is_some()
    }

    /// Starts a run of the pieces there are.
    fn start(state: &mut State, files: usize) -> Result<()> {
        let mut keys: Vec<&Vec<u8>> = state.pieces.iter().flat_map(|piece| &piece.keys).collect();
        keys.sort_unstable();
        let cuts: Vec<Vec<u8>> = keys.into_iter().step_by(PART_CHUNKS).skip(1).cloned().collect();
        let files = (0..files.clamp(1, MAX_FILES).min(cuts.len() + 1))
            .map(|_| current().spill_file(MemoryTag::OrderBy).map(Mutex::new))
            .collect::<Result<_>>()?;
        state.written = vec![Vec::new(); cuts.len() + 1];
        state.written_rows = 0;
        state.next = 0;
        state.writing_bytes = std::mem::take(&mut state.bytes);
        let pieces = std::mem::take(&mut state.pieces);
        state.writing = Some(Arc::new(Writing { pieces, cuts, files }));
        Ok(())
    }

    /// All parts are written: the run is complete, and its rows are gone from memory.
    fn complete(state: &mut State, orders: &[(usize, OrderModifiers)]) -> Result<StoredRun> {
        let writing = state.writing.take().expect("a run is being written");
        let writing = Arc::into_inner(writing).expect("threads give it back before they are done with their part");
        let rows: usize = writing.pieces.iter().map(|piece| piece.rows.rows.len()).sum();
        if state.written_rows != rows {
            let message = format!("a sorted run has {} rows of {rows}", state.written_rows);
            return Err(Error::new(ErrorKind::Internal, message));
        }
        let (keys, places) = std::mem::take(&mut state.written).into_iter().flatten().unzip();
        state.done += 1;
        let mut run = StoredRun {
            files: writing.files.into_iter().map(Mutex::into_inner).collect(),
            orders: orders.to_vec(),
            keys,
            places,
        };
        run.park()?;
        Ok(run)
    }
}

impl Writing {
    /// Merges the rows of part `index` and writes them. Gives how many there are, too.
    fn write(
        &self,
        index: usize,
        types: &[LogicalType],
        orders: &[(usize, OrderModifiers)],
    ) -> Result<(Vec<Written>, usize)> {
        let mut chunks = Vec::new();
        for piece in &self.pieces {
            let from = match index.checked_sub(1) {
                Some(cut) => piece.row_of(&self.cuts[cut], orders)?,
                None => 0,
            };
            let to = match self.cuts.get(index) {
                Some(cut) => piece.row_of(cut, orders)?,
                None => piece.rows.rows.len(),
            };
            if from < to {
                chunks.extend(piece.rows.gather(from..to));
            }
        }
        if chunks.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let sorted = SortedRows::new(chunks, types, orders, false)?;
        let chunks = sorted.gather(0..sorted.len());
        let keys = chunks
            .iter()
            .map(|chunk| key_of(chunk, 0, orders))
            .collect::<Result<Vec<_>>>()?;
        let number = index % self.files.len();
        let mut file = self.files[number].lock();
        let mut written = Vec::with_capacity(chunks.len());
        let mut rows = 0;
        for (key, chunk) in keys.into_iter().zip(&chunks) {
            let start = file.position();
            file.write(chunk)?;
            let end = file.position();
            rows += chunk.len();
            let place = ChunkPlace {
                file: number,
                start,
                end,
            };
            written.push((key, place));
        }
        Ok((written, rows))
    }
}
