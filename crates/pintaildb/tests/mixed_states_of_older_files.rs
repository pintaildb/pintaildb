//! The file `fixtures/mixed_states/mixed.db` is one of v0.3.0, which let CASE and lists mix the saved states of different
//! aggregates: it has a view, a macro, a trigger, an index, a check, a default and a generated column that do, and rows in
//! its log. It opens and is written as before; only what uses such an expression fails, and can be dropped.

use pintaildb::{Connection, Database};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The file with its log, in a folder of its own.
fn unpacked(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("pintaildb_mixed_states_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for file in ["mixed.db", "mixed.db.wal"] {
        let packed = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/mixed_states/{file}.gz"));
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(packed).unwrap())
            .read_to_end(&mut bytes)
            .unwrap();
        std::fs::write(folder.join(file), bytes).unwrap();
    }
    folder.join("mixed.db")
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The number of rows of `table`, and the sum of their `r`.
fn rows(connection: &mut Connection, table: &str) -> String {
    let sql = format!("SELECT count(*) || '|' || sum(r) FROM {table}");
    let result = connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

const TABLES: [(&str, &str); 4] = [
    ("with_index", "300|45150"),
    ("with_check", "2|3"),
    ("with_default", "2|3"),
    ("with_generated", "2|3"),
];

#[test]
fn only_what_mixes_states_fails() {
    let path = unpacked("fails");
    for again in [false, true] {
        let db = Database::open(&path, false).unwrap();
        let mut c = db.connect().unwrap();
        for (table, expected) in TABLES {
            assert_eq!(rows(&mut c, table), expected, "{table}, opened again: {again}");
        }
        for sql in [
            "FROM mixed_view",
            "FROM mixed_macro()",
            "SELECT g FROM with_generated",
            "INSERT INTO with_trigger VALUES (3)",
            "INSERT INTO with_check VALUES (3)",
            "INSERT INTO with_default (r) VALUES (3)",
        ] {
            let error = c.query(sql).expect_err(sql).to_string();
            assert!(
                error.contains("AGGREGATE_STATE and AGGREGATE_STATE")
                    || error.contains("AGGREGATE_STATE, AGGREGATE_STATE"),
                "{sql}: {error}"
            );
        }
        for sql in [
            "INSERT INTO with_index VALUES (3)",
            "UPDATE with_index SET r = 0",
            "DELETE FROM with_index",
        ] {
            let error = c.query(sql).expect_err(sql).to_string();
            assert!(
                error.contains("its index mixed_index can't be evaluated (dropping the index helps)")
                    || error.contains("its index \"mixed_index\" can't be evaluated (dropping the index helps)"),
                "{sql}: {error}"
            );
        }
        // the log has rows that the tree of the index lacks
        let error = c.query("CHECKPOINT").expect_err("CHECKPOINT").to_string();
        assert!(error.contains("dropping the index helps"), "{error}");
        run(&mut c, "CREATE OR REPLACE TABLE other AS SELECT 42 AS x");
    }
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn it_can_be_dropped() {
    for first in ["", "CHECKPOINT", "CREATE TABLE other AS SELECT 42 AS x"] {
        let path = unpacked("dropped");
        {
            let db = Database::open(&path, false).unwrap();
            let mut c = db.connect().unwrap();
            if !first.is_empty() {
                // (that a CHECKPOINT is refused is tested above)
                let _ = c.query(first);
            }
            for sql in [
                "DROP VIEW mixed_view",
                "DROP MACRO TABLE mixed_macro",
                "DROP TRIGGER mixed_trigger ON with_trigger",
                "DROP INDEX mixed_index",
                "ALTER TABLE with_default ALTER d DROP DEFAULT",
                "ALTER TABLE with_generated DROP COLUMN g",
                "CREATE TABLE without_check AS FROM with_check",
                "DROP TABLE with_check",
                "ALTER TABLE without_check RENAME TO with_check",
            ] {
                run(&mut c, sql);
            }
            for (table, _) in TABLES {
                run(&mut c, &format!("INSERT INTO {table} (r) VALUES (1000)"));
                run(&mut c, &format!("UPDATE {table} SET r = 2000 WHERE r = 1000"));
            }
            run(&mut c, "INSERT INTO with_trigger VALUES (3)");
            run(&mut c, "CHECKPOINT");
        }
        let db = Database::open(&path, false).unwrap();
        let mut c = db.connect().unwrap();
        for (table, expected) in TABLES {
            let (count, sum) = expected.split_once('|').unwrap();
            let (count, sum): (i64, i64) = (count.parse().unwrap(), sum.parse().unwrap());
            assert_eq!(
                rows(&mut c, table),
                format!("{}|{}", count + 1, sum + 2000),
                "{table}, {first:?}"
            );
        }
        drop((c, db));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
