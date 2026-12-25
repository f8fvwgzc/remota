//! Outgoing DATA: fragmentation, the congestion and receive windows, and retransmission.

use std::collections::VecDeque;

use super::channel::{SendError, chunk_count};
use super::wire::{self, MAX_CHUNK_PAYLOAD, MAX_STREAMS, be16, be32, tsn_le, tsn_lt};
use super::{Association, RTO_MIN_MS, State};
use crate::DATACHANNEL_MAX_MESSAGE;

/// Most chunks kept until the peer acknowledges them, sent or not.
const TX_WINDOW: usize = 512;
const INITIAL_CWND: u32 = 65_536;
const MIN_CWND: u32 = 4 * MAX_CHUNK_PAYLOAD as u32;
/// Most chunks retransmitted by one timeout, and by one SACK.
const TIMEOUT_BURST: usize = 16;
const FAST_RETRANSMIT_BURST: usize = 8;
/// How many SACKs must report a chunk missing before it is sent again.
const FAST_RETRANSMIT_MISSES: u8 = 3;

pub(super) struct TxChunk {
    pub tsn: u32,
    pub stream_id: u16,
    pub ssn: u16,
    pub ppid: u32,
    pub flags: u8,
    pub data: Vec<u8>,
    /// Acknowledged by the last SACK's gap blocks. The peer may still take it back.
    pub acked: bool,
    pub misses: u8,
}

impl TxChunk {
    fn len(&self) -> u32 {
        self.data.len() as u32
    }

    fn encode(&self) -> Vec<u8> {
        wire::chunk(
            wire::DATA,
            self.flags,
            &[
                &self.tsn.to_be_bytes(),
                &self.stream_id.to_be_bytes(),
                &self.ssn.to_be_bytes(),
                &self.ppid.to_be_bytes(),
                &self.data,
            ],
        )
    }
}

pub(super) struct Outbound {
    pub next_tsn: u32,
    pub next_ssn: [u16; MAX_STREAMS as usize],
    /// The first `in_flight` chunks were sent, the others wait for window space.
    pub chunks: VecDeque<TxChunk>,
    pub in_flight: usize,
    /// Payload bytes sent and not acknowledged.
    pub flight_bytes: u32,
    pub peer_rwnd: u32,
    pub cwnd: u32,
    pub ssthresh: u32,
    /// When to retransmit.
    pub t3: Option<u64>,
}

impl Outbound {
    pub fn new(init_tsn: u32) -> Self {
        Self {
            next_tsn: init_tsn,
            next_ssn: [0; MAX_STREAMS as usize],
            chunks: VecDeque::new(),
            in_flight: 0,
            flight_bytes: 0,
            peer_rwnd: wire::DEFAULT_RWND,
            cwnd: INITIAL_CWND,
            ssthresh: wire::DEFAULT_RWND,
            t3: None,
        }
    }

    fn free_chunks(&self) -> usize {
        TX_WINDOW - self.chunks.len()
    }

    fn sent(&mut self) -> impl Iterator<Item = &mut TxChunk> {
        self.chunks.iter_mut().take(self.in_flight)
    }

    /// Whether the windows let `chunk` go out now. One chunk may always be in flight, which also
    /// probes a closed receive window.
    fn admits(&self, chunk: &TxChunk) -> bool {
        self.flight_bytes == 0
            || (self.peer_rwnd != 0
                && self.flight_bytes + chunk.len() <= self.cwnd.min(self.peer_rwnd))
    }

    /// Drops the chunks up to `cum_tsn` and returns how many, and how many bytes were newly
    /// acknowledged.
    fn acknowledge_through(&mut self, cum_tsn: u32) -> (usize, u32) {
        let (mut count, mut newly_acked) = (0, 0);
        while self.in_flight > 0
            && let Some(chunk) = self.chunks.pop_front_if(|c| tsn_le(c.tsn, cum_tsn))
        {
            self.in_flight -= 1;
            count += 1;
            if !chunk.acked {
                newly_acked += chunk.len();
            }
        }
        self.flight_bytes -= newly_acked;
        (count, newly_acked)
    }

    /// Applies the gap blocks, which replace those of the SACK before (RFC 9260, section 6.2).
    /// Returns how many bytes were newly acknowledged, and whether the peer took any back.
    fn apply_gaps(&mut self, gaps: &[(u32, u32)]) -> (u32, bool) {
        let (mut newly_acked, mut taken_back) = (0, 0);
        for chunk in self.sent() {
            let acked = gaps
                .iter()
                .any(|&(first, last)| tsn_le(first, chunk.tsn) && tsn_le(chunk.tsn, last));
            match (chunk.acked, acked) {
                (false, true) => newly_acked += chunk.len(),
                (true, false) => taken_back += chunk.len(),
                _ => {}
            }
            chunk.acked = acked;
        }
        self.flight_bytes = self.flight_bytes - newly_acked + taken_back;
        (newly_acked, taken_back > 0)
    }

    /// The chunks that SACKs have now reported missing often enough.
    fn fast_retransmits(&mut self, highest_acked: u32) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for chunk in self.sent() {
            if out.len() == FAST_RETRANSMIT_BURST {
                break;
            }
            if !chunk.acked && tsn_lt(chunk.tsn, highest_acked) {
                chunk.misses = chunk.misses.wrapping_add(1);
                if chunk.misses == FAST_RETRANSMIT_MISSES {
                    out.push(chunk.encode());
                }
            }
        }
        out
    }

    fn grow_cwnd(&mut self, newly_acked: u32) {
        if newly_acked > 0 {
            self.cwnd += if self.cwnd < self.ssthresh {
                newly_acked
            } else {
                MAX_CHUNK_PAYLOAD as u32
            };
            self.cwnd = self.cwnd.min(wire::DEFAULT_RWND);
        }
    }
}

/// The gap blocks of a SACK as inclusive TSN ranges. `None` when the SACK is cut short.
fn parse_gaps(body: &[u8], cum_tsn: u32) -> Option<Vec<(u32, u32)>> {
    let count = usize::from(be16(body, 8)?);
    let (blocks, _) = body.get(12..12 + count * 4)?.as_chunks();
    Some(
        blocks
            .iter()
            .map(|&[a, b, c, d]| (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])))
            .filter(|&(first, last)| first != 0 && last >= first)
            .map(|(first, last)| {
                (
                    cum_tsn.wrapping_add(first.into()),
                    cum_tsn.wrapping_add(last.into()),
                )
            })
            .collect(),
    )
}

impl Association {
    /// Sends a message on any stream, past the [`DataChannel`](super::DataChannel) queue. This is
    /// how channels are opened and acknowledged.
    pub fn send_message(
        &mut self,
        stream_id: u16,
        ppid: u32,
        data: &[u8],
        now_ms: u64,
    ) -> Result<(), SendError> {
        if self.state != State::Established {
            return Err(SendError::NotOpen);
        }
        if data.len() > DATACHANNEL_MAX_MESSAGE {
            return Err(SendError::TooLong);
        }
        if chunk_count(data.len()) > self.tx.free_chunks() {
            return Err(SendError::QueueFull);
        }
        self.enqueue_chunks(stream_id, ppid, data);
        self.flush(now_ms);
        Ok(())
    }

    fn enqueue_chunks(&mut self, stream_id: u16, ppid: u32, data: &[u8]) {
        let (ppid, data) = match (ppid, data) {
            // RFC 8831, section 6.6: an empty message is one zero byte with its own PPID.
            (wire::PPID_STRING, []) => (wire::PPID_STRING_EMPTY, &[0][..]),
            (wire::PPID_BINARY, []) => (wire::PPID_BINARY_EMPTY, &[0][..]),
            (ppid, []) => (ppid, &[0][..]),
            message => message,
        };
        let next_ssn = &mut self.tx.next_ssn[usize::from(stream_id % MAX_STREAMS)];
        let ssn = *next_ssn;
        *next_ssn = ssn.wrapping_add(1);

        let last = chunk_count(data.len()) - 1;
        for (i, fragment) in data.chunks(MAX_CHUNK_PAYLOAD).enumerate() {
            let begin = if i == 0 { wire::BEGIN } else { 0 };
            let end = if i == last { wire::END } else { 0 };
            self.tx.chunks.push_back(TxChunk {
                tsn: self.tx.next_tsn,
                stream_id,
                ssn,
                ppid,
                flags: begin | end,
                data: fragment.to_vec(),
                acked: false,
                misses: 0,
            });
            self.tx.next_tsn = self.tx.next_tsn.wrapping_add(1);
        }
    }

    /// Moves waiting [`DataChannel`](super::DataChannel) messages into the transmit window.
    pub(super) fn drain_queue(&mut self, now_ms: u64) {
        if self.state != State::Established {
            return;
        }
        while let Some(message) = self.channel.pop(self.tx.free_chunks()) {
            self.enqueue_chunks(message.stream_id, message.ppid, &message.data);
            self.flush(now_ms);
        }
    }

    /// Sends as many waiting chunks as the windows and the transport allow.
    pub(super) fn flush(&mut self, now_ms: u64) {
        if self.state != State::Established {
            return;
        }
        while let Some(chunk) = self.tx.chunks.get(self.tx.in_flight)
            && self.tx.admits(chunk)
        {
            let (len, encoded) = (chunk.len(), chunk.encode());
            if !self.send(self.peer_vtag, &encoded) {
                break;
            }
            self.tx.in_flight += 1;
            self.tx.flight_bytes += len;
            self.tx.t3.get_or_insert(now_ms + self.rto_ms);
        }
    }

    pub(super) fn retransmit_timeout(&mut self, now_ms: u64) {
        if self.state != State::Established {
            return;
        }
        if self.tx.in_flight == 0 {
            self.tx.t3 = None;
            return;
        }
        self.tx.ssthresh = (self.tx.cwnd / 2).max(MIN_CWND);
        self.tx.cwnd = MIN_CWND;
        let mut burst = Vec::new();
        for chunk in self.tx.sent().filter(|c| !c.acked).take(TIMEOUT_BURST) {
            chunk.misses = 0;
            burst.push(chunk.encode());
        }
        self.send_all(&burst);
        self.back_off();
        self.tx.t3 = Some(now_ms + self.rto_ms);
    }

    pub(super) fn handle_sack(&mut self, body: &[u8], now_ms: u64) {
        if self.state != State::Established {
            return;
        }
        let (Some(cum_tsn), Some(rwnd)) = (be32(body, 0), be32(body, 4)) else {
            return;
        };
        let Some(gaps) = parse_gaps(body, cum_tsn) else {
            return;
        };
        // A SACK from before the last one.
        if self.tx.in_flight > 0
            && let Some(oldest) = self.tx.chunks.front()
            && tsn_lt(cum_tsn, oldest.tsn.wrapping_sub(1))
        {
            return;
        }
        self.tx.peer_rwnd = rwnd;

        let (advanced, cum_acked) = self.tx.acknowledge_through(cum_tsn);
        let (gap_acked, taken_back) = self.tx.apply_gaps(&gaps);
        if taken_back {
            self.tx.t3.get_or_insert(now_ms + self.rto_ms);
        }

        let highest_acked =
            gaps.iter().fold(
                cum_tsn,
                |highest, &(_, last)| {
                    if tsn_lt(highest, last) { last } else { highest }
                },
            );
        let missing = self.tx.fast_retransmits(highest_acked);
        self.send_all(&missing);

        self.tx.grow_cwnd(cum_acked + gap_acked);
        if self.tx.in_flight == 0 {
            self.tx.t3 = None;
            self.rto_ms = RTO_MIN_MS;
        } else if advanced > 0 {
            self.rto_ms = RTO_MIN_MS;
            self.tx.t3 = Some(now_ms + self.rto_ms);
        }

        self.drain_queue(now_ms);
        self.flush(now_ms);
    }

    /// Sends chunks again. One that the transport refuses waits for the next retransmission.
    fn send_all(&mut self, chunks: &[Vec<u8>]) {
        for chunk in chunks {
            self.send(self.peer_vtag, chunk);
        }
    }
}
