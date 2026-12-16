// Ported from cpp-baseline/extension/icu/datetime/chinese.cpp and include/chinese.hpp @ rust-port-baseline

//! The Chinese calendar (`ChineseCalendar`) and the Korean one (`DangiCalendar`): a lunisolar calendar in which a
//! month starts on the day of a new moon and the year on the second new moon after the winter solstice, with a leap
//! month inserted in the years that hold thirteen new moons between two solstices. The years are counted in sixty
//! year cycles, which the era field holds, with the year within the cycle in the year field.

use super::Field::{self, *};
use super::astronomy::{Astronomer, PI, SYNODIC_MONTH, WINTER_SOLSTICE};
use super::field::{FieldCalendar, LimitType, RESOLVE_REMAP, ResolutionTable, System, try_add, try_multiply};
use super::grego::{
    JULIAN_1970_CE, MILLIS_PER_DAY, MILLIS_PER_HOUR, day_to_year, fields_to_day, floor_div_f64, floor_div_rem_i32,
};
use std::cell::RefCell;

/// `ChineseCalendar` (`dangi == false`) or `DangiCalendar`
#[derive(Debug, Clone)]
pub(crate) struct ChineseSystem {
    dangi: bool,
    /// Whether the year the calendar is set to holds a leap month
    has_leap_month_between_solstices: bool,
}

impl ChineseSystem {
    pub(crate) fn new(dangi: bool) -> Self {
        ChineseSystem {
            dangi,
            has_leap_month_between_solstices: false,
        }
    }

    /// `GetSettingIndex`: the caches are per calendar system, because the two systems compute different values
    fn setting_index(&self) -> usize {
        usize::from(self.dangi)
    }

    /// `GetAstronomerOffset`: the offset of the zone the astronomical calculations are done in
    fn astronomer_offset(&self, millis: f64) -> i32 {
        if !self.dangi {
            return CHINA_OFFSET;
        }
        // `DangiCalendar::GetAstronomerOffset`: Korea used the Chinese offset, then briefly its own, and settled on
        // +09:00 in 1912. The instants are the approximations that ICU uses.
        const YEAR_1897: f64 = (1897 - 1970) as f64 * 365.0 * MILLIS_PER_DAY as f64;
        const YEAR_1898: f64 = (1898 - 1970) as f64 * 365.0 * MILLIS_PER_DAY as f64;
        const YEAR_1912: f64 = (1912 - 1970) as f64 * 365.0 * MILLIS_PER_DAY as f64;
        const OFFSET_7: i32 = 7 * MILLIS_PER_HOUR as i32;
        const OFFSET_8: i32 = 8 * MILLIS_PER_HOUR as i32;
        const OFFSET_9: i32 = 9 * MILLIS_PER_HOUR as i32;

        // the transitions are given in the standard time that was in effect before them
        if millis < YEAR_1897 - f64::from(OFFSET_8) {
            return OFFSET_8;
        }
        if millis < YEAR_1898 - f64::from(OFFSET_7) {
            return OFFSET_7;
        }
        if millis < YEAR_1912 - f64::from(OFFSET_8) {
            return OFFSET_8;
        }
        OFFSET_9
    }

    /// `DaysToMillis`: converts local days in the astronomer zone to an instant
    fn days_to_millis(&self, days: f64) -> f64 {
        let millis = days * MILLIS_PER_DAY as f64;
        millis - f64::from(self.astronomer_offset(millis))
    }

    /// `MillisToDays`
    fn millis_to_days(&self, millis: f64) -> f64 {
        floor_div_f64(
            millis + f64::from(self.astronomer_offset(millis)),
            MILLIS_PER_DAY as f64,
        )
    }

    /// `NewMoonNear`: the local day of the new moon nearest to a day, searching forwards or backwards
    fn new_moon_near(&self, days: f64, after: bool) -> i32 {
        let mut astronomer = Astronomer::new(self.days_to_millis(days));
        self.millis_to_days(astronomer.get_moon_time(0.0, after)) as i32
    }

    /// `GetMajorSolarTerm`: which of the twelve major solar terms a day falls in
    fn major_solar_term(&self, days: i32) -> i32 {
        let mut astronomer = Astronomer::new(self.days_to_millis(f64::from(days)));
        let mut term = ((6.0 * astronomer.get_sun_longitude() / PI) as i32 + 2) % 12;
        if term < 1 {
            term += 12;
        }
        term
    }

    /// `HasNoMajorSolarTerm`: whether a month holds no major solar term, which is what makes it a leap month
    fn has_no_major_solar_term(&self, new_moon: i32) -> bool {
        // a month that holds no major solar term starts and ends in the same one
        self.major_solar_term(new_moon)
            == self.major_solar_term(self.new_moon_near(f64::from(new_moon.wrapping_add(SYNODIC_GAP)), true))
    }

    /// `IsLeapMonthBetween`: whether there is a leap month in the range of months
    fn is_leap_month_between(&self, new_moon1: i32, mut new_moon2: i32) -> bool {
        while new_moon2 >= new_moon1 {
            if self.has_no_major_solar_term(new_moon2) {
                return true;
            }
            new_moon2 = self.new_moon_near(f64::from(new_moon2.wrapping_sub(SYNODIC_GAP)), false);
        }
        false
    }
}

const CHINESE_LIMITS: [[i32; 4]; 24] = [
    [1, 1, 83333, 83333],                   // ERA
    [1, 1, 60, 60],                         // YEAR
    [0, 0, 11, 11],                         // MONTH
    [1, 1, 50, 55],                         // WEEK_OF_YEAR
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
    [0, 0, 1, 1],                           // IS_LEAP_MONTH
    [0, 0, 11, 12],                         // ORDINAL_MONTH
];

/// The Gregorian year that the extended years are counted from, and the one the sixty year cycles are counted from
const CHINESE_EPOCH_YEAR: i32 = 1;
const CYCLE_EPOCH: i32 = -2636;
/// China standard time, which the Chinese calculations are done in
const CHINA_OFFSET: i32 = 8 * MILLIS_PER_HOUR as i32;
/// Enough days to be sure of landing in the next month but not the one after it
const SYNODIC_GAP: i32 = 25;

const fn f(field: Field) -> i32 {
    field as i32
}
const fn r(field: Field) -> i32 {
    RESOLVE_REMAP | field as i32
}

/// `CHINESE_DATE_PRECEDENCE`: the months are identified by a month and a leap month flag rather than by a number
/// alone, so a set leap month flag has to select the day of the month.
const CHINESE_DATE_PRECEDENCE: ResolutionTable = &[
    &[
        &[f(Date)],
        &[f(WeekOfYear), f(DayOfWeek)],
        &[f(WeekOfMonth), f(DayOfWeek)],
        &[f(DayOfWeekInMonth), f(DayOfWeek)],
        &[f(WeekOfYear), f(DowLocal)],
        &[f(WeekOfMonth), f(DowLocal)],
        &[f(DayOfWeekInMonth), f(DowLocal)],
        &[f(DayOfYear)],
        &[r(Date), f(IsLeapMonth)],
    ],
    &[
        &[f(WeekOfYear)],
        &[f(WeekOfMonth)],
        &[f(DayOfWeekInMonth)],
        &[r(DayOfWeekInMonth), f(DayOfWeek)],
        &[r(DayOfWeekInMonth), f(DowLocal)],
    ],
];

//===--------------------------------------------------------------------===//
// The caches of the astronomical events
//===--------------------------------------------------------------------===//

/// `YearCache::SIZE`
const YEAR_CACHE_SIZE: usize = 512;
/// The winter solstice and the new year cache, of each of the two systems
const SOLSTICE: usize = 0;
const NEW_YEAR: usize = 1;

thread_local! {
    /// `GetYearCache`: two calendar systems, each with a cache of solstices and one of new years, of (year, day)
    static YEAR_CACHES: RefCell<Vec<(i32, i32)>> = RefCell::new(vec![(0, 0); 4 * YEAR_CACHE_SIZE]);
}

fn cache_slot(setting: usize, event: usize, year: i32) -> usize {
    (setting * 2 + event) * YEAR_CACHE_SIZE + (year as u32 as usize) % YEAR_CACHE_SIZE
}

/// `TryGetCached`
fn try_get_cached(setting: usize, event: usize, year: i32) -> Option<i32> {
    YEAR_CACHES.with(|cache| {
        let (y, day) = cache.borrow()[cache_slot(setting, event, year)];
        (day != 0 && y == year).then_some(day)
    })
}

/// `PutCached`
fn put_cached(setting: usize, event: usize, year: i32, day: i32) {
    YEAR_CACHES.with(|cache| cache.borrow_mut()[cache_slot(setting, event, year)] = (year, day));
}

/// `SynodicMonthsBetween`: the number of whole lunar months between two days
fn synodic_months_between(day1: i32, day2: i32) -> i32 {
    let months = f64::from(day2.wrapping_sub(day1)) / SYNODIC_MONTH;
    (months + if months >= 0.0 { 0.5 } else { -0.5 }) as i32
}

/// `ChineseCalendar::MonthInfo`: what a date resolves to in this calendar system
#[derive(Debug, Default, Clone, Copy)]
struct MonthInfo {
    month: i32,
    ordinal_month: i32,
    this_moon: i32,
    is_leap_month: bool,
    has_leap_month_between_solstices: bool,
}

type Cal = FieldCalendar<ChineseSystem>;

/// `ChineseCalendar::WinterSolstice`: the local day of the winter solstice of a Gregorian year
fn winter_solstice(cal: &mut Cal, gyear: i32) -> i32 {
    let setting = cal.sys.setting_index();
    if let Some(cached) = try_get_cached(setting, SOLSTICE, gyear) {
        return cached;
    }
    // search forward from the first of December, which is always before the solstice
    let millis = cal.sys.days_to_millis(fields_to_day(gyear, 11, 1) as f64);
    let mut astronomer = Astronomer::new(millis);
    let days = cal.sys.millis_to_days(astronomer.get_sun_time(WINTER_SOLSTICE, true));
    if days < f64::from(i32::MIN) || days > f64::from(i32::MAX) {
        cal.fail();
        return 0;
    }
    let result = days as i32;
    put_cached(setting, SOLSTICE, gyear, result);
    result
}

/// `ChineseCalendar::NewYear`: the local day the Chinese year that falls in a Gregorian year starts on
fn new_year(cal: &mut Cal, gyear: i32) -> i32 {
    let setting = cal.sys.setting_index();
    if let Some(cached) = try_get_cached(setting, NEW_YEAR, gyear) {
        return cached;
    }

    let solstice_before = winter_solstice(cal, gyear.wrapping_sub(1));
    let solstice_after = winter_solstice(cal, gyear);
    let sys = &cal.sys;
    let new_moon1 = sys.new_moon_near(f64::from(solstice_before.wrapping_add(1)), true);
    let new_moon2 = sys.new_moon_near(f64::from(new_moon1.wrapping_add(SYNODIC_GAP)), true);
    let new_moon11 = sys.new_moon_near(f64::from(solstice_after.wrapping_add(1)), false);

    let result = if synodic_months_between(new_moon1, new_moon11) == 12
        && (sys.has_no_major_solar_term(new_moon1) || sys.has_no_major_solar_term(new_moon2))
    {
        // one of the two months is a leap month, so the year starts a month later
        sys.new_moon_near(f64::from(new_moon2.wrapping_add(SYNODIC_GAP)), true)
    } else {
        new_moon2
    };
    put_cached(setting, NEW_YEAR, gyear, result);
    result
}

/// `ChineseCalendar::ComputeMonthInfo`: resolves a local day into the month it belongs to
fn compute_month_info(cal: &mut Cal, gyear: i32, days: i32) -> MonthInfo {
    let mut result = MonthInfo::default();

    // the solstices bound the year: month 11 is the one that holds the solstice
    let solstice_before;
    let mut solstice_after = winter_solstice(cal, gyear);
    if days < solstice_after {
        solstice_before = winter_solstice(cal, gyear.wrapping_sub(1));
    } else {
        solstice_before = solstice_after;
        solstice_after = winter_solstice(cal, gyear.wrapping_add(1));
    }
    if !(solstice_before <= days && days < solstice_after) {
        cal.fail();
        return result;
    }

    let first_moon = cal.sys.new_moon_near(f64::from(solstice_before.wrapping_add(1)), true);
    let last_moon = cal.sys.new_moon_near(f64::from(solstice_after.wrapping_add(1)), false);
    result.this_moon = cal.sys.new_moon_near(f64::from(days.wrapping_add(1)), false);
    // thirteen new moons between the solstices means one of the months is a leap month
    result.has_leap_month_between_solstices = synodic_months_between(first_moon, last_moon) == 12;
    result.month = synodic_months_between(first_moon, result.this_moon);

    let mut new_year_day = new_year(cal, gyear);
    if days < new_year_day {
        new_year_day = new_year(cal, gyear.wrapping_sub(1));
    }

    let sys = &cal.sys;
    if result.has_leap_month_between_solstices && sys.is_leap_month_between(first_moon, result.this_moon) {
        result.month -= 1;
    }
    if result.month < 1 {
        result.month += 12;
    }
    result.ordinal_month = synodic_months_between(new_year_day, result.this_moon);
    if result.ordinal_month < 0 {
        result.ordinal_month += 12;
    }
    result.is_leap_month = result.has_leap_month_between_solstices
        && sys.has_no_major_solar_term(result.this_moon)
        && !sys.is_leap_month_between(
            first_moon,
            sys.new_moon_near(f64::from(result.this_moon.wrapping_sub(SYNODIC_GAP)), false),
        );
    result
}

/// `ChineseCalendar::ComputeMonthStart`: the Julian day of the start of a month, taking the leap month into account
fn compute_month_start(cal: &mut Cal, mut eyear: i32, mut month: i32, is_leap_month: bool) -> i64 {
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

    let new_year_day = new_year(cal, eyear);
    let mut new_moon = cal
        .sys
        .new_moon_near(f64::from(new_year_day.wrapping_add(month.wrapping_mul(29))), true);
    if cal.has_failed_internal() {
        return 0;
    }
    let (month_year, _doy) = day_to_year(new_moon);
    let month_info = compute_month_info(cal, month_year, new_moon);
    if cal.has_failed_internal() {
        return 0;
    }
    if month != month_info.month - 1 || is_leap_month != month_info.is_leap_month {
        // the estimate landed in the month before the one that was asked for
        new_moon = cal
            .sys
            .new_moon_near(f64::from(new_moon.wrapping_add(SYNODIC_GAP)), true);
    }

    match try_add(new_moon.wrapping_sub(1), JULIAN_1970_CE) {
        Some(julian_day) => i64::from(julian_day),
        None => {
            cal.fail();
            0
        }
    }
}

/// `ChineseCalendar::GetMonthLength`
fn month_length(cal: &mut Cal, eyear: i32, month: i32, is_leap_month: bool) -> i32 {
    let mut start = compute_month_start(cal, eyear, month, is_leap_month) as i32;
    if cal.has_failed_internal() {
        return 0;
    }
    start = start - JULIAN_1970_CE + 1;
    cal.sys
        .new_moon_near(f64::from(start.wrapping_add(SYNODIC_GAP)), true)
        .wrapping_sub(start)
}

/// `ChineseCalendar::OffsetMonth`: moves the calendar to the same day of a month a number of months away
fn offset_month(cal: &mut Cal, new_moon: i32, dom: i32, delta: i32) {
    // move to the middle of the month before the one that is wanted, then find its new moon
    let value = f64::from(new_moon) + SYNODIC_MONTH * (f64::from(delta) - 0.5);
    if value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        cal.fail();
        return;
    }
    let new_moon = cal.sys.new_moon_near(f64::from(value as i32), true);

    let Some(julian_day) = try_add(new_moon, JULIAN_1970_CE - 1).and_then(|jd| try_add(jd, dom)) else {
        cal.fail();
        return;
    };

    // every month is 29 or 30 days long, so pinning the day only has to handle the thirtieth
    if dom > 29 {
        cal.set_impl(JulianDay, julian_day - 1);
        cal.complete();
        if actual_maximum(cal, Date) >= dom {
            cal.set_impl(JulianDay, julian_day);
        }
    } else {
        cal.set_impl(JulianDay, julian_day);
    }
}

/// `ChineseCalendar::GetActualMaximum`
fn actual_maximum(cal: &mut Cal, field: Field) -> i32 {
    if field != Date {
        return cal.base_get_actual_maximum(field);
    }
    cal.clear_failure();
    let mut work = cal.clone();
    work.prepare_get_actual(field, false);
    let year = work.get_impl(ExtendedYear);
    let month = work.get_impl(Month);
    let leap = work.get_impl(IsLeapMonth) != 0;
    month_length(cal, year, month, leap)
}

impl System for ChineseSystem {
    fn kind(&self) -> &'static str {
        if self.dangi { "dangi" } else { "chinese" }
    }

    fn date_precedence() -> ResolutionTable {
        CHINESE_DATE_PRECEDENCE
    }

    fn handle_get_limit(_cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32 {
        CHINESE_LIMITS[field as usize][ty as usize]
    }

    /// `ChineseCalendar::HandleComputeFields`
    fn handle_compute_fields(cal: &mut Cal, julian_day: i32) {
        let Some(days) = try_add(julian_day, -JULIAN_1970_CE) else {
            cal.fail();
            return;
        };
        let gyear = cal.gregorian_year;
        let gmonth = cal.gregorian_month;

        let month_info = compute_month_info(cal, gyear, days);
        if cal.has_failed_internal() {
            return;
        }
        cal.sys.has_leap_month_between_solstices = month_info.has_leap_month_between_solstices;

        let (Some(mut eyear), Some(mut cycle_year)) =
            (try_add(gyear, -CHINESE_EPOCH_YEAR), try_add(gyear, -CYCLE_EPOCH))
        else {
            cal.fail();
            return;
        };
        // the last months of a Chinese year fall in the next Gregorian one
        if month_info.month < 11 || gmonth >= 6 {
            match (try_add(eyear, 1), try_add(cycle_year, 1)) {
                (Some(e), Some(c)) => {
                    eyear = e;
                    cycle_year = c;
                }
                _ => {
                    cal.fail();
                    return;
                }
            }
        }

        let dom = days.wrapping_sub(month_info.this_moon).wrapping_add(1);
        let (mut cycle, mut year_of_cycle) = floor_div_rem_i32(cycle_year - 1, 60);

        let mut new_year_day = new_year(cal, gyear);
        if days < new_year_day {
            new_year_day = new_year(cal, gyear.wrapping_sub(1));
        }
        if cal.has_failed_internal() {
            return;
        }
        cycle += 1;
        year_of_cycle += 1;
        let doy = days.wrapping_sub(new_year_day).wrapping_add(1);

        let min = Self::handle_get_limit(cal, ExtendedYear, LimitType::Minimum);
        let max = Self::handle_get_limit(cal, ExtendedYear, LimitType::Maximum);
        eyear = eyear.max(min).min(max);

        cal.internal_set(Month, month_info.month - 1);
        cal.internal_set(OrdinalMonth, month_info.ordinal_month);
        cal.internal_set(IsLeapMonth, i32::from(month_info.is_leap_month));
        cal.internal_set(ExtendedYear, eyear);
        cal.internal_set(Era, cycle);
        cal.internal_set(Year, year_of_cycle);
        cal.internal_set(Date, dom);
        cal.internal_set(DayOfYear, doy);
    }

    /// `ChineseCalendar::HandleGetExtendedYear`
    fn handle_get_extended_year(cal: &mut Cal) -> i32 {
        // the extended year is a Gregorian year, unless the era and the year within its cycle were set more recently
        if cal.newer_field(ExtendedYear, cal.newer_field(Era, Year)) == ExtendedYear {
            return cal.internal_get_or(ExtendedYear, 1);
        }
        let cycle = cal.internal_get_or(Era, 1);
        let year = cal.internal_get_or(Year, 1);
        match try_add(cycle, -1)
            .and_then(|c| try_multiply(c, 60))
            .and_then(|c| try_add(year, c))
            .and_then(|y| try_add(y, CYCLE_EPOCH - CHINESE_EPOCH_YEAR))
        {
            Some(year) => year,
            None => {
                cal.fail();
                0
            }
        }
    }

    /// `ChineseCalendar::HandleComputeMonthStart`
    fn handle_compute_month_start(cal: &mut Cal, eyear: i32, month: i32, use_month: bool) -> i64 {
        let is_leap_month = use_month && cal.internal_get(IsLeapMonth) != 0;
        compute_month_start(cal, eyear, month, is_leap_month)
    }

    /// `ChineseCalendar::HandleGetMonthLength`
    fn handle_get_month_length(cal: &mut Cal, eyear: i32, month: i32) -> i32 {
        let leap = cal.internal_get(IsLeapMonth) == 1;
        month_length(cal, eyear, month, leap)
    }

    /// `ChineseCalendar::AddChecked`: adding months has to follow the new moons rather than a fixed number of days
    fn add_checked(cal: &mut Cal, field: Field, amount: i32) {
        if field != Month && field != OrdinalMonth {
            cal.base_add_checked(field, amount);
            return;
        }
        if cal.has_failed_internal() || amount == 0 {
            return;
        }
        let dom = cal.get_checked(Date);
        let day = cal.get_checked(JulianDay).wrapping_sub(JULIAN_1970_CE);
        if cal.has_failed_internal() {
            return;
        }
        offset_month(cal, day.wrapping_sub(dom).wrapping_add(1), dom, amount);
    }

    fn actual_maximum(cal: &mut Cal, field: Field) -> i32 {
        actual_maximum(cal, field)
    }
}
