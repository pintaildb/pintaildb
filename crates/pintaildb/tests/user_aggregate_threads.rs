//! User-defined aggregates that say more about their states: those that give the same in any order take their rows on all
//! threads, and what their states take counts towards the memory limit.

use pintaildb::udf::*;
use pintaildb::{Connection, DataChunk, Database, ErrorKind, LogicalType, Result, Value};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const ROWS: usize = 600_000;

/// What the states of an aggregate were seen to do.
#[derive(Default)]
struct Seen {
    /// how many were made
    states: AtomicUsize,
    /// what those that are there take now, and the most they took
    bytes: AtomicUsize,
    peak: AtomicUsize,
}

/// `sum` of BIGINTs, whose states take `first` bytes from their first row on, and `each` more with every row.
struct Heavy {
    any_order: bool,
    first: usize,
    each: usize,
    seen: Arc<Seen>,
}

struct HeavyState {
    sum: i64,
    taken: usize,
    seen: Arc<Seen>,
}

impl HeavyState {
    fn take(&mut self, bytes: usize) {
        self.taken += bytes;
        let now = self.seen.bytes.fetch_add(bytes, Ordering::SeqCst) + bytes;
        self.seen.peak.fetch_max(now, Ordering::SeqCst);
    }
}

impl Drop for HeavyState {
    fn drop(&mut self) {
        self.seen.bytes.fetch_sub(self.taken, Ordering::SeqCst);
    }
}

fn heavy(state: &mut UdfState) -> &mut HeavyState {
    state.downcast_mut().unwrap()
}

impl AggregateUdf for Heavy {
    fn new_state(&self) -> Result<UdfState> {
        self.seen.states.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(HeavyState {
            sum: 0,
            taken: 0,
            seen: Arc::clone(&self.seen),
        }))
    }
    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        for (&value, &state) in input.column(0).data::<i64>().iter().zip(rows) {
            assert_ne!(value, -13, "a value the aggregate does not take");
            let state = heavy(states[state]);
            state.sum += value;
            let first = if state.taken == 0 { self.first } else { 0 };
            state.take(first + self.each);
        }
        Ok(())
    }
    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (heavy(source), heavy(target));
            target.sum += source.sum;
            if target.taken == 0 && source.taken > 0 {
                target.take(self.first);
            }
        }
        Ok(())
    }
    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (state, slot) in states.iter_mut().zip(result.data_mut::<i64>()) {
            *slot = heavy(state).sum;
        }
        Ok(())
    }
    fn order_independent(&self) -> bool {
        self.any_order
    }
    fn state_bytes(&self, state: &UdfState) -> usize {
        state.downcast_ref::<HeavyState>().unwrap().taken
    }
}

/// A connection with 4 threads, the table `t` of [`ROWS`] rows, and the aggregate `heavy`.
fn connect(any_order: bool, first: usize, each: usize) -> (Connection, Arc<Seen>) {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let seen = Arc::new(Seen::default());
    let function = Heavy {
        any_order,
        first,
        each,
        seen: Arc::clone(&seen),
    };
    let function = user_aggregate_function(
        "heavy",
        vec![LogicalType::BIGINT],
        LogicalType::BIGINT,
        Arc::new(function),
    );
    connection
        .register_aggregate_functions(user_aggregate_set("heavy", vec![function]))
        .unwrap();
    connection.query("SET threads = 4").unwrap();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, (i * 7919) % 2000 AS g FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    (connection, seen)
}

fn held(connection: &mut Connection) -> Value {
    let sql = "SELECT memory_usage_bytes FROM pintaildb_memory() WHERE tag = 'HASH_TABLE'";
    connection.query(sql).unwrap().value(0, 0)
}

#[test]
fn threads_take_the_rows_of_an_aggregate_in_any_order() {
    let sum = Value::bigint((ROWS * (ROWS - 1) / 2) as i64);
    for any_order in [true, false] {
        let (mut connection, seen) = connect(any_order, 0, 0);
        let result = connection.query("SELECT heavy(i) FROM t").unwrap();
        assert_eq!(result.value(0, 0), sum);
        // without groups, a state for each thread that took rows
        let states = seen.states.load(Ordering::SeqCst);
        assert_eq!(states > 1, any_order, "{states} states");
    }
}

#[test]
fn groups_are_the_same_on_threads() {
    let (mut connection, _) = connect(true, 0, 0);
    // few groups, many groups, a filter, and next to an aggregate that is the engine's own
    for (group, filter) in [("g % 3", "TRUE"), ("g", "TRUE"), ("i // 3", "i % 5 > 0")] {
        let sql = format!(
            "SELECT count(*) FROM (SELECT {group} AS k, heavy(i) FILTER ({filter}) AS a, sum(i) FILTER ({filter}) AS b \
             FROM t GROUP BY k) WHERE a IS DISTINCT FROM coalesce(b, 0)"
        );
        assert_eq!(connection.query(&sql).unwrap().value(0, 0), Value::bigint(0), "{group}");
    }
}

#[test]
fn distinct_and_order_by_in_the_call_are_kept() {
    let (mut connection, _) = connect(true, 0, 0);
    let sql = "SELECT heavy(DISTINCT g), heavy(i ORDER BY i DESC), heavy(i) FILTER (i < 10) FROM t";
    let result = connection.query(sql).unwrap();
    let row: Vec<Value> = (0..3).map(|column| result.value(column, 0)).collect();
    let sum = (ROWS * (ROWS - 1) / 2) as i64;
    assert_eq!(
        row,
        vec![Value::bigint(1999 * 1000), Value::bigint(sum), Value::bigint(45)]
    );
}

/// A function that panics, on whatever thread, ends its query and not the process.
#[test]
fn a_panic_ends_the_query_only() {
    let (mut connection, _) = connect(true, 0, 0);
    // [`Heavy::update`] panics at this value
    connection
        .query("CREATE TABLE bad AS SELECT i FROM t UNION ALL SELECT -13")
        .unwrap();
    for sql in [
        "SELECT heavy(i) FROM bad",
        "SELECT i % 7 AS k, heavy(i) FROM bad GROUP BY k",
    ] {
        connection.query(sql).unwrap_err();
    }
    let mut other = Database::open_in_memory().unwrap().connect().unwrap();
    assert_eq!(other.query("SELECT 1::BIGINT").unwrap().value(0, 0), Value::bigint(1));
}

/// 2000 groups of 256 KB are four times the limit: rows of the groups that have no room go to files.
#[test]
fn many_large_states_stay_near_the_limit() {
    let directory = std::env::temp_dir().join(format!("pintail-user-aggregate-{}", std::process::id()));
    for any_order in [true, false] {
        let (mut connection, seen) = connect(any_order, 256 << 10, 0);
        connection
            .query(&format!("SET temp_directory = '{}'", directory.display()))
            .unwrap();
        connection.query("SET memory_limit = '128MB'").unwrap();
        let sql =
            "SELECT count(*), count(*) FILTER (a <> b) FROM (SELECT g, heavy(i) AS a, sum(i) AS b FROM t GROUP BY g)";
        let result = connection.query(sql).unwrap();
        assert_eq!(result.value(0, 0), Value::bigint(2000));
        assert_eq!(result.value(1, 0), Value::bigint(0));
        let peak = seen.peak.load(Ordering::SeqCst) >> 20;
        assert!(peak < 256, "the states took {peak} MB, on threads: {any_order}");
        assert_eq!(held(&mut connection), Value::bigint(0));
    }
    let _ = std::fs::remove_dir_all(directory);
}

/// States that grow with their rows and have no room are an error, and give back what they took.
#[test]
fn states_past_the_limit_are_an_error() {
    for any_order in [true, false] {
        let (mut connection, seen) = connect(any_order, 0, 1 << 10);
        connection.query("SET memory_limit = '64MB'").unwrap();
        for sql in [
            "SELECT heavy(i) FROM t",
            "SELECT g % 3 AS k, heavy(i) FROM t GROUP BY k",
            // the rows go in at the end, in order
            "SELECT heavy(i ORDER BY i DESC) FROM t",
            "SELECT g % 3 AS k, heavy(i ORDER BY i DESC) FROM t GROUP BY k",
        ] {
            let error = connection.query(sql).unwrap_err();
            assert_eq!(error.kind, ErrorKind::OutOfMemory, "{sql}: {error}");
            assert_eq!(held(&mut connection), Value::bigint(0), "{sql}");
        }
        let peak = seen.peak.load(Ordering::SeqCst) >> 20;
        assert!(peak < 128, "the states took {peak} MB, on threads: {any_order}");
    }
}
