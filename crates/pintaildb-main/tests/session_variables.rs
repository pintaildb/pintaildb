//! Session variables belong to one connection: setting one does not wait on what other
//! connections of the same database are doing.

use pintaildb_main::{ClientContext, DatabaseInstance};
use std::sync::mpsc;
use std::time::Duration;

/// `SET VARIABLE` on one connection while another connection's streamed result is paused halfway,
/// as a notebook keeps a result page open: in the C++ baseline the set does not wait for that result to end.
#[test]
fn set_variable_does_not_wait_on_a_paused_stream() {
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
            let mut context = ClientContext::new(db);
            let result = (|| {
                context.query("SET VARIABLE x = (SELECT max(i) FROM t)")?;
                context.query("SELECT getvariable('x')")?.value(0, 0).try_to_string()
            })();
            context.query("RESET VARIABLE x").unwrap();
            let _ = done.send(result);
        }
    });
    let result = is_done.recv_timeout(Duration::from_secs(5));
    release.send(()).unwrap();
    streaming.join().unwrap().unwrap();
    assert_eq!(
        result
            .expect("SET VARIABLE waited on the other connection's stream")
            .unwrap(),
        "9"
    );
}
