//! Failed-login throttling per client address (memory only).
//! Bounded in size and concurrency-aware so bursts can't bypass the limit
//! while Argon2id is running.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(600);
const MAX_FAILURES: usize = 10;
const MAX_IN_FLIGHT_PER_IP: usize = 2;
const MAX_TRACKED_IPS: usize = 4096;

#[derive(Default)]
struct Entry {
    failures: Vec<Instant>,
    in_flight: usize,
}

impl Entry {
    fn prune(&mut self) {
        self.failures.retain(|t| t.elapsed() < WINDOW);
    }

    fn empty(&self) -> bool {
        self.failures.is_empty() && self.in_flight == 0
    }
}

#[derive(Default)]
pub struct LoginLimiter(Mutex<HashMap<IpAddr, Entry>>);

/// Released automatically when a sign-in attempt finishes (even on early return).
pub struct LoginAttempt<'a> {
    limiter: &'a LoginLimiter,
    ip: IpAddr,
    finished: bool,
}

impl LoginAttempt<'_> {
    pub fn failed(mut self) {
        self.finished = true;
        self.limiter.finish(self.ip, true);
    }

    pub fn succeeded(mut self) {
        self.finished = true;
        self.limiter.finish(self.ip, false);
    }
}

impl Drop for LoginAttempt<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let mut map = self.limiter.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = map.get_mut(&self.ip) {
                e.in_flight = e.in_flight.saturating_sub(1);
                e.prune();
                if e.empty() {
                    map.remove(&self.ip);
                }
            }
        }
    }
}

impl LoginLimiter {
    /// Reserve a sign-in slot for `ip`. Returns `None` if this address is
    /// rate-limited or already has too many concurrent sign-in attempts.
    pub fn begin(&self, ip: IpAddr) -> Option<LoginAttempt<'_>> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TRACKED_IPS && !map.contains_key(&ip) {
            map.retain(|_, e| {
                e.prune();
                !e.empty()
            });
            // Still full under a rotating-IP flood: reject new entries instead of OOMing.
            if map.len() >= MAX_TRACKED_IPS {
                return None;
            }
        }
        if let Some(e) = map.get_mut(&ip) {
            e.prune();
            if e.failures.len() + e.in_flight >= MAX_FAILURES || e.in_flight >= MAX_IN_FLIGHT_PER_IP {
                return None;
            }
            e.in_flight += 1;
        } else {
            map.insert(ip, Entry { failures: Vec::new(), in_flight: 1 });
        }
        Some(LoginAttempt { limiter: self, ip, finished: false })
    }

    fn finish(&self, ip: IpAddr, failed: bool) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !failed {
            map.remove(&ip);
            return;
        }
        let e = map.entry(ip).or_default();
        e.in_flight = e.in_flight.saturating_sub(1);
        e.prune();
        e.failures.push(Instant::now());
    }

    /// Too many recent failures from this address? (Does not allocate a new map entry.)
    #[cfg(test)]
    pub fn blocked(&self, ip: IpAddr) -> bool {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(e) = map.get_mut(&ip) else { return false };
        e.prune();
        let blocked = e.failures.len() + e.in_flight >= MAX_FAILURES;
        if e.empty() {
            map.remove(&ip);
        }
        blocked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_repeated_failures_and_resets_on_success() {
        let l = LoginLimiter::default();
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        for _ in 0..MAX_FAILURES {
            let a = l.begin(ip).expect("allowed before limit");
            a.failed();
        }
        assert!(l.blocked(ip));
        assert!(l.begin(ip).is_none());
        let other: IpAddr = "10.0.0.6".parse().unwrap();
        assert!(!l.blocked(other), "per address, without inserting an entry");
        l.begin(other).unwrap().succeeded();
        assert!(!l.blocked(other));
    }

    #[test]
    fn caps_concurrent_in_flight_attempts_per_ip() {
        let l = LoginLimiter::default();
        let ip: IpAddr = "10.0.0.9".parse().unwrap();
        let a1 = l.begin(ip).unwrap();
        let a2 = l.begin(ip).unwrap();
        assert!(l.begin(ip).is_none(), "3rd concurrent login from same IP blocked");
        drop(a1);
        assert!(l.begin(ip).is_some(), "slot freed on drop");
        drop(a2);
    }
}
