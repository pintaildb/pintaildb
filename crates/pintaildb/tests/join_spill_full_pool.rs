//! A hash join whose build side is too small to be worth spilling holds its rows past its part of the memory limit;
//! when the pool has no room for them either, the join spills them rather than fail. Here an exchange splits the
//! build of lineitem into three, each too small to spill, while the TPC-H tables fill most of a 16 MiB pool.

use pintaildb::{Connection, Database};
use pintaildb_core::execution::exchange::forced::with_forced_partitions;

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// With the optimizer off, lineitem is the build side, split three ways by the exchanges (streaming_limit_pipeline_flush.test
/// of the corpus, which ran out of memory with forced exchanges at 16 MiB).
const QUERIES: &[&str] = &[
    "SELECT o.o_orderkey FROM (SELECT l.o_orderkey FROM orders l LEFT JOIN lineitem li ON li.l_orderkey = l.o_orderkey \
     WHERE l.o_orderkey = 1 LIMIT 1) AS filtered JOIN orders o ON TRUE WHERE o.o_orderkey = 1",
    "SELECT count(*), sum(hash(o_comment, l_comment)) FROM orders LEFT JOIN lineitem ON o_orderkey = l_orderkey",
];

#[test]
fn small_builds_spill_when_the_pool_is_full() {
    let directory = std::env::temp_dir().join(format!("pintail-join-spill-full-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    run(&mut c, "CALL dbgen(sf = 0.01)");
    run(&mut c, "PRAGMA disable_optimizer");
    for query in QUERIES {
        for threads in [1, 4] {
            run(&mut c, &format!("SET threads = {threads}"));
            run(&mut c, "RESET memory_limit");
            let unlimited = one(&mut c, query);
            run(&mut c, "SET memory_limit = '16MiB'");
            let limited = with_forced_partitions(Some(3), || one(&mut c, query));
            assert_eq!(limited, unlimited, "{query} on {threads} threads");
        }
    }
    run(&mut c, "RESET memory_limit");
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}
