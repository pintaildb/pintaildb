//! The work the server does on its connections now, and how it is interrupted. Each piece of work (a client's query,
//! from when the server takes it, or a backup) is a [`Run`] with an interrupt handle of its own, which its statements
//! run under ([`pintaildb::Connection::with_interrupt`]). So an interrupt that comes before the work starts still stops
//! it, and one that comes after it ended stops nothing else.

use crate::lock;
use pintaildb::InterruptHandle;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The `BackendKeyData` of a Postgres session: its process id and secret key, which a cancel request names.
pub(crate) type SessionKey = (i32, Vec<u8>);

#[derive(Default)]
pub(crate) struct Runs(Mutex<State>);

#[derive(Default)]
struct State {
    /// whether the server stops: a run that begins now is interrupted from the start
    stopped: bool,
    next: u64,
    running: HashMap<u64, (Option<SessionKey>, InterruptHandle)>,
}

/// A piece of work that can be interrupted until it is dropped.
pub(crate) struct Run {
    id: u64,
    runs: Arc<Runs>,
    pub(crate) interrupt: InterruptHandle,
}

impl Runs {
    /// Begins a run, of the Postgres session with key `session` if it is one's.
    pub(crate) fn begin(self: &Arc<Self>, session: Option<SessionKey>) -> Run {
        let interrupt = InterruptHandle::new();
        let mut state = lock(&self.0);
        if state.stopped {
            interrupt.interrupt();
        }
        let id = state.next;
        state.next += 1;
        state.running.insert(id, (session, interrupt.clone()));
        Run {
            id,
            runs: self.clone(),
            interrupt,
        }
    }

    /// Interrupts what the Postgres session with key `session` runs, if anything.
    pub(crate) fn cancel(&self, session: &SessionKey) {
        for (owner, interrupt) in lock(&self.0).running.values() {
            if owner.as_ref() == Some(session) {
                interrupt.interrupt();
            }
        }
    }

    /// Interrupts every run, and those that begin from now on.
    pub(crate) fn stop(&self) {
        let mut state = lock(&self.0);
        state.stopped = true;
        for (_, interrupt) in state.running.values() {
            interrupt.interrupt();
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        lock(&self.runs.0).running.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_reaches_only_the_runs_its_session_has_now() {
        let runs = Arc::new(Runs::default());
        let (first, second) = ((1, vec![1]), (2, vec![2]));
        runs.cancel(&first);
        let run = runs.begin(Some(first.clone()));
        let other = runs.begin(Some(second));
        let backup = runs.begin(None);
        assert!(!run.interrupt.is_interrupted(), "the cancel came before the run");
        runs.cancel(&(1, vec![9]));
        assert!(!run.interrupt.is_interrupted(), "the secret key is wrong");
        runs.cancel(&first);
        assert!(run.interrupt.is_interrupted());
        assert!(!other.interrupt.is_interrupted() && !backup.interrupt.is_interrupted());
        drop(run);
        assert!(!runs.begin(Some(first)).interrupt.is_interrupted());
    }

    #[test]
    fn stop_interrupts_the_runs_there_are_and_those_that_begin_later() {
        let runs = Arc::new(Runs::default());
        let run = runs.begin(None);
        runs.stop();
        assert!(run.interrupt.is_interrupted());
        assert!(runs.begin(None).interrupt.is_interrupted());
    }
}
