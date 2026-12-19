//! The frames of windows answered from an index over the rows give what going through the rows of each frame gives
//! (`SET debug_window_mode = 'separate'`).

use pintaildb::{Connection, Database};

const ROWS: usize = 700;

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap())
        .collect()
}

fn connection() -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, hash(i) % 3 AS p, (hash(i + 1) % 40)::INTEGER AS o,
                CASE WHEN hash(i + 2) % 9 > 0 THEN (hash(i + 3) % 50)::BIGINT - 25 END AS n,
                CASE WHEN hash(i + 4) % 9 > 0 THEN (hash(i + 5) % 64)::DOUBLE / 4 - 8 END AS d,
                ((hash(i + 6) % 1000) / 10)::DECIMAL(9, 2) AS m, (hash(i + 7) % 90)::HUGEINT AS h,
                'a long enough string ' || hash(i + 8) % 60 AS s, DATE '2020-01-01' + (hash(i + 9) % 99)::INTEGER AS dt,
                hash(i + 10) % 4 > 0 AS f, (hash(i + 11) % 12)::INTEGER AS w, [n, o] AS l
             FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    connection
}

const FRAMES: &[&str] = &[
    "ROWS BETWEEN 40 PRECEDING AND 3 FOLLOWING",
    "ROWS BETWEEN w PRECEDING AND o FOLLOWING",
    "ROWS BETWEEN 5 FOLLOWING AND 90 FOLLOWING",
    "ROWS BETWEEN UNBOUNDED PRECEDING AND w PRECEDING",
    "ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
    "RANGE BETWEEN 4 PRECEDING AND 2 FOLLOWING",
    "GROUPS BETWEEN 3 PRECEDING AND 1 FOLLOWING",
    "ROWS BETWEEN 40 PRECEDING AND 30 FOLLOWING EXCLUDE CURRENT ROW",
    "ROWS BETWEEN 40 PRECEDING AND 30 FOLLOWING EXCLUDE GROUP",
    "ROWS BETWEEN 40 PRECEDING AND 30 FOLLOWING EXCLUDE TIES",
];

/// Both ways of computing `functions`, over every frame, with and without partitions.
fn check(functions: &[&str]) {
    let mut connection = connection();
    for function in functions {
        // the ranks take no EXCLUDE
        let ranks = function.contains("(ORDER BY") || function.starts_with("ntile");
        for frame in FRAMES.iter().filter(|frame| !(ranks && frame.contains("EXCLUDE"))) {
            for partition in ["", "PARTITION BY p "] {
                // a RANGE needs one order; the ties of the others are broken, for rows in the same order both ways
                let order = if frame.contains("RANGE") || frame.contains("GROUP") || frame.contains("TIES") {
                    "o"
                } else {
                    "o, i"
                };
                let sql = format!("SELECT {function} OVER ({partition}ORDER BY {order} {frame}) FROM t ORDER BY i");
                connection.query("SET debug_window_mode = 'window'").unwrap();
                let indexed = rows(&mut connection, &sql);
                connection.query("SET debug_window_mode = 'separate'").unwrap();
                let naive = rows(&mut connection, &sql);
                assert_eq!(indexed.len(), ROWS);
                assert_eq!(indexed, naive, "{sql}");
            }
        }
    }
}

#[test]
fn counts_and_sums() {
    // the numbers of `d` are sums of quarters, which are exact in any order
    check(&[
        "count(*)",
        "count(n)",
        "count(n) FILTER (f)",
        "sum(n)",
        "sum(o) FILTER (f)",
        "avg(n)",
        "sum(m)",
        "avg(m)",
        "sum(h)",
        "sum(d)",
        "avg(d) FILTER (f)",
    ]);
}

#[test]
fn extremes_and_places() {
    check(&[
        "min(n)",
        "max(d) FILTER (f)",
        "min(s)",
        "max(dt)",
        "max(l)",
        "min(DISTINCT n)",
        "first(n)",
        "last(s)",
        "any_value(n)",
        "first(s ORDER BY d, i)",
        "first_value(n)",
        "last_value(s IGNORE NULLS)",
        "last_value(n IGNORE NULLS)",
        "nth_value(n, 3)",
        "nth_value(s, w IGNORE NULLS)",
        "nth_value(n, 4 ORDER BY m DESC, i)",
        "last_value(l ORDER BY s, i)",
    ]);
}

#[test]
fn distinct_values() {
    check(&[
        "count(DISTINCT n)",
        "count(DISTINCT s) FILTER (f)",
        "sum(DISTINCT n)",
        "avg(DISTINCT o)",
        "sum(DISTINCT m)",
    ]);
}

#[test]
fn quantiles() {
    check(&[
        "median(n)",
        "median(d) FILTER (f)",
        "median(s)",
        "median(dt)",
        "median(m)",
        "quantile_cont(d, 0.3)",
        "quantile_cont(n, [0.1, 0.5, 0.95])",
        "quantile_disc(s, 0.7)",
        "quantile_disc(n, -0.2)",
        "quantile_disc(m, [0.25, 0.75])",
        "mad(n)",
        "mad(d) FILTER (f)",
    ]);
}

#[test]
fn ranks_by_their_own_order() {
    check(&[
        "rank(ORDER BY n)",
        "row_number(ORDER BY d DESC, i)",
        "percent_rank(ORDER BY s)",
        "cume_dist(ORDER BY n DESC)",
        "ntile(4 ORDER BY m)",
    ]);
}

/// They round, and the segment tree puts them together in another order than the rows have, as the C++ baseline does.
#[test]
fn variances_are_near_those_of_the_rows() {
    let mut connection = connection();
    for function in ["var_pop", "stddev_samp", "sem"] {
        let sql = |mode: &str| {
            (
                format!("SET debug_window_mode = '{mode}'"),
                format!("SELECT {function}(d) OVER (ORDER BY i ROWS BETWEEN 60 PRECEDING AND CURRENT ROW) FROM t"),
            )
        };
        let mut results = ["window", "separate"].map(|mode| {
            let (set, query) = sql(mode);
            connection.query(&set).unwrap();
            rows(&mut connection, &query)
        });
        let naive = results[1].split_off(0);
        for (indexed, naive) in results[0].iter().zip(&naive) {
            match (indexed.parse::<f64>(), naive.parse::<f64>()) {
                (Ok(a), Ok(b)) => assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{function}: {a} {b}"),
                _ => assert_eq!(indexed, naive),
            }
        }
    }
}

#[test]
fn sums_that_overflow_fail() {
    let mut connection = connection();
    let error = connection
        .query(
            "SELECT sum(CASE WHEN i IN (5, 6) THEN 170141183460469231731687303715884105727::HUGEINT ELSE 0 END)
                OVER (ORDER BY i ROWS BETWEEN 100 PRECEDING AND CURRENT ROW) FROM t",
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("Overflow in HUGEINT addition"), "{error}");
}

/// Which partitions a thread gets depends on how many threads there are; how sums round must not.
#[test]
fn rounding_does_not_depend_on_the_threads() {
    let mut connection = connection();
    let sql = "SELECT sum(d / 7) OVER (PARTITION BY w ORDER BY i ROWS BETWEEN 30 PRECEDING AND 1 FOLLOWING) FROM t
        ORDER BY i";
    let results = [1, 2, 8].map(|threads| {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        rows(&mut connection, sql)
    });
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0], results[2]);
}

/// A partition with more rows than a thread's share is evaluated in ranges, by all threads.
#[test]
fn threads_share_a_partition() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, (hash(i) % 10)::INTEGER // 9 AS p, (hash(i + 1) % 9000)::INTEGER AS o,
                CASE WHEN hash(i + 2) % 9 > 0 THEN (hash(i + 3) % 5000)::BIGINT END AS n,
                (hash(i + 5) % 1000003)::DOUBLE / 7 AS d, 's' || hash(i + 8) % 600 AS s, hash(i + 10) % 4 > 0 AS f,
                (hash(i + 11) % 12)::INTEGER AS w
             FROM range(40000) r(i)",
        )
        .unwrap();
    let functions = [
        "count(n) FILTER (f)",
        "sum(d)",
        "sum(n)",
        "sum(n::HUGEINT)",
        "stddev_samp(d)",
        "min(n)",
        "max(s)",
        "median(n)",
        "quantile_cont(d, [0.1, 0.9])",
        "quantile_disc(s, 0.3)",
        "mad(n)",
        "count(DISTINCT n)",
        "first_value(s)",
        "nth_value(n, 3 IGNORE NULLS)",
        "last_value(n ORDER BY d, i)",
        "lag(n, w)",
        "lead(s)",
        "ntile(7)",
        "mode(n)",
        "list(n)",
        "row_number()",
        "dense_rank()",
    ];
    let frames = [
        "ORDER BY i ROWS BETWEEN 20 PRECEDING AND w FOLLOWING",
        "PARTITION BY p ORDER BY o, i ROWS BETWEEN 20 PRECEDING AND w FOLLOWING",
        "PARTITION BY p ORDER BY o RANGE BETWEEN 2 PRECEDING AND 1 FOLLOWING",
        "ORDER BY o GROUPS BETWEEN 2 PRECEDING AND 1 FOLLOWING",
    ];
    let functions = functions.iter().chain(&["rank(ORDER BY n)"]);
    for (at, function) in functions.enumerate() {
        // the frames of RANGE and GROUPS are the same for every function
        for frame in &frames[..if at < 2 { 4 } else { 2 }] {
            let sql = format!("SELECT bit_xor(hash(i, x)) FROM (SELECT i, {function} OVER ({frame}) AS x FROM t)");
            let [one, many] = [1, 8].map(|threads| {
                connection.query(&format!("SET threads = {threads}")).unwrap();
                rows(&mut connection, &sql)
            });
            assert_eq!(one, many, "{function} OVER ({frame})");
        }
    }
}

/// Rows that arrive in the order of their window are not sorted: they give what the same rows give in any other order.
#[test]
fn rows_in_order_give_the_results_of_sorted_ones() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        // in order; from the last to the first; with equal rows; with one out of its place; with a NULL at the end
        for (name, order) in [
            ("rises", "i"),
            ("falls", "-i"),
            ("ties", "i // 3"),
            ("late", "CASE WHEN i = 19000 THEN -1 ELSE i END"),
            ("nulls", "CASE WHEN i < 19999 THEN i END"),
            ("dates", "DATE '2000-01-01' + i::INTEGER"),
            ("doubles", "i / 2"),
        ] {
            connection
                .query(&format!(
                    "CREATE OR REPLACE TABLE {name} AS
                        SELECT i, {order} AS o, (hash(i) % 1000)::INTEGER AS n, i // 500 AS p FROM range(20000) r(i)"
                ))
                .unwrap();
            for (function, frame) in [
                ("count(n)", "ROWS BETWEEN 20 PRECEDING AND 3 FOLLOWING"),
                ("first_value(n)", "ROWS BETWEEN 20 PRECEDING AND 3 FOLLOWING"),
                ("sum(n)", "GROUPS BETWEEN 2 PRECEDING AND 1 FOLLOWING"),
                ("row_number()", ""),
                ("rank()", ""),
                ("dense_rank()", ""),
                ("cume_dist()", ""),
            ] {
                for partition in ["", "PARTITION BY p "] {
                    let nulls_first: &[&str] = if name == "nulls" { &[" NULLS FIRST"] } else { &[] };
                    for direction in ["", " DESC"].iter().chain(nulls_first) {
                        let sql = |table: &str, order: &str| {
                            format!(
                                "SELECT bit_xor(hash(i, x)) FROM (SELECT i, {function} OVER
                                    ({partition}ORDER BY {order}{direction}, i {frame}) AS x FROM {table})"
                            )
                        };
                        // with `i` after it the keys are made; without it, rows in order need none
                        let expected = rows(&mut connection, &sql(name, "o"));
                        let shuffled = format!("(FROM {name} ORDER BY hash(i))");
                        assert_eq!(
                            expected,
                            rows(&mut connection, &sql(&shuffled, "o")),
                            "{name} {function}"
                        );
                        if name != "ties" {
                            let alone = sql(name, "o").replace(", i ", " ");
                            assert_eq!(expected, rows(&mut connection, &alone), "{name}: {alone}");
                        }
                    }
                }
            }
        }
    }
}

/// Groups of peers and partitions that go on from one thread's rows to the next ones' are counted once.
#[test]
fn dense_ranks_go_on_between_threads() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.query("SET threads = 8").unwrap();
    // groups of a few rows, one of most of them, one of all, and a partition that ends within a thread's rows
    for (order, partition) in [
        ("i // 7", "0"),
        ("greatest(i, 90000)", "0"),
        ("0", "0"),
        ("i // 40000", "0"),
        ("i // 7", "CASE WHEN i < 3000 THEN 0 ELSE 1 END"),
    ] {
        // by its definition: one more than the groups before its own
        let sql = format!(
            "WITH t AS (SELECT i, {order} AS o, {partition} AS p FROM range(100000) r(i)),
                groups AS (SELECT p, o, row_number() OVER (PARTITION BY p ORDER BY o) AS rank FROM t GROUP BY p, o),
                ranked AS (SELECT p, o, dense_rank() OVER (PARTITION BY p ORDER BY o) AS rank FROM t)
             SELECT count(*) FROM ranked JOIN groups USING (p, o) WHERE ranked.rank = groups.rank"
        );
        assert_eq!(rows(&mut connection, &sql), ["100000"], "{order} {partition}");
    }
}

/// `dense_rank` goes by the order of its window alone.
#[test]
fn dense_rank_takes_no_order_of_its_own() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for over in [
        "(ORDER BY i)",
        "(ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE TIES)",
        "()",
    ] {
        let sql = format!("SELECT dense_rank(ORDER BY -i) OVER {over} FROM range(3) t(i)");
        let error = connection.query(&sql).map(|_| ()).unwrap_err().to_string();
        assert!(
            error.contains("ORDER BY is not supported for the window function"),
            "{error}"
        );
    }
    assert_eq!(
        rows(
            &mut connection,
            "SELECT max(x) FROM (SELECT rank(ORDER BY -i) OVER () x FROM range(3) t(i))"
        ),
        ["3"]
    );
}

/// An offset that is the same for each row gives the frames of a column with that value.
#[test]
fn constant_offsets_are_those_of_a_column() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, hash(i) AS o, i % 3 AS p, (hash(i + 3) % 100)::BIGINT AS n,
                CASE WHEN i >= 0 THEN 7 END AS seven FROM range(60000) r(i)",
        )
        .unwrap();
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for function in ["first_value(n)", "count(n)", "sum(n)"] {
            for partition in ["", "PARTITION BY p"] {
                for unit in ["ROWS", "GROUPS"] {
                    let mut of = |offset: &str| {
                        let over =
                            format!("{partition} ORDER BY o {unit} BETWEEN {offset} PRECEDING AND {offset} FOLLOWING");
                        let sql =
                            format!("SELECT bit_xor(hash(i, x)) FROM (SELECT i, {function} OVER ({over}) x FROM t)");
                        rows(&mut connection, &sql)
                    };
                    assert_eq!(of("7"), of("seven"), "{function} {partition} {unit} {threads}");
                }
            }
        }
    }
    for (offset, problem) in [("NULL", "cannot be NULL"), ("-1", "cannot be negative")] {
        let sql = format!("SELECT count(*) OVER (ORDER BY i ROWS {offset} PRECEDING) FROM t");
        let error = connection.query(&sql).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains(problem), "{error}");
    }
}

/// Rows that come in the opposite order of their window leave from the last to the first, each with its own columns.
#[test]
fn rows_leave_in_the_opposite_order() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, 'row ' || i AS s, CASE WHEN i % 5 > 0 THEN i END AS m FROM range(50000) r(i)",
        )
        .unwrap();
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        // as a table has them, and in chunks of uneven sizes
        for (from, count) in [("t", 50_000), ("t WHERE hash(i) % 3 > 0", 0), ("t WHERE i = 7", 1)] {
            let sql = format!(
                "SELECT i, s, m, row_number() OVER (ORDER BY i DESC) AS down, row_number() OVER (ORDER BY i) AS up,
                    lag(s) OVER (ORDER BY i DESC) AS before FROM {from}"
            );
            let left = rows(
                &mut connection,
                &format!(
                    "SELECT i + 0 * down FROM (SELECT i, row_number() OVER (ORDER BY i DESC) AS down FROM {from}) LIMIT 5"
                ),
            );
            assert!(
                left.is_sorted_by(|a, b| a.parse::<u32>().unwrap() > b.parse().unwrap()),
                "{left:?}"
            );
            let check = format!(
                "SELECT count(*) || ' ' || count(*) FILTER (
                    s = 'row ' || i AND m IS NOT DISTINCT FROM CASE WHEN i % 5 > 0 THEN i END
                    AND up + down = (SELECT count(*) + 1 FROM {from})
                    AND up = (c.rank) AND before IS NOT DISTINCT FROM c.next)
                 FROM ({sql}) JOIN (SELECT i, count(*) OVER (ORDER BY i, s) AS rank,
                    lead(s) OVER (ORDER BY i, s) AS next FROM (FROM {from} ORDER BY hash(i))) c USING (i)"
            );
            let result = rows(&mut connection, &check).remove(0);
            let (all, right) = result.split_once(' ').unwrap();
            assert_eq!(all, right, "{from} {threads}");
            assert!(count == 0 || all == count.to_string(), "{from} {threads}: {all}");
        }
    }
}

/// The rows of partitions and orders of all kinds have the numbers that sorting them here gives.
#[test]
fn row_numbers_are_those_of_the_sorted_rows() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    const COUNT: i64 = 30_000;
    // by name, in SQL and here: few values, many, some NULL, negative ones, those at both ends of a BIGINT, and one value
    type Column = (&'static str, &'static str, fn(i64) -> Option<i64>);
    let columns: [Column; 6] = [
        ("few", "i * 7919 % 10", |i| Some(i * 7919 % 10)),
        ("many", "i * 7919 % 20011", |i| Some(i * 7919 % 20_011)),
        ("nulls", "CASE WHEN i % 7 > 0 THEN i * 31 % 1000 - 500 END", |i| {
            (i % 7 > 0).then_some(i * 31 % 1000 - 500)
        }),
        (
            "ends",
            "CASE i % 3 WHEN 0 THEN -9223372036854775808 WHEN 1 THEN 9223372036854775807 ELSE i END",
            |i| Some([i64::MIN, i64::MAX, i][(i % 3) as usize]),
        ),
        ("one", "5", |_| Some(5)),
        ("none", "NULL", |_| None),
    ];
    let list: Vec<String> = (columns.iter())
        .map(|(name, sql, _)| format!("({sql})::BIGINT AS \"{name}\""))
        .collect();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, {} FROM range({COUNT}) r(i)",
            list.join(", ")
        ))
        .unwrap();
    let directions = [(false, true), (false, false), (true, true), (true, false)];
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for (at, partitions) in [&[][..], &[0], &[1], &[2], &[3], &[5], &[0, 2], &[3, 1], &[4, 0]]
            .iter()
            .enumerate()
        {
            for (order, (_, _, value)) in columns.iter().enumerate() {
                let (descending, nulls_first) = directions[(at + order) % 4];
                let mut sorted: Vec<i64> = (0..COUNT).collect();
                let partition = |i: i64| -> Vec<Option<i64>> { partitions.iter().map(|&p| columns[p].2(i)).collect() };
                sorted.sort_by_cached_key(|&i| {
                    let value = value(i).map(|value| if descending { !value } else { value });
                    (partition(i), value.is_some() == nulls_first, value, i)
                });
                let mut expected = vec![0; COUNT as usize];
                let (mut number, mut before) = (0, None);
                for &i in &sorted {
                    let own = Some(partition(i));
                    number = if own == before { number + 1 } else { 1 };
                    before = own;
                    expected[i as usize] = number;
                }
                let names: Vec<String> = partitions.iter().map(|&p| format!("\"{}\"", columns[p].0)).collect();
                let by = if names.is_empty() {
                    String::new()
                } else {
                    format!("PARTITION BY {}", names.join(", "))
                };
                let sql = format!(
                    "SELECT x FROM (SELECT i, row_number() OVER ({by} ORDER BY \"{}\" {} NULLS {}) AS x FROM t) ORDER BY i",
                    columns[order].0,
                    if descending { "DESC" } else { "ASC" },
                    if nulls_first { "FIRST" } else { "LAST" },
                );
                let found: Vec<i64> = rows(&mut connection, &sql).iter().map(|x| x.parse().unwrap()).collect();
                assert!(found == expected, "{threads} threads: {sql}");
            }
        }
    }
}

/// Keys of different lengths, also where one is the start of another one, order as their values do.
#[test]
fn keys_of_different_lengths_partition_and_order() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for (name, value) in [
        ("texts", "'customer ' || (i * 7919 % 1500)"),
        ("starts", "repeat('a', (i % 9)::BIGINT)"),
        (
            "zeros",
            "unhex(repeat('00', (i % 5)::BIGINT) || CASE WHEN i % 3 = 0 THEN '01' ELSE '' END)",
        ),
        ("lists", "[x % 3 FOR x IN range(i % 4)]"),
        (
            "nulls",
            "CASE WHEN i % 4 > 0 THEN chr((65 + i % 26)::INTEGER) ELSE NULL END",
        ),
        ("long", "repeat('b', (i % 90)::BIGINT) || i % 11"),
        ("doubles", "(i % 700 - 350) / 4"),
        ("huge", "(i % 5)::HUGEINT * 100000000000000000000000000000000000"),
    ] {
        connection
            .query(&format!(
                "CREATE TABLE {name} AS SELECT i, {value} AS v FROM range(30000) r(i)"
            ))
            .unwrap();
        // the place of each value among the different ones, by the comparisons of a join rather than by sort keys
        connection
            .query(&format!(
                "CREATE TABLE {name}_places AS WITH d AS (SELECT DISTINCT v FROM {name})
                    SELECT a.v, (SELECT count(*) FROM d b WHERE b.v < a.v OR (a.v IS NULL AND b.v IS NOT NULL)) + 1 AS place
                    FROM d a"
            ))
            .unwrap();
        for threads in [1, 8] {
            connection.query(&format!("SET threads = {threads}")).unwrap();
            let right = format!(
                "SELECT count(*) FROM (SELECT i, v, dense_rank() OVER (ORDER BY v NULLS LAST) AS place FROM {name}) w
                    JOIN {name}_places p ON w.v IS NOT DISTINCT FROM p.v WHERE w.place = p.place"
            );
            assert_eq!(rows(&mut connection, &right), ["30000"], "{name}, {threads} threads");
            // in a partition, rows are numbered as they follow each other by `i`
            let numbered = format!(
                "SELECT count(*), count(DISTINCT (place, x)), max(x - before) FROM (
                    SELECT i, p.place, x, coalesce(lag(x) OVER (PARTITION BY p.place ORDER BY i), 0) AS before
                    FROM (SELECT i, v, row_number() OVER (PARTITION BY v ORDER BY i) AS x FROM {name}) w
                    JOIN {name}_places p ON w.v IS NOT DISTINCT FROM p.v)"
            );
            assert_eq!(
                rows(
                    &mut connection,
                    &format!("SELECT concat_ws(' ', *COLUMNS(*)) FROM ({numbered})")
                ),
                ["30000 30000 1"],
                "{name}, {threads} threads"
            );
        }
    }
}

/// Texts partition and order rows as their bytes do, also where one is the start of another one or has a 0 byte.
#[test]
fn texts_partition_and_order_by_their_bytes() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    const COUNT: i64 = 20_000;
    type Column = (&'static str, &'static str, fn(i64) -> Option<String>);
    let columns: [Column; 5] = [
        ("number", "'customer ' || (i * 7919 % 1300)", |i| {
            Some(format!("customer {}", i * 7919 % 1300))
        }),
        (
            "nulls",
            "CASE WHEN i % 6 > 0 THEN repeat('ab', (i % 5)::BIGINT) || 'é' || i % 3 END",
            |i| (i % 6 > 0).then(|| format!("{}é{}", "ab".repeat((i % 5) as usize), i % 3)),
        ),
        (
            "zeros",
            "repeat(chr(0), (i % 4)::BIGINT) || CASE WHEN i % 3 = 0 THEN chr(1) ELSE '' END",
            |i| Some("\0".repeat((i % 4) as usize) + if i % 3 == 0 { "\u{1}" } else { "" }),
        ),
        // too many places, and too many bytes: these have places among each other
        ("wide", "repeat(chr((97 + i % 20)::INTEGER), 20) || i % 50", |i| {
            Some(char::from(97 + (i % 20) as u8).to_string().repeat(20) + &(i % 50).to_string())
        }),
        ("long", "repeat('x', 70) || i % 90", |i| {
            Some("x".repeat(70) + &(i % 90).to_string())
        }),
    ];
    let list: Vec<String> = columns
        .iter()
        .map(|(name, sql, _)| format!("{sql} AS \"{name}\""))
        .collect();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, {} FROM range({COUNT}) r(i)",
            list.join(", ")
        ))
        .unwrap();
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for (at, (partition, _, part_of)) in columns.iter().enumerate() {
            for (order, (name, _, value_of)) in columns.iter().enumerate() {
                let (descending, nulls_first) = ((at + order) % 2 == 0, (at + order) % 4 < 2);
                let mut sorted: Vec<(Option<String>, Option<String>, i64)> =
                    (0..COUNT).map(|i| (part_of(i), value_of(i), i)).collect();
                sorted.sort_by(|a, b| {
                    let partitions = (a.0.is_none(), &a.0).cmp(&(b.0.is_none(), &b.0));
                    let nulls = (a.1.is_some() == nulls_first).cmp(&(b.1.is_some() == nulls_first));
                    let values = if descending { b.1.cmp(&a.1) } else { a.1.cmp(&b.1) };
                    partitions.then(nulls).then(values).then(a.2.cmp(&b.2))
                });
                let mut expected = vec![0; COUNT as usize];
                let mut number = 0;
                for (place, row) in sorted.iter().enumerate() {
                    let same = place > 0 && sorted[place - 1].0 == row.0;
                    number = if same { number + 1 } else { 1 };
                    expected[row.2 as usize] = number;
                }
                let sql = format!(
                    "SELECT x FROM (SELECT i, row_number() OVER (PARTITION BY \"{partition}\" ORDER BY \"{name}\" {} \
                     NULLS {}) AS x FROM t) ORDER BY i",
                    if descending { "DESC" } else { "ASC" },
                    if nulls_first { "FIRST" } else { "LAST" },
                );
                let found: Vec<i64> = rows(&mut connection, &sql).iter().map(|x| x.parse().unwrap()).collect();
                assert!(found == expected, "{threads} threads: {sql}");
            }
        }
    }
}

/// Totals over all rows so far, or all so far of a partition, are those of adding the rows up here one after another.
#[test]
fn running_totals_go_on_between_threads() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    const COUNT: i64 = 100_000;
    // NULLs at the start and among the others, and values that rise or fall for long
    let value = |i: i64| (i > 40 && i % 11 > 0).then_some((i * 7919 % 100_003 - 50_000) * (i / 1000 - 50));
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i > 40 AND i % 11 > 0
                THEN (i * 7919 % 100003 - 50000) * (i // 1000 - 50) END AS n, i // 30000 AS p FROM range({COUNT}) r(i)"
        ))
        .unwrap();
    for threads in [1, 8] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for (partition, rows_of) in [("", COUNT), ("PARTITION BY p", 30_000)] {
            for filtered in [false, true] {
                let (mut sum, mut least, mut greatest, mut count) = (0i128, i64::MAX, i64::MIN, 0);
                let mut expected = Vec::new();
                for i in 0..COUNT {
                    if i % rows_of == 0 {
                        (sum, least, greatest, count) = (0, i64::MAX, i64::MIN, 0);
                    }
                    if let Some(value) = value(i).filter(|_| !filtered || i % 4 == 1) {
                        (sum, least, greatest) = (sum + i128::from(value), least.min(value), greatest.max(value));
                        count += 1;
                    }
                    expected.push(match count {
                        0 => "- - - -".to_string(),
                        _ => format!("{sum} {sum} {least} {greatest}"),
                    });
                }
                let filter = if filtered { "FILTER (i % 4 = 1)" } else { "" };
                let of = |function: &str| format!("coalesce(({function} {filter} OVER w)::VARCHAR, '-')");
                let sql = format!(
                    "SELECT x FROM (SELECT i, concat_ws(' ', {}, {}, {}, {}) AS x FROM t
                        WINDOW w AS ({partition} ORDER BY i)) ORDER BY i",
                    of("sum(n)"),
                    of("sum(n::DECIMAL(18, 0))"),
                    of("min(n)"),
                    of("max(n)"),
                );
                let found = rows(&mut connection, &sql);
                let wrong = found.iter().zip(&expected).position(|(a, b)| a != b);
                assert_eq!(wrong, None, "{threads} threads {partition} {filter}");
                assert_eq!(found.len(), expected.len());
            }
        }
    }
}

/// The distinct values of frames of any kind, of types whose equal values aren't all the same bytes too, are those
/// found by going through each frame.
#[test]
fn distinct_values_of_frames_of_all_kinds() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, i // 700 AS p, i * 7919 % 13 AS back,
                CASE WHEN i % 11 > 0 THEN (i * 7919 % 61 - 30)::INTEGER END AS n,
                CASE WHEN i % 7 > 0 THEN (i * 31 % 97 - 40)::DOUBLE END AS d,
                CASE i % 5 WHEN 0 THEN 'nan'::DOUBLE WHEN 1 THEN -0.0::DOUBLE WHEN 2 THEN 0.0::DOUBLE
                    WHEN 3 THEN i % 9 END AS odd,
                (i * 17 % 83)::HUGEINT * 100000000000000000000 AS h,
                CASE WHEN i % 3 > 0 THEN 'the text of number ' || (i * 13 % 50) END AS s,
                DATE '2020-01-01' + (i % 40)::INTEGER AS day, (i % 4 = 1) AS yes, [i % 6] AS list,
                (['12:00:00+01', '11:00:00+00', '11:30:00+00'])[1 + i % 3]::TIMETZ AS tz
             FROM range(2000) r(i)",
        )
        .unwrap();
    let functions = [
        "count(DISTINCT n)",
        "sum(DISTINCT n)",
        "avg(DISTINCT n)",
        "sum(DISTINCT n::DECIMAL(9, 2))",
        "sum(DISTINCT d)",
        "avg(DISTINCT d)",
        "round(stddev_samp(DISTINCT d), 6)",
        "count(DISTINCT odd)",
        "count(DISTINCT odd::FLOAT)",
        "sum(DISTINCT h)",
        "count(DISTINCT h)",
        "count(DISTINCT s)",
        "count(DISTINCT day)",
        "count(DISTINCT yes)",
        "count(DISTINCT list)",
        "count(DISTINCT tz)",
    ];
    let frames = [
        "ORDER BY i",
        "ORDER BY i // 9",
        "PARTITION BY p ORDER BY i",
        "ORDER BY i ROWS BETWEEN 50 PRECEDING AND 20 FOLLOWING",
        "PARTITION BY p ORDER BY i ROWS BETWEEN 90 PRECEDING AND 3 PRECEDING",
        "ORDER BY i ROWS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING",
        "ORDER BY i // 4 RANGE BETWEEN 3 PRECEDING AND 5 FOLLOWING",
        "PARTITION BY p ORDER BY i ROWS BETWEEN back * 20 PRECEDING AND back FOLLOWING",
        "ORDER BY i ROWS BETWEEN 60 PRECEDING AND back * 9 FOLLOWING EXCLUDE CURRENT ROW",
    ];
    for frame in frames {
        for filter in ["", "FILTER (i % 4 <> 2)"] {
            let columns: Vec<String> = (functions.iter())
                .map(|function| match function.strip_prefix("round(") {
                    Some(inner) => format!(
                        "round({} {filter} OVER w, 6)::VARCHAR",
                        inner.strip_suffix(", 6)").unwrap()
                    ),
                    None => format!("({function} {filter} OVER w)::VARCHAR"),
                })
                .collect();
            let sql = format!(
                "SELECT [{}]::VARCHAR FROM t WINDOW w AS ({frame}) ORDER BY i",
                columns.join(", ")
            );
            connection.query("SET debug_window_mode = 'separate'").unwrap();
            let expected = rows(&mut connection, &sql);
            connection.query("SET debug_window_mode = 'window'").unwrap();
            for threads in [1, 8] {
                connection.query(&format!("SET threads = {threads}")).unwrap();
                let found = rows(&mut connection, &sql);
                let wrong = found.iter().zip(&expected).find(|(found, expected)| found != expected);
                assert_eq!(wrong, None, "{threads} threads {frame} {filter}");
                assert_eq!(found.len(), 2000);
                assert!(found.iter().any(|row| row != &found[0]), "{frame}: {}", found[0]);
            }
        }
    }
}

/// Threads go on from each other: distinct values of many rows are those counted here one row after another.
#[test]
fn distinct_values_go_on_between_threads() {
    use std::collections::HashMap;
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    const COUNT: usize = 100_000;
    let value = |i: usize| (!i.is_multiple_of(11)).then_some((i * 7919 % 3001) as i64 - 1500);
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 11 > 0 THEN i * 7919 % 3001 - 1500 END AS n,
                i // 30000 AS p FROM range({COUNT}) r(i)"
        ))
        .unwrap();
    for (partition, part) in [("", COUNT), ("PARTITION BY p", 30_000)] {
        for (frame, before, after) in [
            ("", COUNT, 0),
            ("ROWS BETWEEN 2000 PRECEDING AND 500 FOLLOWING", 2000, 500),
            ("ROWS BETWEEN UNBOUNDED PRECEDING AND 70 FOLLOWING", COUNT, 70),
            ("ROWS BETWEEN 9 PRECEDING AND UNBOUNDED FOLLOWING", 9, COUNT),
        ] {
            let mut expected = Vec::new();
            for begin in (0..COUNT).step_by(part) {
                let end = (begin + part).min(COUNT);
                let (mut held, mut sum) = (HashMap::<i64, u32>::new(), 0);
                let (mut from, mut to) = (begin, begin);
                for i in begin..end {
                    while to < (i + after + 1).min(end) {
                        if let Some(value) = value(to) {
                            let times = held.entry(value).or_default();
                            *times += 1;
                            sum += if *times == 1 { value } else { 0 };
                        }
                        to += 1;
                    }
                    while from < i.saturating_sub(before).max(begin) {
                        if let Some(value) = value(from) {
                            let times = held.get_mut(&value).unwrap();
                            *times -= 1;
                            if *times == 0 {
                                held.remove(&value);
                                sum -= value;
                            }
                        }
                        from += 1;
                    }
                    let distinct = held.len();
                    expected.push(match distinct {
                        0 => "0 0 - -".to_string(),
                        _ => format!("{distinct} {distinct} {sum} {sum}"),
                    });
                }
            }
            for threads in [1, 8] {
                connection.query(&format!("SET threads = {threads}")).unwrap();
                let sql = format!(
                    "SELECT x FROM (SELECT i, concat_ws(' ', count(DISTINCT n) OVER w, count(DISTINCT n::VARCHAR) OVER w,
                        coalesce((sum(DISTINCT n) OVER w)::VARCHAR, '-'),
                        coalesce((sum(DISTINCT n::DOUBLE) OVER w)::BIGINT::VARCHAR, '-')) AS x
                        FROM t WINDOW w AS ({partition} ORDER BY i {frame})) ORDER BY i"
                );
                let found = rows(&mut connection, &sql);
                let wrong = found.iter().zip(&expected).position(|(a, b)| a != b);
                assert_eq!(wrong, None, "{threads} threads {partition} {frame}");
                assert_eq!(found.len(), COUNT);
            }
        }
    }
}

/// Those whose states are small, the mode, and lists, over every kind of frame and EXCLUDE.
#[test]
fn products_bits_modes_and_lists() {
    // the products are of powers of two, which are exact in any order
    check(&[
        "product(CASE n % 4 WHEN 0 THEN 2.0 WHEN 1 THEN 0.5 WHEN 2 THEN -1.0 END)",
        "bool_and(n > -20)",
        "bool_or(n > 20)",
        "bool_or(DISTINCT n > 20)",
        "bit_and(n)",
        "bit_or(n::HUGEINT)",
        "bit_xor(n::TINYINT)",
        "approx_count_distinct(n)",
        "mode(n)",
        "mode(n % 3)",
        "mode('text ' || (n % 5))",
        "mode([n % 4])",
        "arg_max(i, n)",
        "arg_min(n, i % 7)",
        "arg_min('row ' || i, 'key ' || (n % 9))",
        "arg_max_null(n, i % 5)",
        "arg_min_nulls_last(i, n)",
        "count(DISTINCT n)",
        "sum(DISTINCT n)",
        "sum(DISTINCT n) FILTER (i % 3 > 0)",
        "avg(DISTINCT n::DECIMAL(9, 2))",
        "mode(n) FILTER (i % 3 > 0)",
        "list(n)",
        "list('a longer text of row ' || i)",
        "list([n, i])",
        "list(n ORDER BY n DESC, i)",
        "list(DISTINCT n % 4 ORDER BY n % 4)",
        "list(i) FILTER (i % 3 > 0)",
        "string_agg('row ' || i)",
        "string_agg('r' || n, ' and ')",
        "string_agg(i::VARCHAR, '|' ORDER BY n, i DESC)",
    ]);
}

/// As above, of so many rows that threads share them, with frames that are narrow, for the sake of the other way.
#[test]
fn threads_share_frames_with_rows_excluded() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, i // 15000 AS p, i // 3 AS g, i * 7919 % 13 AS back,
                CASE WHEN i % 11 > 0 THEN i * 7919 % 9 END AS n FROM range(40000) r(i)",
        )
        .unwrap();
    let functions = [
        "mode(n)",
        "bit_xor(n)",
        "product(n % 2 + 1)",
        "arg_max(i, n)",
        "count(DISTINCT n)",
        "sum(DISTINCT n)",
        "list(n)",
        "string_agg(n::VARCHAR)",
    ];
    for frame in [
        "ORDER BY g, i ROWS BETWEEN 9 PRECEDING AND 5 FOLLOWING EXCLUDE CURRENT ROW",
        "ORDER BY g ROWS BETWEEN 9 PRECEDING AND 5 FOLLOWING EXCLUDE GROUP",
        "PARTITION BY p ORDER BY g ROWS BETWEEN 9 PRECEDING AND 5 FOLLOWING EXCLUDE TIES",
        "PARTITION BY p ORDER BY g ROWS BETWEEN back PRECEDING AND back FOLLOWING EXCLUDE TIES",
        "ORDER BY g ROWS BETWEEN 9 PRECEDING AND 5 FOLLOWING",
    ] {
        let columns: Vec<String> = functions.iter().map(|f| format!("({f} OVER w)::VARCHAR")).collect();
        let sql = format!(
            "SELECT [{}]::VARCHAR FROM t WINDOW w AS ({frame}) ORDER BY i",
            columns.join(", ")
        );
        connection.query("SET debug_window_mode = 'separate'").unwrap();
        let expected = rows(&mut connection, &sql);
        connection.query("SET debug_window_mode = 'window'").unwrap();
        for threads in [1, 8] {
            connection.query(&format!("SET threads = {threads}")).unwrap();
            let found = rows(&mut connection, &sql);
            let wrong = found.iter().zip(&expected).find(|(found, expected)| found != expected);
            assert_eq!(wrong, None, "{threads} threads {frame}");
            assert_eq!(found.len(), 40_000);
        }
    }
}

/// `list` keeps a NULL among the distinct values of a frame, as it does without a frame; a count doesn't.
#[test]
fn distinct_lists_keep_null() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for mode in ["window", "separate"] {
        connection.query(&format!("SET debug_window_mode = '{mode}'")).unwrap();
        let found = rows(
            &mut connection,
            "SELECT [(list(DISTINCT x ORDER BY x) OVER w)::VARCHAR, (list(DISTINCT x) OVER w)::VARCHAR,
                (count(DISTINCT x) OVER w)::VARCHAR, (sum(DISTINCT x) OVER w)::VARCHAR]::VARCHAR
             FROM (VALUES (1, NULL), (2, 2), (3, 2), (4, NULL), (5, 1)) v(i, x)
             WINDOW w AS (ORDER BY i ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) ORDER BY i",
        );
        assert_eq!(
            found,
            [
                "['[NULL]', '[NULL]', 0, NULL]",
                "['[2, NULL]', '[NULL, 2]', 1, 2]",
                "['[2, NULL]', '[NULL, 2]', 1, 2]",
                "['[2, NULL]', '[2, NULL]', 1, 2]",
                "['[1, 2, NULL]', '[2, NULL, 1]', 2, 3]",
            ],
            "{mode}"
        );
    }
}
