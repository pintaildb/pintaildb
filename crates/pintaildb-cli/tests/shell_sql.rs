//! What SQL can do only in the shell: a table name alone as a query, `getenv`, and `.log` of what ran.

use std::process::{Command, Stdio};

/// What the shell prints for the commands, in CSV, its errors after its results.
fn shell(arguments: &[&str], commands: &[&str]) -> String {
    let mut shell = Command::new(env!("CARGO_BIN_EXE_pintaildb"));
    shell.args(["-no-init", "-csv", "-noheader", "-bail"]).args(arguments);
    for command in commands {
        shell.args(["-c", command]);
    }
    let output = shell
        .env("SHELL_SQL_TEST", "from outside")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap() + &String::from_utf8(output.stderr).unwrap()
}

#[test]
fn a_table_name_alone_is_a_query() {
    let tables = "CREATE TABLE t AS SELECT 1 AS i; CREATE SCHEMA s; CREATE TABLE s.\"a b\" AS SELECT 2 AS i;";
    assert_eq!(
        shell(
            &[],
            &[tables, "t;", "s.\"a b\";", "memory.s.\"a b\"", "t; SELECT 3; t;"]
        ),
        "1\n2\n2\n1\n3\n1\n"
    );
    // a statement before it on the line may make the table
    assert_eq!(shell(&[], &["CREATE VIEW v AS SELECT 4; v;"]), "4\n");
    // echo shows what was typed or what it became, and the result follows
    assert!(shell(&["-echo"], &[tables, "t;"]).ends_with("t;\n1\n"));
}

#[test]
fn an_unknown_name_says_what_is_wrong() {
    let missing = shell(&[], &["CREATE TABLE orders(i INT);", "ordrs;"]);
    assert!(
        missing.contains("Catalog Error") && missing.contains("orders"),
        "{missing}"
    );
    let misspelled = shell(&[], &["COMIT;"]);
    assert!(
        misspelled.contains("Parser Error") && misspelled.contains("Did you mean \"COMMIT\"?"),
        "{misspelled}"
    );
    // the open transaction goes on, and what it did is not lost
    assert_eq!(
        shell(&[], &["BEGIN; CREATE TABLE t AS SELECT 5; t;", "COMMIT;", "t;"]),
        "5\n5\n"
    );
}

#[test]
fn getenv_reads_the_environment() {
    assert_eq!(
        shell(
            &[],
            &["SELECT getenv('SHELL_SQL_TEST'), getenv('SHELL_SQL_TEST_2') = '', getenv(NULL) IS NULL;"]
        ),
        "from outside,true,true\n"
    );
    assert_eq!(
        shell(
            &[],
            &["SELECT getenv(n) FROM (VALUES ('SHELL_SQL_TEST'), (NULL), ('A=B')) v(n);"]
        ),
        "from outside\nNULL\n\n"
    );
}

#[test]
fn getenv_is_refused_without_external_access() {
    let refused = "Permission Error: getenv is disabled through configuration";
    for (arguments, commands) in [
        (vec!["-safe"], vec!["SELECT getenv('SHELL_SQL_TEST');"]),
        (vec![], vec![".safe_mode", "SELECT getenv('SHELL_SQL_TEST');"]),
        (
            vec![],
            vec![
                "SET enable_external_access = false;",
                "SELECT getenv('SHELL_SQL_TEST');",
            ],
        ),
        (
            vec![],
            vec!["SET enable_external_access = false; SELECT getenv('SHELL_SQL_TEST');"],
        ),
        (
            vec![],
            vec![
                "PREPARE p AS SELECT getenv($1);",
                "SET enable_external_access = false;",
                "EXECUTE p('SHELL_SQL_TEST');",
            ],
        ),
    ] {
        let shown = shell(&arguments, &commands);
        assert!(
            shown.contains(refused) && !shown.contains("from outside"),
            "{commands:?}: {shown}"
        );
    }
}

#[test]
fn log_writes_a_line_for_each_statement() {
    let folder = std::env::temp_dir().join(format!("pintaildb-log-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("statements.log");
    let start = format!(".log '{}'", file.display());
    assert_eq!(
        shell(
            &[],
            &[
                &start,
                "SELECT 1; SELECT\n 2;",
                "CREATE SECRET (TYPE s3, SECRET 'hunter2');",
                ".log off",
                "SELECT 3;"
            ]
        ),
        "1\n2\n3\n"
    );
    // a later shell writes on at the end
    shell(&[], &[&start, "FROM nothing;"]);
    let log = std::fs::read_to_string(&file).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 4, "{log}");
    for (line, end) in lines.iter().zip([
        "| SELECT 1; | ok",
        "| SELECT 2; | ok",
        "| (a statement with a password or a key) | ok",
        "| FROM nothing; | error: Catalog Error: Table with name nothing does not exist!",
    ]) {
        assert!(line.contains(" UTC | ") && line.ends_with(end), "{line}");
    }
    assert!(!log.contains("hunter2"));
    let failed = shell(&[], &[&format!(".log '{}'", folder.display())]);
    assert!(failed.contains("cannot open"), "{failed}");
    std::fs::remove_dir_all(&folder).unwrap();
}
