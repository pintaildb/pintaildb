//! `PhysicalGpuAggregate` (`docs/GPU_DESIGN.md`, G2): what the GPU adds up is what the CPU's aggregate gives, for each
//! query here, run both ways in this process. Where there is no GPU to use (a box without one, CI), the queries run on
//! the CPU both times and the test says so.

use std::sync::{Mutex, PoisonError};

use pintaildb_core::execution::gpu_aggregate::{gpu_name, set_forced};
use pintaildb_main::{ClientContext, DatabaseInstance};

/// What [`set_forced`] sets is the process's: one test at a time.
static FORCED: Mutex<()> = Mutex::new(());

/// The rows of `sql`, as text, sorted.
fn rows(context: &mut ClientContext, sql: &str) -> Vec<String> {
    let result = context.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| format!("{:?}", result.value(column, row)))
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect();
    rows.sort();
    rows
}

fn explain(context: &mut ClientContext, sql: &str) -> String {
    let result = context.query(&format!("EXPLAIN {sql}")).unwrap();
    (0..result.row_count())
        .map(|row| result.value(result.column_count() - 1, row).try_to_string().unwrap())
        .collect()
}

#[test]
fn gpu_sums_match_the_cpu() {
    let _alone = FORCED.lock().unwrap_or_else(PoisonError::into_inner);
    let gpu = gpu_name();
    eprintln!("GPU: {gpu:?}");
    let db = DatabaseInstance::new();
    let mut context = ClientContext::new(db);
    for sql in [
        // 600K rows: three batches of a thread, a partial one at the end
        "CREATE TABLE t AS SELECT i, (i % 7)::TINYINT AS k, (i % 3)::UTINYINT AS k2, \
             CASE WHEN i % 11 = 0 THEN NULL ELSE ((i % 100000) / 100)::DECIMAL(6,2) END AS d, \
             ((i * 37) % 2001 - 1000)::INTEGER AS v, CASE WHEN i % 5 = 0 THEN NULL ELSE i % 13 END AS n, \
             (i % 300)::SMALLINT AS many, CASE WHEN i % 7 = 3 THEN NULL ELSE i % 50 END AS kn \
         FROM range(600000) r(i)",
        "CREATE TABLE empty AS SELECT * FROM t LIMIT 0",
    ] {
        context.query(sql).unwrap();
    }
    let queries = [
        "SELECT sum(v), count(*), count(n), sum(d) FROM t",
        "SELECT k, sum(v), sum(v * 3 - 2), count(*), sum(d * (1 + d)) FROM t GROUP BY k",
        "SELECT k, k2, sum(n), count(n), sum(-v + n) FROM t GROUP BY k, k2",
        // a NULL group
        "SELECT CASE WHEN i % 4 = 0 THEN NULL ELSE k END AS g, sum(v) FROM t GROUP BY g",
        // 300 groups: more than the GPU's table holds with these sums, added up on the CPU
        "SELECT many, sum(v), sum(d), sum(n), count(n), count(*), sum(v * 2) FROM t GROUP BY many",
        "SELECT many, sum(v) FROM t GROUP BY many",
        // no rows, which only running it tells: one row of NULL and 0, and no group
        "SELECT sum(v), count(n), count(*) FROM t WHERE v * v = 7",
        "SELECT k, sum(v), count(*) FROM t WHERE v * v = 7 GROUP BY k",
        // a group (k = 3) whose values are all NULL
        "SELECT k, sum(kn), count(kn), count(*) FROM t GROUP BY k",
        // filtered in the scan, then summed
        "SELECT sum(v * k), count(*) FROM t WHERE i % 3 = 1 AND v > 0",
    ];
    let mut on_gpu = 0;
    for sql in queries {
        set_forced(false);
        let cpu = rows(&mut context, sql);
        set_forced(true);
        let plan = explain(&mut context, sql);
        let gpu_rows = rows(&mut context, sql);
        set_forced(false);
        assert_eq!(cpu, gpu_rows, "{sql}");
        if plan.contains("Gpu Aggregate") {
            on_gpu += 1;
        } else {
            eprintln!("on the CPU: {sql}");
        }
    }
    // these the GPU leaves to the CPU: no proof that the sum fits, an overflow the CPU reports, no columns to add up
    for sql in [
        "SELECT sum_no_overflow(v) FROM t",
        "SELECT sum(v), count(*) FROM empty",
        "SELECT sum(v::DOUBLE) FROM t",
        "SELECT sum(v) FILTER (k > 2) FROM t",
        "SELECT i, sum(v) FROM t GROUP BY i ORDER BY i LIMIT 5",
    ] {
        let cpu = rows(&mut context, sql);
        set_forced(true);
        let gpu_rows = rows(&mut context, sql);
        let plan = explain(&mut context, sql);
        set_forced(false);
        assert_eq!(cpu, gpu_rows, "{sql}");
        assert!(!plan.contains("Gpu Aggregate"), "{sql}: {plan}");
    }
    if gpu.is_ok() {
        assert_eq!(on_gpu, queries.len(), "every query here runs on the GPU");
    } else {
        assert_eq!(on_gpu, 0);
    }
}

/// `PhysicalGpuScan` (G3): over a file the GPU reads the blocks itself, and gives what the CPU gives; where the data
/// rules it out (NULLs, deleted rows, rows not yet in the file), the answers are still the CPU's.
#[cfg(target_os = "macos")]
#[test]
fn gpu_scans_of_a_file_match_the_cpu() {
    let _alone = FORCED.lock().unwrap_or_else(PoisonError::into_inner);
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-scan-{}.db", std::process::id()));
    let path = path.to_str().unwrap();
    let _ = std::fs::remove_file(path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(std::path::Path::new(path), false).unwrap());
        context
            .query(
                "CREATE TABLE t AS SELECT i, (i % 7)::TINYINT AS k, \
                     CASE i % 5 WHEN 0 THEN 'A' WHEN 1 THEN 'N' ELSE 'R' END AS flag, \
                     'status ' || (i // 200000) AS status, ((i % 100000) / 100)::DECIMAL(15,2) AS price, \
                     ((i * 37) % 11)::DECIMAL(15,2) / 100 AS unused, ((i * 37) % 2001 - 1000)::INTEGER AS v, \
                     DATE '1992-01-01' + ((i * 7919) % 2500)::INTEGER AS day, 42 AS same, \
                     CASE WHEN i = 400000 THEN NULL ELSE i % 13 END AS n, (i % 300)::SMALLINT AS many, \
                     'name ' || (i % 1000) AS name, (i % 3)::UTINYINT AS third \
                 FROM range(600000) r(i)",
            )
            .unwrap();
        context.query("CHECKPOINT").unwrap();
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(std::path::Path::new(path), false).unwrap());
    // on the GPU to the end
    let scanned = [
        "SELECT flag, status, sum(price), sum(price * (1 - price)), sum(v), count(*) FROM t \
         WHERE day <= DATE '1998-09-02' GROUP BY flag, status",
        "SELECT sum(v * 3), count(*), count(v) FROM t \
         WHERE day >= DATE '1994-01-01' AND day < DATE '1995-01-01' AND price BETWEEN 5.5 AND 700 AND v < 24",
        "SELECT k, third, sum(v), sum(same), sum(i) FROM t GROUP BY k, third",
        "SELECT k, count(*) FROM t WHERE v > 0 OR same = 41 GROUP BY k",
        "SELECT many, sum(v) FROM t GROUP BY many",
        // the zone maps rule out row groups; the last has no rows, or next to none
        "SELECT flag, sum(v) FROM t WHERE i < 130000 GROUP BY flag",
        "SELECT sum(v), count(*) FROM t WHERE i > 599990 AND v > 5",
        "SELECT flag, sum(v) FROM t WHERE v = 7 AND price = 3.21 AND k = 1 GROUP BY flag",
    ];
    // planned for the GPU, or not, and for the CPU to do: a NULL, 1000 strings, an integer of no known range
    let others = [
        "SELECT k, flag, sum(v), sum(same), sum(i) FROM t GROUP BY k, flag",
        "SELECT flag, sum(n), count(n) FROM t GROUP BY flag",
        "SELECT name, sum(v) FROM t GROUP BY name",
        "SELECT upper(flag) || 'x' AS f, sum(v) FROM t GROUP BY f",
    ];
    let has_gpu = gpu_name().is_ok();
    let check = |context: &mut ClientContext, planned: bool, sql: &str| {
        set_forced(false);
        let cpu = rows(context, sql);
        set_forced(true);
        let plan = explain(context, sql);
        let gpu = rows(context, sql);
        set_forced(false);
        assert_eq!(cpu, gpu, "{sql}");
        if planned && has_gpu {
            assert!(plan.contains("Gpu Scan Aggregate"), "{sql}: {plan}");
        } else if has_gpu {
            eprintln!("planned for the GPU: {}: {sql}", plan.contains("Gpu Scan Aggregate"));
        }
    };
    for sql in scanned {
        check(&mut context, true, sql);
    }
    for sql in others {
        check(&mut context, false, sql);
    }
    // rows after the file's, changed and deleted rows
    for change in [
        "CREATE TABLE more AS SELECT * FROM t WHERE i < 5000",
        "INSERT INTO t SELECT * FROM more",
        "UPDATE t SET v = v + 1 WHERE i % 1000 = 3",
        "DELETE FROM t WHERE i BETWEEN 100000 AND 250000",
        "CHECKPOINT",
    ] {
        context.query(change).unwrap();
        for sql in scanned {
            check(&mut context, false, sql);
        }
    }
    // in a transaction that has changed it
    context.query("BEGIN").unwrap();
    context.query("DELETE FROM t WHERE k = 2").unwrap();
    for sql in scanned {
        check(&mut context, false, sql);
    }
    context.query("ROLLBACK").unwrap();
    for sql in scanned {
        check(&mut context, false, sql);
    }
    drop(context);
    let _ = std::fs::remove_file(path);
}
