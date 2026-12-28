//! `ATTACH ... (READ_ONLY, IGNORE_METADATA_CHECKSUMS)` reads a file whose checkpoint an older version stopped in the middle
//! of, which left a metadata block partly new, without a copy of it.

mod checkpoints;

use checkpoints::*;
use pintaildb_core::storage::block_manager::{FileChange, SingleFileBlockManager};
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const OPTIONS: &str = "READ_ONLY, IGNORE_METADATA_CHECKSUMS";

fn rows(connection: &mut ClientContext, sql: &str) -> Result<Vec<String>, String> {
    let result = connection
        .query(sql)
        .map_err(|error| format!("{:?}: {}", error.kind, error.message))?;
    let text = |column, row| {
        let value = result.value(column, row);
        let null = value.is_null();
        if null {
            "NULL".to_string()
        } else {
            value.try_to_string().unwrap()
        }
    };
    let line = |row| {
        (0..result.column_count())
            .map(|column| text(column, row))
            .collect::<Vec<_>>()
    };
    Ok((0..result.row_count()).map(|row| line(row).join("|")).collect())
}

fn attach(path: &Path, options: &str) -> Result<(ClientContext, Vec<String>), String> {
    let mut connection = ClientContext::new(DatabaseInstance::new());
    let sql = format!("ATTACH '{}' AS m ({options})", path.display());
    let listed = rows(&mut connection, &sql)?;
    Ok((connection, listed))
}

fn write(path: &Path, bytes: &[u8], log: Option<&[u8]>) {
    remove(path);
    std::fs::write(path, bytes).unwrap();
    if let Some(log) = log {
        std::fs::write(with(path, ".wal"), log).unwrap();
    }
}

/// What the checkpoint does before it writes over blocks, as a version without copies does it, and those writes.
fn as_older(checkpoint: &Checkpoint) -> (Vec<u8>, &[FileChange]) {
    let synced = checkpoint.changes.iter().position(|change| *change == FileChange::Sync);
    let (synced, over) = (synced.unwrap(), checkpoint.written_over());
    let mut file = checkpoint.before.clone();
    apply_all(&mut file, &checkpoint.changes[..synced - over]);
    (file, &checkpoint.changes[synced + 1..synced + 1 + over])
}

/// Every file that an older version could leave in the middle of writing over a block: up to each of its places and into
/// it, and with some of the pages missing. Without `all`, only some of the places.
fn torn(checkpoint: &Checkpoint, all: bool, see: &mut dyn FnMut(String, Vec<u8>)) {
    let (mut file, over) = as_older(checkpoint);
    let part = ((checkpoint.kind.block_size - 8) / 64) & !7;
    // an encrypted block that is not whole can't be read wherever it stops
    let step = match checkpoint.kind.cipher {
        Some(_) => 21,
        None if all => 1,
        None if part < 1000 => 5,
        None => 21,
    };
    let into: &[usize] = if part < 1000 { &[0, part / 2] } else { &[0] };
    let places = (0..64)
        .step_by(step)
        .flat_map(|index| into.iter().map(move |into| 8 + index * part + into));
    let cuts: Vec<usize> = [0, 4].into_iter().chain(places).collect();
    let start = file.clone();
    for (at, change) in over.iter().enumerate() {
        let FileChange::Write { location, bytes } = change else {
            unreachable!()
        };
        for &cut in &cuts {
            let mut torn = file.clone();
            apply(&mut torn, *location as usize, &bytes[..cut]);
            see(format!("block {at} up to byte {cut}"), torn);
        }
        apply(&mut file, *location as usize, bytes);
    }
    see("all of them".to_string(), file);
    let mut random = Random::new();
    for round in 0..if all { 40 } else { 5 } {
        let mut torn = start.clone();
        random.lose_some(&mut torn, over);
        see(format!("some pages, {round}"), torn);
    }
}

#[test]
fn a_checkpoint_that_an_older_version_stopped_in_loses_nothing() {
    stopped(false);
}

/// `cargo test -p pintaildb-database --test ignore_metadata_checksums -- --ignored`
#[test]
#[ignore = "takes minutes in a debug build"]
fn every_place_an_older_version_stopped_at() {
    stopped(true);
}

fn stopped(all: bool) {
    for kind in KINDS {
        let name = format!("older_{all}_{}_{}", kind.block_size, kind.cipher.unwrap_or("plain"));
        let checkpoint = Checkpoint::new(&name, kind);
        let path = file(&format!("{name}_state"));
        let (mut damaged, mut whole) = (0, 0);
        torn(&checkpoint, all, &mut |state, bytes| {
            for log in [true, false] {
                let name = format!("{kind:?}, {state}, with the log: {log}");
                write(&path, &bytes, log.then_some(&checkpoint.log));
                let plain = kind.attach(&path, true).and_then(|db| contents(&db));
                let ignoring = kind.attach_with(&path, OPTIONS).and_then(|db| contents(&db));
                let expected = if log { &checkpoint.new } else { &checkpoint.old };
                match plain {
                    Ok(found) => {
                        whole += 1;
                        assert_eq!(&found, expected, "{name}");
                        assert_eq!(&ignoring.unwrap(), expected, "{name}");
                    }
                    Err(error) if kind.cipher.is_none() => {
                        damaged += 1;
                        assert!(
                            error.message.contains("does not match stored checksum"),
                            "{name}: {error}"
                        );
                        assert!(
                            error.message.contains("(READ_ONLY, IGNORE_METADATA_CHECKSUMS)"),
                            "{name}: {error}"
                        );
                        assert!(error.message.contains("/storage/damaged/"), "{name}: {error}");
                        let found = ignoring.unwrap_or_else(|error| panic!("{name}: {error}"));
                        assert_eq!(&found, expected, "{name}");
                    }
                    Err(error) => {
                        damaged += 1;
                        assert!(error.message.contains("/storage/damaged/"), "{name}: {error}");
                        let error = ignoring.expect_err(&name).message;
                        assert!(error.contains("the database is encrypted"), "{name}: {error}");
                    }
                }
                assert!(std::fs::read(&path).unwrap() == bytes, "{name}: the file changed");
                assert_eq!(
                    std::fs::read(with(&path, ".wal")).ok().as_ref(),
                    log.then_some(&checkpoint.log),
                    "{name}"
                );
            }
        });
        assert!(damaged > 10 && whole > 0, "{kind:?}: {damaged} damaged, {whole} whole");
    }
}

/// A file with one block stopped in the middle of, its log, and what it has.
fn one_torn(name: &str) -> (PathBuf, Checkpoint, u64) {
    let checkpoint = Checkpoint::new(name, KINDS[0]);
    let (mut bytes, over) = as_older(&checkpoint);
    let FileChange::Write { location, bytes: new } = &over[0] else {
        unreachable!()
    };
    apply(&mut bytes, *location as usize, &new[..new.len() / 2]);
    let path = file(&format!("{name}_state"));
    write(&path, &bytes, Some(&checkpoint.log));
    let location = *location;
    (path, checkpoint, location)
}

#[test]
fn it_says_which_blocks_it_read() {
    let (path, checkpoint, location) = one_torn("listed");
    let bytes = std::fs::read(&path).unwrap();
    let mut connection = ClientContext::new(DatabaseInstance::new());
    rows(
        &mut connection,
        "SET enable_logging = true; SET logging_level = 'warning'",
    )
    .unwrap();
    let attach = |how: &str, options: &str| format!("{how} '{}' AS m ({options})", path.display());
    let listed = rows(&mut connection, &attach("ATTACH", OPTIONS)).unwrap();
    let block = (location - HEADERS as u64) / 16384;
    assert_eq!(listed.len(), 1, "{listed:?}");
    let values: Vec<&str> = listed[0].split('|').collect();
    assert_eq!(values[..3], ["m", &block.to_string(), &location.to_string()]);
    assert!((1..64).contains(&values[3].parse::<u32>().unwrap()), "{listed:?}");
    let stored = u64::from_le_bytes(bytes[location as usize..][..8].try_into().unwrap());
    assert_eq!(values[4], stored.to_string());
    assert_ne!(values[4], values[5]);
    assert_eq!(values[6..], [&checkpoint.log.len().to_string(), "0"]);
    // also where it is attached already, but only in the same way
    assert_eq!(
        rows(&mut connection, &attach("ATTACH IF NOT EXISTS", OPTIONS)).unwrap(),
        listed
    );
    let error = rows(&mut connection, &attach("ATTACH IF NOT EXISTS", "READ_ONLY")).unwrap_err();
    assert!(
        error.contains("already attached with IGNORE_METADATA_CHECKSUMS"),
        "{error}"
    );
    let logged = "SELECT message FROM pintaildb_logs WHERE log_level = 'WARNING'";
    let logged = rows(&mut connection, logged).unwrap();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].starts_with(&format!("The checksum of metadata block {block} of database \"m\"")),
        "{logged:?}"
    );
    assert!(rows(&mut connection, "DELETE FROM m.t0").is_err());
    // there is nothing to write, and it writes nothing (see the end)
    let _ = rows(&mut connection, "CHECKPOINT m");

    // everything goes to a new file, which opens as any other
    for new in ["copied", "imported"] {
        let target = file(&format!("listed_{new}"));
        rows(&mut connection, &format!("ATTACH '{}' AS new", target.display())).unwrap();
        if new == "copied" {
            rows(&mut connection, "COPY FROM DATABASE m TO new").unwrap();
        } else {
            let folder = path.with_extension("export");
            let _ = std::fs::remove_dir_all(&folder);
            rows(
                &mut connection,
                &format!("EXPORT DATABASE m TO '{}' (FORMAT parquet)", folder.display()),
            )
            .unwrap();
            rows(&mut connection, "USE new").unwrap();
            rows(&mut connection, &format!("IMPORT DATABASE '{}'", folder.display())).unwrap();
            rows(&mut connection, "USE memory").unwrap();
        }
        rows(&mut connection, "DETACH new").unwrap();
        let db = DatabaseInstance::new();
        run(&db, &format!("ATTACH '{}' AS m", target.display()));
        assert_eq!(contents(&db).unwrap(), checkpoint.new, "{new}");
    }
    drop(connection);
    assert!(std::fs::read(&path).unwrap() == bytes);
}

/// What a crash left at the end of the log was never confirmed, which can't be told from damage: it says so.
#[test]
fn it_says_what_it_leaves_out_of_the_log() {
    let (path, checkpoint, _) = one_torn("log_end");
    let mut log = checkpoint.log.clone();
    log.extend_from_slice(&[7; 9]);
    std::fs::write(with(&path, ".wal"), &log).unwrap();
    let (_, listed) = attach(&path, OPTIONS).unwrap();
    assert!(listed[0].ends_with(&format!("|{}|9", log.len())), "{listed:?}");
    std::fs::remove_file(with(&path, ".wal")).unwrap();
    let (_, listed) = attach(&path, OPTIONS).unwrap();
    assert!(listed[0].ends_with("|NULL|NULL"), "{listed:?}");
    // damage in the middle of it is an error, not fewer commits
    let mut log = checkpoint.log.clone();
    let middle = log.len() / 2;
    log[middle] ^= 1;
    std::fs::write(with(&path, ".wal"), &log).unwrap();
    let error = attach(&path, OPTIONS).expect_err("the log is damaged");
    assert!(error.contains("Corrupt WAL file"), "{error}");
}

#[test]
fn it_needs_a_file_that_is_only_read() {
    let (path, ..) = one_torn("writable");
    for options in [
        "IGNORE_METADATA_CHECKSUMS",
        "READ_WRITE, IGNORE_METADATA_CHECKSUMS true",
    ] {
        let error = attach(&path, options).expect_err("it is not READ_ONLY");
        assert!(
            error.contains("IGNORE_METADATA_CHECKSUMS") && error.contains("READ_ONLY"),
            "{error}"
        );
    }
    let error = attach(&path, "READ_ONLY, IGNORE_METADATA_CHECKSUMS false").err();
    assert!(error.expect("it is off").contains("does not match stored checksum"));
    let mut connection = ClientContext::new(DatabaseInstance::new());
    assert!(rows(&mut connection, "SET ignore_metadata_checksums = true").is_err());
}

/// The checksums of blocks of rows count as ever.
#[test]
fn a_damaged_block_of_rows_is_an_error() {
    let (path, ..) = one_torn("rows");
    let mut bytes = std::fs::read(&path).unwrap();
    let metadata = metadata_blocks(&path);
    let (mut connection, _) = attach(&path, OPTIONS).unwrap();
    let used = "SELECT DISTINCT block_id FROM pragma_storage_info('m.main.t0') WHERE block_id >= 0";
    let used = rows(&mut connection, used).unwrap();
    drop(connection);
    let block: usize = used[0].parse().unwrap();
    assert!(metadata.iter().all(|(id, _)| *id != block));
    bytes[HEADERS + block * 16384 + 100] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    let (mut connection, _) = attach(&path, OPTIONS).unwrap();
    let error = rows(&mut connection, "SELECT sum(hash(COLUMNS(*))) FROM m.t0").unwrap_err();
    assert!(error.contains("does not match stored checksum"), "{error}");
    assert!(!error.contains("IGNORE_METADATA_CHECKSUMS"), "{error}");
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../pintaildb/tests/fixtures")
        .join(name)
}

/// The metadata blocks of a file, whichever checksums are wrong, and a mask of their free places.
fn metadata_blocks(path: &Path) -> Vec<(usize, u64)> {
    let blocks = Arc::new(SingleFileBlockManager::open(path, true, None).unwrap());
    blocks.ignore_metadata_checksums();
    let pool = pintaildb_core::storage::buffer_pool::BufferPool::new(1 << 28);
    let buffer = pintaildb_core::storage::buffer_manager::BufferManager::new(blocks.clone(), pool);
    pintaildb_core::storage::metadata::load_free_list(&buffer).unwrap();
    blocks
        .metadata_blocks()
        .into_iter()
        .map(|(id, free)| (id as usize, free))
        .collect()
}

const FIXTURES: [&str; 6] = [
    "modern.db",
    "deletes.db",
    "nested.db",
    "parsed_v100.db",
    "parsed_v150.db",
    "parsed_v200.db",
];

/// All that the tables of `m` hold, or the error of reading one.
fn everything(connection: &mut ClientContext) -> Vec<String> {
    let tables = "SELECT '\"' || schema_name || '\".\"' || table_name || '\"' FROM pintaildb_tables() \
                  WHERE database_name = 'm' ORDER BY ALL";
    let tables = match rows(connection, tables) {
        Ok(tables) => tables,
        Err(error) => return vec![format!("ERROR {error}")],
    };
    let mut found = Vec::new();
    for table in tables {
        match rows(connection, &format!("SELECT rowid, * FROM m.{table}")) {
            Ok(rows) => found.extend(rows),
            Err(error) => found.push(format!("ERROR {error}")),
        }
        found.push(table);
    }
    found
}

#[test]
fn a_healthy_file_reads_the_same_with_it() {
    for name in FIXTURES {
        let (mut plain, _) = attach(&fixture(name), "READ_ONLY").unwrap();
        let (mut ignoring, listed) = attach(&fixture(name), OPTIONS).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(listed.is_empty(), "{name}: {listed:?}");
        assert_eq!(everything(&mut ignoring), everything(&mut plain), "{name}");
    }
}

/// Damage in the places that are in use can't always be told, as only the checksum would. But it never ends the process, and
/// takes neither long nor much memory.
#[test]
fn damage_in_use_is_an_error_or_reads_as_something() {
    damage(250);
}

/// `cargo test -p pintaildb-database --test ignore_metadata_checksums -- --ignored`
#[test]
#[ignore = "takes minutes in a debug build"]
fn more_damage_in_use() {
    damage(5000);
}

fn damage(cases: u64) {
    let (torn, checkpoint, _) = one_torn(&format!("damaged_{cases}"));
    let files = FIXTURES.map(fixture).into_iter().chain([torn]);
    let path = file(&format!("damage_{cases}_state"));
    let mut panics = Vec::new();
    let (mut refused, mut failed, mut same, mut other) = (0, 0, 0, 0);
    for (number, source) in files.enumerate() {
        let bytes = std::fs::read(&source).unwrap();
        let blocks = SingleFileBlockManager::open(&source, true, None).unwrap();
        let (size, metadata) = (blocks.block_alloc_size(), metadata_blocks(&source));
        drop(blocks);
        let part = ((size - 8) / 64) & !7;
        let places: Vec<usize> = metadata
            .iter()
            .flat_map(|(id, free)| (0..64).map(move |index| (id, free, index)))
            .filter(|(_, free, index)| *free >> index & 1 == 0)
            .map(|(id, _, index)| HEADERS + id * size + 8 + index * part)
            .collect();
        let expected = everything(&mut attach(&source, OPTIONS).unwrap().0);
        let errors = |found: &[String]| {
            found
                .iter()
                .filter(|row| row.starts_with("ERROR"))
                .cloned()
                .collect::<Vec<_>>()
        };
        println!("{}: errors as it is: {:?}", source.display(), errors(&expected));
        for case in 0..cases {
            let mut random =
                Random(0x9E37_79B9_7F4A_7C15 ^ (case + 1).wrapping_mul(0x1234_5678_9ABC_DEF1) ^ number as u64);
            let mut below = |end: usize| (random.next() % end as u64) as usize;
            let mut damaged = bytes.clone();
            for _ in 0..=below(3) {
                let at = places[below(places.len())] + below(part - 16);
                match below(6) {
                    0 => damaged[at] = below(256) as u8,
                    1 => damaged[at] ^= 1 << below(8),
                    2 => damaged[at..at + 8].fill(0xFF),
                    3 => damaged[at..at + 16].fill(0),
                    4 => (0..16).for_each(|byte| damaged[at + byte] = below(256) as u8),
                    // a part of another place, as if it had been written here
                    _ => {
                        let from = places[below(places.len())] + below(part - 16);
                        damaged.copy_within(from..from + 16, at);
                    }
                }
            }
            write(&path, &damaged, (number == FIXTURES.len()).then_some(&checkpoint.log));
            let start = std::time::Instant::now();
            println!("file {number}, case {case}");
            let mut internal = |error: &str| {
                // what a panic becomes
                if error.contains("Internal: ") {
                    panics.push(format!("file {number}, case {case}: {error}"));
                }
            };
            match attach(&path, OPTIONS) {
                Err(error) => {
                    refused += 1;
                    internal(&error);
                }
                Ok((mut connection, _)) => {
                    let found = everything(&mut connection);
                    let errors = errors(&found);
                    if found == expected {
                        same += 1;
                    } else if errors.is_empty() {
                        other += 1;
                    } else {
                        failed += 1;
                    }
                    errors.iter().for_each(|error| internal(error));
                }
            }
            assert!(
                start.elapsed().as_secs() < 20,
                "file {number}, case {case}: {:?}",
                start.elapsed()
            );
            assert!(
                std::fs::read(&path).unwrap() == damaged,
                "file {number}, case {case}: it changed"
            );
        }
    }
    println!("{refused} not attached, {failed} not read, {same} read the same, {other} read otherwise");
    assert!(panics.is_empty(), "{} panics: {panics:#?}", panics.len());
    assert!(refused > 0 && same > 0);
}
