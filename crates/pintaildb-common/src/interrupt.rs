// Ported from cpp-baseline/src/main/client_context.cpp (`ClientContext::Interrupt`, `IsInterrupted`, `InterruptCheck`)
// @ rust-port-baseline
//
//! What stops the query running on this thread: its connection's interrupt flag (`Connection::Interrupt`) and its
//! deadline (`max_execution_time`). The pipelines check them as they push their chunks and the binder as it expands
//! macros, as C++ checks them at its `InterruptCheck` call sites. It is here, below the planner and the executor, so
//! that both can ask without one using the other.

use crate::{Error, ErrorKind, Result};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// `InterruptException::INTERRUPT_MESSAGE`
pub const INTERRUPT_MESSAGE: &str = "Interrupted!";

/// The interrupt flag of a connection (`ClientContext::interrupt_state`). A clone shares the flag, so another thread
/// can interrupt the query the connection runs.
#[derive(Clone, Debug, Default)]
pub struct InterruptHandle(Arc<Flag>);

#[derive(Debug, Default)]
struct Flag {
    interrupted: AtomicBool,
    /// since when parts of the query wait for what somebody else has, while none of them got it
    waiting_since: Mutex<Option<Instant>>,
}

impl InterruptHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// `ClientContext::Interrupt`: the running query, or the next one if none runs, stops at its next check.
    /// It only sets a flag, so it can be called from any thread.
    pub fn interrupt(&self) {
        self.0.interrupted.store(true, Ordering::Relaxed);
    }

    /// `ClientContext::IsInterrupted`
    pub fn is_interrupted(&self) -> bool {
        self.0.interrupted.load(Ordering::Relaxed)
    }

    /// `ClientContext::ClearInterrupt`
    pub fn clear(&self) {
        self.0.interrupted.store(false, Ordering::Relaxed);
    }

    /// Since when the query waits: from now, unless a part of it does already. All of its parts, the queries within it
    /// too, so have the same time to wait.
    pub fn waits_since(&self) -> Instant {
        *self.0.waiting_since.lock().get_or_insert_with(Instant::now)
    }

    /// The query, or a part of it, got what it waited for, or a new one starts.
    pub fn waits_no_more(&self) {
        self.0.waiting_since.lock().take();
    }
}

/// What can stop the query running on this thread, to hand to the threads that work for it.
#[derive(Clone, Debug, Default)]
pub struct InterruptState {
    pub deadline: Option<Instant>,
    pub handle: Option<InterruptHandle>,
    /// what the query, or one that runs it, has locked to write
    pub writes: Option<Arc<Written>>,
}

/// A lock to write, by a number of its own, and those that the queries around have.
#[derive(Debug)]
pub struct Written {
    lock: usize,
    above: Option<Arc<Written>>,
}

impl InterruptState {
    /// Whether a query (or a statement it runs) is running on this thread under a deadline or an interrupt flag.
    pub fn is_active(&self) -> bool {
        self.deadline.is_some() || self.handle.is_some()
    }

    /// The state of what a query runs while it has `lock` to write.
    pub fn writing(mut self, lock: usize) -> Self {
        let above = self.writes.take();
        self.writes = Some(Arc::new(Written { lock, above }));
        self
    }

    /// Whether the query, or one that runs it, has `lock` to write: what it runs, on any thread, must not wait for it.
    pub fn writes(&self, lock: usize) -> bool {
        std::iter::successors(self.writes.as_ref(), |written| written.above.as_ref())
            .any(|written| written.lock == lock)
    }
}

thread_local! {
    static STATE: RefCell<InterruptState> = RefCell::new(InterruptState::default());
    /// what stops the work this thread does for others, who may no longer want it
    static WORK: RefCell<Option<InterruptHandle>> = const { RefCell::new(None) };
}

/// The deadline of the query running on this thread, if it has one.
pub fn current() -> Option<Instant> {
    STATE.with(|state| state.borrow().deadline)
}

/// The deadline and the interrupt flag of the query running on this thread.
pub fn state() -> InterruptState {
    STATE.with(|state| state.borrow().clone())
}

/// Runs `body` with `state` what stops what runs on this thread.
pub fn with_state<T>(state: InterruptState, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<InterruptState>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                STATE.with(|state| *state.borrow_mut() = previous);
            }
        }
    }
    let previous = STATE.with(|current| current.replace(state));
    let _restore = Restore(Some(previous));
    body()
}

/// Runs `body`, work that others wait for, such as a read ahead of a scan: besides `state`, that of the query it is
/// for, `unwanted` stops it, which is set when no one waits for it any more.
pub fn with_work<T>(state: InterruptState, unwanted: &InterruptHandle, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<InterruptHandle>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WORK.with(|work| *work.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(WORK.with(|work| work.replace(Some(unwanted.clone()))));
    with_state(state, body)
}

/// Runs `body` with `deadline` the deadline of what runs on this thread, keeping its interrupt flag.
pub fn with_deadline<T>(deadline: Option<Instant>, body: impl FnOnce() -> T) -> T {
    with_state(InterruptState { deadline, ..state() }, body)
}

/// `ClientContext::InterruptCheck`: an error once the query was interrupted or its deadline has passed.
pub fn check() -> Result<()> {
    if WORK.with(|work| work.borrow().as_ref().is_some_and(InterruptHandle::is_interrupted)) {
        return Err(Error::new(ErrorKind::Interrupt, INTERRUPT_MESSAGE));
    }
    STATE.with(|state| {
        let state = state.borrow();
        if state.handle.as_ref().is_some_and(InterruptHandle::is_interrupted) {
            return Err(Error::new(ErrorKind::Interrupt, INTERRUPT_MESSAGE));
        }
        match state.deadline {
            Some(deadline) if Instant::now() >= deadline => Err(Error::new(
                ErrorKind::Interrupt,
                "Query exceeded maximum execution time",
            )),
            _ => Ok(()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn with_handle<T>(handle: &InterruptHandle, body: impl FnOnce() -> T) -> T {
        with_state(
            InterruptState {
                handle: Some(handle.clone()),
                ..Default::default()
            },
            body,
        )
    }

    #[test]
    fn check_passes_without_state() {
        assert!(check().is_ok());
        assert!(!state().is_active());
    }

    #[test]
    fn interrupt_stops_check_until_cleared() {
        let handle = InterruptHandle::new();
        with_handle(&handle, || {
            assert!(check().is_ok());
            handle.clone().interrupt();
            let error = check().unwrap_err();
            assert_eq!(error.kind, ErrorKind::Interrupt);
            assert!(error.to_string().contains(INTERRUPT_MESSAGE));
            handle.clear();
            assert!(check().is_ok());
        });
    }

    #[test]
    fn state_is_restored_after_body() {
        let handle = InterruptHandle::new();
        handle.interrupt();
        with_handle(&handle, || assert!(check().is_err()));
        assert!(check().is_ok());
        assert!(!state().is_active());
    }

    #[test]
    fn locks_are_known_to_what_runs_within_and_to_nobody_else() {
        let ends = std::panic::catch_unwind(|| {
            with_state(state().writing(1), || {
                with_deadline(None, || {
                    with_state(state().writing(2), || {
                        let state = state();
                        assert!(state.writes(1) && state.writes(2) && !state.writes(3));
                        std::thread::spawn(move || with_state(state, || assert!(super::state().writes(1))))
                            .join()
                            .unwrap();
                    });
                });
                assert!(state().writes(1) && !state().writes(2));
                panic!("it is given back all the same");
            })
        });
        assert!(ends.is_err() && !state().writes(1));
    }

    #[test]
    fn with_deadline_keeps_the_flag() {
        let handle = InterruptHandle::new();
        with_handle(&handle, || {
            with_deadline(Some(Instant::now() + Duration::from_secs(60)), || {
                assert!(state().handle.is_some());
                handle.interrupt();
                assert!(check().unwrap_err().to_string().contains(INTERRUPT_MESSAGE));
            });
        });
    }

    #[test]
    fn work_stops_when_unwanted_or_with_its_query() {
        let (unwanted, query) = (InterruptHandle::new(), InterruptHandle::new());
        let state = InterruptState {
            handle: Some(query.clone()),
            ..Default::default()
        };
        with_work(state.clone(), &unwanted, || {
            assert!(check().is_ok());
            unwanted.interrupt();
            assert!(check().is_err());
        });
        assert!(check().is_ok());
        unwanted.clear();
        query.interrupt();
        with_work(state, &unwanted, || assert!(check().is_err()));
    }

    #[test]
    fn passed_deadline_stops_check() {
        with_deadline(Some(Instant::now() - Duration::from_millis(1)), || {
            assert!(check().unwrap_err().to_string().contains("maximum execution time"));
        });
    }

    #[test]
    fn another_thread_interrupts() {
        let handle = InterruptHandle::new();
        let remote = handle.clone();
        std::thread::spawn(move || remote.interrupt()).join().unwrap();
        with_handle(&handle, || assert!(check().is_err()));
    }
}
