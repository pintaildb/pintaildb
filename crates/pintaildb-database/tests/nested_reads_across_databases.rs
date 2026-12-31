//! The statements that another statement runs, those of a pragma function and the callbacks of an external resource, over
//! tables of several databases. They run under the lock of the statement that runs them, so they can't start again when
//! another connection writes to a database they read: they wait for some time, and then fail.

use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{ErrorKind, LogicalType, Result, Value};
use pintaildb_core::function::udf::*;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// Another connection writes to `one.a` until it is let go.
fn write_until_released(database: &Arc<DatabaseInstance>) -> (std::thread::JoinHandle<()>, Sender<()>) {
    let (started, is_started) = channel();
    let (release, released) = channel::<()>();
    let hold = Arc::new(Hold(Mutex::new(Some((started, released)))));
    let mut writer = ClientContext::new(database.clone());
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
    writer.user_functions().register_scalar(set).unwrap();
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
    let error = nested(&mut connection).expect_err("somebody writes to it");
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

/// A prepared PRAGMA has the lock of the database when it runs its statements.
#[test]
fn a_pragma_function_that_has_a_lock_fails_when_the_other_database_stays_busy() {
    let (database, mut connection) = two_databases();
    register(&connection, "pairs", "SELECT count(*) FROM memory.main.b, one.a");
    let prepared = connection.prepare("PRAGMA pairs").unwrap();
    let nested = |connection: &mut ClientContext| {
        let result = connection.execute_prepared(&prepared, &[])?;
        result.value(0, 0).try_to_string()
    };
    fails_while_the_other_database_is_busy((database, connection), nested, ErrorKind::Transaction);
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

/// The statements of a PRAGMA that is run directly take the locks they need, as if each were written alone, so one that
/// finds the other database busy waits for it.
#[test]
fn a_pragma_function_without_a_lock_waits_for_the_other_database() {
    let (database, mut connection) = two_databases();
    let statements = "SELECT count(*) FROM memory.main.b, one.a; SELECT 10 + count(*) FROM memory.main.b, one.a";
    register(&connection, "pairs", statements);
    let (writing, release) = write_until_released(&database);
    let releasing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        release.send(()).unwrap();
    });
    assert_eq!(value(&mut connection, "PRAGMA pairs"), "11");
    releasing.join().unwrap();
    writing.join().unwrap();
}

/// Each statement of a PRAGMA reads what those before it wrote, in every database.
#[test]
fn the_statements_of_a_pragma_function_see_what_those_before_wrote() {
    let statements = "INSERT INTO b SELECT i + 1 FROM one.a; INSERT INTO one.a VALUES (5); \
                      SELECT count(*) FROM memory.main.b, one.a";
    let (_database, mut connection) = two_databases();
    register(&connection, "both", statements);
    assert_eq!(value(&mut connection, "PRAGMA both"), "4");
    let (_database, mut connection) = two_databases();
    register(&connection, "both", statements);
    let prepared = connection.prepare("PRAGMA both").unwrap();
    let result = connection.execute_prepared(&prepared, &[]).unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "4");
}

/// The database that a statement names first is not the one whose lock there is.
#[test]
fn a_pragma_function_with_the_lock_of_another_database_fails_when_the_first_stays_busy() {
    let (database, mut connection) = two_databases();
    register(&connection, "pairs", "SELECT count(*) FROM one.a, memory.main.b");
    let prepared = connection.prepare("PRAGMA pairs").unwrap();
    let nested = |connection: &mut ClientContext| {
        let result = connection.execute_prepared(&prepared, &[])?;
        result.value(0, 0).try_to_string()
    };
    fails_while_the_other_database_is_busy((database, connection), nested, ErrorKind::Transaction);
}
