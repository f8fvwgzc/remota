//! The four-way handshake. As the passive side it keeps no state until the peer returns the signed
//! cookie, so a flood of INITs costs nothing but the answers.

use super::wire::{self, be32};
use super::{Association, PacketError, State};
use crate::crypto::hmac_sha256;

const COOKIE_MAGIC: u32 = 0x5452_4331; // "TRC1"
const COOKIE_SIGNED_LEN: usize = 32;
const COOKIE_LEN: usize = COOKIE_SIGNED_LEN + 16;
const COOKIE_MAX_AGE_MS: u64 = 60_000;
/// Longest cookie accepted from a peer.
const PEER_COOKIE_MAX: usize = 512;

/// What a peer says about itself in INIT and INIT-ACK, and what the cookie carries.
struct Peer {
    vtag: u32,
    rwnd: u32,
    init_tsn: u32,
}

impl Peer {
    fn parse(body: &[u8]) -> Result<Self, PacketError> {
        let parse = || {
            Some(Self {
                vtag: be32(body, 0)?,
                rwnd: be32(body, 4)?,
                init_tsn: be32(body, 12)?,
            })
        };
        parse()
            .filter(|peer| peer.vtag != 0)
            .ok_or(PacketError::Rejected)
    }
}

impl Association {
    /// The fixed fields shared by INIT and INIT-ACK.
    fn init_fields(&self) -> [u8; 16] {
        let mut out = [0; 16];
        out[..4].copy_from_slice(&self.local_vtag.to_be_bytes());
        out[4..8].copy_from_slice(&wire::DEFAULT_RWND.to_be_bytes());
        out[8..10].copy_from_slice(&wire::MAX_STREAMS.to_be_bytes());
        out[10..12].copy_from_slice(&wire::MAX_STREAMS.to_be_bytes());
        out[12..].copy_from_slice(&self.local_init_tsn.to_be_bytes());
        out
    }

    pub(super) fn send_init(&mut self, now_ms: u64) {
        let chunk = wire::chunk(
            wire::INIT,
            0,
            &[&self.init_fields(), &forward_tsn_supported()],
        );
        self.send(0, &chunk);
        self.t1 = Some(now_ms + self.rto_ms);
    }

    pub(super) fn send_cookie_echo(&mut self, now_ms: u64) {
        let chunk = wire::chunk(wire::COOKIE_ECHO, 0, &[&self.peer_cookie]);
        self.send(self.peer_vtag, &chunk);
        self.t1 = Some(now_ms + self.rto_ms);
    }

    pub(super) fn handle_init(
        &mut self,
        vtag: u32,
        body: &[u8],
        now_ms: u64,
    ) -> Result<(), PacketError> {
        if vtag != 0 {
            return Err(PacketError::Rejected);
        }
        let peer = Peer::parse(body)?;
        let chunk = wire::chunk(
            wire::INIT_ACK,
            0,
            &[
                &self.init_fields(),
                &wire::PARAM_STATE_COOKIE.to_be_bytes(),
                &(4 + COOKIE_LEN as u16).to_be_bytes(),
                &self.seal_cookie(&peer, now_ms),
                &forward_tsn_supported(),
            ],
        );
        self.send(peer.vtag, &chunk);
        Ok(())
    }

    pub(super) fn handle_init_ack(&mut self, body: &[u8], now_ms: u64) -> Result<(), PacketError> {
        let Some((_, params)) = body.split_at_checked(16) else {
            return Err(PacketError::Rejected);
        };
        if self.state != State::CookieWait {
            return Ok(());
        }
        let peer = Peer::parse(body)?;
        let Some(cookie) = state_cookie(params) else {
            return Ok(());
        };
        if (1..=PEER_COOKIE_MAX).contains(&cookie.len()) {
            self.peer_cookie = cookie.to_vec();
            self.adopt_peer(&peer);
            self.state = State::CookieEchoed;
            self.send_cookie_echo(now_ms);
        }
        Ok(())
    }

    pub(super) fn handle_cookie_echo(
        &mut self,
        body: &[u8],
        now_ms: u64,
    ) -> Result<(), PacketError> {
        if self.state == State::Closed {
            return Err(PacketError::Rejected);
        }
        let peer = self
            .open_cookie(body, now_ms)
            .ok_or(PacketError::Rejected)?;
        if self.state != State::Established {
            self.adopt_peer(&peer);
            self.establish();
        }
        let ack = wire::chunk(wire::COOKIE_ACK, 0, &[]);
        self.send(self.peer_vtag, &ack);
        self.drain_queue(now_ms);
        Ok(())
    }

    pub(super) fn handle_cookie_ack(&mut self, now_ms: u64) {
        if self.state == State::CookieEchoed {
            self.establish();
            self.drain_queue(now_ms);
        }
    }

    fn adopt_peer(&mut self, peer: &Peer) {
        self.peer_vtag = peer.vtag;
        self.rx.cum_tsn = peer.init_tsn.wrapping_sub(1);
        self.tx.peer_rwnd = match peer.rwnd {
            0 => wire::DEFAULT_RWND,
            rwnd => rwnd,
        };
    }

    fn establish(&mut self) {
        self.state = State::Established;
        self.t1 = None;
        self.channel.set_established();
    }

    fn seal_cookie(&self, peer: &Peer, now_ms: u64) -> [u8; COOKIE_LEN] {
        let mut cookie = [0; COOKIE_LEN];
        let (signed, tag) = cookie.split_at_mut(COOKIE_SIGNED_LEN);
        let words = [
            COOKIE_MAGIC,
            self.local_vtag,
            peer.vtag,
            self.local_init_tsn,
            peer.init_tsn,
            peer.rwnd,
            (now_ms >> 32) as u32,
            now_ms as u32,
        ];
        for (out, word) in signed.as_chunks_mut().0.iter_mut().zip(words) {
            *out = word.to_be_bytes();
        }
        tag.copy_from_slice(&self.cookie_tag(signed));
        cookie
    }

    /// The peer described by a cookie that this association signed within the last minute.
    fn open_cookie(&self, body: &[u8], now_ms: u64) -> Option<Peer> {
        let cookie: &[u8; COOKIE_LEN] = body.try_into().ok()?;
        let (signed, tag) = cookie.split_at(COOKIE_SIGNED_LEN);
        if be32(signed, 0)? != COOKIE_MAGIC || be32(signed, 4)? != self.local_vtag {
            return None;
        }
        // Without an early exit, so that timing does not tell how much of a forged tag matches.
        let difference = self
            .cookie_tag(signed)
            .iter()
            .zip(tag)
            .fold(0, |acc, (a, b)| acc | (a ^ b));
        if difference != 0 {
            return None;
        }
        let issued_ms = u64::from(be32(signed, 24)?) << 32 | u64::from(be32(signed, 28)?);
        if now_ms.checked_sub(issued_ms)? > COOKIE_MAX_AGE_MS {
            return None;
        }
        Some(Peer {
            vtag: be32(signed, 8)?,
            init_tsn: be32(signed, 16)?,
            rwnd: be32(signed, 20)?,
        })
    }

    fn cookie_tag(&self, signed: &[u8]) -> [u8; COOKIE_LEN - COOKIE_SIGNED_LEN] {
        let digest = hmac_sha256(&*self.cookie_secret, signed);
        std::array::from_fn(|i| digest[i])
    }
}

/// RFC 3758, section 3.3.1.
fn forward_tsn_supported() -> [u8; 4] {
    let [hi, lo] = wire::PARAM_FORWARD_TSN_SUPPORTED.to_be_bytes();
    [hi, lo, 0, 4]
}

fn state_cookie(mut params: &[u8]) -> Option<&[u8]> {
    loop {
        let param = wire::Item::split(params)?;
        if u16::from_be_bytes(param.kind) == wire::PARAM_STATE_COOKIE {
            return Some(param.value);
        }
        params = param.rest?;
    }
}
