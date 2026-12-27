//! Sorts, groups and DISTINCT pack their columns by the range of the values they see, not by the range a filter or a
//! join above them leaves.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn values_left_out_above_still_pass() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE n AS SELECT i::INTEGER AS id, i::INTEGER AS k, i::VARCHAR AS s, i::HUGEINT AS h
         FROM range(100000) r(i)",
    )
    .unwrap();
    conn.query("CREATE TABLE e AS SELECT (i % 10000)::INTEGER AS k, (i % 10)::VARCHAR AS s FROM range(20000) r(i)")
        .unwrap();
    for (sql, expected) in [
        // a filter above
        (
            "SELECT count(*) FROM (SELECT k, id FROM n ORDER BY id LIMIT 90000) WHERE k < 100",
            "100",
        ),
        (
            "SELECT count(*) FROM (SELECT DISTINCT ON (id) k, id FROM n) WHERE k BETWEEN 5 AND 9",
            "5",
        ),
        (
            "SELECT count(*) FROM (SELECT h, id FROM n ORDER BY id LIMIT 90000) WHERE h = 7",
            "1",
        ),
        // the range of a join's other side
        (
            "SELECT count(*) FROM (SELECT DISTINCT ON (id) k FROM n) s JOIN e ON s.k = e.k",
            "20000",
        ),
        (
            "SELECT count(*) FROM (SELECT k, id FROM n ORDER BY id DESC LIMIT 95000) s JOIN e ON s.k = e.k",
            "10000",
        ),
        (
            "SELECT count(*) FROM (SELECT k, id FROM n ORDER BY id LIMIT 90000) s, e WHERE s.k = e.k AND s.k < 50",
            "100",
        ),
        (
            "SELECT count(*) FROM (SELECT s, id FROM n ORDER BY id LIMIT 90000) JOIN (SELECT DISTINCT s FROM e) USING (s)",
            "10",
        ),
        // two of them on the same column
        (
            "SELECT count(*) FROM (SELECT * FROM (SELECT k, id FROM n WHERE k < 80000 ORDER BY id LIMIT 90000)
             WHERE k < 40000 ORDER BY id DESC LIMIT 35000) WHERE k < 6000",
            "1000",
        ),
        // groups
        (
            "SELECT count(*) FROM (SELECT k, count(*) AS c FROM (SELECT k, id FROM n ORDER BY id LIMIT 90000)
             GROUP BY k) WHERE k < 100 AND c = 1",
            "100",
        ),
    ] {
        for threads in [1, 4] {
            conn.query(&format!("SET threads = {threads}")).unwrap();
            assert_eq!(one(&mut conn, sql), expected, "{sql}");
        }
    }
}
