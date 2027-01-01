//! A MERGE or an upsert that changes no row leaves the table as it was: another connection can alter it meanwhile.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

const ALTER: &str = "ALTER TABLE t ADD COLUMN w INTEGER";

const MERGES: &[&str] = &[
    "MERGE INTO t USING (SELECT 9 AS k) s ON t.k = s.k WHEN MATCHED THEN UPDATE SET v = 0",
    "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED THEN DO NOTHING",
    "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED AND t.v > 5 THEN DELETE",
    "MERGE INTO t USING (SELECT 1 AS k WHERE false) s ON t.k = s.k WHEN NOT MATCHED THEN INSERT VALUES (3, 3)",
];
const UPSERTS: &[&str] = &[
    "INSERT INTO t VALUES (1, 5) ON CONFLICT DO NOTHING",
    "INSERT INTO t VALUES (1, 5), (2, 5) ON CONFLICT (k) DO NOTHING",
    "INSERT INTO t VALUES (1, 5) ON CONFLICT (k) DO UPDATE SET v = 9 WHERE false",
];

/// Two connections to a database with `t`, in memory or in `file`, where a checkpoint has written its rows.
fn two(file: Option<&std::path::Path>, key: &str) -> (Connection, Connection) {
    let database = match file {
        Some(file) => Database::open(file, false).unwrap(),
        None => Database::open_in_memory().unwrap(),
    };
    let (mut first, second) = (database.connect().unwrap(), database.connect().unwrap());
    rows(
        &mut first,
        &format!("CREATE OR REPLACE TABLE t (k INTEGER {key}, v INTEGER)"),
    );
    rows(&mut first, "INSERT INTO t VALUES (1, 1), (2, 2)");
    if file.is_some() {
        rows(&mut first, "CHECKPOINT");
    }
    (first, second)
}

/// `statement` in an open transaction, and the ALTER of another connection before it commits.
fn alter_beside_open(file: Option<&std::path::Path>, key: &str, statement: &str) {
    let (mut first, mut second) = two(file, key);
    rows(&mut first, "BEGIN");
    assert_eq!(rows(&mut first, statement), ["0"], "{statement}");
    rows(&mut second, ALTER);
    rows(&mut first, "COMMIT");
    assert_eq!(
        rows(&mut second, "FROM t ORDER BY k"),
        ["1|1|NULL", "2|2|NULL"],
        "{statement}"
    );
}

#[test]
fn another_connection_can_alter_the_table_before_the_commit() {
    let file = std::env::temp_dir().join(format!("pintail_change_nothing_{}.db", std::process::id()));
    let log = format!("{}.wal", file.display());
    let _ = (std::fs::remove_file(&file), std::fs::remove_file(&log));
    for file in [None, Some(file.as_path())] {
        for statement in MERGES {
            alter_beside_open(file, "", statement);
            alter_beside_open(file, "PRIMARY KEY", statement);
        }
        for statement in UPSERTS {
            alter_beside_open(file, "PRIMARY KEY", statement);
        }
    }
    let _ = (std::fs::remove_file(&file), std::fs::remove_file(&log));
}

#[test]
fn a_merge_runs_while_another_connection_alters_the_table() {
    for statement in MERGES {
        for key in ["", "PRIMARY KEY"] {
            let (mut first, mut second) = two(None, key);
            rows(&mut first, "BEGIN");
            rows(&mut first, ALTER);
            assert_eq!(rows(&mut second, statement), ["0"], "{statement}");
            rows(&mut first, "COMMIT");
            assert_eq!(
                rows(&mut second, "FROM t ORDER BY k"),
                ["1|1|NULL", "2|2|NULL"],
                "{statement}"
            );
        }
    }
}

/// One that does change rows is still a conflict, whichever of the two commits first.
#[test]
fn a_change_still_conflicts() {
    for statement in [
        "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED THEN UPDATE SET v = 7",
        "MERGE INTO t USING (SELECT 1 AS k) s ON t.k = s.k WHEN MATCHED THEN DELETE",
        "MERGE INTO t USING (SELECT 3 AS k) s ON t.k = s.k WHEN NOT MATCHED THEN INSERT VALUES (3, 3)",
        "INSERT INTO t VALUES (1, 5), (3, 5) ON CONFLICT DO NOTHING",
        "INSERT INTO t VALUES (1, 5) ON CONFLICT (k) DO UPDATE SET v = 9",
    ] {
        let (mut first, mut second) = two(None, "PRIMARY KEY");
        rows(&mut first, "BEGIN");
        assert_eq!(rows(&mut first, statement), ["1"], "{statement}");
        rows(&mut second, ALTER);
        assert!(first.query("COMMIT").is_err(), "{statement}");
        assert_eq!(
            rows(&mut second, "FROM t ORDER BY k"),
            ["1|1|NULL", "2|2|NULL"],
            "{statement}"
        );
    }
}

/// In one transaction, and with RETURNING: what comes after a statement that changed nothing is saved.
#[test]
fn changes_after_it_are_kept() {
    let (mut first, mut second) = two(None, "PRIMARY KEY");
    rows(&mut first, "BEGIN");
    for statement in MERGES.iter().chain(UPSERTS) {
        let none: [&str; 0] = [];
        assert_eq!(
            rows(&mut first, &format!("{statement} RETURNING *")),
            none,
            "{statement}"
        );
        assert_eq!(rows(&mut first, statement), ["0"], "{statement}");
    }
    rows(
        &mut first,
        "INSERT INTO t VALUES (1, 8), (3, 3) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    for statement in &UPSERTS[..2] {
        assert_eq!(rows(&mut first, statement), ["0"], "{statement}");
    }
    rows(&mut first, "COMMIT");
    assert_eq!(rows(&mut second, "FROM t ORDER BY k"), ["1|8", "2|2", "3|3"]);
    assert!(second.query("INSERT INTO t VALUES (3, 4)").is_err());
}
