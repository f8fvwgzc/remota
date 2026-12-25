//! Ports `DirectShortTokenTests`, `DirectSameDeviceTests` and the LAN half of
//! `HostHTTPServerTests`.

use std::fs;
use std::thread;

use remota_core::direct::DirectNetworkConfig;
use serde_json::json;

use super::client::{Call, Client, Reply};
use super::{Fixture, SCRIPTED, Setup, direct_config, payload, reserve_port, unused_port};
use crate::interfaces;

const SECRET: &str = "contract-test-passcode";

fn get(port: u16, path: &str) -> Reply {
    Call::new(port, "GET", path).send()
}

fn with_cookie(port: u16, path: &str, token: &str) -> Reply {
    Call::new(port, "GET", path)
        .header("Cookie", &format!("tr_direct={token}"))
        .send()
}

fn sign_in(port: u16, code: &str) -> Reply {
    Call::new(port, "POST", "/api/auth")
        .header("Origin", &format!("http://127.0.0.1:{port}"))
        .body(json!({ "token": code }).to_string())
        .send()
}

fn retry_after(response: &Reply) -> u64 {
    response.header("retry-after").parse().unwrap()
}

#[test]
fn link_with_a_token_signs_in_and_forwarding_headers_are_ignored() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct(SECRET);
    let page = get(port, &format!("/?token={SECRET}&other=value"));
    assert_eq!(page.status, 200);
    assert_eq!(page.header("referrer-policy"), "no-referrer");
    assert_eq!(page.header("cache-control"), "no-store");
    assert_eq!(
        page.header("set-cookie"),
        format!("tr_direct={SECRET}; HttpOnly; SameSite=Lax; Path=/; Max-Age=31536000")
    );

    let denied = get(port, "/api/state");
    assert_eq!(
        (denied.status, denied.json()["authRequired"].as_bool()),
        (401, Some(true))
    );
    let state = Call::new(port, "GET", "/api/state")
        .header("Cookie", &format!("other=a; tr_direct={SECRET}"))
        .header("X-Forwarded-For", "203.0.113.5")
        .send();
    assert_eq!(state.status, 200);
    let state = state.json();
    assert_eq!(
        (&state["direct"], &state["local"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(
        (&state["clientIP"], &state["token"]),
        (&json!("127.0.0.1"), &json!(SECRET))
    );

    let funnel = Call::new(port, "GET", "/")
        .header("Tailscale-Funnel-Request", "true")
        .send();
    assert_eq!(funnel.status, 403);
    for origin in ["", "http://wrong.test"] {
        let offer = Call::new(port, "POST", "/api/offer")
            .header("Cookie", &format!("tr_direct={SECRET}"))
            .header("Origin", origin);
        assert_eq!(offer.send().status, 403);
    }
    let auth = sign_in(port, SECRET);
    assert_eq!((auth.status, auth.json()), (200, json!({ "ok": true })));
    assert!(auth.header("set-cookie").contains(SECRET));
}

#[test]
fn a_token_on_another_path_redirects_without_it() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct(SECRET);
    for (path, location) in [
        ("/app.js", "/app.js"),
        ("/a%20b", "/a%20b"),
        ("//evil.test/x", "/"),
        ("/%2Fevil.test", "/"),
        ("/%5Cevil.test", "/%5Cevil.test"),
        ("/a%0D%0Ab", "/"),
    ] {
        let response = get(port, &format!("{path}?token={SECRET}"));
        assert_eq!(
            (response.status, response.header("location")),
            (302, location),
            "{path}"
        );
        assert!(response.header("set-cookie").contains(SECRET));
        assert_eq!(response.header("x-frame-options"), "DENY");
    }
    // The token never signs in on an API route.
    assert_eq!(get(port, &format!("/api/state?token={SECRET}")).status, 401);
}

#[test]
fn file_routes_require_the_cookie_and_the_origin() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct(SECRET);
    let origin = format!("http://127.0.0.1:{port}");
    let cookie = format!("tr_direct={SECRET}");
    let body = payload(32 * 1024);
    fixture.offer_download("known", "known.bin", &body);
    for (method, path) in [
        ("POST", "/api/files/upload"),
        ("GET", "/api/files/download?token=known"),
    ] {
        let refused = Call::new(port, method, path)
            .header("Origin", &origin)
            .send();
        assert_eq!(
            (refused.status, refused.json()["authRequired"].as_bool()),
            (401, Some(true))
        );
    }
    let upload = || {
        Call::new(port, "POST", "/api/files/upload")
            .header("Cookie", &cookie)
            .header("X-Filename", "direct.bin")
            .body(body.clone())
    };
    assert_eq!(upload().send().status, 403);
    let uploaded = upload().header("Origin", &origin).send();
    assert_eq!(
        (uploaded.status, uploaded.json()["size"].as_u64()),
        (200, Some(32 * 1024))
    );
    assert_eq!(fs::read(fixture.upload_path("direct.bin")).unwrap(), body);
    let downloaded = with_cookie(port, "/api/files/download?token=known", SECRET);
    assert_eq!((downloaded.status, downloaded.body), (200, body));
    assert_eq!(
        with_cookie(port, "/api/files/download?token=unknown", SECRET).status,
        404
    );
}

#[test]
fn rate_limit_counts_the_peer_and_not_a_forwarded_address() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct(SECRET);
    for attempt in 0..6 {
        let response = Call::new(port, "POST", "/api/auth")
            .header("Origin", &format!("http://127.0.0.1:{port}"))
            .header("X-Forwarded-For", &format!("203.0.113.{attempt}"))
            .body(r#"{"token":"wrong"}"#)
            .send();
        assert_eq!(response.status, if attempt < 5 { 401 } else { 429 });
        assert_eq!(response.json()["authRequired"], true);
    }
}

#[test]
fn parallel_guesses_get_no_extra_attempts() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct("A3K9M7");
    let guesses: Vec<_> = (0..24)
        .map(|_| thread::spawn(move || sign_in(port, "ZZZZZZ").status))
        .collect();
    let statuses: Vec<_> = guesses
        .into_iter()
        .map(|guess| guess.join().unwrap())
        .collect();
    assert_eq!(statuses.iter().filter(|status| **status == 401).count(), 5);
    assert_eq!(statuses.iter().filter(|status| **status == 429).count(), 19);
}

#[test]
fn port_swaps_are_hot_and_a_taken_port_changes_nothing() {
    let fixture = Fixture::new();
    let first = fixture.enable_direct(SECRET);
    assert_eq!(get(first, "/").status, 200);
    let second = fixture.enable_direct(SECRET);
    assert_eq!(
        (get(second, "/").status, fixture.server.direct_port()),
        (200, Some(second))
    );
    assert!(Client::try_connect(first).is_err());

    let (_occupied, taken) = reserve_port();
    assert!(
        fixture
            .server
            .configure_direct(direct_config(taken, "replacement-token"))
            .is_err()
    );
    assert_eq!(with_cookie(second, "/api/state", SECRET).status, 200);
    assert_eq!(
        with_cookie(second, "/api/state", "replacement-token").status,
        401
    );

    fixture
        .server
        .configure_direct(DirectNetworkConfig::default())
        .unwrap();
    assert!(Client::try_connect(second).is_err());
    assert_eq!(
        (fixture.get("/").status, fixture.server.direct_port()),
        (200, None)
    );
}

#[test]
fn a_taken_port_can_be_changed_while_disabled() {
    let fixture = Fixture::new();
    let (_occupied, taken) = reserve_port();
    let token = "K4M9N2";
    assert!(
        fixture
            .server
            .configure_direct(direct_config(taken, token))
            .is_err()
    );
    let port = unused_port();
    let disabled = DirectNetworkConfig {
        enabled: false,
        ..direct_config(port, token)
    };
    fixture.server.configure_direct(disabled).unwrap();
    assert!(Client::try_connect(port).is_err());
    fixture
        .server
        .configure_direct(direct_config(port, token))
        .unwrap();
    assert_eq!(get(port, "/").status, 200);
}

#[test]
fn an_empty_access_code_admits_nobody() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct("");
    for path in ["/", "/api/state", "/?token="] {
        let response = with_cookie(port, path, "");
        assert_eq!(
            (response.status, response.error().as_str()),
            (403, "Direct Network is disabled.")
        );
    }
}

#[test]
fn wrong_empty_and_rotated_cookies() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct(SECRET);
    for value in ["wrong", ""] {
        assert_eq!(with_cookie(port, "/api/state", value).status, 401);
    }
    fixture
        .server
        .configure_direct(direct_config(port, "rotated-token"))
        .unwrap();
    assert_eq!(with_cookie(port, "/api/state", SECRET).status, 401);
    let response = with_cookie(port, "/api/state", "rotated-token");
    assert_eq!(
        (response.status, response.json()["token"].as_str()),
        (200, Some("rotated-token"))
    );
}

#[test]
fn an_open_connection_is_checked_again_after_a_code_change() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct(SECRET);
    let mut client = Client::connect(port);
    let request = format!(
        "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: tr_direct={SECRET}\r\n\r\n"
    );
    client.write(&request);
    assert_eq!(client.response().status, 200);
    fixture
        .server
        .configure_direct(direct_config(port, "rotated-token"))
        .unwrap();
    client.write(&request);
    assert_eq!(client.response().status, 401);
}

#[test]
fn a_replaced_code_no_longer_protects_connections() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct(SECRET);
    let mut guest = Client::connect(port);
    let mut stranger = Client::connect(port);
    let request = |code: &str| {
        format!(
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: tr_direct={code}\r\n\r\n"
        )
    };
    guest.write(request(SECRET));
    assert_eq!(guest.response().status, 200);
    stranger.write(request("wrong"));
    assert_eq!(stranger.response().status, 401);
    assert_eq!(fixture.server.signed_in(), 1);

    let configure = |code| {
        let config = direct_config(port, code);
        fixture.server.configure_direct(config).unwrap();
    };
    configure(SECRET);
    assert_eq!(fixture.server.signed_in(), 1, "the code is the same");
    configure("rotated-token");
    assert_eq!(fixture.server.signed_in(), 0);
    guest.write(request(SECRET));
    assert_eq!(guest.response().status, 401);
    assert_eq!(fixture.server.signed_in(), 0);
    guest.write(request("rotated-token"));
    assert_eq!(guest.response().status, 200);
    assert_eq!(fixture.server.signed_in(), 1);
}

#[test]
fn short_links_sign_in_however_the_code_is_retyped() {
    let fixture = Fixture::new();
    let token = "A0K1M7";
    let port = fixture.enable_direct(token);
    let upper = get(port, "/T/A0K1M7");
    assert_eq!((upper.status, upper.header("location")), (302, "/"));
    assert_eq!(upper.header("referrer-policy"), "no-referrer");
    let cookie = upper.header("set-cookie");
    assert!(cookie.contains("tr_direct=A0K1M7;") && cookie.contains("HttpOnly"));
    assert!(cookie.contains("Max-Age=31536000"));

    // Lowercase, a hyphen, o for 0 and l for 1.
    let lower = get(port, "/t/ao-klm7");
    assert_eq!((lower.status, lower.header("location")), (302, "/"));
    assert!(lower.header("set-cookie").contains("tr_direct=A0K1M7;"));
    // Codes copied from chat apps and web pages can end in a zero-width space.
    for typed in [
        "a0k-1m7",
        " aok im7 ",
        "AOKLM7",
        "a0k1m7",
        "\u{200b}A0K1M7\u{200b}\n",
    ] {
        let auth = sign_in(port, typed);
        assert_eq!(auth.status, 200, "{typed}");
        assert!(auth.header("set-cookie").contains("tr_direct=A0K1M7;"));
    }
    assert_eq!(
        with_cookie(port, "/api/state", token).json()["direct"],
        true
    );
    // The cookie itself is compared exactly.
    assert_eq!(with_cookie(port, "/api/state", "a0k1m7").status, 401);
}

#[test]
fn long_codes_must_match_exactly() {
    let fixture = Fixture::new();
    let legacy = "0123456789abcdef0123456789abcdef";
    let port = fixture.enable_direct(legacy);
    let page = get(port, &format!("/?token={legacy}"));
    assert_eq!(page.status, 200);
    assert!(page.header("set-cookie").contains(legacy));
    let wrong = sign_in(port, &legacy.to_uppercase());
    assert_eq!(
        (wrong.status, wrong.error().as_str()),
        (401, "Incorrect passcode.")
    );
}

#[test]
fn five_failures_answer_429_until_success_or_a_new_code() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct("A3K9M7");
    for _ in 0..4 {
        assert_eq!(sign_in(port, "ZZZZZZ").status, 401);
    }
    assert_eq!(sign_in(port, "a3k-9m7").status, 200);

    for _ in 0..3 {
        assert_eq!(sign_in(port, "WRONG1").status, 401);
    }
    for _ in 0..2 {
        let link = get(port, "/T/WRONG2");
        assert_eq!((link.status, link.header("set-cookie")), (302, ""));
    }
    let limited = sign_in(port, "A3K9M7");
    assert_eq!(limited.status, 429);
    assert!((1..=60).contains(&retry_after(&limited)));
    assert_eq!(
        limited.error(),
        "Too many failed attempts. Try again in a minute."
    );
    let limited = get(port, "/T/A3K9M7");
    assert_eq!(limited.status, 429);
    assert!((1..=60).contains(&retry_after(&limited)));

    fixture
        .server
        .configure_direct(direct_config(port, "B4M8N2"))
        .unwrap();
    let rotated = get(port, "/T/B4M8N2");
    assert_eq!(rotated.status, 302);
    assert!(rotated.header("set-cookie").contains("tr_direct=B4M8N2;"));
}

#[test]
fn cookie_guesses_are_limited_and_block_even_the_valid_cookie() {
    let fixture = Fixture::new();
    let port = fixture.enable_direct("D6P8R4");
    let expired = "tr_direct=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0";
    for i in 1..=4 {
        let response = with_cookie(port, "/api/status", &format!("BAD00{i}"));
        assert_eq!(
            (response.status, response.header("set-cookie")),
            (401, expired)
        );
    }
    let fifth = with_cookie(port, "/api/status", "BAD005");
    assert_eq!((fifth.status, fifth.header("set-cookie")), (429, expired));
    assert!((1..=60).contains(&retry_after(&fifth)));
    let valid = with_cookie(port, "/api/status", "D6P8R4");
    assert_eq!((valid.status, valid.header("set-cookie")), (429, ""));
    // Without a cookie the sign-in page still loads.
    assert_eq!(get(port, "/").status, 200);
}

#[test]
fn a_stale_cookie_is_cleared_on_the_sign_in_page() {
    let fixture = Setup {
        assets: &SCRIPTED,
        ..Setup::default()
    }
    .start();
    let port = fixture.enable_direct(SECRET);
    let page = with_cookie(port, "/", "stale");
    assert_eq!(page.status, 200);
    assert!(page.header("set-cookie").contains("Max-Age=0"));
    assert!(
        !page.text().contains("__trInitialStatus"),
        "status is only for signed-in callers"
    );
    assert!(fixture.echo.0.lock().is_empty());
}

/// The server's part of `DirectSameDeviceTests`: a local port forwarder is just another client.
#[test]
fn loopback_clients_of_the_lan_port_are_never_local() {
    let fixture = Setup {
        assets: &SCRIPTED,
        ..Setup::default()
    }
    .start();
    let port = fixture.enable_direct("A3K9M7");
    for host in [format!("127.0.0.1:{port}"), "127.0.0.1:19999".into()] {
        let call = |method, path| {
            Call::new(port, method, path)
                .header("Host", &host)
                .header("Cookie", "tr_direct=A3K9M7")
        };
        assert_eq!(
            call("GET", "/api/status").without("Cookie").send().status,
            401
        );
        let page = call("GET", "/?token=A3K9M7").without("Cookie").send();
        assert_eq!(page.status, 200);
        assert!(page.text().contains("\"direct\":true"));
        let status = call("GET", "/api/status").send().json();
        assert_eq!(
            (&status["local"], &status["host"]),
            (&json!(false), &json!(host))
        );
        let offer = |origin: &str| {
            call("POST", "/api/offer")
                .header("Origin", origin)
                .body("{}")
        };
        assert_eq!(offer("http://evil.example").send().status, 403);
        assert_eq!(offer(&format!("http://{host}")).send().status, 200);
        let request = fixture.echo.last();
        assert_eq!((request.local, request.direct), (false, true));
    }
    // The local key means nothing on the LAN port.
    let with_key = Call::new(port, "GET", "/api/status").header(
        remota_core::brand::LOCAL_KEY_HEADER,
        fixture.server.local_key(),
    );
    assert_eq!(with_key.send().status, 401);
}

/// Stands in for the CoreImage check: version 2-L holds 47 characters of this alphabet.
#[test]
fn the_qr_link_fits_a_version_2_code() {
    let link = interfaces::qr_url("192.168.100.100", 65535, "A3K9M7");
    assert!(link.len() <= 47);
    assert!(
        link.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b":/.".contains(&b))
    );
}

/// Whatever the order of simultaneous changes, the port, the code and the advertisement agree.
#[test]
fn simultaneous_changes_leave_one_consistent_configuration() {
    for _ in 0..5 {
        let fixture = Fixture::new();
        let ports: Vec<_> = (0..4).map(|_| unused_port()).collect();
        thread::scope(|scope| {
            for (i, port) in ports.iter().enumerate() {
                let server = &fixture.server;
                scope.spawn(move || {
                    let _ = server.configure_direct(direct_config(*port, &format!("code-{i}")));
                    let _ = Client::try_connect(*port);
                    server.set_remote_url(None);
                });
            }
        });
        let port = fixture.server.direct_port().unwrap();
        let active = ports.iter().position(|p| *p == port).unwrap();
        assert_eq!(
            with_cookie(port, "/api/state", &format!("code-{active}")).status,
            200
        );
        let advertised: Vec<_> = fixture.published.lock().iter().map(|ad| ad.port).collect();
        assert_eq!(advertised, [port]);
    }
}
