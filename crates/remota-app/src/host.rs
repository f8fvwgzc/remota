//! Connects the crates into one running host: HTTP server, controller, media, tailnet and macOS.

use std::io;
use std::sync::{Arc, OnceLock, Weak};

use parking_lot::Mutex;
use remota_core::brand;
use remota_core::direct::DirectNetworkConfig;
use remota_core::pacer::TransferPacer;
use remota_core::settings::{LocalKeyStore, SettingsStore};
use remota_core::traits::SystemHost;
use remota_host::direct::{DirectAddresses, DirectInterface};
use remota_host::updater::IdleUpdater;
use remota_host::{DirectChange, HostController, HostServices};
use remota_macos::displays::MacDisplays;
use remota_macos::input::InputSession;
use remota_macos::media::{MediaEngine, MediaSource};
use remota_macos::system::MacSystem;
use remota_macos::transfer::{MacDrop, MacTransfer};
use remota_net::{Server, ServerConfig, interfaces};
use remota_tailnet::{RecoveryController, Tailnet, TailnetEvents, is_trusted_loopback_proxy};
use remota_ui::STARTUP_ERROR;

/// Shows a moving picture such as `1920x1080@60` instead of the screen, to test a connection
/// without the Screen Recording permission.
const TEST_PATTERN_ENV: &str = "REMOTA_TEST_PATTERN";

type Changed = Arc<dyn Fn() + Send + Sync>;

pub struct Host {
    pub controller: Arc<HostController>,
    pub media: Arc<MediaEngine>,
    pub tailnet: Arc<Tailnet>,
    server: Arc<Server>,
    recovery: RecoveryController,
    changed: Changed,
    port: u16,
    /// Held while the ports open, so that the outcome of the last attempt is the one shown.
    opening: Mutex<()>,
    startup_error: Arc<Mutex<Option<String>>>,
}

impl Host {
    /// Starts nothing yet. `changed` runs on any thread when the status may have changed.
    pub fn new(changed: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let settings = SettingsStore::default();
        let tailnet = Arc::new(Tailnet::new(settings.clone()));
        let key = LocalKeyStore::default();
        Self::with_parts(settings, tailnet, key, brand::LOCAL_PORT, Arc::new(changed))
    }

    fn with_parts(
        settings: SettingsStore,
        tailnet: Arc<Tailnet>,
        local_key: LocalKeyStore,
        port: u16,
        changed: Changed,
    ) -> io::Result<Self> {
        let source = media_source(std::env::var(TEST_PATTERN_ENV).ok().as_deref());
        let system = system_for(&source);
        let media = Arc::new(MediaEngine::new(
            tailnet.media_hooks(),
            Arc::new(|display| Arc::new(InputSession::new(display))),
            source,
        ));
        let transfer = Arc::new(MacTransfer::default());
        // The server needs the controller and the controller the server, hence the weak half.
        let server_slot = Arc::new(OnceLock::<Weak<Server>>::new());
        let apply_slot = server_slot.clone();
        let startup_error = Arc::new(Mutex::new(None::<String>));
        let why_not_started = startup_error.clone();
        let controller = Arc::new(HostController::new(HostServices {
            media: media.clone(),
            displays: Arc::new(MacDisplays::new(settings.clone())),
            transfer: transfer.clone(),
            drops: Arc::new(MacDrop::new()),
            system,
            updates: Arc::new(IdleUpdater),
            tailnet: tailnet.clone(),
            addresses: Arc::new(LocalAddresses),
            direct: settings.load_direct(|| tailnet.is_installed()),
            settings,
            apply_direct: Arc::new(move |config: &DirectNetworkConfig| {
                let not_running = || {
                    let reason = why_not_started.lock().clone();
                    io::Error::other(
                        reason.unwrap_or_else(|| "The HTTP server is not running.".into()),
                    )
                };
                let server = apply_slot
                    .get()
                    .and_then(Weak::upgrade)
                    .ok_or_else(not_running)?;
                // The window says that nothing is reachable then, so that has to be true.
                if config.enabled && server.port().is_none() {
                    return Err(not_running().into());
                }
                Ok(server.configure_direct(config.clone())?)
            }),
        }));
        let server = Arc::new(Server::new(ServerConfig {
            handler: controller.clone(),
            transfer,
            verify_proxy: Arc::new(is_trusted_loopback_proxy),
            pacer: TransferPacer::shared(),
            local_key: Some(local_key),
            port,
            device_name: Arc::new(|| MacSystem.device_name()),
        })?);
        let _ = server_slot.set(Arc::downgrade(&server));
        let recovery = tailnet.keep_connected(TailnetLink {
            server: Arc::downgrade(&server),
            changed: changed.clone(),
        });
        Ok(Self {
            controller,
            media,
            tailnet,
            server,
            recovery,
            changed,
            port,
            opening: Mutex::new(()),
            startup_error,
        })
    }

    /// Opens the local port and, when LAN mode is on, the LAN port. May be called again after a
    /// failure. Not for the main thread, which requests on an old LAN port may be waiting for.
    pub fn open_ports(&self) -> Result<(), String> {
        let _opening = self.opening.lock();
        if let Err(error) = self.server.start() {
            let reason = match error.kind() {
                io::ErrorKind::AddrInUse => format!(
                    "another program uses port {}. Quit it, then open {} again.",
                    self.port,
                    brand::APP_NAME
                ),
                _ => error.to_string(),
            };
            let message = format!("{STARTUP_ERROR}{reason}");
            let before = self.startup_error.lock().replace(message.clone());
            // An open window tries every few seconds.
            if before.as_ref() != Some(&message) {
                log::error!("HTTP: {error}");
                (self.changed)();
            }
            return Err(message);
        }
        *self.startup_error.lock() = None;
        // Until the port was open, the command line changed the file instead.
        self.controller
            .reload_direct(|| self.tailnet.is_installed());
        // Only when enabled: applying it also saves it, and an unsaved default has to keep
        // following whether Tailscale is installed.
        if self.controller.direct_config().enabled
            && let Err(error) = self.controller.update_direct(DirectChange::default())
        {
            log::error!("Direct Network: {error}");
        }
        (self.changed)();
        Ok(())
    }

    /// Puts the virtual display back and connects to the tailnet. Blocks for seconds and needs the
    /// main thread's event loop, so call it on another thread.
    pub fn connect(&self) {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                if let Err(error) = self.controller.restore_virtual_display() {
                    log::warn!("Virtual display: {error}");
                }
                (self.changed)();
            });
            self.recovery.sync_now();
        });
    }

    pub fn startup_error(&self) -> Option<String> {
        self.startup_error.lock().clone()
    }

    /// `None` while the local port is not open. Connecting publishes that port on the tailnet, and
    /// without us it may belong to another program.
    fn recovery(&self) -> Option<&RecoveryController> {
        self.server.port().map(|_| &self.recovery)
    }

    /// Reads Tailscale's state again. After a failed start it tries that again first. Blocks for
    /// seconds, and like [`Self::connect`] it is not for the main thread.
    pub fn sync_tailnet(&self) {
        if self.startup_error().is_some() {
            if self.open_ports().is_ok() {
                self.connect();
            }
        } else if let Some(recovery) = self.recovery() {
            recovery.sync_now();
        }
    }

    pub fn system_woke(&self) {
        if let Some(recovery) = self.recovery() {
            recovery.handle_wake();
        }
    }

    pub fn network_available(&self) {
        if let Some(recovery) = self.recovery() {
            recovery.handle_network_satisfied(self.tailnet.is_online());
        }
    }

    /// For quitting. The ports close with the process: waiting for requests here could deadlock,
    /// because they may need the main thread.
    pub fn quit(&self) {
        LocalKeyStore::default().remove(Some(self.server.local_key()));
        self.recovery.stop();
    }
}

struct TailnetLink {
    server: Weak<Server>,
    changed: Changed,
}

impl TailnetEvents for TailnetLink {
    fn set_remote_url(&self, url: Option<&str>) {
        if let Some(server) = self.server.upgrade() {
            server.set_remote_url(url);
        }
    }

    fn mark_remote_unavailable(&self) {
        if let Some(server) = self.server.upgrade() {
            server.mark_remote_unavailable();
        }
    }

    fn updated(&self) {
        (self.changed)();
    }
}

/// This Mac's LAN addresses.
pub struct LocalAddresses;

impl DirectAddresses for LocalAddresses {
    fn interfaces(&self) -> Vec<DirectInterface> {
        interfaces::interfaces()
            .into_iter()
            .map(|i| DirectInterface {
                name: i.name,
                address: i.address,
                label: i.label,
            })
            .collect()
    }

    fn resolve_host_ip(&self, host: Option<&str>, client_ip: Option<&str>) -> Option<String> {
        interfaces::resolve_host_ip(host, client_ip)
    }
}

/// This Mac while a test pattern stands in for its screen, which takes no permission.
struct WithoutScreen;

impl SystemHost for WithoutScreen {
    fn device_name(&self) -> String {
        MacSystem.device_name()
    }

    fn device_type(&self) -> &'static str {
        MacSystem.device_type()
    }

    fn screen_recording_allowed(&self) -> bool {
        true
    }

    fn accessibility_allowed(&self) -> bool {
        MacSystem.accessibility_allowed()
    }

    fn launch_at_login(&self) -> bool {
        MacSystem.launch_at_login()
    }

    fn wake_display(&self) {
        MacSystem.wake_display();
    }
}

/// Viewers do not even try to connect while the host reports that it may not record the screen.
fn system_for(source: &MediaSource) -> Arc<dyn SystemHost> {
    match source {
        MediaSource::Screen => Arc::new(MacSystem),
        MediaSource::TestPattern { .. } => Arc::new(WithoutScreen),
    }
}

fn media_source(pattern: Option<&str>) -> MediaSource {
    let Some(pattern) = pattern.filter(|p| !p.is_empty()) else {
        return MediaSource::Screen;
    };
    let parsed = (|| {
        let (size, rate) = pattern.split_once('@').unwrap_or((pattern, "60"));
        let (width, height) = size.split_once('x')?;
        let source = MediaSource::TestPattern {
            width: width.parse().ok().filter(|w| (64..=7680).contains(w))?,
            height: height.parse().ok().filter(|h| (64..=4320).contains(h))?,
            refresh_hz: rate.parse().ok().filter(|r| (1..=120).contains(r))?,
        };
        Some(source)
    })();
    match &parsed {
        Some(_) => log::warn!("Viewers see a test pattern instead of the screen."),
        None => log::error!("{TEST_PATTERN_ENV} must look like 1920x1080@60; showing the screen."),
    }
    parsed.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use remota_tailnet::{Curl, SystemLan, SystemRunner, TailscaleCli};
    use remota_ui::HubHost;

    use super::*;
    use crate::desktop::Desktop;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let name = format!("remota-app-{}", LocalKeyStore::generate_key().unwrap());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        /// A host on `port` that finds no Tailscale, and so keeps trying once it looks for it.
        fn host(&self, port: u16) -> Host {
            let settings = SettingsStore::at(self.0.join("settings.json"));
            // LAN mode is on by default without Tailscale.
            settings
                .save_direct(&DirectNetworkConfig::default())
                .unwrap();
            let tailnet = Arc::new(Tailnet::with_parts(
                settings.clone(),
                TailscaleCli::new(vec![], Arc::new(SystemRunner)),
                Arc::new(Curl::default()),
                Arc::new(SystemLan),
            ));
            let key = LocalKeyStore::at(self.0.join("local.key"));
            Host::with_parts(settings, tailnet, key, port, Arc::new(|| {})).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    type Connect = (&'static str, fn(&Host));

    const CONNECTING: [Connect; 3] = [
        ("wake", Host::system_woke),
        ("network", Host::network_available),
        ("window", Host::sync_tailnet),
    ];

    /// Connecting would publish whatever else listens on the port.
    #[test]
    fn a_host_without_its_port_stays_off_the_tailnet() {
        let dir = TempDir::new();
        let other_program = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = other_program.local_addr().unwrap().port();
        for (name, connect) in CONNECTING {
            let host = dir.host(port);
            let error = host.open_ports().unwrap_err();
            assert!(error.contains(&format!("another program uses port {port}")));
            connect(&host);
            assert!(!host.recovery.is_recovering(), "{name}");
            let desktop = Desktop::new(Arc::new(host));
            let shown = desktop.tailnet_status();
            assert_eq!(shown.url, None, "{name}");
            assert_eq!(shown.error.as_ref(), Some(&error), "{name}");
            assert_eq!(desktop.local_status().direct_error, Some(error), "{name}");
        }
    }

    /// Restoring the virtual display waits for the main thread, which has no event loop in a test,
    /// so the thread that does it is left behind.
    fn reopen_until_started(host: Host) -> Arc<Host> {
        let host = Arc::new(host);
        let reopened = host.clone();
        std::thread::spawn(move || reopened.sync_tailnet());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.recovery.is_recovering() {
            assert!(Instant::now() < deadline, "{:?}", host.startup_error());
            std::thread::sleep(Duration::from_millis(5));
        }
        host
    }

    /// The error says to open the app again, which asks for the tailnet state.
    #[test]
    fn opening_the_app_again_retries_a_failed_start() {
        let dir = TempDir::new();
        let other_program = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = other_program.local_addr().unwrap().port();
        let host = dir.host(port);
        host.open_ports().unwrap_err();
        host.sync_tailnet();
        assert!(host.startup_error().is_some());

        drop(other_program);
        let host = reopen_until_started(host);
        assert_eq!(host.server.port(), Some(port));
        let desktop = Desktop::new(host);
        let start_up = |error: Option<String>| error.filter(|e| e.starts_with(STARTUP_ERROR));
        assert_eq!(start_up(desktop.tailnet_status().error), None);
        assert_eq!(desktop.local_status().direct_error, None);
    }

    #[test]
    fn lan_mode_stays_closed_while_the_window_says_nothing_is_reachable() {
        let dir = TempDir::new();
        let other_program = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host = dir.host(other_program.local_addr().unwrap().port());
        let error = host.open_ports().unwrap_err();
        let switch = |enabled| {
            host.controller.update_direct(DirectChange {
                enabled: Some(enabled),
                ..Default::default()
            })
        };
        assert_eq!(switch(true).unwrap_err().message, error);
        assert_eq!(host.server.direct_port(), None);
        assert!(!host.controller.direct_config().enabled);
        assert_eq!(switch(false).map(|config| config.enabled), Ok(false));

        // The refusal is forgotten once the app has started.
        switch(true).unwrap_err();
        drop(other_program);
        let host = reopen_until_started(host);
        assert_eq!(host.controller.direct_error(), None);
    }

    #[test]
    fn what_the_command_line_saved_before_the_port_opened_counts() {
        let dir = TempDir::new();
        let host = dir.host(0);
        let saved = DirectNetworkConfig {
            port: 8123,
            token: "NEWNEW".into(),
            ..Default::default()
        };
        let command_line = SettingsStore::at(dir.0.join("settings.json"));
        command_line.save_direct(&saved).unwrap();
        host.open_ports().unwrap();
        assert_eq!(host.controller.direct_config(), saved);
    }

    #[test]
    fn a_host_with_its_port_connects_after_every_change() {
        let dir = TempDir::new();
        for (name, connect) in CONNECTING {
            let host = dir.host(0);
            host.open_ports().unwrap();
            connect(&host);
            assert!(host.recovery.is_recovering(), "{name}");
        }
    }

    #[test]
    fn test_pattern_needs_a_complete_and_sane_size() {
        assert!(matches!(
            media_source(Some("1280x720@30")),
            MediaSource::TestPattern {
                width: 1280,
                height: 720,
                refresh_hz: 30
            }
        ));
        assert!(matches!(
            media_source(Some("1920x1080")),
            MediaSource::TestPattern { refresh_hz: 60, .. }
        ));
        for wrong in [
            None,
            Some(""),
            Some("1920"),
            Some("0x0@60"),
            Some("1920x1080@999"),
        ] {
            assert!(
                matches!(media_source(wrong), MediaSource::Screen),
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn a_test_pattern_needs_no_permission_and_the_screen_does() {
        let allowed = |pattern| system_for(&media_source(pattern)).screen_recording_allowed();
        assert!(allowed(Some("1280x720@30")));
        assert_eq!(allowed(None), MacSystem.screen_recording_allowed());
    }
}
