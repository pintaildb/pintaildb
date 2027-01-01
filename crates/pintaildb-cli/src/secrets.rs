//! Which commands carry a password or a key, and so stay out of the history file. The rule is narrow on purpose: a command
//! that only mentions such a word is saved, as its user will look for it. It can't find every secret.

/// How the names end whose value is a secret, with `_` for `-`.
const SECRET_NAMES: [&str; 14] = [
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "secret",
    "token",
    "access_key",
    "secret_key",
    "account_key",
    "accountkey",
    "api_key",
    "apikey",
    "private_key",
    "encryption_key",
];
/// Names that are one of these as a whole.
const WHOLE_NAMES: [&str; 6] = [
    "authorization",
    "sig",
    "signature",
    "x_amz_signature",
    "sse_c_key",
    "footer_key_value",
];

fn is_secret_name(name: &str) -> bool {
    let name = name.to_lowercase().replace('-', "_");
    WHOLE_NAMES.contains(&name.as_str()) || SECRET_NAMES.iter().any(|end| name.ends_with(end))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// a word or a number, or a name in double quotes
    Word(String),
    Text(String),
    /// signs that stand together, such as `=>`
    Sign(String),
}

/// `command` in parts, without comments. A text that doesn't end goes on to the end.
fn tokens(command: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut rest = command;
    while let Some(c) = rest.chars().next() {
        let taken = if c.is_whitespace() {
            c.len_utf8()
        } else if rest.starts_with("--") {
            rest.find('\n').unwrap_or(rest.len())
        } else if rest.starts_with("/*") {
            rest.find("*/").map_or(rest.len(), |end| end + 2)
        } else if c == '\'' || c == '"' {
            let (text, taken) = quoted(rest, c);
            tokens.push(if c == '"' { Token::Word(text) } else { Token::Text(text) });
            taken
        } else if let Some((text, taken)) = dollar_quoted(rest) {
            tokens.push(Token::Text(text));
            taken
        } else if c.is_alphanumeric() || c == '_' {
            let end = rest
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..end].to_string()));
            end
        } else if "=:>".contains(c) {
            let end = rest.find(|c: char| !"=:>".contains(c)).unwrap_or(rest.len());
            tokens.push(Token::Sign(rest[..end].to_string()));
            end
        } else {
            tokens.push(Token::Sign(c.to_string()));
            c.len_utf8()
        };
        rest = &rest[taken..];
    }
    tokens
}

/// The text in quotes that `rest` starts with, and its length there. A quote in it is written twice.
fn quoted(rest: &str, quote: char) -> (String, usize) {
    let mut text = String::new();
    let mut characters = rest.char_indices().skip(1).peekable();
    while let Some((at, c)) = characters.next() {
        if c == quote && characters.next_if(|(_, next)| *next == quote).is_none() {
            return (text, at + 1);
        }
        text.push(c);
    }
    (text, rest.len())
}

/// The same for `$$text$$` and `$tag$text$tag$`.
fn dollar_quoted(rest: &str) -> Option<(String, usize)> {
    let end = rest.strip_prefix('$')?.find('$')? + 2;
    let tag = &rest[..end];
    if !tag[1..end - 1].chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let length = rest[end..].find(tag)?;
    Some((rest[end..end + length].to_string(), end + length + end))
}

/// Whether `command` carries a password or a key.
pub fn carries_secret(command: &str) -> bool {
    if has_login(command) {
        return true;
    }
    if command.starts_with('.') {
        // a dot command has words of its own, such as those of a program
        return has_assignment(command);
    }
    let tokens = tokens(command);
    tokens
        .split(|token| *token == Token::Sign(";".into()))
        .any(statement_carries_secret)
}

fn statement_carries_secret(tokens: &[Token]) -> bool {
    let word = |at: usize| match tokens.get(at) {
        Some(Token::Word(word)) => word.to_lowercase(),
        _ => String::new(),
    };
    let first = word(0);
    if first == "create" {
        let kind = (1..tokens.len())
            .map(word)
            .find(|word| !["or", "replace", "persistent", "temporary", "temp"].contains(&word.as_str()));
        if kind.as_deref() == Some("secret") {
            return true;
        }
    }
    let sets = first == "set";
    tokens.iter().enumerate().any(|(at, token)| match token {
        // `PRAGMA add_parquet_key('name', 'key')`
        Token::Word(name) if name.eq_ignore_ascii_case("add_parquet_key") => tokens.len() > at + 1,
        Token::Word(name) => is_secret_name(name) && has_value(&tokens[at + 1..], sets, true),
        Token::Text(text) => {
            has_assignment(text)
                || is_authorization(text)
                // `MAP {'Authorization': 'Bearer ...'}`
                || is_secret_name(text) && has_value(&tokens[at + 1..], false, false)
        }
        Token::Sign(_) => false,
    })
}

/// Whether what follows a name gives it a value: `= 'x'`, `: 'x'`, `TO 'x'`, and `'x'` alone as in
/// `ATTACH ... (PASSWORD 'x')` if `alone`. In a SET the value may also be a word or a number.
fn has_value(rest: &[Token], sets: bool, alone: bool) -> bool {
    let (value, linked) = match rest {
        [Token::Sign(sign), value, ..] if ["=", "==", ":", ":=", "=>"].contains(&sign.as_str()) => (value, true),
        [Token::Word(to), value, ..] if sets && to.eq_ignore_ascii_case("to") => (value, true),
        [value, ..] => (value, false),
        [] => return false,
    };
    match value {
        Token::Text(text) => (linked || alone) && !text.is_empty(),
        Token::Word(word) => {
            sets && linked
                && !["default", "null", "true", "false", "getenv", "getvariable"]
                    .contains(&word.to_lowercase().as_str())
        }
        Token::Sign(_) => false,
    }
}

/// `Bearer abc`, as a header of a request has it.
fn is_authorization(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let kind = words.next().unwrap_or_default();
    let is_kind = kind.eq_ignore_ascii_case("bearer") || kind.eq_ignore_ascii_case("basic");
    // (a sentence can start with one of them too)
    is_kind && words.next().is_some_and(|value| value.len() >= 8) && words.next().is_none()
}

/// Whether `text` has `name=value` in it with the name of a secret, as in `host=h password=x` or `?token=x`.
fn has_assignment(text: &str) -> bool {
    text.match_indices('=').any(|(at, _)| {
        let before = text[..at].trim_end();
        let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        let start = before
            .rfind(|c| !is_name(c))
            .map_or(0, |last| last + before[last..].chars().next().map_or(1, char::len_utf8));
        let value = text[at + 1..].trim_start().trim_start_matches(['\'', '"']);
        let given = value
            .chars()
            .next()
            .is_some_and(|c| !c.is_whitespace() && !"&;,)=".contains(c));
        given && is_secret_name(&before[start..])
    })
}

/// Whether `text` has an address with a password, `postgres://user:password@host/db`.
fn has_login(text: &str) -> bool {
    text.split("://").skip(1).any(|rest| {
        let address = rest
            .split(|c: char| c.is_whitespace() || c == '\'' || c == '"')
            .next()
            .unwrap_or_default();
        let Some((login, _)) = address.split_once('@') else {
            return false;
        };
        let Some((user, password)) = login.split_once(':') else {
            return false;
        };
        // `https://host:8080/a@b` has a port there, and a path before the `@`
        let is_port = password
            .split_once('/')
            .is_some_and(|(port, _)| port.chars().all(|c| c.is_ascii_digit()));
        !password.is_empty() && !user.contains('/') && !is_port
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_with_a_secret_are_found() {
        for command in [
            "CREATE SECRET s (TYPE s3, KEY_ID 'a', SECRET 'b');",
            "create or replace persistent secret (type s3, provider credential_chain);",
            "SELECT 1; CREATE TEMPORARY SECRET s (TYPE http);",
            "/* mine */ CREATE\n  SECRET s (TYPE s3);",
            "SET s3_secret_access_key = 'abc';",
            "SET s3_session_token TO 'abc';",
            "SET GLOBAL http_proxy_password = 'abc';",
            "SET http_proxy_password = abc123;",
            "SET VARIABLE api_token = 'abc';",
            "ATTACH 'host=localhost user=me password=abc' AS db (TYPE postgres);",
            "ATTACH 'postgres://me:abc@host/db' AS db;",
            "ATTACH 'postgres://me:a/b@host/db' AS db;",
            "ATTACH 'shop.db' AS shop (ENCRYPTION_KEY 'abc');",
            "ATTACH 'shop.db' AS shop\n  (READ_ONLY,\n   PASSWORD $$abc$$);",
            "PRAGMA add_parquet_key('key', '0123456789112345');",
            "FROM read_csv('https://host/a.csv?token=abc');",
            "FROM 'https://host/a.parquet?X-Amz-Date=1&X-Amz-Signature=abc';",
            "SELECT * FROM users WHERE password = 'abc';",
            "FROM login(user := 'me', password := 'abc');",
            "SELECT MAP {'Authorization': 'Bearer abcdefgh'};",
            "SELECT {'x-api-key': 'abc'};",
            "SELECT 'Bearer abcdefgh123';",
            ".shell API_KEY=abc ./load.sh",
            ".open postgres://me:abc@host/db",
        ] {
            assert!(carries_secret(command), "{command}");
        }
    }

    #[test]
    fn commands_that_only_have_such_a_word_are_saved() {
        for command in [
            "SELECT password_hash FROM users;",
            "SELECT password, token FROM users WHERE id = 7;",
            "SELECT count(*) FROM users WHERE password IS NULL;",
            "SELECT * FROM users WHERE password = '';",
            "SELECT * FROM a JOIN b ON a.token = b.token WHERE a.name = 'x';",
            "CREATE TABLE users(name VARCHAR, password VARCHAR DEFAULT 'none');",
            "CREATE TABLE secret(i INT);",
            "DROP SECRET s;",
            "FROM pintaildb_secrets();",
            "SELECT 'secret' AS kind;",
            "SELECT 'the password' = name FROM t;",
            "SELECT token || 'x' FROM t;",
            "SET secret_directory = '/tmp/secrets';",
            "SET allow_persistent_secrets = false;",
            "SET http_proxy_password = DEFAULT;",
            "RESET http_proxy_password;",
            "SET VARIABLE token = getenv('TOKEN');",
            "SELECT tokens = 'x', token_type = 'y' FROM t;",
            "SELECT 'Basic research methods';",
            "FROM 's3://bucket/me@example.com/a.parquet';",
            "FROM 'https://host:8080/a@b.csv';",
            "SELECT 'me@example.com';",
            "FROM read_csv('https://host/a.csv?page=2&signed=no');",
            "-- the password = 'x' of the example\nSELECT 1;",
            ".tables secret%",
            ".mode csv",
            "SELECT 'it''s", // a text without an end
            "SELECT $1, '数据' = name;",
        ] {
            assert!(!carries_secret(command), "{command}");
        }
    }
}
