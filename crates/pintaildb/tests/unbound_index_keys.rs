//! Indexes whose key names a macro that the file they are in does not have: a macro of another database, or a temporary
//! one. The file opens all the same and takes writes; only the table of the index waits until the macro is there.

use pintaildb::{Connection, Database};
use pintaildb_core::storage::block_manager::SingleFileBlockManager;
use pintaildb_core::storage::buffer_manager::BufferManager;
use pintaildb_core::storage::buffer_pool::BufferPool;
use pintaildb_core::storage::checkpoint::{StoredEntry, read_catalog};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("pintaildb_unbound_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).expect_err(sql).to_string();
    assert!(error.contains(message), "{sql}: {error}");
}

fn open(path: &Path) -> (Database, Connection) {
    let db = Database::open(path, false).unwrap();
    let connection = db.connect().unwrap();
    (db, connection)
}

#[test]
fn a_table_is_written_once_the_macro_of_its_index_is_there() {
    let folder = folder("attach");
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let attach = format!("ATTACH '{}' AS w", folder.join("a.db").display());
    run(&mut c, &attach);
    run(&mut c, "CREATE MACRO m(x) AS x + 1");
    run(&mut c, "CREATE TABLE w.t(v BIGINT)");
    run(&mut c, "CREATE UNIQUE INDEX i ON w.t(m(v))");
    run(&mut c, "INSERT INTO w.t VALUES (1), (2)");
    run(&mut c, "DETACH w");
    // with the macro nothing is missing
    run(&mut c, &attach);
    run(&mut c, "INSERT INTO w.t VALUES (3)");
    fails(&mut c, "INSERT INTO w.t VALUES (3)", "Duplicate key");
    run(&mut c, "DETACH w");
    run(&mut c, "DROP MACRO m");
    run(&mut c, &attach);
    for sql in [
        "INSERT INTO w.t VALUES (4)",
        "INSERT INTO w.t VALUES (4)",
        "DELETE FROM w.t WHERE v = 1",
        "UPDATE w.t SET v = 9",
        "ALTER TABLE w.t ADD COLUMN x INTEGER",
    ] {
        fails(&mut c, sql, "Scalar Function with name m does not exist");
    }
    // the rest of the database is not touched by it, and is saved
    run(&mut c, "CREATE TABLE w.other AS SELECT 42 AS a");
    run(&mut c, "CHECKPOINT w");
    run(&mut c, "INSERT INTO w.other VALUES (43)");
    run(&mut c, "CHECKPOINT w");
    // a key that fails for a row is no key
    run(&mut c, "CREATE MACRO m(x) AS CAST('boom' || x AS BIGINT)");
    fails(&mut c, "INSERT INTO w.t VALUES (4)", "boom");
    run(&mut c, "CREATE OR REPLACE MACRO m(x) AS x + 1");
    fails(&mut c, "INSERT INTO w.t VALUES (3)", "Duplicate key");
    run(&mut c, "INSERT INTO w.t VALUES (4)");
    run(&mut c, "CHECKPOINT w");
    assert_eq!(one(&mut c, "SELECT count(*) FROM w.t WHERE m(v) = 5"), "1");
    run(&mut c, "DETACH w");
    run(&mut c, &attach);
    assert_eq!(one(&mut c, "SELECT list(v ORDER BY v) FROM w.t"), "[1, 2, 3, 4]");
    assert_eq!(one(&mut c, "SELECT list(a ORDER BY a) FROM w.other"), "[42, 43]");
    drop(c);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_log_with_rows_of_such_a_table_goes_on() {
    let folder = folder("log");
    let path = folder.join("a.db");
    let wal = folder.join("a.db.wal");
    {
        let (_db, mut c) = open(&path);
        run(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut c, "CREATE TEMP MACRO norm(s) AS lower(s)");
        run(&mut c, "CREATE TABLE t(k VARCHAR)");
        run(&mut c, "CREATE INDEX i ON t(norm(k))");
        run(&mut c, "INSERT INTO t VALUES ('a'), ('b')");
        run(&mut c, "CHECKPOINT");
        run(&mut c, "INSERT INTO t VALUES ('c')");
        run(&mut c, "DELETE FROM t WHERE k = 'a'");
    }
    {
        let (_db, mut c) = open(&path);
        fails(&mut c, "INSERT INTO t VALUES ('z')", "norm");
        run(&mut c, "SET checkpoint_threshold = '0B'");
        run(&mut c, "CREATE TABLE other AS SELECT 1 AS i");
        // the index would lack rows
        fails(&mut c, "CHECKPOINT", "Cannot CHECKPOINT");
        assert!(wal.exists());
        assert_eq!(one(&mut c, "SELECT list(k ORDER BY k) FROM t"), "[b, c]");
    }
    {
        let (_db, mut c) = open(&path);
        assert_eq!(one(&mut c, "SELECT count(*) FROM other"), "1");
        run(&mut c, "CREATE TEMP MACRO norm(s) AS lower(s)");
        run(&mut c, "INSERT INTO t VALUES ('d')");
        run(&mut c, "CHECKPOINT");
        assert!(!wal.exists());
        assert_eq!(
            one(&mut c, "SELECT list(k ORDER BY k) FROM t WHERE norm(k) >= 'b'"),
            "[b, c, d]"
        );
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn an_index_made_after_the_rows_of_a_log_does_not_hold_up_a_checkpoint() {
    let folder = folder("later");
    let path = folder.join("a.db");
    {
        let (_db, mut c) = open(&path);
        run(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        run(&mut c, "CREATE TABLE t(k INTEGER)");
        run(&mut c, "INSERT INTO t VALUES (1), (2)");
        run(&mut c, "CREATE TEMP MACRO same(v) AS v");
        run(&mut c, "CREATE INDEX i ON t((same(k)))");
    }
    let (_db, mut c) = open(&path);
    run(&mut c, "CHECKPOINT");
    assert!(!folder.join("a.db.wal").exists());
    fails(&mut c, "DELETE FROM t", "same");
    run(&mut c, "CREATE TEMP MACRO same(v) AS v");
    run(&mut c, "DELETE FROM t");
    assert_eq!(one(&mut c, "SELECT count(*) FROM t"), "0");
    drop(c);
    std::fs::remove_dir_all(folder).unwrap();
}

/// What the file has of the index of `t`: its root and the bytes of its nodes, with all keys and row ids.
fn stored_tree(path: &Path) -> (u64, Vec<Vec<u8>>) {
    let blocks = Arc::new(SingleFileBlockManager::open(path, true, None).unwrap());
    let buffer = BufferManager::new(blocks.clone(), BufferPool::new(1 << 30));
    let entries = read_catalog(&buffer).unwrap().entries;
    let table = entries.into_iter().find_map(|entry| match entry {
        StoredEntry::Table(table) if table.name == "t" => Some(table),
        _ => None,
    });
    let [index] = table.unwrap().indexes.try_into().unwrap();
    let mut nodes = Vec::new();
    for allocator in &index.allocator_infos {
        for (pointer, size) in allocator.block_pointers.iter().zip(&allocator.allocation_sizes) {
            let block = blocks.read_block(pointer.block_id as u64).unwrap();
            nodes.push(block[pointer.offset as usize..][..*size as usize].to_vec());
        }
    }
    (index.root, nodes)
}

/// A connection with the file at `path` as `w`, and without the macro of its index.
fn attached(path: &Path) -> Connection {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    run(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
    run(&mut c, "SET checkpoint_threshold = '1TB'");
    let options = "BLOCK_SIZE 16384, ROW_GROUP_SIZE 2048";
    run(&mut c, &format!("ATTACH '{}' AS w ({options})", path.display()));
    c
}

fn log_of(path: &Path) -> PathBuf {
    path.with_extension("db.wal")
}

/// A file with a table `t` and an index that needs the macro `m`, whose tree is in the file or in its log.
fn file_with_index(path: &Path, unique: bool, in_log: bool) {
    let mut c = attached(path);
    run(&mut c, "CREATE MACRO m(x) AS x + 1");
    run(
        &mut c,
        "CREATE TABLE w.t AS SELECT i * 7919 % 100003 AS v FROM range(6000) r(i)",
    );
    run(&mut c, "DELETE FROM w.t WHERE v % 10 = 3");
    if in_log {
        run(&mut c, "CHECKPOINT w");
    }
    let unique = if unique { "UNIQUE " } else { "" };
    run(&mut c, &format!("CREATE {unique}INDEX i ON w.t(m(v))"));
    if !in_log {
        run(&mut c, "CHECKPOINT w");
    }
    drop(c);
    assert_eq!(log_of(path).exists(), in_log);
}

/// Writes enough to take all blocks that are free.
fn fill(c: &mut Connection, name: &str) {
    let rows = "SELECT i, md5(i::VARCHAR) AS s FROM range(20000) r(i)";
    run(c, &format!("CREATE OR REPLACE TABLE w.{name} AS {rows}"));
}

#[test]
fn a_tree_outlives_checkpoints_that_fail() {
    let folder = folder("failed_checkpoints");
    let start = folder.join("start.db");
    let path = folder.join("a.db");
    let copy = || {
        std::fs::copy(&start, &path).unwrap();
        let _ = std::fs::remove_file(log_of(&path));
        if log_of(&start).exists() {
            std::fs::copy(log_of(&start), log_of(&path)).unwrap();
        }
    };
    for (unique, in_log) in [(false, false), (true, false), (false, true), (true, true)] {
        for file in [start.clone(), log_of(&start)] {
            let _ = std::fs::remove_file(file);
        }
        file_with_index(&start, unique, in_log);
        // what a checkpoint makes of it that nothing goes wrong with
        copy();
        let mut c = attached(&path);
        run(&mut c, "CREATE TABLE w.other(i INTEGER)");
        run(&mut c, "CHECKPOINT w");
        drop(c);
        let tree = stored_tree(&path);
        assert!(tree.1.iter().map(Vec::len).sum::<usize>() > 16384);
        if !in_log {
            assert!(stored_tree(&start) == tree);
        }
        for aborts in [
            &["before_header_non_fatal"][..],
            &["before_header_non_fatal", "before_header_non_fatal"],
            &["after_free_list_write"],
            &["before_header"],
            &["before_header_non_fatal", "before_header"],
            &["before_truncate"],
            &["before_wal_finish"],
        ] {
            let when = format!("unique: {unique}, in the log: {in_log}, {aborts:?}");
            copy();
            let mut c = attached(&path);
            for (n, abort) in aborts.iter().enumerate() {
                run(&mut c, &format!("CREATE TABLE w.small{n}(i INTEGER)"));
                run(&mut c, &format!("SET debug_checkpoint_abort = '{abort}'"));
                fails(&mut c, "CHECKPOINT w", "Checkpoint aborted");
                // whatever stopped it, the database has to be attached again
                fails(&mut c, "CREATE TABLE w.after(i INTEGER)", "has been invalidated");
                drop(c);
                c = attached(&path);
                fill(&mut c, &format!("filler{n}"));
            }
            run(&mut c, "SET debug_checkpoint_abort = 'none'");
            run(&mut c, "CHECKPOINT w");
            fill(&mut c, "last");
            run(&mut c, "CHECKPOINT w");
            drop(c);
            assert!(stored_tree(&path) == tree, "{when}");
            let mut c = attached(&path);
            run(&mut c, "CREATE MACRO m(x) AS x + 1");
            run(&mut c, "INSERT INTO w.t VALUES (-5)");
            assert_eq!(one(&mut c, "SELECT count(*) FROM w.t WHERE m(v) = -4"), "1", "{when}");
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_file_does_not_grow_by_the_trees_that_checkpoints_copy() {
    let folder = folder("growth");
    let path = folder.join("a.db");
    file_with_index(&path, true, false);
    let tree = stored_tree(&path);
    let mut c = attached(&path);
    let mut sizes = Vec::new();
    for round in 0..24 {
        fill(&mut c, "filler");
        if round % 3 == 1 {
            run(&mut c, "SET debug_checkpoint_abort = 'before_header_non_fatal'");
            fails(&mut c, "CHECKPOINT w", "Checkpoint aborted");
            drop(c);
            c = attached(&path);
        }
        run(&mut c, "CHECKPOINT w");
        sizes.push(std::fs::metadata(&path).unwrap().len());
    }
    drop(c);
    let most = |sizes: &[u64]| *sizes.iter().max().unwrap();
    assert!(most(&sizes[18..]) <= most(&sizes[..6]), "{sizes:?}");
    assert!(stored_tree(&path) == tree);
    std::fs::remove_dir_all(folder).unwrap();
}
