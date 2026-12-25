//! What is known about the network path to the peer, and how fast to send on it.

use crate::bwe::Bwe;

/// How long a path counts as impaired after the last sign of it.
const IMPAIRMENT_US: u64 = 3_000_000;
const CLEAN_LAN_RTT_MS: f64 = 15.0;
const FALLBACK_TARGET_BPS: u32 = 4_000_000;
/// Refilling never makes up for more than this, however late it comes.
const MAX_REFILL_US: u64 = 50_000;

pub struct Path {
    pub bwe: Bwe,
    /// The last measured round-trip time; 0 if unknown.
    pub rtt_ms: f64,
    last_impairment_us: Option<u64>,
}

impl Path {
    pub fn new(bwe: Bwe) -> Self {
        Self {
            bwe,
            rtt_ms: 0.0,
            last_impairment_us: None,
        }
    }

    pub fn note_impairment(&mut self, now_us: u64) {
        self.last_impairment_us = Some(now_us);
    }

    /// Whether the estimator sees congestion or loss at this moment.
    pub fn is_actively_impaired(&self) -> bool {
        self.bwe.in_overuse() || self.bwe.qdelay_ms >= 35.0 || self.bwe.last_loss_rate >= 0.02
    }

    /// Whether the path is impaired or was so a moment ago.
    pub fn is_impaired(&self, now_us: u64) -> bool {
        let decreased_us = u64::try_from(self.bwe.last_decrease_us).unwrap_or(0);
        self.is_actively_impaired()
            || self
                .last_impairment_us
                .is_some_and(|since| now_us <= since + IMPAIRMENT_US)
            || (self.bwe.had_overuse
                && (decreased_us == 0 || now_us <= decreased_us + IMPAIRMENT_US))
    }

    pub fn is_clean_lan(&self, now_us: u64) -> bool {
        let base_rtt_ms = if self.bwe.min_rtt_ms > 0.0 {
            self.bwe.min_rtt_ms
        } else {
            self.rtt_ms
        };
        base_rtt_ms < CLEAN_LAN_RTT_MS && !self.is_impaired(now_us)
    }

    pub fn pacing(&self, now_us: u64) -> Pacing {
        let target_bps = f64::from(match self.bwe.target_bps {
            0 => FALLBACK_TARGET_BPS,
            bps => bps,
        });
        let bytes_per_s = |factor: f64, floor: f64| (target_bps * factor).max(floor) / 8.0;
        if self.bwe.in_overuse() {
            let bytes_per_s = bytes_per_s(1.4, 1_200_000.0);
            Pacing {
                bytes_per_s,
                max_burst: (bytes_per_s * 0.010).clamp(4096.0, 8192.0),
            }
        } else if self.is_clean_lan(now_us) {
            let bytes_per_s = bytes_per_s(2.5, 2_500_000.0);
            Pacing {
                bytes_per_s,
                max_burst: (bytes_per_s * 0.040).max(262_144.0),
            }
        } else {
            let bytes_per_s = bytes_per_s(1.75, 1_800_000.0);
            Pacing {
                bytes_per_s,
                max_burst: (bytes_per_s * 0.012).clamp(6144.0, 49_152.0),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pacing {
    pub bytes_per_s: f64,
    /// How many bytes may leave at once after a pause, and how far the bucket may go into debt.
    pub max_burst: f64,
}

/// A token bucket. Sending may put it into debt, which has to be paid off before more is sent.
#[derive(Debug, Default)]
pub struct Bucket {
    /// In bytes.
    pub tokens: f64,
    last_refill_us: Option<u64>,
}

impl Bucket {
    /// Adds what has been earned since the last call. The first call fills the bucket.
    pub fn refill(&mut self, pacing: Pacing, now_us: u64) {
        let elapsed_us = match self.last_refill_us {
            Some(last) => now_us.saturating_sub(last).min(MAX_REFILL_US),
            None => {
                self.tokens = pacing.max_burst;
                0
            }
        };
        self.last_refill_us = Some(now_us);
        self.tokens += pacing.bytes_per_s * (elapsed_us as f64 / 1e6);
        self.tokens = self.tokens.min(pacing.max_burst);
    }

    pub fn spend(&mut self, bytes: usize, max_debt: f64) {
        self.tokens = (self.tokens - bytes as f64).max(-max_debt);
    }

    /// How long until the debt is paid off, within sensible bounds for one wait.
    pub fn wait_us(&self, pacing: Pacing) -> u64 {
        ((-self.tokens / (pacing.bytes_per_s / 1e6)) as u64 + 1).clamp(50, 15_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bwe::{BandwidthUsage, RateState};

    const S: u64 = 1_000_000;

    fn path(rtt_ms: f64) -> Path {
        let mut path = Path::new(Bwe::new(300_000, 25_000_000));
        path.rtt_ms = rtt_ms;
        path.bwe.target_bps = 8_000_000;
        path
    }

    #[test]
    fn pacing_follows_the_state_of_the_path() {
        let mut path = path(5.0);
        let clean_lan = path.pacing(S);
        assert_eq!(clean_lan.bytes_per_s, 2_500_000.0);
        assert_eq!(clean_lan.max_burst, 262_144.0);

        path.bwe.min_rtt_ms = 40.0;
        let normal = path.pacing(S);
        assert_eq!(normal.bytes_per_s, 1_750_000.0);
        assert_eq!(normal.max_burst, 21_000.0);

        path.bwe.rate_state = RateState::Decrease;
        let congested = path.pacing(S);
        assert_eq!(congested.bytes_per_s, 1_400_000.0);
        assert_eq!(congested.max_burst, 8192.0);

        path.bwe.target_bps = 300_000;
        assert_eq!(path.pacing(S).bytes_per_s, 150_000.0);
        assert_eq!(path.pacing(S).max_burst, 4096.0);
    }

    #[test]
    fn an_impairment_lasts_three_seconds() {
        let mut path = path(5.0);
        assert!(path.is_clean_lan(S));
        path.note_impairment(S);
        assert!(!path.is_clean_lan(4 * S));
        assert!(path.is_clean_lan(4 * S + 1));

        path.bwe.had_overuse = true;
        assert!(path.is_impaired(100 * S));
        path.bwe.last_decrease_us = 10 * S as i64;
        assert!(path.is_impaired(13 * S));
        assert!(!path.is_impaired(13 * S + 1));

        path.bwe.usage = BandwidthUsage::Overuse;
        assert!(path.is_impaired(100 * S));
    }

    #[test]
    fn a_bucket_fills_up_goes_into_debt_and_recovers() {
        let pacing = Pacing {
            bytes_per_s: 1_000_000.0,
            max_burst: 10_000.0,
        };
        let mut bucket = Bucket::default();
        bucket.refill(pacing, S);
        assert_eq!(bucket.tokens, 10_000.0);
        bucket.spend(12_000, pacing.max_burst);
        assert_eq!(bucket.tokens, -2000.0);
        assert_eq!(bucket.wait_us(pacing), 2001);
        bucket.refill(pacing, S + 2001);
        assert_eq!(bucket.tokens.round(), 1.0);

        bucket.spend(50_000, pacing.max_burst);
        assert_eq!(bucket.tokens, -10_000.0);
        bucket.refill(pacing, 10 * S);
        assert_eq!(bucket.tokens, 10_000.0, "50 ms earn 50 000 bytes");
        // A clock that stands still earns nothing.
        bucket.spend(1, pacing.max_burst);
        bucket.refill(pacing, 10 * S);
        assert_eq!(bucket.tokens, 9999.0);
    }
}
