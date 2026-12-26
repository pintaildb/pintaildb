//! The filters of a table's scan run cheapest first: the same rows whatever order they are written in, of a table in
//! memory and one in a file, and of a Parquet file, whose scan has an order of its own.

use pintaildb::{Connection, Database};

fn one_row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    (0..result.column_count())
        .map(|column| format!("{:?}", result.value(column, 0)))
        .collect()
}

#[test]
fn any_order_gives_the_same_rows() {
    let stem = std::env::temp_dir().join(format!("pintaildb-scan-order-{}", std::process::id()));
    let (file, parquet) = (stem.with_extension("db"), stem.with_extension("parquet"));
    let _ = std::fs::remove_file(&file);
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "CREATE TABLE t AS SELECT i, (i * 7919 % 1000)::INTEGER AS a, \
             CASE WHEN i % 13 = 0 THEN NULL ELSE (i * 31 % 100)::DOUBLE END AS c, \
             CASE WHEN i % 17 = 0 THEN NULL ELSE 'name ' || i % 50 END AS s, \
             CASE WHEN i % 11 = 0 THEN NULL ELSE i * 37 % 1000 END::SMALLINT AS n \
         FROM range(130000) r(i)"
            .to_string(),
        format!("ATTACH '{}' AS stored", file.display()),
        "CREATE TABLE stored.t AS FROM t".to_string(),
        "CHECKPOINT stored".to_string(),
        format!("COPY t TO '{}' (FORMAT parquet)", parquet.display()),
    ] {
        connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let filters: [&[&str]; 11] = [
        &["n::VARCHAR LIKE '%7%'", "a < 40"],
        &["n::VARCHAR LIKE '%7%'", "a < 40", "s LIKE '%4%'", "c > 10"],
        &["s LIKE 'name 4%'", "a BETWEEN 10 AND 500"],
        &["s IN ('name 1', 'name 2', 'name 40')", "c IS NOT NULL", "a <> 7"],
        &["length(s) = 6", "n NOT IN (1, 5, 9, 700, 800)", "a < 900"],
        &["c::VARCHAR = '31.0'", "s IS NULL"],
        &["s > 'name 3'", "(a < 100 OR a > 900)", "n % 7 = 3"],
        &["a::VARCHAR LIKE '1%'", "a > 100", "a < 150"],
        &["n::VARCHAR LIKE '9%'", "s = 'name 7'"],
        &["n::VARCHAR LIKE '9%'", "a < n", "s LIKE '%1%'"],
        &["s || n::VARCHAR LIKE '%77'", "a > n", "c::VARCHAR <> '31.0'"],
    ];
    let output = "count(*), sum(i), min(s), max(n)";
    for parts in filters {
        // as values, which no scan takes apart
        let all: Vec<String> = parts.iter().map(|part| format!("coalesce({part}, false)")).collect();
        let expected = one_row(
            &mut connection,
            &format!(
                "SELECT {output} FROM (SELECT *, [{}] AS passes FROM t) WHERE NOT list_contains(passes, false)",
                all.join(", ")
            ),
        );
        assert_ne!(
            expected[0],
            one_row(&mut connection, "SELECT 0::BIGINT")[0],
            "{parts:?}"
        );
        let backwards: Vec<&str> = parts.iter().rev().copied().collect();
        for table in ["t", "stored.t", &format!("'{}'", parquet.display())] {
            for filter in [parts.join(" AND "), backwards.join(" AND ")] {
                let sql = format!("SELECT {output} FROM {table} WHERE {filter}");
                assert_eq!(one_row(&mut connection, &sql), expected, "{sql}");
            }
        }
    }
    drop(connection);
    let _ = std::fs::remove_file(&file);
    let _ = std::fs::remove_file(&parquet);
}

/// `s` is a number only where `kind` is 'num': the cast may not run on the rows its guard takes out, however cheap it
/// is. The counts and the error are those of DuckDB 2.0.1.
#[test]
fn guards_stay_before_what_can_fail() {
    let stem = std::env::temp_dir().join(format!("pintaildb-scan-guards-{}", std::process::id()));
    let (file, parquet) = (stem.with_extension("db"), stem.with_extension("parquet"));
    let _ = std::fs::remove_file(&file);
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "CREATE TABLE g AS SELECT i, (i % 100)::INTEGER AS a, CASE WHEN i % 3 = 0 THEN 'num' ELSE 'word' END AS kind, \
             CASE WHEN i % 3 = 0 THEN (i % 10)::VARCHAR ELSE 'x' || i END AS s \
         FROM range(20000) r(i)"
            .to_string(),
        format!("ATTACH '{}' AS stored", file.display()),
        "CREATE TABLE stored.g AS FROM g".to_string(),
        "CHECKPOINT stored".to_string(),
        format!("COPY g TO '{}' (FORMAT parquet)", parquet.display()),
    ] {
        connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for table in ["g", "stored.g", &format!("'{}'", parquet.display())] {
        for (filter, expected) in [
            ("kind LIKE 'num%' AND s::INTEGER = 3", 667),
            ("s LIKE '_' AND s::INTEGER = 3", 667),
            ("regexp_matches(s, '^[0-9]+$') AND s::INTEGER = 3", 667),
            ("s SIMILAR TO '[0-9]+' AND s::INTEGER = 3 AND a < 50", 333),
        ] {
            let sql = format!("SELECT count(*) FROM {table} WHERE {filter}");
            let result = connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(
                result.value(0, 0).try_to_string().unwrap(),
                expected.to_string(),
                "{sql}"
            );
        }
        let sql = format!("SELECT count(*) FROM {table} WHERE s::INTEGER = 3");
        let error = connection
            .query(&sql)
            .err()
            .unwrap_or_else(|| panic!("{sql} did not fail"));
        assert!(error.to_string().contains("Could not convert string"), "{sql}: {error}");
    }
    drop(connection);
    let _ = std::fs::remove_file(&file);
    let _ = std::fs::remove_file(&parquet);
}

/// `nextval` counts the rows the other filters leave, as in DuckDB 2.0.1, and `random()` changes no result.
#[test]
fn volatile_filters_see_the_same_rows() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query("CREATE TABLE g AS SELECT (i % 100)::INTEGER AS a FROM range(20000) r(i)")
        .unwrap();
    connection.query("CREATE SEQUENCE q").unwrap();
    for (sql, expected) in [
        (
            "SELECT count(*) FROM g WHERE a::VARCHAR LIKE '%7%' AND nextval('q') > 0 AND a < 40",
            "800",
        ),
        ("SELECT currval('q')", "800"),
        (
            "SELECT count(*) FROM g WHERE a::VARCHAR LIKE '%7%' AND random() < 2 AND a < 40",
            "800",
        ),
    ] {
        let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(result.value(0, 0).try_to_string().unwrap(), expected, "{sql}");
    }
}
