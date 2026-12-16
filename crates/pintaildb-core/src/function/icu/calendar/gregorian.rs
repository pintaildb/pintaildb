// Ported from cpp-baseline/extension/icu/datetime/gregorian.cpp and include/gregorian.hpp @ rust-port-baseline

//! The Gregorian calendar and the calendars that only rename its years: Buddhist, Republic of China, ISO 8601 and
//! (in [`super::japanese`]) Japanese. In C++ these are subclasses of `GregorianCalendar`; here they are one
//! [`System`] with a [`GregorianKind`].

use super::Field::{self, *};
use super::field::{FieldCalendar, LimitType, System};
use super::grego::*;
use super::japanese;

/// Which subclass of `GregorianCalendar` this is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GregorianKind {
    Gregorian,
    Buddhist,
    Roc,
    Iso8601,
    Japanese,
}

/// `GregorianCalendar`
#[derive(Debug, Clone)]
pub(crate) struct GregorianSystem {
    pub(crate) kind: GregorianKind,
    /// The first Julian day of the Gregorian calendar, and the year that holds it
    cutover_julian_day: i32,
    cutover_year: i32,
    /// Whether the year that is currently being computed uses the Gregorian rules
    is_gregorian: bool,
    /// Whether that decision is deliberately inverted to reach across the cutover
    invert_gregorian: bool,
}

/// The eras of the Gregorian calendar
const BC: i32 = 0;
const AD: i32 = 1;
/// The Julian day and the year in which the Gregorian calendar took effect (1582-10-15)
const PAPAL_CUTOVER_JULIAN_DAY: i32 = 2299161;
const PAPAL_CUTOVER_YEAR: i32 = 1582;

/// `BuddhistCalendar::ERA_START`: the first Gregorian year of the Buddhist era
const BUDDHIST_ERA_START: i32 = -543;
const BUDDHIST_BE: i32 = 0;
/// `ROCCalendar::ERA_START`: the Gregorian year before the first year of the Minguo era
const ROC_ERA_START: i32 = 1911;
const BEFORE_MINGUO: i32 = 0;
const MINGUO: i32 = 1;

impl GregorianSystem {
    /// `GregorianCalendar::GregorianCalendar`: the Gregorian and ISO 8601 calendars are made proleptic by the
    /// extension, the calendars derived from them keep the historical cutover.
    pub(crate) fn new(kind: GregorianKind) -> Self {
        let proleptic = matches!(kind, GregorianKind::Gregorian | GregorianKind::Iso8601);
        GregorianSystem {
            kind,
            cutover_julian_day: if proleptic { i32::MIN } else { PAPAL_CUTOVER_JULIAN_DAY },
            cutover_year: if proleptic { i32::MIN } else { PAPAL_CUTOVER_YEAR },
            is_gregorian: true,
            invert_gregorian: false,
        }
    }

    /// `GregorianCalendar::IsLeapYear`: Julian rules before the cutover and Gregorian ones after it
    fn is_leap_year(&self, eyear: i32) -> bool {
        if eyear >= self.cutover_year {
            is_leap_year(eyear)
        } else {
            (eyear & 0x3) == 0
        }
    }
}

/// `GREGORIAN_LIMITS`: the year limits follow from the range of Julian days that can be represented as milliseconds
const GREGORIAN_LIMITS: [[i32; 4]; 24] = [
    [0, 0, 1, 1],                       // ERA
    [1, 1, 140742, 144683],             // YEAR
    [0, 0, 11, 11],                     // MONTH
    [1, 1, 52, 53],                     // WEEK_OF_YEAR
    [-1, -1, -1, -1],                   // WEEK_OF_MONTH
    [1, 1, 28, 31],                     // DATE
    [1, 1, 365, 366],                   // DAY_OF_YEAR
    [-1, -1, -1, -1],                   // DAY_OF_WEEK
    [-1, -1, 4, 5],                     // DAY_OF_WEEK_IN_MONTH
    [-1, -1, -1, -1],                   // AM_PM
    [-1, -1, -1, -1],                   // HOUR
    [-1, -1, -1, -1],                   // HOUR_OF_DAY
    [-1, -1, -1, -1],                   // MINUTE
    [-1, -1, -1, -1],                   // SECOND
    [-1, -1, -1, -1],                   // MILLISECOND
    [-1, -1, -1, -1],                   // ZONE_OFFSET
    [-1, -1, -1, -1],                   // DST_OFFSET
    [-140742, -140742, 140742, 144683], // YEAR_WOY
    [-1, -1, -1, -1],                   // DOW_LOCAL
    [-140742, -140742, 140742, 144683], // EXTENDED_YEAR
    [-1, -1, -1, -1],                   // JULIAN_DAY
    [-1, -1, -1, -1],                   // MILLISECONDS_IN_DAY
    [-1, -1, -1, -1],                   // IS_LEAP_MONTH
    [0, 0, 11, 11],                     // ORDINAL_MONTH
];

/// `GregorianCalendar::HandleGetLimit`
pub(crate) fn gregorian_limit(field: Field, ty: LimitType) -> i32 {
    GREGORIAN_LIMITS[field as usize][ty as usize]
}

/// `GregorianCalendar::HandleComputeFields`
fn gregorian_compute_fields(cal: &mut FieldCalendar<GregorianSystem>, julian_day: i32) {
    let cutover_julian_day = cal.sys.cutover_julian_day;
    let cutover_year = cal.sys.cutover_year;
    let mut eyear;
    let month;
    let dom;
    let mut doy;
    if julian_day >= cutover_julian_day {
        // the Gregorian fields of the Julian day have already been computed
        eyear = cal.gregorian_year;
        month = cal.gregorian_month;
        dom = cal.gregorian_dom;
        doy = cal.gregorian_doy;
    } else {
        // the Julian calendar epoch day is zero on Saturday December 30, 0 (Gregorian)
        let julian_epoch_day = julian_day.wrapping_sub(JULIAN_1_CE - 2);
        eyear = floor_div_rem_i64(4 * i64::from(julian_epoch_day) + 1464, 1461).0 as i32;

        let january1 = 365i32
            .wrapping_mul(eyear.wrapping_sub(1))
            .wrapping_add(floor_div_i32(eyear.wrapping_sub(1), 4));
        doy = julian_epoch_day.wrapping_sub(january1);

        // Julian leap years are every four years throughout, which is the proleptic rule
        let is_leap = (eyear & 0x3) == 0;
        let march1 = if is_leap { 60 } else { 59 };
        let mut correction = 0;
        if doy >= march1 {
            correction = if is_leap { 1 } else { 2 };
        }
        month = (12 * (doy + correction) + 6) / 367;
        dom = doy - days_before_month(month, is_leap) + 1;
        doy += 1;
    }

    // after the cutover in its own year, the days that the cutover skipped are not counted
    if eyear == cutover_year && julian_day >= cutover_julian_day {
        doy += gregorian_shift(eyear);
    }

    cal.internal_set(Month, month);
    cal.internal_set(OrdinalMonth, month);
    cal.internal_set(Date, dom);
    cal.internal_set(DayOfYear, doy);
    cal.internal_set(ExtendedYear, eyear);

    let mut era = AD;
    if eyear < 1 {
        era = BC;
        eyear = 1 - eyear;
    }
    cal.internal_set(Era, era);
    cal.internal_set(Year, eyear);
}

/// `GregorianCalendar::HandleGetExtendedYear`
fn gregorian_extended_year(cal: &mut FieldCalendar<GregorianSystem>) -> i32 {
    // there are three fields that the year can be derived from - use the most recently set one
    let year_field = cal.newer_field(cal.newer_field(ExtendedYear, Year), YearWoy);
    match year_field {
        ExtendedYear => cal.internal_get_or(ExtendedYear, EPOCH_YEAR),
        Year => {
            // the year defaults to the start of the epoch, and the era to AD
            let era = cal.internal_get_or(Era, AD);
            if era == BC {
                return 1i32.wrapping_sub(cal.internal_get_or(Year, 1));
            }
            cal.internal_get_or(Year, EPOCH_YEAR)
        }
        YearWoy => {
            let year_woy = cal.internal_get(YearWoy);
            let woy = cal.internal_get(WeekOfYear);
            cal.handle_get_extended_year_from_week_fields(year_woy, woy)
        }
        _ => EPOCH_YEAR,
    }
}

impl System for GregorianSystem {
    fn kind(&self) -> &'static str {
        match self.kind {
            GregorianKind::Gregorian => "gregorian",
            GregorianKind::Buddhist => "buddhist",
            GregorianKind::Roc => "roc",
            GregorianKind::Iso8601 => "iso8601",
            GregorianKind::Japanese => "japanese",
        }
    }

    /// `GregorianCalendar::HandleComputeMonthStart`
    fn handle_compute_month_start(cal: &mut FieldCalendar<Self>, mut eyear: i32, mut month: i32, _: bool) -> i64 {
        // move a month outside of the year into range, adjusting the year with it
        if !(0..=11).contains(&month) {
            let (q, rem) = floor_div_rem_i32(month, 12);
            month = rem;
            let years = i64::from(eyear) + i64::from(q);
            if years < i64::from(i32::MIN) || years > i64::from(i32::MAX) {
                cal.fail();
                return 0;
            }
            eyear = years as i32;
        }

        let mut is_leap = eyear % 4 == 0;
        let y = i64::from(eyear) - 1;
        // the Julian calendar day of the day before the first of January
        let mut julian_day = 365 * y + floor_div_i64(y, 4) + i64::from(JULIAN_1_CE) - 3;

        let mut is_gregorian = eyear >= cal.sys.cutover_year;
        if cal.sys.invert_gregorian {
            is_gregorian = !is_gregorian;
        }
        cal.sys.is_gregorian = is_gregorian;
        if is_gregorian {
            is_leap = is_leap && (eyear % 100 != 0 || eyear % 400 == 0);
            julian_day += i64::from(gregorian_shift(eyear));
        }

        if month != 0 {
            julian_day += i64::from(days_before_month(month, is_leap));
        }
        julian_day
    }

    /// `GregorianCalendar::HandleGetMonthLength`
    fn handle_get_month_length(cal: &mut FieldCalendar<Self>, mut eyear: i32, mut month: i32) -> i32 {
        if !(0..=11).contains(&month) {
            let (q, rem) = floor_div_rem_i32(month, 12);
            month = rem;
            eyear = eyear.wrapping_add(q);
        }
        month_length(month, cal.sys.is_leap_year(eyear))
    }

    /// `GregorianCalendar::HandleGetYearLength`
    fn handle_get_year_length(cal: &mut FieldCalendar<Self>, eyear: i32) -> i32 {
        if cal.sys.is_leap_year(eyear) { 366 } else { 365 }
    }

    /// `GregorianCalendar::HandleComputeJulianDay`
    fn handle_compute_julian_day(cal: &mut FieldCalendar<Self>, best_field: Field) -> i32 {
        cal.sys.invert_gregorian = false;
        let cutover_year = cal.sys.cutover_year;
        let cutover_julian_day = cal.sys.cutover_julian_day;

        let mut julian_day = cal.base_handle_compute_julian_day(best_field);
        // weeks of the cutover year are counted relative to the Julian first of January
        if best_field == WeekOfYear
            && cal.internal_get(ExtendedYear) == cutover_year
            && julian_day >= cutover_julian_day
        {
            cal.sys.invert_gregorian = true;
            return cal.base_handle_compute_julian_day(best_field);
        }

        // the fields can describe a date on the other side of the cutover than the one that was assumed while
        // resolving them, in which case they are resolved again
        if cal.sys.is_gregorian != (julian_day >= cutover_julian_day) {
            cal.sys.invert_gregorian = true;
            julian_day = cal.base_handle_compute_julian_day(best_field);
        }

        if cal.sys.is_gregorian && cal.internal_get(ExtendedYear) == cutover_year {
            // the days that the cutover skipped are not part of the year
            if best_field == DayOfYear {
                julian_day = julian_day.wrapping_sub(gregorian_shift(cal.internal_get(ExtendedYear)));
            } else if best_field == WeekOfMonth {
                julian_day = julian_day.wrapping_add(14);
            }
        }
        julian_day
    }

    fn handle_compute_fields(cal: &mut FieldCalendar<Self>, julian_day: i32) {
        gregorian_compute_fields(cal, julian_day);
        match cal.sys.kind {
            GregorianKind::Gregorian | GregorianKind::Iso8601 => {}
            GregorianKind::Buddhist => {
                // `BuddhistCalendar::HandleComputeFields`
                cal.internal_set(Era, BUDDHIST_BE);
                let year = cal.internal_get(ExtendedYear).wrapping_sub(BUDDHIST_ERA_START);
                cal.internal_set(Year, year);
            }
            GregorianKind::Roc => {
                // `ROCCalendar::HandleComputeFields`
                let year = cal.internal_get(ExtendedYear).wrapping_sub(ROC_ERA_START);
                if year > 0 {
                    cal.internal_set(Era, MINGUO);
                    cal.internal_set(Year, year);
                } else {
                    cal.internal_set(Era, BEFORE_MINGUO);
                    cal.internal_set(Year, 1i32.wrapping_sub(year));
                }
            }
            GregorianKind::Japanese => japanese::compute_fields(cal),
        }
    }

    fn handle_get_extended_year(cal: &mut FieldCalendar<Self>) -> i32 {
        match cal.sys.kind {
            GregorianKind::Gregorian | GregorianKind::Iso8601 => gregorian_extended_year(cal),
            GregorianKind::Buddhist => {
                // `BuddhistCalendar::HandleGetExtendedYear`: a Gregorian year, defaulting to the start of the epoch
                if cal.newer_field(ExtendedYear, Year) == ExtendedYear {
                    return cal.internal_get_or(ExtendedYear, EPOCH_YEAR);
                }
                cal.internal_get_or(Year, EPOCH_YEAR - BUDDHIST_ERA_START)
                    .wrapping_add(BUDDHIST_ERA_START)
            }
            GregorianKind::Roc => {
                // `ROCCalendar::HandleGetExtendedYear`
                if cal.newer_field(ExtendedYear, Year) == ExtendedYear
                    && cal.newer_field(ExtendedYear, Era) == ExtendedYear
                {
                    return cal.internal_get_or(ExtendedYear, EPOCH_YEAR);
                }
                let year = cal.internal_get_or(Year, 1);
                if cal.internal_get_or(Era, MINGUO) == BEFORE_MINGUO {
                    return (1 + ROC_ERA_START).wrapping_sub(year);
                }
                year.wrapping_add(ROC_ERA_START)
            }
            GregorianKind::Japanese => japanese::extended_year(cal),
        }
    }

    fn handle_get_limit(cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32 {
        match cal.sys.kind {
            GregorianKind::Gregorian | GregorianKind::Iso8601 => gregorian_limit(field, ty),
            // `BuddhistCalendar::HandleGetLimit`
            GregorianKind::Buddhist if field == Era => BUDDHIST_BE,
            GregorianKind::Buddhist => gregorian_limit(field, ty),
            // `ROCCalendar::HandleGetLimit`
            GregorianKind::Roc if field == Era => {
                if ty == LimitType::Minimum || ty == LimitType::GreatestMinimum {
                    BEFORE_MINGUO
                } else {
                    MINGUO
                }
            }
            GregorianKind::Roc => gregorian_limit(field, ty),
            GregorianKind::Japanese => japanese::limit(field, ty),
        }
    }

    fn default_month_in_year(cal: &FieldCalendar<Self>, eyear: i32) -> i32 {
        if cal.sys.kind == GregorianKind::Japanese {
            japanese::default_month_in_year(cal, eyear)
        } else {
            0
        }
    }

    fn default_day_in_month(cal: &FieldCalendar<Self>, eyear: i32, month: i32) -> i32 {
        if cal.sys.kind == GregorianKind::Japanese {
            japanese::default_day_in_month(cal, eyear, month)
        } else {
            1
        }
    }

    fn actual_maximum(cal: &mut FieldCalendar<Self>, field: Field) -> i32 {
        if cal.sys.kind == GregorianKind::Japanese {
            japanese::actual_maximum(cal, field)
        } else {
            cal.base_get_actual_maximum(field)
        }
    }
}
