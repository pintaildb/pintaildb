//! Hash joins that spill, with strings on both sides, NULL keys, keys of many rows and rows without a match: what stays
//! in memory and what goes to files give the rows they give with room for all. And the lengths in bytes of strings that a
//! join gives, which are read from the strings' headers through the rows it selected.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| {
            let value = result.value(column, 0);
            if value.is_null() {
                "NULL".into()
            } else {
                value.try_to_string().unwrap()
            }
        })
        .collect()
}

#[test]
fn spilled_joins_keep_their_strings() {
    let directory = std::env::temp_dir().join(format!("pintail-join-spill-strings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    // every seventh key NULL; short strings, strings of their own buffers and NULL ones
    run(
        &mut c,
        "CREATE TABLE probe AS SELECT CASE WHEN i % 7 = 0 THEN NULL ELSE i % 60000 END AS k, \
         CASE WHEN i % 11 = 0 THEN NULL WHEN i % 2 = 0 THEN 'p' || i ELSE 'a longer payload of row ' || i END AS s \
         FROM range(300000) r(i)",
    );
    run(
        &mut c,
        "CREATE TABLE build AS SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE i % 50000 END AS k, \
         CASE WHEN i % 5 = 0 THEN NULL WHEN i % 3 = 0 THEN 'é' || i ELSE 'the tag of the build row numbered ' || i END AS t \
         FROM range(200000) r(i)",
    );
    run(&mut c, "SET threads = 1");
    let queries = ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"].map(|join| {
        format!(
            "SELECT count(*), count(s), count(t), sum(strlen(s)), sum(strlen(t)), sum(length(s) + length(t)), \
             sum(hash(p.k, s, b.k, t)::HUGEINT) FROM probe p {join} build b ON p.k = b.k"
        )
    });
    let unlimited: Vec<_> = queries.iter().map(|query| one(&mut c, query)).collect();
    for threads in [1, 4] {
        run(&mut c, &format!("SET threads = {threads}"));
        run(&mut c, "SET memory_limit = '24MiB'");
        for (query, expected) in queries.iter().zip(&unlimited) {
            assert_eq!(&one(&mut c, query), expected, "{query} on {threads} threads");
        }
        run(&mut c, "RESET memory_limit");
    }
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// The build side in memory goes once the probe is over, before the partitions in files are read back: joins that still
/// read it then (those that give build rows), joins that don't, two joins in one pipeline and a correlated one give the
/// rows they give with room for all.
#[test]
fn joins_let_go_of_their_build_side_after_the_probe() {
    let directory = std::env::temp_dir().join(format!("pintail-join-let-go-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    // the sides stay as written, so that the build side is the one that spills
    run(&mut c, "SET disabled_optimizers = 'join_order,build_side_probe_side'");
    run(
        &mut c,
        "CREATE TABLE probe AS SELECT CASE WHEN i % 7 = 0 THEN NULL ELSE i % 230000 END AS k, i AS p FROM range(250000) r(i)",
    );
    run(
        &mut c,
        "CREATE TABLE build AS SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE i END AS k, 'the tag of build row ' || i AS t \
         FROM range(200000) r(i)",
    );
    let pairs = |join: &str| {
        format!(
            "SELECT count(*), count(p), count(t), sum(hash(p, t)::HUGEINT) FROM probe {join} build ON probe.k = build.k"
        )
    };
    let mut queries: Vec<String> = ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"].map(pairs).into();
    for (side, column, other) in [("probe", "p", "build"), ("build", "t", "probe")] {
        for not in ["", "NOT "] {
            queries.push(format!(
                "SELECT count(*), sum(hash({column})::HUGEINT) FROM {side} \
                 WHERE {not}EXISTS (FROM {other} WHERE {other}.k = {side}.k)"
            ));
        }
    }
    queries.push(
        "SELECT count(*), count(k IN (SELECT k FROM build)), sum(p) FILTER (k IN (SELECT k FROM build)) FROM probe"
            .into(),
    );
    queries.push(
        "SELECT count(*), sum(hash(p, a.t, b.t)::HUGEINT) FROM probe LEFT JOIN build a ON probe.k = a.k \
         FULL JOIN build b ON probe.p = b.k"
            .into(),
    );
    queries.push(
        "SELECT count(*), sum(hash(p, n)::HUGEINT) FROM (SELECT p, (SELECT max(t) FROM build WHERE build.k = probe.k) AS n \
         FROM probe)"
            .into(),
    );
    let unlimited: Vec<_> = queries.iter().map(|query| one(&mut c, query)).collect();
    run(&mut c, "CALL enable_logging('PhysicalOperator')");
    for threads in [1, 4] {
        run(&mut c, &format!("SET threads = {threads}"));
        run(&mut c, "SET memory_limit = '8MiB'");
        for (query, expected) in queries.iter().zip(&unlimited) {
            run(&mut c, "CALL truncate_pintaildb_logs()");
            assert_eq!(&one(&mut c, query), expected, "{query} on {threads} threads");
            let in_files = one(
                &mut c,
                "SELECT count(*) > 0 AND bool_and(message LIKE '%external%true%') FROM pintaildb_logs \
                 WHERE type = 'PhysicalOperator' AND message LIKE '%external%'",
            );
            assert_eq!(
                in_files,
                ["true"],
                "a build side stayed in memory: {query} on {threads} threads"
            );
        }
        run(&mut c, "RESET memory_limit");
    }
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// A build side of more than a million rows that spills gives freed memory back to the system before the probe starts:
/// the rows that stayed in memory, their strings and keys are as before.
#[test]
fn large_spilled_build_keeps_its_rows() {
    let directory = std::env::temp_dir().join(format!("pintail-join-spill-large-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(&mut c, &format!("SET temp_directory = '{}'", directory.display()));
    run(&mut c, "SET threads = 4");
    // the larger table is the build side, as written
    run(&mut c, "SET disabled_optimizers = 'join_order,build_side_probe_side'");
    run(
        &mut c,
        "CREATE TABLE build AS SELECT i AS k, 'the tag of the build row numbered ' || i AS t FROM range(1100000) r(i)",
    );
    run(
        &mut c,
        "CREATE TABLE probe AS SELECT i * 5 AS k FROM range(300000) r(i)",
    );
    let query = "SELECT count(*), count(t), sum(strlen(t)), sum(hash(p.k, b.k, t)::HUGEINT) \
                 FROM probe p LEFT JOIN build b ON p.k = b.k";
    let unlimited = one(&mut c, query);
    assert_eq!(unlimited[..2], ["300000".to_string(), "220000".into()]);
    run(&mut c, "SET memory_limit = '64MiB'");
    assert_eq!(one(&mut c, query), unlimited);
    drop(c);
    drop(db);
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn byte_lengths_of_selected_strings() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    run(
        &mut c,
        "CREATE TABLE t AS SELECT i, CASE WHEN i % 4 = 0 THEN NULL ELSE repeat('é', (i % 30)::INTEGER) END AS s \
         FROM range(10000) r(i)",
    );
    let sum = |keep: &dyn Fn(u64) -> bool| -> u64 {
        (0..10_000)
            .filter(|i| i % 4 != 0 && keep(*i))
            .map(|i| 2 * (i % 30))
            .sum()
    };
    // as the rows lie, and through a selection of them
    let all = one(
        &mut c,
        "SELECT sum(strlen(s)), count(strlen(s)), sum(octet_length(encode(s))) FROM t",
    );
    let every = |_| true;
    assert_eq!(all, [sum(&every).to_string(), "7500".into(), sum(&every).to_string()]);
    let some = one(
        &mut c,
        "SELECT sum(strlen(s)), count(*), count(strlen(s)) FROM t WHERE i % 3 = 1",
    );
    let third = |i: u64| i % 3 == 1;
    let kept = (0..10_000).filter(|i| i % 4 != 0 && i % 3 == 1).count();
    assert_eq!(some, [sum(&third).to_string(), "3333".into(), kept.to_string()]);
    // one string for all rows, and NULL for all
    assert_eq!(
        one(
            &mut c,
            "SELECT sum(strlen(x)) FROM t, (SELECT 'ééé and more text' AS x)"
        ),
        ["200000"]
    );
    assert_eq!(
        one(
            &mut c,
            "SELECT count(strlen(NULL::VARCHAR)), strlen('é') FROM t GROUP BY ALL"
        ),
        ["0", "2"]
    );
}
