//! `INSERT` of a query on threads: the rows, their order, and the errors are those of one thread, whatever the query
//! reads, also the table that the rows go into.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

/// Rows for five row groups and more, the point from which they are written to blocks while the statement runs.
const ROWS: usize = 640_000;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-insert-queries-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The only value of the result.
fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The number of rows of `t`, a sum of their hashes, and where `in_order`, one that depends on their order too.
fn rows_of(connection: &mut Connection, in_order: bool) -> String {
    let order = if in_order { "sum(hash(t, rowid))" } else { "0" };
    let sql = format!("SELECT count(*)::VARCHAR || ' ' || sum(hash(t))::VARCHAR || ' ' || {order}::VARCHAR FROM t");
    value(connection, &sql)
}

fn setup() -> String {
    format!(
        "CREATE TABLE source AS SELECT i, 'text number ' || i AS s, (i % 7)::INTEGER AS k FROM range({ROWS}) r(i);
         CREATE TABLE small AS SELECT i::INTEGER AS k, 'small ' || i AS name FROM range(2, 12) r(i);
         CREATE SEQUENCE numbers;
         CREATE TABLE t (i BIGINT, s VARCHAR, k INTEGER);
         INSERT INTO t SELECT -1 - i, 'before', 3 FROM range(1000) r(i);"
    )
}

fn open(path: Option<&Path>, threads: usize) -> Connection {
    let database = match path {
        Some(path) => Database::open(path, false),
        None => Database::open_in_memory(),
    };
    let mut connection = database.unwrap().connect().unwrap();
    run(&mut connection, &format!("SET threads = {threads}"));
    run(&mut connection, &setup());
    connection
}

/// Each of `statements` on its own, after [`setup`], on one thread and on eight, in a file and in memory, and in the
/// file once more after it is opened again: whether the order of the rows is given too, and the statement.
fn same_as_one_thread(name: &str, statements: &[(bool, &str)]) {
    let folder = Folder::new(name);
    let start = folder.0.join("start.db");
    run(&mut open(Some(&start), 8), "CHECKPOINT");
    for (at, (in_order, sql)) in statements.iter().enumerate() {
        let mut found = Vec::new();
        for threads in [1, 8] {
            let path = folder.0.join(format!("{at}-{threads}.db"));
            std::fs::copy(&start, &path).unwrap();
            let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
            run(&mut connection, &format!("SET threads = {threads}"));
            run(&mut connection, sql);
            found.push(rows_of(&mut connection, *in_order));
            drop(connection);
            let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
            found.push(rows_of(&mut connection, *in_order));
            drop(connection);
            std::fs::remove_file(&path).unwrap();
        }
        assert!(found.iter().all(|rows| *rows == found[0]), "{sql}: {found:?}");
        assert_ne!(found[0].split(' ').next(), Some("1000"), "{sql}");
        let mut memory = open(None, 8);
        run(&mut memory, sql);
        assert_eq!(rows_of(&mut memory, *in_order), found[0], "in memory: {sql}");
    }
}

#[test]
fn queries_that_keep_the_order() {
    let range = format!("INSERT INTO t SELECT i, 'x' || i, i % 5 FROM range({ROWS}) r(i)");
    let statements = [
        (true, range.as_str()),
        (true, "INSERT INTO t SELECT * FROM source"),
        (true, "INSERT INTO t (k, i) SELECT k, i FROM source WHERE i % 11 <> 3"),
        (true, "INSERT INTO t SELECT * FROM source ORDER BY k, i DESC"),
        (true, "INSERT INTO t SELECT * FROM source LIMIT 300000 OFFSET 1234"),
        (true, "INSERT INTO t SELECT i, s, unnest([k, k + 1]) FROM source"),
        (
            true,
            "INSERT INTO t SELECT i, s, k FROM source UNION ALL SELECT i, 'again', k FROM source WHERE k > 2",
        ),
        (
            true,
            "INSERT INTO t WITH c AS MATERIALIZED (SELECT i, s, k FROM source WHERE k < 5) \
             SELECT * FROM c UNION ALL SELECT i, s, -1 FROM c",
        ),
        (true, "INSERT INTO t SELECT * FROM source ORDER BY s LIMIT 250000"),
        (true, "INSERT INTO t SELECT * FROM source WHERE k = 3 LIMIT 50000"),
        // what gives another value each time does so in the order of the rows
        (
            true,
            "INSERT INTO t SELECT i, s, k FROM source WHERE nextval('numbers') % 3 = 0",
        ),
        (true, "INSERT INTO t SELECT nextval('numbers'), s, k FROM source"),
        (true, "INSERT INTO t VALUES (1, 'one', 1), (2, NULL, 2)"),
    ];
    same_as_one_thread("order", &statements);
}

#[test]
fn queries_whose_order_is_open() {
    let statements = [
        (
            false,
            "INSERT INTO t SELECT i, name, k FROM source JOIN small USING (k)",
        ),
        (
            false,
            "INSERT INTO t SELECT i, name, k FROM source LEFT JOIN small USING (k)",
        ),
        // the rows of both sides that nothing matched come from a pipeline of their own
        (
            false,
            "INSERT INTO t SELECT i, name, k FROM source FULL JOIN small USING (k)",
        ),
        (
            false,
            "INSERT INTO t SELECT a.i, b.s, b.k FROM (SELECT * FROM source WHERE i < 100000) a \
             RIGHT JOIN source b ON a.i = b.i",
        ),
        (
            false,
            "INSERT INTO t SELECT i % 300000, max(s), min(k) FROM source GROUP BY ALL",
        ),
        (
            false,
            "INSERT INTO t SELECT i, s, row_number() OVER (PARTITION BY k ORDER BY i) FROM source",
        ),
        (false, "INSERT INTO t SELECT DISTINCT i // 2, 'pair', k FROM source"),
    ];
    same_as_one_thread("open", &statements);
}

/// Rows from the table itself are those from before the statement, wherever the query reads them.
#[test]
fn queries_that_read_the_table_itself() {
    let folder = Folder::new("self");
    for threads in [1, 8] {
        let mut connection = open(Some(&folder.0.join(format!("{threads}.db"))), threads);
        run(&mut connection, "INSERT INTO t SELECT * FROM source");
        let rows = ROWS + 1000;
        let all = |k: &str| format!("SELECT count(*) || ' ' || sum(i) FROM t WHERE k = {k}");
        let sum = ROWS * (ROWS - 1) / 2 - 1000 * 1001 / 2;
        let source_sum = ROWS * (ROWS - 1) / 2;
        for (sql, expected) in [
            ("SELECT i, s, 99 FROM t", format!("{rows} {sum}")),
            (
                "SELECT i, s, 99 FROM t UNION ALL SELECT i, s, 99 FROM t",
                format!("{} {}", 2 * rows, 2 * sum),
            ),
            (
                "SELECT i, s, 99 FROM source UNION ALL SELECT i, s, 99 FROM t",
                format!("{} {}", ROWS + rows, source_sum + sum),
            ),
            (
                "SELECT i, s, CASE WHEN i < 600000 OR (SELECT count(*) FROM t) = 641000 THEN 99 END FROM source",
                format!("{ROWS} {source_sum}"),
            ),
            (
                "SELECT source.i, s, 99 FROM source JOIN (SELECT count(*) AS n FROM t) c ON c.n = 641000",
                format!("{ROWS} {source_sum}"),
            ),
            (
                "SELECT i, s, 99 FROM source LIMIT (SELECT count(*) - 640990 FROM t WHERE i < 1000000)",
                "10 45".to_string(),
            ),
            (
                "SELECT i, s, 99 FROM source OFFSET (SELECT count(*) - 1010 FROM t WHERE i < 1000000)",
                "10 6399945".to_string(),
            ),
            (
                "SELECT i, 'r', 99 FROM range((SELECT count(*) FROM t WHERE i < 1000000)) r(i)",
                format!("{rows} {}", rows * (rows - 1) / 2),
            ),
            (
                "SELECT i, s, 99 FROM source WHERE EXISTS (SELECT 1 FROM t WHERE t.i = source.i) OR i < 0",
                format!("{ROWS} {source_sum}"),
            ),
        ] {
            run(&mut connection, "BEGIN");
            run(&mut connection, &format!("INSERT INTO t {sql}"));
            assert_eq!(value(&mut connection, &all("99")), expected, "{threads} threads: {sql}");
            run(&mut connection, "ROLLBACK");
            run(&mut connection, &format!("INSERT INTO t {sql}"));
            assert_eq!(value(&mut connection, &all("99")), expected, "{threads} threads: {sql}");
            run(&mut connection, "DELETE FROM t WHERE k = 99");
        }
    }
}

/// A view, a macro, another spelling of its name: it is the table itself all the same, and its file has one name only.
#[test]
fn the_table_itself_under_another_name() {
    let folder = Folder::new("names");
    let path = folder.0.join("names.db");
    let mut connection = open(Some(&path), 8);
    run(&mut connection, "INSERT INTO t SELECT * FROM source");
    run(
        &mut connection,
        "CREATE VIEW seen AS SELECT i, s FROM t; CREATE MACRO rows_of() AS TABLE SELECT i, s FROM t; \
         CREATE MACRO how_many() AS (SELECT count(*) FROM t)",
    );
    let (rows, sum) = (ROWS + 1000, ROWS * (ROWS - 1) / 2 - 1000 * 1001 / 2);
    for (query, expected) in [
        ("SELECT i, s, 99 FROM seen", format!("{rows} {sum}")),
        ("SELECT i, s, 99 FROM rows_of()", format!("{rows} {sum}")),
        ("SELECT i, s, 99 FROM names.main.T", format!("{rows} {sum}")),
        ("SELECT i, s, 99 FROM query_table('t')", format!("{rows} {sum}")),
        (
            "SELECT i, s, CASE WHEN i < 600000 OR how_many() = 641000 THEN 99 END FROM source",
            format!("{ROWS} {}", ROWS * (ROWS - 1) / 2),
        ),
    ] {
        run(&mut connection, &format!("INSERT INTO t {query}"));
        let found = value(&mut connection, "SELECT count(*) || ' ' || sum(i) FROM t WHERE k = 99");
        assert_eq!(found, expected, "{query}");
        run(&mut connection, "DELETE FROM t WHERE k = 99");
    }
    let sql = format!("ATTACH '{}' AS again", path.display());
    let error = connection.query(&sql).expect_err(&sql).to_string();
    assert!(error.contains("already attached"), "{error}");
}

/// Keys, indexes, generated columns and triggers of the target see the rows as from one thread.
#[test]
fn what_else_a_table_has() {
    let folder = Folder::new("else");
    let found = [1, 8].map(|threads| {
        let mut connection = open(Some(&folder.0.join(format!("{threads}.db"))), threads);
        for sql in [
            "CREATE TABLE parent (k INTEGER PRIMARY KEY)",
            "INSERT INTO parent FROM range(6)",
            "CREATE TABLE child (i BIGINT, k INTEGER REFERENCES parent (k))",
            "CREATE TABLE indexed (i BIGINT, s VARCHAR)",
            "CREATE INDEX by_text ON indexed (s)",
            "CREATE TABLE generated (i BIGINT, twice BIGINT GENERATED ALWAYS AS (i * 2), k INTEGER)",
            "CREATE TABLE noted (i BIGINT)",
            "CREATE TABLE changes (n BIGINT, total HUGEINT)",
            "CREATE TRIGGER note AFTER INSERT ON noted REFERENCING NEW TABLE AS added FOR EACH STATEMENT \
             INSERT INTO changes SELECT count(*), sum(i) FROM added",
            "INSERT INTO child SELECT i, k FROM source WHERE k < 6",
            "INSERT INTO indexed SELECT i, s FROM source",
            "INSERT INTO generated SELECT i, k FROM source",
            "INSERT INTO noted SELECT i FROM source",
            "CREATE SEQUENCE ids",
            "CREATE TABLE numbered (i BIGINT, id BIGINT DEFAULT nextval('ids'))",
            "INSERT INTO numbered (i) SELECT i FROM source",
            // each row finds its parent in an earlier chunk of the filtered rows, which a scan of memory leaves as few as
            // they are
            "CREATE TABLE tree (i BIGINT PRIMARY KEY, parent BIGINT REFERENCES tree (i))",
            "CREATE TEMP TABLE loose AS SELECT i FROM source",
            "INSERT INTO tree SELECT i, CASE WHEN i >= 3000 THEN i - 3000 END FROM loose WHERE i % 20 = 0",
        ] {
            run(&mut connection, sql);
        }
        let sql = "INSERT INTO child SELECT i, k FROM source";
        let error = connection.query(sql).expect_err(sql).to_string();
        let mut found = vec![error];
        for sql in [
            "SELECT count(*) || ' ' || sum(hash(child, rowid)) FROM child",
            "SELECT i FROM indexed WHERE s = 'text number 639998'",
            "SELECT count(*) || ' ' || sum(hash(indexed, rowid)) FROM indexed",
            "SELECT count(*) || ' ' || sum(twice) || ' ' || sum(hash(generated, rowid)) FROM generated",
            "SELECT count(*) || ' ' || sum(n) || ' ' || sum(total) FROM changes",
            "SELECT count(*) || ' ' || sum(hash(tree, rowid)) FROM tree",
            "SELECT count(*) || ' ' || sum(hash(numbered, rowid)) FROM numbered",
            // the ids are in the order of the rows
            "SELECT min(id - rowid) || ' ' || max(id - rowid) || ' ' || count(*) FILTER (WHERE id <> i + 1) FROM numbered",
        ] {
            found.push(value(&mut connection, sql));
        }
        assert_eq!(found.last().unwrap(), "1 1 0");
        found
    });
    assert_eq!(found[0], found[1]);
}

/// Interrupts at any time leave the rows from before the statement, and no blocks taken.
#[test]
fn interrupts() {
    let folder = Folder::new("interrupts");
    let mut connection = open(Some(&folder.0.join("interrupts.db")), 8);
    let used = |connection: &mut Connection| -> i64 {
        run(connection, "CHECKPOINT");
        let used = value(connection, "SELECT used_blocks FROM pragma_database_size()");
        used.parse().unwrap()
    };
    let before = rows_of(&mut connection, true);
    let at_first = used(&mut connection);
    let mut stopped = 0;
    for milliseconds in [1, 20, 60, 150, 300] {
        let handle = connection.interrupt_handle();
        let (send, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let sql = "INSERT INTO t SELECT a.i * 3 + b.r, a.s || b.r, a.k FROM source a, range(3) b(r)";
            let result = connection.query(sql).map(drop);
            send.send(()).unwrap();
            (connection, result)
        });
        let mut wait = std::time::Duration::from_millis(milliseconds);
        while done.recv_timeout(wait).is_err() {
            handle.interrupt();
            wait = std::time::Duration::from_millis(5);
        }
        let result;
        (connection, result) = worker.join().unwrap();
        let Err(error) = result else { break };
        assert_eq!(error.kind, pintaildb::ErrorKind::Interrupt, "{error}");
        stopped += 1;
        assert_eq!(rows_of(&mut connection, true), before, "after {milliseconds} ms");
        // the lists of the file itself, of free blocks for one, come and go
        let used = used(&mut connection);
        assert!(
            (at_first - 3..=at_first + 3).contains(&used),
            "{used} blocks after {at_first}"
        );
    }
    assert!(stopped > 0);
}

/// A statement that fails gives the error that one thread gives, and leaves the table as it was.
#[test]
fn errors() {
    let folder = Folder::new("errors");
    let found = [1, 8].map(|threads| {
        let mut connection = open(Some(&folder.0.join(format!("{threads}.db"))), threads);
        run(
            &mut connection,
            "CREATE TABLE checked (i BIGINT PRIMARY KEY, s VARCHAR NOT NULL, k INTEGER CHECK (k < 9), \
             n BIGINT DEFAULT nextval('numbers'))",
        );
        run(
            &mut connection,
            "INSERT INTO checked (i, s, k) VALUES (-5, 'before', 1)",
        );
        let mut errors = Vec::new();
        for query in [
            "SELECT CASE WHEN i IN (400000, 600000) THEN 1234 ELSE i END, s, k FROM source",
            "SELECT i, CASE WHEN i % 100000 < 99999 THEN s END, k FROM source",
            "SELECT i, s, CASE WHEN i > 500000 THEN 9 ELSE k END FROM source",
            "SELECT i, s, (CASE WHEN i = 639999 THEN 'x' ELSE '1' END)::INTEGER FROM source",
        ] {
            let sql = format!("INSERT INTO checked (i, s, k) {query}");
            errors.push(connection.query(&sql).expect_err(&sql).to_string());
            assert_eq!(
                value(&mut connection, "SELECT count(*) || ' ' || sum(i) FROM checked"),
                "1 -5",
                "{sql}"
            );
        }
        run(&mut connection, "INSERT INTO checked (i, s, k) SELECT * FROM source");
        // the defaults are given in the order of the rows
        let sql = "SELECT count(*) || ' ' || count(*) FILTER (WHERE n - i <> (SELECT n FROM checked WHERE i = 0)) \
                   FROM checked WHERE i >= 0";
        assert_eq!(value(&mut connection, sql), format!("{ROWS} 0"));
        assert_eq!(
            value(&mut connection, "SELECT s FROM checked WHERE i = 654"),
            "text number 654"
        );
        errors
    });
    assert_eq!(found[0], found[1]);
}
