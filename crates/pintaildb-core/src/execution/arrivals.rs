//! Pipelines whose rows arrive from elsewhere ([`ArrivingSource`], an exchange): the query's threads share the rows, and
//! none of them waits for more.
//!
//! The thread that runs the pipeline waits, which for a fragment is one of its own. When a frame is there it gives it to
//! one of the shared threads, which goes on with the frames after it for as long as there are any, then hands back what
//! it has ([`Paused`]) and is free. Were the shared threads to wait themselves, the fragments that read could hold them
//! all, and none would be left for the fragment that writes what they wait for.

use super::exchange::Frame;
use super::{Paused, Pipeline, interrupt, profiler, temporary, workers};
use parking_lot::{Condvar, Mutex};
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What is there of an [`ArrivingSource`].
pub enum Arrival {
    Frame(Frame),
    /// nothing yet, but more may come
    NotYet,
    /// nothing, and nothing more comes
    End,
}

/// A source whose rows arrive from elsewhere while the query runs, as frames numbered from 0.
pub trait ArrivingSource: Send + Sync {
    /// Frame `number`, which is then gone, without waiting for it.
    fn take(&self, number: usize) -> Result<Arrival>;
    /// Waits until frame `number` is there or nothing more comes, for `timeout` at most.
    fn wait(&self, number: usize, timeout: Duration);
    /// Nothing more is read: whoever writes learns of it, and what waits in [`Self::wait`] wakes.
    fn leave(&self);
    /// The rows of `frame`.
    fn chunks(&self, frame: Frame) -> Result<Vec<DataChunk>>;
}

/// How long the pipeline's thread waits before it looks again whether the query goes on.
const WAIT_SLICE: Duration = Duration::from_millis(10);

/// What the threads of a pipeline hand back when they end.
#[derive(Default)]
struct Returned {
    idle: Vec<Paused>,
    /// the sink asked one of them to pause ([`super::physical::PhysicalOperator::pause_local`])
    sink_full: bool,
}

/// What the threads of a pipeline and the one that runs it share.
struct Shared<'a> {
    source: &'a dyn ArrivingSource,
    /// the number of the next frame, which is its batch too, so that a sink can keep the order they came in
    next: Mutex<usize>,
    returned: Mutex<Returned>,
    /// a thread has ended
    ended: Condvar,
    failed: AtomicBool,
    error: Mutex<Option<Error>>,
}

impl Shared<'_> {
    /// The next frame and its number, if it is there.
    fn take(&self) -> Result<(usize, Arrival)> {
        let mut next = self.next.lock();
        let number = *next;
        let arrival = self.source.take(number)?;
        if matches!(arrival, Arrival::Frame(_)) {
            *next += 1;
        }
        Ok((number, arrival))
    }

    fn fail(&self, error: Error) {
        self.error.lock().get_or_insert(error);
        self.stop();
    }

    /// Has the pipeline end, also while its thread waits for a frame.
    fn stop(&self) {
        self.failed.store(true, Ordering::Relaxed);
        self.source.leave();
    }
}

/// A thread at work, or the pipeline's own, until it is dropped, also by a panic: the others must not go on or wait for
/// it then.
struct Running<'a>(&'a Shared<'a>);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop();
        }
        // under the lock, or the one that waits could look just before and sleep just after
        let _returned = self.0.returned.lock();
        self.0.ended.notify_all();
    }
}

impl Pipeline<'_> {
    /// The source, if it is one whose rows arrive and `threads` can share them.
    pub(super) fn arriving_source(&self, threads: usize, direct: &[&Pipeline<'_>]) -> Option<&dyn ArrivingSource> {
        let source = self.source.arriving_source()?;
        let shared = threads > 1
            && direct.is_empty()
            // the thread that runs the pipeline waits, which one of the shared threads must not
            && !workers::is_worker()
            && self.sink.parallel_sink_input(self.input)
            && self.operators.iter().all(|op| op.parallel_operator());
        shared.then_some(source)
    }

    /// Runs the pipeline on up to `threads` threads, which share the frames of `source`.
    pub(super) fn run_arriving(&self, threads: usize, source: &dyn ArrivingSource) -> Result<()> {
        let shared = Shared {
            source,
            next: Mutex::new(0),
            returned: Mutex::default(),
            ended: Condvar::new(),
            failed: AtomicBool::new(false),
            error: Mutex::new(None),
        };
        let memory = temporary::current();
        let query_profiler = profiler::current();
        let interrupt = interrupt::state();
        // `work` as a thread of this query
        let within = |work: &mut dyn FnMut() -> Result<()>| {
            let run = || interrupt::with_state(interrupt.clone(), || temporary::with_memory(Arc::clone(&memory), work));
            if let Err(error) = profiler::with_profiler(query_profiler.clone(), run) {
                shared.fail(error);
            }
        };
        let (state, within) = (&shared, &within);
        workers::scope(|scope| {
            // the threads go on for as long as there are frames, and the scope waits for them: what ends this one early
            // has to stop them first
            let _running = Running(state);
            let gave_out = self.give_out(threads, state, |held, number, frame| {
                let mut task = Some((held, number, frame));
                scope.spawn(move || {
                    let _running = Running(state);
                    within(&mut || {
                        let (mut held, number, frame) = task.take().expect("a task runs once");
                        let sink_full = self.work_on(state, &mut held, number, frame)?;
                        let mut returned = state.returned.lock();
                        returned.idle.push(held);
                        returned.sink_full |= sink_full;
                        Ok(())
                    });
                });
            });
            if let Err(error) = gave_out {
                state.fail(error);
            }
        });
        // the scope ends once every thread did, so what they had is all back
        if !shared.failed.load(Ordering::Relaxed) {
            let held = std::mem::take(&mut shared.returned.lock().idle);
            workers::run_all(
                held.into_iter()
                    .map(|held| {
                        let mut local = Some(held.local);
                        move || {
                            within(&mut || {
                                self.sink
                                    .combine_local_input(self.input, local.take().expect("a task runs once"))
                            });
                        }
                    })
                    .collect(),
            );
        }
        if let Some(profiler) = &query_profiler {
            profiler.set_rows_scanned(self.source);
        }
        shared.error.into_inner().map_or(Ok(()), Err)
    }

    /// On the pipeline's own thread: waits for frames, and has `start` give each that no thread took by itself to one more
    /// of them.
    fn give_out(&self, threads: usize, shared: &Shared<'_>, start: impl Fn(Paused, usize, Frame)) -> Result<()> {
        let mut made = 0;
        while !shared.failed.load(Ordering::Relaxed) && !self.is_finished() {
            interrupt::check()?;
            let idle = {
                let mut returned = shared.returned.lock();
                if std::mem::take(&mut returned.sink_full) {
                    drop(returned);
                    self.sink.wait_resume()?;
                    continue;
                }
                let idle = returned.idle.pop();
                if idle.is_none() && made == threads {
                    shared.ended.wait_for(&mut returned, WAIT_SLICE);
                    continue;
                }
                idle
            };
            let held = idle.unwrap_or_else(|| {
                made += 1;
                Paused {
                    local: self.sink.local_sink_state_input(self.input),
                    states: self.operator_states(true),
                }
            });
            match shared.take()? {
                (number, Arrival::Frame(frame)) => start(held, number, frame),
                (number, arrival) => {
                    shared.returned.lock().idle.push(held);
                    if matches!(arrival, Arrival::End) {
                        break;
                    }
                    shared.source.wait(number, WAIT_SLICE);
                }
            }
        }
        Ok(())
    }

    /// Frame `number`, then those after it that are there, through the operators into the sink. Whether the thread stopped
    /// because the sink can't take more for now.
    fn work_on(&self, shared: &Shared<'_>, held: &mut Paused, mut number: usize, mut frame: Frame) -> Result<bool> {
        let profiler = profiler::current();
        let Paused { local, states } = held;
        loop {
            let batch = self.first_batch + number;
            let mut sink = |chunk: &DataChunk| self.sink.sink_local_input(self.input, local, batch, chunk);
            let started = Instant::now();
            let chunks = shared.source.chunks(frame)?;
            let mut took = started.elapsed();
            for chunk in chunks {
                if let Some(profiler) = &profiler {
                    // the time is that of the whole frame, so it counts once
                    let took = std::mem::take(&mut took);
                    profiler.record(self.source, took, &chunk, profiler::is_scan(self.source));
                }
                self.push_into(chunk, 0, states, &mut sink)?;
            }
            // the rows held back are of this batch
            self.flush_caches(states, &mut sink)?;
            self.sink.batch_done_local(local, batch)?;
            if self.sink.pause_local(local) {
                return Ok(true);
            }
            if self.is_finished() {
                shared.source.leave();
                return Ok(false);
            }
            if shared.failed.load(Ordering::Relaxed) {
                return Ok(false);
            }
            match shared.take()? {
                (after, Arrival::Frame(more)) => (number, frame) = (after, more),
                _ => return Ok(false),
            }
        }
    }
}
