//! The completions the shell adds to `sql_auto_complete`: the arguments of dot commands, the columns after
//! `table.` and the columns of the files a query reads.

use crate::completion::Completion;
use crate::ranking::{Kind, Known};
use crate::renderers::quoted_string;
use pintaildb::Connection;
use std::collections::HashSet;
use std::sync::LazyLock;

/// The names of the user's tables and views.
const USER_TABLES: &str = "SELECT table_name FROM pintaildb_tables WHERE NOT internal \
                           UNION SELECT view_name FROM pintaildb_views WHERE NOT internal ORDER BY 1";

/// What the argument of a dot command is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Argument {
    File,
    Table,
    FileOrTable,
    Mode,
}

/// The argument of `command` that follows `before` others.
fn argument(command: &str, before: usize) -> Option<Argument> {
    use Argument::*;
    Some(match (command, before) {
        ("cd" | "files" | "log" | "once" | "open" | "output" | "read", 0) => File,
        ("import", 0) => File,
        ("import", 1) => Table,
        ("dump" | "indexes" | "schema" | "tables", 0) => Table,
        ("summary", 0) => FileOrTable,
        ("mode", 0) => Mode,
        _ => return None,
    })
}

/// The completions of the argument of the dot command `line` that the cursor is at the end of.
pub fn command_arguments(conn: Option<&mut Connection>, line: &str) -> Vec<Completion> {
    let Some((command, rest)) = line[1..].split_once(' ') else {
        return Vec::new();
    };
    let Some(command) = crate::commands::command_name(command) else {
        return Vec::new();
    };
    let word_start = line.rfind(' ').map_or(0, |at| at + 1);
    let word = &line[word_start..];
    // options (`--csv`) are not counted
    let typed = &rest[..rest.len() - word.len()];
    let before = typed.split_whitespace().filter(|word| !word.starts_with('-')).count();
    if matches!(command, "run" | "save") && before == 0 {
        let names = crate::saved::folder().map_or_else(Vec::new, |folder| crate::saved::names(&folder));
        return named(names, word, word_start);
    }
    let Some(argument) = argument(command, before) else {
        return Vec::new();
    };
    if argument == Argument::Mode {
        return named(
            crate::OUTPUT_MODES.split(' ').map(str::to_string).collect(),
            word,
            word_start,
        );
    }
    let Some(conn) = conn else {
        return Vec::new();
    };
    let mut found = Vec::new();
    if matches!(argument, Argument::Table | Argument::FileOrTable) {
        let tables = first_column(conn, USER_TABLES);
        found = named(tables.iter().map(|name| identifier(name)).collect(), word, word_start);
    }
    if matches!(argument, Argument::File | Argument::FileOrTable) {
        found.extend(files(conn, word, word_start));
    }
    found
}

/// The files and folders that start with `word`, as `sql_auto_complete` lists them in a string, which leaves the
/// file system alone when the database may not access it.
fn files(conn: &mut Connection, word: &str, word_start: usize) -> Vec<Completion> {
    const OPEN: &str = "SELECT * FROM '";
    let name_start = word.rfind(['/', '\\']).map_or(0, |at| at + 1);
    let name = &word[name_start..];
    let query = format!(
        "SELECT suggestion FROM sql_auto_complete({}, max_suggestion_count => 1000, \
         max_file_suggestion_count => 1000) WHERE suggestion_type IN ('file_name', 'directory') ORDER BY 1",
        quoted_string(&format!("{OPEN}{word}"))
    );
    first_column(conn, &query)
        .into_iter()
        .map(|found| found.trim_end_matches('\'').to_string())
        .filter(|found| found.starts_with(name) && (name.starts_with('.') || !found.starts_with('.')))
        .map(|text| Completion {
            text,
            start: word_start + name_start,
            score: 0,
            extra_char: None,
            label: String::new(),
        })
        .collect()
}

fn named(names: Vec<String>, word: &str, start: usize) -> Vec<Completion> {
    let lower = word.to_lowercase();
    names
        .into_iter()
        .filter(|name| name.to_lowercase().starts_with(&lower))
        .map(|text| Completion {
            text,
            start,
            score: 0,
            extra_char: None,
            label: String::new(),
        })
        .collect()
}

/// The first two columns of the result of `query`.
fn two_columns(conn: &mut Connection, query: &str) -> Vec<(String, String)> {
    let Ok(result) = conn.query(query) else {
        return Vec::new();
    };
    let text = |column: usize, row: usize| result.value(column, row).try_to_string().ok();
    (0..result.row_count())
        .filter_map(|row| Some((text(0, row)?, text(1, row)?)))
        .collect()
}

fn first_column(conn: &mut Connection, query: &str) -> Vec<String> {
    let Ok(result) = conn.query(query) else {
        return Vec::new();
    };
    (0..result.row_count())
        .filter_map(|row| result.value(0, row).try_to_string().ok())
        .collect()
}

/// `name` as it is written in SQL.
fn identifier(name: &str) -> String {
    let plain = name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Word(&'a str),
    /// a string, without its quotes
    Text(String),
    Symbol(char),
}

/// The tokens of `sql`, comments left out; `None` if it ends inside a string, a quoted name or a comment.
fn tokens(sql: &str) -> Option<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    let mut chars = sql.char_indices().peekable();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    while let Some((at, c)) = chars.next() {
        if c.is_whitespace() {
        } else if c == '\'' {
            let mut text = String::new();
            loop {
                let (_, c) = chars.next()?;
                if c == '\'' && chars.next_if(|(_, c)| *c == '\'').is_none() {
                    break;
                }
                text.push(c);
            }
            tokens.push(Token::Text(text));
        } else if c == '"' {
            let (end, _) = chars.find(|(_, c)| *c == '"')?;
            tokens.push(Token::Word(&sql[at + 1..end]));
        } else if c == '-' && chars.next_if(|(_, c)| *c == '-').is_some() {
            chars.find(|(_, c)| *c == '\n')?;
        } else if c == '/' && chars.next_if(|(_, c)| *c == '*').is_some() {
            let mut star = false;
            chars.find(|(_, c)| {
                let end = star && *c == '/';
                star = *c == '*';
                end
            })?;
        } else if is_word(c) {
            let mut end = at + c.len_utf8();
            while let Some((next, c)) = chars.next_if(|(_, c)| is_word(*c)) {
                end = next + c.len_utf8();
            }
            tokens.push(Token::Word(&sql[at..end]));
        } else {
            tokens.push(Token::Symbol(c));
        }
    }
    Some(tokens)
}

/// What a query reads: the name of a table, or the path of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    Table(Vec<String>),
    File(String),
}

/// The words that follow a source without being its alias.
const AFTER_SOURCE: [&str; 26] = [
    "anti",
    "as",
    "asof",
    "cross",
    "except",
    "full",
    "group",
    "having",
    "inner",
    "intersect",
    "join",
    "left",
    "limit",
    "natural",
    "offset",
    "on",
    "order",
    "positional",
    "qualify",
    "right",
    "semi",
    "set",
    "union",
    "using",
    "where",
    "window",
];

/// The sources of the statement the tokens end in, each with its alias.
fn sources(tokens: &[Token<'_>]) -> Vec<(Source, Option<String>)> {
    let statement = tokens
        .iter()
        .rposition(|t| *t == Token::Symbol(';'))
        .map_or(0, |at| at + 1);
    let tokens = &tokens[statement..];
    let mut found = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let starts = matches!(&tokens[at], Token::Word(w)
            if ["from", "join", "update", "into"].iter().any(|k| w.eq_ignore_ascii_case(k)));
        at += 1;
        if !starts {
            continue;
        }
        // one source, and those after commas
        loop {
            let source = match tokens.get(at) {
                Some(Token::Text(path)) => {
                    at += 1;
                    Source::File(path.clone())
                }
                Some(Token::Word(first)) => {
                    at += 1;
                    if tokens.get(at) == Some(&Token::Symbol('(')) {
                        // a table function: only a file it is given as it is written is looked at
                        let reads = first.to_ascii_lowercase().starts_with("read_");
                        let path = match tokens.get(at + 1) {
                            Some(Token::Text(path)) if reads => Some(path.clone()),
                            _ => None,
                        };
                        let mut depth = 0usize;
                        while let Some(token) = tokens.get(at) {
                            at += 1;
                            match token {
                                Token::Symbol('(') => depth += 1,
                                Token::Symbol(')') => depth -= 1,
                                _ => {}
                            }
                            if depth == 0 {
                                break;
                            }
                        }
                        match path {
                            Some(path) => Source::File(path),
                            None => break,
                        }
                    } else {
                        let mut name = vec![first.to_string()];
                        while tokens.get(at) == Some(&Token::Symbol('.')) {
                            let Some(Token::Word(part)) = tokens.get(at + 1) else {
                                break;
                            };
                            name.push(part.to_string());
                            at += 2;
                        }
                        Source::Table(name)
                    }
                }
                _ => break,
            };
            if matches!(tokens.get(at), Some(Token::Word(w)) if w.eq_ignore_ascii_case("as")) {
                at += 1;
            }
            let alias = match tokens.get(at) {
                Some(Token::Word(w)) if !AFTER_SOURCE.iter().any(|k| w.eq_ignore_ascii_case(k)) => {
                    at += 1;
                    Some(w.to_string())
                }
                _ => None,
            };
            found.push((source, alias));
            if tokens.get(at) != Some(&Token::Symbol(',')) {
                break;
            }
            at += 1;
        }
    }
    found
}

/// The columns of `source` with their types. A table's come from the catalog, on the shell's connection `conn`, which sees what its
/// transaction has made. A file is read on `reader`, a connection of its own: an error there, as for a damaged
/// file, would otherwise abort the user's transaction.
fn columns(conn: &mut Connection, reader: Option<&mut Connection>, source: &Source) -> Vec<(String, String)> {
    match source {
        Source::Table(name) => table_columns(conn, name),
        Source::File(path) => {
            // Tab does not send requests for a file, and does not take the data of a pipe or a device
            let Some(reader) = reader else {
                return Vec::new();
            };
            if path.contains("://") || !regular_files(reader, path) {
                return Vec::new();
            }
            two_columns(reader, &format!("DESCRIBE FROM {}", quoted_string(path)))
        }
    }
}

/// The columns of the table or view `name` (`table`, `schema.table` or `database.schema.table`); a user's one
/// before one of the system.
fn table_columns(conn: &mut Connection, name: &[String]) -> Vec<(String, String)> {
    let Some((table, qualifiers)) = name.split_last() else {
        return Vec::new();
    };
    let named = match qualifiers {
        [] => conn.table_info(None, None, table),
        [schema] => conn.table_info(None, Some(schema), table),
        [catalog, schema, ..] => conn.table_info(Some(catalog), Some(schema), table),
    };
    if let Ok(Some(found)) = named {
        let columns = found.columns.into_iter();
        return columns.map(|column| (column.name, column.ty.to_string())).collect();
    }
    // a view, or a name written as `database.table`: all columns are searched
    let is = |column: &str, value: &str| format!("lower({column}) = lower({})", quoted_string(value));
    let mut condition = is("table_name", table);
    if let Some((schema, database)) = qualifiers.split_last() {
        condition += &match database.last() {
            Some(database) => format!(
                " AND {} AND {}",
                is("schema_name", schema),
                is("database_name", database)
            ),
            // one qualifier is a schema or a database
            None => format!(
                " AND ({} OR {})",
                is("schema_name", schema),
                is("database_name", schema)
            ),
        };
    }
    for internal in ["NOT internal", "internal"] {
        let found = two_columns(
            conn,
            &format!(
                "SELECT column_name, data_type FROM pintaildb_columns() WHERE {condition} AND {internal} \
                 AND column_name IS NOT NULL ORDER BY database_name, schema_name, column_index"
            ),
        );
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

/// Whether `path`, a file or a pattern, names regular files only.
fn regular_files(reader: &mut Connection, path: &str) -> bool {
    let is_file = |path: &str| {
        let home = std::env::var_os("HOME");
        let path = match (path.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => std::path::PathBuf::from(home).join(rest),
            _ => std::path::PathBuf::from(path),
        };
        std::fs::metadata(path).is_ok_and(|found| found.is_file())
    };
    if !path.contains(['*', '?', '[']) {
        return is_file(path);
    }
    let matches = first_column(reader, &format!("SELECT * FROM glob({})", quoted_string(path)));
    !matches.is_empty() && matches.iter().all(|found| is_file(found))
}

/// Whether a column may be written after `token`.
fn takes_column(token: &Token<'_>) -> bool {
    match token {
        Token::Word(w) => [
            "select", "where", "and", "or", "not", "on", "by", "having", "distinct", "when", "then",
        ]
        .iter()
        .any(|k| w.eq_ignore_ascii_case(k)),
        Token::Symbol(c) => "(,=<>+-*/".contains(*c),
        Token::Text(_) => false,
    }
}

/// After `name.`, the columns of the table `name` stands for; where a column may be written, those of the files the
/// query reads. Empty when neither applies, which leaves the completion to `sql_auto_complete`.
pub fn columns_of_context(conn: &mut Connection, mut reader: Option<&mut Connection>, line: &str) -> Vec<Completion> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let word_start = line.trim_end_matches(is_word).len();
    let (head, word) = line.split_at(word_start);
    let Some(tokens) = tokens(head) else {
        return Vec::new();
    };
    let sources = sources(&tokens);
    let found = if head.ends_with('.') {
        let [.., Token::Word(qualifier), Token::Symbol('.')] = tokens.as_slice() else {
            return Vec::new();
        };
        let source = sources
            .iter()
            .find(|(source, alias)| match (alias, source) {
                (Some(alias), _) => alias.eq_ignore_ascii_case(qualifier),
                (None, Source::Table(name)) => name.last().is_some_and(|n| n.eq_ignore_ascii_case(qualifier)),
                (None, Source::File(_)) => false,
            })
            .map_or_else(
                || Source::Table(vec![qualifier.to_string()]),
                |(source, _)| source.clone(),
            );
        columns(conn, reader, &source)
    } else {
        if !tokens.last().is_some_and(takes_column) {
            return Vec::new();
        }
        let mut found = Vec::new();
        for (source, _) in &sources {
            if matches!(source, Source::File(_)) {
                for column in columns(conn, reader.as_deref_mut(), source) {
                    if !found.iter().any(|(name, _)| *name == column.0) {
                        found.push(column);
                    }
                }
            }
        }
        found
    };
    let lower = word.to_lowercase();
    found
        .into_iter()
        .map(|(name, ty)| (identifier(&name), ty))
        .filter(|(name, _)| name.to_lowercase().starts_with(&lower))
        .map(|(text, ty)| Completion {
            text,
            start: word_start,
            score: 0,
            extra_char: None,
            label: ty.to_lowercase(),
        })
        .collect()
}

/// What the order of the suggestions for `line` depends on; `in_expression` tells whether a column may be written there.
pub fn known(conn: &mut Connection, mut reader: Option<&mut Connection>, line: &str, in_expression: bool) -> Known {
    let mut found: Vec<(String, String)> = Vec::new();
    if !in_expression {
        return Known::default();
    }
    for (source, _) in sources(&tokens(line).unwrap_or_default()) {
        let columns = columns(conn, reader.as_deref_mut(), &source);
        if columns.is_empty() {
            // a CTE, or a table whose name is still being typed
            found.clear();
            break;
        }
        found.extend(columns);
    }
    Known { columns: found }
}

/// The names of the system's views and table functions, in lower case: all that an empty database has.
static SYSTEM_TABLES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let Ok(mut conn) = pintaildb::Database::open_in_memory().and_then(|db| db.connect()) else {
        return HashSet::new();
    };
    let names = first_column(
        &mut conn,
        "SELECT suggestion FROM sql_auto_complete('SELECT * FROM ', max_suggestion_count => 5000) \
         WHERE suggestion_type IN ('table', 'table_function')",
    );
    let names = names.iter().map(|name| name.trim_matches('"').to_lowercase());
    names.collect()
});

/// Marks the user's tables and views among the suggestions. The tables are not listed for it, which takes long when
/// there are thousands.
pub fn find_user_tables(conn: &Connection, found: &mut [(Kind, Completion)]) {
    for (kind, completion) in found {
        if !matches!(kind, Kind::SystemTable | Kind::TableFunction) {
            continue;
        }
        let name = crate::ranking::name(completion);
        let is_system = *kind == Kind::TableFunction || SYSTEM_TABLES.contains(&name);
        // a table of the user can have the name of one of the system
        if !is_system || matches!(conn.table_info(None, None, &name), Ok(Some(_))) {
            *kind = Kind::Table;
        }
    }
}

/// Adds the columns of the query that are missing: `sql_auto_complete` stops at a number of suggestions, which the
/// columns of other tables may take up.
pub fn add_columns(found: &mut Vec<(Kind, Completion)>, known: &Known, line: &str) {
    let Some(start) = found.first().map(|(_, first)| first.start) else {
        return;
    };
    let word = line[start..].trim_start_matches('"').to_lowercase();
    let mut listed: HashSet<String> = found
        .iter()
        .filter(|(kind, _)| *kind == Kind::Column)
        .map(|(_, column)| column.text.trim_matches('"').to_lowercase())
        .collect();
    for (name, _) in &known.columns {
        let lower = name.to_lowercase();
        if lower.starts_with(&word) && listed.insert(lower) {
            let column = Completion {
                text: identifier(name),
                start,
                score: 0,
                extra_char: None,
                label: String::new(),
            };
            found.push((Kind::Column, column));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(found: Vec<Completion>) -> Vec<String> {
        found.into_iter().map(|completion| completion.text).collect()
    }

    /// The shell's connection and the one files are read on.
    fn connections() -> (Connection, Connection) {
        let database = pintaildb::Database::open_in_memory().unwrap();
        let mut conn = database.connect().unwrap();
        conn.query("CREATE TABLE trips (passenger_count INTEGER, payment_type VARCHAR)")
            .unwrap();
        (conn, database.connect().unwrap())
    }

    fn temporary(name: &str) -> (std::path::PathBuf, String) {
        let file = std::env::temp_dir().join(format!("pintaildb-completion-{}-{name}", std::process::id()));
        let path = file.display().to_string();
        (file, path)
    }

    #[test]
    fn a_dot_completes_the_columns_of_a_table_or_alias() {
        let (mut conn, mut reader) = connections();
        for line in [
            "SELECT trips.",
            "SELECT * FROM trips t WHERE t.",
            "SELECT * FROM main.trips AS t ORDER BY t.pa",
        ] {
            let found = texts(columns_of_context(&mut conn, Some(&mut reader), line));
            assert_eq!(found, ["passenger_count", "payment_type"], "{line}");
        }
        for line in ["SELECT 1.", "SELECT 'trips."] {
            assert!(
                columns_of_context(&mut conn, Some(&mut reader), line).is_empty(),
                "{line}"
            );
        }
    }

    #[test]
    fn the_columns_of_a_queried_file_complete_where_a_column_may_be() {
        let (mut conn, mut reader) = connections();
        let (file, path) = temporary("zebra.parquet");
        conn.query(&format!("COPY (SELECT 1 AS zebra_count) TO '{path}'"))
            .unwrap();
        let pattern = path.replace("zebra", "zebr?");
        for line in [
            format!("SELECT * FROM '{path}' WHERE zeb"),
            format!("SELECT * FROM '{pattern}' WHERE zeb"),
            format!("SELECT * FROM read_parquet('{path}') z WHERE z."),
        ] {
            let found = texts(columns_of_context(&mut conn, Some(&mut reader), &line));
            assert_eq!(found, ["zebra_count"], "{line}");
        }
        // after the file, a keyword is next
        let line = format!("SELECT * FROM '{path}' WH");
        assert!(columns_of_context(&mut conn, Some(&mut reader), &line).is_empty());
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn tab_leaves_an_open_transaction_as_it_is() {
        let (mut conn, mut reader) = connections();
        let (file, path) = temporary("damaged.parquet");
        std::fs::write(&file, "not a Parquet file").unwrap();
        conn.query("BEGIN").unwrap();
        conn.query("INSERT INTO trips VALUES (1, 'cash')").unwrap();
        for line in [
            "SELECT foo.".to_string(),
            "SELECT main.".to_string(),
            "SELECT * FROM nowhere n WHERE n.".to_string(),
            "SELECT * FROM 'nowhere.csv' WHERE ".to_string(),
            format!("SELECT * FROM '{path}' WHERE "),
        ] {
            assert!(
                columns_of_context(&mut conn, Some(&mut reader), &line).is_empty(),
                "{line}"
            );
        }
        conn.query("COMMIT").unwrap();
        assert_eq!(first_column(&mut conn, "SELECT count(*) FROM trips"), ["1"]);
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn only_regular_files_are_read() {
        let (_, mut reader) = connections();
        let folder = std::env::temp_dir().display().to_string();
        assert!(!regular_files(&mut reader, &folder));
        assert!(!regular_files(&mut reader, "nowhere.csv"));
        assert!(regular_files(&mut reader, "Cargo.toml"));
        if cfg!(unix) {
            assert!(!regular_files(&mut reader, "/dev/null"));
            assert!(!regular_files(&mut reader, "/dev/nul?"));
        }
    }

    #[test]
    fn dot_commands_complete_their_arguments() {
        let (mut conn, _) = connections();
        let mut complete = |line: &str| texts(command_arguments(Some(&mut conn), line));
        assert_eq!(complete(".schema tr"), ["trips"]);
        assert_eq!(complete(".mode js"), ["json", "jsonlines"]);
        assert_eq!(complete(".import --csv Cargo.to"), ["Cargo.toml"]);
        assert_eq!(complete(".read src/context_compl"), ["context_completion.rs"]);
        assert_eq!(complete(".echo o"), Vec::<String>::new());
    }
}
