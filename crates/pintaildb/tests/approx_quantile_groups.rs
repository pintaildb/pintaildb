//! `approx_quantile` with GROUP BY gives on many threads, and when its groups go to files, what it gives on one, to the
//! last bit.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let text = |column, row| result.value(column, row).try_to_string().unwrap_or("NULL".into());
    let mut rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count()).map(|column| text(column, row)).collect();
            values.join("|")
        })
        .collect();
    rows.sort();
    rows
}

/// `d` has infinite values and NaN, `z` both zeros, `n` NULLs; `skewed` is one group for nine rows in ten.
const TABLE: &str = "SELECT i, CASE i % 1000 WHEN 1 THEN 'inf'::DOUBLE WHEN 2 THEN '-inf'::DOUBLE WHEN 3 THEN 'nan'::DOUBLE \
     ELSE ln(1 + hash(i) % 1000003) END AS d, CASE i % 3 WHEN 0 THEN -0.0::DOUBLE WHEN 1 THEN 0.0::DOUBLE \
     ELSE (hash(i) % 7)::DOUBLE - 3 END AS z, CASE WHEN i % 5 > 0 THEN (hash(i) % 90001)::INTEGER END AS n, \
     (hash(i) % 100000)::DECIMAL(9, 2) AS m, (hash(i + 7) % 2)::INTEGER AS two, \
     CASE WHEN i % 11 > 0 THEN (hash(i + 9) % 30)::INTEGER END AS few, 'group ' || (hash(i + 3) % 5000) AS many, \
     CASE WHEN hash(i + 5) % 10 = 0 THEN hash(i + 6) % 100 ELSE 0 END AS skewed, i // 100 AS sorted FROM range(400000) r(i)";

fn table(connection: &mut Connection) {
    connection.query("SET threads = 1").unwrap();
    connection.query(&format!("CREATE TABLE t AS {TABLE}")).unwrap();
}

fn check(connection: &mut Connection, sql: &str) {
    connection.query("SET threads = 1").unwrap();
    let one = rows(connection, sql);
    for threads in [2, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for _ in 0..2 {
            assert!(rows(connection, sql) == one, "{threads} threads: {sql}");
        }
    }
}

const ALL: &str = "approx_quantile(d, 0.5), approx_quantile(d, [0.0, 0.01, 0.9, 1.0]), approx_quantile(z, 0.4), \
     approx_quantile(n, 0.75), approx_quantile(m, 0.3), approx_quantile(d, 0.5) FILTER (i % 3 = 1), \
     approx_quantile(d, 0.5) FILTER (i < 0), count(*), sum(z), avg(d) FILTER (isfinite(d)), median(n), \
     first(i), last(n), arg_max(i, m), corr(z, n), string_agg(i::VARCHAR, ',') FILTER (i % 97 = 0), \
     first(i ORDER BY m, i), min(many)";

#[test]
fn threads_give_what_one_gives() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    for group in [
        "two",
        "few",
        "many",
        "skewed",
        "sorted",
        "few, two",
        "many, few",
        "i % 3 + 0.5",
    ] {
        for list in [ALL, "approx_quantile(d, 0.9)"] {
            check(&mut c, &format!("SELECT {group}, {list} FROM t GROUP BY {group}"));
        }
    }
    // a DISTINCT aggregate, and more than one set of groups, stay on one thread
    check(
        &mut c,
        "SELECT few, approx_quantile(d, 0.5), count(DISTINCT n) FROM t GROUP BY few",
    );
    check(
        &mut c,
        "SELECT few, two, approx_quantile(d, 0.5) FROM t GROUP BY CUBE (few, two)",
    );
    check(
        &mut c,
        "SELECT few, approx_quantile(d, 0.5 ORDER BY m, i), approx_quantile(d, 0.5) FROM t GROUP BY few",
    );
}

#[test]
fn inputs_of_many_kinds() {
    let path = std::env::temp_dir().join(format!("approx_quantile_groups_{}.parquet", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    table(&mut c);
    c.query("CREATE TABLE part AS SELECT i FROM t WHERE i % 7 < 3").unwrap();
    let file = path.display();
    c.query(&format!("COPY t TO '{file}' (FORMAT parquet, ROW_GROUP_SIZE 20000)"))
        .unwrap();
    for source in [
        "(SELECT * FROM t WHERE i < 0)",
        "(SELECT * FROM t WHERE i % 499 = 5)",
        "(SELECT * FROM t WHERE i > 390000)",
        "(SELECT * FROM t WHERE i > 200000 UNION ALL SELECT * FROM t WHERE i < 200000)",
        "t JOIN part USING (i)",
        // the rows without a match come in a pipeline of their own
        "part RIGHT JOIN t USING (i)",
        "(SELECT * FROM t LIMIT 300000)",
        &format!("'{file}'"),
    ] {
        for group in ["few", "many"] {
            let list = "approx_quantile(d, 0.5), approx_quantile(n, 0.9), sum(i)";
            check(
                &mut c,
                &format!("SELECT {group}, {list} FROM {source} GROUP BY {group}"),
            );
        }
    }
    check(
        &mut c,
        "WITH c AS MATERIALIZED (SELECT * FROM t WHERE i % 2 = 0) \
         SELECT few, approx_quantile(d, 0.5) FROM c GROUP BY few UNION ALL SELECT two, approx_quantile(d, 0.9) FROM c GROUP BY two",
    );
    // (without the LIMIT, a sort below groups is left out)
    check(
        &mut c,
        "SELECT few, approx_quantile(x, 0.5) FROM (SELECT few, many, sum(m) AS x FROM t GROUP BY ALL ORDER BY ALL LIMIT 1000000) GROUP BY few",
    );
    std::fs::remove_file(path).unwrap();
}

/// The states of the groups take more than the limit: they go to files, and go on from there.
#[test]
fn groups_in_files() {
    let directory = std::env::temp_dir().join(format!("approx_quantile_groups_{}.tmp", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("CREATE TABLE t AS SELECT i, hash(i) % 1000003 / 7 AS d FROM range(3000000) r(i)")
        .unwrap();
    let sums = |groups: &str, list: &str| {
        format!(
            "SELECT count(*), sum(a), sum(b), max(a), bit_xor(hash(g, a, b)) \
             FROM (SELECT {groups} AS g, {list} FROM t GROUP BY g)"
        )
    };
    let all = [
        // of hundreds of rows each, few of a chunk
        sums("hash(i + 1) % 5000", "approx_quantile(d, 0.5) AS a, count(*) AS b"),
        // of about ten rows each
        sums(
            "(hash(i + 1) % 300000)::VARCHAR",
            "approx_quantile(d, 0.9) AS a, count(*) AS b",
        ),
        // the values of a median take their room too
        sums("hash(i + 1) % 5000", "approx_quantile(d, 0.1) AS a, median(d) AS b"),
    ];
    for sql in all {
        c.query("RESET memory_limit").unwrap();
        c.query("SET threads = 1").unwrap();
        let one = rows(&mut c, &sql);
        for threads in [1, 2, 8] {
            c.query(&format!("SET threads = {threads}")).unwrap();
            for limit in ["200MB", "100MB"] {
                c.query(&format!("SET memory_limit = '{limit}'")).unwrap();
                assert_eq!(rows(&mut c, &sql), one, "{threads} threads, {limit}: {sql}");
            }
            c.query("RESET memory_limit").unwrap();
            assert_eq!(rows(&mut c, &sql), one, "{threads} threads: {sql}");
        }
    }
    drop(c);
    let _ = std::fs::remove_dir_all(directory);
}

/// New groups come all along the input, also after the states of their partition went to files for the second time.
#[test]
fn groups_that_come_late() {
    let directory = std::env::temp_dir().join(format!("approx_quantile_late_{}.tmp", std::process::id()));
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("CREATE TABLE t AS SELECT i, hash(i) % 1000003 / 7 AS d FROM range(1200000) r(i)")
        .unwrap();
    let sql = "SELECT count(*), sum(rows), bit_xor(hash(g, a, b, c, d)) \
               FROM (SELECT i // 30 AS g, count(*) AS rows, approx_quantile(d, 0.5) AS a, approx_quantile(d + 1, 0.5) AS b, \
                       approx_quantile(-d, 0.5) AS c, approx_quantile(d * 2, 0.5) AS d FROM t GROUP BY g)";
    c.query("SET threads = 1").unwrap();
    let one = rows(&mut c, sql);
    assert!(one[0].starts_with("40000|1200000|"), "{one:?}");
    for (threads, limit) in [(8, "8MB"), (8, "16MB"), (16, "16MB")] {
        c.query(&format!("SET threads = {threads}")).unwrap();
        c.query(&format!("SET memory_limit = '{limit}'")).unwrap();
        for force in [false, true] {
            c.query(&format!("SET debug_force_external = {force}")).unwrap();
            assert_eq!(rows(&mut c, sql), one, "{threads} threads, {limit}, forced: {force}");
        }
    }
    drop(c);
    let _ = std::fs::remove_dir_all(directory);
}
