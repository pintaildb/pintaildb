//! Tables that a transaction makes, whose rows go to the file before its commit: a process that is killed at any moment
//! leaves all of a transaction or nothing of it.

use pintaildb::{Connection, Database};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const FILE: &str = "PINTAILDB_MADE_TABLES_FILE";

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn values(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap())
        .collect()
}

/// The file with small row groups and blocks, so that a transaction writes many of them.
fn open(file: &Path) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let file = file.display();
    run(
        &mut connection,
        &format!("ATTACH '{file}' AS f (ROW_GROUP_SIZE 2048, BLOCK_SIZE 16384); USE f"),
    );
    connection
}

/// Makes tables for as long as it lives, and says so after each commit. Run by `made_tables_survive_kill_9`.
#[test]
#[ignore = "it never ends: made_tables_survive_kill_9 runs it and kills it"]
fn making_child() {
    let Some(file) = std::env::var_os(FILE) else {
        return;
    };
    let mut connection = open(Path::new(&file));
    run(&mut connection, "CREATE TABLE IF NOT EXISTS commits (n BIGINT)");
    let mut n: u64 = values(&mut connection, "SELECT coalesce(max(n), 0) FROM commits")[0]
        .parse()
        .unwrap();
    loop {
        n += 1;
        for statement in [
            "BEGIN".to_string(),
            format!("CREATE OR REPLACE TABLE made AS SELECT {n} AS n, i, md5(i::VARCHAR) AS s FROM range(15000) r(i)"),
            "DELETE FROM made WHERE i < 100".to_string(),
            format!("INSERT INTO made SELECT {n}, i, md5(i::VARCHAR) FROM range(15000, 20000) r(i)"),
            format!("CREATE TABLE made_{n} AS SELECT n, i FROM made"),
            format!("DROP TABLE IF EXISTS made_{}", n.saturating_sub(2)),
            format!("INSERT INTO commits VALUES ({n})"),
            "COMMIT".to_string(),
        ] {
            run(&mut connection, &statement);
        }
        println!("committed {n}");
        if n.is_multiple_of(5) {
            run(&mut connection, "CHECKPOINT");
        }
    }
}

#[test]
fn made_tables_survive_kill_9() {
    let folder = Folder(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("made-tables-{}", std::process::id())));
    std::fs::create_dir_all(&folder.0).unwrap();
    let file = folder.0.join("made.db");
    let mut delay = 37u64;
    let mut acknowledged = 0u64;
    for round in 0..300 {
        // a slow machine commits little in a round, and needs more of them, and longer ones
        if round >= 30 && acknowledged > 30 {
            break;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "making_child", "--ignored", "--nocapture"])
            .env(FILE, &file)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let reading = std::thread::spawn(move || {
            let lines = reader.lines().map_while(std::result::Result::ok);
            lines
                .filter_map(|line| line.split_once("committed ")?.1.trim().parse::<u64>().ok())
                .max()
        });
        delay = (delay * 31 + 17) % 251 + 60;
        std::thread::sleep(Duration::from_millis(delay) * (round / 30 + 1));
        child.kill().unwrap();
        child.wait().unwrap();
        acknowledged = acknowledged.max(reading.join().unwrap().unwrap_or(0));
        if !file.exists() {
            assert_eq!(acknowledged, 0, "round {round}: the file is gone");
            continue;
        }
        let mut connection = open(&file);
        if connection.query("SELECT 1 FROM commits LIMIT 0").is_err() {
            assert_eq!(acknowledged, 0, "round {round}: a table is gone");
            continue;
        }
        let found = &values(&mut connection, "SELECT coalesce(max(n), 0), count(*) FROM commits");
        let commits: u64 = found[0].parse().unwrap();
        assert_eq!(found[0], found[1], "round {round}");
        assert!(
            commits == acknowledged || commits == acknowledged + 1,
            "round {round}: {acknowledged} acknowledged, {commits} there"
        );
        acknowledged = commits;
        if commits == 0 {
            continue;
        }
        let rows = "SELECT count(*), min(n), max(n), sum(i)";
        let expected = ["19900", &found[0], &found[0], "199985050"];
        let check = format!("{rows}, bool_and(s = md5(i::VARCHAR)) FROM made");
        let made = values(&mut connection, &check);
        assert_eq!(made[..4], expected, "round {round}");
        assert_eq!(made[4], "true", "round {round}");
        assert_eq!(
            values(&mut connection, &format!("{rows} FROM made_{commits}")),
            expected,
            "round {round}"
        );
        // the tables of transactions before the last two are gone, with nothing of one that didn't commit
        let tables = values(
            &mut connection,
            "SELECT count(*) FROM pintaildb_tables() WHERE table_name LIKE 'made_%'",
        );
        assert_eq!(tables, [commits.min(2).to_string()], "round {round}");
    }
    assert!(acknowledged > 30, "only {acknowledged} commits were tested");
}

/// Its rows have the ids of rows that only the transaction has until the commit, and then those from 0 on.
#[test]
fn row_ids_of_a_table_made_in_a_transaction() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "BEGIN",
        "CREATE TABLE t AS SELECT i FROM range(6) r(i)",
        "DELETE FROM t WHERE i IN (1, 2)",
        "INSERT INTO t VALUES (9)",
    ] {
        run(&mut connection, sql);
    }
    let ids = "SELECT min(rowid) > 1000000000, string_agg(rowid - first, ' ' ORDER BY rowid), \
               string_agg(i, ' ' ORDER BY rowid) FROM t, (SELECT min(rowid) AS first FROM t)";
    assert_eq!(values(&mut connection, ids), ["true", "0 3 4 5 6", "0 3 4 5 9"]);
    run(&mut connection, "COMMIT");
    assert_eq!(values(&mut connection, ids), ["false", "0 1 2 3 4", "0 3 4 5 9"]);
}
