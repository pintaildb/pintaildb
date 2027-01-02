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

/// Files that an older version left like that: a place that the metadata of a column takes counts as free, or the whole
/// block it is in. The rows are still there, and stay there, whatever is written next.
#[test]
fn metadata_in_a_free_place_is_written_again() {
    for version in ["v1.4.0", "v2.0.0"] {
        for whole_block in [false, true] {
            // those of a row group and more are written ahead of the commit, others by the checkpoint
            for rows in [1000, 6000] {
                written_again(version, whole_block, rows);
            }
        }
    }
}

fn written_again(version: &str, whole_block: bool, rows: usize) {
    let case = format!("{version}-{whole_block}-{rows}");
    let folder = Folder::new(&format!("free-metadata-{case}"));
    let path = folder.0.join("f.db");
    let struct_of = |fields: usize| -> String {
        let fields: Vec<String> = (0..fields)
            .map(|n| format!("'f{n}': (i * {} + 7) % 1000", n + 1))
            .collect();
        format!("{{{}}}", fields.join(", "))
    };
    let other = struct_of(40);
    {
        let mut connection = attach(&path, version);
        run(
            &mut connection,
            &format!("CREATE TABLE a_other AS SELECT i, {other} AS s FROM range(10) r(i)"),
        );
        let wide = struct_of(700);
        run(
            &mut connection,
            &format!("CREATE TABLE wide AS SELECT i, {wide} AS s FROM range(2000) r(i)"),
        );
        run(&mut connection, "CHECKPOINT");
    }
    let wide = |path: &Path| contents(&mut attach(path, version)).pop().unwrap();
    let expected = wide(&path);
    assert!(expected.starts_with("wide 2000 "), "{case}: {expected}");
    give_away(&path, whole_block);
    for round in 0..2 {
        // takes the free places, and leaves `wide` as it is, which nothing has read yet
        let mut connection = attach(&path, version);
        let more = format!("INSERT INTO a_other SELECT i, {other} AS s FROM range({round}, {round} + {rows}) r(i)");
        run(&mut connection, &more);
        run(&mut connection, "CHECKPOINT");
        drop(connection);
        assert_eq!(wide(&path), expected, "{case}, {round}");
    }
}

/// The metadata of a file, by its places: where each goes on to.
struct Places {
    blocks: Arc<SingleFileBlockManager>,
    size: usize,
}

impl Places {
    fn of(pointer: u64) -> (u64, usize) {
        (pointer & ((1 << 56) - 1), (pointer >> 56) as usize)
    }

    fn chain(&self, first: u64) -> Vec<u64> {
        let next = |at: &u64| {
            let (block, at) = Self::of(*at);
            let data = self.blocks.read_block(block).unwrap();
            let next = u64::from_le_bytes(data[at * self.size..][..8].try_into().unwrap());
            (next != INVALID_BLOCK).then_some(next)
        };
        std::iter::successors(Some(first), next).collect()
    }

    fn read(&self, chain: &[u64]) -> Vec<u8> {
        let payload = |at: &u64| {
            let (block, at) = Self::of(*at);
            self.blocks.read_block(block).unwrap()[at * self.size + 8..(at + 1) * self.size].to_vec()
        };
        chain.iter().flat_map(payload).collect()
    }

    fn write(&self, chain: &[u64], bytes: &[u8]) {
        for (at, part) in chain.iter().zip(bytes.chunks(self.size - 8)) {
            let (block, at) = Self::of(*at);
            let mut data = self.blocks.read_block(block).unwrap();
            data[at * self.size + 8..][..part.len()].copy_from_slice(part);
            self.blocks.write_block(block, &data).unwrap();
        }
    }
}

/// Marks a place in the middle of the longest chain of metadata as free in the list that the header names, or a block
/// that is all in the middle of that chain.
fn give_away(path: &Path, whole_block: bool) {
    let blocks = Arc::new(SingleFileBlockManager::open(path, false, None).unwrap());
    let pool = pintaildb_core::storage::buffer_pool::BufferPool::new(1 << 28);
    load_free_list(&BufferManager::new(blocks.clone(), pool)).unwrap();
    let size = metadata_block_size(blocks.block_size());
    let places = Places {
        blocks: blocks.clone(),
        size,
    };
    let mut next = BTreeMap::new();
    for (block, free) in blocks.metadata_blocks() {
        let data = blocks.read_block(block).unwrap();
        for at in (0..64).filter(|at| free >> at & 1 == 0) {
            let following = u64::from_le_bytes(data[at * size..][..8].try_into().unwrap());
            next.insert(block | (at as u64) << 56, following);
        }
    }
    let named: BTreeSet<u64> = next.values().copied().collect();
    let firsts = next.keys().filter(|first| !named.contains(first));
    let longest = firsts.map(|first| places.chain(*first)).max_by_key(Vec::len).unwrap();
    let inner = &longest[longest.len() / 4..longest.len() * 3 / 4];
    let given = match whole_block {
        false => inner[inner.len() / 2],
        true => {
            let all_in = |block: u64| inner.iter().filter(|at| Places::of(**at).0 == block).count() == 64;
            *inner
                .iter()
                .find(|at| all_in(Places::of(**at).0))
                .expect("a block of this chain only")
        }
    };
    let (block, at) = Places::of(given);

    // the free blocks, those that several segments share, and the metadata blocks, each with a mask of its free places
    let chain = places.chain(blocks.header().free_list);
    let list = places.read(&chain);
    let number = |at: usize| u64::from_le_bytes(list[at..][..8].try_into().unwrap());
    let mut free: BTreeSet<u64> = (0..number(0) as usize).map(|n| number(8 + 8 * n)).collect();
    let shared_from = 8 + 8 * free.len();
    let metadata_from = shared_from + 8 + 12 * number(shared_from) as usize;
    let entries = (0..number(metadata_from) as usize).map(|n| metadata_from + 8 + 16 * n);
    let mut metadata: BTreeMap<u64, u64> = entries.map(|entry| (number(entry), number(entry + 8))).collect();
    if whole_block {
        assert_eq!(metadata.remove(&block), Some(0));
        free.insert(block);
    } else {
        *metadata.get_mut(&block).unwrap() |= 1 << at;
    }
    let mut bytes = (free.len() as u64).to_le_bytes().to_vec();
    free.iter().for_each(|block| bytes.extend(block.to_le_bytes()));
    bytes.extend(&list[shared_from..metadata_from]);
    bytes.extend((metadata.len() as u64).to_le_bytes());
    for (block, free) in &metadata {
        bytes.extend(block.to_le_bytes());
        bytes.extend(free.to_le_bytes());
    }
    assert!(bytes.len() <= list.len());
    places.write(&chain, &bytes);
}
