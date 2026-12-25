//! The window's view model: reads the host, keeps [`HubState`], and carries out the user's actions.
//!
//! Used on the main thread only. It is `Sync` just so completions can find their way back.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use remota_core::peers::{DesktopPeer, WakeResult};

use crate::host::{
    Completion, DirectChange, ErrorReport, HubHost, Permission, Progress, ServiceError,
    ServiceStatus, ShareTab, WakeRequest,
};
use crate::state::{AiCopyTarget, HubState, WakeFeedback, is_missing_relay_error};
use crate::{lang, troubleshoot};

const COPIED_FOR: Duration = Duration::from_millis(1600);
const PEER_COPIED_FOR: Duration = Duration::from_millis(1500);
const AI_COPIED_FOR: Duration = Duration::from_secs(2);
const WAKE_SENT_FOR: Duration = Duration::from_secs(4);
const WAKE_FAILED_FOR: Duration = Duration::from_secs(5);

pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// The main thread's queue and the alerts, replaced by a fake in unit tests.
pub(crate) trait Shell: Send + Sync {
    /// Runs `job` on the main thread after the current event.
    fn post(&self, job: Job);
    fn post_after(&self, delay: Duration, job: Job);
    fn present_error(&self, report: ErrorReport);
}

type Observer = Arc<dyn Fn(HubState) + Send + Sync>;

pub(crate) struct HubViewModel {
    pub(crate) host: Arc<dyn HubHost>,
    shell: Arc<dyn Shell>,
    this: Weak<Self>,
    observer: Mutex<Option<Observer>>,
    data: Mutex<Data>,
}

#[derive(Default)]
struct Data {
    /// `language`, `incoming_peers`, `updater` and `app_version` are filled in by `state()`.
    shown: HubState,
    direct_in_flight: bool,
    wanted_direct: Option<bool>,
    refreshing_peers: bool,
    viewing_epoch: u64,
    viewing_updates: HashMap<String, (bool, u64)>,
    timer_epochs: HashMap<Timer, u64>,
}

/// Feedback that goes away by itself. Starting a timer again cancels the one before.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Timer {
    Copied,
    DirectCopied,
    PeerCopied,
    AiCopied,
    Wake(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Service {
    LaunchAtLogin,
    RemoteUnlock,
}

impl HubViewModel {
    pub fn new(host: Arc<dyn HubHost>, shell: Arc<dyn Shell>) -> Arc<Self> {
        let model = Arc::new_cyclic(|this| {
            let mut data = Data::default();
            data.shown.share_tab = host.saved_share_tab();
            Self {
                host,
                shell,
                this: this.clone(),
                observer: Mutex::default(),
                data: Mutex::new(data),
            }
        });
        model.refresh_local();
        model
    }

    /// Called on the main thread after every change.
    pub fn observe(&self, observer: impl Fn(HubState) + Send + Sync + 'static) {
        *self.observer.lock() = Some(Arc::new(observer));
    }

    pub fn state(&self) -> HubState {
        let mut state = self.data.lock().shown.clone();
        state.language = lang::resolved_code();
        state.incoming_peers = state
            .peers
            .iter()
            .filter(|peer| self.host.is_controlled_by(&peer.id))
            .map(|peer| peer.id.clone())
            .collect();
        state.updater = self.host.updater_state();
        state.app_version = self.host.app_version();
        state
    }

    pub fn notify(&self) {
        // Cloned so that neither lock is held while the window renders.
        let observer = self.observer.lock().clone();
        if let Some(observer) = observer {
            observer(self.state());
        }
    }

    /// Applies any number of changes and reports them at most once.
    fn update<R>(&self, change: impl FnOnce(&mut Data) -> R) -> R {
        let (result, changed) = {
            let mut data = self.data.lock();
            let before = data.shown.clone();
            let result = change(&mut data);
            (result, data.shown != before)
        };
        if changed {
            self.notify();
        }
        result
    }

    /// Wraps `f` so that a host may call it from any thread and it still runs on the main one.
    fn on_main<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Self, T) + Send + 'static,
    ) -> Completion<T> {
        let (this, shell) = (self.this.clone(), self.shell.clone());
        Box::new(move |value| {
            shell.post(Box::new(move || {
                if let Some(model) = this.upgrade() {
                    f(&model, value);
                }
            }));
        })
    }

    fn cancel(&self, timer: &Timer) -> u64 {
        let mut data = self.data.lock();
        let epoch = data.timer_epochs.entry(timer.clone()).or_default();
        *epoch += 1;
        *epoch
    }

    fn start(&self, timer: Timer, delay: Duration, f: impl FnOnce(&Self) + Send + 'static) {
        let epoch = self.cancel(&timer);
        let this = self.this.clone();
        self.shell.post_after(
            delay,
            Box::new(move || {
                let Some(model) = this.upgrade() else { return };
                let current = model.data.lock().timer_epochs.get(&timer) == Some(&epoch);
                if current {
                    f(&model);
                }
            }),
        );
    }

    // --- This Mac ---

    pub fn refresh_local(&self) {
        let local = self.host.local_status();
        let tailnet = self.host.tailnet_status();
        let first_viewer = self.update(|data| {
            let direct_in_flight = data.direct_in_flight;
            let shown = &mut data.shown;
            let first_viewer = shown.connections == 0 && local.connections > 0;
            shown.device_name = local.device_name;
            shown.remote_url = tailnet.url;
            shown.network_error = tailnet.error;
            shown.display_error = local.display_error;
            shown.screen_recording = local.screen_recording;
            shown.accessibility = local.accessibility;
            shown.launch_at_login = local.launch_at_login == ServiceStatus::Enabled;
            shown.remote_unlock = local.remote_unlock == ServiceStatus::Enabled;
            shown.connections = local.connections;
            // While a change is on its way the switch shows what the user asked for.
            let enabled = if direct_in_flight {
                shown.direct.enabled
            } else {
                local.direct.enabled
            };
            shown.direct = local.direct;
            shown.direct.enabled = enabled;
            shown.direct_error = local.direct_error;
            shown.direct_interfaces = local.direct_interfaces;
            shown.selected_direct_address = shown
                .selected_interface()
                .map(|i| i.address.clone())
                .unwrap_or_default();
            first_viewer
        });
        if first_viewer {
            self.host.check_for_updates_if_stale();
        }
    }

    pub fn request_permission(&self, permission: Permission) {
        self.host.request_permission(permission);
        self.refresh_local();
    }

    pub fn select_tab(&self, tab: ShareTab) {
        self.host.save_share_tab(tab);
        self.update(|data| data.shown.share_tab = tab);
    }

    pub fn copy_url(&self) {
        let Some(url) = self.data.lock().shown.remote_url.clone() else {
            return;
        };
        self.host.copy_text(&url);
        self.update(|data| data.shown.copied = true);
        self.start(Timer::Copied, COPIED_FOR, |model| {
            model.update(|data| data.shown.copied = false);
        });
    }

    pub fn copy_for_ai(&self, target: AiCopyTarget) {
        let shown = self.data.lock().shown.clone();
        let url = shown.remote_url.as_deref().unwrap_or("none");
        let (enabled, port) = (shown.direct.enabled, shown.direct.port);
        let (context, error, status) = match target {
            AiCopyTarget::Tailscale => (
                "Tailscale host setup".to_owned(),
                shown.network_error,
                format!("tailscaleURL={url}, directEnabled={enabled}, directPort={port}"),
            ),
            AiCopyTarget::Direct => (
                format!("Direct Network (port {port})"),
                shown.direct_error,
                format!(
                    "enabled={enabled}, port={port}, interfaces={}",
                    shown.direct_interfaces.len()
                ),
            ),
            AiCopyTarget::Discovery => (
                "Tailscale peer discovery".to_owned(),
                shown.discovery_error,
                format!("tailscaleURL={url}, directEnabled={enabled}"),
            ),
        };
        let Some(error) = error else { return };
        self.host
            .copy_text(&troubleshoot::prompt(&context, &error, &status));
        self.update(|data| data.shown.ai_copied = Some(target));
        self.start(Timer::AiCopied, AI_COPIED_FOR, |model| {
            model.update(|data| data.shown.ai_copied = None);
        });
    }

    // --- Direct mode ---

    /// The switch reacts at once. Flipping it again while a change is on its way only remembers
    /// the last choice, which is applied afterwards.
    pub fn set_direct_enabled(&self, enabled: bool) {
        let busy = self.update(|data| {
            data.shown.direct.enabled = enabled;
            data.wanted_direct = Some(enabled);
            std::mem::replace(&mut data.direct_in_flight, true)
        });
        if !busy {
            self.apply_wanted_direct();
        }
    }

    fn apply_wanted_direct(&self) {
        let wanted = {
            let mut data = self.data.lock();
            let wanted = data.wanted_direct.take();
            data.direct_in_flight = wanted.is_some();
            wanted
        };
        let Some(enabled) = wanted else {
            return self.refresh_local();
        };
        let done = self.on_main(|model, result: Result<(), String>| {
            match result {
                Ok(()) => {
                    let local = model.host.local_status();
                    model.update(|data| {
                        data.shown.direct.port = local.direct.port;
                        data.shown.direct.token = local.direct.token;
                        data.shown.direct_error = local.direct_error;
                    });
                }
                Err(error) => {
                    log::warn!("Direct Network: {error}");
                    model.update(|data| data.shown.direct_error = Some(error));
                }
            }
            model.apply_wanted_direct();
        });
        self.host
            .update_direct(DirectChange::Enabled(enabled), done);
    }

    pub fn rotate_direct_token(&self) {
        let done = self.on_main(|model, result: Result<(), String>| {
            if let Err(error) = result {
                log::warn!("Direct Network: {error}");
            }
            model.refresh_local();
        });
        self.host.update_direct(DirectChange::RotateToken, done);
    }

    /// Calls `done` on the main thread, with the error text if the port could not be changed.
    pub fn set_direct_port(&self, port: u16, done: impl FnOnce(Option<String>) + Send + 'static) {
        let done = self.on_main(|model, result: Result<(), String>| {
            model.refresh_local();
            done(result.err());
        });
        self.host.update_direct(DirectChange::Port(port), done);
    }

    pub fn select_direct_address(&self, address: String) {
        self.update(|data| data.shown.selected_direct_address = address);
    }

    pub fn copy_direct_url(&self) {
        let Some(url) = self.data.lock().shown.direct_share_url() else {
            return;
        };
        self.host.copy_text(&url);
        self.update(|data| data.shown.direct_copied = true);
        self.start(Timer::DirectCopied, COPIED_FOR, |model| {
            model.update(|data| data.shown.direct_copied = false);
        });
    }

    // --- Peers ---

    /// Looks for the user's other hosts, unless a search is running already. `background`
    /// searches do nothing in direct-only mode, and retry a failed search without flicker.
    pub fn refresh_peers(&self, skip_sync: bool, background: bool) {
        if background
            && self.host.tailnet_status().url.is_none()
            && self.data.lock().shown.direct.enabled
        {
            return;
        }
        self.host.check_for_updates_if_stale();
        let since = self.update(|data| {
            if std::mem::replace(&mut data.refreshing_peers, true) {
                return None;
            }
            let shown = &mut data.shown;
            let silent = background && shown.discovery_error.is_some() && shown.peers.is_empty();
            if !silent {
                shown.discovering = true;
                shown.discovery_error = None;
            }
            Some(data.viewing_epoch)
        });
        let Some(since) = since else { return };
        if skip_sync {
            self.discover(since);
        } else {
            self.host
                .sync_tailnet(self.on_main(move |model, ()| model.discover(since)));
        }
    }

    fn discover(&self, since: u64) {
        let tailnet = self.host.tailnet_status();
        if tailnet.url.is_none() {
            self.update(|data| {
                data.shown.peers.clear();
                data.shown.discovery_error = tailnet.error;
            });
            self.host.peers_updated(&[]);
            return self.finish_discovery();
        }
        let list_is_empty = self.data.lock().shown.peers.is_empty();
        let partial = list_is_empty.then(|| self.partial_results(since));
        let done = self.on_main(move |model, result: Result<Vec<DesktopPeer>, String>| {
            match result {
                Ok(found) => model.show_peers(found, since),
                Err(error) => model.update(|data| data.shown.discovery_error = Some(error)),
            }
            model.finish_discovery();
        });
        self.host.discover_peers(partial, done);
    }

    fn partial_results(&self, since: u64) -> Progress<Vec<DesktopPeer>> {
        let (this, shell) = (self.this.clone(), self.shell.clone());
        Arc::new(move |found: Vec<DesktopPeer>| {
            let this = this.clone();
            shell.post(Box::new(move || {
                let Some(model) = this.upgrade() else { return };
                let is_progress = {
                    let data = model.data.lock();
                    data.refreshing_peers && found.len() > data.shown.peers.len()
                };
                if is_progress {
                    model.show_peers(found, since);
                }
            }));
        })
    }

    fn show_peers(&self, mut found: Vec<DesktopPeer>, since: u64) {
        self.update(|data| {
            // What the search saw may be older than what we were told while it ran.
            for peer in &mut found {
                if let Some(&(viewing, epoch)) = data.viewing_updates.get(&peer.id)
                    && epoch > since
                {
                    peer.viewing = viewing;
                }
            }
            data.shown.discovery_error = None;
            data.shown.peers.clone_from(&found);
        });
        self.host.peers_updated(&found);
    }

    fn finish_discovery(&self) {
        self.update(|data| {
            data.refreshing_peers = false;
            data.shown.discovering = false;
        });
    }

    pub fn set_connecting_peers(&self, ids: Vec<String>) {
        self.update(|data| data.shown.connecting_peers = ids);
    }

    pub fn set_peer_viewing(&self, id: &str, viewing: bool) {
        let peers = self.update(|data| {
            data.viewing_epoch += 1;
            data.viewing_updates
                .insert(id.to_owned(), (viewing, data.viewing_epoch));
            let peer = data.shown.peers.iter_mut().find(|peer| peer.id == id)?;
            if peer.viewing == viewing {
                return None;
            }
            peer.viewing = viewing;
            Some(data.shown.peers.clone())
        });
        if let Some(peers) = peers {
            self.host.peers_updated(&peers);
        }
    }

    /// Asks the peers we believe to be viewing whether that is still so.
    pub fn refresh_viewing_peers(&self) {
        let peers = self.data.lock().shown.peers.clone();
        for peer in peers
            .into_iter()
            .filter(|peer| peer.available && peer.viewing)
        {
            let Some(url) = peer.url else { continue };
            let id = peer.id;
            let done = self.on_main(move |model, viewing: Option<bool>| {
                let connecting = model.data.lock().shown.connecting_peers.contains(&id);
                if let Some(viewing) = viewing.filter(|_| !connecting) {
                    model.set_peer_viewing(&id, viewing);
                }
            });
            self.host.probe_viewing(&url, done);
        }
    }

    pub fn connect(&self, peer: &DesktopPeer) {
        let connecting = self.data.lock().shown.connecting_peers.contains(&peer.id);
        if !connecting {
            self.host.open_peer(peer);
        }
    }

    pub fn copy_peer_url(&self, peer: &DesktopPeer) {
        let Some(url) = &peer.url else { return };
        self.host.copy_text(url);
        self.update(|data| data.shown.copied_peer = Some(peer.id.clone()));
        self.start(Timer::PeerCopied, PEER_COPIED_FOR, |model| {
            model.update(|data| data.shown.copied_peer = None);
        });
    }

    pub fn wake(&self, peer: &DesktopPeer) {
        if peer.available || peer.lan.is_empty() {
            return;
        }
        let id = peer.id.clone();
        self.cancel(&Timer::Wake(id.clone()));
        let request = self.update(|data| {
            let shown = &mut data.shown;
            if shown.waking_peers.contains(&id) {
                return None;
            }
            shown.waking_peers.push(id.clone());
            shown.wake_feedback.remove(&id);
            Some(WakeRequest {
                peer: peer.clone(),
                peers: shown.peers.clone(),
                local_name: shown.device_name.clone(),
            })
        });
        let Some(request) = request else { return };
        let done = self.on_main(move |model, result| model.show_wake_result(id, result));
        self.host.wake_peer(request, done);
    }

    fn show_wake_result(&self, id: String, result: Result<WakeResult, String>) {
        let sent = result.is_ok();
        let feedback = match result {
            Ok(result) => WakeFeedback {
                message: lang::t("devices.wakeSentVia", &[("host", &result.via)]),
                is_error: false,
                detail: None,
            },
            Err(error) => {
                let no_relay = is_missing_relay_error(&error);
                let key = if no_relay {
                    "devices.wakeNoRelay"
                } else {
                    "devices.wakeFailed"
                };
                let detail = (!error.is_empty()).then_some(error);
                WakeFeedback {
                    message: lang::t(key, &[]),
                    is_error: true,
                    detail,
                }
            }
        };
        self.update(|data| {
            data.shown.waking_peers.retain(|waking| *waking != id);
            data.shown.wake_feedback.insert(id.clone(), feedback);
        });
        let shown_for = if sent { WAKE_SENT_FOR } else { WAKE_FAILED_FOR };
        self.start(Timer::Wake(id.clone()), shown_for, move |model| {
            model.update(|data| data.shown.wake_feedback.remove(&id));
            if sent {
                model.refresh_peers(false, true);
            }
        });
    }

    // --- Login item and lock-screen daemon ---

    pub fn set_launch_at_login(&self, enabled: bool) {
        self.host.set_launch_at_login(
            enabled,
            self.service_changed(Service::LaunchAtLogin, enabled),
        );
    }

    pub fn set_remote_unlock(&self, enabled: bool) {
        self.host.set_remote_unlock(
            enabled,
            self.service_changed(Service::RemoteUnlock, enabled),
        );
    }

    fn service_changed(
        &self,
        service: Service,
        enabled: bool,
    ) -> Completion<Result<(), ServiceError>> {
        self.on_main(move |model, result: Result<(), ServiceError>| {
            model.report_service_problem(service, enabled, result.err());
            model.refresh_local();
        })
    }

    fn report_service_problem(&self, service: Service, enabled: bool, error: Option<ServiceError>) {
        let local = self.host.local_status();
        let login = service == Service::LaunchAtLogin;
        let status = if login {
            local.launch_at_login
        } else {
            local.remote_unlock
        };
        let needs_approval = enabled && status == ServiceStatus::RequiresApproval;
        if error.is_none() && !needs_approval {
            return;
        }
        if let Some(error) = &error {
            log::warn!(
                "{}: {error}",
                if login {
                    "Login item"
                } else {
                    "Remote unlock daemon"
                }
            );
        }
        if needs_approval {
            self.host.open_login_items_settings();
        }
        let action = if enabled { "enable" } else { "disable" };
        let mut diagnosis = format!(
            "action={action}, status={status}, inApplications={}",
            in_applications()
        );
        if !login {
            diagnosis += &format!(", plist={}", self.host.remote_unlock_plist());
        }
        let (tag, title, summary, context) = if login {
            (
                "launch-at-login-error",
                "alert.launchAtLoginFailed",
                "alert.launchAtLoginSummary",
                "Launch at Login (SMAppService.mainApp)",
            )
        } else {
            (
                "remote-unlock-error",
                "alert.remoteUnlockFailed",
                "alert.remoteUnlockSummary",
                "Remote Unlock (SMAppService.daemon)",
            )
        };
        let summary = if needs_approval {
            "alert.loginItemRequiresApproval"
        } else {
            summary
        };
        self.shell.present_error(ErrorReport {
            tag,
            title: lang::t(title, &[]),
            summary: lang::t(summary, &[]),
            context: context.to_owned(),
            raw_error: error.map_or_else(
                || {
                    "SMAppService requires user approval in System Settings (status=requiresApproval)"
                        .to_owned()
                },
                |error| error.to_string(),
            ),
            status: diagnosis,
        });
    }
}

fn in_applications() -> bool {
    std::env::current_exe().is_ok_and(|path| path.starts_with(Path::new("/Applications")))
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
