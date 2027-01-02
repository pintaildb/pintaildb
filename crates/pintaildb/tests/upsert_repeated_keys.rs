//! `INSERT ... ON CONFLICT DO UPDATE` with the same key several times: every row counts, in the order of the input.

use pintaildb::{Connection, Database};

fn connection() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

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

/// Runs `insert` on `t` with the row (1, 0, 'old') and checks its rows afterwards.
#[track_caller]
fn check(insert: &str, expected: &[[&str; 3]]) {
    let mut c = connection();
    rows(&mut c, "CREATE TABLE t (k INTEGER PRIMARY KEY, v INTEGER, s VARCHAR)");
    rows(&mut c, "INSERT INTO t VALUES (1, 0, 'old')");
    rows(&mut c, insert);
    assert_eq!(rows(&mut c, "FROM t ORDER BY k"), expected, "{insert}");
}

#[test]
fn the_last_row_wins_where_new_values_replace_old_ones() {
    check(
        "INSERT INTO t VALUES (1, 10, 'a'), (1, 20, 'b') ON CONFLICT DO UPDATE SET v = excluded.v",
        &[["1", "20", "old"]],
    );
    check(
        "INSERT OR REPLACE INTO t VALUES (1, 10, 'a'), (2, 1, 'x'), (1, 20, 'b'), (2, 2, 'y'), (2, 3, 'z')",
        &[["1", "20", "b"], ["2", "3", "z"]],
    );
    // more rows than one chunk has
    check(
        "INSERT INTO t SELECT 1 + i % 2, i, 'n' || i FROM range(1, 5001) r(i) ON CONFLICT DO UPDATE SET v = excluded.v",
        &[["1", "5000", "old"], ["2", "4999", "n1"]],
    );
}

#[test]
fn updates_that_read_the_row_add_up() {
    check(
        "INSERT INTO t SELECT 1, 1, '' FROM range(5000) ON CONFLICT (k) DO UPDATE SET v = t.v + excluded.v",
        &[["1", "5000", "old"]],
    );
    // a key that is new: its first row goes in, and the others update it
    check(
        "INSERT INTO t VALUES (2, 5, 'a'), (2, 6, 'b'), (1, 7, 'c'), (2, 8, 'd') \
         ON CONFLICT (k) DO UPDATE SET v = t.v + excluded.v, s = t.s || excluded.s",
        &[["1", "7", "oldc"], ["2", "19", "abd"]],
    );
}

#[test]
fn a_condition_is_checked_for_each_row() {
    check(
        "INSERT INTO t VALUES (1, 5, ''), (1, 3, ''), (1, 9, ''), (1, 4, '') \
         ON CONFLICT (k) DO UPDATE SET v = excluded.v WHERE excluded.v > t.v",
        &[["1", "9", "old"]],
    );
    // the new value isn't calculated for the rows that the condition leaves out
    check(
        "INSERT INTO t VALUES (1, 5, 'x'), (1, 6, '7') \
         ON CONFLICT (k) DO UPDATE SET v = excluded.s::INTEGER WHERE excluded.v = 6",
        &[["1", "7", "old"]],
    );
}

#[test]
fn a_changed_row_is_counted_and_returned_once() {
    let mut c = connection();
    rows(&mut c, "CREATE TABLE t (k INTEGER PRIMARY KEY, v INTEGER)");
    rows(&mut c, "INSERT INTO t VALUES (1, 0)");
    let insert =
        "INSERT INTO t VALUES (2, 1), (1, 1), (2, 1), (1, 1) ON CONFLICT (k) DO UPDATE SET v = t.v + excluded.v";
    assert_eq!(rows(&mut c, insert), [["2"]]);
    assert_eq!(
        rows(&mut c, &format!("{insert} RETURNING k, v")),
        [["2", "4"], ["1", "4"]]
    );
}

#[test]
fn nothing_changes_for_do_nothing_and_null_keys() {
    check(
        "INSERT INTO t VALUES (1, 5, ''), (2, 1, 'a'), (2, 2, 'b') ON CONFLICT DO NOTHING",
        &[["1", "0", "old"], ["2", "1", "a"]],
    );
    let mut c = connection();
    rows(&mut c, "CREATE TABLE u (k INTEGER UNIQUE, v INTEGER)");
    rows(
        &mut c,
        "INSERT INTO u VALUES (NULL, 1), (NULL, 2) ON CONFLICT (k) DO UPDATE SET v = excluded.v",
    );
    assert_eq!(rows(&mut c, "SELECT v FROM u ORDER BY v"), [["1"], ["2"]]);
}

#[test]
fn a_key_that_changes_between_its_rows_is_an_error() {
    let mut c = connection();
    rows(&mut c, "CREATE TABLE t (k INTEGER PRIMARY KEY, v INTEGER)");
    rows(&mut c, "INSERT INTO t VALUES (1, 0)");
    let error = c
        .query("INSERT INTO t VALUES (1, 1), (1, 2) ON CONFLICT (k) DO UPDATE SET k = excluded.k + 10")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("cannot change the columns of the conflict target"),
        "{error}"
    );
    assert_eq!(rows(&mut c, "FROM t"), [["1", "0"]]);
    // the same key is no change, and neither is another one for a key that comes once
    rows(
        &mut c,
        "INSERT INTO t VALUES (1, 1), (1, 2) ON CONFLICT (k) DO UPDATE SET k = excluded.k, v = excluded.v",
    );
    rows(
        &mut c,
        "INSERT INTO t VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET k = excluded.k + 10",
    );
    assert_eq!(rows(&mut c, "FROM t"), [["11", "2"]]);
}

#[test]
fn some_rows_of_many_chunks_change() {
    for (key, set) in [
        ("", "t = excluded.t"),
        (", UNIQUE (u)", "t = excluded.t, u = excluded.u"),
    ] {
        let mut connection = connection();
        for sql in [
            format!("CREATE TABLE w (k INTEGER PRIMARY KEY, t VARCHAR, u INTEGER, l INTEGER[]{key})"),
            "INSERT INTO w SELECT i, CASE WHEN i % 5 > 0 THEN 'a text that is not short ' || i END, i, [i, NULL] FROM \
             range(7000) r(i)"
                .to_string(),
            // every third row of the first 6000, the last 500 and 200 new ones; in the chunk from 4096 on also none
            format!(
                "INSERT INTO w SELECT i, CASE WHEN i % 7 > 0 THEN 'another text, for the row ' || i END, 10000 + i, NULL \
                 FROM range(7200) r(i) WHERE (i < 4000 AND i % 3 = 0) OR i >= 6500 ORDER BY i % 11, i \
                 ON CONFLICT (k) DO UPDATE SET {set}"
            ),
        ] {
            rows(&mut connection, &sql);
        }
        let new = "((k < 4000 AND k % 3 = 0) OR k >= 6500)";
        let moved = if key.is_empty() { "k >= 7000" } else { new };
        let wrong = format!(
            "SELECT count(*), count(*) FILTER (WHERE t IS DISTINCT FROM CASE WHEN {new} THEN CASE WHEN k % 7 > 0 THEN \
             'another text, for the row ' || k END WHEN k % 5 > 0 THEN 'a text that is not short ' || k END), count(*) \
             FILTER (WHERE u <> CASE WHEN {moved} THEN 10000 + k ELSE k END), count(*) FILTER (WHERE l IS DISTINCT FROM \
             CASE WHEN k < 7000 THEN [k, NULL] END), count(DISTINCT k) FROM w"
        );
        assert_eq!(
            rows(&mut connection, &wrong),
            [["7200", "0", "0", "0", "7200"]],
            "{set}"
        );
        // the index finds them where they are now
        for k in [0, 3, 4, 3999, 4500, 6500, 7199] {
            let found = rows(&mut connection, &format!("SELECT k FROM w WHERE k = {k}"));
            assert_eq!(found, [[k.to_string()]], "{set}");
        }
    }
}
