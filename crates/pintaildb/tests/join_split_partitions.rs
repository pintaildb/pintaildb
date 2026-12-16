//! A spilled partition of a hash join whose build rows don't fit in the pool is split into parts by more bits of its
//! keys' hash, its build and probe rows alike, and each part joins on its own. Forced spilling (`debug_force_external`)
//! splits every partition past 256 KiB, so these joins split theirs: every join type gives what it gives in memory,
//! with NULL keys on both sides and a key that most rows share, which no split can divide.

use pintaildb::{Connection, Database};

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

const QUERIES: &[&str] = &[
    "SELECT count(*), sum(hash(b.s, p.v)) FROM probe p JOIN build b ON p.k = b.k",
    "SELECT count(*), count(b.s), sum(hash(b.s, p.v)) FROM probe p LEFT JOIN build b ON p.k = b.k",
    "SELECT count(*), count(p.v), sum(hash(b.s, p.v)) FROM probe p RIGHT JOIN build b ON p.k = b.k",
    "SELECT count(*), count(p.v), count(b.s), sum(hash(b.s, p.v)) FROM probe p FULL JOIN build b ON p.k = b.k",
    "SELECT count(*), sum(hash(p.v)) FROM probe p SEMI JOIN build b ON p.k = b.k",
    "SELECT count(*), sum(hash(p.v)) FROM probe p ANTI JOIN build b ON p.k = b.k",
    "SELECT count(*), sum(hash(b.s)) FROM build b SEMI JOIN probe p ON p.k = b.k",
    "SELECT count(*), sum(hash(b.s)) FROM build b ANTI JOIN probe p ON p.k = b.k",
];

#[test]
fn split_partitions_join_as_in_memory() {
    let directory = std::env::temp_dir().join(format!("pintail-join-split-partitions-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    // 150,000 build rows: each of the 64 partitions holds about 400 KB, which forced spilling splits; every 13th key
    // NULL, and a tenth of the rows share key 7
    run(
        &mut c,
        "CREATE TABLE build AS SELECT CASE WHEN i % 13 = 0 THEN NULL WHEN i % 10 = 0 THEN 7 ELSE i END AS k, \
         md5(i::VARCHAR) AS s FROM range(150000) r(i)",
    );
    run(
        &mut c,
        "CREATE TABLE probe AS SELECT CASE WHEN i % 17 = 0 THEN NULL WHEN i % 1000 = 0 THEN 7 ELSE (i * 3) % 225000 END \
         AS k, i AS v FROM range(200000) r(i)",
    );
    for query in QUERIES {
        for threads in [1, 4] {
            run(&mut c, &format!("SET threads = {threads}"));
            run(&mut c, "SET debug_force_external = false");
            let in_memory = one(&mut c, query);
            run(&mut c, "SET debug_force_external = true");
            assert_eq!(one(&mut c, query), in_memory, "{query} on {threads} threads");
        }
    }
    run(&mut c, "SET debug_force_external = false");
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}
