//! Other devices on the tailnet, and waking them.

use std::collections::HashMap;

use remota_core::http::HostRequest;
use remota_core::json::{self as object};
use remota_core::peers::{CachedPeerWol, LanInterface, TailAccess};
use remota_core::{PlatformError, Result};
use serde_json::{Value, json};

use super::{HostController, require_tailnet};
use crate::text::{is_rfc3339, natural_cmp};
use crate::wol::{INVALID_MAC, normalize_mac};

impl HostController {
    pub(super) fn peers(&self, req: &HostRequest) -> Result<Value> {
        require_tailnet(req)?;
        let tailnet = &self.services.tailnet;
        match tailnet.access().filter(|access| access.online) {
            Some(access) => Ok(tailnet.discover_peers(&access.peers)?.into()),
            None => Ok(json!([])),
        }
    }

    /// Wakes a peer by name, for this user only, or broadcasts for a MAC address on behalf of
    /// another host.
    pub(super) fn wake(&self, req: &HostRequest) -> Result<Value> {
        require_tailnet(req)?;
        let tailnet = &self.services.tailnet;
        let body = object::decode(&req.body)?;
        let local_name = self.services.system.device_name();
        if req.local
            && let Some(peer) = object::opt_string(&body, "peer")?.filter(|peer| !peer.is_empty())
        {
            let woken = tailnet.wake_peer(&peer, &local_name)?;
            return Ok(
                json!({ "ok": true, "mac": woken.mac, "via": woken.via, "relayed": woken.relayed }),
            );
        }
        let mac = object::string(&body, "mac")
            .and_then(normalize_mac)
            .ok_or_else(|| PlatformError::new(INVALID_MAC, 400))?;
        let broadcast = object::opt_string(&body, "broadcast")?;
        let mac = tailnet.wake_mac(&mac, broadcast.as_deref())?;
        Ok(json!({ "ok": true, "mac": mac, "via": local_name, "relayed": false }))
    }

    /// Remembered peers that are offline and on a network this computer can broadcast to.
    pub(super) fn wakeable_peers(
        &self,
        local: &[LanInterface],
        access: Option<&TailAccess>,
    ) -> Vec<Value> {
        if local.is_empty() {
            return Vec::new();
        }
        let nodes: HashMap<_, _> = access
            .iter()
            .flat_map(|access| &access.peers)
            .map(|node| (node.id.as_str(), node))
            .collect();
        let mut cached = self.services.tailnet.cached_peers();
        cached.sort_by(|a, b| natural_cmp(&a.name, &b.name));
        cached
            .iter()
            .filter_map(|peer| {
                let node = nodes.get(peer.id.as_str());
                if node.is_some_and(|node| node.online) {
                    return None;
                }
                let lan = self.services.tailnet.matching_interface(local, &peer.lan)?;
                let last_seen = node
                    .and_then(|node| node.last_seen.as_deref())
                    .filter(|t| is_rfc3339(t));
                Some(wakeable_row(peer, &lan, last_seen))
            })
            .collect()
    }
}

fn wakeable_row(peer: &CachedPeerWol, lan: &LanInterface, last_seen: Option<&str>) -> Value {
    let mut row = json!({
        "id": peer.id,
        "name": peer.name,
        "mac": lan.mac,
        "broadcast": lan.broadcast,
        "subnet": lan.subnet,
    });
    if let Some(device_type) = peer.device_type.as_deref().filter(|t| !t.is_empty()) {
        row["deviceType"] = device_type.into();
    }
    if let Some(last_seen) = last_seen {
        row["lastSeen"] = last_seen.into();
    }
    row
}
