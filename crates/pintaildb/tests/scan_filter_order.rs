//! The filters of a scan run cheapest first: the same rows whatever order they are written in, of a table in memory, one in
//! a file and a Parquet file.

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
    let filters: [&[&str]; 8] = [
        &["n::VARCHAR LIKE '%7%'", "a < 40"],
        &["n::VARCHAR LIKE '%7%'", "a < 40", "s LIKE '%4%'", "c > 10"],
        &["s LIKE 'name 4%'", "a BETWEEN 10 AND 500"],
        &["s IN ('name 1', 'name 2', 'name 40')", "c IS NOT NULL", "a <> 7"],
        &["length(s) = 6", "n NOT IN (1, 5, 9, 700, 800)", "a < 900"],
        &["c::VARCHAR = '31.0'", "s IS NULL"],
        &["s > 'name 3'", "(a < 10 OR a > 990)", "n % 7 = 3"],
        &["a::VARCHAR LIKE '1%'", "a > 100", "a < 150"],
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
