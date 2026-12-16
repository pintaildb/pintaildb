//! A `sum` of DECIMALs stored in 32 or 64 bits whose statistics prove it fits in an int64 becomes a
//! `sum_no_overflow` (`SumPropagateStats`), which adds in 64 bits. Its sums are those of the same DECIMALs cast to
//! DECIMAL(38), which no statistics make narrow, with or without NULLs, for few groups and many, on 1 and 8 threads.
//! Values too large for the proof keep the `sum` that adds in 128 bits.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect()
}

fn plan(connection: &mut Connection, sql: &str) -> String {
    rows(connection, &format!("EXPLAIN {sql}")).concat().concat()
}

#[test]
fn proven_decimal_sums_add_in_64_bits() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    rows(
        &mut c,
        "CREATE TABLE t AS SELECT i % 5 AS few, i % 5000 AS many, \
         ((i * 7919) % 200001 - 100000)::DECIMAL(9, 2) AS narrow, \
         ((i * 104729) % 2000001 - 1000000)::DECIMAL(18, 4) AS wide, \
         CASE WHEN i % 7 = 0 THEN NULL ELSE (i % 1000)::DECIMAL(15, 2) END AS holes \
         FROM range(3000000) r(i)",
    );
    for threads in [1, 8] {
        rows(&mut c, &format!("SET threads = {threads}"));
        for groups in ["few", "many"] {
            // `cast` makes the column a DECIMAL(38) of the scale it has, or leaves it as it is
            let query = |cast: bool| {
                let wide = |column: &str, scale: u8| match cast {
                    true => format!("{column}::DECIMAL(38, {scale})"),
                    false => column.to_string(),
                };
                format!(
                    "SELECT {groups}, sum({}), sum({}), sum({}), sum({}) FILTER (WHERE few = 9) \
                     FROM t GROUP BY {groups} ORDER BY {groups}",
                    wide("narrow", 2),
                    wide("wide", 4),
                    wide("holes", 2),
                    wide("wide", 4),
                )
            };
            let proven = query(false);
            let explained = plan(&mut c, &proven);
            assert!(
                explained.contains("sum_no_overflow"),
                "no sum_no_overflow:\n{explained}"
            );
            let wide = query(true);
            assert!(!plan(&mut c, &wide).contains("sum_no_overflow"));
            assert_eq!(
                rows(&mut c, &proven),
                rows(&mut c, &wide),
                "{groups} on {threads} threads"
            );
        }
    }
    // sums that might pass an int64 stay `sum`, and are right past it
    rows(
        &mut c,
        "CREATE TABLE big AS SELECT 900000000000000000::DECIMAL(18, 0) AS v FROM range(100) r(i)",
    );
    let query = "SELECT sum(v) FROM big";
    assert!(!plan(&mut c, query).contains("sum_no_overflow"));
    assert_eq!(rows(&mut c, query), vec![vec!["90000000000000000000".to_string()]]);
}
