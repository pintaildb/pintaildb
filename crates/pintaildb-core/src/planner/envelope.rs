//! The envelope of a plan fragment (`docs/DISTRIBUTED.md` §3): what a worker is sent to run one copy of a fragment.
//! The distributed planner (`optimizer/distribute.rs`) puts exchanges into a plan; [`cut`] cuts the part of the plan
//! below a gather at its exchanges into fragments, each run once for each partition its placeholders and split scans
//! read, as `execution/exchange/plan.rs` runs them. An envelope holds:
//!
//! - the logical plan of one copy, in the native format of [`crate::planner::fragment`], whose placeholder exchanges
//!   and split scans read that copy's partition;
//! - the contract of the exchange it writes ([`ExchangeContract`]): how its rows are placed (by the hash of which
//!   columns, in turn, all to one, to all), into how many partitions, from how many producers, with which columns;
//! - the build that wrote it, which a worker checks against its own ([`Capabilities::check`]) before it reads the
//!   plan: the layout of a fragment has no field ids, so only the same build reads it.
//!
//! An exchange that gathers in the middle of a region (below the one row of a scalar subquery, say) is cut as well: it
//! is an exchange of one partition, which the one copy of the region reads. Not where what one of them gathers shares
//! state with the rest of the region ([`stands_alone`]), such as the rows of a delim join above it: then the regions run
//! them as gathers of their own, which start their fragments when they run, as `execution/exchange/plan.rs` does. So
//! the fragment around one holds an exchange that is no placeholder and is not written, and stays with the
//! coordinator, while the workers may run those below it.

use crate::execution::file_versions::SeenVersion;
use crate::execution::multi_file::FileList;
use crate::planner::fragment::{self, RoundTrip, TableLookup};
use crate::planner::logical::{ExchangePartitioning, ExchangeSource, LogicalOperator, LogicalOperatorKind};
use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// What an envelope starts with.
const MAGIC: &[u8; 4] = b"PTLE";

/// The build of this process: the fragments of one build are read only by the same build. A build may name itself
/// with `PINTAILDB_BUILD_ID` when it is compiled (a release names its commit); otherwise its version, its target and
/// the version of the fragment layout name it.
pub fn build_id() -> String {
    match option_env!("PINTAILDB_BUILD_ID") {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => format!(
            "pintaildb-{}-{}-{}-fragment-{}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::ARCH,
            std::env::consts::OS,
            fragment::VERSION
        ),
    }
}

/// What a worker can run, which it registers with the coordinator (`docs/DISTRIBUTED.md` §3, the capability check):
/// its build, and the extensions it has loaded with their versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub build: String,
    pub extensions: Vec<(String, String)>,
}

impl Capabilities {
    /// This process, with `extensions` loaded.
    pub fn of_this_build(extensions: Vec<(String, String)>) -> Self {
        Self {
            build: build_id(),
            extensions,
        }
    }

    /// Whether a worker of these capabilities can run the envelope `bytes`: one of its own build. It reads only the
    /// envelope's header, so an envelope of another layout is refused, not misread.
    pub fn check(&self, bytes: &[u8]) -> Result<()> {
        let build = envelope_build(bytes)?;
        if build != self.build {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "a worker of build {} cannot run a fragment of build {build}",
                    self.build
                ),
            ));
        }
        Ok(())
    }
}

/// How the rows an exchange is given reach its readers: the contract between the fragments that write it and those
/// that read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeContract {
    /// which exchange of the cut
    pub exchange: u32,
    pub partitioning: ExchangePartitioning,
    pub partitions: usize,
    /// how many copies of a fragment write it: a reader has all rows once each has finished
    pub producers: usize,
    /// the columns of the rows
    pub types: Vec<LogicalType>,
}

/// One copy of a fragment, as it is sent to a worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FragmentEnvelope {
    /// the build that cut it, first, so that [`Capabilities::check`] reads it alone
    pub build: String,
    /// which fragment of the cut, and which of its copies: the partition its placeholders and split scans read
    pub fragment: u32,
    pub copy: usize,
    pub copies: usize,
    /// the query its exchanges belong to, which tells them from those of other queries on the same transport
    pub query: u64,
    /// the settings of the session that the plan reads as it runs
    pub session: SessionSettings,
    /// the exchange it writes
    pub output: ExchangeContract,
    pub plan: LogicalOperator,
}

/// What a fragment reads of its session as it runs, which a worker sets before it runs the fragment: the time zone
/// (`TimeZone`) with its calendar and `disable_timestamptz_casts`, and the threads the query may use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSettings {
    pub time_zone: Option<String>,
    pub calendar: String,
    pub disable_timestamptz_casts: bool,
    /// the most threads a copy of a fragment runs on, where the session lowered `threads`; 0 for all the worker has
    pub threads: usize,
}

impl SessionSettings {
    /// The settings of the session this thread runs a statement for.
    pub fn of_this_session() -> Self {
        match pintaildb_common::timezone::current() {
            Some(zone) => Self {
                time_zone: Some(zone.name.clone()),
                calendar: zone.calendar.to_string(),
                disable_timestamptz_casts: zone.disable_timestamptz_casts,
                threads: 0,
            },
            None => Self::default(),
        }
    }

    /// The time zone of these settings, as the session had it.
    pub fn zone(&self) -> Result<Option<Arc<pintaildb_common::timezone::Zone>>> {
        let Some(name) = &self.time_zone else {
            return Ok(None);
        };
        let mut zone = pintaildb_common::timezone::find_zone(name)?;
        crate::function::icu::calendared::register();
        let calendar = pintaildb_common::timezone::find_calendar(&self.calendar).unwrap_or("gregorian");
        let zone_mut = Arc::make_mut(&mut zone);
        zone_mut.calendar = calendar;
        zone_mut.disable_timestamptz_casts = self.disable_timestamptz_casts;
        Ok(Some(zone))
    }
}

/// What [`cut`] makes of a region.
pub enum Cut {
    /// nothing below the gather is split: the region runs as it is
    Whole(Box<LogicalOperator>),
    Fragments(CutPlan),
}

/// The fragments of one gather.
pub struct CutPlan {
    /// the exchanges, by their number
    pub exchanges: Vec<ExchangeContract>,
    /// every copy of every fragment, those that write an exchange before those that read it; the gather's last
    pub fragments: Vec<FragmentEnvelope>,
    /// the exchange that gathers the rows, which the plan above reads
    pub gather: u32,
}

/// Cuts `region`, the part of a plan below a gather (or below a split exchange with no gather above it), at its
/// exchanges: each region between exchanges becomes a fragment, with a copy for each partition of the split
/// exchanges and split scans at its frontier, and each exchange a placeholder in the fragments that read it. The gathers
/// in the middle of it are cut too where all of them can be.
pub fn cut(region: LogicalOperator) -> Cut {
    let gathers = cuts_gathers(&region);
    cut_with(region, gathers)
}

/// Whether [`cut`] cuts gathers in the middle of `region`: it has some, what each gathers stands alone, and the region
/// makes no rows that its operators share. Those it only reads (of a CTE around it) are there before it starts. A caller
/// may then hold a copy of the region: that is one more holder of such rows, which others outside of it hold anyway.
pub fn cuts_gathers(region: &LogicalOperator) -> bool {
    let mut gathers = Vec::new();
    middle_gathers(region, &mut gathers);
    !gathers.is_empty() && gathers.into_iter().all(stands_alone) && only_reads_rows(region)
}

/// [`cut`], which leaves the gathers in the middle of `region` to the fragments that hold them: for workers that can
/// run what those gather, but not all of the region.
pub fn cut_above_gathers(region: LogicalOperator) -> Cut {
    cut_with(region, false)
}

/// [`cut`], the gathers in the middle too if `gathers`.
fn cut_with(region: LogicalOperator, gathers: bool) -> Cut {
    let mut cutter = Cutter {
        gathers,
        build: build_id(),
        session: SessionSettings::of_this_session(),
        exchanges: Vec::new(),
        fragments: Vec::new(),
        next_fragment: 0,
    };
    let types = region.types();
    let mut copies = cutter.instantiate(region);
    if copies.len() == 1 && cutter.exchanges.is_empty() {
        return Cut::Whole(Box::new(copies.pop().expect("a region has a copy")));
    }
    let gather = cutter.open(ExchangePartitioning::Gather, 1, copies.len(), types);
    cutter.write(copies, gather);
    Cut::Fragments(CutPlan {
        exchanges: cutter.exchanges,
        fragments: cutter.fragments,
        gather,
    })
}

struct Cutter {
    /// whether gathers are cut too
    gathers: bool,
    build: String,
    session: SessionSettings,
    exchanges: Vec<ExchangeContract>,
    fragments: Vec<FragmentEnvelope>,
    next_fragment: u32,
}

impl Cutter {
    fn open(
        &mut self,
        partitioning: ExchangePartitioning,
        partitions: usize,
        producers: usize,
        types: Vec<LogicalType>,
    ) -> u32 {
        let exchange = self.exchanges.len() as u32;
        self.exchanges.push(ExchangeContract {
            exchange,
            partitioning,
            partitions,
            producers,
            types,
        });
        exchange
    }

    /// Makes `copies` the copies of a fragment that writes `exchange`.
    fn write(&mut self, copies: Vec<LogicalOperator>, exchange: u32) {
        let fragment = self.next_fragment;
        self.next_fragment += 1;
        let count = copies.len();
        let output = self.exchanges[exchange as usize].clone();
        for (copy, plan) in copies.into_iter().enumerate() {
            self.fragments.push(FragmentEnvelope {
                build: self.build.clone(),
                fragment,
                copy,
                copies: count,
                query: 0,
                session: self.session.clone(),
                output: output.clone(),
                plan,
            });
        }
    }

    /// The copies of `region`, one for each partition of the split exchanges and split scans at its frontier, or one
    /// when there is none; what those exchanges split becomes fragments that write them.
    fn instantiate(&mut self, mut region: LogicalOperator) -> Vec<LogicalOperator> {
        let partitions = frontier_partitions(&region);
        self.bind_frontier(&mut region, partitions.is_none());
        match partitions {
            None => vec![region],
            Some(partitions) => (0..partitions)
                .map(|partition| {
                    let mut copy = region.clone();
                    set_partition(&mut copy, partition);
                    copy
                })
                .collect(),
        }
    }

    /// Replaces each exchange of the region below `op` with a placeholder of it, which reads partition 0, and makes the
    /// fragments that write it. A gather below stays where gathers are not cut: it starts its fragments when it runs,
    /// after what is above it in the region has done what they need (a delim join has its rows), as fragments of this
    /// cut, which all start at once, would not. So does one in a region of several copies (not `one_copy`), each of
    /// which needs all of its rows.
    fn bind_frontier(&mut self, op: &mut LogicalOperator, one_copy: bool) {
        if let LogicalOperatorKind::ScanSplit { .. } = op.kind {
            return;
        }
        let LogicalOperatorKind::Exchange {
            partitioning,
            partitions,
            source: None,
        } = &op.kind
        else {
            for child in &mut op.children {
                self.bind_frontier(child, one_copy);
            }
            return;
        };
        let gathers = matches!(partitioning, ExchangePartitioning::Gather);
        if gathers && !(one_copy && self.gathers) {
            return;
        }
        let (partitioning, partitions) = (partitioning.clone(), if gathers { 1 } else { *partitions });
        let child = op.children.pop().expect("an exchange has a child");
        let (types, bindings) = (child.types(), child.column_bindings());
        let producers = self.instantiate(child);
        let exchange = self.open(partitioning, partitions, producers.len(), types.clone());
        self.write(producers, exchange);
        if let LogicalOperatorKind::Exchange { source, .. } = &mut op.kind {
            *source = Some(ExchangeSource {
                exchange,
                partition: 0,
                types,
                bindings,
                location: fragment::unbound_location(),
            });
        }
    }
}

/// What the topmost gathers in the plan `op` gather; those below them are part of it.
fn middle_gathers<'a>(op: &'a LogicalOperator, gathered: &mut Vec<&'a LogicalOperator>) {
    match &op.kind {
        LogicalOperatorKind::Exchange {
            partitioning: ExchangePartitioning::Gather,
            source: None,
            ..
        } => gathered.push(&op.children[0]),
        _ => op.children.iter().for_each(|child| middle_gathers(child, gathered)),
    }
}

/// Whether the rows of `op`, which makes no shared ones ([`only_reads_rows`]), depend on nothing that the rest of its plan does
/// while it runs, so that it may start at once, and elsewhere: no scan has a filter that a join or a Top-N above it
/// sets, and no expression has a subquery, whose plan may.
fn stands_alone(op: &LogicalOperator) -> bool {
    use crate::planner::expression::BoundExprKind;
    let scan_filters: &[_] = match &op.kind {
        LogicalOperatorKind::Get { filters, .. } => filters,
        LogicalOperatorKind::ParquetScan { scan, .. } => &scan.filters,
        _ => &[],
    };
    let mut tied = false;
    for expression in op.expressions().into_iter().chain(scan_filters) {
        expression.walk(&mut |e| {
            tied |= matches!(
                e.kind,
                BoundExprKind::TopNFilter { .. } | BoundExprKind::JoinFilter { .. } | BoundExprKind::Subquery { .. }
            );
        });
    }
    !tied && op.children.iter().all(stands_alone)
}

/// How many copies the region below `op` runs as: the partitions of the split exchanges and split scans at its
/// frontier, which are the same; none where it has none, and runs once.
fn frontier_partitions(op: &LogicalOperator) -> Option<usize> {
    match &op.kind {
        LogicalOperatorKind::ScanSplit { partitions, .. } => Some(*partitions),
        LogicalOperatorKind::Exchange {
            partitioning,
            partitions,
            source: None,
        } => (!matches!(partitioning, ExchangePartitioning::Gather)).then_some(*partitions),
        _ => {
            let mut found = None;
            for child in &op.children {
                if let Some(partitions) = frontier_partitions(child) {
                    debug_assert!(found.is_none_or(|p| p == partitions));
                    found = Some(partitions);
                }
            }
            found
        }
    }
}

/// Points the placeholders and scan splits of a copy of a region at its partition.
fn set_partition(op: &mut LogicalOperator, partition: usize) {
    match &mut op.kind {
        LogicalOperatorKind::Exchange {
            source: Some(source), ..
        } => source.partition = partition,
        LogicalOperatorKind::ScanSplit { partition: at, .. } => *at = partition,
        _ => {}
    }
    for child in &mut op.children {
        set_partition(child, partition);
    }
}

/// Places each placeholder of `plan` at `location`: where the worker that runs it finds the exchanges.
pub fn bind_placeholders(plan: &mut LogicalOperator, location: &Arc<dyn std::any::Any + Send + Sync>) {
    if let LogicalOperatorKind::Exchange {
        source: Some(source), ..
    } = &mut plan.kind
    {
        source.location = Arc::clone(location);
    }
    for child in &mut plan.children {
        bind_placeholders(child, location);
    }
}

/// The exchanges the placeholders of `plan` read, each with its partition, once each.
pub fn placeholder_reads(plan: &LogicalOperator) -> Vec<(u32, usize)> {
    fn collect(op: &LogicalOperator, reads: &mut Vec<(u32, usize)>) {
        if let LogicalOperatorKind::Exchange {
            source: Some(source), ..
        } = &op.kind
            && !reads.contains(&(source.exchange, source.partition))
        {
            reads.push((source.exchange, source.partition));
        }
        for child in &op.children {
            collect(child, reads);
        }
    }
    let mut reads = Vec::new();
    collect(plan, &mut reads);
    reads
}

/// The lists of files the scans of `plan` read.
fn file_lists<'a>(plan: &'a LogicalOperator, lists: &mut Vec<&'a FileList>) {
    match &plan.kind {
        LogicalOperatorKind::ParquetScan { scan, .. } => lists.push(&scan.files),
        LogicalOperatorKind::CsvScan { scan, .. } => lists.push(scan.files.list()),
        LogicalOperatorKind::JsonScan { scan, .. } => lists.push(&scan.files),
        _ => {}
    }
    for child in &plan.children {
        file_lists(child, lists);
    }
}

/// The files and patterns of files the scans of `plan` read.
pub fn scanned_paths(plan: &LogicalOperator) -> Vec<String> {
    let mut lists = Vec::new();
    file_lists(plan, &mut lists);
    lists.into_iter().flat_map(FileList::paths).collect()
}

/// The versions of the local files whose footers the planner read for the scans of `plan`. (A worker names the version
/// of a remote file in another way.)
pub fn planned_versions(plan: &LogicalOperator) -> Vec<(String, SeenVersion)> {
    let mut versions = match &plan.kind {
        LogicalOperatorKind::ParquetScan { scan, .. } => scan.footers.versions(),
        _ => Vec::new(),
    };
    versions.retain(|(path, _)| !pintaildb_common::file_system::is_remote(path));
    versions.extend(plan.children.iter().flat_map(planned_versions));
    versions
}

/// Finds the rest of the files of the remote patterns that the scans of `plan` read. The copies of a split scan count
/// the same morsels of the same files; in processes that each list a bucket, one could find a file that another missed.
pub fn find_files(plan: &LogicalOperator) -> Result<()> {
    let mut lists = Vec::new();
    file_lists(plan, &mut lists);
    for list in lists {
        if list.listing() {
            list.all()?;
        }
    }
    Ok(())
}

/// The bytes of `envelope`: its build, its place in the cut and the contract of its exchange, and its plan in the
/// native format of fragments. Fails, naming it, where the plan holds what the format cannot.
pub fn write_envelope(envelope: &FragmentEnvelope) -> Result<Vec<u8>> {
    fragment::write_with(MAGIC, envelope, &envelope.plan)
}

/// The envelope `bytes` hold, for a worker of `capabilities`, with its tables found by `tables`.
pub fn read_envelope(bytes: &[u8], tables: TableLookup, capabilities: &Capabilities) -> Result<FragmentEnvelope> {
    capabilities.check(bytes)?;
    fragment::read_with(MAGIC, "fragment envelope", bytes, tables)
}

/// The session settings the envelope `bytes` carries, read from its header alone: a worker sets them before it reads
/// the plan, whose functions of a time zone bind in them.
pub fn envelope_session(bytes: &[u8]) -> Result<SessionSettings> {
    /// the fields of [`FragmentEnvelope`] up to its session, in their order
    #[derive(Deserialize)]
    struct Head {
        _build: String,
        _fragment: u32,
        _copy: usize,
        _copies: usize,
        _query: u64,
        session: SessionSettings,
    }
    let invalid = || {
        Error::new(
            ErrorKind::Serialization,
            "a fragment envelope without its session".to_string(),
        )
    };
    let body = bytes
        .strip_prefix(MAGIC.as_slice())
        .and_then(|body| body.get(4..))
        .ok_or_else(invalid)?;
    let (head, _) = postcard::take_from_bytes::<Head>(body).map_err(|_| invalid())?;
    Ok(head.session)
}

/// The build that wrote the envelope `bytes`.
pub fn envelope_build(bytes: &[u8]) -> Result<String> {
    let invalid = |message: &str| Error::new(ErrorKind::Serialization, message.to_string());
    let body = bytes
        .strip_prefix(MAGIC.as_slice())
        .and_then(|body| body.get(4..))
        .ok_or_else(|| invalid("not a fragment envelope"))?;
    let (build, _) =
        postcard::take_from_bytes::<String>(body).map_err(|_| invalid("a fragment envelope without a build"))?;
    Ok(build)
}

/// With verification on ([`fragment::verify_enabled`]), the envelopes of one cut written and read back as a worker
/// of this build would, their tables found among their own; and the envelopes read back, which run in their place
/// (with the caches of their scans). Where the format cannot hold the plan of one envelope, every envelope of the cut
/// is counted and runs as it is, as one read back would not share rows with one that was not. So does every envelope
/// of a cut that shares rows with another or with the plan around the cut (a materialized CTE and a reference to it
/// on either side of an exchange, a delim join above a gather and its gets below): those fragments are not apart, as
/// the envelopes of separate workers are, and read back, each would have rows of its own. Rows are shared with what
/// is not in the cut where more hold them than the envelopes do.
pub fn verify_cut(envelopes: Vec<FragmentEnvelope>) -> Result<Vec<FragmentEnvelope>> {
    let Some(written) = write_cut(&envelopes)? else {
        return Ok(envelopes);
    };
    let capabilities = Capabilities::of_this_build(Vec::new());
    envelopes
        .into_iter()
        .zip(written)
        .map(|(envelope, bytes)| {
            let Some(tables) = own_tables(&envelope.plan) else {
                fragment::not_written(&format!(
                    "{} a plan with two tables of the same name",
                    fragment::UNSUPPORTED
                ));
                return Ok(envelope);
            };
            let round_trip = fragment::round_trip_with(
                &envelope.plan,
                || Ok(bytes),
                |bytes| read_envelope(bytes, tables, &capabilities),
                write_envelope,
            )?;
            Ok(match round_trip {
                RoundTrip::Read(read) => *read,
                RoundTrip::Unsupported(_) => envelope,
            })
        })
        .collect()
}

/// The bytes of every envelope of one cut, to send to workers; none where the format cannot hold the plan of one of
/// them, or where they share rows with each other or with the plan around the cut, as [`verify_cut`] says, each
/// counted as not written.
pub fn write_cut(envelopes: &[FragmentEnvelope]) -> Result<Option<Vec<Vec<u8>>>> {
    Ok(match write_each(envelopes)? {
        Ok(written) => Some(written),
        Err(why) => {
            count_not_written(envelopes, &why);
            None
        }
    })
}

/// Why a cut was not written.
enum NotWritten {
    /// the format cannot hold one of its envelopes
    Unsupported(String),
    /// its fragments share rows with each other or with the plan around it
    SharesRows,
}

/// Counts the envelopes of a cut that was not written ([`fragment::take_counts`]).
fn count_not_written(envelopes: &[FragmentEnvelope], why: &NotWritten) {
    let why = match why {
        NotWritten::Unsupported(why) => why.clone(),
        NotWritten::SharesRows => format!("{} rows shared between fragments", fragment::UNSUPPORTED),
    };
    for _ in envelopes {
        fragment::not_written(&why);
    }
}

/// The envelopes of a cut, for workers.
pub enum ForWorkers {
    Written(Vec<Vec<u8>>),
    /// They read rows that the plan around the cut makes before it runs (those of a materialized CTE, or of a delim
    /// join): they can be written once the rows are there ([`write_with_rows`]).
    OnceRowsAreThere,
    /// The cut can't go to other processes.
    Not,
}

/// Writes the envelopes of a cut for workers, or says when they can be.
pub fn write_for_workers(envelopes: &[FragmentEnvelope]) -> Result<ForWorkers> {
    Ok(match write_each(envelopes)? {
        Ok(written) => ForWorkers::Written(written),
        Err(NotWritten::SharesRows) if envelopes.iter().all(|envelope| only_reads_rows(&envelope.plan)) => {
            ForWorkers::OnceRowsAreThere
        }
        Err(why) => {
            count_not_written(envelopes, &why);
            ForWorkers::Not
        }
    })
}

/// The most values of shared rows, and the most bytes, that the envelopes of a cut take to the workers.
const MOST_SHARED_VALUES: usize = 1 << 20;
const MOST_BYTES_WITH_ROWS: usize = 32 << 20;

/// Writes the envelopes of a cut that [`ForWorkers::OnceRowsAreThere`] was said of, each with the shared rows it reads;
/// none where they are many, which then stay in this process with what reads them.
pub fn write_with_rows(envelopes: &[FragmentEnvelope]) -> Result<Option<Vec<Vec<u8>>>> {
    fn values(op: &LogicalOperator) -> usize {
        let own = match &op.kind {
            LogicalOperatorKind::CteRef { data: rows, .. } | LogicalOperatorKind::DelimGet { delim: rows, .. } => {
                let rows = rows.lock();
                rows.len() * rows.column_count()
            }
            _ => 0,
        };
        own + op.children.iter().map(values).sum::<usize>()
    }
    if envelopes.iter().map(|envelope| values(&envelope.plan)).sum::<usize>() > MOST_SHARED_VALUES {
        return Ok(None);
    }
    let mut written = Vec::with_capacity(envelopes.len());
    let mut bytes = 0;
    for envelope in envelopes {
        match write_envelope(envelope) {
            Ok(one) => {
                bytes += one.len();
                written.push(one);
            }
            Err(error) if fragment::is_unsupported(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
        if bytes > MOST_BYTES_WITH_ROWS {
            return Ok(None);
        }
    }
    Ok(Some(written))
}

/// Whether the plan `op` only reads rows that operators share, and makes none itself.
fn only_reads_rows(op: &LogicalOperator) -> bool {
    !matches!(
        op.kind,
        LogicalOperatorKind::DelimJoin { .. }
            | LogicalOperatorKind::MaterializedCte { .. }
            | LogicalOperatorKind::RecursiveCte { .. }
            | LogicalOperatorKind::WorkingTable { .. }
            | LogicalOperatorKind::LateralJoin { .. }
    ) && op.children.iter().all(only_reads_rows)
}

/// Writes each envelope of a cut, or says why they cannot all be.
fn write_each(envelopes: &[FragmentEnvelope]) -> Result<std::result::Result<Vec<Vec<u8>>, NotWritten>> {
    let mut written = Vec::with_capacity(envelopes.len());
    // of each collection of shared rows: the envelope that wrote it, how often the cut holds it, and how many hold it
    let mut seen: std::collections::HashMap<usize, (usize, usize, usize)> = std::collections::HashMap::new();
    let mut apart = true;
    for (at, envelope) in envelopes.iter().enumerate() {
        match fragment::write_with_shared(MAGIC, envelope, &envelope.plan) {
            Ok((bytes, shared)) => {
                for (address, written, holders) in shared {
                    let entry = seen.entry(address).or_insert((at, 0, holders));
                    apart &= entry.0 == at;
                    entry.1 += written;
                }
                written.push(Ok(bytes));
            }
            Err(error) if fragment::is_unsupported(&error) => written.push(Err(error.message)),
            Err(error) => return Err(error),
        }
    }
    apart &= seen.values().all(|&(_, held, holders)| held == holders);
    if let Some(why) = written.iter().find_map(|w| w.as_ref().err()) {
        return Ok(Err(NotWritten::Unsupported(why.clone())));
    }
    if !apart {
        return Ok(Err(NotWritten::SharesRows));
    }
    Ok(Ok(written
        .into_iter()
        .map(|w| w.expect("every envelope was written"))
        .collect()))
}

impl fragment::HoldsPlan for FragmentEnvelope {
    fn plan_mut(&mut self) -> &mut LogicalOperator {
        &mut self.plan
    }
}

/// Finds the tables of `plan` by their names, as a worker finds them in its catalog: none where two of them share
/// their catalog, schema and name (tables of attached databases may).
fn own_tables(plan: &LogicalOperator) -> Option<TableLookup> {
    let tables = fragment::tables(plan);
    let key = |t: &crate::catalog::TableCatalogEntry| (t.catalog.clone(), t.schema.clone(), t.name.clone());
    for (at, table) in tables.iter().enumerate() {
        if tables[..at]
            .iter()
            .any(|other| key(other) == key(table) && !Arc::ptr_eq(other, table))
        {
            return None;
        }
    }
    Some(Arc::new(move |catalog: &str, schema: &str, name: &str| {
        tables
            .iter()
            .find(|t| t.catalog == catalog && t.schema == schema && t.name == name)
            .cloned()
            .ok_or_else(|| Error::new(ErrorKind::Catalog, format!("Table {name} does not exist")))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(build: &str) -> FragmentEnvelope {
        FragmentEnvelope {
            build: build.to_string(),
            fragment: 2,
            copy: 1,
            copies: 3,
            query: 7,
            session: SessionSettings {
                time_zone: Some("Asia/Kolkata".to_string()),
                calendar: "gregorian".to_string(),
                disable_timestamptz_casts: false,
                threads: 2,
            },
            output: ExchangeContract {
                exchange: 4,
                partitioning: ExchangePartitioning::Hash(vec![0]),
                partitions: 3,
                producers: 3,
                types: vec![LogicalType::BIGINT],
            },
            plan: LogicalOperator::new(LogicalOperatorKind::DummyScan { table_index: 0 }, Vec::new()),
        }
    }

    fn no_tables() -> TableLookup {
        Arc::new(|_: &str, _: &str, _: &str| Err(Error::new(ErrorKind::Catalog, "no tables")))
    }

    #[test]
    fn an_envelope_reads_back_on_a_worker_of_its_build() {
        let bytes = write_envelope(&envelope(&build_id())).unwrap();
        assert_eq!(envelope_build(&bytes).unwrap(), build_id());
        let read = read_envelope(&bytes, no_tables(), &Capabilities::of_this_build(Vec::new())).unwrap();
        assert_eq!((read.fragment, read.copy, read.copies), (2, 1, 3));
        assert_eq!(read.output, envelope("").output);
        assert_eq!((read.query, &read.session), (7, &envelope("").session));
        assert_eq!(read.session.zone().unwrap().unwrap().name, "Asia/Kolkata");
        assert_eq!(envelope_session(&bytes).unwrap(), read.session);
        assert_eq!(write_envelope(&read).unwrap(), bytes);
    }

    #[test]
    fn a_worker_of_another_build_refuses_an_envelope() {
        let bytes = write_envelope(&envelope("pintaildb-other")).unwrap();
        let worker = Capabilities::of_this_build(vec![("tpch".into(), "1".into())]);
        let error = read_envelope(&bytes, no_tables(), &worker).unwrap_err();
        assert!(
            error.message.contains("cannot run a fragment of build pintaildb-other"),
            "{}",
            error.message
        );
        // a plan fragment is not an envelope
        let plan = crate::planner::fragment::write_fragment(&envelope("").plan).unwrap();
        assert!(worker.check(&plan).is_err());
    }
}
