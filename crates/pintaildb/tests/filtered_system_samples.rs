//! A filter on a SYSTEM sample of a table in a file takes from the rows of the sample, and no others.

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

const FILTERS: [&str; 12] = [
    "i > 12000",
    "i BETWEEN 9000 AND 9999",
    "i < 0",
    "i >= 0",
    "j = 3",
    "j = 3 AND i > 5000",
    "j IS NULL",
    "s = 'text 5'",
    "s LIKE '%7' OR i % 100 = 1",
    "l[1] > 10000",
    "list_contains(l, 700)",
    "st.a < 4000 AND st.b = 'b1'",
];

/// Of the samples of `table`, what each filter keeps is what it keeps of the same sample in a table of its own.
fn check(connection: &mut Connection, table: &str, what: &str) {
    for sample in [
        "0% (system, 42)",
        "10% (system, 7)",
        "30% (system, 42)",
        "100% (system, 1)",
        "700 ROWS (system, 42)",
        "15000 ROWS (system, 3)",
    ] {
        let sampled = format!("{table} TABLESAMPLE {sample}");
        rows(
            connection,
            &format!("CREATE OR REPLACE TABLE memory.sampled AS SELECT * FROM {sampled}"),
        );
        for filter in FILTERS {
            let expected = rows(
                connection,
                &format!("SELECT * FROM memory.sampled WHERE {filter} ORDER BY i"),
            );
            for sql in [
                format!("SELECT * FROM {sampled} WHERE {filter} ORDER BY i"),
                format!("SELECT * FROM (SELECT * FROM {sampled}) WHERE {filter} ORDER BY i"),
            ] {
                assert!(rows(connection, &sql) == expected, "{what}: {sql}");
            }
            // a scan that outputs other columns than the filter reads, and one that outputs none
            let sql = format!("SELECT count(*), sum(v) FROM (FROM {sampled}) WHERE {filter}");
            let expected = rows(
                connection,
                &format!("SELECT count(*), sum(v) FROM memory.sampled WHERE {filter}"),
            );
            assert_eq!(rows(connection, &sql), expected, "{what}: {sql}");
            let sql = format!("SELECT count(*) FROM {sampled} WHERE {filter}");
            assert_eq!(rows(connection, &sql)[0][0], expected[0][0], "{what}: {sql}");
        }
    }
}

#[test]
fn a_filter_keeps_only_rows_of_the_sample() {
    let path = std::env::temp_dir().join(format!("pintaildb_filtered_samples_{}.db", std::process::id()));
    let path = path.to_str().unwrap();
    let _ = std::fs::remove_file(path);
    let open = || {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        rows(&mut connection, &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE 4096)"));
        connection
    };
    let values = |from: usize, to: usize| {
        format!(
            "SELECT i, nullif(i % 7, 5) AS j, i * 2 AS v, 'text ' || i % 50 AS s, [i, i % 1000] AS l, \
             {{'a': i, 'b': 'b' || i % 3}} AS st FROM range({from}, {to}) r(i)"
        )
    };
    let mut connection = open();
    let c = &mut connection;
    rows(c, &format!("CREATE TABLE f.t AS {}", values(0, 20000)));
    rows(c, "CHECKPOINT f");
    check(c, "f.t", "full row groups");

    // row groups that aren't full
    rows(c, &format!("CREATE TABLE f.parts AS {}", values(0, 3000)));
    for from in (3000..15000).step_by(3000) {
        rows(c, "CHECKPOINT f");
        rows(c, &format!("INSERT INTO f.parts {}", values(from, from + 3000)));
    }
    rows(c, "CHECKPOINT f");
    check(c, "f.parts", "parts");

    rows(c, "DELETE FROM f.t WHERE i % 11 = 0 OR i BETWEEN 5000 AND 9500");
    check(c, "f.t", "after a DELETE");
    rows(c, "UPDATE f.t SET j = 3, i = i + 20000 WHERE i % 500 = 1");
    rows(c, &format!("INSERT INTO f.t {}", values(50000, 53000)));
    check(c, "f.t", "after an UPDATE and an INSERT");

    drop(connection);
    check(&mut open(), "f.t", "opened again");
    let _ = std::fs::remove_file(path);
}

/// Without a seed too: most vectors of the table are left out.
#[test]
fn a_filter_does_not_turn_the_sample_off() {
    let path = std::env::temp_dir().join(format!("pintaildb_unseeded_samples_{}.db", std::process::id()));
    let path = path.to_str().unwrap();
    let _ = std::fs::remove_file(path);
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let c = &mut connection;
    rows(c, &format!("ATTACH '{path}' AS f"));
    rows(c, "CREATE TABLE f.t AS SELECT i FROM range(1000000) r(i)");
    rows(c, "CHECKPOINT f");
    let sql = "SELECT count(*) FROM f.t TABLESAMPLE 10% (system) WHERE i >= 1";
    let kept: usize = rows(c, sql)[0][0].parse().unwrap();
    // of 489 vectors about 49, of which 200 would be over 20 standard deviations away
    assert!(kept < 200 * 2048, "{kept} rows");
    drop(connection);
    let _ = std::fs::remove_file(path);
}
