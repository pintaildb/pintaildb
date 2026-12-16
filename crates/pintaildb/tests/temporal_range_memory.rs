//! A temporal `range` too long for a list fails before any of it is built. Constant folding evaluates
//! `range(TIMESTAMP, TIMESTAMP, INTERVAL)` when the statement is planned, so an EXPLAIN of a range over the whole
//! timestamp domain used to build 100 million values (about 4.7 GB) only to drop them for the error.
//!
//! This file holds one test, so the peak memory of its process is the test's.

use pintaildb::Database;

/// The peak resident memory of this process in KB, where the system reports it (`/proc` on Linux).
fn peak_resident_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[test]
fn a_range_too_long_for_a_list_builds_nothing() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let start = std::time::Instant::now();
    for sql in [
        "EXPLAIN FROM range('290309-12-22 (BC) 00:00:00'::TIMESTAMP, '294247-01-10 04:00:54.775806'::TIMESTAMP, \
         INTERVAL '1 hour')",
        "EXPLAIN FROM generate_series('294247-01-10 04:00:54.775806'::TIMESTAMP, \
         '290309-12-22 (BC) 00:00:00'::TIMESTAMP, -INTERVAL '1 day')",
        "EXPLAIN FROM range(TIMESTAMPTZ '1-01-01 00:00:00+00', TIMESTAMPTZ '290000-01-01 00:00:00+00', INTERVAL '1 hour')",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    for sql in [
        "SELECT range('290309-12-22 (BC) 00:00:00'::TIMESTAMP, '294247-01-10 04:00:54.775806'::TIMESTAMP, \
         INTERVAL '1 hour')",
        "SELECT generate_series(DATE '0001-01-01', DATE '9999-01-01', INTERVAL '1 second')",
    ] {
        let error = connection.query(sql).err().unwrap_or_else(|| panic!("{sql} ran"));
        assert!(error.to_string().contains("Lists larger than 2^32"), "{sql}: {error}");
    }
    // a range that steps away from its end is empty, however far apart the bounds are
    let result = connection
        .query("SELECT len(range(TIMESTAMP '294247-01-10 04:00:00', TIMESTAMP '1-01-01', INTERVAL '1 hour'))")
        .unwrap();
    assert_eq!(result.value(0, 0).try_to_string().unwrap(), "0");
    let seconds = start.elapsed().as_secs_f64();
    assert!(seconds < 5.0, "the statements took {seconds:.1} s");
    if let Some(peak) = peak_resident_kb() {
        assert!(peak < 512 * 1024, "peak memory {peak} KB");
    }
}
