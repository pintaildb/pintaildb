//! The line after a statement typed at the prompt: how many rows, and how long it took.

use pintaildb_parser::ast::Statement;
use std::time::Duration;

/// What a statement did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// it gave this many rows
    Rows(usize),
    /// it wrote this many rows; the word says how
    Changed(i64, &'static str),
    Done,
}

/// The word for the rows that `statement` wrote.
pub fn change(statement: &Statement) -> &'static str {
    match statement {
        Statement::Insert(_) | Statement::CreateTable(_) => "inserted",
        Statement::Update(_) => "updated",
        Statement::Delete(_) => "deleted",
        Statement::Copy(_) => "copied",
        _ => "changed",
    }
}

/// `5 rows inserted in 3 ms`.
pub fn line(outcome: Outcome, elapsed: Duration) -> String {
    let rows = |count: &str| format!("{count} {}", if count == "1" { "row" } else { "rows" });
    let what = match outcome {
        Outcome::Rows(count) => rows(&count.to_string()),
        Outcome::Changed(count, how) => format!("{} {how}", rows(&count.to_string())),
        Outcome::Done => "Done".to_string(),
    };
    format!("{what} in {}", duration(elapsed))
}

fn duration(elapsed: Duration) -> String {
    let milliseconds = elapsed.as_secs_f64() * 1000.0;
    // (each limit is where the next form starts once rounded)
    if milliseconds < 0.95 {
        format!("{:.1} ms", milliseconds.max(0.1))
    } else if milliseconds < 999.5 {
        format!("{milliseconds:.0} ms")
    } else if milliseconds < 59_995.0 {
        format!("{:.2} s", milliseconds / 1000.0)
    } else {
        let seconds = elapsed.as_secs_f64().round() as u64;
        format!("{} min {} s", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_short() {
        let shown = |microseconds| duration(Duration::from_micros(microseconds));
        assert_eq!(shown(3), "0.1 ms");
        assert_eq!(shown(420), "0.4 ms");
        assert_eq!(shown(960), "1 ms");
        assert_eq!(shown(12_400), "12 ms");
        assert_eq!(shown(999_400), "999 ms");
        assert_eq!(shown(999_600), "1.00 s");
        assert_eq!(shown(59_990_000), "59.99 s");
        assert_eq!(shown(59_999_000), "1 min 0 s");
        assert_eq!(shown(125_000_000), "2 min 5 s");
    }

    #[test]
    fn rows_are_counted() {
        let shown = |outcome| line(outcome, Duration::from_millis(3));
        assert_eq!(shown(Outcome::Rows(0)), "0 rows in 3 ms");
        assert_eq!(shown(Outcome::Rows(1)), "1 row in 3 ms");
        assert_eq!(shown(Outcome::Changed(5, "inserted")), "5 rows inserted in 3 ms");
        assert_eq!(shown(Outcome::Done), "Done in 3 ms");
    }
}
