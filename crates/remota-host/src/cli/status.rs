//! `remota status`: what the host reports, what still needs doing, and the other devices.

use std::io::Write;

use remota_core::Result;
use remota_core::brand;
use serde_json::Value;

use super::Cli;
use super::output::{
    array, boolean, dims, integer, object, print_line, print_section, raw_text, rounded, strings,
    text,
};
use crate::troubleshoot::{GUIDE, platform_description};

impl Cli<'_> {
    pub(super) fn status(&mut self) -> i32 {
        if let Some(status) = self.fetch_status() {
            return self.print_status(&status, true);
        }
        let peers = self.env.platform.discover_peers();
        let stderr = &mut *self.out.stderr;
        print_line(stderr, "Status:   Not running");
        print_peers(stderr, peers);
        let action = "Remota is not running. Run `remota start`.".to_owned();
        print_section(stderr, "\nAction required:", &[action]);
        1
    }

    pub(super) fn print_status(&mut self, status: &Value, include_peers: bool) -> i32 {
        let actions = required_actions(status);
        let hints = hints(array(status, "sessions"));
        self.print_host(status, actions.is_empty());
        self.print_direct(object(status, "direct"));
        self.print_displays(array(status, "displays"));
        self.print_sessions(status);
        if let Some(error) = text(status, "lastSessionError") {
            self.out.field("LastError: ", error);
        }
        if let Some(error) = text(status, "displayError") {
            self.out.field("DisplayErr: ", error);
        }
        if include_peers {
            print_peers(self.out.stdout, self.env.platform.discover_peers());
        }
        if !actions.is_empty() {
            self.out.section("\nAction required:", &actions);
        }
        if !hints.is_empty() {
            self.out.section("\nHints:", &hints);
        }
        if !actions.is_empty() || !hints.is_empty() {
            self.out.line(&format!("\nHelp:     {GUIDE}"));
        }
        0
    }

    fn print_host(&mut self, status: &Value, ready: bool) {
        self.out
            .field("Device:   ", raw_text(status, "name").unwrap_or("Mac"));
        let update = object(status, "update");
        let version = raw_text(update, "current").or_else(|| raw_text(update, "currentVersion"));
        if let Some(version) = version.filter(|version| !version.is_empty()) {
            let newer =
                raw_text(update, "available").filter(|new| !new.is_empty() && *new != version);
            let note = newer
                .map(|new| format!(" ({new} available; run `remota update`)"))
                .unwrap_or_default();
            self.out.field("Version:  ", &format!("{version}{note}"));
        }
        let codecs = strings(status, "codecs").join(",");
        let codecs = if codecs.is_empty() { "none" } else { &codecs };
        self.out.field(
            "Host:     ",
            &format!("{}, codecs={codecs}", platform_description()),
        );
        self.out.line(if ready {
            "Status:   Ready"
        } else {
            "Status:   Action required"
        });
        self.out.field(
            "URL:      ",
            raw_text(status, "url").unwrap_or("(unavailable)"),
        );
    }

    fn print_direct(&mut self, direct: &Value) {
        if boolean(direct, "enabled") {
            let port = integer(direct, "port").unwrap_or(brand::DEFAULT_DIRECT_PORT.into());
            self.out.section(
                &format!("Direct:   enabled (port {port})"),
                &strings(direct, "urls"),
            );
        } else {
            self.out.line("Direct:   disabled");
        }
    }

    fn print_displays(&mut self, displays: &[Value]) {
        if displays.is_empty() {
            self.out.line("Displays: none");
        } else {
            let lines: Vec<_> = displays.iter().map(display_line).collect();
            self.out.section("Displays:", &lines);
        }
    }

    fn print_sessions(&mut self, status: &Value) {
        let sessions = array(status, "sessions");
        let connections = integer(status, "connections").unwrap_or(0);
        if !sessions.is_empty() {
            let lines: Vec<_> = sessions.iter().map(session_line).collect();
            self.out.section("Sessions:", &lines);
        } else if connections > 0 {
            self.out.field("Sessions: ", &connections.to_string());
        } else {
            self.out.line("Sessions: none");
        }
    }
}

fn required_actions(status: &Value) -> Vec<String> {
    let mut actions = Vec::new();
    for (key, permission) in [
        ("screenRecording", "Screen Recording"),
        ("accessibility", "Accessibility"),
    ] {
        if !boolean(status, key) {
            actions.push(format!(
                "Enable {permission} for Remota in System Settings -> Privacy & Security -> {permission}."
            ));
        }
    }
    let direct = object(status, "direct");
    let network_error = raw_text(status, "networkError");
    let tailscale_ready =
        raw_text(status, "url").is_some_and(|url| !url.is_empty()) && network_error.is_none();
    let direct_ready = boolean(direct, "enabled")
        && boolean(direct, "listening")
        && !strings(direct, "urls").is_empty()
        && direct.get("error").is_none();
    if !tailscale_ready && !direct_ready {
        let advice = "Connect Tailscale and enable HTTPS on your tailnet, or enable Direct Network (`remota direct on`).";
        actions.push(
            raw_text(direct, "error")
                .or(network_error)
                .unwrap_or(advice)
                .to_owned(),
        );
    }
    if array(status, "displays").is_empty() {
        actions.push(
            "No display detected. Run `remota display add --width 1920 --height 1080 --hidpi` to create a virtual display."
                .into(),
        );
    }
    actions
}

/// Advice for sessions that go through a Tailscale relay.
fn hints(sessions: &[Value]) -> Vec<String> {
    let relayed: Vec<_> = sessions
        .iter()
        .filter_map(|session| raw_text(session, "networkPath")?.strip_prefix("relay:"))
        .map(str::trim)
        .collect();
    if relayed.is_empty() {
        return Vec::new();
    }
    let mut regions: Vec<_> = relayed
        .into_iter()
        .filter(|region| !region.is_empty())
        .collect();
    regions.sort_unstable();
    regions.dedup();
    let relay = if regions.is_empty() {
        "DERP".to_owned()
    } else {
        format!("DERP ({})", regions.join(", "))
    };
    vec![format!(
        "Active session is relayed via {relay}. Run `tailscale netcheck` and check proxy bypass (Tailscale app, 100.64.0.0/10, fd7a:115c:a1e0::/48), IPv6, or router UPnP/NAT-PMP."
    )]
}

fn display_line(display: &Value) -> String {
    let name = text(display, "name")
        .or_else(|| text(display, "id"))
        .unwrap_or("Display");
    let (width, height) = (rounded(display, "width"), rounded(display, "height"));
    let (pixel_width, pixel_height) = (
        rounded(display, "pixelWidth"),
        rounded(display, "pixelHeight"),
    );
    let hz = rounded(display, "refreshRate");
    let mut details = Vec::new();
    if width > 0 && height > 0 {
        details.push(dims(width, height));
    }
    if pixel_width > 0 && pixel_height > 0 && (pixel_width, pixel_height) != (width, height) {
        details.push(format!("{} px", dims(pixel_width, pixel_height)));
    }
    if hz > 0 {
        details.push(format!("{hz}Hz"));
    }
    for (key, label) in [
        ("primary", "primary"),
        ("isVirtual", "virtual"),
        ("hdr", "HDR"),
    ] {
        if boolean(display, key) {
            details.push(label.into());
        }
    }
    details.extend(text(display, "gpu").map(str::to_owned));
    if details.is_empty() {
        name.to_owned()
    } else {
        format!("{name} ({})", details.join(", "))
    }
}

fn session_line(session: &Value) -> String {
    let (width, height) = (rounded(session, "width"), rounded(session, "height"));
    let fps = rounded(session, "fps");
    let mut details = Vec::new();
    if width > 0 && height > 0 {
        details.push(dims(width, height));
    }
    if fps > 0 {
        details.push(format!("{fps}fps"));
    }
    details.extend(
        text(session, "encoder")
            .or_else(|| text(session, "codec"))
            .map(str::to_owned),
    );
    let direct = boolean(session, "direct").then_some("direct");
    details.extend(text(session, "networkPath").or(direct).map(str::to_owned));
    details.extend(text(session, "connectionState").map(str::to_owned));
    details.extend(
        text(session, "iceState")
            .filter(|ice| *ice != "connected")
            .map(|ice| format!("ice={ice}")),
    );
    if session["framesEncoded"].is_number() {
        details.push(format!("frames={}", rounded(session, "framesEncoded")));
    }
    if details.is_empty() {
        text(session, "id").unwrap_or("active").to_owned()
    } else {
        details.join(", ")
    }
}

fn print_peers(to: &mut dyn Write, peers: Result<Vec<Value>>) {
    match peers {
        Err(error) if !error.message.is_empty() => {
            print_line(to, &format!("Peers:    unavailable ({error})"));
        }
        Ok(peers) if !peers.is_empty() => {
            let lines: Vec<_> = peers.iter().map(peer_line).collect();
            print_section(to, "Peers:", &lines);
        }
        _ => print_line(to, "Peers:    none"),
    }
}

fn peer_line(peer: &Value) -> String {
    let available = boolean(peer, "available");
    let mut details: Vec<String> = Vec::new();
    details.extend(
        raw_text(peer, "os")
            .filter(|os| !os.is_empty())
            .map(str::to_owned),
    );
    details.push(if available { "online" } else { "offline" }.into());
    if available {
        let path = raw_text(peer, "networkPath")
            .filter(|path| !path.is_empty())
            .map(str::to_owned);
        let latency = integer(peer, "latencyMs").map(|ms| format!("{ms}ms"));
        let link: Vec<_> = path.into_iter().chain(latency).collect();
        if !link.is_empty() {
            details.push(link.join(" "));
        }
    }
    let summary = format!(
        "{} ({})",
        raw_text(peer, "name").unwrap_or_default(),
        details.join(", ")
    );
    match raw_text(peer, "url").filter(|url| !url.is_empty()) {
        Some(url) => format!("{summary}: {url}"),
        None => summary,
    }
}
