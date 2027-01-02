//! Statements of several lines, typed at the prompt: all of a statement can be edited until it runs.
#![cfg(unix)]

mod terminal;

use std::io::Write;
use terminal::Terminal;

const UP: &str = "\u{1b}[A";
const DOWN: &str = "\u{1b}[B";

#[test]
fn an_earlier_line_can_be_changed() {
    let mut terminal = Terminal::open("lines");
    // Enter runs the finished statement from any of its lines
    terminal.enter(&format!("SELECT 41\rAS a,\r7 AS b;{UP}{UP}\u{5}+ 1"));
    terminal.wait_for("│    42 │     7 │");
    assert!(terminal.history().contains("41+ 1"), "{}", terminal.history());
    // Ctrl+U clears one line, and Ctrl+X adds one to a finished statement
    terminal.enter(&format!(
        "SELECT 1 AS a,\r2 AS b,\r3 AS c;{UP}\u{15}20 AS b,{DOWN}\u{5}\u{18}-- end"
    ));
    terminal.wait_for("│     1 │    20 │     3 │");
    terminal.quit();
}

#[test]
fn up_goes_through_the_lines_and_then_the_history() {
    let mut terminal = Terminal::open("lines-history");
    terminal.enter("SELECT 4711 AS a;");
    // from the second line to the first, to the last command, and back to what was typed
    terminal.enter(&format!("SELECT 5\r{UP}{UP}{DOWN}{DOWN}AS b;"));
    terminal.wait_for("│     5 │");
    // the last command has two lines as well, which Up goes through before it gives the one before
    terminal.enter(&format!("SELECT 6\r{UP}{UP}{UP}{UP}"));
    terminal.wait_for("│  4711 │");
    terminal.quit();
}

#[test]
fn words_for_the_shell_keep_the_statement() {
    let mut terminal = Terminal::open("lines-words");
    terminal.enter("SELECT 40\r.exit");
    terminal.wait_for("The statement is not finished");
    terminal.enter(&format!("{UP}{UP}\u{5} + 2 AS{DOWN}\u{15}a;"));
    terminal.wait_for("│    42 │");
    // and a dot command at an empty prompt runs at once
    terminal.enter(".mode csv");
    terminal.enter("SELECT 6 * 7 AS\ra;");
    // (CSV has `\r\n` itself, and the terminal adds another `\r`)
    terminal.wait_for("a\r\r\n42\r\r\n");
    terminal.quit();
}

#[test]
fn a_paste_runs_all_its_statements() {
    let mut terminal = Terminal::open("lines-paste");
    terminal.wait_for_prompt();
    terminal
        .keys
        .write_all(b"\x1b[200~SELECT 4711\nAS a;\nSELECT 4712\nAS b;\x1b[201~\r")
        .unwrap();
    terminal.wait_for("│  4711 │");
    terminal.wait_for("│  4712 │");
    terminal.quit();
}

#[test]
fn a_statement_higher_than_the_window_goes_on() {
    let mut terminal = Terminal::open("lines-high");
    terminal.wait_for_prompt();
    terminal.keys.write_all(b"SELECT 0").unwrap();
    // (the window has 24 rows)
    for _ in 1..22 {
        terminal.keys.write_all(b"\r+ 1").unwrap();
    }
    terminal.keys.write_all(b"\r").unwrap();
    terminal.enter("+ 21 AS a;");
    terminal.wait_for("│    42 │");
    assert!(
        terminal.history().contains("+ 1\\n+ 21 AS a;"),
        "{}",
        terminal.history()
    );
    terminal.quit();
}
