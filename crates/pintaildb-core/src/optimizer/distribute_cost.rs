//! The cost model of the distributed planner (`docs/DISTRIBUTED.md` §1.1): whether a query runs on one node or is
//! distributed, and on how many.
//!
//! For each N up to the profile's `nodes` it estimates the time of the plan, from the estimates the optimizer wrote
//! into it ([`LogicalOperator::estimate`]) and the plan the pass makes for N:
//!
//! `time(N) = scan ÷ scan rate + rows ÷ CPU rate + exchanged bytes ÷ (N × network rate) + groups made of sent rows ÷ (N × group rate) + spilled bytes ÷ disk rate + overhead`
//!
//! with the rates of a thread times the threads of a node. What runs split (below a split scan or a hash, round-robin
//! or broadcast exchange) takes `0.2 + 0.8 ÷ N` of its scan and rows, and what runs in one place all of it. A hash, round-robin or gather exchange sends
//! `(N − 1) ÷ N` of its bytes over the network, a broadcast `N − 1` copies. `cost(N) = N × price × time(N)`.
//!
//! An aggregate that a Parquet scan works out itself by the entries of its dictionaries (`planner/scan_groups.rs`) takes
//! neither the bytes nor the rows of the scan, but the values of the columns read, at a rate of their own.
//!
//! A hash table or sort that does not fit in a node's memory limit goes through files: all that the operator takes in, a
//! join's two sides, once written and once read. That is slower, but often still faster than more nodes. Only where a
//! node has nowhere to spill to can it not run such a query at all.
//!
//! A query stays on one node when that meets the latency target. Otherwise it takes the smallest N that does; failing
//! that, from the smallest N that can run it, it adds nodes, one or several at once, while they still speed it up by at
//! least `alpha` each.
//!
//! The default rates were fitted to TPC-H at scale factors 0.3 and 1 on up to 5 worker processes of 2 threads, on one
//! machine (phase 779, `tools/cluster_rates.py`); the network's is an assumption. Files of a remote store are scanned at a
//! rate of their own, up to what the store sends one node; it was measured on a store with the delays of S3
//! (`docs/DISTRIBUTED.md` §14). The model is on where a connection's workers come with a profile (`Workers::profile`), as those of
//! a server's cluster do, and where a test or `PINTAILDB_COST_MODEL` asks for it: there "nodes" are the copies of each
//! fragment in one process.

use super::distribute::{BROADCAST_CAP_BYTES, JoinStrategy, distribute_with, estimated_bytes};
use crate::planner::envelope::scanned_paths;
use crate::planner::logical::{ExchangePartitioning, LogicalOperator, LogicalOperatorKind as K};
use crate::planner::scan_groups::{ScanGroups, scan_groups};
use pintaildb_common::file_system::is_remote;
use std::cell::RefCell;
use std::sync::OnceLock;

/// The environment variable that turns the cost model on, with the profile of the nodes as `key=value` pairs
/// separated by commas ([`ClusterProfile::parse`]); an empty value takes the defaults.
pub const COST_MODEL_VARIABLE: &str = "PINTAILDB_COST_MODEL";

/// The share of what runs split that more nodes don't make faster (Amdahl's losses, §1.1): split plans go without the
/// filters that joins give their probe sides, their rows are encoded and decoded, and shares are uneven.
const SERIAL_SHARE: f64 = 0.2;

/// The bytes the model counts for a scan, the widths of its columns' types times its rows, for each byte that a
/// Parquet file has of them: about 2 to 4 with TPC-H's tables.
const WIDTH_OF_A_BYTE_READ: f64 = 3.0;

/// The memory a hash table or sort takes for each byte of its rows as the model estimates them. Those measured for
/// `spill_bytes_per_second` spilled at a limit of 1.6 and 1.9 times the estimate, and not at 4.8 and 5.6 times.
const MEMORY_OF_A_BYTE_HELD: f64 = 2.0;

/// What the nodes a query may run on are like.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClusterProfile {
    /// the most nodes a query may take (`nodes`)
    pub nodes: usize,
    /// the threads of each node (`threads`); with several nodes, of the one with the fewest, as a run ends with its
    /// slowest part
    pub threads: usize,
    /// the threads of this process, which a query on one node runs on (`threads_here`)
    pub threads_here: usize,
    /// the bytes a thread scans in a second (`scan_mbps`, in MB/s)
    pub scan_bytes_per_second: f64,
    /// the bytes a thread scans in a second of files of a remote store (`remote_mbps`, in MB/s)
    pub remote_scan_bytes_per_second: f64,
    /// the bytes a node gets from a remote store in a second, as the files have them (`storage_mbps`, in MB/s)
    pub storage_bytes_per_second: f64,
    /// the rows a thread's operators take in, in a second (`cpu_mrows`, in millions)
    pub rows_per_second: f64,
    /// the values a thread groups or adds up in a second within a Parquet scan, by the entries of its dictionaries
    /// (`scan_group_mvalues`, in millions)
    pub scan_grouped_values_per_second: f64,
    /// the groups a thread makes in a second of rows that a hash exchange sent it (`group_mrows`, in millions)
    pub sent_groups_per_second: f64,
    /// the bytes a node sends or receives in a second (`net_mbps`, in MB/s)
    pub network_bytes_per_second: f64,
    /// the memory of a node for hash tables and sorts (`memory_mb`, in MB); with several nodes, of the one with the
    /// least
    pub memory_bytes: f64,
    /// the memory of this process, for a query on one node (`memory_here_mb`, in MB; `memory_mb` sets both)
    pub memory_here: f64,
    /// whether nodes have somewhere to spill to, all of them, and this process
    pub spills: bool,
    pub spills_here: bool,
    /// the bytes a node writes to temporary files or reads from them in a second (`spill_mbps`, in MB/s)
    pub spill_bytes_per_second: f64,
    /// the time a distributed run takes more, for starting the fragments (`overhead_ms`)
    pub overhead_seconds: f64,
    /// the time a query should take at most (`target_ms`)
    pub target_seconds: f64,
    /// the least speedup of one more node worth its price, once the target is out of reach (`alpha`)
    pub alpha: f64,
    /// the price of a node for an hour (`price`)
    pub price_per_hour: f64,
}

impl Default for ClusterProfile {
    fn default() -> Self {
        Self {
            nodes: 8,
            threads: 8,
            threads_here: 8,
            scan_bytes_per_second: 1e9,
            // 100 to 260 MB/s with 8 threads on a store with the delays of S3; a single thread gets 350 to 600
            remote_scan_bytes_per_second: 200e6,
            // 10 Gbit/s
            storage_bytes_per_second: 1.25e9,
            rows_per_second: 40e6,
            scan_grouped_values_per_second: 600e6,
            // sent rows have lost the order and the dense keys that make groups cheap where they are read: 60M groups took
            // two workers of 8 threads 3.9 s and one such process 1.0 s (scale factor 10). That is 0.7 µs of a thread each
            // beyond what the rest of the model counts
            sent_groups_per_second: 1.4e6,
            // 10 Gbit/s
            network_bytes_per_second: 1.25e9,
            memory_bytes: 16e9,
            memory_here: 16e9,
            spills: true,
            spills_here: true,
            // fitted to the whole times of GROUP BYs that spill, TPC-H at scale factor 10 with 8 and 16 threads, on one
            // machine whose NVMe disk writes 2.3 and reads 3.5 GB/s. Most of that time is the work around the files, not
            // the disk
            spill_bytes_per_second: 2e9,
            overhead_seconds: 0.002,
            target_seconds: 1.0,
            alpha: 0.1,
            price_per_hour: 1.0,
        }
    }
}

impl ClusterProfile {
    /// `nodes=8,target_ms=1000,...`: the defaults, with the values given. `None` for an unknown key or a value that
    /// isn't a number.
    pub fn parse(text: &str) -> Option<Self> {
        let mut profile = Self::default();
        for pair in text.split(',').map(str::trim).filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=')?;
            let value: f64 = value.trim().parse().ok().filter(|v: &f64| v.is_finite() && *v >= 0.0)?;
            match key.trim() {
                "nodes" if value >= 1.0 => profile.nodes = value as usize,
                "threads" if value >= 1.0 => profile.threads = value as usize,
                "threads_here" if value >= 1.0 => profile.threads_here = value as usize,
                "scan_mbps" if value > 0.0 => profile.scan_bytes_per_second = value * 1e6,
                "remote_mbps" if value > 0.0 => profile.remote_scan_bytes_per_second = value * 1e6,
                "storage_mbps" if value > 0.0 => profile.storage_bytes_per_second = value * 1e6,
                "cpu_mrows" if value > 0.0 => profile.rows_per_second = value * 1e6,
                "scan_group_mvalues" if value > 0.0 => profile.scan_grouped_values_per_second = value * 1e6,
                "group_mrows" if value > 0.0 => profile.sent_groups_per_second = value * 1e6,
                "net_mbps" if value > 0.0 => profile.network_bytes_per_second = value * 1e6,
                "memory_mb" => {
                    profile.memory_bytes = value * 1e6;
                    profile.memory_here = value * 1e6;
                }
                "memory_here_mb" => profile.memory_here = value * 1e6,
                "spill_mbps" if value > 0.0 => profile.spill_bytes_per_second = value * 1e6,
                "overhead_ms" => profile.overhead_seconds = value / 1e3,
                "target_ms" => profile.target_seconds = value / 1e3,
                "alpha" => profile.alpha = value,
                "price" => profile.price_per_hour = value,
                _ => return None,
            }
        }
        Some(profile)
    }

    /// The memory limit of each of `nodes` nodes.
    fn limit(&self, nodes: usize) -> f64 {
        if nodes > 1 { self.memory_bytes } else { self.memory_here }
    }

    /// The time that `spilled` bytes take on each of `nodes` nodes, written and read again.
    fn spill_seconds(&self, nodes: usize, spilled: f64) -> f64 {
        let spills = if nodes > 1 { self.spills } else { self.spills_here };
        match spills {
            _ if spilled == 0.0 => 0.0,
            true => 2.0 * spilled / self.spill_bytes_per_second,
            false => f64::INFINITY,
        }
    }
}

thread_local! {
    /// a test's profile, which wins over the environment's: `Some(None)` turns the cost model off
    static OVERRIDE: RefCell<Option<Option<ClusterProfile>>> = const { RefCell::new(None) };
    /// the last choice made on this thread, which `EXPLAIN` shows
    static LAST: RefCell<Option<Choice>> = const { RefCell::new(None) };
}

/// The profile the cost model plans with, if it is on: a test's ([`with_cluster_profile`]), or the environment's
/// ([`COST_MODEL_VARIABLE`]).
pub fn cluster_profile() -> Option<ClusterProfile> {
    static FROM_ENVIRONMENT: OnceLock<Option<ClusterProfile>> = OnceLock::new();
    OVERRIDE.with(|o| *o.borrow()).unwrap_or_else(|| {
        *FROM_ENVIRONMENT.get_or_init(|| {
            std::env::var(COST_MODEL_VARIABLE)
                .ok()
                .and_then(|text| ClusterProfile::parse(&text))
        })
    })
}

/// Runs `f` with the cost model planning with `profile` on this thread (off with `None`), whatever the environment
/// says.
pub fn with_cluster_profile<T>(profile: Option<ClusterProfile>, f: impl FnOnce() -> T) -> T {
    let before = OVERRIDE.with(|o| o.borrow_mut().replace(profile));
    let result = f();
    OVERRIDE.with(|o| *o.borrow_mut() = before);
    result
}

/// Why a query runs on the nodes it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// one node meets the target
    OneNode,
    /// the fewest nodes that meet the target
    Target,
    /// no number of nodes meets the target: as many as still pay for themselves
    BestEffort,
    /// more nodes would pay, but the cluster's workers cannot run the plan (it reads a table, say)
    OnlyHere,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Self::OneNode => "one node meets the target",
            Self::Target => "fewest nodes that meet the target",
            Self::BestEffort => "target out of reach: nodes while each pays",
            Self::OnlyHere => "the workers cannot run this query",
        }
    }
}

/// What the plan takes on N nodes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    pub nodes: usize,
    pub seconds: f64,
    /// in the profile's price
    pub cost: f64,
    /// the largest hash table or sort on one node
    pub memory_bytes: f64,
    /// what goes through files on one node, as it does not fit in the memory limit
    pub spilled_bytes: f64,
    /// the bytes the exchanges send over the network
    pub exchanged_bytes: f64,
    /// what the time is made of, which the `cluster_rates` example fits the rates to
    pub work: Work,
}

/// The cost model's choice for a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub nodes: usize,
    pub reason: Reason,
    /// the memory limits it planned with: this process's, and that of the nodes
    pub memory_here: f64,
    pub memory_bytes: f64,
    /// the estimates of each N it looked at, from 1
    pub estimates: Vec<Estimate>,
}

/// The last choice the cost model made on this thread, which it forgets.
pub fn take_last_choice() -> Option<Choice> {
    LAST.with(|last| last.borrow_mut().take())
}

/// The nodes `plan` runs on, with `profile`, and `plan` with the exchanges for them: as it is on one node. Its
/// operators should have estimates ([`crate::optimizer::join_order::stamp_estimates`]). `takes` says whether the nodes
/// can run the plan for them; where they can't, it stays on one.
pub fn plan_nodes(
    plan: LogicalOperator,
    profile: &ClusterProfile,
    takes: impl FnOnce(&LogicalOperator) -> bool,
) -> (LogicalOperator, Choice) {
    // every node holds all of a broadcast build side, which more nodes don't make smaller: one that a node can't hold is
    // partitioned
    let strategy = JoinStrategy::Cap(BROADCAST_CAP_BYTES.min((profile.memory_bytes / MEMORY_OF_A_BYTE_HELD) as u64));
    let one = estimate(&plan, 1, profile);
    let mut estimates = vec![one];
    let meets = |e: &Estimate| e.seconds <= profile.target_seconds;
    let mut plans = vec![None];
    if !meets(&one) {
        for nodes in 2..=profile.nodes {
            let distributed = distribute_with(plan.clone(), nodes, strategy);
            estimates.push(estimate(&distributed, nodes, profile));
            plans.push(Some(distributed));
            if meets(estimates.last().expect("pushed")) {
                break;
            }
        }
    }
    let (mut at, mut reason) = choose(&estimates, profile);
    if let Some(distributed) = &plans[at]
        && !takes(distributed)
    {
        (at, reason) = (0, Reason::OnlyHere);
    }
    let choice = Choice {
        nodes: estimates[at].nodes,
        reason,
        memory_here: profile.memory_here,
        memory_bytes: profile.memory_bytes,
        estimates,
    };
    LAST.with(|last| *last.borrow_mut() = Some(choice.clone()));
    let plan = plans.swap_remove(at).unwrap_or(plan);
    (plan, choice)
}

/// Which of `estimates` (for 1, 2, ... nodes) to take, and why.
pub fn choose(estimates: &[Estimate], profile: &ClusterProfile) -> (usize, Reason) {
    let meets = |e: &Estimate| e.seconds <= profile.target_seconds;
    if meets(&estimates[0]) {
        return (0, Reason::OneNode);
    }
    if let Some(at) = estimates.iter().position(meets) {
        return (at, Reason::Target);
    }
    // from the fewest nodes that can run the query, more while one more is worth it
    let runs = |e: &Estimate| e.seconds.is_finite();
    let mut at = estimates.iter().position(runs).unwrap_or(estimates.len() - 1);
    // (several at once where one alone doesn't: the second node can cost more than it brings, as an aggregate then
    // has two phases)
    let pays = |from: usize, to: usize| {
        let speedup = estimates[from].seconds / estimates[to].seconds - 1.0;
        speedup > 0.0 && speedup >= profile.alpha * (to - from) as f64
    };
    while let Some(next) = (at + 1..estimates.len()).find(|&next| pays(at, next)) {
        at = next;
    }
    (at, Reason::BestEffort)
}

/// What `plan`, with the exchanges for `nodes` nodes (none for one), takes.
pub fn estimate(plan: &LogicalOperator, nodes: usize, profile: &ClusterProfile) -> Estimate {
    let mut work = Work::default();
    walk(plan, nodes as f64, false, profile.limit(nodes), &mut work);
    let n = nodes as f64;
    let threads = if nodes > 1 {
        profile.threads
    } else {
        profile.threads_here
    } as f64;
    let (scan, cpu) = (
        profile.scan_bytes_per_second * threads,
        profile.rows_per_second * threads,
    );
    let remote =
        (profile.remote_scan_bytes_per_second * threads).min(profile.storage_bytes_per_second * WIDTH_OF_A_BYTE_READ);
    let split = SERIAL_SHARE + (1.0 - SERIAL_SHARE) / n;
    let mut seconds =
        (work.serial_scan + split * work.split_scan) / scan + (work.serial_rows + split * work.split_rows) / cpu;
    seconds += (work.serial_remote + split * work.split_remote) / remote;
    seconds += (work.serial_grouped + split * work.split_grouped) / (profile.scan_grouped_values_per_second * threads);
    if nodes > 1 {
        seconds += work.exchanged / (n * profile.network_bytes_per_second) + profile.overhead_seconds;
        seconds += work.sent_groups / (n * threads * profile.sent_groups_per_second);
    }
    seconds += profile.spill_seconds(nodes, work.spilled);
    Estimate {
        nodes,
        seconds,
        cost: n * profile.price_per_hour * seconds / 3600.0,
        memory_bytes: work.memory,
        spilled_bytes: work.spilled,
        exchanged_bytes: work.exchanged,
        work,
    }
}

/// What a plan has to do: the bytes its scans read and the rows its operators take, in one place (`serial`) and split
/// over the nodes, the bytes sent, the most memory a node holds at once, and what it spills.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Work {
    pub serial_scan: f64,
    pub split_scan: f64,
    /// of files of a remote store, which are not in the two above
    pub serial_remote: f64,
    pub split_remote: f64,
    pub serial_rows: f64,
    pub split_rows: f64,
    /// the values that Parquet scans group or add up themselves
    pub serial_grouped: f64,
    pub split_grouped: f64,
    pub exchanged: f64,
    /// the groups that aggregates make of rows a hash exchange sent
    pub sent_groups: f64,
    pub memory: f64,
    pub spilled: f64,
}

/// The most groups with which a Parquet scan is taken to work out an aggregate itself: the most combinations of the
/// entries of its dictionaries that it does so for. Files whose columns are no dictionaries have no counts of their
/// values, so that the estimate is about as many groups as rows.
const MOST_SCAN_GROUPS: f64 = 65536.0;

fn rows(op: &LogicalOperator) -> f64 {
    op.estimate.unwrap_or(0) as f64
}

/// Adds what `op` and the operators below it take to `work`, and returns whether `op` runs split, one copy on each of
/// `nodes` nodes, which have `limit` bytes of memory each; `split_scan` says that `op` is the scan of a split scan.
fn walk(op: &LogicalOperator, nodes: f64, split_scan: bool, limit: f64, work: &mut Work) -> bool {
    let in_scan = scan_groups(op).filter(|_| {
        op.estimate
            .is_some_and(|groups| groups as f64 / nodes <= MOST_SCAN_GROUPS)
    });
    if let Some(found) = in_scan {
        return walk_scan_groups(op, &found, work);
    }
    let children: Vec<bool> = op
        .children
        .iter()
        .map(|child| walk(child, nodes, matches!(op.kind, K::ScanSplit { .. }), limit, work))
        .collect();
    let split = match &op.kind {
        K::ScanSplit { .. } => return true,
        K::Exchange { partitioning, .. } => {
            let bytes = op.children.first().map_or(0, estimated_bytes) as f64;
            let (sent, split) = match partitioning {
                ExchangePartitioning::Broadcast => {
                    // every node takes in all of its rows, not its share
                    work.split_rows += op.children.first().map_or(0.0, rows) * nodes;
                    (bytes * (nodes - 1.0), true)
                }
                ExchangePartitioning::Gather => (bytes * (nodes - 1.0) / nodes, false),
                ExchangePartitioning::Hash(_) | ExchangePartitioning::RoundRobin => {
                    (bytes * (nodes - 1.0) / nodes, true)
                }
            };
            work.exchanged += sent;
            return split;
        }
        _ if op.children.is_empty() => {
            let bytes = estimated_bytes(op) as f64;
            let remote = scanned_paths(op).first().is_some_and(|path| is_remote(path));
            *match (split_scan, remote) {
                (true, true) => &mut work.split_remote,
                (true, false) => &mut work.split_scan,
                (false, true) => &mut work.serial_remote,
                (false, false) => &mut work.serial_scan,
            } += bytes;
            split_scan
        }
        _ => children.iter().any(|&split| split),
    };
    if split {
        work.split_rows += rows(op);
    } else {
        work.serial_rows += rows(op);
    }
    if matches!(op.kind, K::Aggregate { .. })
        && matches!(
            op.children.first().map(|child| &child.kind),
            Some(K::Exchange {
                partitioning: ExchangePartitioning::Hash(_),
                ..
            })
        )
    {
        work.sent_groups += rows(op);
    }
    // what a node holds at once: a hash join's build side, an aggregate's groups, a sort's rows; split, each node
    // holds its share, but every node holds all of a broadcast build side
    let share = |at: usize| {
        if children.get(at).copied().unwrap_or(false) {
            nodes
        } else {
            1.0
        }
    };
    // and what the operator takes in, which goes through files where it does not fit
    let (held, taken) = match &op.kind {
        K::Join { .. } | K::MarkJoin { .. } if op.children.len() == 2 => {
            let right = &op.children[1];
            let broadcast = matches!(
                right.kind,
                K::Exchange {
                    partitioning: ExchangePartitioning::Broadcast,
                    ..
                }
            );
            let bytes = estimated_bytes(right) as f64;
            let build = if broadcast { bytes } else { bytes / share(1) };
            (build, build + estimated_bytes(&op.children[0]) as f64 / share(0))
        }
        // (of an aggregate its groups, as rows of the same group are put together before they are written)
        K::Aggregate { .. } | K::Order { .. } => {
            let bytes = estimated_bytes(op) as f64 / share(0);
            (bytes, bytes)
        }
        _ => (0.0, 0.0),
    };
    let memory = held * MEMORY_OF_A_BYTE_HELD;
    work.memory = work.memory.max(memory);
    if memory > limit {
        work.spilled += taken;
    }
    split
}

/// [`walk`] of the aggregate `op` that the scan below it works out by group: the operators between the two get a few rows
/// of each row group. Its groups are too few to matter for the memory.
fn walk_scan_groups(op: &LogicalOperator, found: &ScanGroups, work: &mut Work) -> bool {
    let mut split = false;
    let mut below = op;
    while let Some(child) = below.children.first() {
        split |= matches!(below.kind, K::ScanSplit { .. });
        below = child;
    }
    let values = rows(found.scan) * (found.groups.len() + found.values.len()) as f64;
    // the files of a remote store have to come here all the same
    let remote = if scanned_paths(found.scan).first().is_some_and(|path| is_remote(path)) {
        estimated_bytes(found.scan) as f64
    } else {
        0.0
    };
    if split {
        work.split_grouped += values;
        work.split_remote += remote;
        work.split_rows += rows(op);
    } else {
        work.serial_grouped += values;
        work.serial_remote += remote;
        work.serial_rows += rows(op);
    }
    split
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(nodes: usize, seconds: f64) -> Estimate {
        Estimate {
            nodes,
            seconds,
            cost: 0.0,
            memory_bytes: 0.0,
            spilled_bytes: 0.0,
            exchanged_bytes: 0.0,
            work: Work::default(),
        }
    }

    #[test]
    fn parses_a_profile() {
        let profile = ClusterProfile::parse("nodes=4, target_ms=250,net_mbps=3000").unwrap();
        assert_eq!(profile.nodes, 4);
        assert_eq!(profile.target_seconds, 0.25);
        assert_eq!(profile.network_bytes_per_second, 3e9);
        assert_eq!(profile.rows_per_second, ClusterProfile::default().rows_per_second);
        let far = ClusterProfile::parse("remote_mbps=150,storage_mbps=500").unwrap();
        assert_eq!(far.remote_scan_bytes_per_second, 150e6);
        assert_eq!(far.storage_bytes_per_second, 500e6);
        assert_eq!(
            far.scan_bytes_per_second,
            ClusterProfile::default().scan_bytes_per_second
        );
        assert_eq!(ClusterProfile::parse(""), Some(ClusterProfile::default()));
        assert_eq!(ClusterProfile::parse("nodes=0"), None);
        assert_eq!(ClusterProfile::parse("speed=3"), None);
        assert_eq!(ClusterProfile::parse("nodes=x"), None);
    }

    #[test]
    fn chooses_the_fewest_nodes_that_meet_the_target() {
        let profile = ClusterProfile {
            target_seconds: 1.0,
            alpha: 0.1,
            ..ClusterProfile::default()
        };
        assert_eq!(choose(&[at(1, 0.5)], &profile), (0, Reason::OneNode));
        assert_eq!(
            choose(&[at(1, 4.0), at(2, 2.1), at(3, 0.9)], &profile),
            (2, Reason::Target)
        );
        // out of reach: 2 is 25% faster than 1, 3 only 5% faster than 2
        assert_eq!(
            choose(&[at(1, 5.0), at(2, 4.0), at(3, 3.8)], &profile),
            (1, Reason::BestEffort)
        );
        // out of reach: the second node alone costs more than it brings, but with a third they pay for both
        assert_eq!(
            choose(&[at(1, 9.0), at(2, 9.5), at(3, 6.5)], &profile),
            (2, Reason::BestEffort)
        );
        assert_eq!(
            choose(&[at(1, 9.0), at(2, 9.5), at(3, 8.0)], &profile),
            (0, Reason::BestEffort)
        );
        // only 3 nodes can run it, or none can by the estimate: then as many as there are
        let never = f64::INFINITY;
        assert_eq!(
            choose(&[at(1, never), at(2, never), at(3, 3.9)], &profile),
            (2, Reason::BestEffort)
        );
        assert_eq!(choose(&[at(1, never), at(2, never)], &profile), (1, Reason::BestEffort));
    }

    #[test]
    fn memory_beyond_the_limit_takes_time() {
        let profile = ClusterProfile {
            memory_bytes: 1e9,
            memory_here: 4e9,
            spill_bytes_per_second: 1e9,
            ..ClusterProfile::default()
        };
        // nodes have the limit of the one with the least, this process its own
        assert_eq!((profile.limit(1), profile.limit(2)), (4e9, 1e9));
        assert_eq!(profile.spill_seconds(1, 0.0), 0.0);
        assert_eq!(profile.spill_seconds(1, 3e9), 6.0);
        // with nowhere to spill to there is no such plan, but one that fits is as good as ever
        let nowhere = ClusterProfile {
            spills_here: false,
            ..profile
        };
        assert_eq!(nowhere.spill_seconds(1, 0.0), 0.0);
        assert_eq!(nowhere.spill_seconds(1, 3e9), f64::INFINITY);
        assert_eq!(nowhere.spill_seconds(2, 3e9), 6.0);
    }
}
