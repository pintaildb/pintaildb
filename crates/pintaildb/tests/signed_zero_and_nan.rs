//! `0.0` and `-0.0` are equal, and so are `nan` and `-nan`, but `signbit` and a cast to VARCHAR tell them apart: a query that looks
//! at a value must get the one of its own row, not an equal one.

use pintaildb::{Connection, Database};

/// The rows of `sql`, each with its values between bars.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect()
}

fn connect() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE o(k DOUBLE, j INTEGER)",
        "INSERT INTO o VALUES ('-0.0'::DOUBLE, 1)",
        "CREATE TABLE i(k DOUBLE, j INTEGER)",
        "INSERT INTO i VALUES ('0.0'::DOUBLE, 1)",
        "CREATE TABLE t AS FROM (VALUES (0.0::DOUBLE, 1), (-0.0::DOUBLE, 2), (1.5::DOUBLE, 3), (-0.0::DOUBLE, 4)) v(d, x)",
        "CREATE TABLE nans(d DOUBLE)",
        "INSERT INTO nans VALUES ('nan'), (-('nan'::DOUBLE)), (NULL)",
    ] {
        connection.query(sql).unwrap();
    }
    connection
}

#[test]
fn a_subquery_sees_the_outer_value() {
    let mut connection = connect();
    for sql in [
        "SELECT (SELECT signbit(o.k) FROM i WHERE i.k = o.k AND i.j = o.j) FROM o",
        "SELECT (SELECT bool_or(signbit(o.k) AND i.j = 1) FROM i WHERE i.k = o.k AND i.j = o.j) FROM o WHERE o.j = 1",
        "SELECT (SELECT o.k::VARCHAR = '-0.0' FROM i WHERE i.k = o.k) FROM o",
    ] {
        assert_eq!(rows(&mut connection, sql), ["true"], "{sql}");
    }
}

#[test]
fn the_first_rows_of_each_partition_keep_their_own_key() {
    let mut connection = connect();
    let sql = "SELECT x, d::VARCHAR FROM \
               (SELECT x, d, row_number() OVER (PARTITION BY d ORDER BY x) rn FROM t) WHERE rn <= 10 ORDER BY x";
    assert_eq!(rows(&mut connection, sql), ["1|0.0", "2|-0.0", "3|1.5", "4|-0.0"]);
}

#[test]
fn a_filter_on_the_sign_finds_a_negative_nan() {
    let mut connection = connect();
    assert_eq!(
        rows(&mut connection, "SELECT count(*) FROM nans WHERE signbit(d)"),
        ["1"]
    );
    assert_eq!(
        rows(&mut connection, "SELECT count(*) FROM nans WHERE NOT signbit(d)"),
        ["1"]
    );
}

#[test]
fn a_column_of_negative_nans_keeps_its_sign_in_a_file() {
    let path = std::env::temp_dir().join(format!("pintaildb-negative-nans-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let db = Database::open(&path, false).unwrap();
        let mut connection = db.connect().unwrap();
        connection
            .query("CREATE TABLE t AS SELECT -('nan'::DOUBLE) AS d, -('nan'::FLOAT) AS f, 1.5::DOUBLE AS o FROM range(3000)")
            .unwrap();
        connection.query("CHECKPOINT").unwrap();
    }
    {
        let db = Database::open(&path, false).unwrap();
        let mut connection = db.connect().unwrap();
        let sql = "SELECT count(*) FILTER (signbit(d)), count(*) FILTER (signbit(f)), sum(o) FROM t";
        assert_eq!(rows(&mut connection, sql), ["3000|3000|4500.0"]);
    }
    std::fs::remove_file(&path).unwrap();
}
