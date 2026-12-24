//! A filtered scan of a table in a file lets go of a column once nothing reads it any more: the same rows and values as of
//! a table in memory, whichever columns the filter's parts share with each other and with the output.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| format!("{:?}", result.value(column, row)))
                .collect()
        })
        .collect()
}

#[test]
fn the_same_as_in_memory() {
    let file = std::env::temp_dir().join(format!("pintaildb-scan-columns-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i, (i * 7919 % 1000)::INTEGER AS a, (i * 104729 % 1000)::BIGINT AS b, \
                 CASE WHEN i % 13 = 0 THEN NULL ELSE (i * 31 % 100)::DOUBLE END AS c, \
                 CASE WHEN i % 17 = 0 THEN NULL ELSE 'name ' || i % 50 END AS s, \
                 CASE i // 2048 % 3 WHEN 0 THEN i % 2 * 2 WHEN 1 THEN 1 ELSE i % 3 END AS v, \
                 CASE WHEN i % 11 = 0 THEN NULL ELSE i * 37 % 1000 END::SMALLINT AS n, (i // 700 % 5)::TINYINT AS w, \
                 (i % 32768)::INTEGER AS m, ((i % 3 - 1) * 9000000000000000000 + i)::BIGINT AS g, \
                 ((i * 37 % 2001 - 1000) / 100)::DECIMAL(9,2) AS e, \
                 CASE WHEN i * 7919 % 1000 >= 990 OR i * 37 % 1000 >= 990 THEN 'none' ELSE i::VARCHAR END AS z, \
                 CASE WHEN i % 1000 <> 1 THEN i * 37 % 100000 END::INTEGER AS few, \
                 CASE WHEN i // 500 % 7 <> 0 THEN i * 37 % 100000 - 50000 END::BIGINT AS blocks, \
                 sqrt(i) AS r, CASE WHEN i % 7 <> 0 THEN sin(i) * i END AS q, \
                 CASE WHEN i // 500 % 7 <> 0 THEN cos(i) END::FLOAT AS f \
             FROM range(150000) r(i)",
        )
        .unwrap();
    connection
        .query("CREATE TABLE keys AS SELECT (i * 3)::INTEGER AS k FROM range(20) r(i)")
        .unwrap();
    connection
        .query(&format!("ATTACH '{}' AS stored", file.display()))
        .unwrap();
    connection.query("CREATE TABLE stored.t AS FROM t").unwrap();
    connection.query("CHECKPOINT stored").unwrap();
    let codecs = "SELECT string_agg(DISTINCT column_name || ' ' || compression, ', ' ORDER BY column_name || ' ' || compression) \
                  FROM pragma_storage_info('stored.t') \
                  WHERE column_name IN ('f', 'q', 'r') AND segment_type <> 'VALIDITY'";
    let codecs = connection.query(codecs).unwrap().value(0, 0).try_to_string().unwrap();
    assert_eq!(codecs, "f ALPRD, q ALPRD, r ALPRD");

    let filters = [
        "a < 990",
        "a < 990 AND b < 990",
        "a < 500 AND b >= 10 AND c < 90",
        // every row passes the first part, or none
        "a < 1000 AND b < 5",
        "a < 0 AND b < 990",
        // a column of a part of its own and of a later part
        "a < 990 AND b > 5 AND a < b",
        "a < 700 AND a + b < 900 AND b + c > 100",
        "a < 990 AND s LIKE '%4%'",
        "s IS NOT NULL AND c IS NOT NULL AND a <> 5",
        "a > 10 AND (b < 100 OR s = 'name 7')",
        "a IN (SELECT k FROM keys) AND b < 900",
        // of a vector's rows, the first part keeps none, all or some
        "v = 1 AND a < 990",
        "v = 1 AND a < 990 AND c < 90",
        "v = 1",
        // values past 64 bits when added up, in the rows left or only in those dropped
        "g > 0 AND a < 990",
        "g BETWEEN 0 AND 149999 AND a < 990",
        // ranges only: most rows left after each, few after the first or the second, NULLs, and runs of a value
        "n < 990 AND a < 990 AND b < 990",
        "a < 990 AND n BETWEEN 10 AND 20 AND b < 990 AND w <> 9",
        "a = 7 AND n < 990 AND b < 990",
        "w < 4 AND a < 990 AND n >= 10",
        "w = 2 AND n < 500",
        "n < 990 AND w >= 0 AND b < 900 AND c < 90",
        "a < 990 AND n < 990 AND b < 0",
        "n >= 0",
        // floats of many digits: most of them left, few, and with NULLs
        "r > 2.5 AND a < 990",
        "r BETWEEN 100 AND 101",
        "q > 0 AND f < 0.5 AND a < 990",
        // one row in 8 of the 16 vectors read at once, or of the 12 at the first row group's end, one fewer, one more
        "m < 4095 AND a < 990 AND b < 990",
        "m < 4096 AND a < 990 AND b < 990",
        "m < 4097 AND a < 990 AND b < 990",
        "m < 3072 AND a < 990",
        "m < 3073 AND a < 990",
        // the last rows of the table, which don't fill a vector
        "i > 149000 AND a < 990 AND b < 990",
        // a cast that fails on the rows that the ranges drop
        "a < 990 AND n < 990 AND z::INTEGER % 2 = 0",
        "m < 4000 AND a < 990 AND n < 990 AND z::INTEGER % 2 = 0",
        // NULLs in a part of its own, and in one that takes them
        "c < 90 AND a < 990",
        "a < 990 AND (c IS NULL OR c < 50)",
        "t.rowid >= 1000 AND a < 990 AND b < 900",
        "a < 990 AND t.rowid % 7 = 3",
    ];
    let outputs = [
        "count(*)",
        "count(*), sum(a)",
        "sum(b), min(s), max(s)",
        "sum(a), sum(b), sum(c), count(s), sum(i)",
        "sum(a + b), count(c)",
        "sum(rowid), count(v)",
        "sum(n), sum(w), count(n)",
        // columns that only sums read, that others read too, and sums past 64 bits
        "sum(a), avg(a), avg(b), sum(e), avg(e), sum(n), avg(n)",
        "sum(a), max(a), sum(b) FILTER (WHERE a > 500), sum(DISTINCT m)",
        // NULLs spread and in blocks
        "sum(few), avg(few), sum(blocks), avg(blocks), count(few), count(blocks)",
        "min(few), max(few), min(blocks), max(blocks), min(n), max(n), min(c), max(c), sum(n)",
        // floats of many digits
        "sum(r), avg(q), max(r), min(q), max(q), count(q), sum(f), max(f), count(f)",
        "sum(g), avg(g), sum(-a), sum(CASE WHEN a > 9 THEN b END)",
        "sum(a), count(a), sum(b), sum(a + b), sum(m), sum(m) FILTER (WHERE m > 9), sum(e), sum(e * 2)",
    ];
    let same = |connection: &mut Connection, query: &dyn Fn(&str) -> String| {
        let expected = rows(connection, &query("t"));
        assert_eq!(rows(connection, &query("stored.t")), expected, "{}", query("stored.t"));
    };
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for filter in filters {
            for output in outputs {
                same(&mut connection, &|t| {
                    format!("SELECT {output} FROM {t} t WHERE {filter}")
                });
            }
            same(&mut connection, &|t| {
                format!("SELECT rowid, i, b, s FROM {t} t WHERE {filter} ORDER BY i LIMIT 3000")
            });
            // the join makes a filter of its keys while the scan of `t` waits or runs; `a` is its key, `b` is not
            for output in ["count(*)", "sum(b), sum(k)", "sum(c), min(s), sum(t.rowid)"] {
                same(&mut connection, &|t| {
                    format!("SELECT {output} FROM {t} t JOIN keys ON t.a = keys.k WHERE {filter}")
                });
            }
        }
    }

    // and on rows that they leave
    for table in ["t", "stored.t"] {
        let query = format!("SELECT count(*) FROM {table} WHERE a < 990 AND b < 990 AND z::INTEGER % 2 = 0");
        assert!(connection.query(&query).is_err(), "{query}");
    }

    // rows that a transaction has deleted are gone for it, and for no other
    let mut other = database.connect().unwrap();
    connection.query("BEGIN").unwrap();
    connection
        .query("DELETE FROM stored.t WHERE i % 9 = 0 AND i < 5000")
        .unwrap();
    for filter in [
        "a < 990 AND b < 990",
        "n < 990 AND a < 990 AND c < 90",
        "m < 4096 AND a < 990",
    ] {
        for output in ["count(*)", "sum(a), sum(b), sum(i), count(n)"] {
            let left = format!("SELECT {output} FROM t WHERE {filter} AND NOT (i % 9 = 0 AND i < 5000)");
            let all = format!("SELECT {output} FROM t WHERE {filter}");
            let stored = format!("SELECT {output} FROM stored.t WHERE {filter}");
            let expected = (rows(&mut other, &left), rows(&mut other, &all));
            assert_ne!(expected.0, expected.1);
            assert_eq!(rows(&mut connection, &stored), expected.0, "{stored}");
            assert_eq!(rows(&mut other, &stored), expected.1, "{stored}");
        }
    }
    connection.query("ROLLBACK").unwrap();
    drop(other);

    // DELETE and UPDATE find their rows by row id, whether or not the filter's columns are written
    for change in [
        "DELETE FROM {t} WHERE a < 500 AND b >= 10 AND c < 50",
        "UPDATE {t} SET b = b + 1 WHERE a > 700 AND b < 900 AND c > 20",
        "UPDATE {t} SET s = 'new' WHERE v = 1 AND a < 900",
        "DELETE FROM {t} WHERE a IN (SELECT k FROM keys) AND b < 900",
        "DELETE FROM {t} WHERE rowid % 5 = 0 AND a < 990 AND s LIKE '%4%'",
    ] {
        same(&mut connection, &|t| change.replace("{t}", t));
        same(&mut connection, &|t| {
            format!("SELECT count(*), sum(i), sum(a), sum(b), sum(c), sum(v), count(s), min(s), max(s) FROM {t}")
        });
        for filter in ["a < 990 AND b < 990", "v = 1 AND a < 990 AND c < 90"] {
            same(&mut connection, &|t| {
                format!("SELECT count(*), sum(b) FROM {t} t WHERE {filter}")
            });
        }
    }
    drop(connection);
    let _ = std::fs::remove_file(&file);
}
