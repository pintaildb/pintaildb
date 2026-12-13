//! The zone maps of a table in memory, which its scans skip row groups and vectors by, and the Top-N and join
//! filters checked against them: a query gives the rows it gives when nothing can be skipped.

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

#[test]
fn skipped_groups_and_vectors_change_no_result() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    // runs of values per row group, so that zones rule groups out; NaN, -0, NULLs and non-ASCII strings among them
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i AS id, \
         CASE WHEN i = 250001 THEN 'NaN'::DOUBLE WHEN i % 100000 = 3 THEN -0.0 WHEN i % 7 = 0 THEN NULL \
              ELSE (i // 122880) * 10.0 + (i % 997) / 1000.0 END AS d, \
         (i // 122880 * 1000 + i % 13)::INTEGER AS n, \
         CASE WHEN i % 11 = 0 THEN NULL WHEN i % 50000 = 9 THEN 'ü-' || i ELSE 'k' || (i // 122880) || '_' || (i % 31) END \
         AS s, (i % 5)::REAL AS r FROM range(700000) r(i)",
    );
    for threads in [1, 3] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for filter in [
            "d > 40.5",
            "d < 0.0005",
            "d = 0.0",
            "d >= 'NaN'::DOUBLE",
            "d > 50.0 AND d < 'NaN'::DOUBLE",
            "d IS NULL AND n > 4000",
            "n BETWEEN 2000 AND 2005",
            "n = 5012",
            "s > 'k4'",
            "s < 'k1'",
            "s >= 'ü'",
            "s = 'k3_7'",
            "r > 3.5",
            "s LIKE 'k5%' AND d > 50.9",
        ] {
            // the same filter on expressions zones can't bound: no group or vector is skipped
            let opaque = filter
                .replace("d ", "(d + 0) ")
                .replace("n ", "(n + 0) ")
                .replace("s ", "(s || '') ")
                .replace("r ", "(r + 0) ");
            let query =
                |condition: &str| format!("SELECT count(*), sum(id), min(id), max(id) FROM t WHERE {condition}");
            assert_eq!(
                rows(&mut connection, &query(filter)),
                rows(&mut connection, &query(&opaque)),
                "{filter}, {threads} threads"
            );
        }
        // the Top-N, then its rows fetched by row id; NaN sorts above every number
        for order in [
            "d DESC",
            "d",
            "n DESC",
            "s DESC",
            "s",
            "d DESC NULLS LAST",
            "r DESC, id",
        ] {
            let top = |from: &str| format!("SELECT * FROM {from} ORDER BY {order}, id LIMIT 9");
            assert_eq!(
                rows(&mut connection, &top("t")),
                rows(
                    &mut connection,
                    &top("(SELECT * FROM t WHERE id >= 0 OR id IS NULL OFFSET 0)")
                ),
                "{order}, {threads} threads"
            );
        }
    }
    // the rows of a table appended to: the zones of its new rows are known too (NaN is above them)
    rows(
        &mut connection,
        "INSERT INTO t SELECT i, 1000.5, 99999, 'zz', 9 FROM range(700000, 700100) r(i)",
    );
    assert_eq!(
        rows(&mut connection, "SELECT count(*), min(id) FROM t WHERE d > 999"),
        vec![vec!["101".to_string(), "250001".to_string()]]
    );
    assert_eq!(
        rows(
            &mut connection,
            "SELECT id FROM t ORDER BY d DESC NULLS LAST, id LIMIT 2"
        ),
        vec![vec!["250001".to_string()], vec!["700000".to_string()]]
    );
}
