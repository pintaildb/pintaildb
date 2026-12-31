// Ported from cpp-baseline/src/function/scalar/string/*.cpp and
// cpp-baseline/extension/core_functions/scalar/string/*.cpp @ rust-port-baseline
//
//! The string functions. They run row by row over `Value`s; the vectorized loops come with
//! Phase 13. Lengths count characters, except in the `_grapheme` functions.

use super::bit_functions::strict_rows;
use super::nested::row_wise;
use super::{ScalarCallback, ScalarFunction, ScalarFunctionSet};
use pintaildb_common::string_util;
use pintaildb_common::types::{LogicalType, LogicalTypeId, StringT};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result, executor};
use unicode_segmentation::UnicodeSegmentation;

fn invalid_input(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

fn bytes_of(value: &Value) -> &[u8] {
    match value.data() {
        ValueData::Bytes(bytes) => bytes,
        _ => unreachable!("a string"),
    }
}

fn text(value: &Value) -> String {
    String::from_utf8_lossy(bytes_of(value)).into_owned()
}

fn integer(value: &Value) -> i64 {
    value.as_i128().expect("an integer") as i64
}

const SUBSTRING_UPPER_BOUND: i64 = u32::MAX as i64;
const SUBSTRING_LOWER_BOUND: i64 = -SUBSTRING_UPPER_BOUND - 1;

/// `AssertInSupportedRange`.
pub(super) fn check_substring_range(size: usize, offset: i64, length: i64) -> Result<()> {
    let out_of_range = |message: String| Err(Error::new(ErrorKind::OutOfRange, message));
    if size as i64 > SUBSTRING_UPPER_BOUND {
        return out_of_range(format!("Substring input size is too large (> {SUBSTRING_UPPER_BOUND})"));
    }
    for (name, value) in [("offset", offset), ("length", length)] {
        if value < SUBSTRING_LOWER_BOUND {
            return out_of_range(format!(
                "Substring {name} outside of supported range (< {SUBSTRING_LOWER_BOUND})"
            ));
        }
        if value > SUBSTRING_UPPER_BOUND {
            return out_of_range(format!(
                "Substring {name} outside of supported range (> {SUBSTRING_UPPER_BOUND})"
            ));
        }
    }
    Ok(())
}

/// `SubstringStartEnd` and `SubstringASCIIBounds`, on a string of `size` units.
fn substring_bounds(size: i64, offset: i64, length: i64) -> Option<(usize, usize)> {
    if length == 0 {
        return None;
    }
    let mut length = length;
    let mut start = offset;
    if offset > 0 {
        start = offset - 1;
    } else if offset == 0 {
        length -= 1;
        if length <= 0 {
            return None;
        }
    }
    let mut end = start + length;
    if length < 0 {
        end = start;
        start += length;
    }
    if offset < 0 {
        start += size;
        end += size;
    }
    let (start, end) = (start.clamp(0, size), end.clamp(0, size));
    (start < end).then_some((start as usize, end as usize))
}

/// `substring` of the characters `from..to` of each of the first `count` strings of `input`, where `to` is at most
/// [`StringT::INLINE_LENGTH`]: a constant range at the start, as in `substring(phone, 1, 2)`. While the first `to` bytes
/// are ASCII they are the characters, whatever follows them, so a row takes a word of its string and shifts it.
fn substring_of_start(input: &UnifiedFormat, count: usize, from: usize, to: usize, result: &mut Vector) {
    /// The most bytes of a result: characters of up to four bytes.
    const LONGEST: usize = StringT::INLINE_LENGTH * 4;
    /// The bytes a long string has in itself, which are read without a look at the rest.
    const PREFIX: usize = 4;
    let strings = input.data::<StringT>();
    let all_valid = input.validity.all_valid();
    let not_ascii = u128::from_le_bytes([0x80; 16]) & ((1u128 << (8 * to)) - 1);
    result.write_short_strs::<LONGEST>(count, |row, out| {
        let index = input.sel.get(row);
        if !all_valid && !input.validity.is_valid(index) {
            return None;
        }
        let string = &strings[index];
        let word = match string.inlined_words() {
            Some((low, high)) => u128::from(low) | (u128::from(high) << 64),
            None if to <= PREFIX => u128::from(u32::from_le_bytes(string.prefix())),
            None => {
                let start = input
                    .str_at(row)
                    .first_chunk::<8>()
                    .expect("more than an inlined string has");
                let rest = input.str_at(row)[8..]
                    .first_chunk::<4>()
                    .expect("more than an inlined string has");
                u128::from(u64::from_le_bytes(*start)) | (u128::from(u32::from_le_bytes(*rest)) << 64)
            }
        };
        if word & not_ascii == 0 {
            out[..16].copy_from_slice(&(word >> (8 * from)).to_le_bytes());
            return Some(string.len().min(to).saturating_sub(from));
        }
        let text = String::from_utf8_lossy(input.str_at(row));
        let mut length = 0;
        for c in text.chars().skip(from).take(to - from) {
            length += c.encode_utf8(&mut out[length..]).len();
        }
        Some(length)
    });
}

fn substring(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let input = args.column(0).to_unified(count);
    let constant = |at: usize| {
        let column = args.column(at);
        (count > 0 && column.vector_type() == VectorType::Constant)
            .then(|| column.to_unified(1))
            .filter(|format| format.is_valid(0))
            .map(|format| format.data::<i64>()[format.sel.get(0)])
    };
    if args.column_count() > 2
        && let (Some(offset), Some(length)) = (constant(1), constant(2))
        && offset > 0
        && length > 0
        && let Some(to) = (offset - 1)
            .checked_add(length)
            .filter(|&to| to <= StringT::INLINE_LENGTH as i64)
    {
        result.prepare_flat(count);
        substring_of_start(&input, count, offset as usize - 1, to as usize, result);
        return Ok(());
    }
    let offsets = args.column(1).to_unified(count);
    let lengths = (args.column_count() > 2).then(|| args.column(2).to_unified(count));
    let integer_at = |format: &UnifiedFormat, row: usize| format.data::<i64>()[format.sel.get(row)];
    result.prepare_flat(count.max(1));
    let mut failure = None;
    result.write_strs(count, |row, out| {
        if failure.is_some()
            || !input.is_valid(row)
            || !offsets.is_valid(row)
            || lengths.as_ref().is_some_and(|l| !l.is_valid(row))
        {
            return false;
        }
        let bytes = input.str_at(row);
        let offset = integer_at(&offsets, row);
        let length = lengths.as_ref().map_or(i64::from(u32::MAX), |l| integer_at(l, row));
        if let Err(error) = check_substring_range(bytes.len(), offset, length) {
            failure = Some(error);
            return false;
        }
        if bytes.is_ascii() {
            if let Some((from, to)) = substring_bounds(bytes.len() as i64, offset, length) {
                out.extend_from_slice(&bytes[from..to]);
            }
        } else {
            let text = String::from_utf8_lossy(bytes);
            let chars: Vec<char> = text.chars().collect();
            if let Some((from, to)) = substring_bounds(chars.len() as i64, offset, length) {
                out.extend(chars[from..to].iter().collect::<String>().bytes());
            }
        }
        true
    });
    failure.map_or(Ok(()), Err)
}

/// `SubstringGrapheme`.
fn substring_grapheme(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input = text(&row[0]);
        let (offset, length) = (integer(&row[1]), row.get(2).map_or(i64::from(u32::MAX), integer));
        check_substring_range(input.len(), offset, length)?;
        let graphemes: Vec<&str> = input.graphemes(true).collect();
        Ok(Value::varchar(
            match substring_bounds(graphemes.len() as i64, offset, length) {
                Some((start, end)) => graphemes[start..end].concat(),
                None => String::new(),
            },
        ))
    })
}

fn replace(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let (input, from, to) = (text(&row[0]), text(&row[1]), text(&row[2]));
        Ok(Value::varchar(if from.is_empty() {
            input
        } else {
            input.replace(&from, &to)
        }))
    })
}

fn reverse(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_str(args.column(0), result, args.len(), |input, out| {
        // ASCII goes byte by byte: a carriage return and line feed would be one grapheme cluster.
        if input.is_ascii() {
            out.extend(input.iter().rev());
        } else {
            let input = String::from_utf8_lossy(input);
            out.extend(input.graphemes(true).rev().flat_map(str::bytes));
        }
    });
    Ok(())
}

/// Whether `c` is a space (Unicode's category Zs), which tabs and line breaks are not.
fn is_space(c: char) -> bool {
    c.is_whitespace() && !matches!(c, '\t'..='\r' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// `input` without the characters in `row[1]` at its ends.
fn trim_characters(row: &[Value], left: bool, right: bool) -> Value {
    let input = text(&row[0]);
    let characters: Vec<char> = text(&row[1]).chars().collect();
    let in_set = |c: char| characters.contains(&c);
    let mut out = input.as_str();
    if left {
        out = out.trim_start_matches(in_set);
    }
    if right {
        out = out.trim_end_matches(in_set);
    }
    Value::varchar(out)
}

fn trim_with(args: &DataChunk, result: &mut Vector, left: bool, right: bool) -> Result<()> {
    if args.columns().len() > 1 {
        return strict_rows(args, result, |row| Ok(trim_characters(row, left, right)));
    }
    executor::unary_str_to_str(args.column(0), result, args.len(), |mut input, out| {
        if input.is_ascii() {
            while let (true, [b' ', rest @ ..]) = (left, input) {
                input = rest;
            }
            while let (true, [rest @ .., b' ']) = (right, input) {
                input = rest;
            }
            out.extend_from_slice(input);
        } else {
            let input = String::from_utf8_lossy(input);
            let mut trimmed = &*input;
            if left {
                trimmed = trimmed.trim_start_matches(is_space);
            }
            if right {
                trimmed = trimmed.trim_end_matches(is_space);
            }
            out.extend_from_slice(trimmed.as_bytes());
        }
    });
    Ok(())
}

fn trim(args: &DataChunk, result: &mut Vector) -> Result<()> {
    trim_with(args, result, true, true)
}

fn ltrim(args: &DataChunk, result: &mut Vector) -> Result<()> {
    trim_with(args, result, true, false)
}

fn rtrim(args: &DataChunk, result: &mut Vector) -> Result<()> {
    trim_with(args, result, false, true)
}

/// `LeftScalarFunction` over grapheme clusters.
fn left_grapheme(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input = text(&row[0]);
        let graphemes: Vec<&str> = input.graphemes(true).collect();
        let (count, size) = (integer(&row[1]), graphemes.len() as i64);
        let take = if count >= 0 {
            count.min(size)
        } else {
            (size + count).max(0)
        };
        Ok(Value::varchar(graphemes[..take as usize].concat()))
    })
}

/// `RightScalarFunction` over grapheme clusters.
fn right_grapheme(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input = text(&row[0]);
        let graphemes: Vec<&str> = input.graphemes(true).collect();
        let (count, size) = (integer(&row[1]), graphemes.len() as i64);
        let take = if count >= 0 {
            count.min(size)
        } else {
            (size + count).max(0)
        };
        Ok(Value::varchar(graphemes[(size - take) as usize..].concat()))
    })
}

/// `AssertInSupportedRange` of `left`'s substring: a count beyond what a string can hold is refused.
/// A negative count, like any count of `right`, is bounded by the string's length first.
fn substring_length_in_range(length: i64) -> Result<()> {
    if length > SUBSTRING_UPPER_BOUND {
        return Err(pintaildb_common::Error::new(
            pintaildb_common::ErrorKind::OutOfRange,
            "Substring length outside of supported range",
        ));
    }
    Ok(())
}

fn left(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let chars: Vec<char> = text(&row[0]).chars().collect();
        let count = integer(&row[1]);
        substring_length_in_range(count)?;
        let size = chars.len() as i64;
        let take = if count >= 0 {
            count.min(size)
        } else {
            (size + count).max(0)
        };
        Ok(Value::varchar(chars[..take as usize].iter().collect::<String>()))
    })
}

fn right(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let chars: Vec<char> = text(&row[0]).chars().collect();
        let count = integer(&row[1]);
        let size = chars.len() as i64;
        let take = if count >= 0 {
            count.min(size)
        } else {
            (size + count).max(0)
        };
        Ok(Value::varchar(
            chars[(size - take) as usize..].iter().collect::<String>(),
        ))
    })
}

/// A test of two strings on their bytes, row by row; a NULL on either side gives NULL. False, with
/// nothing done, if an argument is not a vector of strings. Of a string column read with its dictionary and a
/// constant (a pattern), the test runs once per entry of the dictionary, and the result is a dictionary vector of
/// those, with the input's rows.
pub(super) fn string_predicate(args: &DataChunk, result: &mut Vector, f: impl Fn(&[u8], &[u8]) -> bool) -> bool {
    use pintaildb_common::types::PhysicalType;
    use pintaildb_common::vector::VectorType;
    let is_strings = |v: &Vector| v.physical_type() == PhysicalType::Varchar;
    if args.column_count() != 2 || !is_strings(args.column(0)) || !is_strings(args.column(1)) {
        return false;
    }
    let count = args.len();
    let (left, right) = (args.column(0), args.column(1));
    if count > 0
        && right.vector_type() == VectorType::Constant
        && let Some((dictionary, child)) = left.dictionary()
        && child.vector_type() == VectorType::Flat
        && let Some(indices) = dictionary.indices()
        && indices.len() >= count
    {
        let entries = pintaildb_common::vector::max_index(&indices[..count]) as usize + 1;
        if entries <= count {
            let mut values = Vector::new(result.logical_type().clone(), entries);
            predicate_rows(child, right, entries, &mut values, &f);
            values.slice(dictionary, count);
            *result = values;
            return true;
        }
    }
    predicate_rows(left, right, count, result, &f);
    true
}

/// [`string_predicate`] of the first `count` rows of two vectors of strings, into `result` as a flat vector.
fn predicate_rows(left: &Vector, right: &Vector, count: usize, result: &mut Vector, f: impl Fn(&[u8], &[u8]) -> bool) {
    let constant = right.vector_type() == pintaildb_common::vector::VectorType::Constant;
    let (left, right) = (left.to_unified(count), right.to_unified(count));
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    let out = &mut result.data_mut::<bool>()[..count];
    // a constant second argument, as a pattern nearly always is: read once
    if constant && count > 0 && right.is_valid(0) {
        let pattern = right.str_at(0);
        for (row, out) in out.iter_mut().enumerate() {
            if left.is_valid(row) {
                *out = f(left.str_at(row), pattern);
            } else {
                nulls.push(row);
            }
        }
        for row in nulls {
            result.set_null(row, true);
        }
        return;
    }
    for (row, out) in out.iter_mut().enumerate() {
        if left.is_valid(row) && right.is_valid(row) {
            *out = f(left.str_at(row), right.str_at(row));
        } else {
            nulls.push(row);
        }
    }
    for row in nulls {
        result.set_null(row, true);
    }
}

fn starts_with(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if string_predicate(args, result, |text, prefix| text.starts_with(prefix)) {
        return Ok(());
    }
    strict_rows(args, result, |row| {
        Ok(Value::boolean(bytes_of(&row[0]).starts_with(bytes_of(&row[1]))))
    })
}

fn ends_with(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if string_predicate(args, result, |text, suffix| text.ends_with(suffix)) {
        return Ok(());
    }
    strict_rows(args, result, |row| {
        Ok(Value::boolean(bytes_of(&row[0]).ends_with(bytes_of(&row[1]))))
    })
}

fn instr(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let (input, needle) = (text(&row[0]), text(&row[1]));
        Ok(Value::bigint(match input.find(&needle) {
            Some(at) => input[..at].chars().count() as i64 + 1,
            None => 0,
        }))
    })
}

fn ascii(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        Ok(Value::integer(text(&row[0]).chars().next().map_or(0, |c| c as i32)))
    })
}

// Ported from cpp-baseline/extension/core_functions/scalar/string/parse_formatted_bytes.cpp @ rust-port-baseline
/// `parse_formatted_bytes('1.5 KiB')`: the bytes a size as `memory_limit` spells it stands for.
fn parse_formatted_bytes(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        crate::execution::temporary::parse_formatted_bytes(&text(&row[0]))
            .map(Value::ubigint)
            .map_err(|message| pintaildb_common::Error::new(pintaildb_common::ErrorKind::InvalidInput, message))
    })
}

fn unicode(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        Ok(Value::integer(text(&row[0]).chars().next().map_or(-1, |c| c as i32)))
    })
}

fn split_on(input: &str, separator: &str) -> Vec<Value> {
    if separator.is_empty() {
        return input.chars().map(|c| Value::varchar(c.to_string())).collect();
    }
    input.split(separator).map(Value::varchar).collect()
}

fn string_split(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        let parts = if row[1].is_null() {
            vec![row[0].clone()]
        } else {
            split_on(&text(&row[0]), &text(&row[1]))
        };
        Value::new(ty.clone(), ValueData::List(parts))
    })
}

fn split_part(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let parts = split_on(&text(&row[0]), &text(&row[1]));
        let index = integer(&row[2]);
        let size = parts.len() as i64;
        let at = if index > 0 {
            index - 1
        } else if index < 0 {
            size + index
        } else {
            -1
        };
        Ok(usize::try_from(at)
            .ok()
            .and_then(|at| parts.get(at).cloned())
            .unwrap_or_else(|| Value::varchar("")))
    })
}

fn translate(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let from: Vec<char> = text(&row[1]).chars().collect();
        let to: Vec<char> = text(&row[2]).chars().collect();
        let mapped: String = text(&row[0])
            .chars()
            .filter_map(|c| match from.iter().position(|f| *f == c) {
                Some(at) => to.get(at).copied(),
                None => Some(c),
            })
            .collect();
        Ok(Value::varchar(mapped))
    })
}

/// The two hexadecimal digits of `byte`, with those from ten on counted from `ten`. Worked out rather than looked up,
/// so that a loop over bytes becomes one over vectors of them.
#[inline(always)]
fn hex_pair(byte: u8, ten: u8) -> [u8; 2] {
    let digit = |half: u8| half + if half < 10 { b'0' } else { ten - 10 };
    [digit(byte >> 4), digit(byte & 15)]
}

/// The digits of a digest of `N` bytes, in lower case; `M` is twice `N`. Those of MD5 and SHA-1 are too short for vectors
/// of bytes to pay off: looking their digits up is faster.
pub(super) fn hex_digest<const N: usize, const M: usize>(digest: [u8; N]) -> [u8; M] {
    const { assert!(M == 2 * N) };
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = [0; M];
    for i in 0..N {
        let byte = digest[i];
        [text[2 * i], text[2 * i + 1]] = if N < 32 {
            [DIGITS[usize::from(byte >> 4)], DIGITS[usize::from(byte & 15)]]
        } else {
            hex_pair(byte, b'a')
        };
    }
    text
}

fn hex(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_str(args.column(0), result, args.len(), |input, out| {
        out.resize(2 * input.len(), 0);
        for (pair, &byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(input) {
            *pair = hex_pair(byte, b'A');
        }
    });
    Ok(())
}

/// The digits of `value` in upper case at the start of `text`, without leading zeros; gives their number.
fn hex_digits<const N: usize>(value: u128, text: &mut [u8; N]) -> usize {
    let digits = (128 - value.leading_zeros()).div_ceil(4).max(1) as usize;
    for (i, digit) in text[..digits].iter_mut().enumerate() {
        *digit = b"0123456789ABCDEF"[(value >> (4 * (digits - 1 - i))) as usize & 15];
    }
    digits
}

/// `HexIntegralOperator` (BIGINT, UBIGINT) and `HexHugeIntOperator` (HUGEINT): a negative value
/// prints as two's complement of the width of its type.
fn hex_integer(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let input = args.column(0);
    match input.logical_type().id() {
        LogicalTypeId::HugeInt => executor::unary_to_short_str(input, result, args.len(), |v: i128, text| {
            hex_digits::<32>(v as u128, text)
        }),
        LogicalTypeId::UBigInt => executor::unary_to_short_str(input, result, args.len(), |v: u64, text| {
            hex_digits::<16>(v.into(), text)
        }),
        _ => executor::unary_to_short_str(input, result, args.len(), |v: i64, text| {
            hex_digits::<16>((v as u64).into(), text)
        }),
    }
    Ok(())
}

fn hex_uhugeint(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_to_short_str(args.column(0), result, args.len(), hex_digits::<32>);
    Ok(())
}

fn bin_uhugeint(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let ValueData::UInt128(value) = row[0].data() else {
            unreachable!("a UHUGEINT")
        };
        Ok(Value::varchar(format!("{value:b}")))
    })
}

/// `WriteBignumDigits`: a BIGNUM has no fixed width, so a negative value is a sign and its
/// magnitude rather than two's complement.
fn bignum_digits(value: &Value, bits_per_digit: u32) -> String {
    use pintaildb_common::types::bignum;
    let bytes = bytes_of(value);
    let magnitude = bignum::magnitude(bytes);
    let Some(start) = magnitude.iter().position(|b| *b != 0) else {
        return "0".to_string();
    };
    let mut out = String::new();
    if bignum::is_negative(bytes) {
        out.push('-');
    }
    let per_byte = 8 / bits_per_digit;
    let mask = (1u8 << bits_per_digit) - 1;
    for (i, byte) in magnitude[start..].iter().enumerate() {
        let digits = if i == 0 {
            (8 - byte.leading_zeros()).div_ceil(bits_per_digit)
        } else {
            per_byte
        };
        for d in (1..=digits).rev() {
            let digit = (byte >> ((d - 1) * bits_per_digit)) & mask;
            out.push(
                char::from_digit(u32::from(digit), 16)
                    .expect("a digit")
                    .to_ascii_uppercase(),
            );
        }
    }
    out
}

fn hex_bignum(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| Ok(Value::varchar(bignum_digits(&row[0], 4))))
}

fn bin_bignum(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| Ok(Value::varchar(bignum_digits(&row[0], 1))))
}

fn bin(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let text: String = bytes_of(&row[0]).iter().map(|b| format!("{b:08b}")).collect();
        Ok(Value::varchar(text))
    })
}

fn bin_integer(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let text = match row[0].data() {
            ValueData::Int128(v) => format!("{:b}", *v as u128),
            ValueData::UInt64(v) => format!("{v:b}"),
            _ => format!("{:b}", row[0].as_i128().expect("an integer") as i64 as u64),
        };
        Ok(Value::varchar(text))
    })
}

fn unhex(args: &DataChunk, result: &mut Vector) -> Result<()> {
    // The value of the digit at the start of `rest`.
    let digit = |rest: &[u8]| {
        (rest[0] as char).to_digit(16).map(|digit| digit as u8).ok_or_else(|| {
            let c = String::from_utf8_lossy(rest).chars().next().expect("a character");
            invalid_input(format!("Invalid input for hex digit: {c}"))
        })
    };
    executor::unary_str_to_str_fallible(args.column(0), result, args.len(), |input, out| {
        // An odd number of characters: the first digit is a byte of its own. In a text that isn't ASCII, where the
        // number of bytes may differ in this, the character that isn't a digit is found either way.
        let first = input.len() % 2;
        if first == 1 {
            out.push(digit(input)?);
        }
        for at in (first..input.len()).step_by(2) {
            out.push(digit(&input[at..])? << 4 | digit(&input[at + 1..])?);
        }
        Ok(())
    })
}

/// Runs `ascii` on the bytes of two strings that are both ASCII and `chars` on their characters otherwise, as C++
/// compares bytes only when both are ASCII (`StringIsAscii`, `GetStringCharacters`).
pub(super) fn by_letters<R>(
    a: &[u8],
    b: &[u8],
    ascii: impl FnOnce(&[u8], &[u8]) -> R,
    chars: impl FnOnce(&[char], &[char]) -> R,
) -> R {
    if a.is_ascii() && b.is_ascii() {
        return ascii(a, b);
    }
    let letters = |s: &[u8]| String::from_utf8_lossy(s).chars().collect::<Vec<char>>();
    chars(&letters(a), &letters(b))
}

/// `LevenshteinDistance`: two rows of the distance table, with an interrupt check (and with it the query's
/// `max_execution_time`) before each row, as C++ checks.
fn levenshtein_distance<T: PartialEq>(left: &[T], right: &[T]) -> Result<i64> {
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (i, l) in left.iter().enumerate() {
        pintaildb_common::interrupt::check()?;
        current[0] = i + 1;
        for (j, r) in right.iter().enumerate() {
            let substitute = previous[j] + usize::from(l != r);
            current[j + 1] = substitute.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    Ok(previous[right.len()] as i64)
}

/// `LevenshteinFunction`
fn levenshtein(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_str_fallible::<i64>(args.column(0), args.column(1), result, args.len(), |a, b| {
        by_letters(a, b, levenshtein_distance, levenshtein_distance)
    })
}

fn hamming(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let left: Vec<char> = text(&row[0]).chars().collect();
        let right: Vec<char> = text(&row[1]).chars().collect();
        if left.len() != right.len() {
            return Err(invalid_input("Mismatch Function: Strings must be of equal length!"));
        }
        if left.is_empty() {
            return Err(invalid_input("Mismatch Function: Strings must be of length > 0!"));
        }
        let distance = left.iter().zip(&right).filter(|(l, r)| l != r).count();
        Ok(Value::bigint(distance as i64))
    })
}

/// `TemplatedLikeOperator`: an escape at the end of the pattern is an error when the match gets
/// there.
fn like_match(text: &[char], pattern: &[char], escape: Option<char>) -> Result<bool> {
    let ends_with_escape = || Error::new(ErrorKind::Syntax, "Like pattern must not end with escape character!");
    let (mut t, mut p) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        let mut matched = false;
        if p < pattern.len() {
            let c = pattern[p];
            if Some(c) == escape {
                if p + 1 == pattern.len() {
                    return Err(ends_with_escape());
                }
                if pattern[p + 1] == text[t] {
                    t += 1;
                    p += 2;
                    matched = true;
                }
            } else if c == '%' {
                p += 1;
                star = Some((p, t));
                continue;
            } else if c == '_' || c == text[t] {
                t += 1;
                p += 1;
                matched = true;
            }
        }
        if matched {
            continue;
        }
        let Some((star_pattern, star_text)) = star else {
            return Ok(false);
        };
        star = Some((star_pattern, star_text + 1));
        p = star_pattern;
        t = star_text + 1;
    }
    // a trailing '%' only matches an empty suffix when it is not escaped
    while p < pattern.len() {
        if Some(pattern[p]) == escape {
            if p + 1 == pattern.len() {
                return Err(ends_with_escape());
            }
            // the escape sequence needs a character to match, and there is none left
            break;
        }
        if pattern[p] != '%' {
            break;
        }
        p += 1;
    }
    Ok(p == pattern.len())
}

fn escape_of(value: &Value) -> Result<Option<char>> {
    let escape = text(value);
    let mut chars = escape.chars();
    let first = chars.next();
    if chars.next().is_some() {
        return Err(Error::new(
            ErrorKind::Syntax,
            "Invalid escape string. Escape string must be empty or one character.",
        ));
    }
    Ok(first)
}

fn like_escape(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input: Vec<char> = text(&row[0]).chars().collect();
        let pattern: Vec<char> = text(&row[1]).chars().collect();
        let escape = escape_of(&row[2])?;
        Ok(Value::boolean(like_match(&input, &pattern, escape)?))
    })
}

fn ilike_escape(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input: Vec<char> = string_util::lower(&text(&row[0])).chars().collect();
        let pattern: Vec<char> = string_util::lower(&text(&row[1])).chars().collect();
        // the pattern is lowercased, so the escape character is as well
        let escape = escape_of(&row[2])?.map(|c| c.to_ascii_lowercase());
        Ok(Value::boolean(like_match(&input, &pattern, escape)?))
    })
}

fn not_like_escape(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input: Vec<char> = text(&row[0]).chars().collect();
        let pattern: Vec<char> = text(&row[1]).chars().collect();
        let escape = escape_of(&row[2])?;
        Ok(Value::boolean(!like_match(&input, &pattern, escape)?))
    })
}

fn not_ilike_escape(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input: Vec<char> = string_util::lower(&text(&row[0])).chars().collect();
        let pattern: Vec<char> = string_util::lower(&text(&row[1])).chars().collect();
        let escape = escape_of(&row[2])?.map(|c| c.to_ascii_lowercase());
        Ok(Value::boolean(!like_match(&input, &pattern, escape)?))
    })
}

/// Whether a `[...]` at the start of `pattern` takes `c`, and the size of the class.
fn glob_class(pattern: &[char], c: char) -> Option<(bool, usize)> {
    let close = pattern.iter().skip(2).position(|p| *p == ']')? + 2;
    let (negated, set) = match pattern[1] {
        '!' => (true, &pattern[2..close]),
        _ => (false, &pattern[1..close]),
    };
    let mut found = false;
    let mut at = 0;
    while at < set.len() {
        if at + 2 < set.len() && set[at + 1] == '-' {
            found |= (set[at]..=set[at + 2]).contains(&c);
            at += 3;
        } else {
            found |= set[at] == c;
            at += 1;
        }
    }
    Some((found != negated, close + 1))
}

/// `GlobFun`: one star is all that needs revisiting, the last one.
fn glob_match(text: &[char], pattern: &[char]) -> bool {
    let (mut t, mut p) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        let step = match pattern.get(p) {
            Some('*') => {
                p += 1;
                star = Some((p, t));
                continue;
            }
            Some('?') => Some(1),
            Some('[') => match glob_class(&pattern[p..], text[t]) {
                Some((true, size)) => Some(size),
                Some((false, _)) => None,
                None => return false,
            },
            Some('\\') if pattern.get(p + 1) == Some(&text[t]) => Some(2),
            Some(c) if *c == text[t] => Some(1),
            _ => None,
        };
        if let Some(step) = step {
            p += step;
            t += 1;
        } else if let Some((star_pattern, star_text)) = star {
            star = Some((star_pattern, star_text + 1));
            p = star_pattern;
            t = star_text + 1;
        } else {
            return false;
        }
    }
    while pattern.get(p) == Some(&'*') {
        p += 1;
    }
    p == pattern.len()
}

fn glob(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let input: Vec<char> = text(&row[0]).chars().collect();
        let pattern: Vec<char> = text(&row[1]).chars().collect();
        Ok(Value::boolean(glob_match(&input, &pattern)))
    })
}

fn md5_digest(input: &[u8]) -> [u8; 16] {
    use md5::Digest;
    md5::Md5::digest(input).into()
}

/// `MD5Number128Operator`: the digest's bytes as a little-endian UHUGEINT.
fn md5_number(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str(args.column(0), result, args.len(), |input| {
        u128::from_le_bytes(md5_digest(input))
    });
    Ok(())
}

/// `OverlayFunction`: `replacement` in place of `count` characters (by default as many as it has) from
/// character `start`.
fn overlay(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row.iter().any(Value::is_null) {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        let input = row[0].try_to_string()?;
        let replacement = row[1].try_to_string()?;
        let start = row[2].as_i128().unwrap_or(0) as i64;
        let mut count = replacement.chars().count() as i64;
        if let Some(given) = row.get(3).and_then(Value::as_i128)
            && given >= 0
        {
            count = given as i64;
        }
        // `CharPosToByte`: the byte where the 1-based character starts, clamped to the string
        let byte_of = |position: i64| -> usize {
            if position <= 1 {
                return 0;
            }
            input
                .char_indices()
                .nth((position - 1) as usize)
                .map_or(input.len(), |(at, _)| at)
        };
        let end = if count > 0 && start > i64::MAX - count {
            i64::MAX
        } else {
            start + count
        };
        let (from, to) = (byte_of(start), byte_of(end));
        Ok(Value::varchar(format!(
            "{}{replacement}{}",
            &input[..from],
            &input[to..]
        )))
    })
}

fn md5(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_fixed_str(args.column(0), result, args.len(), |input| {
        hex_digest::<16, 32>(md5_digest(input))
    });
    Ok(())
}

fn encode(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_str(args.column(0), result, args.len(), |input, out| {
        out.extend_from_slice(input)
    });
    Ok(())
}

const DECODE_ERROR: &str = "Failure in decode: could not convert blob to UTF8 string, the blob contained invalid UTF8 \
     characters. \nUse try(decode(BLOB)) to return NULL and continue instead of returning an error. Specify \
     decode(BLOB, 'replace') to replace invalid characters with '?'. Specify decode(BLOB, 'ignore') to remove invalid \
     characters when encountered.";

fn decode(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_str_fallible(args.column(0), result, args.len(), |input, out| {
        std::str::from_utf8(input).map_err(|_| Error::new(ErrorKind::Conversion, DECODE_ERROR))?;
        out.extend_from_slice(input);
        Ok(())
    })
}

/// `BinaryDecodeFunction`: invalid UTF-8 an error, replaced by `?` or left out, as the second argument says.
fn decode_with(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let bytes = bytes_of(&row[0]);
        if let Ok(text) = std::str::from_utf8(bytes) {
            return Ok(Value::varchar(text));
        }
        let option = row[1].try_to_string()?;
        match option.to_lowercase().as_str() {
            "strict" => Err(Error::new(ErrorKind::Conversion, DECODE_ERROR)),
            "replace" => Ok(Value::varchar(crate::execution::csv::make_valid(bytes, '?'))),
            "ignore" => Ok(Value::varchar(crate::execution::csv::remove_invalid(bytes))),
            _ => Err(Error::new(
                ErrorKind::Conversion,
                format!("decode error behavior specifier \"{option}\" not recognized"),
            )),
        }
    })
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The two digits of each 12 bits: half as many lookups as one digit at a time.
static BASE64_PAIRS: [[u8; 2]; 1 << 12] = {
    let mut pairs = [[0; 2]; 1 << 12];
    let mut bits = 0;
    while bits < pairs.len() {
        pairs[bits] = [BASE64[bits >> 6], BASE64[bits & 63]];
        bits += 1;
    }
    pairs
};

/// The digits of three bytes.
#[inline(always)]
fn base64_group([a, b, c]: [u8; 3]) -> [u8; 4] {
    let bits = u32::from_be_bytes([0, a, b, c]) as usize;
    let ([w, x], [y, z]) = (BASE64_PAIRS[bits >> 12], BASE64_PAIRS[bits & 0xfff]);
    [w, x, y, z]
}

/// Writes the Base64 text of `input` to `out`, which has its length.
fn write_base64(input: &[u8], out: &mut [u8]) {
    let (doubles, rest) = input.as_chunks::<6>();
    let (texts, out) = out.split_at_mut(8 * doubles.len());
    for (text, &[a, b, c, d, e, f]) in texts.as_chunks_mut::<8>().0.iter_mut().zip(doubles) {
        let bits = u64::from_be_bytes([0, 0, a, b, c, d, e, f]);
        let pair = |shift: usize| BASE64_PAIRS[(bits >> shift & 0xfff) as usize];
        let ([s, t], [u, v], [w, x], [y, z]) = (pair(36), pair(24), pair(12), pair(0));
        *text = [s, t, u, v, w, x, y, z];
    }
    let (groups, rest) = rest.as_chunks::<3>();
    let (texts, _) = out.as_chunks_mut::<4>();
    for (text, &group) in texts.iter_mut().zip(groups) {
        *text = base64_group(group);
    }
    let last = match *rest {
        [a] => {
            let [w, x, ..] = base64_group([a, 0, 0]);
            [w, x, b'=', b'=']
        }
        [a, b] => {
            let [w, x, y, _] = base64_group([a, b, 0]);
            [w, x, y, b'=']
        }
        _ => return,
    };
    texts[groups.len()] = last;
}

/// The Base64 text of the `count` low bytes of `bytes`, at most 9, whose others are zero.
fn short_base64(bytes: u128, count: usize) -> u128 {
    let mut text = 0;
    for group in 0..count.div_ceil(3) {
        let [a, b, c, ..] = (bytes >> (24 * group)).to_le_bytes();
        text |= u128::from(u32::from_le_bytes(base64_group([a, b, c]))) << (32 * group);
    }
    let padding = count.next_multiple_of(3) - count;
    if padding > 0 {
        let end = 8 * (count.div_ceil(3) * 4 - padding);
        let signs = u128::from(u16::from_le_bytes(*b"==")) & ((1 << (8 * padding)) - 1);
        text = text & ((1 << end) - 1) | signs << end;
    }
    text
}

fn to_base64(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let length = |bytes: usize| bytes.div_ceil(3) * 4;
    executor::unary_str_to_sized_str(args.column(0), result, args.len(), length, short_base64, write_base64);
    Ok(())
}

fn from_base64(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_str_fallible(args.column(0), result, args.len(), append_base64_decoded)
}

/// `Blob::FromBase64`.
pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    append_base64_decoded(input.as_bytes(), &mut out)?;
    Ok(out)
}

/// What each byte stands for in Base64, `NO_DIGIT` for those that aren't digits.
const BASE64_VALUES: [u8; 256] = {
    let mut values = [NO_DIGIT; 256];
    let mut i = 0;
    while i < BASE64.len() {
        values[BASE64[i] as usize] = i as u8;
        i += 1;
    }
    values
};
const NO_DIGIT: u8 = 0xff;

/// Appends the bytes that the Base64 text `input` stands for to `out`.
fn append_base64_decoded(input: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let refused = |reason: String| {
        let input = String::from_utf8_lossy(input);
        Error::new(
            ErrorKind::Conversion,
            format!("Could not decode string \"{input}\" as base64: {reason}"),
        )
    };
    let (groups, rest) = input.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(refused("length must be a multiple of 4".into()));
    }
    for (index, group) in groups.iter().enumerate() {
        let base = index * 4;
        let last = index + 1 == groups.len();
        let mut values = group.map(|c| BASE64_VALUES[c as usize]);
        let mut padding = 0;
        if last && group[3] == b'=' {
            padding = if group[2] == b'=' { 2 } else { 1 };
            values[4 - padding..].fill(0);
        } else if last && group[2] == b'=' {
            return Err(refused(format!("data after the padding at position {}", base + 3)));
        }
        if let Some(at) = values.iter().position(|&value| value == NO_DIGIT) {
            return Err(refused(format!(
                "invalid byte value '{}' at position {}",
                group[at],
                base + at
            )));
        }
        let bits = values.iter().fold(0u32, |bits, &value| bits << 6 | u32::from(value));
        out.extend_from_slice(&bits.to_be_bytes()[1..4 - padding]);
    }
    Ok(())
}

fn set_of(name: &str, overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)>) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    for (arguments, return_type, callback) in overloads {
        set.add(ScalarFunction::new(name, arguments, return_type, callback));
    }
    set
}

pub fn string_functions() -> Vec<ScalarFunctionSet> {
    let v = LogicalType::VARCHAR;
    let i = LogicalType::BIGINT;
    let b = LogicalType::BOOLEAN;
    let blob = LogicalType::BLOB;
    let list = LogicalType::list(LogicalType::VARCHAR);
    let mut sets = Vec::new();
    for name in ["substring", "substr", "substring_grapheme"] {
        let callback: ScalarCallback = if name == "substring_grapheme" {
            substring_grapheme
        } else {
            substring
        };
        sets.push(set_of(
            name,
            vec![
                (vec![v.clone(), i.clone()], v.clone(), callback),
                (vec![v.clone(), i.clone(), i.clone()], v.clone(), callback),
            ],
        ));
    }
    for name in ["trim", "ltrim", "rtrim"] {
        let callback: ScalarCallback = match name {
            "trim" => trim,
            "ltrim" => ltrim,
            _ => rtrim,
        };
        sets.push(set_of(
            name,
            vec![
                (vec![v.clone()], v.clone(), callback),
                (vec![v.clone(), v.clone()], v.clone(), callback),
            ],
        ));
    }
    for name in ["string_split", "str_split", "string_to_array", "split"] {
        sets.push(set_of(
            name,
            vec![(vec![v.clone(), v.clone()], list.clone(), string_split as ScalarCallback)],
        ));
    }
    let simple: Vec<(&str, Vec<LogicalType>, LogicalType, ScalarCallback)> = vec![
        ("replace", vec![v.clone(), v.clone(), v.clone()], v.clone(), replace),
        ("reverse", vec![v.clone()], v.clone(), reverse),
        ("left", vec![v.clone(), i.clone()], v.clone(), left),
        ("left_grapheme", vec![v.clone(), i.clone()], v.clone(), left_grapheme),
        ("right", vec![v.clone(), i.clone()], v.clone(), right),
        ("right_grapheme", vec![v.clone(), i.clone()], v.clone(), right_grapheme),
        ("starts_with", vec![v.clone(), v.clone()], b.clone(), starts_with),
        ("prefix", vec![v.clone(), v.clone()], b.clone(), starts_with),
        ("^@", vec![v.clone(), v.clone()], b.clone(), starts_with),
        ("suffix", vec![v.clone(), v.clone()], b.clone(), ends_with),
        ("ends_with", vec![v.clone(), v.clone()], b.clone(), ends_with),
        ("instr", vec![v.clone(), v.clone()], i.clone(), instr),
        ("strpos", vec![v.clone(), v.clone()], i.clone(), instr),
        ("position", vec![v.clone(), v.clone()], i.clone(), instr),
        ("ascii", vec![v.clone()], LogicalType::INTEGER, ascii),
        (
            "parse_formatted_bytes",
            vec![v.clone()],
            LogicalType::UBIGINT,
            parse_formatted_bytes,
        ),
        ("unicode", vec![v.clone()], LogicalType::INTEGER, unicode),
        ("ord", vec![v.clone()], LogicalType::INTEGER, unicode),
        (
            "split_part",
            vec![v.clone(), v.clone(), i.clone()],
            v.clone(),
            split_part,
        ),
        ("translate", vec![v.clone(), v.clone(), v.clone()], v.clone(), translate),
        ("levenshtein", vec![v.clone(), v.clone()], i.clone(), levenshtein),
        ("editdist3", vec![v.clone(), v.clone()], i.clone(), levenshtein),
        ("hamming", vec![v.clone(), v.clone()], i.clone(), hamming),
        ("mismatches", vec![v.clone(), v.clone()], i.clone(), hamming),
        (
            "like_escape",
            vec![v.clone(), v.clone(), v.clone()],
            b.clone(),
            like_escape,
        ),
        (
            "ilike_escape",
            vec![v.clone(), v.clone(), v.clone()],
            b.clone(),
            ilike_escape,
        ),
        (
            "not_like_escape",
            vec![v.clone(), v.clone(), v.clone()],
            b.clone(),
            not_like_escape,
        ),
        (
            "not_ilike_escape",
            vec![v.clone(), v.clone(), v.clone()],
            b.clone(),
            not_ilike_escape,
        ),
        ("md5", vec![v.clone()], v.clone(), md5),
        ("md5", vec![blob.clone()], v.clone(), md5),
        ("md5_number", vec![v.clone()], LogicalType::UHUGEINT, md5_number),
        ("md5_number", vec![blob.clone()], LogicalType::UHUGEINT, md5_number),
        (
            "overlay",
            vec![v.clone(), v.clone(), LogicalType::BIGINT],
            v.clone(),
            overlay,
        ),
        (
            "overlay",
            vec![v.clone(), v.clone(), LogicalType::BIGINT, LogicalType::BIGINT],
            v.clone(),
            overlay,
        ),
        ("~~~", vec![v.clone(), v.clone()], b.clone(), glob),
        ("encode", vec![v.clone()], blob.clone(), encode),
        ("to_base64", vec![blob.clone()], v.clone(), to_base64),
        ("base64", vec![blob.clone()], v.clone(), to_base64),
        ("from_base64", vec![v.clone()], blob.clone(), from_base64),
        ("unhex", vec![v.clone()], blob.clone(), unhex),
        ("from_hex", vec![v.clone()], blob.clone(), unhex),
    ];
    for (name, arguments, return_type, callback) in simple {
        sets.push(set_of(name, vec![(arguments, return_type, callback)]));
    }
    sets.push(set_of(
        "decode",
        vec![
            (vec![blob.clone()], v.clone(), decode as ScalarCallback),
            (vec![blob.clone(), v.clone()], v.clone(), decode_with),
        ],
    ));
    for name in ["hex", "to_hex"] {
        sets.push(set_of(
            name,
            vec![
                (vec![v.clone()], v.clone(), hex as ScalarCallback),
                (vec![blob.clone()], v.clone(), hex),
                (vec![LogicalType::BIGINT], v.clone(), hex_integer),
                (vec![LogicalType::UBIGINT], v.clone(), hex_integer),
                (vec![LogicalType::HUGEINT], v.clone(), hex_integer),
                (vec![LogicalType::UHUGEINT], v.clone(), hex_uhugeint),
                (vec![LogicalType::new(LogicalTypeId::Bignum)], v.clone(), hex_bignum),
            ],
        ));
    }
    for name in ["bin", "to_binary"] {
        sets.push(set_of(
            name,
            vec![
                (vec![v.clone()], v.clone(), bin as ScalarCallback),
                (vec![blob.clone()], v.clone(), bin),
                (vec![LogicalType::BIGINT], v.clone(), bin_integer),
                (vec![LogicalType::UBIGINT], v.clone(), bin_integer),
                (vec![LogicalType::HUGEINT], v.clone(), bin_integer),
                (vec![LogicalType::UHUGEINT], v.clone(), bin_uhugeint),
                (vec![LogicalType::new(LogicalTypeId::Bignum)], v.clone(), bin_bignum),
            ],
        ));
    }
    sets
}
