//! Blocks of the file that a checkpoint gave back, which a transaction that is still open, or a streamed result,
//! reads: a large insert, which writes to free blocks before its commit, takes others until nobody reads them. And
//! what was read of such a block is not taken for what the insert wrote there later.

use pintaildb_core::execution::result_stream::StreamItem;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

/// Of a table: more than two row groups.
const ROWS: u64 = 300_000;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("{name}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn open(&self) -> Arc<DatabaseInstance> {
        DatabaseInstance::open_file(&self.0.join("rows.db"), false).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut ClientContext, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn value(connection: &mut ClientContext, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The rows of a table of [`ROWS`] rows from `first` on, whose texts are hard to compress.
fn rows(first: u64) -> String {
    format!(
        "SELECT i, md5(i::VARCHAR) AS s FROM range({first}, {}) r(i)",
        first + ROWS
    )
}

/// How many rows of `table` are as [`rows`] made them, how many there are, and their first and last.
fn look(connection: &mut ClientContext, table: &str) -> String {
    let sql = format!(
        "SELECT count(*) FILTER (s = md5(i::VARCHAR)) || ' of ' || count(*) || ', ' || min(i) || ' to ' || max(i) \
         FROM {table}"
    );
    value(connection, &sql)
}

fn all_from(first: u64) -> String {
    format!("{ROWS} of {ROWS}, {first} to {}", first + ROWS - 1)
}

/// A file with table `t` that nothing was read of yet.
fn with_table(folder: &Folder) -> Arc<DatabaseInstance> {
    {
        let db = folder.open();
        run(
            &mut ClientContext::new(db.clone()),
            &format!("CREATE TABLE t AS {}", rows(0)),
        );
        run(&mut ClientContext::new(db), "CHECKPOINT");
    }
    folder.open()
}

/// Another connection takes the rows of `t` away, checkpoints, and adds as many to `n`, twice.
fn reuse(other: &mut ClientContext, away: &str) {
    run(other, away);
    run(other, "CHECKPOINT");
    run(other, "CREATE TABLE n (i BIGINT, s VARCHAR)");
    run(other, &format!("INSERT INTO n {}", rows(1_000_000)));
    assert_eq!(look(other, "n"), all_from(1_000_000), "{away}");
    run(other, "CHECKPOINT");
    run(other, "CREATE TABLE m (i BIGINT, s VARCHAR)");
    run(other, &format!("INSERT INTO m {}", rows(2_000_000)));
    assert_eq!(look(other, "m"), all_from(2_000_000), "{away}");
    assert_eq!(look(other, "n"), all_from(1_000_000), "{away}");
}

const AWAY: [&str; 3] = [
    "DROP TABLE t",
    "TRUNCATE t",
    "CREATE OR REPLACE TABLE t AS SELECT 1::BIGINT AS i, 'one' AS s",
];

#[test]
fn an_open_transaction_reads_its_rows_after_a_large_insert_of_another() {
    for away in AWAY {
        for ends in ["COMMIT", "ROLLBACK"] {
            let folder = Folder::new("reused-transaction");
            let db = with_table(&folder);
            let (mut reader, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
            run(&mut reader, "BEGIN");
            run(&mut reader, "SELECT 1");
            reuse(&mut other, away);
            assert_eq!(look(&mut reader, "t"), all_from(0), "{away}");
            run(&mut reader, ends);
            assert_eq!(look(&mut other, "n"), all_from(1_000_000), "{away}");
            drop((reader, other, db));
            let mut again = ClientContext::new(folder.open());
            assert_eq!(look(&mut again, "n"), all_from(1_000_000), "{away}, opened again");
            assert_eq!(look(&mut again, "m"), all_from(2_000_000), "{away}, opened again");
        }
    }
}

#[test]
fn rows_added_where_a_transaction_that_ended_had_read() {
    let folder = Folder::new("reused-cache");
    let db = with_table(&folder);
    let (mut reader, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
    run(&mut reader, "BEGIN");
    run(&mut reader, "SELECT 1");
    run(&mut other, "DROP TABLE t");
    run(&mut other, "CHECKPOINT");
    // the blocks are read into memory after the checkpoint
    assert_eq!(look(&mut reader, "t"), all_from(0));
    run(&mut reader, "COMMIT");
    run(&mut other, "CREATE TABLE n (i BIGINT, s VARCHAR)");
    run(&mut other, &format!("INSERT INTO n {}", rows(1_000_000)));
    assert_eq!(look(&mut other, "n"), all_from(1_000_000));
    // an update of the rows as they were read goes to the file
    run(&mut other, "UPDATE n SET i = i WHERE i % 1000 = 0");
    run(&mut other, "CHECKPOINT");
    drop((reader, other, db));
    assert_eq!(look(&mut ClientContext::new(folder.open()), "n"), all_from(1_000_000));
}

#[test]
fn a_streamed_result_keeps_its_rows_after_a_large_insert_of_another() {
    for away in AWAY {
        let folder = Folder::new("reused-stream");
        let db = with_table(&folder);
        let (paused, is_paused) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let streaming = scope.spawn({
                let db = db.clone();
                move || {
                    let (mut count, mut right) = (0, 0);
                    let sql = "SELECT s = md5(i::VARCHAR) FROM t";
                    let result = ClientContext::new(db).query_stream(sql, &mut |item| {
                        let StreamItem::Chunk(chunk) = item else { return Ok(()) };
                        if count == 0 {
                            paused.send(()).unwrap();
                            // (gone once a statement of the other fails)
                            let _ = released.recv();
                        }
                        count += chunk.len();
                        let is_right = |row: &usize| chunk.column(0).get_value(*row).try_to_string().unwrap() == "true";
                        right += (0..chunk.len()).filter(is_right).count();
                        Ok(())
                    });
                    result.map(|()| (count, right))
                }
            });
            is_paused.recv().expect("the stream starts");
            reuse(&mut ClientContext::new(db.clone()), away);
            drop(release);
            let read = streaming
                .join()
                .unwrap()
                .unwrap_or_else(|error| panic!("{away}: {error}"));
            assert_eq!(read, (ROWS as usize, ROWS as usize), "{away}");
        });
    }
}

/// Transactions that come and go don't keep blocks for good: once the one that read them ends, inserts take them.
#[test]
fn blocks_are_taken_again_once_nobody_reads_them() {
    let folder = Folder::new("reused-later");
    let db = with_table(&folder);
    let (mut reader, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
    let size = |connection: &mut ClientContext, what: &str| -> u64 {
        value(connection, &format!("SELECT {what} FROM pragma_database_size()"))
            .parse()
            .unwrap()
    };
    let blocks = size(&mut other, "total_blocks");
    run(&mut reader, "BEGIN");
    run(&mut reader, "SELECT 1");
    run(&mut other, "DROP TABLE t");
    run(&mut other, "CHECKPOINT");
    // one that starts after the checkpoint doesn't read them
    let mut later = ClientContext::new(db.clone());
    run(&mut later, "BEGIN");
    run(&mut later, "SELECT 1");
    assert_eq!(look(&mut reader, "t"), all_from(0));
    run(&mut reader, "COMMIT");
    let free = size(&mut other, "free_blocks");
    assert!(free * 10 > blocks * 8, "{free} of {blocks} blocks are free");
    run(&mut other, "CREATE TABLE n (i BIGINT, s VARCHAR)");
    run(&mut other, &format!("INSERT INTO n {}", rows(1_000_000)));
    let after = size(&mut other, "total_blocks");
    assert!(after * 10 < blocks * 13, "{after} blocks, where it had {blocks}");
    assert_eq!(look(&mut other, "n"), all_from(1_000_000));
    run(&mut later, "COMMIT");
}

/// A transaction that started before a checkpoint commits after it: what it leaves are the blocks of the checkpoint,
/// not those from before, which are free.
#[test]
fn a_commit_after_a_checkpoint_keeps_no_freed_blocks() {
    let changes = [
        "INSERT INTO t VALUES (300000, md5('5')); DELETE FROM t WHERE i = 300000",
        "UPDATE t SET i = i WHERE i = 5",
        "INSERT INTO t SELECT i, md5(i::VARCHAR) FROM range(300000, 300001) r(i); DELETE FROM t WHERE i = 300000",
        "ALTER TABLE t RENAME TO q; ALTER TABLE q RENAME TO t",
        "ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 3",
        "COMMENT ON TABLE t IS 'text'",
    ];
    for change in changes {
        let folder = Folder::new("reused-commit");
        let db = with_table(&folder);
        let (mut a, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        // the checkpoint writes all row groups again
        run(&mut other, "UPDATE t SET s = s || ''");
        run(&mut other, "CHECKPOINT");
        run(&mut other, "UPDATE t SET s = s || ''");
        run(&mut a, "BEGIN");
        run(&mut a, "SELECT 1");
        run(&mut other, "CHECKPOINT");
        for statement in change.split("; ") {
            run(&mut a, statement);
        }
        run(&mut a, "COMMIT");
        run(&mut other, "CREATE TABLE n (i BIGINT, s VARCHAR)");
        run(&mut other, &format!("INSERT INTO n {}", rows(1_000_000)));
        assert_eq!(look(&mut other, "t"), all_from(0), "{change}");
        assert_eq!(look(&mut other, "n"), all_from(1_000_000), "{change}");
        drop((a, other, db));
        let mut again = ClientContext::new(folder.open());
        assert_eq!(look(&mut again, "t"), all_from(0), "{change}, opened again");
        assert_eq!(look(&mut again, "n"), all_from(1_000_000), "{change}, opened again");
    }
}

/// Rows of the same shape as those of others, with other values, whose blocks look alike: read for another's, they
/// give no error.
fn numbers(first: u64) -> String {
    format!(
        "SELECT i, (hash(i + {first}) >> 1)::BIGINT AS v, (hash(i + {first} + 77) >> 1)::BIGINT AS w \
         FROM range({ROWS}) r(i)"
    )
}

/// How many rows `table` has and how many of them [`numbers`] of `first` did not make.
fn wrong(connection: &mut ClientContext, table: &str, first: u64) -> String {
    let sql = format!(
        "SELECT count(*) || ' rows, wrong: ' || count(*) FILTER (v <> (hash(i + {first}) >> 1)::BIGINT \
         OR w <> (hash(i + {first} + 77) >> 1)::BIGINT) FROM {table}"
    );
    value(connection, &sql)
}

/// What a transaction read of blocks that a checkpoint freed is not read as the rows written there later, nor saved as
/// them by what rewrites the table.
#[test]
fn no_values_of_freed_blocks_get_into_the_file() {
    let half = format!("{} rows, wrong: 0", ROWS / 2);
    let all = format!("{ROWS} rows, wrong: 0");
    let statements = [
        ("SELECT 1", "n", &all),
        ("CREATE TABLE c AS SELECT * FROM n", "c", &all),
        ("UPDATE n SET v = v WHERE i % 10 = 0; CHECKPOINT", "n", &all),
        ("UPDATE n SET i = i; CHECKPOINT", "n", &all),
        ("DELETE FROM n WHERE i % 2 = 0; CHECKPOINT", "n", &half),
        ("ALTER TABLE n ADD COLUMN z INTEGER; CHECKPOINT", "n", &all),
    ];
    // all of them, for the failure to say which are wrong
    let mut found = Vec::new();
    for (sql, table, expected) in statements {
        let folder = Folder::new("reused-values");
        {
            let mut connection = ClientContext::new(folder.open());
            run(&mut connection, &format!("CREATE TABLE t AS {}", numbers(0)));
            run(&mut connection, "CHECKPOINT");
        }
        let db = folder.open();
        let (mut reader, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        run(&mut reader, "BEGIN");
        run(&mut reader, "SELECT 1");
        run(&mut other, "DROP TABLE t");
        run(&mut other, "CHECKPOINT");
        assert_eq!(wrong(&mut reader, "t", 0), all);
        run(&mut reader, "COMMIT");
        run(&mut other, "CREATE TABLE n (i BIGINT, v BIGINT, w BIGINT)");
        run(&mut other, &format!("INSERT INTO n {}", numbers(5_000_000)));
        let mut note = |when: &str, rows: String, expected: &str| {
            if rows != expected {
                found.push(format!("{sql}, {when}: {rows}"));
            }
        };
        note("inserted", wrong(&mut other, "n", 5_000_000), &all);
        for statement in sql.split("; ") {
            run(&mut other, statement);
        }
        drop((reader, other, db));
        let mut again = ClientContext::new(folder.open());
        note("opened again", wrong(&mut again, table, 5_000_000), expected);
    }
    assert!(found.is_empty(), "\n{}", found.join("\n"));
}

/// The other statements whose checkpoint frees blocks.
#[test]
fn every_way_that_blocks_get_free_leaves_them_to_the_transaction() {
    for away in [
        "UPDATE t SET i = i + 1, s = s || 'x'",
        "DELETE FROM t WHERE i >= 10",
        "DELETE FROM t",
        "DELETE FROM t WHERE i % 2 = 0; VACUUM t",
        "ALTER TABLE t DROP COLUMN s",
        "ALTER TABLE t ALTER i TYPE VARCHAR",
    ] {
        let folder = Folder::new("reused-ways");
        let db = with_table(&folder);
        let (mut reader, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        run(&mut reader, "BEGIN");
        run(&mut reader, "SELECT 1");
        for statement in away.split("; ") {
            run(&mut other, statement);
        }
        // an update that the transaction doesn't see keeps the checkpoint away
        let _ = other.query("CHECKPOINT");
        let _ = other.query("CHECKPOINT");
        run(&mut other, "CREATE TABLE n (i BIGINT, s VARCHAR)");
        run(&mut other, &format!("INSERT INTO n {}", rows(1_000_000)));
        assert_eq!(look(&mut reader, "t"), all_from(0), "{away}");
        assert_eq!(look(&mut other, "n"), all_from(1_000_000), "{away}");
        run(&mut reader, "COMMIT");
        assert_eq!(look(&mut other, "n"), all_from(1_000_000), "{away}");
    }
}

/// However a transaction ends, the blocks it read are taken again: the file doesn't grow with each.
#[test]
fn blocks_come_back_however_the_reader_ends() {
    let folder = Folder::new("reused-ends");
    let db = with_table(&folder);
    let mut other = ClientContext::new(db.clone());
    let total = |connection: &mut ClientContext| -> u64 {
        value(connection, "SELECT total_blocks FROM pragma_database_size()")
            .parse()
            .unwrap()
    };
    let before = total(&mut other);
    let mut sizes = Vec::new();
    for round in 0..12 {
        let mut reader = ClientContext::new(db.clone());
        run(&mut reader, "BEGIN");
        run(&mut reader, "SELECT 1");
        run(&mut other, "DROP TABLE t");
        run(&mut other, "CHECKPOINT");
        assert_eq!(look(&mut reader, "t"), all_from(0));
        match round % 4 {
            0 => run(&mut reader, "COMMIT"),
            1 => run(&mut reader, "ROLLBACK"),
            // its connection is gone
            2 => drop(reader),
            _ => {
                assert!(reader.query("SELECT error('stop')").is_err());
                drop(reader);
            }
        }
        run(&mut other, "CREATE TABLE t (i BIGINT, s VARCHAR)");
        run(&mut other, &format!("INSERT INTO t {}", rows(0)));
        assert_eq!(look(&mut other, "t"), all_from(0));
        sizes.push(total(&mut other));
    }
    assert!(
        sizes.iter().all(|size| *size < before * 5 / 2),
        "{before} blocks, then {sizes:?}"
    );
}

/// The blocks of the file that the segments of `table` are in, as the connection sees it.
fn blocks_of(connection: &mut ClientContext, table: &str) -> BTreeSet<i64> {
    let sql = format!(
        "SELECT coalesce(string_agg(DISTINCT block_id::VARCHAR, ' '), '') FROM pragma_storage_info('{table}') \
         WHERE block_id >= 0"
    );
    let ids = value(connection, &sql);
    ids.split_whitespace().map(|id| id.parse().unwrap()).collect()
}

/// A transaction that started before a checkpoint and commits after it leaves the table in no block that the checkpoint
/// freed: those are written over once the transaction is gone. `cause` makes the checkpoint write row groups to others.
fn commits_leave_freed_blocks(cause: &str) {
    let changes = [
        ("DELETE FROM t WHERE i = 299000", "t"),
        ("UPDATE t SET s = 'u' WHERE i = 299000", "t"),
        ("INSERT INTO t (i, s) VALUES (-1, 'new')", "t"),
        ("ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 3", "t"),
        ("ALTER TABLE t RENAME TO q", "q"),
        ("ALTER TABLE t ALTER s SET DEFAULT 'none'", "t"),
        ("ALTER TABLE t ALTER i TYPE VARCHAR", "t"),
        ("COMMENT ON TABLE t IS 'text'", "t"),
        ("COMMENT ON TABLE t IS 'text'; DELETE FROM t WHERE i = 299000", "t"),
        (
            "DELETE FROM t WHERE i = 299000; ALTER TABLE t ADD COLUMN c INTEGER",
            "t",
        ),
        (
            "UPDATE t SET s = 'u' WHERE i = 299000; COMMENT ON TABLE t IS 'text'",
            "t",
        ),
        (
            "INSERT INTO t VALUES (-1, 'new'); ALTER TABLE t RENAME TO q; DELETE FROM q WHERE i = 299000",
            "q",
        ),
        (
            "ALTER TABLE t ALTER s SET DEFAULT 'none'; DELETE FROM t WHERE i = 299000; ALTER TABLE t DROP COLUMN s",
            "t",
        ),
    ];
    let mut found = Vec::new();
    for (change, name) in changes {
        let folder = Folder::new("reused-table");
        let db = with_table(&folder);
        let (mut one, mut two) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        // a checkpoint after the commit would put the table elsewhere again
        run(&mut two, "SET wal_autocheckpoint = '1TB'");
        run(&mut two, cause);
        let before = blocks_of(&mut two, "t");
        run(&mut one, "BEGIN");
        run(&mut one, "SELECT 1");
        run(&mut two, "CHECKPOINT");
        let after = blocks_of(&mut two, "t");
        let freed: BTreeSet<i64> = before.difference(&after).copied().collect();
        assert!(
            !freed.is_empty() && !after.is_empty(),
            "{cause}: the checkpoint moved nothing"
        );
        for statement in change.split("; ") {
            run(&mut one, statement);
        }
        let all = format!("SELECT count(*) || ' rows, ' || sum(hash(t)::HUGEINT) FROM {name} t");
        let expected = value(&mut one, &all);
        run(&mut one, "COMMIT");
        drop(one);
        // more than there are free blocks
        run(&mut two, "CREATE TABLE n (i BIGINT, s VARCHAR)");
        run(
            &mut two,
            "INSERT INTO n SELECT i, md5(i::VARCHAR) FROM range(1000000, 1700000) r(i)",
        );
        // all free blocks are taken now: one that the table is in as well was free
        let free = value(&mut two, "SELECT free_blocks FROM pragma_database_size()");
        let both: Vec<i64> = blocks_of(&mut two, name)
            .intersection(&blocks_of(&mut two, "n"))
            .copied()
            .collect();
        if free != "0" || !both.is_empty() {
            found.push(format!("{cause} | {change}: {free} free, in both tables {both:?}"));
        }
        let mut note = |when: &str, connection: &mut ClientContext| {
            let got = match connection.query(&all) {
                Ok(result) => result.value(0, 0).try_to_string().unwrap(),
                Err(error) => error.to_string(),
            };
            if got != expected {
                found.push(format!("{cause} | {change}, {when}: {got} not {expected}"));
            }
        };
        note("after an insert", &mut two);
        drop((two, db));
        let mut again = ClientContext::new(folder.open());
        note("opened again", &mut again);
        run(&mut again, "CHECKPOINT");
        drop(again);
        note("after a checkpoint", &mut ClientContext::new(folder.open()));
    }
    assert!(found.is_empty(), "{} are wrong:\n{}", found.len(), found.join("\n"));
}

#[test]
fn a_table_committed_after_an_update_and_a_checkpoint_is_in_no_freed_block() {
    commits_leave_freed_blocks("UPDATE t SET s = s || ''");
}

#[test]
fn a_table_committed_after_a_delete_and_a_checkpoint_is_in_no_freed_block() {
    commits_leave_freed_blocks("DELETE FROM t WHERE i < 130000");
}

/// A table made in a transaction writes a large insert to blocks of its own once it is committed, whether or not
/// another connection asked for a checkpoint meanwhile and other transactions still read what that freed.
#[test]
fn a_table_made_in_a_transaction_is_in_no_free_block() {
    for reader in [false, true] {
        let folder = Folder::new("reused-made");
        let db = with_table(&folder);
        let (mut one, mut two) = (ClientContext::new(db.clone()), ClientContext::new(db.clone()));
        let mut three = ClientContext::new(db.clone());
        run(&mut two, "SET wal_autocheckpoint = '1TB'");
        run(&mut two, "UPDATE t SET s = s || ''");
        if reader {
            run(&mut three, "BEGIN");
            run(&mut three, "SELECT 1");
        }
        run(&mut one, "BEGIN");
        run(&mut one, "SELECT 1");
        run(&mut two, "CHECKPOINT");
        run(&mut one, "CREATE TABLE m (i BIGINT, s VARCHAR)");
        run(&mut one, "INSERT INTO m VALUES (299999, md5('299999'))");
        // refused, as the transaction has written
        assert!(two.query("CHECKPOINT").is_err());
        run(&mut one, "COMMIT");
        run(
            &mut one,
            "INSERT INTO m SELECT i, md5(i::VARCHAR) FROM range(299999) r(i)",
        );
        run(&mut two, "CREATE TABLE n (i BIGINT, s VARCHAR)");
        run(
            &mut two,
            "INSERT INTO n SELECT i, md5(i::VARCHAR) FROM range(1000000, 1700000) r(i)",
        );
        let blocks: Vec<BTreeSet<i64>> = ["t", "m", "n"].iter().map(|table| blocks_of(&mut two, table)).collect();
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            assert!(blocks[a].is_disjoint(&blocks[b]), "reader {reader}: {blocks:?}");
        }
        assert!(!blocks[1].is_empty(), "the insert wrote ahead");
        assert_eq!(value(&mut two, "SELECT free_blocks FROM pragma_database_size()"), "0");
        if reader {
            assert_eq!(look(&mut three, "t"), all_from(0));
        }
        assert_eq!(look(&mut two, "m"), all_from(0));
        drop((one, two, three, db));
        let mut again = ClientContext::new(folder.open());
        assert_eq!(look(&mut again, "m"), all_from(0));
        assert_eq!(look(&mut again, "t"), all_from(0));
    }
}

/// Statements of others that are refused or fail put the rows back as they were: a transaction that is open finds its
/// rows by their ids, and after its commit the table is in no block that a checkpoint freed.
#[test]
fn a_transaction_commits_after_statements_that_were_undone() {
    let changes = [
        "DELETE FROM t WHERE i = 5; INSERT INTO t VALUES (-1, 'new')",
        "UPDATE t SET s = 'mine' WHERE i = 5; INSERT INTO t VALUES (-1, 'new'); DELETE FROM t WHERE i = 299999",
        "",
    ];
    let mut found = Vec::new();
    for in_file in [true, false] {
        for change in changes {
            for alter in ["", "ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 3"] {
                if change.is_empty() && alter.is_empty() {
                    continue;
                }
                let what = format!("{change} | {alter} | in file {in_file}");
                let folder = Folder::new("reused-undone");
                let db = if in_file {
                    with_table(&folder)
                } else {
                    let mut connection = ClientContext::new(folder.open());
                    run(&mut connection, "PRAGMA disable_checkpoint_on_shutdown");
                    run(&mut connection, "SET wal_autocheckpoint = '1TB'");
                    run(&mut connection, "CREATE TABLE t (i BIGINT, s VARCHAR)");
                    run(&mut connection, &format!("INSERT INTO t {}", rows(0)));
                    drop(connection);
                    folder.open()
                };
                let [mut one, mut two, mut three] = [(); 3].map(|()| ClientContext::new(db.clone()));
                run(&mut two, "SET wal_autocheckpoint = '1TB'");
                run(&mut two, "CREATE TABLE u (i BIGINT)");
                run(&mut two, "UPDATE t SET s = s || '' WHERE i < 200000");
                run(&mut one, "BEGIN");
                run(&mut one, "SELECT 1");
                for statement in change.split("; ").filter(|sql| !sql.is_empty()) {
                    run(&mut one, statement);
                }
                run(&mut three, "BEGIN");
                run(&mut three, "ALTER TABLE u ADD COLUMN c INTEGER");
                for refused in [
                    "ALTER TABLE u ADD COLUMN d INTEGER",
                    "CREATE INDEX k ON u (i)",
                    "INSERT INTO t SELECT i, (CASE WHEN i = 9000 THEN error('no') ELSE 'x' END) FROM range(10000) r(i)",
                ] {
                    assert!(two.query(refused).is_err(), "{what}: {refused}");
                }
                run(&mut three, "ROLLBACK");
                // with an UPDATE that isn't committed there is none
                let checkpoint = two.query("CHECKPOINT").is_ok();
                assert_eq!(checkpoint, !change.contains("UPDATE"), "{what}");
                if !alter.is_empty() {
                    run(&mut one, alter);
                }
                let all = "SELECT count(*) || ' rows, ' || sum(hash(t)::HUGEINT) FROM t";
                let expected = value(&mut one, all);
                if let Err(error) = one.query("COMMIT") {
                    found.push(format!("{what}: {error}"));
                    continue;
                }
                drop((one, three));
                let ids = value(&mut two, "SELECT count(*) - count(DISTINCT rowid) FROM t");
                run(&mut two, "CREATE TABLE n (i BIGINT, s VARCHAR)");
                run(
                    &mut two,
                    "INSERT INTO n SELECT i, md5(i::VARCHAR) FROM range(1000000, 1700000) r(i)",
                );
                let free = value(&mut two, "SELECT free_blocks FROM pragma_database_size()");
                let shared = !blocks_of(&mut two, "t").is_disjoint(&blocks_of(&mut two, "n"));
                if ids != "0" || free != "0" || shared {
                    found.push(format!("{what}: {ids} ids twice, {free} free, blocks shared {shared}"));
                }
                let now = value(&mut two, all);
                drop((two, db));
                let again = value(&mut ClientContext::new(folder.open()), all);
                if now != expected || again != expected {
                    found.push(format!("{what}: {now}, opened again {again}, not {expected}"));
                }
            }
        }
    }
    assert!(found.is_empty(), "{} are wrong:\n{}", found.len(), found.join("\n"));
}
