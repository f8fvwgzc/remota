use remota_core::traits::StreamUpdate;

use super::*;

#[test]
fn a_peer_cannot_reach_the_session_of_another_peer() {
    let b = Bench::new();
    let id = b.open_session(PEER_A);
    let actions = [
        ("GET", "stats", Value::Null),
        (
            "POST",
            "stream",
            json!({ "maxBitrateMbps": 8, "updateBitrate": true }),
        ),
        ("POST", "display", json!({ "displayId": "main-uuid" })),
        ("POST", "audio", json!({ "sdp": "v=0" })),
        ("DELETE", "", Value::Null),
    ];
    let path = |action: &str| {
        format!("/api/sessions/{id}/{action}")
            .trim_end_matches('/')
            .to_owned()
    };
    for (method, action, body) in &actions {
        let denied = [
            lan_from(PEER_B, method, &path(action), body.clone()),
            HostRequest {
                client_ip: None,
                ..lan_from("", method, &path(action), body.clone())
            },
            // The owner's address, but over the other transport.
            tailnet_from(PEER_A, method, &path(action), body.clone()),
        ];
        for request in denied {
            b.refused(request, 403, "Session access denied.");
        }
    }
    assert_eq!((b.script.take(), b.media.session_count()), (vec![], 1));

    for (method, action, body) in actions {
        let mapped = format!("::ffff:{PEER_A}");
        b.ok(lan_from(&mapped, method, &path(action), body));
    }
    assert_eq!(b.media.session_count(), 0);
    let stats = format!("/api/sessions/{id}/stats");
    b.refused(
        lan_from(PEER_B, "GET", &stats, Value::Null),
        404,
        "Session closed.",
    );
}

#[test]
fn one_device_may_have_several_windows_and_local_management_always_works() {
    let b = Bench::new();
    let first = b.open_session(PEER_A);
    let second = b.open_session(&format!("::ffff:{PEER_A}"));
    assert_eq!(b.media.session_count(), 2);
    b.ok(lan_from(
        PEER_A,
        "GET",
        &format!("/api/sessions/{second}/stats"),
        Value::Null,
    ));

    b.ok(local(
        "GET",
        &format!("/api/sessions/{first}/stats"),
        Value::Null,
    ));
    b.ok(local(
        "POST",
        &format!("/api/sessions/{first}/stream"),
        json!({ "maxBitrateMbps": 8 }),
    ));
    assert_eq!(
        b.ok(local(
            "DELETE",
            &format!("/api/sessions/{first}"),
            Value::Null
        )),
        json!({})
    );
    let no_ip = HostRequest {
        client_ip: None,
        ..local("DELETE", &format!("/api/sessions/{second}"), Value::Null)
    };
    b.ok(no_ip);
    assert_eq!(b.media.session_count(), 0);
}

#[test]
fn an_offer_reaches_the_media_engine_complete() {
    let b = Bench::new();
    let body = json!({
        "sdp": "offer", "displayID": "main-uuid", "fps": 120.0, "audio": true, "showCursor": true,
        "maxBitrateMbps": 25, "codec": "hevc", "preferredCodec": "h264", "hevcLevel": 153,
        "maxWidth": 2560, "maxHeight": 200, "trace": true, "switchDirection": true,
        "clientId": format!("  {}  ", "x".repeat(70)),
    });
    let answer = b.ok(tailnet_from(
        "100.64.0.99",
        "POST",
        "/api/offer",
        body.clone(),
    ));
    assert_eq!(answer, json!({ "sessionID": "session-1", "sdp": "answer" }));
    assert_eq!(
        b.script.take()[..3],
        ["wake_display", "link_from 100.64.0.99", "answer"]
    );
    let offer = b.media.offers.lock().pop().unwrap();
    assert_eq!(
        (offer.sdp.as_str(), offer.display, offer.fps, offer.audio),
        ("offer", MAIN, 120, true)
    );
    assert_eq!(
        (offer.max_bitrate_mbps, offer.show_cursor),
        (Some(25), true)
    );
    assert_eq!(
        (offer.codec.as_deref(), offer.preferred_codec.as_deref()),
        (Some("hevc"), Some("h264"))
    );
    assert_eq!(
        (offer.hevc_level, offer.max_capture_size),
        (Some(153), Some((2560, 320)))
    );
    assert_eq!(offer.host_ips, ["100.64.0.10"]);
    assert_eq!(offer.viewer.unwrap().id, "viewer");
    assert_eq!((offer.direct, offer.switch_direction), (false, true));
    assert_eq!(offer.owner_client_ip.as_deref(), Some("100.64.0.99"));
    assert_eq!(offer.client_id, Some("x".repeat(64)));

    b.ok(lan_from("::ffff:203.0.113.5", "POST", "/api/offer", body));
    let offer = b.media.offers.lock().pop().unwrap();
    assert_eq!(
        (offer.host_ips, offer.viewer),
        (vec!["192.168.1.10".to_owned()], None)
    );
    assert_eq!(
        (offer.direct, offer.switch_direction),
        (true, false),
        "a LAN viewer cannot switch"
    );
    assert_eq!(offer.owner_client_ip.as_deref(), Some(PEER_A));
}

#[test]
fn optional_offer_fields_have_defaults() {
    let b = Bench::new();
    let bodies = [
        offer(),
        json!({
            "sdp": "offer", "displayID": "main-uuid", "fps": 60, "audio": false, "maxBitrateMbps": null,
            "hevcLevel": 60, "maxWidth": 0, "maxHeight": 900, "clientId": "   ", "codec": null,
        }),
        with(offer(), "maxWidth", 900),
    ];
    for body in bodies {
        b.ok(lan_from(PEER_A, "POST", "/api/offer", body));
        let offer = b.media.offers.lock().pop().unwrap();
        assert_eq!(
            (
                offer.max_bitrate_mbps,
                offer.hevc_level,
                offer.max_capture_size
            ),
            (None, None, None)
        );
        assert_eq!(
            (offer.codec, offer.preferred_codec, offer.client_id),
            (None, None, None)
        );
        assert!(!offer.show_cursor && !offer.switch_direction);
    }
}

#[test]
fn bad_offers_are_refused_and_remembered() {
    let b = Bench::new();
    let without = |key: &str| {
        let mut body = offer();
        body.as_object_mut().unwrap().remove(key);
        body
    };
    let cases = [
        (json!("nope"), 400, "Invalid JSON object."),
        (json!([]), 400, "Invalid JSON object."),
        (without("sdp"), 400, "Invalid offer payload."),
        (without("displayID"), 400, "Invalid offer payload."),
        (without("fps"), 400, "Invalid offer payload."),
        (without("audio"), 400, "Invalid offer payload."),
        (with(offer(), "audio", 1), 400, "Invalid offer payload."),
        (with(offer(), "fps", 59.94), 400, "Invalid offer payload."),
        (
            with(offer(), "displayID", "gone"),
            404,
            "This display is unavailable.",
        ),
        (with(offer(), "fps", 24), 400, "Unsupported frame rate."),
        (with(offer(), "fps", -60), 400, "Unsupported frame rate."),
        (
            with(offer(), "maxBitrateMbps", "8"),
            400,
            "Invalid maxBitrateMbps.",
        ),
        (with(offer(), "showCursor", 1), 400, "Invalid showCursor."),
        (with(offer(), "codec", 1), 400, "Invalid codec."),
        (
            with(offer(), "preferredCodec", 1),
            400,
            "Invalid preferredCodec.",
        ),
        (with(offer(), "hevcLevel", 1.5), 400, "Invalid hevcLevel."),
        (with(offer(), "maxWidth", true), 400, "Invalid maxWidth."),
        (with(offer(), "maxHeight", "x"), 400, "Invalid maxHeight."),
        (with(offer(), "trace", "x"), 400, "Invalid trace."),
        (
            with(offer(), "switchDirection", "x"),
            400,
            "Invalid switchDirection.",
        ),
        (with(offer(), "clientId", 7), 400, "Invalid clientId."),
    ];
    for (body, status, error) in cases {
        b.media.set_last_session_error(None);
        b.refused(lan_from(PEER_A, "POST", "/api/offer", body), status, error);
        assert_eq!(b.media.last_session_error().as_deref(), Some(error));
    }
    assert_eq!(b.media.session_count(), 0);
}

#[test]
fn an_offer_needs_the_current_access_code() {
    let b = Bench::new();
    let expired = "Direct access has expired.";
    for token in [Some("WRONG1"), Some(""), Some("a3k9m7"), None] {
        let request = lan_from("127.0.0.2", "POST", "/api/offer", offer());
        b.refused(
            HostRequest {
                direct_token: token.map(str::to_owned),
                ..request
            },
            401,
            expired,
        );
    }
    b.ok(local("POST", "/api/direct", json!({ "enabled": false })));
    b.refused(
        lan_from(PEER_A, "POST", "/api/offer", offer()),
        401,
        expired,
    );
    assert_eq!(
        b.media.last_session_error(),
        None,
        "only offers that got this far are remembered"
    );
}

#[test]
fn offers_fail_when_the_route_or_the_engine_does() {
    let b = Bench::new();
    let tailnet = || tailnet_from("100.64.0.99", "POST", "/api/offer", offer());
    let unknown = "Could not identify the viewing device on Tailscale.";
    b.script.fail("link_from", PlatformError::internal(unknown));
    b.refused(tailnet(), 500, unknown);

    b.script.recover();
    b.script
        .fail("answer", PlatformError::reverse_control_active());
    let error = "Another device is already controlling this host.";
    assert_eq!(
        b.send(tailnet()),
        (409, json!({ "error": error, "code": "reverse-control" }))
    );
    assert_eq!(b.media.last_session_error().as_deref(), Some(error));

    b.addresses.interfaces.lock().clear();
    let no_address = "No active IPv4 interface available for Direct Network.";
    b.refused(
        lan_from(PEER_A, "POST", "/api/offer", offer()),
        500,
        no_address,
    );
}

#[test]
fn stats_need_an_exact_path_and_an_open_session() {
    let b = Bench::new();
    let id = b.open_session(PEER_A);
    let stats = |path: &str| lan_from(PEER_A, "GET", path, Value::Null);
    assert_eq!(
        b.ok(stats(&format!("/api/sessions/{id}/stats"))),
        json!({ "fps": 60 })
    );
    for path in [
        "/api/sessions/gone/stats",
        "/api/sessions/stats",
        "/api/sessions/a/b/stats",
    ] {
        b.refused(stats(path), 404, "Session closed.");
    }
}

#[test]
fn a_stream_is_changed_only_where_asked() {
    let b = Bench::new();
    let id = b.open_session(PEER_A);
    let stream = |body| lan_from(PEER_A, "POST", &format!("/api/sessions/{id}/stream"), body);
    let body =
        json!({ "maxBitrateMbps": null, "updateBitrate": true, "fps": 30, "showCursor": false });
    assert_eq!(b.ok(stream(body)), json!({}));
    b.ok(stream(json!({})));
    let all = StreamUpdate {
        max_bitrate_mbps: None,
        update_bitrate: true,
        fps: Some(30),
        show_cursor: Some(false),
    };
    assert_eq!(*b.media.updates.lock(), [all, StreamUpdate::default()]);
}

#[test]
fn a_session_can_move_to_another_display() {
    let b = Bench::new();
    let id = b.open_session(PEER_A);
    b.displays.has_virtual.store(true, SeqCst);
    let display = |body| lan_from(PEER_A, "POST", &format!("/api/sessions/{id}/display"), body);
    assert_eq!(
        b.ok(display(json!({ "displayId": "virtual", "fps": 90 }))),
        json!({})
    );
    assert_eq!(b.script.take(), [format!("switch_display {id} {VIRTUAL}")]);
    assert_eq!(b.media.updates.lock()[0].fps, Some(90));
    for body in [
        json!({}),
        json!({ "displayId": "gone" }),
        json!({ "displayId": null }),
    ] {
        b.refused(display(body), 404, "Display not found.");
    }
    b.refused(
        display(json!({ "displayId": 1 })),
        400,
        "Invalid displayId.",
    );
}

#[test]
fn bad_session_changes_are_refused() {
    let b = Bench::new();
    let id = b.open_session(PEER_A);
    let post = |action: &str, body| {
        lan_from(
            PEER_A,
            "POST",
            &format!("/api/sessions/{id}/{action}"),
            body,
        )
    };
    b.refused(post("restart", json!({})), 404, "Unknown endpoint.");
    b.refused(post("audio/more", json!({})), 404, "Unknown endpoint.");
    b.refused(post("", json!({})), 404, "Unknown endpoint.");
    b.refused(post("audio", json!({})), 400, "Invalid audio offer.");
    b.refused(post("audio", json!("{")), 400, "Invalid JSON object.");
    for (body, error) in [
        (json!({ "maxBitrateMbps": "8" }), "Invalid maxBitrateMbps."),
        (json!({ "updateBitrate": 1 }), "Invalid updateBitrate."),
        (json!({ "fps": "60" }), "Invalid fps."),
        (json!({ "fps": 61, "showCursor": 1 }), "Invalid showCursor."),
        (json!({ "fps": 61 }), "Unsupported frame rate."),
    ] {
        b.refused(post("stream", body), 400, error);
    }
    assert_eq!(b.script.take(), Vec::<String>::new());

    let gone = |action: &str, body| local("POST", &format!("/api/sessions/gone/{action}"), body);
    b.refused(
        gone("audio", json!({ "sdp": "v=0" })),
        404,
        "Session closed.",
    );
    b.refused(gone("stream", json!({})), 404, "Session closed.");
    b.refused(
        gone("display", json!({ "displayId": "main-uuid" })),
        404,
        "Session closed.",
    );
    assert_eq!(
        b.ok(local("DELETE", "/api/sessions/gone", Value::Null)),
        json!({}),
        "closing twice is fine"
    );

    b.script
        .fail("update_stream", PlatformError::internal("Encoder failed."));
    b.refused(post("stream", json!({})), 500, "Encoder failed.");
    b.script
        .fail("enable_audio", PlatformError::internal("No audio."));
    b.refused(post("audio", json!({ "sdp": "v=0" })), 500, "No audio.");
}
