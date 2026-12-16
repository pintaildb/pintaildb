// Ported from cpp-baseline/extension/icu/datetime/calendar.cpp and include/calendar.hpp @ rust-port-baseline

//! `FieldCalendar`: a calendar whose fields are computed lazily. Setting a field records the order in which it was
//! set, and the time is recomputed from the most recently set combination of fields that describes a date. Every
//! calendar system is a [`System`] that fills in how its fields relate to a Julian day.
//!
//! The C++ virtual methods are the hooks of [`System`]; they take the whole calendar, so that a system can read and
//! write fields, and keep its own state (caches, cutover flags) in `cal.sys`.

use super::grego::*;
use super::{Calendar, Field, SUNDAY};
use pintaildb_common::timezone::Zone;
use std::sync::Arc;

pub(crate) const FIELD_COUNT: usize = 24;

/// `CalendarDayOfWeek::CAL_SATURDAY`
pub(crate) const SATURDAY: i32 = 7;

/// `LimitType`: which of the four limits of a field is being asked for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LimitType {
    Minimum = 0,
    GreatestMinimum = 1,
    LeastMaximum = 2,
    Maximum = 3,
}

/// A row of a resolution table lists the fields that all have to be set for the row to apply. The row resolves to
/// its first field, unless that one is tagged with `RESOLVE_REMAP`, in which case the tag holds the field it
/// resolves to. (`RESOLVE_STOP` is the end of the slice.)
pub(crate) const RESOLVE_REMAP: i32 = 32;
/// Groups of rows; groups are tried in order
pub(crate) type ResolutionTable = &'static [&'static [&'static [i32]]];

const fn f(field: Field) -> i32 {
    field as i32
}
const fn r(field: Field) -> i32 {
    RESOLVE_REMAP | field as i32
}

use Field::*;

/// `FieldCalendar::DATE_PRECEDENCE`
pub(crate) const DATE_PRECEDENCE: ResolutionTable = &[
    &[
        &[f(Date)],
        &[f(WeekOfYear), f(DayOfWeek)],
        &[f(WeekOfMonth), f(DayOfWeek)],
        &[f(DayOfWeekInMonth), f(DayOfWeek)],
        &[f(WeekOfYear), f(DowLocal)],
        &[f(WeekOfMonth), f(DowLocal)],
        &[f(DayOfWeekInMonth), f(DowLocal)],
        &[f(DayOfYear)],
        // if YEAR is set over YEAR_WOY, resolve to DATE
        &[r(Date), f(Year)],
        // if YEAR_WOY is set, resolve based on WEEK_OF_YEAR
        &[r(WeekOfYear), f(YearWoy)],
    ],
    &[
        &[f(WeekOfYear)],
        &[f(WeekOfMonth)],
        &[f(DayOfWeekInMonth)],
        &[r(DayOfWeekInMonth), f(DayOfWeek)],
        &[r(DayOfWeekInMonth), f(DowLocal)],
    ],
];

/// `FieldCalendar::YEAR_PRECEDENCE`
const YEAR_PRECEDENCE: ResolutionTable = &[&[
    &[f(Year)],
    &[f(ExtendedYear)],
    // YEAR_WOY is useless without WEEK_OF_YEAR
    &[f(YearWoy), f(WeekOfYear)],
]];

/// `FieldCalendar::DOW_PRECEDENCE`
const DOW_PRECEDENCE: ResolutionTable = &[&[&[f(DayOfWeek)], &[f(DowLocal)]]];

/// `FieldCalendar::MONTH_PRECEDENCE`
const MONTH_PRECEDENCE: ResolutionTable = &[&[&[f(Month)], &[f(OrdinalMonth)]]];

/// `SHARED_LIMITS`: the limits of the fields that every calendar system shares
const SHARED_LIMITS: [[i32; 4]; FIELD_COUNT] = [
    [-1, -1, -1, -1], // ERA
    [-1, -1, -1, -1], // YEAR
    [-1, -1, -1, -1], // MONTH
    [-1, -1, -1, -1], // WEEK_OF_YEAR
    [-1, -1, -1, -1], // WEEK_OF_MONTH
    [-1, -1, -1, -1], // DATE
    [-1, -1, -1, -1], // DAY_OF_YEAR
    [1, 1, 7, 7],     // DAY_OF_WEEK
    [-1, -1, -1, -1], // DAY_OF_WEEK_IN_MONTH
    [0, 0, 1, 1],     // AM_PM
    [0, 0, 11, 11],   // HOUR
    [0, 0, 23, 23],   // HOUR_OF_DAY
    [0, 0, 59, 59],   // MINUTE
    [0, 0, 59, 59],   // SECOND
    [0, 0, 999, 999], // MILLISECOND
    [
        -24 * 60 * 60 * 1000,
        -16 * 60 * 60 * 1000,
        12 * 60 * 60 * 1000,
        30 * 60 * 60 * 1000,
    ], // ZONE_OFFSET
    [-60 * 60 * 1000, -60 * 60 * 1000, 2 * 60 * 60 * 1000, 2 * 60 * 60 * 1000], // DST_OFFSET
    [-1, -1, -1, -1], // YEAR_WOY
    [1, 1, 7, 7],     // DOW_LOCAL
    [-1, -1, -1, -1], // EXTENDED_YEAR
    [MIN_JULIAN, MIN_JULIAN, MAX_JULIAN, MAX_JULIAN], // JULIAN_DAY
    [0, 0, 24 * 60 * 60 * 1000 - 1, 24 * 60 * 60 * 1000 - 1], // MILLISECONDS_IN_DAY
    [0, 0, 1, 1],     // IS_LEAP_MONTH
    [0, 0, 11, 11],   // ORDINAL_MONTH
];

/// The largest and smallest instants that can be represented
const MAX_MILLIS: i64 = (MAX_JULIAN as i64 - JULIAN_1970_CE as i64) * MILLIS_PER_DAY;
const MIN_MILLIS: i64 = (MIN_JULIAN as i64 - JULIAN_1970_CE as i64) * MILLIS_PER_DAY;

/// A field that was never set
const STAMP_UNSET: i32 = 0;
/// A field that was set by a computation rather than by the caller
const STAMP_INTERNALLY_SET: i32 = 1;
/// The first value that is handed out to a field that the caller sets
const STAMP_MINIMUM_USER: i32 = 2;

/// `Calendar::GetNow`: the current time, in milliseconds since 1970-01-01 UTC
pub(crate) fn now_millis() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

/// `FieldCalendar::TryAdd`
pub(crate) fn try_add(left: i32, right: i32) -> Option<i32> {
    left.checked_add(right)
}

/// `FieldCalendar::TryMultiply`
pub(crate) fn try_multiply(left: i32, right: i32) -> Option<i32> {
    left.checked_mul(right)
}

/// The virtual methods of `FieldCalendar` that a calendar system fills in. The defaults are the `FieldCalendar` ones.
pub(crate) trait System: Clone + Send + Sync + Sized + 'static {
    /// `GetType`
    fn kind(&self) -> &'static str;
    /// `HandleComputeMonthStart`: the Julian day of the day before the first day of a month. If `use_month` is false
    /// the month is ignored and the day before the year start is returned.
    fn handle_compute_month_start(cal: &mut FieldCalendar<Self>, eyear: i32, month: i32, use_month: bool) -> i64;
    /// `HandleGetMonthLength`
    fn handle_get_month_length(cal: &mut FieldCalendar<Self>, eyear: i32, month: i32) -> i32 {
        cal.base_handle_get_month_length(eyear, month)
    }
    /// `HandleGetYearLength`
    fn handle_get_year_length(cal: &mut FieldCalendar<Self>, eyear: i32) -> i32 {
        cal.base_handle_get_year_length(eyear)
    }
    /// `HandleComputeFields`: the era, year, month, day of month, day of year and extended year of a Julian day
    fn handle_compute_fields(cal: &mut FieldCalendar<Self>, julian_day: i32);
    /// `HandleGetExtendedYear`
    fn handle_get_extended_year(cal: &mut FieldCalendar<Self>) -> i32;
    /// `HandleGetLimit`
    fn handle_get_limit(cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32;
    /// `GetDefaultMonthInYear`
    fn default_month_in_year(_cal: &FieldCalendar<Self>, _eyear: i32) -> i32 {
        0
    }
    /// `GetDefaultDayInMonth`
    fn default_day_in_month(_cal: &FieldCalendar<Self>, _eyear: i32, _month: i32) -> i32 {
        1
    }
    /// `GetDatePrecedence`
    fn date_precedence() -> ResolutionTable {
        DATE_PRECEDENCE
    }
    /// `HandleComputeJulianDay`
    fn handle_compute_julian_day(cal: &mut FieldCalendar<Self>, best_field: Field) -> i32 {
        cal.base_handle_compute_julian_day(best_field)
    }
    /// `AddChecked`
    fn add_checked(cal: &mut FieldCalendar<Self>, field: Field, amount: i32) {
        cal.base_add_checked(field, amount)
    }
    /// `GetActualMaximum` (the public, virtual one)
    fn actual_maximum(cal: &mut FieldCalendar<Self>, field: Field) -> i32 {
        cal.base_get_actual_maximum(field)
    }
}

/// `FieldCalendar`: the fields, their stamps and the time, and the calendar system `S`.
#[derive(Clone)]
pub(crate) struct FieldCalendar<S> {
    pub(crate) sys: S,
    /// The proleptic Gregorian fields of the current Julian day, which every calendar system is computed from
    pub(crate) gregorian_year: i32,
    pub(crate) gregorian_month: i32,
    pub(crate) gregorian_dom: i32,
    pub(crate) gregorian_doy: i32,
    zone: Arc<Zone>,
    /// The instant the calendar is set to, valid if time_set
    time: i64,
    fields: [i32; FIELD_COUNT],
    /// For every field, when it was set relative to the other fields
    stamp: [i32; FIELD_COUNT],
    next_stamp: i32,
    time_set: bool,
    fields_set: bool,
    all_fields_set: bool,
    /// Whether the fields still have to be computed from the time
    fields_virtually_set: bool,
    /// Whether the last operation ran into a value that cannot be represented
    failed: bool,
    first_day_of_week: i32,
    minimal_days_in_first_week: i32,
}

impl<S: System> FieldCalendar<S> {
    /// `FieldCalendar::FieldCalendar`: set to the current time
    pub(crate) fn new(sys: S, zone: Arc<Zone>) -> Self {
        let mut cal = FieldCalendar {
            sys,
            gregorian_year: 0,
            gregorian_month: 0,
            gregorian_dom: 0,
            gregorian_doy: 0,
            zone,
            time: 0,
            fields: [0; FIELD_COUNT],
            stamp: [0; FIELD_COUNT],
            next_stamp: STAMP_MINIMUM_USER,
            time_set: false,
            fields_set: false,
            all_fields_set: false,
            fields_virtually_set: false,
            failed: false,
            first_day_of_week: SUNDAY,
            minimal_days_in_first_week: 1,
        };
        cal.set_time_impl(now_millis());
        cal
    }

    //===--------------------------------------------------------------------===//
    // Small accessors
    //===--------------------------------------------------------------------===//

    /// `InternalGet(field)`
    pub(crate) fn internal_get(&self, field: Field) -> i32 {
        self.fields[field as usize]
    }

    /// `InternalGet(field, default_value)`
    pub(crate) fn internal_get_or(&self, field: Field, default_value: i32) -> i32 {
        if self.stamp[field as usize] > STAMP_UNSET {
            self.fields[field as usize]
        } else {
            default_value
        }
    }

    /// `InternalSet`: sets a field as part of a computation, which does not affect the resolution order
    pub(crate) fn internal_set(&mut self, field: Field, value: i32) {
        self.fields[field as usize] = value;
        self.stamp[field as usize] = STAMP_INTERNALLY_SET;
    }

    /// `IsSet`
    pub(crate) fn is_set(&self, field: Field) -> bool {
        self.stamp[field as usize] != STAMP_UNSET
    }

    /// `NewerField`: the more recently set of the two fields
    pub(crate) fn newer_field(&self, field: Field, alternate: Field) -> Field {
        if self.stamp[alternate as usize] > self.stamp[field as usize] {
            alternate
        } else {
            field
        }
    }

    /// `GetTimeInternal`
    pub(crate) fn time_internal(&self) -> i64 {
        self.time
    }

    /// `Fail`
    pub(crate) fn fail(&mut self) {
        self.failed = true;
    }

    /// `HasFailedInternal`
    pub(crate) fn has_failed_internal(&self) -> bool {
        self.failed
    }

    /// `ClearFailure`
    pub(crate) fn clear_failure(&mut self) {
        self.failed = false;
    }

    /// `InternalGetMonth()`: the month of the current fields, which can be given as a month or as an ordinal month
    pub(crate) fn internal_get_month(&self) -> i32 {
        if self.resolve_fields(MONTH_PRECEDENCE) == Some(Month) {
            self.internal_get(Month)
        } else {
            self.internal_get(OrdinalMonth)
        }
    }

    /// `InternalGetMonth(default_value)`
    pub(crate) fn internal_get_month_or(&self, default_value: i32) -> i32 {
        if self.resolve_fields(MONTH_PRECEDENCE) == Some(Month) {
            self.internal_get_or(Month, default_value)
        } else {
            self.internal_get_or(OrdinalMonth, default_value)
        }
    }

    //===--------------------------------------------------------------------===//
    // Getting and setting
    //===--------------------------------------------------------------------===//

    /// `FieldCalendar::SetTimeZone`
    fn set_zone_impl(&mut self, zone: Arc<Zone>) {
        self.zone = zone;
        // the fields describe a local time, so they have to be recomputed
        self.fields_set = false;
    }

    /// `FieldCalendar::SetFirstDayOfWeek`
    pub(crate) fn set_first_day_of_week_impl(&mut self, dow: i32) {
        if self.first_day_of_week != dow && (SUNDAY..=SATURDAY).contains(&dow) {
            self.first_day_of_week = dow;
            self.fields_set = false;
        }
    }

    /// `FieldCalendar::SetMinimalDaysInFirstWeek`
    pub(crate) fn set_minimal_days_in_first_week_impl(&mut self, days: i32) {
        let days = days.clamp(1, 7);
        if self.minimal_days_in_first_week != days {
            self.minimal_days_in_first_week = days;
            self.fields_set = false;
        }
    }

    /// `FieldCalendar::SetTime`
    pub(crate) fn set_time_impl(&mut self, millis: i64) {
        self.failed = false;
        self.set_time_checked(millis);
    }

    /// `FieldCalendar::SetTimeChecked`
    pub(crate) fn set_time_checked(&mut self, millis: i64) {
        if self.failed {
            return;
        }
        self.time = millis.clamp(MIN_MILLIS, MAX_MILLIS);
        self.fields_set = false;
        self.all_fields_set = false;
        self.time_set = true;
        self.fields_virtually_set = true;
        self.fields = [0; FIELD_COUNT];
        self.stamp = [STAMP_UNSET; FIELD_COUNT];
    }

    /// `FieldCalendar::GetTimeChecked`
    pub(crate) fn get_time_checked(&mut self) -> i64 {
        if self.failed {
            return 0;
        }
        if !self.time_set {
            self.update_time();
        }
        if self.failed { 0 } else { self.time }
    }

    /// `FieldCalendar::Get`
    pub(crate) fn get_impl(&mut self, field: Field) -> i32 {
        self.failed = false;
        self.get_checked(field)
    }

    /// `FieldCalendar::GetChecked`
    pub(crate) fn get_checked(&mut self, field: Field) -> i32 {
        if self.failed {
            return 0;
        }
        self.complete();
        if self.failed { 0 } else { self.fields[field as usize] }
    }

    /// `FieldCalendar::Set`
    pub(crate) fn set_impl(&mut self, field: Field, value: i32) {
        if self.fields_virtually_set {
            // a failure to materialize the fields is not reported, matching ICU
            let was_failed = self.failed;
            self.failed = false;
            self.compute_fields();
            self.failed = was_failed;
        }
        self.fields[field as usize] = value;
        if self.next_stamp == i32::MAX {
            self.recalculate_stamps();
        }
        self.stamp[field as usize] = self.next_stamp;
        self.next_stamp += 1;
        self.fields_set = false;
        self.all_fields_set = false;
        self.time_set = false;
        self.fields_virtually_set = false;
    }

    /// `FieldCalendar::RecalculateStamps`: compacts the stamps, preserving the order in which fields were set
    fn recalculate_stamps(&mut self) {
        self.next_stamp = STAMP_INTERNALLY_SET;
        for _ in 0..FIELD_COUNT {
            let mut current = i32::MAX;
            let mut index = FIELD_COUNT;
            for i in 0..FIELD_COUNT {
                if self.stamp[i] > self.next_stamp && self.stamp[i] < current {
                    current = self.stamp[i];
                    index = i;
                }
            }
            if index == FIELD_COUNT {
                break;
            }
            self.next_stamp += 1;
            self.stamp[index] = self.next_stamp;
        }
        self.next_stamp += 1;
    }

    /// `FieldCalendar::UpdateTime`
    fn update_time(&mut self) {
        self.compute_time();
        if self.failed {
            return;
        }
        // the calendar is always lenient, so the fields are recomputed to normalize them
        self.fields_set = false;
        self.time_set = true;
        self.fields_virtually_set = false;
    }

    /// `FieldCalendar::Complete`: makes sure that both the time and the fields are up to date
    pub(crate) fn complete(&mut self) {
        if !self.time_set {
            self.update_time();
            if self.failed {
                return;
            }
        }
        if !self.fields_set {
            self.compute_fields();
            if self.failed {
                return;
            }
            self.fields_set = true;
            self.all_fields_set = true;
        }
    }

    /// `FieldCalendar::NewestStamp`
    fn newest_stamp(&self, first: Field, last: Field, best_so_far: i32) -> i32 {
        let mut best = best_so_far;
        for i in first as usize..=last as usize {
            if self.stamp[i] > best {
                best = self.stamp[i];
            }
        }
        best
    }

    //===--------------------------------------------------------------------===//
    // Limits
    //===--------------------------------------------------------------------===//

    /// `FieldCalendar::GetLimit`
    pub(crate) fn get_limit(&self, field: Field, ty: LimitType) -> i32 {
        match field {
            DayOfWeek | AmPm | Hour | HourOfDay | Minute | Second | Millisecond | ZoneOffset | DstOffset | DowLocal
            | JulianDay | MillisecondsInDay | IsLeapMonth => SHARED_LIMITS[field as usize][ty as usize],
            WeekOfMonth => {
                if ty == LimitType::Minimum {
                    return if self.minimal_days_in_first_week == 1 { 1 } else { 0 };
                }
                if ty == LimitType::GreatestMinimum {
                    return 1;
                }
                let days_in_month = S::handle_get_limit(self, Date, ty);
                if ty == LimitType::LeastMaximum {
                    return (days_in_month + (7 - self.minimal_days_in_first_week)) / 7;
                }
                (days_in_month + 6 + (7 - self.minimal_days_in_first_week)) / 7
            }
            _ => S::handle_get_limit(self, field, ty),
        }
    }

    //===--------------------------------------------------------------------===//
    // Computing the time from the fields
    //===--------------------------------------------------------------------===//

    /// `FieldCalendar::ResolveFields`: the field of the resolution table that was most recently set
    pub(crate) fn resolve_fields(&self, table: ResolutionTable) -> Option<Field> {
        let mut best_field: Option<Field> = None;
        for group in table {
            if best_field.is_some() {
                break;
            }
            let mut best_stamp = STAMP_UNSET;
            for row in group.iter() {
                let mut line_stamp = STAMP_UNSET;
                // the first entry is skipped when it only records which field the row resolves to
                let start = if row[0] >= RESOLVE_REMAP { 1 } else { 0 };
                let mut complete = true;
                for &entry in &row[start..] {
                    let s = self.stamp[entry as usize];
                    if s == STAMP_UNSET {
                        complete = false;
                        break;
                    }
                    line_stamp = line_stamp.max(s);
                }
                if !complete || line_stamp <= best_stamp {
                    continue;
                }
                let mut candidate = row[0];
                if candidate >= RESOLVE_REMAP {
                    candidate &= RESOLVE_REMAP - 1;
                    // a remapped DATE only wins if the week of the month was not set more recently
                    if candidate == Date as i32 && self.stamp[WeekOfMonth as usize] >= self.stamp[candidate as usize] {
                        continue;
                    }
                }
                best_field = Some(Field::from_index(candidate as usize));
                best_stamp = line_stamp;
            }
        }
        best_field
    }

    /// `FieldCalendar::ComputeMillisInDay`
    fn compute_millis_in_day(&self) -> i64 {
        // there are two ways of specifying the time of day: the hour of the day, or the hour together with the half
        // of the day
        let mut millis_in_day: i64 = 0;
        let hour_of_day_stamp = self.stamp[HourOfDay as usize];
        let hour_stamp = self.stamp[Hour as usize].max(self.stamp[AmPm as usize]);
        let best_stamp = hour_stamp.max(hour_of_day_stamp);
        if best_stamp != STAMP_UNSET {
            if best_stamp == hour_of_day_stamp {
                // values are deliberately not normalized, so that they carry into the next period
                millis_in_day += i64::from(self.internal_get(HourOfDay));
            } else {
                millis_in_day += i64::from(self.internal_get(Hour));
                millis_in_day += if self.internal_get(AmPm) % 2 == 0 { 0 } else { 12 };
            }
        }
        millis_in_day *= 60;
        millis_in_day += i64::from(self.internal_get(Minute));
        millis_in_day *= 60;
        millis_in_day += i64::from(self.internal_get(Second));
        millis_in_day *= 1000;
        millis_in_day += i64::from(self.internal_get(Millisecond));
        millis_in_day
    }

    /// `FieldCalendar::ComputeZoneOffset`: the total offset that applies to a local time
    fn compute_zone_offset(&self, millis: i64, millis_in_day: i64) -> i32 {
        // a local time that occurs twice is the latter of the two, and a local time that does not exist is
        // interpreted with the offsets from before the transition
        let (raw, dst) = self.zone.local_offsets_millis(millis.wrapping_add(millis_in_day));
        raw + dst
    }

    /// `FieldCalendar::ComputeJulianDay`
    fn compute_julian_day(&mut self) -> i32 {
        // the Julian day is only used if the caller set it more recently than any of the date fields
        if self.stamp[JulianDay as usize] >= STAMP_MINIMUM_USER {
            let mut best_stamp = self.newest_stamp(Era, DayOfWeekInMonth, STAMP_UNSET);
            best_stamp = self.newest_stamp(YearWoy, ExtendedYear, best_stamp);
            best_stamp = self.newest_stamp(OrdinalMonth, OrdinalMonth, best_stamp);
            if best_stamp <= self.stamp[JulianDay as usize] {
                return self.internal_get(JulianDay);
            }
        }
        let best_field = self.resolve_fields(S::date_precedence()).unwrap_or(Date);
        S::handle_compute_julian_day(self, best_field)
    }

    /// `FieldCalendar::ComputeTime`
    fn compute_time(&mut self) {
        let julian_day = self.compute_julian_day();
        let millis = julian_day_to_millis(julian_day);

        // the milliseconds in the day are only used if the caller set them more recently than any of the time fields
        let millis_in_day = if self.stamp[MillisecondsInDay as usize] >= STAMP_MINIMUM_USER
            && self.newest_stamp(AmPm, Millisecond, STAMP_UNSET) <= self.stamp[MillisecondsInDay as usize]
        {
            i64::from(self.internal_get(MillisecondsInDay))
        } else {
            self.compute_millis_in_day()
        };

        if self.stamp[ZoneOffset as usize] >= STAMP_MINIMUM_USER || self.stamp[DstOffset as usize] >= STAMP_MINIMUM_USER
        {
            self.time = millis + millis_in_day
                - i64::from(self.internal_get(ZoneOffset))
                - i64::from(self.internal_get(DstOffset));
        } else {
            self.time = millis + millis_in_day - i64::from(self.compute_zone_offset(millis, millis_in_day));
        }
    }

    /// `FieldCalendar::HandleGetMonthLength`
    pub(crate) fn base_handle_get_month_length(&mut self, eyear: i32, month: i32) -> i32 {
        let Some(next_month) = try_add(month, 1) else {
            self.fail();
            return 0;
        };
        let next = S::handle_compute_month_start(self, eyear, next_month, true);
        let this = S::handle_compute_month_start(self, eyear, month, true);
        (next - this) as i32
    }

    /// `FieldCalendar::HandleGetYearLength`
    pub(crate) fn base_handle_get_year_length(&mut self, eyear: i32) -> i32 {
        let next = S::handle_compute_month_start(self, eyear.wrapping_add(1), 0, false);
        let this = S::handle_compute_month_start(self, eyear, 0, false);
        (next - this) as i32
    }

    /// `FieldCalendar::HandleComputeJulianDay`: the Julian day at which the current fields resolve
    pub(crate) fn base_handle_compute_julian_day(&mut self, best_field: Field) -> i32 {
        let use_month = best_field == Date || best_field == WeekOfMonth || best_field == DayOfWeekInMonth;

        let year = if best_field == WeekOfYear && self.newer_field(YearWoy, Year) == YearWoy {
            self.internal_get(YearWoy)
        } else {
            S::handle_get_extended_year(self)
        };
        self.internal_set(ExtendedYear, year);
        if self.failed || year > i32::MAX / 400 {
            self.failed = true;
            return 0;
        }

        let month = if self.is_set(Month) || self.is_set(OrdinalMonth) {
            self.internal_get_month()
        } else {
            S::default_month_in_year(self, year)
        };
        let mut julian_day =
            S::handle_compute_month_start(self, year, if use_month { month } else { 0 }, use_month) as i32;
        if self.failed {
            return 0;
        }

        if best_field == Date {
            let dom = if self.is_set(Date) {
                self.internal_get_or(Date, 1)
            } else {
                S::default_day_in_month(self, year, month)
            };
            let Some(result) = try_add(dom, julian_day) else {
                self.failed = true;
                return 0;
            };
            return result;
        }
        if best_field == DayOfYear {
            let Some(result) = try_add(self.internal_get(DayOfYear), julian_day) else {
                self.failed = true;
                return 0;
            };
            return result;
        }

        // at this point julian_day is the day before the first day of the year or the month, so the week fields are
        // resolved relative to it
        let first_dow = self.first_day_of_week;
        // the 0-based localized day of week of the first day of the period, 0..6
        let mut first = julian_day_to_day_of_week(julian_day.wrapping_add(1)) - first_dow;
        if first < 0 {
            first += 7;
        }
        let dow_local = self.get_local_dow();
        // the first day with the target day of week, which can fall just before the period
        let mut date = 1 - first + dow_local;

        if best_field == DayOfWeekInMonth {
            if date < 1 {
                date += 7;
            }
            let dim = self.internal_get_or(DayOfWeekInMonth, 1);
            if dim >= 0 {
                match try_multiply(7, dim - 1).and_then(|shift| try_add(date, shift)) {
                    Some(d) => date = d,
                    None => {
                        self.failed = true;
                        return 0;
                    }
                }
            } else {
                // count backwards from the last day with that day of week in the month
                let m = self.internal_get_month_or(0);
                let month_length = S::handle_get_month_length(self, year, m);
                match try_add(month_length.wrapping_sub(date) / 7, dim + 1)
                    .and_then(|shift| try_multiply(shift, 7))
                    .and_then(|shift| try_add(date, shift))
                {
                    Some(d) => date = d,
                    None => {
                        self.failed = true;
                        return 0;
                    }
                }
            }
        } else {
            if best_field == WeekOfYear
                && (!self.is_set(YearWoy)
                    || (self.resolve_fields(YEAR_PRECEDENCE) != Some(YearWoy)
                        && self.stamp[YearWoy as usize] != STAMP_INTERNALLY_SET))
            {
                // the week of the year has to stay within the year it was given for
                let woy = self.internal_get(best_field);
                let next_julian_day = S::handle_compute_month_start(self, year + 1, 0, false) as i32;
                let mut next_first = julian_day_to_day_of_week(next_julian_day.wrapping_add(1)) - first_dow;
                if next_first < 0 {
                    next_first += 7;
                }

                if woy == 1 {
                    // the first week may belong to the next year
                    if next_first > 0 && (7 - next_first) >= self.minimal_days_in_first_week {
                        julian_day = next_julian_day;
                        first = julian_day_to_day_of_week(julian_day.wrapping_add(1)) - first_dow;
                        if first < 0 {
                            first += 7;
                        }
                        date = 1 - first + dow_local;
                    }
                } else if woy >= self.get_limit(best_field, LimitType::LeastMaximum) {
                    // the last week may belong to the previous year
                    let mut test_date = date;
                    if (7 - first) < self.minimal_days_in_first_week {
                        test_date += 7;
                    }
                    match try_multiply(woy - 1, 7)
                        .and_then(|weeks| try_add(weeks, test_date))
                        .and_then(|t| try_add(julian_day, t))
                    {
                        Some(t) => test_date = t,
                        None => {
                            self.failed = true;
                            return 0;
                        }
                    }
                    if test_date > next_julian_day {
                        let Some(previous_year) = try_add(year, -1) else {
                            self.failed = true;
                            return 0;
                        };
                        julian_day = S::handle_compute_month_start(self, previous_year, 0, false) as i32;
                        if self.failed {
                            return 0;
                        }
                        first = julian_day_to_day_of_week(julian_day.wrapping_add(1)) - first_dow;
                        if first < 0 {
                            first += 7;
                        }
                        date = 1 - first + dow_local;
                    }
                }
            }

            if (7 - first) < self.minimal_days_in_first_week {
                date += 7;
            }
            match try_add(self.internal_get(best_field), -1)
                .and_then(|weeks| try_multiply(7, weeks))
                .and_then(|weeks| try_add(date, weeks))
            {
                Some(d) => date = d,
                None => {
                    self.failed = true;
                    return 0;
                }
            }
        }

        match try_add(julian_day, date) {
            Some(jd) => jd,
            None => {
                self.failed = true;
                0
            }
        }
    }

    /// `FieldCalendar::GetLocalDOW`: the 0-based day of week of the current fields, relative to the first day of the week
    fn get_local_dow(&self) -> i32 {
        let mut dow_local = match self.resolve_fields(DOW_PRECEDENCE) {
            Some(DayOfWeek) => self.internal_get(DayOfWeek).wrapping_sub(self.first_day_of_week),
            Some(DowLocal) => self.internal_get(DowLocal).wrapping_sub(1),
            _ => 0,
        };
        dow_local %= 7;
        if dow_local < 0 {
            dow_local += 7;
        }
        dow_local
    }

    /// `FieldCalendar::HandleGetExtendedYearFromWeekFields`: the extended year that a year and week of the
    /// week-based year describe
    pub(crate) fn handle_get_extended_year_from_week_fields(&mut self, year_woy: i32, woy: i32) -> i32 {
        let best_field = self.resolve_fields(S::date_precedence());
        let dow_local = self.get_local_dow();
        let first_dow = self.first_day_of_week;
        let jan1_start = S::handle_compute_month_start(self, year_woy, 0, false) as i32;
        let next_jan1_start = S::handle_compute_month_start(self, year_woy.wrapping_add(1), 0, false) as i32;

        let mut first = julian_day_to_day_of_week(jan1_start.wrapping_add(1)) - first_dow;
        if first < 0 {
            first += 7;
        }
        // whether the first week of the year is too short to belong to it
        let jan1_in_prev_year = (7 - first) < self.minimal_days_in_first_week;

        match best_field {
            Some(WeekOfYear) => {
                if woy == 1 {
                    if jan1_in_prev_year {
                        return year_woy;
                    }
                    // the first week is split between the two years
                    return if dow_local < first {
                        year_woy.wrapping_sub(1)
                    } else {
                        year_woy
                    };
                }
                if woy >= self.get_limit(WeekOfYear, LimitType::LeastMaximum) {
                    // the last week may already be the first week of the next year
                    let mut jd = jan1_start
                        .wrapping_add(7 - first)
                        .wrapping_add(woy.wrapping_sub(1).wrapping_mul(7))
                        .wrapping_add(dow_local);
                    if !jan1_in_prev_year {
                        jd = jd.wrapping_sub(7);
                    }
                    return if jd.wrapping_add(1) >= next_jan1_start {
                        year_woy.wrapping_add(1)
                    } else {
                        year_woy
                    };
                }
                year_woy
            }
            Some(Date) => {
                let month = self.internal_get_month();
                if month == 0 && woy >= self.get_limit(WeekOfYear, LimitType::LeastMaximum) {
                    return year_woy.wrapping_add(1);
                }
                if woy == 1 {
                    return if month == 0 { year_woy } else { year_woy.wrapping_sub(1) };
                }
                year_woy
            }
            _ => year_woy,
        }
    }

    //===--------------------------------------------------------------------===//
    // Computing the fields from the time
    //===--------------------------------------------------------------------===//

    /// `FieldCalendar::ComputeFields`
    fn compute_fields(&mut self) {
        let mut local_millis = self.time;
        let (raw_offset, dst_offset) = self.zone.offsets_millis(local_millis);
        local_millis += i64::from(raw_offset + dst_offset);

        // the fields that the calendar system derives from the Julian day start out unset
        const DERIVED: u32 = (1 << Era as u32)
            | (1 << Year as u32)
            | (1 << Month as u32)
            | (1 << Date as u32)
            | (1 << DayOfYear as u32)
            | (1 << ExtendedYear as u32)
            | (1 << OrdinalMonth as u32);
        for i in 0..FIELD_COUNT {
            self.stamp[i] = if DERIVED & (1 << i) != 0 {
                STAMP_UNSET
            } else {
                STAMP_INTERNALLY_SET
            };
        }

        let (days, millis_in_day) = floor_div_rem_i64(local_millis, MILLIS_PER_DAY as i32);
        let days = days + i64::from(JULIAN_1970_CE);
        if days > i64::from(i32::MAX) || days < i64::from(i32::MIN) {
            self.failed = true;
            return;
        }
        let julian_day = days as i32;
        self.internal_set(JulianDay, julian_day);

        // every calendar system is computed from the proleptic Gregorian fields of the Julian day
        let epoch_day = i64::from(julian_day) - i64::from(JULIAN_1970_CE);
        if epoch_day > i64::from(i32::MAX) || epoch_day < i64::from(i32::MIN) {
            self.failed = true;
            return;
        }
        let g = day_to_fields(epoch_day as i32);
        self.gregorian_year = g.year;
        self.gregorian_month = g.month;
        self.gregorian_dom = g.dom;
        self.gregorian_doy = g.doy;
        self.internal_set(DayOfWeek, g.dow);

        S::handle_compute_fields(self, julian_day);
        self.compute_week_fields();

        let mut millis_in_day = millis_in_day;
        self.fields[MillisecondsInDay as usize] = millis_in_day;
        self.fields[Millisecond as usize] = millis_in_day % 1000;
        millis_in_day /= 1000;
        self.fields[Second as usize] = millis_in_day % 60;
        millis_in_day /= 60;
        self.fields[Minute as usize] = millis_in_day % 60;
        millis_in_day /= 60;
        self.fields[HourOfDay as usize] = millis_in_day;
        self.fields[AmPm as usize] = millis_in_day / 12;
        self.fields[Hour as usize] = millis_in_day % 12;
        self.fields[ZoneOffset as usize] = raw_offset;
        self.fields[DstOffset as usize] = dst_offset;
    }

    /// `FieldCalendar::WeekNumber`: the week number of a day within a period that starts on the given day of week
    fn week_number(&self, desired_day: i32, day_of_period: i32, day_of_week: i32) -> i32 {
        // the 0-based localized day of week of the first day of the period
        let mut period_start_dow = (day_of_week - self.first_day_of_week - day_of_period + 1) % 7;
        if period_start_dow < 0 {
            period_start_dow += 7;
        }
        // fill out the first week, then only count it if it is long enough
        let mut week_no = (desired_day + period_start_dow - 1) / 7;
        if (7 - period_start_dow) >= self.minimal_days_in_first_week {
            week_no += 1;
        }
        week_no
    }

    /// `FieldCalendar::ComputeWeekFields`
    fn compute_week_fields(&mut self) {
        let day_of_week = self.fields[DayOfWeek as usize];
        let mut dow_local = day_of_week - self.first_day_of_week + 1;
        if dow_local < 1 {
            dow_local += 7;
        }
        self.internal_set(DowLocal, dow_local);

        let eyear = self.fields[ExtendedYear as usize];
        let day_of_year = self.fields[DayOfYear as usize];

        // days at the start of a year can fall into the last week of the previous year, and days at the end of a
        // year into the first week of the next one
        let mut year_of_woy = eyear;
        let rel_dow = (day_of_week + 7 - self.first_day_of_week) % 7;
        let rel_dow_jan1 = (day_of_week - day_of_year + 7001 - self.first_day_of_week) % 7;
        let mut woy = (day_of_year - 1 + rel_dow_jan1) / 7;
        if (7 - rel_dow_jan1) >= self.minimal_days_in_first_week {
            woy += 1;
        }

        if woy == 0 {
            // the day is in the last week of the previous year
            let prev_doy = day_of_year + S::handle_get_year_length(self, eyear.wrapping_sub(1));
            woy = self.week_number(prev_doy, prev_doy, day_of_week);
            year_of_woy = year_of_woy.wrapping_sub(1);
        } else {
            let last_doy = S::handle_get_year_length(self, eyear);
            // only the last few days of the year can be in the first week of the next one
            if day_of_year >= (last_doy - 5) {
                let mut last_rel_dow = (rel_dow + last_doy - day_of_year) % 7;
                if last_rel_dow < 0 {
                    last_rel_dow += 7;
                }
                if (6 - last_rel_dow) >= self.minimal_days_in_first_week && (day_of_year + 7 - rel_dow) > last_doy {
                    woy = 1;
                    year_of_woy = year_of_woy.wrapping_add(1);
                }
            }
        }
        self.fields[WeekOfYear as usize] = woy;
        self.fields[YearWoy as usize] = year_of_woy;

        let dom = self.fields[Date as usize];
        self.fields[WeekOfMonth as usize] = self.week_number(dom, dom, day_of_week);
        self.fields[DayOfWeekInMonth as usize] = (dom - 1) / 7 + 1;
    }

    //===--------------------------------------------------------------------===//
    // Arithmetic
    //===--------------------------------------------------------------------===//

    /// `FieldCalendar::AddChecked`
    pub(crate) fn base_add_checked(&mut self, field: Field, amount: i32) {
        if self.failed || amount == 0 {
            return;
        }

        // The fields are added by converting the amount to milliseconds and adding that to the time. For fields of a
        // day or more the wall clock time has to stay the same across a change in the zone offset, which is
        // corrected for afterwards. For smaller fields no correction is made, because it would undo the addition.
        let mut delta = i64::from(amount);
        let mut keep_wall_time = true;

        match field {
            Era => {
                let era = self.get_checked(Era);
                let year = self.get_checked(Year);
                if self.failed {
                    return;
                }
                let Some(sum) = try_add(era, amount) else {
                    self.fail();
                    return;
                };
                self.set_impl(Era, sum);
                self.pin_field(Era);
                // keep the same year within the new era
                self.set_impl(Year, year);
                self.pin_field(Date);
                return;
            }
            Year => {
                // extended years continue across era boundaries
                let year = self.get_checked(ExtendedYear);
                let sum = try_add(year, amount);
                match sum {
                    Some(sum) if !self.failed => {
                        self.set_impl(ExtendedYear, sum);
                        self.pin_field(Date);
                    }
                    _ => self.fail(),
                }
                return;
            }
            YearWoy => {
                // week-based year numbers continue across era boundaries
                let year = self.get_checked(YearWoy);
                match try_add(year, amount) {
                    Some(sum) if !self.failed => {
                        self.set_impl(YearWoy, sum);
                        self.pin_field(Date);
                    }
                    _ => self.fail(),
                }
                return;
            }
            ExtendedYear | Month | OrdinalMonth => {
                let value = self.get_checked(field);
                if self.failed {
                    return;
                }
                let Some(sum) = try_add(value, amount) else {
                    self.fail();
                    return;
                };
                self.set_impl(field, sum);
                // adding a month to the 31st of a month keeps it within the resulting month
                self.pin_field(Date);
                return;
            }
            WeekOfYear | WeekOfMonth | DayOfWeekInMonth => delta *= MILLIS_PER_WEEK,
            AmPm => delta *= 12 * MILLIS_PER_HOUR,
            Date | DayOfYear | DayOfWeek | DowLocal | JulianDay => delta *= MILLIS_PER_DAY,
            HourOfDay | Hour => {
                delta *= MILLIS_PER_HOUR;
                keep_wall_time = false;
            }
            Minute => {
                delta *= MILLIS_PER_MINUTE;
                keep_wall_time = false;
            }
            Second => {
                delta *= MILLIS_PER_SECOND;
                keep_wall_time = false;
            }
            Millisecond | MillisecondsInDay => keep_wall_time = false,
            _ => {
                self.failed = true;
                return;
            }
        }

        let mut prev_offset = 0;
        let mut prev_wall_time = 0;
        if keep_wall_time {
            prev_offset = self.get_checked(DstOffset).wrapping_add(self.get_checked(ZoneOffset));
            prev_wall_time = self.get_checked(MillisecondsInDay);
        }

        let t = self.get_time_checked();
        self.set_time_checked(t.wrapping_add(delta));

        if !keep_wall_time {
            return;
        }
        let mut new_wall_time = self.get_checked(MillisecondsInDay);
        if new_wall_time == prev_wall_time {
            return;
        }
        // a zone transition between the two instants shifted the wall clock time
        let t = self.time;
        let new_offset = self.get_checked(DstOffset).wrapping_add(self.get_checked(ZoneOffset));
        if new_offset == prev_offset {
            return;
        }
        // a shift of a whole day or more must not move the date, which happens for the zones that crossed the date line
        let mut adjustment = prev_offset.wrapping_sub(new_offset);
        adjustment = if adjustment >= 0 {
            adjustment % MILLIS_PER_DAY as i32
        } else {
            -(adjustment.wrapping_neg() % MILLIS_PER_DAY as i32)
        };
        if adjustment != 0 {
            self.set_time_checked(t + i64::from(adjustment));
            new_wall_time = self.get_checked(MillisecondsInDay);
        }
        // the wall clock time does not exist on the resulting date, so it is interpreted with the offsets from after
        // the transition
        if new_wall_time != prev_wall_time && adjustment < 0 {
            self.set_time_checked(t);
        }
    }

    /// `FieldCalendar::TryGuessDifference`: works out the difference from the average length of the field
    fn try_guess_difference(&mut self, start: i64, target: i64, field: Field) -> Option<i32> {
        let length = approximate_field_length(field);
        if length <= 0.0 {
            return None;
        }
        let estimate = (target as f64 - start as f64) / length;
        // a small difference is found by the search in about as many steps as the guess would take to check
        const WORTH_GUESSING: f64 = 8.0;
        if estimate.is_nan()
            || estimate.abs() < WORTH_GUESSING
            || estimate < f64::from(i32::MIN) / 2.0
            || estimate > f64::from(i32::MAX) / 2.0
        {
            return None;
        }

        // The answer is the number of whole fields that fit between the two instants: the largest count that lands
        // on or before the target. The guess is walked to the answer rather than trusted.
        let step: i32 = if target < start { -1 } else { 1 };
        let reaches = |cal: &mut Self, count: i32| -> bool {
            cal.set_time_checked(start);
            S::add_checked(cal, field, count);
            let reached = cal.get_time_checked();
            if cal.failed {
                return false;
            }
            if step > 0 { reached <= target } else { reached >= target }
        };

        const MAX_STEPS: i32 = 4;
        let mut count = estimate as i32;
        if !reaches(self, count) {
            if self.failed {
                return None;
            }
            // the guess passed the target, so walk back to the last count that does not
            for _ in 0..MAX_STEPS {
                count -= step;
                if reaches(self, count) {
                    return Some(count);
                }
                if self.failed {
                    return None;
                }
            }
            return None;
        }
        // the guess lands on or before the target, so walk forward while the next one still does
        for _ in 0..MAX_STEPS {
            if !reaches(self, count + step) {
                if self.failed {
                    return None;
                }
                return Some(count);
            }
            count += step;
        }
        None
    }

    /// `FieldCalendar::FieldDifference`: the number of times the field has to be incremented to reach the target
    pub(crate) fn field_difference_impl(&mut self, target: i64, field: Field) -> i32 {
        self.failed = false;
        let mut min: i32 = 0;
        let start = self.get_time_checked();
        if field == Era {
            // eras can start partway through a year, so only count complete eras between the two dates
            let start_era = self.get_checked(Era);
            self.set_time_checked(target);
            let target_era = self.get_checked(Era);
            let difference = i64::from(target_era) - i64::from(start_era);
            if self.failed {
                return 0;
            }
            if difference < i64::from(i32::MIN) || difference > i64::from(i32::MAX) {
                self.fail();
                return 0;
            }
            // start by applying the difference between the two era numbers
            let mut result = difference as i32;
            self.set_time_checked(start);
            S::add_checked(self, field, result);
            let reached = self.get_time_checked();
            if self.failed {
                return 0;
            }
            // check whether applying the era number difference reaches the target without overshooting it
            if reached == target
                || (if start < target {
                    reached < target
                } else {
                    reached > target
                })
            {
                return result;
            }
            result += if start < target { -1 } else { 1 };
            // leave the calendar at the date reached by the returned difference
            self.set_time_checked(start);
            S::add_checked(self, field, result);
            return if self.failed { 0 } else { result };
        }

        // most differences are close to what the average length of the field predicts
        if start != target
            && let Some(guess) = self.try_guess_difference(start, target, field)
        {
            min = guess;
            self.set_time_checked(start);
            S::add_checked(self, field, min);
            return min;
        }
        self.failed = false;
        // the amount is always added to the start, so that adding a year to February 29 four times in a row does
        // not get stuck on February 28
        if start < target {
            let mut max: i32 = 1;
            // double the amount until it overshoots
            while !self.failed {
                self.set_time_checked(start);
                S::add_checked(self, field, max);
                let ms = self.get_time_checked();
                if ms == target {
                    return max;
                }
                if ms > target {
                    break;
                }
                if max == i32::MAX {
                    self.failed = true;
                    return 0;
                }
                min = max;
                max = ((max as u32) << 1) as i32;
                if max < 0 {
                    max = i32::MAX;
                }
            }
            while (max - min) > 1 && !self.failed {
                let t = min + (max - min) / 2;
                self.set_time_checked(start);
                S::add_checked(self, field, t);
                let ms = self.get_time_checked();
                if ms == target {
                    return t;
                } else if ms > target {
                    max = t;
                } else {
                    min = t;
                }
            }
        } else if start > target {
            let mut max: i32 = -1;
            while !self.failed {
                self.set_time_checked(start);
                S::add_checked(self, field, max);
                let ms = self.get_time_checked();
                if ms == target {
                    return max;
                }
                if ms < target {
                    break;
                }
                min = max;
                max = ((max as u32) << 1) as i32;
                if max == 0 {
                    self.failed = true;
                    return 0;
                }
            }
            while min.wrapping_sub(max) > 1 && !self.failed {
                let t = min.wrapping_add(max.wrapping_sub(min) / 2);
                self.set_time_checked(start);
                S::add_checked(self, field, t);
                let ms = self.get_time_checked();
                if ms == target {
                    return t;
                } else if ms < target {
                    max = t;
                } else {
                    min = t;
                }
            }
        }
        // leave the calendar at the end point
        self.set_time_checked(start);
        S::add_checked(self, field, min);
        min
    }

    //===--------------------------------------------------------------------===//
    // Actual limits
    //===--------------------------------------------------------------------===//

    /// `FieldCalendar::PrepareGetActual`: sets up a clone for a GetActualMaximum or GetActualMinimum computation
    pub(crate) fn prepare_get_actual(&mut self, field: Field, is_minimum: bool) {
        self.set_impl(MillisecondsInDay, 0);

        match field {
            Year | ExtendedYear => {
                let v = self.get_limit(DayOfYear, LimitType::GreatestMinimum);
                self.set_impl(DayOfYear, v);
            }
            YearWoy | Month => {
                if field == YearWoy {
                    let v = self.get_limit(WeekOfYear, LimitType::GreatestMinimum);
                    self.set_impl(WeekOfYear, v);
                }
                let v = self.get_limit(Date, LimitType::GreatestMinimum);
                self.set_impl(Date, v);
            }
            DayOfWeekInMonth => {
                // the maximum occurs for the day of week of the first of the month
                self.set_impl(Date, 1);
                let dow = self.get_impl(DayOfWeek);
                self.set_impl(DayOfWeek, dow);
            }
            WeekOfMonth | WeekOfYear => {
                // the last week of a month or year contains the first day of the week, and the first week contains
                // the last day of the week
                let mut dow = self.first_day_of_week;
                if is_minimum {
                    dow = (dow + 6) % 7;
                    if dow < SUNDAY {
                        dow += 7;
                    }
                }
                self.set_impl(DayOfWeek, dow);
            }
            _ => {}
        }

        // setting the field itself last gives it the newest stamp
        let v = self.get_limit(field, LimitType::GreatestMinimum);
        self.set_impl(field, v);
    }

    /// `FieldCalendar::GetActualHelper`: walks a field from one limit towards the other until it stops normalizing
    /// to itself
    fn get_actual_helper(&mut self, field: Field, mut start_value: i32, end_value: i32) -> i32 {
        if start_value == end_value {
            return start_value;
        }
        let delta = if end_value > start_value { 1 } else { -1 };

        let mut work = self.clone();
        work.prepare_get_actual(field, delta < 0);
        work.set_impl(field, start_value);
        if work.get_impl(field) != start_value {
            return start_value;
        }
        let mut result = start_value;
        loop {
            start_value += delta;
            S::add_checked(&mut work, field, delta);
            if work.get_impl(field) != start_value {
                break;
            }
            result = start_value;
            if start_value == end_value {
                break;
            }
        }
        self.failed = work.failed;
        result
    }

    /// `FieldCalendar::GetActualMaximum`
    pub(crate) fn base_get_actual_maximum(&mut self, field: Field) -> i32 {
        self.failed = false;
        self.get_actual_maximum_checked(field)
    }

    /// `FieldCalendar::GetActualMaximumChecked`
    pub(crate) fn get_actual_maximum_checked(&mut self, field: Field) -> i32 {
        if self.failed {
            return 0;
        }
        match field {
            Date => {
                let mut work = self.clone();
                work.prepare_get_actual(field, false);
                let eyear = work.get_impl(ExtendedYear);
                let month = work.get_impl(Month);
                let result = S::handle_get_month_length(self, eyear, month);
                self.failed = work.failed;
                result
            }
            DayOfYear => {
                let mut work = self.clone();
                work.prepare_get_actual(field, false);
                let eyear = work.get_impl(ExtendedYear);
                let result = S::handle_get_year_length(self, eyear);
                self.failed = work.failed;
                result
            }
            DayOfWeek | AmPm | Hour | HourOfDay | Minute | Second | Millisecond | ZoneOffset | DstOffset | DowLocal
            | JulianDay | MillisecondsInDay => self.get_limit(field, LimitType::Maximum),
            _ => {
                let least = self.get_limit(field, LimitType::LeastMaximum);
                let max = self.get_limit(field, LimitType::Maximum);
                self.get_actual_helper(field, least, max)
            }
        }
    }

    /// `FieldCalendar::GetActualMinimumChecked`
    fn get_actual_minimum_checked(&mut self, field: Field) -> i32 {
        if self.failed {
            return 0;
        }
        let greatest = self.get_limit(field, LimitType::GreatestMinimum);
        let min = self.get_limit(field, LimitType::Minimum);
        self.get_actual_helper(field, greatest, min)
    }

    /// `FieldCalendar::PinField`: clamps a field to the range that it can actually have
    pub(crate) fn pin_field(&mut self, field: Field) {
        let max = self.get_actual_maximum_checked(field);
        let min = self.get_actual_minimum_checked(field);
        if self.failed {
            return;
        }
        if self.fields[field as usize] > max {
            self.set_impl(field, max);
        } else if self.fields[field as usize] < min {
            self.set_impl(field, min);
        }
    }
}

/// `ApproximateFieldLength`: roughly how long a field is, in milliseconds
fn approximate_field_length(field: Field) -> f64 {
    match field {
        Era => 0.0,
        Year | YearWoy | ExtendedYear => 365.2425 * MILLIS_PER_DAY as f64,
        Month | OrdinalMonth => 30.436875 * MILLIS_PER_DAY as f64,
        WeekOfYear | WeekOfMonth | DayOfWeekInMonth => MILLIS_PER_WEEK as f64,
        Date | DayOfYear | DayOfWeek | DowLocal | JulianDay => MILLIS_PER_DAY as f64,
        AmPm => 12.0 * MILLIS_PER_HOUR as f64,
        Hour | HourOfDay => MILLIS_PER_HOUR as f64,
        Minute => MILLIS_PER_MINUTE as f64,
        Second => MILLIS_PER_SECOND as f64,
        _ => 1.0,
    }
}

impl<S: System> Calendar for FieldCalendar<S> {
    fn copy(&self) -> Box<dyn Calendar> {
        Box::new(self.clone())
    }

    fn kind(&self) -> &'static str {
        self.sys.kind()
    }

    fn set_zone(&mut self, zone: Arc<Zone>) {
        self.set_zone_impl(zone);
    }

    fn set_time(&mut self, millis: i64) {
        self.set_time_impl(millis);
    }

    fn time(&mut self) -> i64 {
        // the time is what an operation is read back out of, so a failure along the way is still the answer
        self.get_time_checked()
    }

    fn get(&mut self, field: Field) -> i32 {
        self.get_impl(field)
    }

    fn has_failed(&self) -> bool {
        self.failed
    }

    fn set(&mut self, field: Field, value: i32) {
        self.set_impl(field, value);
    }

    fn add(&mut self, field: Field, amount: i32) {
        S::add_checked(self, field, amount);
    }

    fn field_difference(&mut self, target: i64, field: Field) -> i32 {
        self.field_difference_impl(target, field)
    }

    fn maximum(&self, field: Field) -> i32 {
        self.get_limit(field, LimitType::Maximum)
    }

    fn actual_maximum(&mut self, field: Field) -> i32 {
        S::actual_maximum(self, field)
    }

    fn set_first_day_of_week(&mut self, dow: i32) {
        self.set_first_day_of_week_impl(dow);
    }

    fn set_minimal_days_in_first_week(&mut self, days: i32) {
        self.set_minimal_days_in_first_week_impl(days);
    }
}
