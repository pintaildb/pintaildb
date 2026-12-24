//! `USING` and `NATURAL` compare as `=` does: by the collation of the columns, or the default one.

use pintaildb::{Connection, Database};

const TABLES: &[&str] = &[
    "CREATE TABLE b (k VARCHAR COLLATE NOCASE, n INTEGER)",
    "INSERT INTO b VALUES ('b1', 1), ('B2', 2), ('é3', 3), ('É3', 4), ('x', 5), ('B1', 6), (NULL, 7)",
    "CREATE TABLE p (k VARCHAR, m INTEGER)",
    "INSERT INTO p VALUES ('B1', 1), ('b2', 2), ('X', 3), ('É3', 4), (NULL, 5), ('zz', 6)",
    "CREATE TABLE a (k VARCHAR COLLATE NOACCENT, q INTEGER)",
    "INSERT INTO a VALUES ('e3', 1), ('B1', 2)",
    "CREATE TABLE q (t INTEGER, k VARCHAR COLLATE NOCASE)",
    "INSERT INTO q VALUES (1, 'a'), (1, 'C')",
];

fn connect() -> Connection {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in TABLES {
        rows(&mut c, sql);
    }
    c
}

fn rows(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn joins_compare_by_the_collation() {
    let mut c = connect();
    // the results are those of the C++ baseline
    let queries = [
        ("SELECT count(*) FROM b x JOIN b y USING (k)", "10"),
        (
            "SELECT * FROM b JOIN p USING (k) ORDER BY n, m",
            "b1,1,1 B2,2,2 é3,3,4 É3,4,4 x,5,3 B1,6,1",
        ),
        (
            "SELECT * FROM p JOIN b USING (k) ORDER BY n, m",
            "B1,1,1 b2,2,2 É3,4,3 É3,4,4 X,3,5 B1,1,6",
        ),
        (
            "SELECT * FROM b NATURAL JOIN p ORDER BY n, m",
            "b1,1,1 B2,2,2 é3,3,4 É3,4,4 x,5,3 B1,6,1",
        ),
        (
            "SELECT * FROM b LEFT JOIN p USING (k) ORDER BY n, m",
            "b1,1,1 B2,2,2 é3,3,4 É3,4,4 x,5,3 B1,6,1 NULL,7,NULL",
        ),
        (
            "SELECT * FROM b RIGHT JOIN p USING (k) ORDER BY n, m",
            "B1,1,1 b2,2,2 É3,3,4 É3,4,4 X,5,3 B1,6,1 NULL,NULL,5 zz,NULL,6",
        ),
        (
            "SELECT * FROM b FULL JOIN p USING (k) ORDER BY n, m",
            "b1,1,1 B2,2,2 é3,3,4 É3,4,4 x,5,3 B1,6,1 NULL,7,NULL NULL,NULL,5 zz,NULL,6",
        ),
        ("SELECT n FROM b SEMI JOIN p USING (k) ORDER BY n", "1 2 3 4 5 6"),
        ("SELECT n FROM b ANTI JOIN p USING (k) ORDER BY n", "7"),
        ("SELECT count(*) FROM b JOIN p USING (k) JOIN b c USING (k)", "10"),
        ("SELECT count(*) FROM p JOIN p r USING (k) JOIN b c USING (k)", "6"),
        // the last column of ASOF ... USING is the one that is not compared for equality
        (
            "SELECT y.k, t.k FROM (SELECT 1 AS t, 'b' AS k) y ASOF JOIN q t USING (t, k)",
            "b,a",
        ),
        // the texts inside nested values
        (
            "SELECT count(*) FROM (SELECT [k] AS k FROM b) x JOIN (SELECT [k] AS k FROM p) y USING (k)",
            "7",
        ),
        (
            "SELECT count(*) FROM (SELECT {'a': k} AS k FROM b) x JOIN (SELECT {'a': k} AS k FROM p) y USING (k)",
            "7",
        ),
    ];
    for threads in [1, 4] {
        rows(&mut c, &format!("SET threads = {threads}"));
        for (sql, expected) in queries {
            assert_eq!(rows(&mut c, sql), expected, "{sql} on {threads} threads");
        }
    }
    let error = c
        .query("SELECT count(*) FROM b JOIN a USING (k)")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Cannot combine types with different collation"),
        "{error}"
    );
}

#[test]
fn times_and_intervals_compare_as_with_on() {
    let mut c = connect();
    for sql in [
        "CREATE TABLE z (k TIMETZ, i INTEGER)",
        "INSERT INTO z VALUES ('10:00:00+00', 1), ('11:00:00+01', 2)",
        "CREATE TABLE v (k INTERVAL, i INTEGER)",
        "INSERT INTO v VALUES ('1 month', 1), ('30 days', 2), ('720 hours', 3)",
    ] {
        rows(&mut c, sql);
    }
    for (table, expected) in [("z", "2"), ("v", "9")] {
        for condition in ["USING (k)", "ON x.k = y.k"] {
            let sql = format!("SELECT count(*) FROM {table} x JOIN {table} y {condition}");
            assert_eq!(rows(&mut c, &sql), expected, "{sql}");
        }
    }
}

#[test]
fn joins_compare_by_the_default_collation() {
    let mut c = connect();
    let sql = "SELECT count(*) FROM p JOIN (SELECT upper(k) AS k FROM p) u USING (k)";
    assert_eq!(rows(&mut c, sql), "3");
    rows(&mut c, "SET default_collation = 'nocase'");
    assert_eq!(rows(&mut c, sql), "5");
}

#[test]
fn merge_matches_by_the_collation() {
    let mut c = connect();
    rows(
        &mut c,
        "MERGE INTO p USING (SELECT k, n FROM b WHERE n IN (1, 2, 5)) s USING (k) \
         WHEN MATCHED THEN UPDATE SET m = 100 + n WHEN NOT MATCHED THEN INSERT VALUES (k, n)",
    );
    assert_eq!(
        rows(&mut c, "SELECT k, m FROM p ORDER BY m"),
        "É3,4 NULL,5 zz,6 B1,101 b2,102 X,105"
    );
    rows(
        &mut c,
        "MERGE INTO b USING (SELECT * FROM p WHERE m > 100) s USING (k) WHEN MATCHED THEN DELETE",
    );
    assert_eq!(rows(&mut c, "SELECT n FROM b ORDER BY n"), "3 4 7");
}
