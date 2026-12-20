//! `--stop-after`: whether anyone uses the notebook, so a server nobody stopped ends by itself.
//!
//! Every API request counts as use from when it begins until it ends, but for those the page sends by itself (it
//! lists the notebooks every half minute) while nobody touches it, which carry [`UNATTENDED`]. A cell that runs counts
//! too, also when the page that ran it is gone, and so do changes in a transaction that is still open, as stopping
//! would lose them.

use crate::App;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, ReadBuf};

/// The header of a request the page sent by itself, with nobody using it since the last one.
pub(crate) const UNATTENDED: &str = "x-pintaildb-unattended";

/// The shortest time `--stop-after` takes: the page says it is used only every half minute.
const SHORTEST: Duration = Duration::from_secs(60);

/// How often a wait looks whether a cell runs.
const LOOK_EVERY: Duration = Duration::from_secs(10);

/// When the notebook was last used.
pub(crate) struct Activity(Mutex<Uses>);

struct Uses {
    /// requests that have begun and not ended
    open: usize,
    last: Instant,
}

impl Default for Activity {
    fn default() -> Self {
        Activity(Mutex::new(Uses {
            open: 0,
            last: Instant::now(),
        }))
    }
}

impl Activity {
    fn uses(&self) -> MutexGuard<'_, Uses> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The notebook is used until what this returns is dropped.
    pub(crate) fn begin(self: &Arc<Self>) -> InUse {
        self.uses().open += 1;
        InUse(self.clone())
    }

    fn touch(&self) {
        self.uses().last = Instant::now();
    }

    /// For how long nobody has used it.
    fn unused(&self) -> Duration {
        let uses = self.uses();
        if uses.open > 0 {
            Duration::ZERO
        } else {
            uses.last.elapsed()
        }
    }
}

/// A use of the notebook that goes on ([`Activity::begin`]).
pub(crate) struct InUse(Arc<Activity>);

impl Drop for InUse {
    fn drop(&mut self) {
        let mut uses = self.0.uses();
        uses.open -= 1;
        uses.last = Instant::now();
    }
}

/// A file being sent, which is a use of the notebook until its end.
pub(crate) struct Sending<R> {
    pub(crate) file: R,
    pub(crate) _in_use: InUse,
}

impl<R: AsyncRead + Unpin> AsyncRead for Sending<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.file).poll_read(cx, buf)
    }
}

/// Counts a request as a use, unless the page sent it by itself.
pub(crate) async fn count(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let _in_use = (!request.headers().contains_key(UNATTENDED)).then(|| app.activity.begin());
    next.run(request).await
}

/// Completes when nobody has used `app` for the time it stops after ([`App::with_stop_after`]), and returns that time;
/// never when it has none.
pub(crate) async fn unused(app: Arc<App>) -> Duration {
    let Some(after) = app.stop_after else {
        return std::future::pending().await;
    };
    loop {
        // a transaction that failed has nothing left to lose
        let uncommitted = app
            .kernel
            .session()
            .transaction
            .is_some_and(|t| t.changed && !t.aborted);
        if uncommitted || app.kernel.busy() {
            app.activity.touch();
        }
        let left = after.saturating_sub(app.activity.unused());
        if left.is_zero() {
            return after;
        }
        tokio::time::sleep(left.min(LOOK_EVERY)).await;
    }
}

/// Reads the time of `--stop-after`: a whole number and its unit, as `45m`, `2h` or `1d`; at least a minute.
pub fn parse(text: &str) -> Result<Duration, String> {
    let wrong = || format!("'{text}' is not a time: give a number and s, m, h or d, as in 45m or 2h");
    let trimmed = text.trim();
    let digits = trimmed.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = match trimmed[digits.len()..].trim_start() {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return Err(wrong()),
    };
    let time = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .map(Duration::from_secs)
        .ok_or_else(wrong)?;
    if time < SHORTEST {
        return Err(format!("'{text}' is too short: give at least 1m"));
    }
    Ok(time)
}

/// `time` in words, in the largest unit that says it whole: "2 hours", "90 minutes".
pub(crate) fn words(time: Duration) -> String {
    let seconds = time.as_secs();
    let (size, unit) = [(24 * 60 * 60, "day"), (60 * 60, "hour"), (60, "minute")]
        .into_iter()
        .find(|(size, _)| seconds >= *size && seconds.is_multiple_of(*size))
        .unwrap_or((1, "second"));
    let n = seconds / size;
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb::Database;

    #[test]
    fn times_are_read_and_said() {
        for (text, seconds, said) in [
            ("2h", 7200, "2 hours"),
            ("90m", 5400, "90 minutes"),
            (" 60 s ", 60, "1 minute"),
            ("61s", 61, "61 seconds"),
            ("1d", 86400, "1 day"),
        ] {
            let time = parse(text).unwrap();
            assert_eq!((time.as_secs(), words(time).as_str()), (seconds, said), "{text}");
        }
        for text in [
            "",
            "2",
            "h",
            "-2h",
            "1.5h",
            "2 hours",
            "1h30m",
            "99999999999999999999h",
            "999999999999999999d",
        ] {
            assert!(parse(text).unwrap_err().contains("is not a time"), "{text}");
        }
        for text in ["0h", "59s"] {
            assert!(parse(text).unwrap_err().contains("at least 1m"), "{text}");
        }
    }

    #[test]
    fn a_use_lasts_until_it_ends() {
        let activity = Arc::new(Activity::default());
        let pause = Duration::from_millis(30);
        std::thread::sleep(pause);
        assert!(activity.unused() >= pause);
        let (a, b) = (activity.begin(), activity.begin());
        std::thread::sleep(pause);
        assert_eq!(activity.unused(), Duration::ZERO);
        drop(a);
        assert_eq!(activity.unused(), Duration::ZERO);
        drop(b);
        // the time starts again at the end
        std::thread::sleep(pause);
        assert!(activity.unused() >= pause);
    }

    fn app(after: Duration) -> Arc<App> {
        let app = App::new(Database::open_in_memory().unwrap(), ":memory:", "abc").unwrap();
        Arc::new(app.with_stop_after(Some(after)))
    }

    #[tokio::test]
    async fn a_cell_that_runs_is_a_use() {
        let app = app(Duration::from_millis(50));
        let runs = {
            let app = app.clone();
            // no request: as when the page that ran it was closed
            tokio::task::spawn_blocking(move || {
                app.kernel
                    .run("SELECT count(*) FROM range(100000000000) a, range(1000) b", 10)
                    .is_err()
            })
        };
        while !app.kernel.busy() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let wait = Duration::from_millis(500);
        assert!(tokio::time::timeout(wait, unused(app.clone())).await.is_err());
        app.kernel.stop();
        assert!(runs.await.unwrap());
        // the wait looks again after the time itself at the latest
        assert!(tokio::time::timeout(Duration::from_secs(20), unused(app)).await.is_ok());
    }

    #[tokio::test]
    async fn changes_not_committed_keep_it_going() {
        let app = app(Duration::from_millis(50));
        let run = |sql: &'static str| {
            let app = app.clone();
            async move {
                tokio::task::spawn_blocking(move || app.kernel.run(sql, 10).is_ok())
                    .await
                    .unwrap()
            }
        };
        let wait = Duration::from_millis(500);
        assert!(run("CREATE TABLE t (x INTEGER); BEGIN; INSERT INTO t VALUES (1)").await);
        assert!(tokio::time::timeout(wait, unused(app.clone())).await.is_err());
        // a failed one can only be rolled back
        assert!(!run("SELECT 'x'::INTEGER").await);
        assert!(
            tokio::time::timeout(Duration::from_secs(20), unused(app.clone()))
                .await
                .is_ok()
        );
        assert!(run("ROLLBACK").await);
        // one that changed nothing has nothing to lose
        assert!(run("BEGIN").await);
        assert!(
            tokio::time::timeout(Duration::from_secs(20), unused(app.clone()))
                .await
                .is_ok()
        );
    }
}
