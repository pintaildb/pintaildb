//! Ctrl+C while a line typed at the prompt runs: it stops what the line does, and the shell goes on.
//!
//! At the prompt itself the line editor reads Ctrl+C as a key. Scripts, pipes and `-c` have no listener, so there the
//! signal ends the process, as it does for any program.

use pintaildb::{Error, ErrorKind, InterruptHandle};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// As many presses while one line runs end the shell, for work that does not stop.
const PRESSES_TO_QUIT: usize = 3;
/// Presses this soon after the first don't count: a key held down repeats, and the work needs a moment to stop.
const TIME_TO_STOP: Duration = Duration::from_secs(1);

/// What the shell and the thread that hears Ctrl+C share.
#[derive(Clone, Default)]
pub struct Interrupts(Arc<Shared>);

#[derive(Default)]
struct Shared {
    /// the handle of the line that runs; `None` at the prompt and while another program has the terminal
    line: Mutex<Option<InterruptHandle>>,
    presses: AtomicUsize,
    first_press: Mutex<Option<Instant>>,
    /// whether output was left out
    cut: AtomicBool,
}

impl Interrupts {
    /// Starts the thread that hears Ctrl+C. Where that fails, Ctrl+C ends the shell.
    pub fn listen(&self) {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_io().build() else {
            return;
        };
        let signal = {
            let _context = runtime.enter();
            #[cfg(unix)]
            let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
            #[cfg(windows)]
            let signal = tokio::signal::windows::ctrl_c();
            signal
        };
        let Ok(mut signal) = signal else { return };
        let interrupts = self.clone();
        let _ = std::thread::Builder::new().name("ctrl-c".into()).spawn(move || {
            runtime.block_on(async {
                while signal.recv().await.is_some() {
                    interrupts.pressed();
                }
            });
        });
    }

    fn line(&self) -> std::sync::MutexGuard<'_, Option<InterruptHandle>> {
        self.0.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pressed(&self) {
        // held to the end, so that a press counts for the line it came in
        let line = self.line();
        let Some(handle) = line.as_ref() else { return };
        handle.interrupt();
        let mut first = self.0.first_press.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_stopped() && first.is_some_and(|first| first.elapsed() < TIME_TO_STOP) {
            return;
        }
        first.get_or_insert_with(Instant::now);
        let message = match self.0.presses.fetch_add(1, Ordering::Relaxed) + 1 {
            // the terminal shows `^C` where the cursor was
            1 => "\n",
            n if n < PRESSES_TO_QUIT => "\nStill stopping. Press Ctrl+C again to quit the shell.\n",
            _ => {
                let _ = std::io::stderr().write_all(b"\n");
                std::process::exit(130);
            }
        };
        let _ = std::io::stderr().write_all(message.as_bytes());
    }

    /// A line typed at the prompt starts.
    pub fn begin_line(&self) {
        let mut line = self.line();
        self.0.presses.store(0, Ordering::Relaxed);
        *self.0.first_press.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.0.cut.store(false, Ordering::Relaxed);
        *line = Some(InterruptHandle::new());
    }

    /// The line is done. Gives whether some of its output was left out.
    pub fn end_line(&self) -> bool {
        *self.line() = None;
        self.0.presses.store(0, Ordering::Relaxed);
        self.0.cut.swap(false, Ordering::Relaxed)
    }

    /// Runs `body`, in which another program has the terminal: Ctrl+C is for that program.
    pub fn with_program<T>(&self, body: impl FnOnce() -> T) -> T {
        let line = self.line().take();
        let result = body();
        *self.line() = line;
        result
    }

    /// Whether a line typed at the prompt runs.
    pub fn runs_line(&self) -> bool {
        self.line().is_some()
    }

    /// Whether the line that runs is to stop.
    pub fn is_stopped(&self) -> bool {
        self.0.presses.load(Ordering::Relaxed) > 0
    }

    /// What the next statement runs under, or the error it fails with if the line is to stop.
    pub fn statement(&self) -> Result<InterruptHandle, Error> {
        if self.is_stopped() {
            return Err(Error::new(
                ErrorKind::Interrupt,
                pintaildb_common::interrupt::INTERRUPT_MESSAGE,
            ));
        }
        Ok(self.line().clone().unwrap_or_default())
    }

    /// Notes that output was left out.
    pub fn cut_output(&self) {
        self.0.cut.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_stops_the_line_that_runs_and_no_later_one() {
        let interrupts = Interrupts::default();
        interrupts.pressed();
        interrupts.begin_line();
        let first = interrupts.statement().unwrap();
        assert!(!first.is_interrupted());
        interrupts.pressed();
        assert!(first.is_interrupted());
        // a failed statement clears its handle; the rest of the line stays stopped
        first.clear();
        assert_eq!(interrupts.statement().unwrap_err().kind, ErrorKind::Interrupt);
        interrupts.end_line();
        interrupts.pressed();
        interrupts.begin_line();
        assert!(!interrupts.statement().unwrap().is_interrupted());
    }

    #[test]
    fn a_key_held_down_is_one_press() {
        let interrupts = Interrupts::default();
        interrupts.begin_line();
        // more would end this process, if they counted
        (0..10).for_each(|_| interrupts.pressed());
        assert_eq!(interrupts.0.presses.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_press_in_another_program_is_not_for_the_shell() {
        let interrupts = Interrupts::default();
        interrupts.begin_line();
        interrupts.with_program(|| (0..5).for_each(|_| interrupts.pressed()));
        assert!(!interrupts.is_stopped());
        interrupts.pressed();
        assert!(interrupts.is_stopped());
    }
}
