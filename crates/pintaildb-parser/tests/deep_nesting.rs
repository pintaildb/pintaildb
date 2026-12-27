//! Deeply nested queries parse in a time that grows with their length, not twofold with each level.

use pintaildb_parser::parse_ast;
use std::time::{Duration, Instant};

/// Parses `sql`, which has to take no longer than a slow machine needs for a text of this length.
fn parse(sql: &str) -> Result<usize, String> {
    let start = Instant::now();
    let result = parse_ast(sql)
        .map(|statements| statements.len())
        .map_err(|e| e.to_string());
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{} took {:?}",
        &sql[..60],
        start.elapsed()
    );
    result
}

fn nested(open: &str, inner: &str, close: &str, levels: usize) -> String {
    format!("{}{inner}{}", open.repeat(levels), close.repeat(levels))
}

#[test]
fn nested_with_clauses() {
    for body in [
        "DELETE FROM t",
        "INSERT INTO t VALUES (1)",
        "UPDATE t SET x = 1",
        "SELECT 1",
    ] {
        assert_eq!(
            parse(&nested("WITH a AS (", body, &format!(") {body}"), 40)),
            Ok(1),
            "{body}"
        );
    }
    let error = parse(&nested("WITH a AS (", "DELETE FROM", ") DELETE FROM t", 40)).unwrap_err();
    assert!(error.contains("syntax error at or near \")\""), "{error}");
}

#[test]
fn nested_joins() {
    let join = |end: &str| {
        format!(
            "SELECT * FROM {}",
            nested("t JOIN (", &format!("t JOIN t {end}"), &format!(") {end}"), 60)
        )
    };
    assert_eq!(parse(&join("ON true")), Ok(1));
    assert_eq!(parse(&join("NEAREST BY DISTANCE x")), Ok(1));
    assert!(parse(&format!("SELECT * FROM {};", "t JOIN (".repeat(60))).is_err());
}

#[test]
fn nested_parentheses() {
    assert_eq!(parse(&nested("(", "SELECT 1", ")", 60)), Ok(1));
    assert_eq!(
        parse(&format!("SELECT * FROM {}", nested("(", "SELECT 1", ")", 60))),
        Ok(1)
    );
    assert_eq!(
        parse(&format!("SELECT * FROM {}", nested("(", "t JOIN t ON true", ")", 60))),
        Ok(1)
    );
}

#[test]
fn runs_of_prefix_operators() {
    for run in ["- ", "- + "] {
        assert!(parse(&format!("SELECT {};", run.repeat(20_000))).is_err());
        assert!(parse(&format!("SELECT 1 + {};", run.repeat(20_000))).is_err());
        assert!(parse(&format!("SELECT {}@ ;", run.repeat(20_000))).is_err());
        assert_eq!(parse(&format!("SELECT {}~ 1", run.repeat(50))), Ok(1));
    }
}
