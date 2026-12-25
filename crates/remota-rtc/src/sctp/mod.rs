//! SCTP over DTLS (RFC 9260, RFC 8261) carrying WebRTC data channels (RFC 8831, RFC 8832).
//!
//! [`Association`] does no I/O and reads no clock. Give it received packets with
//! [`Association::handle_packet`] and the time with [`Association::tick`]. After every call, send
//! what [`Association::poll_packet`] returns and act on what [`Association::poll_event`] returns.

mod channel;
mod crc32c;
#[cfg(test)]
mod golden;
mod handshake;
mod inbound;
mod outbound;
#[cfg(test)]
mod tests;
mod wire;

use std::collections::VecDeque;

use zeroize::Zeroizing;

pub use channel::{DataChannel, SendError};

use crate::crypto::random_bytes;
use inbound::Inbound;
use outbound::Outbound;

const DEFAULT_PORT: u16 = 5000;
const RTO_MIN_MS: u64 = 200;
const RTO_MAX_MS: u64 = 1000;
/// Largest packet sent in answer to a HEARTBEAT. Larger path MTU probes get no answer.
const HEARTBEAT_ACK_MAX_PACKET: usize = 1120;
/// More than one call can produce from a 1600-byte packet, so it is only reached when the caller
/// stops taking packets.
const MAX_WAITING_PACKETS: usize = 2048;

#[derive(Debug, Clone, Copy, Default)]
pub struct Config {
    /// 0 means 5000, for both ports.
    pub local_port: u16,
    pub remote_port: u16,
    /// Start the handshake (the DTLS client) rather than wait for it.
    pub is_client: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The peer opened a channel. Bytes of its label that are not UTF-8 are replaced.
    Open { stream_id: u16, label: String },
    Message {
        stream_id: u16,
        ppid: u32,
        data: Vec<u8>,
    },
    /// The peer shut the association down or aborted it.
    Closed,
}

/// Why a packet, or the rest of it, was ignored. The association stays usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketError {
    TooShort,
    BadChecksum,
    BadChunkLength,
    /// A wrong verification tag, a bad cookie or a malformed handshake.
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Listen,
    CookieWait,
    CookieEchoed,
    Established,
}

struct Secrets {
    vtag: u32,
    init_tsn: u32,
    cookie: Zeroizing<[u8; 32]>,
}

pub struct Association {
    config: Config,
    state: State,
    local_vtag: u32,
    peer_vtag: u32,
    local_init_tsn: u32,
    cookie_secret: Zeroizing<[u8; 32]>,
    peer_cookie: Vec<u8>,
    /// When to repeat INIT or COOKIE-ECHO.
    t1: Option<u64>,
    /// Doubled by each timeout, shared by T1 and T3.
    rto_ms: u64,
    tx: Outbound,
    rx: Inbound,
    channel: DataChannel,
    writable: bool,
    packets: VecDeque<Vec<u8>>,
    events: VecDeque<Event>,
}

impl Association {
    pub fn new(config: Config) -> crate::Result<Self> {
        let (mut vtag, mut init_tsn) = ([0; 4], [0; 4]);
        let mut cookie = Zeroizing::new([0; 32]);
        random_bytes(&mut vtag)?;
        random_bytes(&mut init_tsn)?;
        random_bytes(&mut *cookie)?;
        Ok(Self::with_secrets(
            config,
            Secrets {
                vtag: match u32::from_ne_bytes(vtag) {
                    0 => 0x5452_4301,
                    vtag => vtag,
                },
                init_tsn: u32::from_ne_bytes(init_tsn),
                cookie,
            },
        ))
    }

    fn with_secrets(mut config: Config, secrets: Secrets) -> Self {
        for port in [&mut config.local_port, &mut config.remote_port] {
            if *port == 0 {
                *port = DEFAULT_PORT;
            }
        }
        Self {
            config,
            state: if config.is_client {
                State::Closed
            } else {
                State::Listen
            },
            local_vtag: secrets.vtag,
            peer_vtag: 0,
            local_init_tsn: secrets.init_tsn,
            cookie_secret: secrets.cookie,
            peer_cookie: Vec::new(),
            t1: None,
            rto_ms: RTO_MIN_MS,
            tx: Outbound::new(secrets.init_tsn),
            rx: Inbound::new(),
            channel: DataChannel::default(),
            writable: true,
            packets: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    /// The handle that other threads send with.
    pub fn channel(&self) -> DataChannel {
        self.channel.clone()
    }

    /// Starts the handshake as the client. Does nothing as the server.
    pub fn start(&mut self, now_ms: u64) {
        if self.config.is_client && self.state == State::Closed {
            self.state = State::CookieWait;
            self.send_init(now_ms);
        }
    }

    /// Takes one packet from the peer. The chunks before a bad one still count.
    pub fn handle_packet(&mut self, packet: &[u8], now_ms: u64) -> Result<(), PacketError> {
        if packet.len() < 16 {
            return Err(PacketError::TooShort);
        }
        let (vtag, mut chunks) = wire::open_packet(packet).ok_or(PacketError::BadChecksum)?;
        while chunks.len() >= 4 {
            let wire::Item {
                kind: [kind, flags],
                value: body,
                rest,
            } = wire::Item::split(chunks).ok_or(PacketError::BadChunkLength)?;
            if kind == wire::ABORT {
                self.close();
                return Ok(());
            }
            self.handle_chunk(kind, flags, vtag, body, now_ms)?;
            chunks = rest.unwrap_or_default();
        }
        Ok(())
    }

    fn handle_chunk(
        &mut self,
        kind: u8,
        flags: u8,
        vtag: u32,
        body: &[u8],
        now_ms: u64,
    ) -> Result<(), PacketError> {
        let tag_matches = vtag == self.local_vtag;
        match kind {
            wire::INIT => return self.handle_init(vtag, body, now_ms),
            wire::SHUTDOWN if tag_matches => self.shut_down(wire::SHUTDOWN_ACK),
            wire::SHUTDOWN_ACK if tag_matches => self.shut_down(wire::SHUTDOWN_COMPLETE),
            wire::INIT_ACK
            | wire::COOKIE_ECHO
            | wire::COOKIE_ACK
            | wire::DATA
            | wire::SACK
            | wire::FORWARD_TSN
            | wire::HEARTBEAT
                if !tag_matches =>
            {
                return Err(PacketError::Rejected);
            }
            wire::INIT_ACK => return self.handle_init_ack(body, now_ms),
            wire::COOKIE_ECHO => return self.handle_cookie_echo(body, now_ms),
            wire::COOKIE_ACK => self.handle_cookie_ack(now_ms),
            wire::DATA => self.handle_data(flags, body, now_ms),
            wire::SACK => self.handle_sack(body, now_ms),
            wire::FORWARD_TSN => self.handle_forward_tsn(body, now_ms),
            wire::HEARTBEAT => self.answer_heartbeat(body),
            _ => {}
        }
        Ok(())
    }

    fn answer_heartbeat(&mut self, body: &[u8]) {
        if 12 + (4 + body.len()).next_multiple_of(4) <= HEARTBEAT_ACK_MAX_PACKET {
            let ack = wire::chunk(wire::HEARTBEAT_ACK, 0, &[body]);
            self.send(self.peer_vtag, &ack);
        }
    }

    fn shut_down(&mut self, answer: u8) {
        self.send(self.peer_vtag, &wire::chunk(answer, 0, &[]));
        self.close();
    }

    fn close(&mut self) {
        if self.state != State::Closed {
            self.state = State::Closed;
            self.events.push_back(Event::Closed);
        }
        self.channel.close();
    }

    /// Runs the timers that are due and sends what is waiting. Call it every few milliseconds, and
    /// at once after a [`DataChannel`] send or when the transport becomes writable again.
    pub fn tick(&mut self, now_ms: u64) {
        if self.t1.is_some_and(|at| now_ms >= at) {
            self.back_off();
            match self.state {
                State::CookieWait => self.send_init(now_ms),
                State::CookieEchoed => self.send_cookie_echo(now_ms),
                _ => self.t1 = None,
            }
        }
        if self.rx.sack_at.is_some_and(|at| now_ms >= at) {
            self.send_sack();
        }
        if self.tx.t3.is_some_and(|at| now_ms >= at) {
            self.retransmit_timeout(now_ms);
        }
        self.drain_queue(now_ms);
        self.flush(now_ms);
    }

    fn back_off(&mut self) {
        self.rto_ms = (self.rto_ms * 2).min(RTO_MAX_MS);
    }

    /// When [`Self::tick`] has something to do next, on the clock passed as `now_ms`.
    #[cfg(test)]
    pub fn next_timeout(&self) -> Option<u64> {
        let established = self.state == State::Established;
        [self.rx.sack_at, self.tx.t3]
            .into_iter()
            .filter(|_| established)
            .chain([self.t1])
            .flatten()
            .min()
    }

    /// Says whether the transport can take packets. While it cannot, nothing new is sent: DATA
    /// waits for the next [`Self::tick`], and answers are dropped for the peer to ask for again.
    pub fn set_writable(&mut self, writable: bool) {
        self.writable = writable;
    }

    /// The next packet for the DTLS transport.
    pub fn poll_packet(&mut self) -> Option<Vec<u8>> {
        self.packets.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// Queues a packet and returns whether there was room for it.
    fn send(&mut self, vtag: u32, chunk: &[u8]) -> bool {
        if !self.writable || self.packets.len() >= MAX_WAITING_PACKETS {
            return false;
        }
        let Config {
            local_port,
            remote_port,
            ..
        } = self.config;
        self.packets
            .push_back(wire::packet(local_port, remote_port, vtag, chunk));
        true
    }
}
