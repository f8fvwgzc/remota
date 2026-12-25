//! In-memory services for tests. They share one call log and can be told to fail.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};
use std::{fs, io};

use parking_lot::Mutex;
use remota_core::peers::{CachedPeerWol, LanInterface, TailAccess, TailLink, TailNode, WakeResult};
use remota_core::settings::LocalKeyStore;
use remota_core::traits::*;
use remota_core::{PlatformError, Result};
use serde_json::{Value, json};

use crate::cli::CliPlatform;
use crate::direct::{DirectAddresses, DirectInterface};

pub const MAIN: DisplayId = 1;
pub const VIRTUAL: DisplayId = 9;

/// Polls for up to five seconds.
pub fn wait_until(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let name = format!("remota-host-{}", LocalKeyStore::generate_key().unwrap());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The calls made to every fake, in order, and the failures planned for them.
#[derive(Default)]
pub struct Script {
    calls: Mutex<Vec<String>>,
    failures: Mutex<HashMap<&'static str, PlatformError>>,
}

impl Script {
    pub fn fail(&self, method: &'static str, error: PlatformError) {
        self.failures.lock().insert(method, error);
    }

    pub fn recover(&self) {
        self.failures.lock().clear();
    }

    /// Returns the calls since the last time, and forgets them.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock())
    }

    pub fn contains(&self, call: &str) -> bool {
        self.calls.lock().iter().any(|c| c == call)
    }

    pub fn note(&self, call: impl Into<String>) {
        self.calls.lock().push(call.into());
    }

    pub fn call(&self, method: &'static str, args: impl std::fmt::Display) -> Result<()> {
        self.note(format!("{method} {args}").trim_end());
        self.failures
            .lock()
            .get(method)
            .cloned()
            .map_or(Ok(()), Err)
    }
}

struct Session {
    direct: bool,
    owner: Option<String>,
}

/// Remembers who opened each session, as the media engine does.
#[derive(Default)]
pub struct FakeMedia {
    pub script: Arc<Script>,
    sessions: Mutex<BTreeMap<String, Session>>,
    opened: AtomicUsize,
    events: Mutex<Option<MediaEvents>>,
    last_error: Mutex<Option<String>>,
    pub offers: Mutex<Vec<OfferRequest>>,
    /// Runs during the next `answer`, before the session is there.
    pub before_open: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub updates: Mutex<Vec<StreamUpdate>>,
    pub broadcasts: Mutex<Vec<Vec<u8>>>,
}

impl FakeMedia {
    pub fn new(script: Arc<Script>) -> Self {
        Self {
            script,
            ..Default::default()
        }
    }

    fn changed(&self) {
        let events = self.events.lock().clone();
        let count = self.session_count();
        if let Some(events) = events {
            (events.on_session_count_changed)(count);
            if count == 0 {
                (events.on_all_sessions_closed)();
            }
        }
    }

    fn has(&self, id: &str) -> bool {
        self.sessions.lock().contains_key(id)
    }
}

impl MediaHost for FakeMedia {
    fn set_events(&self, events: MediaEvents) {
        *self.events.lock() = Some(events);
    }
    fn supported_codecs(&self) -> Vec<String> {
        vec!["h264".into(), "hevc".into()]
    }
    fn session_count(&self) -> usize {
        self.sessions.lock().len()
    }
    fn last_session_error(&self) -> Option<String> {
        self.last_error.lock().clone()
    }
    fn set_last_session_error(&self, error: Option<String>) {
        *self.last_error.lock() = error;
    }
    fn session_summaries(&self) -> Vec<Value> {
        self.sessions
            .lock()
            .keys()
            .map(|id| json!({ "id": id }))
            .collect()
    }
    fn is_controlled_by(&self, _: &str) -> bool {
        false
    }
    fn has_viewer(&self, address: Option<&str>) -> bool {
        self.sessions
            .lock()
            .values()
            .any(|s| address.is_some() && s.owner.as_deref() == address)
    }
    fn end_direct_viewers(&self) {
        self.script.note("end_direct_viewers");
        self.sessions.lock().retain(|_, session| !session.direct);
        self.changed();
    }
    fn end_viewers(&self, address: Option<&str>) {
        self.script.note(format!("end_viewers {address:?}"));
    }
    fn session_access(&self, id: &str, caller_ip: Option<&str>, direct: bool) -> SessionAccess {
        match self.sessions.lock().get(id) {
            None => SessionAccess::NotFound,
            Some(s)
                if s.direct == direct && caller_ip.is_some() && s.owner.as_deref() == caller_ip =>
            {
                SessionAccess::Allowed
            }
            Some(_) => SessionAccess::Forbidden,
        }
    }
    fn answer(&self, offer: OfferRequest) -> Result<OfferAnswer> {
        self.script.call("answer", "")?;
        let before_open = self.before_open.lock().take();
        if let Some(before_open) = before_open {
            before_open();
        }
        let session_id = format!("session-{}", self.opened.fetch_add(1, SeqCst) + 1);
        let session = Session {
            direct: offer.direct,
            owner: offer.owner_client_ip.clone(),
        };
        self.sessions.lock().insert(session_id.clone(), session);
        self.offers.lock().push(offer);
        self.changed();
        Ok(OfferAnswer {
            session_id,
            sdp: "answer".into(),
        })
    }
    fn update_stream(&self, id: &str, update: StreamUpdate) -> Result<bool> {
        self.script.call("update_stream", id)?;
        self.updates.lock().push(update);
        Ok(self.has(id))
    }
    fn switch_display(&self, id: &str, display: DisplayId, update: StreamUpdate) -> Result<bool> {
        self.script
            .call("switch_display", format!("{id} {display}"))?;
        self.updates.lock().push(update);
        Ok(self.has(id))
    }
    fn refresh_display_geometry(&self, display: DisplayId) {
        self.script
            .note(format!("refresh_display_geometry {display}"));
    }
    fn enable_audio(&self, id: &str, sdp: &str) -> Result<Option<String>> {
        self.script.call("enable_audio", format!("{id} {sdp}"))?;
        Ok(self.has(id).then(|| "audio answer".into()))
    }
    fn stats(&self, id: &str) -> Option<Value> {
        self.has(id).then(|| json!({ "fps": 60 }))
    }
    fn close(&self, id: &str) {
        self.script.note(format!("close {id}"));
        if self.sessions.lock().remove(id).is_some() {
            self.changed();
        }
    }
    fn broadcast_text(&self, _: &str) {}
    fn broadcast_binary(&self, data: &[u8]) {
        self.broadcasts.lock().push(data.to_vec());
    }
}

/// One real display, `main-uuid`, and a virtual one once it is added.
#[derive(Default)]
pub struct FakeDisplays {
    pub script: Arc<Script>,
    pub has_virtual: AtomicBool,
    /// Makes the virtual display vanish as soon as it is added.
    pub loses_virtual: AtomicBool,
}

fn size_text(size: DisplaySize) -> String {
    let rate = size
        .refresh_rate
        .map(|rate| format!("@{rate}"))
        .unwrap_or_default();
    format!("{}x{} hidpi={}{rate}", size.width, size.height, size.hi_dpi)
}

impl DisplayHost for FakeDisplays {
    fn list(&self) -> Vec<Value> {
        [MAIN, VIRTUAL]
            .into_iter()
            .filter_map(|id| self.row(id))
            .collect()
    }
    fn row(&self, id: DisplayId) -> Option<Value> {
        match id {
            MAIN => Some(json!({ "id": "main-uuid", "name": "Built-in", "isVirtual": false })),
            VIRTUAL if self.has_virtual.load(SeqCst) => Some(json!({
                "id": "virtual", "isVirtual": true, "width": 1920, "height": 1080, "pixelWidth": 3840, "pixelHeight": 2160,
            })),
            _ => None,
        }
    }
    fn resolve(&self, id: &str) -> Option<DisplayId> {
        match id {
            "main-uuid" => Some(MAIN),
            "virtual" => self.has_virtual.load(SeqCst).then_some(VIRTUAL),
            // Known, but gone by the time its row is read.
            "unplugged" => Some(5),
            _ => None,
        }
    }
    fn main_display(&self) -> DisplayId {
        MAIN
    }
    fn validate_virtual_size(&self, width: i64, height: i64, hi_dpi: bool) -> Result<(i64, i64)> {
        let limit = if hi_dpi { 4096 } else { 8192 };
        if !(1..=limit).contains(&width) || !(1..=limit).contains(&height) {
            return Err(PlatformError::new(
                format!("Display dimensions must be between 1 and {limit} pixels per side."),
                400,
            ));
        }
        Ok((width, height))
    }
    fn set_virtual(&self, size: DisplaySize) -> Result<()> {
        self.script.call("set_virtual", size_text(size))?;
        self.has_virtual
            .store(!self.loses_virtual.load(SeqCst), SeqCst);
        Ok(())
    }
    fn remove_virtual(&self) -> Result<()> {
        self.script.call("remove_virtual", "")?;
        self.has_virtual.store(false, SeqCst);
        Ok(())
    }
    fn restore_virtual(&self) -> Result<()> {
        self.script.call("restore_virtual", "")
    }
    fn match_mode(&self, id: DisplayId, size: DisplaySize) -> Result<()> {
        self.script
            .call("match_mode", format!("{id} {}", size_text(size)))
    }
    fn restore_mode(&self, id: DisplayId) -> Result<()> {
        self.script.call("restore_mode", id)
    }
    fn restore_matched_modes(&self) {
        self.script.note("restore_matched_modes");
    }
}

#[derive(Default)]
pub struct FakeTransfer {
    pub script: Arc<Script>,
    pub sink: Mutex<Option<ClipboardSink>>,
}

impl TransferHost for FakeTransfer {
    fn set_clipboard_sink(&self, sink: ClipboardSink) {
        *self.sink.lock() = Some(sink);
    }
    fn set_watching(&self, active: bool) {
        self.script.note(format!("set_watching {active}"));
    }
    fn clipboard_text(&self) -> String {
        "copied".into()
    }
    fn set_clipboard_content(&self, text: Option<&str>, html: Option<&str>) -> Result<()> {
        self.script
            .call("set_clipboard_content", format!("{text:?} {html:?}"))
    }
    fn resolve_clipboard_files(&self, names: &[String]) -> Result<Vec<ClipboardFile>> {
        self.script
            .call("resolve_clipboard_files", names.join(","))?;
        Ok(names
            .iter()
            .map(|name| ClipboardFile {
                path: name.into(),
                is_regular_file: true,
            })
            .collect())
    }
    fn write_clipboard_files(&self, files: &[ClipboardFile]) {
        self.script
            .note(format!("write_clipboard_files {}", files.len()));
    }
    fn register_probed_folder(&self, path: &str) -> Option<String> {
        self.script.note(format!("register_probed_folder {path}"));
        Some(path.into())
    }
    fn create_upload(&self, _: UploadRequest) -> Result<UploadTarget> {
        unreachable!("uploads go from the server straight to the transfer host")
    }
    fn lookup_download(&self, _: &str) -> Option<(PathBuf, String)> {
        None
    }
}

/// Fails to drop natively, and so pastes, unless a result is set.
#[derive(Default)]
pub struct FakeDrops {
    pub script: Arc<Script>,
    pub folder: Mutex<Option<String>>,
    pub native: Mutex<Option<DropResult>>,
}

impl DropHost for FakeDrops {
    fn probe(&self, point: DropPoint) -> DropTarget {
        self.script
            .note(format!("probe {} {} {}", point.x, point.y, point.display));
        let path = self.folder.lock().clone();
        let kind = if path.is_some() { "folder" } else { "desktop" };
        DropTarget {
            kind: kind.into(),
            label: "Desktop".into(),
            path,
            paste_shortcut: "⌘V".into(),
        }
    }
    fn drop_files(
        &self,
        files: &[ClipboardFile],
        point: DropPoint,
        paste: &dyn Fn() -> bool,
    ) -> DropResult {
        self.script.note(format!(
            "drop_files {} {} {} {}",
            files.len(),
            point.x,
            point.y,
            point.display
        ));
        let native = *self.native.lock();
        native.unwrap_or_else(|| DropResult {
            pasted: paste(),
            ..Default::default()
        })
    }
    fn paste_at(&self, point: DropPoint) -> bool {
        self.script.note(format!(
            "paste_at {} {} {}",
            point.x, point.y, point.display
        ));
        true
    }
}

pub struct FakeSystem {
    pub script: Arc<Script>,
    pub screen_recording: AtomicBool,
}

impl FakeSystem {
    pub fn new(script: Arc<Script>) -> Self {
        Self {
            script,
            screen_recording: true.into(),
        }
    }
}

impl SystemHost for FakeSystem {
    fn device_name(&self) -> String {
        "Test Mac".into()
    }
    fn device_type(&self) -> &'static str {
        "laptop"
    }
    fn screen_recording_allowed(&self) -> bool {
        self.screen_recording.load(SeqCst)
    }
    fn accessibility_allowed(&self) -> bool {
        false
    }
    fn launch_at_login(&self) -> bool {
        true
    }
    fn wake_display(&self) {
        self.script.note("wake_display");
    }
}

#[derive(Default)]
pub struct FakeUpdates {
    pub available: AtomicBool,
    pub check_error: Mutex<Option<String>>,
}

impl UpdateHost for FakeUpdates {
    fn status_payload(&self) -> Value {
        let state = if self.available.load(SeqCst) {
            "available"
        } else {
            "idle"
        };
        json!({ "current": "1.0.0", "state": state })
    }
    fn install_available(&self) -> bool {
        self.available.load(SeqCst)
    }
    fn check(&self) -> Option<String> {
        self.check_error.lock().clone()
    }
}

/// Matches networks by comparing the `subnet` text.
#[derive(Default)]
pub struct FakeTailnet {
    pub script: Arc<Script>,
    pub access: Mutex<Option<TailAccess>>,
    pub lans: Mutex<Vec<LanInterface>>,
    pub cached: Mutex<Vec<CachedPeerWol>>,
}

impl TailnetHost for FakeTailnet {
    fn access(&self) -> Option<TailAccess> {
        self.access.lock().clone()
    }
    fn network_error(&self) -> Option<String> {
        self.access
            .lock()
            .is_none()
            .then(|| "Connect Tailscale to continue.".into())
    }
    fn link_from(&self, client_ip: Option<&str>) -> Result<TailLink> {
        self.script
            .call("link_from", client_ip.unwrap_or_default())?;
        let viewer = TailNode {
            id: "viewer".into(),
            ..Default::default()
        };
        Ok(TailLink {
            host_ips: vec!["100.64.0.10".into()],
            viewer: Some(viewer),
        })
    }
    fn discover_peers(&self, nodes: &[TailNode]) -> Result<Vec<Value>> {
        self.script.call("discover_peers", nodes.len())?;
        Ok(nodes.iter().map(|node| json!({ "id": node.id })).collect())
    }
    fn lan_interfaces(&self) -> Vec<LanInterface> {
        self.lans.lock().clone()
    }
    fn cached_peers(&self) -> Vec<CachedPeerWol> {
        self.cached.lock().clone()
    }
    fn matching_interface(
        &self,
        local: &[LanInterface],
        lan: &[LanInterface],
    ) -> Option<LanInterface> {
        lan.iter()
            .find(|target| local.iter().any(|own| own.subnet == target.subnet))
            .cloned()
    }
    fn wake_peer(&self, query: &str, local_name: &str) -> Result<WakeResult> {
        self.script
            .call("wake_peer", format!("{query} from {local_name}"))?;
        Ok(WakeResult {
            mac: "11:22:33:44:55:01".into(),
            via: "Relay Mac".into(),
            relayed: true,
        })
    }
    fn wake_mac(&self, mac: &str, broadcast: Option<&str>) -> Result<String> {
        self.script
            .call("wake_mac", format!("{mac} {broadcast:?}"))?;
        Ok(mac.into())
    }
}

pub struct FakeAddresses {
    pub interfaces: Mutex<Vec<DirectInterface>>,
}

impl Default for FakeAddresses {
    fn default() -> Self {
        let interface = |name: &str, address: &str| DirectInterface {
            name: name.into(),
            address: address.into(),
            label: format!("LAN · {address}"),
        };
        Self {
            interfaces: Mutex::new(vec![
                interface("en0", "192.168.1.10"),
                interface("en1", "10.0.0.5"),
            ]),
        }
    }
}

impl DirectAddresses for FakeAddresses {
    fn interfaces(&self) -> Vec<DirectInterface> {
        self.interfaces.lock().clone()
    }
    fn resolve_host_ip(&self, host_header: Option<&str>, _: Option<&str>) -> Option<String> {
        let interfaces = self.interfaces.lock();
        let named = interfaces
            .iter()
            .find(|i| host_header.is_some_and(|host| host.starts_with(&i.address)));
        named.or(interfaces.first()).map(|i| i.address.clone())
    }
}

pub fn lan(mac: &str, network: &str) -> LanInterface {
    LanInterface {
        name: "en0".into(),
        mac: mac.into(),
        ip: format!("{network}.20"),
        broadcast: format!("{network}.255"),
        subnet: format!("{network}.0/24"),
    }
}

pub fn cached_peer(id: &str, name: &str, lans: &[LanInterface]) -> CachedPeerWol {
    CachedPeerWol {
        id: id.into(),
        name: name.into(),
        mac: lans[0].mac.clone(),
        lan: lans.to_vec(),
        ..Default::default()
    }
}

/// Stands in for finding, launching and quitting the app.
pub struct FakePlatform {
    pub script: Arc<Script>,
    pub other_instances: AtomicUsize,
    pub tailscale_installed: AtomicBool,
    pub open_error: Mutex<Option<String>>,
    pub peers: Mutex<Result<Vec<Value>>>,
}

impl FakePlatform {
    pub fn new(script: Arc<Script>) -> Self {
        Self {
            script,
            other_instances: 0.into(),
            tailscale_installed: true.into(),
            open_error: Mutex::default(),
            peers: Mutex::new(Ok(Vec::new())),
        }
    }
}

impl CliPlatform for FakePlatform {
    fn is_app_running(&self) -> bool {
        self.other_instances.load(SeqCst) > 0
    }
    fn quit_app(&self) -> usize {
        self.script.note("quit_app");
        self.other_instances.swap(0, SeqCst)
    }
    fn open(&self, args: &[&str]) -> io::Result<i32> {
        self.script.note(format!("open {}", args.join(" ")));
        self.open_error
            .lock()
            .clone()
            .map_or(Ok(3), |error| Err(io::Error::other(error)))
    }
    fn serve(&self) -> i32 {
        self.script.note("serve");
        7
    }
    fn is_tailscale_installed(&self) -> bool {
        self.tailscale_installed.load(SeqCst)
    }
    fn discover_peers(&self) -> Result<Vec<Value>> {
        self.peers.lock().clone()
    }
    fn wake(&self, target: &str, broadcast: Option<&str>, local_name: &str) -> Result<WakeResult> {
        self.script
            .call("wake", format!("{target} {broadcast:?} from {local_name}"))?;
        Ok(WakeResult {
            mac: "11:22:33:44:55:01".into(),
            via: "Relay Mac".into(),
            relayed: true,
        })
    }
}
