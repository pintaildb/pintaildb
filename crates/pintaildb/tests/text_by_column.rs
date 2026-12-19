//! `concat`, `concat_ws`, `||` and casts to VARCHAR work on whole columns: they give what the same functions written
//! another way give, over flat, filtered, dictionary and constant columns, NULLs, and short and long texts.

use pintaildb::{Connection, Database};

/// The one number `sql` gives.
fn count(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

#[test]
fn texts_put_together_by_column_are_those_by_row() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 7 <> 0 THEN 's' || i END AS s, \
             CASE WHEN i % 5 <> 0 THEN repeat('long text ', (i % 4)::INT) || i END AS l, \
             CASE WHEN i % 11 <> 0 THEN [s, NULL, l, ''][1:(i % 5)::INT] END AS texts, \
             (i / 8)::DECIMAL(9, 3) AS d, TIMESTAMP '2026-12-19' + i * INTERVAL 61 SECOND AS ts, \
             ['red', 'green', NULL][(i % 3 + 1)::INT]::ENUM('red', 'green') AS e \
             FROM range(5000) r(i)",
        )
        .unwrap();
    let same = [
        // a NULL is no text to concat
        (
            "concat(s, l, i, d, e)",
            "coalesce(s, '') || coalesce(l, '') || i::VARCHAR || d::VARCHAR || coalesce(e::VARCHAR, '')",
        ),
        ("concat(ts, '/', NULL, s)", "ts::VARCHAR || '/' || coalesce(s, '')"),
        ("concat(s)", "coalesce(s, '')"),
        ("concat('a', 1, NULL, 2.5)", "'a12.5'"),
        // concat_ws leaves NULLs out, of lists too, and keeps empty texts
        (
            "concat_ws(', ', s, texts, l, i)",
            "array_to_string([s] || coalesce(texts, []) || [l, i::VARCHAR], ', ')",
        ),
        ("concat_ws(l, s, '', i)", "array_to_string([s, '', i::VARCHAR], l)"),
        ("concat_ws('-', 'a', NULL, ['b', NULL, 'c'])", "'a-b-c'"),
        ("concat_ws(',', NULL, NULL)", "''"),
    ];
    for (function, other) in same {
        for filter in ["true", "i % 3 = 1", "i = 4321", "s IS NULL"] {
            // the separator `l` may be NULL, which makes a NULL where `array_to_string` takes a comma
            let other = match function.starts_with("concat_ws(l") {
                true => format!("CASE WHEN l IS NOT NULL THEN {other} END"),
                false => other.to_string(),
            };
            let sql = format!("SELECT count(*) FROM t WHERE {filter} AND {function} IS DISTINCT FROM {other}");
            assert_eq!(count(&mut connection, &sql), "0", "{sql}");
        }
    }
    // a NULL on either side of `||` is a NULL
    let sql = "SELECT count(*) FROM t WHERE (s || l IS NULL) <> (s IS NULL OR l IS NULL) OR length(s || l) <> \
               length(s) + length(l) OR NOT starts_with(s || l, s) OR NOT ends_with(s || l, l)";
    assert_eq!(count(&mut connection, sql), "0");
    // what a cast wrote reads back as the value it was of
    let sql = "SELECT count(*) FROM t WHERE i::VARCHAR::BIGINT <> i OR d::VARCHAR::DECIMAL(9, 3) <> d \
               OR ts::VARCHAR::TIMESTAMP <> ts OR e::VARCHAR IS DISTINCT FROM ['red', 'green', NULL][(i % 3 + 1)::INT]";
    assert_eq!(count(&mut connection, sql), "0");
}
