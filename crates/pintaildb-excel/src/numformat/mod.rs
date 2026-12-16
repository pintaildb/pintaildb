/**************************************************************
 *
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * "License"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *   http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 *
 *************************************************************/

//! The Excel number formatter behind `text(DOUBLE, VARCHAR)` / `excel_text`: a port of pintaildb-excel's
//! `src/excel/numformat` @ 253b166 (itself a port of Apache OpenOffice's svl number formatter), with the entry point
//! `GetNumberFormatString` of `src/excel/excel_extension.cpp` ([`format_number`]). The files are ported from
//! `nf_zformat.cpp` (`zforscan.rs`, `zformat.rs`, `scan.rs`, `rtl_math.rs`), `nf_calendar.cpp` (`calendar.rs`) and
//! `nf_localedata.cpp` (`locale.rs`).
//!
//! The C++ works on `std::wstring`; here a string is a `Vec<char>`. The SQL format string reaches the C++ as bytes
//! that are widened one by one from a signed `char`, so each byte becomes one `char` here too (bytes from 0x80, which
//! are negative `wchar_t` values there, as private-use characters that match no ASCII character), and the output is
//! narrowed back to one byte per `char`. UTF-8 text in a format therefore passes through unchanged, as it does in
//! the C++.
//!
//! Where the C++ throws (an out-of-range `std::wstring::at`, `insert` or `substr`, or a `std::stoi` that overflows),
//! its SQL function turns that into an `InternalException`; [`try_format_number`] returns `None` there and
//! [`format_number`] returns "". Casts of out-of-range doubles to integers, which are undefined in C++, follow what
//! x86-64 does.
//!
//! Not ported: the fr-FR locale data (the C++ only ever loads en-US), the calendar switching stubs, the `bConvertMode`
//! / `bStarFlag` / `bStandard` paths (never enabled by `GetNumberFormatString`), the digit grouping of
//! `rtl_math_doubleToUString` (never passed) and, in the input scanner that reads condition values such as `[>100]`,
//! the date and time values: a condition value that scans as a date or time is replaced by 0 anyway. Comments in a
//! format code and the Thai `t` modifier are never recognized by the C++ scanner, so their handling is not ported.
//! String positions are `usize` here where the C++ keeps many of them in `uint16_t`, so format codes of 64K
//! characters and more can differ.

mod calendar;
mod locale;
mod rtl_math;
mod scan;
mod zformat;
mod zforscan;

#[cfg(test)]
mod tests;

/// The C++ `String` (`std::wstring`): one `char` per `wchar_t`.
pub(crate) type WStr = Vec<char>;

/// A C++ exception (`std::out_of_range` and the like) that aborts the formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Thrown;

pub(crate) type R<T> = Result<T, Thrown>;

/// `GetNumberFormatString`: `value` formatted by the Excel number format `format` ("" where the C++ returns "").
///
/// Where the C++ throws (and the SQL function raises an `InternalException`), this returns "" as well; use
/// [`try_format_number`] to tell the two apart.
pub fn format_number(value: f64, format: &str) -> String {
    try_format_number(value, format).unwrap_or_default()
}

/// `GetNumberFormatString`, with `None` where the C++ throws.
pub fn try_format_number(value: f64, format: &str) -> Option<String> {
    let locale = locale::LocaleData::new();
    // `std::wstring in_str(...); std::copy(rString.begin(), rString.end(), in_str.begin())`: one char per byte
    let mut wformat: WStr = format.bytes().map(|b| wchar(i32::from(b as i8))).collect();
    let mut input_scan = scan::ImpSvNumberInputScan::new(&locale);
    let num_format = zformat::SvNumberformat::new(&mut wformat, &locale, &mut input_scan).ok()?;
    let (res, out) = num_format.get_output_string(value).ok()?;
    if res {
        return Some(String::new());
    }
    // `std::copy(out_str.begin(), out_str.end(), temp.begin())`: one byte per char
    let bytes: Vec<u8> = out.iter().map(|&c| narrow(c)).collect();
    Some(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// A `wchar_t` value (as the C++ computes it, possibly negative or past 0xFF) as a `char`: values 0..=0xFF map to
/// themselves, any other to a private-use `char` that keeps the low byte, so that it compares unequal to every
/// ASCII character and narrows to the same byte as in the C++.
pub(crate) fn wchar(v: i32) -> char {
    if (0..=0xFF).contains(&v) {
        char::from(v as u8)
    } else {
        char::from_u32(0xF_0000 + u32::from(v as u8)).unwrap_or('\u{F0000}')
    }
}

/// The byte a `char` narrows to (`char c = (char)wchar`).
fn narrow(c: char) -> u8 {
    let v = c as u32;
    if v >= 0xF_0000 { (v - 0xF_0000) as u8 } else { v as u8 }
}

/// A string literal as a [`WStr`].
pub(crate) fn w(s: &str) -> WStr {
    s.chars().collect()
}

/// `rStr.at(nPos)`.
pub(crate) fn at(s: &[char], pos: usize) -> R<char> {
    s.get(pos).copied().ok_or(Thrown)
}

/// `rStr.at(nPos)` for a position computed as a (possibly negative) `int`.
pub(crate) fn at_i(s: &[char], pos: i64) -> R<char> {
    if pos < 0 { Err(Thrown) } else { at(s, pos as usize) }
}

/// `rStr.insert(nPos, rWhat)`.
pub(crate) fn insert(s: &mut WStr, pos: usize, what: &[char]) -> R<()> {
    if pos > s.len() {
        return Err(Thrown);
    }
    s.splice(pos..pos, what.iter().copied());
    Ok(())
}

/// `rStr.insert(nPos, n, c)`.
pub(crate) fn insert_n(s: &mut WStr, pos: usize, n: usize, c: char) -> R<()> {
    if pos > s.len() {
        return Err(Thrown);
    }
    s.splice(pos..pos, std::iter::repeat_n(c, n));
    Ok(())
}

/// `rStr.erase(nPos, nLen)` (`nLen` clipped to the end, `None` = `npos`).
pub(crate) fn erase(s: &mut WStr, pos: usize, len: Option<usize>) -> R<()> {
    if pos > s.len() {
        return Err(Thrown);
    }
    let end = match len {
        Some(n) => pos.saturating_add(n).min(s.len()),
        None => s.len(),
    };
    s.drain(pos..end);
    Ok(())
}

/// `rStr.substr(nPos, nLen)` (`None` = `npos`).
pub(crate) fn substr(s: &[char], pos: usize, len: Option<usize>) -> R<WStr> {
    if pos > s.len() {
        return Err(Thrown);
    }
    let end = match len {
        Some(n) => pos.saturating_add(n).min(s.len()),
        None => s.len(),
    };
    Ok(s[pos..end].to_vec())
}

/// `rStr.find(rWhat, nPos)`.
pub(crate) fn find(s: &[char], what: &[char], from: usize) -> Option<usize> {
    if from > s.len() {
        return None;
    }
    if what.is_empty() {
        return Some(from);
    }
    if what.len() > s.len() {
        return None;
    }
    (from..=s.len() - what.len()).find(|&i| s[i..i + what.len()] == *what)
}

/// `rStr.find(c)`.
pub(crate) fn find_char(s: &[char], c: char) -> Option<usize> {
    s.iter().position(|&x| x == c)
}

/// `rStr.find(rWhat) == 0`: whether `s` starts with `what` (always true for an empty `what`).
pub(crate) fn starts_with(s: &[char], what: &[char]) -> bool {
    s.starts_with(what)
}

/// A `uint16_t` position as the C++ stores the result of `find`: `STRING_NOTFOUND` (0xFFFF) for npos.
pub(crate) fn pos16(p: Option<usize>) -> usize {
    match p {
        Some(p) => p & 0xFFFF,
        None => 0xFFFF,
    }
}

/// `STRING_NOTFOUND`.
pub(crate) const STRING_NOTFOUND: usize = 0xFFFF;

/// `ConvertToUpper(A)`: `std::transform(..., ::toupper)` in the "C" locale.
pub(crate) fn to_upper(s: &mut [char]) {
    for c in s.iter_mut() {
        *c = c.to_ascii_uppercase();
    }
}

/// [`to_upper`] on a copy.
pub(crate) fn upper(s: &[char]) -> WStr {
    let mut s = s.to_vec();
    to_upper(&mut s);
    s
}

/// `EraseAllChars(A, B)`.
pub(crate) fn erase_all_chars(s: &mut WStr, c: char) {
    s.retain(|&x| x != c);
}

/// `EraseTrailingChars(A, B)`: `A.erase(A.find_last_not_of(B) + 1, npos)`.
pub(crate) fn erase_trailing_chars(s: &mut WStr, c: char) {
    match s.iter().rposition(|&x| x != c) {
        Some(p) => s.truncate(p + 1),
        None => s.clear(),
    }
}

/// `EraseLeadingChars(A, B)`: `A.erase(0, std::min(A.find_first_not_of(B), A.size() - 1))`, which always keeps
/// the last character.
pub(crate) fn erase_leading_chars(s: &mut WStr, c: char) {
    if s.is_empty() {
        return;
    }
    let first = s.iter().position(|&x| x != c).unwrap_or(usize::MAX);
    let n = first.min(s.len() - 1);
    s.drain(..n);
}

/// `std::stoi` of a string of ASCII digits (as the scanners only ever pass): `Thrown` when empty or past `INT_MAX`.
pub(crate) fn stoi(s: &[char]) -> R<i32> {
    // std::stoi skips leading white space and takes an optional sign; the callers only pass digit strings
    let mut i = 0;
    while i < s.len() && matches!(s[i], ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r') {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == '+' || s[i] == '-') {
        neg = s[i] == '-';
        i += 1;
    }
    let start = i;
    let mut v: i64 = 0;
    while i < s.len() && s[i].is_ascii_digit() {
        v = v * 10 + i64::from(s[i] as u8 - b'0');
        if v > i64::from(i32::MAX) + 1 {
            return Err(Thrown);
        }
        i += 1;
    }
    if i == start {
        return Err(Thrown);
    }
    let v = if neg { -v } else { v };
    i32::try_from(v).map_err(|_| Thrown)
}

/// `std::to_wstring(n)`.
pub(crate) fn to_wstring(n: i64) -> WStr {
    n.to_string().chars().collect()
}

/// C++ `(long)d` as compiled for x86-64: NaN and out-of-range values give `LONG_MIN`.
pub(crate) fn f2i64(d: f64) -> i64 {
    const TWO63: f64 = 9_223_372_036_854_775_808.0;
    // 2^63 = 9_223_372_036_854_775_808
    if d.is_nan() || !(-TWO63..TWO63).contains(&d) {
        i64::MIN
    } else {
        d as i64
    }
}

/// C++ `(int)d` as compiled for x86-64: NaN and out-of-range values give `INT_MIN`.
pub(crate) fn f2i32(d: f64) -> i32 {
    if d.is_nan() || d >= 2_147_483_648.0 || d <= -2_147_483_649.0 {
        i32::MIN
    } else {
        d as i32
    }
}

/// C++ `(unsigned long)d` as compiled for x86-64 by gcc.
pub(crate) fn f2u64(d: f64) -> u64 {
    const TWO63: f64 = 9_223_372_036_854_775_808.0;
    if !d.is_nan() && d >= TWO63 {
        (f2i64(d - TWO63) as u64) ^ 0x8000_0000_0000_0000
    } else {
        f2i64(d) as u64
    }
}
