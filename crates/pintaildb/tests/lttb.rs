//! `lttb(x, y, n)`: the points it picks are the same however its states are kept, written to disk, saved or combined.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

fn one(connection: &mut Connection, sql: &str) -> String {
    rows(connection, sql)[0][0].clone()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} succeeded"),
        Err(error) => error.to_string(),
    }
}

fn connection() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

#[test]
fn picks_the_shape() {
    let mut c = connection();
    let squares = "(SELECT i::DOUBLE x, (i * i)::DOUBLE y FROM range(10) t(i))";
    assert_eq!(
        one(&mut c, &format!("SELECT lttb(x, y, 4 ORDER BY x) FROM {squares}")),
        "[{'x': 0.0, 'y': 0.0}, {'x': 3.0, 'y': 9.0}, {'x': 6.0, 'y': 36.0}, {'x': 9.0, 'y': 81.0}]"
    );
    // a point with a NULL is none; without points the result is NULL
    assert_eq!(
        one(
            &mut c,
            "SELECT lttb(x, y, 5) FROM (VALUES (1.0, 2.0), (NULL, 3.0), (4.0, NULL), (5.0, 6.0)) t(x, y)"
        ),
        "[{'x': 1.0, 'y': 2.0}, {'x': 5.0, 'y': 6.0}]"
    );
    assert_eq!(
        one(&mut c, "SELECT lttb(i::DOUBLE, NULL::DOUBLE, 5) FROM range(9) t(i)"),
        "NULL"
    );
    assert_eq!(
        one(&mut c, "SELECT lttb(1.0::DOUBLE, 2.0::DOUBLE, 5) WHERE false"),
        "NULL"
    );
}

#[test]
fn refuses_other_numbers_of_points() {
    let mut c = connection();
    for (n, message) in [
        ("1", "must be at least 2"),
        ("-5", "must be at least 2"),
        ("NULL", "must not be NULL"),
        ("i", "must be a constant"),
    ] {
        let failed = error(
            &mut c,
            &format!("SELECT lttb(i::DOUBLE, i::DOUBLE, {n}) FROM range(9) t(i)"),
        );
        assert!(failed.contains(message), "{n}: {failed}");
    }
}

/// States written to disk pick what those kept in memory do.
#[test]
fn groups_go_to_disk() {
    let mut c = connection();
    let directory = std::env::temp_dir().join(format!("pintail-lttb-{}", std::process::id()));
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("SET threads = 2").unwrap();
    c.query(
        "CREATE TABLE t AS SELECT i, i % 700 AS g, TIMESTAMP '2020-01-01' + INTERVAL (i) SECOND AS ts, \
         ((i * 7919) % 1009)::FLOAT AS y FROM range(1500000) r(i)",
    )
    .unwrap();
    let query = "SELECT count(*), sum(hash(g, l)) FROM (SELECT g, lttb(ts, y, 20) AS l FROM t GROUP BY g)";
    let expected = rows(&mut c, query);
    assert_eq!(expected[0][0], "700");
    c.query("SET memory_limit = '24MB'").unwrap();
    assert_eq!(rows(&mut c, query), expected);
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}

/// As a window function each frame picks from its own rows.
#[test]
fn frames_pick_from_their_rows() {
    let mut c = connection();
    c.query("CREATE TABLE t AS SELECT i, ((i * 37) % 101)::DOUBLE AS y FROM range(60) r(i)")
        .unwrap();
    let windowed = "SELECT i, lttb(i::DOUBLE, y, 4) OVER (ORDER BY i ROWS BETWEEN 9 PRECEDING AND CURRENT ROW) \
                    FROM t ORDER BY i";
    let joined = "SELECT a.i, lttb(b.i::DOUBLE, b.y, 4 ORDER BY b.i) FROM t a JOIN t b ON b.i BETWEEN a.i - 9 AND a.i \
                  GROUP BY a.i ORDER BY a.i";
    assert_eq!(rows(&mut c, windowed), rows(&mut c, joined));
}

/// States combined in the order of their rows pick what one state of all rows does; of another number of points they do
/// not combine.
#[test]
fn states_combine() {
    let mut c = connection();
    c.query("CREATE TABLE t AS SELECT i, ((i * 37) % 101)::FLOAT AS y FROM range(5000) r(i)")
        .unwrap();
    let whole = one(&mut c, "SELECT lttb(i::DOUBLE, y, 9 ORDER BY i) FROM t");
    let half = |filter: &str| format!("(SELECT lttb(i::DOUBLE, y, 9) EXPORT_STATE FROM t WHERE {filter})");
    // (`combine` puts the rows of its second state first, as in C++)
    let combined = format!("SELECT finalize(combine({}, {}))", half("i >= 2000"), half("i < 2000"));
    assert_eq!(one(&mut c, &combined), whole);
    let aggregated = "SELECT finalize(combine_aggr(s ORDER BY p)) FROM \
                      (SELECT i // 1000 AS p, lttb(i::DOUBLE, y, 9 ORDER BY i) EXPORT_STATE AS s FROM t GROUP BY p)";
    assert_eq!(one(&mut c, aggregated), whole);
    error(
        &mut c,
        "SELECT finalize(combine((SELECT lttb(i::DOUBLE, y, 9) EXPORT_STATE FROM t), \
         (SELECT lttb(i::DOUBLE, y, 8) EXPORT_STATE FROM t)))",
    );
}
