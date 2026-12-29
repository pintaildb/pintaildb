//! `COPY FROM DATABASE`: what it copied is there to stay, and all of it or nothing.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, statements: &[&str]) {
    for sql in statements {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn count(connection: &mut Connection, sql: &str) -> usize {
    connection
        .query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .row_count()
}

const SOURCE: &[&str] = &[
    "CREATE SCHEMA a",
    "CREATE SCHEMA a.s",
    "CREATE SCHEMA s",
    "CREATE TABLE a.s.t (i INTEGER UNIQUE)",
    "CREATE TABLE s.t (i INTEGER)",
    "CREATE TABLE t (i INTEGER)",
    "INSERT INTO a.s.t VALUES (1)",
    "INSERT INTO s.t SELECT * FROM range(3)",
    "INSERT INTO t SELECT * FROM range(5)",
];

#[test]
fn a_copied_database_is_there_without_a_checkpoint() {
    let directory = std::env::temp_dir().join(format!("pintaildb-copy-database-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    for (number, copy) in [
        vec!["COPY FROM DATABASE src TO dst"],
        vec!["USE src", "COPY FROM DATABASE src TO dst", "USE memory"],
        vec![
            "COPY FROM DATABASE src TO dst (SCHEMA)",
            "COPY FROM DATABASE src TO dst (DATA)",
        ],
        vec!["PRAGMA copy_database('src', 'dst')"],
        vec!["BEGIN", "COPY FROM DATABASE src TO dst", "COMMIT"],
    ]
    .iter()
    .enumerate()
    {
        let (source, target) = (
            directory.join(format!("{number}s")),
            directory.join(format!("{number}t")),
        );
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        let attach =
            |file: &std::path::Path, name| format!("ATTACH '{}' AS {name} (STORAGE_VERSION 'v2.0.0')", file.display());
        run(
            &mut connection,
            &[
                "PRAGMA disable_checkpoint_on_shutdown",
                &attach(&source, "src"),
                "USE src",
            ],
        );
        run(&mut connection, SOURCE);
        run(&mut connection, &["USE memory", &attach(&target, "dst")]);
        run(&mut connection, copy);
        run(&mut connection, &["DETACH dst", &attach(&target, "dst")]);
        assert_eq!(count(&mut connection, "FROM dst.a.s.t"), 1, "{copy:?}");
        assert_eq!(count(&mut connection, "FROM dst.s.t"), 3, "{copy:?}");
        assert_eq!(count(&mut connection, "FROM dst.main.t"), 5, "{copy:?}");
        assert!(connection.query("INSERT INTO dst.a.s.t VALUES (1)").is_err());
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_copy_that_fails_or_is_rolled_back_leaves_nothing() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(
        &mut connection,
        &["ATTACH ':memory:' AS src (STORAGE_VERSION 'v2.0.0')", "USE src"],
    );
    run(&mut connection, SOURCE);
    run(
        &mut connection,
        &[
            "USE memory",
            "ATTACH ':memory:' AS dst (STORAGE_VERSION 'v2.0.0')",
            "BEGIN",
            "COPY FROM DATABASE src TO dst",
            "ROLLBACK",
        ],
    );
    let tables = "FROM pintaildb_tables() WHERE database_name = 'dst'";
    assert_eq!(count(&mut connection, tables), 0);

    run(&mut connection, &["CREATE TABLE dst.main.t (i INTEGER)"]);
    assert!(connection.query("COPY FROM DATABASE src TO dst").is_err());
    assert_eq!(count(&mut connection, tables), 1);
}
