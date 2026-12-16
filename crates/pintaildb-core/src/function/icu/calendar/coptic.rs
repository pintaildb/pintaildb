// Ported from cpp-baseline/extension/icu/datetime/coptic.cpp and include/coptic.hpp @ rust-port-baseline

//! The calendar that the Coptic and the Ethiopic calendars share (`CopticEthiopicCalendar`): twelve months of
//! thirty days followed by a thirteenth month of five days, or six in every fourth year. The systems differ only
//! in the day their first year starts on and in how they name their years.

use super::Field::{self, *};
use super::field::{FieldCalendar, LimitType, System};
use super::grego::{floor_div_i64, floor_div_rem_i32};

/// Which subclass of `CopticEthiopicCalendar` this is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopticKind {
    /// `CopticCalendar`, counting from the Era of the Martyrs
    Coptic,
    /// `EthiopicCalendar`: Amete Mihret, and Amete Alem before it
    Ethiopic,
    /// `EthiopicAmeteAlemCalendar`: every year from the creation of the world, in a single era
    EthiopicAmeteAlem,
}

#[derive(Debug, Clone)]
pub(crate) struct CopticSystem(pub(crate) CopticKind);

const COPTIC_BCE: i32 = 0;
const COPTIC_CE: i32 = 1;
const AMETE_ALEM: i32 = 0;
const AMETE_MIHRET: i32 = 1;
/// Amete Alem 5501 is Amete Mihret 1
const AMETE_MIHRET_DELTA: i32 = 5500;

/// `COPTIC_ETHIOPIC_LIMITS`
const COPTIC_ETHIOPIC_LIMITS: [[i32; 4]; 24] = [
    [0, 0, 1, 1],                           // ERA
    [1, 1, 5000000, 5000000],               // YEAR
    [0, 0, 12, 12],                         // MONTH
    [1, 1, 52, 53],                         // WEEK_OF_YEAR
    [-1, -1, -1, -1],                       // WEEK_OF_MONTH
    [1, 1, 5, 30],                          // DATE
    [1, 1, 365, 366],                       // DAY_OF_YEAR
    [-1, -1, -1, -1],                       // DAY_OF_WEEK
    [-1, -1, 1, 5],                         // DAY_OF_WEEK_IN_MONTH
    [-1, -1, -1, -1],                       // AM_PM
    [-1, -1, -1, -1],                       // HOUR
    [-1, -1, -1, -1],                       // HOUR_OF_DAY
    [-1, -1, -1, -1],                       // MINUTE
    [-1, -1, -1, -1],                       // SECOND
    [-1, -1, -1, -1],                       // MILLISECOND
    [-1, -1, -1, -1],                       // ZONE_OFFSET
    [-1, -1, -1, -1],                       // DST_OFFSET
    [-5000000, -5000000, 5000000, 5000000], // YEAR_WOY
    [-1, -1, -1, -1],                       // DOW_LOCAL
    [-5000000, -5000000, 5000000, 5000000], // EXTENDED_YEAR
    [-1, -1, -1, -1],                       // JULIAN_DAY
    [-1, -1, -1, -1],                       // MILLISECONDS_IN_DAY
    [-1, -1, -1, -1],                       // IS_LEAP_MONTH
    [0, 0, 12, 12],                         // ORDINAL_MONTH
];

impl CopticSystem {
    /// `GetEpochOffset`: the Julian day that the first day of the first year falls on
    fn epoch_offset(&self) -> i32 {
        match self.0 {
            CopticKind::Coptic => 1824665,
            CopticKind::Ethiopic => 1723856,
            CopticKind::EthiopicAmeteAlem => -285019,
        }
    }

    /// `ExtendedYearToEra`
    fn extended_year_to_era(&self, eyear: i32) -> i32 {
        match self.0 {
            CopticKind::Coptic => {
                if eyear <= 0 {
                    COPTIC_BCE
                } else {
                    COPTIC_CE
                }
            }
            CopticKind::Ethiopic => {
                if eyear <= 0 {
                    AMETE_ALEM
                } else {
                    AMETE_MIHRET
                }
            }
            CopticKind::EthiopicAmeteAlem => AMETE_ALEM,
        }
    }

    /// `ExtendedYearToYear`
    fn extended_year_to_year(&self, eyear: i32) -> i32 {
        match self.0 {
            CopticKind::Coptic => {
                if eyear <= 0 {
                    1i32.wrapping_sub(eyear)
                } else {
                    eyear
                }
            }
            CopticKind::Ethiopic => {
                if eyear <= 0 {
                    eyear.wrapping_add(AMETE_MIHRET_DELTA)
                } else {
                    eyear
                }
            }
            CopticKind::EthiopicAmeteAlem => eyear,
        }
    }
}

impl System for CopticSystem {
    fn kind(&self) -> &'static str {
        match self.0 {
            CopticKind::Coptic => "coptic",
            CopticKind::Ethiopic => "ethiopic",
            CopticKind::EthiopicAmeteAlem => "ethiopic-amete-alem",
        }
    }

    /// `CopticEthiopicCalendar::HandleGetLimit`, `EthiopicAmeteAlemCalendar::HandleGetLimit`
    fn handle_get_limit(cal: &FieldCalendar<Self>, field: Field, ty: LimitType) -> i32 {
        if cal.sys.0 == CopticKind::EthiopicAmeteAlem && field == Era {
            // there is only one era
            return 0;
        }
        COPTIC_ETHIOPIC_LIMITS[field as usize][ty as usize]
    }

    /// `CopticEthiopicCalendar::HandleComputeMonthStart`
    fn handle_compute_month_start(cal: &mut FieldCalendar<Self>, eyear: i32, mut month: i32, _: bool) -> i64 {
        let mut year = i64::from(eyear);
        // move a month outside of the year into range, adjusting the year with it
        if month >= 0 {
            year += i64::from(month / 13);
            month %= 13;
        } else {
            month += 1;
            year += i64::from(month / 13 - 1);
            month = month % 13 + 12;
        }

        i64::from(cal.sys.epoch_offset())  // the day the first year starts on
            + 365 * year                    // the whole years
            + floor_div_i64(year, 4)        // their leap days
            + 30 * i64::from(month)         // the whole months, which are all thirty days long
            - 1 // the day before the first of the month
    }

    /// `CopticEthiopicCalendar::HandleComputeFields`
    fn handle_compute_fields(cal: &mut FieldCalendar<Self>, julian_day: i32) {
        let days = i64::from(julian_day) - i64::from(cal.sys.epoch_offset());
        if days > i64::from(i32::MAX) || days < i64::from(i32::MIN) {
            cal.fail();
            return;
        }

        // the calendar repeats every four years, which are 1461 days
        let (cycles, remainder) = floor_div_rem_i32(days as i32, 1461);
        let eyear = (4i32.wrapping_mul(cycles)).wrapping_add(remainder / 365 - remainder / 1460);
        // the last day of a leap year is the sixth day of the thirteenth month
        let mut doy = if remainder == 1460 { 365 } else { remainder % 365 };
        let month = doy / 30;
        let dom = (doy % 30) + 1;
        doy += 1;

        let era = cal.sys.extended_year_to_era(eyear);
        let year = cal.sys.extended_year_to_year(eyear);
        cal.internal_set(ExtendedYear, eyear);
        cal.internal_set(Era, era);
        cal.internal_set(Year, year);
        cal.internal_set(Month, month);
        cal.internal_set(OrdinalMonth, month);
        cal.internal_set(Date, dom);
        cal.internal_set(DayOfYear, doy);
    }

    fn handle_get_extended_year(cal: &mut FieldCalendar<Self>) -> i32 {
        if cal.newer_field(ExtendedYear, Year) == ExtendedYear {
            return cal.internal_get_or(ExtendedYear, 1);
        }
        match cal.sys.0 {
            // `CopticCalendar::HandleGetExtendedYear`: the year defaults to the start of the era, and the era to the
            // one after the epoch
            CopticKind::Coptic => {
                if cal.internal_get_or(Era, COPTIC_CE) == COPTIC_BCE {
                    return 1i32.wrapping_sub(cal.internal_get_or(Year, 1));
                }
                cal.internal_get_or(Year, 1)
            }
            // `EthiopicCalendar::HandleGetExtendedYear`: the extended year is always an Amete Mihret year
            CopticKind::Ethiopic => {
                if cal.internal_get_or(Era, AMETE_MIHRET) == AMETE_MIHRET {
                    return cal.internal_get_or(Year, 1);
                }
                cal.internal_get_or(Year, 1).wrapping_sub(AMETE_MIHRET_DELTA)
            }
            // `EthiopicAmeteAlemCalendar::HandleGetExtendedYear`
            CopticKind::EthiopicAmeteAlem => cal.internal_get_or(Year, 1),
        }
    }
}
