// Ported from cpp-baseline/extension/icu/datetime/islamic.cpp and include/islamic.hpp @ rust-port-baseline

//! The Islamic (Hijri) calendars: the tabular civil one (`IslamicCivilCalendar`) and the one reckoned from the
//! Thursday (`IslamicTBLACalendar`), the observed one in which a month starts when the new moon is first visible
//! (`IslamicCalendar`, `IslamicRGSACalendar`), and Umm al-Qura (`IslamicUmalquraCalendar`), which follows a table of
//! observed month lengths for the years 1300 to 1600.

// the loops end on a NaN, as the C++ do-while loops do, hence `!(a >= b)`
#![allow(clippy::neg_cmp_op_on_partial_ord)]

use super::Field::{self, *};
use super::astronomy::{Astronomer, PI, SYNODIC_MONTH};
use super::field::{FieldCalendar, LimitType, System, try_add, try_multiply};
use super::grego::{MILLIS_PER_DAY, floor_div_i64};
use std::cell::RefCell;

/// Which subclass of `IslamicCivilCalendar` this is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IslamicKind {
    Civil,
    Tbla,
    Islamic,
    Rgsa,
    Umalqura,
}

#[derive(Debug, Clone)]
pub(crate) struct IslamicSystem(pub(crate) IslamicKind);

const ISLAMIC_LIMITS: [[i32; 4]; 24] = [
    [0, 0, 0, 0],             // ERA
    [1, 1, 5000000, 5000000], // YEAR
    [0, 0, 11, 11],           // MONTH
    [1, 1, 50, 51],           // WEEK_OF_YEAR
    [-1, -1, -1, -1],         // WEEK_OF_MONTH
    [1, 1, 29, 31],           // DATE - 31 rather than 30 to work around a calendar implementation bug
    [1, 1, 354, 355],         // DAY_OF_YEAR
    [-1, -1, -1, -1],         // DAY_OF_WEEK
    [-1, -1, 5, 5],           // DAY_OF_WEEK_IN_MONTH
    [-1, -1, -1, -1],         // AM_PM
    [-1, -1, -1, -1],         // HOUR
    [-1, -1, -1, -1],         // HOUR_OF_DAY
    [-1, -1, -1, -1],         // MINUTE
    [-1, -1, -1, -1],         // SECOND
    [-1, -1, -1, -1],         // MILLISECOND
    [-1, -1, -1, -1],         // ZONE_OFFSET
    [-1, -1, -1, -1],         // DST_OFFSET
    [1, 1, 5000000, 5000000], // YEAR_WOY
    [-1, -1, -1, -1],         // DOW_LOCAL
    [1, 1, 5000000, 5000000], // EXTENDED_YEAR
    [-1, -1, -1, -1],         // JULIAN_DAY
    [-1, -1, -1, -1],         // MILLISECONDS_IN_DAY
    [-1, -1, -1, -1],         // IS_LEAP_MONTH
    [0, 0, 11, 11],           // ORDINAL_MONTH
];

/// The last month of the year, which is the one that gains a day in a leap year
const DHU_AL_HIJJAH: i32 = 11;

/// `IsCivilLeapYear`: eleven years of every thirty year cycle are a day longer
fn is_civil_leap_year(year: i32) -> bool {
    14i32.wrapping_add(11i32.wrapping_mul(year)) % 30 < 11
}

/// `IslamicCivilCalendar::YearStart`
fn civil_year_start(year: i32) -> i64 {
    354 * (i64::from(year) - 1) + floor_div_i64(3 + 11 * i64::from(year), 30)
}

/// `IslamicCivilCalendar::MonthStart`: the months alternate between 30 and 29 days, which averages to 29.5
fn civil_month_start(year: i32, month: i32) -> i64 {
    (29.5 * f64::from(month)).ceil() as i64 + 354 * (i64::from(year) - 1) + floor_div_i64(11 * i64::from(year) + 3, 30)
}

/// `IslamicCivilCalendar::HandleGetMonthLength`
fn civil_month_length(eyear: i32, month: i32) -> i32 {
    let mut length = 29 + month.wrapping_add(1) % 2;
    if month == DHU_AL_HIJJAH && is_civil_leap_year(eyear) {
        length += 1;
    }
    length
}

/// `IslamicCivilCalendar::HandleGetYearLength`
fn civil_year_length(eyear: i32) -> i32 {
    354 + if is_civil_leap_year(eyear) { 1 } else { 0 }
}

//===--------------------------------------------------------------------===//
// Observed
//===--------------------------------------------------------------------===//

/// The instant of the Hijra, which the months are counted from
const HIJRA_MILLIS: f64 = -42521587200000.0;

/// `MoonAge`: the angle between the moon and the sun in degrees, in the range -180..180, which is negative before
/// the new moon and positive after it
fn moon_age(millis: f64) -> f64 {
    let mut astronomer = Astronomer::new(millis);
    let mut age = astronomer.get_moon_age() * 180.0 / PI;
    if age > 180.0 {
        age -= 360.0;
    }
    age
}

const CACHE_SIZE: usize = 512;

thread_local! {
    /// `TrueMonthStart`'s direct mapped cache of (month, start)
    static TRUE_MONTH_START_CACHE: RefCell<Vec<(i32, i64)>> = RefCell::new(vec![(0, 0); CACHE_SIZE]);
}

/// `TrueMonthStart`: the day the given month starts on, counted from the Hijra. This is the day after the new moon
/// was first visible at sunset. The results are cached, as ICU caches them.
fn true_month_start(month: i32) -> i64 {
    let slot = (month as u32 as usize) % CACHE_SIZE;
    if let Some(start) = TRUE_MONTH_START_CACHE.with(|cache| {
        let entry = cache.borrow()[slot];
        (entry.1 != 0 && entry.0 == month).then_some(entry.1)
    }) {
        return start;
    }
    let start = compute_true_month_start(month);
    TRUE_MONTH_START_CACHE.with(|cache| cache.borrow_mut()[slot] = (month, start));
    start
}

/// `ComputeTrueMonthStart`
fn compute_true_month_start(month: i32) -> i64 {
    // guess when the month started from the average length of a lunar month, then walk to the day the moon was
    // actually new
    let mut origin = HIJRA_MILLIS + (f64::from(month) * SYNODIC_MONTH).floor() * MILLIS_PER_DAY as f64;
    let mut age = moon_age(origin);
    if age >= 0.0 {
        // the month had already started
        loop {
            origin -= MILLIS_PER_DAY as f64;
            age = moon_age(origin);
            if !(age >= 0.0) {
                break;
            }
        }
    } else {
        // the previous month had not ended yet
        loop {
            origin += MILLIS_PER_DAY as f64;
            age = moon_age(origin);
            if !(age < 0.0) {
                break;
            }
        }
    }
    floor_div_i64((origin as i64).wrapping_sub(HIJRA_MILLIS as i64), MILLIS_PER_DAY) + 1
}

//===--------------------------------------------------------------------===//
// Umm al-Qura
//===--------------------------------------------------------------------===//

/// The range of years that the table covers
const TABLE_START: i32 = 1300;
const TABLE_END: i32 = 1600;

/// `UMALQURA_MONTH_LENGTHS`: the observed length of every month of the years 1300 to 1600, one bit per month with
/// the first month of the year in the most significant of the twelve bits
#[rustfmt::skip]
const UMALQURA_MONTH_LENGTHS: [u16; 301] = [
    0x0AAA, 0x0D54, 0x0EC9, 0x06D4, 0x06EA, 0x036C, 0x0AAD, 0x0555, 0x06A9, 0x0792, 0x0BA9, 0x05D4, 0x0ADA, 0x055C,
    0x0D2D, 0x0695, 0x074A, 0x0B54, 0x0B6A, 0x05AD, 0x04AE, 0x0A4F, 0x0517, 0x068B, 0x06A5, 0x0AD5, 0x02D6, 0x095B,
    0x049D, 0x0A4D, 0x0D26, 0x0D95, 0x05AC, 0x09B6, 0x02BA, 0x0A5B, 0x052B, 0x0A95, 0x06CA, 0x0AE9, 0x02F4, 0x0976,
    0x02B6, 0x0956, 0x0ACA, 0x0BA4, 0x0BD2, 0x05D9, 0x02DC, 0x096D, 0x054D, 0x0AA5, 0x0B52, 0x0BA5, 0x05B4, 0x09B6,
    0x0557, 0x0297, 0x054B, 0x06A3, 0x0752, 0x0B65, 0x056A, 0x0AAB, 0x052B, 0x0C95, 0x0D4A, 0x0DA5, 0x05CA, 0x0AD6,
    0x0957, 0x04AB, 0x094B, 0x0AA5, 0x0B52, 0x0B6A, 0x0575, 0x0276, 0x08B7, 0x045B, 0x0555, 0x05A9, 0x05B4, 0x09DA,
    0x04DD, 0x026E, 0x0936, 0x0AAA, 0x0D54, 0x0DB2, 0x05D5, 0x02DA, 0x095B, 0x04AB, 0x0A55, 0x0B49, 0x0B64, 0x0B71,
    0x05B4, 0x0AB5, 0x0A55, 0x0D25, 0x0E92, 0x0EC9, 0x06D4, 0x0AE9, 0x096B, 0x04AB, 0x0A93, 0x0D49, 0x0DA4, 0x0DB2,
    0x0AB9, 0x04BA, 0x0A5B, 0x052B, 0x0A95, 0x0B2A, 0x0B55, 0x055C, 0x04BD, 0x023D, 0x091D, 0x0A95, 0x0B4A, 0x0B5A,
    0x056D, 0x02B6, 0x093B, 0x049B, 0x0655, 0x06A9, 0x0754, 0x0B6A, 0x056C, 0x0AAD, 0x0555, 0x0B29, 0x0B92, 0x0BA9,
    0x05D4, 0x0ADA, 0x055A, 0x0AAB, 0x0595, 0x0749, 0x0764, 0x0BAA, 0x05B5, 0x02B6, 0x0A56, 0x0E4D, 0x0B25, 0x0B52,
    0x0B6A, 0x05AD, 0x02AE, 0x092F, 0x0497, 0x064B, 0x06A5, 0x06AC, 0x0AD6, 0x055D, 0x049D, 0x0A4D, 0x0D16, 0x0D95,
    0x05AA, 0x05B5, 0x02DA, 0x095B, 0x04AD, 0x0595, 0x06CA, 0x06E4, 0x0AEA, 0x04F5, 0x02B6, 0x0956, 0x0AAA, 0x0B54,
    0x0BD2, 0x05D9, 0x02EA, 0x096D, 0x04AD, 0x0A95, 0x0B4A, 0x0BA5, 0x05B2, 0x09B5, 0x04D6, 0x0A97, 0x0547, 0x0693,
    0x0749, 0x0B55, 0x056A, 0x0A6B, 0x052B, 0x0A8B, 0x0D46, 0x0DA3, 0x05CA, 0x0AD6, 0x04DB, 0x026B, 0x094B, 0x0AA5,
    0x0B52, 0x0B69, 0x0575, 0x0176, 0x08B7, 0x025B, 0x052B, 0x0565, 0x05B4, 0x09DA, 0x04ED, 0x016D, 0x08B6, 0x0AA6,
    0x0D52, 0x0DA9, 0x05D4, 0x0ADA, 0x095B, 0x04AB, 0x0653, 0x0729, 0x0762, 0x0BA9, 0x05B2, 0x0AB5, 0x0555, 0x0B25,
    0x0D92, 0x0EC9, 0x06D2, 0x0AE9, 0x056B, 0x04AB, 0x0A55, 0x0D29, 0x0D54, 0x0DAA, 0x09B5, 0x04BA, 0x0A3B, 0x049B,
    0x0A4D, 0x0AAA, 0x0AD5, 0x02DA, 0x095D, 0x045E, 0x0A2E, 0x0C9A, 0x0D55, 0x06B2, 0x06B9, 0x04BA, 0x0A5D, 0x052D,
    0x0A95, 0x0B52, 0x0BA8, 0x0BB4, 0x05B9, 0x02DA, 0x095A, 0x0B4A, 0x0DA4, 0x0ED1, 0x06E8, 0x0B6A, 0x056D, 0x0535,
    0x0695, 0x0D4A, 0x0DA8, 0x0DD4, 0x06DA, 0x055B, 0x029D, 0x062B, 0x0B15, 0x0B4A, 0x0B95, 0x05AA, 0x0AAE, 0x092E,
    0x0C8F, 0x0527, 0x0695, 0x06AA, 0x0AD6, 0x055D, 0x029D,
];

/// `UMALQURA_YEAR_START_FIX`
#[rustfmt::skip]
const UMALQURA_YEAR_START_FIX: [i8; 301] = [
    0, 0,  -1, 0,  -1, 0,  0,  0,  0,  0,  -1, 0,  0,  0,  0,  0,  0, 0,  -1, 0,  1,  0,  1,  1,  0, 0,  0,  0,
    1, 0,  0,  0,  0,  0,  0,  0,  1,  0,  0,  0,  0,  0,  1,  0,  0, -1, -1, 0,  0,  0,  1,  0,  0, -1, 0,  0,
    0, 1,  1,  0,  0,  0,  0,  0,  0,  0,  0,  -1, 0,  0,  0,  1,  1, 0,  0,  -1, 0,  1,  0,  1,  1, 0,  0,  -1,
    0, 1,  0,  0,  0,  -1, 0,  1,  0,  1,  0,  0,  0,  -1, 0,  0,  0, 0,  -1, -1, 0,  -1, 0,  1,  0, 0,  0,  -1,
    0, 0,  0,  1,  0,  0,  0,  0,  0,  1,  0,  0,  -1, -1, 0,  0,  0, 1,  0,  0,  -1, -1, 0,  -1, 0, 0,  -1, -1,
    0, -1, 0,  -1, 0,  0,  -1, -1, 0,  0,  0,  0,  0,  0,  -1, 0,  1, 0,  1,  1,  0,  0,  -1, 0,  1, 0,  0,  0,
    0, 0,  1,  0,  1,  0,  0,  0,  -1, 0,  1,  0,  0,  -1, -1, 0,  0, 0,  1,  0,  0,  0,  0,  0,  0, 0,  1,  0,
    0, 0,  0,  0,  1,  0,  0,  -1, 0,  0,  0,  1,  1,  0,  0,  -1, 0, 1,  0,  1,  1,  0,  0,  0,  0, 1,  0,  0,
    0, -1, 0,  0,  0,  1,  0,  0,  0,  -1, 0,  0,  0,  0,  0,  -1, 0, -1, 0,  1,  0,  0,  0,  -1, 0, 1,  0,  1,
    0, 0,  0,  0,  0,  1,  0,  0,  -1, 0,  0,  0,  0,  1,  0,  0,  0, -1, 0,  0,  0,  0,  -1, -1, 0, -1, 0,  1,
    0, 0,  -1, -1, 0,  0,  1,  1,  0,  0,  -1, 0,  0,  0,  0,  1,  0, 0,  0,  0,  1,
];

/// `IslamicUmalquraCalendar::HandleGetMonthLength`
fn umalqura_month_length(eyear: i32, month: i32) -> i32 {
    if !(TABLE_START..=TABLE_END).contains(&eyear) {
        return civil_month_length(eyear, month);
    }
    // (a month outside 0..11, which C++ shifts by an out of range amount, has no bit here)
    let mask = 1u32.checked_shl(11i32.wrapping_sub(month) as u32).unwrap_or(0) as u16;
    if UMALQURA_MONTH_LENGTHS[(eyear - TABLE_START) as usize] & mask != 0 {
        30
    } else {
        29
    }
}

/// `IslamicUmalquraCalendar::HandleGetYearLength`
fn umalqura_year_length(eyear: i32) -> i32 {
    if !(TABLE_START..=TABLE_END).contains(&eyear) {
        return civil_year_length(eyear);
    }
    (0..12).map(|i| umalqura_month_length(eyear, i)).sum()
}

/// `IslamicUmalquraCalendar::YearStart`
fn umalqura_year_start(year: i32) -> i64 {
    if !(TABLE_START..=TABLE_END).contains(&year) {
        return civil_year_start(year);
    }
    let year = year - TABLE_START;
    // a rounded least squares fit of the dates that follow from the observed month lengths, with a correction for
    // the years it does not land on
    let estimate = ((354.36720 * f64::from(year)) + 460322.05).round() as i64;
    estimate + i64::from(UMALQURA_YEAR_START_FIX[year as usize])
}

/// `IslamicUmalquraCalendar::MonthStart`
fn umalqura_month_start(year: i32, month: i32) -> i64 {
    let mut start = umalqura_year_start(year);
    for i in 0..month {
        start += i64::from(umalqura_month_length(year, i));
    }
    start
}

//===--------------------------------------------------------------------===//
// The virtual methods, by kind
//===--------------------------------------------------------------------===//

impl IslamicSystem {
    /// `GetEpoch`: the Julian day that the epoch falls on. The civil calendar starts on the Friday.
    fn epoch(&self) -> i32 {
        match self.0 {
            IslamicKind::Tbla => 1948439,
            _ => 1948440,
        }
    }

    fn is_observed(&self) -> bool {
        matches!(self.0, IslamicKind::Islamic | IslamicKind::Rgsa)
    }
}

/// `YearStart`: the day the year starts on, counted from the epoch
fn year_start(cal: &FieldCalendar<IslamicSystem>, year: i32) -> i64 {
    match cal.sys.0 {
        IslamicKind::Civil | IslamicKind::Tbla => civil_year_start(year),
        // `IslamicCalendar::YearStart`
        IslamicKind::Islamic | IslamicKind::Rgsa => true_month_start(12i32.wrapping_mul(year.wrapping_sub(1))),
        IslamicKind::Umalqura => umalqura_year_start(year),
    }
}

/// `MonthStart`: the day a 0-based month starts on, counted from the epoch
fn month_start(cal: &mut FieldCalendar<IslamicSystem>, year: i32, month: i32) -> i64 {
    match cal.sys.0 {
        IslamicKind::Civil | IslamicKind::Tbla => civil_month_start(year, month),
        // `IslamicCalendar::MonthStart`
        IslamicKind::Islamic | IslamicKind::Rgsa => {
            match try_add(year, -1)
                .and_then(|m| try_multiply(m, 12))
                .and_then(|m| try_add(m, month))
            {
                Some(months) => true_month_start(months),
                None => {
                    cal.fail();
                    0
                }
            }
        }
        IslamicKind::Umalqura => umalqura_month_start(year, month),
    }
}

/// `IslamicCivilCalendar::HandleComputeFields`
fn civil_compute_fields(cal: &mut FieldCalendar<IslamicSystem>, julian_day: i32) {
    let days = i64::from(julian_day) - i64::from(cal.sys.epoch());
    let year = floor_div_i64(30 * days + 10646, 10631);
    let mut month = ((days as f64 - 29.0 - year_start(cal, year as i32) as f64) / 29.5).ceil() as i32;
    month = month.min(11);

    let dom = (days - month_start(cal, year as i32, month)) + 1;
    let doy = (days - month_start(cal, year as i32, 0)) + 1;
    if dom > i64::from(i32::MAX) || dom < i64::from(i32::MIN) || doy > i64::from(i32::MAX) || doy < i64::from(i32::MIN)
    {
        cal.fail();
        return;
    }

    cal.internal_set(Era, 0);
    cal.internal_set(Year, year as i32);
    cal.internal_set(ExtendedYear, year as i32);
    cal.internal_set(Month, month);
    cal.internal_set(OrdinalMonth, month);
    cal.internal_set(Date, dom as i32);
    cal.internal_set(DayOfYear, doy as i32);
}

/// `IslamicCalendar::HandleComputeFields`
fn observed_compute_fields(cal: &mut FieldCalendar<IslamicSystem>, julian_day: i32) {
    let days = (i64::from(julian_day) - i64::from(cal.sys.epoch())) as i32;
    // guess how many whole months have passed, then correct the guess
    let mut month = (f64::from(days) / SYNODIC_MONTH).floor() as i32;
    let start_date = (f64::from(month) * SYNODIC_MONTH).floor() as i32;
    if days.wrapping_sub(start_date) >= 25 && moon_age(cal.time_internal() as f64) > 0.0 {
        // the day is near the end of the month, so assume the next one and search backwards
        month = month.wrapping_add(1);
    }
    while true_month_start(month) > i64::from(days) {
        month = month.wrapping_sub(1);
    }

    let year = if month >= 0 { (month / 12) + 1 } else { (month + 1) / 12 };
    let month = ((month % 12) + 12) % 12;
    let dom = (i64::from(days) - month_start(cal, year, month)) + 1;
    let doy = (i64::from(days) - month_start(cal, year, 0)) + 1;
    if dom > i64::from(i32::MAX) || dom < i64::from(i32::MIN) || doy > i64::from(i32::MAX) || doy < i64::from(i32::MIN)
    {
        cal.fail();
        return;
    }

    cal.internal_set(Era, 0);
    cal.internal_set(Year, year);
    cal.internal_set(ExtendedYear, year);
    cal.internal_set(Month, month);
    cal.internal_set(OrdinalMonth, month);
    cal.internal_set(Date, dom as i32);
    cal.internal_set(DayOfYear, doy as i32);
}

/// `IslamicUmalquraCalendar::HandleComputeFields`
fn umalqura_compute_fields(cal: &mut FieldCalendar<IslamicSystem>, julian_day: i32) {
    let days = (i64::from(julian_day) - i64::from(cal.sys.epoch())) as i32;
    if i64::from(days) < umalqura_year_start(TABLE_START) {
        civil_compute_fields(cal, julian_day);
        return;
    }

    // estimate a year that is close to but not greater than the real one, by inverting the least squares fit that
    // the year start uses, and then walk forward
    let mut year = ((f64::from(days) - (460322.05 + 0.5)) / 354.36720) as i32 + TABLE_START - 1;
    let mut month = 0;
    let mut remaining = 1;
    while remaining > 0 {
        year += 1;
        remaining = days - umalqura_year_start(year) as i32 + 1;
        let length = umalqura_year_length(year);
        if remaining == length {
            month = 11;
            break;
        }
        if remaining < length {
            let mut month_length = umalqura_month_length(year, month);
            month = 0;
            while remaining > month_length {
                remaining -= month_length;
                month += 1;
                month_length = umalqura_month_length(year, month);
            }
            break;
        }
    }

    let dom = days - umalqura_month_start(year, month) as i32 + 1;
    let doy = days - umalqura_month_start(year, 0) as i32 + 1;

    cal.internal_set(Era, 0);
    cal.internal_set(Year, year);
    cal.internal_set(ExtendedYear, year);
    cal.internal_set(Month, month);
    cal.internal_set(OrdinalMonth, month);
    cal.internal_set(Date, dom);
    cal.internal_set(DayOfYear, doy);
}

impl System for IslamicSystem {
    fn kind(&self) -> &'static str {
        match self.0 {
            IslamicKind::Civil => "islamic-civil",
            IslamicKind::Tbla => "islamic-tbla",
            IslamicKind::Islamic => "islamic",
            IslamicKind::Rgsa => "islamic-rgsa",
            IslamicKind::Umalqura => "islamic-umalqura",
        }
    }

    fn handle_get_limit(_cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32 {
        ISLAMIC_LIMITS[field as usize][ty as usize]
    }

    /// `IslamicCivilCalendar::HandleComputeMonthStart`
    fn handle_compute_month_start(cal: &mut FieldCalendar<Self>, mut eyear: i32, mut month: i32, _: bool) -> i64 {
        // the field resolution can ask for months outside of a year, which the month start does not handle, so they
        // are moved into range first
        if month > 11 {
            let years = i64::from(eyear) + i64::from(month / 12);
            if years > i64::from(i32::MAX) || years < i64::from(i32::MIN) {
                cal.fail();
                return 0;
            }
            eyear = years as i32;
            month %= 12;
        } else if month < 0 {
            month += 1;
            let years = i64::from(eyear) + i64::from(month / 12) - 1;
            if years > i64::from(i32::MAX) || years < i64::from(i32::MIN) {
                cal.fail();
                return 0;
            }
            eyear = years as i32;
            month = (month % 12) + 11;
        }
        month_start(cal, eyear, month) + i64::from(cal.sys.epoch()) - 1
    }

    fn handle_get_month_length(cal: &mut FieldCalendar<Self>, eyear: i32, month: i32) -> i32 {
        match cal.sys.0 {
            IslamicKind::Civil | IslamicKind::Tbla => civil_month_length(eyear, month),
            IslamicKind::Islamic | IslamicKind::Rgsa => {
                // `IslamicCalendar::HandleGetMonthLength`
                let month = 12i32.wrapping_mul(eyear.wrapping_sub(1)).wrapping_add(month);
                (true_month_start(month.wrapping_add(1)) - true_month_start(month)) as i32
            }
            IslamicKind::Umalqura => umalqura_month_length(eyear, month),
        }
    }

    fn handle_get_year_length(cal: &mut FieldCalendar<Self>, eyear: i32) -> i32 {
        match cal.sys.0 {
            IslamicKind::Civil | IslamicKind::Tbla => civil_year_length(eyear),
            IslamicKind::Islamic | IslamicKind::Rgsa => {
                // `IslamicCalendar::HandleGetYearLength`
                let month = 12i32.wrapping_mul(eyear.wrapping_sub(1));
                (true_month_start(month.wrapping_add(12)) - true_month_start(month)) as i32
            }
            IslamicKind::Umalqura => umalqura_year_length(eyear),
        }
    }

    /// `IslamicCivilCalendar::HandleGetExtendedYear`
    fn handle_get_extended_year(cal: &mut FieldCalendar<Self>) -> i32 {
        if cal.newer_field(ExtendedYear, Year) == ExtendedYear {
            return cal.internal_get_or(ExtendedYear, 1);
        }
        cal.internal_get_or(Year, 1)
    }

    fn handle_compute_fields(cal: &mut FieldCalendar<Self>, julian_day: i32) {
        if cal.sys.is_observed() {
            observed_compute_fields(cal, julian_day);
        } else if cal.sys.0 == IslamicKind::Umalqura {
            umalqura_compute_fields(cal, julian_day);
        } else {
            civil_compute_fields(cal, julian_day);
        }
    }
}
