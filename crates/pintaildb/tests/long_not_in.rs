//! `column NOT IN (constants)` as a filter of a scan looks each value up in the constants. It must keep the rows that
//! the comparisons with each constant keep: no NULL, no row at all with a NULL in the list, and values that are equal
//! without having the same bytes (NaNs, 0 and -0) found. Each list is checked against `(column IN (...)) IS FALSE`,
//! which is a join with the constants, on a table in memory, a table in a file and a Parquet file.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

const ROWS: i64 = 10_000;

fn single(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!((result.row_count(), result.column_count()), (1, 1), "{sql}");
    result.value(0, 0).try_to_string().unwrap_or_else(|_| "NULL".into())
}

fn count(connection: &mut Connection, sql: &str) -> i64 {
    single(connection, sql).parse().unwrap()
}

fn list(values: impl IntoIterator<Item = String>) -> String {
    values.into_iter().collect::<Vec<_>>().join(", ")
}

/// A new empty folder for the files of a test.
fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("pintail_long_not_in_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// Each type with an expression that makes a value of it from `v`, an integer from 0 to 99.
const TYPES: &[(&str, &str)] = &[
    ("TINYINT", "v - 50"),
    ("SMALLINT", "(v - 50) * 300"),
    ("INTEGER", "v - 50"),
    ("INTEGER", "(v - 50) * 40000000"),
    ("BIGINT", "(v - 50) * 100000000000000000"),
    ("HUGEINT", "(v - 50)::HUGEINT * 1000000000000000000000000"),
    ("UTINYINT", "v + 150"),
    ("USMALLINT", "v * 600"),
    ("UINTEGER", "v * 40000000"),
    ("UBIGINT", "v::UBIGINT * 180000000000000000"),
    ("UHUGEINT", "v::UHUGEINT * 1000000000000000000000000"),
    ("DECIMAL(4,1)", "(v - 50) / 10"),
    ("DECIMAL(18,3)", "(v - 50) * 1000000000"),
    ("DECIMAL(38,2)", "(v - 50)::HUGEINT * 1000000000000000000000000"),
    ("DATE", "DATE '1970-01-20' + (v - 50)::INTEGER"),
    ("TIMESTAMP", "TIMESTAMP '1970-01-20' + to_days((v - 50)::INTEGER)"),
    ("TIMESTAMPTZ", "to_timestamp((v - 50) * 100000)"),
    ("TIME", "TIME '00:00:00' + to_minutes(v)"),
    ("INTERVAL", "to_days(v::INTEGER)"),
    ("UUID", "md5(v::VARCHAR)::UUID"),
    ("FLOAT", "(v - 50) / 4"),
    ("DOUBLE", "(v - 50) / 3"),
    ("VARCHAR", "repeat(chr((97 + v % 26)::INTEGER), (v % 30)::INTEGER) || v"),
    ("BLOB", "('b' || v)::BLOB"),
    ("BIT", "v::INTEGER::BIT"),
    ("BOOLEAN", "v % 2 = 0"),
];

#[test]
fn every_type_as_its_join() {
    let folder = folder("types");
    let database = Database::open(folder.join("types.db"), false).unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("ATTACH ':memory:' AS memory_tables").unwrap();
    for (at, (ty, value)) in TYPES.iter().enumerate() {
        let table = format!(
            "SELECT i, CASE WHEN i % 11 = 0 THEN NULL ELSE ({value})::{ty} END AS x FROM (SELECT i, i * 7 % 100 AS v FROM range({ROWS}) r(i))"
        );
        connection.query(&format!("CREATE TABLE t{at} AS {table}")).unwrap();
        connection
            .query(&format!("CREATE TABLE memory_tables.t{at} AS {table}"))
            .unwrap();
        let parquet = folder.join(format!("t{at}.parquet"));
        let parquet = parquet.to_str().unwrap();
        // Parquet has no BIT, nor integers of 128 bits
        let in_parquet = !matches!(*ty, "BIT" | "HUGEINT" | "UHUGEINT");
        if in_parquet {
            connection
                .query(&format!("COPY t{at} TO '{parquet}' (FORMAT parquet)"))
                .unwrap();
        }
        connection.query("CHECKPOINT").unwrap();
        for length in [2, 10, 60] {
            let constants = list((0..length).map(|c| {
                let v = c * 100 / length;
                single(
                    &mut connection,
                    &format!("SELECT '''' || (({value})::{ty})::VARCHAR || '''::{ty}' FROM (SELECT {v}::BIGINT AS v)"),
                )
            }));
            let mut tables = vec![format!("t{at}"), format!("memory_tables.t{at}")];
            if in_parquet {
                tables.push(format!("'{parquet}'"));
            }
            for table in tables {
                let of = |filter: String| {
                    format!("SELECT count(*) || ' ' || coalesce(sum(i), 0) FROM {table} WHERE {filter}")
                };
                let expected = single(&mut connection, &of(format!("(x IN ({constants})) IS FALSE")));
                for filter in [
                    format!("x NOT IN ({constants})"),
                    format!("NOT (x IN ({constants}))"),
                    format!("x NOT IN ({constants}) AND i >= 0"),
                ] {
                    let sql = of(filter);
                    assert_eq!(single(&mut connection, &sql), expected, "{ty}: {sql}");
                }
                if length == 10 && *ty != "BOOLEAN" {
                    assert_ne!(expected, "0 0", "{ty}: the list leaves rows");
                }
                // a NULL in the list: no row passes
                let sql = format!("SELECT count(*) FROM {table} WHERE x NOT IN ({constants}, NULL)");
                assert_eq!(count(&mut connection, &sql), 0, "{ty}: {sql}");
            }
        }
    }
    drop(connection);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_thousand_integers() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, i % 3000 AS near, (i % 3000) * 1000000007 AS far FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    // every third of the values, and some that no row has
    let kept = (0..ROWS).filter(|i| (i % 3000) % 3 != 0).count() as i64;
    for (column, factor) in [("near", 1), ("far", 1_000_000_007_i64)] {
        let constants = list((-100..1000).map(|c| (c * 3 * factor).to_string()));
        let sql = format!("SELECT count(*) FROM t WHERE {column} NOT IN ({constants})");
        assert_eq!(count(&mut connection, &sql), kept, "{column}");
        let sql = format!("SELECT count(*) FROM t WHERE {column} IN ({constants})");
        assert_eq!(count(&mut connection, &sql), ROWS - kept, "{column}");
    }
    // every value of the column
    let constants = list((0..3000).map(|c| c.to_string()));
    let sql = format!("SELECT count(*) FROM t WHERE near NOT IN ({constants})");
    assert_eq!(count(&mut connection, &sql), 0);
    let sql = format!("SELECT sum(i) FROM t WHERE near NOT IN ({constants})");
    assert_eq!(single(&mut connection, &sql), "NULL");
}

#[test]
fn equal_floats_of_other_bytes() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for ty in ["FLOAT", "DOUBLE"] {
        connection
            .query(&format!(
                "CREATE OR REPLACE TABLE f AS SELECT unnest(['0.0', '-0.0', 'nan', '-nan', 'inf', '-inf', '1.5', NULL]::{ty}[]) AS x"
            ))
            .unwrap();
        for (constants, kept) in [
            ("'0.0', '9'", 5),
            ("'-0.0', '9'", 5),
            ("'nan', '9'", 5),
            ("'inf', '9'", 6),
            ("'-inf', 'inf', 'nan', '0', '1.5'", 0),
            ("'7', '8', '9'", 7),
        ] {
            let constants = list(constants.split(", ").map(|c| format!("{c}::{ty}")));
            let sql = format!("SELECT count(*) FROM f WHERE x NOT IN ({constants})");
            assert_eq!(count(&mut connection, &sql), kept, "{sql}");
        }
    }
}

/// The filter still skips row groups by their zones: those whose values are all in the list.
#[test]
fn row_groups_are_skipped() {
    let folder = folder("zones");
    let database = Database::open(folder.join("zones.db"), false).unwrap();
    let mut connection = database.connect().unwrap();
    // the values of each of the four row groups are 50 integers, apart from those of the others
    connection
        .query("CREATE TABLE t AS SELECT (i // 122880) * 1000 + i % 50 AS x FROM range(4 * 122880) r(i)")
        .unwrap();
    connection.query("CHECKPOINT").unwrap();
    let scanned = |connection: &mut Connection, constants: &str| {
        let sql = format!("EXPLAIN ANALYZE SELECT count(*) FROM t WHERE x NOT IN ({constants})");
        let result = connection.query(&sql).unwrap();
        let plan = result.value(1, 0).try_to_string().unwrap();
        plan.split("Row Groups Scanned: ")
            .nth(1)
            .unwrap_or_else(|| panic!("no row groups in\n{plan}"))
            .split_whitespace()
            .take(3)
            .collect::<String>()
    };
    let group = |g: i64| (0..50).map(move |v| (g * 1000 + v).to_string());
    let two = list(group(1).chain(group(3)));
    assert_eq!(scanned(&mut connection, &two), "2/4");
    let sql = format!("SELECT count(*) FROM t WHERE x NOT IN ({two})");
    assert_eq!(count(&mut connection, &sql), 2 * 122_880);
    // all values of a group but one, which 2,458 rows have
    let most = list(group(1).skip(1));
    assert_eq!(scanned(&mut connection, &most), "4/4");
    let sql = format!("SELECT count(*) FROM t WHERE x NOT IN ({most})");
    assert_eq!(count(&mut connection, &sql), 3 * 122_880 + 2_458);
    drop(connection);
    let _ = std::fs::remove_dir_all(&folder);
}

/// Collations and casts: the strings that a collation makes equal are in the list, and constants of another type than
/// the column's are compared in the type both cast to.
#[test]
fn collations_and_casts() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query("CREATE TABLE s AS SELECT unnest(['a', 'A', 'b', 'B', 'é', 'E', '', NULL]) AS x")
        .unwrap();
    connection.query("CREATE TABLE c (x VARCHAR COLLATE NOCASE)").unwrap();
    connection.query("INSERT INTO c SELECT x FROM s").unwrap();
    connection
        .query("CREATE TABLE n AS SELECT unnest([-1, 0, 1, 2, 3, 100, NULL])::INTEGER AS x")
        .unwrap();
    for (filter, kept) in [
        ("FROM s WHERE x NOT IN ('a', 'c')", 6),
        ("FROM c WHERE x NOT IN ('a', 'c')", 5),
        ("FROM c WHERE x NOT IN ('A', 'e', 'x', 'y', 'z', 'w')", 4),
        ("FROM s WHERE x COLLATE NOCASE NOT IN ('A', 'B')", 3),
        ("FROM s WHERE x COLLATE NOCASE NOT IN ('A', 'B', NULL)", 0),
        ("FROM n WHERE x NOT IN ('1', '2')", 4),
        ("FROM n WHERE x NOT IN (1, 3000000000)", 5),
        ("FROM n WHERE x NOT IN (1.0, 2.5)", 5),
        ("FROM n WHERE x NOT IN (1::TINYINT, 100::BIGINT, 1e0)", 4),
        ("FROM n WHERE x::VARCHAR NOT IN ('1', '01')", 5),
        ("FROM n WHERE x NOT IN (1, 1, 1)", 5),
        ("FROM n WHERE x NOT IN (NULL, NULL)", 0),
        ("FROM n WHERE x NOT IN (1, NULL) OR x = 3", 1),
        ("FROM n WHERE (x NOT IN (1, NULL)) IS NULL", 6),
        ("FROM n WHERE (x NOT IN (1, 2)) IS NULL", 1),
        ("FROM n WHERE (x NOT IN (1, 2, 3, 4, 5, NULL)) IS NULL", 4),
    ] {
        let sql = format!("SELECT count(*) {filter}");
        assert_eq!(count(&mut connection, &sql), kept, "{sql}");
    }
}
