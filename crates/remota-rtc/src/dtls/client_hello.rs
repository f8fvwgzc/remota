//! Reassembly of a fragmented ClientHello. Browsers that offer post-quantum key shares exceed
//! the MTU, and may cut a retransmission differently from the first attempt.

use super::fragment::{
    Fragment, HANDSHAKE, MESSAGE_HEADER_LEN, Partial, RecordHeader, split_record,
};

/// Longest ClientHello body that is reassembled.
const MAX_BODY_LEN: usize = 8192;
const CLIENT_HELLO: u8 = 1;

#[derive(Debug, PartialEq, Eq)]
pub enum Reassembly {
    /// Not a ClientHello fragment; process the datagram as it is.
    NotAFragment,
    /// Kept, or malformed and ignored. There is nothing to process yet.
    Consumed,
    /// One record holding the whole ClientHello, to process in place of the datagram.
    Complete(Vec<u8>),
}

#[derive(Default)]
pub struct Reassembler {
    partial: Option<Partial>,
}

impl Reassembler {
    pub fn push(&mut self, datagram: &[u8]) -> Reassembly {
        let mut result = Reassembly::NotAFragment;
        let mut datagram = datagram;
        while let Some((record, mut messages, rest)) = split_handshake_record(datagram) {
            while let Some((header, body)) = messages.split_first_chunk() {
                let fragment = Fragment::parse(header);
                if fragment.kind != CLIENT_HELLO || fragment.is_whole() {
                    return result;
                }
                result = Reassembly::Consumed;
                let Some((bytes, rest)) = body.split_at_checked(fragment.len) else {
                    return result;
                };
                if fragment.total == 0 || !fragment.fits(MAX_BODY_LEN) {
                    return result;
                }
                if let Some(whole) = self.add(record, &fragment, bytes) {
                    return Reassembly::Complete(whole);
                }
                messages = rest;
            }
            datagram = rest;
        }
        result
    }

    /// Stores one fragment and returns the whole record once nothing is missing.
    fn add(&mut self, record: &RecordHeader, fragment: &Fragment, bytes: &[u8]) -> Option<Vec<u8>> {
        let partial = match &mut self.partial {
            Some(partial) if partial.has(fragment) => partial,
            other => other.insert(Partial::new(fragment)),
        };
        partial.add(record, fragment, bytes);
        self.partial
            .take_if(|partial| partial.is_whole())
            .map(Partial::into_record)
    }
}

/// Like [`split_record`], provided the record is an unencrypted handshake record.
fn split_handshake_record(data: &[u8]) -> Option<(&RecordHeader, &[u8], &[u8])> {
    split_record(data).filter(|(header, payload, _)| {
        header[0] == HANDSHAKE && header[3..5] == [0, 0] && payload.len() >= MESSAGE_HEADER_LEN
    })
}
