//! A partitioned COPY of a FULL OUTER join, and the query that reads its files back, within a `memory_limit` far below
//! what the tables and the join take. In 0.2.8 the query sometimes ran out of memory: the tables, which gave way for its
//! blocks, made room that another thread took first (partitioned_full_outer_hash_join.test of the corpus, with forced
//! exchanges and spilling at 16 MiB).

use pintaildb::{Connection, Database};
use pintaildb_core::execution::exchange::forced::with_forced_partitions;

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

/// What tells the rows of the export apart from any others, whatever their order.
const SUMMARY: &str = "count(*), count(ak), count(bk), sum(v), sum(w), sum(hash(ak, v, bk, w, part)::HUGEINT)";

#[test]
fn exports_within_a_low_limit_have_all_rows() {
    let directory = std::env::temp_dir().join(format!("pintaildb-partitioned-copy-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}/tmp'", directory.display()));
    run(&mut c, "SET partitioned_write_flush_threshold = 4096");
    run(
        &mut c,
        "CREATE TABLE a AS SELECT i AS k, i % 1000 AS v FROM range(400000) t(i)",
    );
    run(
        &mut c,
        "CREATE TABLE b AS SELECT i * 2 AS k, i % 7 AS w FROM range(400000) t(i)",
    );
    for parts in [1, 2, 30] {
        let join = format!(
            "SELECT a.k AS ak, a.v, b.k AS bk, b.w, (hash(a.k, b.k) % {parts})::BIGINT AS part \
             FROM a FULL OUTER JOIN b ON a.k = b.k"
        );
        run(&mut c, "RESET memory_limit");
        run(&mut c, "SET debug_force_external = false");
        run(&mut c, "SET threads = 4");
        let expected = row(&mut c, &format!("SELECT {SUMMARY} FROM ({join})"));
        assert_eq!(expected[..3], ["600000", "400000", "400000"]);
        run(&mut c, "SET memory_limit = '8MiB'");
        run(&mut c, "SET debug_force_external = true");
        for (format, threads, exchanges) in [
            ("parquet", 1, None),
            ("parquet", 8, None),
            ("parquet", 8, Some(3)),
            ("csv", 1, None),
            ("csv", 8, Some(3)),
        ] {
            let case = format!("{format}, {parts} partitions, {threads} threads, exchanges {exchanges:?}");
            let path = directory.join(format!("out-{format}"));
            let _ = std::fs::remove_dir_all(&path);
            let path = path.display();
            let types = match format {
                // (by default, one buffer of the reader is larger than the limit)
                "csv" => {
                    ", types = {'ak': 'BIGINT', 'v': 'BIGINT', 'bk': 'BIGINT', 'w': 'BIGINT'}, \
                     max_line_size = 65536, buffer_size = 262144"
                }
                _ => "",
            };
            run(&mut c, &format!("SET threads = {threads}"));
            let read = with_forced_partitions(exchanges, || {
                run(
                    &mut c,
                    &format!("COPY ({join}) TO '{path}' (FORMAT {format}, PARTITION_BY (part))"),
                );
                row(
                    &mut c,
                    &format!(
                        "SELECT {SUMMARY} FROM read_{format}('{path}/**/*.{format}', hive_partitioning = true, \
                         hive_types = {{'part': BIGINT}}{types})"
                    ),
                )
            });
            assert_eq!(read, expected, "{case}");
        }
    }
    drop(c);
    std::fs::remove_dir_all(&directory).unwrap();
}
