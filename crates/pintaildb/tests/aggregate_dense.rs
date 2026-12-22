//! A GROUP BY of one integer column whose values are most of a known range: threads keep their states by slot of the
//! range once they have seen enough of it. Its groups are those the same rows have when their group is a string, which
//! has no range: with NULLs and negative values, for every state that is a number, behind filters and joins, and with
//! little memory.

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

/// `t` has 2,000,000 rows of 100,000 groups in an order that is none; `k` is dense and has NULLs, `far` has the same
/// groups apart in a range as large as is kept by slot, `lone` is dense but for one value far from the others.
fn database() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, "SET threads = 4");
    run(
        &mut c,
        "CREATE TABLE t AS SELECT CASE WHEN h % 100000 = 17 THEN NULL ELSE (h % 100000)::INTEGER - 50000 END AS k, \
         (h % 100000 * 8)::BIGINT AS far, CASE WHEN i = 5 THEN 4000000 ELSE h % 100000 END::BIGINT AS lone, \
         CASE WHEN i % 11 = 0 THEN NULL ELSE (i % 1000)::INTEGER - 300 END AS v, i AS big, (i % 64)::DOUBLE AS d, \
         (i % 9000)::DECIMAL(9, 2) AS m, 's' || i % 50 AS s \
         FROM (SELECT i, (hash(i) >> 8)::BIGINT AS h FROM range(2000000) r(i))",
    );
    c
}

/// What the groups `key` of `from` have for `aggregates`, as one row: the number of groups and a hash of them all.
fn digest(c: &mut Connection, key: &str, aggregates: &str, from: &str) -> Vec<String> {
    one(
        c,
        &format!(
            "SELECT count(*), sum(hash(g::VARCHAR, x)) FROM (SELECT {key} AS g, {{{aggregates}}} AS x FROM {from} \
             GROUP BY g)"
        ),
    )
}

/// The same groups by number and by string.
fn same(c: &mut Connection, key: &str, aggregates: &str, from: &str) -> String {
    let dense = digest(c, key, aggregates, from);
    let hashed = digest(c, &format!("({key})::VARCHAR"), aggregates, from);
    assert_eq!(dense, hashed, "{key}: {aggregates} FROM {from}");
    dense[0].clone()
}

const AGGREGATES: &[&str] = &[
    "a: count(*)",
    "a: sum(v)",
    "a: count(*), b: count(v), c: sum(v), d: avg(v), e: min(v), f: max(v)",
    "a: sum(big), b: sum(d), c: avg(d), d: sum(m), e: max(big), f: min(d)",
    "a: max(d - 30), b: min(v::FLOAT / 7), c: min(v > 600), d: max(big % 3 = 0), e: count(v)",
    "a: min(to_days(v) + to_microseconds(big)), b: max(to_months(v) - to_days((big % 99)::INTEGER)), c: sum(v)",
    // every width of integer, with the values at the ends of its range, and types stored as one
    "a: min((v % 100)::TINYINT), b: max((big % 256)::UTINYINT), c: min((big % 65536)::USMALLINT), \
     d: sum((big % 30000)::SMALLINT), e: max((big % 65536 - 32768)::SMALLINT), f: avg((big % 30000)::SMALLINT)",
    "a: min(CASE big % 3 WHEN 0 THEN -9223372036854775808 WHEN 1 THEN 9223372036854775807 ELSE big END), \
     b: max(CASE big % 3 WHEN 0 THEN 0 ELSE 18446744073709551615 END::UBIGINT), c: max((big * 2000)::UINTEGER), \
     d: min(CASE big % 3 WHEN 0 THEN 9223372036854775807 END), e: max(CASE big % 3 WHEN 0 THEN 0 END::UBIGINT)",
    "a: min(DATE '2000-01-01' + v), b: max(TIMESTAMP '2000-01-01' + to_seconds(big)), c: min(m), d: max(m)",
    // sums past 64 bits, and doubles that are no numbers
    "a: sum(9223372036854775807 - big), b: avg(-9223372036854775807 + big), c: sum(v)",
    "a: sum(CASE WHEN big % 900 = 0 THEN 'nan' WHEN big % 800 = 0 THEN 'inf' ELSE d END::DOUBLE), b: count(d)",
    // NULLs that come late, and groups that have nothing else
    "a: sum(CASE WHEN big < 1900000 THEN v ELSE NULL END), b: max(CASE WHEN big % 100003 <> 1 THEN big END), \
     c: count(CASE WHEN big < 10000 THEN 1 END), d: min(CASE WHEN big < 10000 THEN big END), \
     e: sum(CASE WHEN big < 10000 THEN d END), f: avg(CASE WHEN big < 10000 THEN big END)",
    "a: count(*) FILTER (v > 100), b: sum(v) FILTER (big % 3 = 0), c: sum(v)",
    // states that are not numbers, or rows kept apart: these look their groups up
    "a: max(s), b: sum(v)",
    "a: count(DISTINCT v), b: sum(v)",
];

#[test]
fn groups_by_slot_are_those_looked_up() {
    let mut c = database();
    for aggregates in AGGREGATES {
        for (key, groups) in [("k", "100000"), ("far", "100000"), ("lone", "100001")] {
            assert_eq!(same(&mut c, key, aggregates, "t"), groups, "{key}: {aggregates}");
        }
        assert_eq!(same(&mut c, "k", aggregates, "t WHERE far < 400000"), "50000");
    }
    // groups without aggregates, and on one thread
    assert_eq!(
        one(&mut c, "SELECT count(*) FROM (SELECT DISTINCT k FROM t)"),
        ["100000"]
    );
    run(&mut c, "SET threads = 1");
    same(&mut c, "k", AGGREGATES[2], "t");
}

/// The slots come out in the order of their values, which says that they were used: tables give the order of hashes.
#[test]
fn dense_groups_are_kept_by_slot() {
    let mut c = database();
    let in_order = "SELECT count(*) FROM (SELECT g, lag(g) OVER () AS before FROM (SELECT KEY AS g, sum(v) AS a FROM t \
                    GROUP BY g)) WHERE g < before";
    assert_eq!(one(&mut c, &in_order.replace("KEY", "k")), ["0"]);
    // one group in eight slots is too few for the slots, of which the rows would be enough
    assert_ne!(one(&mut c, &in_order.replace("KEY", "far")), ["0"]);
}

/// Rows that a FULL JOIN found no match for come after its threads are done, from one thread; their groups join those
/// the threads have by slot.
#[test]
fn groups_of_unmatched_rows_join_those_by_slot() {
    let mut c = database();
    run(
        &mut c,
        "CREATE TABLE u AS SELECT i::INTEGER AS k2 FROM range(-60000, 60000, 3) r(i)",
    );
    same(
        &mut c,
        "coalesce(k, k2)",
        "a: count(*), b: sum(v), c: max(big)",
        "t FULL JOIN u ON k = k2",
    );
    same(&mut c, "k2", "a: count(*), b: sum(v)", "t RIGHT JOIN u ON k = k2");
}

#[test]
fn groups_by_slot_within_a_memory_limit() {
    let directory = std::env::temp_dir().join(format!("pintail-aggregate-dense-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let mut c = database();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    let aggregates = "a: count(*), b: sum(big), c: min(v), d: avg(d)";
    let expected = digest(&mut c, "k", aggregates, "t");
    // from room for no slots to room for those of some threads and of all
    for limit in ["20MB", "40MB", "60MB", "80MB", "100MB", "120MB", "160MB", "240MB"] {
        run(&mut c, &format!("SET memory_limit = '{limit}'"));
        assert_eq!(digest(&mut c, "k", aggregates, "t"), expected, "{limit}");
    }
    run(&mut c, "RESET memory_limit");
    std::fs::remove_dir_all(&directory).unwrap();
}
