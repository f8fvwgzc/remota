//! Everything the window shows, and the wording derived from it. No AppKit here.

use std::collections::{HashMap, HashSet};

use remota_core::brand;
use remota_core::direct::DirectNetworkConfig;
use remota_core::peers::DesktopPeer;

use crate::host::{DirectInterface, ShareTab, UpdaterState};
use crate::lang;
use crate::troubleshoot::{self, HTTPS_CONSOLE, STARTUP_ERROR, TUN_REQUIRED_ERROR};

/// Which "Copy for AI" button was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AiCopyTarget {
    Tailscale,
    Direct,
    Discovery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WakeFeedback {
    pub message: String,
    pub is_error: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct HubState {
    pub language: String,
    pub device_name: String,
    pub remote_url: Option<String>,
    pub network_error: Option<String>,
    pub display_error: Option<String>,
    pub screen_recording: bool,
    pub accessibility: bool,
    pub launch_at_login: bool,
    pub remote_unlock: bool,
    pub connections: usize,
    pub peers: Vec<DesktopPeer>,
    pub incoming_peers: HashSet<String>,
    pub connecting_peers: Vec<String>,
    pub waking_peers: Vec<String>,
    pub wake_feedback: HashMap<String, WakeFeedback>,
    pub copied_peer: Option<String>,
    pub discovering: bool,
    pub discovery_error: Option<String>,
    pub copied: bool,
    pub direct: DirectNetworkConfig,
    pub direct_interfaces: Vec<DirectInterface>,
    pub selected_direct_address: String,
    pub direct_error: Option<String>,
    pub direct_copied: bool,
    pub share_tab: ShareTab,
    pub ai_copied: Option<AiCopyTarget>,
    pub updater: UpdaterState,
    pub app_version: String,
}

/// The line under the device name on the Tailscale card, and which buttons belong with it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TailscaleCardText {
    pub subtitle: String,
    pub is_warning: bool,
    pub offers_console: bool,
    pub offers_ai: bool,
}

/// The card shown instead of the device list.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EmptyCardText {
    pub symbol: &'static str,
    pub title: String,
    pub subtitle: String,
    pub offers_ai: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusTone {
    Success,
    Warning,
    Incoming,
    Offline,
}

/// The line under a peer's name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PeerLine {
    Status {
        text: String,
        tone: StatusTone,
        tooltip: Option<String>,
    },
    /// Connected through a relay, which the user can look into.
    Relay { text: String, bars: usize },
    Direct {
        text: String,
        bars: usize,
        viewing: bool,
    },
}

impl HubState {
    pub fn t(&self, key: &str) -> String {
        lang::translate(&self.language, key, &[])
    }

    pub fn t_with(&self, key: &str, args: &[(&str, &str)]) -> String {
        lang::translate(&self.language, key, args)
    }

    pub fn permissions_ready(&self) -> bool {
        self.screen_recording && self.accessibility
    }

    pub fn tailscale_active(&self) -> bool {
        self.remote_url.is_some() && self.network_error.is_none()
    }

    pub fn direct_active(&self) -> bool {
        self.direct.enabled && self.direct_error.is_none()
    }

    /// The line under the title of the LAN card.
    pub fn direct_subtitle(&self) -> String {
        match &self.direct_error {
            Some(error) if troubleshoot::is_simple_prerequisite(error) => error.clone(),
            Some(_) => self.t("ai.directFailed"),
            None if self.direct.enabled => self.t("direct.active"),
            None => self.t("direct.inactive"),
        }
    }

    pub fn direct_offers_ai(&self) -> bool {
        let error = self.direct_error.as_deref();
        error.is_some_and(|error| !troubleshoot::is_simple_prerequisite(error))
    }

    fn online(&self) -> bool {
        self.tailscale_active() || self.direct_active()
    }

    pub fn ready(&self) -> bool {
        self.online() && self.permissions_ready()
    }

    pub fn status_text(&self) -> String {
        if !self.online() {
            self.t("status.offline")
        } else if !self.permissions_ready() {
            self.t("status.setupNeeded")
        } else if self.connections > 0 {
            self.t_with(
                "status.connected",
                &[("count", &self.connections.to_string())],
            )
        } else {
            self.t("status.ready")
        }
    }

    /// The interface the user picked, or the best one if that is gone.
    pub fn selected_interface(&self) -> Option<&DirectInterface> {
        self.direct_interfaces
            .iter()
            .find(|interface| interface.address == self.selected_direct_address)
            .or(self.direct_interfaces.first())
    }

    fn active_direct_address(&self) -> Option<&str> {
        // After a failed change the old address still works, after a failed start nothing does.
        let error = self.direct_error.as_deref().unwrap_or_default();
        let started = !error.starts_with(STARTUP_ERROR);
        (started && self.direct.enabled && !self.direct.token.is_empty())
            .then(|| self.selected_interface())?
            .map(|interface| interface.address.as_str())
    }

    pub fn direct_share_url(&self) -> Option<String> {
        self.active_direct_address()
            .map(|ip| share_url(ip, &self.direct))
    }

    /// Same link in capitals, which QR codes store more densely.
    pub fn direct_qr_url(&self) -> Option<String> {
        self.active_direct_address()
            .map(|ip| qr_url(ip, &self.direct))
    }

    pub fn tailscale_card(&self) -> TailscaleCardText {
        let plain = |key| TailscaleCardText {
            subtitle: self.t(key),
            is_warning: false,
            offers_console: false,
            offers_ai: false,
        };
        let Some(error) = &self.network_error else {
            let connected = self.remote_url.is_some();
            return plain(if connected {
                "share.scanOrCopy"
            } else {
                "share.connecting"
            });
        };
        let offers_console = error.contains(HTTPS_CONSOLE);
        TailscaleCardText {
            subtitle: if offers_console {
                self.t("tailscale.httpsRequired")
            } else {
                self.tailscale_error_text(error)
            },
            is_warning: true,
            offers_console,
            offers_ai: !troubleshoot::is_simple_prerequisite(error),
        }
    }

    /// `None` when there are devices to list.
    pub fn empty_card(&self) -> Option<EmptyCardText> {
        if !self.peers.is_empty() {
            return None;
        }
        Some(match &self.discovery_error {
            Some(error) => EmptyCardText {
                symbol: "wifi.exclamationmark",
                title: self.t("devices.errorTitle"),
                subtitle: self.tailscale_error_text(error),
                offers_ai: !troubleshoot::is_simple_prerequisite(error),
            },
            None => EmptyCardText {
                symbol: "laptopcomputer.and.iphone",
                title: self.t(if self.discovering {
                    "devices.looking"
                } else {
                    "devices.emptyTitle"
                }),
                subtitle: self.t("devices.emptySub"),
                offers_ai: false,
            },
        })
    }

    /// Errors that say what to do are shown as they are, the rest as a short summary.
    fn tailscale_error_text(&self, error: &str) -> String {
        if error == TUN_REQUIRED_ERROR {
            self.t("tailscale.tunRequired")
        } else if troubleshoot::is_simple_prerequisite(error) {
            error.to_owned()
        } else {
            self.t("ai.tailscaleFailed")
        }
    }

    /// This Mac is viewing `peer`, rather than the other way round.
    pub fn is_viewing(&self, peer: &DesktopPeer) -> bool {
        peer.available && peer.viewing && !self.incoming_peers.contains(&peer.id)
    }

    /// `now` is in seconds since the Unix epoch.
    pub fn peer_line(&self, peer: &DesktopPeer, now: f64) -> PeerLine {
        let status = |text, tone, tooltip| PeerLine::Status {
            text,
            tone,
            tooltip,
        };
        if self.copied_peer.as_ref() == Some(&peer.id) {
            return status(self.t("share.copied"), StatusTone::Success, None);
        }
        if let Some(feedback) = self.wake_feedback.get(&peer.id).filter(|_| !peer.available) {
            let tone = if feedback.is_error {
                StatusTone::Warning
            } else {
                StatusTone::Success
            };
            let tooltip = feedback.detail.as_ref().unwrap_or(&feedback.message);
            return status(feedback.message.clone(), tone, Some(tooltip.clone()));
        }
        if self.incoming_peers.contains(&peer.id) {
            return status(self.t("devices.controlling"), StatusTone::Incoming, None);
        }
        if !peer.available {
            let offline = self.t("devices.offline");
            let text = match peer.last_seen {
                Some(seen) => {
                    format!(
                        "{offline} · {}",
                        lang::relative_time(&self.language, seen, now)
                    )
                }
                None => offline,
            };
            return status(text, StatusTone::Offline, None);
        }

        let viewing = self.is_viewing(peer);
        let relay = peer
            .network_path
            .as_deref()
            .and_then(|path| path.strip_prefix("relay:"));
        let latency = peer.latency_ms.map(|ms| format!("{ms} ms"));
        let mut parts = Vec::new();
        if viewing {
            parts.push(self.t("devices.connected"));
        }
        if let Some(latency) = latency {
            parts.push(latency);
        } else if !viewing && relay.is_none() {
            parts.push(self.t("devices.online"));
        }
        let bars = signal_bars(relay.is_some(), peer.latency_ms);
        let Some(region) = relay else {
            return PeerLine::Direct {
                text: parts.join(" · "),
                bars,
                viewing,
            };
        };
        parts.push(match region.trim() {
            "" => "DERP".to_owned(),
            region => format!("DERP ({region})"),
        });
        PeerLine::Relay {
            text: parts.join(" · "),
            bars,
        }
    }
}

/// How many of the three signal bars are lit.
fn signal_bars(relayed: bool, latency_ms: Option<i64>) -> usize {
    match latency_ms {
        Some(..60) => 3,
        Some(60..150) => 2,
        Some(_) => 1,
        None if relayed => 2,
        None => 3,
    }
}

fn share_url(ip: &str, direct: &DirectNetworkConfig) -> String {
    let DirectNetworkConfig { port, token, .. } = direct;
    if DirectNetworkConfig::is_short_token(token) {
        format!("http://{ip}:{port}/t/{token}")
    } else {
        format!("http://{ip}:{port}/?token={token}")
    }
}

fn qr_url(ip: &str, direct: &DirectNetworkConfig) -> String {
    let DirectNetworkConfig { port, token, .. } = direct;
    if DirectNetworkConfig::is_short_token(token) {
        format!("HTTP://{ip}:{port}/T/{token}")
    } else {
        share_url(ip, direct)
    }
}

/// The error a wake attempt ends with when no other host can relay the packet.
pub(crate) fn is_missing_relay_error(error: &str) -> bool {
    error.contains(&format!("no online {} peer", brand::APP_NAME)) || error.contains("Not on ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> HubState {
        HubState {
            language: "en".into(),
            ..HubState::default()
        }
    }

    fn ready() -> HubState {
        HubState {
            screen_recording: true,
            accessibility: true,
            ..state()
        }
    }

    fn peer() -> DesktopPeer {
        DesktopPeer {
            id: "p".into(),
            name: "Peer".into(),
            available: true,
            ..DesktopPeer::default()
        }
    }

    fn interface(address: &str) -> DirectInterface {
        DirectInterface {
            address: address.into(),
            label: format!("Wi-Fi · {address}"),
        }
    }

    fn direct(token: &str) -> HubState {
        let direct = DirectNetworkConfig {
            enabled: true,
            port: 7444,
            token: token.into(),
        };
        let direct_interfaces = vec![interface("192.168.1.10"), interface("10.0.0.5")];
        HubState {
            direct,
            direct_interfaces,
            ..ready()
        }
    }

    #[test]
    fn status_badge_puts_offline_before_setup_before_viewers() {
        let mut state = state();
        assert_eq!(
            (state.status_text(), state.ready()),
            ("Offline".into(), false)
        );
        state.remote_url = Some("https://mac.ts.net:7443".into());
        assert_eq!(
            (state.status_text(), state.ready()),
            ("Setup needed".into(), false)
        );
        state.screen_recording = true;
        assert!(!state.ready());
        state.accessibility = true;
        assert_eq!((state.status_text(), state.ready()), ("Ready".into(), true));
        state.connections = 2;
        assert_eq!(state.status_text(), "2 connected");
        state.network_error = Some("down".into());
        assert_eq!(
            (state.status_text(), state.ready()),
            ("Offline".into(), false)
        );
        state.direct.enabled = true;
        assert_eq!(
            (state.status_text(), state.ready()),
            ("2 connected".into(), true)
        );
        state.direct_error = Some("port in use".into());
        assert_eq!(state.status_text(), "Offline");
    }

    #[test]
    fn a_failed_start_is_explained_on_both_tabs_and_shares_no_link() {
        let error = format!("{STARTUP_ERROR}another program uses port 17581.");
        let mut state = direct("A10B2C");
        (state.screen_recording, state.accessibility) = (true, true);
        assert!(state.ready() && state.direct_share_url().is_some());
        state.direct_error = Some(error.clone());
        state.network_error = Some(error.clone());
        assert_eq!(state.status_text(), "Offline");
        assert_eq!(state.direct_share_url(), None);
        assert_eq!(state.direct_qr_url(), None);
        assert_eq!(state.direct_subtitle(), error);
        assert_eq!(state.tailscale_card().subtitle, error);
        assert!(!state.direct_offers_ai() && !state.tailscale_card().offers_ai);

        state.direct_error = Some("bind failed".into());
        assert_ne!(state.direct_subtitle(), "bind failed");
        assert!(state.direct_offers_ai());
    }

    #[test]
    fn direct_links_use_the_selected_address_and_need_a_code() {
        let mut state = direct("A10B2C");
        assert_eq!(
            state.direct_share_url().unwrap(),
            "http://192.168.1.10:7444/t/A10B2C"
        );
        assert_eq!(
            state.direct_qr_url().unwrap(),
            "HTTP://192.168.1.10:7444/T/A10B2C"
        );
        state.selected_direct_address = "10.0.0.5".into();
        assert_eq!(
            state.direct_share_url().unwrap(),
            "http://10.0.0.5:7444/t/A10B2C"
        );
        state.selected_direct_address = "172.16.0.1".into();
        assert_eq!(state.selected_interface(), Some(&interface("192.168.1.10")));

        state.direct.token = "legacy-long-token".into();
        let long = "http://192.168.1.10:7444/?token=legacy-long-token";
        assert_eq!(state.direct_share_url().as_deref(), Some(long));
        assert_eq!(state.direct_qr_url().as_deref(), Some(long));

        for broken in [
            HubState {
                direct_interfaces: vec![],
                ..state.clone()
            },
            HubState {
                direct: DirectNetworkConfig {
                    enabled: false,
                    ..state.direct.clone()
                },
                ..state.clone()
            },
            HubState {
                direct: DirectNetworkConfig {
                    token: String::new(),
                    ..state.direct.clone()
                },
                ..state.clone()
            },
        ] {
            assert_eq!(
                (broken.direct_share_url(), broken.direct_qr_url()),
                (None, None)
            );
        }
    }

    #[test]
    fn tailscale_card_explains_each_error() {
        let card = |error: Option<&str>, url: Option<&str>| {
            HubState {
                network_error: error.map(Into::into),
                remote_url: url.map(Into::into),
                ..ready()
            }
            .tailscale_card()
        };
        let expect = |subtitle: &str, is_warning, offers_console, offers_ai| TailscaleCardText {
            subtitle: subtitle.into(),
            is_warning,
            offers_console,
            offers_ai,
        };
        assert_eq!(
            card(None, None),
            expect("Connecting to Tailscale…", false, false, false)
        );
        assert_eq!(
            card(None, Some("https://mac.ts.net:7443")),
            expect(
                "Scan with your phone, or copy the link",
                false,
                false,
                false
            )
        );
        assert_eq!(
            card(Some("See https://login.tailscale.com/admin/dns"), None),
            expect(
                "Enable HTTPS Certificates in Tailscale Admin",
                true,
                true,
                false
            )
        );
        assert_eq!(
            card(Some(TUN_REQUIRED_ERROR), None),
            expect(
                "Tailscale requires TUN mode (userspace unsupported).",
                true,
                false,
                true
            )
        );
        assert_eq!(
            card(Some("Connect to Tailscale."), None),
            expect("Connect to Tailscale.", true, false, false)
        );
        assert_eq!(
            card(Some("exit code 127"), None),
            expect(
                "Tailscale connection hit an unexpected issue.",
                true,
                false,
                true
            )
        );
    }

    #[test]
    fn empty_card_covers_searching_errors_and_no_devices() {
        let mut state = ready();
        let card = state.empty_card().unwrap();
        assert_eq!(
            (card.title.as_str(), card.offers_ai),
            ("No other devices yet", false)
        );
        assert_eq!(card.symbol, "laptopcomputer.and.iphone");
        state.discovering = true;
        assert_eq!(
            state.empty_card().unwrap().title,
            "Looking for your other devices…"
        );

        for (error, subtitle, offers_ai) in [
            (
                TUN_REQUIRED_ERROR,
                "Tailscale requires TUN mode (userspace unsupported).",
                true,
            ),
            ("Connect to Tailscale.", "Connect to Tailscale.", false),
            (
                "boom",
                "Tailscale connection hit an unexpected issue.",
                true,
            ),
        ] {
            state.discovery_error = Some(error.into());
            let card = state.empty_card().unwrap();
            assert_eq!(
                (card.symbol, card.title.as_str()),
                ("wifi.exclamationmark", "Could not load devices")
            );
            assert_eq!(
                (card.subtitle.as_str(), card.offers_ai),
                (subtitle, offers_ai)
            );
        }
        state.peers = vec![peer()];
        assert_eq!(state.empty_card(), None);
    }

    #[test]
    fn peer_line_for_online_peers() {
        let state = ready();
        let direct = |text: &str, bars, viewing| PeerLine::Direct {
            text: text.into(),
            bars,
            viewing,
        };
        let relay = |text: &str, bars| PeerLine::Relay {
            text: text.into(),
            bars,
        };
        let line = |latency_ms, path: Option<&str>, viewing| {
            let network_path = path.map(Into::into);
            state.peer_line(
                &DesktopPeer {
                    latency_ms,
                    network_path,
                    viewing,
                    ..peer()
                },
                0.0,
            )
        };
        assert_eq!(line(None, None, false), direct("Online", 3, false));
        assert_eq!(
            line(Some(59), Some("direct"), false),
            direct("59 ms", 3, false)
        );
        assert_eq!(line(Some(60), None, false), direct("60 ms", 2, false));
        assert_eq!(line(Some(150), None, false), direct("150 ms", 1, false));
        assert_eq!(
            line(Some(12), None, true),
            direct("Connected · 12 ms", 3, true)
        );
        assert_eq!(line(None, None, true), direct("Connected", 3, true));
        assert_eq!(line(None, Some("relay:"), false), relay("DERP", 2));
        assert_eq!(
            line(None, Some("relay: tok "), false),
            relay("DERP (tok)", 2)
        );
        assert_eq!(
            line(Some(95), Some("relay:tok"), false),
            relay("95 ms · DERP (tok)", 2)
        );
        assert_eq!(
            line(Some(200), Some("relay:tok"), true),
            relay("Connected · 200 ms · DERP (tok)", 1)
        );
        assert_eq!(
            line(None, Some("relay:tok"), true),
            relay("Connected · DERP (tok)", 2)
        );
    }

    #[test]
    fn peer_line_for_offline_incoming_and_feedback() {
        let mut state = ready();
        let offline = DesktopPeer {
            available: false,
            last_seen: Some(1000.0),
            ..peer()
        };
        let status = |text: &str, tone, tooltip: Option<&str>| PeerLine::Status {
            text: text.into(),
            tone,
            tooltip: tooltip.map(Into::into),
        };
        assert_eq!(
            state.peer_line(&offline, 1000.0 + 7200.0),
            status("Offline · 2h ago", StatusTone::Offline, None)
        );
        let unseen = DesktopPeer {
            last_seen: None,
            ..offline.clone()
        };
        assert_eq!(
            state.peer_line(&unseen, 0.0),
            status("Offline", StatusTone::Offline, None)
        );

        let feedback = |is_error, detail: Option<&str>| {
            let detail = detail.map(Into::into);
            HashMap::from([(
                "p".to_owned(),
                WakeFeedback {
                    message: "Msg".into(),
                    is_error,
                    detail,
                },
            )])
        };
        state.wake_feedback = feedback(false, None);
        assert_eq!(
            state.peer_line(&offline, 0.0),
            status("Msg", StatusTone::Success, Some("Msg"))
        );
        state.wake_feedback = feedback(true, Some("why"));
        assert_eq!(
            state.peer_line(&offline, 0.0),
            status("Msg", StatusTone::Warning, Some("why"))
        );
        assert!(matches!(
            state.peer_line(&peer(), 0.0),
            PeerLine::Direct { .. }
        ));

        state.incoming_peers = HashSet::from(["p".to_owned()]);
        let viewing = DesktopPeer {
            viewing: true,
            ..peer()
        };
        assert!(!state.is_viewing(&viewing));
        assert_eq!(
            state.peer_line(&viewing, 0.0),
            status("Controlling this Mac", StatusTone::Incoming, None)
        );
        state.copied_peer = Some("p".into());
        assert_eq!(
            state.peer_line(&viewing, 0.0),
            status("Copied", StatusTone::Success, None)
        );
        assert_eq!(
            state.peer_line(&offline, 0.0),
            status("Copied", StatusTone::Success, None)
        );
    }

    #[test]
    fn missing_relay_errors_are_recognised() {
        assert!(is_missing_relay_error(
            "Not on 10.0.0.0/24 and no online Remota peer on that LAN is available to relay Wake-on-LAN."
        ));
        assert!(!is_missing_relay_error(
            "Could not send Wake-on-LAN packet: UDP send failed"
        ));
    }
}
