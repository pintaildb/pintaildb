//! Scans of Parquet files that read some of the files' columns, which emit only those: each query gives what the
//! same query of a table with the same rows gives, whichever columns its filters, groups, joins and virtual columns
//! read. Groups of string columns, which the files store as dictionaries, come out the same over many row groups.

use pintaildb::{Connection, Database};

fn rows(conn: &mut Connection, sql: &str) -> Vec<String> {
    let result = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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
fn scans_of_some_columns_match_tables() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb_columns_read_{}.parquet", std::process::id()));
    conn.query(
        "CREATE TABLE t AS SELECT i AS a, i % 7 AS b, i % 13 AS c, \
         CASE WHEN i % 11 = 0 THEN NULL ELSE 'mode ' || (i % 5) END AS s, \
         'kind ' || (i % 3) AS k, (i * 3)::DECIMAL(12, 2) AS d, 'unread ' || i AS u, i::DOUBLE / 7 AS x \
         FROM range(50000) r(i)",
    )
    .unwrap();
    conn.query(&format!(
        "COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 4000)",
        path.display()
    ))
    .unwrap();
    let scan = format!("read_parquet('{}')", path.display());
    let queries = [
        "SELECT sum(a) FROM {}",
        "SELECT count(*) FROM {}",
        "SELECT b, count(*), sum(d) FROM {} WHERE c > 5 GROUP BY b ORDER BY b",
        "SELECT s, count(*), avg(d) FROM {} GROUP BY s ORDER BY s NULLS FIRST",
        "SELECT s, k, count(*), min(a) FROM {} GROUP BY s, k ORDER BY s NULLS FIRST, k",
        "SELECT s, count(*) FROM {} WHERE b = 3 GROUP BY s ORDER BY s NULLS FIRST",
        "SELECT a, x FROM {} WHERE c = 4 AND a < 400 ORDER BY a",
        "SELECT a FROM {} ORDER BY c DESC, a LIMIT 5",
        "SELECT count(*) FROM {} WHERE s IS NULL",
        "SELECT sum(l.a), count(*) FROM {} l JOIN (SELECT b, min(c) AS m FROM {} GROUP BY b) r ON l.b = r.b \
         WHERE l.c = r.m",
        "SELECT count(*), sum(a) FROM (SELECT a FROM {} WHERE b = 1 UNION ALL SELECT c FROM {} WHERE b = 2)",
        "SELECT upper(s), sum(c) FROM {} GROUP BY ALL ORDER BY 1 NULLS FIRST",
    ];
    for threads in [1, 4] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for query in queries {
            let of_file = query.replace("{}", &scan);
            let of_table = query.replace("{}", "t");
            assert_eq!(
                rows(&mut conn, &of_file),
                rows(&mut conn, &of_table),
                "{query} with {threads} threads"
            );
        }
        // the virtual columns of a scan that reads one column of the files
        assert_eq!(
            rows(
                &mut conn,
                &format!(
                    "SELECT count(DISTINCT filename), min(file_row_number), max(file_row_number), sum(a) \
                     FROM read_parquet('{}', filename = true, file_row_number = true) WHERE b = 2",
                    path.display()
                )
            ),
            [format!("1,2,49996,{}", (0..50000).filter(|i| i % 7 == 2).sum::<i64>())]
        );
    }
    let _ = std::fs::remove_file(&path);
}

/// Groups of dictionary columns found by what earlier chunks of the same row group found: the same as those of a
/// table, also where a row group brings entries the chunks before had not, a group's rows are NULL, and there are
/// more groups than a byte holds.
#[test]
fn dictionary_groups_match_tables() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb_dictionary_groups_{}.parquet", std::process::id()));
    // entries that first appear late in a row group, and a column of 300 entries
    conn.query(
        "CREATE TABLE t AS SELECT i AS a, \
         CASE WHEN i % 9 = 0 THEN NULL WHEN i % 20000 > 15000 THEN 'late ' || (i % 3) ELSE 'early ' || (i % 4) END AS s, \
         'many ' || (i % 300) AS m, 'k' || (i % 2) AS k FROM range(120000) r(i)",
    )
    .unwrap();
    conn.query(&format!(
        "COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 20000)",
        path.display()
    ))
    .unwrap();
    let scan = format!("read_parquet('{}')", path.display());
    let queries = [
        "SELECT s, count(*), sum(a) FROM {} GROUP BY s ORDER BY s NULLS FIRST",
        "SELECT s, k, count(*), sum(a) FROM {} GROUP BY s, k ORDER BY s NULLS FIRST, k",
        "SELECT m, count(*), sum(a) FROM {} GROUP BY m ORDER BY m",
        "SELECT m, s, count(*) FROM {} GROUP BY m, s ORDER BY m, s NULLS FIRST",
    ];
    for threads in [1, 3] {
        conn.query(&format!("SET threads = {threads}")).unwrap();
        for query in queries {
            let of_file = query.replace("{}", &scan);
            let of_table = query.replace("{}", "t");
            assert_eq!(
                rows(&mut conn, &of_file),
                rows(&mut conn, &of_table),
                "{query} with {threads} threads"
            );
        }
    }
    let _ = std::fs::remove_file(&path);
}
