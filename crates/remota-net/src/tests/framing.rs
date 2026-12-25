//! Ports `HostHTTPServerTests`: message framing, keep-alive, limits and static files.

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{io, thread};

use remota_core::http::{HostHandler, HostRequest, HostResponse};
use remota_core::pacer::TransferPacer;

use super::client::Client;
use super::{Fixture, INDEX, Setup, is_closed, payload};
use crate::listener::Listener;

#[test]
fn fragmented_headers_and_sequential_keep_alive() {
    let fixture = Fixture::new();
    let mut client = fixture.connect();
    let head = format!("{}\r\n", fixture.raw("GET", "/"));
    let mut rest = head.as_bytes();
    while !rest.is_empty() {
        let (piece, tail) = rest.split_at(rest.len().min(rest.len() % 3 + 1));
        client.write(piece);
        rest = tail;
        thread::sleep(Duration::from_micros(500));
    }
    let first = client.response();
    assert_eq!((first.status, first.body.as_slice()), (200, INDEX));

    let body = b"{\"hello\":\"keep alive\"}";
    client.write(format!(
        "{}content-length: {}\r\n\r\n",
        fixture.raw("POST", "/api/offer"),
        body.len()
    ));
    client.write(body);
    assert_eq!(client.response().status, 200);
    assert_eq!(fixture.echo.last().body, body);

    client.write(format!("{}\r\n", fixture.raw("HEAD", "/style.css")));
    let head = client.try_response(true).unwrap();
    assert_eq!((head.status, head.header("content-length")), (200, "17"));
    // Another response proves HEAD left no payload bytes in the stream.
    client.write(format!("{}\r\n", fixture.raw("GET", "/app.js")));
    assert_eq!(client.response().body, b"fixture:app.js");
}

#[test]
fn invalid_framing_closes_before_the_pipelined_request() {
    let fixture = Fixture::new();
    for fields in [
        "Content-Length: 1\r\nContent-Length: 2",
        "Content-Length: 1\r\nTransfer-Encoding: chunked",
        "Content-Length: -1",
        "Content-Length: 18446744073709551616",
        "Content-Length: invalid",
        "Transfer-Encoding: gzip",
    ] {
        let mut client = fixture.connect();
        client.write(format!(
            "{}X-Filename: sentinel.bin\r\n{fields}\r\n\r\n{}\r\n",
            fixture.raw("POST", "/api/files/upload"),
            fixture.raw("GET", "/api/status")
        ));
        let response = client.response();
        assert_eq!(
            (response.status, response.header("connection")),
            (400, "close"),
            "{fields}"
        );
        assert_eq!(response.error(), "Invalid HTTP request.");
        assert!(is_closed(client.try_response(false)), "{fields}");
        assert!(!fixture.upload_path("sentinel.bin").exists());
    }
    assert_eq!(fixture.get("/api/status").status, 200);
}

#[test]
fn coalesced_requests_and_a_rejected_post_with_an_unread_body() {
    let fixture = Fixture::new();
    let mut client = fixture.connect();
    client.write(format!(
        "{}\r\n{}Content-Length: 3\r\n\r\nabc{}Connection: close\r\n\r\n",
        fixture.raw("GET", "/app.js"),
        fixture.raw("POST", "/api/offer"),
        fixture.raw("GET", "/api/status")
    ));
    assert_eq!(client.response().body, b"fixture:app.js");
    assert_eq!(client.response().json()["size"], 3);
    let last = client.response();
    assert_eq!(
        (last.json()["path"].as_str(), last.header("connection")),
        (Some("/api/status"), "close")
    );
    assert!(is_closed(client.try_response(false)));

    let mut rejected = fixture.connect();
    rejected.write(format!(
        "POST /api/offer HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 3\r\n\r\nabc{}\r\n",
        fixture.port,
        fixture.raw("GET", "/api/status")
    ));
    let response = rejected.response();
    assert_eq!(
        (response.status, response.header("connection")),
        (403, "close")
    );
    assert!(is_closed(rejected.try_response(false)));
}

#[test]
fn oversized_header_closes_and_a_fresh_connection_works() {
    let fixture = Fixture::new();
    let mut client = fixture.connect();
    client.write(format!(
        "{}X-Large: {}\r\n\r\n",
        fixture.raw("GET", "/"),
        "a".repeat(33000)
    ));
    let response = client.response();
    assert_eq!(
        (response.status, response.header("connection")),
        (431, "close")
    );
    assert!(is_closed(client.try_response(false)));
    assert_eq!(fixture.get("/api/status").status, 200);
}

#[test]
fn a_header_of_exactly_32_kib_is_accepted() {
    let fixture = Fixture::new();
    let start = format!("{}X-Large: ", fixture.raw("GET", "/api/status"));
    for (extra, status) in [(0, 200), (1, 431)] {
        let filler = "a".repeat(32768 - 4 - start.len() + extra);
        let mut client = fixture.connect();
        client.write(format!("{start}{filler}\r\n\r\n"));
        assert_eq!(client.response().status, status);
    }
}

#[test]
fn a_half_closed_client_still_gets_its_answer() {
    let fixture = Fixture::new();
    let mut client = fixture.connect();
    client.write(format!("{}\r\n", fixture.raw("GET", "/app.js")));
    client.finish_writing();
    assert_eq!(client.response().body, b"fixture:app.js");
    assert!(is_closed(client.try_response(false)));

    let mut partial = fixture.connect();
    partial.write("GET / HTT");
    partial.finish_writing();
    assert_eq!(partial.response().status, 400);
}

#[test]
fn api_body_limits() {
    let fixture = Fixture::new();
    let post = |path: &str, size| fixture.local("POST", path).body(payload(size)).send();
    let limit = 512 * 1024;
    assert_eq!(post("/api/offer", limit).status, 200);
    assert_eq!(fixture.echo.last().body, payload(limit));
    let refused = post("/api/offer", limit + 1);
    assert_eq!(
        (refused.status, refused.error().as_str()),
        (413, "Request body too large.")
    );
    let limit = 12 * 1024 * 1024 + 4096;
    let accepted = post("/api/clipboard", limit);
    assert_eq!(
        (accepted.status, accepted.json()["size"].as_u64()),
        (200, Some(limit as u64))
    );
    // Large bodies are rejected from their declared length before the upload begins.
    let declared = (limit + 1).to_string();
    let refused = fixture
        .local("POST", "/api/clipboard")
        .header("Content-Length", &declared);
    assert_eq!(refused.send().status, 413);
}

#[test]
fn a_refused_body_is_drained_so_the_answer_arrives() {
    let fixture = Fixture::new();
    // More than the socket buffers hold, sent whole before the client reads.
    let response = fixture
        .local("POST", "/api/offer")
        .body(payload(1900 * 1024))
        .send();
    assert_eq!(response.status, 413);
}

#[test]
fn chunked_api_bodies() {
    let fixture = Fixture::new();
    let direct = fixture.enable_direct("contract-test-passcode");
    let post = |port: u16, head: &str, chunks: &[&str], ending: &str| {
        let mut client = Client::connect(port);
        client.write(format!("{head}Transfer-Encoding: chunked\r\n\r\n"));
        chunks
            .iter()
            .for_each(|chunk| client.write_chunk(chunk.as_bytes()));
        client.write(ending);
        client.response()
    };
    let auth = format!(
        "POST /api/auth HTTP/1.1\r\nHost: 127.0.0.1:{direct}\r\nOrigin: http://127.0.0.1:{direct}\r\n"
    );
    let end = "0\r\n\r\n";
    let token = "{\"token\":\"contract-test-passcode\"}";
    assert_eq!(post(direct, &auth, &[token], end).status, 200);
    assert_eq!(
        post(direct, &auth, &["{}", &" ".repeat(4095)], "").status,
        413
    );
    assert_eq!(post(direct, &auth, &["{"], end).status, 400);

    let offer = fixture.raw("POST", "/api/offer");
    assert_eq!(
        post(
            fixture.port,
            &offer,
            &["{", "}"],
            "0;ext\r\nTrailer: x\r\n\r\n"
        )
        .status,
        200
    );
    assert_eq!(fixture.echo.last().body, b"{}");
    assert_eq!(
        post(fixture.port, &offer, &["{}"], "invalid\r\n").status,
        400
    );
    let trailers = format!("0\r\nX: {}\r\n", "a".repeat(8192));
    assert_eq!(post(fixture.port, &offer, &[], &trailers).status, 400);
}

#[test]
fn static_routes_mime_types_head_and_traversal() {
    let fixture = Fixture::new();
    fs::write(fixture.dir.0.join("Info.plist"), "private").unwrap();
    for path in ["/", "/display/1"] {
        let response = fixture.get(path);
        assert_eq!((response.status, response.body.as_slice()), (200, INDEX));
        assert_eq!(response.header("content-type"), "text/html; charset=utf-8");
        assert_eq!(response.header("x-frame-options"), "DENY");
        assert_eq!(response.header("x-content-type-options"), "nosniff");
        assert_eq!(response.header("cache-control"), "no-store");
    }
    for (file, mime) in [
        ("app.js", "text/javascript"),
        ("style.css", "text/css"),
        ("image.webp", "image/webp"),
        ("icon.png", "image/png"),
        ("icon.svg", "image/svg+xml"),
        ("app.webmanifest", "application/manifest+json"),
    ] {
        let response = fixture.get(&format!("/{file}"));
        assert_eq!(
            (response.status, response.header("content-type")),
            (200, mime)
        );
        assert_eq!(response.text(), format!("fixture:{file}"));
        let head = fixture.local("HEAD", &format!("/{file}")).send();
        assert_eq!((head.status, head.body.len()), (200, 0));
    }
    for path in [
        "/../Info.plist",
        "/%2e%2e/Info.plist",
        "/sub/file.js",
        "/missing.js",
        "/index.html",
        "/i18n/xx.json",
        "/i18n/..%2fapp.js",
    ] {
        assert_eq!(fixture.get(path).status, 404, "{path}");
    }
    assert_eq!(fixture.local("DELETE", "/app.js").send().status, 405);
}

#[test]
fn icon_and_translations_are_served() {
    let fixture = Fixture::new();
    let icon = fixture.get("/icon-180.png");
    assert_eq!(
        (icon.status, icon.header("content-type")),
        (200, "image/png")
    );
    assert_eq!(icon.header("cache-control"), "public, max-age=86400");
    let translation = fixture.get("/i18n/de.json?v=1");
    assert_eq!(
        (translation.status, translation.header("content-type")),
        (200, "application/json")
    );
}

#[test]
fn the_built_in_viewer_is_complete() {
    let fixture = Setup {
        assets: crate::web::VIEWER,
        ..Setup::default()
    }
    .start();
    let page = fixture.get("/");
    assert!(page.text().contains("window.__trInitialStatus={"));
    assert!(
        fixture
            .get("/icon-180.png")
            .body
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
    assert!(fixture.get("/i18n/zh-Hans.json").json().is_object());
}

fn listener(timeout: Duration) -> Listener {
    let handler = Box::new(|_: &mut crate::connection::Request<'_>| HostResponse::error("", 200));
    Listener::start(
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
        timeout,
        Arc::new(TransferPacer::default()),
        handler,
    )
    .unwrap()
}

#[test]
fn silent_clients_are_dropped_without_an_answer() {
    let listener = listener(Duration::from_millis(100));
    let mut client = Client::connect(listener.port().unwrap());
    client.write("GET / HTT");
    let start = Instant::now();
    let error = client.try_response(false).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert!((Duration::from_millis(90)..Duration::from_secs(2)).contains(&start.elapsed()));
}

#[test]
fn connections_beyond_the_cap_are_closed_and_slots_are_reused() {
    let listener = listener(Duration::from_secs(5));
    let port = listener.port().unwrap();
    let ask = |client: &mut Client| {
        client.write("GET / HTTP/1.1\r\n\r\n");
        client.try_response(false)
    };
    let mut open: Vec<_> = (0..96).map(|_| Client::connect(port)).collect();
    assert!(open.iter_mut().all(|client| ask(client).is_ok()));
    assert!(is_closed(Client::connect(port).try_response(false)));
    open.truncate(90);
    assert!(super::eventually(|| {
        let mut client = Client::connect(port);
        client.is_readable_within(Duration::from_millis(50));
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask(&mut client).is_ok()))
            .unwrap_or(false)
    }));
}

#[test]
fn stopping_ends_idle_connections_at_once() {
    let fixture = Fixture::new();
    let mut idle = fixture.connect();
    idle.write(format!("{}\r\n", fixture.raw("GET", "/app.js")));
    idle.response();
    let silent = fixture.connect();
    let start = Instant::now();
    fixture.server.stop();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
    assert!(is_closed(idle.try_response(false)));
    drop(silent);
    assert!(Client::try_connect(fixture.port).is_err());
    assert_eq!(fixture.server.port(), None);
}

#[test]
fn stopping_ends_stalled_downloads() {
    for half_closed in [false, true] {
        let fixture = Fixture::new();
        fixture.offer_download("known", "big.bin", &payload(32 * 1024 * 1024));
        let mut client = fixture.connect();
        client.write(format!(
            "{}\r\n",
            fixture.raw("GET", "/api/files/download?token=known")
        ));
        assert_eq!(client.try_response(true).unwrap().status, 200);
        if half_closed {
            client.finish_writing();
        }
        thread::sleep(Duration::from_millis(100));
        let (stopped, wait) = mpsc::channel();
        thread::spawn(move || {
            fixture.server.stop();
            let _ = stopped.send(());
        });
        let result = wait.recv_timeout(Duration::from_secs(2));
        drop(client);
        assert!(result.is_ok(), "half-closed: {half_closed}");
    }
}

struct Panicking;

impl HostHandler for Panicking {
    fn handle(&self, _: HostRequest) -> HostResponse {
        panic!("expected in this test");
    }
}

#[test]
fn a_panicking_handler_only_loses_its_own_connection() {
    let fixture = Setup {
        handler: Some(Arc::new(Panicking)),
        ..Setup::default()
    }
    .start();
    let mut client = fixture.connect();
    client.write(format!("{}\r\n", fixture.raw("GET", "/api/status")));
    assert!(is_closed(client.try_response(false)));
    assert_eq!(fixture.get("/app.js").status, 200);
    fixture.server.stop();
}
