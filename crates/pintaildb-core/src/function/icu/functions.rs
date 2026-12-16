// Ported from cpp-baseline/extension/icu/icu-datepart.cpp, icu-datetrunc.cpp and icu-dateadd.cpp @ rust-port-baseline

//! The functions ICU gives TIMESTAMPTZ: the parts and truncations of its local time in the session's zone, and the
//! intervals added to it by the calendar. Typed kernels, which the core functions hand a TIMESTAMPTZ to when ICU is
//! loaded.

use super::Zone;
use super::calendared::{self, Cal};
use crate::function::dates::{Part, date_part_of, parse_part, truncate};
use pintaildb_common::executor;
use pintaildb_common::types::{DatePart, Interval, LogicalTypeId, MICROS_PER_DAY, MICROS_PER_SEC, NANOS_PER_MICRO};
use pintaildb_common::vector::{DataChunk, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};

fn is_finite(value: i64) -> bool {
    value != i64::MAX && value != -i64::MAX
}

fn overflow() -> Error {
    Error::new(ErrorKind::Conversion, "ICU date overflows timestamp range")
}

/// A zone with the session's calendar: what the C++ keeps as its `Calendar`. A calendar other than the Gregorian
/// one goes through [`super::calendared`]; the Gregorian one through the faster arithmetic of this file.
pub struct Clock<'a> {
    pub zone: &'a Zone,
    cal: Option<Cal>,
}

impl<'a> Clock<'a> {
    /// The calendar of the zone's `calendar`.
    pub fn new(zone: &'a Zone) -> Clock<'a> {
        Clock {
            zone,
            cal: calendared::calendar_of(zone),
        }
    }

    /// The calendar named `calendar` in a zone that does not carry the session's, as one a function names.
    pub fn named(zone: &'a Zone, calendar: &str) -> Clock<'a> {
        if calendar == zone.calendar {
            return Clock::new(zone);
        }
        Clock {
            zone,
            cal: calendared::calendar_in(zone, calendar),
        }
    }

    /// The session's calendar system, for a zone a function names.
    pub fn session_calendar() -> &'static str {
        super::current().map_or("gregorian", |zone| zone.calendar)
    }

    pub fn calendar(&mut self) -> Option<&mut Cal> {
        self.cal.as_mut()
    }

    /// `ICUBindIntervalMonths`: INTERVALs need a calendar of at most 12 months.
    pub fn check_intervals(&self) -> Result<()> {
        self.cal.as_ref().map_or(Ok(()), calendared::check_intervals)
    }

    pub(crate) fn part(&mut self, part: DatePart, instant: i64) -> Result<Option<Part>> {
        match &mut self.cal {
            Some(cal) => calendared::part_of(cal, part, instant),
            None => part_of(self.zone, part, instant),
        }
    }

    pub fn truncate(&mut self, part: DatePart, instant: i64) -> Result<i64> {
        match &mut self.cal {
            Some(cal) => calendared::truncate(cal, part, instant),
            None => truncate_instant(self.zone, part, instant),
        }
    }

    pub fn add(&mut self, instant: i64, interval: Interval) -> Result<i64> {
        match &mut self.cal {
            Some(cal) => calendared::add(cal, instant, interval),
            None => add(self.zone, instant, interval),
        }
    }

    pub fn subtract(&mut self, end: i64, start: i64) -> Result<Interval> {
        match &mut self.cal {
            Some(cal) => calendared::between(cal, end, start, false),
            None => subtract(self.zone, end, start),
        }
    }

    /// `SubtractFactory(DAY)`: the whole days from `start` to `end`.
    fn day_difference(&mut self, start: i64, end: i64) -> Result<i64> {
        match &mut self.cal {
            Some(cal) => calendared::subtract_part(cal, DatePart::Day, start, end),
            None => day_difference(self.zone, start, end),
        }
    }

    /// `SubtractFactory(MONTH)` of the starts of two months.
    fn month_difference(&mut self, start: i64, end: i64) -> Result<i64> {
        let zone = self.zone;
        match &mut self.cal {
            Some(cal) => {
                let months = calendared::subtract_part(cal, DatePart::Month, start, end)?;
                i32::try_from(months).map(i64::from).map_err(|_| {
                    Error::new(
                        ErrorKind::Conversion,
                        format!("Type INT64 with value {months} can't be cast because the value is out of range for the destination type INT32"),
                    )
                })
            }
            None => {
                let month_of = |instant: i64| -> Result<i64> {
                    let local = zone.local(instant).ok_or_else(overflow)?;
                    let (year, month, _) =
                        pintaildb_common::types::Date(local.div_euclid(MICROS_PER_DAY) as i32).to_ymd();
                    Ok(i64::from(year) * 12 + i64::from(month))
                };
                Ok(month_of(end)? - month_of(start)?)
            }
        }
    }

    /// The offset of the zone at an instant, in seconds.
    fn offset_at(&mut self, instant: i64) -> Result<i64> {
        match &mut self.cal {
            Some(cal) => Ok(calendared::offset_at(cal, instant)? / 1000),
            None => Ok(i64::from(self.zone.offset_at(instant))),
        }
    }
}

/// `ICUDatePart`: a part of the local time of an instant in microseconds; `None` for an infinity, which has none.
pub(in crate::function) fn part_of(zone: &Zone, part: DatePart, instant: i64) -> Result<Option<Part>> {
    if !is_finite(instant) {
        return Ok(None);
    }
    let offset = zone.offset_at(instant);
    Ok(Some(match part {
        DatePart::Timezone => Part::Integer(i64::from(offset)),
        DatePart::TimezoneHour => Part::Integer(i64::from(offset / 3600)),
        DatePart::TimezoneMinute => Part::Integer(i64::from(offset % 3600 / 60)),
        DatePart::Epoch => Part::Double(instant as f64 / MICROS_PER_SEC as f64),
        // the year of the calendar is that of its era: 1 BC is year 1 of era 0
        DatePart::Era | DatePart::Year | DatePart::Decade | DatePart::Century | DatePart::Millennium => {
            let (days, _) = local_day_time(instant, offset)?;
            let (year, _, _) = pintaildb_common::types::Date(days).to_ymd();
            let year = i64::from(year);
            let (era, year) = if year > 0 { (1, year) } else { (0, 1 - year) };
            let signed = |v: i64| if era > 0 { v } else { -v };
            Part::Integer(match part {
                DatePart::Era => era,
                DatePart::Year => year,
                DatePart::Decade => year / 10,
                DatePart::Century => signed((year - 1) / 100 + 1),
                _ => signed((year - 1) / 1000 + 1),
            })
        }
        _ => {
            let (days, time) = local_day_time(instant, offset)?;
            date_part_of(part, days, time)?
        }
    }))
}

/// The local day and time of day of `instant` at `offset` seconds. ICU's calendar fields don't overflow
/// at the ends of the timestamp range, where the local time can pass `i64`.
fn local_day_time(instant: i64, offset: i32) -> Result<(i32, i64)> {
    let local = i128::from(instant) + i128::from(offset) * i128::from(MICROS_PER_SEC);
    let day = i32::try_from(local.div_euclid(i128::from(MICROS_PER_DAY))).map_err(|_| overflow())?;
    Ok((day, local.rem_euclid(i128::from(MICROS_PER_DAY)) as i64))
}

/// The microseconds of an instant of TIMESTAMPTZ or TIMESTAMPTZ_NS.
fn micros_of(instant: i64, nanoseconds: bool) -> i64 {
    if nanoseconds && is_finite(instant) {
        instant.div_euclid(NANOS_PER_MICRO)
    } else {
        instant
    }
}

/// A part of each row of `input` (TIMESTAMPTZ or TIMESTAMPTZ_NS), into BIGINT or DOUBLE `result`.
pub fn date_part(zone: &Zone, part: DatePart, input: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    let mut clock = Clock::new(zone);
    let nanoseconds = input.logical_type().id() == LogicalTypeId::TimestampTzNs;
    if result.logical_type().id() == LogicalTypeId::Double {
        executor::unary_fallible::<i64, f64>(input, result, count, |instant| {
            Ok(clock
                .part(part, micros_of(instant, nanoseconds))?
                .map(|part| match part {
                    Part::Integer(v) => v as f64,
                    Part::Double(v) => v,
                }))
        })
    } else {
        executor::unary_fallible::<i64, i64>(input, result, count, |instant| {
            Ok(clock
                .part(part, micros_of(instant, nanoseconds))?
                .map(|part| match part {
                    Part::Integer(v) => v,
                    Part::Double(v) => v as i64,
                }))
        })
    }
}

/// The rows of a VARCHAR specifier and a TIMESTAMPTZ, each turned into a value or NULL by `f`.
fn with_parts<R: pintaildb_common::types::NativeType>(
    parts: &Vector,
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(DatePart, i64) -> Result<Option<R>>,
) -> Result<()> {
    if parts.vector_type() == VectorType::Constant && input.vector_type() == VectorType::Constant {
        let constant = with_parts_flat(parts, input, result, 1, &mut f);
        result.set_constant();
        return constant;
    }
    with_parts_flat(parts, input, result, count, &mut f)
}

fn with_parts_flat<R: pintaildb_common::types::NativeType>(
    parts: &Vector,
    input: &Vector,
    result: &mut Vector,
    count: usize,
    f: &mut impl FnMut(DatePart, i64) -> Result<Option<R>>,
) -> Result<()> {
    let names = parts.to_unified(count);
    let values = input.to_unified(count);
    let instants = values.data::<i64>();
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    let mut last: Option<(Vec<u8>, DatePart)> = None;
    {
        let out = result.data_mut::<R>();
        for (row, slot) in out.iter_mut().enumerate().take(count) {
            let (name_index, value_index) = (names.sel.get(row), values.sel.get(row));
            if !names.validity.is_valid(name_index) || !values.validity.is_valid(value_index) {
                nulls.push(row);
                continue;
            }
            let name = names.str_at(row);
            let part = match &last {
                Some((bytes, part)) if bytes.as_slice() == name => *part,
                _ => {
                    let part = parse_part(&String::from_utf8_lossy(name))?;
                    last = Some((name.to_vec(), part));
                    part
                }
            };
            match f(part, instants[value_index])? {
                Some(value) => *slot = value,
                None => nulls.push(row),
            }
        }
    }
    nulls.into_iter().for_each(|row| result.set_null(row, true));
    Ok(())
}

/// `date_part(specifier, TIMESTAMPTZ)` with the specifier a column.
pub fn date_part_call(zone: &Zone, parts: &Vector, input: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    let mut clock = Clock::new(zone);
    let nanoseconds = input.logical_type().id() == LogicalTypeId::TimestampTzNs;
    if result.logical_type().id() == LogicalTypeId::Double {
        with_parts::<f64>(parts, input, result, count, |part, instant| {
            Ok(clock
                .part(part, micros_of(instant, nanoseconds))?
                .map(|part| match part {
                    Part::Integer(v) => v as f64,
                    Part::Double(v) => v,
                }))
        })
    } else {
        with_parts::<i64>(parts, input, result, count, |part, instant| {
            Ok(clock
                .part(part, micros_of(instant, nanoseconds))?
                .map(|part| match part {
                    Part::Integer(v) => v,
                    Part::Double(v) => v as i64,
                }))
        })
    }
}

/// `ICUDateTrunc`: the start of the part of the local time an instant is in, as an instant.
pub fn truncate_instant(zone: &Zone, part: DatePart, instant: i64) -> Result<i64> {
    if !is_finite(instant) {
        return Ok(instant);
    }
    // `GetTimeUnsafe`: a start outside the range of TIMESTAMPTZ
    let out_of_range = || {
        Error::new(
            ErrorKind::OutOfRange,
            "Unable to get calendar time: timestamp out of range",
        )
    };
    // ICU's years are years of an era: those parts count them from 1 BC down, and in the era itself
    if matches!(
        part,
        DatePart::Era | DatePart::Decade | DatePart::Century | DatePart::Millennium
    ) {
        let mut cal = super::calendar::create("gregorian", std::sync::Arc::new(zone.clone()))
            .ok_or_else(|| Error::new(ErrorKind::Internal, "no Gregorian calendar"))?;
        return calendared::truncate(&mut cal, part, instant);
    }
    let local = zone.local(instant).ok_or_else(out_of_range)?;
    let truncated = truncate(part, local).map_err(|e| {
        if e.kind == ErrorKind::Conversion {
            out_of_range()
        } else {
            e
        }
    })?;
    // a truncation within the day keeps the offset of the instant, as clearing the time fields does not move it
    // across a transition
    if matches!(
        part,
        DatePart::Hour
            | DatePart::Minute
            | DatePart::Second
            | DatePart::Epoch
            | DatePart::Milliseconds
            | DatePart::Microseconds
    ) {
        return instant
            .checked_sub(local - truncated)
            .filter(|v| is_finite(*v))
            .ok_or_else(out_of_range);
    }
    zone.instant(truncated).ok_or_else(out_of_range)
}

/// `date_trunc(specifier, TIMESTAMPTZ)` into TIMESTAMPTZ.
pub fn date_trunc(zone: &Zone, parts: &Vector, input: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    let mut clock = Clock::new(zone);
    with_parts::<i64>(parts, input, result, count, |part, instant| {
        clock.truncate(part, instant).map(Some)
    })
}

/// `ICUCalendarAdd::Operation`: an interval added to an instant. Months and days move the local time, the rest the
/// instant; a negative interval adds its time first, a positive one last.
pub fn add(zone: &Zone, instant: i64, interval: Interval) -> Result<i64> {
    if !is_finite(instant) {
        return Ok(instant);
    }
    // the months, then the days, on the wall clock; the local time of an instant at the edge of the range can be
    // outside it, as the fields of ICU's calendar are not
    let calendar = |instant: i64| -> Result<i64> {
        use pintaildb_common::types::Date;
        if interval.months == 0 && interval.days == 0 {
            return Ok(instant);
        }
        let day = i128::from(MICROS_PER_DAY);
        let local = i128::from(instant) + i128::from(zone.offset_at(instant)) * i128::from(MICROS_PER_SEC);
        let (days, time) = (local.div_euclid(day), local.rem_euclid(day));
        let (year, month, dom) = Date(i32::try_from(days).map_err(|_| overflow())?).to_ymd();
        let months = i64::from(year) * 12 + i64::from(month - 1) + i64::from(interval.months);
        let year = i32::try_from(months.div_euclid(12)).map_err(|_| overflow())?;
        let month = months.rem_euclid(12) as i32 + 1;
        let date = Date::from_ymd(year, month, dom.min(Date::month_days(year, month))).ok_or_else(overflow)?;
        let moved = (i128::from(date.0) + i128::from(interval.days)) * day + time;
        // the offset of a local time outside the range is that of the edge, where the zone keeps its first or last
        let clamped = moved.clamp(i128::from(-i64::MAX), i128::from(i64::MAX - 1)) as i64;
        let result = moved - i128::from(zone.local_offset(clamped)) * i128::from(MICROS_PER_SEC);
        i64::try_from(result)
            .ok()
            .filter(|v| is_finite(*v))
            .ok_or_else(overflow)
    };
    let elapsed = |instant: i64| instant.checked_add(interval.micros).ok_or_else(overflow);
    let result = if interval.months < 0 || interval.days < 0 || interval.micros < 0 {
        calendar(elapsed(instant)?)?
    } else {
        elapsed(calendar(instant)?)?
    };
    if is_finite(result) { Ok(result) } else { Err(overflow()) }
}

/// `ICUCalendarSub` of two instants: the whole days of the calendar from `start` (which keep the wall clock), then
/// the time that has elapsed after them.
pub fn subtract(zone: &Zone, end: i64, start: i64) -> Result<Interval> {
    if !is_finite(end) || !is_finite(start) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Cannot subtract infinite timestamps",
        ));
    }
    if start > end {
        let negated = subtract(zone, start, end)?;
        return Ok(Interval {
            months: -negated.months,
            days: -negated.days,
            micros: -negated.micros,
        });
    }
    let days_after = |days: i32| {
        add(
            zone,
            start,
            Interval {
                months: 0,
                days,
                micros: 0,
            },
        )
    };
    let (Some(start_local), Some(end_local)) = (zone.local(start), zone.local(end)) else {
        return Err(overflow());
    };
    // `fieldDifference`: the most days that do not pass `end`
    let mut days = i32::try_from((end_local - start_local).div_euclid(MICROS_PER_DAY)).map_err(|_| overflow())?;
    while days > 0 && days_after(days)? > end {
        days -= 1;
    }
    while days < i32::MAX && days_after(days + 1).is_ok_and(|v| v <= end) {
        days += 1;
    }
    Ok(Interval {
        months: 0,
        days,
        micros: end - days_after(days)?,
    })
}

/// TIMESTAMPTZ minus TIMESTAMPTZ in the session's calendar.
fn subtract_instants(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let Some(zone) = super::current() else {
        return Err(Error::new(
            ErrorKind::Internal,
            "TIMESTAMPTZ - TIMESTAMPTZ of ICU without a time zone",
        ));
    };
    let (ends, starts) = (&args.columns()[0], &args.columns()[1]);
    let mut clock = Clock::new(&zone);
    clock.check_intervals()?;
    executor::binary_fallible::<i64, i64, Interval>(ends, starts, result, args.len(), |end, start| {
        clock.subtract(end, start).map(Some)
    })
}

/// TIMESTAMPTZ (or TIMESTAMPTZ_NS) plus or minus INTERVAL, the interval in `intervals`; `negate` subtracts it.
pub fn add_intervals(
    zone: &Zone,
    instants: &Vector,
    intervals: &Vector,
    result: &mut Vector,
    count: usize,
    negate: bool,
) -> Result<()> {
    let nanoseconds = instants.logical_type().id() == LogicalTypeId::TimestampTzNs;
    let mut clock = Clock::new(zone);
    clock.check_intervals()?;
    executor::binary_fallible::<i64, Interval, i64>(instants, intervals, result, count, |instant, interval| {
        let interval = if negate {
            // `Interval::Invert`, which checks the days, then the micros, then the months
            let days = interval.days.checked_neg().ok_or_else(|| range("days"))?;
            let micros = interval.micros.checked_neg().ok_or_else(|| range("micros"))?;
            let months = interval.months.checked_neg().ok_or_else(|| range("months"))?;
            Interval { months, days, micros }
        } else {
            interval
        };
        if !nanoseconds || !is_finite(instant) {
            return clock.add(instant, interval).map(Some);
        }
        let (micros, nanos) = (instant.div_euclid(NANOS_PER_MICRO), instant.rem_euclid(NANOS_PER_MICRO));
        clock
            .add(micros, interval)?
            .checked_mul(NANOS_PER_MICRO)
            .and_then(|v| v.checked_add(nanos))
            .map(Some)
            .ok_or_else(|| Error::new(ErrorKind::OutOfRange, "Cannot add interval to timestamp_tz_ns"))
    })
}

fn range(field: &str) -> Error {
    Error::new(ErrorKind::OutOfRange, format!("Interval {field} value out of range"))
}

/// The rows of a VARCHAR zone name and a value, each turned into a value or NULL by `f` with the zone.
fn with_zones<R: pintaildb_common::types::NativeType>(
    names: &Vector,
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(&Zone, i64) -> Result<Option<R>>,
) -> Result<()> {
    let constant = names.vector_type() == VectorType::Constant && input.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let zones = names.to_unified(rows);
    let values = input.to_unified(rows);
    let raw = values.data::<i64>();
    result.prepare_flat(rows.max(1));
    let mut nulls = Vec::new();
    // `CalendarCacheState`: the zone of the last name
    let mut last: Option<(Vec<u8>, std::sync::Arc<Zone>)> = None;
    {
        let out = result.data_mut::<R>();
        for (row, slot) in out.iter_mut().enumerate().take(rows) {
            let (name_index, value_index) = (zones.sel.get(row), values.sel.get(row));
            if !zones.validity.is_valid(name_index) || !values.validity.is_valid(value_index) {
                nulls.push(row);
                continue;
            }
            let name = zones.str_at(row);
            let zone = match &last {
                Some((bytes, zone)) if bytes.as_slice() == name => zone.clone(),
                _ => {
                    let zone = super::find_zone(&String::from_utf8_lossy(name))?;
                    last = Some((name.to_vec(), zone.clone()));
                    zone
                }
            };
            match f(&zone, raw[value_index])? {
                Some(value) => *slot = value,
                None => nulls.push(row),
            }
        }
    }
    nulls.into_iter().for_each(|row| result.set_null(row, true));
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// `timezone(zone, TIMESTAMP)` (`ICUFromNaiveTimestamp`): the instant of a local time in the zone.
fn timezone_from_naive(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let nanoseconds = args.columns()[1].logical_type().id() == LogicalTypeId::TimestampNs;
    with_zones::<i64>(
        &args.columns()[0],
        &args.columns()[1],
        result,
        args.len(),
        |zone, naive| {
            if !is_finite(naive) {
                return Ok(Some(naive));
            }
            if !nanoseconds {
                return zone
                    .instant(naive)
                    .filter(|v| is_finite(*v))
                    .map(Some)
                    .ok_or_else(overflow);
            }
            let (micros, nanos) = (naive.div_euclid(NANOS_PER_MICRO), naive.rem_euclid(NANOS_PER_MICRO));
            zone.instant(micros)
                .and_then(|v| v.checked_mul(NANOS_PER_MICRO)?.checked_add(nanos))
                .filter(|v| is_finite(*v))
                .map(Some)
                .ok_or_else(|| Error::new(ErrorKind::Conversion, "ICU date overflows timestamp_ns range"))
        },
    )
}

/// `timezone(zone, TIMESTAMPTZ)` (`ICUToNaiveTimestamp`): the local time of an instant in the zone.
fn timezone_to_naive(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let nanoseconds = args.columns()[1].logical_type().id() == LogicalTypeId::TimestampTzNs;
    with_zones::<i64>(
        &args.columns()[0],
        &args.columns()[1],
        result,
        args.len(),
        |zone, instant| {
            if !is_finite(instant) {
                return Ok(Some(instant));
            }
            let unable = || {
                Error::new(
                    ErrorKind::Conversion,
                    "Unable to convert TIMESTAMPTZ to local TIMESTAMP",
                )
            };
            if !nanoseconds {
                return zone
                    .local(instant)
                    .filter(|v| is_finite(*v))
                    .map(Some)
                    .ok_or_else(unable);
            }
            let offset =
                i64::from(zone.offset_at(instant.div_euclid(NANOS_PER_MICRO))) * MICROS_PER_SEC * NANOS_PER_MICRO;
            instant
                .checked_add(offset)
                .filter(|v| is_finite(*v))
                .map(Some)
                .ok_or_else(unable)
        },
    )
}

/// `timezone(zone, TIMETZ)` (`ICUToTimeTZ::Operation`): the time moved to the offset the zone has now.
fn timezone_of_time_tz(args: &DataChunk, result: &mut Vector) -> Result<()> {
    use pintaildb_common::types::{Time, TimeTz};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    with_zones::<i64>(
        &args.columns()[0],
        &args.columns()[1],
        result,
        args.len(),
        |zone, bits| {
            let time_tz = TimeTz(bits as u64);
            let offset = zone.offset_at(now);
            if !(TimeTz::MIN_OFFSET..=TimeTz::MAX_OFFSET).contains(&offset) {
                return Err(Error::new(ErrorKind::OutOfRange, super::casts::offset_error(offset)));
            }
            let utc = time_tz.time().0 - i64::from(time_tz.offset()) * MICROS_PER_SEC;
            let local = (utc + i64::from(offset) * MICROS_PER_SEC).rem_euclid(MICROS_PER_DAY);
            Ok(Some(TimeTz::new(Time(local), offset).0 as i64))
        },
    )
}

/// The functions ICU adds, or adds overloads to.
pub fn icu_functions() -> Vec<crate::function::ScalarFunctionSet> {
    use crate::function::{ScalarFunction, ScalarFunctionSet};
    use pintaildb_common::types::LogicalType;
    let ty = LogicalType::new;
    let mut timezone = ScalarFunctionSet::new("timezone");
    for (argument, result, callback) in [
        (
            ty(LogicalTypeId::Timestamp),
            ty(LogicalTypeId::TimestampTz),
            timezone_from_naive as crate::function::ScalarCallback,
        ),
        (
            ty(LogicalTypeId::TimestampTz),
            ty(LogicalTypeId::Timestamp),
            timezone_to_naive,
        ),
        (
            ty(LogicalTypeId::TimeTz),
            ty(LogicalTypeId::TimeTz),
            timezone_of_time_tz,
        ),
        (
            ty(LogicalTypeId::TimestampNs),
            ty(LogicalTypeId::TimestampTzNs),
            timezone_from_naive,
        ),
        (
            ty(LogicalTypeId::TimestampTzNs),
            ty(LogicalTypeId::TimestampNs),
            timezone_to_naive,
        ),
    ] {
        timezone.functions.push(std::sync::Arc::new(ScalarFunction::new(
            "timezone",
            vec![LogicalType::VARCHAR, argument],
            result,
            callback,
        )));
    }
    let mut make = ScalarFunctionSet::new("make_timestamptz");
    let parts = vec![LogicalType::BIGINT; 5];
    let with = |extra: &[LogicalType]| {
        let mut arguments = parts.clone();
        arguments.push(LogicalType::DOUBLE);
        arguments.extend_from_slice(extra);
        arguments
    };
    let tz = ty(LogicalTypeId::TimestampTz);
    for (arguments, callback) in [
        (with(&[]), make_timestamptz as crate::function::ScalarCallback),
        (with(&[LogicalType::VARCHAR]), make_timestamptz),
        (vec![LogicalType::BIGINT], make_timestamptz_from_micros),
    ] {
        make.functions.push(std::sync::Arc::new(ScalarFunction::new(
            "make_timestamptz",
            arguments,
            tz.clone(),
            callback,
        )));
    }
    let mut age = ScalarFunctionSet::new("age");
    age.functions.push(std::sync::Arc::new(ScalarFunction::new(
        "age",
        vec![tz.clone()],
        LogicalType::INTERVAL,
        crate::function::dates::age_from_today,
    )));
    let mut minus = ScalarFunctionSet::new("-");
    minus.functions.push(std::sync::Arc::new(ScalarFunction::new(
        "-",
        vec![tz.clone(), tz.clone()],
        LogicalType::INTERVAL,
        subtract_instants,
    )));
    let mut sets = vec![timezone, make, age, minus];
    for (name, result, callback) in [
        (
            "get_current_time",
            ty(LogicalTypeId::TimeTz),
            crate::function::dates::current_time_tz as crate::function::ScalarCallback,
        ),
        (
            "current_localtimestamp",
            LogicalType::TIMESTAMP,
            crate::function::dates::current_local_timestamp,
        ),
        (
            "current_localtime",
            LogicalType::TIME,
            crate::function::dates::current_local_time,
        ),
    ] {
        let mut set = ScalarFunctionSet::new(name);
        set.functions
            .push(std::sync::Arc::new(ScalarFunction::new(name, vec![], result, callback)));
        sets.push(set);
    }
    sets.extend(super::collation::functions::collation_functions());
    sets
}

/// `ICUStrftime`: a TIMESTAMPTZ (or TIMESTAMPTZ_NS) formatted as its local time, with the zone's offset for `%z`
/// and its name for `%Z`. An infinity is spelled out.
pub fn strftime(zone: &Zone, input: &Vector, formats: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    let nanoseconds = input.logical_type().id() == LogicalTypeId::TimestampTzNs;
    let constant = input.vector_type() == VectorType::Constant && formats.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let values = input.to_unified(rows);
    let raw = values.data::<i64>();
    let texts = formats.to_unified(rows);
    let mut clock = Clock::new(zone);
    result.prepare_flat(rows.max(1));
    for row in 0..rows {
        let (value_index, format_index) = (values.sel.get(row), texts.sel.get(row));
        if !values.validity.is_valid(value_index) || !texts.validity.is_valid(format_index) {
            result.set_null(row, true);
            continue;
        }
        let value = raw[value_index];
        if !is_finite(value) {
            result.set_str(row, if value > 0 { b"infinity" } else { b"-infinity" });
            continue;
        }
        let (instant, nanos) = if nanoseconds {
            (value.div_euclid(NANOS_PER_MICRO), value.rem_euclid(NANOS_PER_MICRO))
        } else {
            (value, 0)
        };
        let (offset, local) = match clock.calendar() {
            // the fields of the calendar with its extended year, as a Gregorian date: strftime knows no eras
            Some(cal) => {
                let c = calendared::components(cal, instant)?;
                let date = pintaildb_common::types::Date::from_ymd(c.year, c.month, c.day).ok_or_else(|| {
                    Error::new(
                        ErrorKind::Conversion,
                        format!("Date out of range: {}-{}-{}", c.year, c.month, c.day),
                    )
                })?;
                let time = ((i64::from(c.hour) * 60 + i64::from(c.minute)) * 60 + i64::from(c.second)) * MICROS_PER_SEC
                    + i64::from(c.micros);
                (c.offset, i64::from(date.0) * MICROS_PER_DAY + time)
            }
            None => {
                let offset = zone.offset_at(instant);
                let local = instant
                    .checked_add(i64::from(offset) * MICROS_PER_SEC)
                    .ok_or_else(overflow)?;
                (offset, local)
            }
        };
        let format = String::from_utf8_lossy(texts.str_at(row));
        let text = crate::function::dates::strftime_in_zone(
            &format,
            local.div_euclid(MICROS_PER_DAY) as i32,
            local.rem_euclid(MICROS_PER_DAY),
            nanos,
            Some((offset, &zone.name)),
        )?;
        result.set_str(row, text.as_bytes());
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// `ICUMakeTimestampTZFunc::Operation`: the instant of local parts in a zone. As ICU's lenient calendar does, a
/// month, day or time past its end carries into the next.
fn make_instant(zone: &Zone, parts: [i64; 5], seconds: f64) -> Result<i64> {
    use pintaildb_common::types::Date;
    if let Some(cal) = Clock::named(zone, Clock::session_calendar()).calendar() {
        return calendared::make(cal, parts, seconds);
    }
    let f = calendared::make_fields(parts, seconds)?;
    let out_of_range = overflow;
    // the lenient calendar: months past the year carry into the next
    let months = i64::from(f.year) * 12 + i64::from(f.month);
    let year = i32::try_from(months.div_euclid(12)).map_err(|_| out_of_range())?;
    let first = Date::from_ymd(year, months.rem_euclid(12) as i32 + 1, 1).ok_or_else(out_of_range)?;
    let local = (i64::from(first.0) + i64::from(f.day) - 1)
        .checked_mul(MICROS_PER_DAY)
        .and_then(|m| m.checked_add(i64::from(f.hour) * 3_600 * MICROS_PER_SEC))
        .and_then(|m| m.checked_add(i64::from(f.minute) * 60 * MICROS_PER_SEC))
        .and_then(|m| m.checked_add(i64::from(f.second) * MICROS_PER_SEC))
        .and_then(|m| m.checked_add(i64::from(f.millis) * 1000 + f.micros))
        .ok_or_else(out_of_range)?;
    zone.instant(local).filter(|v| is_finite(*v)).ok_or_else(out_of_range)
}

/// `make_timestamptz(year, month, day, hour, minute, seconds[, zone])`.
fn make_timestamptz(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let columns = args.columns();
    let session = super::current();
    let constant = columns.iter().all(|c| c.vector_type() == VectorType::Constant);
    let rows = if constant { 1 } else { count };
    let parts: Vec<_> = columns[..5].iter().map(|c| c.to_unified(rows)).collect();
    let seconds = columns[5].to_unified(rows);
    let zones = columns.get(6).map(|c| c.to_unified(rows));
    result.prepare_flat(rows.max(1));
    let mut last: Option<(Vec<u8>, std::sync::Arc<Zone>)> = None;
    for row in 0..rows {
        let valid = parts.iter().all(|p| p.validity.is_valid(p.sel.get(row)))
            && seconds.validity.is_valid(seconds.sel.get(row))
            && zones.as_ref().is_none_or(|z| z.validity.is_valid(z.sel.get(row)));
        if !valid {
            result.set_null(row, true);
            continue;
        }
        let zone = match &zones {
            Some(names) => {
                let name = names.str_at(row);
                match &last {
                    Some((bytes, zone)) if bytes.as_slice() == name => zone.clone(),
                    _ => {
                        let zone = super::find_zone(&String::from_utf8_lossy(name))?;
                        last = Some((name.to_vec(), zone.clone()));
                        zone
                    }
                }
            }
            None => session
                .clone()
                .ok_or_else(|| Error::new(ErrorKind::Internal, "make_timestamptz without ICU"))?,
        };
        let value = |i: usize| parts[i].data::<i64>()[parts[i].sel.get(row)];
        let instant = make_instant(
            &zone,
            [value(0), value(1), value(2), value(3), value(4)],
            seconds.data::<f64>()[seconds.sel.get(row)],
        )?;
        result.data_mut::<i64>()[row] = instant;
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// `make_timestamptz(micros)`: the instant of microseconds since the epoch.
fn make_timestamptz_from_micros(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_fallible::<i64, i64>(&args.columns()[0], result, args.len(), |micros| {
        if is_finite(micros) {
            Ok(Some(micros))
        } else {
            Err(Error::new(
                ErrorKind::Conversion,
                format!("Timestamp microseconds out of range: {micros}"),
            ))
        }
    })
}

/// The arguments with each TIMESTAMPTZ column as a TIMESTAMP (and TIMESTAMPTZ_NS as TIMESTAMP_NS): its local time
/// in the session's zone when `local`, else the instant itself. A core function on TIMESTAMP then does what ICU's
/// calendar does with the local fields, or with the elapsed time.
/// `TruncCast` of TIMESTAMPTZ_NS to TIMESTAMPTZ: the nanoseconds truncated towards -infinity.
pub fn truncated_micros(column: &Vector, count: usize) -> Vector {
    let mut micros = Vector::new(
        pintaildb_common::types::LogicalType::new(LogicalTypeId::TimestampTz),
        count.max(1),
    );
    executor::unary::<i64, i64>(column, &mut micros, count, |instant| {
        if is_finite(instant) {
            instant.div_euclid(NANOS_PER_MICRO)
        } else {
            instant
        }
    });
    micros
}

pub fn as_naive(args: &DataChunk, local: bool) -> Result<DataChunk> {
    use crate::function::cast::{CastMode, cast_vector};
    use pintaildb_common::types::LogicalType;
    let count = args.len();
    let mut columns = Vec::with_capacity(args.column_count());
    for column in args.columns() {
        // `SetTimeNS`: an instant in nanoseconds is in the calendar to the millisecond, so its microseconds do
        let micros;
        let column = match column.logical_type().id() {
            LogicalTypeId::TimestampTz => column,
            LogicalTypeId::TimestampTzNs => {
                micros = truncated_micros(column, count);
                &micros
            }
            _ => {
                columns.push(column.clone());
                continue;
            }
        };
        let mut converted = Vector::new(LogicalType::TIMESTAMP, count.max(1));
        if local && let Some(zone) = super::current() {
            super::casts::local_cast(&zone, column, &mut converted, count, CastMode::Strict)
                .expect("ICU casts TIMESTAMPTZ to TIMESTAMP")?;
        } else if local {
            cast_vector(column, &mut converted, count, CastMode::Strict)?;
        } else {
            super::with_zone(None, || cast_vector(column, &mut converted, count, CastMode::Strict))?;
        }
        columns.push(converted);
    }
    Ok(DataChunk::from_columns(columns, count))
}

/// Whether a difference in `part` is one of elapsed time, which ICU takes between the instants rather than between
/// the local fields.
pub fn is_elapsed(part: DatePart) -> bool {
    matches!(
        part,
        DatePart::Hour
            | DatePart::Minute
            | DatePart::Second
            | DatePart::Epoch
            | DatePart::Milliseconds
            | DatePart::Microseconds
    )
}

/// `ICUTimeBucket::DEFAULT_ORIGIN_MICROS_1`: 2000-01-03 (a Monday), the origin of widths in days and time.
const ORIGIN_DAYS: i64 = 10959 * MICROS_PER_DAY;
/// `ICUTimeBucket::DEFAULT_ORIGIN_MICROS_2`: 2000-01-01, the origin of widths in months.
const ORIGIN_MONTHS: i64 = 10957 * MICROS_PER_DAY;

/// `BucketWidthType`, from `ClassifyBucketWidthErrorThrow`.
enum Width {
    Micros(i64),
    Days(i32),
    Months(i32),
}

fn classify(width: Interval) -> Result<Width> {
    let not_implemented = |message: &str| Error::new(ErrorKind::NotImplemented, message);
    let positive = |ok: bool| {
        if ok {
            Ok(())
        } else {
            Err(not_implemented("Period must be greater than 0"))
        }
    };
    // `ClassifyBucketWidth` takes a zero width for one of days, which `WidthConvertibleToDaysCommon` refuses
    if width.months == 0 && width.days == 0 && width.micros == 0 {
        return Err(Error::new(ErrorKind::OutOfRange, "Can't bucket using zero days"));
    }
    if width.months == 0 && width.days == 0 {
        positive(width.micros > 0)?;
        Ok(Width::Micros(width.micros))
    } else if width.months == 0 && width.micros == 0 {
        positive(width.days > 0)?;
        Ok(Width::Days(width.days))
    } else if width.days == 0 && width.micros == 0 {
        positive(width.months > 0)?;
        Ok(Width::Months(width.months))
    } else if width.months == 0 {
        Err(not_implemented("Day intervals cannot have time component"))
    } else {
        Err(not_implemented("Month intervals cannot have day or time component"))
    }
}

fn days(n: i32) -> Interval {
    Interval {
        months: 0,
        days: n,
        micros: 0,
    }
}

fn months(n: i32) -> Interval {
    Interval {
        months: n,
        days: 0,
        micros: 0,
    }
}

/// `Calendar::FieldDifference` in days: the whole local days from `start` to `end`, as adding them to `start` gives.
fn day_difference(zone: &Zone, start: i64, end: i64) -> Result<i64> {
    let local_start = zone.local(start).ok_or_else(overflow)?;
    let local_end = zone.local(end).ok_or_else(overflow)?;
    let mut n = (local_end - local_start) / MICROS_PER_DAY;
    let moved = |n: i64| -> Result<i64> { add(zone, start, days(i32::try_from(n).map_err(|_| overflow())?)) };
    if end >= start {
        while n > 0 && moved(n)? > end {
            n -= 1;
        }
        while moved(n + 1)? <= end {
            n += 1;
        }
    } else {
        while n < 0 && moved(n)? < end {
            n += 1;
        }
        while moved(n - 1)? >= end {
            n -= 1;
        }
    }
    Ok(n)
}

/// `FormerOccurrence`: a bucket whose local time occurs twice, and that is after `ts`, starts at its former occurrence.
fn former_occurrence(clock: &mut Clock, bucket: i64, ts: i64) -> Result<i64> {
    let (ts_offset, bucket_offset) = (clock.offset_at(ts)?, clock.offset_at(bucket)?);
    if ts_offset <= bucket_offset {
        return Ok(bucket);
    }
    let former = bucket - (ts_offset - bucket_offset) * MICROS_PER_SEC;
    if ts < former || clock.offset_at(former)? != ts_offset {
        Ok(bucket)
    } else {
        Ok(former)
    }
}

/// `ICUTimeBucket`: the start of the bucket of `width` that `ts` is in, counted from `origin`.
fn bucket(clock: &mut Clock, width: Width, ts: i64, origin: i64) -> Result<i64> {
    match width {
        Width::Micros(width) => {
            let delta = ts.checked_sub(origin).ok_or_else(overflow)?;
            let mut start = delta / width * width;
            if delta < 0 && delta % width != 0 {
                start = start.checked_sub(width).ok_or_else(overflow)?;
            }
            clock.add(
                origin,
                Interval {
                    months: 0,
                    days: 0,
                    micros: start,
                },
            )
        }
        Width::Days(width) => {
            let elapsed = clock.day_difference(origin, ts)?;
            let start = i32::try_from(elapsed / i64::from(width) * i64::from(width))
                .map_err(|_| Error::new(ErrorKind::OutOfRange, "Timestamp out of range"))?;
            let mut bucket = clock.add(origin, days(start))?;
            if ts < bucket {
                bucket = former_occurrence(clock, bucket, ts)?;
            }
            while ts < bucket {
                bucket = clock.add(bucket, days(-width))?;
            }
            Ok(bucket)
        }
        Width::Months(width) => {
            let truncated_ts = clock.truncate(DatePart::Month, ts)?;
            let truncated_origin = clock.truncate(DatePart::Month, origin)?;
            let elapsed = clock.month_difference(truncated_origin, truncated_ts)?;
            let width64 = i64::from(width);
            let mut start = elapsed / width64 * width64;
            if elapsed < 0 && elapsed % width64 != 0 {
                start -= width64;
            }
            let start =
                i32::try_from(start).map_err(|_| Error::new(ErrorKind::OutOfRange, "Timestamp out of range"))?;
            let mut bucket = clock.add(truncated_origin, months(start))?;
            if ts < bucket {
                bucket = former_occurrence(clock, bucket, ts)?;
            }
            while ts < bucket {
                bucket = clock.add(bucket, months(-width))?;
            }
            Ok(bucket)
        }
    }
}

/// `time_bucket(width, TIMESTAMPTZ[, offset | origin | zone])` in the session's zone.
pub fn time_bucket(args: &DataChunk, result: &mut Vector) -> Result<()> {
    use crate::function::cast::{CastMode, cast_vector};
    // buckets are those of UTC, unless the third argument names a zone (`cache.SetTimeZone(.., "UTC")`)
    let utc = super::find_zone("UTC")?;
    let calendar = Clock::session_calendar();
    let mut clock = Clock::named(&utc, calendar);
    let count = args.len();
    let columns = args.columns();
    let constant = columns.iter().all(|c| c.vector_type() == VectorType::Constant);
    let rows = if constant { 1 } else { count };
    let widths = columns[0].to_unified(rows);
    let values = columns[1].to_unified(rows);
    // an origin of another type is first the TIMESTAMPTZ it casts to
    let third = match columns.get(2) {
        Some(c) if matches!(c.logical_type().id(), LogicalTypeId::Timestamp | LogicalTypeId::Date) => {
            let mut origin = Vector::new(
                pintaildb_common::types::LogicalType::new(LogicalTypeId::TimestampTz),
                rows.max(1),
            );
            cast_vector(c, &mut origin, rows, CastMode::Strict)?;
            Some(origin)
        }
        Some(c) => Some(c.clone()),
        None => None,
    };
    let third_kind = third.as_ref().map(|c| c.logical_type().id());
    let extra = third.as_ref().map(|c| c.to_unified(rows));
    result.prepare_flat(rows.max(1));
    let mut last: Option<(Vec<u8>, std::sync::Arc<Zone>)> = None;
    for row in 0..rows {
        let valid = widths.validity.is_valid(widths.sel.get(row))
            && values.validity.is_valid(values.sel.get(row))
            && extra.as_ref().is_none_or(|e| e.validity.is_valid(e.sel.get(row)));
        if !valid {
            result.set_null(row, true);
            continue;
        }
        let width = widths.data::<Interval>()[widths.sel.get(row)];
        let ts = values.data::<i64>()[values.sel.get(row)];
        let value = match (third_kind, &extra) {
            (Some(LogicalTypeId::Interval), Some(e)) => {
                let width = classify(width)?;
                let offset = e.data::<Interval>()[e.sel.get(row)];
                if !is_finite(ts) {
                    Some(ts)
                } else {
                    let origin = if matches!(width, Width::Months(_)) {
                        ORIGIN_MONTHS
                    } else {
                        ORIGIN_DAYS
                    };
                    let negated = Interval {
                        months: -offset.months,
                        days: -offset.days,
                        micros: -offset.micros,
                    };
                    let shifted = clock.add(ts, negated)?;
                    let start = bucket(&mut clock, width, shifted, origin)?;
                    Some(clock.add(start, offset)?)
                }
            }
            (Some(LogicalTypeId::Varchar), Some(e)) => {
                let name = e.str_at(row);
                let named = match &last {
                    Some((bytes, named)) if bytes.as_slice() == name => named.clone(),
                    _ => {
                        let named = super::find_zone(&String::from_utf8_lossy(name))?;
                        last = Some((name.to_vec(), named.clone()));
                        named
                    }
                };
                let width = classify(width)?;
                let origin = if matches!(width, Width::Months(_)) {
                    ORIGIN_MONTHS
                } else {
                    ORIGIN_DAYS
                };
                if !is_finite(ts) {
                    Some(ts)
                } else {
                    let mut named_clock = Clock::named(&named, calendar);
                    let origin = match named_clock.calendar() {
                        Some(cal) => calendared::from_naive(cal, origin),
                        None => named.instant(origin),
                    }
                    .ok_or_else(overflow)?;
                    Some(bucket(&mut named_clock, width, ts, origin)?)
                }
            }
            (Some(_), Some(e)) => {
                let origin = e.data::<i64>()[e.sel.get(row)];
                if !is_finite(origin) {
                    None
                } else {
                    let width = classify(width)?;
                    if is_finite(ts) {
                        Some(bucket(&mut clock, width, ts, origin)?)
                    } else {
                        Some(ts)
                    }
                }
            }
            _ => {
                let width = classify(width)?;
                if !is_finite(ts) {
                    Some(ts)
                } else {
                    let origin = if matches!(width, Width::Months(_)) {
                        ORIGIN_MONTHS
                    } else {
                        ORIGIN_DAYS
                    };
                    Some(bucket(&mut clock, width, ts, origin)?)
                }
            }
        };
        match value {
            Some(value) => result.data_mut::<i64>()[row] = value,
            None => result.set_null(row, true),
        }
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// `date_sub('era', start, end)` and `date_diff('era', ...)` of TIMESTAMPTZ: how many eras lie between the local
/// times (`SubtractField(CAL_ERA)`), each era being BC (0) or AD (1).
pub fn era_difference(zone: &Zone, args: &DataChunk, result: &mut Vector) -> Result<()> {
    let nanoseconds = args.columns()[1].logical_type().id() == LogicalTypeId::TimestampTzNs;
    let mut clock = Clock::new(zone);
    let mut era = |instant: i64| -> Result<i64> {
        match clock.part(DatePart::Era, micros_of(instant, nanoseconds))? {
            Some(Part::Integer(era)) => Ok(era),
            _ => Ok(0),
        }
    };
    executor::binary_fallible::<i64, i64, i64>(
        &args.columns()[1],
        &args.columns()[2],
        result,
        args.len(),
        |start, end| {
            if !is_finite(start) || !is_finite(end) {
                return Ok(None);
            }
            Ok(Some(era(end)? - era(start)?))
        },
    )
}

/// A TIMESTAMPTZ or TIMESTAMPTZ_NS column as microseconds.
fn micros_column(column: &Vector, count: usize) -> Vector {
    if column.logical_type().id() == LogicalTypeId::TimestampTzNs {
        truncated_micros(column, count)
    } else {
        column.clone()
    }
}

/// `last_day`, `monthname` and `dayname` of a TIMESTAMPTZ in a calendar other than the Gregorian one
/// (`ICUDatePart::UnaryTimestampFunction`); `None` for the Gregorian calendar. An infinity has none.
pub fn calendar_unary(zone: &Zone, name: &str, args: &DataChunk, result: &mut Vector) -> Option<Result<()>> {
    let mut cal = calendared::calendar_of(zone)?;
    let count = args.len();
    let input = micros_column(&args.columns()[0], count);
    Some(match name {
        "last_day" => executor::unary_fallible::<i64, i32>(&input, result, count, |instant| {
            if !is_finite(instant) {
                return Ok(None);
            }
            calendared::last_day(&mut cal, instant).map(Some)
        }),
        _ => (|| {
            let values = input.to_unified(count);
            let data = values.data::<i64>();
            result.prepare_flat(count.max(1));
            for row in 0..count {
                let index = values.sel.get(row);
                if !values.validity.is_valid(index) || !is_finite(data[index]) {
                    result.set_null(row, true);
                    continue;
                }
                let text = if name == "monthname" {
                    let Some(Part::Integer(month)) = calendared::part_of(&mut cal, DatePart::Month, data[index])?
                    else {
                        unreachable!("a finite instant has a month")
                    };
                    // the thirteenth month of the lunisolar calendars
                    if month == 13 {
                        "Undecimber"
                    } else {
                        crate::function::dates::MONTH_NAMES[month as usize - 1]
                    }
                } else {
                    let Some(Part::Integer(dow)) = calendared::part_of(&mut cal, DatePart::Dow, data[index])? else {
                        unreachable!("a finite instant has a day of the week")
                    };
                    crate::function::dates::DAY_NAMES[dow as usize]
                };
                result.set_str(row, text.as_bytes());
            }
            if input.vector_type() == VectorType::Constant {
                result.set_constant();
            }
            Ok(())
        })(),
    })
}

/// `date_diff` (`truncate`) and `date_sub` of TIMESTAMPTZ in a calendar other than the Gregorian one
/// (`ICUDateDiff` and `ICUCalendarSub`); `None` for the Gregorian calendar. An infinity gives NULL.
pub fn calendar_difference(zone: &Zone, truncate: bool, args: &DataChunk, result: &mut Vector) -> Option<Result<()>> {
    let cal = calendared::calendar_of(zone)?;
    Some(difference_in(cal, truncate, args, result))
}

/// `date_sub` of TIMESTAMPTZ in the Gregorian calendar through its fields (`ICUCalendarSub`), for the parts where
/// `fieldDifference` is not the difference of the local times: a month that ends before the day of the start
/// counts forward but not backward.
pub fn gregorian_difference(zone: &Zone, args: &DataChunk, result: &mut Vector) -> Result<()> {
    let cal = super::calendar::create("gregorian", std::sync::Arc::new(zone.clone()))
        .ok_or_else(|| Error::new(ErrorKind::Internal, "no Gregorian calendar"))?;
    difference_in(cal, false, args, result)
}

fn difference_in(mut cal: calendared::Cal, truncate: bool, args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let columns = args.columns();
    let (parts, starts, ends) = (
        &columns[0],
        micros_column(&columns[1], count),
        micros_column(&columns[2], count),
    );
    let constant = [parts, &starts, &ends]
        .iter()
        .all(|c| c.vector_type() == VectorType::Constant);
    let rows = if constant { 1 } else { count };
    let (names, starts, ends) = (parts.to_unified(rows), starts.to_unified(rows), ends.to_unified(rows));
    {
        result.prepare_flat(rows.max(1));
        let mut last: Option<(Vec<u8>, DatePart)> = None;
        for row in 0..rows {
            let (n, s, e) = (names.sel.get(row), starts.sel.get(row), ends.sel.get(row));
            if !names.validity.is_valid(n) || !starts.validity.is_valid(s) || !ends.validity.is_valid(e) {
                result.set_null(row, true);
                continue;
            }
            let name = names.str_at(row);
            let part = match &last {
                Some((bytes, part)) if bytes.as_slice() == name => *part,
                _ => {
                    let part = parse_part(&String::from_utf8_lossy(name))?;
                    last = Some((name.to_vec(), part));
                    part
                }
            };
            let (start, end) = (starts.data::<i64>()[s], ends.data::<i64>()[e]);
            if !is_finite(start) || !is_finite(end) {
                result.set_null(row, true);
                continue;
            }
            result.data_mut::<i64>()[row] = if truncate {
                calendared::diff_part(&mut cal, part, start, end)?
            } else {
                calendared::subtract_part(&mut cal, part, start, end)?
            };
        }
        if constant {
            result.set_constant();
        }
        Ok(())
    }
}

/// `age` of TIMESTAMPTZ in a calendar other than the Gregorian one (`ICUCalendarAge`): of two instants, or of one
/// from midnight today; `None` for the Gregorian calendar.
pub fn calendar_age(zone: &Zone, args: &DataChunk, now: i64, result: &mut Vector) -> Option<Result<()>> {
    let mut cal = calendared::calendar_of(zone)?;
    let count = args.len();
    Some((|| {
        calendared::check_intervals(&cal)?;
        if args.column_count() == 1 {
            let today = calendared::midnight(&mut cal, now)?;
            let input = micros_column(&args.columns()[0], count);
            return executor::unary_fallible::<i64, Interval>(&input, result, count, |start| {
                if !is_finite(start) {
                    return Ok(None);
                }
                calendared::between(&mut cal, today, start, true).map(Some)
            });
        }
        let (ends, starts) = (
            micros_column(&args.columns()[0], count),
            micros_column(&args.columns()[1], count),
        );
        executor::binary_fallible::<i64, i64, Interval>(&ends, &starts, result, count, |end, start| {
            calendared::between(&mut cal, end, start, true).map(Some)
        })
    })())
}
