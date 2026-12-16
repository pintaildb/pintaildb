// Ported from cpp-baseline/extension/icu/datetime/japanese.cpp and include/japanese.hpp @ rust-port-baseline

//! The Japanese calendar: the Gregorian calendar with the years counted from the start of the era of the reigning
//! emperor. Because the eras start part way through a year, the first and the last year of an era are shorter than
//! a whole year. (`JapaneseCalendar`, a [`GregorianKind::Japanese`](super::gregorian::GregorianKind) system.)

use super::Field::{self, *};
use super::field::{FieldCalendar, LimitType, now_millis, try_add};
use super::grego::time_to_fields;
use super::gregorian::{GregorianSystem, gregorian_limit};
use std::sync::OnceLock;

/// `JapaneseEra`: the Gregorian date that a Japanese era starts on (year, 1-based month, day)
type JapaneseEra = (i16, i8, i8);

/// `JAPANESE_ERAS`: the eras, in ascending order, from Taika to the current one, from the Unicode calendar data
#[rustfmt::skip]
const JAPANESE_ERAS: [JapaneseEra; 237] = [
    (645, 6, 19),   (650, 2, 15),   (672, 1, 1),    (686, 7, 20),   (701, 3, 21),   (704, 5, 10),   (708, 1, 11),
    (715, 9, 2),    (717, 11, 17),  (724, 2, 4),    (729, 8, 5),    (749, 4, 14),   (749, 7, 2),    (757, 8, 18),
    (765, 1, 7),    (767, 8, 16),   (770, 10, 1),   (781, 1, 1),    (782, 8, 19),   (806, 5, 18),   (810, 9, 19),
    (824, 1, 5),    (834, 1, 3),    (848, 6, 13),   (851, 4, 28),   (854, 11, 30),  (857, 2, 21),   (859, 4, 15),
    (877, 4, 16),   (885, 2, 21),   (889, 4, 27),   (898, 4, 26),   (901, 7, 15),   (923, 4, 11),   (931, 4, 26),
    (938, 5, 22),   (947, 4, 22),   (957, 10, 27),  (961, 2, 16),   (964, 7, 10),   (968, 8, 13),   (970, 3, 25),
    (973, 12, 20),  (976, 7, 13),   (978, 11, 29),  (983, 4, 15),   (985, 4, 27),   (987, 4, 5),    (989, 8, 8),
    (990, 11, 7),   (995, 2, 22),   (999, 1, 13),   (1004, 7, 20),  (1012, 12, 25), (1017, 4, 23),  (1021, 2, 2),
    (1024, 7, 13),  (1028, 7, 25),  (1037, 4, 21),  (1040, 11, 10), (1044, 11, 24), (1046, 4, 14),  (1053, 1, 11),
    (1058, 8, 29),  (1065, 8, 2),   (1069, 4, 13),  (1074, 8, 23),  (1077, 11, 17), (1081, 2, 10),  (1084, 2, 7),
    (1087, 4, 7),   (1094, 12, 15), (1096, 12, 17), (1097, 11, 21), (1099, 8, 28),  (1104, 2, 10),  (1106, 4, 9),
    (1108, 8, 3),   (1110, 7, 13),  (1113, 7, 13),  (1118, 4, 3),   (1120, 4, 10),  (1124, 4, 3),   (1126, 1, 22),
    (1131, 1, 29),  (1132, 8, 11),  (1135, 4, 27),  (1141, 7, 10),  (1142, 4, 28),  (1144, 2, 23),  (1145, 7, 22),
    (1151, 1, 26),  (1154, 10, 28), (1156, 4, 27),  (1159, 4, 20),  (1160, 1, 10),  (1161, 9, 4),   (1163, 3, 29),
    (1165, 6, 5),   (1166, 8, 27),  (1169, 4, 8),   (1171, 4, 21),  (1175, 7, 28),  (1177, 8, 4),   (1181, 7, 14),
    (1182, 5, 27),  (1184, 4, 16),  (1185, 8, 14),  (1190, 4, 11),  (1199, 4, 27),  (1201, 2, 13),  (1204, 2, 20),
    (1206, 4, 27),  (1207, 10, 25), (1211, 3, 9),   (1213, 12, 6),  (1219, 4, 12),  (1222, 4, 13),  (1224, 11, 20),
    (1225, 4, 20),  (1227, 12, 10), (1229, 3, 5),   (1232, 4, 2),   (1233, 4, 15),  (1234, 11, 5),  (1235, 9, 19),
    (1238, 11, 23), (1239, 2, 7),   (1240, 7, 16),  (1243, 2, 26),  (1247, 2, 28),  (1249, 3, 18),  (1256, 10, 5),
    (1257, 3, 14),  (1259, 3, 26),  (1260, 4, 13),  (1261, 2, 20),  (1264, 2, 28),  (1275, 4, 25),  (1278, 2, 29),
    (1288, 4, 28),  (1293, 8, 5),   (1299, 4, 25),  (1302, 11, 21), (1303, 8, 5),   (1306, 12, 14), (1308, 10, 9),
    (1311, 4, 28),  (1312, 3, 20),  (1317, 2, 3),   (1319, 4, 28),  (1321, 2, 23),  (1324, 12, 9),  (1326, 4, 26),
    (1329, 8, 29),  (1331, 8, 9),   (1334, 1, 29),  (1336, 2, 29),  (1340, 4, 28),  (1346, 12, 8),  (1370, 7, 24),
    (1372, 4, 1),   (1375, 5, 27),  (1379, 3, 22),  (1381, 2, 10),  (1384, 4, 28),  (1387, 8, 22),  (1387, 8, 23),
    (1389, 2, 9),   (1390, 3, 26),  (1394, 7, 5),   (1428, 4, 27),  (1429, 9, 5),   (1441, 2, 17),  (1444, 2, 5),
    (1449, 7, 28),  (1452, 7, 25),  (1455, 7, 25),  (1457, 9, 28),  (1460, 12, 21), (1466, 2, 28),  (1467, 3, 3),
    (1469, 4, 28),  (1487, 7, 29),  (1489, 8, 21),  (1492, 7, 19),  (1501, 2, 29),  (1504, 2, 30),  (1521, 8, 23),
    (1528, 8, 20),  (1532, 7, 29),  (1555, 10, 23), (1558, 2, 28),  (1570, 4, 23),  (1573, 7, 28),  (1592, 12, 8),
    (1596, 10, 27), (1615, 7, 13),  (1624, 2, 30),  (1644, 12, 16), (1648, 2, 15),  (1652, 9, 18),  (1655, 4, 13),
    (1658, 7, 23),  (1661, 4, 25),  (1673, 9, 21),  (1681, 9, 29),  (1684, 2, 21),  (1688, 9, 30),  (1704, 3, 13),
    (1711, 4, 25),  (1716, 6, 22),  (1736, 4, 28),  (1741, 2, 27),  (1744, 2, 21),  (1748, 7, 12),  (1751, 10, 27),
    (1764, 6, 2),   (1772, 11, 16), (1781, 4, 2),   (1789, 1, 25),  (1801, 2, 5),   (1804, 2, 11),  (1818, 4, 22),
    (1830, 12, 10), (1844, 12, 2),  (1848, 2, 28),  (1854, 11, 27), (1860, 3, 18),  (1861, 2, 19),  (1864, 2, 20),
    (1865, 4, 7),   (1868, 10, 23), (1912, 7, 30),  (1926, 12, 25), (1989, 1, 8),   (2019, 5, 1),
];

/// `JAPANESE_ERA_COUNT`
const JAPANESE_ERA_COUNT: usize = 237;

fn era_year(era: usize) -> i32 {
    i32::from(JAPANESE_ERAS[era].0)
}

/// `JapaneseCalendar::GetEra`: the era that the given Gregorian date (1-based month) falls in
pub(crate) fn get_era(year: i32, month: i32, day: i32) -> i32 {
    // the most recent era whose start does not lie after the date, searched from the end
    for i in (1..=JAPANESE_ERA_COUNT).rev() {
        let (ey, em, ed) = JAPANESE_ERAS[i - 1];
        let (ey, em, ed) = (i32::from(ey), i32::from(em), i32::from(ed));
        if year > ey || (year == ey && (month > em || (month == em && day >= ed))) {
            return (i - 1) as i32;
        }
    }
    0
}

/// `JapaneseCalendar::GetCurrentEra`: the era of the current date in the time zone of the host, which is what an
/// unset era defaults to
pub(crate) fn current_era() -> i32 {
    static CURRENT_ERA: OnceLock<i32> = OnceLock::new();
    *CURRENT_ERA.get_or_init(|| {
        let mut millis = now_millis();
        if let Ok(zone) = pintaildb_common::timezone::find_zone(&pintaildb_common::timezone::default_zone_name()) {
            let (raw, dst) = zone.offsets_millis(millis);
            millis += i64::from(raw + dst);
        }
        match time_to_fields(millis) {
            Some(f) => get_era(f.year, f.month + 1, f.dom),
            None => 0,
        }
    })
}

/// `JapaneseCalendar::InternalGetEra`: the era of the current fields, defaulting to the one in effect now
fn internal_get_era(cal: &FieldCalendar<GregorianSystem>) -> i32 {
    cal.internal_get_or(Era, current_era())
}

/// `JapaneseCalendar::HandleComputeFields`, after the Gregorian ones
pub(crate) fn compute_fields(cal: &mut FieldCalendar<GregorianSystem>) {
    let eyear = cal.internal_get(ExtendedYear);
    let era = get_era(eyear, cal.internal_get_month() + 1, cal.internal_get(Date));
    // the first year of an era is year one, not year zero
    cal.internal_set(Era, era);
    cal.internal_set(Year, eyear.wrapping_sub(era_year(era as usize) - 1));
}

/// `JapaneseCalendar::HandleGetExtendedYear`
pub(crate) fn extended_year(cal: &mut FieldCalendar<GregorianSystem>) -> i32 {
    // the extended year is a Gregorian year, defaulting to the start of the epoch
    if cal.newer_field(ExtendedYear, Year) == ExtendedYear && cal.newer_field(ExtendedYear, Era) == ExtendedYear {
        return cal.internal_get_or(ExtendedYear, super::grego::EPOCH_YEAR);
    }
    let era = internal_get_era(cal);
    if era < 0 || era as usize >= JAPANESE_ERA_COUNT {
        cal.fail();
        return 0;
    }
    match try_add(cal.internal_get_or(Year, 1), era_year(era as usize) - 1) {
        Some(year) => year,
        None => {
            cal.fail();
            0
        }
    }
}

/// `JapaneseCalendar::HandleGetLimit`
pub(crate) fn limit(field: Field, ty: LimitType) -> i32 {
    match field {
        Era => {
            if ty == LimitType::Minimum || ty == LimitType::GreatestMinimum {
                0
            } else {
                JAPANESE_ERA_COUNT as i32 - 1
            }
        }
        Year => match ty {
            LimitType::Minimum | LimitType::GreatestMinimum | LimitType::LeastMaximum => 1,
            LimitType::Maximum => gregorian_limit(Year, LimitType::Maximum) - era_year(current_era() as usize),
        },
        _ => gregorian_limit(field, ty),
    }
}

/// `JapaneseCalendar::GetDefaultMonthInYear`: in the first year of an era the year starts at the era
pub(crate) fn default_month_in_year(cal: &FieldCalendar<GregorianSystem>, eyear: i32) -> i32 {
    let era = internal_get_era(cal);
    if era < 0 || era as usize >= JAPANESE_ERA_COUNT {
        return 0;
    }
    if eyear == era_year(era as usize) {
        return i32::from(JAPANESE_ERAS[era as usize].1) - 1;
    }
    0
}

/// `JapaneseCalendar::GetDefaultDayInMonth`
pub(crate) fn default_day_in_month(cal: &FieldCalendar<GregorianSystem>, eyear: i32, month: i32) -> i32 {
    let era = internal_get_era(cal);
    if era < 0 || era as usize >= JAPANESE_ERA_COUNT {
        return 1;
    }
    let (y, m, d) = JAPANESE_ERAS[era as usize];
    if eyear == i32::from(y) && month == i32::from(m) - 1 {
        return i32::from(d);
    }
    1
}

/// `JapaneseCalendar::GetActualMaximum`
pub(crate) fn actual_maximum(cal: &mut FieldCalendar<GregorianSystem>, field: Field) -> i32 {
    if field != Year {
        return cal.base_get_actual_maximum(field);
    }
    let era = cal.get_impl(Era);
    if cal.has_failed_internal() {
        return 0;
    }
    // (an era below zero, which C++ indexes out of bounds with, is treated as the last era)
    if era < 0 || era as usize + 1 >= JAPANESE_ERA_COUNT {
        // the last era has no end
        return limit(Year, LimitType::Maximum);
    }
    let era = era as usize;
    let (next_year, next_month, next_day) = JAPANESE_ERAS[era + 1];
    let mut max_year = i32::from(next_year) - era_year(era) + 1;
    if next_month == 1 && next_day == 1 {
        // the next era starts on the first of January, so this one ends the year before
        max_year -= 1;
    }
    max_year
}
