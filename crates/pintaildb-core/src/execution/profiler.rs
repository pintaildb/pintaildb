// Ported from cpp-baseline/src/main/query_profiler.cpp and cpp-baseline/src/main/profiler/gathered_metrics.cpp
// @ rust-port-baseline
//
//! The query profiler: what each operator of a query did, gathered while the pipelines run, and
//! the metrics of the query it adds up to.

use super::physical::PhysicalOperator;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `OperatorMetrics`: what an operator did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct OperatorMetrics {
    pub time: Duration,
    /// the rows it gave on (`elements_returned`)
    pub rows: u64,
    /// the rows a scan read
    pub rows_scanned: u64,
    /// `DataChunk::GetDataSize` of what it gave on
    pub size_bytes: u64,
    /// the bytes of its files a scan read (`operator.bytes_scanned`)
    pub bytes_scanned: u64,
    /// the bytes of the frames an exchange sink sent, encoded, once for each partition that gets them
    pub bytes_sent: u64,
}

impl OperatorMetrics {
    fn add(&mut self, more: &Self) {
        self.time += more.time;
        self.rows += more.rows;
        self.rows_scanned += more.rows_scanned;
        self.size_bytes += more.size_bytes;
        self.bytes_scanned += more.bytes_scanned;
        self.bytes_sent += more.bytes_sent;
    }
}

/// What an operator and those below it did where another process ran them, such as a worker
/// ([`OperatorProfiler::report`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OperatorReport {
    name: String,
    metrics: OperatorMetrics,
    files: Option<Vec<u32>>,
    ungrouped: u64,
    children: Vec<OperatorReport>,
}

/// What a plan did where another process ran it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanReport {
    root: OperatorReport,
    /// the bytes and operations of its reads and writes, by metric name ([`IO_COUNTERS`])
    counters: Vec<(String, u64)>,
}

/// What an operator did in other processes beside its metrics.
#[derive(Debug, Default)]
struct Elsewhere {
    /// the files a scan opened, by their index
    files: Option<BTreeSet<u32>>,
    /// the rows that skipped the first step of an aggregate
    ungrouped: u64,
}

/// The counters that a query's work in other processes adds to.
const IO_COUNTERS: [&str; 4] = [
    "io.total_bytes_read",
    "io.total_read_operations",
    "io.total_bytes_written",
    "io.total_write_operations",
];

/// `Vector::GetDataSize`, near enough: the width of each row's slot (16 for strings, the
/// `string_t`), and of the children of nested types.
fn type_size(ty: &pintaildb_common::types::LogicalType) -> u64 {
    use pintaildb_common::types::PhysicalType as P;
    match ty.physical_type() {
        P::Bool | P::Int8 | P::UInt8 => 1,
        P::Int16 | P::UInt16 => 2,
        P::Int32 | P::UInt32 | P::Float => 4,
        P::Int64 | P::UInt64 | P::Double => 8,
        P::Int128 | P::UInt128 | P::Interval | P::Varchar | P::List => 16,
        P::Struct => ty.struct_children().iter().map(|(_, child)| type_size(child)).sum(),
        P::Array => {
            let child = ty.child_type().map_or(0, type_size);
            child * u64::from(ty.array_size().unwrap_or(0))
        }
        _ => 8,
    }
}

fn chunk_size(chunk: &pintaildb_common::vector::DataChunk) -> u64 {
    let rows = chunk.len() as u64;
    chunk.types().iter().map(|ty| rows * type_size(ty)).sum()
}

/// What the operators of the query running on this thread did, by the address of the operator,
/// and the counters and timings of what it did outside of them (I/O, storage), by metric name.
#[derive(Debug, Default)]
pub struct OperatorProfiler {
    operators: parking_lot::Mutex<HashMap<usize, OperatorMetrics>>,
    /// the copies of an operator that run as other fragments of a distributed plan (`exchange/plan.rs`), by the
    /// address of the one a plan shows: what it shows is the sum of all of them
    copies: parking_lot::Mutex<HashMap<usize, Vec<usize>>>,
    /// what operators did in other processes, by their address
    elsewhere: parking_lot::Mutex<HashMap<usize, Elsewhere>>,
    counters: parking_lot::Mutex<BTreeMap<&'static str, u64>>,
    timings: parking_lot::Mutex<BTreeMap<&'static str, Duration>>,
}

/// `QueryProfiler::AddToMetricCounter` on the profiler of this thread, if there is one.
pub fn add_counter(name: &'static str, amount: u64) {
    if let Some(profiler) = current() {
        *profiler.counters.lock().entry(name).or_default() += amount;
    }
}

/// `QueryProfiler::AddToMetricTiming` on the profiler of this thread, if there is one.
pub fn add_timing(name: &'static str, time: Duration) {
    if let Some(profiler) = current() {
        *profiler.timings.lock().entry(name).or_default() += time;
    }
}

/// `TrackBytesRead`: one read of `bytes` bytes.
pub fn track_read(bytes: usize) {
    add_counter("io.total_bytes_read", bytes as u64);
    add_counter("io.total_read_operations", 1);
}

/// `TrackBytesWritten`: one write of `bytes` bytes.
pub fn track_write(bytes: usize) {
    add_counter("io.total_bytes_written", bytes as u64);
    add_counter("io.total_write_operations", 1);
}

/// Times `body` as the metric `name`.
pub fn time_metric<T>(name: &'static str, body: impl FnOnce() -> T) -> T {
    if current().is_none() {
        return body();
    }
    let start = Instant::now();
    let result = body();
    add_timing(name, start.elapsed());
    result
}

pub fn key(op: &dyn PhysicalOperator) -> usize {
    std::ptr::from_ref(op).cast::<()>() as usize
}

impl OperatorProfiler {
    /// `OperatorProfiler::EndOperator`: `op` took `time` and gave on `rows`.
    pub fn record(
        &self,
        op: &dyn PhysicalOperator,
        time: Duration,
        chunk: &pintaildb_common::vector::DataChunk,
        scanned: bool,
    ) {
        let rows = chunk.len() as u64;
        let size = chunk_size(chunk);
        let mut operators = self.operators.lock();
        let metrics = operators.entry(key(op)).or_default();
        metrics.time += time;
        metrics.rows += rows;
        metrics.size_bytes += size;
        if scanned {
            metrics.rows_scanned += rows;
        }
    }

    /// The rows a scan that counts them read, in place of those it gave on (`TableScanState::rows_scanned`).
    pub fn set_rows_scanned(&self, op: &dyn PhysicalOperator) {
        if let Some(rows) = op.rows_read().filter(|_| is_scan(op)) {
            self.operators.lock().entry(key(op)).or_default().rows_scanned = rows;
        }
    }

    /// A scan read `bytes` of its files (`OperatorProfiler::AddBytesScanned`).
    pub fn add_bytes_scanned(&self, op: &dyn PhysicalOperator, bytes: u64) {
        self.operators.lock().entry(key(op)).or_default().bytes_scanned += bytes;
    }

    /// The exchange sink `op` sent `rows` (the rows a profile shows of it), and frames of `bytes`.
    pub fn add_sent(&self, op: &dyn PhysicalOperator, rows: u64, bytes: u64) {
        let mut operators = self.operators.lock();
        let metrics = operators.entry(key(op)).or_default();
        metrics.rows += rows;
        metrics.bytes_sent += bytes;
    }

    /// `op` took `time`, without giving on rows (a sink taking its input).
    pub fn add_time(&self, op: &dyn PhysicalOperator, time: Duration) {
        self.operators.lock().entry(key(op)).or_default().time += time;
    }

    /// Forgets what operators did so far: those of a plan that is gone can share addresses with
    /// the next one.
    pub fn clear_operators(&self) {
        self.operators.lock().clear();
        self.copies.lock().clear();
        self.elsewhere.lock().clear();
    }

    /// `copy`, and each operator below it, is a copy of `shown` and the one at its place below `shown`: they are
    /// copies of one plan, made for the partitions of a distributed plan.
    pub fn add_copy(&self, shown: &dyn PhysicalOperator, copy: &dyn PhysicalOperator) {
        fn pair(copies: &mut HashMap<usize, Vec<usize>>, shown: &dyn PhysicalOperator, copy: &dyn PhysicalOperator) {
            let (of, copy_key) = (key(shown), key(copy));
            if of == copy_key {
                return;
            }
            let known = copies.entry(of).or_default();
            if !known.contains(&copy_key) {
                known.push(copy_key);
            }
            for (shown, copy) in shown.children().iter().zip(copy.children()) {
                pair(copies, shown.as_ref(), copy.as_ref());
            }
        }
        pair(&mut self.copies.lock(), shown, copy);
    }

    /// What the plan `root`, which ran here, did, for the process that shows it ([`Self::add_report`]).
    pub fn report(&self, root: &dyn PhysicalOperator) -> PlanReport {
        let counters = self.counters.lock();
        PlanReport {
            root: self.operator_report(root),
            counters: IO_COUNTERS
                .iter()
                .filter_map(|&name| Some((name.to_string(), *counters.get(name)?)))
                .collect(),
        }
    }

    fn operator_report(&self, op: &dyn PhysicalOperator) -> OperatorReport {
        OperatorReport {
            name: op.name().to_string(),
            metrics: self.metrics(op),
            files: op.files_opened(),
            ungrouped: op.rows_ungrouped(),
            children: op
                .children()
                .iter()
                .map(|child| self.operator_report(child.as_ref()))
                .collect(),
        }
    }

    /// `shown` also ran in another process, as a copy of the same plan, and did what `report` says. An operator that is
    /// another one there is left out, with those below it.
    pub fn add_report(&self, shown: &dyn PhysicalOperator, report: &PlanReport) {
        fn add(
            operators: &mut HashMap<usize, OperatorMetrics>,
            elsewhere: &mut HashMap<usize, Elsewhere>,
            shown: &dyn PhysicalOperator,
            report: &OperatorReport,
        ) {
            if shown.name() != report.name {
                return;
            }
            operators.entry(key(shown)).or_default().add(&report.metrics);
            let more = elsewhere.entry(key(shown)).or_default();
            more.ungrouped += report.ungrouped;
            if let Some(files) = &report.files {
                more.files.get_or_insert_default().extend(files);
            }
            for (shown, report) in shown.children().iter().zip(&report.children) {
                add(operators, elsewhere, shown.as_ref(), report);
            }
        }
        add(
            &mut self.operators.lock(),
            &mut self.elsewhere.lock(),
            shown,
            &report.root,
        );
        let mut counters = self.counters.lock();
        for (name, amount) in &report.counters {
            if let Some(&name) = IO_COUNTERS.iter().find(|&known| known == name) {
                *counters.entry(name).or_default() += amount;
            }
        }
    }

    /// How many files the scan `op` opened, here and in other processes.
    pub fn files_read(&self, op: &dyn PhysicalOperator) -> Option<usize> {
        let mut files: BTreeSet<u32> = op.files_opened()?.into_iter().collect();
        if let Some(more) = self.elsewhere.lock().get(&key(op)).and_then(|e| e.files.as_ref()) {
            files.extend(more);
        }
        Some(files.len())
    }

    /// The rows that skipped the first step `op` of an aggregate in other processes.
    pub fn ungrouped_elsewhere(&self, op: &dyn PhysicalOperator) -> u64 {
        self.elsewhere.lock().get(&key(op)).map_or(0, |e| e.ungrouped)
    }

    /// The counters and timings it gathered.
    pub fn gathered(&self) -> (BTreeMap<&'static str, u64>, BTreeMap<&'static str, Duration>) {
        (self.counters.lock().clone(), self.timings.lock().clone())
    }

    /// What `op` did, with what its copies did.
    pub fn metrics(&self, op: &dyn PhysicalOperator) -> OperatorMetrics {
        fn sum(
            at: usize,
            operators: &HashMap<usize, OperatorMetrics>,
            copies: &HashMap<usize, Vec<usize>>,
        ) -> OperatorMetrics {
            let mut metrics = operators.get(&at).copied().unwrap_or_default();
            for &copy in copies.get(&at).map_or(&[][..], Vec::as_slice) {
                metrics.add(&sum(copy, operators, copies));
            }
            metrics
        }
        let copies = self.copies.lock();
        sum(key(op), &self.operators.lock(), &copies)
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<OperatorProfiler>>> = const { RefCell::new(None) };
}

/// The profiler of the query running on this thread, if it is profiled.
pub fn current() -> Option<Arc<OperatorProfiler>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Runs `body` with `profiler` gathering what the operators do on this thread.
pub fn with_profiler<T>(profiler: Option<Arc<OperatorProfiler>>, body: impl FnOnce() -> T) -> T {
    let previous = CURRENT.with(|current| std::mem::replace(&mut *current.borrow_mut(), profiler));
    let result = body();
    CURRENT.with(|current| *current.borrow_mut() = previous);
    result
}

/// Times `body` for `op`, if a profiler is on.
pub fn timed<T>(profiler: Option<&OperatorProfiler>, body: impl FnOnce() -> T) -> (T, Duration) {
    if profiler.is_none() {
        return (body(), Duration::ZERO);
    }
    let start = Instant::now();
    let result = body();
    (result, start.elapsed())
}

/// Whether `op` reads rows from storage or a file, which then count as scanned.
pub fn is_scan(op: &dyn PhysicalOperator) -> bool {
    matches!(op.name(), "TABLE_SCAN" | "READ_CSV" | "READ_JSON" | "READ_PARQUET")
}

/// `PhysicalOperatorType` of an operator: the table functions are TABLE_SCANs.
pub fn operator_type(op: &dyn PhysicalOperator) -> &'static str {
    match op.name() {
        "READ_CSV" | "READ_JSON" | "READ_PARQUET" | "RANGE" => "TABLE_SCAN",
        name => name,
    }
}

/// `PhysicalOperator::GetName`: a table scan is a SEQ_SCAN, a table function its name.
pub fn operator_name(op: &dyn PhysicalOperator) -> &'static str {
    match op.name() {
        "TABLE_SCAN" => "SEQ_SCAN",
        name => name,
    }
}

/// `QueryProfiler::OperatorRequiresProfiling` with `profiling_coverage = 'SELECT'`; and the gather of a distributed plan,
/// whose fragments would have no one operator above them without it.
pub fn select_operator(op_type: &str) -> bool {
    matches!(
        op_type,
        "ORDER_BY"
            | "RESERVOIR_SAMPLE"
            | "STREAMING_SAMPLE"
            | "LIMIT"
            | "LIMIT_PERCENT"
            | "STREAMING_LIMIT"
            | "TOP_N"
            | "WINDOW"
            | "UNNEST"
            | "UNGROUPED_AGGREGATE"
            | "HASH_GROUP_BY"
            | "PERFECT_HASH_GROUP_BY"
            | "FILTER"
            | "PROJECTION"
            | "COPY_TO_FILE"
            | "TABLE_SCAN"
            | "CHUNK_SCAN"
            | "DELIM_SCAN"
            | "EXPRESSION_SCAN"
            | "BLOCKWISE_NL_JOIN"
            | "NESTED_LOOP_JOIN"
            | "HASH_JOIN"
            | "CROSS_PRODUCT"
            | "PIECEWISE_MERGE_JOIN"
            | "IE_JOIN"
            | "LEFT_DELIM_JOIN"
            | "RIGHT_DELIM_JOIN"
            | "UNION"
            | "CTE"
            | "CTE_SCAN"
            | "REC_CTE"
            | "RECURSIVE_KEY_CTE"
            | "RECURSIVE_KEY_JOIN"
            | "EMPTY_RESULT"
            | "EXTENSION"
            | "FRAGMENT_GATHER"
    )
}

// ---------------------------------------------------------------------------------------------------------------
// The profile
// ---------------------------------------------------------------------------------------------------------------

/// A value of a metric.
#[derive(Debug, Clone)]
pub enum Metric {
    Double(f64),
    UBigInt(u64),
    Text(String),
    /// `extra_info`: names to their text
    Map(Vec<(String, String)>),
}

/// `ProfilingNode`: an operator of the profile, and the ones it reads.
#[derive(Debug, Clone)]
pub struct ProfileNode {
    pub op_type: String,
    pub name: String,
    pub extra_info: Vec<(String, String)>,
    pub metrics: OperatorMetrics,
    /// of a table scan: the row groups it scanned, of those it could have
    pub row_groups: (u64, u64),
    /// of a scan that counts the bytes it reads, those it read (`bytes_scanned_reported`)
    pub bytes_scanned: Option<u64>,
    pub children: Vec<ProfileNode>,
}

impl ProfileNode {
    /// The tree of `op`, with what the profiler saw of each operator. With `select_coverage`, the
    /// operators C++ doesn't profile then are left out, their children taking their place.
    pub fn of(op: &dyn PhysicalOperator, profiler: &OperatorProfiler, select_coverage: bool) -> Vec<ProfileNode> {
        Self::of_with(op, profiler, select_coverage, None)
    }

    /// [`ProfileNode::of`], with the details EXPLAIN shows of each operator, by its address, as its `extra_info`.
    pub fn of_with(
        op: &dyn PhysicalOperator,
        profiler: &OperatorProfiler,
        select_coverage: bool,
        infos: Option<&std::collections::HashMap<usize, Vec<(String, String)>>>,
    ) -> Vec<ProfileNode> {
        let details = |op: &dyn PhysicalOperator| -> Vec<(String, String)> {
            if let Some(info) = infos.and_then(|infos| infos.get(&key(op))) {
                return info.iter().filter(|(_, value)| !value.is_empty()).cloned().collect();
            }
            op.explain_details()
                .into_iter()
                .enumerate()
                .map(|(i, detail)| match detail.split_once(": ") {
                    Some((key, value)) => (key.to_string(), value.to_string()),
                    None => (format!("{i}"), detail),
                })
                .collect()
        };
        // `CollapseSecureViews`: of a secure view only the boundary is left, with the time of all that is inside it;
        // the other metrics of what is inside describe the view's contents and are dropped
        if op.name() == "SECURE_VIEW" {
            fn subtree_time(op: &dyn PhysicalOperator, profiler: &OperatorProfiler) -> Duration {
                op.children()
                    .iter()
                    .map(|child| profiler.metrics(child.as_ref()).time + subtree_time(child.as_ref(), profiler))
                    .sum()
            }
            let mut metrics = profiler.metrics(op);
            metrics.time += subtree_time(op, profiler);
            return vec![ProfileNode {
                op_type: operator_type(op).to_string(),
                name: operator_name(op).to_string(),
                extra_info: details(op),
                metrics,
                row_groups: (0, 0),
                bytes_scanned: None,
                children: Vec::new(),
            }];
        }
        let children: Vec<ProfileNode> = op
            .children()
            .iter()
            .flat_map(|child| Self::of_with(child.as_ref(), profiler, select_coverage, infos))
            .collect();
        let op_type = operator_type(op);
        if op.name() == "COLUMN_SELECT" || (select_coverage && !select_operator(op_type)) {
            return children;
        }
        let extra_info = details(op);
        vec![ProfileNode {
            op_type: op_type.to_string(),
            name: operator_name(op).to_string(),
            extra_info,
            metrics: profiler.metrics(op),
            row_groups: op
                .row_groups_scanned()
                .map_or((0, 0), |(scanned, total)| (scanned as u64, total as u64)),
            bytes_scanned: op.reports_bytes_scanned().then(|| profiler.metrics(op).bytes_scanned),
            children,
        }]
    }

    /// `query.total_bytes_scanned`: the bytes the scans of the tree read, unless one of them doesn't count them
    /// (`HasScanWithoutBytesScanned`).
    pub fn total_bytes_scanned(&self) -> Option<u64> {
        if self.op_type == "TABLE_SCAN" && self.bytes_scanned.is_none() {
            return None;
        }
        let mut total = self.bytes_scanned.unwrap_or(0);
        for child in &self.children {
            total += child.total_bytes_scanned()?;
        }
        Some(total)
    }

    /// `MergeOperatorMeasurements`: the sums over the tree.
    pub fn totals(&self) -> OperatorMetrics {
        let mut total = self.metrics;
        for child in &self.children {
            let sub = child.totals();
            total.time += sub.time;
            total.rows += sub.rows;
            total.rows_scanned += sub.rows_scanned;
            total.size_bytes += sub.size_bytes;
        }
        total
    }
}

/// `GatheredMetrics`: which metrics `tracked_metrics` asks for.
#[derive(Debug, Clone)]
pub struct TrackedMetrics {
    patterns: Vec<String>,
}

impl TrackedMetrics {
    pub fn new(patterns: Vec<String>) -> Self {
        Self { patterns }
    }

    /// `MetricIsTracked`: `*`, an exact name, a `prefix*`, or another glob.
    pub fn is_tracked(&self, key: &str) -> bool {
        self.patterns.iter().any(|pattern| {
            pattern == "*" || pattern == key || super::file_system::glob_match(key.as_bytes(), pattern.as_bytes())
        })
    }

    /// Whether any metric of the operators is tracked (`AnyOperatorMetricTracked`).
    pub fn any_operator_metric(&self) -> bool {
        [
            "type",
            "name",
            "timing",
            "intermediate_rows",
            "intermediate_size_bytes",
            "rows_scanned",
            "row_groups_scanned",
            "total_row_groups_to_scan",
            "bytes_scanned",
            "extra_info",
        ]
        .iter()
        .any(|metric| self.is_tracked(&format!("operator.{metric}")))
    }
}

/// A query's profile: its metrics by their dotted names, and its operators.
#[derive(Debug, Clone)]
pub struct QueryProfile {
    pub metrics: BTreeMap<String, Metric>,
    pub root: Option<ProfileNode>,
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn metric_json(metric: &Metric) -> String {
    match metric {
        Metric::Double(value) if value.is_finite() => format!("{value}"),
        Metric::Double(_) => "null".to_string(),
        Metric::UBigInt(value) => value.to_string(),
        Metric::Text(text) => json_string(text),
        Metric::Map(entries) => {
            let fields: Vec<String> = entries
                .iter()
                .map(|(key, value)| format!("{}: {}", json_string(key), json_string(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

/// A nested object of metrics, as `AddMetricToResult` builds it from the dotted names.
#[derive(Default)]
struct JsonObject {
    entries: Vec<(String, JsonEntry)>,
}

enum JsonEntry {
    Value(String),
    Object(JsonObject),
}

impl JsonObject {
    fn add(&mut self, key: &str, value: String) {
        match key.split_once('.') {
            None => self.entries.push((key.to_string(), JsonEntry::Value(value))),
            Some((prefix, rest)) => {
                let position = self
                    .entries
                    .iter()
                    .position(|(k, entry)| k == prefix && matches!(entry, JsonEntry::Object(_)));
                let index = match position {
                    Some(index) => index,
                    None => {
                        self.entries
                            .push((prefix.to_string(), JsonEntry::Object(JsonObject::default())));
                        self.entries.len() - 1
                    }
                };
                if let JsonEntry::Object(object) = &mut self.entries[index].1 {
                    object.add(rest, value);
                }
            }
        }
    }

    fn render(&self, indent: usize, out: &mut String) {
        out.push_str("{\n");
        for (i, (key, entry)) in self.entries.iter().enumerate() {
            out.push_str(&"    ".repeat(indent + 1));
            out.push_str(&json_string(key));
            out.push_str(": ");
            match entry {
                JsonEntry::Value(value) => out.push_str(value),
                JsonEntry::Object(object) => object.render(indent + 1, out),
            }
            if i + 1 < self.entries.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str(&"    ".repeat(indent));
        out.push('}');
    }
}

fn seconds(duration: Duration) -> Metric {
    Metric::Double(duration.as_secs_f64())
}

/// `OperatorMetrics::GetMetrics`: an operator's tracked metrics by name, under their legacy names with `legacy`
/// (followed by the cumulative ones of `LegacyOperatorToResultTree`).
fn operator_metrics(node: &ProfileNode, tracked: &TrackedMetrics, legacy: bool) -> Vec<(String, Metric)> {
    let mut result = Vec::new();
    let scan = node.op_type == "TABLE_SCAN";
    let mut metrics = vec![
        ("type", Metric::Text(node.op_type.clone()), "operator_type"),
        ("name", Metric::Text(node.name.clone()), "operator_name"),
        ("timing", seconds(node.metrics.time), "operator_timing"),
        (
            "intermediate_rows",
            Metric::UBigInt(node.metrics.rows),
            "operator_cardinality",
        ),
        (
            "intermediate_size_bytes",
            Metric::UBigInt(node.metrics.size_bytes),
            "result_set_size",
        ),
    ];
    // `OperatorMetrics::GetMetrics`: what only a table scan has
    if scan {
        metrics.push((
            "rows_scanned",
            Metric::UBigInt(node.metrics.rows_scanned),
            "operator_rows_scanned",
        ));
        metrics.push(("row_groups_scanned", Metric::UBigInt(node.row_groups.0), ""));
        metrics.push(("total_row_groups_to_scan", Metric::UBigInt(node.row_groups.1), ""));
        if let Some(bytes) = node.bytes_scanned {
            metrics.push(("bytes_scanned", Metric::UBigInt(bytes), ""));
        }
    }
    metrics.push(("extra_info", Metric::Map(node.extra_info.clone()), "extra_info"));
    for (name, value, legacy_name) in metrics {
        if !tracked.is_tracked(&format!("operator.{name}")) {
            continue;
        }
        if legacy {
            if !legacy_name.is_empty() {
                result.push((legacy_name.to_string(), value));
            }
        } else {
            result.push((name.to_string(), value));
        }
    }
    if legacy {
        let totals = node.totals();
        for (name, value) in [
            ("cpu_time", seconds(totals.time)),
            ("cumulative_cardinality", Metric::UBigInt(totals.rows)),
            ("cumulative_rows_scanned", Metric::UBigInt(totals.rows_scanned)),
        ] {
            result.push((name.to_string(), value));
        }
    }
    result
}

/// `OperatorToResultTree`: an operator's tracked metrics, and its children.
fn operator_json(node: &ProfileNode, tracked: &TrackedMetrics, legacy: bool) -> JsonObject {
    let mut object = JsonObject::default();
    for (name, value) in operator_metrics(node, tracked, legacy) {
        object.entries.push((name, JsonEntry::Value(metric_json(&value))));
    }
    let children: Vec<String> = node
        .children
        .iter()
        .map(|child| {
            let mut out = String::new();
            operator_json(child, tracked, legacy).render(0, &mut out);
            out
        })
        .collect();
    if !children.is_empty() {
        object.entries.push((
            "children".to_string(),
            JsonEntry::Value(format!("[{}]", children.join(", "))),
        ));
    }
    // `QueryProfileResultToJSON`: the keys in order, the values before what nests
    let nested = |(key, entry): &(String, JsonEntry)| match entry {
        JsonEntry::Object(_) => true,
        JsonEntry::Value(text) => key == "children" || text.starts_with('{') || text.starts_with('['),
    };
    object
        .entries
        .sort_by(|a, b| nested(a).cmp(&nested(b)).then_with(|| a.0.cmp(&b.0)));
    object
}

/// The names C++'s legacy format gives the query's metrics (`ToLegacyResultTree`).
const LEGACY_NAMES: [(&str, &str); 14] = [
    ("total_bytes_written", "io.total_bytes_written"),
    ("total_write_operations", "io.total_write_operations"),
    ("total_bytes_read", "io.total_bytes_read"),
    ("total_read_operations", "io.total_read_operations"),
    ("result_set_size", "query.total_intermediate_size_bytes"),
    ("latency", "query.total_time"),
    ("commit_local_storage_latency", "storage.commit_local_storage_latency"),
    ("query_name", "query.sql"),
    ("cpu_time", "query.cpu_time"),
    ("checkpoint_latency", "storage.checkpoint_latency"),
    ("cumulative_cardinality", "query.total_intermediate_rows"),
    ("write_to_wal_latency", "storage.write_to_wal_latency"),
    ("blocked_thread_time", "system.blocked_thread_time"),
    ("cumulative_rows_scanned", "query.total_rows_scanned"),
];

/// `QueryProfileResult`: a node of the tree of a profile, which `QueryProfiler::ToJSON` renders as JSON and the C API
/// walks (`pintaildb_get_profiling_info`).
#[derive(Debug, Clone)]
pub struct ProfileResult {
    /// the key in the object it is in; empty for an item of a list and for the root
    pub key: String,
    pub kind: ProfileResultKind,
}

/// `QueryProfileResultKind`, with what each kind holds.
#[derive(Debug, Clone)]
pub enum ProfileResultKind {
    Value(pintaildb_common::value::Value),
    List(Vec<ProfileResult>),
    Object(Vec<ProfileResult>),
}

impl ProfileResult {
    fn object(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            kind: ProfileResultKind::Object(Vec::new()),
        }
    }

    /// The children of an object or a list; none of a value.
    pub fn children(&self) -> &[ProfileResult] {
        match &self.kind {
            ProfileResultKind::List(children) | ProfileResultKind::Object(children) => children,
            ProfileResultKind::Value(_) => &[],
        }
    }

    fn push(&mut self, child: ProfileResult) {
        if let ProfileResultKind::List(children) | ProfileResultKind::Object(children) = &mut self.kind {
            children.push(child);
        }
    }

    /// `AddValue`.
    fn add_value(&mut self, key: &str, metric: &Metric) {
        self.push(ProfileResult {
            key: key.to_string(),
            kind: ProfileResultKind::Value(metric_value(metric)),
        });
    }

    /// `MetricsToProfileResult` of one metric: under the objects its dotted name names.
    fn add_metric(&mut self, key: &str, metric: &Metric) {
        match key.split_once('.') {
            None => self.add_value(key, metric),
            Some((prefix, rest)) => {
                let ProfileResultKind::Object(children) = &mut self.kind else {
                    return;
                };
                let index = match children
                    .iter()
                    .position(|c| c.key == prefix && matches!(c.kind, ProfileResultKind::Object(_)))
                {
                    Some(index) => index,
                    None => {
                        children.push(ProfileResult::object(prefix));
                        children.len() - 1
                    }
                };
                children[index].add_metric(rest, metric);
            }
        }
    }
}

/// The value of a metric (`Value` of `GetMetrics`): an `extra_info` is a MAP of VARCHARs.
fn metric_value(metric: &Metric) -> pintaildb_common::value::Value {
    use pintaildb_common::types::LogicalType;
    use pintaildb_common::value::{Value, ValueData};
    match metric {
        Metric::Double(value) => Value::double(*value),
        Metric::UBigInt(value) => Value::ubigint(*value),
        Metric::Text(text) => Value::varchar(text.as_str()),
        Metric::Map(entries) => {
            let ty = LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
            let entry_type = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let entries = entries
                .iter()
                .filter_map(|(key, value)| {
                    Value::new(
                        entry_type.clone(),
                        ValueData::Struct(vec![Value::varchar(key.as_str()), Value::varchar(value.as_str())]),
                    )
                    .ok()
                })
                .collect();
            Value::new(ty, ValueData::List(entries)).unwrap_or_else(|_| Value::sql_null())
        }
    }
}

/// `OperatorToResultTree` (and `LegacyOperatorToResultTree`) into `result`, an object.
fn operator_result(node: &ProfileNode, tracked: &TrackedMetrics, legacy: bool, result: &mut ProfileResult) {
    for (name, value) in operator_metrics(node, tracked, legacy) {
        result.add_value(&name, &value);
    }
    if !node.children.is_empty() {
        let mut children = ProfileResult {
            key: "children".to_string(),
            kind: ProfileResultKind::List(Vec::new()),
        };
        for child in &node.children {
            let mut child_result = ProfileResult::object("");
            operator_result(child, tracked, legacy, &mut child_result);
            children.push(child_result);
        }
        result.push(children);
    }
}

impl QueryProfile {
    /// `QueryProfiler::ToResultTree` (or `ToLegacyResultTree`): the tree [`QueryProfile::to_json`] renders.
    pub fn to_result_tree(&self, tracked: &TrackedMetrics, legacy: bool) -> ProfileResult {
        let mut result = ProfileResult::object("");
        if self.root.is_none() && !self.metrics.contains_key("query.sql") {
            result.add_value("result", &Metric::Text("empty".to_string()));
        } else if legacy {
            for (legacy_name, name) in LEGACY_NAMES {
                if let Some(value) = self.metrics.get(name) {
                    result.add_value(legacy_name, value);
                }
            }
            if let Some(root) = &self.root {
                result.add_value("rows_returned", &Metric::UBigInt(root.metrics.rows));
                let mut children = ProfileResult {
                    key: "children".to_string(),
                    kind: ProfileResultKind::List(Vec::new()),
                };
                let mut operator = ProfileResult::object("");
                operator_result(root, tracked, true, &mut operator);
                children.push(operator);
                result.push(children);
            }
        } else {
            for (name, value) in &self.metrics {
                if tracked.is_tracked(name) {
                    result.add_metric(name, value);
                }
            }
            if let Some(root) = &self.root
                && tracked.any_operator_metric()
            {
                let mut operators = ProfileResult {
                    key: "operator".to_string(),
                    kind: ProfileResultKind::List(Vec::new()),
                };
                let mut operator = ProfileResult::object("");
                operator_result(root, tracked, false, &mut operator);
                operators.push(operator);
                result.push(operators);
            }
        }
        result
    }

    /// `QueryProfiler::ToJSON` of `ToResultTree`, or of `ToLegacyResultTree`.
    pub fn to_json(&self, tracked: &TrackedMetrics, legacy: bool) -> String {
        let mut object = JsonObject::default();
        if self.root.is_none() && !self.metrics.contains_key("query.sql") {
            object
                .entries
                .push(("result".to_string(), JsonEntry::Value(json_string("empty"))));
        } else if legacy {
            for (legacy_name, name) in LEGACY_NAMES {
                if let Some(value) = self.metrics.get(name) {
                    object
                        .entries
                        .push((legacy_name.to_string(), JsonEntry::Value(metric_json(value))));
                }
            }
            if let Some(root) = &self.root {
                object.entries.push((
                    "rows_returned".to_string(),
                    JsonEntry::Value(root.metrics.rows.to_string()),
                ));
                let mut out = String::new();
                operator_json(root, tracked, true).render(1, &mut out);
                object
                    .entries
                    .push(("children".to_string(), JsonEntry::Value(format!("[{out}]"))));
            }
        } else {
            for (name, value) in &self.metrics {
                if tracked.is_tracked(name) {
                    object.add(name, metric_json(value));
                }
            }
            if let Some(root) = &self.root
                && tracked.any_operator_metric()
            {
                let mut out = String::new();
                operator_json(root, tracked, false).render(1, &mut out);
                object
                    .entries
                    .push(("operator".to_string(), JsonEntry::Value(format!("[{out}]"))));
            }
        }
        let mut out = String::new();
        object.render(0, &mut out);
        out
    }
}
