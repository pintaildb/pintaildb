//! A name written with a database is looked up in that database and nowhere else: a statement on a table that an
//! attached database does not have is an error, and the table of that name in the default database stays as it is.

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

fn connection(setup: &[&str]) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let start = [
        "ATTACH ':memory:' AS b",
        "ATTACH ':memory:' AS c",
        "CREATE SCHEMA s",
        "CREATE TABLE t AS SELECT 1 AS i, 10 AS j UNION ALL SELECT 2, 10",
        "CREATE TABLE s.t AS SELECT 1 AS i, 20 AS j UNION ALL SELECT 2, 20",
        "CREATE TABLE b.x AS SELECT 1 AS i, 70 AS j UNION ALL SELECT 2, 70",
    ];
    for sql in start.iter().chain(setup) {
        rows(&mut connection, sql);
    }
    connection
}

/// What the tables of the default database hold, which no statement of these tests may change.
fn untouched(connection: &mut Connection, sql: &str) {
    assert_eq!(
        rows(connection, "SELECT count(*), sum(i), sum(j) FROM memory.main.t"),
        "2|3|20",
        "{sql}"
    );
    assert_eq!(
        rows(connection, "SELECT count(*), sum(i), sum(j) FROM memory.s.t"),
        "2|3|40",
        "{sql}"
    );
}

const NAMES: [&str; 7] = [
    "b.t",
    "b.main.t",
    "\"b\".\"main\".\"t\"",
    "B.MAIN.T",
    "b.s.t",
    "c.main.t",
    "c.t",
];

const WRITES: [&str; 26] = [
    "DELETE FROM {}",
    "DELETE FROM {} WHERE i = 1",
    "DELETE FROM {} AS q USING b.x WHERE q.i = x.i",
    "DELETE FROM {} WHERE i IN (SELECT i FROM b.main.x)",
    "DELETE FROM {} RETURNING *",
    "WITH z AS (SELECT 1 AS k) DELETE FROM {} WHERE i IN (FROM z)",
    "WITH z AS (DELETE FROM {} RETURNING i) FROM z",
    "EXPLAIN ANALYZE DELETE FROM {}",
    "TRUNCATE {}",
    "UPDATE {} SET j = 0",
    "UPDATE {} AS q SET j = x.j FROM b.x WHERE q.i = x.i",
    "UPDATE {} SET j = 0 RETURNING *",
    "WITH z AS (UPDATE {} SET j = 0 RETURNING i) FROM z",
    "INSERT INTO {} VALUES (3, 3)",
    "INSERT INTO {} SELECT * FROM b.x",
    "INSERT INTO {} VALUES (1, 3) ON CONFLICT DO NOTHING",
    "MERGE INTO {} USING (SELECT 1 AS k) z ON i = k WHEN MATCHED THEN DELETE",
    "MERGE INTO {} AS q USING b.x ON q.i = x.i WHEN MATCHED THEN UPDATE SET j = 0",
    "ALTER TABLE {} ADD COLUMN z INTEGER",
    "ALTER TABLE {} DROP COLUMN j",
    "ALTER TABLE {} RENAME TO u",
    "COMMENT ON TABLE {} IS 'x'",
    "CREATE INDEX t_index ON {}(i)",
    "CREATE TRIGGER g AFTER INSERT ON {} FOR EACH STATEMENT DELETE FROM b.x",
    "VACUUM ANALYZE {}",
    "DROP TABLE {}",
];

fn all_are_errors(setup: &[&str]) {
    for write in WRITES {
        for name in NAMES {
            let mut c = connection(setup);
            let sql = write.replace("{}", name);
            let error = match c.query(&sql) {
                Ok(_) => panic!("{sql}: no error"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("does not exist"), "{sql}: {error}");
            untouched(&mut c, &sql);
        }
    }
}

#[test]
fn writes_stay_in_the_database_they_name() {
    all_are_errors(&[]);
}

#[test]
fn writes_stay_in_the_database_they_name_with_its_schema_there() {
    all_are_errors(&["CREATE SCHEMA b.s", "CREATE SCHEMA c.s"]);
}

#[test]
fn a_search_path_adds_no_database_to_a_name() {
    all_are_errors(&["CREATE SCHEMA b.s", "SET search_path = 'memory.main,b.s,c.main'"]);
}

#[test]
fn the_default_database_of_a_connection_can_be_another_one() {
    for sql in [
        "DELETE FROM memory.main.x",
        "DELETE FROM memory.x",
        "TRUNCATE memory.main.x",
        "UPDATE memory.main.x SET j = 0",
    ] {
        let mut c = connection(&["USE b"]);
        assert!(c.query(sql).is_err(), "{sql}");
        assert_eq!(rows(&mut c, "SELECT count(*), sum(j) FROM b.main.x"), "2|140", "{sql}");
    }
}

#[test]
fn prepared_writes_stay_in_the_database_they_name() {
    for sql in ["DELETE FROM b.main.t", "UPDATE b.main.t SET j = 0", "TRUNCATE b.main.t"] {
        let mut c = connection(&[]);
        assert!(c.query(&format!("PREPARE p AS {sql}")).is_err(), "{sql}");
        untouched(&mut c, sql);
        // the table is gone when the statement runs
        let mut c = connection(&["CREATE TABLE b.t AS SELECT 5 AS i, 50 AS j"]);
        rows(&mut c, &format!("PREPARE p AS {sql}"));
        rows(&mut c, "DROP TABLE b.t");
        assert!(c.query("EXECUTE p").is_err(), "{sql}");
        untouched(&mut c, sql);
    }
}

#[test]
fn writes_of_a_transaction_stay_in_the_database_they_name() {
    for sql in ["DELETE FROM b.main.t", "UPDATE b.t SET j = 0", "TRUNCATE b.main.t"] {
        let mut c = connection(&["BEGIN"]);
        assert!(c.query(sql).is_err(), "{sql}");
        rows(&mut c, "ROLLBACK");
        untouched(&mut c, sql);
    }
}

#[test]
fn reads_stay_in_the_database_they_name() {
    for name in NAMES {
        for sql in [
            "FROM {}",
            "SELECT q.j FROM b.x JOIN {} AS q ON q.i = x.i",
            "SELECT i, (SELECT sum(j) FROM {}) FROM b.x",
            "INSERT INTO b.x FROM {}",
            "CREATE TABLE b.made AS FROM {}",
            "CREATE VIEW b.v AS FROM {}",
            "UPDATE b.x SET j = q.j FROM {} AS q WHERE q.i = x.i",
            "DELETE FROM t WHERE i IN (SELECT i FROM {})",
            "COPY {} TO '/dev/null' (FORMAT csv)",
        ] {
            let sql = sql.replace("{}", name);
            let mut c = connection(&[]);
            assert!(c.query(&sql).is_err(), "{sql}");
            assert_eq!(rows(&mut c, "SELECT count(*), sum(j) FROM b.x"), "2|140", "{sql}");
            untouched(&mut c, &sql);
        }
    }
}

#[test]
fn names_without_a_database_mean_what_they_did() {
    let mut c = connection(&[
        "CREATE TABLE b.t AS SELECT 5 AS i, 50 AS j",
        "CREATE SCHEMA b.s",
        "CREATE TABLE b.s.t AS SELECT 6 AS i, 60 AS j",
    ]);
    for (sql, expected) in [
        ("SELECT sum(q.j) FROM b.x JOIN main.t AS q ON q.i = x.i", "20"),
        ("SELECT sum(q.j) FROM b.x JOIN s.t AS q ON q.i = x.i", "40"),
        ("UPDATE b.t SET j = (SELECT max(j) FROM s.t) RETURNING j", "20"),
        ("DELETE FROM b.t WHERE i NOT IN (SELECT i FROM main.t) RETURNING i", "5"),
        ("DELETE FROM b.s.t RETURNING i", "6"),
    ] {
        assert_eq!(rows(&mut c, sql), expected, "{sql}");
    }
    untouched(&mut c, "names without a database");
    // the target is that of the default database, whatever else the statement reads
    for (sql, main, schema, x) in [
        ("DELETE FROM main.t USING b.x WHERE t.i = x.i", "0", "2", "2"),
        ("UPDATE s.t SET j = x.j FROM b.x WHERE t.i = x.i", "2", "2", "2"),
    ] {
        let mut c = connection(&["CREATE TABLE b.t AS SELECT 5 AS i, 50 AS j"]);
        rows(&mut c, sql);
        assert_eq!(rows(&mut c, "SELECT count(*) FROM memory.main.t"), main, "{sql}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM memory.s.t"), schema, "{sql}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM b.x"), x, "{sql}");
        assert_eq!(rows(&mut c, "SELECT j FROM b.t"), "50", "{sql}");
    }
}
