//! Every name and port that identifies Remota on the wire, on disk and to the OS.

pub const APP_NAME: &str = "Remota";
pub const CLI_NAME: &str = "remota";
pub const BUNDLE_ID: &str = "app.remota.host";
/// `service` field of `GET /api/device`; peers use it to recognise another Remota host.
pub const SERVICE_ID: &str = "remota";
/// Bonjour service type advertised on the local network.
pub const BONJOUR_SERVICE_TYPE: &str = "_remota._tcp";
/// Proves a loopback request comes from this user's own CLI or app.
pub const LOCAL_KEY_HEADER: &str = "X-Remota-Local";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Loopback port the app always listens on; Tailscale Serve proxies to it.
pub const LOCAL_PORT: u16 = 17581;
/// HTTPS port published on the tailnet through Tailscale Serve.
pub const REMOTE_PORT: u16 = 7443;
/// Default plain-HTTP port for LAN / VPN ("Direct") mode.
pub const DEFAULT_DIRECT_PORT: u16 = 7444;

/// Environment override for the settings file, used by tests and side-by-side runs.
pub const SETTINGS_PATH_ENV: &str = "REMOTA_SETTINGS_PATH";
