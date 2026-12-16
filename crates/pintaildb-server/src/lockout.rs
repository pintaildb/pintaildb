//! Refusing logins from a client address that failed too often (`[limits] max_failed_logins` in
//! `failed_login_window_secs`): a client guessing passwords gets a few tries a minute, over both protocols together.

use crate::lock;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How many addresses the failures are kept for at most; past it, those whose failures are all older than the window
/// are forgotten first, then all.
const MAX_ADDRESSES: usize = 100_000;

pub(crate) struct Lockout {
    max: usize,
    window: Duration,
    /// the times of each address's failed logins within the window, oldest first
    failures: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl Lockout {
    /// The lockout of `max` failed logins in `window`; none for a `max` of 0.
    pub(crate) fn new(max: u32, window: Duration) -> Option<Self> {
        (max > 0).then(|| Self {
            max: max as usize,
            window,
            failures: Mutex::default(),
        })
    }

    /// Whether `address` failed `max` logins within the window, so that its logins are refused until the oldest of
    /// them is older than the window.
    pub(crate) fn locked(&self, address: IpAddr, now: Instant) -> bool {
        let mut failures = lock(&self.failures);
        let Some(times) = failures.get_mut(&address) else {
            return false;
        };
        self.forget_old(times, now);
        if times.is_empty() {
            failures.remove(&address);
            return false;
        }
        times.len() >= self.max
    }

    /// Counts a failed login of `address`.
    pub(crate) fn failed(&self, address: IpAddr, now: Instant) {
        let mut failures = lock(&self.failures);
        if failures.len() >= MAX_ADDRESSES && !failures.contains_key(&address) {
            failures.retain(|_, times| {
                self.forget_old(times, now);
                !times.is_empty()
            });
            if failures.len() >= MAX_ADDRESSES {
                failures.clear();
            }
        }
        let times = failures.entry(address).or_default();
        self.forget_old(times, now);
        times.push_back(now);
        // a locked address keeps no more than it needs to stay locked
        while times.len() > self.max {
            times.pop_front();
        }
    }

    fn forget_old(&self, times: &mut VecDeque<Instant>, now: Instant) {
        while times
            .front()
            .is_some_and(|&time| now.saturating_duration_since(time) >= self.window)
        {
            times.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_locked_after_max_failures_until_they_age_out_of_the_window() {
        let lockout = Lockout::new(3, Duration::from_secs(60)).unwrap();
        let start = Instant::now();
        let (one, two): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        for second in 0..3 {
            assert!(!lockout.locked(one, start + Duration::from_secs(second)));
            lockout.failed(one, start + Duration::from_secs(second));
        }
        assert!(lockout.locked(one, start + Duration::from_secs(3)));
        assert!(!lockout.locked(two, start + Duration::from_secs(3)));
        // the first failure leaves the window at 60 s
        assert!(lockout.locked(one, start + Duration::from_secs(59)));
        assert!(!lockout.locked(one, start + Duration::from_secs(60)));
        // by 61 s the failure at 1 s has left too: the ones at 2 s and 61 s are not yet 3
        lockout.failed(one, start + Duration::from_secs(61));
        assert!(!lockout.locked(one, start + Duration::from_secs(61)));
        lockout.failed(one, start + Duration::from_secs(61));
        assert!(lockout.locked(one, start + Duration::from_secs(61)));
        assert!(!lockout.locked(one, start + Duration::from_secs(122)));
        assert!(lock(&lockout.failures).is_empty());
        assert!(Lockout::new(0, Duration::from_secs(60)).is_none());
    }
}
