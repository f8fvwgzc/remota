//! Port of `test_bwe.c`.

use std::collections::VecDeque;

use super::*;

/// A feedback packet with one run-length chunk of small deltas, in units of 250 us.
fn small_deltas_feedback(base_seq: u16, ref_time: u32, deltas: &[u8]) -> Vec<u8> {
    let count = deltas.len() as u16;
    let mut packet = feedback_header(base_seq, count, ref_time);
    packet.extend((1 << 13 | count).to_be_bytes());
    packet.extend(deltas);
    packet
}

fn feedback_header(base_seq: u16, count: u16, ref_time: u32) -> Vec<u8> {
    let mut packet = vec![0x8F, 205, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2];
    packet.extend(base_seq.to_be_bytes());
    packet.extend(count.to_be_bytes());
    packet.extend(&ref_time.to_be_bytes()[1..]);
    packet.push(0);
    packet
}

/// A feedback packet of two-bit status vectors for consecutive packets and when they arrived.
/// `None` if nothing arrived.
pub(super) fn arrivals_feedback(base_seq: u16, arrivals: &[Option<i64>]) -> Option<Vec<u8>> {
    let ref_time = arrivals.iter().flatten().next()? / 64_000;
    let mut packet = feedback_header(base_seq, arrivals.len() as u16, ref_time as u32);
    let mut prev_us = ref_time * 64_000;
    let mut statuses = Vec::new();
    let mut deltas = Vec::new();
    for arrival in arrivals {
        let Some(recv_us) = arrival else {
            statuses.push(0);
            continue;
        };
        let delta = (recv_us - prev_us) / 250;
        if let Ok(delta) = u8::try_from(delta) {
            statuses.push(1);
            deltas.push(delta);
            prev_us += i64::from(delta) * 250;
        } else {
            let delta = delta.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
            statuses.push(2);
            deltas.extend(delta.to_be_bytes());
            prev_us += i64::from(delta) * 250;
        }
    }
    for statuses in statuses.chunks(7) {
        let chunk = (0..).zip(statuses).fold(0xC000u16, |chunk, (i, status)| {
            chunk | status << (12 - 2 * i)
        });
        packet.extend(chunk.to_be_bytes());
    }
    packet.extend(deltas);
    Some(packet)
}

/// A sender and a receiver, with a clock for when the next packet leaves and when it arrives.
struct Link {
    bwe: Bwe,
    seq: u16,
    send_us: i64,
    recv_us: i64,
}

impl Link {
    fn new(max_bps: u32) -> Self {
        Self {
            bwe: Bwe::new(300_000, max_bps),
            seq: 1,
            send_us: 1_000_000,
            recv_us: 1_020_000,
        }
    }

    /// Sends evenly spaced packets. Returns the first sequence number and the arrival times.
    fn send(&mut self, count: u16, size: u16, send_step: i64, recv_step: i64) -> (u16, Vec<i64>) {
        let base_seq = self.seq;
        let arrivals = (0..count).map(|_| {
            let recv_us = self.recv_us;
            self.bwe.on_packet_sent(self.seq, self.send_us, size);
            self.seq = self.seq.wrapping_add(1);
            self.wait(send_step, recv_step);
            recv_us
        });
        let arrivals = arrivals.collect();
        (base_seq, arrivals)
    }

    fn wait(&mut self, send_us: i64, recv_us: i64) {
        self.send_us += send_us;
        self.recv_us += recv_us;
    }

    fn feedback(&mut self, sent: &(u16, Vec<i64>)) {
        self.feedback_at(sent, self.send_us);
    }

    fn feedback_at(&mut self, (base_seq, arrivals): &(u16, Vec<i64>), now_us: i64) {
        let ref_time = arrivals[0] / 64_000;
        let mut prev_us = ref_time * 64_000;
        let deltas = arrivals.iter().map(|recv_us| {
            let delta = ((recv_us - prev_us) / 250).clamp(0, 255);
            prev_us += delta * 250;
            delta as u8
        });
        let deltas: Vec<_> = deltas.collect();
        let packet = small_deltas_feedback(*base_seq, ref_time as u32, &deltas);
        self.bwe
            .on_twcc_feedback(&packet, now_us)
            .expect("well-formed");
    }

    /// 20 Mbit/s on a clean link, up to the limit.
    fn ramp_to_25_mbps(&mut self) {
        for _ in 0..260 {
            let sent = self.send(40, 1250, 500, 500);
            self.feedback(&sent);
        }
        assert_eq!(self.bwe.target_bps, 25_000_000);
    }
}

#[test]
fn malformed_and_truncated_feedback() {
    let mut bwe = Bwe::new(300_000, 25_000_000);
    let packet = |bytes: &[(usize, u8)]| {
        let mut packet = [0; 24];
        packet[1] = 205;
        for (at, byte) in bytes {
            packet[*at] = *byte;
        }
        packet
    };
    let mut rejects = |packet: &[u8]| {
        assert_eq!(
            bwe.on_twcc_feedback(packet, 1000),
            Err(MalformedFeedback),
            "{packet:?}"
        );
    };
    rejects(&[]);
    rejects(&[0x8F, 205, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    // Wrong format.
    rejects(&packet(&[(0, 0x81)]));
    // No packets reported.
    rejects(&packet(&[(0, 0x8F)]));
    // Ten small deltas announced, two there.
    rejects(&packet(&[(0, 0x8F), (15, 10), (20, 0x20), (21, 10)]));
    // More padding than payload.
    rejects(&packet(&[(0, 0xAF), (15, 1), (23, 200)]));
}

#[test]
fn trendline_overuse_and_recovery() {
    let mut link = Link::new(20_000_000);
    let start_bps = link.bwe.target_bps;
    assert!(start_bps >= 3_000_000);

    for _ in 0..20 {
        let sent = link.send(10, 1200, 1000, 1000);
        link.wait(20_000, 20_000);
        link.feedback(&sent);
    }
    let clean_bps = link.bwe.target_bps;
    assert!(clean_bps > start_bps);

    // The queue grows by 3 ms per packet.
    for _ in 0..35 {
        let sent = link.send(4, 1200, 1000, 4000);
        link.wait(25_000, 25_000);
        link.feedback(&sent);
    }
    let congested_bps = link.bwe.target_bps;
    assert!(f64::from(congested_bps) < f64::from(clean_bps) * 0.7);
    assert!(congested_bps < 2_200_000);

    for _ in 0..60 {
        let sent = link.send(6, 1200, 1000, 1000);
        link.wait(30_000, 30_000);
        link.feedback(&sent);
    }
    assert!(f64::from(link.bwe.target_bps) > f64::from(congested_bps) * 1.4);
}

#[test]
fn status_vector_with_half_lost() {
    let mut bwe = Bwe::new(300_000, 10_000_000);
    let start_bps = bwe.target_bps;
    let start_us = 5_000_000;
    for i in 0..28 {
        bwe.on_packet_sent(100 + i, start_us + i64::from(i) * 2000, 1200);
    }
    let mut packet = feedback_header(100, 28, 100);
    packet.extend([0xAA; 4]);
    packet.extend([8; 14]);
    assert!(bwe.on_twcc_feedback(&packet, start_us + 100_000).is_ok());
    assert!(bwe.target_bps < start_bps);
}

fn reported(bwe: &Bwe, seq: u16) -> Option<Reported> {
    bwe.sent_packets[usize::from(seq) % PACKET_RING].map(|sent| sent.reported)
}

#[test]
fn signed_deltas_missing_deltas_and_late_arrival() {
    let mut bwe = Bwe::new(300_000, 25_000_000);
    let start_us = 2_000_000;
    for i in 0..7 {
        bwe.on_packet_sent(50 + i, start_us + i64::from(i) * 6000, 1200);
    }
    let mut packet = feedback_header(50, 7, 100);
    let chunk: u16 = 0xC000 | 1 << 12 | 2 << 10 | 2 << 8 | 3 << 6 | 1 << 2 | 3;
    packet.extend(chunk.to_be_bytes());
    packet.push(4);
    packet.extend(400i16.to_be_bytes());
    packet.extend((-40i16).to_be_bytes());
    packet.push(8);
    assert!(bwe.on_twcc_feedback(&packet, start_us + 100_000).is_ok());

    for seq in [50, 51, 52, 53, 55, 56] {
        assert_eq!(reported(&bwe, seq), Some(Reported::Received), "{seq}");
    }
    assert_eq!(reported(&bwe, 54), Some(Reported::Lost));
    assert_eq!((bwe.loss_win_recv, bwe.loss_win_lost), (6, 1));
    assert_eq!((bwe.acked.count, bwe.acked.samples[0].bytes), (1, 6 * 1200));

    let late = small_deltas_feedback(54, 101, &[12]);
    assert!(bwe.on_twcc_feedback(&late, start_us + 164_000).is_ok());
    assert_eq!(reported(&bwe, 54), Some(Reported::Received));
    assert_eq!(bwe.loss_win_recv, 7);
    assert_eq!((bwe.acked.count, bwe.acked.samples[1].bytes), (2, 1200));
}

#[test]
fn wraparound_and_malformed_feedback_changes_nothing() {
    let mut bwe = Bwe::new(300_000, 25_000_000);
    let start_us = 3_000_000;
    let seqs = (0..16).map(|i| 0xFFF8u16.wrapping_add(i));
    for (i, seq) in (0..).zip(seqs.clone()) {
        bwe.on_packet_sent(seq, start_us + i * 2000, 1000);
    }
    let before = small_deltas_feedback(0xFFF8, 0xFF_FFFE, &[8; 8]);
    assert!(bwe.on_twcc_feedback(&before, start_us + 50_000).is_ok());
    assert_eq!(bwe.last_ref_time, Some(0xFF_FFFE));
    assert_eq!(bwe.ref_time_base_us, 0);

    let after = small_deltas_feedback(0, 2, &[8; 8]);
    assert!(bwe.on_twcc_feedback(&after, start_us + 306_000).is_ok());
    assert_eq!(bwe.last_ref_time, Some(2));
    assert_eq!(bwe.ref_time_base_us, 4 * 64_000);
    for seq in seqs {
        assert_eq!(reported(&bwe, seq), Some(Reported::Received));
    }

    let mut empty_run = feedback_header(8, 4, 0x12_3456);
    empty_run.extend((1u16 << 13).to_be_bytes());
    let mut half_delta = feedback_header(8, 1, 0x22_2222);
    half_delta.extend((0xC000u16 | 2 << 12).to_be_bytes());
    half_delta.push(0);
    let mut few_deltas = feedback_header(0x10, 10, 0x33_3333);
    few_deltas.extend((1u16 << 13 | 10).to_be_bytes());
    few_deltas.extend([4, 4]);
    bwe.on_packet_sent(0x10, start_us + 500_000, 1200);
    bwe.on_packet_sent(0x11, start_us + 502_000, 1200);
    let snapshot = bwe.clone();
    for packet in [empty_run, half_delta, few_deltas] {
        let result = bwe.on_twcc_feedback(&packet, start_us + 520_000);
        assert_eq!(result, Err(MalformedFeedback));
        assert!(bwe == snapshot);
    }
}

#[test]
fn acked_rate_with_feedback_every_250_ms() {
    let mut link = Link::new(25_000_000);
    link.recv_us = 1_010_000;
    for _ in 0..8 {
        let sent = link.send(50, 1250, 5000, 5000);
        link.feedback(&sent);
    }
    assert!((1_700_000.0..=2_300_000.0).contains(&link.bwe.acked_bps));
}

#[test]
fn idle_jitter_is_ignored_and_overuse_is_forgotten() {
    let mut link = Link::new(20_000_000);
    for _ in 0..60 {
        let sent = link.send(12, 1200, 800, 800);
        link.wait(40_000, 40_000);
        link.feedback(&sent);
    }
    let peak_bps = link.bwe.target_bps;
    assert!(peak_bps >= 10_000_000);

    // About 96 kbit/s, where each packet is 20 ms later than the one before.
    for _ in 0..25 {
        let sent = link.send(1, 1200, 100_000, 120_000);
        link.feedback(&sent);
    }
    assert!(link.bwe.acked_bps < 500_000.0);
    assert!(link.bwe.target_bps >= peak_bps);
    assert!(!link.bwe.had_overuse);

    link.bwe.had_overuse = true;
    link.bwe.last_decrease_us = link.send_us;
    link.bwe.last_loss_rate = 0.0;
    link.wait(9_000_000, 9_000_000);
    let sent = link.send(1, 1200, 0, 0);
    link.feedback(&sent);
    assert!(!link.bwe.had_overuse);
}

#[test]
fn severe_congestion_is_not_mistaken_for_idle() {
    let mut link = Link::new(20_000_000);
    assert_eq!(link.bwe.target_bps, 4_000_000);
    // 4.8 Mbit/s sent, 300 kbit/s delivered, nothing lost.
    let mut acked_seq = 1;
    for _ in 0..18 {
        link.send(32, 1200, 2000, 0);
        let arrivals = vec![link.recv_us, link.recv_us + 32_000];
        link.recv_us += 64_000;
        link.feedback(&(acked_seq, arrivals));
        acked_seq += 2;
    }
    assert!(link.bwe.sent_bps >= 4_000_000.0);
    assert!(link.bwe.acked_bps > 0.0 && link.bwe.acked_bps <= 400_000.0);
    assert!(link.bwe.target_bps <= 500_000);
    assert!(link.bwe.had_overuse);
}

#[test]
fn reordered_feedback_after_the_ring_wrapped() {
    let mut bwe = Bwe::new(300_000, 25_000_000);
    let start_bps = bwe.target_bps;
    for seq in 0..5000 {
        bwe.on_packet_sent(seq, 1_000_000 + i64::from(seq) * 1000, 1200);
    }
    let end_us = 6_000_000;
    let received = small_deltas_feedback(100, 100, &[4; 100]);
    assert!(bwe.on_twcc_feedback(&received, end_us + 20_000).is_ok());

    let mut lost = feedback_header(0, 100, 101);
    lost.extend(100u16.to_be_bytes());
    assert!(bwe.on_twcc_feedback(&lost, end_us + 40_000).is_ok());
    assert!(bwe.last_loss_rate > 0.4);
    assert!(bwe.target_bps < start_bps);

    let backed_off_bps = bwe.target_bps;
    assert!(bwe.on_twcc_feedback(&lost, end_us + 600_000).is_ok());
    assert_eq!(bwe.loss_win_lost, 0);
    assert_eq!(bwe.target_bps, backed_off_bps);
}

#[test]
fn slow_queue_growth_versus_a_new_route() {
    let mut link = Link::new(20_000_000);
    for _ in 0..=100 {
        let sent = link.send(1, 1200, 0, 0);
        link.feedback(&sent);
        link.wait(50_000, 52_000);
    }
    assert!(link.bwe.qdelay_ms >= 180.0);

    let mut link = Link::new(20_000_000);
    for round in 0..19 {
        let shift_us = match round {
            0 => 0,
            _ if round % 2 == 1 => 81_000,
            _ => 79_000,
        };
        link.recv_us = link.send_us + 20_000 + shift_us;
        let sent = link.send(1, 1200, 0, 0);
        link.feedback(&sent);
        link.wait(50_000, 50_000);
    }
    assert!(link.bwe.qdelay_ms <= 5.0);
}

#[test]
fn semi_idle_receiver_that_naps() {
    let mut link = Link::new(25_000_000);
    link.recv_us = link.send_us + 15_000;
    link.ramp_to_25_mbps();

    let naps = [
        (20, 200),
        (60, 280),
        (100, 350),
        (140, 250),
        (180, 320),
        (220, 350),
    ];
    let mut max_qdelay_ms = 0.0f64;
    let mut min_target_bps = link.bwe.target_bps;
    let mut watch = |bwe: &Bwe| {
        max_qdelay_ms = max_qdelay_ms.max(bwe.qdelay_ms);
        min_target_bps = min_target_bps.min(bwe.target_bps);
    };
    let mut round = 0;
    while round < 250 {
        let Some((_, nap_ms)) = naps.iter().find(|(at, _)| *at == round) else {
            let sent = link.send(6, 1250, 1000, 1000);
            link.wait(44_000, 44_000);
            link.feedback(&sent);
            watch(&link.bwe);
            round += 1;
            continue;
        };
        // Everything sent during the nap is stamped when the receiver wakes up.
        let wake_us = link.recv_us + nap_ms * 1000;
        let slots: Vec<_> = (0..nap_ms / 50)
            .map(|_| {
                let (base_seq, _) = link.send(6, 1250, 1000, 1000);
                link.wait(44_000, 44_000);
                base_seq
            })
            .collect();
        for (slot, base_seq) in (0..).zip(&slots) {
            let recv_us = wake_us + slot * 2000;
            let arrivals = (0..6).map(|i| recv_us + i * 250).collect();
            link.feedback_at(&(*base_seq, arrivals), link.send_us + slot * 2000);
            watch(&link.bwe);
        }
        round += slots.len();
    }
    assert!((800_000.0..=1_800_000.0).contains(&link.bwe.sent_bps));
    assert!(max_qdelay_ms >= 200.0);
    assert!(min_target_bps >= 15_000_000);
}

#[test]
fn semi_idle_sender_on_a_slightly_slower_link() {
    let mut link = Link::new(25_000_000);
    link.recv_us = link.send_us + 15_000;
    link.ramp_to_25_mbps();

    // 2.04 Mbit/s into 2.00 Mbit/s: the queue grows by 20 ms per second.
    let mut link_free_us = link.send_us;
    for _ in 0..375 {
        let send_us = link.send_us;
        let (base_seq, _) = link.send(10, 1020, 4000, 4000);
        let arrivals = (0..10).map(|i| {
            link_free_us = link_free_us.max(send_us + i * 4000) + 4080;
            link_free_us + 15_000
        });
        let sent = (base_seq, arrivals.collect());
        link.feedback_at(&sent, sent.1[9]);
    }
    assert!(link.bwe.had_overuse);
    assert!(link.bwe.target_bps <= 4_000_000);
}

#[test]
fn start_rate_from_the_first_rtt() {
    let mut bwe = Bwe::new(300_000, 25_000_000);
    for rtt_ms in [0.0, 20.0, 45.0] {
        assert_eq!(bwe.on_initial_rtt(rtt_ms), None);
    }
    assert_eq!(bwe.target_bps, 4_000_000);
    assert_eq!(bwe.on_initial_rtt(15.0), Some(10_000_000));
    assert_eq!(bwe.target_bps, 10_000_000);

    let mut bwe = Bwe::new(300_000, 25_000_000);
    assert_eq!(bwe.on_initial_rtt(2.5), Some(12_000_000));
    assert_eq!(bwe.on_initial_rtt(1.0), None);

    let mut bwe = Bwe::new(300_000, 8_000_000);
    assert_eq!(bwe.on_initial_rtt(1.2), Some(8_000_000));

    let mut bwe = Bwe::new(300_000, 25_000_000);
    bwe.num_deltas = 1;
    assert_eq!(bwe.on_initial_rtt(1.0), None);
    assert_eq!(bwe.target_bps, 4_000_000);
}

#[test]
fn min_rtt_window() {
    let mut bwe = Bwe::new(300_000, 60_000_000);
    for rtt_ms in [0.0, -5.0, f64::NAN] {
        bwe.on_rtt(rtt_ms, 1_000_000);
    }
    assert_eq!((bwe.rtt_ms, bwe.min_rtt_ms), (0.0, 0.0));
    for (rtt_ms, now_us, min_rtt_ms) in [
        (5.0, 1_000_000, 5.0),
        (210.0, 3_000_000, 5.0),
        (120.0, 6_000_000, 5.0),
        (120.0, 11_000_000, 120.0),
        (6.0, 12_000_000, 6.0),
    ] {
        bwe.on_rtt(rtt_ms, now_us);
        assert_eq!((bwe.rtt_ms, bwe.min_rtt_ms), (rtt_ms, min_rtt_ms));
    }
}

#[test]
fn target_is_capped_after_moving_from_lan_to_wan() {
    let mut bwe = Bwe::new(300_000, 60_000_000);
    bwe.on_initial_rtt(5.0);
    assert_eq!(bwe.min_rtt_ms, 5.0);
    let mut seq = 1;
    for sec in 1..=14 {
        bwe.on_rtt(120.0, sec * 1_000_000);
        for frame in 0..20 {
            let send_us = sec * 1_000_000 + frame * 50_000;
            for i in 0..8 {
                bwe.on_packet_sent(seq + i, send_us + i64::from(i) * 400, 1200);
            }
            let ref_time = ((send_us + 60_000) / 64_000) as u32;
            let packet = small_deltas_feedback(seq, ref_time, &[0, 2, 2, 2, 2, 2, 2, 2]);
            assert!(bwe.on_twcc_feedback(&packet, send_us + 120_000).is_ok());
            seq += 8;
        }
    }
    assert!(bwe.min_rtt_ms >= 100.0);
    assert!(bwe.target_bps <= 24_000_000);
}

#[derive(Default)]
struct TwoPhaseResult {
    phase1_end_bps: u32,
    phase2_end_bps: u32,
    phase2_peak_queue_ms: f64,
    phase2_lost: u32,
}

/// A link that is first used below its capacity, then with a sudden demand. Each phase is a
/// duration in seconds and a demand in bit/s.
fn simulate_two_phases(
    rtt_ms: f64,
    capacity_bps: f64,
    phase1: (u32, f64),
    phase2: (u32, f64),
) -> TwoPhaseResult {
    const FRAME_US: i64 = 16_667;
    const MAX_QUEUE_US: i64 = 150_000;
    let mut bwe = Bwe::new(300_000, 60_000_000);
    bwe.on_initial_rtt(rtt_ms);
    bwe.on_rtt(rtt_ms, 1_000_000);

    let one_way_us = (rtt_ms * 500.0) as i64;
    let phase1_frames = phase1.0 * 60;
    let mut arrivals: Vec<Option<(u16, i64)>> = vec![None; 4096];
    let mut feedback = VecDeque::<(i64, Vec<u8>)>::new();
    let mut now_us = 1_000_000;
    let mut queue_drain_us = now_us;
    let mut last_feedback_us = now_us;
    let mut next_seq = 1u16;
    let mut next_feedback_seq = 1u16;
    let mut highest_seq: Option<u16> = None;
    let mut credit = 0.0;
    let mut result = TwoPhaseResult::default();

    for frame in 0..phase1_frames + phase2.0 * 60 {
        now_us += FRAME_US;
        while let Some((at_us, packet)) = feedback.pop_front_if(|(at_us, _)| *at_us <= now_us) {
            assert!(bwe.on_twcc_feedback(&packet, at_us).is_ok());
        }

        let in_phase2 = frame >= phase1_frames;
        let demand_bps = if in_phase2 { phase2.1 } else { phase1.1 };
        credit += demand_bps.min(bwe.target_bps.into()) * (FRAME_US as f64 / 1e6) / 8.0;
        let mut frame_bytes = credit as u32;
        credit -= f64::from(frame_bytes);

        let count = i64::from(frame_bytes.div_ceil(1200));
        for i in 0..count {
            let size = frame_bytes.min(1200);
            frame_bytes -= size;
            let send_us = now_us + i * 4000 / count;
            let seq = next_seq;
            next_seq = next_seq.wrapping_add(1);
            bwe.on_packet_sent(seq, send_us, size as u16);

            queue_drain_us = queue_drain_us.max(send_us);
            let serialize_us = ((f64::from(size) * 8.0 * 1e6 / capacity_bps) as i64).max(1);
            let slot = &mut arrivals[usize::from(seq) % 4096];
            if queue_drain_us - send_us + serialize_us > MAX_QUEUE_US {
                *slot = None;
                result.phase2_lost += u32::from(in_phase2);
                continue;
            }
            queue_drain_us += serialize_us;
            if in_phase2 {
                let queue_ms = (queue_drain_us - send_us) as f64 / 1000.0;
                result.phase2_peak_queue_ms = result.phase2_peak_queue_ms.max(queue_ms);
            }
            *slot = Some((seq, queue_drain_us + one_way_us));
            if highest_seq.is_none_or(|highest| seq.wrapping_sub(highest) as i16 > 0) {
                highest_seq = Some(seq);
            }
        }
        if frame + 1 == phase1_frames {
            result.phase1_end_bps = bwe.target_bps;
        }

        let Some(highest) = highest_seq.filter(|_| now_us - last_feedback_us >= 50_000) else {
            continue;
        };
        let span = (highest.wrapping_sub(next_feedback_seq).wrapping_add(1)).min(256);
        let mut reports: Vec<_> = (0..span)
            .map(|i| {
                let seq = next_feedback_seq.wrapping_add(i);
                arrivals[usize::from(seq) % 4096]
                    .filter(|(at_seq, recv_us)| *at_seq == seq && *recv_us <= now_us)
                    .map(|(_, recv_us)| recv_us)
            })
            .collect();
        while reports.pop_if(|report| report.is_none()).is_some() {}
        if let Some(packet) = arrivals_feedback(next_feedback_seq, &reports) {
            feedback.push_back((now_us + one_way_us, packet));
            next_feedback_seq = next_feedback_seq.wrapping_add(reports.len() as u16);
            last_feedback_us = now_us;
        }
    }
    result.phase2_end_bps = bwe.target_bps;
    result
}

#[test]
fn app_limited_wan_burst_and_lan_ramp() {
    let wan = simulate_two_phases(107.0, 22e6, (10, 12e6), (5, 60e6));
    assert!(wan.phase1_end_bps <= 27_000_000);
    assert!(wan.phase2_lost <= 25);
    assert!(wan.phase2_peak_queue_ms < 150.0);

    let fast_wan = simulate_two_phases(107.0, 50e6, (5, 12e6), (5, 45e6));
    assert!(fast_wan.phase2_end_bps >= 35_000_000);

    let lan = simulate_two_phases(5.0, 100e6, (4, 12e6), (3, 60e6));
    assert!(lan.phase1_end_bps >= 45_000_000);
    assert!(lan.phase2_end_bps >= 50_000_000);
}
