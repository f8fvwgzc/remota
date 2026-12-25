//! LAN addresses of peers seen online, kept in the settings so they can be woken once asleep.

use std::collections::BTreeMap;

use remota_core::json::{self as object, Object};
use remota_core::peers::{CachedPeerWol, DesktopPeer, LanInterface};
use remota_core::settings::SettingsStore;
use remota_core::{clock, json};
use serde_json::{Value, json};

use crate::names::lowercase;
use crate::node::object_field;
use crate::wol::{normalize_mac, parse_lan_list};

const SETTINGS_KEY: &str = "wolPeers";

/// Host part of a URL this crate built.
pub(crate) fn url_host(url: &str) -> Option<&str> {
    let authority = url.split_once("://")?.1.split('/').next()?;
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host);
    (!host.is_empty()).then_some(host)
}

fn parse(id: &str, row: &Object) -> Option<CachedPeerWol> {
    let text = |key| object::string(row, key).unwrap_or_default().to_owned();
    let mut peer = CachedPeerWol {
        id: id.to_owned(),
        name: json::string(row, "name")
            .filter(|name| !name.is_empty())?
            .to_owned(),
        dns: text("dns"),
        host_name: Some(text("hostName").trim().to_owned()).filter(|name| !name.is_empty()),
        device_type: json::string(row, "deviceType").map(str::to_owned),
        mac: normalize_mac(json::string(row, "mac")?)?,
        ip: text("ip"),
        broadcast: text("broadcast"),
        subnet: text("subnet"),
        lan: parse_lan_list(row.get("lan")),
        updated_at: json::double(row, "updatedAt").unwrap_or(0.0),
    };
    let primary = primary_interface(&peer);
    if peer.lan.is_empty() && is_usable(&primary) {
        peer.lan.push(primary);
    }
    Some(peer)
}

/// The address fields older entries kept outside `lan`.
fn primary_interface(peer: &CachedPeerWol) -> LanInterface {
    LanInterface {
        name: String::new(),
        mac: peer.mac.clone(),
        ip: peer.ip.clone(),
        broadcast: peer.broadcast.clone(),
        subnet: peer.subnet.clone(),
    }
}

fn is_usable(lan: &LanInterface) -> bool {
    lan.ip.parse::<std::net::Ipv4Addr>().is_ok() && crate::wol::is_valid_broadcast(&lan.broadcast)
}

fn row(peer: &DesktopPeer, primary: &LanInterface, now: f64) -> Value {
    let mut row = json!({
        "name": peer.name,
        "dns": peer.url.as_deref().and_then(url_host).unwrap_or_default(),
        "mac": primary.mac,
        "ip": primary.ip,
        "broadcast": primary.broadcast,
        "subnet": primary.subnet,
        "lan": peer.lan.iter().map(LanInterface::to_value).collect::<Vec<_>>(),
        "updatedAt": now,
    });
    for (key, value) in [
        ("hostName", &peer.host_name),
        ("deviceType", &peer.device_type),
    ] {
        if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
            row[key] = value.into();
        }
    }
    row
}

/// Keyed by node id.
pub fn load(settings: &SettingsStore) -> BTreeMap<String, CachedPeerWol> {
    let root = settings.read();
    let rows = object_field(&root, SETTINGS_KEY).into_iter().flatten();
    rows.filter_map(|(id, row)| Some((id.clone(), parse(id, row.as_object()?)?)))
        .collect()
}

/// Remembers every available peer that reported a LAN address.
pub(crate) fn remember(settings: &SettingsStore, peers: &[DesktopPeer]) {
    let updates: Vec<_> = peers
        .iter()
        .filter(|peer| peer.available)
        .filter_map(|peer| Some((peer, peer.lan.first()?)))
        .collect();
    if updates.is_empty() {
        return;
    }
    let now = clock::unix_seconds();
    let saved = settings.update(|root| {
        let mut rows = object_field(root, SETTINGS_KEY)
            .cloned()
            .unwrap_or_default();
        rows.extend(
            updates
                .iter()
                .map(|(peer, primary)| (peer.id.clone(), row(peer, primary, now))),
        );
        root.insert(SETTINGS_KEY.into(), Value::Object(rows));
    });
    if let Err(error) = saved {
        log::warn!("Could not remember LAN addresses of peers: {error}");
    }
}

/// Finds a peer by MAC, or else by id, name, DNS name, first DNS label, or part of a name.
pub fn find(settings: &SettingsStore, query: &str) -> Option<CachedPeerWol> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    let peers: Vec<_> = load(settings).into_values().collect();
    if let Some(mac) = normalize_mac(query) {
        return peers
            .into_iter()
            .find(|p| p.mac == mac || p.lan.iter().any(|lan| lan.mac == mac));
    }
    let query = lowercase(query);
    let matchers: [&dyn Fn(&CachedPeerWol) -> bool; 5] = [
        &|p| lowercase(&p.id) == query,
        &|p| lowercase(&p.name) == query,
        &|p| lowercase(&p.dns) == query,
        &|p| {
            p.dns
                .split('.')
                .find(|label| !label.is_empty())
                .is_some_and(|l| lowercase(l) == query)
        },
        &|p| lowercase(&p.name).contains(&query) || lowercase(&p.dns).contains(&query),
    ];
    matchers
        .iter()
        .find_map(|matches| peers.iter().find(|peer| matches(peer)))
        .cloned()
}

/// The interfaces to wake for a query: the one with that MAC, or all the peer has.
pub(crate) fn interfaces_for(query: &str, cached: Option<&CachedPeerWol>) -> Vec<LanInterface> {
    let lan = cached.map(|peer| peer.lan.as_slice()).unwrap_or_default();
    match normalize_mac(query.trim()) {
        Some(mac) => lan
            .iter()
            .find(|lan| lan.mac == mac)
            .cloned()
            .into_iter()
            .collect(),
        None => lan.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn lan(mac: &str, ip: &str, broadcast: &str, subnet: &str) -> LanInterface {
        let name = String::new();
        LanInterface {
            name,
            mac: mac.into(),
            ip: ip.into(),
            broadcast: broadcast.into(),
            subnet: subnet.into(),
        }
    }

    fn studio() -> DesktopPeer {
        DesktopPeer {
            id: "node-studio".into(),
            name: "Mac Studio".into(),
            available: true,
            device_type: Some("desktop".into()),
            url: Some("https://mac-studio.tailnet.ts.net:7443".into()),
            lan: vec![lan(
                "10:20:30:40:50:60",
                "192.168.50.10",
                "192.168.50.255",
                "192.168.50.0/24",
            )],
            ..Default::default()
        }
    }

    #[test]
    fn peers_survive_a_round_trip_and_are_found_every_way() {
        let dir = TempDir::new();
        let settings = SettingsStore::at(dir.path().join("sub/settings.json"));
        assert!(find(&settings, "Mac Studio").is_none());
        remember(&settings, &[studio()]);
        let loaded = load(&settings).remove("node-studio").unwrap();
        assert_eq!(loaded.lan, studio().lan);
        assert_eq!(
            (loaded.mac.as_str(), loaded.subnet.as_str()),
            ("10:20:30:40:50:60", "192.168.50.0/24")
        );
        assert_eq!(
            (loaded.dns.as_str(), loaded.device_type.as_deref()),
            ("mac-studio.tailnet.ts.net", Some("desktop"))
        );
        assert!(loaded.updated_at > 1_700_000_000.0);
        for query in [
            "Mac Studio",
            " mac studio ",
            "NODE-STUDIO",
            "mac-studio",
            "mac-studio.tailnet.ts.net",
            "studio",
            "10:20:30:40:50:60",
        ] {
            assert_eq!(
                find(&settings, query).map(|p| p.id).as_deref(),
                Some("node-studio"),
                "{query}"
            );
        }
        for query in ["nonexistent", "", "  ", "10:20:30:40:50:61"] {
            assert_eq!(find(&settings, query), None, "{query}");
        }
    }

    #[test]
    fn peers_that_are_offline_or_have_no_lan_are_not_written() {
        let dir = TempDir::new();
        let settings = SettingsStore::at(dir.path().join("settings.json"));
        remember(
            &settings,
            &[
                DesktopPeer {
                    available: false,
                    ..studio()
                },
                DesktopPeer {
                    lan: vec![],
                    ..studio()
                },
            ],
        );
        assert!(!settings.path().exists());
    }

    #[test]
    fn older_and_damaged_entries_are_read_safely() {
        let dir = TempDir::new();
        let settings = SettingsStore::at(dir.path().join("settings.json"));
        let rows = json!({
            "old": {"name": "Old", "mac": "aa:bb:cc:dd:ee:01", "ip": "10.0.0.2", "broadcast": "10.0.0.255", "hostName": "  "},
            "bare": {"name": "Bare", "mac": "aa:bb:cc:dd:ee:02"},
            "no-mac": {"name": "X"},
            "no-name": {"name": "", "mac": "aa:bb:cc:dd:ee:03"},
            "not-an-object": 5,
        });
        settings
            .update(|root| drop(root.insert(SETTINGS_KEY.into(), rows)))
            .unwrap();
        let loaded = load(&settings);
        assert_eq!(loaded.keys().collect::<Vec<_>>(), ["bare", "old"]);
        assert_eq!(
            loaded["old"].lan,
            [lan("AA:BB:CC:DD:EE:01", "10.0.0.2", "10.0.0.255", "")]
        );
        assert_eq!(
            (loaded["old"].host_name.as_ref(), loaded["old"].updated_at),
            (None, 0.0)
        );
        assert_eq!(loaded["bare"].lan, []);
    }

    #[test]
    fn a_mac_selects_its_own_interface() {
        let first = lan(
            "11:22:33:44:55:01",
            "10.0.0.10",
            "10.0.0.255",
            "10.0.0.0/24",
        );
        let second = lan(
            "11:22:33:44:55:02",
            "192.168.2.10",
            "192.168.2.255",
            "192.168.2.0/24",
        );
        let cached = CachedPeerWol {
            lan: vec![first, second.clone()],
            ..Default::default()
        };
        assert_eq!(
            interfaces_for(" 11:22:33:44:55:02", Some(&cached)),
            [second]
        );
        assert_eq!(interfaces_for("11:22:33:44:55:03", Some(&cached)), []);
        assert_eq!(interfaces_for("Workstation", Some(&cached)).len(), 2);
        assert_eq!(interfaces_for("Workstation", None), []);
    }

    #[test]
    fn concurrent_updates_keep_each_others_keys() {
        let dir = TempDir::new();
        let settings = SettingsStore::at(dir.path().join("settings.json"));
        std::thread::scope(|scope| {
            for i in 0..20 {
                let settings = &settings;
                scope.spawn(move || {
                    if i % 2 == 0 {
                        remember(settings, &[studio()]);
                    } else {
                        settings
                            .update(|root| drop(root.insert("other".into(), "1.2.3".into())))
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(settings.read()["other"], "1.2.3");
        assert_eq!(load(&settings)["node-studio"].mac, "10:20:30:40:50:60");
    }

    #[test]
    fn url_hosts() {
        assert_eq!(url_host("https://a.ts.net:7443"), Some("a.ts.net"));
        assert_eq!(url_host("https://a.ts.net/x"), Some("a.ts.net"));
        assert_eq!((url_host("a.ts.net"), url_host("https://")), (None, None));
    }
}
