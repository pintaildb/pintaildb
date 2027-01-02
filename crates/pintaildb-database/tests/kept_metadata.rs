//! The metadata of columns that a checkpoint keeps from the last one: all of its places in the file stay taken, and
//! none of it is written over.

use pintaildb_core::storage::block_manager::{INVALID_BLOCK, SingleFileBlockManager};
use pintaildb_core::storage::buffer_manager::BufferManager;
use pintaildb_core::storage::metadata::{load_free_list, metadata_block_size};
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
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

fn run(connection: &mut ClientContext, sql: &str) {
    let shown: String = sql.chars().take(120).collect();
    connection.query(sql).unwrap_or_else(|error| panic!("{shown}: {error}"));
}

/// A connection with the file at `path` attached, of small blocks and row groups, which has more metadata.
fn attach(path: &Path, version: &str) -> ClientContext {
    let mut connection = ClientContext::new(DatabaseInstance::new());
    run(&mut connection, "SET checkpoint_threshold = '1TB'");
    let options = format!("BLOCK_SIZE 16384, ROW_GROUP_SIZE 2048, STORAGE_VERSION '{version}'");
    run(
        &mut connection,
        &format!("ATTACH '{}' AS f ({options})", path.display()),
    );
    run(&mut connection, "USE f");
    connection
}

/// How many rows each table has, and a hash of them.
fn contents(connection: &mut ClientContext) -> Vec<String> {
    let text = |connection: &mut ClientContext, sql: &str| -> Vec<String> {
        let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        (0..result.row_count())
            .map(|row| result.value(0, row).try_to_string().unwrap())
            .collect()
    };
    let names = "SELECT table_name FROM pintaildb_tables() WHERE database_name = 'f' ORDER BY ALL";
    let mut found = Vec::new();
    for table in text(connection, names) {
        let sql = format!("SELECT count(*) || ' ' || coalesce(sum(hash(t)::HUGEINT), 0) FROM {table} t");
        found.push(format!("{table} {}", text(connection, &sql)[0]));
    }
    found
}

/// Updates, appends and deletes with a checkpoint after most: one of those keeps a column whose metadata goes on to a
/// second place, which a column kept from further back names too. That place was given away, and written over later.
#[test]
fn a_kept_column_keeps_all_of_its_metadata() {
    let folder = Folder::new("kept-metadata");
    let path = folder.0.join("f.db");
    let mut before = Vec::new();
    for session in include_str!("checkpoints/kept_metadata.sql").split("-- opened again\n") {
        let mut connection = attach(&path, "v2.0.0");
        assert_eq!(contents(&mut connection), before);
        for statement in session.lines() {
            let changes = statement != "CHECKPOINT;";
            let expected = (!changes).then(|| contents(&mut connection));
            run(&mut connection, statement);
            if let Some(expected) = expected {
                assert_eq!(contents(&mut connection), expected);
            }
        }
        before = contents(&mut connection);
    }
    assert_eq!(contents(&mut attach(&path, "v2.0.0")), before);
}

/// A file that an older version left like that: a place that the metadata of a column takes counts as free. The rows
/// are still there, and stay there.
#[test]
fn metadata_in_a_free_place_is_written_again() {
    for version in ["v1.4.0", "v2.0.0"] {
        let folder = Folder::new(&format!("free-metadata-{version}"));
        let path = folder.0.join("f.db");
        let fields: Vec<String> = (0..120).map(|n| format!("'f{n}': (i * {n} + 7) % 1000")).collect();
        let wide = format!("{{{}}}", fields.join(", "));
        {
            let mut connection = attach(&path, version);
            run(
                &mut connection,
                &format!("CREATE TABLE wide AS SELECT i, {wide} AS s FROM range(2000) r(i)"),
            );
            run(&mut connection, "CREATE TABLE other AS SELECT i FROM range(10) r(i)");
            run(&mut connection, "CHECKPOINT");
        }
        give_away_a_place(&path);
        let mut expected = Vec::new();
        for round in 0..6 {
            let mut connection = attach(&path, version);
            let mut found = contents(&mut connection);
            let wide_rows = found.pop().unwrap();
            assert!(wide_rows.starts_with("wide 2000 "), "{version}, {round}: {wide_rows}");
            if round == 0 {
                expected.push(wide_rows.clone());
            }
            assert_eq!(expected, [wide_rows], "{version}, {round}");
            // takes the free places, and leaves `wide` as it is
            run(
                &mut connection,
                &format!("CREATE OR REPLACE TABLE other AS SELECT i, {wide} AS s FROM range({round}, 3000) r(i)"),
            );
            run(&mut connection, "CHECKPOINT");
        }
    }
}

/// Marks a place in the middle of the longest chain of metadata as free in the list that the header names.
fn give_away_a_place(path: &Path) {
    let blocks = Arc::new(SingleFileBlockManager::open(path, false, None).unwrap());
    let pool = pintaildb_core::storage::buffer_pool::BufferPool::new(1 << 28);
    load_free_list(&BufferManager::new(blocks.clone(), pool)).unwrap();
    let size = metadata_block_size(blocks.block_size());
    let place = |pointer: u64| (pointer & ((1 << 56) - 1), (pointer >> 56) as usize);
    let mut next = BTreeMap::new();
    for (block, free) in blocks.metadata_blocks() {
        let data = blocks.read_block(block).unwrap();
        for at in (0..64).filter(|at| free >> at & 1 == 0) {
            let following = u64::from_le_bytes(data[at * size..][..8].try_into().unwrap());
            next.insert(block | (at as u64) << 56, following);
        }
    }
    let named: BTreeSet<u64> = next.values().copied().collect();
    let chain_from = |first: u64| -> Vec<u64> {
        std::iter::successors(Some(first), |at| {
            next.get(at).copied().filter(|next| *next != INVALID_BLOCK)
        })
        .collect()
    };
    let firsts = next.keys().filter(|first| !named.contains(first));
    let longest = firsts.map(|first| chain_from(*first)).max_by_key(Vec::len).unwrap();
    assert!(longest.len() > 8, "{longest:?}");
    let (block, at) = place(longest[longest.len() / 2]);

    // the list of metadata blocks ends the free list, each with a mask of its free places
    let (list_block, list_at) = place(blocks.header().free_list);
    let mut data = blocks.read_block(list_block).unwrap();
    let list = &mut data[list_at * size + 8..(list_at + 1) * size];
    let number = |list: &[u8], at: usize| u64::from_le_bytes(list[at..][..8].try_into().unwrap());
    let mut from = 8 + 8 * number(list, 0) as usize;
    from += 8 + 12 * number(list, from) as usize;
    let count = number(list, from) as usize;
    let entry = (0..count)
        .map(|n| from + 8 + 16 * n)
        .find(|&entry| number(list, entry) == block);
    let mask = entry.unwrap() + 8;
    let free = number(list, mask);
    assert_eq!(free >> at & 1, 0);
    list[mask..][..8].copy_from_slice(&(free | 1 << at).to_le_bytes());
    blocks.write_block(list_block, &data).unwrap();
}
