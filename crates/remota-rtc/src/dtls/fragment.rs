//! Unencrypted handshake records, and messages that arrive in pieces.

pub const RECORD_HEADER_LEN: usize = 13;
pub const MESSAGE_HEADER_LEN: usize = 12;
pub const HANDSHAKE: u8 = 22;

pub type RecordHeader = [u8; RECORD_HEADER_LEN];
pub type MessageHeader = [u8; MESSAGE_HEADER_LEN];

/// The first record's header, its payload, and the rest of the datagram.
pub fn split_record(data: &[u8]) -> Option<(&RecordHeader, &[u8], &[u8])> {
    let (header, rest) = data.split_first_chunk::<RECORD_HEADER_LEN>()?;
    let len = usize::from(u16::from_be_bytes([header[11], header[12]]));
    let (payload, rest) = rest.split_at_checked(len)?;
    Some((header, payload, rest))
}

/// What a message header says about the fragment behind it.
pub struct Fragment {
    pub kind: u8,
    pub message_seq: u16,
    pub total: usize,
    pub offset: usize,
    pub len: usize,
}

impl Fragment {
    pub fn parse(header: &MessageHeader) -> Self {
        let u24 = |at: usize| {
            usize::from(header[at]) << 16
                | usize::from(header[at + 1]) << 8
                | usize::from(header[at + 2])
        };
        Self {
            kind: header[0],
            message_seq: u16::from_be_bytes([header[4], header[5]]),
            total: u24(1),
            offset: u24(6),
            len: u24(9),
        }
    }

    pub fn is_whole(&self) -> bool {
        self.offset == 0 && self.len == self.total
    }

    /// Whether it lies within its message, and the message within `max_len`.
    pub fn fits(&self, max_len: usize) -> bool {
        self.total <= max_len && self.offset + self.len <= self.total
    }
}

/// A message of which some bytes may still be missing.
pub struct Partial {
    kind: u8,
    message_seq: u16,
    version: [u8; 2],
    /// The lowest record sequence number among the fragments.
    record_seq: [u8; 6],
    body: Vec<u8>,
    received: Vec<bool>,
    missing: usize,
}

impl Partial {
    /// A message like the one `fragment` belongs to, with nothing received yet.
    pub fn new(fragment: &Fragment) -> Self {
        Self {
            kind: fragment.kind,
            message_seq: fragment.message_seq,
            version: [0; 2],
            record_seq: [0xFF; 6],
            body: vec![0; fragment.total],
            received: vec![false; fragment.total],
            missing: fragment.total,
        }
    }

    pub fn has(&self, fragment: &Fragment) -> bool {
        (self.kind, self.message_seq, self.body.len())
            == (fragment.kind, fragment.message_seq, fragment.total)
    }

    /// Stores a fragment that [fits](Fragment::fits) this message.
    pub fn add(&mut self, record: &RecordHeader, fragment: &Fragment, bytes: &[u8]) {
        let mut record_seq = [0; 6];
        record_seq.copy_from_slice(&record[5..11]);
        self.record_seq = self.record_seq.min(record_seq);
        self.version = [record[1], record[2]];

        let range = fragment.offset..fragment.offset + fragment.len;
        self.body[range.clone()].copy_from_slice(bytes);
        for received in &mut self.received[range] {
            self.missing -= usize::from(!*received);
            *received = true;
        }
    }

    pub fn is_whole(&self) -> bool {
        self.missing == 0
    }

    /// The message as one record. Its length has to fit a record's.
    pub fn into_record(self) -> Vec<u8> {
        let [_, body_len @ ..] = (self.body.len() as u32).to_be_bytes();
        let [.., high, low] = (MESSAGE_HEADER_LEN + self.body.len()).to_be_bytes();

        let mut out = Vec::with_capacity(RECORD_HEADER_LEN + MESSAGE_HEADER_LEN + self.body.len());
        out.push(HANDSHAKE);
        out.extend(self.version);
        out.extend([0, 0]);
        out.extend(self.record_seq);
        out.extend([high, low]);
        out.push(self.kind);
        out.extend(body_len);
        out.extend(self.message_seq.to_be_bytes());
        out.extend([0; 3]);
        out.extend(body_len);
        out.extend(self.body);
        out
    }
}
