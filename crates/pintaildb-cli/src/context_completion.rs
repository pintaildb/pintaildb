//! The completions the shell adds to `sql_auto_complete`: the arguments of dot commands, the columns after
//! `table.` and the columns of the files a query reads.

use crate::completion::Completion;
use crate::renderers::quoted_string;
use pintaildb::Connection;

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
        let tables = first_column(
            conn,
            "SELECT table_name FROM pintaildb_tables WHERE NOT internal \
             UNION SELECT view_name FROM pintaildb_views WHERE NOT internal ORDER BY 1",
        );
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
        })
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

/// The columns of `source`, for a file only of a local one: Tab does not send requests.
fn columns(conn: &mut Connection, source: &Source) -> Vec<String> {
    let query = match source {
        Source::Table(name) => {
            let name: Vec<String> = name.iter().map(|part| identifier(part)).collect();
            format!("DESCRIBE {}", name.join("."))
        }
        Source::File(path) if !path.contains("://") => format!("DESCRIBE FROM {}", quoted_string(path)),
        Source::File(_) => return Vec::new(),
    };
    first_column(conn, &query)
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
pub fn columns_of_context(conn: &mut Connection, line: &str) -> Vec<Completion> {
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
        columns(conn, &source)
    } else {
        if !tokens.last().is_some_and(takes_column) {
            return Vec::new();
        }
        let mut found = Vec::new();
        for (source, _) in &sources {
            if matches!(source, Source::File(_)) {
                for column in columns(conn, source) {
                    if !found.contains(&column) {
                        found.push(column);
                    }
                }
            }
        }
        found
    };
    named(found.iter().map(|name| identifier(name)).collect(), word, word_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(found: Vec<Completion>) -> Vec<String> {
        found.into_iter().map(|completion| completion.text).collect()
    }

    fn connection() -> Connection {
        let mut conn = pintaildb::Database::open_in_memory().unwrap().connect().unwrap();
        conn.query("CREATE TABLE trips (passenger_count INTEGER, payment_type VARCHAR)")
            .unwrap();
        conn
    }

    #[test]
    fn a_dot_completes_the_columns_of_a_table_or_alias() {
        let mut conn = connection();
        for line in [
            "SELECT trips.",
            "SELECT * FROM trips t WHERE t.",
            "SELECT * FROM trips AS t ORDER BY t.pa",
        ] {
            let found = texts(columns_of_context(&mut conn, line));
            assert_eq!(found, ["passenger_count", "payment_type"], "{line}");
        }
        assert_eq!(texts(columns_of_context(&mut conn, "SELECT 1.")), Vec::<String>::new());
        assert_eq!(
            texts(columns_of_context(&mut conn, "SELECT 'trips.")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_columns_of_a_queried_file_complete_where_a_column_may_be() {
        let mut conn = connection();
        let file = std::env::temp_dir().join(format!("pintaildb-completion-{}.parquet", std::process::id()));
        let path = file.display().to_string();
        conn.query(&format!("COPY (SELECT 1 AS zebra_count) TO '{path}'"))
            .unwrap();
        for line in [
            format!("SELECT * FROM '{path}' WHERE zeb"),
            format!("SELECT * FROM read_parquet('{path}') z WHERE z."),
        ] {
            assert_eq!(texts(columns_of_context(&mut conn, &line)), ["zebra_count"], "{line}");
        }
        // after the file, a keyword is next
        let line = format!("SELECT * FROM '{path}' WH");
        assert_eq!(texts(columns_of_context(&mut conn, &line)), Vec::<String>::new());
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn dot_commands_complete_their_arguments() {
        let mut conn = connection();
        let mut complete = |line: &str| texts(command_arguments(Some(&mut conn), line));
        assert_eq!(complete(".schema tr"), ["trips"]);
        assert_eq!(complete(".mode js"), ["json", "jsonlines"]);
        assert_eq!(complete(".import --csv Cargo.to"), ["Cargo.toml"]);
        assert_eq!(complete(".read src/context_compl"), ["context_completion.rs"]);
        assert_eq!(complete(".echo o"), Vec::<String>::new());
    }
}
