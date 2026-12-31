//! A file opens whatever its tables use in defaults, checks, generated columns and index keys: entries of any schema,
//! in any order, and entries that are not found at all.

mod common;

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

fn path(name: &str) -> PathBuf {
    common::directory("pintail-open-again-").join(name)
}

/// The rows of the last statement, columns by `|` and rows by `, `.
fn ask(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let rows: Vec<String> = (0..result.row_count())
        .map(|row| {
            let row = result.collection.row(row).unwrap();
            let fields: Vec<String> = row.iter().map(|value| value.try_to_string().unwrap()).collect();
            fields.join("|")
        })
        .collect();
    rows.join(", ")
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} should fail"),
        Err(error) => error.to_string(),
    }
}

fn open(path: &Path) -> Connection {
    Database::open(path, false)
        .and_then(|database| database.connect())
        .unwrap_or_else(|error| panic!("{error}"))
}

/// Tables in `main`, and in schemas before and after those that have what they use.
const MADE: &str = "
    CREATE SCHEMA abc; CREATE SCHEMA shop; CREATE SCHEMA shop.inner; CREATE SCHEMA zz;
    CREATE SEQUENCE shop.s; CREATE SEQUENCE shop.inner.s START 50; CREATE SEQUENCE abc.s START 100;
    CREATE TYPE shop.e AS ENUM ('x', 'y');
    CREATE MACRO zz.plus(x) AS x + 1;
    CREATE MACRO shop.f(x) AS x * 10;
    CREATE MACRO shop.g(x) AS zz.plus(shop.f(x));
    CREATE TABLE with_sequence (a INTEGER, n BIGINT DEFAULT nextval('shop.s'), m BIGINT DEFAULT nextval('shop.inner.s'));
    CREATE TABLE with_macro (a INTEGER, n INTEGER DEFAULT shop.g(4));
    CREATE TABLE with_check (a INTEGER, CHECK (shop.f(a) < 100));
    CREATE TABLE with_generated (a INTEGER, g INTEGER GENERATED ALWAYS AS (shop.f(a)));
    CREATE TABLE with_index (a INTEGER, b INTEGER);
    CREATE INDEX plain ON with_index (shop.f(b));
    CREATE UNIQUE INDEX single ON with_index (shop.f(a));
    CREATE TABLE with_type (a INTEGER, e shop.e DEFAULT 'y', c VARCHAR CHECK (c::shop.e IS NOT NULL));
    CREATE TABLE abc.d (a INTEGER, n INTEGER DEFAULT shop.f(3));
    CREATE TABLE shop.d (a INTEGER, n BIGINT DEFAULT nextval('abc.s'));
    CREATE VIEW seen AS SELECT a, shop.f(a) AS f FROM shop.d;
    COMMENT ON TABLE with_macro IS 'a comment';";

const FILLED: &str = "
    INSERT INTO with_sequence (a) VALUES (1); INSERT INTO with_macro (a) VALUES (1);
    INSERT INTO with_check VALUES (1); INSERT INTO with_generated (a) VALUES (1);
    INSERT INTO with_index VALUES (1, 1); INSERT INTO with_type (a, c) VALUES (1, 'x');
    INSERT INTO abc.d (a) VALUES (1); INSERT INTO shop.d (a) VALUES (1);";

/// Everything that `MADE` and `FILLED` left is there; `database` is empty or a name with a dot.
fn rows_are_there(c: &mut Connection, database: &str) {
    for (table, rows) in [
        ("main.with_sequence", "1|1|50"),
        ("main.with_macro", "1|41"),
        ("main.with_check", "1"),
        ("main.with_index", "1|1"),
        ("main.with_type", "1|y|x"),
        ("abc.d", "1|30"),
        ("shop.d", "1|100"),
    ] {
        assert_eq!(ask(c, &format!("FROM {database}{table}")), rows, "{table}");
    }
}

/// What the tables use works as before, for new rows.
fn works_as_before(c: &mut Connection) {
    rows_are_there(c, "");
    assert_eq!(ask(c, "SELECT a, g FROM with_generated"), "1|10");
    assert_eq!(ask(c, "FROM seen"), "1|10");
    assert_eq!(
        ask(
            c,
            "SELECT comment FROM pintaildb_tables() WHERE table_name = 'with_macro'"
        ),
        "a comment"
    );
    for (sql, rows) in [
        ("INSERT INTO with_sequence (a) VALUES (2) RETURNING n, m", "2|51"),
        ("INSERT INTO with_macro (a) VALUES (2) RETURNING n", "41"),
        ("INSERT INTO with_type (a, c) VALUES (2, 'y') RETURNING e", "y"),
        ("INSERT INTO abc.d (a) VALUES (2) RETURNING n", "30"),
        ("INSERT INTO shop.d (a) VALUES (2) RETURNING n", "101"),
    ] {
        assert_eq!(ask(c, sql), rows, "{sql}");
    }
    assert!(error(c, "INSERT INTO with_check VALUES (10)").contains("CHECK constraint failed"));
    assert!(error(c, "INSERT INTO with_index VALUES (1, 2)").contains("Duplicate key"));
}

/// `schema_order.db` is what 0.2.3 made of `MADE` and `FILLED`, which it could not open again.
#[test]
fn a_file_of_an_older_version_opens() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema_order.db");
    let file = path("older.db");
    std::fs::copy(fixture, &file).unwrap();
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    ask(&mut c, &format!("ATTACH '{}' AS older (READ_ONLY)", file.display()));
    rows_are_there(&mut c, "older.");
    drop(c);
    works_as_before(&mut open(&file));
    // with its log, and then as this version writes it
    let mut c = open(&file);
    assert_eq!(ask(&mut c, "SELECT count(*), max(n) FROM with_sequence"), "2|2");
    ask(&mut c, "CHECKPOINT");
    drop(c);
    assert_eq!(
        ask(&mut open(&file), "INSERT INTO shop.d (a) VALUES (3) RETURNING n"),
        "102"
    );
}

#[test]
fn a_new_file_opens() {
    let file = path("new.db");
    ask(&mut open(&file), &format!("{MADE}{FILLED}"));
    works_as_before(&mut open(&file));
}

#[test]
fn a_log_opens() {
    for (name, begin, commit) in [("log.db", "", ""), ("transaction.db", "BEGIN;", "COMMIT;")] {
        let file = path(name);
        let mut c = open(&file);
        ask(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        ask(&mut c, &format!("{begin}{MADE}{FILLED}{commit}"));
        drop(c);
        assert!(file.with_extension("db.wal").exists(), "{name}: it was in the log");
        works_as_before(&mut open(&file));
    }
}

/// The macros and types that the tables use are gone, or were only ever there for one session: the rest of the file and
/// their rows stay readable, and a statement that needs such an expression says what is missing.
#[test]
fn entries_that_are_gone_do_not_close_the_file() {
    let file = path("gone.db");
    ask(
        &mut open(&file),
        "CREATE TEMP MACRO f(x) AS x * 10; CREATE TYPE e AS ENUM ('x');
         CREATE TABLE d (a INTEGER, n INTEGER DEFAULT f(4)); INSERT INTO d (a) VALUES (1);
         CREATE TABLE c (a INTEGER, CHECK (f(a) < 100)); INSERT INTO c VALUES (1);
         CREATE TEMP MACRO of_session(x) AS x * 10;
         CREATE TABLE g (a INTEGER, g INTEGER GENERATED ALWAYS AS (of_session(a))); INSERT INTO g (a) VALUES (1);
         CREATE TABLE t (c VARCHAR CHECK (c::e IS NOT NULL)); INSERT INTO t VALUES ('x');
         CREATE TABLE other (a INTEGER DEFAULT 7);
         DROP TYPE e;",
    );
    // twice, as the first time writes the file again
    for time in 0..2 {
        let mut c = open(&file);
        for (sql, rows) in [
            ("SELECT DISTINCT * FROM d", "1|40"),
            ("SELECT DISTINCT * FROM c", "1"),
            ("SELECT DISTINCT a FROM g", "1"),
            ("SELECT DISTINCT * FROM t", "x"),
            ("INSERT INTO other DEFAULT VALUES RETURNING a", "7"),
            ("INSERT INTO d VALUES (1, 40) RETURNING n", "40"),
        ] {
            assert_eq!(ask(&mut c, sql), rows, "{sql}, time {time}");
        }
        for sql in ["INSERT INTO d (a) VALUES (2)", "INSERT INTO c VALUES (2)"] {
            let error = error(&mut c, sql);
            assert!(error.contains("Function with name f does not exist"), "{sql}: {error}");
        }
        assert!(error(&mut c, "SELECT g FROM g").contains("Function with name of_session does not exist"));
        assert!(error(&mut c, "INSERT INTO t VALUES ('x')").contains("Type with name e does not exist"));
        ask(&mut c, "CHECKPOINT");
    }
    // with the macro back, it is as it was
    ask(
        &mut open(&file),
        "CREATE MACRO f(x) AS x * 10; CREATE MACRO of_session(x) AS x * 10",
    );
    let mut c = open(&file);
    assert_eq!(ask(&mut c, "INSERT INTO d (a) VALUES (2) RETURNING n"), "40");
    assert!(error(&mut c, "INSERT INTO c VALUES (10)").contains("CHECK constraint failed"));
    assert_eq!(ask(&mut c, "SELECT DISTINCT g FROM g"), "10");
}

/// Without the key of an index its table cannot be written, but everything else can.
#[test]
fn an_index_with_a_key_that_is_gone_leaves_the_file_readable() {
    let file = path("index.db");
    let mut c = open(&file);
    ask(
        &mut c,
        "CREATE TEMP MACRO of_session(x) AS x * 10; CREATE TABLE i (a INTEGER); CREATE TABLE other (a INTEGER);
         INSERT INTO i VALUES (1), (2); CREATE INDEX ix ON i (of_session(a)); CHECKPOINT;
         PRAGMA disable_checkpoint_on_shutdown; INSERT INTO other VALUES (3)",
    );
    drop(c);
    // the log stays, and what is in it can be read too
    for _ in 0..2 {
        let mut c = open(&file);
        assert_eq!(ask(&mut c, "FROM i WHERE a > 1"), "2");
        assert_eq!(ask(&mut c, "SELECT DISTINCT a FROM other"), "3");
        let error = error(&mut c, "INSERT INTO i VALUES (4)");
        assert!(
            error.contains("Function with name of_session does not exist"),
            "{error}"
        );
        ask(&mut c, "INSERT INTO other VALUES (3); CHECKPOINT");
    }
    let mut c = open(&file);
    assert_eq!(ask(&mut c, "SELECT count(*) FROM other"), "3");
    ask(&mut c, "DROP INDEX ix; INSERT INTO i VALUES (4)");
    drop(c);
    assert_eq!(ask(&mut open(&file), "SELECT count(*) FROM i"), "3");
}

/// Views and macros with set operations, by name and what each gives.
const SET_OPERATIONS: &[(&str, &str)] = &[
    ("two", "SELECT 1 AS a UNION ALL SELECT 2"),
    ("three", "SELECT 1 AS a UNION ALL SELECT 2 UNION ALL SELECT 3"),
    (
        "six",
        "SELECT 1 AS a UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6",
    ),
    (
        "no_duplicates",
        "SELECT 1 AS a UNION SELECT 1 UNION SELECT 2 UNION SELECT 2",
    ),
    (
        "by_name",
        "SELECT 1 AS a, 2 AS b UNION ALL BY NAME SELECT 3 AS b UNION ALL BY NAME SELECT 4 AS c",
    ),
    (
        "four_by_name",
        "SELECT 1 AS a, 'x' AS b UNION BY NAME SELECT 'y' AS b, 2.5 AS c UNION BY NAME SELECT 3 AS c, 4 AS a UNION BY NAME SELECT 5 AS d",
    ),
    ("without", "FROM range(9) EXCEPT FROM range(3) EXCEPT FROM range(5, 7)"),
    ("without_all", "SELECT unnest([1, 1, 1, 2]) AS a EXCEPT ALL SELECT 1"),
    (
        "both",
        "FROM range(9) INTERSECT FROM range(3, 12) INTERSECT FROM range(5)",
    ),
    (
        "both_all",
        "SELECT unnest([1, 1, 2]) AS a INTERSECT ALL SELECT unnest([1, 1, 3])",
    ),
    (
        "mixed",
        "(SELECT 1 AS a UNION SELECT 2) UNION ALL (SELECT 2 EXCEPT SELECT 3) UNION ALL SELECT 1",
    ),
    (
        "ordered",
        "(SELECT 1 AS a UNION ALL SELECT 5 ORDER BY a DESC LIMIT 1) UNION ALL SELECT 3 UNION ALL SELECT 4 ORDER BY a DESC LIMIT 2",
    ),
    (
        "subquery",
        "SELECT (SELECT sum(a) FROM (SELECT 1 AS a UNION ALL SELECT 2 UNION ALL SELECT 4)) AS s",
    ),
    (
        "with_cte",
        "WITH c AS (SELECT 1 AS a UNION ALL SELECT 2 UNION ALL SELECT 3) SELECT a FROM c UNION ALL SELECT a * 10 FROM c",
    ),
    (
        "recursive",
        "WITH RECURSIVE r AS (SELECT 1 AS a UNION ALL SELECT a + 1 FROM r WHERE a < 4) FROM r UNION ALL SELECT 9",
    ),
];

/// Files before storage version v1.5.0 have two sides for a set operation, and not a list, in checkpoints and logs.
#[test]
fn set_operations_come_back_from_every_storage_version() {
    for version in ["v1.0.0", "v1.2.0", "v1.4.0", "v1.5.0", "v2.0.0"] {
        for in_log in [false, true] {
            let file = path(&format!("sets_{version}_{in_log}.db"));
            let attach = format!("ATTACH '{}' AS s", file.display());
            let queries = |c: &mut Connection| -> Vec<String> {
                let mut all = Vec::new();
                for (name, _) in SET_OPERATIONS {
                    all.push(ask(c, &format!("SELECT * FROM s.{name} ORDER BY ALL")));
                    all.push(ask(c, &format!("SELECT * FROM s.{name}_macro() ORDER BY ALL")));
                }
                all.push(ask(c, "SELECT s.scalar(3)"));
                all
            };
            let mut c = Database::open_in_memory().unwrap().connect().unwrap();
            ask(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
            ask(&mut c, &format!("{attach} (STORAGE_VERSION '{version}')"));
            for (name, query) in SET_OPERATIONS {
                ask(&mut c, &format!("CREATE VIEW s.{name} AS {query}"));
                ask(&mut c, &format!("CREATE MACRO s.{name}_macro() AS TABLE {query}"));
            }
            ask(
                &mut c,
                "CREATE MACRO s.scalar(x) AS (SELECT sum(a) FROM (SELECT x AS a UNION ALL SELECT 10 UNION ALL SELECT 20))",
            );
            let before = queries(&mut c);
            assert_eq!(before[2], "1, 2, 3");
            assert_eq!(before.last().unwrap(), "33");
            if !in_log {
                ask(&mut c, "CHECKPOINT s");
            }
            drop(c);
            assert_eq!(file.with_extension("db.wal").exists(), in_log, "{version}");
            let mut c = Database::open_in_memory().unwrap().connect().unwrap();
            ask(&mut c, &attach);
            assert_eq!(queries(&mut c), before, "{version}, log: {in_log}");
            // and once more, as this version of the file writes what it read
            ask(&mut c, "CREATE TABLE s.t (a INTEGER); CHECKPOINT s; DETACH s");
            ask(&mut c, &attach);
            assert_eq!(queries(&mut c), before, "{version}, written again");
        }
    }
}

/// A copy of a file that 0.2.3 wrote without the sides of its set operations: `lost_sides.db` is of storage version
/// v1.0.0 and all its own; `lost_sides_v140.db` is of v1.4.0 and by the C++ baseline, but for one INSERT.
fn lost_sides(name: &str, copy: &str) -> PathBuf {
    let file = path(copy);
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name),
        &file,
    )
    .unwrap();
    file
}

const LOST: [&str; 2] = ["lost_sides.db", "lost_sides_v140.db"];

fn says_it_is_lost(c: &mut Connection, sql: &str, name: &str) {
    let error = error(c, sql);
    assert!(error.contains(&format!("The text of {name}")), "{sql}: {error}");
    assert!(error.contains("CREATE OR REPLACE"), "{sql}: {error}");
}

#[test]
fn a_view_without_the_sides_of_its_set_operation_does_not_close_the_file() {
    for name in LOST {
        let file = lost_sides(name, &format!("open_{name}"));
        let rows = ask(&mut open(&file), "SELECT count(*) FROM t").parse::<i32>().unwrap();
        // the second time reads what the first one wrote
        for time in 0..2 {
            let mut c = open(&file);
            assert_eq!(ask(&mut c, "SELECT count(*) FROM t"), (rows + time).to_string());
            assert_eq!(ask(&mut c, "FROM good"), "1");
            for (sql, lost) in [
                ("FROM lost", "view \"lost\""),
                ("FROM lost_names", "view \"lost_names\""),
                ("FROM reader", "view \"lost\""),
                ("FROM named_reader", "view \"lost\""),
                ("SELECT a FROM lost", "view \"lost\""),
                ("SUMMARIZE lost", "view \"lost\""),
                ("FROM lost_table_macro(1)", "macro \"lost_table_macro\""),
                ("SELECT lost_macro(1)", "macro \"lost_macro\""),
            ] {
                says_it_is_lost(&mut c, sql, lost);
            }
            ask(&mut c, "INSERT INTO t VALUES (3)");
        }
        let mut c = open(&file);
        ask(
            &mut c,
            "CREATE OR REPLACE VIEW lost AS SELECT a FROM t UNION ALL SELECT a FROM t",
        );
        ask(&mut c, "DROP VIEW lost_names");
        ask(&mut c, "CREATE OR REPLACE MACRO lost_macro(x) AS x");
        drop(c);
        let mut c = open(&file);
        for view in ["lost", "reader", "named_reader"] {
            assert_eq!(
                ask(&mut c, &format!("SELECT count(*) FROM {view}")),
                (2 * (rows + 2)).to_string()
            );
        }
        assert_eq!(ask(&mut c, "SELECT lost_macro(1)"), "1");
        assert!(error(&mut c, "FROM lost_names").contains("does not exist"));
    }
}

/// A query that reads no column of such a view gives the error too, not an answer as if the view had one row.
#[test]
fn a_view_that_lost_its_set_operation_fails_whatever_is_read_of_it() {
    let queries = [
        "SELECT count(*) FROM #",
        "SELECT 1 FROM #",
        "SELECT 1 FROM # LIMIT 1",
        "FROM # LIMIT 1",
        "SELECT 1 FROM # LIMIT 1 OFFSET 1",
        "SELECT exists(FROM #)",
        "SELECT NOT exists(FROM #)",
        "SELECT count(*) FROM t, #",
        "SELECT count(*) FROM t LEFT JOIN # ON true",
        "SELECT count(*) FROM # LEFT JOIN t ON true",
        "SELECT count(*) FROM t FULL JOIN # ON true",
        "SELECT t.a FROM t LEFT JOIN # ON true",
        "SELECT a FROM t SEMI JOIN # ON true",
        "SELECT a FROM t ANTI JOIN # ON true",
        "SELECT a FROM t WHERE exists(FROM #)",
        "SELECT a, (SELECT count(*) FROM #) FROM t",
        "SELECT 1 FROM # UNION ALL SELECT 2",
        "SELECT count(*) FROM (SELECT DISTINCT 1 FROM #)",
        "SELECT row_number() OVER () FROM #",
        "WITH q AS MATERIALIZED (FROM #) SELECT count(*) FROM q",
        "CREATE TEMP TABLE made AS SELECT 1 AS i FROM #",
    ];
    for name in LOST {
        let file = lost_sides(name, &format!("reads_{name}"));
        // as the file is read, then as its log and the checkpoint at the end have it
        for time in 0..3 {
            let mut c = open(&file);
            if time == 0 {
                ask(&mut c, "CREATE VIEW ones AS SELECT 1 AS one FROM lost");
            }
            for optimizer in ["PRAGMA enable_optimizer", "PRAGMA disable_optimizer"] {
                ask(&mut c, optimizer);
                for (read, lost) in [
                    ("lost", "view \"lost\""),
                    ("lost_names", "view \"lost_names\""),
                    ("reader", "view \"lost\""),
                    ("ones", "view \"lost\""),
                    ("lost_table_macro(1)", "macro \"lost_table_macro\""),
                ] {
                    for query in queries {
                        says_it_is_lost(&mut c, &query.replace('#', read), lost);
                    }
                }
                assert_eq!(ask(&mut c, "FROM lost LIMIT 0"), "");
                ask(&mut c, "DESCRIBE lost");
            }
            ask(&mut c, "INSERT INTO t VALUES (3); CHECKPOINT");
        }
    }
}

/// One such view doesn't keep the others out of a list, nor the database from being copied.
#[test]
fn lists_have_the_views_that_lost_their_set_operation() {
    for name in LOST {
        let file = lost_sides(name, &format!("lists_{name}"));
        let mut c = open(&file);
        let all = "good, lost, lost_names, named_reader, reader";
        assert_eq!(ask(&mut c, "SHOW TABLES"), format!("{all}, t"));
        assert_eq!(
            ask(&mut c, "SELECT name FROM (SHOW ALL TABLES) ORDER BY 1"),
            format!("{all}, t")
        );
        for list in [
            "SELECT view_name FROM pintaildb_views() WHERE NOT internal ORDER BY 1",
            "SELECT DISTINCT table_name FROM pintaildb_columns() WHERE NOT internal AND table_name <> 't' ORDER BY 1",
            "SELECT DISTINCT table_name FROM information_schema.columns WHERE table_name <> 't' ORDER BY 1",
            "SELECT table_name FROM information_schema.tables WHERE table_type = 'VIEW' ORDER BY 1",
        ] {
            assert_eq!(ask(&mut c, list), all, "{list}");
        }
        assert_eq!(
            ask(&mut c, "SELECT comment FROM pintaildb_views() WHERE view_name = 'lost'"),
            "of the view"
        );
        // one that doesn't bind has a column without a name, as in `pintaildb_columns()`
        assert_eq!(
            ask(
                &mut c,
                "SELECT column_names[1] IS NULL FROM (SHOW ALL TABLES) WHERE name = 'named_reader'"
            ),
            "true"
        );
        ask(&mut c, "DESCRIBE lost");
        ask(&mut c, "DESCRIBE lost_names");
        assert_eq!(ask(&mut c, "SELECT column_name FROM (DESCRIBE good)"), "m");

        // CREATE VIEW needs the column it reads, so this one can't be made anew before `lost` is
        ask(&mut c, "DROP VIEW named_reader");
        let all = "good, lost, lost_names, reader";
        let exported = path(&format!("exported_{name}"));
        ask(&mut c, &format!("EXPORT DATABASE '{}'", exported.display()));
        let mut other = Database::open_in_memory().unwrap().connect().unwrap();
        ask(&mut other, &format!("IMPORT DATABASE '{}'", exported.display()));
        let copied = path(&format!("copied_{name}"));
        ask(&mut c, &format!("ATTACH '{}' AS copied", copied.display()));
        ask(&mut c, &format!("COPY FROM DATABASE {} TO copied", current(name)));
        drop(c);
        for c in [&mut other, &mut open(&copied)] {
            assert_eq!(ask(c, "SHOW TABLES"), format!("{all}, t"));
            assert_eq!(ask(c, "FROM good"), "1");
            says_it_is_lost(c, "FROM lost", "view \"lost\"");
        }
    }
}

/// The name of the database of the file `lists_` + `name`.
fn current(name: &str) -> String {
    format!("lists_{}", name.trim_end_matches(".db"))
}

/// A checkpoint reads its catalog before the file names it: where that fails, the file has what it had, and its log.
#[cfg(debug_assertions)]
#[test]
fn a_catalog_that_can_not_be_read_leaves_the_file_as_it_was() {
    use pintaildb_core::storage::writer::CUT_CATALOG;
    let file = path("cut_catalog.db");
    let crashed = path("crashed.db");
    let log = file.with_extension("db.wal");
    let attach = format!("ATTACH '{}' AS s", file.display());
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    ask(
        &mut c,
        "PRAGMA disable_checkpoint_on_shutdown; CREATE TABLE here AS SELECT 1 AS a",
    );
    ask(&mut c, &attach);
    ask(
        &mut c,
        "CREATE TABLE s.t AS FROM range(200000) r(a); CREATE VIEW s.v AS SELECT sum(a) FROM s.t; CHECKPOINT s",
    );
    let mut sizes = Vec::new();
    for time in 1..=4 {
        ask(&mut c, "UPDATE s.t SET a = a + 1; INSERT INTO s.t VALUES (0)");
        CUT_CATALOG.set(true);
        let failed = error(&mut c, "CHECKPOINT s");
        CUT_CATALOG.set(false);
        assert!(failed.contains("Checkpoint failed"), "{failed}");
        // this database is out until it is attached again, as after every failed checkpoint; the others are not
        assert!(error(&mut c, "FROM s.t").contains("Detach and reattach"));
        assert_eq!(ask(&mut c, "FROM here"), "1");
        // what a crash right now leaves
        std::fs::copy(&file, &crashed).unwrap();
        std::fs::copy(&log, crashed.with_extension("db.wal")).unwrap();
        ask(&mut c, "DETACH s");
        let rows = format!(
            "{}|{}",
            200_000 + time,
            19_999_900_000_i64 + 200_000 * time + time * (time - 1) / 2
        );
        let sums = "SELECT count(*), sum(a) FROM";
        assert_eq!(ask(&mut open(&crashed), &format!("{sums} t")), rows, "after a crash");
        ask(&mut c, &attach);
        assert_eq!(ask(&mut c, &format!("{sums} s.t")), rows);
        // what the failed one wrote is free again
        ask(&mut c, "CHECKPOINT s");
        sizes.push(std::fs::metadata(&file).unwrap().len());
        assert!(!log.exists());
    }
    assert!(sizes[3] <= sizes[1], "{sizes:?}");
}

/// Uses of `lead` and `lag` over a table `t` with the integers `i` from 0 to 3 and one NULL in `n`.
const LEAD_AND_LAG: [&str; 10] = [
    "lead(i) OVER (ORDER BY i)",
    "lag(i, 2) OVER (ORDER BY i)",
    "lead(i, 2) OVER (ORDER BY i)",
    "lag(i, 1, 0) OVER (ORDER BY i)",
    "lag(i, 2, 2) OVER (ORDER BY i)",
    "lag(i, -1) OVER (ORDER BY i)",
    "lead(i, -1, -7) OVER (ORDER BY i)",
    "lag(n, 1 IGNORE NULLS) OVER (ORDER BY i)",
    "lag(n, 1, 9 IGNORE NULLS) OVER (ORDER BY i)",
    "lag(i, 1 + 1, i * 10) OVER (PARTITION BY i % 2 ORDER BY i)",
];

/// The view and the macros of each use give the rows that the use itself does, and an error for those in `unclear`.
fn lead_and_lag_are_right(c: &mut Connection, saved: &str, unclear: &[usize]) {
    for (at, used) in LEAD_AND_LAG.iter().enumerate() {
        if unclear.contains(&at) {
            for sql in [
                format!("SELECT x FROM view{at}"),
                format!("SELECT x FROM rows{at}()"),
                format!("SELECT value{at}(i, n) FROM t"),
            ] {
                let error = error(c, &sql);
                assert!(error.contains("No function matches"), "{used}, {sql}, {saved}: {error}");
            }
            continue;
        }
        let right = ask(c, &format!("SELECT {used} AS x FROM t ORDER BY i"));
        for from in [format!("view{at}"), format!("rows{at}()")] {
            let rows = ask(c, &format!("SELECT x FROM {from} ORDER BY i"));
            assert_eq!(rows, right, "{used} in {from}, {saved}");
        }
        let rows = ask(c, &format!("SELECT value{at}(i, n) FROM t ORDER BY i"));
        assert_eq!(rows, right, "{used} in value{at}, {saved}");
    }
}

/// Files before v2.0.0 have the offset and the default of `lead` and `lag` apart from the other arguments.
#[test]
fn lead_and_lag_keep_their_arguments_in_each_storage_version() {
    for version in ["v1.0.0", "v1.2.0", "v1.4.0", "v1.5.0", "v2.0.0"] {
        let file = path(&format!("lag_{version}.db"));
        let mut c = Database::open_in_memory().unwrap().connect().unwrap();
        let attach = format!("ATTACH '{}' AS a (STORAGE_VERSION '{version}')", file.display());
        let mut made = vec![
            attach,
            "USE a".to_string(),
            "CREATE TABLE t AS SELECT range::INTEGER AS i, nullif(range, 1)::INTEGER AS n FROM range(4)".to_string(),
        ];
        for (at, used) in LEAD_AND_LAG.iter().enumerate() {
            made.push(format!("CREATE VIEW view{at} AS SELECT i, {used} AS x FROM t"));
            made.push(format!("CREATE MACRO rows{at}() AS TABLE SELECT i, {used} AS x FROM t"));
            made.push(format!("CREATE MACRO value{at}(i, n) AS {used}"));
        }
        for sql in &made {
            c.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
        drop(c);
        // each opening reads what the one before it saved
        for time in 0..4 {
            let mut c = open(&file);
            lead_and_lag_are_right(&mut c, &format!("{version}, opened {time} times before"), &[]);
            ask(&mut c, &format!("CREATE TABLE again{time}(i INTEGER)"));
            ask(&mut c, "CHECKPOINT");
        }
    }
}

/// Files by 0.3.3, which wrote the offset and the default a second time, among the arguments: saved once, and four
/// times, when each saving had added to them. A use whose offset and default are equal can then not be told from one
/// without a default, which stays an error, until it is made again.
#[test]
fn lead_and_lag_that_were_saved_with_their_arguments_twice_are_read_right() {
    for (name, unclear) in [
        ("lag_saved_once.db", &[4][..]),
        ("lag_saved_often.db", &[1, 2, 4, 5, 7]),
    ] {
        let file = lost_sides(name, name);
        for time in 0..3 {
            let mut c = open(&file);
            lead_and_lag_are_right(&mut c, &format!("{name}, opened {time} times before"), unclear);
            ask(&mut c, &format!("CREATE TABLE more{time}(i INTEGER)"));
            ask(&mut c, "CHECKPOINT");
        }
        let mut c = open(&file);
        let again = "CREATE OR REPLACE VIEW view4 AS SELECT i, lag(i, 2, 2) OVER (ORDER BY i) AS x FROM t";
        ask(&mut c, again);
        drop(c);
        assert_eq!(ask(&mut open(&file), "SELECT x FROM view4 ORDER BY i"), "2, 2, 0, 1");
    }
}
