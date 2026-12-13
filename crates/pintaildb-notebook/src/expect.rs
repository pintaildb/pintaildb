//! What a SQL cell expects of its result, and whether the result holds to it.
//!
//! A cell may keep one expectation (`"expect"` in the file): of its rows (`rows = 0`, `rows >= 1`) or of the first
//! value of its result, the first column of the first row (`value >= 1000`, `value = 'ok'`). It is checked on the
//! server wherever the cell runs: in the page (a result not read to its end is read on, as a result kept is, to count
//! its rows), by `--run` and by `pintaildb notebook schedule`. A result that doesn't hold to it fails the cell: Run all
//! and `--run` stop there, and a scheduled run calls its webhook.
//!
//! A value is compared as a number when both it and the value expected read as numbers, else as the text the result
//! shows (dates as `2026-12-13`). A result cut before its end (by the limits on kept results) gives only a least number
//! of rows: an expectation that number can't settle fails, saying so.

use pintaildb::arrow::array::{Array, RecordBatch};
use pintaildb::arrow::util::display::ArrayFormatter;
use serde::{Deserialize, Serialize};

use crate::headless::format_options;

/// An expectation, as the cell keeps it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Expect {
    /// `rows` or `value`
    pub of: String,
    /// `=`, `!=`, `<`, `<=`, `>` or `>=`
    pub op: String,
    /// what it is compared with: a whole number for rows; a number or text for a value
    pub value: String,
}

/// Whether a result held to its expectation, and the line that says so.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Pass(String),
    Fail(String),
}

impl Outcome {
    pub fn passed(&self) -> bool {
        matches!(self, Outcome::Pass(_))
    }
    pub fn text(&self) -> &str {
        match self {
            Outcome::Pass(text) | Outcome::Fail(text) => text,
        }
    }
}

const OPS: [&str; 6] = ["=", "!=", "<", "<=", ">", ">="];

impl Expect {
    /// The expectation a cell keeps (`cell.expect`), checked; `Ok(None)` when it has none.
    pub fn of_cell(kept: Option<&serde_json::Map<String, serde_json::Value>>) -> Result<Option<Expect>, String> {
        let Some(kept) = kept else {
            return Ok(None);
        };
        let expect: Expect = serde_json::from_value(serde_json::Value::Object(kept.clone()))
            .map_err(|e| format!("the cell's expectation can't be read: {e}"))?;
        expect.check()?;
        Ok(Some(expect))
    }

    /// Refuses an expectation that can't be checked.
    pub fn check(&self) -> Result<(), String> {
        if !OPS.contains(&self.op.as_str()) {
            return Err(format!(
                "an expectation compares with one of {}, not {:?}",
                OPS.join(" "),
                self.op
            ));
        }
        match self.of.as_str() {
            "rows" if self.value.trim().parse::<u64>().is_ok() => Ok(()),
            "rows" => Err(format!("rows are compared with a whole number, not {:?}", self.value)),
            "value" => Ok(()),
            other => Err(format!("an expectation is of rows or the first value, not {other:?}")),
        }
    }

    /// The expectation in words: `rows = 0`, `the first value ≥ 1000`.
    pub fn describe(&self) -> String {
        let op = match self.op.as_str() {
            "!=" => "≠",
            "<=" => "≤",
            ">=" => "≥",
            op => op,
        };
        match self.of.as_str() {
            "rows" => format!("rows {op} {}", self.value.trim()),
            _ => format!("the first value {op} {}", self.value),
        }
    }

    /// Checks the expectation against a result: `rows` its rows (`exact`: all of them; else at least so many) and
    /// `first` its first value (`None`: no rows; `Some(None)`: NULL).
    pub fn outcome(&self, rows: u64, exact: bool, first: Option<Option<&str>>) -> Outcome {
        let expected = format!("Expected {}", self.describe());
        if self.of == "rows" {
            let want: u64 = self.value.trim().parse().unwrap_or(0);
            let holds = |n: u64| compare(self.op.as_str(), n.cmp(&want));
            let rows_text = plural(rows);
            if exact {
                return if holds(rows) {
                    Outcome::Pass(format!("{expected}: {rows_text}."))
                } else {
                    Outcome::Fail(format!(
                        "{expected}, but there {} {rows_text}.",
                        if rows == 1 { "is" } else { "are" }
                    ))
                };
            }
            // at least `rows`: settled when every count from there on gives the same answer. Counts below `want`
            // compare alike, as do those above it, so the count itself, `want` and the one after it say all
            let now = holds(rows);
            let settled = holds(rows.max(want.saturating_add(1))) == now && (want < rows || holds(want) == now);
            return match (now, settled) {
                (true, true) => Outcome::Pass(format!("{expected}: at least {rows_text}.")),
                (false, true) => Outcome::Fail(format!("{expected}, but there are at least {rows_text}.")),
                _ => Outcome::Fail(format!(
                    "{expected}, but the rows couldn't all be counted: the result was cut after {rows_text}."
                )),
            };
        }
        let actual = match first {
            None => return Outcome::Fail(format!("{expected}, but there are no rows.")),
            Some(None) => return Outcome::Fail(format!("{expected}, but it is NULL.")),
            Some(Some(actual)) => actual,
        };
        let ordering = match (actual.trim().parse::<f64>(), self.value.trim().parse::<f64>()) {
            (Ok(a), Ok(b)) if a.is_finite() && b.is_finite() => a.partial_cmp(&b),
            _ => Some(actual.cmp(self.value.as_str())),
        };
        if ordering.is_some_and(|o| compare(self.op.as_str(), o)) {
            Outcome::Pass(format!("{expected}: it is {actual}."))
        } else {
            Outcome::Fail(format!("{expected}, but it is {actual}."))
        }
    }
}

fn compare(op: &str, ordering: std::cmp::Ordering) -> bool {
    use std::cmp::Ordering::*;
    match op {
        "=" => ordering == Equal,
        "!=" => ordering != Equal,
        "<" => ordering == Less,
        "<=" => ordering != Greater,
        ">" => ordering == Greater,
        _ => ordering != Less,
    }
}

fn plural(n: u64) -> String {
    let digits = n.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{grouped} {}", if n == 1 { "row" } else { "rows" })
}

/// The first value of a result, as the result shows it: `None` when there are no rows, `Some(None)` for NULL.
pub fn first_value(batches: &[RecordBatch]) -> Option<Option<String>> {
    let batch = batches.iter().find(|b| b.num_rows() > 0)?;
    if batch.num_columns() == 0 {
        return None;
    }
    let column = batch.column(0);
    if column.is_null(0) {
        return Some(None);
    }
    let options = format_options();
    let text = ArrayFormatter::try_new(column.as_ref(), &options)
        .ok()
        .and_then(|f| f.value(0).try_to_string().ok())
        .unwrap_or_default();
    Some(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect(of: &str, op: &str, value: &str) -> Expect {
        Expect {
            of: of.into(),
            op: op.into(),
            value: value.into(),
        }
    }

    #[test]
    fn rows_are_counted() {
        let none = expect("rows", "=", "0");
        assert_eq!(
            none.outcome(0, true, None),
            Outcome::Pass("Expected rows = 0: 0 rows.".into())
        );
        assert_eq!(
            none.outcome(3, true, Some(Some("x"))),
            Outcome::Fail("Expected rows = 0, but there are 3 rows.".into())
        );
        assert_eq!(
            expect("rows", ">=", "1").outcome(1, true, Some(Some("x"))),
            Outcome::Pass("Expected rows ≥ 1: 1 row.".into())
        );
        // a result cut after 5,000 rows: enough to say some, not others
        assert!(expect("rows", ">=", "10").outcome(5000, false, None).passed());
        assert_eq!(
            none.outcome(5000, false, None),
            Outcome::Fail("Expected rows = 0, but there are at least 5,000 rows.".into())
        );
        assert!(
            expect("rows", "=", "9000")
                .outcome(5000, false, None)
                .text()
                .contains("couldn't all be counted")
        );
        assert!(
            expect("rows", "<", "9000")
                .outcome(5000, false, None)
                .text()
                .contains("couldn't all be counted")
        );
    }

    #[test]
    fn values_compare_as_numbers_or_text() {
        assert!(
            expect("value", ">=", "1000")
                .outcome(1, true, Some(Some("1250.5")))
                .passed()
        );
        // 812 < 1000 as numbers, though "812" > "1000" as text
        assert_eq!(
            expect("value", ">=", "1000").outcome(1, true, Some(Some("812"))),
            Outcome::Fail("Expected the first value ≥ 1000, but it is 812.".into())
        );
        assert!(expect("value", "=", "ok").outcome(1, true, Some(Some("ok"))).passed());
        assert!(
            expect("value", "<", "2026-12-13")
                .outcome(1, true, Some(Some("2026-01-31")))
                .passed()
        );
        assert!(
            expect("value", "=", "1")
                .outcome(0, true, None)
                .text()
                .ends_with("there are no rows.")
        );
        assert!(
            expect("value", "!=", "1")
                .outcome(1, true, Some(None))
                .text()
                .ends_with("it is NULL.")
        );
    }

    #[test]
    fn a_wrong_expectation_is_refused() {
        assert!(expect("rows", "=", "x").check().is_err());
        assert!(expect("rows", "~", "1").check().is_err());
        assert!(expect("cells", "=", "1").check().is_err());
        let kept = serde_json::json!({ "of": "rows", "op": "=", "value": "0" });
        assert_eq!(
            Expect::of_cell(kept.as_object()).unwrap(),
            Some(expect("rows", "=", "0"))
        );
        assert!(Expect::of_cell(serde_json::json!({ "of": "rows" }).as_object()).is_err());
    }
}
