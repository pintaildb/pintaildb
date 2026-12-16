// Ported from cpp-baseline/extension/icu/datetime/calendar.cpp @ rust-port-baseline

//! The calendars against the baseline binary: the SQL functions of the ICU extension are replayed on the port the
//! way icu-datepart.cpp, icu-datetrunc.cpp, icu-dateadd.cpp and icu-datesub.cpp drive the C++ calendars, and the
//! results compared with what the baseline returned for the same queries ([`super::baseline`]).

use super::Field::*;
use super::baseline::{BASELINES, Baseline, INSTANTS};
use super::{Calendar, Field, MONDAY, available_types, create};
use pintaildb_common::timezone::{CALENDARS, Zone, find_zone};
use std::sync::Arc;

fn zone(name: &str) -> Arc<Zone> {
    find_zone(name).unwrap()
}

/// A calendar of the kind set to an instant (`ICUDateFunc::SetTime`)
fn at(kind: &str, zone: &Arc<Zone>, millis: i64) -> Box<dyn Calendar> {
    let mut cal = create(kind, zone.clone()).unwrap();
    cal.set_time(millis);
    cal
}

/// `ICUDateFunc::ExtractField`
fn extract(cal: &mut dyn Calendar, field: Field) -> i64 {
    let value = cal.get(field);
    assert!(!cal.has_failed(), "{} failed to extract {field:?}", cal.kind());
    i64::from(value)
}

/// era, year, month, day, dayofyear, dayofweek, week, isoyear and last_day of icu-datepart.cpp
fn date_parts(kind: &str, zone: &Arc<Zone>, millis: i64) -> [i64; 9] {
    let part = |field: Field| extract(at(kind, zone, millis).as_mut(), field);
    let iso = |field: Field| {
        let mut cal = at(kind, zone, millis);
        cal.set_first_day_of_week(MONDAY);
        cal.set_minimal_days_in_first_week(4);
        extract(cal.as_mut(), field)
    };
    // `MakeLastDay`
    let last_day = {
        let mut cal = at(kind, zone, millis);
        cal.set(Millisecond, 0);
        cal.set(Second, 0);
        cal.set(Minute, 0);
        cal.set(HourOfDay, 0);
        let dd = cal.actual_maximum(Date);
        assert!(!cal.has_failed());
        cal.set(Date, dd);
        let mut ms = cal.time();
        ms += extract(cal.as_mut(), ZoneOffset);
        ms += extract(cal.as_mut(), DstOffset);
        ms / 1000 / 86400
    };
    [
        part(Era),
        part(Year),
        part(Month) + 1,
        part(Date),
        part(DayOfYear),
        part(DayOfWeek) - 1,
        iso(WeekOfYear),
        iso(YearWoy),
        last_day,
    ]
}

/// `ICUDateTrunc::TruncDay`
fn trunc_day(cal: &mut dyn Calendar) {
    cal.set(Millisecond, 0);
    cal.set(Second, 0);
    cal.set(Minute, 0);
    cal.set(HourOfDay, 0);
}

/// date_trunc of month, year, week, isoyear, decade and era (icu-datetrunc.cpp)
fn truncations(kind: &str, zone: &Arc<Zone>, millis: i64) -> [i64; 6] {
    let month = |cal: &mut dyn Calendar| {
        trunc_day(cal);
        cal.set(Date, 1);
    };
    let year = |cal: &mut dyn Calendar| {
        month(cal);
        cal.set(Month, 0);
    };
    let week = |cal: &mut dyn Calendar| {
        cal.set_first_day_of_week(MONDAY);
        cal.set_minimal_days_in_first_week(4);
        trunc_day(cal);
        cal.set(DayOfWeek, MONDAY);
    };
    let run = |f: &dyn Fn(&mut dyn Calendar)| {
        let mut cal = at(kind, zone, millis);
        f(cal.as_mut());
        let time = cal.time();
        assert!(!cal.has_failed());
        time
    };
    [
        run(&|c| month(c)),
        run(&|c| year(c)),
        run(&|c| week(c)),
        run(&|c| {
            week(c);
            c.set(WeekOfYear, 1);
        }),
        run(&|c| {
            year(c);
            let yyyy = extract(c, Year) as i32 / 10;
            c.set(Year, yyyy * 10);
        }),
        run(&|c| {
            year(c);
            let era = extract(c, Era) as i32;
            c.set(Year, 0);
            c.set(Era, era);
        }),
    ]
}

/// `ICUCalendarAdd::Operation` of a timestamp in whole milliseconds and an interval
fn add_interval(kind: &str, zone: &Arc<Zone>, millis: i64, months: i32, days: i32, micros: i64) -> i64 {
    let mut cal = at(kind, zone, millis);
    let mut h = micros / 1000;
    let ms = (h % 1000) as i32;
    h /= 1000;
    let s = (h % 60) as i32;
    h /= 60;
    let m = (h % 60) as i32;
    h /= 60;
    let hours = h as i32;
    if months < 0 || days < 0 || micros < 0 {
        cal.add(Millisecond, ms);
        cal.add(Second, s);
        cal.add(Minute, m);
        cal.add(Hour, hours);
        cal.add(Month, months);
        cal.add(Date, days);
    } else {
        cal.add(Month, months);
        cal.add(Date, days);
        cal.add(Hour, hours);
        cal.add(Minute, m);
        cal.add(Second, s);
        cal.add(Millisecond, ms);
    }
    let time = cal.time();
    assert!(!cal.has_failed());
    time
}

const HOUR_MICROS: i64 = 3_600_000_000;

fn check_fields(b: &Baseline) {
    let utc = zone("UTC");
    for (i, &t) in INSTANTS.iter().enumerate() {
        assert_eq!(date_parts(b.kind, &utc, t), b.fields[i], "{} fields at {t}", b.kind);
    }
}

fn check_truncations(b: &Baseline) {
    let utc = zone("UTC");
    for (i, &t) in INSTANTS.iter().enumerate() {
        assert_eq!(truncations(b.kind, &utc, t), b.trunc[i], "{} date_trunc at {t}", b.kind);
    }
}

fn check_additions(b: &Baseline) {
    let utc = zone("UTC");
    for (i, &t) in INSTANTS.iter().enumerate().filter(|_| !b.add.is_empty()) {
        let got = [
            add_interval(b.kind, &utc, t, 1, 0, 0),
            add_interval(b.kind, &utc, t, -1, 0, 0),
            add_interval(b.kind, &utc, t, 12, 0, 0),
            add_interval(b.kind, &utc, t, 1, 3, 4 * HOUR_MICROS),
            add_interval(b.kind, &utc, t, -13, -2, -60_000_000),
        ];
        assert_eq!(got, b.add[i], "{} + interval at {t}", b.kind);
    }
}

fn check_new_york(b: &Baseline) {
    let ny = zone("America/New_York");
    for &(t, expected) in b.new_york {
        let mut got = [0i64; 15];
        got[..9].copy_from_slice(&date_parts(b.kind, &ny, t));
        got[9..].copy_from_slice(&truncations(b.kind, &ny, t));
        assert_eq!(got, expected, "{} in New York at {t}", b.kind);
    }
}

/// `ICUDateFunc::SubtractField`, with the week parts set up as icu-datesub.cpp does
fn check_differences(b: &Baseline) {
    let utc = zone("UTC");
    let parts = [Month, Year, Date, WeekOfYear, YearWoy, Era, HourOfDay];
    for &(start, end, expected) in b.diff {
        for (field, expected) in parts.iter().zip(expected) {
            let mut cal = create(b.kind, utc.clone()).unwrap();
            if matches!(field, WeekOfYear | YearWoy) {
                cal.set_first_day_of_week(MONDAY);
                cal.set_minimal_days_in_first_week(4);
            }
            cal.set_time(start);
            let diff = cal.field_difference(end, *field);
            let got = (!cal.has_failed()).then_some(i64::from(diff));
            assert_eq!(got, expected, "{} date_sub {field:?} from {start} to {end}", b.kind);
        }
    }
}

fn baseline(kind: &str) -> &'static Baseline {
    BASELINES.iter().find(|b| b.kind == kind).unwrap()
}

fn check_all(kind: &str) {
    let b = baseline(kind);
    check_fields(b);
    check_truncations(b);
    check_additions(b);
    check_new_york(b);
    check_differences(b);
}

#[test]
fn types_agree() {
    assert_eq!(available_types(), CALENDARS);
    let utc = zone("UTC");
    for kind in available_types() {
        let cal = create(&kind.to_uppercase(), utc.clone()).unwrap();
        assert_eq!(cal.kind(), *kind);
        assert!(BASELINES.iter().any(|b| b.kind == *kind));
    }
    assert_eq!(create("", utc.clone()).unwrap().kind(), "gregorian");
    assert!(create("julian", utc).is_none());
}

#[test]
fn maxima() {
    let utc = zone("UTC");
    let mut cal = at("gregorian", &utc, 1_710_504_000_000);
    assert_eq!(cal.maximum(Month), 11);
    assert_eq!(cal.maximum(Date), 31);
    assert_eq!(cal.actual_maximum(Date), 31);
    assert_eq!(cal.actual_maximum(DayOfYear), 366);
    let cal = at("hebrew", &utc, 1_710_504_000_000);
    assert_eq!(cal.maximum(Month), 12);
    // the Heisei era ran from 1989 to 2019
    let mut cal = at("japanese", &utc, 700_000_000_000);
    assert_eq!(cal.get(Era), 235);
    assert_eq!(cal.actual_maximum(Year), 31);
    // a copy is independent of the original
    let mut copy = cal.copy();
    copy.add(Year, 1);
    assert_eq!(copy.get(Year), cal.get(Year) + 1);
}

macro_rules! calendar_tests {
    ($($name:ident => $kind:literal,)*) => {
        $(
            #[test]
            fn $name() {
                check_all($kind);
            }
        )*
    };
}

calendar_tests! {
    buddhist => "buddhist",
    chinese => "chinese",
    coptic => "coptic",
    dangi => "dangi",
    ethiopic => "ethiopic",
    ethiopic_amete_alem => "ethiopic-amete-alem",
    gregorian => "gregorian",
    hebrew => "hebrew",
    indian => "indian",
    islamic => "islamic",
    islamic_civil => "islamic-civil",
    islamic_rgsa => "islamic-rgsa",
    islamic_tbla => "islamic-tbla",
    islamic_umalqura => "islamic-umalqura",
    iso8601 => "iso8601",
    japanese => "japanese",
    persian => "persian",
    roc => "roc",
}
