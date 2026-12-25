//! Finding the peer: connectivity checks, which address to send to, and the peer's consent to
//! receive (RFC 8445, RFC 7675).

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;

use super::os::Os;
use super::session::{SecureChannel, Session};
use crate::stun::{
    self, Credentials, StunMessage, Transaction, TransactionId, is_tailscale_ip, same_address,
};

const MAX_TRANSACTIONS: usize = 128;
const MAX_PENDING: usize = 8;
const CONSENT_LOST: u16 = 403;
const CONSENT_MS: u64 = 30_000;

const CHECK_INTERVAL_SEARCHING_MS: u64 = 50;
const CHECK_INTERVAL_VERIFYING_MS: u64 = 250;
const CHECK_INTERVAL_MS: u64 = 5000;

/// How the two sides prove themselves in connectivity checks.
#[derive(Debug, Clone)]
pub struct Identity {
    pub local_ufrag: String,
    pub local_pwd: String,
    pub remote_ufrag: String,
    pub remote_pwd: String,
    pub tie_breaker: u64,
}

impl Identity {
    fn credentials(&self) -> Credentials<'_> {
        Credentials {
            local_ufrag: &self.local_ufrag,
            local_pwd: &self.local_pwd,
            remote_ufrag: &self.remote_ufrag,
            remote_pwd: &self.remote_pwd,
        }
    }
}

/// An address the peer nominated while another one was in use.
#[derive(Debug, Clone, Copy)]
struct Pending {
    addr: SocketAddr,
    /// It answered a check of ours, so the peer really is there.
    verified: bool,
}

pub struct Ice {
    identity: Identity,
    candidates: Vec<SocketAddr>,
    transactions: Box<[Option<Transaction>; MAX_TRANSACTIONS]>,
    next_transaction: usize,
    /// Where everything is sent.
    pub active: Option<SocketAddr>,
    nominated: bool,
    pending: Vec<Pending>,
    /// DTLS has arrived from the active address, which settles the choice until connected.
    pub heard_dtls: bool,
    pub last_consent_ms: Option<u64>,
}

impl Ice {
    pub fn new(identity: Identity, candidates: Vec<SocketAddr>) -> Self {
        Self {
            identity,
            candidates,
            transactions: Box::new([None; MAX_TRANSACTIONS]),
            next_transaction: 0,
            active: None,
            nominated: false,
            pending: Vec::new(),
            heard_dtls: false,
            last_consent_ms: None,
        }
    }

    pub fn is_active(&self, addr: SocketAddr) -> bool {
        self.active.is_some_and(|active| same_address(active, addr))
    }

    fn find_pending(&self, addr: SocketAddr) -> Option<usize> {
        self.pending.iter().position(|p| same_address(p.addr, addr))
    }

    pub fn verified(&self) -> impl Iterator<Item = SocketAddr> {
        self.pending.iter().filter(|p| p.verified).map(|p| p.addr)
    }

    fn unverified(&self) -> impl Iterator<Item = SocketAddr> {
        self.pending.iter().filter(|p| !p.verified).map(|p| p.addr)
    }

    pub fn forget_pending(&mut self) {
        self.pending.clear();
    }

    pub fn has_consent(&self, now_ms: u64) -> bool {
        self.last_consent_ms
            .is_none_or(|last| now_ms.saturating_sub(last) <= CONSENT_MS)
    }

    /// In the words of the recorded original.
    #[cfg(test)]
    pub fn describe(&self) -> String {
        let show = |addr: SocketAddr| SocketAddr::new(addr.ip().to_canonical(), addr.port());
        let mut out = match self.active {
            Some(active) => show(active).to_string(),
            None => "-".into(),
        };
        out += &format!(
            " {},{},{}",
            u8::from(self.nominated),
            u8::from(self.heard_dtls),
            self.last_consent_ms.unwrap_or(0)
        );
        for p in &self.pending {
            out += &format!(" {}/{}", show(p.addr), u8::from(p.verified));
        }
        out
    }

    pub fn check_interval_ms(&self, is_connected: bool) -> u64 {
        if !is_connected {
            CHECK_INTERVAL_SEARCHING_MS
        } else if self.unverified().next().is_some() {
            CHECK_INTERVAL_VERIFYING_MS
        } else {
            CHECK_INTERVAL_MS
        }
    }
}

/// How `addr` looks to a socket of the given kind, or `None` if it cannot be reached with it.
pub fn normalize(addr: SocketAddr, is_dual_stack: bool) -> Option<SocketAddr> {
    match (addr.ip(), is_dual_stack) {
        (IpAddr::V4(ip), true) => Some((ip.to_ipv6_mapped(), addr.port()).into()),
        (IpAddr::V6(ip), false) => Some((ip.to_ipv4_mapped()?, addr.port()).into()),
        _ => Some(addr),
    }
}

impl<O: Os, C: SecureChannel> Session<O, C> {
    pub(super) fn handle_stun(&mut self, packet: &[u8], from: SocketAddr) {
        let message = stun::handle_packet(
            packet,
            from,
            &self.ice.identity.credentials(),
            &*self.ice.transactions,
        );
        match message {
            Ok(StunMessage::BindingRequest {
                use_candidate,
                response,
            }) => {
                // The peer repeats a check whose answer is lost.
                let _ = self.os.send(&response, from);
                self.handle_check(from, use_candidate);
            }
            Ok(StunMessage::BindingResponse { transaction }) => {
                let transaction = self.ice.transactions[transaction].take();
                self.handle_check_answer(from, transaction);
            }
            Ok(StunMessage::BindingError { transaction, code }) => {
                self.ice.transactions[transaction] = None;
                if code == CONSENT_LOST {
                    self.handle_refusal(from);
                }
            }
            Ok(StunMessage::Ignored) | Err(_) => {}
        }
    }

    fn handle_refusal(&mut self, from: SocketAddr) {
        if self.ice.is_active(from) {
            self.disconnect();
            // Drops what is waiting for a peer that is gone.
            self.send_video_packets();
        } else if let Some(i) = self.ice.find_pending(from) {
            self.ice.pending.remove(i);
        }
    }

    /// The peer sent an authenticated check from `from`.
    fn handle_check(&mut self, from: SocketAddr, use_candidate: bool) {
        if self.ice.active.is_none() {
            if self.set_active(from) {
                self.ice.nominated = use_candidate;
                self.ice.forget_pending();
                self.mark_ice_connected(false);
            }
            return;
        }
        if !use_candidate {
            return;
        }
        let is_undecided =
            !self.ice.nominated && !self.ice.heard_dtls && !self.shared.is_connected();
        if self.ice.is_active(from) {
            self.ice.nominated = true;
            if self.shared.is_connected() {
                self.ice.forget_pending();
            }
            self.mark_ice_connected(false);
        } else if is_undecided || !self.shared.is_ice_connected() {
            if self.set_active(from) {
                self.ice.nominated = true;
                self.ice.forget_pending();
                self.mark_ice_connected(true);
            }
        } else if self.add_pending(from) {
            self.send_check(from);
        }
    }

    /// The peer answered `transaction`, a check of ours, from `from`.
    fn handle_check_answer(&mut self, from: SocketAddr, transaction: Option<Transaction>) {
        if self.ice.active.is_none() {
            if self.set_active(from) {
                self.ice.forget_pending();
                self.mark_ice_connected(true);
            }
        } else if let Some(i) = self.ice.find_pending(from) {
            if !self.shared.is_connected() {
                self.ice.pending[i].verified = true;
            } else if self.set_active(from) {
                self.ice.nominated = true;
                self.ice.forget_pending();
                self.ice.last_consent_ms = Some(self.os.now_ms());
            }
        } else if self.ice.is_active(from) {
            self.mark_ice_connected(true);
        }
        if let Some(transaction) = transaction
            && self.ice.is_active(from)
        {
            self.handle_check_rtt(transaction.sent_us);
        }
    }

    /// Uses the round trip of a check until RTCP reports a better one.
    fn handle_check_rtt(&mut self, sent_us: u64) {
        let Some(elapsed_us) = self.os.now_us().checked_sub(sent_us) else {
            return;
        };
        let rtt_ms = match elapsed_us {
            0 => 0.001,
            us => us as f64 / 1000.0,
        };
        if self.path.rtt_ms <= 0.0 {
            self.set_rtt(rtt_ms);
        }
        self.update_playout_delay(rtt_ms);
        if self.shared.is_connected() {
            self.apply_initial_rtt(rtt_ms);
        }
    }

    /// Returns whether `peer` may be used.
    pub(super) fn set_active(&mut self, peer: SocketAddr) -> bool {
        if !self.is_allowed(peer) {
            return false;
        }
        let changed = !self.ice.is_active(peer);
        self.ice.active = Some(peer);
        if changed && !self.shared.is_connected() {
            self.set_rtt(0.0);
        }
        true
    }

    /// Switches to a pending address that proved itself.
    pub(super) fn promote(&mut self, peer: SocketAddr) -> bool {
        let Some(i) = self.ice.find_pending(peer) else {
            return false;
        };
        if !self.ice.pending[i].verified || !self.set_active(peer) {
            return false;
        }
        self.ice.pending.remove(i);
        self.ice.nominated = true;
        self.ice.last_consent_ms = Some(self.os.now_ms());
        true
    }

    /// Returns whether `peer` still has to answer a check.
    fn add_pending(&mut self, peer: SocketAddr) -> bool {
        if !self.is_allowed(peer) {
            return false;
        }
        if let Some(i) = self.ice.find_pending(peer) {
            return !self.ice.pending[i].verified;
        }
        if self.ice.pending.len() >= MAX_PENDING {
            let oldest_unverified = self.ice.pending.iter().position(|p| !p.verified);
            self.ice.pending.remove(oldest_unverified.unwrap_or(0));
        }
        self.ice.pending.push(Pending {
            addr: peer,
            verified: false,
        });
        true
    }

    pub(super) fn is_allowed(&self, peer: SocketAddr) -> bool {
        !self.shared.is_tailscale_only() || is_tailscale_ip(peer.ip())
    }

    fn mark_ice_connected(&mut self, renew_consent: bool) {
        let was_connected = self.shared.ice_connected.swap(true, Ordering::AcqRel);
        if renew_consent || !was_connected {
            self.ice.last_consent_ms = Some(self.os.now_ms());
        }
    }

    pub(super) fn send_checks(&mut self) {
        let targets: Vec<_> = match self.ice.active {
            Some(active) if self.shared.is_ice_connected() => {
                [active].into_iter().chain(self.ice.unverified()).collect()
            }
            _ => self.ice.candidates.clone(),
        };
        for target in targets {
            self.send_check(target);
        }
    }

    fn send_check(&mut self, dest: SocketAddr) {
        if !self.is_allowed(dest) {
            return;
        }
        let mut id = TransactionId::default();
        if let Err(e) = self.os.random(&mut id) {
            log::warn!("connectivity check not sent: {e}");
            return;
        }
        if id == TransactionId::default() {
            id[0] = 1;
        }
        let identity = &self.ice.identity;
        let Some(request) =
            stun::build_binding_request(&identity.credentials(), identity.tie_breaker, &id)
        else {
            return;
        };
        self.ice.transactions[self.ice.next_transaction] = Some(Transaction {
            id,
            dest,
            sent_us: self.os.now_us(),
        });
        self.ice.next_transaction = (self.ice.next_transaction + 1) % MAX_TRANSACTIONS;
        // An unreachable candidate is no reason to stop. Checks repeat anyway.
        let _ = self.os.send(&request, dest);
    }
}
