//! `count(*)`, `min` and `max` that the bounds of row groups may answer look only at the columns they need: a filter on one
//! column does not read a list column beside it, whose elements it would take to know its bounds.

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

/// Bytes of the blocks of tables that are in memory.
fn read(connection: &mut Connection) -> u64 {
    let sql = "SELECT sum(memory_usage_bytes) FROM pintaildb_memory() WHERE tag = 'BASE_TABLE'";
    rows(connection, sql)[0][0].parse().unwrap()
}

#[test]
fn a_list_column_beside_the_filter_is_not_read() {
    let directory = std::env::temp_dir().join(format!("pintail_needed_zones_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("needed.db").display().to_string();
    let open = || {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        rows(&mut connection, &format!("ATTACH '{path}' AS f"));
        rows(&mut connection, "USE f");
        connection
    };
    // 3 row groups
    let columns = "SELECT i AS n, i % 7 AS m, CASE WHEN i % 5 != 0 THEN 's' || i END AS s";
    let mut connection = open();
    for sql in [
        format!("CREATE TABLE plain AS {columns} FROM range(300000) r(i)"),
        format!("CREATE TABLE lists AS {columns}, [hash(i), hash(i + 1), hash(i + 2)] AS l FROM range(300000) r(i)"),
        "CHECKPOINT".into(),
    ] {
        rows(&mut connection, &sql);
    }
    drop(connection);
    for (what, expected) in [
        ("count(*) FROM t WHERE n = 200000", vec!["1"]),
        ("count(*) FROM t WHERE n < 0", vec!["0"]),
        // answered by the bounds: all of the first row group and none of the others
        ("count(*) FROM t WHERE n < 122880", vec!["122880"]),
        (
            "count(*), min(n), max(n) FROM t WHERE n >= 122880",
            vec!["177120", "122880", "299999"],
        ),
        ("min(m), max(n) FROM t", vec!["0", "299999"]),
        (
            "min(m), count(*) FROM t WHERE n < 122880 AND m >= 0",
            vec!["0", "122880"],
        ),
        ("count(*) FROM t WHERE s = 's200001'", vec!["1"]),
        ("count(*) FROM t WHERE s IS NOT NULL", vec!["240000"]),
        ("max(m) FROM t WHERE n = 200000", vec!["3"]),
    ] {
        let mut blocks = Vec::new();
        for table in ["plain", "lists"] {
            let sql = format!("SELECT {}", what.replace("FROM t", &format!("FROM {table}")));
            // a new one for each query, with no block read yet
            let mut connection = open();
            let before = read(&mut connection);
            assert_eq!(rows(&mut connection, &sql), std::slice::from_ref(&expected), "{sql}");
            blocks.push(read(&mut connection) - before);
        }
        // (the tables don't start at the same place of a block)
        assert!(blocks[1] <= blocks[0] + (1 << 19), "{what}: {blocks:?} bytes");
    }
    // a filter on the list itself has its bounds still
    let mut connection = open();
    for (filter, count) in [
        ("len(l) = 3", "300000"),
        ("list_contains(l, hash(200000))", "3"),
        ("l[1] = hash(5)", "1"),
    ] {
        let sql = format!("SELECT count(*) FROM lists WHERE {filter}");
        assert_eq!(rows(&mut connection, &sql), [[count]], "{sql}");
    }
    drop(connection);
    let _ = std::fs::remove_dir_all(&directory);
}
