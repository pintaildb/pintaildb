//! An ALTER whose expression only its connection can bind the same way: the rows are the same once the log is replayed.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn rows_of_an_altered_column_are_the_same_after_the_log_is_replayed() {
    let folder = std::env::temp_dir().join(format!("pintaildb_logged_alters_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for (number, (setup, alter)) in [
        // the macro of the same name in the file is another one
        (
            "CREATE MACRO twice(x) AS x * 1000",
            "ALTER k TYPE BIGINT USING twice(k)",
        ),
        // the file has no such macro
        ("CREATE MACRO other(x) AS x * 7", "ALTER k TYPE BIGINT USING other(k)"),
        (
            "CREATE TEMP MACRO mine(x) AS x * 9",
            "ALTER k TYPE BIGINT USING mine(k)",
        ),
        ("CREATE TEMP MACRO five() AS 5", "ADD COLUMN c INTEGER DEFAULT five()"),
        ("SET integer_division = true", "ALTER k TYPE DOUBLE USING k / 4"),
        ("SELECT 1", "ADD COLUMN c DOUBLE DEFAULT random()"),
        ("SELECT 1", "ALTER k TYPE DOUBLE USING k * random()"),
        ("SELECT 1", "ADD COLUMN c TIMESTAMPTZ DEFAULT now()"),
        ("SELECT 1", "ALTER k TYPE BIGINT USING twice(k)"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = folder.join(format!("{number}.db"));
        let attach = format!("ATTACH '{}' AS w", path.display());
        let rows = "SELECT list(t::VARCHAR ORDER BY rowid) FROM w.t t";
        let before = {
            let mut c = Database::open_in_memory().unwrap().connect().unwrap();
            run(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
            run(&mut c, &attach);
            run(&mut c, "CREATE MACRO w.twice(x) AS x * 2");
            run(&mut c, "CREATE TABLE w.t AS SELECT 10 AS k UNION ALL SELECT 22");
            run(&mut c, "CHECKPOINT w");
            if alter.ends_with("twice(k)") && setup == "SELECT 1" {
                run(&mut c, "USE w");
            }
            run(&mut c, setup);
            run(&mut c, &format!("ALTER TABLE w.t {alter}"));
            one(&mut c, rows)
        };
        assert!(
            path.with_extension("db.wal").exists(),
            "{alter}: the log is still there"
        );
        let mut c = Database::open_in_memory().unwrap().connect().unwrap();
        run(&mut c, &attach);
        assert_eq!(one(&mut c, rows), before, "{alter}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}
