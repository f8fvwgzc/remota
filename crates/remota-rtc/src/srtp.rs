//! RFC 3711 SRTP and SRTCP for `AES_CM_128_HMAC_SHA1_80`.

use std::fmt;

use aes::Aes128;
use aes::cipher::{InnerIvInit, KeyInit, StreamCipher};
use ctr::{Ctr128BE, CtrCore};
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use sha1::Sha1;
use zeroize::Zeroizing;

const MASTER_KEY_LEN: usize = 16;
const SALT_LEN: usize = 14;
const AUTH_KEY_LEN: usize = 20;
/// Master key followed by master salt.
pub const KEY_SALT_LEN: usize = MASTER_KEY_LEN + SALT_LEN;
/// What [`Srtp::protect_rtp`] adds to a packet.
pub const RTP_TRAILER_LEN: usize = TAG_LEN;
/// What [`Srtp::protect_rtcp`] adds to a packet.
pub const RTCP_TRAILER_LEN: usize = INDEX_LEN + TAG_LEN;

const TAG_LEN: usize = 10;
const INDEX_LEN: usize = 4;
const RTP_HEADER_LEN: usize = 12;
const RTCP_HEADER_LEN: usize = 8;
const MAX_SSRCS: usize = 16;
const REPLAY_WINDOW: u64 = 64;
/// The E bit: this SRTCP packet is encrypted.
const ENCRYPTED: u32 = 0x8000_0000;

const LABEL_RTP: u8 = 0;
const LABEL_RTCP: u8 = 3;

/// The packet was malformed, forged, replayed, or could not be numbered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SrtpError;

impl fmt::Display for SrtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SRTP packet rejected")
    }
}

impl std::error::Error for SrtpError {}

type Result<T> = std::result::Result<T, SrtpError>;

/// Master key and salt for each direction, as DTLS exports them. Wiped on drop.
#[derive(Clone)]
pub struct SrtpKeys {
    pub local: Zeroizing<[u8; KEY_SALT_LEN]>,
    pub remote: Zeroizing<[u8; KEY_SALT_LEN]>,
}

/// Both directions of one SRTP session. Sending and receiving do not block each other.
pub struct Srtp {
    tx: Mutex<Direction<u32>>,
    rx: Mutex<Direction<ReplayWindow>>,
}

impl Srtp {
    pub fn new(keys: &SrtpKeys) -> Self {
        Self {
            tx: Mutex::new(Direction::new(&keys.local)),
            rx: Mutex::new(Direction::new(&keys.remote)),
        }
    }

    /// Encrypts the RTP packet in `buf[..len]` in place and returns its new length. `buf` needs
    /// [`RTP_TRAILER_LEN`] spare bytes. A sequence number is never encrypted twice, because
    /// that would reuse the key stream.
    pub fn protect_rtp(&self, buf: &mut [u8], len: usize) -> Result<usize> {
        let (packet, tag) = split_trailer::<TAG_LEN>(buf, len)?;
        let header = RtpHeader::parse(packet)?;

        let mut tx = self.tx.lock();
        let index = tx.rtp_ssrcs.rtp_index(header.ssrc, header.seq)?;
        tx.rtp.crypt(header.ssrc, index, &mut packet[header.len..]);
        let mac = tx.rtp.mac(packet).chain_update(roc_bytes(index));
        tag.copy_from_slice(&mac.finalize().into_bytes()[..TAG_LEN]);
        tx.rtp_ssrcs.commit(header.ssrc, index);
        Ok(len + RTP_TRAILER_LEN)
    }

    /// Authenticates and decrypts an SRTP packet in place and returns the RTP packet's length.
    /// A rejected packet is left as it was. The engine receives no media.
    #[cfg(any(test, feature = "internals"))]
    pub fn unprotect_rtp(&self, packet: &mut [u8]) -> Result<usize> {
        let (packet, tag) = packet.split_last_chunk_mut::<TAG_LEN>().ok_or(SrtpError)?;
        let header = RtpHeader::parse(packet)?;

        let mut rx = self.rx.lock();
        let index = rx.rtp_ssrcs.rtp_index(header.ssrc, header.seq)?;
        let mac = rx.rtp.mac(packet).chain_update(roc_bytes(index));
        mac.verify_truncated_left(tag).map_err(|_| SrtpError)?;
        rx.rtp.crypt(header.ssrc, index, &mut packet[header.len..]);
        rx.rtp_ssrcs.commit(header.ssrc, index);
        Ok(packet.len())
    }

    /// Encrypts the RTCP packet in `buf[..len]` in place and returns its new length. `buf` needs
    /// [`RTCP_TRAILER_LEN`] spare bytes.
    pub fn protect_rtcp(&self, buf: &mut [u8], len: usize) -> Result<usize> {
        let (packet, trailer) = split_trailer::<RTCP_TRAILER_LEN>(buf, len)?;
        let ssrc = rtcp_ssrc(packet)?;

        let mut tx = self.tx.lock();
        let tx = &mut *tx;
        let next_index = tx.rtcp_ssrcs.entry(ssrc).ok_or(SrtpError)?;
        let index = *next_index;
        if index >= ENCRYPTED {
            return Err(SrtpError);
        }
        *next_index += 1;

        let (index_field, tag) = trailer.split_at_mut(INDEX_LEN);
        tx.rtcp
            .crypt(ssrc, index.into(), &mut packet[RTCP_HEADER_LEN..]);
        index_field.copy_from_slice(&(ENCRYPTED | index).to_be_bytes());
        let mac = tx.rtcp.mac(packet).chain_update(index_field);
        tag.copy_from_slice(&mac.finalize().into_bytes()[..TAG_LEN]);
        Ok(len + RTCP_TRAILER_LEN)
    }

    /// Authenticates and decrypts an SRTCP packet in place and returns the RTCP packet's length.
    /// A rejected packet is left as it was. Unencrypted SRTCP is refused (RFC 8827).
    pub fn unprotect_rtcp(&self, packet: &mut [u8]) -> Result<usize> {
        let (authenticated, tag) = packet.split_last_chunk_mut::<TAG_LEN>().ok_or(SrtpError)?;
        let (_, index_field) = authenticated
            .split_last_chunk::<INDEX_LEN>()
            .ok_or(SrtpError)?;
        let index_field = u32::from_be_bytes(*index_field);
        let len = authenticated.len() - INDEX_LEN;
        let ssrc = rtcp_ssrc(&authenticated[..len])?;
        if index_field & ENCRYPTED == 0 {
            return Err(SrtpError);
        }
        let index = u64::from(index_field & !ENCRYPTED);

        let mut rx = self.rx.lock();
        rx.rtcp_ssrcs.check(ssrc, index)?;
        let mac = rx.rtcp.mac(authenticated);
        mac.verify_truncated_left(tag).map_err(|_| SrtpError)?;
        rx.rtcp
            .crypt(ssrc, index, &mut authenticated[RTCP_HEADER_LEN..len]);
        rx.rtcp_ssrcs.commit(ssrc, index);
        Ok(len)
    }
}

/// Splits `buf` into its `len`-byte packet and the `N` bytes after it.
fn split_trailer<const N: usize>(buf: &mut [u8], len: usize) -> Result<(&mut [u8], &mut [u8; N])> {
    let (packet, rest) = buf.split_at_mut_checked(len).ok_or(SrtpError)?;
    let trailer = rest.first_chunk_mut().ok_or(SrtpError)?;
    Ok((packet, trailer))
}

fn rtcp_ssrc(packet: &[u8]) -> Result<u32> {
    match packet {
        [first, _, _, _, a, b, c, d, ..] if first >> 6 == 2 => {
            Ok(u32::from_be_bytes([*a, *b, *c, *d]))
        }
        _ => Err(SrtpError),
    }
}

struct RtpHeader {
    /// Fixed header, CSRCs and extension: the part that stays readable.
    len: usize,
    seq: u16,
    ssrc: u32,
}

impl RtpHeader {
    fn parse(packet: &[u8]) -> Result<Self> {
        let fixed: &[u8; RTP_HEADER_LEN] = packet.first_chunk().ok_or(SrtpError)?;
        if fixed[0] >> 6 != 2 {
            return Err(SrtpError);
        }
        let mut len = RTP_HEADER_LEN + usize::from(fixed[0] & 0x0F) * 4;
        if fixed[0] & 0x10 != 0 {
            let Some([_, _, hi, lo]) = packet.get(len..len + 4) else {
                return Err(SrtpError);
            };
            len += 4 + usize::from(u16::from_be_bytes([*hi, *lo])) * 4;
        }
        if len > packet.len() {
            return Err(SrtpError);
        }
        Ok(Self {
            len,
            seq: u16::from_be_bytes([fixed[2], fixed[3]]),
            ssrc: u32::from_be_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]),
        })
    }
}

/// The rollover counter that the RTP tag covers after the packet.
fn roc_bytes(index: u64) -> [u8; 4] {
    ((index >> 16) as u32).to_be_bytes()
}

/// One direction's session keys and per-SSRC state. `C` is the SRTCP state: the next index when
/// sending, the replay window when receiving.
struct Direction<C> {
    rtp: SessionKeys,
    rtcp: SessionKeys,
    rtp_ssrcs: Ssrcs<ReplayWindow>,
    rtcp_ssrcs: Ssrcs<C>,
}

impl<C> Direction<C> {
    fn new(master: &[u8; KEY_SALT_LEN]) -> Self {
        Self {
            rtp: SessionKeys::derive(master, LABEL_RTP),
            rtcp: SessionKeys::derive(master, LABEL_RTCP),
            rtp_ssrcs: Ssrcs::new(),
            rtcp_ssrcs: Ssrcs::new(),
        }
    }
}

struct SessionKeys {
    aes: Aes128,
    hmac: Hmac<Sha1>,
    salt: Zeroizing<[u8; SALT_LEN]>,
}

impl SessionKeys {
    /// RFC 3711 §4.3 with a key derivation rate of 0. The labels for the encryption key, the
    /// authentication key and the salt are consecutive.
    fn derive(master: &[u8; KEY_SALT_LEN], first_label: u8) -> Self {
        let (key, salt) = master.split_at(MASTER_KEY_LEN);
        // INFALLIBLE: the split leaves 16 key bytes and 14 salt bytes.
        let prf = Aes128::new_from_slice(key).expect("AES-128 key length");
        let salt: [u8; SALT_LEN] = salt.try_into().expect("SRTP salt length");

        let aes_key = kdf::<MASTER_KEY_LEN>(&prf, &salt, first_label);
        let auth_key = kdf::<AUTH_KEY_LEN>(&prf, &salt, first_label + 1);
        Self {
            aes: Aes128::new(&(*aes_key).into()),
            // INFALLIBLE: HMAC accepts a key of any length.
            hmac: <Hmac<Sha1> as KeyInit>::new_from_slice(&*auth_key).expect("HMAC key length"),
            salt: kdf(&prf, &salt, first_label + 2),
        }
    }

    /// AES-CM (RFC 3711 §4.1.1). Encrypting and decrypting are the same operation.
    fn crypt(&self, ssrc: u32, index: u64, data: &mut [u8]) {
        let mut iv = counter_block(&self.salt);
        xor(&mut iv[4..8], &ssrc.to_be_bytes());
        xor(&mut iv[8..14], &index.to_be_bytes()[2..]);
        key_stream(&self.aes, iv).apply_keystream(data);
    }

    fn mac(&self, data: &[u8]) -> Hmac<Sha1> {
        self.hmac.clone().chain_update(data)
    }
}

fn kdf<const N: usize>(prf: &Aes128, salt: &[u8; SALT_LEN], label: u8) -> Zeroizing<[u8; N]> {
    let mut iv = counter_block(salt);
    iv[7] ^= label;
    let mut out = Zeroizing::new([0; N]);
    key_stream(prf, iv).apply_keystream(&mut *out);
    out
}

/// The salt, shifted to leave the low 16 bits for the block counter.
fn counter_block(salt: &[u8; SALT_LEN]) -> [u8; 16] {
    let mut iv = [0; 16];
    iv[..SALT_LEN].copy_from_slice(salt);
    iv
}

fn key_stream(aes: &Aes128, iv: [u8; 16]) -> Ctr128BE<&Aes128> {
    Ctr128BE::from_core(CtrCore::inner_iv_init(aes, &iv.into()))
}

fn xor(out: &mut [u8], mask: &[u8]) {
    for (o, m) in out.iter_mut().zip(mask) {
        *o ^= m;
    }
}

/// State for at most [`MAX_SSRCS`] senders. Entries are never evicted.
struct Ssrcs<T>(Vec<(u32, T)>);

impl<T> Ssrcs<T> {
    fn new() -> Self {
        Self(Vec::with_capacity(MAX_SSRCS))
    }

    fn get(&mut self, ssrc: u32) -> Option<&mut T> {
        let entry = self.0.iter_mut().find(|(s, _)| *s == ssrc);
        entry.map(|(_, state)| state)
    }

    fn has_room(&self) -> bool {
        self.0.len() < MAX_SSRCS
    }
}

impl Ssrcs<u32> {
    /// The next SRTCP index for `ssrc`, starting at 0, or `None` when the table is full.
    fn entry(&mut self, ssrc: u32) -> Option<&mut u32> {
        if self.get(ssrc).is_none() {
            if !self.has_room() {
                return None;
            }
            self.0.push((ssrc, 0));
        }
        self.get(ssrc)
    }
}

impl Ssrcs<ReplayWindow> {
    /// The 48-bit index of `seq`, if that packet is new.
    fn rtp_index(&mut self, ssrc: u32, seq: u16) -> Result<u64> {
        let roc = match self.get(ssrc) {
            Some(window) => estimate_roc(window.top, seq).ok_or(SrtpError)?,
            None => 0,
        };
        let index = u64::from(roc) << 16 | u64::from(seq);
        self.check(ssrc, index)?;
        Ok(index)
    }

    fn check(&mut self, ssrc: u32, index: u64) -> Result<()> {
        let is_new = match self.get(ssrc) {
            Some(window) => window.accepts(index),
            None => self.has_room(),
        };
        is_new.then_some(()).ok_or(SrtpError)
    }

    /// Records an index that [`Self::check`] accepted. Call it only once the packet is
    /// authenticated, so that a forged one cannot move the window.
    fn commit(&mut self, ssrc: u32, index: u64) {
        match self.get(ssrc) {
            Some(window) => window.record(index),
            None => self.0.push((ssrc, ReplayWindow::new(index))),
        }
    }
}

/// RFC 3711 appendix A: the rollover counter that puts `seq` nearest to `top`.
fn estimate_roc(top: u64, seq: u16) -> Option<u32> {
    let (roc, last) = ((top >> 16) as u32, i32::from(top as u16));
    let seq = i32::from(seq);
    if last < 0x8000 && seq - last > 0x8000 {
        roc.checked_sub(1)
    } else if last - 0x8000 > seq {
        roc.checked_add(1)
    } else {
        Some(roc)
    }
}

struct ReplayWindow {
    /// The highest index seen.
    top: u64,
    /// Bit `k` is set once `top - k` was seen.
    seen: u64,
}

impl ReplayWindow {
    fn new(index: u64) -> Self {
        Self {
            top: index,
            seen: 1,
        }
    }

    fn accepts(&self, index: u64) -> bool {
        match self.top.checked_sub(index) {
            None => true,
            Some(age) => age < REPLAY_WINDOW && self.seen >> age & 1 == 0,
        }
    }

    fn record(&mut self, index: u64) {
        if let Some(age) = self.top.checked_sub(index) {
            self.seen |= 1 << age;
            return;
        }
        let ahead = index - self.top;
        self.seen = if ahead < REPLAY_WINDOW {
            self.seen << ahead | 1
        } else {
            1
        };
        self.top = index;
    }
}

#[cfg(test)]
mod tests;
