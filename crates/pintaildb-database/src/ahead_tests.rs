//! Row groups written to blocks before their commit, beside the checkpoints of others: nobody writes over those blocks
//! while the rows can still be read or a log names them, and they are free as soon as neither is so. The row groups are
//! held here by hand, as the transaction holds them that wrote them.

use super::*;
use pintaildb_core::storage::appended::{AppendedPart, AppendedTable};
use pintaildb_core::storage::block_manager::{FileChange, SingleFileBlockManager};
use pintaildb_core::storage::writer::WrittenGroup;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

const BLOCK_SIZE: usize = 16384;
/// Where the first block is, after the headers.
const BLOCKS_AT: usize = 3 * 4096;
const SETTINGS: &str = "PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold='1TB'";
/// What the checkpoint has to write: rows that are new, rows that go, and tables of which only some metadata changes.
const CHANGES: &str = "DROP TABLE dropped; DELETE FROM kept WHERE i % 5 = 0; INSERT INTO small VALUES (-1, 'new');
     CREATE TABLE a AS SELECT i, md5(i::VARCHAR) AS s FROM range(1500) r(i);
     CREATE TABLE b AS SELECT i, md5(i::VARCHAR) AS s FROM range(1500) r(i);
     CREATE TABLE made AS SELECT i, md5(i::VARCHAR) AS s FROM range(2500) r(i)";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("pintaildb-ahead-{name}-{}", std::process::id()));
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

fn with_log(path: &Path) -> PathBuf {
    let mut log = path.as_os_str().to_owned();
    log.push(".wal");
    log.into()
}

fn open(path: &Path) -> Result<Arc<DatabaseInstance>> {
    let options = AttachOptions {
        block_size: Some(BLOCK_SIZE as u64),
        row_group_size: Some(2048),
        ..Default::default()
    };
    let db = DatabaseInstance::open_with(path, &options)?;
    run(&db, SETTINGS);
    Ok(db)
}

fn run(db: &Arc<DatabaseInstance>, sql: &str) {
    let result = ClientContext::new(db.clone()).query(sql);
    result.unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// The rows of every table, summed up.
fn contents(db: &Arc<DatabaseInstance>) -> Result<Vec<String>> {
    let mut connection = ClientContext::new(db.clone());
    let mut texts = |sql: &str| -> Result<Vec<String>> {
        let result = connection.query(sql)?;
        let cells = (0..result.row_count()).flat_map(|row| (0..result.column_count()).map(move |column| (column, row)));
        Ok(cells
            .map(|(column, row)| result.value(column, row).try_to_string().unwrap())
            .collect())
    };
    let mut found = Vec::new();
    for table in texts("SELECT table_name FROM pintaildb_tables() ORDER BY 1")? {
        let sums = texts(&format!("SELECT count(*), sum(hash(COLUMNS(*))) FROM {table}"))?;
        found.push(format!("{table}: {}", sums.join(" ")));
    }
    Ok(found)
}

fn blocks(db: &DatabaseInstance) -> &SingleFileBlockManager {
    db.file.as_ref().unwrap().buffer.block_manager()
}

/// A file with free blocks among those of its tables.
fn start(folder: &Folder) -> PathBuf {
    let path = folder.0.join("start.db");
    let db = open(&path).unwrap();
    for (table, rows) in [("gone", 9000), ("dropped", 3000), ("kept", 5000), ("small", 10)] {
        run(
            &db,
            &format!("CREATE TABLE {table} AS SELECT i, md5(i::VARCHAR) AS s FROM range({rows}) r(i)"),
        );
    }
    run(&db, "CHECKPOINT");
    run(&db, "DROP TABLE gone; CHECKPOINT");
    assert!(blocks(&db).free_list().len() > 10);
    path
}

fn copy(path: &Path, name: &str) -> PathBuf {
    let copy = path.with_file_name(name);
    let _ = std::fs::remove_file(with_log(&copy));
    std::fs::copy(path, &copy).unwrap();
    copy
}

/// Two row groups and a bit, with texts that go to blocks of their own, for [`Held::write`].
fn rows(first: usize) -> Arc<DatabaseInstance> {
    let db = DatabaseInstance::new();
    db.catalog.set_row_group_rows(2048);
    run(
        &db,
        &format!(
            "CREATE TABLE ahead AS SELECT i, CASE WHEN i % 1000 = 0 THEN repeat(md5(i::VARCHAR), 200)
             ELSE md5(i::VARCHAR) END AS s FROM range({first}, {}) r(i)",
            first + 4500
        ),
    );
    db
}

/// Row groups written ahead of a commit, and what the file has of them.
struct Held {
    groups: Vec<Arc<WrittenGroup>>,
    blocks: Vec<(u64, Vec<u8>)>,
    path: PathBuf,
}

impl Held {
    fn write(db: &DatabaseInstance, rows: &DatabaseInstance) -> Self {
        let table = rows.catalog.get_table(None, "ahead").unwrap();
        let groups = db.write_ahead(&table, &table.rows().unwrap(), 0, 0, true).unwrap();
        assert!(groups.len() > 1);
        let ids: BTreeSet<u64> = groups.iter().flat_map(WrittenGroup::blocks_ahead).collect();
        assert!(ids.len() > 5);
        let path = db.file.as_ref().unwrap().path.clone();
        let file = std::fs::read(&path).unwrap();
        Self {
            groups: groups.into_iter().map(Arc::new).collect(),
            blocks: ids
                .into_iter()
                .map(|id| (id, block(&file, id).unwrap().to_vec()))
                .collect(),
            path,
        }
    }

    fn log(&self) {
        self.groups.iter().for_each(|group| group.logged());
    }

    fn ids(&self) -> Vec<u64> {
        self.blocks.iter().map(|(id, _)| *id).collect()
    }

    /// That `file` has the blocks as they were written.
    fn check_in(&self, file: &[u8], when: &str) {
        for (id, bytes) in &self.blocks {
            assert!(block(file, *id) == Some(bytes), "{when}: block {id} changed");
        }
    }

    fn check(&self, db: &DatabaseInstance, when: &str) {
        self.check_in(&std::fs::read(&self.path).unwrap(), when);
        let free = blocks(db).free_list();
        assert!(
            self.ids().iter().all(|id| !free.contains(id)),
            "{when}: a block is free"
        );
        assert!(
            self.ids().iter().all(|id| *id < blocks(db).header().block_count),
            "{when}"
        );
    }

    /// The numbers of its rows, read as a transaction does.
    fn numbers(&self) -> Vec<String> {
        let count = self.groups.iter().map(|group| group.rows).sum();
        let types = vec![LogicalType::BIGINT, LogicalType::VARCHAR];
        let parts = self.groups.iter().cloned().map(AppendedPart::Written).collect();
        let ids = pintaildb_core::catalog::RowIds::of_ranges([(0, count)], count as u64);
        let table = AppendedTable::new(parts, ids, types, 2048);
        let rows = pintaildb_core::catalog::TableSource::read_all(&table).unwrap();
        let texts = rows.chunks().flat_map(|chunk| {
            (0..chunk.len()).map(|row| {
                let text = |column: usize| chunk.column(column).get_value(row).try_to_string().unwrap();
                format!("{} {}", text(0), text(1))
            })
        });
        texts.collect()
    }
}

fn block(file: &[u8], id: u64) -> Option<&[u8]> {
    let at = BLOCKS_AT + id as usize * BLOCK_SIZE;
    file.get(at..at + BLOCK_SIZE)
}

/// Runs `act` once, after step `at` of what is done to the file from now on; the steps are counted.
fn at_step(
    db: &Arc<DatabaseInstance>,
    at: usize,
    act: impl FnOnce(&Arc<DatabaseInstance>) + Send + 'static,
) -> Arc<AtomicUsize> {
    let steps = Arc::new(AtomicUsize::new(0));
    let (counted, weak, mut act) = (steps.clone(), Arc::downgrade(db), Some(act));
    blocks(db).at_each_step(Some(Box::new(move || {
        if counted.fetch_add(1, AtomicOrdering::SeqCst) == at
            && let Some(act) = act.take()
        {
            act(&weak.upgrade().unwrap());
        }
    })));
    steps
}

/// How many steps the checkpoint of [`CHANGES`] has.
fn steps(start: &Path) -> usize {
    let db = open(&copy(start, "count.db")).unwrap();
    run(&db, CHANGES);
    let steps = at_step(&db, usize::MAX, |_| ());
    run(&db, "CHECKPOINT");
    let steps = steps.load(AtomicOrdering::SeqCst);
    assert!(steps > 10, "{steps} steps");
    steps
}

/// That no block is lost: without its tables the file has next to none.
fn check_nothing_is_lost(db: &Arc<DatabaseInstance>, when: &str) {
    blocks(db).at_each_step(None);
    run(
        db,
        "DROP TABLE kept; DROP TABLE small; DROP TABLE IF EXISTS made; DROP TABLE IF EXISTS more",
    );
    run(
        db,
        "DROP TABLE IF EXISTS dropped; DROP TABLE IF EXISTS a; DROP TABLE IF EXISTS b; CHECKPOINT",
    );
    run(db, "CREATE TABLE last(i INTEGER); CHECKPOINT");
    let (count, free) = (blocks(db).header().block_count as usize, blocks(db).free_list().len());
    assert!(
        count - free <= 2,
        "{when}: {} of {count} blocks are taken",
        count - free
    );
}

/// What happens to row groups at a step of a checkpoint of somebody else.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    /// they are written then
    Write,
    /// they are written then, and a log names them
    WriteAndLog,
    /// they were there, and a log names them then
    Log,
    /// they were there, and are gone then
    Drop,
}

#[test]
fn row_groups_of_others_at_each_step_of_a_checkpoint() {
    let folder = Folder::new("steps");
    let start = start(&folder);
    let steps = steps(&start);
    let (rows, more) = (rows(0), rows(100_000));
    let mut tried = 0;
    for event in [Event::Write, Event::WriteAndLog, Event::Log, Event::Drop] {
        for step in 0..steps {
            let when = format!("{event:?} at step {step} of {steps}");
            let db = open(&copy(&start, "steps.db")).unwrap();
            run(&db, CHANGES);
            let expected = contents(&db).unwrap();
            let held = Arc::new(Mutex::new(None));
            if matches!(event, Event::Log | Event::Drop) {
                *held.lock() = Some(Held::write(&db, &rows));
            }
            let (at_the_step, new) = (held.clone(), rows.clone());
            at_step(&db, step, move |db| {
                let mut held = at_the_step.lock();
                match event {
                    Event::Write => *held = Some(Held::write(db, &new)),
                    Event::WriteAndLog => held.insert(Held::write(db, &new)).log(),
                    Event::Log => held.as_ref().unwrap().log(),
                    Event::Drop => {
                        let ids = held.take().unwrap().ids();
                        let free = blocks(db).free_list();
                        let end = blocks(db).header().block_count;
                        assert!(ids.iter().all(|id| free.contains(id) || *id >= end));
                    }
                }
                tried_one(db);
            });
            run(&db, "CHECKPOINT");
            blocks(&db).at_each_step(None);
            tried += 1;
            assert_eq!(contents(&db).unwrap(), expected, "{when}");
            if event != Event::Drop {
                let held = held.lock().take().expect("the step came");
                held.check(&db, &when);
                // others write now, and read
                run(
                    &db,
                    "CREATE TABLE more AS SELECT i, md5(i::VARCHAR) AS s FROM range(9000) r(i)",
                );
                let other = Held::write(&db, &more);
                held.check(&db, &when);
                let read = held.numbers();
                assert_eq!((read.len(), &read[1][..2]), (4500, "1 "), "{when}");
                drop(other);
                let ids = held.ids();
                drop(held);
                let free = blocks(&db).free_list();
                if event == Event::Write {
                    assert!(ids.iter().all(|id| free.contains(id)), "{when}: not free");
                } else {
                    assert!(ids.iter().all(|id| !free.contains(id)), "{when}: a log names it");
                }
            } else {
                assert!(held.lock().is_none(), "{when}: the step came");
            }
            let expected = contents(&db).unwrap();
            let log = std::fs::read(with_log(&db.file.as_ref().unwrap().path)).ok();
            let cut = copy(&folder.0.join("steps.db"), "reopened.db");
            if let Some(log) = log {
                std::fs::write(with_log(&cut), log).unwrap();
            }
            assert_eq!(contents(&open(&cut).unwrap()).unwrap(), expected, "{when}, reopened");
            check_nothing_is_lost(&db, &when);
        }
    }
    assert_eq!(tried, 4 * steps);
}

/// The file is one that opens at any time, also if somebody writes at that step.
fn tried_one(db: &DatabaseInstance) {
    let blocks = blocks(db);
    assert!(blocks.free_list().iter().all(|id| *id < blocks.header().block_count));
}

/// The rows of a log are in blocks that are no longer needed once a checkpoint began after it: only then are they free.
#[test]
fn a_checkpoint_frees_what_a_log_named_before_it() {
    let folder = Folder::new("named");
    let start = start(&folder);
    let db = open(&start).unwrap();
    run(&db, CHANGES);
    let held = Held::write(&db, &rows(0));
    held.log();
    let ids = held.ids();
    drop(held);
    let free = blocks(&db).free_list();
    assert!(ids.iter().all(|id| !free.contains(id)));
    run(&db, "CHECKPOINT");
    run(&db, "CREATE TABLE more(i INTEGER); CHECKPOINT");
    let (free, end) = (blocks(&db).free_list(), blocks(&db).header().block_count);
    // or taken by one of the checkpoints
    let left = ids.iter().filter(|id| free.contains(id) || **id >= end).count();
    assert!(left > 0, "{ids:?} of {end}, free are {free:?}");
    check_nothing_is_lost(&db, "after it");
}

/// Stopped after any change to the file, with row groups written at every step of the checkpoint: it opens with all that
/// was confirmed, and the blocks that a log names have what was written to them.
#[test]
fn a_crash_beside_row_groups_of_others_loses_nothing() {
    let folder = Folder::new("crash");
    let start = start(&folder);
    let steps = steps(&start);
    let rows = rows(0);
    let mut points = 0;
    for step in (0..steps).step_by(3) {
        let path = copy(&start, "crash.db");
        let db = open(&path).unwrap();
        run(&db, CHANGES);
        let expected = contents(&db).unwrap();
        let early = Held::write(&db, &rows);
        early.log();
        let before = std::fs::read(&path).unwrap();
        blocks(&db).record_changes();
        run(&db, "SET debug_checkpoint_abort='before_wal_finish'");
        let held = Arc::new(Mutex::new(None));
        let (at_the_step, new) = (held.clone(), rows.clone());
        at_step(&db, step, move |db| {
            let written = Held::write(db, &new);
            written.log();
            *at_the_step.lock() = Some(written);
        });
        assert!(ClientContext::new(db.clone()).query("CHECKPOINT").is_err());
        let changes = blocks(&db).record_changes();
        let held = held.lock().take().expect("the step came");
        let last = held
            .blocks
            .iter()
            .map(|(id, _)| BLOCKS_AT + *id as usize * BLOCK_SIZE)
            .collect::<BTreeSet<_>>();
        let written = |change: &FileChange| matches!(change, FileChange::Write { location, .. } if last.contains(&(*location as usize)));
        let written = changes.iter().rposition(written).expect("they are written");
        let log = std::fs::read(with_log(&path)).unwrap();
        drop(db);
        let mut file = before;
        let header = |change: &FileChange| matches!(change, FileChange::Write { location, .. } if (*location as usize) < BLOCKS_AT);
        let header = changes.iter().rposition(header).expect("a header is written");
        for at in 0..=changes.len() {
            let when = format!(
                "written at step {step}, stopped after {at} of {} changes",
                changes.len()
            );
            let cut = folder.0.join("cut.db");
            std::fs::write(&cut, &file).unwrap();
            std::fs::write(with_log(&cut), &log).unwrap();
            let found = open(&cut).and_then(|db| contents(&db));
            assert_eq!(
                found.unwrap_or_else(|error| panic!("{when}: {error}")),
                expected,
                "{when}"
            );
            if at > written {
                held.check_in(&file, &when);
            }
            // a log before the header still has the first ones
            if at <= header {
                early.check_in(&file, &when);
            }
            points += 1;
            match changes.get(at) {
                Some(FileChange::Write { location, bytes }) => {
                    let (from, to) = (*location as usize, *location as usize + bytes.len());
                    file.resize(file.len().max(to), 0);
                    file[from..to].copy_from_slice(bytes);
                }
                Some(FileChange::SetLength(length)) => file.truncate(*length as usize),
                _ => {}
            }
        }
    }
    println!("{points} points");
    assert!(points > 8 * steps, "only {points} points for {steps} steps");
}

/// Row groups that are written and gone while a checkpoint runs, more than there are free blocks: after it, each of their
/// blocks is free or one that the checkpoint took.
#[test]
fn blocks_taken_and_given_back_during_a_checkpoint_are_free() {
    let folder = Folder::new("meanwhile");
    let start = start(&folder);
    let steps = steps(&start);
    let rows = rows(0);
    let past_the_end = Arc::new(AtomicUsize::new(0));
    for step in 0..steps {
        let when = format!("at step {step} of {steps}");
        let db = open(&copy(&start, "meanwhile.db")).unwrap();
        run(&db, CHANGES);
        // these stay, so that the file isn't cut before the blocks after them
        let taken = Arc::new(Mutex::new((Vec::new(), None)));
        let (at_the_step, new, counted) = (taken.clone(), rows.clone(), past_the_end.clone());
        at_step(&db, step, move |db| {
            let end = blocks(db).header().block_count;
            let mut held = Vec::new();
            while held.iter().flat_map(Held::ids).filter(|id| *id >= end).count() < 5 {
                held.push(Held::write(db, &new));
            }
            let last = Held::write(db, &new);
            counted.fetch_add(1, AtomicOrdering::SeqCst);
            *at_the_step.lock() = (held.iter().flat_map(Held::ids).collect(), Some(last));
        });
        run(&db, "CHECKPOINT");
        blocks(&db).at_each_step(None);
        let (ids, last) = std::mem::take(&mut *taken.lock());
        let last = last.expect("the step came");
        last.check(&db, &when);
        let free = blocks(&db).free_list();
        // the checkpoint may have taken some of them itself, as the file says
        let saved = open(&copy(&folder.0.join("meanwhile.db"), "saved.db")).unwrap();
        let (in_file, counted) = (blocks(&saved).free_list(), blocks(&saved).header().block_count);
        let is_used = |id: &u64| *id < counted && !in_file.contains(id);
        let not_free: Vec<u64> = (ids.into_iter())
            .filter(|id| !free.contains(id) && !is_used(id))
            .collect();
        assert!(not_free.is_empty(), "{when}: {not_free:?} are not free");
        drop(last);
        check_nothing_is_lost(&db, &when);
    }
    assert_eq!(past_the_end.load(AtomicOrdering::SeqCst), steps);
}

/// What a checkpoint took is free again if it fails, and what others hold is still theirs.
#[test]
fn a_checkpoint_that_fails_gives_back_its_blocks() {
    let folder = Folder::new("fails");
    let start = start(&folder);
    let rows = rows(0);
    for fails in ["a sync", "before_header_non_fatal"] {
        let db = open(&copy(&start, "fails.db")).unwrap();
        run(&db, CHANGES);
        let expected = contents(&db).unwrap();
        let held = Held::write(&db, &rows);
        let free: BTreeSet<u64> = blocks(&db).free_list().into_iter().collect();
        let mut counts = Vec::new();
        for _ in 0..5 {
            // without the rest of CHECKPOINT, which makes the database take no more statements
            let abort = if fails == "a sync" {
                blocks(&db).fail_next_sync();
                ""
            } else {
                fails
            };
            assert!(db.write_checkpoint_with(abort).is_err(), "{fails}");
            held.check(&db, fails);
            let left: BTreeSet<u64> = blocks(&db).free_list().into_iter().collect();
            assert!(left.is_superset(&free), "{fails}: {free:?} were free, now {left:?}");
            assert_eq!(contents(&db).unwrap(), expected, "{fails}");
            counts.push(blocks(&db).header().block_count);
        }
        assert!(
            counts[1..].iter().all(|count| *count == counts[1]),
            "{fails}: {counts:?}"
        );
        run(&db, "CHECKPOINT");
        held.check(&db, fails);
        assert_eq!(contents(&db).unwrap(), expected, "{fails}");
        drop(held);
        check_nothing_is_lost(&db, fails);
    }
}

/// A block that is free again takes no memory, and has the new rows once it is taken again.
#[test]
fn a_block_taken_again_is_read_from_the_file() {
    let folder = Folder::new("again");
    let db = open(&start(&folder)).unwrap();
    let mut before: Option<Vec<u64>> = None;
    for first in [0usize, 50_000, 100_000] {
        let held = Held::write(&db, &rows(first));
        let read = held.numbers();
        assert_eq!(read.len(), 4500);
        assert!(read[1].starts_with(&format!("{} ", first + 1)), "{}", read[1]);
        let (ids, buffer) = (held.ids(), &db.file.as_ref().unwrap().buffer);
        assert!(ids.iter().any(|id| buffer.is_cached(*id)));
        drop(held);
        assert!(!ids.iter().any(|id| buffer.is_cached(*id)));
        if let Some(before) = before.replace(ids.clone()) {
            assert_eq!(before, ids, "the same are free");
        }
    }
}

/// A large commit that the disk has no room to log: its blocks stay taken, and the file opens without its rows.
#[test]
fn a_commit_that_is_not_logged_leaves_the_file_right() {
    let folder = Folder::new("log");
    let start = start(&folder);
    for keep_part in [false, true] {
        for room in [0, 1, 20, 100, 400] {
            let when = format!("room for {room}, keeps a part: {keep_part}");
            let path = copy(&start, "log.db");
            let db = open(&path).unwrap();
            run(&db, "INSERT INTO small VALUES (-2, 'confirmed')");
            let expected = contents(&db).unwrap();
            let free = blocks(&db).free_list();
            db.leave_room_in_log(room, keep_part);
            let mut connection = ClientContext::new(db.clone());
            let insert = "INSERT INTO kept SELECT i, md5(i::VARCHAR) FROM range(6000) r(i)";
            assert!(connection.query(insert).is_err(), "{when}");
            assert!(
                blocks(&db).free_list().len() < free.len(),
                "{when}: what the log may name is taken"
            );
            assert!(
                connection.query("CHECKPOINT").is_err(),
                "{when}: the database is invalid"
            );
            drop((connection, db));
            let db = open(&path).unwrap();
            assert_eq!(contents(&db).unwrap(), expected, "{when}");
            run(&db, "CHECKPOINT");
            assert_eq!(contents(&db).unwrap(), expected, "{when}");
            check_nothing_is_lost(&db, &when);
        }
    }
}

/// Threads write row groups, hold them and let them go, while another changes tables and checkpoints.
#[test]
fn row_groups_of_threads_beside_checkpoints() {
    let folder = Folder::new("threads");
    let db = open(&start(&folder)).unwrap();
    let done = AtomicBool::new(false);
    let written = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for thread in 0..3 {
            let (db, done, written) = (&db, &done, &written);
            scope.spawn(move || {
                let rows = rows(thread * 10_000);
                let mut held = std::collections::VecDeque::new();
                while !done.load(AtomicOrdering::SeqCst) {
                    held.push_back(Held::write(db, &rows));
                    written.fetch_add(1, AtomicOrdering::SeqCst);
                    if held.len() > 3 {
                        let first: Held = held.pop_front().unwrap();
                        first.check(db, "held");
                        assert_eq!(first.numbers().len(), 4500);
                    }
                }
                held.iter().for_each(|held| held.check(db, "at the end"));
            });
        }
        /// Also if this thread panics, the others end.
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, AtomicOrdering::SeqCst);
            }
        }
        let _done = Done(&done);
        for round in 0..25 {
            run(
                &db,
                &format!(
                    "CREATE OR REPLACE TABLE more AS SELECT i, md5(i::VARCHAR) AS s FROM range({}) r(i);
                     INSERT INTO small VALUES ({round}, 'round')",
                    1000 + round * 300
                ),
            );
            let expected = contents(&db).unwrap();
            run(&db, "CHECKPOINT");
            assert_eq!(contents(&db).unwrap(), expected, "round {round}");
        }
    });
    assert!(written.load(AtomicOrdering::SeqCst) > 10);
    check_nothing_is_lost(&db, "after the threads");
}

/// A file whose last blocks are those of `tail`: a checkpoint after dropping it cuts them off.
fn with_tail(folder: &Folder) -> PathBuf {
    let path = start(folder);
    let db = open(&path).unwrap();
    run(
        &db,
        "CREATE TABLE tail AS SELECT i, md5(i::VARCHAR) AS s FROM range(14000) r(i); CHECKPOINT",
    );
    assert!(blocks(&db).free_list().len() < 10);
    // room for what the next checkpoint writes itself, which would be after `tail` otherwise
    run(&db, "DROP TABLE dropped; CHECKPOINT");
    path
}

const CUT: &str = "DROP TABLE tail; INSERT INTO small VALUES (-1, 'new')";

/// The blocks that the newer header of a file counts.
fn counted(file: &[u8]) -> usize {
    let number = |at: usize| u64::from_le_bytes(file[at..at + 8].try_into().unwrap());
    let headers = [4096, 8192].map(|at| (number(at + 8), number(at + 32)));
    headers.into_iter().max().unwrap().1 as usize
}

fn in_file(file: &[u8]) -> usize {
    (file.len() - BLOCKS_AT) / BLOCK_SIZE
}

/// The file after none, one, two... of `changes`.
fn after_each(mut file: Vec<u8>, changes: &[FileChange], mut check: impl FnMut(usize, &[u8])) {
    check(0, &file);
    for (at, change) in changes.iter().enumerate() {
        match change {
            FileChange::Write { location, bytes } => {
                let (from, to) = (*location as usize, *location as usize + bytes.len());
                file.resize(file.len().max(to), 0);
                file[from..to].copy_from_slice(bytes);
            }
            FileChange::SetLength(length) => file.truncate(*length as usize),
            _ => {}
        }
        check(at + 1, &file);
    }
}

/// A crash left `file` and `log`: it opens, read-only too, with `expected`, and so it does after a checkpoint, which
/// leaves a file of just the blocks that its header counts.
fn opens(folder: &Folder, file: &[u8], log: Option<&[u8]>, expected: &[String], when: &str) {
    let path = folder.0.join("crashed.db");
    let _ = std::fs::remove_file(with_log(&path));
    std::fs::write(&path, file).unwrap();
    if let Some(log) = log {
        std::fs::write(with_log(&path), log).unwrap();
    }
    let read_only = DatabaseInstance::open_file(&path, true).and_then(|db| contents(&db));
    let read_only = read_only.unwrap_or_else(|error| panic!("{when}, read-only: {error}"));
    assert_eq!(read_only, expected, "{when}, read-only");
    assert!(
        std::fs::read(&path).unwrap() == file,
        "{when}, read-only: the file changed"
    );
    let found = |step: &str| {
        let db = open(&path).unwrap_or_else(|error| panic!("{when}, {step}: {error}"));
        let found = contents(&db).unwrap_or_else(|error| panic!("{when}, {step}: {error}"));
        assert_eq!(found, expected, "{when}, {step}");
        db
    };
    let db = found("opened");
    // a checkpoint without changes does nothing
    run(&db, "CREATE TABLE more(i INTEGER); DROP TABLE more; CHECKPOINT");
    run(
        &db,
        "CREATE TABLE more(i INTEGER); CHECKPOINT; DROP TABLE more; CHECKPOINT",
    );
    drop(db);
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(counted(&saved), in_file(&saved), "{when}, saved");
    drop(found("saved"));
}

/// The checkpoint cuts the file, and others write row groups at each of its steps, up to past the end. Whatever is on
/// the disk after a crash, also with the new header and before the cut, is right.
#[test]
fn a_crash_between_the_header_and_the_cut_loses_nothing() {
    let folder = Folder::new("between");
    let start = with_tail(&folder);
    let rows = rows(0);
    let mut longer = 0;
    let mut past_the_count = 0;
    let mut step = 0;
    loop {
        let path = copy(&start, "between.db");
        let db = open(&path).unwrap();
        run(&db, CUT);
        let expected = contents(&db).unwrap();
        let before = std::fs::read(&path).unwrap();
        blocks(&db).record_changes();
        run(&db, "SET debug_checkpoint_abort='before_wal_finish'");
        let held = Arc::new(Mutex::new(Vec::new()));
        let (at_the_step, new) = (held.clone(), rows.clone());
        // the first round is without others
        if step > 0 {
            at_step(&db, step - 1, move |db| {
                let end = blocks(db).header().block_count;
                let mut held = at_the_step.lock();
                while !held.iter().flat_map(Held::ids).any(|id| id >= end) {
                    held.push(Held::write(db, &new));
                }
            });
        }
        assert!(ClientContext::new(db.clone()).query("CHECKPOINT").is_err());
        blocks(&db).at_each_step(None);
        let changes = blocks(&db).record_changes();
        let held = std::mem::take(&mut *held.lock());
        if step > 0 && held.is_empty() {
            break;
        }
        let when = format!("others at step {step}");
        let now = std::fs::read(&path).unwrap();
        held.iter().for_each(|held| held.check(&db, &when));
        assert!(counted(&now) < counted(&before), "{when}: it is cut");
        if held.iter().flat_map(Held::ids).any(|id| id as usize >= counted(&now)) {
            past_the_count += 1;
        }
        let log = std::fs::read(with_log(&path)).unwrap();
        drop((held, db));
        after_each(before.clone(), &changes, |at, file| {
            let when = format!("{when}, stopped after {at} of {} changes", changes.len());
            if counted(file) < in_file(file) && counted(file) == counted(&now) {
                longer += 1;
            }
            opens(&folder, file, Some(&log), &expected, &when);
        });
        step += 1;
    }
    println!("{step} steps, {longer} longer files, {past_the_count} with blocks past the count");
    assert!(step > 5 && longer >= step, "{step} steps, {longer} longer files");
    assert!(past_the_count > 3, "{past_the_count}");
}

/// Commits after a cut write past what the header counts, and only the log names those blocks.
#[test]
fn a_log_that_names_blocks_past_the_count_is_replayed() {
    let folder = Folder::new("past");
    let path = with_tail(&folder);
    let db = open(&path).unwrap();
    let blocks_before = in_file(&std::fs::read(&path).unwrap());
    run(&db, CUT);
    run(&db, "CHECKPOINT");
    let file = std::fs::read(&path).unwrap();
    assert_eq!(counted(&file), in_file(&file));
    assert!(in_file(&file) < blocks_before);
    run(&db, "INSERT INTO kept SELECT i, md5(i::VARCHAR) FROM range(30000) r(i)");
    run(&db, "DELETE FROM kept WHERE i % 7 = 0");
    let expected = contents(&db).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(in_file(&before) > counted(&before) + 5);
    let log = std::fs::read(with_log(&path)).unwrap();
    opens(&folder, &before, Some(&log), &expected, "before the next checkpoint");
    blocks(&db).record_changes();
    run(&db, "SET debug_checkpoint_abort='before_wal_finish'");
    assert!(ClientContext::new(db.clone()).query("CHECKPOINT").is_err());
    let changes = blocks(&db).record_changes();
    let log = std::fs::read(with_log(&path)).unwrap();
    after_each(before, &changes, |at, file| {
        let when = format!("stopped after {at} of {} changes", changes.len());
        opens(&folder, file, Some(&log), &expected, &when);
    });
}

fn read_tail(reader: &mut ClientContext) {
    let sql = "SELECT count(*) FILTER (s = md5(i::VARCHAR)) FROM tail";
    let result = reader.query(sql).unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "14000");
}

/// Blocks at the end that a transaction wrote ahead: the header doesn't count them, as after a crash nobody has them, and
/// they are neither cut off nor written over until they are let go. Those that a transaction reads are never the last ones,
/// as a checkpoint beside it takes no free blocks but new ones: the file has just what the header counts.
#[test]
fn blocks_at_the_end_that_others_have_are_not_counted_and_not_cut() {
    let folder = Folder::new("others");
    let start = with_tail(&folder);
    for ahead in [false, true] {
        let when = if ahead { "written ahead" } else { "read" };
        let path = copy(&start, "others.db");
        let db = open(&path).unwrap();
        let mut reader = ClientContext::new(db.clone());
        let mut held = Vec::new();
        if ahead {
            let end = blocks(&db).header().block_count;
            while !held.iter().flat_map(Held::ids).any(|id| id >= end) {
                held.push(Held::write(&db, &rows(0)));
            }
            // the ones before the end are given back, for what the checkpoint writes itself
            held = vec![Held::write(&db, &rows(0))];
            assert!(held[0].ids().iter().all(|id| *id >= end));
        } else {
            reader.query("BEGIN; SELECT 1").unwrap();
        }
        run(&db, CUT);
        run(&db, "CHECKPOINT");
        let state = |when: &str, log: bool| {
            let file = std::fs::read(&path).unwrap();
            let log = log.then(|| std::fs::read(with_log(&path)).unwrap());
            opens(&folder, &file, log.as_deref(), &contents(&db).unwrap(), when);
            held.iter().for_each(|held| held.check(&db, when));
            (counted(&file), in_file(&file))
        };
        let (count, there) = state(when, false);
        if ahead {
            assert!(there > count, "{when}: {there} blocks, {count} counted");
        } else {
            assert_eq!(there, count, "{when}");
        }
        // others take new blocks, also in the log, and read in between
        run(&db, "INSERT INTO kept SELECT i, md5(i::VARCHAR) FROM range(30000) r(i)");
        state(&format!("{when}, a commit in the log"), true);
        if !ahead {
            read_tail(&mut reader);
        }
        // a checkpoint that stops between its header and the cut, while they are still there
        let first = std::fs::read(&path).unwrap();
        let log = std::fs::read(with_log(&path)).unwrap();
        let expected = contents(&db).unwrap();
        blocks(&db).record_changes();
        run(&db, "CHECKPOINT");
        let changes = blocks(&db).record_changes();
        let header = |change: &FileChange| matches!(change, FileChange::Write { location, .. } if (*location as usize) < BLOCKS_AT);
        let header = changes.iter().rposition(header).unwrap();
        after_each(first, &changes, |at, file| {
            // the log is needed until the header is there, and goes after it
            let log = (at <= header).then_some(log.as_slice());
            opens(
                &folder,
                file,
                log,
                &expected,
                &format!("{when}, stopped after change {at}"),
            );
        });
        if !ahead {
            read_tail(&mut reader);
            reader.query("COMMIT").unwrap();
        }
        held.iter().for_each(|held| held.check(&db, when));
        held.clear();
        run(&db, "DROP TABLE kept; CHECKPOINT");
        run(&db, "INSERT INTO small VALUES (-3, 'last'); CHECKPOINT");
        let file = std::fs::read(&path).unwrap();
        assert_eq!(counted(&file), in_file(&file), "{when}: cut once they are let go");
        let expected = contents(&db).unwrap();
        drop(db);
        opens(&folder, &file, None, &expected, when);
    }
}

/// The tree of an index whose macro is missing, as the file has it: its root and the bytes of its nodes.
fn stored_tree(db: &DatabaseInstance) -> Vec<Vec<u8>> {
    use pintaildb_core::storage::checkpoint::{StoredEntry, read_catalog};
    let entries = read_catalog(&db.file.as_ref().unwrap().buffer).unwrap().entries;
    let mut indexes = entries.into_iter().filter_map(|entry| match entry {
        StoredEntry::Table(table) if table.name == "t" => Some(table.indexes),
        _ => None,
    });
    let index = indexes.next().unwrap().remove(0);
    let mut nodes = vec![index.root.to_le_bytes().to_vec()];
    for allocator in &index.allocator_infos {
        for (pointer, size) in allocator.block_pointers.iter().zip(&allocator.allocation_sizes) {
            let block = blocks(db).read_block(pointer.block_id as u64).unwrap();
            nodes.push(block[pointer.offset as usize..][..*size as usize].to_vec());
        }
    }
    nodes
}

/// Such a tree, in the file or in its log, beside checkpoints that fail before their header: the next one that is written
/// has it as it was, whatever went into the blocks of the copies meanwhile. CHECKPOINT invalidates the database when it
/// fails, so this goes on without the rest of it.
#[test]
fn a_tree_outlives_checkpoints_that_fail() {
    let folder = Folder::new("tree");
    for (unique, in_log) in [("UNIQUE", false), ("", false), ("UNIQUE", true), ("", true)] {
        let start = folder.0.join(format!("start{unique}{in_log}.db"));
        {
            let db = open(&start).unwrap();
            let mut c = ClientContext::new(db.clone());
            c.query("CREATE TEMP MACRO m(x) AS x + 1").unwrap();
            c.query("CREATE TABLE t AS SELECT i * 7919 % 100003 AS v FROM range(6000) r(i)")
                .unwrap();
            c.query("DELETE FROM t WHERE v % 10 = 3; CHECKPOINT").unwrap();
            c.query(&format!("CREATE {unique} INDEX i ON t(m(v))")).unwrap();
            if !in_log {
                c.query("CHECKPOINT").unwrap();
            }
        }
        let again = |name: &str| {
            let path = copy(&start, name);
            if in_log {
                std::fs::copy(with_log(&start), with_log(&path)).unwrap();
            }
            let db = open(&path).unwrap();
            run(&db, "CREATE TABLE small AS SELECT 1 AS i");
            db
        };
        let expected = {
            let db = again("right.db");
            run(&db, "CHECKPOINT");
            stored_tree(&db)
        };
        let mut taken = Vec::new();
        let mut check = |failures: usize, fail: &dyn Fn(&DatabaseInstance) -> bool, when: &str| {
            let when = format!("{unique} index, in the log: {in_log}, {failures} times {when}");
            let db = again("tree.db");
            let mut failed = false;
            for n in 0..failures {
                failed = fail(&db);
                run(
                    &db,
                    &format!("CREATE TABLE filler{n} AS SELECT i, md5(i::VARCHAR) AS s FROM range(20000) r(i)"),
                );
            }
            run(&db, "CHECKPOINT");
            assert!(stored_tree(&db) == expected, "{when}");
            for n in 0..failures {
                run(&db, &format!("DROP TABLE filler{n}"));
            }
            run(&db, "CHECKPOINT");
            assert!(stored_tree(&db) == expected, "{when}, and another checkpoint");
            taken.push(blocks(&db).header().block_count as usize - blocks(&db).free_list().len());
            failed
        };
        for failures in [1, 2] {
            let abort = "before_header_non_fatal";
            let fail = |db: &DatabaseInstance| db.write_checkpoint_with(abort).is_err();
            assert!(check(failures, &fail, abort));
            let fail = |db: &DatabaseInstance| {
                blocks(db).fail_next_sync();
                db.write_checkpoint_with("").is_err()
            };
            assert!(check(failures, &fail, "a sync"));
        }
        // the disk is full after any number of blocks
        let mut room = 0;
        while check(
            1,
            &|db| {
                blocks(db).leave_room(room);
                let failed = db.write_checkpoint_with("").is_err();
                blocks(db).leave_room(usize::MAX);
                failed
            },
            &format!("room for {room}"),
        ) {
            room += 1;
        }
        assert!(room > 5, "{room}");
        // no blocks of the copies stay behind
        let (least, most) = (taken.iter().min().unwrap(), taken.iter().max().unwrap());
        assert!(most - least <= 1, "{taken:?}");
    }
}
