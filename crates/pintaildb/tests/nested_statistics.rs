//! What is known of the values in LIST, ARRAY, MAP and STRUCT columns is read when a query asks for it, and only of the
//! columns it asks about: the first query after rows are written doesn't wait for the others.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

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

fn directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintail_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// Bytes of the blocks of tables that are in memory.
fn read(connection: &mut Connection) -> u64 {
    let sql = "SELECT sum(memory_usage_bytes) FROM pintaildb_memory() WHERE tag = 'BASE_TABLE'";
    rows(connection, sql)[0][0].parse().unwrap()
}

#[test]
fn a_query_reads_what_is_in_nested_columns_only_if_it_uses_them() {
    let directory = directory("nested_statistics_read");
    let path = directory.join("t.db").display().to_string();
    let open = || {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        rows(&mut connection, &format!("ATTACH '{path}' AS f; USE f"));
        connection
    };
    let mut connection = open();
    let columns = "i AS n, 'a longer text ' || (i % 1000) AS s";
    for sql in [
        format!("CREATE TABLE plain AS SELECT {columns} FROM range(300000) r(i)"),
        format!(
            "CREATE TABLE lists AS SELECT {columns}, [hash(i), hash(i + 1)] AS l, {{'a': hash(i + 2)}} AS st \
             FROM range(300000) r(i)"
        ),
        "CHECKPOINT".into(),
    ] {
        rows(&mut connection, &sql);
    }
    drop(connection);
    let mut used = Vec::new();
    for (table, values, query) in [
        ("plain", "", "sum(n)"),
        ("lists", ", [1], {'a': 1}", "sum(n)"),
        ("lists", ", [1], {'a': 1}", "count(l[1] + 1)"),
    ] {
        let mut connection = open();
        // with a new row what the file says of the columns is not all there is
        rows(&mut connection, &format!("INSERT INTO {table} VALUES (7, 'x'{values})"));
        let before = read(&mut connection);
        for sql in ["max(s)", query] {
            rows(&mut connection, &format!("SELECT {sql} FROM {table} WHERE n >= 0"));
        }
        used.push(read(&mut connection) - before);
    }
    // the lists take 4.8 MB, the structs half of that (and the tables don't start at the same place of a block)
    assert!(used[1] <= used[0] + (1 << 20), "{used:?} bytes");
    assert!(used[2] > used[0] + (3 << 20), "{used:?} bytes");
    let _ = std::fs::remove_dir_all(&directory);
}

/// A table in a file has the statistics of the same table in memory, which come from its rows as they are written.
#[test]
fn the_statistics_are_those_of_the_values() {
    let directory = directory("nested_statistics_values");
    let columns = [
        ("l", "BIGINT[]", "[i, i - 5000, NULL]"),
        ("e", "BIGINT[]", "[]"),
        ("d", "DOUBLE[]", "[i / 4, -0.0, 'nan'::DOUBLE]"),
        ("s", "VARCHAR[]", "['a longer text ' || i, 'é', NULL]"),
        ("a", "INTEGER[2]", "[i, -i]"),
        ("m", "MAP(VARCHAR, INTEGER)", "MAP {'k' || i: i, 'z': NULL}"),
        ("st", "STRUCT(a BIGINT, b VARCHAR)", "{'a': i, 'b': 'text ' || i}"),
        ("ll", "INTEGER[][]", "[[i], [], NULL, [i, 3]]"),
        (
            "ls",
            "STRUCT(a DATE, b BOOLEAN[])[]",
            "[{'a': DATE '2000-01-01' + i::INTEGER, 'b': [i > 9]}]",
        ),
        ("sm", "STRUCT(m MAP(INTEGER, INTEGER[]))", "{'m': MAP {i: [i, i + 1]}}"),
    ];
    let names: Vec<&str> = columns.iter().map(|(name, ..)| *name).collect();
    let definition = columns.map(|(name, ty, _)| format!("{name} {ty}")).join(", ");
    // each column NULL in other rows
    let values = columns
        .iter()
        .enumerate()
        .map(|(at, (.., value))| format!("CASE WHEN i % 97 != {at} THEN {value} END"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    rows(
        &mut connection,
        &format!(
            "ATTACH '{}' AS f (ROW_GROUP_SIZE 2048); ATTACH ':memory:' AS g",
            directory.join("t.db").display()
        ),
    );
    let both = |connection: &mut Connection, sql: &str| {
        for database in ["f", "g"] {
            rows(connection, &sql.replace("DB", database));
        }
    };
    let compare = |connection: &mut Connection, names: &[&str], what: &str| {
        for name in names {
            let of = |connection: &mut Connection, database: &str| {
                rows(connection, &format!("SELECT stats({name}) FROM {database}.t LIMIT 1"))
            };
            let (file, memory) = (of(connection, "f"), of(connection, "g"));
            assert_eq!(file, memory, "{what}: {name}");
            assert!(file[0][0].contains("child_stats"), "{what}: {name}: {file:?}");
        }
    };
    let insert =
        |from: usize, to: usize| format!("INSERT INTO DB.t SELECT i, 'v' || i, {values} FROM range({from}, {to}) r(i)");
    both(
        &mut connection,
        &format!("CREATE TABLE DB.t(n BIGINT, v VARCHAR, {definition})"),
    );
    both(&mut connection, &insert(0, 5000));
    compare(&mut connection, &names[..4], "inserted");
    // rows added where some columns were asked about and others not
    both(&mut connection, &insert(5000, 6000));
    compare(&mut connection, &names[2..7], "inserted again");
    both(&mut connection, "UPDATE DB.t SET v = 'w' WHERE n % 10 = 3");
    compare(&mut connection, &names, "a text updated");
    // what a transaction adds is not there once it is rolled back
    for end in ["ROLLBACK", "COMMIT"] {
        for database in ["f", "g"] {
            rows(&mut connection, "BEGIN");
            rows(&mut connection, &insert(6000, 9000).replace("DB", database));
            rows(
                &mut connection,
                &format!("SELECT stats(l), stats(st) FROM {database}.t LIMIT 1"),
            );
            rows(&mut connection, end);
        }
        compare(&mut connection, &names, end);
    }
    // a file that is opened again and gets a row
    both(&mut connection, "CHECKPOINT DB");
    both(&mut connection, &insert(9000, 9001));
    compare(&mut connection, &names, "a row after a checkpoint");
    // filters still find what they should, by columns whose rows went
    both(&mut connection, "DELETE FROM DB.t WHERE n < 4000 OR n > 8000");
    for (filter, count) in [
        ("l[1] = 5000", "1"),
        ("l[1] = 3999", "0"),
        ("st.a = 8000", "1"),
        ("st.a > 8000", "0"),
        ("m['k7000'] = 7000", "1"),
        ("a[2] = -4500", "1"),
        // 4001 rows, 41 of them NULL
        ("len(e) = 0", "3960"),
    ] {
        for database in ["f", "g"] {
            let sql = format!("SELECT count(*) FROM {database}.t WHERE {filter}");
            assert_eq!(rows(&mut connection, &sql), [[count]], "{sql}");
        }
    }
    drop(connection);
    let _ = std::fs::remove_dir_all(&directory);
}

/// Queries that want the same column at once all get its statistics, and those of other columns theirs.
#[test]
fn queries_at_once_get_the_same() {
    let directory = directory("nested_statistics_at_once");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        &format!("ATTACH '{}' AS f", directory.join("t.db").display()),
    );
    for round in 0..5 {
        rows(
            &mut connection,
            "CREATE OR REPLACE TABLE f.t AS SELECT i AS n, 'v' || i AS v, [i, i + 1] AS l, {'a': i} AS st \
             FROM range(200000) r(i)",
        );
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let database = &database;
                scope.spawn(move || {
                    let mut connection = database.connect().unwrap();
                    let (sql, expected) = match thread % 4 {
                        0 | 1 => ("SELECT count(*) FROM f.t WHERE l[2] = 200000", "1"),
                        2 => ("SELECT count(*) FROM f.t WHERE st.a >= 199990", "10"),
                        _ => ("SELECT max(n) FROM f.t", "199999"),
                    };
                    assert_eq!(rows(&mut connection, sql), [[expected]], "round {round}: {sql}");
                    let stats = rows(&mut connection, "SELECT stats(l) FROM f.t LIMIT 1");
                    assert!(stats[0][0].contains("200000"), "round {round}: {stats:?}");
                });
            }
        });
    }
    drop(connection);
    let _ = std::fs::remove_dir_all(&directory);
}
