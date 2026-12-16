//! A hash join on two integer equalities keys its rows by the pair of values as words (TPC-H Q5's join of
//! supplier by nation and supplier key). Its rows must be those of the same join keyed by the bytes of its
//! values, which a cast of the second key to VARCHAR forces: with NULLs, negative values, keys of
//! different widths, duplicates, and every join type.
//!
//! A join filter on an integer key drops the probe rows whose key is not on the build side, by a bit per
//! value when the keys are close together and a Bloom filter otherwise. Its rows must be those of the plan
//! without join filters.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

fn setup(connection: &mut Connection) {
    for sql in [
        // a: INTEGER and BIGINT keys, some NULL, some negative, with duplicates
        "CREATE TABLE l AS SELECT i AS id, \
           CASE WHEN i % 17 = 0 THEN NULL ELSE (i % 25) - 5 END::INTEGER AS a, \
           CASE WHEN i % 23 = 0 THEN NULL ELSE (i % 1000) - 100 END::BIGINT AS b, \
           (i % 7)::SMALLINT AS s, (i % 300)::SMALLINT AS t, \
           ((i % 1000) - 100) * 1000003 AS w \
         FROM range(100000) r(i)",
        "CREATE TABLE r AS SELECT i AS rid, \
           CASE WHEN i % 13 = 0 THEN NULL ELSE (i % 25) - 5 END::INTEGER AS a, \
           CASE WHEN i % 29 = 0 THEN NULL ELSE (i * 7 % 1200) - 100 END::BIGINT AS b, \
           (i % 5)::SMALLINT AS s, (i % 250)::SMALLINT AS t, \
           ((i * 7 % 1200) - 100) * 1000003 AS w \
         FROM range(5000) r(i)",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

#[test]
fn pair_keys_match_row_keys() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    setup(&mut connection);
    let joins = [
        "SELECT l.id, r.rid FROM l JOIN r ON {}",
        "SELECT l.id, r.rid FROM l LEFT JOIN r ON {}",
        "SELECT l.id, r.rid FROM l RIGHT JOIN r ON {}",
        "SELECT l.id, r.rid FROM l FULL JOIN r ON {}",
        "SELECT l.id FROM l SEMI JOIN r ON {}",
        "SELECT l.id FROM l ANTI JOIN r ON {}",
        "SELECT count(*), sum(l.id), sum(r.rid) FROM l, r WHERE {}",
    ];
    let conditions = [
        ("l.a = r.a AND l.b = r.b", "l.a = r.a AND l.b::VARCHAR = r.b::VARCHAR"),
        ("l.b = r.b AND l.a = r.a", "l.b::VARCHAR = r.b::VARCHAR AND l.a = r.a"),
        ("l.s = r.s AND l.t = r.t", "l.s = r.s AND l.t::VARCHAR = r.t::VARCHAR"),
    ];
    for join in joins {
        for (pair, row) in conditions {
            let fast = join.replace("{}", pair);
            let slow = join.replace("{}", row);
            let expected = rows(&mut connection, &slow);
            assert!(!expected.is_empty(), "{slow}");
            assert_eq!(rows(&mut connection, &fast), expected, "{fast}");
        }
    }
}

#[test]
fn join_filters_keep_the_rows_of_the_plan_without_them() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    setup(&mut connection);
    let queries = [
        // keys close together: a bit per value
        "SELECT count(*), sum(l.id) FROM l JOIN r ON l.b = r.b WHERE r.rid % 9 = 0",
        "SELECT count(*), sum(l.id) FROM l JOIN r ON l.a = r.a WHERE r.rid % 11 = 1",
        // keys far apart: a Bloom filter
        "SELECT count(*), sum(l.id) FROM l JOIN r ON l.w = r.w WHERE r.rid % 9 = 0",
        "SELECT count(*), sum(l.id) FROM l JOIN r ON l.w = r.w WHERE r.w < 0",
        // a negative minimum
        "SELECT count(*), sum(l.id) FROM l JOIN r ON l.b = r.b WHERE r.b < 0",
    ];
    for sql in queries {
        connection
            .query("SET disabled_optimizers = 'join_filter_pushdown'")
            .unwrap();
        let expected = rows(&mut connection, sql);
        connection.query("RESET disabled_optimizers").unwrap();
        assert_eq!(rows(&mut connection, sql), expected, "{sql}");
    }
}
