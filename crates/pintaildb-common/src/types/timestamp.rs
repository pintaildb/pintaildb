// Ported from cpp-baseline/src/common/types/timestamp.cpp and string_cast.cpp (StringFromTimestamp)
// @ rust-port-baseline

use super::date::{Date, DateCastError, is_space, write_ymd};
use super::time::{
    MICROS_PER_DAY, MICROS_PER_HOUR, MICROS_PER_MINUTE, MICROS_PER_SEC, NANOS_PER_DAY, NANOS_PER_MICRO, Time,
    write_time, write_utc_offset,
};
use std::fmt;

/// `timestamp_t`: microseconds since 1970-01-01 00:00:00 UTC. TIMESTAMP_S, TIMESTAMP_MS and
/// TIMESTAMP_NS store seconds, milliseconds and nanoseconds in the same 64 bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct Timestamp(pub i64);

/// Why a timestamp failed to parse (`TimestampCastResult`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampCastError {
    IncorrectFormat,
    Range,
    /// A time zone other than UTC, which needs the ICU extension.
    NonUtcTimezone,
}

impl Timestamp {
    pub const INFINITY: Timestamp = Timestamp(i64::MAX);
    pub const NINFINITY: Timestamp = Timestamp(-i64::MAX);
    pub const EPOCH: Timestamp = Timestamp(0);

    pub fn is_finite(self) -> bool {
        self != Self::INFINITY && self != Self::NINFINITY
    }

    /// `Timestamp::TryFromDatetime`.
    pub fn from_datetime(date: Date, time: Time) -> Option<Timestamp> {
        let ts = combine_units(i64::from(date.0), time.0, MICROS_PER_DAY)?;
        let ts = Timestamp(ts);
        ts.is_finite().then_some(ts)
    }

    /// The date part (`Timestamp::GetDate`); infinities map to date infinities.
    pub fn date(self) -> Date {
        if self == Self::INFINITY {
            return Date::INFINITY;
        }
        if self == Self::NINFINITY {
            return Date::NINFINITY;
        }
        Date(self.0.div_euclid(MICROS_PER_DAY) as i32)
    }

    /// The time-of-day part of a finite timestamp (`Timestamp::GetTime`).
    pub fn time(self) -> Time {
        Time(self.0.rem_euclid(MICROS_PER_DAY))
    }

    /// Parses a timestamp (`Timestamp::TryConvertTimestamp` with `use_offset = false`): a UTC
    /// offset or `Z` is accepted but not applied, and only `UTC` is accepted as a zone name.
    pub fn try_convert(buf: &[u8], nanos: Option<&mut i32>) -> Result<Timestamp, TimestampCastError> {
        Self::convert(buf, false, nanos)
    }

    /// Like [`Self::try_convert`], but applies a parsed UTC offset (`use_offset = true`).
    pub fn try_convert_with_offset(buf: &[u8], nanos: Option<&mut i32>) -> Result<Timestamp, TimestampCastError> {
        Self::convert(buf, true, nanos)
    }

    fn convert(buf: &[u8], use_offset: bool, nanos: Option<&mut i32>) -> Result<Timestamp, TimestampCastError> {
        let ZonedTimestamp {
            timestamp: result,
            zone,
            ..
        } = convert_tz(buf, use_offset, nanos)?;
        match zone {
            None => Ok(result),
            Some(z) if z.eq_ignore_ascii_case(b"utc") => Ok(result),
            Some(_) if use_offset => Err(TimestampCastError::NonUtcTimezone),
            Some(_) => Ok(result),
        }
    }

    /// Parses a complete TIMESTAMP string (`Timestamp::FromCString`) with the C++ baseline's errors.
    pub fn parse(s: &str) -> crate::Result<Timestamp> {
        Self::try_convert(s.as_bytes(), None).map_err(|e| timestamp_error(s, e))
    }

    /// Parses a TIMESTAMP_NS string, keeping nine fractional digits.
    pub fn parse_ns(s: &str) -> crate::Result<i64> {
        let mut nanos = 0;
        let micros = Self::try_convert(s.as_bytes(), Some(&mut nanos)).map_err(|e| timestamp_error(s, e))?;
        if !micros.is_finite() {
            return Ok(micros.0);
        }
        micros
            .0
            .checked_mul(NANOS_PER_MICRO)
            .and_then(|v| v.checked_add(i64::from(nanos)))
            .filter(|v| *v != i64::MAX && *v != -i64::MAX)
            .ok_or_else(|| timestamp_error(s, TimestampCastError::IncorrectFormat))
    }
}

/// `Timestamp::FormatError`, `RangeError` and `UnsupportedTimezoneError`.
pub fn timestamp_error(s: &str, e: TimestampCastError) -> crate::Error {
    let message = match e {
        TimestampCastError::IncorrectFormat => format!(
            "invalid timestamp field format: \"{s}\", expected format is (YYYY-MM-DD HH:MM[:SS[.US]][±HH[:MM[:SS]]| ZONE])"
        ),
        TimestampCastError::Range => format!("timestamp field value out of range: \"{s}\""),
        TimestampCastError::NonUtcTimezone => format!(
            "timestamp field value \"{s}\" has a timestamp that is not UTC.\nUse the TIMESTAMPTZ type with the ICU extension loaded to handle non-UTC timestamps."
        ),
    };
    crate::Error::new(crate::ErrorKind::Conversion, message)
}

/// `Timestamp::TryCombineUnits`: `whole * unit + part`, also when `whole * unit` alone
/// overflows but the sum does not (negative values near the minimum).
fn combine_units(whole: i64, part: i64, unit: i64) -> Option<i64> {
    if let Some(w) = whole.checked_mul(unit) {
        return w.checked_add(part);
    }
    if whole >= 0 {
        return None;
    }
    (whole + 1).checked_mul(unit)?.checked_add(part - unit)
}

fn can_start_suffix(c: u8) -> bool {
    c == b'Z' || c == b'+' || c == b'-' || is_space(c)
}

/// `CharacterIsTimeZone`: `[A-Za-z0-9/_]`.
/// `Timestamp::CharacterIsTimeZone`
fn is_tz_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'/' | b'_' | b'+' | b'-' | b':')
}

/// What `Timestamp::TryConvertTimestampTZ` reads.
pub struct ZonedTimestamp<'a> {
    /// The timestamp, less the offset if one was given and used
    pub timestamp: Timestamp,
    /// Whether the text gave an offset (or `Z`)
    pub has_offset: bool,
    /// The name of the time zone the text ends in, if any
    pub zone: Option<&'a [u8]>,
}

/// `Timestamp::TryConvertTimestampTZ` with the offset applied: what the ICU cast from VARCHAR to TIMESTAMPTZ reads.
pub fn try_convert_timestamp_tz<'a>(
    buf: &'a [u8],
    nanos: Option<&mut i32>,
) -> Result<ZonedTimestamp<'a>, TimestampCastError> {
    convert_tz(buf, true, nanos)
}

/// The timestamp of a text of exactly the form `YYYY-MM-DD HH:MM:SS` (or with a `T`), the one most files have, read by
/// its positions. `None` for any other text, and for a date or a time of day that does not exist: those are for the
/// whole parser, which also finds the error.
#[inline]
fn fixed_width(buf: &[u8]) -> Option<Timestamp> {
    let buf: &[u8; 19] = buf.try_into().ok()?;
    let separators = buf[4] == b'-' && buf[7] == b'-' && matches!(buf[10], b' ' | b'T') && buf[13] == b':';
    if !separators || buf[16] != b':' {
        return None;
    }
    let mut largest = 0;
    let mut two = |at: usize| {
        let (tens, ones) = (buf[at].wrapping_sub(b'0'), buf[at + 1].wrapping_sub(b'0'));
        largest = largest.max(tens).max(ones);
        i32::from(tens) * 10 + i32::from(ones)
    };
    let year = two(0) * 100 + two(2);
    let (month, day) = (two(5), two(8));
    let (hour, minute, second) = (two(11), two(14), two(17));
    if largest > 9 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let date = Date::from_ymd(year, month, day)?;
    let seconds = i64::from((hour * 60 + minute) * 60 + second);
    Timestamp::from_datetime(date, Time(seconds * MICROS_PER_SEC))
}

/// `Timestamp::TryConvertTimestampTZ`: returns the timestamp and any trailing zone name.
fn convert_tz<'a>(
    buf: &'a [u8],
    use_offset: bool,
    nanos: Option<&mut i32>,
) -> Result<ZonedTimestamp<'a>, TimestampCastError> {
    let plain = |timestamp| ZonedTimestamp {
        timestamp,
        has_offset: false,
        zone: None,
    };
    if let Some(timestamp) = fixed_width(buf) {
        return Ok(plain(timestamp));
    }
    let parsed = Date::try_convert(buf, false).map_err(|e| match e {
        DateCastError::IncorrectFormat => TimestampCastError::IncorrectFormat,
        DateCastError::Range => TimestampCastError::Range,
    })?;
    let len = buf.len();
    let mut pos = parsed.pos;
    let date = parsed.date;
    if pos == len {
        // a special value ("epoch", "infinity") is an instant, as if it had an offset (`TryConvertDate`)
        let plain = |timestamp| ZonedTimestamp {
            has_offset: parsed.special,
            ..plain(timestamp)
        };
        if date == Date::INFINITY {
            return Ok(plain(Timestamp::INFINITY));
        }
        if date == Date::NINFINITY {
            return Ok(plain(Timestamp::NINFINITY));
        }
        return Timestamp::from_datetime(date, Time(0))
            .map(plain)
            .ok_or(TimestampCastError::Range);
    }
    if buf[pos] == b' ' || buf[pos] == b'T' {
        pos += 1;
    }
    let rest = &buf[pos..];
    let mut time_len = 0;
    while time_len < rest.len() && is_space(rest[time_len]) {
        time_len += 1;
    }
    while time_len < rest.len() && !can_start_suffix(rest[time_len]) {
        time_len += 1;
    }
    let (time, time_pos) = Time::try_convert_interval(&rest[..time_len], false, nanos, false)
        .ok_or(TimestampCastError::IncorrectFormat)?;
    if time_pos != time_len {
        return Err(TimestampCastError::IncorrectFormat);
    }
    if time.0 > MICROS_PER_DAY {
        return Err(TimestampCastError::Range);
    }
    pos += time_pos;
    let mut result = Timestamp::from_datetime(date, time).ok_or(TimestampCastError::Range)?;
    let mut zone = None;
    let mut has_offset = false;
    if pos < len {
        if buf[pos] == b'Z' {
            pos += 1;
            has_offset = true;
        } else if let Some((hh, mm, ss)) = parse_utc_offset(buf, &mut pos, true) {
            has_offset = true;
            let delta =
                i64::from(hh) * MICROS_PER_HOUR + i64::from(mm) * MICROS_PER_MINUTE + i64::from(ss) * MICROS_PER_SEC;
            if use_offset {
                result.0 = result.0.checked_sub(delta).ok_or(TimestampCastError::Range)?;
                if !result.is_finite() {
                    return Err(TimestampCastError::Range);
                }
            }
        } else {
            if buf[pos] != b' ' {
                return Err(TimestampCastError::NonUtcTimezone);
            }
            pos += 1;
            let start = pos;
            while pos < len && is_tz_char(buf[pos]) {
                pos += 1;
            }
            if pos > start {
                zone = Some(&buf[start..pos]);
            }
        }
        while pos < len && is_space(buf[pos]) {
            pos += 1;
        }
        if pos < len {
            return Err(TimestampCastError::IncorrectFormat);
        }
    }
    Ok(ZonedTimestamp {
        timestamp: result,
        has_offset,
        zone,
    })
}

/// Parses `±H[H][[:]MM[:SS]]` at `pos` (`Timestamp::TryParseUTCOffset`); every part carries the
/// sign. On success `pos` moves past the offset.
pub(crate) fn parse_utc_offset(buf: &[u8], pos: &mut usize, strict: bool) -> Option<(i32, i32, i32)> {
    let len = buf.len();
    let at = |i: usize| buf.get(i).copied().unwrap_or(0);
    let mut cur = *pos;
    let minlen = if strict { 2 } else { 1 };
    if cur + minlen + 1 > len {
        return if strict { None } else { Some((0, 0, 0)) };
    }
    let sign = buf[cur];
    if sign != b'+' && sign != b'-' {
        return None;
    }
    let negate = |v: i32| if sign == b'-' { -v } else { v };
    cur += 1;
    if !at(cur).is_ascii_digit() {
        return None;
    }
    let mut hh = i32::from(at(cur) - b'0');
    cur += 1;
    if at(cur).is_ascii_digit() {
        hh = hh * 10 + i32::from(at(cur) - b'0');
        cur += 1;
    } else if strict {
        return None;
    }
    if hh >= 24 {
        return None;
    }
    let hh = negate(hh);
    if cur >= len {
        *pos = cur;
        return Some((hh, 0, 0));
    }
    let colons = at(cur) == b':';
    if colons {
        cur += 1;
    }
    if cur + minlen > len || !at(cur).is_ascii_digit() {
        // a trailing colon makes it no offset, and leaves the position where it was
        if colons {
            return None;
        }
        *pos = cur;
        return Some((hh, 0, 0));
    }
    let mut mm = i32::from(at(cur) - b'0');
    cur += 1;
    if at(cur).is_ascii_digit() {
        mm = mm * 10 + i32::from(at(cur) - b'0');
        cur += 1;
    } else if strict {
        return None;
    }
    if mm >= 60 {
        return None;
    }
    let mm = negate(mm);
    if cur >= len || !colons || at(cur) != b':' {
        *pos = cur;
        return Some((hh, mm, 0));
    }
    cur += 1;
    if cur + minlen > len || !at(cur).is_ascii_digit() {
        return None;
    }
    let mut ss = i32::from(at(cur) - b'0');
    cur += 1;
    if at(cur).is_ascii_digit() {
        ss = ss * 10 + i32::from(at(cur) - b'0');
        cur += 1;
    } else if strict {
        return None;
    }
    if ss >= 60 {
        return None;
    }
    *pos = cur;
    Some((hh, mm, negate(ss)))
}

/// Formats `date time[.fraction][+00]` (`StringFromTimestamp`), or `infinity`/`-infinity`.
fn format_timestamp(date: Date, time: Time, extra_nanos: i64, utc_suffix: bool) -> String {
    let mut s = String::with_capacity(32);
    let (y, m, d) = date.to_ymd();
    write_ymd(&mut s, y, m, d);
    s.push(' ');
    write_time(&mut s, time, extra_nanos);
    if utc_suffix {
        s.push_str("+00");
    }
    s
}

fn infinity_string(value: i64) -> Option<String> {
    match value {
        i64::MAX => Some("infinity".into()),
        v if v == -i64::MAX => Some("-infinity".into()),
        _ => None,
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&timestamp_to_string(self.0, false))
    }
}

/// TIMESTAMP (or with `tz`, TIMESTAMP WITH TIME ZONE: in the zone of ICU if it is loaded, else in UTC).
pub fn timestamp_to_string(micros: i64, tz: bool) -> String {
    if let Some(s) = infinity_string(micros) {
        return s;
    }
    if tz {
        return zoned_to_string(micros, 0);
    }
    let ts = Timestamp(micros);
    format_timestamp(ts.date(), ts.time(), 0, false)
}

/// TIMESTAMP_NS (or with `tz`, TIMESTAMPTZ_NS).
pub fn timestamp_ns_to_string(nanos: i64, tz: bool) -> String {
    if let Some(s) = infinity_string(nanos) {
        return s;
    }
    if tz {
        return zoned_to_string(nanos.div_euclid(NANOS_PER_MICRO), nanos.rem_euclid(NANOS_PER_MICRO));
    }
    let date = Date(nanos.div_euclid(NANOS_PER_DAY) as i32);
    let time_nanos = nanos.rem_euclid(NANOS_PER_DAY);
    format_timestamp(
        date,
        Time(time_nanos / NANOS_PER_MICRO),
        time_nanos % NANOS_PER_MICRO,
        false,
    )
}

/// A finite TIMESTAMPTZ: without ICU in UTC; with it (`ICUStrftime::CastOperation`) the local time of the zone, then
/// its offset.
fn zoned_to_string(micros: i64, extra_nanos: i64) -> String {
    let zone = crate::timezone::current();
    // `ICUStrftime::CastOperation` in another calendar: its fields, with the extended year
    if let Some([year, month, day, hour, minute, second, micros, offset]) = zone
        .as_deref()
        .and_then(|zone| crate::timezone::calendar_fields(zone, micros))
    {
        let mut s = String::with_capacity(32);
        write_ymd(&mut s, year, month, day);
        s.push(' ');
        let time =
            ((i64::from(hour) * 60 + i64::from(minute)) * 60 + i64::from(second)) * MICROS_PER_SEC + i64::from(micros);
        write_time(&mut s, Time(time), extra_nanos);
        write_utc_offset(&mut s, offset);
        return s;
    }
    let offset = zone.as_deref().map_or(0, |zone| zone.offset_at(micros));
    // the local time of an instant at the edge of the range can be outside it, as ICU's calendar fields are not
    let local = i128::from(micros) + i128::from(offset) * i128::from(MICROS_PER_SEC);
    let day = i128::from(MICROS_PER_DAY);
    let (date, time) = (Date(local.div_euclid(day) as i32), Time(local.rem_euclid(day) as i64));
    let mut s = format_timestamp(date, time, extra_nanos, false);
    write_utc_offset(&mut s, offset);
    s
}

/// TIMESTAMP_MS: converted to microseconds, then formatted; `None` if it is beyond what microseconds count
/// (`CastFromTimestampMS`, whose `CastTimestampPrecisionOperation` throws "Could not convert Timestamp to higher
/// precision.").
pub fn try_timestamp_ms_to_string(millis: i64) -> Option<String> {
    scaled_timestamp_to_string(millis, 1000)
}

/// TIMESTAMP_S: as [`try_timestamp_ms_to_string`].
pub fn try_timestamp_sec_to_string(seconds: i64) -> Option<String> {
    scaled_timestamp_to_string(seconds, MICROS_PER_SEC)
}

fn scaled_timestamp_to_string(ticks: i64, micros_per_tick: i64) -> Option<String> {
    match infinity_string(ticks) {
        Some(s) => Some(s),
        None => Some(timestamp_to_string(ticks.checked_mul(micros_per_tick)?, false)),
    }
}

/// [`try_timestamp_ms_to_string`], where a value beyond microseconds shows as its count of milliseconds.
pub fn timestamp_ms_to_string(millis: i64) -> String {
    try_timestamp_ms_to_string(millis).unwrap_or_else(|| format!("{millis} ms"))
}

/// [`try_timestamp_sec_to_string`], where a value beyond microseconds shows as its count of seconds.
pub fn timestamp_sec_to_string(seconds: i64) -> String {
    try_timestamp_sec_to_string(seconds).unwrap_or_else(|| format!("{seconds} s"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text of the fixed form gives what the same text gives the whole parser, which a space in front sends it to.
    #[test]
    fn fixed_width_texts_parse_as_the_others_do() {
        let same = |text: &str| {
            let (mut short, mut long) = (7, 7);
            let whole = format!(" {text}");
            assert_eq!(fixed_width(whole.as_bytes()), None);
            let expected = Timestamp::try_convert(whole.as_bytes(), Some(&mut long)).map_err(|e| format!("{e:?}"));
            let got = Timestamp::try_convert(text.as_bytes(), Some(&mut short)).map_err(|e| format!("{e:?}"));
            assert_eq!(got, expected, "{text}");
            assert_eq!(short, long, "{text}");
            got.is_ok()
        };
        let (mut read, mut refused) = (0, 0);
        let mut check = |text: &str| if same(text) { read += 1 } else { refused += 1 };
        for year in [
            "0000", "0001", "1582", "1899", "1900", "1970", "2000", "2009", "2024", "9999",
        ] {
            for month in ["00", "01", "02", "04", "12", "13"] {
                for day in ["00", "01", "28", "29", "30", "31", "32"] {
                    for time in [
                        "00:00:00", "23:59:59", "24:00:00", "24:00:01", "12:60:00", "12:00:60", "99:00:00",
                    ] {
                        check(&format!("{year}-{month}-{day} {time}"));
                    }
                }
            }
        }
        // every position with another character
        let text = b"2009-01-04T02:52:00";
        for at in 0..text.len() {
            for other in [
                b' ', b'-', b':', b'T', b'/', b'.', b'9', b'a', b'+', b'Z', 0, 0x80, 0xff,
            ] {
                let mut changed = text.to_vec();
                changed[at] = other;
                if let Ok(changed) = std::str::from_utf8(&changed) {
                    check(changed);
                }
            }
        }
        assert!(read > 500 && refused > 500, "{read} read, {refused} refused");
        let fast = fixed_width(text).map(|t| t.to_string());
        assert_eq!(fast.as_deref(), Some("2009-01-04 02:52:00"));
    }

    #[test]
    fn formatting_matches_pintaildb() {
        let ts = Timestamp::from_datetime(Date(8035), Time::from_hms(12, 0, 0, 123_000)).unwrap();
        assert_eq!(ts.to_string(), "1992-01-01 12:00:00.123");
        assert_eq!(Timestamp(-1).to_string(), "1969-12-31 23:59:59.999999");
        assert_eq!(Timestamp::INFINITY.to_string(), "infinity");
        assert_eq!(Timestamp::NINFINITY.to_string(), "-infinity");
        assert_eq!(
            timestamp_ns_to_string(1_577_836_800_123_456_789, false),
            "2020-01-01 00:00:00.123456789"
        );
        assert_eq!(
            timestamp_ns_to_string(1_577_836_800_000_000_001, false),
            "2020-01-01 00:00:00.000000001"
        );
        assert_eq!(timestamp_ms_to_string(1_577_836_800_123), "2020-01-01 00:00:00.123");
        assert_eq!(timestamp_sec_to_string(1_577_873_472), "2020-01-01 10:11:12");
        // beyond what microseconds count
        assert_eq!(try_timestamp_sec_to_string(1 << 62), None);
        assert_eq!(try_timestamp_ms_to_string(1 << 62), None);
        assert_eq!(timestamp_sec_to_string(1 << 62), "4611686018427387904 s");
        assert_eq!(try_timestamp_sec_to_string(i64::MAX).as_deref(), Some("infinity"));
        assert_eq!(
            timestamp_to_string(1_577_873_472_500_000, true),
            "2020-01-01 10:11:12.5+00"
        );
    }

    #[test]
    fn parsing() {
        let p = |s: &str| Timestamp::parse(s).map(|t| t.to_string());
        assert_eq!(p("1992-01-01 12:00:00.123").unwrap(), "1992-01-01 12:00:00.123");
        assert_eq!(p("1992-01-01T12:00:00Z").unwrap(), "1992-01-01 12:00:00");
        assert_eq!(p("1992-01-01").unwrap(), "1992-01-01 00:00:00");
        assert_eq!(p("1992-01-01 12:00").unwrap(), "1992-01-01 12:00:00");
        assert_eq!(p("infinity").unwrap(), "infinity");
        // Without use_offset the offset is parsed but not applied.
        assert_eq!(p("1992-01-01 12:00:00+05").unwrap(), "1992-01-01 12:00:00");
        let applied = Timestamp::try_convert_with_offset(b"1992-01-01 12:00:00+05:30", None).unwrap();
        assert_eq!(applied.to_string(), "1992-01-01 06:30:00");
        assert!(Timestamp::try_convert_with_offset(b"1992-01-01 12:00:00 Europe/Paris", None).is_err());
        assert_eq!(p("1992-01-01 12:00:00 UTC").unwrap(), "1992-01-01 12:00:00");
        assert_eq!(
            p("1992-01-01 25:00:00").unwrap_err().to_string(),
            "Conversion Error: timestamp field value out of range: \"1992-01-01 25:00:00\""
        );
        assert!(
            p("1992-01-01 12:00:00 x").is_ok(),
            "non-UTC zones are ignored unless applied"
        );
        // `CharacterIsTimeZone` takes `+`, `-` and `:` into a zone name
        assert!(p("1992-01-01 12:00:00 +").is_ok());
        assert_eq!(
            Timestamp::parse_ns("2020-01-01 00:00:00.123456789").unwrap(),
            1_577_836_800_123_456_789
        );
    }

    #[test]
    fn negative_timestamps_split_correctly() {
        let ts = Timestamp(-1);
        assert_eq!(ts.date(), Date(-1));
        assert_eq!(ts.time(), Time(MICROS_PER_DAY - 1));
        assert_eq!(Timestamp::from_datetime(ts.date(), ts.time()), Some(ts));
    }
}
