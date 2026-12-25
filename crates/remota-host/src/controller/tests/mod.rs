mod content;
mod direct;
mod displays;
mod sessions;
mod status;
mod wake;

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use super::*;
use crate::fakes::*;

const TOKEN: &str = "A3K9M7";
const SELF_IP: &str = "100.64.0.10";
const PEER_A: &str = "203.0.113.5";
const PEER_B: &str = "203.0.113.9";
/// Long enough that a pending restore never fires during a test.
const NEVER: Duration = Duration::from_secs(600);

struct Bench {
    host: HostController,
    script: Arc<Script>,
    media: Arc<FakeMedia>,
    displays: Arc<FakeDisplays>,
    transfer: Arc<FakeTransfer>,
    drops: Arc<FakeDrops>,
    system: Arc<FakeSystem>,
    updates: Arc<FakeUpdates>,
    tailnet: Arc<FakeTailnet>,
    addresses: Arc<FakeAddresses>,
    dir: TempDir,
}

impl Bench {
    /// LAN mode is on and this computer is `100.64.0.10` on the tailnet.
    fn new() -> Self {
        Self::with_restore_delay(NEVER)
    }

    fn with_restore_delay(delay: Duration) -> Self {
        let script = Arc::new(Script::default());
        let media = Arc::new(FakeMedia::new(script.clone()));
        let displays = Arc::new(FakeDisplays {
            script: script.clone(),
            ..Default::default()
        });
        let transfer = Arc::new(FakeTransfer {
            script: script.clone(),
            ..Default::default()
        });
        let drops = Arc::new(FakeDrops {
            script: script.clone(),
            ..Default::default()
        });
        let system = Arc::new(FakeSystem::new(script.clone()));
        let updates = Arc::new(FakeUpdates::default());
        let tailnet = Arc::new(FakeTailnet {
            script: script.clone(),
            ..Default::default()
        });
        *tailnet.access.lock() = Some(TailAccess {
            url: "https://mac.ts.net:7443".into(),
            addresses: vec![SELF_IP.into()],
            peers: Vec::new(),
            online: true,
        });
        let addresses = Arc::new(FakeAddresses::default());
        let dir = TempDir::new();
        let applied = script.clone();
        let services = HostServices {
            media: media.clone(),
            displays: displays.clone(),
            transfer: transfer.clone(),
            drops: drops.clone(),
            system: system.clone(),
            updates: updates.clone(),
            tailnet: tailnet.clone(),
            addresses: addresses.clone(),
            settings: SettingsStore::at(dir.path().join("settings/settings.json")),
            direct: DirectNetworkConfig {
                enabled: true,
                port: 7444,
                token: TOKEN.into(),
            },
            apply_direct: Arc::new(move |config| {
                applied.call(
                    "apply_direct",
                    format!("{} {} {}", config.enabled, config.port, config.token),
                )
            }),
        };
        let host = HostController::with_restore_delay(services, delay);
        Self {
            host,
            script,
            media,
            displays,
            transfer,
            drops,
            system,
            updates,
            tailnet,
            addresses,
            dir,
        }
    }

    fn send(&self, request: HostRequest) -> (u16, Value) {
        let response = self.host.handle(request);
        assert_eq!(response.headers["content-type"], "application/json");
        (
            response.status,
            serde_json::from_slice(&response.body).unwrap(),
        )
    }

    #[track_caller]
    fn ok(&self, request: HostRequest) -> Value {
        let (status, body) = self.send(request);
        assert_eq!(status, 200, "{body}");
        body
    }

    #[track_caller]
    fn refused(&self, request: HostRequest, status: u16, error: &str) {
        assert_eq!(self.send(request), (status, json!({ "error": error })));
    }

    /// Opens a LAN mode session and returns its id.
    fn open_session(&self, client_ip: &str) -> String {
        let answer = self.ok(lan_from(client_ip, "POST", "/api/offer", offer()));
        self.script.take();
        answer["sessionID"].as_str().unwrap().to_owned()
    }
}

fn request(method: &str, path: &str, body: Value) -> HostRequest {
    let body = match body {
        Value::Null => Vec::new(),
        Value::String(raw) => raw.into_bytes(),
        body => body.to_string().into_bytes(),
    };
    HostRequest {
        method: method.into(),
        path: path.into(),
        body,
        ..Default::default()
    }
}

/// From this user's own CLI or app.
fn local(method: &str, path: &str, body: Value) -> HostRequest {
    HostRequest {
        local: true,
        client_ip: Some("127.0.0.1".into()),
        host_header: Some("127.0.0.1:17581".into()),
        ..request(method, path, body)
    }
}

/// Through Tailscale Serve.
fn tailnet_from(client_ip: &str, method: &str, path: &str, body: Value) -> HostRequest {
    HostRequest {
        client_ip: Some(client_ip.into()),
        host_header: Some("mac.ts.net:7443".into()),
        ..request(method, path, body)
    }
}

/// Through the LAN listener, signed in.
fn lan_from(client_ip: &str, method: &str, path: &str, body: Value) -> HostRequest {
    HostRequest {
        direct: true,
        direct_token: Some(TOKEN.into()),
        client_ip: Some(client_ip.into()),
        host_header: Some("192.168.1.10:7444".into()),
        ..request(method, path, body)
    }
}

fn offer() -> Value {
    json!({ "sdp": "offer", "displayID": "main-uuid", "fps": 60, "audio": false, "showCursor": false })
}

fn with(mut body: Value, key: &str, value: impl Into<Value>) -> Value {
    body[key] = value.into();
    body
}

#[test]
fn unknown_endpoints_are_not_found() {
    let b = Bench::new();
    for (method, path) in [
        ("GET", "/api/nope"),
        ("POST", "/api/status"),
        ("PUT", "/api/clipboard"),
        ("GET", "/api/displays"),
        ("GET", "/api/displays/virtual"),
        ("POST", "/api/displays/virtual"),
        ("GET", "/api/sessions/session-1"),
        ("DELETE", "/api/sessions"),
        ("", ""),
        ("GET", "/api/device/"),
    ] {
        b.refused(local(method, path, json!({})), 404, "Unknown endpoint.");
    }
}

#[test]
fn clipboard_changes_reach_the_viewers() {
    let b = Bench::new();
    let sink = b.transfer.sink.lock().clone().unwrap();
    sink(vec![0x15]);
    assert_eq!(*b.media.broadcasts.lock(), [vec![0x15]]);
}

#[test]
fn the_clipboard_is_watched_while_a_viewer_is_connected() {
    let b = Bench::new();
    b.ok(lan_from(PEER_A, "POST", "/api/offer", offer()));
    assert!(b.script.contains("set_watching true"));
    b.script.take();
    b.ok(local("DELETE", "/api/sessions/session-1", Value::Null));
    assert_eq!(b.script.take(), ["close session-1", "set_watching false"]);
}

#[test]
fn services_are_freed_with_the_controller() {
    let b = Bench::new();
    let media = Arc::downgrade(&b.media);
    drop(b);
    assert!(media.upgrade().is_none());
}

#[test]
fn a_pending_restore_ends_with_the_controller() {
    let b = Bench::new();
    let id = b.open_session(PEER_A);
    b.ok(local("DELETE", &format!("/api/sessions/{id}"), Value::Null));
    let (script, displays) = (b.script.clone(), Arc::downgrade(&b.displays));
    drop(b);
    assert!(wait_until(|| displays.upgrade().is_none()));
    assert!(!script.contains("restore_matched_modes"));
}
