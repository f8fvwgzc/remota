//! The host's HTTP server: a loopback port that is always open, and a LAN port on request.

use std::io;
use std::mem;
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use remota_core::direct::DirectNetworkConfig;
use remota_core::http::HostHandler;
use remota_core::pacer::TransferPacer;
use remota_core::settings::LocalKeyStore;
use remota_core::traits::TransferHost;

use crate::bonjour::{Advertisement, Advertiser, Publisher, publish_with_system};
use crate::connection::Request;
use crate::listener::{DEFAULT_TIMEOUT, Listener};
use crate::site::{Access, Site};
use crate::web::{self, Asset};

/// Says whether a loopback connection, given as (client IP, client port, server port), really
/// comes from Tailscale Serve.
pub type ProxyVerifier = Arc<dyn Fn(&str, u16, u16) -> bool + Send + Sync>;

pub struct ServerConfig {
    pub handler: Arc<dyn HostHandler>,
    pub transfer: Arc<dyn TransferHost>,
    pub verify_proxy: ProxyVerifier,
    /// Must run on [`remota_core::clock`], as [`TransferPacer::shared`] does.
    pub pacer: Arc<TransferPacer>,
    /// Where the running server keeps its key for this user's CLI. `None` keeps it in memory.
    pub local_key: Option<LocalKeyStore>,
    /// Loopback port, normally [`remota_core::brand::LOCAL_PORT`]. 0 picks a free one.
    pub port: u16,
    /// The name shown to other devices on the local network.
    pub device_name: Arc<dyn Fn() -> String + Send + Sync>,
}

/// The parts that tests replace, so that they stay off the network.
pub(crate) struct Surroundings {
    pub assets: &'static [Asset],
    pub publish: Publisher,
    pub direct_address: Ipv4Addr,
}

fn check(status: libc::c_int) -> io::Result<libc::c_int> {
    match status {
        -1 => Err(io::Error::last_os_error()),
        status => Ok(status),
    }
}

/// Takes a loopback port as `TcpListener::bind` does, but macOS keeps callers waiting until
/// [`start_listening`].
fn reserve_loopback(port: u16) -> io::Result<OwnedFd> {
    let enabled: libc::c_int = 1;
    let address = libc::sockaddr_in {
        sin_len: mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: the new descriptor is owned by nobody else, and both pointers are to live values of
    // the given sizes.
    unsafe {
        let socket = check(libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0))?;
        let socket = OwnedFd::from_raw_fd(socket);
        let fd = socket.as_raw_fd();
        check(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
        for option in [libc::SO_REUSEADDR, libc::SO_NOSIGPIPE] {
            check(libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                (&raw const enabled).cast(),
                mem::size_of_val(&enabled) as libc::socklen_t,
            ))?;
        }
        check(libc::bind(
            fd,
            (&raw const address).cast(),
            mem::size_of_val(&address) as libc::socklen_t,
        ))?;
        Ok(socket)
    }
}

fn start_listening(socket: OwnedFd) -> io::Result<TcpListener> {
    // SAFETY: the descriptor is an open socket.
    check(unsafe { libc::listen(socket.as_raw_fd(), 128) })?;
    Ok(socket.into())
}

pub struct Server {
    site: Arc<Site>,
    pacer: Arc<TransferPacer>,
    port: u16,
    key_store: Option<LocalKeyStore>,
    device_name: Arc<dyn Fn() -> String + Send + Sync>,
    direct_address: Ipv4Addr,
    loopback: Mutex<Option<Listener>>,
    direct: Mutex<Option<Listener>>,
    /// Counts LAN reconfigurations, so that only the newest of several at once takes effect.
    latest_change: AtomicU64,
    advertiser: Mutex<Advertiser>,
}

impl Server {
    /// Fails only when the system has no secure random source for the local key.
    pub fn new(config: ServerConfig) -> io::Result<Self> {
        Self::with_surroundings(
            config,
            Surroundings {
                assets: web::VIEWER,
                publish: Box::new(publish_with_system),
                direct_address: Ipv4Addr::UNSPECIFIED,
            },
        )
    }

    pub(crate) fn with_surroundings(
        config: ServerConfig,
        surroundings: Surroundings,
    ) -> io::Result<Self> {
        let site = Site {
            handler: config.handler,
            transfer: config.transfer,
            verify_proxy: config.verify_proxy,
            local_key: LocalKeyStore::generate_key()?,
            assets: surroundings.assets,
            access: Mutex::new(Access::default()),
        };
        Ok(Self {
            site: Arc::new(site),
            pacer: config.pacer,
            port: config.port,
            key_store: config.local_key,
            device_name: config.device_name,
            direct_address: surroundings.direct_address,
            loopback: Mutex::new(None),
            direct: Mutex::new(None),
            latest_change: AtomicU64::new(0),
            advertiser: Mutex::new(Advertiser::new(surroundings.publish)),
        })
    }

    /// The value of [`remota_core::brand::LOCAL_KEY_HEADER`] that marks a request as local.
    pub fn local_key(&self) -> &str {
        &self.site.local_key
    }

    /// The bound loopback port while the server is running.
    pub fn port(&self) -> Option<u16> {
        self.loopback.lock().as_ref().and_then(Listener::port)
    }

    /// The bound LAN port while LAN mode is on.
    pub fn direct_port(&self) -> Option<u16> {
        self.direct.lock().as_ref().and_then(Listener::port)
    }

    /// How many LAN connections have sent the current code.
    #[cfg(test)]
    pub(crate) fn signed_in(&self) -> usize {
        self.direct.lock().as_ref().map_or(0, Listener::signed_in)
    }

    /// Opens the loopback port and stores the local key. Returns once it accepts connections.
    pub fn start(&self) -> io::Result<()> {
        let mut loopback = self.loopback.lock();
        if loopback.is_some() {
            return Ok(());
        }
        // Only the copy that has the port may touch the key file, and whoever can connect to the
        // port must find the key.
        let socket = reserve_loopback(self.port)?;
        if let Some(store) = &self.key_store {
            store.write(self.local_key())?;
        }
        let started = start_listening(socket)
            .and_then(|listener| self.listen(listener, Site::serve_loopback));
        match started {
            Ok(listener) => {
                *loopback = Some(listener);
                Ok(())
            }
            Err(error) => {
                self.remove_key();
                Err(error)
            }
        }
    }

    /// Closes both ports and every connection, and waits for running requests to finish. Must not
    /// be called from the request handler.
    pub fn stop(&self) {
        self.latest_change.fetch_add(1, Ordering::SeqCst);
        let direct = {
            let mut direct = self.direct.lock();
            let mut access = self.site.access.lock();
            access.direct.enabled = false;
            access.direct_port = None;
            access.remote_origin = None;
            access.remote_available = false;
            direct.take()
        };
        self.update_advertising();
        if let Some(listener) = direct {
            listener.stop();
        }
        let loopback = self.loopback.lock().take();
        if let Some(listener) = loopback {
            listener.stop();
            self.remove_key();
        }
    }

    /// Accepts tailnet requests for `url` (`https://<name>.ts.net:7443`), or none.
    pub fn set_remote_url(&self, url: Option<&str>) {
        {
            let mut access = self.site.access.lock();
            access.remote_origin = url.map(str::to_owned);
            access.remote_available = url.is_some();
        }
        self.update_advertising();
    }

    /// Answers tailnet requests with "reconnecting" until the next [`Self::set_remote_url`].
    pub fn mark_remote_unavailable(&self) {
        self.site.access.lock().remote_available = false;
        self.update_advertising();
    }

    /// Turns LAN mode on or off, or changes its port or access code. On failure the previous
    /// configuration keeps working. Must not be called from a request on the LAN port.
    pub fn configure_direct(&self, config: DirectNetworkConfig) -> io::Result<()> {
        let change = self.latest_change.fetch_add(1, Ordering::SeqCst) + 1;
        let replaced = {
            let mut listener = self.direct.lock();
            if self.latest_change.load(Ordering::SeqCst) != change {
                return Ok(());
            }
            self.apply_direct(&mut listener, config)?
        };
        self.update_advertising();
        if let Some(listener) = replaced {
            listener.stop();
        }
        Ok(())
    }

    /// Returns the listener that is no longer needed, still running.
    fn apply_direct(
        &self,
        listener: &mut Option<Listener>,
        config: DirectNetworkConfig,
    ) -> io::Result<Option<Listener>> {
        let current_port = listener.as_ref().and_then(Listener::port);
        let same_port = self.site.access.lock().direct.port == config.port;
        let (replaced, port) = match current_port {
            _ if !config.enabled => (listener.take(), None),
            Some(port) if same_port => (None, Some(port)),
            _ => {
                let started = TcpListener::bind((self.direct_address, config.port))
                    .and_then(|listener| self.listen(listener, Site::serve_direct))?;
                let port = started.port();
                (listener.replace(started), port)
            }
        };
        let mut access = self.site.access.lock();
        if access.direct.token != config.token
            && let Some(listener) = listener
        {
            listener.forget_sign_ins();
        }
        access.direct = config;
        access.direct_port = port;
        access.failures.clear_all();
        Ok(replaced)
    }

    fn listen(
        &self,
        listener: TcpListener,
        serve: fn(&Site, &mut Request<'_>) -> remota_core::http::HostResponse,
    ) -> io::Result<Listener> {
        let site = self.site.clone();
        let handler = Box::new(move |request: &mut Request<'_>| serve(&site, request));
        Listener::start(listener, DEFAULT_TIMEOUT, self.pacer.clone(), handler)
    }

    fn update_advertising(&self) {
        // Called before locking, because the platform may need its main thread for the answer.
        let name = (self.device_name)();
        // Reading the state under this lock makes the last of several changes win.
        let mut advertiser = self.advertiser.lock();
        let (url, port) = {
            let access = self.site.access.lock();
            let url = access
                .remote_origin
                .clone()
                .filter(|_| access.remote_available);
            (url, access.direct_port)
        };
        advertiser.sync(Advertisement::choose(&name, url.as_deref(), port));
    }

    fn remove_key(&self) {
        if let Some(store) = &self.key_store {
            store.remove(Some(self.local_key()));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}
