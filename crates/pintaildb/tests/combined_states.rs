//! `combine_aggr` adds the states of counts, sums, averages and deviations up as numbers: what it makes of the states
//! of parts of the rows must be what the aggregate makes of all of them, also for parts without rows, groups whose
//! values are all NULL, states that count more than once, and states read through a join.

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

const AGGREGATES: &[&str] = &[
    "count(i32)",
    "count(*)",
    "sum(i16)",
    "sum(i32)",
    "sum(price)",
    "sum(d)",
    "avg(i16)",
    "avg(i32)",
    "avg(price)",
    "avg(d)",
    "stddev_samp(d)",
    "stddev_pop(d)",
    "var_samp(d)",
    "var_pop(d)",
    "sem(d)",
];

fn fill(connection: &mut Connection) {
    // group 7 has only NULLs; the doubles are sums of halves and quarters, which add up without rounding
    rows(
        connection,
        "CREATE TABLE t AS SELECT i, i % 11 AS g, i % 37 AS part, \
           CASE WHEN i % 11 = 7 OR i % 5 = 0 THEN NULL ELSE (i % 300 - 150)::SMALLINT END AS i16, \
           CASE WHEN i % 11 = 7 OR i % 6 = 0 THEN NULL ELSE (i * 31 % 100000 - 50000)::INTEGER END AS i32, \
           CASE WHEN i % 11 = 7 OR i % 7 = 0 THEN NULL ELSE ((i * 17 % 9000) / 100)::DECIMAL(9, 2) END AS price, \
           CASE WHEN i % 11 = 7 OR i % 8 = 0 THEN NULL ELSE (i % 64)::DOUBLE / 4 END AS d \
         FROM range(20000) r(i)",
    );
}

/// The rounded forms agree: a deviation combined from parts differs from that of the rows in its last digits.
fn rounded(aggregate: &str, value: &str) -> String {
    if aggregate.starts_with("count") || aggregate.starts_with("sum") {
        format!("{value}::VARCHAR")
    } else {
        format!("round({value}, 9)::VARCHAR")
    }
}

#[test]
fn combined_states_are_those_of_all_rows() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    fill(&mut connection);
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for aggregate in AGGREGATES {
            let direct = rounded(aggregate, aggregate);
            let combined = rounded(aggregate, "finalize(combine_aggr(s))");
            let expected = rows(
                &mut connection,
                &format!("SELECT g, {direct} FROM t GROUP BY g ORDER BY g"),
            );
            let parts = format!("SELECT g, part, {aggregate} EXPORT_STATE AS s FROM t GROUP BY g, part");
            let sql = format!("SELECT g, {combined} FROM ({parts}) GROUP BY g ORDER BY g");
            assert_eq!(rows(&mut connection, &sql), expected, "{sql}");
            let expected = rows(&mut connection, &format!("SELECT {direct} FROM t"));
            let sql = format!("SELECT {combined} FROM ({parts})");
            assert_eq!(rows(&mut connection, &sql), expected, "{sql}");
        }
    }
}

#[test]
fn states_count_as_often_as_they_say() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    fill(&mut connection);
    for aggregate in AGGREGATES {
        // part p counts p % 4 times: 0 leaves it out
        let direct = rounded(aggregate, aggregate);
        let expected = rows(
            &mut connection,
            &format!("SELECT g, {direct} FROM t, range(3) n(n) WHERE n < part % 4 GROUP BY g ORDER BY g"),
        );
        let combined = rounded(aggregate, "finalize(combine_aggr(s, (part % 4)::BIGINT))");
        let sql = format!(
            "SELECT g, {combined} FROM (SELECT g, part, {aggregate} EXPORT_STATE AS s FROM t GROUP BY g, part) \
             GROUP BY g ORDER BY g"
        );
        assert_eq!(rows(&mut connection, &sql), expected, "{sql}");
    }
    let error = connection
        .query("SELECT combine_aggr(s, -1) FROM (SELECT avg(i32) EXPORT_STATE AS s FROM t)")
        .expect_err("a negative multiplicity fails");
    assert!(error.to_string().contains("non-negative"), "{error}");
}

/// No state at all, and NULL states, give the empty state.
#[test]
fn no_states_give_the_empty_state() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    fill(&mut connection);
    for aggregate in AGGREGATES {
        let expected = if aggregate.starts_with("count") { "0" } else { "NULL" };
        let states = format!("SELECT g, {aggregate} EXPORT_STATE AS s FROM t GROUP BY g");
        for sql in [
            format!("SELECT finalize(combine_aggr(s)) FROM ({states}) WHERE g > 100"),
            format!("SELECT finalize(combine_aggr(s) FILTER (g > 100)) FROM ({states})"),
            format!("SELECT finalize(combine_aggr(s)) FROM range(3) n(n) LEFT JOIN ({states}) ON g = n + 100"),
        ] {
            assert_eq!(rows(&mut connection, &sql), [[expected]], "{sql}");
        }
    }
}

/// So many states that several threads have some of the same group: what the threads have is added up as the states
/// are, whatever the aggregate.
#[test]
fn threads_add_up_what_each_combined() {
    let database = Database::open_in_memory().unwrap();
    let c = &mut database.connect().unwrap();
    rows(
        c,
        "CREATE TABLE t AS SELECT i % 7 AS g, i % 60000 AS part, CASE WHEN i % 9 > 0 THEN i * 104729 % 99991 END AS n, \
         (i * 31 % 9973)::DECIMAL(9, 2) AS price, (i * 7 % 512)::DOUBLE / 4 AS d FROM range(180000) r(i)",
    );
    for (direct, state) in [
        ("count(n)", "count(n)"),
        ("sum(n)", "sum(n)"),
        ("avg(n)", "avg(n)"),
        ("sum(n::HUGEINT)", "sum(n::HUGEINT)"),
        ("sum(price)", "sum(price)"),
        ("round(avg(price), 9)", "avg(price)"),
        ("sum(d)", "sum(d)"),
        ("avg(d)", "avg(d)"),
        ("min(n)", "min(n)"),
        ("bit_xor(n)", "bit_xor(n)"),
        ("bit_and(n + 65536)", "bit_and(n + 65536)"),
        ("bit_or(n)", "bit_or(n)"),
        ("bool_and(n > 0)", "bool_and(n > 0)"),
        ("bool_or(n > 99989)", "bool_or(n > 99989)"),
        ("round(var_pop(d), 6)", "var_pop(d)"),
        ("round(corr(d, price), 9)", "corr(d, price)"),
        ("regr_count(d, n)", "regr_count(d, n)"),
        ("round(kurtosis(d), 9)", "kurtosis(d)"),
    ] {
        let combined = direct.replace(state, "finalize(combine_aggr(s))");
        for (g, by) in [("g", "GROUP BY g ORDER BY g"), ("0", "")] {
            rows(c, "SET threads = 1");
            let expected = rows(c, &format!("SELECT {g}, {direct}::VARCHAR FROM t {by}"));
            let sql = format!(
                "SELECT {g}, {combined}::VARCHAR FROM (SELECT g, part, {state} EXPORT_STATE AS s FROM t \
                 GROUP BY g, part) {by}"
            );
            for threads in [1, 8] {
                rows(c, &format!("SET threads = {threads}"));
                assert_eq!(rows(c, &sql), expected, "{threads} threads: {sql}");
            }
        }
    }
}

/// The queries the optimizer makes combine states: grouping sets, an aggregate it takes below a join, and one it has
/// from the filter of a join. An average of DECIMALs from states differs from that of the rows in its last digit.
#[test]
fn rewritten_queries_combine_on_threads() {
    let database = Database::open_in_memory().unwrap();
    let c = &mut database.connect().unwrap();
    rows(
        c,
        "CREATE TABLE t AS SELECT (i * 7919 % 25000)::INTEGER AS k, (i % 5)::INTEGER AS f, i * 104729 % 99991 AS n, \
         ((i * 31 % 9973) / 100)::DECIMAL(9, 2) AS d FROM range(250000) r(i)",
    );
    rows(
        c,
        "CREATE TABLE u AS SELECT (i % 25000)::INTEGER AS k, (i % 7)::INTEGER AS c FROM range(250000) r(i)",
    );
    rows(
        c,
        "CREATE TABLE dim AS SELECT i::INTEGER AS k, (i % 7)::INTEGER AS c FROM range(25000) r(i)",
    );
    let values = "sum(n)::VARCHAR, avg(n)::VARCHAR, sum(d)::VARCHAR, round(avg(d), 9)::VARCHAR";
    for (sql, plain) in [
        (
            format!("SELECT f, NULL, {values} FROM t GROUP BY ROLLUP (f, k) HAVING grouping(k) = 1 ORDER BY f"),
            format!(
                "SELECT * FROM (SELECT f, NULL, {values} FROM t GROUP BY f UNION ALL SELECT NULL, NULL, {values} \
                 FROM t) ORDER BY f"
            ),
        ),
        (
            format!("SELECT c, {values} FROM t JOIN u USING (k) GROUP BY c ORDER BY c"),
            format!("SELECT c, {values} FROM (SELECT t.*, c FROM t, u WHERE t.k = u.k) GROUP BY c ORDER BY c"),
        ),
        (
            "SELECT c, sum(n)::VARCHAR FROM dim JOIN t ON dim.k = t.k \
             WHERE dim.k IN (SELECT k FROM t GROUP BY k HAVING sum(n) > 25) GROUP BY c ORDER BY c"
                .into(),
            "SELECT c, sum(n)::VARCHAR FROM dim JOIN t ON dim.k = t.k GROUP BY c ORDER BY c".into(),
        ),
    ] {
        let plan = rows(c, &format!("EXPLAIN {sql}")).concat().concat();
        assert!(plan.contains("combine_aggr"), "{sql}\n{plan}");
        rows(
            c,
            "SET disabled_optimizers = 'grouping_sets,partial_aggregate_pushdown,aggregate_reuse'",
        );
        rows(c, "SET threads = 1");
        let expected = rows(c, &plain);
        rows(c, "RESET disabled_optimizers");
        for threads in [1, 8] {
            rows(c, &format!("SET threads = {threads}"));
            assert_eq!(rows(c, &sql), expected, "{threads} threads: {sql}");
        }
    }
}

/// Aggregates whose states buffer what their rows gave, and what tells their result whatever the order of the parts:
/// what is shown of the result `v`.
const BUFFERED: &[(&str, &str)] = &[
    ("list(n)", "list_sort(v)"),
    ("list(t)", "list_sort(v)"),
    ("list(d)", "list_sort(v)"),
    ("list({'n': n, 't': t})", "list_sort(v)"),
    ("list([n, NULL])", "list_sort(v)"),
    ("list([t, 'x'] ORDER BY i DESC)", "v"),
    ("list(n ORDER BY i)", "v"),
    ("string_agg(t, ', ' ORDER BY i)", "v"),
    ("string_agg(t, '-')", "list_sort(string_split(v, '-'))"),
    ("string_agg(t, '')", "length(v)"),
    ("median(n)", "v"),
    ("mad(d)", "v"),
    ("quantile_disc(t, 0.3)", "v"),
    ("quantile_cont(n, [0.1, 0.75])", "v"),
];

fn fill_buffered(c: &mut Connection) {
    // group 5 has only NULLs
    rows(
        c,
        "CREATE TABLE b AS SELECT i, i % 7 AS g, i * 31 % 601 AS part, \
           CASE WHEN i % 7 <> 5 AND i % 9 > 0 THEN i * 104729 % 99991 END AS n, \
           CASE WHEN i % 7 <> 5 AND i % 8 > 0 THEN 'a text that is not inlined ' || (i * 7919 % 9973) END AS t, \
           CASE WHEN i % 7 <> 5 AND i % 6 > 0 THEN (i * 7 % 512)::DOUBLE / 4 END AS d FROM range(9000) r(i)",
    );
}

#[test]
fn buffered_states_are_put_one_after_the_other() {
    let database = Database::open_in_memory().unwrap();
    let c = &mut database.connect().unwrap();
    fill_buffered(c);
    for (aggregate, shown) in BUFFERED {
        for (g, by) in [
            ("g", "GROUP BY g ORDER BY g"),
            ("part", "GROUP BY part ORDER BY part"),
            ("0", ""),
        ] {
            rows(c, "SET threads = 1");
            let expected = rows(
                c,
                &format!("SELECT k, {shown} FROM (SELECT {g} AS k, {aggregate} AS v FROM b {by})"),
            );
            // the states of a GROUP BY, and read back from a table
            let states = format!("SELECT g, part, {aggregate} EXPORT_STATE AS s FROM b GROUP BY g, part");
            rows(c, &format!("CREATE OR REPLACE TABLE states AS {states}"));
            for threads in [1, 8] {
                rows(c, &format!("SET threads = {threads}"));
                for source in [format!("({states})"), "states".into()] {
                    let sql = format!(
                        "SELECT k, {shown} FROM (SELECT {g} AS k, finalize(combine_aggr(s)) AS v FROM {source} {by}) \
                         ORDER BY k"
                    );
                    let mut expected = expected.clone();
                    expected.sort_by_key(|row| row[0].parse::<i64>().unwrap());
                    assert_eq!(rows(c, &sql), expected, "{threads} threads: {sql}");
                }
            }
        }
    }
}

/// In one thread, the values come in the order of the states, each as often as it counts.
#[test]
fn buffered_states_count_as_often_as_they_say() {
    let database = Database::open_in_memory().unwrap();
    let c = &mut database.connect().unwrap();
    rows(c, "SET threads = 1");
    for (aggregate, expected) in [
        ("list(x)", "[2, 2, NULL, 2, 2, NULL, 3, 3]"),
        ("list([x])", "[[2], [2], [NULL], [2], [2], [NULL], [3], [3]]"),
        (
            "list({'x': x})",
            "[{'x': 2}, {'x': 2}, {'x': NULL}, {'x': 2}, {'x': 2}, {'x': NULL}, {'x': 3}, {'x': 3}]",
        ),
        ("list(x ORDER BY x DESC NULLS LAST)", "[3, 3, 2, 2, 2, 2, NULL, NULL]"),
        ("string_agg(x::VARCHAR, '+')", "2+2+2+2+3+3"),
        ("quantile_disc(x, 0.7)", "3"),
        ("median(x)", "2.0"),
    ] {
        let sql = format!(
            "SELECT finalize(combine_aggr(s, n)) FROM (SELECT p, n, {aggregate} EXPORT_STATE AS s \
             FROM (VALUES (1, 0, 9), (2, 2, 2), (2, 2, 2), (2, 2, NULL), (3, 1, 3), (3, 1, 3), (4, NULL, 7)) v(p, n, x) \
             GROUP BY p, n ORDER BY p)"
        );
        assert_eq!(rows(c, &sql), [[expected]], "{sql}");
        for (sql, message) in [
            (
                format!("SELECT combine_aggr(s, -1) FROM (SELECT {aggregate} EXPORT_STATE AS s FROM range(3) r(x))"),
                "non-negative",
            ),
            (
                format!(
                    "SELECT combine_aggr(s, 9223372036854775807) FROM \
                     (SELECT {aggregate} EXPORT_STATE AS s FROM range(3) r(x))"
                ),
                "Overflow",
            ),
        ] {
            let error = c.query(&sql).expect_err(&sql).to_string();
            assert!(error.contains(message), "{sql}: {error}");
        }
        for sql in [
            format!("SELECT finalize(combine_aggr(s)) FROM (SELECT {aggregate} EXPORT_STATE AS s FROM range(0) r(x))"),
            format!(
                "SELECT finalize(combine_aggr(s, 0)) FROM (SELECT {aggregate} EXPORT_STATE AS s FROM range(3) r(x))"
            ),
        ] {
            assert_eq!(rows(c, &sql), [["NULL"]], "{sql}");
        }
        // over a frame, each result is made of states that stay
        let sql = format!(
            "SELECT count(*) FROM (SELECT finalize(combine_aggr(s) OVER (ORDER BY g)) IS NOT DISTINCT FROM \
             finalize(combine_aggr(s) OVER (ORDER BY g ROWS UNBOUNDED PRECEDING)) AS same \
             FROM (SELECT x % 5 AS g, {aggregate} EXPORT_STATE AS s FROM range(20) r(x) GROUP BY g)) WHERE same"
        );
        assert_eq!(rows(c, &sql), [["5"]], "{sql}");
    }
}

#[test]
fn a_quantile_state_has_no_nulls() {
    let database = Database::open_in_memory().unwrap();
    let c = &mut database.connect().unwrap();
    let sql = "SELECT combine_aggr(to_aggregate_state([1, NULL]::BIGINT[], 'median', ['BIGINT']))";
    let error = c.query(sql).expect_err(sql).to_string();
    assert!(error.contains("the list cannot contain NULL values"), "{error}");
}

/// Twice as many states take about twice as long: 200,000 took minutes when each was put behind a copy of all before.
#[test]
fn many_buffered_states() {
    let database = Database::open_in_memory().unwrap();
    let c = &mut database.connect().unwrap();
    for (aggregate, expected) in [
        ("list(i)", "list_sum(v)"),
        ("list({'i': i})", "list_sum(list_transform(v, lambda x: x.i))"),
        (
            "string_agg(i::VARCHAR, ',')",
            "list_sum(string_split(v, ',')::BIGINT[])",
        ),
    ] {
        let sql = format!(
            "SELECT {expected} FROM (SELECT finalize(combine_aggr(s)) AS v FROM \
             (SELECT i, {aggregate} EXPORT_STATE AS s FROM range(200000) r(i) GROUP BY i))"
        );
        assert_eq!(rows(c, &sql), [["19999900000"]], "{sql}");
    }
}
