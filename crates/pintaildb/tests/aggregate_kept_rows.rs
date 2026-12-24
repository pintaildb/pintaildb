//! Aggregates that keep the values of their rows (`median`, the quantiles, `string_agg`, `list`, any with ORDER BY)
//! count what they keep against the memory limit: with groups they write their states to files when there is no room for
//! more and give what they give without a limit, and one group that does not fit fails with the out-of-memory error.

use pintaildb::{Connection, Database};

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// A database that spills to a directory of the test `name`, which goes when it is dropped.
struct Spilling {
    connection: Connection,
    _db: Database,
    directory: std::path::PathBuf,
}

impl Spilling {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("pintail-kept-rows-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        run(
            &mut connection,
            &format!("SET temp_directory = '{}'", directory.display()),
        );
        Self {
            connection,
            _db: db,
            directory,
        }
    }
}

impl Drop for Spilling {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// `v` in no order, with NULLs; `s` with texts that are inlined and that are not.
const TABLE: &str = "CREATE TABLE t AS SELECT i, i % 7 AS few, i * 31 % 5000 AS many, \
     CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 7919 % 400009) / 8.0 END AS v, \
     CASE WHEN i % 13 = 0 THEN NULL WHEN i % 2 = 0 THEN 'text ' || i ELSE 'a longer text, number ' || i END AS s \
     FROM range(100000) r(i)";

const AGGREGATES: &[&str] = &[
    "median(v)",
    "median(i), count(*), sum(v), max(s)",
    "quantile_cont(v, [0.1, 0.5, 0.99])",
    "quantile_disc(s, 0.3)",
    "quantile_disc(v::DECIMAL(18, 3), 0.7)",
    "median(DATE '2000-01-01' + (i % 3000)::INTEGER)",
    "mad(v)",
    "string_agg(s)",
    "string_agg(s, ' | ') FILTER (i % 3 = 0)",
    "list(v), list(s)",
    "list([i, NULL])",
    "string_agg(s, '-' ORDER BY v DESC, i), list(i ORDER BY s, i), list('c' ORDER BY v)",
    "median(v), bit_xor(i), first(i), arg_max(s, i)",
    "approx_top_k(s, 3), approx_top_k([v], 2), count_if(i % 3 = 0)",
    FEW_ONLY,
];

/// States of thousands of bytes, for few groups.
const FEW_ONLY: &str = "median(v), approx_count_distinct(i), approx_quantile(v, 0.5) > 0";

#[test]
fn groups_past_the_memory_limit_are_those_without_one() {
    let mut db = Spilling::new("groups");
    let c = &mut db.connection;
    run(c, TABLE);
    for aggregates in AGGREGATES {
        for groups in ["few", "many", "'group ' || many, few"] {
            if *aggregates == FEW_ONLY && groups != "few" {
                continue;
            }
            let query = format!(
                "SELECT count(*), sum(hash(x)) FROM (SELECT {groups}, {aggregates} FROM t GROUP BY {groups}) x"
            );
            run(c, "SET debug_force_external = false");
            let unlimited = one(c, &query);
            run(c, "SET debug_force_external = true");
            assert_eq!(one(c, &query), unlimited, "{query}");
        }
    }
}

/// The same with a limit that is met while rows come in, on one thread and on several.
#[test]
fn a_limit_gives_the_same_groups() {
    let mut db = Spilling::new("limit");
    let c = &mut db.connection;
    run(c, TABLE);
    for aggregates in ["median(v)", "string_agg(s)", "list(s ORDER BY v, i)"] {
        let query = format!("SELECT count(*), sum(hash(x)) FROM (SELECT many, {aggregates} FROM t GROUP BY many) x");
        for threads in [1, 4] {
            run(c, &format!("SET threads = {threads}"));
            run(c, "RESET memory_limit");
            let unlimited = one(c, &query);
            run(c, "SET memory_limit = '30MB'");
            assert_eq!(one(c, &query), unlimited, "{query} on {threads} threads");
        }
    }
}

/// Statistics whose parts are put together from files are those worked out in memory, but for the last digits, which
/// depend on the order of the additions.
#[test]
fn statistics_are_the_same_but_for_the_last_digits() {
    let mut db = Spilling::new("statistics");
    let c = &mut db.connection;
    run(c, TABLE);
    let statistics = [
        "corr(v, i)",
        "regr_r2(v, i)",
        "regr_intercept(v, i)",
        "regr_slope(v, i)",
        "regr_count(v, i)",
        "regr_avgx(v, i)",
        "regr_sxx(v, i)",
        "regr_sxy(v, i)",
        "covar_pop(v, i)",
        "kurtosis(v)",
        "skewness(v)",
        "stddev(v)",
        "favg(v)",
        "fsum(v)",
        "product(1 + v / 1e12)",
    ];
    let columns = |of: &dyn Fn(usize, &str) -> String| {
        let columns = statistics.iter().enumerate().map(|(at, f)| of(at, f));
        columns.collect::<Vec<_>>().join(", ")
    };
    let query = format!(
        "SELECT many, median(v) AS m, {} FROM t GROUP BY many",
        columns(&|at, f| format!("{f} AS a{at}"))
    );
    run(c, &format!("CREATE TABLE unlimited AS {query}"));
    let far = columns(&|at, _| {
        format!(
            "count(*) FILTER (abs(a.a{at} - b.a{at}) > 1e-11 * greatest(abs(a.a{at}), 1) OR (a.a{at} IS NULL) <> (b.a{at} IS NULL))"
        )
    });
    run(c, "SET debug_force_external = true");
    run(c, &format!("CREATE TABLE spilled AS {query}"));
    let differ = one(
        c,
        &format!("SELECT count(*), {far} FROM unlimited a JOIN spilled b ON a.many = b.many AND a.m = b.m"),
    );
    assert_eq!(differ[0], "5000");
    for (statistic, differ) in statistics.iter().zip(&differ[1..]) {
        assert_eq!(differ, "0", "{statistic}");
    }
}

/// States that fold their rows count those they have yet to: many groups of few rows are written to files at the limit.
#[test]
fn rows_not_yet_folded_count() {
    let mut db = Spilling::new("folding");
    let c = &mut db.connection;
    let query = "SELECT count(k) FROM (SELECT kurtosis(i) AS k FROM range(600000) r(i) GROUP BY i % 100000)";
    run(c, "SET memory_limit = '30MB'");
    run(c, "SET max_temp_directory_size = '1KB'");
    let error = c.query(query).expect_err("rows to write to files").to_string();
    assert!(error.contains("max_temp_directory_size"), "{error}");
    run(c, "RESET max_temp_directory_size");
    assert_eq!(one(c, query), ["100000"]);
}

/// Averages of times and exported states keep no rows, and those of times before 1970 are rounded towards 1970 either way.
#[test]
fn averages_of_times_take_no_room() {
    let mut db = Spilling::new("times");
    let c = &mut db.connection;
    run(c, "SET memory_limit = '30MB'");
    let averages = "SELECT avg(make_timestamp(i)), avg(to_microseconds(i)), avg(TIME '00:00:00' + to_microseconds(i)), \
         finalize(avg(make_timestamp(i)) EXPORT_STATE), finalize(regr_count(i, i) EXPORT_STATE), bit_or(i) \
         FROM range(1000001) r(i)";
    assert_eq!(
        one(c, averages),
        [
            "1970-01-01 00:00:00.5",
            "00:00:00.5",
            "00:00:00.5",
            "1970-01-01 00:00:00.5",
            "1000001",
            "1048575"
        ]
    );
    let before = "SELECT epoch_us(avg(make_timestamp(x))), epoch_us(finalize(avg(make_timestamp(x)) EXPORT_STATE)) \
         FROM (VALUES (-1::BIGINT), (-2), (-4), (-8), (-9)) t(x)";
    assert_eq!(one(c, before), ["-4", "-4"]);
}

/// The ordered rows of the one group without GROUP BY need no more than about 40 bytes each for a number.
#[test]
fn ordered_rows_of_one_group_are_small() {
    let mut db = Spilling::new("ordered");
    let c = &mut db.connection;
    run(c, "SET memory_limit = '50MB'");
    let sorted = "SELECT len(l), l[1], l[1000000] FROM (SELECT list(i ORDER BY -i) AS l FROM range(1000000) r(i))";
    assert_eq!(one(c, sorted), ["1000000", "999999", "0"]);
}

/// `count_if` keeps no rows, and `approx_top_k` one per value: neither runs out of memory over many rows.
#[test]
fn counts_of_values_take_no_room_per_row() {
    let mut db = Spilling::new("counts");
    let c = &mut db.connection;
    let top = "SELECT approx_top_k(CASE WHEN i % 10 < 4 THEN 7 WHEN i % 10 < 7 THEN NULL ELSE i % 1000 END, 2) \
         FROM range(1000000) r(i)";
    let by_group = "SELECT list(t ORDER BY g) FROM (SELECT g, approx_top_k(v, 2) AS t FROM (SELECT i % 3 AS g, 'text ' || \
         (CASE WHEN i % 2 = 0 THEN i % 3 ELSE i % 500 END) AS v FROM range(600000) r(i)) GROUP BY g)";
    let top_of_group = one(c, by_group);
    assert_eq!(one(c, top)[0].split(',').next(), Some("[7"));
    let free = one(c, top);
    run(c, "SET memory_limit = '16MB'");
    assert_eq!(one(c, top), free);
    assert_eq!(one(c, by_group), top_of_group);
    assert_eq!(
        one(
            c,
            "SELECT count_if(i % 4 = 0), count_if(NULL), count_if(i < 0) FROM range(3000000) r(i)"
        ),
        ["750000", "NULL", "0"]
    );
}

/// One group whose values do not fit fails, rather than take memory past the limit; the connection goes on.
#[test]
fn one_group_past_the_memory_limit_fails() {
    let mut db = Spilling::new("one");
    let c = &mut db.connection;
    run(c, "SET memory_limit = '30MB'");
    for (aggregate, group) in [
        ("median(i / 3.0)", ""),
        ("string_agg(i::VARCHAR)", ""),
        ("string_agg(i::VARCHAR, ',' ORDER BY -i)", ""),
        ("list(i)", ""),
        ("string_agg(i::VARCHAR)", "GROUP BY i % 2"),
        ("median(i / 3.0)", "GROUP BY i < 0"),
    ] {
        let query = format!("SELECT {aggregate} FROM range(10000000) r(i) {group}");
        let error = c.query(&query).expect_err(&query).to_string();
        assert!(error.contains("Out of Memory"), "{query}: {error}");
        assert!(error.contains("SET memory_limit="), "{query}: {error}");
        assert_eq!(one(c, "SELECT median(i) FROM range(1001) r(i)"), ["500.0"]);
    }
}

/// A query that ends while its aggregate spills, on an error or because it is interrupted, leaves no file and gives its
/// memory back.
#[test]
fn a_query_that_ends_while_it_spills_leaves_nothing() {
    let mut db = Spilling::new("ends");
    let directory = db.directory.clone();
    let c = &mut db.connection;
    run(c, "SET memory_limit = '30MB'");
    let check = |c: &mut Connection, end: &str| {
        let files: Vec<_> = std::fs::read_dir(&directory).into_iter().flatten().flatten().collect();
        assert!(files.is_empty(), "{end}: {files:?}");
        let held =
            "SELECT memory_usage_bytes, temporary_storage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
        assert_eq!(one(c, held), ["0", "0"], "{end}");
    };
    let query = "SELECT count(m) FROM (SELECT median(i / 3.0) AS m FROM range(20000000) r(i) GROUP BY i % 100000)";
    run(c, "SET max_temp_directory_size = '20MB'");
    let error = c.query(query).expect_err("no room in the directory").to_string();
    assert!(error.contains("max_temp_directory_size"), "{error}");
    check(c, "an error");
    run(c, "RESET max_temp_directory_size");
    let handle = c.interrupt_handle();
    let watched = directory.clone();
    let interrupt = std::thread::spawn(move || {
        // once it has written files, or after a while in any case
        for _ in 0..3000 {
            let files = std::fs::read_dir(&watched).map_or(0, |files| files.count());
            if files > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        handle.interrupt();
    });
    let error = c.query(query).expect_err("interrupted").to_string();
    interrupt.join().unwrap();
    assert!(error.contains("Interrupt"), "{error}");
    check(c, "an interrupt");
    assert_eq!(one(c, "SELECT median(i) FROM range(1001) r(i)"), ["500.0"]);
}

/// Values at the edges of what is kept typed: no values, NULLs alone, empty texts, separators per row.
#[test]
fn kept_values_give_their_results() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    for (sql, expected) in [
        ("SELECT median(x) FROM (SELECT NULL::DOUBLE AS x)", "NULL"),
        (
            "SELECT median(x) FROM (VALUES (1.5::DOUBLE), (NULL), (2.5)) t(x)",
            "2.0",
        ),
        ("SELECT median(x) FROM (VALUES ('b'), ('a'), ('c')) t(x)", "b"),
        ("SELECT string_agg(x) FROM (VALUES (''), (NULL), ('')) t(x)", ","),
        (
            "SELECT string_agg(x) IS NULL FROM (VALUES (NULL::VARCHAR)) t(x)",
            "true",
        ),
        ("SELECT string_agg(x, '') = '' FROM (VALUES ('')) t(x)", "true"),
        ("SELECT list(x) FROM (VALUES (1), (NULL), (3)) t(x)", "[1, NULL, 3]"),
        ("SELECT list(x) FROM (SELECT 1 AS x WHERE false)", "NULL"),
        (
            "SELECT string_agg(x, ', ' ORDER BY y DESC) FROM (VALUES ('a', 1), ('b', 3), ('c', 2)) t(x, y)",
            "b, c, a",
        ),
    ] {
        assert_eq!(one(&mut c, sql), [expected], "{sql}");
    }
}

/// What a thread keeps before it writes its states follows from the limit and the threads, so each number of threads gets
/// the results. Only where a thread has less than about half a megabyte may the partitions they each hold not fit
/// together: that is the out-of-memory error with its advice, never a wrong result.
#[test]
fn tight_limits_with_many_threads() {
    let mut spilling = Spilling::new("tight");
    let c = &mut spilling.connection;
    run(
        c,
        "CREATE TABLE t AS SELECT i * 7919 % 16000 AS k, i AS a, 'v' || i % 13 AS s FROM range(80000) r(i)",
    );
    let queries = [
        "k, sum(a) AS x, min(s) AS y",
        "k, list(a) AS x, string_agg(s, ',') AS y",
        "k, median(a) AS x, approx_top_k(s, 2) AS y",
        "k, corr(a, a % 1000) IS NULL AS x, list(a ORDER BY a DESC) AS y",
    ]
    .map(|select| {
        format!("SELECT count(*), sum(hash(k, x::VARCHAR, y::VARCHAR)) FROM (SELECT {select} FROM t GROUP BY k)")
    });
    let expected = queries.each_ref().map(|query| one(c, query));
    for megabytes in [2, 4, 8, 16, 64] {
        run(c, &format!("SET memory_limit = '{megabytes}MB'"));
        for threads in [1, 4, 16] {
            run(c, &format!("SET threads = {threads}"));
            for (query, expected) in queries.iter().zip(&expected) {
                let at = format!("{megabytes} MB, {threads} threads: {query}");
                match c.query(query) {
                    Ok(result) => {
                        let got = [0, 1].map(|column| result.value(column, 0).try_to_string().unwrap());
                        assert_eq!(&got[..], &expected[..], "{at}");
                    }
                    Err(error) => {
                        let error = error.to_string();
                        assert!(matches!((megabytes, threads), (2, 4 | 16) | (4, 16)), "{at}: {error}");
                        assert!(error.contains("Reducing the number of threads"), "{at}: {error}");
                    }
                }
            }
        }
    }
}

/// Threads that each take a part of the rows give what one thread gives, to the last bit: with states in memory and in
/// files, with one group, few and many, and for values that are equal but not the same.
#[test]
fn threads_give_what_one_thread_gives() {
    let mut spilling = Spilling::new("threads");
    let c = &mut spilling.connection;
    run(
        c,
        "CREATE TABLE t AS SELECT i, i % 7 AS few, i * 7919 % 100000 AS many, i * 31 % 1000 AS n, \
         CASE WHEN i % 11 = 0 THEN NULL WHEN i % 5 = 0 THEN -0.0 WHEN i % 3 = 0 THEN 0.0 \
              WHEN i % 1009 = 0 THEN 'nan'::DOUBLE ELSE (i * 7919 % 101 - 50) / 8.0 END AS d, \
         CASE WHEN i % 13 = 0 THEN NULL ELSE 'text ' || i * 7919 % 997 END AS s, \
         to_days((i % 40)::INTEGER) + to_months((i % 3)::INTEGER) AS span \
         FROM range(150000) r(i)",
    );
    let aggregates = [
        "median(d), quantile_disc(d, 0.4), quantile_cont(d, [0.1, 0.5, 0.9])",
        "median(n), quantile_disc(s, [0.2, 0.8]), mad(d), quantile_disc(d::FLOAT, 0.45)",
        "median(DATE '2000-01-01' + n::INTEGER), quantile_cont(n::DECIMAL(18, 3), 0.3), count(*)",
        "bit_and(n), bit_or(n), bit_xor(i), bool_and(n < 990), bool_or(n > 990), approx_count_distinct(i)",
        "median(n) FILTER (n % 2 = 0), sum(n), min(s), max(i)",
        // on one thread as before: of equal spans the first is taken
        "median(span), quantile_disc(span, 0.5)",
    ];
    for by in ["few", "many", ""] {
        for aggregates in aggregates {
            let query = match by {
                "" => format!("SELECT hash(x::VARCHAR) FROM (SELECT {{'r': ROW({aggregates})}} AS x FROM t)"),
                _ => format!(
                    "SELECT count(*), sum(hash(g, x::VARCHAR)) FROM \
                     (SELECT {by} AS g, {{'r': ROW({aggregates})}} AS x FROM t GROUP BY {by})"
                ),
            };
            run(c, "RESET memory_limit");
            run(c, "SET threads = 1");
            let expected = one(c, &query);
            for (limit, threads) in [("", 2), ("", 4), ("", 16), ("24MB", 2), ("24MB", 4), ("48MB", 16)] {
                match limit {
                    "" => run(c, "RESET memory_limit"),
                    // one group is not written to files
                    _ if by.is_empty() => continue,
                    limit => run(c, &format!("SET memory_limit = '{limit}'")),
                }
                run(c, &format!("SET threads = {threads}"));
                assert_eq!(one(c, &query), expected, "{threads} threads, limit '{limit}': {query}");
            }
        }
    }
}

/// Threads with very different parts of the rows: most row groups give a few rows and the last ones give all of theirs,
/// so that some threads are done, with their states in memory, before others write theirs to files. No state may be
/// left out of the partitions that are read back. (The keys have a small range, as threads are used only then.)
#[test]
fn threads_with_uneven_input_lose_no_states() {
    let mut spilling = Spilling::new("uneven");
    let c = &mut spilling.connection;
    run(
        c,
        "CREATE TABLE t AS SELECT i, i * 7919 % 1000 AS k, i % 1000 = 0 OR i > 1100000 AS wanted FROM range(1300000) r(i)",
    );
    let query = "SELECT count(*), sum(n), sum(hash(k, n, m, q)) FROM (SELECT k, count(*) AS n, median(i) AS m, \
                 quantile_disc(i, 0.3) AS q FROM t WHERE wanted GROUP BY k)";
    run(c, "SET threads = 1");
    let expected = one(c, query);
    for megabytes in [8, 10, 12, 16, 24] {
        run(c, &format!("SET memory_limit = '{megabytes}MB'"));
        for threads in [2, 4, 8] {
            run(c, &format!("SET threads = {threads}"));
            for _ in 0..3 {
                assert_eq!(one(c, query), expected, "{megabytes} MB, {threads} threads");
            }
        }
    }
}
