//! Large inserts of a transaction, whose row groups go to blocks before its commit: what each statement does with them
//! afterwards, in the transaction and in others beside it, gives the rows that a database in memory has, which writes
//! nothing ahead.

use super::*;
use pintaildb_core::storage::block_manager::{FileChange, SingleFileBlockManager};
use std::path::PathBuf;

const BLOCK_SIZE: usize = 16384;
/// Where the first block is, after the headers.
const BLOCKS_AT: u64 = 3 * 4096;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-txn-ahead-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path) -> Result<Arc<DatabaseInstance>> {
    let options = AttachOptions {
        block_size: Some(BLOCK_SIZE as u64),
        row_group_size: Some(2048),
        ..Default::default()
    };
    let db = DatabaseInstance::open_with(path, &options)?;
    ClientContext::new(db.clone()).query("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold='1TB'")?;
    Ok(db)
}

fn with_log(path: &Path) -> PathBuf {
    let mut log = path.as_os_str().to_owned();
    log.push(".wal");
    log.into()
}

fn texts(connection: &mut ClientContext, sql: &str) -> Result<Vec<String>> {
    let result = connection.query(sql)?;
    let cells = (0..result.row_count()).flat_map(|row| (0..result.column_count()).map(move |column| (column, row)));
    Ok(cells
        .map(|(column, row)| result.value(column, row).try_to_string().unwrap())
        .collect())
}

/// The rows of every table, in their order.
fn contents(connection: &mut ClientContext) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for table in texts(connection, "SELECT table_name FROM pintaildb_tables() ORDER BY 1")? {
        let rows = texts(
            connection,
            &format!(
                "SELECT count(*), md5(string_agg(x::VARCHAR, ',' ORDER BY id)) FROM (SELECT all_of_it AS x, rowid AS id FROM {table} all_of_it)"
            ),
        )?;
        found.push(format!("{table}: {}", rows.join(" ")));
    }
    Ok(found)
}

fn row_ids(connection: &mut ClientContext) -> Vec<String> {
    texts(
        connection,
        "SELECT count(*), min(rowid), max(rowid), sum(hash(rowid, i)) FROM t",
    )
    .unwrap_or_default()
}

fn blocks(db: &DatabaseInstance) -> &SingleFileBlockManager {
    db.file.as_ref().unwrap().buffer.block_manager()
}

/// How many blocks of the file are neither free nor past its end.
fn taken(db: &DatabaseInstance) -> usize {
    blocks(db).header().block_count as usize - blocks(db).free_list().len()
}

const ROWS: &str = "CASE WHEN i % 1000 = 0 THEN repeat(md5(i::VARCHAR), 200) ELSE md5(i::VARCHAR) END";

/// `add(a,b)` in a statement is an INSERT of the numbers from a up to b.
fn sql(statement: &str) -> String {
    match statement.strip_prefix("add(").and_then(|rest| rest.strip_suffix(')')) {
        Some(range) => format!("INSERT INTO t SELECT i, {ROWS} FROM range({range}) r(i)"),
        None => statement.to_string(),
    }
}

/// Two connections: a statement that starts with `other: ` runs on the second one.
struct Pair(ClientContext, ClientContext);

impl Pair {
    fn of(db: &Arc<DatabaseInstance>) -> Self {
        Self(ClientContext::new(db.clone()), ClientContext::new(db.clone()))
    }

    /// What the statement gave: its values, or its error.
    fn run(&mut self, statement: &str) -> Vec<String> {
        let (connection, statement) = match statement.strip_prefix("other: ") {
            Some(statement) => (&mut self.1, statement),
            None => (&mut self.0, statement),
        };
        if statement == "CHECKPOINT" && connection.db.file.is_none() {
            return Vec::new();
        }
        texts(connection, &sql(statement)).unwrap_or_else(|error| vec![format!("error: {error}")])
    }
}

const START: [&str; 5] = [
    "CREATE TABLE t(i BIGINT, s VARCHAR)",
    "add(0, 5000)",
    "CREATE TABLE u(i BIGINT)",
    "CHECKPOINT",
    // rows that only the log has
    "add(5000, 5100)",
];

const SUM: &str = "SELECT count(*), sum(i), min(rowid), max(rowid), sum(hash(i, s)) FROM t";

/// What a transaction does, and whether row groups of it are in blocks when it commits.
const CASES: [(&str, bool, &[&str]); 29] = [
    ("one", true, &["add(10000, 35000)"]),
    ("whole row groups", true, &["add(10000, 20240)", "add(30000, 40240)"]),
    (
        "small ones around it",
        true,
        &["add(9000, 9100)", "add(10000, 35000)", SUM, "add(35000, 35100)"],
    ),
    (
        "others in between",
        true,
        &[
            "add(10000, 24500)",
            "other: add(30000, 30010)",
            "add(24500, 39000)",
            "other: add(40000, 45000)",
            "other: CHECKPOINT",
            "add(39000, 54000)",
        ],
    ),
    (
        "others delete and checkpoint",
        true,
        &[
            "add(10000, 24500)",
            "other: DELETE FROM t WHERE i % 3 = 0",
            "other: CHECKPOINT",
            SUM,
            "add(24500, 39000)",
        ],
    ),
    (
        "after a delete",
        true,
        &["DELETE FROM t WHERE i % 7 = 0", "add(10000, 35000)", SUM],
    ),
    (
        "after an update",
        true,
        &["UPDATE t SET s = 'new' WHERE i % 7 = 0", "add(10000, 35000)", SUM],
    ),
    ("instead of all", true, &["DELETE FROM t", "add(10000, 35000)", SUM]),
    (
        "after a delete beside others",
        true,
        &[
            "DELETE FROM t WHERE i % 7 = 0",
            "other: add(30000, 30010)",
            "add(10000, 35000)",
            SUM,
        ],
    ),
    (
        "some deleted again",
        true,
        &[
            "add(10000, 35000)",
            "DELETE FROM t WHERE i BETWEEN 11000 AND 12500",
            SUM,
            "add(40000, 53000)",
            SUM,
        ],
    ),
    (
        "a delete of both",
        true,
        &[
            "add(10000, 35000)",
            "DELETE FROM t WHERE i % 5 = 0",
            "add(40000, 53000)",
            SUM,
        ],
    ),
    (
        "updated",
        true,
        &[
            "add(10000, 35000)",
            "UPDATE t SET s = 'new' WHERE i % 5 = 0",
            "add(40000, 53000)",
            SUM,
        ],
    ),
    (
        "own updated",
        true,
        &["add(10000, 35000)", "UPDATE t SET s = 'new' WHERE i = 12345", SUM],
    ),
    (
        "others updated",
        true,
        &["add(10000, 35000)", "UPDATE t SET s = 'new' WHERE i = 17", SUM],
    ),
    ("all deleted", true, &["add(10000, 35000)", "DELETE FROM t", SUM]),
    (
        "own deleted",
        true,
        &["add(10000, 35000)", "DELETE FROM t WHERE i >= 10000", SUM],
    ),
    (
        "a new column",
        true,
        &[
            "add(10000, 35000)",
            "ALTER TABLE t ADD COLUMN x INTEGER DEFAULT 3",
            "INSERT INTO t SELECT i, 'x', i FROM range(5000) r(i)",
            SUM,
        ],
    ),
    (
        "another type",
        true,
        &["add(10000, 35000)", "ALTER TABLE t ALTER i TYPE VARCHAR"],
    ),
    (
        "another name",
        true,
        &[
            "add(10000, 35000)",
            "ALTER TABLE t RENAME TO v",
            "INSERT INTO v SELECT i, 'x' FROM range(5000) r(i)",
        ],
    ),
    (
        "a comment",
        true,
        &[
            "add(10000, 35000)",
            "COMMENT ON TABLE t IS 'more'",
            "add(40000, 53000)",
            SUM,
        ],
    ),
    (
        // (whose rows it needs in memory)
        "an index",
        false,
        &[
            "add(10000, 35000)",
            "CREATE INDEX x ON t(i)",
            "SELECT s FROM t WHERE i = 12345",
            "add(40000, 53000)",
        ],
    ),
    ("dropped", true, &["add(10000, 35000)", "DROP TABLE t"]),
    (
        "from itself",
        true,
        &[
            "INSERT INTO t SELECT i + 10000, s FROM t",
            "INSERT INTO t SELECT i + 100000, s FROM t",
            SUM,
        ],
    ),
    (
        "two tables",
        true,
        &[
            "add(10000, 35000)",
            "INSERT INTO u SELECT i FROM t",
            "SELECT count(*), sum(i) FROM u",
        ],
    ),
    (
        "refused",
        true,
        &[
            "add(10000, 35000)",
            "INSERT INTO t SELECT i, CASE WHEN i = 8000 THEN error('no') ELSE 'x' END FROM range(20000) r(i)",
        ],
    ),
    // (rows that RETURNING needs come back to memory, and no checkpoint may look for their row groups)
    (
        "returned by a delete",
        false,
        &[
            "add(10000, 35000)",
            "DELETE FROM t WHERE i IN (5, 20000) RETURNING i, rowid",
        ],
    ),
    (
        "returned by an update, and more after it",
        true,
        &[
            "add(10000, 35000)",
            "UPDATE t SET s = 'new' WHERE i IN (5, 20000) RETURNING i, s, rowid",
            "add(40000, 60000)",
            "DELETE FROM t WHERE i = 45000",
        ],
    ),
    ("dropped by others", true, &["add(10000, 35000)", "other: DROP TABLE t"]),
    ("small", false, &["add(10000, 12000)", "DELETE FROM t WHERE i = 3", SUM]),
];

/// What a case gives in `db`: each statement's result, then the row ids and the rows, as both connections see them.
fn play(db: &Arc<DatabaseInstance>, statements: &[&str], end: &str, before_end: &mut dyn FnMut()) -> Vec<Vec<String>> {
    let mut pair = Pair::of(db);
    pair.run("BEGIN");
    let mut results: Vec<Vec<String>> = statements.iter().map(|statement| pair.run(statement)).collect();
    before_end();
    results.push(pair.run(end));
    results.push(row_ids(&mut pair.0));
    results.push(row_ids(&mut pair.1));
    results.push(contents(&mut pair.0).unwrap());
    // what comes after goes on from there
    results.push(pair.run("add(50000, 55000)"));
    results.push(pair.run("DELETE FROM t WHERE i % 11 = 0"));
    results.push(contents(&mut pair.1).unwrap());
    results
}

fn check(threads: usize) {
    let folder = Folder::new(&format!("cases-{threads}"));
    let start = folder.0.join("start.db");
    let prepare = |db: &Arc<DatabaseInstance>| {
        for statement in START {
            let result = Pair::of(db).run(statement);
            assert!(!result.iter().any(|value| value.starts_with("error")), "{result:?}");
        }
    };
    let db = open(&start).unwrap();
    prepare(&db);
    drop(db);
    let mut wrong = Vec::new();
    for (name, writes, statements) in CASES {
        for end in ["COMMIT", "ROLLBACK"] {
            let what = format!("{name}, {end}, {threads} threads");
            let in_memory = DatabaseInstance::new();
            in_memory.catalog.set_row_group_rows(2048);
            prepare(&in_memory);
            let expected = play(&in_memory, statements, end, &mut || ());
            let path = folder.0.join("case.db");
            let _ = std::fs::remove_file(with_log(&path));
            std::fs::copy(&start, &path).unwrap();
            std::fs::copy(with_log(&start), with_log(&path)).unwrap();
            let db = open(&path).unwrap();
            ClientContext::new(db.clone())
                .query(&format!("SET threads = {threads}"))
                .unwrap();
            let before = taken(&db);
            let mut ahead = 0;
            let found = play(&db, statements, end, &mut || ahead = taken(&db).saturating_sub(before));
            if found != expected {
                let at = found.iter().zip(&expected).position(|(a, b)| a != b).unwrap();
                wrong.push(format!(
                    "{what}: result {at}: {:?} instead of {:?}",
                    found[at], expected[at]
                ));
                continue;
            }
            if (ahead > 0) != writes {
                wrong.push(format!("{what}: {ahead} blocks were written ahead"));
            }
            // opened from the log, from the file, and with nothing left behind
            let mut rows = expected.last().unwrap().clone();
            if threads > 1 {
                // or a checkpoint of the rows as the commit left them comes first
                let mut connection = ClientContext::new(db.clone());
                for round in 0..2 {
                    connection.query("CHECKPOINT").unwrap();
                    let again = contents(&mut connection).unwrap();
                    if again != rows {
                        wrong.push(format!("{what}, checkpoint {round}: {again:?} instead of {rows:?}"));
                    }
                }
                let left = db.file.as_ref().unwrap().buffer.provisional_blocks();
                if left > 0 {
                    wrong.push(format!("{what}: {left} blocks stay in memory"));
                }
            }
            drop(db);
            for round in 0..3 {
                let again = open(&path).and_then(|db| {
                    let rows = contents(&mut ClientContext::new(db.clone()))?;
                    ClientContext::new(db.clone()).query("CHECKPOINT")?;
                    Ok((db, rows))
                });
                match again {
                    Ok((_, again)) if again == rows => {}
                    Ok((_, again)) => wrong.push(format!("{what}, opened {round}: {again:?} instead of {rows:?}")),
                    Err(error) => wrong.push(format!("{what}, opened {round}: {error}")),
                }
            }
            let db = open(&path).unwrap();
            let mut connection = ClientContext::new(db.clone());
            for table in texts(&mut connection, "SELECT table_name FROM pintaildb_tables()").unwrap() {
                connection.query(&format!("DROP TABLE {table}")).unwrap();
            }
            connection
                .query("CHECKPOINT; CREATE TABLE last(i INTEGER); CHECKPOINT")
                .unwrap();
            rows.clear();
            if taken(&db) > 2 {
                wrong.push(format!("{what}: {} blocks are lost", taken(&db)));
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn what_a_transaction_does_with_rows_it_wrote_ahead() {
    check(1);
}

#[test]
fn what_a_transaction_of_threads_does_with_rows_it_wrote_ahead() {
    check(4);
}

/// Files whose rows threads read, which save them side by side.
#[test]
fn a_copy_in_a_transaction() {
    let folder = Folder::new("copy");
    let db = open(&folder.0.join("copy.db")).unwrap();
    let mut pair = Pair::of(&db);
    pair.run("SET threads = 4");
    pair.run("CREATE TABLE t(i BIGINT, s VARCHAR)");
    for format in ["csv", "parquet"] {
        let file = folder.0.join(format!("rows.{format}")).display().to_string();
        let copied = format!("COPY (SELECT i, {ROWS} AS s FROM range(60000) r(i)) TO '{file}' (FORMAT {format})");
        assert_eq!(pair.run(&copied), ["60000"]);
        pair.run("BEGIN");
        let before = taken(&db);
        assert_eq!(pair.run(&format!("COPY t FROM '{file}'")), ["60000"]);
        assert!(taken(&db) > before + 20, "{format}: written ahead");
        assert!(pair.0.catalog().get_table(None, "t").unwrap().rows_in_memory() < 6 * 2048);
        pair.run("COMMIT");
        let sum = "SELECT count(*), sum(i), count(DISTINCT rowid), bool_and(rowid % 60000 = i) FROM t";
        assert_eq!(
            pair.run(&format!("other: {sum}")),
            ["60000", "1799970000", "60000", "true"],
            "{format}"
        );
        pair.run("CREATE OR REPLACE TABLE t(i BIGINT, s VARCHAR)");
    }
}

fn apply(change: &FileChange, file: &mut Vec<u8>) {
    match change {
        FileChange::Write { location, bytes } => {
            let (from, to) = (*location as usize, *location as usize + bytes.len());
            file.resize(file.len().max(to), 0);
            file[from..to].copy_from_slice(bytes);
        }
        FileChange::SetLength(length) => file.truncate(*length as usize),
        FileChange::Sync => {}
    }
}

/// A crash after every change to the file, of the inserts, the commit and a checkpoint beside them: only what the log
/// has is there after it.
#[test]
fn a_crash_during_or_after_the_inserts_loses_nothing() {
    let folder = Folder::new("crash");
    let path = folder.0.join("crash.db");
    let db = open(&path).unwrap();
    START.iter().for_each(|statement| drop(Pair::of(&db).run(statement)));
    let mut pair = Pair::of(&db);
    let log = || std::fs::read(with_log(&path)).ok();
    let mut file = std::fs::read(&path).unwrap();
    let crashed = folder.0.join("crashed.db");
    let mut opened = 0;
    let mut opens = |file: &[u8], log: Option<&[u8]>, expected: &[String], when: &str| {
        std::fs::write(&crashed, file).unwrap();
        let _ = std::fs::remove_file(with_log(&crashed));
        if let Some(log) = log {
            std::fs::write(with_log(&crashed), log).unwrap();
        }
        for round in 0..2 {
            let db = open(&crashed).unwrap_or_else(|error| panic!("{when}, opened {round}: {error}"));
            let found = contents(&mut ClientContext::new(db.clone())).unwrap();
            assert_eq!(found, expected, "{when}, opened {round}");
            ClientContext::new(db.clone())
                .query("INSERT INTO u VALUES (-1); DELETE FROM u WHERE i = -1; CHECKPOINT")
                .unwrap();
        }
        opened += 1;
    };
    let steps = [
        "BEGIN",
        "add(10000, 24500)",
        "other: DELETE FROM t WHERE i % 3 = 0",
        "other: CHECKPOINT",
        "add(24500, 39000)",
        "other: INSERT INTO u SELECT i FROM range(5000) r(i)",
        "COMMIT",
        "add(40000, 44000)",
        "CHECKPOINT",
    ];
    for step in steps {
        let (before, log_before) = (contents(&mut ClientContext::new(db.clone())).unwrap(), log());
        blocks(&db).record_changes();
        let result = pair.run(step);
        assert!(
            !result.iter().any(|value| value.starts_with("error")),
            "{step}: {result:?}"
        );
        let changes = blocks(&db).record_changes();
        if step == "COMMIT" {
            // the log that names the blocks comes after them on the disk
            assert!(
                matches!(changes.last(), Some(FileChange::Sync)),
                "{} changes",
                changes.len()
            );
        }
        let header =
            |change: &FileChange| matches!(change, FileChange::Write { location, .. } if *location < BLOCKS_AT);
        let header = changes.iter().rposition(header).unwrap_or(usize::MAX);
        for (at, change) in changes.iter().enumerate() {
            apply(change, &mut file);
            // (of the blocks that an insert writes, some)
            if !matches!(step, "COMMIT" | "CHECKPOINT" | "other: CHECKPOINT") && at % 8 != 0 {
                continue;
            }
            // the log of before, which a checkpoint needs until its header is there
            let log = if at < header { log_before.as_deref() } else { None };
            opens(&file, log, &before, &format!("{step}, stopped after change {at}"));
        }
        let now = contents(&mut ClientContext::new(db.clone())).unwrap();
        file = std::fs::read(&path).unwrap();
        opens(&file, log().as_deref(), &now, &format!("after {step}"));
    }
    assert!(opened > 60, "{opened} states");
}

/// Two transactions that insert at once, each beside the other's blocks and the checkpoints of a third connection.
#[test]
fn transactions_that_insert_at_once() {
    let folder = Folder::new("at-once");
    let path = folder.0.join("rows.db");
    let db = open(&path).unwrap();
    Pair::of(&db).run("CREATE TABLE t(i BIGINT, s VARCHAR)");
    let kept = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for thread in 0..3usize {
            let (db, kept) = (&db, &kept);
            scope.spawn(move || {
                let mut pair = Pair::of(db);
                for round in 0..8usize {
                    let first = (thread * 100 + round) * 100_000;
                    pair.run("BEGIN");
                    for part in 0..3 {
                        let from = first + part * 12000;
                        let result = pair.run(&format!("add({from}, {})", from + 12000));
                        assert_eq!(result, ["12000"], "thread {thread} round {round}");
                    }
                    let end = if round % 3 == 2 { "ROLLBACK" } else { "COMMIT" };
                    let result = pair.run(end);
                    assert!(
                        result.is_empty() || !result[0].starts_with("error"),
                        "{end}: {result:?}"
                    );
                    kept.fetch_add(usize::from(end == "COMMIT"), AtomicOrdering::SeqCst);
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..15 {
                let result = Pair::of(&db).run("CHECKPOINT");
                assert!(result.is_empty() || !result[0].contains("invalidated"), "{result:?}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
    });
    let transactions = kept.into_inner();
    let check = format!(
        "SELECT count(*), count(DISTINCT i), count(DISTINCT rowid), bool_and(s = {ROWS}),
         (SELECT count(*) FROM (SELECT i // 100000 FROM t GROUP BY 1 HAVING count(*) = 36000)) FROM t"
    );
    let rows = (transactions * 36000).to_string();
    let expected = [
        rows.clone(),
        rows.clone(),
        rows,
        "true".to_string(),
        transactions.to_string(),
    ];
    assert_eq!(texts(&mut ClientContext::new(db.clone()), &check).unwrap(), expected);
    drop(db);
    for round in 0..2 {
        let db = open(&path).unwrap();
        let mut connection = ClientContext::new(db.clone());
        assert_eq!(texts(&mut connection, &check).unwrap(), expected, "opened {round}");
        connection.query("CHECKPOINT").unwrap();
    }
}

/// How a transaction ends without its rows: each leaves none of its blocks taken, and the file as it was.
#[test]
fn a_transaction_that_ends_without_its_rows_gives_back_its_blocks() {
    let folder = Folder::new("ends");
    let path = folder.0.join("rows.db");
    let db = open(&path).unwrap();
    START.iter().for_each(|statement| drop(Pair::of(&db).run(statement)));
    let expected = contents(&mut ClientContext::new(db.clone())).unwrap();
    let inserts = [
        "add(10000, 24500)",
        "add(24500, 39000)",
        "DELETE FROM t WHERE i = 12000",
    ];
    let refused = |result: Vec<String>, how: &str| {
        assert!(
            result.first().is_some_and(|value| value.starts_with("error")),
            "{how}: {result:?}"
        );
    };
    for end in [
        "conflict",
        "delete conflict",
        "closed",
        "closed beside a checkpoint",
        "interrupted",
    ] {
        // (each round ends with a checkpoint, which can make the file smaller)
        let before = taken(&db);
        let mut pair = Pair::of(&db);
        let mut others = Pair::of(&db);
        pair.run("BEGIN");
        for insert in inserts {
            let result = pair.run(insert);
            assert!(!result[0].starts_with("error"), "{end}: {result:?}");
            assert!(
                taken(&db) > before,
                "{end}: {} after {insert}, {before} before",
                taken(&db)
            );
        }
        match end {
            "conflict" => {
                others.run("ALTER TABLE t RENAME TO v");
                refused(pair.run("COMMIT"), end);
                others.run("ALTER TABLE v RENAME TO t");
            }
            "delete conflict" => {
                others.run("UPDATE t SET s = s WHERE i = 3");
                refused(pair.run("DELETE FROM t WHERE i = 3"), end);
                pair.run("COMMIT");
            }
            "closed beside a checkpoint" => {
                others.run("CHECKPOINT");
                drop(pair);
            }
            "interrupted" => {
                let handle = pair.0.interrupt_handle();
                let stopped = std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    handle.interrupt();
                });
                refused(pair.run("add(100000, 100000000)"), end);
                stopped.join().unwrap();
                assert!(
                    taken(&db) > before,
                    "{end}: a transaction that is over has its blocks until it ends"
                );
                pair.run("ROLLBACK");
            }
            _ => drop(pair),
        }
        let now = contents(&mut ClientContext::new(db.clone())).unwrap();
        assert_eq!(now, expected, "{end}");
        ClientContext::new(db.clone()).query("CHECKPOINT").unwrap();
        assert!(
            taken(&db) <= before + 4,
            "{end}: {} blocks, {before} before",
            taken(&db)
        );
    }
}

/// The disk is full at each block that the inserts and the commit write: what fails is refused as a whole, and the
/// database goes on once there is room.
#[test]
fn a_full_disk_refuses_the_transaction() {
    let folder = Folder::new("full");
    let start = folder.0.join("start.db");
    drop(
        START
            .iter()
            .map(|statement| Pair::of(&open(&start).unwrap()).run(statement))
            .collect::<Vec<_>>(),
    );
    let mut commits_refused = 0;
    for room in (0..).step_by(4) {
        let path = folder.0.join("full.db");
        std::fs::copy(&start, &path).unwrap();
        let _ = std::fs::remove_file(with_log(&path));
        std::fs::copy(with_log(&start), with_log(&path)).unwrap();
        let db = open(&path).unwrap();
        let expected = contents(&mut ClientContext::new(db.clone())).unwrap();
        let before = taken(&db);
        let mut pair = Pair::of(&db);
        pair.run("BEGIN");
        blocks(&db).leave_room(room);
        let steps = [
            "add(10000, 24500)",
            "DELETE FROM t WHERE i = 12000",
            "add(24500, 27000)",
            "COMMIT",
        ];
        let failed = steps
            .iter()
            .position(|step| pair.run(step).first().is_some_and(|v| v.starts_with("error")));
        blocks(&db).leave_room(usize::MAX);
        let Some(failed) = failed else {
            assert!(
                room > 20 && commits_refused > 3,
                "{room} blocks, {commits_refused} commits refused"
            );
            break;
        };
        commits_refused += usize::from(steps[failed] == "COMMIT");
        pair.run("ROLLBACK");
        assert_eq!(taken(&db), before, "room for {room}");
        assert_eq!(contents(&mut pair.1).unwrap(), expected, "room for {room}");
        assert_eq!(pair.run("add(10000, 19000)"), ["9000"], "room for {room}");
        pair.run("CHECKPOINT");
        let expected = contents(&mut pair.1).unwrap();
        drop((pair, db));
        let db = open(&path).unwrap();
        assert_eq!(
            contents(&mut ClientContext::new(db)).unwrap(),
            expected,
            "room for {room}"
        );
    }
}

/// The disk is full at each block of a commit that writes the rest of two tables: those that the first got are free
/// again too.
#[test]
fn a_full_disk_at_the_commit_of_two_tables() {
    let folder = Folder::new("two");
    let start = folder.0.join("start.db");
    drop(
        [
            "CREATE TABLE t(i BIGINT, s VARCHAR)",
            "CREATE TABLE w(i BIGINT, s VARCHAR)",
            "add(0, 100)",
            "CHECKPOINT",
        ]
        .iter()
        .map(|statement| Pair::of(&open(&start).unwrap()).run(statement))
        .collect::<Vec<_>>(),
    );
    let rows = |table: &str| format!("INSERT INTO {table} SELECT i, {ROWS} FROM range(10000, 24500) r(i)");
    let mut refused = 0;
    for room in 0.. {
        let path = folder.0.join("full.db");
        std::fs::copy(&start, &path).unwrap();
        let _ = std::fs::remove_file(with_log(&path));
        if with_log(&start).exists() {
            std::fs::copy(with_log(&start), with_log(&path)).unwrap();
        }
        let db = open(&path).unwrap();
        let mut pair = Pair::of(&db);
        let expected = contents(&mut pair.1).unwrap();
        let before = taken(&db);
        for statement in ["BEGIN", &rows("t"), &rows("w")] {
            assert!(!pair.run(statement).concat().starts_with("error"), "{statement}");
        }
        blocks(&db).leave_room(room);
        let failed = pair.run("COMMIT").concat().starts_with("error");
        blocks(&db).leave_room(usize::MAX);
        if !failed {
            break;
        }
        refused += 1;
        assert_eq!(taken(&db), before, "room for {room}");
        assert_eq!(contents(&mut pair.1).unwrap(), expected, "room for {room}");
        drop((pair, db));
        let db = open(&path).unwrap();
        assert_eq!(taken(&db), before, "room for {room}, opened again");
        assert_eq!(
            contents(&mut ClientContext::new(db)).unwrap(),
            expected,
            "room for {room}"
        );
    }
    // more than the blocks of one table's rest
    assert!(refused > 2, "{refused} commits refused");
}

/// A log that can't be written takes the database down, as after any commit; what was confirmed is there after it.
#[test]
fn a_commit_that_the_log_has_no_room_for() {
    let folder = Folder::new("log");
    for room in [0, 1, 50, 1000] {
        let path = folder.0.join(format!("log-{room}.db"));
        let db = open(&path).unwrap();
        START.iter().for_each(|statement| drop(Pair::of(&db).run(statement)));
        let expected = contents(&mut ClientContext::new(db.clone())).unwrap();
        let mut pair = Pair::of(&db);
        ["BEGIN", "add(10000, 19000)"]
            .iter()
            .for_each(|statement| drop(pair.run(statement)));
        db.leave_room_in_log(room, true);
        assert!(pair.run("COMMIT")[0].starts_with("error"), "room for {room}");
        drop((pair, db));
        for round in 0..2 {
            let db = open(&path).unwrap();
            let mut connection = ClientContext::new(db.clone());
            assert_eq!(
                contents(&mut connection).unwrap(),
                expected,
                "room for {room}, opened {round}"
            );
            connection.query("CHECKPOINT").unwrap();
        }
    }
}

/// Databases attached to one in memory, encrypted and not: the rows go to the blocks of their own database.
#[test]
fn attached_databases() {
    let folder = Folder::new("attached");
    let home = DatabaseInstance::new();
    let mut connection = ClientContext::new(home);
    let files = [
        ("plain", "BLOCK_SIZE 16384, ROW_GROUP_SIZE 2048"),
        ("secret", "BLOCK_SIZE 16384, ROW_GROUP_SIZE 2048, ENCRYPTION_KEY 'key'"),
    ];
    let attach = |connection: &mut ClientContext| {
        for (name, options) in files {
            let path = folder.0.join(format!("{name}.db")).display().to_string();
            connection
                .query(&format!("ATTACH '{path}' AS {name} ({options})"))
                .unwrap();
        }
    };
    attach(&mut connection);
    let size = |name: &str| std::fs::metadata(folder.0.join(format!("{name}.db"))).unwrap().len();
    for (name, _) in files {
        connection
            .query(&format!("CREATE TABLE {name}.t(i BIGINT, s VARCHAR)"))
            .unwrap();
        connection
            .query("CREATE OR REPLACE TABLE memory.t(i BIGINT, s VARCHAR)")
            .unwrap();
        for (round, end) in ["ROLLBACK", "COMMIT", "COMMIT"].iter().enumerate() {
            let before = size(name);
            connection.query("BEGIN").unwrap();
            for part in 0..2 {
                let first = (round * 2 + part) * 20_000;
                let insert = format!(
                    "INSERT INTO {name}.t SELECT i, {ROWS} FROM range({first}, {}) r(i)",
                    first + 20_000
                );
                connection.query(&insert).unwrap();
            }
            if round < 2 {
                assert!(size(name) > before + 300_000 || round == 1, "{name}: written ahead");
            }
            connection.query(end).unwrap();
        }
    }
    for round in 0..2 {
        for (name, _) in files {
            let sum = format!("SELECT count(*), count(DISTINCT i), min(i), bool_and(s = {ROWS}) FROM {name}.t");
            let expected = ["80000", "80000", "40000", "true"];
            assert_eq!(texts(&mut connection, &sum).unwrap(), expected, "{name}, round {round}");
            connection.query(&format!("CHECKPOINT {name}; DETACH {name}")).unwrap();
        }
        attach(&mut connection);
    }
}

/// What is known of the rows after the commit is what is known of them after the same inserts without a transaction, and
/// so is where they are, also once a checkpoint wrote the file.
#[test]
fn statistics_and_row_groups_are_those_of_inserts_without_a_transaction() {
    let folder = Folder::new("statistics");
    let mut found = Vec::new();
    for transaction in [false, true] {
        let path = folder.0.join(format!("{transaction}.db"));
        let db = open(&path).unwrap();
        let mut pair = Pair::of(&db);
        let mut results = Vec::new();
        pair.run("CREATE TABLE t(i BIGINT, s VARCHAR)");
        if transaction {
            pair.run("BEGIN");
        }
        pair.run("add(0, 20480)");
        pair.run("add(20480, 30720)");
        if transaction {
            pair.run("COMMIT");
        }
        for state in ["commit", "checkpoint", "opened"] {
            if state == "checkpoint" {
                pair.run("CHECKPOINT");
            }
            for sql in [
                "SELECT stats(i) FROM t LIMIT 1",
                "SELECT stats(s) FROM t LIMIT 1",
                "SELECT count(*), sum(i) FROM t WHERE i BETWEEN 9000 AND 9100",
                "SELECT approx_unique, min, max FROM (SUMMARIZE t)",
                "SELECT row_group_id, column_name, segment_type, count, compression, stats
                 FROM pragma_storage_info('t') ORDER BY ALL",
                "SELECT string_agg(i, ',') = (SELECT string_agg(i, ',') FROM range(30720) r(i)) FROM t",
                "EXPLAIN SELECT * FROM t WHERE i < 100",
            ] {
                results.push((format!("{state}: {sql}"), pair.run(sql)));
            }
        }
        let size = std::fs::metadata(&path).unwrap().len();
        found.push((results, size));
    }
    let (with, without) = (found.pop().unwrap(), found.pop().unwrap());
    for ((sql, a), (_, b)) in with.0.iter().zip(&without.0) {
        assert!(a == b, "{sql}: {a:?} instead of {b:?}");
    }
    assert!(
        with.1.abs_diff(without.1) <= 2 * BLOCK_SIZE as u64,
        "{} and {} bytes",
        with.1,
        without.1
    );
}

/// A table that an ALTER made anew has its large inserts written ahead as before, in a transaction and without one.
#[test]
fn inserts_after_an_alter() {
    let folder = Folder::new("altered");
    let db = open(&folder.0.join("rows.db")).unwrap();
    START.iter().for_each(|statement| drop(Pair::of(&db).run(statement)));
    let mut pair = Pair::of(&db);
    for (round, alter) in [
        "RENAME TO v",
        "ADD COLUMN d INTEGER",
        "DROP COLUMN d",
        "ALTER i SET NOT NULL",
    ]
    .iter()
    .enumerate()
    {
        let result = pair.run(&format!("ALTER TABLE t {alter}"));
        assert!(
            !result.iter().any(|value| value.starts_with("error")),
            "{alter}: {result:?}"
        );
        if round == 0 {
            pair.run("ALTER TABLE v RENAME TO t");
        }
        let first = 100_000 * (round + 1);
        let columns = if round == 1 { ", NULL" } else { "" };
        for transaction in [false, true] {
            let first = first + 50_000 * usize::from(transaction);
            if transaction {
                pair.run("BEGIN");
            }
            let before = taken(&db);
            let insert = format!(
                "INSERT INTO t SELECT i, {ROWS}{columns} FROM range({first}, {}) r(i)",
                first + 25_000
            );
            assert_eq!(pair.run(&insert), ["25000"], "{alter}");
            assert!(
                taken(&db) > before + 5,
                "{alter}: {} blocks, {before} before",
                taken(&db)
            );
            if transaction {
                pair.run("COMMIT");
            }
        }
    }
    let sum = "SELECT count(*), count(DISTINCT i) FROM t WHERE i >= 100000";
    assert_eq!(pair.run(sum), ["200000", "200000"]);
}

/// A statement that fails without ending the transaction takes its own rows along, and none of those before it, also
/// where these are in a block that is not full yet.
#[test]
fn a_failed_insert_that_the_transaction_survives() {
    let folder = Folder::new("survives");
    let path = folder.0.join("rows.db");
    let db = open(&path).unwrap();
    START.iter().for_each(|statement| drop(Pair::of(&db).run(statement)));
    let mut pair = Pair::of(&db);
    pair.run("SET default_transaction_invalidation_policy = 'SYNTACTIC_ERRORS_DO_NOT_INVALIDATE'");
    pair.run("BEGIN");
    assert_eq!(pair.run("add(10000, 24500)"), ["14500"]);
    let expected = contents(&mut pair.0).unwrap();
    // an error of the parser, but from the last row: a small insert leaves the open blocks as they are, a large one
    // writes to them
    for last in [40_100, 60_000] {
        let failed = pair.run(&format!(
            "INSERT INTO t SELECT i, coalesce(json_deserialize_sql(CASE WHEN i = {last} THEN 'no' || i END), md5(i::VARCHAR))
             FROM range(40000, {last} + 1) r(i)",
        ));
        assert!(failed[0].starts_with("error: Parser Error"), "{failed:?}");
        assert_eq!(contents(&mut pair.0).unwrap(), expected, "up to {last}");
    }
    assert_eq!(pair.run("add(24500, 27000)"), ["2500"]);
    let expected = contents(&mut pair.0).unwrap();
    let committed = pair.run("COMMIT");
    assert!(
        !committed.iter().any(|value| value.starts_with("error")),
        "{committed:?}"
    );
    drop((pair, db));
    for round in 0..2 {
        let db = open(&path).unwrap();
        let mut connection = ClientContext::new(db.clone());
        assert_eq!(contents(&mut connection).unwrap(), expected, "opened {round}");
        connection.query("CHECKPOINT").unwrap();
    }
}
