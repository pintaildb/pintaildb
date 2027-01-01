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

const VALUES: &str = "CREATE TABLE p AS SELECT * FROM (VALUES (1, 4), (2, 3), (3, 4), (4, 4), (5, 3)) t(d, v); ";

/// A query for the rows of each match of `pattern` in the values 4, 3, 4, 4, 3, where `a` is a 4.
fn query(pattern: &str, b: &str) -> String {
    format!(
        "SELECT n FROM p MATCH_RECOGNIZE (ORDER BY d MEASURES count(*) AS n PATTERN ({pattern}) DEFINE a AS v = 4, \
         b AS {b})"
    )
}

fn matches(pattern: &str, b: &str) -> String {
    shell(&format!("{VALUES}{}", query(pattern, b)))
}

const REFUSED: &str = "Prepared statement parameters cannot be used directly";

#[test]
fn a_question_mark_in_a_pattern_is_no_parameter() {
    assert_eq!(matches("a? b", "v = 3"), "2\n2\n");
    assert_eq!(matches("a?? b", "v = 3"), "2\n2\n");
    assert_eq!(matches("a+? b", "v = 3"), "2\n3\n");
    assert_eq!(matches("a*? b", "v = 3"), "2\n3\n");
    assert_eq!(matches("a{1,2}? b", "v = 3"), "2\n3\n");
    assert_eq!(matches("a{2,4}? b", "v = 3"), "3\n");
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
fn a_question_mark_in_a_text_a_name_or_a_comment_is_no_parameter() {
    assert_eq!(shell("SELECT 'a?', 1 AS \"b?\" /* ? */ -- ?"), "a?,1\n");
}

#[test]
fn a_prepared_statement_takes_parameters() {
    assert_eq!(shell("PREPARE q AS SELECT ? + 1; EXECUTE q(2)"), "3\n");
    let prepared = format!("{VALUES}PREPARE q AS {}; EXECUTE q(3)", query("a? b", "v = ?"));
    assert_eq!(shell(&prepared), "2\n2\n");
}

#[test]
fn each_statement_of_a_line_is_looked_at_alone() {
    let pattern = query("a? b", "v = 3");
    let output = shell(&format!("{VALUES}{pattern}; SELECT 7; SELECT ?; SELECT 8"));
    assert!(output.starts_with("2\n2\n7\n"), "{output}");
    assert!(output.contains(REFUSED) && !output.contains("8\n"), "{output}");
}
