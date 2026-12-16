//! Strings a scan of a file reads (DICT_FSST segments) for the few rows a filter keeps, and the
//! comparisons of strings with the bounds of each vector, which skip the vectors no row of can pass,
//! must give the rows the data has: each row's own string, and every row a comparison is true for.
//! The expected rows are worked out here from the formulas that fill the table.

use pintaildb::{Connection, Database};

const ROWS: i64 = 300_000;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

/// `m` of row `i`: one of 7 strings, NULL for every 11th row.
fn mode(i: i64) -> String {
    if i % 11 == 0 {
        "NULL".into()
    } else {
        format!("mode-{}", i % 7)
    }
}

/// `s` of row `i`: sorted, 100 rows each.
fn key(i: i64) -> String {
    format!("k{:06}", i / 100)
}

fn open(name: &str) -> (Database, Connection) {
    let directory = std::env::temp_dir().join(format!("pintail-string-scan-filters-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("{name}.db"));
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "CREATE TABLE t AS SELECT i AS id, \
                 CASE WHEN i % 11 = 0 THEN NULL ELSE 'mode-' || (i % 7) END AS m, \
                 'k' || lpad((i // 100)::VARCHAR, 6, '0') AS s FROM range({ROWS}) r(i)"
            ))
            .unwrap();
        connection.query("CHECKPOINT").unwrap();
        let compression = rows(
            &mut connection,
            "SELECT DISTINCT compression FROM pragma_storage_info('t') WHERE column_name IN ('m', 's')",
        );
        assert!(compression.contains(&vec!["DICT_FSST".to_string()]), "{compression:?}");
    }
    let database = Database::open(&path, true).unwrap();
    let connection = database.connect().unwrap();
    (database, connection)
}

#[test]
fn strings_of_the_rows_a_filter_keeps() {
    let (_database, mut connection) = open("kept");
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        // from one row in a thousand (each row's index read where it is) to one in three (all unpacked)
        for modulus in [1000, 97, 9, 3] {
            for rest in [0, 7] {
                let sql = format!("SELECT id, m, s FROM t WHERE id % {modulus} = {rest}");
                let mut expected: Vec<Vec<String>> = (0..ROWS)
                    .filter(|i| i % modulus == rest)
                    .map(|i| vec![i.to_string(), mode(i), key(i)])
                    .collect();
                expected.sort();
                assert_eq!(rows(&mut connection, &sql), expected, "{sql} on {threads} threads");
            }
        }
    }
}

#[test]
fn comparisons_of_strings_with_vector_bounds() {
    let (_database, mut connection) = open("bounds");
    let keys = |test: &dyn Fn(&str) -> bool| (0..ROWS).filter(|&i| test(&key(i))).count().to_string();
    let cases: Vec<(&str, String)> = vec![
        ("s = 'k000420'", keys(&|s| s == "k000420")),
        ("s < 'k000010'", keys(&|s| s < "k000010")),
        ("s <= 'k000010'", keys(&|s| s <= "k000010")),
        ("s > 'k002998'", keys(&|s| s > "k002998")),
        ("s >= 'k002998'", keys(&|s| s >= "k002998")),
        (
            "s IN ('k000005', 'k002999', 'k001500')",
            keys(&|s| matches!(s, "k000005" | "k002999" | "k001500")),
        ),
        // a constant that is a prefix of the strings sorts before them
        ("s > 'k00150'", keys(&|s| s > "k00150")),
        ("s < 'k00150'", keys(&|s| s < "k00150")),
        ("s IN ('k00150', 'zzz')", "0".into()),
        (
            "s BETWEEN 'k000100' AND 'k000101'",
            keys(&|s| ("k000100"..="k000101").contains(&s)),
        ),
    ];
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for (predicate, expected) in &cases {
            let sql = format!("SELECT count(*) FROM t WHERE {predicate}");
            assert_eq!(
                rows(&mut connection, &sql),
                vec![vec![expected.clone()]],
                "{sql} on {threads} threads"
            );
        }
    }
}
