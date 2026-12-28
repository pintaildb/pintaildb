//! A filter, join condition or column that calls `nextval` or `random` is computed once for each row that the query says it is
//! computed for: not more often, not on fewer rows, and not twice.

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
        "CREATE TABLE l AS SELECT * FROM (VALUES (1), (2), (3)) t(i)",
        "CREATE TABLE r AS SELECT * FROM l",
        "CREATE SEQUENCE s",
    ] {
        connection.query(sql).unwrap();
    }
    connection
}

#[test]
fn filters_from_a_join_do_not_take_rows_from_a_volatile_filter() {
    let mut connection = connect();
    let sql = "SELECT count(*) FROM (SELECT i FROM l WHERE nextval('s') > 1) l \
               SEMI JOIN (SELECT i FROM r WHERE i <> 1 ORDER BY i LIMIT 10) r USING (i)";
    assert_eq!(rows(&mut connection, sql), ["2"]);
    assert_eq!(rows(&mut connection, "SELECT currval('s')"), ["3"]);
}

#[test]
fn filters_above_a_materialized_cte_do_not_take_rows_from_it() {
    let mut connection = connect();
    let sql = "WITH c AS MATERIALIZED (SELECT i, nextval('s') AS n FROM l) \
               SELECT a.i, a.n FROM c a JOIN c b USING (i) WHERE a.i > 1 AND b.i > 1 ORDER BY a.i";
    assert_eq!(rows(&mut connection, sql), ["2|2", "3|3"]);
    assert_eq!(rows(&mut connection, "SELECT currval('s')"), ["3"]);
}

#[test]
fn a_join_condition_that_calls_nextval_is_computed_for_the_pairs_the_keys_let_through() {
    let mut connection = connect();
    let sql = "SELECT count(*) FROM l JOIN r ON l.i = r.i AND nextval('s') > 0";
    assert_eq!(rows(&mut connection, sql), ["3"]);
    // the filter reads both sides, so it runs on the pairs of a cross product
    let mut connection = connect();
    let sql = "SELECT count(*) FROM l, r WHERE l.i + r.i + nextval('s') * 0 > 0";
    assert_eq!(rows(&mut connection, sql), ["9"]);
    assert_eq!(rows(&mut connection, "SELECT currval('s')"), ["9"]);
}

#[test]
fn what_a_volatile_call_gives_can_be_known_before_it_runs() {
    let mut connection = connect();
    for (sql, expected) in [
        (
            "SELECT coalesce(CASE WHEN nextval('s') > 0 THEN NULL::BIGINT END, i) FROM l ORDER BY i",
            vec!["1", "2", "3"],
        ),
        ("SELECT currval('s')", vec!["3"]),
        (
            "SELECT (CASE WHEN nextval('s') > 0 THEN 1 ELSE 2 END) > 0 FROM l",
            vec!["true"; 3],
        ),
        ("SELECT currval('s')", vec!["6"]),
        (
            "SELECT (CASE WHEN nextval('s') > 0 THEN 1 ELSE 2 END) BETWEEN 0 AND 9 FROM l",
            vec!["true"; 3],
        ),
        ("SELECT currval('s')", vec!["9"]),
    ] {
        assert_eq!(rows(&mut connection, sql), expected, "{sql}");
    }
}

#[test]
fn an_argument_of_invoke_runs_once() {
    let mut connection = connect();
    for (sql, expected) in [
        ("SELECT invoke(lambda x: x * 10 + x, nextval('s'))", vec!["11"]),
        ("SELECT invoke(lambda x: 7, nextval('s'))", vec!["7"]),
        ("SELECT currval('s')", vec!["2"]),
        (
            "SELECT invoke(lambda x, y: x = x AND y = 5, random(), 5) FROM l",
            vec!["true"; 3],
        ),
        (
            "SELECT invoke(lambda x, y: x + y, i, 1) FROM l ORDER BY i",
            vec!["2", "3", "4"],
        ),
        ("SELECT sum(invoke(lambda x: x - x, random())) FROM l", vec!["0.0"]),
    ] {
        assert_eq!(rows(&mut connection, sql), expected, "{sql}");
    }
}
