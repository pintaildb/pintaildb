//! A join or a filter whose output comes a few rows at a time has them held back and passed on together, a vector's
//! worth at a time (the cache of `CachingPhysicalOperator`). The operators above must see the same rows in the same
//! order as without it: small chunks, and large ones after them, on one thread and on several, under a LIMIT, with
//! a LIST column (which is not held back), and into an aggregate. The expected rows are worked out here from the
//! formulas that fill the tables.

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

fn connection(threads: usize) -> Connection {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE TABLE big AS SELECT i, i % 1000 AS k, 'v' || (i % 13) AS s FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    connection
        .query("CREATE TABLE dim AS SELECT k, 'n' || (k % 7) AS name, [k, k + 1] AS tags FROM range(1000) r(k)")
        .unwrap();
    connection.query(&format!("SET threads = {threads}")).unwrap();
    connection
}

/// The rows of `big` a join keeps: a few of each vector, then from `all_from` on, every one.
fn joined(all_from: i64) -> impl Iterator<Item = i64> {
    (0..ROWS).filter(move |&i| (i % 7 == 0 && i % 1000 < 40) || i >= all_from)
}

#[test]
fn joins_and_filters_pass_on_their_rows_in_order() {
    for threads in [1, 4] {
        let mut connection = connection(threads);

        // few rows of each probe chunk, then from the middle on every row: the rows held back go on before the
        // large chunks
        let all_from = 150_000;
        let got = rows(
            &mut connection,
            &format!(
                "SELECT i, s, name FROM big JOIN dim USING (k) \
                 WHERE (i % 7 = 0 AND dim.k < 40) OR i >= {all_from}"
            ),
        );
        let want: Vec<Vec<String>> = joined(all_from)
            .map(|i| vec![i.to_string(), format!("v{}", i % 13), format!("n{}", i % 1000 % 7)])
            .collect();
        assert_eq!(got.len(), want.len(), "threads {threads}");
        assert!(
            got == want,
            "threads {threads}: the joined rows differ or are out of order"
        );

        // a LIST column: not held back
        let got = rows(
            &mut connection,
            "SELECT i, tags FROM big JOIN dim USING (k) WHERE i % 7 = 0 AND dim.k < 40",
        );
        let want: Vec<Vec<String>> = joined(ROWS)
            .map(|i| vec![i.to_string(), format!("[{}, {}]", i % 1000, i % 1000 + 1)])
            .collect();
        assert!(
            got == want,
            "threads {threads}: the rows with a LIST differ or are out of order"
        );

        // a filter the scan doesn't take, of two columns
        let got = rows(&mut connection, "SELECT i, s FROM big WHERE i % 37 = 0 OR k = 3");
        let want: Vec<Vec<String>> = (0..ROWS)
            .filter(|i| i % 37 == 0 || i % 1000 == 3)
            .map(|i| vec![i.to_string(), format!("v{}", i % 13)])
            .collect();
        assert!(
            got == want,
            "threads {threads}: the filtered rows differ or are out of order"
        );

        // a LIMIT above: the first rows
        let got = rows(
            &mut connection,
            "SELECT i FROM big JOIN dim USING (k) WHERE i % 7 = 0 AND dim.k < 40 LIMIT 5",
        );
        let want: Vec<Vec<String>> = joined(ROWS).take(5).map(|i| vec![i.to_string()]).collect();
        assert_eq!(got, want, "threads {threads}");

        // into an aggregate
        let got = rows(
            &mut connection,
            "SELECT name, count(*), sum(i) FROM big JOIN dim USING (k) \
             WHERE i % 7 = 0 AND dim.k < 40 GROUP BY name ORDER BY name",
        );
        let mut groups = std::collections::BTreeMap::<String, (i64, i64)>::new();
        for i in joined(ROWS) {
            let group = groups.entry(format!("n{}", i % 1000 % 7)).or_default();
            group.0 += 1;
            group.1 += i;
        }
        let want: Vec<Vec<String>> = groups
            .into_iter()
            .map(|(name, (count, sum))| vec![name, count.to_string(), sum.to_string()])
            .collect();
        assert_eq!(got, want, "threads {threads}");
    }
}
