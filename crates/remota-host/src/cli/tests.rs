use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::thread::JoinHandle;

use parking_lot::Mutex;

use super::*;
use crate::fakes::*;
use crate::troubleshoot::platform_description;

const NO_ACTIONS: [&str; 0] = [];

/// Port 1 is reserved, so nothing listens there and connecting is refused.
const NOBODY: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 1);

/// Answers like the running app, one request per connection, and records what was asked.
struct App {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl App {
    fn new(answer: impl Fn(&str) -> (u16, Value) + Send + 'static) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (requests, stopping) = (
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(AtomicBool::new(false)),
        );
        let (log, stop) = (requests.clone(), stopping.clone());
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(SeqCst) {
                    break;
                }
                let mut stream = stream.unwrap();
                let request = read_request(&stream);
                let (status, body) = answer(
                    request
                        .lines()
                        .next()
                        .unwrap()
                        .trim_end_matches(" HTTP/1.1"),
                );
                log.lock().push(request);
                let body = body.to_string();
                let length = body.len();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {length}\r\n\r\n{body}"
                );
            }
        });
        Self {
            address,
            requests,
            stopping,
            thread: Some(thread),
        }
    }

    fn with_status(status: Value) -> Self {
        Self::new(move |_| (200, status.clone()))
    }

    /// Request lines with their bodies.
    fn take(&self) -> Vec<String> {
        let requests = std::mem::take(&mut *self.requests.lock());
        requests
            .iter()
            .map(|request| {
                let (head, body) = request.split_once("\r\n\r\n").unwrap();
                let line = head.lines().next().unwrap().trim_end_matches(" HTTP/1.1");
                format!("{line} {body}").trim_end().to_owned()
            })
            .collect()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stopping.store(true, SeqCst);
        let _ = TcpStream::connect(self.address);
        let _ = self.thread.take().unwrap().join();
    }
}

fn read_request(stream: &TcpStream) -> String {
    let mut reader = BufReader::new(stream);
    let (mut text, mut length) = (String::new(), 0);
    loop {
        let start = text.len();
        reader.read_line(&mut text).unwrap();
        let line = &text[start..];
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    text + std::str::from_utf8(&body).unwrap()
}

struct Terminal {
    script: Arc<Script>,
    platform: FakePlatform,
    system: FakeSystem,
    addresses: FakeAddresses,
    dir: TempDir,
}

#[derive(Debug, PartialEq)]
struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Terminal {
    fn new() -> Self {
        let script = Arc::new(Script::default());
        Self {
            platform: FakePlatform::new(script.clone()),
            system: FakeSystem::new(script.clone()),
            addresses: FakeAddresses::default(),
            dir: TempDir::new(),
            script,
        }
    }

    fn settings(&self) -> SettingsStore {
        SettingsStore::at(self.dir.path().join("settings/settings.json"))
    }

    fn local_key(&self) -> LocalKeyStore {
        LocalKeyStore::at(self.dir.path().join("settings/local.key"))
    }

    fn run(&self, address: SocketAddr, command: &str) -> Outcome {
        let args: Vec<_> = command.split(' ').map(str::to_owned).collect();
        let env = CliEnv {
            settings: self.settings(),
            local_key: self.local_key(),
            address,
            ..CliEnv::new(&self.platform, &self.system, &self.addresses)
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut cli = Cli {
            env: &env,
            api: LocalApi {
                address,
                key: &env.local_key,
            },
            out: Output {
                stdout: &mut stdout,
                stderr: &mut stderr,
            },
            poll_interval: Duration::ZERO,
        };
        let code = cli.run(&args);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        Outcome {
            code,
            stdout: text(stdout),
            stderr: text(stderr),
        }
    }
}

#[track_caller]
fn printed(outcome: Outcome, stdout: &str) {
    assert_eq!(
        outcome,
        Outcome {
            code: 0,
            stdout: format!("{stdout}\n"),
            stderr: String::new()
        }
    );
}

#[track_caller]
fn failed(outcome: Outcome, error: &str) {
    assert_eq!(
        outcome,
        Outcome {
            code: 1,
            stdout: String::new(),
            stderr: format!("Error: {error}\n")
        }
    );
}

fn ready_status() -> Value {
    json!({
        "name": "Studio",
        "url": "https://studio.ts.net:7443",
        "networkError": null,
        "screenRecording": true,
        "accessibility": true,
        "codecs": ["h264", "hevc"],
        "displays": [{ "name": "Built-in", "width": 1512, "height": 982 }],
        "direct": { "enabled": false },
    })
}

fn with(mut body: Value, key: &str, value: impl Into<Value>) -> Value {
    body[key] = value.into();
    body
}

#[test]
fn commands_are_told_apart_from_app_arguments() {
    let is_command = |arg: &str| should_handle(&[arg.to_owned()]);
    for command in [
        "start", "stop", "url", "status", "update", "display", "direct", "wake", "serve", "help",
        "--help", "-h",
    ] {
        assert!(is_command(command), "{command}");
    }
    assert!(
        !should_handle(&[])
            && !is_command("--headless")
            && !is_command("Status")
            && !is_command("")
    );
}

#[test]
fn help_lists_every_command() {
    let t = Terminal::new();
    for command in ["help", "--help", "-h"] {
        let help = t.run(NOBODY, command);
        assert_eq!((help.code, help.stderr.as_str()), (0, ""));
        for command in [
            "start", "serve", "stop", "status", "url", "update", "display", "direct", "wake",
        ] {
            assert!(
                help.stdout.contains(&format!("\n  remota {command}")),
                "{command}"
            );
        }
        assert!(!help.stdout.to_lowercase().contains("tailremote"));
        let columns = help
            .stdout
            .lines()
            .filter(|line| line.starts_with("  remota") && line.len() > 60);
        for line in columns {
            assert!(
                line.is_char_boundary(33)
                    && line[..33].ends_with(' ')
                    && !line[33..].starts_with(' '),
                "{line}"
            );
        }
    }
    let unknown = t.run(NOBODY, "launch");
    assert_eq!(
        (unknown.code, unknown.stdout),
        (2, t.run(NOBODY, "help").stdout)
    );
}

#[test]
fn requests_carry_the_local_key_and_origin() {
    let t = Terminal::new();
    let app = App::with_status(json!({ "enabled": false }));
    t.run(app.address, "url");
    assert!(
        !app.requests.lock()[0].contains(brand::LOCAL_KEY_HEADER),
        "there is no key yet"
    );

    let key = LocalKeyStore::generate_key().unwrap();
    std::fs::create_dir(t.dir.path().join("settings")).unwrap();
    t.local_key().write(&key).unwrap();
    app.take();
    t.run(app.address, "url");
    t.run(app.address, "direct off");
    let requests = app.requests.lock();
    let address = app.address;
    let key_line = format!("{}: {key}\r\n", brand::LOCAL_KEY_HEADER);
    assert_eq!(
        requests[0],
        format!(
            "GET /api/status HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{key_line}Content-Length: 0\r\n\r\n"
        )
    );
    assert_eq!(
        requests[1],
        format!(
            "POST /api/direct HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{key_line}Origin: http://{address}\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n{{\"enabled\":false}}"
        )
    );
}

#[test]
fn an_app_that_does_not_answer_is_not_waited_for_forever() {
    let t = Terminal::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let key = t.local_key();
    let api = LocalApi {
        address: listener.local_addr().unwrap(),
        key: &key,
    };
    let request = || api.request("GET", "/api/status", None, Duration::from_millis(50));
    assert_eq!(request(), Reply::Failed("The request timed out.".into()));

    let closer = std::thread::spawn(move || {
        // The connection that timed out is still queued in front of this one.
        for stream in listener.incoming().take(2) {
            let _ = read_request(&stream.unwrap());
        }
    });
    let slow = api.request("GET", "/api/status", None, Duration::from_secs(5));
    closer.join().unwrap();
    assert_eq!(
        slow,
        Reply::Failed("The network connection was lost.".into())
    );
}

#[test]
fn a_ready_host_is_described_in_full() {
    let t = Terminal::new();
    *t.platform.peers.lock() = Ok(vec![
        json!({
            "id": "1", "name": "Mini", "os": "macOS", "available": true, "networkPath": "direct", "latencyMs": 4,
            "url": "https://mini.ts.net:7443",
        }),
        json!({ "id": "2", "name": "Phone", "os": "", "available": false, "networkPath": "direct", "latencyMs": 9 }),
        json!({ "id": "3", "name": "Box", "available": true, "latencyMs": 12 }),
        json!({ "id": "4", "name": "Pi", "os": "linux", "available": true, "networkPath": "relay:tok", "url": "" }),
        json!({ "id": "5", "name": "Air", "available": true }),
    ]);
    let status = json!({
        "name": "Studio",
        "url": "https://studio.ts.net:7443",
        "networkError": null,
        "displayError": " No virtual display. ",
        "lastSessionError": "Capture failed.",
        "screenRecording": true,
        "accessibility": true,
        "codecs": ["h264", "hevc"],
        "connections": 2,
        "update": { "current": "1.0.0", "available": "1.1.0" },
        "direct": { "enabled": true, "listening": true, "port": 8123, "urls": ["http://192.168.1.10:8123/t/A3K9M7"] },
        "displays": [
            {
                "name": "Built-in", "width": 1512, "height": 982, "pixelWidth": 3024, "pixelHeight": 1964,
                "refreshRate": 119.88, "primary": true, "hdr": true, "gpu": "Apple M4",
            },
            { "id": "virtual", "name": " ", "width": 1920, "height": 1080, "pixelWidth": 1920, "pixelHeight": 1080, "isVirtual": true },
            {},
        ],
        "sessions": [
            {
                "id": "a", "width": 2560, "height": 1440, "fps": 59.6, "encoder": "VideoToolbox", "codec": "hevc",
                "networkPath": "direct", "connectionState": "connected", "iceState": "completed", "framesEncoded": 12,
            },
            { "id": "b", "codec": "h264", "direct": true, "iceState": "connected" },
            { "id": "c" },
            {},
        ],
    });
    let app = App::with_status(status);
    let expected = format!(
        "\
Device:   Studio
Version:  1.0.0 (1.1.0 available; run `remota update`)
Host:     {}, codecs=h264,hevc
Status:   Ready
URL:      https://studio.ts.net:7443
Direct:   enabled (port 8123)
  - http://192.168.1.10:8123/t/A3K9M7
Displays:
  - Built-in (1512x982, 3024x1964 px, 120Hz, primary, HDR, Apple M4)
  - virtual (1920x1080, virtual)
  - Display
Sessions:
  - 2560x1440, 60fps, VideoToolbox, direct, connected, ice=completed, frames=12
  - h264, direct
  - c
  - active
LastError: Capture failed.
DisplayErr: No virtual display.
Peers:
  - Mini (macOS, online, direct 4ms): https://mini.ts.net:7443
  - Phone (offline)
  - Box (online, 12ms)
  - Pi (linux, online, relay:tok)
  - Air (online)",
        platform_description()
    );
    printed(t.run(app.address, "status"), &expected);
}

#[test]
fn a_host_that_needs_attention_says_what_to_do() {
    let t = Terminal::new();
    *t.platform.peers.lock() = Err(PlatformError::internal("Tailscale is not installed."));
    let app = App::with_status(json!({}));
    let expected = format!(
        "\
Device:   Mac
Host:     {}, codecs=none
Status:   Action required
URL:      (unavailable)
Direct:   disabled
Displays: none
Sessions: none
Peers:    unavailable (Tailscale is not installed.)

Action required:
  - Enable Screen Recording for Remota in System Settings -> Privacy & Security -> Screen Recording.
  - Enable Accessibility for Remota in System Settings -> Privacy & Security -> Accessibility.
  - Connect Tailscale and enable HTTPS on your tailnet, or enable Direct Network (`remota direct on`).
  - No display detected. Run `remota display add --width 1920 --height 1080 --hidpi` to create a virtual display.

Help:     README.md in Remota.app/Contents/Resources",
        platform_description()
    );
    printed(t.run(app.address, "status"), &expected);
}

#[test]
fn either_network_makes_a_host_ready() {
    let direct = json!({ "enabled": true, "listening": true, "urls": ["http://10.0.0.5:7444"] });
    let offline = with(
        with(ready_status(), "url", Value::Null),
        "networkError",
        "Tailscale is stopped.",
    );
    let advice = "Connect Tailscale and enable HTTPS on your tailnet, or enable Direct Network (`remota direct on`).";
    for (status, expected) in [
        (ready_status(), &NO_ACTIONS[..]),
        (with(offline.clone(), "direct", direct.clone()), &[]),
        (offline.clone(), &["Tailscale is stopped."]),
        (
            with(ready_status(), "networkError", "HTTPS is off."),
            &["HTTPS is off."],
        ),
        (with(ready_status(), "url", ""), &[advice]),
        (
            with(
                offline.clone(),
                "direct",
                with(direct.clone(), "error", "Port in use."),
            ),
            &["Port in use."],
        ),
        (
            with(
                offline.clone(),
                "direct",
                with(direct.clone(), "listening", false),
            ),
            &["Tailscale is stopped."],
        ),
        (
            with(offline, "direct", with(direct, "urls", json!([]))),
            &["Tailscale is stopped."],
        ),
    ] {
        let t = Terminal::new();
        let shown = t
            .run(App::with_status(status.clone()).address, "status")
            .stdout;
        let actions: Vec<_> = shown
            .split_once("Action required:\n  - ")
            .map(|(_, rest)| {
                rest.split("\n\n")
                    .next()
                    .unwrap()
                    .trim_end()
                    .split("\n  - ")
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(actions, expected, "{status}");
        assert_eq!(shown.contains("Status:   Ready"), expected.is_empty());
    }
}

#[test]
fn relayed_sessions_come_with_a_hint() {
    let t = Terminal::new();
    let hint = |paths: &[&str]| {
        let sessions: Vec<_> = paths
            .iter()
            .map(|path| json!({ "networkPath": path }))
            .collect();
        let app = App::with_status(with(ready_status(), "sessions", sessions));
        let shown = t.run(app.address, "status").stdout;
        shown
            .split_once("\nHints:\n  - Active session is relayed via ")
            .map(|(_, rest)| {
                let (relay, rest) = rest.split_once(". Run `tailscale netcheck`").unwrap();
                assert!(rest.ends_with(
                    "NAT-PMP.\n\nHelp:     README.md in Remota.app/Contents/Resources\n"
                ));
                relay.to_owned()
            })
    };
    assert_eq!(hint(&["direct", "peer-relay"]), None);
    assert_eq!(
        hint(&["relay:tok", "relay: fra", "relay:tok"]).as_deref(),
        Some("DERP (fra, tok)")
    );
    assert_eq!(hint(&["relay:"]).as_deref(), Some("DERP"));
}

#[test]
fn connections_are_counted_when_there_are_no_details() {
    let t = Terminal::new();
    let status = with(
        with(ready_status(), "connections", 2),
        "update",
        json!({ "currentVersion": "0.9" }),
    );
    let shown = t.run(App::with_status(status).address, "status").stdout;
    assert!(shown.contains("\nSessions: 2\n") && shown.contains("\nVersion:  0.9\n"));
    assert!(shown.ends_with("\nPeers:    none\n"));
}

#[test]
fn status_without_the_app_goes_to_stderr() {
    let t = Terminal::new();
    let expected = |peers: &str| Outcome {
        code: 1,
        stdout: String::new(),
        stderr: format!(
            "Status:   Not running\n{peers}\n\nAction required:\n  - Remota is not running. Run `remota start`.\n"
        ),
    };
    assert_eq!(t.run(NOBODY, "status"), expected("Peers:    none"));
    *t.platform.peers.lock() = Ok(vec![json!({ "name": "Mini", "available": false })]);
    assert_eq!(
        t.run(NOBODY, "status"),
        expected("Peers:\n  - Mini (offline)")
    );
    *t.platform.peers.lock() = Err(PlatformError::internal(""));
    assert_eq!(t.run(NOBODY, "status"), expected("Peers:    none"));
    for (code, body) in [(403, ready_status()), (200, json!([]))] {
        let app = App::new(move |_| (code, body.clone()));
        assert_eq!(t.run(app.address, "status"), expected("Peers:    none"));
    }
}

#[test]
fn url_prints_only_the_address() {
    let t = Terminal::new();
    printed(
        t.run(App::with_status(ready_status()).address, "url"),
        "https://studio.ts.net:7443",
    );
    failed(t.run(NOBODY, "url"), NOT_RUNNING);
    let without = with(ready_status(), "url", "");
    let error = "Tailscale HTTPS URL is not ready yet.";
    failed(
        t.run(App::with_status(without.clone()).address, "url"),
        error,
    );
    let stopped = with(without, "networkError", "Tailscale is stopped.");
    failed(
        t.run(App::with_status(stopped).address, "url"),
        "Tailscale is stopped.",
    );
}

#[test]
fn start_does_nothing_when_the_app_is_ready() {
    let t = Terminal::new();
    let app = App::with_status(ready_status());
    let started = t.run(app.address, "start");
    assert_eq!(started.code, 0);
    assert!(started.stdout.starts_with("Device:   Studio\n") && !started.stdout.contains("Peers:"));
    assert_eq!((t.script.take(), app.take().len()), (vec![], 1));
}

#[test]
fn start_launches_the_app_and_waits_for_an_address_or_an_error() {
    let starting = with(ready_status(), "url", Value::Null);
    for settled in [
        ready_status(),
        with(starting.clone(), "networkError", "Tailscale is stopped."),
    ] {
        let t = Terminal::new();
        let (asked, starting) = (AtomicUsize::new(0), starting.clone());
        let app = App::new(move |_| {
            let ready = asked.fetch_add(1, SeqCst) >= 3;
            (
                200,
                if ready {
                    settled.clone()
                } else {
                    starting.clone()
                },
            )
        });
        assert_eq!(t.run(app.address, "start").code, 0);
        let bundle = app_bundle_path();
        assert_eq!(
            t.script.take(),
            [format!("open -g -a {} --args --headless", bundle.display())]
        );
        assert_eq!(app.take().len(), 4);
    }
}

#[test]
fn start_gives_up_after_a_while() {
    let t = Terminal::new();
    failed(
        t.run(NOBODY, "start"),
        "Timed out waiting for Remota host on 127.0.0.1:17581.",
    );

    let app = App::with_status(with(ready_status(), "url", ""));
    // An empty address is still an address on the first look, as in the original.
    assert_eq!((t.run(app.address, "start").code, app.take().len()), (0, 1));
    let app = App::with_status(with(ready_status(), "url", Value::Null));
    let shown = t.run(app.address, "start");
    assert_eq!((shown.code, app.take().len()), (0, 1 + START_POLLS));
    assert!(shown.stdout.contains("URL:      (unavailable)"));

    *t.platform.open_error.lock() = Some("no such file".into());
    failed(
        t.run(NOBODY, "start"),
        "Could not launch Remota: no such file",
    );
}

#[test]
fn stop_quits_the_app() {
    let t = Terminal::new();
    printed(t.run(NOBODY, "stop"), "Remota is not running.");
    t.platform.other_instances.store(1, SeqCst);
    printed(t.run(NOBODY, "stop"), "Stopped Remota.");
}

#[test]
fn serve_runs_the_host_here() {
    let t = Terminal::new();
    assert_eq!(
        t.run(NOBODY, "serve"),
        Outcome {
            code: 7,
            stdout: String::new(),
            stderr: String::new()
        }
    );
    assert_eq!(t.script.take(), ["serve"]);
    failed(t.run(NOBODY, "serve --port"), "Unexpected argument: --port");
    assert_eq!(t.script.take(), NO_ACTIONS);
}

#[test]
fn a_second_start_brings_the_running_app_forward() {
    let t = Terminal::new();
    assert_eq!(
        (activate_existing(&t.platform), t.script.take()),
        (None, vec![])
    );
    t.platform.other_instances.store(1, SeqCst);
    assert_eq!(activate_existing(&t.platform), Some(3));
    assert_eq!(
        t.script.take(),
        [format!("open -a {}", app_bundle_path().display())]
    );
    *t.platform.open_error.lock() = Some("no".into());
    assert_eq!(activate_existing(&t.platform), Some(0));
}

#[test]
fn the_enclosing_bundle_is_found_from_the_program() {
    let bundle = |path: &str| enclosing_bundle(Path::new(path)).map(Path::to_owned);
    assert_eq!(
        bundle("/Apps/Remota.app/Contents/MacOS/remota"),
        Some("/Apps/Remota.app".into())
    );
    for path in [
        "/usr/local/bin/remota",
        "/Apps/Remota.app/remota",
        "/remota",
    ] {
        assert_eq!(bundle(path), None);
    }
    assert!(
        app_bundle_path().ends_with("Applications/Remota.app"),
        "tests do not run from a bundle"
    );
}

#[test]
fn update_checks_and_installs() {
    let t = Terminal::new();
    let update = |check: (u16, Value), install: (u16, Value)| {
        let app = App::new(move |line| {
            if line.ends_with("/check") {
                check.clone()
            } else {
                install.clone()
            }
        });
        (t.run(app.address, "update"), app.take())
    };
    let checked = |update: Value| (200, json!({ "ok": true, "update": update }));
    let newer = json!({ "current": "1.0.0", "available": "1.1.0", "state": "available" });
    let none = || (200, json!({}));

    let (outcome, asked) = update(checked(newer.clone()), none());
    printed(outcome, "Updating 1.0.0 -> 1.1.0...");
    assert_eq!(
        asked,
        ["POST /api/update/check", "POST /api/update/install"]
    );
    for (current, text) in [
        (
            json!({ "current": "1.0.0", "state": "idle" }),
            "Up to date (1.0.0).",
        ),
        (
            json!({ "current": "1.0.0", "available": "1.0.0", "state": "ready" }),
            "Up to date (1.0.0).",
        ),
        (
            json!({ "current": "1.0.0", "available": "1.1.0" }),
            "Up to date (1.0.0).",
        ),
        (json!(null), "Up to date."),
    ] {
        let (outcome, asked) = update(checked(current), none());
        printed(outcome, text);
        assert_eq!(asked.len(), 1);
    }

    let could_not_check = "Could not check for updates.";
    for (check, error) in [
        ((200, json!({ "ok": false, "error": "offline" })), "offline"),
        ((200, json!({ "ok": false })), could_not_check),
        (
            (403, json!({ "error": "Local access required." })),
            "Local access required.",
        ),
        ((500, json!({})), could_not_check),
        ((200, json!([])), could_not_check),
    ] {
        failed(update(check, none()).0, error);
    }
    let refused = (409, json!({ "error": "No update available." }));
    failed(
        update(checked(newer.clone()), refused).0,
        "No update available.",
    );
    failed(
        update(checked(newer), (500, json!(1))).0,
        "Could not start update.",
    );
    failed(t.run(NOBODY, "update"), NOT_RUNNING);
}

#[test]
fn a_virtual_display_is_added() {
    let t = Terminal::new();
    let row = json!({ "width": 2560, "height": 1440, "pixelWidth": 5120, "pixelHeight": 2880 });
    let app = App::with_status(row);
    let added = t.run(
        app.address,
        "display add --width 2560 --height 1440 --hidpi",
    );
    printed(added, "Display:  2560x1440 (5120x2880 px)");
    let app = App::with_status(json!({}));
    printed(
        t.run(app.address, "display add --width wide"),
        "Display:  1920x1080 (1920x1080 px)",
    );
    printed(
        t.run(app.address, "display add --height"),
        "Display:  1920x1080 (1920x1080 px)",
    );
    let default = r#"POST /api/displays {"height":1080,"hiDPI":false,"width":1920}"#;
    assert_eq!(app.take(), [default, default]);

    let refused = App::new(|_| (400, json!({ "error": "Too large." })));
    failed(t.run(refused.address, "display add"), "Too large.");
    let broken = App::new(|_| (500, json!({})));
    failed(
        t.run(broken.address, "display add"),
        "Could not create virtual display.",
    );
    failed(
        t.run(NOBODY, "display add"),
        "Could not create virtual display.",
    );
}

#[test]
fn the_virtual_display_is_removed() {
    let t = Terminal::new();
    let displays = json!([{ "id": "main" }, { "id": "virtual", "isVirtual": true }]);
    let remove = |delete: (u16, Value)| {
        let status = with(ready_status(), "displays", displays.clone());
        let app = App::new(move |line| {
            if line.starts_with("GET") {
                (200, status.clone())
            } else {
                delete.clone()
            }
        });
        (t.run(app.address, "display remove"), app.take())
    };
    let (outcome, asked) = remove((200, json!({})));
    printed(outcome, "Display:  removed");
    assert_eq!(asked, ["GET /api/status", "DELETE /api/displays/virtual"]);
    failed(remove((404, json!({ "error": "Gone." }))).0, "Gone.");
    failed(
        remove((500, json!({}))).0,
        "Could not remove virtual display.",
    );
    failed(
        t.run(NOBODY, "display remove"),
        "No virtual display is active.",
    );
    let app = App::with_status(ready_status());
    failed(
        t.run(app.address, "display remove"),
        "No virtual display is active.",
    );

    failed(t.run(NOBODY, "display"), DISPLAY_USAGE);
    failed(
        t.run(NOBODY, "display list"),
        "Unknown display subcommand: list",
    );
}

#[test]
fn direct_changes_the_running_app() {
    let t = Terminal::new();
    let on = json!({ "enabled": true, "port": 8123, "urls": ["http://10.0.0.5:8123/t/A3K9M7"] });
    let app = App::with_status(on);
    let shown = "Direct:   enabled (port 8123)\nURLs:\n  - http://10.0.0.5:8123/t/A3K9M7";
    printed(t.run(app.address, "direct on --port 8123"), shown);
    printed(t.run(app.address, "direct on"), shown);
    printed(t.run(app.address, "direct rotate-token"), shown);
    assert_eq!(
        app.take(),
        [
            r#"POST /api/direct {"enabled":true,"port":8123}"#,
            r#"POST /api/direct {"enabled":true}"#,
            r#"POST /api/direct {"rotateToken":true}"#
        ]
    );
    let app = App::with_status(json!({ "enabled": false, "urls": ["http://10.0.0.5:7444"] }));
    printed(
        t.run(app.address, "direct off"),
        "Direct:   disabled (port 7444)",
    );
    assert_eq!(app.take(), [r#"POST /api/direct {"enabled":false}"#]);

    let refused = App::new(|_| (409, json!({ "error": "Port 80 is in use." })));
    failed(t.run(refused.address, "direct on"), "Port 80 is in use.");
    let broken = App::new(|_| (500, json!([])));
    failed(
        t.run(broken.address, "direct on"),
        "Could not update Direct Network settings.",
    );
    failed(t.run(NOBODY, "direct"), DIRECT_USAGE);
    failed(
        t.run(NOBODY, "direct maybe"),
        "Unknown direct subcommand: maybe",
    );
    assert!(
        !t.settings().path().exists(),
        "the running app saves its own settings"
    );
}

#[test]
fn direct_edits_the_settings_while_the_app_is_not_running() {
    let t = Terminal::new();
    let load = || t.settings().load_direct(|| panic!("nothing was saved"));
    let shown = t.run(NOBODY, "direct on --port 8123");
    let saved = load();
    assert!(
        saved.enabled && saved.port == 8123 && DirectNetworkConfig::is_short_token(&saved.token)
    );
    let urls = |token: &str| {
        format!("URLs:\n  - http://192.168.1.10:8123/t/{token}\n  - http://10.0.0.5:8123/t/{token}")
    };
    let enabled = "Direct:   enabled (port 8123; starts on next `remota start`)";
    printed(shown, &format!("{enabled}\n{}", urls(&saved.token)));

    let shown = t.run(NOBODY, "direct rotate-token");
    let rotated = load();
    assert_ne!(rotated.token, saved.token);
    printed(shown, &format!("{enabled}\n{}", urls(&rotated.token)));
    printed(
        t.run(NOBODY, "direct off"),
        "Direct:   disabled (port 8123; starts on next `remota start`)",
    );
    assert_eq!(
        load(),
        DirectNetworkConfig {
            enabled: false,
            ..rotated.clone()
        },
        "the code is kept"
    );

    let invalid = "Direct port must be between 1024 and 65535 (excluding 7443 and 17581).";
    for port in ["80", "7443", "17581", "65536", "-1"] {
        failed(t.run(NOBODY, &format!("direct on --port {port}")), invalid);
    }
    assert!(!load().enabled, "a refused port changes nothing");
}

#[test]
fn settings_that_cannot_be_saved_are_an_error() {
    let t = Terminal::new();
    std::fs::write(t.dir.path().join("settings"), "").unwrap();
    let outcome = t.run(NOBODY, "direct on");
    assert_eq!((outcome.code, outcome.stdout.as_str()), (1, ""));
    assert!(outcome.stderr.starts_with("Error: ") && outcome.stderr.len() > "Error: \n".len());
}

#[test]
fn a_peer_is_woken_by_name_or_mac_address() {
    let t = Terminal::new();
    let sent = "Wake packet sent via Relay Mac (11:22:33:44:55:01).";
    printed(t.run(NOBODY, "wake Studio"), sent);
    printed(
        t.run(NOBODY, "wake --broadcast 192.168.1.255 11:22:33:44:55:01"),
        sent,
    );
    assert_eq!(
        t.script.take(),
        [
            "wake Studio None from Test Mac",
            "wake 11:22:33:44:55:01 Some(\"192.168.1.255\") from Test Mac"
        ]
    );

    t.script
        .fail("wake", PlatformError::new("No host can reach it.", 409));
    failed(t.run(NOBODY, "wake Studio"), "No host can reach it.");
    t.script.fail(
        "wake",
        PlatformError::new("No cached MAC address found for 'Mini'.", 404),
    );
    let advice = "No cached MAC address found for 'Mini'. Run `remota status` while the peer is online first, or pass a MAC address (XX:XX:XX:XX:XX:XX).";
    failed(t.run(NOBODY, "wake Mini"), advice);
}

#[test]
fn bad_wake_commands_are_explained() {
    let t = Terminal::new();
    for help in ["wake --help", "wake Mini -h"] {
        printed(t.run(NOBODY, help), WAKE_USAGE);
    }
    for (command, error) in [
        ("wake", WAKE_USAGE),
        ("wake ", WAKE_USAGE),
        ("wake --broadcast 10.0.0.255", WAKE_USAGE),
        (
            "wake Mini --broadcast",
            "Missing IPv4 address after --broadcast.",
        ),
        (
            "wake Mini --broadcast 127.0.0.1",
            "Invalid broadcast IPv4 address: 127.0.0.1",
        ),
        ("wake Mini --now", "Unknown flag: --now"),
        ("wake Mini Max", "Unexpected argument: Max"),
    ] {
        failed(t.run(NOBODY, command), error);
    }
    assert_eq!(t.script.take(), NO_ACTIONS);
}
