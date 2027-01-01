//! The prompt in a terminal.
#![cfg(unix)]

mod terminal;

use std::io::Write;
use terminal::Terminal;

/// Types `line` at the prompt that is shown, and waits until `prompt` is the next one.
fn leads_to(terminal: &mut Terminal, line: &str, prompt: &str) {
    terminal.keys.write_all(format!("{line}\r").as_bytes()).unwrap();
    terminal.wait_for_prompt();
    // the line editor clears the line, then writes the prompt
    terminal.wait_for(&format!("\u{1b}[K{prompt}\r"));
}

#[test]
fn it_shows_the_database_and_the_transaction() {
    let mut terminal = Terminal::open("prompt");
    terminal.wait_for_prompt();
    for (line, prompt) in [
        ("CREATE TABLE t(i INT PRIMARY KEY);", "memory> "),
        ("ATTACH 'shop.db';", "memory> "),
        ("USE shop;", "shop> "),
        ("CREATE SCHEMA sales; USE shop.sales;", "shop.sales> "),
        ("USE shop; BEGIN;", "shop*> "),
        ("SELECT", "‣ "),
        ("error('x');", "shop!> "),
        ("ROLLBACK;", "shop> "),
        (".prompt '{setting:current_schema}> ' '| '", "main> "),
        ("SELECT", "| "),
        ("1;", "main> "),
        (".prompt '{sql:SELECT 6 * 7}{sql:FROM nothing} '", "42#ERROR "),
        // the user's transaction does not end with the prompt's query
        ("BEGIN;", "42#ERROR "),
        (
            ".prompt '{setting:transaction}{max_length:12}0123456789abc'",
            "*012345...> ",
        ),
        (".prompt '{'", "*012345...> "),
        (".prompt 'D '", "D "),
    ] {
        leads_to(&mut terminal, line, prompt);
    }
}
