//! An ORDER BY of more rows than fit in the memory limit stays near it: what sorting takes besides the rows (their keys,
//! an entry for each, their place in the input) counts too. The rows are those of a sort without a limit, in the same
//! order, with ties as they came in. Each sort runs in a process of its own, whose memory is watched from here.
#![cfg(unix)]

use pintaildb::Database;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ROWS: usize = 3_000_000;
/// In MB: about a quarter of what sorting these rows takes.
const LIMIT: usize = 160;
const CASE: &str = "PINTAILDB_TEST_SORT";

/// Not a check: prints what sorts at small limits take, for a look at the buffers of the merge.
#[test]
#[ignore]
fn peaks_at_small_limits() {
    let file = std::env::temp_dir().join(format!("pintail-sort-peaks-{}.csv", std::process::id()));
    for limit in ["50MB", "100MB", "4GB"] {
        println!(
            "ORDER BY s, i within {limit}: {} MB",
            sort("ORDER BY s, i", limit, &file)
        );
    }
    std::fs::remove_file(&file).unwrap();
}

/// What the process of a case does: the statements in the variable, one after another.
#[test]
fn one_sort() {
    let Ok(statements) = std::env::var(CASE) else {
        return;
    };
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in statements.split(';') {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// Writes the rows, sorted by `orders` if there are any, to `file` within `limit`: the most memory that its process was
/// seen to use, in MB.
fn sort(orders: &str, limit: &str, file: &Path) -> usize {
    let statements = format!(
        "SET threads = 4;SET memory_limit = '{limit}';SET temp_directory = '{file}.spill';\
         COPY (SELECT (i * 7919) % 1000 AS k, i, 'a comment that is not short, number ' || (i * 7919) % 100003 AS s \
         FROM range({ROWS}) r(i) {orders}) TO '{file}' (FORMAT csv)",
        file = file.display()
    );
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "one_sort"])
        .env(CASE, statements)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut most = 0;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{orders} within {limit}");
            return most / 1024;
        }
        let pid = child.id().to_string();
        let resident = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output().unwrap();
        let resident = String::from_utf8(resident.stdout).unwrap();
        most = most.max(resident.trim().parse().unwrap_or(0));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn check(name: &str, orders: &str) {
    let directory: PathBuf = std::env::temp_dir().join(format!("pintail-sort-memory-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let (limited, unlimited) = (directory.join("limited.csv"), directory.join("unlimited.csv"));
    let most = sort(orders, &format!("{LIMIT}MB"), &limited);
    sort(orders, "4GB", &unlimited);
    let same = std::fs::read(&limited).unwrap() == std::fs::read(&unlimited).unwrap();
    // what the program takes for the same rows without a sort: itself, its threads, and what writes the file
    let others = sort("", "4GB", &unlimited);
    std::fs::remove_dir_all(&directory).unwrap();
    println!("{orders}: {most} MB, without it {others} MB");
    assert!(same, "{orders}: other rows, or another order");
    // some is freed but not given back, and the merge holds a little that does not count
    let sorting = most.saturating_sub(others);
    assert!(sorting < LIMIT * 5 / 4, "{orders} within {LIMIT} MB took {sorting} MB");
}

#[test]
fn a_sort_with_ties_stays_near_the_limit() {
    check("ties", "ORDER BY k");
}

#[test]
fn a_sort_by_strings_stays_near_the_limit() {
    check("strings", "ORDER BY s DESC, i");
}
