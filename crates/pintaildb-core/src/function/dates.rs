// Ported from cpp-baseline/extension/core_functions/scalar/date/*.cpp,
// cpp-baseline/src/function/scalar/date/strftime.cpp, cpp-baseline/src/function/scalar/strftime_format.cpp and
// the date operators of cpp-baseline/src/function/scalar/operator/*.cpp @ rust-port-baseline
//
//! Date and time functions. They run row by row; the vectorized loops come with Phase 13. Time
//! zones wait for the ICU port: a TIMESTAMPTZ reads as UTC here.

use super::binder::bind_scalar_function;
use super::bit_functions::strict_rows;
use super::nested::bound_function;
use super::strftime::{Stamp, format_one, format_rows};
use super::strptime::{ParseError, Spec, StrpFormat, format_error};
use super::{BuiltinFunctions, ScalarCallback, ScalarFunction, ScalarFunctionSet};
use crate::execution::expression_executor::evaluate_scalar;
use crate::planner::expression::{BoundExpr, BoundExprKind};
use pintaildb_common::types::{
    Date, DatePart, Interval, LogicalType, LogicalTypeId, MICROS_PER_DAY, MICROS_PER_HOUR, MICROS_PER_MINUTE,
    MICROS_PER_SEC, NativeType, Time, TimeTz, Timestamp,
};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result, executor};

fn out_of_range(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::OutOfRange, message)
}

fn conversion(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Conversion, message)
}

/// A date or time in one of its forms. `None` from [`moment`] means infinity.
#[derive(Debug, Clone, Copy)]
enum Moment {
    Date(i32),
    Timestamp(i64),
    Time(i64),
    Interval(Interval),
}

/// The microseconds of a timestamp of type `id`, stored as `raw` in the unit of that type; `None` for an infinity, which
/// every one of these types stores as the same two numbers.
#[inline(always)]
fn finite_micros(id: LogicalTypeId, raw: i64) -> Option<i64> {
    Timestamp(raw).is_finite().then(|| match id {
        LogicalTypeId::TimestampSec => raw.saturating_mul(MICROS_PER_SEC),
        LogicalTypeId::TimestampMs => raw.saturating_mul(1000),
        LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs => raw.div_euclid(1000),
        _ => raw,
    })
}

fn moment(value: &Value) -> Option<Moment> {
    let int = value.as_i128();
    Some(match value.logical_type().id() {
        LogicalTypeId::Date => {
            let days = int? as i32;
            if !Date(days).is_finite() {
                return None;
            }
            Moment::Date(days)
        }
        LogicalTypeId::Time => Moment::Time(int? as i64),
        LogicalTypeId::TimeNs => Moment::Time(int? as i64 / 1000),
        LogicalTypeId::TimeTz => Moment::Time(TimeTz(int? as u64).time().0),
        LogicalTypeId::Interval => {
            let ValueData::Interval(interval) = value.data() else {
                unreachable!("an INTERVAL");
            };
            Moment::Interval(*interval)
        }
        id => Moment::Timestamp(finite_micros(id, int? as i64)?),
    })
}

/// The date and the time of day.
fn split(moment: Moment) -> Option<(i32, i64)> {
    match moment {
        Moment::Date(days) => Some((days, 0)),
        Moment::Timestamp(micros) => Some((
            micros.div_euclid(MICROS_PER_DAY) as i32,
            micros.rem_euclid(MICROS_PER_DAY),
        )),
        _ => None,
    }
}

pub(super) fn weekday_from_sunday(days: i32) -> i32 {
    (i64::from(days) + 4).rem_euclid(7) as i32
}

pub(super) fn weekday_from_monday(days: i32) -> i32 {
    (i64::from(days) + 3).rem_euclid(7) as i32
}

/// The days of January 1st, which can lie before the first date there is: dates repeat every
/// 400 years. The number wraps around then, and so must the difference of a date in the year to it.
pub(super) fn first_of_year(year: i32) -> i32 {
    match Date::from_ymd(year, 1, 1) {
        Some(date) => date.0,
        None if year < 0 => Date::from_ymd(year + 400, 1, 1)
            .expect("in range")
            .0
            .wrapping_sub(146_097),
        None => Date::from_ymd(year - 400, 1, 1)
            .expect("in range")
            .0
            .wrapping_add(146_097),
    }
}

/// The ISO year and week.
pub(super) fn iso_week(days: i32) -> (i32, i32) {
    let thursday = days.wrapping_sub(weekday_from_monday(days)).wrapping_add(3);
    let (year, _, _) = Date(thursday).to_ymd();
    (year, thursday.wrapping_sub(first_of_year(year)) / 7 + 1)
}

#[derive(Clone, Copy)]
pub(crate) enum Part {
    Integer(i64),
    Double(f64),
}

/// `DatePart::*Operator` for dates and timestamps.
pub(super) fn date_part_of(part: DatePart, days: i32, time: i64) -> Result<Part> {
    let (year, month, day) = Date(days).to_ymd();
    let (year, month, day) = (i64::from(year), i64::from(month), i64::from(day));
    let seconds = (time / MICROS_PER_SEC) % 60;
    let fraction = time % MICROS_PER_SEC;
    let bc_aware = |size: i64| {
        if year > 0 {
            (year - 1) / size + 1
        } else {
            year / size - 1
        }
    };
    Ok(Part::Integer(match part {
        DatePart::Year => year,
        DatePart::Month => month,
        DatePart::Day => day,
        // `DecadeOperator`: the year divided by 10, truncated
        DatePart::Decade => year / 10,
        DatePart::Century => bc_aware(100),
        DatePart::Millennium => bc_aware(1000),
        DatePart::Quarter => (month - 1) / 3 + 1,
        DatePart::Dow => i64::from(weekday_from_sunday(days)),
        DatePart::IsoDow => i64::from(weekday_from_monday(days)) + 1,
        DatePart::Doy => i64::from(days.wrapping_sub(first_of_year(year as i32))) + 1,
        DatePart::Week => i64::from(iso_week(days).1),
        DatePart::IsoYear => i64::from(iso_week(days).0),
        DatePart::YearWeek => {
            let (year, week) = iso_week(days);
            i64::from(year) * 100 + i64::from(if year > 0 { week } else { -week })
        }
        DatePart::Era => i64::from(year > 0),
        DatePart::Hour => time / MICROS_PER_HOUR,
        DatePart::Minute => (time / MICROS_PER_MINUTE) % 60,
        DatePart::Second => seconds,
        DatePart::Milliseconds => seconds * 1000 + fraction / 1000,
        DatePart::Microseconds => seconds * MICROS_PER_SEC + fraction,
        DatePart::Timezone | DatePart::TimezoneHour | DatePart::TimezoneMinute => 0,
        DatePart::Epoch => {
            let micros = i64::from(days)
                .checked_mul(MICROS_PER_DAY)
                .and_then(|m| m.checked_add(time));
            return Ok(Part::Double(match micros {
                Some(micros) => micros as f64 / MICROS_PER_SEC as f64,
                // `Date::Epoch`: a DATE can be further away than microseconds reach
                None => f64::from(days) * (MICROS_PER_DAY / MICROS_PER_SEC) as f64,
            }));
        }
        DatePart::JulianDay => {
            let julian = f64::from(days) + 2_440_588.0 + time as f64 / MICROS_PER_DAY as f64;
            return Ok(Part::Double(julian));
        }
    }))
}

fn time_part_of(part: DatePart, time: i64) -> Result<Part> {
    let seconds = (time / MICROS_PER_SEC) % 60;
    let fraction = time % MICROS_PER_SEC;
    Ok(Part::Integer(match part {
        DatePart::Hour => time / MICROS_PER_HOUR,
        DatePart::Minute => (time / MICROS_PER_MINUTE) % 60,
        DatePart::Second => seconds,
        DatePart::Milliseconds => seconds * 1000 + fraction / 1000,
        DatePart::Microseconds => seconds * MICROS_PER_SEC + fraction,
        DatePart::Epoch => return Ok(Part::Double(time as f64 / MICROS_PER_SEC as f64)),
        DatePart::Timezone | DatePart::TimezoneHour | DatePart::TimezoneMinute => 0,
        other => return Err(unsupported_part("time", other)),
    }))
}

/// `GetDatePartSpecifier`'s check of a constant specifier against the type it is taken of.
fn check_part_for_type(name: &str, part: DatePart, ty: &LogicalType) -> Result<()> {
    use DatePart as P;
    let type_name = match ty.id() {
        LogicalTypeId::Time => "time",
        LogicalTypeId::TimeNs => "time_ns",
        LogicalTypeId::TimeTz => "time_tz",
        LogicalTypeId::Interval => "interval",
        _ => return Ok(()),
    };
    let time = matches!(
        part,
        P::Microseconds | P::Milliseconds | P::Second | P::Minute | P::Hour | P::Epoch
    );
    let allowed = if type_name == "interval" {
        time || matches!(
            part,
            P::Year | P::Month | P::Day | P::Decade | P::Century | P::Quarter | P::Millennium
        )
    } else {
        time || matches!(part, P::Timezone | P::TimezoneHour | P::TimezoneMinute)
    };
    if allowed {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::NotImplemented,
        format!("\"{type_name}\" units \"{name}\" not recognized"),
    ))
}

fn unsupported_part(kind: &str, part: DatePart) -> Error {
    Error::new(
        ErrorKind::NotImplemented,
        format!("\"{kind}\" units \"{part:?}\" not recognized"),
    )
}

fn interval_part_of(part: DatePart, interval: Interval) -> Result<Part> {
    let months = i64::from(interval.months);
    let micros = interval.micros;
    let seconds = (micros / MICROS_PER_SEC) % 60;
    let fraction = micros % MICROS_PER_SEC;
    Ok(Part::Integer(match part {
        DatePart::Year => months / 12,
        DatePart::Month => months % 12,
        DatePart::Day => i64::from(interval.days),
        DatePart::Decade => months / 120,
        DatePart::Century => months / 1200,
        DatePart::Millennium => months / 12000,
        DatePart::Quarter => (months % 12) / 3 + 1,
        DatePart::Hour => micros / MICROS_PER_HOUR,
        DatePart::Minute => (micros / MICROS_PER_MINUTE) % 60,
        DatePart::Second => seconds,
        DatePart::Milliseconds => seconds * 1000 + fraction / 1000,
        DatePart::Microseconds => seconds * MICROS_PER_SEC + fraction,
        DatePart::Epoch => {
            // a year is 365.25 days here, as in `Interval::SECS_PER_YEAR`
            let days = (months % 12) * 30 + i64::from(interval.days);
            return Ok(Part::Double(
                (months / 12) as f64 * 31_557_600.0 + days as f64 * 86_400.0 + micros as f64 / MICROS_PER_SEC as f64,
            ));
        }
        other => return Err(unsupported_part("interval", other)),
    }))
}

fn part_of(part: DatePart, moment: Moment) -> Result<Part> {
    match moment {
        Moment::Time(time) => time_part_of(part, time),
        Moment::Interval(interval) => interval_part_of(part, interval),
        other => {
            let (days, time) = split(other).expect("a date or a timestamp");
            date_part_of(part, days, time)
        }
    }
}

pub(super) fn parse_part(name: &str) -> Result<DatePart> {
    DatePart::parse(name).ok_or_else(|| conversion(format!("extract specifier \"{name}\" not recognized")))
}

fn part_value(part: DatePart, value: &Value, ty: &LogicalType) -> Result<Value> {
    // a part that was not constant at bind time returns DOUBLE for every part
    let integer = |v: i64| {
        if ty.id() == LogicalTypeId::Double {
            Value::double(v as f64)
        } else {
            Value::bigint(v)
        }
    };
    let id = value.logical_type().id();
    if matches!(
        part,
        DatePart::Timezone | DatePart::TimezoneHour | DatePart::TimezoneMinute
    ) && !matches!(
        id,
        LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs | LogicalTypeId::TimeTz
    ) {
        // `TimezoneOperator`: a DATE or an INTERVAL has no time zone to ask about, anything else is at +00; an
        // infinity has no parts at all
        if !value.is_null() && id != LogicalTypeId::Interval && moment(value).is_none() {
            return Ok(Value::null(ty.clone()));
        }
        if matches!(id, LogicalTypeId::Date | LogicalTypeId::Interval) {
            let name = match part {
                DatePart::Timezone => "timezone",
                DatePart::TimezoneHour => "timezone_hour",
                _ => "timezone_minute",
            };
            let kind = if id == LogicalTypeId::Date { "date" } else { "interval" };
            return Err(Error::new(
                ErrorKind::NotImplemented,
                format!("\"{kind}\" units \"{name}\" not recognized"),
            ));
        }
        if moment(value).is_none() {
            return Ok(Value::null(ty.clone()));
        }
        return Ok(integer(0));
    }
    if id == LogicalTypeId::TimeTz
        && let Some(raw) = value.as_i128()
    {
        let offset = i64::from(TimeTz(raw as u64).offset());
        match part {
            DatePart::Timezone => return Ok(integer(offset)),
            DatePart::TimezoneHour => return Ok(integer(offset / 3600)),
            DatePart::TimezoneMinute => return Ok(integer((offset % 3600) / 60)),
            _ => {}
        }
    }
    let Some(moment) = moment(value) else {
        return Ok(Value::null(ty.clone()));
    };
    Ok(match (part_of(part, moment)?, ty.id()) {
        (Part::Integer(v), LogicalTypeId::Double) => Value::double(v as f64),
        (Part::Double(v), LogicalTypeId::Double) => Value::double(v),
        (Part::Integer(v), _) => Value::bigint(v),
        (Part::Double(v), _) => Value::bigint(v as i64),
    })
}

/// `StructDatePart::Bind`: `date_part(['year', 'month'], x)` is a STRUCT of the parts.
fn bind_struct_date_part(parts: &BoundExpr, value: &BoundExpr) -> Result<BoundExpr> {
    if !parts.is_foldable() {
        return Err(Error::new(
            ErrorKind::Binder,
            "date_part can only take constant lists of part names",
        ));
    }
    let list = evaluate_scalar(&parts.clone().cast_to(&LogicalType::list(LogicalType::VARCHAR), false))?;
    let ValueData::List(names) = list.data() else {
        return Err(Error::new(
            ErrorKind::Binder,
            "date_part can only take constant lists of part names",
        ));
    };
    if names.is_empty() {
        return Err(Error::new(
            ErrorKind::Binder,
            "date_part requires non-empty lists of part names",
        ));
    }
    let mut fields: Vec<(String, LogicalType)> = Vec::with_capacity(names.len());
    for name in names {
        if name.is_null() {
            return Err(Error::new(ErrorKind::Binder, "NULL struct entry name in date_part"));
        }
        let name = name.try_to_string()?;
        let part = parse_part(&name)?;
        if fields.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Duplicate struct entry name \"{name}\" in date_part"),
            ));
        }
        let ty = match part {
            DatePart::Epoch | DatePart::JulianDay => LogicalType::DOUBLE,
            _ => LogicalType::BIGINT,
        };
        fields.push((name, ty));
    }
    let id = value.return_type.id();
    let value = match id {
        LogicalTypeId::Date
        | LogicalTypeId::Timestamp
        | LogicalTypeId::TimestampNs
        | LogicalTypeId::Time
        | LogicalTypeId::TimeNs
        | LogicalTypeId::TimeTz
        | LogicalTypeId::Interval
        | LogicalTypeId::TimestampTz
        | LogicalTypeId::TimestampTzNs => value.clone(),
        _ => value.clone().cast_to(&LogicalType::TIMESTAMP, false),
    };
    let names = Value::list(
        LogicalType::VARCHAR,
        fields.iter().map(|(n, _)| Value::varchar(n.clone())).collect(),
    )?;
    Ok(bound_function(
        "date_part",
        vec![BoundExpr::constant(names), value],
        LogicalType::struct_type(fields),
        struct_date_part,
    ))
}

fn struct_date_part(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let ValueData::List(names) = args.column(0).get_value(0).data().clone() else {
        return Ok(());
    };
    let parts = names
        .iter()
        .map(|n| parse_part(&n.try_to_string()?))
        .collect::<Result<Vec<_>>>()?;
    let field_types: Vec<LogicalType> = ty.struct_children().iter().map(|(_, t)| t.clone()).collect();
    // ICU's `StructFunction`: each part of the local times in the session's zone, by the typed kernel
    if let Some(zone) = icu_zone(args.column(1).logical_type()) {
        let count = args.len();
        let mut input = args.column(1).clone();
        input.flatten(count);
        *result = Vector::new(ty.clone(), count.max(1));
        for (index, part) in parts.iter().enumerate() {
            let child = &mut result.struct_children_mut()[index];
            super::icu::functions::date_part(&zone, *part, &input, child, count)?;
            child.flatten(count);
        }
        for row in 0..count {
            if !input.is_valid(row) {
                result.set_null(row, true);
            }
        }
        return Ok(());
    }
    strict_rows(args, result, |row| {
        if row[1].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        let mut values = Vec::with_capacity(parts.len());
        for (part, field) in parts.iter().zip(&field_types) {
            // `DatePart::StructOperator`: a DATE has its time zone parts as 0, where the scalar parts refuse them
            let zone = matches!(
                part,
                DatePart::Timezone | DatePart::TimezoneHour | DatePart::TimezoneMinute
            );
            if zone && row[1].logical_type().id() == LogicalTypeId::Date {
                values.push(if moment(&row[1]).is_some() {
                    Value::bigint(0)
                } else {
                    Value::null(field.clone())
                });
                continue;
            }
            values.push(part_value(*part, &row[1], field)?);
        }
        Value::new(ty.clone(), ValueData::Struct(values))
    })
}

/// The session's time zone, when ICU is loaded and `ty` is TIMESTAMPTZ: ICU's functions then see its local time.
fn icu_zone(ty: &LogicalType) -> Option<std::sync::Arc<super::icu::Zone>> {
    if matches!(ty.id(), LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs) {
        super::icu::current()
    } else {
        None
    }
}

fn date_part_call(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[1].logical_type()) {
        return super::icu::functions::date_part_call(
            &zone,
            &args.columns()[0],
            &args.columns()[1],
            result,
            args.len(),
        );
    }
    if let Some(part) = constant_part(&args.columns()[0])?
        && (parts_of_dates(&args.columns()[1], args.len(), part, result)?
            || parts_of_timestamps(&args.columns()[1], args.len(), part, result)?)
    {
        return Ok(());
    }
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        // an infinity has no parts, whatever the specifier says
        if !row[1].is_null() && moment(&row[1]).is_none() {
            return Ok(Value::null(ty.clone()));
        }
        part_value(parse_part(&row[0].try_to_string()?)?, &row[1], &ty)
    })
}

/// [`part_value`] of a whole vector of dates into BIGINT or DOUBLE, typed: `date_part_of` of each row's days, NULL for
/// NULL and infinite rows. `false` (nothing written) for other types and the time zone parts, which a DATE refuses.
fn parts_of_dates(input: &Vector, count: usize, part: DatePart, result: &mut Vector) -> Result<bool> {
    if input.logical_type().id() != LogicalTypeId::Date
        || matches!(
            part,
            DatePart::Timezone | DatePart::TimezoneHour | DatePart::TimezoneMinute
        )
    {
        return Ok(false);
    }
    match result.logical_type().id() {
        LogicalTypeId::BigInt => write_parts_of_dates(input, count, part, result, |part| match part {
            Part::Integer(v) => v,
            Part::Double(v) => v as i64,
        })?,
        LogicalTypeId::Double => write_parts_of_dates(input, count, part, result, |part| match part {
            Part::Integer(v) => v as f64,
            Part::Double(v) => v,
        })?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// The rows of [`parts_of_dates`], as `to` makes them of a part: a loop of its own for the parts used most.
fn write_parts_of_dates<R: NativeType>(
    input: &Vector,
    count: usize,
    part: DatePart,
    result: &mut Vector,
    to: impl Fn(Part) -> R,
) -> Result<()> {
    match part {
        DatePart::Year => integers_of_dates(input, count, result, to, |days| Date(days).to_ymd().0),
        DatePart::Month => integers_of_dates(input, count, result, to, |days| Date(days).to_ymd().1),
        DatePart::Day => integers_of_dates(input, count, result, to, |days| Date(days).to_ymd().2),
        DatePart::Quarter => integers_of_dates(input, count, result, to, |days| (Date(days).to_ymd().1 - 1) / 3 + 1),
        DatePart::Dow => integers_of_dates(input, count, result, to, weekday_from_sunday),
        DatePart::IsoDow => integers_of_dates(input, count, result, to, |days| weekday_from_monday(days) + 1),
        _ => {
            return executor::unary_fallible::<i32, R>(input, result, count, |days| {
                if !Date(days).is_finite() {
                    return Ok(None);
                }
                date_part_of(part, days, 0).map(|part| Some(to(part)))
            });
        }
    }
    Ok(())
}

fn integers_of_dates<R: NativeType>(
    input: &Vector,
    count: usize,
    result: &mut Vector,
    to: impl Fn(Part) -> R,
    part: impl Fn(i32) -> i32,
) {
    executor::unary_nullable::<i32, R>(input, result, count, |days| {
        Date(days).is_finite().then(|| to(Part::Integer(i64::from(part(days)))))
    });
}

/// Whether `ty` is a timestamp in microseconds that [`moment`] takes as it is: TIMESTAMP, and TIMESTAMPTZ when ICU
/// does not handle it (the callers ask [`icu_zone`] first).
fn plain_timestamp(ty: &LogicalType) -> bool {
    matches!(ty.id(), LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz)
}

/// [`part_value`] of a whole vector of timestamps into BIGINT or DOUBLE, typed: `date_part_of` of each row's days and
/// time, NULL for NULL and infinite rows. `false` (nothing written) for other types and the time zone parts.
fn parts_of_timestamps(input: &Vector, count: usize, part: DatePart, result: &mut Vector) -> Result<bool> {
    if !plain_timestamp(input.logical_type())
        || matches!(
            part,
            DatePart::Timezone | DatePart::TimezoneHour | DatePart::TimezoneMinute
        )
    {
        return Ok(false);
    }
    let double = match result.logical_type().id() {
        LogicalTypeId::Double => true,
        LogicalTypeId::BigInt => false,
        _ => return Ok(false),
    };
    // the parts of the time of day alone need no date
    let written = if double {
        time_parts_of_timestamps(input, count, part, result, |part| part as f64)
    } else {
        time_parts_of_timestamps(input, count, part, result, |part| part)
    };
    if written {
        return Ok(true);
    }
    let constant = input.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let data = input.to_unified(rows);
    let micros = data.data::<i64>();
    // a part of the date alone, with the days over which it holds: the rows of a year, a month or a day take it from
    // there without working out their date (`Date::ExtractYear`'s last year)
    let ranged = days_of_same(part, 0).is_some();
    let mut last = (1, 0, Part::Integer(0));
    let mut part_at = |micros: i64| -> Result<Part> {
        let (days, time) = (
            micros.div_euclid(MICROS_PER_DAY) as i32,
            micros.rem_euclid(MICROS_PER_DAY),
        );
        if !ranged {
            return date_part_of(part, days, time);
        }
        if last.0 <= days && days < last.1 {
            return Ok(last.2);
        }
        let value = date_part_of(part, days, time)?;
        if let Some((start, end)) = days_of_same(part, days) {
            last = (start, end, value);
        }
        Ok(value)
    };
    result.prepare_flat(rows.max(1));
    let mut nulls = Vec::new();
    if double {
        let out = result.data_mut::<f64>();
        for (row, out) in out.iter_mut().enumerate().take(rows) {
            let index = data.sel.get(row);
            let value = micros[index];
            if !data.validity.is_valid(index) || !Timestamp(value).is_finite() {
                nulls.push(row);
                continue;
            }
            *out = match part_at(value)? {
                Part::Integer(v) => v as f64,
                Part::Double(v) => v,
            };
        }
    } else {
        let out = result.data_mut::<i64>();
        for (row, out) in out.iter_mut().enumerate().take(rows) {
            let index = data.sel.get(row);
            let value = micros[index];
            if !data.validity.is_valid(index) || !Timestamp(value).is_finite() {
                nulls.push(row);
                continue;
            }
            *out = match part_at(value)? {
                Part::Integer(v) => v,
                Part::Double(v) => v as i64,
            };
        }
    }
    for row in nulls {
        result.set_null(row, true);
    }
    if constant {
        result.set_constant();
    }
    Ok(true)
}

/// The parts of the time of day of a whole vector of timestamps, as `to` makes them of an integer: a loop of its own
/// for each part, straight from the microseconds since the epoch, as every day has the same length. NULL for NULL and
/// infinite rows. `false` (nothing written) for the parts that need the date.
fn time_parts_of_timestamps<R: NativeType>(
    input: &Vector,
    count: usize,
    part: DatePart,
    result: &mut Vector,
    to: impl Fn(i64) -> R,
) -> bool {
    match part {
        DatePart::Hour => integers_of_timestamps(input, count, result, to, unit_of_time::<MICROS_PER_HOUR, 24>),
        DatePart::Minute => integers_of_timestamps(input, count, result, to, unit_of_time::<MICROS_PER_MINUTE, 60>),
        DatePart::Second => integers_of_timestamps(input, count, result, to, unit_of_time::<MICROS_PER_SEC, 60>),
        // these two count the seconds of the minute in
        DatePart::Milliseconds => integers_of_timestamps(input, count, result, to, |micros| {
            micros.rem_euclid(MICROS_PER_MINUTE) / 1000
        }),
        DatePart::Microseconds => {
            integers_of_timestamps(input, count, result, to, |micros| micros.rem_euclid(MICROS_PER_MINUTE))
        }
        _ => return false,
    }
    true
}

/// The whole `UNIT`s of `micros` since the epoch, rounded down, modulo `PER`: the hour of the day for an hour and 24.
/// `micros.div_euclid(UNIT).rem_euclid(PER)`, in half the time: without the zero bits a unit ends in, a bias of whole
/// `PER`s of units makes every number positive with no overflow, and dividing unsigned numbers needs no corrections.
#[inline(always)]
fn unit_of_time<const UNIT: i64, const PER: i64>(micros: i64) -> i64 {
    let shift = const { UNIT.trailing_zeros() };
    let unit = const { UNIT >> UNIT.trailing_zeros() };
    let bias = const {
        assert!(UNIT.trailing_zeros() >= 2 && PER > 0);
        let period = (UNIT >> UNIT.trailing_zeros()) * PER;
        ((1 << (63 - UNIT.trailing_zeros())) / period + 1) * period
    };
    ((((micros >> shift) + bias) as u64 / unit as u64) % PER as u64) as i64
}

fn integers_of_timestamps<R: NativeType>(
    input: &Vector,
    count: usize,
    result: &mut Vector,
    to: impl Fn(i64) -> R,
    part: impl Fn(i64) -> i64,
) {
    executor::unary_nullable::<i64, R>(input, result, count, |micros| {
        Timestamp(micros).is_finite().then(|| to(part(micros)))
    });
}

/// The days `start..end` around `days` over which `part`, a part of the date alone, holds one value: those of its year,
/// its month or the day itself. `None` for the parts of the time, and where the bounds are out of range.
fn days_of_same(part: DatePart, days: i32) -> Option<(i32, i32)> {
    use DatePart as P;
    let of_year_or_month = |month: bool| {
        let (year, of, _) = Date(days).to_ymd();
        if !month {
            return Some((first_of_year(year), first_of_year(year.checked_add(1)?)));
        }
        let next = if of == 12 {
            (year.checked_add(1)?, 1)
        } else {
            (year, of + 1)
        };
        Some((Date::from_ymd(year, of, 1)?.0, Date::from_ymd(next.0, next.1, 1)?.0))
    };
    match part {
        P::Year | P::Decade | P::Century | P::Millennium | P::Era => of_year_or_month(false),
        P::Month | P::Quarter => of_year_or_month(true),
        P::Day | P::Dow | P::IsoDow | P::Doy | P::Week | P::IsoYear | P::YearWeek => Some((days, days.checked_add(1)?)),
        _ => None,
    }
}

/// The part named by a constant, non-NULL first argument, parsed once for the chunk; `None` otherwise, and for a name
/// that is no part, which the rows report as they did (only rows that are not NULL fail).
fn constant_part(parts: &Vector) -> Result<Option<DatePart>> {
    if parts.vector_type() != pintaildb_common::vector::VectorType::Constant {
        return Ok(None);
    }
    let name = parts.get_value(0);
    if name.is_null() {
        return Ok(None);
    }
    Ok(DatePart::parse(&name.try_to_string()?))
}

/// `date_trunc` of a whole vector of timestamps by a part parsed once, typed: [`truncate`] of each row, an infinite
/// row as it is. `false` (nothing written) for other types.
fn truncate_timestamps(part: DatePart, input: &Vector, count: usize, result: &mut Vector) -> Result<bool> {
    if !plain_timestamp(input.logical_type()) || !plain_timestamp(result.logical_type()) {
        return Ok(false);
    }
    let constant = input.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let data = input.to_unified(rows);
    let micros = data.data::<i64>();
    // a truncation to a part of the date holds over the days of that part, as in [`parts_of_timestamps`]
    let range = match part {
        DatePart::Millennium | DatePart::Century | DatePart::Decade | DatePart::Year => Some(DatePart::Year),
        DatePart::Quarter | DatePart::Month => Some(DatePart::Month),
        DatePart::Week
        | DatePart::YearWeek
        | DatePart::IsoYear
        | DatePart::Day
        | DatePart::Dow
        | DatePart::IsoDow
        | DatePart::Doy
        | DatePart::JulianDay => Some(DatePart::Day),
        _ => None,
    };
    let mut last = (1, 0, 0i64);
    let mut truncated = |micros: i64| -> Result<i64> {
        let Some(range) = range else {
            return truncate(part, micros);
        };
        let days = micros.div_euclid(MICROS_PER_DAY) as i32;
        if last.0 <= days && days < last.1 {
            return Ok(last.2);
        }
        let value = truncate(part, micros)?;
        if let Some((start, end)) = days_of_same(range, days) {
            last = (start, end, value);
        }
        Ok(value)
    };
    result.prepare_flat(rows.max(1));
    let mut nulls = Vec::new();
    let out = result.data_mut::<i64>();
    for (row, out) in out.iter_mut().enumerate().take(rows) {
        let index = data.sel.get(row);
        if !data.validity.is_valid(index) {
            nulls.push(row);
            continue;
        }
        let value = micros[index];
        *out = if Timestamp(value).is_finite() {
            truncated(value)?
        } else if value > 0 {
            Timestamp::INFINITY.0
        } else {
            Timestamp::NINFINITY.0
        };
    }
    for row in nulls {
        result.set_null(row, true);
    }
    if constant {
        result.set_constant();
    }
    Ok(true)
}

/// `date_trunc` of a whole vector of dates by a part parsed once, typed: the start of the part in microseconds, an
/// infinite date as the infinite timestamp. `false` (nothing written) for other types.
fn truncate_dates(part: DatePart, input: &Vector, count: usize, result: &mut Vector) -> Result<bool> {
    if input.logical_type().id() != LogicalTypeId::Date || result.logical_type().id() != LogicalTypeId::Timestamp {
        return Ok(false);
    }
    let constant = input.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let data = input.to_unified(rows);
    let days = data.data::<i32>();
    // the last result, and the days it holds for; only days whose microseconds fit are ever in there
    let mut last = (1, 0, 0i64);
    result.prepare_flat(rows.max(1));
    let mut nulls = Vec::new();
    let out = result.data_mut::<i64>();
    for (row, out) in out.iter_mut().enumerate().take(rows) {
        let index = data.sel.get(row);
        if !data.validity.is_valid(index) {
            nulls.push(row);
            continue;
        }
        let date = Date(days[index]);
        if last.0 <= date.0 && date.0 < last.1 {
            *out = last.2;
            continue;
        }
        *out = if date.is_finite() {
            last = truncated_date(part, date.0)?;
            last.2
        } else if date == Date::INFINITY {
            Timestamp::INFINITY.0
        } else {
            Timestamp::NINFINITY.0
        };
    }
    for row in nulls {
        result.set_null(row, true);
    }
    if constant {
        result.set_constant();
    }
    Ok(true)
}

/// The microseconds of the start of the day `days`, as `date_trunc` by `part` takes a date.
fn micros_of_date(part: DatePart, days: i32) -> Result<i64> {
    i64::from(days).checked_mul(MICROS_PER_DAY).ok_or_else(|| {
        conversion(match part {
            DatePart::Hour
            | DatePart::Minute
            | DatePart::Second
            | DatePart::Epoch
            | DatePart::Milliseconds
            | DatePart::Microseconds => format!("Date {days} not in timestamp range"),
            _ => "Date out of range".to_string(),
        })
    })
}

/// [`truncate`] of a finite date, and days `start..end` around it that give the same: not always all of them, but
/// none whose microseconds are out of range, which fail.
fn truncated_date(part: DatePart, days: i32) -> Result<(i32, i32, i64)> {
    let micros = micros_of_date(part, days)?;
    // the first day of the part, and how many days it has at least: working out the next part's first day as well would
    // cost a column of shuffled dates more than the longer range saves
    let (start, length) = match part {
        DatePart::Month => {
            let (_, _, day) = Date(days).to_ymd();
            (days - (day - 1), 28)
        }
        DatePart::Week | DatePart::YearWeek => (days - weekday_from_monday(days), 7),
        DatePart::Millennium | DatePart::Century | DatePart::Decade | DatePart::Year => {
            let value = truncate(part, micros)?;
            return Ok(match days_of_same(DatePart::Year, days) {
                Some((start, end)) => (start.max(FIRST_DAY), end.min(LAST_DAY + 1), value),
                None => (days, days + 1, value),
            });
        }
        _ => return Ok((days, days + 1, truncate(part, micros)?)),
    };
    // at the ends of the range, where the start or the days after may be out of it, as any other day
    if start <= FIRST_DAY || start + length > LAST_DAY {
        return Ok((days, days + 1, truncate(part, micros)?));
    }
    Ok((start, (start + length).max(days + 1), i64::from(start) * MICROS_PER_DAY))
}

/// The first and the last day whose microseconds since the epoch fit in 64 bits.
const FIRST_DAY: i32 = (i64::MIN / MICROS_PER_DAY) as i32;
const LAST_DAY: i32 = (i64::MAX / MICROS_PER_DAY) as i32;

macro_rules! part_function {
    ($name:ident, $part:ident) => {
        fn $name(args: &DataChunk, result: &mut Vector) -> Result<()> {
            if let Some(zone) = icu_zone(args.columns()[0].logical_type()) {
                return super::icu::functions::date_part(
                    &zone,
                    DatePart::$part,
                    &args.columns()[0],
                    result,
                    args.len(),
                );
            }
            if parts_of_dates(&args.columns()[0], args.len(), DatePart::$part, result)?
                || parts_of_timestamps(&args.columns()[0], args.len(), DatePart::$part, result)?
            {
                return Ok(());
            }
            let ty = result.logical_type().clone();
            strict_rows(args, result, |row| part_value(DatePart::$part, &row[0], &ty))
        }
    };
}

part_function!(year, Year);
part_function!(month, Month);
part_function!(day, Day);
part_function!(decade, Decade);
part_function!(century, Century);
part_function!(millennium, Millennium);
part_function!(quarter, Quarter);
part_function!(dayofweek, Dow);
part_function!(isodow, IsoDow);
part_function!(dayofyear, Doy);
part_function!(week, Week);
part_function!(yearweek, YearWeek);
part_function!(isoyear, IsoYear);
part_function!(era, Era);
part_function!(hour, Hour);
part_function!(minute, Minute);
part_function!(second, Second);
part_function!(millisecond, Milliseconds);
part_function!(microsecond, Microseconds);
part_function!(timezone, Timezone);
part_function!(timezone_hour, TimezoneHour);
part_function!(timezone_minute, TimezoneMinute);
part_function!(epoch, Epoch);
part_function!(julian, JulianDay);

/// The microseconds since the epoch of a date or a timestamp.
fn micros_of(moment: Moment) -> Option<i64> {
    match moment {
        // as they are: the start of the first day there is, is out of range
        Moment::Timestamp(micros) => Some(micros),
        other => split(other).map(|(days, time)| i64::from(days) * MICROS_PER_DAY + time),
    }
}

/// `epoch_ms`, `epoch_us` and `epoch_ns` of a DATE or a timestamp: `scale` is 1, 1000 or 1,000,000 units a millisecond.
/// NULL for an infinite one.
fn epoch_scaled(args: &DataChunk, result: &mut Vector, scale: i64) -> Result<()> {
    let (input, count) = (args.column(0), args.len());
    let id = input.logical_type().id();
    if id == LogicalTypeId::Date {
        // `Date::EpochMilliseconds`, and the `TryMultiplyOperator` of the finer units
        let (per_day, unit) = match scale {
            1 => (MICROS_PER_DAY / 1000, "milliseconds"),
            1000 => (MICROS_PER_DAY, "microseconds"),
            _ => (MICROS_PER_DAY * 1000, "nanoseconds"),
        };
        return executor::unary_fallible::<i32, i64>(input, result, count, |days| {
            if !Date(days).is_finite() {
                return Ok(None);
            }
            match i64::from(days).checked_mul(per_day) {
                Some(value) => Ok(Some(value)),
                None => Err(conversion(format!("Could not convert DATE ({}) to {unit}", Date(days)))),
            }
        });
    }
    // a TIMESTAMP_NS keeps its nanoseconds
    if scale == 1_000_000 && matches!(id, LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs) {
        executor::unary_nullable::<i64, i64>(input, result, count, |raw| Timestamp(raw).is_finite().then_some(raw));
        return Ok(());
    }
    // a loop of its own for each type
    macro_rules! scaled {
        ($id:expr) => {
            micros_scaled(input, result, count, scale, |raw| finite_micros($id, raw))
        };
    }
    match id {
        LogicalTypeId::TimestampSec => scaled!(LogicalTypeId::TimestampSec),
        LogicalTypeId::TimestampMs => scaled!(LogicalTypeId::TimestampMs),
        LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs => scaled!(LogicalTypeId::TimestampNs),
        _ => scaled!(LogicalTypeId::Timestamp),
    }
}

/// The microseconds `micros` makes of each row, in the unit of `scale` (see [`epoch_scaled`]).
fn micros_scaled(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    scale: i64,
    micros: impl Fn(i64) -> Option<i64>,
) -> Result<()> {
    match scale {
        // `CastTimestampPrecisionOperation` to milliseconds rounds away from the epoch
        1 => executor::unary_nullable::<i64, i64>(input, result, count, |raw| {
            let half = micros(raw)? / 500;
            Some((if half < 0 { half - 1 } else { half + 1 }) / 2)
        }),
        1000 => executor::unary_nullable::<i64, i64>(input, result, count, micros),
        _ => {
            return executor::unary_fallible::<i64, i64>(input, result, count, |raw| match micros(raw) {
                None => Ok(None),
                Some(micros) => match micros.checked_mul(1000) {
                    Some(nanos) => Ok(Some(nanos)),
                    None => Err(conversion(
                        "Could not convert Timestamp(US) to Timestamp(NS)".to_string(),
                    )),
                },
            });
        }
    }
    Ok(())
}

fn epoch_ms(args: &DataChunk, result: &mut Vector) -> Result<()> {
    epoch_scaled(args, result, 1)
}

fn epoch_us(args: &DataChunk, result: &mut Vector) -> Result<()> {
    epoch_scaled(args, result, 1000)
}

fn epoch_ns(args: &DataChunk, result: &mut Vector) -> Result<()> {
    epoch_scaled(args, result, 1_000_000)
}

/// `EpochMillisOperator`, `EpochMicrosecondsOperator` and `EpochNanosecondsOperator` of an
/// INTERVAL (`Interval::GetMilli`, `GetMicro`, `GetNanoseconds`) or a TIME.
fn epoch_of_interval_or_time(value: &Value, unit: i64) -> Result<Value> {
    if value.logical_type().id() == LogicalTypeId::TimeNs {
        let nanos = value.as_i128().expect("a TIME_NS") as i64;
        return Ok(Value::bigint(match unit {
            1 => nanos / 1_000_000,
            1000 => nanos / 1000,
            _ => nanos,
        }));
    }
    // of a TIMETZ its time of day, at its own offset
    let time = match (value.logical_type().id(), value.data()) {
        (LogicalTypeId::Time, _) => Some(value.as_i128().expect("a TIME") as i64),
        (LogicalTypeId::TimeTz, ValueData::Int64(bits)) => Some(TimeTz(*bits as u64).time().0),
        _ => None,
    };
    if let Some(micros) = time {
        return Ok(Value::bigint(match unit {
            1 => micros / 1000,
            1000 => micros,
            _ => micros * 1000,
        }));
    }
    let interval = interval_of(value);
    Ok(Value::bigint(match unit {
        1 => {
            let failed = || conversion("Could not convert Interval to Milliseconds".to_string());
            let months = i64::from(interval.months)
                .checked_mul(Interval::DAYS_PER_MONTH * MICROS_PER_DAY / 1000)
                .ok_or_else(failed)?;
            let days = i64::from(interval.days)
                .checked_mul(MICROS_PER_DAY / 1000)
                .ok_or_else(failed)?;
            (interval.micros / 1000)
                .checked_add(months)
                .and_then(|m| m.checked_add(days))
                .ok_or_else(failed)?
        }
        1000 => super::holistic::interval_micros(&interval)?,
        _ => super::holistic::interval_micros(&interval)?
            .checked_mul(1000)
            .ok_or_else(|| conversion("Could not convert Interval to Nanoseconds".to_string()))?,
    }))
}

fn epoch_ms_of_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| epoch_of_interval_or_time(&row[0], 1))
}

fn epoch_us_of_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| epoch_of_interval_or_time(&row[0], 1000))
}

fn epoch_ns_of_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| epoch_of_interval_or_time(&row[0], 1_000_000))
}

/// `MakeDateFromEpoch`: the days since 1970-01-01, as they are.
/// `make_date(INTEGER)`: the days since the epoch are the DATE's own value.
fn make_date_from_epoch(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary::<i32, i32>(args.column(0), result, args.len(), |days| days);
    Ok(())
}

/// `EpochMillisOperator::Inverse`: milliseconds since the epoch, as a timestamp in microseconds.
fn epoch_ms_to_timestamp(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_fallible::<i64, i64>(args.column(0), result, args.len(), |millis| {
        millis
            .checked_mul(1000)
            .map(Some)
            .ok_or_else(|| conversion("Could not convert Timestamp(MS) to Timestamp(US)"))
    })
}

fn nanosecond(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        // `NanosecondsOperator`: the nanoseconds of the minute, exactly for the types that keep them
        if matches!(
            row[0].logical_type().id(),
            LogicalTypeId::TimeNs | LogicalTypeId::TimestampNs
        ) && let Some(nanos) = row[0].as_i128()
        {
            // an infinite TIMESTAMP_NS has no parts; a TIME_NS is never infinite
            return Ok(match moment(&row[0]) {
                Some(_) => Value::bigint(nanos.rem_euclid(60_000_000_000) as i64),
                None => Value::null(LogicalType::BIGINT),
            });
        }
        Ok(match moment(&row[0]) {
            Some(m) => match part_of(DatePart::Microseconds, m)? {
                Part::Integer(v) => Value::bigint(v * 1000),
                Part::Double(v) => Value::bigint(v as i64),
            },
            None => Value::null(LogicalType::BIGINT),
        })
    })
}

fn last_day(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[0].logical_type()) {
        if let Some(done) = super::icu::functions::calendar_unary(&zone, "last_day", args, result) {
            return done;
        }
        return last_day(&super::icu::functions::as_naive(args, true)?, result);
    }
    let (input, count) = (args.column(0), args.len());
    if result.logical_type().id() == LogicalTypeId::Date {
        if input.logical_type().id() == LogicalTypeId::Date {
            return executor::unary_fallible::<i32, i32>(input, result, count, |days| {
                if !Date(days).is_finite() {
                    return Ok(None);
                }
                last_day_of(days).map(|last| Some(last.0))
            });
        }
        if plain_timestamp(input.logical_type()) {
            return executor::unary_fallible::<i64, i32>(input, result, count, |micros| {
                if !Timestamp(micros).is_finite() {
                    return Ok(None);
                }
                last_day_of(micros.div_euclid(MICROS_PER_DAY) as i32).map(|last| Some(last.0))
            });
        }
    }
    strict_rows(args, result, |row| {
        let Some((days, _)) = moment(&row[0]).and_then(split) else {
            return Ok(Value::null(LogicalType::DATE));
        };
        last_day_of(days).map(Value::date)
    })
}

/// `LastDayOperator` of a finite date: the day before the first of the next month, which must be a date itself.
fn last_day_of(days: i32) -> Result<Date> {
    let (year, month, day) = Date(days).to_ymd();
    let next = i64::from(days) + i64::from(Date::month_days(year, month) - day) + 1;
    if next >= i64::from(Date::INFINITY.0) {
        let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
        return Err(out_of_range(format!("Date out of range: {next_year}-{next_month}-1")));
    }
    Ok(Date((next - 1) as i32))
}

pub(crate) const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
pub(crate) const DAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// The name in `names` that `index` gives for each row's days, NULL for NULL and infinite rows, as a dictionary vector
/// of the names: no row writes a string. `false` (nothing written) for anything but dates and timestamps.
fn names_of_days(
    input: &Vector,
    count: usize,
    result: &mut Vector,
    names: &[&str],
    index: impl Fn(i32) -> usize,
) -> bool {
    let constant = input.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let data = input.to_unified(rows);
    // the entry after the names is NULL
    let entry = |days: Option<i32>| days.map_or(names.len(), &index) as u32;
    let entries: Vec<u32> = if input.logical_type().id() == LogicalTypeId::Date {
        let days = data.data::<i32>();
        (0..rows)
            .map(|row| {
                let at = data.sel.get(row);
                let valid = data.validity.is_valid(at) && Date(days[at]).is_finite();
                entry(valid.then(|| days[at]))
            })
            .collect()
    } else if plain_timestamp(input.logical_type()) {
        let micros = data.data::<i64>();
        (0..rows)
            .map(|row| {
                let at = data.sel.get(row);
                let valid = data.validity.is_valid(at) && Timestamp(micros[at]).is_finite();
                entry(valid.then(|| micros[at].div_euclid(MICROS_PER_DAY) as i32))
            })
            .collect()
    } else {
        return false;
    };
    let name = |entry: usize, out: &mut Vec<u8>| match names.get(entry) {
        Some(name) => {
            out.extend_from_slice(name.as_bytes());
            true
        }
        None => false,
    };
    if constant {
        result.prepare_flat(1);
        result.write_strs(1, |_, out| name(entries[0] as usize, out));
        result.set_constant();
        return true;
    }
    let mut values = Vector::new(result.logical_type().clone(), names.len() + 1);
    values.write_strs(names.len() + 1, name);
    values.slice(&SelectionVector::from_vec(entries), count);
    *result = values;
    true
}

fn monthname(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[0].logical_type()) {
        if let Some(done) = super::icu::functions::calendar_unary(&zone, "monthname", args, result) {
            return done;
        }
        return monthname(&super::icu::functions::as_naive(args, true)?, result);
    }
    if names_of_days(args.column(0), args.len(), result, &MONTH_NAMES, |days| {
        Date(days).to_ymd().1 as usize - 1
    }) {
        return Ok(());
    }
    strict_rows(args, result, |row| {
        Ok(match moment(&row[0]).and_then(split) {
            Some((days, _)) => Value::varchar(MONTH_NAMES[Date(days).to_ymd().1 as usize - 1]),
            None => Value::null(LogicalType::VARCHAR),
        })
    })
}

fn dayname(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[0].logical_type()) {
        if let Some(done) = super::icu::functions::calendar_unary(&zone, "dayname", args, result) {
            return done;
        }
        return dayname(&super::icu::functions::as_naive(args, true)?, result);
    }
    if names_of_days(args.column(0), args.len(), result, &DAY_NAMES, |days| {
        weekday_from_sunday(days) as usize
    }) {
        return Ok(());
    }
    strict_rows(args, result, |row| {
        Ok(match moment(&row[0]).and_then(split) {
            Some((days, _)) => Value::varchar(DAY_NAMES[weekday_from_sunday(days) as usize]),
            None => Value::null(LogicalType::VARCHAR),
        })
    })
}

/// `TruncateElement`: the micros since the epoch of the start of `part`.
pub(super) fn truncate(part: DatePart, micros: i64) -> Result<i64> {
    let days = micros.div_euclid(MICROS_PER_DAY) as i32;
    let time = micros.rem_euclid(MICROS_PER_DAY);
    // the start of a day before the first timestamp is out of range
    let start_of_day = |days: i32| {
        i64::from(days)
            .checked_mul(MICROS_PER_DAY)
            .filter(|&m| Timestamp(m).is_finite())
            .ok_or_else(|| conversion("Date out of range".to_string()))
    };
    let (year, month, _) = Date(days).to_ymd();
    let ymd = |year: i32, month: i32| {
        Date::from_ymd(year, month, 1)
            .and_then(|d| i64::from(d.0).checked_mul(MICROS_PER_DAY))
            .ok_or_else(|| conversion("Date out of range".to_string()))
    };
    // `CenturyOperator` and its kin divide the year as C++ does: towards zero, so a year before the common era goes
    // up to its century
    let truncate_to = |value: i32, size: i32| value / size * size;
    match part {
        DatePart::Millennium => ymd(truncate_to(year, 1000), 1),
        DatePart::Century => ymd(truncate_to(year, 100), 1),
        DatePart::Decade => ymd(truncate_to(year, 10), 1),
        DatePart::Year => ymd(year, 1),
        DatePart::Quarter => ymd(year, (month - 1) / 3 * 3 + 1),
        DatePart::Month => ymd(year, month),
        DatePart::Week | DatePart::YearWeek => start_of_day(days - weekday_from_monday(days)),
        DatePart::IsoYear => {
            let monday = days - weekday_from_monday(days);
            start_of_day(monday - (iso_week(monday).1 - 1) * 7)
        }
        DatePart::Day | DatePart::Dow | DatePart::IsoDow | DatePart::Doy | DatePart::JulianDay => start_of_day(days),
        DatePart::Hour => Ok(start_of_day(days)? + time / MICROS_PER_HOUR * MICROS_PER_HOUR),
        DatePart::Minute => Ok(start_of_day(days)? + time / MICROS_PER_MINUTE * MICROS_PER_MINUTE),
        DatePart::Second | DatePart::Epoch => Ok(start_of_day(days)? + time / MICROS_PER_SEC * MICROS_PER_SEC),
        DatePart::Milliseconds => Ok(start_of_day(days)? + time / 1000 * 1000),
        DatePart::Microseconds => Ok(micros),
        other => Err(unsupported_part("timestamp", other)),
    }
}

fn date_trunc(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[1].logical_type())
        && icu_zone(result.logical_type()).is_some()
    {
        // `TruncCast`: an instant in nanoseconds is truncated in microseconds, into TIMESTAMPTZ
        if args.columns()[1].logical_type().id() == LogicalTypeId::TimestampTzNs {
            let micros = super::icu::functions::truncated_micros(&args.columns()[1], args.len());
            return super::icu::functions::date_trunc(&zone, &args.columns()[0], &micros, result, args.len());
        }
        return super::icu::functions::date_trunc(&zone, &args.columns()[0], &args.columns()[1], result, args.len());
    }
    if let Some(part) = constant_part(&args.columns()[0])?
        && (truncate_timestamps(part, &args.columns()[1], args.len(), result)?
            || truncate_dates(part, &args.columns()[1], args.len(), result)?)
    {
        return Ok(());
    }
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let part = parse_part(&row[0].try_to_string()?)?;
        let micros = match moment(&row[1]) {
            Some(Moment::Interval(interval)) => {
                return Ok(Value::interval(truncate_interval(part, interval)?));
            }
            Some(Moment::Date(days)) => micros_of_date(part, days)?,
            Some(m) => micros_of(m).expect("a date or a timestamp"),
            None => {
                let raw = row[1].as_i128().unwrap_or(0);
                let infinity = if raw > 0 {
                    Timestamp::INFINITY
                } else {
                    Timestamp::NINFINITY
                };
                return Value::new(ty.clone(), ValueData::Int64(infinity.0));
            }
        };
        let truncated = truncate(part, micros)?;
        Value::new(ty.clone(), ValueData::Int64(truncated))
    })
}

fn truncate_interval(part: DatePart, interval: Interval) -> Result<Interval> {
    let Interval { months, days, micros } = interval;
    let keep = |micros_unit: i64| Interval {
        months,
        days,
        micros: micros / micros_unit * micros_unit,
    };
    let months_only = |size: i32| Interval {
        months: months / size * size,
        days: 0,
        micros: 0,
    };
    Ok(match part {
        DatePart::Millennium => months_only(12000),
        DatePart::Century => months_only(1200),
        DatePart::Decade => months_only(120),
        DatePart::Year | DatePart::IsoYear => months_only(12),
        DatePart::Quarter => months_only(3),
        DatePart::Month => months_only(1),
        DatePart::Week | DatePart::YearWeek => Interval {
            months,
            days: days / 7 * 7,
            micros: 0,
        },
        DatePart::Day | DatePart::Dow | DatePart::IsoDow | DatePart::Doy | DatePart::JulianDay => Interval {
            months,
            days,
            micros: 0,
        },
        DatePart::Hour => keep(MICROS_PER_HOUR),
        DatePart::Minute => keep(MICROS_PER_MINUTE),
        DatePart::Second | DatePart::Epoch => keep(MICROS_PER_SEC),
        DatePart::Milliseconds => keep(1000),
        DatePart::Microseconds => interval,
        other => return Err(unsupported_part("interval", other)),
    })
}

/// Whether the second and third argument are of type `id`, and the result is a BIGINT.
fn both_are(args: &DataChunk, id: LogicalTypeId, result: &Vector) -> bool {
    args.column(1).logical_type().id() == id
        && args.column(2).logical_type().id() == id
        && result.logical_type().id() == LogicalTypeId::BigInt
}

/// `difference` of the days of the second and third argument, two DATEs; NULL where one is NULL or infinite.
fn between_finite_dates(
    args: &DataChunk,
    result: &mut Vector,
    difference: impl Fn(i32, i32) -> Result<i64>,
) -> Result<()> {
    executor::binary_fallible::<i32, i32, i64>(args.column(1), args.column(2), result, args.len(), |start, end| {
        if !Date(start).is_finite() || !Date(end).is_finite() {
            return Ok(None);
        }
        difference(start, end).map(Some)
    })
}

/// `DateDiff`: how many boundaries of `part` lie between two moments.
fn date_diff(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[1].logical_type()) {
        if let Some(done) = super::icu::functions::calendar_difference(&zone, true, args, result) {
            return done;
        }
        // a constant part of elapsed time is taken between the instants, the rest between the local times
        let parts = &args.columns()[0];
        let constant = (parts.vector_type() == pintaildb_common::vector::VectorType::Constant
            && !parts.get_value(0).is_null())
        .then(|| {
            parts
                .get_value(0)
                .try_to_string()
                .ok()
                .and_then(|p| parse_part(&p).ok())
        })
        .flatten();
        if constant == Some(DatePart::Era) {
            let zone = icu_zone(args.columns()[1].logical_type()).expect("a zone");
            return super::icu::functions::era_difference(&zone, args, result);
        }
        // `TruncateForDiff`: hours and minutes are those of the local time
        if matches!(constant, None | Some(DatePart::Hour | DatePart::Minute)) {
            return zoned_date_diff(&zone, constant, args, result);
        }
        let elapsed = constant.is_some_and(super::icu::functions::is_elapsed);
        return date_diff(&super::icu::functions::as_naive(args, !elapsed)?, result);
    }
    // a constant part between two DATE columns: typed, the part parsed once
    if both_are(args, LogicalTypeId::Date, result)
        && let Some(part) = constant_part(args.column(0))?
    {
        return between_finite_dates(args, result, |start, end| {
            difference_of(part, Moment::Date(start), Moment::Date(end))
        });
    }
    // a constant part between two timestamp columns: typed, the part parsed once
    let columns = args.columns();
    if let Some(part) = constant_part(&columns[0])?
        && plain_timestamp(columns[1].logical_type())
        && plain_timestamp(columns[2].logical_type())
        && result.logical_type().id() == LogicalTypeId::BigInt
    {
        // a part of fixed length: its length is a constant of the loop
        let (start, end, count) = (&columns[1], &columns[2], args.len());
        let fixed = match part {
            DatePart::Hour => Some(units_between::<MICROS_PER_HOUR> as fn(&Vector, &Vector, &mut Vector, usize)),
            DatePart::Minute => Some(units_between::<MICROS_PER_MINUTE> as _),
            DatePart::Second | DatePart::Epoch => Some(units_between::<MICROS_PER_SEC> as _),
            DatePart::Milliseconds => Some(units_between::<1000> as _),
            _ => None,
        };
        if let Some(between) = fixed {
            between(start, end, result, count);
            return Ok(());
        }
        return executor::binary_fallible::<i64, i64, i64>(start, end, result, count, |start, end| {
            if !Timestamp(start).is_finite() || !Timestamp(end).is_finite() {
                return Ok(None);
            }
            difference_of(part, Moment::Timestamp(start), Moment::Timestamp(end)).map(Some)
        });
    }
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let part = parse_part(&row[0].try_to_string()?)?;
        let (Some(start), Some(end)) = (moment(&row[1]), moment(&row[2])) else {
            return Ok(Value::null(ty.clone()));
        };
        Ok(Value::bigint(difference_of(part, start, end)?))
    })
}

/// `ICUDateDiffFunction` in the Gregorian calendar, row by row, of `part` or of the one each row names: time is counted
/// between the starts of the hours or minutes of the local time that both instants are in, days and longer between
/// the local times.
fn zoned_date_diff(
    zone: &super::icu::Zone,
    part: Option<DatePart>,
    args: &DataChunk,
    result: &mut Vector,
) -> Result<()> {
    let nanoseconds = args.column(1).logical_type().id() == LogicalTypeId::TimestampTzNs;
    let micros = |instant: i64| if nanoseconds { instant.div_euclid(1000) } else { instant };
    let mut clock = super::icu::functions::Clock::new(zone);
    let mut difference = |part: DatePart, start: i64, end: i64| -> Result<Option<i64>> {
        if !Timestamp(start).is_finite() || !Timestamp(end).is_finite() {
            return Ok(None);
        }
        let (start, end) = (micros(start), micros(end));
        let unit = match part {
            DatePart::Era => {
                let mut era = |instant| {
                    Ok(match clock.part(part, instant)? {
                        Some(Part::Integer(era)) => era,
                        _ => 0,
                    })
                };
                let first = era(start)?;
                return Ok(Some(era(end)? - first));
            }
            DatePart::Hour => MICROS_PER_HOUR,
            DatePart::Minute => MICROS_PER_MINUTE,
            _ if super::icu::functions::is_elapsed(part) => {
                return difference_of(part, Moment::Timestamp(start), Moment::Timestamp(end)).map(Some);
            }
            _ => {
                let local = |instant| {
                    zone.local(instant)
                        .map(Moment::Timestamp)
                        .ok_or_else(|| Error::new(ErrorKind::OutOfRange, "Timestamp out of range"))
                };
                return difference_of(part, local(start)?, local(end)?).map(Some);
            }
        };
        // the ends of the range are further apart than an i64 of microseconds
        let first = i128::from(clock.truncate(part, start)?);
        let difference = i128::from(clock.truncate(part, end)?) - first;
        Ok(Some((difference / i128::from(unit)) as i64))
    };
    if let Some(part) = part {
        return executor::binary_fallible::<i64, i64, i64>(
            args.column(1),
            args.column(2),
            result,
            args.len(),
            |start, end| difference(part, start, end),
        );
    }
    let count = args.len();
    let [parts, starts, ends] = [0, 1, 2].map(|column| args.column(column).to_unified(count));
    result.prepare_flat(count.max(1));
    for row in 0..count {
        let (part, start, end) = (parts.sel.get(row), starts.sel.get(row), ends.sel.get(row));
        let valid = parts.validity.is_valid(part) && starts.validity.is_valid(start) && ends.validity.is_valid(end);
        let value = match valid {
            true => {
                let part = parse_part(&String::from_utf8_lossy(parts.str_at(row)))?;
                difference(part, starts.data::<i64>()[start], ends.data::<i64>()[end])?
            }
            false => None,
        };
        match value {
            Some(value) => result.data_mut::<i64>()[row] = value,
            None => result.set_null(row, true),
        }
    }
    Ok(())
}

/// `DateDiff` of a part of `UNIT` microseconds: how many of its boundaries lie between two timestamps, NULL for an
/// infinite one.
fn units_between<const UNIT: i64>(start: &Vector, end: &Vector, result: &mut Vector, count: usize) {
    executor::binary_nullable::<i64, i64, i64>(start, end, result, count, |start, end| {
        (Timestamp(start).is_finite() && Timestamp(end).is_finite())
            .then(|| end.div_euclid(UNIT) - start.div_euclid(UNIT))
    });
}

/// `DateDiff` of `part` between two finite moments.
fn difference_of(part: DatePart, start: Moment, end: Moment) -> Result<i64> {
    if let (Moment::Time(start), Moment::Time(end)) = (start, end) {
        return diff_micros(part, start, end, "time");
    }
    if let (Moment::Date(start), Moment::Date(end)) = (start, end) {
        // the parts of the time between two DATEs: whole days of them, however far apart the dates are
        let days = i64::from(end) - i64::from(start);
        let micros = |days: i32| {
            i64::from(days)
                .checked_mul(MICROS_PER_DAY)
                .ok_or_else(|| conversion(format!("Could not convert DATE ({}) to microseconds", Date(days))))
        };
        match part {
            DatePart::Hour => return Ok(days * (MICROS_PER_DAY / MICROS_PER_HOUR)),
            DatePart::Minute => return Ok(days * (MICROS_PER_DAY / MICROS_PER_MINUTE)),
            DatePart::Second | DatePart::Epoch => return Ok(days * (MICROS_PER_DAY / MICROS_PER_SEC)),
            DatePart::Milliseconds => return Ok(micros(end)? / 1000 - micros(start)? / 1000),
            DatePart::Microseconds => {
                micros(start)?;
                micros(end)?;
            }
            _ => {}
        }
    }
    let ((first, first_time), (last, last_time)) = (
        split(start).expect("a date or a timestamp"),
        split(end).expect("a date or a timestamp"),
    );
    Ok(match part {
        DatePart::Hour | DatePart::Minute | DatePart::Second | DatePart::Epoch | DatePart::Milliseconds => {
            let start = i64::from(first)
                .saturating_mul(MICROS_PER_DAY)
                .saturating_add(first_time);
            let end = i64::from(last).saturating_mul(MICROS_PER_DAY).saturating_add(last_time);
            diff_micros(part, start, end, "timestamp")?
        }
        _ => {
            // the calendar parts only: the parts of time need no date
            let ((y1, m1, _), (y2, m2, _)) = (Date(first).to_ymd(), Date(last).to_ymd());
            let (y1, m1, y2, m2) = (i64::from(y1), i64::from(m1), i64::from(y2), i64::from(m2));
            match part {
                DatePart::Year => y2 - y1,
                DatePart::Month => (y2 * 12 + m2) - (y1 * 12 + m1),
                DatePart::Quarter => (y2 * 4 + (m2 - 1) / 3) - (y1 * 4 + (m1 - 1) / 3),
                DatePart::Decade => y2 / 10 - y1 / 10,
                DatePart::Century => y2 / 100 - y1 / 100,
                DatePart::Millennium => y2 / 1000 - y1 / 1000,
                DatePart::Day | DatePart::Dow | DatePart::IsoDow | DatePart::Doy | DatePart::JulianDay => {
                    i64::from(last) - i64::from(first)
                }
                DatePart::Week | DatePart::YearWeek => (i64::from(last) - i64::from(first)) / 7,
                DatePart::IsoYear => i64::from(iso_week(last).0 - iso_week(first).0),
                DatePart::Era => i64::from(y2 > 0) - i64::from(y1 > 0),
                DatePart::Microseconds => {
                    let moment =
                        |days: i32, time: i64| i128::from(days) * i128::from(MICROS_PER_DAY) + i128::from(time);
                    i64::try_from(moment(last, last_time) - moment(first, first_time))
                        .map_err(|_| Error::new(ErrorKind::OutOfRange, "Overflow in microsecond subtraction"))?
                }
                other => return Err(unsupported_part("timestamp", other)),
            }
        }
    })
}

fn diff_micros(part: DatePart, start: i64, end: i64, kind: &str) -> Result<i64> {
    let floor = |unit: i64| end.div_euclid(unit) - start.div_euclid(unit);
    Ok(match part {
        DatePart::Hour => floor(MICROS_PER_HOUR),
        DatePart::Minute => floor(MICROS_PER_MINUTE),
        DatePart::Second | DatePart::Epoch => floor(MICROS_PER_SEC),
        DatePart::Milliseconds => floor(1000),
        DatePart::Microseconds => end - start,
        other => return Err(unsupported_part(kind, other)),
    })
}

/// `DateSub`: how many whole `part`s lie between two moments.
fn date_sub(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[1].logical_type()) {
        if let Some(done) = super::icu::functions::calendar_difference(&zone, false, args, result) {
            return done;
        }
        // a constant part of elapsed time is taken between the instants, the rest between the local times
        let parts = &args.columns()[0];
        let constant = (parts.vector_type() == pintaildb_common::vector::VectorType::Constant
            && !parts.get_value(0).is_null())
        .then(|| {
            parts
                .get_value(0)
                .try_to_string()
                .ok()
                .and_then(|p| parse_part(&p).ok())
        })
        .flatten();
        if constant == Some(DatePart::Era) {
            let zone = icu_zone(args.columns()[1].logical_type()).expect("a zone");
            return super::icu::functions::era_difference(&zone, args, result);
        }
        let by_fields = constant.is_none_or(|part| {
            matches!(
                part,
                DatePart::Millennium
                    | DatePart::Century
                    | DatePart::Decade
                    | DatePart::Year
                    | DatePart::Quarter
                    | DatePart::Month
            )
        });
        if by_fields {
            return super::icu::functions::gregorian_difference(&zone, args, result);
        }
        let elapsed = constant.is_some_and(super::icu::functions::is_elapsed);
        return date_sub(&super::icu::functions::as_naive(args, !elapsed)?, result);
    }
    // a constant part between two DATE or two TIMESTAMP columns: typed, the part parsed once
    let dates = both_are(args, LogicalTypeId::Date, result);
    if (dates || both_are(args, LogicalTypeId::Timestamp, result))
        && let Some(part) = constant_part(args.column(0))?
    {
        if dates {
            return between_finite_dates(args, result, |start, end| {
                whole_units(part, micros_for_difference(start)?, micros_for_difference(end)?)
            });
        }
        let (start, end) = (args.column(1), args.column(2));
        return executor::binary_fallible::<i64, i64, i64>(start, end, result, args.len(), |start, end| {
            if !Timestamp(start).is_finite() || !Timestamp(end).is_finite() {
                return Ok(None);
            }
            whole_units(part, start, end).map(Some)
        });
    }
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let part = parse_part(&row[0].try_to_string()?)?;
        let (Some(start), Some(end)) = (moment(&row[1]), moment(&row[2])) else {
            return Ok(Value::null(ty.clone()));
        };
        let micros = |moment: Moment| match moment {
            Moment::Time(time) => Ok(time),
            Moment::Date(days) => micros_for_difference(days),
            other => Ok(micros_of(other).expect("a timestamp")),
        };
        whole_units(part, micros(start)?, micros(end)?).map(Value::bigint)
    })
}

/// The microseconds of a DATE that `date_sub` takes as a timestamp (`Timestamp::FromDatetime`).
fn micros_for_difference(days: i32) -> Result<i64> {
    i64::from(days)
        .checked_mul(MICROS_PER_DAY)
        .ok_or_else(|| conversion("Date and time not in timestamp range"))
}

/// `DateSub` of `part`: how many whole ones lie between two times in microseconds.
fn whole_units(part: DatePart, start: i64, end: i64) -> Result<i64> {
    // `Interval::GetDifferenceInUnits`: in HUGEINT where the microseconds do not fit
    let difference = i128::from(end) - i128::from(start);
    let units = |per_unit: i64| {
        i64::try_from(difference / i128::from(per_unit))
            .map_err(|_| out_of_range("Overflow in the difference of two timestamps"))
    };
    let months = || whole_months(start, end);
    Ok(match part {
        DatePart::Millennium => months() / 12000,
        DatePart::Century => months() / 1200,
        DatePart::Decade => months() / 120,
        DatePart::Year | DatePart::IsoYear => months() / 12,
        DatePart::Quarter => months() / 3,
        DatePart::Month => months(),
        DatePart::Week | DatePart::YearWeek => units(7 * MICROS_PER_DAY)?,
        DatePart::Day | DatePart::Dow | DatePart::IsoDow | DatePart::Doy | DatePart::JulianDay => {
            units(MICROS_PER_DAY)?
        }
        DatePart::Hour => units(MICROS_PER_HOUR)?,
        DatePart::Minute => units(MICROS_PER_MINUTE)?,
        DatePart::Second | DatePart::Epoch => units(MICROS_PER_SEC)?,
        DatePart::Milliseconds => units(1000)?,
        DatePart::Microseconds => units(1)?,
        other => return Err(unsupported_part("timestamp", other)),
    })
}

fn whole_months(start: i64, end: i64) -> i64 {
    let (start, end, sign) = if end < start { (end, start, -1) } else { (start, end, 1) };
    let (first, first_time) = (
        start.div_euclid(MICROS_PER_DAY) as i32,
        start.rem_euclid(MICROS_PER_DAY),
    );
    let (last, last_time) = (end.div_euclid(MICROS_PER_DAY) as i32, end.rem_euclid(MICROS_PER_DAY));
    let (y1, m1, d1) = Date(first).to_ymd();
    let (y2, m2, d2) = Date(last).to_ymd();
    let mut months = (i64::from(y2) * 12 + i64::from(m2)) - (i64::from(y1) * 12 + i64::from(m1));
    // the last day of a month counts as every later day of a month
    let month_end = d2 == Date::month_days(y2, m2);
    if (d2, last_time) < (d1, first_time) && !(month_end && last_time >= first_time) {
        months -= 1;
    }
    months * sign
}

/// `Interval::GetAge`.
fn age(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = args.columns().iter().find_map(|c| icu_zone(c.logical_type())) {
        if let Some(done) = super::icu::functions::calendar_age(&zone, args, now_micros(), result) {
            return done;
        }
        return age(&super::icu::functions::as_naive(args, true)?, result);
    }
    strict_rows(args, result, |row| age_of(&row[0], &row[1]))
}

/// `AgeFunctionStandard`: the age from today at midnight, NULL for an infinity. Of a TIMESTAMPTZ (ICU's
/// `ExecuteUnary` with `CurrentMidnight`), the age in local time from midnight in the session's zone.
pub(super) fn age_from_today(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(args.columns()[0].logical_type()) {
        if let Some(done) = super::icu::functions::calendar_age(&zone, args, now_micros(), result) {
            return done;
        }
        let local = zone
            .local(now_micros())
            .ok_or_else(|| out_of_range("ICU date overflows timestamp range"))?;
        let today = Value::timestamp(Timestamp(local.div_euclid(MICROS_PER_DAY) * MICROS_PER_DAY));
        let naive = super::icu::functions::as_naive(args, true)?;
        return strict_rows(&naive, result, |row| age_of(&today, &row[0]));
    }
    let today = Value::timestamp(Timestamp((now_micros() / MICROS_PER_DAY) * MICROS_PER_DAY));
    strict_rows(args, result, |row| age_of(&today, &row[0]))
}

/// `Interval::GetAge`.
fn age_of(left: &Value, right: &Value) -> Result<Value> {
    {
        let (Some(later), Some(earlier)) = (moment(left).and_then(micros_of), moment(right).and_then(micros_of)) else {
            return Ok(Value::null(LogicalType::INTERVAL));
        };
        let (flip, later, earlier) = if later < earlier {
            (true, earlier, later)
        } else {
            (false, later, earlier)
        };
        let (d1, t1) = (
            later.div_euclid(MICROS_PER_DAY) as i32,
            later.rem_euclid(MICROS_PER_DAY),
        );
        let (d2, t2) = (
            earlier.div_euclid(MICROS_PER_DAY) as i32,
            earlier.rem_euclid(MICROS_PER_DAY),
        );
        let (y1, m1, day1) = Date(d1).to_ymd();
        let (y2, m2, day2) = Date(d2).to_ymd();
        let mut micros = t1 - t2;
        let mut days = day1 - day2;
        let mut months = (y1 - y2) * 12 + (m1 - m2);
        if micros < 0 {
            micros += MICROS_PER_DAY;
            days -= 1;
        }
        if days < 0 {
            days += Date::month_days(y2, m2);
            months -= 1;
        }
        let sign = if flip { -1 } else { 1 };
        Ok(Value::interval(Interval {
            months: months * sign,
            days: days * sign,
            micros: micros * i64::from(sign),
        }))
    }
}

/// `Cast::Operation<int64_t, int32_t>` of a date part.
fn int32_part(value: i128) -> Result<i32> {
    i32::try_from(value).map_err(|_| {
        conversion(format!(
            "Type INT64 with value {value} can't be cast because the value is out of range for the destination type \
             INT32"
        ))
    })
}

/// `MakeDateOperator`: the parts are cast to INT32 first (`Date::FromDate`).
fn date_from_parts(year: i128, month: i128, day: i128) -> Result<Value> {
    let (y, m, d) = (int32_part(year)?, int32_part(month)?, int32_part(day)?);
    Date::from_ymd(y, m, d)
        .map(Value::date)
        .ok_or_else(|| conversion(format!("Date out of range: {year}-{month}-{day}")))
}

fn make_date(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let part = |at: usize| row[at].as_i128().expect("a BIGINT");
        date_from_parts(part(0), part(1), part(2))
    })
}

/// `ExecuteStructMakeDate`: NULL if the struct or any of its parts is.
fn make_date_from_struct(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let ValueData::Struct(fields) = row[0].data() else {
            return Ok(Value::null(LogicalType::DATE));
        };
        match (fields[0].as_i128(), fields[1].as_i128(), fields[2].as_i128()) {
            (Some(year), Some(month), Some(day)) => date_from_parts(year, month, day),
            _ => Ok(Value::null(LogicalType::DATE)),
        }
    })
}

fn time_micros(hour: i128, minute: i128, seconds: f64) -> Result<i64> {
    if !seconds.is_finite() {
        return Err(conversion("Time out of range: seconds must be a finite number"));
    }
    // `MakeTimeOperator`: the seconds are floored, and `Time::IsValidTime` takes a leap second as long
    // as the time does not exceed 24:00:00
    let whole = seconds.floor() as i64;
    let micros = ((seconds - whole as f64) * 1e6).round() as i64;
    let total = ((hour as i64 * 60 + minute as i64) * 60 + whole) * MICROS_PER_SEC + micros;
    let valid = (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..=60).contains(&whole)
        && (0..=1_000_000).contains(&micros)
        && total <= MICROS_PER_DAY;
    let at_midnight = hour == 24 && minute == 0 && whole == 0 && micros == 0;
    if !(valid || at_midnight) {
        return Err(conversion(format!(
            "Time out of range: {hour}:{minute}:{whole}.{micros:06}"
        )));
    }
    Ok(hour as i64 * MICROS_PER_HOUR + minute as i64 * MICROS_PER_MINUTE + whole * MICROS_PER_SEC + micros)
}

fn seconds_of(value: &Value) -> f64 {
    match value.data() {
        ValueData::Double(v) => *v,
        _ => value.as_i128().expect("a number") as f64,
    }
}

fn make_time(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let micros = time_micros(
            row[0].as_i128().expect("a BIGINT"),
            row[1].as_i128().expect("a BIGINT"),
            seconds_of(&row[2]),
        )?;
        Ok(Value::time(Time(micros)))
    })
}

/// `MakeTimestampNsFun`: nanoseconds since the epoch.
fn make_timestamp_ns(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let nanos = i64::try_from(row[0].as_i128().expect("a BIGINT"))
            .map_err(|_| conversion("Timestamp nanoseconds out of range"))?;
        // `MakeTimestampOperator`: an infinity is out of range
        if !Timestamp(nanos).is_finite() {
            return Err(conversion(format!("Timestamp microseconds out of range: {nanos}")));
        }
        Value::new(LogicalType::new(LogicalTypeId::TimestampNs), ValueData::Int64(nanos))
    })
}

fn make_timestamp(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        if row.len() == 1 {
            let micros = i64::try_from(row[0].as_i128().expect("a BIGINT"))
                .map_err(|_| conversion("Timestamp microseconds out of range"))?;
            if !Timestamp(micros).is_finite() {
                return Err(conversion(format!("Timestamp microseconds out of range: {micros}")));
            }
            return Ok(Value::timestamp(Timestamp(micros)));
        }
        let part = |at: usize| row[at].as_i128().expect("a BIGINT");
        let (year, month, day) = (part(0), part(1), part(2));
        let (y, m, d) = (int32_part(year)?, int32_part(month)?, int32_part(day)?);
        let date =
            Date::from_ymd(y, m, d).ok_or_else(|| conversion(format!("Date out of range: {year}-{month}-{day}")))?;
        let time = time_micros(part(3), part(4), seconds_of(&row[5]))?;
        let micros = i64::from(date.0)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|m| m.checked_add(time))
            .filter(|&m| Timestamp(m).is_finite())
            .ok_or_else(|| conversion("Date and time not in timestamp range"))?;
        Ok(Value::timestamp(Timestamp(micros)))
    })
}

fn to_timestamp(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        // `EpochSecOperator`: the microseconds have to fit a BIGINT
        let micros = (seconds_of(&row[0]) * 1e6).round_ties_even();
        if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&micros) {
            return Err(conversion("Epoch seconds out of range for TIMESTAMP WITH TIME ZONE"));
        }
        Ok(Value::timestamp_tz(Timestamp(micros as i64)))
    })
}

/// `MetaTransaction::start_timestamp`: the time the transaction started (`CurrentTimestampFunction`).
fn now_micros() -> i64 {
    crate::execution::temporary::current().transaction_start()
}

fn now(args: &DataChunk, result: &mut Vector) -> Result<()> {
    for row in 0..args.len() {
        result.set_value(row, &Value::timestamp_tz(Timestamp(now_micros())))?;
    }
    Ok(())
}

/// `CurrentDateFunction`: the date of the start of the transaction, in the session's time zone once ICU is loaded.
fn current_date(_args: &DataChunk, result: &mut Vector) -> Result<()> {
    let (local, _) = local_now()?;
    write_constant(result, local.div_euclid(MICROS_PER_DAY) as i32);
    Ok(())
}

/// The local time of the start of the transaction in microseconds, and the offset in seconds of the session's
/// time zone then (0 without ICU).
fn local_now() -> Result<(i64, i32)> {
    let now = now_micros();
    let Some(zone) = super::icu::current() else {
        return Ok((now, 0));
    };
    let offset = zone.offset_at(now);
    let local = now
        .checked_add(i64::from(offset) * pintaildb_common::types::MICROS_PER_SEC)
        .ok_or_else(|| Error::new(ErrorKind::Conversion, "ICU date overflows timestamp range"))?;
    Ok((local, offset))
}

/// Makes `result` the constant `value`.
fn write_constant<T: pintaildb_common::types::NativeType>(result: &mut Vector, value: T) {
    result.prepare_flat(1);
    result.data_mut::<T>()[0] = value;
    result.set_constant();
}

/// ICU's `CurrentTimeFunction` (`get_current_time`): the time of the start of the transaction in the session's
/// time zone, with its offset.
pub(super) fn current_time_tz(_args: &DataChunk, result: &mut Vector) -> Result<()> {
    let (local, offset) = local_now()?;
    if !(pintaildb_common::types::TimeTz::MIN_OFFSET..=pintaildb_common::types::TimeTz::MAX_OFFSET).contains(&offset) {
        return Err(Error::new(
            ErrorKind::OutOfRange,
            super::icu::casts::offset_error(offset),
        ));
    }
    let time = pintaildb_common::types::Time(local.rem_euclid(MICROS_PER_DAY));
    write_constant(result, pintaildb_common::types::TimeTz::new(time, offset).0 as i64);
    Ok(())
}

/// `ICULocalTimestampFunc` (`current_localtimestamp`): the local time of the start of the transaction.
pub(super) fn current_local_timestamp(_args: &DataChunk, result: &mut Vector) -> Result<()> {
    write_constant(result, local_now()?.0);
    Ok(())
}

/// `ICULocalTimeFunc` (`current_localtime`): the time of day of [`current_local_timestamp`].
pub(super) fn current_local_time(_args: &DataChunk, result: &mut Vector) -> Result<()> {
    write_constant(result, local_now()?.0.rem_euclid(MICROS_PER_DAY));
    Ok(())
}

/// `to_years` and the like of a column of `A`, `None` from `value` being out of range.
fn to_intervals<A: NativeType>(
    args: &DataChunk,
    result: &mut Vector,
    value: impl Fn(A) -> Option<Interval>,
    failed: impl Fn(A) -> Error,
) -> Result<()> {
    // all of them first, only noting that one has none: a result that may be an error passed on for each takes longer
    // than making it
    let mut all = true;
    executor::unary(args.column(0), result, args.len(), |number| {
        value(number).unwrap_or_else(|| {
            all = false;
            Interval::new(0, 0, 0)
        })
    });
    if all {
        return Ok(());
    }
    // for the error of the first that has none
    executor::unary_fallible::<A, Interval>(args.column(0), result, args.len(), |number| match value(number) {
        Some(interval) => Ok(Some(interval)),
        None => Err(failed(number)),
    })
}

macro_rules! to_interval {
    ($name:ident, $unit:expr, $input:ident, $value:expr) => {
        fn $name(args: &DataChunk, result: &mut Vector) -> Result<()> {
            let value = |number: i64| {
                let $input = i128::from(number);
                $value
            };
            // `To*Operator`: "Interval value <n> <unit> out of range"
            to_intervals(args, result, value, |number| {
                out_of_range(format!("Interval value {number} {} out of range", $unit))
            })
        }
    };
}

fn months_interval(months: i128) -> Option<Interval> {
    Some(Interval {
        months: i32::try_from(months).ok()?,
        days: 0,
        micros: 0,
    })
}

fn days_interval(days: i128) -> Option<Interval> {
    Some(Interval {
        months: 0,
        days: i32::try_from(days).ok()?,
        micros: 0,
    })
}

fn micros_interval(micros: i128) -> Option<Interval> {
    Some(Interval {
        months: 0,
        days: 0,
        micros: i64::try_from(micros).ok()?,
    })
}

to_interval!(to_years, "years", n, months_interval(n * 12));
to_interval!(to_quarters, "quarters", n, months_interval(n * 3));
to_interval!(to_months, "months", n, months_interval(n));
to_interval!(to_decades, "decades", n, months_interval(n * 120));
to_interval!(to_centuries, "centuries", n, months_interval(n * 1200));
to_interval!(to_millennia, "millennia", n, months_interval(n * 12000));
to_interval!(to_weeks, "weeks", n, days_interval(n * 7));
to_interval!(to_days, "days", n, days_interval(n));
to_interval!(to_hours, "hours", n, micros_interval(n * i128::from(MICROS_PER_HOUR)));
to_interval!(
    to_minutes,
    "minutes",
    n,
    micros_interval(n * i128::from(MICROS_PER_MINUTE))
);
to_interval!(to_microseconds, "microseconds", n, micros_interval(n));

fn to_seconds(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let value = |seconds: f64| micros_interval((seconds * 1e6).round() as i128);
    to_intervals(args, result, value, |_| out_of_range("Interval value out of range"))
}

fn to_milliseconds(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let value = |millis: f64| micros_interval((millis * 1e3).round() as i128);
    to_intervals(args, result, value, |_| out_of_range("Interval value out of range"))
}

/// `Interval::Add` for a timestamp.
#[inline]
pub(crate) fn add_interval(micros: i64, interval: Interval) -> Result<i64> {
    let overflow = || out_of_range("Overflow in interval addition");
    // `Timestamp::FromDatetime`: the moment has to fit, and be finite
    let out_of_timestamp_range = || Error::new(ErrorKind::Conversion, "Date and time not in timestamp range");
    // `Interval::Add(date_t, interval_t)`
    let date_out_of_range = || out_of_range("Date out of range");
    let mut micros = micros;
    if interval.months != 0 {
        let days = micros.div_euclid(MICROS_PER_DAY) as i32;
        let time = micros.rem_euclid(MICROS_PER_DAY);
        let (year, month, day) = Date(days).to_ymd();
        let total = i64::from(year) * 12 + i64::from(month) - 1 + i64::from(interval.months);
        let year = i32::try_from(total.div_euclid(12)).map_err(|_| date_out_of_range())?;
        let month = total.rem_euclid(12) as i32 + 1;
        let day = day.min(Date::month_days(year, month));
        let date = Date::from_ymd(year, month, day).ok_or_else(date_out_of_range)?;
        micros = i64::from(date.0)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|m| m.checked_add(time))
            .ok_or_else(out_of_timestamp_range)?;
    }
    micros
        .checked_add(
            i64::from(interval.days)
                .checked_mul(MICROS_PER_DAY)
                .ok_or_else(overflow)?,
        )
        .and_then(|m| m.checked_add(interval.micros))
        .filter(|m| Timestamp(*m).is_finite())
        .ok_or_else(out_of_timestamp_range)
}

fn negated(interval: Interval) -> Interval {
    Interval {
        months: interval.months.wrapping_neg(),
        days: interval.days.wrapping_neg(),
        micros: interval.micros.wrapping_neg(),
    }
}

fn interval_of(value: &Value) -> Interval {
    match value.data() {
        ValueData::Interval(interval) => *interval,
        _ => unreachable!("an INTERVAL"),
    }
}

/// The moments of a column moved by the intervals of another, or with `back` against them, infinities staying where
/// they are.
fn shift_moments(moments: &Vector, intervals: &Vector, result: &mut Vector, count: usize, back: bool) -> Result<()> {
    if let Some(zone) = icu_zone(moments.logical_type()) {
        return super::icu::functions::add_intervals(&zone, moments, intervals, result, count, back);
    }
    let id = moments.logical_type().id();
    let of_day = matches!(id, LogicalTypeId::Time | LogicalTypeId::TimeTz);
    if back {
        shift_moments_by(moments, intervals, result, count, id, |interval| {
            inverted(interval, of_day)
        })
    } else {
        shift_moments_by(moments, intervals, result, count, id, Ok)
    }
}

/// [`shift_moments`] of moments of the type `id` by what `by` makes of each interval.
fn shift_moments_by(
    moments: &Vector,
    intervals: &Vector,
    result: &mut Vector,
    count: usize,
    id: LogicalTypeId,
    by: impl Fn(Interval) -> Result<Interval>,
) -> Result<()> {
    // a time of day takes only the microseconds, past whole days
    let time_moved =
        |time: i64, interval: Interval| (time + interval.micros % MICROS_PER_DAY).rem_euclid(MICROS_PER_DAY);
    match id {
        LogicalTypeId::Date => {
            executor::binary_fallible(moments, intervals, result, count, |date: Date, interval: Interval| {
                let interval = by(interval)?;
                if !date.is_finite() {
                    let positive = date == Date::INFINITY;
                    return Ok(Some(
                        if positive {
                            Timestamp::INFINITY
                        } else {
                            Timestamp::NINFINITY
                        }
                        .0,
                    ));
                }
                let micros = i64::from(date.0)
                    .checked_mul(MICROS_PER_DAY)
                    .ok_or_else(|| conversion("Date and time not in timestamp range"))?;
                add_interval(micros, interval).map(Some)
            })
        }
        // `Interval::Add(dtime_tz_t)`: the time moves, the offset stays
        LogicalTypeId::TimeTz => {
            executor::binary_fallible(moments, intervals, result, count, |time: TimeTz, interval: Interval| {
                let moved = time_moved(time.time().0, by(interval)?);
                Ok(Some(TimeTz::new(Time(moved), time.offset())))
            })
        }
        LogicalTypeId::Time => {
            executor::binary_fallible(moments, intervals, result, count, |time: i64, interval: Interval| {
                Ok(Some(time_moved(time, by(interval)?)))
            })
        }
        LogicalTypeId::TimestampNs => {
            executor::binary_fallible(moments, intervals, result, count, |nanos: i64, interval: Interval| {
                nanos_shifted(nanos, by(interval)?).map(Some)
            })
        }
        LogicalTypeId::TimestampSec | LogicalTypeId::TimestampMs => {
            let scale = if id == LogicalTypeId::TimestampSec {
                MICROS_PER_SEC
            } else {
                1000
            };
            executor::binary_fallible(moments, intervals, result, count, |ticks: i64, interval: Interval| {
                let interval = by(interval)?;
                if !Timestamp(ticks).is_finite() {
                    return Ok(Some(ticks));
                }
                add_interval(ticks.saturating_mul(scale), interval).map(Some)
            })
        }
        _ => executor::binary_fallible(moments, intervals, result, count, |micros: i64, interval: Interval| {
            let interval = by(interval)?;
            if !Timestamp(micros).is_finite() {
                return Ok(Some(micros));
            }
            add_interval(micros, interval).map(Some)
        }),
    }
}

/// `Interval::TryAdd(timestamp_ns_t)`: the microseconds move, the nanoseconds stay.
fn nanos_shifted(raw: i64, interval: Interval) -> Result<i64> {
    if !Timestamp(raw).is_finite() {
        return Ok(raw);
    }
    let failed = || out_of_range("Cannot add interval to timestamp_ns");
    let (micros, nanos) = (raw.div_euclid(1000), raw.rem_euclid(1000));
    let moved = add_interval(micros, interval).map_err(|_| failed())?;
    // `Timestamp::TryCombineUnits`
    let combined = moved.checked_mul(1000).and_then(|w| w.checked_add(nanos)).or_else(|| {
        if moved >= 0 {
            return None;
        }
        (moved + 1).checked_mul(1000).and_then(|w| w.checked_add(nanos - 1000))
    });
    combined.ok_or_else(failed)
}

fn moment_plus_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    shift_moments(args.column(0), args.column(1), result, args.len(), false)
}

fn interval_plus_moment(args: &DataChunk, result: &mut Vector) -> Result<()> {
    shift_moments(args.column(1), args.column(0), result, args.len(), false)
}

fn moment_minus_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    shift_moments(args.column(0), args.column(1), result, args.len(), true)
}

/// `Interval::Invert`, of which a time of day only takes the micros (`SubtractTimeOperator`).
#[inline]
fn inverted(interval: Interval, of_day: bool) -> Result<Interval> {
    if !of_day && interval.days == i32::MIN {
        return Err(out_of_range("Interval days value out of range"));
    }
    if interval.micros == i64::MIN {
        return Err(out_of_range("Interval micros value out of range"));
    }
    if !of_day && interval.months == i32::MIN {
        return Err(out_of_range("Interval months value out of range"));
    }
    Ok(negated(interval))
}

fn days_shifted(date: Date, days: i64) -> Result<Option<Date>> {
    if !date.is_finite() {
        return Ok(Some(date));
    }
    // `TryAddOperator`: dates below -infinity are out of range, as input and as result
    if date.0 < Date::NINFINITY.0 {
        return Err(out_of_range("Date out of range"));
    }
    i32::try_from(i64::from(date.0) + days)
        .ok()
        .filter(|d| *d > Date::NINFINITY.0 && *d < Date::INFINITY.0)
        .map(|d| Some(Date(d)))
        .ok_or_else(|| out_of_range("Date out of range"))
}

fn date_plus_integer(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(args.column(0), args.column(1), result, args.len(), |date, days: i32| {
        days_shifted(date, i64::from(days))
    })
}

fn integer_plus_date(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(args.column(1), args.column(0), result, args.len(), |date, days: i32| {
        days_shifted(date, i64::from(days))
    })
}

fn date_minus_integer(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(args.column(0), args.column(1), result, args.len(), |date, days: i32| {
        days_shifted(date, -i64::from(days))
    })
}

fn date_minus_date(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(
        args.column(0),
        args.column(1),
        result,
        args.len(),
        |left: Date, right: Date| {
            if !left.is_finite() || !right.is_finite() {
                return Err(out_of_range("Date difference of infinite dates"));
            }
            Ok(Some(i64::from(left.0) - i64::from(right.0)))
        },
    )
}

/// `AddOperator::Operation(date_t, dtime_t)`: an infinite date stays infinite.
fn date_and_time(date: &Value, time: &Value) -> Result<Value> {
    let days = date.as_i128().expect("a DATE") as i32;
    if days == Date::INFINITY.0 {
        return Ok(Value::timestamp(Timestamp::INFINITY));
    }
    if days == Date::NINFINITY.0 {
        return Ok(Value::timestamp(Timestamp::NINFINITY));
    }
    // the first day of the range has only its last hours: midnight itself is before it
    let time = time.as_i128().expect("a TIME");
    i64::try_from(i128::from(days) * i128::from(MICROS_PER_DAY) + time)
        .ok()
        .map(Timestamp)
        .filter(|t| t.is_finite())
        .map(Value::timestamp)
        .ok_or_else(|| out_of_range("Timestamp out of range"))
}

/// `AddOperator::Operation(date_t, dtime_tz_t)`: the instant of the time at its offset that day.
fn date_and_time_tz(date: &Value, time: &Value) -> Result<Value> {
    let tz = LogicalType::new(LogicalTypeId::TimestampTz);
    let days = date.as_i128().expect("a DATE") as i32;
    if days == Date::INFINITY.0 || days == Date::NINFINITY.0 {
        let infinity = if days > 0 {
            Timestamp::INFINITY
        } else {
            Timestamp::NINFINITY
        };
        return Value::new(tz, ValueData::Int64(infinity.0));
    }
    let ValueData::Int64(bits) = time.data() else {
        return Ok(Value::null(tz));
    };
    let time = pintaildb_common::types::TimeTz(*bits as u64);
    let since_midnight = i128::from(time.time().0) - i128::from(time.offset()) * 1_000_000;
    i64::try_from(i128::from(days) * i128::from(MICROS_PER_DAY) + since_midnight)
        .ok()
        .filter(|m| Timestamp(*m).is_finite())
        .map(|m| Value::new(tz, ValueData::Int64(m)))
        .transpose()?
        .ok_or_else(|| out_of_range("Timestamp with time zone out of range"))
}

fn date_plus_time_tz(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| date_and_time_tz(&row[0], &row[1]))
}

fn time_tz_plus_date(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| date_and_time_tz(&row[1], &row[0]))
}

fn date_plus_time(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| date_and_time(&row[0], &row[1]))
}

fn time_plus_date(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| date_and_time(&row[1], &row[0]))
}

fn timestamp_minus_timestamp(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let columns = args.columns();
    if plain_timestamp(columns[0].logical_type()) && plain_timestamp(columns[1].logical_type()) {
        return executor::binary_fallible::<i64, i64, Interval>(
            &columns[0],
            &columns[1],
            result,
            args.len(),
            |l, r| {
                if !Timestamp(l).is_finite() || !Timestamp(r).is_finite() {
                    return Err(infinite_difference());
                }
                timestamp_difference(l, r).map(Some)
            },
        );
    }
    strict_rows(args, result, |row| {
        let (Some(left), Some(right)) = (moment(&row[0]).and_then(micros_of), moment(&row[1]).and_then(micros_of))
        else {
            return Err(infinite_difference());
        };
        Ok(Value::interval(timestamp_difference(left, right)?))
    })
}

fn infinite_difference() -> Error {
    Error::new(ErrorKind::InvalidInput, "Cannot subtract infinite timestamps")
}

/// `Interval::GetDifference` of two finite timestamps in microseconds.
#[inline]
fn timestamp_difference(left: i64, right: i64) -> Result<Interval> {
    if let Some(micros) = left.checked_sub(right)
        && let Ok(days) = i32::try_from(micros / MICROS_PER_DAY)
    {
        return Ok(Interval {
            months: 0,
            days,
            micros: micros % MICROS_PER_DAY,
        });
    }
    // the days between two finite timestamps always fit, even when their microseconds do not
    let difference = i128::from(left) - i128::from(right);
    let per_day = i128::from(MICROS_PER_DAY);
    let out_of_bounds = || Error::new(ErrorKind::Conversion, "Timestamp difference is out of bounds");
    Ok(Interval {
        months: 0,
        days: i32::try_from(difference / per_day).map_err(|_| out_of_bounds())?,
        micros: i64::try_from(difference % per_day).map_err(|_| out_of_bounds())?,
    })
}

fn interval_arithmetic(left: Interval, right: Interval) -> Result<Interval> {
    let overflow = || out_of_range("Interval value is out of range");
    Ok(Interval {
        months: left.months.checked_add(right.months).ok_or_else(overflow)?,
        days: left.days.checked_add(right.days).ok_or_else(overflow)?,
        micros: left.micros.checked_add(right.micros).ok_or_else(overflow)?,
    })
}

fn interval_plus_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(args.column(0), args.column(1), result, args.len(), |left, right| {
        interval_arithmetic(left, right).map(Some)
    })
}

/// `SubtractOperator::Operation(interval_t, interval_t)`: each part on its own.
fn interval_minus_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let failed = |part: &str| out_of_range(format!("Interval {part} subtraction out of range"));
    executor::binary_fallible(
        args.column(0),
        args.column(1),
        result,
        args.len(),
        |left: Interval, right: Interval| {
            Ok(Some(Interval {
                months: left.months.checked_sub(right.months).ok_or_else(|| failed("months"))?,
                days: left.days.checked_sub(right.days).ok_or_else(|| failed("days"))?,
                micros: left.micros.checked_sub(right.micros).ok_or_else(|| failed("micros"))?,
            }))
        },
    )
}

/// `MultiplyOperator::Operation(interval_t, int64_t)`: the factor is cast to INT32 for the months
/// and the days, each part checked as `MultiplyOperatorOverflowCheck` does.
fn scale_interval(interval: Interval, factor: i64) -> Result<Interval> {
    let factor32 = i32::try_from(factor).map_err(|_| {
        Error::new(
            ErrorKind::Conversion,
            format!(
                "Type INT64 with value {factor} can't be cast because the value is out of range for the destination \
                 type INT32"
            ),
        )
    })?;
    let overflow = |name: &str, left: String, right: String| {
        out_of_range(format!("Overflow in multiplication of {name} ({left} * {right})!"))
    };
    Ok(Interval {
        months: interval
            .months
            .checked_mul(factor32)
            .ok_or_else(|| overflow("INT32", interval.months.to_string(), factor32.to_string()))?,
        days: interval
            .days
            .checked_mul(factor32)
            .ok_or_else(|| overflow("INT32", interval.days.to_string(), factor32.to_string()))?,
        micros: interval
            .micros
            .checked_mul(factor)
            .ok_or_else(|| overflow("INT64", interval.micros.to_string(), factor.to_string()))?,
    })
}

fn interval_times_bigint(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(
        args.column(0),
        args.column(1),
        result,
        args.len(),
        |interval, factor| scale_interval(interval, factor).map(Some),
    )
}

fn bigint_times_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(
        args.column(0),
        args.column(1),
        result,
        args.len(),
        |factor, interval| scale_interval(interval, factor).map(Some),
    )
}

/// `TryMultiplyOperator::Operation(interval_t, double)` (PostgreSQL's `interval_mul`): the whole
/// months and days, with the fractions cascading down into days and then microseconds.
fn scale_interval_double(interval: Interval, factor: f64) -> Result<Interval> {
    let overflow = || out_of_range("Overflow in multiplication of INTERVAL.");
    // `PGTimestampRound`
    let round = |j: f64| (j * 1_000_000.0).round_ties_even() / 1_000_000.0;
    let fits = |d: f64| !d.is_nan() && d >= f64::from(i32::MIN) && d <= f64::from(i32::MAX);
    let months = f64::from(interval.months) * factor;
    if !fits(months) {
        return Err(overflow());
    }
    let result_months = months as i32;
    let days = f64::from(interval.days) * factor;
    if !fits(days) {
        return Err(overflow());
    }
    let mut result_days = days as i32;
    let month_remainder = round((months - f64::from(result_months)) * 30.0);
    let day_remainder = month_remainder as i32;
    const SECS_PER_DAY: f64 = 86_400.0;
    let mut sec_remainder =
        round((days - f64::from(result_days) + month_remainder - f64::from(day_remainder)) * SECS_PER_DAY);
    // there can be 24 hours or more, from rounding or what cascades down
    if sec_remainder.abs() >= SECS_PER_DAY {
        let extra_days = (sec_remainder / SECS_PER_DAY) as i32;
        result_days = result_days.checked_add(extra_days).ok_or_else(overflow)?;
        sec_remainder -= f64::from(extra_days) * SECS_PER_DAY;
    }
    result_days = result_days.checked_add(day_remainder).ok_or_else(overflow)?;
    let micros = (interval.micros as f64 * factor + sec_remainder * 1_000_000.0).round_ties_even();
    if micros.is_nan() || micros < i64::MIN as f64 || micros >= i64::MAX as f64 {
        return Err(overflow());
    }
    Ok(Interval {
        months: result_months,
        days: result_days,
        micros: micros as i64,
    })
}

fn interval_times_double(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(
        args.column(0),
        args.column(1),
        result,
        args.len(),
        |interval, factor| scale_interval_double(interval, factor).map(Some),
    )
}

fn double_times_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(
        args.column(0),
        args.column(1),
        result,
        args.len(),
        |factor, interval| scale_interval_double(interval, factor).map(Some),
    )
}

/// `DivideOperator::Operation(interval_t, double)`: a multiplication by the inverse.
fn interval_divided(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_fallible(
        args.column(0),
        args.column(1),
        result,
        args.len(),
        |interval, divisor: f64| {
            scale_interval_double(interval, 1.0 / divisor)
                .map(Some)
                .map_err(|_| out_of_range("Overflow in INTERVAL division"))
        },
    )
}

/// A date or timestamp in the format that a `COPY` gave for its type. `None` if it gave none, and for an infinite one, which
/// has no fields to format and is written as it is without a format.
pub(crate) fn formatted_temporal(
    value: &Value,
    date_format: Option<&str>,
    timestamp_format: Option<&str>,
) -> Result<Option<String>> {
    const NANOS_PER_DAY: i64 = MICROS_PER_DAY * 1000;
    let ty = value.logical_type().id();
    let stamp = match (ty, value.data()) {
        (LogicalTypeId::Date, ValueData::Int32(days)) => {
            return date_format
                .filter(|_| Date(*days).is_finite())
                .map(|format| strftime_in_zone(format, *days, 0, 0, None))
                .transpose();
        }
        // (the infinities are the same numbers in every unit)
        (_, ValueData::Int64(stamp)) if Timestamp(*stamp).is_finite() => *stamp,
        _ => return Ok(None),
    };
    let Some(format) = timestamp_format else {
        return Ok(None);
    };
    let in_micros = |per_unit: i64| {
        stamp
            .checked_mul(per_unit)
            .ok_or_else(|| conversion("Could not convert Timestamp to higher precision."))
    };
    let micros = match ty {
        LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz => stamp,
        LogicalTypeId::TimestampMs => in_micros(1000)?,
        LogicalTypeId::TimestampSec => in_micros(MICROS_PER_SEC)?,
        LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs => stamp.div_euclid(1000),
        _ => return Ok(None),
    };
    // ICU's `ICUStrftime`: one with a time zone in the session's, with its offset and name
    let zoned = matches!(ty, LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs);
    let zone = zoned.then(crate::function::icu::current).flatten();
    let offset = zone.as_ref().map_or(0, |zone| zone.offset_at(micros));
    let name = zone.as_ref().map_or("UTC", |zone| zone.name.as_str());
    let zone = zoned.then_some((offset, name));
    // the nanoseconds past the microsecond go to `%n`
    let (days, time, nanos) = if matches!(ty, LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs) {
        let local = stamp.saturating_add(i64::from(offset) * 1_000_000_000);
        let time = local.rem_euclid(NANOS_PER_DAY);
        (local.div_euclid(NANOS_PER_DAY), time / 1000, time % 1000)
    } else {
        let local = micros.saturating_add(i64::from(offset) * MICROS_PER_SEC);
        (local.div_euclid(MICROS_PER_DAY), local.rem_euclid(MICROS_PER_DAY), 0)
    };
    strftime_in_zone(format, days as i32, time, nanos, zone).map(Some)
}

/// `StrfTimeFormat` of a local time, with the offset and the name of its zone for `%z` and `%Z`, if it has one.
fn strftime_in_zone(format: &str, days: i32, time: i64, nanos: i64, zone: Option<(i32, &str)>) -> Result<String> {
    let (offset, name) = zone.unwrap_or((0, ""));
    format_one(format, days, time, nanos, offset, name)
}

/// The texts of `count` dates or timestamps in `format`, as strftime gives them.
pub(crate) fn strftime_column(value: &Vector, format: &str, count: usize) -> Result<Vector> {
    let format = Vector::constant(&Value::varchar(format));
    let mut result = Vector::new(LogicalType::VARCHAR, 0);
    strftime_vector(value, &format, count, &mut result)?;
    Ok(result)
}

pub(super) fn strftime(args: &DataChunk, result: &mut Vector) -> Result<()> {
    // both orders of the arguments are spelled the same
    let (value, format) = if args.columns()[0].logical_type().id() == LogicalTypeId::Varchar {
        (&args.columns()[1], &args.columns()[0])
    } else {
        (&args.columns()[0], &args.columns()[1])
    };
    strftime_vector(value, format, args.len(), result)
}

fn strftime_vector(value: &Vector, format: &Vector, count: usize, result: &mut Vector) -> Result<()> {
    if let Some(zone) = icu_zone(value.logical_type()) {
        return super::icu::functions::strftime(&zone, value, format, result, count);
    }
    let constant = value.vector_type() == VectorType::Constant;
    let values = value.to_unified(if constant { 1 } else { count });
    let at = |row: usize| values.is_valid(row).then(|| values.sel.get(row));
    let id = value.logical_type().id();
    if id == LogicalTypeId::Date {
        let days = values.data::<i32>();
        return format_rows(format, constant, count, "", result, |row| {
            Ok(at(row).map(|at| match Date(days[at]) {
                date if date.is_finite() => Stamp::Finite {
                    days: date.0,
                    time: 0,
                    nanos: 0,
                    offset: 0,
                },
                date => Stamp::Infinite { positive: date.0 > 0 },
            }))
        });
    }
    let zone = match id {
        LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs => "UTC",
        _ => "",
    };
    let nanoseconds = matches!(id, LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs);
    let raw = values.data::<i64>();
    format_rows(format, constant, count, zone, result, |row| {
        Ok(at(row).map(|at| match finite_micros(id, raw[at]) {
            Some(micros) => Stamp::Finite {
                days: micros.div_euclid(MICROS_PER_DAY) as i32,
                time: micros.rem_euclid(MICROS_PER_DAY),
                nanos: if nanoseconds { raw[at].rem_euclid(1000) } else { 0 },
                offset: 0,
            },
            None => Stamp::Infinite { positive: raw[at] > 0 },
        }))
    })
}

/// `StrpTimeFormat::Parse` and `ParseResult::TryToTimestamp`.
pub(crate) fn strptime_micros(input: &str, format: &str) -> std::result::Result<i64, String> {
    let format = StrpFormat::new(format).map_err(|e| format!("Failed to parse format specifier {format}: {e}"))?;
    let mut error = ParseError::default();
    let parsed = format.parse(input, false, &mut error).ok_or(error.message)?;
    parsed.try_timestamp().ok_or_else(|| "Date out of range".to_string())
}

/// `StrpTimeFormat::Parse` with `strict`: a year of one digit is no year.
pub(crate) fn strptime_strict(input: &str, format: &str) -> bool {
    let Ok(format) = StrpFormat::new(format) else {
        return false;
    };
    format
        .parse(input, true, &mut ParseError::default())
        .and_then(|parsed| parsed.try_timestamp())
        .is_some()
}

fn formats_of(value: &Value) -> Result<Vec<StrpFormat>> {
    let texts = match value.data() {
        ValueData::List(items) => {
            if items.is_empty() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "strptime format list must not be empty",
                ));
            }
            items.iter().map(Value::try_to_string).collect::<Result<Vec<_>>>()?
        }
        _ => vec![value.try_to_string()?],
    };
    texts
        .iter()
        .map(|text| {
            StrpFormat::new(text).map_err(|e| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!("Failed to parse format specifier {text}: {e}"),
                )
            })
        })
        .collect()
}

/// `StrpTimeFunction::Bind`: a format with nanoseconds makes a TIMESTAMP_NS, one with a UTC offset
/// a TIMESTAMP WITH TIME ZONE.
pub(crate) fn strptime_return_type(format: &Value) -> Result<Option<LogicalType>> {
    if format.is_null() {
        return Ok(None);
    }
    let formats = formats_of(format)?;
    let nanos = formats.iter().any(|f| f.has(Spec::NanosecondPadded));
    // ICU's `StrpTimeBindFunction`: a time zone name makes a TIMESTAMPTZ too
    let icu = super::icu::current().is_some();
    let offset = formats
        .iter()
        .any(|f| f.has(Spec::UtcOffset) || (icu && f.has(Spec::TzName)));
    Ok(match (nanos, offset) {
        (true, true) => Some(LogicalType::new(LogicalTypeId::TimestampTzNs)),
        (true, false) => Some(LogicalType::new(LogicalTypeId::TimestampNs)),
        (false, true) => Some(LogicalType::new(LogicalTypeId::TimestampTz)),
        (false, false) => None,
    })
}

fn strptime_row(row: &[Value], strict: bool, ty: &LogicalType) -> Result<Value> {
    let input = row[0].try_to_string()?;
    let formats = formats_of(&row[1])?;
    let nanos = matches!(ty.id(), LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs);
    let mut error = ParseError::default();
    for format in &formats {
        let Some(parsed) = format.parse(&input, false, &mut error) else {
            continue;
        };
        let value = if strict {
            Some(if nanos {
                parsed.timestamp_ns().map_err(conversion)?
            } else {
                parsed.timestamp().map_err(|(_, message)| conversion(message))?
            })
        } else if nanos {
            parsed.try_timestamp_ns()
        } else {
            parsed.try_timestamp()
        };
        // ICU's `ToMicros`: without an offset, the local time is in the zone named, or else the session's
        let value = match (value, super::icu::current()) {
            (Some(local), Some(session))
                if matches!(ty.id(), LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs)
                    && !parsed.is_special()
                    && !format.has(Spec::UtcOffset) =>
            {
                let zone = match &parsed.tz {
                    Some(name) => match super::icu::find_zone(name) {
                        Ok(zone) => zone,
                        Err(e) if strict => return Err(e),
                        Err(_) => continue,
                    },
                    None => session,
                };
                let unit = if nanos {
                    pintaildb_common::types::NANOS_PER_MICRO
                } else {
                    1
                };
                let instant = zone
                    .instant(local.div_euclid(unit))
                    .and_then(|micros| micros.checked_mul(unit))
                    .and_then(|v| v.checked_add(local.rem_euclid(unit)))
                    .filter(|v| *v != i64::MAX && *v != -i64::MAX);
                match instant {
                    Some(instant) => Some(instant),
                    None if strict => {
                        return Err(Error::new(ErrorKind::Conversion, "ICU date overflows timestamp range"));
                    }
                    None => None,
                }
            }
            (value, _) => value,
        };
        if let Some(value) = value {
            return Value::new(ty.clone(), ValueData::Int64(value));
        }
    }
    if strict {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format_error(&input, &formats[0].text, &error),
        ));
    }
    Ok(Value::null(ty.clone()))
}

fn strptime(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| strptime_row(row, true, &ty))
}

fn try_strptime(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| strptime_row(row, false, &ty))
}

/// The function of its own that a `date_part` of `name` amounts to, if it has one. An unknown name
/// has none, so it fails where `date_part` would.
pub fn date_part_call_of(name: &str, value: BoundExpr) -> Option<BoundExpr> {
    let function = match DatePart::parse(name)? {
        DatePart::Year => "year",
        DatePart::Month => "month",
        DatePart::Day => "day",
        DatePart::Decade => "decade",
        DatePart::Century => "century",
        DatePart::Millennium => "millennium",
        DatePart::Quarter => "quarter",
        DatePart::Week => "week",
        DatePart::YearWeek => "yearweek",
        DatePart::Dow => "dayofweek",
        DatePart::IsoDow => "isodow",
        DatePart::Doy => "dayofyear",
        DatePart::Microseconds => "microsecond",
        DatePart::Milliseconds => "millisecond",
        DatePart::Second => "second",
        DatePart::Minute => "minute",
        DatePart::Hour => "hour",
        // `DatePartBind` (and ICU's `BindBinaryDatePart`) name the call after the unary function of every part
        // (`DatePartUnaryFunctionName`)
        DatePart::Epoch => "epoch",
        DatePart::Era => "era",
        DatePart::JulianDay => "julian",
        DatePart::IsoYear => "isoyear",
        DatePart::Timezone => "timezone",
        DatePart::TimezoneHour => "timezone_hour",
        DatePart::TimezoneMinute => "timezone_minute",
    };
    let set = BuiltinFunctions::get().scalar(function)?;
    let ty = value.return_type.clone();
    let call = bind_scalar_function(set, vec![value], false, &|_| None).ok()?;
    // without an overload for its type the value gets a cast, which date_part does not have and
    // which can change it: TIMESTAMP_NS rounds to microseconds
    match &call.kind {
        BoundExprKind::Function { children, .. } if children[0].return_type == ty => Some(call),
        _ => None,
    }
}

/// The arguments of a call in the order of the parameters: of `date_part(part, ts)` and `date_trunc(part,
/// timestamp)`, named arguments go to their parameters (`BindFunctionArguments`); the others, and every
/// argument of another function, are as written.
pub fn date_function_arguments<'a>(
    name: &str,
    args: &'a [pintaildb_parser::ast::FunctionArgument],
) -> Result<Vec<&'a pintaildb_parser::ast::Expr>> {
    if args.iter().all(|a| a.name.is_empty()) {
        return Ok(args.iter().map(|a| &a.expr).collect());
    }
    let lower = name.to_ascii_lowercase();
    let parameters: &[&str] = match lower.as_str() {
        "date_part" | "datepart" => &["part", "ts"],
        "date_trunc" | "datetrunc" => &["part", "timestamp"],
        // the other generic functions (`least`, `greatest`, `concat`, ...) take `*args`: a named argument
        // is one more positional one, as written
        _ => return Ok(args.iter().map(|a| &a.expr).collect()),
    };
    let mut ordered: Vec<Option<&pintaildb_parser::ast::Expr>> = vec![None; parameters.len().max(args.len())];
    for (next, arg) in args.iter().filter(|a| a.name.is_empty()).enumerate() {
        ordered[next] = Some(&arg.expr);
    }
    for arg in args.iter().filter(|a| !a.name.is_empty()) {
        let Some(at) = parameters.iter().position(|p| p.eq_ignore_ascii_case(&arg.name)) else {
            return Err(Error::new(
                ErrorKind::Binder,
                format!(
                    "No function matches the given name and argument types '{lower}'. You might need to add explicit \
                     type casts.\n\tHas no parameter named \"{}\"",
                    arg.name
                ),
            ));
        };
        if ordered[at].is_some() {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Duplicate parameter \"{}\"", arg.name),
            ));
        }
        ordered[at] = Some(&arg.expr);
    }
    ordered
        .into_iter()
        .map(|a| a.ok_or_else(|| Error::new(ErrorKind::Binder, format!("Missing parameter of {lower}"))))
        .collect()
}

/// Whether [`bind_date_function`] binds `name`.
pub fn is_date_function(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "date_part" | "datepart" | "date_trunc" | "datetrunc"
    )
}

/// `date_part` and `date_trunc`, whose return types follow from their first argument.
pub fn bind_date_function(name: &str, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let lower = name.to_ascii_lowercase();
    let [part, value] = children.as_slice() else {
        return Err(Error::new(
            ErrorKind::Binder,
            format!(
                "No function matches the given name and argument types '{lower}'. You might need to add explicit type casts."
            ),
        ));
    };
    if (lower == "date_part" || lower == "datepart") && part.return_type.id() == LogicalTypeId::List {
        return bind_struct_date_part(part, value);
    }
    let part = part.clone().cast_to(&LogicalType::VARCHAR, false);
    let constant = if part.is_foldable() {
        let specifier = evaluate_scalar(&part)?;
        if specifier.is_null() {
            None
        } else {
            let name = specifier.try_to_string()?;
            let part = parse_part(&name)?;
            if lower == "date_part" || lower == "datepart" {
                check_part_for_type(&name, part, &value.return_type)?;
            }
            Some(part)
        }
    } else {
        None
    };
    let truncates = lower == "date_trunc" || lower == "datetrunc";
    let id = value.return_type.id();
    let value = match id {
        // `date_trunc` has no overloads for these: they are cast, which rounds a TIMESTAMP_NS
        LogicalTypeId::TimestampSec | LogicalTypeId::TimestampMs | LogicalTypeId::TimestampNs if truncates => {
            value.clone().cast_to(&LogicalType::TIMESTAMP, false)
        }
        LogicalTypeId::Date
        | LogicalTypeId::Timestamp
        | LogicalTypeId::TimestampTz
        | LogicalTypeId::Time
        | LogicalTypeId::TimeTz
        | LogicalTypeId::TimeNs
        | LogicalTypeId::Interval
        | LogicalTypeId::TimestampSec
        | LogicalTypeId::TimestampMs
        | LogicalTypeId::TimestampNs
        | LogicalTypeId::TimestampTzNs => value.clone(),
        _ => value.clone().cast_to(&LogicalType::TIMESTAMP, false),
    };
    let args = vec![part, value];
    if lower == "date_part" || lower == "datepart" {
        // `DatePartBind` / `BindBinaryDatePart`: a part that is not constant gives DOUBLE, as epoch can
        // a NULL value is folded before the bind sees the part: the type is that of the function, DOUBLE
        let null_value = args[1].is_foldable()
            && crate::execution::expression_executor::try_evaluate_scalar(&args[1]).is_some_and(|v| v.is_null());
        let ty = match constant {
            _ if null_value => LogicalType::DOUBLE,
            Some(DatePart::Epoch | DatePart::JulianDay) | None => LogicalType::DOUBLE,
            Some(_) => LogicalType::BIGINT,
        };
        return Ok(bound_function("date_part", args, ty, date_part_call));
    }
    let ty = match args[1].return_type.id() {
        LogicalTypeId::Interval => LogicalType::INTERVAL,
        LogicalTypeId::TimestampTz => args[1].return_type.clone(),
        // ICU's `GetDateTruncFunction<timestamp_tz_ns_t>`
        LogicalTypeId::TimestampTzNs if super::icu::current().is_some() => LogicalType::new(LogicalTypeId::TimestampTz),
        _ => LogicalType::TIMESTAMP,
    };
    Ok(bound_function("date_trunc", args, ty, date_trunc))
}

/// `TimezoneOperator::Operation(interval_t, dtime_tz_t)`: the time at +00, moved by the interval, at that offset.
fn timezone_of_time_tz(args: &DataChunk, result: &mut Vector) -> Result<()> {
    const MAX_OFFSET: i64 = 16 * 60 * 60 - 1;
    strict_rows(args, result, |row| {
        let (ValueData::Interval(interval), ValueData::Int64(bits)) = (row[0].data(), row[1].data()) else {
            return Ok(Value::null(LogicalType::new(LogicalTypeId::TimeTz)));
        };
        let offset = interval.micros / MICROS_PER_SEC;
        if !(-MAX_OFFSET..=MAX_OFFSET).contains(&offset) {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                format!(
                    "Timezone offset out of range: {}",
                    Value::interval(*interval).try_to_string()?
                ),
            ));
        }
        let value = TimeTz(*bits as u64);
        let utc = (value.time().0 - i64::from(value.offset()) * MICROS_PER_SEC).rem_euclid(MICROS_PER_DAY);
        let time = (utc + interval.micros).rem_euclid(MICROS_PER_DAY);
        Ok(Value::time_tz(TimeTz::new(
            pintaildb_common::types::Time(time),
            offset as i32,
        )))
    })
}

pub fn date_functions() -> Vec<ScalarFunctionSet> {
    use LogicalType as L;
    let tz = L::new(LogicalTypeId::TimestampTz);
    let time_tz = L::new(LogicalTypeId::TimeTz);
    let v = L::VARCHAR;
    let i = L::BIGINT;
    let d = L::DOUBLE;
    let inputs = [L::DATE, L::TIMESTAMP, tz.clone(), L::TIME, time_tz.clone(), L::INTERVAL];
    let date_inputs = [L::DATE, L::TIMESTAMP, tz.clone()];
    let mut sets = Vec::new();
    let mut add = |name: &str, overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)>| {
        let mut set = ScalarFunctionSet::new(name);
        for (arguments, return_type, callback) in overloads {
            set.add(ScalarFunction::new(name, arguments, return_type, callback));
        }
        sets.push(set);
    };
    let parts: &[(&str, ScalarCallback, LogicalType)] = &[
        ("year", year, i.clone()),
        ("month", month, i.clone()),
        ("day", day, i.clone()),
        ("dayofmonth", day, i.clone()),
        ("decade", decade, i.clone()),
        ("century", century, i.clone()),
        ("millennium", millennium, i.clone()),
        ("quarter", quarter, i.clone()),
        ("dayofweek", dayofweek, i.clone()),
        ("weekday", dayofweek, i.clone()),
        ("isodow", isodow, i.clone()),
        ("dayofyear", dayofyear, i.clone()),
        ("week", week, i.clone()),
        ("weekofyear", week, i.clone()),
        ("yearweek", yearweek, i.clone()),
        ("isoyear", isoyear, i.clone()),
        ("era", era, i.clone()),
        ("hour", hour, i.clone()),
        ("minute", minute, i.clone()),
        ("second", second, i.clone()),
        ("millisecond", millisecond, i.clone()),
        ("microsecond", microsecond, i.clone()),
        ("nanosecond", nanosecond, i.clone()),
        ("timezone", timezone, i.clone()),
        ("timezone_hour", timezone_hour, i.clone()),
        ("timezone_minute", timezone_minute, i.clone()),
        ("epoch", epoch, d.clone()),
        ("julian", julian, d.clone()),
    ];
    // `GetTimePartFunction`: the parts of a time of day take a TIME_NS too
    let time_parts = [
        "hour",
        "minute",
        "second",
        "millisecond",
        "microsecond",
        "nanosecond",
        "epoch",
        "timezone",
        "timezone_hour",
        "timezone_minute",
    ];
    for (name, callback, ty) in parts {
        // `GetGenericDatePartFunction`: the parts of a date take no time of day
        let mut overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)> = inputs
            .iter()
            .filter(|input| {
                time_parts.contains(name) || !matches!(input.id(), LogicalTypeId::Time | LogicalTypeId::TimeTz)
            })
            .map(|input| (vec![input.clone()], ty.clone(), *callback))
            .collect();
        // of its own, as a cast to TIMESTAMP rounds the last nanoseconds of a day into the next
        overloads.push((vec![L::new(LogicalTypeId::TimestampNs)], ty.clone(), *callback));
        if time_parts.contains(name) {
            overloads.push((vec![L::new(LogicalTypeId::TimeNs)], ty.clone(), *callback));
        }
        // PG also defines timezone(INTERVAL, TIME_TZ) => TIME_TZ
        if *name == "timezone" {
            overloads.push((vec![L::INTERVAL, time_tz.clone()], time_tz.clone(), timezone_of_time_tz));
        }
        add(name, overloads);
    }
    let mut epoch_overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)> = date_inputs
        .iter()
        .map(|input| (vec![input.clone()], i.clone(), epoch_ms as ScalarCallback))
        .collect();
    epoch_overloads.push((vec![L::new(LogicalTypeId::TimestampNs)], i.clone(), epoch_ms));
    epoch_overloads.push((vec![i.clone()], L::TIMESTAMP, epoch_ms_to_timestamp));
    // `GetTimePartFunction`: INTERVAL and TIME too
    for ty in [L::INTERVAL, L::TIME, L::new(LogicalTypeId::TimeNs), time_tz.clone()] {
        epoch_overloads.push((vec![ty], i.clone(), epoch_ms_of_interval));
    }
    add("epoch_ms", epoch_overloads);
    for (name, callback, of_interval) in [
        (
            "epoch_us",
            epoch_us as ScalarCallback,
            epoch_us_of_interval as ScalarCallback,
        ),
        ("epoch_ns", epoch_ns, epoch_ns_of_interval),
    ] {
        let mut overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)> = date_inputs
            .iter()
            .map(|input| (vec![input.clone()], i.clone(), callback))
            .collect();
        overloads.push((vec![L::new(LogicalTypeId::TimestampNs)], i.clone(), callback));
        if name == "epoch_ns" {
            overloads.push((vec![L::new(LogicalTypeId::TimestampTzNs)], i.clone(), callback));
        }
        for ty in [L::INTERVAL, L::TIME, L::new(LogicalTypeId::TimeNs), time_tz.clone()] {
            overloads.push((vec![ty], i.clone(), of_interval));
        }
        add(name, overloads);
    }
    for (name, callback, ty) in [
        ("last_day", last_day as ScalarCallback, L::DATE),
        ("monthname", monthname, v.clone()),
        ("dayname", dayname, v.clone()),
    ] {
        add(
            name,
            date_inputs
                .iter()
                .map(|input| (vec![input.clone()], ty.clone(), callback))
                .collect(),
        );
    }
    for (names, callback) in [
        (["date_diff", "datediff"], date_diff as ScalarCallback),
        (["date_sub", "datesub"], date_sub),
    ] {
        for name in names {
            let mut overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)> = date_inputs
                .iter()
                .map(|input| (vec![v.clone(), input.clone(), input.clone()], i.clone(), callback))
                .collect();
            overloads.push((vec![v.clone(), L::TIME, L::TIME], i.clone(), callback));
            add(name, overloads);
        }
    }
    add(
        "age",
        vec![
            (vec![L::TIMESTAMP, L::TIMESTAMP], L::INTERVAL, age as ScalarCallback),
            (vec![L::TIMESTAMP], L::INTERVAL, age_from_today),
            (vec![tz.clone(), tz.clone()], L::INTERVAL, age),
        ],
    );
    add(
        "make_date",
        vec![
            (
                vec![i.clone(), i.clone(), i.clone()],
                L::DATE,
                make_date as ScalarCallback,
            ),
            (vec![L::INTEGER], L::DATE, make_date_from_epoch),
            (
                vec![L::struct_type(vec![
                    ("year".to_string(), i.clone()),
                    ("month".to_string(), i.clone()),
                    ("day".to_string(), i.clone()),
                ])],
                L::DATE,
                make_date_from_struct,
            ),
        ],
    );
    add(
        "make_time",
        vec![(
            vec![i.clone(), i.clone(), d.clone()],
            L::TIME,
            make_time as ScalarCallback,
        )],
    );
    add(
        "make_timestamp",
        vec![
            (
                vec![i.clone(), i.clone(), i.clone(), i.clone(), i.clone(), d.clone()],
                L::TIMESTAMP,
                make_timestamp as ScalarCallback,
            ),
            (vec![i.clone()], L::TIMESTAMP, make_timestamp),
        ],
    );
    // `MakeTimestampMsFun`: `EpochMillisOperator::Inverse`
    add(
        "make_timestamp_ms",
        vec![(vec![L::BIGINT], L::TIMESTAMP, epoch_ms_to_timestamp as ScalarCallback)],
    );
    add(
        "make_timestamp_ns",
        vec![(
            vec![L::BIGINT],
            L::new(LogicalTypeId::TimestampNs),
            make_timestamp_ns as ScalarCallback,
        )],
    );
    add(
        "to_timestamp",
        vec![(vec![d.clone()], tz.clone(), to_timestamp as ScalarCallback)],
    );
    for name in [
        "now",
        "get_current_timestamp",
        "transaction_timestamp",
        "current_timestamp",
    ] {
        add(name, vec![(vec![], tz.clone(), now as ScalarCallback)]);
    }
    for name in ["current_date", "today"] {
        add(name, vec![(vec![], L::DATE, current_date as ScalarCallback)]);
    }
    for (name, callback) in [
        ("to_years", to_years as ScalarCallback),
        ("to_quarters", to_quarters),
        ("to_months", to_months),
        ("to_decades", to_decades),
        ("to_centuries", to_centuries),
        ("to_millennia", to_millennia),
        ("to_weeks", to_weeks),
        ("to_days", to_days),
        ("to_hours", to_hours),
        ("to_minutes", to_minutes),
        ("to_microseconds", to_microseconds),
    ] {
        add(name, vec![(vec![i.clone()], L::INTERVAL, callback)]);
    }
    add(
        "to_seconds",
        vec![(vec![d.clone()], L::INTERVAL, to_seconds as ScalarCallback)],
    );
    add(
        "to_milliseconds",
        vec![(vec![d.clone()], L::INTERVAL, to_milliseconds as ScalarCallback)],
    );
    let mut format_overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)> = Vec::new();
    for input in [
        L::DATE,
        L::TIMESTAMP,
        L::new(LogicalTypeId::TimestampNs),
        tz.clone(),
        L::new(LogicalTypeId::TimestampTzNs),
    ] {
        format_overloads.push((vec![input.clone(), v.clone()], v.clone(), strftime as ScalarCallback));
        format_overloads.push((vec![v.clone(), input], v.clone(), strftime));
    }
    add("strftime", format_overloads);
    let formats = L::list(L::VARCHAR);
    add(
        "strptime",
        vec![
            (vec![v.clone(), v.clone()], L::TIMESTAMP, strptime as ScalarCallback),
            (vec![v.clone(), formats.clone()], L::TIMESTAMP, strptime),
        ],
    );
    add(
        "try_strptime",
        vec![
            (vec![v.clone(), v.clone()], L::TIMESTAMP, try_strptime as ScalarCallback),
            (vec![v.clone(), formats], L::TIMESTAMP, try_strptime),
        ],
    );
    let ts = L::TIMESTAMP;
    let ts_ns = L::new(LogicalTypeId::TimestampNs);
    let ts_s = L::new(LogicalTypeId::TimestampSec);
    let ts_ms = L::new(LogicalTypeId::TimestampMs);
    let time_tz = LogicalType::new(LogicalTypeId::TimeTz);
    add(
        "+",
        vec![
            (vec![L::DATE, L::INTEGER], L::DATE, date_plus_integer as ScalarCallback),
            (vec![L::INTEGER, L::DATE], L::DATE, integer_plus_date),
            (vec![L::DATE, L::INTERVAL], ts.clone(), moment_plus_interval),
            (vec![L::INTERVAL, L::DATE], ts.clone(), interval_plus_moment),
            (vec![ts.clone(), L::INTERVAL], ts.clone(), moment_plus_interval),
            (vec![L::INTERVAL, ts.clone()], ts.clone(), interval_plus_moment),
            (vec![ts_s.clone(), L::INTERVAL], ts.clone(), moment_plus_interval),
            (vec![L::INTERVAL, ts_s.clone()], ts.clone(), interval_plus_moment),
            (vec![ts_ms.clone(), L::INTERVAL], ts.clone(), moment_plus_interval),
            (vec![L::INTERVAL, ts_ms.clone()], ts.clone(), interval_plus_moment),
            (vec![ts_ns.clone(), L::INTERVAL], ts_ns.clone(), moment_plus_interval),
            (vec![L::INTERVAL, ts_ns.clone()], ts_ns.clone(), interval_plus_moment),
            (vec![tz.clone(), L::INTERVAL], tz.clone(), moment_plus_interval),
            (vec![L::INTERVAL, tz.clone()], tz.clone(), interval_plus_moment),
            (vec![L::TIME, L::INTERVAL], L::TIME, moment_plus_interval),
            (vec![L::INTERVAL, L::TIME], L::TIME, interval_plus_moment),
            (vec![L::INTERVAL, L::INTERVAL], L::INTERVAL, interval_plus_interval),
            (vec![L::DATE, L::TIME], ts.clone(), date_plus_time),
            (vec![L::TIME, L::DATE], ts.clone(), time_plus_date),
            (
                vec![time_tz.clone(), L::INTERVAL],
                time_tz.clone(),
                moment_plus_interval,
            ),
            (
                vec![L::INTERVAL, time_tz.clone()],
                time_tz.clone(),
                interval_plus_moment,
            ),
            (vec![L::DATE, time_tz.clone()], tz.clone(), date_plus_time_tz),
            (vec![time_tz.clone(), L::DATE], tz.clone(), time_tz_plus_date),
        ],
    );
    add(
        "-",
        vec![
            (vec![L::DATE, L::DATE], i.clone(), date_minus_date as ScalarCallback),
            (vec![L::DATE, L::INTEGER], L::DATE, date_minus_integer),
            (vec![L::DATE, L::INTERVAL], ts.clone(), moment_minus_interval),
            (vec![ts.clone(), L::INTERVAL], ts.clone(), moment_minus_interval),
            (vec![ts_s.clone(), L::INTERVAL], ts.clone(), moment_minus_interval),
            (vec![ts_ms.clone(), L::INTERVAL], ts.clone(), moment_minus_interval),
            (vec![ts_ns.clone(), L::INTERVAL], ts_ns.clone(), moment_minus_interval),
            (vec![tz.clone(), L::INTERVAL], tz.clone(), moment_minus_interval),
            (vec![L::TIME, L::INTERVAL], L::TIME, moment_minus_interval),
            (
                vec![time_tz.clone(), L::INTERVAL],
                time_tz.clone(),
                moment_minus_interval,
            ),
            (vec![L::INTERVAL, L::INTERVAL], L::INTERVAL, interval_minus_interval),
            (vec![ts.clone(), ts.clone()], L::INTERVAL, timestamp_minus_timestamp),
            (vec![tz.clone(), tz.clone()], L::INTERVAL, timestamp_minus_timestamp),
        ],
    );
    add(
        "*",
        vec![
            (
                vec![L::INTERVAL, i.clone()],
                L::INTERVAL,
                interval_times_bigint as ScalarCallback,
            ),
            (vec![i.clone(), L::INTERVAL], L::INTERVAL, bigint_times_interval),
            (vec![L::INTERVAL, d.clone()], L::INTERVAL, interval_times_double),
            (vec![d.clone(), L::INTERVAL], L::INTERVAL, double_times_interval),
        ],
    );
    add(
        "/",
        vec![(
            vec![L::INTERVAL, d.clone()],
            L::INTERVAL,
            interval_divided as ScalarCallback,
        )],
    );
    sets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_of_time_are_the_rounded_down_ones() {
        fn check<const UNIT: i64, const PER: i64>(micros: i64) {
            let expected = micros.div_euclid(UNIT).rem_euclid(PER);
            assert_eq!(unit_of_time::<UNIT, PER>(micros), expected, "{micros}");
        }
        let all = |micros| {
            check::<MICROS_PER_HOUR, 24>(micros);
            check::<MICROS_PER_MINUTE, 60>(micros);
            check::<MICROS_PER_SEC, 60>(micros);
        };
        for edge in [
            i64::MIN,
            -MICROS_PER_DAY,
            -MICROS_PER_HOUR,
            0,
            MICROS_PER_HOUR,
            MICROS_PER_DAY,
            i64::MAX,
        ] {
            (-2..=2).for_each(|by| all(edge.saturating_add(by)));
        }
        let mut random = 7u64;
        for _ in 0..20_000 {
            random = random.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            let micros = random as i64;
            // anywhere, near the epoch, and at and just before the start of an hour
            let hour = micros / MICROS_PER_HOUR * MICROS_PER_HOUR;
            [micros, micros >> 12, hour, hour.saturating_sub(1)]
                .into_iter()
                .for_each(all);
        }
    }
}
