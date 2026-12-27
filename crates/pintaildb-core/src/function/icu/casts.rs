// Ported from cpp-baseline/extension/icu/icu-timezone.cpp (ICUFromNaiveTimestamp, ICUToNaiveTimestamp, ICUToTimeTZ),
// icu-makedate.cpp (ICUMakeDate::CastToDate) and icu-strptime.cpp (ICUStrptime::BindCastFromVarchar)
// @ rust-port-baseline

//! The casts ICU replaces: those between TIMESTAMPTZ and the types without a zone (TIMESTAMP, DATE, TIME, and the
//! text of a VARCHAR), which go through the local time of the session's zone instead of UTC. TIMESTAMPTZ to VARCHAR
//! is the formatting of the value, which [`pintaildb_common::types::timestamp_to_string`] does in the zone.

use super::Zone;
use super::calendared::{self, Cal};
use crate::function::cast::{CastMode, cast_vector, conversion_error};
use pintaildb_common::Result;
use pintaildb_common::executor;
use pintaildb_common::types::{
    LogicalType, LogicalTypeId, MICROS_PER_DAY, MICROS_PER_SEC, NANOS_PER_MICRO, Time, TimeTz, Timestamp,
    TimestampCastError, ZonedTimestamp, time_error, timestamp_error, try_convert_timestamp_tz,
};
use pintaildb_common::vector::Vector;

/// The cast of ICU from `source` to `result`'s type, or `None` if ICU leaves the cast to the core.
pub fn icu_cast(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Option<Result<()>> {
    if zone.disable_timestamptz_casts
        && let Some(error) = disabled_cast(source.logical_type(), result.logical_type())
    {
        return Some(Err(error));
    }
    local_cast(zone, source, result, count, mode)
}

/// `BindCastFromNaive`, `BindCastToNaive` and `BindCastToDateData` with `disable_timestamptz_casts` set: a cast
/// between TIMESTAMPTZ and a type without a time zone, which has to name one with AT TIME ZONE.
fn disabled_cast(from: &LogicalType, to: &LogicalType) -> Option<pintaildb_common::Error> {
    use LogicalTypeId as L;
    let naive = |ty: &LogicalType| {
        matches!(
            ty.id(),
            L::Timestamp | L::TimestampMs | L::TimestampNs | L::TimestampSec
        )
    };
    let zoned = |ty: &LogicalType| matches!(ty.id(), L::TimestampTz | L::TimestampTzNs);
    let message = if (naive(from) || from.id() == L::Date) && zoned(to) {
        format!(
            "Casting from {from} to TIMESTAMP WITH TIME ZONE without an explicit time zone has been disabled  - use \"AT TIME ZONE ...\""
        )
    } else if zoned(from) && (naive(to) || to.id() == L::Date) {
        format!(
            "Casting from TIMESTAMP WITH TIME ZONE to {to} without an explicit time zone has been disabled  - use \"AT TIME ZONE ...\""
        )
    } else {
        return None;
    };
    Some(pintaildb_common::Error::new(
        pintaildb_common::ErrorKind::Binder,
        message,
    ))
}

/// [`icu_cast`] whatever `disable_timestamptz_casts` says: what ICU's functions do to see the local time.
pub fn local_cast(
    zone: &Zone,
    source: &Vector,
    result: &mut Vector,
    count: usize,
    mode: CastMode,
) -> Option<Result<()>> {
    use LogicalTypeId as L;
    let (from, to) = (source.logical_type().id(), result.logical_type().id());
    Some(match (from, to) {
        (L::Timestamp | L::TimestampMs | L::TimestampNs | L::TimestampSec | L::Date, L::TimestampTz) => {
            from_naive(zone, source, result, count, mode)
        }
        (L::TimestampNs, L::TimestampTzNs) => from_naive_ns(zone, source, result, count, mode),
        (L::TimestampTz, L::Timestamp | L::TimestampMs | L::TimestampNs | L::TimestampSec) => {
            to_naive(zone, source, result, count, mode)
        }
        (L::TimestampTzNs, L::Timestamp) => ns_to_naive_micros(zone, source, result, count, mode),
        (L::TimestampTzNs, L::TimestampNs) => ns_to_naive_ns(zone, source, result, count, mode),
        (L::TimestampTz, L::Date) => to_date(zone, source, result, count, mode),
        (L::TimestampTzNs, L::Date) => ns_to_date(zone, source, result, count, mode),
        (L::TimestampTz, L::TimeTz) => to_time_tz(zone, source, result, count, mode),
        (L::Time, L::TimeTz) => time_to_time_tz(zone, source, result, count, mode),
        (L::Varchar, L::TimestampTz | L::TimestampTzNs) => varchar_to_timestamp_tz(zone, source, result, count, mode),
        (L::Varchar, L::TimeTz) => varchar_to_time_tz(zone, source, result, count, mode),
        _ => return None,
    })
}

/// A failed row: NULL for TRY_CAST, else the error.
fn fail<T>(mode: CastMode, message: impl Into<String>) -> Result<Option<T>> {
    match mode {
        CastMode::Try => Ok(None),
        _ => Err(conversion_error(message.into())),
    }
}

/// What a calendar makes of a row: an instant it has no fields for is NULL in a TRY_CAST.
fn or_null<T>(mode: CastMode, value: Result<T>) -> Result<Option<T>> {
    match value {
        Err(_) if mode == CastMode::Try => Ok(None),
        value => value.map(Some),
    }
}

fn is_finite(value: i64) -> bool {
    value != i64::MAX && value != -i64::MAX
}

/// `source` cast to `ty` by the core.
fn core_cast(source: &Vector, ty: LogicalType, count: usize, mode: CastMode) -> Result<Vector> {
    let mut naive = Vector::new(ty, count.max(1));
    cast_vector(source, &mut naive, count, mode)?;
    Ok(naive)
}

/// `ICUFromNaiveTimestamp::TryOperation`: the instant of a local time.
fn instant_of(zone: &Zone, cal: &mut Option<Cal>, local: i64) -> Option<i64> {
    if !is_finite(local) {
        return Some(local);
    }
    match cal {
        Some(cal) => calendared::from_naive(cal, local),
        None => zone.instant(local).filter(|v| is_finite(*v)),
    }
}

/// `ICUFromNaiveTimestamp::CastFromNaive`: TIMESTAMP (of any precision) or DATE to TIMESTAMPTZ.
fn from_naive(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let naive = if source.logical_type().id() == LogicalTypeId::Timestamp {
        source.clone()
    } else {
        core_cast(source, LogicalType::TIMESTAMP, count, mode)?
    };
    let mut cal = calendared::calendar_of(zone);
    executor::unary_fallible::<i64, i64>(&naive, result, count, |local| match instant_of(zone, &mut cal, local) {
        Some(instant) => Ok(Some(instant)),
        None => fail(mode, "ICU date overflows timestamp range"),
    })
}

/// TIMESTAMP_NS to TIMESTAMPTZ_NS: the microseconds move by the offset, the nanoseconds stay.
fn from_naive_ns(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let mut cal = calendared::calendar_of(zone);
    executor::unary_fallible::<i64, i64>(source, result, count, |naive| {
        if !is_finite(naive) {
            return Ok(Some(naive));
        }
        let (micros, nanos) = (naive / NANOS_PER_MICRO, naive % NANOS_PER_MICRO);
        let Some(instant) = instant_of(zone, &mut cal, micros) else {
            return fail(mode, "ICU date overflows timestamp range");
        };
        match instant.checked_mul(NANOS_PER_MICRO).and_then(|v| v.checked_add(nanos)) {
            Some(v) if is_finite(v) => Ok(Some(v)),
            _ => fail(mode, "ICU date overflows timestamp_ns range"),
        }
    })
}

/// `ICUToNaiveTimestamp::TryOperation`: the local time of an instant.
fn local_of(zone: &Zone, cal: &mut Option<Cal>, instant: i64, mode: CastMode) -> Result<Option<i64>> {
    if !is_finite(instant) {
        return Ok(Some(instant));
    }
    match cal {
        Some(cal) => Ok(or_null(mode, calendared::to_naive(cal, instant))?.and_then(|local| local.ok())),
        None => Ok(zone.local(instant).filter(|v| is_finite(*v))),
    }
}

/// `ICUToNaiveTimestamp::CastToNaive`: TIMESTAMPTZ to TIMESTAMP, then to the precision of the target.
fn to_naive(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let target = result.logical_type().clone();
    let mut naive = if target.id() == LogicalTypeId::Timestamp {
        std::mem::replace(result, Vector::new(LogicalType::TIMESTAMP, 1))
    } else {
        Vector::new(LogicalType::TIMESTAMP, count.max(1))
    };
    let mut cal = calendared::calendar_of(zone);
    executor::unary_fallible::<i64, i64>(source, &mut naive, count, |instant| {
        match local_of(zone, &mut cal, instant, mode)? {
            Some(local) => Ok(Some(local)),
            None => fail(mode, "Unable to convert TIMESTAMPTZ to local TIMESTAMP"),
        }
    })?;
    if target.id() == LogicalTypeId::Timestamp {
        *result = naive;
        Ok(())
    } else {
        cast_vector(&naive, result, count, mode)
    }
}

/// `ICUToNaiveTimestamp::RoundToMicros`: the nanoseconds rounded into the microseconds, half away from zero.
fn round_to_micros(value: i64, nanos: i64) -> i64 {
    if value == 0 {
        if nanos >= 500 {
            1
        } else if nanos <= -500 {
            -1
        } else {
            0
        }
    } else if value > 0 {
        value
            + if nanos >= 0 {
                i64::from(nanos >= 500)
            } else {
                -i64::from(nanos < -500)
            }
    } else {
        value
            + if nanos <= 0 {
                -i64::from(nanos <= -500)
            } else {
                i64::from(nanos > 500)
            }
    }
}

/// TIMESTAMPTZ_NS to TIMESTAMP: shifted in microseconds, as the local time can lie outside the range of
/// TIMESTAMP_NS.
fn ns_to_naive_micros(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let mut cal = calendared::calendar_of(zone);
    executor::unary_fallible::<i64, i64>(source, result, count, |instant| {
        if !is_finite(instant) {
            return Ok(Some(instant));
        }
        let (micros, nanos) = (instant / NANOS_PER_MICRO, instant % NANOS_PER_MICRO);
        match local_of(zone, &mut cal, micros, mode)? {
            Some(local) => Ok(Some(round_to_micros(local, nanos))),
            None => fail(mode, "Unable to convert TIMESTAMPTZ to local TIMESTAMP"),
        }
    })
}

/// TIMESTAMPTZ_NS to TIMESTAMP_NS.
fn ns_to_naive_ns(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let mut cal = calendared::calendar_of(zone);
    executor::unary_fallible::<i64, i64>(source, result, count, |instant| {
        if !is_finite(instant) {
            return Ok(Some(instant));
        }
        let micros = instant.div_euclid(NANOS_PER_MICRO);
        if cal.is_some() {
            let local = local_of(zone, &mut cal, micros, mode)?;
            return match local.and_then(|l| {
                l.checked_mul(NANOS_PER_MICRO)?
                    .checked_add(instant.rem_euclid(NANOS_PER_MICRO))
            }) {
                Some(local) if is_finite(local) => Ok(Some(local)),
                _ => fail(mode, "Unable to convert TIMESTAMPTZ to local TIMESTAMP"),
            };
        }
        let offset = i64::from(zone.offset_at(micros)) * MICROS_PER_SEC * NANOS_PER_MICRO;
        match instant.checked_add(offset) {
            Some(local) if is_finite(local) => Ok(Some(local)),
            _ => fail(mode, "Unable to convert TIMESTAMPTZ to local TIMESTAMP"),
        }
    })
}

/// The DATE of an instant in microseconds; infinities stay infinite.
fn date_of(zone: &Zone, instant: i64) -> i32 {
    if !is_finite(instant) {
        return Timestamp(instant).date().0;
    }
    let local = zone.local(instant).unwrap_or(instant);
    Timestamp(local).date().0
}

/// `ICUMakeDate::CastToDate`: the local date of a TIMESTAMPTZ.
fn to_date(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    if let Some(mut cal) = calendared::calendar_of(zone) {
        return executor::unary_fallible::<i64, i32>(source, result, count, |instant| {
            or_null(mode, calendared::to_date(&mut cal, instant))
        });
    }
    executor::unary::<i64, i32>(source, result, count, |instant| date_of(zone, instant));
    Ok(())
}

/// `ICUMakeDate::CastNsToDate`: the date of the microsecond instant, floored so no instant moves past midnight.
fn ns_to_date(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    if let Some(mut cal) = calendared::calendar_of(zone) {
        return executor::unary_fallible::<i64, i32>(source, result, count, |instant| {
            let micros = if is_finite(instant) {
                instant.div_euclid(NANOS_PER_MICRO)
            } else {
                instant
            };
            or_null(mode, calendared::to_date(&mut cal, micros))
        });
    }
    executor::unary::<i64, i32>(source, result, count, |instant| {
        if !is_finite(instant) {
            return Timestamp(instant).date().0;
        }
        date_of(zone, instant.div_euclid(NANOS_PER_MICRO))
    });
    Ok(())
}

/// `ICUDateFunc::TimeTZOffsetError`.
pub(crate) fn offset_error(offset: i32) -> String {
    let sign = if offset < 0 { "-" } else { "" };
    let secs = offset.abs();
    format!(
        "Time zone offset {sign}{:02}:{:02}:{:02} is out of range, expected a value between -15:59:59 and +15:59:59",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// The offset of a TIMETZ in the zone at `instant`, if a TIMETZ can hold it (`TryGetTimeTZOffset`).
fn time_tz_offset(zone: &Zone, instant: i64) -> std::result::Result<i32, String> {
    let offset = zone.offset_at(instant);
    if (TimeTz::MIN_OFFSET..=TimeTz::MAX_OFFSET).contains(&offset) {
        Ok(offset)
    } else {
        Err(offset_error(offset))
    }
}

/// `ICUToTimeTZ::ToTimeTZ`: the local time of a TIMESTAMPTZ, with the offset of the zone.
fn to_time_tz(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    executor::unary_fallible::<i64, i64>(source, result, count, |instant| {
        if !is_finite(instant) {
            return fail(mode, "Can't get TIME of infinite TIMESTAMP");
        }
        let Some(local) = zone.local(instant) else {
            return Ok(None);
        };
        let offset = match time_tz_offset(zone, instant) {
            Ok(offset) => offset,
            Err(message) => return fail(mode, message),
        };
        let time = Time(local.rem_euclid(MICROS_PER_DAY));
        Ok(Some(TimeTz::new(time, offset).0 as i64))
    })
}

/// The instant the calendar of a cast has: now.
fn now_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// `ICUToTimeTZ::CastFromTime`: a TIME with the offset the zone has now.
fn time_to_time_tz(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let offset = match time_tz_offset(zone, now_micros()) {
        Ok(offset) => offset,
        Err(message) => {
            return executor::unary_fallible::<i64, i64>(source, result, count, |_| fail(mode, message.clone()));
        }
    };
    executor::unary::<i64, i64>(source, result, count, |time| TimeTz::new(Time(time), offset).0 as i64);
    Ok(())
}

/// The rows of a VARCHAR, each turned into a value or NULL by `convert`.
fn from_strings(
    source: &Vector,
    result: &mut Vector,
    count: usize,
    mut convert: impl FnMut(&[u8], &str) -> Result<Option<i64>>,
) -> Result<()> {
    let u = source.to_unified(count);
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    {
        let out = result.data_mut::<i64>();
        for (i, slot) in out.iter_mut().enumerate().take(count) {
            if !u.validity.is_valid(u.sel.get(i)) {
                nulls.push(i);
                continue;
            }
            let bytes = u.str_at(i);
            match convert(bytes, &String::from_utf8_lossy(bytes))? {
                Some(v) => *slot = v,
                None => nulls.push(i),
            }
        }
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
    Ok(())
}

/// `ICUStrptime::VarcharToTimestampTZ`: a text without an offset is a local time, of the zone it names or else of
/// the session's.
fn varchar_to_timestamp_tz(
    zone: &Zone,
    source: &Vector,
    result: &mut Vector,
    count: usize,
    mode: CastMode,
) -> Result<()> {
    let nanoseconds = result.logical_type().id() == LogicalTypeId::TimestampTzNs;
    let mut cal = calendared::calendar_of(zone);
    from_strings(source, result, count, |input, text| {
        let mut nanos = 0;
        let parsed = match try_convert_timestamp_tz(input, nanoseconds.then_some(&mut nanos)) {
            Ok(parsed) => parsed,
            Err(error) => {
                let error = if error == TimestampCastError::Range {
                    error
                } else {
                    TimestampCastError::IncorrectFormat
                };
                return match mode {
                    CastMode::Try => Ok(None),
                    _ => Err(timestamp_error(text, error)),
                };
            }
        };
        let ZonedTimestamp {
            timestamp,
            has_offset,
            zone: named,
        } = parsed;
        let micros = if has_offset {
            timestamp.0
        } else {
            let named = match named {
                Some(name) => match super::find_zone(&String::from_utf8_lossy(name)) {
                    Ok(named) => Some(named),
                    Err(error) => {
                        return match mode {
                            CastMode::Try => Ok(None),
                            _ => Err(error),
                        };
                    }
                },
                None => None,
            };
            let instant = match &named {
                Some(named) => {
                    let mut named_cal = calendared::calendar_in(named, zone.calendar);
                    instant_of(named, &mut named_cal, timestamp.0)
                }
                None => instant_of(zone, &mut cal, timestamp.0),
            };
            match instant {
                Some(instant) => instant,
                None => return fail(mode, "ICU date overflows timestamp range"),
            }
        };
        if !nanoseconds || !is_finite(micros) {
            return Ok(Some(micros));
        }
        // `TryFromTimestampNanos`, in a hugeint: the smallest instant is below the microseconds times 1000
        match i64::try_from(i128::from(micros) * i128::from(NANOS_PER_MICRO) + i128::from(nanos)).ok() {
            Some(v) if is_finite(v) => Ok(Some(v)),
            _ => match mode {
                CastMode::Try => Ok(None),
                _ => Err(timestamp_error(text, TimestampCastError::Range)),
            },
        }
    })
}

/// `ICUStrptime::VarcharToTimeTZ`: a time without an offset has the offset the zone has now.
fn varchar_to_time_tz(zone: &Zone, source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let now = now_micros();
    from_strings(source, result, count, |input, text| {
        let Some((time, has_offset)) = TimeTz::try_convert_tz(input, false) else {
            return match mode {
                CastMode::Try => Ok(None),
                _ => Err(time_error(text)),
            };
        };
        if has_offset {
            return Ok(Some(time.0 as i64));
        }
        match time_tz_offset(zone, now) {
            Ok(offset) => Ok(Some(TimeTz::new(time.time(), offset).0 as i64)),
            Err(message) => fail(mode, message),
        }
    })
}
