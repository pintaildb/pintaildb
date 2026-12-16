//! `Database::open_shared`: one database per file in a process (`DBInstanceCache`).

use pintaildb::{Database, ErrorKind, Value};
use std::path::PathBuf;

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pintail-open-shared-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn count(database: &Database) -> Value {
    let mut connection = database.connect().unwrap();
    let result = connection.query("SELECT count(*) FROM t").unwrap();
    result.value(0, 0)
}

#[test]
fn same_file_same_database() {
    let dir = folder("same");
    let path = dir.join("db.pintail");
    let a = Database::open_shared(&path, false).unwrap();
    a.connect().unwrap().query("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    // spelled another way, it is still the same file
    let b = Database::open_shared(dir.join(".").join("db.pintail"), false).unwrap();
    assert!(a.same_database(&b));
    b.connect().unwrap().query("INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(count(&a), Value::bigint(2));
    // another file is another database
    let c = Database::open_shared(dir.join("other.pintail"), false).unwrap();
    assert!(!a.same_database(&c));
    drop((a, b, c));
    // once all are gone the file opens anew, with both commits in it
    let d = Database::open_shared(&path, false).unwrap();
    assert_eq!(count(&d), Value::bigint(2));
    drop(d);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn other_read_only_is_refused_while_open() {
    let dir = folder("read-only");
    let path = dir.join("db.pintail");
    let a = Database::open_shared(&path, false).unwrap();
    a.connect().unwrap().query("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    let error = Database::open_shared(&path, true).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Connection);
    assert!(error.to_string().contains("different configuration"), "{error}");
    drop(a);
    let b = Database::open_shared(&path, true).unwrap();
    let c = Database::open_shared(&path, true).unwrap();
    assert!(b.is_read_only() && b.same_database(&c));
    assert_eq!(count(&c), Value::bigint(1));
    drop((b, c));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_connection_keeps_it_open() {
    // the database lives while a connection to it does, though the `Database` it came from is gone
    let dir = folder("connection");
    let path = dir.join("db.pintail");
    let mut connection = Database::open_shared(&path, false).unwrap().connect().unwrap();
    connection.query("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    let again = Database::open_shared(&path, false).unwrap();
    again.connect().unwrap().query("INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(
        connection.query("SELECT count(*) FROM t").unwrap().value(0, 0),
        Value::bigint(2)
    );
    drop((connection, again));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opens_racing_a_shutdown() {
    // a database going away while another thread opens the file: the open waits for its checkpoint, and no commit
    // is lost either way
    let dir = folder("race");
    let path = dir.join("db.pintail");
    Database::open_shared(&path, false)
        .unwrap()
        .connect()
        .unwrap()
        .query("CREATE TABLE t (x INT)")
        .unwrap();
    for round in 0..20 {
        let database = Database::open_shared(&path, false).unwrap();
        database
            .connect()
            .unwrap()
            .query(&format!("INSERT INTO t VALUES ({round})"))
            .unwrap();
        let opener = {
            let path = path.clone();
            std::thread::spawn(move || {
                let database = Database::open_shared(&path, false).unwrap();
                database.connect().unwrap().query("INSERT INTO t VALUES (-1)").unwrap();
            })
        };
        drop(database);
        opener.join().unwrap();
    }
    let database = Database::open_shared(&path, false).unwrap();
    assert_eq!(count(&database), Value::bigint(40));
    drop(database);
    let _ = std::fs::remove_dir_all(&dir);
}
