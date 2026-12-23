// Ported from cpp-baseline/src/common/operator/string_cast.cpp, cast_helpers.hpp (DecimalToString) and
// types/blob.cpp (Blob::ToString) @ rust-port-baseline

pub use crate::fmt_float::{FloatFormat, FloatSpec, format_hex_float, format_with_spec};
use crate::fmt_float::{append_finite, format_finite};
use crate::types::{
    Date, Interval, MICROS_PER_HOUR, NANOS_PER_DAY, NANOS_PER_MICRO, Time, TimeTz, Timestamp, time_ns_to_string,
    timestamp_ns_to_string, timestamp_to_string,
};

/// Formats a DOUBLE like `pintaildb_fmt::format("{}", value)`: fixed notation when the decimal exponent
/// is in `-4..16` (with `.0` for integral values), otherwise scientific notation with a signed,
/// at-least-two-digit exponent. The digits are what fmt's Grisu produces, which are nearly always,
/// but not always, the shortest and closest ones (see `fmt_float`).
pub fn format_double(value: f64) -> String {
    if value.is_finite() {
        format_finite(value, false)
    } else {
        format_non_finite(value.is_nan(), value.is_sign_negative())
    }
}

/// Formats a FLOAT in the same way. fmt looks for digits that round-trip as an `f32`, but where
/// that fails it prints the shortest ones of the `f64` that the value converts to.
pub fn format_float(value: f32) -> String {
    if value.is_finite() {
        format_finite(f64::from(value), true)
    } else {
        format_non_finite(value.is_nan(), value.is_sign_negative())
    }
}

fn format_non_finite(nan: bool, negative: bool) -> String {
    match (nan, negative) {
        (true, false) => "nan",
        (true, true) => "-nan",
        (false, false) => "inf",
        (false, true) => "-inf",
    }
    .into()
}

/// Formats an unscaled decimal value (`DecimalToString::FormatDecimal`). When `width == scale`
/// there is no integer part, so `0.5` in `DECIMAL(1,1)` prints as `.5`.
pub fn format_decimal(value: i128, width: u8, scale: u8) -> String {
    let negative = value < 0;
    let magnitude = value.unsigned_abs();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if scale == 0 {
        out.push_str(&magnitude.to_string());
        return out;
    }
    let power = 10u128.pow(u32::from(scale));
    let (major, minor) = (magnitude / power, magnitude % power);
    if width > scale {
        out.push_str(&major.to_string());
    }
    out.push('.');
    out.push_str(&format!("{minor:0width$}", width = usize::from(scale)));
    out
}

/// The two digits of each number below 100.
const DIGIT_PAIRS: [[u8; 2]; 100] = {
    let mut pairs = [[0; 2]; 100];
    let mut i = 0;
    while i < 100 {
        pairs[i] = [b'0' + (i / 10) as u8, b'0' + (i % 10) as u8];
        i += 1;
    }
    pairs
};

/// Appends `value` in decimal, with zeros in front up to `width` digits (at most 20).
pub fn append_padded(out: &mut Vec<u8>, mut value: u64, width: usize) {
    let mut digits = [b'0'; 20];
    let mut at = digits.len();
    while value >= 100 {
        at -= 2;
        digits[at..at + 2].copy_from_slice(&DIGIT_PAIRS[(value % 100) as usize]);
        value /= 100;
    }
    if value >= 10 {
        at -= 2;
        digits[at..at + 2].copy_from_slice(&DIGIT_PAIRS[value as usize]);
    } else {
        at -= 1;
        digits[at] = b'0' + value as u8;
    }
    out.extend_from_slice(&digits[at.min(digits.len() - width)..]);
}

/// Appends an unsigned integer, as its `Display` gives it.
pub fn append_unsigned(out: &mut Vec<u8>, value: u64) {
    append_padded(out, value, 1);
}

/// Appends an integer, as its `Display` gives it.
pub fn append_integer(out: &mut Vec<u8>, value: i64) {
    if value < 0 {
        out.push(b'-');
    }
    append_padded(out, value.unsigned_abs(), 1);
}

/// Writes an unsigned integer, as its `Display` gives it, at the start of `out`, and gives its length.
#[inline]
pub fn write_unsigned(out: &mut [u8; 20], value: u64) -> usize {
    write_digits(out, 0, value)
}

/// Writes an integer, as its `Display` gives it, at the start of `out`, and gives its length.
#[inline]
pub fn write_integer(out: &mut [u8; 20], value: i64) -> usize {
    // the next number overwrites the sign of one that has none
    out[0] = b'-';
    write_digits(out, usize::from(value < 0), value.unsigned_abs())
}

/// Writes the digits of `value` from `start` on, and gives where they end.
#[inline]
fn write_digits(out: &mut [u8], start: usize, mut value: u64) -> usize {
    let end = start + value.checked_ilog10().unwrap_or(0) as usize + 1;
    let mut at = end;
    while value >= 100 {
        at -= 2;
        out[at..at + 2].copy_from_slice(&DIGIT_PAIRS[(value % 100) as usize]);
        value /= 100;
    }
    if value >= 10 {
        out[at - 2..at].copy_from_slice(&DIGIT_PAIRS[value as usize]);
    } else {
        out[at - 1] = b'0' + value as u8;
    }
    end
}

/// Appends what [`format_double`] gives.
#[inline]
pub fn append_double(out: &mut Vec<u8>, value: f64) {
    if append_short_double(out, value) {
    } else if value.is_finite() {
        append_finite(out, value, false);
    } else {
        out.extend_from_slice(format_double(value).as_bytes());
    }
}

/// Appends a number of few digits as the shortest text that reads as it, with at least one decimal; `false`, with
/// nothing appended, of any other.
#[inline]
pub fn append_short_double(out: &mut Vec<u8>, value: f64) -> bool {
    // A number of at most 4 decimals and 15 digits in all: no other decimal of so few digits reads as the same DOUBLE,
    // so its digits are the shortest there are. The product is off by less than a unit of them, which rounding undoes.
    const SCALE: f64 = 10_000.0;
    let magnitude = value.abs();
    let scaled = magnitude * SCALE;
    if scaled >= 1e15 || scaled.is_nan() {
        return false;
    }
    // (rounded by a conversion, as `round` is a call on x86-64)
    let scaled = (scaled + 0.5) as i64;
    if scaled as f64 / SCALE == magnitude {
        if value.is_sign_negative() {
            out.push(b'-');
        }
        let (whole, decimals) = (scaled as u64 / 10_000, scaled as u64 % 10_000);
        append_padded(out, whole, 1);
        out.push(b'.');
        append_fraction(out, decimals, 4);
        return true;
    }
    false
}

/// Appends the digits after a decimal point, `width` of them without the zeros at their end, but at least one.
fn append_fraction(out: &mut Vec<u8>, mut digits: u64, mut width: usize) {
    while width > 1 && digits.is_multiple_of(10) {
        digits /= 10;
        width -= 1;
    }
    append_padded(out, digits, width);
}

/// Appends what [`format_decimal`] gives.
pub fn append_decimal(out: &mut Vec<u8>, value: i128, width: u8, scale: u8) {
    match i64::try_from(value) {
        Ok(value) if scale <= 18 => {
            let mut text = [0; 24];
            let length = write_decimal(&mut text, value, width, scale);
            out.extend_from_slice(&text[..length]);
        }
        _ => out.extend_from_slice(format_decimal(value, width, scale).as_bytes()),
    }
}

/// Writes what [`format_decimal`] gives, for a scale of at most 18, at the start of `out`, and gives its length.
#[inline]
pub fn write_decimal(out: &mut [u8; 24], value: i64, width: u8, scale: u8) -> usize {
    out[0] = b'-';
    let start = usize::from(value < 0);
    let magnitude = value.unsigned_abs();
    if scale == 0 {
        return write_digits(out, start, magnitude);
    }
    let power = POWERS[usize::from(scale)];
    let (whole, mut decimals) = (magnitude / power, magnitude % power);
    let point = if width > scale {
        write_digits(out, start, whole)
    } else {
        start
    };
    out[point] = b'.';
    let end = point + 1 + usize::from(scale);
    let mut at = end;
    while at >= point + 3 {
        at -= 2;
        put_pair(out, at, (decimals % 100) as u32);
        decimals /= 100;
    }
    if at > point + 1 {
        out[at - 1] = b'0' + decimals as u8;
    }
    end
}

/// The powers of ten of the scales of a DECIMAL of at most 18 digits.
const POWERS: [u64; 19] = {
    let mut powers = [1; 19];
    let mut i = 1;
    while i < powers.len() {
        powers[i] = powers[i - 1] * 10;
        i += 1;
    }
    powers
};

/// Writes the two digits of `value`, below 100, at `at`.
#[inline(always)]
fn put_pair(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 2].copy_from_slice(&DIGIT_PAIRS[value as usize]);
}

/// Room for the text of any date, time or timestamp, with an offset.
pub type TimeText = [u8; 48];

/// Writes `text`, which another function made, from `at` on, and gives where it ends.
#[cold]
fn write_text(out: &mut TimeText, at: usize, text: &str) -> usize {
    let end = at + text.len();
    out[at..end].copy_from_slice(text.as_bytes());
    end
}

/// Writes a DATE, as its `Display` gives it, at the start of `out`, and gives its length.
#[inline]
pub fn write_date(out: &mut TimeText, date: Date) -> usize {
    // 0001-01-01 to 9999-12-31; the others, and the infinities, are not four digits of a year, or have a suffix
    if !(-719_162..=2_932_896).contains(&date.0) {
        return write_text(out, 0, &date.to_string());
    }
    // [`Date::to_ymd`] of a day after the year 0, in 32 bits
    let day = (date.0 + 719_468) as u32;
    let era = day / 146_097;
    let day = day % 146_097;
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u32::from(month <= 2);
    put_pair(out, 0, year / 100);
    put_pair(out, 2, year % 100);
    out[4] = b'-';
    put_pair(out, 5, month);
    out[7] = b'-';
    put_pair(out, 8, day);
    10
}

/// Writes a time of day from `at` on, with `extra_nanos` (below 1000) after its microseconds, and gives where it ends.
#[inline]
pub fn write_time(out: &mut TimeText, at: usize, time: Time, extra_nanos: i64) -> usize {
    // no time of day: what a file or an extension may hold, whose hours are not two digits
    if !(0..100 * MICROS_PER_HOUR).contains(&time.0) || extra_nanos < 0 {
        let text = match extra_nanos {
            0 => time.to_string(),
            extra => time_ns_to_string(time.0 * NANOS_PER_MICRO + extra),
        };
        return write_text(out, at, &text);
    }
    let (seconds, micros) = ((time.0 / 1_000_000) as u32, (time.0 % 1_000_000) as u32);
    put_pair(out, at, seconds / 3600);
    out[at + 2] = b':';
    put_pair(out, at + 3, seconds / 60 % 60);
    out[at + 5] = b':';
    put_pair(out, at + 6, seconds % 60);
    let mut end = at + 8;
    if micros == 0 && extra_nanos == 0 {
        return end;
    }
    out[end] = b'.';
    put_pair(out, end + 1, micros / 10_000);
    put_pair(out, end + 3, micros / 100 % 100);
    put_pair(out, end + 5, micros % 100);
    end += 7;
    if extra_nanos != 0 {
        out[end] = b'0' + (extra_nanos / 100) as u8;
        put_pair(out, end + 1, (extra_nanos % 100) as u32);
        end += 3;
    }
    // some digit is not a zero
    while out[end - 1] == b'0' {
        end -= 1;
    }
    end
}

/// Writes a TIMESTAMP, as its `Display` gives it, at the start of `out`, and gives its length.
#[inline]
pub fn write_timestamp(out: &mut TimeText, timestamp: Timestamp) -> usize {
    if timestamp.0.unsigned_abs() == i64::MAX as u64 {
        return write_text(out, 0, &timestamp.to_string());
    }
    let length = write_date(out, timestamp.date());
    out[length] = b' ';
    write_time(out, length + 1, timestamp.time(), 0)
}

/// Writes what [`timestamp_ns_to_string`] gives of a TIMESTAMP_NS at the start of `out`, and gives its length.
#[inline]
pub fn write_timestamp_ns(out: &mut TimeText, nanos: i64) -> usize {
    if nanos.unsigned_abs() == i64::MAX as u64 {
        return write_text(out, 0, &timestamp_ns_to_string(nanos, false));
    }
    let length = write_date(out, Date(nanos.div_euclid(NANOS_PER_DAY) as i32));
    out[length] = b' ';
    let nanos = nanos.rem_euclid(NANOS_PER_DAY);
    write_time(out, length + 1, Time(nanos / NANOS_PER_MICRO), nanos % NANOS_PER_MICRO)
}

/// Writes a TIME WITH TIME ZONE, as its `Display` gives it, at the start of `out`, and gives its length.
#[inline]
pub fn write_time_tz(out: &mut TimeText, time: TimeTz) -> usize {
    if time.offset().unsigned_abs() >= 360_000 {
        return write_text(out, 0, &time.to_string());
    }
    let end = write_time(out, 0, time.time(), 0);
    write_utc_offset(out, end, time.offset())
}

/// Writes an offset in seconds as `±HH[:MM[:SS]]` from `at` on, and gives where it ends.
#[inline]
fn write_utc_offset(out: &mut TimeText, at: usize, offset: i32) -> usize {
    out[at] = if offset < 0 { b'-' } else { b'+' };
    let seconds = offset.unsigned_abs();
    put_pair(out, at + 1, seconds / 3600);
    let (minutes, seconds) = (seconds / 60 % 60, seconds % 60);
    if minutes == 0 && seconds == 0 {
        return at + 3;
    }
    out[at + 3] = b':';
    put_pair(out, at + 4, minutes);
    if seconds == 0 {
        return at + 6;
    }
    out[at + 6] = b':';
    put_pair(out, at + 7, seconds);
    at + 9
}

/// Writes what [`timestamp_to_string`] gives of a TIMESTAMP WITH TIME ZONE in `zone`, which is the current one
/// ([`crate::timezone::current`]), at the start of `out`, and gives its length.
pub fn write_timestamp_tz(out: &mut TimeText, micros: i64, zone: Option<&crate::timezone::Zone>) -> usize {
    let infinite = |micros: i64| micros.unsigned_abs() == i64::MAX as u64;
    // the infinities, and another calendar than the Gregorian one
    if infinite(micros) || zone.is_some_and(|zone| crate::timezone::calendar_fields(zone, micros).is_some()) {
        return write_text(out, 0, &timestamp_to_string(micros, true));
    }
    let offset = zone.map_or(0, |zone| zone.offset_at(micros));
    match micros.checked_add(i64::from(offset) * crate::types::MICROS_PER_SEC) {
        Some(local) if !infinite(local) => {
            let end = write_timestamp(out, Timestamp(local));
            write_utc_offset(out, end, offset)
        }
        // a local time past those there are
        _ => write_text(out, 0, &timestamp_to_string(micros, true)),
    }
}

/// Appends a DATE, as its `Display` gives it.
pub fn append_date(out: &mut Vec<u8>, date: Date) {
    let mut text: TimeText = [0; 48];
    let length = write_date(&mut text, date);
    out.extend_from_slice(&text[..length]);
}

/// Appends a TIMESTAMP, as its `Display` gives it.
pub fn append_timestamp(out: &mut Vec<u8>, timestamp: Timestamp) {
    let mut text: TimeText = [0; 48];
    let length = write_timestamp(&mut text, timestamp);
    out.extend_from_slice(&text[..length]);
}

/// Appends what [`format_float`] gives.
#[inline]
pub fn append_float(out: &mut Vec<u8>, value: f32) {
    // A number of at most 4 decimals and 6 digits in all: no other decimal of so few digits reads as the same FLOAT, so
    // its digits are the shortest there are.
    const SCALE: f64 = 10_000.0;
    let magnitude = f64::from(value.abs());
    let scaled = (magnitude * SCALE).round();
    if scaled < 1e6 && (scaled / SCALE) as f32 == value.abs() {
        append_short_double(out, (scaled / SCALE).copysign(f64::from(value)));
    } else if value.is_finite() {
        append_finite(out, f64::from(value), true);
    } else {
        out.extend_from_slice(format_float(value).as_bytes());
    }
}

/// Appends a HUGEINT, as its `Display` gives it.
pub fn append_hugeint(out: &mut Vec<u8>, value: i128) {
    if value < 0 {
        out.push(b'-');
    }
    append_uhugeint(out, value.unsigned_abs());
}

/// Appends a UHUGEINT, as its `Display` gives it.
pub fn append_uhugeint(out: &mut Vec<u8>, value: u128) {
    const PART: u128 = 10u128.pow(19);
    match u64::try_from(value) {
        Ok(value) => append_padded(out, value, 1),
        Err(_) => {
            append_uhugeint(out, value / PART);
            append_padded(out, (value % PART) as u64, 19);
        }
    }
}

/// The bytes of what [`crate::types::uuid_to_string`] gives.
#[inline]
pub fn uuid_text(stored: i128) -> [u8; 36] {
    const DASH: u64 = b'-' as u64;
    let bits = (stored as u128) ^ (1 << 127);
    let digits = |shift: u32| hex_digits((bits >> shift) as u32);
    let (first, second, third, fourth) = (digits(96), digits(64), digits(32), digits(0));
    // eight bytes at a time, the first of them the highest: the dashes are at 8, 13, 18 and 23
    let words = [
        first,
        DASH << 56 | (second >> 32) << 24 | DASH << 16 | (second >> 16 & 0xFFFF),
        second << 48 | DASH << 40 | (third >> 32) << 8 | DASH,
        third << 32 | fourth >> 32,
    ];
    let mut text = [0; 36];
    for (to, word) in text.chunks_exact_mut(8).zip(words) {
        to.copy_from_slice(&word.to_be_bytes());
    }
    text[32..].copy_from_slice(&(fourth as u32).to_be_bytes());
    text
}

/// The two hexadecimal digits of each byte as text, the first of them the higher byte.
const HEX_PAIRS: [u16; 256] = {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut pairs = [0; 256];
    let mut i = 0;
    while i < 256 {
        pairs[i] = u16::from_be_bytes([DIGITS[i >> 4], DIGITS[i & 15]]);
        i += 1;
    }
    pairs
};

/// The eight hexadecimal digits of `value` as text in the bytes of an integer: the first is the highest.
#[inline]
fn hex_digits(value: u32) -> u64 {
    let [a, b, c, d] = value.to_be_bytes().map(|byte| u64::from(HEX_PAIRS[usize::from(byte)]));
    a << 48 | b << 32 | c << 16 | d
}

/// A string inside of a nested value's rendering (`VectorCastHelpers::WriteEscapedString`): quoted
/// with `'` where it would not read back as itself. STRUCT keys are always quoted.
pub fn escape_nested_string(text: &str, struct_key: bool) -> String {
    let mut out = Vec::with_capacity(text.len() + 2);
    append_nested_string(&mut out, text.as_bytes(), struct_key);
    String::from_utf8(out).expect("text with ASCII added")
}

/// Appends what [`escape_nested_string`] gives of the text that `bytes` are.
pub fn append_nested_string(out: &mut Vec<u8>, bytes: &[u8], struct_key: bool) {
    const SPECIAL: [bool; 256] = {
        let bytes = b"\"'(),:=[\\]{}";
        let mut special = [false; 256];
        let mut i = 0;
        while i < bytes.len() {
            special[bytes[i] as usize] = true;
            i += 1;
        }
        special
    };
    let needs_quotes = bytes.is_empty()
        || struct_key
        || crate::string_util::is_space(bytes[0])
        || (bytes.len() >= 2 && crate::string_util::is_space(bytes[bytes.len() - 1]))
        || bytes.eq_ignore_ascii_case(b"null")
        || bytes.iter().any(|&c| SPECIAL[usize::from(c)]);
    if !needs_quotes {
        out.extend_from_slice(bytes);
        return;
    }
    out.push(b'\'');
    for &c in bytes {
        if c == b'\'' || c == b'\\' {
            out.push(b'\\');
        }
        out.push(c);
    }
    out.push(b'\'');
}

/// Room for the text of any INTERVAL, whose date part is at most 46 bytes, and for the [`TimeText`] after it.
pub type IntervalText = [u8; 104];

/// Writes an INTERVAL, as its `Display` gives it, at the start of `out`, and gives its length.
#[inline]
pub fn write_interval(out: &mut IntervalText, value: Interval) -> usize {
    const HUNDRED_HOURS: u64 = 100 * MICROS_PER_HOUR as u64;
    let mut at = 0;
    if value.months != 0 || value.days != 0 {
        at = write_interval_date(out, value);
        if value.micros == 0 {
            return at;
        }
        out[at] = b' ';
        at += 1;
    }
    if value.micros < 0 {
        out[at] = b'-';
        at += 1;
    }
    let mut micros = value.micros.unsigned_abs();
    if micros >= HUNDRED_HOURS {
        // the last two digits of the hours are written again with the time
        at = write_digits(out, at, micros / MICROS_PER_HOUR as u64) - 2;
        micros %= HUNDRED_HOURS;
    }
    let text = out[at..].first_chunk_mut().expect("there is room for a time");
    at + write_time(text, 0, Time(micros as i64), 0)
}

/// Writes the years, months and days of an INTERVAL that has some, and gives where they end.
fn write_interval_date(out: &mut IntervalText, value: Interval) -> usize {
    let mut at = 0;
    let years = value.months / 12;
    for (number, name) in [
        (years, &b" year"[..]),
        (value.months - years * 12, b" month"),
        (value.days, b" day"),
    ] {
        if number == 0 {
            continue;
        }
        if at > 0 {
            out[at] = b' ';
            at += 1;
        }
        if number < 0 {
            out[at] = b'-';
            at += 1;
        }
        at = write_digits(out, at, number.unsigned_abs().into());
        out[at..at + name.len()].copy_from_slice(name);
        at += name.len();
        if number != 1 && number != -1 {
            out[at] = b's';
            at += 1;
        }
    }
    at
}

/// Renders a BLOB (`Blob::ToString`): printable ASCII as-is, everything else (including `\`,
/// `'` and `"`) as `\xHH`.
pub fn format_blob(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    append_blob(&mut out, bytes);
    String::from_utf8(out).expect("the text of a BLOB is ASCII")
}

/// Appends what [`format_blob`] gives.
pub fn append_blob(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in bytes {
        let regular = (32..=126).contains(&b) && b != b'\\' && b != b'\'' && b != b'"';
        if regular {
            out.push(b);
        } else {
            out.extend_from_slice(&[b'\\', b'x', HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_intervals_are_those_of_display() {
        let numbers = [0, 1, -1, 2, 11, 12, -12, 13, 25, -30, i32::MAX, i32::MIN];
        let micros = [
            0,
            1,
            -1,
            1_000_000,
            90_500_000,
            -3_600_000_000,
            86_399_999_990,
            360_000_000_000,
            -359_999_999_999,
            3_723_000_000_000_100,
            i64::MAX,
            i64::MIN,
        ];
        // has what the interval before left there
        let mut text = [0; 104];
        for months in numbers {
            for days in numbers {
                for micros in micros {
                    let value = Interval::new(months, days, micros);
                    let length = write_interval(&mut text, value);
                    assert_eq!(text[..length], *value.to_string().as_bytes());
                }
            }
        }
    }

    /// Expected strings come from `SELECT x::VARCHAR` in the C++ baseline.
    #[test]
    fn doubles_match_pintaildb() {
        let cases: &[(f64, &str)] = &[
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (100.0, "100.0"),
            (0.1, "0.1"),
            (1.5e-7, "1.5e-07"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (123456789012345.0, "123456789012345.0"),
            (1234567890123456.0, "1234567890123456.0"),
            (12345678901234567.0, "1.2345678901234568e+16"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1e20, "1e+20"),
            (f64::MAX, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
            (f64::NAN, "nan"),
            (-f64::NAN, "-nan"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (1.0 / 3.0, "0.3333333333333333"),
            (-12.75, "-12.75"),
            (9.999e-5, "9.999e-05"),
            (8.124038696289062, "8.124038696289062"),
        ];
        for (value, expected) in cases {
            assert_eq!(format_double(*value), *expected, "{value:e}");
        }
    }

    #[test]
    // 3.14159 is a captured the C++ baseline test vector, not an approximation of PI.
    #[allow(clippy::approx_constant)]
    fn floats_match_pintaildb() {
        let cases: &[(f32, &str)] = &[
            (0.1, "0.1"),
            (1e10, "10000000000.0"),
            (3.14159, "3.14159"),
            (1e-7, "1e-07"),
            (16777216.0, "16777216.0"),
            (1e16, "1e+16"),
            (1e30, "1e+30"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (f32::INFINITY, "inf"),
            (f32::NEG_INFINITY, "-inf"),
        ];
        for (value, expected) in cases {
            assert_eq!(format_float(*value), *expected, "{value:e}");
        }
    }

    /// Bit patterns, and what the C++ baseline v1.5.6 prints for them: awkward cases of fmt's digit generation.
    #[test]
    fn awkward_floats_match_pintaildb() {
        let cases: &[(u32, &str)] = &[
            // the examples
            (0x427ff800, "63.9921875"),
            (0x3dcccccd, "0.1"),
            (0x7149f2ca, "1e+30"),
            // prints the shortest DOUBLE, as Grisu gives up on these
            (0x39800000, "0.000244140625"),
            (0x3ac00000, "0.00146484375"),
            (0x40004000, "2.00390625"),
            (0x4002c000, "2.04296875"),
            (0x500001c6, "8590399488.0"),
            (0x50000438, "8591040512.0"),
            // subnormals, and around the smallest normal value
            (0x00000001, "1e-45"),
            (0x00000002, "3e-45"),
            (0x00000003, "4e-45"),
            (0x000fffff, "1.469367e-39"),
            (0x007fffff, "1.1754942e-38"),
            (0x00800000, "1.1754944e-38"),
            (0x00800001, "1.1754945e-38"),
            // powers of two
            (0x3f800000, "1.0"),
            (0x40000000, "2.0"),
            (0x01000000, "2.3509887e-38"),
            (0x7f000000, "1.7014118e+38"),
            (0x7f7fffff, "3.4028235e+38"),
            // fixed and scientific
            (0x38d1b717, "0.0001"),
            (0x38d1b68e, "9.9999e-05"),
            (0x3727c5ac, "1e-05"),
            (0x58635fa9, "1000000000000000.0"),
            (0x5a0e1bc9, "9999999000000000.0"),
            (0x5a0e1bca, "1e+16"),
            (0x5a0e1bcb, "1.0000001e+16"),
        ];
        for (bits, expected) in cases {
            let value = f32::from_bits(*bits);
            assert_eq!(format_float(value), *expected, "{bits:#x}");
            assert_eq!(format_float(-value), format!("-{expected}"), "{bits:#x}");
        }
    }

    /// The same for doubles.
    #[test]
    fn awkward_doubles_match_pintaildb() {
        let cases: &[(u64, &str)] = &[
            // ties between two shortest forms
            (0x40203f8200000000, "8.124038696289062"),
            (0x3e60000000000000, "2.9802322387695312e-08"),
            (0x42a0000000000020, "8796093022208.062"),
            (0x42bfffffffffffd0, "35184372088831.812"),
            (0x42d0000000000008, "70368744177664.12"),
            (0x42effffffffffff4, "281474976710655.62"),
            // subnormals, and around the smallest normal value
            (0x0000000000000002, "1e-323"),
            (0x0000000000000003, "1.5e-323"),
            (0x000fffffffffffff, "2.225073858507201e-308"),
            (0x0010000000000000, "2.2250738585072014e-308"),
            (0x0010000000000001, "2.225073858507202e-308"),
            // fixed and scientific
            (0x3f1a36e2eb1c432d, "0.0001"),
            (0x3f1a36e2eb1c432c, "9.999999999999999e-05"),
            (0x3ee4f8b588e368f1, "1e-05"),
            (0x4341c37937e07fff, "9999999999999998.0"),
            (0x4341c37937e08000, "1e+16"),
            (0x4341c37937e08001, "1.0000000000000002e+16"),
            // the powers of two from 2^53 up, which fmt's fallback scales by the bits it shifted
            (0x4340000000000000, "9007199254740992.0"),
            (0x4500000000000000, "2.4178516392292583e+24"),
            (0x45a0000000000000, "2.4758800785707605e+27"),
            (0x7260000000000000, "8.535058474086213e+242"),
        ];
        for (bits, expected) in cases {
            let value = f64::from_bits(*bits);
            assert_eq!(format_double(value), *expected, "{bits:#x}");
            assert_eq!(format_double(-value), format!("-{expected}"), "{bits:#x}");
        }
    }

    /// Integers around every power of ten, and the ends of their types, are written as their `Display` gives them.
    #[test]
    fn written_integers_are_those_displayed() {
        let powers = (0..20).map(|power| 10u64.pow(power));
        let around = powers.flat_map(|power| [power - 1, power, power + 1, power + power / 8]);
        // one array for all, as a vector's are written
        let mut out = [0u8; 20];
        for value in around.chain([u64::MAX, u64::MAX - 1, i64::MAX as u64, i64::MIN as u64]) {
            let length = write_unsigned(&mut out, value);
            assert_eq!(out[..length], *value.to_string().as_bytes());
            for value in [value as i64, (value as i64).wrapping_neg()] {
                let length = write_integer(&mut out, value);
                assert_eq!(out[..length], *value.to_string().as_bytes());
            }
        }
    }

    /// Every FLOAT of up to 4 decimals and 6 digits, and others at random, with either sign.
    #[test]
    fn appended_floats_are_those_formatted() {
        let float = |value: f32| {
            for value in [value, -value] {
                assert_eq!(
                    appended(|out| append_float(out, value)),
                    format_float(value),
                    "{value:e}"
                );
            }
        };
        for scaled in (0..1_000_100u32).step_by(if cfg!(miri) { 30_011 } else { 1 }) {
            float((f64::from(scaled) / 10_000.0) as f32);
        }
        let mut seed = 11u32;
        for _ in 0..if cfg!(miri) { 50 } else { 200_000 } {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            float(f32::from_bits(seed));
            float((seed >> (seed % 32)) as f32 / 10f32.powi((seed % 7) as i32));
        }
        for value in [f32::NAN, f32::INFINITY, f32::MAX, f32::MIN_POSITIVE, 1e16, 1e-4, 1e-5] {
            float(value);
        }
    }

    #[test]
    fn appended_wide_integers_and_uuids_are_those_formatted() {
        for power in 0..=38 {
            let power = 10u128.pow(power);
            for value in [power - 1, power, power + 1, power.wrapping_mul(7), u128::MAX - power] {
                assert_eq!(appended(|out| append_uhugeint(out, value)), value.to_string());
                let signed = value as i128;
                for value in [signed, signed.wrapping_neg()] {
                    assert_eq!(appended(|out| append_hugeint(out, value)), value.to_string());
                    assert_eq!(uuid_text(value), crate::types::uuid_to_string(value).as_bytes());
                }
            }
        }
        for value in [i128::MIN, i128::MAX] {
            assert_eq!(appended(|out| append_hugeint(out, value)), value.to_string());
        }
    }

    #[test]
    fn appended_times_of_every_kind_are_those_formatted() {
        // no times of day, which a file may hold
        for time in [-1, i64::MIN, i64::MAX, 100 * MICROS_PER_HOUR, 100 * MICROS_PER_HOUR - 1].map(Time) {
            assert_eq!(written(|out| write_time(out, 0, time, 0)), time.to_string());
        }
        for nanos in [-1i64, i64::MIN, i64::MAX] {
            let (time, extra) = (Time(nanos / NANOS_PER_MICRO), nanos % NANOS_PER_MICRO);
            assert_eq!(written(|out| write_time(out, 0, time, extra)), time_ns_to_string(nanos));
        }
        for time in [0, u64::MAX].map(TimeTz) {
            assert_eq!(written(|out| write_time_tz(out, time)), time.to_string());
        }
        for seconds in [0, 1, 59, 60, 3_599, 3_600, 86_399] {
            for micros in [0, 1, 10, 500_000, 999_999] {
                let time = Time(seconds * 1_000_000 + micros);
                assert_eq!(written(|out| write_time(out, 0, time, 0)), time.to_string());
                for extra in [0, 1, 10, 120, 999] {
                    let text = time_ns_to_string(time.0 * 1000 + extra);
                    assert_eq!(written(|out| write_time(out, 0, time, extra)), text);
                    for day in [0, -1, 20_000, -90_000, 100_000] {
                        let nanos = day * NANOS_PER_DAY + time.0 * 1000 + extra;
                        let text = timestamp_ns_to_string(nanos, false);
                        assert_eq!(written(|out| write_timestamp_ns(out, nanos)), text);
                    }
                }
                for offset in [0, 1, -1, 60, -5_400, 19_800, TimeTz::MAX_OFFSET, -TimeTz::MAX_OFFSET] {
                    let time = TimeTz::new(time, offset);
                    assert_eq!(written(|out| write_time_tz(out, time)), time.to_string());
                }
            }
        }
        for nanos in [i64::MAX, -i64::MAX, i64::MAX - 1, i64::MIN + 2] {
            let text = timestamp_ns_to_string(nanos, false);
            assert_eq!(written(|out| write_timestamp_ns(out, nanos)), text);
        }
        // a zone's rules are unpacked by zstd, which Miri cannot run
        let names: &[&str] = if cfg!(miri) {
            &[]
        } else {
            &["UTC", "Asia/Kolkata", "America/New_York"]
        };
        let zones = names.iter().map(|name| Some(crate::timezone::find_zone(name).unwrap()));
        for zone in zones.chain([None]) {
            crate::timezone::with_zone(zone.clone(), || {
                let days = (-800_000..3_000_000).step_by(if cfg!(miri) { 900_007 } else { 977 });
                let instants = days.map(|day: i64| day * 86_400_000_000 + day * 977_123 % 86_400_000_000);
                for micros in instants.chain([0, -1, i64::MAX, -i64::MAX, i64::MAX - 1, i64::MIN + 2]) {
                    let text = timestamp_to_string(micros, true);
                    assert_eq!(written(|out| write_timestamp_tz(out, micros, zone.as_deref())), text);
                }
            });
        }
    }

    fn written(write: impl FnOnce(&mut TimeText) -> usize) -> String {
        // what an earlier row left is not part of the text
        let mut out = [b'x'; 48];
        let length = write(&mut out);
        String::from_utf8(out[..length].to_vec()).unwrap()
    }

    fn appended(append: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = b"x".to_vec();
        append(&mut out);
        String::from_utf8(out).unwrap()[1..].to_string()
    }

    #[test]
    fn appended_numbers_are_those_formatted() {
        let mut seed = 7u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let double = |value: f64| {
            for value in [value, -value] {
                assert_eq!(
                    appended(|out| append_double(out, value)),
                    format_double(value),
                    "{value:e}"
                );
            }
        };
        for value in [
            0.0,
            1.0,
            0.1,
            1e-4,
            1e-5,
            12e-5,
            99999999999.9999,
            1e11,
            1e15,
            1e16,
            f64::NAN,
            f64::INFINITY,
        ] {
            double(value);
        }
        let rounds = if cfg!(miri) { 50 } else { 200_000 };
        for _ in 0..rounds {
            let bits = random();
            double(f64::from_bits(bits));
            // decimals of 0 to 6 digits, of any size, and their neighbours
            let power = 10f64.powi((random() % 7) as i32);
            let decimal = (bits >> (random() % 64)) as f64 / power;
            double(decimal);
            double(f64::from_bits(decimal.to_bits() + 1));
            let shifted = (bits as i64) >> (random() % 64);
            assert_eq!(appended(|out| append_integer(out, shifted)), shifted.to_string());
            assert_eq!(
                appended(|out| append_unsigned(out, shifted as u64)),
                (shifted as u64).to_string()
            );
            let width = (random() % 38 + 1) as u8;
            let scale = (random() % (u64::from(width) + 1)) as u8;
            let unscaled = i128::from(shifted) * i128::from(random() % 3 * (random() >> 2) + 1);
            let unscaled = unscaled % 10i128.pow(u32::from(width));
            assert_eq!(
                appended(|out| append_decimal(out, unscaled, width, scale)),
                format_decimal(unscaled, width, scale)
            );
        }
        for value in [i64::MIN, i64::MAX, 0, 9, 10, 99, 100, -1] {
            assert_eq!(appended(|out| append_integer(out, value)), value.to_string());
        }
    }

    #[test]
    fn appended_times_are_those_formatted() {
        for days in (-800_000..3_000_000).step_by(if cfg!(miri) { 300_007 } else { 37 }) {
            assert_eq!(appended(|out| append_date(out, Date(days))), Date(days).to_string());
            let micros = i64::from(days) * 86_400_000_000 + i64::from(days) * 977_000 % 86_400_000_000;
            for micros in [micros, micros + 1, micros + 120_000, micros / 1_000_000 * 1_000_000] {
                let timestamp = Timestamp(micros);
                assert_eq!(appended(|out| append_timestamp(out, timestamp)), timestamp.to_string());
            }
        }
        for days in [i32::MAX, -i32::MAX, i32::MAX - 1, i32::MIN + 2, 0, -1] {
            assert_eq!(appended(|out| append_date(out, Date(days))), Date(days).to_string());
        }
        for micros in [i64::MAX, -i64::MAX, 0, -1, 1] {
            let timestamp = Timestamp(micros);
            assert_eq!(appended(|out| append_timestamp(out, timestamp)), timestamp.to_string());
        }
    }

    #[test]
    fn decimals_match_pintaildb() {
        assert_eq!(format_decimal(12345, 10, 2), "123.45");
        assert_eq!(format_decimal(-5, 4, 2), "-0.05");
        assert_eq!(format_decimal(5, 3, 1), "0.5");
        assert_eq!(format_decimal(-5, 3, 1), "-0.5");
        assert_eq!(format_decimal(5, 3, 0), "5");
        assert_eq!(format_decimal(0, 5, 3), "0.000");
        assert_eq!(
            format_decimal(-12345678901234567890123456789, 38, 9),
            "-12345678901234567890.123456789"
        );
        assert_eq!(format_decimal(100000000, 18, 18), ".000000000100000000");
    }

    #[test]
    fn blobs_match_pintaildb() {
        assert_eq!(format_blob(b"\x00ab\xFF"), "\\x00ab\\xFF");
        assert_eq!(format_blob(b"abc"), "abc");
        assert_eq!(format_blob(b"a\\b'c\"d"), "a\\x5Cb\\x27c\\x22d");
        assert_eq!(format_blob(b"\xAB\x0A"), "\\xAB\\x0A");
    }
}
