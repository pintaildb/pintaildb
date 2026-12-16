//! The row groups and vectors that a join's build keys rule out are not read, and no row that matches is lost.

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

/// The most row groups a table has in the plan of `sql`, and how many of them it scanned.
fn scanned(connection: &mut Connection, sql: &str) -> (usize, usize) {
    let plan = rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat();
    plan.split("Row Groups Scanned: ")
        .skip(1)
        .map(|rest| {
            let mut numbers = rest
                .split(|c: char| !c.is_ascii_digit())
                .filter(|n| !n.is_empty())
                .map(|n| n.parse().unwrap());
            let scanned = numbers.next().unwrap();
            (numbers.next().unwrap(), scanned)
        })
        .max()
        .expect("a scan of row groups")
}

const ROWS: usize = 1_000_000;

/// `facts` in the order of its keys, with NULLs in its third row group only, and the keys to join it with.
fn fill(connection: &mut Connection) {
    for sql in [
        &format!(
            "CREATE TABLE facts AS SELECT i, CASE WHEN i BETWEEN 300000 AND 300100 THEN NULL ELSE (i // 100)::INTEGER END AS k, \
             (i // 100)::BIGINT AS b, DATE '2000-01-01' + (i // 1000)::INTEGER AS d FROM range({ROWS}) r(i)"
        ),
        "CREATE TABLE dense AS SELECT i::INTEGER AS k, i::BIGINT AS b, DATE '2000-01-01' + (i // 10)::INTEGER AS d \
         FROM range(4500, 5000) r(i)",
        // two far apart, for a list of keys with nothing between them
        "CREATE TABLE apart AS SELECT * FROM (VALUES (10, 10::BIGINT, DATE '2000-01-02'), (9900, 9900, DATE '2002-09-01')) v(k, b, d)",
        "CREATE TABLE one AS SELECT 7000::INTEGER AS k, 7000::BIGINT AS b, DATE '2001-12-01' AS d",
        "CREATE TABLE nulls AS SELECT NULL::INTEGER AS k, NULL::BIGINT AS b, NULL::DATE AS d UNION ALL SELECT 7000, 7000, DATE '2001-12-01'",
        "CREATE TABLE past AS SELECT 5000000 AS k, 5000000000 AS b, DATE '2100-01-01' AS d",
        "CREATE TABLE none AS SELECT * FROM one WHERE k < 0",
    ] {
        rows(connection, sql);
    }
}

fn check(connection: &mut Connection) {
    for threads in [1, 4] {
        rows(connection, &format!("SET threads = {threads}"));
        for keys in ["dense", "apart", "one", "nulls", "past", "none"] {
            for (column, unfiltered) in [("k", "k + 0"), ("b", "b + 0"), ("d", "d + 0")] {
                for op in ["=", "IS NOT DISTINCT FROM"] {
                    for join in if threads == 1 {
                        &["JOIN", "ANTI JOIN", "LEFT JOIN"][..]
                    } else {
                        &["JOIN"]
                    } {
                        let sql = |key: &str| {
                            format!(
                                "SELECT count(*), sum(i), min(i), max(i) FROM (SELECT i, {key} AS key FROM facts) f {join} {keys} ON f.key {op} {keys}.{column}"
                            )
                        };
                        let actual = rows(connection, &sql(column));
                        assert_eq!(actual, rows(connection, &sql(unfiltered)), "{threads} {}", sql(column));
                    }
                }
            }
            // keys of another type than the column
            let sql = |key: &str| format!("SELECT count(*), sum(i) FROM facts JOIN {keys} ON facts.{key} = {keys}.b");
            assert_eq!(
                rows(connection, &sql("k")),
                rows(connection, &sql("k + 0")),
                "{threads} {keys}"
            );
        }
    }
    let join = |keys: &str, column: &str| {
        format!("SELECT count(i) FROM facts JOIN {keys} ON facts.{column} = {keys}.{column}")
    };
    rows(connection, "SET threads = 1");
    for column in ["k", "b", "d"] {
        let (groups, read) = scanned(connection, &join("dense", column));
        assert!(groups >= 8 && read <= 2, "{column}: {read} of {groups}");
        let (groups, read) = scanned(connection, &join("apart", column));
        assert!(groups >= 8 && read <= 3, "{column}: {read} of {groups}");
    }
}

#[test]
fn join_keys_skip_row_groups_in_memory() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    fill(&mut connection);
    check(&mut connection);
    // rows that came after the zones were worked out
    rows(
        &mut connection,
        "INSERT INTO facts VALUES (-1, 4600, 4600, DATE '2001-04-05')",
    );
    rows(&mut connection, "UPDATE facts SET k = 4700, b = 4700 WHERE i = 5");
    check_changed(&mut connection);
}

#[test]
fn join_keys_skip_row_groups_of_a_file() {
    let path = std::env::temp_dir().join(format!("join_filter_zones_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        fill(&mut database.connect().unwrap());
    }
    {
        let database = Database::open(&path, false).unwrap();
        let mut connection = database.connect().unwrap();
        check(&mut connection);
        rows(
            &mut connection,
            "INSERT INTO facts VALUES (-1, 4600, 4600, DATE '2001-04-05')",
        );
        rows(&mut connection, "UPDATE facts SET k = 4700, b = 4700 WHERE i = 5");
        check_changed(&mut connection);
    }
    let _ = std::fs::remove_file(&path);
}

fn check_changed(connection: &mut Connection) {
    for column in ["k", "b"] {
        let sql = |key: &str| {
            format!("SELECT count(*), sum(i), min(i) FROM facts JOIN dense ON facts.{key} = dense.{column}")
        };
        let actual = rows(connection, &sql(column));
        assert_eq!(actual[0][0], "50002");
        assert_eq!(actual, rows(connection, &sql(&format!("{column} + 0"))));
    }
}
