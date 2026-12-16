//! A join whose build side is large enough for its keys to be compressed (`CompressComparisonJoin`) compares them
//! in their smaller type, and still gives the scan below its probe side a filter of them, of that type. Its rows
//! are those of the same join on `k + 0`, which no filter reaches, also where the keys take an offset to fit.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect()
}

fn plan(connection: &mut Connection, sql: &str) -> String {
    rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat()
}

#[test]
fn compressed_join_keys_keep_their_filter() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    // keys from `first` on: BIGINTs that fit an INTEGER as they are, and ones that only fit with an offset
    for first in [0i64, 5_000_000_000] {
        rows(
            &mut c,
            &format!("CREATE OR REPLACE TABLE probe AS SELECT {first} + i // 2 AS k, i AS v FROM range(4000000) r(i)"),
        );
        rows(
            &mut c,
            &format!("CREATE OR REPLACE TABLE build AS SELECT {first} + i * 13 AS k, i AS w FROM range(1200000) r(i)"),
        );
        for threads in [1, 8] {
            rows(&mut c, &format!("SET threads = {threads}"));
            let query = |key: &str| {
                // the whole build side, whose estimate is large enough for its keys to be compressed
                format!("SELECT count(*), sum(v), sum(w) FROM probe JOIN build ON {key} = build.k")
            };
            let filtered = rows(&mut c, &query("probe.k"));
            let unfiltered = rows(&mut c, &query("probe.k + 0"));
            assert_eq!(filtered, unfiltered, "keys from {first} on {threads} threads");
            assert_ne!(filtered[0][0], "0");
            if first == 0 {
                let explained = plan(&mut c, &query("probe.k"));
                assert!(
                    explained.contains("IN PRF(") || explained.contains("IN BF("),
                    "no filter on the probe scan:\n{explained}"
                );
            }
        }
    }
}
