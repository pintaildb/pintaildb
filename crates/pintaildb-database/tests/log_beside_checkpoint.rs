//! What is confirmed is there once the file is opened again, whatever became of the write-ahead log: a write that failed
//! partway, a checkpoint that failed beside commits, a process that was killed, and logs earlier versions left.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const SETTINGS: &str = "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown";

fn with(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

fn remove(path: &Path) {
    for suffix in ["", ".wal", ".wal.checkpoint", ".wal.recovery"] {
        let _ = std::fs::remove_file(with(path, suffix));
    }
}

fn file(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("log_beside_{name}.db"));
    remove(&path);
    path
}

fn run(db: &Arc<DatabaseInstance>, sql: &str) {
    ClientContext::new(db.clone())
        .query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn numbers(db: &Arc<DatabaseInstance>) -> Vec<usize> {
    let mut connection = ClientContext::new(db.clone());
    let result = connection.query("SELECT i FROM t ORDER BY i").unwrap();
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap().parse().unwrap())
        .collect()
}

/// What the file has, first opened read-only, then for writing, and then again.
fn reopened(path: &Path, context: &str) -> Vec<usize> {
    let mut found = Vec::new();
    for read_only in [true, false, false] {
        let db = DatabaseInstance::open_file(path, read_only).unwrap_or_else(|error| panic!("{context}: {error}"));
        found.push(numbers(&db));
        assert_eq!(
            db.take_warnings(),
            Vec::<String>::new(),
            "{context}: a crash is no damage"
        );
    }
    assert!(found[0] == found[1] && found[1] == found[2], "{context}: {found:?}");
    assert!(!with(path, ".wal.checkpoint").exists(), "{context}");
    found.remove(0)
}

/// A disk takes part of a commit and is full, and then has room again: that commit failed, and no later one is confirmed
/// that could not be read behind it.
#[test]
fn a_commit_the_disk_takes_part_of() {
    // the part it took may stay, where taking it back fails too
    for (first, keep_part) in [(true, false), (true, true), (false, false), (false, true)] {
        for room in [0, 1, 7, 8, 16, 20, 40, 100, 1000, 5000] {
            let path = file("part");
            let db = DatabaseInstance::open_file(&path, false).unwrap();
            run(&db, SETTINGS);
            run(&db, "CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1)");
            if first {
                // the commit that fails starts a log
                run(&db, "CHECKPOINT");
            }
            db.leave_room_in_log(room, keep_part);
            let mut connection = ClientContext::new(db.clone());
            assert!(
                connection
                    .query("INSERT INTO t SELECT range + 100 FROM range(5000)")
                    .is_err()
            );
            for sql in ["INSERT INTO t VALUES (2)", "CHECKPOINT", "INSERT INTO t VALUES (3)"] {
                assert!(connection.query(sql).is_err(), "{sql} with room for {room}");
            }
            drop((connection, db));
            assert_eq!(reopened(&path, &format!("room for {room}")), [1]);
        }
    }
}

/// The same of the marker that a checkpoint puts in the log.
#[test]
fn a_marker_the_disk_takes_part_of() {
    for (room, keep_part) in [0, 1, 8, 20, 30, 45]
        .into_iter()
        .flat_map(|room| [(room, false), (room, true)])
    {
        let path = file("marker");
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        run(&db, SETTINGS);
        run(&db, "CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1)");
        db.leave_room_in_log(room, keep_part);
        let mut connection = ClientContext::new(db.clone());
        assert!(connection.query("CHECKPOINT").is_err(), "room for {room}");
        assert!(connection.query("INSERT INTO t VALUES (2)").is_err(), "room for {room}");
        drop((connection, db));
        assert_eq!(reopened(&path, &format!("room for {room}")), [1]);
    }
}

/// Connections commit while a checkpoint fails, asked for or by itself: what was confirmed is in the file afterwards,
/// and nothing else.
#[test]
fn commits_beside_a_checkpoint_that_fails() {
    const POINTS: [&str; 5] = [
        "after_free_list_write",
        "before_header",
        "before_header_non_fatal",
        "before_truncate",
        "before_wal_finish",
    ];
    for by_itself in [false, true] {
        for point in POINTS {
            for round in 0..4 {
                let path = file("fails");
                let db = DatabaseInstance::new();
                run(&db, &format!("ATTACH '{}' AS m; {SETTINGS}", path.display()));
                run(&db, "CREATE TABLE m.t(i INTEGER)");
                run(&db, &format!("SET debug_checkpoint_abort='{point}'"));
                if by_itself {
                    run(&db, "SET checkpoint_threshold='3KB'");
                }
                let confirmed = Mutex::new(BTreeSet::new());
                std::thread::scope(|scope| {
                    for writer in 0..8 {
                        let (db, confirmed) = (&db, &confirmed);
                        scope.spawn(move || {
                            let mut connection = ClientContext::new(db.clone());
                            for i in (0..20).map(|k| writer * 100 + k) {
                                let result = connection.query(&format!("INSERT INTO m.t VALUES ({i})"));
                                if result.is_ok_or_durable() {
                                    confirmed.lock().unwrap().insert(i);
                                }
                            }
                        });
                    }
                    if !by_itself {
                        scope.spawn(|| {
                            std::thread::sleep(std::time::Duration::from_millis(round * 3));
                            assert!(ClientContext::new(db.clone()).query("CHECKPOINT m").is_err());
                        });
                    }
                });
                drop(db);
                let confirmed: Vec<usize> = confirmed.into_inner().unwrap().into_iter().collect();
                assert_eq!(reopened(&path, &format!("{point}, by itself: {by_itself}")), confirmed);
            }
        }
    }
}

trait Confirmed {
    fn is_ok_or_durable(&self) -> bool;
}

impl<T> Confirmed for pintaildb_common::Result<T> {
    fn is_ok_or_durable(&self) -> bool {
        match self {
            Ok(_) => true,
            Err(error) => error.message.contains("COMMIT succeeded and is durable"),
        }
    }
}

/// The files of a database with `INSERT INTO t VALUES (2)` in the log, and what the log gets next.
struct Parts {
    /// the file, before a checkpoint and after one that stopped before it was done with the log
    before: Vec<u8>,
    after: Vec<u8>,
    /// the log with the commit
    log: Vec<u8>,
    /// the marker of a checkpoint, of one that didn't and one that did get to the header
    marker: Vec<u8>,
    finished_marker: Vec<u8>,
    /// a commit after that
    next: Vec<u8>,
    /// the log that commit starts after the checkpoint
    second: Vec<u8>,
}

fn parts(name: &str, sql: &str) -> Parts {
    let path = file(name);
    let wal = with(&path, ".wal");
    let read = |path: &Path| std::fs::read(path).unwrap();
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    run(
        &db,
        &format!("{SETTINGS}; CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1); CHECKPOINT"),
    );
    drop(db);
    let start = read(&path);
    // each from the same file, so that they have its identifier
    let stopped = |point: &str| {
        remove(&path);
        std::fs::write(&path, &start).unwrap();
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        run(&db, SETTINGS);
        run(&db, "INSERT INTO t VALUES (2)");
        let log = read(&wal);
        run(&db, &format!("SET debug_checkpoint_abort='{point}'"));
        assert!(ClientContext::new(db.clone()).query("CHECKPOINT").is_err());
        drop(db);
        (log.clone(), read(&wal)[log.len()..].to_vec(), read(&path))
    };
    let (log, marker, _) = stopped("before_header");
    let (same, finished_marker, after) = stopped("before_wal_finish");
    assert_eq!(log, same);
    let following = |checkpoint: bool| {
        remove(&path);
        std::fs::write(&path, &start).unwrap();
        let db = DatabaseInstance::open_file(&path, false).unwrap();
        run(&db, SETTINGS);
        run(&db, "INSERT INTO t VALUES (2)");
        if checkpoint {
            run(&db, "CHECKPOINT");
        }
        run(&db, sql);
        drop(db);
        read(&wal)
    };
    let next = following(false)[log.len()..].to_vec();
    let second = following(true);
    Parts {
        before: start,
        after,
        log,
        marker,
        finished_marker,
        next,
        second,
    }
}

/// A file as versions up to 0.1.3 left it when commits waited for a checkpoint that failed, and as the baseline leaves
/// it, whose commits during a checkpoint go to a second log.
#[test]
fn logs_with_commits_behind_a_marker() {
    let p = parts("parts", "INSERT INTO t VALUES (3)");
    let twice = [&p.next[..], &parts("parts", "INSERT INTO t VALUES (4)").next].concat();
    let none: &[u8] = &[];
    // (the file, its log, its second log, what is there)
    type Case<'a> = (&'a str, &'a [u8], Vec<u8>, &'a [u8], &'a [usize]);
    let cases: [Case; 9] = [
        ("unfinished", &p.before, [&p.log[..], &p.marker].concat(), none, &[1, 2]),
        (
            "finished",
            &p.after,
            [&p.log[..], &p.finished_marker].concat(),
            none,
            &[1, 2],
        ),
        (
            "behind unfinished",
            &p.before,
            [&p.log[..], &p.marker, &twice].concat(),
            none,
            &[1, 2, 3, 4],
        ),
        (
            "behind finished",
            &p.after,
            [&p.log[..], &p.finished_marker, &twice].concat(),
            none,
            &[1, 2, 3, 4],
        ),
        (
            "torn behind finished",
            &p.after,
            [&p.log[..], &p.finished_marker, &p.next, &twice[..30]].concat(),
            none,
            &[1, 2, 3],
        ),
        (
            "torn after finished",
            &p.after,
            [&p.log[..], &p.finished_marker, &p.next[..30]].concat(),
            none,
            &[1, 2],
        ),
        (
            "second, unfinished",
            &p.before,
            [&p.log[..], &p.marker].concat(),
            &p.second,
            &[1, 2, 3],
        ),
        (
            "second, finished",
            &p.after,
            [&p.log[..], &p.finished_marker].concat(),
            &p.second,
            &[1, 2, 3],
        ),
        // the crash after the logs were put together
        (
            "second, merged",
            &p.before,
            [&p.log[..], &p.next].concat(),
            &p.second,
            &[1, 2, 3],
        ),
    ];
    for (name, data, log, second, expected) in &cases {
        let path = file("behind");
        let write = || {
            std::fs::write(&path, data).unwrap();
            std::fs::write(with(&path, ".wal"), log).unwrap();
            std::fs::write(with(&path, ".wal.recovery"), b"left over").unwrap();
            if !second.is_empty() {
                std::fs::write(with(&path, ".wal.checkpoint"), second).unwrap();
            }
        };
        write();
        assert_eq!(&reopened(&path, name), expected, "{name}");
        // and with a commit and another checkpoint that fails before all else
        for point in ["before_header", "before_wal_finish"] {
            remove(&path);
            write();
            let db = DatabaseInstance::open_file(&path, false).unwrap();
            run(&db, &format!("{SETTINGS}; INSERT INTO t VALUES (9)"));
            run(&db, &format!("SET debug_checkpoint_abort='{point}'"));
            assert!(ClientContext::new(db.clone()).query("CHECKPOINT").is_err());
            drop(db);
            let expected: Vec<usize> = expected.iter().copied().chain([9]).collect();
            assert_eq!(reopened(&path, name), expected, "{name}, then {point}");
        }
    }
}

/// An UPDATE or DELETE names rows by ids that a finished checkpoint may have changed: with one, such a file is left as
/// it is.
#[test]
fn a_delete_behind_a_finished_marker_is_refused() {
    let p = parts("parts_delete", "DELETE FROM t WHERE i = 1");
    let path = file("delete");
    let log = [&p.log[..], &p.finished_marker, &p.next].concat();
    std::fs::write(&path, &p.after).unwrap();
    std::fs::write(with(&path, ".wal"), &log).unwrap();
    for read_only in [true, false] {
        let Err(error) = DatabaseInstance::open_file(&path, read_only) else {
            panic!("it can't be told");
        };
        assert!(error.message.contains("behind the marker of a checkpoint"), "{error}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), p.after);
    assert_eq!(std::fs::read(with(&path, ".wal")).unwrap(), log);
    // one that didn't get to the header changed nothing
    std::fs::write(&path, &p.before).unwrap();
    std::fs::write(with(&path, ".wal"), [&p.log[..], &p.marker, &p.next].concat()).unwrap();
    assert_eq!(reopened(&path, "unfinished"), [2]);
}

/// An attached database goes on once it is detached and attached again.
#[test]
fn attached_again_after_a_failed_write() {
    let path = file("attached");
    let db = DatabaseInstance::open_file(&path, false).unwrap();
    run(
        &db,
        &format!("{SETTINGS}; CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1)"),
    );
    drop(db);
    let attach = format!("ATTACH '{}' AS m", path.display());
    let db = DatabaseInstance::new();
    let mut connection = ClientContext::new(db.clone());
    // its log can't be written as it is opened, as on a disk that is still full: it can be read
    let wal = with(&path, ".wal");
    let mut permissions = std::fs::metadata(&wal).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&wal, permissions.clone()).unwrap();
    // (not so for who may write any file)
    if std::fs::OpenOptions::new().write(true).open(&wal).is_err() {
        connection.query(&attach).unwrap();
        assert_eq!(connection.query("FROM m.t").unwrap().row_count(), 1);
        let error = connection.query("INSERT INTO m.t VALUES (5)").err().unwrap();
        assert!(error.message.contains("can only be read"), "{error}");
        connection.query("DETACH m").unwrap();
    }
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&wal, permissions).unwrap();
    connection.query(&attach).unwrap();
    connection.query("INSERT INTO m.t VALUES (2)").unwrap();
    drop((connection, db));
    assert_eq!(reopened(&path, "attached"), [1, 2]);
}

const KILLED: &str = "PINTAILDB_TEST_KILLED";

/// Not a test: the process that [`a_killed_process_leaves_what_it_confirmed`] kills.
#[test]
fn killed_process() {
    let Ok(path) = std::env::var(KILLED) else { return };
    let db = DatabaseInstance::open_file(Path::new(&path), false).unwrap();
    run(&db, "SET checkpoint_threshold='20KB'; CREATE TABLE t(i INTEGER)");
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let db = &db;
            scope.spawn(move || {
                let mut connection = ClientContext::new(db.clone());
                for k in 0.. {
                    let i = writer * 1_000_000 + k;
                    connection.query(&format!("INSERT INTO t VALUES ({i})")).unwrap();
                    eprintln!("+{i}");
                    if k % 5 == 4 {
                        connection.query(&format!("DELETE FROM t WHERE i = {}", i - 2)).unwrap();
                        eprintln!("-{}", i - 2);
                    }
                }
            });
        }
        loop {
            run(&db, "CHECKPOINT");
        }
    });
}

/// A process killed beside commits and checkpoints: every confirmed INSERT is there and every confirmed DELETE done.
#[test]
fn a_killed_process_leaves_what_it_confirmed() {
    for round in 0..8u64 {
        let path = file("killed");
        let output = with(&path, ".out");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "killed_process", "--nocapture"])
            .env(KILLED, &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&output).unwrap())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400 + round * 73));
        // a slow machine takes longer to confirm enough
        let started = std::time::Instant::now();
        let confirmed = || std::fs::read_to_string(&output).unwrap().matches('+').count();
        while confirmed() <= 11 && started.elapsed().as_secs() < 60 && child.try_wait().unwrap().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(&output).unwrap()
        );
        // SIGKILL
        child.kill().unwrap();
        child.wait().unwrap();
        let output = std::fs::read_to_string(&output).unwrap();
        let of = |sign: char| -> BTreeSet<usize> {
            let whole = output.rsplit_once('\n').map_or("", |(whole, _)| whole);
            whole
                .lines()
                .filter_map(|line| line.strip_prefix(sign)?.parse().ok())
                .collect()
        };
        let (inserted, deleted) = (of('+'), of('-'));
        assert!(inserted.len() > 10, "{output}");
        let found: BTreeSet<usize> = reopened(&path, "killed").into_iter().collect();
        for i in &inserted {
            // the DELETE of it may have been under way
            let deleting = i % 5 == 2 && inserted.contains(&(i + 2));
            assert!(found.contains(i) || deleting, "round {round}: {i} is lost");
        }
        assert!(found.is_disjoint(&deleted), "round {round}: deleted rows are back");
        let unconfirmed = found.difference(&inserted).count();
        assert!(
            unconfirmed <= 4,
            "round {round}: {unconfirmed} rows that nobody confirmed"
        );
    }
}
