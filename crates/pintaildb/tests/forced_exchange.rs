//! Forced exchanges (`PINTAILDB_FORCE_EXCHANGE`): scans split into their row groups or morsels, one share for each
//! partition; a hash aggregate that runs in two phases (partial copies over a split of its input, final copies over
//! a hash exchange of their states on the groups) or, when it can't, as one copy for each partition of its groups;
//! joins partitioned, broadcast and each way at random; all in fragments over the in-memory transport, give the rows
//! they give without them, at 1, 3 and 4 partitions; with the table in memory and read from a file by several threads,
//! with small exchange buffers that pause the producer, when the producer fails, and with forced spilling.

use pintaildb::{Connection, Database};
use pintaildb_core::execution::exchange::forced::{JoinStrategy, with_forced_join_strategy, with_forced_partitions};
use pintaildb_core::execution::exchange::skip::{SkipRule, with_skip_rule};
use pintaildb_core::planner::fragment::with_verification;
use std::collections::BTreeSet;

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

fn sorted(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    rows.sort();
    rows
}

const FILL: &str = "CREATE TABLE t AS SELECT i AS id, \
    CASE WHEN i % 31 = 0 THEN NULL ELSE 'Brand#' || (i % 25) END AS brand, \
    (i % 50)::INTEGER AS size, \
    (i * 7919 % 10007) AS supplier \
    FROM range(200000) r(i)";

/// Queries, and whether their rows come in an order the query asks for.
const QUERIES: &[(&str, bool)] = &[
    (
        "SELECT brand, count(*), sum(id), min(supplier) FROM t GROUP BY brand",
        false,
    ),
    (
        "SELECT brand, size, avg(supplier), list(id ORDER BY id)[1:3] FROM t GROUP BY brand, size",
        false,
    ),
    // what a Parquet scan can count itself, by the dictionary of a string column
    ("SELECT brand, count(*), sum(size) FROM t GROUP BY brand", false),
    (
        "SELECT size, count(*) AS c FROM t GROUP BY size ORDER BY c DESC, size",
        true,
    ),
    // an aggregate over an aggregate, and one joined to the table
    (
        "SELECT c, count(*) FROM (SELECT supplier, count(*) AS c FROM t GROUP BY supplier) GROUP BY c",
        false,
    ),
    // operators over partitions that are split right already: no exchange between them
    (
        "SELECT a.supplier, count(*), sum(b.size) FROM t a JOIN t b ON a.supplier = b.id GROUP BY a.supplier",
        false,
    ),
    (
        "SELECT g.supplier, g.c, t.id FROM (SELECT supplier, count(*) AS c FROM t GROUP BY supplier) g \
           JOIN t ON g.supplier = t.supplier WHERE t.id % 7 = 0",
        false,
    ),
    (
        "SELECT t.size, g.c FROM (SELECT size, count(*) AS c FROM t GROUP BY size) g JOIN t ON t.id = g.size \
           ORDER BY t.size",
        true,
    ),
    // no rows
    ("SELECT brand, count(*) FROM t WHERE id < 0 GROUP BY brand", false),
    // a scan with nothing but a filter or a projection above it is read whole; one of a range is split below an
    // aggregate; a Top-N's filter keeps its scan whole
    ("SELECT id, brand, size + supplier FROM t WHERE id % 997 = 3", false),
    (
        "SELECT i % 10 AS m, count(*), sum(i) FROM range(123457) r(i) GROUP BY m ORDER BY m",
        true,
    ),
    ("SELECT id, supplier FROM t ORDER BY supplier DESC, id LIMIT 7", true),
    // an input that can't be split goes through a round-robin exchange
    (
        "SELECT x % 3, count(*) FROM (VALUES (1), (2), (3), (4), (5), (6), (7)) v(x) GROUP BY ALL",
        false,
    ),
    // two phases: no groups, groups that are expressions, FILTER, sketches; and no rows without groups
    (
        "SELECT count(*), sum(id), avg(size), min(brand), max(supplier), bit_or(size) FROM t",
        true,
    ),
    (
        "SELECT size % 7 AS m, approx_count_distinct(supplier), sum(id) FILTER (WHERE size > 10), \
           bool_and(brand IS NOT NULL) FROM t GROUP BY m",
        false,
    ),
    ("SELECT count(*), sum(id), max(brand) FROM t WHERE id < 0", true),
    // one phase: DISTINCT, and aggregates whose result depends on the order of rows or that keep every row
    ("SELECT size, count(DISTINCT brand) FROM t GROUP BY size", false),
    (
        "SELECT size, quantile_disc(id, 0.25), median(supplier), stddev_samp(supplier)::DECIMAL(18, 6) FROM t \
           GROUP BY size",
        false,
    ),
    // joins of every kind the mode partitions, with keys that are NULL and keys that match nothing
    (
        "SELECT a.id, b.id FROM t a JOIN t b ON a.supplier = b.id WHERE a.id % 97 = 0",
        false,
    ),
    (
        "SELECT a.id, b.size FROM t a LEFT JOIN (SELECT * FROM t WHERE id < 5000) b ON a.id = b.supplier",
        false,
    ),
    (
        "SELECT a.id, b.id FROM (SELECT * FROM t WHERE id % 13 = 0) a RIGHT JOIN t b ON a.supplier = b.id",
        false,
    ),
    (
        "SELECT a.id, b.id FROM (SELECT * FROM t WHERE id % 3 = 0) a FULL JOIN (SELECT * FROM t WHERE id % 5 = 0) b \
           ON a.brand = b.brand AND a.id = b.id",
        false,
    ),
    (
        "SELECT id FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.supplier = a.id AND b.size = 7)",
        false,
    ),
    (
        "SELECT id FROM t a WHERE NOT EXISTS (SELECT 1 FROM t b WHERE b.supplier = a.id)",
        false,
    ),
    // a correlated subquery: a SINGLE join under a delim join, whose spilled partitions come after its input
    (
        "SELECT a.id, (SELECT b.brand FROM (SELECT * FROM t WHERE id % 3 = 0) b WHERE b.id = a.id) FROM t a",
        false,
    ),
    (
        "SELECT a.brand, count(*) FROM (SELECT * FROM t WHERE id < 2000) a JOIN (SELECT * FROM t WHERE id < 2000) b \
           ON a.brand IS NOT DISTINCT FROM b.brand AND a.size = b.size GROUP BY a.brand",
        false,
    ),
    // joins that can only be broadcast: a cross product, comparisons, a mark join, and a left join without keys
    (
        "SELECT count(*), sum(a.id * b.size) FROM (SELECT * FROM t WHERE id < 700) a, (SELECT * FROM t WHERE id < 300) b",
        true,
    ),
    (
        "SELECT a.id, b.id FROM (SELECT * FROM t WHERE id < 400) a JOIN (SELECT * FROM t WHERE id < 300) b \
           ON a.size < b.size AND a.supplier > b.supplier",
        false,
    ),
    (
        "SELECT a.id, b.id FROM (SELECT * FROM t WHERE id < 400) a JOIN (SELECT * FROM t WHERE id < 300) b \
           ON a.size <> b.size OR a.id = b.id",
        false,
    ),
    (
        "SELECT id, supplier IN (SELECT id FROM t WHERE size = 3), brand IN (SELECT brand FROM t WHERE id < 40) \
           FROM t WHERE id < 5000",
        false,
    ),
    (
        "SELECT a.id, b.id FROM (SELECT * FROM t WHERE id < 2000) a LEFT JOIN (SELECT * FROM t WHERE id < 100) b \
           ON a.size < b.size - 45",
        false,
    ),
    // a Top-N and a LIMIT over split rows: each partition keeps its first rows, the gather the first of those
    (
        "SELECT supplier, count(*) AS c, sum(id) FROM t GROUP BY supplier ORDER BY c DESC, supplier LIMIT 5 OFFSET 3",
        true,
    ),
    (
        "SELECT a.id, b.size FROM t a JOIN t b ON a.supplier = b.id ORDER BY b.size DESC, a.id LIMIT 11",
        true,
    ),
    (
        "SELECT count(*), count(DISTINCT x) FROM (SELECT a.id AS x FROM t a JOIN t b ON a.supplier = b.id \
           LIMIT 1000 OFFSET 50)",
        true,
    ),
    (
        "SELECT count(*) FROM (SELECT brand FROM t GROUP BY brand LIMIT 100 OFFSET 20)",
        true,
    ),
    // a correlated subquery runs a plan for each row, on one thread: plans that run at once would share the working
    // table of their recursive CTE. So the filter runs in one place, not in each copy of a broadcast join.
    (
        "WITH p AS MATERIALIZED (SELECT * FROM t WHERE id < 60), s AS MATERIALIZED (SELECT 7 AS x) \
           SELECT count(*) FROM p, s WHERE p.size <> s.x AND NOT EXISTS ( \
             WITH RECURSIVE w(n) AS (SELECT 1 UNION SELECT n + 1 FROM w WHERE n < p.size % 9) \
             SELECT 1 FROM w WHERE n > 3)",
        true,
    ),
];

/// The ways joins run that every query is checked with, and at how many partitions.
const STRATEGIES: &[(JoinStrategy, &[usize])] = &[
    (JoinStrategy::Random(0), &[1, 3, 4]),
    (JoinStrategy::Partitioned, &[3]),
    (JoinStrategy::Broadcast, &[3]),
];

fn check(connection: &mut Connection) {
    for &(sql, ordered) in QUERIES {
        let expected = with_forced_partitions(None, || rows(connection, sql));
        for &(strategy, counts) in STRATEGIES {
            for &partitions in counts {
                let actual = with_forced_join_strategy(strategy, || {
                    with_forced_partitions(Some(partitions), || rows(connection, sql))
                });
                let what = format!("{sql} with {partitions} partitions, joins {strategy:?}");
                if ordered {
                    assert_eq!(actual, expected, "{what}");
                } else {
                    assert_eq!(sorted(actual), sorted(expected.clone()), "{what}");
                }
            }
        }
    }
}

#[test]
fn forced_exchanges_give_the_same_rows() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 4").unwrap();
    connection.query(FILL).unwrap();
    check(&mut connection);

    let plan = with_forced_partitions(Some(3), || {
        rows(&mut connection, "EXPLAIN SELECT brand, count(*) FROM t GROUP BY brand")
    });
    let plan = plan.concat().join("\n");
    assert!(plan.contains("Fragment Gather"), "the plan has the fragments:\n{plan}");
    assert!(
        plan.contains("Splits: 3") && !plan.contains("Round robin") && plan.contains("Hash: #0"),
        "partial aggregates over a split scan, final ones over a hash exchange of the groups:\n{plan}"
    );
    // a plan that writes splits no scan, as each copy of a scan would see the rows when it starts
    with_forced_partitions(Some(3), || {
        connection
            .query("CREATE TABLE u AS SELECT * FROM t WHERE id < 100000")
            .unwrap();
        connection.query("INSERT INTO u SELECT * FROM u").unwrap();
        assert_eq!(
            rows(&mut connection, "SELECT count(*), count(DISTINCT id) FROM u"),
            vec![vec!["200000".to_string(), "100000".to_string()]]
        );
    });
    connection.query("DROP TABLE u").unwrap();
    // a volatile join condition runs in one place: each copy of a broadcast join would call nextval for every row of
    // the right side
    connection.query("CREATE SEQUENCE seq").unwrap();
    let count = with_forced_join_strategy(JoinStrategy::Broadcast, || {
        with_forced_partitions(Some(3), || {
            rows(
                &mut connection,
                "SELECT count(*) FROM (SELECT 2 AS i) l SEMI JOIN (SELECT 1 AS i) r ON l.i = r.i + nextval('seq')",
            )
        })
    });
    assert_eq!(count, vec![vec!["1".to_string()]]);
    assert_eq!(
        rows(&mut connection, "SELECT currval('seq')"),
        vec![vec!["1".to_string()]]
    );
    connection.query("DROP SEQUENCE seq").unwrap();
    let explain = |connection: &mut Connection, strategy: JoinStrategy, sql: &str| -> String {
        with_forced_join_strategy(strategy, || with_forced_partitions(Some(3), || rows(connection, sql)))
            .concat()
            .join("\n")
    };
    // a broadcast join: its right side goes to every copy, its left side is the split scan as it is
    let join = "EXPLAIN SELECT a.id FROM t a JOIN t b ON a.supplier = b.id";
    for strategy in [JoinStrategy::Broadcast, JoinStrategy::Cap(1 << 30)] {
        let plan = explain(&mut connection, strategy, join);
        assert!(
            plan.matches("Broadcast").count() == 1 && !plan.contains("Hash: #") && !plan.contains("Round robin"),
            "{strategy:?}:\n{plan}"
        );
    }
    // over the cap, the join runs partitioned; a join that can't, in one place
    let plan = explain(&mut connection, JoinStrategy::Cap(1000), join);
    assert!(
        !plan.contains("Broadcast") && plan.matches("Hash: #").count() == 2,
        "{plan}"
    );
    let plan = explain(
        &mut connection,
        JoinStrategy::Cap(1000),
        "EXPLAIN SELECT count(*) FROM t a, t b WHERE a.size < b.size",
    );
    assert!(!plan.contains("Broadcast") && !plan.contains("Hash: #"), "{plan}");
    // random: each join of a plan chooses for itself, some each way
    let many = "EXPLAIN SELECT count(*) FROM t a JOIN t b ON a.id = b.supplier JOIN t c ON b.id = c.supplier \
                JOIN t d ON c.id = d.supplier JOIN t e ON d.id = e.supplier JOIN t f ON e.id = f.supplier";
    let ways: BTreeSet<(usize, usize)> = (0..8)
        .map(|seed| {
            let plan = explain(&mut connection, JoinStrategy::Random(seed), many);
            (plan.matches("Broadcast").count(), plan.matches("Hash: #").count())
        })
        .collect();
    assert!(ways.len() > 1, "seeds choose differently: {ways:?}");
    // a Top-N over an aggregate's groups: one in each partition below the gather, one above it
    let plan = explain(
        &mut connection,
        JoinStrategy::Partitioned,
        "EXPLAIN SELECT supplier, count(*) AS c FROM t GROUP BY supplier ORDER BY c DESC LIMIT 5",
    );
    assert_eq!(
        plan.matches("Top N").count() + plan.matches("TOP_N").count(),
        2,
        "{plan}"
    );
    assert!(plan.contains("Gather"), "{plan}");
    let plan = with_forced_join_strategy(JoinStrategy::Partitioned, || {
        with_forced_partitions(Some(3), || rows(&mut connection, join))
    });
    let plan = plan.concat().join("\n");
    assert_eq!(
        plan.matches("Hash: #").count(),
        2,
        "both sides of the join go through hash exchanges:\n{plan}"
    );
    // an aggregate over a join on its groups takes the join's partitions as they are, and so does a join of an
    // aggregate on its groups: no exchange beyond the hash exchanges below the join. Not where compressed
    // materialization casts the key between them: equal values stay together, but hash differently.
    connection
        .query("SET disabled_optimizers = 'compressed_materialization'")
        .unwrap();
    for (sql, hashes) in [
        (
            "EXPLAIN SELECT a.supplier, count(*) FROM t a JOIN t b ON a.supplier = b.id GROUP BY a.supplier",
            2,
        ),
        (
            "EXPLAIN SELECT g.supplier, g.c, t.id FROM (SELECT supplier, count(*) AS c FROM t GROUP BY supplier) g \
               JOIN t ON g.supplier = t.supplier",
            2,
        ),
    ] {
        let plan = explain(&mut connection, JoinStrategy::Partitioned, sql);
        assert_eq!(plan.matches("Hash: #").count(), hashes, "{sql}:\n{plan}");
        assert_eq!(plan.matches("Fragment Gather").count(), 1, "{sql}:\n{plan}");
    }
    connection.query("RESET disabled_optimizers").unwrap();
}

/// A `sum` that statistics made a `sum_no_overflow` runs in two phases; one the query calls itself doesn't, and fails
/// as it does without exchanges when it passes an int64, also where the sum of each partition wouldn't.
#[test]
fn sums_proven_to_fit_run_in_two_phases() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection
        .query(
            "CREATE TABLE s AS SELECT i % 5 AS few, i % 50000 AS many, (i % 2001 - 1000)::INTEGER AS narrow, \
             i * 7919 - 500000000 AS wide, ((i * 7919) % 200001 - 100000)::DECIMAL(9, 2) AS price, \
             CASE WHEN i % 5 = 2 OR i % 7 = 0 THEN NULL ELSE (i % 1000)::DECIMAL(15, 2) END AS holes, \
             4000000000000000000 AS huge FROM range(300000) r(i)",
        )
        .unwrap();
    let phases = |plan: &str| plan.matches("Ungrouped Aggregate ").count() + plan.matches("Group By ").count();
    let sums = "count(*), sum(narrow), sum(wide), sum(price), sum(holes), sum(wide) FILTER (WHERE many < 100)";
    for sql in [
        format!("SELECT {sums} FROM s"),
        format!("SELECT few, {sums} FROM s GROUP BY few"),
        format!("SELECT many, {sums} FROM s GROUP BY many"),
        // no rows, and only NULLs
        format!("SELECT {sums} FROM s WHERE hash(many) = 1"),
        "SELECT few, sum(holes) FROM s WHERE few = 2 GROUP BY few".to_string(),
    ] {
        let expected = sorted(rows(&mut connection, &sql));
        let plain = rows(&mut connection, &format!("EXPLAIN {sql}")).concat().concat();
        assert!(plain.contains("sum_no_overflow"), "{plain}");
        for partitions in [1, 3, 4] {
            let plan = with_forced_partitions(Some(partitions), || rows(&mut connection, &format!("EXPLAIN {sql}")));
            let plan = plan.concat().concat();
            assert!(
                partitions == 1 || phases(&plan) == 2,
                "{sql} on {partitions}: not two phases\n{plan}"
            );
            let split = with_forced_partitions(Some(partitions), || rows(&mut connection, &sql));
            assert!(sorted(split) == expected, "{sql}: other rows on {partitions}");
        }
    }
    // past an int64: `sum` gives the sum; the query's own `sum_no_overflow` fails, though no partition has three rows
    let sum = "SELECT sum(huge) FROM s WHERE many < 3 AND wide < -490000000";
    let own = "SELECT sum_no_overflow(huge) FROM s WHERE many < 3 AND wide < -490000000";
    let expected = rows(&mut connection, sum);
    assert_eq!(expected, [["12000000000000000000"]]);
    let here = connection.query(own).unwrap_err();
    with_forced_partitions(Some(3), || {
        assert_eq!(rows(&mut connection, sum), expected);
        let plan = rows(&mut connection, &format!("EXPLAIN {own}")).concat().concat();
        assert_eq!(phases(&plan), 1, "{plan}");
        assert_eq!(connection.query(own).unwrap_err().message, here.message);
    });
}

/// An IN list of enough constants to become a MARK join filters each split of a scan where it is, whatever way joins
/// run, and gives the rows it gives without exchanges; with more constants than a vector holds they are broadcast.
#[test]
fn in_lists_filter_each_split_of_a_scan() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(FILL).unwrap();
    let many: Vec<String> = (0..3000).map(|i| (i * 3).to_string()).collect();
    let many = many.join(", ");
    let list = "size % 40 IN (3, 1, 4, 15, 9, 26)";
    let brands = "brand IN ('Brand#3', 'Brand#1', 'Brand#4', 'Brand#15', 'Brand#9', 'Brand#26')";
    // how often the plan has a broadcast: for a query's other joins, or for a long list
    for (sql, broadcasts) in [
        (format!("SELECT count(*), sum(id) FROM t WHERE {list}"), 0),
        (format!("SELECT count(*), sum(id) FROM t WHERE {brands} AND {list}"), 0),
        // NULL where the brand is, and everywhere but at a match where the list has a NULL
        (format!("SELECT {brands} AS m, count(*) FROM t GROUP BY m"), 0),
        // a list whose result is a value, NULL too
        (
            "SELECT nullif(a.size + b.size, 4) IN (3, 1, 15, 9, 26, 7) AS m, count(*) \
             FROM t a JOIN t b ON a.supplier = b.id GROUP BY m"
                .to_string(),
            1,
        ),
        (
            "SELECT nullif(size % 40, 4) IN (3, 1, 15, 9, 26, 7) AS m, count(*) FROM t GROUP BY m".to_string(),
            0,
        ),
        (
            "SELECT brand NOT IN ('Brand#3', 'Brand#1', NULL, 'Brand#15', 'Brand#9', 'x') AS m, count(*) \
             FROM t GROUP BY m"
                .to_string(),
            0,
        ),
        // NOT IN as a filter; with a NULL in the list no row passes
        (
            "SELECT count(*), sum(id) FROM t WHERE size % 40 NOT IN (3, 1, 4, 15, 9, 26)".to_string(),
            0,
        ),
        (
            "SELECT count(*), sum(id) FROM t WHERE size % 40 NOT IN (3, 1, NULL, 15, 9, 26)".to_string(),
            0,
        ),
        // a NULL and duplicates in the list: a row passes once
        (
            "SELECT count(*), sum(id) FROM t WHERE size % 40 IN (3, 3, NULL, 15, 15, 3, 26)".to_string(),
            0,
        ),
        // the marker below an OR, a NOT and IS NULL, and two lists at once
        (
            format!("SELECT count(*), sum(id) FROM t WHERE {brands} OR size = 7 OR {list}"),
            0,
        ),
        (
            format!("SELECT count(*), sum(id) FROM t WHERE NOT ({brands}) OR ({brands}) IS NULL"),
            0,
        ),
        (
            format!("SELECT {brands} AS a, {list} AS b, count(*), min(id) FROM t GROUP BY a, b"),
            0,
        ),
        // a split with no rows left
        (format!("SELECT count(*), sum(id) FROM t WHERE id < 10 AND {list}"), 0),
        (format!("SELECT count(*) FROM t WHERE supplier * 2 IN ({many})"), 1),
        (
            format!("SELECT a.size, count(*) FROM t a JOIN t b ON a.supplier = b.id WHERE a.{list} GROUP BY a.size"),
            1,
        ),
    ] {
        let expected = sorted(rows(&mut connection, &sql));
        for partitions in [1, 3, 4] {
            for strategy in [
                JoinStrategy::Broadcast,
                JoinStrategy::Cap(1 << 30),
                JoinStrategy::Partitioned,
            ] {
                let split = with_forced_join_strategy(strategy, || {
                    with_forced_partitions(Some(partitions), || rows(&mut connection, &sql))
                });
                assert!(
                    sorted(split) == expected,
                    "{sql}: other rows on {partitions}, {strategy:?}"
                );
            }
        }
        let plan = with_forced_join_strategy(JoinStrategy::Broadcast, || {
            with_forced_partitions(Some(3), || rows(&mut connection, &format!("EXPLAIN ANALYZE {sql}")))
        });
        let plan = plan.concat().join("\n");
        assert!(plan.contains("Splits: 3"), "{sql}:\n{plan}");
        // a list in a SELECT list stays an expression
        assert!(plan.contains("MARK") || !sql.contains("WHERE"), "{sql}:\n{plan}");
        assert_eq!(plan.matches("Broadcast").count(), broadcasts, "{sql}:\n{plan}");
    }
    // where the rows are needed in one place the scan is read whole, in its order, as under any other filter
    let sql = format!("SELECT id FROM t WHERE {list}");
    let expected = rows(&mut connection, &sql);
    assert!(with_forced_partitions(Some(3), || rows(&mut connection, &sql)) == expected);
}

/// Every copy of a scan of a Parquet file reads a share of its row groups, with and without read-ahead, on one thread
/// and on several: each then sends a partial row for each of the 7 groups. One copy that read them all would send 7.
#[test]
fn copies_share_the_row_groups_of_a_parquet_file() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let file = std::env::temp_dir().join(format!("pintaildb-shares-{}.parquet", std::process::id()));
    let at = file.display();
    let fill = "SELECT i, i % 7 AS g FROM range(100000) r(i)";
    connection
        .query(&format!("COPY ({fill}) TO '{at}' (ROW_GROUP_SIZE 5000)"))
        .unwrap();
    let sql = format!("SELECT g, count(*), sum(i) FROM '{at}' GROUP BY g");
    let expected = sorted(rows(&mut connection, &sql));
    for depth in [-1, 0] {
        for threads in [1, 4] {
            connection.query(&format!("SET read_ahead_depth = {depth}")).unwrap();
            connection.query(&format!("SET threads = {threads}")).unwrap();
            let split = with_forced_partitions(Some(3), || rows(&mut connection, &sql));
            assert_eq!(sorted(split), expected, "{threads} threads, read_ahead_depth {depth}");
            let plan = with_forced_partitions(Some(3), || rows(&mut connection, &format!("EXPLAIN ANALYZE {sql}")));
            let plan = plan.concat().join("\n");
            assert!(
                plan.contains("21 rows"),
                "{threads} threads, read_ahead_depth {depth}:\n{plan}"
            );
        }
    }
    std::fs::remove_file(&file).ok();
}

/// The rows the Parquet scan of `sql` gave, those of all its copies together, on `partitions` partitions. The fragments
/// are those a worker reads from the bytes it is sent.
fn scanned_rows(connection: &mut Connection, sql: &str, partitions: Option<usize>) -> u64 {
    let plan = with_forced_partitions(partitions, || {
        with_verification(|| rows(connection, &format!("EXPLAIN ANALYZE {sql}")))
    });
    let plan = plan.concat().join("\n");
    // the line below the files read, in the same of the boxes beside each other
    let read = "Total Files Read";
    let mut lines = plan.lines().skip_while(|line| !line.contains(read));
    let scanned = lines.next().zip(lines.next()).and_then(|(files, below)| {
        let column = files.split(read).next()?.chars().count();
        let below: String = below.chars().skip(column).take_while(|&c| c != '│').collect();
        below.trim().strip_suffix(" rows")?.replace(',', "").parse().ok()
    });
    scanned.unwrap_or_else(|| panic!("no rows of a scan:\n{plan}"))
}

/// The copies of a split Parquet scan add up the groups of their row groups themselves, as the scan does without
/// exchanges, and hand on a row for each group of a row group; the first step of the aggregate exports the states of
/// those totals. Row groups whose texts are not dictionary-encoded give rows, in the same scan. The rows are those of
/// the aggregate of plain rows, also where chunks of rows skip the first step.
#[test]
fn copies_group_in_the_scan_of_a_parquet_file() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let file = std::env::temp_dir().join(format!("pintaildb-scan-groups-{}.parquet", std::process::id()));
    let at = file.display();
    // 24 row groups of two vectors; `late` has a text of its own for each row of the last 6
    connection
        .query(&format!(
            "COPY (SELECT i, 'flag ' || (i % 3) AS a, CASE WHEN i % 4 = 0 THEN NULL ELSE 'status ' || (i % 2) END AS b, \
               CASE WHEN i >= 73728 THEN 'text ' || i ELSE 'text ' || (i % 5) END AS late, \
               (i % 50)::DECIMAL(15, 2) AS q, CASE WHEN i % 7 = 0 THEN NULL ELSE i % 1000 END AS n, \
               (i % 100)::TINYINT AS small, i * 1000003 AS big FROM range(98304) r(i)) \
             TO '{at}' (ROW_GROUP_SIZE 4096)"
        ))
        .unwrap();
    // each with the rows its scan gives when it groups
    let queries = [
        // (3 flags by the statuses 0, 1 and NULL)
        ("SELECT a, b, count(*), sum(q) FROM {} GROUP BY a, b", 24 * 9),
        (
            "SELECT a, count(n), sum(n), avg(n), avg(q), sum(small), sum(big), avg(big) FROM {} GROUP BY a",
            24 * 3,
        ),
        ("SELECT b, a, count(*) FROM {} GROUP BY b, a", 24 * 9),
        (
            "SELECT k, sum(v), count(*) FROM (SELECT a AS k, q AS v FROM {}) GROUP BY k",
            24 * 3,
        ),
        (
            "SELECT late, count(*), sum(n), avg(q) FROM {} GROUP BY late",
            18 * 5 + 24_576,
        ),
        (
            "SELECT a, count(*), sum(q) FROM {} GROUP BY a HAVING count(*) > 5",
            24 * 3,
        ),
        // what the scan can't add up
        ("SELECT a, max(n), count(*) FROM {} GROUP BY a", 98_304),
        ("SELECT a, count(DISTINCT n), sum(q) FROM {} GROUP BY a", 98_304),
        ("SELECT a, sum(q) FILTER (WHERE n > 3) FROM {} GROUP BY a", 98_304),
    ];
    for (sql, scanned) in queries {
        let sql = sql.replace("{}", &format!("'{at}'"));
        connection.query("SET parquet_aggregate_in_scan = false").unwrap();
        let expected = sorted(rows(&mut connection, &sql));
        connection.query("SET parquet_aggregate_in_scan = true").unwrap();
        for (threads, depth) in [(1, 0), (1, -1), (4, 0), (4, -1)] {
            connection.query(&format!("SET threads = {threads}")).unwrap();
            connection.query(&format!("SET read_ahead_depth = {depth}")).unwrap();
            for partitions in [None, Some(1), Some(3), Some(4)] {
                let what = format!("{sql} on {partitions:?}, {threads} threads, read_ahead_depth {depth}");
                for rule in [SkipRule::EveryOther, SkipRule::Measured(1_000)] {
                    let split = with_skip_rule(rule, || {
                        with_forced_partitions(partitions, || rows(&mut connection, &sql))
                    });
                    assert_eq!(sorted(split), expected, "{what}, {rule:?}");
                }
                assert_eq!(scanned_rows(&mut connection, &sql, partitions), scanned, "{what}");
            }
        }
    }
    // states a query exports itself
    let states = format!("SELECT a, sum(q) EXPORT_STATE AS s, avg(n) EXPORT_STATE AS v FROM '{at}' GROUP BY a");
    let sql = format!("SELECT a, finalize(s), finalize(v) FROM ({states})");
    let expected = sorted(rows(
        &mut connection,
        &format!("SELECT a, sum(q), avg(n) FROM '{at}' GROUP BY a"),
    ));
    for partitions in [None, Some(3)] {
        let split = with_forced_partitions(partitions, || rows(&mut connection, &sql));
        assert_eq!(sorted(split), expected, "{partitions:?}");
    }
    std::fs::remove_file(&file).ok();
}

/// Once the first step of an aggregate has no room for more groups, the split scan below it gives rows from the next
/// row group on, which can spill, where its totals can't.
#[test]
fn copies_that_group_in_the_scan_keep_to_the_memory_limit() {
    let id = std::process::id();
    let folder = std::env::temp_dir().join(format!("pintaildb-scan-groups-spill-{id}"));
    std::fs::create_dir_all(&folder).unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let file = folder.join("t.parquet");
    let at = file.display();
    // 60 row groups, each with 2,048 texts that no other has, 10 rows of each
    connection
        .query(&format!(
            "COPY (SELECT repeat('a long text ', 20) || (i // 20480 * 2048 + i % 2048) AS t, i % 100 AS n \
               FROM range(1228800) r(i)) TO '{at}' (ROW_GROUP_SIZE 20480)"
        ))
        .unwrap();
    connection
        .query(&format!("SET temp_directory = '{}'", folder.display()))
        .unwrap();
    connection.query("SET threads = 2").unwrap();
    let sql = format!("SELECT t, count(*), sum(n), avg(n) FROM '{at}' GROUP BY t");
    let expected = sorted(rows(&mut connection, &sql));
    assert_eq!(expected.len(), 122_880);
    for partitions in [None, Some(2)] {
        assert_eq!(
            scanned_rows(&mut connection, &sql, partitions),
            122_880,
            "{partitions:?}"
        );
    }
    connection.query("SET memory_limit = '24MB'").unwrap();
    for partitions in [None, Some(2)] {
        let limited = with_forced_partitions(partitions, || rows(&mut connection, &sql));
        assert!(sorted(limited) == expected, "{partitions:?}: other rows");
        let scanned = scanned_rows(&mut connection, &sql, partitions);
        assert!(
            scanned > 122_880 && scanned < 1_228_800,
            "{partitions:?}: {scanned} rows"
        );
    }
    std::fs::remove_dir_all(&folder).ok();
}

/// `EXPLAIN ANALYZE` shows what all copies of a fragment did, and the optimized plan the exchanges and split scans the
/// pass placed, with estimates.
#[test]
fn explain_shows_all_copies_and_the_exchanges() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 4").unwrap();
    connection.query(FILL).unwrap();
    let sql = "SELECT brand, count(*) FROM t GROUP BY brand";
    let analyzed = with_forced_partitions(Some(3), || rows(&mut connection, &format!("EXPLAIN ANALYZE {sql}")));
    let analyzed = analyzed.concat().join("\n");
    // the scan's three splits read all of the table; each sink's copies sent their rows, in frames
    assert!(
        analyzed.contains("Splits: 3") && analyzed.contains("200,000 rows"),
        "{analyzed}"
    );
    assert!(analyzed.contains("Bytes Sent: "), "{analyzed}");
    assert!(!analyzed.contains("Partition: 0"), "{analyzed}");

    connection.query("SET explain_output = 'optimized_only'").unwrap();
    let plan = with_forced_partitions(Some(3), || rows(&mut connection, &format!("EXPLAIN {sql}")));
    let plan = plan.concat().join("\n");
    assert!(
        plan.contains("Partitioning: Gather") && plan.contains("Partitioning: Hash: #0"),
        "{plan}"
    );
    assert!(plan.contains("Scan Split") && plan.contains("~200,000 rows"), "{plan}");
    // what the pass added has estimates too
    assert!(!plan.contains("~0 rows"), "{plan}");
    let plain = rows(&mut connection, &format!("EXPLAIN {sql}")).concat().join("\n");
    assert!(!plain.contains("Exchange"), "{plain}");
}

#[test]
fn forced_exchanges_over_a_file_read_in_parallel() {
    let directory = std::env::temp_dir().join(format!("pintail-forced-exchange-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("t.parquet");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 4").unwrap();
    connection.query(FILL).unwrap();
    connection
        .query(&format!("COPY t TO '{}' (ROW_GROUP_SIZE 10000)", file.display()))
        .unwrap();
    connection.query("DROP TABLE t").unwrap();
    connection
        .query(&format!("CREATE VIEW t AS SELECT * FROM '{}'", file.display()))
        .unwrap();
    check(&mut connection);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn fragments_see_the_connections_file_search_path() {
    let directory = std::env::temp_dir().join(format!("pintail-forced-search-path-{}", std::process::id()));
    for (sub, rows) in [("a", 3), ("b", 4)] {
        std::fs::create_dir_all(directory.join(sub)).unwrap();
        let lines: String = (0..rows).map(|i| format!("{i}\n")).collect();
        std::fs::write(directory.join(sub).join(format!("{sub}.csv")), format!("x\n{lines}")).unwrap();
    }
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!("SET file_search_path = '{}'", directory.display()))
        .unwrap();
    for partitions in [None, Some(3)] {
        // the glob and the read run in a fragment on a thread of its own, which has the setting too
        let (files, lines) = with_forced_partitions(partitions, || {
            (
                rows(&mut connection, "SELECT count(*) FROM glob('*/*.csv')"),
                rows(&mut connection, "SELECT count(*) FROM read_csv('*/*.csv')"),
            )
        });
        assert_eq!(files, vec![vec!["2".to_string()]], "{partitions:?}");
        assert_eq!(lines, vec![vec!["7".to_string()]], "{partitions:?}");
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_failing_producer_fails_the_query() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(FILL).unwrap();
    let error = with_forced_partitions(Some(3), || {
        connection
            .query("SELECT size, count(*) FROM t WHERE CASE WHEN id = 150000 THEN error('the producer broke') ELSE true END \
                    GROUP BY size")
            .unwrap_err()
    });
    let message = error.to_string();
    assert!(message.contains("the producer broke"), "{message}");
    assert!(
        !message.contains("Exchange failed"),
        "the real error, not its echo: {message}"
    );
    // the exchange was closed: the same plan shape runs again
    let again = with_forced_partitions(Some(3), || {
        rows(&mut connection, "SELECT count(*) FROM t GROUP BY size")
    });
    assert_eq!(again.len(), 50);
}

#[test]
fn a_query_that_stops_reading_stops_the_fragments() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(FILL).unwrap();
    with_forced_partitions(Some(3), || {
        // a join of 4 billion rows, of which the query reads 5: the fragments stop once the gather is left
        let started = std::time::Instant::now();
        let some = rows(
            &mut connection,
            "SELECT a.id, b.id FROM t a JOIN t b ON a.size = b.size LIMIT 5",
        );
        assert_eq!(some.len(), 5);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "the join ran to the end: {:?}",
            started.elapsed()
        );
        // the exchanges were closed: the same plan shape runs again, to the end
        let all = rows(
            &mut connection,
            "SELECT count(*) FROM t a JOIN t b ON a.id = b.supplier",
        );
        assert_eq!(all, vec![vec!["200000".to_string()]]);
    });
}

/// The parts of a split scan log what they read of its file where the statement logs, in this process and on workers in
/// it.
#[test]
fn the_reads_of_a_split_scan_are_logged() {
    use pintaildb_core::execution::exchange::workers::Workers;
    use std::sync::Arc;
    let file = std::env::temp_dir().join(format!("pintaildb-logged-scan-{}.parquet", std::process::id()));
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(FILL).unwrap();
    connection
        .query(&format!("COPY t TO '{}' (ROW_GROUP_SIZE 20000)", file.display()))
        .unwrap();
    connection.query("SET enable_external_file_cache = false").unwrap();
    let sql = format!("SELECT size, sum(supplier) FROM '{}' GROUP BY size", file.display());
    let mut logged = |partitions: Option<usize>, workers: Option<Arc<dyn Workers>>| -> u64 {
        connection.query("CALL truncate_pintaildb_logs()").unwrap();
        connection.query("CALL enable_logging('FileSystem')").unwrap();
        connection.set_workers(workers);
        with_forced_partitions(partitions, || connection.query(&sql)).unwrap();
        connection.set_workers(None);
        connection.query("CALL disable_logging()").unwrap();
        let bytes = rows(
            &mut connection,
            "SELECT coalesce(sum(bytes), 0)::BIGINT FROM pintaildb_logs_parsed('FileSystem') WHERE op = 'READ'",
        );
        bytes[0][0].parse().unwrap()
    };
    // at least the two columns, however the reads of the parts are put together
    let whole = logged(None, None);
    assert!(whole > 200_000, "{whole} bytes logged of the scan as it is");
    let workers: Arc<dyn Workers> = Arc::new(database.local_workers(2, 2));
    for (name, workers) in [("fragments", None), ("workers", Some(workers))] {
        let read = logged(Some(3), workers);
        assert!(
            read * 10 >= whole * 9,
            "{name}: {read} bytes logged, {whole} without exchanges"
        );
    }
    let _ = std::fs::remove_file(&file);
}

/// A gather in the middle of the plan is an exchange as well, whose reader may end before it has read every row: the
/// fragments that write it must not wait for it, whose exchange holds far less than they give.
#[test]
fn a_fragment_that_ends_early_leaves_its_exchanges() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(FILL).unwrap();
    let hashes = "SELECT id, md5(id::VARCHAR) AS hash FROM t GROUP BY ALL";
    let queries = [
        // each partition gives 60,000 rows, of which the LIMIT at the gather takes 60,000 in all
        format!("SELECT count(*), count(DISTINCT u.id) FROM t u JOIN ({hashes} LIMIT 60000) l ON u.id = l.id"),
        // one row of a scalar subquery, below a join and an aggregate
        format!("SELECT size, count(*) FROM t WHERE id > (SELECT avg(length(hash)) FROM ({hashes})) GROUP BY size"),
        // a join that has nothing to probe
        format!(
            "SELECT count(*) FROM ({hashes}) a JOIN (SELECT size FROM t WHERE size > 99 GROUP BY size) b ON a.id = b.size"
        ),
    ];
    for sql in &queries {
        let expected = sorted(rows(&mut connection, sql));
        for strategy in [JoinStrategy::Partitioned, JoinStrategy::Broadcast] {
            for partitions in [1, 3, 4] {
                let read = with_forced_join_strategy(strategy, || {
                    with_forced_partitions(Some(partitions), || rows(&mut connection, sql))
                });
                assert_eq!(sorted(read), expected, "{sql}, {strategy:?}, {partitions} partitions");
            }
        }
    }
}

#[test]
fn forced_spilling_gives_the_same_rows() {
    let directory = std::env::temp_dir().join(format!("pintail-forced-spill-{}", std::process::id()));
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 4").unwrap();
    connection
        .query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    connection.query(FILL).unwrap();
    connection.query("SET debug_force_external = true").unwrap();
    check(&mut connection);
    // the aggregates spill: with almost no room for files they fail
    connection.query("SET max_temp_directory_size = '1KB'").unwrap();
    let error = connection
        .query("SELECT supplier, count(*) FROM t GROUP BY supplier")
        .unwrap_err()
        .to_string();
    assert!(error.contains("max_temp_directory_size"), "{error}");
    let _ = std::fs::remove_dir_all(&directory);
}

/// Aggregates in two steps of every kind of state, with NULLs, empty groups' states and filters, by keys of every kind.
const TWO_STEPS: &[&str] = &[
    "SELECT id, count(*), count(brand), sum(size), avg(size), min(brand), max(brand) FROM t GROUP BY id",
    "SELECT brand, size, count(*), sum(supplier), min(id), max(id::DOUBLE), min(size::DECIMAL(9, 2)) FROM t GROUP BY ALL",
    "SELECT id % 1000 AS g, sum(id::DECIMAL(18, 3)), avg(id::DECIMAL(18, 3)), sum(id::HUGEINT), \
       bit_xor(size), bit_and(size), bit_or(size) FROM t GROUP BY g",
    "SELECT supplier, count(*) FILTER (WHERE size < 5), sum(id) FILTER (WHERE brand IS NULL), \
       bool_or(size = 3), bool_and(brand IS NULL), sum(CASE WHEN size > 7 THEN id END) FROM t GROUP BY supplier",
    "SELECT [size, supplier] AS g, {'a': brand} AS h, max(DATE '2020-01-01' + size), min(INTERVAL (size) DAY), \
       min(brand::BLOB) FROM t GROUP BY g, h",
    "SELECT DISTINCT brand, supplier FROM t",
    "SELECT size, approx_count_distinct(id), count(*) FROM t GROUP BY size",
];

#[test]
fn rows_that_skip_the_first_step_of_an_aggregate_give_the_same() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query(FILL).unwrap();
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for sql in TWO_STEPS {
            let expected = sorted(with_forced_partitions(None, || rows(&mut connection, sql)));
            for rule in [SkipRule::EveryOther, SkipRule::Measured(5_000)] {
                let actual = with_skip_rule(rule, || with_forced_partitions(Some(3), || rows(&mut connection, sql)));
                assert_eq!(sorted(actual), expected, "{sql} on {threads} threads, {rule:?}");
            }
        }
    }
    for &(sql, ordered) in QUERIES {
        let expected = with_forced_partitions(None, || rows(&mut connection, sql));
        let actual = with_skip_rule(SkipRule::EveryOther, || {
            with_forced_partitions(Some(3), || rows(&mut connection, sql))
        });
        match ordered {
            true => assert_eq!(actual, expected, "{sql}"),
            false => assert_eq!(sorted(actual), sorted(expected), "{sql}"),
        }
    }

    // measured: a group for each row skips the step, few groups don't
    let analyzed = |connection: &mut Connection, sql: &str| -> String {
        with_skip_rule(SkipRule::Measured(5_000), || {
            with_forced_partitions(Some(2), || rows(connection, &format!("EXPLAIN ANALYZE {sql}")))
        })
        .concat()
        .join("\n")
    };
    let skipped = analyzed(&mut connection, "SELECT id, sum(size) FROM t GROUP BY id");
    assert!(skipped.contains("Sent Ungrouped: "), "{skipped}");
    for sql in [
        "SELECT brand, sum(size) FROM t GROUP BY brand",
        "SELECT size, sum(id) FROM t GROUP BY size",
    ] {
        let grouped = analyzed(&mut connection, sql);
        assert!(!grouped.contains("Sent Ungrouped: "), "{sql}:\n{grouped}");
    }

    // a group that is an expression with an effect is computed once for each row
    connection.query("CREATE SEQUENCE numbers").unwrap();
    with_skip_rule(SkipRule::EveryOther, || {
        with_forced_partitions(Some(3), || {
            rows(
                &mut connection,
                "SELECT nextval('numbers') AS n, count(*) FROM t WHERE id < 5000 GROUP BY n",
            )
        })
    });
    assert_eq!(
        rows(&mut connection, "SELECT currval('numbers')"),
        vec![vec!["5000".to_string()]]
    );

    // an error in the rows ends the query
    let error = with_skip_rule(SkipRule::EveryOther, || {
        with_forced_partitions(Some(3), || {
            connection
                .query("SELECT id, sum((brand || 'x')::INTEGER) FROM t GROUP BY id")
                .unwrap_err()
        })
    });
    assert!(error.to_string().contains("Could not convert"), "{error}");
}

/// Whether this process has forced exchanges on all of its threads, also where one of the engine's threads plans a
/// subquery. If not, runs the test `name` in a process that has, and fails when that fails or hangs.
fn forced_in_this_process(name: &str) -> bool {
    const VARIABLE: &str = "PINTAILDB_FORCE_EXCHANGE";
    if std::env::var_os(VARIABLE).is_some() {
        return true;
    }
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(VARIABLE, "3")
        .spawn()
        .unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(180);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{name}: {status}");
            return false;
        }
        if std::time::Instant::now() > end {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("{name} hangs");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A subquery that runs once while every thread of the engine waits for its result: its fragments must not need one of
/// them. There are more morsels than threads, so each thread has one that asks for the result.
#[test]
fn a_subquery_with_exchanges_needs_none_of_the_threads_that_wait_for_it() {
    if !forced_in_this_process("a_subquery_with_exchanges_needs_none_of_the_threads_that_wait_for_it") {
        return;
    }
    // this one stays an expression, where a scalar one becomes a join; it is true for every row
    let holds = "i <> ANY (SELECT k FROM (SELECT i % 5 AS k, count(*) FROM range(60000) s(i) GROUP BY k) g)";
    let many = "range(400000) r(i)";
    let queries = [
        format!("SELECT count(*) FROM {many} WHERE {holds}"),
        format!("SELECT sum(CASE WHEN {holds} THEN 1 ELSE 0 END) FROM {many}"),
        format!("SELECT count(*) FROM {many} JOIN range(400000) b(j) ON i = j AND {holds}"),
        format!(
            "WITH c AS MATERIALIZED (SELECT i FROM {many} WHERE {holds}) \
               SELECT count(*) FROM (SELECT i FROM c UNION SELECT i FROM c)"
        ),
        format!(
            "WITH RECURSIVE c(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM c, \
               (SELECT count(*) AS x FROM {many} WHERE {holds}) WHERE n < 3 AND x > 0) SELECT count(*) * 100000 FROM c"
        ),
        format!(
            "SELECT sum(x) FROM (VALUES (0), (1)) v(a), \
               LATERAL (SELECT count(*) AS x FROM {many} WHERE {holds} AND i % 2 = a)"
        ),
    ];
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.query("SET threads = 64").unwrap();
    for query in &queries {
        println!("{query}");
        for _ in 0..2 {
            assert_eq!(rows(&mut connection, query), [["400000"]], "{query}");
        }
    }
}

/// An interrupted query ends while its threads wait for the result of a subquery with exchanges.
#[test]
fn an_interrupt_ends_a_subquery_that_threads_wait_for() {
    if !forced_in_this_process("an_interrupt_ends_a_subquery_that_threads_wait_for") {
        return;
    }
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.query("SET threads = 64").unwrap();
    let handle = connection.interrupt_handle();
    let interrupt = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        handle.interrupt();
    });
    let slow = "SELECT count(*) FROM range(400000) r(i) WHERE i <> ANY (SELECT k FROM \
        (SELECT a % 7 AS k, count(*) FROM range(10000000) s(a), range(1000000) u(b) GROUP BY k) g)";
    let error = connection.query(slow).expect_err("interrupted").to_string();
    interrupt.join().unwrap();
    assert!(error.contains("nterrupt"), "{error}");
}
