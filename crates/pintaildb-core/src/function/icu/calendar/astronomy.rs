// Ported from cpp-baseline/extension/icu/datetime/astronomy.cpp and include/astronomy.hpp @ rust-port-baseline

//! `Astronomer`: the positions of the sun and the moon at an instant, which the lunisolar calendars use to decide
//! where their months and years start. The formulas are the ones from Duffett-Smith's Practical Astronomy, which is
//! what ICU uses. They are only accurate to a few minutes, but the calendars round to whole days and every
//! implementation has to agree on the same approximation for the dates to line up.

// the loops end on a NaN, as the C++ `while (fabs(delta) > ...)` loops do, hence `!(a > b)`
#![allow(clippy::neg_cmp_op_on_partial_ord)]

use super::grego::{MILLIS_PER_DAY, MILLIS_PER_MINUTE, floor_div_f64};

/// The average length of a lunar month, in days
pub(crate) const SYNODIC_MONTH: f64 = 29.530588853;
/// The average length of a solar year, in days
pub(crate) const TROPICAL_YEAR: f64 = 365.242191;
/// The longitude of the sun at the winter solstice
pub(crate) const WINTER_SOLSTICE: f64 = (PI * 3.0) / 2.0;

/// `3.14159265358979323846`, which is the same double
pub(crate) const PI: f64 = std::f64::consts::PI;
const PI2: f64 = PI * 2.0;
const DEGREES: f64 = PI / 180.0;

/// The instant of the Julian day epoch, in milliseconds
const JULIAN_EPOCH_MS: f64 = -210866760000000.0;
/// The Julian day of the epoch that the formulas are relative to (1990-01-01 00:00 UTC)
const JD_EPOCH: f64 = 2447891.5;

/// The ecliptic longitude of the sun at the epoch, and of its perigee
const SUN_ETA_G: f64 = 279.403303 * DEGREES;
const SUN_OMEGA_G: f64 = 282.768422 * DEGREES;
/// The eccentricity of the orbit of the earth
const SUN_E: f64 = 0.016713;

/// The mean longitude of the moon at the epoch, of its perigee and of its node
const MOON_L0: f64 = 318.351648 * DEGREES;
const MOON_P0: f64 = 36.340410 * DEGREES;
const MOON_N0: f64 = 318.510107 * DEGREES;
/// The inclination of the orbit of the moon
const MOON_I: f64 = 5.145366 * DEGREES;

/// `Normalize`: reduces an angle to a single turn
fn normalize(value: f64, range: f64) -> f64 {
    value - range * floor_div_f64(value, range)
}

/// `Norm2PI`
fn norm_2pi(angle: f64) -> f64 {
    normalize(angle, PI2)
}

/// `NormPI`
fn norm_pi(angle: f64) -> f64 {
    normalize(angle + PI, PI2) - PI
}

/// `TrueAnomaly`: solves Kepler's equation for the true anomaly of an orbit
fn true_anomaly(mean_anomaly: f64, eccentricity: f64) -> f64 {
    let mut e = mean_anomaly;
    loop {
        let delta = e - eccentricity * e.sin() - mean_anomaly;
        e -= delta / (1.0 - eccentricity * e.cos());
        // (a NaN ends the loop, as the C++ `while (fabs(delta) > 1e-5)` does)
        if !(delta.abs() > 1e-5) {
            break;
        }
    }
    2.0 * ((e / 2.0).tan() * ((1.0 + eccentricity) / (1.0 - eccentricity)).sqrt()).atan()
}

/// `Astronomer`
pub(crate) struct Astronomer {
    time: f64,
    julian_day: f64,
    sun_longitude: f64,
    sun_mean_anomaly: f64,
    moon_longitude: f64,
    moon_longitude_set: bool,
}

impl Astronomer {
    pub(crate) fn new(millis: f64) -> Self {
        let mut a = Astronomer {
            time: millis,
            julian_day: f64::NAN,
            sun_longitude: f64::NAN,
            sun_mean_anomaly: f64::NAN,
            moon_longitude: f64::NAN,
            moon_longitude_set: false,
        };
        a.clear_cache();
        a
    }

    /// `Astronomer::SetTime`
    fn set_time(&mut self, millis: f64) {
        self.time = millis;
        self.clear_cache();
    }

    /// `Astronomer::ClearCache`
    fn clear_cache(&mut self) {
        self.julian_day = f64::NAN;
        self.sun_longitude = f64::NAN;
        self.sun_mean_anomaly = f64::NAN;
        self.moon_longitude = f64::NAN;
        self.moon_longitude_set = false;
    }

    /// `Astronomer::GetJulianDay`: the instant as a Julian day, including the fraction of the day
    fn get_julian_day(&mut self) -> f64 {
        if self.julian_day.is_nan() {
            self.julian_day = (self.time - JULIAN_EPOCH_MS) / MILLIS_PER_DAY as f64;
        }
        self.julian_day
    }

    /// `Astronomer::ComputeSunLongitude`: the longitude and the mean anomaly of the sun on a Julian day
    fn compute_sun_longitude(julian_day: f64) -> (f64, f64) {
        let day = julian_day - JD_EPOCH;
        let epoch_angle = norm_2pi(PI2 / TROPICAL_YEAR * day);
        let mean_anomaly = norm_2pi(epoch_angle + SUN_ETA_G - SUN_OMEGA_G);
        let longitude = norm_2pi(true_anomaly(mean_anomaly, SUN_E) + SUN_OMEGA_G);
        (longitude, mean_anomaly)
    }

    /// `Astronomer::GetSunLongitude`: the ecliptic longitude of the sun, in radians
    pub(crate) fn get_sun_longitude(&mut self) -> f64 {
        if self.sun_longitude.is_nan() {
            let (longitude, mean_anomaly) = Self::compute_sun_longitude(self.get_julian_day());
            self.sun_longitude = longitude;
            self.sun_mean_anomaly = mean_anomaly;
        }
        self.sun_longitude
    }

    /// `Astronomer::GetMoonLongitude`: the ecliptic longitude of the moon, in radians
    fn get_moon_longitude(&mut self) -> f64 {
        if self.moon_longitude_set {
            return self.moon_longitude;
        }
        self.get_sun_longitude();
        let sun_longitude = self.sun_longitude;
        let sun_mean_anomaly = self.sun_mean_anomaly;
        let day = self.get_julian_day() - JD_EPOCH;

        let mean_longitude = norm_2pi(13.1763966 * DEGREES * day + MOON_L0);
        let mut mean_anomaly = norm_2pi(mean_longitude - 0.1114041 * DEGREES * day - MOON_P0);

        // the corrections for the pull of the sun on the orbit of the moon
        let evection = 1.2739 * DEGREES * (2.0 * (mean_longitude - sun_longitude) - mean_anomaly).sin();
        let annual = 0.1858 * DEGREES * sun_mean_anomaly.sin();
        let a3 = 0.3700 * DEGREES * sun_mean_anomaly.sin();
        mean_anomaly += evection - annual - a3;

        let center = 6.2886 * DEGREES * mean_anomaly.sin();
        let a4 = 0.2140 * DEGREES * (2.0 * mean_anomaly).sin();
        let mut longitude = mean_longitude + evection + center - annual + a4;
        longitude += 0.6583 * DEGREES * (2.0 * (longitude - sun_longitude)).sin();

        let mut node_longitude = norm_2pi(MOON_N0 - 0.0529539 * DEGREES * day);
        node_longitude -= 0.16 * DEGREES * sun_mean_anomaly.sin();

        // project the position onto the ecliptic
        let y = (longitude - node_longitude).sin();
        let x = (longitude - node_longitude).cos();
        self.moon_longitude = (y * MOON_I.cos()).atan2(x) + node_longitude;
        self.moon_longitude_set = true;
        self.moon_longitude
    }

    /// `Astronomer::GetMoonAge`: the angle between the moon and the sun, in radians, which is zero at a new moon
    pub(crate) fn get_moon_age(&mut self) -> f64 {
        let longitude = self.get_moon_longitude();
        norm_2pi(longitude - self.sun_longitude)
    }

    /// `Astronomer::TimeOfAngle`: searches for the instant at which an angle reaches the value it is asked for
    fn time_of_angle(
        &mut self,
        angle_of: fn(&mut Astronomer) -> f64,
        desired: f64,
        period_days: f64,
        epsilon: f64,
        next: bool,
    ) -> f64 {
        // start from a linear estimate of how far away the angle is, then refine it
        let mut last_angle = angle_of(self);
        let delta_angle = norm_2pi(desired - last_angle);
        let mut delta = (delta_angle + if next { 0.0 } else { -PI2 }) * (period_days * MILLIS_PER_DAY as f64) / PI2;
        let mut last_delta = delta;
        let start = self.time;

        self.set_time(self.time + delta.ceil());
        loop {
            let angle = angle_of(self);
            let factor = (delta / norm_pi(angle - last_angle)).abs();
            delta = norm_pi(desired - angle) * factor;
            if delta.abs() > last_delta.abs() {
                // the estimate is diverging, so restart an eighth of a period along
                let step = (period_days * MILLIS_PER_DAY as f64 / 8.0).ceil();
                self.set_time(start + if next { step } else { -step });
                return self.time_of_angle(angle_of, desired, period_days, epsilon, next);
            }
            last_delta = delta;
            last_angle = angle;
            self.set_time(self.time + delta.ceil());
            if !(delta.abs() > epsilon) {
                break;
            }
        }
        self.time
    }

    /// `Astronomer::GetSunTime`: the instant at which the sun reaches a longitude, searching forwards or backwards
    pub(crate) fn get_sun_time(&mut self, desired: f64, next: bool) -> f64 {
        self.time_of_angle(
            |a| a.get_sun_longitude(),
            desired,
            TROPICAL_YEAR,
            MILLIS_PER_MINUTE as f64,
            next,
        )
    }

    /// `Astronomer::GetMoonTime`: the instant at which the moon reaches an age, searching forwards or backwards
    pub(crate) fn get_moon_time(&mut self, desired: f64, next: bool) -> f64 {
        self.time_of_angle(
            |a| a.get_moon_age(),
            desired,
            SYNODIC_MONTH,
            MILLIS_PER_MINUTE as f64,
            next,
        )
    }
}
