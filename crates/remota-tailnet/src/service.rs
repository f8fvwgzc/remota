//! The tailnet as the rest of the host sees it.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use remota_core::peers::{
    CachedPeerWol, DesktopPeer, LanInterface, TailAccess, TailLink, TailNode, WakeResult,
};
use remota_core::settings::SettingsStore;
use remota_core::traits::{MediaHooks, TailnetHost};
use remota_core::{PlatformError, Result};
use serde_json::Value;

use crate::access::{self, AccessError, RECONNECT_GRACE, connect_with_grace};
use crate::cli::TailscaleCli;
use crate::discovery::{self, Discovery, OnPartial, RecentPeers};
use crate::node::network_path;
use crate::peer_cache;
use crate::peer_http::{Curl, PeerTransport};
use crate::recovery::{Cancellation, RecoveryController, RecoveryTiming};
use crate::wake::{WakeRoutes, relay_wake};
use crate::wol::{
    LanAccess, SystemLan, invalid_mac, normalize_mac, send_magic_packet, shares_subnet,
};

/// What the app does when the tailnet connection changes.
pub trait TailnetEvents: Send + Sync {
    /// Accept tailnet requests for this address (`https://<name>.ts.net:7443`), or for none.
    fn set_remote_url(&self, url: Option<&str>);
    /// Keep the address but answer 503 until Tailscale is back.
    fn mark_remote_unavailable(&self);
    /// `access` and `network_error` were updated.
    fn updated(&self);
}

#[derive(Default)]
struct Connection {
    access: Option<TailAccess>,
    network_error: Option<String>,
}

pub struct Tailnet {
    cli: Arc<TailscaleCli>,
    transport: Arc<dyn PeerTransport>,
    lan: Arc<dyn LanAccess>,
    settings: SettingsStore,
    connection: Mutex<Connection>,
    paths: Arc<PathCache>,
}

impl Tailnet {
    pub fn new(settings: SettingsStore) -> Self {
        Self::with_parts(
            settings,
            TailscaleCli::default(),
            Arc::new(Curl::default()),
            Arc::new(SystemLan),
        )
    }

    pub fn with_parts(
        settings: SettingsStore,
        cli: TailscaleCli,
        transport: Arc<dyn PeerTransport>,
        lan: Arc<dyn LanAccess>,
    ) -> Self {
        let (connection, paths) = Default::default();
        Self {
            cli: Arc::new(cli),
            transport,
            lan,
            settings,
            connection,
            paths,
        }
    }

    pub fn is_installed(&self) -> bool {
        self.cli.is_installed()
    }

    pub fn is_online(&self) -> bool {
        self.connection
            .lock()
            .access
            .as_ref()
            .is_some_and(|access| access.online)
    }

    /// Keeps the connection up from now on. Call `sync_now` on the result to connect, and forward
    /// wake and network changes to it.
    pub fn keep_connected(
        self: &Arc<Self>,
        events: impl TailnetEvents + 'static,
    ) -> RecoveryController {
        self.keep_connected_with(events, RecoveryTiming::default(), RECONNECT_GRACE)
    }

    fn keep_connected_with(
        self: &Arc<Self>,
        events: impl TailnetEvents + 'static,
        timing: RecoveryTiming,
        grace: Duration,
    ) -> RecoveryController {
        let tailnet = self.clone();
        RecoveryController::new(
            timing,
            Box::new(move |cancellation| tailnet.sync(&events, grace, cancellation)),
        )
    }

    fn sync(
        &self,
        events: &dyn TailnetEvents,
        grace: Duration,
        cancellation: &Cancellation,
    ) -> bool {
        let result = connect_with_grace(
            self.is_online(),
            grace,
            || self.cli.connect(),
            |duration| cancellation.sleep(duration),
        );
        if cancellation.is_cancelled() {
            return self.is_online();
        }
        let connection = match result {
            Ok(None) => return self.is_online(),
            Ok(Some(access)) => {
                events.set_remote_url(Some(&access.url));
                let network_error = (!access.online).then(|| AccessError::reconnecting().message);
                Connection {
                    access: Some(access),
                    network_error,
                }
            }
            Err(error) => {
                if error.preserves_remote_origin {
                    events.mark_remote_unavailable();
                } else {
                    events.set_remote_url(None);
                }
                log::warn!("Tailscale: {error}");
                Connection {
                    access: None,
                    network_error: Some(error.message),
                }
            }
        };
        *self.connection.lock() = connection;
        events.updated();
        self.is_online()
    }

    /// Every device on the tailnet, straight from Tailscale.
    pub fn nodes(&self) -> Result<Vec<TailNode>> {
        Ok(self.cli.peers()?)
    }

    /// Finds the hosts among `nodes`, or among all devices when that is `None`.
    pub fn discover(
        &self,
        recent: &RecentPeers,
        nodes: Option<&[TailNode]>,
        on_partial: Option<OnPartial<'_>>,
    ) -> Result<Vec<DesktopPeer>> {
        let fetched;
        let nodes = match nodes {
            Some(nodes) => nodes,
            None => {
                fetched = self.nodes()?;
                &fetched
            }
        };
        let discovery = Discovery {
            transport: &*self.transport,
            settings: &self.settings,
            recent,
            on_partial,
            latest_nodes: &|| self.cli.peers().ok(),
        };
        Ok(discovery.run(nodes))
    }

    /// Whether the host at `url` is showing this device's screen; `None` when it does not answer.
    pub fn probe_viewing(&self, url: &str) -> Option<bool> {
        discovery::probe_viewing(&*self.transport, url)
    }

    /// Wakes a computer through any of its known interfaces.
    pub fn wake_interfaces(
        &self,
        interfaces: &[LanInterface],
        broadcast: Option<&str>,
        online_peers: &[DesktopPeer],
        local_name: &str,
    ) -> Result<WakeResult> {
        WakeRoutes {
            local_name,
            local_lans: &self.lan.interfaces(),
            online_peers,
            send_local: &|mac, broadcast| send_magic_packet(&*self.lan, mac, broadcast),
            send_relay: &|url, mac, broadcast| relay_wake(&*self.transport, url, mac, broadcast),
        }
        .wake(interfaces, broadcast)
    }

    /// Like `wake_peer`, with an optional broadcast address to use instead of the remembered one.
    pub fn wake(
        &self,
        query: &str,
        broadcast: Option<&str>,
        local_name: &str,
    ) -> Result<WakeResult> {
        let cached = peer_cache::find(&self.settings, query);
        let interfaces = peer_cache::interfaces_for(query, cached.as_ref());
        if interfaces.is_empty() {
            let mac = normalize_mac(query).ok_or_else(|| {
                PlatformError::new(format!("No cached MAC address found for '{query}'."), 404)
            })?;
            send_magic_packet(&*self.lan, &mac, broadcast)?;
            return Ok(WakeResult {
                mac,
                via: local_name.to_owned(),
                relayed: false,
            });
        }
        let is_local = self
            .matching_interface(&self.lan.interfaces(), &interfaces)
            .is_some();
        // Looking for a relay takes seconds, so only when it is needed.
        let online_peers = if is_local {
            vec![]
        } else {
            let nodes = self.access().map(|access| access.peers);
            self.discover(&RecentPeers::new(), nodes.as_deref(), None)
                .unwrap_or_default()
        };
        self.wake_interfaces(&interfaces, broadcast, &online_peers, local_name)
    }

    /// The lookups the media engine needs.
    pub fn media_hooks(self: &Arc<Self>) -> MediaHooks {
        let (transport, paths, cli) =
            (self.transport.clone(), self.paths.clone(), self.cli.clone());
        MediaHooks {
            check_control_direction: Arc::new(move |viewer, switch_direction| {
                discovery::check_control_direction(&*transport, viewer, switch_direction)
            }),
            connection_path: Arc::new(move |viewer_id, fallback| {
                let cli = cli.clone();
                let lookup = move || cli.peers().ok();
                paths
                    .get(viewer_id, lookup)
                    .or_else(|| fallback.map(str::to_owned))
            }),
        }
    }
}

impl TailnetHost for Tailnet {
    fn access(&self) -> Option<TailAccess> {
        self.connection.lock().access.clone()
    }

    fn network_error(&self) -> Option<String> {
        self.connection.lock().network_error.clone()
    }

    fn link_from(&self, client_ip: Option<&str>) -> Result<TailLink> {
        if let Some(access) = self.access()
            && let Some(link) = access::cached_link(&access, client_ip)?
        {
            return Ok(link);
        }
        Ok(access::link(&self.cli.status()?, client_ip)?)
    }

    fn discover_peers(&self, nodes: &[TailNode]) -> Result<Vec<Value>> {
        if nodes.is_empty() {
            return Ok(vec![]);
        }
        let peers = self.discover(&RecentPeers::new(), Some(nodes), None)?;
        Ok(discovery::peers_payload(&peers, nodes))
    }

    fn lan_interfaces(&self) -> Vec<LanInterface> {
        self.lan.interfaces()
    }

    fn cached_peers(&self) -> Vec<CachedPeerWol> {
        peer_cache::load(&self.settings).into_values().collect()
    }

    fn matching_interface(
        &self,
        local: &[LanInterface],
        lan: &[LanInterface],
    ) -> Option<LanInterface> {
        lan.iter()
            .find(|target| shares_subnet(local, target))
            .cloned()
    }

    fn wake_peer(&self, query: &str, local_name: &str) -> Result<WakeResult> {
        self.wake(query, None, local_name)
    }

    fn wake_mac(&self, mac: &str, broadcast: Option<&str>) -> Result<String> {
        let mac = normalize_mac(mac).ok_or_else(invalid_mac)?;
        send_magic_packet(&*self.lan, &mac, broadcast)?;
        Ok(mac)
    }
}

/// Last known network path per device. Asking Tailscale starts a process, so callers get the
/// cached answer at once while it is refreshed in the background.
#[derive(Default)]
struct PathCache {
    state: Mutex<PathState>,
}

#[derive(Default)]
struct PathState {
    fetched_at: Option<Instant>,
    refreshing: bool,
    paths: HashMap<String, String>,
}

impl PathCache {
    const MAX_AGE: Duration = Duration::from_secs(5);

    fn get(
        self: &Arc<Self>,
        id: &str,
        lookup: impl FnOnce() -> Option<Vec<TailNode>> + Send + 'static,
    ) -> Option<String> {
        let mut state = self.state.lock();
        let known = state.paths.get(id).cloned();
        let stale = state
            .fetched_at
            .is_none_or(|at| at.elapsed() >= Self::MAX_AGE);
        if stale && !state.refreshing {
            let cache = self.clone();
            let refresh = move || cache.store(lookup());
            state.refreshing = thread::Builder::new()
                .name("remota-paths".into())
                .spawn(refresh)
                .is_ok();
        }
        known
    }

    fn store(&self, nodes: Option<Vec<TailNode>>) {
        let mut state = self.state.lock();
        if let Some(nodes) = nodes {
            state.paths = nodes
                .into_iter()
                .filter_map(|node| Some((network_path(&node)?, node.id)))
                .map(|(p, id)| (id, p))
                .collect();
        }
        state.fetched_at = Some(Instant::now());
        state.refreshing = false;
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::net::Ipv4Addr;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::cli::CommandRunner;
    use crate::process::CommandOutput;
    use crate::testing::{FakeTransport, TempDir, eventually};

    /// Stands in for the `tailscale` command.
    struct FakeTailscale {
        /// What `status --json` prints; `None` is a stopped daemon.
        status: Mutex<Option<String>>,
        serve: Mutex<String>,
        calls: Mutex<Vec<String>>,
    }

    impl CommandRunner for FakeTailscale {
        fn run(&self, _: &str, arguments: &[&str]) -> io::Result<CommandOutput> {
            self.calls.lock().push(arguments.join(" "));
            if arguments == ["--version"] {
                return Ok(CommandOutput::default());
            }
            let Some(status) = self.status.lock().clone() else {
                return Ok(CommandOutput {
                    status: 1,
                    stderr: b"down".to_vec(),
                    ..Default::default()
                });
            };
            let stdout = match arguments {
                ["status", ..] => status,
                ["serve", "status", ..] => self.serve.lock().clone(),
                _ => String::new(),
            };
            Ok(CommandOutput {
                stdout: stdout.into_bytes(),
                ..Default::default()
            })
        }
    }

    #[derive(Default)]
    struct FakeLan {
        lans: Vec<LanInterface>,
        sent: Mutex<Vec<Vec<Ipv4Addr>>>,
    }

    impl LanAccess for FakeLan {
        fn interfaces(&self) -> Vec<LanInterface> {
            self.lans.clone()
        }
        fn broadcast(&self, _: &[u8], targets: &[Ipv4Addr]) -> Result<()> {
            self.sent.lock().push(targets.to_vec());
            Ok(())
        }
    }

    fn lan(last: u8, network: &str) -> LanInterface {
        LanInterface {
            name: String::new(),
            mac: format!("AA:BB:CC:DD:EE:{last:02X}"),
            ip: format!("{network}.{last}"),
            broadcast: format!("{network}.255"),
            subnet: format!("{network}.0/24"),
        }
    }

    fn status(online: bool, extra_peer: &str) -> String {
        format!(
            r#"{{"BackendState":"Running","CertDomains":["mac.ts.net"],
                "Self":{{"ID":"self","DNSName":"mac.ts.net.","OS":"macOS","Online":{online},"TailscaleIPs":["100.64.0.1"]}},
                "Peer":{{"a":{{"ID":"air","HostName":"Air","DNSName":"air.ts.net.","OS":"macOS","Online":true,
                "CurAddr":"1.2.3.4:5","TailscaleIPs":["100.64.0.2"]}}{extra_peer}}}}}"#
        )
    }

    struct EventLog(Arc<Mutex<Vec<String>>>);

    impl TailnetEvents for EventLog {
        fn set_remote_url(&self, url: Option<&str>) {
            self.0.lock().push(format!("url {}", url.unwrap_or("none")));
        }
        fn mark_remote_unavailable(&self) {
            self.0.lock().push("unavailable".into());
        }
        fn updated(&self) {
            self.0.lock().push("updated".into());
        }
    }

    struct World {
        dir: TempDir,
        tailscale: Arc<FakeTailscale>,
        lan: Arc<FakeLan>,
        transport: Arc<FakeTransport>,
        tailnet: Arc<Tailnet>,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl World {
        fn new(here: LanInterface, transport: FakeTransport) -> Self {
            let dir = TempDir::new();
            let executable = dir.path().join("tailscale");
            fs::write(&executable, "").unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
            let tailscale = Arc::new(FakeTailscale {
                status: Mutex::new(Some(status(true, ""))),
                serve: Mutex::new("{}".into()),
                calls: Mutex::default(),
            });
            let lan = Arc::new(FakeLan {
                lans: vec![here],
                ..Default::default()
            });
            let transport = Arc::new(transport);
            let tailnet = Arc::new(Tailnet::with_parts(
                SettingsStore::at(dir.path().join("settings.json")),
                TailscaleCli::new(vec![executable.to_str().unwrap().into()], tailscale.clone()),
                transport.clone(),
                lan.clone(),
            ));
            Self {
                dir,
                tailscale,
                lan,
                transport,
                tailnet,
                events: Arc::default(),
            }
        }

        fn simple() -> Self {
            Self::new(lan(1, "192.168.1"), FakeTransport::by_url(&[]))
        }

        fn take_events(&self) -> Vec<String> {
            std::mem::take(&mut self.events.lock())
        }

        fn connect(&self) -> RecoveryController {
            let slow = Duration::from_secs(60);
            let timing = RecoveryTiming {
                fast_interval: slow,
                slow_interval: slow,
                ..Default::default()
            };
            let controller = self.tailnet.keep_connected_with(
                EventLog(self.events.clone()),
                timing,
                Duration::ZERO,
            );
            controller.sync_now();
            controller
        }
    }

    #[test]
    fn connecting_publishes_the_address_and_outages_keep_or_drop_it() {
        let world = World::simple();
        let controller = world.connect();
        assert!(world.tailnet.is_online() && !controller.is_recovering());
        assert_eq!(
            world.take_events(),
            ["url https://mac.ts.net:7443", "updated"]
        );
        assert_eq!(world.tailnet.access().unwrap().addresses, ["100.64.0.1"]);
        assert_eq!(world.tailnet.network_error(), None);

        // The command fails: probably brief, so the address is kept but answers 503.
        *world.tailscale.status.lock() = None;
        assert!(!controller.sync_now());
        assert!(controller.is_recovering());
        assert_eq!(world.take_events(), ["unavailable", "updated"]);
        assert_eq!(world.tailnet.access(), None);
        assert_eq!(world.tailnet.network_error().as_deref(), Some("down"));
    }

    #[test]
    fn a_permanent_problem_withdraws_the_address() {
        let world = World::simple();
        let controller = world.connect();
        world.take_events();
        *world.tailscale.serve.lock() = r#"{"TCP":{"7443":{"TCPForward":"x"}}}"#.into();
        assert!(!controller.sync_now());
        assert_eq!(world.take_events(), ["url none", "updated"]);
        assert_eq!(
            world.tailnet.network_error().as_deref(),
            Some("Tailscale port 7443 already serves a different application.")
        );
    }

    #[test]
    fn an_offline_host_with_its_route_stays_published_but_reports_it() {
        let world = World::simple();
        *world.tailscale.serve.lock() = r#"{"TCP":{"7443":{"HTTPS":true}},"Web":{"mac.ts.net:7443":
            {"Handlers":{"/":{"Proxy":"http://127.0.0.1:17581"}}}}}"#
            .into();
        *world.tailscale.status.lock() = Some(status(false, ""));
        let controller = world.connect();
        assert!(!world.tailnet.is_online() && controller.is_recovering());
        assert_eq!(
            world.take_events(),
            ["url https://mac.ts.net:7443", "updated"]
        );
        assert_eq!(
            world.tailnet.network_error().as_deref(),
            Some("Tailscale is reconnecting...")
        );
    }

    #[test]
    fn links_come_from_what_is_known_and_else_from_tailscale() {
        let world = World::simple();
        let id = |ip| {
            world
                .tailnet
                .link_from(Some(ip))
                .map(|link| link.viewer.unwrap().id)
        };
        assert_eq!(id("100.64.0.2").as_deref(), Ok("air"));
        let _controller = world.connect();
        world.tailscale.calls.lock().clear();
        assert_eq!(id("100.64.0.2").as_deref(), Ok("air"));
        assert!(world.tailscale.calls.lock().is_empty());

        // Joined the tailnet after we connected.
        let new = r#","b":{"ID":"new","DNSName":"new.ts.net.","OS":"linux","Online":true,"TailscaleIPs":["100.64.0.3"]}"#;
        *world.tailscale.status.lock() = Some(status(true, new));
        assert_eq!(id("100.64.0.3").as_deref(), Ok("new"));
        assert_eq!(id("100.64.0.1").unwrap_err().status, 409);
        assert_eq!(id("100.64.0.9").unwrap_err().status, 500);
        assert_eq!(world.tailnet.link_from(None).unwrap_err().status, 409);
    }

    fn air_device(extra: &str) -> String {
        format!(r#"{{"service":"remota","name":"Air"{extra}}}"#)
    }

    #[test]
    fn discovery_returns_rows_for_the_api() {
        let transport =
            FakeTransport::by_url(&[("https://air.ts.net:7443/api/device", 200, &air_device(""))]);
        let world = World::new(lan(1, "192.168.1"), transport);
        assert_eq!(world.tailnet.discover_peers(&[]), Ok(vec![]));
        let nodes = world.tailnet.nodes().unwrap();
        let rows = world.tailnet.discover_peers(&nodes).unwrap();
        assert_eq!(
            (rows.len(), &rows[0]["name"], &rows[0]["networkPath"]),
            (1, &"Air".into(), &"direct".into())
        );
        assert_eq!(
            world
                .tailnet
                .discover(&RecentPeers::new(), None, None)
                .unwrap()
                .len(),
            1
        );
        *world.tailscale.status.lock() = None;
        assert!(
            world
                .tailnet
                .discover(&RecentPeers::new(), None, None)
                .is_err()
        );
    }

    fn remember_mini(world: &World, on: LanInterface) {
        let mini = DesktopPeer {
            id: "mini".into(),
            name: "Mac mini".into(),
            available: true,
            lan: vec![on],
            ..Default::default()
        };
        peer_cache::remember(&world.tailnet.settings, &[mini]);
    }

    #[test]
    fn waking_a_peer_on_our_lan_is_local() {
        let world = World::simple();
        remember_mini(&world, lan(9, "192.168.1"));
        assert_eq!(world.tailnet.cached_peers().len(), 1);
        let result = world.tailnet.wake_peer("mac mini", "Studio").unwrap();
        assert_eq!(
            result,
            WakeResult {
                mac: "AA:BB:CC:DD:EE:09".into(),
                via: "Studio".into(),
                relayed: false
            }
        );
        assert_eq!(
            *world.lan.sent.lock(),
            [vec![Ipv4Addr::new(192, 168, 1, 255), Ipv4Addr::BROADCAST]]
        );
        assert!(world.transport.requests().is_empty() && world.tailscale.calls.lock().is_empty());
    }

    #[test]
    fn waking_a_peer_elsewhere_goes_through_a_host_there() {
        let there = r#","lan":[{"mac":"aa:bb:cc:dd:ee:02","ip":"10.0.0.2","broadcast":"10.0.0.255","subnet":"10.0.0.0/24"}]"#;
        let transport = FakeTransport::by_url(&[
            (
                "https://air.ts.net:7443/api/device",
                200,
                &air_device(there),
            ),
            (
                "https://air.ts.net:7443/api/wake",
                200,
                r#"{"ok":true,"via":"Air"}"#,
            ),
        ]);
        let world = World::new(lan(1, "192.168.1"), transport);
        remember_mini(&world, lan(9, "10.0.0"));
        let result = world.tailnet.wake_peer("mini", "Studio").unwrap();
        assert_eq!(
            result,
            WakeResult {
                mac: "AA:BB:CC:DD:EE:09".into(),
                via: "Air".into(),
                relayed: true
            }
        );
        assert!(world.lan.sent.lock().is_empty());
    }

    #[test]
    fn unknown_peers_can_be_woken_by_mac_only() {
        let world = World::simple();
        let error = world.tailnet.wake_peer("nobody", "Studio").unwrap_err();
        assert_eq!(
            (error.status, error.message.as_str()),
            (404, "No cached MAC address found for 'nobody'.")
        );
        let result = world
            .tailnet
            .wake("12:34:56:78:9a:bc", None, "Studio")
            .unwrap();
        assert_eq!(
            (result.mac.as_str(), result.via.as_str()),
            ("12:34:56:78:9A:BC", "Studio")
        );
        assert_eq!(
            world
                .tailnet
                .wake_mac("aa:bb:cc:dd:ee:01", Some("192.168.1.255"))
                .unwrap(),
            "AA:BB:CC:DD:EE:01"
        );
        for (mac, broadcast) in [
            ("AA-BB-CC-DD-EE-01", None),
            ("AA:BB:CC:DD:EE:01", Some("127.0.0.1")),
            ("AA:BB:CC:DD:EE:01", Some("8.8.8.8")),
        ] {
            assert_eq!(
                world.tailnet.wake_mac(mac, broadcast).unwrap_err().status,
                400
            );
        }
        assert_eq!(world.lan.sent.lock().len(), 2);
    }

    #[test]
    fn interfaces_match_by_subnet() {
        let world = World::simple();
        let targets = [lan(5, "10.0.0"), lan(6, "192.168.1")];
        let found = world
            .tailnet
            .matching_interface(&world.tailnet.lan_interfaces(), &targets);
        assert_eq!(found, Some(targets[1].clone()));
        assert_eq!(world.tailnet.matching_interface(&[], &targets), None);
    }

    #[test]
    fn connection_paths_are_cached_and_refreshed_in_the_background() {
        let world = World::simple();
        let hooks = world.tailnet.media_hooks();
        assert_eq!(
            (hooks.connection_path)("air", Some("relay:fra")).as_deref(),
            Some("relay:fra")
        );
        eventually("the refresh", || {
            (hooks.connection_path)("air", None).as_deref() == Some("direct")
        });
        assert_eq!((hooks.connection_path)("unknown", None), None);
        let status_calls = world
            .tailscale
            .calls
            .lock()
            .iter()
            .filter(|call| *call == "status --json")
            .count();
        assert_eq!(status_calls, 1);
        let viewer = world.tailnet.nodes().unwrap().remove(0);
        assert_eq!((hooks.check_control_direction)(&viewer, false), Ok(()));
        assert_eq!(
            world.transport.requests()[0].url,
            "https://air.ts.net:7443/api/control-state"
        );
        assert!(world.tailnet.is_installed());
        fs::remove_file(world.dir.path().join("tailscale")).unwrap();
        assert!(!world.tailnet.is_installed());
    }
}
