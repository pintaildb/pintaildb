// Ported from cpp-baseline/extension/icu/datetime/hebrew.cpp and include/hebrew.hpp @ rust-port-baseline

//! The Hebrew calendar (`HebrewCalendar`): a lunisolar calendar in which seven years of every nineteen gain a leap
//! month, and in which the length of two of the months varies so that the year does not start on a day the
//! festivals may not fall on. The months are always numbered 0..12; the leap month (Adar I, 5) is simply absent from
//! a year that does not have one.

use super::Field::{self, *};
use super::field::{FieldCalendar, LimitType, System, try_add};
use super::grego::floor_div_i64;

#[derive(Debug, Clone)]
pub(crate) struct HebrewSystem;

const HESHVAN: i32 = 1;
const KISLEV: i32 = 2;
const ADAR_1: i32 = 5;
const ELUL: i32 = 12;
/// Nineteen years hold 235 months
const MONTHS_IN_CYCLE: i32 = 235;
const YEARS_IN_CYCLE: i32 = 19;

const HEBREW_LIMITS: [[i32; 4]; 24] = [
    [0, 0, 0, 0],                           // ERA
    [-5000000, -5000000, 5000000, 5000000], // YEAR
    [0, 0, 12, 12],                         // MONTH
    [1, 1, 51, 56],                         // WEEK_OF_YEAR
    [-1, -1, -1, -1],                       // WEEK_OF_MONTH
    [1, 1, 29, 30],                         // DATE
    [1, 1, 353, 385],                       // DAY_OF_YEAR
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
    [0, 0, 11, 12],                         // ORDINAL_MONTH
];

/// The length of every month in a deficient, a normal and a complete year
const HEBREW_MONTH_LENGTH: [[i32; 3]; 13] = [
    [30, 30, 30], // Tishri
    [29, 29, 30], // Heshvan
    [29, 30, 30], // Kislev
    [29, 29, 29], // Tevet
    [30, 30, 30], // Shevat
    [30, 30, 30], // Adar I, in a leap year only
    [29, 29, 29], // Adar
    [30, 30, 30], // Nisan
    [29, 29, 29], // Iyar
    [30, 30, 30], // Sivan
    [29, 29, 29], // Tammuz
    [30, 30, 30], // Av
    [29, 29, 29], // Elul
];

/// The day every month ends on in a year without a leap month
const HEBREW_MONTH_START: [[i32; 3]; 14] = [
    [0, 0, 0],       // (the day before the year starts)
    [30, 30, 30],    // Tishri
    [59, 59, 60],    // Heshvan
    [88, 89, 90],    // Kislev
    [117, 118, 119], // Tevet
    [147, 148, 149], // Shevat
    [147, 148, 149], // (Adar I, which is absent)
    [176, 177, 178], // Adar
    [206, 207, 208], // Nisan
    [235, 236, 237], // Iyar
    [265, 266, 267], // Sivan
    [294, 295, 296], // Tammuz
    [324, 325, 326], // Av
    [353, 354, 355], // Elul
];

/// The day every month ends on in a year with a leap month
const HEBREW_LEAP_MONTH_START: [[i32; 3]; 14] = [
    [0, 0, 0],       // (the day before the year starts)
    [30, 30, 30],    // Tishri
    [59, 59, 60],    // Heshvan
    [88, 89, 90],    // Kislev
    [117, 118, 119], // Tevet
    [147, 148, 149], // Shevat
    [177, 178, 179], // Adar I
    [206, 207, 208], // Adar II
    [236, 237, 238], // Nisan
    [265, 266, 267], // Iyar
    [295, 296, 297], // Sivan
    [324, 325, 326], // Tammuz
    [354, 355, 356], // Av
    [383, 384, 385], // Elul
];

/// The dates are computed in days, hours and parts, where a part is 1/1080 of an hour
const HOUR_PARTS: i64 = 1080;
const DAY_PARTS: i64 = 24 * HOUR_PARTS;
/// The length of a lunar month
const MONTH_DAYS: i64 = 29;
const MONTH_FRACT: i64 = 12 * HOUR_PARTS + 793;
const MONTH_PARTS: i64 = MONTH_DAYS * DAY_PARTS + MONTH_FRACT;
/// The new moon on the first of Tishri of year 1, counted from noon on the day before
const BAHARAD: i64 = 11 * HOUR_PARTS + 204;
/// The Julian day that day zero of the calendar falls on
const HEBREW_EPOCH: i64 = 347997;

/// `HebrewCalendar::IsLeapYear`: seven years of every nineteen have a leap month
pub(crate) fn is_leap_year(year: i32) -> bool {
    let x = (i64::from(year) * 12 + 17) % i64::from(YEARS_IN_CYCLE);
    x >= if x < 0 { -7 } else { 12 }
}

/// `MonthsInYear`
fn months_in_year(year: i32) -> i32 {
    if is_leap_year(year) { 13 } else { 12 }
}

/// `StartOfYear`: the day a year starts on, counted from the epoch, postponed so that the festivals do not fall on
/// the days they may not
fn start_of_year(year: i32, failed: &mut bool) -> i64 {
    let months = floor_div_i64(235 * i64::from(year) - 234, 19);
    let mut fraction = months * MONTH_FRACT + BAHARAD;
    let mut day = months * 29 + fraction / DAY_PARTS;
    fraction %= DAY_PARTS;

    let weekday = (day % 7) as i32;
    if weekday == 2 || weekday == 4 || weekday == 6 {
        // the first may not fall on a Sunday, a Wednesday or a Friday
        day += 1;
    } else if weekday == 1 && fraction > 15 * HOUR_PARTS + 204 && !is_leap_year(year) {
        // a new moon after 3:11:20am on a Tuesday in a year without a leap month is postponed by two days, which
        // prevents a year of 356 days
        day += 2;
    } else if weekday == 0 && fraction > 21 * HOUR_PARTS + 589 && is_leap_year(year.wrapping_sub(1)) {
        // a new moon after 9:32:43am on a Monday following a year with a leap month is postponed by a day, which
        // prevents a year of 382 days
        day += 1;
    }

    if day > i64::from(i32::MAX) || day < i64::from(i32::MIN) {
        *failed = true;
        return 0;
    }
    day
}

/// `YearType`: whether the year is deficient (0), normal (1) or complete (2)
fn year_type(year: i32, failed: &mut bool) -> usize {
    let next = start_of_year(year.wrapping_add(1), failed);
    let this = start_of_year(year, failed);
    let mut length = (next - this) as i32;
    if length > 380 {
        // a leap month does not change the type
        length -= 30;
    }
    match length {
        353 => 0,
        355 => 2,
        _ => 1,
    }
}

impl System for HebrewSystem {
    fn kind(&self) -> &'static str {
        "hebrew"
    }

    fn handle_get_limit(_cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32 {
        HEBREW_LIMITS[field as usize][ty as usize]
    }

    /// `HebrewCalendar::AddChecked`: adding months has to step over the leap month in the years without one
    fn add_checked(cal: &mut FieldCalendar<Self>, field: Field, amount: i32) {
        if field != Month && field != OrdinalMonth {
            cal.base_add_checked(field, amount);
            return;
        }
        if cal.has_failed_internal() || amount == 0 {
            return;
        }

        let mut month = i64::from(cal.get_checked(Month));
        let mut year = cal.get_checked(Year);
        if cal.has_failed_internal() {
            return;
        }

        let cycle_years = |month: i64| ((month / i64::from(MONTHS_IN_CYCLE)) as i32).wrapping_mul(YEARS_IN_CYCLE);
        if amount > 0 {
            let mut across_adar_1 = month < i64::from(ADAR_1);
            month += i64::from(amount);
            // fast forward over the whole cycles first, which all hold the same number of months
            if month >= i64::from(MONTHS_IN_CYCLE) {
                let Some(years) = try_add(year, cycle_years(month)) else {
                    cal.fail();
                    return;
                };
                year = years;
                month %= i64::from(MONTHS_IN_CYCLE);
            }
            loop {
                if across_adar_1 && month >= i64::from(ADAR_1) && !is_leap_year(year) {
                    month += 1;
                }
                if month <= i64::from(ELUL) {
                    break;
                }
                month -= i64::from(ELUL + 1);
                year = year.wrapping_add(1);
                across_adar_1 = true;
            }
        } else {
            let mut across_adar_1 = month > i64::from(ADAR_1);
            month += i64::from(amount);
            if month <= -i64::from(MONTHS_IN_CYCLE) {
                let Some(years) = try_add(year, cycle_years(month)) else {
                    cal.fail();
                    return;
                };
                year = years;
                month %= i64::from(MONTHS_IN_CYCLE);
            }
            loop {
                if across_adar_1 && month <= i64::from(ADAR_1) && !is_leap_year(year) {
                    month -= 1;
                }
                if month >= 0 {
                    break;
                }
                month += i64::from(ELUL + 1);
                year = year.wrapping_sub(1);
                across_adar_1 = true;
            }
        }

        cal.set_impl(Month, month as i32);
        cal.set_impl(Year, year);
        cal.pin_field(Date);
    }

    /// `HebrewCalendar::HandleComputeMonthStart`
    fn handle_compute_month_start(cal: &mut FieldCalendar<Self>, mut eyear: i32, mut month: i32, _: bool) -> i64 {
        // The months are numbered 0..12 in every year, so a month outside of that range is moved into it a whole
        // year at a time - which is twelve or thirteen months.
        if month <= -MONTHS_IN_CYCLE || month >= MONTHS_IN_CYCLE {
            let Some(years) = try_add(eyear, (month / MONTHS_IN_CYCLE) * YEARS_IN_CYCLE) else {
                cal.fail();
                return 0;
            };
            eyear = years;
            month %= MONTHS_IN_CYCLE;
        }
        while month < 0 {
            match try_add(eyear, -1).and_then(|y| try_add(month, months_in_year(y)).map(|m| (y, m))) {
                Some((y, m)) => {
                    eyear = y;
                    month = m;
                }
                None => {
                    cal.fail();
                    return 0;
                }
            }
        }
        while month > 12 {
            match try_add(month, -months_in_year(eyear)).and_then(|m| try_add(eyear, 1).map(|y| (y, m))) {
                Some((y, m)) => {
                    eyear = y;
                    month = m;
                }
                None => {
                    cal.fail();
                    return 0;
                }
            }
        }

        let mut failure = false;
        let mut day = start_of_year(eyear, &mut failure);
        if month != 0 {
            let ty = year_type(eyear, &mut failure);
            day += i64::from(if is_leap_year(eyear) {
                HEBREW_LEAP_MONTH_START[month as usize][ty]
            } else {
                HEBREW_MONTH_START[month as usize][ty]
            });
        }
        if failure {
            cal.fail();
            return 0;
        }
        day + HEBREW_EPOCH
    }

    /// `HebrewCalendar::HandleGetMonthLength`
    fn handle_get_month_length(cal: &mut FieldCalendar<Self>, mut eyear: i32, mut month: i32) -> i32 {
        // a month outside of the year is moved into it a whole year at a time
        while month < 0 {
            eyear = eyear.wrapping_sub(1);
            month = month.wrapping_add(months_in_year(eyear));
        }
        while month > 12 {
            month = month.wrapping_sub(months_in_year(eyear));
            eyear = eyear.wrapping_add(1);
        }

        if month == HESHVAN || month == KISLEV {
            // only these two vary with the length of the year
            let mut failure = false;
            let ty = year_type(eyear, &mut failure);
            if failure {
                cal.fail();
                return 0;
            }
            return HEBREW_MONTH_LENGTH[month as usize][ty];
        }
        HEBREW_MONTH_LENGTH[month as usize][0]
    }

    /// `HebrewCalendar::HandleGetYearLength`
    fn handle_get_year_length(cal: &mut FieldCalendar<Self>, eyear: i32) -> i32 {
        let mut failure = false;
        let next = start_of_year(eyear.wrapping_add(1), &mut failure);
        let this = start_of_year(eyear, &mut failure);
        let length = (next - this) as i32;
        if failure {
            cal.fail();
            return 0;
        }
        length
    }

    /// `HebrewCalendar::HandleGetExtendedYear`
    fn handle_get_extended_year(cal: &mut FieldCalendar<Self>) -> i32 {
        if cal.newer_field(ExtendedYear, Year) == ExtendedYear {
            return cal.internal_get_or(ExtendedYear, 1);
        }
        cal.internal_get_or(Year, 1)
    }

    /// `HebrewCalendar::HandleComputeFields`
    fn handle_compute_fields(cal: &mut FieldCalendar<Self>, julian_day: i32) {
        let days = i64::from(julian_day) - HEBREW_EPOCH;
        if days > i64::from(i32::MAX) || days < i64::from(i32::MIN) {
            cal.fail();
            return;
        }

        // estimate the year from the number of lunar months that have passed, exactly in parts of a day
        let months = floor_div_i64(days * DAY_PARTS, MONTH_PARTS);
        let mut year = (floor_div_i64(19 * months + 234, 235) + 1) as i32;

        let mut failure = false;
        let mut year_start = start_of_year(year, &mut failure);
        let mut doy = (days - year_start) as i32;
        // the postponement rules make the estimate too high every so often
        while !failure && doy < 1 {
            year = year.wrapping_sub(1);
            year_start = start_of_year(year, &mut failure);
            doy = (days - year_start) as i32;
        }
        let ty = year_type(year, &mut failure);
        if failure {
            cal.fail();
            return;
        }

        let is_leap = is_leap_year(year);
        let month_start = if is_leap {
            &HEBREW_LEAP_MONTH_START
        } else {
            &HEBREW_MONTH_START
        };
        const MONTH_COUNT: usize = 14;
        let mut month: usize = 0;
        while month < MONTH_COUNT && doy > month_start[month][ty] {
            month += 1;
        }
        if month >= MONTH_COUNT || month == 0 {
            // the day is outside of the range that the year can hold, which happens for the extremes of the
            // representable range
            cal.fail();
            return;
        }
        month -= 1;
        let dom = doy - month_start[month][ty];
        let month = month as i32;

        cal.internal_set(Era, 0);
        let min = Self::handle_get_limit(cal, ExtendedYear, LimitType::Minimum);
        let max = Self::handle_get_limit(cal, ExtendedYear, LimitType::Maximum);
        year = year.max(min).min(max);
        cal.internal_set(Year, year);
        cal.internal_set(ExtendedYear, year);
        // the ordinal month skips the leap month in the years that do not have one
        cal.internal_set(OrdinalMonth, if !is_leap && month > ADAR_1 { month - 1 } else { month });
        cal.internal_set(Month, month);
        cal.internal_set(Date, dom);
        cal.internal_set(DayOfYear, doy);
    }
}
