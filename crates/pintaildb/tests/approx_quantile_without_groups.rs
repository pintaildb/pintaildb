//! `approx_quantile` without GROUP BY gives on many threads what it gives on one, to the last bit.

use pintaildb::{Connection, Database};

fn row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap_or("NULL".into()))
        .collect()
}

/// `d` has infinite values and NaN, `z` both zeros, `n` NULLs, first of all none that is not.
const TABLE: &str = "SELECT i, CASE i % 1000 WHEN 1 THEN 'inf'::DOUBLE WHEN 2 THEN '-inf'::DOUBLE WHEN 3 THEN 'nan'::DOUBLE \
     ELSE ln(1 + hash(i) % 1000003) END AS d, CASE i % 3 WHEN 0 THEN -0.0::DOUBLE WHEN 1 THEN 0.0::DOUBLE \
     ELSE (hash(i) % 7)::DOUBLE - 3 END AS z, CASE WHEN i > 130000 AND i % 5 > 0 THEN (hash(i) % 90001)::INTEGER END AS n, \
     (hash(i) % 100000)::DECIMAL(9, 2) AS m, DATE '2000-01-01' + (hash(i) % 5000)::INTEGER AS day FROM range(400000) r(i)";

const AGGREGATES: &[&str] = &[
    "approx_quantile(i, 0.5)",
    "approx_quantile(d, 0.5)",
    "approx_quantile(d, [0.0, 0.01, 0.25, 0.9, 0.999, 1.0])",
    "approx_quantile(z, [0.2, 0.4, 0.5, 0.6])",
    "approx_quantile(n, 0.75)",
    "approx_quantile(m, 0.3)",
    "approx_quantile(day, 0.3)",
    "approx_quantile(d, 0.5) FILTER (i % 3 = 1)",
    "approx_quantile(d, 0.5) FILTER (i > 250000)",
    "approx_quantile(d, 0.5) FILTER (i < 0)",
    "count(*)",
    "sum(d) FILTER (isfinite(d))",
    "median(n)",
    // these go by the order of the rows too
    "first(i)",
    "last(n)",
    "arg_max(i, m)",
];

fn table(connection: &mut Connection) {
    connection.query("SET threads = 1").unwrap();
    connection.query(&format!("CREATE TABLE t AS {TABLE}")).unwrap();
}

#[test]
fn threads_give_what_one_gives() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    c.query("CREATE TABLE some AS SELECT i FROM t WHERE i % 7 < 3").unwrap();
    let sources = [
        "FROM t",
        "FROM t WHERE i < 0",
        "FROM t WHERE i % 499 = 5",
        // of the last morsels only
        "FROM t WHERE i > 390000",
        "FROM t WHERE d > 9",
        "FROM (SELECT * FROM t WHERE i > 200000 UNION ALL SELECT * FROM t WHERE i < 200000)",
        "FROM t JOIN some USING (i)",
        // the rows without a match come in a pipeline of their own
        "FROM some RIGHT JOIN t USING (i)",
        "FROM (SELECT * FROM t LIMIT 300000)",
    ];
    let all = AGGREGATES.join(", ");
    for source in sources {
        for list in [&all, AGGREGATES[1], "approx_quantile(d, 0.9), sum(i)"] {
            let sql = format!("SELECT {list} {source}");
            c.query("SET threads = 1").unwrap();
            let one = row(&mut c, &sql);
            for threads in [2, 8] {
                c.query(&format!("SET threads = {threads}")).unwrap();
                for _ in 0..3 {
                    assert_eq!(row(&mut c, &sql), one, "{threads} threads: {sql}");
                }
            }
        }
    }
}

#[test]
fn cte_and_files_give_what_one_thread_gives() {
    let path = std::env::temp_dir().join(format!("approx_quantile_{}.parquet", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    let file = path.display();
    c.query(&format!("COPY t TO '{file}' (FORMAT parquet, ROW_GROUP_SIZE 20000)"))
        .unwrap();
    for sql in [
        format!("SELECT approx_quantile(d, [0.1, 0.5]), approx_quantile(n, 0.5) FROM '{file}'"),
        "WITH c AS MATERIALIZED (SELECT * FROM t WHERE i % 2 = 0) SELECT (SELECT approx_quantile(d, 0.5) FROM c), \
         (SELECT approx_quantile(d, 0.9) FROM c), (SELECT count(*) FROM c)"
            .to_string(),
        "SELECT approx_quantile(x, 0.5) FROM (SELECT i % 1000 AS g, sum(m) AS x FROM t GROUP BY g ORDER BY g)"
            .to_string(),
    ] {
        c.query("SET threads = 1").unwrap();
        let one = row(&mut c, &sql);
        c.query("SET threads = 8").unwrap();
        for _ in 0..3 {
            assert_eq!(row(&mut c, &sql), one, "{sql}");
        }
    }
    std::fs::remove_file(path).unwrap();
}

/// Each row that passes the filter gives 20,000, so that the values of a morsel take far more than the limit: they go to files.
#[test]
fn values_that_wait_go_to_files() {
    let directory = std::env::temp_dir().join(format!("approx_quantile_{}.tmp", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("CREATE TABLE few AS SELECT i FROM range(400000) r(i)").unwrap();
    let sql = "SELECT approx_quantile(hash(i * 20000 + j) % 1000003, [0.1, 0.5, 0.99]), count(*) \
               FROM (SELECT i, unnest(range(20000)) AS j FROM few WHERE i % 1000 = 0)";
    c.query("SET threads = 1").unwrap();
    let one = row(&mut c, sql);
    c.query("SET threads = 4").unwrap();
    assert_eq!(row(&mut c, sql), one);
    c.query("SET memory_limit = '40MB'").unwrap();
    assert_eq!(row(&mut c, sql), one);
    drop(c);
    let _ = std::fs::remove_dir_all(directory);
}
