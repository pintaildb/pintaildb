//! The native format of plan fragments (`planner/fragment.rs`): with verification on, each plan is written, read back
//! (its tables found in the catalog, its functions in the registry), written again to the same bytes, and the plan
//! read back is what runs, with the same rows as the plan itself; a plan the format cannot hold yet runs as it is.

use pintaildb::{Connection, Database, Error, ErrorKind};
use pintaildb_common::interrupt::InterruptState;
use pintaildb_core::execution::exchange::forced::{JoinStrategy, with_forced_join_strategy, with_forced_partitions};
use pintaildb_core::execution::exchange::workers::{LocalWorkers, Ran, Reports, Work, Workers};
use pintaildb_core::execution::exchange::{ExchangeId, ExchangeTransport};
use pintaildb_core::planner::fragment::{take_counts, with_verification};
use pintaildb_core::planner::logical::{ExchangePartitioning, LogicalOperator};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

/// The rows of `sql` with and without verification, which must be the same, and whether its plan was read back.
fn check(connection: &mut Connection, sql: &str) -> bool {
    let expected = rows(connection, sql);
    take_counts();
    let read = with_verification(|| rows(connection, sql));
    let (ok, unsupported) = take_counts();
    assert_eq!(read, expected, "{sql}");
    assert_eq!(ok + unsupported, 1, "{sql}: one plan");
    ok == 1
}

const READ_BACK: &[&str] = &[
    "SELECT * FROM t",
    "SELECT id, v * 2 + 1, upper(s) FROM t WHERE v > 3 AND s LIKE 'a%'",
    "SELECT g, count(*), sum(v), avg(v), min(s), max(d) FROM t GROUP BY g",
    "SELECT g, count(DISTINCT v) FILTER (WHERE v > 2) FROM t GROUP BY ALL",
    "SELECT * FROM t ORDER BY v DESC, id LIMIT 5 OFFSET 2",
    "SELECT DISTINCT g FROM t",
    "SELECT a.id, b.s FROM t a JOIN t b ON a.id = b.g WHERE a.v BETWEEN 2 AND 8",
    "SELECT a.id FROM t a LEFT JOIN t b ON a.id = b.v AND a.g < b.g",
    "SELECT id FROM t WHERE g IN (SELECT v FROM t WHERE v < 3)",
    "SELECT id, CASE WHEN v < 3 THEN 'low' WHEN v < 7 THEN 'mid' ELSE 'high' END FROM t",
    "SELECT CAST(v AS VARCHAR) || s, d + INTERVAL 1 DAY FROM t",
    "SELECT g FROM t UNION SELECT v FROM t",
    "SELECT g FROM t EXCEPT SELECT v FROM t",
    "SELECT 42, 'x'",
    "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) v(x, y)",
    "SELECT * FROM range(10) r(i) WHERE i % 3 = 0",
    "SELECT id, sum(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t",
    "WITH c AS MATERIALIZED (SELECT g, sum(v) s FROM t GROUP BY g) SELECT * FROM c a JOIN c b USING (g)",
    "SELECT id, (SELECT max(v) FROM t b WHERE b.g = a.g) FROM t a",
    "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r WHERE i < 5) SELECT * FROM r",
    // functions whose binder makes their callback from their arguments, bound again when read
    "SELECT {'a': id, 'b': s}.b, struct_pack(x := id, y := s) FROM t",
    "SELECT date_part('year', d), date_trunc('month', d), time_bucket(INTERVAL 7 DAY, d) FROM t",
    "SELECT [id, v][2], list_sort([v, g, id]), length(s), contains(s, 'a'), [v, g, id][1:2] FROM t",
    // DECIMAL arithmetic, which resolves to other types when its resolved types are resolved again: with an overflow
    // check (the wide ones, the product of two DECIMAL(15,2)) and without
    "SELECT sum(p * (1 - x)), sum(p * (1 - x) * (1 + x)), sum(x * x), sum(p * p) FROM m",
    "SELECT p + x, p - x, x - 1, p % x, -p, wide + p, wide - 1, wide * 2, p * id FROM m WHERE p * x > 1",
    // an aggregate's state, whose type names the overload it was resolved to
    "SELECT finalize(sum(id) EXPORT_STATE), finalize(list(g ORDER BY g) EXPORT_STATE) FROM t",
];

#[test]
fn plans_read_back_from_their_fragments_give_the_same_rows() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i AS id, i % 4 AS g, i % 10 AS v, chr(97 + i % 5) || i AS s, \
             DATE '2026-01-01' + i::INTEGER AS d FROM range(200) r(i)",
        )
        .unwrap();
    connection
        .query(
            "CREATE TABLE m AS SELECT i AS id, (i * 1.37)::DECIMAL(15,2) AS p, (i % 10 / 100 + 0.01)::DECIMAL(15,2) AS x, \
             (i * 1000003)::DECIMAL(38,2) AS wide FROM range(200) r(i)",
        )
        .unwrap();
    let not_read: Vec<&str> = READ_BACK
        .iter()
        .copied()
        .filter(|sql| !check(&mut connection, sql))
        .collect();
    assert!(not_read.is_empty(), "plans the format could not hold: {not_read:#?}");
}

#[test]
fn file_scans_read_back_from_their_fragments() {
    let dir = std::env::temp_dir().join(format!("pintaildb-plan-fragment-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("CREATE TABLE t AS SELECT i AS id, i % 4 AS g, chr(97 + i % 5) || i AS s FROM range(300) r(i)")
        .unwrap();
    for (part, low, high) in [(1, 0, 150), (2, 150, 300)] {
        for format in ["parquet", "csv", "json"] {
            let file = path(&format!("part{part}.{format}"));
            connection
                .query(&format!(
                    "COPY (SELECT * FROM t WHERE id >= {low} AND id < {high}) TO '{file}' (FORMAT {format})"
                ))
                .unwrap();
        }
    }
    let glob = |format: &str| path(&format!("part*.{format}"));
    let queries = [
        format!("SELECT * FROM read_parquet('{}')", glob("parquet")),
        format!(
            "SELECT g, count(*), max(s) FROM '{}' WHERE id > 20 GROUP BY g",
            glob("parquet")
        ),
        format!(
            "SELECT id, filename LIKE '%part2%' FROM read_parquet('{}', filename = true) WHERE g = 1",
            glob("parquet")
        ),
        format!("SELECT * FROM read_csv('{}') WHERE s LIKE 'b%'", glob("csv")),
        format!(
            "SELECT g, sum(id) FROM read_csv_auto('{}', union_by_name = true) GROUP BY g",
            glob("csv")
        ),
        format!(
            "SELECT id, s FROM read_json('{}') ORDER BY id DESC LIMIT 7",
            glob("json")
        ),
        format!(
            "SELECT p.id, c.s FROM '{}' p JOIN read_csv('{}') c USING (id) WHERE p.g = 2",
            glob("parquet"),
            glob("csv")
        ),
    ];
    let not_read: Vec<&String> = queries.iter().filter(|sql| !check(&mut connection, sql)).collect();
    std::fs::remove_dir_all(&dir).ok();
    assert!(not_read.is_empty(), "plans the format could not hold: {not_read:#?}");
}

#[test]
fn fragments_cut_at_exchanges_run_from_their_envelopes() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i AS id, i % 7 AS g, i % 13 AS v, 'x' || (i % 11) AS s \
             FROM range(30000) r(i)",
        )
        .unwrap();
    let queries = [
        "SELECT g, count(*), sum(v), max(s) FROM t GROUP BY g",
        "SELECT a.g, count(*) FROM t a JOIN t b ON a.id = b.v GROUP BY a.g",
        "SELECT v, count(DISTINCT g) FROM t WHERE id % 3 = 0 GROUP BY v",
        "SELECT s, avg(v) FROM t WHERE g IN (1, 2) GROUP BY s",
    ];
    for strategy in [JoinStrategy::Partitioned, JoinStrategy::Broadcast] {
        for sql in queries {
            let expected = rows(&mut connection, sql);
            take_counts();
            let read = with_forced_join_strategy(strategy, || {
                with_forced_partitions(Some(3), || with_verification(|| rows(&mut connection, sql)))
            });
            let (ok, unsupported) = take_counts();
            assert_eq!(read, expected, "{sql}");
            // the plan, before the distributed planner cut it, and each copy of each fragment of the cut
            assert_eq!(unsupported, 0, "{sql}");
            assert!(ok >= 4, "{sql}: {ok} plans and envelopes read back");
        }
    }
}

#[test]
fn workers_run_the_envelopes_they_are_sent() {
    use pintaildb_core::execution::exchange::workers::Workers;
    use std::sync::Arc;
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i AS id, i % 7 AS g, i % 13 AS v, 'x' || (i % 11) AS s, \
             to_timestamp(1699999200 + i * 3600) AS ts FROM range(30000) r(i)",
        )
        .unwrap();
    connection.query("LOAD icu").unwrap();
    connection.query("SET TimeZone = 'Asia/Kolkata'").unwrap();
    // instants on whole hours of UTC, at half past in Kolkata
    assert_eq!(
        rows(&mut connection, "SELECT DISTINCT minute(ts) FROM t"),
        vec![vec!["30".to_string()]]
    );
    let workers = Arc::new(database.local_workers(2, 2));
    let queries = [
        "SELECT g, count(*), sum(v), max(s) FROM t GROUP BY g",
        "SELECT a.g, count(*) FROM t a JOIN t b ON a.id = b.v GROUP BY a.g",
        "SELECT s, avg(v) FROM t WHERE g IN (1, 2) GROUP BY s",
        // the session's time zone goes with the envelope
        "SELECT minute(ts) AS m, count(*) FROM t GROUP BY m",
    ];
    for sql in queries {
        let expected = with_forced_partitions(Some(3), || rows(&mut connection, sql));
        let sent = workers.envelopes_sent();
        connection.set_workers(Some(Arc::clone(&workers) as Arc<dyn Workers>));
        let run = with_forced_partitions(Some(3), || rows(&mut connection, sql));
        connection.set_workers(None);
        assert_eq!(run, expected, "{sql}");
        assert!(workers.envelopes_sent() > sent, "{sql}: the workers ran its fragments");
    }
    // a table changed in the open transaction is not the one the workers find: that cut runs here, and sees the change
    connection.set_workers(Some(Arc::clone(&workers) as Arc<dyn Workers>));
    connection.query("BEGIN").unwrap();
    connection
        .query("INSERT INTO t (id, g, v, s) SELECT i, 100, 1, 'y' FROM range(500) r(i)")
        .unwrap();
    let sent = workers.envelopes_sent();
    let in_transaction = with_forced_partitions(Some(3), || {
        rows(&mut connection, "SELECT count(*) FROM t WHERE g = 100")
    });
    assert_eq!(in_transaction, vec![vec!["500".to_string()]]);
    assert_eq!(workers.envelopes_sent(), sent);
    connection.query("COMMIT").unwrap();
}

/// Fragments that read rows the plan around them makes (a CTE's, a delim join's) go to the workers once those rows are
/// there, with them, unless they are many: then they run in this process.
#[test]
fn workers_get_the_shared_rows_their_fragments_read() {
    use pintaildb_core::execution::exchange::workers::Workers;
    use std::sync::Arc;
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(
            "CREATE TABLE t AS SELECT i AS id, i % 7 AS g, i % 13 AS v, \
             CASE WHEN i % 5 = 0 THEN NULL ELSE 'a longer name ' || (i % 11) END AS s FROM range(30000) r(i)",
        )
        .unwrap();
    let workers = Arc::new(database.local_workers(2, 2));
    let queries = [
        // the aggregate reads the rows of a CTE, which another part of the plan reads too
        (
            "WITH c AS MATERIALIZED (SELECT s, v, count(*) AS n FROM t GROUP BY s, v) \
             SELECT c.s, sum(c.n), max(m.most) FROM c, (SELECT max(n) AS most FROM c) m GROUP BY c.s",
            true,
        ),
        // the subquery reads the distinct values of the delim join above it
        (
            "SELECT g, count(*) FROM t WHERE id > (SELECT avg(u.id) FROM t u WHERE u.v = t.v AND u.g < 3) GROUP BY g",
            true,
        ),
        // no rows
        (
            "WITH c AS MATERIALIZED (SELECT s, v FROM t WHERE id < 0) SELECT v, count(s) FROM c GROUP BY v",
            true,
        ),
        // more values than go with a fragment
        (
            "WITH c AS MATERIALIZED (SELECT i, i % 7 AS g FROM range(600000) r(i)) SELECT g, count(*) FROM c GROUP BY g",
            false,
        ),
    ];
    for (sql, all) in queries {
        let mut expected = rows(&mut connection, sql);
        expected.sort();
        let sent = workers.envelopes_sent();
        take_counts();
        connection.set_workers(Some(Arc::clone(&workers) as Arc<dyn Workers>));
        // twice: the second run has exchanges of its own
        for _ in 0..2 {
            let mut run = with_forced_partitions(Some(3), || rows(&mut connection, sql));
            run.sort();
            assert_eq!(run, expected, "{sql}");
        }
        connection.set_workers(None);
        if all {
            assert!(workers.envelopes_sent() > sent, "{sql}: the workers ran its fragments");
            assert_eq!(take_counts().1, 0, "{sql}: every cut can go to the workers");
        }
    }
}

/// A fragment runs on the threads its worker has, or on fewer where the session of its query lowered `threads`: the
/// plan is cut before the query's memory, which knows its threads, is made.
#[test]
fn fragments_run_on_the_threads_of_their_worker() {
    use pintaildb_core::execution::exchange::InMemoryTransport;
    use pintaildb_core::execution::temporary::QueryMemory;
    let database = pintaildb_database::DatabaseInstance::new();
    let mut connection = pintaildb_database::ClientContext::new(Arc::clone(&database));
    connection
        .query("CREATE TABLE t AS SELECT i, i % 7 AS g FROM range(5000) r(i)")
        .unwrap();
    let machine = std::thread::available_parallelism().map_or(1, usize::from);
    // the memory of every fragment that runs, which knows the threads it runs on
    let ran: Arc<Mutex<Vec<Arc<QueryMemory>>>> = Arc::default();
    let workers = (0..2)
        .map(|_| {
            let mut worker = database.fragment_worker(machine + 3);
            let (memory, ran) = (Arc::clone(&worker.memory), Arc::clone(&ran));
            worker.memory = Arc::new(move || {
                let memory = memory();
                ran.lock().unwrap().push(Arc::clone(&memory));
                memory
            });
            worker
        })
        .collect();
    let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
    connection.set_workers(Some(Arc::new(LocalWorkers::new(workers, transport)) as Arc<dyn Workers>));
    let mut threads = |setting: &str| {
        connection.query(setting).unwrap();
        with_forced_partitions(Some(2), || connection.query("SELECT g, count(*) FROM t GROUP BY g")).unwrap();
        let ran = std::mem::take(&mut *ran.lock().unwrap());
        assert!(!ran.is_empty(), "the workers ran the query");
        let mut threads: Vec<usize> = ran.iter().map(|memory| memory.threads()).collect();
        threads.dedup();
        threads
    };
    assert_eq!(threads("RESET threads"), [machine + 3]);
    if machine > 1 {
        assert_eq!(threads("SET threads = 1"), [1]);
    }
}

/// Workers of which one is lost whenever they run a cut, the first `times` times.
#[derive(Debug)]
struct Losing {
    workers: Arc<LocalWorkers>,
    times: usize,
    /// whether one is lost only once the cut gave its rows, rather than before
    late: bool,
    /// whether rows of the gather had been read each time one was lost
    read: Mutex<Vec<bool>>,
    /// how often each cut lost one
    lost: Mutex<HashMap<u64, usize>>,
}

impl Losing {
    fn new(workers: &Arc<LocalWorkers>, times: usize) -> Arc<Self> {
        Arc::new(Self {
            workers: Arc::clone(workers),
            times,
            late: false,
            read: Mutex::default(),
            lost: Mutex::default(),
        })
    }

    fn lose(&self, work: &Work) -> Error {
        let gather = ExchangeId {
            query: work.query,
            exchange: work.gather,
        };
        // its first frame can't be fetched any more once it was read
        let read = self.transport().fetch(gather, 0, 0).is_err();
        self.read.lock().unwrap().push(read);
        for (id, _) in &work.exchanges {
            self.transport().fail(*id, "a worker was lost");
        }
        Error::new(ErrorKind::Connection, "a worker was lost")
    }
}

impl Workers for Losing {
    fn transport(&self) -> Arc<dyn ExchangeTransport> {
        self.workers.transport()
    }

    fn can_run(&self, plan: &LogicalOperator) -> bool {
        self.workers.can_run(plan)
    }

    fn byte_cap(&self, partitioning: &ExchangePartitioning) -> usize {
        self.workers.byte_cap(partitioning)
    }

    fn run(&self, work: &Work, interrupt: InterruptState, reports: Option<&Reports>) -> pintaildb::Result<Ran> {
        let loses = {
            let mut lost = self.lost.lock().unwrap();
            let lost = lost.entry(work.query).or_default();
            let loses = *lost < self.times;
            *lost += usize::from(loses);
            loses
        };
        if loses && !self.late {
            return Err(self.lose(work));
        }
        let ran = self.workers.run(work, interrupt, reports)?;
        if loses { Err(self.lose(work)) } else { Ok(ran) }
    }
}

/// A cut that loses a worker runs again, but once only, and not for another error.
#[test]
fn a_cut_that_loses_a_worker_runs_again_once() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let workers = Arc::new(database.local_workers(2, 1));
    let sql = "SELECT i % 3 AS g, count(*) FROM range(3000) r(i) GROUP BY g";
    let expected = rows(&mut connection, sql);
    let mut with = |workers: Arc<Losing>, sql: &str| {
        connection.set_workers(Some(workers as Arc<dyn Workers>));
        with_forced_partitions(Some(2), || connection.query(sql).map(|_| rows(&mut connection, sql)))
    };
    assert_eq!(with(Losing::new(&workers, 1), sql).unwrap(), expected);
    let error = with(Losing::new(&workers, 2), sql).unwrap_err();
    assert_eq!(
        (error.kind, &*error.message),
        (ErrorKind::Connection, "a worker was lost")
    );
    let sent = workers.envelopes_sent();
    let wrong = "SELECT i % 3 AS g, sum(CAST('x' || i AS INTEGER)) FROM range(3000) r(i) GROUP BY g";
    let error = with(Losing::new(&workers, 0), wrong).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion, "{error}");
    let once = workers.envelopes_sent() - sent;
    with(Losing::new(&workers, 1), wrong).unwrap_err();
    assert_eq!(workers.envelopes_sent() - sent, 2 * once, "it ran once after the loss");
}

/// Workers that are all gone when a cut comes to run.
#[derive(Debug)]
struct Gone {
    workers: LocalWorkers,
    asked: Mutex<usize>,
}

impl Workers for Gone {
    fn transport(&self) -> Arc<dyn ExchangeTransport> {
        self.workers.transport()
    }

    fn can_run(&self, plan: &LogicalOperator) -> bool {
        self.workers.can_run(plan)
    }

    fn run(&self, _work: &Work, _interrupt: InterruptState, _reports: Option<&Reports>) -> pintaildb::Result<Ran> {
        *self.asked.lock().unwrap() += 1;
        Ok(Ran::Nowhere)
    }
}

/// What no worker is left for runs in the coordinator's process: with the rows and errors, the memory limit, the time
/// zone, the files and the deadline of the query.
#[test]
fn a_cut_without_workers_runs_in_the_coordinators_process() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let file = std::env::temp_dir().join(format!("pintaildb-no-workers-{}.parquet", std::process::id()));
    let at = file.display();
    connection
        .query(&format!(
            "COPY (SELECT i, i % 7 AS g, to_timestamp(1699999200 + i * 3600) AS ts FROM range(50000) r(i)) \
             TO '{at}' (ROW_GROUP_SIZE 5000)"
        ))
        .unwrap();
    connection
        .query("LOAD icu; SET TimeZone = 'Asia/Kolkata'; CREATE TABLE t (g BIGINT, c BIGINT)")
        .unwrap();
    let gone = Arc::new(Gone {
        workers: database.local_workers(2, 1),
        asked: Mutex::default(),
    });
    let mut run = |sql: &str, without: bool| {
        connection.set_workers(without.then(|| Arc::clone(&gone) as Arc<dyn Workers>));
        let before = *gone.asked.lock().unwrap();
        let result = match without {
            true => with_forced_partitions(Some(3), || connection.query(sql)),
            false => connection.query(sql),
        };
        let rows = result.map(|result| {
            let row = |row| (0..result.column_count()).map(move |column| (row, column));
            let mut rows: Vec<String> = (0..result.row_count())
                .map(|at| {
                    row(at)
                        .map(|(row, column)| {
                            result
                                .value(column, row)
                                .try_to_string()
                                .unwrap_or_else(|_| "NULL".into())
                        })
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect();
            rows.sort();
            rows
        });
        assert_eq!(*gone.asked.lock().unwrap() > before, without, "{sql}");
        rows
    };
    for sql in [
        format!("SELECT g, count(*), sum(i) FROM '{at}' GROUP BY g"),
        format!("SELECT minute(ts), hour(ts), count(*) FROM '{at}' GROUP BY ALL"),
        // more rows than the gather holds at once
        "SELECT i, count(*), 'a text of some length ' || i FROM range(200000) r(i) GROUP BY i".to_string(),
        format!("SELECT a.g, count(*) FROM '{at}' a JOIN '{at}' b USING (i) GROUP BY a.g"),
    ] {
        assert!(
            run(&sql, true).unwrap() == run(&sql, false).unwrap(),
            "{sql}: other rows"
        );
    }
    // what writes its rows writes them once
    let groups = format!("SELECT g, count(*) FROM '{at}' GROUP BY g");
    run(&format!("INSERT INTO t {groups}"), true).unwrap();
    assert_eq!(run("FROM t", false), run(&groups, false));
    let wrong = "SELECT i % 3 AS g, sum(CAST('x' || i AS INTEGER)) FROM range(3000) r(i) GROUP BY g";
    assert_eq!(run(wrong, true).unwrap_err().kind, ErrorKind::Conversion);
    // the limits of the session hold
    run("SET memory_limit = '20MB'; SET temp_directory = ''", false).unwrap();
    let large =
        "SELECT i, max('a long text that fills the memory of the query ' || i) FROM range(2000000) r(i) GROUP BY i";
    assert_eq!(run(large, false).unwrap_err().kind, ErrorKind::OutOfMemory);
    assert_eq!(run(large, true).unwrap_err().kind, ErrorKind::OutOfMemory);
    run("RESET memory_limit; SET max_execution_time = 500", false).unwrap();
    let started = std::time::Instant::now();
    let long = "SELECT i % 7 AS g, count(*) FROM range(1000000000000) t(i) GROUP BY g";
    assert_eq!(run(long, true).unwrap_err().kind, ErrorKind::Interrupt);
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    std::fs::remove_file(&file).ok();
}

/// Rows that were handed on can't be taken back, and a second run would give them again, in another order.
#[test]
fn a_cut_that_gave_rows_does_not_run_again() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET max_execution_time = 120000").unwrap();
    let workers = Arc::new(database.local_workers(2, 1));
    // more rows than the gather holds at once, so that some were read when the workers are done
    let sql = "SELECT i, count(*), 'a text of some length ' || i AS s FROM range(200000) r(i) GROUP BY i";
    let run = |connection: &mut Connection, losing: Losing| {
        let sent = workers.envelopes_sent();
        let losing = Arc::new(losing);
        connection.set_workers(Some(Arc::clone(&losing) as Arc<dyn Workers>));
        let result = with_forced_partitions(Some(2), || connection.query(sql));
        let read = losing.read.lock().unwrap().clone();
        (
            result.map(|result| result.row_count()),
            workers.envelopes_sent() - sent,
            read,
        )
    };
    let losing = |times: usize| Losing {
        workers: Arc::clone(&workers),
        times,
        late: true,
        read: Mutex::default(),
        lost: Mutex::default(),
    };
    let (rows, once, read) = run(&mut connection, losing(0));
    assert_eq!(rows.unwrap(), 200_000);
    assert!(once > 0 && read.is_empty(), "the workers ran it, and none was lost");
    let (result, sent, read) = run(&mut connection, losing(1));
    assert_eq!(read, [true], "one was lost, after rows were read");
    assert_eq!(result.unwrap_err().kind, ErrorKind::Connection);
    assert_eq!(sent, once, "it did not run again");
}

/// Only the cut runs again, not its statement: what others of the statement's cuts gave, what it wrote and what a
/// sequence counted stay as they are, once.
#[test]
fn a_statement_with_effects_has_them_once_when_its_cuts_run_again() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let file = std::env::temp_dir().join(format!("pintaildb-lost-copy-{}.csv", std::process::id()));
    connection.query("CREATE TABLE t (g BIGINT, c BIGINT)").unwrap();
    connection.query("CREATE SEQUENCE s").unwrap();
    // three cuts, the later of which lose their workers once the rows of those before are written
    let groups =
        |copy: usize| format!("SELECT {copy} * 10 + i % 3 AS g, count(*) AS c FROM range(3000) r(i) GROUP BY ALL");
    let all = format!("{} UNION ALL {} UNION ALL {}", groups(0), groups(1), groups(2));
    let expected = rows(&mut connection, &all);
    assert_eq!(expected.len(), 9);
    let workers = Arc::new(database.local_workers(2, 1));
    let mut lose = |sql: &str| {
        let losing = Losing::new(&workers, 1);
        connection.set_workers(Some(Arc::clone(&losing) as Arc<dyn Workers>));
        with_forced_partitions(Some(2), || connection.query(sql)).unwrap();
        connection.set_workers(None);
        losing.lost.lock().unwrap().len()
    };
    assert!(lose(&format!("INSERT INTO t {all}")) > 0);
    assert!(lose(&format!("COPY ({all}) TO '{}' (HEADER)", file.display())) > 0);
    assert!(
        lose(&format!(
            "CREATE TABLE numbered AS SELECT nextval('s') AS n, g FROM ({all})"
        )) > 0
    );
    assert_eq!(rows(&mut connection, "FROM t"), expected);
    assert_eq!(rows(&mut connection, &format!("FROM '{}'", file.display())), expected);
    assert_eq!(
        rows(
            &mut connection,
            "SELECT count(*), min(n), max(n), nextval('s') FROM numbered"
        ),
        [["9", "1", "9", "10"]]
    );
    std::fs::remove_file(&file).ok();
}

/// TPC-H over Parquet files, as a cluster runs it: the workers run fragments of every query, with the rows it has
/// without them, also when each cut of it loses a worker at first.
#[test]
fn workers_run_every_query_of_tpch() {
    let dir = std::env::temp_dir().join(format!("pintaildb-tpch-workers-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("CALL dbgen(sf = 0.01)").unwrap();
    for table in [
        "customer", "lineitem", "nation", "orders", "part", "partsupp", "region", "supplier",
    ] {
        let file = dir.join(format!("{table}.parquet")).to_string_lossy().into_owned();
        for sql in [
            format!("COPY {table} TO '{file}' (FORMAT parquet)"),
            format!("DROP TABLE {table}"),
            format!("CREATE VIEW {table} AS SELECT * FROM '{file}'"),
        ] {
            connection.query(&sql).unwrap();
        }
    }
    let queries = connection
        .query("SELECT query FROM tpch_queries() ORDER BY query_nr")
        .unwrap();
    let queries: Vec<String> = (0..queries.row_count())
        .map(|row| queries.value(0, row).try_to_string().unwrap())
        .collect();
    assert_eq!(queries.len(), 22);
    let workers = Arc::new(database.local_workers(3, 2));
    let mut stayed = Vec::new();
    // the queries of which this process ran a part itself
    let mut parts = std::collections::BTreeSet::new();
    for strategy in [JoinStrategy::Broadcast, JoinStrategy::Partitioned] {
        for (number, sql) in (1..).zip(&queries) {
            let expected = rows(&mut connection, sql);
            let sent = workers.envelopes_sent();
            take_counts();
            connection.set_workers(Some(match strategy {
                JoinStrategy::Broadcast => Losing::new(&workers, 1) as Arc<dyn Workers>,
                _ => Arc::clone(&workers) as Arc<dyn Workers>,
            }));
            let run = with_forced_join_strategy(strategy, || {
                with_forced_partitions(Some(3), || rows(&mut connection, sql))
            });
            connection.set_workers(None);
            assert_eq!(run, expected, "query {number}, {strategy:?}");
            if workers.envelopes_sent() == sent {
                stayed.push((number, strategy));
            }
            if take_counts().1 > 0 {
                parts.insert(number);
            }
        }
    }
    std::fs::remove_dir_all(&dir).ok();
    assert!(stayed.is_empty(), "queries the workers did not run: {stayed:?}");
    // those with a delim join below an exchange: its fragment makes the rows that the gathers in it read
    assert_eq!(parts, [17, 20, 21].into(), "queries the workers ran in part");
}

#[test]
fn a_plan_the_format_cannot_hold_runs_as_it_is() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("CREATE SEQUENCE seq").unwrap();
    connection.query("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    // a sequence is state of the process: the plan is not written, and runs
    take_counts();
    with_verification(|| connection.query("SELECT nextval('seq') FROM t").unwrap());
    assert_eq!(take_counts(), (0, 1));
    // so are writes
    with_verification(|| connection.query("INSERT INTO t VALUES (2)").unwrap());
    assert_eq!(take_counts(), (0, 1));
    assert_eq!(
        rows(&mut connection, "SELECT count(*) FROM t"),
        vec![vec!["2".to_string()]]
    );
}

/// What `EXPLAIN ANALYZE` shows counts each row once: also where a cut ran again because a worker was lost, and where no
/// worker was left and it ran in the coordinator's process.
#[test]
fn a_profile_counts_the_rows_of_a_cut_once() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let sql = "EXPLAIN ANALYZE SELECT i % 3 AS g, count(*) FROM range(3000) r(i) GROUP BY g";
    let mut counted = |workers: Option<Arc<dyn Workers>>| {
        connection.set_workers(workers);
        let plan = with_forced_partitions(Some(2), || rows(&mut connection, sql))
            .concat()
            .join("\n");
        let lines = plan
            .lines()
            .map(|line| line.trim_matches(|c: char| !c.is_alphanumeric()));
        let rows: Vec<String> = lines
            .filter(|line| line.ends_with(" rows"))
            .map(str::to_string)
            .collect();
        assert!(rows.contains(&"3,000 rows".to_string()), "{plan}");
        assert!(!plan.contains("not counted"), "{plan}");
        rows
    };
    let expected = counted(None);
    let workers = Arc::new(database.local_workers(2, 1));
    assert_eq!(counted(Some(Arc::clone(&workers) as Arc<dyn Workers>)), expected);
    assert_eq!(counted(Some(Losing::new(&workers, 1))), expected);
    let gone = Gone {
        workers: database.local_workers(1, 1),
        asked: Mutex::default(),
    };
    assert_eq!(counted(Some(Arc::new(gone))), expected);
}
