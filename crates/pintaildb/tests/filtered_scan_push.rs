//! On one thread, a filtered scan of a table in a database file passes each chunk on as it reads it, rather than
//! reading a whole row group first. The rows that reach the operators above must be the same: every row the filters
//! keep, in the order of the table, and a LIMIT that stops part of the way through a row group gives the first rows.
//! The table has three row groups; the expected values are worked out here from the formulas that fill it.

use pintaildb::{Connection, Database};

const ROWS: i64 = 300_000;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect()
}

/// `s` of row `i`: one of four letters, NULL for every 11th row.
fn letter(i: i64) -> Option<&'static str> {
    (i % 11 != 0).then_some(["a", "b", "c", "d"][(i % 4) as usize])
}

/// `d` of row `i`, in cents.
fn cents(i: i64) -> i64 {
    (i * 37) % 10_000
}

#[test]
fn one_thread_filtered_scan_gives_every_kept_row_in_order() {
    let directory = std::env::temp_dir().join(format!("pintail-filtered-scan-push-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("filtered_scan_push.db");
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "CREATE TABLE t AS SELECT i, CAST(((i * 37) % 10000) * 0.01 AS DECIMAL(12, 2)) AS d, \
                 CASE WHEN i % 11 = 0 THEN NULL ELSE ['a', 'b', 'c', 'd'][i % 4 + 1] END AS s \
                 FROM range({ROWS}) r(i)"
            ))
            .unwrap();
        connection.query("CHECKPOINT").unwrap();
    }
    let database = Database::open(&path, true).unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 1").unwrap();

    // a range filter across all three groups, grouped by a dictionary column
    let (low, high) = (1_000, 290_000);
    let mut want = std::collections::BTreeMap::<Option<&str>, (i64, i64, i64)>::new();
    for i in low..high {
        if cents(i) >= 2_500 {
            let entry = want.entry(letter(i)).or_default();
            entry.0 += 1;
            entry.1 += i;
            entry.2 += cents(i);
        }
    }
    let want: Vec<Vec<String>> = want
        .iter()
        .map(|(s, (count, sum, cents))| {
            vec![
                s.map_or("NULL".into(), String::from),
                count.to_string(),
                sum.to_string(),
                format!("{}.{:02}", cents / 100, cents % 100),
            ]
        })
        .collect();
    let grouped = format!(
        "SELECT s, count(*), sum(i), sum(d) FROM t WHERE i >= {low} AND i < {high} AND d >= 25 \
         GROUP BY s ORDER BY s NULLS FIRST"
    );
    assert_eq!(rows(&mut connection, &grouped), want);

    // the rows themselves, in the table's order
    let kept: Vec<Vec<String>> = (0..ROWS)
        .filter(|&i| cents(i) < 100)
        .map(|i| vec![i.to_string()])
        .collect();
    assert_eq!(rows(&mut connection, "SELECT i FROM t WHERE d < 1"), kept);

    // a LIMIT that stops within the first group, and one whose rows straddle the first two
    let first: Vec<Vec<String>> = kept.iter().take(5).cloned().collect();
    assert_eq!(rows(&mut connection, "SELECT i FROM t WHERE d < 1 LIMIT 5"), first);
    let at = kept
        .iter()
        .position(|row| row[0].parse::<i64>().unwrap() >= 122_880)
        .unwrap();
    let straddle: Vec<Vec<String>> = kept[at - 2..at + 2].to_vec();
    assert_eq!(
        rows(
            &mut connection,
            &format!("SELECT i FROM t WHERE d < 1 LIMIT 4 OFFSET {}", at - 2)
        ),
        straddle
    );

    // the same as more threads give
    connection.query("SET threads = 4").unwrap();
    assert_eq!(rows(&mut connection, &grouped), want);

    drop(connection);
    drop(database);
    let _ = std::fs::remove_dir_all(&directory);
}
