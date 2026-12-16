// Ported from cpp-baseline/extension/icu/datetime/persian.cpp and include/persian.hpp @ rust-port-baseline

//! The Persian (Solar Hijri) calendar (`PersianCalendar`) and the Indian national (Saka) calendar
//! (`IndianCalendar`).

use super::Field::{self, *};
use super::field::{FieldCalendar, LimitType, System};
use super::grego::{JULIAN_1970_CE, fields_to_day, floor_div_i64, floor_div_rem_i32, is_leap_year};

//===--------------------------------------------------------------------===//
// Persian
//===--------------------------------------------------------------------===//

/// `PersianCalendar`: six months of 31 days, five of 30, and a last month of 29 days that gains a day in a leap
/// year. Leap years follow a 33 year cycle, with a list of corrections.
#[derive(Debug, Clone)]
pub(crate) struct PersianSystem;

/// The first day of the first Persian year, as a Julian day
const PERSIAN_EPOCH: i32 = 1948320;

/// The days before every 0-based month
const PERSIAN_DAYS_BEFORE: [i32; 12] = [0, 31, 62, 93, 124, 155, 186, 216, 246, 276, 306, 336];
const PERSIAN_MONTH_LENGTH: [i32; 12] = [31, 31, 31, 31, 31, 31, 30, 30, 30, 30, 30, 29];
const PERSIAN_LEAP_MONTH_LENGTH: [i32; 12] = [31, 31, 31, 31, 31, 31, 30, 30, 30, 30, 30, 30];

const PERSIAN_LIMITS: [[i32; 4]; 24] = [
    [0, 0, 0, 0],                           // ERA
    [-5000000, -5000000, 5000000, 5000000], // YEAR
    [0, 0, 11, 11],                         // MONTH
    [1, 1, 52, 53],                         // WEEK_OF_YEAR
    [-1, -1, -1, -1],                       // WEEK_OF_MONTH
    [1, 1, 29, 31],                         // DATE
    [1, 1, 365, 366],                       // DAY_OF_YEAR
    [-1, -1, -1, -1],                       // DAY_OF_WEEK
    [1, 1, 5, 5],                           // DAY_OF_WEEK_IN_MONTH
    [-1, -1, -1, -1],                       // AM_PM
    [-1, -1, -1, -1],                       // HOUR
    [-1, -1, -1, -1],                       // HOUR_OF_DAY
    [-1, -1, -1, -1],                       // MINUTE
    [-1, -1, -1, -1],                       // SECOND
    [-1, -1, -1, -1],                       // MILLISECOND
    [-1, -1, -1, -1],                       // ZONE_OFFSET
    [-1, -1, -1, -1],                       // DST_OFFSET
    [-5000000, -5000000, 5000000, 5000000], // YEAR_WOY
    [-1, -1, -1, -1],                       // DOW_LOCAL
    [-5000000, -5000000, 5000000, 5000000], // EXTENDED_YEAR
    [-1, -1, -1, -1],                       // JULIAN_DAY
    [-1, -1, -1, -1],                       // MILLISECONDS_IN_DAY
    [-1, -1, -1, -1],                       // IS_LEAP_MONTH
    [0, 0, 11, 11],                         // ORDINAL_MONTH
];

/// `PERSIAN_NON_LEAP_YEARS`: the years in which the 33 year cycle predicts a leap year that the astronomical
/// calendar does not have, in ascending order
#[rustfmt::skip]
const PERSIAN_NON_LEAP_YEARS: [i16; 78] = [
    1502, 1601, 1634, 1667, 1700, 1733, 1766, 1799, 1832, 1865, 1898, 1931, 1964, 1997, 2030, 2059,
    2063, 2096, 2129, 2158, 2162, 2191, 2195, 2224, 2228, 2257, 2261, 2290, 2294, 2323, 2327, 2356,
    2360, 2389, 2393, 2422, 2426, 2455, 2459, 2488, 2492, 2521, 2525, 2554, 2558, 2587, 2591, 2620,
    2624, 2653, 2657, 2686, 2690, 2719, 2723, 2748, 2752, 2756, 2781, 2785, 2789, 2818, 2822, 2847,
    2851, 2855, 2880, 2884, 2888, 2913, 2917, 2921, 2946, 2950, 2954, 2979, 2983, 2987,
];

/// The first year that needs a correction
const PERSIAN_MIN_CORRECTION: i32 = PERSIAN_NON_LEAP_YEARS[0] as i32;

/// `IsCorrectedYear`
fn is_corrected_year(year: i64) -> bool {
    if year < i64::from(PERSIAN_MIN_CORRECTION)
        || year > i64::from(PERSIAN_NON_LEAP_YEARS[PERSIAN_NON_LEAP_YEARS.len() - 1])
    {
        return false;
    }
    PERSIAN_NON_LEAP_YEARS.binary_search(&(year as i16)).is_ok()
}

/// `IsPersianLeapYear`
fn is_persian_leap_year(year: i32) -> bool {
    if year >= PERSIAN_MIN_CORRECTION && is_corrected_year(i64::from(year)) {
        return false;
    }
    if year > PERSIAN_MIN_CORRECTION && is_corrected_year(i64::from(year) - 1) {
        return true;
    }
    (i64::from(year) * 25 + 11) % 33 < 8
}

/// `FirstDayOfYear`: the day the year starts on, relative to the epoch
fn first_day_of_year(year: i64) -> i64 {
    let mut julian_day = 365 * (year - 1) + floor_div_i64(8 * year + 21, 33);
    if year > i64::from(PERSIAN_MIN_CORRECTION) && is_corrected_year(year - 1) {
        julian_day -= 1;
    }
    julian_day
}

/// Moves a month outside of the year into range, adjusting the year with it (the start of the
/// `HandleComputeMonthStart` of the Persian and Indian calendars). `None` if the year no longer fits.
fn normalize_month(eyear: i32, month: i32) -> Option<(i32, i32)> {
    if (0..=11).contains(&month) {
        return Some((eyear, month));
    }
    let (q, rem) = floor_div_rem_i32(month, 12);
    let years = i64::from(eyear) + i64::from(q);
    if years < i64::from(i32::MIN) || years > i64::from(i32::MAX) {
        return None;
    }
    Some((years as i32, rem))
}

impl System for PersianSystem {
    fn kind(&self) -> &'static str {
        "persian"
    }

    fn handle_get_limit(_cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32 {
        PERSIAN_LIMITS[field as usize][ty as usize]
    }

    /// `PersianCalendar::HandleComputeMonthStart`
    fn handle_compute_month_start(cal: &mut FieldCalendar<Self>, eyear: i32, month: i32, _: bool) -> i64 {
        let Some((eyear, month)) = normalize_month(eyear, month) else {
            cal.fail();
            return 0;
        };
        let mut julian_day = i64::from(PERSIAN_EPOCH) - 1 + first_day_of_year(i64::from(eyear));
        if month != 0 {
            julian_day += i64::from(PERSIAN_DAYS_BEFORE[month as usize]);
        }
        julian_day
    }

    /// `PersianCalendar::HandleGetMonthLength`
    fn handle_get_month_length(_cal: &mut FieldCalendar<Self>, mut eyear: i32, mut month: i32) -> i32 {
        if !(0..=11).contains(&month) {
            let (q, rem) = floor_div_rem_i32(month, 12);
            month = rem;
            eyear = eyear.wrapping_add(q);
        }
        if is_persian_leap_year(eyear) {
            PERSIAN_LEAP_MONTH_LENGTH[month as usize]
        } else {
            PERSIAN_MONTH_LENGTH[month as usize]
        }
    }

    /// `PersianCalendar::HandleGetYearLength`
    fn handle_get_year_length(_cal: &mut FieldCalendar<Self>, eyear: i32) -> i32 {
        if is_persian_leap_year(eyear) { 366 } else { 365 }
    }

    /// `PersianCalendar::HandleGetExtendedYear`
    fn handle_get_extended_year(cal: &mut FieldCalendar<Self>) -> i32 {
        if cal.newer_field(ExtendedYear, Year) == ExtendedYear {
            return cal.internal_get_or(ExtendedYear, 1);
        }
        cal.internal_get_or(Year, 1)
    }

    /// `PersianCalendar::HandleComputeFields`
    fn handle_compute_fields(cal: &mut FieldCalendar<Self>, julian_day: i32) {
        let days_since_epoch = i64::from(julian_day) - i64::from(PERSIAN_EPOCH);
        let mut year = floor_div_i64(33 * days_since_epoch + 3, 12053) + 1;
        if year > i64::from(i32::MAX) || year < i64::from(i32::MIN) {
            cal.fail();
            return;
        }

        let mut doy = (days_since_epoch - first_day_of_year(year)) as i32;
        // a corrected year is one day shorter, so its last day already belongs to the next year
        if doy == 365 && year >= i64::from(PERSIAN_MIN_CORRECTION) && is_corrected_year(year) {
            year += 1;
            doy = 0;
        }

        // the first six months are 31 days long and the rest are 30
        let month = if doy < 216 { doy / 31 } else { (doy - 6) / 30 };
        doy += 1;
        let dom = doy - PERSIAN_DAYS_BEFORE[month as usize];

        cal.internal_set(Era, 0);
        cal.internal_set(Year, year as i32);
        cal.internal_set(ExtendedYear, year as i32);
        cal.internal_set(Month, month);
        cal.internal_set(OrdinalMonth, month);
        cal.internal_set(Date, dom);
        cal.internal_set(DayOfYear, doy);
    }
}

//===--------------------------------------------------------------------===//
// Indian
//===--------------------------------------------------------------------===//

/// `IndianCalendar`: a first month that follows the Gregorian leap years and is 30 or 31 days long, then five
/// months of 31 days and six of 30.
#[derive(Debug, Clone)]
pub(crate) struct IndianSystem;

/// The Gregorian year that the Saka era starts in, and the day of that year it starts on
const INDIAN_ERA_START: i32 = 78;
const INDIAN_YEAR_START: i32 = 80;

const INDIAN_LIMITS: [[i32; 4]; 24] = [
    [0, 0, 0, 0],                           // ERA
    [-5000000, -5000000, 5000000, 5000000], // YEAR
    [0, 0, 11, 11],                         // MONTH
    [1, 1, 52, 53],                         // WEEK_OF_YEAR
    [-1, -1, -1, -1],                       // WEEK_OF_MONTH
    [1, 1, 30, 31],                         // DATE
    [1, 1, 365, 366],                       // DAY_OF_YEAR
    [-1, -1, -1, -1],                       // DAY_OF_WEEK
    [-1, -1, 5, 5],                         // DAY_OF_WEEK_IN_MONTH
    [-1, -1, -1, -1],                       // AM_PM
    [-1, -1, -1, -1],                       // HOUR
    [-1, -1, -1, -1],                       // HOUR_OF_DAY
    [-1, -1, -1, -1],                       // MINUTE
    [-1, -1, -1, -1],                       // SECOND
    [-1, -1, -1, -1],                       // MILLISECOND
    [-1, -1, -1, -1],                       // ZONE_OFFSET
    [-1, -1, -1, -1],                       // DST_OFFSET
    [-5000000, -5000000, 5000000, 5000000], // YEAR_WOY
    [-1, -1, -1, -1],                       // DOW_LOCAL
    [-5000000, -5000000, 5000000, 5000000], // EXTENDED_YEAR
    [-1, -1, -1, -1],                       // JULIAN_DAY
    [-1, -1, -1, -1],                       // MILLISECONDS_IN_DAY
    [-1, -1, -1, -1],                       // IS_LEAP_MONTH
    [0, 0, 11, 11],                         // ORDINAL_MONTH
];

/// `GregorianToJulianDay`: the Julian day of noon on a Gregorian date
fn gregorian_to_julian_day(year: i32, month: i32, dom: i32) -> f64 {
    fields_to_day(year, month, dom) as f64 + f64::from(JULIAN_1970_CE) - 0.5
}

/// `IndianToJulianDay`: the Julian day of a 1-based Indian month and day in a Saka year
fn indian_to_julian_day(year: i32, month: i32, dom: i32) -> f64 {
    let gregorian_year = year.wrapping_add(INDIAN_ERA_START);
    let leap = is_leap_year(gregorian_year);
    // the year starts on the day after the vernal equinox
    let leap_month = if leap { 31 } else { 30 };
    let mut julian_day = gregorian_to_julian_day(gregorian_year, 2, if leap { 21 } else { 22 });

    if month == 1 {
        return julian_day + f64::from(dom - 1);
    }
    julian_day += f64::from(leap_month);
    julian_day += f64::from((month - 2).min(5) * 31);
    if month >= 8 {
        julian_day += f64::from((month - 7) * 30);
    }
    julian_day + f64::from(dom) - 1.0
}

impl System for IndianSystem {
    fn kind(&self) -> &'static str {
        "indian"
    }

    fn handle_get_limit(_cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32 {
        INDIAN_LIMITS[field as usize][ty as usize]
    }

    /// `IndianCalendar::HandleComputeMonthStart`
    fn handle_compute_month_start(cal: &mut FieldCalendar<Self>, eyear: i32, month: i32, _: bool) -> i64 {
        let Some((eyear, month)) = normalize_month(eyear, month) else {
            cal.fail();
            return 0;
        };
        indian_to_julian_day(eyear, if month == 12 { 1 } else { month + 1 }, 1) as i64
    }

    /// `IndianCalendar::HandleGetMonthLength`
    fn handle_get_month_length(_cal: &mut FieldCalendar<Self>, mut eyear: i32, mut month: i32) -> i32 {
        if !(0..=11).contains(&month) {
            let (q, rem) = floor_div_rem_i32(month, 12);
            month = rem;
            eyear = eyear.wrapping_add(q);
        }
        if is_leap_year(eyear.wrapping_add(INDIAN_ERA_START)) && month == 0 {
            return 31;
        }
        if (1..=5).contains(&month) {
            return 31;
        }
        30
    }

    /// `IndianCalendar::HandleGetYearLength`
    fn handle_get_year_length(_cal: &mut FieldCalendar<Self>, eyear: i32) -> i32 {
        if is_leap_year(eyear.wrapping_add(INDIAN_ERA_START)) {
            366
        } else {
            365
        }
    }

    /// `IndianCalendar::HandleGetExtendedYear`
    fn handle_get_extended_year(cal: &mut FieldCalendar<Self>) -> i32 {
        if cal.newer_field(ExtendedYear, Year) == ExtendedYear {
            return cal.internal_get_or(ExtendedYear, 1);
        }
        cal.internal_get_or(Year, 1)
    }

    /// `IndianCalendar::HandleComputeFields`
    fn handle_compute_fields(cal: &mut FieldCalendar<Self>, julian_day: i32) {
        let gregorian_year = cal.gregorian_year;
        let mut year = gregorian_year.wrapping_sub(INDIAN_ERA_START);
        // the day within the Gregorian year, 0-based
        let mut doy = (f64::from(julian_day) - gregorian_to_julian_day(gregorian_year, 0, 1)) as i32;

        let leap_month;
        if doy < INDIAN_YEAR_START {
            // the day is still in the Saka year that started in the previous Gregorian year
            year = year.wrapping_sub(1);
            leap_month = if is_leap_year(gregorian_year.wrapping_sub(1)) {
                31
            } else {
                30
            };
            doy += leap_month + (31 * 5) + (30 * 3) + 10;
        } else {
            leap_month = if is_leap_year(gregorian_year) { 31 } else { 30 };
            doy -= INDIAN_YEAR_START;
        }

        let month;
        let dom;
        if doy < leap_month {
            month = 0;
            dom = doy + 1;
        } else {
            let mut day = doy - leap_month;
            if day < 31 * 5 {
                month = day / 31 + 1;
                dom = (day % 31) + 1;
            } else {
                day -= 31 * 5;
                month = day / 30 + 6;
                dom = (day % 30) + 1;
            }
        }

        cal.internal_set(Era, 0);
        cal.internal_set(ExtendedYear, year);
        cal.internal_set(Year, year);
        cal.internal_set(Month, month);
        cal.internal_set(OrdinalMonth, month);
        cal.internal_set(Date, dom);
        cal.internal_set(DayOfYear, doy + 1);
    }
}
