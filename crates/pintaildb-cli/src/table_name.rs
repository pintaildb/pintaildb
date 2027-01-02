//! A table name alone runs as a query: `orders;` is `FROM orders;` (`ShellGrammarExtension`).

use pintaildb_parser::ParserOptions;
use pintaildb_parser::tokenizer::{Token, TokenType, tokenize};

/// A longer input is not looked at, so that a script of long statements isn't read twice.
const LONGEST: usize = 4096;

/// `sql` with the statements that are only a table name turned into queries.
pub struct Queries {
    pub sql: String,
    /// those names, as typed
    names: Vec<String>,
}

impl Queries {
    /// The name that became the statement `text`, if it is one of these.
    pub fn name_of(&self, text: &str) -> Option<&str> {
        let text = text.trim_end_matches(|c: char| c == ';' || c.is_whitespace());
        self.names
            .iter()
            .find(|name| {
                text.strip_suffix(name.as_str())
                    .is_some_and(|rest| rest.ends_with("FROM "))
            })
            .map(String::as_str)
    }
}

/// The queries for the names in `sql`; `None` if no statement of it is only a name.
pub fn queries(sql: &str, options: &ParserOptions) -> Option<Queries> {
    if sql.len() > LONGEST {
        return None;
    }
    let tokens = tokenize(sql).ok()?;
    let mut queries = Queries {
        sql: String::new(),
        names: Vec::new(),
    };
    let mut copied = 0;
    for statement in tokens.split(|token| matches!(token.token_type, TokenType::Terminator | TokenType::EndOfInput)) {
        let Some(first) = statement.first().filter(|_| is_name(statement)) else {
            continue;
        };
        let rest = &sql[first.offset..];
        // (without a comment behind the name)
        let end = statement.last().map_or(0, |last| last.offset - first.offset);
        let name = rest[..end + written_length(&rest[end..])].to_string();
        // COMMIT and the like are statements, and a reserved word is no name
        let parses = |sql: &str| pintaildb_parser::parse_ast_with(sql, options).is_ok();
        if parses(&name) || !parses(&format!("FROM {name}")) {
            continue;
        }
        queries.sql += &sql[copied..first.offset];
        queries.sql += "FROM ";
        copied = first.offset;
        queries.names.push(name);
    }
    queries.sql += &sql[copied..];
    (!queries.names.is_empty()).then_some(queries)
}

/// Whether `tokens` are `table`, `schema.table` or `database.schema.table`.
fn is_name(tokens: &[Token]) -> bool {
    matches!(tokens.len(), 1 | 3 | 5)
        && tokens.iter().enumerate().all(|(index, token)| match index % 2 {
            0 => matches!(token.token_type, TokenType::Identifier | TokenType::Keyword),
            _ => token.text == ".",
        })
}

/// The bytes of the word, or the name in double quotes, that `text` starts with.
fn written_length(text: &str) -> usize {
    if !text.starts_with('"') {
        return text
            .find(|c: char| c.is_whitespace() || ";-/\"".contains(c))
            .unwrap_or(text.len());
    }
    let mut at = 1;
    while let Some(quote) = text[at..].find('"') {
        at += quote + 1;
        if !text[at..].starts_with('"') {
            return at;
        }
        at += 1;
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(sql: &str) -> Option<String> {
        queries(sql, &ParserOptions::default()).map(|queries| queries.sql)
    }

    #[test]
    fn a_name_alone_becomes_a_query() {
        for (sql, expected) in [
            ("orders;", "FROM orders;"),
            ("s.orders;", "FROM s.orders;"),
            ("db . s . orders ;", "FROM db . s . orders ;"),
            ("\"my \"\"table\" -- all\n;", "FROM \"my \"\"table\" -- all\n;"),
            ("-- all\n orders;", "-- all\n FROM orders;"),
            ("SELECT 1; orders; u;", "SELECT 1; FROM orders; FROM u;"),
            ("orders", "FROM orders"),
        ] {
            assert_eq!(query(sql).as_deref(), Some(expected), "{sql}");
        }
    }

    #[test]
    fn statements_and_other_text_stay() {
        for sql in [
            "COMMIT;",
            "ROLLBACK;",
            "BEGIN;",
            "CHECKPOINT;",
            "SELECT;",
            "FROM orders;",
            "a b;",
            "1;",
            "'a';",
            "a.b.c.d;",
            "a + b;",
            "f(x);",
            ";",
            "",
            "\"open",
        ] {
            assert_eq!(query(sql), None, "{sql}");
        }
    }

    #[test]
    fn the_name_is_known_again() {
        let queries = queries("-- x\n\"a b\" /* y */; c;", &ParserOptions::default()).unwrap();
        assert_eq!(queries.names, ["\"a b\"", "c"]);
        assert_eq!(queries.name_of("FROM c;"), Some("c"));
        assert_eq!(queries.name_of("SELECT c;"), None);
    }
}
