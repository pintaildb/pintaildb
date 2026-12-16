//! A run cell: runs another notebook of the folder, its SQL cells in order, on the same connection, so what it makes
//! (a named cell's view, a table) is there for the cells after it.
//!
//! The notebook runs with its own inputs: the values saved in it, or those the run cell gives by name. A value written
//! `$name`, for an input of the notebook doing the running, is that input's value. A run cell in the notebook run
//! runs its notebook in turn, at most [`MAX_DEPTH`] deep; a notebook that comes round to itself again is refused.
//! The first cell that fails stops the run, and the answer says which cell of which notebook it was.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::kernel::Failure;
use crate::notebooks::{Cell, CellKind, Notebook, Refusal};
use crate::params::{Kind, Param};
use crate::{App, CellFailure, CellRun, named, params, run_cell};

/// The most notebooks deep a run goes (a run cell in a notebook a run cell runs, and so on).
pub const MAX_DEPTH: usize = 8;

/// A cell a run ran.
#[derive(Serialize, Debug)]
pub struct Step {
    /// the notebook the cell is in
    pub path: String,
    /// the cell's place in it, from 1
    pub cell: usize,
    /// how many notebooks deep: 0 for the notebook the run cell names
    pub depth: usize,
    /// `query`, `statement`, or `notebook` (a run cell, whose cells follow)
    pub kind: &'static str,
    /// the view the cell made, by its name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    /// how long the cell took
    pub ms: u64,
}

/// Why a run stopped.
#[derive(Serialize, Debug)]
pub struct Stopped {
    /// the notebook, and its cell from 1 (none when the notebook itself couldn't run: not found, a loop, ...)
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<usize>,
    pub message: String,
    /// the engine error's kind, when it is one (`INTERRUPT` when the run was stopped)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// where in the cell, from 1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
}

/// What a run did: the cells it ran, in order, and why it stopped, if it stopped before the end.
#[derive(Serialize, Debug, Default)]
pub struct Outcome {
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Stopped>,
}

/// Runs notebook `path` (call it off the async threads). `args` are the values the run cell gives its inputs;
/// `outer` the inputs of the notebook running it, which an arg `$name` reads; `from` that notebook's path, which
/// the run may not come back to; `run` the page's name for the run, which stops it.
pub fn run(
    app: &App,
    path: &str,
    args: &BTreeMap<String, String>,
    outer: &[Param],
    from: Option<&str>,
    run: Option<&str>,
) -> Outcome {
    let mut outcome = Outcome::default();
    let mut stack: Vec<String> = from.map(str::to_string).into_iter().collect();
    let _ = run_one(app, path, args, outer, 0, &mut stack, run, &mut outcome);
    outcome
}

/// Runs one notebook of a run, `depth` notebooks deep, `stack` the notebooks running it; `Err` when it stopped (the
/// reason is in `outcome`).
#[allow(clippy::too_many_arguments)]
fn run_one(
    app: &App,
    path: &str,
    args: &BTreeMap<String, String>,
    outer: &[Param],
    depth: usize,
    stack: &mut Vec<String>,
    run: Option<&str>,
    outcome: &mut Outcome,
) -> Result<(), ()> {
    let refuse = |outcome: &mut Outcome, message: String| {
        outcome.error = Some(Stopped {
            path: path.to_string(),
            cell: None,
            message,
            kind: None,
            line: None,
            column: None,
        });
        Err(())
    };
    if stack.iter().any(|p| p == path) {
        let mut ring: Vec<&str> = stack.iter().map(String::as_str).collect();
        ring.push(path);
        return refuse(
            outcome,
            format!("notebooks run each other in a loop: {}", ring.join(" → ")),
        );
    }
    if depth >= MAX_DEPTH {
        return refuse(outcome, format!("notebooks run each other more than {MAX_DEPTH} deep"));
    }
    let notebook = match app.folder.read(path) {
        Ok((notebook, _)) => notebook,
        Err(Refusal::Missing) => return refuse(outcome, format!("there is no notebook {path}")),
        Err(Refusal::BadPath(why) | Refusal::Invalid(why)) => return refuse(outcome, why),
        Err(Refusal::Io(e)) => return refuse(outcome, format!("cannot read {path}: {e}")),
        Err(other) => return refuse(outcome, format!("cannot read {path}: {other:?}")),
    };
    let inputs = match inputs_given(&notebook, args, outer) {
        Ok(inputs) => inputs,
        Err(why) => return refuse(outcome, why),
    };
    let setup = match params::setup(&inputs) {
        Ok(setup) => setup,
        Err(why) => return refuse(outcome, why),
    };
    stack.push(path.to_string());
    let done = run_cells(app, path, &notebook.cells, &inputs, &setup, depth, stack, run, outcome);
    stack.pop();
    done
}

#[allow(clippy::too_many_arguments)]
fn run_cells(
    app: &App,
    path: &str,
    cells: &[Cell],
    inputs: &[Param],
    setup: &str,
    depth: usize,
    stack: &mut Vec<String>,
    run: Option<&str>,
    outcome: &mut Outcome,
) -> Result<(), ()> {
    for (index, cell) in cells.iter().enumerate() {
        match cell.kind {
            CellKind::Sql if !cell.source.trim().is_empty() => {
                let view = cell.name.as_deref().filter(|n| named::check_name(n).is_ok());
                let ran = run_cell(
                    app,
                    &CellRun {
                        sql: &cell.source,
                        view,
                        forget: None,
                        params: inputs,
                        setup,
                        rows: 0,
                        run,
                    },
                );
                match ran {
                    Ok(ran) => {
                        // the rows aren't shown: the result is closed, which ends a query still running
                        if !ran.page.done {
                            app.kernel.close(ran.page.id);
                        }
                        outcome.steps.push(Step {
                            path: path.to_string(),
                            cell: index + 1,
                            depth,
                            kind: if ran.query { "query" } else { "statement" },
                            view: ran.viewed.then(|| view.unwrap_or_default().to_string()),
                            ms: u64::try_from(ran.page.elapsed.as_millis()).unwrap_or(u64::MAX),
                        });
                    }
                    Err(failure) => {
                        outcome.error = Some(stopped_at(path, index + 1, failure));
                        return Err(());
                    }
                }
            }
            CellKind::Run if !cell.source.trim().is_empty() => {
                let started = std::time::Instant::now();
                let at = outcome.steps.len();
                outcome.steps.push(Step {
                    path: path.to_string(),
                    cell: index + 1,
                    depth,
                    kind: "notebook",
                    view: None,
                    ms: 0,
                });
                let done = run_one(
                    app,
                    cell.source.trim(),
                    &cell.args,
                    inputs,
                    depth + 1,
                    stack,
                    run,
                    outcome,
                );
                outcome.steps[at].ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                if done.is_err() {
                    // the cell that failed is in the notebook it runs; this cell is where it was run from
                    if let Some(error) = &mut outcome.error
                        && error.cell.is_none()
                        && error.path == cell.source.trim()
                    {
                        error.path = path.to_string();
                        error.cell = Some(index + 1);
                    }
                    return Err(());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The engine error, or other failure, of cell `cell` of notebook `path`.
pub(crate) fn stopped_at(path: &str, cell: usize, failure: CellFailure) -> Stopped {
    let (message, kind) = match &failure.failure {
        Failure::Sql(e) => {
            let message = match &failure.located {
                Some(l) => l.message.clone(),
                None => e
                    .message
                    .rfind("\n\nLINE ")
                    .map_or(e.message.clone(), |at| e.message[..at].to_string()),
            };
            (message, Some(e.kind.name().to_string()))
        }
        Failure::Gone => ("the result was closed".to_string(), None),
        Failure::Cut(rows) => (crate::cut_message(*rows), None),
        Failure::Stopped => ("the kernel thread stopped".to_string(), None),
    };
    Stopped {
        path: path.to_string(),
        cell: Some(cell),
        message,
        kind,
        line: failure.located.as_ref().map(|l| l.line),
        column: failure.located.as_ref().map(|l| l.column),
    }
}

/// The inputs of `notebook` as its run sets them: each input cell with a name (the first of a name), with the value
/// saved in it, or the one `args` gives; an arg `$name` takes the value of input `name` of `outer`. An arg for no
/// input of the notebook is refused.
pub fn inputs_given(
    notebook: &Notebook,
    args: &BTreeMap<String, String>,
    outer: &[Param],
) -> Result<Vec<Param>, String> {
    let mut inputs: Vec<Param> = Vec::new();
    for cell in &notebook.cells {
        let Some(name) = cell.name.as_deref() else { continue };
        if cell.kind != CellKind::Input || named::check_name(name).is_err() || inputs.iter().any(|p| p.name == name) {
            continue;
        }
        inputs.push(saved_input(cell, name));
    }
    for (name, value) in args {
        let Some(input) = inputs.iter_mut().find(|p| &p.name == name) else {
            return Err(format!("it has no input ${name}"));
        };
        let given = value.trim();
        input.value = match given.strip_prefix('$').map(|n| outer.iter().find(|p| p.name == n)) {
            Some(Some(from)) => from.value.clone(),
            Some(None) => return Err(format!("${name} is given as {given}, which is no input here")),
            None if value.is_empty() && input.kind != Kind::Text => None,
            None => Some(value.clone()),
        };
        let cell = notebook
            .cells
            .iter()
            .find(|c| c.kind == CellKind::Input && c.name.as_deref() == Some(name));
        if let (Some(cell), Some(value)) = (cell, input.value.as_deref()) {
            outside_range(cell, name, value)?;
        }
    }
    Ok(inputs)
}

/// Refuses `value` for the number input `cell` (`$name`) when it lies outside the range the cell gives it
/// (`"min"`, `"max"`), as the page does.
fn outside_range(cell: &Cell, name: &str, value: &str) -> Result<(), String> {
    let spec = cell.input.as_ref();
    if spec.and_then(|s| s.get("type")).and_then(|v| v.as_str()) != Some("number") {
        return Ok(());
    }
    let bound = |key: &str| spec.and_then(|s| s.get(key)).and_then(|v| v.as_f64());
    let Ok(number) = value.trim().parse::<f64>() else {
        return Ok(());
    };
    let (min, max) = (bound("min"), bound("max"));
    let range = match (min, max) {
        (Some(min), Some(max)) => format!("between {min} and {max}"),
        (Some(min), None) => format!("at least {min}"),
        (None, Some(max)) => format!("at most {max}"),
        (None, None) => return Ok(()),
    };
    if min.is_some_and(|min| number < min) || max.is_some_and(|max| number > max) {
        return Err(format!("${name} is given as {}, but it is {range}", value.trim()));
    }
    Ok(())
}

/// An input cell's value as saved, as the page sends it: a choice of numbers or dates is of that kind; an empty
/// value of a kind other than text (or of a choice) is NULL.
fn saved_input(cell: &Cell, name: &str) -> Param {
    let spec = cell.input.as_ref();
    let field = |key: &str| spec.and_then(|s| s.get(key)).and_then(|v| v.as_str());
    let choice = field("type") == Some("choice");
    let kind = match if choice { field("of") } else { field("type") } {
        Some("number") => Kind::Number,
        Some("date") => Kind::Date,
        Some("boolean") if !choice => Kind::Boolean,
        _ => Kind::Text,
    };
    let empty = cell.source.is_empty() && (kind != Kind::Text || choice);
    let value = match kind {
        _ if empty => None,
        Kind::Boolean => Some((cell.source == "true").to_string()),
        _ => Some(cell.source.clone()),
    };
    Param {
        name: name.to_string(),
        kind,
        value,
    }
}
