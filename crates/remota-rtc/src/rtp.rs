//! RTP packetization (H.264 per RFC 6184, H.265 per RFC 7798), RTX (RFC 4588) and RTCP (RFC 3550,
//! 4585 and 5104).

use crate::{VideoCodec, VideoFrame};

#[cfg(test)]
pub(crate) mod golden;
#[cfg(test)]
mod tests;

const RTP_HDR_LEN: usize = 12;
const DEFAULT_MAX_PAYLOAD: u16 = 1180;
const NTP_UNIX_EPOCH_DELTA: u64 = 2_208_988_800;
const MAX_NACK_SEQS: usize = 256;
pub const SENDER_REPORT_LEN: usize = 28;

/// Where the packetizer writes, one packet at a time.
pub trait PacketSink {
    /// Room for the next packet, or `None` when there is none.
    fn acquire(&mut self) -> Option<&mut [u8]>;

    /// Queues the first `len` bytes of the last acquired buffer.
    fn commit(&mut self, len: usize) -> Result<(), PacketizeError>;
}

/// The frame was empty or the sink refused a packet. Packets already committed stay queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketizeError;

/// The state of one outgoing RTP stream.
#[derive(Debug, Clone)]
pub struct RtpSender {
    pub ssrc: u32,
    pub seq: u16,
    pub pt: u8,
    pub packets_sent: u32,
    pub octets_sent: u32,
    pub last_rtp_ts: u32,
    /// When `last_rtp_ts` was sent, on the clock given to [`Self::sender_report`]; 0 if unknown.
    pub last_rtp_mono_ms: u64,
    max_payload: u16,
    playout_delay_ext_id: Option<u8>,
    twcc_ext_id: Option<u8>,
    /// 12-bit minimum and 12-bit maximum, in units of 10 ms.
    playout_delay: u32,
}

impl RtpSender {
    /// A `max_payload` of 256 or less selects the default of 1180.
    pub fn new(ssrc: u32, pt: u8, max_payload: u16) -> Self {
        Self {
            ssrc,
            seq: 1,
            pt,
            packets_sent: 0,
            octets_sent: 0,
            last_rtp_ts: 0,
            last_rtp_mono_ms: 0,
            max_payload: if max_payload > 256 {
                max_payload
            } else {
                DEFAULT_MAX_PAYLOAD
            },
            playout_delay_ext_id: None,
            twcc_ext_id: None,
            playout_delay: 0,
        }
    }

    /// Any id outside 1 to 14 turns the extension off.
    pub fn set_playout_delay_ext(&mut self, id: u8) {
        self.playout_delay_ext_id = one_byte_ext_id(id);
    }

    /// Any id outside 1 to 14 turns the extension off.
    pub fn set_twcc_ext(&mut self, id: u8) {
        self.twcc_ext_id = one_byte_ext_id(id);
    }

    pub fn set_playout_delay_bounds(&mut self, min_10ms: u32, max_10ms: u32) {
        self.playout_delay = (min_10ms & 0xFFF) << 12 | (max_10ms & 0xFFF);
    }

    /// Picks the playout delay for a round-trip time; 15 to 20 ms keeps the current one.
    pub fn update_playout_delay(&mut self, rtt_ms: f64) {
        let max_10ms = match rtt_ms {
            20.0.. => 10,
            3.0..15.0 => 2,
            r if r > 0.0 && r < 3.0 => 0,
            _ => return,
        };
        self.set_playout_delay_bounds(0, max_10ms);
    }

    pub fn header_len(&self) -> usize {
        RTP_HDR_LEN + self.ext_len()
    }

    /// Where the transport-wide sequence number goes in each packet; 0 without that extension.
    pub fn twcc_offset(&self) -> u8 {
        match (self.twcc_ext_id, self.playout_delay_ext_id) {
            (None, _) => 0,
            (Some(_), None) => 17,
            (Some(_), Some(_)) => 21,
        }
    }

    pub fn effective_max_payload(&self) -> usize {
        usize::from(self.max_payload) - self.ext_len()
    }

    /// How many packets [`Self::packetize`] makes of `frame`.
    pub fn packet_count(&self, frame: &VideoFrame<'_>) -> u32 {
        let nals: u64 = NalUnits::new(frame.data, frame.is_avcc)
            .map(|nal| self.nal_packet_count(frame.codec, nal.len()))
            .sum();
        if nals == 0 {
            return 0;
        }
        let sets = param_sets(frame);
        let sets = if self.can_aggregate(frame.codec, &sets) {
            1
        } else {
            sets.len() as u64
        };
        u32::try_from(nals + sets).unwrap_or(u32::MAX)
    }

    /// Splits one access unit into RTP packets, with the marker bit on the last one. Returns how
    /// many were committed; 0 if `frame` holds no NAL unit.
    pub fn packetize(
        &mut self,
        frame: &VideoFrame<'_>,
        sink: &mut impl PacketSink,
    ) -> Result<usize, PacketizeError> {
        if frame.data.is_empty() {
            return Err(PacketizeError);
        }
        let mut nals = NalUnits::new(frame.data, frame.is_avcc).peekable();
        if nals.peek().is_none() {
            return Ok(0);
        }
        let mut count = self.emit_param_sets(frame, sink)?;
        while let Some(nal) = nals.next() {
            count += self.emit_nal(frame, nal, nals.peek().is_none(), sink)?;
        }
        Ok(count)
    }

    /// An RTCP sender report. `None` if `clock_rate_hz` is 0.
    pub fn sender_report(
        &self,
        clock_rate_hz: u32,
        now_us_unix: u64,
        now_ms_mono: u64,
    ) -> Option<[u8; SENDER_REPORT_LEN]> {
        if clock_rate_hz == 0 {
            return None;
        }
        let (sec, usec) = ntp_time(now_us_unix);
        let mut rtp_ts = self.last_rtp_ts;
        if self.last_rtp_mono_ms > 0 && now_ms_mono > self.last_rtp_mono_ms {
            let elapsed_ms = now_ms_mono - self.last_rtp_mono_ms;
            let ticks = elapsed_ms.wrapping_mul(u64::from(clock_rate_hz)) / 1000;
            rtp_ts = rtp_ts.wrapping_add(ticks as u32);
        }

        let words = [
            u32::from_be_bytes([0x80, 200, 0, 6]),
            self.ssrc,
            sec as u32,
            ((usec << 32) / 1_000_000) as u32,
            rtp_ts,
            self.packets_sent,
            self.octets_sent,
        ];
        let mut out = [0; SENDER_REPORT_LEN];
        for (dst, word) in out.as_chunks_mut().0.iter_mut().zip(words) {
            *dst = word.to_be_bytes();
        }
        Some(out)
    }

    fn ext_len(&self) -> usize {
        match (self.playout_delay_ext_id, self.twcc_ext_id) {
            (None, None) => 0,
            (Some(_), Some(_)) => 12,
            _ => 8,
        }
    }

    /// Fills `dst`, which is [`Self::header_len`] long.
    fn write_header(&self, dst: &mut [u8], marker: bool, rtp_ts: u32) {
        let (rtp, ext) = dst.split_at_mut(RTP_HDR_LEN);
        rtp[0] = if ext.is_empty() { 0x80 } else { 0x90 };
        rtp[1] = u8::from(marker) << 7 | (self.pt & 0x7F);
        rtp[2..4].copy_from_slice(&self.seq.to_be_bytes());
        rtp[4..8].copy_from_slice(&rtp_ts.to_be_bytes());
        rtp[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        if ext.is_empty() {
            return;
        }

        // RFC 8285 one-byte headers: id, length - 1, value.
        ext.fill(0);
        let words = (ext.len() / 4 - 1) as u8;
        ext[..4].copy_from_slice(&[0xBE, 0xDE, 0, words]);
        let mut body = &mut ext[4..];
        if let Some(id) = self.playout_delay_ext_id {
            body[0] = id << 4 | 2;
            body[1..4].copy_from_slice(&self.playout_delay.to_be_bytes()[1..]);
            body = &mut body[4..];
        }
        if let Some(id) = self.twcc_ext_id {
            body[0] = id << 4 | 1;
        }
    }

    fn emit(
        &mut self,
        payload: &[&[u8]],
        marker: bool,
        rtp_ts: u32,
        sink: &mut impl PacketSink,
    ) -> Result<(), PacketizeError> {
        let hdr_len = self.header_len();
        let payload_len: usize = payload.iter().map(|part| part.len()).sum();
        let len = hdr_len + payload_len;
        let packet = sink
            .acquire()
            .and_then(|buf| buf.get_mut(..len))
            .ok_or(PacketizeError)?;
        let (header, mut rest) = packet.split_at_mut(hdr_len);
        self.write_header(header, marker, rtp_ts);
        self.seq = self.seq.wrapping_add(1);
        for part in payload {
            let (dst, tail) = rest.split_at_mut(part.len());
            dst.copy_from_slice(part);
            rest = tail;
        }
        sink.commit(len)?;
        self.packets_sent = self.packets_sent.wrapping_add(1);
        self.octets_sent = self.octets_sent.wrapping_add(payload_len as u32);
        self.last_rtp_ts = rtp_ts;
        Ok(())
    }

    fn can_aggregate(&self, codec: VideoCodec, sets: &[&[u8]]) -> bool {
        let hdr = nal_header_len(codec);
        let len = hdr + sets.iter().map(|set| 2 + set.len()).sum::<usize>();
        !sets.is_empty()
            && len <= self.effective_max_payload()
            && sets.iter().all(|set| set.len() >= hdr)
    }

    /// Sends the parameter sets in one STAP-A or AP if they fit, else one by one.
    fn emit_param_sets(
        &mut self,
        frame: &VideoFrame<'_>,
        sink: &mut impl PacketSink,
    ) -> Result<usize, PacketizeError> {
        let sets = param_sets(frame);
        let rtp_ts = frame.rtp_timestamp_90khz;
        if !self.can_aggregate(frame.codec, &sets) {
            for set in &sets {
                self.emit(&[set], false, rtp_ts, sink)?;
            }
            return Ok(sets.len());
        }

        let header = aggregate_header(frame.codec, &sets);
        let sizes: Vec<_> = sets
            .iter()
            .map(|set| (set.len() as u16).to_be_bytes())
            .collect();
        let mut parts = vec![&header[..nal_header_len(frame.codec)]];
        for (size, set) in sizes.iter().zip(&sets) {
            parts.extend([&size[..], set]);
        }
        self.emit(&parts, false, rtp_ts, sink)?;
        Ok(1)
    }

    /// Sends one NAL unit, in fragments (FU-A or FU) if it does not fit in a packet.
    fn emit_nal(
        &mut self,
        frame: &VideoFrame<'_>,
        nal: &[u8],
        is_last: bool,
        sink: &mut impl PacketSink,
    ) -> Result<usize, PacketizeError> {
        let rtp_ts = frame.rtp_timestamp_90khz;
        let (prefix, fu_type, body) = match (frame.codec, nal) {
            _ if nal.len() <= self.effective_max_payload() => {
                self.emit(&[nal], is_last, rtp_ts, sink)?;
                return Ok(1);
            }
            (VideoCodec::H264, [h, body @ ..]) => ([h & 0xE0 | 28, 0], h & 0x1F, body),
            (VideoCodec::H265, [h0, h1, body @ ..]) => {
                ([h0 & 0x81 | 49 << 1, *h1], h0 >> 1 & 0x3F, body)
            }
            _ => return Err(PacketizeError),
        };

        let prefix = &prefix[..nal_header_len(frame.codec)];
        let chunks = body.chunks(self.max_fragment(frame.codec));
        let count = chunks.len();
        for (i, chunk) in chunks.enumerate() {
            let is_end = i + 1 == count;
            let fu_hdr = u8::from(i == 0) << 7 | u8::from(is_end) << 6 | fu_type;
            self.emit(&[prefix, &[fu_hdr], chunk], is_last && is_end, rtp_ts, sink)?;
        }
        Ok(count)
    }

    fn max_fragment(&self, codec: VideoCodec) -> usize {
        self.effective_max_payload() - nal_header_len(codec) - 1
    }

    fn nal_packet_count(&self, codec: VideoCodec, nal_len: usize) -> u64 {
        if nal_len <= self.effective_max_payload() {
            1
        } else {
            (nal_len - nal_header_len(codec)).div_ceil(self.max_fragment(codec)) as u64
        }
    }
}

fn one_byte_ext_id(id: u8) -> Option<u8> {
    (1..=14).contains(&id).then_some(id)
}

fn nal_header_len(codec: VideoCodec) -> usize {
    match codec {
        VideoCodec::H264 => 1,
        VideoCodec::H265 => 2,
    }
}

/// The parameter sets to send ahead of a keyframe: all that the codec needs, or none.
fn param_sets<'a>(frame: &VideoFrame<'a>) -> Vec<&'a [u8]> {
    if !frame.is_keyframe {
        return Vec::new();
    }
    let sets = match frame.codec {
        VideoCodec::H264 => vec![frame.sps, frame.pps],
        VideoCodec::H265 => vec![frame.vps, frame.sps, frame.pps],
    };
    if sets.iter().any(|set| set.is_empty()) {
        return Vec::new();
    }
    sets
}

/// The payload header of a STAP-A (first byte only) or an AP, for sets at least as long as it.
fn aggregate_header(codec: VideoCodec, sets: &[&[u8]]) -> [u8; 2] {
    match codec {
        VideoCodec::H264 => {
            let nri = sets.iter().map(|set| set[0] & 0x60).max().unwrap_or(0);
            [nri | 24, 0]
        }
        VideoCodec::H265 => {
            let f_bit = sets.iter().fold(0, |bits, set| bits | set[0]) & 0x80;
            let tid = sets.iter().map(|set| set[1] & 0x07).min().unwrap_or(0);
            [f_bit | 48 << 1, tid.max(1)]
        }
    }
}

/// The NAL units of an access unit. Stops at the first malformed length.
pub struct NalUnits<'a> {
    rest: &'a [u8],
    is_avcc: bool,
}

impl<'a> NalUnits<'a> {
    pub fn new(data: &'a [u8], is_avcc: bool) -> Self {
        Self {
            rest: data,
            is_avcc,
        }
    }

    fn next_avcc(&mut self) -> Option<&'a [u8]> {
        let (len, rest) = self.rest.split_first_chunk()?;
        let len = u32::from_be_bytes(*len) as usize;
        let (nal, rest) = rest.split_at_checked(len).unwrap_or_default();
        self.rest = rest;
        (!nal.is_empty()).then_some(nal)
    }

    fn next_annex_b(&mut self) -> Option<&'a [u8]> {
        loop {
            let (start, code_len) = find_start_code(self.rest)?;
            let nal = &self.rest[start + code_len..];
            let end = find_start_code(nal).map_or(nal.len(), |(at, _)| at);
            let (nal, rest) = nal.split_at(end);
            self.rest = rest;
            if !nal.is_empty() {
                return Some(nal);
            }
        }
    }
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.is_avcc {
            self.next_avcc()
        } else {
            self.next_annex_b()
        }
    }
}

/// The position and length of the first `00 00 01` or `00 00 00 01`.
fn find_start_code(data: &[u8]) -> Option<(usize, usize)> {
    (0..data.len()).find_map(|at| match data[at..] {
        [0, 0, 0, 1, ..] => Some((at, 4)),
        [0, 0, 1, ..] => Some((at, 3)),
        _ => None,
    })
}

/// How to resend a packet on the RTX stream.
#[derive(Debug, Clone, Copy)]
pub struct Rtx {
    pub pt: u8,
    pub ssrc: u32,
    pub seq: u16,
    /// Where `twcc_seq` goes; below 16 means that the packet has no such extension.
    pub twcc_offset: u8,
    pub twcc_seq: u16,
}

impl Rtx {
    /// Writes the RTX packet for `original`, an unencrypted RTP packet with a header of `hdr_len`
    /// bytes. Returns its length, or `None` if `original` is malformed or `out` is too small.
    pub fn build(&self, original: &[u8], hdr_len: usize, out: &mut [u8]) -> Option<usize> {
        if hdr_len < RTP_HDR_LEN {
            return None;
        }
        let (header, payload) = original.split_at_checked(hdr_len)?;
        let len = original.len() + 2;
        let (out_header, rest) = out.get_mut(..len)?.split_at_mut(hdr_len);
        let (original_seq, out_payload) = rest.split_at_mut(2);

        out_header.copy_from_slice(header);
        out_header[1] = header[1] & 0x80 | self.pt & 0x7F;
        out_header[2..4].copy_from_slice(&self.seq.to_be_bytes());
        out_header[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        let twcc = usize::from(self.twcc_offset);
        if twcc >= RTP_HDR_LEN + 4
            && let Some(dst) = out_header.get_mut(twcc..twcc + 2)
        {
            dst.copy_from_slice(&self.twcc_seq.to_be_bytes());
        }
        original_seq.copy_from_slice(&header[2..4]);
        out_payload.copy_from_slice(payload);
        Some(len)
    }
}

/// What a compound RTCP packet asked for or reported.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RtcpEvents<'a> {
    pub got_rr: bool,
    pub got_pli: bool,
    pub got_fir: bool,
    pub got_nack: bool,
    /// 0 if no receiver report gave one.
    pub rtt_ms: f64,
    /// At most 256.
    pub nack_seqs: Vec<u16>,
    /// The last transport-wide feedback packet, header included.
    pub twcc: Option<&'a [u8]>,
}

/// Reads a decrypted compound RTCP packet up to the first malformed part. `last_fir_seq` carries
/// the last FIR sequence number between calls, because a FIR is repeated until it is answered.
pub fn parse_rtcp<'a>(
    packet: &'a [u8],
    local_ssrc: u32,
    now_us_unix: u64,
    last_fir_seq: &mut Option<u8>,
) -> RtcpEvents<'a> {
    const RECEIVER_REPORT: u8 = 201;
    const TRANSPORT_FEEDBACK: u8 = 205;
    const PAYLOAD_FEEDBACK: u8 = 206;

    let local_ssrc = &local_ssrc.to_be_bytes();
    let mut events = RtcpEvents::default();
    let (mut words, _) = packet.as_chunks::<4>();
    while let Some(&[first, packet_type, len_hi, len_lo]) = words.first() {
        let len = usize::from(u16::from_be_bytes([len_hi, len_lo])) + 1;
        let Some((packet, rest)) = words.split_at_checked(len) else {
            break;
        };
        if first >> 6 != 2 {
            break;
        }
        words = rest;

        match (packet_type, first & 0x1F, packet) {
            (RECEIVER_REPORT, count, [_, _, blocks @ ..]) => {
                events.got_rr = true;
                for [ssrc, .., lsr, dlsr] in blocks.as_chunks::<6>().0.iter().take(count.into()) {
                    if ssrc == local_ssrc
                        && let Some(rtt_ms) = round_trip_ms(*lsr, *dlsr, now_us_unix)
                    {
                        events.rtt_ms = rtt_ms;
                    }
                }
            }
            (TRANSPORT_FEEDBACK, 1, [_, _, ssrc, entries @ ..])
                if ssrc == local_ssrc && !entries.is_empty() =>
            {
                events.got_nack = true;
                let seqs = entries.iter().flat_map(|entry| nacked_seqs(*entry));
                let room = MAX_NACK_SEQS - events.nack_seqs.len();
                events.nack_seqs.extend(seqs.take(room));
            }
            (TRANSPORT_FEEDBACK, 15, [_, _, _, _, _, ..]) => {
                events.twcc = Some(packet.as_flattened());
            }
            (PAYLOAD_FEEDBACK, 1, [_, _, ssrc, ..]) if ssrc == local_ssrc => {
                events.got_pli = true;
            }
            (PAYLOAD_FEEDBACK, 4, [_, _, _, entries @ ..]) => {
                for [ssrc, [seq, ..]] in entries.as_chunks::<2>().0 {
                    if ssrc == local_ssrc && *last_fir_seq != Some(*seq) {
                        events.got_fir = true;
                        *last_fir_seq = Some(*seq);
                    }
                }
            }
            _ => {}
        }
    }
    events
}

/// The packet id of a generic NACK entry, then those in its bitmask.
fn nacked_seqs([pid_hi, pid_lo, mask_hi, mask_lo]: [u8; 4]) -> impl Iterator<Item = u16> {
    let pid = u16::from_be_bytes([pid_hi, pid_lo]);
    let mask = u16::from_be_bytes([mask_hi, mask_lo]);
    let following = (0..16).filter(move |bit| mask >> bit & 1 == 1);
    std::iter::once(pid).chain(following.map(move |bit| pid.wrapping_add(bit + 1)))
}

fn round_trip_ms(lsr: [u8; 4], dlsr: [u8; 4], now_us_unix: u64) -> Option<f64> {
    let lsr = u32::from_be_bytes(lsr);
    if lsr == 0 {
        return None;
    }
    let (sec, usec) = ntp_time(now_us_unix);
    let now = (sec as u32) << 16 | ((usec << 16) / 1_000_000) as u32;
    let rtt = now.wrapping_sub(lsr).wrapping_sub(u32::from_be_bytes(dlsr));
    (rtt < 0x8000_0000).then(|| f64::from(rtt) / 65536.0 * 1000.0)
}

/// Seconds since 1900, and microseconds.
fn ntp_time(us_unix: u64) -> (u64, u64) {
    (
        us_unix / 1_000_000 + NTP_UNIX_EPOCH_DELTA,
        us_unix % 1_000_000,
    )
}
