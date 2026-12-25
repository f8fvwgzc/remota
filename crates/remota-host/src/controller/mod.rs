//! Answers the HTTP API by driving the media engine, the displays, the clipboard and the tailnet.

mod content;
mod direct;
mod displays;
mod sessions;
mod wake;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use parking_lot::{FairMutex, Mutex};
use remota_core::direct::DirectNetworkConfig;
use remota_core::http::{HostHandler, HostRequest, HostResponse};
use remota_core::peers::{LanInterface, TailAccess};
use remota_core::settings::SettingsStore;
use remota_core::traits::{
    DisplayHost, DropHost, MediaEvents, MediaHost, SystemHost, TailnetHost, TransferHost,
    UpdateHost,
};
use remota_core::{PlatformError, Result, brand};
use serde_json::{Value, json};

use crate::direct::DirectAddresses;
use crate::display_changes::DisplayChanges;
use crate::status_cache::StatusCache;
use direct::DirectState;
pub(crate) use direct::invalid_port_message;
pub use direct::{ApplyDirect, DirectChange};

const DISPLAY_RESTORE_DELAY: Duration = Duration::from_secs(3);
const SYSTEM_STATUS_TTL: Duration = Duration::from_secs(2);

/// Everything the controller drives.
pub struct HostServices {
    pub media: Arc<dyn MediaHost>,
    pub displays: Arc<dyn DisplayHost>,
    pub transfer: Arc<dyn TransferHost>,
    pub drops: Arc<dyn DropHost>,
    pub system: Arc<dyn SystemHost>,
    pub updates: Arc<dyn UpdateHost>,
    pub tailnet: Arc<dyn TailnetHost>,
    pub addresses: Arc<dyn DirectAddresses>,
    /// Where LAN mode settings are saved.
    pub settings: SettingsStore,
    /// The LAN mode settings to start with, normally [`SettingsStore::load_direct`]. When they are
    /// enabled, the listener itself starts with the first [`HostController::update_direct`]. When
    /// not, leave that call out: it would save the default, which should keep following whether
    /// Tailscale is installed.
    pub direct: DirectNetworkConfig,
    /// Starts, moves or stops the LAN listener.
    pub apply_direct: ApplyDirect,
}

/// Permissions that are slow to ask the system for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemStatus {
    pub screen_recording: bool,
    pub launch_at_login: bool,
}

pub struct HostController {
    services: HostServices,
    system_status: StatusCache<SystemStatus>,
    display_changes: Arc<DisplayChanges>,
    display_error: Mutex<Option<String>>,
    direct: Mutex<DirectState>,
    /// Held for a whole LAN mode change, in order of arrival.
    direct_turn: FairMutex<()>,
}

impl HostController {
    /// Also connects the services to each other: clipboard changes go to the viewers, and the
    /// display modes are put back once the last viewer has left.
    pub fn new(services: HostServices) -> Self {
        Self::with_restore_delay(services, DISPLAY_RESTORE_DELAY)
    }

    fn with_restore_delay(services: HostServices, restore_delay: Duration) -> Self {
        let display_changes = {
            let (media, displays) = (
                Arc::downgrade(&services.media),
                Arc::clone(&services.displays),
            );
            DisplayChanges::new(
                restore_delay,
                move || {
                    media
                        .upgrade()
                        .is_none_or(|media| media.session_count() == 0)
                },
                move || displays.restore_matched_modes(),
            )
        };
        connect_events(&services, &display_changes);
        let system = Arc::clone(&services.system);
        let system_status = StatusCache::new(
            SYSTEM_STATUS_TTL,
            // A permission that was missing may just have been granted, so that is asked again.
            |status: &SystemStatus| status.screen_recording,
            move || SystemStatus {
                screen_recording: system.screen_recording_allowed(),
                launch_at_login: system.launch_at_login(),
            },
        );
        Self {
            system_status,
            display_changes,
            display_error: Mutex::new(None),
            direct: Mutex::new(DirectState::new(services.direct.clone())),
            direct_turn: FairMutex::new(()),
            services,
        }
    }

    pub fn system_status(&self) -> SystemStatus {
        self.system_status.snapshot()
    }

    /// Call after a permission or the login item may have changed.
    pub fn invalidate_system_status(&self) {
        self.system_status.invalidate();
    }

    /// Why the virtual display could not be recreated at startup.
    pub fn display_error(&self) -> Option<String> {
        self.display_error.lock().clone()
    }

    /// Recreates the saved virtual display, once at startup. A failure is kept for
    /// [`Self::display_error`] and the status payload. Not for the main thread, which another
    /// display change may be waiting for.
    pub fn restore_virtual_display(&self) -> Result<()> {
        let restored = self
            .display_changes
            .run(|| self.services.displays.restore_virtual());
        if let Err(error) = &restored {
            *self.display_error.lock() = Some(error.message.clone());
        }
        restored
    }

    fn route(&self, req: &HostRequest) -> Result<Value> {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/device") => Ok(self.device_payload(req)),
            ("GET", "/api/status") => Ok(self.status_payload(req)),
            ("GET", "/api/peers") => self.peers(req),
            ("POST", "/api/wake") => self.wake(req),
            ("GET", "/api/control-state") => Ok(json!({ "viewing": self.is_viewing(req) })),
            ("POST", "/api/control-state") => {
                self.services.media.end_viewers(req.client_ip.as_deref());
                Ok(json!({ "viewing": false }))
            }
            ("POST", "/api/update/check") => self.check_for_update(req),
            ("POST", "/api/update/install") => self.install_update(),
            ("POST", "/api/direct") => self.post_direct(req),
            ("POST", "/api/offer") => self.offer(req),
            ("DELETE", path) if let Some(id) = path.strip_prefix("/api/sessions/") => {
                self.close_session(req, id)
            }
            ("POST", path) if path.starts_with("/api/sessions/") => self.change_session(req),
            ("GET", path) if path.starts_with("/api/sessions/") && path.ends_with("/stats") => {
                self.session_stats(req)
            }
            ("GET" | "POST", "/api/drop-target") => self.drop_target(req),
            ("GET", "/api/clipboard") => {
                Ok(json!({ "text": self.services.transfer.clipboard_text() }))
            }
            ("POST", "/api/clipboard") => self.set_clipboard(req),
            ("POST", "/api/displays") => self.add_virtual_display(req),
            ("DELETE", path) if let Some(id) = path.strip_prefix("/api/displays/") => {
                self.remove_virtual_display(id)
            }
            ("POST", path) if path.starts_with("/api/displays/") && path.ends_with("/mode") => {
                self.change_display_mode(req)
            }
            _ => Err(unknown_endpoint()),
        }
    }

    /// Whether the request comes from this computer itself. A LAN mode request never counts, even
    /// from a loopback address, because a port forwarder may stand in between.
    fn is_same_device(&self, req: &HostRequest, access: Option<&TailAccess>) -> bool {
        if req.local || req.direct {
            return req.local;
        }
        let (Some(access), Some(client_ip)) = (access, &req.client_ip) else {
            return false;
        };
        access.addresses.contains(client_ip)
    }

    fn is_viewing(&self, req: &HostRequest) -> bool {
        self.services.media.has_viewer(req.client_ip.as_deref())
    }

    fn device_payload(&self, req: &HostRequest) -> Value {
        let system = &self.services.system;
        let mut payload = json!({
            "service": brand::SERVICE_ID,
            "name": system.device_name(),
            "deviceType": system.device_type(),
            "viewing": self.is_viewing(req),
        });
        if !req.direct {
            payload["lan"] = lan_payload(&self.services.tailnet.lan_interfaces());
        }
        payload
    }

    fn status_payload(&self, req: &HostRequest) -> Value {
        let HostServices {
            media,
            displays,
            system,
            updates,
            tailnet,
            ..
        } = &self.services;
        let system_status = self.system_status();
        let access = tailnet.access();
        let local_lans = tailnet.lan_interfaces();
        let mut status = json!({
            "name": system.device_name(),
            "platform": std::env::consts::OS,
            "url": access.as_ref().map(|access| &access.url),
            "sameDevice": self.is_same_device(req, access.as_ref()),
            "networkError": tailnet.network_error(),
            "displayError": self.display_error(),
            "screenRecording": system_status.screen_recording,
            "accessibility": system.accessibility_allowed(),
            "launchAtLogin": system_status.launch_at_login,
            "connections": media.session_count(),
            "sessions": media.session_summaries(),
            "displays": displays.list(),
            "codecs": media.supported_codecs(),
            "localSettings": req.local,
            "update": updates.status_payload(),
            "direct": self.direct_status_payload(req.local),
            "lan": lan_payload(&local_lans),
        });
        if !req.direct {
            let wakeable = self.wakeable_peers(&local_lans, access.as_ref());
            if !wakeable.is_empty() {
                status["wakeablePeers"] = wakeable.into();
            }
        }
        if let Some(error) = media.last_session_error() {
            status["lastSessionError"] = error.into();
        }
        status
    }

    fn check_for_update(&self, req: &HostRequest) -> Result<Value> {
        require_local(req)?;
        let updates = &self.services.updates;
        let error = updates.check();
        let mut payload = json!({ "ok": error.is_none(), "update": updates.status_payload() });
        if let Some(error) = error {
            payload["error"] = error.into();
        }
        Ok(payload)
    }

    fn install_update(&self) -> Result<Value> {
        let updates = &self.services.updates;
        if !updates.install_available() {
            return Err(PlatformError::new("No update available.", 409));
        }
        Ok(json!({ "update": updates.status_payload() }))
    }
}

impl Drop for HostController {
    /// A restore that is still waiting would keep the displays alive, and change them, after this.
    fn drop(&mut self) {
        self.display_changes.cancel_restore();
    }
}

impl HostHandler for HostController {
    fn handle(&self, request: HostRequest) -> HostResponse {
        match self.route(&request) {
            Ok(value) => HostResponse::json(&value),
            Err(error) => error.into(),
        }
    }
}

fn connect_events(services: &HostServices, display_changes: &Arc<DisplayChanges>) {
    let on_closed = Arc::downgrade(display_changes);
    let on_opened = Arc::downgrade(display_changes);
    let transfer = Arc::clone(&services.transfer);
    services.media.set_events(MediaEvents {
        on_all_sessions_closed: Arc::new(move || {
            if let Some(changes) = on_closed.upgrade() {
                changes.schedule_restore();
            }
        }),
        on_session_count_changed: Arc::new(move |count| {
            if count > 0
                && let Some(changes) = on_opened.upgrade()
            {
                changes.cancel_restore();
            }
            transfer.set_watching(count > 0);
        }),
    });
    let media = Arc::downgrade(&services.media);
    services.transfer.set_clipboard_sink(Arc::new(move |frame| {
        if let Some(media) = media.upgrade() {
            media.broadcast_binary(&frame);
        }
    }));
}

fn lan_payload(interfaces: &[LanInterface]) -> Value {
    interfaces.iter().map(LanInterface::to_value).collect()
}

fn require_local(req: &HostRequest) -> Result<()> {
    if req.local {
        Ok(())
    } else {
        Err(PlatformError::new("Local access required.", 403))
    }
}

fn require_tailnet(req: &HostRequest) -> Result<()> {
    if req.direct {
        Err(PlatformError::new("Tailnet access required.", 403))
    } else {
        Ok(())
    }
}

fn unknown_endpoint() -> PlatformError {
    PlatformError::new("Unknown endpoint.", 404)
}

/// The non-empty parts of a path, when there are exactly four, as in `/api/sessions/<id>/stats`.
fn four_parts(path: &str) -> Option<[&str; 4]> {
    let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
    parts.try_into().ok()
}
