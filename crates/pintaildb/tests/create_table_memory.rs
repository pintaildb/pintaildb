//! `CREATE TABLE AS` and `COPY` into a database file on threads hold few rows at a small `memory_limit`.
//!
//! This file holds one test, so the peak memory of its process is the test's.

use pintaildb::{Connection, Database};

/// The peak resident memory of this process in MB, where the system reports it (`/proc` on Linux).
fn peak_resident_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? / 1024)
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[test]
fn threads_that_save_a_table_hold_few_rows() {
    let directory = std::env::temp_dir().join(format!("pintaildb-create-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let database = Database::open(directory.join("memory.db"), false).unwrap();
    let mut connection = database.connect().unwrap();
    run(&mut connection, "SET memory_limit = '200MB'");
    // 600 MB of rows, in a file of row groups that threads read
    let columns: Vec<String> = (0..24).map(|column| format!("i + {column} AS c{column}")).collect();
    let parquet = directory.join("source.parquet").display().to_string();
    run(
        &mut connection,
        &format!(
            "COPY (SELECT {} FROM range(3000000) r(i)) TO '{parquet}'",
            columns.join(", ")
        ),
    );
    let mut peaks = Vec::new();
    for threads in [1, 8] {
        run(&mut connection, &format!("SET threads = {threads}"));
        for sql in [
            format!("CREATE OR REPLACE TABLE t AS SELECT * FROM '{parquet}'"),
            format!("COPY t FROM '{parquet}' (FORMAT parquet)"),
        ] {
            // the peak starts over from what is resident now
            let _ = std::fs::write("/proc/self/clear_refs", "5");
            run(&mut connection, &sql);
            peaks.extend(peak_resident_mb());
        }
        let rows = connection.query("SELECT count(*) FROM t WHERE c23 - c0 = 23").unwrap();
        assert_eq!(rows.value(0, 0).try_to_string().unwrap(), "6000000");
    }
    println!("peaks in MB, CREATE TABLE AS and COPY, 1 thread and 8: {peaks:?}");
    assert!(peaks.iter().all(|peak| *peak < 500), "{peaks:?} MB");
    drop(connection);
    drop(database);
    let _ = std::fs::remove_dir_all(&directory);
}
