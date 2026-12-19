//! An aggregate or a sort over an aggregate of compressed groups: the columns the lower one restores and the upper one
//! compresses again pass through compressed (phase 783). The rows are those of a plan without compression, and the
//! plan compresses them once for both aggregates.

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

fn setup() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    // a string packed in 16 bytes, one of at most one byte, an integer that a cast narrows, one kept as an offset,
    // a string too long to pack; NULLs in each
    rows(
        &mut c,
        "CREATE TABLE t AS SELECT CASE WHEN i % 11 <> 0 THEN 'Brand#' || (i % 25) END AS brand, \
         CASE WHEN i % 13 <> 0 THEN chr(65 + (i % 3)::INTEGER) ELSE '' END AS flag, \
         CASE WHEN i % 17 <> 0 THEN (i % 50)::INTEGER END AS size, \
         CASE WHEN i % 19 <> 0 THEN 1000000 + i % 200 END AS code, \
         'a type of more than fifteen bytes ' || (i % 7) AS kind, i % 997 AS supplier FROM range(60000) r(i)",
    );
    c
}

#[test]
fn compressed_columns_pass_through() {
    let mut c = setup();
    let queries = [
        "SELECT brand, flag, size, code, kind, count(DISTINCT supplier) AS n FROM t GROUP BY ALL ORDER BY ALL",
        "SELECT brand, size, count(*) AS n FROM (SELECT DISTINCT brand, size, code FROM t) GROUP BY ALL \
         ORDER BY n DESC, brand, size",
        // a column the projection between reads twice, and one it computes with
        "SELECT brand, b2, upper(flag) AS f, count(*) AS n FROM (SELECT brand, brand AS b2, flag, code FROM t \
         GROUP BY ALL) GROUP BY ALL ORDER BY ALL",
        "SELECT brand, size + 1 AS s, size, sum(code) FROM (SELECT brand, size, code FROM t GROUP BY ALL) \
         GROUP BY brand, size ORDER BY ALL",
        // a filter between that changes what is known of a column
        "SELECT size, code, count(*) FROM (SELECT size, code, flag FROM t GROUP BY ALL) WHERE size BETWEEN 3 AND 9 \
         AND code > 1000100 GROUP BY ALL ORDER BY ALL",
    ];
    for query in queries {
        for threads in [1, 8] {
            rows(&mut c, &format!("SET threads = {threads}"));
            rows(&mut c, "SET disabled_optimizers = 'compressed_materialization'");
            let expected = rows(&mut c, query);
            rows(&mut c, "SET disabled_optimizers = ''");
            assert!(!expected.is_empty());
            assert_eq!(rows(&mut c, query), expected, "{query}, threads {threads}");
        }
    }
}

#[test]
fn both_aggregates_read_the_column_compressed_once() {
    let mut c = setup();
    let query = "SELECT brand, size, count(DISTINCT supplier) AS n FROM t GROUP BY ALL ORDER BY ALL";
    let plan = rows(&mut c, &format!("EXPLAIN {query}")).concat().concat();
    // below the lower aggregate, and for the sort, whose input the SELECT list's own projection restores
    assert_eq!(plan.matches("__internal_compress_string").count(), 2, "{plan}");
    assert_eq!(plan.matches("AS TINYINT").count(), 2, "{plan}");
}
