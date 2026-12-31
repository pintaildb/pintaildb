//! Who may run a statement on a database: any number that read, or one that writes.
//!
//! C++ has no such lock, as its rows keep versions. Statements outside of a transaction change the tables themselves
//! here, so those that write wait for those that read. A SELECT whose result is streamed reads for as long as its
//! reader takes, and gives the lock up when somebody waits for it ([`StreamedRead`]).

use crate::DatabaseInstance;
use parking_lot::{Condvar, Mutex};
use pintaildb_common::Result;
use pintaildb_core::execution::result_stream::{ResultSender, StreamHold, StreamWaker};
use pintaildb_core::execution::snapshot::QuerySnapshot;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How often who waits looks whether it still should.
const CHECK_EVERY: Duration = Duration::from_millis(10);

/// A lock to read or to write that goes to those who wait for it in the order they came, and that a reader can give up
/// from any thread.
#[derive(Debug, Default)]
pub(crate) struct StatementLock {
    state: Mutex<State>,
    released: Condvar,
    /// how many wait to write
    writers_waiting: AtomicUsize,
    /// the streamed queries that have it to read
    streams: Mutex<Vec<StreamWaker>>,
}

#[derive(Debug, Default)]
struct State {
    readers: usize,
    writing: bool,
    /// who waits, by number, and whether it is to write
    waiting: VecDeque<(u64, bool)>,
    next: u64,
}

impl State {
    fn can_read(&self, number: u64) -> bool {
        !self.writing && !self.waiting.iter().any(|(other, writes)| *writes && *other < number)
    }

    fn can_write(&self, number: u64) -> bool {
        !self.writing && self.readers == 0 && self.waiting.front().is_none_or(|(first, _)| *first == number)
    }

    fn join(&mut self, writes: bool) -> u64 {
        let number = self.next;
        self.next += 1;
        self.waiting.push_back((number, writes));
        number
    }

    fn leave(&mut self, number: u64) {
        self.waiting.retain(|(other, _)| *other != number);
    }
}

thread_local! {
    /// the locks, by address, of the statement that runs on this thread and of those that run it
    static HELD: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// While it lives, the thread runs a statement that has the lock: what that runs in turn does not take it again.
pub(crate) struct Held<'a>(&'a StatementLock, PhantomData<*const ()>);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        HELD.with_borrow_mut(|held| {
            let last = held.iter().rposition(|lock| *lock == self.0.address());
            last.map(|last| held.remove(last));
        });
    }
}

pub(crate) struct Reading<'a>(&'a StatementLock);

pub(crate) struct Writing<'a>(&'a StatementLock);

impl StatementLock {
    fn address(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    /// Whoever calls this has the lock, and keeps it as long as what this gives.
    pub(crate) fn hold_here(&self) -> Held<'_> {
        HELD.with_borrow_mut(|held| held.push(self.address()));
        Held(self, PhantomData)
    }

    /// Whether the statement that runs on this thread, or one that runs it, has the lock.
    pub(crate) fn is_held_here(&self) -> bool {
        HELD.with_borrow(|held| held.contains(&self.address()))
    }

    pub(crate) fn read(&self) -> Reading<'_> {
        self.start_reading();
        Reading(self)
    }

    /// The lock to read if nobody writes now, before those who wait to: for what is short, while another lock is held.
    pub(crate) fn try_read(&self) -> Option<Reading<'_>> {
        let mut state = self.state.lock();
        if state.writing {
            return None;
        }
        state.readers += 1;
        Some(Reading(self))
    }

    /// [`Self::read`], until `check` fails or `patience` is over: then `None`, or the error.
    pub(crate) fn read_while(
        &self,
        check: &dyn Fn() -> Result<()>,
        patience: Option<Duration>,
    ) -> Result<Option<Reading<'_>>> {
        let start = Instant::now();
        let mut state = self.state.lock();
        let number = state.join(false);
        while !state.can_read(number) {
            let checked = check();
            if checked.is_err() || patience.is_some_and(|patience| start.elapsed() >= patience) {
                state.leave(number);
                // others may have waited for this one to go first
                self.released.notify_all();
                return checked.map(|()| None);
            }
            self.released.wait_for(&mut state, CHECK_EVERY);
        }
        state.leave(number);
        state.readers += 1;
        Ok(Some(Reading(self)))
    }

    fn start_reading(&self) {
        let mut state = self.state.lock();
        let number = state.join(false);
        while !state.can_read(number) {
            self.released.wait(&mut state);
        }
        state.leave(number);
        state.readers += 1;
    }

    fn stop_reading(&self) {
        let mut state = self.state.lock();
        state.readers -= 1;
        if state.readers == 0 {
            self.released.notify_all();
        }
    }

    pub(crate) fn write(&self) -> Writing<'_> {
        let mut state = self.state.lock();
        let number = state.join(true);
        if !state.can_write(number) {
            self.writers_waiting.fetch_add(1, Ordering::SeqCst);
            drop(state);
            let streams = self.streams.lock().clone();
            streams.iter().for_each(StreamWaker::wake);
            state = self.state.lock();
            while !state.can_write(number) {
                self.released.wait(&mut state);
            }
            self.writers_waiting.fetch_sub(1, Ordering::SeqCst);
        }
        state.leave(number);
        state.writing = true;
        Writing(self)
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.stop_reading();
    }
}

impl<'a> Writing<'a> {
    /// The lock to read from now on, with nobody who writes in between.
    pub(crate) fn into_reading(self) -> Reading<'a> {
        let lock = self.0;
        lock.state.lock().readers += 1;
        // which ends the writing
        drop(self);
        Reading(lock)
    }
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.state.lock().writing = false;
        self.0.released.notify_all();
    }
}

/// What a SELECT whose result is streamed has of its database: the lock, or a snapshot once it gave that up.
#[derive(Debug)]
struct StreamHeld {
    db: Arc<DatabaseInstance>,
    connection: u64,
    snapshot: Arc<QuerySnapshot>,
    given_up: AtomicBool,
}

impl StreamHold for StreamHeld {
    fn is_wanted(&self) -> bool {
        !self.given_up.load(Ordering::SeqCst) && self.db.statements.writers_waiting.load(Ordering::SeqCst) > 0
    }

    /// As a transaction that starts here does, which what others do already heeds.
    fn give_up(&self) {
        self.snapshot.take(&self.db.catalog);
        self.db.transactions.lock().open.insert(self.connection);
        self.given_up.store(true, Ordering::SeqCst);
        self.db.statements.stop_reading();
    }
}

/// The time a SELECT whose result is streamed runs.
pub(crate) struct StreamedRead {
    held: Arc<StreamHeld>,
    waker: StreamWaker,
}

impl StreamedRead {
    /// Waits for the statements that write, and has the query that sends to `sender` let them go ahead once it waits
    /// for its reader.
    pub(crate) fn start(db: &Arc<DatabaseInstance>, connection: u64, sender: &mut ResultSender) -> Self {
        db.statements.start_reading();
        let held = Arc::new(StreamHeld {
            db: db.clone(),
            connection,
            snapshot: Arc::default(),
            given_up: AtomicBool::new(false),
        });
        sender.set_hold(held.clone());
        let waker = sender.waker();
        db.statements.streams.lock().push(waker.clone());
        Self { held, waker }
    }

    pub(crate) fn snapshot(&self) -> Arc<QuerySnapshot> {
        self.held.snapshot.clone()
    }
}

impl Drop for StreamedRead {
    fn drop(&mut self) {
        let db = &self.held.db;
        db.statements.streams.lock().retain(|waker| !waker.is_same(&self.waker));
        if self.held.given_up.load(Ordering::SeqCst) {
            db.transactions.lock().open.remove(&self.held.connection);
        } else {
            db.statements.stop_reading();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StatementLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn who_writes_is_alone() {
        let (lock, inside, total) = (StatementLock::default(), AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let (lock, inside, total) = (&lock, &inside, &total);
                scope.spawn(move || {
                    for turn in 0..2000 {
                        if (worker + turn) % 4 == 0 {
                            let _writing = lock.write();
                            assert_eq!(inside.fetch_add(100, Ordering::SeqCst), 0);
                            inside.fetch_sub(100, Ordering::SeqCst);
                        } else {
                            let _reading = lock.read();
                            assert!(inside.fetch_add(1, Ordering::SeqCst) < 100);
                            inside.fetch_sub(1, Ordering::SeqCst);
                        }
                        total.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(total.into_inner(), 16_000);
        let state = lock.state.lock();
        assert!(state.readers == 0 && !state.writing && state.waiting.is_empty());
        assert_eq!(lock.writers_waiting.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn nobody_writes_between_writing_and_reading_on() {
        let lock = StatementLock::default();
        let order = parking_lot::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let writing = lock.write();
            scope.spawn(|| {
                let _writing = lock.write();
                order.lock().push("write");
            });
            while lock.state.lock().waiting.is_empty() {
                std::thread::yield_now();
            }
            let reading = writing.into_reading();
            std::thread::sleep(std::time::Duration::from_millis(20));
            order.lock().push("read on");
            drop(reading);
        });
        assert_eq!(*order.lock(), ["read on", "write"]);
    }

    #[test]
    fn a_reader_waits_for_a_writer_before_it() {
        let lock = StatementLock::default();
        let order = parking_lot::Mutex::new(Vec::new());
        let waiting = |count: usize| {
            while lock.state.lock().waiting.len() < count {
                std::thread::yield_now();
            }
        };
        std::thread::scope(|scope| {
            let first = lock.read();
            scope.spawn(|| {
                let _writing = lock.write();
                order.lock().push("write");
            });
            waiting(1);
            scope.spawn(|| {
                let _reading = lock.read();
                order.lock().push("read");
            });
            waiting(2);
            drop(first);
        });
        assert_eq!(*order.lock(), ["write", "read"]);
    }
}
