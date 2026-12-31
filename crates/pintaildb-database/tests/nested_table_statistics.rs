//! The statistics that a file has of a table are of all its row groups, also of what is in a MAP or a UNION: other programs
//! that read the file leave out rows by them.

use pintaildb_core::storage::block_manager::SingleFileBlockManager;
use pintaildb_core::storage::buffer_manager::BufferManager;
use pintaildb_core::storage::buffer_pool::BufferPool;
use pintaildb_core::storage::checkpoint::{StoredEntry, read_catalog};
use pintaildb_core::storage::statistics::BaseStatistics;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::Path;
use std::sync::Arc;

fn run(connection: &mut ClientContext, sql: &str) {
    connection
        .query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {}", error.message));
}

/// The bounds of the BIGINT at `path` in the statistics the file has of `column` of its only table, and whether there are
/// NULLs beside them.
fn bounds(file: &Path, column: usize, path: &[usize]) -> (i64, i64, bool) {
    let blocks = Arc::new(SingleFileBlockManager::open(file, true, None).unwrap());
    let catalog = read_catalog(&BufferManager::new(blocks, BufferPool::new(1 << 30))).unwrap();
    let table = catalog.entries.iter().find_map(|entry| match entry {
        StoredEntry::Table(table) => Some(table),
        _ => None,
    });
    let mut stats: &BaseStatistics = table.unwrap().column_statistics[column].as_ref().unwrap();
    for child in path {
        stats = &stats.children[*child];
    }
    let value = |bytes: Option<[u8; 16]>| i64::from_le_bytes(bytes.unwrap()[..8].try_into().unwrap());
    (value(stats.min), value(stats.max), stats.has_null)
}

#[test]
fn table_statistics_are_of_all_row_groups() {
    let directory = std::env::temp_dir().join(format!("pintail_nested_statistics_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    for version in ["v1.0.0", "v1.5.0", "latest"] {
        let file = directory.join(format!("{version}.db"));
        let _ = std::fs::remove_file(&file);
        let attach = format!(
            "ATTACH '{}' AS f (STORAGE_VERSION '{version}', ROW_GROUP_SIZE 2048)",
            file.display()
        );
        // a MAP, a UNION, and each in a LIST and a STRUCT; the third row group has the first NULLs
        let columns = "MAP {1::BIGINT: CASE WHEN i = 5000 THEN NULL ELSE i END} AS m, \
                       i::UNION(n BIGINT, s VARCHAR) AS u, [MAP {1::BIGINT: i}] AS lm, \
                       {'m': MAP {i: i}, 'u': i::UNION(n BIGINT, s VARCHAR)} AS st, [i::UNION(n BIGINT, s VARCHAR)] AS lu";
        // the values of the MAPs, the number in the UNIONs
        let paths: [(usize, &[usize]); 6] = [
            (0, &[0, 1]),
            (1, &[1]),
            (2, &[0, 0, 1]),
            (3, &[0, 0, 0]),
            (3, &[1, 1]),
            (4, &[0, 1]),
        ];
        let check = |last: i64, what: &str| {
            for (column, path) in paths {
                let (min, max, has_null) = bounds(&file, column, path);
                assert_eq!((min, max), (0, last), "{version}, {what}: column {column} at {path:?}");
                assert!(column != 0 || has_null, "{version}, {what}: NULLs of the MAP");
            }
        };
        let mut connection = ClientContext::new(DatabaseInstance::new());
        run(&mut connection, &attach);
        run(
            &mut connection,
            &format!("CREATE TABLE f.t AS SELECT {columns} FROM range(6000) r(i)"),
        );
        run(&mut connection, "CHECKPOINT f");
        run(&mut connection, "DETACH f");
        check(5999, "saved");
        // the row groups that are there stay as they are, and their statistics come from the file
        let mut connection = ClientContext::new(DatabaseInstance::new());
        run(&mut connection, &attach);
        run(
            &mut connection,
            &format!("INSERT INTO f.t SELECT {columns} FROM range(6000, 9000) r(i)"),
        );
        run(&mut connection, "CHECKPOINT f");
        run(&mut connection, "DETACH f");
        check(8999, "added to");
    }
    let _ = std::fs::remove_dir_all(&directory);
}
