//! Joins that give the rows of the build side by whether a probe row matched them, on integer keys: a probe
//! row only marks its key, and the rows are those the same query without such a join gives.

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
fn unique_and_repeated_integer_keys() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the last build has enough rows for threads to flag them
    for (ty, low, span) in [
        ("TINYINT", -100, 200),
        ("INTEGER", -2000, 5000),
        ("BIGINT", -2000, 5000),
        ("UBIGINT", 0, 5000),
        ("INTEGER", -2000, 90_000),
    ] {
        for repeats in [1, 3] {
            // the probe has keys below, above and between those of the build, and both have NULLs
            rows(
                &mut connection,
                &format!(
                    "CREATE OR REPLACE TABLE build AS SELECT CASE WHEN i % 41 = 7 THEN NULL ELSE {low} + 20 + i * 2 END::{ty} AS k, \
                     i AS id FROM range({}) t(i), range({repeats})",
                    (span - 40) / 2
                ),
            );
            rows(
                &mut connection,
                &format!(
                    "CREATE OR REPLACE TABLE probe AS SELECT CASE WHEN i % 53 = 3 THEN NULL ELSE {low} + (i * 7) % {span} END::{ty} AS k \
                     FROM range(300000) t(i) WHERE (i * 7) % {span} % 6 <> 2",
                ),
            );
            for threads in [1, 4] {
                rows(&mut connection, &format!("SET threads = {threads}"));
                for (not, kind) in [("", "RIGHT_SEMI"), ("NOT", "RIGHT_ANTI")] {
                    let query = format!(
                        "SELECT count(*), count(k), sum(id) FROM build b WHERE {not} EXISTS (FROM probe p WHERE p.k = b.k)"
                    );
                    let plan = rows(&mut connection, &format!("EXPLAIN {query}")).concat().concat();
                    assert!(plan.contains(kind), "{plan}");
                    let expected = format!(
                        "SELECT count(*), count(k), sum(id) FROM build b LEFT JOIN (SELECT DISTINCT k AS found FROM probe) p \
                         ON p.found = b.k WHERE found IS {} NULL",
                        if not.is_empty() { "NOT" } else { "" }
                    );
                    assert_eq!(
                        rows(&mut connection, &query),
                        rows(&mut connection, &expected),
                        "{ty}, {repeats} rows a key, {threads} threads: {query}"
                    );
                }
            }
        }
    }
}
