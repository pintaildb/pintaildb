// Ported from cpp-baseline/extension/icu/datetime/calendar.cpp and include/calendar.hpp @ rust-port-baseline

//! The calendar library of the ICU extension: a calendar system combined with a time zone, which converts between
//! an instant (whole milliseconds since 1970-01-01 UTC) and the fields (year, month, day, ...) that describe it, and
//! performs arithmetic on those fields.
//!
//! The framework is [`field::FieldCalendar`]; every calendar system is a [`field::System`] in its own file.

mod astronomy;
mod chinese;
mod coptic;
mod field;
mod grego;
mod gregorian;
mod hebrew;
mod islamic;
mod japanese;
mod persian;

#[cfg(test)]
mod baseline;
#[cfg(test)]
mod tests;

use field::FieldCalendar;
use pintaildb_common::timezone::Zone;
use std::sync::Arc;

/// `CalendarField`: the fields of a calendar. The order matters: several computations resolve a range of fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Field {
    Era,
    Year,
    Month,
    WeekOfYear,
    WeekOfMonth,
    Date,
    DayOfYear,
    DayOfWeek,
    DayOfWeekInMonth,
    AmPm,
    Hour,
    HourOfDay,
    Minute,
    Second,
    Millisecond,
    ZoneOffset,
    DstOffset,
    YearWoy,
    DowLocal,
    ExtendedYear,
    JulianDay,
    MillisecondsInDay,
    IsLeapMonth,
    OrdinalMonth,
}

impl Field {
    const ALL: [Field; field::FIELD_COUNT] = [
        Field::Era,
        Field::Year,
        Field::Month,
        Field::WeekOfYear,
        Field::WeekOfMonth,
        Field::Date,
        Field::DayOfYear,
        Field::DayOfWeek,
        Field::DayOfWeekInMonth,
        Field::AmPm,
        Field::Hour,
        Field::HourOfDay,
        Field::Minute,
        Field::Second,
        Field::Millisecond,
        Field::ZoneOffset,
        Field::DstOffset,
        Field::YearWoy,
        Field::DowLocal,
        Field::ExtendedYear,
        Field::JulianDay,
        Field::MillisecondsInDay,
        Field::IsLeapMonth,
        Field::OrdinalMonth,
    ];

    pub(crate) fn from_index(index: usize) -> Field {
        Field::ALL[index]
    }
}

/// `CalendarDayOfWeek::CAL_SUNDAY`
pub const SUNDAY: i32 = 1;
/// `CalendarDayOfWeek::CAL_MONDAY`
pub const MONDAY: i32 = 2;

/// `Calendar`: a calendar system combined with a time zone.
pub trait Calendar: Send {
    /// `Copy`
    fn copy(&self) -> Box<dyn Calendar>;
    /// `GetType`: the name of the calendar system, e.g. "gregorian"
    fn kind(&self) -> &'static str;
    /// `SetTimeZone`
    fn set_zone(&mut self, zone: Arc<Zone>);
    /// `SetTime`: sets the calendar to an instant, discarding all field values
    fn set_time(&mut self, millis: i64);
    /// `GetTime`: the instant that the calendar is set to, computing it from the fields if needed
    fn time(&mut self) -> i64;
    /// `Get`: the value of a field, computing the fields from the time if needed
    fn get(&mut self, field: Field) -> i32;
    /// `HasFailed`: whether the last operation ran into a value that the calendar cannot represent
    fn has_failed(&self) -> bool;
    /// `Set`: sets a field. The time is recomputed the next time it is needed.
    fn set(&mut self, field: Field, value: i32);
    /// `Add`: adds an amount to a field, keeping the wall clock time invariant for date fields. A failure is kept
    /// until the next `set_time`.
    fn add(&mut self, field: Field, amount: i32);
    /// `FieldDifference`: the number of times the field has to be incremented to reach the target instant
    fn field_difference(&mut self, target: i64, field: Field) -> i32;
    /// `GetMaximum`: the largest value a field can ever have
    fn maximum(&self, field: Field) -> i32;
    /// `GetActualMaximum`: the largest value a field can have given the other fields of the current date
    fn actual_maximum(&mut self, field: Field) -> i32;
    /// `SetFirstDayOfWeek`
    fn set_first_day_of_week(&mut self, dow: i32);
    /// `SetMinimalDaysInFirstWeek`
    fn set_minimal_days_in_first_week(&mut self, days: i32);
}

/// `Calendar::TryCreate`: `None` for an unknown type; "" is Gregorian. Set to the current time, like the C++
/// constructor.
pub fn create(kind: &str, zone: Arc<Zone>) -> Option<Box<dyn Calendar>> {
    use coptic::{CopticKind, CopticSystem};
    use gregorian::{GregorianKind, GregorianSystem};
    use islamic::{IslamicKind, IslamicSystem};
    let is = |name: &str| kind.eq_ignore_ascii_case(name);
    if kind.is_empty() || is("gregorian") {
        // Postgres always assumes times are given in the proleptic Gregorian calendar
        return Some(Box::new(FieldCalendar::new(
            GregorianSystem::new(GregorianKind::Gregorian),
            zone,
        )));
    }
    if is("buddhist") {
        return Some(Box::new(FieldCalendar::new(
            GregorianSystem::new(GregorianKind::Buddhist),
            zone,
        )));
    }
    if is("roc") {
        return Some(Box::new(FieldCalendar::new(
            GregorianSystem::new(GregorianKind::Roc),
            zone,
        )));
    }
    if is("iso8601") {
        let mut cal = FieldCalendar::new(GregorianSystem::new(GregorianKind::Iso8601), zone);
        cal.set_first_day_of_week_impl(MONDAY);
        cal.set_minimal_days_in_first_week_impl(4);
        return Some(Box::new(cal));
    }
    if is("coptic") {
        return Some(Box::new(FieldCalendar::new(CopticSystem(CopticKind::Coptic), zone)));
    }
    if is("ethiopic") {
        return Some(Box::new(FieldCalendar::new(CopticSystem(CopticKind::Ethiopic), zone)));
    }
    if is("ethiopic-amete-alem") {
        return Some(Box::new(FieldCalendar::new(
            CopticSystem(CopticKind::EthiopicAmeteAlem),
            zone,
        )));
    }
    if is("persian") {
        return Some(Box::new(FieldCalendar::new(persian::PersianSystem, zone)));
    }
    if is("indian") {
        return Some(Box::new(FieldCalendar::new(persian::IndianSystem, zone)));
    }
    let islamic =
        |k| -> Option<Box<dyn Calendar>> { Some(Box::new(FieldCalendar::new(IslamicSystem(k), zone.clone()))) };
    if is("islamic") {
        return islamic(IslamicKind::Islamic);
    }
    if is("islamic-rgsa") {
        return islamic(IslamicKind::Rgsa);
    }
    if is("islamic-civil") {
        return islamic(IslamicKind::Civil);
    }
    if is("islamic-tbla") {
        return islamic(IslamicKind::Tbla);
    }
    if is("islamic-umalqura") {
        return islamic(IslamicKind::Umalqura);
    }
    if is("hebrew") {
        return Some(Box::new(FieldCalendar::new(hebrew::HebrewSystem, zone)));
    }
    if is("japanese") {
        return Some(Box::new(FieldCalendar::new(
            GregorianSystem::new(GregorianKind::Japanese),
            zone,
        )));
    }
    if is("chinese") {
        return Some(Box::new(FieldCalendar::new(chinese::ChineseSystem::new(false), zone)));
    }
    if is("dangi") {
        return Some(Box::new(FieldCalendar::new(chinese::ChineseSystem::new(true), zone)));
    }
    None
}

/// `Calendar::GetAvailableTypes`: the names of all supported calendar systems, in lexicographic order
pub fn available_types() -> &'static [&'static str] {
    &[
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
    ]
}
