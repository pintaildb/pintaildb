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

// Ported from pintaildb-excel src/excel/numformat/nf_zformat.cpp (the "zformat.cxx" part) and include/nf_zformat.h
// @ 253b166: `SvNumberformat`, which parses a format code into up to four subformats and formats a number with it.
//
// Only what `GetNumberFormatString` reaches is ported: the constructor (`InitFormat`) and
// `GetOutputString(double, std::string&)`. `bStandard` and `bStarFlag` are always false there, the NatNum
// transliteration is a no-op in the C++, and colours are parsed but never looked up. The calendar the C++ keeps in
// `LocaleData` is set from scratch by every date output, so it is a local value here.
//
// Where the C++ writes `doubleToString` digits into a fixed 256-character buffer and overruns it (a format with
// hundreds of decimals, or a huge number with decimals), the string here just grows. The Farey-series search for
// fractions gives up (as a throw) after 2^24 steps, where the C++ can spin for a very long time on a NaN.

use super::calendar::{Calendar, DateTime, DigitGroupingIterator, display_code, field};
use super::locale::LocaleData;
use super::rtl_math::{StringFormat, double_to_ustring, math_round};
use super::scan::ImpSvNumberInputScan;
use super::zforscan::{
    FLAG_STANDARD_IN_FORMAT, ImpSvNumberformatInfo, ImpSvNumberformatScan, NF_KEY_AAA, NF_KEY_AAAA, NF_KEY_AMPM,
    NF_KEY_AP, NF_KEY_CCC, NF_KEY_D, NF_KEY_DD, NF_KEY_DDD, NF_KEY_DDDD, NF_KEY_EC, NF_KEY_EEC, NF_KEY_G,
    NF_KEY_GENERAL, NF_KEY_GG, NF_KEY_GGG, NF_KEY_H, NF_KEY_HH, NF_KEY_M, NF_KEY_MI, NF_KEY_MM, NF_KEY_MMI, NF_KEY_MMM,
    NF_KEY_MMMM, NF_KEY_MMMMM, NF_KEY_NN, NF_KEY_NNN, NF_KEY_NNNN, NF_KEY_Q, NF_KEY_QQ, NF_KEY_R, NF_KEY_RR, NF_KEY_S,
    NF_KEY_SS, NF_KEY_WW, NF_KEY_YY, NF_KEY_YYYY, NF_SYMBOLTYPE_BLANK, NF_SYMBOLTYPE_CALENDAR, NF_SYMBOLTYPE_CURRENCY,
    NF_SYMBOLTYPE_DATESEP, NF_SYMBOLTYPE_DECSEP, NF_SYMBOLTYPE_DIGIT, NF_SYMBOLTYPE_EXP, NF_SYMBOLTYPE_FRAC,
    NF_SYMBOLTYPE_FRACBLANK, NF_SYMBOLTYPE_PERCENT, NF_SYMBOLTYPE_STAR, NF_SYMBOLTYPE_STRING, NF_SYMBOLTYPE_THSEP,
    NF_SYMBOLTYPE_TIME100SECSEP, NF_SYMBOLTYPE_TIMESEP,
};
use super::{
    R, STRING_NOTFOUND, Thrown, WStr, at, at_i, erase, erase_all_chars, erase_leading_chars, erase_trailing_chars,
    f2u64, find_char, insert, insert_n, pos16, stoi, substr, to_wstring, upper,
};

// NUMBERFORMAT_* (`css::util::NumberFormat`)
pub(crate) const NUMBERFORMAT_DEFINED: i16 = 1;
pub(crate) const NUMBERFORMAT_DATE: i16 = 2;
pub(crate) const NUMBERFORMAT_TIME: i16 = 4;
pub(crate) const NUMBERFORMAT_DATETIME: i16 = 6;
pub(crate) const NUMBERFORMAT_CURRENCY: i16 = 8;
pub(crate) const NUMBERFORMAT_NUMBER: i16 = 0x10;
pub(crate) const NUMBERFORMAT_SCIENTIFIC: i16 = 0x20;
pub(crate) const NUMBERFORMAT_FRACTION: i16 = 0x40;
pub(crate) const NUMBERFORMAT_PERCENT: i16 = 0x80;
pub(crate) const NUMBERFORMAT_TEXT: i16 = 0x100;
pub(crate) const NUMBERFORMAT_LOGICAL: i16 = 0x400;
pub(crate) const NUMBERFORMAT_UNDEFINED: i16 = 0x800;

// SvNumberformatLimitOps
const NUMBERFORMAT_OP_NO: i16 = 0;
const NUMBERFORMAT_OP_EQ: i16 = 1;
const NUMBERFORMAT_OP_NE: i16 = 2;
const NUMBERFORMAT_OP_LT: i16 = 3;
const NUMBERFORMAT_OP_LE: i16 = 4;
const NUMBERFORMAT_OP_GT: i16 = 5;
const NUMBERFORMAT_OP_GE: i16 = 6;

// BracketFormatSymbolType (the DBNUM and NATNUM types are never produced)
const BRACKET_SYMBOLTYPE_FORMAT: i16 = -1;
const BRACKET_SYMBOLTYPE_COLOR: i16 = -2;
const BRACKET_SYMBOLTYPE_ERROR: i16 = -3;
const BRACKET_SYMBOLTYPE_LOCALE: i16 = -13;

const UPPER_PRECISION: u16 = 300;
const D_MAX_U_LONG: f64 = 4_294_967_295.0;
const MAX_FRACTION_PREC: u16 = 3;
const D_EPS: f64 = 1.0E-2;
const D_MAX_D_BY_100: f64 = 1.7E306;
const D_MIN_M_BY_1000: f64 = 2.3E-305;

/// The step limit of the Farey-series search (see the module comment).
const FAREY_STEP_LIMIT: u32 = 1 << 24;

/// `lcl_SvNumberformat_IsBracketedPrefix`.
fn is_bracketed_prefix(symbol_type: i16) -> bool {
    // conditions, the colour, DBNUM1..9, the locale and NATNUM0..19
    symbol_type > 0 || symbol_type == BRACKET_SYMBOLTYPE_COLOR || (-33..=-4).contains(&symbol_type)
}

/// `ScanState` of `ImpNextSymbol`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Stop,
    Start,
    GetCon,
    GetString,
    GetPrefix,
    GetTime,
    GetBracketed,
}

/// `IsSingleSymbol`.
fn is_single_symbol(s: &[char], mut pos: usize) -> R<bool> {
    let mut ret = false;
    while pos > 0 {
        let c = at(s, pos)?;
        if c == '*' || c == '\\' || c == '_' {
            ret = !ret;
            pos -= 1;
        } else {
            return Ok(ret);
        }
    }
    Ok(ret)
}

/// `SvNumberformat::IsInQuote`.
fn is_in_quote(s: &[char], pos: usize, quote: char, esc_in: char, esc_out: char) -> bool {
    if pos >= s.len() {
        return false;
    }
    let mut quoted = false;
    for p in 0..=pos {
        if s[p] == quote {
            if p == 0 {
                quoted = true;
            } else if quoted {
                if s[p - 1] != esc_in {
                    quoted = false;
                }
            } else if s[p - 1] != esc_out {
                quoted = true;
            }
        }
    }
    quoted
}

/// `SvNumberformat::GetQuoteEnd`.
pub(crate) fn get_quote_end(s: &[char], pos: usize, quote: char, esc_in: char, esc_out: char) -> usize {
    if pos >= s.len() {
        return STRING_NOTFOUND;
    }
    if !is_in_quote(s, pos, quote, esc_in, esc_out) {
        if s[pos] == quote {
            return pos; // closing quote
        }
        return STRING_NOTFOUND;
    }
    for p in pos..s.len() {
        if s[p] == quote && p > 0 && s[p - 1] != esc_in {
            return p;
        }
    }
    s.len() // String end
}

/// `SvNumberformat::ImpGetNumber`: the condition value up to ']', with blanks deleted from `s`.
fn imp_get_number(s: &mut WStr, pos: &mut usize, symbol: &mut WStr) -> R<usize> {
    let start = *pos;
    symbol.clear();
    while *pos < s.len() {
        let c = at(s, *pos)?;
        if c == ']' {
            break;
        }
        if c == ' ' {
            // delete spaces
            erase(s, *pos, Some(1))?;
        } else {
            *pos += 1;
            symbol.push(c);
        }
    }
    Ok(*pos - start)
}

/// `SvNumberformat::InsertBlanks`: the room `c` takes, as blanks; returns the position after them.
fn insert_blanks(r: &mut WStr, mut pos: usize, c: char) -> R<usize> {
    // `c` is a `wchar_t`; a byte >= 0x80 of the format code was a negative `char` there
    let cv: i64 = if (c as u32) >= 0xF_0000 {
        i64::from((c as u32 - 0xF_0000) as u8 as i8)
    } else {
        i64::from(c as u32)
    };
    if cv >= 32 {
        let n = if cv <= 127 { 1 } else { 2 }; // Default for characters > 128 (HACK!)
        for _ in 0..n {
            insert(r, pos, &[' '])?;
            pos += 1;
        }
    }
    Ok(pos)
}

/// `GetPrecExp`.
fn get_prec_exp(mut abs_val: f64) -> i64 {
    if !(1e-7..=1e7).contains(&abs_val) {
        // the gap, whether it's faster or not, is between 1e6 and 1e7
        super::f2i64(abs_val.log10().floor()).wrapping_add(1)
    } else {
        let mut prec_exp = 1;
        while abs_val < 1.0 {
            abs_val *= 10.0;
            prec_exp -= 1;
        }
        while abs_val >= 10.0 {
            abs_val /= 10.0;
            prec_exp += 1;
        }
        prec_exp
    }
}

/// `SvNumberformat::ImpGGT`: the greatest common divisor.
fn imp_ggt(mut x: u64, mut y: u64) -> u64 {
    if y == 0 {
        x
    } else {
        let mut z = x % y;
        while z != 0 {
            x = y;
            y = z;
            z = x % y;
        }
        y
    }
}

/// `SvNumberformat::ImpGGTRound`.
fn imp_ggt_round(mut x: u64, mut y: u64) -> u64 {
    if y == 0 {
        x
    } else {
        let mut z = x % y;
        while z as f64 / y as f64 > D_EPS {
            x = y;
            y = z;
            z = x % y;
        }
        y
    }
}

/// `x / y` on `sal_uLong`; a division by zero (a crash in the C++) is a throw.
fn udiv(x: u64, y: u64) -> R<u64> {
    x.checked_div(y).ok_or(Thrown)
}

/// `swprintf(aBuf, ..., L"%.f", fNum)`.
fn printf_f0(v: f64) -> WStr {
    if v.is_nan() {
        return super::w(if v.is_sign_negative() { "-nan" } else { "nan" });
    }
    if v.is_infinite() {
        return super::w(if v < 0.0 { "-inf" } else { "inf" });
    }
    super::w(&format!("{v:.0}"))
}

/// `SvNumberformat::ImpGetNatNumString` (the transliteration is a no-op).
fn imp_get_nat_num_string(val: i32, min_digits: u16) -> WStr {
    if min_digits != 0 {
        if min_digits == 2 {
            // speed up the most common case
            if (0..10).contains(&val) {
                super::w(&format!("0{val}"))
            } else {
                to_wstring(i64::from(val))
            }
        } else {
            let val_str = to_wstring(i64::from(val));
            if val_str.len() >= usize::from(min_digits) {
                val_str
            } else {
                let mut s = vec!['0'; usize::from(min_digits) - val_str.len()];
                s.extend(val_str);
                s
            }
        }
    } else {
        to_wstring(i64::from(val))
    }
}

/// `SvNumberformat::ImpIntToString` (NatNum is never set).
fn imp_int_to_string(val: i32, min_digits: u16) -> WStr {
    if min_digits != 0 {
        return imp_get_nat_num_string(val, min_digits);
    }
    to_wstring(i64::from(val))
}

/// `SvNumberformat::ImpCheckCondition`.
fn imp_check_condition(number: f64, limit: f64, op: i16) -> i16 {
    match op {
        NUMBERFORMAT_OP_NO => -1,
        NUMBERFORMAT_OP_EQ => i16::from(number == limit),
        NUMBERFORMAT_OP_NE => i16::from(number != limit),
        NUMBERFORMAT_OP_LT => i16::from(number < limit),
        NUMBERFORMAT_OP_LE => i16::from(number <= limit),
        NUMBERFORMAT_OP_GT => i16::from(number > limit),
        NUMBERFORMAT_OP_GE => i16::from(number >= limit),
        _ => -1,
    }
}

/// `SvNumberformat`.
pub(crate) struct SvNumberformat<'a> {
    formatter: &'a LocaleData,
    scan: ImpSvNumberformatScan<'a>,
    num_for: [ImpSvNumberformatInfo; 4],
    e_type: i16,
    limit1: f64,
    limit2: f64,
    op1: i16,
    op2: i16,
    #[allow(dead_code)]
    format_string: WStr,
}

impl<'a> SvNumberformat<'a> {
    /// `SvNumberformat::SvNumberformat` / `InitFormat`. The error position the C++ stores in `nCheckPos` is not
    /// used by `GetNumberFormatString`, so it is not returned.
    pub fn new(string: &mut WStr, formatter: &'a LocaleData, isc: &mut ImpSvNumberInputScan<'_>) -> R<Self> {
        let mut f = SvNumberformat {
            formatter,
            scan: ImpSvNumberformatScan::new(formatter),
            num_for: [
                ImpSvNumberformatInfo::new(),
                ImpSvNumberformatInfo::new(),
                ImpSvNumberformatInfo::new(),
                ImpSvNumberformatInfo::new(),
            ],
            e_type: NUMBERFORMAT_DEFINED,
            limit1: 0.0,
            limit2: 0.0,
            op1: NUMBERFORMAT_OP_NO,
            op2: NUMBERFORMAT_OP_NO,
            format_string: WStr::new(),
        };
        f.init_format(string, isc)?;
        Ok(f)
    }

    fn n_anz(&self, ix: usize) -> usize {
        self.num_for[ix].type_array.len()
    }

    /// `SvNumberformat::InitFormat`.
    fn init_format(&mut self, r: &mut WStr, isc: &mut ImpSvNumberInputScan<'_>) -> R<()> {
        let mut cancel = false;
        let mut condition = false;
        let mut symbol_type: i16;
        let mut pos: usize = 0;
        let mut pos_old: usize;
        let mut check_pos: usize = 0;

        // Split into 4 sub formats
        let mut index: usize = 0;
        while index < 4 && !cancel {
            let mut s = WStr::new();
            pos_old = pos; // Start position of substring
            // first get bracketed prefixes; e.g. conditions, color
            loop {
                symbol_type = self.imp_next_symbol(r, &mut pos, &mut s)?;
                if symbol_type > 0 {
                    // condition
                    if index == 0 && !condition {
                        condition = true;
                        self.op1 = symbol_type;
                    } else if index == 1 && condition {
                        self.op2 = symbol_type;
                    } else {
                        // error
                        cancel = true; // break for
                        check_pos = pos_old;
                    }
                    if !cancel {
                        let mut number = 0.0;
                        let anz_chars = imp_get_number(r, &mut pos, &mut s)?;
                        if anz_chars > 0 {
                            let mut f_type = NUMBERFORMAT_UNDEFINED;
                            if !isc.is_number_format(&s, &mut f_type, &mut number)?
                                || (f_type != NUMBERFORMAT_NUMBER && f_type != NUMBERFORMAT_SCIENTIFIC)
                            {
                                number = 0.0;
                                pos -= anz_chars;
                                erase(r, pos, Some(anz_chars))?;
                                insert(r, pos, &['0'])?;
                                pos += 1;
                            }
                        } else {
                            number = 0.0;
                            insert(r, pos, &['0'])?;
                            pos += 1;
                        }
                        if index == 0 {
                            self.limit1 = number;
                        } else {
                            self.limit2 = number;
                        }
                        if at(r, pos)? == ']' {
                            pos += 1;
                        } else {
                            cancel = true; // break for
                            check_pos = pos;
                        }
                    }
                    pos_old = pos; // position before string
                } else if is_bracketed_prefix(symbol_type) && !cancel {
                    erase(r, pos_old, Some(pos - pos_old))?;
                    insert(r, pos_old, &s)?;
                    pos = pos_old + s.len();
                    insert(r, pos, &[']'])?;
                    insert(r, pos_old, &['['])?;
                    pos += 2;
                    pos_old = pos; // position before string
                }
                if cancel || !is_bracketed_prefix(symbol_type) {
                    break;
                }
            }

            // The remaining format code string
            if !cancel {
                if symbol_type == BRACKET_SYMBOLTYPE_FORMAT {
                    if index == 1 && self.op1 == NUMBERFORMAT_OP_NO {
                        self.op1 = NUMBERFORMAT_OP_GT; // undefined condition, default: > 0
                    } else if index == 2 && self.op2 == NUMBERFORMAT_OP_NO {
                        self.op2 = NUMBERFORMAT_OP_LT; // undefined condition, default: < 0
                    }
                    if s.is_empty() {
                        // empty sub format
                    } else {
                        let mut str_pos = self.scan.scan_format(&mut s)?;
                        let anz = self.scan.anz_res_strings();
                        if anz == 0 {
                            // error
                            str_pos = 1;
                        }
                        if str_pos == 0 {
                            // ok
                            erase(r, pos_old, Some(pos - pos_old))?;
                            insert(r, pos_old, &s)?;
                            pos = pos_old + s.len();
                            if pos < r.len() {
                                insert(r, pos, &[';'])?;
                                pos += 1;
                            }
                            self.num_for[index].enlarge(anz);
                            self.scan.copy_info(&mut self.num_for[index], anz);
                            // type check
                            if index == 0 {
                                self.e_type = self.num_for[index].scanned_type;
                            } else if index == 3 {
                                self.num_for[index].scanned_type = NUMBERFORMAT_TEXT;
                            } else if self.num_for[index].scanned_type != self.e_type {
                                self.e_type = NUMBERFORMAT_DEFINED;
                            }
                        } else {
                            check_pos = (pos_old + str_pos) & 0xFFFF; // error in string
                            cancel = true; // break for
                        }
                    }
                } else if symbol_type == BRACKET_SYMBOLTYPE_ERROR {
                    check_pos = pos_old;
                    cancel = true;
                } else if is_bracketed_prefix(symbol_type) {
                    check_pos = pos_old + 1; // error, prefix in string
                    cancel = true; // break for
                }
            }
            if cancel && check_pos == 0 {
                check_pos = 1; // nCheckPos is used as an error condition
            }
            if r.len() == pos {
                if index == 2 && symbol_type == BRACKET_SYMBOLTYPE_FORMAT && at_i(r, pos as i64 - 1)? == ';' {
                    // #83510# A 4th subformat explicitly specified to be empty hides any text. Need the type here
                    // for HasTextFormat()
                    self.num_for[3].scanned_type = NUMBERFORMAT_TEXT;
                }
                cancel = true;
            }
            index += 1;
        }

        if condition && check_pos == 0 {
            let last = |r: &WStr| at_i(r, r.len() as i64 - 1);
            if index == 1 && self.n_anz(0) == 0 && last(r)? != ';' {
                // No format code => GENERAL   but not if specified empty
                let mut add = self.scan.standard_name().clone();
                if self.scan.scan_format(&mut add)? == 0 {
                    let anz = self.scan.anz_res_strings();
                    if anz != 0 {
                        self.num_for[0].enlarge(anz);
                        self.scan.copy_info(&mut self.num_for[0], anz);
                        r.extend(add);
                    }
                }
            } else if index == 1
                && self.n_anz(index) == 0
                && last(r)? != ';'
                && (self.n_anz(0) > 1 || (self.n_anz(0) == 1 && self.num_for[0].type_array[0] != NF_KEY_GENERAL))
            {
                // No trailing second subformat => GENERAL   but not if specified empty and not if first subformat
                // is GENERAL
                let mut add = self.scan.standard_name().clone();
                if self.scan.scan_format(&mut add)? == 0 {
                    let anz = self.scan.anz_res_strings();
                    if anz != 0 {
                        self.num_for[index].enlarge(anz);
                        self.scan.copy_info(&mut self.num_for[index], anz);
                        r.push(';');
                        r.extend(add);
                    }
                }
            } else if index == 2 && self.n_anz(index) == 0 && last(r)? != ';' && self.op2 != NUMBERFORMAT_OP_NO {
                // No trailing third subformat => GENERAL   but not if specified empty
                let mut add = self.scan.standard_name().clone();
                if self.scan.scan_format(&mut add)? == 0 {
                    let anz = self.scan.anz_res_strings();
                    if anz != 0 {
                        self.num_for[index].enlarge(anz);
                        self.scan.copy_info(&mut self.num_for[index], anz);
                        r.push(';');
                        r.extend(add);
                    }
                }
            }
        }
        self.format_string = r.clone();
        // (the scanner never finds a comment, so `SetComment` is never called)
        if self.n_anz(2) == 0 // no 3rd substring
            && self.op1 == NUMBERFORMAT_OP_GT
            && self.op2 == NUMBERFORMAT_OP_NO
            && self.limit1 == 0.0
            && self.limit2 == 0.0
        {
            self.op1 = NUMBERFORMAT_OP_GE; // 0 to the first format
        }
        Ok(())
    }

    /// `SvNumberformat::ImpNextSymbol`: the next bracketed prefix or subformat of `r` from `pos`.
    fn imp_next_symbol(&self, r: &mut WStr, pos: &mut usize, symbol: &mut WStr) -> R<i16> {
        let mut symbol_type = BRACKET_SYMBOLTYPE_FORMAT;
        let mut letter = ' '; // intermediate result
        let mut state = ScanState::Start;
        symbol.clear();
        let keywords = self.scan.keywords();
        let key_h = at(&keywords[NF_KEY_H as usize], 0)?;
        let key_mi = at(&keywords[NF_KEY_MI as usize], 0)?;
        let key_s = at(&keywords[NF_KEY_S as usize], 0)?;
        while *pos < r.len() && state != ScanState::Stop {
            let token = at(r, *pos)?;
            *pos += 1;
            match state {
                ScanState::Start => {
                    if token == '[' {
                        state = ScanState::GetBracketed;
                        symbol.push(token);
                    } else if token == ';' {
                        state = ScanState::GetString;
                        *pos -= 1;
                        symbol_type = BRACKET_SYMBOLTYPE_FORMAT;
                    } else if token == ']' {
                        state = ScanState::Stop;
                        symbol_type = BRACKET_SYMBOLTYPE_ERROR;
                    } else if token == ' ' {
                        // Skip Blanks
                        erase(r, *pos - 1, Some(1))?;
                        *pos -= 1;
                    } else {
                        symbol.push(token);
                        state = ScanState::GetString;
                        symbol_type = BRACKET_SYMBOLTYPE_FORMAT;
                    }
                }
                ScanState::GetBracketed => match token {
                    '<' | '>' | '=' => {
                        erase_all_chars(symbol, '[');
                        symbol.push(token);
                        letter = token;
                        state = ScanState::GetCon;
                        symbol_type = match token {
                            '<' => NUMBERFORMAT_OP_LT,
                            '>' => NUMBERFORMAT_OP_GT,
                            _ => NUMBERFORMAT_OP_EQ,
                        };
                    }
                    ' ' => {
                        erase(r, *pos - 1, Some(1))?;
                        *pos -= 1;
                    }
                    '$' => {
                        if at(r, *pos)? == '-' {
                            // [$-xxx] locale
                            erase_all_chars(symbol, '[');
                            symbol_type = BRACKET_SYMBOLTYPE_LOCALE;
                            state = ScanState::GetPrefix;
                        } else {
                            // currency as of SV_NUMBERFORMATTER_VERSION_NEW_CURR
                            symbol_type = BRACKET_SYMBOLTYPE_FORMAT;
                            state = ScanState::GetString;
                        }
                        symbol.push(token);
                    }
                    '~' => {
                        // calendarID as of SV_NUMBERFORMATTER_VERSION_CALENDAR
                        symbol_type = BRACKET_SYMBOLTYPE_FORMAT;
                        symbol.push(token);
                        state = ScanState::GetString;
                    }
                    _ => {
                        let upper_nat_num = upper(&substr(r, *pos - 1, Some(6))?);
                        let c_upper = at(&upper_nat_num, 0)?;
                        if c_upper == key_h || c_upper == key_mi || c_upper == key_s {
                            symbol.push(token);
                            state = ScanState::GetTime;
                            letter = token;
                        } else {
                            erase_all_chars(symbol, '[');
                            symbol.push(token);
                            symbol_type = BRACKET_SYMBOLTYPE_COLOR;
                            state = ScanState::GetPrefix;
                        }
                    }
                },
                ScanState::GetString => {
                    if token == ';' && *pos >= 2 && !is_single_symbol(r, *pos - 2)? {
                        state = ScanState::Stop;
                    } else {
                        symbol.push(token);
                    }
                }
                ScanState::GetTime => {
                    if token == ']' {
                        symbol.push(token);
                        state = ScanState::GetString;
                        symbol_type = BRACKET_SYMBOLTYPE_FORMAT;
                    } else {
                        let c_upper = at(r, *pos - 1)?.to_ascii_uppercase();
                        if c_upper == key_h || c_upper == key_mi || c_upper == key_s {
                            if letter == token {
                                symbol.push(token);
                                letter = ' ';
                            } else {
                                erase_all_chars(symbol, '[');
                                symbol.push(token);
                                state = ScanState::GetPrefix;
                            }
                        } else {
                            erase_all_chars(symbol, '[');
                            symbol.push(token);
                            symbol_type = BRACKET_SYMBOLTYPE_COLOR;
                            state = ScanState::GetPrefix;
                        }
                    }
                }
                ScanState::GetCon => match token {
                    '<' => {
                        state = ScanState::Stop;
                        symbol_type = BRACKET_SYMBOLTYPE_ERROR;
                    }
                    '>' => {
                        if letter == '<' {
                            symbol.push(token);
                            letter = ' ';
                            state = ScanState::Stop;
                            symbol_type = NUMBERFORMAT_OP_NE;
                        } else {
                            state = ScanState::Stop;
                            symbol_type = BRACKET_SYMBOLTYPE_ERROR;
                        }
                    }
                    '=' => {
                        if letter == '<' {
                            symbol.push(token);
                            letter = ' ';
                            symbol_type = NUMBERFORMAT_OP_LE;
                        } else if letter == '>' {
                            symbol.push(token);
                            letter = ' ';
                            symbol_type = NUMBERFORMAT_OP_GE;
                        } else {
                            state = ScanState::Stop;
                            symbol_type = BRACKET_SYMBOLTYPE_ERROR;
                        }
                    }
                    ' ' => {
                        erase(r, *pos - 1, Some(1))?;
                        *pos -= 1;
                    }
                    _ => {
                        state = ScanState::Stop;
                        *pos -= 1;
                    }
                },
                ScanState::GetPrefix => {
                    if token == ']' {
                        state = ScanState::Stop;
                    } else {
                        symbol.push(token);
                    }
                }
                ScanState::Stop => {}
            }
        }
        Ok(symbol_type)
    }

    /// `SvNumberformat::IsNegativeRealNegative`.
    fn is_negative_real_negative(&self) -> bool {
        self.limit1 == 0.0
            && self.limit2 == 0.0
            && ((self.op1 == NUMBERFORMAT_OP_GE && self.op2 == NUMBERFORMAT_OP_NO)
                || (self.op1 == NUMBERFORMAT_OP_GT && self.op2 == NUMBERFORMAT_OP_LT)
                || (self.op1 == NUMBERFORMAT_OP_NO && self.op2 == NUMBERFORMAT_OP_NO))
    }

    /// `SvNumberformat::IsNegativeRealNegative2`.
    #[allow(clippy::nonminimal_bool)] // as the C++ spells it out
    fn is_negative_real_negative2(&self) -> bool {
        self.limit1 == 0.0
            && self.limit2 == 0.0
            && ((self.op2 == NUMBERFORMAT_OP_GT && self.op1 == NUMBERFORMAT_OP_LT)
                || (self.op2 == NUMBERFORMAT_OP_EQ && self.op1 == NUMBERFORMAT_OP_LT)
                || (self.op2 == NUMBERFORMAT_OP_GE && self.op1 == NUMBERFORMAT_OP_LT)
                || (self.op2 == NUMBERFORMAT_OP_NO && self.op1 == NUMBERFORMAT_OP_LT)
                || (self.op2 == NUMBERFORMAT_OP_NO && self.op1 == NUMBERFORMAT_OP_LE)
                || (self.op2 == NUMBERFORMAT_OP_GT && self.op1 == NUMBERFORMAT_OP_LE))
    }

    fn dec_sep0(&self) -> R<char> {
        at(&self.formatter.decimal_sep, 0)
    }

    /// `SvNumberformat::ImpGetOutputStandard`.
    fn imp_get_output_standard(&self, number: f64) -> R<WStr> {
        let mut standard_prec = self.scan.standard_prec();
        if number.abs() > 1.0E15 {
            // #58531# war E16
            standard_prec = standard_prec.min(14); // limits to 14 decimals
            Ok(double_to_ustring(
                number,
                StringFormat::E,
                i32::from(standard_prec),
                self.dec_sep0()?,
                false,
            ))
        } else {
            self.imp_get_output_std_to_precision(number, standard_prec)
        }
    }

    /// `SvNumberformat::ImpGetOutputStdToPrecision`.
    fn imp_get_output_std_to_precision(&self, number: f64, precision: u16) -> R<WStr> {
        let precision = UPPER_PRECISION.min(precision);
        let mut out = double_to_ustring(number, StringFormat::F, i32::from(precision), self.dec_sep0()?, true);
        if at(&out, 0)? == '-' && out.iter().filter(|&&c| c == '0').count() == out.len() {
            erase_leading_chars(&mut out, '-'); // nicht -0
        }
        Ok(out)
    }

    /// `SvNumberformat::GetOutputString(double, String&, Color**)`: the formatted number and whether the C++
    /// returns true (which `GetNumberFormatString` turns into "").
    pub fn get_output_string(&self, mut number: f64) -> R<(bool, WStr)> {
        let mut res = false;
        let mut out = WStr::new();
        if self.e_type & NUMBERFORMAT_LOGICAL != 0 {
            let kw = self.scan.keywords();
            // `GetTrueString` / `GetFalseString`: the keywords NF_KEY_TRUE (31) and NF_KEY_FALSE (32)
            out = if number != 0.0 { kw[31].clone() } else { kw[32].clone() };
            return Ok((false, out));
        }
        if self.e_type & NUMBERFORMAT_TEXT != 0 {
            return Ok((false, self.imp_get_output_standard(number)?));
        }
        // (`bStandard` is always false)
        let check = imp_check_condition(number, self.limit1, self.op1);
        let ix: usize = if check == -1 || check == 1 {
            // nur 1 String oder True
            0
        } else {
            let check = imp_check_condition(number, self.limit2, self.op2);
            if check == -1 || check == 1 { 1 } else { 2 }
        };
        if ix == 1 && self.is_negative_real_negative() && number < 0.0 {
            // negatives Format, unsigned
            number = -number; // Eliminate signs
        }
        if ix == 0 && self.is_negative_real_negative2() && number < 0.0 {
            number = -number;
        }
        let info = &self.num_for[ix];
        let n_anz = info.type_array.len();
        if n_anz == 0 && info.scanned_type == NUMBERFORMAT_UNDEFINED {
            return Ok((false, out)); // leer => nichts
        } else if n_anz == 0 {
            // sonst Standard-Format
            return Ok((false, self.imp_get_output_standard(number)?));
        }
        match info.scanned_type {
            NUMBERFORMAT_TEXT | NUMBERFORMAT_DEFINED => {
                for i in 0..n_anz {
                    let sym = &info.str_array[i];
                    match info.type_array[i] {
                        NF_SYMBOLTYPE_STAR => {} // bStarFlag is false
                        NF_SYMBOLTYPE_BLANK => {
                            let n = out.len();
                            insert_blanks(&mut out, n, at(sym, 0)?)?;
                        }
                        NF_SYMBOLTYPE_STRING | NF_SYMBOLTYPE_CURRENCY => out.extend(sym.iter()),
                        NF_SYMBOLTYPE_THSEP if info.thousand == 0 => out.extend(sym.iter()),
                        _ => {}
                    }
                }
            }
            NUMBERFORMAT_DATE => {
                let (r, o) = self.imp_get_date_output(number, ix)?;
                res |= r;
                out = o;
            }
            NUMBERFORMAT_TIME => {
                let (r, o) = self.imp_get_time_output(number, ix)?;
                res |= r;
                out = o;
            }
            NUMBERFORMAT_DATETIME => {
                let (r, o) = self.imp_get_date_time_output(number, ix)?;
                res |= r;
                out = o;
            }
            NUMBERFORMAT_NUMBER | NUMBERFORMAT_PERCENT | NUMBERFORMAT_CURRENCY => {
                let (r, o) = self.imp_get_number_output(number, ix)?;
                res |= r;
                out = o;
            }
            NUMBERFORMAT_FRACTION => return self.fraction_output(number, ix),
            NUMBERFORMAT_SCIENTIFIC => return self.scientific_output(number, ix),
            _ => {}
        }
        Ok((res, out))
    }

    /// The `NUMBERFORMAT_FRACTION` case of `SvNumberformat::GetOutputString`.
    fn fraction_output(&self, mut number: f64, ix: usize) -> R<(bool, WStr)> {
        let mut res = false;
        let mut out = WStr::new();
        let info = &self.num_for[ix];
        let n_anz = info.type_array.len();
        let ty = |j: usize| info.type_array.get(j).copied().unwrap_or(0);
        let mut sign = false;
        if number < 0.0 {
            if ix == 0 {
                // not in rear Formats
                sign = true;
            }
            number = -number;
        }
        let mut num = number.floor(); // integer part
        number -= num; // decimal part
        if num > D_MAX_U_LONG || info.cnt_exp > 9 {
            // too large
            return Ok((false, self.scan.error_string().clone()));
        }
        if info.cnt_exp == 0 {
            return Ok((false, out));
        }
        let basis: u64 = f2u64(10f64.powf(f64::from(info.cnt_exp)).floor()).wrapping_sub(1); // 9, 99, 999 ,...
        let mut frac: u64;
        let mut div: u64;
        let mut steps: u32 = 0;
        let mut step = || -> R<()> {
            steps += 1;
            if steps > FAREY_STEP_LIMIT { Err(Thrown) } else { Ok(()) }
        };

        if info.exp_val == 0 {
            if info.cnt_exp <= MAX_FRACTION_PREC {
                let upper_half = if number > 0.5 {
                    number -= (number - 0.5) * 2.0;
                    true
                } else {
                    false
                };
                // Entry into Farey series
                let mut x0: u64 = f2u64((number * basis as f64).floor()); // z.B. 2/9 <= x < 3/9 => x0 = 2
                let mut y0: u64;
                let mut x1: u64;
                let mut y1: u64;
                if x0 == 0 {
                    y0 = 1;
                    x1 = 1;
                    y1 = basis;
                } else if x0 == basis.wrapping_sub(1) / 2 {
                    // (b-1)/2, 1/2 goes (nbase odd)
                    y0 = basis;
                    x1 = 1;
                    y1 = 2;
                } else if x0 == 1 {
                    y0 = basis; //  1/n; 1/(n-1)
                    x1 = 1;
                    y1 = basis.wrapping_sub(1);
                } else {
                    y0 = basis; // z.B. 2/9   2/8
                    x1 = x0;
                    y1 = basis.wrapping_sub(1);
                    let f_ug = x0 as f64 / y0 as f64;
                    let mut f_og = x1 as f64 / y1 as f64;
                    let mut ggt = imp_ggt(y0, x0); // x0/y0 short
                    x0 = udiv(x0, ggt)?;
                    y0 = udiv(y0, ggt)?; // boxing:
                    let mut x2: u64 = 0;
                    let mut y2: u64 = 0;
                    let mut stop = false;
                    while !stop {
                        let mut test = x1 as f64 / y1 as f64;
                        while !stop {
                            while test > f_og {
                                step()?;
                                x1 = x1.wrapping_sub(1);
                                test = x1 as f64 / y1 as f64;
                            }
                            while test < f_ug && y1 > 1 {
                                step()?;
                                y1 -= 1;
                                test = x1 as f64 / y1 as f64;
                            }
                            if test <= f_og {
                                f_og = test;
                                stop = true;
                            } else if y1 == 1 {
                                stop = true;
                            }
                            step()?;
                        } // of while
                        ggt = imp_ggt(y1, x1); // x1/y1 short
                        x2 = udiv(x1, ggt)?;
                        y2 = udiv(y1, ggt)?;
                        if x2.wrapping_mul(y0).wrapping_sub(x0.wrapping_mul(y2)) == 1 || y1 <= 1 {
                            // Test, ob x2/y2 next Farey number
                            stop = true;
                        } else {
                            y1 = y1.wrapping_sub(1);
                            stop = false;
                        }
                    } // of while
                    x1 = x2;
                    y1 = y2;
                } // of else
                let mut flow = x0 as f64 / y0 as f64;
                let mut fup = x1 as f64 / y1 as f64;
                while number > fup {
                    step()?;
                    let q = udiv(y0.wrapping_add(basis), y1)?;
                    let x2 = q.wrapping_mul(x1).wrapping_sub(x0); // next Farey number
                    let y2 = q.wrapping_mul(y1).wrapping_sub(y0);
                    x0 = x1;
                    y0 = y1;
                    x1 = x2;
                    y1 = y2;
                    flow = fup;
                    fup = x1 as f64 / y1 as f64;
                }
                if number - flow < fup - number {
                    frac = x0;
                    div = y0;
                } else {
                    frac = x1;
                    div = y1;
                }
                if upper_half {
                    // Original restaur.
                    if frac == 0 && div == 1 {
                        // 1/1
                        num += 1.0;
                    } else {
                        frac = div.wrapping_sub(frac);
                    }
                }
            } else {
                // big denominators: 0,1234->123/1000
                div = 10_000_000;
                frac = f2u64((0.5 + number * 10_000_000.0).floor());
                let mut ggt = imp_ggt(div, frac);
                if ggt > 1 {
                    div /= ggt;
                    frac /= ggt;
                }
                if div > basis {
                    ggt = imp_ggt_round(div, frac);
                    if ggt > 1 {
                        div /= ggt;
                        frac /= ggt;
                    }
                }
                if div > basis {
                    div = basis;
                    frac = f2u64((0.5 + number * 10f64.powf(f64::from(info.cnt_exp))).floor());
                    ggt = imp_ggt_round(div, frac);
                    if ggt > 1 {
                        div /= ggt;
                        frac /= ggt;
                    }
                }
            }
        } else {
            div = u64::from(info.exp_val);
            let temp_val = number * div as f64;
            frac = f2u64(temp_val.floor());
            if temp_val - frac as f64 >= 0.5 {
                frac = frac.wrapping_add(1);
            }
            if frac == div {
                num += 1.0;
                div = 1;
                frac = 0;
            }
        }

        let mut s: WStr;
        if info.cnt_pre == 0 {
            // spurious break
            let num1 = num * div as f64 + frac as f64;
            if num1 > D_MAX_U_LONG {
                return Ok((false, self.scan.error_string().clone()));
            }
            frac = f2u64(num1.floor());
            s = WStr::new();
        } else if num == 0.0 && frac != 0 {
            s = WStr::new();
        } else {
            s = printf_f0(num); // simple rounded integer (#100211# - checked)
        }
        let mut s_frac: WStr;
        let mut s_div: WStr;
        if info.cnt_pre > 0 && frac == 0 {
            s_frac = WStr::new();
            s_div = WStr::new();
        } else {
            s_frac = imp_int_to_string(frac as i32, 0);
            s_div = imp_int_to_string(div as i32, 0);
        }

        let mut j = n_anz - 1; // last symbol->backward.
        let mut k: usize = 0; // denominator:
        res |= self.imp_number_fill(&mut s_div, number, &mut k, &mut j, ix, NF_SYMBOLTYPE_FRAC)?;
        let mut cont = true;
        if ty(j) == NF_SYMBOLTYPE_FRAC {
            if info.cnt_pre > 0 && frac == 0 {
                insert_n(&mut s_div, 0, 1, ' ')?;
            } else {
                insert_n(&mut s_div, 0, 1, at(&info.str_array[j], 0)?)?;
            }
            if j != 0 {
                j -= 1;
            } else {
                cont = false;
            }
        }
        // next counter:
        if !cont {
            s_frac.clear();
        } else {
            res |= self.imp_number_fill(&mut s_frac, number, &mut k, &mut j, ix, NF_SYMBOLTYPE_FRACBLANK)?;
            if ty(j) == NF_SYMBOLTYPE_FRACBLANK {
                insert(&mut s_frac, 0, &info.str_array[j])?;
                if j != 0 {
                    j -= 1;
                } else {
                    cont = false;
                }
            }
        }
        // further main number
        if !cont {
            s.clear();
        } else {
            k = s.len(); // after last digit
            if k > 0 {
                res |= self.imp_number_fill_with_thousands(&mut s, number, k, j, ix, info.cnt_pre)?;
            }
        }
        if sign && !(frac == 0 && num == 0.0) {
            insert_n(&mut out, 0, 1, '-')?; // not -0
        }
        out.extend(s);
        out.extend(s_frac);
        out.extend(s_div);
        Ok((res, out))
    }

    /// The `NUMBERFORMAT_SCIENTIFIC` case of `SvNumberformat::GetOutputString`.
    fn scientific_output(&self, mut number: f64, ix: usize) -> R<(bool, WStr)> {
        let mut res = false;
        let info = &self.num_for[ix];
        let n_anz = info.type_array.len();
        let ty = |j: usize| info.type_array.get(j).copied().unwrap_or(0);
        let mut sign = false;
        if number < 0.0 {
            if ix == 0 {
                // not in rear Formaten
                sign = true;
            }
            number = -number;
        }
        let mut s = double_to_ustring(
            number,
            StringFormat::E,
            i32::from(info.cnt_pre) + i32::from(info.cnt_post) - 1,
            '.',
            false,
        );

        let mut exp_str = WStr::new();
        let mut exp_sign: i16 = 1;
        let ex_pos = pos16(find_char(&s, 'E'));
        if ex_pos != STRING_NOTFOUND {
            // split into mantisse and exponent and get rid of "E+" or "E-"
            let mut exp_start = ex_pos + 1;
            match at(&s, exp_start)? {
                '-' => {
                    exp_sign = -1;
                    exp_start += 1;
                }
                '+' => exp_start += 1,
                _ => {}
            }
            exp_str = substr(&s, exp_start, None)?; // part following the "E+"
            erase(&mut s, ex_pos, None)?;
            erase_all_chars(&mut s, '.'); // cut any decimal delimiter
            if info.cnt_pre != 1 {
                // rescale Exp
                let mut exp: i32 = stoi(&exp_str)?.wrapping_mul(i32::from(exp_sign));
                exp = exp.wrapping_sub(i32::from(info.cnt_pre) - 1);
                if exp < 0 {
                    exp_sign = -1;
                    exp = exp.wrapping_neg();
                } else {
                    exp_sign = 1;
                }
                exp_str = to_wstring(i64::from(exp));
            }
        }
        let mut j = n_anz - 1; // last symbol
        let mut k: usize = 0; // position in ExpStr
        res |= self.imp_number_fill(&mut exp_str, number, &mut k, &mut j, ix, NF_SYMBOLTYPE_EXP)?;

        let mut zeros = 0; // erase leading zeros
        while zeros < k && at(&exp_str, zeros)? == '0' {
            zeros += 1;
        }
        if zeros > 0 {
            erase(&mut exp_str, 0, Some(zeros))?;
        }

        let mut cont = true;
        if ty(j) == NF_SYMBOLTYPE_EXP {
            let r_str = &info.str_array[j];
            if exp_sign == -1 {
                insert_n(&mut exp_str, 0, 1, '-')?;
            } else if r_str.len() > 1 && at(r_str, 1)? == '+' {
                insert_n(&mut exp_str, 0, 1, '+')?;
            }
            insert_n(&mut exp_str, 0, 1, at(r_str, 0)?)?;
            if j != 0 {
                j -= 1;
            } else {
                cont = false;
            }
        }
        // further main number:
        if !cont {
            s.clear();
        } else {
            k = s.len(); // after last digit
            res |= self.imp_number_fill_with_thousands(
                &mut s,
                number,
                k,
                j,
                ix,
                info.cnt_pre.wrapping_add(info.cnt_post),
            )?;
        }
        if sign {
            insert_n(&mut s, 0, 1, '-')?;
        }
        s.extend(exp_str);
        Ok((res, s))
    }

    /// `(bInputLine, nCntPost)` of the time outputs: `GetStandardPrec() == 300` never holds here.
    fn time_cnt_post(&self, info: &ImpSvNumberformatInfo) -> (bool, u16) {
        if self.scan.standard_prec() == 300 && 0 < info.cnt_post && info.cnt_post < 7 {
            // round at 7 decimals (+5 of 86400 == 12 significant digits)
            (true, 7)
        } else {
            (false, info.cnt_post)
        }
    }

    /// The fraction of seconds as the time outputs print it.
    fn sec_string(
        time: f64,
        seconds: u64,
        input_line: bool,
        info: &ImpSvNumberformatInfo,
        cnt_post: &mut u16,
    ) -> R<WStr> {
        let mut sec_str = double_to_ustring(time - seconds as f64, StringFormat::F, i32::from(*cnt_post), '.', false);
        erase_leading_chars(&mut sec_str, '0');
        erase_leading_chars(&mut sec_str, '.');
        if input_line {
            erase_trailing_chars(&mut sec_str, '0');
            if sec_str.len() < usize::from(info.cnt_post) {
                let n = sec_str.len();
                insert_n(&mut sec_str, n, usize::from(info.cnt_post) - n, '0')?;
            }
            *cnt_post = sec_str.len() as u16;
        }
        Ok(sec_str)
    }

    /// Hours, minutes and seconds of `seconds` by the kind of `[]` format.
    fn hms(info: &ImpSvNumberformatInfo, seconds: u64) -> (u64, u64, u64) {
        if !info.b_thousand {
            // no [] Format
            ((seconds / 3600) % 24, (seconds % 3600) / 60, seconds % 60)
        } else if info.thousand == 3 {
            // [ss]
            (0, 0, seconds)
        } else if info.thousand == 2 {
            // [mm]:ss
            (0, seconds / 60, seconds % 60)
        } else if info.thousand == 1 {
            // [hh]:mm:ss
            (seconds / 3600, (seconds % 3600) / 60, seconds % 60)
        } else {
            // TODO  What should these be set to?
            (0, 0, 0)
        }
    }

    /// The AM/PM indicator, adjusting `hour`.
    fn am_pm(info: &ImpSvNumberformatInfo, hour: &mut u64) -> char {
        let mut c = ' '; // a or p
        if info.cnt_exp != 0 {
            // AM/PM
            if *hour == 0 {
                *hour = 12;
                c = 'a';
            } else if *hour < 12 {
                c = 'a';
            } else {
                c = 'p';
                if *hour > 12 {
                    *hour -= 12;
                }
            }
        }
        c
    }

    /// The output of one symbol of a time (or the time part of a date and time); `None` if not a time symbol.
    #[allow(clippy::too_many_arguments)]
    fn time_symbol(
        &self,
        info: &ImpSvNumberformatInfo,
        i: usize,
        out: &mut WStr,
        input_line: bool,
        cnt_post: u16,
        sec_str: &[char],
        sec_pos: &mut usize,
        (hour, min, sec, am_pm): (u64, u64, u64, char),
    ) -> R<bool> {
        let sym = &info.str_array[i];
        match info.type_array[i] {
            NF_SYMBOLTYPE_STAR => {} // bStarFlag is false
            NF_SYMBOLTYPE_BLANK => {
                let n = out.len();
                insert_blanks(out, n, at(sym, 0)?)?;
            }
            NF_SYMBOLTYPE_STRING
            | NF_SYMBOLTYPE_CURRENCY
            | NF_SYMBOLTYPE_DATESEP
            | NF_SYMBOLTYPE_TIMESEP
            | NF_SYMBOLTYPE_TIME100SECSEP => out.extend(sym.iter()),
            NF_SYMBOLTYPE_DIGIT => {
                let len: usize = if input_line
                    && i > 0
                    && (info.type_array[i - 1] == NF_SYMBOLTYPE_STRING
                        || info.type_array[i - 1] == NF_SYMBOLTYPE_TIME100SECSEP)
                {
                    usize::from(cnt_post)
                } else {
                    sym.len() & 0xFFFF
                };
                let mut j = 0;
                while j < len && *sec_pos < usize::from(cnt_post) {
                    out.push(at(sec_str, *sec_pos)?);
                    *sec_pos += 1;
                    j += 1;
                }
            }
            NF_KEY_AMPM => {
                // AM/PM
                if am_pm == 'a' {
                    out.extend(self.formatter.time_am.iter());
                } else {
                    out.extend(self.formatter.time_pm.iter());
                }
            }
            NF_KEY_AP => out.push(if am_pm == 'a' { 'a' } else { 'p' }), // A/P
            NF_KEY_MI => out.extend(imp_int_to_string(min as i32, 0)),   // M
            NF_KEY_MMI => out.extend(imp_int_to_string(min as i32, 2)),  // MM
            NF_KEY_H => out.extend(imp_int_to_string(hour as i32, 0)),   // H
            NF_KEY_HH => out.extend(imp_int_to_string(hour as i32, 2)),  // HH
            NF_KEY_S => out.extend(imp_int_to_string(sec as i32, 0)),    // S
            NF_KEY_SS => out.extend(imp_int_to_string(sec as i32, 2)),   // SS
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// `SvNumberformat::ImpGetTimeOutput`.
    fn imp_get_time_output(&self, mut number: f64, ix: usize) -> R<(bool, WStr)> {
        let mut out = WStr::new();
        let mut sign = false;
        if number < 0.0 {
            number = -number;
            if ix == 0 {
                sign = true;
            }
        }
        let info = &self.num_for[ix];
        if info.b_thousand {
            // []-Format
            if number > 1.0E10 {
                // too large
                return Ok((false, self.scan.error_string().clone()));
            }
        } else {
            number -= number.floor(); // otherwise cut off date
        }
        let (input_line, mut cnt_post) = self.time_cnt_post(info);
        if sign && !info.b_thousand {
            // no []-Format
            number = 1.0 - number; // "reciprocal"
        }
        let mut time = number * 86400.0;
        time = math_round(time, i32::from(cnt_post));
        if sign && time == 0.0 {
            sign = false; // not -00:00:00
        }
        if time.floor() > D_MAX_U_LONG {
            return Ok((false, self.scan.error_string().clone()));
        }
        let seconds = f2u64(time.floor());
        let sec_str = Self::sec_string(time, seconds, input_line, info, &mut cnt_post)?;
        let mut sec_pos = 0;
        let (mut hour, min, sec) = Self::hms(info, seconds);
        let am_pm = Self::am_pm(info, &mut hour);
        for i in 0..info.type_array.len() {
            self.time_symbol(
                info,
                i,
                &mut out,
                input_line,
                cnt_post,
                &sec_str,
                &mut sec_pos,
                (hour, min, sec, am_pm),
            )?;
        }
        if sign && info.b_thousand {
            insert(&mut out, 0, &['-'])?;
        }
        Ok((false, out))
    }

    /// The output of a date keyword (shared by `ImpGetDateOutput` and `ImpGetDateTimeOutput`); `None` if `key`
    /// is not one.
    fn date_symbol(&self, cal: &Calendar, key: i16) -> R<Option<WStr>> {
        use display_code::*;
        let loc = self.formatter;
        let d = |code| cal.get_display_string(loc, code);
        Ok(Some(match key {
            NF_KEY_M => d(SHORT_MONTH),                        // M
            NF_KEY_MM => d(LONG_MONTH),                        // MM
            NF_KEY_MMM => d(SHORT_MONTH_NAME),                 // MMM
            NF_KEY_MMMM => d(LONG_MONTH_NAME),                 // MMMM
            NF_KEY_MMMMM => vec![at(&d(LONG_MONTH_NAME), 0)?], // MMMMM
            NF_KEY_Q => d(SHORT_QUARTER),                      // Q
            NF_KEY_QQ => d(LONG_QUARTER),                      // QQ
            NF_KEY_D => d(SHORT_DAY),                          // D
            NF_KEY_DD => d(LONG_DAY),                          // DD
            NF_KEY_DDD => d(SHORT_DAY_NAME),                   // DDD
            NF_KEY_DDDD => d(LONG_DAY_NAME),                   // DDDD
            NF_KEY_YY => d(SHORT_YEAR),                        // YY
            NF_KEY_YYYY => d(LONG_YEAR),                       // YYYY
            NF_KEY_EC => d(SHORT_YEAR),                        // E
            NF_KEY_EEC | NF_KEY_R => d(LONG_YEAR),             // EE, R
            NF_KEY_NN | NF_KEY_AAA => d(SHORT_DAY_NAME),       // NN, AAA
            NF_KEY_NNN | NF_KEY_AAAA => d(LONG_DAY_NAME),      // NNN, AAAA
            NF_KEY_NNNN => {
                // NNNN
                let mut s = d(LONG_DAY_NAME);
                s.extend(loc.long_date_day_of_week_sep.iter());
                s
            }
            NF_KEY_WW => imp_int_to_string(i32::from(cal.get_value(field::WEEK_OF_YEAR)), 0), // WW
            NF_KEY_G => d(SHORT_ERA),                                                         // G (ImpAppendEraG)
            NF_KEY_GG => d(SHORT_ERA),                                                        // GG
            NF_KEY_GGG => d(LONG_ERA),                                                        // GGG
            NF_KEY_RR => d(LONG_YEAR_AND_ERA),                                                // RR => GGGEE
            _ => return Ok(None),
        }))
    }

    /// The calendar set to `number` days after the null date (`setLocalDateTime`).
    fn calendar_at(number: f64) -> R<Calendar> {
        let mut cal = Calendar::new();
        cal.set_local_date_time(number)?;
        Ok(cal)
    }

    /// `DateTime(*(rCal->GetNullDate())) - rCal->getEpochStart()`.
    fn null_date_diff() -> f64 {
        let cal = Calendar::new();
        DateTime::from_date(cal.null_date()).diff(&cal.epoch_start())
    }

    /// `SvNumberformat::ImpGetDateOutput`.
    fn imp_get_date_output(&self, mut number: f64, ix: usize) -> R<(bool, WStr)> {
        let mut out = WStr::new();
        number += Self::null_date_diff();
        let cal = Self::calendar_at(number)?;
        let info = &self.num_for[ix];
        for i in 0..info.type_array.len() {
            let sym = &info.str_array[i];
            match info.type_array[i] {
                NF_SYMBOLTYPE_CALENDAR | NF_SYMBOLTYPE_STAR => {} // bStarFlag is false
                NF_SYMBOLTYPE_BLANK => {
                    let n = out.len();
                    insert_blanks(&mut out, n, at(sym, 0)?)?;
                }
                NF_SYMBOLTYPE_STRING
                | NF_SYMBOLTYPE_CURRENCY
                | NF_SYMBOLTYPE_DATESEP
                | NF_SYMBOLTYPE_TIMESEP
                | NF_SYMBOLTYPE_TIME100SECSEP => out.extend(sym.iter()),
                key => {
                    if let Some(s) = self.date_symbol(&cal, key)? {
                        out.extend(s);
                    }
                }
            }
        }
        Ok((false, out))
    }

    /// `SvNumberformat::ImpGetDateTimeOutput`.
    fn imp_get_date_time_output(&self, mut number: f64, ix: usize) -> R<(bool, WStr)> {
        let mut out = WStr::new();
        number += Self::null_date_diff();
        let info = &self.num_for[ix];
        let (input_line, mut cnt_post) = self.time_cnt_post(info);
        let mut time = (number - number.floor()) * 86400.0;
        time = math_round(time, i32::from(cnt_post));
        if time >= 86400.0 {
            // result of fNumber==x.999999999... rounded up, use correct date/time
            time -= 86400.0;
            number = (number + 0.5).floor() + time;
        }
        let cal = Self::calendar_at(number)?;

        let seconds = f2u64(time.floor());
        let sec_str = Self::sec_string(time, seconds, input_line, info, &mut cnt_post)?;
        let mut sec_pos = 0;
        let (mut hour, min, sec) = Self::hms(info, seconds);
        let am_pm = Self::am_pm(info, &mut hour);
        for i in 0..info.type_array.len() {
            if info.type_array[i] == NF_SYMBOLTYPE_CALENDAR {
                continue;
            }
            let time = (hour, min, sec, am_pm);
            if !self.time_symbol(info, i, &mut out, input_line, cnt_post, &sec_str, &mut sec_pos, time)?
                && let Some(s) = self.date_symbol(&cal, info.type_array[i])?
            {
                out.extend(s);
            }
        }
        Ok((false, out))
    }

    /// `SvNumberformat::ImpGetNumberOutput`.
    fn imp_get_number_output(&self, mut number: f64, ix: usize) -> R<(bool, WStr)> {
        let mut res = false;
        let mut sign;
        if number < 0.0 {
            sign = ix == 0; // nicht in hinteren Formaten
            number = -number;
        } else {
            sign = false;
            // (the C++ tests `fabs(fNumber) < 0.0` here, which is never true, so -0.0 stays)
        }
        let info = &self.num_for[ix];
        if info.scanned_type == NUMBERFORMAT_PERCENT {
            if number < D_MAX_D_BY_100 {
                number *= 100.0;
            } else {
                return Ok((false, self.scan.error_string().clone()));
            }
        }
        let mut s = WStr::new();
        let mut integer = false;
        if info.thousand != FLAG_STANDARD_IN_FORMAT {
            // special formatting only if no GENERAL keyword in format code
            for _ in 0..info.thousand {
                if number > D_MIN_M_BY_1000 {
                    number /= 1000.0;
                } else {
                    number = 0.0;
                }
            }
            let prec_exp: i64 = if number > 0.0 { get_prec_exp(number) } else { 0 };
            if info.cnt_post != 0 {
                // decimal places
                if i64::from(info.cnt_post) + prec_exp > 15 && prec_exp < 15 {
                    s = double_to_ustring(number, StringFormat::F, (15 - prec_exp) as i32, '.', false);
                    let mut l = 15 - prec_exp;
                    while l < i64::from(info.cnt_post) {
                        s.push('0');
                        l += 1;
                    }
                } else {
                    s = double_to_ustring(number, StringFormat::F, i32::from(info.cnt_post), '.', false);
                }
                erase_leading_chars(&mut s, '0'); // leading zeros removed
            } else if number == 0.0 {
                // Null
            } else {
                // Integer
                s = double_to_ustring(number, StringFormat::F, 0, '.', false);
                erase_leading_chars(&mut s, '0'); // leading zeros removed
            }
            let point = pos16(find_char(&s, '.'));
            if point != STRING_NOTFOUND {
                let mut p = point + 1;
                while s.get(p) == Some(&'0') {
                    p += 1;
                }
                if p >= s.len() {
                    integer = true;
                }
                erase(&mut s, point, Some(1))?; //  . remove
            }
            if sign && (s.is_empty() || s.iter().filter(|&&c| c == '0').count() == s.len() + 1) {
                // nur 00000
                sign = false; // not -0.00
            }
        } // End of != FLAG_STANDARD_IN_FORMAT

        // from back to front
        let mut k = s.len(); // after last digit
        let mut j = info.type_array.len() - 1; // last Symbol
        // decimal places:
        if info.cnt_post > 0 {
            let mut trailing = true; // whether end zeros?
            let mut filled = false; // if refilled ?
            while j > 0 {
                let n_type = info.type_array[j];
                if n_type == NF_SYMBOLTYPE_DECSEP {
                    break;
                }
                let sym = &info.str_array[j];
                match n_type {
                    NF_SYMBOLTYPE_STAR => {} // bStarFlag is false
                    NF_SYMBOLTYPE_BLANK => {
                        insert_blanks(&mut s, k, at(sym, 0)?)?;
                    }
                    NF_SYMBOLTYPE_STRING | NF_SYMBOLTYPE_CURRENCY | NF_SYMBOLTYPE_PERCENT => insert(&mut s, k, sym)?,
                    NF_SYMBOLTYPE_THSEP if info.thousand == 0 => insert(&mut s, k, sym)?,
                    NF_SYMBOLTYPE_DIGIT => {
                        for &c in sym.iter().rev() {
                            // `k--` on a uint16_t 0 gives 65535, and `sStr.at(65535)` throws
                            if k == 0 {
                                return Err(Thrown);
                            }
                            k -= 1;
                            if at(&s, k)? != '0' {
                                trailing = false;
                            }
                            if trailing {
                                if c == '0' {
                                    filled = true;
                                } else if c == '-' {
                                    if integer {
                                        s[k] = '-';
                                    }
                                    filled = true;
                                } else if c == '?' {
                                    s[k] = ' ';
                                    filled = true;
                                } else if !filled {
                                    // #
                                    erase(&mut s, k, Some(1))?;
                                }
                            }
                        } // of for
                    } // of case digi
                    NF_KEY_CCC => insert(&mut s, k, self.scan.cur_abbrev())?, // CCC-Currency
                    NF_KEY_GENERAL => {
                        // Standard im String
                        let mut num = self.imp_get_output_standard(number)?;
                        erase_leading_chars(&mut num, '-');
                        insert(&mut s, k, &num)?;
                    }
                    _ => {}
                } // of switch
                j -= 1;
            } // of while
        } // of decimal point

        res |= self.imp_number_fill_with_thousands(&mut s, number, k, j, ix, info.cnt_pre)?; // fill up with if necessary .
        if info.cnt_post > 0 {
            let dec_sep = &self.formatter.decimal_sep;
            let n = dec_sep.len();
            if s.len() > n && s[s.len() - n..] == dec_sep[..] {
                s.truncate(s.len() - n); // no decimals => strip DecSep
            }
        }
        if sign {
            insert_n(&mut s, 0, 1, '-')?;
        }
        Ok((res, s))
    }

    /// `SvNumberformat::ImpNumberFillWithThousands`.
    fn imp_number_fill_with_thousands(
        &self,
        s: &mut WStr, // number string
        number: f64,  // number
        mut k: usize, // position within string
        mut j: usize, // symbol index within format code
        ix: usize,    // subformat index
        dig_cnt: u16, // count of integer digits in format
    ) -> R<bool> {
        let mut leading_string_chars: usize = 0; // inserted StringChars before number
        let mut digit_count: u16 = 0; // count of integer digits from the right
        let mut stop = false;
        let info = &self.num_for[ix];
        let n_anz = info.type_array.len() as i64;
        let ty = |j: usize| info.type_array.get(j).copied().unwrap_or(0);
        let empty = WStr::new();
        // no normal thousands separators if number divided by thousands
        let mut do_thousands = info.thousand == 0;
        let mut grouping = DigitGroupingIterator::new(&self.formatter.digit_grouping);
        while !stop {
            // backwards
            if j == 0 {
                stop = true;
            }
            let sym = info.str_array.get(j).unwrap_or(&empty);
            match ty(j) {
                t @ (NF_SYMBOLTYPE_DECSEP | NF_SYMBOLTYPE_STRING | NF_SYMBOLTYPE_CURRENCY | NF_SYMBOLTYPE_PERCENT) => {
                    if t == NF_SYMBOLTYPE_DECSEP {
                        grouping.reset();
                    }
                    insert(s, k, sym)?;
                    if k == 0 {
                        leading_string_chars += sym.len();
                    }
                }
                NF_SYMBOLTYPE_STAR => {} // bStarFlag is false
                NF_SYMBOLTYPE_BLANK => {
                    insert_blanks(s, k, at(sym, 0)?)?;
                }
                NF_SYMBOLTYPE_THSEP => {
                    // #i7284# #102685# Insert separator also if number is divided by thousands and the separator is
                    // specified somewhere in between and not only at the end. #i12596# But do not insert if it's a
                    // parenthesized negative format like (#,)
                    if !do_thousands && (j as i64) < n_anz - 1 {
                        do_thousands = j == 0
                            || (ty(j - 1) != NF_SYMBOLTYPE_DIGIT && ty(j - 1) != NF_SYMBOLTYPE_THSEP)
                            || ty(j + 1) == NF_SYMBOLTYPE_DIGIT;
                    }
                    if do_thousands {
                        if k > 0 {
                            insert(s, k, sym)?;
                        } else if digit_count < dig_cnt {
                            // Leading '#' displays nothing (e.g. no leading separator for numbers <1000 with #,##0
                            // format). Leading '?' displays blank. Everything else, including nothing, displays the
                            // separator.
                            let mut leader = '\0';
                            if j > 0 && ty(j - 1) == NF_SYMBOLTYPE_DIGIT {
                                let r_str = &info.str_array[j - 1];
                                if let Some(&c) = r_str.last() {
                                    leader = c;
                                }
                            }
                            match leader {
                                '#' => {} // nothing
                                '?' => insert_n(s, k, 1, ' ')?,
                                _ => insert(s, k, sym)?,
                            }
                        }
                        grouping.advance();
                    }
                }
                NF_SYMBOLTYPE_DIGIT => {
                    for &c in sym.iter().rev() {
                        digit_count = digit_count.wrapping_add(1);
                        if k > 0 {
                            k -= 1;
                        } else {
                            match c {
                                '0' => insert_n(s, 0, 1, '0')?,
                                '?' => insert_n(s, 0, 1, ' ')?,
                                _ => {}
                            }
                        }
                        if digit_count == dig_cnt && k > 0 {
                            // more digits than specified
                            self.imp_digit_fill(s, 0, &mut k, ix, &mut digit_count, &mut grouping)?;
                        }
                    }
                }
                NF_KEY_CCC => insert(s, k, self.scan.cur_abbrev())?, // CCC currency
                NF_KEY_GENERAL => {
                    // "General" in string
                    let mut num = self.imp_get_output_standard(number)?;
                    erase_leading_chars(&mut num, '-');
                    insert(s, k, &num)?;
                }
                _ => {}
            } // switch
            j = j.wrapping_sub(1); // next format code string
        } // while
        k += leading_string_chars;
        if k > leading_string_chars {
            self.imp_digit_fill(s, leading_string_chars, &mut k, ix, &mut digit_count, &mut grouping)?;
        }
        Ok(false)
    }

    /// `SvNumberformat::ImpDigitFill`.
    fn imp_digit_fill(
        &self,
        s: &mut WStr,                         // number string
        start: usize,                         // start of digits
        k: &mut usize,                        // position within string
        ix: usize,                            // subformat index
        digit_count: &mut u16,                // count of integer digits from the right so far
        grouping: &mut DigitGroupingIterator, // current grouping
    ) -> R<()> {
        if self.num_for[ix].b_thousand {
            // only if grouping fill in separators
            let thousand_sep = &self.formatter.thousand_sep;
            while *k > start {
                if i32::from(*digit_count) == grouping.get_pos() {
                    insert(s, *k, thousand_sep)?;
                    grouping.advance();
                }
                *digit_count = digit_count.wrapping_add(1);
                *k -= 1;
            }
        } else {
            // simply skip
            *k = start;
        }
        Ok(())
    }

    /// `SvNumberformat::ImpNumberFill`.
    fn imp_number_fill(
        &self,
        s: &mut WStr,     // number string
        number: f64,      // number for "General" format
        k: &mut usize,    // position within string
        j: &mut usize,    // symbol index within format code
        ix: usize,        // subformat index
        symbol_type: i16, // type of stop condition
    ) -> R<bool> {
        *k = s.len(); // behind last digit
        let info = &self.num_for[ix];
        let n_anz = info.type_array.len() as i64;
        let ty = |j: usize| info.type_array.get(j).copied().unwrap_or(0);
        let empty = WStr::new();
        // no normal thousands separators if number divided by thousands
        let mut do_thousands = info.thousand == 0;
        while *j > 0 {
            let n_type = ty(*j);
            if n_type == symbol_type {
                break;
            }
            let sym = info.str_array.get(*j).unwrap_or(&empty);
            match n_type {
                NF_SYMBOLTYPE_STAR => {} // bStarFlag is false
                NF_SYMBOLTYPE_BLANK => {
                    *k = insert_blanks(s, *k, at(sym, 0)?)?;
                }
                NF_SYMBOLTYPE_THSEP => {
                    // Same as in ImpNumberFillWithThousands() above, do not insert if divided and regex [0#,],[^0#]
                    // and no other digit symbol follows (which was already detected during scan of format code,
                    // otherwise there would be no division), else do insert.
                    if !do_thousands && (*j as i64) < n_anz - 1 {
                        do_thousands = (ty(*j - 1) != NF_SYMBOLTYPE_DIGIT && ty(*j - 1) != NF_SYMBOLTYPE_THSEP)
                            || ty(*j + 1) == NF_SYMBOLTYPE_DIGIT;
                    }
                    if do_thousands && *k > 0 {
                        insert(s, *k, sym)?;
                    }
                }
                NF_SYMBOLTYPE_DIGIT => {
                    for &c in sym.iter().rev() {
                        if *k > 0 {
                            *k -= 1;
                        } else {
                            match c {
                                '0' => insert_n(s, 0, 1, '0')?,
                                '?' => insert_n(s, 0, 1, ' ')?,
                                _ => {}
                            }
                        }
                    }
                }
                NF_KEY_CCC => insert(s, *k, self.scan.cur_abbrev())?, // CCC-Waehrung
                NF_KEY_GENERAL => {
                    // Standard im String
                    let mut num = self.imp_get_output_standard(number)?;
                    erase_leading_chars(&mut num, '-'); // Vorzeichen weg!!
                    insert(s, *k, &num)?;
                }
                _ => insert(s, *k, sym)?,
            } // of switch
            *j -= 1; // naechster String
        } // of while
        Ok(false)
    }
}
