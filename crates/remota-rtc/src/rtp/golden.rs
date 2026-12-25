//! Replays the operations in `tests/golden/rtp-bwe/rtp.ops` and compares with what the C original
//! printed for them (`rtp.out`, written by `record.c`).

use std::fmt::Write;
use std::str::FromStr;

use super::*;
use crate::slab::{SLAB_SLOTS, Slab, WriteSlot};

#[test]
fn matches_the_recorded_original() {
    let actual = replay(include_str!("../../tests/golden/rtp-bwe/rtp.ops"));
    assert_same_lines(&actual, include_str!("../../tests/golden/rtp-bwe/rtp.out"));
}

pub(crate) fn assert_same_lines(actual: &str, expected: &str) {
    for (i, (actual, expected)) in actual.lines().zip(expected.lines()).enumerate() {
        assert_eq!(actual, expected, "output line {}", i + 1);
    }
    assert_eq!(actual.lines().count(), expected.lines().count());
}

pub(crate) fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3)
    })
}

/// `-` is empty; else parts joined by `+`: hex bytes, or `@seed:len` for pseudo-random bytes.
pub(crate) fn bytes_of(spec: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for part in spec.split('+').filter(|part| *part != "-") {
        if let Some((seed, len)) = part.strip_prefix('@').and_then(|part| part.split_once(':')) {
            let mut x: u64 = num(seed);
            out.extend((0..num::<usize>(len)).map(|_| {
                x = x
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (x >> 56) as u8
            }));
        } else {
            let digits = part.as_bytes().as_chunks::<2>().0;
            out.extend(digits.iter().map(|pair| {
                let pair = std::str::from_utf8(pair).expect("ASCII");
                u8::from_str_radix(pair, 16).expect("hex")
            }));
        }
    }
    out
}

pub(crate) fn num<T: FromStr>(text: &str) -> T {
    text.parse()
        .unwrap_or_else(|_| panic!("bad number {text:?}"))
}

pub(crate) fn f64_of(bits: &str) -> f64 {
    f64::from_bits(u64::from_str_radix(bits, 16).expect("hex"))
}

/// Long packets are cut and end in a digest of all their bytes.
fn hex(data: &[u8]) -> String {
    let shown = if data.len() <= 48 { data.len() } else { 32 };
    let mut out = String::new();
    for byte in &data[..shown] {
        write!(out, "{byte:02x}").expect("String");
    }
    if shown < data.len() {
        write!(out, "#{:016x}", fnv(data)).expect("String");
    }
    out
}

struct SlabSink<'a> {
    slab: &'a Slab,
    slot: Option<WriteSlot<'a>>,
    cap: usize,
    hdr_len: u8,
    twcc_offset: u8,
    commits_left: usize,
}

impl PacketSink for SlabSink<'_> {
    fn acquire(&mut self) -> Option<&mut [u8]> {
        self.slot = self.slab.acquire_write();
        Some(&mut self.slot.as_mut()?.buf()[..self.cap])
    }

    fn commit(&mut self, len: usize) -> Result<(), PacketizeError> {
        let slot = self.slot.take().ok_or(PacketizeError)?;
        self.commits_left = self.commits_left.checked_sub(1).ok_or(PacketizeError)?;
        slot.commit(len as u16, self.hdr_len, self.twcc_offset, 7);
        Ok(())
    }
}

pub(crate) fn replay(script: &str) -> String {
    let mut out = String::new();
    let mut sender = RtpSender::new(0, 0, 0);
    let mut last_fir_seq = None;
    let slab = Slab::new();
    for line in script.lines() {
        let args: Vec<_> = line.split_whitespace().collect();
        let printed = match args[..] {
            ["sender", ssrc, pt, max_payload, playout_id, twcc_id] => {
                sender = RtpSender::new(num(ssrc), num(pt), num(max_payload));
                sender.set_playout_delay_ext(num(playout_id));
                sender.set_twcc_ext(num(twcc_id));
                describe_sender(&sender)
            }
            ["counters", seq, packets, octets] => {
                sender.seq = num(seq);
                sender.packets_sent = num(packets);
                sender.octets_sent = num(octets);
                continue;
            }
            ["playout", min, max] => {
                sender.set_playout_delay_bounds(num(min), num(max));
                continue;
            }
            ["playout_rtt", rtt] => {
                sender.update_playout_delay(f64_of(rtt));
                continue;
            }
            ["frame", ref args @ ..] => replay_frame(&mut sender, &slab, args),
            ["report", clock, now_us, now_ms, last_ms] => {
                sender.last_rtp_mono_ms = num(last_ms);
                let report = sender.sender_report(num(clock), num(now_us), num(now_ms));
                format!("report {}", hex(report.as_ref().map_or(&[], |r| &r[..])))
            }
            [
                "rtx",
                pt,
                ssrc,
                seq,
                twcc_offset,
                twcc_seq,
                hdr_len,
                cap,
                packet,
            ] => {
                let rtx = Rtx {
                    pt: num(pt),
                    ssrc: num(ssrc),
                    seq: num(seq),
                    twcc_offset: num(twcc_offset),
                    twcc_seq: num(twcc_seq),
                };
                let mut buf = vec![0; num(cap)];
                match rtx.build(&bytes_of(packet), num(hdr_len), &mut buf) {
                    Some(len) => format!("rtx {len} {}", hex(&buf[..len])),
                    None => "rtx -1 ".into(),
                }
            }
            ["rtcp", ssrc, now_us, packet] => {
                replay_rtcp(&bytes_of(packet), num(ssrc), num(now_us), &mut last_fir_seq)
            }
            ["nals", is_avcc, data] => {
                let data = bytes_of(data);
                let mut line = "nals".to_owned();
                for nal in NalUnits::new(&data, is_avcc == "1") {
                    let at = nal.as_ptr() as usize - data.as_ptr() as usize;
                    write!(line, " {at}:{}", nal.len()).expect("String");
                }
                line
            }
            ["push", hdr_len, twcc_offset, enqueue_ms, data] => {
                let slot = slab.acquire_write();
                let is_free = u8::from(slot.is_some());
                if let Some(mut slot) = slot {
                    let data = bytes_of(data);
                    slot.buf()[..data.len()].copy_from_slice(&data);
                    let len = data.len() as u16;
                    slot.commit(len, num(hdr_len), num(twcc_offset), num(enqueue_ms));
                }
                format!("push {is_free} {} {}", slab.used(), slab.drops())
            }
            ["pop"] => match slab.peek() {
                Some(slot) => {
                    let line = describe_slot("pop", &slot);
                    slot.release();
                    line
                }
                None => "pop none".into(),
            },
            _ => panic!("unknown operation {line:?}"),
        };
        writeln!(out, "{printed}").expect("String");
    }
    out
}

fn replay_frame(sender: &mut RtpSender, slab: &Slab, args: &[&str]) -> String {
    let [
        codec,
        is_avcc,
        ts,
        is_keyframe,
        vps,
        sps,
        pps,
        data,
        cap,
        free_slots,
        commits,
    ] = *args
    else {
        panic!("bad frame {args:?}");
    };
    let [vps, sps, pps, data] = [vps, sps, pps, data].map(bytes_of);
    let frame = VideoFrame {
        codec: match codec {
            "265" => VideoCodec::H265,
            _ => VideoCodec::H264,
        },
        data: &data,
        is_avcc: is_avcc == "1",
        rtp_timestamp_90khz: num(ts),
        is_keyframe: is_keyframe == "1",
        vps: &vps,
        sps: &sps,
        pps: &pps,
    };
    let filler = SLAB_SLOTS - num::<u32>(free_slots);
    for _ in 0..filler {
        slab.acquire_write().expect("free slot").commit(0, 0, 0, 0);
    }

    let count = sender.packet_count(&frame);
    let mut sink = SlabSink {
        slab,
        slot: None,
        cap: num(cap),
        hdr_len: sender.header_len() as u8,
        twcc_offset: sender.twcc_offset(),
        commits_left: num(commits),
    };
    let result = match sender.packetize(&frame, &mut sink) {
        Ok(count) => count.to_string(),
        Err(PacketizeError) => "-1".into(),
    };
    drop(sink);

    let queued = slab.used() - filler;
    let mut out = format!("frame {result} {count} {queued} {}\n", slab.drops());
    for i in 0.. {
        let Some(slot) = slab.peek() else { break };
        if i >= filler {
            writeln!(out, "{}", describe_slot("packet", &slot)).expect("String");
        }
        slot.release();
    }
    out + &describe_sender(sender)
}

fn replay_rtcp(packet: &[u8], ssrc: u32, now_us: u64, last_fir_seq: &mut Option<u8>) -> String {
    let events = parse_rtcp(packet, ssrc, now_us, last_fir_seq);
    let flags = [
        events.got_rr,
        events.got_pli,
        events.got_fir,
        events.got_nack,
    ]
    .map(u8::from);
    let mut out = format!(
        "rtcp {} {} {} {} {:016x} fir {} {} nack",
        flags[0],
        flags[1],
        flags[2],
        flags[3],
        events.rtt_ms.to_bits(),
        u8::from(last_fir_seq.is_some()),
        last_fir_seq.unwrap_or(0),
    );
    for seq in &events.nack_seqs {
        write!(out, " {seq}").expect("String");
    }
    let got_twcc = u8::from(events.twcc.is_some());
    out + &format!(" twcc {got_twcc} {}", hex(events.twcc.unwrap_or(&[])))
}

fn describe_sender(sender: &RtpSender) -> String {
    format!(
        "sender {} {} {} {} {} {} {} {}",
        sender.ssrc,
        sender.seq,
        sender.packets_sent,
        sender.octets_sent,
        sender.last_rtp_ts,
        sender.header_len(),
        sender.twcc_offset(),
        sender.effective_max_payload(),
    )
}

fn describe_slot(name: &str, slot: &crate::slab::Slot) -> String {
    format!(
        "{name} {} {} {} {} {}",
        slot.len,
        slot.hdr_len,
        slot.twcc_offset,
        slot.enqueue_ms,
        hex(&slot.data[..usize::from(slot.len)]),
    )
}
