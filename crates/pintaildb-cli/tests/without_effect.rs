//! At the prompt, a dot command that does nothing says so.
#![cfg(unix)]

mod terminal;

use terminal::Terminal;

#[test]
fn a_command_without_effect_says_so() {
    let mut terminal = Terminal::open("without-effect");
    terminal.enter(".binary on");
    terminal.wait_for(".binary has no effect in this version");
    terminal.enter(".maxbytes 100");
    terminal.wait_for(".maxbytes has no effect in this version");
    // Tab doesn't offer .binary, so it takes the other command that starts so
    terminal.enter(".b\t off");
    // (the line editor moves the cursor between the two)
    terminal.wait_for(".bail");
    terminal.wait_for(" off");
    terminal.quit();
}
