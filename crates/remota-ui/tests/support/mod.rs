//! A host that records what the window asks for and answers when told to.

#![allow(dead_code, reason = "every user needs a different part")]

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dispatch2::DispatchQueue;
use objc2_foundation::{NSDate, NSRunLoop};
use parking_lot::{Mutex, MutexGuard};
use remota_core::direct::DirectNetworkConfig;
use remota_core::peers::{DesktopPeer, LanInterface, WakeResult};
use remota_ui::*;

pub type Discovery = (
    Option<Progress<Vec<DesktopPeer>>>,
    Completion<Result<Vec<DesktopPeer>, String>>,
);

#[derive(Default)]
pub struct FakeData {
    pub local: LocalStatus,
    pub tailnet: TailnetStatus,
    pub controlling: HashSet<String>,
    pub updater: UpdaterState,
    pub tab: ShareTab,
    pub device_type: &'static str,
    /// Found at once instead of waiting in `discoveries`.
    pub found: Option<Result<Vec<DesktopPeer>, String>>,

    /// Every request, in order.
    pub calls: Vec<String>,
    pub direct: Vec<(DirectChange, Completion<Result<(), String>>)>,
    pub syncs: Vec<Completion<()>>,
    pub discoveries: Vec<Discovery>,
    pub probes: Vec<Completion<Option<bool>>>,
    pub wakes: Vec<(WakeRequest, Completion<Result<WakeResult, String>>)>,
    pub services: Vec<Completion<Result<(), ServiceError>>>,
}

#[derive(Default)]
pub struct FakeHost(Mutex<FakeData>);

impl FakeHost {
    pub fn new(data: FakeData) -> Self {
        Self(Mutex::new(data))
    }

    pub fn data(&self) -> MutexGuard<'_, FakeData> {
        self.0.lock()
    }

    /// The requests since the last call.
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.data().calls)
    }

    fn call(&self, text: impl Into<String>) {
        self.data().calls.push(text.into());
    }
}

impl HubHost for FakeHost {
    fn local_status(&self) -> LocalStatus {
        self.data().local.clone()
    }
    fn tailnet_status(&self) -> TailnetStatus {
        self.data().tailnet.clone()
    }
    fn device_type(&self) -> &'static str {
        self.data().device_type
    }
    fn is_controlled_by(&self, peer_id: &str) -> bool {
        self.data().controlling.contains(peer_id)
    }
    fn update_direct(&self, change: DirectChange, done: Completion<Result<(), String>>) {
        self.call(format!("direct {change:?}"));
        self.data().direct.push((change, done));
    }
    fn sync_tailnet(&self, done: Completion<()>) {
        self.call("sync");
        if self.data().found.is_some() {
            return done(());
        }
        self.data().syncs.push(done);
    }
    fn discover_peers(
        &self,
        partial: Option<Progress<Vec<DesktopPeer>>>,
        done: Completion<Result<Vec<DesktopPeer>, String>>,
    ) {
        self.call(if partial.is_some() {
            "discover with progress"
        } else {
            "discover"
        });
        let found = self.data().found.clone();
        match found {
            Some(found) => done(found),
            None => self.data().discoveries.push((partial, done)),
        }
    }
    fn peers_updated(&self, peers: &[DesktopPeer]) {
        let list = peers
            .iter()
            .map(|p| format!(" {}{}", p.id, if p.viewing { "*" } else { "" }));
        self.call(format!("peers{}", list.collect::<String>()));
    }
    fn probe_viewing(&self, peer_url: &str, done: Completion<Option<bool>>) {
        self.call(format!("probe {peer_url}"));
        self.data().probes.push(done);
    }
    fn open_peer(&self, peer: &DesktopPeer) {
        self.call(format!("open {}", peer.id));
    }
    fn wake_peer(&self, request: WakeRequest, done: Completion<Result<WakeResult, String>>) {
        self.call(format!("wake {}", request.peer.id));
        self.data().wakes.push((request, done));
    }
    fn request_permission(&self, permission: Permission) {
        self.call(format!("permission {permission:?}"));
    }
    fn set_launch_at_login(&self, enabled: bool, done: Completion<Result<(), ServiceError>>) {
        self.call(format!("login {enabled}"));
        self.data().services.push(done);
    }
    fn set_remote_unlock(&self, enabled: bool, done: Completion<Result<(), ServiceError>>) {
        self.call(format!("unlock {enabled}"));
        self.data().services.push(done);
    }
    fn remote_unlock_plist(&self) -> String {
        "daemon.plist".into()
    }
    fn open_login_items_settings(&self) {
        self.call("login items settings");
    }
    fn updater_state(&self) -> UpdaterState {
        self.data().updater.clone()
    }
    fn app_version(&self) -> String {
        "0.1.0".into()
    }
    fn check_for_updates(&self) {
        self.call("check updates");
    }
    fn check_for_updates_if_stale(&self) {
        self.call("check updates if stale");
    }
    fn install_update(&self, release: &UpdateRelease) {
        self.call(format!("install {}", release.version));
    }
    fn retry_update(&self) {
        self.call("retry update");
    }
    fn copy_text(&self, text: &str) {
        self.call(format!("copy {text}"));
    }
    fn open_url(&self, url: &str) {
        self.call(format!("url {url}"));
    }
    fn saved_share_tab(&self) -> ShareTab {
        self.data().tab
    }
    fn save_share_tab(&self, tab: ShareTab) {
        self.data().tab = tab;
        self.call(format!("tab {tab:?}"));
    }
}

/// A Mac with everything set up, reachable both ways.
pub fn ready_mac() -> FakeData {
    FakeData {
        device_type: "laptop",
        local: LocalStatus {
            device_name: "Amy’s MacBook Pro".into(),
            screen_recording: true,
            accessibility: true,
            launch_at_login: ServiceStatus::Enabled,
            direct: DirectNetworkConfig {
                enabled: true,
                port: 7444,
                token: "A10B2C".into(),
            },
            direct_interfaces: vec![
                DirectInterface {
                    address: "192.168.1.10".into(),
                    label: "Wi-Fi · 192.168.1.10".into(),
                },
                DirectInterface {
                    address: "10.0.0.5".into(),
                    label: "Ethernet · 10.0.0.5".into(),
                },
            ],
            ..LocalStatus::default()
        },
        tailnet: TailnetStatus {
            url: Some("https://amys-macbook-pro.tail1234.ts.net:7443".into()),
            error: None,
        },
        ..FakeData::default()
    }
}

pub fn peer(id: &str, name: &str) -> DesktopPeer {
    DesktopPeer {
        id: id.into(),
        name: name.into(),
        available: true,
        device_type: Some("desktop".into()),
        url: Some(format!("https://{id}.tail1234.ts.net:7443")),
        ..DesktopPeer::default()
    }
}

/// One peer in each state the list can show. `now` is in seconds since the Unix epoch.
pub fn sample_peers(now: f64) -> Vec<DesktopPeer> {
    let lan = LanInterface {
        name: "en0".into(),
        mac: "AA:BB:CC:DD:EE:FF".into(),
        ip: "192.168.1.50".into(),
        broadcast: "192.168.1.255".into(),
        subnet: "192.168.1.0/24".into(),
    };
    let asleep = |id, name, seconds: f64| DesktopPeer {
        available: false,
        last_seen: Some(now - seconds),
        ..peer(id, name)
    };
    vec![
        DesktopPeer {
            latency_ms: Some(12),
            ..peer("studio", "Studio Mac")
        },
        DesktopPeer {
            latency_ms: Some(95),
            network_path: Some("relay:tok".into()),
            viewing: true,
            ..peer("workstation", "Workstation")
        },
        DesktopPeer {
            lan: vec![lan],
            ..asleep("living-room", "Living Room", 7200.0)
        },
        asleep("office", "Office iMac", 900.0),
        DesktopPeer {
            device_type: Some("laptop".into()),
            ..peer("laptop", "Laptop")
        },
    ]
}

/// Runs the main queue until nothing that was started by now is left on it.
pub fn settle() {
    // Each round runs what the one before posted. Nothing takes more hops than this.
    for _ in 0..8 {
        let done = Arc::new(AtomicBool::new(false));
        let mark = done.clone();
        DispatchQueue::main().exec_async(move || mark.store(true, Ordering::Relaxed));
        while !done.load(Ordering::Relaxed) {
            let soon = NSDate::dateWithTimeIntervalSinceNow(0.01);
            NSRunLoop::mainRunLoop().runUntilDate(&soon);
        }
    }
}
