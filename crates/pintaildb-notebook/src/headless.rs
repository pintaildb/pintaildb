//! `pintaildb notebook NOTEBOOK.pnb --run`: runs a notebook's cells in order with no browser and stops, for a report
//! made on a schedule or a check in CI.
//!
//! The cells run as **Run all** runs them in the page: on one connection, the inputs set first (the values saved in
//! the notebook, or those `--set` gives), a named cell's view made for the cells after it, a run cell's notebook run
//! in its place. The first cell that fails stops the run; the exit code is then 1. `--report FILE` writes what the
//! cells show, as the page's **Export as a report…** does: HTML (one file, no script, nothing fetched) or Markdown.
//! A SQL cell whose Chart tab is open has its chart in an HTML report: worked out of every row by the engine and
//! drawn as SVG here ([`crate::chart`]), as the page's report has the chart the page draws.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use pintaildb::arrow::array::{Array, RecordBatch};
use pintaildb::arrow::datatypes::{DataType, SchemaRef};
use pintaildb::arrow::util::display::{ArrayFormatter, FormatOptions};

use crate::chain;
use crate::kernel::{Failure, MAX_PAGE_ROWS, Page};
use crate::notebooks::{Cell, CellKind, Refusal};
use crate::params::Param;
use crate::{App, CellRun, chart, expect, explore, history, named, params, run_cell, webhook};

/// The most rows of a result a report shows.
pub const MAX_REPORT_ROWS: usize = 1000;

thread_local! {
    /// Whether the lines a run prints go to stderr, as with `--json`, which gives stdout to its summary.
    static TO_STDERR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A line of the run's progress: on stdout, or on stderr when stdout is the JSON summary's.
macro_rules! say {
    ($($arg:tt)*) => {
        if TO_STDERR.with(std::cell::Cell::get) {
            eprintln!($($arg)*)
        } else {
            println!($($arg)*)
        }
    };
}

/// What the command line asks of a run.
pub struct Settings<'a> {
    /// `NAME=VALUE`, the value of input `$NAME`
    pub sets: &'a [String],
    /// the report to write, HTML or Markdown by its extension
    pub report: Option<&'a Path>,
    /// the most rows of each result in the report
    pub rows: usize,
    /// whether the report shows each cell's SQL
    pub code: bool,
    /// the folder the run is recorded in ([`crate::history`])
    pub history: Option<&'a Path>,
    /// the most runs of the notebook the history keeps
    pub keep: usize,
    /// the URL called when the run fails, or runs without errors after a run that failed ([`crate::webhook`])
    pub webhook: Option<&'a str>,
    /// a JSON object of the inputs' values, which `sets` override
    pub set_file: Option<&'a Path>,
    /// the folder each named cell's result is written to, as `name.parquet` (or `.csv`, `.jsonl`), when the run
    /// succeeds
    pub output: Option<&'a Path>,
    pub output_format: explore::Format,
    /// print a summary of the run as JSON on stdout, the lines a cell on stderr
    pub json: bool,
}

/// Puts the run's lines on stderr while it lives, when stdout is the JSON summary's.
struct Lines;

impl Lines {
    fn to_stderr(on: bool) -> Lines {
        TO_STDERR.with(|c| c.set(on));
        Lines
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        TO_STDERR.with(|c| c.set(false));
    }
}

/// The kind of report a file name asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Html,
    Markdown,
}

impl Format {
    /// HTML for `.html` / `.htm`, Markdown for `.md` / `.markdown`; `None` for any other name.
    pub fn of(file: &Path) -> Option<Format> {
        let extension = file.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "html" | "htm" => Some(Format::Html),
            "md" | "markdown" => Some(Format::Markdown),
            _ => None,
        }
    }
}

/// Runs notebook `path` of the app's folder as `settings` say, printing a line a cell; returns the exit code.
pub fn main(app: &App, path: &str, settings: &Settings<'_>) -> i32 {
    let _lines = Lines::to_stderr(settings.json);
    let format = match settings.report {
        Some(file) => match Format::of(file) {
            Some(format) => Some(format),
            None => {
                eprintln!(
                    "pintaildb notebook: --report {}: give a file ending in .html or .md",
                    file.display()
                );
                return 1;
            }
        },
        None => None,
    };
    let notebook = match app.folder.read(path) {
        Ok((notebook, _)) => notebook,
        Err(refusal) => {
            eprintln!("pintaildb notebook: {}", refusal_text(path, refusal));
            return 1;
        }
    };
    let args = match given(settings.sets, settings.set_file) {
        Ok(args) => args,
        Err(why) => {
            eprintln!("pintaildb notebook: {why}");
            return 1;
        }
    };
    let inputs = match chain::inputs_given(&notebook, &args, &[]).and_then(|inputs| {
        let setup = params::setup(&inputs)?;
        Ok((inputs, setup))
    }) {
        Ok(inputs) => inputs,
        Err(why) => {
            eprintln!("pintaildb notebook: {path}: {why}");
            return 1;
        }
    };
    // a connection the notebook reads with that this machine lacks: say so before a cell fails on it
    match crate::connections::missing(&app.kernel, &notebook.connections) {
        Ok(missing) if !missing.is_empty() => {
            eprintln!(
                "pintaildb notebook: {path} reads with {} {}, which {} not set up here: add {} in the notebook's \
                 Connections panel, or with CREATE PERSISTENT SECRET",
                if missing.len() == 1 {
                    "connection"
                } else {
                    "connections"
                },
                missing.join(", "),
                if missing.len() == 1 { "is" } else { "are" },
                if missing.len() == 1 { "it" } else { "them" },
            );
            return 1;
        }
        Ok(_) => {}
        Err(_) => eprintln!("pintaildb notebook: the connections couldn't be listed; running anyway"),
    }
    let started = Instant::now();
    let started_at = SystemTime::now();
    let run = run_cells(
        app,
        path,
        &notebook.cells,
        &inputs.0,
        &inputs.1,
        settings,
        format.is_some() || settings.history.is_some(),
    );
    let ms = started.elapsed().as_millis();
    let mut code = 0;
    match &run.failed {
        Some(cell) => {
            say!("Stopped at cell {cell} after {} ms.", group(ms));
            code = 1;
        }
        None => say!(
            "Ran {} {} in {} ms.",
            run.ran,
            if run.ran == 1 { "cell" } else { "cells" },
            group(ms)
        ),
    }
    if let (Some(file), Some(format)) = (settings.report, format) {
        let title = title_of(path);
        let options = ReportOptions {
            code: settings.code,
            rows: settings.rows,
        };
        let text = match format {
            Format::Html => report_html(&title, &run.cells, &options, &made_now()),
            Format::Markdown => report_markdown(&title, &run.cells, &options),
        };
        match std::fs::write(file, text) {
            Ok(()) => say!("Wrote {}.", file.display()),
            Err(e) => {
                eprintln!("pintaildb notebook: cannot write {}: {e}", file.display());
                code = 1;
            }
        }
    }
    let mut failed = run.failed.map(|cell| (cell, failure_of(&run.cells, cell)));
    // the named cells' results, when every cell ran
    let mut outputs = Vec::new();
    if let (Some(folder), None) = (settings.output, &failed) {
        match write_outputs(app, &run.cells, folder, settings.output_format) {
            Ok(written) => outputs = written,
            Err(why) => {
                eprintln!("pintaildb notebook: {why}");
                code = 1;
                failed = Some((0, why));
            }
        }
    }
    let mut recorded = None;
    if let Some(history) = settings.history {
        let options = ReportOptions {
            code: settings.code,
            rows: settings.rows,
        };
        let record = history::Record {
            path,
            started: started_at,
            ms,
            cells: &run.cells,
            failed: failed.clone(),
            inputs: inputs.0.iter().map(|p| (p.name.clone(), p.value.clone())).collect(),
            report: report_html(&title_of(path), &run.cells, &options, &made_now()),
        };
        match history::record(history, &record, settings.keep) {
            Ok(done) => {
                match (done.before_failed, done.changed.is_empty()) {
                    (None, _) => {}
                    (Some(_), true) => say!("No result changed since the last run."),
                    (Some(_), false) => {
                        let changes: Vec<String> = done
                            .changed
                            .iter()
                            .map(|(cell, before, now)| match before {
                                Some(before) if before != now => format!(
                                    "cell {cell} ({} → {})",
                                    group(*before as u128),
                                    plural(*now as u128, "row")
                                ),
                                _ => format!("cell {cell}"),
                            })
                            .collect();
                        say!("Changed since the last run: {}.", changes.join(", "));
                    }
                }
                say!("Recorded the run in {}.", done.folder.display());
                recorded = Some(done);
            }
            Err(why) => {
                eprintln!("pintaildb notebook: --history: {why}");
                code = 1;
            }
        }
    }
    if let Some(url) = settings.webhook {
        let recovered = recorded.as_ref().is_some_and(|r| r.before_failed == Some(true)) && failed.is_none();
        if failed.is_some() || recovered {
            let mut body = serde_json::json!({
                "notebook": path,
                "started": history::iso(started_at),
                "ms": ms as u64,
            });
            match &failed {
                Some((0, error)) => {
                    body["text"] = format!("PintailDB notebook {path} failed: {error}").into();
                    body["status"] = "failed".into();
                    body["error"] = error.clone().into();
                }
                Some((cell, error)) => {
                    body["text"] = format!("PintailDB notebook {path} failed at cell {cell}: {error}").into();
                    body["status"] = "failed".into();
                    body["cell"] = (*cell as u64).into();
                    body["error"] = error.clone().into();
                }
                None => {
                    body["text"] = format!("PintailDB notebook {path} ran without errors again").into();
                    body["status"] = "recovered".into();
                }
            }
            if let Some(done) = &recorded {
                body["run"] = done.folder.display().to_string().into();
            }
            match webhook::post(url, &body) {
                Ok(()) => say!("Called the webhook."),
                Err(why) => eprintln!("pintaildb notebook: the webhook failed: {why}"),
            }
        }
    }
    if settings.json {
        let mut summary = serde_json::json!({
            "notebook": path,
            "status": if code == 0 { "ok" } else { "failed" },
            "started": history::iso(started_at),
            "ms": ms as u64,
            "inputs": inputs.0.iter().map(|p| (p.name.clone(), p.value.clone().map_or(serde_json::Value::Null, Into::into))).collect::<serde_json::Map<_, _>>(),
            "cells": run.cells.iter().enumerate().filter_map(|(i, c)| history::cell_entry(i + 1, c)).collect::<Vec<_>>(),
            "outputs": outputs.iter().map(|(name, file, rows)| serde_json::json!({
                "name": name,
                "file": file.display().to_string(),
                "format": settings.output_format.extension(),
                "rows": rows,
            })).collect::<Vec<_>>(),
        });
        if let Some((cell, error)) = &failed {
            if *cell > 0 {
                summary["failed_at"] = (*cell as u64).into();
            }
            summary["error"] = error.clone().into();
        }
        if let (Some(file), Some(_)) = (settings.report, format) {
            summary["report"] = file.display().to_string().into();
        }
        if let Some(done) = &recorded {
            summary["run"] = done.folder.display().to_string().into();
        }
        println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_default());
    }
    code
}

/// Why cell `number` (from 1) failed, as the report shows it.
fn failure_of(cells: &[ReportCell], number: usize) -> String {
    match cells.get(number - 1) {
        Some(ReportCell::Sql {
            shown: Shown::Error(message),
            ..
        }) => message.clone(),
        Some(ReportCell::Sql {
            check: Some(outcome), ..
        }) => outcome.text().to_string(),
        Some(ReportCell::Run { error: Some(error), .. }) => error.clone(),
        _ => "failed".into(),
    }
}

/// The `--set NAME=VALUE`s, by name (a `$` before the name is left off).
fn given(sets: &[String], file: Option<&Path>) -> Result<BTreeMap<String, String>, String> {
    let mut args = match file {
        Some(file) => from_file(file)?,
        None => BTreeMap::new(),
    };
    let mut seen = std::collections::HashSet::new();
    for set in sets {
        let Some((name, value)) = set.split_once('=') else {
            return Err(format!("--set {set}: write it as NAME=VALUE"));
        };
        let name = name.trim();
        let name = name.strip_prefix('$').unwrap_or(name);
        if !seen.insert(name.to_string()) {
            return Err(format!("--set gives ${name} more than once"));
        }
        // over the file's value
        args.insert(name.to_string(), value.to_string());
    }
    Ok(args)
}

/// The inputs' values in a JSON file (`--set-file`): an object of names (a `$` before one is left off) and values,
/// text, numbers and booleans as their text, `null` as no value (NULL, but for a text input, which is empty).
fn from_file(file: &Path) -> Result<BTreeMap<String, String>, String> {
    let shown = file.display();
    let bytes = std::fs::read(file).map_err(|e| format!("--set-file {shown}: {e}"))?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("--set-file {shown}: not JSON: {e}"))?;
    let Some(object) = value.as_object() else {
        return Err(format!(
            "--set-file {shown}: give an object of the inputs' values, as {{\"region\": \"north\"}}"
        ));
    };
    let mut args = BTreeMap::new();
    for (name, value) in object {
        let name = name.strip_prefix('$').unwrap_or(name);
        let text = match value {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Null => String::new(),
            _ => {
                return Err(format!(
                    "--set-file {shown}: ${name} is a list or an object, not a value"
                ));
            }
        };
        args.insert(name.to_string(), text);
    }
    Ok(args)
}

/// Writes the result of each named cell that made its view, a query's, to `folder` as `name.<extension>`, by the
/// engine (`COPY`), all of its rows with their types; says where and how many rows.
fn write_outputs(
    app: &App,
    cells: &[ReportCell],
    folder: &Path,
    format: explore::Format,
) -> Result<Vec<(String, std::path::PathBuf, u64)>, String> {
    std::fs::create_dir_all(folder).map_err(|e| format!("--output {}: {e}", folder.display()))?;
    let mut written = Vec::new();
    for cell in cells {
        let ReportCell::Sql {
            name: Some(name),
            shown: Shown::Rows(_),
            ..
        } = cell
        else {
            continue;
        };
        if named::check_name(name).is_err() {
            continue;
        }
        let file = folder.join(format!("{name}.{}", format.extension()));
        let quoted = file.display().to_string().replace('\'', "''");
        let sql = format!(
            "COPY (SELECT * FROM \"{}\") TO '{quoted}' ({})",
            name.replace('"', "\"\""),
            format.options()
        );
        let batches = explore::run_to_end(&app.kernel, &sql).map_err(|failure| {
            let why = match failure {
                Failure::Sql(e) => e.message,
                _ => "the kernel stopped".into(),
            };
            format!("--output: writing {name}: {why}")
        })?;
        let rows = expect::first_value(&batches)
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        say!("Wrote {name}: {} to {}.", plural(rows as u128, "row"), file.display());
        written.push((name.clone(), file, rows));
    }
    Ok(written)
}

fn refusal_text(path: &str, refusal: Refusal) -> String {
    match refusal {
        Refusal::Missing => format!("there is no notebook {path}"),
        Refusal::BadPath(why) | Refusal::Invalid(why) => format!("{path}: {why}"),
        Refusal::Io(e) => format!("cannot read {path}: {e}"),
        other => format!("cannot read {path}: {other:?}"),
    }
}

/// The report's title: the notebook's file name without `.pnb`.
fn title_of(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.strip_suffix(".pnb").unwrap_or(name).to_string()
}

/// What a SQL cell shows in the report.
#[derive(Debug)]
pub enum Shown {
    /// not run: empty, or after a cell that failed
    NotRun,
    Rows(Rows),
    /// a statement's result: "Done", "Done · 3 rows changed"
    Summary(String),
    Error(String),
}

/// The first rows of a result, as text (NULL as `None`), and how many rows it had.
#[derive(Debug)]
pub struct Rows {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Option<String>>>,
    pub total: usize,
    /// the chart, when the cell shows its Chart tab
    pub chart: Option<Charted>,
}

/// A cell's chart in the report.
#[derive(Debug)]
pub enum Charted {
    /// the SVG, and the line under it
    Drawn { svg: String, caption: String },
    /// why there is none
    Failed(String),
}

#[derive(Debug)]
pub struct Column {
    pub name: String,
    /// the PintailDB type
    pub ty: String,
    /// numbers align right
    pub numeric: bool,
}

/// A cell as the report shows it.
#[derive(Debug)]
pub enum ReportCell {
    Markdown(String),
    /// an input and its value (`None`: NULL)
    Input {
        name: String,
        value: Option<String>,
    },
    Sql {
        source: String,
        name: Option<String>,
        shown: Shown,
        /// whether the result held to what the cell expects ([`crate::expect`]), when it expects something
        check: Option<expect::Outcome>,
    },
    /// a run cell: the notebook it runs, and why that stopped, if it did
    Run {
        path: String,
        error: Option<String>,
    },
}

struct Run {
    cells: Vec<ReportCell>,
    /// how many SQL and run cells ran
    ran: usize,
    /// the cell that failed, from 1
    failed: Option<usize>,
}

fn run_cells(
    app: &App,
    path: &str,
    cells: &[Cell],
    inputs: &[Param],
    setup: &str,
    settings: &Settings<'_>,
    report: bool,
) -> Run {
    let mut run = Run {
        cells: Vec::new(),
        ran: 0,
        failed: None,
    };
    for (index, cell) in cells.iter().enumerate() {
        let number = index + 1;
        let blank = cell.source.trim().is_empty();
        match cell.kind {
            CellKind::Markdown => run.cells.push(ReportCell::Markdown(cell.source.clone())),
            CellKind::Input => {
                let Some(name) = cell.name.as_deref().filter(|n| named::check_name(n).is_ok()) else {
                    continue;
                };
                let value = inputs
                    .iter()
                    .find(|p| p.name == name)
                    .and_then(|p| p.value.clone())
                    .filter(|v| !v.is_empty());
                run.cells.push(ReportCell::Input {
                    name: name.to_string(),
                    value,
                });
            }
            CellKind::Sql => {
                let (shown, check) = if blank || run.failed.is_some() {
                    (Shown::NotRun, None)
                } else {
                    run.ran += 1;
                    let keep = if report { settings.rows } else { 0 };
                    let (shown, check) = run_sql(app, number, cell, inputs, setup, keep);
                    if let Shown::Error(message) = &shown {
                        say!("cell {number}: failed: {message}");
                        run.failed = Some(number);
                    }
                    match &check {
                        Some(outcome) if outcome.passed() => say!("cell {number}: {}", outcome.text()),
                        Some(outcome) => {
                            say!("cell {number}: failed: {}", outcome.text());
                            run.failed = Some(number);
                        }
                        None => {}
                    }
                    (shown, check)
                };
                run.cells.push(ReportCell::Sql {
                    source: cell.source.clone(),
                    name: cell.name.clone(),
                    shown,
                    check,
                });
            }
            CellKind::Run => {
                let target = cell.source.trim().to_string();
                let mut error = None;
                if !blank && run.failed.is_none() {
                    run.ran += 1;
                    let started = Instant::now();
                    let outcome = chain::run(app, &target, &cell.args, inputs, Some(path), None);
                    let ms = started.elapsed().as_millis();
                    match outcome.error {
                        Some(stopped) => {
                            let at = match stopped.cell {
                                Some(c) if stopped.path != path => format!("cell {c} of {}: ", stopped.path),
                                _ => String::new(),
                            };
                            let message = format!("{at}{}", stopped.message);
                            say!("cell {number}: {target} failed: {message}");
                            error = Some(message);
                            run.failed = Some(number);
                        }
                        None => {
                            let cells = outcome.steps.iter().filter(|s| s.kind != "notebook").count();
                            say!(
                                "cell {number}: ran {target}, {}, {} ms",
                                plural(cells as u128, "cell"),
                                group(ms)
                            );
                        }
                    }
                }
                if !blank {
                    run.cells.push(ReportCell::Run { path: target, error });
                }
            }
        }
    }
    run
}

/// Runs a SQL cell; keeps the first `keep` rows of its result and counts the rest. With what the cell expects of the
/// result, whether it held to it.
fn run_sql(
    app: &App,
    number: usize,
    cell: &Cell,
    inputs: &[Param],
    setup: &str,
    keep: usize,
) -> (Shown, Option<expect::Outcome>) {
    let expected = match expect::Expect::of_cell(cell.expect.as_ref()) {
        Ok(expected) => expected,
        Err(why) => return (Shown::Error(why), None),
    };
    run_sql_shown(app, number, cell, inputs, setup, keep, expected.as_ref())
}

fn run_sql_shown(
    app: &App,
    number: usize,
    cell: &Cell,
    inputs: &[Param],
    setup: &str,
    keep: usize,
    expected: Option<&expect::Expect>,
) -> (Shown, Option<expect::Outcome>) {
    let view = cell.name.as_deref().filter(|n| named::check_name(n).is_ok());
    let ran = run_cell(
        app,
        &CellRun {
            sql: &cell.source,
            view,
            forget: None,
            params: inputs,
            setup,
            // a statement's count is in its first row
            rows: keep.max(1),
            run: None,
        },
    );
    let ran = match ran {
        Ok(ran) => ran,
        Err(failure) => return (Shown::Error(failure_text(failure)), None),
    };
    let page = ran.page;
    let number = label(number, cell);
    let first = expect::first_value(&page.batches);
    let summary = if ran.query { None } else { statement_summary(&page) };
    if let Some(summary) = summary {
        let rows: u64 = page.batches.iter().map(|b| b.num_rows() as u64).sum();
        let check = expected.map(|e| e.outcome(rows, page.done, first.as_ref().map(|v| v.as_deref())));
        if !page.done {
            app.kernel.close(page.id);
        }
        say!("{number}{summary}, {} ms", group(page.elapsed.as_millis()));
        return (Shown::Summary(summary), check);
    }
    let hidden = hidden_columns(cell);
    let (columns, rows) = first_rows(&page.schema, &page.batches, keep, &hidden);
    let mut total: usize = page.batches.iter().map(RecordBatch::num_rows).sum();
    let mut elapsed = page.elapsed;
    let mut done = page.done;
    let id = page.id;
    // the rest is counted, not kept: the line above the rows says of how many
    while !done {
        match app.kernel.page(id, MAX_PAGE_ROWS) {
            Ok(Page {
                batches,
                done: last,
                elapsed: at,
                ..
            }) => {
                total += batches.iter().map(RecordBatch::num_rows).sum::<usize>();
                elapsed = at;
                done = last;
            }
            Err(failure) => {
                let failed = failure_text(crate::CellFailure {
                    failure,
                    located: None,
                    in_cell: true,
                });
                return (Shown::Error(failed), None);
            }
        }
    }
    let rows_text = plural(total as u128, "row");
    say!("{number}{rows_text}, {} ms", group(elapsed.as_millis()));
    let chart = chart_open(cell).then(|| chart_of(app, cell, inputs, &page));
    let check = expected.map(|e| e.outcome(total as u64, true, first.as_ref().map(|v| v.as_deref())));
    let shown = Shown::Rows(Rows {
        columns,
        rows,
        total,
        chart,
    });
    (shown, check)
}

/// Whether the cell shows its Chart tab (its saved view's `tab`).
fn chart_open(cell: &Cell) -> bool {
    cell.view.as_ref().and_then(|v| v.get("tab")).and_then(|t| t.as_str()) == Some("chart")
}

/// How wide and high a chart is in the report, as the page's report draws it.
const CHART_WIDTH: f64 = 760.0;
const CHART_HEIGHT: f64 = 340.0;

/// The chart of the cell's result, `first` its first page: of every row, worked out by the engine.
fn chart_of(app: &App, cell: &Cell, inputs: &[Param], first: &Page) -> Charted {
    let columns = chart::columns_of(&first.schema);
    let saved = cell.view.as_ref().and_then(|v| v.get("chart"));
    let Some(spec) = chart::spec_of(saved, &columns, &first.batches) else {
        return Charted::Failed("There are no columns to chart.".into());
    };
    let rows = (|| -> Result<Vec<RecordBatch>, String> {
        let text = |failure: Failure| match failure {
            Failure::Sql(e) => e.message,
            Failure::Gone | Failure::Cut(_) => "the result was closed".into(),
            Failure::Stopped => "the kernel thread stopped".into(),
        };
        let sql = crate::with_inputs(&app.kernel, &cell.source, inputs).map_err(text)?;
        let statement = explore::last_statement(&app.database, &sql).map_err(|e| e.message)?;
        if explore::refuse_chart(&statement).is_some() {
            return Err("only a query's result has a chart".into());
        }
        let source = explore::refined(&statement, &explore::Refine::default());
        let charted = explore::chart_sql(&source, &chart::chart_by(&spec, &columns))?;
        explore::run_to_end(&app.kernel, &charted).map_err(text)
    })();
    let plotted = rows.and_then(|rows| chart::plot(&rows, &spec, &columns));
    match plotted {
        Ok(p) => {
            let mut caption = format!("Charted from all {} of the result", plural(p.rows as u128, "row"));
            if !p.notes.is_empty() {
                caption.push_str("; ");
                caption.push_str(&p.notes.join("; "));
            }
            caption.push('.');
            Charted::Drawn {
                svg: chart::svg(&p, CHART_WIDTH, CHART_HEIGHT),
                caption,
            }
        }
        Err(message) => Charted::Failed(message),
    }
}

/// "cell 3: " for the line printed, "cell 3 (by_region): " for a named cell.
fn label(number: usize, cell: &Cell) -> String {
    match cell.name.as_deref() {
        Some(name) if !name.is_empty() => format!("cell {number} ({name}): "),
        _ => format!("cell {number}: "),
    }
}

fn failure_text(failure: crate::CellFailure) -> String {
    let stopped = chain::stopped_at("", 0, failure);
    match (stopped.line, stopped.column) {
        (Some(line), Some(column)) => format!("{} (line {line}, column {column})", stopped.message),
        _ => stopped.message,
    }
}

/// The columns the cell hides in its table (its saved view's `hidden`): left out of the report, as in the page.
fn hidden_columns(cell: &Cell) -> Vec<String> {
    cell.view
        .as_ref()
        .and_then(|v| v.get("hidden"))
        .and_then(|h| h.as_array())
        .map(|names| names.iter().filter_map(|n| n.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// What a statement's result says, as the page puts it, when it is a count of rows changed or a success.
fn statement_summary(page: &Page) -> Option<String> {
    let fields = page.schema.fields();
    if fields.is_empty() {
        return Some("Done".into());
    }
    let rows: usize = page.batches.iter().map(RecordBatch::num_rows).sum();
    if fields.len() != 1 || rows > 1 {
        return None;
    }
    match fields[0].name().as_str() {
        "Count" => {
            let (_, values) = first_rows(&page.schema, &page.batches, 1, &[]);
            let n: u64 = values
                .first()
                .and_then(|r| r.first().cloned().flatten())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            Some(format!("Done · {} changed", plural(n, "row")))
        }
        "Success" => Some("Done".into()),
        _ => None,
    }
}

/// The first `keep` rows of `batches` as text (NULL as `None`), without the columns `hidden`, and the columns.
pub fn first_rows(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    keep: usize,
    hidden: &[String],
) -> (Vec<Column>, Vec<Vec<Option<String>>>) {
    let kept: Vec<usize> = (0..schema.fields().len())
        .filter(|&i| !hidden.iter().any(|h| h == schema.field(i).name()))
        .collect();
    let columns = kept
        .iter()
        .map(|&i| {
            let field = schema.field(i);
            Column {
                name: field.name().clone(),
                ty: field
                    .metadata()
                    .get("pintaildb.type")
                    .cloned()
                    .unwrap_or_else(|| field.data_type().to_string()),
                numeric: is_numeric(field.data_type()),
            }
        })
        .collect();
    let options = format_options();
    let mut rows = Vec::new();
    for batch in batches {
        if rows.len() >= keep {
            break;
        }
        let formatters: Vec<Option<ArrayFormatter<'_>>> = kept
            .iter()
            .map(|&i| ArrayFormatter::try_new(batch.column(i).as_ref(), &options).ok())
            .collect();
        for row in 0..batch.num_rows() {
            if rows.len() >= keep {
                break;
            }
            rows.push(
                kept.iter()
                    .zip(&formatters)
                    .map(|(&i, formatter)| {
                        if batch.column(i).is_null(row) {
                            return None;
                        }
                        Some(match formatter {
                            Some(f) => f.value(row).try_to_string().unwrap_or_else(|_| "?".into()),
                            None => "?".into(),
                        })
                    })
                    .collect(),
            );
        }
    }
    (columns, rows)
}

/// Values as text, dates and times as the engine writes them: a space, not a `T`, and only the digits of the fraction
/// there are.
pub(crate) fn format_options() -> FormatOptions<'static> {
    FormatOptions::new()
        .with_date_format(Some("%Y-%m-%d"))
        .with_datetime_format(Some("%Y-%m-%d %H:%M:%S%.f"))
        .with_timestamp_format(Some("%Y-%m-%d %H:%M:%S%.f"))
        .with_timestamp_tz_format(Some("%Y-%m-%d %H:%M:%S%.f%:z"))
        .with_time_format(Some("%H:%M:%S%.f"))
}

pub(crate) fn is_numeric(data_type: &DataType) -> bool {
    data_type.is_numeric()
}

/// `n` with its thousands grouped by commas.
fn group(n: impl Into<u128>) -> String {
    let digits = n.into().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 row", "1,204 rows".
fn plural(n: impl Into<u128>, what: &str) -> String {
    let n = n.into();
    format!("{} {what}{}", group(n), if n == 1 { "" } else { "s" })
}

/// "12 rows", "the first 50 of 2,000 rows".
fn rows_line(total: usize, shown: usize) -> String {
    let of = plural(total as u128, "row");
    if shown >= total {
        of
    } else {
        format!("the first {} of {of}", group(shown as u128))
    }
}

/// What the report holds.
pub struct ReportOptions {
    /// show each SQL cell's code
    pub code: bool,
    /// the most rows of a result shown
    pub rows: usize,
}

/// The time now, in UTC, as the report's header says it was made: `2026-12-09 14:03 UTC`.
fn made_now() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil(days);
    let minutes = (secs % 86_400) / 60;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", minutes / 60, minutes % 60)
}

/// Days since 1970-01-01 to a date (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// A Markdown cell as HTML: GitHub's Markdown; raw HTML in it shown as text, not run, and `javascript:` links
/// refused, as the page's Markdown is.
fn render_markdown(source: &str) -> String {
    markdown::to_html_with_options(source, &markdown::Options::gfm())
        .unwrap_or_else(|_| format!("<pre>{}</pre>", escape(source)))
}

/// The report as one HTML file, as the page makes it (`web/src/report.ts`): no script, nothing fetched (a content
/// policy says so), its style inline; no charts.
pub fn report_html(title: &str, cells: &[ReportCell], options: &ReportOptions, made: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cell in cells {
        match cell {
            ReportCell::Markdown(source) => {
                parts.push(format!("<section class=\"md\">{}</section>", render_markdown(source)))
            }
            ReportCell::Input { name, value } => parts.push(format!(
                "<section class=\"input\"><span class=\"label\">${}</span> <span class=\"value\">{}</span></section>",
                escape(name),
                value.as_deref().map_or("<i>NULL</i>".to_string(), escape)
            )),
            ReportCell::Run { path, error } => {
                let mut out = format!(
                    "<section class=\"md\"><p><em>Runs the notebook</em> <code>{}</code></p></section>",
                    escape(path)
                );
                if let Some(error) = error {
                    let _ = write!(out, "\n<pre class=\"error\">{}</pre>", escape(error));
                }
                parts.push(out);
            }
            ReportCell::Sql {
                source,
                name,
                shown,
                check,
            } => {
                let mut out: Vec<String> = Vec::new();
                if options.code {
                    let name = match name.as_deref().filter(|n| !n.is_empty()) {
                        Some(n) => format!("<div class=\"name\">as {}</div>", escape(n)),
                        None => String::new(),
                    };
                    out.push(format!(
                        "{name}<pre class=\"sql\"><code>{}</code></pre>",
                        escape(source)
                    ));
                }
                if let Some(outcome) = check {
                    let (class, mark) = if outcome.passed() {
                        ("pass", "✓")
                    } else {
                        ("fail", "✗")
                    };
                    out.push(format!(
                        "<p class=\"expect {class}\">{mark} {}</p>",
                        escape(outcome.text())
                    ));
                }
                match shown {
                    Shown::NotRun => out.push("<p class=\"note\">Not run.</p>".into()),
                    Shown::Error(message) => out.push(format!("<pre class=\"error\">{}</pre>", escape(message))),
                    Shown::Summary(summary) => out.push(format!("<p class=\"note\">{}</p>", escape(summary))),
                    Shown::Rows(r) => {
                        match &r.chart {
                            Some(Charted::Drawn { svg, caption }) => out.push(format!(
                                "<figure class=\"chart\">{svg}<figcaption>{}</figcaption></figure>",
                                escape(caption)
                            )),
                            Some(Charted::Failed(why)) => {
                                out.push(format!("<p class=\"note\">No chart: {}</p>", escape(why)))
                            }
                            None => {}
                        }
                        out.push(format!(
                            "<p class=\"note\">{}</p>",
                            escape(&rows_line(r.total, r.rows.len()))
                        ));
                        if !r.columns.is_empty() {
                            let num = |c: &Column| if c.numeric { " class=\"num\"" } else { "" };
                            let head: String = r
                                .columns
                                .iter()
                                .map(|c| {
                                    format!("<th{}>{}<span>{}</span></th>", num(c), escape(&c.name), escape(&c.ty))
                                })
                                .collect();
                            let body: Vec<String> = r
                                .rows
                                .iter()
                                .map(|row| {
                                    let tds: String = row
                                        .iter()
                                        .zip(&r.columns)
                                        .map(|(v, c)| match v {
                                            None => "<td class=\"null\">NULL</td>".to_string(),
                                            Some(v) => format!("<td{}>{}</td>", num(c), escape(v)),
                                        })
                                        .collect();
                                    format!("<tr>{tds}</tr>")
                                })
                                .collect();
                            out.push(format!(
                                "<div class=\"scroll\"><table><thead><tr>{head}</tr></thead><tbody>\n{}\n</tbody></table></div>",
                                body.join("\n")
                            ));
                        }
                    }
                }
                parts.push(format!("<section class=\"cell\">{}</section>", out.join("\n")));
            }
        }
    }
    let inputs: Vec<String> = cells
        .iter()
        .filter_map(|c| match c {
            ReportCell::Input { name, value } => Some(format!(
                "${} = {}",
                escape(name),
                value.as_deref().map_or("NULL".to_string(), escape)
            )),
            _ => None,
        })
        .collect();
    let inputs_line = if inputs.is_empty() {
        String::new()
    } else {
        format!(" · with {}", inputs.join(", "))
    };
    let title = escape(title);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; img-src data:">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="generator" content="PintailDB Notebook">
<title>{title}</title>
<style>{STYLE}</style>
</head>
<body>
<header><h1 class="title">{title}</h1><p class="made">Made {made} with PintailDB Notebook{inputs_line}</p></header>
<main>
{parts}
</main>
</body>
</html>
"#,
        made = escape(made),
        parts = parts.join("\n"),
    )
}

/// The report as Markdown: the Markdown as written, SQL in fenced blocks, results as tables.
pub fn report_markdown(title: &str, cells: &[ReportCell], options: &ReportOptions) -> String {
    let mut parts: Vec<String> = vec![format!("# {title}")];
    for cell in cells {
        match cell {
            ReportCell::Markdown(source) => parts.push(source.trim().to_string()),
            ReportCell::Input { name, value } => parts.push(format!(
                "**${name}** = {}",
                value
                    .as_deref()
                    .map_or("NULL".to_string(), |v| format!("`{}`", v.replace('`', "'")))
            )),
            ReportCell::Run { path, error } => {
                parts.push(format!("*Runs the notebook* `{path}`"));
                if let Some(error) = error {
                    parts.push(quote(error));
                }
            }
            ReportCell::Sql {
                source,
                name,
                shown,
                check,
            } => {
                if options.code {
                    // a fence longer than any run of backticks in the SQL
                    let longest = source.split(|c| c != '`').map(str::len).max().unwrap_or(0);
                    let fence = "`".repeat((longest + 1).max(3));
                    let name = match name.as_deref().filter(|n| !n.is_empty()) {
                        Some(n) => format!("*as {n}*\n\n"),
                        None => String::new(),
                    };
                    parts.push(format!("{name}{fence}sql\n{source}\n{fence}"));
                }
                if let Some(outcome) = check {
                    parts.push(if outcome.passed() {
                        format!("✓ {}", outcome.text())
                    } else {
                        format!("**✗ {}**", outcome.text())
                    });
                }
                match shown {
                    Shown::NotRun => parts.push("*Not run.*".into()),
                    Shown::Error(message) => parts.push(quote(message)),
                    Shown::Summary(summary) => parts.push(format!("*{summary}*")),
                    Shown::Rows(r) => {
                        parts.push(format!("*{}*", rows_line(r.total, r.rows.len())));
                        if !r.columns.is_empty() {
                            parts.push(markdown_table(&r.columns, &r.rows));
                        }
                    }
                }
            }
        }
    }
    format!("{}\n", parts.join("\n\n"))
}

fn quote(message: &str) -> String {
    format!("> {}", message.replace('\n', "\n> "))
}

/// A Markdown table: `|` escaped, line breaks as spaces, NULL as NULL; a value is text, not markup, in a viewer that
/// renders HTML in Markdown.
fn markdown_table(columns: &[Column], rows: &[Vec<Option<String>>]) -> String {
    let cell = |v: Option<&str>| match v {
        None => "NULL".to_string(),
        Some(v) => v
            .replace("\r\n", " ")
            .replace(['\r', '\n'], " ")
            .replace('|', "\\|")
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"),
    };
    let line = |values: Vec<String>| format!("| {} |", values.join(" | "));
    let mut lines = vec![
        line(columns.iter().map(|c| cell(Some(&c.name))).collect()),
        line(columns.iter().map(|_| "---".to_string()).collect()),
    ];
    lines.extend(
        rows.iter()
            .map(|r| line(r.iter().map(|v| cell(v.as_deref())).collect())),
    );
    lines.join("\n")
}

/// The report's style: the same as the page's report (`web/src/report.ts`).
const STYLE: &str = r#"
:root { color-scheme: light; --ink: #1c2024; --mute: #5f6670; --line: #e3e6ea; --panel: #f7f8fa; --kw: #2459c9; --err: #b42318; }
* { box-sizing: border-box; }
body { margin: 0; font: 15px/1.55 Inter, system-ui, -apple-system, 'Segoe UI', sans-serif; color: var(--ink); background: #fff; }
header, main { max-width: 900px; margin: 0 auto; padding: 0 24px; }
header { padding-top: 32px; border-bottom: 1px solid var(--line); margin-bottom: 8px; }
.title { margin: 0 0 4px; font-size: 26px; }
.made { margin: 0 0 16px; color: var(--mute); font-size: 13px; }
section { margin: 18px 0; }
.md h1, .md h2, .md h3 { line-height: 1.25; margin: 1.2em 0 0.4em; }
.md img { max-width: 100%; }
.md code, .sql, .error { font: 13px/1.5 ui-monospace, 'SF Mono', Menlo, Consolas, monospace; }
.md code { background: var(--panel); padding: 1px 5px; border-radius: 4px; }
.md pre { background: var(--panel); padding: 10px 12px; border-radius: 8px; overflow: auto; }
.md pre code { background: none; padding: 0; }
.md table { border-collapse: collapse; }
.md th, .md td { border: 1px solid var(--line); padding: 4px 8px; }
.md blockquote { margin: 0; padding-left: 12px; border-left: 3px solid var(--line); color: var(--mute); }
.input { display: inline-flex; gap: 8px; align-items: baseline; border: 1px solid var(--line); border-radius: 8px; padding: 6px 12px; background: var(--panel); margin-right: 8px; }
.input .label { font: 600 12px ui-monospace, Menlo, monospace; color: var(--mute); }
.input .value { font: 14px ui-monospace, Menlo, monospace; }
.cell .name { font: 12px ui-monospace, Menlo, monospace; color: var(--mute); margin-bottom: 4px; }
.sql { margin: 0; background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 10px 12px; overflow: auto; white-space: pre-wrap; }
.error { margin: 8px 0 0; color: var(--err); white-space: pre-wrap; background: #fdecea; border-radius: 8px; padding: 10px 12px; }
.note { margin: 8px 0 4px; color: var(--mute); font-size: 13px; }
.expect { margin: 8px 0 4px; font-size: 13px; font-weight: 600; }
.expect.pass { color: #1f7a4d; }
.expect.fail { color: var(--err); }
.chart { margin: 10px 0; }
.chart svg { max-width: 100%; height: auto; }
.chart figcaption { color: var(--mute); font-size: 12.5px; margin-top: 4px; }
.scroll { overflow: auto; border: 1px solid var(--line); border-radius: 8px; }
table { border-collapse: collapse; font-size: 13px; width: max-content; min-width: 100%; }
thead th { position: sticky; top: 0; background: var(--panel); text-align: left; font-weight: 600; padding: 6px 10px; border-bottom: 1px solid var(--line); white-space: nowrap; }
th span { display: block; font: 400 10.5px ui-monospace, Menlo, monospace; color: var(--mute); }
td { padding: 4px 10px; border-bottom: 1px solid var(--line); white-space: pre; font-variant-numeric: tabular-nums; }
tr:last-child td { border-bottom: 0; }
.num { text-align: right; }
.null { color: var(--mute); font-style: italic; }
@media print { header, main { max-width: none; } .scroll { overflow: visible; border: 0; } thead th { position: static; } section { break-inside: avoid; } }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_thousands() {
        assert_eq!(group(0u32), "0");
        assert_eq!(group(999u32), "999");
        assert_eq!(group(1_204u32), "1,204");
        assert_eq!(group(12_345_678u32), "12,345,678");
        assert_eq!(rows_line(1, 1), "1 row");
        assert_eq!(rows_line(2_000, 50), "the first 50 of 2,000 rows");
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_796), (2026, 12, 9));
        assert_eq!(civil(-1), (1969, 12, 31));
    }

    #[test]
    fn sets_by_name() {
        let args = given(&["region=south".into(), "$n=3".into(), "s=a=b".into()], None).unwrap();
        assert_eq!(args["region"], "south");
        assert_eq!(args["n"], "3");
        assert_eq!(args["s"], "a=b");
        assert!(given(&["region".into()], None).is_err());
        assert!(given(&["n=1".into(), "n=2".into()], None).is_err());
    }

    #[test]
    fn format_by_extension() {
        assert_eq!(Format::of(Path::new("out.HTML")), Some(Format::Html));
        assert_eq!(Format::of(Path::new("a/out.md")), Some(Format::Markdown));
        assert_eq!(Format::of(Path::new("out.txt")), None);
    }

    #[test]
    fn markdown_has_no_script() {
        let html = render_markdown("# Hi\n\n<script>alert(1)</script>\n\n[x](javascript:alert(1))");
        assert!(html.contains("<h1>Hi</h1>"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
        assert!(!html.contains("javascript:"), "{html}");
    }
}
