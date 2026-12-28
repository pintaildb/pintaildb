//! The key of an index is the same in every session and at any time, or a DELETE would not find it again.

use pintaildb::Database;
use std::io::Read;
use std::path::Path;

#[test]
fn a_key_that_depends_on_the_session_is_refused() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.query("LOAD icu").unwrap();
    connection
        .query("CREATE TABLE t (id INTEGER, q VARCHAR, ts TIMESTAMPTZ, l TIMESTAMPTZ[], s STRUCT(a TIMESTAMPTZ), n TIMESTAMP)")
        .unwrap();
    for key in [
        "age(n)::VARCHAR",
        "to_json(ts)",
        "to_json(l)",
        "json_array(id, s)",
        "json_object('k', ts)",
        "l::JSON",
        "json_serialize_sql(q)",
        "length(json_serialize_sql(q)::VARCHAR) + id",
    ] {
        let error = connection
            .query(&format!("CREATE INDEX i ON t (({key}))"))
            .expect_err(key);
        assert!(error.to_string().contains("Index keys cannot"), "{key}: {error}");
    }
    for (number, key) in [
        "age(n, TIMESTAMP '2026-01-01')::VARCHAR",
        "to_json(n)",
        "json_array(id, q)",
    ]
    .iter()
    .enumerate()
    {
        let sql = format!("CREATE INDEX kept{number} ON t (({key}))");
        connection.query(&sql).unwrap_or_else(|e| panic!("{key}: {e}"));
    }
}

fn unpack(files: &[&str], folder: &Path) {
    for file in files {
        let packed = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/session_keys/{file}.gz"));
        let mut bytes = Vec::new();
        let packed = std::fs::File::open(packed).unwrap();
        flate2::read::GzDecoder::new(packed).read_to_end(&mut bytes).unwrap();
        std::fs::write(folder.join(file), bytes).unwrap();
    }
}

/// The files in `fixtures/session_keys` have indexes on `age(n)`, `to_json(l)` and `json_serialize_sql(q)`, which older
/// versions made: one after a checkpoint, and one in its log.
#[test]
fn files_that_have_such_indexes_are_still_written() {
    for (name, files) in [
        ("checkpointed", &["checkpointed.db"][..]),
        ("logged", &["logged.db", "logged.db.wal"]),
    ] {
        for icu in [false, true] {
            let folder =
                std::env::temp_dir().join(format!("pintaildb_session_keys_{name}_{icu}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).unwrap();
            unpack(files, &folder);
            let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
            let mut run = |sql: &str| {
                let result = connection
                    .query(sql)
                    .unwrap_or_else(|e| panic!("{name}, {icu}: {sql}: {e}"));
                if result.row_count() == 0 {
                    return String::new();
                }
                result.try_value(0, 0).unwrap().try_to_string().unwrap()
            };
            if icu {
                run("LOAD icu");
                run("SET TimeZone = 'Asia/Kolkata'");
            }
            let attach = format!("ATTACH '{}' AS a", folder.join(files[0]).display());
            run(&attach);
            for (id, end) in [(6, "CHECKPOINT a"), (7, "SELECT 1")] {
                run(&format!(
                    "INSERT INTO a.t VALUES ({id}, '2026-03-0{id}', ['2026-03-0{id} 00:00:00+00'], 'SELECT {id}')"
                ));
                run(&format!("DELETE FROM a.t WHERE id = {}", id - 5));
                run(&format!(
                    "UPDATE a.t SET l = ['2027-03-0{id} 00:00:00+00'] WHERE id = {}",
                    id - 3
                ));
                run(end);
                run("DETACH a");
                run(&attach);
            }
            assert_eq!(
                run("SELECT count(*) || ' ' || sum(id) FROM a.t"),
                "6 25",
                "{name}, {icu}"
            );
            let indexes = "SELECT count(*) FROM pintaildb_indexes() WHERE database_name = 'a'";
            assert_eq!(run(indexes), "3", "{name}, {icu}");
            drop(connection);
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }
}

/// A copy makes the indexes anew, which is refused; the error says which index has to go.
#[test]
fn a_copy_names_the_index_to_drop() {
    let folder = std::env::temp_dir().join(format!("pintaildb_session_keys_copy_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    unpack(&["checkpointed.db"], &folder);
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let mut run = |sql: &str| connection.query(sql).map(|_| ()).map_err(|e| e.to_string());
    run("LOAD icu").unwrap();
    run(&format!("ATTACH '{}' AS a", folder.join("checkpointed.db").display())).unwrap();
    let export = format!("EXPORT DATABASE a TO '{}'", folder.join("out").display());
    let import = format!("IMPORT DATABASE '{}'", folder.join("out").display());
    let mut left = vec!["by_age", "by_json", "by_sql"];
    let mut number = 0;
    loop {
        // each into a database of its own
        number += 1;
        run(&format!("ATTACH ':memory:' AS copied{number}")).unwrap();
        run(&format!("ATTACH ':memory:' AS imported{number}")).unwrap();
        run(&export).unwrap();
        let copy = run(&format!("COPY FROM DATABASE a TO copied{number}"));
        run(&format!("USE imported{number}")).unwrap();
        let imported = run(&import);
        run("USE memory").unwrap();
        if left.is_empty() {
            copy.unwrap();
            imported.unwrap();
            run(&format!("FROM copied{number}.t")).unwrap();
            run(&format!("FROM imported{number}.t")).unwrap();
            break;
        }
        let error = copy.unwrap_err();
        let named = left
            .iter()
            .position(|name| error.contains(&format!("Index \"{name}\" can't be copied")));
        let named = named.unwrap_or_else(|| panic!("{error}"));
        for error in [error, imported.unwrap_err()] {
            assert!(error.contains(&format!("\"{}\"", left[named])), "{error}");
            assert!(error.contains("Drop it in the old database first"), "{error}");
        }
        run(&format!("DROP INDEX a.{}", left.remove(named))).unwrap();
    }
    drop(connection);
    std::fs::remove_dir_all(&folder).unwrap();
}
