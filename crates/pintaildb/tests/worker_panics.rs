//! A panic in the engine's code fails its query with an internal error, as C++ raises an `InternalException`: the
//! query must not wait forever for the thread that panicked, and the connection and database go on working.

use pintaildb::udf::*;
use pintaildb::{DataChunk, Database, LogicalType, Result};
use pintaildb_common::vector::Vector;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

/// Panics on the row whose value is 1,000,000, and gives each other value back.
struct PanicAt;

struct PanicAtRun;

impl ScalarUdf for PanicAt {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(PanicAtRun))
    }
}

impl ScalarUdfExecutor for PanicAtRun {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let mut input = arguments.column(0).clone();
        input.flatten(arguments.len());
        let values = input.data::<i64>()[..arguments.len()].to_vec();
        let data = result.data_mut::<i64>();
        for (slot, value) in data.iter_mut().zip(values) {
            assert!(value != 1_000_000, "a panic on row 1000000");
            *slot = value;
        }
        Ok(())
    }
}

/// Runs `test` on a thread of its own, and fails if it takes more than a minute: a hang is a failure, not a test
/// that never ends.
fn within_a_minute(test: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        test();
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the test finished within a minute");
}

#[test]
fn a_panic_in_a_worker_fails_the_query() {
    within_a_minute(|| {
        let db = Database::open_in_memory().unwrap();
        let mut con = db.connect().unwrap();
        con.register_scalar_functions(ScalarUdfSet {
            name: "panic_at".to_string(),
            functions: vec![ScalarUdfOverload {
                name: "panic_at".to_string(),
                arguments: vec![LogicalType::BIGINT],
                varargs: None,
                return_type: LogicalType::BIGINT,
                special_handling: false,
                volatile: false,
                function: Arc::new(PanicAt),
            }],
        })
        .unwrap();
        con.query("SET threads = 4").unwrap();
        for _ in 0..3 {
            let error = con
                .query("SELECT sum(panic_at(i)) FROM range(4000000) r(i)")
                .unwrap_err()
                .to_string();
            assert!(error.contains("INTERNAL Error"), "{error}");
            assert!(error.contains("a panic on row 1000000"), "{error}");
            // the connection and its database go on working
            let result = con.query("SELECT sum(panic_at(i)) FROM range(1000) r(i)").unwrap();
            assert_eq!(result.value(0, 0).as_i128(), Some(499_500));
            // a streamed result: its rows come while the query runs, until the panic ends it
            let mut chunks = 0;
            let error = con
                .query_stream("SELECT panic_at(i) FROM range(4000000) r(i)", |_| {
                    chunks += 1;
                    Ok(())
                })
                .unwrap_err()
                .to_string();
            assert!(error.contains("INTERNAL Error"), "{error}");
            assert!(chunks > 0);
        }
        let mut other = db.connect().unwrap();
        assert_eq!(other.query("SELECT count(*) FROM range(10)").unwrap().row_count(), 1);
    });
}
