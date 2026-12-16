//! A GROUP BY of small integer ranges keeps its groups either by slot or in tables: by slot for one group column, and
//! for several as the first chunk it sinks says (few slots go to tables), the same for every thread. Whichever it
//! takes, and whatever the rows that come later, the groups and their sums are those the same aggregates give as
//! window functions over the rows, on one thread and on several.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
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
        .collect();
    rows.sort();
    rows
}

#[test]
fn groups_by_slot_or_in_tables_agree_with_windows() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // few groups in the first rows and many after them; many first and few after; few throughout, of two columns as
    // TPC-H Q1 groups (some hundreds of slots, four of them used)
    for (name, key) in [
        ("few_first", "CASE WHEN i < 50000 THEN i % 3 ELSE i % 900 END"),
        ("many_first", "CASE WHEN i < 50000 THEN i % 900 ELSE i % 3 END"),
        ("few", "i % 4"),
    ] {
        rows(
            &mut connection,
            &format!(
                "CREATE TABLE {name} AS SELECT ({key})::INTEGER AS k, (i % 5 + 70)::UTINYINT AS a, \
                   (i % 2 + 79)::UTINYINT AS b, i::BIGINT AS v, (i % 100)::DECIMAL(15, 2) AS q, i * 0.25 AS d \
                 FROM range(300000) r(i)"
            ),
        );
    }
    for threads in [1, 8] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for name in ["few_first", "many_first", "few"] {
            for (aggregate, window) in [
                (
                    format!("SELECT k, sum(v), avg(d), count(*), sum(q) FROM {name} GROUP BY k"),
                    format!(
                        "SELECT DISTINCT k, sum(v) OVER w, avg(d) OVER w, count(*) OVER w, sum(q) OVER w FROM {name} \
                           WINDOW w AS (PARTITION BY k)"
                    ),
                ),
                // two columns: the first rows' slots say whether the groups go to tables
                (
                    format!("SELECT k, a, sum(v), count(*), sum(q) FROM {name} GROUP BY k, a"),
                    format!(
                        "SELECT DISTINCT k, a, sum(v) OVER w, count(*) OVER w, sum(q) OVER w FROM {name} \
                           WINDOW w AS (PARTITION BY k, a)"
                    ),
                ),
                (
                    format!("SELECT a, b, sum(q), avg(q), sum(v), count(*) FROM {name} WHERE a <> 72 GROUP BY a, b"),
                    format!(
                        "SELECT DISTINCT a, b, sum(q) OVER w, avg(q) OVER w, sum(v) OVER w, count(*) OVER w \
                           FROM {name} WHERE a <> 72 WINDOW w AS (PARTITION BY a, b)"
                    ),
                ),
            ] {
                assert_eq!(
                    rows(&mut connection, &aggregate),
                    rows(&mut connection, &window),
                    "{threads} threads: {aggregate}"
                );
            }
        }
    }
}
