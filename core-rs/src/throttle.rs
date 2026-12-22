//! In-memory failed-login throttle (per normalised username).
//! Source-available, All Rights Reserved (see LICENSE).
//!
//! Single-process, fixed-window policy: after `MAX_FAILURES` failed attempts
//! for a username within `WINDOW`, that username is rejected with HTTP 429 for
//! `LOCKOUT`. A successful login clears the counter. Unknown usernames are
//! tracked identically so the throttle does not reveal which accounts exist.
//!
//! Trade-off: an attacker who knows a username can lock it out for the lockout
//! duration. That is bounded (minutes) and deliberate; a dedicated rate limiter
//! at the reverse proxy is still recommended for internet-facing deployments.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_FAILURES: u32 = 10;
const WINDOW: Duration = Duration::from_secs(15 * 60);
const LOCKOUT: Duration = Duration::from_secs(5 * 60);
/// Upper bound on tracked usernames to keep memory bounded under spraying.
const MAX_TRACKED: usize = 10_000;

struct Entry {
    failures: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

#[derive(Default)]
pub struct LoginThrottle {
    inner: Mutex<HashMap<String, Entry>>,
}

impl LoginThrottle {
    pub fn new() -> Self {
        Self::default()
    }

    /// `Some(retry_after_secs)` when the username is currently locked out.
    pub fn check(&self, key: &str) -> Option<u64> {
        let now = Instant::now();
        let map = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        map.get(key).and_then(|entry| {
            entry
                .locked_until
                .filter(|until| *until > now)
                .map(|until| (until - now).as_secs().max(1))
        })
    }

    /// Record a failed attempt. Returns non-zero if this attempt triggers (or
    /// is still inside) a lockout.
    pub fn record_failure(&self, key: &str) -> u64 {
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap_or_else(|err| err.into_inner());

        if map.len() >= MAX_TRACKED && !map.contains_key(key) {
            map.retain(|_, entry| {
                entry.locked_until.is_some_and(|until| until > now)
                    || now.saturating_duration_since(entry.window_start) < WINDOW
            });
            if map.len() >= MAX_TRACKED {
                // Still full of live entries: do not grow further. The attempt
                // is rejected either way; it just is not counted.
                return 0;
            }
        }

        let entry = map.entry(key.to_string()).or_insert_with(|| Entry {
            failures: 0,
            window_start: now,
            locked_until: None,
        });
        // A finished lockout or an elapsed window starts a fresh count.
        if entry.locked_until.is_some_and(|until| until <= now)
            || now.saturating_duration_since(entry.window_start) >= WINDOW
        {
            entry.failures = 0;
            entry.window_start = now;
            entry.locked_until = None;
        }
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= MAX_FAILURES {
            entry.locked_until = Some(now + LOCKOUT);
            return LOCKOUT.as_secs();
        }
        0
    }

    pub fn record_success(&self, key: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        map.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_after_max_failures() {
        let throttle = LoginThrottle::new();
        for _ in 0..MAX_FAILURES - 1 {
            assert_eq!(throttle.record_failure("alice"), 0);
            assert_eq!(throttle.check("alice"), None);
        }
        assert!(throttle.record_failure("alice") > 0);
        assert!(throttle.check("alice").is_some());
        // Other usernames are unaffected.
        assert_eq!(throttle.check("bob"), None);
    }

    #[test]
    fn success_clears_failures() {
        let throttle = LoginThrottle::new();
        for _ in 0..MAX_FAILURES - 1 {
            throttle.record_failure("alice");
        }
        throttle.record_success("alice");
        for _ in 0..MAX_FAILURES - 1 {
            assert_eq!(throttle.record_failure("alice"), 0);
        }
        assert_eq!(throttle.check("alice"), None);
    }
}
