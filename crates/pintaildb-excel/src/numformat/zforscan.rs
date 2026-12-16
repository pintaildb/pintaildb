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

// Ported from pintaildb-excel src/excel/numformat/nf_zformat.cpp (the "zforscan.cxx" part) and include/nf_zformat.h
// @ 253b166: `ImpSvNumberformatScan`, the scanner of one subformat of a format code.
//
// Not ported, because `GetNumberFormatString` never reaches it: the convert mode (`bConvertMode`), comments
// (`NF_SYMBOLTYPE_COMMENT`, which `Next_Symbol` never produces), the Thai T modifier (its keyword "t" is compared
// with an upper-cased format code, so it never matches) and the handling of a space as group separator (en-US groups
// with ',').

use super::calendar::DigitGroupingIterator;
use super::locale::LocaleData;
use super::zformat::{
    NUMBERFORMAT_CURRENCY, NUMBERFORMAT_DATE, NUMBERFORMAT_DATETIME, NUMBERFORMAT_DEFINED, NUMBERFORMAT_FRACTION,
    NUMBERFORMAT_NUMBER, NUMBERFORMAT_PERCENT, NUMBERFORMAT_SCIENTIFIC, NUMBERFORMAT_TEXT, NUMBERFORMAT_TIME,
    NUMBERFORMAT_UNDEFINED,
};
use super::{R, STRING_NOTFOUND, Thrown, WStr, at, erase, find, pos16, starts_with, stoi, substr, to_upper, upper, w};

// NfKeywordIndex
pub(crate) const NF_KEY_E: i16 = 1;
pub(crate) const NF_KEY_AMPM: i16 = 2;
pub(crate) const NF_KEY_AP: i16 = 3;
pub(crate) const NF_KEY_MI: i16 = 4;
pub(crate) const NF_KEY_MMI: i16 = 5;
pub(crate) const NF_KEY_M: i16 = 6;
pub(crate) const NF_KEY_MM: i16 = 7;
pub(crate) const NF_KEY_MMM: i16 = 8;
pub(crate) const NF_KEY_MMMM: i16 = 9;
pub(crate) const NF_KEY_H: i16 = 10;
pub(crate) const NF_KEY_HH: i16 = 11;
pub(crate) const NF_KEY_S: i16 = 12;
pub(crate) const NF_KEY_SS: i16 = 13;
pub(crate) const NF_KEY_Q: i16 = 14;
pub(crate) const NF_KEY_QQ: i16 = 15;
pub(crate) const NF_KEY_D: i16 = 16;
pub(crate) const NF_KEY_DD: i16 = 17;
pub(crate) const NF_KEY_DDD: i16 = 18;
pub(crate) const NF_KEY_DDDD: i16 = 19;
pub(crate) const NF_KEY_YY: i16 = 20;
pub(crate) const NF_KEY_YYYY: i16 = 21;
pub(crate) const NF_KEY_NN: i16 = 22;
pub(crate) const NF_KEY_NNNN: i16 = 23;
pub(crate) const NF_KEY_CCC: i16 = 24;
pub(crate) const NF_KEY_GENERAL: i16 = 25;
const NF_KEY_LASTOLDKEYWORD: i16 = NF_KEY_GENERAL;
pub(crate) const NF_KEY_NNN: i16 = 26;
pub(crate) const NF_KEY_WW: i16 = 27;
pub(crate) const NF_KEY_MMMMM: i16 = 28;
const NF_KEY_LASTKEYWORD: i16 = NF_KEY_MMMMM;
const NF_KEY_TRUE: i16 = 31;
const NF_KEY_FALSE: i16 = 32;
const NF_KEY_BOOLEAN: i16 = 33;
const NF_KEY_COLOR: i16 = 34;
const NF_KEY_BLACK: i16 = 35;
const NF_KEY_BLUE: i16 = 36;
const NF_KEY_GREEN: i16 = 37;
const NF_KEY_CYAN: i16 = 38;
const NF_KEY_RED: i16 = 39;
const NF_KEY_MAGENTA: i16 = 40;
const NF_KEY_BROWN: i16 = 41;
const NF_KEY_GREY: i16 = 42;
const NF_KEY_YELLOW: i16 = 43;
const NF_KEY_WHITE: i16 = 44;
const NF_KEY_LASTKEYWORD_SO5: i16 = NF_KEY_WHITE;
pub(crate) const NF_KEY_AAA: i16 = 45;
pub(crate) const NF_KEY_AAAA: i16 = 46;
pub(crate) const NF_KEY_EC: i16 = 47;
pub(crate) const NF_KEY_EEC: i16 = 48;
pub(crate) const NF_KEY_G: i16 = 49;
pub(crate) const NF_KEY_GG: i16 = 50;
pub(crate) const NF_KEY_GGG: i16 = 51;
pub(crate) const NF_KEY_R: i16 = 52;
pub(crate) const NF_KEY_RR: i16 = 53;
const NF_KEY_THAI_T: i16 = 54;
const NF_KEYWORD_ENTRIES_COUNT: usize = 55;

// NfSymbolType
pub(crate) const NF_SYMBOLTYPE_STRING: i16 = -1;
pub(crate) const NF_SYMBOLTYPE_DEL: i16 = -2;
pub(crate) const NF_SYMBOLTYPE_BLANK: i16 = -3;
pub(crate) const NF_SYMBOLTYPE_STAR: i16 = -4;
pub(crate) const NF_SYMBOLTYPE_DIGIT: i16 = -5;
pub(crate) const NF_SYMBOLTYPE_DECSEP: i16 = -6;
pub(crate) const NF_SYMBOLTYPE_THSEP: i16 = -7;
pub(crate) const NF_SYMBOLTYPE_EXP: i16 = -8;
pub(crate) const NF_SYMBOLTYPE_FRAC: i16 = -9;
pub(crate) const NF_SYMBOLTYPE_EMPTY: i16 = -10;
pub(crate) const NF_SYMBOLTYPE_FRACBLANK: i16 = -11;
pub(crate) const NF_SYMBOLTYPE_CURRENCY: i16 = -13;
pub(crate) const NF_SYMBOLTYPE_CURRDEL: i16 = -14;
pub(crate) const NF_SYMBOLTYPE_CURREXT: i16 = -15;
pub(crate) const NF_SYMBOLTYPE_CALENDAR: i16 = -16;
pub(crate) const NF_SYMBOLTYPE_DATESEP: i16 = -18;
pub(crate) const NF_SYMBOLTYPE_TIMESEP: i16 = -19;
pub(crate) const NF_SYMBOLTYPE_TIME100SECSEP: i16 = -20;
pub(crate) const NF_SYMBOLTYPE_PERCENT: i16 = -21;

/// `NF_MAX_FORMAT_SYMBOLS`.
const NF_MAX_FORMAT_SYMBOLS: usize = 100;

/// `FLAG_STANDARD_IN_FORMAT`: `nThousand == 1000` means "General" occurs in the format code.
pub(crate) const FLAG_STANDARD_IN_FORMAT: u16 = 1000;

/// `ScanState`, the states of `Next_Symbol`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Stop,
    Start,
    GetString,
    GetChar,
    GetWord,
    GetStar,
    GetBlank,
}

/// `ImpSvNumberformatInfo`: the scanned symbols of one subformat.
#[derive(Debug, Clone)]
pub(crate) struct ImpSvNumberformatInfo {
    pub str_array: Vec<WStr>,
    pub type_array: Vec<i16>,
    pub thousand: u16,
    pub cnt_pre: u16,
    pub cnt_post: u16,
    pub cnt_exp: u16,
    pub exp_val: u32,
    pub scanned_type: i16,
    pub b_thousand: bool,
}

impl ImpSvNumberformatInfo {
    /// `ImpSvNumFor::ImpSvNumFor`.
    pub fn new() -> Self {
        ImpSvNumberformatInfo {
            str_array: Vec::new(),
            type_array: Vec::new(),
            thousand: 0,
            cnt_pre: 0,
            cnt_post: 0,
            cnt_exp: 0,
            exp_val: 0,
            scanned_type: NUMBERFORMAT_UNDEFINED,
            b_thousand: false,
        }
    }

    /// `ImpSvNumFor::Enlarge`.
    pub fn enlarge(&mut self, anz: usize) {
        if self.type_array.len() != anz {
            self.type_array = vec![0; anz];
            self.str_array = vec![WStr::new(); anz];
        }
    }
}

/// `isLetter`.
fn is_letter(s: &[char], pos: usize) -> bool {
    s.get(pos).is_some_and(|c| c.is_ascii_alphabetic())
}

/// `ImpSvNumberformatScan::StringEqualsChar`.
fn string_equals_char(s: &[char], c: char) -> R<bool> {
    Ok(at(s, 0)? == c && s.len() == 1)
}

/// `ImpSvNumberformatScan`.
pub(crate) struct ImpSvNumberformatScan<'a> {
    formatter: &'a LocaleData,
    keywords: Vec<WStr>,
    name_standard_format: WStr,
    standard_prec: u16,
    str_array: Vec<WStr>,
    type_array: [i16; NF_MAX_FORMAT_SYMBOLS],
    anz_res_strings: usize,
    scanned_type: i16,
    b_thousand: bool,
    thousand: u16,
    cnt_pre: u16,
    cnt_post: u16,
    cnt_exp: u16,
    exp_val: u32,
    anz_strings: usize,
    rep_pos: usize,
    exp_pos: usize,
    blank_pos: usize,
    dec_pos: i32,
    b_exp: bool,
    b_frac: bool,
    b_blank: bool,
    b_dec_sep: bool,
    cur_symbol: WStr,
    cur_string: WStr,
    cur_abbrev: WStr,
    err_str: WStr,
    curr_pos: usize,
}

impl<'a> ImpSvNumberformatScan<'a> {
    /// `ImpSvNumberformatScan::ImpSvNumberformatScan`, with the keywords initialized (`InitKeywords`).
    pub fn new(formatter: &'a LocaleData) -> Self {
        let mut s = ImpSvNumberformatScan {
            formatter,
            keywords: vec![WStr::new(); NF_KEYWORD_ENTRIES_COUNT],
            name_standard_format: WStr::new(),
            standard_prec: 2,
            str_array: vec![WStr::new(); NF_MAX_FORMAT_SYMBOLS],
            type_array: [0; NF_MAX_FORMAT_SYMBOLS],
            anz_res_strings: 0,
            scanned_type: NUMBERFORMAT_UNDEFINED,
            b_thousand: false,
            thousand: 0,
            cnt_pre: 0,
            cnt_post: 0,
            cnt_exp: 0,
            exp_val: 0,
            anz_strings: 0,
            rep_pos: 0,
            exp_pos: 0xFFFF,
            blank_pos: 0xFFFF,
            dec_pos: -1,
            b_exp: false,
            b_frac: false,
            b_blank: false,
            b_dec_sep: false,
            cur_symbol: WStr::new(),
            cur_string: WStr::new(),
            cur_abbrev: WStr::new(),
            err_str: w("###"),
            curr_pos: STRING_NOTFOUND,
        };
        // All keywords MUST be UPPERCASE!
        let fixed: [(i16, &str); 14] = [
            (NF_KEY_E, "E"),        // Exponent
            (NF_KEY_AMPM, "AM/PM"), // AM/PM
            (NF_KEY_AP, "A/P"),     // AM/PM short
            (NF_KEY_MI, "M"),       // Minute
            (NF_KEY_MMI, "MM"),     // Minute 02
            (NF_KEY_S, "S"),        // Second
            (NF_KEY_SS, "SS"),      // Second 02
            (NF_KEY_Q, "Q"),        // Quarter short 'Q'
            (NF_KEY_QQ, "QQ"),      // Quarter long
            (NF_KEY_NN, "NN"),      // Day of week short
            (NF_KEY_NNN, "NNN"),    // Day of week long
            (NF_KEY_NNNN, "NNNN"),  // Day of week long incl. separator
            (NF_KEY_WW, "WW"),      // Week of year
            (NF_KEY_CCC, "CCC"),    // Currency abbreviation
        ];
        for (k, v) in fixed {
            s.keywords[k as usize] = w(v);
        }
        s.reset();
        s.set_dependent_keywords();
        s
    }

    /// `ImpSvNumberformatScan::SetDependentKeywords` (en-US), with `InitSpecialKeyword` and `InitCompatCur`.
    fn set_dependent_keywords(&mut self) {
        self.name_standard_format = lcl_extract_standard_general_name(&self.formatter.format_code_number_standard);
        to_upper(&mut self.name_standard_format);
        self.keywords[NF_KEY_GENERAL as usize] = self.name_standard_format.clone();

        let dependent: [(i16, &str); 33] = [
            // preset new calendar keywords
            (NF_KEY_AAA, "AAA"),
            (NF_KEY_AAAA, "AAAA"),
            (NF_KEY_EC, "E"),
            (NF_KEY_EEC, "EE"),
            (NF_KEY_G, "G"),
            (NF_KEY_GG, "GG"),
            (NF_KEY_GGG, "GGG"),
            (NF_KEY_R, "R"),
            (NF_KEY_RR, "RR"),
            // Thai T NatNum special, compared upper case so it never matches
            (NF_KEY_THAI_T, "t"),
            // day
            (NF_KEY_D, "D"),
            (NF_KEY_DD, "DD"),
            (NF_KEY_DDD, "DDD"),
            (NF_KEY_DDDD, "DDDD"),
            // month
            (NF_KEY_M, "M"),
            (NF_KEY_MM, "MM"),
            (NF_KEY_MMM, "MMM"),
            (NF_KEY_MMMM, "MMMM"),
            (NF_KEY_MMMMM, "MMMMM"),
            // year
            (NF_KEY_YY, "YY"),
            (NF_KEY_YYYY, "YYYY"),
            // hour
            (NF_KEY_H, "H"),
            (NF_KEY_HH, "HH"),
            // boolean
            (NF_KEY_BOOLEAN, "BOOLEAN"),
            // colours
            (NF_KEY_COLOR, "COLOR"),
            (NF_KEY_BLACK, "BLACK"),
            (NF_KEY_BLUE, "BLUE"),
            (NF_KEY_GREEN, "GREEN"),
            (NF_KEY_CYAN, "CYAN"),
            (NF_KEY_RED, "RED"),
            (NF_KEY_MAGENTA, "MAGENTA"),
            (NF_KEY_BROWN, "BROWN"),
            (NF_KEY_GREY, "GREY"),
        ];
        for (k, v) in dependent {
            self.keywords[k as usize] = w(v);
        }
        self.keywords[NF_KEY_YELLOW as usize] = w("YELLOW");
        self.keywords[NF_KEY_WHITE as usize] = w("WHITE");

        // boolean keywords (InitSpecialKeyword)
        self.keywords[NF_KEY_TRUE as usize] = upper(&self.formatter.reserved_word(0));
        self.keywords[NF_KEY_FALSE as usize] = upper(&self.formatter.reserved_word(1));

        // compatibility currency strings (InitCompatCur)
        self.cur_abbrev = self.formatter.curr_bank_symbol.clone();
        self.cur_symbol = self.formatter.curr_symbol.clone();
        self.cur_string = upper(&self.cur_symbol);
    }

    /// `ImpSvNumberformatScan::GetKeywords`.
    pub fn keywords(&self) -> &[WStr] {
        &self.keywords
    }

    /// `ImpSvNumberformatScan::GetStandardName`.
    pub fn standard_name(&self) -> &WStr {
        &self.name_standard_format
    }

    /// `ImpSvNumberformatScan::GetStandardPrec`.
    pub fn standard_prec(&self) -> u16 {
        self.standard_prec
    }

    /// `ImpSvNumberformatScan::GetErrorString`.
    pub fn error_string(&self) -> &WStr {
        &self.err_str
    }

    /// `ImpSvNumberformatScan::GetCurAbbrev`.
    pub fn cur_abbrev(&self) -> &WStr {
        &self.cur_abbrev
    }

    /// `ImpSvNumberformatScan::GetAnzResStrings`.
    pub fn anz_res_strings(&self) -> usize {
        self.anz_res_strings
    }

    fn ty(&self, i: usize) -> i16 {
        self.type_array.get(i).copied().unwrap_or(0)
    }

    fn sym(&self, i: usize) -> &[char] {
        self.str_array.get(i).map(|s| s.as_slice()).unwrap_or(&[])
    }

    fn set_ty(&mut self, i: usize, t: i16) -> R<()> {
        *self.type_array.get_mut(i).ok_or(Thrown)? = t;
        Ok(())
    }

    fn sym_mut(&mut self, i: usize) -> R<&mut WStr> {
        self.str_array.get_mut(i).ok_or(Thrown)
    }

    /// `nAnzStrings - 1` as the C++ computes it (an `int`, so -1 when there are no symbols).
    fn last(&self) -> i64 {
        self.anz_strings as i64 - 1
    }

    /// `ImpSvNumberformatScan::GetKeyWord`: the keyword at `pos`, 0 if none.
    fn get_key_word(&self, s: &[char], pos: usize) -> R<i16> {
        let string = upper(&substr(s, pos, None)?);
        let kw = &self.keywords;
        // #77026# for the Xcl perverts: the GENERAL keyword is recognized anywhere
        if starts_with(&string, &kw[NF_KEY_GENERAL as usize]) {
            return Ok(NF_KEY_GENERAL);
        }
        // MUST be a reverse search to find longer strings first
        let mut i = NF_KEYWORD_ENTRIES_COUNT as i16 - 1;
        let mut found = false;
        while i > NF_KEY_LASTKEYWORD_SO5 {
            found = starts_with(&string, &kw[i as usize]);
            if found {
                break;
            }
            i -= 1;
        }
        // new keywords take precedence over old keywords
        if !found {
            // skip the gap of colors et al between new and old keywords and search on
            i = NF_KEY_LASTKEYWORD;
            while i > 0 && !starts_with(&string, &kw[i as usize]) {
                i -= 1;
            }
            if i > NF_KEY_LASTOLDKEYWORD && string != kw[i as usize] {
                // found something, but maybe it's something else? e.g. new NNN is found in NNNN, for NNNN we must
                // search on
                let mut j = i - 1;
                while j > 0 && !starts_with(&string, &kw[j as usize]) {
                    j -= 1;
                }
                if j != 0 && kw[j as usize].len() > kw[i as usize].len() {
                    return Ok(j);
                }
            }
        }
        Ok(i) // 0 => not found
    }

    /// `ImpSvNumberformatScan::IsAmbiguousE`.
    fn is_ambiguous_e(&self, key: i16) -> bool {
        (key == NF_KEY_EC || key == NF_KEY_E) && self.keywords[NF_KEY_EC as usize] == self.keywords[NF_KEY_E as usize]
    }

    /// `ImpSvNumberformatScan::Next_Symbol`.
    fn next_symbol(&mut self, s: &[char], pos: &mut usize, symbol: &mut WStr) -> R<i16> {
        let start = *pos;
        let mut e_type: i16 = 0;
        let mut state = ScanState::Start;
        symbol.clear();
        while *pos < s.len() && state != ScanState::Stop {
            let c = at(s, *pos)?;
            *pos += 1;
            match state {
                ScanState::Start => {
                    // Fetch any currency longer than one character and don't get confused later on by "E/" or
                    // other combinations of letters and meaningful symbols. Necessary for old automatic currency.
                    // #96158# But don't do it if we're starting a "[...]" section.
                    let cur_len = self.cur_string.len();
                    if self.curr_pos != STRING_NOTFOUND
                        && cur_len > 1
                        && *pos - 1 + cur_len <= s.len()
                        && !(*pos > 1 && at(s, *pos - 2)? == '[')
                    {
                        let test = upper(&substr(s, *pos - 1, Some(cur_len))?);
                        if test == self.cur_string {
                            *pos -= 1;
                            *symbol = substr(s, *pos, Some(cur_len))?;
                            *pos += symbol.len();
                            return Ok(NF_SYMBOLTYPE_STRING);
                        }
                    }
                    match c {
                        '#' | '0' | '?' | '%' | '@' | '[' | ']' | ',' | '.' | '/' | '\'' | ' ' | ':' | '-' => {
                            e_type = NF_SYMBOLTYPE_DEL;
                            symbol.push(c);
                            state = ScanState::Stop;
                        }
                        '*' => {
                            e_type = NF_SYMBOLTYPE_STAR;
                            symbol.push(c);
                            state = ScanState::GetStar;
                        }
                        '_' => {
                            e_type = NF_SYMBOLTYPE_BLANK;
                            symbol.push(c);
                            state = ScanState::GetBlank;
                        }
                        '"' => {
                            e_type = NF_SYMBOLTYPE_STRING;
                            state = ScanState::GetString;
                            symbol.push(c);
                        }
                        '\\' => {
                            e_type = NF_SYMBOLTYPE_STRING;
                            state = ScanState::GetChar;
                            symbol.push(c);
                        }
                        '$' | '+' | '(' | ')' => {
                            e_type = NF_SYMBOLTYPE_STRING;
                            state = ScanState::Stop;
                            symbol.push(c);
                        }
                        _ => {
                            let f = self.formatter;
                            if string_equals_char(&f.decimal_sep, c)?
                                || string_equals_char(&f.thousand_sep, c)?
                                || string_equals_char(&f.date_sep, c)?
                                || string_equals_char(&f.time_sep, c)?
                                || string_equals_char(&f.time100sec_sep, c)?
                            {
                                // Another separator than pre-known ASCII
                                e_type = NF_SYMBOLTYPE_DEL;
                                symbol.push(c);
                                state = ScanState::Stop;
                            } else if is_letter(s, *pos - 1) {
                                let tmp_type = self.get_key_word(s, *pos - 1)?;
                                if tmp_type != 0 {
                                    let mut currency = false;
                                    // "Automatic" currency may start with keyword, like "R" (Rand) and 'R' (era)
                                    if self.curr_pos != STRING_NOTFOUND
                                        && *pos - 1 + cur_len <= s.len()
                                        && starts_with(&self.cur_string, &self.keywords[tmp_type as usize])
                                    {
                                        let test = upper(&substr(s, *pos - 1, Some(cur_len))?);
                                        if test == self.cur_string {
                                            currency = true;
                                        }
                                    }
                                    if currency {
                                        state = ScanState::GetWord;
                                        symbol.push(c);
                                    } else {
                                        e_type = tmp_type;
                                        let len = self.keywords[e_type as usize].len();
                                        *symbol = substr(s, *pos - 1, Some(len))?;
                                        if e_type == NF_KEY_E || self.is_ambiguous_e(e_type) {
                                            let next = at(s, *pos)?;
                                            match next {
                                                '+' | '-' => {
                                                    // E+ E- combine to one symbol
                                                    symbol.push(next);
                                                    e_type = NF_KEY_E;
                                                    *pos += 1;
                                                }
                                                '0' | '#' => {
                                                    // scientific E without sign
                                                    e_type = NF_KEY_E;
                                                }
                                                _ => {}
                                            }
                                        }
                                        *pos -= 1;
                                        *pos += len;
                                        state = ScanState::Stop;
                                    }
                                } else {
                                    state = ScanState::GetWord;
                                    symbol.push(c);
                                }
                            } else if at(s, *pos - 1)?.is_ascii_digit() {
                                e_type = NF_SYMBOLTYPE_DIGIT;
                                state = ScanState::Stop;
                                symbol.push(c);
                            } else {
                                e_type = NF_SYMBOLTYPE_STRING;
                                state = ScanState::Stop;
                                symbol.push(c);
                            }
                        }
                    }
                }
                ScanState::GetChar => {
                    symbol.push(c);
                    state = ScanState::Stop;
                }
                ScanState::GetString => {
                    if c == '"' {
                        state = ScanState::Stop;
                    }
                    symbol.push(c);
                }
                ScanState::GetWord => {
                    if is_letter(s, *pos - 1) {
                        let tmp_type = self.get_key_word(s, *pos - 1)?;
                        if tmp_type != 0 {
                            // beginning of keyword, stop scan and put back
                            e_type = NF_SYMBOLTYPE_STRING;
                            state = ScanState::Stop;
                            *pos -= 1;
                        } else {
                            symbol.push(c);
                        }
                    } else {
                        let mut dont_stop = false;
                        if c == '/' {
                            // AM/PM, A/P
                            let next = at(s, *pos)?;
                            if next == 'P' || next == 'p' {
                                let len = symbol.len();
                                if len >= 1 && (symbol[0] == 'A' || symbol[0] == 'a') {
                                    let ok = if len == 1 {
                                        true
                                    } else if len == 2 && (symbol[1] == 'M' || symbol[1] == 'm') {
                                        let after = at(s, *pos + 1)?;
                                        after == 'M' || after == 'm'
                                    } else {
                                        false
                                    };
                                    if ok {
                                        symbol.push(c);
                                        dont_stop = true;
                                    }
                                }
                            }
                        }
                        // anything not recognized will stop the scan
                        if state != ScanState::Stop && !dont_stop {
                            state = ScanState::Stop;
                            *pos -= 1;
                            e_type = NF_SYMBOLTYPE_STRING;
                        }
                    }
                }
                ScanState::GetStar => {
                    state = ScanState::Stop;
                    symbol.push(c);
                    self.rep_pos = (*pos - start) - 1; // every time > 0!!
                }
                ScanState::GetBlank => {
                    state = ScanState::Stop;
                    symbol.push(c);
                }
                ScanState::Stop => {}
            }
        }
        if state == ScanState::GetWord {
            e_type = NF_SYMBOLTYPE_STRING;
        }
        Ok(e_type)
    }

    /// `ImpSvNumberformatScan::Symbol_Division`: lexical analysis; 0 if ok, else the error position.
    fn symbol_division(&mut self, s: &[char]) -> R<usize> {
        self.curr_pos = STRING_NOTFOUND;
        // Is currency involved?
        let string = upper(s);
        let mut cpos: usize = 0;
        while cpos != STRING_NOTFOUND {
            cpos = pos16(find(&string, &self.cur_string, cpos));
            if cpos != STRING_NOTFOUND {
                // in Quotes?
                let q = super::zformat::get_quote_end(&string, cpos, '"', '\0', '\\');
                if q == STRING_NOTFOUND {
                    let ok = if cpos == 0 {
                        true
                    } else {
                        let c = at(&string, cpos - 1)?;
                        c != '"' && c != '\\'
                    };
                    if ok {
                        // dm can be replaced by "dm, \d to be protected
                        self.curr_pos = cpos;
                        cpos = STRING_NOTFOUND; // cancellation
                    } else {
                        cpos += 1; // keep searching
                    }
                } else {
                    cpos = (q + 1) & 0xFFFF; // keep searching
                }
            }
        }
        self.anz_strings = 0;
        let mut star = false; // is set with '*' detection
        self.reset();

        let mut pos = 0;
        let len = s.len();
        while pos < len && self.anz_strings < NF_MAX_FORMAT_SYMBOLS {
            let mut symbol = WStr::new();
            let t = self.next_symbol(s, &mut pos, &mut symbol)?;
            self.type_array[self.anz_strings] = t;
            self.str_array[self.anz_strings] = symbol;
            if t == NF_SYMBOLTYPE_STAR {
                // monitoring of '*'
                if star {
                    return Ok(pos); // error: double '*'
                }
                star = true;
            }
            self.anz_strings += 1;
        }
        Ok(0) // 0 => ok
    }

    /// `ImpSvNumberformatScan::SkipStrings`.
    fn skip_strings(&self, i: &mut usize, pos: &mut usize) {
        while *i < self.anz_strings
            && matches!(
                self.ty(*i),
                NF_SYMBOLTYPE_STRING | NF_SYMBOLTYPE_BLANK | NF_SYMBOLTYPE_STAR
            )
        {
            *pos += self.sym(*i).len();
            *i += 1;
        }
    }

    /// `ImpSvNumberformatScan::PreviousKeyword`.
    fn previous_keyword(&self, mut i: usize) -> i16 {
        let mut res = 0;
        if i > 0 && i < self.anz_strings {
            i -= 1;
            while i > 0 && self.ty(i) <= 0 {
                i -= 1;
            }
            if self.ty(i) > 0 {
                res = self.ty(i);
            }
        }
        res
    }

    /// `ImpSvNumberformatScan::NextKeyword`.
    fn next_keyword(&self, mut i: usize) -> i16 {
        let mut res = 0;
        if (i as i64) < self.last() {
            i += 1;
            while (i as i64) < self.last() && self.ty(i) <= 0 {
                i += 1;
            }
            if self.ty(i) > 0 {
                res = self.ty(i);
            }
        }
        res
    }

    /// `ImpSvNumberformatScan::PreviousType`.
    fn previous_type(&self, mut i: usize) -> i16 {
        if i > 0 && i < self.anz_strings {
            loop {
                i -= 1;
                if !(i > 0 && self.ty(i) == NF_SYMBOLTYPE_EMPTY) {
                    break;
                }
            }
            return self.ty(i);
        }
        0
    }

    fn is_skipped_for_char(t: i16) -> bool {
        matches!(
            t,
            NF_SYMBOLTYPE_EMPTY | NF_SYMBOLTYPE_STRING | NF_SYMBOLTYPE_STAR | NF_SYMBOLTYPE_BLANK
        )
    }

    /// `ImpSvNumberformatScan::PreviousChar`.
    fn previous_char(&self, mut i: usize) -> char {
        let mut res = ' ';
        if i > 0 && i < self.anz_strings {
            i -= 1;
            while i > 0 && Self::is_skipped_for_char(self.ty(i)) {
                i -= 1;
            }
            if let Some(&c) = self.sym(i).last() {
                res = c;
            }
        }
        res
    }

    /// `ImpSvNumberformatScan::NextChar`.
    fn next_char(&self, mut i: usize) -> char {
        let mut res = ' ';
        if (i as i64) < self.last() {
            i += 1;
            while (i as i64) < self.last() && Self::is_skipped_for_char(self.ty(i)) {
                i += 1;
            }
            if let Some(&c) = self.sym(i).first() {
                res = c;
            }
        }
        res
    }

    /// `ImpSvNumberformatScan::Reset`.
    fn reset(&mut self) {
        self.anz_strings = 0;
        self.anz_res_strings = 0;
        for i in 0..NF_MAX_FORMAT_SYMBOLS {
            self.str_array[i].clear();
            self.type_array[i] = 0;
        }
        self.scanned_type = NUMBERFORMAT_UNDEFINED;
        self.rep_pos = 0;
        self.b_exp = false;
        self.b_thousand = false;
        self.thousand = 0;
        self.b_dec_sep = false;
        self.dec_pos = -1;
        self.exp_pos = 0xFFFF;
        self.blank_pos = 0xFFFF;
        self.cnt_pre = 0;
        self.cnt_post = 0;
        self.cnt_exp = 0;
        self.exp_val = 0;
        self.b_frac = false;
        self.b_blank = false;
    }

    /// `ImpSvNumberformatScan::Is100SecZero`.
    fn is_100sec_zero(&self, i: usize, had_dec_sep: bool) -> bool {
        let index_pre = self.previous_keyword(i);
        (index_pre == NF_KEY_S || index_pre == NF_KEY_SS)
            && (had_dec_sep // S, SS ','
                || (i > 0 && self.ty(i - 1) == NF_SYMBOLTYPE_STRING))
        // SS"any"00  take "any" as a valid decimal separator
    }

    /// `ImpSvNumberformatScan::ScanType`: format type analysis; 0 if ok, else the error position.
    fn scan_type(&mut self) -> R<usize> {
        let mut pos: usize = 0;
        let mut i: usize = 0;
        let mut new_type: i16;
        let mut match_bracket = false;
        let mut have_general = false; // if General/Standard encountered
        let mut have_digits = false; // if a digit placeholder was encountered

        self.skip_strings(&mut i, &mut pos);
        while i < self.anz_strings {
            let t = self.ty(i);
            if t > 0 {
                // keyword
                new_type = match t {
                    NF_KEY_E => NUMBERFORMAT_SCIENTIFIC,
                    NF_KEY_AMPM | NF_KEY_AP | NF_KEY_H | NF_KEY_HH | NF_KEY_S | NF_KEY_SS => NUMBERFORMAT_TIME,
                    NF_KEY_M | NF_KEY_MM => {
                        // minute or month
                        let index_pre = self.previous_keyword(i);
                        let index_nex = self.next_keyword(i);
                        let c_char = self.previous_char(i);
                        if index_pre == NF_KEY_H
                            || index_pre == NF_KEY_HH
                            || index_nex == NF_KEY_S
                            || index_nex == NF_KEY_SS
                            || c_char == '['
                        {
                            self.type_array[i] -= 2; // 6 -> 4, 7 -> 5
                            NUMBERFORMAT_TIME
                        } else {
                            NUMBERFORMAT_DATE
                        }
                    }
                    NF_KEY_MMM | NF_KEY_MMMM | NF_KEY_MMMMM | NF_KEY_Q | NF_KEY_QQ | NF_KEY_D | NF_KEY_DD
                    | NF_KEY_DDD | NF_KEY_DDDD | NF_KEY_YY | NF_KEY_YYYY | NF_KEY_NN | NF_KEY_NNN | NF_KEY_NNNN
                    | NF_KEY_WW | NF_KEY_AAA | NF_KEY_AAAA | NF_KEY_EC | NF_KEY_EEC | NF_KEY_G | NF_KEY_GG
                    | NF_KEY_GGG | NF_KEY_R | NF_KEY_RR => NUMBERFORMAT_DATE,
                    NF_KEY_CCC => NUMBERFORMAT_CURRENCY,
                    NF_KEY_GENERAL => {
                        have_general = true;
                        NUMBERFORMAT_NUMBER
                    }
                    _ => NUMBERFORMAT_UNDEFINED,
                };
            } else {
                // control character
                new_type = match at(self.sym(i), 0)? {
                    '#' | '?' => {
                        have_digits = true;
                        NUMBERFORMAT_NUMBER
                    }
                    '0' => {
                        if (self.scanned_type & NUMBERFORMAT_TIME) == NUMBERFORMAT_TIME {
                            if self.is_100sec_zero(i, self.b_dec_sep) {
                                self.b_dec_sep = true; // subsequent 0's
                                NUMBERFORMAT_TIME
                            } else {
                                return Ok(pos); // Error
                            }
                        } else {
                            have_digits = true;
                            NUMBERFORMAT_NUMBER
                        }
                    }
                    '%' => NUMBERFORMAT_PERCENT,
                    '/' => NUMBERFORMAT_FRACTION,
                    '[' => {
                        if (i as i64) < self.last()
                            && self.ty(i + 1) == NF_SYMBOLTYPE_STRING
                            && at(self.sym(i + 1), 0)? == '$'
                        {
                            // as of SV_NUMBERFORMATTER_VERSION_NEW_CURR
                            match_bracket = true;
                            NUMBERFORMAT_CURRENCY
                        } else if (i as i64) < self.last()
                            && self.ty(i + 1) == NF_SYMBOLTYPE_STRING
                            && at(self.sym(i + 1), 0)? == '~'
                        {
                            // as of SV_NUMBERFORMATTER_VERSION_CALENDAR
                            match_bracket = true;
                            NUMBERFORMAT_DATE
                        } else {
                            let index_nex = self.next_keyword(i);
                            if matches!(
                                index_nex,
                                NF_KEY_H | NF_KEY_HH | NF_KEY_M | NF_KEY_MM | NF_KEY_S | NF_KEY_SS
                            ) {
                                NUMBERFORMAT_TIME
                            } else {
                                return Ok(pos); // Error
                            }
                        }
                    }
                    '@' => NUMBERFORMAT_TEXT,
                    _ => {
                        if *self.sym(i) == *self.formatter.time100sec_sep {
                            self.b_dec_sep = true; // for SS,0
                        }
                        NUMBERFORMAT_UNDEFINED
                    }
                };
            }
            if self.scanned_type == NUMBERFORMAT_UNDEFINED {
                self.scanned_type = new_type;
            } else if self.scanned_type == NUMBERFORMAT_TEXT || new_type == NUMBERFORMAT_TEXT {
                self.scanned_type = NUMBERFORMAT_TEXT; // Text is always text
            } else if new_type == NUMBERFORMAT_UNDEFINED {
                // remains as before
            } else if self.scanned_type != new_type {
                let date_sep = &self.formatter.date_sep;
                let time_sep = &self.formatter.time_sep;
                match self.scanned_type {
                    NUMBERFORMAT_DATE => match new_type {
                        NUMBERFORMAT_TIME => self.scanned_type = NUMBERFORMAT_DATETIME,
                        NUMBERFORMAT_FRACTION => {} // DD/MM
                        _ => {
                            if self.curr_pos != STRING_NOTFOUND {
                                self.scanned_type = NUMBERFORMAT_UNDEFINED;
                            } else if *self.sym(i) != **date_sep {
                                return Ok(pos);
                            }
                        }
                    },
                    NUMBERFORMAT_TIME => match new_type {
                        NUMBERFORMAT_DATE => self.scanned_type = NUMBERFORMAT_DATETIME,
                        NUMBERFORMAT_FRACTION => {} // MM/SS
                        _ => {
                            if self.curr_pos != STRING_NOTFOUND {
                                self.scanned_type = NUMBERFORMAT_UNDEFINED;
                            } else if *self.sym(i) != **time_sep {
                                return Ok(pos);
                            }
                        }
                    },
                    NUMBERFORMAT_DATETIME => match new_type {
                        NUMBERFORMAT_TIME | NUMBERFORMAT_DATE | NUMBERFORMAT_FRACTION => {}
                        _ => {
                            if self.curr_pos != STRING_NOTFOUND {
                                self.scanned_type = NUMBERFORMAT_UNDEFINED;
                            } else if *self.sym(i) != **date_sep && *self.sym(i) != **time_sep {
                                return Ok(pos);
                            }
                        }
                    },
                    // only number by percent, only number after E
                    NUMBERFORMAT_PERCENT | NUMBERFORMAT_SCIENTIFIC if new_type != NUMBERFORMAT_NUMBER => {
                        return Ok(pos);
                    }
                    NUMBERFORMAT_NUMBER => match new_type {
                        NUMBERFORMAT_SCIENTIFIC
                        | NUMBERFORMAT_PERCENT
                        | NUMBERFORMAT_FRACTION
                        | NUMBERFORMAT_CURRENCY => self.scanned_type = new_type,
                        _ => {
                            if self.curr_pos != STRING_NOTFOUND {
                                self.scanned_type = NUMBERFORMAT_UNDEFINED;
                            } else {
                                return Ok(pos);
                            }
                        }
                    },
                    NUMBERFORMAT_FRACTION if new_type != NUMBERFORMAT_NUMBER => {
                        // only number after fraction
                        return Ok(pos);
                    }
                    _ => {}
                }
            }
            pos += self.sym(i).len(); // Proofreading position
            i += 1;
            if match_bracket {
                // no type detection inside of matching brackets if [$...], [~...]
                while match_bracket && i < self.anz_strings {
                    if self.ty(i) == NF_SYMBOLTYPE_DEL && at(self.sym(i), 0)? == ']' {
                        match_bracket = false;
                    } else {
                        self.type_array[i] = NF_SYMBOLTYPE_STRING;
                    }
                    pos += self.sym(i).len();
                    i += 1;
                }
                if match_bracket {
                    return Ok(pos); // missing closing bracket at end of code
                }
            }
            self.skip_strings(&mut i, &mut pos);
        }

        // a currency symbol without any digit placeholder is plain text, not an "automatic" currency format
        if (self.scanned_type == NUMBERFORMAT_NUMBER || self.scanned_type == NUMBERFORMAT_UNDEFINED)
            && self.curr_pos != STRING_NOTFOUND
            && !have_general
            && have_digits
        {
            self.scanned_type = NUMBERFORMAT_CURRENCY; // old "automatic" currency
        }
        if self.scanned_type == NUMBERFORMAT_UNDEFINED {
            self.scanned_type = NUMBERFORMAT_DEFINED;
        }
        Ok(0) // everything ok
    }

    /// `ImpSvNumberformatScan::InsertSymbol`.
    fn insert_symbol(&mut self, pos: &mut usize, e_type: i16, s: &[char]) -> bool {
        if self.anz_strings >= NF_MAX_FORMAT_SYMBOLS || *pos > self.anz_strings {
            return false;
        }
        self.anz_res_strings += 1;
        if *pos > 0 && self.type_array[*pos - 1] == NF_SYMBOLTYPE_EMPTY {
            *pos -= 1; // reuse position
        } else {
            if self.anz_strings + 1 >= NF_MAX_FORMAT_SYMBOLS {
                return false;
            }
            self.anz_strings += 1;
            let mut i = self.anz_strings;
            while i > *pos {
                self.type_array[i] = self.type_array[i - 1];
                self.str_array[i] = self.str_array[i - 1].clone();
                i -= 1;
            }
        }
        self.type_array[*pos] = e_type;
        self.str_array[*pos] = s.to_vec();
        true
    }

    /// `ImpSvNumberformatScan::FinalScan`: type dependent final analysis; 0 if ok, else the error position.
    fn final_scan(&mut self, string: &mut WStr) -> R<usize> {
        let f = self.formatter;
        // save values for convert mode
        let old_dec_sep = f.decimal_sep.clone();
        let old_thousand_sep = f.thousand_sep.clone();
        let old_date_sep = f.date_sep.clone();
        let old_time_sep = f.time_sep.clone();
        let old_time100sec_sep = f.time100sec_sep.clone();
        let old_cur_symbol = self.cur_symbol.clone();
        let old_cur_string = self.cur_string.clone();
        let old_key_h = at(&self.keywords[NF_KEY_H as usize], 0)?;
        let old_key_mi = at(&self.keywords[NF_KEY_MI as usize], 0)?;
        let old_key_s = at(&self.keywords[NF_KEY_S as usize], 0)?;
        // (a non-breaking space as group separator would be treated as a space; en-US groups with ',')

        let mut pos: usize = 0; // error correction position
        let mut i: usize = 0; // symbol loop counter
        let mut counter: u16 = 0; // counts digits
        self.anz_res_strings = self.anz_strings; // counts remaining symbols
        self.b_dec_sep = false; // reset in case already used in TypeCheck

        match self.scanned_type {
            NUMBERFORMAT_TEXT | NUMBERFORMAT_DEFINED => {
                while i < self.anz_strings {
                    match self.ty(i) {
                        NF_SYMBOLTYPE_BLANK | NF_SYMBOLTYPE_STAR => {}
                        NF_KEY_GENERAL => {} // #77026# "General" is the same as "@"
                        t => {
                            if t != NF_SYMBOLTYPE_DEL || at(self.sym(i), 0)? != '@' {
                                self.type_array[i] = NF_SYMBOLTYPE_STRING;
                            }
                        }
                    }
                    pos += self.sym(i).len();
                    i += 1;
                }
            }
            NUMBERFORMAT_NUMBER
            | NUMBERFORMAT_PERCENT
            | NUMBERFORMAT_CURRENCY
            | NUMBERFORMAT_SCIENTIFIC
            | NUMBERFORMAT_FRACTION => {
                while i < self.anz_strings {
                    // (the `# ### #/#` special case only applies when the group separator is a space)
                    let t = self.ty(i);
                    if t == NF_SYMBOLTYPE_BLANK || t == NF_SYMBOLTYPE_STAR || t == NF_KEY_CCC || t == NF_KEY_GENERAL {
                        if t == NF_KEY_GENERAL {
                            self.thousand = FLAG_STANDARD_IN_FORMAT;
                        }
                        pos += self.sym(i).len();
                        i += 1;
                    } else if t == NF_SYMBOLTYPE_STRING || t > 0 {
                        // Strings or Keywords
                        if self.scanned_type == NUMBERFORMAT_SCIENTIFIC && t == NF_KEY_E {
                            // E+
                            if self.b_exp {
                                // double
                                return Ok(pos);
                            }
                            self.b_exp = true;
                            self.exp_pos = i;
                            if self.b_dec_sep {
                                self.cnt_post = counter;
                            } else {
                                self.cnt_pre = counter;
                            }
                            counter = 0;
                            self.type_array[i] = NF_SYMBOLTYPE_EXP;
                        } else if self.scanned_type == NUMBERFORMAT_FRACTION && at(self.sym(i), 0)? == ' ' {
                            if !self.b_blank && !self.b_frac {
                                // not double or behind /
                                if self.b_dec_sep && counter > 0 {
                                    // decimal places
                                    return Ok(pos); // error
                                }
                                self.b_blank = true;
                                self.blank_pos = i;
                                self.cnt_pre = counter;
                                counter = 0;
                            }
                            self.type_array[i] = NF_SYMBOLTYPE_FRACBLANK;
                        } else {
                            self.type_array[i] = NF_SYMBOLTYPE_STRING;
                        }
                        pos += self.sym(i).len();
                        i += 1;
                    } else if t == NF_SYMBOLTYPE_DEL {
                        let c_here = at(self.sym(i), 0)?;
                        // Handle not pre-known separators in switch.
                        let c_simplified = if string_equals_char(&f.thousand_sep, c_here)? {
                            ','
                        } else if string_equals_char(&f.decimal_sep, c_here)? {
                            '.'
                        } else {
                            c_here
                        };
                        match c_simplified {
                            '#' | '0' | '?' => {
                                if self.thousand > 0 {
                                    // #... #
                                    return Ok(pos); // error
                                }
                                self.type_array[i] = NF_SYMBOLTYPE_DIGIT;
                                pos += self.sym(i).len();
                                i += 1;
                                counter += 1;
                                while i < self.anz_strings && matches!(at(self.sym(i), 0)?, '#' | '0' | '?') {
                                    self.type_array[i] = NF_SYMBOLTYPE_DIGIT;
                                    pos += self.sym(i).len();
                                    counter += 1;
                                    i += 1;
                                }
                            }
                            '-' => {
                                if self.b_dec_sep
                                    && self.dec_pos + 1 == i as i32
                                    && self.ty(self.dec_pos as usize) == NF_SYMBOLTYPE_DECSEP
                                {
                                    // "0.--"
                                    self.type_array[i] = NF_SYMBOLTYPE_DIGIT;
                                    let r = i;
                                    pos += self.sym(i).len();
                                    i += 1;
                                    counter += 1;
                                    while i < self.anz_strings && at(self.sym(i), 0)? == '-' {
                                        // If more than two dashes are present in currency formats the last dash
                                        // will be interpreted literally as a minus sign. Has to be this ugly.
                                        if self.scanned_type == NUMBERFORMAT_CURRENCY
                                            && self.sym(r).len() >= 2
                                            && (i as i64 == self.last() || at(self.sym(i + 1), 0)? != '-')
                                        {
                                            break;
                                        }
                                        let add = self.sym(i).to_vec();
                                        self.str_array[r].extend(add.iter());
                                        pos += add.len();
                                        self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                        self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                        counter += 1;
                                        i += 1;
                                    }
                                } else {
                                    self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                    pos += self.sym(i).len();
                                    i += 1;
                                }
                            }
                            '.' | ',' | '\'' | ' ' => {
                                let c_sep = c_here; // remember
                                if string_equals_char(&old_thousand_sep, c_sep)? {
                                    // previous char with skip empty
                                    let c_pre = self.previous_char(i);
                                    if self.b_exp || self.b_blank || self.b_frac {
                                        // after E, / or ' ' (the group separator is not a space)
                                        pos += self.sym(i).len();
                                        self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                        self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                        i += 1; // eat it
                                    } else if i > 0
                                        && (i as i64) < self.last()
                                        && (c_pre == '#' || c_pre == '0')
                                        && matches!(self.next_char(i), '#' | '0')
                                    {
                                        // #,#
                                        pos += self.sym(i).len();
                                        if !self.b_thousand {
                                            // only once
                                            self.b_thousand = true;
                                            // (cThousandFill, unused)
                                            at(self.sym(i + 1), 0)?;
                                        }
                                        // Eat it, will be reinserted at proper grouping positions further down.
                                        self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                        self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                        i += 1;
                                    } else if i > 0
                                        && (c_pre == '#' || c_pre == '0')
                                        && self.previous_type(i) == NF_SYMBOLTYPE_DIGIT
                                        && self.thousand < FLAG_STANDARD_IN_FORMAT
                                    {
                                        // #,,,, (the group separator is not a space)
                                        loop {
                                            self.thousand += 1;
                                            self.type_array[i] = NF_SYMBOLTYPE_THSEP;
                                            pos += self.sym(i).len();
                                            self.str_array[i] = f.thousand_sep.clone();
                                            i += 1;
                                            if !(i < self.anz_strings && *self.sym(i) == *old_thousand_sep) {
                                                break;
                                            }
                                        }
                                    } else {
                                        // any grsep
                                        self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                        let r = i;
                                        pos += self.sym(i).len();
                                        i += 1;
                                        while i < self.anz_strings && *self.sym(i) == *old_thousand_sep {
                                            let add = self.sym(i).to_vec();
                                            self.str_array[r].extend(add.iter());
                                            pos += add.len();
                                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                            i += 1;
                                        }
                                    }
                                } else if string_equals_char(&old_dec_sep, c_sep)? {
                                    if self.b_blank || self.b_frac {
                                        // . behind / or ' '
                                        return Ok(pos); // error
                                    } else if self.b_exp {
                                        // behind E
                                        pos += self.sym(i).len();
                                        self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                        self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                        i += 1; // eat it
                                    } else if self.b_dec_sep {
                                        // any .
                                        self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                        let r = i;
                                        pos += self.sym(i).len();
                                        i += 1;
                                        while i < self.anz_strings && *self.sym(i) == *old_dec_sep {
                                            let add = self.sym(i).to_vec();
                                            self.str_array[r].extend(add.iter());
                                            pos += add.len();
                                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                            i += 1;
                                        }
                                    } else {
                                        pos += self.sym(i).len();
                                        self.type_array[i] = NF_SYMBOLTYPE_DECSEP;
                                        self.str_array[i] = f.decimal_sep.clone();
                                        self.b_dec_sep = true;
                                        self.dec_pos = i as i32;
                                        self.cnt_pre = counter;
                                        counter = 0;
                                        i += 1;
                                    }
                                } else {
                                    // . without meaning
                                    if c_sep == ' '
                                        && self.scanned_type == NUMBERFORMAT_FRACTION
                                        && string_equals_char(self.sym(i), ' ')?
                                    {
                                        if !self.b_blank && !self.b_frac {
                                            // no dups or behind /
                                            if self.b_dec_sep && counter > 0 {
                                                // dec.
                                                return Ok(pos); // error
                                            }
                                            self.b_blank = true;
                                            self.blank_pos = i;
                                            self.cnt_pre = counter;
                                            counter = 0;
                                        }
                                        self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                        pos += self.sym(i).len();
                                    } else {
                                        self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                        let r = i;
                                        pos += self.sym(i).len();
                                        i += 1;
                                        while i < self.anz_strings && string_equals_char(self.sym(i), c_sep)? {
                                            let add = self.sym(i).to_vec();
                                            self.str_array[r].extend(add.iter());
                                            pos += add.len();
                                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                            i += 1;
                                        }
                                    }
                                }
                            }
                            '/' => {
                                if self.scanned_type == NUMBERFORMAT_FRACTION {
                                    if i == 0
                                        || (self.ty(i - 1) != NF_SYMBOLTYPE_DIGIT
                                            && self.ty(i - 1) != NF_SYMBOLTYPE_EMPTY)
                                    {
                                        return Ok(if pos != 0 { pos } else { 1 }); // /? not allowed
                                    } else if !self.b_frac || (self.b_dec_sep && counter > 0) {
                                        self.b_frac = true;
                                        self.cnt_post = counter;
                                        counter = 0;
                                        self.type_array[i] = NF_SYMBOLTYPE_FRAC;
                                        pos += self.sym(i).len();
                                        i += 1;
                                    } else {
                                        // / double or , in count
                                        return Ok(pos); // error
                                    }
                                } else {
                                    self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                    pos += self.sym(i).len();
                                    i += 1;
                                }
                            }
                            '[' => {
                                if self.scanned_type == NUMBERFORMAT_CURRENCY
                                    && (i as i64) < self.last()
                                    && self.ty(i + 1) == NF_SYMBOLTYPE_STRING
                                    && at(self.sym(i + 1), 0)? == '$'
                                {
                                    // [$DM-xxx]
                                    pos += self.sym(i).len(); // [
                                    self.type_array[i] = NF_SYMBOLTYPE_CURRDEL;
                                    i += 1;
                                    pos += self.sym(i).len(); // $
                                    let dollar = self.sym(i).to_vec();
                                    self.str_array[i - 1].extend(dollar); // [$
                                    self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                    self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                    i += 1;
                                    if i >= self.anz_strings {
                                        return Ok(pos); // error
                                    }
                                    pos += self.sym(i).len(); // DM
                                    let r = i;
                                    let mut p = i;
                                    self.type_array[i] = NF_SYMBOLTYPE_CURRENCY; // convert
                                    let mut had_dash = false;
                                    i += 1;
                                    while i < self.anz_strings && at(self.sym(i), 0)? != ']' {
                                        pos += self.sym(i).len();
                                        if had_dash {
                                            let add = self.sym(i).to_vec();
                                            self.str_array[p].extend(add);
                                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                        } else if at(self.sym(i), 0)? == '-' {
                                            had_dash = true;
                                            p = i;
                                            self.type_array[i] = NF_SYMBOLTYPE_CURREXT;
                                        } else {
                                            let add = self.sym(i).to_vec();
                                            self.str_array[p].extend(add);
                                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                        }
                                        i += 1;
                                    }
                                    if !self.sym(r).is_empty() && i < self.anz_strings && at(self.sym(i), 0)? == ']' {
                                        self.type_array[i] = NF_SYMBOLTYPE_CURRDEL;
                                        pos += self.sym(i).len();
                                        i += 1;
                                    } else {
                                        return Ok(pos); // error
                                    }
                                } else {
                                    self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                    pos += self.sym(i).len();
                                    i += 1;
                                }
                            }
                            _ => {
                                // Others Dels
                                if self.scanned_type == NUMBERFORMAT_PERCENT && c_here == '%' {
                                    self.type_array[i] = NF_SYMBOLTYPE_PERCENT;
                                } else {
                                    self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                }
                                pos += self.sym(i).len();
                                i += 1;
                            }
                        }
                    } else if self.scanned_type == NUMBERFORMAT_FRACTION && t == NF_SYMBOLTYPE_DIGIT {
                        // added part: a fixed denominator
                        let mut digit_str = self.sym(i).to_vec();
                        pos += self.sym(i).len();
                        i += 1;
                        counter += 1;
                        while i < self.anz_strings && (self.ty(i) == NF_SYMBOLTYPE_DIGIT || at(self.sym(i), 0)? == '0')
                        {
                            self.type_array[i] = NF_SYMBOLTYPE_DIGIT;
                            digit_str.extend(self.sym(i).iter());
                            pos += self.sym(i).len();
                            counter += 1;
                            i += 1;
                        }
                        if !digit_str.is_empty() {
                            self.exp_val = stoi(&digit_str)? as u32;
                        }
                    } else {
                        // unknown NF_SYMBOLTYPE_...
                        pos += self.sym(i).len();
                        i += 1;
                    }
                }
                if self.scanned_type == NUMBERFORMAT_FRACTION {
                    if self.b_frac {
                        self.cnt_exp = counter;
                    } else if self.b_blank {
                        self.cnt_post = counter;
                    } else {
                        self.cnt_pre = counter;
                    }
                } else if self.b_exp {
                    self.cnt_exp = counter;
                } else if self.b_dec_sep {
                    self.cnt_post = counter;
                } else {
                    self.cnt_pre = counter;
                }
                if self.b_thousand {
                    // Expansion of grouping separators
                    let max_pos = if self.b_frac {
                        if self.b_blank { self.blank_pos } else { 0 } // no grouping
                    } else if self.b_dec_sep {
                        // decimal separator present
                        self.dec_pos as usize
                    } else if self.b_exp {
                        // 'E' exponent present
                        self.exp_pos
                    } else {
                        // up to end
                        i
                    };
                    // Insert separators at proper positions.
                    let mut count: usize = 0;
                    let mut grouping = DigitGroupingIterator::new(&f.digit_grouping);
                    let mut first_digit_symbol = max_pos;
                    let mut first_grouping_symbol = max_pos;
                    i = max_pos;
                    while i > 0 {
                        i -= 1;
                        if self.ty(i) == NF_SYMBOLTYPE_DIGIT {
                            first_digit_symbol = i;
                            count += self.sym(i).len();
                            // Insert separator only if not leftmost symbol.
                            if i > 0 && count as i64 >= i64::from(grouping.get_pos()) {
                                if !self.insert_symbol(&mut i, NF_SYMBOLTYPE_THSEP, &f.thousand_sep) {
                                    // nPos isn't correct here, but signals error
                                    return Ok(pos);
                                }
                                // i may have been decremented by 1
                                first_digit_symbol = i + 1;
                                first_grouping_symbol = i;
                                grouping.advance();
                            }
                        }
                    }
                    // Generated something like "string",000; remove separator again.
                    if first_grouping_symbol < first_digit_symbol {
                        self.set_ty(first_grouping_symbol, NF_SYMBOLTYPE_EMPTY)?;
                        self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                    }
                }
                // Combine digits into groups to save memory (Info will be copied later, taking only non-empty
                // symbols).
                i = 0;
                while i < self.anz_strings {
                    if self.ty(i) == NF_SYMBOLTYPE_DIGIT {
                        let r = i;
                        loop {
                            i += 1;
                            if !(i < self.anz_strings && self.ty(i) == NF_SYMBOLTYPE_DIGIT) {
                                break;
                            }
                            let add = self.sym(i).to_vec();
                            self.str_array[r].extend(add);
                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                        }
                    }
                    i += 1;
                }
            }
            NUMBERFORMAT_DATE => {
                while i < self.anz_strings {
                    match self.ty(i) {
                        NF_SYMBOLTYPE_BLANK | NF_SYMBOLTYPE_STAR | NF_SYMBOLTYPE_STRING => {
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        NF_SYMBOLTYPE_DEL => {
                            if *self.sym(i) == *old_date_sep {
                                self.type_array[i] = NF_SYMBOLTYPE_DATESEP;
                                pos += self.sym(i).len();
                                i += 1;
                            } else {
                                // FinalScanGetCalendar() always returns 0
                                self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                pos += self.sym(i).len();
                                i += 1;
                            }
                        }
                        NF_KEY_M | NF_KEY_MM | NF_KEY_MMM | NF_KEY_MMMM | NF_KEY_MMMMM | NF_KEY_Q | NF_KEY_QQ
                        | NF_KEY_D | NF_KEY_DD | NF_KEY_DDD | NF_KEY_DDDD | NF_KEY_YY | NF_KEY_YYYY | NF_KEY_NN
                        | NF_KEY_NNN | NF_KEY_NNNN | NF_KEY_WW | NF_KEY_AAA | NF_KEY_AAAA | NF_KEY_EC | NF_KEY_EEC
                        | NF_KEY_G | NF_KEY_GG | NF_KEY_GGG | NF_KEY_R | NF_KEY_RR => {
                            let t = self.ty(i);
                            self.str_array[i] = self.keywords[t as usize].clone(); // tTtT -> TTTT
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        _ => {
                            // other keywords
                            self.type_array[i] = NF_SYMBOLTYPE_STRING;
                            pos += self.sym(i).len();
                            i += 1;
                        }
                    }
                }
            }
            NUMBERFORMAT_TIME => {
                while i < self.anz_strings {
                    match self.ty(i) {
                        NF_SYMBOLTYPE_BLANK | NF_SYMBOLTYPE_STAR => {
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        NF_SYMBOLTYPE_DEL => match at(self.sym(i), 0)? {
                            '0' => {
                                if self.is_100sec_zero(i, self.b_dec_sep) {
                                    self.b_dec_sep = true;
                                    self.type_array[i] = NF_SYMBOLTYPE_DIGIT;
                                    let r = i;
                                    i += 1;
                                    pos += self.sym(i).len();
                                    counter += 1;
                                    while i < self.anz_strings && at(self.sym(i), 0)? == '0' {
                                        let add = self.sym(i).to_vec();
                                        self.str_array[r].extend(add.iter());
                                        pos += add.len();
                                        self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                        self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                        counter += 1;
                                        i += 1;
                                    }
                                } else {
                                    return Ok(pos);
                                }
                            }
                            '#' | '?' => return Ok(pos),
                            '[' => {
                                if self.b_thousand {
                                    // double
                                    return Ok(pos);
                                }
                                self.b_thousand = true; // at time free
                                let c_char = self.next_char(i).to_ascii_uppercase();
                                if c_char == old_key_h {
                                    self.thousand = 1; // H
                                } else if c_char == old_key_mi {
                                    self.thousand = 2; // M
                                } else if c_char == old_key_s {
                                    self.thousand = 3; // S
                                } else {
                                    return Ok(pos);
                                }
                                pos += self.sym(i).len();
                                i += 1;
                            }
                            ']' => {
                                if !self.b_thousand {
                                    // no [ before
                                    return Ok(pos);
                                }
                                pos += self.sym(i).len();
                                i += 1;
                            }
                            _ => {
                                pos += self.sym(i).len();
                                if *self.sym(i) == *old_time_sep {
                                    self.type_array[i] = NF_SYMBOLTYPE_TIMESEP;
                                } else if *self.sym(i) == *old_time100sec_sep {
                                    self.b_dec_sep = true;
                                    self.type_array[i] = NF_SYMBOLTYPE_TIME100SECSEP;
                                } else {
                                    self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                }
                                i += 1;
                            }
                        },
                        NF_SYMBOLTYPE_STRING => {
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        NF_KEY_AMPM | NF_KEY_AP => {
                            self.b_exp = true; // abused for A/P
                            let t = self.ty(i);
                            self.str_array[i] = self.keywords[t as usize].clone(); // tTtT -> TTTT
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        NF_KEY_MI | NF_KEY_MMI | NF_KEY_H | NF_KEY_HH | NF_KEY_S | NF_KEY_SS => {
                            let t = self.ty(i);
                            self.str_array[i] = self.keywords[t as usize].clone(); // tTtT -> TTTT
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        _ => {
                            // other keywords
                            self.type_array[i] = NF_SYMBOLTYPE_STRING;
                            pos += self.sym(i).len();
                            i += 1;
                        }
                    }
                }
                self.cnt_post = counter; // counter of zeros
                if self.b_exp {
                    self.cnt_exp = 1; // notes AM/PM
                }
            }
            NUMBERFORMAT_DATETIME => {
                let mut time_part = false;
                while i < self.anz_strings {
                    match self.ty(i) {
                        NF_SYMBOLTYPE_BLANK | NF_SYMBOLTYPE_STAR | NF_SYMBOLTYPE_STRING => {
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        NF_SYMBOLTYPE_DEL => {
                            // FinalScanGetCalendar() always returns 0
                            match at(self.sym(i), 0)? {
                                '0' => {
                                    if time_part && self.is_100sec_zero(i, self.b_dec_sep) {
                                        self.b_dec_sep = true;
                                        self.type_array[i] = NF_SYMBOLTYPE_DIGIT;
                                        let r = i;
                                        i += 1;
                                        pos += self.sym(i).len();
                                        counter += 1;
                                        while i < self.anz_strings && at(self.sym(i), 0)? == '0' {
                                            let add = self.sym(i).to_vec();
                                            self.str_array[r].extend(add.iter());
                                            pos += add.len();
                                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                                            counter += 1;
                                            i += 1;
                                        }
                                    } else {
                                        return Ok(pos);
                                    }
                                }
                                '#' | '?' => return Ok(pos),
                                _ => {
                                    pos += self.sym(i).len();
                                    if time_part {
                                        if *self.sym(i) == *old_time_sep {
                                            self.type_array[i] = NF_SYMBOLTYPE_TIMESEP;
                                        } else if *self.sym(i) == *old_time100sec_sep {
                                            self.b_dec_sep = true;
                                            self.type_array[i] = NF_SYMBOLTYPE_TIME100SECSEP;
                                        } else {
                                            self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                        }
                                    } else if *self.sym(i) == *old_date_sep {
                                        self.type_array[i] = NF_SYMBOLTYPE_DATESEP;
                                    } else {
                                        self.type_array[i] = NF_SYMBOLTYPE_STRING;
                                    }
                                    i += 1;
                                }
                            }
                        }
                        NF_KEY_AMPM | NF_KEY_AP => {
                            time_part = true;
                            self.b_exp = true; // abused for A/P
                            let t = self.ty(i);
                            self.str_array[i] = self.keywords[t as usize].clone(); // tTtT -> TTTT
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        NF_KEY_MI | NF_KEY_MMI | NF_KEY_H | NF_KEY_HH | NF_KEY_S | NF_KEY_SS => {
                            time_part = true;
                            let t = self.ty(i);
                            self.str_array[i] = self.keywords[t as usize].clone(); // tTtT -> TTTT
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        NF_KEY_M | NF_KEY_MM | NF_KEY_MMM | NF_KEY_MMMM | NF_KEY_MMMMM | NF_KEY_Q | NF_KEY_QQ
                        | NF_KEY_D | NF_KEY_DD | NF_KEY_DDD | NF_KEY_DDDD | NF_KEY_YY | NF_KEY_YYYY | NF_KEY_NN
                        | NF_KEY_NNN | NF_KEY_NNNN | NF_KEY_WW | NF_KEY_AAA | NF_KEY_AAAA | NF_KEY_EC | NF_KEY_EEC
                        | NF_KEY_G | NF_KEY_GG | NF_KEY_GGG | NF_KEY_R | NF_KEY_RR => {
                            time_part = false;
                            let t = self.ty(i);
                            self.str_array[i] = self.keywords[t as usize].clone(); // tTtT -> TTTT
                            pos += self.sym(i).len();
                            i += 1;
                        }
                        _ => {
                            // other keywords
                            self.type_array[i] = NF_SYMBOLTYPE_STRING;
                            pos += self.sym(i).len();
                            i += 1;
                        }
                    }
                }
                self.cnt_post = counter; // decimals (100th seconds)
                if self.b_exp {
                    self.cnt_exp = 1; // notes AM/PM
                }
            }
            _ => {}
        }
        if (self.scanned_type == NUMBERFORMAT_SCIENTIFIC && (self.cnt_pre + self.cnt_post == 0 || self.cnt_exp == 0))
            || (self.scanned_type == NUMBERFORMAT_FRACTION && (self.cnt_exp > 8 || self.cnt_exp == 0))
        {
            return Ok(pos);
        }

        // concatenate strings, remove quotes for output, and rebuild the format string
        string.clear();
        i = 0;
        while i < self.anz_strings {
            match self.ty(i) {
                NF_SYMBOLTYPE_STRING => {
                    let mut string_pos = string.len();
                    let mut arr_pos: usize = 0;
                    let i_pos = i;
                    loop {
                        let sym = self.sym(i).to_vec();
                        if sym.len() == 2 && at(&sym, 0)? == '\\' {
                            // Unescape some simple forms of symbols even in the UI visible string to prevent
                            // duplicates that differ only in notation, originating from import.
                            let c = at(&sym, 1)?;
                            let st = self.scanned_type;
                            match c {
                                '+' | '-' => string.push(c),
                                ' ' | '.' | '/' => {
                                    // the C++ keeps the escape in four separate branches, tested in this order
                                    let keep_escaped = ((st & NUMBERFORMAT_DATE) == 0
                                        && (string_equals_char(&f.thousand_sep, c)?
                                            || string_equals_char(&f.decimal_sep, c)?
                                            || (c == ' ' && string_equals_char(&f.thousand_sep, '\u{a0}')?)))
                                        || ((st & NUMBERFORMAT_DATE) != 0 && string_equals_char(&f.date_sep, c)?)
                                        || ((st & NUMBERFORMAT_TIME) != 0
                                            && (string_equals_char(&f.time_sep, c)?
                                                || string_equals_char(&f.time100sec_sep, c)?))
                                        || (st & NUMBERFORMAT_FRACTION) != 0;
                                    if keep_escaped {
                                        string.extend(sym.iter());
                                    } else {
                                        string.push(c);
                                    }
                                }
                                _ => string.extend(sym.iter()),
                            }
                        } else {
                            string.extend(sym.iter());
                        }
                        // update currency up to quoted string
                        if remove_quotes(self.sym_mut(i)?)? > 0 && self.scanned_type == NUMBERFORMAT_CURRENCY {
                            // dM -> DM or DM -> $ in old automatic currency formats
                            self.replace_currency(
                                string,
                                i_pos,
                                arr_pos,
                                string_pos,
                                &old_cur_string,
                                &old_cur_symbol,
                            )?;
                            string_pos = string.len();
                            arr_pos = if i_pos == i {
                                self.sym(i_pos).len()
                            } else {
                                self.sym(i_pos).len() + self.sym(i).len()
                            };
                        }
                        if i_pos != i {
                            let add = self.sym(i).to_vec();
                            self.str_array[i_pos].extend(add);
                            self.type_array[i] = NF_SYMBOLTYPE_EMPTY;
                            self.anz_res_strings = self.anz_res_strings.saturating_sub(1);
                        }
                        i += 1;
                        if !(i < self.anz_strings && self.ty(i) == NF_SYMBOLTYPE_STRING) {
                            break;
                        }
                    }
                    if i < self.anz_strings {
                        i -= 1; // enter switch on next symbol again
                    }
                    if self.scanned_type == NUMBERFORMAT_CURRENCY && string_pos < string.len() {
                        // same as above, since last RemoveQuotes
                        self.replace_currency(string, i_pos, arr_pos, string_pos, &old_cur_string, &old_cur_symbol)?;
                    }
                }
                NF_SYMBOLTYPE_CURRENCY => {
                    string.extend(self.sym(i).to_vec());
                    remove_quotes(self.sym_mut(i)?)?;
                }
                NF_SYMBOLTYPE_EMPTY => {}
                _ => {
                    string.extend(self.sym(i).to_vec());
                }
            }
            i += 1;
        }
        Ok(0)
    }

    /// The currency update of `FinalScan`: the symbol `old_cur_string` found in `sStrArray[i_pos]` from `arr_pos`
    /// is replaced with `cur` there and in the rebuilt format string from `string_pos`.
    fn replace_currency(
        &mut self,
        string: &mut WStr,
        i_pos: usize,
        arr_pos: usize,
        string_pos: usize,
        old_cur_string: &[char],
        cur: &[char],
    ) -> R<()> {
        let tmp = upper(&substr(self.sym(i_pos), arr_pos, None)?);
        let cpos = pos16(find(&tmp, old_cur_string, 0));
        if cpos != STRING_NOTFOUND {
            replace(self.sym_mut(i_pos)?, arr_pos + cpos, old_cur_string.len(), cur)?;
            replace(string, string_pos + cpos, old_cur_string.len(), cur)?;
        }
        Ok(())
    }

    /// `ImpSvNumberformatScan::ScanFormat`: 0 if ok, else the error position. `string` is rebuilt.
    pub fn scan_format(&mut self, string: &mut WStr) -> R<usize> {
        let mut res = self.symbol_division(string)?; // lexical analysis
        if res == 0 {
            res = self.scan_type()?; // Format type detection
        }
        if res == 0 {
            res = self.final_scan(string)?; // Type-dependent End Analysis
        }
        Ok(res) // res = Control position, res = 0 => Format ok
    }

    /// `ImpSvNumberformatScan::CopyInfo`.
    pub fn copy_info(&self, info: &mut ImpSvNumberformatInfo, anz: usize) {
        let mut i = 0;
        let mut j = 0;
        while i < anz && j < NF_MAX_FORMAT_SYMBOLS {
            if self.type_array[j] != NF_SYMBOLTYPE_EMPTY {
                if i < info.str_array.len() {
                    info.str_array[i] = self.str_array[j].clone();
                    info.type_array[i] = self.type_array[j];
                }
                i += 1;
            }
            j += 1;
        }
        info.scanned_type = self.scanned_type;
        info.b_thousand = self.b_thousand;
        info.thousand = self.thousand;
        info.cnt_pre = self.cnt_pre;
        info.cnt_post = self.cnt_post;
        info.cnt_exp = self.cnt_exp;
        info.exp_val = self.exp_val;
    }
}

/// `rStr.replace(nPos, nLen, rWith)`.
fn replace(s: &mut WStr, pos: usize, len: usize, with: &[char]) -> R<()> {
    if pos > s.len() {
        return Err(Thrown);
    }
    let end = pos.saturating_add(len).min(s.len());
    s.splice(pos..end, with.iter().copied());
    Ok(())
}

/// `ImpSvNumberformatScan::RemoveQuotes`.
fn remove_quotes(s: &mut WStr) -> R<usize> {
    if s.len() > 1 {
        let c = at(s, 0)?;
        let n = s.len() - 1;
        if c == '"' && at(s, n)? == '"' {
            erase(s, n, Some(1))?;
            erase(s, 0, Some(1))?;
            return Ok(2);
        } else if c == '\\' {
            erase(s, 0, Some(1))?;
            return Ok(1);
        }
    }
    Ok(0)
}

/// `lcl_extractStandardGeneralName`: the name of General, Standard, Whatever, ignoring leading modifiers such as
/// [NatNum1].
fn lcl_extract_standard_general_name(code: &[char]) -> WStr {
    let mut p = 0;
    let mut beg = 0; // name begins here
    let mut b_mod = false;
    let mut done = false;
    while p < code.len() && !done {
        match code[p] {
            '[' => b_mod = true,
            ']' if b_mod => {
                b_mod = false;
                beg = p + 1;
            }
            ';' if !b_mod => {
                done = true;
                p = p.wrapping_sub(1); // put back, increment by one follows
            }
            _ => {}
        }
        p = p.wrapping_add(1);
        if b_mod {
            beg = p;
        }
    }
    if beg < p { code[beg..p].to_vec() } else { WStr::new() }
}
