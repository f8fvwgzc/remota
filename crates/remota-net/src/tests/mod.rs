//! End-to-end tests over real loopback sockets, with the host, the disk store and Bonjour faked.

mod client;
mod direct;
mod framing;
mod loopback;
mod transfer;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use remota_core::direct::DirectNetworkConfig;
use remota_core::http::{HostHandler, HostRequest, HostResponse};
use remota_core::pacer::TransferPacer;
use remota_core::settings::LocalKeyStore;
use remota_core::traits::{
    ClipboardFile, ClipboardSink, TransferHost, UploadLease, UploadRequest, UploadTarget,
};
use remota_core::{PlatformError, Result, brand};
use serde_json::json;

use crate::bonjour::{Advertisement, Publication};
use crate::server::{Server, ServerConfig, Surroundings};
use crate::web::Asset;
use client::{Call, Client};

const INDEX: &[u8] = b"<!doctype html><title>HTTP contract fixture</title>";

const fn asset(path: &'static str, body: &'static [u8]) -> Asset {
    Asset { path, body }
}

static FIXTURE: [Asset; 9] = [
    asset("index.html", INDEX),
    asset("app.js", b"fixture:app.js"),
    asset("style.css", b"fixture:style.css"),
    asset("image.webp", b"fixture:image.webp"),
    asset("icon.png", b"fixture:icon.png"),
    asset("icon-180.png", b"fixture:icon-180.png"),
    asset("icon.svg", b"fixture:icon.svg"),
    asset("app.webmanifest", b"fixture:app.webmanifest"),
    asset("i18n/de.json", b"{}"),
];

static SCRIPTED: [Asset; 1] = [asset(
    "index.html",
    b"<html><head></head><body><script></script></body></html>",
)];

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "remota-net-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Answers every request with a description of it, and remembers it.
#[derive(Default)]
struct EchoHost(Mutex<Vec<HostRequest>>);

impl EchoHost {
    fn last(&self) -> HostRequest {
        self.0
            .lock()
            .last()
            .cloned()
            .expect("the handler was called")
    }
}

impl HostHandler for EchoHost {
    fn handle(&self, request: HostRequest) -> HostResponse {
        let response = HostResponse::json(&json!({
            "method": request.method,
            "path": request.path,
            "size": request.body.len(),
            "local": request.local,
            "direct": request.direct,
            "clientIP": request.client_ip,
            "host": request.host_header,
            "token": request.direct_token,
        }));
        self.0.lock().push(request);
        response
    }
}

/// Stores uploads flat in one folder.
struct FakeTransfer {
    uploads: PathBuf,
    downloads: Mutex<HashMap<String, (PathBuf, String)>>,
    requests: Mutex<Vec<UploadRequest>>,
    leases: Arc<AtomicUsize>,
}

struct Lease(Arc<AtomicUsize>);

impl UploadLease for Lease {}

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TransferHost for FakeTransfer {
    fn create_upload(&self, request: UploadRequest) -> Result<UploadTarget> {
        if request
            .relative_path
            .as_deref()
            .is_some_and(|path| path.contains(".."))
        {
            return Err(PlatformError::new("Invalid relative path.", 400));
        }
        let path = self.uploads.join(&request.filename);
        let file = if request.is_directory {
            fs::create_dir(&path)?;
            None
        } else {
            Some(File::create_new(&path)?)
        };
        let relative_path = request
            .relative_path
            .clone()
            .unwrap_or(request.filename.clone());
        self.requests.lock().push(request);
        self.leases.fetch_add(1, Ordering::SeqCst);
        let lease = Some(Box::new(Lease(self.leases.clone())) as Box<dyn UploadLease>);
        Ok(UploadTarget {
            path,
            file,
            relative_path,
            lease,
        })
    }

    fn lookup_download(&self, token: &str) -> Option<(PathBuf, String)> {
        self.downloads.lock().get(token).cloned()
    }

    fn set_clipboard_sink(&self, _: ClipboardSink) {}
    fn set_watching(&self, _: bool) {}
    fn clipboard_text(&self) -> String {
        String::new()
    }
    fn set_clipboard_content(&self, _: Option<&str>, _: Option<&str>) -> Result<()> {
        Ok(())
    }
    fn resolve_clipboard_files(&self, _: &[String]) -> Result<Vec<ClipboardFile>> {
        Ok(Vec::new())
    }
    fn write_clipboard_files(&self, _: &[ClipboardFile]) {}
    fn register_probed_folder(&self, _: &str) -> Option<String> {
        None
    }
}

type Published = Arc<Mutex<Vec<Advertisement>>>;

/// Lists an advertisement for as long as it is published.
struct FakePublication(Published);

impl Publication for FakePublication {
    fn is_active(&self) -> bool {
        true
    }
}

impl Drop for FakePublication {
    fn drop(&mut self) {
        self.0.lock().clear();
    }
}

struct Setup {
    handler: Option<Arc<dyn HostHandler>>,
    assets: &'static [Asset],
    pacer: TransferPacer,
    key_store: Option<LocalKeyStore>,
    verify_proxy: fn(&str, u16, u16) -> bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            handler: None,
            assets: &FIXTURE,
            pacer: TransferPacer::default(),
            key_store: None,
            verify_proxy: |_, _, _| true,
        }
    }
}

struct Fixture {
    server: Server,
    echo: Arc<EchoHost>,
    transfer: Arc<FakeTransfer>,
    pacer: Arc<TransferPacer>,
    published: Published,
    port: u16,
    dir: TempDir,
}

impl Setup {
    fn start(self) -> Fixture {
        let dir = TempDir::new();
        let uploads = dir.0.join("uploads");
        fs::create_dir(&uploads).unwrap();
        let echo = Arc::new(EchoHost::default());
        let transfer = Arc::new(FakeTransfer {
            uploads,
            downloads: Mutex::default(),
            requests: Mutex::default(),
            leases: Arc::default(),
        });
        let pacer = Arc::new(self.pacer);
        let published = Published::default();
        let record = published.clone();
        let config = ServerConfig {
            handler: self.handler.unwrap_or_else(|| echo.clone()),
            transfer: transfer.clone(),
            verify_proxy: Arc::new(self.verify_proxy),
            pacer: pacer.clone(),
            local_key: self.key_store,
            port: 0,
            device_name: Arc::new(|| "Studio Mac".into()),
        };
        let surroundings = Surroundings {
            assets: self.assets,
            publish: Box::new(move |ad: &Advertisement| {
                record.lock().push(ad.clone());
                Ok(Box::new(FakePublication(record.clone())) as Box<dyn Publication>)
            }),
            direct_address: Ipv4Addr::LOCALHOST,
        };
        let server = Server::with_surroundings(config, surroundings).unwrap();
        server.start().unwrap();
        let port = server.port().unwrap();
        Fixture {
            server,
            echo,
            transfer,
            pacer,
            published,
            port,
            dir,
        }
    }
}

impl Fixture {
    fn new() -> Self {
        Setup::default().start()
    }

    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// A request by this user's own app or CLI.
    fn local(&self, method: &str, path: &str) -> Call {
        Call::new(self.port, method, path)
            .header(brand::LOCAL_KEY_HEADER, self.server.local_key())
            .header("Origin", &self.origin())
    }

    fn get(&self, path: &str) -> client::Reply {
        self.local("GET", path).send()
    }

    /// The start of a raw request by this user's own app or CLI, up to the last header.
    fn raw(&self, method: &str, path: &str) -> String {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: {}\r\n{}: {}\r\n",
            self.port,
            self.origin(),
            brand::LOCAL_KEY_HEADER,
            self.server.local_key(),
        )
    }

    fn connect(&self) -> Client {
        Client::connect(self.port)
    }

    /// Turns LAN mode on at a free port with this access code, and returns the port.
    fn enable_direct(&self, token: &str) -> u16 {
        let port = unused_port();
        self.server
            .configure_direct(direct_config(port, token))
            .unwrap();
        port
    }

    fn upload_path(&self, name: &str) -> PathBuf {
        self.transfer.uploads.join(name)
    }

    fn offer_download(&self, token: &str, name: &str, body: &[u8]) -> PathBuf {
        let path = self.dir.0.join(token);
        fs::write(&path, body).unwrap();
        self.transfer
            .downloads
            .lock()
            .insert(token.into(), (path.clone(), name.into()));
        path
    }
}

fn direct_config(port: u16, token: &str) -> DirectNetworkConfig {
    DirectNetworkConfig {
        enabled: true,
        port,
        token: token.into(),
    }
}

fn reserve_port() -> (TcpListener, u16) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn unused_port() -> u16 {
    reserve_port().1
}

fn payload(size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| (i % 65536 * 31 + i % 65536 / 251) as u8)
        .collect()
}

fn eventually(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    condition()
}

fn is_closed(result: io::Result<client::Reply>) -> bool {
    result.is_err_and(|error| error.kind() != io::ErrorKind::WouldBlock)
}
