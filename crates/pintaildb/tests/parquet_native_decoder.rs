//! PintailDB's own Parquet page decoder (`parquet_native_decoder`) reads what the Arrow reader reads: files of every
//! type it decodes, with and without NULLs, dictionary and plain pages (and chunks that change from one to the
//! other), pages of both versions, several codecs and row group sizes, give the same rows and aggregates whether it
//! is on or off.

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
fn native_decoder_reads_what_arrow_reads() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT i AS id, \
         (i % 100)::TINYINT AS ti, (i % 30000)::SMALLINT AS si, (i * 7919 % 1000003)::INTEGER AS ii, \
         i * 1000000007 AS bi, (i % 200)::UTINYINT AS uti, (i % 60000)::USMALLINT AS usi, \
         (i * 3)::UINTEGER AS ui, (i * 5)::UBIGINT AS ubi, \
         CASE WHEN i % 9 = 0 THEN NULL ELSE (i % 50)::DECIMAL(4, 1) END AS d4, \
         (i * 13 % 100000)::DECIMAL(9, 2) AS d9, (i * 17)::DECIMAL(18, 3) AS d18, \
         CASE WHEN i % 4 = 0 THEN NULL ELSE i::DECIMAL(30, 2) END AS d30, \
         (i % 17)::FLOAT / 4 AS f, CASE WHEN i % 6 = 0 THEN NULL ELSE i::DOUBLE / 3 END AS x, \
         DATE '1992-01-01' + (i % 2500)::INTEGER AS dt, \
         CASE WHEN i % 5 = 0 THEN NULL ELSE i % 3 = 0 END AS b, i % 2 = 1 AS bb, \
         'mode ' || (i % 7) AS s, CASE WHEN i % 8 = 0 THEN NULL ELSE 'kind ' || (i % 3) END AS sn, \
         'unique comment ' || i || CASE WHEN i % 10 = 0 THEN ' ünïcødé ✓' ELSE '' END AS u, \
         CASE WHEN i % 3 = 0 THEN NULL ELSE 'v' || (i % 1500) END AS mixed, \
         CASE WHEN i % 1000 = 999 THEN 'rare' ELSE NULL END AS sparse \
         FROM range(30000) r(i)",
    )
    .unwrap();
    let writes = [
        "",
        ", COMPRESSION uncompressed",
        ", COMPRESSION snappy, ROW_GROUP_SIZE 2500",
        ", COMPRESSION zstd, ROW_GROUP_SIZE 7000",
        // dictionaries that fill up partway through a column chunk, whose later pages are plain
        ", DICTIONARY_SIZE_LIMIT 600, ROW_GROUP_SIZE 10000",
        ", PARQUET_VERSION 'V2'",
        ", PARQUET_VERSION 'V2', COMPRESSION uncompressed, ROW_GROUP_SIZE 3000",
    ];
    let queries = [
        "SELECT * FROM {} ORDER BY id",
        "SELECT count(*), sum(ti), sum(si), sum(ii), sum(bi), sum(uti), sum(usi), sum(ui), sum(ubi), sum(d4), \
         sum(d9), sum(d18), sum(d30), sum(f), sum(x), min(dt), max(dt), count(b), count(*) FILTER (WHERE b), \
         count(*) FILTER (WHERE bb) FROM {}",
        "SELECT s, sn, count(*), sum(d9), min(u), max(mixed) FROM {} GROUP BY s, sn ORDER BY s, sn NULLS FIRST",
        "SELECT mixed, count(*) FROM {} GROUP BY mixed ORDER BY mixed NULLS FIRST LIMIT 50",
        "SELECT sparse, count(*), min(id) FROM {} GROUP BY sparse ORDER BY sparse NULLS FIRST",
        "SELECT id, u, x, b FROM {} WHERE id % 997 = 5 ORDER BY id",
        "SELECT sn, avg(d4), count(x) FROM {} WHERE ii > 400000 GROUP BY sn ORDER BY sn NULLS FIRST",
        "SELECT count(*) FROM {} WHERE u LIKE '%✓'",
        "SELECT id, s FROM {} ORDER BY id LIMIT 3 OFFSET 29990",
    ];
    for (at, write) in writes.iter().enumerate() {
        let path = std::env::temp_dir().join(format!("pintaildb_native_{}_{at}.parquet", std::process::id()));
        conn.query(&format!("COPY t TO '{}' (FORMAT parquet{write})", path.display()))
            .unwrap_or_else(|e| panic!("{write}: {e:?}"));
        let scan = format!("read_parquet('{}')", path.display());
        for threads in [1, 4] {
            conn.query(&format!("SET threads = {threads}")).unwrap();
            for query in queries {
                let query = query.replace("{}", &scan);
                conn.query("SET parquet_native_decoder = false").unwrap();
                let arrow = rows(&mut conn, &query);
                conn.query("SET parquet_native_decoder = true").unwrap();
                let native = rows(&mut conn, &query);
                assert_eq!(native, arrow, "{write}, {threads} threads: {query}");
            }
        }
        // and what the table holds
        let of_file = rows(&mut conn, &format!("SELECT * FROM {scan} ORDER BY id"));
        let of_table = rows(&mut conn, "SELECT * FROM t ORDER BY id");
        assert_eq!(of_file, of_table, "{write}");
        std::fs::remove_file(&path).ok();
    }
}

/// A file whose columns are not all ones the decoder reads (a list, a timestamp in milliseconds) is read by the Arrow reader, and
/// so is every file once the setting is off; a scan of some of its columns reads those natively.
#[test]
fn other_columns_fall_back() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    let path = std::env::temp_dir().join(format!("pintaildb_native_fallback_{}.parquet", std::process::id()));
    conn.query(&format!(
        "COPY (SELECT i AS id, [i, i + 1] AS l, (TIMESTAMP '2000-01-01' + INTERVAL (i) SECOND)::TIMESTAMP_MS AS ts, \
         'name ' || (i % 4) AS s FROM range(5000) r(i)) TO '{}' (FORMAT parquet)",
        path.display()
    ))
    .unwrap();
    let scan = format!("read_parquet('{}')", path.display());
    for query in [
        format!("SELECT * FROM {scan} ORDER BY id LIMIT 4"),
        format!("SELECT sum(id), count(DISTINCT s) FROM {scan}"),
        format!("SELECT s, sum(len(l)), max(ts) FROM {scan} GROUP BY s ORDER BY s"),
    ] {
        conn.query("SET parquet_native_decoder = false").unwrap();
        let arrow = rows(&mut conn, &query);
        conn.query("SET parquet_native_decoder = true").unwrap();
        assert_eq!(rows(&mut conn, &query), arrow, "{query}");
    }
    std::fs::remove_file(&path).ok();
}

/// A GROUP BY of strings over a scan (`parquet_aggregate_in_scan`), which the scan works out by group for the row
/// groups whose group columns are dictionary-encoded, gives what the aggregate of the rows gives: groups with NULLs,
/// several group columns, columns of values with NULLs, decimals, values that are dictionary-encoded and not, chunks
/// that change from dictionary pages to plain ones, and aggregates it can't take, which the rows go to.
#[test]
fn aggregate_in_scan_matches_rows() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT i AS id, (i % 100)::TINYINT AS ti, (i % 30000)::SMALLINT AS si, \
         (i * 7919 % 1000003)::INTEGER AS ii, i * 1000000007 AS bi, (i % 200)::UTINYINT AS uti, \
         CASE WHEN i % 9 = 0 THEN NULL ELSE (i % 50)::DECIMAL(4, 1) END AS d4, \
         (i * 13 % 100000)::DECIMAL(9, 2) AS d9, (i % 40)::DECIMAL(18, 3) AS d18, \
         i::DECIMAL(30, 2) AS d30, i::DOUBLE / 3 AS x, \
         'mode ' || (i % 7) AS s, CASE WHEN i % 8 = 0 THEN NULL ELSE 'kind ' || (i % 3) END AS sn, \
         CASE WHEN i % 3 = 0 THEN NULL ELSE 'v' || (i % 1500) END AS mixed, \
         CASE WHEN i % 1000 = 999 THEN 'rare' ELSE NULL END AS sparse \
         FROM range(40000) r(i)",
    )
    .unwrap();
    let writes = [
        "",
        ", COMPRESSION snappy, ROW_GROUP_SIZE 2500",
        ", DICTIONARY_SIZE_LIMIT 600, ROW_GROUP_SIZE 10000",
        ", PARQUET_VERSION 'V2', ROW_GROUP_SIZE 3000",
    ];
    let queries = [
        "SELECT s, count(*), sum(ti), sum(si), sum(ii), sum(bi), avg(ii), avg(d9), sum(d18), count(d4), avg(d4) \
         FROM {} GROUP BY s ORDER BY s",
        "SELECT s, sn, count(*), sum(d4), count(sn) FROM {} GROUP BY s, sn ORDER BY s, sn NULLS FIRST",
        "SELECT sn, count(*) FROM {} GROUP BY sn ORDER BY sn NULLS FIRST",
        "SELECT mixed, count(*), sum(ii), avg(d18) FROM {} GROUP BY mixed ORDER BY mixed NULLS FIRST",
        "SELECT sparse, s, count(*), sum(ti) FROM {} GROUP BY sparse, s ORDER BY sparse NULLS FIRST, s",
        "SELECT k, sum(v), count(v), avg(w) FROM (SELECT s AS k, ii AS v, d9 AS w FROM {}) GROUP BY k ORDER BY k",
        "SELECT sum(ti), s FROM {} GROUP BY s ORDER BY s",
        // aggregates and columns the scan doesn't work out: the rows go to the aggregate
        "SELECT s, sum(uti), sum(d30), max(x), min(ii) FROM {} GROUP BY s ORDER BY s",
        "SELECT s, count(*) FROM {} WHERE ii > 500000 GROUP BY s ORDER BY s",
        "SELECT s, count(DISTINCT ti), sum(ti) FILTER (WHERE id % 2 = 0) FROM {} GROUP BY s ORDER BY s",
        "SELECT id % 5 AS k, sum(ti) FROM {} GROUP BY k ORDER BY k",
        "SELECT s, sum(ti) FROM {} GROUP BY ROLLUP (s) ORDER BY s NULLS FIRST",
    ];
    for (at, write) in writes.iter().enumerate() {
        let path = std::env::temp_dir().join(format!("pintaildb_in_scan_{}_{at}.parquet", std::process::id()));
        conn.query(&format!("COPY t TO '{}' (FORMAT parquet{write})", path.display()))
            .unwrap_or_else(|e| panic!("{write}: {e:?}"));
        let scan = format!("read_parquet('{}')", path.display());
        for threads in [1, 4] {
            conn.query(&format!("SET threads = {threads}")).unwrap();
            for query in queries {
                let query = query.replace("{}", &scan);
                conn.query("SET parquet_aggregate_in_scan = false").unwrap();
                let of_rows = rows(&mut conn, &query);
                conn.query("SET parquet_aggregate_in_scan = true").unwrap();
                let in_scan = rows(&mut conn, &query);
                assert_eq!(in_scan, of_rows, "{write}, {threads} threads: {query}");
            }
        }
        std::fs::remove_file(&path).ok();
    }
}

/// A Snappy file with a byte changed here and there: PintailDB's own page reader and Snappy decoder give what the
/// crate's give, the same rows or the same error, and never panic.
#[test]
fn damaged_snappy_pages_read_as_the_crate_reads_them() {
    let directory = std::env::temp_dir().join(format!("pintail-native-snappy-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("t.parquet");
    let file = path.to_str().unwrap();
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(&format!(
        "COPY (SELECT i AS id, 'item ' || (i * 7 % 5003) AS s, \
         CASE WHEN i % 3 = 0 THEN NULL ELSE i * 1.5 END AS d FROM range(60000) r(i)) \
         TO '{file}' (COMPRESSION snappy, ROW_GROUP_SIZE 20000)"
    ))
    .unwrap();
    let good = std::fs::read(&path).unwrap();
    let damaged = directory.join("damaged.parquet");
    let damaged_file = damaged.to_str().unwrap();
    let sql = format!("SELECT count(*), sum(id), max(s), sum(d) FROM read_parquet('{damaged_file}')");
    let read = |conn: &mut Connection, native: bool| {
        conn.query(&format!("SET parquet_native_decoder = {native}")).unwrap();
        match conn.query(&sql) {
            Ok(result) => Ok((0..result.column_count())
                .map(|column| result.value(column, 0).try_to_string().unwrap_or_default())
                .collect::<Vec<_>>()),
            Err(error) => Err(error.to_string()),
        }
    };
    // the footer is left alone, so that the file opens
    let footer = u32::from_le_bytes(good[good.len() - 8..good.len() - 4].try_into().unwrap()) as usize + 8;
    let mut errors = 0;
    for step in 1..60 {
        let mut bytes = good.clone();
        let at = 4 + (good.len() - footer - 4) * step / 60;
        bytes[at] ^= 0x5a;
        bytes[at + 1] = bytes[at + 1].wrapping_add(77);
        std::fs::write(&damaged, &bytes).unwrap();
        let native = read(&mut conn, true);
        let arrow = read(&mut conn, false);
        errors += usize::from(native.is_err());
        assert_eq!(native, arrow, "bytes {at} and {} changed", at + 1);
    }
    assert!(errors > 0, "no change made an error");
    std::fs::remove_dir_all(&directory).ok();
}

/// Timestamps in microseconds, with and without a time zone: those before 1970, the infinities and NULLs, repeated
/// (dictionary pages) and all different (plain ones), read, filtered and aggregated as the Arrow reader gives them;
/// and those of other units, which it still reads.
#[test]
fn timestamps_read_as_arrow_reads_them() {
    let mut conn = Database::open_in_memory().unwrap().connect().unwrap();
    conn.query(
        "CREATE TABLE t AS SELECT i AS id, make_timestamp((i - 20000) * 86399000123) AS ts, \
         make_timestamp((i % 50) * 3600000000) AS few, \
         CASE WHEN i % 4 <> 0 THEN NULL WHEN i = 8 THEN 'infinity' WHEN i = 12 THEN '-infinity' \
           ELSE make_timestamp(i * 1000003) END::TIMESTAMP AS sparse, \
         make_timestamp(i * 60000001)::TIMESTAMPTZ AS tz, \
         make_timestamp(i * 1000)::TIMESTAMP_MS AS ms, make_timestamp(i * 7)::TIMESTAMP_NS AS ns \
         FROM range(50000) r(i)",
    )
    .unwrap();
    for (name, options) in [
        ("snappy", ""),
        (
            "zstd",
            ", COMPRESSION zstd, ROW_GROUP_SIZE 20000, DATA_PAGE_SIZE_LIMIT 8192",
        ),
        ("v2", ", PARQUET_VERSION 'V2', DATA_PAGE_SIZE_LIMIT 8192"),
    ] {
        let path = std::env::temp_dir().join(format!("pintaildb_native_ts_{name}_{}.parquet", std::process::id()));
        conn.query(&format!("COPY t TO '{}' (FORMAT parquet{options})", path.display()))
            .unwrap();
        let scan = format!("read_parquet('{}')", path.display());
        for query in [
            format!("SELECT id, ts, few, sparse, tz FROM {scan} ORDER BY id"),
            format!("SELECT * FROM {scan} WHERE id % 1000 = 8 ORDER BY id"),
            format!("SELECT * FROM {scan} WHERE ts >= '2000-01-01' AND ts < '2000-01-08' ORDER BY id"),
            format!("SELECT id, tz, sparse FROM {scan} WHERE sparse = 'infinity' OR sparse < '1970-01-01' ORDER BY id"),
            format!("SELECT few, count(*), min(ts), max(tz), count(sparse) FROM {scan} GROUP BY few ORDER BY few"),
            format!("SELECT avg(ts), avg(few), max(ms), max(ns) FROM {scan}"),
        ] {
            conn.query("SET parquet_native_decoder = false").unwrap();
            let arrow = rows(&mut conn, &query);
            conn.query("SET parquet_native_decoder = true").unwrap();
            assert!(!arrow.is_empty(), "{query}");
            assert!(rows(&mut conn, &query) == arrow, "{name}: {query}");
        }
        let query = "SELECT id, ts, few, sparse, tz FROM";
        assert!(
            rows(&mut conn, &format!("{query} {scan} ORDER BY id"))
                == rows(&mut conn, &format!("{query} t ORDER BY id")),
            "{name}: as the table"
        );
        std::fs::remove_file(&path).ok();
    }
}
