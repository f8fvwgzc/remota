//! The LAN access code: session cookies, and backing off addresses that keep guessing.

use std::collections::HashMap;
use std::time::{Duration, Instant};

const COOKIE: &str = "tr_direct";
const WINDOW: Duration = Duration::from_secs(60);
const MAX_FAILURES: usize = 5;
const MAX_TRACKED_PEERS: usize = 256;

/// Recent failed attempts of each client address, oldest first.
#[derive(Debug, Default)]
pub struct AuthFailures(HashMap<String, Vec<Instant>>);

impl AuthFailures {
    fn forget_expired(&mut self, now: Instant) {
        self.0.retain(|_, stamps| {
            stamps.retain(|at| now.duration_since(*at) < WINDOW);
            !stamps.is_empty()
        });
    }

    /// Seconds until `peer` may try again, or `None` if it may try now.
    pub fn retry_after(&mut self, peer: &str, now: Instant) -> Option<u64> {
        self.forget_expired(now);
        let stamps = self
            .0
            .get(peer)
            .filter(|stamps| stamps.len() >= MAX_FAILURES)?;
        let left = WINDOW.saturating_sub(now.duration_since(*stamps.first()?));
        Some((left.as_secs_f64().ceil() as u64).clamp(1, WINDOW.as_secs()))
    }

    pub fn record(&mut self, peer: &str, now: Instant) {
        self.forget_expired(now);
        if !self.0.contains_key(peer)
            && self.0.len() >= MAX_TRACKED_PEERS
            && let Some(oldest) = self.0.iter().min_by_key(|(_, stamps)| stamps.last())
        {
            let oldest = oldest.0.clone();
            self.0.remove(&oldest);
        }
        self.0.entry(peer.to_owned()).or_default().push(now);
    }

    pub fn clear(&mut self, peer: &str) {
        self.0.remove(peer);
    }

    pub fn clear_all(&mut self) {
        self.0.clear();
    }
}

pub fn session_cookie(token: &str) -> String {
    format!("{COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age=31536000")
}

pub fn expired_cookie() -> String {
    format!("{COOKIE}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0")
}

/// The access code in a `Cookie` header, if there is one.
pub fn cookie_token(header: &str) -> Option<&str> {
    header
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find_map(|(name, value)| (name == COOKIE).then_some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn five_failures_block_one_address_until_the_first_expires() {
        let mut failures = AuthFailures::default();
        let start = Instant::now();
        for i in 0..5 {
            assert_eq!(failures.retry_after("a", start + SEC * i), None);
            failures.record("a", start + SEC * i);
        }
        assert_eq!(failures.retry_after("a", start + SEC * 4), Some(56));
        assert_eq!(
            failures.retry_after("a", start + Duration::from_millis(59_999)),
            Some(1)
        );
        assert_eq!(failures.retry_after("b", start + SEC * 4), None);
        assert_eq!(failures.retry_after("a", start + SEC * 60), None);
    }

    #[test]
    fn success_and_reconfiguration_clear_failures() {
        let mut failures = AuthFailures::default();
        let now = Instant::now();
        for peer in ["a", "b"] {
            (0..5).for_each(|_| failures.record(peer, now));
        }
        failures.clear("a");
        assert_eq!(
            (
                failures.retry_after("a", now),
                failures.retry_after("b", now)
            ),
            (None, Some(60))
        );
        failures.clear_all();
        assert_eq!(failures.retry_after("b", now), None);
    }

    #[test]
    fn only_the_latest_256_addresses_are_tracked() {
        let mut failures = AuthFailures::default();
        let start = Instant::now();
        for i in 0..300u32 {
            failures.record(&i.to_string(), start + Duration::from_millis(u64::from(i)));
        }
        assert_eq!(failures.0.len(), MAX_TRACKED_PEERS);
        assert!(!failures.0.contains_key("43") && failures.0.contains_key("44"));
    }

    #[test]
    fn cookies() {
        assert_eq!(cookie_token("other=a; tr_direct=ABC=1"), Some("ABC=1"));
        assert_eq!(cookie_token("tr_direct="), Some(""));
        assert_eq!(
            cookie_token("tr_direct=first; tr_direct=second"),
            Some("first")
        );
        for header in ["", "tr_direct", "xtr_direct=a", "a=tr_direct"] {
            assert_eq!(cookie_token(header), None, "{header}");
        }
    }
}
