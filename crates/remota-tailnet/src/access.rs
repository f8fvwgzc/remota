//! This host's place on the tailnet: what `tailscale status` and `tailscale serve` report, and the
//! rules for publishing a private HTTPS route to it.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use remota_core::json::{self as object, Object};
use remota_core::peers::{TailAccess, TailLink, TailNode};
use remota_core::{PlatformError, brand};
use serde_json::Value;

use crate::node::{node_url, object_field, parse_node, string_list};

/// How long to wait before the single retry after a brief outage while connected.
pub const RECONNECT_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessError {
    pub message: String,
    /// Likely to go away by itself, such as during sleep and wake.
    pub is_transient: bool,
    /// The published route is still ours, so its address stays valid while reconnecting.
    pub preserves_remote_origin: bool,
    /// HTTP status when it reaches an API caller.
    pub status: u16,
}

pub(crate) type AccessResult<T> = Result<T, AccessError>;

impl AccessError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            is_transient: false,
            preserves_remote_origin: false,
            status: 500,
        }
    }

    pub fn transient(message: impl Into<String>, preserves_remote_origin: bool) -> Self {
        Self {
            is_transient: true,
            preserves_remote_origin,
            ..Self::new(message)
        }
    }

    pub fn reconnecting() -> Self {
        Self::transient("Tailscale is reconnecting...", true)
    }

    pub fn reconnecting_unconfigured() -> Self {
        Self::transient("Tailscale is reconnecting...", false)
    }

    pub fn tun_required() -> Self {
        Self::new(
            "Tailscale userspace networking (TUN=false) is not supported. \
             Enable Tailscale TUN mode (or use Tailscale.app), or use Direct Network.",
        )
    }
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AccessError {}

impl From<PlatformError> for AccessError {
    fn from(error: PlatformError) -> Self {
        Self {
            status: error.status,
            ..Self::new(error.message)
        }
    }
}

impl From<AccessError> for PlatformError {
    fn from(error: AccessError) -> Self {
        Self::new(error.message, error.status)
    }
}

/// The parts of `tailscale status --json` that matter here.
#[derive(Debug, Clone, Default)]
pub(crate) struct TailscaleStatus {
    backend_state: String,
    tun: Option<bool>,
    pub own: Option<TailNode>,
    pub peers: Vec<TailNode>,
    cert_domains: Vec<String>,
}

impl TailscaleStatus {
    pub fn parse(data: &[u8]) -> AccessResult<Self> {
        let root = object::decode(data)?;
        let backend_state = object::string(&root, "BackendState")
            .ok_or_else(|| AccessError::new("Unexpected Tailscale status output."))?;
        let peers = object_field(&root, "Peer")
            .into_iter()
            .flat_map(Object::values);
        Ok(Self {
            backend_state: backend_state.to_owned(),
            tun: object::bool(&root, "TUN"),
            own: object_field(&root, "Self").and_then(parse_node),
            peers: peers
                .filter_map(Value::as_object)
                .filter_map(parse_node)
                .collect(),
            cert_domains: string_list(&root, "CertDomains").unwrap_or_default(),
        })
    }

    pub fn require_running(&self) -> AccessResult<()> {
        match self.backend_state.as_str() {
            "Running" => Ok(()),
            "Starting" => Err(AccessError::reconnecting()),
            _ => Err(AccessError::new("Connect to Tailscale.")),
        }
    }
}

/// Checks that Tailscale can carry an HTTPS route and says where this host would be reachable.
pub(crate) fn validate_status(data: &[u8], allow_offline_self: bool) -> AccessResult<TailAccess> {
    let status = TailscaleStatus::parse(data)?;
    status.require_running()?;
    if status.tun == Some(false) {
        return Err(AccessError::tun_required());
    }
    let reachable = status.own.as_ref().and_then(|own| {
        let addresses = own.tailscale_ips.clone().filter(|ips| !ips.is_empty())?;
        Some((own.online, addresses, node_url(own)?))
    });
    let Some((online, addresses, url)) = reachable else {
        return Err(AccessError::new(
            "A Tailscale address and DNS name are required for HTTPS.",
        ));
    };
    if !online && !allow_offline_self {
        return Err(AccessError::reconnecting());
    }
    if online && status.cert_domains.is_empty() {
        return Err(AccessError::new(
            "Enable MagicDNS and HTTPS Certificates in your Tailscale Admin Console \
             (https://login.tailscale.com/admin/dns).",
        ));
    }
    Ok(TailAccess {
        url,
        addresses,
        peers: status.peers,
        online,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServeRoute {
    AlreadyConfigured,
    NeedsConfigure,
}

/// Decides whether our route exists, may be added, or would clash with something else.
///
/// Only an entry that does nothing but proxy `/` to our own loopback port counts as ours. Anything
/// else on the port, and any public (Funnel) exposure of it, is refused rather than overwritten.
pub(crate) fn evaluate_serve_config(config: &Object, authority: &str) -> AccessResult<ServeRoute> {
    let port = brand::REMOTE_PORT;
    let suffix = format!(":{port}");
    let conflict = || {
        AccessError::new(format!(
            "Tailscale port {port} already serves a different application."
        ))
    };

    if let Some(funnel) = object_field(config, "AllowFunnel")
        && funnel
            .keys()
            .any(|key| key.ends_with(&suffix) && object::bool(funnel, key) == Some(true))
    {
        return Err(AccessError::new(format!(
            "Tailscale port {port} is public. {} requires a private Serve route.",
            brand::APP_NAME
        )));
    }

    let tcp = object_field(config, "TCP").and_then(|tcp| tcp.get(&port.to_string()));
    let is_https = tcp
        .and_then(Value::as_object)
        .and_then(|tcp| object::bool(tcp, "HTTPS"))
        == Some(true);
    if tcp.is_some() && !is_https {
        return Err(conflict());
    }

    let entries: BTreeMap<&str, &Value> = object_field(config, "Web")
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.ends_with(&suffix))
        .map(|(key, value)| (key.as_str(), value))
        .collect();
    if entries.is_empty() {
        return if tcp.is_some() {
            Err(conflict())
        } else {
            Ok(ServeRoute::NeedsConfigure)
        };
    }
    if !entries.values().all(|entry| is_own_web_entry(entry)) {
        return Err(conflict());
    }
    if is_https && entries.contains_key(authority) {
        return Ok(ServeRoute::AlreadyConfigured);
    }
    Ok(ServeRoute::NeedsConfigure)
}

fn is_own_web_entry(entry: &Value) -> bool {
    let handlers = entry
        .as_object()
        .and_then(|entry| object_field(entry, "Handlers"));
    let Some(root) = handlers
        .filter(|h| h.len() == 1)
        .and_then(|h| object_field(h, "/"))
    else {
        return false;
    };
    // Present but null still means the entry is something we did not write.
    if root.contains_key("Path") || root.contains_key("Text") {
        return false;
    }
    let port = brand::LOCAL_PORT;
    object::string(root, "Proxy").is_some_and(|proxy| {
        proxy == format!("http://127.0.0.1:{port}") || proxy == format!("http://localhost:{port}")
    })
}

/// `<name>.ts.net:7443`, the key Tailscale files our route under.
pub(crate) fn authority(access: &TailAccess) -> &str {
    access.url.strip_prefix("https://").unwrap_or(&access.url)
}

fn own_device_error() -> AccessError {
    let message = format!(
        "This is your own Mac. Choose another desktop from the {} menu.",
        brand::APP_NAME
    );
    AccessError {
        status: 409,
        ..AccessError::new(message)
    }
}

fn ipv4_first(addresses: &[String]) -> Vec<String> {
    let (v6, v4): (Vec<_>, Vec<_>) = addresses.iter().cloned().partition(|a| a.contains(':'));
    [v4, v6].concat()
}

fn has_ip(node: &TailNode, ip: &str) -> bool {
    node.tailscale_ips.iter().flatten().any(|own| own == ip)
}

/// Finds the viewer in what is already known. `Ok(None)` means it is worth asking Tailscale again.
pub(crate) fn cached_link(
    access: &TailAccess,
    client_ip: Option<&str>,
) -> AccessResult<Option<TailLink>> {
    if access.addresses.is_empty() {
        return Ok(None);
    }
    let client_ip = client_ip
        .filter(|ip| !access.addresses.iter().any(|own| own == ip))
        .ok_or_else(own_device_error)?;
    let viewer = access
        .peers
        .iter()
        .find(|peer| has_ip(peer, client_ip))
        .cloned();
    Ok(viewer.map(|viewer| TailLink {
        host_ips: ipv4_first(&access.addresses),
        viewer: Some(viewer),
    }))
}

pub(crate) fn link(status: &TailscaleStatus, client_ip: Option<&str>) -> AccessResult<TailLink> {
    let own = status.own.as_ref();
    let addresses = own
        .and_then(|own| own.tailscale_ips.as_ref())
        .filter(|ips| !ips.is_empty())
        .ok_or_else(|| AccessError::new("Tailscale address unavailable."))?;
    let client_ip = client_ip
        .filter(|ip| !addresses.iter().any(|address| address == ip))
        .ok_or_else(own_device_error)?;
    let viewer = status
        .peers
        .iter()
        .find(|peer| has_ip(peer, client_ip))
        .cloned()
        .ok_or_else(|| AccessError::new("Could not identify the viewing device on Tailscale."))?;
    Ok(TailLink {
        host_ips: ipv4_first(addresses),
        viewer: Some(viewer),
    })
}

/// Connects, retrying once after `grace` when an already connected host hits a brief outage.
///
/// `sleep` returns false when cancelled, which makes this return `Ok(None)`.
pub(crate) fn connect_with_grace(
    was_connected: bool,
    grace: Duration,
    mut connect: impl FnMut() -> AccessResult<TailAccess>,
    mut sleep: impl FnMut(Duration) -> bool,
) -> AccessResult<Option<TailAccess>> {
    let first = connect();
    let retry = was_connected
        && match &first {
            Ok(access) => !access.online,
            Err(error) => error.is_transient,
        };
    if !retry {
        return first.map(Some);
    }
    if !sleep(grace) {
        return Ok(None);
    }
    let route_lost = first.is_err_and(|error| !error.preserves_remote_origin);
    connect().map(Some).map_err(|mut error| {
        // Once an attempt found the route gone, a later vaguer failure must not bring it back.
        error.preserves_remote_origin &= !route_lost;
        error
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTHORITY: &str = "new-mac.tail12345.ts.net:7443";

    fn status(
        backend: &str,
        tun: Option<&str>,
        online: bool,
        dns: &str,
        ips: &str,
        certs: &str,
    ) -> Vec<u8> {
        let tun = tun.map(|v| format!(r#""TUN":{v},"#)).unwrap_or_default();
        format!(
            r#"{{"BackendState":"{backend}",{tun}"Self":{{"ID":"self-1","DNSName":"{dns}","OS":"macOS",
                "Online":{online},"TailscaleIPs":[{ips}]}},"CertDomains":[{certs}],"Peer":{{}}}}"#
        )
        .into_bytes()
    }

    fn simple(backend: &str, tun: Option<&str>, online: bool) -> Vec<u8> {
        let certs = if online {
            r#""mac.tailnet.ts.net""#
        } else {
            ""
        };
        status(
            backend,
            tun,
            online,
            "mac.tailnet.ts.net.",
            r#""100.64.0.1""#,
            certs,
        )
    }

    #[test]
    fn offline_self_is_reconnecting_unless_allowed() {
        let error = validate_status(&simple("Running", None, false), false).unwrap_err();
        assert_eq!(error, AccessError::reconnecting());
        assert!(error.is_transient && error.preserves_remote_origin);
        assert_eq!(error.message, "Tailscale is reconnecting...");
        assert!(
            !validate_status(&simple("Running", None, false), true)
                .unwrap()
                .online
        );
    }

    #[test]
    fn missing_address_or_name_is_a_configuration_error() {
        let certs = r#""mac.tail12345.ts.net""#;
        for data in [
            status("Running", None, true, "mac.tail12345.ts.net.", "", certs),
            status("Running", None, true, "", r#""100.64.0.1""#, certs),
        ] {
            let error = validate_status(&data, false).unwrap_err();
            assert_eq!(
                error.message,
                "A Tailscale address and DNS name are required for HTTPS."
            );
            assert!(!error.is_transient);
        }
    }

    #[test]
    fn online_without_certificates_is_a_configuration_error() {
        let data = status("Running", None, true, "mac.ts.net.", r#""100.64.0.1""#, "");
        let error = validate_status(&data, false).unwrap_err();
        assert!(
            error
                .message
                .starts_with("Enable MagicDNS and HTTPS Certificates")
        );
    }

    #[test]
    fn backend_states_map_to_errors() {
        let starting = validate_status(br#"{"BackendState":"Starting"}"#, false).unwrap_err();
        assert_eq!(starting, AccessError::reconnecting());
        let stopped = validate_status(br#"{"BackendState":"Stopped"}"#, false).unwrap_err();
        assert_eq!(
            (stopped.message.as_str(), stopped.is_transient),
            ("Connect to Tailscale.", false)
        );
        let odd = validate_status(b"{}", false).unwrap_err();
        assert_eq!(odd.message, "Unexpected Tailscale status output.");
        let garbage = validate_status(b"oops", false).unwrap_err();
        assert_eq!(
            (garbage.message.as_str(), garbage.status),
            ("Invalid JSON object.", 400)
        );
    }

    #[test]
    fn userspace_networking_is_refused() {
        let error = validate_status(&simple("Running", Some("false"), true), false).unwrap_err();
        assert_eq!(error, AccessError::tun_required());
        assert!(!error.is_transient && error.message.contains("TUN=false"));
        for tun in [Some("true"), None, Some("null")] {
            let access = validate_status(&simple("Running", tun, true), false).unwrap();
            assert_eq!(access.url, "https://mac.tailnet.ts.net:7443");
            assert_eq!(access.addresses, ["100.64.0.1"]);
        }
    }

    #[test]
    fn backend_state_is_checked_before_tun_and_tun_before_online() {
        let error = |data: Vec<u8>| validate_status(&data, false).unwrap_err();
        assert_eq!(
            error(simple("Starting", Some("false"), true)),
            AccessError::reconnecting()
        );
        assert_eq!(
            error(simple("Stopped", Some("false"), true)).message,
            "Connect to Tailscale."
        );
        assert_eq!(
            error(simple("Running", Some("false"), false)),
            AccessError::tun_required()
        );
    }

    fn evaluate(json: &str) -> AccessResult<ServeRoute> {
        evaluate_serve_config(&object::decode(json.as_bytes()).unwrap(), AUTHORITY)
    }

    fn web(host: &str, handlers: &str) -> String {
        format!(r#""{host}.tail12345.ts.net:7443":{{"Handlers":{{{handlers}}}}}"#)
    }

    fn https(web: &[String]) -> String {
        format!(
            r#"{{"TCP":{{"7443":{{"HTTPS":true}}}},"Web":{{{}}}}}"#,
            web.join(",")
        )
    }

    const OURS: &str = r#""/":{"Proxy":"http://127.0.0.1:17581"}"#;

    #[test]
    fn own_routes_are_accepted_even_after_a_rename() {
        use ServeRoute::{AlreadyConfigured, NeedsConfigure};
        let other_port = r#""new-mac.tail12345.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8080"}}}"#;
        for (config, expected) in [
            ("{}".to_owned(), NeedsConfigure),
            (
                https(&[web("new-mac", OURS), other_port.to_owned()]),
                AlreadyConfigured,
            ),
            (
                https(&[web("new-mac", r#""/":{"Proxy":"http://localhost:17581"}"#)]),
                AlreadyConfigured,
            ),
            (https(&[web("old-mac", OURS)]), NeedsConfigure),
            (
                https(&[web("old-mac", OURS), web("new-mac", OURS)]),
                AlreadyConfigured,
            ),
            (
                format!(r#"{{"Web":{{{}}}}}"#, web("new-mac", OURS)),
                NeedsConfigure,
            ),
        ] {
            assert_eq!(evaluate(&config), Ok(expected), "{config}");
        }
    }

    #[test]
    fn foreign_mixed_and_raw_tcp_routes_are_refused() {
        let own_and_api = format!(r#"{OURS},"/api":{{"Proxy":"http://127.0.0.1:9000"}}"#);
        for config in [
            https(&[web("old-mac", r#""/":{"Proxy":"http://127.0.0.1:8080"}"#)]),
            https(&[web("old-mac", &own_and_api)]),
            https(&[web(
                "old-mac",
                r#""/app":{"Proxy":"http://127.0.0.1:17581"}"#,
            )]),
            https(&[web("old-mac", r#""/":{"Path":"/var/www"}"#)]),
            https(&[web(
                "old-mac",
                r#""/":{"Proxy":"http://127.0.0.1:17581","Path":null}"#,
            )]),
            https(&[web(
                "old-mac",
                r#""/":{"Proxy":"http://127.0.0.1:17581","Text":"hi"}"#,
            )]),
            https(&[web("old-mac", r#""/":{"Proxy":"http://127.0.0.1:17581/"}"#)]),
            r#"{"TCP":{"7443":{"TCPForward":"127.0.0.1:17581"}}}"#.to_owned(),
            r#"{"TCP":{"7443":{"HTTPS":1}}}"#.to_owned(),
            r#"{"TCP":{"7443":null}}"#.to_owned(),
            https(&[]),
            https(&[
                web("new-mac", OURS),
                web("other-mac", r#""/":{"Proxy":"http://127.0.0.1:9000"}"#),
            ]),
        ] {
            let error = evaluate(&config).unwrap_err();
            assert_eq!(
                error.message, "Tailscale port 7443 already serves a different application.",
                "{config}"
            );
            assert!(!error.is_transient && !error.preserves_remote_origin);
        }
    }

    #[test]
    fn public_funnels_are_refused() {
        let own = https(&[web("old-mac", OURS)]);
        for config in [
            r#"{"AllowFunnel":{"new-mac.tail12345.ts.net:7443":true}}"#.to_owned(),
            r#"{"AllowFunnel":{"old-mac.tail12345.ts.net:7443":true}}"#.to_owned(),
            own.replacen(
                '{',
                r#"{"AllowFunnel":{"old-mac.tail12345.ts.net:7443":true},"#,
                1,
            ),
        ] {
            let error = evaluate(&config).unwrap_err();
            assert_eq!(
                error.message,
                "Tailscale port 7443 is public. Remota requires a private Serve route."
            );
        }
        let elsewhere = r#"{"AllowFunnel":{"new-mac.tail12345.ts.net:443":true,"x:7443":false}}"#;
        assert_eq!(evaluate(elsewhere), Ok(ServeRoute::NeedsConfigure));
    }

    fn access(online: bool) -> TailAccess {
        let url = "https://mac.tail12345.ts.net:7443".to_owned();
        TailAccess {
            url,
            addresses: vec!["100.64.0.1".into()],
            peers: vec![],
            online,
        }
    }

    /// Runs `connect_with_grace` over scripted results; returns the result, attempts and sleeps.
    fn graceful(
        was_connected: bool,
        results: Vec<AccessResult<TailAccess>>,
    ) -> (AccessResult<Option<TailAccess>>, usize, Vec<Duration>) {
        let mut remaining = results.into_iter();
        let (mut attempts, mut sleeps) = (0, vec![]);
        let grace = Duration::from_millis(5);
        let connect = || {
            attempts += 1;
            remaining.next().expect("too many attempts")
        };
        let sleep = |duration| {
            sleeps.push(duration);
            true
        };
        let result = connect_with_grace(was_connected, grace, connect, sleep);
        (result, attempts, sleeps)
    }

    #[test]
    fn one_transient_failure_while_connected_is_silent() {
        let (result, attempts, sleeps) = graceful(
            true,
            vec![Err(AccessError::reconnecting()), Ok(access(true))],
        );
        assert_eq!(result, Ok(Some(access(true))));
        assert_eq!((attempts, sleeps), (2, vec![Duration::from_millis(5)]));
    }

    #[test]
    fn two_transient_failures_surface() {
        let failures = vec![
            Err(AccessError::reconnecting()),
            Err(AccessError::reconnecting()),
        ];
        let (result, attempts, sleeps) = graceful(true, failures);
        assert_eq!(result, Err(AccessError::reconnecting()));
        assert_eq!((attempts, sleeps.len()), (2, 1));
    }

    #[test]
    fn no_retry_when_disconnected_or_permanent() {
        for (was_connected, error) in [
            (false, AccessError::reconnecting()),
            (true, AccessError::new("Connect to Tailscale.")),
            (true, AccessError::tun_required()),
        ] {
            let (result, attempts, sleeps) = graceful(was_connected, vec![Err(error.clone())]);
            assert_eq!((result, attempts, sleeps.len()), (Err(error), 1, 0));
        }
    }

    #[test]
    fn offline_access_is_retried_once_only_when_previously_connected() {
        let (result, attempts, sleeps) = graceful(true, vec![Ok(access(false)), Ok(access(true))]);
        assert_eq!(
            (result, attempts, sleeps.len()),
            (Ok(Some(access(true))), 2, 1)
        );
        let (result, attempts, sleeps) = graceful(true, vec![Ok(access(false)), Ok(access(false))]);
        assert_eq!(
            (result, attempts, sleeps.len()),
            (Ok(Some(access(false))), 2, 1)
        );
        let (result, attempts, sleeps) = graceful(
            true,
            vec![Ok(access(false)), Err(AccessError::reconnecting())],
        );
        assert_eq!(
            (result, attempts, sleeps.len()),
            (Err(AccessError::reconnecting()), 2, 1)
        );
        let (result, attempts, sleeps) = graceful(false, vec![Ok(access(false))]);
        assert_eq!(
            (result, attempts, sleeps.len()),
            (Ok(Some(access(false))), 1, 0)
        );
    }

    #[test]
    fn a_lost_route_stays_lost_through_the_retry() {
        for (first, retry) in [
            (
                AccessError::reconnecting_unconfigured(),
                AccessError::reconnecting(),
            ),
            (
                AccessError::transient("serve configure failed", false),
                AccessError::transient("daemon unavailable", true),
            ),
        ] {
            let (result, attempts, sleeps) = graceful(true, vec![Err(first), Err(retry.clone())]);
            let expected = AccessError {
                preserves_remote_origin: false,
                ..retry
            };
            assert_eq!((result, attempts, sleeps.len()), (Err(expected), 2, 1));
        }
    }

    #[test]
    fn a_cancelled_wait_ends_the_attempt() {
        let result = connect_with_grace(
            true,
            Duration::ZERO,
            || Err(AccessError::reconnecting()),
            |_| false,
        );
        assert_eq!(result, Ok(None));
    }

    fn peer(id: &str, ip: &str) -> TailNode {
        TailNode {
            id: id.into(),
            tailscale_ips: Some(vec![ip.into()]),
            ..Default::default()
        }
    }

    #[test]
    fn cached_links_identify_the_viewer_and_refuse_this_device() {
        let access = TailAccess {
            addresses: vec!["fd7a::1".into(), "100.64.0.1".into()],
            peers: vec![peer("a", "100.64.0.2"), peer("b", "100.64.0.3")],
            ..access(true)
        };
        let link = cached_link(&access, Some("100.64.0.3")).unwrap().unwrap();
        assert_eq!(link.host_ips, ["100.64.0.1", "fd7a::1"]);
        assert_eq!(link.viewer.unwrap().id, "b");
        assert_eq!(cached_link(&access, Some("100.64.0.9")), Ok(None));
        for own in [Some("100.64.0.1"), None] {
            let error = cached_link(&access, own).unwrap_err();
            assert_eq!(error.status, 409);
            assert_eq!(
                error.message,
                "This is your own Mac. Choose another desktop from the Remota menu."
            );
        }
        let empty = TailAccess {
            addresses: vec![],
            ..access
        };
        assert_eq!(cached_link(&empty, None), Ok(None));
    }

    #[test]
    fn fresh_links_report_why_they_fail() {
        let status = |own: Option<TailNode>| TailscaleStatus {
            own,
            peers: vec![peer("a", "100.64.0.2")],
            ..Default::default()
        };
        let own = status(Some(peer("self", "100.64.0.1")));
        assert_eq!(
            link(&own, Some("100.64.0.2")).unwrap().viewer.unwrap().id,
            "a"
        );
        assert_eq!(link(&own, Some("100.64.0.1")).unwrap_err().status, 409);
        assert_eq!(link(&own, None).unwrap_err().status, 409);
        let unknown = link(&own, Some("100.64.0.9")).unwrap_err();
        assert_eq!(
            unknown.message,
            "Could not identify the viewing device on Tailscale."
        );
        let missing = link(&status(None), Some("100.64.0.2")).unwrap_err();
        assert_eq!(
            (missing.message.as_str(), missing.status),
            ("Tailscale address unavailable.", 500)
        );
    }
}
