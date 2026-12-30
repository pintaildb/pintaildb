//! The types that a file lists with a table are where it says: the C++ baseline opens no file with one that isn't.

use pintaildb_core::storage::block_manager::SingleFileBlockManager;
use pintaildb_core::storage::buffer_manager::BufferManager;
use pintaildb_core::storage::buffer_pool::BufferPool;
use pintaildb_core::storage::checkpoint::{StoredEntry, read_catalog};
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

fn run(connection: &mut ClientContext, sql: &str) {
    connection
        .query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {}", error.message));
}

/// The types that the file at `path` lists with each table, which all have to be in the schema that it gives them. A `?`
/// is behind those of which it says that the table may use them.
fn listed(path: &Path) -> BTreeMap<String, Vec<String>> {
    let blocks = Arc::new(SingleFileBlockManager::open(path, true, None).unwrap());
    let entries = read_catalog(&BufferManager::new(blocks, BufferPool::new(1 << 30)))
        .unwrap()
        .entries;
    let mut types = Vec::new();
    for entry in &entries {
        if let StoredEntry::Type { schema, name, .. } = entry {
            types.push((schema.to_lowercase(), name.to_lowercase()));
        }
    }
    let mut found = BTreeMap::new();
    for entry in &entries {
        let StoredEntry::Table(table) = entry else { continue };
        let mut names = Vec::new();
        for (name, path) in &table.type_dependencies {
            // without a path it is the schema of the table
            let schema = path.last().unwrap_or(&table.schema).to_lowercase();
            assert!(
                types.contains(&(schema.clone(), name.clone())),
                "no type {schema}.{name}"
            );
            names.push(name.clone());
        }
        names.extend(table.unclear_types.iter().map(|name| format!("{name}?")));
        names.sort();
        found.insert(format!("{}.{}", table.schema, table.name), names);
    }
    found
}

#[test]
fn a_file_lists_no_type_that_is_not_there() {
    let directory = std::env::temp_dir().join(format!("pintaildb_stored_type_names_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    for version in ["v1.0.0", "v1.5.0", "latest"] {
        let file = directory.join(format!("{version}.db"));
        let _ = std::fs::remove_file(&file);
        let attach = |connection: &mut ClientContext| {
            let options = format!("(STORAGE_VERSION '{version}')");
            run(connection, &format!("ATTACH '{}' AS f {options}", file.display()));
            run(connection, "USE f");
        };
        let mut connection = ClientContext::new(DatabaseInstance::new());
        attach(&mut connection);
        for sql in [
            "CREATE SCHEMA s",
            "CREATE TYPE a AS ENUM ('x')",
            "CREATE TYPE b AS STRUCT(m a)",
            "CREATE TYPE name AS VARCHAR",
            "CREATE TYPE mood AS ENUM ('y')",
            "CREATE TABLE s.other (i a, j b, k name, l mood)",
            "CREATE TYPE s.mood AS ENUM ('y')",
            "CREATE TYPE s.own AS VARCHAR",
            "CREATE TABLE s.t (i s.own, j a, k s.mood)",
            "CREATE TABLE t (i b, j s.own, k name)",
            "CREATE TABLE gone (i a)",
            "CREATE TABLE s.gone (i s.own)",
        ] {
            run(&mut connection, sql);
        }
        for step in [
            "SELECT 1",
            "CREATE TABLE unrelated (i INTEGER)",
            "ALTER TABLE s.other ADD COLUMN n INTEGER",
            "ALTER TABLE s.t RENAME COLUMN j TO n",
            "INSERT INTO s.other (n) VALUES (1)",
        ] {
            for sql in [step, "CHECKPOINT f", "USE memory", "DETACH f"] {
                run(&mut connection, sql);
            }
            let types = listed(&file);
            assert_eq!(types["s.other"], ["a", "b", "mood", "name"], "{version}, {step}");
            // before v2.0.0 a file has only the name of the table's schema for it, as it has for `main.mood` in older files
            let mood = if version == "latest" || step == "SELECT 1" {
                "mood"
            } else {
                "mood?"
            };
            assert_eq!(types["s.t"], ["a", mood, "own"], "{version}, {step}");
            assert_eq!(types["main.t"], ["b", "name", "own"], "{version}, {step}");
            attach(&mut connection);
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}
