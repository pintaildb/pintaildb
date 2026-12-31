//! Files with an interrupted checkpoint, put together from what one does to its file.
#![allow(dead_code, reason = "each test file uses some of it")]

use pintaildb_core::storage::block_manager::FileChange;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const SETTINGS: &str =
    "SET force_mbedtls_unsafe=true; SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown";
pub const HEADERS: usize = 3 * 4096;
pub const PAGE: usize = 4096;

/// How a file is attached.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub block_size: usize,
    pub cipher: Option<&'static str>,
}

pub const KINDS: [Kind; 5] = [
    Kind::new(16384, None),
    Kind::new(65536, None),
    Kind::new(262144, None),
    Kind::new(16384, Some("GCM")),
    Kind::new(262144, Some("CTR")),
];

/// Those of the tests that run each time: many small blocks, one large, and both ciphers.
pub const FEW_KINDS: [Kind; 3] = [KINDS[0], KINDS[3], KINDS[4]];

impl Kind {
    pub const fn new(block_size: usize, cipher: Option<&'static str>) -> Self {
        Self { block_size, cipher }
    }

    pub fn attach(self, path: &Path, read_only: bool) -> pintaildb_common::Result<Arc<DatabaseInstance>> {
        // so that a few thousand rows are written ahead of a checkpoint, to the first blocks that are free
        self.attach_with(path, if read_only { "READ_ONLY" } else { "ROW_GROUP_SIZE 2048" })
    }

    pub fn attach_with(self, path: &Path, more: &str) -> pintaildb_common::Result<Arc<DatabaseInstance>> {
        let db = DatabaseInstance::new();
        run(&db, SETTINGS);
        let mut options = format!("BLOCK_SIZE {}", self.block_size);
        if let Some(cipher) = self.cipher {
            options += &format!(", ENCRYPTION_KEY 'a key', ENCRYPTION_CIPHER '{cipher}'");
        }
        options += &format!(", {more}");
        ClientContext::new(db.clone()).query(&format!("ATTACH '{}' AS m ({options})", path.display()))?;
        Ok(db)
    }
}

pub fn with(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

pub fn remove(path: &Path) {
    for suffix in ["", ".wal", ".wal.checkpoint", ".wal.recovery"] {
        let _ = std::fs::remove_file(with(path, suffix));
    }
}

pub fn file(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("interrupted_{name}.db"));
    remove(&path);
    path
}

pub fn run(db: &Arc<DatabaseInstance>, sql: &str) {
    ClientContext::new(db.clone())
        .query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// The rows of every table, summed up.
pub fn contents(db: &Arc<DatabaseInstance>) -> pintaildb_common::Result<Vec<String>> {
    let mut connection = ClientContext::new(db.clone());
    let texts = |connection: &mut ClientContext, sql: &str| -> pintaildb_common::Result<Vec<String>> {
        let result = connection.query(sql)?;
        Ok((0..result.row_count())
            .flat_map(|row| (0..result.column_count()).map(move |column| (column, row)))
            .map(|(column, row)| result.value(column, row).try_to_string().unwrap())
            .collect())
    };
    let tables = "SELECT table_name FROM pintaildb_tables() WHERE database_name = 'm' ORDER BY 1";
    let mut found = Vec::new();
    for table in texts(&mut connection, tables)? {
        let sums = format!("SELECT count(*), sum(hash(COLUMNS(*))) FROM m.{table}");
        found.push(format!("{table}: {}", texts(&mut connection, &sums)?.join(" ")));
    }
    Ok(found)
}

/// A file with commits in its log, and what the checkpoint of them does to it.
pub struct Checkpoint {
    pub kind: Kind,
    pub before: Vec<u8>,
    pub log: Vec<u8>,
    pub changes: Vec<FileChange>,
    /// what the file has without the log, and with it
    pub old: Vec<String>,
    pub new: Vec<String>,
}

/// Stops the checkpoint of what `sql` changes in the database at `path` before it is done with the log.
pub fn checkpoint(kind: Kind, path: &Path, sql: &str) -> Checkpoint {
    let db = kind.attach(path, false).unwrap();
    let old = contents(&db).unwrap();
    run(&db, sql);
    let new = contents(&db).unwrap();
    let before = std::fs::read(path).unwrap();
    db.record_file_changes("m");
    run(&db, "SET debug_checkpoint_abort='before_wal_finish'");
    assert!(ClientContext::new(db.clone()).query("CHECKPOINT m").is_err());
    let changes = db.record_file_changes("m");
    drop(db);
    let result = Checkpoint {
        kind,
        before,
        log: std::fs::read(with(path, ".wal")).unwrap(),
        changes,
        old,
        new,
    };
    assert_eq!(result.up_to(result.changes.len()), std::fs::read(path).unwrap());
    result
}

pub fn apply(file: &mut Vec<u8>, location: usize, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    file.resize(file.len().max(location + bytes.len()), 0);
    file[location..location + bytes.len()].copy_from_slice(bytes);
}

pub struct Random(pub u64);

impl Random {
    pub fn new() -> Self {
        Self(0x9E37_79B9_7F4A_7C15)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Does `unsynced` to `file` as a power cut leaves it: nothing, all or some pages of each write.
    pub fn lose_some(&mut self, file: &mut Vec<u8>, unsynced: &[FileChange]) {
        for change in unsynced {
            match change {
                FileChange::Write { location, bytes } => {
                    let how = self.next() % 4;
                    // the disk writes a header, which is one page, whole
                    for (page, data) in bytes.chunks(PAGE).enumerate() {
                        if how == 0 || (how > 1 && (bytes.len() == PAGE || self.next().is_multiple_of(2))) {
                            apply(file, *location as usize + page * PAGE, data);
                        }
                    }
                }
                FileChange::SetLength(length) if self.next().is_multiple_of(2) => file.truncate(*length as usize),
                _ => {}
            }
        }
    }
}

/// `changes` done to `file`.
pub fn apply_all(file: &mut Vec<u8>, changes: &[FileChange]) {
    for change in changes {
        match change {
            FileChange::Write { location, bytes } => apply(file, *location as usize, bytes),
            FileChange::SetLength(length) => file.truncate(*length as usize),
            FileChange::Sync => {}
        }
    }
}

impl Checkpoint {
    /// Wide tables and the places others left between them, so that the metadata of new ones goes to several blocks that
    /// the file has already where those are small.
    pub fn new(name: &str, kind: Kind) -> Self {
        let path = file(name);
        let db = kind.attach(&path, false).unwrap();
        let wide = |name: &str, rows: usize| {
            let columns: String = (0..14)
                .map(|column| format!(", i * {column} + 0.5 AS c{column}"))
                .collect();
            format!("CREATE TABLE m.{name} AS SELECT i, 'text ' || i AS s{columns} FROM range({rows}) r(i);")
        };
        for table in 0..12 {
            run(&db, &wide(&format!("t{table}"), 20 + table * 3));
        }
        run(&db, "CHECKPOINT m");
        for table in [1, 4, 5, 8, 10] {
            run(&db, &format!("DROP TABLE m.t{table}; CHECKPOINT m"));
        }
        drop(db);
        let mut sql = "INSERT INTO m.t0(i, s) VALUES (-1, 'in the log'); DELETE FROM m.t3 WHERE i % 7 = 0;
             UPDATE m.t6 SET s = 'changed' WHERE i < 10;"
            .to_string();
        for table in 0..8 {
            sql += &wide(&format!("n{table}"), 50);
        }
        checkpoint(kind, &path, &sql)
    }

    pub fn up_to(&self, count: usize) -> Vec<u8> {
        let mut file = self.before.clone();
        apply_all(&mut file, &self.changes[..count]);
        file
    }

    /// Whether what is written at `location` was in the file before.
    pub fn writes_over(&self, location: u64) -> bool {
        (location as usize) < self.before.len()
    }

    /// How many blocks the checkpoint writes over: those written between the sync of their copies and that before the
    /// header.
    pub fn written_over(&self) -> usize {
        let after = self
            .changes
            .iter()
            .skip_while(|change| **change != FileChange::Sync)
            .skip(1);
        after.take_while(|change| **change != FileChange::Sync).count()
    }

    /// The files a killed process leaves: all that was written until then, and a part of the write it was in. Not `all` of
    /// them are the first and last block of rows, the first and last copy, every block written over, the header, and what
    /// comes after it.
    pub fn killed(&self, all: bool, see: &mut dyn FnMut(String, Vec<u8>)) {
        let first_sync = self
            .changes
            .iter()
            .position(|change| *change == FileChange::Sync)
            .unwrap();
        let over = first_sync + 1..first_sync + 1 + self.written_over();
        let copies = first_sync - over.len()..first_sync;
        let few = [0, copies.start - 1, copies.start, copies.end - 1];
        for (at, change) in self.changes.iter().enumerate() {
            let FileChange::Write { location, bytes } = change else {
                see(format!("killed before {at}"), self.up_to(at));
                continue;
            };
            let block = bytes.len() == self.kind.block_size;
            let cuts = match (all, over.contains(&at)) {
                // headers and blocks of rows are nothing new here
                (true, _) if block => vec![0, 8, PAGE, 20480, 131072, bytes.len() - 1],
                (false, true) => vec![8, bytes.len() / 2],
                (false, false) if block && few.contains(&at) => vec![PAGE],
                (false, false) if block => vec![],
                _ => vec![0],
            };
            for cut in cuts.into_iter().filter(|cut| *cut < bytes.len()) {
                let mut file = self.up_to(at);
                apply(&mut file, *location as usize, &bytes[..cut]);
                see(format!("killed {cut} bytes into {at}"), file);
            }
        }
        see("killed after all".to_string(), self.up_to(self.changes.len()));
    }

    /// The files a power cut leaves: all until a sync, and of each write after it nothing, all or some pages.
    pub fn power_cut(&self, rounds: usize, see: &mut dyn FnMut(String, Vec<u8>)) {
        let mut random = Random::new();
        let mut start = 0;
        while start < self.changes.len() {
            let rest = &self.changes[start..];
            let unsynced = rest.split(|change| *change == FileChange::Sync).next().unwrap();
            for round in 0..rounds {
                let mut file = self.up_to(start);
                random.lose_some(&mut file, unsynced);
                see(format!("power cut {round} after {start}"), file);
            }
            start += unsynced.len() + 1;
        }
    }

    /// That `bytes` opens, with the log and without it, can be written to, and is whole after another checkpoint.
    pub fn check(&self, path: &Path, name: &str, bytes: &[u8]) {
        for log in [true, false] {
            let name = format!("{:?}, {name}, with the log: {log}", self.kind);
            let start = || {
                remove(path);
                std::fs::write(path, bytes).unwrap();
                if log {
                    std::fs::write(with(path, ".wal"), &self.log).unwrap();
                }
            };
            let open = |read_only: bool| {
                let db = self.kind.attach(path, read_only);
                db.unwrap_or_else(|error| panic!("{name}, read-only: {read_only}: {error}"))
            };
            let read = |db: &Arc<DatabaseInstance>| contents(db).unwrap_or_else(|error| panic!("{name}: {error}"));
            start();
            let found = read(&open(true));
            assert!(found == self.new || (!log && found == self.old), "{name}: {found:?}");
            assert!(
                std::fs::read(path).unwrap() == bytes,
                "{name}: opened read-only, it changed"
            );

            // rows go to the first free blocks before anything has read all of the metadata, and then it stops again
            let db = open(false);
            run(
                &db,
                "CREATE TABLE m.a AS SELECT i, repeat('x', i % 300) AS s, i / 3 AS d FROM range(6000) r(i)",
            );
            let rows = |db: &Arc<DatabaseInstance>| {
                let mut found = read(db);
                assert!(found.remove(0).starts_with("a: 6000 "), "{name}");
                found
            };
            drop(db);
            let db = open(false);
            assert_eq!(rows(&db), found, "{name}, written to");
            run(
                &db,
                "INSERT INTO m.a SELECT * FROM m.a LIMIT 0; DROP TABLE m.t0; CHECKPOINT m",
            );
            drop(db);
            let found: Vec<String> = found.into_iter().filter(|table| !table.starts_with("t0:")).collect();
            assert_eq!(rows(&open(true)), found, "{name}, after a checkpoint");
        }
    }
}
