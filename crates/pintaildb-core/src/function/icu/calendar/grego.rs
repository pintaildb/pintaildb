// Ported from cpp-baseline/extension/icu/datetime/grego.cpp and include/grego.hpp @ rust-port-baseline

//! Proleptic Gregorian calendar arithmetic shared by the calendar systems (`Grego`, `FloorDiv`).
//! Years are extended years, i.e. 0 is 1 BCE, -1 is 2 BCE, and so on.

/// Milliseconds per unit of time
pub(crate) const MILLIS_PER_SECOND: i64 = 1000;
pub(crate) const MILLIS_PER_MINUTE: i64 = 60 * MILLIS_PER_SECOND;
pub(crate) const MILLIS_PER_HOUR: i64 = 60 * MILLIS_PER_MINUTE;
pub(crate) const MILLIS_PER_DAY: i64 = 24 * MILLIS_PER_HOUR;
pub(crate) const MILLIS_PER_WEEK: i64 = 7 * MILLIS_PER_DAY;

/// January 1, 1 CE in the proleptic Gregorian calendar, as a Julian day
pub(crate) const JULIAN_1_CE: i32 = 1721426;
/// January 1, 1970 CE in the proleptic Gregorian calendar, as a Julian day
pub(crate) const JULIAN_1970_CE: i32 = 2440588;

/// The year that the epoch starts in, which fields default to
pub(crate) const EPOCH_YEAR: i32 = 1970;

/// The supported Julian day range. Values outside of it cannot be represented as milliseconds.
pub(crate) const MIN_JULIAN: i32 = -0x7F000000;
pub(crate) const MAX_JULIAN: i32 = 0x7F000000;

/// `FloorDiv::Divide(int32_t, int32_t)`: division that rounds towards negative infinity
pub(crate) fn floor_div_i32(numerator: i32, denominator: i32) -> i32 {
    if numerator >= 0 {
        numerator / denominator
    } else {
        (numerator + 1) / denominator - 1
    }
}

/// `FloorDiv::Divide(int64_t, int64_t)`
pub(crate) fn floor_div_i64(numerator: i64, denominator: i64) -> i64 {
    if numerator >= 0 {
        numerator / denominator
    } else {
        (numerator + 1) / denominator - 1
    }
}

/// `FloorDiv::Divide(double, double)`
pub(crate) fn floor_div_f64(numerator: f64, denominator: f64) -> f64 {
    (numerator / denominator).floor()
}

/// `FloorDiv::Divide(int32_t, int32_t, int32_t &)`: the quotient and the remainder, which is never negative
pub(crate) fn floor_div_rem_i32(numerator: i32, denominator: i32) -> (i32, i32) {
    let quotient = floor_div_i32(numerator, denominator);
    let remainder = (i64::from(numerator) - i64::from(quotient) * i64::from(denominator)) as i32;
    (quotient, remainder)
}

/// `FloorDiv::Divide(int64_t, int32_t, int32_t &)`: divides a millisecond count by a whole number of milliseconds
pub(crate) fn floor_div_rem_i64(numerator: i64, denominator: i32) -> (i64, i32) {
    let quotient = floor_div_i64(numerator, i64::from(denominator));
    let remainder = numerator.wrapping_sub(quotient.wrapping_mul(i64::from(denominator))) as i32;
    (quotient, remainder)
}

const DAYS_BEFORE: [i16; 24] = [
    0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335,
];

const MONTH_LENGTH: [i8; 24] = [
    31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31, 31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31,
];

/// `Grego::IsLeapYear`
pub(crate) fn is_leap_year(year: i32) -> bool {
    (year & 0x3) == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// `Grego::MonthLength(month, is_leap)`: the number of days in a 0-based month
pub(crate) fn month_length(month: i32, is_leap: bool) -> i32 {
    i32::from(MONTH_LENGTH[(month + if is_leap { 12 } else { 0 }) as usize])
}

/// `Grego::DaysBeforeMonth(month, is_leap)`: the number of days before a 0-based month in its year
pub(crate) fn days_before_month(month: i32, is_leap: bool) -> i32 {
    i32::from(DAYS_BEFORE[(month + if is_leap { 12 } else { 0 }) as usize])
}

/// `Grego::FieldsToDay`: converts a year, 0-based month and 1-based day of month to days since 1970-01-01
pub(crate) fn fields_to_day(year: i32, month: i32, dom: i32) -> i64 {
    let y = i64::from(year) - 1;
    let julian = 365 * y + floor_div_i64(y, 4) + i64::from(JULIAN_1_CE - 3) + floor_div_i64(y, 400)
        - floor_div_i64(y, 100)
        + 2
        + i64::from(days_before_month(month, is_leap_year(year)))
        + i64::from(dom);
    julian - i64::from(JULIAN_1970_CE)
}

/// `Grego::DayToYear`: converts days since 1970-01-01 to a year and 1-based day of year
pub(crate) fn day_to_year(day: i32) -> (i32, i32) {
    // convert from the 1970 CE epoch to the 1 CE epoch
    let day = day.wrapping_add(JULIAN_1970_CE - JULIAN_1_CE);

    // convert the day number to a multiple radix representation using the 400, 100 and 4 year cycles
    let (n400, remainder) = floor_div_rem_i32(day, 146097);
    let (n100, remainder) = floor_div_rem_i32(remainder, 36524);
    let (n4, remainder) = floor_div_rem_i32(remainder, 1461);
    let (n1, remainder) = floor_div_rem_i32(remainder, 365);
    let mut year = (400i32.wrapping_mul(n400))
        .wrapping_add(100 * n100)
        .wrapping_add(4 * n4)
        .wrapping_add(n1);
    let mut doy;
    if n100 == 4 || n1 == 4 {
        // December 31 at the end of a 4 or 400 year cycle
        doy = 365;
    } else {
        doy = remainder;
        year = year.wrapping_add(1);
    }
    doy += 1;
    (year, doy)
}

/// The proleptic Gregorian fields of a day (`Grego::DayToFields`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DayFields {
    pub year: i32,
    /// 0-based
    pub month: i32,
    pub dom: i32,
    /// 1 == Sunday
    pub dow: i32,
    pub doy: i32,
}

/// `Grego::DayToFields`: converts days since 1970-01-01 to a year, 0-based month, 1-based day of month,
/// 1-based day of week (1 == Sunday) and 1-based day of year
pub(crate) fn day_to_fields(day: i32) -> DayFields {
    let (year, doy) = day_to_year(day);

    // convert from the 1970 CE epoch to the 1 CE epoch - Gregorian day zero is a Monday
    let day = day.wrapping_add(JULIAN_1970_CE - JULIAN_1_CE);
    let mut weekday = day.wrapping_add(1) % 7;
    weekday += if weekday < 0 { 8 } else { 1 };

    let is_leap = is_leap_year(year);
    let march1 = if is_leap { 60 } else { 59 };
    let mut correction = 0;
    if doy > march1 {
        correction = if is_leap { 1 } else { 2 };
    }
    let month = (12 * (doy - 1 + correction) + 6) / 367;
    let dom = doy - days_before_month(month, is_leap);
    DayFields {
        year,
        month,
        dom,
        dow: weekday,
        doy,
    }
}

/// `Grego::TimeToFields`: the date fields of milliseconds since 1970-01-01, or `None` outside of the supported range
pub(crate) fn time_to_fields(time: i64) -> Option<DayFields> {
    let (day, _mid) = floor_div_rem_i64(time, MILLIS_PER_DAY as i32);
    if day > i64::from(i32::MAX) || day < i64::from(i32::MIN) {
        return None;
    }
    Some(day_to_fields(day as i32))
}

/// `Grego::JulianDayToDayOfWeek`: the 1-based day of week (1 == Sunday) of a Julian day, which is Monday on day zero
pub(crate) fn julian_day_to_day_of_week(julian: i32) -> i32 {
    let dow = ((i64::from(julian) + 1) % 7) as i32;
    dow + if dow < 0 { 8 } else { 1 }
}

/// `Grego::JulianDayToMillis`
pub(crate) fn julian_day_to_millis(julian: i32) -> i64 {
    (i64::from(julian) - i64::from(JULIAN_1970_CE)) * MILLIS_PER_DAY
}

/// `Grego::GregorianShift`: the number of days to add to a Julian calendar day to obtain the Gregorian one
pub(crate) fn gregorian_shift(eyear: i32) -> i32 {
    let y = i64::from(eyear) - 1;
    (floor_div_i64(y, 400) - floor_div_i64(y, 100) + 2) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_fields() {
        assert_eq!(fields_to_day(1970, 0, 1), 0);
        assert_eq!(fields_to_day(2024, 1, 29), 19782);
        let f = day_to_fields(19782);
        assert_eq!((f.year, f.month, f.dom, f.dow, f.doy), (2024, 1, 29, 5, 60));
        let f = day_to_fields(-719528);
        assert_eq!((f.year, f.month, f.dom), (0, 0, 1));
        assert_eq!(julian_day_to_day_of_week(JULIAN_1970_CE), 5);
        assert_eq!(floor_div_rem_i32(-1, 7), (-1, 6));
    }
}
