//! SCTP and DCEP constants, chunk and packet framing, and TSN arithmetic.

use super::crc32c::crc32c;

pub const DATA: u8 = 0;
pub const INIT: u8 = 1;
pub const INIT_ACK: u8 = 2;
pub const SACK: u8 = 3;
pub const HEARTBEAT: u8 = 4;
pub const HEARTBEAT_ACK: u8 = 5;
pub const ABORT: u8 = 6;
pub const SHUTDOWN: u8 = 7;
pub const SHUTDOWN_ACK: u8 = 8;
pub const COOKIE_ECHO: u8 = 10;
pub const COOKIE_ACK: u8 = 11;
pub const SHUTDOWN_COMPLETE: u8 = 14;
pub const FORWARD_TSN: u8 = 192;

/// DATA flags: last fragment, first fragment, unordered.
pub const END: u8 = 0x01;
pub const BEGIN: u8 = 0x02;
pub const UNORDERED: u8 = 0x04;

/// Payload protocol identifiers (RFC 8831).
pub const PPID_DCEP: u32 = 50;
pub const PPID_STRING: u32 = 51;
pub const PPID_BINARY: u32 = 53;
pub const PPID_STRING_EMPTY: u32 = 56;
pub const PPID_BINARY_EMPTY: u32 = 57;

/// Message types of the channel establishment protocol (RFC 8832).
pub const DCEP_ACK: u8 = 0x02;
pub const DCEP_OPEN: u8 = 0x03;

pub const PARAM_STATE_COOKIE: u16 = 0x0007;
pub const PARAM_FORWARD_TSN_SUPPORTED: u16 = 0xC000;

pub const MAX_CHUNK_PAYLOAD: usize = 1024;
pub const MAX_STREAMS: u16 = 64;
pub const DEFAULT_RWND: u32 = 262_144;

const HEADER_LEN: usize = 12;

pub fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

pub fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// Serial number order (RFC 1982), which survives wraparound. Two numbers exactly half the range
/// apart are both less than each other.
pub fn tsn_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

pub fn tsn_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

pub fn tsn_gt(a: u32, b: u32) -> bool {
    !tsn_le(a, b)
}

/// A chunk or a parameter: a type, a length and a value, padded to four bytes.
pub struct Item<'a> {
    /// A parameter's type, or a chunk's type and flags.
    pub kind: [u8; 2],
    pub value: &'a [u8],
    /// What follows the padding. `None` when that is cut short, which ends the list.
    pub rest: Option<&'a [u8]>,
}

impl<'a> Item<'a> {
    /// Splits the first item off `bytes`. `None` when its length is wrong.
    pub fn split(bytes: &'a [u8]) -> Option<Self> {
        let &[a, b, len_hi, len_lo] = bytes.first_chunk()?;
        let len = usize::from(u16::from_be_bytes([len_hi, len_lo]));
        Some(Self {
            kind: [a, b],
            value: bytes.get(4..len)?,
            rest: bytes.get(len.next_multiple_of(4)..),
        })
    }
}

/// A chunk whose body is `parts`, padded to four bytes.
pub fn chunk(kind: u8, flags: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len = 4 + parts.iter().map(|part| part.len()).sum::<usize>();
    let mut out = Vec::with_capacity(len.next_multiple_of(4));
    out.extend_from_slice(&[kind, flags]);
    out.extend_from_slice(&(len as u16).to_be_bytes());
    for part in parts {
        out.extend_from_slice(part);
    }
    out.resize(len.next_multiple_of(4), 0);
    out
}

pub fn packet(local_port: u16, remote_port: u16, vtag: u32, chunk: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + chunk.len());
    out.extend_from_slice(&local_port.to_be_bytes());
    out.extend_from_slice(&remote_port.to_be_bytes());
    out.extend_from_slice(&vtag.to_be_bytes());
    let crc = crc32c(&[&out, &[0; 4], chunk]);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(chunk);
    out
}

/// Checks the checksum and returns the verification tag and the chunks. `None` when it is wrong.
pub fn open_packet(packet: &[u8]) -> Option<(u32, &[u8])> {
    let (header, chunks) = packet.split_first_chunk::<HEADER_LEN>()?;
    let (covered, crc) = header.split_first_chunk::<8>()?;
    if crc32c(&[covered, &[0; 4], chunks]).to_le_bytes() != crc {
        return None;
    }
    Some((be32(covered, 4)?, chunks))
}
