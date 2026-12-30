//! `PhysicalGpuAggregate` (`docs/GPU_DESIGN.md`, G2): what the GPU adds up is what the CPU's aggregate gives, for each
//! query here, run both ways in this process. Where there is no GPU to use (a box without one, CI), the queries run on
//! the CPU both times and the test says so.

use pintaildb_core::execution::gpu_aggregate::gpu_name;
use pintaildb_core::execution::result_stream::StreamItem;
use pintaildb_database::{ClientContext, DatabaseInstance};

/// On Linux, has the blocks of files where the GPU can read them, as in the shell.
#[global_allocator]
static ALLOCATOR: pintaildb_common::alloc::PintailAllocator = pintaildb_common::alloc::PintailAllocator;

/// Sets `gpu`.
fn gpu(context: &mut ClientContext, mode: &str) {
    context.query(&format!("SET gpu = '{mode}'")).unwrap();
}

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
    let name = gpu_name();
    eprintln!("GPU: {name:?}");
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
        gpu(&mut context, "off");
        let cpu = rows(&mut context, sql);
        gpu(&mut context, "force");
        let plan = explain(&mut context, sql);
        let gpu_rows = rows(&mut context, sql);
        gpu(&mut context, "off");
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
        gpu(&mut context, "force");
        let gpu_rows = rows(&mut context, sql);
        let plan = explain(&mut context, sql);
        gpu(&mut context, "off");
        assert_eq!(cpu, gpu_rows, "{sql}");
        assert!(!plan.contains("Gpu Aggregate"), "{sql}: {plan}");
    }
    if name.is_ok() {
        assert_eq!(on_gpu, queries.len(), "every query here runs on the GPU");
    } else {
        assert_eq!(on_gpu, 0);
    }
}

/// A sum nested as deep as the kernels take: with NULLs a batch's program is one deeper, so such a sum is the CPU's from the
/// start, and does not fail while it runs.
#[test]
fn gpu_leaves_deep_sums_to_the_cpu() {
    let mut context = ClientContext::new(DatabaseInstance::new());
    context
        .query(
            "CREATE TABLE t AS SELECT (i % 100)::INTEGER AS v, CASE WHEN i % 5 > 0 THEN (i % 13)::INTEGER END AS n \
             FROM range(300000) r(i)",
        )
        .unwrap();
    let mut on_gpu = Vec::new();
    for depth in [1, 62, 63, 64, 65] {
        let sum = (0..depth).fold("v".to_string(), |sum, _| format!("({sum} + n)"));
        let sql = format!("SELECT sum({sum}), count(*) FROM t");
        gpu(&mut context, "off");
        let cpu = rows(&mut context, &sql);
        gpu(&mut context, "force");
        assert_eq!(rows(&mut context, &sql), cpu, "{depth} additions");
        if explain(&mut context, &sql).to_lowercase().contains("gpu") {
            on_gpu.push(depth);
        }
    }
    if gpu_name().is_ok() {
        assert_eq!(on_gpu, [1, 62, 63]);
    }
}

/// `PhysicalGpuScan` (G3): over a file the GPU reads the blocks itself, and gives what the CPU gives; where the data
/// rules it out (NULLs, deleted rows, rows not yet in the file), the answers are still the CPU's.
#[test]
fn gpu_scans_of_a_file_match_the_cpu() {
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
                     ((i * 37) % 11)::DECIMAL(15,2) / 100 AS unused, ((hash(i) % 2001)::INTEGER - 1000) AS v, \
                     DATE '1992-01-01' + (hash(i + 1) % 2500)::INTEGER AS day, 42 AS same, \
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
        gpu(context, "off");
        let cpu = rows(context, sql);
        gpu(context, "force");
        let plan = explain(context, sql);
        let on_gpu = rows(context, sql);
        gpu(context, "off");
        assert_eq!(cpu, on_gpu, "{sql}");
        if planned && has_gpu {
            assert!(plan.contains("Gpu Scan Aggregate"), "{sql}: {plan}");
            gpu(context, "force");
            let analyzed = explain(context, &format!("ANALYZE {sql}"));
            gpu(context, "off");
            assert!(analyzed.contains("GPU Time"), "{sql}: {analyzed}");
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

/// `gpu = 'auto'`: a query runs on the GPU once its kernel is compiled, which happens while the CPU runs it, and only
/// where the GPU can read many rows as they are stored.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn auto_picks_the_gpu_where_it_is_faster() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-auto-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE big AS SELECT i, (hash(i) % 5000)::INTEGER AS v, \
                 CASE i % 3 WHEN 0 THEN 'a' WHEN 1 THEN 'b' ELSE 'c' END AS s, \
                 CASE WHEN i = 77 THEN NULL ELSE (hash(i) % 900)::INTEGER END AS n, \
                 (i + (i * 7919) % 3)::BIGINT AS d, (hash(i // 50) % 1000)::INTEGER AS runs, \
                 'name ' || (hash(i) % 1000) AS names, (hash(i, 3) % 200000)::BIGINT * 100003001 AS wide, \
                 TIMESTAMP '2023-01-01' + to_seconds((hash(i, 4) % 20000000)::BIGINT) AS moment, \
                 (hash(i, 5) % 4000000)::INTEGER AS dense, (hash(i, 6) % 3000000)::BIGINT * 1009 AS pairs \
             FROM range(6000000) r(i)",
            "CREATE TABLE small AS SELECT * FROM big LIMIT 1000000",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    if gpu_name().is_err() || std::env::var_os("PINTAILDB_GPU").is_some() {
        eprintln!("no GPU, or auto is something else here");
        return;
    }
    let planned = |context: &mut ClientContext, sql: &str| explain(context, sql).contains("Gpu Scan Aggregate");
    // `d` is stored as differences and `runs` as runs, which the GPU decodes itself, and `n` has a NULL
    let sql = "SELECT s, sum(v * 2), sum(d), sum(runs), sum(n), count(n), count(*) FROM big WHERE v < 4000 GROUP BY s";
    // blocks that are only on disk are the CPU's to read, and no kernel is compiled meanwhile
    gpu(&mut context, "auto");
    for _ in 0..5 {
        assert!(!planned(&mut context, sql));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let cpu = {
        gpu(&mut context, "off");
        rows(&mut context, sql)
    };
    assert!(!planned(&mut context, sql));
    for _ in 0..5 {
        assert!(!planned(&mut context, sql));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // the default here is `auto`
    context.query("RESET gpu").unwrap();
    let mode = context.query("SELECT current_setting('gpu')").unwrap();
    assert_eq!(mode.value(0, 0).try_to_string().unwrap(), "auto");
    // the first time nothing is compiled; some time after that it is
    assert!(!planned(&mut context, sql), "no query waits for its kernel");
    let mut tries = 0;
    while !planned(&mut context, sql) {
        assert_eq!(rows(&mut context, sql), cpu);
        tries += 1;
        assert!(tries < 1000, "the kernel is never ready");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(rows(&mut context, sql), cpu);
    let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
    assert!(analyzed.contains("GPU Time"), "{analyzed}");
    // another constant is the same kernel
    assert!(planned(&mut context, &sql.replace("4000", "3999")));
    // a CPU of one thread is slower with all of these; with four it depends on how many rows a filter leaves, and with eight
    // starting the GPU takes longer than they do
    for (sql, four_threads) in [
        ("SELECT v, sum(d) FROM big GROUP BY v", false),
        ("SELECT v, sum(d) FROM big WHERE n < 270 GROUP BY v", true),
        ("SELECT v, sum(d) FROM big WHERE s <> 'a' AND n < 800 GROUP BY v", true),
        ("SELECT v, sum(d) FROM big WHERE s = 'a' GROUP BY v", true),
        ("SELECT sum(v), max(d) FROM big WHERE n < 270", true),
        ("SELECT s, sum(v) FROM small GROUP BY s", false),
    ] {
        context.query("SET threads = 1").unwrap();
        // what is not in memory yet is the CPU's to read
        rows(&mut context, sql);
        let mut tries = 0;
        while !planned(&mut context, sql) {
            tries += 1;
            assert!(tries < 1000, "the kernel is never ready: {sql}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // that kernel is the one for this too
        context.query("SET threads = 8").unwrap();
        assert!(!planned(&mut context, sql), "{sql}");
        context.query("SET threads = 4").unwrap();
        assert_eq!(planned(&mut context, sql), four_threads, "{sql}");
        let auto = rows(&mut context, sql);
        gpu(&mut context, "off");
        assert_eq!(auto, rows(&mut context, sql), "{sql}");
        gpu(&mut context, "auto");
    }
    // groups for a table that all batches share, whose kernel is ready some time after too, and for a hash table. The CPU is
    // faster with several threads where few rows have a group or a place in that table each, and where unique keys are in order
    for (many, one_thread, four_threads) in [
        ("SELECT s, v, sum(d), max(i) FROM big GROUP BY s, v", true, true),
        ("SELECT wide, sum(d), count(n) FROM big GROUP BY wide", true, true),
        (
            "SELECT date_trunc('hour', moment) AS h, sum(v), count(s) FROM big WHERE s <> 'b' GROUP BY h",
            true,
            true,
        ),
        ("SELECT dense, sum(d) FROM big GROUP BY dense", true, true),
        (
            "SELECT dense, sum(d) FROM big WHERE n < 200 GROUP BY dense",
            true,
            false,
        ),
        ("SELECT pairs, sum(d) FROM big GROUP BY pairs", true, false),
        (
            "SELECT count(*), sum(x) FROM (SELECT i, v, sum(d) AS x FROM big GROUP BY i, v)",
            true,
            false,
        ),
        ("SELECT i, sum(v) FROM big GROUP BY i", false, false),
    ] {
        gpu(&mut context, "off");
        let cpu = rows(&mut context, many);
        gpu(&mut context, "auto");
        context.query("SET threads = 1").unwrap();
        let mut tries = 0;
        while one_thread && !planned(&mut context, many) {
            tries += 1;
            assert!(tries < 1000, "the kernel is never ready: {many}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for (threads, picked) in [(1, one_thread), (4, four_threads)] {
            context.query(&format!("SET threads = {threads}")).unwrap();
            for _ in 0..if picked { 1 } else { 5 } {
                assert_eq!(planned(&mut context, many), picked, "{threads} threads: {many}");
                std::thread::sleep(std::time::Duration::from_millis(if picked { 0 } else { 50 }));
            }
            assert!(rows(&mut context, many) == cpu, "{threads} threads: {many}");
        }
        let analyzed = explain(&mut context, &format!("ANALYZE {many}"));
        assert_eq!(analyzed.contains("GPU Time"), four_threads, "{analyzed}");
        assert!(!analyzed.contains("Ran on the CPU"), "{analyzed}");
    }
    // these stay on the CPU however often they run: few rows, few rows the zone maps leave, few rows a filter leaves for many
    // groups, strings of too many values for their dictionary, and one integer column of few values
    for sql in [
        "SELECT wide, sum(d) FROM big WHERE n < 9 GROUP BY wide",
        "SELECT sum(v) FROM small",
        "SELECT sum(v) FROM big WHERE i < 1000000",
        "SELECT names, count(*) FROM big GROUP BY names",
        "SELECT v, sum(d) FROM big GROUP BY v",
    ] {
        for _ in 0..5 {
            assert!(!planned(&mut context, sql), "{sql}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    // rows after the file's are the CPU's to decode, the rest still the GPU's
    context
        .query("INSERT INTO big VALUES (6000000, 1, 'a', NULL, 1, 1, 'b', 5, NULL, 1, 1)")
        .unwrap();
    gpu(&mut context, "off");
    let cpu = rows(&mut context, sql);
    gpu(&mut context, "auto");
    assert_eq!(rows(&mut context, sql), cpu);
    let error = context.query("SET gpu = 'on'").unwrap_err().to_string();
    assert!(error.contains("GpuMode"), "{error}");
    drop(context);
    // a first run whose blocks are on disk: the GPU's where the CPU takes much longer than the kernel does to compile, and the
    // CPU's again if it is not ready in time
    for (sql, threads, limit, picked) in [
        (
            "SELECT date_trunc('minute', moment) AS m, sum(d) FROM big WHERE v < 4500 GROUP BY m",
            1,
            "2GB",
            true,
        ),
        (
            "SELECT date_trunc('day', moment) AS m, sum(d) FROM big WHERE v < 100 GROUP BY m",
            1,
            "2GB",
            false,
        ),
        (
            "SELECT date_trunc('hour', moment) AS m, max(d) FROM big WHERE v < 4500 GROUP BY m",
            8,
            "2GB",
            false,
        ),
        (
            "SELECT date_trunc('hour', moment) AS m, min(d) FROM big WHERE v < 4500 GROUP BY m",
            1,
            "500MB",
            false,
        ),
    ] {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        context.query(&format!("SET threads = {threads}")).unwrap();
        context.query(&format!("SET memory_limit = '{limit}'")).unwrap();
        gpu(&mut context, "auto");
        let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
        assert_eq!(analyzed.contains("Gpu Scan Aggregate"), picked, "{sql}: {analyzed}");
        let ran = analyzed.contains("GPU Time") || analyzed.contains("the GPU was not ready in time");
        assert_eq!(ran, picked, "{sql}: {analyzed}");
        drop(context);
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        context.query(&format!("SET threads = {threads}")).unwrap();
        let first = rows(&mut context, sql);
        gpu(&mut context, "off");
        assert_eq!(first, rows(&mut context, sql), "{sql}");
    }
    // blocks of batches under way that do not fit in memory
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    context.query("SET threads = 2").unwrap();
    context.query("SET memory_limit = '30MB'").unwrap();
    gpu(&mut context, "off");
    let sql = "SELECT s, sum(v), sum(d), max(wide), max(dense), max(pairs) FROM big GROUP BY s";
    let cpu = rows(&mut context, sql);
    gpu(&mut context, "force");
    let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
    assert!(
        analyzed.contains("Ran on the CPU: no memory for the blocks"),
        "{analyzed}"
    );
    assert_eq!(rows(&mut context, sql), cpu);
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// Integers stored as differences to the value before: every type, up and down, also where a type has no sign but the
/// differences do, and in groups of rows that are shorter than the others.
#[test]
fn gpu_reads_differences() {
    for mode in ["delta_for", "constant_delta", "auto"] {
        let path = std::env::temp_dir().join(format!("pintaildb-gpu-delta-{mode}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // the constant ones have steps that are all the same
        let step = |of: &str| {
            if mode == "constant_delta" {
                "0".into()
            } else {
                format!("(hash(i) % {of})")
            }
        };
        {
            let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
            context
                .query(&format!("SET debug_force_bitpacking_mode = '{mode}'"))
                .unwrap();
            let sql = format!(
                "CREATE TABLE t AS SELECT i, (i // 2048 % 3)::INTEGER AS g, \
                     (i * 4 + {})::BIGINT AS up, (5000000000 - i * 10000 - {})::BIGINT AS down, \
                     (i * 3 - 900000 + {})::INTEGER AS across, (4294967295 - i * 5 - {})::UINTEGER AS u32, \
                     (3000000000 + i * 2 + {})::UINTEGER AS high, (i % 2048 * 15 - 16000 + {})::SMALLINT AS s, \
                     (65000 - i % 2048 * 30 - {})::USMALLINT AS u16, (255 - i % 2048 // 9)::UTINYINT AS u8, \
                     DATE '1992-01-01' + (i // 150 + {})::INTEGER AS day \
                 FROM range(400123) r(i)",
                step("4"),
                step("9000"),
                step("3"),
                step("5"),
                step("2"),
                step("15"),
                step("30"),
                step("3"),
            );
            context.query(&sql).unwrap();
            context.query("CHECKPOINT").unwrap();
        }
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "SELECT g, sum(up), sum(down), count(*) FROM t WHERE across > 0 GROUP BY g",
            "SELECT sum(across), sum(u32), sum(high), count(*) FROM t WHERE up BETWEEN 100000 AND 1200000",
            "SELECT g, sum(s::INTEGER), sum(u16), sum(u8), sum(u32) FROM t WHERE day > DATE '1993-03-04' GROUP BY g",
            "SELECT count(*) FROM t WHERE u32 < 4293967295 AND high > 3000300000 AND s < 0 AND u16 > 40000",
            "SELECT sum(u16::INTEGER * 2 - s), sum(u8) FROM t WHERE i % 2 = 0 OR down < 3800000000",
        ] {
            gpu(&mut context, "off");
            let cpu = rows(&mut context, sql);
            gpu(&mut context, "force");
            assert_eq!(rows(&mut context, sql), cpu, "{mode}: {sql}");
            if gpu_name().is_ok() && !sql.contains('%') {
                let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
                assert!(analyzed.contains("GPU Time"), "{mode}: {sql}: {analyzed}");
            }
        }
        drop(context);
        let _ = std::fs::remove_file(&path);
    }
}

/// Columns with NULLs: here and there, a few, in all rows of a row group, in all but one; in filters, sums, counts and
/// groups; and still after rows were deleted, changed and added.
#[test]
fn gpu_reads_nulls() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-nulls-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE t AS SELECT i, \
                 CASE WHEN hash(i) % 3 = 0 THEN NULL ELSE (hash(i, 1) % 2001)::INTEGER - 1000 END AS v, \
                 CASE WHEN hash(i, 2) % 5000 = 0 THEN NULL ELSE (hash(i, 3) % 70000)::DECIMAL(9,2) END AS few, \
                 CASE WHEN i < 300000 THEN NULL WHEN i = 400000 THEN NULL ELSE i * 3 + hash(i, 4) % 3 END::BIGINT AS late, \
                 CASE WHEN i = 123456 THEN 7 END::INTEGER AS one, NULL::INTEGER AS none, \
                 CASE WHEN i // 5000 % 2 = 0 THEN NULL ELSE DATE '1992-01-01' + (hash(i, 5) % 2500)::INTEGER END AS day, \
                 CASE WHEN hash(i, 6) % 4 = 0 THEN NULL ELSE (hash(i, 7) % 9)::SMALLINT END AS g, \
                 CASE WHEN hash(i, 8) % 4 = 0 THEN NULL ELSE 100 + (hash(i, 9) % 5)::BIGINT END AS h, \
                 CASE WHEN hash(i, 10) % 6 = 0 THEN NULL ELSE 'name ' || (hash(i, 11) % 4) END AS s, \
                 CASE WHEN i < 250000 THEN NULL ELSE 'late ' || (i % 2) END AS slate, \
                 CASE WHEN hash(i, 12) % 10 = 0 THEN NULL ELSE i / 7 END::DOUBLE AS d, \
                 (hash(i, 13) % 50)::INTEGER AS whole \
             FROM range(600123) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let queries = [
        "SELECT sum(v), count(v), avg(v), count(*) FROM t",
        "SELECT sum(v), sum(few), sum(late), sum(one), count(none), count(d) FROM t",
        "SELECT g, avg(v), avg(few), avg(one), avg(whole) FROM t GROUP BY g",
        "SELECT avg(late), avg(few) FROM t WHERE v > 0",
        "SELECT count(*), sum(v) FROM t WHERE v < 24",
        "SELECT count(*), sum(whole) FROM t WHERE v < 24 OR day >= DATE '1995-01-01'",
        "SELECT count(*), sum(late) FROM t WHERE v <> 5 AND day BETWEEN DATE '1993-01-01' AND DATE '1996-01-01' AND few > 3",
        "SELECT count(*), sum(whole) FROM t WHERE v IS NULL",
        "SELECT count(*), sum(few) FROM t WHERE v IS NOT NULL AND (day IS NULL OR v > 900)",
        "SELECT sum(v * whole), sum(v * few), sum(v + whole) FROM t WHERE d IS NOT NULL",
        "SELECT g, count(*), count(g), sum(v), sum(whole) FROM t GROUP BY g",
        "SELECT h, g, count(*), sum(few) FROM t WHERE whole < 40 GROUP BY h, g",
        "SELECT s, count(*), sum(v), sum(one) FROM t GROUP BY s",
        "SELECT s, slate, count(v), sum(late) FROM t GROUP BY s, slate",
        "SELECT coalesce(s, 'name 1') AS c, count(*), sum(v) FROM t GROUP BY c",
        "SELECT sum(v), count(v) FROM t WHERE one > 3",
        "SELECT sum(none), sum(whole) FROM t",
        "SELECT g, sum(one), count(none) FROM t WHERE i < 130000 GROUP BY g",
    ];
    let on_cpu = |context: &mut ClientContext| {
        gpu(context, "off");
        queries.map(|sql| rows(context, sql))
    };
    let check = |context: &mut ClientContext, on_gpu: bool, expected: &[Vec<String>]| {
        gpu(context, "force");
        for (sql, expected) in queries.iter().zip(expected) {
            assert_eq!(rows(context, sql), *expected, "{sql}");
            let analyzed = explain(context, &format!("ANALYZE {sql}"));
            // the sum of a column of nothing but NULLs stays the CPU's
            if on_gpu && gpu_name().is_ok() && !sql.contains("sum(none)") {
                assert!(analyzed.contains("GPU Time"), "{sql}: {analyzed}");
            }
        }
    };
    let mut expected = on_cpu(&mut context);
    check(&mut context, true, &expected);
    // states given out as they are, not finished, stay the CPU's
    let states = "SELECT g, finalize(avg(v) EXPORT_STATE), finalize(sum(v) EXPORT_STATE), \
                  finalize(count(v) EXPORT_STATE) FROM t GROUP BY g";
    let plain = rows(&mut context, "SELECT g, avg(v), sum(v), count(v) FROM t GROUP BY g");
    assert_eq!(rows(&mut context, states), plain);
    for change in [
        "CREATE TABLE more AS SELECT * FROM t WHERE i < 5000",
        "INSERT INTO t SELECT * FROM more",
        "UPDATE t SET v = NULL, g = NULL, whole = NULL WHERE i % 1000 = 3",
        "DELETE FROM t WHERE i BETWEEN 130000 AND 250000",
        "CHECKPOINT",
    ] {
        context.query(change).unwrap();
        // a checkpoint changes no row. The CPU's filtered scan loses some after this one, a bug that has nothing to do
        // with the GPU (found on 2026-12-19): so what it gave before is compared with
        if change != "CHECKPOINT" {
            expected = on_cpu(&mut context);
        }
        check(&mut context, change == "CHECKPOINT", &expected);
    }
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// Columns stored as runs: every type, with values below 0 and without, long runs and short ones, with NULLs, as what is
/// added up, filtered by and grouped by.
#[test]
fn gpu_reads_runs() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-runs-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let columns = [
        ("tiny", "(hash(i // 7) % 200)::INTEGER - 100", "TINYINT"),
        ("utiny", "hash(i // 9) % 256", "UTINYINT"),
        ("small", "(hash(i // 40) % 60000)::INTEGER - 30000", "SMALLINT"),
        ("usmall", "hash(i // 33) % 65536", "USMALLINT"),
        ("int", "(hash(i // 100) % 4000000000)::BIGINT - 2000000000", "INTEGER"),
        ("uint", "hash(i // 3000) % 4294967296", "UINTEGER"),
        ("pos", "hash(i // 11) % 1000000", "INTEGER"),
        (
            "big",
            "(hash(i // 25) % 4000000000000)::BIGINT - 2000000000000",
            "BIGINT",
        ),
        ("long", "hash(i // 100000) % 1000000000000", "BIGINT"),
        ("money", "(hash(i // 60) % 100000)::INTEGER - 50000", "DECIMAL(9,2)"),
        ("day", "DATE '1960-01-01' + (hash(i // 80) % 9000)::INTEGER", "DATE"),
        (
            "gap",
            "CASE WHEN hash(i // 30) % 5 = 0 THEN NULL ELSE hash(i // 30) % 900 END",
            "INTEGER",
        ),
        ("g", "hash(i // 200) % 6", "SMALLINT"),
        ("plain", "hash(i) % 1000", "INTEGER"),
    ];
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        context.query("SET force_compression = 'rle'").unwrap();
        let list: Vec<String> = columns
            .map(|(name, value, ty)| format!("({value})::{ty} AS {name}"))
            .into();
        let sql = format!(
            "CREATE TABLE t AS SELECT i, {} FROM range(400777) r(i)",
            list.join(", ")
        );
        context.query(&sql).unwrap();
        context.query("CHECKPOINT").unwrap();
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let stored = rows(
        &mut context,
        "SELECT DISTINCT column_name FROM pragma_storage_info('t') WHERE compression = 'RLE'",
    );
    assert!(stored.len() >= columns.len() - 1, "stored as runs: {stored:?}");
    let mut queries: Vec<String> = columns
        .iter()
        .filter(|(name, ..)| *name != "day")
        .map(|(name, ..)| format!("SELECT sum({name}::BIGINT), count({name}) FROM t WHERE plain < 900"))
        .collect();
    queries.extend(
        [
            "SELECT count(*), sum(plain) FROM t WHERE day < DATE '1965-01-01' AND small > -5000",
            "SELECT count(*), sum(gap) FROM t WHERE tiny < 0 OR gap IS NULL",
            "SELECT g, count(*), sum(money), avg(gap), sum(plain * pos) FROM t GROUP BY g",
            "SELECT g, sum(i), sum(big) FROM t WHERE utiny >= 128 GROUP BY g",
        ]
        .map(String::from),
    );
    for changed in [false, true] {
        if changed {
            context.query("DELETE FROM t WHERE i BETWEEN 5000 AND 5500").unwrap();
            context.query("UPDATE t SET pos = 5 WHERE i = 200000").unwrap();
        }
        let mut on_gpu = 0;
        for sql in &queries {
            gpu(&mut context, "off");
            let cpu = rows(&mut context, sql);
            gpu(&mut context, "force");
            assert_eq!(rows(&mut context, sql), cpu, "{sql}");
            on_gpu += usize::from(explain(&mut context, &format!("ANALYZE {sql}")).contains("GPU Time"));
        }
        if gpu_name().is_ok() && !changed {
            assert!(on_gpu > queries.len() / 2, "{on_gpu} of {} on the GPU", queries.len());
        }
        println!("{on_gpu} of {} on the GPU", queries.len());
    }
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// `min` and `max`: of every type, values below 0, NULLs and groups of nothing else, in few groups and many, and where
/// values come that the file's statistics do not know of.
#[test]
fn gpu_finds_the_least_and_most() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-extremes-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE t AS SELECT i, (hash(i) % 2001)::INTEGER - 1000 AS v, ((hash(i, 1) % 200)::INTEGER - 100)::TINYINT AS tiny, \
                 (hash(i, 2) % 65536)::USMALLINT AS u, 5000000000 + (hash(i, 3) % 4000000000)::BIGINT AS big, \
                 ((hash(i, 4) // 2)::BIGINT - 4000000000000000000) AS wide, \
                 ((hash(i, 5) % 1000000)::INTEGER - 500000)::DECIMAL(12,2) AS money, \
                 DATE '1960-01-01' + (hash(i, 6) % 20000)::INTEGER AS day, \
                 CASE WHEN hash(i, 7) % 3 = 0 OR hash(i, 8) % 7 = 2 THEN NULL ELSE (hash(i, 9) % 500)::INTEGER END AS n, \
                 (hash(i, 8) % 7)::SMALLINT AS g, (hash(i, 10) % 300)::SMALLINT AS many, \
                 'name ' || (hash(i, 11) % 4) AS s, NULL::INTEGER AS none, \
                 TIMESTAMP '2021-01-01' + to_microseconds((hash(i, 12) % 100000000000000)::BIGINT) AS stamp, \
                 CASE WHEN hash(i, 8) % 7 <> 3 AND hash(i, 13) % 4 > 0 \
                     THEN TIMESTAMP '1965-01-01' + to_seconds((hash(i, 14) % 300000000)::BIGINT) END AS seen, \
                 TIMESTAMP '2000-01-01' + to_seconds((i * 400)::BIGINT) AS steady, (hash(i, 15) % 100003)::INTEGER AS most, \
                 NULL::TIMESTAMP AS never, CASE i % 5 WHEN 0 THEN TIMESTAMP 'infinity' WHEN 1 THEN TIMESTAMP '-infinity' \
                     WHEN 2 THEN TIMESTAMP '1970-01-01' END AS ends, \
                 CASE WHEN i % 5 = 0 THEN TIMESTAMP 'infinity' ELSE TIMESTAMP '2020-01-01' END AS open \
             FROM range(600123) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let queries = [
        "SELECT min(v), max(v), count(*) FROM t WHERE u < 60000",
        "SELECT min(tiny), max(tiny), min(u), max(u), min(big), max(big) FROM t WHERE v <> 3",
        "SELECT min(money), max(money), min(day), max(day) FROM t WHERE v BETWEEN -50 AND 50",
        "SELECT g, min(n), max(n), min(day), sum(v), avg(n) FROM t GROUP BY g",
        "SELECT many, min(v), max(i) FROM t GROUP BY many",
        "SELECT many, max(n) FROM t GROUP BY many",
        "SELECT s, max(day), min(money), max(u), count(*) FROM t WHERE n IS NOT NULL GROUP BY s",
        "SELECT s, max(v) FROM t GROUP BY s",
        "SELECT min(v), max(n) FROM t WHERE v > 500 AND v < 501",
        "SELECT g, min(i), max(i) FROM t WHERE i >= 400000 GROUP BY g",
        // ranges of more than 32 bits: of few groups, of a table of them, and of more than a threadgroup has memory for
        "SELECT min(stamp), max(stamp), min(seen), max(seen), count(*) FROM t WHERE v <> 3",
        "SELECT g, min(seen), max(seen), max(stamp), sum(v), min(v) FROM t GROUP BY g",
        "SELECT many, min(stamp), max(seen), count(seen), max(n) FROM t GROUP BY many",
        "SELECT most, min(stamp), max(stamp), min(seen), sum(v), max(v) FROM t GROUP BY most",
        "SELECT most, g, max(stamp), min(seen), min(v) FROM t GROUP BY most, g",
        "SELECT many, min(steady), max(steady) FROM t WHERE v < 900 GROUP BY many",
        "SELECT g, min(stamp) FILTER (WHERE v > 990), max(CASE WHEN n > 10 THEN seen END) FROM t GROUP BY g",
        // no rows, and groups that are left without any
        "SELECT min(stamp), max(seen), count(*) FROM t WHERE v > 500 AND v < 501",
        "SELECT many, min(stamp), max(seen) FROM t WHERE many < 5 AND v > 900 GROUP BY many",
        // the ends of a timestamp's range
        "SELECT g, min(ends), max(ends), min(open), max(open) FROM t GROUP BY g",
        "SELECT most, min(ends), max(open) FROM t GROUP BY most",
        "SELECT g, min(never), max(never), max(stamp) FROM t GROUP BY g",
        // these are the CPU's: a range of more than 62 bits, nothing but NULLs, strings
        "SELECT g, min(wide), max(wide) FROM t GROUP BY g",
        "SELECT g, min(none), max(v) FROM t GROUP BY g",
        "SELECT g, min(s), max(v) FROM t GROUP BY g",
    ];
    let check = |context: &mut ClientContext, on_gpu: usize| {
        for (at, sql) in queries.into_iter().enumerate() {
            gpu(context, "off");
            let cpu = rows(context, sql);
            gpu(context, "force");
            assert_eq!(rows(context, sql), cpu, "{sql}");
            if at < on_gpu && gpu_name().is_ok() {
                let analyzed = explain(context, &format!("ANALYZE {sql}"));
                assert!(analyzed.contains("GPU Time"), "{sql}: {analyzed}");
            }
        }
    };
    check(&mut context, 17);
    context
        .query("CREATE TABLE few AS SELECT * FROM t WHERE i < 10")
        .unwrap();
    context.query("BEGIN").unwrap();
    for change in [
        // just past what the file has, and far past it
        "INSERT INTO t SELECT i, 1001, tiny, u, big, wide, money, day, 500, g, many, s, none, stamp, seen, steady, most, stamp, ends, open FROM few WHERE i = 7",
        "INSERT INTO t SELECT i, -1001, tiny, u, 1, wide, money, DATE '1200-01-01', -1, g, many, s, 4, TIMESTAMP '1960-01-01', seen, steady, most, never, ends, open FROM few WHERE i = 9",
        "UPDATE t SET v = 2000000000, day = DATE '5000-01-01' WHERE i % 100000 = 5",
        "DELETE FROM t WHERE v > 900",
        "UPDATE t SET stamp = TIMESTAMP '-infinity' WHERE i % 200000 = 5",
        "UPDATE t SET seen = TIMESTAMP 'infinity', stamp = TIMESTAMP '9999-01-01' WHERE i % 200000 = 6",
    ] {
        context.query(change).unwrap();
        check(&mut context, 0);
    }
    context.query("COMMIT").unwrap();
    check(&mut context, 0);
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// More groups than a threadgroup has memory for: of one column and several, with NULLs, strings and dates among them,
/// `HAVING`, joins and orders on top, a range far larger than its values, and values the statistics do not know of.
#[test]
fn gpu_groups_by_many_values() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-groups-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE t AS SELECT i, (hash(i) % 100003)::INTEGER - 50000 AS k, (hash(i, 1) % 5000)::INTEGER AS v, \
                 5000000000 + (hash(i, 2) % 3000)::BIGINT AS big, \
                 DATE '1970-01-01' + ((hash(i, 3) % 2500)::INTEGER - 1000) AS day, \
                 ((hash(i, 4) % 1000000)::INTEGER - 500000)::DECIMAL(12,2) AS money, \
                 CASE WHEN hash(i, 5) % 5 = 0 THEN NULL ELSE (hash(i, 6) % 4000)::INTEGER END AS n, \
                 (hash(i, 7) % 60)::SMALLINT AS g, 'name ' || (hash(i, 8) % 9) AS s, \
                 (hash(i, 9) % 3)::INTEGER * 1000000000 AS apart, \
                 CASE WHEN i % 7 = 0 THEN NULL ELSE (hash(i, 10) % 700)::BIGINT * 1000000007 - 90000000000 END AS id \
             FROM range(300123) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let queries = [
        "SELECT k, sum(v), count(*) FROM t GROUP BY k",
        "SELECT k, min(v), max(day), avg(money), count(n), sum(n) FROM t WHERE v < 4000 GROUP BY k",
        "SELECT big, sum(money), avg(v) FROM t GROUP BY big",
        "SELECT day, count(*), sum(money) FROM t GROUP BY day",
        "SELECT n, count(*), sum(v), max(n) FROM t GROUP BY n",
        "SELECT day, s, count(*), sum(v) FROM t GROUP BY day, s",
        "SELECT s, n, g % 1 + g AS g2, sum(v) FROM (SELECT * FROM t) GROUP BY s, n, g2",
        "SELECT s, big, sum(v) FROM t WHERE i < 200000 GROUP BY s, big",
        "SELECT g, n, sum(money) FROM t GROUP BY g, n",
        "SELECT k, sum(v) AS total FROM t GROUP BY k HAVING sum(v) > 30000",
        "SELECT count(*), sum(c), min(i), max(i) FROM (SELECT i, count(*) AS c FROM t GROUP BY i)",
        "SELECT k, sum(v) FROM t WHERE v > 4998 GROUP BY k",
        "SELECT count(*), sum(c), max(total) FROM (SELECT k, count(*) AS c, sum(v) AS total FROM t GROUP BY k)",
        "SELECT a.k, a.c, b.c FROM (SELECT k, count(*) AS c FROM t GROUP BY k) a \
             JOIN (SELECT big - 5000000000 AS k, count(*) AS c FROM t GROUP BY big) b ON a.k = b.k",
        // a place for every value of their ranges would be mostly empty: these take a hash table
        "SELECT apart, sum(v) FROM t GROUP BY apart",
        "SELECT k, big, sum(v) FROM t GROUP BY k, big",
        // which is known only once the strings are
        "SELECT s, g, big, sum(v) FROM t GROUP BY s, g, big",
        "SELECT id, sum(v), count(id), min(i) FROM t GROUP BY id",
        // two wide columns and one with NULLs
        "SELECT k, n, big, count(*), sum(money), avg(v), min(day), max(n) FROM t WHERE v < 4000 GROUP BY k, n, big",
        "SELECT count(*), sum(c), sum(total) FROM \
             (SELECT i, k, count(*) AS c, sum(v) AS total FROM t GROUP BY i, k)",
        // too wide for a hash table as well
        "SELECT i, k, day, money, count(*) FROM t GROUP BY i, k, day, money",
    ];
    // what is not planned as the GPU's, for what it has of ranges or expressions
    let on_cpu = ["g2", "day, money"];
    let check = |context: &mut ClientContext, changed: bool| {
        for sql in queries {
            for threads in if changed { &[4][..] } else { &[1, 4] } {
                context.query(&format!("SET threads = {threads}")).unwrap();
                gpu(context, "off");
                let cpu = rows(context, sql);
                gpu(context, "force");
                let on_gpu = rows(context, sql);
                assert!(
                    cpu == on_gpu,
                    "{changed} {sql}: {} and {} rows",
                    cpu.len(),
                    on_gpu.len()
                );
            }
            if gpu_name().is_ok() && !changed {
                let analyzed = explain(context, &format!("ANALYZE {sql}"));
                let expected = !on_cpu.iter().any(|part| sql.ends_with(part));
                assert_eq!(analyzed.contains("GPU Time"), expected, "{sql}: {analyzed}");
            }
        }
    };
    check(&mut context, false);
    // one more than the statistics of the file know of
    context.query("BEGIN").unwrap();
    for change in [
        "INSERT INTO t SELECT i, 900000, v, 1, DATE '1900-01-01', money, 1000000, g, 'other', apart, 5 FROM t WHERE i = 7",
        "UPDATE t SET k = k + 1, n = NULL WHERE i % 1000 = 5",
        "DELETE FROM t WHERE k % 3 = 0",
    ] {
        context.query(change).unwrap();
        check(&mut context, true);
    }
    context.query("ROLLBACK").unwrap();
    // not enough memory for a table of the groups: the CPU's plan runs, and fails or not as it would
    gpu(&mut context, "force");
    context.query("SET memory_limit = '2MB'").unwrap();
    let sql = "SELECT sum(c) FROM (SELECT i, count(*) AS c FROM t GROUP BY i)";
    if let Ok(result) = context.query(sql) {
        assert_eq!(result.value(0, 0).try_to_string().unwrap(), "300123");
    }
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// Conditions on strings and counts of them, booleans, times, enums, and timestamps grouped by the day or hour they are in.
#[test]
fn gpu_reads_more_types() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-types-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy', 'elated')",
            "CREATE TABLE t AS SELECT i, (hash(i) % 2001)::INTEGER - 1000 AS v, \
                 CASE hash(i, 1) % 6 WHEN 0 THEN 'x' WHEN 1 THEN '1' WHEN 2 THEN '2' WHEN 3 THEN '33' WHEN 4 THEN '' END AS s, \
                 'mode ' || (hash(i, 2) % 7) AS mode, NULL::VARCHAR AS nothing, 'name ' || (hash(i, 2) % 3000) AS name, \
                 hash(i, 3) % 3 = 0 AS b, i % 1000 = 0 AS rare, i < 300000 AS half, \
                 CASE WHEN hash(i, 4) % 7 > 0 THEN hash(i, 5) % 2 = 0 END AS nb, \
                 TIMESTAMP '1969-12-01 10:00:00' + to_seconds((i * 13)::BIGINT) AS up, \
                 TIMESTAMP '1969-12-25 01:02:03.456789' + to_microseconds((hash(i, 6) % 1000000000000)::BIGINT) AS mixed, \
                 CASE WHEN hash(i, 7) % 5 > 0 THEN TIMESTAMP '2020-01-01' + to_minutes((hash(i, 8) % 9000)::BIGINT) END AS nt, \
                 CASE WHEN i = 5 THEN TIMESTAMP 'infinity' ELSE TIMESTAMP '2020-01-01' END AS endless, \
                 TIME '00:00:00' + to_seconds((hash(i, 9) % 86400)::BIGINT) AS tm, \
                 (TIMESTAMP '2021-03-04' + to_minutes((hash(i, 10) % 90000)::BIGINT))::TIMESTAMP_S AS ts_s, \
                 (['sad', 'ok', 'happy'])[(hash(i, 11) % 3)::INTEGER + 1]::mood AS m, NULL::mood AS no_mood, \
                 TIMESTAMP '2021-03-04' + to_microseconds((hash(i, 12) % 1000000000)::BIGINT) AS minutes \
             FROM range(600123) r(i)",
            "CREATE TYPE nothing AS ENUM ()",
            "CREATE TABLE empty_moods AS SELECT NULL::nothing AS m, i AS v FROM range(300000) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let queries = [
        "SELECT sum(v), count(*) FROM t WHERE mode = 'mode 3'",
        "SELECT sum(v), count(*) FROM t WHERE mode IN ('mode 1', 'mode 4', 'no such') AND v > 0",
        "SELECT mode, sum(v), count(s) FROM t WHERE s <> 'x' GROUP BY mode",
        "SELECT sum(v), count(s), count(nothing), count(*) FROM t",
        "SELECT sum(v), count(*) FROM t WHERE s IS NULL OR mode > 'mode 5'",
        "SELECT sum(v), count(*) FROM t WHERE s IS NOT NULL AND NOT (s = '1' OR s = '2')",
        "SELECT sum(v), count(*) FROM t WHERE mode LIKE '%4' OR v < -900 OR length(s) = 2",
        "SELECT sum(v), count(*) FROM t WHERE coalesce(s, 'x') = 'x' AND upper(mode) BETWEEN 'MODE 2' AND 'MODE 5'",
        "SELECT sum(v), count(*) FROM t WHERE nothing = 'x' OR v = 3",
        "SELECT sum(v), count(*) FROM t WHERE b",
        "SELECT sum(v), count(*), count(nb) FROM t WHERE NOT nb AND v < 100",
        "SELECT sum(v), count(*) FROM t WHERE rare OR (half AND nb)",
        "SELECT sum(v), count(*) FROM t WHERE nb IS NULL AND b = half",
        "SELECT b, nb, half, sum(v), count(*) FROM t GROUP BY ALL",
        "SELECT rare, mode, sum(v) FROM t GROUP BY ALL",
        "SELECT sum(v), count(*), count(nt) FROM t WHERE up >= TIMESTAMP '1970-01-03' AND up < TIMESTAMP '1970-02-01 11:12:13'",
        "SELECT sum(v), count(*) FROM t WHERE nt BETWEEN TIMESTAMP '2020-01-02' AND TIMESTAMP '2020-01-04' OR mixed < up",
        "SELECT sum(v), count(*) FROM t WHERE tm > TIME '12:30:00' AND ts_s < TIMESTAMP_S '2021-04-04 00:00:00'",
        "SELECT up::DATE AS day, sum(v), count(*) FROM t GROUP BY day",
        "SELECT mixed::DATE AS day, b, sum(v), count(nt) FROM t GROUP BY ALL",
        "SELECT nt::DATE AS day, sum(v), count(*) FROM t GROUP BY day",
        "SELECT date_trunc('hour', mixed) AS h, sum(v), min(v), count(*) FROM t GROUP BY h",
        "SELECT date_trunc('day', mixed) AS d, date_trunc('minute', nt) AS n, count(*) FROM t WHERE v > 0 GROUP BY ALL",
        "SELECT m, sum(v), count(*) FROM t GROUP BY m",
        "SELECT sum(v), count(*) FROM t WHERE m >= 'ok'::mood",
        "SELECT mode, min(m), max(m), count(m) FROM t WHERE m <> 'sad'::mood AND v < 900 GROUP BY mode",
        "SELECT b, min(minutes), max(minutes) FROM t WHERE v <> 3 GROUP BY b",
    ];
    // the CPU's: strings of too many values, an expression that fails for a string of no row that is left, infinity
    let others = [
        "SELECT sum(v), count(*) FROM t WHERE name = 'name 7'",
        "SELECT s::INTEGER AS k, sum(v) FROM t WHERE s IN ('1', '2', '33') GROUP BY k",
        "SELECT sum(v) FROM t WHERE s <> 'x' AND s <> '' AND s::INTEGER > 1",
        "SELECT endless::DATE AS day, sum(v) FROM t GROUP BY day",
        "SELECT min(m), max(m), min(b), max(nb), min(mode), max(up), min(tm), max(ts_s) FROM t WHERE v > 5",
        "SELECT sum(b::INTEGER), sum(nb::INTEGER * v) FROM t WHERE v <> 7",
        "SELECT ts_s::DATE AS day, sum(v) FROM t GROUP BY day",
        "SELECT no_mood, sum(v), min(no_mood), max(b) FROM t GROUP BY no_mood",
        "SELECT sum(v), count(*) FROM empty_moods WHERE m IS NULL GROUP BY m",
    ];
    let has_gpu = gpu_name().is_ok();
    let mut not_on_gpu = Vec::new();
    for changed in [false, true] {
        if changed {
            for sql in [
                "UPDATE t SET mode = 'mode 9', nb = NOT nb WHERE i % 5000 = 7",
                "DELETE FROM t WHERE i BETWEEN 200000 AND 210000",
                "INSERT INTO t SELECT * FROM t WHERE i < 3000",
            ] {
                context.query(sql).unwrap();
            }
        }
        for (at, sql) in queries.iter().chain(&others).enumerate() {
            gpu(&mut context, "off");
            let cpu = rows(&mut context, sql);
            gpu(&mut context, "force");
            assert!(rows(&mut context, sql) == cpu, "changed: {changed}: {sql}");
            if has_gpu && !changed {
                let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
                if at >= queries.len() {
                    eprintln!("GPU scan: {}: {sql}", analyzed.contains("GPU Time"));
                } else if !analyzed.contains("GPU Time") {
                    not_on_gpu.push(format!("{sql}: {analyzed}"));
                }
            }
        }
    }
    assert!(not_on_gpu.is_empty(), "{}", not_on_gpu.join("\n"));
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// `FILTER`, and `CASE` in what is aggregated.
#[test]
fn gpu_adds_up_by_conditions() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-conditions-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE t AS SELECT i, (hash(i) % 2001)::INTEGER - 1000 AS v, i % 4 AS g, \
                 CASE WHEN hash(i, 1) % 5 > 0 THEN (hash(i, 2) % 100)::INTEGER END AS n, \
                 ((hash(i, 3) % 100000) / 100)::DECIMAL(12, 2) AS price, ((hash(i, 4) % 11) / 100)::DECIMAL(4, 2) AS off, \
                 'mode ' || (hash(i, 5) % 7) AS mode, \
                 CASE WHEN hash(i, 6) % 6 > 0 THEN 'kind ' || (hash(i, 6) % 4) END AS kind, \
                 hash(i, 7) % 3 = 0 AS b, CASE WHEN hash(i, 8) % 7 > 0 THEN hash(i, 8) % 2 = 0 END AS nb, \
                 DATE '2020-01-01' + (hash(i, 9) % 900)::INTEGER AS d, 9000000000000000 + i AS large, \
                 'name ' || (hash(i, 10) % 3000) AS name \
             FROM range(400123) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let queries = [
        "SELECT sum(v) FILTER (WHERE b), count(*) FILTER (WHERE b), count(*) FROM t",
        "SELECT sum(n) FILTER (WHERE nb), count(n) FILTER (WHERE nb), count(*) FILTER (WHERE NOT nb) FROM t",
        "SELECT g, sum(v) FILTER (WHERE mode = 'mode 3'), avg(n) FILTER (WHERE v > 0 OR kind IS NULL) FROM t GROUP BY g",
        "SELECT g, min(v) FILTER (WHERE b), max(n) FILTER (WHERE mode LIKE '%2'), max(d) FILTER (WHERE v < 0) FROM t GROUP BY g",
        // no rows left: NULL and 0
        "SELECT g, sum(v) FILTER (WHERE n = v AND v = 999), min(v) FILTER (WHERE mode = 'x' AND n = v), count(*) FILTER (WHERE n > v AND v > 990) FROM t WHERE g <> 2 GROUP BY g",
        "SELECT mode, sum(v) FILTER (WHERE g = 1 AND n = 1 AND v = 1), count(kind) FILTER (WHERE g = 1) FROM t GROUP BY mode",
        "SELECT sum(CASE WHEN b THEN v ELSE 0 END), sum(CASE WHEN b THEN v END), sum(CASE WHEN b THEN 1 ELSE 0 END) FROM t",
        "SELECT sum(CASE WHEN nb THEN n ELSE v END), sum(CASE WHEN n > 50 THEN n WHEN n IS NULL THEN -1 ELSE v END) FROM t",
        "SELECT g, sum(CASE mode WHEN 'mode 1' THEN 1 WHEN 'mode 2' THEN 20 WHEN 'mode 3' THEN NULL ELSE n END) FROM t GROUP BY g",
        "SELECT sum(CASE WHEN mode LIKE '%1' THEN price * (1 - off) ELSE 0 END), sum(price * (1 - off)) FROM t",
        "SELECT 100.00 * sum(CASE WHEN mode < 'mode 3' THEN price * (1 - off) ELSE 0 END) / sum(price) FROM t WHERE v < 700",
        "SELECT sum(v * CASE WHEN b THEN 2 WHEN nb THEN n END), sum(-(CASE WHEN b THEN n ELSE v END)) FROM t",
        "SELECT sum((CASE WHEN b THEN v ELSE n END)::BIGINT), avg(CASE WHEN b THEN v ELSE n END), avg(CASE WHEN nb THEN n END) FROM t",
        "SELECT avg(CASE WHEN b THEN price ELSE 0 END), avg(price) FILTER (WHERE d < DATE '2021-01-01') FROM t",
        "SELECT count(CASE WHEN b THEN 1 END), count(CASE WHEN nb THEN n ELSE 3 END), count(CASE WHEN v > 3 THEN kind END), count(CASE WHEN b THEN 1 ELSE 2 END) FROM t",
        "SELECT g, min(CASE WHEN b THEN v END), max(CASE WHEN b THEN v ELSE -5000 END), max(CASE WHEN nb THEN n ELSE 1234 END) FROM t GROUP BY g",
        "SELECT min(CASE WHEN n = v AND v = 999 THEN d END), max(CASE WHEN g = 1 THEN d END) FROM t WHERE v < 900 OR b",
        "SELECT sum(CASE WHEN n NOT IN (3, 5, 70) THEN v ELSE 7 END), sum(v) FILTER (WHERE g IN (0, 3)) FROM t",
        "SELECT count(*) FILTER (WHERE NOT (v > 5 AND n < 50)), count(*) FILTER (WHERE NOT (n BETWEEN 10 AND 20 OR nb)) FROM t",
        "SELECT count(*) FILTER (WHERE NOT (n IS NULL OR v <> 3)), count(*) FILTER (WHERE n NOT BETWEEN 10 AND 90) FROM t",
        "SELECT sum(CASE WHEN b THEN CASE WHEN nb THEN v ELSE n END WHEN g = 3 THEN CASE WHEN n > 9 THEN NULL ELSE 4 END ELSE v END) FROM t",
        "SELECT i, sum(v) FILTER (WHERE b), count(CASE WHEN nb THEN 1 END) FROM t GROUP BY i",
        "SELECT i, sum(CASE WHEN b THEN v END) AS s FROM t WHERE n > 98 GROUP BY i",
        "SELECT d, sum(v) FILTER (WHERE mode = 'mode 4'), max(v) FILTER (WHERE nb) FROM t GROUP BY d",
    ];
    // some are the CPU's: arithmetic that overflows or may, or is in a condition, strings of too many values, conditions
    // that fail
    let others = [
        "SELECT g, sum(v) FILTER (WHERE v > 5000 + g), min(v) FILTER (WHERE mode = 'x' AND n = v), count(*) FILTER (WHERE n > v + 0 AND v > 990) FROM t WHERE g <> 2 GROUP BY g",
        "SELECT min(CASE WHEN v > 5000 - g THEN d END), max(CASE WHEN g = 1 THEN d END) FROM t WHERE v + 0 < 2000 OR b",
        "SELECT i // 2 AS k, sum(v) FILTER (WHERE b), count(CASE WHEN nb THEN 1 END) FROM t GROUP BY k",
        "SELECT sum(CASE WHEN b THEN large * large ELSE 0 END) FROM t WHERE i < 0",
        "SELECT sum(large * 1000) FILTER (WHERE i < 5) FROM t",
        "SELECT sum(v) FILTER (WHERE name = 'name 7'), sum(CASE WHEN name < 'name 2' THEN 1 ELSE 0 END) FROM t",
        "SELECT sum(CASE WHEN kind IS NULL THEN 0 WHEN mode[6:]::INTEGER > 3 THEN v END) FROM t",
        "SELECT sum(CASE WHEN mode = 'mode 1' THEN mode[6:]::INTEGER ELSE 0 END) FROM t",
        "SELECT sum(CASE WHEN v <> 0 THEN 1000 // v ELSE 0 END), count(CASE WHEN b THEN v * 5 END) FROM t",
        "SELECT sum(DISTINCT v) FILTER (WHERE b), sum(n + 1) FILTER (WHERE b) FROM t",
        "SELECT sum(b::INTEGER), sum((v > 3)::INTEGER), max(CASE WHEN b THEN large ELSE 0 END) FROM t",
        "SELECT sum(CASE WHEN n IS NOT DISTINCT FROM v THEN 1 ELSE 0 END), min(CASE WHEN b THEN mode END) FROM t",
        "SELECT mode, kind, sum(CASE WHEN b THEN NULL::INTEGER END), max(CASE WHEN b THEN NULL::INTEGER END) FROM t GROUP BY ALL",
    ];
    let has_gpu = gpu_name().is_ok();
    let mut not_on_gpu = Vec::new();
    for changed in [false, true] {
        if changed {
            for sql in [
                "UPDATE t SET mode = 'mode 9', nb = NOT nb, v = v + 1 WHERE i % 5000 = 7",
                "DELETE FROM t WHERE i BETWEEN 200000 AND 210000",
                "INSERT INTO t SELECT * FROM t WHERE i < 3000",
            ] {
                context.query(sql).unwrap();
            }
        }
        for (at, sql) in queries.iter().chain(&others).enumerate() {
            gpu(&mut context, "off");
            let cpu = rows(&mut context, sql);
            gpu(&mut context, "force");
            assert!(rows(&mut context, sql) == cpu, "changed: {changed}: {sql}");
            if has_gpu && !changed {
                let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
                if at >= queries.len() {
                    eprintln!("GPU scan: {}: {sql}", analyzed.contains("GPU Time"));
                } else if !analyzed.contains("GPU Time") {
                    not_on_gpu.push(format!("{sql}: {analyzed}"));
                }
            }
        }
    }
    // a product that overflows in a branch that is taken
    gpu(&mut context, "force");
    assert!(
        context
            .query("SELECT sum(CASE WHEN b THEN large * large ELSE 0 END) FROM t")
            .is_err()
    );
    assert!(not_on_gpu.is_empty(), "{}", not_on_gpu.join("\n"));
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// Groups by parts of the calendar and the clock.
#[test]
fn gpu_groups_by_the_calendar() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-calendar-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE t AS SELECT i, (hash(i) % 2001)::INTEGER - 1000 AS v, hash(i, 1) % 3 = 0 AS b, \
                 DATE '1992-01-01' + (hash(i, 2) % 2600)::INTEGER AS d, \
                 CASE WHEN hash(i, 3) % 5 > 0 THEN DATE '1959-06-15' + (hash(i, 4) % 9000)::INTEGER END AS nd, \
                 DATE '0001-01-01' + (hash(i, 5) % 3652059)::INTEGER AS every, \
                 TIMESTAMP '1968-11-03 04:05:06.789' + to_microseconds((hash(i, 6) % 100000000000000)::BIGINT) AS ts, \
                 CASE WHEN hash(i, 7) % 5 > 0 THEN TIMESTAMP '2020-02-28' + to_seconds((hash(i, 8) % 90000000)::BIGINT) END AS nts, \
                 CASE WHEN i = 5 THEN DATE 'infinity' ELSE DATE '2020-01-01' END AS endless, \
                 CASE WHEN i = 7 THEN DATE '0044-03-15 (BC)' ELSE DATE '2020-01-01' END AS old, \
                 TIMESTAMPTZ '2020-01-01 00:00:00+00' + to_hours((i % 9000)::BIGINT) AS tz, \
                 TIME '00:00:00' + to_seconds((i % 86400)::BIGINT) AS tm \
             FROM range(300123) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let mut queries: Vec<String> = Vec::new();
    for column in ["d", "nd", "ts", "nts"] {
        for part in ["decade", "year", "quarter", "month", "week", "day"] {
            queries.push(format!(
                "SELECT date_trunc('{part}', {column}) AS k, sum(v), count(*) FROM t GROUP BY k"
            ));
        }
        for part in [
            "decade",
            "year",
            "quarter",
            "month",
            "dayofweek",
            "isodow",
            "day",
            "dayofyear",
            "week",
            "yearweek",
            "isoyear",
        ] {
            queries.push(format!(
                "SELECT {part}({column}) AS k, sum(v), count(*) FROM t GROUP BY k"
            ));
        }
        queries.push(format!(
            "SELECT date_trunc('month', {column})::DATE AS k, sum(v) FROM t GROUP BY k"
        ));
        queries.push(format!(
            "SELECT date_trunc('week', {column})::DATE AS k, sum(v) FROM t GROUP BY k"
        ));
    }
    for column in ["ts", "nts"] {
        queries.push(format!(
            "SELECT hour({column}) AS k, sum(v), count(*) FROM t GROUP BY k"
        ));
        queries.push(format!(
            "SELECT minute({column}) AS k, sum(v), count(*) FROM t GROUP BY k"
        ));
        queries.push(format!(
            "SELECT date_trunc('hour', {column}) AS k, sum(v) FROM t GROUP BY k"
        ));
    }
    queries.extend(
        [
            "SELECT date_trunc('month', every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT year(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT month(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT day(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT dayofyear(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT week(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT yearweek(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT isoyear(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT decade(every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT date_trunc('decade', every) AS k, sum(v), count(*) FROM t GROUP BY k",
            "SELECT year(d) AS y, month(d) AS m, sum(v), avg(v) FROM t GROUP BY y, m",
            "SELECT day(d) AS h, dayofyear(d) AS y, sum(v) FROM t GROUP BY h, y",
            "SELECT decade(d) AS h, weekofyear(d) AS w, date_trunc('decade', d) AS c, sum(v) FROM t GROUP BY ALL",
            "SELECT extract(day FROM ts) AS a, date_part('week', nd) AS w, sum(v) FROM t WHERE b GROUP BY a, w",
            "SELECT extract(year FROM d) AS y, date_part('quarter', ts) AS q, b, min(v), max(v) FROM t WHERE v > -900 GROUP BY ALL",
            "SELECT weekday(ts) AS w, hour(ts) AS h, sum(v) FILTER (WHERE b) FROM t GROUP BY w, h",
            "SELECT date_trunc('month', nd) AS a, year(nts) AS y, count(*) FROM t GROUP BY a, y",
            "SELECT year(d) AS y, sum(CASE WHEN b THEN v ELSE 0 END) FROM t WHERE d >= DATE '1995-01-01' AND d < DATE '1997-01-01' GROUP BY y",
            "SELECT i, year(d) AS y, sum(v) FROM t WHERE v > 990 GROUP BY i, y",
        ]
        .map(String::from),
    );
    let on_gpu = queries.len();
    // the CPU's
    queries.extend(
        [
            "SELECT year(endless) AS y, sum(v) FROM t GROUP BY y",
            "SELECT date_trunc('month', endless) AS y, sum(v) FROM t GROUP BY y",
            "SELECT year(old) AS y, sum(v) FROM t GROUP BY y",
            "SELECT date_trunc('week', old) AS y, sum(v) FROM t GROUP BY y",
            "SELECT year(tz) AS y, sum(v) FROM t GROUP BY y",
            "SELECT date_trunc('month', tz) AS y, sum(v) FROM t GROUP BY y",
            "SELECT hour(tm) AS h, sum(v) FROM t GROUP BY h",
            "SELECT hour(d) AS h, date_trunc('hour', d) AS t, sum(v) FROM t GROUP BY h, t",
            "SELECT day(old) AS y, sum(v) FROM t GROUP BY y",
            "SELECT week(endless) AS y, dayofyear(old) AS o, sum(v) FROM t GROUP BY y, o",
            "SELECT week(tz) AS y, sum(v) FROM t GROUP BY y",
            "SELECT century(d) AS c, sum(v) FROM t GROUP BY c",
            "SELECT date_trunc('hour', ts)::DATE AS h, sum(v) FROM t GROUP BY h",
            "SELECT year(d) + 1 AS y, sum(v) FROM t GROUP BY y",
        ]
        .map(String::from),
    );
    let has_gpu = gpu_name().is_ok();
    let mut not_on_gpu = Vec::new();
    for changed in [false, true] {
        if changed {
            for sql in [
                "UPDATE t SET d = DATE '1989-12-31', nts = NULL WHERE i % 5000 = 7",
                "DELETE FROM t WHERE i BETWEEN 200000 AND 210000",
                "INSERT INTO t SELECT * FROM t WHERE i < 3000",
            ] {
                context.query(sql).unwrap();
            }
        }
        for (at, sql) in queries.iter().enumerate() {
            gpu(&mut context, "off");
            let cpu = rows(&mut context, sql);
            gpu(&mut context, "force");
            assert!(rows(&mut context, sql) == cpu, "changed: {changed}: {sql}");
            if has_gpu && !changed {
                let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
                if at >= on_gpu {
                    eprintln!("GPU scan: {}: {sql}", analyzed.contains("GPU Time"));
                } else if !analyzed.contains("GPU Time") {
                    not_on_gpu.push(sql.clone());
                }
            }
        }
    }
    assert!(not_on_gpu.is_empty(), "{}", not_on_gpu.join("\n"));
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// `DOUBLE` columns in conditions, `count`, `min` and `max`, however the file has them: as decimals (ALP), with values among
/// them that are none, in runs, as one value, and as they are.
#[test]
fn gpu_compares_doubles_as_the_cpu() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-doubles-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE t AS SELECT i, (hash(i) % 7)::INTEGER AS k, (hash(i, 1) % 4000)::INTEGER AS many, \
                 (hash(i, 2) % 1000000)::DOUBLE / 100 AS price, ((hash(i, 3) % 2000001)::BIGINT - 1000000)::DOUBLE / 1000 AS d, \
                 CASE WHEN hash(i, 4) % 5 > 0 AND k <> 3 THEN (hash(i, 5) % 5000)::DOUBLE / 10 - 100 END AS n, \
                 CASE hash(i, 6) % 3000 WHEN 0 THEN 'nan'::DOUBLE WHEN 1 THEN 'inf'::DOUBLE WHEN 2 THEN '-inf'::DOUBLE \
                     WHEN 3 THEN sqrt((hash(i, 7) % 1000)::DOUBLE) WHEN 4 THEN 5e-324 WHEN 5 THEN -1e-310 ELSE (hash(i, 8) % 100000)::DOUBLE / 100 END AS odd, \
                 (i // 3000)::DOUBLE + 0.25 AS run, 1.5::DOUBLE AS same, i::DOUBLE AS whole, \
                 sqrt((hash(i, 9) % 1000000)::DOUBLE) AS root, NULL::DOUBLE AS none, \
                 CASE WHEN i % 100000 = 7 THEN '-0.0'::DOUBLE ELSE (hash(i, 10) % 100)::DOUBLE / 10 END AS zero \
             FROM range(300123) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let mut queries: Vec<String> = Vec::new();
    for column in ["price", "d", "n", "odd", "run", "same", "whole", "root", "none"] {
        for aggregates in [
            "SELECT min({c}), max({c}), count({c}), count(*) FROM t",
            "SELECT k, min({c}), max({c}), count({c}) FROM t GROUP BY k",
            "SELECT many, min({c}), max({c}) FROM t GROUP BY many",
            "SELECT i, max({c}) FROM t WHERE i % 2 = 0 OR k = 3 GROUP BY i",
            "SELECT count(*), sum(k) FROM t WHERE {c} > 100.25",
            "SELECT k, count(*) FROM t WHERE {c} >= -1.5 AND {c} < 512 GROUP BY k",
            "SELECT count(*) FROM t WHERE {c} BETWEEN 1.5 AND 31.7",
            "SELECT count(*) FROM t WHERE {c} IN (1.5, 10.25, 'nan')",
            "SELECT count(*) FROM t WHERE {c} NOT IN (1.5, 7, 'inf')",
            "SELECT count(*) FROM t WHERE NOT ({c} <= 20 OR {c} = 'inf') AND k < 5",
            "SELECT count(*) FROM t WHERE {c} IS NULL OR {c} = 'nan'::DOUBLE",
            "SELECT count(*) FROM t WHERE {c} <> price AND {c} < d",
            "SELECT k, max({c}) FILTER (WHERE price > 5000), min({c}) FILTER (WHERE d < 0) FROM t GROUP BY k",
            "SELECT k, min(CASE WHEN price > 9990 THEN {c} ELSE 17.5 END) FROM t GROUP BY k",
        ] {
            queries.push(aggregates.replace("{c}", column));
        }
    }
    // numbers too small for all their digits
    for condition in ["odd > 0 AND odd < 1e-300", "odd = 5e-324", "odd < 0 AND odd >= -1e-310"] {
        queries.push(format!(
            "SELECT k, count(*), min(odd), max(odd) FROM t WHERE {condition} GROUP BY k"
        ));
    }
    // zeros of both kinds compare as equal
    for value in ["0", "'-0.0'::DOUBLE", "3.3"] {
        queries.push(format!(
            "SELECT k, count(*), count(zero) FROM t WHERE zero <= {value} GROUP BY k"
        ));
        queries.push(format!("SELECT count(*) FROM t WHERE zero = {value}"));
    }
    let cpus = [
        // which of the zeros comes first depends on the threads
        "SELECT min(zero) = 0, max(zero) FROM t",
        // without groups: the last digits of a group's sum depend on which thread adds what
        "SELECT sum(price) FROM t",
        "SELECT avg(price), max(price) FROM t",
        "SELECT price, count(*) FROM t GROUP BY price",
        "SELECT count(*) FROM t WHERE price * 2 > 100",
        "SELECT k, max(price + 1) FROM t GROUP BY k",
        "SELECT min(CASE WHEN k = 3 THEN price ELSE '-0.0'::DOUBLE END) FROM t",
        "SELECT count(*) FROM t WHERE k::DOUBLE < price",
    ];
    let has_gpu = gpu_name().is_ok();
    let (mut on_gpu, mut not_on_gpu) = (0, Vec::new());
    for changed in [false, true] {
        if changed {
            for sql in [
                "UPDATE t SET price = 'nan', d = NULL WHERE i % 5000 = 7",
                "DELETE FROM t WHERE i BETWEEN 200000 AND 210000",
                "INSERT INTO t SELECT * FROM t WHERE i < 3000",
            ] {
                context.query(sql).unwrap();
            }
        }
        for sql in queries.iter().map(String::as_str).chain(cpus) {
            gpu(&mut context, "off");
            let cpu = rows(&mut context, sql);
            gpu(&mut context, "force");
            let got = rows(&mut context, sql);
            assert!(
                got == cpu,
                "changed: {changed}: {sql}: {:?}",
                got.iter().zip(&cpu).find(|(a, b)| a != b)
            );
            if has_gpu && !changed {
                let analyzed = explain(&mut context, &format!("ANALYZE {sql}"));
                let gpu_time = analyzed.contains("GPU Time");
                if cpus.contains(&sql) {
                    assert!(!gpu_time, "{sql}");
                } else if gpu_time {
                    on_gpu += 1;
                } else if analyzed.contains("Seq Scan") && !sql.contains("i % 2") {
                    // others the statistics answer, without a scan; a modulo is the CPU's
                    not_on_gpu.push(sql);
                }
            }
        }
    }
    assert!(!has_gpu || on_gpu > 80, "{on_gpu} queries on the GPU");
    assert!(not_on_gpu.is_empty(), "{}", not_on_gpu.join("\n"));
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// `IN` with more values than the binder makes comparisons of, which the optimizer joins with: of every type the GPU reads,
/// with NULLs in the column and in the list.
#[test]
fn gpu_looks_values_up_in_lists() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-lists-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TYPE color AS ENUM ('red', 'green', 'blue', 'white', 'black', 'grey', 'pink', 'gold')",
            "CREATE TABLE t AS SELECT i, (hash(i) % 50)::INTEGER AS k, (hash(i, 1) % 100000)::BIGINT * 1000003 - 7 AS wide, \
                 CASE WHEN hash(i, 2) % 6 > 0 THEN (hash(i, 3) % 40)::SMALLINT END AS n, \
                 (hash(i, 4) % 2000)::DECIMAL(9, 2) / 100 AS p, (hash(i, 5) % 300)::DOUBLE / 10 AS x, \
                 DATE '2020-01-01' + (hash(i, 6) % 400)::INTEGER AS d, \
                 TIMESTAMP '2020-01-01' + to_hours((hash(i, 7) % 1000)::BIGINT) AS ts, \
                 CASE WHEN hash(i, 8) % 9 > 0 THEN 'name' || (hash(i, 9) % 20) END AS s, \
                 (enum_range(NULL::color))[1 + hash(i, 10) % 8] AS c \
             FROM range(300123) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
    let long: Vec<String> = (0..3000i64).map(|i| (i * 31 * 1_000_003 - 7).to_string()).collect();
    let conditions = [
        "k IN (1, 3, 5, 7, 9, 12)".to_string(),
        "k NOT IN (1, 3, 5, 7, 9, 12, 49)".to_string(),
        "k IN (1, 3, 5, 7, 9, 12) AND n > 5".to_string(),
        "k IN (1, 3, 5, 7, 9, 12) AND n IN (2, 4, 8, 16, 32, 39, 1000)".to_string(),
        "n IN (1, 3, 5, 7, 9, 12, 12, 12)".to_string(),
        "n IN (1, 3, 5, 7, 9, 12, NULL)".to_string(),
        "n NOT IN (1, 3, 5, 7, 9, 12)".to_string(),
        "n NOT IN (1, 3, 5, 7, 9, 12, NULL)".to_string(),
        "NOT (n IN (1, 3, 5, 7, 9, 12))".to_string(),
        "k IN (1, 3, 5, 7, 9, 12) OR n = 2".to_string(),
        format!("wide IN ({})", long.join(", ")),
        format!("wide NOT IN ({})", long[..300].join(", ")),
        "k < 20 AND NOT (n = 40 OR n = 5)".to_string(),
        "NOT (n < 40 AND k < 20)".to_string(),
        "n = NULL OR k = 3 OR n > 39".to_string(),
        "n = 1 OR k = 4 OR n = 3 OR n = 5 OR n = 30 OR k = 6 OR n = 39 OR n = 40".to_string(),
        "n <> 1 AND k <> 4 AND n <> 3 AND n <> 5 AND n <> 30 AND k <> 6 AND n <> 39 AND n <> 40".to_string(),
        (0..40)
            .map(|at| format!("(k = {} AND n <> {})", at % 50, at % 37))
            .collect::<Vec<_>>()
            .join(" OR "),
        "p IN (1.25, 2.5, 3.75, 19.99, 0, 7.07)".to_string(),
        "x IN (1.5, 2.5, 'nan', 'inf', 29.9, -0.0, 7.1)".to_string(),
        "d IN ('2020-01-05', '2020-02-05', '2020-03-05', '2020-04-05', '2020-05-05', '2021-01-31')".to_string(),
        "ts IN ('2020-01-01', '2020-01-02 05:00:00', '2020-01-03', '2020-01-04', '2020-01-05', '2020-01-06')"
            .to_string(),
        "s IN ('name1', 'name3', 'name5', 'name7', 'name9', 'name11', 'none')".to_string(),
        "s NOT IN ('name1', 'name3', 'name5', 'name7', 'name9', 'name11')".to_string(),
        "c IN ('red', 'blue', 'black', 'grey', 'pink', 'gold')".to_string(),
    ];
    let mut queries = Vec::new();
    for condition in &conditions {
        queries.push(format!(
            "SELECT count(*), sum(k), min(d), max(n) FROM t WHERE {condition}"
        ));
        queries.push(format!(
            "SELECT k, count(*), sum(n) FROM t WHERE {condition} GROUP BY k"
        ));
        queries.push(format!("SELECT i, count(*) FROM t WHERE {condition} GROUP BY i"));
        queries.push(format!(
            "SELECT k, count(*) FILTER (WHERE {condition}), sum(CASE WHEN {condition} THEN n ELSE 1 END) FROM t GROUP BY k"
        ));
    }
    // a join with a table's rows is no list
    let cpus = ["SELECT count(*) FROM t WHERE k IN (SELECT i FROM t WHERE i < 10)"];
    let has_gpu = gpu_name().is_ok();
    let mut not_on_gpu = Vec::new();
    for changed in [false, true] {
        if changed {
            for sql in [
                "UPDATE t SET k = 3, n = NULL WHERE i % 5000 = 7",
                "DELETE FROM t WHERE i BETWEEN 200000 AND 210000",
                "INSERT INTO t SELECT * FROM t WHERE i < 3000",
            ] {
                context.query(sql).unwrap();
            }
        }
        for sql in queries.iter().map(String::as_str).chain(cpus) {
            gpu(&mut context, "off");
            let cpu = rows(&mut context, sql);
            gpu(&mut context, "force");
            assert!(rows(&mut context, sql) == cpu, "changed: {changed}: {sql:.300}");
            if has_gpu && !changed {
                let on_gpu = explain(&mut context, &format!("ANALYZE {sql}")).contains("GPU Time");
                if cpus.contains(&sql) {
                    assert!(!on_gpu, "{sql}");
                } else if !on_gpu {
                    not_on_gpu.push(format!("{sql:.300}"));
                }
            }
        }
    }
    assert!(not_on_gpu.is_empty(), "{}", not_on_gpu.join("\n"));
    drop(context);
    let _ = std::fs::remove_file(&path);
}

/// A query whose result is streamed lets others change its tables while its reader waits. What the GPU adds up after that
/// is still the rows there were when the query started. Here that is a subquery that stays an expression, as it is in a
/// TRY: each new value of the outer row's plans and runs it again, the later ones after the change.
#[test]
fn gpu_reads_what_its_query_does_beside_others() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-beside-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut context = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        for sql in [
            "CREATE TABLE f AS SELECT (3 + range // 50000)::INTEGER AS k FROM range(400000)",
            "CREATE TABLE t AS SELECT (i % 1000)::INTEGER AS v, (i % 3)::INTEGER AS g FROM range(300000) r(i)",
            "CHECKPOINT",
        ] {
            context.query(sql).unwrap();
        }
    }
    let sql = "SELECT TRY((SELECT sum(v)::BIGINT FROM t WHERE g < f.k)) FROM f";
    for change in [
        "UPDATE t SET v = v + 1",
        "DELETE FROM t WHERE v > 500",
        "INSERT INTO t SELECT 100000, 1 FROM range(5000)",
        "INSERT INTO t SELECT 100000, 1 FROM range(200000); CHECKPOINT",
        "DROP TABLE t",
    ] {
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        let mut context = ClientContext::new(db.clone());
        gpu(&mut context, "force");
        // one thread runs the subqueries in order
        context.query("SET threads = 1").unwrap();
        let (mut first, mut rows) = (true, 0);
        let streamed = context.query_stream(sql, &mut |item| {
            let StreamItem::Chunk(chunk) = item else { return Ok(()) };
            for row in 0..chunk.len() {
                let sum = chunk.column(0).get_value(row).try_to_string()?;
                assert_eq!(sum, "149850000", "{change}: row {}", rows + row);
            }
            rows += chunk.len();
            if std::mem::take(&mut first) {
                let mut other = ClientContext::new(db.clone());
                for statement in change.split("; ") {
                    other.query(statement)?;
                }
            }
            Ok(())
        });
        streamed.unwrap_or_else(|error| panic!("{change}: {error}"));
        assert_eq!(rows, 400_000, "{change}");
        // back to the file's rows, for the next change
        drop((context, db));
        let mut again = ClientContext::new(DatabaseInstance::open_file(&path, false).unwrap());
        again.query("CREATE OR REPLACE TABLE t AS SELECT (i % 1000)::INTEGER AS v, (i % 3)::INTEGER AS g FROM range(300000) r(i)").unwrap();
        again.query("CHECKPOINT").unwrap();
    }
    let _ = std::fs::remove_file(&path);
}

/// Several connections have the GPU at once, as in a server or a notebook, while queries of one of them are interrupted
/// at any moment: each result is the CPU's, and so it is after an interrupt. Then with little memory, which the values
/// that the CPU decodes for the GPU count against.
#[test]
fn gpu_serves_several_connections() {
    let path = std::env::temp_dir().join(format!("pintaildb-gpu-several-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    let mut context = ClientContext::new(db.clone());
    for sql in [
        "CREATE TABLE t AS SELECT (i % 7)::TINYINT AS k, CASE i % 5 WHEN 0 THEN 'A' ELSE 'R' END AS flag, \
             ((i % 100000) / 100)::DECIMAL(15,2) AS price, ((hash(i) % 2001)::INTEGER - 1000) AS v, \
             CASE WHEN hash(i) % 9 = 0 THEN NULL ELSE i % 13 END AS n, (i // 1000)::INTEGER AS run, \
             (hash(i) % 1000000007 * 1000)::BIGINT AS wide \
         FROM range(1200000) r(i)",
        "CHECKPOINT",
    ] {
        context.query(sql).unwrap();
    }
    let queries = [
        "SELECT flag, sum(price), sum(price * (1 - price)), sum(v), count(*) FROM t GROUP BY flag",
        "SELECT k, sum(n), count(n), count(*) FROM t WHERE v > -900 GROUP BY k",
        "SELECT sum(run), min(v), max(v), count(*) FROM t WHERE price BETWEEN 5.5 AND 700",
        "SELECT run, sum(v), count(*) FROM t GROUP BY run",
        // into a hash table: a small batch, then the rest
        "SELECT wide, count(*) FROM t WHERE k < 2 GROUP BY wide",
    ];
    gpu(&mut context, "off");
    let expected = queries.map(|sql| rows(&mut context, sql));
    gpu(&mut context, "force");
    if gpu_name().is_ok() {
        for sql in queries {
            let plan = explain(&mut context, sql);
            assert!(plan.contains("Gpu Scan Aggregate"), "{sql}: {plan}");
        }
    }
    std::thread::scope(|scope| {
        for connection in 0..5 {
            let (db, expected) = (db.clone(), &expected);
            scope.spawn(move || {
                let mut context = ClientContext::new(db);
                gpu(&mut context, "force");
                for round in 0..15 {
                    let at = (connection + round) % queries.len();
                    let sql = queries[at];
                    assert_eq!(rows(&mut context, sql), expected[at], "connection {connection}: {sql}");
                }
            });
        }
        let (db, expected) = (db.clone(), &expected);
        scope.spawn(move || {
            let mut context = ClientContext::new(db);
            gpu(&mut context, "force");
            let handle = context.interrupt_handle();
            let mut interrupted = 0;
            for round in 0..40u32 {
                let at = round as usize % queries.len();
                let sql = queries[at];
                let result = std::thread::scope(|scope| {
                    scope.spawn(|| {
                        std::thread::sleep(std::time::Duration::from_micros(500) * round);
                        handle.interrupt();
                    });
                    context.query(sql).map(|_| ())
                });
                if let Err(error) = result {
                    assert!(error.to_string().contains("Interrupted!"), "{sql}: {error}");
                    interrupted += 1;
                }
                // it may have come after the query's end
                handle.clear();
                assert_eq!(rows(&mut context, sql), expected[at], "after an interrupt: {sql}");
            }
            assert!(interrupted > 0, "no query was interrupted");
        });
    });
    context.query("SET memory_limit = '40MB'").unwrap();
    for (sql, expected) in queries.iter().zip(&expected).take(3) {
        assert_eq!(&rows(&mut context, sql), expected, "with little memory: {sql}");
    }
    drop((context, db));
    let _ = std::fs::remove_file(&path);
}
