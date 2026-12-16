//! Where in a cell's SQL an error is, for the editor to mark.
//!
//! A query's error comes back from the engine with its place already written into the message, as the shell shows
//! it (`with_error_location`): the message, a blank line, `LINE n: ` and the line (cut to about 120 columns, with
//! `...` where cut), and a line of spaces and carets under the place. [`locate`] reads that back into a line and
//! column of the SQL and the message without it.

/// An error's place in the SQL, and its message without the `LINE` lines.
#[derive(Debug, PartialEq, Eq)]
pub struct Located {
    pub message: String,
    /// from 1
    pub line: usize,
    /// from 1, in characters
    pub column: usize,
    /// in UTF-16 code units from the start of the SQL, as the editor counts
    pub offset: usize,
    /// in UTF-16 code units; at least 1
    pub length: usize,
}

/// Reads the place out of `message`, an error of running `sql`; `None` when it has none (or it doesn't match `sql`).
pub fn locate(message: &str, sql: &str) -> Option<Located> {
    let at = message.rfind("\n\nLINE ")?;
    let rest = &message[at + "\n\nLINE ".len()..];
    let (number, rest) = rest.split_once(": ")?;
    let line: usize = number.parse().ok()?;
    let (rendered, carets) = rest.split_once('\n')?;
    let caret_start = carets.find('^')?;
    if !carets[..caret_start].bytes().all(|b| b == b' ') || !carets[caret_start..].bytes().all(|b| b == b'^') {
        return None;
    }
    let caret_count = carets.len() - caret_start;

    // the line of the SQL, as the engine counts lines: at \n, \r\n or a lone \r
    let normalized = sql.replace("\r\n", "\n").replace('\r', "\n");
    let source_line = normalized.split('\n').nth(line - 1)?;
    let indicator = "LINE ".len() + number.len() + ": ".len();
    let (begin, snippet) = match rendered.strip_prefix("...") {
        Some(snippet) if !source_line.starts_with("...") => (3, snippet),
        _ => (0, rendered),
    };
    let snippet = snippet
        .strip_suffix("...")
        .filter(|s| source_line.contains(*s))
        .unwrap_or(snippet);
    let render_start = if begin == 0 { 0 } else { source_line.find(snippet)? };
    // the carets count display columns from the start of the shown part, as the engine measures them: two for a
    // wide character (CJK, most emoji), none for a tab or a combining mark
    let width = caret_start.checked_sub(indicator + begin)?;
    let shown = &source_line[render_start..];
    let mut error_byte = shown.len();
    let mut columns = 0;
    for (i, c) in shown.char_indices() {
        // an error is at the start of a token, never at a character of no width (a tab before it)
        if columns >= width && char_width(c) > 0 {
            error_byte = i;
            break;
        }
        columns += char_width(c);
    }
    let error_byte = render_start + error_byte;
    let column = source_line[..error_byte].chars().count() + 1;
    let mut length_bytes = source_line.len() - error_byte;
    let mut covered = 0;
    for (i, c) in source_line[error_byte..].char_indices() {
        if covered >= caret_count {
            length_bytes = i;
            break;
        }
        covered += char_width(c).max(1);
    }

    // the offset in the SQL as given, \r\n counting as two
    let mut offset = 0;
    let mut current = 1;
    let mut chars = sql.char_indices().peekable();
    let mut line_start_byte = 0;
    while current < line {
        let (i, c) = chars.next()?;
        if c == '\n' || (c == '\r' && chars.peek().map(|&(_, n)| n) != Some('\n')) {
            current += 1;
            line_start_byte = i + 1;
        }
    }
    offset += sql[..line_start_byte].encode_utf16().count();
    offset += source_line[..error_byte].encode_utf16().count();
    let length = source_line[error_byte..error_byte + length_bytes]
        .encode_utf16()
        .count()
        .max(1);
    Some(Located {
        message: message[..at].to_string(),
        line,
        column,
        offset,
        length,
    })
}

/// The line and column (from 1, the column in characters) of `offset`, in UTF-16 units from the start of `sql`; lines
/// end at \n, \r\n or a lone \r, as the engine counts them.
pub fn line_and_column(sql: &str, offset: usize) -> (usize, usize) {
    let mut line = 1;
    let mut column = 1;
    let mut at = 0;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if at >= offset {
            break;
        }
        at += c.len_utf16();
        if c == '\n' || (c == '\r' && chars.peek() != Some(&'\n')) {
            line += 1;
            column = 1;
        } else if c != '\r' {
            column += 1;
        }
    }
    (line, column)
}

/// The columns `c` takes where the engine shows a line of SQL under its error.
fn char_width(c: char) -> usize {
    let mut buffer = [0u8; 4];
    pintaildb_common::render_width::render_width(c.encode_utf8(&mut buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_on_the_second_line() {
        let sql = "SELECT 1;\nSELECT nope FROM range(1)";
        let message = "Referenced column \"nope\" not found!\n\nLINE 2: SELECT nope FROM range(1)\n               ^^^^";
        let located = locate(message, sql).unwrap();
        assert_eq!(located.message, "Referenced column \"nope\" not found!");
        assert_eq!(
            (located.line, located.column, located.offset, located.length),
            (2, 8, 17, 4)
        );
    }

    #[test]
    fn a_line_cut_at_its_start() {
        let sql = format!("SELECT {} FROM t WHERE nope = 1", "a, ".repeat(40));
        let shown = &sql[60..];
        let message = format!(
            "Bad!\n\nLINE 1: ...{shown}\n{}^",
            " ".repeat("LINE 1: ...".len() + shown.find("nope").unwrap())
        );
        let located = locate(&message, &sql).unwrap();
        assert_eq!(located.column, sql.find("nope").unwrap() + 1);
        assert_eq!(located.offset, sql.find("nope").unwrap());
    }

    #[test]
    fn crlf_and_wide_text() {
        let sql = "SELECT 'é';\r\nSELECT nope";
        let message = "Bad!\n\nLINE 2: SELECT nope\n               ^";
        let located = locate(message, sql).unwrap();
        assert_eq!((located.line, located.column), (2, 8));
        assert_eq!(located.offset, "SELECT 'é';\r\n".encode_utf16().count() + 7);
    }

    #[test]
    fn wide_characters_and_tabs() {
        // the engine's carets, as `with_error_location` draws them, for each
        for (sql, at) in [
            ("SELECT '日本語日本語', nope", "nope"),
            ("SELECT '🦆🦆', nope", "nope"),
            ("\tnope", "nope"),
            ("SELECT\t\tnope", "nope"),
        ] {
            let position = sql.find(at).unwrap();
            let mut error = pintaildb::Error::new(pintaildb::ErrorKind::Binder, "Bad!");
            error.position = Some(position);
            error.length = at.len();
            let message = pintaildb::with_error_location(&error, sql).message;
            let located = locate(&message, sql).unwrap_or_else(|| panic!("{sql:?}: {message}"));
            assert_eq!(located.offset, sql[..position].encode_utf16().count(), "{sql:?}");
            assert_eq!(located.length, at.len(), "{sql:?}");
            assert_eq!(located.column, sql[..position].chars().count() + 1, "{sql:?}");
        }
    }

    #[test]
    fn no_place() {
        assert_eq!(locate("Catalog Error: Table x does not exist", "SELECT * FROM x"), None);
    }
}
