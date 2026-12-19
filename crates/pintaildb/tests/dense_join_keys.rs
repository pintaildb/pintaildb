//! A hash join on one integer equality whose build keys are close together finds the group of a probe key by its
//! value in an array, not by its hash (TPC-H Q16's part keys and its `p_size IN (...)`). Its rows must be those of
//! the same join keyed by the bytes of its values, which a cast of the keys to VARCHAR forces: with NULLs, negative
//! values, duplicates, probe keys below, above and between the build keys, keys of each integer width, build keys too
//! far apart for an array, and every join type, in memory and from a file, on one thread and several.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

fn fill(connection: &mut Connection) {
    for sql in [
        // probe keys from below the build keys to above them, some NULL
        "CREATE TABLE p AS SELECT i AS id, \
           CASE WHEN i % 31 = 0 THEN NULL ELSE (i % 9000) - 3000 END::BIGINT AS k, \
           CASE WHEN i % 37 = 0 THEN NULL ELSE (i % 900) - 300 END::INTEGER AS k32, \
           ((i % 300) - 100)::SMALLINT AS k16, \
           ((i % 200) - 100)::TINYINT AS k8, \
           (i % 9000) * 1000003 AS far \
         FROM range(20000) r(i)",
        // build keys: every third value of a range, negatives and duplicates, some NULL
        "CREATE TABLE b AS SELECT i AS bid, \
           CASE WHEN i % 41 = 0 THEN NULL ELSE (i * 3 % 6000) - 2000 END::BIGINT AS k, \
           CASE WHEN i % 43 = 0 THEN NULL ELSE (i * 3 % 600) - 200 END::INTEGER AS k32, \
           ((i * 3 % 240) - 80)::SMALLINT AS k16, \
           ((i * 3 % 150) - 75)::TINYINT AS k8, \
           (i * 3 % 9000) * 1000003 AS far \
         FROM range(2000) r(i)",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn check(database: &Database) {
    let mut connection = database.connect().unwrap();
    let joins = [
        "SELECT p.id, b.bid FROM p JOIN b ON {}",
        "SELECT p.id, b.bid FROM p LEFT JOIN b ON {}",
        "SELECT p.id, b.bid FROM p RIGHT JOIN b ON {}",
        "SELECT p.id, b.bid FROM p FULL JOIN b ON {}",
        "SELECT p.id FROM p SEMI JOIN b ON {}",
        "SELECT p.id FROM p ANTI JOIN b ON {}",
        "SELECT count(*), sum(p.id), sum(b.bid) FROM p, b WHERE {}",
    ];
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        for column in ["k", "k32", "k16", "k8", "far"] {
            let dense = format!("p.{column} = b.{column}");
            let hashed = format!("p.{column}::VARCHAR = b.{column}::VARCHAR");
            for join in joins {
                let fast = join.replace("{}", &dense);
                let slow = join.replace("{}", &hashed);
                assert_eq!(rows(&mut connection, &fast), rows(&mut connection, &slow), "{fast}");
            }
            // a MARK join of IN with a list, and with a subquery
            let fast = format!("SELECT id, {column} IN (SELECT {column} FROM b) FROM p");
            let slow = format!("SELECT id, {column}::VARCHAR IN (SELECT {column}::VARCHAR FROM b) FROM p");
            assert_eq!(rows(&mut connection, &fast), rows(&mut connection, &slow), "{fast}");
        }
        let fast = "SELECT id, k16 IN (49, 14, 23, 45, 19, 3, 36, 9, -7) FROM p";
        let slow = "SELECT id, k16::VARCHAR IN ('49', '14', '23', '45', '19', '3', '36', '9', '-7') FROM p";
        assert_eq!(rows(&mut connection, fast), rows(&mut connection, slow), "{fast}");
    }
}

#[test]
fn dense_keys_match_hashed_keys() {
    let memory = Database::open_in_memory().unwrap();
    fill(&mut memory.connect().unwrap());
    check(&memory);

    let directory = std::env::temp_dir().join(format!("pintail-dense-join-keys-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("dense_join_keys.db");
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        fill(&mut database.connect().unwrap());
        database.connect().unwrap().query("CHECKPOINT").unwrap();
    }
    let file = Database::open(&path, true).unwrap();
    check(&file);
    drop(file);
    let _ = std::fs::remove_dir_all(&directory);
}

/// A build side of more unique keys than a cache holds (a primary key of 100,000 rows, every other value of a range,
/// some NULL) still finds each probe row's match in one read of an array: its rows are those of the join keyed by
/// strings, with probe keys below, above and between the build keys, on one thread and several, and with the build
/// side spilled to files.
#[test]
fn unique_keys_of_a_large_build_match_hashed_keys() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        "CREATE TABLE big AS SELECT i AS bid, CASE WHEN i % 997 = 0 THEN NULL ELSE i * 2 - 1000 END::BIGINT AS k, \
           'name ' || i AS name FROM range(100000) r(i)",
        "CREATE TABLE probe AS SELECT i AS id, CASE WHEN i % 89 = 0 THEN NULL ELSE i % 220000 - 2000 END::BIGINT AS k \
         FROM range(300000) r(i)",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let joins = [
        "SELECT probe.id, big.bid, big.name FROM probe JOIN big ON {}",
        "SELECT count(*), sum(probe.id), sum(big.bid) FROM probe, big WHERE {}",
        "SELECT big.name, count(*) FROM probe JOIN big ON {} GROUP BY big.name",
    ];
    for settings in [
        "SET threads = 1",
        "SET threads = 4",
        "SET threads = 4; SET debug_force_external = true",
        "SET threads = 1; SET debug_force_external = true",
    ] {
        for setting in settings.split("; ") {
            connection.query(setting).unwrap();
        }
        for join in joins {
            let fast = join.replace("{}", "probe.k = big.k");
            let slow = join.replace("{}", "probe.k::VARCHAR = big.k::VARCHAR");
            let (fast_rows, slow_rows) = (rows(&mut connection, &fast), rows(&mut connection, &slow));
            assert!(fast_rows.len() > 1 || join.contains("count(*), sum"), "{fast}");
            assert_eq!(fast_rows, slow_rows, "{settings}: {fast}");
        }
    }
}
