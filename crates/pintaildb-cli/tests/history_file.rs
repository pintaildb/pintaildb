//! What a terminal session leaves in the history file.
#![cfg(unix)]

mod terminal;

use terminal::Terminal;

#[test]
fn commands_with_a_secret_stay_out_of_the_file() {
    // (`true` leaves the text as it is)
    let mut terminal = Terminal::open_with("history-file", &[("PINTAILDB_EDITOR", "true")]);
    terminal.shown_by("SELECT 'first';");
    terminal.shown_by("CREATE SECRET s (TYPE s3, KEY_ID 'a', SECRET 'hidden-1');");
    // over several lines
    terminal.shown_by("SELECT 1 AS a WHERE 'x' =");
    terminal.shown_by("'postgres://me:hidden-2@host/db';");
    // back from the editor
    terminal.enter(".edit");
    terminal.wait_for_prompt();
    terminal.wait_for("hidden-2@host/db';");
    std::io::Write::write_all(&mut terminal.keys, b"\r").unwrap();
    let listed = terminal.shown_by(".history");
    // the running shell still has them
    assert!(listed.contains("hidden-1") && listed.contains("hidden-2"), "{listed}");
    // one saved later does not bring them along
    terminal.shown_by("SELECT password_hash FROM users;");
    let saved = terminal.history();
    assert!(!saved.contains("hidden"), "{saved}");
    for kept in ["SELECT 'first';", ".history", "SELECT password_hash FROM users;"] {
        assert!(saved.lines().any(|line| line == kept), "{kept}: {saved}");
    }
    terminal.quit();
}

#[test]
fn what_is_in_the_file_stays() {
    let old = "#V2\nSELECT 1;\nSET s3_secret_access_key = 'old';\n";
    let mut terminal = Terminal::open("old-history");
    std::fs::write(terminal.folder.join("history"), old).unwrap();
    terminal.shown_by("SELECT 2;");
    let saved = terminal.history();
    assert!(saved.starts_with(old) && saved.contains("SELECT 2;"), "{saved}");
    terminal.quit();
}
