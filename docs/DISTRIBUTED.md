# Distributed queries: design draft ("Level 3")

Status, 2026-12-23: PintailDB runs queries on worker processes (experimental): `pintaildb-server` is the coordinator, and
workers run the parts of a query over Parquet, CSV and JSON files that the cost model expects to be worth it. §10 says how
far each phase is, §7 how the cluster works, and §14 what was done and measured, in order. What no section calls built is
still a plan. On two machines with 1 Gbit/s between them, TPC-H at SF5 was slower than on the faster one alone (§14).

The design was written on 2026-12-08, before any of it was built. It was revised twice the same day: after a survey of about 25
distributed engines (Spark, Flink, Daft, Ray Data, Trino, Prestissimo/Velox, Impala, Greenplum, StarRocks,
Doris, ClickHouse, CockroachDB, Ballista, datafusion-distributed, Databend, Polars Cloud, Sail, Snowflake,
BigQuery/Dremel, Redshift, Polaris, MotherDuck, smallpond), and after a survey of research papers on
performance, resource use and cost. The main sources are in §13. Figures marked *(unverified)* come from
abstracts, summaries or vendors and need checking before anything depends on them.

`PINTAILDB_SERVER_DESIGN.md` §9 says distributed queries are not planned and that nothing in the server
design blocks a coordinator built on top later. This document says what that coordinator, and the engine
changes under it, would be.

## 1. Goal

Run one query across several processes, on one machine or many, for joins, aggregations and ETL whose
working set is larger than one node's memory and local disk, or that need a latency one node can't give.

The levels of the cloud plan:

- **Level 1:** `pintaildb-server`, one process, many clients (`PINTAILDB_SERVER_DESIGN.md`). Built.
- **Level 2:** data on object storage (`OBJECT_STORAGE_DESIGN.md`). Built.
- **Level 2b:** many users at once: several `pintaildb-server` instances over the same object storage, a
  router in front, a result cache (§11). Needs none of Level 3.
- **Level 3:** one query runs across several workers. This document.

### 1.1 When distribution pays

With a fast engine, a cluster is the expensive way to get speed. The cheap gains come from bytes never
read or shipped, and from running each query on the fewest, largest nodes that meet its latency target.

Evidence:

- **Most queries are small.** More than 95% of databases are under 1 TB and more than 95% of queries touch
  under 10 GB (MotherDuck, CIDR 2024). In half of Redshift clusters, 80% of queries exactly repeat earlier
  ones (Redset, VLDB 2024).
- **Cost per query rises with node count.** Each added node adds an exchange phase and Amdahl losses; in
  steady state a full instance never costs more than its smaller slices (Leis & Kuschewski, PVLDB 2021).
  Their model: scanning 1 TB from S3 on one 100 Gbit c5n.18xlarge takes about 100 s and costs about $0.11
  (2020 prices), against $5 on Athena. A badly chosen instance type costs more than 4× the optimum;
  network-rich c5n was never more than 1.26× off. Small instances lose their burst network bandwidth after
  about 45 minutes (Durner et al., PVLDB 2023).
- **Scale up first.** The C++ baseline's external hash aggregation ran a 50 GB group-by on a 16 GB laptop
  1.1–31× slower than on a 64-core server, and Spark on that server was slower than the laptop on the worst
  query (264 s vs 603 s). Many published distributed systems never beat one good thread (McSherry et al.,
  "COST", HotOS 2015).
- **A fast engine is network-bound.** Spark ingests under 1 Gbit/s per core, so network barely mattered to
  it (Ousterhout, NSDI 2015; Trivedi, HotCloud 2016). Distributing HyPer, the source of our morsel-driven
  design, over Gigabit Ethernet made TPC-H SF100 6× slower than one server; with RDMA and network scheduling
  it reached 3.5× on six servers (Rödiger et al., VLDB 2016). PintailDB is in HyPer's class: its shuffles
  will be network-bound on 10–25 Gbit cloud links.
- **Sizing each query pays.** AutoExecutor used 48% fewer executor-seconds than Spark's dynamic allocation
  for under 5% slowdown; Redshift's per-query sizing reports up to 8× better price.
- **Engines that keep each node efficient do win on large data:** datafusion-distributed, 12 nodes, TPC-H
  SF100 on S3: 42 s, against Trino 93 s and Spark 261 s (its README).

So concurrency (Level 2b) comes first, and in Level 3 **distribution is a cost decision made per query**:

- For N = 1..k nodes of the configured instance type, estimate
  `cost(N) = N × price × (scan time + exchange time + CPU time ÷ (N × 0.95))`.
- Distribute only if N = 1 misses the latency target, or memory and spill pressure exceed local NVMe.
- Pick the smallest N within the target, stopping when the marginal speedup of one more node falls below
  a cost/latency setting α (as Redshift's sizing does).
- Keep runtime against N per query fingerprint (normalized plan hash), since most queries repeat, and
  refine the estimate from it.
- Default instances: network-rich families (c5n/c6in/c7gn class) with local NVMe.
- A "relaxed" priority class waits for free workers instead of growing the cluster (PixelsDB: 65.5% lower
  resource cost).
- No serverless (cloud function) execution mode: functions cost 3–10× more per unit of compute than VMs
  (Cackle, SIGMOD 2023), and a Lambda-based engine beats a provisioned warehouse only when 1 TB queries
  arrive more than 30–60 s apart (Starling, SIGMOD 2020).

## 2. Principle: one engine, two modes

Single-process and distributed are the same code. Every engine in the survey that distributes well keeps
one efficient local engine per node and adds four thin layers: a planner pass that inserts exchanges, a
fragment format, an exchange transport, and a coordinator (Daft Flotilla, Doris, Polaris, Prestissimo,
datafusion-distributed). Spark `local[*]` and Flink's MiniCluster, which run the distributed machinery
in one process, pay for shuffle and serialization even on one machine; we don't.

```
SQL → parser → binder → optimizer → physical plan
                                       │
                 ┌─────────────────────┴─────────────────────┐
        single-process (today)                   distributed (added)
        run the plan as it is              distributed planner inserts
        on the local thread pool           exchanges, cuts the plan into
                                           fragments; workers run each
                                           fragment with the SAME executor
```

A fragment is a set of local pipelines whose first source or last sink is an exchange. Inside a node the
morsel scheduler stays in charge of the cores; the cluster schedules coarse fragments, with one worker
process per node owning all its cores (Daft Flotilla replaced Spark-style one-task-per-core with this).

Shared by both modes: parser, binder, catalog, functions, optimizer, physical operators, pipelines, hash
tables, sort, Parquet reader, storage, file systems. Added for distributed mode only: the distributed
planner pass (§4), exchange operators and transport (§5), fragment serialization (§3), the cluster runtime
(§7).

Rules:

1. **Single mode pays nothing.** No exchanges, no serialization, no extra copies without a cluster.
   Exchanges inside a node stay the in-process pipeline machinery, never a loopback network exchange.
   TPC-H timings against the C++ baseline must not change.
2. **Small queries stay single** in cluster mode (§1.1).
3. **No process-wide state in the engine.** Workers and tests run several engine instances in one
   process; function registry, buffer pool and settings belong to an instance. Known cases to fix:
   the process-wide `RANDOM_STATE` in `function/generic.rs` and the optimizer's thread-local state in
   `optimizer/unused_columns.rs`. Phase 0 audits the rest.
4. **Same results in both modes.** The SQL logic tests run in three modes (§9).
5. **Behaviour one mode lacks fails clearly.** For example, writes to a local `.pintaildb` file are refused
   in cluster mode with an error, not run differently.
6. **Measure against ourselves at equal cost.** Every distributed result is reported against single-node
   PintailDB in node-seconds and dollars, not only against other engines (McSherry's COST).

## 3. Fragments: serialized logical subtrees

Workers receive **optimized logical fragments** and plan them physically themselves, as Polars Cloud and
Polaris do (Polaris even re-optimizes each task with fresh statistics). Physical operator structs then
carry no serialization code, and workers resolve functions against their own registry.

- Format: a native one, `planner/fragment.rs` (phase 698). The plan is written whole through serde derives on
  the logical plan and its expressions, in postcard; workers run the same build (the capability check below), so
  the layout needs no field ids, only a header with a version. What points at the state of a process is written by
  name and found again when read: a table by catalog, schema and name through the reader's lookup; a scalar function
  by its overload in the registry of built-in functions (or a resolver an upper layer registers, as the optimizer
  does for compressed materialization's functions), its types resolved again and checked; `+`, `-`, `*` and `%` of
  DECIMALs by their resolved types and whether they check for overflow, as those types resolve to others when resolved
  again (phase 779: before, no query with `price * (1 - discount)` could go to workers); a function that a binder
  made for its arguments (`struct_extract` of a key, `date_part` of a constant part, `list_sort` with its options,
  `finalize` of a state, ...) by its name, bound again by its binder with the children read, and checked to give the
  same callback, name and types (phase 719); an AGGREGATE_STATE type with its overload and result, which storage
  leaves for the catalog to bind again (a state nested in another type is not written yet); a Parquet, CSV or JSON
  scan with its options, its columns and filters, and its files as the files found so far and the patterns still to
  list, which the worker lists as it is asked (phase 726; a glob part way through a remote listing is not written,
  nor a CSV scan that stores rejects, which writes to the catalog). What a scan found of its files at bind (Parquet
  footers and statistics, the bytes CSV sniffing read) is not written: a worker finds its own, and verification gives
  the plan read back those of the plan it replaces, so it reads the files no more often; an unchecked operator
  that statistics chose by name; rows that operators share (a materialized CTE and its references, a delim join
  and its gets) by an id in the fragment. Aggregates are plain data and are written whole. The C++ baseline's
  format of `storage/serialization/plan.rs` (what `json_serialize_plan` writes) was planned first, but it drops
  much of a PintailDB plan (file reader options, column selections, the optimizer's choices) and has no reader;
  it stays for `json_serialize_plan`. What has no form yet fails the write with an error that names it: writes and DDL, subquery and sequence expressions, parameters, runtime join filters, user-defined
  functions, functions bound to client state, and functions whose binder does not give them back from their
  children (`variant_extract`, `variant_comparator`, `stats`, the JSON functions, ...). The distributed plan fails with that error, never a
  silent fallback.
- Fragment envelope: the logical subtree, the exchange contract (§5: partitioning, keys, order), and the
  split parameters (which files or row groups this task scans). Built in phase 733 (`planner/envelope.rs`):
  `cut` cuts the plan below a gather at its exchanges into fragments, a copy for each partition of the split
  exchanges and scans at a fragment's frontier, each exchange a placeholder (exchange, partition, columns) in the
  fragments that read it. An envelope is one copy: its build, its fragment and copy, the `ExchangeContract` of the
  exchange it writes (partitioning with its keys, partitions, producers, columns), and its plan, whose placeholders
  and split scans read that copy's partition (so the split parameters are the copy and the number of copies; order
  in the contract waits for a gather that merges sorted runs). The physical planner of one process
  (`execution/exchange/plan.rs`) now runs the envelopes of the cut, binding their placeholders to its transport, the
  path a worker will take. A gather in the middle of a region (below a scalar subquery's one row, or an input of a
  join that runs in one place) is cut too since phase 852: an exchange of one partition, read by the region's one copy.
  Not where what one of them gathers reads rows or filters that operators share (a delim join's right side, a CTE):
  it starts its fragments when it runs, after what is above it has its rows, as fragments that start at once would
  not; that needs the coordinator's stages (phase 4). Where the workers cannot run such a cut, the plan is cut above
  its gathers, so that they still run what those gather. A fragment that ends before it has read all of its
  partition leaves the exchange: what comes for it is dropped, so that its producers end too. With verification on, each cut's envelopes are
  written and read back and the read ones run, all or none: none where one cannot be written, or where fragments
  share rows with each other or with the plan around the cut (a CTE buffer across an exchange, a delim join above
  the gather and its gets below), which separate workers could not. Fragments that only read such rows go to workers
  all the same since phase 852 (`write_with_rows`): the gather writes their envelopes when it runs, by when the rows
  are there, each with the rows it reads. Where those are more than 2^20 values, or the envelopes more than 32 MiB,
  the cut runs in the coordinator's process, which has planned it too.
- The worker's physical planner may choose differently from the coordinator. That is fine except where
  partitioning or order is part of the exchange contract, so the contract is stated on the exchange
  operator, never inferred.
- **Protobuf** (prost, already in `pintaildb-server`) only for control-plane RPC messages. **Substrait**
  only at the front door, for interop; it is a logical format with few physical operators and deep plans
  hit protobuf nesting limits.
- Capability check: workers register with build ID and extension names and versions (through
  `pintaildb-ext-host`); the coordinator refuses to send a fragment a worker can't run. Prestissimo's
  experience is that this check is what prevents coordinator–worker skew. Built in phase 733: `Capabilities`
  (build, extensions) and `check`, which reads only an envelope's header (its build comes first), so a worker of
  another build refuses an envelope rather than misreading it. The build is `PINTAILDB_BUILD_ID` where a build sets
  it at compile time, else version, target and fragment layout version; extensions are recorded for registration,
  and checked once fragments can hold what extensions add.
- Acceptance: round-trip verification of every optimized plan before execution, and the whole SQL logic corpus
  passing with it on. It is the variable `PINTAILDB_VERIFY_FRAGMENTS` (and `sqllogictest --verify-fragments`), not
  a setting, so that `duckdb_settings()` stays as the C++ baseline's: each plan, once its column bindings are
  resolved, is written, read back, written again to the same bytes, and the plan read back is what runs. A plan
  the format can't hold yet runs as it is and is counted (`--verify-fragments-log`).

## 4. Distributed planner

A rewrite pass after the optimizer, off unless a cluster is configured. It works from a **distribution
property** on every operator: `single`, `hash(keys)`, `broadcast`, `any`, later `bucketed`. Exchanges are
inserted where a required property isn't met (Polaris's enforcers, Impala's two-phase planning), not case
by case. The plan is then cut into fragments at the exchanges. The property also records hash layouts the
data already has, so an enforcer is skipped when the input is already partitioned right.

| Operator | Plan |
|---|---|
| Scan | split into units (files, Parquet row groups, storage row groups), enumerated lazily in batches; zone maps and the page index prune per split |
| Filter, projection | stay in the fragment of their input |
| Aggregate | partial aggregate per worker → shuffle by group key → final aggregate (existing partial/final split), with adaptive pre-aggregation (§4.2). Holistic aggregates (median, quantile, mode, ordered `string_agg`) shuffle raw rows |
| Join | broadcast when the build side is under a cap, otherwise shuffle both sides on the key; the cap is checked at runtime (§4.3). Co-located joins once storage exposes a stable bucket layout (§6) |
| ORDER BY / Top-N | local sort or top-N, merge at the coordinator; splits handed out in min/max order (§4.1). Full sort: range repartition from a sample (Ray uses about 10 sampled rows per output partition) |
| Window | shuffle by PARTITION BY; a window without partition runs on one node |
| DISTINCT, set operations | shuffle by all columns |
| Recursive CTE | one node in version 1 |
| LIMIT | pushed into fragments, applied again at the gather; splits in min/max order where an ORDER BY allows |

Built so far (phase 669): the pass `optimizer/distribute.rs`, run on the plan `create_plan` gets (column bindings
resolved, so exchange keys are positions). The property is `Single` or `Split`, the latter with the columns the rows
are split by, and whether a hash of exactly those columns placed them (a cast between integer types keeps equal values
together but hashes them differently, so a join can't take such a side as it is). Filters, projections and column
selections run where their input is; an aggregate runs in two phases where its aggregates allow, else on a shuffle by
its group columns, else in one place; a hash join with equality keys shuffles both sides on them; everything else
gathers its inputs. Enforcers are skipped where the input is split right already: an aggregate over a join on its
groups, or a join of an aggregate on its groups, adds no exchange. The logical `Exchange` operator carries the
partitioning; physical planning (`execution/exchange/plan.rs`) makes each gather the root of a set of fragments,
copies the region below it once per partition, and binds the split exchanges at its frontier as placeholder
`ExchangeSource`s (§4.4). Phase 671 splits scans of tables, Parquet files and ranges (`ScanSplit`): the region above
the scan runs once for each partition, and each copy (`PhysicalScanSplit`) reads every N-th unit of the scan, a run of
morsels that are the same rows whoever reads them (a row group, or the parts of one). Where the scan can't be split
(CSV, JSON), the first copy reads it whole and the others nothing. Since phase 779 a Parquet scan that reads ahead gives
each copy its share too (`share_source`); before, the first copy read every file whole, so more workers made no query
over Parquet faster. A copy reads the same share on one thread as on several: before, one on a worker of one thread read
the whole scan, and rows counted twice next to workers with more. So an aggregate or a join over a scan needs no round-robin exchange below it. An aggregate whose result
depends on the order of rows (`first`, `last`) reads scans whole before its shuffle, as a shuffle of several
producers interleaves them. Where only filters and projections
sit between split scans and a gather, the scans are read whole instead: the fragments would only add work, and change
the order of rows that a seeded sample or a window without an order depends on. Not split: a scan with a Top-N's or a
join's filter, whose chunks depend on what runs beside it, and any scan of a plan that writes, as each copy sees the
table as it is when that copy starts. Phase 686 adds broadcast joins: a join that keeps no unmatched rows of its
right side (inner, left, semi, anti, mark, single) or a cross product runs once for each partition of its left side,
split however (dealt out in turn where it is in one place), and a broadcast exchange copies all of its right side to
each copy. So joins without equality keys (comparisons, cross products), which ran in one place, run split too. Which
way a join that could run either way goes is the `JoinStrategy` (`PINTAILDB_FORCE_JOIN`): partitioned, broadcast, at
random per join from a seed, or broadcast where the right side's estimated size (rows times row width) is under a cap,
100 MB by default as Trino's. Forced mode chooses at random from seed 0, so the corpus runs both kinds. The cap is
checked on estimates only; checking it again against the build's actual bytes (§4.3) needs the coordinator's phased
scheduling (phase 4). An operator whose expressions the engine never runs on several threads at once (volatile ones, and
correlated subqueries, which run a plan for each row and would share the working tables of their recursive CTEs) runs
in one place, as a scan with such a filter is read whole; and a plan that writes (an insert, `CREATE TABLE AS`, a
`COPY TO`) neither splits scans nor broadcasts joins, as dealing rows out would change the order they are written in.
The MARK join that an IN list of five or more constants becomes ran in one place, with the scan below it, until phase 871:
now each copy has the constants (up to a vector of them, a longer list is broadcast), so that it is a filter like any
other, as in queries 16 and 22 of TPC-H; other MARK joins of this form (an OR of joins) are broadcast under the cap.
Broadcast also found a leak that single mode had: an operator's memory (`OperatorMemory`) went back only when the query
ended, so the joins planned again in each round of a recursive CTE kept every round's build counted; it goes back when
the operator is dropped now. Phase 691 runs a Top-N over split rows in each partition, keeping
`limit + offset` rows, and again over their gather; a LIMIT of a constant number of rows the same way (where only
filters and projections lie between it and its scans, it still reads them whole and gives the scan's first rows).
Splits handed out in min/max order, so that later ones are skipped, need the coordinator (§4.1). A full ORDER BY still
sorts in one place: range repartitioning from a sample is phase 5. The cost model turns the pass on, or forced-exchange
mode. Splits are fixed per copy for now: lazy enumeration and handing splits out as workers ask (§7.1) are not built.

Phase 694 made the plans show what the pass did. The pass plans after the column bindings are resolved, where the
optimizer's estimates no longer find their statistics (a join came out as a cross product, ~18 billion rows), so each
operator's estimate is written into the plan before (`LogicalOperator::estimate`, `join_order::stamp_estimates`); the
pass reads it (the broadcast cap had used the wrong one) and gives what it adds its own: an exchange or a split scan
its input's, a partial aggregate at most its groups in each partition, a Top-N or LIMIT in each partition at most its
rows in each. With forced exchanges the optimized logical plan (`explain_output = 'all'` or `'optimized_only'`) is the
plan after the pass, with its exchanges (`Partitioning`, `Partitions`) and split scans (`Splits`). `EXPLAIN ANALYZE`
and profiles show the sum over all copies of a fragment: the gather registers each copy with the profiler as a copy of
the fragment it shows, and the profiler adds them up (before, a scan showed one split's rows). An exchange sink shows
the rows it sent and the bytes of its encoded frames (`Bytes Sent`, once for each partition of a broadcast).

Phase 695 added the cost model of §1.1 (`optimizer/distribute_cost.rs`). For N from 1 up to the profile's `nodes` it
runs the pass for N and estimates `time(N)` from the written estimates: scan bytes and rows at a node's rates, the
part below a split scan or a hash, round-robin or broadcast exchange `0.2 + 0.8 ÷ N` of it, and what the
exchanges send over the network (`(N − 1) ÷ N` of a hash, round-robin or gather exchange, `N − 1` copies of a
broadcast) at its rate, plus a fixed overhead, and the time an aggregate takes for each group it makes of rows that a hash
exchange sent; `cost(N) = N × price × time(N)`. It also estimates the largest hash
table or sort a node holds, at two bytes of memory for each byte of its rows. An operator that does not fit in the node's
memory limit writes all it takes in to disk (a join both of its sides) and reads it again, which adds its time; a node with nowhere to spill to cannot run such a plan. The limits are those that are set: the session's
`memory_limit` for one node, and for more the least that a worker reported when it registered. A query stays single when
one node meets the latency target; otherwise it takes the fewest nodes that meet it, or, when none does, adds nodes from
the fewest that can run it, one or several at once, while they still speed it up by `alpha` each. Joins run
broadcast under the 100 MB cap, or under the least memory limit of the workers where that is lower. `PINTAILDB_COST_MODEL=nodes=8,target_ms=1000,...`
turns it on (the "nodes" are copies of each fragment in one process until phase 4), and `EXPLAIN` shows a `Cost
Model` node with the choice, the memory limits, and each N's time, memory, bytes spilled and bytes sent above the plan. It found that the
pass did not split an aggregate with a `sum` of integers that statistics had made a `sum_no_overflow`, so such a query
read its scan whole and gained nothing from nodes. Since phase 772 it does: the proof that the sum of all rows fits in 64
bits holds for any of them. A `sum_no_overflow` that a query calls itself still runs in one phase, as it must fail
when a state overflows.

Phase 779 measured the model on a cluster: `examples/cluster_rates.rs` of `pintaildb-server` times TPC-H from Parquet on
1 to N worker processes next to what the model takes each query to do, and `tools/cluster_rates.py` fits the rates and
says what choosing N by them costs against the best N. The first runs showed no speedup from any number of nodes, for
four reasons, all fixed in the phase: 11 of the 22 queries never went to workers, as fragments could not name the
arithmetic of DECIMALs; the first copy of a split Parquet scan read every file whole when it read ahead, as it does by
default; every worker ran its fragments on one thread, as a plan is cut before the query's memory knows its threads
(now on all the worker has, or fewer where the session lowered `threads`); and exchanges between workers held 1 MiB, the
cap of the test modes, rather than those of §5.1, which made query 9 at SF0.3 take 5 times as long on 3 nodes.

With the first three fixed, on the build machine, query 1 at SF1 takes 90, 50, 38 and 30 ms on 1, 2, 3 and 5 nodes of
two threads, query 6 50, 30, 23 and 27, and query 8 150, 89, 73 and 66; joins gain less, and query 9 nothing (the
fourth was then measured on a laptop only: query 9 at SF0.3 on 3 nodes from 533 to 139 ms, against 99 on one). The
rates are now of a thread, times the threads a worker registered with (the fewest of all workers) or, for one node,
those of the session: 1 GB/s of scan, 40 M rows/s, 2 ms to start a run, and a fifth of what runs split that more nodes
don't speed up. With them the median of estimated over measured time is between 0.7 and 1.5 for each number of nodes,
and the N with the least estimated time took 1.07× the time of the best N on average, 1.6× at worst: the goal of 1.25×
holds on average only, and was not checked in node-seconds. Single queries are up to several times off, where the
estimated rows are (query 18: 8 times). What this does not say: the nodes were processes of one busy machine, so the
network's rate is still the assumed 10 Gbit/s, and neither S3, larger data nor TPC-DS were timed.

With the memory limits (above) the model was timed at scale factor 10, from Parquet files on the build machine: one
process on 8 threads and their cores, or two workers with 8 threads and cores each, all with the same limit; median of 3
fresh runs, no network between them. "Expected" is what the model took then, before the rates of 2026-12-29 (below):

| | limit | one process | expected | two workers | expected |
|---|---|---|---|---|---|
| `GROUP BY`, 60M groups | 6000 MB | 1.01 s | 1.26 s | 3.86 s | 3.81 s |
| `GROUP BY`, 60M groups | 1000 MB | 2.25 s | 2.88 s | 2.85 s | 5.49 s |
| `GROUP BY` of a long text | 6000 MB | 4.69 s | 0.93 s | 6.94 s | |
| `GROUP BY` of a long text | 1000 MB | 2.92 s | 3.33 s | 6.15 s | 6.34 s |
| `GROUP BY`, 15M groups | 6000 MB | 0.79 s | 0.65 s | 2.62 s | |
| `GROUP BY`, 1M groups | 6000 MB | 0.36 s | 0.56 s | 0.55 s | |
| `GROUP BY`, 4 groups of two texts | 6000 MB | 0.05 s | 0.68 s | 0.05 s | |
| the same over 20 such files | 6000 MB | 0.81 s | 13.5 s | 0.57 s | 8.1 s |
| `lineitem` join `orders` | 6000 MB | 0.54 s | 0.95 s | 0.78 s | |
| `lineitem` join `orders` | 1000 MB | 0.84 s | 0.95 s | 0.79 s | |

(Without a number, one node met the target of 1 s and the model looked no further.) It takes two nodes for the 20 files,
1.2 billion rows in 4 groups, and one for all others.

The model had expected 1.3 s of two workers for the 60M groups. Rows that were sent have lost the order and the dense keys
that make their groups cheap where they are read, so each group made of them now counts 0.7 µs of a thread. Spilling counts
as 2 GB/s, written and read; the disk writes 2.3 and reads 3.5 GB/s.

The two queries of 4 groups are far faster than expected: the Parquet scan adds up the groups itself, by the entries of
their dictionaries (`aggregate_in_scan` in `execution/mod.rs`), and hands on a row for each group of a row group. The split
scans of workers do so too (§4.2; the two rows were timed again with that). Before, they handed on all rows, and two workers
took 0.79 s and twice the CPU time for the 20 files. They don't halve the time of one process, as they share the machine: one
process on all of its 16 threads takes 0.54 s.

The model knows of this way of the scan now: such an aggregate takes neither the bytes nor the rows of the scan, but the
values of the columns it reads, at 500 million a second and thread (`scan_grouped_values_per_second`). It counts on it where
the plan allows it (`planner/scan_groups.rs`, which the physical plan uses too) and the counts of distinct values in the
first file's footer say that each row group has at most 65,536 combinations of its groups. Files without such counts, whose
columns may have no dictionary, count as rows. The rate is a fixed number, so a query over the same files always gets the
same plan. Measured on the build machine over 300 million rows with 8 threads on 4 cores, it is 550 to 820 million for one
to four texts alone or with numbers of few different values, and 300 to 400 million with one of many (a price, a key); one
thread by itself does 390 to 950 million. So a time can be off by about 1.7 times either way.

For the 20 files the model now expects 0.90 s of one node, which meets the target, so it takes one instead of two (9.7 s and
5.9 s when it counted the rows; the 13.5 s above are of the same query within another). Two workers are a little faster there,
but take more CPU time. Grouped by four texts, the same rows count as 1.64 s and take 0.96 s. The plans of the 22 TPC-H queries
at SF10 stay the same.

**The rates of scans and rows, 2026-12-29.** The engine has become faster since phase 779, so the model expected most queries
to take too long, and took too many nodes. All 22 queries were timed again, from Parquet on the build machine: scale
factors 1 and 10 on 1 to 4 nodes of 2 threads with a core each, twice, and scale factor 10 on 1 and 2 nodes of 8 threads on 4
cores. Queries 17, 20 and 21 don't count, as the coordinator keeps parts of them. A thread now counts for 60 M rows/s and 1.5
GB/s of scan, instead of 40 M and 1 GB/s. "Right" is the N that the model's rule gives with the measured times:

| scale factor 10 | target | right, before | now | node-seconds against the right N, before | now | miss a target they could meet, before | now |
|---|---|---|---|---|---|---|---|
| 2 threads | 1 s | 12 of 19 | 15 | 1.14 to 1.15× | 1.07× | 0 | 0 |
| 2 threads | 0.5 s | 5 | 10 | 1.31 to 1.36× | 1.10 to 1.12× | 1 to 2 | 2 |
| 2 threads | 0.25 s | 4 to 5 | 4 to 5 | 1.53 to 1.62× | 1.33 to 1.39× | 0 | 1 |
| 8 threads | 1 s | 18 | 19 | 1.07× | 1.00× | 0 | 0 |
| 8 threads | 0.5 s | 16 | 18 | 1.16× | 1.07× | 0 | 0 |
| 8 threads | 0.25 s | 12 | 15 | 1.45× | 1.23× | 2 | 1 |

At scale factor 1 one node meets the targets of 0.5 and 1 s for every query, before and now. So the goal of 1.25× holds on average
at 0.5 and 1 s, but not at 0.25 s, nor for each query: at 1 s the worst takes 1.5×. The rates are a compromise. A thread with a
core to itself does more, one of two on a core less: the median of expected over measured time is 1.26 for 2 threads and 0.62
for 8. Higher rates save more node-seconds and miss more targets. What is left is mostly in the estimated rows: query
18 is expected to take 5.8 s on one node and takes 0.85 s, as its groups are estimated at 4 times their number, and a range of
dates counts as 20 % of the rows, whatever it leaves. All nodes shared one machine, its memory and its disk, so none of this
says anything about a network, and 2 nodes of 8 threads gain less there than on two machines.

### 4.1 Pruning and runtime filters (the largest measured gains)

Bytes never read beat every network optimization. Snowflake's min/max metadata skips 99.4% of
micro-partitions across its fleet; join pruning removes about 79% of probe-side partitions, top-k pruning
77%, LIMIT pruning about 70% (Zimmerer et al., SIGMOD 2025). TPC-H prunes only 28.7% even when clustered,
so it badly understates this; evaluate on skewed or real data too (§9).

We already have zone maps, the page index and local min/max and Bloom join filters
(`execution/join_filter.rs`). What is added:

- **Filters prune splits, row groups and pages**, not only rows: build-side min/max and Bloom filters go to
  probe-side split selection on the coordinator and row-group and page selection on workers.
- **Sized from actual build counts.** Under phased scheduling (§7) build sides finish before probes start,
  so filters are sized from the real row count: register-blocked Bloom filters, 8–10 bits per key, one or
  two hash functions; performance is insensitive near that size, so errors do little harm (LIP, PVLDB 2017;
  Lang et al., PVLDB 2019). Filters are chosen by time saved, not false-positive rate.
- **Probed together at the scan, in order of observed selectivity** (LIP: every one of 675 plans of TPC-H
  Q8 faster, 1.2–18×, geomean 4.0×; 5–10× on SSB).
- Broadcast join: the filter goes to the local probe scan and to the coordinator, which prunes splits not
  yet handed out. Partitioned join: the coordinator merges the per-worker filters and sends them back
  (Trino). Scans wait at most a bounded time for filters (Doris: 1,000 ms).
- **Top-k and LIMIT pruning:** for `ORDER BY ... LIMIT`, splits are handed out in min/max order so later
  ones can be skipped.
- **Link speed matters:** a Bloom semi-join almost always pays over TCP, rarely over RDMA (Binnig et al.,
  PVLDB 2016). Filters are on by default; a `network_gbps` setting drops filters with estimated selectivity
  above about 0.8 on fast links.
- **Predicate transfer** next: forward and backward Bloom passes over the whole join graph (Yang et al.,
  CIDR 2024: 3.3× over Bloom join on average, up to 61×; Robust Predicate Transfer, built on the C++ baseline: about
  1.5× geomean and join order within 1.6×, single node). The distributed version reports 3× and 2.7× less
  data exchanged *(unverified)*. Filters travel as small control messages through the multiplexer (§5.3).
- Building and merging filters stays in typed kernels (hot paths work on typed vector data, not per-row `Value`).

Most of §4.1 also speeds up single mode and Level 2b, so it is built before phase 4 (§10).

### 4.2 Adaptive pre-aggregation

Each thread samples its first morsels; when groups ÷ rows exceeds a setting (about 0.8, as DataFusion
uses), the local aggregate is skipped and rows go straight to the shuffle; re-probe periodically. No
coordination needed. Universal practice (DataFusion, Impala, Firebolt), but no paper measures it, so the
threshold is a guess to tune.

Built (`execution/exchange/skip.rs`), for the first step of an aggregate in two steps whose states are small (not the
sketches of `approx_count_distinct`): an operator around the aggregate, which itself stays as it is. The threads of a
fragment share one sample, not one each: the rows whose group hash ends in some zero bits, so that a group is in it with
all its rows or not at all, also where its rows are far apart. It is looked at after half a million rows and then each
time there are twice as many. The step is left out when at least 0.6 of the rows would be left at the end of the fragment,
as the sample and the estimated rows tell: with a million groups the first half million rows hardly combine, but 30
million do. A row that skips the step goes into the exchange as a group of its own, with the state the aggregate would
give for that one row, placed by the hash the sample took. The totals a Parquet scan gives (below) are no rows: they
always go into the step. The rows are still counted; once they combine, the threads
group for the rest of the fragment, and count no more. `PINTAILDB_FORCE_SKIP_GROUPING=1` has every other chunk skip
the step, for tests with forced exchanges. `EXPLAIN ANALYZE` shows the rows that did as `Sent Ungrouped`.

Measured with 60 million rows on two workers of 8 threads each on one machine, always leaving the step out against never:

| Groups | Part of the rows left on each worker, about | Always, s | Never, s |
|---|---|---|---|
| 15 million | 0.43 | 3.45 | 2.87 |
| 26 million | 0.63 | 3.65 | 4.54 |
| 38 million | 0.79 | 3.98 | 4.64 |
| 47 million | 0.88 | 3.99 | 4.42 |

So the limit is 0.6. Where a few groups have many rows and the others one or two (34 million different texts, or nearly
half the rows in one group), the sample expects less to be left than there is, and the step stays, although leaving it out would take
10 to 16% less time. Over a slow link a row that is sent costs more, which the limit does not take into account.

The first step is cheaper still where the Parquet scan can add up the groups itself, by the entries of their dictionaries
(`aggregate_in_scan` in `execution/mod.rs`, [PARQUET_DECODER.md](PARQUET_DECODER.md)): it hands on a row for each group of a
row group, with the totals attached. A split scan does so as a whole one does, since its share is whole row groups and no
exchange lies between it and the first step, which takes the totals into the states it exports. With an exchange, or any
operator but a projection of columns, between the two, the scan gives rows. Once a worker's first step has no room for more
groups, its scan gives rows again from the next row group on, as totals can't spill. The cost model counts such a scan at a
rate of its own (§4).

### 4.3 Join strategy and plan robustness

- The broadcast cap (100 MB default for the static plan, as Trino) is **checked again at runtime against
  the actual build bytes**, which phased scheduling gives for free, switching to partitioned before memory
  runs out (Databricks does this replan in its AQE).
- Search: left-deep or zig-zag trees with a rows × bytes network term. Cardinality errors reach 10^8; with
  hash joins only and runtime-resized hash tables, fewer than 4% of queries end more than 2× from the
  true-cardinality plan, and left-deep or zig-zag loses at most about 2.5× against bushy (Leis et al.,
  PVLDB 2015). Robust operators matter more than cost-model detail.
- **Log estimated vs actual rows and bytes at every exchange** from phase 3. Adaptive execution (§7) and
  any later learned tuning need this telemetry; learned optimizers themselves are deferred (their gains
  need SCOPE-scale recurring jobs).
- Co-partitioning: a join-graph distribution-key advisor later (Redshift: up to 32× less network on real
  workloads).

### 4.4 Also in the planner

- **Placeholder exchanges** (Ballista's `UnresolvedShuffleExec`): a downstream fragment starts from a
  placeholder that is bound to real upstream locations when the task is dispatched, and unbound again for
  a retry (§7).
- **Skew inside a node:** a local rebalancing exchange after a shuffle (Doris's Local Exchange). Across
  nodes: a heavy-hitter sketch per partition at shuffle write, and skew splitting at stage boundaries (§7);
  Flow-Join reports 6.8× on skewed input with no cost otherwise *(unverified)*.
- **Distribute or not, and on how many nodes:** the cost model of §1.1.
- `EXPLAIN` shows fragments, exchanges and their contracts; `EXPLAIN ANALYZE` shows estimated vs actual rows and bytes, also
  of what ran on workers. The coordinator tells the workers that a query is profiled (`Run.profiled`); each measures its
  fragments and sends what every operator did with the answer that its run has ended (`Outcome.reports`, a `PlanReport` for each
  fragment). The coordinator plans one copy of each fragment to show, and adds the reports of all copies to its operators
  (`OperatorProfiler::add_report`): rows, bytes, the files and bytes read. The times of the JSON profile are sums too, over the
  threads of all workers, as they are over the threads of one process. Only a run that went well is counted, so a cut that ran
  again after a lost worker counts once. A query that ends before its workers do (a LIMIT) shows `Rows Below: not counted`
  at the gather. A query that is not profiled measures and sends nothing. Per-node numbers are not shown yet.

## 5. Exchange operators (execution)

The exchange decides latency, recovery and adaptivity at once, so it is the one abstraction to get right
early. A sink/source pair in `execution/`:

- **Shuffle:** hash-repartition rows by key to N receivers.
- **Broadcast:** every receiver gets all rows.
- **Gather:** many to one (final result, merge of sorted runs; keeps insertion order with batch indices).
- **Range repartition:** for distributed sort.

### 5.1 Buffers and protocol

- Each exchange sink writes into an **output buffer** addressed by (query, stage, task, partition,
  sequence number), with a byte cap. Starting numbers from Trino: 32 MB shared sink buffer for hash
  partitions, 200 MB for broadcast, 16 MB per response.
- **Frames:** chunks are packed into **256 KB–1 MB frames per destination** (about 1 MB was optimal for
  columnar transfer, Raasveldt & Mühleisen, PVLDB 2017; Rödiger used 512 KB); 16 MB stays the upper bound.
- **Receiver-driven:** the consumer asks for data from a sequence number (a token) and acknowledges; the
  producer frees acknowledged data. A re-fetch is therefore idempotent, which makes retry trivial.
  Producers slow down as their buffers fill: that is the backpressure.
- **Replay window:** producers keep a short window of acknowledged output in memory or local NVMe, so a
  restarted consumer re-fetches without anything being persisted. Persistence that survives losing a node
  is a cost decision (§7).
- **Streaming by default** (Trino, datafusion-distributed, BigQuery's in-memory tier). The same buffer can
  later spill to the temporary-file manager or persist **without changing the protocol**: that is what task
  retry and adaptive execution need (Dremel: persisted shuffle is the checkpoint that made preemption and
  runtime re-planning possible).
- When a buffer closes it records **bytes and rows per partition**. Adaptive execution needs exactly
  these, so they are in the format from the start.
- **Materialized layout** (only when §7's cost model asks for it): **one data file plus an index per map
  task, clustered by partition**, not one file per partition. Request count, not bytes, sets the price:
  LinkedIn's shuffle blocks averaged tens of KB, and 150 GB of 10 KB blocks took about 4 hours unmerged
  against about 5 minutes merged (Magnet, PVLDB 2020); on S3, reads under about 1 MiB make request cost
  exceed compute cost (Lambada, SIGMOD 2020). So:
  - the reducer count is capped so each (map, reduce) read is at least 1 MiB, targeting 8–16 MiB:
    R ≤ map output ÷ 8 MiB; adjacent partitions are coalesced into one read;
  - a node-level merge (Riffle: up to 10× fewer requests) or push-merge (Magnet) is added only if reads
    remain small;
  - local NVMe first; object storage only for long or preemptible runs.

### 5.2 Pausable pipelines (prerequisite)

A full output buffer must pause the producing pipeline, not block a worker thread; otherwise a few slow
receivers stall the whole morsel pool. MotherDuck had to make the C++ baseline's pipelines pausable for exactly this.
Built in phase 406, in a simpler form than a "sink blocked, reschedule later" result: a sink can ask a
parallel worker to stop at the end of its morsel (`pause_local`); the worker's local state is kept, and the
workers resume once `wait_resume` says the exchange has room. No pool thread waits. Serial sinks block their
own driver thread, which is safe because fragments run on threads of their own (`run_fragments`), never on the
worker pool. Exchange sources wait for frames on that thread too, and the pool's threads share the frames
(`execution/arrivals.rs`): the fragment's thread gives a frame that no pool thread took to one more of them, up to the
query's threads. That one goes on with the frames that are there, and is free again once there are none. The number of
a frame is its batch, so sinks that keep the order of a scan keep that of an exchange. Before, the fragment's thread
did all the work behind an exchange alone. Still planned: true rescheduling, so that a
fragment waiting for input holds no thread at all, which many fragments per node will need, and pausing within a
morsel, since a buffer can overshoot its cap by up to one morsel per thread today.

### 5.3 Transport

The operators talk to an `ExchangeTransport` trait defined in `execution/`; they don't know which
implementation is behind it:

1. **In-memory:** for tests and for running distributed plans inside one process.
2. **Local IPC:** several processes on one machine.
3. **Network:** Arrow Flight (`DoGet`/`DoExchange`) for data, gRPC (tonic) for control.

Each node has **one multiplexer** that batches, serializes and schedules sends for all exchanges of all
queries, instead of every thread holding its own connections (Rödiger et al.: "decoupled exchanges").
That multiplexer is the network implementation of the trait. It lives in `pintaildb-cluster` (§8) and is
passed in, as the crate order requires: `execution` imports nothing above it.

Multiplexer tuning (measured on InfiniBand and RDMA; to be checked on cloud TCP):

- spread send and receive over several cores: a TCP receiver used 1–2 cores at about 2 GB/s, and one core
  can't receive 100 Gbit;
- pin network threads off the interrupt cores and on the NIC's NUMA socket (Rödiger: +44% from pinning,
  half the throughput with interrupts on the wrong socket);
- several Flight streams per peer above 25 Gbit;
- round-robin send order (each node sends to one target at a time: up to +40% on InfiniBand, no gain on
  TCP over InfiniBand) only as an experiment, off by default.

A two-level (grid) exchange with one file per sender (Lambada: 2P√P requests instead of P²; Starling cut
one shuffle's S3 request cost from over $5 to $0.073) is needed only if exchange ever goes through object
storage at hundreds of workers. Worker-to-worker shuffle doesn't need it.

### 5.4 Wire format

**PintailDB's own chunk encoding, carried as opaque bytes in Flight messages**, not Arrow IPC:

- Databend does the same with its own `DataBlock`; Prestissimo even switches to a row format for wide
  shuffles to save memory and network.
- Converting our vectors to Arrow costs most for inline `string_t`, constant and dictionary vectors and
  validity masks, and the Arrow conversion code lives in the top-level `pintaildb` crate
  (`arrow_import.rs`, `arrow_export.rs`), above `execution`: using it here would break the one-way order.
- A versioned **chunk codec in `pintaildb-common/vector`** (where `unsafe` is allowed and Miri-checked).
  Dictionary, constant and later RLE vectors **always travel encoded**, with each dictionary sent once per
  frame (frames come from many producer threads and must stand alone for replay; built in phase 642); that costs almost nothing, and columnar data compresses better than rows with every codec.
- **LZ4 is decided per stream, not always on.** LZ4 wins only on slow links (about 1 Gbit and below) and
  loses on the same machine (Raasveldt & Mühleisen: SF10 lineitem 1.5 s plain vs 4.5 s LZ4 locally, 10.4 s
  vs 4.9 s at 1 Gbit). At about 1.2 GB/s per core, compressing a full 25 Gbit link costs about 2.6 cores
  and a 100 Gbit link about 10, taken from the morsel pool; up to half of Spark's CPU went to decompressing
  and deserializing (Ousterhout). So each stream samples its compression ratio and throughput and
  compresses only when the link is the bottleneck and the ratio is good; never for local IPC. No paper has
  tested such a policy, so its thresholds are measured in phase 2 (built in phase 652). ZSTD as an option for slow links.
- Flight `FlightData` bodies are opaque, so Flight works as framing and transport around our bytes.
  `pintaildb-server` already depends on `arrow-flight`, `tonic` and `arrow-ipc` with lz4/zstd. Published
  Flight throughput is over 2–3 GB/s per stream (one paper reports about 6 GB/s, *unverified*), so 100 Gbit
  needs several streams per peer (§5.3), and the transport won't be the first limit.
- Arrow IPC stays the format at the edge: the final result to Flight SQL clients and any interop.
- Phase 2 benchmarks the codec against Arrow IPC export (no published number exists for this conversion),
  with a decode-throughput gate per core and a compression on/off sweep at simulated 1, 10, 25 and
  100 Gbit.

Operators work on typed vector data; per-row `Value` stays out of the exchange path.

### 5.5 Built so far (phases 406 and 409)

In `crates/pintaildb-core/src/execution/exchange/`:

- `ExchangeTransport` and `InMemoryTransport` (`mod.rs`, `memory.rs`): frames numbered per partition, read by
  sequence number and freed only when acknowledged; push never blocks and returns `false` past the byte cap
  (`DEFAULT_BYTE_CAP` 32 MiB, `DEFAULT_BROADCAST_BYTE_CAP` 200 MiB); rows and bytes per partition; a failure
  wakes both sides, and the first real error is reported rather than its echoes.
- `PhysicalExchangeSink` (hash, broadcast, gather; the high bits of the hash pick the partition) and
  `PhysicalExchangeSource` (`operators.rs`).
- `run_fragments`: fragments on threads of their own, carrying the query's memory, interrupt state, file
  system, time zone and profiler (`FragmentContext`).
- Forced exchanges (`forced.rs`), the test mode of §9: with `PINTAILDB_FORCE_EXCHANGE=N`, a hash aggregate whose
  aggregates give the same in any order runs in two phases (phase 651: N partial copies over a round-robin
  exchange export their states, N final copies over a hash exchange on the groups combine and finalize them, or one
  final copy when there are no groups); any other that groups by columns runs as N copies over a hash exchange on
  its groups, and every hash join as N copies
  over hash exchanges of both sides on its keys; `PhysicalFragmentGather` (`Fragment Gather` in EXPLAIN) hands
  on their rows as they come, through a gather exchange that the copies write into, while the fragments run on a
  thread of their own (phase 636). A query that stops reading fails the exchanges, so the fragments stop. Mark joins and keys of different types are not partitioned, and join filters into scans are
  left out in this mode, as each copy would set them from its own partition.

- Frames and the chunk codec (phase 642, §14): a transport that asks for encoding gets frames of encoded chunks,
  counted against the byte cap at their exact size.

Not built yet: the replay window (frames are acknowledged as soon as they are read). The per-stream choice of LZ4 (§5.4)
is phase 652. The distributed planner of §4 places the exchanges, and between processes the frames go over Flight (§7).

## 6. Storage and catalog

- The `.pintaildb` database file belongs to one machine and has local MVCC, so it is not distributed.
  (MotherDuck's one-writer, many-snapshot-readers storage shows a later path if needed.)
- Version 1 reads shared object storage: Parquet, CSV and JSON on S3, Azure or HTTP(S), through the
  `FileSystem` trait of Level 2. A read-only `ATTACH 's3://...'` database can be scanned the same way,
  split by row group.
- **No S3 Select or Object Lambda pushdown:** AWS closed S3 Select to new customers in July 2024. Pushdown
  goes to the worker that caches the file (§6.3) instead.

### 6.1 Object-store reader

Object storage behaves like a field of slow disks; Durner, Leis & Neumann (PVLDB 2023) give the reader its
parameters. One S3 GET delivers about 25–95 MiB/s (median 55–60), with about 30 ms base latency plus about
20 ms per MiB; in-region GETs are billed per request (about $0.40 per million), not per byte.

- **Coalesce column-chunk ranges into 8–16 MiB GETs**, the cost-throughput optimum: merge small gaps,
  split chunks over 16 MiB, floor about 2 MiB.
- **Requests in flight from the formula, not a constant:**
  `in_flight = throughput × (30 ms + size × 20 ms/MiB) ÷ size`: about 210 at 80 Gbit/s with 16 MiB
  requests (the paper measured 200–250), about 65 at 25 Gbit. Done in part, by measuring instead of the formula, which
  needs the throughput: a scan of remote files doubles the row groups it reads ahead while threads wait for reads and each
  read keeps at least 70% of its rate (`Pace` in `scan_read_ahead.rs`), within the memory for reading ahead.
  When the store asks for fewer requests, it halves them, and adds one at a time again.
- **Hedge slow requests:** re-issue a request past about the p95 first-byte latency; it adds no
  significant cost, and some requests are lost silently.
- Many requests per thread on the async I/O runtime; morsel workers take the downloaded ranges when their
  queue has room. Cache DNS endpoints.
- **Plain HTTP to in-region endpoints as an option:** HTTPS costs more than 2× the CPU of HTTP, and traffic
  inside AWS is already encrypted on the wire. Off by default; a policy decision (§12).
- Budget about 20–25% of cores for retrieval and decode: networking took up to 25% of Umbra's CPU. Their
  io_uring downloader (AnyBlob) gave up to 1.5× the throughput of the AWS SDK per CPU. With it, uncached
  TPC-H SF500 ran 2.42× slower than in memory (geomean); compute-heavy queries showed no overhead.
- File stealing (§6.4) prefers whole large files or large coalesced ranges, since GETs are billed per
  request.

### 6.2 Decode

Decode, not the network, limits Parquet scans: on a 100 Gbit node reading from S3, uncompressed Parquet
scanned at 52.6 Gbit/s, Parquet+Snappy at 33.2 and Parquet+Zstd at 24.8, against 86.2 for BtrBlocks
(SIGMOD 2023). Snappy/Zstd add up to 4.2× scan overhead, and footer parsing grows linearly with the column
count. We read Parquet written by others, so the gains are in the reader:

- keep dictionary pages as dictionary vectors;
- SIMD bit-unpacking into narrow types;
- decode lazily, after page and filter pruning;
- count Snappy/Zstd decompression as CPU when scheduling;
- cache parsed footers and Iceberg manifests on the worker that owns the file.

Files PintailDB writes itself (Iceberg tables, the cache, spilled shuffle): no block compression or LZ4,
dictionaries kept, page index on, 8–16 MiB column chunks, files of hundreds of MB, sorted or clustered on
common filter columns. Lighter encodings (BtrBlocks: 2.2× faster scans and 1.8× cheaper; FastLanes:
decoding 43× faster than Parquet with Snappy or Zstd) are an option later for the cache and spill files,
which nobody else reads.

### 6.3 Cache

- Per-worker DRAM and NVMe cache at byte-range (column chunk) granularity, keyed by (file ID or ETag or
  snapshot, range). Instance NVMe costs about 6× S3 per TB-month, so it is a cache, never the primary store.
- Admission weighted by benefit: bytes and GETs saved per byte cached (FlexPushdownDB: weighted LFU +37%
  over LFU).
- **Pushdown to the cache owner:** the worker that has a file cached runs the filter and projection and
  ships only the reduced batches, instead of a stealing worker downloading the file again (caching plus
  pushdown beat either alone by 2.2×, FlexPushdownDB, PVLDB 2021).
- After a membership change the old owner keeps serving for a grace period.
- Later: a predicate cache of qualifying row ranges per scan predicate, keyed by immutable file ID
  (Redshift: up to 10× on selected queries, *unverified*).
- Snowflake's reported cache hit rates (60–80%) are not confirmed by both readings of the paper.

### 6.4 Catalog, file assignment, writes

- **Shared catalog: an Iceberg REST catalog** (Apache Polaris, Glue, Unity), not one of our own. The
  coordinator holds only cached metadata, so it is stateless and running several coordinators is no
  problem. Iceberg REST **server-side scan planning** (`planTableScan`, `fetchScanTasks`) is a ready-made
  split source: the coordinator fetches file scan tasks and hands them out. Puffin NDV sketches feed the
  cost model.
- **File assignment** (Snowflake): consistent hashing over file names, so each worker's cache keeps
  hitting and a node joining or leaving moves no data; **file stealing** for skew: an idle worker takes
  over a peer's remaining file and reads it from object storage itself, adding no load to the slow peer
  (unless the peer has it cached, §6.3).
- **Writes** (phase 7) follow one pattern everywhere: workers write data files and return their metadata;
  the coordinator makes one optimistic atomic commit (an Iceberg metadata swap through the catalog, or a
  Delta put-if-absent of the next log file, now possible on S3 with conditional writes). Distributed
  `COPY ... TO` with one file set per worker can come earlier. Write layout as in §6.2. Caveat:
  iceberg-rust 0.10 still lists write-conflict validation as in progress; Delta through `delta_kernel`,
  whose `Engine` trait fits our `FileSystem` trait.
- Co-location: once tables expose a stable hash-bucket layout (Iceberg bucket transforms), co-located joins
  skip the shuffle; Redshift KEY distribution, Polaris cells and StarRocks/Doris colocate groups show this
  is the biggest shuffle saver. Learned layouts (qd-tree: 1.6–14× per workload) are a later option.

## 7. Cluster runtime

- Roles: **coordinator** (parse, plan, schedule, gather) and **worker** (run fragments). Every system
  surveyed uses a central coordinator, not gossip. Phase 737 (`execution/exchange/workers.rs`) gives the roles
  their seam: a connection given `Workers` sends each cut it can write as envelope bytes, and a `Worker` checks its
  build, reads it against its own catalog, binds its placeholders to the shared transport and runs it with its own
  memory, file system and the time zone the envelope carries (`SessionSettings`). A cut goes to workers only where
  each of its tables is, in the workers' catalog, the entry the coordinator planned with (not one changed in an open
  transaction); any other cut runs in the coordinator's process. `LocalWorkers` are workers in one process, which get
  nothing of the coordinator's but the bytes; `PINTAILDB_WORKERS=N` (`sqllogictest --workers N`) gives every
  connection N of them. The exchanges of every cut carry a query number of their own, as workers share one transport.
- Membership: workers register with a shared secret, a capability descriptor (§3), cores and memory;
  heartbeats carry per-query memory use. Workers may join mid-query; work is handed out by split, so
  workers need not be identical.

- **Worker processes** (phase 748, `crates/pintaildb-cluster`): `pintaildb-server worker --coordinator ADDRESS`
  registers with the coordinator's `Cluster`, which a connection takes as its `Workers`. Each process serves one Flight
  service. Its actions, with Protobuf bodies, are the control plane: register (a worker of another build is refused),
  heartbeat (each second; a worker silent for 5 s is given up), and run, which carries a worker's share of a cut and is
  answered once that has ended. Its `DoGet` streams are the data plane: the frames of one partition, as the chunk codec
  wrote them, from the process that wrote them to the one that reads them. What a fragment writes stays in its own
  process; a reader opens one stream for each process that writes the exchange, and HTTP/2's window for each stream is
  the backpressure. Copy `i` of every fragment runs on the same worker.
  - **Cancelling** is dropping the run request: the query was interrupted, another worker failed, or the coordinator
    died.
  - **A worker that is lost** (its process ends, or it does not answer for 15 s) ends the run of its cut at once.
    `PhysicalFragmentGather` then opens the cut's exchanges anew and runs all of its fragments again, on the workers
    left that see its files, or that have joined since (`Cluster::members_for`). It does so only if it has handed on
    no row: nothing above it knows of the first run, so it is safe under `INSERT` and `COPY` too, and other cuts keep
    what they have. The statement never runs again, only the cut, which has no effects: the fragment format has no
    writes and no sequences, which run once, in the coordinator's process. A function that gives something else each
    time (`uuid()`) may do so in the second run, as nobody saw what it gave in the first. `random()` is not sent to
    workers, so `setseed` holds. An interrupt or the deadline ends the second run as it does the first. An aggregate,
    a sort or a Top-N on the workers gives its first row late; a query that only filters gives it at once, and fails,
    as its rows would come again in another order. Once per cut, as a query that brings down each worker it runs on
    must not go through the whole cluster. A file server that is down is not a lost worker: its errors have kinds of their
    own, never `Connection`, and end the query at once. (An extension can give an error of that kind; its cut would run
    twice.) Workers often go together, as those of one machine do, so once one is lost the coordinator asks the others
    whether they are there, and gives up those that do not answer. With no worker left that can run the cut
    (`Ran::Nowhere`, also when all were gone before its first run), the coordinator reads the envelopes itself and runs
    all of its fragments in its own process (`run_here`): with the query's memory limit, threads, deadline and
    interrupt, and with the files and credentials of its session rather than signed URLs. A query that brought down
    two workers in turn fails, and is not tried in the server's process. One that brings down all of them in its first run
    does run there: the server's own limits apply, and it would run such a query itself with fewer than two workers. The
    next query runs on those left. Each run has a number of its own, which its requests,
    streams and exchanges on the workers go by, so nothing left of the first run reaches the second; a worker that is
    cut off gives up its share once its coordinator does not answer for 15 s, and registers again when it can. The
    second run signs the URLs of remote files anew and reads every file from its start.
    A file replaced while the query runs ends it with an error that says so: each worker notes the version of every file
    it opens (`execution/file_versions.rs`) and names them when its share ends, and the coordinator compares them with
    each other and, for local Parquet files, with the version the plan was made with. Only what surely is another content
    counts: another ETag, or without one another size. Times do not, as a file may only have been touched, or each
    machine may have a copy of its own. Two gaps follow: a local file replaced by another of the same size is not noticed
    between workers, and a remote file replaced after the plan was made and before any worker opened it is read as it is
    then.
    `pintaildb_cluster_fragments_total` counts the fragments of both runs.
  - **What goes to workers**: cuts that read no tables, and only files the workers see as the coordinator does:
    objects of a store (next point), and regular files, by an absolute path or from the same working directory.
    Everything else runs in the coordinator's process.
  - **Object stores** (phase 763): a worker has no credentials, and reads with the rights of the session whose query it
    is. The coordinator signs a URL for a GET and one for a HEAD of each file with the secret the session reads that
    file with (a presigned URL of SigV4, so any store that speaks S3 takes it, and no token service is asked), and
    sends each worker those of the files it reads. A URL reads one object, for 15 minutes, and does not hold the key, so
    the store checks each file against the rights of the user, and a worker that is broken into has what its queries
    read. While a query runs, the coordinator signs new ones every 5 minutes, with the credentials the session has
    then, and the files already open go on with them. A worker opens no remote file it has no URL for, and no error or
    log shows one. Users of `pintaildb-server` have no secrets since phase 848 (the user's decision of 2026-12-20,
    `docs/OBJECT_STORAGE_DESIGN.md` §4.4), so what a server grants its workers is the folders its
    `[[remote_files]]` lists for the session's database (phase 850), by URLs signed with the server's keys, and public
    files, by URLs without a signature; an application that embeds the engine and has secrets signs them as above.
  - **What is not granted** runs in the coordinator's process: Azure and Hugging Face, GCS with a bearer token, a customer's
    encryption key (`SSE_C_KEY`), and whatever needs the session's own headers, proxy, CA or web secret. A web file
    that needs none of these is read by its own URL. Azure can follow with SAS URLs.
  - **The same store**: a worker may be where the store cannot be reached, or where its name is another server's. So before a
    cut goes out, every worker opens one file of each server it reads, and has to find the size and the ETag (or the
    modification time) the session finds; else the query runs in the coordinator's process. What was found holds for
    30 s. A store at a loopback or link-local address is never read on another machine. A worker's cache keeps the
    blocks of a file with the object they came from, as the same path can be an object of another store to another
    user, and each open asks the store, so cached blocks give nobody a right. The coordinator finishes the listing of a
    glob before it cuts, because the copies of a split scan count the same morsels of the same files, which processes
    that list on their own need not find.
  - **Security**: every call carries the cluster's secret (`PINTAILDB_CLUSTER_SECRET`). With TLS (phase 751;
    `--tls-ca`, `--tls-cert`, `--tls-key`) each process shows the same certificate as a server and as a client, and
    takes only one signed by the cluster's CA, so both sides of every connection are checked, between workers too. That
    CA should sign for this cluster only: whoever has a certificate of it, and the secret, is a member. Certificates
    are for the address each process is called at, or all for one name (`--tls-name`), which needs no certificate for
    each address. They are read at start: a renewed one takes a restart. Without TLS, both sides refuse any address
    that is not loopback.
  - **The server as the coordinator** (phase 765): with a `[cluster]` section, `pintaildb-server` is one, for every
    session of every database, Postgres, Flight SQL and notebook. The cost model (§1.1) says which queries go to the
    workers and to how many: those it expects to take longer than `target_ms` (1 s) on one node, and to gain from more
    over a network of `network_gbps` (10). A plan the workers
    cannot run (it reads a table, or a file they can't be granted) is planned for one node again, without exchanges,
    and `EXPLAIN` says so; with fewer than two workers every query is. A worker's memory and threads are its own (`--memory-limit`,
    `--temp-directory`, `--max-temp-directory-size`, `--threads`), not those of the tenant whose query it runs. Databases with files of their own stay with the server: workers read
    Parquet, CSV and JSON only.
  - **On other machines**: the coordinator calls a worker back before it takes it, as one that cannot be called (a
    firewall) would fail every query; the worker says so and tries again. A worker called at an address that is not
    loopback may be on another machine (`--listen`, and `--advertise` where the two differ), so from then on cuts that
    read files of the local file system stay in the coordinator's process, even if both have the same folder. All workers
    must be of the coordinator's platform, as the build's name has the processor and the system in it.

### 7.1 Scheduling

- **Within a node:** stride scheduling with per-query priority decay over morsel tasks of about 1–2 ms
  (adaptive morsel size), shared by local and remote fragments. Umbra's scheduler improved short-query tail
  latency more than 10× over FIFO under high load at 0.02–0.05% overhead (Wagner et al., SIGMOD 2021). This
  also helps single mode and Level 2b.
- **Across the cluster:** phased, like Trino's default: probe-side fragments start after their build sides
  (this lifts the pipeline dependency graph we already have from pipelines to fragments); lazy split
  enumeration in batches with a cap of pending splits per node; cache-affine assignment and stealing (§6.4);
  shortest-remaining-work priority between queries and a cap on each query's parallelism (what most of
  Decima's learned-scheduler gain comes from).
- **Straggler cloning** for short queries: clone the last few outstanding scan splits onto idle workers;
  the first finisher wins through the sequence-numbered exchange. Dolly made small jobs 34–46% faster for
  3–5% extra resources (NSDI 2013). Needs deterministic splits.

### 7.2 Fault tolerance: chosen per query by a cost model

Persisting every exchange is expensive in normal operation: Trino's spooling ran 1.5× (4 workers) to 2.7×
(16 workers) slower in geometric mean, up to 4.8× on TPC-H Q9, while logging only lineage cost 6–15%
(Quokka, preprint 2024). Materializing everything cost 20–100% of runtime, and choosing what to
materialize by a cost model cut that overhead by up to 63%, to 0% for short queries (Salama et al., SIGMOD
2015).

- Failure probability during a query: `P(fail) = 1 − e^(−t·n/MTBF)`, from estimated runtime t, node count
  n, and MTBF as a setting (on-demand vs spot). Example: a 60 s query on 16 nodes with a one-day MTBF fails
  about 1.1% of the time, so retry adds about 2% expected cost; a one-hour query on 32 spot-like nodes fails
  about 74% of the time.
- Built so far: a cut that loses a worker before it gave a row runs again, once (§7, "A worker that is lost").
- **Whole-query retry** when the expected retry cost is below the cost of materializing; transparent to the
  client while the results already sent fit a dedup buffer (Trino: 32 MB).
- Otherwise **materialize only at chosen exchanges** (after large joins or aggregations with small
  outputs), to local NVMe by default, object storage only for long or preemptible runs (§5.1). Never spool
  every exchange by default.
- **Task retry** from those persisted buffers: re-run only lost tasks and unbind their placeholders. Tasks
  must be deterministic; a stage with non-deterministic output is marked indeterminate and all its consumers
  re-run (Spark, Dremel).
- Orchestration as **hierarchical state machines** for task, stage and query, retrying at a coarser level
  when a finer retry fails (Polaris).

### 7.3 Adaptive execution

At stage boundaries, from the per-partition statistics of §5.1 and the estimated-vs-actual log of §4.3:
coalesce small partitions, switch to broadcast join when a side is small, split partitions over 5× the
median and 256 MB (Spark defaults), Bloom filters from finished stages. Databricks measured 1.56–1.72× on
TPC-H and 1.21–1.33× on TPC-DS per benchmark, up to 25× on one query (TPC-DS without statistics), at
0.1–1.0% median overhead (PVLDB 2024). The runtime broadcast switch (§4.3) comes first, since it needs no
materialized stage.

### 7.4 Memory

Most of Trino's fault-tolerant-execution gain was memory robustness, not crash recovery: with all 22 TPC-H
queries submitted at once, 2 succeeded without it and 22 with it. A per-node arbitrator gives that without
persisting anything:

- a per-node pool tracking query and operator reservations; reserve before allocating;
- reclaim by spilling the largest consumer at morsel boundaries instead of failing (Velox's arbitrator;
  Photon in Spark's memory manager); prefer not to spill buffers about to be consumed;
- retry and split a task that runs out of memory (Theseus, *unverified* vendor preprint);
- a separate budget for exchange buffers (Flink, Databend);
- per-query caps across the cluster and per node, and a coordinator policy that kills a query when a node
  is blocked (Trino's low-memory killer);
- the memory-pool trait sits low in the stack, so storage and execution can use it.

### 7.5 Instances and elasticity

- Coordinator on demand; workers may be spot (about 20–40% of on-demand prices); the MTBF setting of §7.2
  follows. No paper measures spot cost for distributed SQL including re-execution, so this is measured by us.
- Instance type re-picked periodically from prices (Leis's model); scale the worker pool to zero when idle.
- The cost/latency setting α and the relaxed priority class of §1.1.

### 7.6 Other

- Cancellation and deadlines reach every worker of a query.
- The executor keeps its own thread pool; tokio stays inside the transport and RPC layer (DataFusion had to
  add this split after the fact).
- Security: TLS and the shared secret between nodes, from the server's existing configuration.
- Observability: OpenTelemetry spans across coordinator and workers.
- The coordinator, membership, retry and commit logic is written against an abstract clock, RNG and network
  so it can run under deterministic simulation (§9).

## 8. Crates and binaries

- `pintaildb-common`: the chunk codec (§5.4); the memory-pool trait.
- `execution/` (later `pintaildb-execution`): exchange operators, the `ExchangeTransport` trait, the
  in-memory transport, pausable pipelines.
- `planner/` or `optimizer/`: the distributed planner pass, off unless a cluster is configured.
- `storage/serialization/plan.rs`: fragment serialization (§3).
- Storage and the object-store `FileSystem`: the reader of §6.1, decode of §6.2, the cache of §6.3.
- New crate `pintaildb-cluster`, above `pintaildb-database`: coordinator, worker, scheduler, cost model, the
  exchange multiplexer and network transport, RPC. Reuses the `tonic`, `prost` and `arrow-flight` versions
  already in `pintaildb-server`. Behind a Cargo feature, so `pintaildb`, `libpintaildb_capi` and the Python
  package don't pull in tokio or gRPC.
- `pintaildb-server` gains `--coordinator` and `--worker <coordinator-address>`; plain `pintaildb` stays as
  it is.

**Prerequisite: the crate split of `pintaildb-core`** into the crates of §8, with dependencies one way. The distributed planner and the
exchange trait need the boundaries the split creates; building a cluster on today's cycle would make the
split harder.

## 9. Testing

Meta's Prestissimo migration report suggests correctness tooling takes as much work as the operators.

- **One corpus, three modes:** every SQL logic test runs in
  1. single mode;
  2. distributed mode with the in-memory transport and N workers (1, 3, 4);
  3. distributed mode with **forced exchanges and forced spill**: every join partitioned, every aggregate
     two-phase, tiny memory limits, exchange buffers small enough to exercise backpressure. Most
     distributed bugs hide in paths ordinary plans never choose.

  Results must match. MotherDuck reused the C++ baseline's test suite the same way, with a fake network in one
  process. This runs in the normal test suite, before any networking exists.

  Built so far (phases 409, 651 and 657): mode 3 as
  `sqllogictest --force-exchange N --force-spill --force-memory-limit 16MiB`, with two-phase
  aggregates where results don't depend on row order, and spilling forced by `PINTAILDB_FORCE_SPILL=1` (or
  `debug_force_external`), which leaves each operator that can spill 64 KiB of memory, and `memory_limit` defaulting
  to 16 MiB (`PINTAILDB_FORCE_MEMORY_LIMIT`), so that the pool itself runs short. `--force-exchange N` (it sets `PINTAILDB_FORCE_EXCHANGE` in each test process, so it needs
  `--isolate`). Forced exchanges change plans and the order of rows, so in that mode the runner doesn't check
  results that show the plan (EXPLAIN, profiles, logs, scan counters) or a LIMIT without ORDER BY, and compares
  the rows of a query without a top-level ORDER BY in any order. `tools/sqllogictest/forced_exchange_differences.txt`
  lists the files that differ for a reason that isn't a bug (an overflow that depends on row order, a row lost
  to pruning by design). The corpus has no regressions at N = 1, 3 and 4, and CI runs it at N = 3 and in
  mode 3 (the matrix job `sqllogictest-forced`, phase 659). `--workers N` runs it with workers in one process (§7).
  Since phase 671 the forced modes split scans too (§4, "Built so far"), so a round-robin exchange is left only over inputs that can't be split.
- **Random strategy forcing:** broadcast vs partitioned join chosen at random gives identical results. Built in phase
  686: forced mode chooses each join's way at random (`PINTAILDB_FORCE_JOIN=random:SEED`, seed 0 by default), and
  `sqllogictest --force-join` runs the corpus with `partitioned`, `broadcast`, `random:SEED` or `cap:BYTES`.
- **Differential runner** in CI: MD5 of sorted results, single vs distributed, over the corpus and TPC-H.
  SQLancer-style oracles (TLP, NoREC, differential query plans) later.
- **Deterministic simulation** of the control plane (madsim or turmoil, as RisingWave does), with injected
  crashes, network partitions and slow nodes. Vector kernels are not simulated.
- **Cost tests**, reported with every benchmark beside latency:
  - $/TB scanned, against the Leis model's prediction for the instance type;
  - node-seconds per query against single-node PintailDB (§2 rule 6);
  - GETs per GB scanned and average GET size;
  - bytes shuffled per byte scanned;
  - share of CPU in network and decode.
- **Workloads beyond TPC:** pruning on a skewed or real dataset (TPC-H prunes 28.7% where Snowflake's
  fleet prunes 99.4%); a skew benchmark (TPC-DS data has no skew).
- A local multi-process cluster for the network transport. Mind the machine's limits (8 cores, 16 GB):
  one cluster run at a time.
- TPC-H at scale factors past one node's memory, on object storage, for the cluster acceptance run.
- Single-mode TPC-H timings must not change (§2 rule 1).

## 10. Phases

Phases 0–3 run on one laptop and bring most of the design risk into the open. Phase 4 is the first version
that runs real queries on several nodes. Track A pays in single mode too; it was to run before phase 4, which started
without it.

Where each phase stands, 2026-12-22. "Done when" in the table after this one is the goal, and no phase but 1 meets all of
its own yet:

| Phase | Status | Built | Left |
|---|---|---|---|
| A | in part | fewer requests for remote Parquet files; join filters on scans in single mode | the goals were not measured; hedged requests, adaptive pre-aggregation, the stride scheduler |
| 0 | started | the client is a crate of its own, `pintaildb-database` | the other crates, whose cycles need a design first; process-wide state (`RANDOM_STATE`) |
| 1 | done | fragment format, envelope, round-trip check, capability check | a few plans have no form and run in the coordinator's process (§14, item 7) |
| 2 | built | exchanges, pausable pipelines, codec, LZ4 per stream, forced modes in CI | the replay window |
| 3 | mostly built | the planner's pass, scan splits, two-phase aggregates, broadcast joins, Top-N, `EXPLAIN`, cost model | LIMIT pushdown into scans, co-partition awareness, estimated against actual rows by fingerprint; the chosen N is within 1.25× of the best on average only, and not at short targets (0.25 s) |
| 4 | **in progress** | worker processes, TLS, reads from object stores, `[cluster]` in the server, a retry when a worker is lost | file assignment by consistent hashing, stealing, cache by owner, runtime filters, the switch to a broadcast at run time, cloning of slow tasks, OpenTelemetry, the simulation suite; a run on several machines, and one on S3 past a node's memory |
| 5 | in part | partitioned hash joins; 19 of the 22 queries of TPC-H run whole on workers (17, 20 and 21 in part) | distributed sort (range partitioning is built, but no plan uses it), windows, set operations, holistic aggregates, skew, a memory pool per node |
| 6 | not started | nothing | all of it: a lost worker repeats all fragments of a cut, not only the lost tasks |
| 7 | not started | nothing distributed; Iceberg tables are read on one node | the catalog, writes, distributed `COPY TO` |
| 8 | not started | nothing | all of it (optional) |

| Phase | Work | Done when | Study |
|---|---|---|---|
| A (before 4) | Object-store reader (§6.1); decode improvements (§6.2); join filters pruning splits, row groups and pages, sized from actual counts, LIP order (§4.1); top-k and LIMIT pruning; adaptive pre-aggregation (§4.2); stride scheduler (§7.1) | Single-node TPC-H on S3 at SF100 within 2.5× of the in-memory run (Durner: 2.42×); average GET ≥ 8 MiB; pruning measured on a skewed workload; single-mode TPC-H not slower | Durner et al., BtrBlocks, Snowflake pruning, LIP, Umbra scheduler |
| 0 | Crate split of `pintaildb-core`. Move process-wide and thread-local state (`RANDOM_STATE`, optimizer thread-locals, others found) onto the database instance | Clippy gate clean; two engine instances in one process with different settings and extensions give independent results; TPC-H timings unchanged | Doris (per-task local state) |
| 1 (phases 698, 719, 726, 733, §3) | Native fragment format and its gaps; fragment envelope; round-trip verification; worker capability descriptor | Corpus passes with round-trip verification on; unsupported operators fail clearly | Polars Cloud, Polaris, Prestissimo (capability check) |
| 2 (§5.5) | Pausable pipelines; exchange sink/source (hash, broadcast, gather, range); sequence-numbered capped buffers with per-partition statistics and 256 KB–1 MB frames; `ExchangeTransport` and the in-memory transport; chunk codec in `pintaildb-common` with encoded dictionaries and constants and per-stream LZ4 | Corpus matches in distributed in-process mode (N = 1, 3, 4) and in forced mode; a slow-consumer test shows bounded memory and no stalled thread pool; codec decode GB/s per core gate and a compression sweep at 1/10/25/100 Gbit; codec vs Arrow IPC benchmark; single-mode TPC-H within noise | MotherDuck bridge operators, Trino output buffers, Rödiger (multiplexer), Raasveldt & Mühleisen, Databend exchange |
| 3 | Distributed planner: distribution property and enforcers; scan splits; two-phase aggregate; broadcast join with cap; top-N and gather; LIMIT pushdown; placeholder exchanges; cost model for distribute-or-not and N; co-partition awareness; estimated-vs-actual logging; `EXPLAIN` of fragments | Corpus passes in all three modes; random strategy forcing gives identical results; small queries plan as single mode; on TPC-H and TPC-DS the chosen N is within 1.25× of the best N found by sweeping, in node-seconds | Impala, datafusion-distributed, Ballista `planner.rs`, CockroachDB, Leis & Kuschewski, AutoExecutor |
| 4 (in progress: phases 737, 748, 751, 758, 763, 765, §7) | `pintaildb-cluster`: coordinator and worker roles, registration with capability check, heartbeats, tonic control plane, Flight data plane through the multiplexer (core spreading, several streams per peer); one worker per node; consistent-hash file assignment and stealing; cache with owner pushdown; runtime filters with split pruning; runtime broadcast switch; whole-query retry; tail cloning for short queries; cancellation; TLS and secret; OpenTelemetry; deterministic simulation suite | Local multi-process cluster runs the corpus; TPC-H on Parquet in S3 past one node's memory completes; distributed queries **beat single node at equal or lower $ per query, or meet a latency single node cannot**; $/TB scanned reported against the Leis model; killing a worker mid-query retries transparently | Daft Flotilla, Snowflake, Trino, Sail, FlexPushdownDB, Dolly |
| 5 | Partitioned hash join; distributed sort; window; DISTINCT and set operations; holistic aggregates; partitioned-join runtime filters merged at the coordinator; predicate transfer over the join graph; heavy-hitter sketch at shuffle write; local rebalancing after shuffles; per-node memory pool with exchange budget; differential runner in CI | All 22 TPC-H queries and a TPC-DS subset distributed; bytes shuffled per query lower than in phase 4; a one-hot-key skew test completes without OOM | Greenplum Motions, Doris runtime filters and Local Exchange, Predicate Transfer, Flow-Join, Ray range sampling |
| 6 | Cost-triggered materialization (Salama formula), local NVMe first, one file plus index per map task, reducer cap and coalesced reads ≥ 8 MiB; task retry with placeholder rollback; indeterminate stages; hierarchical state machines; adaptive execution at stage boundaries; memory arbitrator and coordinator killer | Killing a worker re-runs only lost tasks; normal-operation overhead 0% for queries the model keeps on whole-query retry and ≤ 15% for persisted runs; AQE median overhead < 1% and no regressions; forced-spill mode passes the corpus | Salama et al., Quokka, Ballista shuffle, Trino fault-tolerant execution, Databricks AQE, Dremel, Polaris, Velox, Magnet, Riffle |
| 7 | Iceberg REST catalog as the shared catalog, REST scan planning as the split source; distributed `COPY TO`; Iceberg append and overwrite through one coordinator commit with conflict validation; write layout of §6.2; Delta through `delta_kernel` second | Concurrent-writer tests lose no commits; Puffin NDV statistics feed the cost model; Iceberg v2/v3 delete files are honoured in scans | Iceberg spec and REST protocol, iceberg-rust, Delta, Snowflake pruning |
| 8 (optional) | Elasticity: spot workers, scale to zero, the α setting, relaxed priority class, sizing history per query fingerprint, periodic instance re-pick | $/query against an always-on cluster on a bursty trace | Cackle, Redshift sizing (RAIS), PixelsDB, Leis & Kuschewski |

## 11. Alongside the phases

- **Concurrency scaling (Level 2b):** several `pintaildb-server` instances over shared object storage behind
  a router, plus a result cache keyed on exact repetition, with Iceberg snapshot IDs as exact invalidation
  keys. Needs none of phases 1–3 and can ship before phase 4; the traces of §1.1 suggest it serves more
  users than anything in §10. It also gains from track A's stride scheduler and from the worker cache.
  Redshift handles load spikes the same way, by attaching whole extra clusters to the same storage.
- **Correctness and cost tooling (§9):** the three-mode corpus from phase 2, deterministic simulation from
  phase 4, the differential runner from phase 5, cost tests from track A.

## 12. Decisions and open questions

Decided:

- Protobuf or serde for plans: **neither for fragments**; they use the existing field-id binary plan
  serializer as logical subtrees (§3). Protobuf for RPC messages only.
- Arrow Flight or our own framing: **both**; Flight is the framing and transport, our chunk codec is the
  payload (§5.4).
- Where the metastore lives: **an external Iceberg REST catalog**; coordinators hold only cached state (§6.4).
- Is the target data larger than one machine, or many users? **Both: many users first** (§11), then
  intra-query distribution for the tail of queries larger than one machine, sized per query (§1.1).
- Serverless (cloud function) execution: **rejected** (§1.1).
- Persisting every exchange: **rejected as a default**; chosen per query by cost (§7.2).
- Deferred: RDMA, learned optimizers, GPUs (gains appear only at tens of TB or need SCOPE-scale telemetry).

Settled by measuring, or by building it:

- Our own codec against Arrow IPC: ours sends 15% fewer bytes and decodes 3.6 times as fast (§14, phase 642).
- Wire compression: each stream measures and chooses. LZ4 pays at 1 Gbit/s, not from 10 Gbit/s up (§14, phase 652).
- Pull or push between processes: pull, one Flight `DoGet` stream for each process that writes the exchange (§7).

Still open, to be measured by us (no paper settles them):

- Round-robin send scheduling on cloud TCP.
- The adaptive pre-aggregation threshold on slow links: 0.6 was measured with both workers on one machine (§4.2).
- Default broadcast cap and the distribute-or-not threshold: tune on TPC-H and TPC-DS in phases 3–5.
- Whether persisted shuffle should ever target object storage rather than local NVMe.
- Default instance family, and whether to require local NVMe.
- Plain HTTP inside the cloud network vs HTTPS (§6.1).
- The cost of broadcasting filters in distributed predicate transfer.
- Real spot interruption rates, for the MTBF setting of §7.2.

## 13. Main sources

Engines and systems:

- Rödiger et al., "High-Speed Query Processing over High-Speed Networks", VLDB 2016:
  https://www.vldb.org/pvldb/vol9/p228-roediger.pdf
- MotherDuck, CIDR 2024: https://www.cidrdb.org/cidr2024/papers/p46-atwal.pdf
- Redset, VLDB 2024: https://www.vldb.org/pvldb/vol17/p3694-saxena.pdf
- Snowflake, SIGMOD 2016: https://www.cs.cmu.edu/~15721-f24/papers/Snowflake.pdf
- Snowflake disaggregation, NSDI 2020: https://www.cs.cmu.edu/~15721-f24/papers/Snowflake_Disaggregated.pdf
- Dremel, VLDB 2020: https://www.vldb.org/pvldb/vol13/p3461-melnik.pdf
- Polaris, VLDB 2020: https://www.vldb.org/pvldb/vol13/p3204-saborit.pdf
- Redshift, SIGMOD 2022: https://www.cs.cmu.edu/~15721-f24/papers/Redshift_Revinvented.pdf
- Prestissimo, PVLDB 19: https://www.vldb.org/pvldb/vol19/p4399-dutta.pdf
- Presto, ICDE 2019: https://trino.io/Presto_SQL_on_Everything.pdf
- Impala, CIDR 2015: https://cidrdb.org/cidr2015/Papers/CIDR15_Paper28.pdf
- Greenplum: https://arxiv.org/pdf/2103.11080
- Photon, SIGMOD 2022: https://people.eecs.berkeley.edu/~matei/papers/2022/sigmod_photon.pdf
- Trino docs: fault-tolerant execution https://trino.io/docs/current/admin/fault-tolerant-execution.html,
  exchange https://trino.io/docs/current/admin/properties-exchange.html,
  dynamic filtering https://trino.io/docs/current/admin/dynamic-filtering.html
- Doris pipeline engine:
  https://doris.apache.org/docs/4.x/query-acceleration/optimization-technology-principle/pipeline-execution-engine/
- Spark SQL tuning (AQE): https://spark.apache.org/docs/latest/sql-performance-tuning.html
- Ballista planner: https://github.com/apache/datafusion-ballista/blob/main/ballista/scheduler/src/planner.rs
- datafusion-distributed: https://github.com/datafusion-contrib/datafusion-distributed
- Daft Flotilla:
  https://www.eventual.ai/blog/introducing-flotilla-simplifying-multimodal-data-processing-at-scale
- Polars Cloud distributed engine: https://docs.nanook.pola.rs/run/distributed-engine/
- CockroachDB SQL layer: https://docs.cockroachlabs.com/docs/stable/architecture/sql-layer
- Iceberg REST protocol: https://iceberg.apache.org/docs/nightly/rest-protocol/
- Velox memory: https://facebookincubator.github.io/velox/develop/memory.html
- madsim: https://github.com/madsim-rs/madsim

Cost, I/O and storage:

- Leis & Kuschewski, "Towards Cost-Optimal Query Processing in the Cloud", PVLDB 2021:
  https://www.vldb.org/pvldb/vol14/p1606-leis.pdf
- Durner, Leis & Neumann, "Exploiting Cloud Object Storage for High-Performance Analytics", PVLDB 2023:
  https://www.vldb.org/pvldb/vol16/p2769-durner.pdf
- Zimmerer et al., "Pruning in Snowflake", SIGMOD 2025: https://arxiv.org/html/2504.11540v2
- BtrBlocks, SIGMOD 2023: https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/btrblocks.pdf
- FastLanes, PVLDB 2025: https://ir.cwi.nl/pub/35881/35881.pdf
- Columnar format evaluation: https://arxiv.org/html/2304.05028v3
- FlexPushdownDB, PVLDB 2021: https://pages.cs.wisc.edu/~yxy/pubs/fpdb.pdf
- AutoExecutor: https://arxiv.org/pdf/2112.08572
- Redshift intelligent scaling (RAIS), SIGMOD 2024:
  https://cdn.amazon.science/64/da/6f7ad2174272ae22a20f6058baca/intelligent-scaling-in-amazon-redshift.pdf
- Cackle, SIGMOD 2023: https://matthew-perron.com/assets/pdf/cackle.pdf
- Starling, SIGMOD 2020: https://arxiv.org/pdf/1911.11727
- PixelsDB: https://arxiv.org/pdf/2409.01388
- McSherry et al., "Scalability! But at what COST?", HotOS 2015:
  https://www.usenix.org/system/files/conference/hotos15/hotos15-paper-mcsherry.pdf
- Kuiper et al., "Robust External Hash Aggregation in the Solid State Age", ICDE 2024 (external
  aggregation in the C++ baseline)

Network and shuffle:

- Ousterhout et al., NSDI 2015:
  https://www.usenix.org/system/files/conference/nsdi15/nsdi15-paper-ousterhout.pdf
- Trivedi et al., HotCloud 2016: https://usenix.org/system/files/conference/hotcloud16/hotcloud16_trivedi.pdf
- Binnig et al., "The End of Slow Networks", PVLDB 2016: https://www.vldb.org/pvldb/vol9/p528-binnig.pdf
- Raasveldt & Mühleisen, "Don't Hold My Data Hostage", PVLDB 2017:
  https://www.vldb.org/pvldb/vol10/p1022-muehleisen.pdf
- DFI, SIGMOD 2021: https://www.informatik.tu-darmstadt.de/media/systems/pdf_publications/DFI.pdf
- Magnet, VLDB 2020: https://www.vldb.org/pvldb/vol13/p3382-shen.pdf
- Riffle, EuroSys 2018: https://www.cs.princeton.edu/~mfreed/docs/riffle-eurosys18.pdf
- Lambada, SIGMOD 2020: https://arxiv.org/pdf/1912.00937
- Exoshuffle, SIGCOMM 2023: https://arxiv.org/pdf/2203.05072

Optimization, fault tolerance, scheduling:

- Leis et al., "How Good Are Query Optimizers, Really?", PVLDB 2015:
  https://www.vldb.org/pvldb/vol9/p204-leis.pdf
- LIP, PVLDB 2017: https://www.vldb.org/pvldb/vol10/p889-zhu.pdf
- Lang et al., filter performance, PVLDB 2019: https://ir.cwi.nl/pub/29441/29441.pdf
- Predicate Transfer, CIDR 2024: https://www.cidrdb.org/cidr2024/papers/p22-yang.pdf
- Robust Predicate Transfer: https://arxiv.org/pdf/2502.15181
- Databricks adaptive execution, PVLDB 2024: https://www.vldb.org/pvldb/vol17/p3947-bu.pdf
- Redshift distribution-key advisor, PVLDB 2020: https://www.vldb.org/pvldb/vol13/p2411-parchas.pdf
- Salama et al., "Cost-based Fault-tolerance for Parallel Data Processing", SIGMOD 2015:
  https://cs.brown.edu/~erfanz/papers/Cost-based%20Fault-tolerance%20for%20Parallel%20Data%20Processing.pdf
- Quokka: https://arxiv.org/html/2403.08062v1
- Dolly, NSDI 2013: https://www.cs.berkeley.edu/~alig/papers/dolly.pdf
- Wagner et al., self-tuning query scheduling, SIGMOD 2021:
  https://15721.courses.cs.cmu.edu/spring2023/papers/07-scheduling/wagner-sigmod21.pdf
- Decima, SIGCOMM 2019: https://people.csail.mit.edu/malte/pub/papers/2019-sigcomm-decima.pdf

## 14. Where the work stopped, and how to resume

Paused on 2026-12-09: making single-node queries faster comes first. Resumed on 2026-12-16, and merged into main
the same day.

**Where it is.** On main since 2026-12-16 (merge 6045b202): this document, phase 406 (exchanges and pausable
pipelines) and phase 409 (forced exchanges, the runner's `--force-exchange`, the CI job). Branch
`phase-409-forced-exchange` holds the same. §5.5 lists the code, under `crates/pintaildb-core` and
`crates/pintaildb`; the variable is `PINTAILDB_FORCE_EXCHANGE`.

**The merge of 2026-12-16.**

- Main had gained its own pause in `run_parallel`: a streaming result whose reader is behind stops the threads
  taking morsels, and new threads take the rest. Both are kept. An exchange that holds too many rows still pauses a
  thread at the end of its morsel, and the same thread state goes on afterwards.
- Main's Parquet scan can count groups itself (`aggregate_in_scan`): it emits a row per group with the totals
  attached to its chunk, by row. A hash exchange splits that chunk, so the totals no longer matched the rows, and a
  `GROUP BY` of a string or ENUM read from Parquet gave wrong counts. Forced mode then left the scan's own
  counting out. Now that exchanges are part of the plan, the scan counts wherever none lies between it and the
  aggregate, in forced mode too (§4.2).

**What was checked** (on the build machine, 2026-12-16).

- Clippy clean; the 11 `exchange` unit tests and the 3 `forced_exchange` tests pass.
- Normal corpus: no regressions beyond two files that fail the same way on main under a full run, and pass 15 of
  15 times alone (`max_execution_time.test`, `human_eval.test`).
- Forced corpus at N = 1, 3 and 4: no regressions beyond `max_execution_time.test` and one file then in
  `forced_exchange_differences.txt`: `hash_join_dict_surviving_computed_build.test` joins into 150 million rows,
  and `PhysicalFragmentGather` kept every row of its fragments before it handed any on, so it ran out of memory.
  Phase 636 (below) fixed it.
- `function_argument_names.test`, the one regression of the first merge, passes.

- Single-mode TPC-H SF1 on the laptop (`tpch-timing/grid409_t1.txt`, `grid409_t8.txt`; best of 5, the two
  interleaved, load about 3.5 at the start), against main at f40d42a6, the main merged in: 787 against 783 ms at
  1 thread and 239 against 240 ms at 8, with cycles within 1% (2,538 against 2,535 and 3,602 against 3,600 M). No
  query differs by more than the 1 ms steps of the timer. Phase 406's change to the worker loop costs nothing
  measurable (§2 rule 1).

**Phase 636, the same day: a streaming gather.** The consumer fragments write into a gather exchange of one
partition, and `PhysicalFragmentGather` reads it while the fragments run on a thread of their own. The join of
`hash_join_dict_surviving_computed_build.test` now takes 0.71 s and 145 MB at N = 3, against 0.45 s and 160 MB
without exchanges, and the file left `forced_exchange_differences.txt`. A test stops reading a join of 4 billion
rows after 5 (`LIMIT`): the fragments stop, and the plan runs again. Forced corpus at N = 1, 3 and 4 and the normal
corpus: no regressions beyond `max_execution_time.test` and one file that joined the differences:
`complex_top_n.test` sums DOUBLEs whose last digit depends on the order of the interleaved rows. Single-mode TPC-H
was not timed again: nothing outside forced mode runs the changed code.

**Phase 639: the slow-consumer test** of the phase 2 gate (`a_slow_consumer_bounds_memory_and_leaves_the_workers_free`
in `exchange/tests.rs`). A producer runs on as many threads as there are workers into a gather exchange capped at
16 KB, and its consumer reads nothing until a probe has run one task on every worker at once (each task waits for all
the others), then reads slowly. It passes only if no paused producer holds a worker, and if the exchange never held
more than its cap and one morsel for each producer thread (`InMemoryTransport::peak_bytes`). Made to fail on purpose,
it does: a producer that waits on its worker for room fails the probe, and one that never pauses held 1.6 MB.

**Phase 641: range partitioning.** `Partitioning::Range(RangeBounds)`: sort columns with their order and NULL order,
and bounds that are sort keys (`pintaildb_common::sort_key`, which compare as bytes). The sink encodes each chunk's
keys at once and binary-searches the bounds per row, so equal keys meet in one partition and the partitions, read in
order, give the keys in order. `RangeBounds::from_sample` takes the keys at each `1 / N` of a sorted sample, one bound
for keys that repeat. `EXPLAIN` shows `Range: #0 ASC NULLS LAST (3 bounds)`. Unit tests cover the bounds of a sample,
DESC with NULLs first, repeated keys, no sample, and a parallel exchange of 40,000 rows into four partitions of
about a quarter each, in order. No plan uses it yet: distributed sort (phase 5) needs the sample, local sorts and a
gather that reads the partitions in order, so the forced corpus does not reach it.

**Phase 642: the chunk codec and frames.** `pintaildb_common::vector::codec`, format version 1, safe code only:
`FrameWriter` packs chunks into one frame (header `PTF`, version, flags, rows, chunks, body length; LZ4 of the body
optional), `decode_frame` reads it back. Flat vectors of every type, constants, sequences and dictionaries travel as
they are; a dictionary that a scan or function shares between chunks (it has a hash cache) goes once per frame and is
referred to after that; a dictionary with more values than rows, as after a filter, travels flat; a list sends only the
child rows it uses. Decoding checks everything it reads (BOOLEAN bytes, UTF-8, list and dictionary bounds) and returns
an error, never panics, for any changed byte (a unit test flips every byte of a frame). Miri passes the codec tests.
`ExchangeTransport::encoding()` asks for encoded frames (`FrameEncoding`: target bytes, compression); the sink then
keeps one `FrameWriter` per partition (one for broadcast and gather, whose frame is encoded once for all
partitions), sends a frame when it reaches the target (`FRAME_TARGET_BYTES`, 256 KiB), and flushes the rest at the end
of each thread's input. `Frame::Encoded` counts its exact bytes against the cap. Forced mode uses 64 KiB frames, with
LZ4 when `PINTAILDB_FORCE_EXCHANGE_LZ4=1`, so the corpus runs through the codec: no regressions at N = 3, 4 and 3 with
LZ4 beyond flaky and loaded-box timeouts. On the way it found two bugs: flattening a dictionary over a sequence (rowids
after a filter) panicked, and a fragment that panicked left the others waiting for ever; `run_fragments` now fails
the exchanges on a panic too.

The benchmark (`cargo run --release -p pintaildb-server --example chunk_codec`; laptop, one thread, best of 5,
2,000,000 lineitem-like rows of 9 columns in 1 MB frames, against Arrow IPC through `arrow_export`):

| | wire MB | ratio | encode GB/s | decode GB/s | 1 Gbit | 10 Gbit | 25 Gbit | 100 Gbit |
|---|---|---|---|---|---|---|---|---|
| codec | 182.7 | 1.00 | 3.03 | 5.85 | 0.12 | 1.25 | 3.03 | 3.03 |
| codec + LZ4 | 73.5 | 2.49 | 0.79 | 2.44 | 0.31 | 0.79 | 0.79 | 0.79 |
| Arrow IPC | 215.4 | 0.85 | 2.32 | 1.63 | 0.11 | 1.06 | 1.63 | 1.63 |
| Arrow IPC + LZ4 | 97.8 | 1.87 | 0.73 | 1.12 | 0.23 | 0.73 | 0.73 | 0.73 |

The last four columns are data GB/s of one stream with one core encoding and one decoding. The codec sends 15% fewer
bytes than Arrow IPC, encodes 1.3 times and decodes 3.6 times as fast. LZ4 pays only on slow links: 2.5 times the data
rate at 1 Gbit, but from 10 Gbit up one core of LZ4 is the limit (0.79 GB/s against 1.25), as §5.4 expected. At
25 Gbit and above one stream is bound by its encoding core, so a fast link needs several streams per peer (§5.3).

**Phase 651: two-phase aggregates and forced spill.** In forced mode an aggregate runs as a distributed query
would run it: partial aggregates over a `Partitioning::RoundRobin` split of their input (new: rows dealt out in
turn, whatever they hold, as scan splits would give them) export their states (`EXPORT_STATE`), a hash exchange on
the groups brings each group's states together, and final aggregates `combine_aggr` and `finalize` them; with no
groups, one final aggregate reads the partial states as they are gathered. Only aggregates whose result doesn't depend
on the order of rows go this way (`count`, `min`, `max`, `bool_*`, `bit_*`, `approx_count_distinct`, and `sum` and
`avg` of integers and decimals), without DISTINCT, ORDER BY, volatile arguments or aliased types; the others keep the
one-phase plan, as `first`, `string_agg`, `list`, floating sums and the sampling quantiles give other results when
their rows are split, which is a difference and not a bug, and exact quantiles keep every row.

Forced spill: `QueryMemory::set_force_spill` makes `OperatorMemory::try_grow` refuse past 64 KiB, so the hash join,
aggregate, sort and result collection take their spill paths, while memory that can't spill is held as before.
`debug_force_external` (accepted until now, doing nothing) and `PINTAILDB_FORCE_SPILL=1` turn it on;
`sqllogictest --force-spill` runs the corpus with it (`forced_spill_differences.txt`, empty so far). Neither applies
without a temporary directory or with `max_temp_directory_size` 0.

The corpus found three bugs on the way: an exported state that lost the constant argument of a quantile (the
constants go into the state now), and two that were already there: a DELIM join never read the rows its join spilled
to files, so a correlated subquery under memory pressure returned half its rows (`array_join_gather.test`), and
forced spill without room for files could only fail. Five files joined the forced-exchange differences (a HUGEINT
overflow now found when states combine, with the combine's message; page-index byte counts that depend on the plan).

**Phase 652: LZ4 chosen per stream.** A transport says how its streams store frames with `StreamCompression`:
`None` (within a machine), `Lz4`, or `Adaptive { link_bytes_per_second }`. In adaptive mode each stream, one
producer thread's frames for one partition (`CompressionChoice` in `exchange/compression.rs`), keeps a running ratio
and LZ4 speed and chooses LZ4 when `min(speed, link × ratio)` beats the link by 10%. It measures by compressing up to
64 KiB of a frame before it chooses (the first frame, then after every 32 plain frames); a compressed frame measures
itself. The frame header records what was chosen, so a frame still decodes on its own. Forced mode simulates a link
with `PINTAILDB_FORCE_EXCHANGE_LINK=G` (Gbit/s); `PINTAILDB_FORCE_EXCHANGE_LZ4=1` still compresses every frame.

The `chunk_codec` example adds a stream that chooses, on the same 2 million rows (laptop, one thread, data GB/s):

| | 1 Gbit | 10 Gbit | 25 Gbit | 100 Gbit |
|---|---|---|---|---|
| codec | 0.12 | 1.25 | 2.97 | 2.97 |
| codec + LZ4 | 0.31 | 0.78 | 0.78 | 0.78 |
| codec, chosen | 0.31 | 1.25 | 2.82 | 2.84 |
| frames as LZ4 | 163/163 | 0/163 | 0/163 | 0/163 |

It takes the better of the two at every speed; on fast links the samples cost about 5% of encoding. Measuring whole
frames instead cost 8% and sent five of the 163 frames compressed.

**Phase 657: a forced memory limit.** Forced spill caps what each operator that can spill holds, but leaves the
pool its full size, so nothing ran short of room in the pool itself. `PINTAILDB_FORCE_MEMORY_LIMIT=SIZE` now sets the
default of `memory_limit` (a test's own `SET memory_limit` still wins), and `sqllogictest --force-memory-limit SIZE`
runs the corpus with it (`forced_memory_limit_differences.txt`). On its own, at 32 MiB two files failed and at
16 MiB six, each with an out-of-memory error that the C++ baseline also gives at that limit, or a cache count that
depends on the cache, which lives in the pool, keeping its blocks; mode 3 uses 16 MiB. With forced exchanges and
spill as well it found a bug: a hash join build of fewer than 32,768 rows (`MIN_SPILL_ROWS`) never spilled, so when
the pool had no room for it, the join failed with an out-of-memory error. Exchanges split builds into such small
parts, but a full pool did it without them too. Such a build now spills when the pool refuses it
(`join_spill_full_pool.rs`). All three modes together, and the plain corpus, have no regressions.

**What was not checked.**

- `range_timestamp.test` failed in the corpus at times, in either mode: an `EXPLAIN` of a range of hours over the
  whole TIMESTAMP span took 4.7 GB. Phase 635 on main fixed that (32 MB).
- Mode 3 at 16 MiB sometimes ran out of memory in two join files (`external_join_runtime_filter.test`,
  `right_match_scan.test`, about one run in three): a join read each spilled partition back whole (`load_partition`),
  and the joins of three fragments could do it at once in one pool. Phase 663 splits a partition that doesn't fit
  into 64 parts by the next six bits of its keys' hash, build and probe rows alike, up to four times, as C++
  repartitions with more radix bits; forced spill splits every partition past 256 KiB, so the corpus runs it. Both
  files pass again (0 of 30 runs each, on the laptop).

**To resume.**

1. Merge main into the branch. Expect conflicts in `run_parallel` (`execution/mod.rs`): a paused worker must keep
   its whole operator state, and output caches must be flushed before it pauses. Run builds and tests through
   `tools/remote.sh`.
2. Run clippy, the tests `exchange` (`pintaildb-core`) and `forced_exchange` (`pintaildb`), the normal corpus, and the
   forced corpus:
   `./target/release/sqllogictest -j 4 --isolate --timeout 60 --allow-failures --force-exchange 3 --known-passing tools/sqllogictest/known_passing.txt`
3. Compare single-mode TPC-H timings with main, then land the branch. Done on 2026-12-16.
4. Finish phase 2 (the streaming gather is phase 636, the slow-consumer test phase 639, range partitioning
   phase 641, the chunk codec and frames phase 642, two-phase aggregates and forced spill phase 651, LZ4 chosen
   per stream phase 652, the forced memory limit phase 657, the CI job for mode 3 phase 659). Done on 2026-12-16.
5. Then phase 3, the planner. Phase 1 (fragment serialization) and track A can be done independently. Phase 0
   (the crate split) needs its design agreed and all other work paused.
6. Phase 3 started with phase 669: the distribution property and enforcers (§4, "Built so far"), with forced mode
   moved onto the pass. Phase 671 split scans, phase 686 added broadcast joins with a cap and random strategy forcing,
   phase 691 Top-N and LIMIT in each partition and at the gather, phase 694 `EXPLAIN` of the exchanges, estimates for
   the pass, and profiles summed over copies, phase 695 the cost model (distribute or not, and N; rates measured in phase 779).
   Next: the rest of phase 3's table (LIMIT pushdown into scans, co-partition awareness, estimated-against-actual
   logging per query fingerprint), or phase 4's coordinator, which the model needs to be fitted.
7. Phase 4 needs phase 1 first, so phase 698 started it: the native fragment format (§3), `planner/fragment.rs`.
   With `PINTAILDB_VERIFY_FRAGMENTS` (`sqllogictest --verify-fragments`) every plan, once its bindings are resolved,
   is written, read back, written again to the same bytes, and the plan read back runs. The corpus passes with it on,
   no regressions (6016 files, on the laptop, 2026-12-17): 63,018 plans were read back and run, 51,128 were not
   written. Most of those are writes and DDL, which are never fragments (Insert 14,112, CreateTable 7,937,
   CreateTableAs 4,741, Delete 3,110, Update 2,926, COPY 2,527). What a query fragment still lacks, by count
   (`--verify-fragments-log FILE` lists each): file scans (Parquet 2,605, CSV 1,338, JSON 372); functions a binder
   makes for its arguments (`struct_extract` 719, `variant_extract` 712, `finalize` 561, `struct_pack` 412,
   `variant_comparator` 399, `array_extract` 367, `create_sort_key` 362, `list_value` 334, `list_sort` 289, `length`
   239, `time_bucket` 219, `date_part` 213, ...), which need their binders run again on the worker, from the
   children; sequences 700; `MatchRecognize` 560; subquery expressions 469; `random` 194. Next for phase 1: those
   binders and the file scans (their options and file lists, without the caches), then the fragment envelope
   (exchange contract, splits) and the capability check; then phase 4.
   Phase 719 binds binder-made functions again from their children when a fragment is read (§3): ok plans went
   from 63,018 to 68,831, with no regressions (laptop, 2026-12-17; three tests that download over HTTP timed out under load and pass alone). What still has no form, by count: file scans
   (Parquet 2,850, CSV 1,378, JSON 443), sequences 736, `variant_extract` 728, `MatchRecognize` 563, subquery
   expressions 501, `variant_comparator` 410, `random` 218, `stats` 150, `union_extract` 84, `to_aggregate_state`
   74, the JSON functions, `list_sum` and other list aggregates (their binders are not reached by name); then the
   file scans.
   Phase 726 gives Parquet, CSV and JSON scans their form (§3): ok plans went from 68,831 to 73,317, no regressions (laptop, 2026-12-18; the HTTP tests that time out under load pass alone). Left for query fragments, by count:
   `variant_extract` 793, sequences 736, `MatchRecognize` 562, subquery expressions 501, `variant_comparator` 447,
   `random` 218, `stats` 150, CSV scans that store rejects 113, user table functions 107; then the fragment envelope
   (exchange contract, splits) and the capability check.
   Phase 733 adds the envelope and the capability check (§3). The corpus with `--force-exchange 3
   --verify-fragments` has no regressions (laptop, 2026-12-18; two that time out under load pass alone), with
   344,200 plans and envelopes read back and run. Not written, by reason: recursive CTEs over exchanges 149,194
   (counted again for each round), rows shared between fragments 59,045, gathers below a region 14,838, then
   writes and DDL and the gaps of plain plans (`__string_length` of compressed materialization 5,216). Found on
   the way: storage keeps nothing of a partial aggregate's state type (`LogicalType::aggregate_state`), nor all-NULL
   constants of a state, so the fragment form writes them. Next: phase 4's coordinator, which runs envelopes on
   workers and starts the stages that gathers below a region need.
   Phase 737 starts phase 4 (§7): workers that run envelopes they get only as bytes, in one process for now. A
   worker must not prepare the plan again (`create_physical`, not `create_plan`): the distributed planner's pass would
   split a fragment a second time.
   Phase 748 makes the workers processes (§7): registration, heartbeats, runs and exchange streams over one Flight
   service, tested with real processes (`crates/pintaildb-server/tests/cluster.rs`). The control plane uses Flight
   actions rather than a gRPC service of its own, so there is one port and no `.proto` compiler in the build. Phase
   751 adds TLS with certificates on both sides, so workers may be on other machines. Phase 758 lets workers read
   object stores, at first with credentials of their own; since phase 763 they have none, and read with URLs signed for
   the query with the session's. Phase 765 makes the server a coordinator (`[cluster]` in its
   configuration). Phase 772 splits `sum` of integers and decimals (§1.1). Phase 852 cuts gathers in the middle of a
   region and sends shared rows along, so queries 2, 11, 15, 16 and 22 of TPC-H run whole on workers.
8. A query whose worker is lost runs again ([#16](https://github.com/pintaildb/pintaildb/pull/16), §7), in the
   coordinator's process when no worker is left ([#31](https://github.com/pintaildb/pintaildb/pull/31)).
9. TPC-H on two machines, and the network's rate as a setting, `network_gbps` (below).

**Two machines, 2026-12-23.** The 22 queries of TPC-H at SF5, from Parquet, on an x86 PC and a slower ARM laptop with
1 Gbit/s between them (about 100 MB/s, 0.7 ms there and back). Each process had 4 threads. The table has the sums of the
medians, of 6 rounds with a copy of the files on each machine, and of 5 with the files on a web server on the PC, read for
the first time. All setups gave the same rows.

| | a copy on each | web server |
|---|---|---|
| the PC alone | 5.2 s | 8.6 s |
| the laptop alone | 7.0 s | 17.1 s |
| two workers on the PC | 5.0 s | 9.3 s |
| a worker on each machine | 8.1 s | 14.3 s |

With copies, the two machines beat the PC on queries 5, 6, 8, 11, 17 and 19. What they lose follows the bytes sent (about
7 ms for each MB, correlation 0.96). Taking the N that the model expects to be fastest, by its rule for an unreachable
target, gives 7.7 s at the assumed 10 Gbit/s (right for 8 of 22 queries) and 5.4 s at 100 MB/s (17 of 22), against 5.2 s
for always one node and 5.0 s for the best N of each query. So the rate is now a setting of the server. Not measured:
a network of 10 Gbit/s, S3, and data that one machine cannot hold. The builds had no LTO and 64 codegen units, so these
times compare with each other only.

**Reading from S3, 2026-12-23.** Files of a remote store have a rate of their own in the cost model: 200 MB/s for each
thread, in the model's unit (the widths of the columns' types times the rows), against 1 GB/s for local files, and
no more for a node than the store sends it (`storage_gbps`, 10 Gbit/s if not set). It comes from `lineitem` at SF1 on
a simulated S3 (30 ms to the first byte, 20 ms per MB) with the read-ahead of
[#34](https://github.com/pintaildb/pintaildb/pull/34): with 8 threads each got 100 MB/s in a scan of three columns, 106 in
one of four, and 259 in one of all; a single thread got 355, 414 and 596. A constant part of each query, for opening
the files, weighs much at this size, so larger tables should be read faster than that. Not measured: S3 itself, and
workers that read from it on several machines.

**What comes next**:

- Queries 17, 20 and 21 of TPC-H, where a delim join is below an exchange: the gathers in it go to workers, the cut around
  it does not.
- Tables of a shared file, files in a folder that several machines share, and SAS URLs for Azure.

**Learned on the way.**

- A fragment must not run on the worker pool: one that waits for another can deadlock it.
- A very small exchange buffer costs far more than it tests: at 64 KiB, a join of 100 million rows took about 20
  times as long as without exchanges.
- Join filters can't be set by one copy of a partitioned join: they have to be merged over all partitions first
  (§4.1). Forced mode leaves them out.
- A sum that overflows partway depends on the order of the rows, so partitioning can make it fail.
- Anything a scan attaches to a chunk by row (the Parquet scan's group totals) breaks when an exchange splits the
  chunk.
- Copies of a region run at once, so whatever the engine keeps on one thread must keep the region in one place:
  volatile expressions and correlated subqueries (`parallel_expression`). Concurrent runs of one correlated recursive
  subquery share its plan's working tables (phase 686).
