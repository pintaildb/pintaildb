//! The suggestion shown in grey after the cursor: the rest of the last command in the history that starts with what is
//! typed.

use rustyline::{
    Cmd, ConditionalEventHandler, Event, EventContext, EventHandler, KeyCode, KeyEvent, Modifiers, RepeatCount,
};

/// Fewer characters than this fit too many commands.
const TYPED: usize = 2;
/// The most characters shown of a suggestion.
const SHOWN: usize = 160;

/// The rest of a command: all of it is taken over, and the start of its first line is shown.
#[derive(Debug, PartialEq, Eq)]
pub struct Suggestion {
    rest: String,
    shown: String,
}

impl rustyline::hint::Hint for Suggestion {
    fn display(&self) -> &str {
        &self.shown
    }

    fn completion(&self) -> Option<&str> {
        Some(&self.rest)
    }
}

/// What a command with a password, a key or a signed link has in it.
const PRIVATE_WORDS: [&str; 11] = [
    "secret",
    "password",
    "passwd",
    "pwd",
    "token",
    "credential",
    "signature",
    "sig=",
    "api_key",
    "access_key",
    "accountkey",
];

/// Whether `command` may hold a password or a key, which should not come up on the screen again by itself.
fn may_be_private(command: &str) -> bool {
    let lower = command.to_lowercase();
    // `postgres://user:password@host/db`; a password may have a slash in it
    let has_login = |rest: &str| {
        let address = rest.split(|c: char| c.is_whitespace() || c == '\'' || c == '"').next();
        address.is_some_and(|address| address.contains('@'))
    };
    PRIVATE_WORDS.iter().any(|word| lower.contains(word)) || lower.split("://").skip(1).any(has_login)
}

/// The suggestion for `line`, which follows the lines `pending` of its statement. `history` gives the newest command
/// first.
pub fn suggestion<'h>(history: impl Iterator<Item = &'h str>, pending: &str, line: &str) -> Option<Suggestion> {
    // the history has statements without the spaces before them
    let typed = format!("{pending}{line}");
    let typed = typed.trim_start();
    if typed.chars().count() < TYPED {
        return None;
    }
    let rest = history
        .filter_map(|command| Some((command, command.strip_prefix(typed)?)))
        .find(|(command, rest)| !rest.trim().is_empty() && !may_be_private(command))?
        .1;
    let first_line = rest.lines().next().unwrap_or_default();
    let mut shown: String = first_line.chars().take(SHOWN).collect();
    if shown.len() < rest.trim_end().len() {
        shown.push_str(" …");
    }
    Some(Suggestion {
        rest: rest.to_string(),
        shown,
    })
}

/// The first word of `rest`, with the spaces before it.
fn first_word(rest: &str) -> &str {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let start = rest.find(|c: char| !c.is_whitespace()).unwrap_or(rest.len());
    let word = &rest[start..];
    let end = match word.find(|c| !is_word(c)) {
        // a sign on its own
        Some(0) => word.chars().next().map_or(0, char::len_utf8),
        Some(end) => end,
        None => word.len(),
    };
    &rest[..start + end]
}

/// Takes the suggestion over, or its first word, when the cursor is at the end of the input. Elsewhere the key does
/// what it always does. (rustyline itself does this for Right.)
struct Take {
    word: bool,
}

impl ConditionalEventHandler for Take {
    fn handle(&self, _: &Event, _: RepeatCount, _: bool, ctx: &EventContext) -> Option<Cmd> {
        if ctx.pos() < ctx.line().len() {
            return None;
        }
        let rest = ctx.hint_text()?;
        Some(if self.word {
            Cmd::Insert(1, first_word(rest).to_string())
        } else {
            Cmd::CompleteHint
        })
    }
}

/// Binds the keys that take a suggestion over.
pub fn bind_keys<H: rustyline::Helper, I: rustyline::history::History>(editor: &mut rustyline::Editor<H, I>) {
    let keys = [
        (KeyEvent(KeyCode::End, Modifiers::NONE), false),
        (KeyEvent::ctrl('E'), false),
        (KeyEvent::ctrl('F'), false),
        (KeyEvent::alt('f'), true),
        (KeyEvent(KeyCode::Right, Modifiers::ALT), true),
        (KeyEvent(KeyCode::Right, Modifiers::CTRL), true),
    ];
    for (key, word) in keys {
        editor.bind_sequence(key, EventHandler::Conditional(Box::new(Take { word })));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HISTORY: [&str; 5] = [
        ".mode csv",
        "SELECT *\nFROM orders\nWHERE id < 3;",
        "select 1;",
        "select 1;  ",
        "select sum(amount) from orders;",
    ];

    fn suggested(pending: &str, line: &str) -> Option<(String, String)> {
        suggestion(HISTORY.into_iter(), pending, line).map(|found| (found.rest, found.shown))
    }

    fn pair(rest: &str, shown: &str) -> Option<(String, String)> {
        Some((rest.to_string(), shown.to_string()))
    }

    #[test]
    fn the_newest_command_that_goes_on_is_suggested() {
        assert_eq!(suggested("", "sel"), pair("ect 1;", "ect 1;"));
        assert_eq!(
            suggested("", "select s"),
            pair("um(amount) from orders;", "um(amount) from orders;")
        );
        assert_eq!(suggested("", "  .mo"), pair("de csv", "de csv"));
        // the whole command is typed already
        assert_eq!(suggested("", "select 1;"), None);
    }

    #[test]
    fn nothing_is_suggested_for_other_or_hardly_any_text() {
        for line in ["", "s", "  ", "delete", "select 2"] {
            assert_eq!(suggested("", line), None, "{line:?}");
        }
    }

    #[test]
    fn only_the_first_line_of_the_rest_is_shown() {
        let rest = " *\nFROM orders\nWHERE id < 3;";
        assert_eq!(suggested("", "SELECT"), pair(rest, " * …"));
        assert_eq!(
            suggested("SELECT *\n", "FROM o"),
            pair("rders\nWHERE id < 3;", "rders …")
        );
        assert_eq!(
            suggested("SELECT *\nFROM orders\n", "WH"),
            pair("ERE id < 3;", "ERE id < 3;")
        );
    }

    #[test]
    fn a_long_line_is_cut_where_it_is_shown_only() {
        let long = format!("select '{}';", "é".repeat(1000));
        let found = suggestion([long.as_str()].into_iter(), "", "select").unwrap();
        assert_eq!(found.shown.chars().count(), SHOWN + 2);
        assert_eq!(format!("select{}", found.rest), long);
    }

    #[test]
    fn commands_with_passwords_are_not_suggested() {
        let history = [
            "CREATE SECRET s (TYPE s3, KEY_ID 'a', SECRET 'b');",
            "ATTACH 'host=h Password=x' AS pg;",
            "CREATE TABLE t(i INT);",
        ];
        let found = |line| suggestion(history.into_iter(), "", line).map(|found| found.rest);
        assert_eq!(found("CREATE").as_deref(), Some(" TABLE t(i INT);"));
        assert_eq!(found("ATTACH"), None);

        for private in [
            "ATTACH 'postgres://user:pass@host/db' AS pg;",
            "ATTACH 'postgres://user:pa/ss@host/db' AS pg;",
            "FROM 'https://a.org/x.csv', 'https://user:pass@b.org/y.csv';",
            "ATTACH 'host=h passwd=x' AS my;",
            "ATTACH 'Server=h;Pwd=x' AS my;",
            "SET s3_session_token = 'x';",
            "FROM t(credentials = 'x');",
            "FROM 'https://b.s3.amazonaws.com/a?X-Amz-Signature=1f';",
            "FROM 'https://a.blob.core.windows.net/c/f?sv=1&sig=1f';",
            "SET api_key = 'x';",
            "SET s3_access_key_id = 'x';",
            "SET azure = 'AccountName=a;AccountKey=x';",
        ] {
            assert!(may_be_private(private), "{private}");
        }
        for public in [
            "FROM 'https://a.org/x.csv' WHERE mail = 'me@b.org';",
            "SELECT 'me@b.org', key FROM 's3://bucket/x.parquet';",
        ] {
            assert!(!may_be_private(public), "{public}");
        }
    }

    #[test]
    fn a_word_is_taken_with_the_spaces_before_it() {
        assert_eq!(first_word(" from orders"), " from");
        assert_eq!(first_word("ect 1;"), "ect");
        assert_eq!(first_word("(amount)"), "(");
        assert_eq!(first_word(";"), ";");
        assert_eq!(first_word("été "), "été");
        assert_eq!(first_word(""), "");
    }
}
