//! Port of `test_bwe_chaos.c`: random networks and encoders in a closed loop, with invariants on
//! every frame.

use std::collections::VecDeque;

use super::golden::digest_words;
use super::tests::arrivals_feedback;
use super::*;

const SEEDS: usize = 200;
const SECONDS: f64 = 45.0;
const FEEDBACK_INTERVAL_US: i64 = 50_000;
const MAX_PACKET: u32 = 1200;
const RING: usize = 4096;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        if x == 0 {
            x = 0x9e37_79b9_7f4a_7c15;
        }
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(2_685_821_657_736_338_717)
    }

    fn uniform(&mut self) -> f64 {
        (self.next() >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    }

    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.uniform()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum NetRegime {
    Clean,
    WifiJitter,
    WifiBurstJitter,
    NarrowBottleneck,
    BufferbloatLoss,
    TunnelBlackout,
    HighRttMildLoss,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SourceRegime {
    DeepIdle,
    SemiIdle4k,
    Active4k,
}

#[derive(Debug)]
struct Net {
    regime: NetRegime,
    source: SourceRegime,
    capacity_bps: f64,
    one_way_ms: f64,
    queue_max_ms: f64,
    loss_rate: f64,
    blackout: bool,
    jitter_period_ms: f64,
    jitter_stall_ms: f64,
    demand_bps: f64,
    vbr_fill: f64,
}

impl Net {
    /// Returns how many seconds it lasts.
    fn pick_regime(&mut self, rng: &mut Rng) -> f64 {
        use NetRegime::*;
        const ALL: [NetRegime; 7] = [
            Clean,
            WifiJitter,
            WifiBurstJitter,
            NarrowBottleneck,
            BufferbloatLoss,
            TunnelBlackout,
            HighRttMildLoss,
        ];
        let u = rng.uniform();
        let was_bad = matches!(
            self.regime,
            TunnelBlackout | BufferbloatLoss | NarrowBottleneck
        );
        self.regime = match u {
            _ if was_bad && u < 0.55 => Clean,
            _ if was_bad => ALL[(rng.next() % 7) as usize],
            ..0.28 => Clean,
            ..0.44 => WifiJitter,
            ..0.54 => WifiBurstJitter,
            ..0.70 => NarrowBottleneck,
            ..0.82 => BufferbloatLoss,
            ..0.91 => TunnelBlackout,
            _ => HighRttMildLoss,
        };
        self.blackout = self.regime == TunnelBlackout;
        self.loss_rate = 0.0;
        self.jitter_period_ms = 0.0;
        self.jitter_stall_ms = 0.0;
        self.queue_max_ms = 1500.0;
        match self.regime {
            Clean => {
                self.capacity_bps = rng.range(15e6, 25e6);
                self.one_way_ms = rng.range(5.0, 40.0);
                rng.range(8.0, 14.0)
            }
            WifiJitter => {
                self.capacity_bps = rng.range(18e6, 25e6);
                self.one_way_ms = rng.range(8.0, 30.0);
                self.jitter_period_ms = rng.range(1800.0, 2800.0);
                self.jitter_stall_ms = rng.range(60.0, 120.0);
                rng.range(8.0, 14.0)
            }
            WifiBurstJitter => {
                self.capacity_bps = rng.range(18e6, 25e6);
                self.one_way_ms = rng.range(8.0, 25.0);
                self.jitter_period_ms = rng.range(550.0, 850.0);
                self.jitter_stall_ms = rng.range(70.0, 120.0);
                rng.range(6.0, 12.0)
            }
            NarrowBottleneck => {
                self.capacity_bps = rng.range(0.8e6, 2.2e6);
                self.one_way_ms = rng.range(10.0, 50.0);
                self.queue_max_ms = 2500.0;
                rng.range(8.0, 14.0)
            }
            BufferbloatLoss => {
                self.capacity_bps = rng.range(8e6, 20e6);
                self.one_way_ms = rng.range(15.0, 50.0);
                self.loss_rate = rng.range(0.16, 0.28);
                rng.range(5.0, 8.0)
            }
            TunnelBlackout => {
                self.capacity_bps = 20e6;
                self.one_way_ms = 20.0;
                rng.range(1.5, 3.5)
            }
            HighRttMildLoss => {
                self.capacity_bps = rng.range(15e6, 25e6);
                self.one_way_ms = rng.range(65.0, 100.0);
                self.loss_rate = rng.range(0.005, 0.015);
                rng.range(8.0, 14.0)
            }
        }
    }

    /// Returns how many seconds it lasts.
    fn pick_source(&mut self, rng: &mut Rng) -> f64 {
        self.vbr_fill = 0.75;
        match rng.uniform() {
            ..0.22 => {
                self.source = SourceRegime::DeepIdle;
                self.demand_bps = rng.range(120e3, 350e3);
                rng.range(6.0, 12.0)
            }
            ..0.48 => {
                self.source = SourceRegime::SemiIdle4k;
                self.demand_bps = rng.range(1.2e6, 2.45e6);
                rng.range(6.0, 12.0)
            }
            _ => {
                self.source = SourceRegime::Active4k;
                self.demand_bps = rng.range(14e6, 22e6);
                self.vbr_fill = rng.range(0.45, 0.80);
                rng.range(8.0, 14.0)
            }
        }
    }
}

#[derive(Debug)]
struct Sample {
    target_bps: u32,
    sent_bps: f64,
    queue_ms: f64,
}

/// Wi-Fi stalls that build up over 180 ms and drain in 60 ms.
#[derive(Default)]
struct Jitter {
    next_us: i64,
    start_us: i64,
    peak_ms: f64,
}

impl Jitter {
    const RAMP_US: i64 = 180_000;
    const DRAIN_US: i64 = 60_000;

    fn delay_ms(&mut self, rng: &mut Rng, net: &Net, now_us: i64) -> f64 {
        if net.jitter_period_ms <= 0.0 || net.jitter_stall_ms <= 0.0 {
            self.next_us = 0;
            return 0.0;
        }
        let period_us = |rng: &mut Rng| {
            let scale = 0.7 + 0.6 * rng.uniform();
            (net.jitter_period_ms * 1000.0 * scale) as i64
        };
        if self.next_us == 0 {
            self.next_us = now_us + period_us(rng);
        }
        if now_us >= self.next_us {
            self.start_us = now_us;
            self.peak_ms = net.jitter_stall_ms * (0.85 + 0.30 * rng.uniform());
            let min_us = Self::RAMP_US + Self::DRAIN_US + 100_000;
            self.next_us = now_us + period_us(rng).max(min_us);
        }
        let since_us = now_us - self.start_us;
        if self.start_us <= 0 || since_us < 0 {
            0.0
        } else if since_us < Self::RAMP_US {
            self.peak_ms * (since_us as f64 / Self::RAMP_US as f64)
        } else if since_us < Self::RAMP_US + Self::DRAIN_US {
            let draining_us = since_us - Self::RAMP_US;
            self.peak_ms * (1.0 - draining_us as f64 / Self::DRAIN_US as f64)
        } else {
            0.0
        }
    }
}

struct Simulation {
    rng: Rng,
    bwe: Bwe,
    frame_us: i64,
    now_us: i64,
    next_seq: u16,
    credit: f64,
    queue_drain_us: i64,
    jitter: Jitter,
    in_flight: VecDeque<(u16, i64)>,
    arrivals: Vec<Option<(u16, i64)>>,
    highest_seq: Option<u16>,
    next_feedback_seq: u16,
    last_feedback_us: i64,
    feedback: VecDeque<(i64, Vec<u8>)>,
}

impl Simulation {
    fn new(seed: u64, fps: i64) -> Self {
        let now_us = 1_000_000;
        Self {
            rng: Rng(seed),
            bwe: Bwe::new(300_000, 25_000_000),
            frame_us: 1_000_000 / fps,
            now_us,
            next_seq: 0,
            credit: 0.0,
            queue_drain_us: now_us,
            jitter: Jitter::default(),
            in_flight: VecDeque::new(),
            arrivals: vec![None; RING],
            highest_seq: None,
            next_feedback_seq: 0,
            last_feedback_us: now_us,
            feedback: VecDeque::new(),
        }
    }

    fn step(&mut self, net: &Net) -> Sample {
        self.now_us += self.frame_us;
        let now_us = self.now_us;
        while let Some((at_us, packet)) = self.feedback.pop_front_if(|(at_us, _)| *at_us <= now_us)
        {
            assert!(self.bwe.on_twcc_feedback(&packet, at_us).is_ok());
        }
        self.send_frame(net);
        let queue_ms = (self.queue_drain_us - now_us).max(0) as f64 / 1000.0;
        self.receive();
        self.report(net);
        if !net.blackout {
            self.bwe
                .on_rtt(2.0 * net.one_way_ms + queue_ms, self.now_us);
        }
        Sample {
            target_bps: self.bwe.target_bps,
            sent_bps: self.bwe.sent_bps,
            queue_ms,
        }
    }

    fn send_frame(&mut self, net: &Net) {
        let encoder_bps = 0.80 * f64::from(self.bwe.target_bps) * net.vbr_fill;
        let mut send_bps = net.demand_bps.min(encoder_bps);
        if send_bps < 50_000.0 {
            send_bps = net.demand_bps.min(50_000.0);
        }
        self.credit += send_bps * (self.frame_us as f64 / 1e6) / 8.0;
        let mut frame_bytes = self.credit as u32;
        if frame_bytes < 200 {
            return;
        }
        self.credit -= f64::from(frame_bytes);

        let count = i64::from(frame_bytes.div_ceil(MAX_PACKET));
        let pace_us = self.frame_us.min(4000);
        for i in 0..count {
            let size = frame_bytes.min(MAX_PACKET);
            frame_bytes -= size;
            self.send_packet(net, self.now_us + i * pace_us / count, size);
        }
    }

    fn send_packet(&mut self, net: &Net, send_us: i64, size: u32) {
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        self.bwe.on_packet_sent(seq, send_us, size as u16);

        self.queue_drain_us = self.queue_drain_us.max(send_us);
        let wait_us = self.queue_drain_us - send_us;
        let serialize_us = ((f64::from(size) * 8.0 * 1e6 / net.capacity_bps) as i64).max(1);
        self.arrivals[usize::from(seq) % RING] = None;
        if net.blackout || (wait_us + serialize_us) as f64 > net.queue_max_ms * 1000.0 {
            return;
        }
        self.queue_drain_us += serialize_us;
        if net.loss_rate > 0.0 && self.rng.uniform() < net.loss_rate {
            return;
        }
        let jitter_ms = self
            .jitter
            .delay_ms(&mut self.rng, net, self.queue_drain_us);
        let delay_us = ((net.one_way_ms + jitter_ms) * 1000.0) as i64;
        if self.in_flight.len() < 8191 {
            self.in_flight
                .push_back((seq, self.queue_drain_us + delay_us));
        }
    }

    fn receive(&mut self) {
        let now_us = self.now_us;
        while let Some((seq, recv_us)) = self.in_flight.pop_front_if(|(_, at_us)| *at_us <= now_us)
        {
            self.arrivals[usize::from(seq) % RING] = Some((seq, recv_us));
            match self.highest_seq {
                Some(highest) if seq.wrapping_sub(highest) as i16 <= 0 => {}
                Some(_) => self.highest_seq = Some(seq),
                None => {
                    self.highest_seq = Some(seq);
                    self.next_feedback_seq = seq;
                }
            }
        }
    }

    fn report(&mut self, net: &Net) {
        let Some(highest) = self.highest_seq else {
            return;
        };
        if self.now_us - self.last_feedback_us < FEEDBACK_INTERVAL_US
            || (highest.wrapping_sub(self.next_feedback_seq) as i16) < 0
        {
            return;
        }
        let span = highest.wrapping_sub(self.next_feedback_seq).wrapping_add(1);
        if span > 400 {
            self.next_feedback_seq = highest.wrapping_sub(399);
        }
        let reports: Vec<_> = (0..span.min(400))
            .map(|i| {
                let seq = self.next_feedback_seq.wrapping_add(i);
                let arrival = self.arrivals[usize::from(seq) % RING]?;
                (arrival.0 == seq).then_some(arrival.1)
            })
            .collect();
        if self.feedback.len() < 63
            && let Some(packet) = arrivals_feedback(self.next_feedback_seq, &reports)
        {
            let at_us = self.now_us + (net.one_way_ms * 1000.0) as i64;
            self.feedback.push_back((at_us, packet));
        }
        self.next_feedback_seq = highest.wrapping_add(1);
        self.last_feedback_us = self.now_us;
    }
}

/// How long each condition has held, in seconds.
#[derive(Default)]
struct Invariants {
    clean_active_s: f64,
    queue_high_s: f64,
    heavy_loss_s: f64,
    heavy_loss_start_bps: u32,
    needs_recovery: bool,
    recovery_s: f64,
    uncongested_s: f64,
    uncongested_start_bps: u32,
}

impl Invariants {
    fn check(&mut self, net: &Net, sample: &Sample, dt: f64) -> Result<(), &'static str> {
        let target_bps = f64::from(sample.target_bps);
        let goal_bps = 0.50 * net.capacity_bps.min(net.demand_bps);
        let is_clean_active = !net.blackout
            && net.loss_rate < 0.02
            && net.jitter_period_ms == 0.0
            && net.capacity_bps >= 12e6
            && net.demand_bps >= 10e6;
        if is_clean_active {
            self.clean_active_s += dt;
            if self.clean_active_s >= 9.0 && target_bps < goal_bps {
                return Err("starved on a clean link");
            }
        } else {
            self.clean_active_s = 0.0;
        }

        let is_uncongested = !net.blackout
            && net.loss_rate < 0.02
            && sample.queue_ms < 25.0
            && net.capacity_bps >= 15e6
            && (net.source == SourceRegime::DeepIdle
                || (net.source == SourceRegime::SemiIdle4k && net.regime == NetRegime::WifiJitter));
        if is_uncongested {
            let before_s = self.uncongested_s;
            self.uncongested_s += dt;
            // The first second flushes feedback from the regime before.
            if before_s < 1.0 && self.uncongested_s >= 1.0 {
                self.uncongested_start_bps = sample.target_bps;
            }
            if self.uncongested_s >= 1.0
                && self.uncongested_start_bps >= 10_000_000
                && sample.target_bps < 3_500_000
            {
                return Err("collapsed while idle");
            }
        } else {
            self.uncongested_s = 0.0;
        }

        if !net.blackout && sample.queue_ms > 700.0 && sample.target_bps > 350_000 {
            self.queue_high_s += dt;
            if self.queue_high_s >= 4.0 {
                return Err("queue ran away");
            }
        } else {
            self.queue_high_s = 0.0;
        }

        if !net.blackout && net.loss_rate >= 0.15 && sample.sent_bps >= 1.5e6 {
            if self.heavy_loss_s == 0.0 {
                self.heavy_loss_start_bps = sample.target_bps;
            }
            self.heavy_loss_s += dt;
            if self.heavy_loss_s >= 3.5
                && self.heavy_loss_start_bps >= 6_000_000
                && sample.target_bps > (0.85 * f64::from(self.heavy_loss_start_bps)) as u32
            {
                return Err("did not back off under loss");
            }
        } else {
            self.heavy_loss_s = 0.0;
        }

        if net.blackout || net.loss_rate >= 0.15 || sample.target_bps < 2_000_000 {
            self.needs_recovery = true;
            self.recovery_s = 0.0;
        } else if self.needs_recovery && is_clean_active {
            self.recovery_s += dt;
            if target_bps >= goal_bps {
                self.needs_recovery = false;
                self.recovery_s = 0.0;
            } else if self.recovery_s >= 10.0 {
                return Err("did not recover");
            }
        } else {
            self.recovery_s = 0.0;
        }
        Ok(())
    }
}

/// Returns the last target and a digest of every frame, as the C test was made to print them.
fn run_trajectory(seed: u64) -> String {
    let fps = [30, 60, 120][(seed % 3) as usize];
    let mut rng = Rng(seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407));
    let mut simulation = Simulation::new(seed ^ 0xA5A5_A5A5, fps);
    let mut net = Net {
        regime: NetRegime::Clean,
        source: SourceRegime::Active4k,
        capacity_bps: 22e6,
        one_way_ms: 15.0,
        queue_max_ms: 1500.0,
        loss_rate: 0.0,
        blackout: false,
        jitter_period_ms: 0.0,
        jitter_stall_ms: 0.0,
        demand_bps: 18e6,
        vbr_fill: 0.75,
    };
    let mut net_left_s = 5.0;
    let mut source_left_s = 5.0;
    let mut invariants = Invariants::default();
    let mut words = Vec::new();
    let mut target_bps = 0;
    let dt = simulation.frame_us as f64 / 1e6;
    for frame in 0..(SECONDS / dt) as u32 {
        net_left_s -= dt;
        if net_left_s <= 0.0 {
            net_left_s = net.pick_regime(&mut rng);
            invariants.clean_active_s = 0.0;
            invariants.heavy_loss_s = 0.0;
            invariants.uncongested_s = 0.0;
        }
        source_left_s -= dt;
        if source_left_s <= 0.0 {
            source_left_s = net.pick_source(&mut rng);
            invariants.uncongested_s = 0.0;
        }
        let sample = simulation.step(&net);
        if let Err(message) = invariants.check(&net, &sample, dt) {
            let at_s = f64::from(frame) * dt;
            panic!("seed {seed}, {fps} fps, {at_s:.2} s: {message}: {sample:?} {net:?}");
        }
        target_bps = sample.target_bps;
        words.extend([
            sample.target_bps.into(),
            sample.sent_bps.to_bits(),
            sample.queue_ms.to_bits(),
        ]);
    }
    format!("{seed} {target_bps} {:016x}", digest_words(&words))
}

#[test]
fn invariants_hold_and_match_the_recorded_original() {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let per_thread = SEEDS.div_ceil(threads);
    let mut runs = vec![String::new(); SEEDS];
    std::thread::scope(|scope| {
        for (first_seed, runs) in (1..).step_by(per_thread).zip(runs.chunks_mut(per_thread)) {
            scope.spawn(move || {
                for (seed, run) in (first_seed..).zip(runs) {
                    *run = run_trajectory(seed);
                }
            });
        }
    });
    // See `golden.rs` about other systems.
    if cfg!(target_vendor = "apple") {
        let expected = include_str!("../../tests/golden/rtp-bwe/chaos.out");
        crate::rtp::golden::assert_same_lines(&runs.join("\n"), expected);
    }
}
