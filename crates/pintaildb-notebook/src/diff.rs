//! `pintaildb notebook diff OLD NEW`: what changed between two notebooks, cell by cell.
//!
//! Cells are matched by id, which a cell keeps across saves. A cell is added, removed, moved (its place among the
//! cells both have changed), or changed: its source shown as a line diff, its other parts (name, kind, view, input,
//! values given, what is folded, its kept result) named in one line each. The exit code is that of `diff`: 0 when the
//! notebooks are the same, 1 when they differ, 2 when one can't be read.
//!
//! Given seven arguments, as git gives a diff driver (`path old-file old-hex old-mode new-file new-hex new-mode`), it
//! compares the two files, names them by `path` and exits 0, which git needs; so with
//! `*.pnb diff=pintaildb` in `.gitattributes` and `git config diff.pintaildb.command "pintaildb notebook diff"`,
//! `git diff` and `git log -p` show notebooks this way.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::PathBuf;

use clap::Parser;

use crate::notebooks::{self, Cell, CellKind, Notebook};

/// Lines of context around a change in a source.
const CONTEXT: usize = 2;
/// Above this many line pairs, a source is shown as all removed and all added.
const MAX_PAIRS: usize = 4_000_000;

#[derive(Parser, Debug)]
#[command(
    name = "pintaildb notebook diff",
    about = "Show what changed between two notebooks, cell by cell.",
    after_help = "As a git diff driver: put `*.pnb diff=pintaildb` in .gitattributes and run\n  \
                  git config diff.pintaildb.command \"pintaildb notebook diff\""
)]
struct Options {
    /// The notebook before and the notebook after (or the seven arguments git gives a diff driver).
    #[arg(num_args = 2..=7, value_name = "FILES", required = true)]
    files: Vec<PathBuf>,
    /// Colour the lines added and removed: auto (when writing to a terminal), always or never.
    #[arg(long, value_name = "WHEN", default_value = "auto", value_parser = ["auto", "always", "never"])]
    color: String,
}

/// Runs `pintaildb notebook diff` with `args` (the program's name first); returns the exit code.
pub fn main(args: impl IntoIterator<Item = String>) -> i32 {
    let options = match Options::try_parse_from(args) {
        Ok(options) => options,
        Err(error) => {
            let code = if error.use_stderr() { 2 } else { 0 };
            let _ = error.print();
            return code;
        }
    };
    let (old, new, names, driver) = match options.files.as_slice() {
        [old, new] => (old, new, (old.display().to_string(), new.display().to_string()), false),
        [path, old, _, _, new, _, _] => {
            let path = path.display().to_string();
            (old, new, (format!("a/{path}"), format!("b/{path}")), true)
        }
        _ => {
            eprintln!("pintaildb notebook diff: give two notebooks, or the seven arguments of a git diff driver");
            return 2;
        }
    };
    let read = |file: &PathBuf| -> Result<Notebook, String> {
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            // a file git adds or deletes is compared with /dev/null, which is no notebook: none at all
            Err(e) if driver && e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", file.display())),
        };
        if bytes.is_empty() {
            return Ok(Notebook {
                format: notebooks::FORMAT.into(),
                database: None,
                results: false,
                schedule: None,
                connections: Vec::new(),
                cells: Vec::new(),
            });
        }
        notebooks::parse(&bytes).map_err(|e| format!("{}: {}", file.display(), refusal_text(e)))
    };
    let (old, new) = match (read(old), read(new)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("pintaildb notebook diff: {e}");
            return 2;
        }
    };
    let color = match options.color.as_str() {
        "always" => true,
        "never" => false,
        _ => std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    let text = diff(&old, &new, &names, color);
    print!("{text}");
    if driver || text.is_empty() { 0 } else { 1 }
}

fn refusal_text(refusal: notebooks::Refusal) -> String {
    match refusal {
        notebooks::Refusal::Invalid(why) | notebooks::Refusal::BadPath(why) => why,
        notebooks::Refusal::Io(e) => e.to_string(),
        other => format!("{other:?}"),
    }
}

/// How a line of the output is coloured; what it is, to the page.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Paint {
    Plain,
    Head,
    Added,
    Removed,
    Hunk,
}

/// A line of what changed.
#[derive(Debug, PartialEq, serde::Serialize)]
pub struct Line {
    pub kind: Paint,
    pub text: String,
}

#[derive(Default)]
struct Out {
    lines: Vec<Line>,
}

impl Out {
    fn line(&mut self, kind: Paint, text: &str) {
        self.lines.push(Line {
            kind,
            text: text.into(),
        });
    }
}

/// `lines` as the command prints them.
fn print(lines: &[Line], color: bool) -> String {
    let mut text = String::new();
    for Line { kind, text: line } in lines {
        let code = match kind {
            Paint::Plain => None,
            Paint::Head => Some("1"),
            Paint::Added => Some("32"),
            Paint::Removed => Some("31"),
            Paint::Hunk => Some("36"),
        };
        match code {
            Some(code) if color => {
                let _ = writeln!(text, "\x1b[{code}m{line}\x1b[0m");
            }
            _ => {
                let _ = writeln!(text, "{line}");
            }
        }
    }
    text
}

/// What changed from `old` to `new`, as the command prints it; empty when nothing did. `names` are the two files'.
pub fn diff(old: &Notebook, new: &Notebook, names: &(String, String), color: bool) -> String {
    let body = changed(old, new);
    if body.is_empty() {
        return String::new();
    }
    let mut out = Out::default();
    out.line(Paint::Head, &format!("--- {}", names.0));
    out.line(Paint::Head, &format!("+++ {}", names.1));
    out.lines.extend(body);
    print(&out.lines, color)
}

/// What changed from `old` to `new`, line by line; nothing when they are the same.
pub fn changed(old: &Notebook, new: &Notebook) -> Vec<Line> {
    let mut body = Out::default();
    if old.database != new.database {
        body.line(
            Paint::Head,
            &format!("database: {} → {}", shown(&old.database), shown(&new.database)),
        );
    }
    if old.schedule != new.schedule {
        body.line(
            Paint::Head,
            &format!("schedule: {} → {}", shown(&old.schedule), shown(&new.schedule)),
        );
    }
    if old.connections != new.connections {
        let list = |names: &[String]| {
            if names.is_empty() {
                "none".to_string()
            } else {
                names.join(", ")
            }
        };
        body.line(
            Paint::Head,
            &format!("connections: {} → {}", list(&old.connections), list(&new.connections)),
        );
    }
    if old.results != new.results {
        body.line(
            Paint::Head,
            &format!(
                "results kept in the file: {} → {}",
                yes_no(old.results),
                yes_no(new.results)
            ),
        );
    }

    let old_at: HashMap<&str, usize> = old.cells.iter().enumerate().map(|(i, c)| (c.id.as_str(), i)).collect();
    let new_ids: HashSet<&str> = new.cells.iter().map(|c| c.id.as_str()).collect();
    // the cells both have, in the new order, by their place in the old; those off the longest run in order moved
    let both: Vec<usize> = new
        .cells
        .iter()
        .filter_map(|c| old_at.get(c.id.as_str()).copied())
        .collect();
    let stayed: HashSet<usize> = longest_increasing(&both).into_iter().collect();

    // removed cells first, where they were
    for (i, cell) in old.cells.iter().enumerate() {
        if !new_ids.contains(cell.id.as_str()) {
            body.line(Paint::Head, &format!("cell {} ({}): removed", i + 1, describe(cell)));
            for line in notebooks::lines_of(&cell.source) {
                body.line(Paint::Removed, &format!("  -{line}"));
            }
        }
    }
    for (j, cell) in new.cells.iter().enumerate() {
        let Some(&i) = old_at.get(cell.id.as_str()) else {
            body.line(Paint::Head, &format!("cell {} ({}): added", j + 1, describe(cell)));
            for line in notebooks::lines_of(&cell.source) {
                body.line(Paint::Added, &format!("  +{line}"));
            }
            continue;
        };
        let before = &old.cells[i];
        let changes = changes(before, cell);
        let moved = !stayed.contains(&i);
        let source = before.source != cell.source;
        if changes.is_empty() && !moved && !source {
            continue;
        }
        let place = if i == j {
            format!("cell {}", j + 1)
        } else {
            format!("cell {} → {}", i + 1, j + 1)
        };
        let mut what = Vec::new();
        if moved {
            what.push("moved");
        }
        if source || !changes.is_empty() {
            what.push("changed");
        }
        body.line(
            Paint::Head,
            &format!("{place} ({}): {}", describe(cell), what.join(", ")),
        );
        for change in changes {
            body.line(Paint::Plain, &format!("  {change}"));
        }
        if source {
            source_diff(
                &mut body,
                &notebooks::lines_of(&before.source),
                &notebooks::lines_of(&cell.source),
            );
        }
    }
    body.lines
}

fn shown(database: &Option<String>) -> String {
    match database {
        Some(d) => format!("{d:?}"),
        None => "none".into(),
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn kind_name(kind: CellKind) -> &'static str {
    match kind {
        CellKind::Sql => "sql",
        CellKind::Markdown => "markdown",
        CellKind::Input => "input",
        CellKind::Run => "run",
    }
}

/// A cell in a few words: its kind, and its name or the start of its first line.
fn describe(cell: &Cell) -> String {
    let kind = kind_name(cell.kind);
    if let Some(name) = &cell.name {
        return format!("{kind} {name}");
    }
    let first = cell.source.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if first.is_empty() {
        return kind.into();
    }
    let short: String = first.chars().take(40).collect();
    let more = if first.chars().count() > 40 { "…" } else { "" };
    format!("{kind} \"{short}{more}\"")
}

/// The parts of a cell other than its source that changed, one line each.
fn changes(old: &Cell, new: &Cell) -> Vec<String> {
    let mut out = Vec::new();
    if old.kind != new.kind {
        out.push(format!("kind: {} → {}", kind_name(old.kind), kind_name(new.kind)));
    }
    if old.name != new.name {
        out.push(format!("name: {} → {}", shown(&old.name), shown(&new.name)));
    }
    let json = |v: &Option<serde_json::Map<String, serde_json::Value>>| match v {
        Some(map) => serde_json::Value::Object(map.clone()).to_string(),
        None => "none".into(),
    };
    if old.view != new.view {
        out.push(format!("view: {} → {}", json(&old.view), json(&new.view)));
    }
    if old.expect != new.expect {
        out.push(format!("expect: {} → {}", json(&old.expect), json(&new.expect)));
    }
    if old.input != new.input {
        out.push(format!("input: {} → {}", json(&old.input), json(&new.input)));
    }
    if old.args != new.args {
        let given = |args: &std::collections::BTreeMap<String, String>| {
            if args.is_empty() {
                "none".to_string()
            } else {
                args.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        out.push(format!("values given: {} → {}", given(&old.args), given(&new.args)));
    }
    if old.collapsed != new.collapsed {
        let folded = |c: &notebooks::Collapsed| match (c.source, c.output) {
            (false, false) => "nothing",
            (true, false) => "source",
            (false, true) => "result",
            (true, true) => "source and result",
        };
        out.push(format!(
            "folded: {} → {}",
            folded(&old.collapsed),
            folded(&new.collapsed)
        ));
    }
    if old.output != new.output {
        out.push(
            match (&old.output, &new.output) {
                (None, Some(_)) => "kept result: added",
                (Some(_), None) => "kept result: removed",
                _ => "kept result: changed",
            }
            .into(),
        );
    }
    out
}

/// The places in `values` of a longest run of increasing values: the values themselves.
fn longest_increasing(values: &[usize]) -> Vec<usize> {
    // patience: tails[k] is the place of the smallest last value of a run of k + 1
    let mut tails: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = vec![None; values.len()];
    for (i, &v) in values.iter().enumerate() {
        let k = tails.partition_point(|&t| values[t] < v);
        before[i] = k.checked_sub(1).map(|k| tails[k]);
        if k == tails.len() {
            tails.push(i);
        } else {
            tails[k] = i;
        }
    }
    let mut out = Vec::new();
    let mut at = tails.last().copied();
    while let Some(i) = at {
        out.push(values[i]);
        at = before[i];
    }
    out.reverse();
    out
}

/// One line of a line diff.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Edit {
    Same(usize, usize),
    Removed(usize),
    Added(usize),
}

/// The edits from `old` to `new`: a longest common run of lines kept, the rest removed and added.
fn edits(old: &[&str], new: &[&str]) -> Vec<Edit> {
    // lines the same at the ends need no table
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    let mut out: Vec<Edit> = (0..head).map(|i| Edit::Same(i, i)).collect();
    if a.len().saturating_mul(b.len()) > MAX_PAIRS {
        out.extend((0..a.len()).map(|i| Edit::Removed(head + i)));
        out.extend((0..b.len()).map(|j| Edit::Added(head + j)));
    } else {
        // longest[i][j]: the longest common run of a[i..] and b[j..]
        let width = b.len() + 1;
        let mut longest = vec![0u32; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                longest[i * width + j] = if a[i] == b[j] {
                    longest[(i + 1) * width + j + 1] + 1
                } else {
                    longest[(i + 1) * width + j].max(longest[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if i < a.len() && j < b.len() && a[i] == b[j] {
                out.push(Edit::Same(head + i, head + j));
                i += 1;
                j += 1;
            } else if j < b.len() && (i == a.len() || longest[i * width + j + 1] >= longest[(i + 1) * width + j]) {
                out.push(Edit::Added(head + j));
                j += 1;
            } else {
                out.push(Edit::Removed(head + i));
                i += 1;
            }
        }
    }
    out.extend((0..tail).map(|k| Edit::Same(old.len() - tail + k, new.len() - tail + k)));
    // within a change, the removed lines before the added ones
    let mut k = 0;
    while k < out.len() {
        if matches!(out[k], Edit::Same(..)) {
            k += 1;
            continue;
        }
        let end = out[k..]
            .iter()
            .position(|e| matches!(e, Edit::Same(..)))
            .map_or(out.len(), |p| k + p);
        out[k..end].sort_by_key(|e| match e {
            Edit::Removed(i) => (0, *i),
            Edit::Added(j) => (1, *j),
            Edit::Same(..) => (2, 0),
        });
        k = end;
    }
    out
}

/// The source's line diff in hunks, as `diff -u` shows them, indented under the cell.
fn source_diff(out: &mut Out, old: &[&str], new: &[&str]) {
    let edits = edits(old, new);
    let changed: Vec<usize> = (0..edits.len())
        .filter(|&k| !matches!(edits[k], Edit::Same(..)))
        .collect();
    let mut k = 0;
    while k < changed.len() {
        // a hunk: changes less than twice the context apart, with the context around them
        let start = changed[k].saturating_sub(CONTEXT);
        let mut last = changed[k];
        while k + 1 < changed.len() && changed[k + 1] <= last + 2 * CONTEXT + 1 {
            k += 1;
            last = changed[k];
        }
        let end = (last + CONTEXT + 1).min(edits.len());
        let hunk = &edits[start..end];
        let (mut old_from, mut new_from) = (None, None);
        let (mut old_count, mut new_count) = (0, 0);
        for e in hunk {
            match *e {
                Edit::Same(i, j) => {
                    old_from.get_or_insert(i);
                    new_from.get_or_insert(j);
                    old_count += 1;
                    new_count += 1;
                }
                Edit::Removed(i) => {
                    old_from.get_or_insert(i);
                    old_count += 1;
                }
                Edit::Added(j) => {
                    new_from.get_or_insert(j);
                    new_count += 1;
                }
            }
        }
        let from = |first: Option<usize>, count: usize| match first {
            Some(f) => format!("{},{count}", f + 1),
            None => "0,0".into(),
        };
        out.line(
            Paint::Hunk,
            &format!("  @@ -{} +{} @@", from(old_from, old_count), from(new_from, new_count)),
        );
        for e in hunk {
            match *e {
                Edit::Same(i, _) => out.line(Paint::Plain, &format!("   {}", old[i])),
                Edit::Removed(i) => out.line(Paint::Removed, &format!("  -{}", old[i])),
                Edit::Added(j) => out.line(Paint::Added, &format!("  +{}", new[j])),
            }
        }
        k += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(id: &str, source: &str) -> Cell {
        serde_json::from_value(serde_json::json!({ "id": id, "kind": "sql", "source": source })).unwrap()
    }

    fn notebook(cells: Vec<Cell>) -> Notebook {
        Notebook {
            format: notebooks::FORMAT.into(),
            database: None,
            results: false,
            schedule: None,
            connections: Vec::new(),
            cells,
        }
    }

    fn names() -> (String, String) {
        ("a.pnb".into(), "b.pnb".into())
    }

    #[test]
    fn the_same_notebooks_have_no_diff() {
        let n = notebook(vec![cell("a", "SELECT 1"), cell("b", "SELECT 2")]);
        assert_eq!(diff(&n, &n.clone(), &names(), false), "");
    }

    #[test]
    fn a_changed_source_is_a_line_diff_of_that_cell() {
        let old = notebook(vec![
            cell("a", "SELECT region,\n  sum(amount)\nFROM sales\nGROUP BY 1\nORDER BY 1"),
            cell("b", "SELECT 2"),
        ]);
        let new = notebook(vec![
            cell(
                "a",
                "SELECT region,\n  sum(amount) AS total\nFROM sales\nGROUP BY 1\nORDER BY 1",
            ),
            cell("b", "SELECT 2"),
        ]);
        assert_eq!(
            diff(&old, &new, &names(), false),
            "--- a.pnb\n+++ b.pnb\ncell 1 (sql \"SELECT region,\"): changed\n  @@ -1,4 +1,4 @@\n   SELECT region,\n  -  \
             sum(amount)\n  +  sum(amount) AS total\n   FROM sales\n   GROUP BY 1\n"
        );
    }

    #[test]
    fn cells_added_removed_and_moved_are_named() {
        let old = notebook(vec![
            cell("a", "SELECT 1"),
            cell("b", "SELECT 2"),
            cell("c", "SELECT 3"),
            cell("e", "SELECT 5"),
        ]);
        let mut moved = cell("a", "SELECT 1");
        moved.name = Some("first".into());
        let new = notebook(vec![
            cell("c", "SELECT 3"),
            cell("e", "SELECT 5"),
            cell("d", "SELECT 4"),
            moved,
        ]);
        let text = diff(&old, &new, &names(), false);
        assert!(
            text.contains("cell 2 (sql \"SELECT 2\"): removed\n  -SELECT 2\n"),
            "{text}"
        );
        assert!(
            text.contains("cell 3 (sql \"SELECT 4\"): added\n  +SELECT 4\n"),
            "{text}"
        );
        assert!(
            text.contains("cell 1 → 4 (sql first): moved, changed\n  name: none → \"first\"\n"),
            "{text}"
        );
        // c and e kept their order: they did not move
        assert!(!text.contains("SELECT 3\"") && !text.contains("SELECT 5\""), "{text}");
    }

    #[test]
    fn line_edits_keep_the_longest_common_run() {
        let e = edits(&["a", "b", "c", "d"], &["a", "x", "c", "d", "e"]);
        assert_eq!(
            e,
            vec![
                Edit::Same(0, 0),
                Edit::Removed(1),
                Edit::Added(1),
                Edit::Same(2, 2),
                Edit::Same(3, 3),
                Edit::Added(4)
            ]
        );
        assert_eq!(longest_increasing(&[2, 0, 1, 3]), vec![0, 1, 3]);
    }
}
