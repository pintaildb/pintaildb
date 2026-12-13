//! `pintaildb notebook NOTEBOOK.pnb --run`: the cells run with no browser, the exit code says whether one failed, and
//! `--report` writes what they show, as HTML or Markdown.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

fn temp_dir() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pintail-notebook-headless-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn write(dir: &Path, name: &str, cells: Value) -> PathBuf {
    let path = dir.join(name);
    let notebook = json!({ "format": "pintaildb-notebook/1", "database": ":memory:", "cells": cells });
    std::fs::write(&path, notebook.to_string()).unwrap();
    path
}

fn run(args: &[&str]) -> i32 {
    pintaildb_notebook::main(
        std::iter::once("pintaildb-notebook")
            .chain(args.iter().copied())
            .map(String::from),
    )
}

fn sales(dir: &Path) -> PathBuf {
    write(
        dir,
        "prep.pnb",
        json!([
            { "kind": "input", "name": "year", "source": "2023", "input": { "type": "number" } },
            { "kind": "sql", "name": "sales", "source": "SELECT * FROM (VALUES ('north', 2024, 120.5), ('south', 2024, 80.25), ('north', 2023, 99.0)) t(region, year, amount) WHERE year = $year" },
        ]),
    );
    write(
        dir,
        "sales.pnb",
        json!([
            { "kind": "markdown", "source": "# Sales\n\nBy <b>region</b>." },
            { "kind": "input", "name": "region", "source": "south", "input": { "type": "text" } },
            { "kind": "run", "source": "prep.pnb", "args": { "year": "2024" } },
            { "kind": "sql", "name": "picked", "source": "SELECT region, amount FROM sales WHERE region = $region" },
            { "kind": "sql", "source": "CREATE TABLE t AS SELECT range AS i FROM range(120)" },
            { "kind": "sql", "source": "SELECT i, i * 2 AS twice FROM t ORDER BY i", "view": { "hidden": ["twice"] } },
        ]),
    )
}

#[test]
fn runs_and_writes_an_html_report() {
    let dir = temp_dir();
    let notebook = sales(&dir);
    let report = dir.join("out.html");
    let code = run(&[
        notebook.to_str().unwrap(),
        "--run",
        "--report",
        report.to_str().unwrap(),
        "--rows",
        "5",
    ]);
    assert_eq!(code, 0);
    let html = std::fs::read_to_string(&report).unwrap();
    assert!(html.contains("<title>sales</title>"), "{html}");
    assert!(html.contains("default-src 'none'"), "{html}");
    assert!(!html.contains("<script"), "{html}");
    // the Markdown rendered, its HTML shown as text
    assert!(html.contains("<h1>Sales</h1>"), "{html}");
    assert!(html.contains("&lt;b&gt;region&lt;/b&gt;"), "{html}");
    assert!(html.contains("with $region = south"), "{html}");
    assert!(
        html.contains("<em>Runs the notebook</em> <code>prep.pnb</code>"),
        "{html}"
    );
    // the input the run cell gave the notebook it ran: 2024, not the 2023 saved there
    assert!(html.contains("<td>south</td><td class=\"num\">80.25</td>"), "{html}");
    assert!(html.contains("Done · 120 rows changed"), "{html}");
    assert!(html.contains("the first 5 of 120 rows"), "{html}");
    // a column the cell hides is left out
    assert!(!html.contains(">twice<"), "{html}");
}

#[test]
fn set_gives_an_input_and_markdown_reports() {
    let dir = temp_dir();
    let notebook = sales(&dir);
    let report = dir.join("out.md");
    let code = run(&[
        notebook.to_str().unwrap(),
        "--run",
        "--set",
        "region=north",
        "--report",
        report.to_str().unwrap(),
        "--no-sql",
    ]);
    assert_eq!(code, 0);
    let md = std::fs::read_to_string(&report).unwrap();
    assert!(md.starts_with("# sales\n\n# Sales"), "{md}");
    assert!(md.contains("**$region** = `north`"), "{md}");
    assert!(md.contains("| north | 120.50 |"), "{md}");
    assert!(!md.contains("```sql"), "{md}");
}

#[test]
fn a_failing_cell_stops_the_run() {
    let dir = temp_dir();
    let notebook = write(
        &dir,
        "bad.pnb",
        json!([
            { "kind": "sql", "source": "SELECT 1 AS one" },
            { "kind": "sql", "source": "SELECT nope" },
            { "kind": "sql", "source": "SELECT 2" },
        ]),
    );
    let report = dir.join("bad.md");
    let code = run(&[
        notebook.to_str().unwrap(),
        "--run",
        "--report",
        report.to_str().unwrap(),
    ]);
    assert_eq!(code, 1);
    let md = std::fs::read_to_string(&report).unwrap();
    assert!(md.contains("> Referenced column \"nope\" was not found"), "{md}");
    assert!(md.contains("(line 1, column 8)"), "{md}");
    assert!(md.ends_with("```sql\nSELECT 2\n```\n\n*Not run.*\n"), "{md}");
}

#[test]
fn refuses_what_it_cannot_run() {
    let dir = temp_dir();
    let notebook = sales(&dir);
    let path = notebook.to_str().unwrap();
    // an input the notebook doesn't have
    assert_eq!(run(&[path, "--run", "--set", "nope=1"]), 1);
    // a report of no format it writes
    assert_eq!(
        run(&[path, "--run", "--report", dir.join("out.txt").to_str().unwrap()]),
        1
    );
    // --run with no notebook, and --set without --run
    assert_eq!(run(&["--run"]), 1);
    assert_ne!(run(&[path, "--set", "region=north"]), 0);
    // nothing was written
    assert!(!dir.join("out.txt").exists());
}

/// A cell whose Chart tab is open has its chart in the HTML report, of every row: the one it saved, or the one the
/// page suggests; lines over dates, a pie, a stack split by a column.
#[test]
fn an_html_report_draws_the_charts_of_cells_showing_them() {
    let dir = temp_dir();
    let notebook = write(
        &dir,
        "charts.pnb",
        json!([
            { "kind": "sql", "source": "SELECT 'r' || (range % 3) AS region, range AS amount FROM range(5000)", "view": { "tab": "chart" } },
            { "kind": "sql", "source": "SELECT DATE '2024-01-01' + range::INTEGER AS day, range * 1.5 AS n FROM range(60)",
              "view": { "tab": "chart", "chart": { "x": 0, "y": [1], "aggregate": "none", "kind": "line", "of": "day\u{0}n" } } },
            { "kind": "sql", "source": "SELECT 'k' || (range % 4) AS k, range AS v FROM range(100)",
              "view": { "tab": "chart", "chart": { "x": 0, "y": [1], "aggregate": "sum", "kind": "pie", "of": "k\u{0}v" } } },
            { "kind": "sql", "source": "SELECT range % 5 AS x, 's' || (range % 2) AS s, 1 AS one FROM range(1000)",
              "view": { "tab": "chart", "chart": { "x": 0, "y": [2], "by": 1, "aggregate": "count", "kind": "column", "stack": "normal", "of": "x\u{0}s\u{0}one" } } },
            { "kind": "sql", "source": "SELECT 1 AS a", "view": { "tab": "plan" } },
        ]),
    );
    let report = dir.join("charts.html");
    let code = run(&[
        notebook.to_str().unwrap(),
        "--run",
        "--report",
        report.to_str().unwrap(),
        "--rows",
        "5",
    ]);
    assert_eq!(code, 0);
    let html = std::fs::read_to_string(&report).unwrap();
    assert_eq!(html.matches("<figure class=\"chart\"><svg").count(), 4, "{html}");
    assert!(!html.contains("<script"), "{html}");
    // suggested: the regions across, the amounts summed, of all 5,000 rows though the report shows 5
    assert!(html.contains("Charted from all 5,000 rows of the result"), "{html}");
    assert!(html.contains(">sum(amount)</text>"), "{html}");
    assert!(html.contains(">r2</text>"), "{html}");
    assert!(html.contains("the first 5 of 5,000 rows"), "{html}");
    // a line over the days, its axis by month
    assert!(html.contains(">2024-02</text>"), "{html}");
    assert!(html.contains("stroke-width=\"2\""), "{html}");
    // a pie: its slices are arcs, its legend the categories
    assert!(html.contains(" 0 0 1 ") || html.contains(" 0 1 1 "), "{html}");
    assert!(html.contains(">k3</text>"), "{html}");
    // split by s: a legend of its two values
    assert!(html.contains(">s0</text>") && html.contains(">s1</text>"), "{html}");
    // a cell showing its plan has no chart
    assert_eq!(html.matches("<figcaption>").count(), 4, "{html}");
}

/// A cell whose result doesn't hold to what it expects fails the run there; one that does says so in the report.
#[test]
fn an_expectation_not_met_stops_the_run() {
    let dir = temp_dir();
    let notebook = write(
        &dir,
        "checks.pnb",
        json!([
            { "kind": "sql", "source": "CREATE TABLE orders AS SELECT range AS id, range * 10 AS amount FROM range(5000)",
              "expect": { "of": "value", "op": "=", "value": "5000" } },
            { "kind": "sql", "source": "SELECT * FROM orders WHERE amount < 0", "expect": { "of": "rows", "op": "=", "value": "0" } },
            { "kind": "sql", "source": "SELECT sum(amount) FROM orders", "expect": { "of": "value", "op": ">=", "value": "1e9" } },
            { "kind": "sql", "source": "SELECT 'not run'" },
        ]),
    );
    let report = dir.join("checks.html");
    let code = run(&[
        notebook.to_str().unwrap(),
        "--run",
        "--report",
        report.to_str().unwrap(),
    ]);
    assert_eq!(code, 1);
    let html = std::fs::read_to_string(&report).unwrap();
    // a statement's count is its first value
    assert!(
        html.contains("<p class=\"expect pass\">✓ Expected the first value = 5000: it is 5000.</p>"),
        "{html}"
    );
    assert!(
        html.contains("<p class=\"expect pass\">✓ Expected rows = 0: 0 rows.</p>"),
        "{html}"
    );
    assert!(
        html.contains("<p class=\"expect fail\">✗ Expected the first value ≥ 1e9, but it is 124975000.</p>"),
        "{html}"
    );
    assert!(html.contains("Not run."), "{html}");

    // a cell whose expectation can't be read fails as it runs
    let notebook = write(
        &dir,
        "wrong.pnb",
        json!([{ "kind": "sql", "source": "SELECT 1", "expect": { "of": "rows", "op": "=", "value": "x" } }]),
    );
    assert_eq!(run(&[notebook.to_str().unwrap(), "--run"]), 1);
}

#[test]
fn inputs_from_a_file_results_to_a_folder_and_a_summary_as_json() {
    let dir = temp_dir();
    let notebook = write(
        &dir,
        "report.pnb",
        json!([
            { "kind": "input", "name": "region", "source": "north", "input": { "type": "text" } },
            { "kind": "input", "name": "least", "source": "0", "input": { "type": "number" } },
            { "kind": "sql", "name": "picked", "source": "SELECT * FROM (VALUES ('north', 120.5), ('south', 80.25), ('south', 99.0)) t(region, amount) WHERE region = $region AND amount >= $least" },
            { "kind": "sql", "source": "SELECT count(*) AS n FROM picked", "expect": { "of": "value", "op": ">=", "value": "1" } },
        ]),
    );
    let inputs = dir.join("inputs.json");
    std::fs::write(&inputs, r#"{"region": "south", "$least": 90}"#).unwrap();
    let out = dir.join("out");
    let ran = std::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-notebook"))
        .args([
            notebook.to_str().unwrap(),
            "--run",
            "--set-file",
            inputs.to_str().unwrap(),
        ])
        .args(["--output", out.to_str().unwrap(), "--output-format", "csv", "--json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{stderr}");
    // the lines a cell go to stderr, stdout is the summary's alone
    assert!(stderr.contains("Wrote picked: 1 row to"), "{stderr}");
    let summary: Value = serde_json::from_slice(&ran.stdout).unwrap();
    assert_eq!(summary["status"], "ok");
    assert_eq!(summary["inputs"], json!({ "region": "south", "least": "90" }));
    assert_eq!(
        summary["cells"][0],
        json!({ "cell": 3, "kind": "sql", "name": "picked", "status": "rows", "rows": 1 })
    );
    assert_eq!(summary["cells"][1]["expect"]["status"], "pass");
    let file = out.join("picked.csv");
    assert_eq!(
        summary["outputs"],
        json!([{ "name": "picked", "file": file.display().to_string(), "format": "csv", "rows": 1 }])
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "region,amount\nsouth,99.00\n");

    // --set over the file; Parquet by default
    let parquet = dir.join("parquet");
    let code = run(&[
        notebook.to_str().unwrap(),
        "--run",
        "--set-file",
        inputs.to_str().unwrap(),
        "--set",
        "least=0",
        "--output",
        parquet.to_str().unwrap(),
    ]);
    assert_eq!(code, 0);
    assert!(
        std::fs::read(parquet.join("picked.parquet"))
            .unwrap()
            .starts_with(b"PAR1")
    );

    // a failed run writes nothing, and says why in its summary
    let failing = dir.join("failing");
    std::fs::write(&inputs, r#"{"region": "west"}"#).unwrap();
    let ran = std::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-notebook"))
        .args([
            notebook.to_str().unwrap(),
            "--run",
            "--set-file",
            inputs.to_str().unwrap(),
        ])
        .args(["--output", failing.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(1));
    let summary: Value = serde_json::from_slice(&ran.stdout).unwrap();
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["failed_at"], 4);
    assert_eq!(summary["error"], "Expected the first value ≥ 1, but it is 0.");
    assert!(!failing.exists());

    // what the file can't give
    for (text, why) in [
        ("[1]", "object"),
        (r#"{"region": [1]}"#, "list"),
        (r#"{"nope": 1}"#, "no input $nope"),
    ] {
        std::fs::write(&inputs, text).unwrap();
        let ran = std::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-notebook"))
            .args([
                notebook.to_str().unwrap(),
                "--run",
                "--set-file",
                inputs.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&ran.stderr);
        assert!(stderr.contains(why), "{text}: {stderr}");
    }
}

#[test]
fn a_connection_the_notebook_names_but_the_machine_lacks_stops_the_run() {
    let dir = temp_dir();
    let path = dir.join("lake.pnb");
    let notebook = json!({
        "format": "pintaildb-notebook/2",
        "database": ":memory:",
        "connections": ["no_such_connection_here_42"],
        "cells": [{ "kind": "sql", "source": "CREATE TABLE ran AS SELECT 1" }],
    });
    std::fs::write(&path, notebook.to_string()).unwrap();
    let ran = std::process::Command::new(env!("CARGO_BIN_EXE_pintaildb-notebook"))
        .args([path.to_str().unwrap(), "--run"])
        // the secrets of a home of its own, not the user's
        .env("HOME", &dir)
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(
        stderr.contains("reads with connection no_such_connection_here_42, which is not set up here"),
        "{stderr}"
    );
    // no cell ran
    assert!(!String::from_utf8_lossy(&ran.stdout).contains("cell 1"));
}

/// A number input with a range takes no `--set` value outside it, as the page takes none; an input shown in the
/// Inputs panel alone is an input all the same.
#[test]
fn a_value_outside_an_inputs_range_is_refused() {
    let dir = temp_dir();
    let notebook = write(
        &dir,
        "discount.pnb",
        json!([
            { "kind": "input", "name": "discount", "source": "0.1",
              "input": { "type": "number", "min": 0, "max": 1, "label": "Discount rate", "panel": true } },
            { "kind": "sql", "source": "SELECT 100 * (1 - $discount) AS net" },
        ]),
    );
    let path = notebook.to_str().unwrap();
    let report = dir.join("out.md");
    let out = report.to_str().unwrap();
    assert_eq!(run(&[path, "--run", "--set", "discount=0.25", "--report", out]), 0);
    assert!(std::fs::read_to_string(&report).unwrap().contains("75"));
    assert_eq!(run(&[path, "--run", "--set", "discount=1.5"]), 1);
    assert_eq!(run(&[path, "--run", "--set", "discount=-1"]), 1);
    assert_eq!(run(&[path, "--run", "--set", "discount=1"]), 0);
}
