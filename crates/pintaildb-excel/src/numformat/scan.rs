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

// Ported from pintaildb-excel src/excel/numformat/nf_zformat.cpp (the "zforfind.cxx" part) and include/nf_zformat.h
// @ 253b166: `ImpSvNumberInputScan`, the input scanner, which the format code parser uses to read the value of a
// condition such as `[>100]`.
//
// The format parser only calls `IsNumberFormat` without a format to match against (`pFormat == NULL`), so the
// matching against a format (`ScanStringNumFor`, `nMatchedAllStrings` beyond `nMatchedVirgin`) is not ported: it
// never matches. The parser keeps a condition value only if it scans as a number or in scientific notation, so the
// values of dates and times are not computed; only the parts of `GetDateRef` and `GetTimeRef` that decide the result
// or can throw (`std::stoi`) are ported.

use super::locale::LocaleData;
use super::zformat::{
    NUMBERFORMAT_CURRENCY, NUMBERFORMAT_DATE, NUMBERFORMAT_DATETIME, NUMBERFORMAT_DEFINED, NUMBERFORMAT_FRACTION,
    NUMBERFORMAT_LOGICAL, NUMBERFORMAT_NUMBER, NUMBERFORMAT_PERCENT, NUMBERFORMAT_SCIENTIFIC, NUMBERFORMAT_TEXT,
    NUMBERFORMAT_TIME, NUMBERFORMAT_UNDEFINED,
};
use super::{R, WStr, erase_leading_chars, erase_trailing_chars, stoi, to_upper, upper, w};

/// `SV_MAX_ANZ_INPUT_STRINGS`.
const SV_MAX_ANZ_INPUT_STRINGS: usize = 20;

const MATCHED_VIRGIN: u8 = 0x08;

/// `ImpSvNumberInputScan`.
pub(crate) struct ImpSvNumberInputScan<'a> {
    formatter: &'a LocaleData,
    upper_month_text: Vec<WStr>,
    upper_abbrev_month_text: Vec<WStr>,
    upper_day_text: Vec<WStr>,
    upper_abbrev_day_text: Vec<WStr>,
    upper_curr_symbol: WStr,
    true_string: WStr,
    false_string: WStr,
    str_array: Vec<WStr>,
    is_num: [bool; SV_MAX_ANZ_INPUT_STRINGS],
    n_nums: [usize; SV_MAX_ANZ_INPUT_STRINGS],
    anz_strings: usize,
    anz_nums: usize,
    dec_sep_in_date_seps: bool,
    matched_all_strings: u8,
    sign: i32,
    month: i16,
    month_pos: i16,
    time_pos: usize,
    dec_pos: i16,
    neg_check: i16,
    e_sign: i16,
    am_pm: i16,
    logical: i16,
    thousand: usize,
    pos_thousand_string: usize,
    scanned_type: i16,
    set_type: i16,
    may_be_iso8601: u8,
}

/// `ImpSvNumberInputScan::MyIsdigit`.
fn my_isdigit(c: char) -> bool {
    c.is_ascii_digit()
}

/// `ImpSvNumberInputScan::StringContains`: whether `what` is in `s` at `pos`.
fn string_contains(what: &[char], s: &[char], pos: usize) -> bool {
    if what.is_empty() || pos >= s.len() || what[0] != s[pos] {
        return false;
    }
    pos + what.len() <= s.len() && s[pos..pos + what.len()] == *what
}

/// `ImpSvNumberInputScan::SkipChar`.
fn skip_char(c: char, s: &[char], pos: &mut usize) -> bool {
    if *pos < s.len() && s[*pos] == c {
        *pos += 1;
        return true;
    }
    false
}

/// `ImpSvNumberInputScan::SkipBlanks`.
fn skip_blanks(s: &[char], pos: &mut usize) {
    while *pos < s.len() && s[*pos] == ' ' {
        *pos += 1;
    }
}

/// `ImpSvNumberInputScan::SkipString`.
fn skip_string(what: &[char], s: &[char], pos: &mut usize) -> bool {
    if string_contains(what, s, *pos) {
        *pos += what.len();
        return true;
    }
    false
}

/// `ImpSvNumberInputScan::StringToDouble`.
fn string_to_double(s: &[char], force_fraction: bool) -> f64 {
    let mut num = 0.0;
    let mut frac = 0.0;
    let mut exp: i32 = 0;
    let mut pre_sep = !force_fraction;
    for &c in s {
        if c == '.' {
            pre_sep = false;
        } else if pre_sep {
            num = num * 10.0 + f64::from(c as i32 - '0' as i32);
        } else {
            frac = frac * 10.0 + f64::from(c as i32 - '0' as i32);
            exp -= 1;
        }
    }
    if frac != 0.0 {
        return num + frac * 10f64.powf(f64::from(exp));
    }
    num
}

/// `std::stod` of the mantissa and exponent the scanner assembled (digits, an optional '.', 'E', an optional '-',
/// digits): `None` where `std::stod` throws `std::out_of_range`, which glibc's `strtod` reports for overflow and for
/// results that underflow to a subnormal or zero.
fn stod(s: &[char]) -> Option<f64> {
    let text: String = s.iter().collect();
    let v: f64 = text.parse().ok()?;
    if v.is_infinite() {
        return None;
    }
    if v == 0.0 || v.is_subnormal() {
        // ERANGE unless the mantissa itself is zero
        let mantissa_nonzero = s
            .iter()
            .take_while(|&&c| c != 'E')
            .any(|&c| c.is_ascii_digit() && c != '0');
        if mantissa_nonzero {
            return None;
        }
    }
    Some(v)
}

impl<'a> ImpSvNumberInputScan<'a> {
    /// `ImpSvNumberInputScan::ImpSvNumberInputScan` (`Reset`, `ChangeIntl`, `InitText`, and the boolean keywords of
    /// the format scanner).
    pub fn new(formatter: &'a LocaleData) -> Self {
        let mut s = ImpSvNumberInputScan {
            formatter,
            upper_month_text: Vec::new(),
            upper_abbrev_month_text: Vec::new(),
            upper_day_text: Vec::new(),
            upper_abbrev_day_text: Vec::new(),
            upper_curr_symbol: WStr::new(),
            true_string: WStr::new(),
            false_string: WStr::new(),
            str_array: vec![WStr::new(); SV_MAX_ANZ_INPUT_STRINGS],
            is_num: [false; SV_MAX_ANZ_INPUT_STRINGS],
            n_nums: [SV_MAX_ANZ_INPUT_STRINGS - 1; SV_MAX_ANZ_INPUT_STRINGS],
            anz_strings: 0,
            anz_nums: 0,
            dec_sep_in_date_seps: false,
            matched_all_strings: MATCHED_VIRGIN,
            sign: 0,
            month: 0,
            month_pos: 0,
            time_pos: 0,
            dec_pos: 0,
            neg_check: 0,
            e_sign: 0,
            am_pm: 0,
            logical: 0,
            thousand: 0,
            pos_thousand_string: 0,
            scanned_type: NUMBERFORMAT_UNDEFINED,
            set_type: NUMBERFORMAT_UNDEFINED,
            may_be_iso8601: 0,
        };
        s.reset();
        s.change_intl();
        s.init_text();
        // ImpSvNumberformatScan::InitSpecialKeyword(NF_KEY_TRUE / NF_KEY_FALSE)
        s.true_string = upper(&formatter.reserved_word(0));
        if s.true_string.is_empty() {
            s.true_string = w("true");
        }
        s.false_string = upper(&formatter.reserved_word(1));
        if s.false_string.is_empty() {
            s.false_string = w("false");
        }
        s
    }

    /// `ImpSvNumberInputScan::Reset`.
    fn reset(&mut self) {
        for i in 0..SV_MAX_ANZ_INPUT_STRINGS {
            self.str_array[i].clear();
            self.n_nums[i] = SV_MAX_ANZ_INPUT_STRINGS - 1;
            self.is_num[i] = false;
        }
        self.month = 0;
        self.month_pos = 0;
        self.time_pos = 0;
        self.sign = 0;
        self.e_sign = 0;
        self.dec_pos = 0;
        self.neg_check = 0;
        self.anz_strings = 0;
        self.anz_nums = 0;
        self.thousand = 0;
        self.scanned_type = NUMBERFORMAT_UNDEFINED;
        self.am_pm = 0;
        self.pos_thousand_string = 0;
        self.logical = 0;
        self.matched_all_strings = MATCHED_VIRGIN;
        self.may_be_iso8601 = 0;
    }

    /// `ImpSvNumberInputScan::ChangeIntl`.
    fn change_intl(&mut self) {
        let dec = self.formatter.decimal_sep[0];
        self.dec_sep_in_date_seps = dec == '-' || dec == '/' || dec == '.' || dec == self.formatter.date_sep[0];
        self.upper_curr_symbol.clear();
    }

    /// `ImpSvNumberInputScan::InitText`.
    fn init_text(&mut self) {
        let f = self.formatter;
        let months = f.months_of_year_size() as i16;
        self.upper_month_text = (0..months).map(|j| upper(&f.months_of_year_full_name(j))).collect();
        self.upper_abbrev_month_text = (0..months).map(|j| upper(&f.months_of_year_abbrv_name(j))).collect();
        let days = f.day_of_week_size() as i16;
        self.upper_day_text = (0..days).map(|j| upper(&f.day_of_week_full_name(j))).collect();
        self.upper_abbrev_day_text = (0..days).map(|j| upper(&f.day_of_week_abbrv_name(j))).collect();
    }

    /// `ImpSvNumberInputScan::NextNumberStringSymbol`: the next run of digits or of other characters.
    fn next_number_string_symbol(s: &[char], pos: &mut usize) -> (bool, WStr) {
        let start = *pos;
        if start >= s.len() || s[start] == '\0' {
            return (false, WStr::new());
        }
        let is_number = my_isdigit(s[start]);
        let mut end = start + 1;
        while end < s.len() && s[end] != '\0' && my_isdigit(s[end]) == is_number {
            end += 1;
        }
        *pos = end;
        (is_number, s[start..end].to_vec())
    }

    /// `ImpSvNumberInputScan::SkipThousands`: concatenate ",000,23" blocks to "00023".
    fn skip_thousands(&self, s: &[char], pos: &mut usize, symbol: &mut WStr) -> bool {
        let mut res = false;
        let th_sep = &self.formatter.thousand_sep;
        let mut here = *pos;
        #[derive(PartialEq)]
        enum State {
            Start,
            GetValue,
            Stop,
        }
        let mut state = State::Start;
        let mut counter = 0usize; // counts 3 digits
        while here < s.len() && s[here] != '\0' && state != State::Stop {
            let c = s[here];
            here += 1;
            match state {
                State::Start => {
                    if s[here - 1..].starts_with(th_sep) && !th_sep.is_empty() {
                        counter = 0;
                        state = State::GetValue;
                        here += th_sep.len() - 1;
                    } else {
                        state = State::Stop;
                        here -= 1;
                    }
                }
                State::GetValue => {
                    if my_isdigit(c) {
                        symbol.push(c);
                        counter += 1;
                        if counter == 3 {
                            state = State::Start;
                            res = true; // .000 combination found
                        }
                    } else {
                        state = State::Stop;
                        here -= 1;
                    }
                }
                State::Stop => {}
            }
        }
        if state == State::GetValue {
            // break with less than 3 digits
            if counter > 0 {
                symbol.truncate(symbol.len() - counter);
            }
            here -= counter + th_sep.len(); // put back ThSep also
        }
        *pos = here;
        res
    }

    /// `ImpSvNumberInputScan::NumberStringDivision`.
    fn number_string_division(&mut self, s: &[char]) {
        let mut pos = 0;
        while pos < s.len() && self.anz_strings < SV_MAX_ANZ_INPUT_STRINGS {
            let (is_number, symbol) = Self::next_number_string_symbol(s, &mut pos);
            let i = self.anz_strings;
            self.str_array[i] = symbol;
            if is_number {
                self.is_num[i] = true;
                self.n_nums[self.anz_nums] = i;
                self.anz_nums += 1;
                if i >= SV_MAX_ANZ_INPUT_STRINGS - 7 && self.pos_thousand_string == 0 {
                    let mut symbol = std::mem::take(&mut self.str_array[i]);
                    if self.skip_thousands(s, &mut pos, &mut symbol) {
                        self.pos_thousand_string = i;
                    }
                    self.str_array[i] = symbol;
                }
            } else {
                self.is_num[i] = false;
            }
            self.anz_strings += 1;
        }
    }

    /// `ImpSvNumberInputScan::GetThousandSep`: recognizes exactly ",111" as group separator.
    fn get_thousand_sep(&self, s: &[char], pos: &mut usize, string_pos: usize) -> bool {
        let sep = &self.formatter.thousand_sep;
        // Is it an ordinary space instead of a non-breaking space?
        let space_break = sep.first() == Some(&'\u{a0}') && s.first() == Some(&' ') && sep.len() == 1 && s.len() == 1;
        if !((*s == **sep || space_break)
            && (string_pos as i64) < self.anz_strings as i64 - 1
            && self.is_num[string_pos + 1])
        {
            return false;
        }
        let mut grouping = super::calendar::DigitGroupingIterator::new(&self.formatter.digit_grouping);
        // Match ,### in {3} or ,## in {3,2}
        let len = self.str_array[string_pos + 1].len() as i32;
        if len == grouping.get() || len == grouping.advance().get() || self.pos_thousand_string == string_pos + 1 {
            *pos += sep.len();
            return true;
        }
        false
    }

    /// `ImpSvNumberInputScan::GetLogical`.
    fn get_logical(&self, s: &[char]) -> i16 {
        if *s == *self.true_string {
            1
        } else if *s == *self.false_string {
            -1
        } else {
            0
        }
    }

    /// `ImpSvNumberInputScan::GetMonth`.
    fn get_month(&self, s: &[char], pos: &mut usize) -> i16 {
        // #102136# The correct English form of month September abbreviated is SEPT, but almost every data
        // contains SEP instead.
        let sept_correct = w("SEPT");
        let sep_shortened = w("SEP");
        if s.len() > *pos {
            for i in 0..self.upper_month_text.len() {
                if string_contains(&self.upper_month_text[i], s, *pos) {
                    // full names first
                    *pos += self.upper_month_text[i].len();
                    return i as i16 + 1;
                } else if string_contains(&self.upper_abbrev_month_text[i], s, *pos) {
                    // abbreviated
                    *pos += self.upper_abbrev_month_text[i].len();
                    return -(i as i16 + 1);
                } else if i == 8
                    && self.upper_abbrev_month_text[i] == sept_correct
                    && string_contains(&sep_shortened, s, *pos)
                {
                    *pos += sep_shortened.len();
                    return -(i as i16 + 1);
                }
            }
        }
        0
    }

    /// `ImpSvNumberInputScan::GetDayOfWeek`.
    fn get_day_of_week(&self, s: &[char], pos: &mut usize) -> i32 {
        if s.len() > *pos {
            for i in 0..self.upper_day_text.len() {
                if string_contains(&self.upper_day_text[i], s, *pos) {
                    // full names first
                    *pos += self.upper_day_text[i].len();
                    return i as i32 + 1;
                }
                if string_contains(&self.upper_abbrev_day_text[i], s, *pos) {
                    // abbreviated
                    *pos += self.upper_abbrev_day_text[i].len();
                    return -(i as i32 + 1);
                }
            }
        }
        0
    }

    /// `ImpSvNumberInputScan::GetCurrency` (no format to match against).
    fn get_currency(&mut self, s: &[char], pos: &mut usize) -> bool {
        if s.len() > *pos {
            if self.upper_curr_symbol.is_empty() {
                self.upper_curr_symbol = self.formatter.curr_symbol.clone();
                to_upper(&mut self.upper_curr_symbol);
            }
            if string_contains(&self.upper_curr_symbol, s, *pos) {
                *pos += self.upper_curr_symbol.len();
                return true;
            }
        }
        false
    }

    /// `ImpSvNumberInputScan::GetTimeAmPm`.
    fn get_time_am_pm(&mut self, s: &[char], pos: &mut usize) -> bool {
        if s.len() > *pos {
            let am = upper(&self.formatter.time_am);
            let pm = upper(&self.formatter.time_pm);
            if string_contains(&am, s, *pos) {
                self.am_pm = 1;
                *pos += self.formatter.time_am.len();
                return true;
            } else if string_contains(&pm, s, *pos) {
                self.am_pm = -1;
                *pos += self.formatter.time_pm.len();
                return true;
            }
        }
        false
    }

    /// `ImpSvNumberInputScan::GetDecSep`: the rest of the string must be the separator.
    fn get_dec_sep(&self, s: &[char], pos: &mut usize) -> bool {
        if s.len() > *pos {
            let sep = &self.formatter.decimal_sep;
            if s[*pos..] == **sep {
                *pos += sep.len();
                return true;
            }
        }
        false
    }

    /// `ImpSvNumberInputScan::GetTime100SecSep`.
    fn get_time100sec_sep(&self, s: &[char], pos: &mut usize) -> bool {
        if s.len() > *pos {
            let sep = &self.formatter.time100sec_sep;
            if s[*pos..] == **sep {
                *pos += sep.len();
                return true;
            }
        }
        false
    }

    /// `ImpSvNumberInputScan::GetSign`.
    fn get_sign(&mut self, s: &[char], pos: &mut usize) -> i32 {
        if s.len() > *pos {
            match s[*pos] {
                '+' => {
                    *pos += 1;
                    return 1;
                }
                '(' => {
                    // '(' similar to '-' ?!?
                    self.neg_check = 1;
                    *pos += 1;
                    return -1;
                }
                '-' => {
                    *pos += 1;
                    return -1;
                }
                _ => {}
            }
        }
        0
    }

    /// `ImpSvNumberInputScan::GetESign`.
    fn get_e_sign(s: &[char], pos: &mut usize) -> i16 {
        if s.len() > *pos {
            match s[*pos] {
                '+' => {
                    *pos += 1;
                    return 1;
                }
                '-' => {
                    *pos += 1;
                    return -1;
                }
                _ => {}
            }
        }
        0
    }

    /// `ImpSvNumberInputScan::GetNextNumber`: skip a number; `i` counts strings, `j` numbers.
    fn get_next_number(&self, i: &mut usize, j: &mut usize) -> bool {
        if *i < self.anz_strings && self.is_num[*i] {
            *j += 1;
            *i += 1;
            return true;
        }
        false
    }

    /// The string at `nNums[nIndex]` (an empty string past the numbers, as the C++ arrays hold).
    fn num_str(&self, index: usize) -> WStr {
        let n = self.n_nums.get(index).copied().unwrap_or(SV_MAX_ANZ_INPUT_STRINGS - 1);
        self.str_array.get(n).cloned().unwrap_or_default()
    }

    /// `ImpSvNumberInputScan::GetTimeRef`: only the `std::stoi` calls, which may throw; the time value is not
    /// needed (see the module comment).
    fn get_time_ref(&self, mut index: usize, anz: usize) -> R<()> {
        let start_index = index;
        // nTimezonePos is always 0: timezones are not recognized (NF_RECOGNIZE_ISO8601_TIMEZONES 0)
        if !(self.dec_pos == 2 && (anz == 3 || anz == 2)) && index - start_index < anz {
            stoi(&self.num_str(index))?;
            index += 1;
        }
        if !(self.dec_pos == 2 && anz == 2) && index - start_index < anz {
            stoi(&self.num_str(index))?;
            index += 1;
        }
        if index - start_index < anz {
            stoi(&self.num_str(index))?;
        }
        Ok(())
    }

    /// `ImpSvNumberInputScan::MayBeIso8601`.
    fn may_be_iso8601(&mut self) -> R<bool> {
        if self.may_be_iso8601 == 0 {
            if self.anz_nums >= 3 && self.n_nums[0] < self.anz_strings && stoi(&self.num_str(0))? > 31 {
                self.may_be_iso8601 = 1;
            } else {
                self.may_be_iso8601 = 2;
            }
        }
        Ok(self.may_be_iso8601 == 1)
    }

    /// `ImpSvNumberInputScan::GetDateRef`: whether the date is accepted and how many numbers it takes; the date
    /// value is not needed (see the module comment). The calendar always reports a valid date.
    fn get_date_ref(&mut self, counter: &mut usize) -> R<bool> {
        // no format: NF_EVALDATEFORMAT_INTL, one loop, en-US date order MDY
        let mut res = true;
        *counter = 0;
        match self.anz_nums {
            0 => {
                if self.month_pos == 0 {
                    res = false;
                }
            }
            1 => {
                *counter = 1;
                match self.month_pos {
                    0 | 1 => {}
                    _ => res = false, // 3: MDY is neither DMY nor YMD
                }
            }
            2 => {
                *counter = 2;
                match self.month_pos {
                    0..=2 => {}
                    _ => res = false,
                }
            }
            _ => match self.month_pos {
                0 => {
                    *counter = 3;
                    if self.time_pos > 1 {
                        // find first time number index (should only be 3 or 2 anyway)
                        for j in 0..self.anz_nums {
                            if self.n_nums[j] == self.time_pos - 2 {
                                *counter = j;
                                break;
                            }
                        }
                    }
                    // ISO 8601 yyyy-mm-dd forced recognition
                    self.may_be_iso8601()?;
                }
                1 => *counter = 2,
                _ => {
                    *counter = 2;
                    res = false; // 2: MDY is neither DMY nor YMD
                }
            },
        }
        Ok(res)
    }

    /// `ImpSvNumberInputScan::ScanStartString`.
    fn scan_start_string(&mut self, s: &[char]) -> bool {
        let mut pos = 0;

        // First of all, eat leading blanks
        skip_blanks(s, &mut pos);

        // Yes, nMatchedAllStrings should know about the sign position
        self.sign = self.get_sign(s, &mut pos);
        if self.sign != 0 {
            skip_blanks(s, &mut pos);
        }

        // #102371# match against format string only if start string is not a sign character
        if self.matched_all_strings != 0 && !(self.sign != 0 && s.len() == 1) {
            // ScanStringNumFor() without a format never matches
            self.matched_all_strings = 0;
        }

        if self.get_dec_sep(s, &mut pos) {
            // decimal separator in start string
            self.dec_pos = 1;
            skip_blanks(s, &mut pos);
        } else if self.get_currency(s, &mut pos) {
            // currency (DM 1)?
            self.scanned_type = NUMBERFORMAT_CURRENCY; // !!! it IS currency !!!
            skip_blanks(s, &mut pos);
            if self.sign == 0 {
                // no sign yet
                self.sign = self.get_sign(s, &mut pos);
                if self.sign != 0 {
                    // DM -1
                    skip_blanks(s, &mut pos);
                }
            }
        } else {
            self.month = self.get_month(s, &mut pos);
            if self.month != 0 {
                // month (Jan 1)?
                self.scanned_type = NUMBERFORMAT_DATE; // !!! it IS a date !!!
                self.month_pos = 1; // month at the beginning
                if self.month < 0 {
                    skip_char('.', s, &mut pos); // abbreviated
                }
                skip_blanks(s, &mut pos);
            } else {
                let day_of_week = self.get_day_of_week(s, &mut pos);
                if day_of_week != 0 {
                    // day of week is just parsed away
                    self.scanned_type = NUMBERFORMAT_DATE; // !!! it IS a date !!!
                    if pos < s.len() {
                        if day_of_week < 0 {
                            // abbreviated
                            if s[pos] == '.' {
                                pos += 1;
                            }
                        } else {
                            // full long name
                            skip_blanks(s, &mut pos);
                            skip_string(&self.formatter.long_date_day_of_week_sep, s, &mut pos);
                        }
                        skip_blanks(s, &mut pos);
                        self.month = self.get_month(s, &mut pos);
                        if self.month != 0 {
                            // month (Jan 1)?
                            self.month_pos = 1; // month a the beginning
                            if self.month < 0 {
                                skip_char('.', s, &mut pos); // abbreviated
                            }
                            skip_blanks(s, &mut pos);
                        }
                    }
                }
            }
        }

        if pos < s.len() {
            // not everything consumed: ScanStringNumFor() fails, MatchedReturn() is false
            return false;
        }
        true
    }

    /// `ImpSvNumberInputScan::ScanMidString`.
    fn scan_mid_string(&mut self, s: &[char], string_pos: usize) -> R<bool> {
        let mut pos = 0;
        let old_scanned_type = self.scanned_type;

        if self.matched_all_strings != 0 {
            // ScanStringNumFor() without a format never matches
            self.matched_all_strings = 0;
        }

        skip_blanks(s, &mut pos);
        if self.get_dec_sep(s, &mut pos) {
            // decimal separator?
            if self.dec_pos == 1 || self.dec_pos == 3 {
                // .12.4 or 1.E2.1
                return Ok(false);
            } else if self.dec_pos == 2 {
                // . dup: 12.4.
                if self.dec_sep_in_date_seps {
                    // . also date separator
                    if self.scanned_type != NUMBERFORMAT_UNDEFINED
                        && self.scanned_type != NUMBERFORMAT_DATE
                        && self.scanned_type != NUMBERFORMAT_DATETIME
                    {
                        // already another type
                        return Ok(false);
                    }
                    if self.scanned_type == NUMBERFORMAT_UNDEFINED {
                        self.scanned_type = NUMBERFORMAT_DATE; // !!! it IS a date
                    }
                    skip_blanks(s, &mut pos);
                } else {
                    return Ok(false);
                }
            } else {
                self.dec_pos = 2; // . in mid string
                skip_blanks(s, &mut pos);
            }
        } else if (self.scanned_type & NUMBERFORMAT_TIME) == NUMBERFORMAT_TIME && self.get_time100sec_sep(s, &mut pos) {
            // hundredth seconds separator
            if self.dec_pos != 0 {
                return Ok(false);
            }
            self.dec_pos = 2; // . in mid string
            skip_blanks(s, &mut pos);
        }

        if skip_char('/', s, &mut pos) {
            // fraction?
            if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_DATE {
                // already another type, except date => jan/31/1994
                return Ok(false);
            } else if self.scanned_type != NUMBERFORMAT_DATE
                && (self.set_type == NUMBERFORMAT_FRACTION || (self.anz_nums == 3 && string_pos > 2))
            {
                skip_blanks(s, &mut pos);
                self.scanned_type = NUMBERFORMAT_FRACTION; // !!! it IS a fraction
            } else {
                pos -= 1; // put '/' back
            }
        }

        if self.get_thousand_sep(s, &mut pos, string_pos) {
            // 1,000
            if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_CURRENCY {
                // already another type, except currency
                return Ok(false);
            }
            self.thousand += 1;
        }

        let date_sep = self.formatter.date_sep.clone();
        let time_sep = self.formatter.time_sep.clone();
        let c_time = time_sep[0];
        skip_blanks(s, &mut pos);
        if skip_string(&date_sep, s, &mut pos)
            || (c_time != '.' && skip_char('.', s, &mut pos))
            || (c_time != '/' && skip_char('/', s, &mut pos))
            || (c_time != '-' && skip_char('-', s, &mut pos))
        {
            // 10., 10-, 10/
            if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_DATE {
                // already another type, except date
                return Ok(false);
            }
            skip_blanks(s, &mut pos);
            self.scanned_type = NUMBERFORMAT_DATE; // !!! it IS a date
            let tmp_month = self.get_month(s, &mut pos); // 10. Jan 94
            if self.month != 0 && tmp_month != 0 {
                // month dup
                return Ok(false);
            }
            if tmp_month != 0 {
                self.month = tmp_month;
                self.month_pos = 2; // month in the middle
                if self.month < 0 && skip_char('.', s, &mut pos) {
                    // short month may be abbreviated Jan.
                } else if skip_char('-', s, &mut pos) {
                    // #79632# recognize 17-Jan-2001 to be a date
                } else {
                    skip_string(&self.formatter.long_date_month_sep, s, &mut pos);
                }
                skip_blanks(s, &mut pos);
            }
        }

        let temp_month = self.get_month(s, &mut pos); // month in the middle (10 Jan 94)
        if temp_month != 0 {
            if self.month != 0 {
                // month dup
                return Ok(false);
            }
            if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_DATE {
                // already another type, except date
                return Ok(false);
            }
            self.scanned_type = NUMBERFORMAT_DATE; // !!! it IS a date
            self.month = temp_month;
            self.month_pos = 2; // month in the middle
            if self.month < 0 {
                skip_char('.', s, &mut pos); // abbreviated
            }
            skip_string(&self.formatter.long_date_month_sep, s, &mut pos);
            skip_blanks(s, &mut pos);
        }

        if skip_char('E', s, &mut pos) || skip_char('e', s, &mut pos) {
            // 10E, 10e, 10,Ee
            if self.scanned_type != NUMBERFORMAT_UNDEFINED {
                // already another type
                return Ok(false);
            }
            skip_blanks(s, &mut pos);
            self.scanned_type = NUMBERFORMAT_SCIENTIFIC; // !!! it IS scientific
            if self.thousand + 2 == self.anz_nums && self.dec_pos == 2 {
                // special case 1.E2
                self.dec_pos = 3; // 1,100.E2 1,100,100.E3
            }
            self.e_sign = Self::get_e_sign(s, &mut pos); // signed exponent?
            skip_blanks(s, &mut pos);
        }

        if skip_string(&time_sep, s, &mut pos) {
            // time separator?
            if self.dec_pos != 0 {
                // already . => maybe error
                if self.dec_sep_in_date_seps {
                    // . also date sep
                    if self.scanned_type != NUMBERFORMAT_DATE && self.scanned_type != NUMBERFORMAT_DATETIME {
                        // already another type than date or date time
                        return Ok(false);
                    }
                    if self.scanned_type == NUMBERFORMAT_DATE {
                        self.dec_pos = 0; // reset for time transition
                    }
                } else {
                    return Ok(false);
                }
            }
            if (self.scanned_type == NUMBERFORMAT_DATE || self.scanned_type == NUMBERFORMAT_DATETIME)
                && self.anz_nums > 3
            {
                // and more than 3 numbers? (31.Dez.94 8:23)
                skip_blanks(s, &mut pos);
                self.scanned_type = NUMBERFORMAT_DATETIME; // !!! it IS date with time
            } else if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_TIME {
                // already another type, except time
                return Ok(false);
            } else {
                skip_blanks(s, &mut pos);
                self.scanned_type = NUMBERFORMAT_TIME; // !!! it IS a time
            }
            if self.time_pos == 0 {
                self.time_pos = string_pos + 1;
            }
        }

        if pos < s.len() && self.scanned_type == NUMBERFORMAT_DATE {
            if self.month_pos == 1 && self.formatter.date_format == super::locale::DateFormat::Mdy {
                // #68232# recognize long date separators like ", " in "September 5, 1999"
                if skip_string(&self.formatter.long_date_day_sep, s, &mut pos) {
                    skip_blanks(s, &mut pos);
                }
            } else if string_pos == 5 && pos == 0 && s.len() == 1 && s[0] == 'T' && self.may_be_iso8601()? {
                // ISO 8601 combined date and time, yyyy-mm-ddThh:mm
                pos += 1;
            }
        }

        if pos < s.len() {
            // not everything consumed?
            if self.matched_all_strings & !MATCHED_VIRGIN != 0 {
                self.scanned_type = old_scanned_type;
            } else {
                return Ok(false);
            }
        }

        Ok(true)
    }

    /// `ImpSvNumberInputScan::ScanEndString`.
    fn scan_end_string(&mut self, s: &[char]) -> bool {
        let mut pos = 0;

        if self.matched_all_strings != 0 {
            // ScanStringNumFor() without a format never matches
            self.matched_all_strings = 0;
        }

        skip_blanks(s, &mut pos);
        if self.get_dec_sep(s, &mut pos) {
            // decimal separator?
            if self.dec_pos == 1 || self.dec_pos == 3 {
                // .12.4 or 12.E4.
                return false;
            } else if self.dec_pos == 2 {
                // . dup: 12.4.
                if self.dec_sep_in_date_seps {
                    // . also date sep
                    if self.scanned_type != NUMBERFORMAT_UNDEFINED
                        && self.scanned_type != NUMBERFORMAT_DATE
                        && self.scanned_type != NUMBERFORMAT_DATETIME
                    {
                        // already another type
                        return false;
                    }
                    if self.scanned_type == NUMBERFORMAT_UNDEFINED {
                        self.scanned_type = NUMBERFORMAT_DATE; // !!! it IS a date
                    }
                    skip_blanks(s, &mut pos);
                } else {
                    return false;
                }
            } else {
                self.dec_pos = 3; // . in end string
                skip_blanks(s, &mut pos);
            }
        }

        if self.sign == 0 && self.scanned_type != NUMBERFORMAT_DATE {
            // not signed yet
            self.sign = self.get_sign(s, &mut pos); // 1- DM
            if self.neg_check != 0 {
                // '(' as sign
                return false;
            }
        }

        skip_blanks(s, &mut pos);
        if self.neg_check != 0 && skip_char(')', s, &mut pos) {
            // skip ')' if appropriate
            self.neg_check = 0;
            skip_blanks(s, &mut pos);
        }

        if self.get_currency(s, &mut pos) {
            // currency symbol?
            if self.scanned_type != NUMBERFORMAT_UNDEFINED {
                // currency dup
                return false;
            }
            skip_blanks(s, &mut pos);
            self.scanned_type = NUMBERFORMAT_CURRENCY;
            // behind currency a '-' is allowed
            if self.sign == 0 {
                // not signed yet
                self.sign = self.get_sign(s, &mut pos); // DM -
                skip_blanks(s, &mut pos);
                if self.neg_check != 0 {
                    // 3 DM (
                    return false;
                }
            }
            if self.neg_check != 0 && self.scanned_type == NUMBERFORMAT_CURRENCY && skip_char(')', s, &mut pos) {
                self.neg_check = 0; // ')' skipped
                skip_blanks(s, &mut pos); // only if currency
            }
        }

        if skip_char('%', s, &mut pos) {
            // 1 %
            if self.scanned_type != NUMBERFORMAT_UNDEFINED {
                // already another type
                return false;
            }
            skip_blanks(s, &mut pos);
            self.scanned_type = NUMBERFORMAT_PERCENT;
        }

        let date_sep = self.formatter.date_sep.clone();
        let time_sep = self.formatter.time_sep.clone();
        if skip_string(&time_sep, s, &mut pos) {
            // 10:
            if self.dec_pos != 0 {
                // already , => error
                return false;
            }
            if self.scanned_type == NUMBERFORMAT_DATE && self.anz_nums > 2 {
                // 31.Dez.94 8:
                skip_blanks(s, &mut pos);
                self.scanned_type = NUMBERFORMAT_DATETIME;
            } else if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_TIME {
                // already another type
                return false;
            } else {
                skip_blanks(s, &mut pos);
                self.scanned_type = NUMBERFORMAT_TIME;
            }
            if self.time_pos == 0 {
                self.time_pos = self.anz_strings;
            }
        }

        let c_time = time_sep[0];
        if skip_string(&date_sep, s, &mut pos)
            || (c_time != '.' && skip_char('.', s, &mut pos))
            || (c_time != '/' && skip_char('/', s, &mut pos))
            || (c_time != '-' && skip_char('-', s, &mut pos))
        {
            // 10., 10-, 10/
            if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_DATE {
                // already another type
                return false;
            }
            skip_blanks(s, &mut pos);
            self.scanned_type = NUMBERFORMAT_DATE;
            let tmp_month = self.get_month(s, &mut pos); // 10. Jan
            if self.month != 0 && tmp_month != 0 {
                // month dup
                return false;
            }
            if tmp_month != 0 {
                self.month = tmp_month;
                self.month_pos = 3; // month at end
                if self.month < 0 {
                    skip_char('.', s, &mut pos); // abbreviated
                }
                skip_blanks(s, &mut pos);
            }
        }

        let temp_month = self.get_month(s, &mut pos); // 10 Jan
        if temp_month != 0 {
            if self.month != 0 {
                // month dup
                return false;
            }
            if self.scanned_type != NUMBERFORMAT_UNDEFINED && self.scanned_type != NUMBERFORMAT_DATE {
                // already another type
                return false;
            }
            self.scanned_type = NUMBERFORMAT_DATE;
            self.month = temp_month;
            self.month_pos = 3; // month at end
            if self.month < 0 {
                skip_char('.', s, &mut pos); // abbreviated
            }
            skip_blanks(s, &mut pos);
        }

        let orig_pos = pos;
        if self.get_time_am_pm(s, &mut pos) {
            if self.scanned_type != NUMBERFORMAT_UNDEFINED
                && self.scanned_type != NUMBERFORMAT_TIME
                && self.scanned_type != NUMBERFORMAT_DATETIME
            {
                // already another type
                return false;
            }
            // If not already scanned as time, 6.78am does not result in 6 seconds and 78 hundredths in the
            // morning. Keep as suffix.
            if self.scanned_type != NUMBERFORMAT_TIME && self.dec_pos == 2 && self.anz_nums == 2 {
                pos = orig_pos; // rewind am/pm
            } else {
                skip_blanks(s, &mut pos);
                if self.scanned_type != NUMBERFORMAT_DATETIME {
                    self.scanned_type = NUMBERFORMAT_TIME;
                }
            }
        }

        if self.neg_check != 0 && skip_char(')', s, &mut pos) {
            if self.scanned_type == NUMBERFORMAT_CURRENCY {
                // only if currency
                self.neg_check = 0; // skip ')'
                skip_blanks(s, &mut pos);
            } else {
                return false;
            }
        }

        if pos < s.len() && (self.scanned_type == NUMBERFORMAT_DATE || self.scanned_type == NUMBERFORMAT_DATETIME) {
            // day of week is just parsed away
            let old_pos = pos;
            let sep = &self.formatter.long_date_day_of_week_sep;
            if string_contains(sep, s, pos) {
                pos += sep.len();
                skip_blanks(s, &mut pos);
            }
            let day_of_week = self.get_day_of_week(s, &mut pos);
            if day_of_week != 0 {
                if pos < s.len() {
                    if day_of_week < 0 {
                        // short
                        if s[pos] == '.' {
                            pos += 1;
                        }
                    }
                    skip_blanks(s, &mut pos);
                }
            } else {
                pos = old_pos;
            }
        }

        if pos < s.len() {
            // everything consumed? ScanStringNumFor() without a format never matches
            return false;
        }

        true
    }

    /// `ImpSvNumberInputScan::IsNumberFormatMain` (no format to match against).
    fn is_number_format_main(&mut self, s: &[char]) -> R<bool> {
        self.reset();
        self.number_string_division(s); // breakdown into strings and numbers
        if self.anz_strings >= SV_MAX_ANZ_INPUT_STRINGS {
            // too many elements
            return Ok(false);
        }

        if self.anz_nums == 0 {
            // no number in input
            if self.anz_strings > 0 {
                let mut str0 = std::mem::take(&mut self.str_array[0]);
                erase_trailing_chars(&mut str0, ' ');
                erase_leading_chars(&mut str0, ' ');
                self.logical = self.get_logical(&str0);
                self.str_array[0] = str0;
                if self.logical != 0 {
                    self.scanned_type = NUMBERFORMAT_LOGICAL; // !!! it's a BOOLEAN
                    self.matched_all_strings &= !MATCHED_VIRGIN;
                    return Ok(true);
                }
            }
            return Ok(false); // simple text
        }

        let mut i = 0usize; // mark any symbol
        let mut j = 0usize; // mark only numbers

        match self.anz_nums {
            1 => {
                // Exactly 1 number in input
                if self.get_next_number(&mut i, &mut j) {
                    // Number at start
                    if self.set_type == NUMBERFORMAT_FRACTION
                        && (i >= self.anz_strings || self.str_array[i] == self.formatter.decimal_sep)
                    {
                        // Fraction 1 = 1/1
                        self.scanned_type = NUMBERFORMAT_FRACTION;
                        self.matched_all_strings &= !MATCHED_VIRGIN;
                        return Ok(true);
                    }
                } else {
                    // Analyze start string
                    let st = self.str_array[i].clone();
                    if !self.scan_start_string(&st) {
                        return Ok(false); // already an error
                    }
                    i += 1; // next symbol, i=1
                }
                self.get_next_number(&mut i, &mut j); // i=1,2
                if self.set_type == NUMBERFORMAT_FRACTION
                    && self.sign != 0
                    && self.neg_check == 0
                    && self.scanned_type == NUMBERFORMAT_UNDEFINED
                    && self.dec_pos == 0
                    && (i >= self.anz_strings || self.str_array[i] == self.formatter.decimal_sep)
                {
                    // Fraction -1 = -1/1
                    self.scanned_type = NUMBERFORMAT_FRACTION;
                    self.matched_all_strings &= !MATCHED_VIRGIN;
                    return Ok(true);
                }
                if i < self.anz_strings {
                    let st = self.str_array[i].clone();
                    if !self.scan_end_string(&st) {
                        return Ok(false);
                    }
                }
            }
            2 => {
                // Exactly 2 numbers in input
                if !self.get_next_number(&mut i, &mut j) {
                    // Analyze start string
                    let st = self.str_array[i].clone();
                    if !self.scan_start_string(&st) {
                        return Ok(false); // already an error
                    }
                    i += 1;
                }
                self.get_next_number(&mut i, &mut j);
                let st = self.str_array.get(i).cloned().unwrap_or_default();
                if !self.scan_mid_string(&st, i)? {
                    return Ok(false);
                }
                i += 1; // next symbol, i=2,3
                self.get_next_number(&mut i, &mut j); // i=3,4
                if i < self.anz_strings {
                    let st = self.str_array[i].clone();
                    if !self.scan_end_string(&st) {
                        return Ok(false);
                    }
                }
                if self.set_type == NUMBERFORMAT_FRACTION
                    && self.neg_check == 0
                    && self.scanned_type == NUMBERFORMAT_UNDEFINED
                    && (self.dec_pos == 0 || self.dec_pos == 3)
                {
                    // -1,200. as fraction
                    self.scanned_type = NUMBERFORMAT_FRACTION;
                    self.matched_all_strings &= !MATCHED_VIRGIN;
                    return Ok(true);
                }
            }
            3 => {
                // Exactly 3 numbers in input
                if !self.get_next_number(&mut i, &mut j) {
                    // Analyze start string
                    let st = self.str_array[i].clone();
                    if !self.scan_start_string(&st) {
                        return Ok(false); // already an error
                    }
                    i += 1;
                    if self.dec_pos == 1 {
                        // decimal separator at start => error
                        return Ok(false);
                    }
                }
                self.get_next_number(&mut i, &mut j);
                let st = self.str_array.get(i).cloned().unwrap_or_default();
                if !self.scan_mid_string(&st, i)? {
                    return Ok(false);
                }
                i += 1;
                if self.scanned_type == NUMBERFORMAT_SCIENTIFIC {
                    // E only at end
                    return Ok(false);
                }
                self.get_next_number(&mut i, &mut j);
                let st = self.str_array.get(i).cloned().unwrap_or_default();
                if !self.scan_mid_string(&st, i)? {
                    return Ok(false);
                }
                i += 1;
                self.get_next_number(&mut i, &mut j);
                if i < self.anz_strings {
                    let st = self.str_array[i].clone();
                    if !self.scan_end_string(&st) {
                        return Ok(false);
                    }
                }
                if self.set_type == NUMBERFORMAT_FRACTION
                    && self.neg_check == 0
                    && self.scanned_type == NUMBERFORMAT_UNDEFINED
                    && (self.dec_pos == 0 || self.dec_pos == 3)
                {
                    // -1,200,100. as fraction
                    self.scanned_type = NUMBERFORMAT_FRACTION;
                    self.matched_all_strings &= !MATCHED_VIRGIN;
                    return Ok(true);
                }
                if self.scanned_type == NUMBERFORMAT_FRACTION && self.dec_pos != 0 {
                    return Ok(false); // #36857# not a real fraction
                }
            }
            _ => {
                // More than 3 numbers in input
                if !self.get_next_number(&mut i, &mut j) {
                    // Analyze startstring
                    let st = self.str_array[i].clone();
                    if !self.scan_start_string(&st) {
                        return Ok(false); // already an error
                    }
                    i += 1;
                    if self.dec_pos == 1 {
                        // decimal separator at start => error
                        return Ok(false);
                    }
                }
                self.get_next_number(&mut i, &mut j);
                let st = self.str_array.get(i).cloned().unwrap_or_default();
                if !self.scan_mid_string(&st, i)? {
                    return Ok(false);
                }
                i += 1;
                let mut th_old = 10usize; // just not 0 or 1
                // Execute at least one time but leave one number. Loop over group separators
                while th_old != self.thousand && j < self.anz_nums - 1 {
                    th_old = self.thousand;
                    if self.scanned_type == NUMBERFORMAT_SCIENTIFIC {
                        // E only at end
                        return Ok(false);
                    }
                    self.get_next_number(&mut i, &mut j);
                    if i < self.anz_strings {
                        let st = self.str_array[i].clone();
                        if !self.scan_mid_string(&st, i)? {
                            return Ok(false);
                        }
                    }
                    i += 1;
                }
                if self.scanned_type == NUMBERFORMAT_DATE
                    || self.scanned_type == NUMBERFORMAT_TIME
                    || self.scanned_type == NUMBERFORMAT_UNDEFINED
                {
                    // long date or long time or long number
                    let (start, end) = (j, self.anz_nums.saturating_sub(1));
                    for _k in start..end {
                        if self.scanned_type == NUMBERFORMAT_SCIENTIFIC {
                            // E only at end
                            return Ok(false);
                        }
                        self.get_next_number(&mut i, &mut j);
                        if i < self.anz_strings {
                            let st = self.str_array[i].clone();
                            if !self.scan_mid_string(&st, i)? {
                                return Ok(false);
                            }
                        }
                        i += 1;
                    }
                }
                self.get_next_number(&mut i, &mut j);
                if i < self.anz_strings {
                    let st = self.str_array[i].clone();
                    if !self.scan_end_string(&st) {
                        return Ok(false);
                    }
                }
                if self.set_type == NUMBERFORMAT_FRACTION
                    && self.neg_check == 0
                    && self.scanned_type == NUMBERFORMAT_UNDEFINED
                    && (self.dec_pos == 0 || self.dec_pos == 3)
                {
                    // -1,200,100. as fraction
                    self.scanned_type = NUMBERFORMAT_FRACTION;
                    self.matched_all_strings &= !MATCHED_VIRGIN;
                    return Ok(true);
                }
                if self.scanned_type == NUMBERFORMAT_FRACTION && self.dec_pos != 0 {
                    return Ok(false); // #36857# not a real fraction
                }
            }
        }

        if self.scanned_type == NUMBERFORMAT_UNDEFINED {
            self.matched_all_strings &= !MATCHED_VIRGIN;
            // did match including nMatchedUsedAsReturn
            let did_match = self.matched_all_strings != 0;
            if self.matched_all_strings != 0 {
                // without a format, IsNumForStringElementCountEqual() is false
                self.matched_all_strings = 0;
            }
            if did_match {
                return Ok(false);
            }
            self.scanned_type = NUMBERFORMAT_NUMBER;
            // everything else should have been recognized by now
        } else if self.scanned_type == NUMBERFORMAT_DATE {
            // the very relaxed date input checks may interfere with a preset format
            self.matched_all_strings &= !MATCHED_VIRGIN;
            self.matched_all_strings = 0;
        } else {
            self.matched_all_strings = 0; // reset flag to no substrings matched
        }

        Ok(true)
    }

    /// `ImpSvNumberInputScan::IsNumberFormat` without a format to match against: the scanned type and, for
    /// numbers, the value. Dates and times give 0 (see the module comment).
    pub fn is_number_format(&mut self, s: &[char], f_type: &mut i16, out_number: &mut f64) -> R<bool> {
        self.set_type = *f_type; // old type set

        let mut res = if s.is_empty() || s.len() > 308 {
            false
        } else {
            // NoMoreUpperNeeded, all comparisons on UpperCase
            let upper_string = upper(s);
            self.is_number_format_main(&upper_string)?
        };

        if res {
            if self.neg_check != 0
                || (self.sign != 0
                    && (self.scanned_type == NUMBERFORMAT_DATE || self.scanned_type == NUMBERFORMAT_DATETIME))
            {
                // ')' not found for '(', or a signed date/datetime
                res = false;
            } else {
                // check count of partial number strings
                match self.scanned_type {
                    NUMBERFORMAT_PERCENT | NUMBERFORMAT_CURRENCY | NUMBERFORMAT_NUMBER => {
                        // matched MidStrings (never without a format) would function like group separators
                        if self.dec_pos == 1 {
                            // .05
                            if self.anz_nums != 1 {
                                res = false;
                            }
                        } else if self.dec_pos == 2 {
                            // 1.05
                            if self.anz_nums != self.thousand + 2 {
                                res = false;
                            }
                        } else if self.anz_nums != self.thousand + 1 {
                            // 1,100 or 1,100.
                            res = false;
                        }
                    }
                    NUMBERFORMAT_SCIENTIFIC => {
                        // 1.0e-2
                        if self.dec_pos == 1 {
                            if self.anz_nums != 2 {
                                res = false;
                            }
                        } else if self.dec_pos == 2 {
                            if self.anz_nums != self.thousand + 3 {
                                res = false;
                            }
                        } else if self.anz_nums != self.thousand + 2 {
                            res = false;
                        }
                    }
                    NUMBERFORMAT_DATE => {
                        if self.month != 0 {
                            // month name and numbers
                            if self.anz_nums > 2 {
                                res = false;
                            }
                        } else if self.anz_nums > 3 {
                            res = false;
                        }
                    }
                    NUMBERFORMAT_TIME => {
                        if self.dec_pos != 0 {
                            // hundredth seconds included
                            if self.anz_nums > 4 {
                                res = false;
                            }
                        } else if self.anz_nums > 3 {
                            res = false;
                        }
                    }
                    NUMBERFORMAT_DATETIME => {
                        if self.month != 0 {
                            // month name and numbers
                            if self.dec_pos != 0 {
                                if self.anz_nums > 6 {
                                    res = false;
                                }
                            } else if self.anz_nums > 5 {
                                res = false;
                            }
                        } else if self.dec_pos != 0 {
                            if self.anz_nums > 7 {
                                res = false;
                            }
                        } else if self.anz_nums > 6 {
                            res = false;
                        }
                    }
                    _ => {}
                }
            }
        }

        if res {
            // we finally have a number
            match self.scanned_type {
                NUMBERFORMAT_LOGICAL => {
                    *out_number = if self.logical == 1 { 1.0 } else { 0.0 };
                }
                NUMBERFORMAT_PERCENT
                | NUMBERFORMAT_CURRENCY
                | NUMBERFORMAT_NUMBER
                | NUMBERFORMAT_SCIENTIFIC
                | NUMBERFORMAT_DEFINED => {
                    let mut res_string = if self.dec_pos == 1 { w("0.") } else { WStr::new() };
                    let mut k = 0;
                    while k <= self.thousand {
                        res_string.extend(self.num_str(k)); // integer part
                        k += 1;
                    }
                    if self.dec_pos == 2 && k < self.anz_nums {
                        // . somewhere
                        res_string.push('.');
                        let stop = if self.scanned_type == NUMBERFORMAT_SCIENTIFIC {
                            self.anz_nums - 1
                        } else {
                            self.anz_nums
                        };
                        while k < stop {
                            res_string.extend(self.num_str(k)); // fractional part
                            k += 1;
                        }
                    }

                    if self.scanned_type != NUMBERFORMAT_SCIENTIFIC {
                        *out_number = string_to_double(&res_string, false);
                    } else {
                        // append exponent
                        res_string.push('E');
                        if self.e_sign == -1 {
                            res_string.push('-');
                        }
                        res_string.extend(self.num_str(self.anz_nums - 1));
                        match stod(&res_string) {
                            Some(v) => *out_number = v,
                            None => {
                                *f_type = NUMBERFORMAT_TEXT; // overflow/underflow -> Text
                                *out_number = if self.e_sign == -1 { 0.0 } else { f64::MAX };
                                return Ok(true);
                            }
                        }
                    }

                    // nStringScanSign is always 0 without a format
                    if self.sign < 0 {
                        *out_number = -*out_number;
                    }

                    if self.scanned_type == NUMBERFORMAT_PERCENT {
                        *out_number /= 100.0;
                    }
                }
                NUMBERFORMAT_FRACTION => {
                    // the value of a fraction is not needed; a zero denominator fails
                    if self.anz_nums == 2 && self.thousand != 1 {
                        if string_to_double(&self.num_str(1), false) == 0.0 {
                            res = false;
                        }
                    } else if self.anz_nums > 2 {
                        let mut k = 1;
                        if self.thousand > 0 {
                            k = self.thousand + 1;
                        }
                        if k == self.anz_nums - 2 && string_to_double(&self.num_str(k + 1), false) == 0.0 {
                            res = false;
                        }
                    }
                    *out_number = 0.0;
                }
                NUMBERFORMAT_TIME => {
                    self.get_time_ref(0, self.anz_nums)?;
                    *out_number = 0.0;
                }
                NUMBERFORMAT_DATE => {
                    let mut counter = 0;
                    res = self.get_date_ref(&mut counter)?;
                    *out_number = 0.0;
                }
                NUMBERFORMAT_DATETIME => {
                    let mut counter = 0;
                    res = self.get_date_ref(&mut counter)?;
                    if res {
                        self.get_time_ref(counter, self.anz_nums.wrapping_sub(counter))?;
                    }
                    *out_number = 0.0;
                }
                _ => {
                    *out_number = 0.0;
                }
            }
        }

        if res {
            // overflow/underflow -> Text
            if *out_number < -f64::MAX {
                *f_type = NUMBERFORMAT_TEXT;
                *out_number = -f64::MAX;
                return Ok(true);
            } else if *out_number > f64::MAX {
                *f_type = NUMBERFORMAT_TEXT;
                *out_number = f64::MAX;
                return Ok(true);
            }
        }

        if !res {
            self.scanned_type = NUMBERFORMAT_TEXT;
            *out_number = 0.0;
        }

        *f_type = self.scanned_type;
        Ok(res)
    }
}
