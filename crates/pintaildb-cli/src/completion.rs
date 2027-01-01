// Ported from cpp-baseline/tools/shell/shell.cpp (linenoise_completion) and
// cpp-baseline/tools/shell/linenoise/linenoise.cpp (TabComplete, CompleteLine) @ rust-port-baseline
//
//! Tab completion: a dot command completes from the command table, SQL from `sql_auto_complete`
//! on the shell's own connection.
//!
//! rustyline's `List` completion mode plays linenoise's `CompleteLine`: a clear winner (the best
//! score is not tied) is accepted at once, and the next Tab completes again from there; with
//! ties, Tab extends the line to the candidates' common prefix, and a second Tab lists them
//! (linenoise cycles through them in place instead).

use crate::ranking::Kind;
use crate::renderers::quoted_string;
use pintaildb::Connection;

/// One row of `sql_auto_complete`, or a dot command (`linenoiseAddCompletion`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// the text that replaces the line from `start` to the cursor
    pub text: String,
    /// byte offset in the line where the completed word starts
    pub start: usize,
    pub score: u64,
    /// the character the completion ends with (a space after a keyword, `/` after a directory,
    /// a closing quote): when the line already has it right after the cursor, it is not added
    /// again
    pub extra_char: Option<char>,
    /// what the list shows beside the text: a column's type, or what the suggestion is
    pub label: String,
}

/// `linenoise_completion`: the completions for `line`, the input up to the cursor, best first.
pub fn completions(conn: Option<&mut Connection>, mut reader: Option<&mut Connection>, line: &str) -> Vec<Completion> {
    if line.starts_with('.') {
        if line.contains(' ') {
            return crate::context_completion::command_arguments(conn, line);
        }
        return crate::commands::metadata_completions(line)
            .into_iter()
            .map(|text| Completion {
                text,
                start: 0,
                score: 0,
                extra_char: None,
                label: String::new(),
            })
            .collect();
    }
    if line.starts_with('#') {
        return Vec::new();
    }
    let Some(conn) = conn else {
        return Vec::new();
    };
    let columns = crate::context_completion::columns_of_context(conn, reader.as_deref_mut(), line);
    if !columns.is_empty() {
        return columns;
    }
    let Ok(result) = conn.query(&format!(
        "CALL sql_auto_complete({}, max_suggestion_count => 5000)",
        quoted_string(line)
    )) else {
        return Vec::new();
    };
    let text = |column: usize, row: usize| {
        let value = result.value(column, row);
        if value.is_null() {
            None
        } else {
            value.try_to_string().ok()
        }
    };
    let mut found: Vec<(Kind, Completion)> = (0..result.row_count())
        .filter_map(|row| {
            let start = text(1, row)?.parse::<usize>().ok()?;
            // `sql_auto_complete` counts bytes; a start inside a character would split it
            if !line.is_char_boundary(start.min(line.len())) {
                return None;
            }
            let extra = text(4, row).unwrap_or_default();
            let mut chars = extra.chars();
            let extra_char = match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            };
            let completion = Completion {
                text: text(0, row)?,
                start: start.min(line.len()),
                score: text(3, row).and_then(|s| s.parse().ok()).unwrap_or(0),
                extra_char,
                label: String::new(),
            };
            Some((Kind::new(&text(2, row)?), completion))
        })
        .collect();
    // (a file is read for its columns only where one may be written)
    let in_expression = found
        .iter()
        .any(|(kind, _)| matches!(kind, Kind::Column | Kind::Function));
    let known = crate::context_completion::known(conn, reader, line, in_expression);
    crate::context_completion::add_columns(&mut found, &known, line);
    crate::context_completion::find_user_tables(conn, &mut found);
    crate::ranking::rank(found, &known, line)
}

/// The completions Tab offers (`CompleteLine`): the best one alone when its score is not tied,
/// else all of them. Each is rewritten to start at the same offset, the smallest start.
pub fn offered(mut completions: Vec<Completion>, line: &str) -> (usize, Vec<Completion>) {
    let has_ties = completions.len() > 1 && completions[0].score == completions[1].score;
    if !has_ties {
        completions.truncate(1);
    }
    let start = completions.iter().map(|c| c.start).min().unwrap_or(line.len());
    for completion in &mut completions {
        completion.text = format!("{}{}", &line[start..completion.start], completion.text);
        completion.start = start;
    }
    (start, completions)
}

/// More completions than this are listed without their labels, to fit more of them on the screen.
const LABELED: usize = 60;

/// rustyline's candidate: listed by its text and its label, and inserted as its text.
pub struct Candidate {
    text: String,
    shown: String,
}

/// The candidates of the completions Tab offers, their labels below each other.
pub fn candidates(offered: Vec<Completion>) -> Vec<Candidate> {
    let width = |text: &str| crate::renderers::render_length(text);
    let widest = offered.iter().map(|c| width(&c.text)).max().unwrap_or(0);
    let labeled = offered.len() <= LABELED;
    offered
        .into_iter()
        .map(|completion| {
            let text = completion.text;
            let shown = if labeled && !completion.label.is_empty() {
                format!("{text}{}  {}", " ".repeat(widest - width(&text)), completion.label)
            } else {
                text.clone()
            };
            Candidate { text, shown }
        })
        .collect()
}

impl rustyline::completion::Candidate for Candidate {
    fn display(&self) -> &str {
        &self.shown
    }

    fn replacement(&self) -> &str {
        &self.text
    }
}

/// Where the inserted completion ends (`TabComplete`): after the cursor too when the line already
/// has the completion's extra character there, so `'file.parq|'` becomes `'file.parquet'|`
/// rather than `'file.parquet'|'`.
pub fn replaced_end(line: &str, pos: usize, completion: &Completion) -> usize {
    match completion.extra_char {
        Some(c) if completion.text.ends_with(c) && line[pos..].starts_with(c) => pos + c.len_utf8(),
        _ => pos,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completion(text: &str, start: usize, score: u64) -> Completion {
        Completion {
            text: text.into(),
            start,
            score,
            extra_char: None,
            label: String::new(),
        }
    }

    #[test]
    fn a_clear_winner_is_offered_alone() {
        let line = "SEL";
        let (start, offered) = offered(vec![completion("SELECT ", 0, 0), completion("SET ", 0, 2)], line);
        assert_eq!((start, offered), (0, vec![completion("SELECT ", 0, 0)]));
    }

    #[test]
    fn ties_are_all_offered_from_the_smallest_start() {
        let line = "select su";
        let (start, offered) = offered(
            vec![
                completion("substr", 7, 0),
                completion("\"sum\"", 6, 0),
                completion("x", 7, 5),
            ],
            line,
        );
        assert_eq!(start, 6);
        let texts: Vec<_> = offered.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, [" substr", "\"sum\"", " x"]);
    }

    #[test]
    fn an_extra_char_already_in_the_line_is_not_added_again() {
        let mut quoted = completion("'file.parquet'", 0, 0);
        quoted.extra_char = Some('\'');
        assert_eq!(replaced_end("'file.parq'", 10, &quoted), 11);
        assert_eq!(replaced_end("'file.parq", 10, &quoted), 10);
        assert_eq!(replaced_end("'file.parq'", 10, &completion("'file.parquet'", 0, 0)), 10);
    }

    #[test]
    fn dot_commands_complete_from_the_command_table() {
        let found = completions(None, None, ".sh");
        let texts: Vec<_> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, [".shell", ".show"]);
        assert!(completions(None, None, "# comment").is_empty());
    }

    fn connection() -> pintaildb::Connection {
        let db = pintaildb::Database::open_in_memory().unwrap();
        let mut conn = db.connect().unwrap();
        conn.query("CREATE TABLE my_table(my_column INTEGER, other_column VARCHAR)")
            .unwrap();
        conn
    }

    /// What one Tab inserts: the offered completions with their replacement range.
    fn tab(conn: &mut pintaildb::Connection, line: &str) -> (usize, Vec<Completion>) {
        offered(completions(Some(conn), None, line), line)
    }

    #[test]
    fn sql_without_a_connection_completes_nothing() {
        assert!(completions(None, None, "SEL").is_empty());
    }

    #[test]
    fn keywords_complete_in_the_case_of_the_prefix() {
        let mut conn = connection();
        let (start, found) = tab(&mut conn, "SEL");
        assert_eq!(start, 0);
        assert_eq!(found[0].text, "SELECT ");
        assert_eq!(found[0].extra_char, Some(' '));
        let (_, found) = tab(&mut conn, "sel");
        assert_eq!(found[0].text, "select ");
    }

    #[test]
    fn a_table_name_is_a_clear_winner() {
        let mut conn = connection();
        let line = "SELECT * FROM my_t";
        let (start, found) = tab(&mut conn, line);
        assert_eq!(start, "SELECT * FROM ".len());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "my_table");
    }

    #[test]
    fn columns_complete_after_select() {
        let mut conn = connection();
        let found = completions(Some(&mut conn), None, "SELECT my_col");
        assert_eq!(found[0].text, "my_column");
        assert_eq!(found[0].start, "SELECT ".len());
    }

    /// The texts one Tab offers for `line`, with two tables that share a prefix.
    fn listed(line: &str) -> Vec<String> {
        let mut conn = connection();
        conn.query("CREATE TABLE orders(id INTEGER, customer VARCHAR, amount DOUBLE)")
            .unwrap();
        conn.query("CREATE TABLE order_items(order_id INTEGER, sku VARCHAR)")
            .unwrap();
        tab(&mut conn, line).1.into_iter().map(|c| c.text).collect()
    }

    #[test]
    fn only_tables_are_offered_for_the_start_of_a_table() {
        for line in [
            "SELECT * FROM ord",
            "SELECT * FROM my_table JOIN ord",
            "DESCRIBE ord",
            "UPDATE ord",
        ] {
            assert_eq!(listed(line), ["orders", "order_items"], "{line}");
        }
    }

    #[test]
    fn an_empty_name_of_a_table_offers_the_tables_of_the_user() {
        assert_eq!(listed("SELECT * FROM "), ["my_table", "orders", "order_items"]);
    }

    #[test]
    fn tables_and_views_of_the_user_are_told_from_those_of_the_system() {
        let mut conn = connection();
        for sql in [
            "CREATE SCHEMA other",
            "CREATE TABLE other.elsewhere(i INTEGER)",
            "CREATE VIEW seen AS SELECT 1 AS one",
            "CREATE TEMP TABLE scratch(i INTEGER)",
            // also the name of a table function
            "CREATE TABLE summary(i INTEGER)",
        ] {
            conn.query(sql).unwrap();
        }
        let (_, found) = tab(&mut conn, "SELECT * FROM ");
        let mut tables: Vec<_> = found
            .iter()
            .filter(|c| c.label == "table")
            .map(|c| c.text.as_str())
            .collect();
        tables.sort_unstable();
        assert_eq!(tables, ["elsewhere", "my_table", "scratch", "seen", "summary"]);
        let (_, found) = tab(&mut conn, "SELECT * FROM seen WHERE ");
        assert_eq!((found[0].text.as_str(), found[0].label.as_str()), ("one", "integer"));
    }

    #[test]
    fn only_columns_are_offered_where_nothing_is_typed() {
        let all = listed("SELECT sum(");
        for column in ["amount", "customer", "sku", "my_column", "orders"] {
            assert!(all.iter().any(|text| text == column), "{column} in {all:?}");
        }
        assert!(all.len() < 15, "{all:?}");
    }

    #[test]
    fn columns_come_from_the_tables_of_the_query() {
        assert_eq!(listed("SELECT * FROM orders WHERE "), ["id", "customer", "amount"]);
        assert_eq!(listed("SELECT * FROM order_items WHERE s")[0], "sku");
        assert!(!listed("SELECT * FROM orders WHERE s").contains(&"sku".to_string()));
        // the columns of a CTE are not known, so all are offered
        assert!(listed("WITH c AS (SELECT 1) SELECT * FROM c WHERE ").contains(&"sku".to_string()));
    }

    #[test]
    fn keywords_and_functions_are_still_offered() {
        assert_eq!(listed("SELECT * FROM orders wh"), ["where "]);
        assert_eq!(listed("SELECT id fr"), ["from "]);
        assert_eq!(listed("SELECT * FROM orders or"), ["order "]);
        assert!(listed("SELECT * FROM orders WHERE ex").contains(&"exists ".to_string()));
        assert!(listed("SELECT ca").contains(&"case ".to_string()));
        assert!(listed("SELECT ca").contains(&"cast ".to_string()));
        assert!(listed("SELECT su").contains(&"sum".to_string()));
        assert!(listed("SELECT * FROM read_p").contains(&"read_parquet".to_string()));
        assert!(listed("SET thr").contains(&"threads".to_string()));
    }

    #[test]
    fn resembling_names_are_offered_when_none_starts_with_the_word() {
        assert_eq!(listed("SELECT * FROM orders WHERE amuont")[0], "amount");
    }

    #[test]
    fn a_tab_changes_nothing() {
        let mut conn = connection();
        conn.query("CREATE SEQUENCE numbers").unwrap();
        conn.query("INSERT INTO my_table VALUES (1, 'a'), (2, 'b')").unwrap();
        let state = |conn: &mut pintaildb::Connection| {
            let result = conn
                .query(
                    "SELECT (SELECT count(*) FROM my_table), (SELECT sum(my_column) FROM my_table), \
                     (SELECT count(*) FROM pintaildb_tables), (SELECT last_value FROM pintaildb_sequences())",
                )
                .unwrap();
            (0..4)
                .map(|column| result.value(column, 0).try_to_string().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let before = state(&mut conn);
        for line in [
            "DELETE FROM my_table; SEL",
            "DELETE FROM my_table WHERE ",
            "DROP TABLE my_t",
            "UPDATE my_table SET my_column = 5 WHERE my",
            "INSERT INTO my_table SELECT nextval('numbers'), ",
            "SELECT nextval('numbers') + my",
            "CREATE TABLE made AS SELECT my",
            "SELECT * FROM read_csv('nosuch.csv') WHERE ",
        ] {
            completions(Some(&mut conn), None, line);
            assert_eq!(state(&mut conn), before, "{line}");
        }
    }

    #[test]
    fn a_tab_does_not_wait_for_another_writer() {
        let db = pintaildb::Database::open_in_memory().unwrap();
        let (mut conn, mut writer) = (db.connect().unwrap(), db.connect().unwrap());
        conn.query("CREATE TABLE orders(id INTEGER, amount DOUBLE)").unwrap();
        writer.query("BEGIN").unwrap();
        writer.query("ALTER TABLE orders ADD COLUMN later INTEGER").unwrap();
        writer.query("INSERT INTO orders VALUES (1, 2, 3)").unwrap();
        let found = tab(&mut conn, "SELECT * FROM orders WHERE ").1;
        let texts: Vec<_> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["id", "amount"]);
    }

    #[test]
    fn files_that_may_not_be_read_or_are_missing_offer_nothing() {
        let dir = std::env::temp_dir().join(format!("pintail-cli-no-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("secret.csv"), "hidden,shown\n1,2\n").unwrap();
        let path = dir.join("secret.csv").display().to_string();
        let db = pintaildb::Database::open_in_memory().unwrap();
        let (mut conn, mut reader) = (db.connect().unwrap(), db.connect().unwrap());
        let mut texts = |line: &str| -> Vec<String> {
            let found = completions(Some(&mut conn), Some(&mut reader), line);
            found.into_iter().map(|c| c.text).collect()
        };
        let columns = format!("SELECT * FROM '{path}' WHERE ");
        let files = format!("SELECT * FROM '{}/sec", dir.display());
        assert_eq!(texts(&columns), ["hidden", "shown"]);
        assert_eq!(texts(&files), ["secret.csv'"]);
        let missing = texts(&format!("SELECT * FROM '{path}.gone' WHERE "));
        assert!(!missing.contains(&"hidden".to_string()));
        db.connect()
            .unwrap()
            .query("SET enable_external_access = false")
            .unwrap();
        assert!(!texts(&columns).contains(&"hidden".to_string()));
        let found = texts(&files);
        assert!(!found.iter().any(|text| text.contains("secret")), "{found:?}");
        let found = texts(&format!(".read {}/sec", dir.display()));
        assert!(found.is_empty(), "{found:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_sqlite_database_that_may_not_be_read_offers_no_columns() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../pintaildb/tests/data/sqlite/types.db");
        let attach = format!("ATTACH '{file}' AS lite (TYPE sqlite)");
        let scan = format!("SELECT * FROM sqlite_scan('{file}', 'kinds') WHERE ");
        let table = "SELECT * FROM lite.kinds WHERE ";
        for allowed in [true, false] {
            let db = pintaildb::Database::open_in_memory().unwrap();
            let (mut conn, mut reader) = (db.connect().unwrap(), db.connect().unwrap());
            conn.query(&attach).unwrap();
            if !allowed {
                conn.query("SET enable_external_access = false").unwrap();
            }
            let mut offered = |line: &str| {
                let found = completions(Some(&mut conn), Some(&mut reader), line);
                found.iter().any(|c| c.text == "bare")
            };
            assert_eq!(offered(table), allowed);
            assert!(allowed || !offered(&scan));
        }
    }

    #[test]
    fn the_columns_of_the_query_are_offered_among_many_others() {
        let mut conn = connection();
        for table in 0..40 {
            let columns: Vec<_> = (0..200).map(|c| format!("a{table}_{c} INTEGER")).collect();
            conn.query(&format!("CREATE TABLE many{table}({})", columns.join(", ")))
                .unwrap();
        }
        let start = std::time::Instant::now();
        let found = tab(&mut conn, "SELECT * FROM my_table WHERE ").1;
        let texts: Vec<_> = found.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["my_column", "other_column"]);
        // (far less; the limit is for a busy machine)
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn the_list_shows_types_below_each_other() {
        let mut conn = connection();
        let (_, found) = tab(&mut conn, "SELECT * FROM my_table WHERE ");
        let shown: Vec<_> = candidates(found).into_iter().map(|c| c.shown).collect();
        assert_eq!(shown, ["my_column     integer", "other_column  varchar"]);
    }

    #[test]
    fn statements_after_a_semicolon_complete_on_their_own() {
        let mut conn = connection();
        let line = "SELECT 1; DEL";
        let (start, found) = tab(&mut conn, line);
        assert_eq!(start, "SELECT 1; ".len());
        assert_eq!(found[0].text, "DELETE ");
    }

    #[test]
    fn file_names_complete_inside_a_string_literal() {
        let dir = std::env::temp_dir().join(format!("pintail-cli-completion-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("lineitem.parquet"), b"").unwrap();
        let mut conn = connection();
        let prefix = format!("SELECT * FROM '{}/", dir.display());
        let line = format!("{prefix}linei");
        let (start, found) = tab(&mut conn, &line);
        assert_eq!(start, prefix.len());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "lineitem.parquet'");
        assert_eq!(found[0].extra_char, Some('\''));
        // a directory ends in a separator, so the next Tab goes on inside it
        let found = completions(Some(&mut conn), None, &format!("{prefix}nes"));
        assert_eq!(found[0].text, "nested/");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quotes_in_the_line_reach_sql_auto_complete_intact() {
        let mut conn = connection();
        // the line is passed as a SQL string literal: its own quote must not end that literal
        let found = completions(Some(&mut conn), None, "SELECT 'it''s', my_col");
        assert_eq!(found[0].text, "my_column");
        assert_eq!(found[0].start, "SELECT 'it''s', ".len());
    }

    #[test]
    fn completion_starts_after_multibyte_characters() {
        let mut conn = connection();
        let line = "SELECT 'é', my_col";
        let found = completions(Some(&mut conn), None, line);
        assert_eq!(found[0].text, "my_column");
        assert!(line.is_char_boundary(found[0].start));
        assert_eq!(&line[found[0].start..], "my_col");
    }
}
