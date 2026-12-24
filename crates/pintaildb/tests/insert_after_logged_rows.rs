//! A large `INSERT` into a table whose rows are only in the log writes its row groups to the file before its commit,
//! and nothing of them is there where the process ends before that.

use pintaildb::{Connection, Database};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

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
        .map(|column| result.value(0, column).try_to_string().unwrap())
        .collect()
}

/// The database of `folder`, with small row groups, whose log is only written to the file by a CHECKPOINT.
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
}

/// Tables of one row in the log and a large insert after it, for as long as it lives. Run by
/// `a_killed_insert_leaves_the_rows_before_it`.
#[test]
#[ignore = "it never ends: a_killed_insert_leaves_the_rows_before_it runs it and kills it"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER).map(PathBuf::from) else {
        return;
    };
    let mut connection = open(&folder);
    let mut n: u64 = row(
        &mut connection,
        "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'f'",
    )[0]
    .parse()
    .unwrap();
    loop {
        run(&mut connection, &format!("CREATE TABLE t{n} (i BIGINT, s VARCHAR)"));
        run(&mut connection, &format!("INSERT INTO t{n} VALUES (-1, 'first')"));
        println!("started {n}");
        run(
            &mut connection,
            &format!("INSERT INTO t{n} SELECT * FROM {}", source(&folder, n)),
        );
        println!("committed {n}");
        if n % 5 == 4 {
            run(&mut connection, "CHECKPOINT");
        }
        n += 1;
    }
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
    let mut delay = 37u64;
    // inserts that were killed on their way, and those that were acknowledged
    let (mut killed, mut committed) = (0, 0);
    for round in 0..200 {
        if round >= 25 && killed >= 10 && committed >= 10 {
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
        // from its first insert on, so that a slow start is not what is tested
        let mut said = Vec::new();
        if let Ok(line) = lines.recv_timeout(Duration::from_secs(60)) {
            said.push(line);
        }
        delay = (delay * 31 + 17) % 251;
        std::thread::sleep(Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();
        reading.join().unwrap();
        said.extend(lines.try_iter());
        let number = |what: &str| {
            let numbers = said
                .iter()
                .filter_map(|line| line.split_once(what)?.1.trim().parse::<u64>().ok());
            numbers.max()
        };
        let (started, acknowledged) = (number("started "), number("committed "));

        let mut connection = open(&folder.0);
        let tables: u64 = row(
            &mut connection,
            "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'f'",
        )[0]
        .parse()
        .unwrap();
        if let Some(acknowledged) = acknowledged {
            assert!(tables > acknowledged, "round {round}: t{acknowledged} is gone");
            check(&mut connection, acknowledged, true);
            committed += 1;
        }
        // the insert that was under way: all of it, where it was committed just before the end, or nothing
        if let Some(started) = started.filter(|started| Some(*started) != acknowledged) {
            let count = &row(&mut connection, &format!("SELECT count(*) FROM t{started}"))[0];
            check(&mut connection, started, count != "1");
            killed += usize::from(count == "1");
        }
        // what an unfinished insert left is overwritten: earlier rows stay as they are, in the file as well
        let last = started.or(acknowledged);
        if let Some(last) = last.filter(|_| round % 3 == 0) {
            let more = format!("INSERT INTO t{last} SELECT * FROM {}", source(&folder.0, last));
            let before = row(&mut connection, &format!("SELECT count(*) FROM t{last}"))[0].clone();
            if before == "1" {
                run(&mut connection, &more);
            }
            run(&mut connection, "CHECKPOINT");
            drop(connection);
            connection = open(&folder.0);
            check(&mut connection, last, true);
        }
        // the table of a round that ended before its first row makes no difference to the next
        for n in 0..tables.saturating_sub(1) {
            let count = &row(&mut connection, &format!("SELECT count(*) FROM t{n}"))[0];
            if count != "0" {
                check(&mut connection, n, count != "1");
            }
        }
    }
    println!("{killed} inserts were killed, {committed} rounds had one that was committed");
    assert!(
        killed >= 10 && committed >= 10,
        "{killed} killed, {committed} committed"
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
        check(&mut connection, n, true);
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
        "CREATE TABLE t0 (i BIGINT, s VARCHAR)",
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
        for statement in create {
            run(&mut connection, statement);
        }
        let in_commit = point == "before_wal_flush";
        // more than once, as blocks that are lost add up
        for _ in 0..3 {
            if !in_commit && row(&mut connection, "SELECT count(*) FROM t0")[0] == "1" {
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
        assert_eq!(used, expected.1, "{point}");
        // two blocks of metadata may be elsewhere
        assert!(
            bytes <= expected.0 + 2 * 262_144,
            "{point}: {bytes} bytes, {expected:?}"
        );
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
            run(&mut connection, &format!("INSERT INTO {name} SELECT * FROM {from}"));
            run(
                &mut connection,
                &format!("DELETE FROM {name} WHERE i < 0 AND i % 2 = 0"),
            );
            run(
                &mut connection,
                &format!("INSERT INTO {name} SELECT i + {ROWS}, s FROM {from}"),
            );
            run(&mut connection, end);
            let count = row(&mut connection, &format!("SELECT count(*) FROM {name}"))[0].clone();
            let expected = if end == "COMMIT" { 2 * ROWS + 2500 } else { 5000 };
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
    let old: u64 = (1..=5000).step_by(2).sum::<u64>() + 6000;
    for statement in ["SELECT 1", "SELECT 1", "CHECKPOINT"] {
        run(&mut connection, statement);
        drop(connection);
        connection = open(&folder.0);
        for (name, _, _) in tables {
            let sql =
                format!("SELECT count(*), sum(i), count(*) FILTER (s = 'old'), count(DISTINCT rowid) FROM {name}");
            let rows = all + 2501;
            let sum = all * (all - 1) / 2 - old;
            let expected = [rows.to_string(), sum.to_string(), "2501".to_string(), rows.to_string()];
            assert_eq!(row(&mut connection, &sql), expected, "{name} after {statement}");
            let one = format!("SELECT count(*) FROM {name} WHERE i = 200000");
            assert_eq!(row(&mut connection, &one)[0], "1", "{name} after {statement}");
        }
    }
}
