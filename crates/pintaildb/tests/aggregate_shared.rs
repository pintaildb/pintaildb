//! A GROUP BY of integers with more groups than the caches hold: threads put their rows into tables they share. Its
//! groups are those the same rows have when a list is one of the columns they are grouped by, which each thread looks up
//! by itself: numbers and texts, with NULLs, several columns, one group of half of the rows, behind joins, and with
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
fn digest(c: &mut Connection, keys: &[&str], with_list: bool, aggregates: &str, from: &str) -> Vec<String> {
    let columns: Vec<String> = keys
        .iter()
        .enumerate()
        .map(|(i, key)| format!("{key} AS g{i}"))
        .collect();
    let groups: Vec<String> = (0..keys.len()).map(|i| format!("g{i}")).collect();
    let (columns, groups) = (columns.join(", "), groups.join(", "));
    let list = if with_list {
        ", [v IS NULL AND v IS NOT NULL]"
    } else {
        ""
    };
    one(
        c,
        &format!(
            "SELECT count(*), sum(hash({groups}, x)) FROM (SELECT {columns}, {{{aggregates}}} AS x FROM {from} \
             GROUP BY {groups}{list})"
        ),
    )
}

fn same(c: &mut Connection, keys: &[&str], aggregates: &str, from: &str) -> String {
    let shared = digest(c, keys, false, aggregates, from);
    let alone = digest(c, keys, true, aggregates, from);
    assert_eq!(shared, alone, "{keys:?}: {aggregates} FROM {from}");
    shared[0].clone()
}

const MANY: &str = "a: count(*), b: count(v), c: sum(v), d: avg(v), e: min(v), f: max(big), g: sum(d), h: min(m), \
                    i: max(v), j: avg(d), k: max(m), l: sum(m), n: count(d)";

#[test]
fn groups_of_shared_tables_are_those_looked_up() {
    let mut c = database();
    // the number in the fourth is the word a NULL has in a key, which then can't be one
    let taken = "CASE h WHEN 7 THEN NULL WHEN 8 THEN -7798994427934881884 ELSE h * 1000 END";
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
        "a: min(d - 30), b: max(d - 30), c: min(v::FLOAT / 7), d: max(v::FLOAT / 7), e: count(v)",
        "a: max(CASE big % 5 WHEN 0 THEN 'nan'::DOUBLE WHEN 1 THEN NULL WHEN 2 THEN '-inf'::DOUBLE ELSE -d END)",
        "a: min(big % 3 = 0), b: max(v > 600), c: max(CASE WHEN big % 4 = 0 THEN big % 8 = 0 END)",
        "a: min(to_days(v) + to_microseconds(big)), b: max(to_months(v) - to_days((big % 99)::INTEGER)), c: sum(v)",
        "a: count(*), b: max(CASE WHEN big > 1900000 THEN to_seconds(-big) END), c: min(v)",
        // NULLs that come late
        "a: sum(CASE WHEN big < 1900000 THEN v END), b: min(CASE WHEN big > 1900000 THEN big END)",
    ] {
        same(&mut c, &key, aggregates, "t");
    }
    same(&mut c, &key, MANY, "t WHERE big % 3 = 0");
    run(&mut c, "SET threads = 1");
    same(&mut c, &key, MANY, "t");
}

/// Texts short enough for their words and longer ones, beside numbers, with NULLs and empty ones, and some so long that
/// they wait by their bytes rather than by their number.
#[test]
fn groups_of_texts_are_those_looked_up() {
    let mut c = database();
    let far = "'a prefix that all of them have ' || h";
    for keys in [
        &["h::VARCHAR"][..],
        &[far],
        &["CASE h % 4 WHEN 0 THEN NULL WHEN 1 THEN '' WHEN 2 THEN h::VARCHAR ELSE repeat('x', h % 30) || h END"],
        &["'user-' || h % 1000", "h // 1000"],
        &[
            "h % 3",
            "md5(h::VARCHAR)",
            "CASE WHEN h % 5 = 0 THEN NULL ELSE 's' || h % 7 END",
            "DATE '2000-01-01' + (h % 9)::INTEGER",
        ],
        &["md5(h::VARCHAR)::BLOB"],
        &["CASE WHEN h % 1000 = 0 THEN repeat('long', 5000) || h % 5000 ELSE h::VARCHAR END"],
    ] {
        same(&mut c, keys, MANY, "t");
    }
    same(&mut c, &[far], "a: max(s), b: sum(v)", "t");
    // not many more groups than fill a thread's table, and one with most of the rows
    for key in [
        "'a prefix that all of them have ' || h % 100000",
        "CASE WHEN big % 10 < 9 THEN 'the text that most of them have' ELSE 'a text of few rows ' || h END",
    ] {
        same(&mut c, &[key], MANY, "t");
    }
    same(&mut c, &[far], "a: 1", "t WHERE big % 3 = 0");
    // a collation makes one group of texts that are not the same
    let groups = "SELECT count(*) FROM (SELECT x COLLATE NOCASE AS g, count(*) FROM (SELECT CASE WHEN big % 2 = 0 THEN \
                  'Text ' ELSE 'tEXT ' END || h AS x FROM t) GROUP BY g)";
    let distinct = one(&mut c, "SELECT count(DISTINCT h) FROM t");
    assert_eq!(one(&mut c, groups), distinct);
}

/// One group with half of the rows or most of them, from the start, only later or only for a while, and two such groups:
/// each thread has a table of its own for those.
#[test]
fn groups_with_many_rows_are_those_looked_up() {
    let mut c = database();
    for busy in [
        "big % 2 = 0",
        "big % 10 < 9",
        "big > 600000 AND big % 10 < 9",
        "big BETWEEN 600000 AND 1200000",
        "big > 600000 AND big % 4 > 0",
    ] {
        let text =
            format!("CASE WHEN {busy} THEN 'the text that most rows have ' || big % 2 ELSE 'a text of few ' || h END");
        let number = format!("CASE WHEN {busy} THEN 7 ELSE h * 1000 END");
        let null = format!("CASE WHEN {busy} THEN NULL ELSE h * 1000 END");
        let no_text = format!("CASE WHEN {busy} THEN NULL ELSE 'a text of few rows ' || h END");
        for keys in [
            &[text.as_str()][..],
            &[number.as_str()],
            &[null.as_str()],
            &[no_text.as_str()],
            &[number.as_str(), "big % 3"],
            &[text.as_str(), number.as_str()],
        ] {
            same(&mut c, keys, MANY, "t");
        }
        // NULLs that come once a thread has its own tables
        let late = "a: sum(CASE WHEN big % 3 = 0 THEN NULL ELSE v + 1 END), b: min(nullif(big, 1900007)), c: count(v)";
        same(&mut c, &[&number], late, "t");
        same(&mut c, &[&text], late, "t");
    }
    run(&mut c, "SET memory_limit = '150MB'");
    same(&mut c, &["CASE WHEN big % 2 = 0 THEN 7 ELSE h * 1000 END"], MANY, "t");
    same(
        &mut c,
        &["CASE WHEN big % 2 = 0 THEN 'the text of most' ELSE 'a text of few ' || h END"],
        MANY,
        "t",
    );
}

/// Where no two of the first rows are of the same group, the rows wait for the end: also where others are later.
#[test]
fn groups_of_a_row_each_are_those_looked_up() {
    let mut c = database();
    // 2000003 is a prime, so that no two rows have the same number, in an order that is none
    let number = "big * 7919 % 2000003 * 1000";
    for (keys, groups) in [
        (vec![number], Some("2000000")),
        (vec![number, "s"], Some("2000000")),
        (
            vec!["'a text of some length ' || big * 7919 % 2000003"],
            Some("2000000"),
        ),
        (vec!["(big * 7919 % 2000003)::VARCHAR"], Some("2000000")),
        (
            vec!["CASE WHEN big > 1500000 AND big % 2 = 0 THEN NULL ELSE big * 7919 % 2000003 * 1000 END"],
            None,
        ),
        (
            vec!["CASE WHEN big < 900000 THEN big * 7919 % 2000003 ELSE h END * 1000"],
            None,
        ),
    ] {
        let found = same(&mut c, &keys, MANY, "t");
        if let Some(groups) = groups {
            assert_eq!(found, groups, "{keys:?}");
        }
    }
    same(&mut c, &[number], "a: count(*)", "t");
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
    // (the last is another for each row, so that the rows wait for the end)
    let keys = [
        "h * 1000",
        "'a text of some length ' || h",
        "big * 7919 % 2000003 * 1000",
    ];
    let expected = keys.map(|key| digest(&mut c, &[key], true, MANY, "t"));
    // from room for no shared tables, by way of some that can't grow, to enough for them
    for limit in ["60MB", "120MB", "200MB", "300MB", "400MB", "600MB", "900MB", "1500MB"] {
        run(&mut c, &format!("SET memory_limit = '{limit}'"));
        for (key, expected) in keys.iter().zip(&expected) {
            assert_eq!(&digest(&mut c, &[key], false, MANY, "t"), expected, "{key}: {limit}");
        }
    }
    run(&mut c, "RESET memory_limit");
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Keys that can be of far more values than there are rows: hardly two rows a group, few after many and many after few,
/// rows that a join makes ten of or leaves few of, and little memory.
#[test]
fn groups_of_a_wide_range() {
    let mut c = database();
    run(
        &mut c,
        "CREATE TABLE w AS SELECT big AS i, (hash(big) % 50000000)::INTEGER AS k, v, s FROM t",
    );
    let aggregates = "a: count(*), b: sum(v), c: min(v), d: max(v), e: avg(v)";
    let ten = "w, (SELECT range x FROM range(10)) WHERE i < 200000";
    for limit in ["4GB", "200MB"] {
        run(&mut c, &format!("SET memory_limit = '{limit}'"));
        for (keys, from) in [
            (&["k"][..], "w"),
            (&["-k"], "w"),
            (&["k", "v"], "w"),
            (&["k", "s"], "w"),
            (&["'the key of number ' || k"], "w"),
            (&["CASE WHEN i < 1200000 THEN i ELSE i % 1000 END"], "w"),
            (&["CASE WHEN i < 800000 THEN i % 1000 ELSE k END"], "w"),
            (&["CASE WHEN v < 600 THEN 7 ELSE k END"], "w"),
            (&["k + x * 60000000"], ten),
            (&["k"], ten),
            (&["k"], "w WHERE v < -100"),
            (&["k"], "w SEMI JOIN (SELECT range::INTEGER v FROM range(30)) USING (v)"),
        ] {
            same(&mut c, keys, aggregates, from);
        }
    }
}

/// Keys as in logs: some come often and new ones all the time, so that a thread's first rows say little of how many there
/// are. Every group comes out once, with one thread's tables and with shared ones, also where some threads see only keys
/// spread evenly.
#[test]
fn groups_of_logs_come_out_once() {
    let mut c = database();
    for (name, often) in [
        ("logs", "hash(i) % 2 = 0"),
        ("half_logs", "i < 1000000 AND hash(i) % 2 = 0"),
    ] {
        run(
            &mut c,
            &format!(
                "CREATE TABLE {name} AS SELECT CASE WHEN {often} THEN hash(i + 1) % 2000 ELSE 2000 + i // 4 END::BIGINT AS h, \
                 i AS big, (i % 1000)::INTEGER AS v FROM range(2000000) r(i)"
            ),
        );
        let few = "a: count(*), b: sum(v), c: min(v), d: max(big)";
        let numbers = same(&mut c, &["h * 7919"], few, name);
        let texts = same(&mut c, &["'a text of some length ' || h"], few, name);
        let both = same(&mut c, &["h", "'text ' || h % 1000"], "a: count(*)", name);
        assert_eq!((&texts, &both), (&numbers, &numbers), "{name}");
    }
}
