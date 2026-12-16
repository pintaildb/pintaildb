// Ported from cpp-baseline/extension/icu/icu_extension.cpp (the time zones and calendars) and
// cpp-baseline/extension/icu/datetime/timezone.cpp (the offsets of a zone) @ rust-port-baseline
//
//! The time zones of the ICU extension: once `LOAD icu` ran, TIMESTAMPTZ values are seen in the session's `TimeZone`
//! (and `Calendar`), as ICU's calendars see them. The time zones are those of the extension's own copy of the IANA
//! database ([`data`]), with the rules of its zones ([`rules`]).
//!
//! The zone of the statement that runs is [`current`]: the connection sets it around each statement once ICU is
//! loaded ([`with_zone`]), and around turning its results into text, which the casts to VARCHAR of C++ do with the
//! connection's context. The worker threads of a statement see it too. Without ICU there is none, and TIMESTAMPTZ
//! is UTC, as in C++ without the extension.

use crate::string_util::{candidates_message, similarity_rating, top_n_strings};
use crate::{Error, ErrorKind, Result};
use rules::{LocalOption, MILLIS_PER_SECOND, SimpleZone, ZoneRules};
use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

mod data;
mod rules;

/// A time zone of the session: its name, as `TimeZone` gives it, and its rules.
#[derive(Debug, Clone)]
pub struct Zone {
    pub name: String,
    rules: ZoneRules,
    /// `disable_timestamptz_casts` of the session whose zone this is: casts between TIMESTAMPTZ and the types
    /// without a zone fail
    pub disable_timestamptz_casts: bool,
    /// `Calendar` of the session, as [`find_calendar`] names it: "gregorian", or one of the other systems of ICU,
    /// which the functions of TIMESTAMPTZ then compute in
    pub calendar: &'static str,
}

/// The fields of an instant in a zone's calendar other than the Gregorian one: year (extended), month, day, hour,
/// minute, second, microseconds and the offset in seconds (`ICUHelpers::GetComponents`). The calendars live in
/// pintaildb-core, which registers them here so that formatting a TIMESTAMPTZ can use them.
pub type CalendarFields = fn(&Zone, i64) -> Option<[i32; 8]>;

static CALENDAR_FIELDS: OnceLock<CalendarFields> = OnceLock::new();

/// Registers [`CalendarFields`]; the first registration stays.
pub fn register_calendar_fields(fields: CalendarFields) {
    let _ = CALENDAR_FIELDS.set(fields);
}

/// The fields of an instant in the zone's calendar, `None` for the Gregorian calendar or when none is registered.
pub fn calendar_fields(zone: &Zone, micros: i64) -> Option<[i32; 8]> {
    if zone.calendar == "gregorian" {
        return None;
    }
    CALENDAR_FIELDS.get().and_then(|fields| fields(zone, micros))
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Zone>>> = const { RefCell::new(None) };
}

/// The time zone of the statement this thread runs, if ICU is loaded.
pub fn current() -> Option<Arc<Zone>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Runs `f` with `zone` as this thread's [`current`].
pub fn with_zone<T>(zone: Option<Arc<Zone>>, f: impl FnOnce() -> T) -> T {
    let previous = CURRENT.with(|current| current.replace(zone));
    struct Restore(Option<Arc<Zone>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            CURRENT.with(|current| *current.borrow_mut() = previous);
        }
    }
    let _restore = Restore(previous);
    f()
}

/// `TimeZone::GetAvailableIds`: the names of the zones, in order, without the placeholder `Etc/Unknown`.
fn available() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        data::tz_data()
            .zones
            .iter()
            .map(|(name, _)| name.clone())
            .filter(|name| name != "Etc/Unknown")
            .collect()
    })
}

/// The names of the zones, in order.
pub fn zone_names() -> &'static [String] {
    available()
}

/// `FindZone`: the index of a zone's data, by its exact name.
fn find(name: &str) -> Option<usize> {
    let zones = &data::tz_data().zones;
    zones
        .binary_search_by(|(zone, _)| zone.as_str().cmp(name))
        .ok()
        .map(|i| zones[i].1 as usize)
}

/// `TimeZone::TryCreate` (`GetKnownTimeZone`): a zone of the database by its exact name, or `GMT[+-]hh[:mm[:ss]]`.
fn known(name: &str) -> Option<ZoneRules> {
    if let Some(index) = find(name) {
        return Some(ZoneRules::olson(index));
    }
    rules::custom_offset(name).map(|offset| ZoneRules::Simple(SimpleZone::fixed(offset)))
}

/// `TimeZone::GetEquivalentIds`: the names that share the data of a zone, itself included.
pub fn equivalent_names(name: &str) -> Vec<&'static str> {
    let tz = data::tz_data();
    find(name).map_or_else(Vec::new, |index| {
        tz.zone_data[index]
            .links
            .iter()
            .map(|link| tz.zones[*link as usize].0.as_str())
            .collect()
    })
}

/// `GetNormalizedTimeZone`: a zone by its exact name, or `UTC±HH[:MM]` as the `Etc/GMT∓H` zone.
fn normalized(name: &mut String) -> Option<ZoneRules> {
    if let Some(rules) = known(name) {
        return Some(rules);
    }
    let bytes = name.as_bytes();
    if bytes.len() <= 4 || !name.starts_with("UTC") {
        return None;
    }
    // UTC and Etc have the sign the other way round
    let sign = match bytes[3] {
        b'+' => '-',
        b'-' => '+',
        _ => return None,
    };
    let remainder = &name[4..];
    if !remainder.bytes().all(|b| b == b':' || b.is_ascii_digit()) {
        return None;
    }
    let remainder = remainder.trim_start_matches('0');
    let hours = match remainder.find(':') {
        Some(colon) => &remainder[..colon],
        None if remainder.len() <= 2 => remainder,
        None => &remainder[..remainder.len() - 2],
    };
    let mapped = if hours.is_empty() {
        "Etc/GMT+0".to_string()
    } else {
        format!("Etc/GMT{sign}{hours}")
    };
    let rules = known(&mapped)?;
    *name = mapped;
    Some(rules)
}

/// `ICUHelpers::GetTimeZone`: the zone of a name, which a case-insensitive match also finds. The name is the one the
/// zone has.
pub fn find_zone(name: &str) -> Result<Arc<Zone>> {
    let mut name = name.to_string();
    if let Some(rules) = normalized(&mut name) {
        return Ok(Arc::new(Zone {
            name,
            rules,
            disable_timestamptz_casts: false,
            calendar: "gregorian",
        }));
    }
    if let Some(found) = available().iter().find(|n| n.eq_ignore_ascii_case(&name))
        && let Some(rules) = known(found)
    {
        return Ok(Arc::new(Zone {
            name: found.clone(),
            rules,
            disable_timestamptz_casts: false,
            calendar: "gregorian",
        }));
    }
    let scores = available()
        .iter()
        .map(|candidate| (candidate.clone(), similarity_rating(candidate, &name)))
        .collect();
    Err(Error::new(
        ErrorKind::NotImplemented,
        format!(
            "Unknown TimeZone '{name}'!\n{}",
            candidates_message(&top_n_strings(scores), "Candidate time zones")
        ),
    ))
}

/// `TimeZone::TryCreateDefault`: the zone `TZ` names, else the one `/etc/localtime` points at, else UTC.
pub fn default_zone_name() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.strip_prefix(':').unwrap_or(&tz);
        if known(tz).is_some() {
            return tz.to_string();
        }
    }
    if let Ok(path) = std::fs::read_link("/etc/localtime") {
        let path = path.to_string_lossy();
        if let Some(pos) = path.find("zoneinfo/") {
            let name = &path[pos + 9..];
            if known(name).is_some() {
                return name.to_string();
            }
        }
    }
    "UTC".to_string()
}

/// `Calendar::GetAvailableTypes`.
pub const CALENDARS: &[&str] = &[
    "buddhist",
    "chinese",
    "coptic",
    "dangi",
    "ethiopic",
    "ethiopic-amete-alem",
    "gregorian",
    "hebrew",
    "indian",
    "islamic",
    "islamic-civil",
    "islamic-rgsa",
    "islamic-tbla",
    "islamic-umalqura",
    "iso8601",
    "japanese",
    "persian",
    "roc",
];

/// `SetICUCalendar`: the calendar of a name, which a case-insensitive match also finds.
pub fn find_calendar(name: &str) -> Result<&'static str> {
    if let Some(found) = CALENDARS.iter().find(|c| c.eq_ignore_ascii_case(name)) {
        return Ok(found);
    }
    let scores = CALENDARS
        .iter()
        .map(|c| (c.to_string(), similarity_rating(c, name)))
        .collect();
    Err(Error::new(
        ErrorKind::NotImplemented,
        format!(
            "Unknown Calendar '{name}'!\n{}",
            candidates_message(&top_n_strings(scores), "Candidate calendars")
        ),
    ))
}

const MICROS_PER_SEC: i64 = 1_000_000;
const MICROS_PER_MILLI: i64 = 1_000;

impl Zone {
    /// `TimeZone::GetOffset`: the offset from UTC in seconds (standard and daylight saving) at an instant in
    /// microseconds.
    pub fn offset_at(&self, micros: i64) -> i32 {
        let (raw, dst) = self.rules.offset(micros.div_euclid(MICROS_PER_MILLI));
        (raw + dst) / MILLIS_PER_SECOND as i32
    }

    /// Whether daylight saving time is in effect at an instant in microseconds.
    pub fn is_dst_at(&self, micros: i64) -> bool {
        self.rules.offset(micros.div_euclid(MICROS_PER_MILLI)).1 != 0
    }

    /// The local (wall clock) time of an instant, both in microseconds.
    pub fn local(&self, micros: i64) -> Option<i64> {
        micros.checked_add(i64::from(self.offset_at(micros)) * MICROS_PER_SEC)
    }

    /// `FieldCalendar::ComputeZoneOffset`: the offset in seconds of a local time in microseconds. A local time that
    /// occurs twice is the latter of the two, and one that does not exist has the offset from before the transition.
    pub fn local_offset(&self, local_micros: i64) -> i32 {
        let (raw, dst) = self.rules.offset_from_local(
            local_micros.div_euclid(MICROS_PER_MILLI),
            LocalOption::Former,
            LocalOption::Latter,
        );
        (raw + dst) / MILLIS_PER_SECOND as i32
    }

    /// `TimeZone::GetOffset` as the calendars call it: the standard and the daylight saving offset, in
    /// milliseconds, at an instant in milliseconds.
    pub fn offsets_millis(&self, millis: i64) -> (i32, i32) {
        self.rules.offset(millis)
    }

    /// `TimeZone::GetOffsetFromLocal(.., FORMER, LATTER)` as `FieldCalendar::ComputeZoneOffset` calls it: the
    /// standard and the daylight saving offset, in milliseconds, of a local time in milliseconds.
    pub fn local_offsets_millis(&self, local_millis: i64) -> (i32, i32) {
        self.rules
            .offset_from_local(local_millis, LocalOption::Former, LocalOption::Latter)
    }

    /// The instant of a local time, both in microseconds.
    pub fn instant(&self, local_micros: i64) -> Option<i64> {
        local_micros.checked_sub(i64::from(self.local_offset(local_micros)) * MICROS_PER_SEC)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // Not under Miri: the zones are unpacked with zstd, a C library, which Miri can't call.
    #[cfg_attr(miri, ignore)]
    fn zones_by_name() {
        assert_eq!(find_zone("America/New_York").unwrap().name, "America/New_York");
        assert_eq!(find_zone("america/new_york").unwrap().name, "America/New_York");
        assert_eq!(find_zone("UTC").unwrap().name, "UTC");
        // the sign of Etc is the other way round
        assert_eq!(find_zone("UTC+05:30").unwrap().name, "Etc/GMT-5");
        assert_eq!(find_zone("UTC-0800").unwrap().name, "Etc/GMT+8");
        assert_eq!(find_zone("UTC+00").unwrap().name, "Etc/GMT+0");
        assert_eq!(find_zone("ECT").unwrap().name, "ECT");
        assert_eq!(find_zone("GMT+18:00").unwrap().offset_at(0), 18 * 3_600);
        let error = find_zone("Nowhere/Land").unwrap_err();
        assert!(
            error.message.starts_with("Unknown TimeZone 'Nowhere/Land'!"),
            "{}",
            error.message
        );
    }

    #[test]
    fn calendars_by_name() {
        assert_eq!(find_calendar("Gregorian").unwrap(), "gregorian");
        assert!(
            find_calendar("gregorain")
                .unwrap_err()
                .message
                .contains("\"gregorian\"")
        );
    }

    #[test]
    // Not under Miri: the zones are unpacked with zstd, a C library, which Miri can't call.
    #[cfg_attr(miri, ignore)]
    fn the_zone_reaches_what_runs_inside() {
        assert!(current().is_none());
        let zone = find_zone("Asia/Tokyo").unwrap();
        with_zone(Some(zone), || assert_eq!(current().unwrap().name, "Asia/Tokyo"));
        assert!(current().is_none());
    }

    #[test]
    // Not under Miri: the zones are unpacked with zstd, a C library, which Miri can't call.
    #[cfg_attr(miri, ignore)]
    fn local_times_of_new_york() {
        let zone = find_zone("America/New_York").unwrap();
        let second = MICROS_PER_SEC;
        // 2021-03-14 07:00 UTC: from EST to EDT
        let spring = 1_615_705_200 * second;
        assert_eq!(zone.offset_at(spring), -4 * 3_600);
        assert_eq!(zone.offset_at(spring - 1), -5 * 3_600);
        // 02:30 that day does not exist and is read in EST: 07:30 UTC
        assert_eq!(zone.instant(1_615_689_000 * second), Some(1_615_707_000 * second));
        // 2021-11-07 01:30 occurs twice: the latter, in EST, is 06:30 UTC
        assert_eq!(zone.instant(1_636_248_600 * second), Some(1_636_266_600 * second));
        assert_eq!(zone.local(1_636_266_600 * second), Some(1_636_248_600 * second));
    }
}
