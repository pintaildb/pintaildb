//! `shell_history()` gives what was typed at the prompt to a query.
#![cfg(unix)]

mod terminal;

use terminal::Terminal;

#[test]
fn the_history_can_be_queried() {
    let mut terminal = Terminal::open("shell-history");
    terminal.enter("SELECT 42 AS a;");
    terminal.enter(".mode csv");
    let shown = terminal.shown_by("SELECT id, sql FROM shell_history() ORDER BY id;");
    for line in [
        "1,SELECT 42 AS a;",
        "2,.mode csv",
        "3,SELECT id, sql FROM shell_history() ORDER BY id;",
    ] {
        let quoted = line.replacen(',', ",\"", 1) + "\"";
        assert!(shown.contains(line) || shown.contains(&quoted), "{line}: {shown}");
    }
    terminal.quit();
}
