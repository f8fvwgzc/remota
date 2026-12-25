//! The I/O thread: it owns the socket and everything that touches the network.

use std::io;
use std::net::SocketAddr;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::ice::{Ice, normalize};
use super::media::Media;
use super::os::Os;
use super::path::Path;
use super::shared::Shared;
use crate::Events;
use crate::dtls::{Dtls, DtlsError, Progress, Role};
use crate::sctp::{Association, Event};
use crate::srtp::Srtp;
use crate::stun::{PacketKind, classify_packet};

const MAX_DATAGRAM: usize = 2048;
const IDLE_WAIT: Duration = Duration::from_millis(15);
const NO_BUFFERS_WAIT: Duration = Duration::from_millis(2);
const DTLS_TICK_MS: u64 = 25;
const SENDER_REPORT_MS: u64 = 500;

/// The DTLS connection as the session uses it. A test scripts it.
pub trait SecureChannel {
    fn feed(&mut self, datagram: &[u8]) -> Result<Progress, DtlsError>;
    fn tick(&mut self) -> Result<Progress, DtlsError>;
    /// See [`Dtls::flush_tx`].
    fn flush(&mut self, send: impl FnMut(&[u8]) -> bool) -> bool;
    fn read(&mut self) -> Result<Option<Vec<u8>>, DtlsError>;
    fn has_pending_rx(&self) -> bool;
    /// See [`Dtls::write_app_data`].
    fn write(&mut self, message: &[u8]) -> Result<usize, DtlsError>;
    fn is_connected(&self) -> bool;
}

impl SecureChannel for Dtls {
    fn feed(&mut self, datagram: &[u8]) -> Result<Progress, DtlsError> {
        self.feed_packet(datagram, Instant::now())
    }

    fn tick(&mut self) -> Result<Progress, DtlsError> {
        Dtls::tick(self, Instant::now())
    }

    fn flush(&mut self, send: impl FnMut(&[u8]) -> bool) -> bool {
        self.flush_tx(send)
    }

    fn read(&mut self) -> Result<Option<Vec<u8>>, DtlsError> {
        self.read_app_data()
    }

    fn has_pending_rx(&self) -> bool {
        Dtls::has_pending_rx(self)
    }

    fn write(&mut self, message: &[u8]) -> Result<usize, DtlsError> {
        self.write_app_data(message)
    }

    fn is_connected(&self) -> bool {
        Dtls::is_connected(self)
    }
}

/// Why video packets are still waiting, which decides how long the thread sleeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backlog {
    None,
    /// The socket's buffer is full.
    Blocked,
    /// The network interface has no buffers left, which no event tells the end of.
    NoBuffers,
    /// It is not time yet, for this many microseconds.
    Paced(u64),
}

impl Backlog {
    pub fn timeout(self) -> Duration {
        match self {
            Self::None | Self::Blocked => IDLE_WAIT,
            Self::NoBuffers => NO_BUFFERS_WAIT,
            Self::Paced(us) => match Duration::from_micros(us) {
                wait if wait < IDLE_WAIT => wait,
                _ => Duration::from_millis(1),
            },
        }
    }
}

pub struct Session<O, C> {
    pub(super) os: O,
    pub(super) shared: Arc<Shared>,
    pub(super) dtls: C,
    pub(super) role: Role,
    pub(super) sctp: Option<Association>,
    /// An SCTP packet that DTLS had no room for.
    unsent: Option<Vec<u8>>,
    /// Kept after the connection has ended, like the original.
    pub(super) srtp: Option<Srtp>,
    /// The connection has ended and stays that way.
    failed: bool,
    pub(super) ice: Ice,
    pub(super) path: Path,
    pub(super) media: Media,
    last_checks_ms: Option<u64>,
    last_dtls_tick_ms: Option<u64>,
    last_report_ms: Option<u64>,
}

impl<O: Os, C: SecureChannel> Session<O, C> {
    pub fn new(
        os: O,
        shared: Arc<Shared>,
        (dtls, role): (C, Role),
        sctp: Option<Association>,
        ice: Ice,
        path: Path,
        media: Media,
    ) -> Self {
        Self {
            os,
            shared,
            dtls,
            role,
            sctp,
            unsent: None,
            srtp: None,
            failed: false,
            ice,
            path,
            media,
            last_checks_ms: None,
            last_dtls_tick_ms: None,
            last_report_ms: None,
        }
    }

    /// Runs until the engine is closed. If anything else ends it, the application hears that the
    /// connection is gone, because nobody serves it any more.
    pub fn run(&mut self) {
        // After a panic, only the flags below are still used.
        match panic::catch_unwind(AssertUnwindSafe(|| self.serve())) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::error!("WebRTC session stopped: {e}"),
            Err(_) => log::error!("WebRTC session stopped: its thread panicked"),
        }
        self.shared.ice_connected.store(false, Ordering::Release);
        self.disconnect();
    }

    fn serve(&mut self) -> io::Result<()> {
        let mut backlog = Backlog::None;
        while !self.shared.is_stopped() {
            if self
                .os
                .wait(backlog.timeout(), backlog == Backlog::Blocked)?
            {
                self.receive();
            }
            if self.shared.is_stopped() {
                break;
            }
            backlog = self.step();
        }
        Ok(())
    }

    pub(super) fn receive(&mut self) {
        let mut buf = [0; MAX_DATAGRAM];
        while !self.shared.is_stopped() {
            let Ok((len @ 1.., from)) = self.os.receive(&mut buf) else {
                return;
            };
            if !self.is_allowed(from) {
                continue;
            }
            let Some(from) = normalize(from, self.os.is_dual_stack()) else {
                continue;
            };
            let packet = &mut buf[..len];
            match classify_packet(packet) {
                PacketKind::Stun => self.handle_stun(packet, from),
                PacketKind::Dtls => self.handle_dtls(packet, from),
                PacketKind::Rtcp => self.handle_rtcp(packet),
                PacketKind::Rtp | PacketKind::Unknown => {}
            }
        }
    }

    /// Does everything that is due, most urgent first.
    pub(super) fn step(&mut self) -> Backlog {
        let now_ms = self.os.now_ms();
        if self.shared.is_connected() && !self.ice.has_consent(now_ms) {
            log::info!("the peer no longer answers");
            self.disconnect();
            if self.shared.is_stopped() {
                return Backlog::None;
            }
        }
        self.send_audio_packets();
        if self.shared.is_connected() {
            self.serve_data_channel(now_ms);
        }
        let backlog = self.send_video_packets();

        let interval = self.ice.check_interval_ms(self.shared.is_ice_connected());
        if is_due(self.last_checks_ms, interval, now_ms) {
            self.send_checks();
            self.last_checks_ms = Some(now_ms);
        }
        if self.is_handshaking() && is_due(self.last_dtls_tick_ms, DTLS_TICK_MS, now_ms) {
            let progress = self.dtls.tick();
            self.flush_dtls();
            self.handle_progress(progress);
            self.last_dtls_tick_ms = Some(now_ms);
        }
        if !self.shared.is_stopped()
            && is_due(self.last_report_ms, SENDER_REPORT_MS, now_ms)
            && (self.send_reports() || self.last_report_ms.is_some())
        {
            self.last_report_ms = Some(now_ms);
        }
        backlog
    }

    fn is_handshaking(&self) -> bool {
        self.shared.is_ice_connected()
            && self.ice.active.is_some()
            && !self.shared.is_connected()
            && !self.failed
    }

    fn handle_dtls(&mut self, packet: &[u8], from: SocketAddr) {
        if self.failed || !self.shared.is_ice_connected() || self.ice.active.is_none() {
            return;
        }
        let may_move = !self.ice.heard_dtls && !self.shared.is_connected();
        if !self.ice.is_active(from) && !(may_move && self.promote(from)) {
            return;
        }
        let progress = self.dtls.feed(packet);
        self.flush_dtls();
        self.ice.heard_dtls |= progress.is_ok();
        self.handle_progress(progress);
    }

    /// Sends what DTLS has produced. Returns whether all of it went out.
    fn flush_dtls(&mut self) -> bool {
        let (os, ice) = (&self.os, &self.ice);
        let Some(active) = ice.active else {
            return false;
        };
        // Until the peer has answered, a client does not know which address it listens on.
        let is_searching =
            self.role == Role::Client && !ice.heard_dtls && !self.shared.is_connected();
        self.dtls.flush(|datagram| {
            let sent = os.send(datagram, active);
            if is_searching {
                for peer in ice.verified() {
                    let _ = os.send(datagram, peer);
                }
            }
            sent.is_ok()
        })
    }

    fn handle_progress(&mut self, progress: Result<Progress, DtlsError>) {
        match progress {
            Ok(Progress::Pending) => {}
            Ok(Progress::Connected(keys)) => self.handle_connected(Srtp::new(&keys)),
            Ok(Progress::AppData) => self.read_messages(),
            Err(e) => {
                log::warn!("connection failed: {e}");
                self.disconnect();
            }
        }
    }

    fn handle_connected(&mut self, srtp: Srtp) {
        let now_ms = self.os.now_ms();
        self.ice.last_consent_ms.get_or_insert(now_ms);
        self.ice.forget_pending();
        self.srtp = Some(srtp);
        self.shared.connected.store(true, Ordering::Release);
        if let Some(sctp) = &mut self.sctp {
            sctp.start(now_ms);
            self.pump_sctp();
        }
        self.apply_initial_rtt(self.path.rtt_ms);
        self.notify(|events| events.on_connected());
    }

    /// Ends the connection for good. The engine has to be replaced to connect again.
    pub(super) fn disconnect(&mut self) {
        self.shared.connected.store(false, Ordering::Release);
        if !std::mem::replace(&mut self.failed, true) {
            self.notify(|events| events.on_disconnected());
        }
    }

    pub(super) fn notify(&self, event: impl FnOnce(&dyn Events)) {
        if !self.shared.is_stopped() {
            event(&*self.shared.events);
        }
    }

    fn serve_data_channel(&mut self, now_ms: u64) {
        let is_writable = self.flush_dtls();
        if !self.dtls.is_connected() {
            self.disconnect();
            return;
        }
        if is_writable {
            if let Some(sctp) = &mut self.sctp {
                sctp.set_writable(true);
                self.pump_sctp();
            }
            if self.dtls.has_pending_rx() {
                self.read_messages();
            }
        }
        if let Some(sctp) = self.sctp.as_mut().filter(|_| self.shared.is_connected()) {
            sctp.tick(now_ms);
            self.pump_sctp();
        }
    }

    fn read_messages(&mut self) {
        loop {
            match self.dtls.read() {
                Ok(Some(message)) => {
                    let now_ms = self.os.now_ms();
                    if let Some(sctp) = &mut self.sctp {
                        // A bad packet does no harm; the peer sends it again.
                        let _ = sctp.handle_packet(&message, now_ms);
                        self.pump_sctp();
                    }
                }
                Ok(None) => return,
                Err(e) => {
                    log::info!("connection ended: {e}");
                    self.disconnect();
                    return;
                }
            }
        }
    }

    /// Passes on what SCTP has produced: packets to the peer, and events to the application.
    fn pump_sctp(&mut self) {
        loop {
            self.send_sctp_packets();
            match self.sctp.as_mut().and_then(Association::poll_event) {
                Some(Event::Open { label, .. }) => {
                    self.notify(|events| events.on_datachannel_open(&label));
                }
                Some(Event::Message { data, .. }) => {
                    self.notify(|events| events.on_datachannel_message(&data));
                }
                Some(Event::Closed) => log::info!("the peer closed the data channel"),
                None => return,
            }
        }
    }

    fn send_sctp_packets(&mut self) {
        loop {
            let next = self.unsent.take();
            let Some(packet) = next.or_else(|| self.sctp.as_mut()?.poll_packet()) else {
                return;
            };
            if let Ok(0) = self.dtls.write(&packet) {
                self.unsent = Some(packet);
                if let Some(sctp) = &mut self.sctp {
                    sctp.set_writable(false);
                }
                return;
            }
            self.flush_dtls();
        }
    }
}

fn is_due(last_ms: Option<u64>, interval_ms: u64, now_ms: u64) -> bool {
    last_ms.is_none_or(|last| now_ms.saturating_sub(last) >= interval_ms)
}
