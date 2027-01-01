//! `substring` of a constant range at the start of the strings, which has a loop of its own, gives what the loop for any
//! range does.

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

#[test]
fn constant_ranges_equal_ranges_of_columns() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // strings of 0 to 20 characters, with one of two to four bytes at each place or none, and NULLs
    rows(
        &mut connection,
        "CREATE TABLE texts AS SELECT CASE WHEN n % 50 = 49 THEN NULL ELSE \
         left('abcdefghijklmnopqrst', place) || wide || left('ABCDEFGHIJKLMNOPQRST', length - place) END AS s, n FROM \
         (SELECT *, row_number() OVER () AS n FROM range(21) l(length), range(21) p(place), \
         (VALUES (''), ('é'), ('漢'), ('🦆')) w(wide) WHERE place <= length)",
    );
    for offset in 1..=14 {
        for length in 1..=14 {
            let differ = rows(
                &mut connection,
                &format!(
                    "SELECT s, substring(s, {offset}, {length}), substring(s, o, l) FROM \
                     (SELECT s, {offset} + n * 0 AS o, {length} + n * 0 AS l FROM texts) \
                     WHERE substring(s, {offset}, {length}) IS DISTINCT FROM substring(s, o, l)"
                ),
            );
            assert!(differ.is_empty(), "{offset}, {length}: {differ:?}");
        }
    }
    let known = rows(
        &mut connection,
        "SELECT substring(s, 1, 2), substring(s, 3, 9), substring(s, 13, 1), substring(s, 12, 1) FROM \
         (VALUES ('30-114-968-4951'), ('🦆🦆🦆🦆🦆🦆🦆🦆🦆🦆🦆🦆'), ('x'), (NULL)) t(s)",
    );
    assert_eq!(
        known,
        [
            ["30", "-114-968-", "9", "4"].map(String::from),
            ["🦆🦆", "🦆🦆🦆🦆🦆🦆🦆🦆🦆", "", "🦆"].map(String::from),
            ["x", "", "", ""].map(String::from),
            ["NULL", "NULL", "NULL", "NULL"].map(String::from),
        ]
    );
}

/// A filter on the start of texts with a collation compares by the collation, also in a list long enough for a join
/// and read by two parts of a query.
#[test]
fn filters_on_the_start_keep_the_collation() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE names AS SELECT i AS id, (['Ab', 'aB', 'éa', 'Éa', 'ea', 'zz', 'cd', 'CD'])[1 + i % 8] || '-' || i AS plain \
         FROM range(8000) t(i)",
    );
    rows(
        &mut connection,
        "CREATE TABLE collated (id BIGINT, name VARCHAR COLLATE NOCASE)",
    );
    rows(&mut connection, "INSERT INTO collated FROM names");
    let list = "('ab', 'ÉA', 'cd', 'q1', 'q2', 'q3', 'q4')";
    let query = |disabled: &str, connection: &mut Connection| {
        rows(connection, &format!("SET disabled_optimizers = '{disabled}'"));
        rows(
            connection,
            &format!(
                "SELECT count(*), min(id), (SELECT count(*) FROM collated WHERE id > 100 AND substring(name, 1, 2) IN {list}) \
                 FROM collated WHERE substring(name, 1, 2) IN {list}"
            ),
        )
    };
    let shared = query("", &mut connection);
    assert_eq!(shared, query("common_subplan,in_clause", &mut connection));
    let expected = rows(
        &mut connection,
        "SELECT count(*), min(id), count(*) FILTER (id > 100) FROM names WHERE lower(left(plain, 2)) IN ('ab', 'éa', 'cd')",
    );
    assert_eq!(shared, expected);
}
