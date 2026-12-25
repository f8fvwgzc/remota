//! Keeps bulk file transfers from starving a live video session.
//!
//! Unlimited while no session is active or the link is calm. A congestion signal caps transfers,
//! repeated signals halve the cap, and a quiet period ramps it back to unlimited.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;

use crate::clock;

pub const BITRATE_DROP_PERCENT: i64 = 5;
pub const INITIAL_BYTES_PER_SEC: u64 = 2048 * 1024;
pub const MIN_BYTES_PER_SEC: u64 = 512 * 1024;
pub const MAX_BYTES_PER_SEC: u64 = 32768 * 1024;
pub const COOLDOWN_NS: u64 = 500_000_000;
pub const RECOVERY_DELAY_NS: u64 = 2_000_000_000;
pub const RECOVERY_STEP_NS: u64 = 1_000_000_000;
pub const MAX_BURST_NS: u64 = 20_000_000;
pub const MIN_WAIT_NS: u64 = 1_000_000;
pub const MAX_WAIT_NS: u64 = 250_000_000;

/// Whether a target bitrate change is large enough to count as congestion.
pub fn bitrate_dropped(previous: i64, current: i64) -> bool {
    previous > 0 && current * 100 <= previous * (100 - BITRATE_DROP_PERCENT)
}

#[derive(Default)]
struct State {
    active_sessions: usize,
    /// 0 means unlimited.
    cap: u64,
    last_congestion_ns: u64,
    last_adjust_ns: u64,
    next_allowed_ns: u64,
}

impl State {
    fn congest(&mut self, now: u64) {
        self.last_congestion_ns = now;
        if self.cap != 0 && (now < self.last_adjust_ns || now - self.last_adjust_ns < COOLDOWN_NS) {
            return;
        }
        self.last_adjust_ns = now;
        self.cap = match self.cap {
            0 => INITIAL_BYTES_PER_SEC,
            cap => (cap / 2).max(MIN_BYTES_PER_SEC),
        };
    }

    fn recover(&mut self, now: u64) {
        let start = self.last_congestion_ns + RECOVERY_DELAY_NS;
        if now < start {
            return;
        }
        let base = (start - RECOVERY_STEP_NS).max(self.last_adjust_ns);
        if now < base {
            return;
        }
        let steps = (now - base) / RECOVERY_STEP_NS;
        for _ in 0..steps {
            self.cap += self.cap / 2;
            if self.cap >= MAX_BYTES_PER_SEC {
                self.cap = 0;
                return;
            }
        }
        if steps > 0 {
            self.last_adjust_ns = base + steps * RECOVERY_STEP_NS;
        }
    }

    fn reserve(&mut self, now: u64, bytes: u64) -> u64 {
        if bytes == 0 || self.cap == 0 {
            return 0;
        }
        self.recover(now);
        if self.cap == 0 {
            self.next_allowed_ns = 0;
            return 0;
        }
        let slot = bytes
            .checked_mul(1_000_000_000)
            .map_or(MAX_WAIT_NS, |b| b / self.cap);
        let floor = now.saturating_sub(MAX_BURST_NS);
        self.next_allowed_ns = self.next_allowed_ns.max(floor) + slot;
        if self.next_allowed_ns > now {
            self.next_allowed_ns
        } else {
            0
        }
    }
}

type NowFn = Box<dyn Fn() -> u64 + Send + Sync>;

pub struct TransferPacer {
    now: NowFn,
    state: Mutex<State>,
}

impl Default for TransferPacer {
    fn default() -> Self {
        Self::with_clock(Box::new(clock::now_ns))
    }
}

impl TransferPacer {
    /// The pacer shared by the media sessions (which signal congestion) and the HTTP server.
    pub fn shared() -> Arc<Self> {
        static SHARED: LazyLock<Arc<TransferPacer>> = LazyLock::new(Default::default);
        SHARED.clone()
    }

    pub fn with_clock(now: NowFn) -> Self {
        Self {
            now,
            state: Mutex::default(),
        }
    }

    pub fn current_cap(&self) -> u64 {
        self.state.lock().cap
    }

    pub fn session_started(&self) {
        self.state.lock().active_sessions += 1;
    }

    pub fn session_ended(&self) {
        let mut state = self.state.lock();
        state.active_sessions = state.active_sessions.saturating_sub(1);
        if state.active_sessions == 0 {
            *state = State::default();
        }
    }

    pub fn note_congestion(&self) {
        let now = (self.now)();
        let mut state = self.state.lock();
        if state.active_sessions > 0 {
            state.congest(now);
        }
    }

    /// Books `bytes` and returns the time they may go out, or 0 for "now".
    pub fn reserve_deadline_ns(&self, bytes: usize) -> u64 {
        let now = (self.now)();
        self.state.lock().reserve(now, bytes as u64)
    }

    /// Blocks until `bytes` may be sent. Returns early if the cap is lifted meanwhile.
    pub fn pace(&self, bytes: usize) {
        let target = self.reserve_deadline_ns(bytes);
        if target == 0 {
            return;
        }
        loop {
            let now = (self.now)();
            if now >= target || self.current_cap() == 0 {
                return;
            }
            let wait = (target - now).min(MAX_WAIT_NS);
            if wait < MIN_WAIT_NS {
                return;
            }
            std::thread::sleep(Duration::from_nanos(wait));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    const SEC: u64 = 1_000_000_000;

    fn pacer() -> (TransferPacer, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(10 * SEC));
        let clock = now.clone();
        (
            TransferPacer::with_clock(Box::new(move || clock.load(Ordering::Relaxed))),
            now,
        )
    }

    #[test]
    fn unlimited_without_a_session() {
        let (pacer, _) = pacer();
        pacer.note_congestion();
        assert_eq!(
            (pacer.current_cap(), pacer.reserve_deadline_ns(1 << 20)),
            (0, 0)
        );
    }

    #[test]
    fn congestion_caps_then_halves_after_the_cooldown() {
        let (pacer, now) = pacer();
        pacer.session_started();
        pacer.note_congestion();
        assert_eq!(pacer.current_cap(), INITIAL_BYTES_PER_SEC);
        pacer.note_congestion();
        assert_eq!(pacer.current_cap(), INITIAL_BYTES_PER_SEC);
        for expected in [
            INITIAL_BYTES_PER_SEC / 2,
            MIN_BYTES_PER_SEC,
            MIN_BYTES_PER_SEC,
        ] {
            now.fetch_add(COOLDOWN_NS, Ordering::Relaxed);
            pacer.note_congestion();
            assert_eq!(pacer.current_cap(), expected);
        }
    }

    #[test]
    fn calm_ramps_back_to_unlimited() {
        let (pacer, now) = pacer();
        pacer.session_started();
        pacer.note_congestion();
        assert!(pacer.reserve_deadline_ns(1 << 20) > 0);
        now.fetch_add(RECOVERY_DELAY_NS, Ordering::Relaxed);
        pacer.reserve_deadline_ns(1);
        assert_eq!(pacer.current_cap(), INITIAL_BYTES_PER_SEC * 3 / 2);
        now.fetch_add(30 * SEC, Ordering::Relaxed);
        assert_eq!(
            (pacer.reserve_deadline_ns(1 << 20), pacer.current_cap()),
            (0, 0)
        );
    }

    #[test]
    fn last_session_ending_lifts_the_cap() {
        let (pacer, _) = pacer();
        pacer.session_started();
        pacer.note_congestion();
        pacer.session_ended();
        assert_eq!(pacer.current_cap(), 0);
    }

    #[test]
    fn five_percent_is_the_congestion_threshold() {
        assert!(bitrate_dropped(100, 95));
        assert!(!bitrate_dropped(100, 96));
        assert!(!bitrate_dropped(0, 0));
    }
}
