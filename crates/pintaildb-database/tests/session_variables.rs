//! Session variables belong to one connection, and settings to no database's rows: setting one does not wait on what
//! other connections of the same database are doing.

use pintaildb_common::Result;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::sync::mpsc;
use std::time::Duration;

/// Runs `work` on a connection of its own while another connection's streamed result is paused halfway, as a notebook
/// keeps a result page open: in the C++ baseline it does not wait for that result to end. What `work` gave.
fn beside_a_paused_stream(work: impl FnOnce(&mut ClientContext) -> Result<String> + Send + 'static) -> String {
    let db = DatabaseInstance::new();
    ClientContext::new(db.clone())
        .query("CREATE TABLE t AS SELECT range AS i FROM range(10)")
        .unwrap();
    let (paused, is_paused) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let streaming = std::thread::spawn({
        let db = db.clone();
        move || {
            let mut context = ClientContext::new(db);
            let mut first = true;
            context.query_stream("SELECT * FROM range(1000000)", &mut |_| {
                if std::mem::take(&mut first) {
                    paused.send(()).unwrap();
                    // the reader looks at the first page, and waits
                    let _ = released.recv_timeout(Duration::from_secs(30));
                }
                Ok(())
            })
        }
    });
    is_paused.recv_timeout(Duration::from_secs(30)).unwrap();

    let (done, is_done) = mpsc::channel();
    std::thread::spawn({
        let db = db.clone();
        move || {
            let _ = done.send(work(&mut ClientContext::new(db)));
        }
    });
    let result = is_done.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    streaming.join().unwrap().unwrap();
    result
        .expect("the statements waited on the other connection's stream")
        .unwrap()
}

#[test]
fn set_variable_does_not_wait_on_a_paused_stream() {
    let max = beside_a_paused_stream(|context| {
        context.query("SET VARIABLE x = (SELECT max(i) FROM t)")?;
        let max = context.query("SELECT getvariable('x')")?.value(0, 0).try_to_string();
        context.query("RESET VARIABLE x")?;
        max
    });
    assert_eq!(max, "9");
}

/// A setting too, of any scope: `SET threads = 4` as the first thing a connection does waited for the whole result of
/// another one, and a program that reads two results in turn (two cursors of Python) never got further.
#[test]
fn a_setting_does_not_wait_on_a_paused_stream() {
    let seen = beside_a_paused_stream(|context| {
        for sql in [
            "SET threads = 3",
            "SET GLOBAL default_null_order = 'nulls_first'",
            "SET SESSION errors_as_json = true",
            "RESET errors_as_json",
            "SET schema = 'main'",
            "PRAGMA enable_progress_bar = false",
            "SET enable_logging = true",
            "RESET enable_logging",
        ] {
            context.query(sql)?;
        }
        context
            .query("SELECT current_setting('threads') || ' ' || current_setting('default_null_order') || ' ' || max(i) FROM t")?
            .value(0, 0)
            .try_to_string()
    });
    assert_eq!(seen.to_lowercase(), "3 nulls_first 9");
}
