//! The result of the last `-c` keeps only the rows the shell draws: what it prints is what it prints of a result that
//! keeps them all, which that of a `-c` with another after it does.

use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pintaildb"))
        .arg("-no-init")
        .args(args)
        .output()
        .unwrap()
}

fn stdout(args: &[&str]) -> String {
    let output = run(args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// What follows the command that is compared, and prints nothing.
const MORE: [&str; 2] = ["-c", "SET threads = 2"];

#[test]
fn the_last_command_prints_what_one_before_it_does() {
    let mut queries: Vec<String> = [0, 1, 39, 40, 41, 43, 44, 45, 86, 87, 2048, 5000, 1_000_000]
        .iter()
        .map(|rows| format!("SELECT i, 'row ' || i AS s, [i, NULL] AS l FROM range({rows}) t(i)"))
        .collect();
    queries.extend(
        [
            "SELECT i FROM range(300000) t(i) WHERE i % 1000 = 7",
            "SELECT i, -i AS j FROM range(300000) t(i) ORDER BY j",
            "SELECT i FROM range(100000) t(i) UNION ALL SELECT -i FROM range(100000) t(i)",
            "SELECT i % 5000 AS g, count(*) FROM range(300000) t(i) GROUP BY g ORDER BY g",
            "SELECT i FROM range(300000) t(i) LIMIT 100000 OFFSET 1234",
            "CREATE TABLE t AS SELECT i, i::VARCHAR AS s FROM range(500000) t(i); FROM t",
            "SELECT 1; SELECT i FROM range(5000) t(i)",
            "DESCRIBE SELECT 1 AS a, 2 AS b",
            "WITH c AS MATERIALIZED (SELECT i FROM range(100000) t(i)) SELECT a.i FROM c a JOIN c b USING (i) ORDER BY 1",
        ]
        .map(String::from),
    );
    let settings: [&[&str]; 5] = [
        &[],
        &["-cmd", ".maxrows 5"],
        &["-cmd", ".maxrows 0"],
        &["-cmd", ".columns"],
        &["-csv"],
    ];
    for query in &queries {
        for setting in settings {
            let mut last = setting.to_vec();
            last.extend(["-c", query]);
            let mut before = last.clone();
            before.extend(MORE);
            assert_eq!(stdout(&last), stdout(&before), "{last:?}");
        }
    }
}

#[test]
fn a_describe_of_many_columns_shows_them_all() {
    let columns: Vec<String> = (0..200).map(|i| format!("{i} AS c{i}")).collect();
    let query = format!("DESCRIBE SELECT {}", columns.join(", "));
    let text = stdout(&["-c", &query]);
    assert!((0..200).all(|i| text.contains(&format!("c{i} "))), "{text}");
}

#[test]
fn a_result_that_is_read_again_keeps_its_rows() {
    let rows = "SELECT i FROM range(100000) t(i)";
    let sum = "SELECT count(*), sum(i) FROM _";
    let both = format!("{rows}; {sum}");
    for args in [
        vec!["-csv", "-cmd", ".mode duckbox", "-c", rows, "-c", sum],
        vec!["-c", &both],
        vec![":memory:", rows, sum],
    ] {
        assert!(stdout(&args).contains("4999950000"), "{args:?}");
    }
    assert!(stdout(&["-c", rows, "-c", ".last"]).contains(" 51234 "));
}

#[test]
fn an_error_in_a_row_that_is_not_shown_is_an_error() {
    let output = run(&[
        "-c",
        "SELECT CASE WHEN i = 50000 THEN 'x' ELSE '1' END::INTEGER FROM range(100000) t(i)",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Conversion Error"));
    assert!(output.stdout.is_empty());
}
