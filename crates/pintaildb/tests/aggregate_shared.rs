//! A GROUP BY of integers with more groups than the caches hold: threads put their rows into tables they share. Its
//! groups are those the same rows have when their group is a string, which each thread looks up by itself: with NULLs,
//! several columns, one group of half of the rows, behind joins, and with little memory.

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

/// `t` has 2,000,000 rows of 400,000 values `h` in an order that is none.
fn database() -> Connection {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, "SET threads = 4");
    run(
        &mut c,
        "CREATE TABLE t AS SELECT h, i AS big, CASE WHEN i % 11 = 0 THEN NULL ELSE (i % 1000)::INTEGER - 300 END AS v, \
         (i % 64)::DOUBLE AS d, (i % 9000)::DECIMAL(9, 2) AS m, 's' || i % 50 AS s \
         FROM (SELECT i, ((hash(i) >> 8) % 400000)::BIGINT AS h FROM range(2000000) r(i))",
    );
    c
}

/// The number of groups `keys` of `from`, and a hash of them all with what they have for `aggregates`.
fn digest(c: &mut Connection, keys: &[&str], as_text: bool, aggregates: &str, from: &str) -> Vec<String> {
    let list = |each: &dyn Fn(usize, &str) -> String| {
        let each: Vec<String> = keys.iter().enumerate().map(|(i, key)| each(i, key)).collect();
        each.join(", ")
    };
    let columns = list(&|i, key| match as_text {
        true => format!("({key})::VARCHAR AS g{i}"),
        false => format!("{key} AS g{i}"),
    });
    let text = list(&|i, _| format!("g{i}::VARCHAR"));
    let groups = list(&|i, _| format!("g{i}"));
    one(
        c,
        &format!(
            "SELECT count(*), sum(hash({text}, x)) FROM (SELECT {columns}, {{{aggregates}}} AS x FROM {from} \
             GROUP BY {groups})"
        ),
    )
}

fn same(c: &mut Connection, keys: &[&str], aggregates: &str, from: &str) -> String {
    let shared = digest(c, keys, false, aggregates, from);
    let alone = digest(c, keys, true, aggregates, from);
    assert_eq!(shared, alone, "{keys:?}: {aggregates} FROM {from}");
    shared[0].clone()
}

const MANY: &str = "a: count(*), b: count(v), c: sum(v), d: avg(v), e: min(v), f: max(big), g: sum(d), h: min(m)";

#[test]
fn groups_of_shared_tables_are_those_looked_up() {
    let mut c = database();
    // the number in the fourth is the word a NULL has in a key, which then can't be one
    let taken = "CASE h WHEN 7 THEN NULL WHEN 8 THEN -7799030863364077660 ELSE h * 1000 END";
    for (keys, groups) in [
        (&["h * 1000 - 200000000"][..], "400000"),
        (&["CASE WHEN h % 3 = 0 THEN NULL ELSE h * 9000000000007 END"], "266667"),
        (&["h % 1000", "(h // 1000)::SMALLINT"], "400000"),
        (&[taken], "400000"),
        (&["DATE '2000-01-01' + (h * 100)::INTEGER", "h % 2 = 0"], "400000"),
        (
            &[
                "h % 7",
                "CASE WHEN h % 5 = 0 THEN NULL ELSE h END",
                "-h",
                "(h % 200)::UTINYINT",
            ],
            "400000",
        ),
        (&["CASE WHEN big % 2 = 0 THEN 5 ELSE h * 1000 END"], "366981"),
    ] {
        let found = same(&mut c, keys, MANY, "t");
        // (how many of the groups the rows of the last happen to have is for the strings to say)
        if keys[0].starts_with("CASE WHEN big") {
            continue;
        }
        assert!(
            found.parse::<usize>().unwrap().abs_diff(groups.parse().unwrap()) < 4000,
            "{keys:?}: {found}"
        );
    }
    let key = ["h * 1000"];
    for aggregates in [
        "a: 1",
        "a: sum(v)",
        "a: max(s), b: sum(v)",
        "a: count(DISTINCT v)",
        "a: sum(v) FILTER (big % 3 = 0)",
        "a: sum(9223372036854775807 - big), b: avg(d)",
        // NULLs that come late
        "a: sum(CASE WHEN big < 1900000 THEN v END), b: min(CASE WHEN big > 1900000 THEN big END)",
    ] {
        same(&mut c, &key, aggregates, "t");
    }
    same(&mut c, &key, MANY, "t WHERE big % 3 = 0");
    run(&mut c, "SET threads = 1");
    same(&mut c, &key, MANY, "t");
}

/// Rows without a match of a FULL or RIGHT JOIN come from one thread once the others are done.
#[test]
fn groups_of_unmatched_rows_join_the_shared_ones() {
    let mut c = database();
    run(&mut c, "CREATE TABLE u AS SELECT i * 3 AS k2 FROM range(200000) r(i)");
    let aggregates = "a: count(*), b: sum(v), c: max(big)";
    same(
        &mut c,
        &["coalesce(h, k2) * 1000"],
        aggregates,
        "t FULL JOIN u ON h = k2",
    );
    same(&mut c, &["k2 * 1000"], aggregates, "t RIGHT JOIN u ON h = k2");
}

#[test]
fn shared_groups_within_a_memory_limit() {
    let directory = std::env::temp_dir().join(format!("pintail-aggregate-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let mut c = database();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    let expected = digest(&mut c, &["h * 1000"], true, MANY, "t");
    // from room for no shared tables, by way of some that can't grow, to enough for them
    for limit in ["60MB", "120MB", "200MB", "300MB", "400MB", "600MB", "900MB", "1500MB"] {
        run(&mut c, &format!("SET memory_limit = '{limit}'"));
        assert_eq!(digest(&mut c, &["h * 1000"], false, MANY, "t"), expected, "{limit}");
    }
    run(&mut c, "RESET memory_limit");
    std::fs::remove_dir_all(&directory).unwrap();
}
