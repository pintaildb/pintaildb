//! `pintaildb notebook schedule [DIR]`: runs the notebooks of a folder when their schedules say, until stopped.
//!
//! A notebook is scheduled by a cron line in its file, `"schedule": "0 6 * * 1-5"`: minute, hour, day of the month,
//! month, day of the week, in UTC. A field is `*`, a number, a range `a-b`, a list `a,b`, each with an optional step
//! `/n`; months and days may be named (`jan`, `mon`); Sunday is 0 or 7. When both days are given, either may match,
//! as in cron. `@hourly`, `@daily`, `@weekly`, `@monthly` and `@yearly` stand for the lines they are in cron.
//!
//! Each minute it reads the folder's notebooks again, so a schedule added, changed or removed counts from the next
//! minute, and runs those due, one after another, as `pintaildb notebook FILE --run` does: on the database each was
//! saved with, recorded in the history (`--history`, by default `DIR/.pintaildb-runs`), calling the webhook when one
//! fails. A minute that passes while runs take long is skipped, and said so.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Parser;

use crate::history::{self, civil};
use crate::notebooks::Folder;

#[derive(Parser, Debug)]
#[command(
    name = "pintaildb notebook schedule",
    about = "Run the notebooks of a folder when their schedules say, until stopped."
)]
struct Options {
    /// The folder of the notebooks (its subfolders too, three deep); default: the current one.
    #[arg(value_name = "DIR", default_value = ".")]
    dir: PathBuf,
    /// Where runs are recorded; default: DIR/.pintaildb-runs.
    #[arg(long, value_name = "DIR")]
    history: Option<PathBuf>,
    /// The most runs of each notebook the history keeps.
    #[arg(long, value_name = "N", default_value_t = history::DEFAULT_KEEP)]
    keep: usize,
    /// POST to URL when a run fails, and when a notebook runs without errors after a run that failed.
    #[arg(long, value_name = "URL")]
    webhook: Option<String>,
    /// The most rows of each result in a run's report and snapshot, 1 to 1000.
    #[arg(long, value_name = "N", default_value_t = 50,
          value_parser = clap::value_parser!(u16).range(1..=crate::headless::MAX_REPORT_ROWS as i64))]
    rows: u16,
    /// Leave each cell's SQL out of the runs' reports.
    #[arg(long)]
    no_sql: bool,
    /// List the scheduled notebooks and when each runs next, and stop.
    #[arg(long)]
    list: bool,
    /// Act as at the minute TIME (UTC, `2026-12-14T06:00`) once, and stop: for tests.
    #[arg(long, value_name = "TIME", hide = true)]
    tick: Option<String>,
}

/// Runs `pintaildb notebook schedule` with `args` (the program's name first); returns the exit code.
pub fn main(args: impl IntoIterator<Item = String>) -> i32 {
    let options = match Options::try_parse_from(args) {
        Ok(options) => options,
        Err(error) => {
            let code = if error.use_stderr() { 1 } else { 0 };
            let _ = error.print();
            return code;
        }
    };
    if let Some(Err(why)) = options.webhook.as_deref().map(crate::webhook::check) {
        eprintln!("pintaildb notebook schedule: {why}");
        return 1;
    }
    let folder = match Folder::new(&options.dir) {
        Ok(folder) => folder,
        Err(e) => {
            eprintln!("pintaildb notebook schedule: {}: {e}", options.dir.display());
            return 1;
        }
    };
    let history = options
        .history
        .clone()
        .unwrap_or_else(|| folder.root().join(".pintaildb-runs"));
    let mut warned = HashSet::new();
    let now = minute_of(SystemTime::now());

    if options.list {
        let found = scheduled(&folder, &mut warned);
        if found.is_empty() {
            println!("No notebook in {} has a schedule.", folder.root().display());
        }
        for (path, line, cron) in found {
            let next = cron.next_after(now).map_or("never".to_string(), shown);
            println!("{path}  {line}  next: {next}");
        }
        return 0;
    }
    if let Some(tick) = &options.tick {
        let Some(minute) = parse_minute(tick) else {
            eprintln!("pintaildb notebook schedule: --tick {tick}: write it as 2026-12-14T06:00");
            return 1;
        };
        return if run_due(&options, &folder, &history, minute, &mut warned) {
            0
        } else {
            1
        };
    }

    let found = scheduled(&folder, &mut warned);
    println!(
        "Running the scheduled notebooks of {} (times in UTC; {} now); history in {}. Ctrl-C stops.",
        folder.root().display(),
        found.len(),
        history.display()
    );
    for (path, line, cron) in &found {
        let next = cron.next_after(now).map_or("never".to_string(), shown);
        println!("  {path}  {line}  next: {next}");
    }
    let mut last = now;
    loop {
        // sleep to the start of the next minute
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let next = (secs / 60 + 1) * 60;
        std::thread::sleep(Duration::from_secs(next - secs));
        let minute = minute_of(SystemTime::now());
        if minute <= last {
            continue;
        }
        if minute > last + 1 {
            println!(
                "{}: skipped {} while runs took long",
                shown(last + 1),
                if minute - last - 1 == 1 {
                    "a minute".to_string()
                } else {
                    format!("{} minutes", minute - last - 1)
                }
            );
        }
        last = minute;
        run_due(&options, &folder, &history, minute, &mut warned);
    }
}

/// The folder's notebooks with a schedule: their path, the line, and the line read. A line that can't be read is
/// said once.
fn scheduled(folder: &Folder, warned: &mut HashSet<(String, String)>) -> Vec<(String, String, Cron)> {
    let mut out = Vec::new();
    for listed in folder.list() {
        let Ok((notebook, _)) = folder.read(&listed.path) else {
            continue;
        };
        let Some(line) = notebook.schedule else {
            continue;
        };
        match Cron::parse(&line) {
            Ok(cron) => out.push((listed.path, line, cron)),
            Err(why) => {
                if warned.insert((listed.path.clone(), line.clone())) {
                    eprintln!("pintaildb notebook schedule: {}: schedule {line:?}: {why}", listed.path);
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Runs the notebooks due at `minute`, one after another; whether all of them ran without errors.
fn run_due(
    options: &Options,
    folder: &Folder,
    history: &Path,
    minute: i64,
    warned: &mut HashSet<(String, String)>,
) -> bool {
    let mut ok = true;
    for (path, _, cron) in scheduled(folder, warned) {
        if !cron.matches(minute) {
            continue;
        }
        println!("{}: running {path}", shown(minute));
        let mut args: Vec<String> = vec![
            "pintaildb-notebook".into(),
            folder.root().join(&path).display().to_string(),
            "--dir".into(),
            folder.root().display().to_string(),
            "--run".into(),
            "--history".into(),
            history.display().to_string(),
            "--keep".into(),
            options.keep.to_string(),
            "--rows".into(),
            options.rows.to_string(),
        ];
        if options.no_sql {
            args.push("--no-sql".into());
        }
        if let Some(url) = &options.webhook {
            args.extend(["--webhook".into(), url.clone()]);
        }
        let code = crate::main(args);
        if code != 0 {
            ok = false;
        }
        println!(
            "{}: {path} {}",
            shown(minute_of(SystemTime::now())),
            if code == 0 { "ran" } else { "failed" }
        );
    }
    ok
}

/// Minutes since 1970 of a time.
fn minute_of(time: SystemTime) -> i64 {
    (time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) / 60) as i64
}

/// A minute as the log shows it: `2026-12-14 06:00 UTC`.
fn shown(minute: i64) -> String {
    let (y, m, d) = civil(minute.div_euclid(1440));
    let rest = minute.rem_euclid(1440);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rest / 60, rest % 60)
}

/// `2026-12-14T06:00` (or with a space, seconds, or a `Z`) as minutes since 1970.
fn parse_minute(text: &str) -> Option<i64> {
    let text = text.trim().trim_end_matches('Z');
    let (date, time) = text.split_once(['T', ' '])?;
    let mut ymd = date.split('-');
    let (y, m, d): (i64, u32, u32) = (
        ymd.next()?.parse().ok()?,
        ymd.next()?.parse().ok()?,
        ymd.next()?.parse().ok()?,
    );
    let mut hm = time.split(':');
    let (h, min): (i64, i64) = (hm.next()?.parse().ok()?, hm.next()?.parse().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(0..24).contains(&h) || !(0..60).contains(&min) {
        return None;
    }
    Some(days_from_civil(y, m, d) * 1440 + h * 60 + min)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A cron line read: the minutes, hours, days, months and days of the week it matches, as bits.
#[derive(Clone, Debug, PartialEq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// whether the day of the month, and of the week, were `*`
    any_day: bool,
    any_weekday: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Cron {
    /// Reads a cron line: five fields, or `@daily` and the like.
    pub fn parse(line: &str) -> Result<Cron, String> {
        let line = line.trim();
        let line = match line.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            _ if line.starts_with('@') => return Err(format!("no such schedule as {line}")),
            _ => line,
        };
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err("give five fields: minute, hour, day of the month, month, day of the week".into());
        };
        let mut weekdays = field(weekday, 0, 7, &WEEKDAYS, 0, "day of the week")?;
        // Sunday is 0 and 7
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays | 1) & !(1 << 7);
        }
        Ok(Cron {
            minutes: field(minute, 0, 59, &[], 0, "minute")?,
            hours: field(hour, 0, 23, &[], 0, "hour")?,
            days: field(day, 1, 31, &[], 0, "day of the month")?,
            months: field(month, 1, 12, &MONTHS, 1, "month")?,
            weekdays,
            any_day: day.starts_with('*'),
            any_weekday: weekday.starts_with('*'),
        })
    }

    /// Whether the line matches minute `minute` (minutes since 1970, UTC).
    pub fn matches(&self, minute: i64) -> bool {
        let days = minute.div_euclid(1440);
        let rest = minute.rem_euclid(1440);
        let (_, month, day) = civil(days);
        // 1970-01-01 was a Thursday
        let weekday = (days + 4).rem_euclid(7);
        let bit = |set: u64, n: i64| set & (1 << n) != 0;
        let on_day = bit(self.days, i64::from(day));
        let on_weekday = bit(self.weekdays, weekday);
        let day_ok = match (self.any_day, self.any_weekday) {
            (true, true) => true,
            (true, false) => on_weekday,
            (false, true) => on_day,
            (false, false) => on_day || on_weekday,
        };
        bit(self.minutes, rest % 60) && bit(self.hours, rest / 60) && bit(self.months, i64::from(month)) && day_ok
    }

    /// The first minute after `minute` the line matches, looking up to eight years ahead (a 29 February on a
    /// Monday is that rare).
    pub fn next_after(&self, minute: i64) -> Option<i64> {
        // day by day, then minute by minute within a day that may match
        let mut day = minute.div_euclid(1440);
        let end = day + 8 * 366;
        while day <= end {
            let from = if day == minute.div_euclid(1440) {
                minute + 1
            } else {
                day * 1440
            };
            if let Some(found) = (from..(day + 1) * 1440).find(|m| self.matches(*m)) {
                return Some(found);
            }
            day += 1;
        }
        None
    }
}

/// The bits of one field: each value it lets through, `low..=high`. `names` name the values from `first`.
fn field(text: &str, low: u32, high: u32, names: &[&str], first: u32, what: &str) -> Result<u64, String> {
    let value = |v: &str| -> Result<u32, String> {
        let lower = v.to_ascii_lowercase();
        if let Some(i) = names.iter().position(|n| *n == lower) {
            return Ok(i as u32 + first);
        }
        let n: u32 = v.parse().map_err(|_| format!("{what}: {v:?} is not a number"))?;
        if n < low || n > high {
            return Err(format!("{what}: {n} is not from {low} to {high}"));
        }
        Ok(n)
    };
    let mut bits = 0u64;
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step
                    .parse()
                    .map_err(|_| format!("{what}: step {step:?} is not a number"))?;
                if step == 0 {
                    return Err(format!("{what}: a step of 0"));
                }
                (range, step)
            }
            None => (item, 1),
        };
        let (from, to) = if range == "*" {
            (low, high)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a)?, value(b)?)
        } else {
            let a = value(range)?;
            // `5/15`: from 5 to the end, every 15
            (a, if item.contains('/') { high } else { a })
        };
        if from > to {
            return Err(format!("{what}: {range} goes backwards"));
        }
        let mut n = from;
        while n <= to {
            bits |= 1 << n;
            n += step;
        }
    }
    Ok(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        parse_minute(text).unwrap()
    }

    #[test]
    fn a_line_matches_its_minutes() {
        let weekdays = Cron::parse("0 6 * * 1-5").unwrap();
        // 2026-12-14 is a Monday, 2026-12-13 a Sunday
        assert!(weekdays.matches(at("2026-12-14T06:00")));
        assert!(!weekdays.matches(at("2026-12-14T06:01")));
        assert!(!weekdays.matches(at("2026-12-13T06:00")));
        let every = Cron::parse("*/15 9-17 * jan,dec sun").unwrap();
        assert!(every.matches(at("2026-12-13T09:45")));
        assert!(!every.matches(at("2026-12-13T09:50")));
        assert!(!every.matches(at("2026-12-13T18:00")));
        // Sunday is 7 too
        assert_eq!(Cron::parse("0 0 * * 7").unwrap(), Cron::parse("@weekly").unwrap());
        // with both days given, either matches
        let either = Cron::parse("0 0 1 * mon").unwrap();
        assert!(either.matches(at("2027-01-01T00:00")));
        assert!(either.matches(at("2026-12-14T00:00")));
        assert!(!either.matches(at("2026-12-15T00:00")));
    }

    #[test]
    fn the_next_run_is_found() {
        let daily = Cron::parse("@daily").unwrap();
        assert_eq!(daily.next_after(at("2026-12-13T08:07")), Some(at("2026-12-14T00:00")));
        let leap = Cron::parse("30 12 29 feb *").unwrap();
        assert_eq!(leap.next_after(at("2026-12-13T08:07")), Some(at("2028-02-29T12:30")));
        assert_eq!(shown(at("2028-02-29T12:30")), "2028-02-29 12:30 UTC");
        assert_eq!(
            Cron::parse("0 0 31 2 *").unwrap().next_after(at("2026-12-13T08:07")),
            None
        );
    }

    #[test]
    fn bad_lines_say_why() {
        assert!(Cron::parse("0 6 * *").unwrap_err().contains("five fields"));
        assert!(Cron::parse("60 * * * *").unwrap_err().contains("minute: 60"));
        assert!(Cron::parse("0 0 * * fun").unwrap_err().contains("\"fun\""));
        assert!(Cron::parse("*/0 * * * *").unwrap_err().contains("step of 0"));
        assert!(Cron::parse("@sometimes").unwrap_err().contains("@sometimes"));
    }
}
