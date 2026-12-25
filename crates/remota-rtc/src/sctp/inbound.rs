//! Incoming DATA: reordering, reassembly, SACKs, abandoned messages (RFC 3758) and DCEP.

use super::wire::{self, BEGIN, END, MAX_STREAMS, UNORDERED, be16, be32, tsn_gt, tsn_le};
use super::{Association, Event, State};
use crate::DATACHANNEL_MAX_MESSAGE;

/// How far ahead of the acknowledged TSN a chunk may arrive.
const OOO_SLOTS: u32 = 128;
/// Largest payload kept while it waits for earlier ones.
const OOO_MAX_PAYLOAD: usize = 1200;
const SACK_DELAY_MS: u64 = 20;
/// SACK at once after this many chunks.
const SACK_EVERY: u32 = 2;
const MAX_GAPS: usize = 32;
const MAX_DUPLICATES: usize = 8;
/// The receive window never closes further than this.
const MIN_RWND: u32 = 65_536;
const MAX_LABEL: usize = 127;

#[derive(Debug)]
pub(super) struct DataChunk {
    pub stream_id: u16,
    pub ssn: u16,
    pub ppid: u32,
    pub flags: u8,
    pub data: Vec<u8>,
}

impl DataChunk {
    fn is_ordered(&self) -> bool {
        self.flags & UNORDERED == 0
    }

    fn is_whole_message(&self) -> bool {
        self.flags & BEGIN != 0 && self.flags & END != 0
    }
}

/// A chunk that arrived ahead of a missing one.
pub(super) struct Slot {
    pub tsn: u32,
    /// `None` once it was delivered.
    pub chunk: Option<DataChunk>,
}

pub(super) struct Inbound {
    /// Every chunk up to this one arrived.
    pub cum_tsn: u32,
    pub slots: [Option<Slot>; OOO_SLOTS as usize],
    /// The next ordered message of each stream.
    pub next_ssn: [u16; MAX_STREAMS as usize],
    /// The fragments so far of the message being received.
    pub partial: Option<DataChunk>,
    pub duplicates: Vec<u32>,
    pub unacked_chunks: u32,
    pub sack_at: Option<u64>,
}

impl Inbound {
    pub fn new() -> Self {
        Self {
            cum_tsn: 0,
            slots: [const { None }; OOO_SLOTS as usize],
            next_ssn: [0; MAX_STREAMS as usize],
            partial: None,
            duplicates: Vec::new(),
            unacked_chunks: 0,
            sack_at: None,
        }
    }

    fn slot(&mut self, tsn: u32) -> &mut Option<Slot> {
        &mut self.slots[(tsn % OOO_SLOTS) as usize]
    }

    fn holds(&self, tsn: u32) -> bool {
        self.slots[(tsn % OOO_SLOTS) as usize]
            .as_ref()
            .is_some_and(|slot| slot.tsn == tsn)
    }

    fn take(&mut self, tsn: u32) -> Option<Slot> {
        self.slot(tsn).take_if(|slot| slot.tsn == tsn)
    }

    fn note_duplicate(&mut self, tsn: u32) {
        if self.duplicates.len() < MAX_DUPLICATES {
            self.duplicates.push(tsn);
        }
    }

    /// Whether `ssn` is what an ordered stream delivers next.
    fn is_next(&self, stream_id: u16, ssn: u16) -> bool {
        self.next_ssn.get(usize::from(stream_id)) == Some(&ssn)
    }

    fn finish_ssn(&mut self, stream_id: u16, ssn: u16) {
        let current = &mut self.next_ssn[usize::from(stream_id % MAX_STREAMS)];
        let next = ssn.wrapping_add(1);
        if (next.wrapping_sub(*current) as i16) > 0 {
            *current = next;
        }
    }

    /// Adds a fragment and returns the message when it completes it. A fragment that does not
    /// belong to the message in progress discards both.
    fn reassemble(&mut self, fragment: DataChunk) -> Option<DataChunk> {
        let partial = self.partial.take();
        let mut message = if fragment.flags & BEGIN != 0 {
            DataChunk {
                data: Vec::new(),
                ..fragment
            }
        } else {
            partial.filter(|message| {
                message.stream_id == fragment.stream_id
                    && (!fragment.is_ordered() || message.ssn == fragment.ssn)
            })?
        };
        if message.data.len() + fragment.data.len() > DATACHANNEL_MAX_MESSAGE {
            return None;
        }
        message.data.extend_from_slice(&fragment.data);
        message.flags = fragment.flags;
        if fragment.flags & END != 0 {
            return Some(message);
        }
        self.partial = Some(message);
        None
    }

    /// Ranges of chunks held beyond the acknowledged one, as offsets from it.
    fn gaps(&self) -> Vec<(u16, u16)> {
        let mut gaps: Vec<(u16, u16)> = Vec::new();
        for offset in 1..OOO_SLOTS as u16 {
            if !self.holds(self.cum_tsn.wrapping_add(offset.into())) {
                continue;
            }
            if let Some((_, last)) = gaps.last_mut()
                && *last + 1 == offset
            {
                *last = offset;
            } else if gaps.len() < MAX_GAPS {
                gaps.push((offset, offset));
            } else {
                break;
            }
        }
        gaps
    }

    fn advertised_window(&self) -> u32 {
        let held = self.partial.as_ref().map_or(0, |m| m.data.len()) as u32;
        wire::DEFAULT_RWND.saturating_sub(held).max(MIN_RWND)
    }
}

impl Association {
    pub(super) fn send_sack(&mut self) {
        if self.state != State::Established {
            return;
        }
        let gaps = self.rx.gaps();
        let duplicates = std::mem::take(&mut self.rx.duplicates);
        self.rx.unacked_chunks = 0;
        self.rx.sack_at = None;

        let mut blocks = Vec::with_capacity(4 * (gaps.len() + duplicates.len()));
        for (first, last) in &gaps {
            blocks.extend_from_slice(&first.to_be_bytes());
            blocks.extend_from_slice(&last.to_be_bytes());
        }
        for tsn in &duplicates {
            blocks.extend_from_slice(&tsn.to_be_bytes());
        }
        let chunk = wire::chunk(
            wire::SACK,
            0,
            &[
                &self.rx.cum_tsn.to_be_bytes(),
                &self.rx.advertised_window().to_be_bytes(),
                &(gaps.len() as u16).to_be_bytes(),
                &(duplicates.len() as u16).to_be_bytes(),
                &blocks,
            ],
        );
        self.send(self.peer_vtag, &chunk);
    }

    pub(super) fn handle_data(&mut self, flags: u8, body: &[u8], now_ms: u64) {
        if self.state != State::Established {
            return;
        }
        let (Some(tsn), Some(stream_id), Some(ssn), Some(ppid), Some(payload)) = (
            be32(body, 0),
            be16(body, 4),
            be16(body, 6),
            be32(body, 8),
            body.get(12..),
        ) else {
            return;
        };
        if tsn_le(tsn, self.rx.cum_tsn) {
            self.rx.note_duplicate(tsn);
            self.send_sack();
            return;
        }
        let chunk = DataChunk {
            stream_id,
            ssn,
            ppid,
            flags,
            data: payload.to_vec(),
        };
        match tsn.wrapping_sub(self.rx.cum_tsn) {
            1 => {
                self.receive_next(chunk, now_ms);
                self.schedule_sack(now_ms);
            }
            ahead => {
                if ahead < OOO_SLOTS {
                    self.receive_early(tsn, chunk, now_ms);
                }
                // At once, so that the peer can retransmit what is missing.
                self.send_sack();
            }
        }
    }

    fn schedule_sack(&mut self, now_ms: u64) {
        self.rx.unacked_chunks += 1;
        if self.rx.unacked_chunks >= SACK_EVERY {
            self.send_sack();
        } else {
            self.rx.sack_at.get_or_insert(now_ms + SACK_DELAY_MS);
        }
    }

    /// Takes the chunk right after the acknowledged one.
    fn receive_next(&mut self, chunk: DataChunk, now_ms: u64) {
        self.rx.cum_tsn = self.rx.cum_tsn.wrapping_add(1);
        let ordered_stream = chunk.is_ordered().then_some(chunk.stream_id);
        self.deliver(chunk, now_ms);
        self.advance(now_ms);
        if let Some(stream_id) = ordered_stream {
            self.release_stream(stream_id, now_ms);
        }
    }

    /// Takes a chunk that is ahead of a missing one. A whole message is delivered at once when
    /// nothing before it on its own stream is missing.
    fn receive_early(&mut self, tsn: u32, chunk: DataChunk, now_ms: u64) {
        if self.rx.holds(tsn) {
            self.rx.note_duplicate(tsn);
            return;
        }
        let ordered = chunk.is_ordered();
        let deliverable = chunk.is_whole_message()
            && (!ordered
                || (self.rx.partial.is_none() && self.rx.is_next(chunk.stream_id, chunk.ssn)));
        if deliverable {
            *self.rx.slot(tsn) = Some(Slot { tsn, chunk: None });
            if ordered {
                self.rx.finish_ssn(chunk.stream_id, chunk.ssn);
            }
            let stream_id = chunk.stream_id;
            self.dispatch(stream_id, chunk.ppid, chunk.data, now_ms);
            if ordered {
                self.release_stream(stream_id, now_ms);
            }
        } else if chunk.data.len() <= OOO_MAX_PAYLOAD {
            *self.rx.slot(tsn) = Some(Slot {
                tsn,
                chunk: Some(chunk),
            });
        }
    }

    /// Delivers a chunk whose predecessors all arrived or were abandoned.
    fn deliver(&mut self, chunk: DataChunk, now_ms: u64) {
        let message = if chunk.is_whole_message() {
            Some(chunk)
        } else {
            self.rx.reassemble(chunk)
        };
        if let Some(message) = message {
            if message.is_ordered() {
                self.rx.finish_ssn(message.stream_id, message.ssn);
            }
            self.dispatch(message.stream_id, message.ppid, message.data, now_ms);
        }
    }

    /// Moves the acknowledged TSN over the chunks that are already here.
    fn advance(&mut self, now_ms: u64) {
        let mut released_streams = 0u64;
        loop {
            let tsn = self.rx.cum_tsn.wrapping_add(1);
            let Some(slot) = self.rx.take(tsn) else {
                break;
            };
            self.rx.cum_tsn = tsn;
            if let Some(chunk) = slot.chunk {
                if chunk.is_ordered() && chunk.stream_id < MAX_STREAMS {
                    released_streams |= 1 << chunk.stream_id;
                }
                self.deliver(chunk, now_ms);
            }
        }
        for stream_id in (0..MAX_STREAMS).filter(|id| released_streams & (1 << id) != 0) {
            self.release_stream(stream_id, now_ms);
        }
    }

    /// Delivers the whole messages of an ordered stream that only wait for other streams.
    fn release_stream(&mut self, stream_id: u16, now_ms: u64) {
        if self.rx.partial.is_some() {
            return;
        }
        loop {
            let mut progressed = false;
            for offset in 1..OOO_SLOTS {
                let tsn = self.rx.cum_tsn.wrapping_add(offset);
                let Some(&expected) = self.rx.next_ssn.get(usize::from(stream_id)) else {
                    return;
                };
                let Some(chunk) = self
                    .rx
                    .slot(tsn)
                    .as_mut()
                    .filter(|slot| slot.tsn == tsn)
                    .and_then(|slot| {
                        slot.chunk.take_if(|c| {
                            c.is_whole_message()
                                && c.is_ordered()
                                && c.stream_id == stream_id
                                && c.ssn == expected
                        })
                    })
                else {
                    continue;
                };
                self.rx.finish_ssn(stream_id, expected);
                self.dispatch(stream_id, chunk.ppid, chunk.data, now_ms);
                progressed = true;
            }
            if !progressed {
                return;
            }
        }
    }

    /// Skips what the peer gave up sending, after delivering what did arrive of it.
    pub(super) fn handle_forward_tsn(&mut self, body: &[u8], now_ms: u64) {
        if self.state != State::Established {
            return;
        }
        let Some((new_cum_tsn, streams)) = body.split_first_chunk() else {
            return;
        };
        let new_cum_tsn = u32::from_be_bytes(*new_cum_tsn);
        if tsn_gt(new_cum_tsn, self.rx.cum_tsn) {
            self.rx.partial = None;
            let skipped = new_cum_tsn.wrapping_sub(self.rx.cum_tsn);
            for offset in 1..=skipped.min(OOO_SLOTS - 1) {
                match self.rx.take(self.rx.cum_tsn.wrapping_add(offset)) {
                    Some(Slot { chunk: None, .. }) => {}
                    Some(Slot {
                        chunk: Some(chunk), ..
                    }) => self.deliver(chunk, now_ms),
                    None => self.rx.partial = None,
                }
            }
            if skipped >= OOO_SLOTS {
                self.rx.partial = None;
            }
            self.rx.cum_tsn = new_cum_tsn;
            for &[id_hi, id_lo, ssn_hi, ssn_lo] in streams.as_chunks().0 {
                self.rx.finish_ssn(
                    u16::from_be_bytes([id_hi, id_lo]),
                    u16::from_be_bytes([ssn_hi, ssn_lo]),
                );
            }
            self.advance(now_ms);
        }
        self.send_sack();
    }

    fn dispatch(&mut self, stream_id: u16, ppid: u32, data: Vec<u8>, now_ms: u64) {
        let data = match ppid {
            wire::PPID_DCEP => return self.handle_dcep(stream_id, &data, now_ms),
            wire::PPID_STRING | wire::PPID_BINARY => data,
            wire::PPID_STRING_EMPTY | wire::PPID_BINARY_EMPTY => Vec::new(),
            _ => return,
        };
        self.events.push_back(Event::Message {
            stream_id,
            ppid,
            data,
        });
    }

    fn handle_dcep(&mut self, stream_id: u16, message: &[u8], now_ms: u64) {
        if let Some(label) = open_label(message) {
            // Mouse moves arrive on a lossy channel of their own, which is never answered on.
            if label != b"mouse" {
                self.channel.open(stream_id, label == b"input");
            }
            // With no room for it, the peer goes on without the acknowledgement.
            let _ = self.send_message(stream_id, wire::PPID_DCEP, &[wire::DCEP_ACK], now_ms);
            self.events.push_back(Event::Open {
                stream_id,
                label: String::from_utf8_lossy(label).into_owned(),
            });
        } else if message.first() == Some(&wire::DCEP_ACK) {
            self.channel.open(stream_id, false);
        }
    }
}

/// The label of a DATA_CHANNEL_OPEN, up to its first NUL.
fn open_label(message: &[u8]) -> Option<&[u8]> {
    let (header, rest) = message.split_first_chunk::<12>()?;
    let label_len = usize::from(be16(header, 8)?);
    let protocol_len = usize::from(be16(header, 10)?);
    if header[0] != wire::DCEP_OPEN || label_len + protocol_len > rest.len() {
        return None;
    }
    let label = rest.get(..label_len.min(MAX_LABEL))?;
    label.split(|byte| *byte == 0).next()
}
