//! The shell refuses a statement with a `?` parameter, which has no value there, and names PREPARE. A `?` in the pattern of
//! MATCH_RECOGNIZE is not a parameter.

use std::process::Command;

/// What the shell prints for `sql`, in CSV: its output and then its errors.
fn shell(sql: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .args(["-no-init", "-csv", "-noheader", "-c", sql])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap()
}

/// Counts the rows of each match of `pattern` in the values 4, 3, 4, 4, 3, where `a` is a 4 and `b` a 3.
fn matches(pattern: &str, condition: &str) -> String {
    shell(&format!(
        "CREATE TABLE p AS SELECT * FROM (VALUES (1, 4), (2, 3), (3, 4), (4, 4), (5, 3)) t(d, v); SELECT n FROM p \
         MATCH_RECOGNIZE (ORDER BY d MEASURES count(*) AS n PATTERN ({pattern}) DEFINE a AS v = 4, b AS {condition})"
    ))
}

const REFUSED: &str = "Prepared statement parameters cannot be used directly";

#[test]
fn a_question_mark_in_a_pattern_is_no_parameter() {
    assert_eq!(matches("a? b", "v = 3"), "2\n2\n");
    assert_eq!(matches("a+? b", "v = 3"), "2\n3\n");
    assert_eq!(matches("a*? b", "v = 3"), "2\n3\n");
    assert_eq!(matches("a{1,2}? b", "v = 3"), "2\n3\n");
}

#[test]
fn a_parameter_is_refused() {
    for sql in [
        "SELECT ?",
        "SELECT ?1",
        "EXPLAIN SELECT ?",
        "SELECT 1 LIMIT ?",
        "WITH c AS (SELECT ?) SELECT 1",
        "SELECT 1; SELECT (SELECT ? + 1)",
        "CREATE TABLE t (a INTEGER DEFAULT ?)",
        "SET threads = ?",
    ] {
        let output = shell(sql);
        assert!(output.contains(REFUSED), "{sql}: {output}");
    }
    // beside the `?` of a pattern too
    let output = matches("a? b", "v = ?");
    assert!(output.contains(REFUSED), "{output}");
}

#[test]
fn a_question_mark_in_a_text_or_a_prepared_statement_runs() {
    assert_eq!(shell("SELECT 'a?' -- ?"), "a?\n");
    assert_eq!(shell("PREPARE p AS SELECT ? + 1; EXECUTE p(2)"), "3\n");
}
