//! A notebook's inputs: values a SQL cell reads as `$name`.
//!
//! Each run sets every input of the notebook as a variable of the connection (`SET VARIABLE name = value`), and
//! writes `$name` in the cell, for an input's name, as `getvariable('name')`. The value goes in as a literal this
//! module writes from its kind (a string quoted, a number or a date checked), never as SQL the page wrote. A view a
//! named cell makes reads the variable when it is read, so it follows the input. A `$name` that is no input's is left
//! as it is (the engine then says no value was given for it). An error's place in the cell as run is moved back to
//! its place in the cell as written.

use pintaildb_parser::tokenizer::{TokenType, tokenize_for_highlight};
use serde::Deserialize;

use crate::named::check_name;

/// What an input holds, which decides how its value is written.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Text,
    Number,
    Date,
    Boolean,
}

/// An input as `/api/run` takes it: its name, its kind and its value as text; no value is NULL.
#[derive(Deserialize, Debug, Clone)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    #[serde(default)]
    pub value: Option<String>,
}

/// The value of `param` as a SQL literal of its kind; why not when it isn't one.
pub fn literal(param: &Param) -> Result<String, String> {
    let Some(value) = param.value.as_deref() else {
        return Ok("NULL".into());
    };
    let name = &param.name;
    match param.kind {
        Kind::Text => Ok(format!("'{}'", value.replace('\'', "''"))),
        Kind::Number => {
            let value = value.trim();
            if value.is_empty() {
                return Ok("NULL".into());
            }
            // digits as written (no exponent or sign of the engine's own to read): an integer, or a decimal
            let plain = value.strip_prefix('-').unwrap_or(value).split_once('.').map_or_else(
                || is_digits(value.strip_prefix('-').unwrap_or(value)),
                |(whole, part)| (is_digits(whole) || whole.is_empty()) && is_digits(part),
            );
            if !plain {
                return Err(format!("${name} is not a number: {value:?}"));
            }
            Ok(if value.starts_with('-') {
                format!("({value})")
            } else {
                value.to_string()
            })
        }
        Kind::Date => {
            let value = value.trim();
            if value.is_empty() {
                return Ok("NULL".into());
            }
            let parts: Vec<&str> = value.split('-').collect();
            let date = parts.len() == 3
                && parts[0].len() == 4
                && parts[1].len() == 2
                && parts[2].len() == 2
                && parts.iter().all(|p| is_digits(p));
            if !date {
                return Err(format!("${name} is not a date (YYYY-MM-DD): {value:?}"));
            }
            Ok(format!("DATE '{value}'"))
        }
        Kind::Boolean => match value.trim().to_ascii_lowercase().as_str() {
            "true" => Ok("true".into()),
            "false" => Ok("false".into()),
            "" => Ok("NULL".into()),
            other => Err(format!("${name} is not true or false: {other:?}")),
        },
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The statements that set `params` as variables of the connection, one a line; why not when one can't be.
pub fn setup(params: &[Param]) -> Result<String, String> {
    let mut out = String::new();
    for param in params {
        check_name(&param.name)?;
        // quoted, so a name that is a keyword (`$where`, `$order`) is a name too; a checked name holds no quote
        out.push_str(&format!("SET VARIABLE \"{}\" = {};\n", param.name, literal(param)?));
    }
    Ok(out)
}

/// A cell's SQL with `$name` written as `getvariable('name')` for the names given.
#[derive(Debug)]
pub struct Rewritten {
    pub text: String,
    /// each `$name` replaced: where it is in the text and how long (UTF-16), where it was in the cell and how long
    spans: Vec<(usize, usize, usize, usize)>,
}

/// `sql` with each `$name` of `names` (as a word of its own: not in a string, a comment or a quoted name) read from
/// the variable of that name.
pub fn rewrite(sql: &str, names: &[&str]) -> Rewritten {
    replace(sql, names, |name| format!("getvariable('{name}')"))
}

/// `sql` with each `$name` of `params` written as its value's literal ([`literal`]), for a connection the inputs
/// aren't set on; why not when a value isn't of its kind.
pub fn inline(sql: &str, params: &[Param]) -> Result<String, String> {
    let mut literals = Vec::with_capacity(params.len());
    for param in params {
        check_name(&param.name)?;
        literals.push((param.name.as_str(), literal(param)?));
    }
    let names: Vec<&str> = literals.iter().map(|(n, _)| *n).collect();
    Ok(replace(sql, &names, |name| {
        let (_, value) = literals.iter().find(|(n, _)| *n == name).expect("a name of the list");
        value.clone()
    })
    .text)
}

/// `sql` with each `$name` of `names` (a word of its own) written as `with(name)`.
fn replace(sql: &str, names: &[&str], with: impl Fn(&str) -> String) -> Rewritten {
    let mut out = Rewritten {
        text: String::with_capacity(sql.len()),
        spans: Vec::new(),
    };
    if names.is_empty() || !sql.contains('$') {
        out.text.push_str(sql);
        return out;
    }
    let tokens = tokenize_for_highlight(sql);
    let utf16 = |s: &str| s.encode_utf16().count();
    let mut copied = 0;
    for pair in tokens.windows(2) {
        let (dollar, word) = (&pair[0], &pair[1]);
        let named = dollar.token_type == TokenType::Operator
            && dollar.text == "$"
            && word.offset == dollar.offset + 1
            && matches!(word.token_type, TokenType::Identifier | TokenType::Keyword)
            && !word.text.starts_with('"');
        let Some(name) = named.then(|| names.iter().find(|n| **n == word.text)).flatten() else {
            continue;
        };
        let end = word.offset + word.text.len();
        out.text.push_str(&sql[copied..dollar.offset]);
        let replacement = with(name);
        out.spans.push((
            utf16(&out.text),
            utf16(&replacement),
            utf16(&sql[..dollar.offset]),
            utf16(&sql[dollar.offset..end]),
        ));
        out.text.push_str(&replacement);
        copied = end;
    }
    out.text.push_str(&sql[copied..]);
    out
}

impl Rewritten {
    /// `offset` and `length` (UTF-16) in the text as rewritten, as a place in the cell's SQL: in a replacement, the
    /// whole `$name` it replaced.
    pub fn to_cell(&self, offset: usize, length: usize) -> (usize, usize) {
        let mut shift: isize = 0;
        for &(at, len, from, from_len) in &self.spans {
            if offset < at {
                break;
            }
            if offset < at + len {
                return (from, from_len);
            }
            shift += from_len as isize - len as isize;
        }
        ((offset as isize + shift).max(0) as usize, length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param(kind: Kind, value: Option<&str>) -> Param {
        Param {
            name: "p".into(),
            kind,
            value: value.map(str::to_string),
        }
    }

    #[test]
    fn values_are_written_as_literals_of_their_kind() {
        assert_eq!(literal(&param(Kind::Text, Some("it's"))).unwrap(), "'it''s'");
        assert_eq!(literal(&param(Kind::Text, None)).unwrap(), "NULL");
        assert_eq!(literal(&param(Kind::Number, Some(" 42 "))).unwrap(), "42");
        assert_eq!(literal(&param(Kind::Number, Some("-1.5"))).unwrap(), "(-1.5)");
        assert_eq!(literal(&param(Kind::Number, Some(".5"))).unwrap(), ".5");
        assert_eq!(literal(&param(Kind::Number, Some(""))).unwrap(), "NULL");
        for bad in ["1; DROP TABLE t", "1e9", "--1", "1.", "x"] {
            assert!(literal(&param(Kind::Number, Some(bad))).is_err(), "{bad}");
        }
        assert_eq!(
            literal(&param(Kind::Date, Some("2024-02-29"))).unwrap(),
            "DATE '2024-02-29'"
        );
        assert!(literal(&param(Kind::Date, Some("2024-2-29"))).is_err());
        assert!(literal(&param(Kind::Date, Some("2024-02-29' OR 1=1"))).is_err());
        assert_eq!(literal(&param(Kind::Boolean, Some("TRUE"))).unwrap(), "true");
        assert!(literal(&param(Kind::Boolean, Some("yes"))).is_err());
    }

    #[test]
    fn setup_refuses_a_name_that_is_not_plain() {
        let mut bad = param(Kind::Text, Some("x"));
        bad.name = "a = 1; DROP TABLE t; SET VARIABLE b".into();
        assert!(setup(&[bad]).is_err());
        assert_eq!(
            setup(&[param(Kind::Number, Some("3"))]).unwrap(),
            "SET VARIABLE \"p\" = 3;\n"
        );
    }

    #[test]
    fn only_an_inputs_dollar_name_is_rewritten() {
        let sql = "SELECT $region, $1, '$region', $$ $region $$, \"$region\", a$region, $other -- $region\nFROM t WHERE r = $region";
        let out = rewrite(sql, &["region"]);
        assert_eq!(
            out.text,
            "SELECT getvariable('region'), $1, '$region', $$ $region $$, \"$region\", a$region, $other -- $region\nFROM t \
             WHERE r = getvariable('region')"
        );
        // a place after a replacement moves back by the difference; one in it is the whole `$region`
        let after = out.text.find("$1").unwrap();
        assert_eq!(out.to_cell(after, 2), (sql.find("$1").unwrap(), 2));
        assert_eq!(out.to_cell(9, 3), (7, 7));
        let last = out.text.rfind("getvariable").unwrap();
        assert_eq!(out.to_cell(last + 4, 1), (sql.rfind("$region").unwrap(), 7));
        assert_eq!(rewrite("SELECT 1", &["x"]).text, "SELECT 1");
    }

    #[test]
    fn inline_writes_the_literal() {
        let mut p = param(Kind::Text, Some("it's"));
        p.name = "w".into();
        assert_eq!(inline("SELECT $w, '$w'", &[p]).unwrap(), "SELECT 'it''s', '$w'");
        let mut bad = param(Kind::Number, Some("1 OR 1=1"));
        bad.name = "n".into();
        assert!(inline("SELECT $n", &[bad]).is_err());
    }
}
