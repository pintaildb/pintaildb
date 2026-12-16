//! The classes of Python's standard library that results and parameters use, looked up once per call.

use pyo3::prelude::*;

pub struct PyTypes<'py> {
    pub py: Python<'py>,
    pub date: Bound<'py, PyAny>,
    pub time: Bound<'py, PyAny>,
    pub datetime: Bound<'py, PyAny>,
    pub timedelta: Bound<'py, PyAny>,
    pub utc: Bound<'py, PyAny>,
    pub decimal: Bound<'py, PyAny>,
    pub uuid: Bound<'py, PyAny>,
    /// the zone TIMESTAMP WITH TIME ZONE values are given in (`zoneinfo.ZoneInfo`); UTC without one
    pub zone: Option<Bound<'py, PyAny>>,
}

impl<'py> PyTypes<'py> {
    pub fn new(py: Python<'py>) -> PyResult<Self> {
        let datetime = py.import("datetime")?;
        Ok(Self {
            py,
            date: datetime.getattr("date")?,
            time: datetime.getattr("time")?,
            datetime: datetime.getattr("datetime")?,
            timedelta: datetime.getattr("timedelta")?,
            utc: datetime.getattr("timezone")?.getattr("utc")?,
            decimal: py.import("decimal")?.getattr("Decimal")?,
            uuid: py.import("uuid")?.getattr("UUID")?,
            zone: None,
        })
    }

    /// These types, with TIMESTAMP WITH TIME ZONE values given in the zone `name` (the session's `TimeZone`), as the
    /// C++ baseline gives them; in UTC without a name.
    pub fn in_zone(&self, name: Option<&str>) -> PyResult<Self> {
        let zone = match name {
            None => None,
            Some(name) => match self.py.import("zoneinfo")?.getattr("ZoneInfo")?.call1((name,)) {
                Ok(zone) => Some(zone),
                Err(e) if e.is_instance_of::<pyo3::exceptions::PyKeyError>(self.py) => {
                    return Err(crate::error::raise(
                        self.py,
                        "InvalidInputException",
                        format!(
                            "Time zone '{name}' is not available to Python's zoneinfo. Install the 'tzdata' package, \
                             or SET TimeZone to a name the IANA database has."
                        ),
                    ));
                }
                Err(e) => return Err(e),
            },
        };
        Ok(Self {
            py: self.py,
            date: self.date.clone(),
            time: self.time.clone(),
            datetime: self.datetime.clone(),
            timedelta: self.timedelta.clone(),
            utc: self.utc.clone(),
            decimal: self.decimal.clone(),
            uuid: self.uuid.clone(),
            zone,
        })
    }
}

/// Days from 1970-01-01 to the date `(year, month, day)` of the proleptic Gregorian calendar.
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date `(year, month, day)` that is `days` from 1970-01-01.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for days in [-719_162, -1, 0, 1, 11_016, 19_000, 2_932_896] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, i64::from(m), i64::from(d)), days);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-719_162), (1, 1, 1));
        assert_eq!(civil_from_days(2_932_896), (9999, 12, 31));
    }
}
