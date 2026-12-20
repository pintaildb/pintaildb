//! Grouping by text columns read from a database file, whose dictionaries tell which rows are of a group already looked
//! up: the groups are those the same rows have when the text is worked out anew, so that it has no dictionary.

use pintaildb::{Connection, Database};

fn run(c: &mut Connection, sql: &str) {
    c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(c: &mut Connection, sql: &str) -> Vec<String> {
    let result = c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

/// The groups of `keys` of `from` are the same with each text as it is stored and put together from two parts.
fn same(c: &mut Connection, keys: &[&str], from: &str) {
    let digest = |c: &mut Connection, of: fn(&str) -> String| {
        let columns: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, key)| format!("{} AS g{i}", of(key)))
            .collect();
        let groups: Vec<String> = (0..keys.len()).map(|i| format!("g{i}")).collect();
        let (columns, groups) = (columns.join(", "), groups.join(", "));
        one(
            c,
            &format!(
                "SELECT count(*), sum(hash({groups}, a, b, c, d)) FROM (SELECT {columns}, count(*) AS a, sum(v) AS b, \
                 min(v) AS c, max(wide) AS d FROM {from} GROUP BY {groups})"
            ),
        )
    };
    let stored = digest(c, |key| key.to_string());
    let anew = digest(c, |key| format!("(left({key}, 2) || substr({key}, 3))"));
    assert_eq!(stored, anew, "{keys:?} FROM {from}");
}

#[test]
fn groups_of_dictionary_entries_are_those_of_their_texts() {
    let directory = std::env::temp_dir().join(format!("pintail-aggregate-dictionaries-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open(directory.join("texts.db"), false).unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, "SET threads = 4");
    // few entries, more than a vector has rows, more than a thread's table has room for, and long ones
    run(
        &mut c,
        "CREATE TABLE t AS SELECT i, i % 1000 AS v, CASE WHEN i % 13 = 0 THEN NULL ELSE 'w' || i % 30 END AS wide, \
         CASE WHEN h % 17 = 0 THEN NULL ELSE 'a' || h % 40 END AS few, \
         CASE WHEN h % 19 = 0 THEN NULL ELSE 'b' || h % 5000 END AS mid, \
         'long enough to be apart ' || h % 9000 AS long, 'c' || h % 150000 AS many, \
         'd' || (i // 1000) AS runs FROM (SELECT i, (hash(i) >> 8)::BIGINT AS h FROM range(700000) r(i))",
    );
    run(&mut c, "CHECKPOINT");
    let all = |c: &mut Connection| {
        for keys in [
            &["few"][..],
            &["mid"],
            &["long"],
            &["many"],
            &["runs"],
            &["few", "mid"],
            &["mid", "long"],
            &["few", "wide", "runs"],
        ] {
            same(c, keys, "t");
        }
        same(c, &["mid"], "t WHERE v < 100");
        same(c, &["long"], "t WHERE i % 7 = 0");
        same(c, &["mid"], "(SELECT * FROM t UNION ALL SELECT * FROM t WHERE v > 500)");
        same(c, &["upper(mid)"], "t");
        same(c, &["mid"], "t JOIN range(0, 1000, 3) r(x) ON v = x");
    };
    all(&mut c);
    // on one thread, whose groups no others add to; and without values, or with one more kind of state
    run(&mut c, "SET threads = 1");
    same(&mut c, &["mid"], "t");
    run(&mut c, "SET threads = 4");
    let of_mid = |c: &mut Connection, aggregates: &str, key: &str| {
        one(
            c,
            &format!(
                "SELECT count(*), sum(hash(g, x)) FROM (SELECT {key} AS g, {{{aggregates}}} AS x FROM t GROUP BY g)"
            ),
        )
    };
    for aggregates in [
        "a: count(*)",
        "a: count(wide), b: min(i), c: avg(v)",
        "a: sum(v::DOUBLE), b: max(wide)",
        "a: sum(v) FILTER (WHERE i % 3 = 0), b: count(*)",
        "a: sum(CASE WHEN v > 500 THEN v END)",
    ] {
        let anew = "(left(mid, 2) || substr(mid, 3))";
        assert_eq!(
            of_mid(&mut c, aggregates, "mid"),
            of_mid(&mut c, aggregates, anew),
            "{aggregates}"
        );
    }
    // rows that changed since, in the transaction and after it
    run(&mut c, "BEGIN");
    run(&mut c, "UPDATE t SET mid = 'new' || i % 3000 WHERE i % 5 = 0");
    run(&mut c, "DELETE FROM t WHERE i % 11 = 0");
    run(
        &mut c,
        "INSERT INTO t SELECT * REPLACE ('x' || i % 4000 AS mid) FROM t WHERE i < 50000",
    );
    all(&mut c);
    run(&mut c, "COMMIT");
    all(&mut c);
    run(&mut c, "SET memory_limit = '60MB'");
    for key in ["mid", "long", "many"] {
        same(&mut c, &[key], "t");
    }
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// One text or number has most of the rows from some row on, where the threads share tables already: in a file, whose
/// dictionaries tell its rows.
#[test]
fn groups_beside_one_with_most_rows_are_those_of_their_texts() {
    let directory = std::env::temp_dir().join(format!("pintail-aggregate-dominant-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open(directory.join("texts.db"), false).unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, "SET threads = 4");
    // after a million rows: of one long text, a short one, a NULL, one after another, and of a number
    let late = |most: &str, other: &str| format!("CASE WHEN i > 1000000 AND h % 10 > 0 THEN {most} ELSE {other} END");
    // and of one that has nine of ten from the first on
    let always = |most: &str, other: &str| format!("CASE WHEN h % 10 > 0 THEN {most} ELSE {other} END");
    run(
        &mut c,
        &format!(
            "CREATE TABLE t AS SELECT i, i % 1000 AS v, CASE WHEN i % 13 = 0 THEN NULL ELSE i % 30 END AS wide, \
             {} AS long, {} AS short, {} AS none, {} AS turns, {} AS number, \
             {} AS text_always, {} AS number_always \
             FROM (SELECT i, (hash(i) >> 8)::BIGINT AS h FROM range(2500000) r(i))",
            late(
                "'the one long text of most'",
                "'long enough to be apart ' || h % 250000"
            ),
            late("'most'", "'s' || h % 250000"),
            late("NULL", "'long enough to be apart ' || h % 250000"),
            late(
                "'the long text number ' || (i // 400000)",
                "'long enough to be apart ' || h % 250000"
            ),
            late("77", "(h % 250000) * 100003"),
            always("'the one long text of most'", "'long enough to be apart ' || h"),
            always("-5", "h"),
        ),
    );
    run(&mut c, "CHECKPOINT");
    for key in ["long", "short", "none", "turns", "text_always"] {
        same(&mut c, &[key], "t");
        same(&mut c, &[key, "(i % 2)::VARCHAR"], "t");
    }
    same(&mut c, &["long"], "t WHERE v % 3 > 0");
    let digest = |c: &mut Connection, number: &str, list: &str| {
        one(
            c,
            &format!(
                "SELECT count(*), sum(hash(number, a, b, d, e, f)) FROM (SELECT {number} AS number, count(*) AS a, \
                 sum(wide) AS b, min(v) AS d, max(wide) AS e, avg(v::DOUBLE) AS f FROM t GROUP BY {number}{list})"
            ),
        )
    };
    for number in ["t.number", "t.number_always"] {
        assert_eq!(digest(&mut c, number, ""), digest(&mut c, number, ", [v IS NULL]"));
    }
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}
