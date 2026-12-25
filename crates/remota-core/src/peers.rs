//! Values describing other devices on the tailnet and the local network.

use serde_json::{Value, json};

/// One device from `tailscale status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TailNode {
    pub id: String,
    pub host_name: Option<String>,
    pub dns_name: String,
    pub os: String,
    pub online: bool,
    pub active: Option<bool>,
    pub tailscale_ips: Option<Vec<String>>,
    pub cur_addr: Option<String>,
    pub relay: Option<String>,
    pub last_seen: Option<String>,
}

impl TailNode {
    pub fn has_address(&self, address: &str) -> bool {
        self.tailscale_ips
            .iter()
            .flatten()
            .any(|ip| ip.eq_ignore_ascii_case(address))
    }
}

/// This host's own place on the tailnet once Tailscale Serve is configured.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TailAccess {
    /// `https://<name>.ts.net:7443`
    pub url: String,
    pub addresses: Vec<String>,
    pub peers: Vec<TailNode>,
    pub online: bool,
}

/// Which of our addresses a tailnet viewer should connect to, and who that viewer is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TailLink {
    pub host_ips: Vec<String>,
    pub viewer: Option<TailNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LanInterface {
    pub name: String,
    pub mac: String,
    pub ip: String,
    pub broadcast: String,
    pub subnet: String,
}

impl LanInterface {
    pub fn to_value(&self) -> Value {
        json!({ "mac": self.mac, "ip": self.ip, "broadcast": self.broadcast, "subnet": self.subnet })
    }
}

/// What is remembered about a peer so it can still be woken once it is asleep.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CachedPeerWol {
    pub id: String,
    pub name: String,
    pub dns: String,
    pub host_name: Option<String>,
    pub device_type: Option<String>,
    pub mac: String,
    pub ip: String,
    pub broadcast: String,
    pub subnet: String,
    pub lan: Vec<LanInterface>,
    pub updated_at: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DesktopPeer {
    pub id: String,
    pub name: String,
    pub host_name: Option<String>,
    pub available: bool,
    pub latency_ms: Option<i64>,
    pub network_path: Option<String>,
    pub viewing: bool,
    pub device_type: Option<String>,
    pub url: Option<String>,
    pub lan: Vec<LanInterface>,
    /// Seconds since the Unix epoch.
    pub last_seen: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WakeResult {
    pub mac: String,
    pub via: String,
    pub relayed: bool,
}
