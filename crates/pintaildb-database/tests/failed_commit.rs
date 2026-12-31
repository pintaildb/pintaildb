//! A commit that fails while its entry in the write-ahead log is made, for want of memory or as a value can't be
//! written, closes the database: nothing of it is saved, and nothing that is confirmed later could be mixed up with it.
//! Up to 0.3.0 the session went on with the change in memory. It was saved by the next commit or checkpoint, and rows
//! that were confirmed after it could be lost, or come back once deleted, if the process ended before a checkpoint.

use pintaildb_core::catalog::OnCreateConflict;
use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn with(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

fn file(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("failed_commit_{name}.db"));
    for suffix in ["", ".wal", ".wal.checkpoint", ".wal.recovery"] {
        let _ = std::fs::remove_file(with(&path, suffix));
    }
    path
}

fn run(connection: &mut ClientContext, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

fn error(connection: &mut ClientContext, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} should fail"),
        Err(error) => error.to_string(),
    }
}

/// All there is in the tables, and the indexes.
fn contents(connection: &mut ClientContext, database: &str) -> String {
    let sql = format!(
        "SELECT (SELECT string_agg(id, ',' ORDER BY id) FROM {database}.a), (SELECT sum(hash(b)) FROM {database}.b), \
         (SELECT sum(hash(n)) FROM {database}.n), (SELECT count(*) FROM pintaildb_indexes() WHERE database_name = \
         '{database}')"
    );
    let result = connection.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let values: Vec<String> = (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect();
    values.join("|")
}

/// What fails, each in a transaction with changes of a table that the log takes before.
const FAILING: [&str; 2] = [
    // the index reads its table from the file as the transaction commits
    "CREATE INDEX x ON d.b(id)",
    // so does an update of a table with a STRUCT
    "UPDATE d.n SET st = {'k': 'x'} WHERE id = 5",
];

/// The database is `d`, the one a connection is made to or attached to it.
fn open(path: &Path, attached: bool) -> Arc<DatabaseInstance> {
    if !attached {
        return DatabaseInstance::open_file(path, false).unwrap();
    }
    let instance = DatabaseInstance::new();
    run(
        &mut ClientContext::new(instance.clone()),
        &format!("ATTACH '{}' AS d", path.display()),
    );
    instance
}

fn connect(path: &Path, attached: bool) -> ClientContext {
    ClientContext::new(open(path, attached))
}

fn make(name: &str) -> PathBuf {
    // the name of the file is that of the database
    let folder = file(name).with_extension("");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("d.db");
    let mut connection = connect(&path, false);
    run(
        &mut connection,
        "CREATE TABLE a AS SELECT i AS id, 'text ' || i AS s FROM range(20) r(i);
         CREATE TABLE b AS SELECT i AS id, md5(i::VARCHAR) AS s FROM range(20000) r(i);
         CREATE TABLE n AS SELECT i AS id, {'k': md5(i::VARCHAR)} AS st FROM range(20000) r(i)",
    );
    drop(connection);
    path
}

/// A copy of the files as they are, which is what a killed process leaves.
fn killed(path: &Path) -> PathBuf {
    let folder = path.parent().unwrap().join("killed");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let copy = folder.join("d.db");
    std::fs::copy(path, &copy).unwrap();
    if with(path, ".wal").exists() {
        std::fs::copy(with(path, ".wal"), with(&copy, ".wal")).unwrap();
    }
    copy
}

#[test]
fn a_commit_without_memory_leaves_nothing_behind() {
    for (at, failing) in FAILING.iter().enumerate() {
        for attached in [false, true] {
            let context = format!("{failing}, attached: {attached}");
            let path = make(&format!("memory_{at}_{attached}"));
            let instance = open(&path, attached);
            let mut connection = ClientContext::new(instance.clone());
            let mut other = ClientContext::new(instance.clone());
            run(
                &mut connection,
                "SET checkpoint_threshold = '1TB'; CREATE TEMP TABLE here AS SELECT 1 AS i",
            );
            // confirmed, and only in the log
            run(
                &mut connection,
                "INSERT INTO d.a VALUES (100, 'before'); DELETE FROM d.a WHERE id = 1",
            );
            let confirmed = contents(&mut connection, "d");
            run(&mut other, "BEGIN");
            run(&mut other, "SELECT count(*) FROM d.a");
            run(&mut connection, "BEGIN");
            run(&mut connection, "DELETE FROM d.a WHERE id < 10");
            run(&mut connection, "INSERT INTO d.a VALUES (-1, 'not confirmed')");
            run(&mut connection, failing);
            run(&mut connection, "SET memory_limit = '1KB'");
            let message = error(&mut connection, "COMMIT");
            // (which the database a connection was made to refuses as well)
            let _ = connection.query("SET memory_limit = '4GB'");
            assert!(message.contains("Out of Memory Error"), "{context}: {message}");
            assert!(message.contains("This change is not confirmed"), "{context}: {message}");
            assert!(!message.contains("disk is full"), "{context}: {message}");
            // nothing after it is confirmed, nor is anything of it seen, by any connection
            let mut third = ClientContext::new(instance.clone());
            for connection in [&mut connection, &mut other, &mut third] {
                for sql in [
                    "FROM d.a",
                    "INSERT INTO d.a VALUES (-5, 'five')",
                    "DELETE FROM d.a WHERE id = 100",
                    "CHECKPOINT d",
                ] {
                    let message = error(connection, sql);
                    assert!(message.contains("invalidated"), "{context}: {sql}: {message}");
                }
                let _ = connection.query("ROLLBACK");
            }
            let files = || {
                (
                    std::fs::read(&path).unwrap(),
                    std::fs::read(with(&path, ".wal")).unwrap(),
                )
            };
            let before = files();
            let after_kill = killed(&path);
            assert_eq!(
                contents(&mut connect(&after_kill, false), "d"),
                confirmed,
                "{context}, killed"
            );
            if attached {
                // the others go on, and it does once it is attached again
                run(&mut connection, "INSERT INTO here VALUES (2)");
                run(&mut connection, "DETACH d");
                assert!(files() == before, "{context}: DETACH wrote something");
                run(&mut connection, &format!("ATTACH '{}' AS d", path.display()));
                assert_eq!(contents(&mut connection, "d"), confirmed, "{context}, attached again");
            }
            drop((connection, other, third, instance));
            if !attached {
                assert!(files() == before, "{context}: closing wrote something");
            }
            let mut connection = connect(&path, attached);
            assert_eq!(contents(&mut connection, "d"), confirmed, "{context}, opened again");
            // and goes on as ever
            run(
                &mut connection,
                "INSERT INTO d.a VALUES (-5, 'five'), (-6, 'six'); DELETE FROM d.a WHERE id = -5",
            );
            run(&mut connection, failing);
            let confirmed = contents(&mut connection, "d");
            assert!(confirmed.starts_with("-6,0,2,"), "{context}: {confirmed}");
            let after_kill = killed(&path);
            assert_eq!(
                contents(&mut connect(&after_kill, false), "d"),
                confirmed,
                "{context}, killed later"
            );
        }
    }
}

/// An entry that can't be stored is found before anything counts as logged. It fails the commits, and the database stays
/// open, so that it can be dropped; then what was changed meanwhile is saved. No statement makes such an entry, so the
/// test puts it into the catalog itself.
#[test]
fn an_entry_that_cannot_be_stored_leaves_the_database_open() {
    use pintaildb_parser::ast::Statement;
    for attached in [false, true] {
        let context = format!("attached: {attached}");
        let path = make(&format!("stored_{attached}"));
        let instance = open(&path, attached);
        let mut connection = ClientContext::new(instance.clone());
        let mut other = ClientContext::new(instance.clone());
        run(&mut connection, "USE d; SET checkpoint_threshold = '1TB'");
        run(&mut connection, "INSERT INTO d.a VALUES (100, 'before')");
        let statements = pintaildb_parser::parse_ast("FROM (DESCRIBE a)").unwrap();
        let [Statement::Select(query)] = statements.as_slice() else {
            panic!("one SELECT")
        };
        let catalog = instance.catalog_named("d").unwrap();
        let schema = catalog.schema_for(Some("main")).unwrap();
        schema
            .create_view(
                "bad",
                query.clone(),
                Vec::new(),
                OnCreateConflict::Error,
                Vec::new(),
                false,
            )
            .unwrap();
        for (client, sql) in [
            (&mut connection, "INSERT INTO d.a VALUES (101, 'refused')"),
            (&mut other, "DELETE FROM d.a WHERE id = 3"),
        ] {
            let message = error(client, sql);
            assert!(message.contains("SHOW and DESCRIBE"), "{context}: {message}");
            assert!(!message.contains("not confirmed"), "{context}: {message}");
        }
        run(&mut connection, "DROP VIEW d.bad");
        run(
            &mut other,
            "INSERT INTO d.a VALUES (-5, 'five'), (-6, 'six'); DELETE FROM d.a WHERE id = -5",
        );
        let confirmed = contents(&mut other, "d");
        assert!(confirmed.starts_with("-6,0,1,"), "{context}: {confirmed}");
        let after_kill = killed(&path);
        assert_eq!(
            contents(&mut connect(&after_kill, false), "d"),
            confirmed,
            "{context}, killed"
        );
        drop((schema, catalog, connection, other, instance));
        assert_eq!(
            contents(&mut connect(&path, attached), "d"),
            confirmed,
            "{context}, opened again"
        );
    }
}
