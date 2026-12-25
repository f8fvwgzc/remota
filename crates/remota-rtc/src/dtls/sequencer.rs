//! Hands the peer's handshake messages to `dimpl` whole and in turn. `dimpl` queues whatever comes
//! first and does not let go of it, so a single forged fragment would block everything behind it.
//! Here a whole message takes the place of anything that came before, as in Mbed TLS.

use std::collections::BTreeMap;

use super::fragment::{
    Fragment, HANDSHAKE, MESSAGE_HEADER_LEN, MessageHeader, Partial, RecordHeader, split_record,
};

/// Longest message that is kept or reassembled, which is also Mbed TLS's limit.
const MAX_BODY_LEN: usize = 16_384 - MESSAGE_HEADER_LEN;
/// How far ahead of its turn a message is kept, which is as far as `dimpl` looks.
const MAX_AHEAD: u16 = 8;

#[derive(Default)]
pub struct Sequencer {
    /// The number of the message whose turn it is.
    next: u16,
    early: BTreeMap<u16, Partial>,
}

impl Sequencer {
    /// Returns the records to process in place of `datagram`, each as a datagram of its own.
    pub fn push(&mut self, datagram: &[u8]) -> Vec<Vec<u8>> {
        let mut out = vec![];
        let mut datagram = datagram;
        while let Some((record, payload, rest)) = split_record(datagram) {
            if is_plain_handshake(record) {
                self.push_messages(record, payload, &mut out);
            } else {
                out.push([record, payload].concat());
            }
            datagram = rest;
        }
        // Last, so that what this datagram says goes before what an earlier one said.
        while let Some(message) = self.take_whole() {
            out.push(message);
        }
        out
    }

    fn push_messages(
        &mut self,
        record: &RecordHeader,
        mut messages: &[u8],
        out: &mut Vec<Vec<u8>>,
    ) {
        while let Some((header, body)) = messages.split_first_chunk() {
            let fragment = Fragment::parse(header);
            let Some((bytes, rest)) = body.split_at_checked(fragment.len) else {
                return;
            };
            if !fragment.fits(MAX_BODY_LEN) {
                return;
            }
            let seq = fragment.message_seq;
            if seq < self.next {
                // Sent again, which `dimpl` answers with its own last flight.
                out.push(record_with(record, header, bytes));
            } else if seq == self.next && fragment.is_whole() {
                self.advance();
                out.push(record_with(record, header, bytes));
            } else if seq - self.next <= MAX_AHEAD {
                self.keep(record, &fragment, bytes);
                if seq == self.next {
                    out.extend(self.take_whole());
                }
            }
            messages = rest;
        }
    }

    fn keep(&mut self, record: &RecordHeader, fragment: &Fragment, bytes: &[u8]) {
        match self.early.get_mut(&fragment.message_seq) {
            Some(early) if early.is_whole() => {}
            Some(early) if early.has(fragment) && !fragment.is_whole() => {
                early.add(record, fragment, bytes);
            }
            _ => {
                let mut early = Partial::new(fragment);
                early.add(record, fragment, bytes);
                self.early.insert(fragment.message_seq, early);
            }
        }
    }

    fn take_whole(&mut self) -> Option<Vec<u8>> {
        if !self.early.get(&self.next)?.is_whole() {
            return None;
        }
        self.advance().map(Partial::into_record)
    }

    /// Goes on to the next message and returns what was kept of this one.
    fn advance(&mut self) -> Option<Partial> {
        let kept = self.early.remove(&self.next);
        self.next = self.next.wrapping_add(1);
        kept
    }
}

/// An unencrypted handshake record of a version that `dimpl` accepts.
fn is_plain_handshake(record: &RecordHeader) -> bool {
    matches!(record, [HANDSHAKE, 0xFE, 0xFF | 0xFD, 0, 0, ..])
}

/// `record`, but with this fragment as all of its payload.
fn record_with(record: &RecordHeader, header: &MessageHeader, bytes: &[u8]) -> Vec<u8> {
    let [.., high, low] = (header.len() + bytes.len()).to_be_bytes();
    [&record[..11], &[high, low], header, bytes].concat()
}
