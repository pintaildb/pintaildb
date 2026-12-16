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

// Ported from pintaildb-excel src/excel/numformat/nf_zformat.cpp @ 253b166: its copy of OpenOffice's rtl/math
// (`doubleToString`, `rtl_math_round`).
//
// `doubleToString` is only ever called without digit grouping (`doubleToUString`), so the grouping arguments are
// not ported; `rtl_math_round` is only ever called with `rtl_math_RoundingMode_Corrected` (`math_round`), so the other
// rounding modes are not ported.

use super::{WStr, f2i32, wchar};

/// `rtl_math_StringFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StringFormat {
    /// `rtl_math_StringFormat_E`
    E,
    /// `rtl_math_StringFormat_F`
    F,
    /// `rtl_math_StringFormat_G`
    #[allow(dead_code)]
    G,
    /// `rtl_math_StringFormat_Automatic`
    #[allow(dead_code)]
    Automatic,
}

/// `rtl_math_DecimalPlaces_Max` / `rtl_math_DecimalPlaces_DefaultSignificance`.
const DECIMAL_PLACES_MAX: i32 = 0x7ff_ffff;

const N10_COUNT: i32 = 16;
const N10S: [[f64; 16]; 2] = [
    [
        1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    ],
    [
        1e-1, 1e-2, 1e-3, 1e-4, 1e-5, 1e-6, 1e-7, 1e-8, 1e-9, 1e-10, 1e-11, 1e-12, 1e-13, 1e-14, 1e-15, 1e-16,
    ],
];

/// `nKorrVal`.
pub(crate) const KORR_VAL: [f64; 16] = [
    0.0, 9e-1, 9e-2, 9e-3, 9e-4, 9e-5, 9e-6, 9e-7, 9e-8, 9e-9, 9e-10, 9e-11, 9e-12, 9e-13, 9e-14, 9e-15,
];

/// `getN10Exp`: `pow(10.0, nExp)`, from a table for exponents in [-16, 16].
fn get_n10_exp(exp: i32) -> f64 {
    if exp < 0 {
        if -exp <= N10_COUNT {
            N10S[1][(-exp - 1) as usize]
        } else {
            10f64.powf(f64::from(exp))
        }
    } else if exp > 0 {
        if exp <= N10_COUNT {
            N10S[0][(exp - 1) as usize]
        } else {
            10f64.powf(f64::from(exp))
        }
    } else {
        1.0
    }
}

/// `doubleToString` (via `doubleToUString`, so without grouping).
pub(crate) fn double_to_ustring(
    mut value: f64,
    mut format: StringFormat,
    mut dec_places: i32,
    dec_separator: char,
    erase_trailing_dec_zeros: bool,
) -> WStr {
    const ROUND_VAL: [f64; 16] = [
        5.0e+0, 0.5e+0, 0.5e-1, 0.5e-2, 0.5e-3, 0.5e-4, 0.5e-5, 0.5e-6, 0.5e-7, 0.5e-8, 0.5e-9, 0.5e-10, 0.5e-11,
        0.5e-12, 0.5e-13, 0.5e-14,
    ];
    let cdec = dec_separator as i32;

    // sign adjustment: the C++ tests `fabs(fValue) < 0.0`, which is never true
    let sign = false;

    if value.is_nan() {
        return "NaN".chars().collect();
    }
    if value.is_infinite() {
        return if sign { "-INF" } else { "INF" }.chars().collect();
    }

    // find the exponent
    let mut exp: i32 = 0;
    if value > 0.0 {
        exp = f2i32(value.log10().floor());
        value /= get_n10_exp(exp);
    }

    match format {
        StringFormat::Automatic => {
            // E or F depending on exponent magnitude
            let prec;
            if exp <= -15 || exp >= 15 {
                prec = 14;
                format = StringFormat::E;
            } else if exp < 14 {
                prec = 15 - exp - 1;
                format = StringFormat::F;
            } else {
                prec = 15;
                format = StringFormat::F;
            }
            if dec_places == DECIMAL_PLACES_MAX {
                dec_places = prec;
            }
        }
        StringFormat::G => {
            if dec_places == DECIMAL_PLACES_MAX {
                dec_places = 6;
            }
            if exp < -4 || exp >= dec_places {
                dec_places = 1.max(dec_places - 1);
                format = StringFormat::E;
            } else {
                dec_places = 0.max(dec_places - exp - 1);
                format = StringFormat::F;
            }
        }
        _ => {}
    }

    let mut digits: i32 = dec_places.wrapping_add(1);
    if format == StringFormat::F {
        digits = digits.wrapping_add(exp);
    }

    // Round the number
    if digits >= 0 {
        value += ROUND_VAL[if digits > 15 { 15 } else { digits as usize }];
        if value >= 10.0 {
            value = 1.0;
            exp += 1;
            if format == StringFormat::F {
                digits += 1;
            }
        }
    }

    // the C++ writes into a fixed `sal_Unicode aBuf[256]`; a vector of the wide values here
    let mut buf: Vec<i32> = Vec::new();
    if sign {
        buf.push('-' as i32);
    }

    let mut has_dec = false;
    let mut dec_pos: i32;
    // Check for F format and number < 1
    if format == StringFormat::F {
        if exp < 0 {
            buf.push('0' as i32);
            if dec_places > 0 {
                buf.push(cdec);
                has_dec = true;
            }
            let mut i = if digits <= 0 { dec_places } else { -exp - 1 };
            while i > 0 {
                i -= 1;
                buf.push('0' as i32);
            }
            dec_pos = 0;
        } else {
            dec_pos = exp + 1;
        }
    } else {
        dec_pos = 1;
    }

    // there is no grouping (`pGroups` is null), so `nGrouping` stays 0

    // print the number
    if digits > 0 {
        let mut i: i32 = 0;
        loop {
            if i < 15 {
                let digit: i32 = if digits - 1 == 0 && i > 0 && i < 14 {
                    f2i32((value + KORR_VAL[(15 - i) as usize]).floor())
                } else {
                    f2i32(value + 1e-15)
                };
                if digit >= 10 {
                    // after-treatment of up-rounding to the next decade
                    let s_len = buf.len() as i64 - 1;
                    if s_len == -1 {
                        buf.clear();
                        if format == StringFormat::F {
                            buf.push('1' as i32);
                            buf.push('0' as i32);
                        } else {
                            buf.push('1' as i32);
                            buf.push(cdec);
                            buf.push('0' as i32);
                            exp += 1;
                            has_dec = true;
                        }
                    } else {
                        let mut j = s_len;
                        while j >= 0 {
                            let cs = buf[j as usize];
                            if cs != cdec {
                                if cs != '9' as i32 {
                                    buf[j as usize] = cs.wrapping_add(1);
                                    j = -1; // break loop
                                } else {
                                    buf[j as usize] = '0' as i32;
                                    if j == 0 {
                                        if format == StringFormat::F {
                                            // insert '1'
                                            buf.insert(0, '1' as i32);
                                        } else {
                                            buf[j as usize] = '1' as i32;
                                            exp += 1;
                                        }
                                    }
                                }
                            }
                            j -= 1;
                        }
                        buf.push('0' as i32);
                    }
                    value = 0.0;
                } else {
                    buf.push(digit.wrapping_add('0' as i32));
                    value = (value - f64::from(digit)) * 10.0;
                }
            } else {
                buf.push('0' as i32);
            }
            digits -= 1;
            if digits == 0 {
                break;
            }
            if dec_pos != 0 {
                dec_pos -= 1;
                if dec_pos == 0 {
                    buf.push(cdec);
                    has_dec = true;
                }
            }
            i += 1;
        }
    }

    if !has_dec && format == StringFormat::F {
        // nDecPlaces < 0 did round the value; fill before decimal point
        loop {
            dec_pos -= 1;
            if dec_pos <= 0 {
                break;
            }
            buf.push('0' as i32);
        }
    }

    if erase_trailing_dec_zeros && has_dec && !buf.is_empty() {
        while buf.last() == Some(&('0' as i32)) {
            buf.pop();
        }
        if buf.last() == Some(&cdec) {
            buf.pop();
        }
    }

    // Print the exponent ('E', followed by '+' or '-', followed by exactly three digits).
    if format == StringFormat::E {
        if buf.is_empty() {
            buf.push('1' as i32);
        }
        // maybe no nDigits if nDecPlaces < 0
        buf.push('E' as i32);
        if exp < 0 {
            exp = -exp;
            buf.push('-' as i32);
        } else {
            buf.push('+' as i32);
        }
        buf.push(exp / 100 + '0' as i32);
        exp %= 100;
        buf.push(exp / 10 + '0' as i32);
        buf.push(exp % 10 + '0' as i32);
    }

    buf.into_iter().map(wchar).collect()
}

/// `rtl_math_round` with `rtl_math_RoundingMode_Corrected` (`math_round`).
pub(crate) fn math_round(mut value: f64, dec_places: i32) -> f64 {
    if value == 0.0 {
        return value;
    }

    // sign adjustment: the C++ tests `fabs(fValue) < 0.0`, which is never true
    let sign = false;

    let mut fac = 0.0;
    if dec_places != 0 {
        // max 20 decimals, we don't have unlimited precision
        // #38810# and no overflow on fValue*=fFac
        if !(-20..=20).contains(&dec_places) || value > (f64::MAX / 1e20) {
            return if sign { -value } else { value };
        }
        fac = get_n10_exp(dec_places);
        value *= fac;
    }

    // rtl_math_RoundingMode_Corrected
    let exp: i32 = if value > 0.0 { f2i32(value.log10().floor()) } else { 0 };
    let mut index = 15i32.wrapping_sub(exp);
    if index > 15 {
        index = 15;
    } else if index <= 1 {
        index = 0;
    }
    value = (value + 0.5 + KORR_VAL[index as usize]).floor();

    if dec_places != 0 {
        value /= fac;
    }

    if sign { -value } else { value }
}
