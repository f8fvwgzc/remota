use remota_core::peers::TailNode;

use super::*;

const MAC: &str = "AA:BB:CC:DD:EE:01";
const BAD_MAC: &str = "Invalid MAC address. Expected XX:XX:XX:XX:XX:XX.";

fn relay(body: Value) -> HostRequest {
    tailnet_from("100.64.0.2", "POST", "/api/wake", body)
}

#[test]
fn a_mac_address_is_woken_for_any_tailnet_peer() {
    let b = Bench::new();
    let sent = json!({ "ok": true, "mac": MAC, "via": "Test Mac", "relayed": false });
    assert_eq!(b.ok(relay(json!({ "mac": MAC.to_lowercase() }))), sent);
    assert_eq!(
        b.ok(local(
            "POST",
            "/api/wake",
            json!({ "mac": MAC, "broadcast": "192.168.1.255" })
        )),
        sent
    );
    assert_eq!(
        b.script.take(),
        [
            format!("wake_mac {MAC} None"),
            format!("wake_mac {MAC} Some(\"192.168.1.255\")")
        ]
    );
}

#[test]
fn bad_wake_requests_are_refused() {
    let b = Bench::new();
    let direct = lan_from("192.168.1.50", "POST", "/api/wake", json!({ "mac": MAC }));
    b.refused(direct, 403, "Tailnet access required.");
    b.refused(relay(json!("x")), 400, "Invalid JSON object.");
    for body in [
        json!({}),
        json!({ "mac": "AA-BB-CC-DD-EE-01" }),
        json!({ "mac": 1, "broadcast": 1 }),
    ] {
        b.refused(relay(body), 400, BAD_MAC);
    }
    b.refused(
        relay(json!({ "mac": MAC, "broadcast": 1 })),
        400,
        "Invalid broadcast.",
    );
    assert_eq!(b.script.take(), Vec::<String>::new());

    let foreign = "Broadcast address must match a local LAN broadcast address or 255.255.255.255.";
    b.script.fail("wake_mac", PlatformError::new(foreign, 400));
    b.refused(
        relay(json!({ "mac": MAC, "broadcast": "8.8.8.8" })),
        400,
        foreign,
    );
}

#[test]
fn only_this_user_may_wake_a_peer_by_name() {
    let b = Bench::new();
    let body = json!({ "peer": "Studio" });
    assert_eq!(
        b.ok(local("POST", "/api/wake", body.clone())),
        json!({ "ok": true, "mac": "11:22:33:44:55:01", "via": "Relay Mac", "relayed": true })
    );
    assert_eq!(b.script.take(), ["wake_peer Studio from Test Mac"]);
    b.refused(relay(body.clone()), 400, BAD_MAC);
    b.refused(
        local("POST", "/api/wake", json!({ "peer": "" })),
        400,
        BAD_MAC,
    );
    b.refused(
        local("POST", "/api/wake", json!({ "peer": 1, "mac": MAC })),
        400,
        "Invalid peer.",
    );
    let unknown = "No cached MAC address found for 'Studio'.";
    b.script.fail("wake_peer", PlatformError::new(unknown, 404));
    b.refused(local("POST", "/api/wake", body), 404, unknown);
}

#[test]
fn status_lists_sleeping_peers_on_our_network() {
    let b = Bench::new();
    let (near, far) = (
        lan("11:22:33:44:55:01", "192.168.1"),
        lan("11:22:33:44:55:02", "10.9.9"),
    );
    let peers = [
        cached_peer("awake", "Awake", std::slice::from_ref(&near)),
        cached_peer("far", "Far", std::slice::from_ref(&far)),
        cached_peer("never", "mac10", std::slice::from_ref(&near)),
        cached_peer("asleep", "Mac2", &[far, near.clone()]),
        cached_peer("forgotten", "Mac1", std::slice::from_ref(&near)),
    ];
    *b.tailnet.cached.lock() = peers.into();
    b.tailnet.cached.lock()[3].device_type = Some("desktop".into());
    b.tailnet.cached.lock()[4].device_type = Some(String::new());
    let node = |id: &str, online, seen: &str| TailNode {
        id: id.into(),
        online,
        last_seen: Some(seen.into()),
        ..Default::default()
    };
    let seen = "2026-07-20T10:15:30Z";
    b.tailnet.access.lock().as_mut().unwrap().peers = vec![
        node("awake", true, seen),
        node("asleep", false, seen),
        node("never", false, "0001-01-01T00:00:00Z"),
    ];
    let status = |request| b.ok(request).get("wakeablePeers").cloned();
    assert_eq!(
        status(local("GET", "/api/status", Value::Null)),
        None,
        "this computer is on no network"
    );

    *b.tailnet.lans.lock() = vec![lan("AA:BB:CC:DD:EE:01", "192.168.1")];
    let row = |id: &str, name: &str| {
        json!({
            "id": id, "name": name, "mac": near.mac, "broadcast": "192.168.1.255", "subnet": "192.168.1.0/24",
        })
    };
    let asleep = with(
        with(row("asleep", "Mac2"), "deviceType", "desktop"),
        "lastSeen",
        seen,
    );
    let expected = json!([row("forgotten", "Mac1"), asleep, row("never", "mac10")]);
    assert_eq!(
        status(local("GET", "/api/status", Value::Null)),
        Some(expected.clone())
    );
    assert_eq!(
        status(tailnet_from(
            "100.64.0.99",
            "GET",
            "/api/status",
            Value::Null
        )),
        Some(expected)
    );
    assert_eq!(
        status(lan_from(PEER_A, "GET", "/api/status", Value::Null)),
        None
    );
}
