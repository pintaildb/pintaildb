//! `Connection::allow_path`: one connection may reach one more file while `enable_external_access` is off and the
//! configuration is locked; the database's other connections may not.

use pintaildb::Database;

#[test]
fn an_allowed_path_is_the_connections_own() {
    let dir = std::env::temp_dir().join(format!("pintail-allow-path-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("copy.db");
    let path = target.to_str().unwrap();
    let database = Database::open(dir.join("source.db"), false).unwrap();
    let mut setup = database.connect().unwrap();
    setup
        .query(
            "CREATE TABLE t AS SELECT range AS i FROM range(10); \
             SET GLOBAL enable_external_access = false; SET GLOBAL lock_configuration = true",
        )
        .unwrap();
    let attach = format!("ATTACH '{path}' AS copy");
    let mut other = database.connect().unwrap();
    assert!(other.query(&attach).is_err());
    let mut allowed = database.connect().unwrap();
    allowed.allow_path(path);
    allowed.query(&attach).unwrap();
    allowed.query("COPY FROM DATABASE source TO copy; DETACH copy").unwrap();
    // the other connection still may not, nor may SQL widen what it may
    assert!(other.query(&attach).is_err());
    assert!(other.query(&format!("SET allowed_paths = ['{path}']")).is_err());
    drop((setup, other, allowed, database));
    let copy = Database::open(&target, false).unwrap();
    let result = copy.connect().unwrap().query("SELECT sum(i) FROM t").unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "45");
    let _ = std::fs::remove_dir_all(&dir);
}
