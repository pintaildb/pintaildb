// Ported from cpp-baseline/extension/icu/icu-datefunc.cpp, icu-datepart.cpp, icu-datetrunc.cpp, icu-datesub.cpp,
// icu-dateadd.cpp, icu-makedate.cpp, icu-strptime.cpp and icu-timezone.cpp @ rust-port-baseline

//! The functions of TIMESTAMPTZ in a calendar other than the Gregorian one (`SET Calendar`): what the C++ does with
//! its `Calendar` for every calendar, the functions here do for the others. The Gregorian calendar keeps the faster
//! arithmetic of [`super::functions`], which gives the same results.

use super::Zone;
use super::calendar::{self, Calendar, Field, MONDAY, SUNDAY};
use crate::function::dates::Part;
use pintaildb_common::types::{Date, DatePart, Interval, MICROS_PER_SEC};
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

pub type Cal = Box<dyn Calendar>;

const MICROS_PER_MSEC: i64 = 1000;
const MICROS_PER_MINUTE: i64 = 60 * MICROS_PER_SEC;
const MICROS_PER_HOUR: i64 = 60 * MICROS_PER_MINUTE;
const MICROS_PER_DAY: i64 = 24 * MICROS_PER_HOUR;

/// The calendar of the session's `Calendar` setting in a zone, or `None` for the Gregorian one.
pub fn calendar_of(zone: &Zone) -> Option<Cal> {
    if zone.calendar.is_empty() || zone.calendar.eq_ignore_ascii_case("gregorian") {
        return None;
    }
    calendar::create(zone.calendar, Arc::new(zone.clone()))
}

/// The calendar named `calendar` in a zone that does not carry it (a zone a function names).
pub fn calendar_in(zone: &Zone, calendar: &str) -> Option<Cal> {
    let mut with = zone.clone();
    with.calendar = super::find_calendar(calendar).unwrap_or("gregorian");
    calendar_of(&with)
}

fn is_finite(value: i64) -> bool {
    value != i64::MAX && value != -i64::MAX
}

fn overflow() -> Error {
    Error::new(ErrorKind::Conversion, "ICU date overflows timestamp range")
}

/// `TZCalendar::SupportsIntervals`: whether the months of a year fit those of an INTERVAL.
pub fn check_intervals(cal: &Cal) -> Result<()> {
    if cal.maximum(Field::Month) < 12 {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::NotImplemented,
            "INTERVALs do not work with 13 month calendars. Try using DATE_DIFF instead.",
        ))
    }
}

/// `ICUDateFunc::SetTime`: sets the calendar to the millisecond of an instant; the microseconds after it.
pub fn set_time(cal: &mut Cal, instant: i64) -> i64 {
    let (mut millis, mut micros) = (instant / MICROS_PER_MSEC, instant % MICROS_PER_MSEC);
    if micros < 0 {
        millis -= 1;
        micros += MICROS_PER_MSEC;
    }
    cal.set_time(millis);
    micros
}

/// `ICUDateFunc::ExtractField`
pub fn extract(cal: &mut Cal, field: Field) -> Result<i32> {
    let value = cal.get(field);
    if cal.has_failed() {
        return Err(Error::new(ErrorKind::Conversion, "Unable to extract calendar part"));
    }
    Ok(value)
}

/// `ICUDateFunc::TryGetTime`
fn try_time(cal: &mut Cal, micros: i64) -> Option<i64> {
    let millis = cal.time();
    if cal.has_failed() {
        return None;
    }
    millis
        .checked_mul(MICROS_PER_MSEC)
        .and_then(|v| v.checked_add(micros))
        .filter(|v| is_finite(*v))
}

/// `ICUDateFunc::GetTime`
pub fn time(cal: &mut Cal, micros: i64) -> Result<i64> {
    try_time(cal, micros).ok_or_else(overflow)
}

/// `ICUDateFunc::GetTimeUnsafe`
fn time_unsafe(cal: &mut Cal, micros: i64) -> Result<i64> {
    let millis = cal.time();
    if cal.has_failed() {
        return Err(Error::new(ErrorKind::Internal, "Unable to get calendar time."));
    }
    millis
        .checked_mul(MICROS_PER_MSEC)
        .and_then(|v| v.checked_add(micros))
        .ok_or_else(|| {
            Error::new(
                ErrorKind::OutOfRange,
                "Unable to get calendar time: timestamp out of range",
            )
        })
}

/// `ICUDateFunc::SubtractField`: how often `field` is incremented from the calendar's time to reach `end`.
fn subtract_field(cal: &mut Cal, field: Field, end: i64) -> Result<i32> {
    let difference = cal.field_difference(end / MICROS_PER_MSEC, field);
    if cal.has_failed() {
        return Err(Error::new(ErrorKind::Conversion, "Unable to subtract calendar part"));
    }
    Ok(difference)
}

fn iso_weeks(cal: &mut Cal) {
    cal.set_first_day_of_week(MONDAY);
    cal.set_minimal_days_in_first_week(4);
}

/// `ICUDatePart`'s adapters: a part of an instant; `None` for an infinity.
pub(crate) fn part_of(cal: &mut Cal, part: DatePart, instant: i64) -> Result<Option<Part>> {
    if !is_finite(instant) {
        return Ok(None);
    }
    let micros = set_time(cal, instant);
    let year = |cal: &mut Cal| extract(cal, Field::Year).map(i64::from);
    let signed = |cal: &mut Cal, per: i64| -> Result<i64> {
        let era = extract(cal, Field::Era)?;
        let n = (year(cal)? - 1) / per + 1;
        Ok(if era > 0 { n } else { -n })
    };
    let millisecond = |cal: &mut Cal| -> Result<i64> {
        Ok(i64::from(extract(cal, Field::Second)?) * 1000 + i64::from(extract(cal, Field::Millisecond)?))
    };
    let zone = |cal: &mut Cal| -> Result<i64> {
        Ok((i64::from(extract(cal, Field::ZoneOffset)?) + i64::from(extract(cal, Field::DstOffset)?)) / 1000)
    };
    Ok(Some(match part {
        DatePart::Era => Part::Integer(extract(cal, Field::Era)?.into()),
        DatePart::Year => Part::Integer(year(cal)?),
        DatePart::Decade => Part::Integer(year(cal)? / 10),
        DatePart::Century => Part::Integer(signed(cal, 100)?),
        DatePart::Millennium => Part::Integer(signed(cal, 1000)?),
        DatePart::Month => Part::Integer(i64::from(extract(cal, Field::Month)?) + 1),
        DatePart::Quarter => Part::Integer(i64::from(extract(cal, Field::Month)?) / 3 + 1),
        DatePart::Day => Part::Integer(extract(cal, Field::Date)?.into()),
        DatePart::Dow => Part::Integer(i64::from(extract(cal, Field::DayOfWeek)? - SUNDAY)),
        DatePart::IsoDow => Part::Integer(i64::from(1 + (extract(cal, Field::DayOfWeek)? + 7 - MONDAY) % 7)),
        DatePart::Week => {
            iso_weeks(cal);
            Part::Integer(extract(cal, Field::WeekOfYear)?.into())
        }
        DatePart::IsoYear => {
            iso_weeks(cal);
            Part::Integer(extract(cal, Field::YearWoy)?.into())
        }
        DatePart::YearWeek => {
            iso_weeks(cal);
            let iyyy = i64::from(extract(cal, Field::YearWoy)?);
            let ww = i64::from(extract(cal, Field::WeekOfYear)?);
            Part::Integer(iyyy * 100 + if iyyy > 0 { ww } else { -ww })
        }
        DatePart::Doy => Part::Integer(extract(cal, Field::DayOfYear)?.into()),
        DatePart::Hour => Part::Integer(extract(cal, Field::HourOfDay)?.into()),
        DatePart::Minute => Part::Integer(extract(cal, Field::Minute)?.into()),
        DatePart::Second => Part::Integer(extract(cal, Field::Second)?.into()),
        DatePart::Milliseconds => Part::Integer(millisecond(cal)?),
        DatePart::Microseconds => Part::Integer(millisecond(cal)? * 1000 + micros),
        DatePart::Epoch => Part::Double(cal.time() as f64 / 1000.0 + micros as f64 / MICROS_PER_SEC as f64),
        DatePart::Timezone => Part::Integer(zone(cal)?),
        DatePart::TimezoneHour => Part::Integer(zone(cal)? / 3600),
        DatePart::TimezoneMinute => Part::Integer(zone(cal)? % 3600 / 60),
        DatePart::JulianDay => {
            let days = i64::from(extract(cal, Field::JulianDay)?);
            let mut fraction = i64::from(extract(cal, Field::HourOfDay)?) * 60;
            fraction += i64::from(extract(cal, Field::Minute)?);
            fraction *= MICROS_PER_MINUTE;
            fraction += millisecond(cal)? * 1000 + micros;
            Part::Double(fraction as f64 / MICROS_PER_DAY as f64 + days as f64)
        }
    }))
}

/// `ICUDateTrunc::PreserveOffsets`
fn preserve_offsets(cal: &mut Cal) -> Result<()> {
    let zone = extract(cal, Field::ZoneOffset)?;
    let dst = extract(cal, Field::DstOffset)?;
    cal.set(Field::ZoneOffset, zone);
    cal.set(Field::DstOffset, dst);
    Ok(())
}

/// `ICUDateFunc::TruncationFactory`: clears the fields of the calendar below `part`, and the microseconds.
pub fn truncate_fields(cal: &mut Cal, part: DatePart, micros: &mut i64) -> Result<()> {
    fn minute(cal: &mut Cal, micros: &mut i64) {
        *micros = 0;
        cal.set(Field::Millisecond, 0);
        cal.set(Field::Second, 0);
    }
    fn day(cal: &mut Cal, micros: &mut i64) {
        minute(cal, micros);
        cal.set(Field::Minute, 0);
        cal.set(Field::HourOfDay, 0);
    }
    fn week(cal: &mut Cal, micros: &mut i64) {
        iso_weeks(cal);
        day(cal, micros);
        cal.set(Field::DayOfWeek, MONDAY);
    }
    fn month(cal: &mut Cal, micros: &mut i64) {
        day(cal, micros);
        cal.set(Field::Date, 1);
    }
    fn year(cal: &mut Cal, micros: &mut i64) {
        month(cal, micros);
        cal.set(Field::Month, 0);
    }
    let years = |cal: &mut Cal, micros: &mut i64, per: i32| -> Result<()> {
        year(cal, micros);
        let y = extract(cal, Field::Year)? / per;
        cal.set(Field::Year, y * per);
        Ok(())
    };
    match part {
        DatePart::Era => {
            year(cal, micros);
            let era = extract(cal, Field::Era)?;
            cal.set(Field::Year, 0);
            cal.set(Field::Era, era);
        }
        DatePart::Millennium => years(cal, micros, 1000)?,
        DatePart::Century => years(cal, micros, 100)?,
        DatePart::Decade => years(cal, micros, 10)?,
        DatePart::Year => year(cal, micros),
        DatePart::Quarter => {
            month(cal, micros);
            let mm = extract(cal, Field::Month)?;
            cal.set(Field::Month, (mm / 3) * 3);
        }
        DatePart::Month => month(cal, micros),
        DatePart::Week | DatePart::YearWeek => week(cal, micros),
        DatePart::IsoYear => {
            week(cal, micros);
            cal.set(Field::WeekOfYear, 1);
        }
        DatePart::Day | DatePart::Dow | DatePart::IsoDow | DatePart::Doy | DatePart::JulianDay => day(cal, micros),
        DatePart::Hour => {
            minute(cal, micros);
            cal.set(Field::Minute, 0);
        }
        DatePart::Minute => {
            preserve_offsets(cal)?;
            minute(cal, micros);
        }
        DatePart::Second | DatePart::Epoch => {
            preserve_offsets(cal)?;
            *micros = 0;
            cal.set(Field::Millisecond, 0);
        }
        DatePart::Milliseconds => {
            preserve_offsets(cal)?;
            *micros = 0;
        }
        DatePart::Microseconds => preserve_offsets(cal)?,
        _ => {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "Specifier type not implemented for ICU DATETRUNC",
            ));
        }
    }
    Ok(())
}

/// `ICUDateTrunc`: the start of the part an instant is in.
pub fn truncate(cal: &mut Cal, part: DatePart, instant: i64) -> Result<i64> {
    if !is_finite(instant) {
        return Ok(instant);
    }
    let mut micros = set_time(cal, instant);
    truncate_fields(cal, part, &mut micros)?;
    time_unsafe(cal, micros)
}

/// `ICUCalendarSub::SubtractFactory`: the parts between two instants, without truncating them first.
pub fn subtract_part(cal: &mut Cal, part: DatePart, start: i64, end: i64) -> Result<i64> {
    let units = |per: i64| -> i64 {
        match end.checked_sub(start) {
            Some(delta) => delta / per,
            None => ((i128::from(end) - i128::from(start)) / i128::from(per)) as i64,
        }
    };
    let field = |cal: &mut Cal, field: Field| -> Result<i64> {
        set_time(cal, start);
        subtract_field(cal, field, end).map(i64::from)
    };
    Ok(match part {
        DatePart::Millennium => field(cal, Field::Year)? / 1000,
        DatePart::Century => field(cal, Field::Year)? / 100,
        DatePart::Decade => field(cal, Field::Year)? / 10,
        DatePart::Year => field(cal, Field::Year)?,
        DatePart::Quarter => field(cal, Field::Month)? / 3,
        DatePart::Month => field(cal, Field::Month)?,
        DatePart::Week | DatePart::YearWeek => {
            iso_weeks(cal);
            field(cal, Field::WeekOfYear)?
        }
        DatePart::IsoYear => {
            iso_weeks(cal);
            field(cal, Field::YearWoy)?
        }
        DatePart::Day | DatePart::Dow | DatePart::IsoDow | DatePart::Doy | DatePart::JulianDay => {
            field(cal, Field::Date)?
        }
        DatePart::Hour => field(cal, Field::HourOfDay)?,
        DatePart::Minute => units(MICROS_PER_MINUTE),
        DatePart::Second | DatePart::Epoch => units(MICROS_PER_SEC),
        DatePart::Milliseconds => units(MICROS_PER_MSEC),
        DatePart::Microseconds => end.checked_sub(start).ok_or_else(|| {
            Error::new(
                ErrorKind::OutOfRange,
                format!("Overflow in subtraction of INT64 ({end} - {start})!"),
            )
        })?,
        DatePart::Era => field(cal, Field::Era)?,
        _ => {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "Specifier type not implemented for ICU subtraction",
            ));
        }
    })
}

/// `ICUDateDiff`: the boundaries of `part` between two instants, which are truncated to it first.
pub fn diff_part(cal: &mut Cal, part: DatePart, start: i64, end: i64) -> Result<i64> {
    if part == DatePart::Era {
        set_time(cal, start);
        let start_era = extract(cal, Field::Era)?;
        set_time(cal, end);
        return Ok(i64::from(extract(cal, Field::Era)?) - i64::from(start_era));
    }
    // the days are counted, as the first moments of two days can be less than a day apart where one has no midnight;
    // weeks are seven of them, without anchors
    let days = matches!(
        part,
        DatePart::Day | DatePart::Dow | DatePart::IsoDow | DatePart::Doy | DatePart::JulianDay | DatePart::Week
    );
    if days {
        set_time(cal, start);
        let first = extract(cal, Field::JulianDay)?;
        set_time(cal, end);
        let days = i64::from(extract(cal, Field::JulianDay)?) - i64::from(first);
        return Ok(if part == DatePart::Week { days / 7 } else { days });
    }
    let mut truncated = |instant: i64| -> Result<i64> {
        let mut micros = set_time(cal, instant);
        truncate_fields(cal, part, &mut micros)?;
        time_unsafe(cal, micros)
    };
    let (start, end) = (truncated(start)?, truncated(end)?);
    subtract_part(cal, part, start, end)
}

/// `ICUCalendarAdd::Operation`: an interval added to an instant.
pub fn add(cal: &mut Cal, instant: i64, interval: Interval) -> Result<i64> {
    if !is_finite(instant) {
        return Ok(instant);
    }
    let (mut millis, mut micros) = (instant / MICROS_PER_MSEC, instant % MICROS_PER_MSEC);
    // the microseconds are moved by hand, as the calendar holds milliseconds
    micros += interval.micros % MICROS_PER_MSEC;
    if micros >= MICROS_PER_MSEC {
        micros -= MICROS_PER_MSEC;
        millis += 1;
    } else if micros < 0 {
        micros += MICROS_PER_MSEC;
        millis -= 1;
    }
    cal.set_time(millis);
    let mut rest = interval.micros / MICROS_PER_MSEC;
    let ms = (rest % 1000) as i32;
    rest /= 1000;
    let s = (rest % 60) as i32;
    rest /= 60;
    let m = (rest % 60) as i32;
    let hours = rest / 60;
    let add_hours = |cal: &mut Cal| {
        let mut hours = hours;
        while hours > 0 {
            let step = hours.min(i64::from(i32::MAX));
            cal.add(Field::Hour, step as i32);
            hours -= step;
        }
        while hours < 0 {
            let step = hours.max(i64::from(i32::MIN));
            cal.add(Field::Hour, step as i32);
            hours -= step;
        }
    };
    if interval.months < 0 || interval.days < 0 || interval.micros < 0 {
        cal.add(Field::Millisecond, ms);
        cal.add(Field::Second, s);
        cal.add(Field::Minute, m);
        add_hours(cal);
        cal.add(Field::Month, interval.months);
        cal.add(Field::Date, interval.days);
    } else {
        cal.add(Field::Month, interval.months);
        cal.add(Field::Date, interval.days);
        add_hours(cal);
        cal.add(Field::Minute, m);
        cal.add(Field::Second, s);
        cal.add(Field::Millisecond, ms);
    }
    time(cal, micros)
}

/// The time of day of differences in hours, minutes, seconds and milliseconds, as `Time::FromTime` adds them.
fn time_of(hours: i32, minutes: i32, seconds: i32, micros: i32) -> i64 {
    ((i64::from(hours) * 60 + i64::from(minutes)) * 60 + i64::from(seconds)) * MICROS_PER_SEC + i64::from(micros)
}

/// `ICUCalendarSub::Operation` (`months` false) and the `ICUCalendarAge` of other calendars (`months` true): the
/// interval between two instants.
pub fn between(cal: &mut Cal, end: i64, start: i64, months: bool) -> Result<Interval> {
    if !is_finite(end) || !is_finite(start) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Cannot subtract infinite timestamps",
        ));
    }
    if start > end {
        let negated = between(cal, start, end, months)?;
        return Ok(Interval {
            months: -negated.months,
            days: -negated.days,
            micros: -negated.micros,
        });
    }
    let start_micros = set_time(cal, start);
    let (mut end, mut end_micros) = (end, end % MICROS_PER_MSEC);
    // borrow a millisecond of the end when its microseconds are before those of the start
    if start_micros > end_micros {
        end -= MICROS_PER_MSEC;
        end_micros += MICROS_PER_MSEC;
    }
    let months = if months {
        subtract_field(cal, Field::Month, end)?
    } else {
        0
    };
    let days = subtract_field(cal, Field::Date, end)?;
    let hours = subtract_field(cal, Field::HourOfDay, end)?;
    let minutes = subtract_field(cal, Field::Minute, end)?;
    let seconds = subtract_field(cal, Field::Second, end)?;
    let ms = subtract_field(cal, Field::Millisecond, end)?;
    let micros = (i64::from(ms) * MICROS_PER_MSEC + (end_micros - start_micros)) as i32;
    Ok(Interval {
        months,
        days,
        micros: time_of(hours, minutes, seconds, micros),
    })
}

/// `ICUDateFunc::CurrentMidnight`: the start of the day of an instant.
pub fn midnight(cal: &mut Cal, instant: i64) -> Result<i64> {
    let mut micros = set_time(cal, instant);
    truncate_fields(cal, DatePart::Day, &mut micros)?;
    time(cal, 0)
}

/// `ICUHelpers::GetComponents`: the fields of an instant with the extended year, and its offset in seconds.
pub struct Components {
    pub year: i32,
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
    pub micros: i32,
    pub offset: i32,
}

pub fn components(cal: &mut Cal, instant: i64) -> Result<Components> {
    let micros = set_time(cal, instant);
    Ok(Components {
        year: extract(cal, Field::ExtendedYear)?,
        month: extract(cal, Field::Month)? + 1,
        day: extract(cal, Field::Date)?,
        hour: extract(cal, Field::HourOfDay)?,
        minute: extract(cal, Field::Minute)?,
        second: extract(cal, Field::Second)?,
        micros: (i64::from(extract(cal, Field::Millisecond)?) * MICROS_PER_MSEC + micros) as i32,
        offset: (extract(cal, Field::ZoneOffset)? + extract(cal, Field::DstOffset)?) / 1000,
    })
}

/// `ICUFromNaiveTimestamp::TryOperation`: the instant of a local time whose Gregorian fields are set in the
/// calendar; `None` when it is out of range.
pub fn from_naive(cal: &mut Cal, naive: i64) -> Option<i64> {
    if !is_finite(naive) {
        return Some(naive);
    }
    let (days, time) = (naive.div_euclid(MICROS_PER_DAY), naive.rem_euclid(MICROS_PER_DAY));
    let (year, month, day) = Date(days as i32).to_ymd();
    let frac = time % MICROS_PER_SEC;
    cal.set(Field::Year, year);
    cal.set(Field::Month, month - 1);
    cal.set(Field::Date, day);
    cal.set(Field::HourOfDay, (time / MICROS_PER_HOUR) as i32);
    cal.set(Field::Minute, (time / MICROS_PER_MINUTE % 60) as i32);
    cal.set(Field::Second, (time / MICROS_PER_SEC % 60) as i32);
    cal.set(Field::Millisecond, (frac / MICROS_PER_MSEC) as i32);
    try_time(cal, frac % MICROS_PER_MSEC)
}

/// The era's year as a Gregorian one, as `ICUToNaiveTimestamp` and `ICUMakeDate` read the fields.
fn local_date(cal: &mut Cal) -> Result<Option<Date>> {
    let era = extract(cal, Field::Era)?;
    let year = extract(cal, Field::Year)?;
    let month = extract(cal, Field::Month)? + 1;
    let day = extract(cal, Field::Date)?;
    let year = if era != 0 { year } else { 1 - year };
    Ok(Date::from_ymd(year, month, day))
}

/// `ICUToNaiveTimestamp::TryOperation`: the local time of an instant, the fields of the calendar read as
/// Gregorian ones.
pub fn to_naive(cal: &mut Cal, instant: i64) -> Result<std::result::Result<i64, &'static str>> {
    if !is_finite(instant) {
        return Ok(Ok(instant));
    }
    let micros = set_time(cal, instant);
    let Some(date) = local_date(cal)? else {
        return Ok(Err("Unable to convert TIMESTAMPTZ to local date"));
    };
    let hours = extract(cal, Field::HourOfDay)?;
    let minutes = extract(cal, Field::Minute)?;
    let seconds = extract(cal, Field::Second)?;
    let millis = extract(cal, Field::Millisecond)?;
    let time = time_of(
        hours,
        minutes,
        seconds,
        (micros + i64::from(millis) * MICROS_PER_MSEC) as i32,
    );
    Ok(i64::from(date.0)
        .checked_mul(MICROS_PER_DAY)
        .and_then(|v| v.checked_add(time))
        .filter(|v| is_finite(*v))
        .ok_or("Unable to convert TIMESTAMPTZ to local TIMESTAMP"))
}

/// `ICUMakeDate::Operation`: the date of an instant, the fields of the calendar read as Gregorian ones.
pub fn to_date(cal: &mut Cal, instant: i64) -> Result<i32> {
    if !is_finite(instant) {
        return Ok(if instant > 0 {
            Date::INFINITY.0
        } else {
            Date::NINFINITY.0
        });
    }
    set_time(cal, instant);
    local_date(cal)?
        .map(|d| d.0)
        .ok_or_else(|| Error::new(ErrorKind::Conversion, "Unable to convert TIMESTAMPTZ to DATE"))
}

/// `ICUDatePart::MakeLastDay`: midnight of the last day of the month of an instant, as an epoch date.
pub fn last_day(cal: &mut Cal, instant: i64) -> Result<i32> {
    set_time(cal, instant);
    cal.set(Field::Millisecond, 0);
    cal.set(Field::Second, 0);
    cal.set(Field::Minute, 0);
    cal.set(Field::HourOfDay, 0);
    let dd = cal.actual_maximum(Field::Date);
    if cal.has_failed() {
        return Err(Error::new(ErrorKind::Internal, "Unable to extract last day."));
    }
    cal.set(Field::Date, dd);
    let mut millis = cal.time();
    millis += i64::from(extract(cal, Field::ZoneOffset)?);
    millis += i64::from(extract(cal, Field::DstOffset)?);
    Ok((millis / 1000).div_euclid(86_400) as i32)
}

/// The fields `ICUMakeTimestampTZFunc::Operation` sets: year, month (from 0), day, hour, minute, second,
/// millisecond, and the microseconds past the millisecond.
pub struct MakeFields {
    pub year: i32,
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
    pub millis: i32,
    pub micros: i64,
}

/// The arguments of `make_timestamptz` as the fields of a calendar, with the casts and the overflow check of
/// `ICUMakeTimestampTZFunc::Operation` (`Cast::Operation`, `SubtractOperatorOverflowCheck`).
pub fn make_fields(parts: [i64; 5], seconds: f64) -> Result<MakeFields> {
    let [yyyy, mm, dd, hr, mn] = parts;
    let int = |v: i64| {
        i32::try_from(v).map_err(|_| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Type INT64 with value {v} can't be cast because the value is out of range for the destination type INT32"),
            )
        })
    };
    // a negative year counts from 1 BC; `AddOperator` cannot overflow here
    let year = int(yyyy + i64::from(yyyy < 0))?;
    let month = int(mm.checked_sub(1).ok_or_else(|| {
        Error::new(
            ErrorKind::OutOfRange,
            format!("Overflow in subtraction of INT64 ({mm} - 1)!"),
        )
    })?)?;
    let (day, hour, minute) = (int(dd)?, int(hr)?, int(mn)?);
    if !(seconds > f64::from(i32::MIN) - 1.0 && seconds < f64::from(i32::MAX) + 1.0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Type DOUBLE with value {seconds} can't be cast because the value is out of range for the destination type INT32"
            ),
        ));
    }
    let second = seconds as i32;
    let fraction = (seconds - f64::from(second)) * 1000.0;
    let millis = fraction as i32;
    let micros = ((fraction - f64::from(millis)) * 1000.0).round() as i64;
    Ok(MakeFields {
        year,
        month,
        day,
        hour,
        minute,
        second,
        millis,
        micros,
    })
}

/// `ICUMakeTimestampTZFunc::Operation`: the instant of fields of the calendar.
pub fn make(cal: &mut Cal, parts: [i64; 5], seconds: f64) -> Result<i64> {
    let MakeFields {
        year,
        month,
        day,
        hour,
        minute,
        second: secs,
        millis,
        micros,
    } = make_fields(parts, seconds)?;
    // no month this far off is in the range of TIMESTAMPTZ, about 294 thousand years before and after 1970: a calendar
    // that counts new moons does not find it either
    if month.unsigned_abs() > 13 * 600_000 {
        return Err(Error::new(ErrorKind::OutOfRange, "Timestamp out of range"));
    }
    cal.set(Field::Year, year);
    cal.set(Field::Month, month);
    cal.set(Field::Date, day);
    cal.set(Field::HourOfDay, hour);
    cal.set(Field::Minute, minute);
    cal.set(Field::Second, secs);
    cal.set(Field::Millisecond, millis);
    time(cal, micros)
}

/// The offset in seconds of the zone at the calendar's time, as `ICUTimeBucket::FormerOccurrence` reads it.
pub fn offset_at(cal: &mut Cal, instant: i64) -> Result<i64> {
    set_time(cal, instant);
    Ok(i64::from(extract(cal, Field::ZoneOffset)?) + i64::from(extract(cal, Field::DstOffset)?))
}

/// [`pintaildb_common::timezone::CalendarFields`]: the fields of an instant for formatting it, `None` for the
/// Gregorian calendar or fields it cannot compute.
fn fields(zone: &Zone, instant: i64) -> Option<[i32; 8]> {
    let mut cal = calendar_of(zone)?;
    let c = components(&mut cal, instant).ok()?;
    Some([c.year, c.month, c.day, c.hour, c.minute, c.second, c.micros, c.offset])
}

/// Lets the formatting of TIMESTAMPTZ in pintaildb-common use the calendars.
pub fn register() {
    pintaildb_common::timezone::register_calendar_fields(fields);
}
