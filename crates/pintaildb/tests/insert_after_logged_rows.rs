//! A large `INSERT` into a table whose rows are only in the log writes its row groups to the file before its commit,
//! and nothing of them is there where the process ends before that.

use pintaildb::{Connection, Database};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const FOLDER: &str = "PINTAILDB_LOGGED_ROWS_FOLDER";
/// The rows of an insert: 60 row groups of 2048 rows, and some.
const ROWS: u64 = 123_000;

/// The files of a test, which go also where it fails.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = Self(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        folder
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn row(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

/// The database of `folder`, with small row groups, whose log goes to the file with a CHECKPOINT, or as it is opened.
fn open(folder: &Path) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let file = folder.join("rows.db").display().to_string();
    run(&mut connection, "SET checkpoint_threshold = '10GB'");
    run(&mut connection, "PRAGMA disable_checkpoint_on_shutdown");
    run(&mut connection, "SET threads = 4");
    run(&mut connection, &format!("ATTACH '{file}' AS f (ROW_GROUP_SIZE 2048)"));
    run(&mut connection, "USE f");
    connection
}

/// The rows of insert `n`, from a file that threads read or from a source that one reads.
fn source(folder: &Path, n: u64) -> String {
    match n % 2 {
        0 => format!("'{}'", folder.join("source.parquet").display()),
        _ => format!("(SELECT i, 'text ' || i AS s FROM range({ROWS}) r(i))"),
    }
}

/// What table `t{n}` has: its first row, and all rows of the insert after it in their order, or none of them.
fn check(connection: &mut Connection, n: u64, inserted: bool) {
    let rows = if inserted { ROWS } else { 0 };
    let sum = rows * rows.saturating_sub(1) / 2;
    let sql = format!(
        "SELECT count(*), coalesce(sum(i) FILTER (rowid > 0), 0), \
         count(*) FILTER (rowid > 0 AND i = rowid - 1 AND s = 'text ' || i), any_value(s) FILTER (rowid = 0) FROM t{n}"
    );
    let expected = [
        (rows + 1).to_string(),
        sum.to_string(),
        rows.to_string(),
        "first".to_string(),
    ];
    assert_eq!(row(connection, &sql), expected, "t{n}");
    // by its key, where it has one
    for i in [-1, 0, ROWS as i64 - 1] {
        let found = if i < 0 || inserted { "1" } else { "0" };
        let sql = format!("SELECT count(*) FROM t{n} WHERE i = {i}");
        assert_eq!(row(connection, &sql)[0], found, "t{n}, {i}");
    }
}

/// Tables of one row in the log and a large insert after it, for as long as it lives; every fourth has a key, and a
/// checkpoint comes after every third. Run by `a_killed_insert_leaves_the_rows_before_it`.
#[test]
#[ignore = "it never ends: a_killed_insert_leaves_the_rows_before_it runs it and kills it"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER).map(PathBuf::from) else {
        return;
    };
    let mut connection = open(&folder);
    let mut n = tables(&mut connection);
    loop {
        let key = if n % 4 == 3 { "PRIMARY KEY" } else { "" };
        run(
            &mut connection,
            &format!("CREATE TABLE t{n} (i BIGINT {key}, s VARCHAR)"),
        );
        run(&mut connection, &format!("INSERT INTO t{n} VALUES (-1, 'first')"));
        println!("started {n}");
        run(
            &mut connection,
            &format!("INSERT INTO t{n} SELECT * FROM {}", source(&folder, n)),
        );
        println!("committed {n}");
        if n % 3 == 2 {
            println!("checkpointing {n}");
            run(&mut connection, "CHECKPOINT");
            println!("checkpointed {n}");
        }
        n += 1;
    }
}

fn tables(connection: &mut Connection) -> u64 {
    let sql = "SELECT count(*) FROM pintaildb_tables() WHERE database_name = 'f'";
    row(connection, sql)[0].parse().unwrap()
}

/// The number at the end of `line`, if it says `what`; libtest can print in front of it.
fn number(line: &str, what: &str) -> Option<u64> {
    line.split_once(what)?.1.trim().parse().ok()
}

#[test]
fn a_killed_insert_leaves_the_rows_before_it() {
    let folder = Folder::new("killed-insert");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let parquet = folder.0.join("source.parquet").display().to_string();
    run(
        &mut connection,
        &format!(
            "COPY (SELECT * FROM {}) TO '{parquet}' (ROW_GROUP_SIZE 10000)",
            source(&folder.0, 1)
        ),
    );
    let log = folder.0.join("rows.db.wal");
    let log_size = || std::fs::metadata(&log).map_or(0, |log| log.len());
    let mut delay = 37u64;
    // what was under way where the process was killed: an insert before its commit, a commit that had begun to write
    // the log, and a checkpoint
    let (mut inserts, mut commits, mut checkpoints) = (0, 0, 0);
    // inserts of which nothing is there, and all is there
    let (mut none, mut all) = (0, 0);
    for round in 0..240 {
        if round >= 30 && inserts >= 8 && commits >= 5 && checkpoints >= 5 {
            break;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child", "--ignored", "--nocapture"])
            .env(FOLDER, &folder.0)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = std::sync::mpsc::channel();
        let reading = std::thread::spawn(move || {
            for line in reader.lines().map_while(std::result::Result::ok) {
                let _ = sender.send(line);
            }
        });
        let mut said = Vec::new();
        let mut wait_for = |what: &str| {
            while let Ok(line) = lines.recv_timeout(Duration::from_secs(120)) {
                let found = number(&line, what).is_some();
                said.push(line);
                if found {
                    return;
                }
            }
            panic!("round {round}: the process didn't say {what}");
        };
        delay = (delay * 31 + 17) % 251;
        // from its first insert on, so that a slow start is not what is tested
        wait_for("started ");
        let mut logged = log_size();
        match round % 3 {
            0 => std::thread::sleep(Duration::from_millis(delay)),
            // as soon as the commit writes the log
            1 => {
                let start = Instant::now();
                while log_size() <= logged && start.elapsed() < Duration::from_secs(60) {
                    std::thread::yield_now();
                }
            }
            _ => {
                wait_for("checkpointing ");
                logged = u64::MAX;
                std::thread::sleep(Duration::from_micros(delay * 80));
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        reading.join().unwrap();
        said.extend(lines.try_iter());
        let last = |what: &str| said.iter().filter_map(|line| number(line, what)).max();
        let (started, acknowledged) = (last("started ").unwrap(), last("committed "));
        if acknowledged == Some(started) {
            checkpoints +=
                usize::from(last("checkpointing ") == Some(started) && last("checkpointed ") != Some(started));
        } else if round % 3 == 1 && log_size() > logged {
            commits += 1;
        } else {
            inserts += 1;
        }

        let mut connection = open(&folder.0);
        let tables = tables(&mut connection);
        assert!(tables > started, "round {round}: t{started} is gone");
        if let Some(acknowledged) = acknowledged {
            check(&mut connection, acknowledged, true);
        }
        // the insert that was under way: all of it, where it was committed just before the end, or nothing
        if acknowledged != Some(started) {
            let count = &row(&mut connection, &format!("SELECT count(*) FROM t{started}"))[0];
            check(&mut connection, started, count != "1");
            none += usize::from(count == "1");
            all += usize::from(count != "1");
        }
        // what an unfinished insert left is written over: rows from before it stay as they are, in the file as well
        if round % 4 == 0 {
            if row(&mut connection, &format!("SELECT count(*) FROM t{started}"))[0] == "1" {
                let from = source(&folder.0, started);
                run(&mut connection, &format!("INSERT INTO t{started} SELECT * FROM {from}"));
            }
            run(&mut connection, "CHECKPOINT");
            drop(connection);
            connection = open(&folder.0);
            check(&mut connection, started, true);
        }
        // a round can end between the statements of a table: it has no row then
        for n in 0..tables {
            let count = &row(&mut connection, &format!("SELECT count(*) FROM t{n}"))[0];
            if count != "0" {
                check(&mut connection, n, count != "1");
            }
        }
        // few enough tables to check each round
        if tables > 12 {
            drop(connection);
            for file in ["rows.db", "rows.db.wal"] {
                let _ = std::fs::remove_file(folder.0.join(file));
            }
        }
    }
    println!(
        "killed in {inserts} inserts, {commits} commits and {checkpoints} checkpoints; of the inserts and commits, \
         {none} left nothing and {all} are there"
    );
    assert!(
        inserts >= 8 && commits >= 5 && checkpoints >= 5,
        "{inserts} inserts, {commits} commits, {checkpoints} checkpoints"
    );
}

/// An insert that fails, or is rolled back, after it wrote row groups leaves the rows from before it.
#[test]
fn a_failed_insert_leaves_the_rows_in_the_log() {
    let folder = Folder::new("failed-insert");
    let mut connection = open(&folder.0);
    for n in [0, 1] {
        run(&mut connection, &format!("CREATE TABLE t{n} (i BIGINT, s VARCHAR)"));
        run(&mut connection, &format!("INSERT INTO t{n} VALUES (-1, 'first')"));
        if n == 0 {
            let parquet = folder.0.join("source.parquet").display().to_string();
            run(
                &mut connection,
                &format!("COPY (SELECT * FROM {}) TO '{parquet}'", source(&folder.0, 1)),
            );
        }
        let from = source(&folder.0, n);
        let failing = format!(
            "INSERT INTO t{n} SELECT CASE WHEN i = 120000 THEN error('stop') ELSE i::VARCHAR END::BIGINT, s FROM {from}"
        );
        assert!(connection.query(&failing).is_err());
        check(&mut connection, n, false);
        run(&mut connection, "BEGIN");
        run(&mut connection, &format!("INSERT INTO t{n} SELECT * FROM {from}"));
        // which have ids of the transaction only
        let count = row(&mut connection, &format!("SELECT count(*) FROM t{n}"));
        assert_eq!(count, [(ROWS + 1).to_string()]);
        run(&mut connection, "ROLLBACK");
        check(&mut connection, n, false);
        run(&mut connection, &format!("INSERT INTO t{n} SELECT * FROM {from}"));
        check(&mut connection, n, true);
    }
    // from the log, and from the file
    for checkpoint in [false, true] {
        if checkpoint {
            run(&mut connection, "CHECKPOINT");
        }
        drop(connection);
        connection = open(&folder.0);
        check(&mut connection, 0, true);
        check(&mut connection, 1, true);
    }
}

/// Rows in the log that were updated and deleted stay so in front of a large insert.
#[test]
fn changed_rows_in_the_log_stay_in_front() {
    let folder = Folder::new("changed-rows");
    let mut connection = open(&folder.0);
    run(&mut connection, "CREATE TABLE t (i BIGINT, s VARCHAR)");
    run(
        &mut connection,
        "INSERT INTO t SELECT -i, 'old' FROM range(1, 5001) r(i)",
    );
    run(&mut connection, "DELETE FROM t WHERE i % 2 = 0");
    run(&mut connection, "UPDATE t SET s = 'new' WHERE i < -4000");
    run(
        &mut connection,
        &format!("INSERT INTO t SELECT * FROM {}", source(&folder.0, 1)),
    );
    run(&mut connection, "DELETE FROM t WHERE i BETWEEN 1000 AND 1999");
    let sql = "SELECT count(*), sum(i), count(*) FILTER (s = 'new'), count(*) FILTER (s = 'old'), \
               count(*) FILTER (s = 'text ' || i) FROM t";
    let sum = ROWS * (ROWS - 1) / 2 - (1000..2000).sum::<u64>() - 2500 * 2500;
    let expected = [
        (ROWS + 1500).to_string(),
        sum.to_string(),
        "500".to_string(),
        "2000".to_string(),
        (ROWS - 1000).to_string(),
    ];
    assert_eq!(row(&mut connection, sql), expected);
    for statement in ["SELECT 1", "CHECKPOINT"] {
        run(&mut connection, statement);
        drop(connection);
        connection = open(&folder.0);
        assert_eq!(row(&mut connection, sql), expected, "after {statement}");
    }
}

/// How many bytes the file of `folder` has, and the blocks that are used of it.
fn size(connection: &mut Connection, folder: &Path) -> (u64, String) {
    let used = "SELECT used_blocks FROM pragma_database_size() WHERE database_name = 'f'";
    let bytes = std::fs::metadata(folder.join("rows.db")).unwrap().len();
    (bytes, row(connection, used)[0].clone())
}

/// A process that ends at each point of a commit or of the checkpoint after it: the insert is there or it isn't, and
/// what it wrote is written over by the next one, so that the file ends as one that nothing happened to.
#[test]
fn a_crash_at_each_point_leaves_all_rows_or_none() {
    let clean = Folder::new("no-crash");
    let mut connection = open(&clean.0);
    let insert = format!("INSERT INTO t0 SELECT * FROM {}", source(&clean.0, 1));
    let create = [
        "CREATE OR REPLACE TABLE t0 (i BIGINT, s VARCHAR)",
        "INSERT INTO t0 VALUES (-1, 'first')",
    ];
    for statement in create
        .iter()
        .copied()
        .chain([insert.as_str(), "CHECKPOINT", "CHECKPOINT"])
    {
        run(&mut connection, statement);
    }
    let expected = size(&mut connection, &clean.0);
    for point in [
        "before_wal_flush",
        "after_free_list_write",
        "before_header",
        "before_truncate",
        "before_wal_finish",
    ] {
        let folder = Folder::new(point);
        let mut connection = open(&folder.0);
        let in_commit = point == "before_wal_flush";
        // more than once, as blocks that are lost add up; opening the file writes what is in the log to it, so that the
        // table is made anew for its rows to be in the log only
        for _ in 0..3 {
            for statement in create {
                run(&mut connection, statement);
            }
            if !in_commit {
                run(&mut connection, &insert);
            }
            run(&mut connection, &format!("SET debug_checkpoint_abort = '{point}'"));
            let crash = if in_commit { insert.as_str() } else { "CHECKPOINT" };
            assert!(connection.query(crash).is_err(), "{point}");
            drop(connection);
            connection = open(&folder.0);
            check(&mut connection, 0, !in_commit);
        }
        if in_commit {
            run(&mut connection, &insert);
        }
        // the second checkpoint has the blocks that the first one freed
        run(&mut connection, "CHECKPOINT");
        run(&mut connection, "CHECKPOINT");
        check(&mut connection, 0, true);
        let (bytes, used) = size(&mut connection, &folder.0);
        println!("{point}: {bytes} bytes, {used} blocks used; without a crash: {expected:?}");
        // Those used are the blocks of the rows and one of metadata, no more and no less. The rows can take a block less
        // than without a crash, as opening the file writes them again, all at once.
        let data = "SELECT count(DISTINCT block_id) FROM pragma_storage_info('t0') WHERE block_id >= 0";
        let data: u64 = row(&mut connection, data)[0].parse().unwrap();
        assert_eq!(used, (data + 1).to_string(), "{point}");
        // each table took the place of the one before, which the file had until the checkpoint after
        assert!(bytes <= 3 * expected.0, "{point}: {bytes} bytes, {expected:?}");
        // nor is a block free that has rows: more rows than fit in the free ones change none
        let hash = "SELECT count(*), sum(hash(i, s, rowid)) FROM t0";
        let before = row(&mut connection, hash);
        for n in 1..5 {
            let sql = format!("CREATE TABLE t{n} AS SELECT i, md5(i::VARCHAR) AS s FROM range({ROWS}) r(i)");
            run(&mut connection, &sql);
            run(&mut connection, "CHECKPOINT");
        }
        let after = size(&mut connection, &folder.0).0;
        assert!(
            after > bytes,
            "{point}: {after} bytes after {bytes}, so some blocks are still free"
        );
        drop(connection);
        connection = open(&folder.0);
        assert_eq!(row(&mut connection, hash), before, "{point}");
        for n in 1..5 {
            let sql = format!("SELECT count(*) FILTER (s = md5(i::VARCHAR)), sum(i) FROM t{n}");
            let sum = ROWS * (ROWS - 1) / 2;
            assert_eq!(
                row(&mut connection, &sql),
                [ROWS.to_string(), sum.to_string()],
                "{point}"
            );
        }
    }
}

/// Two inserts in a transaction, with the rows before them deleted beside them, and tables with a key or an index.
#[test]
fn transactions_and_keys_with_rows_in_the_log() {
    let folder = Folder::new("transactions-and-keys");
    let mut connection = open(&folder.0);
    let from = source(&folder.0, 1);
    let tables = [
        ("plain", "i BIGINT, s VARCHAR", ""),
        ("keyed", "i BIGINT PRIMARY KEY, s VARCHAR", ""),
        ("indexed", "i BIGINT, s VARCHAR", "CREATE INDEX by_i ON indexed (i)"),
    ];
    for (name, columns, index) in tables {
        run(&mut connection, &format!("CREATE TABLE {name} ({columns})"));
        if !index.is_empty() {
            run(&mut connection, index);
        }
        run(
            &mut connection,
            &format!("INSERT INTO {name} SELECT -i, 'old' FROM range(1, 5001) r(i)"),
        );
        for end in ["ROLLBACK", "COMMIT"] {
            run(&mut connection, "BEGIN");
            // rows that are neither in the log nor in blocks, before those of a large insert
            run(&mut connection, &format!("INSERT INTO {name} VALUES (-7000, 'old')"));
            run(&mut connection, &format!("INSERT INTO {name} SELECT * FROM {from}"));
            run(
                &mut connection,
                &format!("DELETE FROM {name} WHERE i BETWEEN -5000 AND -1 AND i % 2 = 0"),
            );
            run(
                &mut connection,
                &format!("INSERT INTO {name} SELECT i + {ROWS}, s FROM {from}"),
            );
            run(&mut connection, end);
            let count = row(&mut connection, &format!("SELECT count(*) FROM {name}"))[0].clone();
            let expected = if end == "COMMIT" { 2 * ROWS + 2501 } else { 5000 };
            assert_eq!(count, expected.to_string(), "{name}, {end}");
        }
        // and one that isn't in a transaction, after more rows that only the log has
        run(&mut connection, &format!("INSERT INTO {name} VALUES (-6000, 'old')"));
        run(
            &mut connection,
            &format!("INSERT INTO {name} SELECT i + 2 * {ROWS}, s FROM {from}"),
        );
        let again = format!("INSERT INTO {name} SELECT i - {ROWS}, s FROM {from}");
        assert_eq!(connection.query(&again).is_err(), name == "keyed", "{name}");
        if name != "keyed" {
            run(
                &mut connection,
                &format!("DELETE FROM {name} WHERE i < 0 AND s <> 'old'"),
            );
        }
    }
    let all = 3 * ROWS;
    let old: u64 = (1..=5000).step_by(2).sum::<u64>() + 6000 + 7000;
    for statement in ["SELECT 1", "SELECT 1", "CHECKPOINT"] {
        run(&mut connection, statement);
        drop(connection);
        connection = open(&folder.0);
        for (name, _, _) in tables {
            let sql =
                format!("SELECT count(*), sum(i), count(*) FILTER (s = 'old'), count(DISTINCT rowid) FROM {name}");
            let rows = all + 2502;
            let sum = all * (all - 1) / 2 - old;
            let expected = [rows.to_string(), sum.to_string(), "2502".to_string(), rows.to_string()];
            assert_eq!(row(&mut connection, &sql), expected, "{name} after {statement}");
            let one = format!("SELECT count(*) FROM {name} WHERE i = 200000");
            assert_eq!(row(&mut connection, &one)[0], "1", "{name} after {statement}");
        }
    }
}

/// A large insert that fails at its end leaves the rows from before it in the running process, whatever was done to them
/// before, and so does what comes after: another insert, a checkpoint, and opening the file again.
#[test]
fn a_failed_insert_leaves_changed_rows_in_the_running_process() {
    let folder = Folder::new("failed-after-changes");
    let mut connection = open(&folder.0);
    let changes = [
        "SELECT 1",
        "DELETE FROM t WHERE i % 3 = 0",
        "DELETE FROM t WHERE i > 4000",
        "UPDATE t SET s = 'new' WHERE i % 5 = 0",
        "UPDATE t SET i = i + 10000 WHERE i < 100",
        "TRUNCATE t; INSERT INTO t SELECT i, 'again' FROM range(70) r(i)",
        "ALTER TABLE t ADD COLUMN more INTEGER DEFAULT 7; ALTER TABLE t DROP COLUMN more",
        "DELETE FROM t WHERE i < 10; ALTER TABLE t ALTER s TYPE VARCHAR USING s || '!'",
        "BEGIN; DELETE FROM t WHERE i < 2000; INSERT INTO t VALUES (1, 'gone'); ROLLBACK",
        "BEGIN; DELETE FROM t WHERE i < 2000; INSERT INTO t VALUES (1, 'stays'); COMMIT",
    ];
    let sql = "SELECT count(*), sum(i), sum(hash(i, s)), count(DISTINCT rowid) FROM t";
    let good = format!("INSERT INTO t SELECT * FROM {}", source(&folder.0, 1));
    let bad = format!(
        "INSERT INTO t SELECT CASE WHEN i = {} THEN 'x' ELSE i::VARCHAR END::BIGINT, s FROM {}",
        ROWS - 2,
        source(&folder.0, 1)
    );
    for change in changes {
        for replayed in [false, true] {
            run(&mut connection, "DROP TABLE IF EXISTS t");
            run(&mut connection, "CREATE TABLE t (i BIGINT, s VARCHAR)");
            run(&mut connection, "INSERT INTO t SELECT i, 'old' FROM range(5000) r(i)");
            run(&mut connection, change);
            if replayed {
                drop(connection);
                connection = open(&folder.0);
            }
            let before = row(&mut connection, sql);
            for _ in 0..2 {
                let error = connection.query(&bad).expect_err(change).to_string();
                assert!(error.contains("Conversion"), "{error}");
                assert_eq!(row(&mut connection, sql), before, "{change}, {replayed}");
            }
            run(&mut connection, &good);
            let after = row(&mut connection, sql);
            let count = |row: &[String]| row[0].parse::<u64>().unwrap();
            assert_eq!(count(&after), count(&before) + ROWS, "{change}, {replayed}");
            assert_eq!(after[3], after[0], "{change}, {replayed}");
            for last in ["SELECT 1", "CHECKPOINT"] {
                run(&mut connection, last);
                drop(connection);
                connection = open(&folder.0);
                assert_eq!(row(&mut connection, sql), after, "{change}, {replayed}, {last}");
            }
        }
    }
}

/// The blocks of inserts that fail or are rolled back are free again in the running process: the file doesn't grow.
#[test]
fn blocks_of_inserts_that_fail_are_free_again() {
    let folder = Folder::new("free-blocks");
    let mut connection = open(&folder.0);
    let from = source(&folder.0, 1);
    let mut sizes = Vec::new();
    for _ in 0..6 {
        run(&mut connection, "CREATE TABLE t (i BIGINT, s VARCHAR)");
        run(&mut connection, "INSERT INTO t VALUES (-1, 'first')");
        let bad = format!("INSERT INTO t SELECT CASE WHEN i = 122990 THEN error('stop') ELSE i END, s FROM {from}");
        assert!(connection.query(&bad).is_err());
        let rolled_back = format!("BEGIN; INSERT INTO t SELECT * FROM {from}; ROLLBACK");
        run(&mut connection, &rolled_back);
        assert_eq!(row(&mut connection, "SELECT count(*) FROM t")[0], "1");
        run(&mut connection, "DROP TABLE t");
        run(&mut connection, "CHECKPOINT");
        sizes.push(size(&mut connection, &folder.0));
    }
    println!("bytes and used blocks after each round: {sizes:?}");
    assert!(sizes[5].0 <= sizes[1].0, "{sizes:?}");
    let used: Vec<u64> = sizes.iter().map(|size| size.1.parse().unwrap()).collect();
    assert!(used[5] <= used[1], "{sizes:?}");
}
