//! A query over tables of several databases reads each of them as it was at one moment, whatever other connections
//! commit while it runs.
//!
//! The optimizer leaves out a filter that all rows of a table pass, by the least and the greatest value of its columns
//! and whether they have NULLs. So a row that comes after that, and before the scan starts, must not be in the scan.

use pintaildb::udf::*;
use pintaildb::{Connection, DataChunk, Database, LogicalType, Replacement, Result, Value};
use pintaildb_common::vector::Vector;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long the query waits for the other connection, which may in turn have to wait for the query.
const PATIENCE: Duration = Duration::from_millis(500);

/// `pause(x)` is `x`; its first call has another connection write, and goes on once that is committed or has to wait.
struct Pause(Arc<PauseRun>);

struct PauseRun {
    database: Arc<Database>,
    write: String,
    called: AtomicBool,
    /// whether `seen` was called before
    seen_before: AtomicBool,
    written: Mutex<Option<Receiver<Result<()>>>>,
}

impl ScalarUdf for Pause {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(self.0.clone())
    }
}

impl ScalarUdfExecutor for PauseRun {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        if !self.called.swap(true, Ordering::SeqCst) {
            let (mut other, write) = (self.database.connect()?, self.write.clone());
            let (done, written) = channel();
            std::thread::spawn(move || done.send(other.query(&write).map(|_| ())));
            match written.recv_timeout(PATIENCE) {
                Ok(outcome) => outcome?,
                Err(_) => *self.written.lock().unwrap() = Some(written),
            }
        }
        give_back(arguments, result)
    }
}

/// `seen(x)` is `x`, and notes whether it was called before the pause.
struct Seen(Arc<PauseRun>);

impl ScalarUdf for Seen {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self(self.0.clone())))
    }
}

impl ScalarUdfExecutor for Seen {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        if !self.0.called.load(Ordering::SeqCst) {
            self.0.seen_before.store(true, Ordering::SeqCst);
        }
        give_back(arguments, result)
    }
}

fn give_back(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    for (row, slot) in result.data_mut::<i64>().iter_mut().take(arguments.len()).enumerate() {
        *slot = arguments.column(0).get_value(row).try_to_string()?.parse().unwrap();
    }
    Ok(())
}

fn pause_with(database: &Arc<Database>, write: &str) -> Arc<PauseRun> {
    Arc::new(PauseRun {
        database: database.clone(),
        write: write.to_string(),
        called: AtomicBool::new(false),
        seen_before: AtomicBool::new(false),
        written: Mutex::new(None),
    })
}

fn pause_set(pause: &Arc<PauseRun>) -> ScalarUdfSet {
    scalar("pause", Arc::new(Pause(pause.clone())))
}

fn scalar(name: &str, function: Arc<dyn ScalarUdf>) -> ScalarUdfSet {
    ScalarUdfSet {
        name: name.to_string(),
        functions: vec![ScalarUdfOverload {
            name: name.to_string(),
            arguments: vec![LogicalType::BIGINT],
            varargs: None,
            return_type: LogicalType::BIGINT,
            special_handling: false,
            volatile: true,
            function,
        }],
    }
}

/// Where the table is that is written meanwhile, and where the one is that the query reads first.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Written {
    /// in an attached database, the other in one that the query names before
    Attached,
    /// in the connection's own database, the other in an attached one
    Own,
    /// with the other, all in the connection's own database
    OnlyDatabase,
}

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let text = |row| {
        let of = |column| result.value(column, row).try_to_string().unwrap();
        (0..result.column_count()).map(of).collect::<Vec<_>>().join("|")
    };
    (0..result.row_count()).map(text).collect()
}

/// What `statement` gives, or `after` after it. `write` changes `{d}` between the statement's plan and its scan of `{d}`,
/// as `{f}` pauses it. `{t}` is a table of the database of `{f}`, with the numbers 0, 50, 500 and 1000.
fn written_meanwhile(
    written: Written,
    in_transaction: bool,
    setup: &str,
    (statement, after): (&str, &str),
    write: &str,
) -> Vec<String> {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    let (first, d, t) = match written {
        Written::Attached => ("one.first", "two.d", "one.t"),
        Written::Own => ("one.first", "d", "one.t"),
        Written::OnlyDatabase => ("first", "d", "t"),
    };
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "ATTACH ':memory:' AS two");
    rows(
        &mut connection,
        &format!("CREATE TABLE {first} AS SELECT 1::BIGINT AS k"),
    );
    let table = format!("CREATE TABLE {d} AS SELECT range AS i, 1::BIGINT AS k FROM range(100)");
    rows(&mut connection, &table);
    let numbers = format!("CREATE TABLE {t} AS SELECT unnest([0, 50, 500, 1000])::BIGINT AS i, 0 AS changed");
    rows(&mut connection, &numbers);
    if !setup.is_empty() {
        rows(&mut connection, &setup.replace("{d}", d).replace("{t}", t));
    }
    let pause = pause_with(&database, &write.replace("{d}", d));
    connection.register_scalar_functions(pause_set(&pause)).unwrap();
    let seen = scalar("seen", Arc::new(Seen(pause.clone())));
    connection.register_scalar_functions(seen).unwrap();
    // one thread: the hash table of `first` is there before `d` is read
    rows(&mut connection, "SET threads = 1");
    if in_transaction {
        rows(&mut connection, "BEGIN");
    }
    let sql = statement
        .replace("{f}", &format!("(SELECT pause(k) AS k FROM {first}) AS f"))
        .replace("{d}", d)
        .replace("{t}", t);
    let mut found = rows(&mut connection, &sql);
    if !after.is_empty() {
        found = rows(&mut connection, &after.replace("{t}", t));
    }
    if in_transaction {
        rows(&mut connection, "COMMIT");
    }
    assert!(pause.called.load(Ordering::SeqCst), "{sql} did not pause");
    assert!(
        !pause.seen_before.load(Ordering::SeqCst),
        "{sql} paused after it had read"
    );
    // what had to wait for the query goes on after it
    if let Some(waited) = pause.written.lock().unwrap().take() {
        waited
            .recv_timeout(Duration::from_secs(60))
            .expect("the write ends")
            .unwrap();
    }
    found
}

/// Every place and both ways to run the query; the error lists all that went wrong.
fn check(select: &str, filter: &str, write: &str, expected: &str) {
    check_with("", select, filter, write, expected);
}

/// [`check`], with `setup` run on the table first.
fn check_with(setup: &str, select: &str, filter: &str, write: &str, expected: &str) {
    let statement = format!("SELECT {select} FROM {{f}} JOIN {{d}} AS d ON d.k = f.k {filter}");
    check_statement(setup, (&statement, ""), write, &[expected]);
}

/// [`check_with`] of any statement, which may give each of `expected`.
fn check_statement(setup: &str, statement: (&str, &str), write: &str, expected: &[&str]) {
    let mut wrong = Vec::new();
    for written in [Written::OnlyDatabase, Written::Attached, Written::Own] {
        for in_transaction in [false, true] {
            let found = written_meanwhile(written, in_transaction, setup, statement, write);
            if !matches!(found.as_slice(), [found] if expected.contains(&found.as_str())) {
                wrong.push(format!("{written:?}, in a transaction: {in_transaction}: {found:?}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{write}; {statement:?} is not {expected:?}:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn a_row_past_the_greatest_value_does_not_pass_the_filter() {
    let write = "INSERT INTO {d} VALUES (500, 1)";
    check("max(d.i), count(*)", "WHERE d.i < 100", write, "99|100");
}

#[test]
fn a_new_null_does_not_pass_is_not_null() {
    let write = "INSERT INTO {d} VALUES (NULL, 1)";
    check("count(*), count(d.i)", "WHERE d.i IS NOT NULL", write, "100|100");
}

#[test]
fn updated_rows_do_not_pass_the_filter() {
    let write = "UPDATE {d} SET i = i + 1000";
    check("max(d.i), count(*)", "WHERE d.i < 100", write, "99|100");
}

/// An index gives the places of the rows when the query is planned, and rows before them that go move the others.
#[test]
fn an_index_lookup_gives_the_row_it_found() {
    let index = "CREATE UNIQUE INDEX by_i ON {d} (i)";
    let write = "DELETE FROM {d} WHERE i < 50";
    check_with(index, "min(d.i), count(*)", "WHERE d.i = 50", write, "50|1");
}

/// The table is as it was before the other connection's commit, or as it was after it, in all of the query.
#[test]
fn a_query_sees_all_deletes_of_a_commit_or_none() {
    let statement = "SELECT count(*), min(d.i), (SELECT sum(i) FROM {d}) FROM {d} AS d JOIN {f} ON d.k = f.k";
    let write = "DELETE FROM {d} WHERE i < 50";
    check_statement("", (statement, ""), write, &["100|0|4950", "50|50|3725"]);
}

/// The table is reached by a view or a macro of its database, by a view of the other one, or by its name as a text.
#[test]
fn a_row_past_the_greatest_value_does_not_pass_the_filter_of_a_view_or_macro() {
    let ways = [
        ("CREATE VIEW {d}_v AS SELECT * FROM {d}", "{d}_v"),
        ("CREATE VIEW {t}_v AS SELECT * FROM {d}", "{t}_v"),
        ("CREATE MACRO {d}_m() AS TABLE SELECT * FROM {d}", "{d}_m()"),
        ("CREATE MACRO {t}_m() AS TABLE SELECT * FROM {d}", "{t}_m()"),
        ("", "query_table('{d}')"),
    ];
    for (setup, read) in ways {
        let statement = format!("SELECT max(d.i), count(*) FROM {{f}} JOIN {read} AS d ON d.k = f.k WHERE d.i < 100");
        check_statement(setup, (&statement, ""), "INSERT INTO {d} VALUES (500, 1)", &["99|100"]);
    }
}

/// A table that is dropped and made again with other columns while a statement is bound: the statement has one of the two
/// each time it names it, the one there was when it first read that database. (It names `one` first, and so has the lock
/// of that database and not of `two`.)
#[test]
fn a_table_made_again_while_a_statement_is_bound_is_the_same_all_through_it() {
    let first = "SELECT count(*), max(a.i), max(b.i) FROM one.first, two.d AS a, change, two.d AS b";
    let star = "SELECT * FROM one.first, (SELECT max(i) FROM two.d), change, (SELECT * FROM two.d ORDER BY i LIMIT 1)";
    let after = "SELECT count(*), max(b.other) FROM one.first, change, two.d AS b";
    for (sql, expected) in [(first, "10000|99|99"), (star, "1|99|0|0"), (after, "1|new")] {
        let database = Arc::new(Database::open_in_memory().unwrap());
        let mut connection = database.connect().unwrap();
        rows(&mut connection, "ATTACH ':memory:' AS one");
        rows(&mut connection, "ATTACH ':memory:' AS two");
        rows(&mut connection, "CREATE TABLE one.first AS SELECT 1 AS k");
        rows(
            &mut connection,
            "CREATE TABLE two.d AS SELECT range AS i FROM range(100)",
        );
        // `change` is no table: the binder asks for it when it comes to it
        let changed = Arc::new(AtomicBool::new(false));
        let (others, was_changed) = (Arc::downgrade(&database), changed.clone());
        database.add_replacement_scan(move |name| {
            (name == "change").then(|| {
                let mut other = others.upgrade().expect("it is open").connect()?;
                let (done, written) = channel();
                std::thread::spawn(move || {
                    let write = "BEGIN; DROP TABLE two.d; CREATE TABLE two.d AS SELECT 'new' AS other; COMMIT";
                    done.send(other.query(write).map(|_| ()))
                });
                written.recv_timeout(Duration::from_secs(20)).expect("the write ends")?;
                changed.store(true, Ordering::SeqCst);
                Ok(Replacement::TableFunction {
                    name: "range".to_string(),
                    parameters: vec![Value::bigint(1)],
                })
            })
        });
        assert_eq!(rows(&mut connection, sql), [expected], "{sql}");
        assert!(was_changed.load(Ordering::SeqCst), "{sql} did not come to the change");
    }
}

/// The rows of `{d}` that a statement below writes by, those less than 100. `seen` tells whether the scan of `{d}` came
/// before the pause, and as the right side of the join, `{f}` is read first.
const LESS: &str = "(SELECT seen(i) AS i, k FROM {d} WHERE i < 100) AS d JOIN {f} ON d.k = f.k";

/// What `after` gives once `statement` wrote by the rows of [`LESS`], `{less}` in it.
fn check_written(statement: &str, after: &str, expected: &str) {
    let setup = "SET disabled_optimizers = 'join_order,build_side_probe_side'";
    let statement = statement.replace("{less}", LESS);
    check_statement(
        setup,
        (&statement, after),
        "INSERT INTO {d} VALUES (500, 1)",
        &[expected],
    );
}

/// What a statement writes by the rows of another database is what those that pass its filter say.
#[test]
fn a_delete_leaves_what_the_filter_leaves_out() {
    let delete = "DELETE FROM {t} WHERE i IN (SELECT d.i FROM {less})";
    check_written(delete, "SELECT string_agg(i, ' ' ORDER BY i) FROM {t}", "500 1000");
}

#[test]
fn an_update_changes_no_row_that_the_filter_leaves_out() {
    let update = "UPDATE {t} SET changed = 1 FROM (SELECT d.i FROM {less}) AS s WHERE t.i = s.i";
    let after = "SELECT string_agg(i, ' ' ORDER BY i) FROM {t} WHERE changed = 1";
    check_written(update, after, "0 50");
}

#[test]
fn an_insert_adds_no_row_that_the_filter_leaves_out() {
    let insert = "INSERT INTO {t} SELECT d.i, 1 FROM {less}";
    let after = "SELECT max(i) || ' ' || count(*) FROM {t} WHERE changed = 1";
    check_written(insert, after, "99 100");
}

#[test]
fn a_merge_changes_no_row_that_the_filter_leaves_out() {
    let merge = "MERGE INTO {t} AS t USING (SELECT d.i FROM {less}) AS s ON t.i = s.i \
                 WHEN MATCHED THEN UPDATE SET changed = 1";
    let after = "SELECT string_agg(i, ' ' ORDER BY i) FROM {t} WHERE changed = 1";
    check_written(merge, after, "0 50");
}

#[test]
fn a_new_table_has_no_row_that_the_filter_leaves_out() {
    let create = "CREATE TABLE {t}_new AS SELECT d.i FROM {less}";
    check_written(create, "SELECT max(i) || ' ' || count(*) FROM {t}_new", "99 100");
}

#[test]
fn a_copied_file_has_no_row_that_the_filter_leaves_out() {
    let file = std::env::temp_dir().join(format!("reads_across_databases_{}.csv", std::process::id()));
    let path = file.display();
    let copy = format!("COPY (SELECT d.i FROM {{less}}) TO '{path}' (HEADER)");
    let after = format!("SELECT max(i) || ' ' || count(*) FROM read_csv('{path}')");
    check_written(&copy, &after, "99 100");
    let _ = std::fs::remove_file(&file);
}

/// A transaction has a database as it was when it first read it, in a query of several databases too.
#[test]
fn a_transaction_reads_the_other_database_the_same_again() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let (mut connection, mut other) = (database.connect().unwrap(), database.connect().unwrap());
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "CREATE TABLE one.a AS SELECT 1 AS k");
    rows(&mut connection, "CREATE TABLE d AS SELECT range AS i FROM range(100)");
    rows(&mut connection, "BEGIN");
    let sql = "SELECT count(*) FROM one.a, d";
    assert_eq!(rows(&mut connection, sql), ["100"]);
    rows(&mut other, "INSERT INTO d VALUES (500)");
    assert_eq!(rows(&mut connection, sql), ["100"], "after another connection's commit");
    rows(&mut connection, "COMMIT");
    assert_eq!(rows(&mut connection, sql), ["101"]);
}

/// A database that is detached while a query reads it stays there for that query, and then its file can be opened again.
#[test]
fn a_database_detached_meanwhile_is_read_to_the_end_and_closed() {
    let file = std::env::temp_dir().join(format!("reads_across_databases_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let path = file.display().to_string();
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, &format!("ATTACH '{path}' AS two"));
    rows(&mut connection, "CREATE TABLE one.first AS SELECT 1::BIGINT AS k");
    rows(
        &mut connection,
        "CREATE TABLE two.d AS SELECT range AS i, 1::BIGINT AS k FROM range(100)",
    );
    let pause = pause_with(&database, "DETACH two");
    connection.register_scalar_functions(pause_set(&pause)).unwrap();
    rows(&mut connection, "SET threads = 1");
    let sql = "SELECT count(*) FROM (SELECT pause(k) AS k FROM one.first) AS f JOIN two.d AS d ON d.k = f.k";
    assert_eq!(rows(&mut connection, sql), ["100"]);
    assert!(pause.called.load(Ordering::SeqCst));
    let mut other = Database::open(&path, false).unwrap().connect().unwrap();
    assert_eq!(rows(&mut other, "SELECT count(*) FROM d"), ["100"]);
    drop(other);
    let _ = std::fs::remove_file(&file);
}

/// Two connections that each write to one database and read the other never wait for each other for good.
#[test]
fn statements_that_read_what_the_other_writes_all_end() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "CREATE TABLE one.a AS SELECT 0 AS i");
    rows(&mut connection, "CREATE TABLE b AS SELECT 0 AS i");
    const ROUNDS: usize = 200;
    let (done, ended) = channel();
    for sql in [
        "INSERT INTO one.a SELECT max(i) + 1 FROM b",
        "INSERT INTO b SELECT max(i) + 1 FROM one.a",
        "SELECT count(*) FROM one.a, (SELECT max(i) FROM b)",
    ] {
        let (database, done) = (database.clone(), done.clone());
        std::thread::spawn(move || {
            let mut connection = database.connect().unwrap();
            (0..ROUNDS).for_each(|_| drop(rows(&mut connection, sql)));
            done.send(()).unwrap();
        });
    }
    for _ in 0..3 {
        ended
            .recv_timeout(Duration::from_secs(60))
            .expect("every connection ends");
    }
    // each statement was run once
    let count = (ROUNDS + 1).to_string();
    assert_eq!(rows(&mut connection, "SELECT count(*) FROM one.a"), [count.clone()]);
    assert_eq!(rows(&mut connection, "SELECT count(*) FROM b"), [count]);
}

/// What a transaction changed is there for its statements, whichever database they run in.
#[test]
fn a_transaction_sees_its_changes_from_every_side() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    for (changed, read) in [("one.a", "b"), ("b", "one.a")] {
        rows(&mut connection, "CREATE OR REPLACE TABLE one.a AS SELECT 1 AS i");
        rows(&mut connection, "CREATE OR REPLACE TABLE b AS SELECT 1 AS i");
        rows(&mut connection, "BEGIN");
        let (there, back) = (
            format!("SELECT count(*) FROM {changed} x, {read} y"),
            format!("SELECT count(*) FROM {read} y, {changed} x"),
        );
        // it has read both before it changes one
        assert_eq!(rows(&mut connection, &there), ["1"]);
        rows(&mut connection, &format!("INSERT INTO {changed} VALUES (2)"));
        assert_eq!(rows(&mut connection, &there), ["2"], "{there}");
        assert_eq!(rows(&mut connection, &back), ["2"], "{back}");
        rows(
            &mut connection,
            &format!("INSERT INTO {changed} SELECT x.i + 10 FROM {read} y, {changed} x"),
        );
        rows(&mut connection, "CREATE TEMP TABLE made AS SELECT 1 AS i");
        assert_eq!(
            rows(
                &mut connection,
                &format!("SELECT count(*) FROM {changed}, {read}, made")
            ),
            ["4"]
        );
        rows(&mut connection, "COMMIT");
        let mut other = database.connect().unwrap();
        assert_eq!(rows(&mut other, &format!("SELECT count(*) FROM {changed}")), ["4"]);
        assert_eq!(rows(&mut connection, "SELECT i FROM made"), ["1"]);
        rows(&mut connection, "DROP TABLE made");
    }
}

/// Transactions that read what the other one writes commit without waiting for each other.
#[test]
fn commits_over_the_same_databases_in_opposite_orders_all_end() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "CREATE TABLE one.a AS SELECT 0 AS i");
    rows(&mut connection, "CREATE TABLE b AS SELECT 0 AS i");
    let (done, ended) = channel();
    for (written, read) in [("one.a", "b"), ("b", "one.a")] {
        let (database, done) = (database.clone(), done.clone());
        std::thread::spawn(move || {
            let mut connection = database.connect().unwrap();
            for _ in 0..100 {
                rows(&mut connection, "BEGIN");
                rows(
                    &mut connection,
                    &format!("SELECT count(*) FROM {read} x, {written} y WHERE x.i = 0"),
                );
                rows(&mut connection, &format!("INSERT INTO {written} VALUES (1)"));
                rows(&mut connection, "COMMIT");
            }
            done.send(()).unwrap();
        });
    }
    for _ in 0..2 {
        ended
            .recv_timeout(Duration::from_secs(60))
            .expect("every transaction ends");
    }
    assert_eq!(rows(&mut connection, "SELECT count(*) FROM one.a"), ["101"]);
    assert_eq!(rows(&mut connection, "SELECT count(*) FROM b"), ["101"]);
}

#[test]
fn sequences_of_another_database_go_on() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "CREATE TABLE one.a AS SELECT 1 AS i");
    rows(&mut connection, "CREATE TABLE b AS SELECT 1 AS i");
    rows(&mut connection, "CREATE SEQUENCE s");
    for expected in ["1", "2", "3"] {
        let sql = "SELECT nextval('memory.main.s') FROM one.a, memory.main.b";
        assert_eq!(rows(&mut connection, sql), [expected]);
    }
    rows(&mut connection, "BEGIN");
    assert_eq!(
        rows(
            &mut connection,
            "SELECT nextval('memory.main.s') FROM one.a, memory.main.b"
        ),
        ["4"]
    );
    rows(&mut connection, "COMMIT");
    assert_eq!(rows(&mut connection, "SELECT currval('s')"), ["4"]);
    assert_eq!(rows(&mut connection, "SELECT nextval('s')"), ["5"]);
}

#[test]
fn entries_come_and_go_in_the_other_database_meanwhile() {
    for write in [
        "DROP TABLE {d}",
        "ALTER TABLE {d} ADD COLUMN j INTEGER",
        "ALTER TABLE {d} DROP COLUMN i",
    ] {
        check("max(d.i), count(*)", "WHERE d.i < 100", write, "99|100");
    }
}

/// Who waits for a database that is written to all the time gets its turn, and stops when it is told to.
#[test]
fn a_reader_of_busy_databases_ends() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    for name in ["one", "two", "three"] {
        rows(&mut connection, &format!("ATTACH ':memory:' AS {name}"));
        rows(&mut connection, &format!("CREATE TABLE {name}.t AS SELECT 0 AS i"));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let writers = ["two", "three"].map(|name| {
        let (database, stop) = (database.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut connection = database.connect().unwrap();
            while !stop.load(Ordering::Relaxed) {
                rows(
                    &mut connection,
                    &format!("UPDATE {name}.t SET i = (SELECT count(*) FROM range(100000))"),
                );
            }
        })
    });
    let (done, ended) = channel();
    let reading = std::thread::spawn({
        let database = database.clone();
        move || {
            let mut connection = database.connect().unwrap();
            for _ in 0..50 {
                assert_eq!(
                    rows(&mut connection, "SELECT count(*) FROM one.t, two.t, three.t"),
                    ["1"]
                );
                rows(
                    &mut connection,
                    "INSERT INTO one.t SELECT 1 FROM two.t, three.t WHERE false",
                );
            }
            done.send(()).unwrap();
        }
    });
    let outcome = ended.recv_timeout(Duration::from_secs(60));
    stop.store(true, Ordering::Relaxed);
    outcome.expect("the reader ends");
    reading.join().unwrap();
    writers.into_iter().for_each(|writer| writer.join().unwrap());
}

/// An INSERT that is stopped while it waits for another database takes back nothing: it has written nothing.
#[test]
fn a_statement_that_waits_for_another_database_can_be_stopped() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "CREATE TABLE one.a AS SELECT 1 AS i");
    rows(&mut connection, "CREATE TABLE b AS SELECT 1::BIGINT AS i");
    // (a setting waits for who writes to the own database)
    rows(&mut connection, "SET max_execution_time = 300");
    let (writing, release) = write_until_released(&database);
    for sql in ["INSERT INTO one.a SELECT i FROM b", "SELECT * FROM one.a, b"] {
        let error = connection.query(sql).expect_err(sql).to_string();
        assert!(error.contains("maximum execution time"), "{sql}: {error}");
    }
    let mut other = database.connect().unwrap();
    rows(&mut other, "INSERT INTO one.a VALUES (2)");
    assert_eq!(rows(&mut other, "SELECT count(*) FROM one.a"), ["2"]);
    release.send(()).unwrap();
    writing.join().unwrap();
    rows(&mut connection, "SET max_execution_time = 0");
    assert_eq!(rows(&mut connection, "SELECT count(*) FROM one.a, b"), ["2"]);
}

/// Another connection writes to `b`, whose column is a BIGINT, until it is told to stop.
fn write_until_released(database: &Arc<Database>) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
    let (started, is_started) = channel();
    let (release, released) = channel::<()>();
    let hold = Arc::new(Hold(Mutex::new(Some((started, released)))));
    let mut writer = database.connect().unwrap();
    writer
        .register_scalar_functions(scalar("hold", Arc::new(HoldBind(hold))))
        .unwrap();
    let writing = std::thread::spawn(move || drop(rows(&mut writer, "UPDATE b SET i = hold(i)")));
    is_started.recv_timeout(Duration::from_secs(60)).unwrap();
    (writing, release)
}

fn one_and_own() -> (Arc<Database>, Connection) {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "CREATE TABLE one.a AS SELECT 1::BIGINT AS i");
    rows(&mut connection, "CREATE TABLE b AS SELECT 1::BIGINT AS i");
    (database, connection)
}

#[test]
fn a_statement_that_waits_for_another_database_can_be_interrupted() {
    let (database, mut connection) = one_and_own();
    let (writing, release) = write_until_released(&database);
    for begin in [false, true] {
        for sql in ["INSERT INTO one.a SELECT i FROM b", "SELECT * FROM one.a, b"] {
            if begin {
                rows(&mut connection, "BEGIN");
            }
            let interrupt = connection.interrupt_handle();
            let (ended, is_ended) = channel::<()>();
            let interrupting = std::thread::spawn(move || {
                // (one that comes before the statement started is lost)
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    is_ended.recv_timeout(Duration::from_millis(50))
                {
                    interrupt.interrupt();
                }
            });
            let error = connection.query(sql).expect_err(sql);
            drop(ended);
            interrupting.join().unwrap();
            assert_eq!(error.kind, pintaildb::ErrorKind::Interrupt, "{sql}: {error}");
            if begin {
                rows(&mut connection, "ROLLBACK");
            }
        }
    }
    release.send(()).unwrap();
    writing.join().unwrap();
    assert_eq!(rows(&mut connection, "SELECT count(*) FROM one.a, b"), ["1"]);
}

/// `inside(x)` runs a query on a connection of its own, and gives its number.
struct Inside(Mutex<Connection>, &'static str);

struct InsideBind(Arc<Inside>);

impl ScalarUdf for InsideBind {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(self.0.clone())
    }
}

impl ScalarUdfExecutor for Inside {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let found = self.0.lock().unwrap().query(self.1)?.value(0, 0).try_to_string()?;
        result.data_mut::<i64>()[..arguments.len()].fill(found.parse().unwrap());
        Ok(())
    }
}

/// A query within another one can't start again. It says so rather than read what others change, and leaves no lock.
#[test]
fn a_query_within_another_one_fails_when_the_database_stays_busy() {
    let (database, mut connection) = one_and_own();
    let sql = "SELECT count(*) FROM one.a, memory.main.b";
    let inside = Arc::new(Inside(Mutex::new(database.connect().unwrap()), sql));
    connection
        .register_scalar_functions(scalar("inside", Arc::new(InsideBind(inside))))
        .unwrap();
    let outer = "SELECT inside(i) FROM one.a";
    assert_eq!(rows(&mut connection, outer), ["1"]);
    let (writing, release) = write_until_released(&database);
    let error = connection.query(outer).expect_err(outer).to_string();
    assert!(error.contains("another connection is writing to it"), "{error}");
    assert!(error.contains("\"memory\""), "{error}");
    release.send(()).unwrap();
    writing.join().unwrap();
    // nothing is locked, nor does a copy stay
    let mut other = database.connect().unwrap();
    rows(&mut other, "INSERT INTO one.a VALUES (2)");
    rows(&mut other, "INSERT INTO b VALUES (2)");
    assert_eq!(rows(&mut connection, "SELECT inside(i) FROM one.a LIMIT 1"), ["4"]);
}

type Turn = (std::sync::mpsc::Sender<()>, Receiver<()>);

/// `hold(x)` is `x`, once its first call was let go.
struct Hold(Mutex<Option<Turn>>);

struct HoldBind(Arc<Hold>);

impl ScalarUdf for HoldBind {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(self.0.clone())
    }
}

impl ScalarUdfExecutor for Hold {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        if let Some((started, released)) = self.0.lock().unwrap().take() {
            started.send(()).unwrap();
            let _ = released.recv();
        }
        give_back(arguments, result)
    }
}

/// A result that is read slowly keeps the rows of both databases, and nobody waits for it.
#[test]
fn a_streamed_result_keeps_the_rows_of_every_database() {
    let database = Arc::new(Database::open_in_memory().unwrap());
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(
        &mut connection,
        "CREATE TABLE one.a AS SELECT range AS i FROM range(200000)",
    );
    rows(
        &mut connection,
        "CREATE TABLE b AS SELECT range AS i FROM range(200000)",
    );
    let (mut others_ran, mut count) = (false, 0);
    let sql = "SELECT i FROM one.a UNION ALL SELECT i FROM memory.main.b WHERE i < 200000";
    connection
        .query_stream(sql, &mut |item| {
            let pintaildb::StreamItem::Chunk(chunk) = item else {
                return Ok(());
            };
            count += chunk.len();
            if !std::mem::replace(&mut others_ran, true) {
                let (done, ended) = channel();
                let database = database.clone();
                std::thread::spawn(move || {
                    let mut other = database.connect().unwrap();
                    for write in [
                        "INSERT INTO b VALUES (500000)",
                        "UPDATE b SET i = i + 1000000",
                        "DELETE FROM one.a",
                        "DROP TABLE b",
                    ] {
                        rows(&mut other, write);
                    }
                    done.send(()).unwrap();
                });
                ended
                    .recv_timeout(Duration::from_secs(60))
                    .expect("nobody waits for the stream");
            }
            for row in 0..chunk.len() {
                let i: i64 = chunk.column(0).get_value(row).try_to_string()?.parse().unwrap();
                assert!(i < 200_000, "{i}");
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 400_000);
}

/// The connections' own database, too, is read to the end when it is detached meanwhile, and then its file is let go.
#[test]
fn the_own_database_detached_meanwhile_is_closed_after_the_query() {
    let file = std::env::temp_dir().join(format!("reads_across_own_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let path = file.display().to_string();
    let database = Arc::new(Database::open(&path, false).unwrap());
    let own = file.file_stem().unwrap().to_str().unwrap().to_string();
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "ATTACH ':memory:' AS one");
    rows(&mut connection, "CREATE TABLE one.first AS SELECT 1::BIGINT AS k");
    rows(
        &mut connection,
        "CREATE TABLE d AS SELECT range AS i, 1::BIGINT AS k FROM range(100)",
    );
    rows(&mut connection, "USE one");
    let pause = pause_with(&database, &format!("USE one; DETACH {own}"));
    connection.register_scalar_functions(pause_set(&pause)).unwrap();
    rows(&mut connection, "SET threads = 1");
    let sql = format!("SELECT count(*) FROM (SELECT pause(k) AS k FROM one.first) f JOIN {own}.d AS d ON d.k = f.k");
    assert_eq!(rows(&mut connection, &sql), ["100"]);
    rows(&mut connection, &format!("ATTACH '{path}' AS again"));
    assert_eq!(rows(&mut connection, "SELECT count(*) FROM again.d"), ["100"]);
    drop((connection, pause, database));
    let _ = std::fs::remove_file(&file);
}
