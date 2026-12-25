use remota_core::peers::TailNode;

use super::*;

#[test]
fn status_has_everything_the_viewer_reads() {
    let b = Bench::new();
    *b.tailnet.lans.lock() = vec![lan("AA:BB:CC:DD:EE:01", "192.168.1")];
    let status = b.ok(tailnet_from(PEER_A, "GET", "/api/status", Value::Null));
    assert_eq!(
        status,
        json!({
            "name": "Test Mac",
            "platform": std::env::consts::OS,
            "url": "https://mac.ts.net:7443",
            "sameDevice": false,
            "networkError": null,
            "displayError": null,
            "screenRecording": true,
            "accessibility": false,
            "launchAtLogin": true,
            "connections": 0,
            "sessions": [],
            "displays": [{ "id": "main-uuid", "name": "Built-in", "isVirtual": false }],
            "codecs": ["h264", "hevc"],
            "localSettings": false,
            "update": { "current": "1.0.0", "state": "idle" },
            "direct": {
                "enabled": true,
                "listening": false,
                "port": 7444,
                "addresses": [
                    { "interface": "en0", "address": "192.168.1.10", "label": "LAN · 192.168.1.10", "url": "http://192.168.1.10:7444" },
                    { "interface": "en1", "address": "10.0.0.5", "label": "LAN · 10.0.0.5", "url": "http://10.0.0.5:7444" },
                ],
            },
            "lan": [{ "mac": "AA:BB:CC:DD:EE:01", "ip": "192.168.1.20", "broadcast": "192.168.1.255", "subnet": "192.168.1.0/24" }],
        })
    );
}

#[test]
fn status_reports_problems_and_sessions() {
    let b = Bench::new();
    *b.tailnet.access.lock() = None;
    b.media
        .set_last_session_error(Some("Capture failed.".into()));
    b.script.fail(
        "restore_virtual",
        PlatformError::internal("No virtual display."),
    );
    assert!(b.host.restore_virtual_display().is_err());
    b.open_session(PEER_A);
    let status = b.ok(local("GET", "/api/status", Value::Null));
    assert_eq!(status["url"], Value::Null);
    assert_eq!(status["networkError"], "Connect Tailscale to continue.");
    assert_eq!(status["displayError"], "No virtual display.");
    assert_eq!(status["lastSessionError"], "Capture failed.");
    assert_eq!(
        (&status["connections"], &status["sessions"]),
        (&json!(1), &json!([{ "id": "session-1" }]))
    );
}

#[test]
fn only_local_requests_and_our_own_tailnet_address_are_the_same_device() {
    let b = Bench::new();
    // LAN requests never count, not even from a loopback address a port forwarder uses.
    for ip in [
        "127.0.0.1",
        "127.0.0.2",
        "::1",
        "::ffff:127.0.0.1",
        PEER_A,
        "192.168.1.10",
        SELF_IP,
    ] {
        let status = b.ok(lan_from(ip, "GET", "/api/status", Value::Null));
        assert_eq!(
            (&status["sameDevice"], &status["localSettings"]),
            (&json!(false), &json!(false)),
            "{ip}"
        );
        for secret in ["token", "urls"] {
            assert!(status["direct"].get(secret).is_none());
        }
        for address in status["direct"]["addresses"].as_array().unwrap() {
            assert!(address.get("shareUrl").is_none() && address.get("qrUrl").is_none());
        }
        // Passes the same-device check and fails on the empty body instead.
        b.refused(
            lan_from(ip, "POST", "/api/offer", json!({})),
            400,
            "Invalid offer payload.",
        );
    }

    let own_mac = "This is your own Mac. Choose another desktop from the Remota menu.";
    for own in [
        local("GET", "/api/status", Value::Null),
        tailnet_from(SELF_IP, "GET", "/api/status", Value::Null),
    ] {
        let is_local = own.local;
        let status = b.ok(own.clone());
        assert_eq!(
            (&status["sameDevice"], &status["localSettings"]),
            (&json!(true), &json!(is_local))
        );
        let offer = HostRequest {
            method: "POST".into(),
            path: "/api/offer".into(),
            body: b"{}".into(),
            ..own
        };
        b.refused(offer, 409, own_mac);
    }

    assert_eq!(
        b.ok(tailnet_from(
            "100.64.0.99",
            "GET",
            "/api/status",
            Value::Null
        ))["sameDevice"],
        false
    );
    b.refused(
        tailnet_from("100.64.0.99", "POST", "/api/offer", json!({})),
        400,
        "Invalid offer payload.",
    );
    let unknown = HostRequest {
        client_ip: None,
        ..tailnet_from("", "GET", "/api/status", Value::Null)
    };
    assert_eq!(b.ok(unknown)["sameDevice"], false);
    *b.tailnet.access.lock() = None;
    assert_eq!(
        b.ok(tailnet_from(SELF_IP, "GET", "/api/status", Value::Null))["sameDevice"],
        false
    );
    assert_eq!(b.media.session_count(), 0);
}

#[test]
fn device_describes_this_host_to_peers() {
    let b = Bench::new();
    *b.tailnet.lans.lock() = vec![lan("AA:BB:CC:DD:EE:01", "192.168.1")];
    b.open_session(PEER_A);
    let device = b.ok(tailnet_from(PEER_A, "GET", "/api/device", Value::Null));
    assert_eq!(
        device,
        json!({
            "service": "remota",
            "name": "Test Mac",
            "deviceType": "laptop",
            "viewing": true,
            "lan": [{ "mac": "AA:BB:CC:DD:EE:01", "ip": "192.168.1.20", "broadcast": "192.168.1.255", "subnet": "192.168.1.0/24" }],
        })
    );
    let device = b.ok(lan_from(PEER_B, "GET", "/api/device", Value::Null));
    assert_eq!(device["viewing"], false);
    assert!(
        device.get("lan").is_none(),
        "MAC addresses stay on the tailnet"
    );
}

#[test]
fn control_state_reports_and_ends_the_callers_viewing() {
    let b = Bench::new();
    b.open_session(PEER_A);
    let state = |ip, method| b.ok(tailnet_from(ip, method, "/api/control-state", Value::Null));
    assert_eq!(state(PEER_A, "GET"), json!({ "viewing": true }));
    assert_eq!(state(PEER_B, "GET"), json!({ "viewing": false }));
    assert_eq!(state(PEER_A, "POST"), json!({ "viewing": false }));
    assert_eq!(b.script.take(), [format!("end_viewers Some(\"{PEER_A}\")")]);
}

#[test]
fn peers_need_the_tailnet() {
    let b = Bench::new();
    let peers = || tailnet_from("100.64.0.99", "GET", "/api/peers", Value::Null);
    b.refused(
        lan_from(PEER_A, "GET", "/api/peers", Value::Null),
        403,
        "Tailnet access required.",
    );
    let set_access =
        |change: fn(&mut TailAccess)| change(b.tailnet.access.lock().as_mut().unwrap());
    set_access(|access| {
        access.peers = vec![TailNode {
            id: "peer-1".into(),
            ..Default::default()
        }]
    });
    assert_eq!(b.ok(peers()), json!([{ "id": "peer-1" }]));
    assert_eq!(
        b.ok(local("GET", "/api/peers", Value::Null)),
        json!([{ "id": "peer-1" }])
    );

    b.script.fail(
        "discover_peers",
        PlatformError::internal("tailscale failed"),
    );
    b.refused(peers(), 500, "tailscale failed");
    set_access(|access| access.online = false);
    assert_eq!(b.ok(peers()), json!([]));
    *b.tailnet.access.lock() = None;
    assert_eq!(b.ok(peers()), json!([]));
}

#[test]
fn updates_are_checked_locally_and_installed_when_available() {
    let b = Bench::new();
    let check = || local("POST", "/api/update/check", Value::Null);
    let remote = tailnet_from("100.64.0.99", "POST", "/api/update/check", Value::Null);
    b.refused(remote, 403, "Local access required.");
    let idle = json!({ "current": "1.0.0", "state": "idle" });
    assert_eq!(b.ok(check()), json!({ "ok": true, "update": idle }));
    *b.updates.check_error.lock() = Some("offline".into());
    assert_eq!(
        b.ok(check()),
        json!({ "ok": false, "update": idle, "error": "offline" })
    );

    let install = || tailnet_from("100.64.0.99", "POST", "/api/update/install", Value::Null);
    b.refused(install(), 409, "No update available.");
    b.updates.available.store(true, SeqCst);
    assert_eq!(
        b.ok(install()),
        json!({ "update": { "current": "1.0.0", "state": "available" } })
    );
}

#[test]
fn permissions_are_cached_until_they_may_have_changed() {
    let b = Bench::new();
    assert!(b.host.system_status().screen_recording);
    b.system.screen_recording.store(false, SeqCst);
    assert_eq!(
        b.ok(local("GET", "/api/status", Value::Null))["screenRecording"],
        true
    );
    b.host.invalidate_system_status();
    assert_eq!(
        b.host.system_status(),
        SystemStatus {
            screen_recording: false,
            launch_at_login: true
        }
    );
}
