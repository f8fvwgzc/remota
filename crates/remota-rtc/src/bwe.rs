//! Bandwidth estimation from transport-wide congestion control feedback
//! (draft-holmer-rmcat-transport-wide-cc-extensions-01): a trendline delay estimator, one-way
//! queueing delay, additive-increase rate control and a loss controller.
//!
//! The floating-point expressions keep the shape of the C original, so that both give the same
//! bits.

use std::iter::repeat_n;

#[cfg(test)]
mod chaos;
#[cfg(test)]
pub(crate) mod golden;
#[cfg(test)]
mod tests;

const PACKET_RING: usize = 4096;
/// How far back a packet that already left the ring is still counted, once.
const REPORTED_WINDOW: u16 = 16384;
const TREND_WINDOW: usize = 20;
const RATE_SAMPLES: usize = 64;

const DEFAULT_MIN_BPS: u32 = 300_000;
const DEFAULT_MAX_BPS: u32 = 25_000_000;
const BURST_GROUP_US: i64 = 5_000;
const BURST_MAX_RECV_US: i64 = 35_000;
const TREND_GAIN: f64 = 4.0;
const TREND_SMOOTH: f64 = 0.9;
const K_UP: f64 = 0.0087;
const K_DOWN: f64 = 0.00018;
const MIN_THRESHOLD_MS: f64 = 6.0;
const MAX_THRESHOLD_MS: f64 = 600.0;
const MAX_THRESHOLD_DT_MS: f64 = 100.0;
const OVERUSE_TIME_MS: f64 = 85.0;
const RATE_WINDOW_US: i64 = 350_000;
const FAST_RATE_WINDOW_US: i64 = 120_000;
const SENT_BUCKET_US: i64 = 20_000;
const OWD_WINDOW_US: i64 = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandwidthUsage {
    Normal,
    Underuse,
    Overuse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateState {
    Increase,
    Hold,
    Decrease,
}

/// The feedback packet was malformed. The estimator did not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedFeedback;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reported {
    No,
    Lost,
    Received,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SentPacket {
    seq: u16,
    size: u16,
    reported: Reported,
    send_us: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Burst {
    first_send_us: i64,
    last_send_us: i64,
    first_recv_us: i64,
    last_recv_us: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct TrendPoint {
    arrival_ms: f64,
    smoothed_delay_ms: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct RateSample {
    time_us: i64,
    bytes: u32,
}

/// All times are in microseconds on the caller's monotonic clock, where 0 means "never".
#[derive(Debug, Clone, PartialEq)]
pub struct Bwe {
    pub min_bps: u32,
    pub max_bps: u32,
    pub delay_target_bps: u32,
    pub loss_target_bps: u32,
    /// What the encoder and the pacer should aim for.
    pub target_bps: u32,
    pub last_notified_bps: u32,
    pub last_notify_us: i64,
    pub usage: BandwidthUsage,
    pub rate_state: RateState,
    pub had_overuse: bool,
    pub last_decrease_us: i64,
    pub qdelay_ms: f64,
    pub last_loss_rate: f64,
    pub rtt_ms: f64,
    /// The lowest round-trip time of the last 5 to 10 s; 0 if unknown.
    pub min_rtt_ms: f64,

    sent_packets: Box<[Option<SentPacket>]>,
    reported_seqs: [u64; REPORTED_WINDOW as usize / 64],
    last_sent_seq: Option<u16>,

    /// 24 bits, in units of 64 ms.
    last_ref_time: Option<u32>,
    ref_time_base_us: i64,

    prev_burst: Option<Burst>,
    cur_burst: Option<Burst>,

    accumulated_delay_ms: f64,
    smoothed_delay_ms: f64,
    first_arrival_ms: Option<f64>,
    last_trend_arrival_ms: f64,
    prev_modified_trend: f64,
    threshold_ms: f64,
    overuse_time_ms: f64,
    overuse_counter: u32,
    num_deltas: u32,
    trend: [TrendPoint; TREND_WINDOW],
    trend_count: usize,
    trend_head: usize,

    last_rate_update_us: i64,
    last_overuse_us: i64,
    fb_max_send_us: Option<i64>,
    was_idle: bool,
    idle_exit_us: i64,
    burst_ramp_until_us: i64,

    acked: RateWindow,
    acked_bps: f64,
    fast_acked_bps: f64,

    has_owd: bool,
    owd_win_cur_us: i64,
    owd_win_prev_us: i64,
    owd_win_start_us: i64,
    owd_anchor_us: i64,
    last_owd_change_us: i64,
    qdelay_high_since_us: i64,

    sent: RateWindow,
    sent_bucket_start_us: i64,
    sent_bps: f64,

    loss_win_recv: u32,
    loss_win_lost: u32,
    loss_win_start_us: i64,
    last_loss_decrease_us: i64,

    rtt_win_cur_ms: f64,
    rtt_win_prev_ms: f64,
    rtt_win_start_us: i64,
}

impl Bwe {
    /// 0 selects the default of 300 kbit/s or 25 Mbit/s.
    pub fn new(min_bps: u32, max_bps: u32) -> Self {
        let min_bps = if min_bps > 0 {
            min_bps
        } else {
            DEFAULT_MIN_BPS
        };
        let max_bps = if max_bps > 0 {
            max_bps
        } else {
            DEFAULT_MAX_BPS
        };
        let max_bps = max_bps.max(min_bps);
        let start_bps = 4_000_000.clamp(min_bps, max_bps);
        Self {
            min_bps,
            max_bps,
            delay_target_bps: start_bps,
            loss_target_bps: max_bps,
            target_bps: start_bps,
            last_notified_bps: start_bps,
            last_notify_us: 0,
            usage: BandwidthUsage::Normal,
            rate_state: RateState::Increase,
            had_overuse: false,
            last_decrease_us: 0,
            qdelay_ms: 0.0,
            last_loss_rate: 0.0,
            rtt_ms: 0.0,
            min_rtt_ms: 0.0,
            sent_packets: vec![None; PACKET_RING].into(),
            reported_seqs: [0; REPORTED_WINDOW as usize / 64],
            last_sent_seq: None,
            last_ref_time: None,
            ref_time_base_us: 0,
            prev_burst: None,
            cur_burst: None,
            accumulated_delay_ms: 0.0,
            smoothed_delay_ms: 0.0,
            first_arrival_ms: None,
            last_trend_arrival_ms: 0.0,
            prev_modified_trend: 0.0,
            threshold_ms: 12.5,
            overuse_time_ms: 0.0,
            overuse_counter: 0,
            num_deltas: 0,
            trend: [TrendPoint::default(); TREND_WINDOW],
            trend_count: 0,
            trend_head: 0,
            last_rate_update_us: 0,
            last_overuse_us: 0,
            fb_max_send_us: None,
            was_idle: false,
            idle_exit_us: 0,
            burst_ramp_until_us: 0,
            acked: RateWindow::default(),
            acked_bps: 0.0,
            fast_acked_bps: 0.0,
            has_owd: false,
            owd_win_cur_us: 0,
            owd_win_prev_us: 0,
            owd_win_start_us: 0,
            owd_anchor_us: 0,
            last_owd_change_us: 0,
            qdelay_high_since_us: 0,
            sent: RateWindow::default(),
            sent_bucket_start_us: 0,
            sent_bps: 0.0,
            loss_win_recv: 0,
            loss_win_lost: 0,
            loss_win_start_us: 0,
            last_loss_decrease_us: 0,
            rtt_win_cur_ms: 0.0,
            rtt_win_prev_ms: 0.0,
            rtt_win_start_us: 0,
        }
    }

    /// 0 keeps the current limit.
    pub fn set_limits(&mut self, min_bps: u32, max_bps: u32) {
        if min_bps > 0 {
            self.min_bps = min_bps;
        }
        if max_bps > 0 {
            self.max_bps = max_bps;
        }
        self.max_bps = self.max_bps.max(self.min_bps);
        self.delay_target_bps = self.delay_target_bps.clamp(self.min_bps, self.max_bps);
        self.loss_target_bps = self.loss_target_bps.clamp(self.min_bps, self.max_bps);
        self.target_bps = self.combined_target();
    }

    /// Whether the rate is being cut, for the pacer and the playout delay.
    pub fn in_overuse(&self) -> bool {
        self.usage == BandwidthUsage::Overuse || self.rate_state == RateState::Decrease
    }

    pub fn on_rtt(&mut self, rtt_ms: f64, now_us: i64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        self.rtt_ms = rtt_ms;
        let age_us = now_us - self.rtt_win_start_us;
        if self.rtt_win_cur_ms <= 0.0 {
            self.rtt_win_cur_ms = rtt_ms;
            self.rtt_win_prev_ms = rtt_ms;
            self.rtt_win_start_us = now_us;
        } else if now_us > 0 && self.rtt_win_start_us == 0 {
            self.rtt_win_start_us = now_us;
            self.rtt_win_cur_ms = self.rtt_win_cur_ms.min(rtt_ms);
        } else if age_us >= 5_000_000 {
            self.rtt_win_prev_ms = if age_us >= 10_000_000 {
                rtt_ms
            } else {
                self.rtt_win_cur_ms
            };
            self.rtt_win_cur_ms = rtt_ms;
            self.rtt_win_start_us = now_us;
        } else {
            self.rtt_win_cur_ms = self.rtt_win_cur_ms.min(rtt_ms);
        }
        self.min_rtt_ms = self.rtt_win_prev_ms.min(self.rtt_win_cur_ms);
    }

    /// Raises the start rate on a fast path, until feedback arrives. Returns the new target if
    /// it changed.
    pub fn on_initial_rtt(&mut self, rtt_ms: f64) -> Option<u32> {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return None;
        }
        self.on_rtt(rtt_ms, self.last_rate_update_us);
        if rtt_ms >= 20.0 || self.had_overuse || self.num_deltas != 0 {
            return None;
        }
        let start_bps: u32 = match rtt_ms {
            r if r >= 15.0 => 10_000_000,
            _ if self.max_bps >= 30_000_000 => 18_000_000,
            _ => 12_000_000,
        };
        let start_bps = start_bps.clamp(self.min_bps, self.max_bps);
        if start_bps <= self.delay_target_bps {
            return None;
        }
        self.delay_target_bps = start_bps;
        self.target_bps = self.combined_target();
        self.last_notified_bps = self.target_bps;
        Some(self.target_bps)
    }

    /// Records a packet that left with the transport-wide sequence number `seq`.
    pub fn on_packet_sent(&mut self, seq: u16, send_us: i64, size: u16) {
        self.sent_packets[usize::from(seq) % PACKET_RING] = Some(SentPacket {
            seq,
            size,
            reported: Reported::No,
            send_us,
        });
        let (word, bit) = reported_bit(seq);
        self.reported_seqs[word] &= !bit;
        if self
            .last_sent_seq
            .is_none_or(|last| seq.wrapping_sub(last) as i16 > 0)
        {
            self.last_sent_seq = Some(seq);
        }
        self.update_sent_rate(send_us, u32::from(size));
    }

    /// Takes one transport-wide feedback packet (type 205, format 15), RTCP header included.
    /// Returns the new target when the encoder should be told about it.
    pub fn on_twcc_feedback(
        &mut self,
        packet: &[u8],
        now_us: i64,
    ) -> Result<Option<u32>, MalformedFeedback> {
        let feedback = Feedback::parse(packet).ok_or(MalformedFeedback)?;
        self.advance_ref_time(feedback.ref_time);
        let tally = self.apply_reports(&feedback);

        if let Some(owd_us) = tally.last_owd_us {
            self.update_owd(now_us, owd_us);
        }
        if tally.max_send_us.is_some() {
            self.fb_max_send_us = tally.max_send_us;
        }
        self.update_acked_rate(now_us, tally.acked_bytes);
        self.update_delay_target(now_us);
        self.update_loss_target(now_us, tally.received, tally.lost);
        self.target_bps = self.drained_target(now_us);
        Ok(self.notify(now_us))
    }

    fn combined_target(&self) -> u32 {
        self.delay_target_bps.min(self.loss_target_bps)
    }

    fn clamp_bps(&self, bps: f64) -> u32 {
        bps.clamp(f64::from(self.min_bps), f64::from(self.max_bps)) as u32
    }

    fn advance_ref_time(&mut self, ref_time: u32) {
        if let Some(last) = self.last_ref_time {
            // Sign-extends the 24-bit difference.
            let diff = (ref_time.wrapping_sub(last) << 8) as i32 >> 8;
            self.ref_time_base_us = self.ref_time_base_us.wrapping_add(i64::from(diff) * 64_000);
        }
        self.last_ref_time = Some(ref_time);
    }

    fn apply_reports(&mut self, feedback: &Feedback) -> Tally {
        let mut tally = Tally::default();
        for (i, report) in (0..).zip(&feedback.reports) {
            let seq = feedback.base_seq.wrapping_add(i);
            let received = *report != Report::Lost;
            let Some(sent) = &mut self.sent_packets[usize::from(seq) % PACKET_RING] else {
                continue;
            };
            if sent.seq != seq {
                self.report_overwritten(seq, received, &mut tally);
                continue;
            }
            match (received, sent.reported) {
                (true, Reported::No | Reported::Lost) => {
                    sent.reported = Reported::Received;
                    tally.received += 1;
                    tally.acked_bytes += u32::from(sent.size);
                }
                (false, Reported::No) => {
                    sent.reported = Reported::Lost;
                    tally.lost += 1;
                }
                _ => continue,
            }
            let send_us = sent.send_us;
            self.mark_reported(seq);
            if let Report::ReceivedAt(offset_us) = report {
                let recv_us = self.ref_time_base_us.wrapping_add(*offset_us);
                tally.last_owd_us = Some(recv_us.wrapping_sub(send_us));
                tally.max_send_us = tally.max_send_us.max(Some(send_us));
                self.add_to_burst(send_us, recv_us);
            }
        }
        tally
    }

    /// Counts a packet that a later one pushed out of the ring, unless it was counted before.
    fn report_overwritten(&mut self, seq: u16, received: bool, tally: &mut Tally) {
        let is_recent = self
            .last_sent_seq
            .is_some_and(|last| last.wrapping_sub(seq) < REPORTED_WINDOW);
        if !is_recent || !self.mark_reported(seq) {
            return;
        }
        if received {
            tally.received += 1;
        } else {
            tally.lost += 1;
        }
    }

    /// Returns whether `seq` was not marked yet.
    fn mark_reported(&mut self, seq: u16) -> bool {
        let (word, bit) = reported_bit(seq);
        let is_new = self.reported_seqs[word] & bit == 0;
        self.reported_seqs[word] |= bit;
        is_new
    }

    fn update_sent_rate(&mut self, send_us: i64, bytes: u32) {
        if bytes == 0 {
            return;
        }
        let bucket_age_us = send_us - self.sent_bucket_start_us;
        if (0..SENT_BUCKET_US).contains(&bucket_age_us)
            && let Some(last) = self.sent.last_mut()
        {
            last.bytes = last.bytes.wrapping_add(bytes);
            last.time_us = send_us;
            return;
        }
        self.sent.push(send_us, bytes);
        self.sent_bucket_start_us = send_us;
        if let Some(bps) = self.sent.rate_bps(send_us, RATE_WINDOW_US) {
            self.sent_bps = smooth_rate(self.sent_bps, bps);
        }
    }

    fn update_acked_rate(&mut self, now_us: i64, bytes: u32) {
        if bytes == 0 {
            return;
        }
        self.acked.push(now_us, bytes);
        if let Some(bps) = self.acked.rate_bps(now_us, RATE_WINDOW_US) {
            self.acked_bps = smooth_rate(self.acked_bps, bps);
        }
        if let Some(bps) = self.acked.rate_bps(now_us, FAST_RATE_WINDOW_US) {
            self.fast_acked_bps = bps;
        }
    }

    /// Groups packets sent within 5 ms, and feeds the trendline once per group.
    fn add_to_burst(&mut self, send_us: i64, recv_us: i64) {
        let new = Burst {
            first_send_us: send_us,
            last_send_us: send_us,
            first_recv_us: recv_us,
            last_recv_us: recv_us,
        };
        let Some(cur) = &mut self.cur_burst else {
            self.cur_burst = Some(new);
            return;
        };
        if send_us < cur.first_send_us {
            return;
        }
        if send_us - cur.first_send_us <= BURST_GROUP_US
            && recv_us.wrapping_sub(cur.first_recv_us) <= BURST_MAX_RECV_US
        {
            if send_us >= cur.last_send_us {
                cur.last_send_us = send_us;
                cur.last_recv_us = recv_us;
            }
            return;
        }

        let done = std::mem::replace(cur, new);
        let Some(prev) = self.prev_burst.replace(done) else {
            return;
        };
        let send_delta_ms = (done.last_send_us - prev.last_send_us) as f64 / 1000.0;
        let recv_delta_ms = done.last_recv_us.wrapping_sub(prev.last_recv_us) as f64 / 1000.0;
        if (0.0..1000.0).contains(&send_delta_ms)
            && (send_delta_ms > 0.0 || recv_delta_ms > 5.0)
            && recv_delta_ms > -1000.0
            && recv_delta_ms < 2000.0
        {
            self.update_trendline(
                done.last_recv_us as f64 / 1000.0,
                recv_delta_ms - send_delta_ms,
            );
        }
    }

    fn update_trendline(&mut self, recv_ms: f64, delay_delta_ms: f64) {
        let first_arrival_ms = *self.first_arrival_ms.get_or_insert_with(|| {
            self.last_trend_arrival_ms = recv_ms;
            recv_ms
        });
        let delta_t_ms = (recv_ms - self.last_trend_arrival_ms).clamp(0.0, 500.0);
        self.last_trend_arrival_ms = recv_ms;
        self.num_deltas = (self.num_deltas + 1).min(1000);

        self.accumulated_delay_ms += delay_delta_ms;
        self.smoothed_delay_ms = TREND_SMOOTH * self.smoothed_delay_ms
            + (1.0 - TREND_SMOOTH) * self.accumulated_delay_ms;
        self.trend[self.trend_head] = TrendPoint {
            arrival_ms: recv_ms - first_arrival_ms,
            smoothed_delay_ms: self.smoothed_delay_ms,
        };
        self.trend_head = (self.trend_head + 1) % TREND_WINDOW;
        self.trend_count = (self.trend_count + 1).min(TREND_WINDOW);

        let trend = if self.trend_count >= 5 {
            slope(&self.trend[..self.trend_count])
        } else {
            0.0
        };
        let modified_trend = f64::from(self.num_deltas.min(60)) * trend * TREND_GAIN;
        self.detect_overuse(modified_trend, delta_t_ms);
        self.adapt_threshold(modified_trend.abs(), delta_t_ms);
        self.prev_modified_trend = modified_trend;
    }

    fn detect_overuse(&mut self, modified_trend: f64, delta_t_ms: f64) {
        if modified_trend > self.threshold_ms {
            if self.overuse_time_ms < 0.0 {
                self.overuse_time_ms = delta_t_ms * 0.5;
            } else {
                self.overuse_time_ms += delta_t_ms;
            }
            self.overuse_counter += 1;
            if self.overuse_time_ms > OVERUSE_TIME_MS
                && self.overuse_counter > 1
                && modified_trend >= self.prev_modified_trend
            {
                self.overuse_time_ms = 0.0;
                self.overuse_counter = 0;
                self.usage = BandwidthUsage::Overuse;
            }
            return;
        }
        self.overuse_time_ms = -1.0;
        self.overuse_counter = 0;
        self.usage = if modified_trend < -self.threshold_ms {
            BandwidthUsage::Underuse
        } else {
            BandwidthUsage::Normal
        };
    }

    fn adapt_threshold(&mut self, abs_trend: f64, delta_t_ms: f64) {
        if abs_trend > self.threshold_ms + 15.0 {
            return;
        }
        let dt_ms = delta_t_ms.min(MAX_THRESHOLD_DT_MS);
        if abs_trend < self.threshold_ms {
            self.threshold_ms -= K_DOWN * self.threshold_ms * dt_ms;
        } else {
            self.threshold_ms += K_UP * (abs_trend - self.threshold_ms) * dt_ms;
        }
        self.threshold_ms = self.threshold_ms.clamp(MIN_THRESHOLD_MS, MAX_THRESHOLD_MS);
    }

    /// Tracks the queueing delay above the lowest one-way delay of the last 10 to 20 s.
    fn update_owd(&mut self, now_us: i64, owd_us: i64) {
        if !self.has_owd {
            self.has_owd = true;
            self.last_owd_change_us = now_us;
            self.reset_owd(now_us, owd_us);
            self.qdelay_ms = 0.0;
            return;
        }
        if now_us - self.owd_win_start_us >= OWD_WINDOW_US {
            self.owd_win_prev_us = self.owd_win_cur_us;
            self.owd_win_cur_us = owd_us;
            self.owd_win_start_us = now_us;
        } else {
            self.owd_win_cur_us = self.owd_win_cur_us.min(owd_us);
        }
        let base_us = self.owd_win_cur_us.min(self.owd_win_prev_us);
        let mut qdelay_ms = (owd_us.wrapping_sub(base_us) as f64 / 1000.0).max(0.0);
        if owd_us.wrapping_sub(self.owd_anchor_us).wrapping_abs() >= 3_000 {
            self.owd_anchor_us = owd_us;
            self.last_owd_change_us = now_us;
        } else if qdelay_ms > 50.0 && now_us - self.last_owd_change_us >= 600_000 {
            // A delay that stays flat is a new route, not a queue.
            self.reset_owd(now_us, owd_us);
            self.qdelay_high_since_us = 0;
            qdelay_ms = 0.0;
        }
        if qdelay_ms > 95.0 {
            if self.qdelay_high_since_us == 0 {
                self.qdelay_high_since_us = now_us;
            }
        } else if qdelay_ms <= 75.0 {
            self.qdelay_high_since_us = 0;
        }
        self.qdelay_ms = qdelay_ms;
    }

    fn reset_owd(&mut self, now_us: i64, owd_us: i64) {
        self.owd_win_cur_us = owd_us;
        self.owd_win_prev_us = owd_us;
        self.owd_anchor_us = owd_us;
        self.owd_win_start_us = now_us;
    }

    fn is_idle(&self) -> bool {
        self.sent_bps > 0.0
            && self.sent_bps < 500_000.0
            && self.sent_bps < 0.5 * f64::from(self.delay_target_bps)
            && self.sent_bps < 0.5 * f64::from(self.target_bps)
    }

    fn is_semi_idle_healthy(&self) -> bool {
        self.sent_bps > 0.0
            && self.sent_bps < 2_500_000.0
            && self.sent_bps < 0.20 * f64::from(self.delay_target_bps)
            && self.acked_bps >= 0.50 * self.sent_bps
            && self.last_loss_rate < 0.02
    }

    fn is_severe_mismatch(&self) -> bool {
        self.qdelay_ms > 75.0
            && self.fast_acked_bps > 0.0
            && self.sent_bps >= 2_500_000.0
            && self.fast_acked_bps < 0.55 * self.sent_bps
            && (self.acked_bps <= 0.0 || self.acked_bps < 0.72 * self.sent_bps)
    }

    fn is_owd_active(&self, now_us: i64) -> bool {
        self.has_owd && now_us - self.last_owd_change_us < 500_000
    }

    fn is_qdelay_sustained(&self, now_us: i64) -> bool {
        self.is_owd_active(now_us)
            && self.qdelay_high_since_us > 0
            && now_us - self.qdelay_high_since_us >= 1_000_000
    }

    /// 0 on a local network, 1 from 80 ms of round-trip time.
    fn wan_factor(&self) -> f64 {
        let rtt_ms = if self.min_rtt_ms > 0.0 {
            self.min_rtt_ms
        } else {
            self.rtt_ms
        };
        if rtt_ms <= 20.0 {
            0.0
        } else if rtt_ms >= 80.0 {
            1.0
        } else {
            (rtt_ms - 20.0) / 60.0
        }
    }

    fn update_delay_target(&mut self, now_us: i64) {
        if self.last_rate_update_us == 0 {
            self.last_rate_update_us = now_us;
        }
        let dt_sec = ((now_us - self.last_rate_update_us) as f64 / 1e6).clamp(0.0, 1.0);
        let is_idle = self.is_idle();
        self.track_idle_exit(now_us, is_idle);

        let recent_idle = self.idle_exit_us > 0
            && now_us - self.idle_exit_us < 250_000
            && self.qdelay_ms <= 135.0;
        let owd_active = self.is_owd_active(now_us);
        let path = PathState {
            is_idle,
            recent_idle,
            owd_active,
            semi_idle: self.is_semi_idle_healthy() && !self.is_qdelay_sustained(now_us),
            rate_mismatch: owd_active && !recent_idle && self.is_severe_mismatch(),
        };

        let queue_overuse = !is_idle
            && owd_active
            && ((!path.semi_idle && self.qdelay_ms > 95.0) || path.rate_mismatch);
        if self.usage == BandwidthUsage::Overuse || queue_overuse {
            self.usage = BandwidthUsage::Normal;
            self.on_overuse(now_us, &path);
        } else if self.usage == BandwidthUsage::Underuse
            || (!is_idle && owd_active && self.qdelay_ms > 75.0)
        {
            self.rate_state = RateState::Hold;
            self.last_rate_update_us = now_us;
        } else {
            self.on_normal_use(now_us, dt_sec);
        }
    }

    /// Allows a fast ramp for 1 s when sending resumes on a clean, near path.
    fn track_idle_exit(&mut self, now_us: i64, is_idle: bool) {
        if is_idle {
            self.was_idle = true;
            self.burst_ramp_until_us = 0;
        } else if self.was_idle && self.sent_bps >= 0.40 * f64::from(self.delay_target_bps) {
            self.was_idle = false;
            self.idle_exit_us = now_us;
            if !self.had_overuse
                && self.last_loss_rate == 0.0
                && self.qdelay_ms < 20.0
                && self.wan_factor() < 0.35
            {
                self.burst_ramp_until_us = now_us + 1_000_000;
            }
        }
    }

    fn on_overuse(&mut self, now_us: i64, path: &PathState) {
        if path.is_idle {
            self.last_rate_update_us = now_us;
            return;
        }
        let is_isolated = self.last_overuse_us == 0 || now_us - self.last_overuse_us >= 1_000_000;
        self.last_overuse_us = now_us;
        if is_isolated && path.semi_idle {
            self.last_rate_update_us = now_us;
            return;
        }
        self.rate_state = RateState::Decrease;
        self.had_overuse = true;
        self.burst_ramp_until_us = 0;

        let high_queue = !path.semi_idle && path.owd_active && self.qdelay_ms > 75.0;
        let ref_bps = self.decrease_reference(path, high_queue);
        let since_decrease_us = self.since_decrease_us(now_us);
        let post_cut_feedback = self
            .fb_max_send_us
            .is_none_or(|sent| self.last_decrease_us == 0 || sent >= self.last_decrease_us);
        let is_urgent = path.rate_mismatch
            && since_decrease_us >= 120_000
            && 0.80 * ref_bps < 0.70 * f64::from(self.delay_target_bps);
        if (since_decrease_us >= 220_000 && post_cut_feedback)
            || since_decrease_us >= 450_000
            || is_urgent
        {
            let is_sustained = since_decrease_us < 1_000_000;
            let bps = if self.is_app_limited(path, high_queue, is_sustained) {
                0.80 * f64::from(self.delay_target_bps)
            } else {
                self.decreased_rate(path, ref_bps)
            };
            self.delay_target_bps = self.clamp_bps(bps);
            self.last_decrease_us = now_us;
            self.last_rate_update_us = now_us;
        }
    }

    /// 1 s if the rate was never cut.
    fn since_decrease_us(&self, now_us: i64) -> i64 {
        if self.last_decrease_us > 0 {
            now_us - self.last_decrease_us
        } else {
            1_000_000
        }
    }

    /// The delivered rate that a cut starts from.
    fn decrease_reference(&self, path: &PathState, high_queue: bool) -> f64 {
        let ref_bps = if self.acked_bps > 0.0 {
            self.acked_bps
        } else {
            f64::from(self.delay_target_bps)
        };
        let is_fast_lower = self.fast_acked_bps > 0.0 && self.fast_acked_bps < ref_bps;
        if path.rate_mismatch && is_fast_lower {
            self.fast_acked_bps
        } else if high_queue && is_fast_lower {
            self.fast_acked_bps.max(0.60 * ref_bps)
        } else {
            ref_bps
        }
    }

    /// Whether little is acknowledged because little was sent.
    fn is_app_limited(&self, path: &PathState, high_queue: bool, is_sustained: bool) -> bool {
        !path.rate_mismatch
            && !high_queue
            && self.sent_bps > 0.0
            && self.sent_bps < 0.75 * f64::from(self.delay_target_bps)
            && (self.acked_bps <= 0.0 || self.acked_bps >= 0.50 * self.sent_bps)
            && ((!is_sustained
                && (self.qdelay_ms <= 75.0 || path.semi_idle)
                && self.last_loss_rate < 0.06)
                || (self.qdelay_ms <= 75.0
                    && self.last_loss_rate < 0.05
                    && self.acked_bps >= 0.70 * self.sent_bps))
    }

    fn decreased_rate(&self, path: &PathState, ref_bps: f64) -> f64 {
        let delay_target = f64::from(self.delay_target_bps);
        let is_doubtful = self.qdelay_ms <= 95.0
            && self.last_loss_rate < 0.05
            && (path.recent_idle || (self.sent_bps > 0.0 && self.acked_bps < 0.35 * self.sent_bps));
        let mut bps = 0.80 * ref_bps;
        if !path.rate_mismatch && (is_doubtful || self.target_bps < self.delay_target_bps) {
            bps = bps.max(0.75 * delay_target);
        }
        bps.min(0.80 * delay_target)
    }

    fn on_normal_use(&mut self, now_us: i64, dt_sec: f64) {
        let is_clear = self.qdelay_ms < 25.0 && self.last_loss_rate < 0.05;
        let hold_us = if is_clear { 250_000 } else { 400_000 };
        if self.rate_state == RateState::Decrease
            && self.last_decrease_us > 0
            && now_us - self.last_decrease_us < hold_us
        {
            self.last_rate_update_us = now_us;
            return;
        }
        self.rate_state = RateState::Increase;

        let reset_us = if self.qdelay_ms < 15.0 && self.last_loss_rate < 0.02 {
            1_500_000
        } else {
            4_000_000
        };
        if self.had_overuse
            && self.last_decrease_us > 0
            && now_us > self.last_decrease_us + reset_us
            && self.last_loss_rate < 0.05
        {
            self.had_overuse = false;
        }
        if dt_sec >= 0.02 {
            self.delay_target_bps = self.clamp_bps(self.increased_rate(now_us, dt_sec));
            self.last_rate_update_us = now_us;
        }
    }

    fn increased_rate(&self, now_us: i64, dt_sec: f64) -> f64 {
        let delay_target = f64::from(self.delay_target_bps);
        let is_clear = self.qdelay_ms < 25.0 && self.last_loss_rate < 0.05;
        let near_max_us = if is_clear { 350_000 } else { 750_000 };
        let near_max = self.had_overuse
            && self.last_decrease_us > 0
            && now_us - self.last_decrease_us < near_max_us;
        let next_bps = if near_max {
            delay_target + 60_000.0 * dt_sec
        } else {
            let mult = self.growth_per_sec(now_us).powf(dt_sec);
            delay_target * mult + 120_000.0 * dt_sec
        };
        if self.acked_bps > 0.0 {
            let cap_bps = self.acked_cap();
            if next_bps > cap_bps {
                return cap_bps.max(delay_target);
            }
        }
        next_bps
    }

    fn growth_per_sec(&self, now_us: i64) -> f64 {
        if !self.had_overuse {
            let is_ramping = self.burst_ramp_until_us > now_us
                && self.last_loss_rate == 0.0
                && self.qdelay_ms < 20.0
                && self.delay_target_bps < 16_000_000;
            if is_ramping {
                2.0
            } else if self.delay_target_bps >= 10_000_000 {
                1.50 - 0.15 * self.wan_factor()
            } else {
                1.50
            }
        } else if self.last_loss_rate >= 0.05 {
            1.45
        } else if self.qdelay_ms < 15.0 && self.delay_target_bps < 3_000_000 {
            2.0
        } else if self.qdelay_ms < 20.0 {
            1.65
        } else {
            1.45
        }
    }

    /// How far the target may run ahead of what is acknowledged.
    fn acked_cap(&self) -> f64 {
        let wan = self.wan_factor();
        let clean_cap = (4.0 - 2.25 * wan) * self.acked_bps + (2_000_000.0 - 1_000_000.0 * wan);
        let low_rate_cap = (4.0 * self.acked_bps + 2_000_000.0).min(12_000_000.0);
        let clean_cap = clean_cap.max(low_rate_cap);
        if !self.had_overuse && self.last_loss_rate < 0.05 {
            clean_cap
        } else if self.last_loss_rate < 0.06 {
            (2.25 * self.acked_bps + 1_000_000.0).min(clean_cap)
        } else {
            1.50 * self.acked_bps + 500_000.0
        }
    }

    fn update_loss_target(&mut self, now_us: i64, received: u32, lost: u32) {
        if self.loss_win_start_us == 0 {
            self.loss_win_start_us = now_us;
        }
        self.loss_win_recv += received;
        self.loss_win_lost += lost;

        let total = self.loss_win_recv + self.loss_win_lost;
        let elapsed_us = now_us - self.loss_win_start_us;
        let is_ready = total >= 100
            || (total >= 20 && (elapsed_us >= 250_000 || self.loss_win_lost >= 10))
            || elapsed_us >= 500_000;
        if !is_ready {
            return;
        }
        if total > 0 {
            self.apply_loss_rate(now_us, total);
        }
        self.loss_win_recv = 0;
        self.loss_win_lost = 0;
        self.loss_win_start_us = now_us;
    }

    fn apply_loss_rate(&mut self, now_us: i64, total: u32) {
        let loss_rate = f64::from(self.loss_win_lost) / f64::from(total);
        let is_sparse = total < 15 || self.loss_win_lost < 3;
        if !is_sparse || loss_rate < 0.02 {
            self.last_loss_rate = loss_rate;
        }
        if loss_rate > 0.10 && !is_sparse && !self.is_idle() {
            let is_due =
                self.last_loss_decrease_us == 0 || now_us - self.last_loss_decrease_us >= 350_000;
            if is_due && self.since_decrease_us(now_us) >= 250_000 {
                self.decrease_for_loss(now_us, loss_rate);
            }
        } else if loss_rate < 0.02 {
            self.loss_target_bps = self.max_bps;
        } else if loss_rate <= 0.08 && self.loss_target_bps < self.max_bps && self.qdelay_ms < 85.0
        {
            self.loss_target_bps =
                self.clamp_bps(f64::from(self.loss_target_bps) * 1.35 + 500_000.0);
        }
    }

    fn decrease_for_loss(&mut self, now_us: i64, loss_rate: f64) {
        let factor = (1.0 - 0.5 * loss_rate).max(0.72);
        let mut base_bps = f64::from(self.target_bps);
        if self.qdelay_ms > 100.0 && self.acked_bps > 0.0 {
            base_bps = base_bps.min(self.acked_bps);
        }
        self.loss_target_bps = self.clamp_bps(base_bps * factor);
        self.delay_target_bps = self.combined_target();
        self.had_overuse = true;
        self.rate_state = RateState::Decrease;
        self.last_decrease_us = now_us;
        self.last_loss_decrease_us = now_us;
    }

    /// The combined target, or less while a long queue has to drain.
    fn drained_target(&self, now_us: i64) -> u32 {
        let combined = self.combined_target();
        let is_quiet =
            self.is_idle() || (self.is_semi_idle_healthy() && !self.is_qdelay_sustained(now_us));
        if is_quiet
            || !self.had_overuse
            || now_us - self.last_owd_change_us >= 500_000
            || (self.qdelay_ms <= 130.0 && !self.is_severe_mismatch())
        {
            return combined;
        }
        let factor = if self.qdelay_ms > 150.0 { 0.35 } else { 0.55 };
        let mut ref_bps = if self.acked_bps > 0.0 {
            self.acked_bps
        } else {
            f64::from(combined)
        };
        if self.fast_acked_bps > 0.0
            && self.fast_acked_bps < ref_bps
            && self.sent_bps >= 2_500_000.0
            && self.fast_acked_bps < 0.38 * self.sent_bps
        {
            ref_bps = self.fast_acked_bps;
        }
        let floor = self.clamp_bps(0.55 * f64::from(self.delay_target_bps));
        self.clamp_bps(ref_bps * factor).max(floor).min(combined)
    }

    /// The target, if it moved by 5 % or if a smaller change is 200 ms old.
    fn notify(&mut self, now_us: i64) -> Option<u32> {
        let prev = self.last_notified_bps;
        let diff = self.target_bps.abs_diff(prev);
        let is_significant = diff.wrapping_mul(20) >= prev;
        let is_periodic =
            diff != 0 && (self.last_notify_us == 0 || now_us - self.last_notify_us >= 200_000);
        if !is_significant && !is_periodic {
            return None;
        }
        self.last_notified_bps = self.target_bps;
        self.last_notify_us = now_us;
        Some(self.target_bps)
    }
}

struct PathState {
    is_idle: bool,
    recent_idle: bool,
    owd_active: bool,
    semi_idle: bool,
    rate_mismatch: bool,
}

#[derive(Default)]
struct Tally {
    received: u32,
    lost: u32,
    acked_bytes: u32,
    last_owd_us: Option<i64>,
    max_send_us: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Report {
    Lost,
    /// Received, without a time.
    Received,
    /// Microseconds after the reference time.
    ReceivedAt(i64),
}

struct Feedback {
    base_seq: u16,
    ref_time: u32,
    reports: Vec<Report>,
}

impl Feedback {
    /// `None` unless every status chunk and receive delta is there.
    fn parse(packet: &[u8]) -> Option<Self> {
        const PADDING: u8 = 0x20;
        let (header, mut data) = packet.split_first_chunk::<20>()?;
        if header[0] & !PADDING != 0x8F || header[1] != 205 {
            return None;
        }
        if header[0] & PADDING != 0 {
            let padding = usize::from(*packet.last()?);
            let end = data.len().checked_sub(padding).filter(|_| padding > 0)?;
            data = &data[..end];
        }
        let count = usize::from(u16::from_be_bytes([header[14], header[15]]));
        if count == 0 || count > PACKET_RING {
            return None;
        }

        let (statuses, mut data) = parse_statuses(count, data)?;
        let mut offset_us = 0;
        let reports = statuses.into_iter().map(|status| {
            let delta = match status {
                0 => return Some(Report::Lost),
                1 => {
                    let (delta, rest) = data.split_first()?;
                    data = rest;
                    i64::from(*delta)
                }
                2 => {
                    let (delta, rest) = data.split_first_chunk()?;
                    data = rest;
                    i64::from(i16::from_be_bytes(*delta))
                }
                _ => return Some(Report::Received),
            };
            offset_us += delta * 250;
            Some(Report::ReceivedAt(offset_us))
        });
        Some(Self {
            base_seq: u16::from_be_bytes([header[12], header[13]]),
            ref_time: u32::from_be_bytes([0, header[16], header[17], header[18]]),
            reports: reports.collect::<Option<_>>()?,
        })
    }
}

/// Unpacks `count` two-bit status symbols. Returns them and the data after the chunks.
fn parse_statuses(count: usize, mut data: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut statuses = Vec::with_capacity(count);
    while statuses.len() < count {
        let (chunk, rest) = data.split_first_chunk()?;
        data = rest;
        let chunk = u16::from_be_bytes(*chunk);
        let room = count - statuses.len();
        match chunk >> 14 {
            0b10 => {
                let bits = (0..14).rev().map(|shift| (chunk >> shift & 1) as u8);
                statuses.extend(bits.take(room));
            }
            0b11 => {
                let pairs = (0..7).rev().map(|i| (chunk >> (2 * i) & 3) as u8);
                statuses.extend(pairs.take(room));
            }
            _ => {
                let run = usize::from(chunk & 0x1FFF);
                if run == 0 {
                    return None;
                }
                statuses.extend(repeat_n((chunk >> 13) as u8, run.min(room)));
            }
        }
    }
    Some((statuses, data))
}

fn reported_bit(seq: u16) -> (usize, u64) {
    let idx = seq % REPORTED_WINDOW;
    (usize::from(idx / 64), 1 << (idx % 64))
}

/// The least-squares slope, or 0 if all points arrived together.
fn slope(points: &[TrendPoint]) -> f64 {
    let count = points.len() as f64;
    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    for point in points {
        sum_x += point.arrival_ms;
        sum_y += point.smoothed_delay_ms;
    }
    let (x_avg, y_avg) = (sum_x / count, sum_y / count);
    let mut num = 0.0;
    let mut den = 0.0;
    for point in points {
        let dx = point.arrival_ms - x_avg;
        let dy = point.smoothed_delay_ms - y_avg;
        num += dx * dy;
        den += dx * dx;
    }
    if den <= 1e-9 { 0.0 } else { num / den }
}

/// The last [`RATE_SAMPLES`] byte counts, in no particular order.
#[derive(Debug, Clone, PartialEq)]
struct RateWindow {
    samples: [RateSample; RATE_SAMPLES],
    head: usize,
    count: usize,
}

impl Default for RateWindow {
    fn default() -> Self {
        Self {
            samples: [RateSample::default(); RATE_SAMPLES],
            head: 0,
            count: 0,
        }
    }
}

impl RateWindow {
    fn push(&mut self, time_us: i64, bytes: u32) {
        self.samples[self.head] = RateSample { time_us, bytes };
        self.head = (self.head + 1) % RATE_SAMPLES;
        self.count = (self.count + 1).min(RATE_SAMPLES);
    }

    fn last_mut(&mut self) -> Option<&mut RateSample> {
        let last = (self.head + RATE_SAMPLES - 1) % RATE_SAMPLES;
        self.samples[..self.count].get_mut(last)
    }

    /// The rate since the oldest sample in the window, or since the newest one of the last second
    /// if the window is empty. `None` below 40 ms.
    fn rate_bps(&self, now_us: i64, window_us: i64) -> Option<f64> {
        let samples = &self.samples[..self.count];
        let times = || {
            samples
                .iter()
                .map(|sample| sample.time_us)
                .filter(|time_us| *time_us < now_us)
        };
        let start_us = times()
            .filter(|time_us| now_us - time_us <= window_us)
            .min()
            .or_else(|| {
                times()
                    .filter(|time_us| now_us - time_us <= 1_000_000)
                    .max()
            })?;
        let span_us = now_us - start_us;
        if span_us < 40_000 {
            return None;
        }
        let bytes: u64 = samples
            .iter()
            .filter(|sample| sample.time_us > start_us && sample.time_us <= now_us)
            .map(|sample| u64::from(sample.bytes))
            .sum();
        (bytes > 0).then_some(bytes as f64 * 8.0 * 1e6 / span_us as f64)
    }
}

/// Moves faster down than up.
fn smooth_rate(prev_bps: f64, bps: f64) -> f64 {
    if prev_bps <= 0.0 {
        return bps;
    }
    let alpha = if bps < prev_bps { 0.55 } else { 0.35 };
    (1.0 - alpha) * prev_bps + alpha * bps
}
