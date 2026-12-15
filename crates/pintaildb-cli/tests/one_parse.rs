//! The shell parses a line once, with the session's parser settings, and runs the statements as parsed. A statement
//! that changes those settings has the rest of its line parsed again, so each statement parses as it would alone.

use std::io::Write;
use std::process::{Command, Stdio};

/// What the shell prints for `input`, read from its standard input, in CSV.
fn shell(input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(["-no-init", "-csv", "-noheader"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap()
}

#[test]
fn a_setting_changed_on_a_line_applies_to_the_rest_of_it() {
    assert_eq!(
        shell("SELECT 7 / 2; SET integer_division = true; SELECT 7 / 2; RESET integer_division; SELECT 7 / 2;\n"),
        "3.5\n3\n3.5\n"
    );
    assert_eq!(
        shell("SET preserve_identifier_case = false; SELECT \"mixed\" FROM (SELECT 1 AS Mixed);\n"),
        "1\n"
    );
    assert_eq!(
        shell("SET regex_match_operator_semantics = 'full'; SELECT 'ab' ~ 'a', 'ab' ~ 'ab';\n"),
        "false,true\n"
    );
    let deep = shell("SELECT ((((1)))); SET max_expression_depth = 3; SELECT ((((1)))); SELECT 2;\n");
    assert!(
        deep.starts_with("1\nParser Error: Max expression depth limit of 3 exceeded"),
        "{deep}"
    );
    assert!(!deep.contains("\n2\n"), "{deep}");
}

#[test]
fn errors_point_into_the_statement_they_are_in() {
    let error = shell("SELECT 1;   SELECT\n  2 +\n  nosuch;\n");
    assert!(error.starts_with("1\nBinder Error:"), "{error}");
    assert!(error.contains("LINE 3:   nosuch;\n          ^^^^^^"), "{error}");
}

#[test]
fn a_parse_error_runs_nothing_of_its_line_and_aborts_the_transaction() {
    let output = shell(
        "CREATE TABLE t (i INT); BEGIN; INSERT INTO t VALUES (1);\nSELECT 41; SELECT 1 +;\nCOMMIT; SELECT count(*) FROM t;\n",
    );
    // what it printed, and then its errors
    assert!(output.starts_with("0\nParser Error:"), "{output}");
}
