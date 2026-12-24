//! `approx_count_distinct` gives the baseline's estimates, whatever the type, the groups, the number of threads and the
//! way its sketches come together.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

const TABLE: &str = "CREATE TABLE t AS SELECT i, i % 7 AS g, i // 40 AS few, \
    CASE WHEN i % 11 = 0 THEN NULL ELSE 'text number ' || (i % 3000) END AS s, \
    ['AIR', 'RAIL', 'SHIP', 'TRUCK AND MORE'][i % 4 + 1] AS d FROM range(50000) t(i)";

/// The results are those of the C++ baseline.
#[test]
fn estimates_are_those_of_the_baseline() {
    let db = Database::open_in_memory().unwrap();
    let c = &mut db.connect().unwrap();
    rows(c, TABLE);
    let groups: Vec<String> = (0..7).map(|g| format!("{g},2984,4,3045")).collect();
    let groups: Vec<&str> = groups.iter().map(String::as_str).collect();
    let cases: [(&str, &[&str]); 6] = [
        (
            "SELECT approx_count_distinct(s), approx_count_distinct(d), approx_count_distinct(i), \
             approx_count_distinct(s) FILTER (i % 3 = 0) FROM t",
            &["2984,4,50244,1010"],
        ),
        (
            "SELECT g, approx_count_distinct(s), approx_count_distinct(d), approx_count_distinct([s, d]) FROM t \
             GROUP BY g ORDER BY g",
            &groups,
        ),
        // groups of 40 rows, whose sketches stay lists
        (
            "SELECT sum(a), max(a), min(a), sum(b) FROM (SELECT few, approx_count_distinct(s) a, \
             approx_count_distinct(d) b FROM t GROUP BY few)",
            &["45903,38,34,5000"],
        ),
        (
            "SELECT approx_count_distinct(NULL::VARCHAR), approx_count_distinct(s) FROM t WHERE i % 11 = 0",
            &["0,0"],
        ),
        (
            "SELECT i // 25000, approx_count_distinct(CASE WHEN i < 25000 THEN s END) FROM t GROUP BY 1 ORDER BY 1",
            &["0,2984", "1,0"],
        ),
        ("SELECT approx_count_distinct(s) FROM t WHERE i < 0", &["0"]),
    ];
    for threads in [1, 8] {
        rows(c, &format!("SET threads = {threads}"));
        for (sql, expected) in cases {
            assert_eq!(rows(c, sql), expected, "{threads} threads: {sql}");
        }
    }
}

/// States of parts of the rows, of few and of many, come to the estimate over all rows.
#[test]
fn states_combine_to_the_whole() {
    let db = Database::open_in_memory().unwrap();
    let c = &mut db.connect().unwrap();
    rows(c, TABLE);
    for part in ["few", "i // 5000", "few % 3"] {
        let sql = format!(
            "SELECT finalize(combine_aggr(state)) FROM \
             (SELECT approx_count_distinct(s) EXPORT_STATE AS state FROM t GROUP BY {part})"
        );
        assert_eq!(rows(c, &sql), ["2984"], "{part}");
    }
}
