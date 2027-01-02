//! Views, macros and tables that older versions stored in a form of their own. The files are in `fixtures/older_views`.

use pintaildb::{Connection, Database};
use std::io::Read;
use std::path::{Path, PathBuf};

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let row = |row| {
        let values = (0..result.column_count()).map(|column| result.try_value(column, row).unwrap());
        values
            .map(|value| value.try_to_string().unwrap())
            .collect::<Vec<_>>()
            .join("|")
    };
    (0..result.row_count()).map(row).collect::<Vec<_>>().join(" ")
}

/// Runs `check` on the file as it came, and after it was written back.
fn with_file(name: &str, check: impl Fn(&mut Connection)) {
    let stored = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/older_views/{name}.db.gz"));
    let file: PathBuf = std::env::temp_dir().join(format!("pintaildb-older-views-{}-{name}.db", std::process::id()));
    let mut bytes = Vec::new();
    let stored = std::fs::File::open(stored).unwrap();
    flate2::read::GzDecoder::new(stored).read_to_end(&mut bytes).unwrap();
    std::fs::write(&file, bytes).unwrap();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let attach = format!("ATTACH '{}' AS old", file.display());
    connection.query(&attach).unwrap();
    check(&mut connection);
    for sql in [
        "CREATE TABLE old.unrelated (i INTEGER)",
        "CHECKPOINT old",
        "DETACH old",
        &attach,
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    check(&mut connection);
    drop(connection);
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn casts_to_arrays_keep_their_size() {
    with_file("array_cast_v1_5", |connection| {
        let sql = "SELECT sql FROM pintaildb_views() WHERE database_name = 'old' AND view_name = 'v'";
        assert_eq!(
            rows(connection, sql),
            "CREATE VIEW v AS SELECT CAST(e AS FLOAT[3]) AS x FROM t;"
        );
        let sql = "SELECT v.x, w.x FROM old.v, old.w WHERE v.x = w.x[1] ORDER BY ALL";
        assert_eq!(
            rows(connection, sql),
            "[1.0, 2.0, 3.0]|[[1.0, 2.0, 3.0]] [4.0, 5.0, 6.0]|[[4.0, 5.0, 6.0]]"
        );
        assert_eq!(rows(connection, "SELECT old.main.m([1, 2, 3])"), "[1.0, 2.0, 3.0]");
        connection.query("INSERT INTO old.g (e) VALUES ([1, 2, 3])").unwrap();
        assert!(connection.query("INSERT INTO old.g (e) VALUES ([1, 2])").is_err());
    });
}

#[test]
fn casts_to_enums_keep_their_values() {
    with_file("enum_cast_v1_0", |connection| {
        assert_eq!(rows(connection, "FROM old.v"), "b it's");
        assert_eq!(rows(connection, "FROM old.w"), "b it's");
        assert_eq!(rows(connection, "SELECT old.main.m('b')"), "b");
        assert!(connection.query("SELECT old.main.m('c')").is_err());
        assert_eq!(rows(connection, "FROM old.d"), "1.24");
        connection.query("INSERT INTO old.g (s) VALUES ('b')").unwrap();
        assert!(connection.query("INSERT INTO old.g (s) VALUES ('c')").is_err());
    });
}

#[test]
fn comments_on_columns_of_views_stay_in_older_storage_versions() {
    let file = std::env::temp_dir().join(format!("pintaildb-older-view-comments-{}.db", std::process::id()));
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let sql = "SELECT string_agg(column_name || '=' || coalesce(comment, '-'), ' ' ORDER BY table_name, column_index) \
               FROM pintaildb_columns() WHERE database_name = 'old' AND table_name IN ('v', 'w', 'x')";
    for version in ["v1.0.0", "v1.2.0", "v1.5.0", "v2.0.0"] {
        for statement in [
            &format!("ATTACH '{}' AS old (STORAGE_VERSION '{version}')", file.display()),
            "CREATE TABLE old.t (i INTEGER, n DOUBLE)",
            "CREATE VIEW old.v AS SELECT i, n FROM old.t",
            "CREATE VIEW old.w (a, b) AS SELECT i, n FROM old.t",
            // (the names of the query, the other way round)
            "CREATE VIEW old.x (n, i) AS SELECT i, n FROM old.t",
            "USE old",
            "COMMENT ON COLUMN v.n IS 'one'",
            "COMMENT ON COLUMN w.b IS 'two'",
            "COMMENT ON COLUMN x.n IS 'three'",
            "USE memory",
        ] {
            connection
                .query(statement)
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
        // saved twice: the second time from what the file said
        for _ in 0..2 {
            for statement in [
                "INSERT INTO old.t VALUES (1, 2)",
                "CHECKPOINT old",
                "DETACH old",
                &format!("ATTACH '{}' AS old", file.display()),
            ] {
                connection
                    .query(statement)
                    .unwrap_or_else(|e| panic!("{statement}: {e}"));
            }
            assert_eq!(
                rows(&mut connection, sql),
                "i=- n=one a=- b=two n=three i=-",
                "{version}"
            );
        }
        connection.query("DETACH old").unwrap();
        std::fs::remove_file(&file).unwrap();
    }
}
