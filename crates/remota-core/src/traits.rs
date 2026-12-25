//! What the portable host controller needs from the platform it runs on.
//!
//! Every method may be called from any thread and may block. Implementations that need the main
//! thread hop to it themselves.

use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::Result;
use crate::peers::{CachedPeerWol, LanInterface, TailAccess, TailLink, TailNode, WakeResult};

/// `CGDirectDisplayID` on macOS.
pub type DisplayId = u32;

// ---------------------------------------------------------------------------------------------
// Media

#[derive(Debug, Clone, Default)]
pub struct OfferRequest {
    pub sdp: String,
    pub display: DisplayId,
    pub fps: u32,
    pub max_bitrate_mbps: Option<i64>,
    pub show_cursor: bool,
    pub codec: Option<String>,
    pub preferred_codec: Option<String>,
    pub hevc_level: Option<i64>,
    pub max_capture_size: Option<(i64, i64)>,
    pub audio: bool,
    /// Addresses to offer as ICE candidates.
    pub host_ips: Vec<String>,
    pub viewer: Option<TailNode>,
    pub direct: bool,
    pub owner_client_ip: Option<String>,
    pub switch_direction: bool,
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferAnswer {
    pub session_id: String,
    pub sdp: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamUpdate {
    pub max_bitrate_mbps: Option<i64>,
    /// Apply `max_bitrate_mbps` even when it is `None` (which then means "no cap").
    pub update_bitrate: bool,
    pub fps: Option<u32>,
    pub show_cursor: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAccess {
    NotFound,
    Allowed,
    Forbidden,
}

/// Notifications from the media engine. Called without any engine lock held.
#[derive(Clone)]
pub struct MediaEvents {
    pub on_all_sessions_closed: Arc<dyn Fn() + Send + Sync>,
    pub on_session_count_changed: Arc<dyn Fn(usize) + Send + Sync>,
}

pub type ControlDirectionCheck = Arc<dyn Fn(&TailNode, bool) -> Result<()> + Send + Sync>;
pub type ConnectionPathLookup = Arc<dyn Fn(&str, Option<&str>) -> Option<String> + Send + Sync>;

/// Tailnet lookups the media engine makes, injected so it does not depend on Tailscale.
#[derive(Clone)]
pub struct MediaHooks {
    /// Fails with [`crate::PlatformError::reverse_control_active`] when the viewer is itself being
    /// controlled by this host and `switch_direction` is false.
    pub check_control_direction: ControlDirectionCheck,
    /// `direct` or `relay:<region>` for a viewer id, given the last known path.
    pub connection_path: ConnectionPathLookup,
}

pub trait MediaHost: Send + Sync {
    fn set_events(&self, events: MediaEvents);
    fn supported_codecs(&self) -> Vec<String>;
    fn session_count(&self) -> usize;
    fn last_session_error(&self) -> Option<String>;
    fn set_last_session_error(&self, error: Option<String>);
    fn session_summaries(&self) -> Vec<Value>;
    fn is_controlled_by(&self, node_id: &str) -> bool;
    fn has_viewer(&self, address: Option<&str>) -> bool;
    fn end_direct_viewers(&self);
    fn end_viewers(&self, address: Option<&str>);
    fn session_access(
        &self,
        session_id: &str,
        caller_ip: Option<&str>,
        direct: bool,
    ) -> SessionAccess;
    fn answer(&self, offer: OfferRequest) -> Result<OfferAnswer>;
    /// `Ok(false)` means the session is gone.
    fn update_stream(&self, session_id: &str, update: StreamUpdate) -> Result<bool>;
    fn switch_display(
        &self,
        session_id: &str,
        display: DisplayId,
        update: StreamUpdate,
    ) -> Result<bool>;
    fn refresh_display_geometry(&self, display: DisplayId);
    /// `Ok(None)` means the session is gone.
    fn enable_audio(&self, session_id: &str, sdp: &str) -> Result<Option<String>>;
    fn stats(&self, session_id: &str) -> Option<Value>;
    fn close(&self, session_id: &str);
    fn broadcast_text(&self, text: &str);
    fn broadcast_binary(&self, data: &[u8]);
}

// ---------------------------------------------------------------------------------------------
// Displays

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplaySize {
    pub width: i64,
    pub height: i64,
    pub hi_dpi: bool,
    pub refresh_rate: Option<f64>,
}

pub trait DisplayHost: Send + Sync {
    /// Rows for `GET /api/status`, in display order.
    fn list(&self) -> Vec<Value>;
    fn row(&self, id: DisplayId) -> Option<Value>;
    /// Accepts a stable display id, or `"virtual"`.
    fn resolve(&self, id: &str) -> Option<DisplayId>;
    fn main_display(&self) -> DisplayId;
    /// Checks a virtual display size without creating one.
    fn validate_virtual_size(&self, width: i64, height: i64, hi_dpi: bool) -> Result<(i64, i64)>;
    fn set_virtual(&self, size: DisplaySize) -> Result<()>;
    fn remove_virtual(&self) -> Result<()>;
    /// Recreates the virtual display saved in settings, if there was one.
    fn restore_virtual(&self) -> Result<()>;
    /// Switches a display to the mode that best fits the viewer.
    fn match_mode(&self, id: DisplayId, size: DisplaySize) -> Result<()>;
    fn restore_mode(&self, id: DisplayId) -> Result<()>;
    /// Puts back every mode `match_mode` changed.
    fn restore_matched_modes(&self);
}

// ---------------------------------------------------------------------------------------------
// Clipboard, files and drag-and-drop

#[derive(Debug, Clone, Default)]
pub struct UploadRequest {
    pub filename: String,
    pub destination: String,
    pub relative_path: Option<String>,
    pub transfer_id: Option<String>,
    pub is_directory: bool,
    pub destination_path: Option<String>,
}

/// Keeps a destination folder reserved until dropped.
pub trait UploadLease: Send {}

pub struct UploadTarget {
    pub path: PathBuf,
    /// `None` for a directory entry.
    pub file: Option<File>,
    pub relative_path: String,
    pub lease: Option<Box<dyn UploadLease>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFile {
    pub path: PathBuf,
    pub is_regular_file: bool,
}

pub type ClipboardSink = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

pub trait TransferHost: Send + Sync {
    /// Receives encoded [`crate::control_frame::ControlFrame`]s when the host clipboard changes.
    fn set_clipboard_sink(&self, sink: ClipboardSink);
    /// Watches the clipboard only while a viewer is connected.
    fn set_watching(&self, active: bool);
    fn clipboard_text(&self) -> String;
    fn set_clipboard_content(&self, text: Option<&str>, html: Option<&str>) -> Result<()>;
    fn resolve_clipboard_files(&self, names: &[String]) -> Result<Vec<ClipboardFile>>;
    fn write_clipboard_files(&self, files: &[ClipboardFile]);
    fn set_clipboard_files(&self, names: &[String]) -> Result<()> {
        let files = self.resolve_clipboard_files(names)?;
        self.write_clipboard_files(&files);
        Ok(())
    }
    /// Remembers a folder the drop probe found, so an upload may be sent into it.
    fn register_probed_folder(&self, path: &str) -> Option<String>;
    fn create_upload(&self, request: UploadRequest) -> Result<UploadTarget>;
    /// Path and display name for a one-time download token.
    fn lookup_download(&self, token: &str) -> Option<(PathBuf, String)>;
}

/// A point on a display, both axes 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropPoint {
    pub x: f64,
    pub y: f64,
    pub display: DisplayId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTarget {
    pub kind: String,
    pub label: String,
    pub path: Option<String>,
    pub paste_shortcut: String,
}

impl DropTarget {
    pub fn to_value(&self) -> Value {
        let mut row = Map::new();
        row.insert("kind".into(), self.kind.clone().into());
        row.insert("label".into(), self.label.clone().into());
        row.insert("pasteShortcut".into(), self.paste_shortcut.clone().into());
        if let Some(path) = &self.path {
            row.insert("path".into(), path.clone().into());
        }
        Value::Object(row)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DropResult {
    pub pasted: bool,
    pub dropped: bool,
    pub pending: bool,
}

pub trait DropHost: Send + Sync {
    fn probe(&self, point: DropPoint) -> DropTarget;
    /// Drops the files natively; `paste` is the fallback and returns whether it worked.
    fn drop_files(
        &self,
        files: &[ClipboardFile],
        point: DropPoint,
        paste: &dyn Fn() -> bool,
    ) -> DropResult;
    fn paste_at(&self, point: DropPoint) -> bool;
}

// ---------------------------------------------------------------------------------------------
// System, updates and tailnet

pub trait SystemHost: Send + Sync {
    fn device_name(&self) -> String;
    /// `laptop` or `desktop`.
    fn device_type(&self) -> &'static str;
    fn screen_recording_allowed(&self) -> bool;
    fn accessibility_allowed(&self) -> bool;
    fn launch_at_login(&self) -> bool;
    fn wake_display(&self);
}

pub trait UpdateHost: Send + Sync {
    /// The `update` object of `GET /api/status`.
    fn status_payload(&self) -> Value;
    /// Starts installing an available update; false when there is none.
    fn install_available(&self) -> bool;
    /// Returns the error text, if checking failed.
    fn check(&self) -> Option<String>;
}

pub trait TailnetHost: Send + Sync {
    /// `None` while Tailscale is not connected or not installed.
    fn access(&self) -> Option<TailAccess>;
    fn network_error(&self) -> Option<String>;
    fn link_from(&self, client_ip: Option<&str>) -> Result<TailLink>;
    /// Rows for `GET /api/peers`.
    fn discover_peers(&self, nodes: &[TailNode]) -> Result<Vec<Value>>;
    fn lan_interfaces(&self) -> Vec<LanInterface>;
    fn cached_peers(&self) -> Vec<CachedPeerWol>;
    /// The first of `lan` that is on one of `local`'s subnets.
    fn matching_interface(
        &self,
        local: &[LanInterface],
        lan: &[LanInterface],
    ) -> Option<LanInterface>;
    /// Wakes a peer by name, DNS name, IP or MAC, relaying through another host if needed.
    fn wake_peer(&self, query: &str, local_name: &str) -> Result<WakeResult>;
    /// Broadcasts a magic packet on the local network. Returns the normalized MAC.
    fn wake_mac(&self, mac: &str, broadcast: Option<&str>) -> Result<String>;
}
