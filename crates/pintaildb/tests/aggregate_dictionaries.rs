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
    let db = Database::open(directory.join("texts.db")).unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, "SET threads = 4");
    // few entries, more than a vector has rows, more than a thread's table has room for, and long ones
    run(
        &mut c,
        "CREATE TABLE t AS SELECT i, i % 1000 AS v, CASE WHEN i % 13 = 0 THEN NULL ELSE 'w' || i % 30 END AS wide, \
         CASE WHEN h % 17 = 0 THEN NULL ELSE 'a' || h % 40 END AS few, \
         CASE WHEN h % 19 = 0 THEN NULL ELSE 'b' || h % 5000 END AS some, \
         'long enough to be apart ' || h % 9000 AS long, 'c' || h % 150000 AS many, \
         'd' || (i // 1000) AS runs FROM (SELECT i, (hash(i) >> 8)::BIGINT AS h FROM range(700000) r(i))",
    );
    run(&mut c, "CHECKPOINT");
    let all = |c: &mut Connection| {
        for keys in [
            &["few"][..],
            &["some"],
            &["long"],
            &["many"],
            &["runs"],
            &["few", "some"],
            &["some", "long"],
            &["few", "wide", "runs"],
        ] {
            same(c, keys, "t");
        }
        same(c, &["some"], "t WHERE v < 100");
        same(c, &["long"], "t WHERE i % 7 = 0");
        same(
            c,
            &["some"],
            "(SELECT * FROM t UNION ALL SELECT * FROM t WHERE v > 500)",
        );
        same(c, &["upper(some)"], "t");
        same(c, &["some"], "t JOIN range(0, 1000, 3) r(x) ON v = x");
    };
    all(&mut c);
    // rows that changed since, in the transaction and after it
    run(&mut c, "BEGIN");
    run(&mut c, "UPDATE t SET some = 'new' || i % 3000 WHERE i % 5 = 0");
    run(&mut c, "DELETE FROM t WHERE i % 11 = 0");
    run(
        &mut c,
        "INSERT INTO t SELECT * REPLACE ('x' || i % 4000 AS some) FROM t WHERE i < 50000",
    );
    all(&mut c);
    run(&mut c, "COMMIT");
    all(&mut c);
    run(&mut c, "SET memory_limit = '60MB'");
    for key in ["some", "long", "many"] {
        same(&mut c, &[key], "t");
    }
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}
