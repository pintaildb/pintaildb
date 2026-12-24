// Ported from cpp-baseline/extension/core_functions/scalar and cpp-baseline/src/function/scalar @ rust-port-baseline
//
//! The scalar functions that came late: their arguments decide their types, so they bind by name,
//! and each works a row at a time through `Value`s.

use super::nested::{bound_function, row_wise};
use crate::planner::expression::BoundExpr;
use pintaildb_common::types::{Date, Interval, LogicalType, LogicalTypeId, Timestamp};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result, executor};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use unicode_segmentation::UnicodeSegmentation;

fn binder_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message.into())
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message.into())
}

fn text(value: &Value) -> Result<String> {
    value.try_to_string()
}

fn number(value: &Value) -> Option<f64> {
    match value.data() {
        ValueData::Double(x) => Some(*x),
        ValueData::Float(x) => Some(f64::from(*x)),
        // a DECIMAL is its unscaled integer and its scale
        _ => {
            let unscaled = value.as_i128()? as f64;
            let scale = value.logical_type().decimal_properties().map_or(0, |(_, scale)| scale);
            Some(unscaled / 10f64.powi(i32::from(scale)))
        }
    }
}

pub(crate) const STRING_FUNCTIONS: [&str; 22] = [
    "hive_partition_component",
    "parse_filename",
    "parse_path",
    "parse_dirname",
    "parse_dirpath",
    "strip_accents",
    "nfc_normalize",
    "length_grapheme",
    "sha1",
    "sha256",
    "damerau_levenshtein",
    "jaccard",
    "jaro_similarity",
    "jaro_winkler_similarity",
    "to_base",
    "bar",
    "format_bytes",
    "formatreadablesize",
    "formatreadabledecimalsize",
    "url_encode",
    "url_decode",
    "path_join",
];

pub(crate) const OTHER_FUNCTIONS: [&str; 56] = [
    "decimal_division",
    "create_sort_key",
    "finalize",
    "combine",
    "gamma",
    "lgamma",
    "nextafter",
    "fmod",
    "factorial",
    "binom",
    "even",
    "time_bucket",
    "normalized_interval",
    "uuid_extract_version",
    "uuid_extract_timestamp",
    "list_intersect",
    "array_intersect",
    "list_cosine_similarity",
    "array_cosine_similarity",
    "list_cosine_distance",
    "array_cosine_distance",
    "list_distance",
    "array_distance",
    "list_inner_product",
    "array_inner_product",
    "list_dot_product",
    "array_dot_product",
    "list_negative_inner_product",
    "array_negative_inner_product",
    "list_negative_dot_product",
    "array_negative_dot_product",
    "array_cross_product",
    "<->",
    "<=>",
    "struct_insert",
    "remap_struct",
    "equi_width_bins",
    "is_histogram_other_bin",
    "struct_update",
    "timetz_byte_comparable",
    "struct_contains",
    "struct_has",
    "struct_position",
    "struct_indexof",
    "struct_keys",
    "struct_values",
    "struct_concat",
    "map_extract",
    "element_at",
    "map_extract_value",
    "map_contains",
    "map_concat",
    "cast_to_type",
    "replace_type",
    "can_cast_implicitly",
    "from_binary",
];

/// Whether [`bind_function`] binds the function `name`.
pub fn is_extra_function(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    STRING_FUNCTIONS.contains(&lower.as_str()) || OTHER_FUNCTIONS.contains(&lower.as_str()) || lower == "unbin"
}

/// `parse_path` and its kin: the separator of an argument, as a set of characters.
fn separators(row: &[Value], at: usize) -> Result<&'static [char]> {
    match row.get(at) {
        None => Ok(&['/', '\\']),
        // `GetSeparator`: anything else, NULL too, is both slashes
        Some(value) if value.is_null() => Ok(&['/', '\\']),
        Some(value) => match value.try_to_string()?.as_str() {
            "system" | "forward_slash" => Ok(&['/']),
            "backslash" => Ok(&['\\']),
            _ => Ok(&['/', '\\']),
        },
    }
}

fn parse_filename(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        let path = text(&row[0])?;
        // `GetPathOptionArguments`: (path, trim_extension, separator), or one of the two
        let as_bool = |value: &Value| -> Result<bool> {
            Ok(!value.is_null()
                && crate::execution::parquet::cast_value(value, &LogicalType::BOOLEAN)? == Value::boolean(true))
        };
        let (trim, separator) = match row.len() {
            3 => (as_bool(&row[1])?, 2),
            2 if row[1].logical_type().id() == LogicalTypeId::Boolean => (as_bool(&row[1])?, 2),
            _ => (false, 1),
        };
        let split = separators(row, separator)?;
        let name = path.rsplit(split).next().unwrap_or_default();
        let name = if trim {
            name.rsplit_once('.').map_or(name, |(stem, _)| stem)
        } else {
            name
        };
        Ok(Value::varchar(name))
    })
}

fn parse_path(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let list = LogicalType::list(LogicalType::VARCHAR);
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(list.clone()));
        }
        let path = text(&row[0])?;
        let split = separators(row, 1)?;
        let mut parts = Vec::new();
        if path.starts_with(split) {
            parts.push(Value::varchar(&path[..1]));
        }
        parts.extend(path.split(split).filter(|p| !p.is_empty()).map(Value::varchar));
        Value::list(LogicalType::VARCHAR, parts)
    })
}

/// `TrimPathFunction<true>`: up to the first separator (a leading one is kept), or nothing.
fn parse_dirname(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        let path = text(&row[0])?;
        let split = separators(row, 1)?;
        let end = match path.find(split) {
            Some(0) => 1,
            Some(at) => at,
            None => 0,
        };
        Ok(Value::varchar(&path[..end]))
    })
}

/// `ParseDirpathFunction`: up to the last separator, or the separator that is the whole path.
fn parse_dirpath(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        let path = text(&row[0])?;
        let split = separators(row, 1)?;
        let end = match path.rfind(split) {
            Some(0) if path.len() == 1 => 1,
            Some(at) => at,
            None => 0,
        };
        Ok(Value::varchar(&path[..end]))
    })
}

/// `PathJoinFunction`: each path joined onto the ones before it (`Path::Join`).
/// `HivePartitionComponentFunction`: `name=value`, escaped as the hive layout of COPY is.
fn hive_partition_component(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        let name = if row[0].is_null() {
            "NULL".to_string()
        } else {
            row[0].try_to_string()?
        };
        let value = if row[1].is_null() {
            "__HIVE_DEFAULT_PARTITION__".to_string()
        } else {
            crate::execution::parquet::hive_escape_value(&row[1].try_to_string()?)
        };
        Ok(Value::varchar(format!(
            "{}={value}",
            crate::execution::parquet::hive_escape(&name)
        )))
    })
}

fn path_join(args: &DataChunk, result: &mut Vector) -> Result<()> {
    use pintaildb_common::path::Path;
    row_wise(args, result, |row| {
        let mut parts = Vec::new();
        for value in row {
            if value.is_null() {
                return Ok(Value::null(LogicalType::VARCHAR));
            }
            match value.data() {
                ValueData::List(items) => {
                    for item in items {
                        parts.push(text(item)?);
                    }
                }
                _ => parts.push(text(value)?),
            }
        }
        let Some((first, rest)) = parts.split_first() else {
            return Ok(Value::null(LogicalType::VARCHAR));
        };
        let mut path = Path::from_string(first)?;
        for part in rest {
            path = path.join_str(part)?;
        }
        Ok(Value::varchar(path.to_path_string()))
    })
}

fn over_text(args: &DataChunk, result: &mut Vector, f: fn(&str) -> Result<Value>) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        f(&text(&row[0])?)
    })
}

fn strip_accents(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_text(args, result, |input| {
        Ok(Value::varchar(
            // `utf8proc_remove_accents`: decompose, strip the marks, compose again
            input.nfd().filter(|c| !is_combining_mark(*c)).nfc().collect::<String>(),
        ))
    })
}

fn nfc_normalize(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_text(args, result, |input| {
        Ok(Value::varchar(input.nfc().collect::<String>()))
    })
}

fn length_grapheme(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_text(args, result, |input| {
        Ok(Value::bigint(input.graphemes(true).count() as i64))
    })
}

fn bytes_of(value: &Value) -> Result<Vec<u8>> {
    match value.data() {
        ValueData::Bytes(bytes) => Ok(bytes.clone()),
        _ => Ok(text(value)?.into_bytes()),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha1_function(args: &DataChunk, result: &mut Vector) -> Result<()> {
    use sha1::Digest;
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        Ok(Value::varchar(hex(&sha1::Sha1::digest(bytes_of(&row[0])?))))
    })
}

fn sha256_function(args: &DataChunk, result: &mut Vector) -> Result<()> {
    use sha2::Digest;
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        Ok(Value::varchar(hex(&sha2::Sha256::digest(bytes_of(&row[0])?))))
    })
}

/// `damerau_levenshtein`: true transpositions, over bytes as in C++.
/// The Damerau-Levenshtein distance of the characters of two strings.
/// `DamerauLevenshteinDistance`, with an interrupt check (and with it the query's `max_execution_time`) before
/// each row of the table, as C++ checks.
fn damerau<T: Copy + Eq + std::hash::Hash>(a: &[T], b: &[T]) -> Result<i64> {
    let (n, m) = (a.len(), b.len());
    let big = n + m;
    let mut table = vec![vec![0usize; m + 2]; n + 2];
    table[0][0] = big;
    for i in 0..=n {
        table[i + 1][0] = big;
        table[i + 1][1] = i;
    }
    for j in 0..=m {
        table[0][j + 1] = big;
        table[1][j + 1] = j;
    }
    // the last row each character was seen in
    let mut last: std::collections::HashMap<T, usize> = std::collections::HashMap::new();
    for i in 1..=n {
        pintaildb_common::interrupt::check()?;
        let mut last_match = 0;
        for j in 1..=m {
            let (k, l) = (last.get(&b[j - 1]).copied().unwrap_or(0), last_match);
            let cost = usize::from(a[i - 1] != b[j - 1]);
            if cost == 0 {
                last_match = j;
            }
            table[i + 1][j + 1] = (table[i][j] + cost)
                .min(table[i + 1][j] + 1)
                .min(table[i][j + 1] + 1)
                .min(table[k][l] + (i - k - 1) + 1 + (j - l - 1));
        }
        last.insert(a[i - 1], i);
    }
    Ok(table[n + 1][m + 1] as i64)
}

/// `DamerauLevenshteinFunction`
fn damerau_levenshtein(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary_str_fallible::<i64>(args.column(0), args.column(1), result, args.len(), |a, b| {
        super::strings::by_letters(a, b, damerau, damerau)
    })
}

fn jaccard(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row[0].is_null() || row[1].is_null() {
            return Ok(Value::null(LogicalType::DOUBLE));
        }
        let (a, b) = (text(&row[0])?, text(&row[1])?);
        if a.is_empty() || b.is_empty() {
            return Err(invalid("Jaccard Function: An argument too short!"));
        }
        let set = |s: &str| s.chars().collect::<std::collections::BTreeSet<char>>();
        let (a, b) = (set(&a), set(&b));
        let common = a.intersection(&b).count() as f64;
        let all = a.union(&b).count() as f64;
        Ok(Value::double(if all == 0.0 { 0.0 } else { common / all }))
    })
}

/// The Jaro similarity of the characters of two strings.
fn jaro(a: &[char], b: &[char]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    let mut taken = vec![false; b.len()];
    let mut matched_a = Vec::new();
    for (i, &c) in a.iter().enumerate() {
        let low = i.saturating_sub(window);
        let high = (i + window + 1).min(b.len());
        for j in low..high {
            if !taken[j] && b[j] == c {
                taken[j] = true;
                matched_a.push(c);
                break;
            }
        }
    }
    let matches = matched_a.len() as f64;
    if matches == 0.0 {
        return 0.0;
    }
    let matched_b = b.iter().zip(&taken).filter(|(_, t)| **t).map(|(c, _)| *c);
    let transpositions = matched_a.iter().zip(matched_b).filter(|(x, y)| **x != *y).count() as f64 / 2.0;
    (matches / a.len() as f64 + matches / b.len() as f64 + (matches - transpositions) / matches) / 3.0
}

fn jaro_winkler(a: &[char], b: &[char]) -> f64 {
    let similarity = jaro(a, b);
    if similarity <= 0.7 {
        return similarity;
    }
    let prefix = a.iter().zip(b).take(4).take_while(|(x, y)| x == y).count() as f64;
    similarity + prefix * 0.1 * (1.0 - similarity)
}

fn similarity(args: &DataChunk, result: &mut Vector, f: fn(&[char], &[char]) -> f64) -> Result<()> {
    row_wise(args, result, |row| {
        if row[0].is_null() || row[1].is_null() {
            return Ok(Value::null(LogicalType::DOUBLE));
        }
        let chars = |value: &Value| text(value).map(|s| s.chars().collect::<Vec<char>>());
        let score = f(&chars(&row[0])?, &chars(&row[1])?);
        let cutoff = row.get(2).and_then(number).unwrap_or(0.0);
        Ok(Value::double(if score >= cutoff { score } else { 0.0 }))
    })
}

fn jaro_similarity(args: &DataChunk, result: &mut Vector) -> Result<()> {
    similarity(args, result, jaro)
}

fn jaro_winkler_similarity(args: &DataChunk, result: &mut Vector) -> Result<()> {
    similarity(args, result, jaro_winkler)
}

fn to_base(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row.iter().any(Value::is_null) {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        let mut value = row[0].as_i128().unwrap_or(0);
        let radix = row[1].as_i128().unwrap_or(0);
        let min_length = row.get(2).and_then(Value::as_i128).unwrap_or(0);
        if value < 0 {
            return Err(invalid("'to_base' number must be greater than or equal to 0"));
        }
        if !(2..=36).contains(&radix) {
            return Err(invalid("'to_base' radix must be between 2 and 36"));
        }
        if !(0..=64).contains(&min_length) {
            return Err(invalid("'to_base' min_length must be between 0 and 64"));
        }
        let mut digits = Vec::new();
        while value > 0 {
            digits.push(
                char::from_digit((value % radix) as u32, radix as u32)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
            value /= radix;
        }
        while (digits.len() as i128) < min_length.max(1) {
            digits.push('0');
        }
        Ok(Value::varchar(digits.iter().rev().collect::<String>()))
    })
}

/// `BarScalarFunction`: whole blocks, then the eighth of a block that is left over, padded to the
/// width with spaces.
fn bar(args: &DataChunk, result: &mut Vector) -> Result<()> {
    // `UnicodeBar::PartialBlocks`
    const PARTIAL_BLOCKS: [&str; 8] = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let out_of_range = |message: &str| Error::new(ErrorKind::OutOfRange, message);
    row_wise(args, result, |row| {
        let values: Option<Vec<f64>> = row.iter().map(number).collect();
        let Some(values) = values else {
            return Ok(Value::null(LogicalType::VARCHAR));
        };
        let (x, min, max) = (values[0], values[1], values[2]);
        let max_width = values.get(3).copied().unwrap_or(80.0);
        if !max_width.is_finite() {
            return Err(out_of_range("Max bar width must not be NaN or infinity"));
        }
        if max_width < 1.0 {
            return Err(out_of_range("Max bar width must be >= 1"));
        }
        if max_width > 1000.0 {
            return Err(out_of_range("Max bar width must be <= 1000"));
        }
        let width = if x.is_nan() || min.is_nan() || max.is_nan() || x <= min {
            0.0
        } else if x >= max {
            max_width
        } else {
            max_width * (x - min) / (max - min)
        };
        if !width.is_finite() {
            return Err(out_of_range("Bar width must not be NaN or infinity"));
        }
        let eighths = (width * PARTIAL_BLOCKS.len() as f64) as u32 as usize;
        let full = eighths / PARTIAL_BLOCKS.len();
        let remaining = eighths % PARTIAL_BLOCKS.len();
        let mut out = "█".repeat(full);
        let mut used = full;
        if remaining > 0 {
            used += 1;
            out += PARTIAL_BLOCKS[remaining];
        }
        let integer_width = max_width as usize;
        if used < integer_width {
            out += &" ".repeat(integer_width - used);
        }
        Ok(Value::varchar(out))
    })
}

/// `StringUtil::BytesToHumanReadableString`: the largest unit with a whole amount, and the tenths
/// truncated.
pub fn bytes_to_human(bytes: u64, multiplier: u64) -> String {
    let units = if multiplier == 1000 {
        ["bytes", "kB", "MB", "GB", "TB", "PB"]
    } else {
        ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB"]
    };
    let mut parts = [0u64; 6];
    parts[0] = bytes;
    for i in 1..6 {
        parts[i] = parts[i - 1] / multiplier;
        parts[i - 1] %= multiplier;
    }
    for i in (1..6).rev() {
        if parts[i] != 0 {
            let fractional = parts[i - 1] * 10 / multiplier;
            return format!("{}.{fractional} {}", parts[i], units[i]);
        }
    }
    format!("{}{}", parts[0], if bytes == 1 { " byte" } else { " bytes" })
}

/// `FormatBytesFunction`: a BIGINT, its sign in front.
fn format_bytes_with(args: &DataChunk, result: &mut Vector, multiplier: u64) -> Result<()> {
    row_wise(args, result, |row| {
        let Some(bytes) = row[0].as_i128() else {
            return Ok(Value::null(LogicalType::VARCHAR));
        };
        let sign = if bytes < 0 { "-" } else { "" };
        Ok(Value::varchar(format!(
            "{sign}{}",
            bytes_to_human(bytes.unsigned_abs() as u64, multiplier)
        )))
    })
}

fn format_bytes(args: &DataChunk, result: &mut Vector) -> Result<()> {
    format_bytes_with(args, result, 1024)
}

fn format_decimal_bytes(args: &DataChunk, result: &mut Vector) -> Result<()> {
    format_bytes_with(args, result, 1000)
}

fn url_encode(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_text(args, result, |input| {
        let mut out = String::new();
        for byte in input.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(char::from(byte)),
                _ => out += &format!("%{byte:02X}"),
            }
        }
        Ok(Value::varchar(out))
    })
}

fn url_decode(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_text(args, result, |input| {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            let high = bytes.get(at + 1).and_then(|c| char::from(*c).to_digit(16));
            let low = bytes.get(at + 2).and_then(|c| char::from(*c).to_digit(16));
            match (bytes[at], high, low) {
                (b'%', Some(high), Some(low)) => {
                    out.push((high * 16 + low) as u8);
                    at += 3;
                }
                (b'+', ..) => {
                    out.push(b' ');
                    at += 1;
                }
                (byte, ..) => {
                    out.push(byte);
                    at += 1;
                }
            }
        }
        String::from_utf8(out).map(Value::varchar).map_err(|_| {
            invalid(format!(
                "Failed to decode string \"{input}\" using URL decoding - decoded value is invalid UTF8"
            ))
        })
    })
}

fn unary_double(args: &DataChunk, result: &mut Vector, f: fn(f64) -> f64) -> Result<()> {
    row_wise(args, result, |row| {
        Ok(number(&row[0]).map_or(Value::null(LogicalType::DOUBLE), |x| Value::double(f(x))))
    })
}

/// `GammaOperator`: zero has no gamma.
fn gamma(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        let ValueData::Double(x) = *row[0].data() else {
            return Ok(Value::null(LogicalType::DOUBLE));
        };
        if x == 0.0 {
            return Err(Error::new(ErrorKind::OutOfRange, "cannot take gamma of zero"));
        }
        Ok(Value::double(libm::tgamma(x)))
    })
}

/// `LogGammaOperator`: zero has no log gamma.
fn lgamma(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        let ValueData::Double(x) = *row[0].data() else {
            return Ok(Value::null(LogicalType::DOUBLE));
        };
        if x == 0.0 {
            return Err(Error::new(ErrorKind::OutOfRange, "cannot take log gamma of zero"));
        }
        Ok(Value::double(libm::lgamma(x)))
    })
}

fn even(args: &DataChunk, result: &mut Vector) -> Result<()> {
    unary_double(args, result, |x| {
        let away = x.abs().ceil().copysign(x);
        let rounded = (away / 2.0).trunc() * 2.0;
        if rounded == away {
            away
        } else {
            rounded + 2f64.copysign(x)
        }
    })
}

fn nextafter(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row[0].is_null() || row[1].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        match (row[0].data(), row[1].data()) {
            (ValueData::Float(x), ValueData::Float(y)) => Ok(Value::float(libm::nextafterf(*x, *y))),
            _ => Ok(Value::double(libm::nextafter(
                number(&row[0]).unwrap_or(f64::NAN),
                number(&row[1]).unwrap_or(f64::NAN),
            ))),
        }
    })
}

fn fmod(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let float = result.logical_type().id() == LogicalTypeId::Float;
    row_wise(args, result, |row| {
        let (Some(x), Some(y)) = (number(&row[0]), number(&row[1])) else {
            return Ok(Value::null(if float {
                LogicalType::FLOAT
            } else {
                LogicalType::DOUBLE
            }));
        };
        if float {
            let (x, y) = (x as f32, y as f32);
            let remainder = x % y;
            let floored = if remainder == 0.0 {
                0.0
            } else if (remainder < 0.0) != (y < 0.0) {
                remainder + y
            } else {
                remainder
            };
            return Ok(Value::float(floored));
        }
        // `FlooredModuloOperator`: the remainder with the sign of the divisor, and a zero that is positive
        let remainder = x % y;
        let floored = if remainder == 0.0 {
            0.0
        } else if (remainder < 0.0) != (y < 0.0) {
            remainder + y
        } else {
            remainder
        };
        Ok(Value::double(floored))
    })
}

// Ported from `BinomOperator` of cpp-baseline/extension/core_functions/scalar/math/numeric.cpp @ rust-port-baseline
/// `binom(n, k)`: the binomial coefficient, with the common factors taken out before each multiplication.
fn binom(args: &DataChunk, result: &mut Vector) -> Result<()> {
    fn gcd(mut a: i128, mut b: i128) -> i128 {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a.abs()
    }
    row_wise(args, result, |row| {
        let (Some(n), Some(k)) = (row[0].as_i128(), row[1].as_i128()) else {
            return Ok(Value::null(LogicalType::HUGEINT));
        };
        if n < 0 || k < 0 {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                "binom with negative input is undefined",
            ));
        }
        if n < k {
            return Ok(Value::hugeint(0));
        }
        let k = k.min(n - k);
        let mut ret: i128 = 1;
        for i in 1..=k {
            let (mut numerator, mut denominator) = (n - k + i, i);
            let divisor = gcd(numerator, denominator);
            numerator /= divisor;
            denominator /= divisor;
            let divisor = gcd(ret, denominator);
            ret /= divisor;
            ret = ret
                .checked_mul(numerator)
                .ok_or_else(|| Error::new(ErrorKind::OutOfRange, "Value out of range"))?;
        }
        Ok(Value::hugeint(ret))
    })
}

fn factorial(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        let Some(n) = row[0].as_i128() else {
            return Ok(Value::null(LogicalType::HUGEINT));
        };
        if n < 0 {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                "factorial of a negative number is undefined",
            ));
        }
        let mut product: i128 = 1;
        for factor in 2..=n {
            product = product
                .checked_mul(factor)
                .ok_or_else(|| Error::new(ErrorKind::OutOfRange, "Value out of range"))?;
        }
        Ok(Value::hugeint(product))
    })
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// `range` and `generate_series` of dates and timestamps.
fn temporal_range(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let child = result
        .logical_type()
        .child_type()
        .cloned()
        .unwrap_or(LogicalType::TIMESTAMP);
    row_wise(args, result, |row| temporal_values(row, &child, false))
}

fn temporal_series(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let child = result
        .logical_type()
        .child_type()
        .cloned()
        .unwrap_or(LogicalType::TIMESTAMP);
    row_wise(args, result, |row| temporal_values(row, &child, true))
}

/// The most values a temporal `range` list holds before it fails as too large.
const TEMPORAL_LIST_LIMIT: usize = 100_000_000;

fn temporal_values(row: &[Value], child: &LogicalType, inclusive: bool) -> Result<Value> {
    if row.iter().any(Value::is_null) {
        return Ok(Value::null(LogicalType::list(child.clone())));
    }
    // `TimestampRangeInfo::ListLength`
    let finite = |value: &Value| match value.logical_type().id() {
        LogicalTypeId::Date => value.as_i128().is_none_or(|days| Date(days as i32).is_finite()),
        _ => value
            .as_i128()
            .is_none_or(|micros| Timestamp(micros as i64).is_finite()),
    };
    if !finite(&row[0]) || !finite(&row[1]) {
        return Err(invalid("Interval infinite bounds not supported"));
    }
    let (Some(start), Some(stop)) = (micros_of(&row[0]), micros_of(&row[1])) else {
        return Err(invalid("range needs a start and an end"));
    };
    let ValueData::Interval(step) = row[2].data() else {
        return Err(invalid("range needs an INTERVAL as its increment"));
    };
    let forward = step.months > 0 || step.days > 0 || step.micros > 0;
    let backward = step.months < 0 || step.days < 0 || step.micros < 0;
    if !forward && !backward {
        return Err(invalid("Interval step cannot be zero"));
    }
    if forward && backward {
        return Err(invalid("Interval with mix of negative/positive entries not supported"));
    }
    // with ICU loaded, a TIMESTAMPTZ steps by its calendar in the session's zone (`ICUTableRange`)
    let zone = (child.id() == LogicalTypeId::TimestampTz)
        .then(super::icu::current)
        .flatten();
    let mut clock = zone.as_deref().map(super::icu::functions::Clock::new);
    let mut step_from = |current: i64| match &mut clock {
        Some(clock) => clock.add(current, *step),
        None => super::dates::add_interval(current, *step),
    };
    // a series too long for a list fails before any of it is built: constant folding (an EXPLAIN too) would
    // otherwise fill memory with `Value`s up to the limit, only to drop them for the error
    if step.months == 0 {
        // a day is 24 hours without a zone; with one, at most 48 (a DST shift, a skipped or repeated date)
        let day = if zone.is_some() {
            2 * MICROS_PER_DAY
        } else {
            MICROS_PER_DAY
        };
        let longest_step = i128::from(step.days).abs() * i128::from(day) + i128::from(step.micros).abs();
        // a step away from the end gives no values
        let span = if forward {
            i128::from(stop) - i128::from(start)
        } else {
            i128::from(start) - i128::from(stop)
        };
        let fewest = span.max(0) / longest_step;
        if fewest > TEMPORAL_LIST_LIMIT as i128 {
            return Err(invalid("Lists larger than 2^32 elements are not supported"));
        }
    }
    let mut items = Vec::new();
    let mut current = start;
    while (forward && (current < stop || (inclusive && current == stop)))
        || (backward && (current > stop || (inclusive && current == stop)))
    {
        items.push(if child.id() == LogicalTypeId::TimestampTz {
            Value::timestamp_tz(Timestamp(current))
        } else {
            Value::timestamp(Timestamp(current))
        });
        if items.len() > TEMPORAL_LIST_LIMIT {
            return Err(invalid("Lists larger than 2^32 elements are not supported"));
        }
        // the next value outside of the timestamp range ends the series
        match step_from(current) {
            Ok(next) => current = next,
            Err(_) => break,
        }
    }
    Value::list(child.clone(), items)
}

/// Whether `ty` is a TIMESTAMP_S, TIMESTAMP_MS or TIMESTAMP_NS, which the functions of a TIMESTAMP take by a cast.
fn is_timestamp_of_other_unit(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::TimestampSec | LogicalTypeId::TimestampMs | LogicalTypeId::TimestampNs
    )
}

/// `range(start, stop, interval)`, or `None` if these are other arguments.
pub fn bind_temporal_range(
    name: &str,
    children: Vec<BoundExpr>,
) -> Result<std::result::Result<BoundExpr, Vec<BoundExpr>>> {
    let temporal = |ty: &LogicalType| {
        matches!(
            ty.id(),
            LogicalTypeId::Date | LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz
        ) || is_timestamp_of_other_unit(ty)
    };
    // a NULL bound takes the type of the other (`NULL` casts to any overload)
    let bounds = &children.get(..2).unwrap_or_default();
    let is_null = |ty: &LogicalType| ty.id() == LogicalTypeId::SqlNull;
    if children.len() != 3
        || !bounds.iter().any(|c| temporal(&c.return_type))
        || !bounds
            .iter()
            .all(|c| temporal(&c.return_type) || is_null(&c.return_type))
    {
        return Ok(Err(children));
    }
    let child = if bounds.iter().any(|c| c.return_type.id() == LogicalTypeId::TimestampTz) {
        LogicalType::new(LogicalTypeId::TimestampTz)
    } else {
        LogicalType::TIMESTAMP
    };
    let children = children
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            if i < 2 && (is_null(&c.return_type) || is_timestamp_of_other_unit(&c.return_type)) {
                c.cast_to(&child, false)
            } else {
                c
            }
        })
        .collect();
    let lower = name.to_ascii_lowercase();
    let callback: super::ScalarCallback = if lower == "generate_series" {
        temporal_series
    } else {
        temporal_range
    };
    Ok(Ok(bound_function(&lower, children, LogicalType::list(child), callback)))
}

/// A `time_bucket` input: a DATE as its days, anything else as microseconds since the epoch.
#[derive(Clone, Copy)]
enum Bucketed {
    Days(i32),
    Micros(i64),
}

impl Bucketed {
    /// `ToBucketTimestamp`
    fn micros(self) -> Result<i64> {
        match self {
            Bucketed::Days(days) => i64::from(days)
                .checked_mul(MICROS_PER_DAY)
                .filter(|m| Timestamp(*m).is_finite())
                .ok_or_else(|| Error::new(ErrorKind::Conversion, "Date and time not in timestamp range")),
            Bucketed::Micros(micros) => Ok(micros),
        }
    }

    /// `ToBucketDate`
    fn days(self) -> i32 {
        match self {
            Bucketed::Days(days) => days,
            Bucketed::Micros(micros) => micros.div_euclid(MICROS_PER_DAY) as i32,
        }
    }
}

fn bucket_overflow(op: &str, ty: &str, left: impl std::fmt::Display, right: impl std::fmt::Display) -> Error {
    let (name, sign) = if op == "+" {
        ("addition", "+")
    } else {
        ("subtraction", "-")
    };
    Error::new(
        ErrorKind::OutOfRange,
        format!("Overflow in {name} of {ty} ({left} {sign} {right})!"),
    )
}

/// `TimeBucket::EpochMonths`
fn epoch_months(days: i32) -> i32 {
    let (year, month, _) = Date(days).to_ymd();
    (year - 1970) * 12 + month - 1
}

/// `TimeBucket::WidthConvertibleToMicrosCommon`
fn bucket_micros(width: i64, ts: i64, origin: i64) -> Result<i64> {
    let origin = origin % width;
    let ts = ts
        .checked_sub(origin)
        .ok_or_else(|| bucket_overflow("-", "INT64", ts, origin))?;
    let mut result = (ts / width) * width;
    if ts < 0 && ts % width != 0 {
        result = result
            .checked_sub(width)
            .ok_or_else(|| bucket_overflow("-", "INT64", result, width))?;
    }
    let result = result
        .checked_add(origin)
        .ok_or_else(|| bucket_overflow("+", "INT64", result, origin))?;
    if !Timestamp(result).is_finite() {
        return Err(Error::new(
            ErrorKind::OutOfRange,
            "Overflow in TIME_BUCKET: the result is not a finite TIMESTAMP",
        ));
    }
    Ok(result)
}

/// `TimeBucket::WidthConvertibleToMonthsCommon`: the first day of the bucket.
fn bucket_months(width: i32, ts: i32, origin: i32) -> Result<i32> {
    let origin = origin % width;
    let ts = ts
        .checked_sub(origin)
        .ok_or_else(|| bucket_overflow("-", "INT32", ts, origin))?;
    let mut result = (ts / width) * width;
    if ts < 0 && ts % width != 0 {
        result = result
            .checked_sub(width)
            .ok_or_else(|| bucket_overflow("-", "INT32", result, width))?;
    }
    let result = result
        .checked_add(origin)
        .ok_or_else(|| bucket_overflow("+", "INT32", result, origin))?;
    let borrow = result < 0 && result % 12 != 0;
    let year = if borrow {
        1970 + result / 12 - 1
    } else {
        1970 + result / 12
    };
    let month = if borrow { result % 12 + 13 } else { result % 12 + 1 };
    Date::from_ymd(year, month, 1)
        .map(|d| d.0)
        .ok_or_else(|| Error::new(ErrorKind::Conversion, format!("Date out of range: {year}-{month}-1")))
}

/// `Interval::Invert`
fn inverted(interval: Interval) -> Result<Interval> {
    let failed = |part: &str| Error::new(ErrorKind::OutOfRange, format!("Interval {part} value out of range"));
    if interval.days == i32::MIN {
        return Err(failed("days"));
    }
    if interval.micros == i64::MIN {
        return Err(failed("micros"));
    }
    if interval.months == i32::MIN {
        return Err(failed("months"));
    }
    Ok(Interval {
        months: -interval.months,
        days: -interval.days,
        micros: -interval.micros,
    })
}

enum BucketArg {
    Origin(Bucketed),
    Offset(Interval),
}

/// `TimeBucket`: 2000-01-03 is the origin of day and time widths, 2000-01-01 of month widths.
fn time_bucket_value(width: Interval, ts: Bucketed, arg: Option<BucketArg>) -> Result<Bucketed> {
    const DEFAULT_ORIGIN_MICROS: i64 = 10959 * MICROS_PER_DAY;
    const DEFAULT_ORIGIN_MONTHS: i32 = 360;
    let unsupported = |message: &str| Error::new(ErrorKind::NotImplemented, message);
    // `ClassifyBucketWidthErrorThrow`
    if width.months == 0 {
        let micros = i64::from(width.days)
            .wrapping_mul(MICROS_PER_DAY)
            .wrapping_add(width.micros);
        if micros <= 0 {
            return Err(unsupported("Period must be greater than 0"));
        }
        return Ok(Bucketed::Micros(match arg {
            None => bucket_micros(micros, ts.micros()?, DEFAULT_ORIGIN_MICROS)?,
            Some(BucketArg::Origin(origin)) => bucket_micros(micros, ts.micros()?, origin.micros()?)?,
            Some(BucketArg::Offset(offset)) => {
                let shifted = super::dates::add_interval(ts.micros()?, inverted(offset)?)?;
                super::dates::add_interval(bucket_micros(micros, shifted, DEFAULT_ORIGIN_MICROS)?, offset)?
            }
        }));
    }
    if width.days != 0 || width.micros != 0 {
        return Err(unsupported("Month intervals cannot have day or time component"));
    }
    if width.months < 0 {
        return Err(unsupported("Period must be greater than 0"));
    }
    Ok(match arg {
        None => Bucketed::Days(bucket_months(
            width.months,
            epoch_months(ts.days()),
            DEFAULT_ORIGIN_MONTHS,
        )?),
        Some(BucketArg::Origin(origin)) => Bucketed::Days(bucket_months(
            width.months,
            epoch_months(ts.days()),
            epoch_months(origin.days()),
        )?),
        Some(BucketArg::Offset(offset)) => {
            let shifted = super::dates::add_interval(ts.micros()?, inverted(offset)?)?;
            let first = bucket_months(
                width.months,
                epoch_months(Bucketed::Micros(shifted).days()),
                DEFAULT_ORIGIN_MONTHS,
            )?;
            Bucketed::Micros(super::dates::add_interval(Bucketed::Days(first).micros()?, offset)?)
        }
    })
}

fn micros_of(value: &Value) -> Option<i64> {
    match value.logical_type().id() {
        LogicalTypeId::Date => value.as_i128().map(|days| days as i64 * MICROS_PER_DAY),
        _ => value.as_i128().map(|micros| micros as i64),
    }
}

fn bucketed_of(value: &Value) -> Bucketed {
    let raw = value.as_i128().unwrap_or(0);
    match value.logical_type().id() {
        LogicalTypeId::Date => Bucketed::Days(raw as i32),
        _ => Bucketed::Micros(raw as i64),
    }
}

/// The parameters of the overloads of `time_bucket` (`TimeBucketFun::GetFunctions`): a width and what to bucket, then
/// an offset, an origin or nothing. Those of a time zone's name and of TIMESTAMPTZ_NS need ICU (`ICUTimeBucket`); those
/// of TIMESTAMPTZ are there without it too, as the buckets are UTC's.
fn time_bucket_overloads(icu: bool) -> Vec<Vec<LogicalType>> {
    let zoned = LogicalType::new(LogicalTypeId::TimestampTz);
    let width = LogicalType::INTERVAL;
    let mut overloads = Vec::new();
    let mut add = |bucketed: LogicalType, thirds: &[&LogicalType]| {
        overloads.push(vec![width.clone(), bucketed.clone()]);
        for third in thirds {
            overloads.push(vec![width.clone(), bucketed.clone(), (*third).clone()]);
        }
    };
    for ty in [LogicalType::DATE, LogicalType::TIMESTAMP, LogicalType::TIME] {
        add(ty.clone(), &[&width, &ty]);
    }
    if icu {
        add(zoned.clone(), &[&width, &zoned, &LogicalType::VARCHAR]);
        add(
            LogicalType::new(LogicalTypeId::TimestampTzNs),
            &[&width, &zoned, &LogicalType::VARCHAR],
        );
    } else {
        add(zoned.clone(), &[&width, &zoned]);
    }
    overloads
}

fn time_bucket(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if args.columns()[1].logical_type().id() == LogicalTypeId::TimestampTz && super::icu::current().is_some() {
        return super::icu::functions::time_bucket(args, result);
    }
    // ICU's `GetTimeBucketFunction<timestamp_tz_ns_t>`: the bucket of the microseconds, as TIMESTAMPTZ
    if args.columns()[1].logical_type().id() == LogicalTypeId::TimestampTzNs {
        let mut columns = args.columns().to_vec();
        // `ICUTimeBucketOffsetFunction` with a width that is not constant reads the nanoseconds as they are, as
        // microseconds (it has no `TruncCast` there); the baseline's results are those
        let raw = columns.len() == 3
            && columns[2].logical_type().id() == LogicalTypeId::Interval
            && columns[0].vector_type() != pintaildb_common::vector::VectorType::Constant;
        if raw {
            let mut micros = Vector::new(LogicalType::new(LogicalTypeId::TimestampTz), args.len().max(1));
            executor::unary::<i64, i64>(&columns[1], &mut micros, args.len(), |v| v);
            columns[1] = micros;
        } else {
            columns[1] = super::icu::functions::truncated_micros(&columns[1], args.len());
        }
        return super::icu::functions::time_bucket(&DataChunk::from_columns(columns, args.len()), result);
    }
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row.iter().any(Value::is_null) {
            return Ok(Value::null(ty.clone()));
        }
        let ValueData::Interval(width) = row[0].data() else {
            return Err(invalid("time_bucket needs an INTERVAL as its width"));
        };
        // an infinite origin has no buckets, and else an infinite date or timestamp is its own
        let finite = |value: &Value| match value.logical_type().id() {
            LogicalTypeId::Date => value.as_i128().is_none_or(|days| Date(days as i32).is_finite()),
            LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz => value
                .as_i128()
                .is_none_or(|micros| Timestamp(micros as i64).is_finite()),
            _ => true,
        };
        if row.get(2).is_some_and(|origin| !finite(origin)) {
            return Ok(Value::null(ty.clone()));
        }
        if !finite(&row[1]) {
            let positive = row[1].as_i128().is_some_and(|v| v > 0);
            return Ok(match ty.id() {
                LogicalTypeId::Date => Value::date(if positive { Date::INFINITY } else { Date::NINFINITY }),
                id => {
                    let ts = if positive {
                        Timestamp::INFINITY
                    } else {
                        Timestamp::NINFINITY
                    };
                    if id == LogicalTypeId::TimestampTz {
                        Value::timestamp_tz(ts)
                    } else {
                        Value::timestamp(ts)
                    }
                }
            });
        }
        let arg = match row.get(2).map(Value::data) {
            Some(ValueData::Interval(offset)) => Some(BucketArg::Offset(*offset)),
            Some(_) => Some(BucketArg::Origin(bucketed_of(&row[2]))),
            None => None,
        };
        let bucket = time_bucket_value(*width, bucketed_of(&row[1]), arg)?;
        Ok(match ty.id() {
            // `FromBucketDate` and `FromBucketTimestamp`
            LogicalTypeId::Date => Value::date(Date(bucket.days())),
            // a TIME buckets as that time on 1970-01-01, and is the time of its bucket
            LogicalTypeId::Time => Value::time(pintaildb_common::types::Time(match bucket {
                Bucketed::Days(_) => 0,
                Bucketed::Micros(micros) => micros.rem_euclid(MICROS_PER_DAY),
            })),
            LogicalTypeId::TimestampTz => Value::timestamp_tz(Timestamp(bucket.micros()?)),
            _ => Value::timestamp(Timestamp(bucket.micros()?)),
        })
    })
}

/// `TimeTZSortKeyFun`: the sort key of a TIME WITH TIME ZONE.
fn timetz_byte_comparable(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary::<i64, u64>(args.column(0), result, args.len(), |bits| {
        pintaildb_common::types::TimeTz(bits as u64).sort_key()
    });
    Ok(())
}

/// `interval_t::Normalize`: carry left with non-negative remainders, then borrow right where the
/// months or days do not fit.
pub(crate) fn normalize_interval(value: Interval) -> Interval {
    let mut micros = value.micros;
    let mut carry_days = micros / MICROS_PER_DAY;
    micros -= carry_days * MICROS_PER_DAY;
    if micros < 0 {
        carry_days -= 1;
        micros += MICROS_PER_DAY;
    }
    let mut days = i64::from(value.days) + carry_days;
    let mut carry_months = days / 30;
    days -= carry_months * 30;
    if days < 0 {
        carry_months -= 1;
        days += 30;
    }
    let months = i64::from(value.months) + carry_months;
    // `interval_t::Borrow`
    let borrow = |msf: i64, lsf: &mut i64, scale: i64| -> i32 {
        let f = msf.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let remainder = msf - i64::from(f);
        if remainder != 0 {
            let max_units = i64::MAX / scale - 1;
            *lsf = if remainder > max_units {
                i64::MAX
            } else if remainder < -max_units {
                i64::MIN
            } else {
                *lsf + remainder * scale
            };
        }
        f
    };
    let months = borrow(months, &mut days, 30);
    let days = borrow(days, &mut micros, MICROS_PER_DAY);
    Interval { months, days, micros }
}

fn normalized_interval(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary::<Interval, Interval>(args.column(0), result, args.len(), |value| {
        // most are normalized already, such as the difference of two timestamps less than a month apart, which
        // saves the divisions
        let days = (0..Interval::DAYS_PER_MONTH).contains(&i64::from(value.days));
        if days && (0..MICROS_PER_DAY).contains(&value.micros) {
            return value;
        }
        normalize_interval(value)
    });
    Ok(())
}

fn uuid_bytes(value: &Value) -> Option<[u8; 16]> {
    value
        .as_i128()
        .map(|stored| ((stored as u128) ^ (1 << 127)).to_be_bytes())
}

fn uuid_extract_version(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        Ok(uuid_bytes(&row[0]).map_or(Value::null(LogicalType::UINTEGER), |bytes| {
            Value::uinteger(u32::from(bytes[6] >> 4))
        }))
    })
}

fn uuid_extract_timestamp(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        let Some(bytes) = uuid_bytes(&row[0]) else {
            return Ok(Value::null(LogicalType::new(LogicalTypeId::TimestampTz)));
        };
        let version = bytes[6] >> 4;
        if version != 7 {
            return Err(invalid(format!("Given UUID is with version {version}, not version 7.")));
        }
        let millis = bytes[..6].iter().fold(0i64, |sum, b| sum << 8 | i64::from(*b));
        Ok(Value::timestamp_tz(Timestamp(millis * 1000)))
    })
}

fn list_values(value: &Value) -> Option<&[Value]> {
    match value.data() {
        ValueData::List(items) => Some(items),
        _ => None,
    }
}

fn list_intersect(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let child = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
    row_wise(args, result, |row| {
        // NULL on the left is NULL, and on the right has nothing in common with it
        let Some(left) = list_values(&row[0]) else {
            return Ok(Value::null(ty.clone()));
        };
        let right = list_values(&row[1]).unwrap_or(&[]);
        let mut kept: Vec<Value> = Vec::new();
        for item in left {
            if !item.is_null() && right.contains(item) && !kept.contains(item) {
                kept.push(item.clone());
            }
        }
        Value::new(ty.clone(), ValueData::List(kept)).or_else(|_| Value::list(child.clone(), Vec::new()))
    })
}

fn doubles(value: &Value, name: &str, side: &str) -> Result<Option<Vec<f64>>> {
    let Some(items) = list_values(value) else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(x) = number(item) else {
            return Err(invalid(format!("{name}: {side} argument can not contain NULL values")));
        };
        out.push(x);
    }
    Ok(Some(out))
}

fn pair_of_lists(row: &[Value], name: &str) -> Result<Option<(Vec<f64>, Vec<f64>)>> {
    let (Some(a), Some(b)) = (doubles(&row[0], name, "left")?, doubles(&row[1], name, "right")?) else {
        return Ok(None);
    };
    if a.len() != b.len() {
        return Err(invalid(format!(
            "{name}: list dimensions must be equal, got left length '{}' and right length '{}'",
            a.len(),
            b.len()
        )));
    }
    Ok(Some((a, b)))
}

fn inner(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn over_pairs(args: &DataChunk, result: &mut Vector, name: &'static str, f: fn(&[f64], &[f64]) -> f64) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        let Some((a, b)) = pair_of_lists(row, name)? else {
            return Ok(Value::null(ty.clone()));
        };
        // `ALLOW_EMPTY`: the cosine of nothing is nothing
        if a.is_empty() && name.contains("cosine") {
            return Ok(Value::null(ty.clone()));
        }
        let score = f(&a, &b);
        Ok(if ty.id() == LogicalTypeId::Float {
            Value::float(score as f32)
        } else {
            Value::double(score)
        })
    })
}

/// `CosineSimilarityOp`: rescaled by the largest values when the sums overflow or underflow.
fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let clamp = |v: f64| if v.is_nan() { v } else { v.clamp(-1.0, 1.0) };
    let (distance, left, right) = (inner(a, b), inner(a, a), inner(b, b));
    let product = left * right;
    if distance.is_finite() && product.is_finite() && product >= f64::MIN_POSITIVE {
        return clamp(distance / product.sqrt());
    }
    let max = |v: &[f64]| v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    let (max_l, max_r) = (max(a), max(b));
    if max_l == 0.0 || max_r == 0.0 || !max_l.is_finite() || !max_r.is_finite() {
        return f64::NAN;
    }
    let a: Vec<f64> = a.iter().map(|x| x / max_l).collect();
    let b: Vec<f64> = b.iter().map(|x| x / max_r).collect();
    clamp(inner(&a, &b) / (inner(&a, &a) * inner(&b, &b)).sqrt())
}

fn cosine_similarity(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_pairs(args, result, "list_cosine_similarity", cosine)
}

fn cosine_distance(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_pairs(args, result, "list_cosine_distance", |a, b| 1.0 - cosine(a, b))
}

fn distance(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_pairs(args, result, "list_distance", |a, b| {
        a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f64>().sqrt()
    })
}

fn inner_product(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_pairs(args, result, "list_inner_product", inner)
}

fn negative_inner_product(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_pairs(args, result, "list_negative_inner_product", |a, b| -inner(a, b))
}

fn array_cross_product(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let child = ty.child_type().cloned().unwrap_or(LogicalType::DOUBLE);
    row_wise(args, result, |row| {
        let Some((a, b)) = pair_of_lists(row, "array_cross_product")? else {
            return Ok(Value::null(ty.clone()));
        };
        if a.len() != 3 {
            return Err(invalid("array_cross_product: the arrays must have 3 elements"));
        }
        let cross = [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ];
        let items = cross
            .iter()
            .map(|x| {
                if child.id() == LogicalTypeId::Float {
                    Value::float(*x as f32)
                } else {
                    Value::double(*x)
                }
            })
            .collect();
        Value::new(ty.clone(), ValueData::List(items))
    })
}

fn struct_fields(value: &Value) -> &[Value] {
    match value.data() {
        ValueData::Struct(fields) => fields,
        _ => &[],
    }
}

/// A STRUCT from all its arguments: what the result type says goes where.
/// `struct_concat` of unnamed structs: their fields one after the other.
fn concat_tuples(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        let mut fields = Vec::new();
        for value in row {
            match value.data() {
                ValueData::Struct(values) => fields.extend(values.iter().cloned()),
                // a NULL struct gives NULL fields
                _ => fields.extend(
                    value
                        .logical_type()
                        .struct_children()
                        .iter()
                        .map(|(_, ty)| Value::null(ty.clone())),
                ),
            }
        }
        Value::new(ty.clone(), ValueData::Struct(fields))
    })
}

fn rebuild_struct(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        let mut named: Vec<(String, Value)> = Vec::new();
        for value in row {
            let names = value.logical_type().struct_children();
            for ((name, _), field) in names.iter().zip(struct_fields(value)) {
                match named.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                    Some(slot) => slot.1 = field.clone(),
                    None => named.push((name.clone(), field.clone())),
                }
            }
        }
        let mut fields = Vec::with_capacity(ty.struct_children().len());
        for (name, child) in ty.struct_children() {
            let found = named.iter().find(|(n, _)| n.eq_ignore_ascii_case(name));
            fields.push(found.map_or_else(|| Value::null(child.clone()), |(_, v)| v.clone()));
        }
        Value::new(ty.clone(), ValueData::Struct(fields))
    })
}

// Ported from cpp-baseline/extension/core_functions/aggregate/nested/binned_histogram.cpp @ rust-port-baseline
/// `IsHistogramOtherBinFunction`: whether a value is the key of the "other values" bucket of a histogram.
fn is_histogram_other_bin(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = args.column(0).logical_type().clone();
    let other = super::holistic::other_bucket_value(&ty)?;
    row_wise(args, result, |row| {
        let Some(other) = &other else {
            // a NULL constant is NULL whatever the function
            if ty.id() == LogicalTypeId::SqlNull {
                return Ok(Value::null(LogicalType::BOOLEAN));
            }
            return Ok(Value::boolean(false));
        };
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::BOOLEAN));
        }
        Ok(Value::boolean(super::holistic::not_distinct(&row[0], other, &ty)?))
    })
}

/// `TypeVisitor::VisitReplace`: `ty` with every type in it that is `from` made `to`.
fn replace_type(ty: &LogicalType, from: &LogicalType, to: &LogicalType) -> LogicalType {
    if ty == from {
        return to.clone();
    }
    let replace = |t: &LogicalType| replace_type(t, from, to);
    match ty.id() {
        LogicalTypeId::List => LogicalType::list(replace(ty.child_type().expect("a LIST has a child"))),
        LogicalTypeId::Array => LogicalType::array(
            replace(ty.child_type().expect("an ARRAY has a child")),
            ty.array_size().unwrap_or(0),
        ),
        LogicalTypeId::Map => LogicalType::map_from_entry(replace(ty.child_type().expect("a MAP has entries"))),
        LogicalTypeId::Struct => LogicalType::struct_type(
            ty.struct_children()
                .iter()
                .map(|(n, t)| (n.clone(), replace(t)))
                .collect(),
        ),
        LogicalTypeId::Tuple => LogicalType::tuple(ty.struct_children().iter().map(|(_, t)| replace(t)).collect()),
        LogicalTypeId::Union => LogicalType::union_type(
            ty.struct_children()
                .iter()
                .skip(1)
                .map(|(n, t)| (n.clone(), replace(t)))
                .collect(),
        ),
        _ => ty.clone(),
    }
}

/// `struct_values`: the fields of a STRUCT, as a TUPLE.
fn struct_values(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        Value::new(ty.clone(), ValueData::Struct(struct_fields(&row[0]).to_vec()))
    })
}

fn struct_keys(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let list = LogicalType::list(LogicalType::VARCHAR);
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(list.clone()));
        }
        let names = row[0].logical_type().struct_children();
        Value::list(
            LogicalType::VARCHAR,
            names.iter().map(|(n, _)| Value::varchar(n.as_str())).collect(),
        )
    })
}

/// `StructContainsResolveTypes`: the value and the members it can be compared with are cast to
/// the type all of them can be cast to. The others never match.
fn struct_search_types(name: &str, mut children: Vec<BoundExpr>) -> Result<Vec<BoundExpr>> {
    let struct_type = children[0].return_type.clone();
    let members = struct_type.struct_children().to_vec();
    if struct_type.id() == LogicalTypeId::SqlNull || members.is_empty() {
        return Ok(children);
    }
    if struct_type.id() != LogicalTypeId::Tuple {
        return Err(binder_error(format!("\"{name}\" can only be used on unnamed structs")));
    }
    let mut target = children[1].return_type.clone();
    for (_, member) in &members {
        if let Some(max) = super::combine_types::try_max_logical_type(member, &target) {
            target = max;
        }
    }
    let cast: Vec<LogicalType> = members
        .iter()
        .map(
            |(_, member)| match super::combine_types::try_max_logical_type(member, &target) {
                Some(max) if max == target => target.clone(),
                _ => member.clone(),
            },
        )
        .collect();
    let value = children.pop().expect("two arguments").cast_to(&target, false);
    let row = children
        .pop()
        .expect("two arguments")
        .cast_to(&LogicalType::tuple(cast), false);
    Ok(vec![row, value])
}

/// `TemplatedStructSearch`: the position of the member that is the value, of those of its type,
/// and with `find_nulls` a NULL member for a NULL value.
fn struct_search(row: &[Value], find_nulls: bool) -> Option<Option<usize>> {
    if row[0].is_null() {
        return None;
    }
    let target = &row[1];
    let mut candidates = struct_fields(&row[0])
        .iter()
        .enumerate()
        .filter(|(_, member)| member.logical_type() == target.logical_type())
        .peekable();
    if target.is_null() && !find_nulls {
        return None;
    }
    if candidates.peek().is_none() {
        return Some(None);
    }
    Some(candidates.find_map(|(index, member)| {
        let found = if target.is_null() {
            member.is_null()
        } else {
            !member.is_null() && member == target
        };
        found.then_some(index)
    }))
}

fn struct_contains(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        Ok(match struct_search(row, false) {
            None => Value::null(LogicalType::BOOLEAN),
            Some(found) => Value::boolean(found.is_some()),
        })
    })
}

fn struct_position(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        Ok(match struct_search(row, true).flatten() {
            Some(index) => Value::integer(index as i32 + 1),
            None => Value::null(LogicalType::INTEGER),
        })
    })
}

fn map_entries(value: &Value) -> &[Value] {
    match value.data() {
        ValueData::List(entries) => entries,
        _ => &[],
    }
}

fn map_find<'a>(map: &'a Value, key: &Value) -> Option<&'a Value> {
    map_entries(map).iter().find_map(|entry| {
        let parts = struct_fields(entry);
        (parts[0] == *key).then(|| &parts[1])
    })
}

fn map_extract(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        let child = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
        let found: Vec<Value> = map_find(&row[0], &row[1]).cloned().into_iter().collect();
        Value::list(child, found)
    })
}

fn map_extract_value(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        Ok(map_find(&row[0], &row[1])
            .cloned()
            .unwrap_or_else(|| Value::null(ty.clone())))
    })
}

/// `MapContainsFun`: `list_contains` of the keys, so an empty map has no NULL key either.
fn map_contains(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::BOOLEAN));
        }
        if map_entries(&row[0]).is_empty() {
            return Ok(Value::boolean(false));
        }
        if row[1].is_null() {
            return Ok(Value::null(LogicalType::BOOLEAN));
        }
        Ok(Value::boolean(map_find(&row[0], &row[1]).is_some()))
    })
}

fn map_concat(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        // `MapConcatFunction`: NULL when every map is
        if row.iter().all(Value::is_null) {
            return Ok(Value::null(ty.clone()));
        }
        let mut entries: Vec<Value> = Vec::new();
        for map in row {
            for entry in map_entries(map) {
                let key = &struct_fields(entry)[0];
                match entries.iter().position(|e| struct_fields(e)[0] == *key) {
                    Some(at) => entries[at] = entry.clone(),
                    None => entries.push(entry.clone()),
                }
            }
        }
        Value::new(ty.clone(), ValueData::List(entries))
    })
}

fn from_binary(args: &DataChunk, result: &mut Vector) -> Result<()> {
    over_text(args, result, |input| {
        let digits = input.as_bytes();
        if digits.iter().any(|d| !matches!(d, b'0' | b'1')) {
            return Err(invalid(format!("Invalid input for binary digit: {input}")));
        }
        let mut out = vec![0u8; digits.len().div_ceil(8)];
        for (i, digit) in digits.iter().rev().enumerate() {
            if *digit == b'1' {
                let position = out.len() - 1 - i / 8;
                out[position] |= 1 << (i % 8);
            }
        }
        Ok(Value::blob(out))
    })
}

fn state_finalize(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = args.column(0).logical_type().clone();
    let finalizer = super::aggregates::StateFinalizer::new(&ty);
    // counts and sums on their typed data; the other states a value at a time
    if finalizer.finalize_vector(args.column(0), args.len(), result)? {
        return Ok(());
    }
    row_wise(args, result, |row| finalizer.finalize(&row[0]))
}

fn state_combine(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = args.column(0).logical_type().clone();
    row_wise(args, result, |row| {
        // `AggregateStateCombine` combines the first state into the second
        if ty.is_aggregate_state() {
            return super::aggregates::combine_state_values(&row[1], &row[0], &ty);
        }
        super::aggregates::combine_state_values(&row[0], &row[1], &ty)
    })
}

fn count_args(name: &str, children: &[BoundExpr], low: usize, high: usize) -> Result<()> {
    if children.len() < low || children.len() > high {
        return Err(super::lists::no_match(name, children));
    }
    Ok(())
}

fn casted(children: Vec<BoundExpr>, ty: &LogicalType) -> Vec<BoundExpr> {
    children.into_iter().map(|c| c.cast_to(ty, false)).collect()
}

/// A list or array of numbers, as a list of what they are computed in.
/// The overload of a distance function of `extension/core_functions/scalar/list/list_distance.cpp` and
/// `scalar/array/array_functions.cpp`: FLOAT for lists of FLOAT, DOUBLE otherwise.
fn vector_arguments(name: &str, children: Vec<BoundExpr>) -> Result<(Vec<BoundExpr>, LogicalType)> {
    count_args(name, &children, 2, 2)?;
    #[derive(PartialEq)]
    enum Fit {
        Ambiguous,
        Null,
        Float,
        Other,
        No,
    }
    let fit = |child: &BoundExpr| match super::binder::expression_return_type(child).id() {
        LogicalTypeId::StringLiteral | LogicalTypeId::Unknown => Fit::Ambiguous,
        LogicalTypeId::SqlNull => Fit::Null,
        LogicalTypeId::List | LogicalTypeId::Array => match child.return_type.child_type() {
            Some(ty) if ty.id() == LogicalTypeId::SqlNull => Fit::Null,
            Some(ty) if ty.id() == LogicalTypeId::Float => Fit::Float,
            Some(ty) if ty.is_numeric() => Fit::Other,
            _ => Fit::No,
        },
        _ => Fit::No,
    };
    let fits: Vec<Fit> = children.iter().map(fit).collect();
    // `ArrayGenericBinaryResolveTypes`: the array functions take what they are given, which has to
    // be an array
    if name.starts_with("array_")
        && fits.contains(&Fit::Ambiguous)
        && !fits.iter().all(|fit| *fit == Fit::Ambiguous)
        && !fits.contains(&Fit::No)
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("{name}: Arguments must be arrays of FLOAT or DOUBLE"),
        ));
    }
    if fits.contains(&Fit::No) {
        return Err(binder_error(format!(
            "No function matches the given name and argument types '{name}({})'. You might need to add explicit type \
             casts.",
            children
                .iter()
                .map(|c| super::binder::expression_return_type(c).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if fits.contains(&Fit::Ambiguous) {
        return Err(binder_error(format!(
            "{name}: Could not choose a best candidate function"
        )));
    }
    // `ArrayGenericBinaryBind`: arrays of one size
    if name.starts_with("array_") {
        let sizes: Vec<Option<u32>> = children.iter().map(|c| c.return_type.array_size()).collect();
        if let [Some(left), Some(right)] = sizes.as_slice()
            && left != right
        {
            return Err(binder_error(format!(
                "{name}: Array arguments must be of the same size"
            )));
        }
    }
    let ty = if fits.contains(&Fit::Other) {
        LogicalType::DOUBLE
    } else {
        LogicalType::FLOAT
    };
    Ok((children, ty))
}

/// Binds a function of [`is_extra_function`]; `names` are the names of its arguments.
pub fn bind_function(name: &str, names: &[String], mut children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let lower = match name.to_ascii_lowercase().as_str() {
        "<->" => "list_distance".to_string(),
        "<=>" => "list_cosine_distance".to_string(),
        other => other.to_string(),
    };
    let (v, d) = (LogicalType::VARCHAR, LogicalType::DOUBLE);
    let list_of_text = LogicalType::list(LogicalType::VARCHAR);
    let simple = |low, high, ty: LogicalType, callback: super::ScalarCallback, children: Vec<BoundExpr>| {
        count_args(&lower, &children, low, high)?;
        Ok(bound_function(&lower, children, ty, callback))
    };
    // a function set with these overloads, bound as `FunctionBinder::BindScalarFunction` does
    let overloaded = |signatures: Vec<Vec<LogicalType>>, ty: LogicalType, callback: super::ScalarCallback| {
        let mut set = super::ScalarFunctionSet::new(&lower);
        for arguments in signatures {
            set.add(super::ScalarFunction::new(&lower, arguments, ty.clone(), callback));
        }
        super::binder::bind_scalar_function(
            &set,
            children.clone(),
            false,
            &crate::execution::expression_executor::try_evaluate_scalar,
        )
    };
    let b = LogicalType::BOOLEAN;
    match lower.as_str() {
        "parse_filename" => overloaded(
            vec![
                vec![v.clone()],
                vec![v.clone(), v.clone()],
                vec![v.clone(), b.clone()],
                vec![v.clone(), b, v.clone()],
            ],
            v,
            parse_filename,
        ),
        "parse_path" => overloaded(vec![vec![v.clone()], vec![v.clone(), v]], list_of_text, parse_path),
        "parse_dirname" => overloaded(vec![vec![v.clone()], vec![v.clone(), v.clone()]], v, parse_dirname),
        "parse_dirpath" => overloaded(vec![vec![v.clone()], vec![v.clone(), v.clone()]], v, parse_dirpath),
        "path_join" => simple(1, usize::MAX, v, path_join, children),
        "hive_partition_component" => {
            count_args(&lower, &children, 2, 2)?;
            let mut children = children;
            children[0] = children[0].clone().cast_to(&v, false);
            Ok(bound_function(&lower, children, v, hive_partition_component))
        }
        "strip_accents" => simple(1, 1, v, strip_accents, children),
        "nfc_normalize" => simple(1, 1, v, nfc_normalize, children),
        "length_grapheme" => simple(1, 1, LogicalType::BIGINT, length_grapheme, children),
        "sha1" | "sha256" => {
            count_args(&lower, &children, 1, 1)?;
            let id = children[0].return_type.id();
            if !matches!(
                id,
                LogicalTypeId::Varchar | LogicalTypeId::Blob | LogicalTypeId::SqlNull
            ) {
                return Err(binder_error(format!(
                    "No function matches the given name and argument types '{lower}({})'. You might need to add \
                     explicit type casts.",
                    children[0].return_type
                )));
            }
            let callback: super::ScalarCallback = if lower == "sha1" {
                sha1_function
            } else {
                sha256_function
            };
            Ok(bound_function(&lower, children, v, callback))
        }
        "damerau_levenshtein" => overloaded(
            vec![vec![LogicalType::VARCHAR, LogicalType::VARCHAR]],
            LogicalType::BIGINT,
            damerau_levenshtein,
        ),
        "jaccard" => simple(2, 2, d, jaccard, children),
        "jaro_similarity" => simple(2, 3, d, jaro_similarity, children),
        "jaro_winkler_similarity" => simple(2, 3, d, jaro_winkler_similarity, children),
        "to_base" => simple(2, 3, v, to_base, children),
        "bar" => simple(3, 4, v, bar, children),
        "format_bytes" | "formatreadablesize" => simple(1, 1, v, format_bytes, children),
        "formatreadabledecimalsize" => simple(1, 1, v, format_decimal_bytes, children),
        "url_encode" => simple(1, 1, v, url_encode, children),
        "url_decode" => simple(1, 1, v, url_decode, children),
        "from_binary" | "unbin" => simple(1, 1, LogicalType::BLOB, from_binary, children),
        "gamma" => simple(1, 1, d.clone(), gamma, casted(children, &d)),
        "lgamma" => simple(1, 1, d.clone(), lgamma, casted(children, &d)),
        "even" => simple(1, 1, d.clone(), even, casted(children, &d)),
        // `FmodFun`: an overload for FLOAT and one for DOUBLE
        "fmod" => {
            // the parameters are named x and y
            if names.iter().any(|n| !n.is_empty()) && children.len() == 2 {
                let position = |n: &String| match n.to_lowercase().as_str() {
                    "x" => Some(0),
                    "y" => Some(1),
                    _ => None,
                };
                if let (Some(a), Some(b)) = (position(&names[0]), position(&names[1]))
                    && a != b
                    && a == 1
                {
                    children.swap(0, 1);
                }
            }
            let mut set = super::ScalarFunctionSet::new("fmod");
            for ty in [LogicalType::FLOAT, d.clone()] {
                set.add(super::ScalarFunction::new(
                    "fmod",
                    vec![ty.clone(), ty.clone()],
                    ty,
                    fmod,
                ));
            }
            super::binder::bind_scalar_function(
                &set,
                children,
                false,
                &crate::execution::expression_executor::try_evaluate_scalar,
            )
        }
        "binom" => simple(
            2,
            2,
            LogicalType::HUGEINT,
            binom,
            casted(children, &LogicalType::INTEGER),
        ),
        "factorial" => simple(
            1,
            1,
            LogicalType::HUGEINT,
            factorial,
            casted(children, &LogicalType::INTEGER),
        ),
        "nextafter" => {
            let float = children.iter().all(|c| c.return_type.id() == LogicalTypeId::Float);
            let ty = if float { LogicalType::FLOAT } else { d };
            simple(2, 2, ty.clone(), nextafter, casted(children, &ty))
        }
        "time_bucket" => {
            let mut set = super::ScalarFunctionSet::new(&lower);
            for arguments in time_bucket_overloads(super::icu::current().is_some()) {
                let ty = match arguments[1].id() {
                    LogicalTypeId::TimestampTzNs => LogicalType::new(LogicalTypeId::TimestampTz),
                    _ => arguments[1].clone(),
                };
                set.add(super::ScalarFunction::new(&lower, arguments, ty, time_bucket));
            }
            super::binder::bind_scalar_function(
                &set,
                children,
                false,
                &crate::execution::expression_executor::try_evaluate_scalar,
            )
        }
        "normalized_interval" => simple(1, 1, LogicalType::INTERVAL, normalized_interval, children),
        "create_sort_key" => bind_create_sort_key(children),
        "decimal_division" => bind_decimal_division(children),
        "timetz_byte_comparable" => simple(1, 1, LogicalType::UBIGINT, timetz_byte_comparable, children),
        // their argument is a UUID
        "uuid_extract_version" | "uuid_extract_timestamp" => {
            count_args(&lower, &children, 1, 1)?;
            let children = vec![
                children[0]
                    .clone()
                    .cast_to(&LogicalType::new(LogicalTypeId::Uuid), false),
            ];
            if lower == "uuid_extract_version" {
                Ok(bound_function(
                    &lower,
                    children,
                    LogicalType::UINTEGER,
                    uuid_extract_version,
                ))
            } else {
                let ty = LogicalType::new(LogicalTypeId::TimestampTz);
                Ok(bound_function(&lower, children, ty, uuid_extract_timestamp))
            }
        }
        "list_intersect" | "array_intersect" => {
            count_args(&lower, &children, 2, 2)?;
            // `LIST(T)` twice: the elements meet in one type
            let elements: Vec<LogicalType> = children
                .iter()
                .map(|c| match c.return_type.id() {
                    LogicalTypeId::List | LogicalTypeId::Array => c.return_type.child_type().cloned(),
                    LogicalTypeId::SqlNull => Some(LogicalType::SQLNULL),
                    _ => None,
                })
                .collect::<Option<_>>()
                .ok_or_else(|| super::lists::no_match(&lower, &children))?;
            let element = super::combine_types::try_max_logical_type(&elements[0], &elements[1])
                .ok_or_else(|| super::lists::no_match(&lower, &children))?;
            let ty = LogicalType::list(element);
            let children = children.into_iter().map(|c| c.cast_to(&ty, false)).collect();
            Ok(bound_function(&lower, children, ty, list_intersect))
        }
        "list_cosine_similarity"
        | "array_cosine_similarity"
        | "list_cosine_distance"
        | "array_cosine_distance"
        | "list_distance"
        | "array_distance"
        | "list_inner_product"
        | "array_inner_product"
        | "list_dot_product"
        | "array_dot_product"
        | "list_negative_inner_product"
        | "array_negative_inner_product"
        | "list_negative_dot_product"
        | "array_negative_dot_product" => {
            let (children, ty) = vector_arguments(&lower, children)?;
            let callback: super::ScalarCallback = match lower.trim_start_matches("list_").trim_start_matches("array_") {
                "cosine_similarity" => cosine_similarity,
                "cosine_distance" => cosine_distance,
                "distance" => distance,
                "negative_inner_product" | "negative_dot_product" => negative_inner_product,
                _ => inner_product,
            };
            Ok(bound_function(&lower, children, ty, callback))
        }
        // `ArrayCrossProductFun`: FLOAT[3] or DOUBLE[3]
        "array_cross_product" => {
            let (children, element) = vector_arguments(&lower, children)?;
            let ty = LogicalType::array(element, 3);
            let children = children.into_iter().map(|c| c.cast_to(&ty, false)).collect();
            Ok(bound_function(&lower, children, ty, array_cross_product))
        }
        "remap_struct" => super::remap_struct::bind(children),
        "equi_width_bins" => super::binning::bind(children),
        "is_histogram_other_bin" => simple(1, 1, LogicalType::BOOLEAN, is_histogram_other_bin, children),
        "struct_insert" | "struct_update" => {
            // `StructInsertBind` and `StructUpdateBind`
            if children.is_empty() {
                return Err(super::lists::no_match(&lower, &children));
            }
            let named = names.iter().skip(1).filter(|n| !n.is_empty());
            for (at, name) in named.clone().enumerate() {
                if named.clone().take(at).any(|n| n.eq_ignore_ascii_case(name)) {
                    return Err(binder_error(format!("Duplicate named argument {name} in '{lower}'")));
                }
            }
            if children[0].return_type.id() != LogicalTypeId::Struct {
                return Err(invalid(format!("The first argument to {lower} must be a STRUCT")));
            }
            if children.len() < 2 {
                let verb = if lower == "struct_insert" { "insert" } else { "update" };
                return Err(invalid(format!("Can't {verb} nothing into a STRUCT")));
            }
            let mut fields = children[0].return_type.struct_children().to_vec();
            let added: Vec<(String, BoundExpr)> = names.iter().skip(1).cloned().zip(children.drain(1..)).collect();
            let mut packed = Vec::with_capacity(added.len());
            for (name, child) in added {
                if name.is_empty() {
                    return Err(binder_error(format!("{lower}: arguments must be named")));
                }
                match fields.iter().position(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                    Some(_) if lower == "struct_insert" => {
                        return Err(binder_error(format!("Duplicate struct entry name \"{name}\"")));
                    }
                    Some(at) => fields[at].1 = child.return_type.clone(),
                    None => fields.push((name.clone(), child.return_type.clone())),
                }
                packed.push((name, child));
            }
            let (names, values): (Vec<String>, Vec<BoundExpr>) = packed.into_iter().unzip();
            let extra = super::nested::bind_struct_pack(names, values)?;
            children.push(extra);
            Ok(bound_function(
                &lower,
                children,
                LogicalType::struct_type(fields),
                rebuild_struct,
            ))
        }
        "struct_concat" => {
            if children.is_empty() {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "struct_concat: At least one argument is required",
                ));
            }
            let mut fields: Vec<(String, LogicalType)> = Vec::new();
            let mut has_unnamed = false;
            for (position, child) in children.iter().enumerate() {
                if !matches!(child.return_type.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple) {
                    return Err(invalid(format!(
                        "struct_concat: Argument at position \"{}\" is not a STRUCT",
                        position + 1
                    )));
                }
                for (name, ty) in child.return_type.struct_children() {
                    if let Some((existing, _)) = fields
                        .iter()
                        .find(|(n, _)| !name.is_empty() && n.eq_ignore_ascii_case(name))
                    {
                        let quoted = |n: &str| format!("\"{}\"", n.replace('"', "\"\""));
                        return Err(invalid(if existing == name {
                            format!(
                                "struct_concat: Arguments contain duplicate STRUCT entry {}",
                                quoted(name)
                            )
                        } else {
                            format!(
                                "struct_concat: Arguments contain case-insensitive duplicate STRUCT entry {} and {}",
                                quoted(name),
                                quoted(existing)
                            )
                        }));
                    }
                    has_unnamed |= name.is_empty();
                    fields.push((name.clone(), ty.clone()));
                }
            }
            if has_unnamed && fields.iter().any(|(name, _)| !name.is_empty()) {
                return Err(invalid("struct_concat: Cannot mix named and unnamed STRUCTs"));
            }
            // all-unnamed inputs make an unnamed TUPLE
            if has_unnamed {
                let ty = LogicalType::tuple(fields.into_iter().map(|(_, ty)| ty).collect());
                return Ok(bound_function(&lower, children, ty, concat_tuples));
            }
            Ok(bound_function(
                &lower,
                children,
                LogicalType::struct_type(fields),
                rebuild_struct,
            ))
        }
        "struct_keys" => {
            if children.first().is_some_and(|c| {
                !matches!(
                    c.return_type.id(),
                    LogicalTypeId::Struct | LogicalTypeId::Unknown | LogicalTypeId::SqlNull
                )
            }) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "struct_keys() expects a STRUCT argument",
                ));
            }
            simple(1, 1, list_of_text, struct_keys, children)
        }
        // Ported from cpp-baseline/extension/core_functions/scalar/struct/struct_values.cpp @ rust-port-baseline
        "struct_values" => {
            count_args(&lower, &children, 1, 1)?;
            let ty = children[0].return_type.clone();
            match ty.id() {
                LogicalTypeId::SqlNull => Ok(BoundExpr::constant(Value::sql_null())),
                LogicalTypeId::Struct | LogicalTypeId::Tuple => {
                    let tuple = LogicalType::tuple(ty.struct_children().iter().map(|(_, t)| t.clone()).collect());
                    Ok(bound_function(&lower, children, tuple, struct_values))
                }
                _ => Err(binder_error(format!(
                    "No function matches the given name and argument types 'struct_values({})'. You might need \
                     to add explicit type casts.\n\tCandidate functions:\n\tstruct_values(STRUCT) -> TUPLE\n",
                    super::binder::expression_return_type(&children[0])
                ))),
            }
        }
        "struct_contains" | "struct_has" | "struct_position" | "struct_indexof" => {
            count_args(&lower, &children, 2, 2)?;
            let position = matches!(lower.as_str(), "struct_position" | "struct_indexof");
            let (ty, function): (LogicalType, super::ScalarCallback) = if position {
                (LogicalType::INTEGER, struct_position)
            } else {
                (LogicalType::BOOLEAN, struct_contains)
            };
            let children = struct_search_types(&lower, children)?;
            Ok(bound_function(&lower, children, ty, function))
        }
        "map_extract" | "element_at" | "map_extract_value" | "map_contains" => {
            count_args(&lower, &children, 2, 2)?;
            let map = children[0].return_type.clone();
            // a NULL is a `MAP("NULL", "NULL")`
            if map.id() == LogicalTypeId::SqlNull && lower != "map_contains" {
                let ty = if lower == "map_extract_value" {
                    LogicalType::SQLNULL
                } else {
                    LogicalType::list(LogicalType::SQLNULL)
                };
                return Ok(BoundExpr::constant(Value::null(ty)));
            }
            let entry = map.child_type().cloned();
            let Some(entry) = entry.filter(|_| map.id() == LogicalTypeId::Map) else {
                return Err(binder_error(format!("{lower} expects a MAP as its first argument")));
            };
            let parts = entry.struct_children();
            let (key, value) = (parts[0].1.clone(), parts[1].1.clone());
            // the key of an empty map is no type to cast to
            let wanted = children.remove(1);
            let wanted = if key.id() == LogicalTypeId::SqlNull {
                wanted
            } else {
                wanted.cast_to(&key, false)
            };
            children.push(wanted);
            Ok(match lower.as_str() {
                "map_contains" => bound_function(&lower, children, LogicalType::BOOLEAN, map_contains),
                "map_extract_value" => bound_function(&lower, children, value, map_extract_value),
                _ => bound_function(&lower, children, LogicalType::list(value), map_extract),
            })
        }
        // `MapConcatBind`: the type of the maps that are neither NULL nor empty
        "map_concat" => {
            if children.len() < 2 {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "The provided amount of arguments is incorrect, please provide 2 or more maps",
                ));
            }
            let mut expected = LogicalType::SQLNULL;
            let mut is_null = true;
            for child in &children {
                let map = &child.return_type;
                if map.id() == LogicalTypeId::SqlNull {
                    continue;
                }
                if map.id() != LogicalTypeId::Map {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "MAP_CONCAT only takes map arguments",
                    ));
                }
                is_null = false;
                let empty = map.child_type().is_some_and(|entry| {
                    entry
                        .struct_children()
                        .iter()
                        .all(|(_, t)| t.id() == LogicalTypeId::SqlNull)
                });
                if empty {
                    continue;
                }
                if expected.id() == LogicalTypeId::SqlNull {
                    expected = map.clone();
                } else if *map != expected {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "'value' type of map differs between arguments, expected '{expected}', found '{map}' instead"
                        ),
                    ));
                }
            }
            if expected.id() == LogicalTypeId::SqlNull && !is_null {
                expected = LogicalType::map(LogicalType::SQLNULL, LogicalType::SQLNULL);
            }
            if expected.id() == LogicalTypeId::SqlNull {
                return Ok(BoundExpr::constant(Value::sql_null()));
            }
            Ok(bound_function(
                &lower,
                casted(children, &expected),
                expected,
                map_concat,
            ))
        }
        "finalize" => {
            count_args(&lower, &children, 1, 1)?;
            let ty = children[0].return_type.clone();
            if ty.aggregate_state_info().is_none() {
                return Err(binder_error(format!("Can only finalize {ty}, not AGGREGATE_STATE")));
            }
            let (_, result) = super::aggregates::resolve_state(&ty)?;
            Ok(bound_function(&lower, children, result, state_finalize))
        }
        "combine" => {
            count_args(&lower, &children, 2, 2)?;
            if let Some(exact) = super::aggregates::exact_state_of(&children[0].return_type, &children[1].return_type) {
                return Ok(bound_function(&lower, casted(children, &exact), exact, state_combine));
            }
            let ty = children[0].return_type.clone();
            let other = children[1].return_type.clone();
            if ty.aggregate_state_info().is_none() {
                return Err(binder_error(format!("Can only combine {ty}, not AGGREGATE_STATE")));
            }
            if other.id() != LogicalTypeId::SqlNull && ty != other {
                let name = |t: &LogicalType| t.aggregate_state_info().map_or(t.to_string(), |i| i.0.to_string());
                // the same function and signature: bound to different constants (`BindAggregateState`)
                if let (Some(left), Some(right)) = (ty.aggregate_state_info(), other.aggregate_state_info())
                    && left.0 == right.0
                {
                    let parameters = |t: &LogicalType| {
                        let (_, _, arguments, _) = t.aggregate_state_info().expect("a state");
                        let constants = t.aggregate_state_constants();
                        let entries: Vec<String> = arguments
                            .iter()
                            .enumerate()
                            .map(|(at, argument)| match constants.get(at).cloned().flatten() {
                                Some(constant) => {
                                    format!(
                                        "{{'type': {argument}, 'value': {}}}",
                                        constant.try_to_string().unwrap_or_default()
                                    )
                                }
                                None => argument.to_string(),
                            })
                            .collect();
                        format!("[{}]", entries.join(", "))
                    };
                    return Err(binder_error(format!(
                        "Cannot COMBINE aggregate states of \"{}\" that were created with different parameters: {} <> {}",
                        left.0,
                        parameters(&ty),
                        parameters(&other)
                    )));
                }
                return Err(binder_error(format!(
                    "Cannot COMBINE aggregate states from different functions, {} <> {}",
                    name(&ty),
                    name(&other)
                )));
            }
            Ok(bound_function(&lower, children, ty, state_combine))
        }
        "cast_to_type" => {
            count_args(&lower, &children, 2, 2)?;
            let ty = children[1].return_type.clone();
            if ty.id() == LogicalTypeId::SqlNull {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "cast_to_type cannot be used to cast to NULL",
                ));
            }
            // a cast between collations of one type keeps the target's (`CastToTypeBind`)
            let mut cast = children.remove(0).cast_to(&ty, false);
            if cast.return_type.id() == ty.id() {
                cast.return_type = ty;
            }
            Ok(cast)
        }
        // Ported from cpp-baseline/extension/core_functions/scalar/generic/replace_type.cpp @ rust-port-baseline
        // `replace_type(x, from, to)`: x cast to its type with every `from` in it made `to`
        "replace_type" => {
            count_args(&lower, &children, 3, 3)?;
            let (from, to) = (children[1].return_type.clone(), children[2].return_type.clone());
            if to.id() == LogicalTypeId::SqlNull {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "replace_type cannot be used to replace type with NULL",
                ));
            }
            let ty = replace_type(&children[0].return_type, &from, &to);
            Ok(children.remove(0).cast_to(&ty, false))
        }
        "can_cast_implicitly" => {
            count_args(&lower, &children, 2, 2)?;
            let cost = super::cast_rules::implicit_cast(&children[0].return_type, &children[1].return_type);
            Ok(BoundExpr::constant(Value::boolean(cost >= 0)))
        }
        _ => Err(binder_error(format!("{lower} is not bound here"))),
    }
}

// Ported from cpp-baseline/src/function/scalar/create_sort_key.cpp

/// `CreateSortKeyBind`: pairs of a key and a constant sort specifier. Keys of a constant size that
/// fit in 8 bytes (with a validity byte each) make a BIGINT, anything else a BLOB.
fn bind_create_sort_key(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    use pintaildb_common::types::PhysicalType as P;
    count_args("create_sort_key", &children, 1, usize::MAX)?;
    if !children.len().is_multiple_of(2) {
        return Err(Error::new(
            ErrorKind::Binder,
            "Arguments to create_sort_key must be [key1, sort_specifier1, key2, sort_specifier2, ...]",
        ));
    }
    let mut children = children;
    let mut all_constant = true;
    let mut constant_size = 0usize;
    for (i, child) in children.iter_mut().enumerate() {
        if i % 2 == 1 {
            // `GetNonNullConstant`
            if !child.is_foldable() {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!(
                        "Argument #{} in function create_sort_key must be a constant expression",
                        i + 1
                    ),
                ));
            }
            let value = crate::execution::expression_executor::evaluate_scalar(child)?;
            if value.is_null() {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!("Argument #{} in function create_sort_key must not be NULL", i + 1),
                ));
            }
            pintaildb_common::sort_key::OrderModifiers::parse(&value.try_to_string()?)?;
            *child = BoundExpr::constant(Value::varchar(value.try_to_string()?));
            continue;
        }
        // `AccumulateSortKeyWidth`
        let size = match child.return_type.physical_type() {
            P::Bool | P::Int8 | P::UInt8 => Some(1),
            P::Int16 | P::UInt16 => Some(2),
            P::Int32 | P::UInt32 | P::Float => Some(4),
            P::Int64 | P::UInt64 | P::Double => Some(8),
            P::Int128 | P::UInt128 | P::Interval => Some(16),
            _ => None,
        };
        match size {
            Some(size) => constant_size += size + 1,
            None => all_constant = false,
        }
    }
    let ty = if all_constant && constant_size <= 8 {
        LogicalType::BIGINT
    } else {
        LogicalType::BLOB
    };
    Ok(bound_function("create_sort_key", children, ty, create_sort_key))
}

fn create_sort_key(args: &DataChunk, result: &mut Vector) -> Result<()> {
    use pintaildb_common::sort_key::{OrderModifiers, create_raw_sort_keys};
    let count = args.len();
    let columns = args.columns();
    let mut keyed = Vec::new();
    for pair in columns.chunks(2) {
        let modifiers = OrderModifiers::parse(&pair[1].get_value(0).try_to_string()?)?;
        keyed.push((&pair[0], modifiers));
    }
    let keys = create_raw_sort_keys(&keyed, count)?;
    let bigint = result.logical_type().id() == LogicalTypeId::BigInt;
    result.prepare_flat(count.max(1));
    for (row, key) in keys.into_iter().enumerate() {
        let value = if bigint {
            // `FinalizeSortData`: the key bytes from the most significant one, zero-padded
            let mut bytes = [0u8; 8];
            bytes[..key.len()].copy_from_slice(&key);
            Value::bigint(i64::from_be_bytes(bytes))
        } else {
            Value::blob(key)
        };
        result.set_value(row, &value)?;
    }
    Ok(())
}

// Ported from cpp-baseline/src/function/scalar/operator/decimal_division.cpp

/// `LogicalType::GetDecimalProperties`: a DECIMAL's width and scale, an integer's as `DECIMAL(p, 0)`.
fn decimal_properties_of(ty: &LogicalType) -> Option<(u8, u8)> {
    use LogicalTypeId as Id;
    Some(match ty.id() {
        Id::Decimal => ty.decimal_properties()?,
        Id::Boolean => (1, 0),
        Id::TinyInt | Id::UTinyInt => (3, 0),
        Id::SmallInt | Id::USmallInt => (5, 0),
        Id::Integer | Id::UInteger => (10, 0),
        Id::BigInt => (19, 0),
        Id::UBigInt => (20, 0),
        Id::HugeInt | Id::UHugeInt => (38, 0),
        _ => return None,
    })
}

/// `DecimalDivisionResolveTypes`: `e1 / e2` as SQL Server types it, or at a given scale.
fn bind_decimal_division(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    count_args("decimal_division", &children, 2, 3)?;
    let mut children = children;
    let mut properties = Vec::new();
    for child in children.iter_mut().take(2) {
        let ty = match child.return_type.id() {
            LogicalTypeId::StringLiteral | LogicalTypeId::Varchar => LogicalType::decimal(18, 3),
            _ => child.return_type.clone(),
        };
        let Some((width, scale)) = decimal_properties_of(&ty) else {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "decimal_division: both arguments must be DECIMAL",
            ));
        };
        *child = child.clone().cast_to(&LogicalType::decimal(width, scale), false);
        properties.push((u32::from(width), u32::from(scale)));
    }
    let ((p1, s1), (p2, s2)) = (properties[0], properties[1]);
    let result_scale = match children.get(2) {
        Some(scale) => {
            if !scale.is_foldable() {
                return Err(Error::new(
                    ErrorKind::Binder,
                    "Argument #3 in function decimal_division must be a constant expression",
                ));
            }
            let value = crate::execution::expression_executor::evaluate_scalar(scale)?;
            if value.is_null() {
                return Err(Error::new(
                    ErrorKind::Binder,
                    "Argument #3 in function decimal_division must not be NULL",
                ));
            }
            let scale = value.as_i128().unwrap_or(-1);
            if !(0..=38).contains(&scale) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("decimal_division: scale must be between 0 and 38, got {scale}"),
                ));
            }
            scale as u32
        }
        None => 6.max(s1 + p2 + 1),
    };
    children.truncate(2);
    let width = i64::from(p1) - i64::from(s1) + i64::from(s2) + i64::from(result_scale);
    if width < 1 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("decimal_division: scale {result_scale} produces a zero-width result for these input types"),
        ));
    }
    let inaccurate = |what: &str, needed: i64| {
        Error::new(
            ErrorKind::OutOfRange,
            format!(
                "Needed {what} {needed} to accurately represent the division result, but this is out of range of \
                 the DECIMAL type. Max {what} is 38; could not perform an accurate division. Either add a cast to \
                 DOUBLE, or add an explicit cast to a decimal with a lower scale."
            ),
        )
    };
    if result_scale > 38 {
        return Err(inaccurate("scale", i64::from(result_scale)));
    }
    if width > 38 {
        return Err(inaccurate("width", width));
    }
    let ty = LogicalType::decimal(width as u8, result_scale as u8);
    Ok(bound_function("decimal_division", children, ty, decimal_division))
}

/// `DecimalDivExecute`: the quotient at the result's scale, rounded half to even.
fn decimal_division(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let (width, scale) = ty.decimal_properties().expect("a DECIMAL");
    row_wise(args, result, |row| {
        if row.iter().any(Value::is_null) {
            return Ok(Value::null(ty.clone()));
        }
        let scale_of = |value: &Value| {
            value
                .logical_type()
                .decimal_properties()
                .map_or(0, |(_, s)| i32::from(s))
        };
        let exponent = scale_of(&row[1]) + i32::from(scale) - scale_of(&row[0]);
        let (a, b) = (row[0].as_i128().unwrap_or(0), row[1].as_i128().unwrap_or(0));
        if b == 0 {
            return Err(invalid("decimal_division: division by zero"));
        }
        let factor = 10i128.pow(exponent.unsigned_abs());
        let overflow = || Error::new(ErrorKind::OutOfRange, "Overflow in HUGEINT multiplication");
        let (numerator, divisor) = if exponent < 0 {
            let divisor = b.checked_mul(factor).ok_or_else(|| {
                Error::new(
                    ErrorKind::OutOfRange,
                    "decimal_division: scaled divisor overflowed DECIMAL range",
                )
            })?;
            (a, divisor)
        } else {
            (a.checked_mul(factor).ok_or_else(overflow)?, b)
        };
        let negative = (numerator < 0) != (divisor < 0);
        let (n, d) = (numerator.unsigned_abs(), divisor.unsigned_abs());
        let (mut q, remainder) = (n / d, n % d);
        let distance = d - remainder;
        if remainder > distance || (remainder == distance && q % 2 == 1) {
            q += 1;
        }
        let out_of_range = || {
            Error::new(
                ErrorKind::OutOfRange,
                "decimal_division: result out of range for result type",
            )
        };
        if q >= 10u128.pow(u32::from(width)) {
            return Err(out_of_range());
        }
        let q = i128::try_from(q).map_err(|_| out_of_range())?;
        Value::decimal(if negative { -q } else { q }, width, scale)
    })
}
