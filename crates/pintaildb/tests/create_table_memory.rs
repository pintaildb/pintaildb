//! `CREATE TABLE AS` and `COPY` into a database file on threads hold few rows at a small `memory_limit`, and a
//! transaction holds the rows it adds, not those the table has.
//!
//! Each statement runs in a process of its own, this program again with [`STEP`] set, so that the peak memory of the
//! process is the statement's. It allocates as the shell does.

use pintaildb::Database;
use std::path::{Path, PathBuf};

#[global_allocator]
static GLOBAL: pintaildb_common::alloc::PintailAllocator = pintaildb_common::alloc::PintailAllocator;

/// The SQL that a process of this test runs, in the database file of [`FILE`].
const STEP: &str = "PINTAILDB_TEST_MEMORY_STEP";
const FILE: &str = "PINTAILDB_TEST_MEMORY_FILE";

/// The files of the test, 300 MB, on the disk rather than in the system's temporary folder, which can be in memory.
/// They go also where a check or a step fails.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let name = format!("{name}-{}", std::process::id());
        let folder = Self(Path::new(env!("CARGO_TARGET_TMPDIR")).join(name));
        std::fs::create_dir_all(&folder.0).unwrap();
        folder
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The peak resident memory of this process in MB, where the system reports it (`/proc` on Linux).
fn peak_resident_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? / 1024)
}

/// Runs `sql` in a process of its own: its peak memory in MB, where the system reports it.
fn peak_of(file: &Path, sql: &str) -> Option<u64> {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "one_step", "--nocapture", "--test-threads=1"])
        .env(STEP, sql)
        .env(FILE, file)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{sql}\n{text}\n{errors}");
    let peak = text.split("peak ").nth(1).expect("the step ran");
    peak.split_whitespace().next()?.parse().ok()
}

/// One statement of the other test, in a process of its own; alone, it does nothing.
#[test]
fn one_step() {
    let (Ok(sql), Ok(file)) = (std::env::var(STEP), std::env::var(FILE)) else {
        return;
    };
    let database = Database::open(file, false).unwrap();
    let mut connection = database.connect().unwrap();
    for statement in sql.split(';') {
        connection
            .query(statement)
            .unwrap_or_else(|e| panic!("{statement}: {e}"));
    }
    println!(
        "peak {} MB",
        peak_resident_mb().map_or("unknown".to_string(), |peak| peak.to_string())
    );
}

#[test]
fn threads_that_save_a_table_hold_few_rows() {
    let folder = Folder::new("create-table-memory");
    let directory = &folder.0;
    // 600 MB of rows, in a file of row groups that threads read
    let columns: Vec<String> = (0..24).map(|column| format!("i + {column} AS c{column}")).collect();
    let columns = columns.join(", ");
    let parquet = directory.join("source.parquet").display().to_string();
    peak_of(
        &directory.join("source.db"),
        &format!("COPY (SELECT {columns} FROM range(3000000) r(i)) TO '{parquet}'"),
    );
    let mut peaks = Vec::new();
    for threads in [1, 8] {
        let file = directory.join(format!("threads{threads}.db"));
        let set = format!("SET memory_limit = '200MB'; SET threads = {threads}");
        for sql in [
            format!("{set}; CREATE TABLE t AS SELECT * FROM '{parquet}'"),
            format!("{set}; COPY t FROM '{parquet}' (FORMAT parquet)"),
        ] {
            peaks.extend(peak_of(&file, &sql));
        }
        let database = Database::open(&file, false).unwrap();
        let mut connection = database.connect().unwrap();
        let rows = connection.query("SELECT count(*) FROM t WHERE c23 - c0 = 23").unwrap();
        assert_eq!(rows.value(0, 0).try_to_string().unwrap(), "6000000");
    }
    // a row with a huge text first doesn't stand for the rows after it: they are saved as after a row like them
    let after_row = |name: &str, text: usize, checkpoint: &str| {
        peak_of(
            &directory.join(name),
            &format!(
                "SET memory_limit = '200MB'; SET threads = 8; CREATE TABLE t (i BIGINT, s VARCHAR); \
                 INSERT INTO t SELECT 0, repeat('x', {text}); {checkpoint}; \
                 INSERT INTO t SELECT c0, 'a text of thirty characters ' || c1 FROM '{parquet}'"
            ),
        )
    };
    let small = after_row("small.db", 30, "CHECKPOINT");
    let huge = after_row("huge.db", 5_000_000, "CHECKPOINT");
    // and as well where that row is only in the log
    let logged = after_row("logged.db", 30, "SELECT 1");
    println!("peaks in MB after a small row, a huge one, and a small one in the log: {small:?} {huge:?} {logged:?}");
    if let (Some(small), Some(huge), Some(logged)) = (small, huge, logged) {
        assert!(huge < small + 100, "{small} and {huge} MB");
        assert!(logged < small + 100, "{small} and {logged} MB");
    }
    println!("peaks in MB, CREATE TABLE AS and COPY, 1 thread and 8: {peaks:?}");
    // 411 and 417 MB with one thread in a debug build on Linux, 82 of them the process itself, and 440 and 446 with 8
    if let [create, copy, create_on_threads, copy_on_threads] = peaks[..] {
        assert!(create_on_threads < create + 150, "{peaks:?} MB");
        assert!(copy_on_threads < copy + 150, "{peaks:?} MB");
        assert!(peaks.iter().all(|peak| *peak < 540), "{peaks:?} MB");
    }
}

/// A transaction that adds a row to a large table takes little more than reading the table's size does, and a table
/// that a transaction made takes a large insert as another table does.
#[test]
fn a_transaction_holds_only_its_own_rows() {
    let folder = Folder::new("transaction-memory");
    let file = folder.0.join("large.db");
    let columns: Vec<String> = (0..24).map(|column| format!("i + {column} AS c{column}")).collect();
    let rows = format!("SELECT {} FROM range(2000000) r(i)", columns.join(", "));
    peak_of(
        &file,
        &format!("CREATE TABLE t AS {rows}; CREATE TABLE one AS FROM t LIMIT 1"),
    );
    let nothing = peak_of(&file, "SELECT count(*) FROM t");
    let mut peaks = Vec::new();
    for sql in [
        "BEGIN; INSERT INTO t FROM one; COMMIT",
        "BEGIN; INSERT INTO t FROM one; INSERT INTO t FROM one; ROLLBACK",
        "INSERT INTO t FROM one; BEGIN; INSERT INTO t FROM one; COMMIT",
    ] {
        peaks.push(peak_of(&file, sql));
    }
    println!("peaks in MB, of no insert and of one row in a transaction: {nothing:?} {peaks:?}");
    for peak in peaks {
        if let (Some(nothing), Some(peak)) = (nothing, peak) {
            assert!(peak < nothing + 60, "{peak} MB, and {nothing} without an insert");
        }
    }
    let insert = |name: &str, create: &str| {
        let set = "SET memory_limit = '200MB'; SET threads = 4";
        peak_of(
            &folder.0.join(name),
            &format!("{set}; {create}; INSERT INTO s.t {rows}"),
        )
    };
    let table = format!("CREATE TABLE s.t AS {rows} LIMIT 0");
    let outside = insert("outside.db", &format!("CREATE SCHEMA s; {table}"));
    let inside = insert("inside.db", &format!("CREATE SCHEMA s; BEGIN; {table}; COMMIT"));
    let schema = insert("schema.db", &format!("BEGIN; CREATE SCHEMA s; {table}; COMMIT"));
    println!(
        "peaks in MB, of an insert into a table made outside of a transaction and in one: {outside:?} {inside:?} {schema:?}"
    );
    for made in [inside, schema] {
        if let (Some(outside), Some(made)) = (outside, made) {
            assert!(
                made < outside + 60,
                "{made} MB, and {outside} for a table made outside of a transaction"
            );
        }
    }
}
