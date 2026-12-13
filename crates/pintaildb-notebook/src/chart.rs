//! Charts drawn on the server, as SVG, for a report made with no browser (`--run --report`).
//!
//! The page draws a result's chart with FacetViz, which needs a browser to lay its text out. A report made here draws
//! the same chart itself: the spec the cell saved (or the one the page would suggest, `web/src/chart.ts`), worked out
//! of every row by the engine ([`crate::explore::chart_sql`]), plotted by the page's rules (categories, sampled
//! points, at most so many series) and drawn as one SVG in the page's light colours. It looks close to the page's
//! chart, not the same to the pixel: text widths are estimated.

use pintaildb::arrow::array::{Array, RecordBatch};
use pintaildb::arrow::datatypes::SchemaRef;
use pintaildb::arrow::util::display::ArrayFormatter;
use std::collections::HashMap;
use std::fmt::Write as _;

use crate::explore::{CHART_LINES, ChartBy};
use crate::headless::{format_options, is_numeric};

/// A series shows at most this many points, evenly sampled.
pub const MAX_POINTS: usize = 5000;
/// A category axis shows at most this many values.
pub const MAX_CATEGORIES: usize = 200;
/// The most Y columns a chart draws.
pub const MAX_SERIES: usize = 6;

/// The series colours, the page's (`PALETTE` in `web/src/chart.ts`).
const PALETTE: [&str; 12] = [
    "#2f6fed", "#e0683c", "#1a8f82", "#c2448f", "#8a62d0", "#c49a1c", "#1f9d6c", "#d24a4a", "#6f8f2a", "#9b6a43",
    "#5f7da8", "#8c8c8c",
];
// the page's light colours (`INK.light` in `web/src/chartOptions.ts`)
const BG: &str = "#ffffff";
const INK: &str = "#1c2024";
const MUTE: &str = "#5f6670";
const AXIS: &str = "#cdd2d9";
const GRID: &str = "#eceef1";
const FONT: &str = "Inter, system-ui, -apple-system, 'Segoe UI', sans-serif";

/// How a column is laid across.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Numeric,
    Time,
    Text,
}

/// A column of the result, as the chart sees it.
#[derive(Clone, Debug)]
pub struct ChartColumn {
    pub name: String,
    /// the PintailDB type
    pub ty: String,
    pub numeric: bool,
}

impl ChartColumn {
    pub fn axis(&self) -> Axis {
        if self.numeric {
            Axis::Numeric
        } else if self.ty.starts_with("DATE") || self.ty.starts_with("TIMESTAMP") {
            Axis::Time
        } else {
            Axis::Text
        }
    }
}

/// The columns of a result.
pub fn columns_of(schema: &SchemaRef) -> Vec<ChartColumn> {
    schema
        .fields()
        .iter()
        .map(|f| ChartColumn {
            name: f.name().clone(),
            ty: f
                .metadata()
                .get("pintaildb.type")
                .cloned()
                .unwrap_or_else(|| f.data_type().to_string()),
            numeric: is_numeric(f.data_type()),
        })
        .collect()
}

/// A chart of a result, as the page saves it in a cell's view (`ChartSpec` in `web/src/chart.ts`): the columns by
/// their place in the result.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub x: usize,
    pub y: Vec<usize>,
    /// `none`, `sum`, `avg`, `count`, `min` or `max`
    pub aggregate: String,
    /// `auto`, `column`, `bar`, `line`, `area`, `scatter` or `pie`
    pub kind: String,
    pub by: Option<usize>,
    /// `none`, `normal` or `percent`
    pub stack: String,
}

/// The chart the cell shows: the one it saved, if made for these columns, else the one the page suggests. `first`
/// are the result's first rows, to see whether x repeats.
pub fn spec_of(saved: Option<&serde_json::Value>, columns: &[ChartColumn], first: &[RecordBatch]) -> Option<Spec> {
    let signature = columns
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join("\u{0}");
    if let Some(saved) = saved
        && saved.get("of").and_then(|v| v.as_str()) == Some(signature.as_str())
        && let Some(spec) = parse(saved, columns.len())
    {
        return Some(spec);
    }
    suggest(columns, first)
}

fn parse(saved: &serde_json::Value, count: usize) -> Option<Spec> {
    let index = |v: &serde_json::Value| v.as_u64().map(|n| n as usize).filter(|&n| n < count);
    let text = |key: &str, default: &str| saved.get(key).and_then(|v| v.as_str()).unwrap_or(default).to_string();
    Some(Spec {
        x: index(saved.get("x")?)?,
        y: saved.get("y")?.as_array()?.iter().filter_map(index).collect(),
        aggregate: text("aggregate", "none"),
        kind: text("kind", "auto"),
        by: saved.get("by").and_then(index),
        stack: text("stack", "none"),
    })
}

/// Whether a column looks like a key (`id`, `order_id`, `idCustomer`): a sum of it means nothing. The page's rule.
fn is_key(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == "id"
        || lower.ends_with("_id")
        || lower.starts_with("id_")
        || lower.ends_with("id")
        || (name.starts_with("id") && name[2..].starts_with(|c: char| c.is_ascii_uppercase()))
}

/// The page's first chart of a result: a date or text column across, the first number up (not a key column, when
/// there is another), summed when x repeats.
fn suggest(columns: &[ChartColumn], first: &[RecordBatch]) -> Option<Spec> {
    let x = columns
        .iter()
        .position(|c| c.axis() == Axis::Time)
        .or_else(|| columns.iter().position(|c| c.axis() == Axis::Text))
        .or(if columns.is_empty() { None } else { Some(0) })?;
    let numbers: Vec<usize> = (0..columns.len()).filter(|&i| columns[i].numeric && i != x).collect();
    let y: Vec<usize> = numbers
        .iter()
        .copied()
        .find(|&i| !is_key(&columns[i].name))
        .or(numbers.first().copied())
        .into_iter()
        .collect();
    let many = first.first().is_some_and(|batch| {
        let texts = texts(batch, x);
        let mut seen = std::collections::HashSet::new();
        texts.into_iter().take(2000).any(|v| !seen.insert(v))
    });
    let aggregate = if y.is_empty() {
        "count"
    } else if many {
        "sum"
    } else {
        "none"
    };
    Some(Spec {
        x,
        y,
        aggregate: aggregate.to_string(),
        kind: "auto".to_string(),
        by: None,
        stack: "none".to_string(),
    })
}

/// What to ask the engine for `spec`: its Y columns those that are numbers, one when split or a pie; a pie unsplit.
pub fn chart_by(spec: &Spec, columns: &[ChartColumn]) -> ChartBy {
    let pie = spec.kind == "pie";
    let by = if pie { None } else { spec.by.filter(|&b| b != spec.x) };
    let most = if pie || by.is_some() { 1 } else { MAX_SERIES };
    ChartBy {
        x: spec.x,
        y: spec
            .y
            .iter()
            .copied()
            .filter(|&i| columns.get(i).is_some_and(|c| c.numeric) && i != spec.x)
            .take(most)
            .collect(),
        by,
        aggregate: spec.aggregate.clone(),
    }
}

/// The text of every value of column `index` of `batch` (NULL as `None`).
fn texts(batch: &RecordBatch, index: usize) -> Vec<Option<String>> {
    let options = format_options();
    let column = batch.column(index);
    let formatter = ArrayFormatter::try_new(column.as_ref(), &options).ok();
    (0..batch.num_rows())
        .map(|row| {
            if column.is_null(row) {
                return None;
            }
            Some(match &formatter {
                Some(f) => f.value(row).try_to_string().unwrap_or_default(),
                None => String::new(),
            })
        })
        .collect()
}

/// Milliseconds since 1970 of a date or timestamp as the engine writes it (UTC; a time zone is left out).
pub fn time_of(text: &str) -> Option<f64> {
    let (negative, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let mut parts = rest.splitn(2, [' ', 'T']);
    let date = parts.next()?;
    let mut ymd = date.split('-');
    let year: i64 = ymd.next()?.parse().ok()?;
    let month: u32 = ymd.next()?.parse().ok()?;
    let day: u32 = ymd.next()?.get(..2)?.parse().ok()?;
    let year = if negative { -year } else { year };
    let mut ms = days_from_civil(year, month, day) as f64 * 86_400_000.0;
    if let Some(time) = parts.next() {
        let digits: String = time
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == ':' || *c == '.')
            .collect();
        let mut hms = digits.split(':');
        let h: f64 = hms.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let m: f64 = hms.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let s: f64 = hms.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        ms += ((h * 60.0 + m) * 60.0 + s) * 1000.0;
    }
    ms.is_finite().then_some(ms.floor())
}

/// Days since 1970-01-01 of a date of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day since 1970-01-01: year, month, day.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// A time as the page labels a category of dates: the date alone at midnight, else with the time.
fn time_label(ms: f64) -> String {
    let ms = ms as i64;
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let date = format!("{y:04}-{m:02}-{d:02}");
    if rest == 0 {
        return date;
    }
    let (h, min, s, f) = (rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000);
    if f == 0 {
        format!("{date} {h:02}:{min:02}:{s:02}")
    } else {
        format!("{date} {h:02}:{min:02}:{s:02}.{f:03}Z")
    }
}

/// A number as JavaScript writes it (`String(n)`), near enough: no `.0` on whole numbers.
fn number_label(n: f64) -> String {
    if n == n.trunc() && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// `n` with its thousands grouped by commas.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A value across: a number (a time in milliseconds) or text.
#[derive(Clone, Debug, PartialEq)]
enum Across {
    Number(f64),
    Text(String),
}

impl Across {
    fn key(&self) -> String {
        match self {
            Across::Number(n) => format!("{n}"),
            Across::Text(t) => t.clone(),
        }
    }
}

/// A series' points before they are laid out: each x and its value (`None`: none).
type Points = Vec<(Across, Option<f64>)>;

/// One series: a value a category, or points in x order (`None`: a gap).
#[derive(Clone, Debug)]
pub struct Series {
    pub name: String,
    pub values: Vec<Option<f64>>,
    pub points: Vec<Option<(f64, f64)>>,
}

/// A chart ready to draw.
#[derive(Clone, Debug)]
pub struct Plotted {
    /// `column`, `bar`, `line`, `area`, `scatter` or `pie`
    pub kind: String,
    /// the categories across, when the chart stands on them
    pub categories: Option<Vec<String>>,
    /// whether points' x are times
    pub time: bool,
    pub series: Vec<Series>,
    /// what was left out
    pub notes: Vec<String>,
    /// the rows of the result charted
    pub rows: u64,
    /// the axis titles
    pub x_title: String,
    pub y_title: String,
    /// `none`, `normal` or `percent`, when the series can stack
    pub stack: String,
}

/// The chart of `spec` from the rows the engine worked out for it ([`crate::explore::chart_sql`] of [`chart_by`]):
/// x, the split column, a column a Y, then the counts of what was charted. `columns` are the result's.
pub fn plot(rows: &[RecordBatch], spec: &Spec, columns: &[ChartColumn]) -> Result<Plotted, String> {
    let asked = chart_by(spec, columns);
    let Some(x_column) = columns.get(spec.x) else {
        return Err("There is no such column.".into());
    };
    if asked.y.is_empty() && asked.aggregate != "count" {
        return Err("Pick a number column to plot, or count the rows.".into());
    }
    let axis = x_column.axis();
    let kind = if spec.kind != "auto" {
        spec.kind.clone()
    } else {
        match axis {
            Axis::Time => "line",
            Axis::Numeric if spec.aggregate == "none" => "scatter",
            Axis::Numeric => "line",
            Axis::Text => "column",
        }
        .to_string()
    };
    let measure = |y: usize| {
        if spec.aggregate == "none" {
            columns[y].name.clone()
        } else {
            format!("{}({})", spec.aggregate, columns[y].name)
        }
    };
    let names: Vec<String> = if asked.aggregate == "count" {
        vec!["count".into()]
    } else {
        asked.y.iter().map(|&y| measure(y)).collect()
    };
    let mut notes = Vec::new();
    if kind == "pie" && (spec.y.len() > 1 || spec.by.is_some()) {
        notes.push("a pie shows one Y column, not split".to_string());
    }

    // the columns of the engine's rows by name; the same in every batch
    let Some(first) = rows.first() else {
        return Err("There are no rows to chart.".into());
    };
    let schema = first.schema();
    let place = |name: &str| schema.index_of(name).ok();
    let xi = place("x").ok_or("the chart's rows have no x")?;
    let bi = place("by");
    let ys: Vec<usize> = (0..names.len()).filter_map(|k| place(&format!("y{k}"))).collect();
    let count = |name: &str| -> u64 {
        place(name)
            .and_then(|i| texts(first, i).into_iter().next().flatten())
            .and_then(|t| t.parse().ok())
            .unwrap_or(0)
    };
    let (charted, groups, lines) = (count("pintail_rows"), count("pintail_groups"), count("pintail_lines"));

    // every row: its x, its split value and its Ys
    let mut xs: Vec<Option<Across>> = Vec::new();
    let mut splits: Vec<String> = Vec::new();
    let mut values: Vec<Vec<Option<f64>>> = vec![Vec::new(); ys.len()];
    for batch in rows {
        for text in texts(batch, xi) {
            xs.push(text.and_then(|t| match axis {
                Axis::Numeric => t.parse().ok().map(Across::Number),
                Axis::Time => time_of(&t).map(Across::Number),
                Axis::Text => Some(Across::Text(t)),
            }));
        }
        if let Some(bi) = bi {
            splits.extend(texts(batch, bi).into_iter().map(|t| t.unwrap_or_else(|| "NULL".into())));
        }
        for (k, &yi) in ys.iter().enumerate() {
            values[k].extend(texts(batch, yi).into_iter().map(|t| t.and_then(|t| t.parse().ok())));
        }
    }

    // the rows of each line: all of them, or those of each value of the split column, in the order they come
    let mut lines_of: Vec<(String, Vec<usize>)> = Vec::new();
    if bi.is_some() {
        let mut at: HashMap<String, usize> = HashMap::new();
        for (r, v) in splits.iter().enumerate() {
            let line = *at.entry(v.clone()).or_insert_with(|| {
                lines_of.push((v.clone(), Vec::new()));
                lines_of.len() - 1
            });
            lines_of[line].1.push(r);
        }
    } else {
        lines_of.push((String::new(), (0..xs.len()).collect()));
    }
    let mut outs: Vec<(String, Points)> = Vec::new();
    for (line, members) in &lines_of {
        for (k, name) in names.iter().enumerate() {
            let name = if bi.is_some() { line.clone() } else { name.clone() };
            let points = members
                .iter()
                .filter_map(|&r| xs[r].clone().map(|x| (x, values.get(k).and_then(|v| v[r]))))
                .collect();
            outs.push((name, points));
        }
    }

    // what the engine left out
    if spec.aggregate == "none" && groups > xs.len() as u64 {
        notes.insert(
            0,
            format!("a sample of {} of {} rows", grouped(xs.len() as u64), grouped(groups)),
        );
    }
    if spec.aggregate != "none" && groups > xs.len() as u64 {
        notes.insert(
            0,
            format!(
                "the first {} of {} values of {}",
                grouped(xs.len() as u64),
                grouped(groups),
                x_column.name
            ),
        );
    }
    if let Some(by) = asked.by
        && lines > CHART_LINES as u64
    {
        notes.push(format!(
            "the first {CHART_LINES} of {} values of {}",
            grouped(lines),
            columns[by].name
        ));
    }

    let y_title = if names.len() == 1 || asked.by.is_some() {
        names.first().cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let stackable = matches!(kind.as_str(), "column" | "bar" | "area") && outs.len() > 1;
    let stack = if stackable {
        spec.stack.clone()
    } else {
        "none".to_string()
    };
    let rows_charted = if spec.aggregate == "none" { groups } else { charted };

    // bars stand on categories: numbers and dates across become categories, in their order
    if axis == Axis::Text || matches!(kind.as_str(), "pie" | "column" | "bar") {
        let mut keys: Vec<Across> = Vec::new();
        let mut known = std::collections::HashSet::new();
        for (_, points) in &outs {
            for (x, _) in points {
                if known.insert(x.key()) {
                    keys.push(x.clone());
                }
            }
        }
        if axis != Axis::Text {
            keys.sort_by(|a, b| match (a, b) {
                (Across::Number(a), Across::Number(b)) => a.total_cmp(b),
                _ => a.key().cmp(&b.key()),
            });
        }
        if keys.len() > MAX_CATEGORIES {
            notes.push(format!(
                "the first {MAX_CATEGORIES} of {} values of {}",
                grouped(keys.len() as u64),
                x_column.name
            ));
            keys.truncate(MAX_CATEGORIES);
        }
        let categories = keys
            .iter()
            .map(|k| match (k, axis) {
                (Across::Number(n), Axis::Time) => time_label(*n),
                (Across::Number(n), _) => number_label(*n),
                (Across::Text(t), _) => t.clone(),
            })
            .collect();
        let series = outs
            .into_iter()
            .map(|(name, points)| {
                let at: HashMap<String, Option<f64>> = points.into_iter().map(|(x, y)| (x.key(), y)).collect();
                Series {
                    name,
                    values: keys.iter().map(|k| at.get(&k.key()).copied().flatten()).collect(),
                    points: Vec::new(),
                }
            })
            .collect();
        return Ok(Plotted {
            kind,
            categories: Some(categories),
            time: false,
            series,
            notes,
            rows: rows_charted,
            x_title: x_column.name.clone(),
            y_title,
            stack,
        });
    }

    // numbers and times across: points in x order, sampled
    let mut sampled = false;
    let series = outs
        .into_iter()
        .map(|(name, points)| {
            let mut points: Vec<(f64, Option<f64>)> = points
                .into_iter()
                .filter_map(|(x, y)| match x {
                    Across::Number(x) => Some((x, y)),
                    Across::Text(_) => None,
                })
                .collect();
            if kind != "scatter" {
                points.sort_by(|a, b| a.0.total_cmp(&b.0));
            }
            if points.len() > MAX_POINTS {
                sampled = true;
                let step = points.len() as f64 / MAX_POINTS as f64;
                let last = points[points.len() - 1];
                points = (0..MAX_POINTS - 1)
                    .map(|i| points[(i as f64 * step) as usize])
                    .chain(std::iter::once(last))
                    .collect();
            }
            Series {
                name,
                values: Vec::new(),
                points: points.into_iter().map(|(x, y)| y.map(|y| (x, y))).collect(),
            }
        })
        .collect();
    if sampled {
        notes.push(format!(
            "at most {} points a series, evenly sampled",
            grouped(MAX_POINTS as u64)
        ));
    }
    Ok(Plotted {
        kind,
        categories: None,
        time: axis == Axis::Time,
        series,
        notes,
        rows: rows_charted,
        x_title: x_column.name.clone(),
        y_title,
        stack: "none".to_string(),
    })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// About how wide `text` is at `size` pixels: the page's font is not here to measure.
fn width_of(text: &str, size: f64) -> f64 {
    text.chars().count() as f64 * size * 0.58
}

/// `text` cut to about `width` pixels, with an ellipsis.
fn fit(text: &str, width: f64, size: f64) -> String {
    if width_of(text, size) <= width {
        return text.to_string();
    }
    let keep = ((width / (size * 0.58)) as usize).saturating_sub(1).max(1);
    let cut: String = text.chars().take(keep).collect();
    format!("{cut}…")
}

/// A number short, as the page's axis labels it (`1.2K`, `3M`, `0.25`).
fn compact(v: f64) -> String {
    let a = v.abs();
    let (scaled, suffix) = if a >= 1e12 {
        (v / 1e12, "T")
    } else if a >= 1e9 {
        (v / 1e9, "B")
    } else if a >= 1e6 {
        (v / 1e6, "M")
    } else if a >= 1e3 {
        (v / 1e3, "K")
    } else {
        (v, "")
    };
    let text = format!("{scaled:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    let text = if text == "-0" { "0" } else { text };
    format!("{text}{suffix}")
}

/// Ticks from about `min` to `max`, about `count` of them, at a round step: the first at or below `min`, the last at
/// or above `max`.
fn nice_ticks(min: f64, max: f64, count: f64) -> Vec<f64> {
    let (min, max) = if (max - min).abs() < f64::EPSILON {
        if min == 0.0 {
            (0.0, 1.0)
        } else {
            (min - min.abs() * 0.5, max + max.abs() * 0.5)
        }
    } else {
        (min, max)
    };
    let raw = (max - min) / count;
    let power = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * power)
        .find(|s| *s >= raw)
        .unwrap_or(10.0 * power);
    let first = (min / step).floor();
    let last = (max / step).ceil();
    (0..=((last - first) as usize).min(50))
        .map(|i| {
            let v = (first + i as f64) * step;
            if v.abs() < step * 1e-9 { 0.0 } else { v }
        })
        .collect()
}

/// Ticks of a time axis at a round step of the calendar, and their labels.
fn time_ticks(min: f64, max: f64) -> Vec<(f64, String)> {
    const SECOND: f64 = 1000.0;
    const MINUTE: f64 = 60.0 * SECOND;
    const HOUR: f64 = 60.0 * MINUTE;
    const DAY: f64 = 24.0 * HOUR;
    let span = (max - min).max(SECOND);
    let target = span / 6.0;
    let steps = [
        SECOND,
        5.0 * SECOND,
        15.0 * SECOND,
        30.0 * SECOND,
        MINUTE,
        5.0 * MINUTE,
        15.0 * MINUTE,
        30.0 * MINUTE,
        HOUR,
        3.0 * HOUR,
        6.0 * HOUR,
        12.0 * HOUR,
        DAY,
        2.0 * DAY,
        7.0 * DAY,
    ];
    if let Some(&step) = steps.iter().find(|s| **s >= target) {
        let mut out = Vec::new();
        let mut t = (min / step).ceil() * step;
        while t <= max && out.len() < 50 {
            let label = time_label(t);
            let label = if step >= DAY {
                label
            } else if step >= MINUTE {
                label.get(5..16).unwrap_or(&label).to_string()
            } else {
                label.get(11..19).unwrap_or(&label).to_string()
            };
            out.push((t, label));
            t += step;
        }
        return out;
    }
    // months or years: on the first of a month
    let months_step = [1, 2, 3, 6, 12, 24, 60, 120, 240, 600, 1200]
        .into_iter()
        .find(|m| *m as f64 * 30.4 * DAY >= target)
        .unwrap_or(1200);
    let (y0, m0, _) = civil_from_days((min / DAY).floor() as i64);
    let mut index = y0 * 12 + m0 as i64 - 1;
    index = index.div_euclid(months_step) * months_step;
    let mut out = Vec::new();
    loop {
        let (y, m) = (index.div_euclid(12), (index.rem_euclid(12) + 1) as u32);
        let t = days_from_civil(y, m, 1) as f64 * DAY;
        if t > max || out.len() >= 50 {
            break;
        }
        if t >= min {
            let label = if months_step % 12 == 0 {
                format!("{y}")
            } else {
                format!("{y}-{m:02}")
            };
            out.push((t, label));
        }
        index += months_step;
    }
    out
}

/// A linear scale from values to pixels.
#[derive(Clone, Copy)]
struct Scale {
    from: (f64, f64),
    to: (f64, f64),
}

impl Scale {
    fn at(&self, v: f64) -> f64 {
        let span = self.from.1 - self.from.0;
        if span == 0.0 {
            return (self.to.0 + self.to.1) / 2.0;
        }
        self.to.0 + (v - self.from.0) / span * (self.to.1 - self.to.0)
    }
}

/// The chart as one SVG, `width` by `height`, in the page's light colours, with its legend under it.
pub fn svg(plotted: &Plotted, width: f64, height: f64) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" \
         font-family=\"{FONT}\" font-size=\"11\" role=\"img\"><rect width=\"{width}\" height=\"{height}\" fill=\"{BG}\"/>"
    );
    let pie = plotted.kind == "pie";
    let legend_names: Vec<String> = if pie {
        plotted.categories.clone().unwrap_or_default()
    } else {
        plotted.series.iter().map(|s| s.name.clone()).collect()
    };
    let legend = pie || plotted.series.len() > 1;
    let legend_height = if legend {
        legend_rows(&legend_names, width) as f64 * 18.0 + 8.0
    } else {
        0.0
    };
    let bottom = height - legend_height;
    if pie {
        draw_pie(&mut out, plotted, width, bottom);
    } else if plotted.categories.is_some() {
        draw_categories(&mut out, plotted, width, bottom);
    } else {
        draw_points(&mut out, plotted, width, bottom);
    }
    if legend {
        draw_legend(&mut out, &legend_names, width, bottom + 6.0);
    }
    out.push_str("</svg>");
    out
}

fn legend_rows(names: &[String], width: f64) -> usize {
    let mut rows = 1;
    let mut x = 0.0;
    for name in names {
        let w = 16.0 + width_of(&fit(name, 160.0, 11.0), 11.0) + 14.0;
        if x + w > width - 32.0 && x > 0.0 {
            rows += 1;
            x = 0.0;
        }
        x += w;
    }
    rows.min(4)
}

fn draw_legend(out: &mut String, names: &[String], width: f64, top: f64) {
    // rows of items, each row centred
    let mut rows: Vec<Vec<(String, usize, f64)>> = vec![Vec::new()];
    let mut x = 0.0;
    for (i, name) in names.iter().enumerate() {
        let label = fit(name, 160.0, 11.0);
        let w = 16.0 + width_of(&label, 11.0) + 14.0;
        if x + w > width - 32.0 && x > 0.0 {
            if rows.len() == 4 {
                break;
            }
            rows.push(Vec::new());
            x = 0.0;
        }
        if let Some(row) = rows.last_mut() {
            row.push((label, i, w));
        }
        x += w;
    }
    for (r, row) in rows.iter().enumerate() {
        let total: f64 = row.iter().map(|(_, _, w)| w).sum();
        let mut x = (width - total) / 2.0;
        let y = top + r as f64 * 18.0;
        for (label, i, w) in row {
            let color = PALETTE[i % PALETTE.len()];
            let _ = write!(
                out,
                "<rect x=\"{x:.1}\" y=\"{:.1}\" width=\"10\" height=\"10\" rx=\"2\" fill=\"{color}\"/><text x=\"{:.1}\" \
                 y=\"{:.1}\" fill=\"{INK}\">{}</text>",
                y + 1.0,
                x + 15.0,
                y + 10.0,
                escape(label)
            );
            x += w;
        }
    }
}

/// The lowest and highest value drawn: of the stacks when the series stack, from 0 for bars and areas.
fn value_range(plotted: &Plotted, from_zero: bool) -> (f64, f64) {
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    if plotted.stack == "percent" {
        return (0.0, 100.0);
    }
    if plotted.stack == "normal" {
        let n = plotted.categories.as_ref().map_or(0, Vec::len);
        for c in 0..n {
            let (mut up, mut down) = (0.0, 0.0);
            for s in &plotted.series {
                match s.values.get(c).copied().flatten() {
                    Some(v) if v >= 0.0 => up += v,
                    Some(v) => down += v,
                    None => {}
                }
            }
            high = high.max(up);
            low = low.min(down);
        }
    } else {
        for s in &plotted.series {
            for v in s.values.iter().flatten() {
                low = low.min(*v);
                high = high.max(*v);
            }
            for (_, v) in s.points.iter().flatten() {
                low = low.min(*v);
                high = high.max(*v);
            }
        }
    }
    if !low.is_finite() {
        return (0.0, 1.0);
    }
    if from_zero {
        low = low.min(0.0);
        high = high.max(0.0);
    }
    (low, high)
}

/// The value axis's ticks and how each is labelled.
fn value_ticks(plotted: &Plotted, from_zero: bool) -> Vec<(f64, String)> {
    let (low, high) = value_range(plotted, from_zero);
    let percent = plotted.stack == "percent";
    nice_ticks(low, high, 5.0)
        .into_iter()
        .map(|v| {
            (
                v,
                if percent {
                    format!("{}%", compact(v))
                } else {
                    compact(v)
                },
            )
        })
        .collect()
}

/// The space the value axis's title and labels take at the left.
fn left_margin(ticks: &[(f64, String)], title: &str) -> f64 {
    let widest = ticks.iter().map(|(_, l)| width_of(l, 11.0)).fold(0.0, f64::max);
    widest + if title.is_empty() { 14.0 } else { 32.0 }
}

fn axis_title_left(out: &mut String, title: &str, top: f64, bottom: f64) {
    if title.is_empty() {
        return;
    }
    let y = (top + bottom) / 2.0;
    let _ = write!(
        out,
        "<text x=\"14\" y=\"{y:.1}\" fill=\"{MUTE}\" font-size=\"12\" text-anchor=\"middle\" \
         transform=\"rotate(-90 14 {y:.1})\">{}</text>",
        escape(&fit(title, bottom - top, 12.0))
    );
}

fn axis_title_bottom(out: &mut String, title: &str, left: f64, right: f64, y: f64) {
    let _ = write!(
        out,
        "<text x=\"{:.1}\" y=\"{y:.1}\" fill=\"{MUTE}\" font-size=\"12\" text-anchor=\"middle\">{}</text>",
        (left + right) / 2.0,
        escape(&fit(title, right - left, 12.0))
    );
}

fn draw_categories(out: &mut String, plotted: &Plotted, width: f64, bottom: f64) {
    let categories = plotted.categories.as_deref().unwrap_or_default();
    let n = categories.len().max(1);
    let bar = plotted.kind == "bar";
    let from_zero = matches!(plotted.kind.as_str(), "column" | "bar" | "area");
    let ticks = value_ticks(plotted, from_zero);
    let (low, high) = (ticks[0].0, ticks[ticks.len() - 1].0);
    let percent = plotted.stack == "percent";
    let stacked = plotted.stack != "none";
    let top = 12.0;
    let right = width - 16.0;
    // the shares of each category's total, for 100% stacks
    let totals: Vec<f64> = (0..n)
        .map(|c| {
            plotted
                .series
                .iter()
                .filter_map(|s| s.values.get(c).copied().flatten())
                .map(f64::abs)
                .sum()
        })
        .collect();
    let value = |s: usize, c: usize| -> Option<f64> {
        let v = plotted.series[s].values.get(c).copied().flatten()?;
        Some(if percent {
            if totals[c] == 0.0 { 0.0 } else { v / totals[c] * 100.0 }
        } else {
            v
        })
    };
    if bar {
        // categories down the left, values across
        let labels: Vec<String> = categories.iter().map(|c| fit(c, 150.0, 11.0)).collect();
        let left = labels.iter().map(|l| width_of(l, 11.0)).fold(0.0, f64::max) + 14.0;
        let plot_bottom = bottom - 40.0;
        let across = Scale {
            from: (low, high),
            to: (left, right),
        };
        let band = (plot_bottom - top) / n as f64;
        for (v, label) in &ticks {
            let x = across.at(*v);
            let _ = write!(
                out,
                "<line x1=\"{x:.1}\" y1=\"{top}\" x2=\"{x:.1}\" y2=\"{plot_bottom:.1}\" stroke=\"{GRID}\"/>\
                 <text x=\"{x:.1}\" y=\"{:.1}\" fill=\"{MUTE}\" text-anchor=\"middle\">{}</text>",
                plot_bottom + 15.0,
                escape(label)
            );
        }
        let every = ((14.0 / band).ceil() as usize).max(1);
        for (c, label) in labels.iter().enumerate() {
            if c % every == 0 {
                let _ = write!(
                    out,
                    "<text x=\"{:.1}\" y=\"{:.1}\" fill=\"{MUTE}\" text-anchor=\"end\">{}</text>",
                    left - 6.0,
                    top + band * (c as f64 + 0.5) + 4.0,
                    escape(label)
                );
            }
        }
        let zero = across.at(0.0f64.clamp(low, high));
        let groups = if stacked { 1 } else { plotted.series.len().max(1) };
        let thick = band * 0.8 / groups as f64;
        for c in 0..n {
            let (mut up, mut down) = (0.0, 0.0);
            for s in 0..plotted.series.len() {
                let Some(v) = value(s, c) else { continue };
                let (from, to) = if stacked {
                    let base = if v >= 0.0 { up } else { down };
                    if v >= 0.0 {
                        up += v
                    } else {
                        down += v
                    }
                    (base, base + v)
                } else {
                    (0.0, v)
                };
                let (a, b) = (across.at(from), across.at(to));
                let slot = if stacked { 0 } else { s };
                let y = top + band * c as f64 + band * 0.1 + thick * slot as f64;
                let _ = write!(
                    out,
                    "<rect x=\"{:.1}\" y=\"{y:.1}\" width=\"{:.1}\" height=\"{:.1}\" fill=\"{}\"/>",
                    a.min(b),
                    (b - a).abs().max(0.5),
                    (thick - 1.0).max(1.0),
                    PALETTE[s % PALETTE.len()]
                );
            }
        }
        let _ = write!(
            out,
            "<line x1=\"{zero:.1}\" y1=\"{top}\" x2=\"{zero:.1}\" y2=\"{plot_bottom:.1}\" stroke=\"{AXIS}\"/>"
        );
        axis_title_bottom(out, &plotted.y_title, left, right, plot_bottom + 32.0);
        return;
    }
    let left = left_margin(&ticks, &plotted.y_title);
    let plot_bottom = bottom - 40.0;
    let up_scale = Scale {
        from: (low, high),
        to: (plot_bottom, top),
    };
    for (v, label) in &ticks {
        let y = up_scale.at(*v);
        let _ = write!(
            out,
            "<line x1=\"{left:.1}\" y1=\"{y:.1}\" x2=\"{right:.1}\" y2=\"{y:.1}\" stroke=\"{GRID}\"/>\
             <text x=\"{:.1}\" y=\"{:.1}\" fill=\"{MUTE}\" text-anchor=\"end\">{}</text>",
            left - 6.0,
            y + 4.0,
            escape(label)
        );
    }
    axis_title_left(out, &plotted.y_title, top, plot_bottom);
    let band = (right - left) / n as f64;
    let widest = categories
        .iter()
        .map(|c| width_of(&fit(c, 120.0, 11.0), 11.0))
        .fold(0.0, f64::max);
    let every = (((widest + 8.0) / band).ceil() as usize).max(1);
    for (c, label) in categories.iter().enumerate() {
        if c % every == 0 {
            let _ = write!(
                out,
                "<text x=\"{:.1}\" y=\"{:.1}\" fill=\"{MUTE}\" text-anchor=\"middle\">{}</text>",
                left + band * (c as f64 + 0.5),
                plot_bottom + 15.0,
                escape(&fit(label, (band * every as f64 - 4.0).max(24.0), 11.0))
            );
        }
    }
    let zero = up_scale.at(0.0f64.clamp(low, high));
    let center = |c: usize| left + band * (c as f64 + 0.5);
    match plotted.kind.as_str() {
        "column" => {
            let groups = if stacked { 1 } else { plotted.series.len().max(1) };
            let thick = band * 0.8 / groups as f64;
            for c in 0..n {
                let (mut up, mut down) = (0.0, 0.0);
                for s in 0..plotted.series.len() {
                    let Some(v) = value(s, c) else { continue };
                    let (from, to) = if stacked {
                        let base = if v >= 0.0 { up } else { down };
                        if v >= 0.0 {
                            up += v
                        } else {
                            down += v
                        }
                        (base, base + v)
                    } else {
                        (0.0, v)
                    };
                    let (a, b) = (up_scale.at(from), up_scale.at(to));
                    let slot = if stacked { 0 } else { s };
                    let x = left + band * c as f64 + band * 0.1 + thick * slot as f64;
                    let _ = write!(
                        out,
                        "<rect x=\"{x:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" fill=\"{}\"/>",
                        a.min(b),
                        (thick - 1.0).max(1.0),
                        (b - a).abs().max(0.5),
                        PALETTE[s % PALETTE.len()]
                    );
                }
            }
        }
        _ => {
            // lines and areas over the categories; a stack piles each series on those before it
            let area = plotted.kind == "area";
            let mut base: Vec<f64> = vec![0.0; n];
            for s in 0..plotted.series.len() {
                let color = PALETTE[s % PALETTE.len()];
                let tops: Vec<Option<f64>> = (0..n)
                    .map(|c| value(s, c).map(|v| if stacked { base[c] + v } else { v }))
                    .collect();
                let runs = runs_of(
                    &(0..n)
                        .map(|c| tops[c].map(|v| (center(c), up_scale.at(v))))
                        .collect::<Vec<_>>(),
                );
                for run in &runs {
                    if area {
                        let floor: Vec<(f64, f64)> = run
                            .iter()
                            .rev()
                            .map(|(x, _)| {
                                let c = (((x - left) / band) - 0.5).round() as usize;
                                (*x, if stacked { up_scale.at(base[c.min(n - 1)]) } else { zero })
                            })
                            .collect();
                        let _ = write!(
                            out,
                            "<path d=\"{}\" fill=\"{color}\" fill-opacity=\"0.25\" stroke=\"none\"/>",
                            polygon(run, &floor)
                        );
                    }
                    draw_run(out, run, color, plotted.kind == "line");
                }
                if stacked {
                    for (c, floor) in base.iter_mut().enumerate() {
                        if let Some(v) = value(s, c) {
                            *floor += v;
                        }
                    }
                }
            }
        }
    }
    let _ = write!(
        out,
        "<line x1=\"{left:.1}\" y1=\"{zero:.1}\" x2=\"{right:.1}\" y2=\"{zero:.1}\" stroke=\"{AXIS}\"/>"
    );
    axis_title_bottom(out, &plotted.x_title, left, right, plot_bottom + 32.0);
}

/// The unbroken runs of points: a gap ends one.
fn runs_of(points: &[Option<(f64, f64)>]) -> Vec<Vec<(f64, f64)>> {
    let mut runs = vec![Vec::new()];
    for p in points {
        match p {
            Some(p) => runs.last_mut().into_iter().for_each(|r| r.push(*p)),
            None => {
                if runs.last().is_some_and(|r| !r.is_empty()) {
                    runs.push(Vec::new());
                }
            }
        }
    }
    runs.retain(|r| !r.is_empty());
    runs
}

fn polygon(upper: &[(f64, f64)], lower: &[(f64, f64)]) -> String {
    let mut d = String::new();
    for (i, (x, y)) in upper.iter().chain(lower).enumerate() {
        let _ = write!(d, "{}{x:.1},{y:.1}", if i == 0 { "M" } else { "L" });
    }
    d.push('Z');
    d
}

/// A line through `run`; a run of one point is a dot.
fn draw_run(out: &mut String, run: &[(f64, f64)], color: &str, dots: bool) {
    if run.len() == 1 || dots && run.len() <= 40 {
        for (x, y) in run {
            let _ = write!(out, "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"2.5\" fill=\"{color}\"/>");
        }
    }
    if run.len() > 1 {
        let mut d = String::new();
        for (i, (x, y)) in run.iter().enumerate() {
            let _ = write!(d, "{}{x:.1},{y:.1}", if i == 0 { "M" } else { "L" });
        }
        let _ = write!(
            out,
            "<path d=\"{d}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\" stroke-linejoin=\"round\"/>"
        );
    }
}

fn draw_points(out: &mut String, plotted: &Plotted, width: f64, bottom: f64) {
    let ticks = value_ticks(plotted, plotted.kind == "area");
    let (low, high) = (ticks[0].0, ticks[ticks.len() - 1].0);
    let top = 12.0;
    let right = width - 16.0;
    let left = left_margin(&ticks, &plotted.y_title);
    let plot_bottom = bottom - 40.0;
    let up_scale = Scale {
        from: (low, high),
        to: (plot_bottom, top),
    };
    for (v, label) in &ticks {
        let y = up_scale.at(*v);
        let _ = write!(
            out,
            "<line x1=\"{left:.1}\" y1=\"{y:.1}\" x2=\"{right:.1}\" y2=\"{y:.1}\" stroke=\"{GRID}\"/>\
             <text x=\"{:.1}\" y=\"{:.1}\" fill=\"{MUTE}\" text-anchor=\"end\">{}</text>",
            left - 6.0,
            y + 4.0,
            escape(label)
        );
    }
    axis_title_left(out, &plotted.y_title, top, plot_bottom);
    // x across: of every point
    let xs = plotted
        .series
        .iter()
        .flat_map(|s| s.points.iter().flatten().map(|p| p.0));
    let (x_low, x_high) = xs.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), x| (a.min(x), b.max(x)));
    let (x_low, x_high) = if x_low.is_finite() { (x_low, x_high) } else { (0.0, 1.0) };
    let x_ticks: Vec<(f64, String)> = if plotted.time {
        time_ticks(x_low, x_high)
    } else {
        nice_ticks(x_low, x_high, 6.0)
            .into_iter()
            .map(|v| (v, compact(v)))
            .collect()
    };
    let (from, to) = if plotted.time {
        (x_low, x_high)
    } else {
        (x_ticks[0].0.min(x_low), x_ticks[x_ticks.len() - 1].0.max(x_high))
    };
    let across = Scale {
        from: (from, to),
        to: (left + 4.0, right - 4.0),
    };
    for (v, label) in &x_ticks {
        let x = across.at(*v);
        if x < left - 1.0 || x > right + 1.0 {
            continue;
        }
        let _ = write!(
            out,
            "<line x1=\"{x:.1}\" y1=\"{plot_bottom:.1}\" x2=\"{x:.1}\" y2=\"{:.1}\" stroke=\"{AXIS}\"/>\
             <text x=\"{x:.1}\" y=\"{:.1}\" fill=\"{MUTE}\" text-anchor=\"middle\">{}</text>",
            plot_bottom + 4.0,
            plot_bottom + 15.0,
            escape(label)
        );
    }
    let zero = up_scale.at(0.0f64.clamp(low, high));
    for (s, series) in plotted.series.iter().enumerate() {
        let color = PALETTE[s % PALETTE.len()];
        let placed: Vec<Option<(f64, f64)>> = series
            .points
            .iter()
            .map(|p| p.map(|(x, y)| (across.at(x), up_scale.at(y))))
            .collect();
        if plotted.kind == "scatter" {
            for (x, y) in placed.iter().flatten() {
                let _ = write!(
                    out,
                    "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"3\" fill=\"{color}\" fill-opacity=\"0.75\"/>"
                );
            }
            continue;
        }
        for run in runs_of(&placed) {
            if plotted.kind == "area" {
                let floor: Vec<(f64, f64)> = run.iter().rev().map(|(x, _)| (*x, zero)).collect();
                let _ = write!(
                    out,
                    "<path d=\"{}\" fill=\"{color}\" fill-opacity=\"0.25\" stroke=\"none\"/>",
                    polygon(&run, &floor)
                );
            }
            draw_run(out, &run, color, false);
        }
    }
    let _ = write!(
        out,
        "<line x1=\"{left:.1}\" y1=\"{plot_bottom:.1}\" x2=\"{right:.1}\" y2=\"{plot_bottom:.1}\" stroke=\"{AXIS}\"/>"
    );
    axis_title_bottom(out, &plotted.x_title, left, right, plot_bottom + 32.0);
}

fn draw_pie(out: &mut String, plotted: &Plotted, width: f64, bottom: f64) {
    let Some(series) = plotted.series.first() else {
        return;
    };
    let slices: Vec<f64> = series.values.iter().map(|v| v.unwrap_or(0.0).max(0.0)).collect();
    let total: f64 = slices.iter().sum();
    let (cx, cy) = (width / 2.0, (bottom + 8.0) / 2.0);
    let r = ((bottom - 24.0) / 2.0).min(width / 2.0 - 24.0).max(10.0);
    if total <= 0.0 {
        let _ = write!(
            out,
            "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{r:.1}\" fill=\"none\" stroke=\"{AXIS}\"/>"
        );
        return;
    }
    let mut angle = -std::f64::consts::FRAC_PI_2;
    for (i, v) in slices.iter().enumerate() {
        if *v <= 0.0 {
            continue;
        }
        let color = PALETTE[i % PALETTE.len()];
        let sweep = v / total * std::f64::consts::TAU;
        if sweep >= std::f64::consts::TAU - 1e-9 {
            let _ = write!(
                out,
                "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{r:.1}\" fill=\"{color}\"/>"
            );
            break;
        }
        let (x1, y1) = (cx + r * angle.cos(), cy + r * angle.sin());
        let end = angle + sweep;
        let (x2, y2) = (cx + r * end.cos(), cy + r * end.sin());
        let large = if sweep > std::f64::consts::PI { 1 } else { 0 };
        let _ = write!(
            out,
            "<path d=\"M{cx:.1},{cy:.1}L{x1:.1},{y1:.1}A{r:.1},{r:.1} 0 {large} 1 {x2:.1},{y2:.1}Z\" fill=\"{color}\" \
             stroke=\"{BG}\" stroke-width=\"1\"/>"
        );
        angle = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_and_label_as_the_page_does() {
        assert_eq!(time_of("1970-01-02"), Some(86_400_000.0));
        assert_eq!(time_of("2024-02-29 12:30:00"), Some(1_709_209_800_000.0));
        assert_eq!(time_label(1_709_209_800_000.0), "2024-02-29 12:30:00");
        assert_eq!(time_label(time_of("2024-03-01").unwrap()), "2024-03-01");
        assert_eq!(civil_from_days(days_from_civil(1900, 3, 1)), (1900, 3, 1));
    }

    #[test]
    fn numbers_are_short_on_an_axis() {
        assert_eq!(compact(1200.0), "1.2K");
        assert_eq!(compact(3_000_000.0), "3M");
        assert_eq!(compact(0.25), "0.25");
        assert_eq!(compact(-1500.0), "-1.5K");
        assert_eq!(nice_ticks(0.0, 97.0, 5.0), vec![0.0, 20.0, 40.0, 60.0, 80.0, 100.0]);
    }

    #[test]
    fn keys_are_not_summed_first() {
        let columns = vec![
            ChartColumn {
                name: "region".into(),
                ty: "VARCHAR".into(),
                numeric: false,
            },
            ChartColumn {
                name: "order_id".into(),
                ty: "INTEGER".into(),
                numeric: true,
            },
            ChartColumn {
                name: "amount".into(),
                ty: "DOUBLE".into(),
                numeric: true,
            },
        ];
        let spec = suggest(&columns, &[]).unwrap();
        assert_eq!((spec.x, spec.y.clone(), spec.aggregate.as_str()), (0, vec![2], "none"));
        // a saved spec for other columns is not used
        let saved = serde_json::json!({ "x": 2, "y": [1], "aggregate": "max", "kind": "bar", "of": "a\u{0}b" });
        assert_eq!(spec_of(Some(&saved), &columns, &[]), Some(spec));
        let saved = serde_json::json!({ "x": 0, "y": [2], "aggregate": "max", "kind": "bar", "of": "region\u{0}order_id\u{0}amount" });
        assert_eq!(spec_of(Some(&saved), &columns, &[]).unwrap().kind, "bar");
    }
}
