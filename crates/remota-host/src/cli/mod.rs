//! The `remota` command line. It talks to the running app over loopback HTTP, except for Direct
//! settings while the app is not running and for Wake-on-LAN, which it handles itself.

mod api;
mod output;
mod status;

#[cfg(test)]
mod tests;

use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use remota_core::direct::DirectNetworkConfig;
use remota_core::peers::WakeResult;
use remota_core::settings::{LocalKeyStore, SettingsStore};
use remota_core::traits::SystemHost;
use remota_core::{PlatformError, Result, brand};
use serde_json::{Value, json};

use crate::controller::invalid_port_message;
use crate::direct::{DirectAddresses, share_url};
use crate::troubleshoot::GUIDE;
use crate::wol::is_valid_broadcast;
use api::{LocalApi, Reply};
use output::{Output, array, boolean, dims, integer, object, raw_text, strings, text};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const DIRECT_TIMEOUT: Duration = Duration::from_secs(10);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(15);
const START_POLLS: usize = 60;
const START_POLL_INTERVAL: Duration = Duration::from_millis(250);

const DISPLAY_USAGE: &str = "Usage: remota display add --width W --height H [--hidpi] | remove";
const DIRECT_USAGE: &str = "Usage: remota direct on [--port N] | off | rotate-token";
const WAKE_USAGE: &str = "Usage: remota wake <peer|mac> [--broadcast <ip>]";
const NOT_RUNNING: &str = "Remota is not running. Run `remota start` first.";

/// What the command line needs from the operating system and the rest of the app.
pub trait CliPlatform {
    /// Whether another process of this app is running.
    fn is_app_running(&self) -> bool;
    /// Asks every other process of this app to quit, and returns how many were asked.
    fn quit_app(&self) -> usize;
    /// Runs macOS `open` and returns its exit status.
    fn open(&self, args: &[&str]) -> io::Result<i32> {
        let status = Command::new("/usr/bin/open").args(args).status()?;
        Ok(status.code().unwrap_or(1))
    }
    /// Runs the host in this process, without a window, until it is told to stop. Returns the exit
    /// status.
    fn serve(&self) -> i32;
    fn is_tailscale_installed(&self) -> bool;
    /// Rows as in `GET /api/peers`, asked of Tailscale directly because the app may not be running.
    fn discover_peers(&self) -> Result<Vec<Value>>;
    /// Wakes a peer by name or MAC address, relaying through another host if needed. `broadcast`
    /// replaces the remembered broadcast address. The error for a peer that is not known is
    /// `No cached MAC address found for '<target>'.`
    fn wake(&self, target: &str, broadcast: Option<&str>, local_name: &str) -> Result<WakeResult>;
}

/// The services the command line uses.
pub struct CliEnv<'a> {
    pub platform: &'a dyn CliPlatform,
    pub system: &'a dyn SystemHost,
    pub addresses: &'a dyn DirectAddresses,
    pub settings: SettingsStore,
    pub local_key: LocalKeyStore,
    /// Where the running app listens.
    pub address: SocketAddr,
}

impl<'a> CliEnv<'a> {
    /// With the usual settings, key and port.
    pub fn new(
        platform: &'a dyn CliPlatform,
        system: &'a dyn SystemHost,
        addresses: &'a dyn DirectAddresses,
    ) -> Self {
        Self {
            platform,
            system,
            addresses,
            settings: SettingsStore::default(),
            local_key: LocalKeyStore::default(),
            address: (Ipv4Addr::LOCALHOST, brand::LOCAL_PORT).into(),
        }
    }
}

/// Whether the arguments, without the program name, are a command rather than a way to start the
/// app.
pub fn should_handle(args: &[String]) -> bool {
    const COMMANDS: [&str; 12] = [
        "start", "stop", "url", "status", "update", "display", "direct", "wake", "serve", "help",
        "--help", "-h",
    ];
    args.first()
        .is_some_and(|command| COMMANDS.contains(&command.as_str()))
}

/// Runs a command and returns the exit status. `args` leaves out the program name.
pub fn run(
    args: &[String],
    env: &CliEnv<'_>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let mut cli = Cli {
        env,
        api: LocalApi {
            address: env.address,
            key: &env.local_key,
        },
        out: Output { stdout, stderr },
        poll_interval: START_POLL_INTERVAL,
    };
    cli.run(args)
}

/// For a start without arguments: brings an already running app forward. `Some` is the exit status
/// this process should end with.
pub fn activate_existing(platform: &dyn CliPlatform) -> Option<i32> {
    platform.is_app_running().then(|| {
        let bundle = app_bundle_path();
        platform
            .open(&["-a", &bundle.to_string_lossy()])
            .unwrap_or(0)
    })
}

/// The bundle this program runs from, else where the app is normally installed.
pub fn app_bundle_path() -> PathBuf {
    let executable = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .ok();
    if let Some(bundle) = executable.as_deref().and_then(enclosing_bundle) {
        return bundle.to_owned();
    }
    let name = format!("{}.app", brand::APP_NAME);
    let system = Path::new("/Applications").join(&name);
    if system.exists() {
        return system;
    }
    std::env::home_dir()
        .unwrap_or_else(|| "/".into())
        .join("Applications")
        .join(name)
}

/// `X.app` for `X.app/Contents/MacOS/x`.
fn enclosing_bundle(executable: &Path) -> Option<&Path> {
    executable
        .ancestors()
        .nth(3)
        .filter(|bundle| bundle.extension().is_some_and(|ext| ext == "app"))
}

struct Cli<'a> {
    env: &'a CliEnv<'a>,
    api: LocalApi<'a>,
    out: Output<'a>,
    poll_interval: Duration,
}

impl Cli<'_> {
    fn run(&mut self, args: &[String]) -> i32 {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let (command, rest) = args
            .split_first()
            .map_or(("", &[][..]), |(command, rest)| (*command, rest));
        match command {
            "help" | "--help" | "-h" => {
                self.print_help();
                0
            }
            "start" => self.start(),
            "stop" => self.stop(),
            "url" => self.url(),
            "status" => self.status(),
            "update" => self.update(),
            "display" => self.display(rest),
            "direct" => self.direct(rest),
            "wake" => self.wake(rest),
            "serve" => self.serve(rest),
            _ => {
                self.print_help();
                2
            }
        }
    }

    fn print_help(&mut self) {
        self.out.line(&format!(
            "\
Remota - Remote desktop over Tailscale

Usage:
  remota                         Open the Remota desktop window
  remota start [--headless]      Launch host in background and wait until ready
  remota serve                   Run the host in this terminal, without a window
  remota stop                    Stop the running Remota host
  remota status                  Show host status, URL, displays, and online peers
  remota url                     Print this device's HTTPS remote desktop URL
  remota update                  Check for updates (this build has no update feed)
  remota display add --width W --height H [--hidpi]
                                 Create a virtual display
  remota display remove          Remove the virtual display
  remota direct on [--port N]    Enable Direct Network (LAN / VPN) listener
  remota direct off              Disable Direct Network listener
  remota direct rotate-token     Generate a new Direct Network access token
  remota wake <peer|mac>         Send Wake-on-LAN packet to an offline peer or MAC
  remota --help                  Show this help message

Troubleshooting & agent guide: {GUIDE}"
        ));
    }

    fn start(&mut self) -> i32 {
        if let Some(status) = self.fetch_status()
            && raw_text(&status, "url").is_some()
        {
            return self.print_status(&status, false);
        }
        let bundle = app_bundle_path();
        let launched = self.env.platform.open(&[
            "-g",
            "-a",
            &bundle.to_string_lossy(),
            "--args",
            "--headless",
        ]);
        if let Err(error) = launched {
            return self.out.fail(&format!("Could not launch Remota: {error}"));
        }
        let mut last_status = None;
        for _ in 0..START_POLLS {
            if let Some(status) = self.fetch_status() {
                let settled = ["url", "networkError"]
                    .iter()
                    .any(|key| raw_text(&status, key).is_some_and(|v| !v.is_empty()));
                if settled {
                    return self.print_status(&status, false);
                }
                last_status = Some(status);
            }
            std::thread::sleep(self.poll_interval);
        }
        match last_status {
            Some(status) => self.print_status(&status, false),
            None => self.out.fail(&format!(
                "Timed out waiting for Remota host on 127.0.0.1:{}.",
                brand::LOCAL_PORT
            )),
        }
    }

    fn stop(&mut self) -> i32 {
        let stopped = self.env.platform.quit_app() > 0;
        self.out.line(if stopped {
            "Stopped Remota."
        } else {
            "Remota is not running."
        });
        0
    }

    fn serve(&mut self, args: &[&str]) -> i32 {
        match args.first() {
            Some(arg) => self.out.fail(&format!("Unexpected argument: {arg}")),
            None => self.env.platform.serve(),
        }
    }

    fn url(&mut self) -> i32 {
        let Some(status) = self.fetch_status() else {
            return self.out.fail(NOT_RUNNING);
        };
        match raw_text(&status, "url").filter(|url| !url.is_empty()) {
            Some(url) => {
                self.out.line(url);
                0
            }
            None => self.out.fail(
                raw_text(&status, "networkError")
                    .unwrap_or("Tailscale HTTPS URL is not ready yet."),
            ),
        }
    }

    fn update(&mut self) -> i32 {
        let reply = self
            .api
            .request("POST", "/api/update/check", None, UPDATE_TIMEOUT);
        let Some(checked) = reply.ok_json() else {
            return self.fail_reply(&reply, "Could not check for updates.");
        };
        if checked["ok"] == false {
            return self
                .out
                .fail(text(&checked, "error").unwrap_or("Could not check for updates."));
        }
        let update = object(&checked, "update");
        let field = |key| raw_text(update, key).unwrap_or_default();
        let (current, available) = (field("current"), field("available"));
        let state = raw_text(update, "state").unwrap_or("idle");
        if available.is_empty() || available == current || state == "idle" {
            let version = if current.is_empty() {
                String::new()
            } else {
                format!(" ({current})")
            };
            self.out.line(&format!("Up to date{version}."));
            return 0;
        }
        let reply = self
            .api
            .request("POST", "/api/update/install", None, UPDATE_TIMEOUT);
        if !reply.is_ok() {
            return self.fail_reply(&reply, "Could not start update.");
        }
        self.out
            .line(&format!("Updating {current} -> {available}..."));
        0
    }

    fn display(&mut self, args: &[&str]) -> i32 {
        match args.first() {
            None => self.out.fail(DISPLAY_USAGE),
            Some(&"add") => self.add_display(args),
            Some(&"remove") => self.remove_display(),
            Some(action) => self
                .out
                .fail(&format!("Unknown display subcommand: {action}")),
        }
    }

    fn add_display(&mut self, args: &[&str]) -> i32 {
        const FAILED: &str = "Could not create virtual display.";
        let width = int_flag("--width", args).unwrap_or(1920);
        let height = int_flag("--height", args).unwrap_or(1080);
        let body = json!({ "width": width, "height": height, "hiDPI": args.contains(&"--hidpi") });
        let reply = self
            .api
            .request("POST", "/api/displays", Some(&body), DEFAULT_TIMEOUT);
        let Some(row) = reply.ok_json() else {
            return self.fail_request(&reply, FAILED);
        };
        let field = |key, fallback| integer(&row, key).unwrap_or(fallback);
        let (width, height) = (field("width", width), field("height", height));
        let pixels = dims(field("pixelWidth", width), field("pixelHeight", height));
        self.out.field(
            "Display:  ",
            &format!("{} ({pixels} px)", dims(width, height)),
        );
        0
    }

    fn remove_display(&mut self) -> i32 {
        let status = self.fetch_status().unwrap_or_default();
        let displays = array(&status, "displays");
        let Some(id) = displays
            .iter()
            .find(|d| boolean(d, "isVirtual"))
            .and_then(|d| raw_text(d, "id"))
        else {
            return self.out.fail("No virtual display is active.");
        };
        let reply = self.api.request(
            "DELETE",
            &format!("/api/displays/{id}"),
            None,
            DEFAULT_TIMEOUT,
        );
        if !reply.is_ok() {
            return self.fail_request(&reply, "Could not remove virtual display.");
        }
        self.out.line("Display:  removed");
        0
    }

    fn direct(&mut self, args: &[&str]) -> i32 {
        let Some(action) = args.first() else {
            return self.out.fail(DIRECT_USAGE);
        };
        let request = match *action {
            "on" => DirectRequest {
                enabled: Some(true),
                port: int_flag("--port", args),
                rotate_token: false,
            },
            "off" => DirectRequest {
                enabled: Some(false),
                ..Default::default()
            },
            "rotate-token" => DirectRequest {
                rotate_token: true,
                ..Default::default()
            },
            _ => {
                return self
                    .out
                    .fail(&format!("Unknown direct subcommand: {action}"));
            }
        };
        let reply = self
            .api
            .request("POST", "/api/direct", Some(&request.body()), DIRECT_TIMEOUT);
        if matches!(reply, Reply::NotRunning) {
            return match self.save_direct(&request) {
                Ok(config) => self.print_saved_direct(&config),
                Err(error) => self.out.fail(&error.message),
            };
        }
        let Some(direct) = reply.ok_json() else {
            return self.fail_reply(&reply, "Could not update Direct Network settings.");
        };
        let enabled = boolean(&direct, "enabled");
        let port = integer(&direct, "port").unwrap_or(brand::DEFAULT_DIRECT_PORT.into());
        self.out.field(
            "Direct:   ",
            &format!("{} (port {port})", enabled_text(enabled)),
        );
        let urls = strings(&direct, "urls");
        if enabled && !urls.is_empty() {
            self.out.section("URLs:", &urls);
        }
        0
    }

    /// Changes the settings file; the app picks it up when it starts.
    fn save_direct(&self, request: &DirectRequest) -> Result<DirectNetworkConfig> {
        let tailscale_installed = self.env.platform.is_tailscale_installed();
        self.env
            .settings
            .change_direct(tailscale_installed, |config| {
                if let Some(enabled) = request.enabled {
                    config.enabled = enabled;
                }
                if let Some(port) = request.port {
                    config.port = u16::try_from(port)
                        .ok()
                        .filter(|_| DirectNetworkConfig::is_valid_port(port))
                        .ok_or_else(|| PlatformError::new(invalid_port_message(), 400))?;
                }
                if request.rotate_token || (config.enabled && config.token.is_empty()) {
                    config.token = DirectNetworkConfig::generate_token()?;
                }
                Ok(())
            })
    }

    fn print_saved_direct(&mut self, config: &DirectNetworkConfig) -> i32 {
        let state = enabled_text(config.enabled);
        self.out.field(
            "Direct:   ",
            &format!(
                "{state} (port {}; starts on next `remota start`)",
                config.port
            ),
        );
        let interfaces = self.env.addresses.interfaces();
        let urls: Vec<_> = interfaces
            .iter()
            .map(|i| share_url(&i.address, config.port, &config.token))
            .collect();
        if config.enabled && !urls.is_empty() {
            self.out.section("URLs:", &urls);
        }
        0
    }

    fn wake(&mut self, args: &[&str]) -> i32 {
        let request = match WakeRequest::parse(args) {
            Ok(Some(request)) => request,
            Ok(None) => {
                self.out.line(WAKE_USAGE);
                return 0;
            }
            Err(message) => return self.out.fail(&message),
        };
        match self.send_wake(&request) {
            Ok(WakeResult { via, mac, .. }) => {
                self.out
                    .line(&format!("Wake packet sent via {via} ({mac})."));
                0
            }
            Err(error) => self.out.fail(&error.message),
        }
    }

    fn send_wake(&self, request: &WakeRequest<'_>) -> Result<WakeResult> {
        let WakeRequest { target, broadcast } = *request;
        let local_name = self.env.system.device_name();
        self.env.platform.wake(target, broadcast, &local_name).map_err(|mut error| {
            if error.message == format!("No cached MAC address found for '{target}'.") {
                error.message += " Run `remota status` while the peer is online first, or pass a MAC address (XX:XX:XX:XX:XX:XX).";
            }
            error
        })
    }

    fn fetch_status(&self) -> Option<Value> {
        self.api
            .request("GET", "/api/status", None, DEFAULT_TIMEOUT)
            .ok_json()
    }

    fn fail_reply(&mut self, reply: &Reply, fallback: &str) -> i32 {
        match reply {
            Reply::NotRunning => self.out.fail(NOT_RUNNING),
            _ => self.fail_request(reply, fallback),
        }
    }

    fn fail_request(&mut self, reply: &Reply, fallback: &str) -> i32 {
        match reply {
            Reply::Failed(message) => self.out.fail(message),
            Reply::NotRunning => self.out.fail(fallback),
            Reply::Response { .. } => {
                let error = reply
                    .json()
                    .and_then(|body| raw_text(&body, "error").map(str::to_owned));
                self.out.fail(error.as_deref().unwrap_or(fallback))
            }
        }
    }
}

#[derive(Default)]
struct DirectRequest {
    enabled: Option<bool>,
    port: Option<i64>,
    rotate_token: bool,
}

impl DirectRequest {
    fn body(&self) -> Value {
        let mut body = json!({});
        if let Some(enabled) = self.enabled {
            body["enabled"] = enabled.into();
        }
        if let Some(port) = self.port {
            body["port"] = port.into();
        }
        if self.rotate_token {
            body["rotateToken"] = true.into();
        }
        body
    }
}

struct WakeRequest<'a> {
    target: &'a str,
    broadcast: Option<&'a str>,
}

impl<'a> WakeRequest<'a> {
    /// `Ok(None)` asks for the usage text.
    fn parse(args: &[&'a str]) -> Result<Option<Self>, String> {
        let (mut target, mut broadcast) = (None, None);
        let mut args = args.iter().copied();
        while let Some(arg) = args.next() {
            match arg {
                "--broadcast" => {
                    broadcast = Some(
                        args.next()
                            .ok_or("Missing IPv4 address after --broadcast.")?,
                    );
                }
                "--help" | "-h" => return Ok(None),
                flag if flag.starts_with('-') => return Err(format!("Unknown flag: {flag}")),
                name if target.is_none() => target = Some(name),
                extra => return Err(format!("Unexpected argument: {extra}")),
            }
        }
        let target = target
            .filter(|target| !target.is_empty())
            .ok_or(WAKE_USAGE)?;
        if let Some(broadcast) = broadcast.filter(|ip| !is_valid_broadcast(ip)) {
            return Err(format!("Invalid broadcast IPv4 address: {broadcast}"));
        }
        Ok(Some(Self { target, broadcast }))
    }
}

fn enabled_text(enabled: bool) -> &'static str {
    if enabled { "enabled" } else { "disabled" }
}

/// The number after `flag`; `None` when it is missing or not a number.
fn int_flag(flag: &str, args: &[&str]) -> Option<i64> {
    let at = args.iter().position(|arg| *arg == flag)?;
    args.get(at + 1)?.parse().ok()
}
