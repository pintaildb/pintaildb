//! A VARIANT nested as deeply as one likes is saved and can be read again: from the log, from the file and from Parquet,
//! also beside other rows and on a thread of the default 2 MiB stack. Up to 0.3.0, a value of more than 1000 levels was
//! saved and then refused when it was read, and one in the log kept the database from opening.

use pintaildb::{Connection, Database};
use std::io::Read;
use std::path::{Path, PathBuf};

const DEPTHS: [usize; 5] = [999, 1000, 1001, 3000, 30_000];

/// The JSON of a value of `depth` levels, as SQL: arrays, objects, and both in turns.
const SHAPES: [(&str, &str); 3] = [
    ("[1, ", "]"),
    (r#"{"a": 1, "b": "#, "}"),
    (r#"[{"k": [], "l": "#, "}, null]"),
];

/// A folder for the files of a test, which is deleted at its end.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb_deep_variant_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn on_a_small_stack(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(test)
        .unwrap()
        .join()
        .unwrap();
}

fn open(path: &Path) -> Connection {
    Database::open(path, false).unwrap().connect().unwrap()
}

fn run(c: &mut Connection, sql: &str) {
    c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn value(c: &mut Connection, sql: &str) -> String {
    let result = c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(result.row_count(), 1, "{sql}");
    result.value(0, 0).try_to_string().unwrap()
}

/// `made`: rows of deep values and flat ones, as JSON. The values that `t` has to hold are the VARIANTs of these.
fn make(c: &mut Connection) {
    let mut selects = vec!["SELECT 0 AS id, '{\"a\": 1, \"b\": \"x\"}' AS j".to_string()];
    for depth in DEPTHS {
        for (before, after) in SHAPES {
            let levels = if before.contains('[') && before.contains('{') {
                2
            } else {
                1
            };
            let id = selects.len();
            selects.push(format!(
                "SELECT {id}, repeat('{before}', {n}) || '{id}' || repeat('{after}', {n})",
                n = depth / levels
            ));
        }
    }
    let count = selects.len();
    selects.push(format!(
        "SELECT {count} + i, '{{\"a\": ' || i || ', \"b\": \"y\"}}' FROM range(20) r(i)"
    ));
    run(c, &format!("CREATE TEMP TABLE made AS {}", selects.join(" UNION ALL ")));
}

/// That `table` has each row of `made` once, with its value.
fn check(c: &mut Connection, table: &str, step: &str) {
    let rows = value(c, "SELECT count(*) FROM made");
    // the comparator is a key of all of the value
    let same = format!(
        "SELECT count(*) FROM {table} t JOIN made m USING (id) \
         WHERE variant_comparator(t.v) = variant_comparator(m.j::JSON::VARIANT)"
    );
    assert_eq!(value(c, &same), rows, "{table}, {step}");
    let counts = format!("SELECT count(*) || ' ' || count(v) || ' ' || count(DISTINCT id) FROM {table}");
    assert_eq!(value(c, &counts), format!("{rows} {rows} {rows}"), "{table}, {step}");
}

const TABLES: [&str; 4] = ["inserted", "updated", "created", "many"];

/// Tables with the rows of `made`: by INSERT, by UPDATE, by CREATE TABLE AS, and in small row groups with a key.
fn fill(c: &mut Connection) {
    run(c, "CREATE TABLE inserted(id INTEGER, v VARIANT)");
    run(c, "INSERT INTO inserted SELECT id, j::JSON::VARIANT FROM made");
    run(c, "CREATE TABLE updated(id INTEGER PRIMARY KEY, v VARIANT)");
    run(c, "INSERT INTO updated SELECT id, 1::VARIANT FROM made");
    run(
        c,
        "UPDATE updated SET v = (SELECT j::JSON::VARIANT FROM made WHERE made.id = updated.id)",
    );
    run(c, "CREATE TABLE created AS SELECT id, j::JSON::VARIANT AS v FROM made");
    run(c, "CREATE TABLE many(id INTEGER PRIMARY KEY, v VARIANT)");
    run(
        c,
        "INSERT INTO many SELECT id, j::JSON::VARIANT FROM made WHERE id % 2 = 0",
    );
    run(
        c,
        "INSERT INTO many SELECT id, j::JSON::VARIANT FROM made WHERE id % 2 = 1",
    );
}

fn saved_and_read(shredding: &'static str, name: &'static str) {
    on_a_small_stack(move || {
        let folder = Folder::new(name);
        let (path, killed) = (folder.file("deep.db"), folder.file("killed.db"));
        let settings = |c: &mut Connection| {
            run(c, "PRAGMA disable_checkpoint_on_shutdown");
            run(c, "SET checkpoint_threshold = '1TB'");
            run(c, shredding);
        };
        {
            let mut c = open(&path);
            settings(&mut c);
            make(&mut c);
            fill(&mut c);
            TABLES.iter().for_each(|table| check(&mut c, table, "in memory"));
            // what a process killed here leaves
            for end in ["", ".wal"] {
                let (from, to) = (format!("{}{end}", path.display()), format!("{}{end}", killed.display()));
                std::fs::copy(from, to).unwrap();
            }
        }
        assert!(folder.file("deep.db.wal").exists(), "there is a log to replay");
        for path in [&path, &killed] {
            let mut c = open(path);
            settings(&mut c);
            make(&mut c);
            TABLES.iter().for_each(|table| check(&mut c, table, "from the log"));
            run(&mut c, "CHECKPOINT");
            TABLES
                .iter()
                .for_each(|table| check(&mut c, table, "after a checkpoint"));
        }
        assert!(!folder.file("deep.db.wal").exists(), "nothing is left in the log");
        let mut c = open(&path);
        settings(&mut c);
        make(&mut c);
        TABLES.iter().for_each(|table| check(&mut c, table, "from the file"));
        // rows beside them change, and all of it is saved again
        run(
            &mut c,
            "INSERT INTO inserted SELECT id + 1000, v FROM inserted WHERE id < 4",
        );
        run(&mut c, "DELETE FROM inserted WHERE id >= 1000");
        run(&mut c, "UPDATE updated SET v = v");
        run(&mut c, "CHECKPOINT");
        drop(c);
        let mut c = open(&path);
        make(&mut c);
        TABLES.iter().for_each(|table| check(&mut c, table, "saved again"));
    });
}

#[test]
fn saved_and_read_whole() {
    saved_and_read("SET variant_minimum_shredding_size = -1", "whole");
}

#[test]
fn saved_and_read_shredded() {
    saved_and_read(
        "SET force_variant_shredding = 'STRUCT(a INTEGER, b VARCHAR)'",
        "shredded",
    );
}

#[test]
fn values_in_parquet() {
    on_a_small_stack(|| {
        let folder = Folder::new("parquet");
        let mut c = Database::open_in_memory().unwrap().connect().unwrap();
        make(&mut c);
        run(&mut c, "CREATE TABLE t AS SELECT id, j::JSON::VARIANT AS v FROM made");
        for (name, options) in [
            ("plain", "FORMAT parquet"),
            (
                "shredded",
                "FORMAT parquet, SHREDDING {'v': 'STRUCT(a INTEGER, b VARIANT)'}",
            ),
        ] {
            let file = folder.file(name).display().to_string();
            run(&mut c, &format!("COPY t TO '{file}' ({options})"));
            check(&mut c, &format!("read_parquet('{file}')"), name);
        }
    });
}

#[test]
fn functions_on_deep_values() {
    on_a_small_stack(|| {
        let mut c = Database::open_in_memory().unwrap().connect().unwrap();
        for (before, after) in SHAPES {
            let deep =
                |innermost: &str| format!("(repeat('{before}', 30000) || '{innermost}' || repeat('{after}', 30000))");
            run(
                &mut c,
                &format!("CREATE OR REPLACE TABLE t AS SELECT {}::JSON::VARIANT AS v", deep("7")),
            );
            for (sql, expected) in [
                ("SELECT variant_contains(v, '7'::JSON) FROM t".to_string(), "true"),
                ("SELECT variant_contains(v, '8'::JSON) FROM t".to_string(), "false"),
                (format!("SELECT v = {}::JSON::VARIANT FROM t", deep("7")), "true"),
                (format!("SELECT v < {}::JSON::VARIANT FROM t", deep("8")), "true"),
                (
                    "SELECT count(DISTINCT v) FROM (FROM t UNION ALL FROM t)".to_string(),
                    "1",
                ),
                (
                    "SELECT count(*) FROM (SELECT v FROM t GROUP BY v ORDER BY v)".to_string(),
                    "1",
                ),
                // a JSON in another value
                (
                    format!("SELECT variant_array_length([{}::JSON]::VARIANT)", deep("7")),
                    "1",
                ),
            ] {
                let end = sql.len().min(200);
                let result = c.query(&sql).unwrap_or_else(|e| panic!("{}: {e}", &sql[..end]));
                assert_eq!(result.value(0, 0).try_to_string().unwrap(), expected, "{}", &sql[..end]);
            }
            // a text of it is refused, as before
            for sql in ["SELECT v::VARCHAR FROM t", "SELECT v::JSON FROM t"] {
                let error = c
                    .query(sql)
                    .err()
                    .unwrap_or_else(|| panic!("{sql} succeeded"))
                    .to_string();
                assert!(
                    error.contains("VARIANT exceeds maximum recursion depth of 128"),
                    "{error}"
                );
            }
        }
    });
}

/// What version 0.2.2 left in `fixtures/deep_variant`, and could not read: `log`, of a process that was killed, does not
/// open there for what is in its log, and `file`, after a checkpoint, does not give the values of `t`.
#[test]
fn files_of_an_older_version() {
    on_a_small_stack(|| {
        let folder = Folder::new("older");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/deep_variant");
        for name in ["log.db", "log.db.wal", "file.db"] {
            let packed = std::fs::File::open(fixtures.join(format!("{name}.gz"))).unwrap();
            let mut bytes = Vec::new();
            flate2::read::GzDecoder::new(packed).read_to_end(&mut bytes).unwrap();
            std::fs::write(folder.file(name), bytes).unwrap();
        }
        for name in ["log.db", "file.db"] {
            let path = folder.file(name);
            for step in ["as it was left", "saved again"] {
                let mut c = open(&path);
                run(
                    &mut c,
                    "CREATE TEMP TABLE made AS SELECT id, repeat(b, n) || id || repeat(e, n) AS j FROM (VALUES \
                     (1, 10, '[', ']'), (2, 1500, '[', ']'), (3, 3000, '{\"a\":', '}'), (4, 20, '[', ']')) r(id, n, b, e)",
                );
                check(&mut c, "t", &format!("{name}, {step}"));
                assert_eq!(value(&mut c, "SELECT list(a ORDER BY a)::VARCHAR FROM other"), "[5, 6]");
                // the key is there, too
                assert!(c.query("INSERT INTO t VALUES (4, 1::VARIANT)").is_err());
                run(&mut c, "CHECKPOINT");
            }
        }
    });
}
