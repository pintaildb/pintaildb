//! What the shell answers to `exit` or `help` typed without the dot, as other shells know them.

/// What someone wants who types a word like these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wish {
    Leave,
    Help,
}

/// The wish that `line` is, when it is nothing else. No SQL statement starts with one of these.
fn wish(line: &str) -> Option<Wish> {
    let word = line.trim().trim_end_matches(';').trim_end().to_lowercase();
    match word.as_str() {
        "exit" | "quit" | "exit()" | "quit()" | "\\q" => Some(Wish::Leave),
        "help" | "help()" | "\\?" | "\\h" => Some(Wish::Help),
        _ => None,
    }
}

/// The hint for `line` at an empty prompt: the line is no SQL and is dropped.
pub fn hint(line: &str) -> Option<&'static str> {
    Some(match wish(line)? {
        Wish::Leave => "Type .exit or press Ctrl+D to leave the shell.",
        Wish::Help => "Type .help for the commands of the shell, or .help shortcuts for its keys.",
    })
}

/// The hint for `line` in an unfinished statement, where dot commands do not work either. The line stays a part of the
/// statement, as it can be the name of a column.
pub fn hint_in_statement(line: &str) -> Option<&'static str> {
    let line = line.trim();
    Some(match wish(line.strip_prefix('.').unwrap_or(line))? {
        Wish::Leave => {
            "The statement is not finished: end it with ; or drop it with Ctrl+C. Then .exit leaves the shell."
        }
        Wish::Help => {
            "The statement is not finished: end it with ; or drop it with Ctrl+C. Then .help shows the commands."
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_of_other_shells_get_a_hint() {
        for line in ["exit", " EXIT ; ", "quit;", "quit()", "\\q"] {
            assert!(hint(line).unwrap().contains(".exit"), "{line}");
        }
        for line in ["help", "Help;", "\\?", "\\h"] {
            assert!(hint(line).unwrap().contains(".help"), "{line}");
        }
    }

    #[test]
    fn sql_and_dot_commands_get_none() {
        for line in [
            "",
            ";",
            ".exit",
            ".help",
            "exit 1",
            "help me",
            "select exit",
            "exit\nselect 1;",
            "-- exit",
        ] {
            assert_eq!(hint(line), None, "{line}");
        }
    }

    #[test]
    fn an_unfinished_statement_is_named() {
        for line in ["exit", ".exit", ".quit", "  .help  ", "help"] {
            assert!(hint_in_statement(line).unwrap().contains("not finished"), "{line}");
        }
        for line in ["from exit", ".tables", ", help", "exit,", ""] {
            assert_eq!(hint_in_statement(line), None, "{line}");
        }
    }
}
