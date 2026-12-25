//! Replays the operations in `tests/golden/rtp-bwe/bwe.ops` and compares with what the C original
//! printed for them (`bwe.out`, written by `record.c`): after each one, the result, the target and
//! a digest of the whole state, with floating-point numbers as bits.

use std::fmt::Write;

use super::*;
use crate::rtp::golden::{assert_same_lines, bytes_of, f64_of, fnv, num};

/// Only here because `powf` comes from the system's math library, which may round differently on
/// another system.
#[cfg(target_vendor = "apple")]
#[test]
fn matches_the_recorded_original() {
    let actual = replay(include_str!("../../tests/golden/rtp-bwe/bwe.ops"));
    assert_same_lines(&actual, include_str!("../../tests/golden/rtp-bwe/bwe.out"));
}

pub(crate) fn replay(script: &str) -> String {
    let mut out = String::new();
    let mut bwe = Bwe::new(0, 0);
    for line in script.lines() {
        let args: Vec<_> = line.split_whitespace().collect();
        let result = match args[..] {
            ["bwe", min, max] => {
                bwe = Bwe::new(num(min), num(max));
                "bwe".into()
            }
            ["limits", min, max] => {
                bwe.set_limits(num(min), num(max));
                "limits".into()
            }
            ["rtt", rtt, now_us] => {
                bwe.on_rtt(f64_of(rtt), num(now_us));
                "rtt".into()
            }
            ["irtt", rtt] => {
                let target = bwe.on_initial_rtt(f64_of(rtt));
                let changed = u8::from(target.is_some());
                format!("irtt {changed} {}", target.unwrap_or(0))
            }
            ["sent", seq, count, time_us, step_us, size] => {
                let (time_us, step_us) = (num::<i64>(time_us), num::<i64>(step_us));
                for i in 0..num::<u16>(count) {
                    let send_us = time_us + i64::from(i) * step_us;
                    bwe.on_packet_sent(num::<u16>(seq).wrapping_add(i), send_us, num(size));
                }
                continue;
            }
            ["fb", now_us, packet] => match bwe.on_twcc_feedback(&bytes_of(packet), num(now_us)) {
                Ok(Some(bps)) => format!("fb 1 {bps}"),
                Ok(None) => "fb 0 0".into(),
                Err(MalformedFeedback) => "fb -1 0".into(),
            },
            ["rings"] => {
                writeln!(out, "rings {:016x}", digest_rings(&bwe)).expect("String");
                continue;
            }
            _ => panic!("unknown operation {line:?}"),
        };
        let digest = fnv(describe(&bwe).as_bytes());
        writeln!(out, "{result} {} {digest:016x}", bwe.target_bps).expect("String");
    }
    out
}

/// Every scalar, in the order of the C struct.
fn describe(b: &Bwe) -> String {
    let mut out = String::new();
    let int = |out: &mut String, values: &[i64]| {
        for value in values {
            write!(out, " {value}").expect("String");
        }
    };
    let float = |out: &mut String, values: &[f64]| {
        for value in values {
            write!(out, " {:016x}", value.to_bits()).expect("String");
        }
    };
    let burst = |burst: Option<Burst>| {
        burst.map_or([0; 5], |b| {
            let Burst {
                first_send_us,
                last_send_us,
                first_recv_us,
                last_recv_us,
            } = b;
            [1, first_send_us, last_send_us, first_recv_us, last_recv_us]
        })
    };

    int(
        &mut out,
        &[
            b.min_bps.into(),
            b.max_bps.into(),
            b.delay_target_bps.into(),
            b.loss_target_bps.into(),
            b.last_notified_bps.into(),
            b.last_notify_us,
            b.last_sent_seq.is_some().into(),
            b.last_sent_seq.unwrap_or(0).into(),
            b.last_ref_time.is_some().into(),
            b.last_ref_time.unwrap_or(0).into(),
            b.ref_time_base_us,
        ],
    );
    int(&mut out, &burst(b.prev_burst));
    int(&mut out, &burst(b.cur_burst));
    float(&mut out, &[b.accumulated_delay_ms, b.smoothed_delay_ms]);
    int(&mut out, &[b.first_arrival_ms.is_some().into()]);
    float(
        &mut out,
        &[
            b.first_arrival_ms.unwrap_or(0.0),
            b.last_trend_arrival_ms,
            b.prev_modified_trend,
            b.threshold_ms,
            b.overuse_time_ms,
        ],
    );
    int(
        &mut out,
        &[
            b.overuse_counter.into(),
            b.num_deltas.into(),
            b.trend_count as i64,
            b.trend_head as i64,
            b.usage as i64,
            b.rate_state as i64,
            b.last_rate_update_us,
            b.last_overuse_us,
            b.last_decrease_us,
            b.fb_max_send_us.is_some().into(),
            b.fb_max_send_us.unwrap_or(0),
            b.had_overuse.into(),
            b.was_idle.into(),
            b.idle_exit_us,
            b.burst_ramp_until_us,
            b.acked.head as i64,
            b.acked.count as i64,
        ],
    );
    float(&mut out, &[b.acked_bps, b.fast_acked_bps]);
    int(
        &mut out,
        &[
            b.has_owd.into(),
            b.owd_win_cur_us,
            b.owd_win_prev_us,
            b.owd_win_start_us,
            b.owd_anchor_us,
            b.last_owd_change_us,
            b.qdelay_high_since_us,
        ],
    );
    float(&mut out, &[b.qdelay_ms]);
    int(
        &mut out,
        &[
            b.sent.head as i64,
            b.sent.count as i64,
            b.sent_bucket_start_us,
        ],
    );
    float(&mut out, &[b.sent_bps]);
    int(
        &mut out,
        &[
            b.loss_win_recv.into(),
            b.loss_win_lost.into(),
            b.loss_win_start_us,
            b.last_loss_decrease_us,
        ],
    );
    float(
        &mut out,
        &[
            b.last_loss_rate,
            b.rtt_ms,
            b.min_rtt_ms,
            b.rtt_win_cur_ms,
            b.rtt_win_prev_ms,
        ],
    );
    int(&mut out, &[b.rtt_win_start_us]);
    out
}

fn digest_rings(b: &Bwe) -> u64 {
    let mut words = Vec::new();
    for sent in &b.sent_packets {
        words.extend(sent.map_or([0; 5], |s| {
            let [seq, size] = [s.seq, s.size].map(u64::from);
            [1, seq, size, s.reported as u64, s.send_us as u64]
        }));
    }
    words.extend(b.reported_seqs);
    for point in &b.trend {
        words.extend([
            point.arrival_ms.to_bits(),
            point.smoothed_delay_ms.to_bits(),
        ]);
    }
    for (acked, sent) in b.acked.samples.iter().zip(&b.sent.samples) {
        words.extend([
            acked.time_us as u64,
            acked.bytes.into(),
            sent.time_us as u64,
            sent.bytes.into(),
        ]);
    }
    digest_words(&words)
}

pub(super) fn digest_words(words: &[u64]) -> u64 {
    let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    fnv(&bytes)
}
