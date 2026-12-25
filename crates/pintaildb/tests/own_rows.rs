//! Statements that read the table they write find the rows from before them, not their own: each gives what it gives
//! when it reads a copy of the table.

use pintaildb::{Connection, Database};

/// `@` is the table to read: `t` itself, or `s`, its copy. They insert more rows than one chunk has, so that a part
/// that runs again could find some.
const STATEMENTS: [(&str, &str); 32] = [
    (
        "lateral",
        "INSERT INTO t SELECT x.c, 0 FROM range(2500) r(i), LATERAL (SELECT count(*) c FROM @ q WHERE q.i <= r.i % 3) x",
    ),
    (
        "lateral, one row",
        "INSERT INTO t SELECT x.i, 1 FROM range(2500) r(i), \
         LATERAL (SELECT i FROM @ q WHERE q.i <= r.i % 3 ORDER BY i DESC, v LIMIT 1) x",
    ),
    (
        "lateral, equal",
        "INSERT INTO t SELECT r.i, x.c FROM range(2500) r(i), LATERAL (SELECT count(*) c FROM @ q WHERE q.i = r.i % 5) x",
    ),
    (
        "lateral, left",
        "INSERT INTO t SELECT r.i, x.i FROM range(2500) r(i) \
         LEFT JOIN LATERAL (SELECT i FROM @ q WHERE q.i <= r.i % 3 LIMIT 100) x ON true",
    ),
    (
        "lateral, by name",
        "INSERT INTO t SELECT x.c, 0 FROM range(2500) r(i), \
         LATERAL (SELECT count(*) c FROM query_table('@') q WHERE q.i <= r.i % 3) x",
    ),
    (
        "lateral, returning",
        "INSERT INTO t SELECT x.c, 0 FROM range(2500) r(i), LATERAL (SELECT count(*) c FROM @ q WHERE q.i <= r.i % 3) x \
         RETURNING i",
    ),
    (
        "lateral, some columns",
        "INSERT INTO t (v) SELECT x.c FROM range(2500) r(i), LATERAL (SELECT count(*) c FROM @ q WHERE q.i <= r.i % 3) x",
    ),
    (
        "correlated",
        "INSERT INTO t SELECT (SELECT max(q.i) FROM @ q WHERE q.i <= r.i % 12), 0 FROM range(2500) r(i)",
    ),
    (
        "in a CASE",
        "INSERT INTO t SELECT i, CASE WHEN i > 2200 THEN (SELECT count(*) FROM @ WHERE v = 0) END FROM range(2500) r(i)",
    ),
    (
        "inequality join",
        "INSERT INTO t SELECT r.i % 10, 0 FROM range(2500) r(i) JOIN @ q ON q.i < r.i % 4 AND q.v <= r.i",
    ),
    ("cross join", "INSERT INTO t SELECT q.i, 0 FROM range(2500) r(i), @ q"),
    (
        "cross join, first",
        "INSERT INTO t SELECT q.i, 0 FROM @ q, range(2500) r(i)",
    ),
    (
        "not exists",
        "INSERT INTO t SELECT r.i, 0 FROM range(2500) r(i) WHERE NOT EXISTS (SELECT 1 FROM @ q WHERE q.i = r.i)",
    ),
    (
        "not in",
        "INSERT INTO t SELECT r.i, 0 FROM range(2500) r(i) WHERE i NOT IN (SELECT i FROM @)",
    ),
    (
        "newer",
        "INSERT INTO t SELECT r.i, 0 FROM range(2500) r(i) WHERE i > (SELECT max(i) FROM @)",
    ),
    (
        "asof",
        "INSERT INTO t SELECT q.i, 1 FROM range(2500) r(i) ASOF JOIN @ q ON r.i >= q.i",
    ),
    (
        "union all",
        "INSERT INTO t SELECT i, 1 FROM @ UNION ALL SELECT i, 2 FROM @ UNION ALL SELECT i, 3 FROM @",
    ),
    (
        "CTE, kept",
        "INSERT INTO t WITH c AS MATERIALIZED (SELECT i FROM @) \
         SELECT a.i, 0 FROM c a, range(3000) UNION ALL SELECT i, 0 FROM c",
    ),
    (
        "CTE, not kept",
        "INSERT INTO t WITH c AS NOT MATERIALIZED (SELECT i FROM @) \
         SELECT a.i, 0 FROM c a, range(3000) UNION ALL SELECT i, 0 FROM c",
    ),
    (
        "recursive",
        "INSERT INTO t WITH RECURSIVE c(n) AS (SELECT 1::BIGINT UNION ALL \
         SELECT n + 1 FROM c WHERE n < least(50, (SELECT count(*) FROM @))) SELECT n, 0 FROM c",
    ),
    (
        "recursive, join",
        "INSERT INTO t WITH RECURSIVE c(n) AS (SELECT 1::BIGINT UNION ALL \
         SELECT n + 1 FROM c JOIN @ q ON q.i = c.n WHERE n < 60) SELECT n, 0 FROM c",
    ),
    (
        "recursive, in a subquery",
        "INSERT INTO t SELECT r.i, x.m FROM range(2100) r(i), LATERAL (WITH RECURSIVE c(n) AS (SELECT r.i % 3 UNION ALL \
         SELECT n + 1 FROM c JOIN @ q ON q.i = c.n) SELECT max(n) AS m FROM c) x",
    ),
    (
        "update",
        "UPDATE t SET v = (SELECT count(*) FROM @ q WHERE q.v = 0 AND q.i <= t.i)",
    ),
    (
        "update, lateral",
        "UPDATE t SET v = x.c FROM range(2500) r(i), LATERAL (SELECT count(*) c FROM @ q WHERE q.v = 0 AND q.i <= r.i % 3) x \
         WHERE t.i = r.i",
    ),
    (
        "delete",
        "DELETE FROM t WHERE (SELECT count(*) FROM @ q WHERE q.i >= t.i AND q.i < t.i + 3) = 3",
    ),
    (
        "merge",
        "MERGE INTO t USING (SELECT r.i, x.c FROM range(2500) r(i), \
         LATERAL (SELECT count(*) c FROM @ q WHERE q.i <= r.i % 3) x) m ON t.i = m.i \
         WHEN MATCHED THEN UPDATE SET v = m.c WHEN NOT MATCHED THEN INSERT VALUES (m.i, m.c)",
    ),
    (
        "update, recursive",
        "UPDATE t SET v = m FROM (WITH RECURSIVE c(n) AS (SELECT 1::BIGINT UNION ALL \
         SELECT n + 1 FROM c JOIN @ q ON q.i = c.n AND q.v = 0) SELECT n, count(*) OVER () AS m FROM c) x WHERE t.i = x.n",
    ),
    (
        "delete, lateral",
        "DELETE FROM t USING (SELECT x.c FROM range(2500) r(i), LATERAL (SELECT count(*) c FROM @ q WHERE q.i <= r.i % 3) x \
         WHERE r.i > 2) y WHERE t.i = y.c",
    ),
    (
        "delete, recursive",
        "DELETE FROM t USING (WITH RECURSIVE c(n) AS (SELECT 1::BIGINT UNION ALL \
         SELECT n + 1 FROM c JOIN @ q ON q.i = c.n) SELECT n FROM c) x WHERE t.i = x.n",
    ),
    (
        "merge, recursive",
        "MERGE INTO t USING (WITH RECURSIVE c(n) AS (SELECT 1::BIGINT UNION ALL \
         SELECT n + 1 FROM c JOIN @ q ON q.i = c.n WHERE n < 60) SELECT n FROM c) x ON t.i = x.n + 5 \
         WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES (x.n + 5, 7)",
    ),
    (
        "through a macro",
        "INSERT INTO t SELECT x.c, 0 FROM range(2500) r(i), LATERAL (SELECT count_of_@(r.i % 3) c) x",
    ),
    (
        "through a view",
        "INSERT INTO t SELECT x.c, 0 FROM range(2500) r(i), LATERAL (SELECT count(*) c FROM view_of_@ q WHERE q.i <= r.i % 3) x",
    ),
];

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The number of rows of `t`, and a sum of their hashes.
fn rows(connection: &mut Connection) -> [String; 2] {
    let sql = "SELECT count(*), sum(hash(i, v)) FROM t";
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    [0, 1].map(|column| result.value(column, 0).try_to_string().unwrap())
}

fn start(connection: &mut Connection, threads: usize) {
    // a statement that never ends is a failure too
    run(
        connection,
        &format!("SET threads = {threads}; SET max_execution_time = 60000"),
    );
    run(
        connection,
        "CREATE TABLE t (i BIGINT DEFAULT -1, v BIGINT); INSERT INTO t SELECT i, 0 FROM range(10) r(i); \
         CREATE TABLE s AS FROM t; CREATE VIEW view_of_t AS FROM t; CREATE VIEW view_of_s AS FROM s; \
         CREATE MACRO count_of_t(n) AS (SELECT count(*) FROM t q WHERE q.i <= n); \
         CREATE MACRO count_of_s(n) AS (SELECT count(*) FROM s q WHERE q.i <= n)",
    );
}

/// Each statement in a transaction, on its own and after others that wrote to the tables, that is rolled back, and then
/// without one; `after_each` completes the table that is then made anew.
fn as_with_a_copy(connection: &mut Connection, about: &str, after_each: &str) {
    for (name, sql) in STATEMENTS {
        let before = rows(connection);
        let mut found = Vec::new();
        for table in ["s", "t"] {
            run(connection, "BEGIN");
            run(connection, &sql.replace('@', table));
            found.push(rows(connection));
            run(connection, "ROLLBACK");
            assert_eq!(rows(connection), before, "{about}: {name}");
        }
        assert_eq!(found[0], found[1], "{about}: {name}");
        assert_ne!(found[0], before, "{about}: {name}");
        // what the transaction did before is seen
        let mut found_after = Vec::new();
        for table in ["s", "t"] {
            run(connection, "BEGIN");
            for of in ["s", "t"] {
                run(
                    connection,
                    &format!("INSERT INTO {of} SELECT i, 0 FROM range(10, 500) r(i)"),
                );
                run(
                    connection,
                    &format!("INSERT INTO {of} VALUES (0, 0); DELETE FROM {of} WHERE i = 2"),
                );
            }
            run(connection, &sql.replace('@', table));
            found_after.push(rows(connection));
            run(connection, "ROLLBACK");
        }
        assert_eq!(found_after[0], found_after[1], "{about}, after others: {name}");
        assert_ne!(found_after[0], found[0], "{about}, after others: {name}");
        run(connection, &sql.replace('@', "t"));
        assert_eq!(rows(connection), found[0], "{about}, on its own: {name}");
        // a new table, as scans would go through the deleted rows of this one
        run(
            connection,
            "DROP TABLE t; CREATE TABLE t (i BIGINT DEFAULT -1, v BIGINT); INSERT INTO t FROM s",
        );
        run(connection, after_each);
    }
}

#[test]
fn in_memory() {
    for threads in [1, 8] {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        start(&mut connection, threads);
        as_with_a_copy(&mut connection, &format!("in memory, {threads} threads"), "SELECT 1");
    }
}

#[test]
fn in_a_file() {
    let folder = std::env::temp_dir().join(format!("pintaildb-own-rows-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for threads in [1, 8] {
        let path = folder.join(format!("{threads}.db"));
        let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
        start(&mut connection, threads);
        drop(connection);
        let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
        run(
            &mut connection,
            &format!("SET threads = {threads}; SET max_execution_time = 60000"),
        );
        as_with_a_copy(&mut connection, &format!("in a file, {threads} threads"), "SELECT 1");
    }
    let _ = std::fs::remove_dir_all(&folder);
}

/// The same with an index of each table, through which a query finds single rows.
#[test]
fn with_indexes() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    start(&mut connection, 8);
    run(&mut connection, "CREATE INDEX t_i ON t (i); CREATE INDEX s_i ON s (i)");
    as_with_a_copy(&mut connection, "with indexes", "CREATE INDEX t_i ON t (i)");
}

/// Rows that wait for the end of the statement go to a temporary file where they are too many for the memory.
#[test]
fn more_rows_than_memory() {
    let folder = std::env::temp_dir().join(format!("pintaildb-own-rows-many-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let mut connection = Database::open(folder.join("many.db"), false)
        .unwrap()
        .connect()
        .unwrap();
    run(
        &mut connection,
        "SET threads = 1; SET memory_limit = '60MB'; CREATE TABLE t (i BIGINT, v VARCHAR); \
         INSERT INTO t SELECT i, 'x' FROM range(10) r(i)",
    );
    run(
        &mut connection,
        "INSERT INTO t SELECT r.i, repeat(md5(r.i::VARCHAR), 8) || x.c FROM range(400000) r(i), \
         LATERAL (SELECT count(*) c FROM t q WHERE q.i <= r.i % 3) x",
    );
    let sql = "SELECT count(*), count(*) FILTER (WHERE v <> repeat(md5(i::VARCHAR), 8) || (i % 3 + 1)), \
               count(*) FILTER (WHERE i <> rowid - 10) FROM t WHERE v <> 'x'";
    let result = connection.query(sql).unwrap();
    let found = [0, 1, 2].map(|column| result.value(column, 0).try_to_string().unwrap());
    assert_eq!(found, ["400000", "0", "0"]);
    drop(connection);
    let _ = std::fs::remove_dir_all(&folder);
}

/// Keys and defaults of rows that wait for the end of the statement, and an error in the middle of them.
#[test]
fn keys_and_defaults() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(
        &mut connection,
        "CREATE SEQUENCE numbers; CREATE TABLE t (i BIGINT PRIMARY KEY, v BIGINT CHECK (v < 100), \
         n BIGINT DEFAULT nextval('numbers')); INSERT INTO t (i, v) SELECT i, 0 FROM range(-10, 0) r(i)",
    );
    let insert = "INSERT INTO t (i, v) SELECT r.i, x.c + CASE WHEN r.i = $ THEN 100 ELSE 0 END FROM range(5000) r(i), \
                  LATERAL (SELECT count(*) c FROM t q WHERE q.i <= r.i % 3) x";
    let before = rows(&mut connection);
    assert!(connection.query(&insert.replace('$', "4900")).is_err());
    assert_eq!(rows(&mut connection), before);
    run(&mut connection, &insert.replace('$', "-1"));
    let sql = "SELECT count(*) FILTER (WHERE v = 10), count(DISTINCT n - i) FROM t WHERE i >= 0";
    let result = connection.query(sql).unwrap();
    let found = [0, 1].map(|column| result.value(column, 0).try_to_string().unwrap());
    assert_eq!(found, ["5000", "1"]);
    // an ON CONFLICT and rows that are there already
    let again = "INSERT INTO t (i, v) SELECT r.i, x.c FROM range(4000, 6000) r(i), \
                 LATERAL (SELECT least(count(*), 50) c FROM t q WHERE q.i <= r.i % 3) x ON CONFLICT DO NOTHING";
    run(&mut connection, again);
    assert_eq!(rows(&mut connection)[0], "6010");
}
