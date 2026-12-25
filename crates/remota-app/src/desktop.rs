//! What the window needs from the host, and opening other computers' desktops.

use std::sync::Arc;
use std::time::Duration;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSAlertStyle, NSPasteboard, NSPasteboardTypeString, NSWorkspace};
use objc2_foundation::{NSDictionary, NSString, NSURL, NSUserDefaults, ns_string};
use parking_lot::Mutex;
use remota_core::brand;
use remota_core::peers::{DesktopPeer, WakeResult};
use remota_core::traits::{MediaHost, SystemHost, TailnetHost};
use remota_host::direct::DirectAddresses;
use remota_macos::input::{self, DaemonStatus};
use remota_macos::main_thread::run_async;
use remota_macos::system::{MacSystem, permissions};
use remota_tailnet::{RecentPeers, node_url};
use remota_ui::{
    Completion, DirectChange, DirectInterface, ErrorReport, HubHost, LocalStatus, Permission,
    Progress, ServiceError, ServiceStatus, ShareTab, TailnetStatus, UpdateRelease, UpdaterState,
    WakeRequest, alert, t,
};

use crate::app::with_hub;
use crate::host::{Host, LocalAddresses};
use crate::login_item;
use crate::viewer::{Opened, open_viewer};

/// Node id to host name of every desktop opened before.
const RECENT_PEERS_KEY: &str = "RecentDesktopHostNames";
const SHARE_TAB_KEY: &str = "ShareTab";

pub struct Desktop {
    pub host: Arc<Host>,
    peers: Mutex<Vec<DesktopPeer>>,
    /// Ids of peers whose viewer is being opened.
    opening: Mutex<Vec<String>>,
}

impl Desktop {
    pub fn new(host: Arc<Host>) -> Self {
        Self {
            host,
            peers: Mutex::default(),
            opening: Mutex::default(),
        }
    }

    pub fn peers(&self) -> Vec<DesktopPeer> {
        self.peers.lock().clone()
    }

    pub fn set_peers(&self, peers: &[DesktopPeer]) {
        *self.peers.lock() = peers.to_vec();
    }

    /// Searches from scratch, asking Tailscale first. Blocks.
    pub fn find_peers(&self) -> Result<Vec<DesktopPeer>, String> {
        self.host
            .tailnet
            .discover(&recent_peers(), None, None)
            .map_err(|e| e.message)
    }

    /// Opens a peer's viewer; `fallback_name` is shown when the peer is no longer listed.
    pub fn open(self: &Arc<Self>, id: String, fallback_name: String) {
        {
            let mut opening = self.opening.lock();
            if opening.contains(&id) {
                return;
            }
            opening.push(id.clone());
        }
        self.show_opening();
        let this = self.clone();
        std::thread::spawn(move || {
            let url = this.host.tailnet.nodes().and_then(|nodes| {
                nodes
                    .iter()
                    .find(|node| node.id == id && node.online)
                    .and_then(node_url)
                    .ok_or_else(|| remota_core::PlatformError::internal("The device is offline."))
            });
            match url {
                Ok(url) => run_async(move |_| this.open_page(id, fallback_name, url)),
                Err(error) => {
                    this.finish_opening(&id);
                    run_async(move |mtm| this.report_failure(mtm, &fallback_name, error.message));
                }
            }
        });
    }

    fn open_page(self: Arc<Self>, id: String, fallback_name: String, url: String) {
        let peer = self.peers.lock().iter().find(|peer| peer.id == id).cloned();
        let name = peer
            .as_ref()
            .map_or(fallback_name, |peer| peer.name.clone());
        let page = url.clone();
        open_viewer(&url, &name, move |opened| {
            // A page that is already open answers at once; a new one needs time to connect.
            let settle = match opened {
                Opened::No => return self.finish_opening(&id),
                Opened::ExistingWindow => Duration::from_millis(500),
                Opened::NewWindow => Duration::from_secs(3),
            };
            remember_peer(&id, peer.and_then(|peer| peer.host_name).as_deref());
            set_viewing(id.clone(), true);
            let check = move || {
                if let Some(viewing) = self.host.tailnet.probe_viewing(&page) {
                    set_viewing(id.clone(), viewing);
                }
                self.finish_opening(&id);
            };
            std::thread::spawn(move || {
                std::thread::sleep(settle);
                check();
            });
        });
    }

    fn finish_opening(&self, id: &str) {
        self.opening.lock().retain(|open| open != id);
        self.show_opening();
    }

    pub fn show_opening(&self) {
        let ids = self.opening.lock().clone();
        with_hub(move |hub| hub.set_connecting_peers(ids));
    }

    fn report_failure(&self, mtm: MainThreadMarker, name: &str, error: String) {
        let tailnet = &self.host.tailnet;
        let status = format!(
            "peer={name}, tailscaleConnected={}, networkError={}",
            tailnet.access().is_some(),
            tailnet.network_error().as_deref().unwrap_or("none")
        );
        let report = ErrorReport {
            tag: "open-peer-failed",
            title: t("alert.openFailed", &[("name", name)]),
            summary: t("alert.checkTailscale", &[]),
            context: format!("Open remote desktop ({name})"),
            raw_error: error,
            status,
        };
        alert::present_error(mtm, report, copy_text);
    }
}

fn set_viewing(id: String, viewing: bool) {
    with_hub(move |hub| hub.set_peer_viewing(&id, viewing));
}

fn recent_peers() -> RecentPeers {
    let stored = NSUserDefaults::standardUserDefaults()
        .dictionaryForKey(&NSString::from_str(RECENT_PEERS_KEY));
    let Some(stored) = stored else {
        return RecentPeers::default();
    };
    let (ids, names) = stored.to_vecs();
    let text = |name: Retained<AnyObject>| name.downcast::<NSString>().ok().map(|n| n.to_string());
    ids.into_iter()
        .zip(names)
        .filter_map(|(id, name)| Some((id.to_string(), text(name)?)))
        .collect()
}

fn remember_peer(id: &str, host_name: Option<&str>) {
    let mut recent = recent_peers();
    recent.insert(id.to_owned(), host_name.unwrap_or_default().to_owned());
    let (ids, names): (Vec<_>, Vec<_>) = recent
        .iter()
        .map(|(id, name)| (NSString::from_str(id), NSString::from_str(name)))
        .unzip();
    let ids: Vec<&NSString> = ids.iter().map(|id| &**id).collect();
    let stored = NSDictionary::from_retained_objects(&ids, &names);
    // SAFETY: a dictionary of strings is a property list.
    unsafe {
        NSUserDefaults::standardUserDefaults()
            .setObject_forKey(Some(&stored), &NSString::from_str(RECENT_PEERS_KEY));
    }
}

fn copy_text(text: &str) {
    let board = NSPasteboard::generalPasteboard();
    board.clearContents();
    // SAFETY: the type is a system constant.
    board.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
}

fn daemon_status() -> ServiceStatus {
    match input::daemon_status() {
        DaemonStatus::NotRegistered => ServiceStatus::NotRegistered,
        DaemonStatus::Enabled => ServiceStatus::Enabled,
        DaemonStatus::RequiresApproval => ServiceStatus::RequiresApproval,
        DaemonStatus::NotFound => ServiceStatus::NotFound,
        DaemonStatus::Unknown(raw) => ServiceStatus::Unknown(raw),
    }
}

impl HubHost for Desktop {
    fn local_status(&self) -> LocalStatus {
        let controller = &self.host.controller;
        LocalStatus {
            device_name: MacSystem.device_name(),
            display_error: controller.display_error(),
            screen_recording: permissions::granted(permissions::Permission::Screen),
            accessibility: permissions::granted(permissions::Permission::Control),
            launch_at_login: login_item::status(),
            remote_unlock: daemon_status(),
            connections: self.host.media.session_count(),
            direct: controller.direct_config(),
            direct_error: (self.host.startup_error()).or_else(|| controller.direct_error()),
            direct_interfaces: LocalAddresses
                .interfaces()
                .into_iter()
                .map(|i| DirectInterface {
                    address: i.address,
                    label: i.label,
                })
                .collect(),
        }
    }

    fn tailnet_status(&self) -> TailnetStatus {
        let host = &self.host;
        TailnetStatus {
            url: host.tailnet.access().map(|a| a.url),
            error: host
                .startup_error()
                .or_else(|| host.tailnet.network_error()),
        }
    }

    fn device_type(&self) -> &'static str {
        MacSystem.device_type()
    }

    fn is_controlled_by(&self, peer_id: &str) -> bool {
        self.host.media.is_controlled_by(peer_id)
    }

    fn update_direct(&self, change: DirectChange, done: Completion<Result<(), String>>) {
        let mut request = remota_host::DirectChange::default();
        match change {
            DirectChange::Enabled(enabled) => request.enabled = Some(enabled),
            DirectChange::Port(port) => request.port = Some(port),
            DirectChange::RotateToken => request.rotate_token = true,
        }
        let host = self.host.clone();
        std::thread::spawn(move || {
            done(
                host.controller
                    .update_direct(request)
                    .map(drop)
                    .map_err(|e| e.message),
            );
        });
    }

    fn sync_tailnet(&self, done: Completion<()>) {
        let host = self.host.clone();
        std::thread::spawn(move || {
            host.sync_tailnet();
            done(());
        });
    }

    fn discover_peers(
        &self,
        partial: Option<Progress<Vec<DesktopPeer>>>,
        done: Completion<Result<Vec<DesktopPeer>, String>>,
    ) {
        let tailnet = self.host.tailnet.clone();
        std::thread::spawn(move || {
            let nodes = tailnet.access().map(|access| access.peers);
            let report =
                partial.map(|partial| move |found: &[DesktopPeer]| partial(found.to_vec()));
            let report = report
                .as_ref()
                .map(|report| report as &(dyn Fn(&[DesktopPeer]) + Sync));
            let found = tailnet.discover(&recent_peers(), nodes.as_deref(), report);
            done(found.map_err(|error| error.message));
        });
    }

    fn peers_updated(&self, peers: &[DesktopPeer]) {
        self.set_peers(peers);
    }

    fn probe_viewing(&self, peer_url: &str, done: Completion<Option<bool>>) {
        let (tailnet, url) = (self.host.tailnet.clone(), peer_url.to_owned());
        std::thread::spawn(move || done(tailnet.probe_viewing(&url)));
    }

    fn open_peer(&self, peer: &DesktopPeer) {
        let (id, name) = (peer.id.clone(), peer.name.clone());
        crate::app::with_desktop(move |desktop| desktop.open(id, name));
    }

    fn wake_peer(&self, request: WakeRequest, done: Completion<Result<WakeResult, String>>) {
        let tailnet = self.host.tailnet.clone();
        std::thread::spawn(move || {
            let WakeRequest {
                peer,
                peers,
                local_name,
            } = request;
            let woken = tailnet.wake_interfaces(&peer.lan, None, &peers, &local_name);
            done(woken.map_err(|error| error.message));
        });
    }

    fn request_permission(&self, permission: Permission) {
        MacSystem.request_permission(match permission {
            Permission::ScreenRecording => permissions::Permission::Screen,
            Permission::Accessibility => permissions::Permission::Control,
        });
        self.host.controller.invalidate_system_status();
    }

    fn set_launch_at_login(&self, enabled: bool, done: Completion<Result<(), ServiceError>>) {
        let host = self.host.clone();
        std::thread::spawn(move || {
            let result = login_item::set_enabled(enabled);
            host.controller.invalidate_system_status();
            done(result);
        });
    }

    fn set_remote_unlock(&self, enabled: bool, done: Completion<Result<(), ServiceError>>) {
        std::thread::spawn(move || {
            done(
                input::set_daemon_enabled(enabled).map_err(|error| ServiceError {
                    domain: brand::APP_NAME.into(),
                    code: isize::from(error.status.cast_signed()),
                    message: error.message,
                }),
            );
        });
    }

    fn remote_unlock_plist(&self) -> String {
        input::daemon_plist_name()
    }

    fn open_login_items_settings(&self) {
        login_item::open_settings();
    }

    // Remota has no update feed yet (ADR-005).

    fn updater_state(&self) -> UpdaterState {
        UpdaterState::Idle
    }

    fn app_version(&self) -> String {
        brand::VERSION.into()
    }

    fn check_for_updates(&self) {
        run_async(|mtm| {
            let text = [
                "Updates",
                "This build of Remota does not check for updates.",
            ];
            let button = ("OK", Some(alert::RETURN_KEY));
            alert::present(
                mtm,
                "update-info",
                NSAlertStyle::Informational,
                text,
                &[button],
                drop,
            );
        });
    }

    fn check_for_updates_if_stale(&self) {}

    fn install_update(&self, _: &UpdateRelease) {}

    fn retry_update(&self) {}

    fn copy_text(&self, text: &str) {
        copy_text(text);
    }

    fn open_url(&self, url: &str) {
        if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
            NSWorkspace::sharedWorkspace().openURL(&url);
        }
    }

    fn saved_share_tab(&self) -> ShareTab {
        let saved = NSUserDefaults::standardUserDefaults()
            .stringForKey(&NSString::from_str(SHARE_TAB_KEY))
            .map(|tab| tab.to_string());
        if saved.as_deref() == Some("direct") {
            ShareTab::Direct
        } else {
            ShareTab::Tailscale
        }
    }

    fn save_share_tab(&self, tab: ShareTab) {
        let value = match tab {
            ShareTab::Direct => ns_string!("direct"),
            ShareTab::Tailscale => ns_string!("tailscale"),
        };
        // SAFETY: a string is a property list.
        unsafe {
            NSUserDefaults::standardUserDefaults()
                .setObject_forKey(Some(value), &NSString::from_str(SHARE_TAB_KEY));
        }
    }
}
