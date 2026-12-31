//! A checkpoint that stops at any point, as a killed process and a power cut stop it, leaves a file that opens with all
//! that was confirmed, and so does a power cut after a large commit. What is done to the file is recorded, and put
//! together again up to each point: whole writes, a part of one, and, for a power cut, any of the writes that came after
//! the last sync.

mod checkpoints;

use checkpoints::*;
use pintaildb_core::storage::block_manager::FileChange;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::Path;
use std::sync::Arc;

/// Every kind of file, each at many more points. After a change to checkpoints, run it with
/// `cargo test -p pintaildb-database --test interrupted_checkpoint -- --ignored`.
#[test]
#[ignore = "takes minutes in a debug build"]
fn every_point_of_every_kind() {
    killed(&KINDS, true);
    power_cuts(&KINDS, 6);
    put_right(&KINDS, true);
    damaged(&KINDS);
    recovered(&KINDS);
    large_commits(&KINDS, 8);
    let all = [
        AfterCut::Little,
        AfterCut::Growth,
        AfterCut::AnotherCut,
        AfterCut::AnotherCrash,
    ];
    crashes_after_cut(cut_kinds().flat_map(|kind| all.map(|then| (kind, then))), 500);
}

#[test]
fn a_killed_checkpoint_loses_nothing() {
    killed(&FEW_KINDS, false);
}

fn killed(kinds: &[Kind], all: bool) {
    for &kind in kinds {
        let name = format!("killed_{}_{:?}", kind.block_size, kind.cipher.unwrap_or("plain"));
        let checkpoint = Checkpoint::new(&name, kind);
        assert!(checkpoint.written_over() > 0, "{kind:?}: no block is written over");
        assert!(
            kind.block_size > 16384 || checkpoint.written_over() > 1,
            "{kind:?}: just one block is"
        );
        let path = file(&format!("{name}_state"));
        checkpoint.killed(all, &mut |state, bytes| checkpoint.check(&path, &state, &bytes));
    }
}

#[test]
fn a_power_cut_in_a_checkpoint_loses_nothing() {
    power_cuts(&FEW_KINDS, 2);
}

fn power_cuts(kinds: &[Kind], rounds: usize) {
    for &kind in kinds {
        let name = format!("power_{}_{:?}", kind.block_size, kind.cipher.unwrap_or("plain"));
        let checkpoint = Checkpoint::new(&name, kind);
        let path = file(&format!("{name}_state"));
        checkpoint.power_cut(rounds, &mut |state, bytes| checkpoint.check(&path, &state, &bytes));
    }
}

/// Where the last block that `checkpoint` writes over is, and the change that does it.
fn last_over(checkpoint: &Checkpoint) -> (usize, usize) {
    let over = checkpoint
        .changes
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, change)| match change {
            FileChange::Write { location, bytes }
                if bytes.len() == checkpoint.kind.block_size && checkpoint.writes_over(*location) =>
            {
                Some((*location as usize, at))
            }
            _ => None,
        });
    over.expect("a block is written over")
}

fn error(kind: Kind, path: &Path, read_only: bool) -> String {
    let error = kind.attach(path, read_only).and_then(|db| contents(&db)).err();
    error.expect("the file is damaged").message
}

/// A crash in the middle of putting a block right leaves its copy, from which the next open does it again.
#[test]
fn a_crash_while_a_block_is_put_right_loses_nothing() {
    put_right(&FEW_KINDS, false);
}

fn put_right(kinds: &[Kind], all: bool) {
    for &kind in kinds {
        let name = format!("repair_{}_{:?}", kind.block_size, kind.cipher.unwrap_or("plain"));
        let checkpoint = Checkpoint::new(&name, kind);
        let (location, at) = last_over(&checkpoint);
        let mut torn = checkpoint.up_to(at);
        let FileChange::Write { bytes, .. } = &checkpoint.changes[at] else {
            unreachable!()
        };
        apply(&mut torn, location, &bytes[..8]);
        let path = file(&format!("{name}_state"));
        std::fs::write(&path, &torn).unwrap();
        // no log and nothing changed, so that opening it does nothing else
        drop(kind.attach(&path, false).unwrap());
        let whole = std::fs::read(&path).unwrap();
        let block = location..location + kind.block_size;
        assert!(whole[..location] == torn[..location]);
        assert!(whole[block.end..] == torn[block.end..]);
        assert!(
            whole[block.clone()] != torn[block.clone()],
            "{kind:?}: it wasn't put right"
        );
        let cuts = [40, 0, 8, PAGE, 3 * PAGE, kind.block_size - 1];
        for &cut in &cuts[..if all { cuts.len() } else { 1 }] {
            let mut again = torn.clone();
            again[location..location + cut].copy_from_slice(&whole[location..location + cut]);
            checkpoint.check(
                &path,
                &format!("stopped {cut} bytes into putting a block right"),
                &again,
            );
        }
    }
}

/// Neither a copy made for another checkpoint nor one that is not whole is used, and no copy hides other damage.
#[test]
fn a_damaged_block_without_its_copy_is_an_error() {
    damaged(&FEW_KINDS);
}

fn damaged(kinds: &[Kind]) {
    for &kind in kinds {
        let name = format!("damaged_{}_{:?}", kind.block_size, kind.cipher.unwrap_or("plain"));
        let first = Checkpoint::new(&name, kind);
        let path = file(&format!("{name}_state"));
        let after = first.up_to(first.changes.len());
        std::fs::write(&path, &after).unwrap();
        let second = checkpoint(kind, &path, "INSERT INTO m.t2(i, s) VALUES (7, 'more')");
        let (location, at) = last_over(&second);
        let FileChange::Write { bytes, .. } = &second.changes[at] else {
            unreachable!()
        };
        let mut torn = second.up_to(at);
        apply(&mut torn, location, &bytes[..8]);
        second.check(&path, "with its copy", &torn);

        let refused = |name: &str, bytes: &[u8]| {
            for read_only in [true, false] {
                remove(&path);
                std::fs::write(&path, bytes).unwrap();
                let error = error(kind, &path, read_only);
                let expected = ["does not match stored checksum", "Computed AES tag differs"];
                assert!(
                    expected.iter().any(|text| error.contains(text)),
                    "{kind:?}, {name}: {error}"
                );
                assert!(std::fs::read(&path).unwrap() == bytes, "{kind:?}, {name}: it changed");
            }
        };
        // the copies of the first checkpoint, in the place of those of the second
        let mut stale = torn[..second.before.len()].to_vec();
        for change in &first.changes {
            if let FileChange::Write { location, bytes } = change
                && !first.writes_over(*location)
            {
                stale.extend_from_slice(bytes);
            }
        }
        assert!(stale.len() > second.before.len());
        refused("stale copies", &stale);
        refused("no copy", &torn[..second.before.len()]);
        // copies that are not whole themselves
        let mut both = torn.clone();
        for block in (HEADERS..both.len()).step_by(kind.block_size) {
            if block >= second.before.len() {
                both[block + 100] ^= 1;
            }
        }
        refused("damaged copies", &both);
        // a file that was closed, damaged later
        let mut closed = second.before.clone();
        closed[location + 100] ^= 1;
        refused("no crash", &closed);
    }
}

/// Rows written ahead of a checkpoint are in blocks that only the log names. The checkpoint that opening the file makes
/// of them leaves those alone, also where it writes the rows again, as the log is all there is until its header is written.
#[test]
fn a_crash_while_a_log_is_recovered_loses_nothing() {
    recovered(&FEW_KINDS);
}

fn recovered(kinds: &[Kind]) {
    for &kind in kinds {
        let path = file(&format!(
            "recovery_{}_{:?}",
            kind.block_size,
            kind.cipher.unwrap_or("plain")
        ));
        let db = kind.attach(&path, false).unwrap();
        let rows = "SELECT i, repeat('x', i % 300) AS s, i / 3 AS d FROM range";
        run(
            &db,
            &format!("CREATE TABLE m.gone AS {rows}(20000) r(i); CREATE TABLE m.t AS {rows}(10) r(i)"),
        );
        run(&db, "CHECKPOINT m");
        run(&db, "DROP TABLE m.gone; CHECKPOINT m");
        // rows in the log itself, and then rows in the blocks that are free now
        run(&db, "INSERT INTO m.t VALUES (-1, 'in the log', 0.5)");
        run(&db, &format!("INSERT INTO m.t {rows}(6000) r(i)"));
        let expected = contents(&db).unwrap();
        drop(db);
        let before = std::fs::read(&path).unwrap();
        let log = std::fs::read(with(&path, ".wal")).unwrap();
        drop(kind.attach(&path, false).unwrap());
        assert!(!with(&path, ".wal").exists(), "{kind:?}: the log is recovered");
        // all of that checkpoint but its header
        let mut stopped = before.clone();
        let after = std::fs::read(&path).unwrap();
        apply(&mut stopped, HEADERS, &after[HEADERS..]);
        std::fs::write(&path, &stopped).unwrap();
        std::fs::write(with(&path, ".wal"), &log).unwrap();
        for read_only in [true, false, true] {
            let db = kind
                .attach(&path, read_only)
                .unwrap_or_else(|error| panic!("{kind:?}: {error}"));
            assert_eq!(contents(&db).unwrap(), expected, "{kind:?}, read-only: {read_only}");
        }
    }
}

/// The rows of a large commit are in blocks of the file, which the disk has before the log names them.
#[test]
fn a_power_cut_after_a_large_commit_loses_nothing() {
    large_commits(&FEW_KINDS, 3);
}

fn large_commits(kinds: &[Kind], rounds: usize) {
    const ROWS: &str = "SELECT i, repeat('x', i % 300) AS s, i / 3 AS d FROM range";
    for &kind in kinds {
        let name = format!("large_{}_{}", kind.block_size, kind.cipher.unwrap_or("plain"));
        let (path, cut, csv) = (file(&name), file(&format!("{name}_cut")), file(&format!("{name}_csv")));
        let db = kind.attach(&path, false).unwrap();
        run(
            &db,
            &format!("COPY ({ROWS}(9000) r(i)) TO '{}' (FORMAT csv)", csv.display()),
        );
        run(
            &db,
            &format!("CREATE TABLE m.gone AS {ROWS}(9000) r(i); CREATE TABLE m.t AS {ROWS}(10) r(i)"),
        );
        // some of the rows go to blocks that are free, and others to new ones
        run(&db, "CHECKPOINT m; DROP TABLE m.gone; CHECKPOINT m");
        // enough row groups that threads write most of them before the commit
        let parquet = file(&format!("{name}_parquet"));
        run(
            &db,
            &format!(
                "COPY ({ROWS}(30000) r(i)) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048)",
                parquet.display()
            ),
        );
        let parquet = parquet.display();
        let commits = [
            (true, format!("INSERT INTO m.t {ROWS}(5000) r(i)")),
            (false, "INSERT INTO m.t VALUES (-1, 'one row', 0.5)".to_string()),
            (true, format!("CREATE TABLE m.u AS {ROWS}(7000) r(i)")),
            (true, format!("COPY m.t FROM '{}' (FORMAT csv)", csv.display())),
            (
                true,
                format!("BEGIN; INSERT INTO m.t {ROWS}(3000) r(i); INSERT INTO m.u {ROWS}(4096) r(i); COMMIT"),
            ),
            (false, "UPDATE m.t SET d = 1 WHERE i < 5".to_string()),
            (true, format!("CREATE OR REPLACE TABLE m.u AS {ROWS}(6000) r(i)")),
            (
                true,
                format!("SET threads = 8; CREATE TABLE m.w AS FROM read_parquet('{parquet}')"),
            ),
            (
                true,
                format!("SET threads = 8; COPY m.w FROM '{parquet}' (FORMAT parquet)"),
            ),
        ];
        let mut random = Random::new();
        for (large, sql) in &commits {
            let before = std::fs::read(&path).unwrap();
            db.record_file_changes("m");
            run(&db, sql);
            let changes = db.record_file_changes("m");
            let expected = contents(&db).unwrap();
            let log = std::fs::read(with(&path, ".wal")).unwrap();
            for round in 0..if *large { rounds } else { 1 } {
                let synced = changes.iter().rposition(|change| *change == FileChange::Sync);
                let (synced, unsynced) = changes.split_at(synced.map_or(0, |at| at + 1));
                let mut bytes = before.clone();
                apply_all(&mut bytes, synced);
                random.lose_some(&mut bytes, unsynced);
                remove(&cut);
                std::fs::write(&cut, &bytes).unwrap();
                std::fs::write(with(&cut, ".wal"), &log).unwrap();
                for read_only in [true, false, true] {
                    let found = kind.attach(&cut, read_only).and_then(|db| contents(&db));
                    let found = found.unwrap_or_else(|error| panic!("{kind:?}, {sql}, round {round}: {error}"));
                    assert_eq!(found, expected, "{kind:?}, {sql}, round {round}");
                }
            }
            // once, and only where the log names blocks
            let syncs = changes.iter().filter(|change| **change == FileChange::Sync).count();
            assert_eq!(syncs, usize::from(*large), "{kind:?}: {sql}");
        }
    }
}

/// A commit whose blocks may not be on the disk is none, and nothing tries again.
#[test]
fn a_commit_whose_sync_fails_is_not_confirmed() {
    let kind = KINDS[0];
    let path = file("sync_fails");
    for logged in [false, true] {
        remove(&path);
        let db = kind.attach(&path, false).unwrap();
        run(
            &db,
            "CREATE TABLE m.t AS SELECT i, 'x' AS s FROM range(10) r(i); CHECKPOINT m",
        );
        if logged {
            run(&db, "INSERT INTO m.t VALUES (-1, 'in the log')");
        }
        let expected = contents(&db).unwrap();
        let log = std::fs::read(with(&path, ".wal")).ok();
        assert_eq!(log.is_some(), logged);
        db.fail_next_sync("m");
        let mut connection = ClientContext::new(db.clone());
        let error = connection
            .query("INSERT INTO m.t SELECT i, 'new' FROM range(5000) r(i)")
            .err();
        let error = error.expect("its blocks are not on the disk").message;
        assert!(error.contains("This change is not confirmed"), "{error}");
        for sql in ["FROM m.t", "INSERT INTO m.t VALUES (1, 'y')", "CHECKPOINT m"] {
            assert!(connection.query(sql).is_err(), "{sql}");
        }
        assert!(std::fs::read(with(&path, ".wal")).ok() == log, "the log changed");
        drop((connection, db));
        assert!(
            std::fs::read(with(&path, ".wal")).ok() == log,
            "the log changed as the database closed"
        );
        for read_only in [true, false, true] {
            assert_eq!(contents(&kind.attach(&path, read_only).unwrap()).unwrap(), expected);
        }
    }
}

/// What comes between a checkpoint that cuts the file and the one that is stopped, in the same session.
#[derive(Clone, Copy, Debug)]
enum AfterCut {
    /// a row
    Little,
    /// more rows than were cut off, in blocks that only the log names
    Growth,
    /// the same, saved and cut off too
    AnotherCut,
    /// a crash, after which the next session's checkpoint stops too
    AnotherCrash,
}

/// The header counts the blocks that its checkpoint then cut off the file, so the copies that the next one makes are
/// before where that count ends.
#[test]
fn a_crash_after_the_file_was_cut_loses_nothing() {
    let kinds = cut_kinds().map(|kind| (kind, AfterCut::Little));
    let more = [AfterCut::Growth, AfterCut::AnotherCut].map(|then| (Kind::new(16384, None), then));
    let twice = FEW_KINDS.map(|kind| (kind, AfterCut::AnotherCrash));
    crashes_after_cut(kinds.chain(more).chain(twice), 200);
}

/// Each size of blocks, those that are used most plain and with both ciphers.
fn cut_kinds() -> impl Iterator<Item = Kind> {
    let ciphers = [None, Some("CTR"), Some("GCM")];
    [16384, 262144]
        .into_iter()
        .flat_map(move |size| ciphers.map(|cipher| Kind::new(size, cipher)))
        .chain([Kind::new(65536, None)])
}

/// `least` points are tried, so that a change that skips some shows.
fn crashes_after_cut(cases: impl Iterator<Item = (Kind, AfterCut)>, least: usize) {
    let points: usize = cases.map(|(kind, then)| stopped_after_cut(kind, then)).sum();
    println!("{points} points");
    assert!(points >= least, "only {points} points");
}

/// Makes a large table and drops it, until a checkpoint has cut the file at `path`.
fn cut(db: &Arc<DatabaseInstance>, path: &Path) {
    let size = || std::fs::metadata(path).unwrap().len();
    run(
        db,
        "CREATE TABLE m.large AS SELECT i, md5(i::VARCHAR) AS a, md5((i + 1)::VARCHAR) AS b FROM range(60000) r(i)",
    );
    run(db, "CHECKPOINT m");
    let large = size();
    run(db, "DROP TABLE m.large; CHECKPOINT m");
    // the metadata at the end moves to the blocks that are free now, which takes another checkpoint where blocks are small
    for _ in 0..5 {
        if size() < large / 2 {
            return;
        }
        for table in 0..6 {
            run(db, &format!("INSERT INTO m.t{table}(i, s) VALUES (-2, 'moves')"));
        }
        run(db, "CHECKPOINT m");
    }
    panic!("the file is not cut: it has {} bytes, and had {large}", size());
}

fn stopped_after_cut(kind: Kind, then: AfterCut) -> usize {
    let name = format!("cut_{}_{}_{then:?}", kind.block_size, kind.cipher.unwrap_or("plain"));
    let path = file(&name);
    let db = kind.attach(&path, false).unwrap();
    let columns: String = (0..14).map(|column| format!(", i * {column} AS c{column}")).collect();
    for table in 0..6 {
        run(
            &db,
            &format!("CREATE TABLE m.t{table} AS SELECT i, 'text ' || i AS s{columns} FROM range(20) r(i)"),
        );
    }
    run(&db, "CHECKPOINT m");
    cut(&db, &path);
    if let AfterCut::AnotherCut = then {
        cut(&db, &path);
    }
    let old = contents(&db).unwrap();
    let small = std::fs::metadata(&path).unwrap().len();
    run(&db, "INSERT INTO m.t1(i, s) VALUES (-1, 'in the log')");
    match then {
        AfterCut::Growth => {
            run(
                &db,
                "CREATE TABLE m.larger AS SELECT i, md5(i::VARCHAR) AS a, md5((i + 2)::VARCHAR) AS b
                 FROM range(90000) r(i)",
            );
            assert!(std::fs::metadata(&path).unwrap().len() > 3 * small, "it grows");
        }
        AfterCut::Little | AfterCut::AnotherCut | AfterCut::AnotherCrash => {}
    }
    let new = contents(&db).unwrap();
    let before = std::fs::read(&path).unwrap();
    db.record_file_changes("m");
    run(&db, "SET debug_checkpoint_abort='before_wal_finish'");
    assert!(ClientContext::new(db.clone()).query("CHECKPOINT m").is_err());
    let changes = db.record_file_changes("m");
    drop(db);
    let checkpoint = Checkpoint {
        kind,
        before,
        log: std::fs::read(with(&path, ".wal")).unwrap(),
        changes,
        old,
        new,
    };
    let points = match then {
        AfterCut::AnotherCrash => stopped_again(&checkpoint, &name),
        _ => checkpoint.stopped(&format!("{then:?}")),
    };
    remove(&path);
    points
}

/// The file that a crash left is opened, without the log, and the next checkpoint under the same header stops too. The
/// copies of the first are then still in the file, or partly so.
fn stopped_again(first: &Checkpoint, name: &str) -> usize {
    let (_, over) = last_over(first);
    let FileChange::Write { location, bytes } = &first.changes[over] else {
        unreachable!()
    };
    let mut torn = first.up_to(over);
    apply(&mut torn, *location as usize, &bytes[..PAGE]);
    let whole = first.up_to(over + 1);
    let mut points = 0;
    for (left, bytes) in [("torn", torn), ("whole", whole)] {
        let path = file(&format!("{name}_{left}"));
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(contents(&first.kind.attach(&path, true).unwrap()).unwrap(), first.old);
        assert!(std::fs::read(&path).unwrap() == bytes, "opened read-only, it changed");
        let more = "INSERT INTO m.t2(i, s) VALUES (7, 'more');
             CREATE TABLE m.ahead AS SELECT i, md5(i::VARCHAR) AS a FROM range(6000) r(i)";
        let second = checkpoint(first.kind, &path, more);
        assert_eq!(second.old, first.old);
        points += second.stopped(&format!("after a crash that left a block {left}"));
        // the rows of a commit that never got to the log are at the end of the file, and nobody knows of them
        remove(&path);
        std::fs::write(&path, &second.before).unwrap();
        let third = checkpoint(first.kind, &path, "INSERT INTO m.t2(i, s) VALUES (8, 'more')");
        assert_eq!(third.old, first.old);
        points += third.stopped(&format!("after rows without a log, a block left {left}"));

        // and where opening the file replays the log, that checkpoint stops before its header
        remove(&path);
        std::fs::write(&path, &bytes).unwrap();
        std::fs::write(with(&path, ".wal"), &first.log).unwrap();
        drop(first.kind.attach(&path, false).unwrap());
        assert!(!with(&path, ".wal").exists(), "the log is recovered");
        let after = std::fs::read(&path).unwrap();
        let mut stopped = bytes.clone();
        apply(&mut stopped, HEADERS, &after[HEADERS..]);
        std::fs::write(&path, &stopped).unwrap();
        std::fs::write(with(&path, ".wal"), &first.log).unwrap();
        for read_only in [true, false, true] {
            let db = first.kind.attach(&path, read_only).unwrap();
            assert_eq!(contents(&db).unwrap(), first.new, "{left}, read-only: {read_only}");
            points += 1;
        }
        remove(&path);
    }
    points
}

impl Checkpoint {
    /// Stops it between any two changes that are not just rows, and within each block that it writes over.
    fn stopped(&self, name: &str) -> usize {
        let state = file(&format!(
            "stopped_{}_{}",
            self.kind.block_size,
            self.kind.cipher.unwrap_or("plain")
        ));
        let (mut points, mut torn) = (0, 0);
        let mut see = |when: String, bytes: Vec<u8>| {
            self.check(&state, &format!("{name}, {when}"), &bytes);
            points += 1;
        };
        for (at, change) in self.changes.iter().enumerate() {
            // whole blocks of rows one after the other are nothing new
            let over = matches!(change, FileChange::Write { location, .. } if self.writes_over(*location));
            if at < 2 || over || at + 20 > self.changes.len() {
                see(format!("stopped before change {at}"), self.up_to(at));
            }
            if let FileChange::Write { location, bytes } = change
                && over
                && bytes.len() == self.kind.block_size
            {
                torn += 1;
                for part in [PAGE, bytes.len() / 2] {
                    let mut left = self.up_to(at);
                    apply(&mut left, *location as usize, &bytes[..part]);
                    see(format!("stopped {part} bytes into change {at}"), left);
                }
            }
        }
        see("stopped after all".to_string(), self.up_to(self.changes.len()));
        assert!(torn > 0, "{:?}, {name}: no block is written over", self.kind);
        remove(&state);
        points
    }
}

/// The copies are gone again after each checkpoint, also where the file was cut and grew before.
#[test]
fn copies_do_not_stay_in_the_file() {
    for kind in [KINDS[0], KINDS[2]] {
        let path = file(&format!("size_{}", kind.block_size));
        let db = kind.attach(&path, false).unwrap();
        for table in 0..6 {
            run(
                &db,
                &format!("CREATE TABLE m.t{table}(i INTEGER, s VARCHAR); INSERT INTO m.t{table} VALUES (1, 'a')"),
            );
        }
        for round in 0..3 {
            cut(&db, &path);
            let mut sizes = Vec::new();
            for i in 0..10 {
                run(
                    &db,
                    &format!("INSERT INTO m.t{} VALUES ({i}, 'row'); CHECKPOINT m", i % 6),
                );
                sizes.push(std::fs::metadata(&path).unwrap().len());
            }
            // each table gets a block for its rows, and then there is room for more
            let most = sizes[..6].iter().max();
            assert!(sizes[6..].iter().max() <= most, "{kind:?}, round {round}: {sizes:?}");
            let expected = contents(&db).unwrap();
            let read = file(&format!("size_{}_read", kind.block_size));
            std::fs::copy(&path, &read).unwrap();
            assert_eq!(contents(&kind.attach(&read, true).unwrap()).unwrap(), expected);
        }
    }
}
