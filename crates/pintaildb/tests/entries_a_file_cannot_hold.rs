//! The log is written from what the catalog has. An entry that a database file can't hold yet is refused before it is
//! created, as nothing that comes after it would reach the file otherwise.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect();
    rows.join("\n")
}

const CREATE: [&str; 7] = [
    "CREATE TRIGGER g AFTER INSERT ON t FOR EACH STATEMENT \
     MERGE INTO other USING t ON t.i = other.i WHEN MATCHED THEN DELETE",
    "CREATE TRIGGER g AFTER INSERT ON t FOR EACH STATEMENT INSERT INTO other SELECT count(*) FROM (DESCRIBE t)",
    "CREATE VIEW v AS DESCRIBE t",
    "CREATE VIEW v AS FROM (SHOW TABLES)",
    "CREATE OR REPLACE VIEW v AS FROM (SUMMARIZE t)",
    "CREATE MACRO f() AS TABLE FROM (DESCRIBE t)",
    "CREATE MACRO f() AS (SELECT count(*) FROM (DESCRIBE t))",
];

/// Once a file can hold one of these, it is created, and what comes after it is saved all the same.
#[test]
fn what_comes_after_it_is_saved() {
    let folder = std::env::temp_dir().join(format!("pintaildb-cannot-hold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for (at, create) in CREATE.iter().enumerate() {
        for in_transaction in [false, true] {
            let path = folder.join(format!("{at}-{in_transaction}.db"));
            let path = path.to_str().unwrap();
            {
                let mut c = Database::open(path, false).unwrap().connect().unwrap();
                rows(&mut c, "CREATE TABLE t AS SELECT 1 AS i");
                rows(&mut c, "CREATE TABLE other(i INTEGER)");
                if in_transaction {
                    rows(&mut c, "BEGIN");
                }
                let error = c.query(create).err().map(|error| error.to_string());
                if let Some(error) = &error {
                    assert!(
                        error.contains("to a database file is not yet ported"),
                        "{create}: {error}"
                    );
                }
                if in_transaction {
                    rows(&mut c, "ROLLBACK");
                }
                rows(&mut c, "INSERT INTO other VALUES (5)");
            }
            let mut c = Database::open(path, false).unwrap().connect().unwrap();
            assert_eq!(
                rows(&mut c, "FROM other"),
                "5",
                "{create}, in a transaction: {in_transaction}"
            );
        }
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn what_no_file_holds_is_created() {
    for create in CREATE {
        let mut c = Database::open_in_memory().unwrap().connect().unwrap();
        rows(&mut c, "CREATE TABLE t AS SELECT 1 AS i");
        rows(&mut c, "CREATE TABLE other(i INTEGER)");
        rows(&mut c, create);
    }
    let path = std::env::temp_dir().join(format!("pintaildb-cannot-hold-temp-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut c = Database::open(path.to_str().unwrap(), false)
            .unwrap()
            .connect()
            .unwrap();
        for sql in [
            "CREATE TABLE t AS SELECT 1 AS i",
            "CREATE TEMP VIEW v AS DESCRIBE t",
            "CREATE TEMP MACRO f() AS TABLE FROM (DESCRIBE t)",
            "CREATE VIEW w AS FROM t",
            "CREATE VIEW IF NOT EXISTS w AS DESCRIBE t",
            "CREATE MACRO m() AS TABLE FROM t",
            "CREATE MACRO IF NOT EXISTS m() AS TABLE FROM (DESCRIBE t)",
        ] {
            rows(&mut c, sql);
        }
        assert_eq!(rows(&mut c, "SELECT count(*) FROM v"), "1");
        assert_eq!(rows(&mut c, "FROM w"), "1");
    }
    std::fs::remove_file(&path).unwrap();
}
