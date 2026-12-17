//! Parquet columns with long runs of NULL (a column that is NULL in every row, one NULL in most rows, blocks of NULL
//! between blocks of values) read back as they were written, whole and through a filter on another column.

use pintaildb::{Connection, Database};

fn one(conn: &mut Connection, sql: &str) -> String {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn runs_of_null_read_back_as_written() {
    let file = std::env::temp_dir().join(format!("pintaildb_null_runs_{}.parquet", std::process::id()));
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT i,
           CAST(NULL AS BIGINT) AS all_null,
           CASE WHEN hash(i) % 4 = 0 THEN i % 260 END AS mostly_null,
           CASE WHEN (i // 3000) % 2 = 1 THEN i END AS blocks,
           CASE WHEN i < 100 OR i >= 290000 THEN i % 7 END AS ends,
           CASE WHEN (i // 5000) % 3 = 0 THEN 'v' || (i % 50) END AS strings,
           CASE WHEN (i // 7000) % 2 = 0 THEN i % 2 = 0 END AS flags,
           CASE WHEN (i // 4000) % 2 = 0 THEN i / 3.0 END AS doubles
         FROM range(300000) r(i)",
    )
    .unwrap();
    let path = file.to_str().unwrap();
    for options in [
        "",
        ", ROW_GROUP_SIZE 50000",
        ", COMPRESSION uncompressed, DICTIONARY_SIZE_LIMIT 1",
    ] {
        conn.query(&format!("COPY t TO '{path}' (FORMAT parquet{options})"))
            .unwrap();
        for threads in [1, 4] {
            conn.query(&format!("SET threads = {threads}")).unwrap();
            let read = format!("read_parquet('{path}')");
            assert_eq!(
                one(
                    &mut conn,
                    &format!("SELECT count(*) FROM (SELECT * FROM t EXCEPT ALL SELECT * FROM {read})")
                ),
                "0",
                "{options}"
            );
            assert_eq!(
                one(&mut conn, &format!("SELECT count(*) FROM {read}")),
                "300000",
                "{options}"
            );
            for column in [
                "all_null",
                "mostly_null",
                "blocks",
                "ends",
                "strings",
                "flags",
                "doubles",
            ] {
                let of = |from: &str| {
                    format!("SELECT count({column}) || '/' || coalesce(sum(hash({column})), 0) FROM {from}")
                };
                assert_eq!(
                    one(&mut conn, &of(&read)),
                    one(&mut conn, &of("t")),
                    "{column} {options}"
                );
                // through a filter on another column, which keeps some rows of each batch
                let kept = |from: &str| {
                    format!(
                        "SELECT count({column}) || '/' || coalesce(sum(hash({column})), 0) FROM {from} \
                         WHERE i % 3 = 1 OR i BETWEEN 2900 AND 3100"
                    )
                };
                assert_eq!(
                    one(&mut conn, &kept(&read)),
                    one(&mut conn, &kept("t")),
                    "{column} kept {options}"
                );
            }
        }
    }
    let _ = std::fs::remove_file(&file);
}
