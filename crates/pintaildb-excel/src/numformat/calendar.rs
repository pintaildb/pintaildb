/**************************************************************
 *
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * "License"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *   http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 *
 *************************************************************/

// Ported from pintaildb-excel src/excel/numformat/nf_calendar.cpp and include/nf_calendar.h @ 253b166: the tools
// `Date`, `Time`, `DateTime` and `DigitGroupingIterator`, and the small Gregorian `Calendar` the formatter uses.

use super::locale::LocaleData;
use super::{R, Thrown, WStr, f2i64, w};

// ------------------------------------------------------------------------------------------------------------------
// digitgroupingiterator.hxx
// ------------------------------------------------------------------------------------------------------------------

/// `DigitGroupingIterator`.
pub(crate) struct DigitGroupingIterator {
    groupings: Vec<i32>,
    group: i32,
    digits: i32,
    next_pos: i32,
}

impl DigitGroupingIterator {
    /// `DigitGroupingIterator::DigitGroupingIterator`.
    pub fn new(digit_grouping: &[i32]) -> Self {
        let mut it = DigitGroupingIterator {
            groupings: digit_grouping.to_vec(),
            group: 0,
            digits: 0,
            next_pos: 0,
        };
        it.init_grouping();
        it
    }

    fn set_infinite(&mut self) {
        self.group = self.groupings.len() as i32;
    }

    fn is_infinite(&self) -> bool {
        self.group >= self.groupings.len() as i32
    }

    fn get_grouping(&self) -> i32 {
        if self.group < self.groupings.len() as i32 {
            self.groupings[self.group as usize].clamp(0, 0xFFFF)
        } else {
            0
        }
    }

    fn set_pos(&mut self) {
        // someone might be playing jokes on us, so check for overflow
        if self.next_pos <= i32::MAX - self.digits {
            self.next_pos += self.digits;
        }
    }

    fn set_digits(&mut self) {
        let prev = self.digits;
        self.digits = self.get_grouping();
        if self.digits == 0 {
            self.digits = prev;
            self.set_infinite();
        }
        self.set_pos();
    }

    fn init_grouping(&mut self) {
        self.digits = 3; // just in case of constructed with empty grouping
        self.group = 0;
        self.next_pos = 0;
        self.set_digits();
    }

    /// `DigitGroupingIterator::advance`.
    pub fn advance(&mut self) -> &mut Self {
        if self.is_infinite() {
            self.set_pos();
        } else {
            self.group += 1;
            self.set_digits();
        }
        self
    }

    /// `DigitGroupingIterator::get`.
    pub fn get(&self) -> i32 {
        self.digits
    }

    /// `DigitGroupingIterator::getPos`.
    pub fn get_pos(&self) -> i32 {
        self.next_pos
    }

    /// `DigitGroupingIterator::reset`.
    pub fn reset(&mut self) {
        self.init_grouping();
    }
}

// ------------------------------------------------------------------------------------------------------------------
// tdate.cxx
// ------------------------------------------------------------------------------------------------------------------

const DAYS_IN_MONTH: [u16; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

const MAX_DAYS: i64 = 3_636_532;

/// `ImpIsLeapYear`.
fn imp_is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// `DaysInMonth` (a month outside 1..=12 reads past the C++ table; 31 here).
fn days_in_month(month: u16, year: u16) -> u16 {
    if month != 2 {
        match month.checked_sub(1).and_then(|m| DAYS_IN_MONTH.get(usize::from(m))) {
            Some(&d) => d,
            None => 31,
        }
    } else if imp_is_leap_year(year) {
        DAYS_IN_MONTH[1] + 1
    } else {
        DAYS_IN_MONTH[1]
    }
}

/// `DayOfWeek`: MONDAY = 0 .. SUNDAY = 6.
pub(crate) type DayOfWeek = i64;
const MONDAY: DayOfWeek = 0;

/// `Date::DateToDays`.
fn date_to_days(day: u16, month: u16, year: u16) -> i64 {
    // ((sal_uIntPtr)nYear - 1) * 365 wraps for year 0; as a long that is the same as signed arithmetic
    let mut days = (i64::from(year) - 1).wrapping_mul(365);
    let y1 = i64::from(year) - 1; // int arithmetic, truncating division
    days += y1 / 4 - y1 / 100 + y1 / 400;
    for i in 1..month {
        days += i64::from(days_in_month(i, year));
    }
    days + i64::from(day)
}

/// `DaysToDate`.
fn days_to_date(days: i64) -> R<(u16, u16, u16)> {
    let mut i: i64 = 0;
    let mut temp_days;
    let mut year;
    let mut iterations = 0;
    loop {
        iterations += 1;
        if iterations > 100_000 {
            return Err(Thrown); // the C++ would not terminate
        }
        temp_days = days;
        year = ((temp_days / 365).wrapping_sub(i)) as u16;
        temp_days = temp_days.wrapping_sub((i64::from(year) - 1).wrapping_mul(365));
        let y1 = i64::from(year) - 1;
        temp_days -= y1 / 4 - y1 / 100 + y1 / 400;
        let mut calc = false;
        if temp_days < 1 {
            i += 1;
            calc = true;
        } else if temp_days > 365 && (temp_days != 366 || !imp_is_leap_year(year)) {
            i -= 1;
            calc = true;
        }
        if !calc {
            break;
        }
    }
    let mut month: u16 = 1;
    while (temp_days as u64) > u64::from(days_in_month(month, year)) {
        temp_days -= i64::from(days_in_month(month, year));
        month = month.wrapping_add(1);
        if month > 200 {
            return Err(Thrown);
        }
    }
    Ok((temp_days as u16, month, year))
}

/// `Date`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Date {
    n_date: u32,
}

impl Date {
    /// `Date::Date()`: the C++ default is 30.12.1899, not today.
    pub fn default_date() -> Self {
        Date {
            n_date: 30 + 1200 + 1899 * 10000,
        }
    }

    /// `Date::Date(nDay, nMonth, nYear)`.
    pub fn new(day: u16, month: u16, year: u16) -> Self {
        Date {
            n_date: u32::from(day % 100) + u32::from(month % 100) * 100 + u32::from(year % 10000) * 10000,
        }
    }

    pub fn get_day(&self) -> u16 {
        (self.n_date % 100) as u16
    }

    pub fn get_month(&self) -> u16 {
        ((self.n_date / 100) % 100) as u16
    }

    pub fn get_year(&self) -> u16 {
        (self.n_date / 10000) as u16
    }

    /// `Date::GetDayOfWeek`.
    pub fn get_day_of_week(&self) -> DayOfWeek {
        let d = date_to_days(self.get_day(), self.get_month(), self.get_year()).wrapping_sub(1) as u64;
        (d % 7) as DayOfWeek
    }

    /// `Date::GetDayOfYear`.
    pub fn get_day_of_year(&self) -> u16 {
        let mut day = self.get_day();
        for i in 1..self.get_month() {
            day = day.wrapping_add(days_in_month(i, self.get_year()));
        }
        day
    }

    /// `Date::GetDaysInYear`.
    fn get_days_in_year(&self) -> u16 {
        if self.is_leap_year() { 366 } else { 365 }
    }

    /// `Date::IsLeapYear`.
    fn is_leap_year(&self) -> bool {
        imp_is_leap_year(self.get_year())
    }

    /// `Date::GetWeekOfYear`.
    pub fn get_week_of_year(&self, start_day: DayOfWeek, min_days: i16) -> R<u16> {
        self.week_of_year(start_day, min_days, 0)
    }

    fn week_of_year(&self, start_day: DayOfWeek, mut min_days: i16, depth: u32) -> R<u16> {
        if depth > 64 {
            return Err(Thrown); // the C++ would recurse without end
        }
        let mut week: i16;
        let mut n1_wday = Date::new(1, 1, self.get_year()).get_day_of_week() as i16;
        let mut day_of_year = self.get_day_of_year() as i16;

        // Days of the week start at 0, so subtract one
        day_of_year = day_of_year.wrapping_sub(1);
        // StartDay consider
        n1_wday = (n1_wday + (7 - start_day as i16)) % 7;

        if !(1..=7).contains(&min_days) {
            min_days = 4;
        }

        if min_days == 1 {
            week = (n1_wday.wrapping_add(day_of_year)) / 7 + 1;
            // 53rd week only if we are not already in the first week of the new year lie
            if week == 54 {
                week = 1;
            } else if week == 53 {
                let days_in_year = self.get_days_in_year() as i16;
                let mut days_next_year = Date::new(1, 1, self.get_year().wrapping_add(1)).get_day_of_week() as i16;
                days_next_year = (days_next_year + (7 - start_day as i16)) % 7;
                if day_of_year > days_in_year - days_next_year - 1 {
                    week = 1;
                }
            }
        } else if min_days == 7 {
            week = n1_wday.wrapping_add(day_of_year) / 7;
            // First week of a year corresponds to the last week of previous year
            if week == 0 {
                let last_date_prev_year = Date::new(31, 12, self.get_year().wrapping_sub(1));
                week = last_date_prev_year.week_of_year(start_day, min_days, depth + 1)? as i16;
            }
        } else {
            // x_monday - thursday
            if n1_wday < min_days {
                week = 1;
            } else if n1_wday == min_days {
                // friday
                week = 53;
            } else if n1_wday == min_days + 1 {
                // saturday: year after leap year
                if Date::new(1, 1, self.get_year().wrapping_sub(1)).is_leap_year() {
                    week = 53;
                } else {
                    week = 52;
                }
            } else {
                // sunday
                week = 52;
            }

            if week == 1 || day_of_year.wrapping_add(n1_wday) > 6 {
                if week == 1 {
                    week += day_of_year.wrapping_add(n1_wday) / 7;
                } else {
                    week = day_of_year.wrapping_add(n1_wday) / 7;
                }
                if week == 53 {
                    // next x_Sunday == first x_Sunday in the new year == same week
                    let mut temp_days = date_to_days(self.get_day(), self.get_month(), self.get_year());
                    temp_days += 6 - (self.get_day_of_week() + (7 - start_day)) % 7;
                    let (day, month, year) = days_to_date(temp_days)?;
                    week = Date::new(day, month, year).week_of_year(start_day, min_days, depth + 1)? as i16;
                }
            }
        }
        Ok(week as u16)
    }

    /// `Date::operator+=(long)`.
    pub fn add_days(&mut self, days: i64) -> R<()> {
        let mut temp_days = date_to_days(self.get_day(), self.get_month(), self.get_year());
        temp_days = temp_days.wrapping_add(days);
        if temp_days > MAX_DAYS {
            self.n_date = 31 + 12 * 100 + 9999 * 10000;
        } else if temp_days <= 0 {
            self.n_date = 1 + 100;
        } else {
            let (day, month, year) = days_to_date(temp_days)?;
            self.n_date = u32::from(day) + u32::from(month) * 100 + u32::from(year) * 10000;
        }
        Ok(())
    }

    /// `Date::operator++`.
    fn inc(&mut self) -> R<()> {
        let mut temp_days = date_to_days(self.get_day(), self.get_month(), self.get_year());
        if temp_days < MAX_DAYS {
            temp_days += 1;
            let (day, month, year) = days_to_date(temp_days)?;
            self.n_date = u32::from(day) + u32::from(month) * 100 + u32::from(year) * 10000;
        }
        Ok(())
    }

    /// `Date::operator--`.
    fn dec(&mut self) -> R<()> {
        let mut temp_days = date_to_days(self.get_day(), self.get_month(), self.get_year());
        if temp_days > 1 {
            temp_days -= 1;
            let (day, month, year) = days_to_date(temp_days)?;
            self.n_date = u32::from(day) + u32::from(month) * 100 + u32::from(year) * 10000;
        }
        Ok(())
    }

    /// `operator-(const Date&, const Date&)`.
    fn diff(&self, other: &Date) -> i64 {
        let d1 = date_to_days(self.get_day(), self.get_month(), self.get_year()) as u64;
        let d2 = date_to_days(other.get_day(), other.get_month(), other.get_year()) as u64;
        d1.wrapping_sub(d2) as i64
    }
}

// ------------------------------------------------------------------------------------------------------------------
// ttime.cxx
// ------------------------------------------------------------------------------------------------------------------

/// `Time`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Time {
    n_time: i32,
}

impl Time {
    /// `Time::Time(sal_Int32)`.
    fn from_raw(n_time: i32) -> Self {
        Time { n_time }
    }

    /// `Time::Time(nHour, nMin, nSec, n100Sec)`.
    fn new(mut hour: u64, mut min: u64, mut sec: u64, mut sec100: u64) -> Self {
        sec = sec.wrapping_add(sec100 / 100);
        sec100 %= 100;
        min = min.wrapping_add(sec / 60);
        sec %= 60;
        hour = hour.wrapping_add(min / 60);
        min %= 60;
        let t = sec100
            .wrapping_add(sec.wrapping_mul(100))
            .wrapping_add(min.wrapping_mul(10000))
            .wrapping_add(hour.wrapping_mul(1_000_000));
        Time { n_time: t as i32 }
    }

    fn abs_time(&self) -> u64 {
        if self.n_time >= 0 {
            self.n_time as u64
        } else {
            i64::from(self.n_time).wrapping_neg() as u64
        }
    }

    pub fn get_hour(&self) -> u16 {
        (self.abs_time() / 1_000_000) as u16
    }

    pub fn get_min(&self) -> u16 {
        ((self.abs_time() / 10000) % 100) as u16
    }

    pub fn get_sec(&self) -> u16 {
        ((self.abs_time() / 100) % 100) as u16
    }

    pub fn get_100sec(&self) -> u16 {
        (self.abs_time() % 100) as u16
    }

    /// `Time::SetHour`.
    fn set_hour(&mut self, new_hour: u16) {
        let sign: i32 = if self.n_time >= 0 { 1 } else { -1 };
        let min = i32::from(self.get_min());
        let sec = i32::from(self.get_sec());
        let sec100 = i32::from(self.get_100sec());
        self.n_time = (sec100 + sec * 100 + min * 10000)
            .wrapping_add(i32::from(new_hour).wrapping_mul(1_000_000))
            .wrapping_mul(sign);
    }

    /// `Time::GetMSFromTime`.
    fn get_ms_from_time(&self) -> i32 {
        let sign: i32 = if self.n_time >= 0 { 1 } else { -1 };
        let hour = i32::from(self.get_hour());
        let min = i32::from(self.get_min());
        let sec = i32::from(self.get_sec());
        let sec100 = i32::from(self.get_100sec());
        hour.wrapping_mul(3_600_000)
            .wrapping_add(min * 60000)
            .wrapping_add(sec * 1000)
            .wrapping_add(sec100 * 10)
            .wrapping_mul(sign)
    }

    /// `Time::MakeTimeFromMS`.
    fn make_time_from_ms(&mut self, mut ms: i32) {
        let sign: i32 = if ms < 0 {
            ms = ms.wrapping_neg();
            -1
        } else {
            1
        };
        let t = Time::new(0, 0, 0, i64::from(ms / 10) as u64);
        self.n_time = t.n_time.wrapping_mul(sign);
    }
}

/// `TimeToSec100`.
fn time_to_sec100(t: &Time) -> i32 {
    let sign: i32 = if t.n_time >= 0 { 1 } else { -1 };
    let mut ret = i32::from(t.get_100sec());
    ret += i32::from(t.get_sec()) * 100;
    ret += i32::from(t.get_min()) * 60 * 100;
    ret = ret.wrapping_add(i32::from(t.get_hour()).wrapping_mul(60 * 60 * 100));
    ret.wrapping_mul(sign)
}

/// `Sec100ToTime`.
fn sec100_to_time(mut sec100: i32) -> Time {
    let sign: i32 = if sec100 < 0 {
        sec100 = sec100.wrapping_neg();
        -1
    } else {
        1
    };
    let t = Time::new(0, 0, 0, i64::from(sec100) as u64);
    Time::from_raw(t.n_time.wrapping_mul(sign))
}

/// `operator+(const Time&, const Time&)`.
fn time_add(t1: &Time, t2: &Time) -> Time {
    sec100_to_time(time_to_sec100(t1).wrapping_add(time_to_sec100(t2)))
}

// ------------------------------------------------------------------------------------------------------------------
// datetime.cxx
// ------------------------------------------------------------------------------------------------------------------

/// `DateTime`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DateTime {
    pub date: Date,
    pub time: Time,
}

impl DateTime {
    /// `DateTime::DateTime()`: `Date()` (30.12.1899) and `Time()` (0).
    pub fn default_date_time() -> Self {
        DateTime {
            date: Date::default_date(),
            time: Time::from_raw(0),
        }
    }

    /// `DateTime::DateTime(const Date&)`.
    pub fn from_date(date: Date) -> Self {
        DateTime {
            date,
            time: Time::from_raw(0),
        }
    }

    /// `DateTime::operator+=(const Time&)`.
    fn add_time(&mut self, rtime: &Time) -> R<()> {
        let mut t = time_add(&self.time, rtime);
        let mut hours = t.get_hour();
        if t.n_time > 0 {
            while hours >= 24 {
                self.date.inc()?;
                hours -= 24;
            }
            t.set_hour(hours);
        } else if t.n_time != 0 {
            while hours >= 24 {
                self.date.dec()?;
                hours -= 24;
            }
            self.date.dec()?;
            t = time_add(&Time::new(24, 0, 0, 0), &t);
        }
        self.time = t;
        Ok(())
    }

    /// `DateTime::operator+=(double)`.
    pub fn add_days_f(&mut self, time_in_days: f64) -> R<()> {
        let f_int;
        let mut f_frac;
        if time_in_days < 0.0 {
            f_int = time_in_days.ceil();
            f_frac = if f_int <= time_in_days {
                0.0
            } else {
                time_in_days - f_int
            };
        } else {
            f_int = time_in_days.floor();
            f_frac = if f_int >= time_in_days {
                0.0
            } else {
                time_in_days - f_int
            };
        }
        self.date.add_days(f2i64(f_int))?; // full days
        if f_frac != 0.0 {
            let mut t = Time::from_raw(0);
            f_frac *= (24u64 * 60 * 60 * 1000) as f64; // time expressed in milliseconds
            t.make_time_from_ms(f2i64(f_frac) as i32); // method handles negative ms
            self.add_time(&t)?;
        }
        Ok(())
    }

    /// `operator-(const DateTime&, const DateTime&)`.
    pub fn diff(&self, other: &DateTime) -> f64 {
        let days = self.date.diff(&other.date);
        let time = i64::from(self.time.get_ms_from_time()) - i64::from(other.time.get_ms_from_time());
        if time != 0 {
            let mut f_time = time as f64;
            f_time /= (24u64 * 60 * 60 * 1000) as f64; // convert from milliseconds to fraction
            if days < 0 && f_time > 0.0 {
                f_time = 1.0 - f_time;
            }
            return days as f64 + f_time;
        }
        days as f64
    }
}

// ------------------------------------------------------------------------------------------------------------------
// calendar.cxx
// ------------------------------------------------------------------------------------------------------------------

/// `CalendarFieldIndex`.
pub(crate) mod field {
    pub const AM_PM: i16 = 0;
    pub const DAY_OF_MONTH: i16 = 1;
    pub const DAY_OF_WEEK: i16 = 2;
    pub const DAY_OF_YEAR: i16 = 3;
    pub const DST_OFFSET: i16 = 4;
    pub const HOUR: i16 = 5;
    pub const MINUTE: i16 = 6;
    pub const SECOND: i16 = 7;
    pub const MILLISECOND: i16 = 8;
    pub const WEEK_OF_YEAR: i16 = 10;
    pub const YEAR: i16 = 11;
    pub const MONTH: i16 = 12;
    pub const ERA: i16 = 13;
    pub const ZONE_OFFSET: i16 = 14;
    pub const ZONE_OFFSET_SECOND_MILLIS: i16 = 15;
    pub const DST_OFFSET_SECOND_MILLIS: i16 = 16;
    pub const FIELD_COUNT2: i16 = 17;
}

/// `CalendarDisplayCode`.
pub(crate) mod display_code {
    pub const SHORT_DAY: i32 = 1;
    pub const LONG_DAY: i32 = 2;
    pub const SHORT_DAY_NAME: i32 = 3;
    pub const LONG_DAY_NAME: i32 = 4;
    pub const SHORT_MONTH: i32 = 5;
    pub const LONG_MONTH: i32 = 6;
    pub const SHORT_MONTH_NAME: i32 = 7;
    pub const LONG_MONTH_NAME: i32 = 8;
    pub const SHORT_YEAR: i32 = 9;
    pub const LONG_YEAR: i32 = 10;
    pub const SHORT_ERA: i32 = 11;
    pub const LONG_ERA: i32 = 12;
    pub const SHORT_YEAR_AND_ERA: i32 = 13;
    pub const LONG_YEAR_AND_ERA: i32 = 14;
    pub const SHORT_QUARTER: i32 = 15;
    pub const LONG_QUARTER: i32 = 16;
}

/// `CalendarDisplayIndex`.
mod display_index {
    pub const AM_PM: i16 = 0;
    pub const DAY: i16 = 1;
    pub const MONTH: i16 = 2;
    pub const YEAR: i16 = 3;
    pub const ERA: i16 = 4;
}

/// `reservedWords::QUARTER1_WORD`, `QUARTER1_ABBREVIATION`.
const QUARTER1_WORD: i16 = 2;
const QUARTER1_ABBREVIATION: i16 = 8;

const MILLISECONDS_PER_DAY: f64 = 1000.0 * 60.0 * 60.0 * 24.0;

/// `Calendar`. The C++ leaves the era array null, so this is always the Gregorian calendar.
pub(crate) struct Calendar {
    field_value: [i16; field::FIELD_COUNT2 as usize],
    epoch_start: DateTime,
    null_date: Date,
    time_in_days: f64,
}

/// `DisplayCode2FieldIndex`.
fn display_code_to_field_index(code: i32) -> i16 {
    use display_code::*;
    match code {
        SHORT_DAY | LONG_DAY => field::DAY_OF_MONTH,
        SHORT_DAY_NAME | LONG_DAY_NAME => field::DAY_OF_WEEK,
        SHORT_QUARTER | LONG_QUARTER | SHORT_MONTH | LONG_MONTH | SHORT_MONTH_NAME | LONG_MONTH_NAME => field::MONTH,
        SHORT_YEAR | LONG_YEAR => field::YEAR,
        SHORT_ERA | LONG_ERA => field::ERA,
        SHORT_YEAR_AND_ERA | LONG_YEAR_AND_ERA => field::YEAR,
        _ => 0,
    }
}

impl Calendar {
    /// `Calendar::Calendar(LocaleData*)`.
    pub fn new() -> Self {
        Calendar {
            field_value: [0; field::FIELD_COUNT2 as usize],
            epoch_start: DateTime::from_date(Date::new(1, 1, 1970)),
            null_date: Date::new(30, 12, 1899),
            time_in_days: 0.0,
        }
    }

    /// `Calendar::GetNullDate`.
    pub fn null_date(&self) -> Date {
        self.null_date
    }

    /// `Calendar::getEpochStart`.
    pub fn epoch_start(&self) -> DateTime {
        self.epoch_start
    }

    /// `Calendar::setValue`.
    fn set_value(&mut self, field_index: i16, value: i16) {
        if !(0..field::FIELD_COUNT2).contains(&field_index) {
            return;
        }
        self.field_value[field_index as usize] = value;
    }

    /// `Calendar::getValue`.
    pub fn get_value(&self, field_index: i16) -> i16 {
        if !(0..field::FIELD_COUNT2).contains(&field_index) {
            return -1;
        }
        self.field_value[field_index as usize]
    }

    /// `Calendar::getDisplayName`.
    fn get_display_name(&self, locale: &LocaleData, display_index: i16, mut idx: i16, name_type: i16) -> WStr {
        match display_index {
            display_index::AM_PM => match idx {
                0 => locale.time_am.clone(),
                1 => locale.time_pm.clone(),
                _ => WStr::new(),
            },
            display_index::DAY => {
                idx = (i32::from(idx) % locale.day_of_week_size()) as i16;
                match name_type {
                    0 => locale.day_of_week_abbrv_name(idx),
                    1 => locale.day_of_week_full_name(idx),
                    _ => WStr::new(),
                }
            }
            display_index::MONTH => {
                if i32::from(idx) >= locale.months_of_year_size() {
                    return WStr::new();
                }
                match name_type {
                    0 => locale.months_of_year_abbrv_name(idx),
                    1 => locale.months_of_year_full_name(idx),
                    _ => WStr::new(),
                }
            }
            display_index::ERA => {
                if i32::from(idx) >= locale.era_size() {
                    return WStr::new();
                }
                match name_type {
                    0 => locale.era_abbrv_name(idx),
                    1 => locale.era_full_name(idx),
                    _ => WStr::new(),
                }
            }
            display_index::YEAR => WStr::new(),
            _ => WStr::new(),
        }
    }

    /// `Calendar::getDisplayString`.
    pub fn get_display_string(&self, locale: &LocaleData, code: i32) -> WStr {
        use display_code::*;
        let mut value = self.get_value(display_code_to_field_index(code));
        if code == SHORT_QUARTER || code == LONG_QUARTER {
            let mut quarter = value / 3;
            if quarter > 3 {
                quarter = 3;
            }
            quarter += if code == SHORT_QUARTER {
                QUARTER1_ABBREVIATION
            } else {
                QUARTER1_WORD
            };
            return locale.reserved_word(quarter);
        }
        let s = match code {
            SHORT_MONTH => {
                value = value.wrapping_add(1); // month is zero based
                format!("{value}")
            }
            SHORT_DAY | LONG_YEAR => format!("{value}"),
            LONG_MONTH => {
                value = value.wrapping_add(1); // month is zero based
                format!("{value:02}")
            }
            SHORT_YEAR => {
                // Take last 2 digits, or only one if value<10 (the era array is always null here)
                if value < 100 {
                    format!("{value}")
                } else {
                    format!("{:02}", value % 100)
                }
            }
            LONG_DAY => format!("{value:02}"),
            SHORT_DAY_NAME => return self.get_display_name(locale, display_index::DAY, value, 0),
            LONG_DAY_NAME => return self.get_display_name(locale, display_index::DAY, value, 1),
            SHORT_MONTH_NAME => return self.get_display_name(locale, display_index::MONTH, value, 0),
            LONG_MONTH_NAME => return self.get_display_name(locale, display_index::MONTH, value, 1),
            SHORT_ERA => return self.get_display_name(locale, display_index::ERA, value, 0),
            LONG_ERA => return self.get_display_name(locale, display_index::ERA, value, 1),
            SHORT_YEAR_AND_ERA => {
                let mut s = self.get_display_string(locale, SHORT_ERA);
                s.extend(self.get_display_string(locale, SHORT_YEAR));
                return s;
            }
            LONG_YEAR_AND_ERA => {
                let mut s = self.get_display_string(locale, LONG_ERA);
                s.extend(self.get_display_string(locale, LONG_YEAR));
                return s;
            }
            _ => return WStr::new(),
        };
        w(&s)
    }

    /// `Calendar::setDateTime`.
    fn set_date_time(&mut self, time_in_days_val: f64) -> R<()> {
        let diff = DateTime::from_date(self.null_date).diff(&self.epoch_start);
        self.time_in_days = time_in_days_val - diff;
        let mut dt = DateTime::default_date_time();
        dt.add_days_f(self.time_in_days)?;
        let t = dt.time;
        let d = dt.date;
        self.set_value(field::AM_PM, if t.get_hour() < 12 { 0 } else { 1 });
        self.set_value(field::DAY_OF_MONTH, d.get_day() as i16);
        self.set_value(field::DAY_OF_WEEK, (d.get_day_of_week() + 1) as i16);
        self.set_value(field::DAY_OF_YEAR, d.get_day_of_year() as i16);
        self.set_value(field::HOUR, t.get_hour() as i16);
        self.set_value(field::MINUTE, t.get_min() as i16);
        self.set_value(field::SECOND, t.get_sec() as i16);
        self.set_value(field::MILLISECOND, (t.get_100sec() as i16).wrapping_mul(10));
        self.set_value(field::WEEK_OF_YEAR, d.get_week_of_year(MONDAY, 4)? as i16);
        self.set_value(field::YEAR, d.get_year() as i16);
        self.set_value(field::MONTH, (d.get_month() as i16).wrapping_sub(1));
        Ok(())
    }

    /// `Calendar::getCombinedOffsetInMillis`.
    fn get_combined_offset_in_millis(&self, parent: i16, child: i16) -> i32 {
        let mut offset = i32::from(self.get_value(parent)) * 60000;
        let second_millis = self.get_value(child);
        if offset < 0 {
            offset -= i32::from(second_millis as u16);
        } else {
            offset += i32::from(second_millis as u16);
        }
        offset
    }

    fn get_zone_offset_in_millis(&self) -> i32 {
        self.get_combined_offset_in_millis(field::ZONE_OFFSET, field::ZONE_OFFSET_SECOND_MILLIS)
    }

    fn get_dst_offset_in_millis(&self) -> i32 {
        self.get_combined_offset_in_millis(field::DST_OFFSET, field::DST_OFFSET_SECOND_MILLIS)
    }

    /// `Calendar::setLocalDateTime`.
    pub fn set_local_date_time(&mut self, time_in_days: f64) -> R<()> {
        self.set_date_time(time_in_days)?;
        let zone1 = self.get_zone_offset_in_millis();
        let dst1 = self.get_dst_offset_in_millis();
        let mut loc = time_in_days - f64::from(zone1 + dst1) / MILLISECONDS_PER_DAY;
        self.set_date_time(loc)?;
        let zone2 = self.get_zone_offset_in_millis();
        let dst2 = self.get_dst_offset_in_millis();
        if dst1 != dst2 {
            loc = time_in_days - f64::from(zone2 + dst2) / MILLISECONDS_PER_DAY;
            self.set_date_time(loc)?;
            let dst3 = self.get_dst_offset_in_millis();
            if dst2 != dst3 && dst3 == 0 {
                loc = time_in_days - f64::from(zone2 + dst3) / MILLISECONDS_PER_DAY;
                self.set_date_time(loc)?;
            }
        }
        Ok(())
    }
}
