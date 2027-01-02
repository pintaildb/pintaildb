//! A statement of several lines at the prompt: Enter adds a line to it while it is not finished, so that all of it can be
//! edited until it runs.

use crate::{all_whitespace, edit, sql_is_complete, words};
use pintaildb_common::render_width::render_width;

/// Rows left free under the input, for a last line that gets longer than the window is wide.
const SPARE_ROWS: usize = 2;
/// How far apart tab stops are, at most.
const TAB: usize = 8;

/// The input without its last line, and that line.
pub fn last_line(input: &str) -> (&str, &str) {
    input.rsplit_once('\n').unwrap_or(("", input))
}

/// Whether Enter adds a line to `input` rather than hand it to the shell. `pending` has the lines of the statement before
/// it, which can't be edited any more.
pub fn goes_on(pending: &str, input: &str) -> bool {
    let (_, last) = last_line(input);
    if edit::request(last).is_some() {
        return false;
    }
    // what the shell answers at once
    let starts = pending.is_empty();
    if starts && (input.starts_with(['.', '#']) || words::hint(input).is_some()) {
        return false;
    }
    if (!starts || input.contains('\n')) && words::hint_in_statement(last).is_some() {
        return false;
    }
    let statement = format!("{pending}{input}");
    !all_whitespace(&statement) && !sql_is_complete(&statement)
}

/// The window the input is drawn in.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub columns: usize,
    pub rows: usize,
    /// how wide the prompt before the first line is
    pub prompt: usize,
}

impl Window {
    /// Whether `input` can get another line. The line editor can't draw an input higher than the window.
    pub fn has_room(&self, input: &str) -> bool {
        let columns = self.columns.max(1);
        let rows: usize = input
            .split('\n')
            .enumerate()
            .map(|(at, line)| {
                let before = if at == 0 { self.prompt } else { 0 };
                let width = before + render_width(line) + line.matches('\t').count() * TAB;
                width.div_ceil(columns).max(1)
            })
            .sum();
        rows + 1 + SPARE_ROWS <= self.rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unfinished_statement_goes_on() {
        for input in [
            "SELECT",
            "SELECT 1\n",
            "SELECT 1; SELECT",
            "SELECT 'a;",
            "SELECT 1 -- ;",
            "SELECT\n.5",
            "SELECT exit",
            "-- a comment\nSELECT 1",
        ] {
            assert!(goes_on("", input), "{input:?}");
        }
        assert!(goes_on("SELECT 1,\n", "2"));
        assert!(goes_on("SELECT 1,\n", ".5"));
        assert!(goes_on("SELECT '\n", ";"));
    }

    #[test]
    fn the_shell_gets_everything_else() {
        for input in [
            "",
            "  ",
            "-- a comment",
            "SELECT 1;",
            "SELECT 1,\n2; ",
            "SELECT 1; SELECT 2;",
            ".mode csv",
            "#",
            "exit",
            "help;",
            "\\e",
            ".edit 3",
            "SELECT 1,\n\\e",
            "SELECT 1,\n.edit",
            "SELECT 1,\nexit",
            "SELECT 1,\n.help",
        ] {
            assert!(!goes_on("", input), "{input:?}");
        }
        assert!(!goes_on("SELECT 1,\n", "2;"));
        assert!(!goes_on("SELECT 1,\n", "exit"));
    }

    #[test]
    fn the_input_stays_lower_than_the_window() {
        let window = Window {
            columns: 10,
            rows: 6,
            prompt: 4,
        };
        assert!(window.has_room("a\nb\nc"));
        assert!(!window.has_room("a\nb\nc\nd"));
        // a line wider than the window takes two rows, the first one with the prompt
        assert!(window.has_room("123456\nb\nc"));
        assert!(!window.has_room("1234567\nb\nc"));
        assert!(!window.has_room("a\n12345678901\nc"));
        assert!(!window.has_room("a\n\t123\nc"));
    }
}
