//! The distributed planner's cost model (`optimizer/distribute_cost.rs`): a small query stays on one node; one that
//! misses the latency target, or whose hash table a node can't hold, runs on more, with the same rows; `EXPLAIN` shows
//! the choice and the estimates it made it from.

use pintaildb::{Connection, Database};
use pintaildb_core::optimizer::distribute_cost::{ClusterProfile, with_cluster_profile};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

fn explain(connection: &mut Connection, profile: ClusterProfile, sql: &str) -> String {
    with_cluster_profile(Some(profile), || rows(connection, &format!("EXPLAIN {sql}")))
        .concat()
        .join("\n")
}

const AGGREGATE: &str = "SELECT g, count(*), max(v) FROM t GROUP BY g";
const JOIN: &str = "SELECT count(*), max(a.v) FROM t a JOIN t b ON a.id = b.g";

#[test]
fn the_cost_model_chooses_the_nodes() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 4").unwrap();
    connection
        .query("CREATE TABLE t AS SELECT i AS id, i % 5000 AS g, i * 7 % 1000 AS v FROM range(500000) r(i)")
        .unwrap();
    connection.query("SET explain_output = 'optimized_only'").unwrap();

    // well within the target: one node, no exchanges
    let plan = explain(&mut connection, ClusterProfile::default(), AGGREGATE);
    assert!(
        plan.contains("Nodes: 1") && plan.contains("one node meets the target"),
        "{plan}"
    );
    assert!(!plan.contains("Exchange"), "{plan}");

    // what a remote store takes is nothing to a query that reads none of its files
    let far = ClusterProfile {
        remote_scan_bytes_per_second: 1.0,
        storage_bytes_per_second: 1.0,
        ..ClusterProfile::default()
    };
    assert_eq!(explain(&mut connection, far, AGGREGATE), plan);

    // a target no single node meets: the fewest nodes that do
    let slow = ClusterProfile {
        threads: 1,
        threads_here: 1,
        rows_per_second: 1e6,
        target_seconds: 0.5,
        ..ClusterProfile::default()
    };
    let plan = explain(&mut connection, slow, AGGREGATE);
    assert!(plan.contains("fewest nodes that meet the target"), "{plan}");
    assert!(
        plan.contains("Partitioning: Hash: #0") && plan.contains("On 2"),
        "{plan}"
    );
    assert!(!plan.contains("Nodes: 1 "), "{plan}");

    // about as many groups as rows, which more nodes first send and then group: worth it only if that is fast
    const MANY: &str = "SELECT id, count(*), max(v) FROM t GROUP BY id";
    let grouping = |sent_groups_per_second: f64| ClusterProfile {
        target_seconds: 0.0,
        sent_groups_per_second,
        ..slow
    };
    let plan = explain(&mut connection, grouping(1e9), MANY);
    assert!(!plan.contains("Nodes: 1 ") && plan.contains("Exchange"), "{plan}");
    let plan = explain(&mut connection, grouping(1e4), MANY);
    assert!(plan.contains("Nodes: 1 ") && !plan.contains("Exchange"), "{plan}");

    // a node holds too little for the join's build side: one goes on with files where that is fast enough
    let small = ClusterProfile {
        memory_bytes: 3e6,
        memory_here: 3e6,
        ..ClusterProfile::default()
    };
    let plan = explain(&mut connection, small, JOIN);
    assert!(
        plan.contains("Nodes: 1 ") && plan.contains("3 MB here, 3 MB on a worker"),
        "{plan}"
    );
    // with a slow disk, or with nowhere to spill to, it is split over enough nodes that each holds its share
    let slow_disk = ClusterProfile {
        spill_bytes_per_second: 1e5,
        ..small
    };
    let nowhere = ClusterProfile {
        spills: false,
        spills_here: false,
        ..small
    };
    for profile in [slow_disk, nowhere] {
        let plan = explain(&mut connection, profile, JOIN);
        assert!(!plan.contains("Nodes: 1 ") && plan.contains("Exchange"), "{plan}");
        // each with a share of the build side, as a node can't hold all of it
        assert!(
            plan.contains("Partitioning: Hash") && !plan.contains("Broadcast"),
            "{plan}"
        );
    }

    // the rows are those of one node
    connection.query("SET explain_output = 'physical_only'").unwrap();
    for sql in [AGGREGATE, JOIN] {
        let single = rows(&mut connection, sql);
        for profile in [ClusterProfile::default(), slow, small, slow_disk, nowhere] {
            let distributed = with_cluster_profile(Some(profile), || rows(&mut connection, sql));
            assert_eq!(distributed, single, "{sql} with {profile:?}");
        }
    }
    let physical = with_cluster_profile(Some(slow), || rows(&mut connection, &format!("EXPLAIN {AGGREGATE}")));
    assert!(physical.concat().join("\n").contains("Fragment Gather"), "{physical:?}");
}

/// A Parquet scan that works out a GROUP BY itself, by the entries of its dictionaries, takes neither the bytes nor the
/// rows of the scan: such a query stays on one node where the same one over the rows does not.
#[test]
fn groups_that_a_parquet_scan_makes_itself_are_counted_at_their_own_rate() {
    let folder = std::env::temp_dir().join(format!("pintaildb-cost-scan-groups-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("t.parquet").display().to_string();
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 4").unwrap();
    connection
        .query(&format!(
            "COPY (SELECT ['A', 'N', 'R'][1 + i % 3] AS few, 's' || i % 2 AS two, 'u' || i AS single, \
             (i % 50)::INTEGER AS v FROM range(400000) t(i)) TO '{file}' (FORMAT parquet, ROW_GROUP_SIZE 50000)"
        ))
        .unwrap();
    connection.query("SET explain_output = 'optimized_only'").unwrap();
    // 400,000 rows take 0.4 s (a fifth of them, as a filter is guessed to leave, 0.08 s), and the groups the scan makes itself almost nothing
    let slow = ClusterProfile {
        threads: 1,
        threads_here: 1,
        rows_per_second: 1e6,
        target_seconds: 0.2,
        ..ClusterProfile::default()
    };
    let one = |plan: &str| plan.contains("Nodes: 1 ") && !plan.contains("Exchange");
    // the seconds expected of one node
    let alone = |plan: &str| -> f64 {
        let after = plan
            .split("On 1:")
            .nth(1)
            .unwrap_or_else(|| panic!("no time in {plan}"));
        let time = after.split_whitespace().find_map(|word| word.parse().ok());
        time.unwrap_or_else(|| panic!("no time in {plan}"))
    };
    let grouped = format!("SELECT few, two, count(*), sum(v) FROM '{file}' GROUP BY few, two");
    let plan = explain(&mut connection, slow, &grouped);
    assert!(one(&plan) && plan.contains("one node meets the target"), "{plan}");
    assert!(alone(&plan) < 0.01, "{plan}");

    // the groups of a row group count, not those of all files: each has the same ones
    let many: Vec<String> = (0..40)
        .map(|at| {
            let copy = folder.join(format!("copy-{at}.parquet"));
            std::fs::copy(&file, &copy).unwrap();
            format!("'{}'", copy.display())
        })
        .collect();
    let plan = explain(
        &mut connection,
        ClusterProfile {
            rows_per_second: 100e6,
            ..slow
        },
        &format!(
            "SELECT few, two, few2, count(*) FROM (SELECT *, few AS few2 FROM read_parquet([{}])) GROUP BY ALL",
            many.join(", ")
        ),
    );
    assert!(one(&plan), "{plan}");

    // at a rate of its own, which several nodes share as they do the rows
    let slow_groups = ClusterProfile {
        scan_grouped_values_per_second: 1e6,
        ..slow
    };
    let plan = explain(&mut connection, slow_groups, &grouped);
    assert!(!one(&plan) && plan.contains("Exchange"), "{plan}");

    // what the scan gives as rows counts as rows: texts that are no dictionary, what it cannot add up, a filter
    for sql in [
        format!("SELECT single, count(*) FROM '{file}' GROUP BY single"),
        format!("SELECT few, max(v) FROM '{file}' GROUP BY few"),
        format!("SELECT few, count(*) FROM '{file}' WHERE v > 0 GROUP BY few"),
    ] {
        let plan = explain(&mut connection, slow, &sql);
        assert!(alone(&plan) > 0.05, "{sql}: {plan}");
    }
    // and all of it where the scan is not to group
    connection.query("SET parquet_aggregate_in_scan = false").unwrap();
    let plan = explain(&mut connection, slow, &grouped);
    assert!(!one(&plan) && plan.contains("Exchange"), "{plan}");
    connection.query("SET parquet_aggregate_in_scan = true").unwrap();

    connection.query("SET explain_output = 'physical_only'").unwrap();
    let single = rows(&mut connection, &grouped);
    for profile in [slow, slow_groups] {
        let distributed = with_cluster_profile(Some(profile), || rows(&mut connection, &grouped));
        assert_eq!(distributed, single, "with {profile:?}");
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
