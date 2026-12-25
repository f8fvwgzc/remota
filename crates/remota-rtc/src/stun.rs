//! STUN as ICE uses it: telling packet kinds apart, and building and authenticating binding
//! requests and responses.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use crate::crypto::{hmac_sha1, hmac_sha256};

const HEADER_LEN: usize = 20;
const MAGIC_COOKIE: u32 = 0x2112_A442;
const FINGERPRINT_XOR: u32 = 0x5354_554E;
/// Longest message whose integrity is checked.
const MAX_SIGNED_LEN: usize = 1500;
/// Longest `<ufrag>:<ufrag>`; RFC 8839 allows 256 characters each.
const MAX_USERNAME: usize = 519;
/// Priority of a peer-reflexive candidate (type preference 110).
const REQUEST_PRIORITY: u32 = 0x6E00_01FF;

const BINDING_REQUEST: u16 = 0x0001;
const BINDING_RESPONSE: u16 = 0x0101;
const BINDING_ERROR_RESPONSE: u16 = 0x0111;

const ATTR_USERNAME: u16 = 0x0006;
const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
const ATTR_ERROR_CODE: u16 = 0x0009;
const ATTR_MESSAGE_INTEGRITY_SHA256: u16 = 0x001C;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_PRIORITY: u16 = 0x0024;
const ATTR_USE_CANDIDATE: u16 = 0x0025;
const ATTR_FINGERPRINT: u16 = 0x8028;
const ATTR_ICE_CONTROLLED: u16 = 0x8029;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketKind {
    Stun,
    Dtls,
    Rtp,
    Rtcp,
    Unknown,
}

/// Tells apart the protocols sharing the socket (RFC 7983, and RFC 5761 section 4 for RTCP).
pub fn classify_packet(packet: &[u8]) -> PacketKind {
    match packet {
        [0..=3, _, ..] => PacketKind::Stun,
        [20..=63, _, ..] => PacketKind::Dtls,
        [128..=191, 192..=223, ..] => PacketKind::Rtcp,
        [128..=191, _, ..] => PacketKind::Rtp,
        _ => PacketKind::Unknown,
    }
}

/// Whether `ip` is in Tailscale's ranges: 100.64.0.0/10 or fd7a:115c:a1e0::/48.
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.octets()[0] == 100 && ip.octets()[1] & 0xC0 == 64,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Whether both name the same peer, counting an IPv4-mapped IPv6 address as IPv4.
pub fn same_address(a: SocketAddr, b: SocketAddr) -> bool {
    let scope = |addr: SocketAddr| match (addr, addr.ip().to_canonical()) {
        (SocketAddr::V6(v6), IpAddr::V6(_)) => v6.scope_id(),
        _ => 0,
    };
    a.port() == b.port() && a.ip().to_canonical() == b.ip().to_canonical() && scope(a) == scope(b)
}

pub type TransactionId = [u8; 12];

/// A binding request that was sent and not answered yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transaction {
    /// Never all zeros.
    pub id: TransactionId,
    pub dest: SocketAddr,
    pub sent_us: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Credentials<'a> {
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub remote_ufrag: &'a str,
    pub remote_pwd: &'a str,
}

/// The HMAC that authenticates a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    Sha1,
    Sha256,
}

impl Integrity {
    fn attribute(self) -> u16 {
        match self {
            Self::Sha1 => ATTR_MESSAGE_INTEGRITY,
            Self::Sha256 => ATTR_MESSAGE_INTEGRITY_SHA256,
        }
    }

    fn digest_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    /// Signs `message` as if the integrity attribute were the last one in it.
    fn digest(self, message: &mut [u8], pwd: &str) -> Vec<u8> {
        set_length(message, 4 + self.digest_len());
        match self {
            Self::Sha1 => hmac_sha1(pwd.as_bytes(), message).to_vec(),
            Self::Sha256 => hmac_sha256(pwd.as_bytes(), message).to_vec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StunMessage {
    /// An authenticated check from the peer, with the response to send back to it.
    BindingRequest {
        use_candidate: bool,
        response: Vec<u8>,
    },
    /// Our request with this index in `expected` was answered.
    BindingResponse { transaction: usize },
    /// Our request with this index was refused; 403 revokes consent (RFC 7675).
    BindingError { transaction: usize, code: u16 },
    /// A well-formed message of a type ICE does not use here. It was not authenticated.
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StunError {
    Malformed,
    WrongUsername,
    BadIntegrity,
    BadFingerprint,
    UnknownTransaction,
}

impl fmt::Display for StunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed STUN message",
            Self::WrongUsername => "STUN username does not match this session",
            Self::BadIntegrity => "STUN message integrity is missing or wrong",
            Self::BadFingerprint => "STUN fingerprint is misplaced or wrong",
            Self::UnknownTransaction => "STUN response matches no request",
        })
    }
}

impl std::error::Error for StunError {}

/// Parses and authenticates one packet that came from `from`.
///
/// `expected` holds the requests still waiting for an answer.
pub fn handle_packet(
    packet: &[u8],
    from: SocketAddr,
    credentials: &Credentials<'_>,
    expected: &[Option<Transaction>],
) -> Result<StunMessage, StunError> {
    let (header, _) = packet
        .split_first_chunk::<HEADER_LEN>()
        .ok_or(StunError::Malformed)?;
    let [t0, t1, l0, l1, c0, c1, c2, c3, id @ ..] = *header;
    let body_len = usize::from(u16::from_be_bytes([l0, l1]));
    if u32::from_be_bytes([c0, c1, c2, c3]) != MAGIC_COOKIE || !body_len.is_multiple_of(4) {
        return Err(StunError::Malformed);
    }
    let message = packet
        .get(..HEADER_LEN + body_len)
        .ok_or(StunError::Malformed)?;
    match u16::from_be_bytes([t0, t1]) {
        BINDING_REQUEST => handle_request(message, &id, from, credentials),
        BINDING_RESPONSE => {
            let transaction = find_transaction(&id, from, credentials, expected)?;
            read_attributes(message, credentials.remote_pwd, |_, _| Ok(()))?;
            Ok(StunMessage::BindingResponse { transaction })
        }
        BINDING_ERROR_RESPONSE => {
            let transaction = find_transaction(&id, from, credentials, expected)?;
            let code = read_error_code(message, credentials.remote_pwd)?;
            Ok(StunMessage::BindingError { transaction, code })
        }
        _ => Ok(StunMessage::Ignored),
    }
}

fn handle_request(
    message: &[u8],
    id: &TransactionId,
    from: SocketAddr,
    credentials: &Credentials<'_>,
) -> Result<StunMessage, StunError> {
    let Credentials {
        local_ufrag,
        local_pwd,
        remote_ufrag,
        ..
    } = *credentials;
    if local_ufrag.is_empty() || local_pwd.is_empty() || remote_ufrag.is_empty() {
        return Err(StunError::Malformed);
    }
    let username = username(local_ufrag, remote_ufrag).ok_or(StunError::Malformed)?;
    let (mut saw_username, mut use_candidate) = (false, false);
    let integrity = read_attributes(message, local_pwd, |kind, value| {
        match kind {
            ATTR_USE_CANDIDATE => use_candidate = true,
            ATTR_USERNAME if constant_time_eq(value, username.as_bytes()) => saw_username = true,
            ATTR_USERNAME => return Err(StunError::WrongUsername),
            _ => {}
        }
        Ok(())
    })?;
    if !saw_username {
        return Err(StunError::BadIntegrity);
    }
    let response =
        build_binding_response(id, from, local_pwd, integrity).ok_or(StunError::Malformed)?;
    Ok(StunMessage::BindingRequest {
        use_candidate,
        response,
    })
}

fn read_error_code(message: &[u8], pwd: &str) -> Result<u16, StunError> {
    let mut code = None;
    read_attributes(message, pwd, |kind, value| {
        if kind == ATTR_ERROR_CODE {
            code = match value {
                [_, _, class, number @ 0..=99, ..] if (3..=6).contains(&(class & 7)) => {
                    Some(u16::from(class & 7) * 100 + u16::from(*number))
                }
                _ => return Err(StunError::Malformed),
            };
        }
        Ok(())
    })?;
    code.ok_or(StunError::Malformed)
}

fn find_transaction(
    id: &TransactionId,
    from: SocketAddr,
    credentials: &Credentials<'_>,
    expected: &[Option<Transaction>],
) -> Result<usize, StunError> {
    let matches = |t: &Transaction| {
        t.id != [0; 12] && constant_time_eq(id, &t.id) && same_address(from, t.dest)
    };
    expected
        .iter()
        .position(|slot| slot.as_ref().is_some_and(matches))
        .filter(|_| !credentials.remote_pwd.is_empty())
        .ok_or(StunError::UnknownTransaction)
}

/// Walks the attributes, checking integrity and fingerprint where they appear. `on_attribute`
/// sees only what the integrity covers: attributes after it can be forged (RFC 8489 section 14.5).
fn read_attributes(
    message: &[u8],
    pwd: &str,
    mut on_attribute: impl FnMut(u16, &[u8]) -> Result<(), StunError>,
) -> Result<Integrity, StunError> {
    let mut auth = Authenticator {
        pwd,
        integrity: None,
        saw_fingerprint: false,
    };
    let mut offset = HEADER_LEN;
    while let Some(&[k0, k1, l0, l1]) = message.get(offset..).and_then(<[u8]>::first_chunk) {
        let kind = u16::from_be_bytes([k0, k1]);
        let len = usize::from(u16::from_be_bytes([l0, l1]));
        let start = offset + 4;
        let value = message
            .get(start..start + len)
            .ok_or(StunError::Malformed)?;
        if !auth.check(&message[..offset], kind, value)? && auth.integrity.is_none() {
            on_attribute(kind, value)?;
        }
        offset = start + len.next_multiple_of(4);
        if offset > message.len() {
            return Err(StunError::Malformed);
        }
    }
    auth.integrity.ok_or(StunError::BadIntegrity)
}

struct Authenticator<'a> {
    pwd: &'a str,
    /// The strongest valid integrity so far.
    integrity: Option<Integrity>,
    saw_fingerprint: bool,
}

impl Authenticator<'_> {
    /// Verifies an integrity or fingerprint attribute that follows `before`. Returns whether it
    /// was one.
    fn check(&mut self, before: &[u8], kind: u16, value: &[u8]) -> Result<bool, StunError> {
        if self.saw_fingerprint {
            return Err(StunError::BadFingerprint);
        }
        let integrity = match kind {
            ATTR_MESSAGE_INTEGRITY if self.integrity.is_some() => {
                return Err(StunError::BadIntegrity);
            }
            ATTR_MESSAGE_INTEGRITY => Integrity::Sha1,
            ATTR_MESSAGE_INTEGRITY_SHA256 if self.integrity == Some(Integrity::Sha256) => {
                return Err(StunError::BadIntegrity);
            }
            ATTR_MESSAGE_INTEGRITY_SHA256 => Integrity::Sha256,
            ATTR_FINGERPRINT => {
                if self.integrity.is_none() || value != fingerprint(before) {
                    return Err(StunError::BadFingerprint);
                }
                self.saw_fingerprint = true;
                return Ok(true);
            }
            _ => return Ok(false),
        };
        if self.pwd.is_empty() || before.len() > MAX_SIGNED_LEN {
            return Err(StunError::BadIntegrity);
        }
        if !constant_time_eq(value, &integrity.digest(&mut before.to_vec(), self.pwd)) {
            return Err(StunError::BadIntegrity);
        }
        self.integrity = Some(integrity);
        Ok(true)
    }
}

/// Builds a success response telling the peer that it appears as `mapped`. `None` if there is
/// no password to sign with.
pub fn build_binding_response(
    id: &TransactionId,
    mapped: SocketAddr,
    local_pwd: &str,
    integrity: Integrity,
) -> Option<Vec<u8>> {
    if local_pwd.is_empty() {
        return None;
    }
    let mut message = new_message(BINDING_RESPONSE, id);
    push_attribute(
        &mut message,
        ATTR_XOR_MAPPED_ADDRESS,
        &xor_mapped_address(mapped, id),
    );
    sign(&mut message, local_pwd, integrity);
    Some(message)
}

/// Builds a connectivity check. `None` if the ICE fragments are too long.
pub fn build_binding_request(
    credentials: &Credentials<'_>,
    tie_breaker: u64,
    id: &TransactionId,
) -> Option<Vec<u8>> {
    let username = username(credentials.remote_ufrag, credentials.local_ufrag)?;
    let mut message = new_message(BINDING_REQUEST, id);
    push_attribute(&mut message, ATTR_USERNAME, username.as_bytes());
    push_attribute(&mut message, ATTR_PRIORITY, &REQUEST_PRIORITY.to_be_bytes());
    push_attribute(
        &mut message,
        ATTR_ICE_CONTROLLED,
        &tie_breaker.to_be_bytes(),
    );
    sign(&mut message, credentials.remote_pwd, Integrity::Sha1);
    Some(message)
}

/// The receiver's fragment comes first.
fn username(receiver: &str, sender: &str) -> Option<String> {
    Some(format!("{receiver}:{sender}")).filter(|name| name.len() <= MAX_USERNAME)
}

fn new_message(kind: u16, id: &TransactionId) -> Vec<u8> {
    let mut message = Vec::with_capacity(128);
    message.extend(kind.to_be_bytes());
    message.extend([0, 0]);
    message.extend(MAGIC_COOKIE.to_be_bytes());
    message.extend(id);
    message
}

fn push_attribute(message: &mut Vec<u8>, kind: u16, value: &[u8]) {
    message.extend(kind.to_be_bytes());
    message.extend((value.len() as u16).to_be_bytes());
    message.extend(value);
    message.resize(message.len().next_multiple_of(4), 0);
}

fn xor_mapped_address(mapped: SocketAddr, id: &TransactionId) -> Vec<u8> {
    let mask: Vec<u8> = MAGIC_COOKIE.to_be_bytes().into_iter().chain(*id).collect();
    let (family, ip) = match mapped.ip().to_canonical() {
        IpAddr::V4(ip) => (1, ip.octets().to_vec()),
        IpAddr::V6(ip) => (2, ip.octets().to_vec()),
    };
    let port = mapped.port().to_be_bytes();
    let mut value = vec![0, family];
    value.extend(port.iter().zip(&mask).map(|(a, b)| a ^ b));
    value.extend(ip.iter().zip(&mask).map(|(a, b)| a ^ b));
    value
}

/// Appends the integrity and fingerprint attributes and sets the final length.
fn sign(message: &mut Vec<u8>, pwd: &str, integrity: Integrity) {
    let digest = integrity.digest(message, pwd);
    push_attribute(message, integrity.attribute(), &digest);
    set_length(message, 8);
    let fingerprint = fingerprint(message);
    push_attribute(message, ATTR_FINGERPRINT, &fingerprint);
}

/// The fingerprint of a message whose header length already counts the fingerprint attribute.
fn fingerprint(before: &[u8]) -> [u8; 4] {
    (crc32fast::hash(before) ^ FINGERPRINT_XOR).to_be_bytes()
}

/// Sets the header's length field, counting `pending` bytes that are still to be added.
fn set_length(message: &mut [u8], pending: usize) {
    let len = message.len() - HEADER_LEN + pending;
    message[2..4].copy_from_slice(&(len as u16).to_be_bytes());
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

#[cfg(test)]
mod tests;
