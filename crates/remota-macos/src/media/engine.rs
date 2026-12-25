//! All sessions together: who may join, who has to leave, and what the rest of the app hears.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use objc2_foundation::NSUUID;
use parking_lot::Mutex;
use remota_core::pacer::TransferPacer;
use remota_core::peers::TailNode;
use remota_core::traits::{
    DisplayId, MediaEvents, MediaHooks, MediaHost, OfferAnswer, OfferRequest, SessionAccess,
    StreamUpdate,
};
use remota_core::{PlatformError, Result};
use serde_json::Value;

use super::capture::{Capture, CaptureRequest, ScreenSource, session_closed};
use super::link::{LinkFactory, engine_factory};
use super::pattern::TestPattern;
use super::presence::{ChangeHandler, Presence, system_presence};
use super::screen_kit::ScreenKit;
use super::session::{CursorSource, Session, SessionOwner, SessionParts, Viewer};
use super::shared::spawn;
use super::sound::{SoundSource, system_sound};
use super::transport::{Transport, hevc_supported};
use super::{InputFactory, MediaSource, cursor};

/// Displays usually change several times in a row; the streams restart once it is over.
const RESTART_DEBOUNCE: Duration = Duration::from_millis(300);

/// Streams this Mac to viewers. Dropping it ends every session.
pub struct MediaEngine {
    inner: Arc<Inner>,
}

/// The outside world, replaced in tests.
struct Parts {
    create_link: LinkFactory,
    screens: Arc<dyn ScreenSource>,
    sound: Option<SoundSource>,
    cursor: CursorSource,
    pacer: Arc<TransferPacer>,
    presence: Box<dyn FnOnce(ChangeHandler) -> Presence>,
}

struct Inner {
    this: Weak<Self>,
    hooks: MediaHooks,
    create_input: InputFactory,
    create_link: LinkFactory,
    screens: Arc<dyn ScreenSource>,
    sound: Option<SoundSource>,
    cursor: CursorSource,
    pacer: Arc<TransferPacer>,
    presence: Presence,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    events: Mutex<Option<MediaEvents>>,
    news: Mutex<News>,
    last_session_error: Mutex<Option<String>>,
    /// Counts up whenever a planned capture restart is replaced or no longer wanted.
    restart: AtomicU64,
}

/// What the app has not been told yet.
#[derive(Default)]
struct News {
    being_told: bool,
    changed: bool,
    all_closed: bool,
}

impl MediaEngine {
    /// `hooks` answers questions about the tailnet, `create_input` makes each viewer's input
    /// session. Transfers are paced through [`TransferPacer::shared`].
    pub fn new(hooks: MediaHooks, create_input: InputFactory, source: MediaSource) -> Self {
        let (screens, sound): (Arc<dyn ScreenSource>, _) = match source {
            MediaSource::Screen => (Arc::new(ScreenKit), Some(system_sound())),
            MediaSource::TestPattern {
                width,
                height,
                refresh_hz,
            } => (
                Arc::new(TestPattern {
                    size: (width, height),
                    refresh_hz,
                }),
                None,
            ),
        };
        Self::with_parts(
            hooks,
            create_input,
            Parts {
                create_link: engine_factory(),
                screens,
                sound,
                cursor: Arc::new(cursor::current_shape),
                pacer: TransferPacer::shared(),
                presence: Box::new(system_presence),
            },
        )
    }

    fn with_parts(hooks: MediaHooks, create_input: InputFactory, parts: Parts) -> Self {
        let inner = Arc::new_cyclic(|this: &Weak<Inner>| {
            let engine = this.clone();
            let on_display_change = Arc::new(move || {
                if let Some(engine) = engine.upgrade() {
                    engine.schedule_capture_restart();
                }
            });
            Inner {
                this: this.clone(),
                hooks,
                create_input,
                create_link: parts.create_link,
                screens: parts.screens,
                sound: parts.sound,
                cursor: parts.cursor,
                pacer: parts.pacer,
                presence: (parts.presence)(on_display_change),
                sessions: Mutex::default(),
                events: Mutex::default(),
                news: Mutex::default(),
                last_session_error: Mutex::default(),
                restart: AtomicU64::new(0),
            }
        });
        Self { inner }
    }
}

impl Drop for MediaEngine {
    fn drop(&mut self) {
        for session in self.inner.all_sessions() {
            self.inner.close(&session.id);
        }
    }
}

impl Inner {
    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().get(id).cloned()
    }

    /// In a stable order.
    fn all_sessions(&self) -> Vec<Arc<Session>> {
        let mut sessions: Vec<_> = self.sessions.lock().values().cloned().collect();
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        sessions
    }

    fn is_current(&self, session: &Session) -> bool {
        is_known(&self.sessions.lock(), session)
    }

    fn any_viewer(&self, matches: impl Fn(&Viewer) -> bool) -> bool {
        self.sessions
            .lock()
            .values()
            .any(|session| matches(&session.viewer))
    }

    /// Tells the app how many sessions there are, in order and without holding a lock.
    fn publish(&self, all_closed: bool) {
        {
            let mut news = self.news.lock();
            news.changed = true;
            news.all_closed |= all_closed;
            if std::mem::replace(&mut news.being_told, true) {
                return;
            }
        }
        loop {
            let all_closed = {
                let mut news = self.news.lock();
                if !std::mem::take(&mut news.changed) {
                    news.being_told = false;
                    return;
                }
                std::mem::take(&mut news.all_closed)
            };
            let count = self.sessions.lock().len();
            if count == 0 {
                self.restart.fetch_add(1, Ordering::SeqCst);
            }
            (self.presence)(count > 0);
            let Some(events) = self.events.lock().clone() else {
                continue;
            };
            (events.on_session_count_changed)(count);
            if all_closed && count == 0 {
                (events.on_all_sessions_closed)();
            }
        }
    }

    fn close(&self, id: &str) {
        let (removed, is_empty) = {
            let mut sessions = self.sessions.lock();
            (sessions.remove(id), sessions.is_empty())
        };
        if let Some(session) = &removed {
            session.shutdown();
        }
        self.publish(removed.is_some() && is_empty);
    }

    // -----------------------------------------------------------------------------------------
    // Joining

    fn answer(&self, offer: &OfferRequest) -> Result<OfferAnswer> {
        let transport = Transport::new(&self.create_link, self.sound.clone(), self.pacer.clone())?;
        let owner: Weak<dyn SessionOwner> = self.this.clone();
        let session = Session::new(SessionParts {
            id: NSUUID::UUID().UUIDString().to_string(),
            viewer: Viewer::of(offer),
            display: offer.display,
            capture: Capture::new(self.screens.clone(), transport.video.clone()),
            transport,
            input: (self.create_input)(offer.display),
            cursor: self.cursor.clone(),
            owner,
        });
        self.sessions
            .lock()
            .insert(session.id.clone(), session.clone());
        self.publish(false);
        let answered = self.negotiate(&session, offer);
        if answered.is_err() {
            self.close(&session.id);
        }
        answered
    }

    fn negotiate(&self, session: &Session, offer: &OfferRequest) -> Result<OfferAnswer> {
        // The opposite host can see this session before either side starts capturing.
        if let Some(viewer) = &session.viewer.node {
            (self.hooks.check_control_direction)(viewer, offer.switch_direction)?;
        }
        self.check_current(session)?;
        let sdp = session.transport.negotiate(offer, |limits| {
            session.start_preparing(CaptureRequest {
                display: offer.display,
                fps: offer.fps.into(),
                limits,
                max_size: offer.max_capture_size,
                show_cursor: offer.show_cursor,
            });
        })?;
        self.take_over(session)?;
        Ok(OfferAnswer {
            session_id: session.id.clone(),
            sdp,
        })
    }

    fn check_current(&self, session: &Session) -> Result<()> {
        if self.is_current(session) {
            Ok(())
        } else {
            Err(session_closed())
        }
    }

    /// Only one client at a time: a new one ends everybody else's sessions. Being current and
    /// removing the others is one step, or two clients that join at once would end each other.
    fn take_over(&self, session: &Session) -> Result<()> {
        let client = session.viewer.client_id.as_deref();
        let client = client.filter(|client| !client.is_empty());
        let replaced: Vec<_> = {
            let mut sessions = self.sessions.lock();
            if !is_known(&sessions, session) {
                return Err(session_closed());
            }
            let is_replaced = |id: &String, other: &mut Arc<Session>| {
                client.is_some() && *id != session.id && other.viewer.client_id.as_deref() != client
            };
            let replaced = sessions.extract_if(is_replaced);
            replaced.map(|(_, other)| other).collect()
        };
        if replaced.is_empty() {
            return Ok(());
        }
        // First of all, so that no viewer finds its session gone before it hears why.
        for other in &replaced {
            other.transport.send_text("session-replaced");
        }
        for other in &replaced {
            other.shutdown();
        }
        self.publish(false);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------

    fn schedule_capture_restart(&self) {
        if self.sessions.lock().is_empty() {
            return;
        }
        let turn = self.restart.fetch_add(1, Ordering::SeqCst) + 1;
        let engine = self.this.clone();
        spawn("remota-restart", move || {
            thread::sleep(RESTART_DEBOUNCE);
            if let Some(engine) = engine.upgrade() {
                engine.restart_captures(turn);
            }
        });
    }

    fn restart_captures(&self, turn: u64) {
        for session in self.all_sessions() {
            if self.restart.load(Ordering::SeqCst) != turn {
                return;
            }
            if self.is_current(&session) {
                session.restart_capture();
            }
        }
    }

    fn add_network_path(&self, session: &Session, row: &mut Value) {
        let Some(viewer) = session
            .viewer
            .node
            .as_ref()
            .filter(|_| !session.viewer.direct)
        else {
            return;
        };
        let path = (self.hooks.connection_path)(&viewer.id, last_known_path(viewer).as_deref());
        if let Some(path) = path {
            row["networkPath"] = path.into();
        }
    }

    fn summary(&self, session: &Session) -> Option<Value> {
        let mut row = session.transport.summary();
        if !self.is_current(session) {
            return None;
        }
        row["id"] = session.id.clone().into();
        row["direct"] = session.viewer.direct.into();
        self.add_network_path(session, &mut row);
        Some(row)
    }
}

fn is_known(sessions: &HashMap<String, Arc<Session>>, session: &Session) -> bool {
    sessions
        .get(&session.id)
        .is_some_and(|current| std::ptr::eq(&**current, session))
}

/// How the viewer was reached when it joined.
fn last_known_path(viewer: &TailNode) -> Option<String> {
    let present = |text: &Option<String>| {
        text.as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    if present(&viewer.cur_addr).is_some() {
        return Some("direct".into());
    }
    present(&viewer.relay).map(|region| format!("relay:{region}"))
}

impl SessionOwner for Inner {
    fn finished(&self, session: &Session) {
        let (engine, id) = (self.this.clone(), session.id.clone());
        // Closing waits for the thread this may be called from.
        spawn("remota-close", move || {
            if let Some(engine) = engine.upgrade() {
                engine.close(&id);
            }
        });
    }

    fn capture_stopped(&self) {
        self.schedule_capture_restart();
    }

    fn started(&self) {
        *self.last_session_error.lock() = None;
    }

    fn failed(&self, error: &PlatformError) {
        *self.last_session_error.lock() = Some(error.message.clone());
    }
}

impl MediaHost for MediaEngine {
    fn set_events(&self, events: MediaEvents) {
        *self.inner.events.lock() = Some(events);
    }

    fn supported_codecs(&self) -> Vec<String> {
        let codecs: &[&str] = if hevc_supported() {
            &["H265", "H264"]
        } else {
            &["H264"]
        };
        codecs.iter().map(|codec| (*codec).into()).collect()
    }

    fn session_count(&self) -> usize {
        self.inner.sessions.lock().len()
    }

    fn last_session_error(&self) -> Option<String> {
        self.inner.last_session_error.lock().clone()
    }

    fn set_last_session_error(&self, error: Option<String>) {
        *self.inner.last_session_error.lock() = error;
    }

    fn session_summaries(&self) -> Vec<Value> {
        self.inner
            .all_sessions()
            .iter()
            .filter_map(|session| self.inner.summary(session))
            .collect()
    }

    fn is_controlled_by(&self, node_id: &str) -> bool {
        self.inner
            .any_viewer(|viewer| viewer.node.as_ref().is_some_and(|node| node.id == node_id))
    }

    fn has_viewer(&self, address: Option<&str>) -> bool {
        address.is_some_and(|address| {
            self.inner
                .any_viewer(|viewer| viewer.has_tailnet_address(address))
        })
    }

    fn end_direct_viewers(&self) {
        for session in self.inner.all_sessions() {
            if session.viewer.direct {
                self.inner.close(&session.id);
            }
        }
    }

    fn end_viewers(&self, address: Option<&str>) {
        let Some(address) = address else { return };
        for session in self.inner.all_sessions() {
            if session.viewer.has_tailnet_address(address) {
                session.transport.send_text("direction-switched");
                self.inner.close(&session.id);
            }
        }
    }

    fn session_access(
        &self,
        session_id: &str,
        caller_ip: Option<&str>,
        direct: bool,
    ) -> SessionAccess {
        let Some(session) = self.inner.session(session_id) else {
            return SessionAccess::NotFound;
        };
        let viewer = &session.viewer;
        let Some(caller) = caller_ip.filter(|_| viewer.direct == direct) else {
            return SessionAccess::Forbidden;
        };
        let is_owner = viewer.owner_client_ip.as_deref() == Some(caller)
            || viewer
                .tailnet_addresses()
                .any(|ip| ip.to_lowercase() == caller);
        if is_owner {
            SessionAccess::Allowed
        } else {
            SessionAccess::Forbidden
        }
    }

    fn answer(&self, offer: OfferRequest) -> Result<OfferAnswer> {
        self.inner.answer(&offer)
    }

    fn update_stream(&self, session_id: &str, update: StreamUpdate) -> Result<bool> {
        let Some(session) = self.inner.session(session_id) else {
            return Ok(false);
        };
        let fps = update.fps.map(i64::from);
        let update_transport = || {
            session
                .transport
                .update(update.max_bitrate_mbps, update.update_bitrate, fps)
        };
        if fps.is_none() && update.show_cursor.is_none() {
            return Ok(update_transport());
        }
        session.change(
            || self.inner.is_current(&session),
            update_transport,
            || {
                session
                    .update_capture(fps, update.show_cursor)
                    .map(|()| true)
            },
        )
    }

    fn switch_display(
        &self,
        session_id: &str,
        display: DisplayId,
        update: StreamUpdate,
    ) -> Result<bool> {
        let Some(session) = self.inner.session(session_id) else {
            return Ok(false);
        };
        let fps = update.fps.map(i64::from);
        let is_current = || self.inner.is_current(&session);
        session.change(
            is_current,
            || true,
            || {
                session.show_display(display, fps, update.show_cursor)?;
                let updated = is_current()
                    && session.transport.update(
                        update.max_bitrate_mbps,
                        update.update_bitrate,
                        fps,
                    );
                if updated {
                    session.confirm_display(display);
                }
                Ok(updated)
            },
        )
    }

    fn refresh_display_geometry(&self, display: DisplayId) {
        for session in self.inner.all_sessions() {
            if session.display() != display {
                continue;
            }
            let refreshed = session.change(
                || self.inner.is_current(&session),
                || true,
                || session.refresh_geometry().map(|()| true),
            );
            if let Err(error) = refreshed {
                log::debug!("Display geometry: {error}");
            }
        }
    }

    fn enable_audio(&self, session_id: &str, sdp: &str) -> Result<Option<String>> {
        let Some(session) = self.inner.session(session_id) else {
            return Ok(None);
        };
        let answer = session.transport.renegotiate_sound(sdp)?;
        Ok(answer.filter(|_| self.inner.session(session_id).is_some()))
    }

    fn stats(&self, session_id: &str) -> Option<Value> {
        let session = self.inner.session(session_id)?;
        let mut stats = session.transport.stats();
        if !self.inner.is_current(&session) {
            return None;
        }
        self.inner.add_network_path(&session, &mut stats);
        Some(stats)
    }

    fn close(&self, session_id: &str) {
        self.inner.close(session_id);
    }

    fn broadcast_text(&self, text: &str) {
        for session in self.inner.all_sessions() {
            session.transport.send_text(text);
        }
    }

    fn broadcast_binary(&self, data: &[u8]) {
        for session in self.inner.all_sessions() {
            session.transport.send_binary(data);
        }
    }
}

#[cfg(test)]
mod tests;
