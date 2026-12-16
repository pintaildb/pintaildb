//! PintailDB values in the Postgres formats of their types, text and binary: dates, times, timestamps, intervals,
//! numerics and UUIDs. Postgres counts dates and timestamps from 2000-01-01 and prints them its own way (`BC`, not
//! `(BC)`; intervals as `1 year 2 mons`), so these are written here from the typed values, not from PintailDB's text.

use bytes::{BufMut, BytesMut};
use pgwire::api::Type;
use pgwire::types::ToSqlText;
use pgwire::types::format::FormatOptions;
use postgres_types::{IsNull, ToSql, to_sql_checked};
use std::error::Error;
use std::fmt::Write;

/// Days from 1970-01-01 (PintailDB's epoch) to 2000-01-01 (Postgres's).
const EPOCH_DAYS: i32 = 10_957;
const EPOCH_MICROS: i64 = EPOCH_DAYS as i64 * MICROS_PER_DAY;
const MICROS_PER_DAY: i64 = 86_400_000_000;

type BoxError = Box<dyn Error + Sync + Send>;

/// One value of a column whose Postgres type PintailDB has no Rust type for, ready for either format.
#[derive(Debug, Clone, Copy)]
pub enum Cell {
    /// days since 1970-01-01; `i32::MAX` and `-i32::MAX` are ±infinity
    Date(i32),
    /// microseconds since midnight
    Time(i64),
    /// microseconds since 1970-01-01; `i64::MAX` and `-i64::MAX` are ±infinity
    Timestamp(i64),
    /// a timestamp in UTC
    TimestampTz(i64),
    Interval {
        months: i32,
        days: i32,
        micros: i64,
    },
    /// an unscaled integer and its scale, as NUMERIC
    Numeric {
        unscaled: i128,
        scale: u8,
    },
    /// an unsigned integer too large for i128 (UHUGEINT), as NUMERIC
    BigNumeric(u128),
    /// the 16 bytes of the UUID
    Uuid(u128),
}

impl ToSql for Cell {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError> {
        match *self {
            Cell::Date(days) => out.put_i32(match days {
                i32::MAX => i32::MAX,
                d if d == -i32::MAX => i32::MIN,
                d => d - EPOCH_DAYS,
            }),
            Cell::Time(micros) => out.put_i64(micros),
            Cell::Timestamp(micros) | Cell::TimestampTz(micros) => out.put_i64(match micros {
                i64::MAX => i64::MAX,
                m if m == -i64::MAX => i64::MIN,
                m => m - EPOCH_MICROS,
            }),
            Cell::Interval { months, days, micros } => {
                out.put_i64(micros);
                out.put_i32(days);
                out.put_i32(months);
            }
            Cell::Numeric { unscaled, scale } => numeric_binary(unscaled < 0, unscaled.unsigned_abs(), scale, out),
            Cell::BigNumeric(value) => numeric_binary(false, value, 0, out),
            Cell::Uuid(bytes) => out.put_u128(bytes),
        }
        Ok(IsNull::No)
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

impl ToSqlText for Cell {
    fn to_sql_text(&self, _ty: &Type, out: &mut BytesMut, _options: &FormatOptions) -> Result<IsNull, BoxError> {
        out.put_slice(self.text().as_bytes());
        Ok(IsNull::No)
    }
}

impl Cell {
    /// The value as Postgres prints it (`DateStyle = ISO`, `IntervalStyle = postgres`, UTC).
    pub fn text(&self) -> String {
        let mut text = String::new();
        match *self {
            Cell::Date(days) => match days {
                i32::MAX => text.push_str("infinity"),
                d if d == -i32::MAX => text.push_str("-infinity"),
                d => {
                    let bc = write_date(&mut text, d);
                    if bc {
                        text.push_str(" BC");
                    }
                }
            },
            Cell::Time(micros) => write_time(&mut text, micros),
            Cell::Timestamp(micros) | Cell::TimestampTz(micros) => match micros {
                i64::MAX => text.push_str("infinity"),
                m if m == -i64::MAX => text.push_str("-infinity"),
                m => {
                    let bc = write_date(&mut text, m.div_euclid(MICROS_PER_DAY) as i32);
                    text.push(' ');
                    write_time(&mut text, m.rem_euclid(MICROS_PER_DAY));
                    if matches!(self, Cell::TimestampTz(_)) {
                        text.push_str("+00");
                    }
                    if bc {
                        text.push_str(" BC");
                    }
                }
            },
            Cell::Interval { months, days, micros } => write_interval(&mut text, months, days, micros),
            Cell::Numeric { unscaled, scale } => {
                if unscaled < 0 {
                    text.push('-');
                }
                write_scaled(&mut text, unscaled.unsigned_abs(), scale);
            }
            Cell::BigNumeric(value) => {
                let _ = write!(text, "{value}");
            }
            Cell::Uuid(bytes) => {
                let hex = format!("{bytes:032x}");
                let _ = write!(
                    text,
                    "{}-{}-{}-{}-{}",
                    &hex[..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..]
                );
            }
        }
        text
    }
}

/// `(year, month, day)` of the proleptic Gregorian date `days` after 1970-01-01, year 0 being 1 BC.
pub fn civil(days: i32) -> (i64, u32, u32) {
    let z = i64::from(days) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// Writes `YYYY-MM-DD`; tells whether the year is BC, which Postgres writes after the value.
fn write_date(text: &mut String, days: i32) -> bool {
    let (year, month, day) = civil(days);
    let bc = year <= 0;
    let year = if bc { 1 - year } else { year };
    let _ = write!(text, "{year:04}-{month:02}-{day:02}");
    bc
}

/// `HH:MM:SS`, and the microseconds without their trailing zeros if there are any.
fn write_time(text: &mut String, micros: i64) {
    let seconds = micros.div_euclid(1_000_000);
    let fraction = micros.rem_euclid(1_000_000);
    let _ = write!(
        text,
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    write_fraction(text, fraction as u64);
}

fn write_fraction(text: &mut String, micros: u64) {
    if micros > 0 {
        let digits = format!("{micros:06}");
        text.push('.');
        text.push_str(digits.trim_end_matches('0'));
    }
}

/// `IntervalStyle = postgres` (`EncodeInterval`): `1 year 2 mons -3 days +04:05:06.5`. A field after a negative one
/// shows its `+`.
fn write_interval(text: &mut String, months: i32, days: i32, micros: i64) {
    let mut negative_before = false;
    let mut field = |text: &mut String, value: i64, unit: &str| {
        if value == 0 {
            return;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        let plus = if negative_before && value > 0 { "+" } else { "" };
        let plural = if value == 1 { "" } else { "s" };
        let _ = write!(text, "{plus}{value} {unit}{plural}");
        negative_before |= value < 0;
    };
    field(text, i64::from(months / 12), "year");
    field(text, i64::from(months % 12), "mon");
    field(text, i64::from(days), "day");
    if micros != 0 || text.is_empty() {
        if !text.is_empty() {
            text.push(' ');
        }
        let sign = if micros < 0 {
            "-"
        } else if negative_before {
            "+"
        } else {
            ""
        };
        let magnitude = micros.unsigned_abs();
        let seconds = magnitude / 1_000_000;
        let _ = write!(
            text,
            "{sign}{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        );
        write_fraction(text, magnitude % 1_000_000);
    }
}

/// `value` with `scale` digits after the point.
fn write_scaled(text: &mut String, value: u128, scale: u8) {
    let digits = value.to_string();
    let scale = usize::from(scale);
    if scale == 0 {
        text.push_str(&digits);
        return;
    }
    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (whole, fraction) = padded.split_at(padded.len() - scale);
    text.push_str(whole);
    text.push('.');
    text.push_str(fraction);
}

/// NUMERIC's binary form: digit count, weight, sign and display scale, then base-10000 digits from the most
/// significant, without the leading and trailing zero digits.
fn numeric_binary(negative: bool, value: u128, scale: u8, out: &mut BytesMut) {
    let scale_digits = u32::from(scale);
    let pow = 10u128.pow(scale_digits);
    let (whole, fraction) = (value / pow, value % pow);
    // the integer part, base 10000 from the least significant digit
    let mut whole_groups = Vec::new();
    let mut rest = whole;
    while rest > 0 {
        whole_groups.push((rest % 10_000) as i16);
        rest /= 10_000;
    }
    whole_groups.reverse();
    // the fraction, padded on the right to whole base-10000 digits
    let fraction_len = scale_digits.div_ceil(4);
    let mut padded = fraction * 10u128.pow(fraction_len * 4 - scale_digits);
    let mut fraction_groups = vec![0i16; fraction_len as usize];
    for group in fraction_groups.iter_mut().rev() {
        *group = (padded % 10_000) as i16;
        padded /= 10_000;
    }
    let mut weight = whole_groups.len() as i16 - 1;
    let mut digits: Vec<i16> = whole_groups.into_iter().chain(fraction_groups).collect();
    while digits.first() == Some(&0) {
        digits.remove(0);
        weight -= 1;
    }
    while digits.last() == Some(&0) {
        digits.pop();
    }
    if digits.is_empty() {
        weight = 0;
    }
    out.put_i16(digits.len() as i16);
    out.put_i16(weight);
    out.put_u16(if negative && !digits.is_empty() { 0x4000 } else { 0 });
    out.put_i16(i16::from(scale));
    for digit in digits {
        out.put_i16(digit);
    }
}

/// The text of a binary NUMERIC parameter, which PintailDB casts to the parameter's type.
pub fn numeric_text(bytes: &[u8]) -> Result<String, String> {
    let read = |at: usize| -> Result<i16, String> {
        bytes
            .get(at..at + 2)
            .map(|b| i16::from_be_bytes([b[0], b[1]]))
            .ok_or_else(|| "a binary NUMERIC is too short".to_string())
    };
    let count = read(0)?;
    let weight = read(2)?;
    let sign = read(4)? as u16;
    let scale = read(6)?.max(0) as usize;
    match sign {
        0xC000 => return Ok("NaN".into()),
        0xD000 => return Ok("Infinity".into()),
        0xF000 => return Ok("-Infinity".into()),
        _ => {}
    }
    let digits: Vec<i16> = (0..count.max(0) as usize)
        .map(|i| read(8 + 2 * i))
        .collect::<Result<_, _>>()?;
    let mut text = String::new();
    if sign == 0x4000 {
        text.push('-');
    }
    // the integer part: digits of weight 0 and up
    if weight < 0 {
        text.push('0');
    } else {
        for position in 0..=weight as usize {
            let digit = digits.get(position).copied().unwrap_or(0);
            if position == 0 {
                let _ = write!(text, "{digit}");
            } else {
                let _ = write!(text, "{digit:04}");
            }
        }
    }
    if scale > 0 {
        let mut fraction = String::new();
        let mut position = i32::from(weight) + 1;
        while fraction.len() < scale {
            let digit = if position < 0 {
                0
            } else {
                digits.get(position as usize).copied().unwrap_or(0)
            };
            let _ = write!(fraction, "{digit:04}");
            position += 1;
        }
        fraction.truncate(scale);
        text.push('.');
        text.push_str(&fraction);
    }
    Ok(text)
}

/// Days since 1970-01-01 of a binary DATE.
pub fn date_from_binary(days: i32) -> i32 {
    match days {
        i32::MAX => i32::MAX,
        i32::MIN => -i32::MAX,
        d => d.saturating_add(EPOCH_DAYS),
    }
}

/// Microseconds since 1970-01-01 of a binary TIMESTAMP or TIMESTAMPTZ.
pub fn timestamp_from_binary(micros: i64) -> i64 {
    match micros {
        i64::MAX => i64::MAX,
        i64::MIN => -i64::MAX,
        m => m.saturating_add(EPOCH_MICROS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binary(cell: Cell) -> Vec<u8> {
        let mut out = BytesMut::new();
        cell.to_sql(&Type::TEXT, &mut out).unwrap();
        out.to_vec()
    }

    #[test]
    fn dates_and_timestamps_print_as_postgres_does() {
        assert_eq!(Cell::Date(19_730).text(), "2024-01-08");
        assert_eq!(Cell::Date(0).text(), "1970-01-01");
        // 44 BC is year -43
        assert_eq!(Cell::Date(-735_160).text(), "0044-03-15 BC");
        assert_eq!(Cell::Date(i32::MAX).text(), "infinity");
        assert_eq!(Cell::Timestamp(1_704_103_200_500_000).text(), "2024-01-01 10:00:00.5");
        assert_eq!(Cell::TimestampTz(-1).text(), "1969-12-31 23:59:59.999999+00");
        assert_eq!(Cell::Timestamp(-i64::MAX).text(), "-infinity");
        assert_eq!(Cell::Time(45_296_000_001).text(), "12:34:56.000001");
    }

    #[test]
    fn dates_and_timestamps_count_from_2000_in_binary() {
        assert_eq!(binary(Cell::Date(EPOCH_DAYS)), 0i32.to_be_bytes());
        assert_eq!(binary(Cell::Date(i32::MAX)), i32::MAX.to_be_bytes());
        assert_eq!(binary(Cell::Date(-i32::MAX)), i32::MIN.to_be_bytes());
        assert_eq!(binary(Cell::Timestamp(EPOCH_MICROS + 7)), 7i64.to_be_bytes());
        assert_eq!(date_from_binary(0), EPOCH_DAYS);
        assert_eq!(timestamp_from_binary(i64::MIN), -i64::MAX);
    }

    #[test]
    fn intervals_print_in_the_postgres_style() {
        let interval = |months, days, micros| Cell::Interval { months, days, micros }.text();
        assert_eq!(interval(14, 3, 14_706_000_000), "1 year 2 mons 3 days 04:05:06");
        assert_eq!(interval(0, 1, 0), "1 day");
        assert_eq!(interval(0, 0, 0), "00:00:00");
        assert_eq!(interval(0, -1, 7_200_000_000), "-1 days +02:00:00");
        assert_eq!(interval(-1, 0, -1_500_000), "-1 mons -00:00:01.5");
        assert_eq!(interval(12, 0, 0), "1 year");
    }

    #[test]
    fn numerics_print_and_encode() {
        let numeric = |unscaled, scale| Cell::Numeric { unscaled, scale };
        assert_eq!(numeric(12_345, 2).text(), "123.45");
        assert_eq!(numeric(-5, 3).text(), "-0.005");
        assert_eq!(numeric(0, 2).text(), "0.00");
        assert_eq!(Cell::BigNumeric(u128::MAX).text(), u128::MAX.to_string());
        // 123.45: two digits, 123 and 4500, weight 0, scale 2
        let bytes = binary(numeric(12_345, 2));
        assert_eq!(bytes, [0, 2, 0, 0, 0, 0, 0, 2, 0, 123, 0x11, 0x94]);
        for (unscaled, scale, text) in [
            (12_345i128, 2u8, "123.45"),
            (-5, 3, "-0.005"),
            (0, 2, "0.00"),
            (100_000_000, 0, "100000000"),
            (
                10_000_000_000_000_000_000_000_000_000_000_000_001,
                10,
                "1000000000000000000000000000.0000000001",
            ),
            (-1, 38, "-0.00000000000000000000000000000000000001"),
        ] {
            assert_eq!(numeric_text(&binary(numeric(unscaled, scale))).unwrap(), text);
        }
    }

    #[test]
    fn uuids_print_with_their_hyphens() {
        assert_eq!(
            Cell::Uuid(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef).text(),
            "01234567-89ab-cdef-0123-456789abcdef"
        );
        assert_eq!(binary(Cell::Uuid(1)).len(), 16);
    }
}
