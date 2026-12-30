//! A COMMIT that fails has changed nothing, also where it fails at the second of its tables: the first one's change was
//! seen by all then, and the next commit saved it.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = Self(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id())));
        std::fs::create_dir_all(&folder.0).unwrap();
        folder
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// What the tables have: the rows of `a` and `z`, and of `p` how many there are and which are new.
fn contents(connection: &mut Connection) -> String {
    let sql = "SELECT concat_ws(' ', (SELECT list(i ORDER BY i)::VARCHAR FROM a), \
               (SELECT list(i ORDER BY i)::VARCHAR FROM z), (SELECT count(*) FROM p), \
               (SELECT list(i ORDER BY i)::VARCHAR FROM p WHERE i < 0))";
    let result = connection.query(sql).unwrap();
    result.value(0, 0).try_to_string().unwrap()
}

/// `p`, which is in the file, is checked by `key`, so the commit needs its rows in memory, and there is none for them.
fn check(name: &str, key: &str, after: &str) {
    let folder = Folder::new(&format!("commit-in-part-{name}"));
    let path = folder.0.join("rows.db");
    {
        let database = Database::open(&path, false).unwrap();
        let mut c = database.connect().unwrap();
        run(
            &mut c,
            "CREATE TABLE k(i INTEGER PRIMARY KEY); INSERT INTO k FROM range(-2, 5000)",
        );
        run(&mut c, &format!("CREATE TABLE p(i INTEGER {key}, t VARCHAR)"));
        run(&mut c, "INSERT INTO p SELECT i, 'text ' || i FROM range(5000) r(i)");
        if !after.is_empty() {
            run(&mut c, after);
        }
        run(&mut c, "CHECKPOINT");
    }
    let killed = folder.0.join("killed.db");
    {
        let database = Database::open(&path, false).unwrap();
        let (mut c, mut other) = (database.connect().unwrap(), database.connect().unwrap());
        run(&mut c, "PRAGMA disable_checkpoint_on_shutdown");
        // these are in memory only: a commit reads what is in the file of such tables first, and would fail there
        run(&mut c, "CREATE TABLE a(i INTEGER); CREATE TABLE z(i INTEGER)");
        run(&mut c, "INSERT INTO a VALUES (1); INSERT INTO z VALUES (1)");
        let insert = "INSERT INTO a VALUES (2); INSERT INTO p VALUES (-1, 'new'); INSERT INTO z VALUES (2)";
        run(&mut c, &format!("BEGIN; {insert}; SET memory_limit = '0B'"));
        let error = c.query("COMMIT").map(|_| ()).expect_err(name).to_string();
        assert!(error.contains("Out of Memory"), "{name}: {error}");
        run(&mut c, "SET memory_limit = '1GB'");
        assert_eq!(
            contents(&mut other),
            "[1] [1] 5000",
            "{name}, after the COMMIT that failed"
        );
        // the next commit saves its own change and nothing else, and the transaction can be repeated
        run(&mut other, "INSERT INTO a VALUES (3)");
        assert_eq!(contents(&mut c), "[1, 3] [1] 5000", "{name}, after another commit");
        run(&mut c, &format!("BEGIN; {insert}; COMMIT"));
        assert_eq!(contents(&mut other), "[1, 2, 3] [1, 2] 5001 [-1]", "{name}, repeated");
        std::fs::copy(&path, &killed).unwrap();
        std::fs::copy(folder.0.join("rows.db.wal"), folder.0.join("killed.db.wal")).unwrap();
    }
    for file in [&killed, &path] {
        let database = Database::open(file, false).unwrap();
        let mut c = database.connect().unwrap();
        assert_eq!(contents(&mut c), "[1, 2, 3] [1, 2] 5001 [-1]", "{name}, opened again");
        c.query("INSERT INTO k VALUES (-2)")
            .map(|_| ())
            .expect_err("the key is there");
    }
}

#[test]
fn a_commit_that_fails_at_its_second_table_changes_none() {
    check("primary", "PRIMARY KEY", "");
    check("unique", "UNIQUE", "");
    check("foreign", "REFERENCES k(i)", "");
    check("index", "", "CREATE INDEX pi ON p(i)");
}
