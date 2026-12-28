//! Statements that write while other connections run CHECKPOINT, with and without a streamed result open: the database
//! ends as it would with one statement after the other, and so it does once its file is opened again.

use pintaildb_common::ErrorKind;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::DataChunk;
use pintaildb_core::execution::result_stream::StreamItem;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

const SETTINGS: &str = "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown";

/// How long each commit waits before its entry in the log, so that a checkpoint that can come between does.
const PAUSE: u64 = 30;

/// More than a row group.
const ROWS: usize = 150_000;

/// More than five row groups, which an append writes to blocks before its commit, with a block left open.
const MANY_ROWS: usize = 700_000;

fn file(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("checkpoint_beside_{name}.db"));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("db.wal"));
    path
}

fn texts(db: &Arc<DatabaseInstance>, sql: &str) -> Vec<String> {
    let mut connection = ClientContext::new(db.clone());
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.types.len())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

/// One that starts with `!` has to fail, and `append NAME` adds rows to that table as an Appender does.
fn run_all(db: &Arc<DatabaseInstance>, statements: &[String]) {
    let mut connection = ClientContext::new(db.clone());
    for sql in statements {
        if let Some(table) = sql.strip_prefix("append ") {
            let columns = vec![("i".to_string(), LogicalType::INTEGER)];
            connection.append(None, table, columns, appended()).unwrap();
        } else if let Some(sql) = sql.strip_prefix('!') {
            assert!(connection.query(sql).is_err(), "{sql} does not fail");
        } else {
            connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    }
}

fn appended() -> Vec<DataChunk> {
    let rows: Vec<i32> = (0..ROWS as i32).collect();
    rows.chunks(2048)
        .map(|rows| {
            let mut chunk = DataChunk::new(&[LogicalType::INTEGER]);
            rows.iter()
                .for_each(|row| chunk.append_row(&[Value::integer(*row)]).unwrap());
            chunk
        })
        .collect()
}

/// Runs each of `writers` on a connection of its own while two others run CHECKPOINT over and over, and compares what
/// `checks` give with what they give where the writers ran one after the other.
fn check(name: &str, settings: &str, setup: &str, writers: &[Vec<String>], checks: &[&str], stream: bool) {
    let serial = DatabaseInstance::new();
    run_all(&serial, &[setup.to_string()]);
    writers.iter().for_each(|writer| run_all(&serial, writer));
    let expected: Vec<_> = checks.iter().map(|sql| texts(&serial, sql)).collect();

    let path = file(name);
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    let streamed = "CREATE TABLE streamed AS SELECT range AS i FROM range(300000)";
    run_all(&db, &[settings.to_string(), setup.to_string(), streamed.to_string()]);
    db.pause_before_log(PAUSE);
    let (done, checkpoints) = (AtomicBool::new(false), AtomicUsize::new(0));
    let (started, has_started) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        if stream {
            let db = db.clone();
            scope.spawn(move || {
                let mut rows = 0;
                let result = ClientContext::new(db).query_stream("SELECT i FROM streamed", &mut |item| {
                    let StreamItem::Chunk(chunk) = item else { return Ok(()) };
                    if rows == 0 {
                        started.send(()).unwrap();
                        // (gone once the writers are done)
                        let _ = released.recv();
                    }
                    rows += chunk.len();
                    Ok(())
                });
                result.unwrap();
                assert_eq!(rows, 300_000);
            });
            has_started.recv().expect("the stream starts");
        }
        for _ in 0..2 {
            scope.spawn(|| {
                let mut connection = ClientContext::new(db.clone());
                while !done.load(Ordering::SeqCst) {
                    match connection.query("CHECKPOINT") {
                        Ok(_) => {
                            checkpoints.fetch_add(1, Ordering::SeqCst);
                        }
                        // others have changes not committed yet, or the stream doesn't see those that are
                        Err(error) if error.kind == ErrorKind::Transaction => std::thread::yield_now(),
                        Err(error) => panic!("CHECKPOINT: {error}"),
                    }
                }
            });
        }
        let running: Vec<_> = writers
            .iter()
            .map(|writer| scope.spawn(|| run_all(&db, writer)))
            .collect();
        let results: Vec<_> = running.into_iter().map(|writer| writer.join()).collect();
        done.store(true, Ordering::SeqCst);
        drop(release);
        assert!(results.iter().all(Result::is_ok), "{name}: a writer failed");
    });
    assert!(checkpoints.into_inner() > 0, "{name}: no checkpoint ran");
    let compare = |db: &Arc<DatabaseInstance>, when: &str| {
        for (sql, expected) in checks.iter().zip(&expected) {
            assert_eq!(&texts(db, sql), expected, "{name}, {when}: {sql}");
        }
    };
    compare(&db, "still open");
    drop(db);
    // twice: the first writes what the log held to the file
    for when in ["opened again", "opened once more"] {
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        compare(&db, when);
        run_all(&db, &["CHECKPOINT".to_string()]);
    }
}

fn check_both(name: &str, setup: &str, writers: &[Vec<String>], checks: &[&str]) {
    for (kind, stream) in [("alone", false), ("with_stream", true)] {
        check(&format!("{name}_{kind}"), SETTINGS, setup, writers, checks, stream);
    }
}

/// `count` writers that each run `statements`, with `{w}` as the number of the writer.
fn writers(count: usize, statements: &[&str]) -> Vec<Vec<String>> {
    let rows = ROWS.to_string();
    (0..count)
        .map(|writer| {
            statements
                .iter()
                .map(|sql| sql.replace("{w}", &writer.to_string()).replace("{rows}", &rows))
                .collect()
        })
        .collect()
}

/// Longer than anything here takes: what is not done by then waits for ever.
const LIMIT: Duration = Duration::from_secs(120);

const SUMS: &str = "SELECT count(*), sum(i), min(i), max(i) FROM t";

#[test]
fn inserts_into_one_table() {
    let insert = "INSERT INTO t SELECT * FROM range({w} * {rows}, ({w} + 1) * {rows})";
    check_both(
        "inserts",
        "CREATE TABLE t(i INTEGER)",
        &writers(4, &[insert; 4]),
        &[SUMS],
    );
}

#[test]
fn transactions_that_insert() {
    let insert = "BEGIN; INSERT INTO t SELECT * FROM range({w} * {rows}, ({w} + 1) * {rows}); COMMIT";
    check_both(
        "transactions",
        "CREATE TABLE t(i INTEGER)",
        &writers(4, &[insert; 4]),
        &[SUMS],
    );
}

#[test]
fn inserts_and_deletes_in_one_table() {
    let mut all = writers(3, &["INSERT INTO t SELECT 2 * range FROM range({rows})"; 4]);
    // of rows that nobody adds
    all.extend((0..4).map(|part| vec![format!("DELETE FROM t WHERE i % 2 = 1 AND i % 8 = {}", 2 * part + 1)]));
    let setup = "CREATE TABLE t AS SELECT range AS i FROM range(300000)";
    check_both("deletes", setup, &all, &[SUMS]);
}

#[test]
fn every_kind_of_change_to_tables_of_their_own() {
    let statements = [
        "CREATE TABLE a{w} AS SELECT range AS i, 'text ' || range AS s FROM range({rows})",
        "INSERT INTO a{w} SELECT range, 'more' FROM range({rows})",
        "UPDATE a{w} SET i = i + 1 WHERE i % 3 = 0",
        "DELETE FROM a{w} WHERE i % 5 = 0",
        "ALTER TABLE a{w} ADD COLUMN j INTEGER DEFAULT 7",
        "CREATE INDEX x{w} ON a{w}(i)",
        "INSERT INTO a{w} SELECT range, 'last', 8 FROM range({rows})",
        "DROP INDEX x{w}",
        "VACUUM",
        "CREATE TABLE gone{w} AS SELECT range AS i FROM range({rows})",
        "DROP TABLE gone{w}",
        "ALTER TABLE a{w} RENAME COLUMN s TO u",
    ];
    let checks = [0, 1, 2].map(|w| format!("SELECT count(*), sum(i), sum(j), min(u), max(u) FROM a{w}"));
    let checks: Vec<&str> = checks.iter().map(String::as_str).collect();
    check_both(
        "changes",
        "CREATE TABLE t(i INTEGER)",
        &writers(3, &statements),
        &checks,
    );
}

#[test]
fn other_ways_to_add_rows() {
    let csv = Path::new(env!("CARGO_TARGET_TMPDIR")).join("checkpoint_beside_writers.csv");
    let copy = format!("COPY (SELECT range AS i FROM range({ROWS})) TO '{}'", csv.display());
    run_all(&DatabaseInstance::new(), &[copy]);
    let from = format!("COPY c{{w}} FROM '{}'", csv.display());
    let statements = [
        "CREATE TABLE c{w}(i INTEGER)",
        from.as_str(),
        "append c{w}",
        "MERGE INTO c{w} USING (SELECT range AS i FROM range(2 * {rows})) n ON c{w}.i = n.i
         WHEN MATCHED THEN UPDATE SET i = -1 WHEN NOT MATCHED THEN INSERT VALUES (n.i)",
        "append c{w}",
    ];
    let checks = [0, 1].map(|w| format!("SELECT count(*), sum(i), min(i), max(i) FROM c{w}"));
    let checks: Vec<&str> = checks.iter().map(String::as_str).collect();
    check_both("ways", "CREATE TABLE t(i INTEGER)", &writers(2, &statements), &checks);
}

#[test]
fn rollbacks_and_statements_that_fail() {
    let statements = [
        "BEGIN; INSERT INTO t SELECT range FROM range({rows}); ROLLBACK",
        // after the first row groups are written
        "!INSERT INTO t SELECT range FROM range(2 * {rows})",
        "INSERT INTO t SELECT range FROM range({rows})",
        "!INSERT INTO t SELECT range FROM range(2 * {rows})",
        "BEGIN; INSERT INTO t SELECT range FROM range({rows}); COMMIT",
    ];
    let setup = format!("CREATE TABLE t(i INTEGER CHECK (i < {}))", ROWS * 2 - 10);
    check_both("failures", &setup, &writers(3, &statements), &[SUMS]);
}

/// The checkpoint of a commit that finds the log full runs on the thread of the writer, and one at the close too.
#[test]
fn automatic_checkpoints() {
    let statements = [
        "INSERT INTO t SELECT range FROM range({rows})",
        "INSERT INTO t SELECT range FROM range(5000)",
        "BEGIN; INSERT INTO t SELECT range FROM range({rows}); COMMIT",
    ];
    let writers = writers(4, &statements);
    for (kind, stream) in [("alone", false), ("with_stream", true)] {
        let settings = "SET checkpoint_threshold='1KB'";
        check(
            &format!("automatic_{kind}"),
            settings,
            "CREATE TABLE t(i INTEGER)",
            &writers,
            &[SUMS],
            stream,
        );
    }
}

/// With a database of its own that a transaction wrote to, and another that it read.
#[test]
fn transactions_over_two_databases() {
    let (one, two) = (file("two_one"), file("two_two"));
    let db = DatabaseInstance::new();
    let attach = format!("ATTACH '{}' AS one; ATTACH '{}' AS two", one.display(), two.display());
    let setup = "CREATE TABLE one.t(i INTEGER); CREATE TABLE two.t(i INTEGER)";
    run_all(&db, &[SETTINGS.to_string(), attach.clone(), setup.to_string()]);
    let (done, is_done) = mpsc::channel();
    for (read, written) in [("one", "two"), ("two", "one"), ("one", "two"), ("two", "one")] {
        let (db, done) = (db.clone(), done.clone());
        std::thread::spawn(move || {
            let transaction = format!(
                "BEGIN; SELECT count(*) FROM {read}.t; INSERT INTO {written}.t SELECT range FROM range({ROWS}); COMMIT"
            );
            for _ in 0..4 {
                run_all(&db, std::slice::from_ref(&transaction));
                let checkpoint = ClientContext::new(db.clone()).query(&format!("CHECKPOINT {read}"));
                assert!(checkpoint.is_ok() || checkpoint.is_err_and(|error| error.kind == ErrorKind::Transaction));
            }
            done.send(()).unwrap();
        });
    }
    for _ in 0..4 {
        is_done
            .recv_timeout(LIMIT)
            .expect("the transactions do not wait for each other");
    }
    // the last of the threads may still hold it for a moment
    run_all(&db, &["DETACH one; DETACH two".to_string()]);
    let db = DatabaseInstance::new();
    run_all(&db, &[attach]);
    for name in ["one", "two"] {
        let found = texts(&db, &format!("SELECT count(*) FROM {name}.t"));
        assert_eq!(found, [(8 * ROWS).to_string()], "{name}");
    }
}

/// A commit that fails while it writes the log lets go of the lock, and what others committed is there afterwards.
#[test]
fn a_commit_that_fails_in_the_log() {
    let path = file("crash");
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    let setup = "CREATE TABLE t AS SELECT range AS i FROM range(10)";
    run_all(&db, &[SETTINGS.to_string(), setup.to_string()]);
    let failing = format!("!INSERT INTO t SELECT range FROM range({ROWS})");
    let abort = "SET debug_checkpoint_abort='before_wal_flush'".to_string();
    run_all(&db, &[abort, failing]);
    let (done, is_done) = mpsc::channel();
    let other = db.clone();
    std::thread::spawn(move || {
        // it fails, as the database is invalidated, but it does not wait
        let _ = ClientContext::new(other).query("INSERT INTO t VALUES (1)");
        done.send(()).unwrap();
    });
    is_done.recv_timeout(LIMIT).expect("the lock is free");
    drop(db);
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    assert_eq!(texts(&db, "SELECT count(*), sum(i) FROM t"), ["10", "45"]);
}

/// How many rows `t` has, which had `start` at first, after checking that they are those and those of whole INSERTs.
fn whole_inserts(connection: &mut ClientContext, start: usize) -> usize {
    let result = connection.query("SELECT count(i), sum(i) FROM t WHERE i >= 0").unwrap();
    let number = |column| -> usize { result.value(column, 0).try_to_string().unwrap().parse().unwrap() };
    let (count, sum) = (number(0), number(1));
    assert!(count >= start && (count - start).is_multiple_of(ROWS), "{count} rows");
    let inserted = (count - start) / ROWS * (ROWS * (ROWS - 1) / 2);
    assert_eq!(sum, start * (start - 1) / 2 + inserted);
    count
}

/// A commit moves the rows it appended from memory to blocks, and a query can move rows of the file to memory: whoever
/// reads meanwhile finds all rows of an INSERT or none, in a transaction too.
#[test]
fn queries_beside_inserts_find_whole_inserts() {
    const START: usize = 1000;
    for round in 0..3 {
        let path = file("queries");
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        let setup = format!("CREATE TABLE t AS SELECT range::INTEGER AS i FROM range({START}); CHECKPOINT");
        run_all(&db, &[SETTINGS.to_string(), setup]);
        let (done, queries) = (AtomicBool::new(false), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            let running: Vec<_> = (0..5)
                .map(|reader| {
                    let (db, done, queries) = (&db, &done, &queries);
                    scope.spawn(move || {
                        let mut connection = ClientContext::new(db.clone());
                        let mut last = START;
                        while !done.load(Ordering::SeqCst) {
                            let in_transaction = reader >= 3;
                            if in_transaction {
                                connection.query("BEGIN").unwrap();
                            }
                            let found = whole_inserts(&mut connection, START);
                            if in_transaction {
                                assert_eq!(whole_inserts(&mut connection, START), found);
                                connection.query("COMMIT").unwrap();
                            }
                            queries.fetch_add(1, Ordering::SeqCst);
                            assert!(found >= last, "{found} rows after {last}");
                            last = found;
                        }
                    })
                })
                .collect();
            let insert = format!("INSERT INTO t SELECT range FROM range({ROWS})");
            run_all(&db, &vec![insert; 12]);
            done.store(true, Ordering::SeqCst);
            let results: Vec<_> = running.into_iter().map(|reader| reader.join()).collect();
            assert!(results.iter().all(Result::is_ok), "a query of round {round} failed");
        });
        assert!(queries.into_inner() > 0);
        assert_eq!(texts(&db, "SELECT count(*) FROM t"), [(START + 12 * ROWS).to_string()]);
    }
}

/// What is known of a column's values takes in those of an UPDATE when a query first needs it: the queries that run at
/// once then all have to find the new values, as has a transaction that begins just then. (The rounds with an ALTER
/// passed before phase 872 too.)
#[test]
fn queries_at_once_after_a_change() {
    const THREADS: usize = 6;
    let in_file = DatabaseInstance::open_file(&file("change"), false).unwrap();
    for (name, db, rounds) in [("in memory", DatabaseInstance::new(), 60), ("in a file", in_file, 20)] {
        let setup = "CREATE TABLE t AS SELECT range::INTEGER AS i, (range % 1000)::INTEGER AS v, \
                     'k' || (range % 1000) AS s FROM range(30000); CHECKPOINT";
        run_all(&db, &[SETTINGS.to_string(), setup.to_string()]);
        let barrier = std::sync::Barrier::new(THREADS);
        let warm = "SELECT count(*) FROM t WHERE v = 1 AND s = 'k1'";
        run_all(&db, &[warm.to_string()]);
        for round in 0..rounds {
            let (value, row) = (1000 + round, round % 1000);
            let change = match round % 6 {
                0 => format!("INSERT INTO t SELECT -1, {value}, 'z{value}' FROM range(30)"),
                1 => {
                    format!("BEGIN; UPDATE t SET v = {value}, s = 'z{value}' WHERE i >= 0 AND i % 1000 = {row}; COMMIT")
                }
                2 => format!(
                    "DELETE FROM t WHERE i = {row} + 2000; UPDATE t SET v = {value}, s = 'z{value}' WHERE i >= 0 AND \
                     i % 1000 = {row} + 1"
                ),
                3 => format!("UPDATE t SET v = {value}, s = 'z{value}' WHERE i >= 0 AND i % 1000 = {row}"),
                4 => format!(
                    "UPDATE t SET v = {value}, s = 'z{value}' WHERE i >= 0 AND i % 1000 = {row}; \
                     ALTER TABLE t ALTER v TYPE {}",
                    if round % 12 == 4 { "BIGINT" } else { "INTEGER" }
                ),
                _ => format!(
                    "ALTER TABLE t ADD COLUMN extra INTEGER DEFAULT 3; UPDATE t SET v = {value}, s = 'z{value}' \
                     WHERE i >= 0 AND i % 1000 = {row}; ALTER TABLE t DROP COLUMN extra"
                ),
            };
            run_all(&db, &[change]);
            let ask = |connection: &mut ClientContext| {
                let sql = [
                    format!("SELECT count(*) FROM t WHERE v = {value}"),
                    format!("SELECT count(*) FROM t WHERE s = 'z{value}'"),
                    "SELECT max(v) FROM t".to_string(),
                ];
                sql.map(|sql| {
                    let result = connection.query(&sql).unwrap();
                    result.value(0, 0).try_to_string().unwrap()
                })
            };
            let found: Vec<_> = std::thread::scope(|scope| {
                let running: Vec<_> = (0..THREADS)
                    .map(|thread| {
                        let (db, barrier, ask) = (&db, &barrier, &ask);
                        scope.spawn(move || {
                            let mut connection = ClientContext::new(db.clone());
                            barrier.wait();
                            if thread % 2 == 1 {
                                connection.query("BEGIN").unwrap();
                            }
                            ask(&mut connection)
                        })
                    })
                    .collect();
                running.into_iter().map(|thread| thread.join().unwrap()).collect()
            });
            let expected = ask(&mut ClientContext::new(db.clone()));
            // (what the rows say, whatever is known of them)
            let read = || {
                let sql = format!("SELECT count(*) FILTER (v + 0 = {value}) || ', max ' || max(v + 0) FROM t");
                texts(&db, &sql)
            };
            assert!(
                expected[2] == value.to_string() && expected[0] != "0" && expected[0] == expected[1],
                "{name}, round {round}: {expected:?} of {value} after {found:?}, the rows: {:?}",
                read()
            );
            for found in &found {
                assert_eq!(found, &expected, "{name}, round {round}");
            }
        }
    }
}

/// A query that is interrupted while it works out what is known of the rows an UPDATE changed leaves nothing behind
/// that hides them from the next. (This passed before phase 872 too.)
#[test]
fn interrupted_after_a_change() {
    let in_file = DatabaseInstance::open_file(&file("interrupted"), false).unwrap();
    for (name, db) in [("in memory", DatabaseInstance::new()), ("in a file", in_file)] {
        let setup = "CREATE TABLE t AS SELECT range::INTEGER AS i, (range % 1000)::INTEGER AS v FROM range(60000)";
        run_all(
            &db,
            &[SETTINGS.to_string(), setup.to_string(), "CHECKPOINT".to_string()],
        );
        run_all(&db, &["SELECT count(*) FROM t WHERE v = 1".to_string()]);
        let mut interrupted = 0;
        for round in 0..80_u64 {
            let value = 1000 + round;
            run_all(&db, &[format!("UPDATE t SET v = {value} WHERE i % 3 = {}", round % 3)]);
            let sql = format!("SELECT count(*) FROM t WHERE v = {value}");
            let mut connection = ClientContext::new(db.clone());
            let handle = connection.interrupt_handle();
            let done = AtomicBool::new(false);
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    // at another moment of the query each time, and again in case that was before it started
                    std::thread::sleep(Duration::from_micros(round * 100));
                    while !done.load(Ordering::SeqCst) {
                        handle.interrupt();
                        std::thread::sleep(Duration::from_micros(100));
                    }
                });
                let result = connection.query(&sql);
                done.store(true, Ordering::SeqCst);
                result
            });
            match result {
                Ok(result) => assert_eq!(result.value(0, 0).try_to_string().unwrap(), "20000"),
                Err(error) => {
                    assert_eq!(error.kind, ErrorKind::Interrupt, "{error}");
                    interrupted += 1;
                }
            }
            assert_eq!(texts(&db, &sql), ["20000"], "{name}, round {round}");
        }
        assert!(interrupted > 0, "{name}: no query was interrupted");
    }
}

/// One CHECKPOINT that waits while a commit still has to write its log, and the file opened again with no other
/// checkpoint after it: the rows of an append left a block open, whose
/// place in the file is not known before the log is written.
#[test]
fn one_checkpoint_between_a_change_and_its_log() {
    let insert = "INSERT INTO t SELECT * FROM range({rows}, 2 * {rows})";
    let changes = [
        ("insert", insert.to_string()),
        (
            "transaction",
            format!("BEGIN; {insert}; DELETE FROM t WHERE i % 5 = 0; COMMIT"),
        ),
        (
            "new_table",
            "CREATE TABLE u AS SELECT * FROM range({rows}) r(i)".to_string(),
        ),
        (
            "merge",
            "MERGE INTO t USING (FROM range({rows}, 2 * {rows}) r(i)) r USING (i) WHEN NOT MATCHED THEN INSERT"
                .to_string(),
        ),
    ];
    for (name, change) in changes {
        for round in 0..2 {
            let path = file(&format!("one_{name}_{round}"));
            let db = DatabaseInstance::open_file(&path, false).unwrap();
            let setup = "CREATE TABLE t(i BIGINT); INSERT INTO t SELECT * FROM range({rows}); CHECKPOINT";
            let rows = MANY_ROWS.to_string();
            run_all(&db, &[SETTINGS.to_string(), setup.replace("{rows}", &rows)]);
            db.pause_before_log(400);
            std::thread::scope(|scope| {
                let change = scope.spawn(|| run_all(&db, &[change.replace("{rows}", &rows)]));
                // the change holds the lock by now, or is in the pause before its log
                std::thread::sleep(Duration::from_millis(30));
                let mut connection = ClientContext::new(db.clone());
                while let Err(error) = connection.query("CHECKPOINT") {
                    assert_eq!(error.kind, ErrorKind::Transaction, "{name}: {error}");
                    std::thread::sleep(Duration::from_millis(1));
                }
                change.join().unwrap();
            });
            let mut checks = vec![SUMS];
            if name == "new_table" {
                checks.push("SELECT count(*), sum(i), min(i), max(i) FROM u");
            }
            let expected: Vec<_> = checks.iter().map(|sql| texts(&db, sql)).collect();
            drop(db);
            let db = DatabaseInstance::open_file(&path, false).unwrap();
            for (sql, expected) in checks.iter().zip(&expected) {
                assert_eq!(&texts(&db, sql), expected, "{name}, round {round}, opened again: {sql}");
            }
        }
    }
}
