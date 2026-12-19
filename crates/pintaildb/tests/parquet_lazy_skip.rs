//! A filter that keeps no row of most batches: the other columns pass over those batches without reading them, whole
//! pages from their headers where a run of such batches covers them, in every codec. The rows kept are those a filter
//! over every row keeps.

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
fn selective_filters_pass_over_the_other_columns() {
    let directory = std::env::temp_dir().join(format!("pintail-parquet-lazy-skip-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    // `k` is large at a few rows only: alone in a batch, at the ends of batches, pages and row groups, and in runs
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i AS id, \
         CASE WHEN i IN (5, 2047, 2048, 40000, 59999, 60000, 60001, 123457, 179999, 249999) \
           OR i BETWEEN 200000 AND 200100 THEN 1000 + i ELSE i % 997 END AS k, \
         'item_' || (i * 31 % 99991) AS s, 'c' || (i % 7) AS c, \
         CASE WHEN i % 5 = 0 THEN NULL ELSE i % 100 END AS n, i / 3.0 AS d, make_timestamp(i * 1000003) AS ts, i % 2 = 0 AS b, \
         CASE WHEN i % 3 = 0 THEN NULL ELSE 'x' || i END AS ns FROM range(250000) r(i)",
    );
    // the rows placed above, and no other: nearly every batch keeps none
    assert_eq!(
        rows(&mut connection, "SELECT count(*) FROM t WHERE k >= 1000"),
        [["111"]]
    );
    assert_eq!(
        rows(
            &mut connection,
            "SELECT count(*) FROM t WHERE k BETWEEN 201000 AND 201050"
        ),
        [["51"]]
    );
    for (name, options) in [
        ("default", ""),
        ("snappy_small", ", DATA_PAGE_SIZE_LIMIT 4096"),
        ("zstd_small", ", COMPRESSION zstd, DATA_PAGE_SIZE_LIMIT 4096"),
        ("uncompressed", ", COMPRESSION uncompressed, DATA_PAGE_SIZE_LIMIT 8192"),
        (
            "v2_zstd",
            ", PARQUET_VERSION 'V2', COMPRESSION zstd, DATA_PAGE_SIZE_LIMIT 8192",
        ),
    ] {
        let path = directory.join(format!("{name}.parquet"));
        let file = path.to_str().unwrap();
        rows(
            &mut connection,
            &format!("COPY t TO '{file}' (ROW_GROUP_SIZE 60000{options})"),
        );
        for threads in [1, 4] {
            rows(&mut connection, &format!("SET threads = {threads}"));
            for filter in [
                "k >= 1000",
                "k >= 1000 AND c = 'c3'",
                "k >= 1000 AND n IS NULL",
                "c = 'c1' AND k >= 1000",
                "k = 1005",
                "k > 1000000",
                "k BETWEEN 201000 AND 201050",
            ] {
                let of = |from: &str| format!("SELECT * FROM {from} WHERE {filter} ORDER BY id");
                assert_eq!(
                    rows(&mut connection, &of(&format!("read_parquet('{file}')"))),
                    rows(&mut connection, &of("t")),
                    "{filter}: {name}, {threads} threads"
                );
            }
            // the Top-N of the rows a filter keeps, and an aggregate over them
            let top = |from: &str| format!("SELECT * FROM {from} WHERE k >= 1000 ORDER BY ALL LIMIT 7");
            assert_eq!(
                rows(&mut connection, &top(&format!("read_parquet('{file}')"))),
                rows(&mut connection, &top("t")),
                "top: {name}, {threads} threads"
            );
            let sums = |from: &str| {
                format!(
                    "SELECT count(*), sum(hash(s)), sum(hash(ns)), sum(n), sum(hash(d)) FROM {from} WHERE k >= 1000"
                )
            };
            assert_eq!(
                rows(&mut connection, &sums(&format!("read_parquet('{file}')"))),
                rows(&mut connection, &sums("t")),
                "sums: {name}, {threads} threads"
            );
        }
    }
    std::fs::remove_dir_all(&directory).ok();
}
