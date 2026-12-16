// Ported from cpp-baseline/extension/icu/datetime/timezone.cpp (SimpleTimeZone, OlsonTimeZone) and grego.cpp
// @ rust-port-baseline

//! The offsets of a zone: those of the database's transitions, and after the last of them, those of its recurring
//! daylight saving rule. Times are in milliseconds since 1970-01-01 UTC, offsets in milliseconds.

use super::data::{Rule, tz_data};

pub(super) const MILLIS_PER_SECOND: i64 = 1000;
const MILLIS_PER_HOUR: i64 = 3_600_000;
const MILLIS_PER_DAY: i64 = 86_400_000;
const JULIAN_1_CE: i64 = 1_721_426;
const JULIAN_1970_CE: i64 = 2_440_588;

/// How a local time that does not exist, or occurs twice, is resolved (`LocalOption`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalOption {
    Former,
    Latter,
}

// `Grego`: the proleptic Gregorian calendar, months from 0, extended years (0 is 1 BC)
fn is_leap_year(year: i32) -> bool {
    (year & 3) == 0 && (year % 100 != 0 || year % 400 == 0)
}

const MONTH_LENGTH: [i8; 24] = [
    31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31, 31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31,
];
const DAYS_BEFORE: [i16; 24] = [
    0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335,
];

fn month_length(year: i32, month: i8) -> i8 {
    MONTH_LENGTH[month as usize + if is_leap_year(year) { 12 } else { 0 }]
}

fn previous_month_length(year: i32, month: i8) -> i8 {
    if month > 0 { month_length(year, month - 1) } else { 31 }
}

fn days_before_month(year: i32, month: i32) -> i64 {
    i64::from(DAYS_BEFORE[month as usize + if is_leap_year(year) { 12 } else { 0 }])
}

/// `Grego::FieldsToDay`: the days since 1970-01-01 of a date.
pub(super) fn fields_to_day(year: i32, month: i32, dom: i32) -> i64 {
    let y = i64::from(year) - 1;
    let julian = 365 * y + y.div_euclid(4) + (JULIAN_1_CE - 3) + y.div_euclid(400) - y.div_euclid(100)
        + 2
        + days_before_month(year, month)
        + i64::from(dom);
    julian - JULIAN_1970_CE
}

/// `Grego::DayToFields`: year, month, day of month, day of week (Sunday is 1) of a day since 1970-01-01.
fn day_to_fields(day: i32) -> (i32, i8, i8, i8) {
    let day = i64::from(day) + JULIAN_1970_CE - JULIAN_1_CE;
    let (n400, remainder) = (day.div_euclid(146_097), day.rem_euclid(146_097));
    let (n100, remainder) = (remainder.div_euclid(36_524), remainder.rem_euclid(36_524));
    let (n4, remainder) = (remainder.div_euclid(1_461), remainder.rem_euclid(1_461));
    let (n1, remainder) = (remainder.div_euclid(365), remainder.rem_euclid(365));
    let mut year = 400 * n400 + 100 * n100 + 4 * n4 + n1;
    let mut doy = if n100 == 4 || n1 == 4 {
        365
    } else {
        year += 1;
        remainder
    };
    doy += 1;
    let year = year as i32;
    let mut weekday = (day + 1) % 7;
    weekday += if weekday < 0 { 8 } else { 1 };
    let leap = is_leap_year(year);
    let march1 = if leap { 60 } else { 59 };
    let correction = if doy > march1 { if leap { 1 } else { 2 } } else { 0 };
    let month = ((12 * (doy - 1 + correction) + 6) / 367) as i8;
    let dom = (doy - days_before_month(year, i32::from(month))) as i8;
    (year, month, dom, weekday as i8)
}

/// `Grego::TimeToFields`: the date fields and the milliseconds in the day of a time.
fn time_to_fields(millis: i64) -> Option<(i32, i8, i8, i8, i32)> {
    let day = millis.div_euclid(MILLIS_PER_DAY);
    let mid = millis.rem_euclid(MILLIS_PER_DAY) as i32;
    let day = i32::try_from(day).ok()?;
    let (year, month, dom, dow) = day_to_fields(day);
    Some((year, month, dom, dow, mid))
}

/// How the time of a rule is given (`TimeMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeMode {
    Wall,
    Standard,
    Utc,
}

/// How the day of a rule is chosen (`DayMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DayMode {
    Dom,
    DowInMonth,
    DowGeDom,
    DowLeDom,
}

/// One end of the daylight saving period (`Boundary`).
#[derive(Debug, Clone, Copy)]
struct Boundary {
    month: i8,
    day: i8,
    day_of_week: i8,
    time: i32,
    time_mode: TimeMode,
    day_mode: DayMode,
}

/// `SimpleTimeZone::DecodeRule`
fn decode_rule(month: i8, day: i8, day_of_week: i8, time: i32, time_mode: i8) -> Boundary {
    let time_mode = match time_mode {
        1 => TimeMode::Standard,
        2 => TimeMode::Utc,
        _ => TimeMode::Wall,
    };
    let (day, day_of_week, day_mode) = if day_of_week == 0 {
        (day, day_of_week, DayMode::Dom)
    } else if day_of_week > 0 {
        (day, day_of_week, DayMode::DowInMonth)
    } else if day > 0 {
        (day, -day_of_week, DayMode::DowGeDom)
    } else {
        (-day, -day_of_week, DayMode::DowLeDom)
    };
    Boundary {
        month,
        day,
        day_of_week,
        time,
        time_mode,
        day_mode,
    }
}

/// `SimpleTimeZone::CompareToRule`: 1 if the date is after the rule, 0 if on it, -1 if before.
#[allow(clippy::too_many_arguments)]
fn compare_to_rule(
    mut month: i8,
    month_len: i8,
    prev_month_len: i8,
    mut dom: i8,
    mut dow: i8,
    mut millis: i32,
    millis_delta: i32,
    rule: &Boundary,
) -> i32 {
    millis += millis_delta;
    while i64::from(millis) >= MILLIS_PER_DAY {
        millis -= MILLIS_PER_DAY as i32;
        dom += 1;
        dow = 1 + (dow % 7);
        if dom > month_len {
            dom = 1;
            month += 1;
        }
    }
    while millis < 0 {
        millis += MILLIS_PER_DAY as i32;
        dom -= 1;
        dow = 1 + ((dow + 5) % 7);
        if dom < 1 {
            dom = prev_month_len;
            month -= 1;
        }
    }
    if month < rule.month {
        return -1;
    } else if month > rule.month {
        return 1;
    }
    let rule_day = i32::from(rule.day.min(month_len));
    let (dom32, dow32, len, rule_dow) = (
        i32::from(dom),
        i32::from(dow),
        i32::from(month_len),
        i32::from(rule.day_of_week),
    );
    let rule_dom = match rule.day_mode {
        DayMode::Dom => rule_day,
        DayMode::DowInMonth => {
            if rule_day > 0 {
                1 + (rule_day - 1) * 7 + (7 + rule_dow - (dow32 - dom32 + 1)) % 7
            } else {
                len + (rule_day + 1) * 7 - (7 + (dow32 + len - dom32) - rule_dow) % 7
            }
        }
        DayMode::DowGeDom => rule_day + (49 + rule_dow - rule_day - dow32 + dom32) % 7,
        DayMode::DowLeDom => rule_day - (49 - rule_dow + rule_day + dow32 - dom32) % 7,
    };
    if dom32 < rule_dom {
        -1
    } else if dom32 > rule_dom {
        1
    } else if millis < rule.time {
        -1
    } else if millis > rule.time {
        1
    } else {
        0
    }
}

/// `SimpleTimeZone`: a fixed standard offset, and at most one recurring daylight saving rule.
#[derive(Debug, Clone)]
pub(super) struct SimpleZone {
    raw_offset: i32,
    daylight: Option<(i32, Boundary, Boundary)>,
}

impl SimpleZone {
    pub(super) fn fixed(raw_offset: i32) -> SimpleZone {
        SimpleZone {
            raw_offset,
            daylight: None,
        }
    }

    fn with_rule(raw_offset: i32, rule: &Rule) -> SimpleZone {
        let second = MILLIS_PER_SECOND as i32;
        let mut savings = rule.dst_savings * second;
        if savings == 0 {
            savings = MILLIS_PER_HOUR as i32;
        }
        let start = decode_rule(
            rule.start_month,
            rule.start_day,
            rule.start_day_of_week,
            rule.start_time * second,
            rule.start_time_mode,
        );
        let end = decode_rule(
            rule.end_month,
            rule.end_day,
            rule.end_day_of_week,
            rule.end_time * second,
            rule.end_time_mode,
        );
        SimpleZone {
            raw_offset,
            daylight: Some((savings, start, end)),
        }
    }

    /// `GetOffsetForFields`: the total offset at a local standard time.
    fn offset_for_fields(&self, year: i32, month: i8, dom: i8, dow: i8, millis: i32) -> i32 {
        let Some((savings, start, end)) = &self.daylight else {
            return self.raw_offset;
        };
        if year < 0 {
            return self.raw_offset;
        }
        let month_len = month_length(year, month);
        let prev_month_len = previous_month_length(year, month);
        let southern = start.month > end.month;
        let start_delta = if start.time_mode == TimeMode::Utc {
            -self.raw_offset
        } else {
            0
        };
        let start_compare = compare_to_rule(month, month_len, prev_month_len, dom, dow, millis, start_delta, start);
        let mut end_compare = 0;
        if southern != (start_compare >= 0) {
            let delta = match end.time_mode {
                TimeMode::Wall => *savings,
                TimeMode::Utc => -self.raw_offset,
                TimeMode::Standard => 0,
            };
            end_compare = compare_to_rule(month, month_len, prev_month_len, dom, dow, millis, delta, end);
        }
        // in the southern hemisphere the daylight saving time spans the end of the year
        let daylight = if southern {
            start_compare >= 0 || end_compare < 0
        } else {
            start_compare >= 0 && end_compare < 0
        };
        if daylight {
            self.raw_offset + savings
        } else {
            self.raw_offset
        }
    }

    fn offset(&self, millis: i64) -> (i32, i32) {
        let Some((year, month, dom, dow, mid)) = time_to_fields(millis + i64::from(self.raw_offset)) else {
            return (self.raw_offset, 0);
        };
        (
            self.raw_offset,
            self.offset_for_fields(year, month, dom, dow, mid) - self.raw_offset,
        )
    }

    fn offset_from_local(&self, millis: i64, non_existing: LocalOption, duplicated: LocalOption) -> (i32, i32) {
        let Some((year, month, dom, dow, mid)) = time_to_fields(millis) else {
            return (self.raw_offset, 0);
        };
        let dst = self.offset_for_fields(year, month, dom, dow, mid) - self.raw_offset;
        let recalculate = if dst > 0 {
            non_existing == LocalOption::Former
        } else {
            duplicated == LocalOption::Former
        };
        let Some((savings, ..)) = &self.daylight else {
            return (self.raw_offset, dst);
        };
        if !recalculate {
            return (self.raw_offset, dst);
        }
        let Some((year, month, dom, dow, mid)) = time_to_fields(millis - i64::from(*savings)) else {
            return (self.raw_offset, dst);
        };
        (
            self.raw_offset,
            self.offset_for_fields(year, month, dom, dow, mid) - self.raw_offset,
        )
    }
}

/// The rules of a zone: a fixed offset (`GMT+hh:mm`), or the data of the database (`OlsonTimeZone`).
#[derive(Debug, Clone)]
pub(super) enum ZoneRules {
    Simple(SimpleZone),
    Olson {
        data_index: usize,
        /// the rule after the last transition, and the first time it applies
        final_zone: Option<(SimpleZone, i64)>,
    },
}

impl ZoneRules {
    pub(super) fn olson(data_index: usize) -> ZoneRules {
        let tz = tz_data();
        let data = &tz.zone_data[data_index];
        let final_zone = (data.final_rule >= 0).then(|| {
            let zone = SimpleZone::with_rule(
                data.final_raw * MILLIS_PER_SECOND as i32,
                &tz.rules[data.final_rule as usize],
            );
            (zone, fields_to_day(data.final_year, 0, 1) * MILLIS_PER_DAY)
        });
        ZoneRules::Olson { data_index, final_zone }
    }

    /// `GetOffset`: the standard and the daylight saving offset at an instant.
    pub(super) fn offset(&self, millis: i64) -> (i32, i32) {
        match self {
            ZoneRules::Simple(zone) => zone.offset(millis),
            ZoneRules::Olson {
                final_zone: Some((zone, start)),
                ..
            } if millis >= *start => zone.offset(millis),
            ZoneRules::Olson { data_index, .. } => {
                historical_offset(*data_index, millis, false, LocalOption::Former, LocalOption::Latter)
            }
        }
    }

    /// `GetOffsetFromLocal`: the offsets at a local time.
    pub(super) fn offset_from_local(
        &self,
        millis: i64,
        non_existing: LocalOption,
        duplicated: LocalOption,
    ) -> (i32, i32) {
        match self {
            ZoneRules::Simple(zone) => zone.offset_from_local(millis, non_existing, duplicated),
            ZoneRules::Olson {
                final_zone: Some((zone, start)),
                ..
            } if millis >= *start => zone.offset_from_local(millis, non_existing, duplicated),
            ZoneRules::Olson { data_index, .. } => {
                historical_offset(*data_index, millis, true, non_existing, duplicated)
            }
        }
    }
}

/// `OlsonTimeZone::GetHistoricalOffset`: the offsets at an instant, or a local time, from the transitions.
fn historical_offset(
    data_index: usize,
    millis: i64,
    local: bool,
    non_existing: LocalOption,
    duplicated: LocalOption,
) -> (i32, i32) {
    const MAX_OFFSET_SECONDS: i64 = 86_400;
    let data = &tz_data().zone_data[data_index];
    let offsets_at = |index: isize| {
        let type_index = if index >= 0 {
            data.type_map[index as usize] as usize
        } else {
            0
        };
        data.type_offsets[type_index]
    };
    let count = data.transitions.len() as isize;
    let mut index: isize = -1;
    if count > 0 {
        let sec = millis.div_euclid(MILLIS_PER_SECOND);
        if local || sec >= data.transitions[0] {
            index = count - 1;
            while index >= 0 {
                let mut transition = data.transitions[index as usize];
                if local && sec >= transition - MAX_OFFSET_SECONDS {
                    let (before_raw, before_dst) = offsets_at(index - 1);
                    let (after_raw, after_dst) = offsets_at(index);
                    let offset_before = i64::from(before_raw + before_dst);
                    let offset_after = i64::from(after_raw + after_dst);
                    if offset_after - offset_before >= 0 {
                        transition += if non_existing == LocalOption::Latter {
                            offset_before
                        } else {
                            offset_after
                        };
                    } else {
                        transition += if duplicated == LocalOption::Former {
                            offset_before
                        } else {
                            offset_after
                        };
                    }
                }
                if sec >= transition {
                    break;
                }
                index -= 1;
            }
        }
    }
    let (raw, dst) = offsets_at(index);
    let second = MILLIS_PER_SECOND as i32;
    (raw * second, dst * second)
}

/// `TryParseCustomOffset`: the offset in milliseconds of `GMT[+-]hh[:mm[:ss]]`.
pub(super) fn custom_offset(id: &str) -> Option<i32> {
    let bytes = id.as_bytes();
    if bytes.len() < 5 || !id[..3].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let sign = match bytes[3] {
        b'-' => -1,
        b'+' => 1,
        _ => return None,
    };
    let read_number = |pos: &mut usize| -> Option<(i32, usize)> {
        let start = *pos;
        let mut value = 0i32;
        while *pos < bytes.len() && bytes[*pos].is_ascii_digit() {
            value = value * 10 + i32::from(bytes[*pos] - b'0');
            *pos += 1;
            if *pos - start > 6 {
                return Some((value, 0));
            }
        }
        Some((value, *pos - start))
    };
    let mut pos = 4;
    let (mut hour, digits) = read_number(&mut pos)?;
    let (mut minute, mut second) = (0, 0);
    if pos == bytes.len() {
        match digits {
            1 | 2 => {}
            3 | 4 => {
                minute = hour % 100;
                hour /= 100;
            }
            5 | 6 => {
                second = hour % 100;
                minute = (hour / 100) % 100;
                hour /= 10_000;
            }
            _ => return None,
        }
    } else {
        if !(1..=2).contains(&digits) || bytes[pos] != b':' {
            return None;
        }
        pos += 1;
        let (m, n) = read_number(&mut pos)?;
        if n != 2 {
            return None;
        }
        minute = m;
        if pos < bytes.len() {
            if bytes[pos] != b':' {
                return None;
            }
            pos += 1;
            let (s, n) = read_number(&mut pos)?;
            if n != 2 || pos < bytes.len() {
                return None;
            }
            second = s;
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(sign * ((hour * 60 + minute) * 60 + second) * MILLIS_PER_SECOND as i32)
}
