//! Media on the I/O thread: sending queued packets at the right pace, resending lost ones, and
//! RTCP.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::os::Os;
use super::path::{Bucket, Path};
use super::session::{Backlog, SecureChannel, Session};
use super::shared::{AudioPacket, MAX_PACKET, Shared};
use crate::AUDIO_MAX_PAYLOAD;
use crate::rtp::{RtcpEvents, RtpSender, Rtx, SENDER_REPORT_LEN, parse_rtcp};
use crate::slab::{ReadSlot, SLAB_SLOTS, SLOT_SIZE, Slot};
use crate::srtp::{RTCP_TRAILER_LEN, RTP_TRAILER_LEN};

const HISTORY: usize = 2048;
const HISTORY_MS: u64 = 2000;
const RTP_HEADER: usize = 12;
/// Where the transport-wide sequence number is at the earliest: after the extension headers.
const MIN_TWCC_OFFSET: usize = 16;
const AUDIO_CLOCK_HZ: u32 = 48_000;
const VIDEO_CLOCK_HZ: u32 = 90_000;
const KEYFRAME_INTERVAL_MS: u64 = 300;
const STALL_MS: u64 = 150;

pub struct Media {
    video_ssrc: u32,
    rtx: Option<RtxStream>,
    twcc_seq: u16,
    pub audio: RtpSender,
    last_fir_seq: Option<u8>,
    last_keyframe_request_ms: Option<u64>,
    bucket: Bucket,
    history: History,
    /// The slot that is already encrypted but could not be sent.
    ready: Option<Ready>,
    /// The timestamp of a frame that has been sent in part.
    open_frame: Option<u32>,
    /// Since when the socket has refused packets.
    stalled_since_ms: Option<u64>,
    is_playout_raised: bool,
}

pub struct RtxStream {
    pub pt: u8,
    pub ssrc: u32,
    pub seq: u16,
}

#[derive(Clone, Copy)]
struct Ready {
    idx: u32,
    twcc_seq: Option<u16>,
}

#[derive(Default)]
struct Tally {
    packets: u64,
    bytes: u64,
}

impl Tally {
    fn add(&mut self, bytes: usize) {
        self.packets += 1;
        self.bytes += bytes as u64;
    }
}

impl Media {
    pub fn new(video_ssrc: u32, rtx: Option<RtxStream>, audio: RtpSender) -> Self {
        Self {
            video_ssrc,
            rtx,
            twcc_seq: 1,
            audio,
            last_fir_seq: None,
            last_keyframe_request_ms: None,
            bucket: Bucket::default(),
            history: History::new(),
            ready: None,
            open_frame: None,
            stalled_since_ms: None,
            is_playout_raised: false,
        }
    }

    /// In the words of the recorded original.
    #[cfg(test)]
    pub fn describe(&self) -> String {
        format!(
            " {:016x} {} {},{},{}",
            self.bucket.tokens.to_bits(),
            self.open_frame.map_or("-".into(), |ts| ts.to_string()),
            self.audio.seq,
            self.twcc_seq,
            self.rtx.as_ref().map_or(1, |rtx| rtx.seq),
        )
    }

    fn take_twcc_seq(&mut self) -> u16 {
        let seq = self.twcc_seq;
        self.twcc_seq = seq.wrapping_add(1);
        seq
    }
}

/// The packets sent last, unencrypted, by sequence number.
struct History(Box<[Option<SentPacket>]>);

struct SentPacket {
    seq: u16,
    data: [u8; SLOT_SIZE],
    len: usize,
    hdr_len: usize,
    twcc_offset: u8,
    sent_ms: u64,
    resent_ms: Option<u64>,
}

impl History {
    fn new() -> Self {
        Self((0..HISTORY).map(|_| None).collect())
    }

    fn record(&mut self, slot: &Slot, now_ms: u64) {
        let seq = u16::from_be_bytes([slot.data[2], slot.data[3]]);
        self.0[usize::from(seq) % HISTORY] = Some(SentPacket {
            seq,
            data: slot.data,
            len: usize::from(slot.len),
            hdr_len: usize::from(slot.hdr_len).max(RTP_HEADER),
            twcc_offset: slot.twcc_offset,
            sent_ms: now_ms,
            resent_ms: None,
        });
    }

    /// The packet with this number, unless it is gone or too old to be of use.
    fn find(&mut self, seq: u16, now_ms: u64) -> Option<&mut SentPacket> {
        self.0[usize::from(seq) % HISTORY]
            .as_mut()
            .filter(|p| p.seq == seq)
            .filter(|p| (p.sent_ms..=p.sent_ms + HISTORY_MS).contains(&now_ms))
    }
}

impl SentPacket {
    fn was_resent_within(&self, cooldown_ms: u64, now_ms: u64) -> bool {
        self.resent_ms
            .is_some_and(|resent| (resent..resent + cooldown_ms).contains(&now_ms))
    }

    fn has_twcc(&self) -> bool {
        has_twcc(self.twcc_offset, self.hdr_len)
    }
}

/// How much may be resent in answer to one NACK.
struct ResendBudget {
    /// How far into debt the bucket may go.
    max_debt: f64,
    max_packets: u64,
    cooldown_ms: u64,
}

impl<O: Os, C: SecureChannel> Session<O, C> {
    pub(super) fn set_rtt(&mut self, rtt_ms: f64) {
        self.path.rtt_ms = rtt_ms;
        self.shared.stats.lock().rtt_ms = rtt_ms;
    }

    pub(super) fn apply_initial_rtt(&mut self, rtt_ms: f64) {
        if let Some(bitrate_bps) = self.path.bwe.on_initial_rtt(rtt_ms) {
            self.publish_bitrate();
            self.notify(|events| events.on_target_bitrate(bitrate_bps));
        }
    }

    fn publish_bitrate(&self) {
        let mut stats = self.shared.stats.lock();
        stats.available_outgoing_bitrate_bps = self.path.bwe.target_bps;
        stats.target_bitrate_bps = self.path.bwe.target_bps;
    }

    /// Tells the encoder about a target that the estimator did not choose itself.
    fn announce_bitrate(&mut self) {
        let bitrate_bps = self.path.bwe.target_bps;
        self.path.bwe.last_notified_bps = bitrate_bps;
        self.path.bwe.last_notify_us = self.os.now_us() as i64;
        self.notify(|events| events.on_target_bitrate(bitrate_bps));
    }

    /// Asks the encoder for a keyframe. Returns `false` if it was asked a moment ago.
    fn request_keyframe(&mut self) -> bool {
        if self.shared.is_stopped() {
            return true;
        }
        let now_ms = self.os.now_ms();
        let last = self.media.last_keyframe_request_ms;
        if last.is_some_and(|last| now_ms < last + KEYFRAME_INTERVAL_MS) {
            return false;
        }
        self.media.last_keyframe_request_ms = Some(now_ms);
        self.notify(|events| events.on_request_keyframe());
        true
    }

    /// Lets the player buffer more while packets have to be resent, and less on a good path.
    pub(super) fn update_playout_delay(&mut self, rtt_ms: f64) {
        let rtt_ms = if rtt_ms > 0.0 {
            rtt_ms
        } else {
            self.path.rtt_ms
        };
        if rtt_ms <= 0.0 {
            return;
        }
        let is_impaired = self.path.is_impaired(self.os.now_us());
        let was_raised = std::mem::replace(&mut self.media.is_playout_raised, is_impaired);
        let mut video = self.shared.video.lock();
        if is_impaired {
            let queueing_ms = self.path.bwe.qdelay_ms.max(0.0);
            let target_ms = (3.0 * rtt_ms + queueing_ms + 60.0).clamp(100.0, 350.0);
            let max_10ms = ((target_ms + 9.999) / 10.0) as u32;
            video.set_playout_delay_bounds(0, max_10ms.min(35));
        } else if was_raised {
            let max_10ms = match rtt_ms {
                r if r < 3.0 => 0,
                r if r < 20.0 => 2,
                _ => 10,
            };
            video.set_playout_delay_bounds(0, max_10ms);
        } else {
            video.update_playout_delay(rtt_ms);
        }
    }

    /// Returns whether any report was sent.
    pub(super) fn send_reports(&mut self) -> bool {
        let Some(active) = self.ice.active.filter(|_| self.shared.is_connected()) else {
            return false;
        };
        let Some(srtp) = &self.srtp else {
            return false;
        };
        let video = self.shared.video.lock().clone();
        let mut sent = 0;
        for (sender, clock_hz) in [
            (&video, VIDEO_CLOCK_HZ),
            (&self.media.audio, AUDIO_CLOCK_HZ),
        ] {
            if sender.packets_sent == 0 {
                continue;
            }
            let report = sender.sender_report(clock_hz, self.os.unix_us(), self.os.now_ms());
            let Some(report) = report else { continue };
            let mut buf = [0; SENDER_REPORT_LEN + RTCP_TRAILER_LEN];
            buf[..SENDER_REPORT_LEN].copy_from_slice(&report);
            if let Ok(len) = srtp.protect_rtcp(&mut buf, SENDER_REPORT_LEN) {
                // The next report makes up for a lost one.
                let _ = self.os.send(&buf[..len], active);
                sent += 1;
            }
        }
        self.shared.stats.lock().rtcp_sr_sent += sent;
        sent > 0
    }

    pub(super) fn handle_rtcp(&mut self, packet: &mut [u8]) {
        let Some(srtp) = &self.srtp else { return };
        let Ok(len) = srtp.unprotect_rtcp(packet) else {
            return;
        };
        let events = parse_rtcp(
            &packet[..len],
            self.media.video_ssrc,
            self.os.unix_us(),
            &mut self.media.last_fir_seq,
        );
        let now_us = self.os.now_us();
        self.count_feedback(&events);

        let wants_keyframe = events.got_pli || events.got_fir;
        let is_lossy = wants_keyframe || events.nack_seqs.len() >= 4;
        if is_lossy {
            self.path.note_impairment(now_us);
        }
        let mut is_path_news = is_lossy;
        if events.rtt_ms > 0.0 {
            self.path.bwe.on_rtt(events.rtt_ms, now_us as i64);
            is_path_news = true;
        }
        if !events.nack_seqs.is_empty() {
            self.resend(&events.nack_seqs);
        }
        if let Some(feedback) = events.twcc
            && let Ok(news) = self.path.bwe.on_twcc_feedback(feedback, now_us as i64)
        {
            self.publish_bitrate();
            if self.path.is_actively_impaired() {
                self.path.note_impairment(now_us);
                is_path_news = true;
            }
            if let Some(bitrate_bps) = news {
                self.notify(|events| events.on_target_bitrate(bitrate_bps));
            }
        }
        if is_path_news {
            self.update_playout_delay(self.path.rtt_ms);
        }
        if wants_keyframe {
            self.request_keyframe();
        }
    }

    fn count_feedback(&mut self, events: &RtcpEvents<'_>) {
        if events.rtt_ms > 0.0 {
            self.set_rtt(events.rtt_ms);
        }
        let mut stats = self.shared.stats.lock();
        stats.rtcp_rr_received += u64::from(events.got_rr);
        stats.pli_count += u64::from(events.got_pli);
        stats.fir_count += u64::from(events.got_fir);
        stats.nack_count += u64::from(events.got_nack);
    }

    /// Answers a NACK on the RTX stream, or with a new keyframe if a packet is gone for good.
    fn resend(&mut self, seqs: &[u16]) {
        let Some(active) = self.ice.active.filter(|_| self.shared.is_connected()) else {
            return;
        };
        let (Some(srtp), Some(rtx)) = (&self.srtp, &mut self.media.rtx) else {
            return;
        };
        let now_us = self.os.now_us();
        self.media.bucket.refill(self.path.pacing(now_us), now_us);
        let budget = ResendBudget::for_path(&self.path);
        let now_ms = self.os.now_ms();
        let mut resent = Tally::default();
        let mut is_any_gone = false;

        for &seq in seqs {
            if self.media.bucket.tokens <= -budget.max_debt || resent.packets >= budget.max_packets
            {
                break;
            }
            let Some(packet) = self.media.history.find(seq, now_ms) else {
                is_any_gone = true;
                continue;
            };
            if packet.was_resent_within(budget.cooldown_ms, now_ms) {
                continue;
            }
            let twcc_seq = packet.has_twcc().then_some(self.media.twcc_seq);
            let mut buf = [0; SLOT_SIZE];
            let resend = Rtx {
                pt: rtx.pt,
                ssrc: rtx.ssrc,
                seq: rtx.seq,
                twcc_offset: packet.twcc_offset,
                twcc_seq: twcc_seq.unwrap_or(0),
            };
            let original = &packet.data[..packet.len];
            let Some(len) = resend.build(original, packet.hdr_len, &mut buf[..MAX_PACKET]) else {
                continue;
            };
            let Ok(len) = srtp.protect_rtp(&mut buf, len) else {
                continue;
            };
            rtx.seq = rtx.seq.wrapping_add(1);
            let Ok(sent @ 1..) = self.os.send(&buf[..len], active) else {
                continue;
            };
            if let Some(twcc_seq) = twcc_seq {
                self.media.twcc_seq = twcc_seq.wrapping_add(1);
                let now_us = self.os.now_us() as i64;
                self.path.bwe.on_packet_sent(twcc_seq, now_us, sent as u16);
            }
            self.media.bucket.spend(sent, budget.max_debt);
            packet.resent_ms = Some(now_ms);
            resent.add(sent);
        }

        let mut stats = self.shared.stats.lock();
        stats.retransmitted_packets_sent += resent.packets;
        stats.retransmitted_bytes_sent += resent.bytes;
        stats.packets_sent += resent.packets;
        stats.bytes_sent += resent.bytes;
        drop(stats);
        if is_any_gone {
            self.request_keyframe();
        }
    }

    /// Sends all queued audio at once: it is little, and late audio is worse than late video.
    pub(super) fn send_audio_packets(&mut self) {
        let (format, count) = {
            let mut audio = self.shared.audio.lock();
            let is_wanted =
                self.ice.active.is_some() && self.shared.is_connected() && audio.format.is_some();
            if !is_wanted {
                audio.queue.clear();
            }
            (audio.format, audio.queue.len())
        };
        let (Some(format), Some(active), Some(srtp)) = (format, self.ice.active, &self.srtp) else {
            return;
        };
        if count == 0 {
            return;
        }
        let sender = &mut self.media.audio;
        sender.pt = format.pt;
        let now_ms = self.os.now_ms();
        let mut sent = Tally::default();
        for _ in 0..count {
            let Some(packet) = self.shared.audio.lock().queue.pop_front() else {
                break;
            };
            let mut buf = [0; RTP_HEADER + AUDIO_MAX_PAYLOAD + RTP_TRAILER_LEN];
            let len = write_audio(sender, &packet, &mut buf);
            let Ok(len) = srtp.protect_rtp(&mut buf, len) else {
                continue;
            };
            if let Ok(bytes @ 1..) = self.os.send(&buf[..len], active) {
                sender.packets_sent = sender.packets_sent.wrapping_add(1);
                sender.octets_sent = sender.octets_sent.wrapping_add(packet.opus.len() as u32);
                sender.last_rtp_ts = packet.rtp_timestamp;
                sender.last_rtp_mono_ms = now_ms;
                sent.add(bytes);
            }
        }
        let mut stats = self.shared.stats.lock();
        stats.audio_packets_sent += sent.packets;
        stats.audio_bytes_sent += sent.bytes;
    }

    /// Sends as much queued video as the pace and the socket allow.
    pub(super) fn send_video_packets(&mut self) -> Backlog {
        self.apply_limits();
        let shared = Arc::clone(&self.shared);
        let active = self.ice.active.filter(|_| shared.is_connected());
        let (Some(active), true) = (active, self.srtp.is_some()) else {
            drop_waiting(&shared, |_| true);
            self.media.ready = None;
            self.media.open_frame = None;
            shared.keyframe_pending.store(false, Ordering::Release);
            shared.frame_too_large.store(false, Ordering::Release);
            return Backlog::None;
        };

        let (backlog, lost_frames) = self.send_slots(&shared, active);
        if shared.frame_too_large.swap(false, Ordering::AcqRel) {
            self.step_bitrate_down();
        }
        let has_recovered =
            shared.keyframe_pending.load(Ordering::Acquire) && shared.slab.used() <= SLAB_SLOTS / 2;
        if lost_frames || has_recovered {
            shared.keyframe_pending.store(false, Ordering::Release);
            if !self.request_keyframe() {
                shared.keyframe_pending.store(true, Ordering::Release);
            }
        }
        backlog
    }

    fn apply_limits(&mut self) {
        let limits = {
            let mut limits = self.shared.limits.lock();
            if !std::mem::take(&mut limits.changed) {
                return;
            }
            *limits
        };
        let before = self.path.bwe.target_bps;
        self.path.bwe.set_limits(limits.min_bps, limits.max_bps);
        self.publish_bitrate();
        if self.path.bwe.target_bps != before {
            self.announce_bitrate();
        }
    }

    /// Asks for smaller frames after one that no queue could hold.
    fn step_bitrate_down(&mut self) {
        let bwe = &mut self.path.bwe;
        let target_bps = (u64::from(bwe.target_bps) * 3 / 4) as u32;
        let target_bps = target_bps.max(bwe.min_bps);
        if target_bps >= bwe.target_bps {
            return;
        }
        bwe.target_bps = target_bps;
        bwe.delay_target_bps = bwe.delay_target_bps.min(target_bps);
        bwe.loss_target_bps = bwe.loss_target_bps.min(target_bps);
        self.publish_bitrate();
        self.announce_bitrate();
    }

    /// Returns why it stopped, and whether frames were lost to a socket that takes nothing.
    fn send_slots(&mut self, shared: &Shared, active: SocketAddr) -> (Backlog, bool) {
        let now_us = self.os.now_us();
        let pacing = self.path.pacing(now_us);
        self.media.bucket.refill(pacing, now_us);
        if self.path.is_actively_impaired() {
            self.path.note_impairment(now_us);
        }
        let is_clean_lan = self.path.is_clean_lan(now_us);
        let stale_ms = if self.path.bwe.in_overuse() { 180 } else { 250 };

        let mut sent = Tally::default();
        let mut lost_frames = false;
        let backlog = loop {
            let Some(mut slot) = shared.slab.peek() else {
                break Backlog::None;
            };
            if self.media.bucket.tokens < 0.0 {
                if self.media.open_frame != timestamp(&slot) {
                    self.media.open_frame = None;
                }
                let is_mid_frame = self.media.open_frame.is_some();
                if !is_mid_frame && is_older(&slot, stale_ms, self.os.now_ms()) {
                    drop(slot);
                    let dropped = drop_waiting(shared, |_| true);
                    shared.slab.add_drops(dropped);
                    shared.keyframe_pending.store(true, Ordering::Release);
                    self.media.ready = None;
                    self.media.bucket.tokens = if is_clean_lan { pacing.max_burst } else { 0.0 };
                    break Backlog::None;
                }
                if !(is_clean_lan && is_mid_frame) {
                    break Backlog::Paced(self.media.bucket.wait_us(pacing));
                }
            }

            let Some(ready) = self.prepare(&mut slot) else {
                self.media.open_frame = None;
                shared.slab.add_drops(1);
                slot.release();
                continue;
            };
            let bytes = match self.os.send(&slot.data[..usize::from(slot.len)], active) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => match backlog_after(&e) {
                    Some(backlog) if !self.has_stalled() => break backlog,
                    backlog => {
                        lost_frames |= backlog.is_some();
                        self.give_up(shared, slot, backlog.is_some());
                        continue;
                    }
                },
            };
            self.media.stalled_since_ms = None;
            if let Some(twcc_seq) = ready.twcc_seq {
                let now_us = self.os.now_us() as i64;
                self.path.bwe.on_packet_sent(twcc_seq, now_us, bytes as u16);
            }
            // The marker bit ends a frame.
            self.media.open_frame = timestamp(&slot).filter(|_| slot.data[1] & 0x80 == 0);
            self.media.bucket.spend(bytes, pacing.max_burst);
            self.media.ready = None;
            sent.add(bytes);
            slot.release();
        };

        let mut stats = shared.stats.lock();
        stats.packets_sent += sent.packets;
        stats.bytes_sent += sent.bytes;
        (backlog, lost_frames)
    }

    /// Whether the socket has refused packets for so long that they are too late by now.
    fn has_stalled(&mut self) -> bool {
        let now_ms = self.os.now_ms();
        let since_ms = *self.media.stalled_since_ms.get_or_insert(now_ms);
        now_ms.saturating_sub(since_ms) > STALL_MS
    }

    /// Drops a packet that could not be sent and, after a stall, the late ones behind it.
    fn give_up(&mut self, shared: &Shared, slot: ReadSlot<'_>, has_stalled: bool) {
        slot.release();
        let mut dropped = 1;
        if has_stalled {
            let now_ms = self.os.now_ms();
            dropped += drop_waiting(shared, |slot| is_older(slot, STALL_MS, now_ms));
            self.media.stalled_since_ms = None;
        }
        shared.slab.add_drops(dropped);
        self.media.open_frame = None;
        self.media.ready = None;
    }

    /// Records and encrypts the packet in `slot`, unless that was done on an earlier attempt.
    fn prepare(&mut self, slot: &mut ReadSlot<'_>) -> Option<Ready> {
        if let Some(ready) = self.media.ready.filter(|ready| ready.idx == slot.idx()) {
            return Some(ready);
        }
        let len = usize::from(slot.len);
        if !(RTP_HEADER..=MAX_PACKET).contains(&len) {
            return None;
        }
        self.media.history.record(slot, self.os.now_ms());

        let offset = usize::from(slot.twcc_offset);
        let has_twcc = has_twcc(slot.twcc_offset, len);
        if has_twcc {
            let seq = self.media.twcc_seq.to_be_bytes();
            slot.data[offset..offset + 2].copy_from_slice(&seq);
        }
        slot.len = self.srtp.as_ref()?.protect_rtp(&mut slot.data, len).ok()? as u16;
        let ready = Ready {
            idx: slot.idx(),
            twcc_seq: has_twcc.then(|| self.media.take_twcc_seq()),
        };
        self.media.ready = Some(ready);
        Some(ready)
    }
}

impl ResendBudget {
    fn for_path(path: &Path) -> Self {
        let is_congested = path.bwe.in_overuse() || path.bwe.qdelay_ms >= 40.0;
        let is_near = path.rtt_ms > 0.0 && path.rtt_ms < 15.0;
        let max_packets = match (is_near, is_congested) {
            (true, true) => 16,
            (true, false) | (false, true) => 24,
            (false, false) => 40,
        };
        let rtt_ms = if path.rtt_ms > 0.0 { path.rtt_ms } else { 20.0 };
        Self {
            max_debt: max_packets as f64 * 1024.0,
            max_packets,
            cooldown_ms: ((0.65 * rtt_ms) as u64).clamp(10, 60),
        }
    }
}

fn write_audio(sender: &mut RtpSender, packet: &AudioPacket, buf: &mut [u8]) -> usize {
    let marker = if sender.packets_sent == 0 { 0x80 } else { 0 };
    let len = RTP_HEADER + packet.opus.len();
    buf[0] = 0x80;
    buf[1] = marker | (sender.pt & 0x7F);
    buf[2..4].copy_from_slice(&sender.seq.to_be_bytes());
    buf[4..8].copy_from_slice(&packet.rtp_timestamp.to_be_bytes());
    buf[8..12].copy_from_slice(&sender.ssrc.to_be_bytes());
    buf[RTP_HEADER..len].copy_from_slice(&packet.opus);
    sender.seq = sender.seq.wrapping_add(1);
    len
}

fn has_twcc(offset: u8, len: usize) -> bool {
    let offset = usize::from(offset);
    offset >= MIN_TWCC_OFFSET && offset + 2 <= len
}

/// The RTP timestamp, which SRTP leaves readable.
fn timestamp(slot: &Slot) -> Option<u32> {
    let [_, _, _, _, timestamp @ .., _, _, _, _] = slot.data.first_chunk::<RTP_HEADER>()?;
    (usize::from(slot.len) >= RTP_HEADER).then(|| u32::from_be_bytes(*timestamp))
}

fn is_older(slot: &Slot, age_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(slot.enqueue_ms) > age_ms
}

/// Drops packets from the front for as long as `is_unwanted`, and returns how many.
fn drop_waiting(shared: &Shared, is_unwanted: impl Fn(&Slot) -> bool) -> u64 {
    let mut dropped = 0;
    while let Some(slot) = shared.slab.peek().filter(|slot| is_unwanted(slot)) {
        slot.release();
        dropped += 1;
    }
    dropped
}

/// Whether a failed send is worth another try, and what to wait for.
fn backlog_after(error: &io::Error) -> Option<Backlog> {
    if error.kind() == io::ErrorKind::WouldBlock {
        Some(Backlog::Blocked)
    } else if error.raw_os_error() == Some(libc::ENOBUFS) {
        Some(Backlog::NoBuffers)
    } else {
        None
    }
}
