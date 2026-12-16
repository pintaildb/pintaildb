//! `parse_expression`: one select-list expression, and errors for anything else.

use pintaildb_parser::ast::{ExprKind, Statement};
use pintaildb_parser::{parse_ast, parse_expression};

/// The expression `SELECT {text}` gives, as printed back.
fn via_select(text: &str) -> String {
    let Some(Statement::Select(select)) = parse_ast(&format!("SELECT {text}")).unwrap().pop() else {
        panic!("not a SELECT");
    };
    let text = select.to_string();
    text.strip_prefix("SELECT ").unwrap_or(&text).to_string()
}

#[test]
fn parses_what_a_select_list_item_parses() {
    for text in [
        "price * qty",
        "sum(x) FILTER (WHERE y > 1)",
        "CASE WHEN a THEN 1 ELSE 2 END",
        "row_number() OVER (PARTITION BY g ORDER BY t DESC)",
        "CAST(a AS BIGINT)",
        "a IN (1, 2, 3)",
        "'it''s'",
        "\"Odd Name\".x",
        "* EXCLUDE (c)",
        "COLUMNS('a.*')",
        "[1, 2][1]",
        "x -> x + 1",
    ] {
        let expression = parse_expression(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert_eq!(expression.to_string(), via_select(text), "{text}");
    }
}

#[test]
fn keeps_the_alias() {
    let expression = parse_expression("a + 1 AS b").unwrap();
    assert_eq!(expression.alias, "b");
    assert!(matches!(parse_expression("a").unwrap().kind, ExprKind::ColumnRef(_)));
}

#[test]
fn rejects_anything_but_one_expression() {
    for text in [
        "a, b",
        "a FROM t",
        "a WHERE b",
        "a GROUP BY a",
        "1 ORDER BY 1",
        "1 LIMIT 1",
        "1; SELECT 2",
        "1 UNION SELECT 2",
        "a QUALIFY true",
    ] {
        let error = parse_expression(text).expect_err(text);
        assert!(error.to_string().contains("single expression"), "{text}: {error}");
    }
}

#[test]
fn syntax_errors_stay_syntax_errors() {
    assert!(parse_expression("a +").is_err());
    assert!(parse_expression("").is_err());
}
