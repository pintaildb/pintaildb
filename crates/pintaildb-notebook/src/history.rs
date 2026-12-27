//! The history of a notebook's runs (`--run --history DIR`, and every run `pintaildb notebook schedule` makes).
//!
//! Each run gets a folder `DIR/<notebook path without .pnb>/<UTC time>/` with:
//! - `run.json`: when it started, how long it took, whether it failed and where, and each cell's outcome: its rows,
//!   its statement's summary, its error; for a result, the file of its snapshot and the digest of it;
//! - `report.html`: the report `--report` writes;
//! - `cell-N.csv`: a snapshot of each result: its first rows (as many as the report shows) as CSV.
//!
//! A run is compared with the one before it: a result whose snapshot or row count changed is listed in `run.json`
//! (`changed`) and printed. Only the newest runs are kept (`--keep`).

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::headless::{ReportCell, Rows, Shown};

/// The runs of a notebook kept when `--keep` doesn't say.
pub const DEFAULT_KEEP: usize = 100;

/// A time as an instant in UTC: `2026-12-13T08:07:05Z`.
pub fn iso(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = civil((secs / 86_400) as i64);
    let s = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// Days since 1970-01-01 to a date.
pub(crate) fn civil(days: i64) -> (i64, u32, u32) {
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

/// The folder of the runs of notebook `path` (a path in the notebook folder) under `history`. The path must be
/// relative and made of plain names (see [`check_path`]); nothing is checked here, so use [`record`] to write runs.
pub fn runs_of(history: &Path, path: &str) -> PathBuf {
    history.join(path.strip_suffix(".pnb").unwrap_or(path))
}

/// Checks that notebook `path` names a folder inside the history: relative, with no `..`, `.`, root or prefix
/// components, no empty names and no control characters or backslashes.
pub fn check_path(path: &str) -> Result<(), String> {
    let bad = || format!("{path:?} is not a path inside the history folder");
    // `components()` drops a `.` in the middle of a path, so those are refused by name
    let names_ok = path.split('/').all(|name| !matches!(name, "" | "." | ".."));
    if !names_ok || path.contains(['\\', '\0']) || path.chars().any(char::is_control) {
        return Err(bad());
    }
    let relative = path.strip_suffix(".pnb").unwrap_or(path);
    if relative.is_empty() {
        return Err(bad());
    }
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(_) => {}
            _ => return Err(bad()),
        }
    }
    Ok(())
}

/// A run as it is recorded.
pub struct Record<'a> {
    pub path: &'a str,
    pub started: SystemTime,
    pub ms: u128,
    pub cells: &'a [ReportCell],
    /// the cell that failed, from 1, and why
    pub failed: Option<(usize, String)>,
    /// the inputs' values
    pub inputs: Vec<(String, Option<String>)>,
    pub report: String,
}

/// What recording a run found.
pub struct Recorded {
    /// the run's folder
    pub folder: PathBuf,
    /// the run before, when there was one: whether it failed
    pub before_failed: Option<bool>,
    /// the results that changed since the run before: the cell, and its rows before and now
    pub changed: Vec<(usize, Option<u64>, u64)>,
}

/// Writes the run's folder, compares it with the run before and drops the runs past the newest `keep`.
pub fn record(history: &Path, record: &Record<'_>, keep: usize) -> Result<Recorded, String> {
    check_path(record.path)?;
    let runs = runs_of(history, record.path);
    std::fs::create_dir_all(&runs).map_err(|e| format!("cannot make {}: {e}", runs.display()))?;
    let before = latest(&runs);

    // a folder of its own: the time it started, and -2, -3, ... when two start in one second
    let stamp: String = iso(record.started).chars().filter(|c| *c != '-' && *c != ':').collect();
    let mut folder = runs.join(&stamp);
    let mut n = 1;
    while folder.exists() {
        n += 1;
        folder = runs.join(format!("{stamp}-{n}"));
    }
    std::fs::create_dir_all(&folder).map_err(|e| format!("cannot make {}: {e}", folder.display()))?;
    let write = |name: &str, text: &str| {
        std::fs::write(folder.join(name), text)
            .map_err(|e| format!("cannot write {}: {e}", folder.join(name).display()))
    };

    let mut cells = Vec::new();
    for (index, cell) in record.cells.iter().enumerate() {
        let number = index + 1;
        let Some(mut entry) = cell_entry(number, cell) else {
            continue;
        };
        if let ReportCell::Sql {
            shown: Shown::Rows(rows),
            ..
        } = cell
        {
            let csv = csv_of(rows);
            let file = format!("cell-{number}.csv");
            write(&file, &csv)?;
            entry["snapshot"] = file.into();
            entry["digest"] = digest(&csv, rows.total).into();
        }
        cells.push(entry);
    }

    // what changed since the run before: a result whose snapshot or row count differs
    let mut changed = Vec::new();
    let previous: Option<Value> = before
        .as_ref()
        .and_then(|b| std::fs::read(b.join("run.json")).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    if let Some(previous) = &previous {
        let earlier = |number: usize| {
            previous["cells"]
                .as_array()
                .and_then(|cells| cells.iter().find(|c| c["cell"].as_u64() == Some(number as u64)))
                .cloned()
        };
        for entry in &mut cells {
            let (Some(number), Some(digest)) = (entry["cell"].as_u64(), entry["digest"].as_str()) else {
                continue;
            };
            let then = earlier(number as usize);
            if then.as_ref().and_then(|t| t["digest"].as_str()) != Some(digest) {
                let rows = entry["rows"].as_u64().unwrap_or(0);
                changed.push((number as usize, then.and_then(|t| t["rows"].as_u64()), rows));
                entry["changed"] = true.into();
            }
        }
    }

    let mut run = json!({
        "notebook": record.path,
        "started": iso(record.started),
        "ms": record.ms as u64,
        "status": if record.failed.is_some() { "failed" } else { "ok" },
        "inputs": record.inputs.iter().map(|(name, value)| (name.clone(), value.clone().map_or(Value::Null, Value::from))).collect::<serde_json::Map<_, _>>(),
        "cells": cells,
        "report": "report.html",
    });
    if let Some((cell, error)) = &record.failed {
        run["failed_cell"] = (*cell as u64).into();
        run["error"] = error.clone().into();
    }
    if let Some(before) = &before {
        run["before"] = before.file_name().map(|n| n.to_string_lossy().into_owned()).into();
    }
    write("report.html", &record.report)?;
    write(
        "run.json",
        &(serde_json::to_string_pretty(&run).unwrap_or_default() + "\n"),
    )?;
    prune(&runs, keep.max(1));
    Ok(Recorded {
        folder,
        before_failed: previous.map(|p| p["status"] == "failed"),
        changed,
    })
}

/// A SQL or run cell's outcome as `run.json` and `--json` give it: its number, kind and name, `status` (`rows`,
/// `done`, `failed`, `not run`), its rows, its statement's summary or its error, and what it expected; `None` for a
/// Markdown or input cell.
pub fn cell_entry(number: usize, cell: &ReportCell) -> Option<Value> {
    match cell {
        ReportCell::Sql { name, shown, check, .. } => {
            let mut entry = json!({ "cell": number, "kind": "sql" });
            if let Some(name) = name {
                entry["name"] = name.clone().into();
            }
            match shown {
                Shown::NotRun => entry["status"] = "not run".into(),
                Shown::Summary(summary) => {
                    entry["status"] = "done".into();
                    entry["summary"] = summary.clone().into();
                }
                Shown::Error(message) => {
                    entry["status"] = "failed".into();
                    entry["error"] = message.clone().into();
                }
                Shown::Rows(rows) => {
                    entry["status"] = "rows".into();
                    entry["rows"] = (rows.total as u64).into();
                }
            }
            if let Some(outcome) = check {
                entry["expect"] = json!({
                    "status": if outcome.passed() { "pass" } else { "fail" },
                    "text": outcome.text(),
                });
                if !outcome.passed() {
                    entry["error"] = outcome.text().into();
                }
            }
            Some(entry)
        }
        ReportCell::Run { path, error } => {
            let mut entry = json!({ "cell": number, "kind": "run", "notebook": path });
            entry["status"] = if error.is_some() { "failed" } else { "done" }.into();
            if let Some(error) = error {
                entry["error"] = error.clone().into();
            }
            Some(entry)
        }
        ReportCell::Markdown(_) | ReportCell::Input { .. } => None,
    }
}

/// The newest run's folder: the names are times, so the greatest.
fn latest(runs: &Path) -> Option<PathBuf> {
    run_folders(runs).pop()
}

/// The runs' folders, oldest first.
fn run_folders(runs: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = std::fs::read_dir(runs)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("run.json").is_file())
        .collect();
    // 20261213T080705Z sorts before 20261213T080705Z-2 sorts before 20261213T080706Z
    folders.sort_by_key(|p| {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (stamp, n) = name
            .split_once('-')
            .map_or((name.clone(), 1), |(s, n)| (s.to_string(), n.parse().unwrap_or(1)));
        (stamp, n)
    });
    folders
}

/// Removes all but the newest `keep` runs.
fn prune(runs: &Path, keep: usize) {
    let folders = run_folders(runs);
    if folders.len() > keep {
        for old in &folders[..folders.len() - keep] {
            let _ = std::fs::remove_dir_all(old);
        }
    }
}

/// Whether a text, written as it is, would start a formula in a spreadsheet: `=`, `@`, a tab or a return, or `+` or
/// `-` followed by something that is not a number.
fn starts_formula(text: &str) -> bool {
    match text.chars().next() {
        Some('=' | '@' | '\t' | '\r') => true,
        Some('+' | '-') => text.parse::<f64>().is_err(),
        _ => false,
    }
}

/// The first rows of a result as CSV: a header of the column names, a NULL an empty field, text quoted when it has
/// to be (an empty text as `""`). A text that would start a formula in a spreadsheet gets a `'` in front of it, so
/// opening the snapshot in one does not run it.
pub fn csv_of(rows: &Rows) -> String {
    let field = |text: &str| {
        let guarded = if starts_formula(text) {
            format!("'{text}")
        } else {
            text.to_string()
        };
        let text = guarded.as_str();
        if text.is_empty() || text.contains([',', '"', '\n', '\r']) || text.starts_with(' ') || text.ends_with(' ') {
            format!("\"{}\"", text.replace('"', "\"\""))
        } else {
            text.to_string()
        }
    };
    let mut out = rows
        .columns
        .iter()
        .map(|c| field(&c.name))
        .collect::<Vec<_>>()
        .join(",");
    out.push('\n');
    for row in &rows.rows {
        let line: Vec<String> = row.iter().map(|v| v.as_deref().map_or(String::new(), field)).collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    out
}

/// The digest a result is compared by: of its snapshot and its row count.
fn digest(csv: &str, total: usize) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    context.update(csv.as_bytes());
    context.update(format!("\n{total}").as_bytes());
    context.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::Column;

    #[test]
    fn a_snapshot_is_csv_with_nulls_empty() {
        let rows = Rows {
            columns: vec![
                Column {
                    name: "a".into(),
                    ty: "VARCHAR".into(),
                    numeric: false,
                },
                Column {
                    name: "b, c".into(),
                    ty: "INTEGER".into(),
                    numeric: true,
                },
            ],
            rows: vec![
                vec![Some("x \"y\"".into()), None],
                vec![Some(String::new()), Some("2".into())],
            ],
            total: 2,
            chart: None,
        };
        assert_eq!(csv_of(&rows), "a,\"b, c\"\n\"x \"\"y\"\"\",\n\"\",2\n");
    }

    fn text_rows(texts: &[&str]) -> Rows {
        Rows {
            columns: vec![Column {
                name: "t".into(),
                ty: "VARCHAR".into(),
                numeric: false,
            }],
            rows: texts.iter().map(|t| vec![Some((*t).to_string())]).collect(),
            total: texts.len(),
            chart: None,
        }
    }

    #[test]
    fn a_formula_in_a_snapshot_is_not_a_formula() {
        let csv = csv_of(&text_rows(&[
            "=1+1", "@SUM(A1)", "+A1", "-A1", "-", "-5", "+2.5", "plain", "a=b",
        ]));
        assert_eq!(csv, "t\n'=1+1\n'@SUM(A1)\n'+A1\n'-A1\n'-\n-5\n+2.5\nplain\na=b\n");
    }

    #[test]
    fn a_formula_guard_keeps_commas_quoted() {
        assert_eq!(csv_of(&text_rows(&["=a,b"])), "t\n\"'=a,b\"\n");
    }

    #[test]
    fn paths_must_be_plain_names_inside_the_history() {
        for bad in [
            "",
            "/etc/x",
            "../x",
            "a/../../x",
            "a/./b",
            "./a",
            ".pnb",
            "a\\b",
            "a/b\nc",
            "a//b/",
        ] {
            assert!(check_path(bad).is_err(), "{bad:?} should be refused");
        }
        for good in [
            "report.pnb",
            "sales/daily.pnb",
            "sales/daily",
            ".hidden/x.pnb",
            "a..b/c",
        ] {
            assert!(check_path(good).is_ok(), "{good:?} should be allowed");
        }
    }

    #[test]
    fn record_refuses_paths_outside_the_history_and_writes_nothing() {
        let base = std::env::temp_dir().join(format!("pintail-history-{}", std::process::id()));
        let history = base.join("history");
        std::fs::create_dir_all(&history).unwrap();
        let outside = base.join("outside");
        std::fs::create_dir_all(outside.join("victim")).unwrap();
        std::fs::write(outside.join("victim").join("run.json"), "{}").unwrap();

        for bad in ["../outside", "../../outside/victim", outside.to_str().unwrap()] {
            let run = Record {
                path: bad,
                started: SystemTime::now(),
                ms: 0,
                cells: &[],
                failed: None,
                inputs: vec![],
                report: String::new(),
            };
            assert!(record(&history, &run, 1).is_err(), "{bad:?} should be refused");
        }
        // nothing was pruned or written outside the history folder
        assert!(outside.join("victim").join("run.json").is_file());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn times_are_utc_instants() {
        assert_eq!(
            iso(UNIX_EPOCH + std::time::Duration::from_secs(1_765_613_225)),
            "2025-12-13T08:07:05Z"
        );
    }
}
