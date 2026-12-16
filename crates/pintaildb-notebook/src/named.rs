//! A named cell: its last statement, a query, is also kept as a temporary view of that name on the notebook's
//! connection, so a later cell reads its rows with `FROM name`.
//!
//! The cell runs as one script, in its turn, as any other: the statements before the last, then
//! `CREATE OR REPLACE TEMPORARY VIEW name AS last`, then the last again for the rows shown. (The view comes after the
//! statements before it, which may make what it reads; the rows shown are the query's own, not read through the view.)
//! An error's place in the script is moved back to its place in the cell's SQL.

use crate::location::Located;

/// The longest name taken.
pub const MAX_NAME: usize = 63;

/// Refuses a name that isn't a plain SQL name: a letter or `_`, then letters, digits or `_`.
pub fn check_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let plain = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !plain || name.len() > MAX_NAME {
        return Err(format!(
            "{name:?} is not a name for a cell: letters, digits and _, not starting with a digit, at most {MAX_NAME}"
        ));
    }
    Ok(())
}

/// The script a named cell runs, and where each part of it came from in the cell.
#[derive(Debug)]
pub struct Script {
    pub text: String,
    /// the script's parts in order: where each starts in the script and its length (UTF-16 units), and where it
    /// starts in the cell's SQL, `None` for what the cell didn't write
    parts: Vec<(usize, usize, Option<usize>)>,
}

impl Script {
    /// Makes the script of `sql` whose last statement, `last` (as [`crate::explore::last_statement`] gives it),
    /// becomes view `name`; `forget` is a view an earlier name of the cell made, dropped first. `None` when `last`
    /// isn't found in `sql` as written.
    pub fn new(sql: &str, last: &str, name: &str, forget: Option<&str>) -> Option<Script> {
        let start = sql.rfind(last)?;
        let mut script = Script {
            text: String::new(),
            parts: Vec::new(),
        };
        if let Some(old) = forget.filter(|old| *old != name && check_name(old).is_ok()) {
            script.push(&format!("DROP VIEW IF EXISTS temp.main.\"{old}\";\n"), None);
        }
        let utf16 = |s: &str| s.encode_utf16().count();
        script.push(&sql[..start], Some(0));
        script.push(&format!("CREATE OR REPLACE TEMPORARY VIEW \"{name}\" AS\n"), None);
        script.push(last, Some(utf16(&sql[..start])));
        script.push(";\n", None);
        script.push(&sql[start..], Some(utf16(&sql[..start])));
        Some(script)
    }

    /// `sql` as it is, after dropping view `old`, which the cell made before it lost its name.
    pub fn forgetting(sql: &str, old: &str) -> Option<Script> {
        check_name(old).ok()?;
        let mut script = Script {
            text: String::new(),
            parts: Vec::new(),
        };
        script.push(&format!("DROP VIEW IF EXISTS temp.main.\"{old}\";\n"), None);
        script.push(sql, Some(0));
        Some(script)
    }

    /// `sql` as it is, to [`Script::prepend`] to.
    pub fn plain(sql: &str) -> Script {
        let mut script = Script {
            text: String::new(),
            parts: Vec::new(),
        };
        script.push(sql, Some(0));
        script
    }

    /// Puts `text`, which the cell didn't write, before the script.
    pub fn prepend(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let len = text.encode_utf16().count();
        for part in &mut self.parts {
            part.0 += len;
        }
        self.parts.insert(0, (0, len, None));
        self.text.insert_str(0, text);
    }

    fn push(&mut self, text: &str, from: Option<usize>) {
        if text.is_empty() {
            return;
        }
        let at = self.text.encode_utf16().count();
        self.parts.push((at, text.encode_utf16().count(), from));
        self.text.push_str(text);
    }

    /// `located`, a place in the script, as the place in `sql` it came from; a place in what the cell didn't write is
    /// put at the start of its last statement.
    pub fn locate_in_cell(&self, located: Located, sql: &str) -> Located {
        let offset = located.offset;
        let mut moved = None;
        for &(at, len, from) in &self.parts {
            if offset >= at && offset < at + len.max(1) {
                moved = Some(match from {
                    Some(from) => from + (offset - at),
                    None => self.last_start(),
                });
                break;
            }
        }
        let offset = moved.unwrap_or_else(|| self.last_start());
        let (line, column) = crate::location::line_and_column(sql, offset);
        Located {
            message: located.message,
            line,
            column,
            offset,
            length: located.length,
        }
    }

    /// Where the last statement starts in the cell's SQL.
    fn last_start(&self) -> usize {
        self.parts.iter().rev().find_map(|&(_, _, from)| from).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain() {
        for good in ["sales", "_x", "Q1_2026"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "1st", "a b", "a\"b", "é", &"x".repeat(64)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_script_makes_the_view_after_the_statements_before_it() {
        let sql = "CREATE TABLE t AS SELECT 1 a;\nSELECT a FROM t; -- done";
        let script = Script::new(sql, "SELECT a FROM t", "first", Some("old")).unwrap();
        assert_eq!(
            script.text,
            "DROP VIEW IF EXISTS temp.main.\"old\";\nCREATE TABLE t AS SELECT 1 a;\nCREATE OR REPLACE TEMPORARY VIEW \
             \"first\" AS\nSELECT a FROM t;\nSELECT a FROM t; -- done"
        );
    }

    #[test]
    fn a_place_in_the_script_is_moved_to_the_cell() {
        let sql = "SELECT 1;\nSELECT nope FROM t";
        let script = Script::new(sql, "SELECT nope FROM t", "v", None).unwrap();
        let place = |offset| Located {
            message: String::new(),
            line: 0,
            column: 0,
            offset,
            length: 4,
        };
        // `nope` in the view's copy of the statement, and in the statement itself
        for copy in [script.text.find("nope").unwrap(), script.text.rfind("nope").unwrap()] {
            let moved = script.locate_in_cell(place(copy), sql);
            assert_eq!((moved.offset, moved.line, moved.column), (17, 2, 8));
        }
        // in the statement before: as it is
        assert_eq!(script.locate_in_cell(place(7), sql).offset, 7);
        // in the CREATE VIEW the cell didn't write: the start of its last statement
        let header = script.text.find("CREATE").unwrap();
        assert_eq!(script.locate_in_cell(place(header + 3), sql).offset, 10);
    }

    #[test]
    fn a_place_after_what_is_put_first_moves_back() {
        let sql = "SELECT 1;\nSELECT nope";
        let mut script = Script::plain(sql);
        script.prepend("SET VARIABLE p = 1;\n");
        let place = Located {
            message: String::new(),
            line: 0,
            column: 0,
            offset: script.text.find("nope").unwrap(),
            length: 4,
        };
        assert_eq!(script.locate_in_cell(place, sql).offset, 17);
    }
}
