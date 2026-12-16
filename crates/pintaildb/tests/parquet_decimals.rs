//! DECIMAL columns of Parquet files, which a scan reads at the width the file stores them in (INT32, INT64, or
//! bytes): their values, NULLs and filters come back as they were written, whatever that width.

use pintaildb::Database;

fn rows(conn: &mut pintaildb::Connection, sql: &str) -> Vec<String> {
    let result = conn.query(sql).unwrap();
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

#[test]
fn decimals_of_every_stored_width_read_back() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb_decimals_{}.parquet", std::process::id()));
    let values = "SELECT i, \
                  CASE WHEN i % 11 = 0 THEN NULL ELSE (i - 5000) / 10 END::DECIMAL(4, 1) AS d4, \
                  ((i - 5000) * 123.456)::DECIMAL(9, 3) AS d9, \
                  CASE WHEN i % 13 = 0 THEN NULL ELSE (i - 5000) * 12345678901.234 END::DECIMAL(18, 3) AS d18, \
                  ((i - 5000) * 1234567890123456789.12)::DECIMAL(38, 2) AS d38 \
                  FROM range(10000) t(i)";
    conn.query(&format!("CREATE TABLE expected AS {values}")).unwrap();
    conn.query(&format!(
        "COPY expected TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 3000)",
        path.display()
    ))
    .unwrap();
    let scan = format!("read_parquet('{}')", path.display());
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        // every row as it was written
        assert_eq!(
            rows(
                &mut conn,
                &format!("SELECT count(*) FROM (FROM expected EXCEPT ALL FROM {scan})")
            ),
            ["0"]
        );
        assert_eq!(
            rows(
                &mut conn,
                &format!("SELECT count(*) FROM (FROM {scan} EXCEPT ALL FROM expected)")
            ),
            ["0"]
        );
        // the types the file declares
        assert_eq!(
            rows(
                &mut conn,
                &format!("SELECT typeof(d4), typeof(d9), typeof(d18), typeof(d38) FROM {scan} LIMIT 1")
            ),
            ["DECIMAL(4,1),DECIMAL(9,3),DECIMAL(18,3),DECIMAL(38,2)"]
        );
        // sums, NULLs and filters on each
        assert_eq!(
            rows(
                &mut conn,
                &format!("SELECT sum(d4), count(d4), sum(d9), sum(d18), count(d18), sum(d38) FROM {scan}")
            ),
            rows(
                &mut conn,
                "SELECT sum(d4), count(d4), sum(d9), sum(d18), count(d18), sum(d38) FROM expected"
            )
        );
        assert_eq!(
            rows(
                &mut conn,
                &format!("SELECT count(*) FROM {scan} WHERE d18 > 0 AND d4 < 100")
            ),
            rows(&mut conn, "SELECT count(*) FROM expected WHERE d18 > 0 AND d4 < 100")
        );
    }
    let _ = std::fs::remove_file(&path);
}
