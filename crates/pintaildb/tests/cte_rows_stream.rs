//! The rows of a query over a materialized CTE go on to what reads them as they come: into a join's build or probe, an
//! aggregate, a LIMIT, a UNION, a table. The results, and the order where there is one, are those of the CTE inlined.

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

fn connect(threads: usize) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        &format!("SET threads = {threads}"),
        "CREATE TABLE facts AS SELECT i, i % 5003 AS k, 'a text of row ' || (i % 701) AS s FROM range(300000) t(i)",
        "CREATE TABLE keys AS SELECT i * 2 AS k, 'key ' || i AS name FROM range(4000) t(i)",
    ] {
        rows(&mut connection, sql);
    }
    connection
}

#[test]
fn results_are_those_of_an_inlined_cte() {
    let queries = [
        // the build of an outer join, and its probe
        "SELECT count(*), sum(f.i) FROM facts f LEFT JOIN (WITH c AS @ (SELECT k, name FROM keys WHERE k > 100) \
         SELECT a.k FROM c a WHERE a.k > (SELECT avg(k) FROM c)) x ON x.k = f.k WHERE x.k IS NULL",
        "SELECT count(*), sum(x.i) FROM (WITH c AS @ (SELECT i, k FROM facts WHERE k % 3 = 0) \
         SELECT a.i, a.k FROM c a WHERE a.i > (SELECT avg(i) FROM c)) x JOIN keys USING (k)",
        // rows of a join in the CTE's query that matched nothing
        "WITH c AS @ (SELECT i, k FROM facts WHERE i % 7 = 0) SELECT count(*), count(c.i), count(name), sum(c.i) \
         FROM c FULL JOIN (SELECT * FROM keys WHERE k > 5000) d ON c.k = d.k",
        // aggregates over both uses, a CTE that reads another, and one in another
        "WITH c AS @ (SELECT i, s FROM facts WHERE k < 900) SELECT s, count(*), sum(a.i) FROM c a \
         WHERE a.i > (SELECT min(i) + 1000 FROM c) GROUP BY s ORDER BY s",
        "WITH c AS @ (SELECT i, k FROM facts), d AS @ (SELECT k, count(*) AS n FROM c GROUP BY k) \
         SELECT sum(n * c.k), count(*) FROM c JOIN d USING (k) WHERE n > (SELECT avg(n) FROM d)",
        "WITH c AS @ (WITH d AS @ (SELECT i, k FROM facts WHERE k > 10) SELECT i, k FROM d WHERE i % 2 = 0) \
         SELECT count(*), sum(i) FROM c WHERE k < (SELECT max(k) - 5 FROM c)",
        "WITH c AS @ (WITH d AS @ (SELECT i, k FROM facts WHERE k > 10) SELECT i, k FROM d WHERE i % 2 = 0) \
         SELECT count(*), sum(i) FROM c",
        // rows of a UNION in a CTE keep their order
        "WITH c AS @ (SELECT i, k FROM facts WHERE k < 900 UNION ALL SELECT -i, k FROM facts WHERE k > 4000), \
         d AS @ (SELECT i FROM c WHERE k % 2 = 0) SELECT i FROM d WHERE i <> (SELECT max(i) FROM d) LIMIT 30 OFFSET 26000",
        // branches of a UNION, below the CTE's query and above it
        "WITH c AS @ (SELECT i, k FROM facts WHERE k < 2000) SELECT k % 10 AS g, count(*), sum(i) FROM \
         (SELECT i, k FROM c UNION ALL SELECT i + 1, k FROM c WHERE i % 2 = 0) GROUP BY g ORDER BY g",
        "SELECT count(*), sum(k) FROM (SELECT k FROM keys UNION ALL (WITH c AS @ (SELECT i, k FROM facts) \
         SELECT k FROM c WHERE i > (SELECT avg(i) FROM c)))",
        // in order: a LIMIT, a window that streams, one over a UNION, and a result
        "WITH c AS @ (SELECT i, s FROM facts WHERE k % 2 = 0) SELECT i, s FROM c WHERE i > (SELECT avg(i) FROM c) \
         LIMIT 20 OFFSET 5000",
        "SELECT sum(r * i) FROM (WITH c AS @ (SELECT i FROM facts WHERE k % 2 = 0) \
         SELECT i, row_number() OVER () AS r FROM c)",
        "SELECT sum(r * i) FROM (WITH c AS @ (SELECT i FROM facts WHERE k % 2 = 0) SELECT i, row_number() OVER () AS r \
         FROM (SELECT i FROM c UNION ALL SELECT -i FROM c))",
        "WITH c AS @ (SELECT i, s FROM facts WHERE k = 17) SELECT * FROM c WHERE i > (SELECT min(i) FROM c)",
        // nothing at all
        "WITH c AS @ (SELECT i FROM facts WHERE i < 0) SELECT count(*) FROM c WHERE i > (SELECT count(*) FROM c)",
        "WITH c AS @ (SELECT i FROM facts) SELECT i FROM c LIMIT 0",
    ];
    for threads in [1, 8] {
        let mut connection = connect(threads);
        for query in queries {
            let mut of = |kind: &str| rows(&mut connection, &query.replace('@', kind));
            assert_eq!(of("MATERIALIZED"), of("NOT MATERIALIZED"), "{threads} threads: {query}");
        }
    }
}

#[test]
fn a_table_gets_the_rows_in_their_order() {
    for threads in [1, 8] {
        let mut connection = connect(threads);
        rows(
            &mut connection,
            "CREATE TABLE copied AS WITH c AS MATERIALIZED (SELECT i, s FROM facts WHERE k % 3 = 1) \
             SELECT * FROM c WHERE i >= (SELECT min(i) FROM c)",
        );
        // into the table that the CTE and the query over it read
        rows(
            &mut connection,
            "INSERT INTO copied WITH c AS MATERIALIZED (SELECT i, s FROM copied) \
             SELECT c.i + 1000000, c.s FROM c WHERE c.i > (SELECT avg(i) FROM copied)",
        );
        let sorted = rows(
            &mut connection,
            "SELECT count(*), count(*) FILTER (i <= before) FROM (SELECT i, lag(i) OVER (ORDER BY rowid) AS before FROM copied)",
        );
        let expected = rows(
            &mut connection,
            "WITH a AS (SELECT i FROM facts WHERE k % 3 = 1) SELECT (SELECT count(*) FROM a) + \
             (SELECT count(*) FROM a WHERE i > (SELECT avg(i) FROM a)), 0",
        );
        assert_eq!(sorted, expected, "{threads} threads");
    }
}

/// A profile still counts the rows that go through the CTE.
#[test]
fn profiles_count_the_rows_of_the_cte() {
    let mut connection = connect(8);
    let profile = rows(
        &mut connection,
        "EXPLAIN ANALYZE WITH c AS MATERIALIZED (SELECT i, k FROM facts) \
         SELECT count(*) FROM c JOIN keys USING (k) WHERE i > (SELECT 299999 - 12345 FROM c LIMIT 1)",
    )
    .concat()
    .concat();
    assert!(profile.contains("CTE Name: c"), "{profile}");
    let text = profile.split("CTE Name: c").nth(1).unwrap();
    let count = text.split(" row").next().unwrap().rsplit(' ').next().unwrap();
    assert_eq!(count, "1", "{profile}");
}

/// A reader that wants no more rows, and one that fails, stop what feeds them; the connection goes on.
#[test]
fn readers_that_stop_early_or_fail() {
    for threads in [1, 8] {
        let mut connection = connect(threads);
        let cte = "WITH c AS MATERIALIZED (SELECT i, k, s FROM facts)";
        for _ in 0..5 {
            let first = rows(
                &mut connection,
                &format!("{cte} SELECT i FROM c WHERE i >= (SELECT min(i) FROM c) LIMIT 1"),
            );
            assert_eq!(first, [["0"]]);
            let exists = format!("SELECT EXISTS ({cte} SELECT i FROM c WHERE i > (SELECT avg(i) FROM c))");
            assert_eq!(rows(&mut connection, &exists), [["true"]]);
            let fails = format!("{cte} SELECT sum((s || i)::INTEGER) FROM c WHERE i > (SELECT avg(i) FROM c)");
            let error = connection
                .query(&fails)
                .expect_err("a text that is no number")
                .to_string();
            assert!(error.contains("Could not convert"), "{error}");
        }
        assert_eq!(
            rows(&mut connection, &format!("{cte} SELECT count(*) FROM c")),
            [["300000"]]
        );
    }
}

/// A statement that writes to the table its CTE and the query over it read sees none of its own rows.
#[test]
fn a_statement_does_not_see_its_own_rows() {
    for threads in [1, 8] {
        let mut connection = connect(threads);
        let statements = [
            "INSERT INTO t WITH c AS @ (SELECT i, n FROM t WHERE i % 3 = 0) \
             SELECT t.i + 1000000, t.n FROM c JOIN t ON t.i = c.i OR t.i = c.i + 1",
            "INSERT INTO t WITH c AS @ (SELECT i, n FROM t WHERE i % 3 = 0) SELECT i + 1000000, n FROM c \
             WHERE i > (SELECT avg(i) FROM c) UNION ALL SELECT i + 2000000, n FROM t",
            "INSERT INTO t WITH c AS @ (SELECT i, n FROM t) SELECT i, 5 FROM c WHERE i < (SELECT avg(i) FROM c) \
             ON CONFLICT (i) DO UPDATE SET n = t.n + excluded.n",
            "UPDATE t SET n = x.n + 1, i = t.i + 1000000 FROM (WITH c AS @ (SELECT i, n FROM t) \
             SELECT i, n FROM c WHERE i > (SELECT avg(i) FROM c)) x WHERE x.i = t.i",
            "UPDATE t SET n = n + 1 WHERE i IN (WITH c AS @ (SELECT i, n FROM t) SELECT i FROM c WHERE n < (SELECT avg(n) FROM c))",
            "DELETE FROM t USING (WITH c AS @ (SELECT i, n FROM t) SELECT i FROM c WHERE i > (SELECT avg(i) FROM c)) x \
             WHERE x.i = t.i",
            "DELETE FROM t WHERE n > (WITH c AS @ (SELECT i, n FROM t) SELECT avg(n) FROM c WHERE i > (SELECT avg(i) FROM c))",
        ];
        for statement in statements {
            let mut after = |kind: &str| {
                rows(
                    &mut connection,
                    "CREATE OR REPLACE TABLE t (i BIGINT PRIMARY KEY, n BIGINT)",
                );
                let count = if statement.contains("JOIN") { 2000 } else { 30_000 };
                rows(
                    &mut connection,
                    &format!("INSERT INTO t SELECT i * 2 + (i % 2), i % 101 FROM range({count}) r(i)"),
                );
                let changed = rows(&mut connection, &statement.replace('@', kind));
                let state = rows(&mut connection, "SELECT count(*), sum(i), sum(n), sum(i * n) FROM t");
                (changed, state)
            };
            assert_eq!(
                after("MATERIALIZED"),
                after("NOT MATERIALIZED"),
                "{threads} threads: {statement}"
            );
        }
    }
}

/// More rows than the memory limit has room for go through the CTE.
#[test]
fn large_results_over_a_cte_fit_a_low_memory_limit() {
    let mut connection = connect(4);
    rows(&mut connection, "SET memory_limit = '100MB'");
    let sums = rows(
        &mut connection,
        "SELECT count(*), sum(a), sum(b + c) FROM (WITH c AS MATERIALIZED (SELECT i FROM range(2000) t(i)) \
         SELECT x.i AS a, y.i + 1 AS b, x.i * y.i AS c FROM c x, c y WHERE x.i >= (SELECT min(i) FROM c))",
    );
    let n = 2000i64;
    let sum = n * (n - 1) / 2;
    let expected = [n * n, sum * n, sum * n + n * n + sum * sum].map(|value| value.to_string());
    assert_eq!(sums, [expected]);
}
