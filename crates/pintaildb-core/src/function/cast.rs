// Ported from cpp-baseline/src/function/cast/{default_casts,numeric_casts,string_cast,
// vector_cast_helpers}.cpp and cpp-baseline/src/include/pintaildb/common/operator/{numeric_cast,
// integer_cast_operator,cast_operators}.hpp @ rust-port-baseline
//
//! Vector casts (`CastFunctionSet::GetCastFunction` + the default cast functions): between the
//! numeric types and BOOLEAN, from anything to VARCHAR, and from VARCHAR to the numeric types
//! and BOOLEAN. [`super::time_casts`] has the temporal types, BLOB and UUID, and
//! [`super::bit_casts`] has BIT and BIGNUM. The casts of the types that are not ported yet fail
//! as not ported.

use super::{bit_casts, nested_casts, nested_text, time_casts, variant};
use pintaildb_common::executor;
use pintaildb_common::string_cast::{
    append_blob, append_decimal, append_double, append_float, append_hugeint, append_uhugeint, format_double,
    format_float, uuid_text, write_date, write_decimal, write_integer, write_interval, write_time, write_time_tz,
    write_timestamp, write_timestamp_ns, write_timestamp_tz, write_unsigned,
};
use pintaildb_common::types::bit::{bit_length, get_bit};
use pintaildb_common::types::{
    Date, Interval, LogicalType, LogicalTypeId, MICROS_PER_SEC, NANOS_PER_MICRO, NativeType, PhysicalType, Time,
    TimeTz, Timestamp,
};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};

/// A number on its way between two numeric types.
#[derive(Clone, Copy)]
enum Number {
    Int(i128),
    UHuge(u128),
    Float(f32),
    Double(f64),
}

/// The numeric types (and BOOLEAN), with the conversions `TryCastWithOverflowCheck` performs.
trait CastNumber: NativeType {
    fn to_number(self) -> Number;
    fn from_number(n: Number) -> Option<Self>;
    /// `ConvertToString::Operation`, for error messages.
    fn render(self) -> String;
    /// For an integer type and a flat `result` of one, or of doubles: every value of `source` into the rows of `result`
    /// from the first on, cut to the type of `result`, and whether each fits that type; into doubles by way of 64 bits,
    /// and whether each fits those. `None`, with nothing written, for other types. A loop without a branch on the
    /// values, which a value that doesn't fit only marks.
    fn cast_integers(_source: &[Self], _result: &mut Vector) -> Option<bool> {
        None
    }
}

/// `TryCastWithOverflowCheckFloat`: floats round half to even (`nearbyint`), and the rounded
/// value must fit `[min, max)`.
fn round_into_range(value: f64, min: f64, max: f64) -> Option<f64> {
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round_ties_even();
    (rounded >= min && rounded < max).then_some(rounded)
}

macro_rules! integer_cast_number {
    ($($t:ty),*) => {$(
        impl CastNumber for $t {
            fn to_number(self) -> Number {
                Number::Int(self as i128)
            }
            fn from_number(n: Number) -> Option<Self> {
                // the exclusive bounds of the type, as floats
                #[allow(unused_comparisons)]
                let max = if <$t>::MIN < 0 { -(<$t>::MIN as f64) } else { <$t>::MAX as f64 + 1.0 };
                let min = <$t>::MIN as f64;
                match n {
                    Number::Int(v) => <$t>::try_from(v).ok(),
                    Number::UHuge(v) => <$t>::try_from(v).ok(),
                    Number::Float(v) => {
                        let (min, max) = (min as f32, max as f32);
                        if !v.is_finite() {
                            return None;
                        }
                        let rounded = v.round_ties_even();
                        (rounded >= min && rounded < max).then_some(rounded as $t)
                    }
                    Number::Double(v) => round_into_range(v, min, max).map(|r| r as $t),
                }
            }
            fn render(self) -> String {
                self.to_string()
            }
            fn cast_integers(source: &[Self], result: &mut Vector) -> Option<bool> {
                macro_rules! cut {
                    ($r:ty) => {{
                        let out = &mut result.data_mut::<$r>()[..source.len()];
                        // between types both signed or both unsigned, every value fits one as wide or wider; one
                        // narrower takes those that the least value of it, taken away, leaves below 2 to the power of
                        // its bits (a value past it, or below the least, leaves one at or above that, or negative).
                        // These are gathered with an or, in a loop of nothing else.
                        #[allow(unused_comparisons)]
                        if (<$t>::MIN == 0) == (<$r>::MIN == 0) {
                            if std::mem::size_of::<$r>() >= std::mem::size_of::<$t>() {
                                for (cut, &value) in out.iter_mut().zip(source) {
                                    *cut = value as $r;
                                }
                                return Some(true);
                            }
                            let bias = (<$r>::MIN as $t).wrapping_neg();
                            let mut above: $t = 0;
                            for (cut, &value) in out.iter_mut().zip(source) {
                                *cut = value as $r;
                                above |= value.wrapping_add(bias);
                            }
                            return Some(above.checked_shr(<$r>::BITS) == Some(0));
                        }
                        let mut fit = true;
                        for (cut, &value) in out.iter_mut().zip(source) {
                            *cut = value as $r;
                            // the same value back, with the sign it had: a value past the type comes back
                            // another, or (between types as wide) with the other sign
                            #[allow(unused_comparisons)]
                            let same = (*cut as $t == value) & ((*cut < 0) == (value < 0));
                            fit &= same;
                        }
                        Some(fit)
                    }};
                }
                match result.physical_type() {
                    PhysicalType::Int8 => cut!(i8),
                    PhysicalType::Int16 => cut!(i16),
                    PhysicalType::Int32 => cut!(i32),
                    PhysicalType::Int64 => cut!(i64),
                    PhysicalType::Int128 => cut!(i128),
                    PhysicalType::UInt8 => cut!(u8),
                    PhysicalType::UInt16 => cut!(u16),
                    PhysicalType::UInt32 => cut!(u32),
                    PhysicalType::UInt64 => cut!(u64),
                    PhysicalType::UInt128 => cut!(u128),
                    PhysicalType::Double => {
                        let out = &mut result.data_mut::<f64>()[..source.len()];
                        if std::mem::size_of::<$t>() <= std::mem::size_of::<i64>() {
                            for (double, &value) in out.iter_mut().zip(source) {
                                *double = value as f64;
                            }
                            return Some(true);
                        }
                        // 128 bits take a call for each value, also where a branch tells those that fit 64, which the
                        // compiler makes one with the others
                        let mut fit = true;
                        for (double, &value) in out.iter_mut().zip(source) {
                            let narrow = value as i64;
                            *double = narrow as f64;
                            fit &= narrow as $t == value;
                        }
                        Some(fit)
                    }
                    _ => None,
                }
            }
        }
    )*};
}
integer_cast_number!(i8, i16, i32, i64, i128, u8, u16, u32, u64);

impl CastNumber for u128 {
    fn to_number(self) -> Number {
        Number::UHuge(self)
    }
    fn from_number(n: Number) -> Option<Self> {
        let max = 2f64.powi(128);
        match n {
            Number::Int(v) => u128::try_from(v).ok(),
            Number::UHuge(v) => Some(v),
            Number::Float(v) => round_into_range(v as f64, 0.0, max).map(|r| r as u128),
            Number::Double(v) => round_into_range(v, 0.0, max).map(|r| r as u128),
        }
    }
    fn render(self) -> String {
        self.to_string()
    }
}

impl CastNumber for bool {
    fn to_number(self) -> Number {
        Number::Int(self as i128)
    }
    fn from_number(n: Number) -> Option<Self> {
        Some(match n {
            Number::Int(v) => v != 0,
            Number::UHuge(v) => v != 0,
            Number::Float(v) => v != 0.0,
            Number::Double(v) => v != 0.0,
        })
    }
    fn render(self) -> String {
        self.to_string()
    }
}

impl CastNumber for f32 {
    fn to_number(self) -> Number {
        Number::Float(self)
    }
    fn from_number(n: Number) -> Option<Self> {
        match n {
            // every integer rounds once
            Number::Int(v) => Some(v as f32),
            Number::UHuge(v) => Some(v as f32),
            Number::Float(v) => Some(v),
            Number::Double(v) => {
                let result = v as f32;
                // infinities and NaN stay what they are; a finite double must fit
                (!v.is_finite() || result.is_finite()).then_some(result)
            }
        }
    }
    fn render(self) -> String {
        format_float(self)
    }
}

impl CastNumber for f64 {
    fn to_number(self) -> Number {
        Number::Double(self)
    }
    fn from_number(n: Number) -> Option<Self> {
        Some(match n {
            Number::Int(v) => int_to_double(v),
            Number::UHuge(v) => uhuge_to_double(v),
            Number::Float(v) => v as f64,
            Number::Double(v) => v,
        })
    }
    fn render(self) -> String {
        format_double(self)
    }
}

/// `CastBigintToFloating`: a (U)HUGEINT as a double, rounded once.
fn huge_to_double(value: i128) -> f64 {
    value as f64
}

pub(super) fn uhuge_to_double(value: u128) -> f64 {
    value as f64
}

/// An integer as a double: 64-bit values convert directly, wider ones like `Hugeint::TryCast`.
pub(crate) fn int_to_double(value: i128) -> f64 {
    match i64::try_from(value) {
        Ok(v) => v as f64,
        Err(_) => huge_to_double(value),
    }
}

/// How a failed row is handled: an error (CAST) or NULL (TRY_CAST).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastMode {
    Strict,
    Try,
}

pub(crate) fn conversion_error(message: String) -> Error {
    Error::new(ErrorKind::Conversion, message)
}

fn numeric_to_numeric<S: CastNumber, T: CastNumber>(
    source: &Vector,
    result: &mut Vector,
    count: usize,
    mode: CastMode,
) -> Result<()> {
    // integers side by side that all fit are only cut to their type; a value that doesn't fit, which may be what
    // the row of a NULL holds, leaves the cast to the loop that tells which
    if source.vector_type() == VectorType::Flat {
        result.prepare_flat(count);
        if S::cast_integers(&source.data::<S>()[..count], result) == Some(true) {
            *result.validity_mut() = source.validity().clone();
            return Ok(());
        }
    }
    // a dictionary's integers, without NULLs (a join's rows of its probe side): those of the rows taken side by
    // side, then cut as above
    if source.vector_type() == VectorType::Dictionary {
        let unified = source.to_unified(count);
        if let (true, Some(indices)) = (unified.validity.all_valid(), unified.sel.indices()) {
            let data = unified.data::<S>();
            let values: Vec<S> = indices[..count].iter().map(|&index| data[index as usize]).collect();
            result.prepare_flat(count);
            if S::cast_integers(&values, result) == Some(true) {
                return Ok(());
            }
        }
    }
    executor::unary_fallible::<S, T>(source, result, count, |v| match T::from_number(v.to_number()) {
        Some(r) => Ok(Some(r)),
        None if mode == CastMode::Try => Ok(None),
        None => Err(conversion_error(format!(
            "Type {} with value {} can't be cast because the value is out of range for the destination type {}",
            S::PHYSICAL,
            v.render(),
            T::PHYSICAL
        ))),
    })
}

/// Dispatches a numeric cast on the target's physical type.
fn numeric_to<S: CastNumber>(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    match result.physical_type() {
        PhysicalType::Bool => numeric_to_numeric::<S, bool>(source, result, count, mode),
        PhysicalType::Int8 => numeric_to_numeric::<S, i8>(source, result, count, mode),
        PhysicalType::Int16 => numeric_to_numeric::<S, i16>(source, result, count, mode),
        PhysicalType::Int32 => numeric_to_numeric::<S, i32>(source, result, count, mode),
        PhysicalType::Int64 => numeric_to_numeric::<S, i64>(source, result, count, mode),
        PhysicalType::Int128 => numeric_to_numeric::<S, i128>(source, result, count, mode),
        PhysicalType::UInt8 => numeric_to_numeric::<S, u8>(source, result, count, mode),
        PhysicalType::UInt16 => numeric_to_numeric::<S, u16>(source, result, count, mode),
        PhysicalType::UInt32 => numeric_to_numeric::<S, u32>(source, result, count, mode),
        PhysicalType::UInt64 => numeric_to_numeric::<S, u64>(source, result, count, mode),
        PhysicalType::UInt128 => numeric_to_numeric::<S, u128>(source, result, count, mode),
        PhysicalType::Float => numeric_to_numeric::<S, f32>(source, result, count, mode),
        PhysicalType::Double => numeric_to_numeric::<S, f64>(source, result, count, mode),
        _ => unreachable!("numeric_to with a non-numeric target"),
    }
}

/// The state of `IntegerCastLoop` with `IntegerDecimalCastOperation`: the integer part, the
/// fraction's digits and how many there are.
#[derive(Default)]
struct IntegerDecimal {
    result: i128,
    decimal: i128,
    decimal_digits: u32,
    /// `HugeIntCastData`: a fraction that does not fit a HUGEINT fails the cast instead of
    /// being cut short
    hugeint: bool,
}

impl IntegerDecimal {
    fn handle_digit(&mut self, digit: u8, negative: bool) -> bool {
        let digit = digit as i128;
        let next = self.result.checked_mul(10).and_then(|r| {
            if negative {
                r.checked_sub(digit)
            } else {
                r.checked_add(digit)
            }
        });
        match next {
            Some(r) => {
                self.result = r;
                true
            }
            None => false,
        }
    }

    fn handle_decimal(&mut self, digit: u8) -> bool {
        // digits past this position cannot affect the result for any i16 exponent
        const MAX_DECIMAL_DIGITS: u32 = 32768;
        if self.decimal_digits == MAX_DECIMAL_DIGITS {
            return true;
        }
        if self.decimal > (i128::MAX - digit as i128) / 10 {
            return !self.hugeint;
        }
        self.decimal_digits += 1;
        self.decimal = self.decimal * 10 + digit as i128;
        true
    }

    fn handle_exponent(&mut self, exponent: i16, negative: bool) -> bool {
        let mut e = exponent;
        if e < 0 {
            while e < 0 {
                e += 1;
                self.decimal = self.result % 10;
                self.result /= 10;
                if self.result == 0 && self.decimal == 0 {
                    break;
                }
            }
            self.decimal = self.decimal.abs();
            self.decimal_digits = 1;
            return self.finalize(negative);
        }
        while self.result != 0 && e > 0 {
            e -= 1;
            match self.result.checked_mul(10) {
                Some(r) => self.result = r,
                None => return false,
            }
        }
        if self.decimal == 0 {
            return self.finalize(negative);
        }
        // shift the fraction's digits that the exponent moves into the integer part
        let mut shift = exponent as i64 - self.decimal_digits as i64;
        let mut remainder = 0;
        if shift < 0 {
            if ((-shift) as u64) < 38 {
                let mut power: i128 = 1;
                while shift < 0 {
                    shift += 1;
                    power *= 10;
                }
                remainder = self.decimal % power;
                self.decimal /= power;
            } else {
                remainder = self.decimal;
                self.decimal = 0;
            }
        } else {
            while shift > 0 {
                shift -= 1;
                match self.decimal.checked_mul(10) {
                    Some(d) => self.decimal = d,
                    None => return false,
                }
            }
        }
        self.decimal_digits = self.decimal_digits.wrapping_sub(exponent as u32);
        let next = if negative {
            self.result.checked_sub(self.decimal)
        } else {
            self.result.checked_add(self.decimal)
        };
        match next {
            Some(r) => self.result = r,
            None => return false,
        }
        self.decimal = remainder;
        self.finalize(negative)
    }

    /// Rounds on the first fractional digit (half away from zero).
    fn finalize(&mut self, negative: bool) -> bool {
        while self.decimal > 10 {
            self.decimal /= 10;
            self.decimal_digits = self.decimal_digits.wrapping_sub(1);
        }
        if self.decimal_digits == 1 && self.decimal >= 5 {
            let next = if negative {
                self.result.checked_sub(1)
            } else {
                self.result.checked_add(1)
            };
            match next {
                Some(r) => self.result = r,
                None => return false,
            }
        }
        true
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// `IntegerCastLoop<IntegerDecimalCastData, NEGATIVE, ALLOW_EXPONENT=true>` (non-strict).
fn integer_cast_loop(buf: &[u8], negative: bool, allow_exponent: bool, state: &mut IntegerDecimal) -> bool {
    let start = if negative || buf[0] == b'+' { 1 } else { 0 };
    let mut pos = start;
    let len = buf.len();
    while pos < len {
        let c = buf[pos];
        if !c.is_ascii_digit() {
            if c == b'.' {
                let number_before_period = pos > start;
                pos += 1;
                let start_digit = pos;
                while pos < len && buf[pos].is_ascii_digit() {
                    if allow_exponent {
                        if !state.handle_decimal(buf[pos] - b'0') {
                            return false;
                        }
                    } else {
                        // the exponent itself takes no decimals
                        return false;
                    }
                    pos += 1;
                    if pos != len && buf[pos] == b'_' {
                        pos += 1;
                        if pos == len || !buf[pos].is_ascii_digit() {
                            return false;
                        }
                    }
                }
                // "1." and ".1" are numbers, "." is not
                if !(number_before_period || pos > start_digit) {
                    return false;
                }
                if pos >= len {
                    break;
                }
            }
            if is_space(buf[pos]) {
                if pos == start {
                    return false;
                }
                // only trailing spaces may follow
                while pos + 1 < len {
                    pos += 1;
                    if !is_space(buf[pos]) {
                        return false;
                    }
                }
                pos = len;
                break;
            }
            if allow_exponent && (buf[pos] == b'e' || buf[pos] == b'E') {
                if pos == start {
                    return false;
                }
                pos += 1;
                if pos >= len {
                    return false;
                }
                let mut exponent = IntegerDecimal::default();
                let exponent_negative = buf[pos] == b'-';
                if !integer_cast_loop(&buf[pos..], exponent_negative, false, &mut exponent) {
                    return false;
                }
                let Ok(exponent) = i16::try_from(exponent.result) else {
                    return false;
                };
                return state.handle_exponent(exponent, negative);
            }
            return false;
        }
        if !state.handle_digit(c - b'0', negative) {
            return false;
        }
        pos += 1;
        if pos != len && buf[pos] == b'_' {
            pos += 1;
            if pos == len || !buf[pos].is_ascii_digit() {
                return false;
            }
        }
    }
    if allow_exponent && !state.finalize(negative) {
        return false;
    }
    pos > start
}

/// `IntegerHexCastLoop` / `IntegerBinaryCastLoop`: `buf` starts after the leading `0`.
fn integer_radix_loop(buf: &[u8], radix: u32) -> Option<i128> {
    let mut result: i128 = 0;
    let mut pos = 1;
    if pos >= buf.len() {
        return None;
    }
    while pos < buf.len() {
        let digit = (buf[pos] as char).to_digit(radix)?;
        pos += 1;
        if pos != buf.len() && buf[pos] == b'_' {
            pos += 1;
            if pos == buf.len() || (buf[pos] as char).to_digit(radix).is_none() {
                return None;
            }
        }
        result = result.checked_mul(radix as i128)?.checked_add(digit as i128)?;
    }
    Some(result)
}

/// A UHUGEINT from a string, for values no `i128` holds: a hex or binary literal, or digits with
/// an optional fraction and exponent, rounding half up.
fn try_cast_string_to_uhugeint(input: &[u8]) -> Option<u128> {
    let text = std::str::from_utf8(input)
        .ok()?
        .trim_matches(|c: char| c.is_ascii() && is_space(c as u8));
    let radix_literal = |prefixes: [&str; 2]| prefixes.iter().find_map(|p| text.strip_prefix(p));
    // underscores only go between digits
    let separated = |digits: &str| !digits.starts_with('_') && !digits.ends_with('_') && !digits.contains("__");
    for (prefixes, radix) in [(["0x", "0X"], 16), (["0b", "0B"], 2)] {
        if let Some(digits) = radix_literal(prefixes) {
            return separated(digits)
                .then(|| u128::from_str_radix(&digits.replace('_', ""), radix).ok())
                .flatten();
        }
    }
    let text = text.strip_prefix('+').unwrap_or(text);
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(i) => (&text[..i], text[i + 1..].parse::<i16>().ok()? as i32),
        None => (text, 0),
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits: Vec<u8> = integer.bytes().chain(fraction.bytes()).filter(|c| *c != b'_').collect();
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) || !separated(integer) || !separated(fraction) {
        return None;
    }
    // the exponent moves the decimal point
    let point = integer.bytes().filter(|c| *c != b'_').count() as i64 + exponent as i64;
    let mut value: u128 = 0;
    for position in 0..point.max(0) {
        let digit = digits.get(position as usize).map_or(0, |d| d - b'0');
        value = value.checked_mul(10)?.checked_add(digit as u128)?;
    }
    if point >= 0 && digits.get(point as usize).is_some_and(|d| *d >= b'5') {
        value = value.checked_add(1)?;
    }
    Some(value)
}

/// `TryIntegerCast` (non-strict): the integer a string spells, rounding a fraction.
pub fn try_cast_string_to_integer(input: &[u8]) -> Option<i128> {
    string_to_integer(input, false)
}

/// `TryCast::Operation(string_t, hugeint_t &)`.
pub fn try_cast_string_to_hugeint(input: &[u8]) -> Option<i128> {
    string_to_integer(input, true)
}

fn string_to_integer(input: &[u8], hugeint: bool) -> Option<i128> {
    plain_integer(input).or_else(|| any_integer(input, hugeint))
}

/// An integer written as at most 18 digits with an optional `-`, and nothing else: what most text that is read as an
/// integer looks like, read in one pass. `None` for anything else, which [`any_integer`] reads.
#[inline]
fn plain_integer(input: &[u8]) -> Option<i128> {
    let (negative, digits) = match input.split_first()? {
        (b'-', rest) => (true, rest),
        _ => (false, input),
    };
    if digits.is_empty() || digits.len() > 18 {
        return None;
    }
    let mut value: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(b - b'0');
    }
    Some(i128::from(if negative { -value } else { value }))
}

/// [`string_to_integer`] of any text.
fn any_integer(input: &[u8], hugeint: bool) -> Option<i128> {
    let mut buf = input;
    while let [first, rest @ ..] = buf {
        if !is_space(*first) {
            break;
        }
        buf = rest;
    }
    if buf.is_empty() {
        return None;
    }
    let mut state = IntegerDecimal {
        hugeint,
        ..IntegerDecimal::default()
    };
    if buf[0] == b'-' {
        return integer_cast_loop(buf, true, true, &mut state).then_some(state.result);
    }
    if buf.len() > 1 && buf[0] == b'0' {
        match buf[1] {
            b'x' | b'X' => return integer_radix_loop(&buf[1..], 16),
            b'b' | b'B' => return integer_radix_loop(&buf[1..], 2),
            _ => {}
        }
    }
    integer_cast_loop(buf, false, true, &mut state).then_some(state.result)
}

/// `TryCastStringBool` (non-strict).
pub fn try_cast_string_to_bool(input: &[u8]) -> Option<bool> {
    let lower: Vec<u8> = input.iter().map(u8::to_ascii_lowercase).collect();
    match lower.as_slice() {
        b"t" | b"y" | b"1" | b"true" | b"yes" => Some(true),
        b"f" | b"n" | b"0" | b"false" | b"no" => Some(false),
        _ => None,
    }
}

/// `TryDoubleCast`: a number with surrounding spaces, `inf` or `nan`.
pub fn try_cast_string_to_double(input: &[u8]) -> Option<f64> {
    plain_double(input).or_else(|| any_double(input))
}

/// [`try_cast_string_to_double`] of any text.
fn any_double(input: &[u8]) -> Option<f64> {
    let text = std::str::from_utf8(input)
        .ok()?
        .trim_matches(|c: char| c.is_ascii() && is_space(c as u8));
    if text.is_empty() {
        return None;
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    // Rust also accepts "infinity"; the C++ baseline does too, but not other words or hex floats
    if unsigned.bytes().next().is_some_and(|c| c.is_ascii_alphabetic())
        && !["inf", "infinity", "nan"]
            .iter()
            .any(|w| unsigned.eq_ignore_ascii_case(w))
    {
        return None;
    }
    // `fast_float::parse_number_string`: one underscore between two digits is skipped
    if text.contains('_') {
        let bytes = text.as_bytes();
        let separated = bytes.iter().enumerate().all(|(i, b)| {
            *b != b'_' || (i > 0 && bytes[i - 1].is_ascii_digit() && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        });
        if !separated {
            return None;
        }
        return text.replace('_', "").parse::<f64>().ok();
    }
    text.parse::<f64>().ok()
}

/// A number written as digits with at most one `.` among them and an optional sign, and nothing else, of at most 15
/// digits: what most text that is read as a DOUBLE looks like. Its digits make an integer that a double holds
/// exactly, and the power of ten it is divided by is exact too, so the one division rounds as `str::parse` does
/// (`fast_float`'s first path, Clinger's). `None` for anything else, which `str::parse` reads.
#[inline]
fn plain_double(input: &[u8]) -> Option<f64> {
    const POWERS: [f64; 16] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
    ];
    let (negative, digits) = match input.first()? {
        b'-' => (true, &input[1..]),
        b'+' => (false, &input[1..]),
        _ => (false, input),
    };
    if digits.is_empty() || digits.len() > 16 {
        return None;
    }
    let mut mantissa: u64 = 0;
    let mut count = 0;
    let mut point = None;
    for (i, &b) in digits.iter().enumerate() {
        if b.is_ascii_digit() {
            mantissa = mantissa * 10 + u64::from(b - b'0');
            count += 1;
        } else if b == b'.' && point.is_none() {
            point = Some(i);
        } else {
            return None;
        }
    }
    // ("." alone isn't a number; "1." and ".5" are)
    if count == 0 || count > 15 {
        return None;
    }
    let fraction = point.map_or(0, |at| digits.len() - at - 1);
    let value = mantissa as f64 / POWERS[fraction];
    Some(if negative { -value } else { value })
}

fn string_to_number<T: CastNumber>(
    source: &Vector,
    result: &mut Vector,
    count: usize,
    mode: CastMode,
    parse: impl Fn(&[u8]) -> Option<Number>,
) -> Result<()> {
    let mut error = None;
    let mut nulls = Vec::new();
    {
        let u = source.to_unified(count);
        result.prepare_flat(count);
        let out = result.data_mut::<T>();
        for (i, slot) in out.iter_mut().enumerate().take(count) {
            let idx = u.sel.get(i);
            if !u.validity.is_valid(idx) {
                nulls.push(i);
                continue;
            }
            let bytes = u.str_at(i);
            match parse(bytes).and_then(T::from_number) {
                Some(v) => *slot = v,
                None if mode == CastMode::Try => nulls.push(i),
                None => {
                    error = Some(conversion_error(format!(
                        "Could not convert string '{}' to {}",
                        String::from_utf8_lossy(bytes),
                        T::PHYSICAL
                    )));
                    break;
                }
            }
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
    Ok(())
}

fn string_to<T: CastNumber>(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    match T::PHYSICAL {
        PhysicalType::Bool => string_to_number::<T>(source, result, count, mode, |s| {
            try_cast_string_to_bool(s).map(|b| Number::Int(b as i128))
        }),
        // a FLOAT is parsed as a float, so a value beyond its range becomes infinite
        PhysicalType::Float => string_to_number::<T>(source, result, count, mode, |s| {
            try_cast_string_to_double(s)?;
            let text = std::str::from_utf8(s).ok()?;
            let text = text.trim_matches(|c: char| c.is_ascii() && is_space(c as u8));
            // the digit separators were checked with the double
            text.replace('_', "").parse::<f32>().ok().map(Number::Float)
        }),
        PhysicalType::Double => string_to_number::<T>(source, result, count, mode, |s| {
            try_cast_string_to_double(s).map(Number::Double)
        }),
        // only a UHUGEINT goes past what the integer loop holds
        PhysicalType::UInt128 => string_to_number::<T>(source, result, count, mode, |s| {
            try_cast_string_to_integer(s)
                .map(Number::Int)
                .or_else(|| try_cast_string_to_uhugeint(s).map(Number::UHuge))
        }),
        PhysicalType::Int128 => string_to_number::<T>(source, result, count, mode, |s| {
            try_cast_string_to_hugeint(s).map(Number::Int)
        }),
        _ => string_to_number::<T>(source, result, count, mode, |s| {
            try_cast_string_to_integer(s).map(Number::Int)
        }),
    }
}

/// What a strict VARCHAR to `ty` cast makes of strings that aren't in a vector (`text` of a row, or `None` for a
/// NULL), written straight into a vector of `ty`, for the numeric types, BOOLEAN, DECIMAL and DATE. `None` for other
/// types, or where a string isn't one of `ty`: [`cast_vector`] of the strings then says which.
pub fn parse_strings<'a>(ty: &LogicalType, count: usize, text: impl Fn(usize) -> Option<&'a [u8]>) -> Option<Vector> {
    fn numbers<'a, T: CastNumber>(
        ty: &LogicalType,
        count: usize,
        text: impl Fn(usize) -> Option<&'a [u8]>,
        parse: impl Fn(&[u8]) -> Option<Number>,
    ) -> Option<Vector> {
        numbers_of(ty, count, text, |bytes| parse(bytes).and_then(T::from_number))
    }
    fn decimals<'a, T: NativeType>(
        ty: &LogicalType,
        count: usize,
        text: impl Fn(usize) -> Option<&'a [u8]>,
        width: u8,
        scale: u8,
        from: impl Fn(i128) -> T,
    ) -> Option<Vector> {
        numbers_of(ty, count, text, |bytes| {
            string_to_decimal(bytes, width, scale).map(&from)
        })
    }
    fn numbers_of<'a, T: NativeType>(
        ty: &LogicalType,
        count: usize,
        text: impl Fn(usize) -> Option<&'a [u8]>,
        parse: impl Fn(&[u8]) -> Option<T>,
    ) -> Option<Vector> {
        let mut result = Vector::new(ty.clone(), count.max(1));
        let mut nulls = Vec::new();
        let out = result.data_mut::<T>();
        for (row, slot) in out.iter_mut().enumerate().take(count) {
            match text(row) {
                None => nulls.push(row),
                Some(bytes) => *slot = parse(bytes)?,
            }
        }
        nulls.into_iter().for_each(|row| result.set_null(row, true));
        Some(result)
    }
    let integer = |s: &[u8]| try_cast_string_to_integer(s).map(Number::Int);
    if ty.alias().is_some() {
        return None;
    }
    match ty.id() {
        LogicalTypeId::Date => numbers_of(ty, count, text, time_casts::parse_date),
        LogicalTypeId::Decimal => {
            let (width, scale) = ty.decimal_properties()?;
            match ty.physical_type() {
                PhysicalType::Int16 => decimals(ty, count, text, width, scale, |v| v as i16),
                PhysicalType::Int32 => decimals(ty, count, text, width, scale, |v| v as i32),
                PhysicalType::Int64 => decimals(ty, count, text, width, scale, |v| v as i64),
                PhysicalType::Int128 => decimals(ty, count, text, width, scale, |v| v),
                _ => None,
            }
        }
        LogicalTypeId::Boolean => numbers::<bool>(ty, count, text, |s| {
            try_cast_string_to_bool(s).map(|b| Number::Int(b as i128))
        }),
        LogicalTypeId::Double => numbers::<f64>(ty, count, text, |s| try_cast_string_to_double(s).map(Number::Double)),
        LogicalTypeId::TinyInt => numbers::<i8>(ty, count, text, integer),
        LogicalTypeId::SmallInt => numbers::<i16>(ty, count, text, integer),
        LogicalTypeId::Integer => numbers::<i32>(ty, count, text, integer),
        LogicalTypeId::BigInt => numbers::<i64>(ty, count, text, integer),
        LogicalTypeId::UTinyInt => numbers::<u8>(ty, count, text, integer),
        LogicalTypeId::USmallInt => numbers::<u16>(ty, count, text, integer),
        LogicalTypeId::UInteger => numbers::<u32>(ty, count, text, integer),
        LogicalTypeId::UBigInt => numbers::<u64>(ty, count, text, integer),
        LogicalTypeId::HugeInt => numbers::<i128>(ty, count, text, |s| try_cast_string_to_hugeint(s).map(Number::Int)),
        _ => None,
    }
}

/// Whether `text` casts to `ty` (a VARCHAR to `ty` cast, `TRY_CAST`), for the types [`parse_strings`] reads, with the
/// same per-value parse: without making vectors of one value. `None` for other types.
pub fn parses_as(ty: &LogicalType, text: &[u8]) -> Option<bool> {
    if ty.alias().is_some() {
        return None;
    }
    let integer = |low: i128, high: i128| try_cast_string_to_integer(text).is_some_and(|v| (low..=high).contains(&v));
    Some(match ty.id() {
        LogicalTypeId::Date => time_casts::parse_date(text).is_some(),
        LogicalTypeId::Decimal => {
            let (width, scale) = ty.decimal_properties()?;
            string_to_decimal(text, width, scale).is_some()
        }
        LogicalTypeId::Boolean => try_cast_string_to_bool(text).is_some(),
        LogicalTypeId::Double => try_cast_string_to_double(text).is_some(),
        LogicalTypeId::TinyInt => integer(i8::MIN.into(), i8::MAX.into()),
        LogicalTypeId::SmallInt => integer(i16::MIN.into(), i16::MAX.into()),
        LogicalTypeId::Integer => integer(i32::MIN.into(), i32::MAX.into()),
        LogicalTypeId::BigInt => integer(i64::MIN.into(), i64::MAX.into()),
        LogicalTypeId::UTinyInt => integer(0, u8::MAX.into()),
        LogicalTypeId::USmallInt => integer(0, u16::MAX.into()),
        LogicalTypeId::UInteger => integer(0, u32::MAX.into()),
        LogicalTypeId::UBigInt => integer(0, u64::MAX.into()),
        LogicalTypeId::HugeInt => try_cast_string_to_hugeint(text).is_some(),
        _ => return None,
    })
}

/// The types whose values are not made of others to VARCHAR, written from the typed values; `false` for the other types,
/// and where a value has no text, which [`to_varchar`] finds again to say which.
fn plain_to_varchar(source: &Vector, result: &mut Vector, count: usize) -> bool {
    fn signed<T: NativeType + Into<i64>>(source: &Vector, result: &mut Vector, count: usize) {
        executor::unary_to_short_str(source, result, count, |value: T, out| write_integer(out, value.into()));
    }
    fn unsigned<T: NativeType + Into<u64>>(source: &Vector, result: &mut Vector, count: usize) {
        executor::unary_to_short_str(source, result, count, |value: T, out| write_unsigned(out, value.into()));
    }
    fn decimals<T: NativeType + Into<i64>>(source: &Vector, result: &mut Vector, count: usize) {
        let (width, scale) = (source.logical_type().decimal_properties()).expect("DECIMAL has properties");
        executor::unary_to_short_str(source, result, count, |value: T, out| {
            write_decimal(out, value.into(), width, scale)
        });
    }
    let ty = source.logical_type();
    if pintaildb_common::types::extension_type_text(ty).is_some() {
        return false;
    }
    match (ty.id(), ty.physical_type()) {
        (LogicalTypeId::TinyInt, _) => signed::<i8>(source, result, count),
        (LogicalTypeId::SmallInt, _) => signed::<i16>(source, result, count),
        (LogicalTypeId::Integer, _) => signed::<i32>(source, result, count),
        (LogicalTypeId::BigInt, _) => signed::<i64>(source, result, count),
        (LogicalTypeId::UTinyInt, _) => unsigned::<u8>(source, result, count),
        (LogicalTypeId::USmallInt, _) => unsigned::<u16>(source, result, count),
        (LogicalTypeId::UInteger, _) => unsigned::<u32>(source, result, count),
        (LogicalTypeId::UBigInt, _) => unsigned::<u64>(source, result, count),
        (LogicalTypeId::Decimal, PhysicalType::Int16) => decimals::<i16>(source, result, count),
        (LogicalTypeId::Decimal, PhysicalType::Int32) => decimals::<i32>(source, result, count),
        (LogicalTypeId::Decimal, PhysicalType::Int64) => decimals::<i64>(source, result, count),
        (LogicalTypeId::Decimal, PhysicalType::Int128) => {
            let (width, scale) = ty.decimal_properties().expect("DECIMAL has properties");
            executor::unary_to_str(source, result, count, |value: i128, out| {
                append_decimal(out, value, width, scale);
            });
        }
        (LogicalTypeId::Double, _) => {
            executor::unary_to_str(source, result, count, |value: f64, out| append_double(out, value));
        }
        (LogicalTypeId::Date, _) => {
            executor::unary_to_short_str(source, result, count, |days: i32, out| write_date(out, Date(days)));
        }
        (LogicalTypeId::Timestamp, _) => {
            executor::unary_to_short_str(source, result, count, |micros: i64, out| {
                write_timestamp(out, Timestamp(micros))
            });
        }
        (LogicalTypeId::Boolean, _) => {
            executor::unary_to_short_str(source, result, count, |value: bool, out: &mut [u8; 5]| {
                let text: &[u8] = if value { b"true" } else { b"false" };
                out[..text.len()].copy_from_slice(text);
                text.len()
            })
        }
        (LogicalTypeId::HugeInt, _) => {
            executor::unary_to_str(source, result, count, |value: i128, out| append_hugeint(out, value));
        }
        (LogicalTypeId::UHugeInt, _) => {
            executor::unary_to_str(source, result, count, |value: u128, out| append_uhugeint(out, value));
        }
        (LogicalTypeId::Float, _) => {
            executor::unary_to_str(source, result, count, |value: f32, out| append_float(out, value));
        }
        (LogicalTypeId::Uuid, _) => executor::unary_to_fixed_str(source, result, count, uuid_text),
        (LogicalTypeId::Time, _) => {
            executor::unary_to_short_str(source, result, count, |time: Time, out| write_time(out, 0, time, 0));
        }
        (LogicalTypeId::TimeNs, _) => executor::unary_to_short_str(source, result, count, |nanos: i64, out| {
            write_time(out, 0, Time(nanos / NANOS_PER_MICRO), nanos % NANOS_PER_MICRO)
        }),
        (LogicalTypeId::TimeTz, _) => {
            executor::unary_to_short_str(source, result, count, |time: TimeTz, out| write_time_tz(out, time));
        }
        (LogicalTypeId::TimestampNs, _) => {
            executor::unary_to_short_str(source, result, count, |nanos: i64, out| write_timestamp_ns(out, nanos));
        }
        (LogicalTypeId::TimestampTz, _) => {
            let zone = pintaildb_common::timezone::current();
            executor::unary_to_short_str(source, result, count, |micros: i64, out| {
                write_timestamp_tz(out, micros, zone.as_deref())
            });
        }
        (id @ (LogicalTypeId::TimestampMs | LogicalTypeId::TimestampSec), _) => {
            let scale = if id == LogicalTypeId::TimestampMs {
                1000
            } else {
                MICROS_PER_SEC
            };
            let mut too_far = false;
            executor::unary_to_short_str(source, result, count, |ticks: i64, out| {
                // the infinities are those of every precision
                let micros = match ticks.unsigned_abs() == i64::MAX as u64 {
                    true => Some(ticks),
                    false => ticks.checked_mul(scale),
                };
                match micros {
                    Some(micros) => write_timestamp(out, Timestamp(micros)),
                    None => {
                        too_far = true;
                        0
                    }
                }
            });
            return !too_far;
        }
        (LogicalTypeId::Interval, _) => {
            executor::unary_to_short_str(source, result, count, |value: Interval, out| write_interval(out, value));
        }
        (LogicalTypeId::Enum, physical) => {
            let names = ty.enum_values();
            let name = |position: usize, out: &mut Vec<u8>| out.extend_from_slice(names[position].as_bytes());
            match physical {
                PhysicalType::UInt8 => executor::unary_to_str(source, result, count, |v: u8, out| name(v.into(), out)),
                PhysicalType::UInt16 => {
                    executor::unary_to_str(source, result, count, |v: u16, out| name(v.into(), out))
                }
                _ => executor::unary_to_str(source, result, count, |v: u32, out| name(v as usize, out)),
            }
        }
        (LogicalTypeId::Blob, _) => {
            executor::unary_str_to_str(source, result, count, |bytes, out| append_blob(out, bytes));
        }
        (LogicalTypeId::Bit, _) => executor::unary_str_to_str(source, result, count, |bits, out| {
            let bit = |i| if get_bit(bits, i) { b'1' } else { b'0' };
            out.extend((0..bit_length(bits)).map(bit));
        }),
        _ => return false,
    }
    true
}

/// Any value to VARCHAR (`StringCast` and friends): the types of [`plain_to_varchar`] typed, most nested ones by the
/// texts of their children, the others row by row.
pub(super) fn to_varchar(source: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    if plain_to_varchar(source, result, count) || nested_text::nested_to_varchar(source, result, count)? {
        return Ok(());
    }
    let constant = source.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    result.prepare_flat(rows.max(1));
    for i in 0..rows {
        let value = source.get_value(i);
        if value.is_null() {
            result.set_null(i, true);
        } else {
            result.set_str(i, value.try_to_string()?.as_bytes());
        }
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

fn pow10(exponent: u8) -> i128 {
    10i128.pow(exponent as u32)
}

/// `TryDecimalStringCast`: the unscaled value a string spells at `scale`, rounding further
/// digits half away from zero; `None` if it is no number or exceeds the width.
fn string_to_decimal(input: &[u8], width: u8, scale: u8) -> Option<i128> {
    plain_decimal(input, width, scale).or_else(|| any_decimal(input, width, scale))
}

/// [`string_to_decimal`] of any text.
fn any_decimal(input: &[u8], width: u8, scale: u8) -> Option<i128> {
    let text = std::str::from_utf8(input)
        .ok()?
        .trim_matches(|c: char| c.is_ascii() && is_space(c as u8));
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(i) => (&text[..i], text[i + 1..].parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let valid = |part: &str| {
        part.is_empty()
            || (part.bytes().all(|c| c.is_ascii_digit() || c == b'_')
                && !part.starts_with('_')
                && !part.ends_with('_')
                && !part.contains("__"))
    };
    if !valid(integer) || !valid(fraction) || (integer.is_empty() && fraction.is_empty()) {
        return None;
    }
    let digits: Vec<u8> = integer
        .bytes()
        .chain(fraction.bytes())
        .filter(|c| *c != b'_')
        .map(|c| c - b'0')
        .collect();
    // the position of the decimal point in `digits`, after the exponent moved it
    let integer_digits = integer.bytes().filter(|c| *c != b'_').count() as i64;
    let point = integer_digits + exponent as i64;
    let end = point + scale as i64;
    let mut result: i128 = 0;
    let mut significant = 0i64;
    for position in 0..end.max(0) {
        let digit = digits.get(position as usize).copied().unwrap_or(0);
        if result != 0 || digit != 0 {
            significant += 1;
            if position < point && significant > (width - scale) as i64 {
                return None;
            }
            if significant > 38 {
                return None;
            }
        }
        result = result * 10 + digit as i128;
    }
    if end >= 0 && digits.get(end as usize).is_some_and(|d| *d >= 5) {
        result += 1;
    }
    (result < pow10(width)).then_some(if negative { -result } else { result })
}

/// [`string_to_decimal`] of the common text, `[-]digits[.digits]` with no more fraction digits than `scale` and at
/// most 18 digits in all, in one pass; `None` for anything else, which the general parse then reads.
fn plain_decimal(input: &[u8], width: u8, scale: u8) -> Option<i128> {
    let (negative, digits) = match input.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, input),
    };
    let mut integer: i64 = 0;
    let mut integer_digits = 0usize;
    let mut fraction: i64 = 0;
    let mut fraction_digits: Option<usize> = None;
    for &c in digits {
        // (checked before a digit is added, which an i64 holds only up to 18 digits)
        if c.is_ascii_digit() && integer_digits + fraction_digits.unwrap_or(0) >= 18 {
            return None;
        }
        match (c, &mut fraction_digits) {
            (b'0'..=b'9', None) => {
                integer = integer * 10 + i64::from(c - b'0');
                integer_digits += 1;
            }
            (b'0'..=b'9', Some(count)) => {
                fraction = fraction * 10 + i64::from(c - b'0');
                *count += 1;
            }
            (b'.', None) => fraction_digits = Some(0),
            _ => return None,
        }
    }
    let fraction_digits = fraction_digits.unwrap_or(0);
    if integer_digits == 0 || fraction_digits > scale as usize || width > 38 {
        return None;
    }
    let integer = i128::from(integer);
    if integer >= pow10(width - scale) {
        return None;
    }
    let value = integer * pow10(scale) + i128::from(fraction) * pow10(scale - fraction_digits as u8);
    Some(if negative { -value } else { value })
}

/// A cast from or to DECIMAL of one row: its value, or the conversion error.
fn cast_decimal_value(value: &Value, target: &LogicalType) -> Result<Value> {
    let source = value.logical_type();
    let fail = |message: String| Err(conversion_error(message));
    if let Some((width, scale)) = source.decimal_properties() {
        let input = value.as_i128().expect("a DECIMAL value");
        if let Some((target_width, target_scale)) = target.decimal_properties() {
            // `DecimalDecimalCastSwitch`
            let out_of_range = || {
                conversion_error(format!(
                    "Casting value \"{}\" to type {target} failed: value is out of range!",
                    value.try_to_string().unwrap_or_default()
                ))
            };
            let unscaled = if target_scale >= scale {
                let difference = target_scale - scale;
                if target_width < difference {
                    if input != 0 {
                        return Err(out_of_range());
                    }
                    0
                } else {
                    let limit = pow10(target_width - difference);
                    if input >= limit || input <= -limit {
                        return Err(out_of_range());
                    }
                    input * pow10(difference)
                }
            } else {
                let factor = pow10(scale - target_scale);
                // no DECIMAL reaches a limit of more than 38 digits
                let limit = 10u128
                    .checked_pow(target_width as u32 + (scale - target_scale) as u32)
                    .unwrap_or(u128::MAX);
                let rounded = input.unsigned_abs()
                    + if (input % factor).unsigned_abs() >= (factor as u128) / 2 {
                        factor as u128
                    } else {
                        0
                    };
                if rounded >= limit {
                    return Err(out_of_range());
                }
                // round on the digit below the target scale, away from zero
                let halved = input / (factor / 2);
                (if input < 0 { halved - 1 } else { halved + 1 }) / 2
            };
            return Value::decimal(unscaled, target_width, target_scale);
        }
        return match target.physical_type() {
            PhysicalType::Bool => Ok(Value::boolean(input != 0)),
            PhysicalType::Float | PhysicalType::Double => {
                // the exact decimal, correctly rounded
                let text = pintaildb_common::string_cast::format_decimal(input, width, scale);
                let number = text.parse::<f64>().expect("a decimal rendering");
                Ok(if target.physical_type() == PhysicalType::Float {
                    Value::float(text.parse::<f32>().expect("a decimal rendering"))
                } else {
                    Value::double(number)
                })
            }
            physical => {
                let power = pow10(scale);
                let rounding = if input < 0 { -power } else { power } / 2;
                let rounded = (input + rounding) / power;
                let (min, max) = super::cast_rules::integral_range(target.id());
                if !(min..=max).contains(&rounded) {
                    return fail(format!("Failed to cast decimal value {rounded} to type {physical}"));
                }
                integer_value(rounded, target)
            }
        };
    }
    let (width, scale) = target.decimal_properties().expect("a DECIMAL target");
    let decimal_error = |text: String| format!("Could not cast value {text} to DECIMAL({width},{scale})");
    let unscaled = match source.physical_type() {
        PhysicalType::Varchar => {
            let bytes = value.try_to_string()?;
            match string_to_decimal(bytes.as_bytes(), width, scale) {
                Some(unscaled) => unscaled,
                None => {
                    return fail(format!(
                        "Could not convert string \"{bytes}\" to DECIMAL({width},{scale})"
                    ));
                }
            }
        }
        PhysicalType::Bool => {
            let input = *value == Value::boolean(true);
            if input && width <= scale {
                return fail(decimal_error("true".into()));
            }
            if input { pow10(scale) } else { 0 }
        }
        PhysicalType::Float | PhysicalType::Double => {
            let input = match value.data() {
                pintaildb_common::value::ValueData::Float(v) => *v as f64,
                pintaildb_common::value::ValueData::Double(v) => *v,
                _ => unreachable!("a floating point value"),
            };
            let rounded = (input * 10f64.powi(scale as i32)).round();
            let limit = 10f64.powi(width as i32);
            if !rounded.is_finite() || rounded <= -limit || rounded >= limit {
                return fail(decimal_error(format!("{input:.6}")));
            }
            rounded as i128
        }
        _ => {
            let text = value.try_to_string()?;
            let input = match value.data() {
                pintaildb_common::value::ValueData::UInt128(v) => i128::try_from(*v).unwrap_or(i128::MAX),
                _ => value.as_i128().expect("an integer value"),
            };
            let limit = pow10(width - scale);
            if input >= limit || input <= -limit {
                return fail(decimal_error(text));
            }
            input * pow10(scale)
        }
    };
    Value::decimal(unscaled, width, scale)
}

/// An integer as a value of the integer type `target`.
pub(super) fn integer_value(input: i128, target: &LogicalType) -> Result<Value> {
    use LogicalTypeId::*;
    Ok(match target.id() {
        TinyInt => Value::tinyint(input as i8),
        SmallInt => Value::smallint(input as i16),
        Integer => Value::integer(input as i32),
        BigInt => Value::bigint(input as i64),
        HugeInt => Value::hugeint(input),
        UTinyInt => Value::utinyint(input as u8),
        USmallInt => Value::usmallint(input as u16),
        UInteger => Value::uinteger(input as u32),
        UBigInt => Value::ubigint(input as u64),
        UHugeInt => Value::uhugeint(input as u128),
        other => unreachable!("{other:?} is not an integer type"),
    })
}

/// Casts from or to DECIMAL, row by row.
/// The value of row `index` of a decimal's data, whatever its physical type.
fn decimal_at(data: &pintaildb_common::vector::UnifiedFormat, physical: PhysicalType, index: usize) -> i128 {
    match physical {
        PhysicalType::Int16 => i128::from(data.data::<i16>()[index]),
        PhysicalType::Int32 => i128::from(data.data::<i32>()[index]),
        PhysicalType::Int64 => i128::from(data.data::<i64>()[index]),
        _ => data.data::<i128>()[index],
    }
}

/// The digits and scale of a DECIMAL, or of an integer type as a decimal of scale 0 (`UHUGEINT`, whose values
/// can be out of range of the `i128` this works in, is not one here).
fn as_decimal(ty: &LogicalType) -> Option<(u8, u8)> {
    use LogicalTypeId::*;
    let digits = match ty.id() {
        Decimal => return ty.decimal_properties(),
        TinyInt | UTinyInt => 3,
        SmallInt | USmallInt => 5,
        Integer | UInteger => 10,
        BigInt => 19,
        UBigInt => 20,
        HugeInt => 39,
        _ => return None,
    };
    Some((digits, 0))
}

/// `DecimalScaleUpCheck` / `DecimalScaleUp` on whole vectors: a decimal to a decimal of the same or a
/// larger scale, as integers multiplied by a power of ten; and an integer to a decimal
/// (`StandardNumericToDecimalCast`), which is one of scale 0. `false` (and nothing written) when a value
/// does not fit, which the cast by value then reports.
fn decimal_scale_up(source: &Vector, result: &mut Vector, count: usize) -> Result<bool> {
    let (Some((from_width, from_scale)), Some((to_width, to_scale))) = (
        as_decimal(source.logical_type()),
        result.logical_type().decimal_properties(),
    ) else {
        return Ok(false);
    };
    if to_scale < from_scale || to_width > 38 {
        return Ok(false);
    }
    let factor = 10i128.pow(u32::from(to_scale - from_scale));
    let limit = 10i128.pow(u32::from(to_width));
    // `DecimalScaleUp` where no value can outgrow the target, `DecimalScaleUpCheck` otherwise
    let unchecked = u32::from(from_width) + u32::from(to_scale - from_scale) <= u32::from(to_width);
    let constant = source.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let data = source.to_unified(rows);
    result.prepare_flat(rows.max(1));
    let all_valid = data.validity.all_valid();
    // the values, each scaled up, into `$target`; false at the first that doesn't fit
    macro_rules! scale {
        ($source:ty, $target:ty) => {{
            let values = data.data::<$source>();
            let out = result.data_mut::<$target>();
            let mut fits = true;
            if unchecked {
                // what a NULL row holds is multiplied too, for a loop without a branch; nobody reads it
                let scaled = |value: $source| i128::from(value).wrapping_mul(factor) as $target;
                match data.sel.indices() {
                    _ if data.sel.is_identity() && factor == 1 => {
                        for (slot, &value) in out[..rows].iter_mut().zip(&values[..rows]) {
                            *slot = i128::from(value) as $target;
                        }
                    }
                    _ if data.sel.is_identity() => {
                        for (slot, &value) in out[..rows].iter_mut().zip(&values[..rows]) {
                            *slot = scaled(value);
                        }
                    }
                    Some(indices) => {
                        for (slot, &index) in out[..rows].iter_mut().zip(&indices[..rows]) {
                            *slot = scaled(values[index as usize]);
                        }
                    }
                    None => {
                        for (row, slot) in out[..rows].iter_mut().enumerate() {
                            *slot = scaled(values[data.sel.get(row)]);
                        }
                    }
                }
            }
            for (row, slot) in out.iter_mut().enumerate().take(if unchecked { 0 } else { rows }) {
                let index = data.sel.get(row);
                if !all_valid && !data.validity.is_valid(index) {
                    continue;
                }
                let value = i128::from(values[index]);
                match value.checked_mul(factor) {
                    Some(value) if -limit < value && value < limit => *slot = value as $target,
                    _ => {
                        fits = false;
                        break;
                    }
                }
            }
            fits
        }};
    }
    macro_rules! to_target {
        ($source:ty) => {
            match result.physical_type() {
                PhysicalType::Int16 => scale!($source, i16),
                PhysicalType::Int32 => scale!($source, i32),
                PhysicalType::Int64 => scale!($source, i64),
                PhysicalType::Int128 => scale!($source, i128),
                _ => return Ok(false),
            }
        };
    }
    let fits = match source.physical_type() {
        PhysicalType::Int8 => to_target!(i8),
        PhysicalType::Int16 => to_target!(i16),
        PhysicalType::Int32 => to_target!(i32),
        PhysicalType::Int64 => to_target!(i64),
        PhysicalType::Int128 => to_target!(i128),
        PhysicalType::UInt8 => to_target!(u8),
        PhysicalType::UInt16 => to_target!(u16),
        PhysicalType::UInt32 => to_target!(u32),
        PhysicalType::UInt64 => to_target!(u64),
        _ => return Ok(false),
    };
    if !fits {
        return Ok(false);
    }
    if !all_valid {
        for row in 0..rows {
            if !data.validity.is_valid(data.sel.get(row)) {
                result.set_null(row, true);
            }
        }
    }
    if constant {
        result.set_constant();
    }
    Ok(true)
}

fn decimal_cast(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    // a decimal or an integer to a decimal, on the typed data
    if result.logical_type().id() == LogicalTypeId::Decimal && decimal_scale_up(source, result, count)? {
        return Ok(());
    }
    if decimal_to_double(source, result, count) || string_to_decimal_vector(source, result, count) {
        return Ok(());
    }
    let target = result.logical_type().clone();
    let constant = source.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    result.prepare_flat(rows.max(1));
    for i in 0..rows {
        let value = source.get_value(i);
        if value.is_null() {
            result.set_null(i, true);
            continue;
        }
        match cast_decimal_value(&value, &target) {
            Ok(cast) => result.set_value(i, &cast)?,
            Err(_) if mode == CastMode::Try => result.set_null(i, true),
            Err(error) => return Err(error),
        }
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// VARCHAR to DECIMAL of a flat vector, each string read in place (`TryCastToDecimal`). False, with nothing done,
/// where a string isn't one, for the row by row cast to say which, or to make it NULL.
fn string_to_decimal_vector(source: &Vector, result: &mut Vector, count: usize) -> bool {
    let Some((width, scale)) = result.logical_type().decimal_properties() else {
        return false;
    };
    let physical = result.physical_type();
    if source.logical_type().id() != LogicalTypeId::Varchar
        || source.vector_type() != pintaildb_common::vector::VectorType::Flat
        || !matches!(
            physical,
            PhysicalType::Int16 | PhysicalType::Int32 | PhysicalType::Int64 | PhysicalType::Int128
        )
    {
        return false;
    }
    let mut values = Vec::with_capacity(count);
    for row in 0..count {
        match source.str_at(row) {
            None => values.push(None),
            Some(text) => match string_to_decimal(text, width, scale) {
                Some(value) => values.push(Some(value)),
                None => return false,
            },
        }
    }
    result.prepare_flat(count.max(1));
    macro_rules! write {
        ($t:ty) => {{
            let out = result.data_mut::<$t>();
            for (row, value) in values.iter().enumerate() {
                if let Some(value) = value {
                    out[row] = *value as $t;
                }
            }
        }};
    }
    match physical {
        PhysicalType::Int16 => write!(i16),
        PhysicalType::Int32 => write!(i32),
        PhysicalType::Int64 => write!(i64),
        PhysicalType::Int128 => write!(i128),
        _ => return false,
    }
    for (row, value) in values.iter().enumerate() {
        if value.is_none() {
            result.set_null(row, true);
        }
    }
    true
}

/// A DECIMAL as a DOUBLE: its integer over a power of ten (`TryCastDecimalToFloatingPoint`), which is the nearest
/// DOUBLE where both are exact; of the other values, their digits are read. False, with nothing done, for other casts.
fn decimal_to_double(source: &Vector, result: &mut Vector, count: usize) -> bool {
    let Some((width, scale)) = source.logical_type().decimal_properties() else {
        return false;
    };
    let physical = source.physical_type();
    if result.logical_type().id() != LogicalTypeId::Double
        || !matches!(
            physical,
            PhysicalType::Int16 | PhysicalType::Int32 | PhysicalType::Int64 | PhysicalType::Int128
        )
    {
        return false;
    }
    let constant = source.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let data = source.to_unified(rows);
    let all_valid = data.validity.all_valid();
    let divisor = 10f64.powi(i32::from(scale));
    result.prepare_flat(rows.max(1));
    for (row, slot) in result.data_mut::<f64>()[..rows].iter_mut().enumerate() {
        let index = data.sel.get(row);
        if !all_valid && !data.validity.is_valid(index) {
            continue;
        }
        let value = decimal_at(&data, physical, index);
        *slot = if scale <= 22 && value.unsigned_abs() < 1 << 53 {
            // both fit, so the integer can be read as the 64-bit one it is
            value as i64 as f64 / divisor
        } else {
            let text = pintaildb_common::string_cast::format_decimal(value, width, scale);
            text.parse().expect("a decimal rendering")
        };
    }
    if !all_valid {
        (0..rows)
            .filter(|&row| !data.validity.is_valid(data.sel.get(row)))
            .for_each(|row| result.set_null(row, true));
    }
    if constant {
        result.set_constant();
    }
    true
}

/// Whether [`decimal_cast`] covers a cast.
fn is_decimal_cast(source: &LogicalType, target: &LogicalType) -> bool {
    let plain = |ty: &LogicalType| {
        is_numeric_or_bool(ty) || ty.id() == LogicalTypeId::Decimal || ty.id() == LogicalTypeId::Varchar
    };
    (source.id() == LogicalTypeId::Decimal || target.id() == LogicalTypeId::Decimal) && plain(source) && plain(target)
}

fn is_numeric_or_bool(ty: &LogicalType) -> bool {
    use LogicalTypeId::*;
    ty.id() == Boolean || (ty.is_numeric() && ty.id() != Decimal)
}

/// Whether every cast of `ty` is settled: it either exists, or is one only NULL survives.
fn is_ported_scalar(ty: &LogicalType) -> bool {
    use LogicalTypeId::*;
    matches!(
        ty.id(),
        Boolean
            | TinyInt
            | SmallInt
            | Integer
            | BigInt
            | HugeInt
            | UTinyInt
            | USmallInt
            | UInteger
            | UBigInt
            | UHugeInt
            | Float
            | Double
            | Decimal
            | Date
            | Time
            | TimeNs
            | TimeTz
            | Timestamp
            | TimestampSec
            | TimestampMs
            | TimestampNs
            | TimestampTz
            | TimestampTzNs
            | Interval
            | Varchar
            | Blob
            | Uuid
            | Enum
            | Bit
            | Bignum
            | Variant
            | Geometry
    )
}

/// Whether `ty` is a TYPE or has one inside.
pub(super) fn contains_type(ty: &LogicalType) -> bool {
    match ty.id() {
        LogicalTypeId::Type => true,
        LogicalTypeId::List | LogicalTypeId::Array | LogicalTypeId::Map => ty.child_type().is_some_and(contains_type),
        LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::Union => {
            ty.struct_children().iter().any(|(_, child)| contains_type(child))
        }
        _ => false,
    }
}

fn unimplemented_cast(source: &LogicalType, target: &LogicalType) -> Error {
    crate::unported(format!("casting {source} to {target}"))
}

/// Whether [`cast_vector`] can cast `source` to `target`.
pub fn has_cast(source: &LogicalType, target: &LogicalType) -> bool {
    if !super::aggregates::is_state_cast(source, target) {
        return false;
    }
    extension_text_cast(source, target).is_some()
        || super::aggregates::is_sum_state_cast(source, target)
        || (target.id() == LogicalTypeId::Variant && contains_type(source))
        || source == target
        || source.id() == LogicalTypeId::SqlNull
        // a parameter of a statement being prepared, which a cast gives its type instead
        || source.id() == LogicalTypeId::Unknown
        || target.id() == LogicalTypeId::SqlNull
        || target.id() == LogicalTypeId::Varchar
        || (is_numeric_or_bool(source) && is_numeric_or_bool(target))
        || (source.id() == LogicalTypeId::Varchar && is_numeric_or_bool(target))
        || is_decimal_cast(source, target)
        || (is_ported_scalar(source) && is_ported_scalar(target))
        || nested_casts::has_nested_cast(source, target, &|ty| {
            // a TYPE member of a nested value casts to a VARIANT, as NULL
            is_ported_scalar(ty) || ty.id() == LogicalTypeId::Type
        })
}

/// `ReinterpretCast`, row by row.
fn reinterpret_cast(source: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    let target = result.logical_type().clone();
    result.prepare_flat(count.max(1));
    for i in 0..count {
        result.set_value(i, &source.get_value(i).reinterpret(&target)?)?;
    }
    Ok(())
}

/// The cast of an ENUM value: through its string, except between ENUMs (`EnumCastSwitch`).
fn enum_value_cast(value: &Value, target: &LogicalType) -> std::result::Result<Value, Error> {
    let source = value.logical_type();
    let text = value.try_to_string()?;
    target
        .enum_values()
        .iter()
        .position(|v| *v == text)
        .map(|position| Value::enum_value(target, position))
        .ok_or_else(|| {
            conversion_error(if source.id() == LogicalTypeId::Enum {
                format!("Type {source} with value {text} can't be cast to the destination type {target}")
            } else {
                format!("Could not convert string '{text}' to {target}")
            })
        })
}

/// `StringEnumCast`, `EnumEnumCast` and `EnumToAnyCast`.
fn enum_cast(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let (from, to) = (source.logical_type().clone(), result.logical_type().clone());
    if to.id() != LogicalTypeId::Enum {
        // the target is neither VARCHAR nor nested: both have been handled
        let mut strings = Vector::new(LogicalType::VARCHAR, count.max(1));
        to_varchar(source, &mut strings, count)?;
        return cast_vector(&strings, result, count, mode);
    }
    if !matches!(from.id(), LogicalTypeId::Enum | LogicalTypeId::Varchar) {
        return time_casts::null_cast(source, result, count, mode);
    }
    result.prepare_flat(count.max(1));
    for i in 0..count {
        let value = source.get_value(i);
        if value.is_null() {
            result.set_null(i, true);
            continue;
        }
        match enum_value_cast(&value, &to) {
            Ok(cast) => result.set_value(i, &cast)?,
            Err(_) if mode == CastMode::Try => result.set_null(i, true),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The cast between VARCHAR and a type an extension added (`MapCastInfo` of the casts it registered): the text
/// casts of the extension's type, and whether the cast is to VARCHAR.
pub(super) fn extension_text_cast(
    from: &LogicalType,
    to: &LogicalType,
) -> Option<(std::sync::Arc<dyn pintaildb_common::types::ExtensionTypeText>, bool)> {
    let plain_varchar = |ty: &LogicalType| ty.id() == LogicalTypeId::Varchar && ty.alias().is_none();
    if plain_varchar(to) {
        return pintaildb_common::types::extension_type_text(from).map(|text| (text, true));
    }
    if plain_varchar(from) {
        return pintaildb_common::types::extension_type_text(to).map(|text| (text, false));
    }
    None
}

/// Casts `source` (of `count` rows) into `result`, whose type is the target type.
pub fn cast_vector(source: &Vector, result: &mut Vector, count: usize, mode: CastMode) -> Result<()> {
    let (from, to) = (source.logical_type().clone(), result.logical_type().clone());
    if from == to {
        *result = source.clone();
        return Ok(());
    }
    if from.id() == LogicalTypeId::SqlNull {
        *result = Vector::constant_null(to);
        return Ok(());
    }
    // `TryVectorNullCast`: only a NULL is a NULL
    if to.id() == LogicalTypeId::SqlNull {
        let rows = if source.vector_type() == pintaildb_common::vector::VectorType::Constant {
            count.min(1)
        } else {
            count
        };
        let data = source.to_unified(rows.max(1));
        if mode == CastMode::Strict && (0..rows).any(|row| data.validity.is_valid(data.sel.get(row))) {
            return Err(conversion_error(format!(
                "Unimplemented type for cast ({from} -> {to})"
            )));
        }
        *result = Vector::constant_null(to);
        return Ok(());
    }
    super::aggregates::check_state_cast(&from, &to)?;
    if super::aggregates::is_sum_state_cast(&from, &to) {
        return super::aggregates::cast_sum_state(source, result, count, mode);
    }
    // the casts an extension registered for its type
    if let Some((text, to_varchar)) = extension_text_cast(&from, &to) {
        return if to_varchar {
            text.cast_to_varchar(source, result, count)
        } else {
            text.cast_from_varchar(source, result, count, mode == CastMode::Try)
        };
    }
    // with ICU loaded, TIMESTAMPTZ meets the types without a zone in the session's time zone
    if let Some(zone) = super::icu::current()
        && let Some(done) = super::icu::casts::icu_cast(&zone, source, result, count, mode)
    {
        return done;
    }
    // a VARCHAR cast to JSON[] is read as one JSON document, as the JSON extension's cast does
    let json_list = to.id() == LogicalTypeId::List
        && to.child_type().is_some_and(super::json::is_json_type)
        && from.id() == LogicalTypeId::Varchar;
    if super::json::is_json_type(&to)
        || json_list
        || (super::json::is_json_type(&from) && to.alias().is_none() && to != LogicalType::VARCHAR)
    {
        return super::json::json_cast(source, result, count, mode);
    }
    if to.id() == LogicalTypeId::Varchar {
        return to_varchar(source, result, count);
    }
    // `CastFunctionSet` has no cast to VARIANT of what holds a TYPE: a NULL casts, a value does not
    if to.id() == LogicalTypeId::Variant && contains_type(&from) {
        let unified = source.to_unified(count);
        result.prepare_flat(count.max(1));
        for row in 0..count {
            if unified.is_valid(row) && mode != CastMode::Try {
                return Err(conversion_error(format!(
                    "Unimplemented type for cast ({from} -> VARIANT)"
                )));
            }
            result.set_null(row, true);
        }
        return Ok(());
    }
    if from.id() == LogicalTypeId::Variant || to.id() == LogicalTypeId::Variant {
        return variant::variant_cast(source, result, count, mode);
    }
    if from.id() == LogicalTypeId::Geometry || to.id() == LogicalTypeId::Geometry {
        return super::geometry::geometry_cast(source, result, count, mode);
    }
    if from.is_nested() || to.is_nested() {
        return nested_casts::nested_cast(source, result, count, mode);
    }
    if from.id() == LogicalTypeId::Enum || to.id() == LogicalTypeId::Enum {
        return enum_cast(source, result, count, mode);
    }
    let is_bit = |id| matches!(id, LogicalTypeId::Bit | LogicalTypeId::Bignum);
    if is_bit(from.id()) || is_bit(to.id()) {
        return bit_casts::bit_cast(source, result, count, mode);
    }
    if is_decimal_cast(&from, &to) {
        return decimal_cast(source, result, count, mode);
    }
    if from.id() == to.id() && from.id() != LogicalTypeId::Decimal {
        // types that differ only by an alias
        return reinterpret_cast(source, result, count);
    }
    if is_numeric_or_bool(&from) && is_numeric_or_bool(&to) {
        return match from.physical_type() {
            PhysicalType::Bool => numeric_to::<bool>(source, result, count, mode),
            PhysicalType::Int8 => numeric_to::<i8>(source, result, count, mode),
            PhysicalType::Int16 => numeric_to::<i16>(source, result, count, mode),
            PhysicalType::Int32 => numeric_to::<i32>(source, result, count, mode),
            PhysicalType::Int64 => numeric_to::<i64>(source, result, count, mode),
            PhysicalType::Int128 => numeric_to::<i128>(source, result, count, mode),
            PhysicalType::UInt8 => numeric_to::<u8>(source, result, count, mode),
            PhysicalType::UInt16 => numeric_to::<u16>(source, result, count, mode),
            PhysicalType::UInt32 => numeric_to::<u32>(source, result, count, mode),
            PhysicalType::UInt64 => numeric_to::<u64>(source, result, count, mode),
            PhysicalType::UInt128 => numeric_to::<u128>(source, result, count, mode),
            PhysicalType::Float => numeric_to::<f32>(source, result, count, mode),
            PhysicalType::Double => numeric_to::<f64>(source, result, count, mode),
            _ => Err(unimplemented_cast(&from, &to)),
        };
    }
    if from.id() == LogicalTypeId::Varchar && is_numeric_or_bool(&to) {
        return match to.physical_type() {
            PhysicalType::Bool => string_to::<bool>(source, result, count, mode),
            PhysicalType::Int8 => string_to::<i8>(source, result, count, mode),
            PhysicalType::Int16 => string_to::<i16>(source, result, count, mode),
            PhysicalType::Int32 => string_to::<i32>(source, result, count, mode),
            PhysicalType::Int64 => string_to::<i64>(source, result, count, mode),
            PhysicalType::Int128 => string_to::<i128>(source, result, count, mode),
            PhysicalType::UInt8 => string_to::<u8>(source, result, count, mode),
            PhysicalType::UInt16 => string_to::<u16>(source, result, count, mode),
            PhysicalType::UInt32 => string_to::<u32>(source, result, count, mode),
            PhysicalType::UInt64 => string_to::<u64>(source, result, count, mode),
            PhysicalType::UInt128 => string_to::<u128>(source, result, count, mode),
            PhysicalType::Float => string_to::<f32>(source, result, count, mode),
            PhysicalType::Double => string_to::<f64>(source, result, count, mode),
            _ => Err(unimplemented_cast(&from, &to)),
        };
    }
    if time_casts::has_temporal_cast(&from, &to) {
        return time_casts::temporal_cast(source, result, count, mode);
    }
    if is_ported_scalar(&from) && is_ported_scalar(&to) {
        return time_casts::null_cast(source, result, count, mode);
    }
    Err(unimplemented_cast(&from, &to))
}
/// `Value::CastAs`.
pub fn cast_value(value: &Value, target: &LogicalType) -> Result<Value> {
    if value.logical_type() == target {
        return Ok(value.clone());
    }
    let mut result = Vector::new(target.clone(), 1);
    cast_vector(&Vector::constant(value), &mut result, 1, CastMode::Strict)?;
    Ok(result.get_value(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TIMESTAMP_S or _MS beyond what microseconds count is still the error it was, from a column too.
    #[test]
    fn timestamps_too_far_for_text_fail() {
        for ty in [
            LogicalType::new(LogicalTypeId::TimestampSec),
            LogicalType::new(LogicalTypeId::TimestampMs),
        ] {
            let mut column = Vector::new(ty, 2);
            column.prepare_flat(2);
            column.data_mut::<i64>().copy_from_slice(&[0, i64::MAX - 1]);
            let mut result = Vector::new(LogicalType::VARCHAR, 2);
            let error = cast_vector(&column, &mut result, 2, CastMode::Strict).unwrap_err();
            assert_eq!(error.message, "Could not convert Timestamp to higher precision.");
        }
    }

    /// Columns of the types written from their typed values cast to VARCHAR as each value does on its own: flat, in a
    /// dictionary and constant, with NULLs.
    #[test]
    fn columns_cast_to_text_like_each_value() {
        let edges = |min: i64, max: i64| vec![0, 1, -1, 9, 10, -10, 99, 100, 101, -100, min, min + 1, max, max - 1];
        let typed = |ty: LogicalType, values: Vec<i64>| -> Vec<Value> {
            let fitting = values
                .into_iter()
                .filter_map(|v| cast_value(&Value::bigint(v), &ty).ok());
            fitting.collect()
        };
        let mut columns = vec![
            typed(LogicalType::TINYINT, edges(-128, 127)),
            typed(LogicalType::SMALLINT, edges(-32_768, 32_767)),
            typed(LogicalType::INTEGER, edges(i32::MIN.into(), i32::MAX.into())),
            typed(LogicalType::BIGINT, edges(i64::MIN, i64::MAX)),
            typed(LogicalType::UTINYINT, edges(0, 255)),
            typed(LogicalType::USMALLINT, edges(0, 65_535)),
            typed(LogicalType::UINTEGER, edges(0, u32::MAX.into())),
            typed(LogicalType::UBIGINT, edges(0, i64::MAX)),
            typed(LogicalType::HUGEINT, edges(i64::MIN, i64::MAX)),
            typed(LogicalType::BOOLEAN, vec![0, 1]),
        ];
        let texts = |ty: LogicalType, texts: &[&str]| -> Vec<Value> {
            let values = texts
                .iter()
                .map(|text| cast_value(&Value::varchar(*text), &ty).unwrap());
            values.collect()
        };
        for (width, scale) in [
            (4, 1),
            (4, 4),
            (9, 0),
            (9, 3),
            (18, 18),
            (18, 2),
            (38, 0),
            (38, 10),
            (38, 38),
        ] {
            let numbers = ["0", "0.1", "-0.1", "0.0999", "-0.25"];
            columns.push(texts(LogicalType::decimal(width, scale), &numbers));
        }
        columns.push(texts(
            LogicalType::UBIGINT,
            &["18446744073709551615", "9223372036854775808"],
        ));
        columns.push(texts(
            LogicalType::decimal(38, 2),
            &["-999999999999999999999999999999999999.99"],
        ));
        columns.push(texts(
            LogicalType::DOUBLE,
            &[
                "0",
                "-0.0",
                "0.1",
                "1e300",
                "-1.5e-7",
                "nan",
                "inf",
                "-inf",
                "123456789.125",
            ],
        ));
        columns.push(texts(
            LogicalType::DATE,
            &[
                "2026-12-19",
                "0001-01-01",
                "10000-01-01",
                "0044-03-15 (BC)",
                "infinity",
                "-infinity",
            ],
        ));
        columns.push(texts(
            LogicalType::TIMESTAMP,
            &[
                "2026-12-19 16:09:01",
                "1969-12-31 23:59:59.999999",
                "2026-01-01 00:00:00.5",
                "0044-03-15 (BC) 01:02:03.000100",
                "12026-01-01 00:00:00",
                "infinity",
                "-infinity",
            ],
        ));
        columns.push(texts(
            LogicalType::FLOAT,
            &["0", "-0.5", "0.1", "3.4e38", "16777216", "nan", "-inf"],
        ));
        columns.push(texts(
            LogicalType::HUGEINT,
            &[
                "170141183460469231731687303715884105727",
                "-170141183460469231731687303715884105728",
            ],
        ));
        columns.push(texts(
            LogicalType::UHUGEINT,
            &["0", "340282366920938463463374607431768211455"],
        ));
        columns.push(texts(
            LogicalType::UUID,
            &[
                "00000000-0000-0000-0000-000000000001",
                "fedcba98-7654-3210-89ab-cdef01234567",
            ],
        ));
        columns.push(texts(
            LogicalType::TIME,
            &["00:00:00", "23:59:59.999999", "24:00:00", "01:02:03.5"],
        ));
        columns.push(texts(
            LogicalType::new(LogicalTypeId::TimeNs),
            &["00:00:00", "23:59:59.999999999", "01:02:03.00000001"],
        ));
        columns.push(texts(
            LogicalType::new(LogicalTypeId::TimeTz),
            &["01:02:03+05:30", "23:59:59.5-15:59:59", "00:00:00+00"],
        ));
        columns.push(texts(
            LogicalType::new(LogicalTypeId::TimestampNs),
            &["2026-12-19 16:09:01.123456789", "1900-01-01 00:00:00", "infinity"],
        ));
        columns.push(texts(
            LogicalType::new(LogicalTypeId::TimestampTz),
            &["2026-12-19 16:09:01+05:30", "0044-03-15 (BC) 01:02:03+00", "-infinity"],
        ));
        columns.push(texts(
            LogicalType::new(LogicalTypeId::TimestampMs),
            &["2026-12-19 16:09:01.123", "1969-12-31 23:59:59.999", "infinity"],
        ));
        columns.push(texts(
            LogicalType::new(LogicalTypeId::TimestampSec),
            &["2026-12-19 16:09:01", "0001-01-01 00:00:00", "-infinity"],
        ));
        columns.push(texts(
            LogicalType::INTERVAL,
            &["1 year 2 months -3 days 04:05:06.7", "0 days", "-1 month"],
        ));
        columns.push(texts(
            LogicalType::BLOB,
            &["plain", "\\x00\\xFF a longer one with \\x22", ""],
        ));
        columns.push(texts(
            LogicalType::new(LogicalTypeId::Bit),
            &["1", "0", "101010101010101010101"],
        ));
        for members in [3, 300, 70_000] {
            let names = (0..members).map(|i| format!("a member of number {i}")).collect();
            let ty = LogicalType::enum_type(names);
            columns.push(texts(ty, &["a member of number 0", "a member of number 2"]));
        }
        for mut values in columns {
            assert!(!values.is_empty());
            let ty = values[0].logical_type().clone();
            values.insert(1, Value::null(ty.clone()));
            let cast = |column: &Vector, count: usize| {
                let mut result = Vector::new(LogicalType::VARCHAR, 1);
                cast_vector(column, &mut result, count, CastMode::Strict).unwrap();
                result
            };
            let text = |value: &Value| match value.is_null() {
                true => Value::null(LogicalType::VARCHAR),
                false => Value::varchar(value.try_to_string().unwrap()),
            };
            let mut flat = Vector::new(ty.clone(), values.len());
            for (row, value) in values.iter().enumerate() {
                flat.set_value(row, value).unwrap();
                let one = cast(&Vector::constant(value), 1);
                assert_eq!(one.vector_type(), VectorType::Constant, "{ty}");
                assert_eq!(one.get_value(0), text(value), "{ty}");
            }
            let column = cast(&flat, values.len());
            let backwards: Vec<u32> = (0..values.len() as u32).rev().collect();
            let mut picked = flat.clone();
            picked.slice(
                &pintaildb_common::vector::SelectionVector::from_vec(backwards),
                values.len(),
            );
            let reversed = cast(&picked, values.len());
            for (row, value) in values.iter().enumerate() {
                assert_eq!(column.get_value(row), text(value), "{ty}");
                assert_eq!(reversed.get_value(values.len() - 1 - row), text(value), "{ty}");
            }
        }
    }

    /// Integers side by side cast to another integer type as each value does on its own: those that all fit, one
    /// that doesn't (an error, or a NULL for TRY_CAST), and NULLs among them.
    #[test]
    fn integers_side_by_side_cast_like_each_value() {
        let types = [
            LogicalType::TINYINT,
            LogicalType::SMALLINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::UTINYINT,
            LogicalType::USMALLINT,
            LogicalType::UINTEGER,
            LogicalType::UBIGINT,
        ];
        let edges: [i128; 24] = [
            0,
            1,
            -1,
            100,
            -100,
            127,
            128,
            -128,
            -129,
            255,
            256,
            65_535,
            65_536,
            32_767,
            32_768,
            -32_768,
            -32_769,
            i32::MAX as i128,
            i32::MAX as i128 + 1,
            i32::MIN as i128,
            i32::MIN as i128 - 1,
            i64::MAX as i128,
            i64::MIN as i128,
            u64::MAX as i128,
        ];
        let one = |value: &Value, target: &LogicalType| {
            let mut result = Vector::new(target.clone(), 1);
            cast_vector(&Vector::constant(value), &mut result, 1, CastMode::Try).unwrap();
            result.get_value(0)
        };
        for from in &types {
            // the values the source type holds, and a NULL among them
            let values: Vec<Value> = edges
                .iter()
                .filter_map(|&edge| cast_value(&Value::hugeint(edge), from).ok())
                .collect();
            let count = values.len() + 1;
            let mut source = Vector::new(from.clone(), count);
            source.prepare_flat(count);
            for (row, value) in values.iter().enumerate() {
                source.set_value(row + 1, value).unwrap();
            }
            source.set_null(0, true);
            for to in &types {
                let expected: Vec<Value> = std::iter::once(Value::null(to.clone()))
                    .chain(values.iter().map(|value| one(value, to)))
                    .collect();
                let mut tried = Vector::new(to.clone(), count);
                cast_vector(&source, &mut tried, count, CastMode::Try).unwrap();
                let found: Vec<Value> = (0..count).map(|row| tried.get_value(row)).collect();
                assert_eq!(found, expected, "{from:?} to {to:?}");
                // a strict cast gives the same values, or fails where one doesn't fit
                let mut strict = Vector::new(to.clone(), count);
                let cast = cast_vector(&source, &mut strict, count, CastMode::Strict);
                let fits = expected[1..].iter().all(|value| !value.is_null());
                assert_eq!(cast.is_ok(), fits, "{from:?} to {to:?}");
                if fits {
                    let found: Vec<Value> = (0..count).map(|row| strict.get_value(row)).collect();
                    assert_eq!(found, expected, "{from:?} to {to:?}");
                }
            }
        }
    }

    #[test]
    fn strings_to_integers_like_pintaildb() {
        let cast = |s: &str| try_cast_string_to_integer(s.as_bytes());
        assert_eq!(cast("42"), Some(42));
        assert_eq!(cast("  -42  "), Some(-42));
        assert_eq!(cast("+7"), Some(7));
        assert_eq!(cast("1_000"), Some(1000));
        assert_eq!(cast("1__0"), None);
        assert_eq!(cast("1.5"), Some(2));
        assert_eq!(cast("1.49"), Some(1));
        assert_eq!(cast("-2.5"), Some(-3));
        assert_eq!(cast("1e3"), Some(1000));
        assert_eq!(cast("15e-1"), Some(2));
        assert_eq!(cast("0x1F"), Some(31));
        assert_eq!(cast("0b101"), Some(5));
        assert_eq!(cast("."), None);
        assert_eq!(cast("abc"), None);
        assert_eq!(cast(""), None);
        assert_eq!(cast("- 1"), None);
    }

    #[test]
    fn strings_to_uhugeint_like_pintaildb() {
        let cast = |s: &str| try_cast_string_to_uhugeint(s.as_bytes());
        let max = u128::MAX;
        assert_eq!(cast(&max.to_string()), Some(max));
        assert_eq!(cast("340282366920938463463374607431768211455e0"), Some(max));
        assert_eq!(cast("34028236692093846346337460743176821145.5e1"), Some(max));
        assert_eq!(cast("0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF"), Some(max));
        assert_eq!(cast("340282366920938463463374607431768211456"), None);
        assert_eq!(cast("340282366920938463463374607431768211455.5"), None);
        assert_eq!(cast("abc"), None);
    }

    #[test]
    fn decimals_cast_like_pintaildb() {
        let cast = |value: Value, target: &LogicalType| {
            cast_decimal_value(&value, target)
                .map(|v| v.try_to_string().unwrap())
                .map_err(|e| e.to_string())
        };
        let d = |unscaled, width, scale| Value::decimal(unscaled, width, scale).unwrap();
        assert_eq!(cast(d(15, 2, 1), &LogicalType::DOUBLE).unwrap(), "1.5");
        assert_eq!(cast(d(15, 2, 1), &LogicalType::INTEGER).unwrap(), "2");
        assert_eq!(cast(d(-25, 2, 1), &LogicalType::INTEGER).unwrap(), "-3");
        assert_eq!(cast(d(1234, 4, 2), &LogicalType::decimal(4, 1)).unwrap(), "12.3");
        assert_eq!(cast(d(1235, 4, 2), &LogicalType::decimal(4, 1)).unwrap(), "12.4");
        assert_eq!(cast(d(15, 2, 1), &LogicalType::decimal(5, 3)).unwrap(), "1.500");
        assert_eq!(
            cast(d(1234, 4, 1), &LogicalType::decimal(3, 1)).unwrap_err(),
            "Conversion Error: Casting value \"123.4\" to type DECIMAL(3,1) failed: value is out of range!"
        );
        assert_eq!(cast(Value::integer(12), &LogicalType::decimal(4, 1)).unwrap(), "12.0");
        assert_eq!(
            cast(Value::integer(1000), &LogicalType::decimal(4, 1)).unwrap_err(),
            "Conversion Error: Could not cast value 1000 to DECIMAL(4,1)"
        );
        assert_eq!(cast(Value::double(1.25), &LogicalType::decimal(4, 1)).unwrap(), "1.3");
        assert_eq!(
            cast(Value::varchar(" 1.25 "), &LogicalType::decimal(4, 1)).unwrap(),
            "1.3"
        );
        assert_eq!(
            cast(Value::varchar("-1.2e1"), &LogicalType::decimal(4, 1)).unwrap(),
            "-12.0"
        );
        assert_eq!(
            cast(Value::varchar("abc"), &LogicalType::decimal(4, 1)).unwrap_err(),
            "Conversion Error: Could not convert string \"abc\" to DECIMAL(4,1)"
        );
    }

    #[test]
    fn floats_round_half_to_even() {
        assert_eq!(i32::from_number(Number::Double(2.5)), Some(2));
        assert_eq!(i32::from_number(Number::Double(3.5)), Some(4));
        assert_eq!(i8::from_number(Number::Double(127.6)), None);
        assert_eq!(i8::from_number(Number::Double(-128.4)), Some(-128));
        assert_eq!(i64::from_number(Number::Double(f64::NAN)), None);
        assert_eq!(f32::from_number(Number::Double(1e300)), None);
        // (U)HUGEINT rounds to FLOAT once, like the C++ baseline: 2^64 - 2^40 + 1 is nearest to 2^64 - 2^40
        let below = 18446742974197923840i128;
        assert_eq!(f32::from_number(Number::Int(below + 1)), Some(below as f32));
        assert_eq!(below as f32 as f64, 18446742974197923840.0);
    }

    /// Integers side by side become the doubles that each does by itself, those past 64 bits too, and NULLs stay.
    #[test]
    fn integers_to_doubles_are_those_of_each() {
        fn check<S: CastNumber>(ty: LogicalType, values: &[S]) {
            let mut source = Vector::from_fn::<S>(ty.clone(), values.len() + 1, |i| values[i % values.len()]);
            source.validity_mut().set_invalid(values.len());
            let mut result = Vector::new(LogicalType::DOUBLE, values.len() + 1);
            numeric_to::<S>(&source, &mut result, values.len() + 1, CastMode::Strict).unwrap();
            for (row, &value) in values.iter().enumerate() {
                let alone = f64::from_number(value.to_number()).unwrap();
                assert_eq!(
                    result.data::<f64>()[row].to_bits(),
                    alone.to_bits(),
                    "{ty}: {}",
                    value.render()
                );
                assert!(result.validity().is_valid(row));
            }
            assert!(!result.validity().is_valid(values.len()));
        }
        // (the last ones are halfway between two doubles, and next to that)
        let narrow = [
            0,
            1,
            -1,
            i64::MAX,
            i64::MIN,
            (1 << 53) + 1,
            (1 << 54) + 2,
            (1 << 54) + 3,
            -(1 << 54) - 2,
        ];
        check(LogicalType::BIGINT, &narrow);
        check(
            LogicalType::UBIGINT,
            &[0, 1, u64::MAX, (1 << 63) + 1024, (1 << 63) + 1025],
        );
        check(LogicalType::INTEGER, &[0, i32::MIN, i32::MAX, -7]);
        check(LogicalType::UTINYINT, &[0u8, 255]);
        let wide = narrow.map(i128::from);
        check(LogicalType::HUGEINT, &wide);
        check(
            LogicalType::HUGEINT,
            &[1, i128::MAX, i128::MIN, 1 << 63, -(1 << 63) - 1, (1 << 100) + 1],
        );
    }

    /// The one-pass parse of plain decimals reads what the general one does, and leaves the rest to it.
    #[test]
    fn plain_decimal_matches_any_decimal() {
        // `|` between them, as some are empty or have spaces
        let inputs = "0|1|-1|12.5|-12.50|0.07|1.|-0|-0.00|007|99.99|100.00|999999999999999999|1234567890123.45|12.345|\
                      .5|-||1e2| 1|1_0|+1|1.2.3|--1|9999999999999.99|1234567890123456789|99999999999999999.99";
        for (width, scale) in [(15, 2), (4, 2), (2, 0), (18, 3), (38, 10), (3, 3)] {
            for input in inputs.split('|') {
                let plain = plain_decimal(input.as_bytes(), width, scale);
                let any = any_decimal(input.as_bytes(), width, scale);
                if plain.is_some() {
                    assert_eq!(plain, any, "{input:?} as DECIMAL({width},{scale})");
                }
                assert_eq!(string_to_decimal(input.as_bytes(), width, scale), any, "{input:?}");
            }
        }
    }

    /// The one-pass parse of plain doubles reads what the general one does, bit for bit, and leaves the rest to it.
    #[test]
    fn plain_double_matches_any_double() {
        let mut inputs: Vec<String> = "0|1|-1|+1|12.5|-12.50|0.07|1.|.5|-.5|-0|-0.00|007|0.1|0.3|2.675|1.005|                                       999999999999999|9999999999999999|123456789012345.6|1.234567890123456|                                       0.000000000000001|.|-|+|-+1|1.2.3|1e2| 1|1 |1_0|inf|nan|"
            .split('|')
            .map(str::to_string)
            .collect();
        // prices as they are written: digits, a point, two digits
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let digits = (x % 16) as u32;
            let n = x % 10u64.pow(digits.max(1));
            let at = (x >> 40) as usize % (digits as usize + 2);
            let mut text = n.to_string();
            if at <= text.len() {
                text.insert(at, '.');
            }
            if x & 1 == 1 {
                text.insert(0, '-');
            }
            inputs.push(text);
        }
        for input in &inputs {
            let any = any_double(input.as_bytes());
            if let Some(plain) = plain_double(input.as_bytes()) {
                assert_eq!(Some(plain.to_bits()), any.map(f64::to_bits), "{input:?}");
            }
            assert_eq!(
                try_cast_string_to_double(input.as_bytes()).map(f64::to_bits),
                any.map(f64::to_bits),
                "{input:?}"
            );
        }
    }

    /// The one-pass parse of plain integers reads what the general one does, and leaves the rest to it.
    #[test]
    fn plain_integer_matches_any_integer() {
        let mut inputs: Vec<String> = "0|-0|1|-1|+1|007|-007|17|123456789012345678|-123456789012345678|\
                                       1234567890123456789|99999999999999999999|1.5|1e3| 1|1 |1_000|0x1F|0b11|-|+||\
                                       --1|1-"
            .split('|')
            .map(str::to_string)
            .collect();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let digits = (x % 19) as u32;
            let mut text = (x % 10u64.pow(digits.max(1))).to_string();
            if x & 1 == 1 {
                text.insert(0, '-');
            }
            inputs.push(text);
        }
        for input in &inputs {
            for hugeint in [false, true] {
                let any = any_integer(input.as_bytes(), hugeint);
                if let Some(plain) = plain_integer(input.as_bytes()) {
                    assert_eq!(Some(plain), any, "{input:?}");
                }
                assert_eq!(string_to_integer(input.as_bytes(), hugeint), any, "{input:?}");
            }
        }
    }

    /// `parses_as` says what the VARCHAR cast in try mode does, value by value.
    #[test]
    fn parses_as_matches_the_cast() {
        let texts = "0|-0|1|-1|+1|007|127|128|-128|-129|255|256|32767|65536|2147483648|-2147483649|\
                     9223372036854775807|9223372036854775808|18446744073709551616|1e3|1.5|-1.5|.5|1.|.|-|+|| 1|1 |\
                     1_000|0x1F|0b11|inf|-inf|nan|infinity|abc|t|f|true|false|yes|no|y|n|TRUE|\
                     1992-01-02|1992-1-2|1992-01-02 10:00:00|1992-01-02T10:00:00|92-01-02|1992/01/02|1992-02-30|\
                     -infinity|epoch|99999-01-01|0001-01-01|1992-01-02 |  1992-01-02|1992-01-02x|12.345|\
                     99999.99|123456.789|-0.001|1e-3|12,5|3.14159265358979|1.7976931348623157e309";
        let types = [
            LogicalType::DATE,
            LogicalType::BOOLEAN,
            LogicalType::DOUBLE,
            LogicalType::TINYINT,
            LogicalType::SMALLINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::UTINYINT,
            LogicalType::USMALLINT,
            LogicalType::UINTEGER,
            LogicalType::UBIGINT,
            LogicalType::HUGEINT,
            LogicalType::decimal(15, 2),
            LogicalType::decimal(4, 1),
            LogicalType::decimal(18, 3),
            LogicalType::decimal(38, 10),
        ];
        for ty in &types {
            for text in texts.split('|') {
                let mut single = Vector::new(LogicalType::VARCHAR, 1);
                single.set_value(0, &Value::varchar(text)).unwrap();
                let mut result = Vector::new(ty.clone(), 1);
                let cast =
                    cast_vector(&single, &mut result, 1, CastMode::Try).is_ok() && !result.get_value(0).is_null();
                assert_eq!(parses_as(ty, text.as_bytes()), Some(cast), "{text:?} as {ty}");
            }
        }
    }
}
