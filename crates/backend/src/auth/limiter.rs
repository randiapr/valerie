// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Slows down password guessing on the sign-in page: after 5 failures for an email, each
//! further attempt waits out a lockout that doubles (30 s, 1 min, 2 min, … up to 15 min).
//! A success clears it. In memory: a restart forgets, which only helps the honest user.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FREE_ATTEMPTS: u32 = 5;
const FIRST_LOCKOUT: Duration = Duration::from_secs(30);
const MAX_LOCKOUT: Duration = Duration::from_secs(15 * 60);
/// Past this many tracked emails, entries that aren't locked out are dropped, so guesses at
/// made-up emails can't grow the map without bound.
const MAX_TRACKED: usize = 10_000;

#[derive(Default)]
pub struct LoginLimiter {
    failures: Mutex<HashMap<String, (u32, Option<Instant>)>>,
}

impl LoginLimiter {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u32, Option<Instant>)>> {
        self.failures.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How long `key` must still wait, if it is locked out.
    pub fn locked_for(&self, key: &str) -> Option<Duration> {
        let (_, until) = *self.map().get(key)?;
        let left = until?.checked_duration_since(Instant::now())?;
        (!left.is_zero()).then_some(left)
    }

    pub fn failed(&self, key: &str) {
        let mut map = self.map();
        if map.len() >= MAX_TRACKED && !map.contains_key(key) {
            let now = Instant::now();
            map.retain(|_, (_, until)| until.is_some_and(|u| u > now));
        }
        let entry = map.entry(key.to_owned()).or_default();
        entry.0 += 1;
        if entry.0 >= FREE_ATTEMPTS {
            let doublings = (entry.0 - FREE_ATTEMPTS).min(10);
            let lockout = (FIRST_LOCKOUT * 2u32.pow(doublings)).min(MAX_LOCKOUT);
            entry.1 = Some(Instant::now() + lockout);
        }
    }

    pub fn succeeded(&self, key: &str) {
        self.map().remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_out_after_five_failures_and_clears_on_success() {
        let l = LoginLimiter::default();
        for _ in 0..4 {
            l.failed("a@x.io");
            assert_eq!(l.locked_for("a@x.io"), None);
        }
        l.failed("a@x.io");
        let first = l.locked_for("a@x.io").unwrap();
        assert!(first <= FIRST_LOCKOUT && first > Duration::from_secs(25));
        l.failed("a@x.io");
        assert!(l.locked_for("a@x.io").unwrap() > FIRST_LOCKOUT, "doubles");
        assert_eq!(l.locked_for("b@x.io"), None, "per email");
        l.succeeded("a@x.io");
        assert_eq!(l.locked_for("a@x.io"), None);
    }

    #[test]
    fn stays_bounded() {
        let l = LoginLimiter::default();
        for _ in 0..FREE_ATTEMPTS {
            l.failed("victim@x.io");
        }
        for i in 0..MAX_TRACKED + 10 {
            l.failed(&format!("u{i}@x.io"));
        }
        assert!(l.map().len() <= MAX_TRACKED, "{}", l.map().len());
        assert!(
            l.locked_for("victim@x.io").is_some(),
            "active lockouts survive pruning"
        );
    }
}
