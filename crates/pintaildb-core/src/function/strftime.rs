//! `StrfTimeFormat`: dates and times written by a format.
//!
//! The format is parsed once for a vector, not for each row, and the text of a row starts from that of the row before:
//! on the same day, only the digits of the time are written again, and on another one only the digits, if every part
//! has a fixed length. A format of the date alone gives a dictionary vector of the days' texts, where a vector has few
//! of them.

use super::dates::{DAY_NAMES, MONTH_NAMES, first_of_year, iso_week, weekday_from_monday, weekday_from_sunday};
use pintaildb_common::types::{Date, LogicalType, MICROS_PER_SEC};
use pintaildb_common::vector::{SelectionVector, UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};

/// What a row's text is made from: its local date and time of day.
#[derive(Clone, Copy)]
pub(crate) enum Stamp {
    Finite {
        days: i32,
        /// The microseconds of the day.
        time: i64,
        /// The nanoseconds past the microsecond.
        nanos: i64,
        /// The seconds the zone is ahead of UTC.
        offset: i32,
    },
    /// An infinity, spelled out whatever the format.
    Infinite { positive: bool },
}

impl Stamp {
    fn infinity(positive: bool) -> &'static [u8] {
        if positive { b"infinity" } else { b"-infinity" }
    }
}

/// A specifier; `bool` tells whether its number is padded with zeros.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    // the same for the whole day, and the same offset
    ShortDayName,
    DayName,
    ShortMonthName,
    MonthName,
    Day(bool),
    SpacedDay,
    DayOfYear(bool),
    Month(bool),
    IsoWeekday,
    Weekday,
    SundayWeek(bool),
    MondayWeek(bool),
    IsoWeek(bool),
    IsoYear,
    ShortYear(bool),
    Year,
    Offset,
    ZoneName,
    // of the time of day
    Micros,
    Millis,
    Nanos,
    Hour(bool),
    Hour12(bool),
    AmPm,
    Minute(bool),
    Second(bool),
}

impl Field {
    fn of_time(self) -> bool {
        use Field::*;
        matches!(
            self,
            Micros | Millis | Nanos | Hour(_) | Hour12(_) | AmPm | Minute(_) | Second(_)
        )
    }

    /// Whether its text has the same length in every row: that of a year, for the [`REGULAR_YEARS`].
    fn fixed(self) -> bool {
        use Field::*;
        !matches!(
            self,
            DayName
                | MonthName
                | Offset
                | Day(false)
                | DayOfYear(false)
                | Month(false)
                | SundayWeek(false)
                | MondayWeek(false)
                | IsoWeek(false)
                | ShortYear(false)
                | Hour(false)
                | Hour12(false)
                | Minute(false)
                | Second(false)
        )
    }

    /// The most bytes it writes, but for the name of the zone.
    fn max_length(self) -> usize {
        use Field::*;
        match self {
            // any i32, with its sign
            Year | IsoYear => 11,
            DayName | MonthName | Nanos | Offset => 9,
            Micros => 6,
            ZoneName => 0,
            _ => 3,
        }
    }
}

/// The years whose text has four digits, as has that of the ISO year of each of their days.
const REGULAR_YEARS: std::ops::RangeInclusive<i32> = 1..=9998;

/// The most bytes of one [`Part::Literal`].
const PIECE: usize = 8;

#[derive(Clone, Copy)]
enum Part {
    /// The first bytes of these, as many as the number tells.
    Literal([u8; PIECE], u8),
    Field(Field),
}

/// A format, parsed.
#[derive(Default)]
struct Format {
    parts: Vec<Part>,
    /// Whether it has a part of the time of day.
    timed: bool,
    /// Whether it has a part of the date.
    dated: bool,
    /// Whether it has the zone's offset.
    offset: bool,
    /// Whether all parts of the time of day have the same length in every row.
    fixed_times: bool,
    /// Whether all other parts have, too, but for the years that are not [`REGULAR_YEARS`].
    fixed_dates: bool,
    /// The most bytes of a text, with the room past it that writing one takes.
    room: usize,
}

impl Format {
    fn new(format: &str, zone: &str) -> Result<Self> {
        let error = |message: String| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Failed to parse format specifier {format}: {message}"),
            )
        };
        let mut parts = Vec::new();
        let mut chars = format.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '%' {
                push_literal(&mut parts, c);
                continue;
            }
            let padded = chars.next_if_eq(&'-').is_none();
            let Some(specifier) = chars.next() else {
                return Err(error("Trailing format character %".to_string()));
            };
            use Field::*;
            let date = [Year, Month(true), Day(true)].map(|field| (field, '-'));
            let time = [Hour(true), Minute(true), Second(true)].map(|field| (field, ':'));
            let field = match specifier {
                'a' => ShortDayName,
                'A' => DayName,
                'b' | 'h' => ShortMonthName,
                'B' => MonthName,
                'c' => {
                    push_separated(&mut parts, date);
                    push_literal(&mut parts, ' ');
                    push_separated(&mut parts, time);
                    continue;
                }
                'x' => {
                    push_separated(&mut parts, date);
                    continue;
                }
                'X' => {
                    push_separated(&mut parts, time);
                    continue;
                }
                'd' => Day(padded),
                'e' => SpacedDay,
                'f' => Micros,
                'g' => Millis,
                'n' => Nanos,
                'H' => Hour(padded),
                'I' => Hour12(padded),
                'j' => DayOfYear(padded),
                'm' => Month(padded),
                'M' => Minute(padded),
                'p' => AmPm,
                'S' => Second(padded),
                'u' => IsoWeekday,
                'w' => Weekday,
                'U' => SundayWeek(padded),
                'W' => MondayWeek(padded),
                'V' => IsoWeek(padded),
                'G' => IsoYear,
                'y' => ShortYear(padded),
                'Y' => Year,
                'z' => Offset,
                'Z' => ZoneName,
                '%' => {
                    push_literal(&mut parts, '%');
                    continue;
                }
                other => {
                    return Err(error(format!("Unrecognized format for strftime/strptime: %{other}")));
                }
            };
            parts.push(Part::Field(field));
        }
        let fields = || {
            parts.iter().filter_map(|part| match part {
                Part::Field(field) => Some(*field),
                Part::Literal(..) => None,
            })
        };
        Ok(Self {
            timed: fields().any(Field::of_time),
            offset: fields().any(|field| field == Field::Offset),
            dated: fields().any(|field| !field.of_time() && !matches!(field, Field::Offset | Field::ZoneName)),
            fixed_times: fields().all(|field| !field.of_time() || field.fixed()),
            fixed_dates: fields().all(|field| field.of_time() || field.fixed()),
            room: PIECE
                + parts
                    .iter()
                    .map(|part| match part {
                        Part::Literal(_, length) => usize::from(*length),
                        Part::Field(Field::ZoneName) => zone.len(),
                        Part::Field(field) => field.max_length(),
                    })
                    .sum::<usize>(),
            parts,
        })
    }
}

fn push_literal(parts: &mut Vec<Part>, c: char) {
    for &byte in c.encode_utf8(&mut [0; 4]).as_bytes() {
        match parts.last_mut() {
            Some(Part::Literal(bytes, length)) if usize::from(*length) < PIECE => {
                bytes[usize::from(*length)] = byte;
                *length += 1;
            }
            _ => {
                let mut bytes = [0; PIECE];
                bytes[0] = byte;
                parts.push(Part::Literal(bytes, 1));
            }
        }
    }
}

fn push_separated(parts: &mut Vec<Part>, fields: [(Field, char); 3]) {
    for (at, (field, separator)) in fields.into_iter().enumerate() {
        if at > 0 {
            push_literal(parts, separator);
        }
        parts.push(Part::Field(field));
    }
}

/// `names` with zeros up to the same length.
const fn padded_names<const N: usize>(names: [&str; N]) -> [([u8; 9], u8); N] {
    let mut padded = [([0; 9], 0); N];
    let mut name = 0;
    while name < N {
        let bytes = names[name].as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            padded[name].0[at] = bytes[at];
            at += 1;
        }
        padded[name].1 = bytes.len() as u8;
        name += 1;
    }
    padded
}

const DAYS_PADDED: [([u8; 9], u8); 7] = padded_names(DAY_NAMES);
const MONTHS_PADDED: [([u8; 9], u8); 12] = padded_names(MONTH_NAMES);

/// The two digits of each number below 100.
const DIGITS: [[u8; 2]; 100] = {
    let mut digits = [[0; 2]; 100];
    let mut value = 0;
    while value < 100 {
        digits[value] = [b'0' + (value / 10) as u8, b'0' + (value % 10) as u8];
        value += 1;
    }
    digits
};

/// Bytes written one after another into a slice that has room for them, and for [`PIECE`] more.
struct Out<'a> {
    bytes: &'a mut [u8],
    at: usize,
}

impl Out<'_> {
    #[inline(always)]
    fn array<const N: usize>(&mut self, bytes: [u8; N]) {
        self.bytes[self.at..self.at + N].copy_from_slice(&bytes);
        self.at += N;
    }

    /// The first `length` of `bytes`, which are all copied: that takes no copy of any length.
    #[inline(always)]
    fn start_of<const N: usize>(&mut self, bytes: [u8; N], length: u8) {
        self.array(bytes);
        self.at = self.at - N + usize::from(length);
    }

    fn slice(&mut self, bytes: &[u8]) {
        self.bytes[self.at..self.at + bytes.len()].copy_from_slice(bytes);
        self.at += bytes.len();
    }

    /// A number below 100.
    #[inline(always)]
    fn two(&mut self, value: u32, padded: bool) {
        let digits = DIGITS[value as usize];
        if padded || value >= 10 {
            self.array(digits);
        } else {
            self.array([digits[1]]);
        }
    }

    /// A number below 1000.
    #[inline(always)]
    fn three(&mut self, value: u32, padded: bool) {
        if padded || value >= 100 {
            self.array([b'0' + (value / 100) as u8]);
            self.two(value % 100, true);
        } else {
            self.two(value, false);
        }
    }

    /// A number below 1,000,000, padded.
    #[inline(always)]
    fn six(&mut self, value: u32) {
        self.two(value / 10_000, true);
        self.two(value / 100 % 100, true);
        self.two(value % 100, true);
    }

    fn offset(&mut self, offset: i32) {
        self.array([if offset < 0 { b'-' } else { b'+' }]);
        let offset = offset.unsigned_abs();
        let (hours, minutes, seconds) = (offset / 3600, offset % 3600 / 60, offset % 60);
        self.two(hours, true);
        if minutes != 0 || seconds != 0 {
            self.array([b':']);
            self.two(minutes, true);
        }
        if seconds != 0 {
            self.array([b':']);
            self.two(seconds, true);
        }
    }

    /// Four digits for the years 0 to 9999, others in full with their sign.
    #[inline(always)]
    fn year(&mut self, year: i32) {
        if (0..=9999).contains(&year) {
            self.two(year as u32 / 100, true);
            self.two(year as u32 % 100, true);
        } else {
            self.slice(year.to_string().as_bytes());
        }
    }
}

/// Writes the texts of one format, each over that of the row before.
struct Writer<'a> {
    format: Format,
    zone: &'a str,
    /// The text that is there, if it can be used again.
    laid: Option<Laid>,
    /// Where its parts of the date and those of the time of day are.
    dates: Vec<(usize, Field)>,
    times: Vec<(usize, Field)>,
}

#[derive(Clone, Copy)]
struct Laid {
    days: i32,
    offset: i32,
    length: usize,
    /// Whether another day's parts would be in the same places.
    any_day: bool,
}

impl<'a> Writer<'a> {
    fn new(format: Format, zone: &'a str) -> Self {
        Self {
            format,
            zone,
            laid: None,
            dates: Vec::new(),
            times: Vec::new(),
        }
    }

    /// Writes the text at the start of `bytes`, of which there are the format's [`Format::room`], and gives its length.
    /// They must still have the text written before, unless [`Self::laid`] was taken back.
    #[inline]
    fn write(&mut self, bytes: &mut [u8], days: i32, time: i64, nanos: i64, offset: i32) -> usize {
        let Some(laid) = self.laid else {
            return self.write_whole(bytes, days, time, nanos, offset);
        };
        let mut out = Out { bytes, at: 0 };
        if laid.offset != offset && self.format.offset {
            return self.write_whole(out.bytes, days, time, nanos, offset);
        }
        if laid.days != days && self.format.dated {
            let day = Day::new(days);
            if !laid.any_day || !REGULAR_YEARS.contains(&day.year) {
                return self.write_whole(out.bytes, days, time, nanos, offset);
            }
            for &(at, field) in &self.dates {
                out.at = at;
                day.write(field, &mut out);
            }
            self.laid = Some(Laid { days, ..laid });
        }
        if self.format.timed {
            let clock = Clock::new(time, nanos);
            for &(at, field) in &self.times {
                out.at = at;
                clock.write(field, &mut out);
            }
        }
        laid.length
    }

    fn write_whole(&mut self, bytes: &mut [u8], days: i32, time: i64, nanos: i64, offset: i32) -> usize {
        self.dates.clear();
        self.times.clear();
        let mut out = Out { bytes, at: 0 };
        let clock = Clock::new(time, nanos);
        let day = Day::new(days);
        for &part in &self.format.parts {
            match part {
                Part::Literal(bytes, length) => out.start_of(bytes, length),
                Part::Field(Field::Offset) => out.offset(offset),
                Part::Field(Field::ZoneName) => out.slice(self.zone.as_bytes()),
                Part::Field(field) if field.of_time() => {
                    self.times.push((out.at, field));
                    clock.write(field, &mut out);
                }
                Part::Field(field) => {
                    self.dates.push((out.at, field));
                    day.write(field, &mut out);
                }
            }
        }
        self.laid = self.format.fixed_times.then_some(Laid {
            days,
            offset,
            length: out.at,
            any_day: self.format.fixed_dates && REGULAR_YEARS.contains(&day.year),
        });
        out.at
    }
}

/// A date, taken apart.
struct Day {
    days: i32,
    year: i32,
    month: i32,
    day: i32,
}

impl Day {
    #[inline(always)]
    fn new(days: i32) -> Self {
        let (year, month, day) = Date(days).to_ymd();
        Self { days, year, month, day }
    }

    fn of_year(&self) -> i32 {
        self.days.wrapping_sub(first_of_year(self.year)) + 1
    }

    #[inline(always)]
    fn write(&self, field: Field, out: &mut Out) {
        use Field::*;
        let &Self { days, year, month, day } = self;
        match field {
            ShortDayName => {
                let [a, b, c, ..] = DAYS_PADDED[weekday_from_sunday(days) as usize].0;
                out.array([a, b, c]);
            }
            DayName => {
                let (name, length) = DAYS_PADDED[weekday_from_sunday(days) as usize];
                out.start_of(name, length);
            }
            ShortMonthName => {
                let [a, b, c, ..] = MONTHS_PADDED[month as usize - 1].0;
                out.array([a, b, c]);
            }
            MonthName => {
                let (name, length) = MONTHS_PADDED[month as usize - 1];
                out.start_of(name, length);
            }
            Day(padded) => out.two(day as u32, padded),
            SpacedDay => {
                let [tens, ones] = DIGITS[day as usize];
                out.array([if day < 10 { b' ' } else { tens }, ones]);
            }
            DayOfYear(padded) => out.three(self.of_year() as u32, padded),
            Month(padded) => out.two(month as u32, padded),
            IsoWeekday => out.two(weekday_from_monday(days) as u32 + 1, false),
            Weekday => out.two(weekday_from_sunday(days) as u32, false),
            SundayWeek(padded) => {
                out.two(((self.of_year() + 6 - weekday_from_sunday(days)) / 7) as u32, padded);
            }
            MondayWeek(padded) => {
                out.two(((self.of_year() + 6 - weekday_from_monday(days)) / 7) as u32, padded);
            }
            IsoWeek(padded) => out.two(iso_week(days).1 as u32, padded),
            IsoYear => out.year(iso_week(days).0),
            // `AbsValue(year) % 100`
            ShortYear(padded) => out.two(year.unsigned_abs() % 100, padded),
            Year => out.year(year),
            _ => unreachable!("no part of the date"),
        }
    }
}

/// A time of day, taken apart.
struct Clock {
    hour: u32,
    minute: u32,
    second: u32,
    micros: u32,
    nanos: u32,
}

impl Clock {
    #[inline(always)]
    fn new(time: i64, nanos: i64) -> Self {
        let seconds = (time / MICROS_PER_SEC) as u32;
        Self {
            hour: seconds / 3600,
            minute: seconds / 60 % 60,
            second: seconds % 60,
            micros: (time % MICROS_PER_SEC) as u32,
            nanos: nanos as u32,
        }
    }

    #[inline(always)]
    fn write(&self, field: Field, out: &mut Out) {
        match field {
            Field::Hour(padded) => out.two(self.hour, padded),
            Field::Minute(padded) => out.two(self.minute, padded),
            Field::Second(padded) => out.two(self.second, padded),
            Field::Hour12(padded) => out.two((self.hour + 11) % 12 + 1, padded),
            Field::AmPm => out.array(if self.hour < 12 { *b"AM" } else { *b"PM" }),
            Field::Micros => out.six(self.micros),
            Field::Millis => out.three(self.micros / 1000, true),
            Field::Nanos => {
                out.six(self.micros);
                out.three(self.nanos, true);
            }
            _ => unreachable!("a part of the date"),
        }
    }
}

/// The text of one date and time in a zone, whose name `%Z` gives.
pub(crate) fn format_one(format: &str, days: i32, time: i64, nanos: i64, offset: i32, zone: &str) -> Result<String> {
    let format = Format::new(format, zone)?;
    let mut bytes = vec![0; format.room];
    let length = Writer::new(format, zone).write(&mut bytes, days, time, nanos, offset);
    bytes.truncate(length);
    Ok(String::from_utf8(bytes).expect("text of a format that is text"))
}

/// The [`Format::room`] of the texts written on the stack.
const SHORT: usize = 64;

/// Writes the text of each of `count` rows into `result`: `stamp` gives a row's date and time, or `None` for a NULL.
/// `constant` is whether `stamp` gives the same for all of them.
pub(crate) fn format_rows(
    formats: &Vector,
    constant: bool,
    count: usize,
    zone: &str,
    result: &mut Vector,
    mut stamp: impl FnMut(usize) -> Result<Option<Stamp>>,
) -> Result<()> {
    let one_format = formats.vector_type() == VectorType::Constant;
    let constant = constant && one_format;
    let rows = if constant { 1 } else { count };
    let texts = formats.to_unified(rows.max(1));
    if !one_format {
        result.prepare_flat(rows);
        return format_each(&texts, rows, zone, result, stamp);
    }
    if !texts.is_valid(0) {
        result.prepare_flat(rows.max(1));
        result.set_null(0, true);
        result.set_constant();
        return Ok(());
    }
    let format = match Format::new(text(&texts, 0)?, zone) {
        Ok(format) => format,
        // an error only of a row that needs the format
        Err(error) => {
            for row in 0..rows {
                if let Some(Stamp::Finite { .. }) = stamp(row)? {
                    return Err(error);
                }
            }
            Format::default()
        }
    };
    let mut writer = Writer::new(format, zone);
    let mut days = Days::default();
    if !writer.format.timed && !writer.format.offset && rows >= MIN_ROWS {
        days.write(&mut writer, rows, &mut stamp)?;
        if days.entries.len() == rows {
            *result = days.into_vector(result.logical_type().clone());
            return Ok(());
        }
    }
    result.prepare_flat(rows.max(1));
    writer.laid = None;
    let mut error = None;
    let mut next = |row: usize| {
        if error.is_some() {
            return None;
        }
        stamp(row).unwrap_or_else(|e| {
            error = Some(e);
            None
        })
    };
    if writer.format.room <= SHORT {
        // (the array keeps what a row wrote for the next)
        result.write_short_strs(rows, |row, bytes: &mut [u8; SHORT]| {
            if let Some(&entry) = days.entries.get(row) {
                let text = days.text(entry)?;
                bytes[..text.len()].copy_from_slice(text);
                return Some(text.len());
            }
            Some(match next(row)? {
                Stamp::Finite {
                    days,
                    time,
                    nanos,
                    offset,
                } => writer.write(bytes, days, time, nanos, offset),
                Stamp::Infinite { positive } => {
                    writer.laid = None;
                    let text = Stamp::infinity(positive);
                    bytes[..text.len()].copy_from_slice(text);
                    text.len()
                }
            })
        });
    } else {
        let mut bytes = vec![0; writer.format.room];
        result.write_strs(rows, |row, out| {
            if let Some(&entry) = days.entries.get(row) {
                let text = days.text(entry);
                out.extend_from_slice(text.unwrap_or_default());
                return text.is_some();
            }
            match next(row) {
                Some(Stamp::Finite {
                    days,
                    time,
                    nanos,
                    offset,
                }) => {
                    let length = writer.write(&mut bytes, days, time, nanos, offset);
                    out.extend_from_slice(&bytes[..length]);
                }
                Some(Stamp::Infinite { positive }) => out.extend_from_slice(Stamp::infinity(positive)),
                None => return false,
            }
            true
        });
    }
    if let Some(error) = error {
        return Err(error);
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

fn text(texts: &UnifiedFormat, row: usize) -> Result<&str> {
    std::str::from_utf8(texts.str_at(row)).map_err(|_| {
        Error::new(
            ErrorKind::InvalidInput,
            "Invalid unicode in the format of strftime".to_string(),
        )
    })
}

/// [`format_rows`] of a format for each row, parsed again where it is not that of the row before.
fn format_each(
    texts: &UnifiedFormat,
    rows: usize,
    zone: &str,
    result: &mut Vector,
    mut stamp: impl FnMut(usize) -> Result<Option<Stamp>>,
) -> Result<()> {
    let mut last: Option<(&[u8], Writer)> = None;
    let mut bytes = Vec::new();
    for row in 0..rows {
        let value = if texts.is_valid(row) { stamp(row)? } else { None };
        match value {
            None => result.set_null(row, true),
            Some(Stamp::Infinite { positive }) => result.set_str(row, Stamp::infinity(positive)),
            Some(Stamp::Finite {
                days,
                time,
                nanos,
                offset,
            }) => {
                let format = texts.str_at(row);
                if last.as_ref().is_none_or(|(before, _)| *before != format) {
                    let writer = Writer::new(Format::new(text(texts, row)?, zone)?, zone);
                    bytes.resize(writer.format.room, 0);
                    last = Some((format, writer));
                }
                let (_, writer) = last.as_mut().expect("set above");
                let length = writer.write(&mut bytes, days, time, nanos, offset);
                result.set_str(row, &bytes[..length]);
            }
        }
    }
    Ok(())
}

/// The fewest rows that are worth a dictionary.
const MIN_ROWS: usize = 64;
/// The days a vector remembers the entries of, by their last bits.
const DAYS: usize = 1024;

/// The texts of a format of the date alone for the first rows of a vector, each day's written once.
#[derive(Default)]
struct Days {
    /// The entry of each row.
    entries: Vec<u32>,
    /// The entries' texts, one after another, and where each ends.
    texts: Vec<u8>,
    ends: Vec<usize>,
    /// The entry of the rows that are NULL.
    null: Option<u32>,
}

impl Days {
    /// The text of an entry, `None` for that of NULL.
    fn text(&self, entry: u32) -> Option<&[u8]> {
        let at = entry as usize;
        let start = if at == 0 { 0 } else { self.ends[at - 1] };
        (self.null != Some(entry)).then(|| &self.texts[start..self.ends[at]])
    }

    fn add(&mut self, text: &[u8]) -> u32 {
        self.texts.extend_from_slice(text);
        self.ends.push(self.texts.len());
        self.ends.len() as u32 - 1
    }

    /// Finds the entry of each of `rows` rows, or only of the first ones where they have too many days for a
    /// dictionary.
    fn write(
        &mut self,
        writer: &mut Writer,
        rows: usize,
        mut stamp: impl FnMut(usize) -> Result<Option<Stamp>>,
    ) -> Result<()> {
        const NONE: u32 = u32::MAX;
        let most = rows / 4;
        let mut known = [(0i32, NONE); DAYS];
        let mut last = (0i32, NONE);
        self.entries.reserve_exact(rows);
        let mut bytes = vec![0; writer.format.room];
        for row in 0..rows {
            let value = stamp(row)?;
            let key = match value {
                Some(Stamp::Finite { days, .. }) => days,
                // no finite date
                Some(Stamp::Infinite { positive }) if positive => Date::INFINITY.0,
                Some(Stamp::Infinite { .. }) => Date::NINFINITY.0,
                None => {
                    let entry = match self.null {
                        Some(entry) => entry,
                        None => {
                            let entry = self.add(&[]);
                            self.null = Some(entry);
                            entry
                        }
                    };
                    self.entries.push(entry);
                    continue;
                }
            };
            if key != last.0 || last.1 == NONE {
                let slot = &mut known[key as usize % DAYS];
                if slot.0 != key || slot.1 == NONE {
                    let text = match value {
                        Some(Stamp::Finite { days, .. }) => {
                            let length = writer.write(&mut bytes, days, 0, 0, 0);
                            &bytes[..length]
                        }
                        _ => Stamp::infinity(key > 0),
                    };
                    // days one after another often share a text, such as that of their month
                    let entry = if last.1 != NONE && self.text(last.1) == Some(text) {
                        last.1
                    } else if self.ends.len() >= most {
                        return Ok(());
                    } else {
                        self.add(text)
                    };
                    *slot = (key, entry);
                }
                last = *slot;
            }
            self.entries.push(last.1);
        }
        Ok(())
    }

    fn into_vector(self, ty: LogicalType) -> Vector {
        let rows = self.entries.len();
        let mut values = Vector::new(ty, self.ends.len());
        values.set_strs_owned(self.texts, &self.ends);
        if let Some(entry) = self.null {
            values.set_null(entry as usize, true);
        }
        values.slice(&SelectionVector::from_vec(self.entries), rows);
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::types::{LogicalTypeId, MICROS_PER_DAY, Timestamp};
    use pintaildb_common::value::Value;
    use pintaildb_common::vector::DataChunk;

    /// Rows of a vector.
    const ROWS: usize = 512;

    /// The text by the plainest way to write each specifier, one row at a time: what the writer must give.
    fn expected(format: &str, days: i32, time: i64, nanos: i64, offset: i32, zone: &str) -> String {
        let (year, month, day) = Date(days).to_ymd();
        let (hour, minute, second) = (time / 3_600_000_000, time / 60_000_000 % 60, time / MICROS_PER_SEC % 60);
        let fraction = time % MICROS_PER_SEC;
        let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
        let day_of_year = days.wrapping_sub(first_of_year(year)) + 1;
        let (sunday, monday) = (weekday_from_sunday(days), weekday_from_monday(days));
        let (iso_year, iso) = iso_week(days);
        let again = |format: &str| expected(format, days, time, nanos, offset, zone);
        let of_year = |year: i32| {
            if year < 0 {
                year.to_string()
            } else {
                format!("{year:04}")
            }
        };
        let mut out = String::new();
        let mut chars = format.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            let padded = chars.next_if_eq(&'-').is_none();
            let pad = |value: i64, width: usize| format!("{value:0width$}", width = if padded { width } else { 0 });
            out += &match chars.next().unwrap() {
                'a' => DAY_NAMES[sunday as usize][..3].to_string(),
                'A' => DAY_NAMES[sunday as usize].to_string(),
                'b' | 'h' => MONTH_NAMES[month as usize - 1][..3].to_string(),
                'B' => MONTH_NAMES[month as usize - 1].to_string(),
                'c' => again("%Y-%m-%d %H:%M:%S"),
                'x' => again("%Y-%m-%d"),
                'X' => again("%H:%M:%S"),
                'd' => pad(i64::from(day), 2),
                'e' => format!("{day:2}"),
                'f' => format!("{fraction:06}"),
                'g' => format!("{:03}", fraction / 1000),
                'n' => format!("{:09}", fraction * 1000 + nanos),
                'H' => pad(hour, 2),
                'I' => pad(hour12, 2),
                'j' => pad(i64::from(day_of_year), 3),
                'm' => pad(i64::from(month), 2),
                'M' => pad(minute, 2),
                'p' => if hour < 12 { "AM" } else { "PM" }.to_string(),
                'S' => pad(second, 2),
                'u' => (monday + 1).to_string(),
                'w' => sunday.to_string(),
                'U' => pad(i64::from((day_of_year + 6 - sunday) / 7), 2),
                'W' => pad(i64::from((day_of_year + 6 - monday) / 7), 2),
                'V' => pad(i64::from(iso), 2),
                'G' => of_year(iso_year),
                'y' => pad(i64::from(year.unsigned_abs() % 100), 2),
                'Y' => of_year(year),
                'z' => {
                    let sign = if offset < 0 { '-' } else { '+' };
                    let offset = offset.unsigned_abs();
                    let mut text = format!("{sign}{:02}", offset / 3600);
                    if !offset.is_multiple_of(3600) {
                        text += &format!(":{:02}", offset % 3600 / 60);
                    }
                    if !offset.is_multiple_of(60) {
                        text += &format!(":{:02}", offset % 60);
                    }
                    text
                }
                'Z' => zone.to_string(),
                '%' => "%".to_string(),
                other => panic!("%{other}"),
            };
        }
        out
    }

    /// Every specifier alone and without padding, and formats of several, short and long.
    fn formats() -> Vec<String> {
        let specifiers = "aAbhBcxXdefgnHIjmMpSuwUWVGyYzZ%";
        let mut formats: Vec<String> = specifiers
            .chars()
            .flat_map(|c| [format!("%{c}"), format!("%-{c}")])
            .collect();
        formats.extend(
            [
                "",
                "no specifier",
                "%Y-%m",
                "%Y-%m-%d %H:%M:%S.%f",
                "%A, %d %B %Y",
                "%-d.%-m.%Y %-H:%M",
                "%H%M%%%d é %j",
                "%a %b %e %I:%M:%S.%g %p %Z %G-W%V-%u",
                "%A %B %A %B %A %B %A %B %c %n, a format longer than what is written on the stack, %H",
            ]
            .map(String::from),
        );
        formats
    }

    /// Numbers that look random.
    fn mixed(at: usize) -> u64 {
        let mut x = (at as u64).wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x >> 31;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^ (x >> 29)
    }

    /// Microseconds: one day after another, days in any order, the same day, few months, and all years there are.
    fn micros(kind: usize) -> Vec<i64> {
        let first = 18_600 * MICROS_PER_DAY;
        (0..ROWS)
            .map(|row| {
                let random = mixed(row);
                let time = (random >> 8) as i64 % MICROS_PER_DAY;
                match kind {
                    0 => first + row as i64 * 599_999_999,
                    1 => first + (random % 40) as i64 * MICROS_PER_DAY + time,
                    2 => first + time,
                    3 => (random % 30_000) as i64 * MICROS_PER_DAY + time,
                    // around the years 0 and 10000, in turn
                    4 => {
                        [-719_528, 2_932_896][row % 2] * MICROS_PER_DAY + (random % 900) as i64 * MICROS_PER_DAY + time
                    }
                    _ => (random as i64) / 2 - (row as i64 % 3) * (i64::MAX / 4),
                }
            })
            .collect()
    }

    /// How a row is left out or infinite, if it is.
    fn special(row: usize) -> Option<Option<bool>> {
        match row % 23 {
            3 => Some(None),
            7 => Some(Some(true)),
            11 => Some(Some(false)),
            _ => None,
        }
    }

    fn check(value: &Vector, format: &str, expect: impl Fn(usize) -> Option<String>) {
        let texts = Vector::constant(&Value::varchar(format));
        let expected: Vec<Option<String>> = (0..ROWS).map(expect).collect();
        // the format first, as it may be too
        for columns in [vec![value.clone(), texts.clone()], vec![texts, value.clone()]] {
            let mut result = Vector::new(LogicalType::VARCHAR, ROWS);
            super::super::dates::strftime(&DataChunk::from_columns(columns, ROWS), &mut result).unwrap();
            for (row, expected) in expected.iter().enumerate() {
                let got = result.str_at(row).map(|text| std::str::from_utf8(text).unwrap());
                assert_eq!(
                    got,
                    expected.as_deref(),
                    "{format:?} of row {row} of {}",
                    value.logical_type()
                );
            }
        }
    }

    #[test]
    fn texts_are_those_of_each_specifier_alone() {
        for kind in 0..6 {
            let micros = micros(kind);
            for specials in [false, true] {
                let special = |row: usize| specials.then(|| special(row)).flatten();
                let words = |positive: bool| if positive { "infinity" } else { "-infinity" }.to_string();
                for id in [
                    LogicalTypeId::Date,
                    LogicalTypeId::Timestamp,
                    LogicalTypeId::TimestampTz,
                    LogicalTypeId::TimestampNs,
                    LogicalTypeId::TimestampTzNs,
                ] {
                    let ty = LogicalType::new(id);
                    let nanoseconds = matches!(id, LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs);
                    let zone = match id {
                        LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs => "UTC",
                        _ => "",
                    };
                    // years far away don't fit the nanoseconds of 64 bits, nor do those above fit the type's ends
                    let raw = |row: usize| match special(row) {
                        Some(Some(positive)) => {
                            if positive {
                                i64::MAX
                            } else {
                                -i64::MAX
                            }
                        }
                        _ if nanoseconds => (micros[row] % (i64::MAX / 1000)) * 1000 + (mixed(row) % 1000) as i64,
                        _ => micros[row],
                    };
                    let days = |row: usize| micros[row].div_euclid(MICROS_PER_DAY) as i32;
                    let mut value = if id == LogicalTypeId::Date {
                        Vector::from_fn(ty, ROWS, |row| match special(row) {
                            Some(Some(positive)) => {
                                if positive {
                                    i32::MAX
                                } else {
                                    -i32::MAX
                                }
                            }
                            // a DATE has more years than a TIMESTAMP
                            _ if kind == 5 => days(row).saturating_mul(18),
                            _ => days(row),
                        })
                    } else {
                        Vector::from_fn(ty, ROWS, raw)
                    };
                    (0..ROWS)
                        .filter(|&row| special(row) == Some(None))
                        .for_each(|row| value.set_null(row, true));
                    for format in formats() {
                        check(&value, &format, |row| match special(row) {
                            Some(None) => None,
                            Some(Some(positive)) => Some(words(positive)),
                            None if id == LogicalTypeId::Date => {
                                let days = if kind == 5 {
                                    days(row).saturating_mul(18)
                                } else {
                                    days(row)
                                };
                                Some(expected(&format, days, 0, 0, 0, ""))
                            }
                            None => {
                                let (micros, nanos) = if nanoseconds {
                                    (raw(row).div_euclid(1000), raw(row).rem_euclid(1000))
                                } else {
                                    (raw(row), 0)
                                };
                                assert!(Timestamp(raw(row)).is_finite());
                                let days = micros.div_euclid(MICROS_PER_DAY) as i32;
                                Some(expected(
                                    &format,
                                    days,
                                    micros.rem_euclid(MICROS_PER_DAY),
                                    nanos,
                                    0,
                                    zone,
                                ))
                            }
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn a_format_and_an_offset_of_each_row() {
        let formats = formats();
        let zone = "Asia/Kolkata";
        let offsets = [0, 19_800, -12_600, 3_600, -17_762, 45];
        let micros = micros(1);
        let of = |row: usize| (micros[row], offsets[mixed(row) as usize % offsets.len()]);
        let stamp = |row: usize| {
            let (micros, offset) = of(row);
            Ok(match special(row) {
                Some(None) => None,
                Some(Some(positive)) => Some(Stamp::Infinite { positive }),
                None => Some(Stamp::Finite {
                    days: micros.div_euclid(MICROS_PER_DAY) as i32,
                    time: micros.rem_euclid(MICROS_PER_DAY),
                    nanos: 0,
                    offset,
                }),
            })
        };
        // runs of a format, and one for all rows
        let mut each = Vector::new(LogicalType::VARCHAR, ROWS);
        (0..ROWS).for_each(|row| each.set_str(row, formats[row / 5 % formats.len()].as_bytes()));
        let one = |format: &String| (Vector::constant(&Value::varchar(format)), Some(format.clone()));
        for (texts, single) in std::iter::once((each, None)).chain(formats.iter().map(one)) {
            let mut result = Vector::new(LogicalType::VARCHAR, ROWS);
            format_rows(&texts, false, ROWS, zone, &mut result, stamp).unwrap();
            for row in 0..ROWS {
                let format = single.as_ref().unwrap_or(&formats[row / 5 % formats.len()]);
                let (micros, offset) = of(row);
                let expect = match special(row) {
                    Some(None) => None,
                    Some(Some(positive)) => Some(if positive { "infinity" } else { "-infinity" }.to_string()),
                    None => {
                        let (days, time) = (micros.div_euclid(MICROS_PER_DAY), micros.rem_euclid(MICROS_PER_DAY));
                        Some(expected(format, days as i32, time, 0, offset, zone))
                    }
                };
                assert_eq!(
                    result.str_at(row),
                    expect.as_ref().map(|text| text.as_bytes()),
                    "{format:?}, {row}"
                );
            }
        }
    }

    #[test]
    fn few_days_give_a_dictionary_and_wrong_formats_an_error() {
        let run = |format: &Value, value: Vector| {
            let mut result = Vector::new(LogicalType::VARCHAR, ROWS);
            let columns = vec![value, Vector::constant(format)];
            super::super::dates::strftime(&DataChunk::from_columns(columns, ROWS), &mut result)?;
            Ok::<_, Error>(result)
        };
        let dates = |of: fn(usize) -> i32| Vector::from_fn(LogicalType::DATE, ROWS, of);
        let (few, many, infinite) = (
            dates(|row| row as i32 / 7),
            dates(|row| row as i32 * 40),
            dates(|_| i32::MAX),
        );
        let months = run(&Value::varchar("%Y-%m"), few.clone()).unwrap();
        // 74 days, 3 months
        assert_eq!(months.dictionary().expect("a dictionary").1.capacity(), 3);
        assert!(run(&Value::varchar("%Y-%m"), many).unwrap().dictionary().is_none());
        for (format, message) in [
            (
                "%Y %",
                "Failed to parse format specifier %Y %: Trailing format character %",
            ),
            (
                "%Q%",
                "Failed to parse format specifier %Q%: Unrecognized format for strftime/strptime: %Q",
            ),
        ] {
            let error = run(&Value::varchar(format), few.clone()).unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
            // no row needs the format
            assert_eq!(
                run(&Value::varchar(format), infinite.clone()).unwrap().str_at(9),
                Some(&b"infinity"[..])
            );
        }
        assert_eq!(run(&Value::null(LogicalType::VARCHAR), few).unwrap().str_at(9), None);
        let same = Vector::constant(&Value::date(Date(0)));
        let result = run(&Value::varchar("%d/%m"), same).unwrap();
        assert_eq!(
            (result.vector_type(), result.str_at(5)),
            (VectorType::Constant, Some(&b"01/01"[..]))
        );
    }
}
