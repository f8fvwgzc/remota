//! DTLS 1.2 with DTLS-SRTP (RFC 5764) on the `dimpl` engine. It does no I/O: feed it datagrams
//! and the time, and call [`Dtls::flush_tx`] after every other call, failed ones included.

mod certificate;
mod client_hello;
mod fragment;
mod sequencer;

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dimpl::crypto::{Dtls12CipherSuite, NamedGroup, rust_crypto};
use dimpl::{CertificateError, Config, DtlsCertificate, Output, SrtpProfile};
use zeroize::Zeroizing;

use crate::RtcError;
use crate::srtp::{KEY_SALT_LEN, SrtpKeys};
use client_hello::{Reassembler, Reassembly};
use sequencer::Sequencer;

const MTU: usize = 1200;
/// Record header, explicit nonce and authentication tag.
const RECORD_OVERHEAD: usize = 13 + 8 + 16;
/// The longest message [`Dtls::write_app_data`] accepts.
pub const MAX_APP_DATA: usize = MTU - RECORD_OVERHEAD;
const MAX_DATAGRAM: usize = 2048;
/// Datagrams or messages held for a caller that does not collect them; the oldest go first.
const MAX_QUEUED: usize = 32;

/// An unanswered flight is sent again after 250 ms, then after twice as long each time. The
/// wait after the last retry is 16 s.
const FIRST_RETRY: Duration = Duration::from_millis(250);
const RETRIES: usize = 6;
/// `dimpl` insists on a deadline for the whole handshake. This one only has to be out of the
/// way, because the retries above are what ends a dead handshake.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(600);

const FINGERPRINT_LEN: usize = 95;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Client,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtlsError {
    /// Not started, not connected yet, or already failed.
    NotRunning,
    /// The handshake broke down or timed out.
    Handshake,
    /// The peer showed no certificate.
    NoPeerCertificate,
    /// The peer's certificate is not the one its SDP promised.
    FingerprintMismatch,
    /// The peer does not support `SRTP_AES128_CM_HMAC_SHA1_80`.
    NoSrtpProfile,
    /// A message was empty or longer than [`MAX_APP_DATA`]. The connection is unharmed.
    MessageSize,
    /// The peer closed the connection.
    PeerClosed,
    /// The connection broke down after the handshake.
    ConnectionLost,
}

impl fmt::Display for DtlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotRunning => "DTLS is not running",
            Self::Handshake => "DTLS handshake failed",
            Self::NoPeerCertificate => "the DTLS peer sent no certificate",
            Self::FingerprintMismatch => "the DTLS peer's certificate does not match its SDP",
            Self::NoSrtpProfile => "the DTLS peer supports no common SRTP profile",
            Self::MessageSize => "DTLS message is empty or too long",
            Self::PeerClosed => "the peer closed the DTLS connection",
            Self::ConnectionLost => "the DTLS connection was lost",
        })
    }
}

impl std::error::Error for DtlsError {}

type Result<T> = std::result::Result<T, DtlsError>;

/// What a call to [`Dtls::feed_packet`] or [`Dtls::tick`] led to.
pub enum Progress {
    /// Nothing the caller has to act on.
    Pending,
    /// The handshake finished and the peer proved to be the one in the SDP. Reported once.
    Connected(SrtpKeys),
    /// Collect messages, or the end of the connection, with [`Dtls::read_app_data`].
    AppData,
}

/// One certificate, and at most one connection that uses it.
pub struct Dtls {
    config: Arc<Config>,
    certificate: DtlsCertificate,
    fingerprint: String,
    connection: Option<Connection>,
}

impl Dtls {
    /// Creates a fresh certificate.
    pub fn new() -> crate::Result<Self> {
        let config = Config::builder()
            .with_crypto_provider(rust_crypto::default_provider())
            .dtls12_cipher_suites(&[Dtls12CipherSuite::ECDHE_ECDSA_AES128_GCM_SHA256])
            .dtls13_cipher_suites(&[])
            .kx_groups(&[NamedGroup::Secp256r1])
            .srtp_profiles(&[SrtpProfile::AES128_CM_SHA1_80])
            .require_client_certificate(true)
            // ICE has already proven that the peer owns its address.
            .use_server_cookie(false)
            .mtu(MTU)
            .flight_start_rto(FIRST_RETRY)
            .flight_retries(RETRIES)
            .handshake_timeout(HANDSHAKE_DEADLINE)
            .build()
            .map_err(|e| RtcError(format!("DTLS setup failed: {e}")))?;
        let certificate = certificate::generate(config.crypto_provider())?;
        Ok(Self {
            config: Arc::new(config),
            fingerprint: certificate::fingerprint(&certificate.certificate),
            certificate,
            connection: None,
        })
    }

    /// The certificate's SHA-256 fingerprint as SDP writes it: `AB:CD:…`.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Starts a new connection, dropping any earlier one. A client says hello on the first
    /// [`Self::tick`].
    pub fn start(&mut self, role: Role, remote_fingerprint: &str, now: Instant) {
        let config = Arc::clone(&self.config);
        let mut engine = dimpl::Dtls::new_12(config, self.certificate.clone(), now);
        engine.set_active(role == Role::Client);

        let mut expected = remote_fingerprint.as_bytes().to_ascii_uppercase();
        expected.truncate(FINGERPRINT_LEN);
        self.connection = Some(Connection {
            engine,
            role,
            phase: Phase::Handshake,
            expected_fingerprint: expected,
            peer_fingerprint: None,
            client_hello: Reassembler::default(),
            handshake: Sequencer::default(),
            established: false,
            keys: None,
            end: None,
            tx: VecDeque::new(),
            rx: VecDeque::new(),
            buf: vec![0; MAX_DATAGRAM],
        });
    }

    /// Processes one datagram from the peer. An empty or oversized one is ignored.
    pub fn feed_packet(&mut self, datagram: &[u8], now: Instant) -> Result<Progress> {
        let connection = self.connection()?;
        if datagram.is_empty() || datagram.len() > MAX_DATAGRAM {
            return Ok(Progress::Pending);
        }
        connection.feed(datagram, now)
    }

    /// Starts a client's handshake and repeats lost flights. Call it every 25 ms or so until
    /// connected; it does nothing in any other state.
    pub fn tick(&mut self, now: Instant) -> Result<Progress> {
        match &mut self.connection {
            Some(connection) if connection.phase == Phase::Handshake => {
                let result = connection.drive(None, now);
                connection.handshake_progress(result)
            }
            _ => Ok(Progress::Pending),
        }
    }

    /// Hands every waiting datagram to `send`, oldest first, until it returns `false` because
    /// the socket is blocked. Returns whether everything went out; the rest stays queued.
    pub fn flush_tx(&mut self, mut send: impl FnMut(&[u8]) -> bool) -> bool {
        let Some(connection) = &mut self.connection else {
            return true;
        };
        while let Some(datagram) = connection.tx.front() {
            if !send(datagram) {
                return false;
            }
            connection.tx.pop_front();
        }
        true
    }

    /// The next message from the peer, or `None` when there is no more for now.
    pub fn read_app_data(&mut self) -> Result<Option<Vec<u8>>> {
        let connection = self.connected()?;
        if let Some(message) = connection.rx.pop_front() {
            return Ok(Some(message));
        }
        match connection.end {
            Some(error) => Err(connection.fail(error)),
            None => Ok(None),
        }
    }

    pub fn has_pending_rx(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|c| !c.rx.is_empty() || c.end.is_some())
    }

    /// Encrypts one message and queues it. Returns its length, or 0 if it was not taken because
    /// an earlier datagram is still waiting for [`Self::flush_tx`].
    pub fn write_app_data(&mut self, message: &[u8]) -> Result<usize> {
        let connection = self.connected()?;
        if message.is_empty() {
            return Err(DtlsError::MessageSize);
        }
        if !connection.tx.is_empty() {
            return Ok(0);
        }
        if message.len() > MAX_APP_DATA {
            return Err(DtlsError::MessageSize);
        }
        if let Err(e) = connection.engine.send_application_data(message) {
            log::warn!("DTLS send failed: {e}");
            return Err(connection.fail(DtlsError::ConnectionLost));
        }
        connection.collect_output();
        Ok(message.len())
    }

    pub fn is_connected(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|c| c.phase == Phase::Connected)
    }

    /// Tells the peer that the connection is over. The engine just falls silent instead.
    #[cfg(any(test, feature = "internals"))]
    pub fn close_notify(&mut self) -> Result<()> {
        let connection = self.connected()?;
        let result = connection.engine.close();
        connection.collect_output();
        result.map_err(|_| DtlsError::ConnectionLost)
    }

    fn connection(&mut self) -> Result<&mut Connection> {
        self.connection
            .as_mut()
            .filter(|c| c.phase != Phase::Failed)
            .ok_or(DtlsError::NotRunning)
    }

    fn connected(&mut self) -> Result<&mut Connection> {
        self.connection
            .as_mut()
            .filter(|c| c.phase == Phase::Connected)
            .ok_or(DtlsError::NotRunning)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Handshake,
    Connected,
    Failed,
}

struct Connection {
    engine: dimpl::Dtls,
    role: Role,
    phase: Phase,
    expected_fingerprint: Vec<u8>,
    peer_fingerprint: Option<String>,
    client_hello: Reassembler,
    handshake: Sequencer,
    /// The engine finished its handshake. The peer is not trusted before `phase` says so.
    established: bool,
    keys: Option<SrtpKeys>,
    /// Why the connection ended, for the reader who has collected all of `rx`.
    end: Option<DtlsError>,
    tx: VecDeque<Vec<u8>>,
    rx: VecDeque<Vec<u8>>,
    buf: Vec<u8>,
}

impl Connection {
    fn feed(&mut self, datagram: &[u8], now: Instant) -> Result<Progress> {
        if self.phase == Phase::Connected {
            if let Err(e) = self.drive(Some(datagram), now) {
                log::warn!("DTLS connection lost: {e}");
                self.end.get_or_insert(DtlsError::ConnectionLost);
            }
            return Ok(Progress::AppData);
        }

        let reassembly = match self.role {
            Role::Server => self.client_hello.push(datagram),
            Role::Client => Reassembly::NotAFragment,
        };
        let records = match &reassembly {
            Reassembly::Consumed => return Ok(Progress::Pending),
            Reassembly::Complete(record) => self.handshake.push(record),
            Reassembly::NotAFragment => self.handshake.push(datagram),
        };
        let result = records
            .iter()
            .try_for_each(|record| self.drive(Some(record), now));
        self.handshake_progress(result)
    }

    fn drive(
        &mut self,
        datagram: Option<&[u8]>,
        now: Instant,
    ) -> std::result::Result<(), dimpl::Error> {
        let mut result = self.engine.handle_timeout(now);
        self.collect_output();
        if let (Ok(()), Some(datagram)) = (&result, datagram) {
            result = self.engine.handle_packet(datagram);
            self.collect_output();
        }
        result
    }

    /// Moves everything the engine has produced into this connection.
    fn collect_output(&mut self) {
        loop {
            match self.engine.poll_output(&mut self.buf) {
                Output::Packet(datagram) => push_bounded(&mut self.tx, datagram),
                Output::ApplicationData([]) => {}
                Output::ApplicationData(message) => push_bounded(&mut self.rx, message),
                Output::PeerCert(der) => {
                    self.peer_fingerprint = Some(certificate::fingerprint(der));
                }
                Output::KeyingMaterial(material, SrtpProfile::AES128_CM_SHA1_80) => {
                    self.keys = split_key_material(&material, self.role);
                }
                Output::Connected => self.established = true,
                Output::CloseNotify => {
                    self.end.get_or_insert(DtlsError::PeerClosed);
                    self.tx.clear();
                }
                Output::BufferTooSmall { needed } => self.buf.resize(needed, 0),
                Output::Timeout(_) => return,
                _ => {}
            }
        }
    }

    fn handshake_progress(
        &mut self,
        result: std::result::Result<(), dimpl::Error>,
    ) -> Result<Progress> {
        if let Err(e) = result {
            log::warn!("DTLS handshake failed: {e}");
            return Err(self.fail(match e {
                dimpl::Error::CertificateError(CertificateError::NoClientCertificateReceived) => {
                    DtlsError::NoPeerCertificate
                }
                _ => DtlsError::Handshake,
            }));
        }
        if !self.established {
            return Ok(Progress::Pending);
        }
        match self.verified_keys() {
            Ok(keys) => {
                self.phase = Phase::Connected;
                Ok(Progress::Connected(keys))
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    /// The SRTP keys, if the certificate that the peer signed the handshake with is the one
    /// from the SDP. An SDP without a fingerprint matches no certificate.
    fn verified_keys(&mut self) -> Result<SrtpKeys> {
        let actual = self
            .peer_fingerprint
            .as_ref()
            .ok_or(DtlsError::NoPeerCertificate)?;
        if actual.as_bytes() != self.expected_fingerprint {
            return Err(DtlsError::FingerprintMismatch);
        }
        self.keys.take().ok_or(DtlsError::NoSrtpProfile)
    }

    /// Ends the connection. What is already queued for the peer, such as an alert, can still go
    /// out.
    fn fail(&mut self, error: DtlsError) -> DtlsError {
        self.phase = Phase::Failed;
        self.keys = None;
        self.end = None;
        self.rx.clear();
        error
    }
}

fn push_bounded(queue: &mut VecDeque<Vec<u8>>, item: &[u8]) {
    if queue.len() == MAX_QUEUED {
        queue.pop_front();
    }
    queue.push_back(item.to_vec());
}

/// Splits RFC 5764 §4.2 key material: client key, server key, client salt, server salt.
fn split_key_material(material: &[u8], role: Role) -> Option<SrtpKeys> {
    let material: &[u8; 2 * KEY_SALT_LEN] = material.try_into().ok()?;
    let join = |key: usize, salt: usize| {
        let mut out = Zeroizing::new([0; KEY_SALT_LEN]);
        out[..16].copy_from_slice(&material[key..key + 16]);
        out[16..].copy_from_slice(&material[salt..salt + 14]);
        out
    };
    let (client, server) = (join(0, 32), join(16, 46));
    let (local, remote) = match role {
        Role::Client => (client, server),
        Role::Server => (server, client),
    };
    Some(SrtpKeys { local, remote })
}

#[cfg(test)]
mod tests;
