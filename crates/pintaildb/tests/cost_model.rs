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
