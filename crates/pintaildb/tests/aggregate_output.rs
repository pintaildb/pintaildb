//! The groups an aggregate puts out after its threads' groups are merged by partition (a small piece per thread and
//! partition, put together into whole vectors) must be every group once, each with its own states: the answers the
//! same aggregates give as window functions over the rows, whatever the types of the keys (short and long strings,
//! NULLs, lists, structs), and in the order an ORDER BY asks for; and when another aggregate or a join reads them,
//! the answers of one thread. The table is read from a file, as threads read it in parallel there.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect()
}

const FILL: &str = "CREATE TABLE t AS SELECT i AS id, \
    CASE WHEN i % 31 = 0 THEN NULL ELSE 'Brand#' || (i % 25) END AS brand, \
    CASE WHEN i % 37 = 0 THEN NULL ELSE ['STANDARD POLISHED BRASS', 'MEDIUM BRUSHED COPPER', 'abc', '', \
        'PROMO PLATED STEEL'][i % 5 + 1] || (i % 7) END AS kind, \
    (i % 50)::INTEGER AS size, \
    (i * 7919 % 10007)::INTEGER AS supplier \
    FROM range(200000) r(i)";

/// An aggregate, and the same rows from window functions and DISTINCT (which keeps no states); whether the order of
/// the rows is the query's (compared as they come) or any (compared sorted).
const AS_WINDOWS: &[(&str, &str, bool)] = &[
    (
        "SELECT brand, kind, size, supplier, count(*) FROM t GROUP BY ALL",
        "SELECT DISTINCT brand, kind, size, supplier, count(*) OVER (PARTITION BY brand, kind, size, supplier) FROM t",
        false,
    ),
    (
        "SELECT kind, size, min(brand), max(supplier), sum(id) FROM t GROUP BY kind, size",
        "SELECT DISTINCT kind, size, min(brand) OVER w, max(supplier) OVER w, sum(id) OVER w FROM t \
           WINDOW w AS (PARTITION BY kind, size)",
        false,
    ),
    (
        "SELECT [brand, kind] AS l, count(*) FROM t GROUP BY l",
        "SELECT DISTINCT [brand, kind], count(*) OVER (PARTITION BY [brand, kind]) FROM t",
        false,
    ),
    (
        "SELECT {'b': brand, 's': size} AS st, sum(supplier) FROM t GROUP BY st",
        "SELECT DISTINCT {'b': brand, 's': size}, sum(supplier) OVER (PARTITION BY {'b': brand, 's': size}) FROM t",
        false,
    ),
    // TPC-H Q16's shape: groups of groups, counted, sorted with ties broken by every key
    (
        "SELECT brand, kind, size, count(DISTINCT supplier) AS c FROM t WHERE size IN (1, 7, 13, 21, 34, 49) \
           GROUP BY brand, kind, size ORDER BY c DESC, brand NULLS FIRST, kind NULLS FIRST, size",
        "SELECT DISTINCT brand, kind, size, count(*) OVER (PARTITION BY brand, kind, size) AS c \
           FROM (SELECT DISTINCT brand, kind, size, supplier FROM t WHERE size IN (1, 7, 13, 21, 34, 49)) \
           ORDER BY c DESC, brand NULLS FIRST, kind NULLS FIRST, size",
        true,
    ),
    // groups that are one row each, which no other thread has, beside groups of rows of every thread: in one
    // partition, those go to the output without a table and these through one
    (
        "SELECT CASE WHEN id % 4 = 0 THEN id % 1000 ELSE id END AS g, kind, count(*), sum(supplier), min(brand) \
           FROM t GROUP BY ALL",
        "SELECT DISTINCT CASE WHEN id % 4 = 0 THEN id % 1000 ELSE id END AS g, kind, count(*) OVER w, \
           sum(supplier) OVER w, min(brand) OVER w FROM t \
           WINDOW w AS (PARTITION BY CASE WHEN id % 4 = 0 THEN id % 1000 ELSE id END, kind)",
        false,
    ),
    (
        "SELECT id % 50000 AS g, max(kind), count(*), sum(supplier) FROM t GROUP BY g ORDER BY g",
        "SELECT DISTINCT id % 50000 AS g, max(kind) OVER w, count(*) OVER w, sum(supplier) OVER w FROM t \
           WINDOW w AS (PARTITION BY id % 50000) ORDER BY g",
        true,
    ),
];

/// Groups another aggregate or a join reads, compared with one thread's (sorted).
const READ_ON: &[&str] = &[
    "SELECT brand, kind, count(*), sum(supplier) FROM (SELECT brand, kind, size, supplier FROM t GROUP BY ALL) \
       GROUP BY brand, kind",
    "SELECT g.kind, count(*), sum(g.n) FROM (SELECT kind, size, count(*) AS n FROM t GROUP BY ALL) g \
       JOIN t ON t.kind = g.kind AND t.size = g.size WHERE t.id % 100 = 0 GROUP BY g.kind",
];

fn sorted(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    rows.sort();
    rows
}

#[test]
fn merged_groups_match_windows_and_one_thread() {
    // read from a file, where each thread's groups go to their partitions in small pieces
    let directory = std::env::temp_dir().join(format!("pintail-aggregate-output-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("aggregate_output.db");
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection.query(FILL).unwrap();
        connection.query("CHECKPOINT").unwrap();
    }
    let database = Database::open(&path, true).unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 1").unwrap();
    let want: Vec<Vec<Vec<String>>> = READ_ON.iter().map(|sql| sorted(rows(&mut connection, sql))).collect();
    for threads in [1, 2, 4, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for &(aggregate, windows, ordered) in AS_WINDOWS {
            let (mut got, mut expected) = (rows(&mut connection, aggregate), rows(&mut connection, windows));
            assert!(got.len() > 1, "{aggregate}");
            if !ordered {
                got.sort();
                expected.sort();
            }
            assert_eq!(got, expected, "{threads} threads: {aggregate}");
        }
        for (sql, want) in READ_ON.iter().zip(&want) {
            assert_eq!(&sorted(rows(&mut connection, sql)), want, "{threads} threads: {sql}");
        }
    }
    drop(connection);
    drop(database);
    let _ = std::fs::remove_dir_all(&directory);
}

/// Groups enough for each thread's table to fill several times, whose rows then go to their partitions as they are
/// made and stay there until the merge: each group once, with the states of all its rows, whichever threads and fills
/// of the tables they were in (every key is on two rows far apart), also when the memory limit makes threads spill.
#[test]
fn groups_of_tables_that_fill_again_are_merged_from_their_partitions() {
    const KEYS: i64 = 400_000;
    let directory = std::env::temp_dir().join(format!("pintail-aggregate-refill-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("aggregate_refill.db");
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "CREATE TABLE t AS SELECT i, i % {KEYS} AS k, \
                 CASE WHEN i % {KEYS} % 13 = 0 THEN NULL \
                      WHEN i % {KEYS} % 3 = 0 THEN 'a string long enough to be kept apart, number ' || (i % {KEYS}) \
                      ELSE 's' || (i % {KEYS}) END AS s \
                 FROM range({}) r(i)",
                2 * KEYS
            ))
            .unwrap();
        connection.query("CHECKPOINT").unwrap();
    }
    let database = Database::open(&path, true).unwrap();
    let mut connection = database.connect().unwrap();
    let text = |k: i64| match (k % 13, k % 3) {
        (0, _) => "NULL".to_string(),
        (_, 0) => format!("a string long enough to be kept apart, number {k}"),
        _ => format!("s{k}"),
    };
    for (threads, limit) in [(2, None), (4, None), (4, Some("30MB"))] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        if let Some(limit) = limit {
            connection.query(&format!("SET memory_limit = '{limit}'")).unwrap();
        }
        let got = rows(&mut connection, "SELECT k, s, count(*), sum(i) FROM t GROUP BY k, s");
        assert_eq!(got.len(), KEYS as usize, "{threads} threads, limit {limit:?}");
        let mut seen = vec![false; KEYS as usize];
        for row in got {
            let k: i64 = row[0].parse().unwrap();
            assert!(!std::mem::replace(&mut seen[k as usize], true), "group {k} twice");
            assert_eq!(
                row[1],
                text(k),
                "{threads} threads, limit {limit:?}: the text of group {k}"
            );
            assert_eq!(
                row[2], "2",
                "{threads} threads, limit {limit:?}: the count of group {k}"
            );
            assert_eq!(
                row[3],
                (2 * k + KEYS).to_string(),
                "{threads} threads, limit {limit:?}: the sum of group {k}"
            );
        }
    }
    drop(connection);
    drop(database);
    let _ = std::fs::remove_dir_all(&directory);
}

/// A GROUP BY whose first rows have many keys and the rest a few of them: the threads whose tables fill put their
/// groups in more partitions than those whose tables don't, and the merge puts each group's states together all the
/// same, whichever threads it was in.
#[test]
fn groups_of_threads_with_more_partitions_and_fewer_are_merged() {
    const DISTINCT: i64 = 1_000_000;
    const REPEATED: i64 = 3_000_000;
    const FEW: i64 = 100;
    let directory = std::env::temp_dir().join(format!("pintail-aggregate-mixed-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("aggregate_mixed.db");
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "CREATE TABLE t AS SELECT i, CASE WHEN i < {DISTINCT} THEN i * 7919 % {DISTINCT} ELSE i % {FEW} END AS k \
                 FROM range({}) r(i)",
                DISTINCT + REPEATED
            ))
            .unwrap();
        connection.query("CHECKPOINT").unwrap();
    }
    let database = Database::open(&path, true).unwrap();
    let mut connection = database.connect().unwrap();
    // the first rows have the keys in an order of their own (7919 is a prime that doesn't divide DISTINCT), so that
    // they are no run of rising keys; the row of each key there
    let mut first = vec![0i64; DISTINCT as usize];
    for i in 0..DISTINCT {
        first[(i * 7919 % DISTINCT) as usize] = i;
    }
    // the count and sum of each of the few keys: its first row and those of the rest
    let mut few = vec![(1i64, 0i64); FEW as usize];
    for (k, (count, sum)) in few.iter_mut().enumerate() {
        *sum = first[k];
        for i in (DISTINCT..DISTINCT + REPEATED).filter(|i| i % FEW == k as i64) {
            *count += 1;
            *sum += i;
        }
    }
    for threads in [4, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        let got = rows(&mut connection, "SELECT k, count(*), sum(i) FROM t GROUP BY k");
        assert_eq!(got.len(), DISTINCT as usize, "{threads} threads");
        let mut seen = vec![false; DISTINCT as usize];
        for row in got {
            let k: i64 = row[0].parse().unwrap();
            assert!(!std::mem::replace(&mut seen[k as usize], true), "group {k} twice");
            let (count, sum) = few.get(k as usize).copied().unwrap_or((1, first[k as usize]));
            assert_eq!(row[1], count.to_string(), "{threads} threads: the count of group {k}");
            assert_eq!(row[2], sum.to_string(), "{threads} threads: the sum of group {k}");
        }
    }
    drop(connection);
    drop(database);
    let _ = std::fs::remove_dir_all(&directory);
}
