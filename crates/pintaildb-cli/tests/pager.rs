//! The pager of the shell at a prompt. The tests set a pager that keeps what it gets in a file.
#![cfg(unix)]

mod terminal;

use terminal::Terminal;

const KEEP: &str = ".pager 'cat >> paged'";

fn paged(terminal: &Terminal) -> String {
    std::fs::read_to_string(terminal.folder.join("paged"))
        .unwrap_or_default()
        .replace("\r\n", "\n")
}

#[test]
fn long_results_go_to_the_pager_and_short_ones_do_not() {
    let mut terminal = Terminal::open("pager-long");
    terminal.enter(KEEP);
    terminal.enter(".mode csv");
    terminal.enter("SELECT 'short' AS a FROM range(10);");
    terminal.enter("SELECT 'long' AS a FROM range(100);");
    let printed = terminal.wait_for_prompt();
    assert!(!printed.contains("long\r\n"), "{printed}");
    let text = paged(&terminal);
    assert!(text.starts_with("a\n") && !text.contains("short"), "{text}");
    assert_eq!(text.matches("long\n").count(), 100);
}

#[test]
fn a_result_drawn_too_wide_goes_to_the_pager() {
    let mut terminal = Terminal::open("pager-wide");
    terminal.enter(KEEP);
    terminal.enter("SELECT repeat('w', 200) AS w, 4711 AS n;");
    terminal.enter("SELECT 1;");
    assert_eq!(paged(&terminal), "");
    terminal.enter("SELECT repeat('w', 200) AS w, 4711 AS n;");
    terminal.enter(".last");
    terminal.wait_for_prompt();
    assert!(paged(&terminal).contains(&"w".repeat(200)));
}

#[test]
fn the_pager_can_be_off_and_its_absence_loses_nothing() {
    let mut terminal = Terminal::open("pager-off");
    terminal.enter(KEEP);
    terminal.enter(".mode csv");
    terminal.enter(".pager off");
    terminal.enter("SELECT i, 'printed' FROM range(100) t(i);");
    assert!(terminal.enter(".pager automatic").contains("99,printed"));
    terminal.enter(".pager no-such-pager-anywhere");
    terminal.enter("SELECT i, 'printed' FROM range(100) t(i);");
    let shown = terminal.wait_for_prompt();
    assert!(
        shown.contains("99,printed") && shown.contains("does not run"),
        "{shown}"
    );
    assert_eq!(paged(&terminal), "");
}

#[test]
fn without_less_results_are_printed_without_a_word() {
    let mut terminal = Terminal::open_with("pager-none", &[("PATH", "/no/such/folder")]);
    terminal.enter(".pager");
    terminal.enter(".mode csv");
    terminal.enter("SELECT i, 'printed' FROM range(100) t(i);");
    let shown = terminal.wait_for_prompt();
    assert!(shown.contains("99,printed"), "{shown}");
    assert!(
        !shown.contains("not found") && !shown.contains("does not run"),
        "{shown}"
    );
    let all = terminal.shown.lock().unwrap().clone();
    assert!(all.contains("Pager command: none"), "{all}");
}

#[test]
fn a_box_that_leaves_out_rows_is_printed() {
    let mut terminal = Terminal::open("pager-short");
    terminal.enter(KEEP);
    let shown = terminal.shown_by("FROM range(1000);");
    assert!(shown.contains("999") && shown.contains("1000 rows"), "{shown}");
    assert_eq!(paged(&terminal), "");
    terminal.shown_by(".last");
    assert!(paged(&terminal).contains("│   500 │"), "{}", paged(&terminal));
}
