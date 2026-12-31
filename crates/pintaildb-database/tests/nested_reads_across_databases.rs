//! The statements that another statement runs, over tables of several databases. The callbacks of an external resource run
//! under the lock of the statement that runs them, so they can't start again when another connection writes to a database
//! they read: they wait for some time, and then fail. The statements of a pragma function take locks of their own.

use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{ErrorKind, Result};
use pintaildb_core::execution::result_stream::StreamItem;
use pintaildb_core::function::udf::*;
use pintaildb_core::planner::binder::Replacement;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `hold(x)` is `x`, once its first call was let go.
struct Hold(Mutex<Option<(Sender<()>, Receiver<()>)>>);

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
        for (row, slot) in result.data_mut::<i64>().iter_mut().take(arguments.len()).enumerate() {
            *slot = arguments.column(0).get_value(row).try_to_string()?.parse().unwrap();
        }
        Ok(())
    }
}

/// `PRAGMA name` runs these statements.
struct Statements(&'static str);

impl PragmaUdf for Statements {
    fn query(&self, _: &dyn PragmaContext, _: &[Value], _: &[(String, Value)]) -> Result<String> {
        Ok(self.0.to_string())
    }
}

fn register(connection: &ClientContext, name: &str, statements: &'static str) {
    connection.user_functions().register_pragma(UserPragma {
        name: name.to_string(),
        arguments: Vec::new(),
        varargs: None,
        named_parameters: Vec::new(),
        function: Arc::new(Statements(statements)),
    });
}

/// The only value of the result of `sql`.
fn value(connection: &mut ClientContext, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap()
}

fn run(connection: &mut ClientContext, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// `b` of the connection's own database and `a` of the attached database `one` have a row each.
fn two_databases() -> (Arc<DatabaseInstance>, ClientContext) {
    let database = DatabaseInstance::new();
    let mut connection = ClientContext::new(database.clone());
    run(&mut connection, "ATTACH ':memory:' AS one");
    run(&mut connection, "CREATE TABLE one.a AS SELECT 1::BIGINT AS i");
    run(&mut connection, "CREATE TABLE b AS SELECT 1::BIGINT AS i");
    (database, connection)
}

/// `hold` for all connections, and how to know that it was called and to let it go.
fn register_hold(connection: &ClientContext) -> (Receiver<()>, Sender<()>) {
    let (started, is_started) = channel();
    let (release, released) = channel::<()>();
    let hold = Arc::new(Hold(Mutex::new(Some((started, released)))));
    let set = ScalarUdfSet {
        name: "hold".to_string(),
        functions: vec![ScalarUdfOverload {
            name: "hold".to_string(),
            arguments: vec![LogicalType::BIGINT],
            varargs: None,
            return_type: LogicalType::BIGINT,
            special_handling: false,
            volatile: true,
            function: Arc::new(HoldBind(hold)),
        }],
    };
    connection.user_functions().register_scalar(set).unwrap();
    (is_started, release)
}

/// Another connection writes to `one.a` until it is let go.
fn write_until_released(database: &Arc<DatabaseInstance>) -> (std::thread::JoinHandle<()>, Sender<()>) {
    let mut writer = ClientContext::new(database.clone());
    let (is_started, release) = register_hold(&writer);
    let writing = std::thread::spawn(move || run(&mut writer, "UPDATE one.a SET i = hold(i)"));
    is_started.recv_timeout(Duration::from_secs(60)).unwrap();
    (writing, release)
}

/// `nested` counts the pairs of rows of `b` and `one.a`. While another connection writes to `one` it fails with an error
/// that says so, and after that nothing is locked, nor does a copy of `one` stay.
fn fails_while_the_other_database_is_busy(
    (database, mut connection): (Arc<DatabaseInstance>, ClientContext),
    mut nested: impl FnMut(&mut ClientContext) -> Result<String>,
    kind: ErrorKind,
) {
    assert_eq!(nested(&mut connection).unwrap(), "1");
    let (writing, release) = write_until_released(&database);
    let start = Instant::now();
    let error = nested(&mut connection).expect_err("somebody writes to it");
    // once for all the names in it, and with some time for a busy machine
    assert!(start.elapsed() < Duration::from_secs(19), "{:?}", start.elapsed());
    assert_eq!(error.kind, kind, "{error}");
    let text = error.to_string();
    let says = "Cannot read database \"one\" now, as another connection is writing to it. Run the statement again.";
    assert!(text.contains(says), "{text}");
    // the writer still has `one`, and the own database is free
    let mut other = ClientContext::new(database.clone());
    run(&mut other, "INSERT INTO b VALUES (2)");
    release.send(()).unwrap();
    writing.join().unwrap();
    run(&mut other, "INSERT INTO one.a VALUES (2)");
    run(&mut other, "DROP TABLE IF EXISTS one.nothing");
    assert_eq!(nested(&mut connection).unwrap(), "4");
    run(&mut other, "DETACH one");
}

#[test]
fn a_callback_of_an_external_resource_fails_when_the_other_database_stays_busy() {
    let (database, mut connection) = two_databases();
    // what the callback counts is in the error or, as `destroy_external_resource` gives no rows of it, not seen: it
    // fails with the count
    let count = "CREATE MACRO teardown(h) AS TABLE SELECT error('pairs: ' || count(*)) AS n FROM memory.main.b, one.a";
    run(&mut connection, count);
    let nested = |connection: &mut ClientContext| {
        let error = connection
            .query("FROM destroy_external_resource('teardown', 1)")
            .expect_err("the callback always fails");
        let text = error.to_string();
        match text.split_once("pairs: ") {
            Some((_, pairs)) => Ok(pairs.chars().take_while(char::is_ascii_digit).collect()),
            None => Err(error),
        }
    };
    fails_while_the_other_database_is_busy((database, connection), nested, ErrorKind::Io);
}

/// A callback has a connection of its own to the connection's own database, whose lock the statement that runs it need not
/// have: that can run in another database, or in a transaction. No row that another connection adds between the callback's
/// plan and its scan gets past the filter.
#[test]
fn a_callback_reads_the_own_database_as_it_was_when_it_was_planned() {
    let destroy = "destroy_external_resource('teardown', 1)";
    for (begin, statement) in [
        ("", format!("FROM {destroy}")),
        ("", format!("SELECT * FROM one.a, {destroy}")),
        ("", format!("INSERT INTO one.a SELECT 7 FROM {destroy}")),
        ("BEGIN", format!("FROM {destroy}")),
    ] {
        let (database, mut connection) = two_databases();
        run(
            &mut connection,
            "CREATE TABLE d AS SELECT range AS i, 1::BIGINT AS k FROM range(100)",
        );
        run(&mut connection, "SET threads = 1");
        let teardown = "CREATE MACRO teardown(h) AS TABLE SELECT error('found ' || max(d.i) || ' ' || count(*) || '.') \
                        FROM (SELECT hold(i) AS k FROM one.a) AS f JOIN d ON d.k = f.k WHERE d.i < 100";
        let (is_started, release) = register_hold(&connection);
        run(&mut connection, teardown);
        if !begin.is_empty() {
            run(&mut connection, begin);
        }
        let query = statement.clone();
        let reading = std::thread::spawn(move || connection.query(&query).map(|_| ()));
        is_started.recv_timeout(Duration::from_secs(60)).unwrap();
        let (done, written) = channel();
        let mut other = ClientContext::new(database);
        let writing = std::thread::spawn(move || {
            run(&mut other, "INSERT INTO d VALUES (500, 1)");
            let _ = done.send(());
        });
        // (it may have to wait for the query)
        let _ = written.recv_timeout(Duration::from_millis(500));
        release.send(()).unwrap();
        let error = reading.join().unwrap().expect_err("the callback always fails");
        assert!(
            error.to_string().contains("found 99 100."),
            "{begin} {statement}: {error}"
        );
        writing.join().unwrap();
    }
}

/// A callback reads the database that the statement that runs it writes to, whose lock is its own.
#[test]
fn a_callback_reads_the_database_that_its_statement_writes_to() {
    let (_database, mut connection) = two_databases();
    run(
        &mut connection,
        "CREATE MACRO teardown(h) AS TABLE SELECT count(*) AS n FROM memory.main.b, one.a",
    );
    let start = Instant::now();
    for table in ["one.a", "b"] {
        let insert = format!("INSERT INTO {table} SELECT 7 FROM destroy_external_resource('teardown', 1)");
        run(&mut connection, &insert);
    }
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    assert_eq!(value(&mut connection, "SELECT count(*) FROM memory.main.b, one.a"), "4");
}

/// Another connection waits to write to the database that the statement reads, whose callback then reads it too. The
/// callback does not wait behind that one, which waits for the statement.
#[test]
fn a_callback_goes_before_who_waits_for_its_statement() {
    let (database, mut connection) = two_databases();
    // `write_now` is no table: the binder of the callback asks for it before it comes to `one.a`. (So does the check of the
    // macro when it is made, which writes nothing.)
    let (others, writing) = (Arc::downgrade(&database), Arc::new(Mutex::new(None)));
    let (started, writes) = (writing.clone(), Arc::new(AtomicBool::new(false)));
    let is_time = writes.clone();
    database.add_replacement_scan(Arc::new(move |name: &str| {
        (name == "write_now").then(|| {
            if is_time.swap(false, Ordering::SeqCst) {
                let mut other = ClientContext::new(others.upgrade().expect("it is open"));
                let write = std::thread::spawn(move || run(&mut other, "INSERT INTO one.a VALUES (2)"));
                std::thread::sleep(Duration::from_millis(300));
                assert!(!write.is_finished(), "it does not wait for the statement");
                *started.lock().unwrap() = Some(write);
            }
            Ok(Replacement::TableFunction {
                name: "range".to_string(),
                parameters: vec![Value::bigint(1)],
            })
        })
    }));
    let count =
        "CREATE MACRO teardown(h) AS TABLE SELECT error('found ' || count(*) || '.') AS n FROM write_now, one.a";
    run(&mut connection, count);
    writes.store(true, Ordering::SeqCst);
    let start = Instant::now();
    let sql = "SELECT * FROM one.a, destroy_external_resource('teardown', 1)";
    let error = connection.query(sql).expect_err("the callback always fails");
    assert!(error.to_string().contains("found 1."), "{error}");
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    writing.lock().unwrap().take().expect("it was started").join().unwrap();
    assert_eq!(value(&mut connection, "SELECT count(*) FROM one.a"), "2");
}

/// The statements of a PRAGMA, prepared or not, take the locks they need, as if each were written alone, so one that finds
/// the other database busy waits for it, longer than one that can't start again would.
#[test]
fn a_pragma_function_waits_for_the_other_database() {
    let (database, mut connection) = two_databases();
    let statements = "SELECT count(*) FROM memory.main.b, one.a; SELECT 10 + count(*) FROM memory.main.b, one.a";
    register(&connection, "pairs", statements);
    let prepared = connection.prepare("PRAGMA pairs").unwrap();
    for is_prepared in [false, true] {
        let (writing, release) = write_until_released(&database);
        let releasing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(if is_prepared { 11_000 } else { 300 }));
            release.send(()).unwrap();
        });
        let result = if is_prepared {
            connection.execute_prepared(&prepared, &[])
        } else {
            connection.query("PRAGMA pairs")
        };
        assert_eq!(result.unwrap().value(0, 0).try_to_string().unwrap(), "11");
        releasing.join().unwrap();
        writing.join().unwrap();
    }
}

/// Each statement of a PRAGMA reads what those before it wrote, in every database.
#[test]
fn the_statements_of_a_pragma_function_see_what_those_before_wrote() {
    let statements = "INSERT INTO b SELECT i + 1 FROM one.a; INSERT INTO one.a VALUES (5); \
                      SELECT count(*) FROM memory.main.b, one.a";
    let (_database, mut connection) = two_databases();
    register(&connection, "writes_twice", statements);
    assert_eq!(value(&mut connection, "PRAGMA writes_twice"), "4");
    let (_database, mut connection) = two_databases();
    register(&connection, "writes_twice", statements);
    let prepared = connection.prepare("PRAGMA writes_twice").unwrap();
    let result = connection.execute_prepared(&prepared, &[]).unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "4");
}

/// So does each of several statements that are run at once, and one that another connection's commit comes before.
#[test]
fn several_statements_at_once_see_what_those_before_wrote() {
    let statements = "INSERT INTO b SELECT i + 1 FROM one.a; INSERT INTO one.a VALUES (5); \
                      SELECT count(*) FROM memory.main.b, one.a";
    let (_database, mut connection) = two_databases();
    assert_eq!(value(&mut connection, statements), "4");
    let (database, mut connection) = two_databases();
    let mut rows = 0;
    connection
        .query_stream(&statements.replace("count(*)", "*"), &mut |item| {
            if let StreamItem::Chunk(chunk) = item {
                rows += chunk.len();
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(rows, 4);
    run(&mut ClientContext::new(database), "INSERT INTO one.a VALUES (6)");
    assert_eq!(value(&mut connection, "SELECT count(*) FROM memory.main.b, one.a"), "6");
}
