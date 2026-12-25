//! LAN / VPN ("Direct") mode settings: checked, applied to the listener, saved, or rolled back.

use std::sync::Arc;

use remota_core::direct::DirectNetworkConfig;
use remota_core::http::HostRequest;
use remota_core::json::{self as object};
use remota_core::{PlatformError, Result, brand};
use serde_json::{Value, json};

use super::{HostController, require_local};
use crate::direct::{base_url, qr_url, share_url};

/// Makes the HTTP server listen as configured; on an error it keeps serving as before. It must not
/// call [`HostController::update_direct`], and should hold the server weakly: the server owns the
/// controller, so neither would ever be freed.
pub type ApplyDirect = Arc<dyn Fn(&DirectNetworkConfig) -> Result<()> + Send + Sync>;

/// What to change about LAN mode; `None` and `false` keep the current value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectChange {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
    pub rotate_token: bool,
}

pub(super) struct DirectState {
    config: DirectNetworkConfig,
    listening: bool,
    error: Option<String>,
}

impl DirectState {
    pub fn new(config: DirectNetworkConfig) -> Self {
        Self {
            config,
            listening: false,
            error: None,
        }
    }
}

impl HostController {
    pub fn direct_config(&self) -> DirectNetworkConfig {
        self.direct.lock().config.clone()
    }

    /// Why the last change failed.
    pub fn direct_error(&self) -> Option<String> {
        self.direct.lock().error.clone()
    }

    /// Takes over settings that the command line saved while this app could not be reached yet.
    pub fn reload_direct(&self, tailscale_installed: impl FnOnce() -> bool) {
        let _turn = self.direct_turn.lock();
        let saved = self.services.settings.load_direct(tailscale_installed);
        let mut state = self.direct.lock();
        state.config = saved;
        state.error = None;
    }

    /// Blocks until the listener has changed and the settings are saved. When saving fails, the
    /// listener goes back to the old settings. Changes run one at a time, in order.
    ///
    /// Not for the main thread: the listener may wait for requests that need that thread to finish.
    pub fn update_direct(&self, change: DirectChange) -> Result<DirectNetworkConfig> {
        let _turn = self.direct_turn.lock();
        let updated = self.apply_direct_change(change);
        self.direct.lock().error = updated.as_ref().err().map(|error| error.message.clone());
        updated
    }

    fn apply_direct_change(&self, change: DirectChange) -> Result<DirectNetworkConfig> {
        let current = self.direct_config();
        let next = next_config(&current, change)?;
        (self.services.apply_direct)(&next)?;
        if let Err(error) = self.services.settings.save_direct(&next) {
            if let Err(rollback) = (self.services.apply_direct)(&current) {
                log::warn!("Could not restore the LAN listener: {rollback}");
            }
            return Err(error.into());
        }
        {
            let mut state = self.direct.lock();
            state.listening = next.enabled;
            state.config = next.clone();
        }
        // After the new token is in place, so nobody can still join with the old one.
        if !next.enabled || next.token != current.token {
            self.services.media.end_direct_viewers();
        }
        Ok(next)
    }

    /// The `direct` object of the status payload. Only this user's own CLI and app see the token.
    pub fn direct_status_payload(&self, include_token: bool) -> Value {
        let interfaces = self.services.addresses.interfaces();
        let state = self.direct.lock();
        let (port, token) = (state.config.port, state.config.token.as_str());
        let include_token = include_token && !token.is_empty();
        let addresses: Vec<_> = interfaces
            .iter()
            .map(|interface| {
                let ip = interface.address.as_str();
                let mut row = json!({
                    "interface": interface.name,
                    "address": ip,
                    "label": interface.label,
                    "url": base_url(ip, port),
                });
                if include_token {
                    row["shareUrl"] = share_url(ip, port, token).into();
                    row["qrUrl"] = qr_url(ip, port, token).into();
                }
                row
            })
            .collect();
        let mut payload = json!({
            "enabled": state.config.enabled,
            "listening": state.listening,
            "port": port,
            "addresses": addresses,
        });
        if let Some(error) = &state.error {
            payload["error"] = error.as_str().into();
        }
        if include_token {
            payload["token"] = token.into();
            payload["urls"] = interfaces
                .iter()
                .map(|i| share_url(&i.address, port, token))
                .collect();
        }
        payload
    }

    pub(super) fn post_direct(&self, req: &HostRequest) -> Result<Value> {
        self.update_direct(parse_direct_change(req)?)?;
        Ok(self.direct_status_payload(true))
    }
}

fn next_config(current: &DirectNetworkConfig, change: DirectChange) -> Result<DirectNetworkConfig> {
    let mut next = current.clone();
    if let Some(enabled) = change.enabled {
        next.enabled = enabled;
    }
    if let Some(port) = change.port {
        if !DirectNetworkConfig::is_valid_port(port.into()) {
            return Err(PlatformError::new(invalid_port_message(), 400));
        }
        next.port = port;
    }
    if change.rotate_token || (next.enabled && next.token.is_empty()) {
        next.token = DirectNetworkConfig::generate_token()?;
    }
    Ok(next)
}

pub(crate) fn invalid_port_message() -> String {
    format!(
        "Direct port must be between 1024 and 65535 (excluding {} and {}).",
        brand::REMOTE_PORT,
        brand::LOCAL_PORT
    )
}

fn parse_direct_change(req: &HostRequest) -> Result<DirectChange> {
    require_local(req)?;
    let body = object::decode(&req.body)?;
    let enabled = object::opt_bool(&body, "enabled")?;
    let rotate_token = object::opt_bool(&body, "rotateToken")? == Some(true);
    let port = object::opt_int(&body, "port")?
        .map(|port| {
            u16::try_from(port)
                .ok()
                .filter(|port| *port >= 1024)
                .ok_or_else(|| {
                    PlatformError::new("Direct port must be between 1024 and 65535.", 400)
                })
        })
        .transpose()?;
    Ok(DirectChange {
        enabled,
        port,
        rotate_token,
    })
}
