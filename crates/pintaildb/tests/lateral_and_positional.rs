//! LATERAL joins that become a duplicate eliminated join, subqueries in the groups and aggregates of a GROUP BY, which
//! are joined below the aggregate, and POSITIONAL joins, which gather their right side on all threads. The expected rows
//! are those of the C++ baseline.

use pintaildb::{Connection, Database};

/// A query and its rows, the columns between `|`.
type Case = (&'static str, &'static [&'static str]);

const SETUP: &[&str] = &[
    "CREATE TABLE t0(c0 BOOLEAN); CREATE TABLE t2(c1 INT); CREATE TABLE t3(c0 INT);",
    "INSERT INTO t3 VALUES (1); INSERT INTO t0 VALUES (TRUE); INSERT INTO t2 VALUES (1);",
    "CREATE VIEW v0(c0, c1, c2) AS SELECT DISTINCT t0.c0, t0.c0, t3.c0 FROM t0, t3;",
    "CREATE TABLE a(i INT, j INT); INSERT INTO a VALUES (1,10),(2,20),(2,21),(NULL,30),(4,NULL);",
    "CREATE TABLE b(k INT, v INT); INSERT INTO b VALUES (1,5),(1,6),(1,7),(2,8),(NULL,9),(2,NULL),(1,10);",
    "CREATE TABLE nn(k INT, v INT); INSERT INTO nn VALUES (1,5),(1,6),(2,8);",
];

/// Nested LATERAL joins, LEFT ones with NULLs on the right, and right sides that stay as they are.
const LATERAL: &[Case] = &[
    (
        "SELECT * FROM t2, v0 INNER JOIN ( SELECT t2.c1 AS col_0 WHERE v0.c2) as subQuery0 ON v0.c2",
        &["1|true|true|1|1"],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT v FROM b WHERE b.k = a.i ORDER BY v DESC NULLS LAST LIMIT 2) x ORDER BY ALL",
        &["1|10|7", "1|10|10", "2|20|8", "2|20|NULL", "2|21|8", "2|21|NULL"],
    ),
    (
        "SELECT * FROM a LEFT JOIN LATERAL (SELECT v FROM b WHERE b.k = a.i ORDER BY v LIMIT 1 OFFSET 1) x ON true ORDER BY ALL",
        &["1|10|6", "2|20|NULL", "2|21|NULL", "4|NULL|NULL", "NULL|30|NULL"],
    ),
    (
        "SELECT * FROM a LEFT JOIN LATERAL (SELECT v FROM b WHERE b.k = a.i) x ON x.v > a.j - 4 ORDER BY ALL",
        &[
            "1|10|7",
            "1|10|10",
            "2|20|NULL",
            "2|21|NULL",
            "4|NULL|NULL",
            "NULL|30|NULL",
        ],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT count(*) c, sum(v) s FROM b WHERE b.k = a.i) x ORDER BY ALL",
        &["1|10|4|28", "2|20|2|8", "2|21|2|8", "4|NULL|0|NULL", "NULL|30|0|NULL"],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT sum(v) s, max(v) m FROM b WHERE b.k = a.i) x ORDER BY ALL",
        &[
            "1|10|28|10",
            "2|20|8|8",
            "2|21|8|8",
            "4|NULL|NULL|NULL",
            "NULL|30|NULL|NULL",
        ],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT k, count(*) c FROM b WHERE b.k <= a.i GROUP BY k) x ORDER BY ALL",
        &[
            "1|10|1|4",
            "2|20|1|4",
            "2|20|2|2",
            "2|21|1|4",
            "2|21|2|2",
            "4|NULL|1|4",
            "4|NULL|2|2",
        ],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT * FROM (SELECT v FROM b WHERE b.k = a.i) p, LATERAL (SELECT p.v + a.j AS w, a.i AS q) r) x ORDER BY ALL",
        &[
            "1|10|5|15|1",
            "1|10|6|16|1",
            "1|10|7|17|1",
            "1|10|10|20|1",
            "2|20|8|28|2",
            "2|20|NULL|NULL|2",
            "2|21|8|29|2",
            "2|21|NULL|NULL|2",
        ],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT * FROM b, LATERAL (SELECT b.v * 2 AS w) r WHERE b.k = a.i) x ORDER BY ALL",
        &[
            "1|10|1|5|10",
            "1|10|1|6|12",
            "1|10|1|7|14",
            "1|10|1|10|20",
            "2|20|2|8|16",
            "2|20|2|NULL|NULL",
            "2|21|2|8|16",
            "2|21|2|NULL|NULL",
        ],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT v FROM b WHERE b.k = a.i UNION ALL SELECT a.j) x ORDER BY ALL",
        &[
            "1|10|5",
            "1|10|6",
            "1|10|7",
            "1|10|10",
            "1|10|10",
            "2|20|8",
            "2|20|20",
            "2|20|NULL",
            "2|21|8",
            "2|21|21",
            "2|21|NULL",
            "4|NULL|NULL",
            "NULL|30|30",
        ],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT DISTINCT k FROM b WHERE b.k = a.i) x, LATERAL (SELECT max(v) m FROM b WHERE b.k = x.k) y ORDER BY ALL",
        &["1|10|1|10", "2|20|2|8", "2|21|2|8"],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT v, (SELECT max(v) FROM b b2 WHERE b2.k = b.k) m FROM b WHERE b.k = a.i) x ORDER BY ALL",
        &[
            "1|10|5|10",
            "1|10|6|10",
            "1|10|7|10",
            "1|10|10|10",
            "2|20|8|8",
            "2|20|NULL|8",
            "2|21|8|8",
            "2|21|NULL|8",
        ],
    ),
    (
        "SELECT * FROM a, LATERAL (SELECT b.v FROM b WHERE b.k IN (SELECT i FROM a a2 WHERE a2.i = a.i)) x ORDER BY ALL",
        &[
            "1|10|5",
            "1|10|6",
            "1|10|7",
            "1|10|10",
            "2|20|8",
            "2|20|NULL",
            "2|21|8",
            "2|21|NULL",
        ],
    ),
    (
        "SELECT * FROM a LEFT JOIN LATERAL (SELECT sum(v) s, count(v) c FROM b WHERE b.k = a.i) x ON x.c > 0 ORDER BY ALL",
        &[
            "1|10|28|4",
            "2|20|8|1",
            "2|21|8|1",
            "4|NULL|NULL|NULL",
            "NULL|30|NULL|NULL",
        ],
    ),
    (
        "SELECT * FROM a LEFT JOIN LATERAL (SELECT v FROM nn WHERE nn.k = a.i ORDER BY v LIMIT 1) x ON true WHERE x.v IS NULL ORDER BY ALL",
        &["4|NULL|NULL", "NULL|30|NULL"],
    ),
    (
        "SELECT count(x.v), count(*), sum(x.v) FROM a LEFT JOIN LATERAL (SELECT v FROM nn WHERE nn.k = a.i ORDER BY v LIMIT 1) x ON true",
        &["3|5|21"],
    ),
    (
        "SELECT * FROM a LEFT JOIN LATERAL (SELECT nn.v + a.i AS s FROM nn WHERE nn.k >= a.i) x ON x.s > 7 WHERE a.j > 5 ORDER BY ALL",
        &["1|10|9", "2|20|10", "2|21|10", "NULL|30|NULL"],
    ),
    (
        "SELECT * FROM (SELECT k FROM nn WHERE k < 2) l LEFT JOIN LATERAL (SELECT b.v FROM b WHERE b.k = l.k + 1 LIMIT 5) x ON true WHERE x.v IS NOT NULL OR l.k = 1 ORDER BY ALL",
        &["1|8", "1|8", "1|NULL", "1|NULL"],
    ),
    (
        "SELECT * FROM nn l, LATERAL (SELECT b.v FROM b WHERE b.k = l.k AND l.k IS NOT NULL ORDER BY b.v NULLS LAST LIMIT 1) x ORDER BY ALL",
        &["1|5|5", "1|6|5", "2|8|8"],
    ),
    (
        "SELECT i, (SELECT max(v) FROM b WHERE b.k = a.i AND a.i IS NOT NULL) FROM a ORDER BY ALL",
        &["1|10", "2|8", "2|8", "4|NULL", "NULL|NULL"],
    ),
];

/// Subqueries in aggregate arguments, FILTER and GROUP BY.
const AGGREGATES: &[Case] = &[
    (
        "SELECT sum(CASE WHEN i IN (SELECT k FROM b) THEN 1 ELSE 0 END), count(*) FROM a",
        &["3|5"],
    ),
    (
        "SELECT i IN (SELECT k FROM b) g, count(*) FROM a GROUP BY g ORDER BY ALL",
        &["true|3", "NULL|2"],
    ),
    (
        "SELECT count(*) FILTER (WHERE i IN (SELECT k FROM b WHERE k IS NOT NULL)), count(*) FILTER (WHERE i NOT IN (SELECT k FROM b)) FROM a",
        &["3|0"],
    ),
    (
        "SELECT (SELECT max(v) FROM b WHERE b.k = a.i) g, count(DISTINCT (SELECT min(v) FROM b WHERE b.k = a.i)) FROM a GROUP BY g ORDER BY ALL",
        &["8|1", "10|1", "NULL|0"],
    ),
    (
        "SELECT i, EXISTS (SELECT 1 FROM b WHERE b.k = a.i) e, grouping(i), count(*) FROM a GROUP BY ROLLUP (i, e) ORDER BY ALL",
        &[
            "1|true|0|1",
            "1|NULL|0|1",
            "2|true|0|2",
            "2|NULL|0|2",
            "4|false|0|1",
            "4|NULL|0|1",
            "NULL|false|0|1",
            "NULL|NULL|0|1",
            "NULL|NULL|1|5",
        ],
    ),
    (
        "SELECT count(*), sum((SELECT 1 WHERE false)) FROM a WHERE false",
        &["0|NULL"],
    ),
    (
        "SELECT a2.i, (SELECT sum(CASE WHEN b.k IN (SELECT a2.i) THEN b.v END) FROM b) FROM a a2 ORDER BY ALL",
        &["1|28", "2|8", "2|8", "4|NULL", "NULL|NULL"],
    ),
];

/// A subquery in an ON clause runs per row: its filters of outer columns keep reading them above a projection.
const ON_CLAUSE: &[Case] = &[
    (
        "SELECT r0.i, r0.j FROM a r0 JOIN a r6 ON r0.j = r6.j AND (EXISTS (SELECT 1 FROM b r1 JOIN (SELECT r0.i AS c0 WHERE r0.i BETWEEN 1 AND 2) r2 ON r1.k = r2.c0)) IS DISTINCT FROM (r6.i = 1)",
        &["2|20", "2|21", "NULL|30"],
    ),
    (
        "SELECT r0.i, r0.j FROM a r0 JOIN a r6 ON r0.j = r6.j AND (EXISTS (SELECT 1 FROM b r1 CROSS JOIN (SELECT r0.i AS c0 WHERE r0.i > 1) r2)) IS DISTINCT FROM (r6.i = 1)",
        &["1|10", "2|20", "2|21", "NULL|30"],
    ),
    (
        "SELECT r0.i, r0.j FROM a r0 JOIN a r6 ON r0.j = r6.j AND (EXISTS (SELECT r0.i EXCEPT SELECT k FROM b WHERE r0.i > 1)) IS DISTINCT FROM (r6.i = 1)",
        &["NULL|30"],
    ),
];

/// Either side can be the shorter one, and chunks of the two sides need not line up.
const POSITIONAL: &[Case] = &[
    (
        "SELECT * FROM (SELECT * FROM a) x POSITIONAL JOIN b",
        &[
            "1|10|1|5",
            "2|20|1|6",
            "2|21|1|7",
            "NULL|30|2|8",
            "4|NULL|NULL|9",
            "NULL|NULL|2|NULL",
            "NULL|NULL|1|10",
        ],
    ),
    (
        "SELECT y.v FROM b x POSITIONAL JOIN (SELECT v, k FROM b WHERE k = 1) y",
        &["5", "6", "7", "10", "NULL", "NULL", "NULL"],
    ),
    (
        "SELECT x.i, y.i FROM (SELECT i FROM a WHERE i > 100) x POSITIONAL JOIN a y",
        &["NULL|1", "NULL|2", "NULL|2", "NULL|NULL", "NULL|4"],
    ),
    (
        "SELECT count(*), sum(x.r), sum(y.r), count(y.s), max(y.s), sum(hash(x.r, y.s, y.l)) IS NOT NULL FROM range(5000) x(r) POSITIONAL JOIN (SELECT r, 'a long string value ' || r s, [r, r+1] l FROM range(3001) t(r) WHERE r % 7 <> 0) y",
        &["5000|12497500|3858858|2572|a long string value 999|true"],
    ),
    (
        "SELECT count(*), count(x.r), sum(y.l[2]), max(y.s), min(y.st.a) FROM (SELECT r FROM range(100) t(r)) x POSITIONAL JOIN (SELECT r, 'a long string value ' || r s, [r, r+1] l, {'a': r} st FROM range(9001) t(r)) y",
        &["9001|100|40513501|a long string value 999|0"],
    ),
    ("SELECT count(*) FROM a POSITIONAL JOIN b", &["7"]),
    ("SELECT y.* FROM a x POSITIONAL JOIN b y WHERE x.i = 2", &["1|6", "1|7"]),
];

fn check(cases: &[Case], threads: usize) {
    let db = Database::open_in_memory().unwrap();
    let mut connection: Connection = db.connect().unwrap();
    connection.query(&format!("SET threads = {threads}")).unwrap();
    for sql in SETUP.iter().flat_map(|line| line.trim_end_matches(';').split("; ")) {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for (sql, expected) in cases {
        let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let mut rows: Vec<String> = (0..result.row_count())
            .map(|row| {
                let values =
                    (0..result.column_count()).map(|column| result.value(column, row).try_to_string().unwrap());
                values.collect::<Vec<_>>().join("|")
            })
            .collect();
        let mut expected: Vec<String> = expected.iter().map(|row| row.to_string()).collect();
        rows.sort();
        expected.sort();
        assert_eq!(rows, expected, "{sql} on {threads} threads");
    }
}

#[test]
fn lateral_joins_give_the_rows_of_the_baseline() {
    check(LATERAL, 1);
    check(LATERAL, 4);
}

#[test]
fn subqueries_in_aggregates_and_groups() {
    check(AGGREGATES, 1);
    check(AGGREGATES, 4);
}

#[test]
fn subqueries_in_on_clauses_read_the_outer_row() {
    check(ON_CLAUSE, 1);
    check(ON_CLAUSE, 4);
}

#[test]
fn positional_joins_keep_the_order_of_both_sides() {
    check(POSITIONAL, 1);
    check(POSITIONAL, 4);
    // a right side of several row groups, which threads gather
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "SET threads = 4",
        "CREATE TABLE big AS SELECT r, 'row number ' || r AS s FROM range(400000) t(r)",
    ] {
        connection.query(sql).unwrap();
    }
    for (filter, shift) in [("true", 0), ("y.r >= 130000", 130000)] {
        let sql = format!(
            "SELECT count(*) FROM big x POSITIONAL JOIN (SELECT r, s FROM big y WHERE {filter}) y \
             WHERE y.r = x.r + {shift} AND y.s = 'row number ' || (x.r + {shift})"
        );
        let result = connection.query(&sql).unwrap();
        let expected = (400000 - shift).to_string();
        assert_eq!(result.value(0, 0).try_to_string().unwrap(), expected, "{sql}");
    }
}

/// The gathered side of a positional and of a lateral join goes to a temporary file past the memory it may hold,
/// and comes back in its order.
#[test]
fn gathered_sides_spill() {
    for threads in [1, 4] {
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        for sql in [
            &format!("SET threads = {threads}"),
            "SET debug_force_external = true",
            "CREATE TABLE big AS SELECT r, r % 1000 AS k, 'row number ' || r AS s FROM range(300000) t(r)",
            "CREATE TABLE small AS SELECT r AS k, r * 2 AS v FROM range(900) t(r)",
        ] {
            connection.query(sql).unwrap();
        }
        for (sql, expected) in [
            (
                "SELECT count(*) FROM big x POSITIONAL JOIN (SELECT r, s FROM big WHERE r >= 100000) y \
                 WHERE y.r = x.r + 100000 AND y.s = 'row number ' || (x.r + 100000)",
                "200000",
            ),
            (
                "SELECT count(*) FROM (SELECT r FROM big WHERE r < 5) x POSITIONAL JOIN big y WHERE x.r IS NULL",
                "299995",
            ),
            (
                "SELECT count(*) FROM big, LATERAL (SELECT v FROM small WHERE small.k = big.k ORDER BY v LIMIT 1) x \
                 WHERE x.v = (big.r % 1000) * 2 AND big.s = 'row number ' || big.r",
                "270000",
            ),
            (
                "SELECT count(*) FROM big LEFT JOIN LATERAL (SELECT v FROM small WHERE small.k = big.k LIMIT 1) x \
                 ON true WHERE x.v IS NULL AND big.s = 'row number ' || big.r",
                "30000",
            ),
        ] {
            let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let count = result.value(0, 0).try_to_string().unwrap();
            assert_eq!(count, expected, "{sql} on {threads} threads");
        }
    }
}

/// An expression with a subquery is compared by its text, which names the tables it reads and leaves out their rows:
/// planning a query again once its tables are in memory takes no longer than the first time.
#[test]
fn a_table_prints_without_its_rows() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE big AS SELECT r AS k FROM range(3000000) t(r)",
        "CREATE TABLE keys AS SELECT r AS k FROM range(1000) t(r)",
    ] {
        connection.query(sql).unwrap();
    }
    let query = "SELECT sum(CASE WHEN k IN (SELECT k FROM big WHERE k % 2 = 0) THEN 1 ELSE 0 END) FROM keys";
    let result = connection.query(query).unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "500");
    let start = std::time::Instant::now();
    for _ in 0..3 {
        connection.query(&format!("EXPLAIN {query}")).unwrap();
    }
    // printing the rows takes far longer than planning, also in an optimized build (8 s for 20 million)
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
}
