use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;

use super::*;

fn post(body: Value) -> HostRequest {
    local("POST", "/api/direct", body)
}

impl Bench {
    fn saved(&self) -> Option<DirectNetworkConfig> {
        let path = self.host.services.settings.path();
        path.exists()
            .then(|| self.host.services.settings.load_direct(|| true))
    }

    fn change(&self, change: DirectChange) -> Result<DirectNetworkConfig> {
        self.host.update_direct(change)
    }
}

#[test]
fn settings_are_applied_saved_and_reported() {
    let b = Bench::new();
    let payload = b.ok(post(json!({ "enabled": true, "port": 8123 })));
    assert_eq!(
        payload,
        json!({
            "enabled": true,
            "listening": true,
            "port": 8123,
            "token": TOKEN,
            "urls": ["http://192.168.1.10:8123/t/A3K9M7", "http://10.0.0.5:8123/t/A3K9M7"],
            "addresses": [
                {
                    "interface": "en0", "address": "192.168.1.10", "label": "LAN · 192.168.1.10",
                    "url": "http://192.168.1.10:8123",
                    "shareUrl": "http://192.168.1.10:8123/t/A3K9M7",
                    "qrUrl": "HTTP://192.168.1.10:8123/T/A3K9M7",
                },
                {
                    "interface": "en1", "address": "10.0.0.5", "label": "LAN · 10.0.0.5",
                    "url": "http://10.0.0.5:8123",
                    "shareUrl": "http://10.0.0.5:8123/t/A3K9M7",
                    "qrUrl": "HTTP://10.0.0.5:8123/T/A3K9M7",
                },
            ],
        })
    );
    assert_eq!(
        b.script.take(),
        ["apply_direct true 8123 A3K9M7"],
        "the viewers stay connected"
    );
    assert_eq!(b.saved(), Some(b.host.direct_config()));

    let off = b.ok(post(json!({ "enabled": false })));
    assert_eq!(
        (&off["enabled"], &off["listening"], &off["token"]),
        (&json!(false), &json!(false), &json!(TOKEN))
    );
    assert_eq!(
        b.script.take()[..2],
        ["apply_direct false 8123 A3K9M7", "end_direct_viewers"]
    );
}

#[test]
fn a_new_code_ends_the_sessions_opened_with_the_old_one() {
    let b = Bench::new();
    b.open_session(PEER_A);
    b.ok(post(json!({ "rotateToken": true })));
    let token = b.host.direct_config().token;
    assert!(DirectNetworkConfig::is_short_token(&token) && token != TOKEN);
    assert_eq!(b.media.session_count(), 0);
    let expired = "Direct access has expired.";
    b.refused(
        lan_from(PEER_A, "POST", "/api/offer", offer()),
        401,
        expired,
    );
}

#[test]
fn an_offer_that_is_being_answered_cannot_outlive_its_code() {
    for change in [json!({ "rotateToken": true }), json!({ "enabled": false })] {
        let b = Bench::new();
        let (reached, is_reached) = mpsc::channel();
        let (go_on, may_go_on) = mpsc::channel::<()>();
        *b.media.before_open.lock() = Some(Box::new(move || {
            reached.send(()).unwrap();
            may_go_on.recv().unwrap();
        }));
        std::thread::scope(|scope| {
            let offer = scope.spawn(|| b.send(lan_from(PEER_A, "POST", "/api/offer", offer())));
            is_reached.recv().unwrap();
            b.ok(post(change.clone()));
            go_on.send(()).unwrap();
            let expired = json!({ "error": "Direct access has expired." });
            assert_eq!(offer.join().unwrap(), (401, expired), "{change}");
        });
        assert_eq!(b.media.session_count(), 0, "{change}");
    }
}

#[test]
fn turning_lan_mode_on_makes_a_code_when_there_is_none() {
    let b = Bench::new();
    *b.host.direct.lock() = DirectState::new(DirectNetworkConfig::default());
    let status = b.ok(local("GET", "/api/status", Value::Null));
    assert!(status["direct"].get("token").is_none() && status["direct"].get("urls").is_none());
    assert_eq!(
        b.change(DirectChange::default()).unwrap().token,
        "",
        "not needed while it is off"
    );
    let on = b
        .change(DirectChange {
            enabled: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(on.enabled && DirectNetworkConfig::is_short_token(&on.token));
}

#[test]
fn only_this_user_may_change_lan_mode() {
    let b = Bench::new();
    let body = json!({ "enabled": false });
    for request in [
        tailnet_from("100.64.0.99", "POST", "/api/direct", body.clone()),
        lan_from(PEER_A, "POST", "/api/direct", body),
    ] {
        b.refused(request, 403, "Local access required.");
    }
    b.refused(post(json!("")), 400, "Invalid JSON object.");
    b.refused(post(json!({ "enabled": 1 })), 400, "Invalid enabled.");
    b.refused(
        post(json!({ "rotateToken": "yes" })),
        400,
        "Invalid rotateToken.",
    );
    b.refused(post(json!({ "port": "7444" })), 400, "Invalid port.");
    for port in [0, 80, 1023, 65536, -7444] {
        b.refused(
            post(json!({ "port": port })),
            400,
            "Direct port must be between 1024 and 65535.",
        );
    }
    assert_eq!((b.host.direct_error(), b.saved()), (None, None));

    let reserved = "Direct port must be between 1024 and 65535 (excluding 7443 and 17581).";
    for port in [7443, 17581] {
        b.refused(post(json!({ "port": port })), 400, reserved);
        assert_eq!(b.host.direct_error().as_deref(), Some(reserved));
    }
    assert_eq!(b.script.take(), Vec::<String>::new());
}

#[test]
fn a_listener_that_cannot_start_changes_nothing() {
    let b = Bench::new();
    let before = b.host.direct_config();
    b.script.fail(
        "apply_direct",
        PlatformError::new("Port 9000 is in use.", 409),
    );
    b.refused(
        post(json!({ "port": 9000, "rotateToken": true })),
        409,
        "Port 9000 is in use.",
    );
    assert_eq!((b.host.direct_config(), b.saved()), (before, None));
    let status = b.ok(local("GET", "/api/status", Value::Null));
    assert_eq!(status["direct"]["error"], "Port 9000 is in use.");
    assert!(!b.script.contains("end_direct_viewers"));

    b.script.recover();
    assert!(b.ok(post(json!({ "port": 9000 }))).get("error").is_none());
}

#[test]
fn settings_that_cannot_be_saved_are_rolled_back() {
    let b = Bench::new();
    // A file where the settings folder should be.
    std::fs::write(b.dir.path().join("settings"), "").unwrap();
    let before = b.host.direct_config();
    b.open_session(PEER_A);
    let (status, body) = b.send(post(json!({ "enabled": false, "rotateToken": true })));
    assert_eq!(status, 500);
    assert_eq!(b.host.direct_error().as_deref(), body["error"].as_str());
    assert_eq!(b.host.direct_config(), before);
    let calls = b.script.take();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].starts_with("apply_direct false 7444 "));
    assert_eq!(calls[1], "apply_direct true 7444 A3K9M7");
    assert_eq!(b.media.session_count(), 1, "the viewer is still connected");
}

#[test]
fn changes_run_one_at_a_time() {
    let mut b = Bench::new();
    let (running, overlapped) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (count, overlap) = (running.clone(), overlapped.clone());
    b.host.services.apply_direct = Arc::new(move |_| {
        overlap.fetch_or(count.fetch_add(1, SeqCst) > 0, SeqCst);
        std::thread::sleep(Duration::from_millis(5));
        count.fetch_sub(1, SeqCst);
        Ok(())
    });
    std::thread::scope(|scope| {
        for port in 9000..9008 {
            let host = &b.host;
            scope.spawn(move || {
                host.update_direct(DirectChange {
                    port: Some(port),
                    ..Default::default()
                })
            });
        }
    });
    assert!(!overlapped.load(SeqCst));
    assert_eq!(b.saved(), Some(b.host.direct_config()));
}
