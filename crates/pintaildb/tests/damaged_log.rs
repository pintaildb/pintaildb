//! Logs of which a part can't be read: the database opens with what comes before that part. Where a crash can't have
//! left the log that way, it warns, and first copies the log, which the checkpoint of the open removes.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

const ROWS: i64 = 10;

/// An empty folder for a test.
fn folder(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("damaged_log_{name}"));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn log_of(path: &Path) -> PathBuf {
    path.with_extension("db.wal")
}

/// A database, and its log of a commit for each of the rows 1 to 10 of table `t`.
struct Files {
    folder: PathBuf,
    database: Vec<u8>,
    log: Vec<u8>,
    /// of the ATTACH, for an encrypted one
    options: String,
}

/// An entry of a log: where it starts, where it ends, and whether it ends a commit.
#[derive(Debug, Clone, Copy)]
struct Entry {
    start: usize,
    end: usize,
    flush: bool,
}

impl Files {
    fn new(name: &str, options: &str) -> Self {
        let folder = folder(name);
        let path = folder.join("made.db");
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let mut run = |sql: &str| {
            connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        };
        run(&format!("ATTACH '{}' AS d {options}", path.display()));
        run("SET wal_autocheckpoint = '1GB'; PRAGMA disable_checkpoint_on_shutdown");
        run("CREATE TABLE d.t(i INTEGER, s VARCHAR); CHECKPOINT d");
        for i in 1..=ROWS {
            run(&format!("INSERT INTO d.t VALUES ({i}, 'row {i}')"));
        }
        // as a crash would leave them now
        Self {
            database: std::fs::read(&path).unwrap(),
            log: std::fs::read(log_of(&path)).unwrap(),
            options: options.to_string(),
            folder,
        }
    }

    /// Those that a released version left.
    fn released(version: &str) -> Self {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/damaged_log");
        let read = |suffix: &str| std::fs::read(fixtures.join(format!("{version}{suffix}"))).unwrap();
        Self {
            folder: folder(version),
            database: read(".db"),
            log: read(".db.wal"),
            options: String::new(),
        }
    }

    /// The entries behind the version, which is the only one without a size: from the first place on from which sizes
    /// lead to the end.
    fn entries(&self) -> Vec<Entry> {
        let overhead = if self.options.is_empty() {
            8
        } else {
            encrypted_overhead(&self.log)
        };
        entries_from(&self.log, overhead).expect("a log of entries")
    }

    /// Opens the database with `log` beside it: the rows, and the warnings.
    fn open(&self, log: Option<&[u8]>) -> (Vec<i64>, Vec<String>) {
        self.try_open(log).unwrap()
    }

    fn try_open(&self, log: Option<&[u8]>) -> pintaildb::Result<(Vec<i64>, Vec<String>)> {
        for entry in std::fs::read_dir(&self.folder).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let path = self.path();
        std::fs::write(&path, &self.database).unwrap();
        if let Some(log) = log {
            std::fs::write(log_of(&path), log).unwrap();
        }
        self.open_again()
    }

    fn open_again(&self) -> pintaildb::Result<(Vec<i64>, Vec<String>)> {
        let database = Database::open_in_memory()?;
        let mut connection = database.connect()?;
        connection.query(&format!("ATTACH '{}' AS d {}", self.path().display(), self.options))?;
        let warnings = database.take_warnings();
        assert!(database.take_warnings().is_empty(), "each is given once");
        Ok((rows(&mut connection, "d.t"), warnings))
    }

    fn path(&self) -> PathBuf {
        self.folder.join("d.db")
    }

    fn copies(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains("damaged"))
            .collect();
        names.sort();
        names
    }
}

/// What an entry of an encrypted log has besides its size and its bytes: nonce, checksum and, with GCM, a tag.
fn encrypted_overhead(log: &[u8]) -> usize {
    (8..64)
        .find(|&overhead| entries_from(log, overhead).is_some())
        .expect("a log of entries")
}

fn entries_from(log: &[u8], overhead: usize) -> Option<Vec<Entry>> {
    (1..200).find_map(|first| {
        let (mut entries, mut start) = (Vec::new(), first);
        while start < log.len() {
            let size = u64::from_le_bytes(log.get(start..start + 8)?.try_into().unwrap());
            let end = start + 8 + overhead + usize::try_from(size).ok().filter(|&size| size < log.len())?;
            entries.push(Entry {
                start,
                end,
                flush: size == 5,
            });
            start = end;
        }
        let flushes = entries.iter().filter(|entry| entry.flush).count() as i64;
        (start == log.len() && flushes == ROWS).then_some(entries)
    })
}

fn rows(connection: &mut Connection, table: &str) -> Vec<i64> {
    let result = connection.query(&format!("SELECT i FROM {table} ORDER BY i")).unwrap();
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap().parse().unwrap())
        .collect()
}

fn first_rows(count: usize) -> Vec<i64> {
    (1..=count as i64).collect()
}

/// How many commits end up to `position`, and where the last of them does.
fn committed(entries: &[Entry], position: usize) -> (usize, usize) {
    let ends = entries.iter().filter(|entry| entry.flush && entry.end <= position);
    let first = entries[0].start;
    (ends.clone().count(), ends.last().map_or(first, |entry| entry.end))
}

fn all_files(test: &str) -> Vec<Files> {
    vec![
        Files::new(&format!("{test}_plain"), ""),
        Files::new(
            &format!("{test}_gcm"),
            "(ENCRYPTION_KEY 'secret key', ENCRYPTION_CIPHER 'GCM')",
        ),
        Files::new(
            &format!("{test}_ctr"),
            "(ENCRYPTION_KEY 'secret key', ENCRYPTION_CIPHER 'CTR')",
        ),
    ]
}

/// Cut anywhere, the log is what a crash leaves: every commit that is whole is there, and nothing warns.
#[test]
fn a_log_that_a_crash_cut_off_gives_no_warning() {
    for files in all_files("cut") {
        let entries = files.entries();
        let (_, last_commit) = committed(&entries, files.log.len() - 1);
        let before = (0..last_commit).step_by(7);
        for length in before.chain(last_commit..=files.log.len()) {
            let (rows, warnings) = files.open(Some(&files.log[..length]));
            assert_eq!(rows, first_rows(committed(&entries, length).0), "{length}");
            assert_eq!(warnings, Vec::<String>::new(), "{length}");
            assert_eq!(files.copies(), Vec::<String>::new(), "{length}");
        }
    }
}

#[test]
fn an_empty_or_missing_log_gives_no_warning() {
    let files = Files::new("none", "");
    for log in [None, Some(&[][..])] {
        assert_eq!(files.open(log), (Vec::new(), Vec::new()));
        assert_eq!(files.copies(), Vec::<String>::new());
    }
}

/// Checks each entry of the log with each size that can't be right.
fn check_wrong_sizes(files: &Files) {
    let entries = files.entries();
    let len = files.log.len();
    let (_, last_commit) = committed(&entries, len - 1);
    for entry in &entries {
        for size in [0, len as u64, u64::from(u32::MAX), u64::MAX] {
            let mut log = files.log.clone();
            log[entry.start..entry.start + 8].copy_from_slice(&size.to_le_bytes());
            let what = format!("entry {entry:?} of size {size}");
            let (rows, warnings) = files.open(Some(&log));
            let (commits, end) = committed(&entries, entry.start);
            assert_eq!(rows, first_rows(commits), "{what}");
            // in the last commit, zeros can be from a power cut, and an end that can't be read is none
            let is_damage = entry.start < last_commit || size != 0 && !entry.flush;
            if !is_damage {
                assert_eq!(warnings, Vec::<String>::new(), "{what}");
                assert_eq!(files.copies(), Vec::<String>::new(), "{what}");
                continue;
            }
            assert_eq!(warnings.len(), 1, "{what}");
            let ends = ROWS as usize - commits - usize::from(entry.flush);
            for part in [
                format!(
                    "Its last {} of {len} bytes, from byte {end} on, were left out",
                    len - end
                ),
                format!("at least {ends} commit"),
                "d.db.wal.damaged\"".to_string(),
            ] {
                assert!(warnings[0].contains(&part), "{what}: {part}: {}", warnings[0]);
            }
            // the log is gone, and the copy has all of it
            assert_eq!(files.copies(), ["d.db.wal.damaged"], "{what}");
            assert_eq!(std::fs::read(files.folder.join("d.db.wal.damaged")).unwrap(), log);
            assert!(!log_of(&files.path()).exists(), "{what}");
            assert_eq!(files.open_again().unwrap(), (rows, Vec::new()), "{what}");
        }
    }
}

#[test]
fn a_size_that_is_wrong_gives_a_warning() {
    for files in all_files("sizes") {
        check_wrong_sizes(&files);
    }
}

#[test]
fn logs_of_released_versions_are_checked_too() {
    for version in ["v028", "v033"] {
        let files = Files::released(version);
        assert_eq!(files.open(Some(&files.log)), (first_rows(ROWS as usize), Vec::new()));
        let entries = files.entries();
        let (_, last_commit) = committed(&entries, files.log.len() - 1);
        for length in last_commit..files.log.len() {
            let expected = (first_rows(ROWS as usize - 1), Vec::new());
            assert_eq!(files.open(Some(&files.log[..length])), expected, "{length}");
        }
        check_wrong_sizes(&files);
    }
}

/// Zeros to the end can be of a commit that a power cut stopped, so they give no warning. Within an entry, its checksum
/// refuses the log.
#[test]
fn zeros_up_to_the_end_give_no_warning() {
    for files in all_files("zeros") {
        let entries = files.entries();
        for entry in &entries {
            let mut log = files.log.clone();
            log[entry.start..].fill(0);
            let (rows, warnings) = files.open(Some(&log));
            assert_eq!(rows, first_rows(committed(&entries, entry.start).0));
            assert_eq!(warnings, Vec::<String>::new());
            let mut log = files.log.clone();
            log[entry.start + 8..].fill(0);
            assert!(files.try_open(Some(&log)).is_err());
        }
    }
}

/// Zeros with commits behind them are damage.
#[test]
fn zeros_in_the_middle_give_a_warning() {
    for files in all_files("hole") {
        let entries = files.entries();
        let (from, to) = (entries[entries.len() / 3], entries[entries.len() / 2]);
        let mut log = files.log.clone();
        // a part of an entry stays before the next whole one
        log[from.start..to.start + 3].fill(0);
        let (rows, warnings) = files.open(Some(&log));
        assert_eq!(rows, first_rows(committed(&entries, from.start).0));
        assert_eq!(warnings.len(), 1);
        // the C++ baseline has the disk take several commits at once, so there a power cut can do this: not "damaged"
        assert!(
            warnings[0].starts_with("Part of the write-ahead log") && !warnings[0].contains("is damaged"),
            "{}",
            warnings[0]
        );
    }
}

/// Anything over the start of an entry, its checksum and some of its rows included.
#[test]
fn an_entry_that_is_written_over_gives_a_warning() {
    for files in all_files("garbage") {
        let entries = files.entries();
        let entry = entries[entries.len() / 2];
        let mut log = files.log.clone();
        log[entry.start..entry.start + 19].fill(0xA5);
        let (rows, warnings) = files.open(Some(&log));
        assert_eq!(rows, first_rows(committed(&entries, entry.start).0));
        assert_eq!(warnings.len(), 1);
    }
}

/// A BLOB with a copy of a log has ends of commits in it, which are none of the log it is in.
#[test]
fn a_log_in_a_value_gives_no_warning() {
    for options in ["", "(ENCRYPTION_KEY 'secret key')"] {
        let inner = Files::new("value_inner", "");
        let mut files = Files::new("value", options);
        let value = files.folder.join("value.bin");
        std::fs::write(&value, &inner.log).unwrap();
        // another commit, of a table with that value
        std::fs::write(files.path(), &files.database).unwrap();
        std::fs::write(log_of(&files.path()), &files.log).unwrap();
        {
            let database = Database::open_in_memory().unwrap();
            let mut connection = database.connect().unwrap();
            for sql in [
                "SET wal_autocheckpoint = '1GB'; PRAGMA disable_checkpoint_on_shutdown".to_string(),
                format!("ATTACH '{}' AS d {options}", files.path().display()),
                "INSERT INTO d.t VALUES (11, 'before')".to_string(),
                format!(
                    "CREATE TABLE d.b AS SELECT content FROM read_blob('{}')",
                    value.display()
                ),
            ] {
                connection.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            }
            files.database = std::fs::read(files.path()).unwrap();
            files.log = std::fs::read(log_of(&files.path())).unwrap();
        }
        let len = files.log.len();
        assert!(len > inner.log.len());
        for length in (len - inner.log.len() - 60..len).step_by(5) {
            let (rows, warnings) = files.open(Some(&files.log[..length]));
            assert_eq!(rows, first_rows(11), "{length}");
            assert_eq!(warnings, Vec::<String>::new(), "{length}");
        }
        assert_eq!(files.open(Some(&files.log)), (first_rows(11), Vec::new()));
    }
}

/// The version at the start of the log has no checksum. Without it, nothing of the log can be read.
#[test]
fn a_damaged_start_gives_a_warning() {
    for files in all_files("start") {
        let mut log = files.log.clone();
        log[..16].fill(0);
        let (rows, warnings) = files.open(Some(&log));
        assert_eq!(rows, first_rows(0));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(&format!("Its last {0} of {0} bytes, from byte 0 on", log.len())));
        assert_eq!(files.copies(), ["d.db.wal.damaged"]);
    }
}

fn damaged(files: &Files, entry: usize) -> Vec<u8> {
    let mut log = files.log.clone();
    let start = files.entries()[entry].start;
    log[start..start + 8].fill(255);
    log
}

/// A copy is never written over, and a log that is copied already is not copied again.
#[test]
fn copies_of_logs_are_kept() {
    let files = Files::new("copies", "");
    let (first, second) = (damaged(&files, 4), damaged(&files, 9));
    files.open(Some(&first));
    for (log, copies) in [
        (&first, &["d.db.wal.damaged"][..]),
        (&second, &["d.db.wal.damaged", "d.db.wal.damaged2"]),
        (&first, &["d.db.wal.damaged", "d.db.wal.damaged2"]),
        (&second, &["d.db.wal.damaged", "d.db.wal.damaged2"]),
    ] {
        std::fs::write(files.path(), &files.database).unwrap();
        std::fs::write(log_of(&files.path()), log).unwrap();
        let (_, warnings) = files.open_again().unwrap();
        let copy = if log == &first { copies[0] } else { copies[1] };
        assert!(warnings[0].contains(&format!("{copy}\"")), "{}", warnings[0]);
        assert_eq!(files.copies(), copies);
        assert_eq!(&std::fs::read(files.folder.join(copy)).unwrap(), log);
    }
}

/// Whatever a crash leaves of the copying, the next open has the log or a whole copy, and makes one copy.
#[test]
fn a_crash_while_the_log_is_copied_loses_nothing() {
    let files = Files::new("copying", "");
    let log = damaged(&files, 4);
    let (rows, warnings) = files.open(Some(&log));
    let copy = files.folder.join("d.db.wal.damaged");
    let unfinished = files.folder.join("d.db.wal.damaged.tmp");
    // before all of it is written, before it has its name, and before the checkpoint
    for (left, at) in [
        (&log[..0], &unfinished),
        (&log[..log.len() / 2], &unfinished),
        (&log[..], &unfinished),
        (&log[..], &copy),
    ] {
        for file in [&copy, &unfinished] {
            let _ = std::fs::remove_file(file);
        }
        std::fs::write(files.path(), &files.database).unwrap();
        std::fs::write(log_of(&files.path()), &log).unwrap();
        std::fs::write(at, left).unwrap();
        assert_eq!(files.open_again().unwrap(), (rows.clone(), warnings.clone()));
        assert_eq!(files.copies(), ["d.db.wal.damaged"]);
        assert_eq!(std::fs::read(&copy).unwrap(), log);
    }
}

const KILLED: &str = "PINTAILDB_TEST_DAMAGED_LOG";

/// What [`a_process_killed_as_it_opens_the_file_keeps_the_log`] kills: nothing on its own.
#[test]
fn opening_process() {
    if let Some(path) = std::env::var_os(KILLED) {
        std::fs::write(Path::new(&path).with_extension("started"), "").unwrap();
        drop(Database::open(path, false).unwrap());
    }
}

/// Killed at any time, it leaves the log as it was, or a whole copy of it.
#[test]
fn a_process_killed_as_it_opens_the_file_keeps_the_log() {
    let files = Files::new("killed", "");
    let database = Database::open(files.path(), false).unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("SET wal_autocheckpoint = '1GB'; PRAGMA disable_checkpoint_on_shutdown")
        .unwrap();
    connection
        .query("CREATE TABLE t(i INTEGER, s VARCHAR); CHECKPOINT")
        .unwrap();
    for i in 1..=ROWS {
        // under the size from which rows go to the file ahead of a checkpoint
        connection
            .query(&format!(
                "INSERT INTO t SELECT {i}, repeat(md5((i * {i})::VARCHAR), 8) FROM range(2000) r(i)"
            ))
            .unwrap();
    }
    let made = (
        std::fs::read(files.path()).unwrap(),
        std::fs::read(log_of(&files.path())).unwrap(),
    );
    drop((connection, database));
    let files = Files {
        database: made.0,
        log: made.1,
        ..files
    };
    let log = damaged(&files, files.entries().len() / 2);
    let copy = files.folder.join("d.db.wal.damaged");
    let (mut before, mut after) = (0, 0);
    for round in 0..40u64 {
        for entry in std::fs::read_dir(&files.folder).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        std::fs::write(files.path(), &files.database).unwrap();
        std::fs::write(log_of(&files.path()), &log).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "opening_process"])
            .env(KILLED, files.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        while !files.path().with_extension("started").exists() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        std::thread::sleep(std::time::Duration::from_millis(round * 3));
        let _ = child.kill();
        child.wait().unwrap();
        let is_whole = |path: &Path| std::fs::read(path).is_ok_and(|there| there == log);
        match is_whole(&copy) {
            true => after += 1,
            false => {
                assert!(is_whole(&log_of(&files.path())), "round {round}");
                assert!(!copy.exists(), "round {round}: a copy that is not whole");
                before += 1;
            }
        }
        files.open_again().unwrap();
        assert_eq!(files.copies(), ["d.db.wal.damaged"], "round {round}");
        assert!(is_whole(&copy), "round {round}");
    }
    println!("killed before the copy {before} times, after it {after}");
}

#[cfg(unix)]
#[test]
fn the_copy_has_the_permissions_of_the_log() {
    use std::os::unix::fs::PermissionsExt;
    let files = Files::new("permissions", "");
    for mode in [0o600, 0o640, 0o644] {
        let _ = std::fs::remove_file(files.folder.join("d.db.wal.damaged"));
        std::fs::write(files.path(), &files.database).unwrap();
        std::fs::write(log_of(&files.path()), damaged(&files, 4)).unwrap();
        std::fs::set_permissions(log_of(&files.path()), std::fs::Permissions::from_mode(mode)).unwrap();
        files.open_again().unwrap();
        let copy = std::fs::metadata(files.folder.join("d.db.wal.damaged")).unwrap();
        assert_eq!(copy.permissions().mode() & 0o777, mode);
    }
}

/// Read-only, nothing is written, so there is no need for a copy: each open warns.
#[test]
fn a_database_that_is_only_read_keeps_its_log() {
    let files = Files::new("read_only", "");
    let log = damaged(&files, 4);
    std::fs::write(files.path(), &files.database).unwrap();
    std::fs::write(log_of(&files.path()), &log).unwrap();
    for _ in 0..2 {
        let database = Database::open(files.path(), true).unwrap();
        let warnings = database.take_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(!warnings[0].contains("A copy"), "{}", warnings[0]);
        assert!(!rows(&mut database.connect().unwrap(), "t").is_empty());
        drop(database);
        assert_eq!(files.copies(), Vec::<String>::new());
        assert_eq!(std::fs::read(log_of(&files.path())).unwrap(), log);
        assert_eq!(std::fs::read(files.path()).unwrap(), files.database);
    }
}

/// Where the log can't be copied, the database can only be read, and the log stays: opened or attached.
#[cfg(unix)]
#[test]
fn without_a_copy_the_database_is_not_written() {
    use std::os::unix::fs::PermissionsExt;
    let files = Files::new("no_copy", "");
    let log = damaged(&files, 4);
    std::fs::write(files.path(), &files.database).unwrap();
    std::fs::write(log_of(&files.path()), &log).unwrap();
    let permit = |mode| std::fs::set_permissions(&files.folder, std::fs::Permissions::from_mode(mode)).unwrap();
    for attached in [false, true] {
        permit(0o555);
        let is_root = std::fs::write(files.folder.join("probe"), "").is_ok();
        let (database, table) = if attached {
            (Database::open_in_memory().unwrap(), "d.t")
        } else {
            (Database::open(files.path(), false).unwrap(), "t")
        };
        let mut connection = database.connect().unwrap();
        if attached {
            let attach = format!("ATTACH '{}' AS d", files.path().display());
            connection.query(&attach).unwrap();
        }
        let (warnings, found) = (database.take_warnings(), rows(&mut connection, table));
        let written = connection.query(&format!("INSERT INTO {table} VALUES (11, 'row 11')"));
        drop((connection, database));
        permit(0o755);
        if is_root {
            return;
        }
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("could not be copied"), "{}", warnings[0]);
        assert!(!found.is_empty());
        let error = written.map(drop).unwrap_err().to_string();
        for part in ["This database can only be read", "make room", "could not be copied"] {
            assert!(error.contains(part), "{error}");
        }
        assert_eq!(files.copies(), Vec::<String>::new());
        assert_eq!(std::fs::read(log_of(&files.path())).unwrap(), log);
        assert_eq!(std::fs::read(files.path()).unwrap(), files.database);
    }
}

#[cfg(unix)]
const WITHOUT_ROOM: &str = "PINTAILDB_TEST_NO_ROOM_FOR_LOG";

/// What [`a_copy_without_room_leaves_the_log`] runs with a limit on the size of files: nothing on its own.
#[cfg(unix)]
#[test]
fn process_without_room() {
    let Some(path) = std::env::var_os(WITHOUT_ROOM) else {
        return;
    };
    let database = Database::open(path, false).unwrap();
    let warnings = database.take_warnings();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("could not be copied"), "{}", warnings[0]);
    let mut connection = database.connect().unwrap();
    assert!(!rows(&mut connection, "t").is_empty());
    let error = connection.query("INSERT INTO t VALUES (11, 'row 11')").map(drop);
    let error = error.unwrap_err().to_string();
    assert!(error.contains("could not be copied"), "{error}");
}

/// A copy that has only a part of the log, as no more could be written, is removed, and the log and the database stay.
/// With room again, the next open makes the copy. A limit on the size of files stands for a disk that is full.
#[cfg(unix)]
#[test]
fn a_copy_without_room_leaves_the_log() {
    let files = Files::new("no_room", "");
    let log = damaged(&files, 4);
    assert!(log.len() > 1024, "the limit is one block, of 512 or 1024 bytes");
    std::fs::write(files.path(), &files.database).unwrap();
    std::fs::write(log_of(&files.path()), &log).unwrap();
    // with the signal ignored, which the program takes over, a write over the limit is an error
    let output = std::process::Command::new("sh")
        .args([
            "-c",
            "trap '' XFSZ; ulimit -f 1; exec \"$0\" --exact process_without_room",
        ])
        .arg(std::env::current_exe().unwrap())
        .env(WITHOUT_ROOM, files.path())
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && shown.contains("1 passed"), "{shown}");
    assert_eq!(files.copies(), Vec::<String>::new());
    assert!(!files.folder.join("d.db.wal.damaged.tmp").exists());
    assert_eq!(std::fs::read(log_of(&files.path())).unwrap(), log);
    assert_eq!(std::fs::read(files.path()).unwrap(), files.database);

    let (_, warnings) = files.open_again().unwrap();
    assert!(warnings[0].contains("A copy of the log is in"), "{}", warnings[0]);
    assert_eq!(files.copies(), ["d.db.wal.damaged"]);
    assert_eq!(std::fs::read(files.folder.join("d.db.wal.damaged")).unwrap(), log);
}

/// An ATTACH has the warning in the log of the engine as well.
#[test]
fn an_attach_logs_the_warning() {
    let files = Files::new("logged", "");
    std::fs::write(files.path(), &files.database).unwrap();
    std::fs::write(log_of(&files.path()), damaged(&files, 4)).unwrap();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("CALL enable_logging(level = 'warning')").unwrap();
    connection
        .query(&format!("ATTACH '{}' AS d", files.path().display()))
        .unwrap();
    let logged = connection
        .query("SELECT message FROM pintaildb_logs WHERE log_level = 'WARNING' AND message LIKE '%could not be read%'")
        .unwrap();
    assert_eq!(logged.row_count(), 1);
    assert_eq!(logged.value(0, 0).try_to_string().unwrap(), database.take_warnings()[0]);
}
