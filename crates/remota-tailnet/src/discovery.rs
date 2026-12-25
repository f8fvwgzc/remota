//! Finds other Remota hosts among the devices on the tailnet.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use parking_lot::Mutex;
use remota_core::json::{self as object};
use remota_core::peers::{CachedPeerWol, DesktopPeer, TailNode};
use remota_core::settings::SettingsStore;
use remota_core::{PlatformError, Result, brand};
use serde_json::{Value, json};

use crate::names::{compare_names, insertion_sort_by, parse_rfc3339, peer_display_name};
use crate::node::{active_network_path, is_desktop, node_url, trimmed_dns_name};
use crate::peer_cache;
use crate::peer_http::{PeerRequest, PeerTransport, Post};
use crate::wol::parse_lan_list;

const DISCOVER_TIMEOUT: Duration = Duration::from_secs(2);
const VIEWING_TIMEOUT: Duration = Duration::from_millis(1500);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
/// Each probe is a curl process with two pipes, so a large tailnet must not use up our files.
const MAX_PARALLEL_PROBES: usize = 32;

/// Node id to the host name last seen there; used while a peer is offline.
pub type RecentPeers = HashMap<String, String>;
/// Receives everything found so far, each time another peer answers.
pub type OnPartial<'a> = &'a (dyn Fn(&[DesktopPeer]) + Sync);

pub(crate) struct Discovery<'a> {
    pub transport: &'a dyn PeerTransport,
    pub settings: &'a SettingsStore,
    pub recent: &'a RecentPeers,
    pub on_partial: Option<OnPartial<'a>>,
    /// Asks Tailscale again once probing has woken the network paths up.
    pub latest_nodes: &'a (dyn Fn() -> Option<Vec<TailNode>> + Sync),
}

impl Discovery<'_> {
    pub fn run(&self, nodes: &[TailNode]) -> Vec<DesktopPeer> {
        let desktops: Vec<&TailNode> = nodes.iter().filter(|node| is_desktop(node)).collect();
        let cached = peer_cache::load(self.settings);
        let found = Mutex::new(vec![None; desktops.len()]);
        let next = AtomicUsize::new(0);
        let work = || {
            while let Some((index, node)) = {
                let index = next.fetch_add(1, Ordering::Relaxed);
                desktops.get(index).map(|node| (index, *node))
            } {
                self.record(&found, index, self.inspect(node, cached.get(&node.id)));
            }
        };
        let online = desktops.iter().filter(|node| node.online).count();
        thread::scope(|scope| {
            for _ in 1..online.min(MAX_PARALLEL_PROBES) {
                // This thread works too, so failing to start a helper only costs time.
                let _ = thread::Builder::new()
                    .name("remota-probe".into())
                    .spawn_scoped(scope, work);
            }
            work();
        });

        let mut peers = sorted(&found.into_inner());
        let latest = peers
            .iter()
            .any(|peer| peer.available)
            .then(self.latest_nodes)
            .flatten();
        let latest = latest.as_deref().unwrap_or(nodes);
        for peer in peers.iter_mut().filter(|peer| peer.available) {
            let Some(node) = latest.iter().rfind(|node| node.id == peer.id) else {
                continue;
            };
            peer.network_path = active_network_path(node).or(peer.network_path.take());
        }
        peer_cache::remember(self.settings, &peers);
        peers
    }

    fn record(
        &self,
        found: &Mutex<Vec<Option<DesktopPeer>>>,
        index: usize,
        peer: Option<DesktopPeer>,
    ) {
        let available = peer.as_ref().is_some_and(|peer| peer.available);
        let mut slots = found.lock();
        slots[index] = peer;
        let snapshot = self
            .on_partial
            .filter(|_| available)
            .map(|notify| (notify, sorted(&slots)));
        drop(slots);
        if let Some((notify, peers)) = snapshot {
            notify(&peers);
        }
    }

    fn inspect(&self, node: &TailNode, cached: Option<&CachedPeerWol>) -> Option<DesktopPeer> {
        let url = node_url(node).filter(|_| node.online);
        url.and_then(|url| self.probe(node, url, cached))
            .or_else(|| offline_peer(node, cached, self.recent))
    }

    fn probe(
        &self,
        node: &TailNode,
        url: String,
        cached: Option<&CachedPeerWol>,
    ) -> Option<DesktopPeer> {
        let request = PeerRequest::get(format!("{url}/api/device"), DISCOVER_TIMEOUT);
        let response = self
            .transport
            .send(&request)
            .ok()
            .filter(|response| response.status == 200)?;
        let mut peer = online_peer(&response.body, node, url, cached)?;
        let latency = milliseconds(response.total);
        peer.latency_ms = Some(latency);
        // The first request pays for the handshake and for Tailscale finding a direct path. When
        // that made it slow and nobody is waiting, measure again without the setup.
        if latency > 100
            && self.on_partial.is_none()
            && let Ok(warm) = self.transport.send(&request)
            && warm.status == 200
        {
            peer.latency_ms = Some(milliseconds(warm.exchange));
        }
        Some(peer)
    }
}

fn milliseconds(duration: Duration) -> i64 {
    ((duration.as_secs_f64() * 1000.0).round() as i64).max(1)
}

/// Available peers first, then by name.
fn sorted(peers: &[Option<DesktopPeer>]) -> Vec<DesktopPeer> {
    let mut peers: Vec<_> = peers.iter().flatten().cloned().collect();
    insertion_sort_by(&mut peers, |a, b| {
        if a.available == b.available {
            compare_names(&a.name, &b.name).is_lt()
        } else {
            a.available
        }
    });
    peers
}

fn online_peer(
    body: &[u8],
    node: &TailNode,
    url: String,
    cached: Option<&CachedPeerWol>,
) -> Option<DesktopPeer> {
    let device = object::decode(body).ok()?;
    if object::string(&device, "service") != Some(brand::SERVICE_ID) {
        return None;
    }
    let host_name = object::string(&device, "name").unwrap_or_default();
    let name = peer_display_name(host_name, &node.dns_name, node.host_name.as_deref());
    if name.is_empty() {
        return None;
    }
    let mut lan = parse_lan_list(device.get("lan"));
    if lan.is_empty() {
        lan = cached.map(|cached| cached.lan.clone()).unwrap_or_default();
    }
    Some(DesktopPeer {
        id: node.id.clone(),
        name,
        host_name: Some(host_name.to_owned()).filter(|name| !name.is_empty()),
        available: true,
        latency_ms: None,
        network_path: active_network_path(node),
        viewing: object::bool(&device, "viewing").unwrap_or(false),
        device_type: object::string(&device, "deviceType").map(str::to_owned),
        url: Some(url),
        lan,
        last_seen: None,
    })
}

/// A device that does not answer is listed only if it was a host before.
fn offline_peer(
    node: &TailNode,
    cached: Option<&CachedPeerWol>,
    recent: &RecentPeers,
) -> Option<DesktopPeer> {
    let recent = recent.get(&node.id);
    let recent_name = recent.filter(|name| !name.is_empty()).cloned();
    let tailscale_name = node.host_name.as_deref();
    let base = DesktopPeer {
        id: node.id.clone(),
        url: node_url(node),
        last_seen: node
            .last_seen
            .as_deref()
            .and_then(parse_rfc3339)
            .map(|seconds| seconds as f64),
        ..Default::default()
    };
    if let Some(cached) = cached {
        let unnamed = node.dns_name.is_empty() && tailscale_name.unwrap_or_default().is_empty();
        let host_name = recent_name
            .or_else(|| cached.host_name.clone())
            .unwrap_or_else(|| {
                if unnamed {
                    cached.name.clone()
                } else {
                    String::new()
                }
            });
        return Some(DesktopPeer {
            name: peer_display_name(&host_name, &node.dns_name, tailscale_name),
            host_name: cached.host_name.clone(),
            device_type: cached.device_type.clone(),
            lan: cached.lan.clone(),
            ..base
        });
    }
    let name = peer_display_name(recent?, &node.dns_name, tailscale_name);
    Some(DesktopPeer {
        name,
        host_name: recent_name,
        ..base
    })
}

/// Rows for `GET /api/peers`.
pub(crate) fn peers_payload(peers: &[DesktopPeer], nodes: &[TailNode]) -> Vec<Value> {
    let nodes: BTreeMap<&str, &TailNode> =
        nodes.iter().map(|node| (node.id.as_str(), node)).collect();
    peers
        .iter()
        .map(|peer| peer_row(peer, nodes.get(peer.id.as_str()).copied()))
        .collect()
}

fn peer_row(peer: &DesktopPeer, node: Option<&TailNode>) -> Value {
    let dns = node.map(trimmed_dns_name).unwrap_or_default();
    let fallback_url = || match dns {
        "" => String::new(),
        dns => format!("https://{dns}:{}", brand::REMOTE_PORT),
    };
    let mut row = json!({
        "id": peer.id,
        "name": peer.name,
        "dns": dns,
        "os": node.map(|node| node.os.as_str()).unwrap_or_default(),
        "url": peer.url.clone().unwrap_or_else(fallback_url),
        "deviceType": peer.device_type.as_deref().unwrap_or("laptop"),
        "available": peer.available,
        "canWake": !peer.lan.is_empty(),
        "viewing": peer.viewing,
    });
    if let Some(primary) = peer.lan.first() {
        row["mac"] = primary.mac.clone().into();
        row["broadcast"] = primary.broadcast.clone().into();
        row["subnet"] = primary.subnet.clone().into();
    }
    if let Some(latency) = peer.latency_ms {
        row["latencyMs"] = latency.into();
    }
    if let Some(path) = peer.network_path.as_deref().filter(|path| !path.is_empty()) {
        row["networkPath"] = path.into();
    }
    if let Some(last_seen) = node
        .and_then(|node| node.last_seen.as_deref())
        .filter(|seen| !seen.is_empty())
    {
        row["lastSeen"] = last_seen.into();
    }
    row
}

/// Whether the host at `url` is showing this device's screen; `None` when it does not answer.
pub(crate) fn probe_viewing(transport: &dyn PeerTransport, url: &str) -> Option<bool> {
    let request = PeerRequest::get(format!("{url}/api/device"), VIEWING_TIMEOUT);
    let response = transport
        .send(&request)
        .ok()
        .filter(|response| response.status == 200)?;
    let device = object::decode(&response.body).ok()?;
    (object::string(&device, "service") == Some(brand::SERVICE_ID))
        .then(|| object::bool(&device, "viewing").unwrap_or(false))
}

/// Two computers must not control each other at once. Asks a viewer that may itself be a host
/// whether we are controlling it, or tells it to stop when the user chose to switch direction.
///
/// A viewer that does not answer is no host, so it cannot be controlled.
pub(crate) fn check_control_direction(
    transport: &dyn PeerTransport,
    viewer: &TailNode,
    switch_direction: bool,
) -> Result<()> {
    let Some(url) = node_url(viewer).filter(|_| is_desktop(viewer)) else {
        return Ok(());
    };
    let request = PeerRequest {
        url: format!("{url}/api/control-state"),
        timeout: CONTROL_TIMEOUT,
        post: switch_direction.then(|| Post {
            origin: url,
            body: vec![],
        }),
    };
    let answer = transport
        .send(&request)
        .ok()
        .filter(|response| response.status == 200);
    let viewing = answer
        .and_then(|response| object::decode(&response.body).ok())
        .and_then(|state| object::bool(&state, "viewing"));
    if viewing == Some(true) && !switch_direction {
        return Err(PlatformError::reverse_control_active());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use remota_core::peers::LanInterface;

    use super::*;
    use crate::testing::{FakeTransport, TempDir};

    fn node(id: &str, name: &str, online: bool) -> TailNode {
        TailNode {
            id: id.into(),
            host_name: Some(name.into()),
            dns_name: format!("{}.ts.net.", name.to_lowercase()),
            os: "macOS".into(),
            online,
            ..Default::default()
        }
    }

    fn device(name: &str, extra: &str) -> String {
        format!(r#"{{"service":"remota","name":"{name}","deviceType":"desktop"{extra}}}"#)
    }

    struct Setup {
        _dir: TempDir,
        settings: SettingsStore,
        recent: RecentPeers,
    }

    impl Setup {
        fn new() -> Self {
            let dir = TempDir::new();
            let settings = SettingsStore::at(dir.path().join("settings.json"));
            Self {
                _dir: dir,
                settings,
                recent: RecentPeers::new(),
            }
        }

        fn discover(&self, transport: &FakeTransport, nodes: &[TailNode]) -> Vec<DesktopPeer> {
            let settings = &self.settings;
            let recent = &self.recent;
            Discovery {
                transport,
                settings,
                recent,
                on_partial: None,
                latest_nodes: &|| None,
            }
            .run(nodes)
        }
    }

    const LAN: &str = r#","lan":[{"mac":"aa:bb:cc:dd:ee:ff","ip":"192.168.1.20","broadcast":"192.168.1.255","subnet":"192.168.1.0/24"}]"#;

    #[test]
    fn answering_hosts_are_listed_and_remembered_for_later() {
        let setup = Setup::new();
        let nodes = [
            node("1", "Studio", true),
            node("2", "Phone", true),
            node("3", "Air", true),
        ];
        let transport = FakeTransport::by_url(&[
            (
                "https://studio.ts.net:7443/api/device",
                200,
                &device("Studio", &format!(r#","viewing":true{LAN}"#)),
            ),
            (
                "https://phone.ts.net:7443/api/device",
                200,
                r#"{"service":"tailremote","name":"Phone"}"#,
            ),
            (
                "https://air.ts.net:7443/api/device",
                403,
                &device("Air", ""),
            ),
        ]);
        let peers = setup.discover(&transport, &nodes);
        assert_eq!(peers.len(), 1);
        let studio = &peers[0];
        assert_eq!(
            (studio.name.as_str(), studio.available, studio.viewing),
            ("Studio", true, true)
        );
        assert_eq!(studio.url.as_deref(), Some("https://studio.ts.net:7443"));
        assert_eq!(studio.lan[0].mac, "AA:BB:CC:DD:EE:FF");

        // Asleep now, but still listed because it can be woken.
        let mut asleep = node("1", "Studio", false);
        asleep.last_seen = Some("2024-02-29T12:34:56Z".into());
        let peers = setup.discover(&FakeTransport::by_url(&[]), &[asleep]);
        assert_eq!(
            (peers[0].name.as_str(), peers[0].available),
            ("Studio", false)
        );
        assert_eq!(
            (peers[0].lan.len(), peers[0].last_seen),
            (1, Some(1_709_210_096.0))
        );
    }

    #[test]
    fn only_online_desktops_are_probed() {
        let setup = Setup::new();
        let phone = TailNode {
            os: "iOS".into(),
            ..node("2", "Phone", true)
        };
        let nodes = [
            node("1", "Off", false),
            phone,
            TailNode {
                dns_name: "a b".into(),
                ..node("3", "x", true)
            },
        ];
        let transport = FakeTransport::by_url(&[]);
        assert_eq!(setup.discover(&transport, &nodes), []);
        assert_eq!(transport.requests(), []);
    }

    #[test]
    fn slow_first_answers_are_measured_again_without_the_handshake() {
        let setup = Setup::new();
        let transport =
            FakeTransport::answering(vec![Ok((200, device("A", ""))), Ok((200, device("A", "")))])
                .with_timings(Duration::from_millis(240), Duration::from_millis(12));
        let nodes = [node("1", "A", true)];
        assert_eq!(setup.discover(&transport, &nodes)[0].latency_ms, Some(12));
        assert_eq!(transport.requests().len(), 2);
        assert!(
            transport
                .requests()
                .iter()
                .all(|request| request.timeout == DISCOVER_TIMEOUT)
        );

        let quick = FakeTransport::answering(vec![Ok((200, device("A", "")))])
            .with_timings(Duration::from_millis(40), Duration::from_micros(300));
        assert_eq!(setup.discover(&quick, &nodes)[0].latency_ms, Some(40));

        let once =
            FakeTransport::answering(vec![Ok((200, device("A", ""))), Ok((500, String::new()))])
                .with_timings(Duration::from_millis(240), Duration::from_millis(12));
        assert_eq!(setup.discover(&once, &nodes)[0].latency_ms, Some(240));
    }

    #[test]
    fn partial_results_arrive_with_each_answer_and_skip_the_second_measurement() {
        let setup = Setup::new();
        let nodes = [
            node("1", "Beta", true),
            node("2", "Alpha", true),
            node("3", "Gone", false),
        ];
        let transport = FakeTransport::by_url(&[
            (
                "https://beta.ts.net:7443/api/device",
                200,
                &device("Beta", ""),
            ),
            (
                "https://alpha.ts.net:7443/api/device",
                200,
                &device("Alpha", ""),
            ),
        ])
        .with_timings(Duration::from_millis(500), Duration::from_millis(5));
        let partial = Mutex::new(vec![]);
        let on_partial = |peers: &[DesktopPeer]| partial.lock().push(peers.len());
        let peers = Discovery {
            transport: &transport,
            settings: &setup.settings,
            recent: &RecentPeers::from([("3".into(), String::new())]),
            on_partial: Some(&on_partial),
            latest_nodes: &|| {
                Some(vec![TailNode {
                    cur_addr: Some("1.2.3.4:5".into()),
                    ..node("1", "Beta", true)
                }])
            },
        }
        .run(&nodes);
        let names: Vec<_> = peers.iter().map(|peer| peer.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Beta", "Gone"]);
        assert_eq!(peers[1].network_path.as_deref(), Some("direct"));
        assert_eq!((partial.lock().len(), transport.requests().len()), (2, 2));
    }

    #[test]
    fn many_peers_are_all_probed() {
        let setup = Setup::new();
        let nodes: Vec<_> = (0..100)
            .map(|i| node(&i.to_string(), &format!("Host-{i}"), true))
            .collect();
        let transport = FakeTransport::echoing_host(|host| device(host, ""));
        let peers = setup.discover(&transport, &nodes);
        assert_eq!((peers.len(), transport.requests().len()), (100, 100));
        assert_eq!(
            (peers[2].name.as_str(), peers[10].name.as_str()),
            ("host-2", "host-10")
        );
    }

    #[test]
    fn offline_names_come_from_the_best_source() {
        let cached = CachedPeerWol {
            name: "Old".into(),
            host_name: Some("Studio".into()),
            ..Default::default()
        };
        let studio = node("1", "Studio", false);
        let none = RecentPeers::new();
        let recent = RecentPeers::from([("1".into(), "Studio".into())]);
        let name = |node: &TailNode, cached, recent| {
            offline_peer(node, cached, recent).map(|peer| peer.name)
        };
        assert_eq!(name(&studio, None, &none), None);
        assert_eq!(name(&studio, None, &recent).as_deref(), Some("Studio"));
        assert_eq!(
            name(&studio, Some(&cached), &none).as_deref(),
            Some("Studio")
        );
        let nameless = TailNode {
            id: "1".into(),
            ..Default::default()
        };
        let only_name = CachedPeerWol {
            host_name: None,
            ..cached.clone()
        };
        assert_eq!(
            name(&nameless, Some(&only_name), &none).as_deref(),
            Some("Old")
        );
    }

    #[test]
    fn peer_rows_carry_everything_the_viewer_reads() {
        let mut studio = node("peer-1", "Studio", true);
        studio.last_seen = Some("2024-01-01T00:00:00Z".into());
        let peer = DesktopPeer {
            id: "peer-1".into(),
            name: "Studio".into(),
            host_name: Some("Studio".into()),
            available: true,
            latency_ms: Some(8),
            network_path: Some("direct".into()),
            device_type: Some("desktop".into()),
            url: Some("https://studio.ts.net:7443".into()),
            lan: vec![LanInterface {
                mac: "aa:bb:cc:dd:ee:ff".into(),
                ip: "192.168.1.20".into(),
                broadcast: "192.168.1.255".into(),
                subnet: "192.168.1.0/24".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            peers_payload(&[peer], &[studio.clone()]),
            [json!({
                "id": "peer-1", "name": "Studio", "dns": "studio.ts.net", "os": "macOS",
                "url": "https://studio.ts.net:7443", "deviceType": "desktop", "available": true,
                "canWake": true, "viewing": false, "mac": "aa:bb:cc:dd:ee:ff",
                "broadcast": "192.168.1.255", "subnet": "192.168.1.0/24", "latencyMs": 8,
                "networkPath": "direct", "lastSeen": "2024-01-01T00:00:00Z",
            })]
        );
        let bare = DesktopPeer {
            id: "peer-1".into(),
            name: "S".into(),
            ..Default::default()
        };
        let row = &peers_payload(std::slice::from_ref(&bare), &[studio])[0];
        assert_eq!(
            (&row["url"], &row["deviceType"]),
            (&json!("https://studio.ts.net:7443"), &json!("laptop"))
        );
        assert_eq!(row.get("mac"), None);
        assert_eq!(peers_payload(&[bare], &[])[0]["url"], "");
    }

    #[test]
    fn control_direction_blocks_only_a_confirmed_reverse_session() {
        let viewer = node("1", "Air", true);
        let check = |answer, switch| {
            let transport = FakeTransport::answering(vec![answer]);
            (
                check_control_direction(&transport, &viewer, switch),
                transport.requests(),
            )
        };
        let viewing = |value: &str| Ok((200, format!(r#"{{"viewing":{value}}}"#)));
        let (blocked, requests) = check(viewing("true"), false);
        assert_eq!(blocked, Err(PlatformError::reverse_control_active()));
        let expected = PeerRequest::get(
            "https://air.ts.net:7443/api/control-state".into(),
            Duration::from_secs(3),
        );
        assert_eq!(requests, [expected]);

        let (allowed, requests) = check(viewing("true"), true);
        assert_eq!(allowed, Ok(()));
        let post = Post {
            origin: "https://air.ts.net:7443".into(),
            body: vec![],
        };
        assert_eq!(requests[0].post, Some(post));

        for answer in [
            viewing("false"),
            viewing("1"),
            Ok((403, r#"{"viewing":true}"#.into())),
            Err(PlatformError::internal("x")),
        ] {
            assert_eq!(check(answer, false).0, Ok(()));
        }
        let silent = FakeTransport::by_url(&[]);
        let phone = TailNode {
            os: "iOS".into(),
            ..viewer.clone()
        };
        assert_eq!(check_control_direction(&silent, &phone, false), Ok(()));
        assert_eq!(silent.requests(), []);
    }

    #[test]
    fn viewing_is_reported_only_by_our_own_hosts() {
        let probe = |status, body: &str| {
            let transport = FakeTransport::answering(vec![Ok((status, body.to_owned()))]);
            let viewing = probe_viewing(&transport, "https://a.ts.net:7443");
            assert_eq!(transport.requests()[0].timeout, Duration::from_millis(1500));
            viewing
        };
        assert_eq!(
            probe(200, r#"{"service":"remota","viewing":true}"#),
            Some(true)
        );
        assert_eq!(probe(200, r#"{"service":"remota"}"#), Some(false));
        assert_eq!(probe(200, r#"{"service":"other","viewing":true}"#), None);
        assert_eq!(probe(500, r#"{"service":"remota","viewing":true}"#), None);
    }
}
