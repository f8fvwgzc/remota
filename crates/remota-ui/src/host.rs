//! What the window needs from the rest of the app.

use std::fmt;
use std::sync::Arc;

use remota_core::direct::DirectNetworkConfig;
use remota_core::peers::{DesktopPeer, WakeResult};

/// Receives the result of a long call. May be called from any thread, once.
pub type Completion<T> = Box<dyn FnOnce(T) + Send>;
/// Receives results that are not final yet. May be called from any thread, any number of times.
pub type Progress<T> = Arc<dyn Fn(T) + Send + Sync>;

/// The rest of the app, as the window sees it.
///
/// Every method is called on the main thread and must return at once. Long work goes to another
/// thread and answers through its completion, from whatever thread it likes: the window hops back
/// to the main thread itself. Always call the completion, or the control that waits for it stays
/// busy. Errors are texts for the user.
pub trait HubHost: Send + Sync {
    // --- Snapshots, read every two seconds while the window is open ---

    fn local_status(&self) -> LocalStatus;
    fn tailnet_status(&self) -> TailnetStatus;
    /// `laptop` or `desktop`.
    fn device_type(&self) -> &'static str;
    /// Whether the peer with this id is viewing this Mac right now.
    fn is_controlled_by(&self, peer_id: &str) -> bool;

    // --- Direct (LAN / VPN) mode ---

    /// Applies one change. By the time `done` runs, `local_status` reports the outcome.
    fn update_direct(&self, change: DirectChange, done: Completion<Result<(), String>>);

    // --- Tailnet and peers ---

    /// Reads Tailscale's state again. By the time `done` runs, `tailnet_status` is up to date.
    fn sync_tailnet(&self, done: Completion<()>);
    /// Finds the user's other hosts among the tailnet's devices and the remembered ones. When
    /// `partial` is given, it gets the growing list while the search goes on.
    fn discover_peers(
        &self,
        partial: Option<Progress<Vec<DesktopPeer>>>,
        done: Completion<Result<Vec<DesktopPeer>, String>>,
    );
    /// The list shown in the window changed; the status menu shows the same one.
    fn peers_updated(&self, peers: &[DesktopPeer]);
    /// Asks a peer whether this Mac is viewing it. `None` when it does not answer.
    fn probe_viewing(&self, peer_url: &str, done: Completion<Option<bool>>);
    /// Opens a peer's desktop in a browser. Report the progress with
    /// [`crate::Hub::set_connecting_peers`] and [`crate::Hub::set_peer_viewing`].
    fn open_peer(&self, peer: &DesktopPeer);
    fn wake_peer(&self, request: WakeRequest, done: Completion<Result<WakeResult, String>>);

    // --- macOS permissions and services ---

    /// Shows the system's permission prompt or the matching pane of System Settings.
    fn request_permission(&self, permission: Permission);
    /// By the time `done` runs, `local_status` reports the outcome.
    fn set_launch_at_login(&self, enabled: bool, done: Completion<Result<(), ServiceError>>);
    /// Registers or removes the daemon that types on the lock screen. By the time `done` runs,
    /// `local_status` reports the outcome.
    fn set_remote_unlock(&self, enabled: bool, done: Completion<Result<(), ServiceError>>);
    /// File name of the daemon's launchd plist, for error reports.
    fn remote_unlock_plist(&self) -> String;
    /// Opens the Login Items pane of System Settings.
    fn open_login_items_settings(&self);

    // --- Updates. After any change call `Hub::rerender` ---

    fn updater_state(&self) -> UpdaterState;
    fn app_version(&self) -> String;
    /// The user asked for a check, so report the outcome even when there is nothing new.
    fn check_for_updates(&self);
    /// Checks quietly if the last check was long ago.
    fn check_for_updates_if_stale(&self);
    fn install_update(&self, release: &UpdateRelease);
    /// Tries again after [`UpdaterState::Error`].
    fn retry_update(&self);

    // --- Odds and ends ---

    /// Replaces the contents of the clipboard.
    fn copy_text(&self, text: &str);
    /// Opens a web page in the default browser.
    fn open_url(&self, url: &str);
    /// The sharing tab shown last time.
    fn saved_share_tab(&self) -> ShareTab;
    fn save_share_tab(&self, tab: ShareTab);
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LocalStatus {
    pub device_name: String,
    pub display_error: Option<String>,
    pub screen_recording: bool,
    pub accessibility: bool,
    pub launch_at_login: ServiceStatus,
    pub remote_unlock: ServiceStatus,
    /// Viewers connected to this Mac.
    pub connections: usize,
    pub direct: DirectNetworkConfig,
    pub direct_error: Option<String>,
    /// Addresses direct mode can be reached at, best first.
    pub direct_interfaces: Vec<DirectInterface>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TailnetStatus {
    /// `https://<name>.ts.net:7443`, or `None` while Tailscale is not connected.
    pub url: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirectInterface {
    pub address: String,
    /// What the user picks from, such as `Wi-Fi · 192.168.1.10`.
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectChange {
    Enabled(bool),
    Port(u16),
    /// Replaces the access code and signs out browsers that used the old one.
    RotateToken,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WakeRequest {
    pub peer: DesktopPeer,
    /// Everything in the list, because an online peer on the same network can relay the packet.
    pub peers: Vec<DesktopPeer>,
    pub local_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    ScreenRecording,
    Accessibility,
}

/// `SMAppService.Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServiceStatus {
    #[default]
    NotRegistered,
    Enabled,
    RequiresApproval,
    NotFound,
    Unknown(isize),
}

impl fmt::Display for ServiceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRegistered => f.write_str("notRegistered"),
            Self::Enabled => f.write_str("enabled"),
            Self::RequiresApproval => f.write_str("requiresApproval"),
            Self::NotFound => f.write_str("notFound"),
            Self::Unknown(raw) => write!(f, "unknown({raw})"),
        }
    }
}

/// An `NSError` from `SMAppService`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceError {
    pub domain: String,
    pub code: isize,
    pub message: String,
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.domain, self.code, self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateRelease {
    pub version: String,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum UpdaterState {
    #[default]
    Idle,
    Checking,
    Available(UpdateRelease),
    /// `progress` runs from 0 to 1.
    Downloading {
        version: String,
        progress: f64,
    },
    Verifying,
    Installing,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShareTab {
    #[default]
    Tailscale,
    Direct,
}

/// An error to show in an alert that offers a "Copy for AI" text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorReport {
    /// A second report with the same tag replaces the first instead of adding a window.
    pub tag: &'static str,
    pub title: String,
    pub summary: String,
    /// What was being done, in English.
    pub context: String,
    pub raw_error: String,
    pub status: String,
}
