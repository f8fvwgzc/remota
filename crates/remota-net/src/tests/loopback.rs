//! Ports `LocalManagementAuthTests`, `HostHTTPServerServeAvailabilityTests`, `PeersAuthTests` and
//! the loopback half of `HostHTTPServerTests`.

use std::fs::{self, File};
use std::net::{Ipv4Addr, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use parking_lot::Mutex;
use remota_core::settings::LocalKeyStore;
use remota_core::{brand, direct::DirectNetworkConfig};
use serde_json::json;

use super::client::{Call, Client};
use super::{Fixture, SCRIPTED, Setup, TempDir, direct_config, eventually, unused_port};

const SERVE_HOST: &str = "mac.tail12345.ts.net:7443";
const SERVE_URL: &str = "https://mac.tail12345.ts.net:7443";

/// A request as Tailscale Serve forwards it.
fn forwarded(fixture: &Fixture, method: &str, path: &str) -> Call {
    Call::new(fixture.port, method, path)
        .header("Host", SERVE_HOST)
        .header("X-Forwarded-For", "100.64.0.99")
        .header("Origin", SERVE_URL)
}

#[test]
fn loopback_management_requires_the_local_key() {
    let dir = TempDir::new();
    let store = LocalKeyStore::at(dir.0.join("cfg/local.key"));
    let fixture = Setup {
        key_store: Some(store.clone()),
        ..Setup::default()
    }
    .start();
    let key = store.read().unwrap();
    assert_eq!(key, fixture.server.local_key());

    let routes = [
        ("GET", "/"),
        ("GET", "/api/status"),
        ("POST", "/api/direct"),
        ("POST", "/api/update/check"),
    ];
    for (method, path) in routes {
        let call = || fixture.local(method, path);
        assert_eq!(
            call().without(brand::LOCAL_KEY_HEADER).send().status,
            403,
            "{path}"
        );
        let wrong = call()
            .header(brand::LOCAL_KEY_HEADER, &"0".repeat(64))
            .send();
        assert_eq!(
            (wrong.status, wrong.error().as_str()),
            (403, "Unknown host."),
            "{path}"
        );
        assert_eq!(
            call().header(brand::LOCAL_KEY_HEADER, "").send().status,
            403,
            "{path}"
        );
        assert_eq!(call().send().status, 200, "{path}");
    }
    assert_eq!(fixture.get("/api/status").json()["local"], true);
    let no_origin = fixture
        .local("POST", "/api/direct")
        .without("Origin")
        .send();
    assert_eq!(no_origin.status, 403);

    fixture.server.stop();
    assert!(store.read().is_none());
}

/// A server that has not started yet.
fn copy_on(fixture: &Fixture, port: u16, store: &LocalKeyStore) -> crate::Server {
    crate::Server::new(crate::ServerConfig {
        handler: fixture.echo.clone(),
        transfer: fixture.transfer.clone(),
        verify_proxy: Arc::new(|_, _, _| false),
        pacer: fixture.pacer.clone(),
        local_key: Some(store.clone()),
        port,
        device_name: Arc::new(String::new),
    })
    .unwrap()
}

#[test]
fn the_key_is_removed_when_the_port_is_taken() {
    let dir = TempDir::new();
    let store = LocalKeyStore::at(dir.0.join("local.key"));
    let running = Fixture::new();
    assert!(copy_on(&running, running.port, &store).start().is_err());
    assert!(store.read().is_none());
}

#[test]
fn of_two_copies_started_at_once_the_running_one_keeps_its_key() {
    let dir = TempDir::new();
    let store = LocalKeyStore::at(dir.0.join("local.key"));
    let fixture = Fixture::new();
    let port = unused_port();
    let first = copy_on(&fixture, port, &store);
    let second = copy_on(&fixture, port, &store);
    thread::scope(|scope| {
        // Stops the first copy where it writes its key. It makes the lock file private before it
        // waits for the lock.
        let key_lock = File::create(dir.0.join("local.key.lock")).unwrap();
        let everyone = fs::Permissions::from_mode(0o644);
        key_lock.set_permissions(everyone).unwrap();
        key_lock.lock().unwrap();
        let starting = scope.spawn(|| first.start());
        let mode = || key_lock.metadata().unwrap().mode() & 0o777;
        assert!(eventually(|| mode() == 0o600));
        // A command that got through would find no key yet.
        let address = (Ipv4Addr::LOCALHOST, port).into();
        assert!(TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err());
        assert!(second.start().is_err());
        drop(key_lock);
        starting.join().unwrap().unwrap();
    });
    assert_eq!(store.read().as_deref(), Some(first.local_key()));
}

#[test]
fn only_the_exact_loopback_authority_is_local() {
    let fixture = Fixture::new();
    for host in ["localhost", "127.0.0.1", "127.0.0.1:1", "unknown.test"] {
        assert_eq!(
            fixture.local("GET", "/").header("Host", host).send().status,
            403,
            "{host}"
        );
    }
    let relayed = fixture
        .local("GET", "/")
        .header("X-Forwarded-For", "100.64.0.9")
        .send();
    assert_eq!(relayed.status, 403);
    let funnel = fixture
        .local("GET", "/")
        .header("Tailscale-Funnel-Request", "true")
        .send();
    assert_eq!(
        (funnel.status, funnel.error().as_str()),
        (403, "Private connection required.")
    );
    let mut client = Client::connect(fixture.port);
    client.write("GET / HTTP/1.1\r\n\r\n");
    assert_eq!(client.response().status, 403);
}

#[test]
fn state_changes_need_the_right_origin() {
    let fixture = Fixture::new();
    for path in ["/api/offer", "/api/files/upload"] {
        let missing = fixture.local("POST", path).without("Origin").send();
        assert_eq!(missing.error(), "Open this action from Remota.");
        let foreign = fixture
            .local("POST", path)
            .header("Origin", "http://attacker.test")
            .send();
        assert_eq!((missing.status, foreign.status), (403, 403), "{path}");
    }
    let shouted = fixture.origin().to_uppercase();
    assert_eq!(
        fixture
            .local("POST", "/api/offer")
            .header("Origin", &shouted)
            .send()
            .status,
        200
    );
}

#[test]
fn tailnet_requests_need_the_serve_host_and_a_verified_proxy() {
    static SEEN: Mutex<Option<(String, u16, u16)>> = Mutex::new(None);
    let verify_proxy = |ip: &str, client: u16, server: u16| {
        *SEEN.lock() = Some((ip.to_owned(), client, server));
        true
    };
    let fixture = Setup {
        verify_proxy,
        ..Setup::default()
    }
    .start();
    fixture.server.set_remote_url(Some(SERVE_URL));

    let accepted = forwarded(&fixture, "GET", "/api/state")
        .header("X-Forwarded-For", "203.0.113.1, 100.64.0.9")
        .send();
    assert_eq!(accepted.status, 200);
    assert_eq!(accepted.json()["clientIP"], "100.64.0.9");
    assert_eq!(accepted.json()["local"], false);
    let (ip, client_port, server_port) = SEEN.lock().take().unwrap();
    assert_eq!((ip.as_str(), server_port), ("127.0.0.1", fixture.port));
    assert!(client_port > 0);

    assert_eq!(forwarded(&fixture, "POST", "/api/offer").send().status, 200);
    assert_eq!(
        forwarded(&fixture, "POST", "/api/offer")
            .without("Origin")
            .send()
            .status,
        403
    );
    for call in [
        forwarded(&fixture, "GET", "/").without("X-Forwarded-For"),
        forwarded(&fixture, "GET", "/").header("Host", "other.ts.net:7443"),
        forwarded(&fixture, "GET", "/").header("Tailscale-Funnel-Request", "?1"),
    ] {
        assert_eq!(call.send().status, 403);
    }
}

#[test]
fn a_local_process_cannot_pose_as_the_tailscale_proxy() {
    let fixture = Setup {
        verify_proxy: |_, _, _| false,
        ..Setup::default()
    }
    .start();
    fixture.server.set_remote_url(Some(SERVE_URL));
    assert_eq!(forwarded(&fixture, "GET", "/api/state").send().status, 403);
    assert_eq!(forwarded(&fixture, "POST", "/api/offer").send().status, 403);
    assert_eq!(fixture.get("/api/state").json()["local"], true);
}

const SERVE_ROUTES: [(&str, &str); 3] =
    [("GET", "/"), ("GET", "/api/status"), ("POST", "/api/offer")];

#[test]
fn serve_is_ready_then_reconnecting_then_ready_again() {
    let fixture = Fixture::new();
    let statuses = || SERVE_ROUTES.map(|(method, path)| forwarded(&fixture, method, path).send());
    fixture.server.set_remote_url(Some(SERVE_URL));
    assert!(statuses().iter().all(|response| response.status == 200));

    fixture.server.mark_remote_unavailable();
    for response in statuses() {
        assert_eq!(
            (response.status, response.header("retry-after")),
            (503, "5")
        );
        assert_eq!(response.error(), "Tailscale is reconnecting...");
    }

    fixture.server.set_remote_url(Some(SERVE_URL));
    assert!(statuses().iter().all(|response| response.status == 200));
}

#[test]
fn guards_still_answer_403_while_reconnecting() {
    let fixture = Fixture::new();
    fixture.server.set_remote_url(Some(SERVE_URL));
    fixture.server.mark_remote_unavailable();
    let get = || forwarded(&fixture, "GET", "/");

    assert_eq!(get().header("Host", "evil.ts.net:7443").send().status, 403);
    let funnel = get().header("Tailscale-Funnel-Request", "1").send();
    assert_eq!(
        (funnel.status, funnel.error().as_str()),
        (403, "Private connection required.")
    );
    let direct = get().without("X-Forwarded-For").send();
    assert_eq!(
        (direct.status, direct.error().as_str()),
        (403, "Unknown host.")
    );

    for path in ["/api/offer", "/api/files/upload"] {
        let post = || forwarded(&fixture, "POST", path).body("{}");
        for call in [
            post().without("Origin"),
            post().header("Origin", "https://evil.example"),
        ] {
            let response = call.send();
            assert_eq!(response.status, 403, "{path}");
            assert_eq!(response.error(), "Open this action from Remota.");
        }
    }
    assert_eq!(
        (fixture.get("/").status, fixture.get("/api/status").status),
        (200, 200)
    );
}

#[test]
fn a_cleared_or_never_validated_url_answers_403() {
    let fixture = Fixture::new();
    let get = || forwarded(&fixture, "GET", "/").send();
    fixture.server.mark_remote_unavailable();
    assert_eq!(
        (get().status, get().error().as_str()),
        (403, "Unknown host.")
    );
    fixture.server.set_remote_url(Some(SERVE_URL));
    assert_eq!(get().status, 200);
    fixture.server.set_remote_url(None);
    assert_eq!(get().status, 403);
    fixture.server.set_remote_url(Some(SERVE_URL));
    fixture.server.mark_remote_unavailable();
    assert_eq!(get().status, 503);
    fixture.server.set_remote_url(None);
    assert_eq!(get().status, 403);
}

#[test]
fn a_renamed_host_is_accepted_only_by_its_new_name() {
    let fixture = Fixture::new();
    fixture.server.set_remote_url(Some(SERVE_URL));
    assert_eq!(forwarded(&fixture, "GET", "/").send().status, 200);
    fixture
        .server
        .set_remote_url(Some("https://renamed.tail12345.ts.net:7443"));
    assert_eq!(forwarded(&fixture, "GET", "/").send().status, 403);
    let renamed = forwarded(&fixture, "GET", "/").header("Host", "renamed.tail12345.ts.net:7443");
    assert_eq!(renamed.send().status, 200);
}

/// The server's part of `PeersAuthTests`; which rows `/api/peers` holds is the controller's.
#[test]
fn peers_are_for_local_and_tailnet_callers_only() {
    let fixture = Fixture::new();
    fixture.server.set_remote_url(Some(SERVE_URL));
    let port = fixture.enable_direct("A3K9M7");
    assert_eq!(fixture.get("/api/peers").status, 200);
    assert_eq!(forwarded(&fixture, "GET", "/api/peers").send().status, 200);
    let direct = |method| Call::new(port, method, "/api/peers");
    let refused = direct("GET").header("Cookie", "tr_direct=A3K9M7").send();
    assert_eq!(
        (refused.status, refused.error().as_str()),
        (403, "Tailnet access required.")
    );
    assert_eq!(direct("GET").send().status, 401);
    assert_eq!(
        direct("POST")
            .header("Cookie", "tr_direct=A3K9M7")
            .send()
            .status,
        403
    );
    // A tailnet caller is never marked local, so the controller can refuse admin routes.
    let admin = forwarded(&fixture, "POST", "/api/direct").send();
    assert_eq!(admin.json()["local"], false);
}

#[test]
fn the_page_carries_the_status_of_its_caller() {
    let fixture = Setup {
        assets: &SCRIPTED,
        ..Setup::default()
    }
    .start();
    fixture.server.set_remote_url(Some(SERVE_URL));
    let local = fixture.get("/");
    assert!(
        local
            .text()
            .contains("<body><script>window.__trInitialStatus={")
    );
    assert!(local.text().contains("\"local\":true"));
    let request = fixture.echo.last();
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("GET", "/api/status")
    );
    let remote = forwarded(&fixture, "GET", "/display/2").send();
    assert!(remote.text().contains("\"local\":false") && remote.text().contains("100.64.0.99"));
    let calls = fixture.echo.0.lock().len();
    fixture.local("HEAD", "/").send();
    assert_eq!(fixture.echo.0.lock().len(), calls);
}

#[test]
fn the_best_address_is_advertised() {
    let fixture = Fixture::new();
    let advertised = || {
        let published = fixture.published.lock();
        published.first().map(|ad| (ad.name.clone(), ad.port))
    };
    let name = || "Studio Mac".to_owned();
    assert_eq!(advertised(), None);
    let port = fixture.enable_direct("A3K9M7");
    assert_eq!(advertised(), Some((name(), port)));
    let ad = json!(
        fixture.published.lock()[0]
            .txt
            .iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>()
    );
    assert!(!ad.to_string().contains("A3K9M7"));
    fixture.server.set_remote_url(Some(SERVE_URL));
    assert_eq!(advertised(), Some((name(), 7443)));
    fixture.server.mark_remote_unavailable();
    assert_eq!(advertised(), Some((name(), port)));
    fixture
        .server
        .configure_direct(DirectNetworkConfig::default())
        .unwrap();
    assert_eq!(advertised(), None);
    fixture
        .server
        .configure_direct(direct_config(port, "A3K9M7"))
        .unwrap();
    fixture.server.stop();
    assert_eq!(advertised(), None);
}
