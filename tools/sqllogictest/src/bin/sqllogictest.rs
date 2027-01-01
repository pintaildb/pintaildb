use clap::{Parser, ValueEnum};
use sqllogictest::diff::{DiffEngine, DiffOptions};
use sqllogictest::downloads;
use sqllogictest::engine::{Engine, PintailEngine};
use sqllogictest::report;
use sqllogictest::runner::{self, FileReport, Outcome, RunConfig};
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EngineKind {
    /// The Rust engine under development.
    Pintail,
    /// The C++ baseline library (requires the `reference` cargo feature).
    Reference,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DiffKind {
    /// pintail with the optimizer off, like `PRAGMA enable_verification`.
    Unoptimized,
    /// The C++ baseline library (requires the `reference` cargo feature).
    Reference,
}

/// Runs the C++ baseline's sqllogictest corpus against pintail or the C++ reference engine.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// Test files, directories, or substrings to select (relative to the C++ baseline checkout).
    /// Defaults to every `.test` file under `test/`.
    patterns: Vec<String>,

    #[arg(long, value_enum, default_value = "pintail")]
    engine: EngineKind,

    /// Path to the C++ baseline checkout that holds the test corpus and its data files.
    #[arg(long, default_value = "../cpp-baseline")]
    baseline_root: PathBuf,

    /// Also run `.test_slow` files.
    #[arg(long)]
    slow: bool,

    /// Number of files to run in parallel.
    #[arg(long, short)]
    jobs: Option<usize>,

    /// Keep running a file after its first failure (gives better statement counts).
    #[arg(long)]
    continue_on_failure: bool,

    /// Print the failure message of every failing file.
    #[arg(long, short)]
    verbose: bool,

    /// Write a per-directory pass-rate table (markdown) to this path.
    #[arg(long)]
    status_out: Option<PathBuf>,

    /// Write the sorted list of passing files to this path.
    #[arg(long)]
    passing_out: Option<PathBuf>,

    /// Fail if any file listed here (one path per line) no longer passes; the end of the output says why each did not.
    #[arg(long)]
    known_passing: Option<PathBuf>,

    /// Exit successfully even if tests fail (regressions against --known-passing still fail).
    #[arg(long)]
    allow_failures: bool,

    /// Run pintail with forced exchanges of this many partitions (`PINTAILDB_FORCE_EXCHANGE`); results that show the
    /// plan are not checked, and rows without ORDER BY may come in any order. Needs --isolate.
    #[arg(long, value_name = "N")]
    force_exchange: Option<usize>,

    /// With --force-exchange: how joins run (`PINTAILDB_FORCE_JOIN`): partitioned, broadcast, random[:SEED] (the
    /// default, seed 0) or cap[:BYTES] (broadcast where the right side's estimated size is under BYTES, 100 MiB).
    #[arg(long, value_name = "STRATEGY", requires = "force_exchange")]
    force_join: Option<String>,

    /// Run pintail with the distributed planner's cost model on (`PINTAILDB_COST_MODEL`), with this profile of the
    /// nodes, such as `cpu_mrows=0.001,target_ms=1,nodes=4` to distribute whatever gains from it. Checks results as
    /// --force-exchange does, with its list of differences; needs --isolate.
    #[arg(long, value_name = "PROFILE", conflicts_with = "force_exchange")]
    cost_model: Option<String>,

    /// Run pintail with forced spilling (`PINTAILDB_FORCE_SPILL=1`): operators that can spill hold little in memory
    /// and spill the rest. Checks results as --force-exchange does; needs --isolate.
    #[arg(long)]
    force_spill: bool,

    /// Run pintail with `memory_limit` defaulting to SIZE, such as 32MiB (`PINTAILDB_FORCE_MEMORY_LIMIT`), so that
    /// operators spill for want of room in the pool; a test's own `SET memory_limit` still applies. Checks results as
    /// --force-exchange does; needs --isolate.
    #[arg(long, value_name = "SIZE")]
    force_memory_limit: Option<String>,

    /// Run pintail with every plan written as a plan fragment and read back (`PINTAILDB_VERIFY_FRAGMENTS`), the plan
    /// read back being what runs; results are checked as usual. Needs --isolate.
    #[arg(long)]
    verify_fragments: bool,

    /// With --force-exchange: send each query's fragments to N workers in the pintail process (`PINTAILDB_WORKERS`),
    /// which get them only as envelopes they read; results are checked as --force-exchange does.
    #[arg(long, value_name = "N", requires = "force_exchange")]
    workers: Option<usize>,

    /// With --verify-fragments: append each plan's outcome to FILE (`PINTAILDB_VERIFY_FRAGMENTS_LOG`), one line each:
    /// `ok`, or `unsupported` and why.
    #[arg(long, value_name = "FILE", requires = "verify_fragments")]
    verify_fragments_log: Option<PathBuf>,

    /// Run each file in a child process, so an engine crash or hang fails only that file.
    #[arg(long)]
    isolate: bool,

    /// Per-file time limit in seconds when isolating.
    #[arg(long, default_value_t = 300)]
    timeout: u64,

    /// Seconds to wait before a file that downloads (`src/downloads.rs`) and ran out of time or was refused is tried once
    /// more, at the end of the run.
    #[arg(long, default_value_t = 60)]
    retry_pause: u64,

    /// Also run every statement on this engine and report where the results differ.
    #[arg(long, value_enum)]
    diff_against: Option<DiffKind>,

    /// Append the differences to this file, one per line, instead of printing them.
    #[arg(long)]
    diff_out: Option<PathBuf>,

    /// Internal: run exactly this file (index, path) and print its report for the parent.
    #[arg(long, hide = true, num_args = 2, value_names = ["INDEX", "FILE"])]
    worker: Option<Vec<String>>,
}

impl Args {
    /// Whether a forced test mode is on: results that show the plan aren't checked, rows may come in any order.
    fn forced(&self) -> bool {
        self.force_exchange.is_some()
            || self.cost_model.is_some()
            || self.force_spill
            || self.force_memory_limit.is_some()
    }
}

fn engine(kind: EngineKind) -> Result<(Box<dyn Engine>, String), String> {
    match kind {
        EngineKind::Pintail => Ok((
            Box::new(PintailEngine),
            format!("pintail {}", env!("CARGO_PKG_VERSION")),
        )),
        #[cfg(feature = "reference-api")]
        EngineKind::Reference => {
            use sqllogictest::engine::ReferenceEngine;
            Ok((
                Box::new(ReferenceEngine),
                format!("C++ baseline {}", ReferenceEngine::version()),
            ))
        }
        #[cfg(not(feature = "reference-api"))]
        EngineKind::Reference => {
            Err("the reference engine is not compiled in; rebuild with `--features reference`".into())
        }
    }
}

/// Wraps `primary` for `--diff-against`. Outside of a worker `label` is empty: a run without
/// `--isolate` reports differences without their file.
fn with_diff(
    args: &Args,
    primary: Box<dyn Engine>,
    out: Option<PathBuf>,
    label: &str,
) -> Result<Box<dyn Engine>, String> {
    let Some(kind) = args.diff_against else {
        return Ok(primary);
    };
    let (secondary, setup, allow_secondary_errors): (Box<dyn Engine>, _, _) = match kind {
        DiffKind::Unoptimized => (Box::new(PintailEngine), Some("PRAGMA disable_optimizer"), true),
        DiffKind::Reference => (engine(EngineKind::Reference)?.0, None, false),
    };
    let options = DiffOptions {
        setup,
        allow_secondary_errors,
        out,
        label: label.to_string(),
    };
    Ok(Box::new(DiffEngine::new(primary, secondary, options)))
}

fn baseline(root: &std::path::Path) -> String {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--short=11", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

/// Whether `text` is a profile `PINTAILDB_COST_MODEL` takes (`ClusterProfile::parse` of
/// `optimizer/distribute_cost.rs`): `key=value` pairs of its keys, with numbers that are not negative.
fn valid_cost_profile(text: &str) -> bool {
    const KEYS: &[&str] = &[
        "nodes",
        "scan_mbps",
        "remote_mbps",
        "storage_mbps",
        "cpu_mrows",
        "group_mrows",
        "scan_group_mvalues",
        "net_mbps",
        "memory_mb",
        "memory_here_mb",
        "spill_mbps",
        "overhead_ms",
        "target_ms",
        "alpha",
        "price",
    ];
    text.split(',')
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .all(|pair| {
            pair.split_once('=').is_some_and(|(key, value)| {
                KEYS.contains(&key.trim()) && value.trim().parse::<f64>().is_ok_and(|v| v.is_finite() && v >= 0.0)
            })
        })
}

/// Whether `text` is a strategy `PINTAILDB_FORCE_JOIN` takes (`JoinStrategy::parse` of `optimizer/distribute.rs`).
fn valid_join_strategy(text: &str) -> bool {
    match text.split_once(':') {
        Some(("random" | "cap", number)) => number.parse::<u64>().is_ok(),
        Some(_) => false,
        None => matches!(text, "partitioned" | "broadcast" | "random" | "cap"),
    }
}

fn main() -> ExitCode {
    let mut args = Args::parse();
    let (engine, engine_version) = match engine(args.engine) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let root = match args.baseline_root.canonicalize() {
        Ok(root) => root,
        Err(e) => {
            eprintln!(
                "error: PintailDB checkout {} not found: {e}",
                args.baseline_root.display()
            );
            return ExitCode::from(2);
        }
    };
    // Output paths are relative to where the user ran us, not the C++ baseline checkout.
    let cwd = std::env::current_dir().expect("current directory");
    let resolve = |p: &Option<PathBuf>| p.as_ref().map(|p| cwd.join(p));
    let diff_out = resolve(&args.diff_out);
    args.diff_out = diff_out.clone();
    let (status_out, passing_out, known_passing) = (
        resolve(&args.status_out),
        resolve(&args.passing_out),
        resolve(&args.known_passing),
    );

    if let Some(worker) = &args.worker {
        std::env::set_current_dir(&root).expect("enter PintailDB checkout");
        let scratch = std::env::temp_dir().join(format!("pintail-sqllogictest-{}", std::process::id()));
        let config = RunConfig {
            root: root.clone(),
            scratch: scratch.clone(),
            continue_on_failure: args.continue_on_failure,
            vector_size: 2048,
            any_order: args.forced(),
            print_requests: true,
        };
        let index = worker[0].parse().unwrap_or(0);
        let engine = match with_diff(&args, engine, diff_out, &worker[1]) {
            Ok(engine) => engine,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };
        let report = runner::run_file(&config, engine.as_ref(), &worker[1], index);
        let _ = std::fs::remove_dir_all(&scratch);
        println!("{RESULT_MARKER}{}", encode_report(&report));
        return ExitCode::SUCCESS;
    }

    let engine = match with_diff(&args, engine, diff_out, "") {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let files = sqllogictest::discover(&root, &args.patterns, args.slow);
    if files.is_empty() {
        eprintln!("error: no test files matched");
        return ExitCode::from(2);
    }
    // Test files reference data with paths relative to the C++ baseline checkout.
    std::env::set_current_dir(&root).expect("enter PintailDB checkout");

    let config = RunConfig {
        root: root.clone(),
        scratch: std::env::temp_dir().join(format!("pintail-sqllogictest-{}", std::process::id())),
        continue_on_failure: args.continue_on_failure,
        vector_size: 2048,
        any_order: args.forced(),
        print_requests: false,
    };
    if args.forced() && !args.isolate {
        // the engine reads the setting once per process, from its environment
        eprintln!("error: --force-exchange, --cost-model, --force-spill and --force-memory-limit need --isolate");
        return ExitCode::from(2);
    }
    if args.verify_fragments && !args.isolate {
        eprintln!("error: --verify-fragments needs --isolate");
        return ExitCode::from(2);
    }
    if let Some(strategy) = &args.force_join
        && !valid_join_strategy(strategy)
    {
        eprintln!("error: --force-join takes partitioned, broadcast, random[:SEED] or cap[:BYTES], not {strategy:?}");
        return ExitCode::from(2);
    }
    if let Some(profile) = &args.cost_model
        && !valid_cost_profile(profile)
    {
        eprintln!("error: --cost-model takes key=value pairs of the cost model's profile, not {profile:?}");
        return ExitCode::from(2);
    }
    let jobs = args
        .jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    println!("Running {} files with {engine_version} ({jobs} jobs)", files.len());

    let start = Instant::now();
    let next = AtomicUsize::new(0);
    let reports: Mutex<Vec<FileReport>> = Mutex::new(Vec::with_capacity(files.len()));
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(i) else { break };
                    let r = if args.isolate {
                        run_isolated(&args, &root, file, i)
                    } else {
                        runner::run_file(&config, engine.as_ref(), file, i)
                    };
                    match &r.outcome {
                        Outcome::Fail { location, message } if args.verbose => {
                            println!("FAIL  {location}\n{}\n", indent(message));
                        }
                        Outcome::Fail { .. } => println!("FAIL  {}", r.path),
                        Outcome::Error(message) => println!("ERROR {}\n{}\n", r.path, indent(message)),
                        _ => {}
                    }
                    reports.lock().unwrap().push(r);
                }
            });
        }
    });
    let mut reports = reports.into_inner().unwrap();
    try_downloads_again(&args, &root, &files, &mut reports);
    let _ = std::fs::remove_dir_all(&config.scratch);
    // Workers killed for running too long, and runs killed before, leave theirs.
    sweep_scratch();
    reports.sort_by(|a, b| a.path.cmp(&b.path));

    let totals = report::totals(&reports);
    println!(
        "\n{} files in {:.1}s: {} passed, {} failed, {} skipped, {} errors ({:.1}% of files that ran)",
        totals.files,
        start.elapsed().as_secs_f64(),
        totals.pass,
        totals.fail,
        totals.skip,
        totals.error,
        totals.pass_rate()
    );
    println!(
        "{} statements executed, {} passed",
        totals.executed, totals.passed_statements
    );
    let left_out = report::without_internet(&reports);
    if !left_out.is_empty() {
        println!(
            "NOT COMPLETE: {} files that download were left out, as there is no internet: {}",
            left_out.len(),
            left_out.join(", ")
        );
    }

    let write = |path: &PathBuf, contents: String| {
        if let Err(e) = std::fs::write(path, contents) {
            eprintln!("error: cannot write {}: {e}", path.display());
        }
    };
    if let Some(path) = &status_out {
        write(
            path,
            report::status_markdown(&engine_version, &baseline(&root), &reports),
        );
    }
    if let Some(path) = &passing_out {
        write(path, report::passing_list(&reports));
    }
    if let Some(path) = &known_passing {
        let known = match std::fs::read_to_string(path) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("error: cannot read {}: {e}", path.display());
                return ExitCode::from(2);
            }
        };
        let mut regressions = report::regressions(&known, &reports);
        if args.forced() {
            // what differs with forced exchanges, spilling or memory limits for a reason that isn't a bug
            let mut differences = String::new();
            for (forced, name) in [
                (
                    args.force_exchange.is_some() || args.cost_model.is_some(),
                    "forced_exchange_differences.txt",
                ),
                (args.force_spill, "forced_spill_differences.txt"),
                (args.force_memory_limit.is_some(), "forced_memory_limit_differences.txt"),
            ] {
                if forced {
                    differences.push_str(&std::fs::read_to_string(path.with_file_name(name)).unwrap_or_default());
                    differences.push('\n');
                }
            }
            let expected: std::collections::HashSet<&str> = differences
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .collect();
            regressions.retain(|file| !expected.contains(file));
        }
        if !regressions.is_empty() {
            println!(
                "\n{} regressions (listed in {} but not passing):",
                regressions.len(),
                path.display()
            );
            for r in regressions {
                println!("  {r}");
                if let Some(reason) = report::reason(r, &reports) {
                    println!("{}", indent(&reason));
                }
            }
            return ExitCode::FAILURE;
        }
    }
    if !args.allow_failures && totals.fail + totals.error > 0 {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn indent(s: &str) -> String {
    s.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")
}

const RESULT_MARKER: &str = "@@sqllogictest-result\t";

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t")
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// One tab-separated line: outcome, counters, failure location, and message.
fn encode_report(r: &FileReport) -> String {
    let (file, line, message) = match &r.outcome {
        Outcome::Pass => (String::new(), 0, String::new()),
        Outcome::Fail { location, message } => (location.file.to_string(), location.line, message.clone()),
        Outcome::Skip(m) | Outcome::Error(m) => (String::new(), 0, m.clone()),
    };
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
        r.outcome.label(),
        r.executed,
        r.passed,
        r.mode_skipped,
        escape(&file),
        line,
        escape(&message)
    )
}

fn decode_report(path: &str, line: &str, duration: Duration) -> Option<FileReport> {
    let f: Vec<&str> = line.splitn(7, '\t').collect();
    let [label, executed, passed, mode_skipped, file, line, message] = f.as_slice() else {
        return None;
    };
    let message = unescape(message);
    let outcome = match *label {
        "pass" => Outcome::Pass,
        "fail" => Outcome::Fail {
            location: sqllogictest::parser::Location {
                file: unescape(file).into(),
                line: line.parse().ok()?,
            },
            message,
        },
        "skip" => Outcome::Skip(message),
        _ => Outcome::Error(message),
    };
    Some(FileReport {
        path: path.to_string(),
        outcome,
        executed: executed.parse().ok()?,
        passed: passed.parse().ok()?,
        mode_skipped: mode_skipped.parse().ok()?,
        duration,
    })
}

/// Runs one file in a child process of this binary, killing it after `--timeout`.
fn run_isolated(args: &Args, root: &std::path::Path, file: &str, index: usize) -> FileReport {
    let start = Instant::now();
    let error = |message: String| FileReport {
        path: file.to_string(),
        outcome: Outcome::Error(message),
        executed: 0,
        passed: 0,
        mode_skipped: 0,
        duration: start.elapsed(),
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return error(format!("cannot locate own executable: {e}")),
    };
    let mut command = Command::new(exe);
    command
        .arg("--engine")
        .arg(args.engine.to_possible_value().expect("engine name").get_name())
        .arg("--baseline-root")
        .arg(root)
        .arg("--worker")
        .arg(index.to_string())
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if args.continue_on_failure {
        command.arg("--continue-on-failure");
    }
    if let Some(partitions) = args.force_exchange {
        command
            .arg("--force-exchange")
            .arg(partitions.to_string())
            .env("PINTAILDB_FORCE_EXCHANGE", partitions.to_string());
    }
    if let Some(profile) = &args.cost_model {
        command
            .arg("--cost-model")
            .arg(profile)
            .env("PINTAILDB_COST_MODEL", profile);
    }
    if let Some(strategy) = &args.force_join {
        command
            .arg("--force-join")
            .arg(strategy)
            .env("PINTAILDB_FORCE_JOIN", strategy);
    }
    if args.force_spill {
        command.arg("--force-spill").env("PINTAILDB_FORCE_SPILL", "1");
    }
    if let Some(workers) = args.workers {
        command.env("PINTAILDB_WORKERS", workers.to_string());
    }
    if args.verify_fragments {
        command.env("PINTAILDB_VERIFY_FRAGMENTS", "1");
    }
    if let Some(log) = &args.verify_fragments_log {
        command.env("PINTAILDB_VERIFY_FRAGMENTS_LOG", log);
    }
    if let Some(size) = &args.force_memory_limit {
        command
            .arg("--force-memory-limit")
            .arg(size)
            .env("PINTAILDB_FORCE_MEMORY_LIMIT", size);
    }
    if let Some(kind) = args.diff_against {
        command
            .arg("--diff-against")
            .arg(kind.to_possible_value().expect("diff name").get_name());
    }
    if let Some(path) = &args.diff_out {
        command.arg("--diff-out").arg(path);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return error(format!("cannot start worker: {e}")),
    };
    // Drain the pipes on threads so a chatty child cannot block on a full pipe.
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let deadline = start + Duration::from_secs(args.timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return error(format!("waiting for worker failed: {e}")),
        }
    };
    let out = out_reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();
    let Some(status) = status else {
        let mut message = format!("{} {}s", downloads::TIMED_OUT, args.timeout);
        if downloads::prints_requests(file) {
            message = format!("{message}; {}", downloads::last_requests(&out));
        }
        return error(message);
    };
    match out.lines().find_map(|l| l.strip_prefix(RESULT_MARKER)) {
        Some(line) => decode_report(file, line, start.elapsed())
            .unwrap_or_else(|| error(format!("malformed worker output: {line}"))),
        None => {
            let tail: Vec<&str> = err.lines().rev().take(15).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            error(format!("worker crashed ({status})\n{}", tail.join("\n")))
        }
    }
}

/// Runs the files that download and ran out of time or were refused once more, after a pause, and says how that went.
/// Without the internet they are left out instead.
fn try_downloads_again(args: &Args, root: &std::path::Path, files: &[String], reports: &mut [FileReport]) {
    let mut has_internet = None;
    for report in reports {
        let (Outcome::Error(first) | Outcome::Fail { message: first, .. }) = &report.outcome else {
            continue;
        };
        if !downloads::is_tried_again(&report.path, first) {
            continue;
        }
        let first = first.clone();
        if !*has_internet.get_or_insert_with(|| {
            let has_internet = downloads::has_internet();
            if has_internet {
                println!("\nA download failed: trying again in {}s", args.retry_pause);
                std::thread::sleep(Duration::from_secs(args.retry_pause));
            }
            has_internet
        }) {
            println!(
                "\nLEFT OUT {}: {}\n{}",
                report.path,
                downloads::NO_INTERNET,
                indent(&first)
            );
            report.outcome = Outcome::Skip(format!("{}: {first}", downloads::NO_INTERNET));
            continue;
        }
        let index = files
            .iter()
            .position(|file| *file == report.path)
            .unwrap_or(files.len());
        let mut second = run_isolated(args, root, &report.path, index);
        let (label, detail) = match &second.outcome {
            Outcome::Pass => ("passed", String::new()),
            Outcome::Fail { message, .. } => ("failed", format!("\n{}", indent(message))),
            Outcome::Skip(message) => ("skipped", format!("\n{}", indent(message))),
            Outcome::Error(message) => ("error", format!("\n{}", indent(message))),
        };
        let first = first.split(';').next().unwrap_or_default();
        println!("RETRY {}: {first}, tried again: {label}{detail}", report.path);
        second.duration += report.duration;
        *report = second;
    }
}

/// Removes the `pintail-sqllogictest-{pid}` directories whose process is gone.
fn sweep_scratch() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_prefix("pintail-sqllogictest-"))
            .and_then(|pid| pid.parse::<libc::pid_t>().ok());
        let gone = pid.is_some_and(|pid| {
            // SAFETY: signal 0 only asks whether the process exists.
            let found = unsafe { libc::kill(pid, 0) } == 0;
            !found && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        });
        if gone {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_round_trips_through_worker_encoding() {
        let report = FileReport {
            path: "test/x.test".into(),
            outcome: Outcome::Fail {
                location: sqllogictest::parser::Location {
                    file: "test/x.test".into(),
                    line: 7,
                },
                message: "a\tb\nc\\d".into(),
            },
            executed: 3,
            passed: 2,
            mode_skipped: 1,
            duration: Duration::ZERO,
        };
        let decoded = decode_report("test/x.test", &encode_report(&report), Duration::ZERO).unwrap();
        assert_eq!(decoded.outcome, report.outcome);
        assert_eq!((decoded.executed, decoded.passed, decoded.mode_skipped), (3, 2, 1));
    }
}
