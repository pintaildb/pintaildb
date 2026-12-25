//! Aggregates without GROUP BY that go by the order of the rows give on many threads what they give on one, where many
//! rows have equal keys.

use pintaildb::{Connection, Database};

fn row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap_or("NULL".into()))
        .collect()
}

/// Of `i`, which says where a row is in the input, and keys of which many are equal.
const AGGREGATES: &[&str] = &[
    "first(i)",
    "last(i)",
    "any_value(i)",
    "first(n)",
    "last(n)",
    "any_value(n)",
    "first(i ORDER BY k)",
    "last(i ORDER BY k)",
    "any_value(n ORDER BY k)",
    "first(i ORDER BY k DESC, s)",
    "last(i ORDER BY s, k)",
    "first(n ORDER BY s, k)",
    "first(d ORDER BY i DESC)",
    "arg_min(i, k)",
    "arg_max(i, k)",
    "arg_max(s, k)",
    "arg_min(n, s)",
    "arg_max({'i': i, 's': s}, k)",
    "first(i) FILTER (i > 250000)",
    "last(i ORDER BY k) FILTER (i % 3 = 1)",
    "first(i) FILTER (i < 0)",
    // beside them, some that go by all rows
    "count(*)",
    "sum(d)",
    "max(s)",
];

#[test]
fn threads_give_what_one_gives() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("SET threads = 1").unwrap();
    c.query(
        "CREATE TABLE t AS SELECT i, CASE WHEN i > 130000 AND i % 5 > 0 THEN i END AS n, (i * 7919) % 3 AS k, \
         'a text longer than twelve ' || (i % 2) AS s, i / 8 AS d FROM range(400000) r(i)",
    )
    .unwrap();
    c.query("CREATE TABLE few AS SELECT i FROM t WHERE i % 90000 = 7")
        .unwrap();
    c.query("CREATE TABLE none AS SELECT * FROM t WHERE i < 0").unwrap();
    let sources = [
        "FROM t",
        "FROM none",
        "FROM t WHERE i % 100003 = 5",
        "FROM t WHERE i > 390000",
        "FROM (SELECT * FROM t WHERE i > 200000 UNION ALL SELECT * FROM t WHERE i < 200000)",
        "FROM (SELECT * FROM t ORDER BY i DESC)",
        "FROM (SELECT t.* FROM t JOIN few ON t.i % 90000 = few.i % 90000)",
        "FROM (SELECT * FROM t LIMIT 250000 OFFSET 1000)",
    ];
    for source in sources {
        let of_one: Vec<String> = AGGREGATES
            .iter()
            .flat_map(|aggregate| row(&mut c, &format!("SELECT {aggregate} {source}")))
            .collect();
        c.query("SET threads = 8").unwrap();
        for _ in 0..3 {
            let together = format!("SELECT {} {source}", AGGREGATES.join(", "));
            for ((aggregate, found), expected) in AGGREGATES.iter().zip(row(&mut c, &together)).zip(&of_one) {
                assert_eq!(&found, expected, "{aggregate} {source}");
            }
        }
        // where all of them keep a row or a number, and beside one that keeps the values of all rows
        let alone = if source == "FROM t" { AGGREGATES.len() } else { 0 };
        for (aggregate, expected) in AGGREGATES.iter().zip(&of_one).take(alone) {
            assert_eq!(
                &row(&mut c, &format!("SELECT {aggregate} {source}"))[0],
                expected,
                "{aggregate} {source}"
            );
            // (those need all rows on one thread, or keep all values)
            let beside = format!("SELECT {aggregate}, stddev(d), corr(d, i), median(i) {source}");
            assert_eq!(&row(&mut c, &beside)[0], expected, "{beside}");
        }
        c.query("SET threads = 1").unwrap();
    }
    // the first and last rows are those of the table
    c.query("SET threads = 8").unwrap();
    assert_eq!(
        row(&mut c, "SELECT first(i), last(i), any_value(n) FROM t"),
        ["0", "399999", "130001"]
    );
}

#[test]
fn rows_of_a_shared_cte_keep_their_order() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("CREATE TABLE t AS SELECT i, i % 2 AS k FROM range(300000) r(i)")
        .unwrap();
    let query = "WITH w AS MATERIALIZED (SELECT i, k FROM t WHERE i % 7 > 0) \
                 SELECT (SELECT first(i ORDER BY k) FROM w), (SELECT last(i) FROM w WHERE k = 0), (SELECT sum(i) FROM w)";
    c.query("SET threads = 1").unwrap();
    let expected = row(&mut c, query);
    c.query("SET threads = 8").unwrap();
    for _ in 0..5 {
        assert_eq!(row(&mut c, query), expected);
    }
}

/// `query` gives on 8 threads what it gives on one, however the threads take their turns.
fn same_in_many_runs(c: &mut Connection, query: &str) -> Vec<String> {
    c.query("SET threads = 1").unwrap();
    let expected = row(c, query);
    c.query("SET threads = 8").unwrap();
    for _ in 0..25 {
        assert_eq!(row(c, query), expected, "{query}");
    }
    expected
}

const FIRST_AND_LAST: &str = "first(i), last(i), any_value(n), first(i ORDER BY k), last(i ORDER BY k), arg_min(i, k), \
                              arg_max(n, k), first(n) FILTER (n % 2 = 1), last(n ORDER BY k)";

#[test]
fn files_filters_and_joins_keep_the_order() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-first-without-groups-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    // `n` is NULL in the first row groups, and `i` has rows in few of them where it is filtered
    c.query("CREATE TABLE t AS SELECT i, CASE WHEN i > 150000 THEN i END AS n, i % 2 AS k FROM range(300000) r(i)")
        .unwrap();
    let file = |name: &str| directory.join(name).display().to_string();
    let (parquet, csv) = (file("t.parquet"), file("t.csv"));
    c.query(&format!("COPY t TO '{parquet}' (FORMAT parquet, ROW_GROUP_SIZE 10000)"))
        .unwrap();
    c.query(&format!("COPY t TO '{csv}' (HEADER)")).unwrap();
    let parquet = format!("'{parquet}'");
    let csv = format!("read_csv('{csv}', buffer_size = 200000, types = {{'n': 'BIGINT'}})");
    for source in ["t", &parquet, &csv] {
        let all = same_in_many_runs(&mut c, &format!("SELECT {FIRST_AND_LAST} FROM {source}"));
        assert_eq!(all[..6], ["0", "299999", "150001", "0", "1", "0"], "{source}");
        // most morsels have no row left
        let few = same_in_many_runs(
            &mut c,
            &format!("SELECT {FIRST_AND_LAST} FROM {source} WHERE i % 70001 = 70000"),
        );
        assert_eq!(few[..3], ["70000", "280003", "210002"], "{source}");
        same_in_many_runs(
            &mut c,
            &format!("SELECT {FIRST_AND_LAST} FROM (FROM {source} LIMIT 170000)"),
        );
    }
    // the rows of `u` that nothing matched come after all others, in a pipeline whose morsels count from 0 again
    c.query("CREATE TABLE u AS SELECT i * 100 AS j FROM range(5000) r(i)")
        .unwrap();
    for join in ["FULL", "RIGHT"] {
        let found = same_in_many_runs(
            &mut c,
            &format!(
                "SELECT first(i IS NULL), last(i IS NULL), arg_min(i IS NULL, 1), first(i IS NULL ORDER BY j IS NULL), \
                 first(i) FROM t {join} JOIN u ON t.i = u.j"
            ),
        );
        assert_eq!(found, ["false", "true", "false", "false", "0"], "{join}");
    }
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn long_values_wait_within_the_memory_limit() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("CREATE TABLE t AS SELECT i FROM range(2000000) r(i)").unwrap();
    // a text of 1 MB from each of some hundred morsels, of which few are kept at once
    c.query("SET memory_limit = '100MB'").unwrap();
    let found = same_in_many_runs(
        &mut c,
        "SELECT length(first(x)), left(first(x), 7), left(last(x), 7), left(arg_max(x, 1), 7) FROM \
         (SELECT CASE WHEN i % 10000 = 9999 THEN rpad(i::VARCHAR, 1000000, ' ') END AS x FROM t) WHERE x IS NOT NULL",
    );
    assert_eq!(found, ["1000000", "9999   ", "1999999", "9999   "]);
}
