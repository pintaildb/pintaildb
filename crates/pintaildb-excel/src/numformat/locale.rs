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

// Ported from pintaildb-excel src/excel/numformat/nf_localedata.cpp and include/nf_localedata.h @ 253b166.
//
// The C++ also carries fr-FR data, but `LocaleData` always selects en-US (`m_cur_locale_id = LocaleId_en_US`) and
// nothing switches it, so only en-US is ported.

use super::{WStr, w};

/// `DateFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateFormat {
    Mdy,
    #[allow(dead_code)]
    Dmy,
    #[allow(dead_code)]
    Ymd,
}

/// `AbbrvFullNameInfo`.
pub(crate) struct AbbrvFullNameInfo {
    pub abbrv_name: WStr,
    pub full_name: WStr,
}

fn names(list: &[(&str, &str)]) -> Vec<AbbrvFullNameInfo> {
    list.iter()
        .map(|(a, f)| AbbrvFullNameInfo {
            abbrv_name: w(a),
            full_name: w(f),
        })
        .collect()
}

/// `LocaleData`, loaded with en-US (`LocaleData::LoadLocaleData`).
pub(crate) struct LocaleData {
    pub date_sep: WStr,
    pub thousand_sep: WStr,
    pub decimal_sep: WStr,
    pub time_sep: WStr,
    pub time100sec_sep: WStr,
    pub long_date_day_of_week_sep: WStr,
    pub long_date_day_sep: WStr,
    pub long_date_month_sep: WStr,
    pub digit_grouping: Vec<i32>,
    pub curr_symbol: WStr,
    pub curr_bank_symbol: WStr,
    pub time_am: WStr,
    pub time_pm: WStr,
    pub date_format: DateFormat,
    months_of_year: Vec<AbbrvFullNameInfo>,
    days_of_week: Vec<AbbrvFullNameInfo>,
    reserved_words: Vec<WStr>,
    pub format_code_number_standard: WStr,
    eras: Vec<AbbrvFullNameInfo>,
}

impl LocaleData {
    /// `LocaleData::LocaleData` / `LoadLocaleData` (en-US).
    pub fn new() -> Self {
        LocaleData {
            date_sep: w("/"),
            thousand_sep: w(","),
            decimal_sep: w("."),
            time_sep: w(":"),
            time100sec_sep: w("."),
            long_date_day_of_week_sep: w(", "),
            long_date_day_sep: w(", "),
            long_date_month_sep: w(" "),
            digit_grouping: vec![3, 0],
            curr_symbol: w("$"),
            curr_bank_symbol: w("USD"),
            time_am: w("AM"),
            time_pm: w("PM"),
            date_format: DateFormat::Mdy,
            months_of_year: names(&[
                ("Jan", "January"),
                ("Feb", "February"),
                ("Mar", "March"),
                ("Apr", "April"),
                ("May", "May"),
                ("Jun", "June"),
                ("Jul", "July"),
                ("Aug", "August"),
                ("Sep", "September"),
                ("Oct", "October"),
                ("Nov", "November"),
                ("Dec", "December"),
            ]),
            days_of_week: names(&[
                ("Sun", "Sunday"),
                ("Mon", "Monday"),
                ("Tue", "Tuesday"),
                ("Wed", "Wednesday"),
                ("Thu", "Thursday"),
                ("Fri", "Friday"),
                ("Sat", "Saturday"),
            ]),
            reserved_words: [
                "true",
                "false",
                "1st quarter",
                "2nd quarter",
                "3rd quarter",
                "4th quarter",
                "above",
                "below",
                "Q1",
                "Q2",
                "Q3",
                "Q4",
            ]
            .iter()
            .map(|s| w(s))
            .collect(),
            format_code_number_standard: w("General"),
            // `push_back({L"BC", L"BC"})`: the C++ initializer fills `id` and `abbrv_name`, leaving `full_name` empty
            eras: names(&[("BC", ""), ("AD", "")]),
        }
    }

    pub fn months_of_year_size(&self) -> i32 {
        self.months_of_year.len() as i32
    }

    pub fn day_of_week_size(&self) -> i32 {
        self.days_of_week.len() as i32
    }

    pub fn era_size(&self) -> i32 {
        self.eras.len() as i32
    }

    fn name(list: &[AbbrvFullNameInfo], idx: i16, full: bool) -> WStr {
        // MLD_ABBRVFULLNAME_CHECK_INDEX_RANGE
        if idx < 0 || idx as usize >= list.len() {
            return WStr::new();
        }
        let e = &list[idx as usize];
        if full {
            e.full_name.clone()
        } else {
            e.abbrv_name.clone()
        }
    }

    /// `getMonthsOfYearFullName`.
    pub fn months_of_year_full_name(&self, idx: i16) -> WStr {
        Self::name(&self.months_of_year, idx, true)
    }

    /// `getMonthsOfYearAbbrvName`.
    pub fn months_of_year_abbrv_name(&self, idx: i16) -> WStr {
        Self::name(&self.months_of_year, idx, false)
    }

    /// `getDayOfWeekFullName`.
    pub fn day_of_week_full_name(&self, idx: i16) -> WStr {
        Self::name(&self.days_of_week, idx, true)
    }

    /// `getDayOfWeekAbbrvName`.
    pub fn day_of_week_abbrv_name(&self, idx: i16) -> WStr {
        Self::name(&self.days_of_week, idx, false)
    }

    /// `getEraFullName`.
    pub fn era_full_name(&self, idx: i16) -> WStr {
        Self::name(&self.eras, idx, true)
    }

    /// `getEraAbbrvName`.
    pub fn era_abbrv_name(&self, idx: i16) -> WStr {
        Self::name(&self.eras, idx, false)
    }

    /// `getReservedWord`.
    pub fn reserved_word(&self, idx: i16) -> WStr {
        if idx < 0 || idx as usize >= self.reserved_words.len() {
            return WStr::new();
        }
        self.reserved_words[idx as usize].clone()
    }
}
