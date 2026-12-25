//! Accepts connections and serves each on its own thread.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use remota_core::clock;
use remota_core::http::HostResponse;
use remota_core::pacer::{MAX_WAIT_NS, MIN_WAIT_NS, TransferPacer};

use crate::connection::{Connection, Request};
use crate::wake::wait_readable;

/// How long one read or write may wait for the client.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
/// Each connection costs a thread and a descriptor, and macOS gives an app 256 descriptors.
const MAX_CONNECTIONS: usize = 96;
/// Keeps one device from locking out the others. A browser opens six connections to a host.
const MAX_PER_DEVICE: usize = 32;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

pub type Handler = Box<dyn Fn(&mut Request<'_>) -> HostResponse + Send + Sync>;

#[derive(Default)]
struct State {
    stopping: bool,
    last_id: u64,
    open: HashMap<u64, Open>,
}

struct Open {
    client: IpAddr,
    stream: Arc<TcpStream>,
    /// Sent a valid code or cookie.
    signed_in: bool,
    /// Already hung up, and only listed until its thread ends.
    ending: bool,
}

impl Open {
    fn hang_up(&self) {
        // One at a time: once the client has ended its side, macOS refuses `Shutdown::Both`,
        // which would leave a blocked write waiting.
        let _ = self.stream.shutdown(Shutdown::Write);
        let _ = self.stream.shutdown(Shutdown::Read);
    }
}

impl State {
    /// When every connection is taken, hangs up the oldest one that has not signed in, of the
    /// device that has the most of those. So strangers cannot lock out the owner, whose own
    /// connections are left alone.
    fn make_room_for(&mut self, client: IpAddr) -> bool {
        let live = || self.open.values().filter(|open| !open.ending);
        let from_client = live().filter(|open| open.client == client).count();
        // The tailnet proxy connects from this computer on behalf of many devices.
        if from_client >= MAX_PER_DEVICE && !client.is_loopback() {
            return false;
        }
        if live().count() < MAX_CONNECTIONS {
            return true;
        }
        let mut strangers = HashMap::<IpAddr, usize>::new();
        for open in live().filter(|open| !open.signed_in) {
            *strangers.entry(open.client).or_default() += 1;
        }
        let own = strangers.get(&client).copied().unwrap_or(0);
        let most = strangers.values().copied().max().unwrap_or(0);
        let oldest = self
            .open
            .iter_mut()
            .filter(|(_, open)| !open.ending && !open.signed_in && strangers[&open.client] == most)
            .min_by_key(|(id, _)| **id);
        match oldest {
            Some((_, open)) if most > own => {
                open.hang_up();
                open.ending = true;
                true
            }
            _ => false,
        }
    }
}

/// What the connections of one listener have in common.
pub struct Shared {
    pub handler: Handler,
    pub timeout: Duration,
    pacer: Arc<TransferPacer>,
    accepting: AtomicBool,
    state: Mutex<State>,
    /// Signalled when a connection ends and when the listener stops.
    changed: Condvar,
}

impl Shared {
    /// Returns false, without waiting any longer, once the listener stops.
    fn sleep(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        let mut state = self.state.lock();
        while !state.stopping {
            if self.changed.wait_until(&mut state, deadline).timed_out() {
                return !state.stopping;
            }
        }
        false
    }

    /// Like [`TransferPacer::pace`], but gives up as soon as the listener stops.
    pub fn pace(&self, bytes: usize) -> io::Result<()> {
        let target = self.pacer.reserve_deadline_ns(bytes);
        loop {
            let wait = target.saturating_sub(clock::now_ns()).min(MAX_WAIT_NS);
            if wait < MIN_WAIT_NS || self.pacer.current_cap() == 0 {
                return Ok(());
            }
            if !self.sleep(Duration::from_nanos(wait)) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
        }
    }

    fn register(&self, stream: &Arc<TcpStream>, client: IpAddr) -> Option<u64> {
        let mut state = self.state.lock();
        if state.stopping || !state.make_room_for(client) {
            return None;
        }
        state.last_id += 1;
        let id = state.last_id;
        let open = Open {
            client,
            stream: stream.clone(),
            signed_in: false,
            ending: false,
        };
        state.open.insert(id, open);
        Some(id)
    }

    /// Remembers that the client on this connection has proved it may be here.
    pub fn mark_signed_in(&self, id: u64) {
        if let Some(open) = self.state.lock().open.get_mut(&id) {
            open.signed_in = true;
        }
    }

    fn open(self: &Arc<Self>, stream: TcpStream, peer: SocketAddr, port: u16) -> io::Result<()> {
        // An accepted socket inherits the listener's non-blocking mode.
        stream.set_nonblocking(false)?;
        let stream = Arc::new(stream);
        let Some(id) = self.register(&stream, peer.ip()) else {
            return Ok(());
        };
        let registration = Registration {
            shared: self.clone(),
            id,
        };
        let connection = Connection::new(stream, id, peer, port, self.clone())?;
        thread::Builder::new()
            .name("remota-http".into())
            .spawn(move || {
                let _registration = registration;
                connection.serve();
            })?;
        Ok(())
    }

    fn accept_from(self: &Arc<Self>, listener: &TcpListener, wake: &UnixStream, port: u16) {
        while matches!(wait_readable(listener.as_fd(), wake), Ok(true)) {
            let error = match listener.accept() {
                // Fails when the client is already gone, or when there is no thread to spare.
                Ok((stream, peer)) => {
                    if let Err(error) = self.open(stream, peer, port) {
                        log::warn!("HTTP connection from {peer} was not served: {error}");
                    }
                    continue;
                }
                Err(error) => error,
            };
            match error.raw_os_error() {
                Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP) => {
                    log::error!("HTTP listener on port {port} failed: {error}");
                    return;
                }
                // Out of descriptors or buffers: let some connections end first.
                Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM) => {
                    self.sleep(ACCEPT_RETRY);
                }
                _ => {}
            }
        }
    }
}

/// Keeps a connection listed until its thread ends, even by a panic.
struct Registration {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.shared.state.lock().open.remove(&self.id);
        self.shared.changed.notify_all();
    }
}

pub struct Listener {
    shared: Arc<Shared>,
    port: u16,
    /// Dropping it wakes the accept thread.
    wake: Mutex<Option<UnixStream>>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Listener {
    /// Starts accepting on a bound port.
    pub fn start(
        listener: TcpListener,
        timeout: Duration,
        pacer: Arc<TransferPacer>,
        handler: Handler,
    ) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let (wake, woken) = UnixStream::pair()?;
        let shared = Arc::new(Shared {
            handler,
            timeout,
            pacer,
            accepting: AtomicBool::new(true),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let accepting = shared.clone();
        let thread = thread::Builder::new()
            .name("remota-accept".into())
            .spawn(move || {
                accepting.accept_from(&listener, &woken, port);
                accepting.accepting.store(false, Ordering::Release);
            })?;
        Ok(Self {
            shared,
            port,
            wake: Mutex::new(Some(wake)),
            accept_thread: Mutex::new(Some(thread)),
        })
    }

    /// The bound port, or `None` once it no longer accepts connections.
    pub fn port(&self) -> Option<u16> {
        self.shared
            .accepting
            .load(Ordering::Acquire)
            .then_some(self.port)
    }

    /// Treats every connection as a stranger's until it sends the current code or cookie.
    pub fn forget_sign_ins(&self) {
        for open in self.shared.state.lock().open.values_mut() {
            open.signed_in = false;
        }
    }

    #[cfg(test)]
    pub fn signed_in(&self) -> usize {
        let state = self.shared.state.lock();
        state.open.values().filter(|open| open.signed_in).count()
    }

    /// Closes the port and every connection, and waits for their threads.
    pub fn stop(&self) {
        drop(self.wake.lock().take());
        if let Some(thread) = self.accept_thread.lock().take() {
            let _ = thread.join();
        }
        let mut state = self.shared.state.lock();
        state.stopping = true;
        state.open.values().for_each(Open::hang_up);
        self.shared.changed.notify_all();
        while !state.open.is_empty() {
            self.shared.changed.wait(&mut state);
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::Ipv4Addr;

    use super::*;

    fn shared() -> Shared {
        Shared {
            handler: Box::new(|_| HostResponse::default()),
            timeout: DEFAULT_TIMEOUT,
            pacer: Arc::default(),
            accepting: AtomicBool::new(true),
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    #[test]
    fn one_device_cannot_take_every_connection() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let stream = Arc::new(TcpStream::connect(address).unwrap());
        let connect = |shared: &Shared, ip: [u8; 4], count: usize| {
            (0..count)
                .filter(|_| shared.register(&stream, ip.into()).is_some())
                .count()
        };
        let lan = shared();
        assert_eq!(connect(&lan, [192, 168, 1, 66], 200), MAX_PER_DEVICE);
        assert_eq!(connect(&lan, [192, 168, 1, 5], 6), 6);
        // Everyone on the tailnet arrives through the proxy on this computer.
        assert_eq!(connect(&shared(), [127, 0, 0, 1], 200), MAX_CONNECTIONS);
    }

    #[test]
    fn a_few_devices_cannot_lock_out_another() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        // With 96 devices there is only one connection for each.
        for (devices, admitted) in [(3, 6), (96, 1)] {
            let shared = shared();
            let oldest = Arc::new(TcpStream::connect(address).unwrap());
            let (mut oldest_peer, _) = listener.accept().unwrap();
            let stream = Arc::new(TcpStream::connect(address).unwrap());
            for i in 0..MAX_CONNECTIONS {
                let ip = [10, 0, 0, (i % devices) as u8].into();
                let stream = if i == 0 { &oldest } else { &stream };
                assert!(shared.register(stream, ip).is_some());
            }
            let viewer = [192, 168, 1, 5].into();
            let connected = (0..6).filter(|_| shared.register(&stream, viewer).is_some());
            assert_eq!(connected.count(), admitted);
            let timeout = Some(Duration::from_secs(5));
            oldest_peer.set_read_timeout(timeout).unwrap();
            assert_eq!(oldest_peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn strangers_cannot_end_the_connections_of_a_signed_in_device() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let stream = Arc::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        for devices in [3, 16, 96] {
            let shared = shared();
            let owner = [192, 168, 1, 5].into();
            let own: Vec<_> = (0..6)
                .map(|_| shared.register(&stream, owner).unwrap())
                .collect();
            own.iter().for_each(|id| shared.mark_signed_in(*id));
            for i in 0..300 {
                shared.register(&stream, [10, 0, 0, (i % devices) as u8].into());
            }
            let state = shared.state.lock();
            assert!(own.iter().all(|id| !state.open[id].ending), "{devices}");
            drop(state);
            assert!(shared.register(&stream, owner).is_some(), "{devices}");
        }
    }
}
