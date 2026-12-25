//! One viewer: its connection, what it sees and hears, and what it may control.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use parking_lot::{Condvar, Mutex, MutexGuard};
use remota_core::control_frame;
use remota_core::traits::{DisplayId, OfferRequest};
use remota_core::{PlatformError, Result};

use super::InputSession;
use super::capture::{Capture, CaptureRequest, session_closed};
use super::shared::spawn;
use super::transport::{Transport, TransportEvents};

const PICTURE_READY: &[u8] = b"video-ready";
const REQUEST_KEYFRAME: &[u8] = b"request-keyframe";
const CURSOR_POLL: Duration = Duration::from_millis(25);
const RESTART_DELAYS: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_millis(350),
    Duration::from_millis(750),
    Duration::from_millis(1500),
];

/// Names the cursor on screen.
pub(super) type CursorSource = Arc<dyn Fn() -> &'static str + Send + Sync>;

/// What the engine hears from its sessions. None of these may block.
pub(super) trait SessionOwner: Send + Sync {
    /// The session is of no more use and wants to be closed.
    fn finished(&self, session: &Session);
    fn capture_stopped(&self);
    fn started(&self);
    fn failed(&self, error: &PlatformError);
}

/// Who is on the other end.
#[derive(Debug, Clone)]
pub(super) struct Viewer {
    pub node: Option<remota_core::peers::TailNode>,
    pub direct: bool,
    pub owner_client_ip: Option<String>,
    pub client_id: Option<String>,
}

impl Viewer {
    pub(super) fn of(offer: &OfferRequest) -> Self {
        Self {
            node: offer.viewer.clone(),
            direct: offer.direct,
            owner_client_ip: offer.owner_client_ip.clone(),
            client_id: offer.client_id.clone(),
        }
    }

    pub(super) fn has_tailnet_address(&self, address: &str) -> bool {
        self.tailnet_addresses().any(|ip| ip == address)
    }

    pub(super) fn tailnet_addresses(&self) -> impl Iterator<Item = &str> {
        self.node
            .iter()
            .flat_map(|node| node.tailscale_ips.iter().flatten())
            .map(String::as_str)
    }
}

enum Preparation {
    NotStarted,
    Running,
    Done(Result<()>),
}

/// Everything a session is made of.
pub(super) struct SessionParts {
    pub id: String,
    pub viewer: Viewer,
    pub display: DisplayId,
    pub transport: Arc<Transport>,
    pub capture: Arc<Capture>,
    pub input: Arc<dyn InputSession>,
    pub cursor: CursorSource,
    pub owner: Weak<dyn SessionOwner>,
}

pub(super) struct Session {
    this: Weak<Self>,
    pub id: String,
    pub viewer: Viewer,
    pub transport: Arc<Transport>,
    capture: Arc<Capture>,
    input: Arc<dyn InputSession>,
    cursor: CursorSource,
    owner: Weak<dyn SessionOwner>,
    display: AtomicU32,
    closed: AtomicBool,
    // Whoever sets one of these two checks the other afterwards, so the later one starts the show.
    connected: AtomicBool,
    capture_started: AtomicBool,
    preparation: Mutex<Preparation>,
    preparation_done: Condvar,
    /// Held while the stream is being changed, so changes happen one after the other.
    switching: Mutex<()>,
}

impl Session {
    pub(super) fn new(parts: SessionParts) -> Arc<Self> {
        let session = Arc::new_cyclic(|this| Self {
            this: this.clone(),
            id: parts.id,
            viewer: parts.viewer,
            transport: parts.transport,
            capture: parts.capture,
            input: parts.input,
            cursor: parts.cursor,
            owner: parts.owner,
            display: AtomicU32::new(parts.display),
            closed: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            capture_started: AtomicBool::new(false),
            preparation: Mutex::new(Preparation::NotStarted),
            preparation_done: Condvar::new(),
            switching: Mutex::new(()),
        });
        session.wire_callbacks();
        session
    }

    fn wire_callbacks(&self) {
        let this = self.this.clone();
        self.capture.on_stopped(move || {
            if let Some(session) = this.upgrade().filter(|session| !session.is_closed()) {
                session.with_owner(|owner| owner.capture_stopped());
            }
        });
        let capture = Arc::downgrade(&self.capture);
        self.transport.video.on_frame_dropped(move || {
            if let Some(capture) = capture.upgrade() {
                capture.note_frame_dropped();
            }
        });
        self.transport.set_events(self.this.clone());
    }

    fn with_owner(&self, action: impl FnOnce(&dyn SessionOwner)) {
        if let Some(owner) = self.owner.upgrade() {
            action(&*owner);
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(super) fn display(&self) -> DisplayId {
        self.display.load(Ordering::SeqCst)
    }

    // -----------------------------------------------------------------------------------------
    // Starting

    /// Opens the stream in the background, while the viewer still connects.
    pub(super) fn start_preparing(&self, request: CaptureRequest) {
        *self.preparation.lock() = Preparation::Running;
        let session = self.this.clone();
        let spawned = spawn("remota-prepare", move || {
            let Some(session) = session.upgrade() else {
                return;
            };
            let result = session.prepare(&request);
            session.finish_preparing(result);
        });
        if !spawned {
            self.finish_preparing(Err(PlatformError::internal(
                "Could not start screen capture.",
            )));
        }
    }

    fn finish_preparing(&self, result: Result<()>) {
        if let Err(error) = &result {
            self.give_up("Capture start failed", error);
        }
        *self.preparation.lock() = Preparation::Done(result);
        self.preparation_done.notify_all();
    }

    fn prepare(&self, request: &CaptureRequest) -> Result<()> {
        if self.is_closed() {
            return Err(session_closed());
        }
        self.capture.prepare(request)?;
        if !self.start_opened_stream()? {
            return Err(session_closed());
        }
        if self.connected.load(Ordering::SeqCst) {
            self.show_first_picture();
        }
        Ok(())
    }

    /// False when the session closed meanwhile.
    fn start_opened_stream(&self) -> Result<bool> {
        let Some(stream) = self.capture.stream().filter(|_| !self.is_closed()) else {
            self.discard_stream();
            return Ok(false);
        };
        stream.start()?;
        self.capture_started.store(true, Ordering::SeqCst);
        if self.is_closed() {
            // `shutdown` may have missed that the stream was running.
            stream.stop();
            self.capture.take_stream().unwrap_or(stream).detach();
            return Ok(false);
        }
        Ok(true)
    }

    fn discard_stream(&self) {
        if let Some(stream) = self.capture.take_stream() {
            stream.detach();
        }
    }

    fn show_first_picture(&self) {
        self.capture.request_keyframe();
        self.with_owner(|owner| owner.started());
    }

    fn give_up(&self, what: &str, error: &PlatformError) {
        if !self.is_closed() {
            log::error!("{what}: {error}");
            self.with_owner(|owner| {
                owner.failed(error);
                owner.finished(self);
            });
        }
    }

    fn wait_until_prepared(&self) -> Result<()> {
        let mut preparation = self.preparation.lock();
        loop {
            match &*preparation {
                Preparation::NotStarted => return Ok(()),
                Preparation::Done(result) => return result.clone(),
                Preparation::Running => self.preparation_done.wait(&mut preparation),
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Changing the stream

    /// Changes the stream after every earlier change is done. `is_current` tells whether the
    /// engine still knows this session; `Ok(false)` means it does not.
    pub(super) fn change(
        &self,
        is_current: impl Fn() -> bool,
        before_prepared: impl FnOnce() -> bool,
        change: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        let turn = self.switching.lock();
        let result = (|| {
            if !is_current() || !before_prepared() {
                return Ok(false);
            }
            self.wait_until_prepared()?;
            if !is_current() {
                return Ok(false);
            }
            change()
        })();
        MutexGuard::unlock_fair(turn);
        result
    }

    pub(super) fn update_capture(&self, fps: Option<i64>, show_cursor: Option<bool>) -> Result<()> {
        self.capture.update(fps, show_cursor)
    }

    pub(super) fn refresh_geometry(&self) -> Result<()> {
        self.capture.refresh_geometry()
    }

    /// Shows another display. The caller confirms with [`Self::confirm_display`].
    pub(super) fn show_display(
        &self,
        display: DisplayId,
        fps: Option<i64>,
        show_cursor: Option<bool>,
    ) -> Result<()> {
        if self.capture.stream().is_some() {
            return self.capture.switch_display(display, fps, show_cursor);
        }
        if self.is_closed() {
            return Err(session_closed());
        }
        if fps.is_some() || show_cursor.is_some() {
            self.capture.update(fps, show_cursor)?;
        }
        self.capture.reset_for_restart();
        self.open_stream(display)
    }

    pub(super) fn confirm_display(&self, display: DisplayId) {
        self.display.store(display, Ordering::SeqCst);
        self.input.set_display(display);
    }

    fn open_stream(&self, display: DisplayId) -> Result<()> {
        let opened = self
            .capture
            .reopen(display)
            .and_then(|()| self.start_opened_stream());
        if opened.is_err() {
            self.discard_stream();
        }
        opened.map(drop)
    }

    /// Replaces the stream after the displays changed under it.
    pub(super) fn restart_capture(&self) {
        let is_open =
            || !self.is_closed() && !matches!(*self.preparation.lock(), Preparation::NotStarted);
        if !is_open() {
            return;
        }
        let restarted = self.change(
            is_open,
            || true,
            || {
                self.recreate_stream();
                Ok(true)
            },
        );
        if let Err(error) = restarted {
            log::debug!("Screen capture was never ready: {error}");
        }
    }

    fn recreate_stream(&self) {
        if let Some(stream) = self.capture.take_stream() {
            if self.capture_started.swap(false, Ordering::SeqCst) {
                stream.stop();
            }
            stream.detach();
        }
        self.capture.reset_for_restart();
        let mut last_error = None;
        for delay in RESTART_DELAYS {
            thread::sleep(delay);
            if self.is_closed() {
                return;
            }
            match self.open_stream(self.display()) {
                Ok(()) => return,
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(error) = last_error {
            self.give_up("Screen capture restart failed", &error);
        }
    }

    // -----------------------------------------------------------------------------------------

    /// Ends the session. The engine calls it once, after forgetting the session.
    pub(super) fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.input.release_held();
        self.capture.stop();
        self.transport.close();
        let Some(stream) = self.capture.take_stream() else {
            return;
        };
        if self.capture_started.swap(false, Ordering::SeqCst) {
            // Waits for the system, which whoever hangs up should not.
            spawn("remota-stop-capture", move || {
                stream.stop();
                stream.detach();
            });
        } else {
            stream.detach();
        }
    }

    fn start_cursor_polling(&self) {
        let session = self.this.clone();
        let cursor = self.cursor.clone();
        spawn("remota-cursor", move || {
            let mut last_shape = "default";
            loop {
                let shape = cursor();
                let Some(session) = session.upgrade().filter(|session| !session.is_closed()) else {
                    return;
                };
                if shape != last_shape {
                    last_shape = shape;
                    session
                        .transport
                        .send_binary(&control_frame::encode_cursor_shape(shape));
                }
                drop(session);
                thread::sleep(CURSOR_POLL);
            }
        });
    }
}

impl TransportEvents for Session {
    fn connected(&self) {
        if self.is_closed() || self.connected.swap(true, Ordering::SeqCst) {
            return;
        }
        self.start_cursor_polling();
        if self.capture_started.load(Ordering::SeqCst) {
            self.show_first_picture();
        }
    }

    fn disconnected(&self) {
        self.with_owner(|owner| owner.finished(self));
    }

    fn message(&self, data: &[u8]) {
        if self.is_closed() {
            return;
        }
        match data {
            [0x01..=0x08, ..] => {
                self.input.handle(data);
                // Nothing may stay pressed when `shutdown` released everything just before.
                if self.is_closed() {
                    self.input.release_held();
                }
            }
            PICTURE_READY => self.capture.viewer_has_picture(),
            REQUEST_KEYFRAME => self.capture.request_keyframe(),
            _ => {}
        }
    }

    fn keyframe_requested(&self) {
        self.capture.request_keyframe();
    }
}
