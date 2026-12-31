//! What other connections can do while a SELECT of one streams its result and its reader waits: everything, at once,
//! and the stream still gives the rows there were when it started.

use pintaildb_common::value::Value;
use pintaildb_core::execution::result_stream::StreamItem;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

/// Longer than any statement here takes: what is not done by then waits for the stream.
const LIMIT: Duration = Duration::from_secs(60);

const SETUP: &str = "CREATE TABLE t AS SELECT range AS i FROM range(200000);
                     CREATE TABLE d AS SELECT range AS i FROM range(100)";

fn value(db: &Arc<DatabaseInstance>, sql: &str) -> String {
    let result = ClientContext::new(db.clone()).query(sql).unwrap();
    result.value(0, 0).try_to_string().unwrap()
}

/// Streams `sql`, whose first column is numbers, and stops reading at its first rows until each of `others` has run,
/// on a connection of its own. Gives how many rows the stream had, and their sum.
fn beside(db: &Arc<DatabaseInstance>, sql: &'static str, others: &[&'static str]) -> (usize, i128) {
    let (paused, is_paused) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let streaming = std::thread::spawn({
        let db = db.clone();
        move || {
            let (mut first, mut rows, mut sum) = (true, 0, 0);
            let result = ClientContext::new(db).query_stream(sql, &mut |item| {
                let StreamItem::Chunk(chunk) = item else { return Ok(()) };
                rows += chunk.len();
                for row in 0..chunk.len() {
                    let number: Value = chunk.column(0).get_value(row);
                    sum += number.try_to_string().unwrap().parse::<i128>().unwrap();
                }
                if std::mem::take(&mut first) {
                    paused.send(()).unwrap();
                    // (gone once a statement below fails)
                    let _ = released.recv();
                }
                Ok(())
            });
            result.map(|()| (rows, sum))
        }
    });
    is_paused.recv_timeout(LIMIT).expect("the stream starts");
    for &other in others {
        let (done, is_done) = mpsc::channel();
        let db = db.clone();
        std::thread::spawn(move || done.send(ClientContext::new(db).query(other).map(|_| ())));
        match is_done.recv_timeout(LIMIT) {
            Ok(result) => result.unwrap_or_else(|error| panic!("{other}: {error}")),
            Err(_) => panic!("{other} waits for the stream"),
        }
    }
    drop(release);
    streaming.join().unwrap().unwrap()
}

#[test]
fn statements_run_beside_an_open_stream() {
    for sql in [
        "INSERT INTO d VALUES (1)",
        "INSERT INTO t VALUES (1)",
        "UPDATE t SET i = i + 1",
        "DELETE FROM t",
        "DROP TABLE t",
        "ALTER TABLE t ADD COLUMN j INTEGER",
        "CREATE TABLE n AS SELECT 1 AS a",
        "PRAGMA table_info('t')",
        "EXPLAIN SELECT 1",
        "BEGIN; INSERT INTO d VALUES (1); COMMIT",
        "BEGIN; SELECT count(*) FROM d; COMMIT",
        "CHECKPOINT",
    ] {
        let db = DatabaseInstance::new();
        ClientContext::new(db.clone()).query(SETUP).unwrap();
        let found = beside(&db, "SELECT i FROM t", &[sql, "SELECT count(*) FROM d"]);
        assert_eq!(found, (200_000, 19_999_900_000), "{sql}");
    }
}

#[test]
fn a_stream_keeps_its_rows_whatever_others_do() {
    let db = DatabaseInstance::new();
    ClientContext::new(db.clone()).query(SETUP).unwrap();
    let others = [
        "INSERT INTO t SELECT -5 FROM range(5000)",
        "DELETE FROM t WHERE i % 3 = 0",
        "UPDATE t SET i = -1 WHERE i > 1000",
        "DELETE FROM t WHERE i < 0",
    ];
    assert_eq!(beside(&db, "SELECT i FROM t", &others), (200_000, 19_999_900_000));
    assert_eq!(value(&db, "SELECT count(*) FROM t"), "667");
}

#[test]
fn a_stream_of_one_thread_keeps_its_rows() {
    let db = DatabaseInstance::new();
    ClientContext::new(db.clone()).query(SETUP).unwrap();
    // a filter that is volatile runs on the query's own thread
    let sql = "SELECT i FROM t WHERE random() >= 0 AND i >= 0";
    let others = ["DELETE FROM t WHERE i % 2 = 0", "UPDATE t SET i = 0"];
    assert_eq!(beside(&db, sql, &others), (200_000, 19_999_900_000));
}

#[test]
fn a_subquery_planned_for_each_row_reads_what_its_query_does() {
    let db = DatabaseInstance::new();
    let setup = "CREATE TABLE t AS SELECT range AS i FROM range(30000); CREATE TABLE d AS SELECT 7 AS i";
    ClientContext::new(db.clone()).query(setup).unwrap();
    let sql = "SELECT (SELECT sum(d.i)::BIGINT FROM d WHERE d.i + t.i >= 0 AND random() >= 0) FROM t";
    let others = ["UPDATE d SET i = 1000", "INSERT INTO d VALUES (5)"];
    assert_eq!(beside(&db, sql, &others), (30_000, 210_000));
}

#[test]
fn a_stream_of_a_file_keeps_its_rows_past_checkpoints() {
    let path = std::env::temp_dir().join(format!("beside_a_stream_{}.db", std::process::id()));
    let remove = || {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db.wal"));
    };
    remove();
    {
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        ClientContext::new(db.clone()).query(SETUP).unwrap();
        ClientContext::new(db).query("CHECKPOINT").unwrap();
    }
    for sql in ["SELECT i FROM t", "SELECT i FROM t WHERE random() >= 0"] {
        // its rows are still in the file, whose blocks the checkpoints give back
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        let others = [
            "DELETE FROM t WHERE i % 2 = 0",
            "CHECKPOINT",
            "CREATE TABLE n AS SELECT -range AS i FROM range(300000)",
            "CHECKPOINT",
            "DROP TABLE n",
            "INSERT INTO t SELECT range * 2 FROM range(100000)",
            "CHECKPOINT",
        ];
        assert_eq!(beside(&db, sql, &others), (200_000, 19_999_900_000), "{sql}");
        assert_eq!(value(&db, "SELECT sum(i) FROM t"), "19999900000");
    }
    remove();
}

#[test]
fn an_update_the_stream_does_not_see_keeps_checkpoints_away() {
    let path = std::env::temp_dir().join(format!("update_beside_a_stream_{}.db", std::process::id()));
    let remove = || {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db.wal"));
    };
    remove();
    for db in [
        DatabaseInstance::new(),
        DatabaseInstance::open_file(&path, false).unwrap(),
    ] {
        ClientContext::new(db.clone()).query(SETUP).unwrap();
        let (mut first, mut rows) = (true, 0);
        ClientContext::new(db.clone())
            .query_stream("SELECT i FROM t", &mut |item| {
                let StreamItem::Chunk(chunk) = item else { return Ok(()) };
                rows += chunk.len();
                if std::mem::take(&mut first) {
                    let mut other = ClientContext::new(db.clone());
                    other.query("UPDATE t SET i = i + 1")?;
                    // as in C++, which says the same beside an open result
                    let error = other.query("CHECKPOINT").unwrap_err().to_string();
                    assert!(
                        error.contains("Cannot CHECKPOINT: there are other write transactions active"),
                        "{error}"
                    );
                    // one that is refused is none that failed: the database goes on
                    other.query("INSERT INTO d VALUES (1)")?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, 200_000);
        ClientContext::new(db.clone()).query("CHECKPOINT").unwrap();
        assert_eq!(value(&db, "SELECT count(*) FROM d"), "101");
    }
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    assert_eq!(value(&db, "SELECT sum(i) FROM t"), "20000100000");
    assert_eq!(value(&db, "SELECT count(*) FROM d"), "101");
    drop(db);
    remove();
}

#[test]
fn a_stream_closed_early_leaves_nothing_behind() {
    let db = DatabaseInstance::new();
    ClientContext::new(db.clone()).query(SETUP).unwrap();
    for _ in 0..3 {
        let mut reader = ClientContext::new(db.clone());
        let error = reader.query_stream("SELECT i FROM t", &mut |item| {
            if matches!(item, StreamItem::Columns { .. }) {
                return Ok(());
            }
            ClientContext::new(db.clone()).query("INSERT INTO d VALUES (1)")?;
            Err(pintaildb_core::execution::result_stream::reader_stopped())
        });
        assert!(error.is_err());
        assert!(!db.catalog.has_forks());
        // the connection goes on as any other
        reader.query("UPDATE d SET i = i + 1").unwrap();
    }
    assert_eq!(value(&db, "SELECT count(*) FROM d"), "103");
}
