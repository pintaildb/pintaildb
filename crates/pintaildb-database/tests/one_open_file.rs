//! A database file is open once in a process: from before it is opened until it has closed, its last checkpoint
//! included (`open_files`). Two databases on one file would lose each other's commits.

use pintaildb_common::vector::DataChunk;
use pintaildb_core::function::udf::{CopyToBindInput, CopyToBound, CopyToSink, CopyToUdf, UserCopyFunction};
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("pintail-one-open-file-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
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

/// Runs `body`, which has to end: a test of threads that wait for each other would never fail otherwise.
fn in_time(body: impl FnOnce() + Send + 'static) {
    let (done, ended) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    match ended.recv_timeout(Duration::from_secs(120)) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("threads wait for each other for ever"),
        // it ended, or panicked
        _ => thread.join().unwrap(),
    }
}

fn run(connection: &mut ClientContext, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn fails(connection: &mut ClientContext, sql: &str, with: &str) {
    let error = connection.query(sql).expect_err(sql).to_string();
    assert!(error.contains(with), "{sql}: {error}");
}

fn number(connection: &mut ClientContext, sql: &str) -> i64 {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.value(0, 0).try_to_string().unwrap().parse().unwrap()
}

fn open(path: &Path) -> Arc<DatabaseInstance> {
    DatabaseInstance::open_file(path, false).unwrap()
}

/// What ATTACH, DETACH and what comes between them may say when others do the same at once.
fn is_expected(error: &str) -> bool {
    [
        "Unique file handle conflict",
        "not found",
        "other write transactions active",
        "does not exist",
        "already exists",
    ]
    .iter()
    .any(|expected| error.contains(expected))
}

/// `connections` attach, write to and detach `files` files, `rounds` times, from one database in memory each if
/// `apart`, else from one they share. Everything that was confirmed is there afterwards.
fn attach_and_detach(name: &'static str, connections: usize, files: usize, rounds: usize, apart: bool) {
    in_time(move || {
        let folder = Folder::new(name);
        let shared = DatabaseInstance::new();
        let confirmed = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for connection in 0..connections {
                let (folder, confirmed) = (&folder, &confirmed);
                let db = if apart { DatabaseInstance::new() } else { shared.clone() };
                scope.spawn(move || {
                    let mut c = ClientContext::new(db);
                    let mut try_to = |sql: String| match c.query(&sql) {
                        Ok(_) => true,
                        Err(error) => {
                            assert!(is_expected(&error.to_string()), "{sql}: {error}");
                            false
                        }
                    };
                    for round in 0..rounds {
                        for file in 0..files {
                            let path = folder.file(&format!("m{file}.db"));
                            try_to(format!("ATTACH IF NOT EXISTS '{}'", path.display()));
                            let table = format!("t{connection}_{round}");
                            if connection % 2 == 1 {
                                try_to(format!("SELECT count(*) FROM m{file}.t0_{round}"));
                            } else if try_to(format!("CREATE TABLE m{file}.{table} AS SELECT {round} AS i")) {
                                confirmed.lock().unwrap().push((file, table));
                            }
                            if (connection + round) % 7 == 0 {
                                try_to(format!("CHECKPOINT m{file}"));
                            }
                            try_to(format!("DETACH m{file}"));
                        }
                    }
                });
            }
        });
        drop(shared);
        let confirmed = confirmed.into_inner().unwrap();
        assert!(!confirmed.is_empty());
        for file in 0..files {
            let path = folder.file(&format!("m{file}.db"));
            let mut c = ClientContext::new(open(&path));
            for (_, table) in confirmed.iter().filter(|(of, _)| *of == file) {
                assert_eq!(number(&mut c, &format!("SELECT count(*) FROM {table}")), 1);
            }
        }
    });
}

#[test]
fn many_attach_and_detach_the_same_files() {
    attach_and_detach("many", 24, 4, 6, false);
}

#[test]
fn a_few_attach_and_detach_one_file() {
    attach_and_detach("few", 4, 1, 80, false);
}

#[test]
fn databases_apart_attach_and_detach_the_same_files() {
    attach_and_detach("apart", 8, 2, 12, true);
}

#[test]
fn an_open_file_is_not_opened_again() {
    let folder = Folder::new("twice");
    let path = folder.file("a.db");
    let first = open(&path);
    run(
        &mut ClientContext::new(first.clone()),
        "CREATE TABLE t AS SELECT 1 AS i",
    );
    let error = DatabaseInstance::open_file(&path, false).unwrap_err().to_string();
    assert!(error.contains("already attached by database \"a\""), "{error}");
    // nor under another spelling, or only to read, or by ATTACH in another database
    assert!(DatabaseInstance::open_file(&folder.0.join(".").join("a.db"), false).is_err());
    assert!(DatabaseInstance::open_file(&path, true).is_err());
    let mut other = ClientContext::new(DatabaseInstance::new());
    fails(
        &mut other,
        &format!("ATTACH '{}' AS b", path.display()),
        "Unique file handle conflict",
    );
    drop(first);
    // several may read one file
    let readers: Vec<_> = (0..3)
        .map(|_| DatabaseInstance::open_file(&path, true).unwrap())
        .collect();
    for reader in &readers {
        assert_eq!(
            number(&mut ClientContext::new(reader.clone()), "SELECT count(*) FROM t"),
            1
        );
    }
    assert!(DatabaseInstance::open_file(&path, false).is_err());
    drop(readers);
    run(&mut other, &format!("ATTACH '{}' AS b", path.display()));
    assert!(DatabaseInstance::open_file(&path, false).is_err());
    run(&mut other, "DETACH b");
    drop(open(&path));
    // a file that could not be opened is free again
    std::fs::write(folder.file("b.db"), vec![7u8; 20_000]).unwrap();
    assert!(DatabaseInstance::open_file(&folder.file("b.db"), false).is_err());
    std::fs::remove_file(folder.file("b.db")).unwrap();
    drop(open(&folder.file("b.db")));
}

#[test]
fn an_open_waits_for_a_database_that_closes() {
    in_time(|| {
        let folder = Folder::new("closing");
        let path = folder.file("a.db");
        run(&mut ClientContext::new(open(&path)), "CREATE TABLE t(i INTEGER)");
        let opened = Mutex::new(Some(open(&path)));
        for round in 0..100 {
            let first = opened.lock().unwrap().take().unwrap();
            run(
                &mut ClientContext::new(first.clone()),
                &format!("INSERT INTO t SELECT {round} FROM range(500)"),
            );
            let going = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let (going, path) = (&going, &path);
                scope.spawn(move || {
                    going.store(true, Ordering::SeqCst);
                    drop(first);
                });
                while !going.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                // the first may not have begun to go away yet
                let second = loop {
                    match DatabaseInstance::open_file(path, false) {
                        Ok(second) => break second,
                        Err(error) => assert!(is_expected(&error.to_string()), "{error}"),
                    }
                };
                *opened.lock().unwrap() = Some(second);
            });
        }
        let last = opened.lock().unwrap().take().unwrap();
        assert_eq!(number(&mut ClientContext::new(last), "SELECT count(*) FROM t"), 50_000);
    });
}

#[test]
fn attach_if_not_exists_waits_for_another() {
    in_time(|| {
        let folder = Folder::new("not-exists");
        for round in 0..20 {
            let path = folder.file(&format!("a{round}.db"));
            let db = DatabaseInstance::new();
            std::thread::scope(|scope| {
                for connection in 0..8 {
                    let (db, path) = (db.clone(), &path);
                    scope.spawn(move || {
                        let mut c = ClientContext::new(db);
                        // half of them in a transaction, which takes no lock for its statements
                        if connection % 2 == 0 {
                            run(&mut c, "BEGIN");
                        }
                        run(&mut c, &format!("ATTACH IF NOT EXISTS '{}' AS a", path.display()));
                        run(&mut c, "SELECT count(*) FROM a.sqlite_master");
                    });
                }
            });
        }
    });
}

#[test]
fn one_name_goes_to_one_file() {
    in_time(|| {
        let folder = Folder::new("name");
        for round in 0..20 {
            let db = DatabaseInstance::new();
            let attached = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for connection in 0..6 {
                    let (db, attached) = (db.clone(), &attached);
                    let path = folder.file(&format!("{round}_{connection}.db"));
                    scope.spawn(move || {
                        let mut c = ClientContext::new(db);
                        run(&mut c, "BEGIN");
                        match c.query(&format!("ATTACH '{}' AS a", path.display())) {
                            Ok(_) => {
                                attached.fetch_add(1, Ordering::SeqCst);
                                run(&mut c, "COMMIT");
                            }
                            Err(error) => assert!(error.to_string().contains("already exists"), "{error}"),
                        }
                    });
                }
            });
            assert_eq!(attached.into_inner(), 1);
        }
    });
}

#[test]
fn a_transaction_keeps_a_detached_database() {
    let folder = Folder::new("transaction");
    let path = folder.file("a.db");
    let db = DatabaseInstance::new();
    let (mut writer, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db));
    run(&mut writer, &format!("ATTACH '{}' AS a", path.display()));
    run(&mut writer, "CREATE TABLE a.t(i INTEGER)");
    run(&mut writer, "BEGIN");
    run(&mut writer, "INSERT INTO a.t VALUES (1)");
    run(&mut other, "DETACH a");
    let attach = format!("ATTACH '{}' AS a", path.display());
    fails(&mut other, &attach, "in the process of being detached");
    fails(
        &mut other,
        &attach.replace("ATTACH", "ATTACH IF NOT EXISTS"),
        "in the process of being detached",
    );
    assert!(DatabaseInstance::open_file(&path, false).is_err());
    run(&mut writer, "COMMIT");
    run(&mut other, &attach);
    assert_eq!(number(&mut other, "SELECT count(*) FROM a.t"), 1);
}

#[test]
fn the_database_of_the_connections_is_detached_while_they_use_it() {
    let folder = Folder::new("home");
    let path = folder.file("a.db");
    let db = open(&path);
    let (mut writer, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db));
    run(&mut writer, "CREATE TABLE t AS SELECT 1 AS i");
    run(&mut writer, "BEGIN");
    run(&mut writer, "INSERT INTO t VALUES (2)");
    run(&mut other, "ATTACH ':memory:' AS m; USE m; DETACH a");
    let attach = format!("ATTACH '{}' AS b", path.display());
    fails(&mut other, &attach, "in the process of being detached");
    run(&mut writer, "COMMIT");
    run(&mut other, &attach);
    assert_eq!(number(&mut other, "SELECT count(*) FROM b.t"), 2);
    // it takes nothing more, as its file is another database's
    fails(&mut writer, "INSERT INTO t VALUES (3)", "does not exist");
    run(&mut other, "INSERT INTO b.t VALUES (4)");
    drop((writer, other));
    assert_eq!(number(&mut ClientContext::new(open(&path)), "SELECT sum(i) FROM t"), 7);
}

#[test]
fn others_write_while_the_database_of_the_connections_is_detached() {
    in_time(|| {
        let folder = Folder::new("home-race");
        for round in 0..30 {
            let path = folder.file(&format!("a{round}.db"));
            let db = open(&path);
            run(&mut ClientContext::new(db.clone()), "CREATE TABLE t(i INTEGER)");
            let confirmed = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for connection in 0..4 {
                    let (db, confirmed) = (db.clone(), &confirmed);
                    scope.spawn(move || {
                        let mut c = ClientContext::new(db);
                        let sql = ["INSERT INTO t VALUES (1)", "BEGIN; INSERT INTO t VALUES (1); COMMIT"];
                        while c.query(sql[connection % 2]).is_ok() {
                            confirmed.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
                let (db, path) = (db.clone(), &path);
                scope.spawn(move || {
                    let mut c = ClientContext::new(db);
                    run(&mut c, "ATTACH ':memory:' AS m; USE m");
                    std::thread::sleep(Duration::from_millis(5));
                    run(&mut c, &format!("DETACH a{round}"));
                    let attach = format!("ATTACH '{}' AS b", path.display());
                    while let Err(error) = c.query(&attach) {
                        assert!(error.to_string().contains("being detached"), "{error}");
                    }
                    run(&mut c, "INSERT INTO b.t VALUES (1)");
                });
            });
            drop(db);
            let rows = number(&mut ClientContext::new(open(&path)), "SELECT count(*) FROM t");
            assert_eq!(rows, confirmed.into_inner() as i64 + 1);
        }
    });
}

#[test]
fn a_query_of_another_database_keeps_the_ones_it_reads() {
    in_time(|| {
        let folder = Folder::new("read");
        let path = folder.file("a.db");
        let rows = 200_000i64;
        run(
            &mut ClientContext::new(open(&path)),
            &format!("CREATE TABLE t AS SELECT i, 'text ' || i AS s FROM range({rows}) r(i)"),
        );
        let (db, done) = (DatabaseInstance::new(), AtomicBool::new(false));
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let (db, done) = (db.clone(), &done);
                scope.spawn(move || {
                    let mut c = ClientContext::new(db);
                    let sql = "SELECT (count(*) - count(DISTINCT s) + sum(i))::BIGINT FROM a.t, (SELECT 1)";
                    while !done.load(Ordering::SeqCst) {
                        match c.query(sql) {
                            Ok(result) => {
                                let sum = result.value(0, 0).try_to_string().unwrap();
                                assert_eq!(sum, (rows * (rows - 1) / 2).to_string());
                            }
                            Err(error) => assert!(error.to_string().contains("does not exist"), "{error}"),
                        }
                    }
                });
            }
            // each time the table's blocks are written anew, over those that are free
            let mut c = ClientContext::new(db.clone());
            for _ in 0..25 {
                while let Err(error) = c.query(&format!("ATTACH '{}' AS a", path.display())) {
                    assert!(error.to_string().contains("being detached"), "{error}");
                }
                run(&mut c, "CREATE OR REPLACE TABLE a.t AS SELECT * FROM a.t");
                std::thread::sleep(Duration::from_millis(3));
                run(&mut c, "DETACH a");
            }
            done.store(true, Ordering::SeqCst);
        });
    });
}

#[test]
fn a_detach_whose_checkpoint_fails_lets_go_of_the_file() {
    let folder = Folder::new("failed");
    let path = folder.file("a.db");
    let mut c = ClientContext::new(DatabaseInstance::new());
    for round in 1..=3 {
        run(&mut c, &format!("ATTACH '{}' AS a", path.display()));
        run(&mut c, "CREATE TABLE IF NOT EXISTS a.t(i INTEGER)");
        run(&mut c, "INSERT INTO a.t VALUES (1)");
        run(&mut c, "SET debug_checkpoint_abort = 'before_header'");
        fails(&mut c, "DETACH a", "CHECKPOINT during DETACH failed");
        run(&mut c, "SET debug_checkpoint_abort = 'none'");
        // what was confirmed is in the log
        run(&mut c, &format!("ATTACH '{}' AS a", path.display()));
        assert_eq!(number(&mut c, "SELECT count(*) FROM a.t"), round);
        run(&mut c, "DETACH a");
    }
}

/// A copy function as a client registers one, which empties its file.
struct Emptying;

impl CopyToUdf for Emptying {
    fn bind(&self, _: CopyToBindInput) -> pintaildb_common::Result<Arc<dyn CopyToBound>> {
        Ok(Arc::new(Self))
    }
}

impl CopyToBound for Emptying {
    fn initialize(&self, path: &str) -> pintaildb_common::Result<Box<dyn CopyToSink>> {
        std::fs::write(path, b"").unwrap();
        Ok(Box::new(Self))
    }
}

impl CopyToSink for Emptying {
    fn sink(&mut self, _: &DataChunk) -> pintaildb_common::Result<()> {
        Ok(())
    }
    fn finalize(&mut self) -> pintaildb_common::Result<()> {
        Ok(())
    }
}

/// A connection to a database in memory, with the format `emptying`.
fn copier() -> ClientContext {
    let c = ClientContext::new(DatabaseInstance::new());
    c.user_functions().register_copy(UserCopyFunction {
        name: "emptying".into(),
        copy_to: Some(Arc::new(Emptying)),
        copy_from: None,
    });
    c
}

/// No COPY of `c` writes to `path`, in any format: the error has `with` and names the file, which stays as it is.
fn is_not_copied_over(c: &mut ClientContext, path: &Path, with: &str) {
    let before = std::fs::read(path).ok();
    for (query, options) in [
        ("SELECT 1 AS a", ""),
        ("SELECT 1 AS a", "(FORMAT csv)"),
        ("SELECT 1 AS a", "(FORMAT csv, USE_TMP_FILE false)"),
        ("SELECT 1 AS a", "(FORMAT csv, PER_THREAD_OUTPUT, OVERWRITE)"),
        ("SELECT 1 AS a", "(FORMAT json)"),
        ("SELECT 1 AS a", "(FORMAT parquet)"),
        ("SELECT 1 AS a", "(FORMAT parquet, PER_THREAD_OUTPUT, OVERWRITE)"),
        ("SELECT 1 AS a, 2 AS b", "(FORMAT csv, PARTITION_BY (a), OVERWRITE)"),
        ("SELECT 1 AS a, 2 AS b", "(FORMAT parquet, PARTITION_BY (a), OVERWRITE)"),
        ("SELECT 'a'::BLOB AS a", "(FORMAT blob)"),
        ("SELECT 1 AS a", "(FORMAT emptying)"),
    ] {
        let sql = format!("COPY ({query}) TO '{}' {options}", path.display());
        let error = match c.query(&sql) {
            Ok(_) => panic!("{sql}: no error"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains(with), "{sql}: {error}");
        assert!(error.contains(&path.display().to_string()), "{sql}: {error}");
        assert!(std::fs::read(path).ok() == before, "{sql} changed the file");
    }
}

const LOGS: [&str; 3] = [".wal", ".wal.checkpoint", ".wal.recovery"];

#[test]
fn copy_leaves_the_files_of_another_database() {
    let folder = Folder::new("copy");
    let path = folder.file("a.db");
    let db = open(&path);
    let mut owner = ClientContext::new(db.clone());
    run(&mut owner, "CREATE TABLE t AS SELECT 1 AS i; CHECKPOINT");
    run(&mut owner, "INSERT INTO t VALUES (2)");
    let mut c = copier();
    let with = "belongs to database \"a\", which this process has open";
    is_not_copied_over(&mut c, &path, with);
    is_not_copied_over(&mut c, &folder.0.join(".").join("a.db"), with);
    for log in LOGS {
        is_not_copied_over(&mut c, &folder.file(&format!("a.db{log}")), with);
    }
    // prepared before the file was opened
    let later = folder.file("later.db");
    let copy = c
        .prepare(&format!("COPY (SELECT 1 AS a) TO '{}'", later.display()))
        .unwrap();
    let opened = open(&later);
    let error = c.execute_prepared(&copy, &[]).unwrap_err().to_string();
    assert!(error.contains("belongs to database \"later\""), "{error}");
    drop(opened);
    // others next to it are nobody's
    run(&mut c, &format!("COPY (SELECT 1 AS a) TO '{}.csv'", path.display()));
    assert_eq!(number(&mut owner, "SELECT sum(i) FROM t"), 3);
    drop((owner, db));
    assert_eq!(number(&mut ClientContext::new(open(&path)), "SELECT sum(i) FROM t"), 3);
    // nor one that is only read
    let reader = DatabaseInstance::open_file(&path, true).unwrap();
    is_not_copied_over(&mut c, &path, with);
    drop(reader);
    // once it is closed, the file is one like any other
    run(&mut c, &format!("COPY (SELECT 1 AS a) TO '{}'", path.display()));
    assert_eq!(std::fs::read(&path).unwrap(), b"a\n1\n");
}

#[test]
fn copy_leaves_the_files_of_its_own_databases() {
    let folder = Folder::new("copy-own");
    let path = folder.file("a.db");
    let mut c = copier();
    run(
        &mut c,
        &format!("ATTACH '{}' AS a; CREATE TABLE a.t AS SELECT 1 AS i", path.display()),
    );
    is_not_copied_over(&mut c, &path, "belongs to an attached database");
    for log in LOGS {
        is_not_copied_over(
            &mut c,
            &folder.file(&format!("a.db{log}")),
            "belongs to an attached database",
        );
    }
    assert_eq!(number(&mut c, "SELECT i FROM a.t"), 1);
    // and that of the database the connection was made to
    let path = folder.file("b.db");
    let mut c = ClientContext::new(open(&path));
    let copy = format!("COPY (SELECT 1 AS a) TO '{}' (FORMAT parquet)", path.display());
    fails(&mut c, &copy, "belongs to an attached database");
}

#[test]
fn copy_leaves_the_files_of_a_detached_database() {
    let folder = Folder::new("copy-detached");
    let path = folder.file("a.db");
    let db = DatabaseInstance::new();
    let (mut writer, mut other) = (ClientContext::new(db.clone()), ClientContext::new(db));
    run(&mut writer, &format!("ATTACH '{}' AS a", path.display()));
    run(&mut writer, "CREATE TABLE a.t(i INTEGER)");
    run(&mut writer, "BEGIN; INSERT INTO a.t VALUES (1)");
    run(&mut other, "DETACH a");
    let mut c = copier();
    is_not_copied_over(&mut c, &path, "is still being closed");
    is_not_copied_over(&mut c, &folder.file("a.db.wal"), "is still being closed");
    let copy = format!("COPY (SELECT 1 AS a) TO '{}'", path.display());
    fails(&mut other, &copy, "is still being closed");
    run(&mut writer, "COMMIT");
    assert_eq!(number(&mut ClientContext::new(open(&path)), "SELECT i FROM t"), 1);
}

#[cfg(unix)]
#[test]
fn copy_leaves_the_files_of_a_database_opened_through_a_link() {
    let folder = Folder::new("copy-link");
    let (path, link) = (folder.file("a.db"), folder.file("link.db"));
    drop(open(&path));
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let db = open(&link);
    run(&mut ClientContext::new(db.clone()), "CREATE TABLE t AS SELECT 1 AS i");
    let mut c = copier();
    let with = "which this process has open";
    is_not_copied_over(&mut c, &path, with);
    is_not_copied_over(&mut c, &link, with);
    std::fs::hard_link(&path, folder.file("hard.db")).unwrap();
    is_not_copied_over(&mut c, &folder.file("hard.db"), with);
    // the log is next to the link
    is_not_copied_over(&mut c, &folder.file("link.db.wal"), with);
    drop(db);
    assert_eq!(number(&mut ClientContext::new(open(&path)), "SELECT i FROM t"), 1);
}

#[test]
fn copy_does_not_clear_a_folder_with_an_open_database() {
    let folder = Folder::new("copy-folder");
    std::fs::create_dir_all(folder.file("out").join("below")).unwrap();
    let path = folder.file("out").join("below").join("a.db");
    let db = open(&path);
    run(&mut ClientContext::new(db.clone()), "CREATE TABLE t AS SELECT 1 AS i");
    let mut c = copier();
    let copies: Vec<String> = [
        "FORMAT csv, PARTITION_BY (a)",
        "FORMAT csv, PER_THREAD_OUTPUT",
        "FORMAT parquet, PARTITION_BY (a)",
        "FORMAT parquet, PER_THREAD_OUTPUT",
    ]
    .iter()
    .map(|options| {
        let out = folder.file("out");
        format!(
            "COPY (SELECT 1 AS a, 2 AS b) TO '{}' ({options}, OVERWRITE)",
            out.display()
        )
    })
    .collect();
    for copy in &copies {
        fails(&mut c, copy, "a.db\" open");
        assert!(path.exists(), "{copy}");
    }
    // without clearing it, files are added next to the database
    run(&mut c, &copies[0].replace("OVERWRITE", "OVERWRITE_OR_IGNORE"));
    drop(db);
    assert_eq!(number(&mut ClientContext::new(open(&path)), "SELECT i FROM t"), 1);
    run(&mut c, &copies[0]);
    assert!(!path.exists());
}

#[test]
fn copy_from_database_writes_to_an_attached_file() {
    let folder = Folder::new("copy-database");
    let mut c = ClientContext::new(open(&folder.file("a.db")));
    run(&mut c, "CREATE TABLE t AS SELECT 1 AS i");
    run(&mut c, &format!("ATTACH '{}' AS b", folder.file("b.db").display()));
    run(&mut c, "COPY FROM DATABASE a TO b");
    assert_eq!(number(&mut c, "SELECT i FROM b.t"), 1);
}
