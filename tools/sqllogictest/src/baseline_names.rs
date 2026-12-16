//! The C++ baseline's tests call its functions and expect its messages by the baseline's own names
//! (its system functions, its C API, its product name); PintailDB has renamed them. The map is
//! `tools/sqllogictest/names.tsv`: before a test runs on pintail, the names it lists are
//! replaced by PintailDB's in the test's SQL, its expected errors and its expected results.
//!
//! What stays as it is:
//! - a word inside a path (a run of name characters, `.`, `-` and `/` that has a `/` in it): it
//!   names a file of the checkout or one the test writes itself. Not the suffix of an extension file
//!   (`.<name>_extension`), which is the engine's, nor the files the engine names itself, such as the
//!   `<name>_log_entries.csv` that file log storage writes in the directory it is given;
//! - the product name on its own, written as a value: in a string literal of the SQL, or in an
//!   expected result (`SELECT 'name'`, the `created_by` of a Parquet file the baseline wrote). Only
//!   names made with it (`<name>_tables`) are values that come from the engine. One value names the
//!   engine all the same: the `<name>:` prefix of a path, which ATTACH reads as the type of the
//!   database (`DBPathAndType::ExtractExtensionPrefix`); at the start of a string literal it is
//!   replaced, as is `^<name>/` there, a pattern of the user agent (`<name>/<version>`). So is a literal that is the product name alone and the value of a name that ends in
//!   `type` (`TYPE '<name>'`, `db_type = '<name>'`, `'attached_db_type': '<name>'`): it is the
//!   storage type of a database. And in the expected result of a query that reads the user name
//!   (`user`, `current_user`, `session_user`, or a column such as `viewowner`), a value that is the
//!   product name alone is that user name, which is the product name of the engine.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

const NAMES: &str = include_str!("../names.tsv");

/// The files the engine writes under names of its own, in a directory the test gives (`FileLogStorage`).
const ENGINE_FILES: &[&str] = &["duckdb_log_entries", "duckdb_log_contexts"];

fn names() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        NAMES
            .lines()
            .skip(1)
            .filter_map(|line| {
                let mut fields = line.split('\t');
                Some((fields.next()?, fields.next()?))
            })
            .filter(|(from, to)| !from.is_empty() && from != to)
            .collect()
    })
}

/// Which of the map's names a text has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Words {
    /// every name, the product name on its own too (SQL outside literals, error messages)
    All,
    /// only names made with the product name (values: results)
    Compound,
    /// as [`Words::Compound`], and the product name as the `<name>:` prefix the text starts with
    /// (string literals of the SQL)
    Literal,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn in_path(bytes: &[u8], start: usize, end: usize) -> bool {
    let part = |b: u8| is_word(b) || matches!(b, b'.' | b'-' | b'/');
    let mut s = start;
    while s > 0 && part(bytes[s - 1]) {
        s -= 1;
    }
    let mut e = end;
    while e < bytes.len() && part(bytes[e]) {
        e += 1;
    }
    bytes[s..e].contains(&b'/')
}

/// The start of a compound name the map lists (`<name>_ty` of `<name>_types`), as the input of
/// `sql_auto_complete` has it: the product prefix replaced as in the full name.
fn compound_prefix(word: &str) -> Option<String> {
    static PREFIX: OnceLock<Option<(&'static str, &'static str)>> = OnceLock::new();
    let (from_product, to_product) = (*PREFIX.get_or_init(|| {
        names()
            .iter()
            .find(|(_, to)| **to == "pintaildb")
            .map(|(from, to)| (*from, *to))
    }))?;
    let rest = word.strip_prefix(from_product)?.strip_prefix('_')?;
    let full = names().iter().find(|(from, to)| {
        from.len() > word.len()
            && from.starts_with(word)
            && to.strip_prefix(to_product).and_then(|t| t.strip_prefix('_')) == Some(&from[word.len() - rest.len()..])
    });
    full.map(|_| format!("{to_product}_{rest}"))
}

fn translate_into(text: &str, words: Words, out: &mut String) -> bool {
    let names = names();
    let bytes = text.as_bytes();
    let mut changed = false;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !is_word(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_word(bytes[i]) {
            i += 1;
        }
        let word = &text[start..i];
        // the suffix of an extension file is the engine's, wherever the file is and however it is written
        let suffix_at = start > 0 && bytes[start - 1] == b'.';
        if suffix_at && names.get(word.to_ascii_lowercase().as_str()) == Some(&"pintaildb_extension") {
            out.push_str(&text[copied..start]);
            out.push_str("pintaildb_extension");
            copied = i;
            changed = true;
            continue;
        }
        // a name written in capitals, as EXPLAIN prints a function, is the map's name in capitals
        let to = match names.get(word) {
            Some(to) => Cow::Borrowed(*to),
            None if word.bytes().any(|b| b.is_ascii_uppercase()) && !word.bytes().any(|b| b.is_ascii_lowercase()) => {
                match names.get(word.to_ascii_lowercase().as_str()) {
                    Some(to) => Cow::Owned(to.to_ascii_uppercase()),
                    None => continue,
                }
            }
            None => match compound_prefix(word) {
                Some(to) => Cow::Owned(to),
                None => continue,
            },
        };
        // `^<name>/` at the start of a literal is a pattern of the user agent, not a path
        let user_agent = words == Words::Literal && start == 1 && bytes[0] == b'^' && bytes.get(i) == Some(&b'/');
        let value = match words {
            Words::All => false,
            Words::Compound => true,
            // `<name>:` opens a path with a database type
            Words::Literal => !(user_agent || (start == 0 && bytes.get(i) == Some(&b':'))),
        };
        let engine_file = ENGINE_FILES.contains(&word) && bytes.get(i) == Some(&b'.');
        if (value && to.eq_ignore_ascii_case("pintaildb")) || (in_path(bytes, start, i) && !user_agent && !engine_file)
        {
            continue;
        }
        out.push_str(&text[copied..start]);
        out.push_str(&to);
        copied = i;
        changed = true;
    }
    out.push_str(&text[copied..]);
    changed
}

/// `text` with the baseline's names replaced by PintailDB's.
pub fn translate(text: &str, words: Words) -> Cow<'_, str> {
    let mut out = String::with_capacity(text.len());
    if translate_into(text, words, &mut out) {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// Whether `sql` reads the name of the user: `user`, `current_user` or `session_user`, or a column
/// whose name ends in `owner` (`pg_views.viewowner`, `pg_tables.tableowner`), outside string
/// literals.
pub fn reads_user_name(sql: &str) -> bool {
    sql.split('\'').step_by(2).any(|outside| {
        outside
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| {
                let word = word.to_ascii_lowercase();
                matches!(word.as_str(), "user" | "current_user" | "session_user") || word.ends_with("owner")
            })
    })
}

/// A line of a query's expected result with the baseline's names replaced ([`Words::Compound`]),
/// and, when the query reads the user name, the product name in a value of its own too.
pub fn translate_result(line: &str, user_name: bool) -> Cow<'_, str> {
    let line = translate(line, Words::Compound);
    if !user_name {
        return line;
    }
    let user = |cell: &str| {
        names()
            .get(cell)
            .copied()
            .filter(|to| to.eq_ignore_ascii_case("pintaildb"))
    };
    if !line.split('\t').any(|cell| user(cell).is_some()) {
        return line;
    }
    let cells: Vec<&str> = line.split('\t').map(|cell| user(cell).unwrap_or(cell)).collect();
    Cow::Owned(cells.join("\t"))
}

/// Whether `literal` (the text of a string literal, up to and with its closing quote) is the
/// product name alone, given as the value of a name ending in `type`: what precedes its opening
/// quote, `before`, ends in that name, perhaps quoted, then perhaps `=` or `:`.
fn is_storage_type(before: &str, literal: &str) -> bool {
    let body = literal.strip_suffix('\'').unwrap_or(literal);
    let to = names()
        .get(body)
        .or_else(|| names().get(body.to_ascii_lowercase().as_str()));
    if !to.is_some_and(|to| to.eq_ignore_ascii_case("pintaildb")) {
        return false;
    }
    let before = before.trim_end();
    let before = before.strip_suffix(['=', ':']).unwrap_or(before).trim_end();
    let before = before.strip_suffix('\'').unwrap_or(before);
    let name_start = before.bytes().rposition(|b| !is_word(b)).map_or(0, |p| p + 1);
    before[name_start..].to_ascii_lowercase().ends_with("type")
}

/// SQL text with the baseline's names replaced: all of them outside string literals, only
/// [`Words::Literal`] inside them.
pub fn translate_sql(sql: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(sql.len());
    let mut changed = false;
    let mut rest = sql;
    let mut quoted = false;
    while !rest.is_empty() {
        // a literal ends at the next quote; `''` inside it is two literals back to back, the same here
        let end = rest.find('\'').map_or(rest.len(), |p| p + 1);
        let (part, tail) = rest.split_at(end);
        let words = if !quoted {
            Words::All
        } else if is_storage_type(&out[..out.len() - 1], part) {
            // the product name as a storage type names the engine
            Words::All
        } else {
            Words::Literal
        };
        changed |= translate_into(part, words, &mut out);
        if part.ends_with('\'') {
            quoted = !quoted;
        }
        rest = tail;
    }
    if changed { Cow::Owned(out) } else { Cow::Borrowed(sql) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The baseline's spelling of a PintailDB name, from the map itself, so this file names none.
    fn baseline(pintail: &str) -> &'static str {
        names()
            .iter()
            .find(|(_, to)| **to == pintail)
            .map(|(from, _)| *from)
            .unwrap()
    }

    #[test]
    fn sql_renames_names_but_not_paths_or_values() {
        let tables = baseline("pintaildb_tables");
        let product = baseline("pintaildb");
        let sql = format!(
            "SELECT {tables}.table_name, '{product}', '{tables}' FROM temp.{tables}() -- {product}\n\
             FROM 'data/{tables}.csv', '__TEST_DIR__/x.{product}'"
        );
        assert_eq!(
            translate_sql(&sql),
            format!(
                "SELECT pintaildb_tables.table_name, '{product}', 'pintaildb_tables' FROM temp.pintaildb_tables() -- pintaildb\n\
                 FROM 'data/{tables}.csv', '__TEST_DIR__/x.{product}'"
            )
        );
        assert!(matches!(translate_sql("SELECT 'it''s'"), Cow::Borrowed(_)));
    }

    #[test]
    fn a_user_agent_pattern_is_renamed() {
        let product = baseline("pintaildb");
        let sql = format!("SELECT regexp_matches(user_agent, '^{product}/.*'), '{product}/x'");
        assert_eq!(
            translate_sql(&sql),
            format!("SELECT regexp_matches(user_agent, '^pintaildb/.*'), '{product}/x'")
        );
    }

    #[test]
    fn a_file_the_engine_names_is_renamed_in_paths() {
        assert_eq!(
            translate("FROM '/tmp/logs/duckdb_log_entries.csv'", Words::Literal),
            "FROM '/tmp/logs/pintaildb_log_entries.csv'"
        );
        assert_eq!(
            translate("FROM '/tmp/duckdb_data.csv'", Words::Literal),
            "FROM '/tmp/duckdb_data.csv'"
        );
    }

    #[test]
    fn the_extension_file_suffix_is_renamed_in_paths() {
        let suffix = baseline("pintaildb_extension");
        let sql = format!("COPY t TO '__TEST_DIR__/name.{suffix}.info'; COPY t TO '__TEST_DIR__/{suffix}.csv'");
        assert_eq!(
            translate_sql(&sql),
            format!("COPY t TO '__TEST_DIR__/name.pintaildb_extension.info'; COPY t TO '__TEST_DIR__/{suffix}.csv'")
        );
        let upper = suffix.to_uppercase();
        assert_eq!(
            translate_sql(&format!("COPY t TO 'x.{upper}'")),
            "COPY t TO 'x.pintaildb_extension'"
        );
    }

    #[test]
    fn values_keep_the_product_name() {
        let tables = baseline("pintaildb_tables");
        let product = baseline("PintailDB");
        let text = format!("{product} version 1\t{tables}");
        assert_eq!(
            translate(&text, Words::Compound),
            format!("{product} version 1\tpintaildb_tables")
        );
        assert_eq!(translate(&text, Words::All), "PintailDB version 1\tpintaildb_tables");
    }

    #[test]
    fn attach_type_prefix_names_the_engine() {
        let product = baseline("pintaildb");
        let sql = format!("ATTACH '{product}:__TEST_DIR__/f.parquet' AS a");
        assert_eq!(translate_sql(&sql), "ATTACH 'pintaildb:__TEST_DIR__/f.parquet' AS a");
        // only as the prefix: elsewhere in a literal, and in results, it stays a value
        let kept = format!("SELECT 'x {product}:y', '{product}'");
        assert!(matches!(translate_sql(&kept), Cow::Borrowed(_)));
        let result = format!("{product}:x");
        assert_eq!(translate(&result, Words::Compound), result);
    }

    #[test]
    fn storage_type_values_name_the_engine() {
        let product = baseline("pintaildb");
        let capitals = product.to_ascii_uppercase();
        let sql = format!(
            "SET VARIABLE db_type='{capitals}'; ATTACH ':memory:' (TYPE '{product}');\n\
             SELECT MAP {{'attached_db_type': '{product}'}}"
        );
        assert_eq!(
            translate_sql(&sql),
            "SET VARIABLE db_type='PINTAILDB'; ATTACH ':memory:' (TYPE 'pintaildb');\n\
             SELECT MAP {'attached_db_type': 'pintaildb'}"
        );
        // as data, and next to other text, it stays a value
        let kept = format!("INSERT INTO t VALUES ('{product}'); SELECT 'type', '{product}', typeof('{product} x')");
        assert!(matches!(translate_sql(&kept), Cow::Borrowed(_)));
    }

    #[test]
    fn user_names_in_results() {
        let product = baseline("pintaildb");
        assert!(reads_user_name("SELECT CURRENT_USER"));
        assert!(reads_user_name(
            "SELECT viewname, viewowner FROM pg_views WHERE viewname='v1'"
        ));
        assert!(!reads_user_name("SELECT 'user', name FROM t"));
        let line = format!("v1\t{product}");
        assert_eq!(translate_result(&line, true), "v1\tpintaildb");
        assert_eq!(translate_result(&line, false), line);
        // only a value of its own
        let line = format!("{product} x\t{product}s");
        assert_eq!(translate_result(&line, true), line);
    }

    #[test]
    fn starts_of_compound_names() {
        let types = baseline("pintaildb_types");
        let start = &types[..types.len() - 3];
        assert_eq!(
            translate_sql(&format!("SELECT * FROM f('call {start}')")),
            "SELECT * FROM f('call pintaildb_ty')"
        );
        // a word that starts no listed name stays as it is
        let product = baseline("pintaildb");
        let other = format!("{product}_zzz");
        assert_eq!(translate(&other, Words::Compound), other);
    }

    #[test]
    fn names_in_capitals() {
        let types = baseline("pintaildb_types").to_ascii_uppercase();
        assert_eq!(
            translate(&format!("Function: {types}"), Words::Compound),
            "Function: PINTAILDB_TYPES"
        );
    }
}
