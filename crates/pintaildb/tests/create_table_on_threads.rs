//! `CREATE TABLE AS` into a database file on threads: the rows are those of one thread, in their order, whatever they
//! come from, also after the file is opened again.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

/// Rows for five row groups and more, the point from which they are written to blocks while the query runs.
const ROWS: usize = 700_000;

fn directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintaildb-create-on-threads-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn open(path: &Path) -> Connection {
    Database::open(path, false).unwrap().connect().unwrap()
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The only value of the result.
fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The number of rows, a sum of their hashes, and one that depends on their order too.
fn count_and_order(connection: &mut Connection, table: &str) -> String {
    let sql = format!(
        "SELECT count(*)::VARCHAR || ' ' || coalesce(sum(hash(t))::VARCHAR, '') || ' ' || \
         coalesce(sum(hash(t, rowid))::VARCHAR, '') FROM {table} t"
    );
    value(connection, &sql)
}

#[test]
fn rows_are_those_of_one_thread() {
    let directory = directory("rows");
    let path = |threads: usize| directory.join(format!("{threads}.db"));
    let parquet = directory.join("source.parquet");
    let parquet = parquet.display();
    let queries = [
        (
            "range",
            format!("SELECT i, i / 10 AS d, 'text ' || (i % 5000) AS s FROM range({ROWS}) r(i)"),
        ),
        ("scan", "SELECT * FROM range_t".to_string()),
        ("parquet", format!("SELECT * FROM '{parquet}'")),
        ("filtered", format!("SELECT * FROM '{parquet}' WHERE i % 7 <> 3")),
        ("few", format!("SELECT * FROM '{parquet}' WHERE i % 70000 = 3")),
        ("none", format!("SELECT * FROM '{parquet}' WHERE i < 0")),
        (
            "nulls",
            format!("SELECT i, NULL AS n, CASE WHEN i % 3 = 0 THEN s END AS s, [i, NULL] AS l FROM '{parquet}'"),
        ),
        ("sorted", format!("SELECT * FROM '{parquet}' ORDER BY s, i DESC")),
        (
            "unioned",
            format!("SELECT i FROM '{parquet}' UNION ALL SELECT -i FROM '{parquet}' UNION ALL SELECT 7"),
        ),
        (
            "cte",
            format!("WITH c AS MATERIALIZED (SELECT i + 1 AS i FROM '{parquet}') SELECT i, i * 2 AS j FROM c"),
        ),
        (
            "cte_unioned",
            format!(
                "WITH c AS MATERIALIZED (SELECT i FROM '{parquet}' UNION ALL SELECT i FROM range({ROWS}) r(i)) \
                 SELECT i FROM c"
            ),
        ),
        ("limited", format!("SELECT * FROM '{parquet}' LIMIT 650000 OFFSET 1234")),
    ];
    for threads in [1, 8] {
        let mut connection = open(&path(threads));
        run(&mut connection, &format!("SET threads = {threads}"));
        for (name, query) in &queries {
            run(&mut connection, &format!("CREATE TABLE {name}_t AS {query}"));
            if *name == "range" {
                run(
                    &mut connection,
                    &format!("COPY range_t TO '{parquet}' (FORMAT parquet)"),
                );
            }
        }
        // a table made of itself
        run(
            &mut connection,
            "CREATE OR REPLACE TABLE filtered_t AS SELECT i + 1 AS i, d, s FROM filtered_t",
        );
    }
    let mut one = open(&path(1));
    let mut many = open(&path(8));
    for (name, _) in &queries {
        let table = format!("{name}_t");
        assert_eq!(
            count_and_order(&mut one, &table),
            count_and_order(&mut many, &table),
            "{name}"
        );
    }
    assert!(count_and_order(&mut many, "range_t").starts_with(&ROWS.to_string()));
    assert!(count_and_order(&mut many, "unioned_t").starts_with(&(2 * ROWS + 1).to_string()));
    let _ = std::fs::remove_dir_all(&directory);
}

/// The rows of a RIGHT or FULL join that nothing matched come from a pipeline of their own, after the others.
#[test]
fn rows_of_joins_without_a_match_are_there() {
    let directory = directory("joins");
    let mut connection = open(&directory.join("joins.db"));
    run(&mut connection, "SET threads = 8");
    run(
        &mut connection,
        &format!(
            "CREATE TABLE a AS SELECT i FROM range({ROWS}) r(i);
             CREATE TABLE b AS SELECT i + {ROWS} // 2 AS j FROM range({ROWS}) r(i);
             CREATE TABLE f AS SELECT * FROM a FULL JOIN b ON i = j;
             CREATE TABLE r AS SELECT * FROM a RIGHT JOIN b ON i = j;
             CHECKPOINT;"
        ),
    );
    let half = ROWS / 2;
    assert_eq!(
        value(
            &mut connection,
            "SELECT count(*) || ' ' || count(i) || ' ' || count(j) || ' ' || sum(coalesce(i, j)) FROM f"
        ),
        format!(
            "{} {ROWS} {ROWS} {}",
            ROWS + half,
            (ROWS + half) * (ROWS + half - 1) / 2
        )
    );
    assert_eq!(
        value(
            &mut connection,
            "SELECT count(*) || ' ' || count(i) || ' ' || count(DISTINCT j) FROM r"
        ),
        format!("{ROWS} {half} {ROWS}")
    );
    let _ = std::fs::remove_dir_all(&directory);
}
