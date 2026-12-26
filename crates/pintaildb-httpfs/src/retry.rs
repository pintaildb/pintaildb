// Ported from cpp-baseline/src/main/http/http_retry_budget.cpp (`HTTPRetryBudget`: `BackoffMs`,
// `TryParseRetryAfterMs`, `ConsumeAndWait`) @ rust-port-baseline
//
//! How often a request is sent again, and how long it waits before that. The waits are random, so that requests a
//! server refused together do not come back together. A server that asks for fewer requests (429 or 503) gets more
//! tries than `http_retries`, and at least the wait it names (`Retry-After`).
//!
//! C++ also has a quota of retries per host (`http_retry_quota_throttled`) and a wait of its own for throttled
//! requests (`http_retry_throttled_wait_ms`); they are not here.

use crate::client::{HttpParams, Response, is_throttled_status};
use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, SystemTime};

/// `HTTPRetryBudget::MAX_BACKOFF_MS`
const MAX_BACKOFF_MS: u64 = 20_000;
/// `HTTPRetryBudget::THROTTLE_EXTRA_RETRIES`: the retries beyond `http_retries` of a request the server throttled
pub(crate) const THROTTLE_EXTRA_RETRIES: u64 = 5;

/// Whether `response` asks for fewer requests: by its status, or as S3's `SlowDown` with another one.
pub(crate) fn is_throttled(response: &Response) -> bool {
    is_throttled_status(response.status)
        || !response.body.is_empty()
            && response.status >= 400
            && crate::s3::xml::parse_error(&String::from_utf8_lossy(&response.body))
                .is_some_and(|error| error.code == "SlowDown")
}

/// What the error of `response`, the last answer to a request, says of being throttled.
pub(crate) fn throttled_hint(response: &Response) -> String {
    if !is_throttled(response) {
        return String::new();
    }
    let wait = (response.header("Retry-After"))
        .and_then(|value| retry_after_ms(value, SystemTime::now()))
        .filter(|ms| *ms > 0)
        .map_or_else(String::new, |ms| format!(", and to wait {} s", ms.div_ceil(1000)));
    format!(" The server asked for fewer requests{wait}: the setting http_retries says how often they are sent again.")
}

/// The retries of one request.
#[derive(Debug, Default)]
pub(crate) struct Retries {
    pub used: u64,
    /// those after an answer that throttled it
    pub throttled: u32,
    /// how often it was sent again because nothing came of it; not part of `used`, so that a server that is away for
    /// long is asked as often as before
    pub stalled: u64,
}

impl Retries {
    /// Whether a request nothing came of may be sent again beside the one under way.
    pub fn again_when_stalled(&mut self, params: &HttpParams) -> bool {
        let again = self.stalled < params.retries;
        self.stalled += u64::from(again);
        again
    }

    /// `ConsumeAndWait`: how long to wait before the request is sent again, after `throttled_by` throttled it or it
    /// failed otherwise; `None` when it was sent often enough.
    pub fn next_wait(&mut self, params: &HttpParams, throttled_by: Option<&Response>) -> Option<Duration> {
        let throttled = throttled_by.is_some();
        // http_retries = 0 switches retries off entirely
        let extra = if throttled && params.retries > 0 {
            THROTTLE_EXTRA_RETRIES
        } else {
            0
        };
        if self.used >= params.retries.saturating_add(extra) {
            return None;
        }
        self.used += 1;
        self.throttled += u32::from(throttled);
        let asked = throttled_by
            .and_then(|response| response.header("Retry-After"))
            .and_then(|value| retry_after_ms(value, SystemTime::now()))
            .unwrap_or(0);
        Some(Duration::from_millis(backoff_ms(
            params,
            self.used,
            asked,
            random(),
            throttled,
        )))
    }
}

/// `BackoffMs`: the wait before retry number `retry`, from 1: random up to `wait * backoff^(retry - 1)`, or in the
/// upper half of that for a throttled request, and `asked` at least; 20 s at most.
fn backoff_ms(params: &HttpParams, retry: u64, asked: u64, random: u64, throttled: bool) -> u64 {
    let exponent = i32::try_from(retry - 1).unwrap_or(i32::MAX);
    let full = (params.retry_wait_ms as f64 * params.retry_backoff.powi(exponent)).min(MAX_BACKOFF_MS as f64) as u64;
    let least = if throttled { full / 2 } else { 0 };
    (least + random % (full - least + 1)).max(asked.min(MAX_BACKOFF_MS))
}

/// `TryParseRetryAfterMs`: the wait a `Retry-After` names, in seconds or as the date `now` is before; 0 for a date
/// that has passed.
fn retry_after_ms(value: &str, now: SystemTime) -> Option<u64> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(value.parse::<u64>().map_or(MAX_BACKOFF_MS, |s| s.saturating_mul(1000)));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    let wait = date.duration_since(now).unwrap_or_default();
    Some(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX))
}

/// A random number: the keys of a new hasher are.
fn random() -> u64 {
    std::hash::RandomState::new().build_hasher().finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(retry_wait_ms: u64, retry_backoff: f64) -> HttpParams {
        HttpParams {
            retry_wait_ms,
            retry_backoff,
            ..HttpParams::default()
        }
    }

    fn answer(status: u16, retry_after: Option<&str>, body: &str) -> Response {
        Response {
            status,
            headers: retry_after
                .map(|value| ("retry-after".to_string(), value.to_string()))
                .into_iter()
                .collect(),
            body: bytes::Bytes::copy_from_slice(body.as_bytes()),
            url: String::new(),
            reason: String::new(),
            throttled_retries: 0,
        }
    }

    /// The baseline's own cases (`test_http_retry_budget.cpp`).
    #[test]
    fn waits_are_random_within_a_growing_window() {
        let p = params(100, 4.0);
        assert_eq!(backoff_ms(&p, 1, 0, 0, false), 0);
        assert_eq!(backoff_ms(&p, 1, 0, 100, false), 100);
        assert_eq!(backoff_ms(&p, 1, 0, 101, false), 0);
        assert_eq!(backoff_ms(&p, 3, 0, 1600, false), 1600);
        assert_eq!(backoff_ms(&p, 1, 3000, 0, false), 3000);
        assert_eq!(backoff_ms(&p, 1, 60_000, 0, false), MAX_BACKOFF_MS);
        assert_eq!(backoff_ms(&p, 1, 0, 0, true), 50);
        assert_eq!(backoff_ms(&p, 1, 0, 50, true), 100);
        assert_eq!(backoff_ms(&p, 1, 0, 51, true), 50);
        assert_eq!(backoff_ms(&p, 3, 0, 0, true), 800);
        assert_eq!(backoff_ms(&p, 3, 0, 800, true), 1600);
        assert_eq!(backoff_ms(&p, 1, 3000, 0, true), 3000);
        let long = params(1000, 2.0);
        assert_eq!(backoff_ms(&long, 40, 0, MAX_BACKOFF_MS, false), MAX_BACKOFF_MS);
        assert_eq!(backoff_ms(&long, 40, 0, 0, true), MAX_BACKOFF_MS / 2);
        assert_eq!(backoff_ms(&params(0, 4.0), 5, 0, 12_345, true), 0);
        for retry in 1..20 {
            for number in [0, 1, 7, u64::MAX / 3, u64::MAX] {
                assert!(backoff_ms(&p, retry, 0, number, true) <= MAX_BACKOFF_MS);
            }
        }
    }

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        let now = httpdate::parse_http_date("Wed, 21 Oct 2026 07:28:00 GMT").unwrap();
        for (value, wait) in [
            ("3", Some(3000)),
            (" 7 ", Some(7000)),
            ("Wed, 21 Oct 2026 07:28:05 GMT", Some(5000)),
            ("Wed, 21 Oct 2026 07:27:00 GMT", Some(0)),
            ("99999999999999999999999", Some(MAX_BACKOFF_MS)),
            ("", None),
            ("soon", None),
            ("-3", None),
            ("1.5", None),
        ] {
            assert_eq!(retry_after_ms(value, now), wait, "{value:?}");
        }
        // no more than 20 s, and the usual wait where it cannot be read
        let wait = |value| {
            Retries::default()
                .next_wait(&params(100, 4.0), Some(&answer(503, Some(value), "")))
                .unwrap()
                .as_millis() as u64
        };
        assert_eq!(wait("3600"), MAX_BACKOFF_MS);
        for value in ["soon", "Wed, 21 Oct 2015 07:28:00 GMT"] {
            assert!((50..=100).contains(&wait(value)), "{value}");
        }
    }

    #[test]
    fn a_throttled_request_has_more_retries() {
        let count = |retries, throttled: Option<&Response>| {
            let params = HttpParams {
                retries,
                ..params(1, 1.0)
            };
            let mut used = Retries::default();
            while used.next_wait(&params, throttled).is_some() {}
            used.used
        };
        let slow = answer(503, None, "");
        assert_eq!(count(3, None), 3);
        assert_eq!(count(3, Some(&slow)), 3 + THROTTLE_EXTRA_RETRIES);
        assert_eq!(count(0, Some(&slow)), 0);
    }

    #[test]
    fn throttled_is_a_status_or_slow_down() {
        let slow = "<Error><Code>SlowDown</Code></Error>";
        for (status, body, throttled) in [
            (429, "", true),
            (503, "", true),
            (500, slow, true),
            (400, slow, true),
            (200, slow, false),
            (500, "", false),
            (403, "<Error><Code>AccessDenied</Code></Error>", false),
        ] {
            assert_eq!(is_throttled(&answer(status, None, body)), throttled, "{status} {body}");
        }
    }
}
