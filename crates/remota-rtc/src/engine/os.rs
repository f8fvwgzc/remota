//! What a session takes from the operating system: a UDP socket, the clock, random bytes, and
//! waiting for either the network or a wake-up from another thread.

use std::io::{self, Read, Write};
use std::mem;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{Result, crypto};

const SOCKET_BUFFER: libc::c_int = 1024 * 1024;

/// The seam that lets a test script time, randomness and the network.
pub trait Os {
    /// Microseconds on a clock that never goes back and never reads 0.
    fn now_us(&self) -> u64;
    /// Microseconds since the Unix epoch.
    fn unix_us(&self) -> u64;
    fn random(&self, out: &mut [u8]) -> Result<()>;

    fn local_port(&self) -> u16;
    /// Whether the socket reaches IPv4 peers through IPv4-mapped IPv6 addresses.
    fn is_dual_stack(&self) -> bool;
    /// Waits for a packet, a wake-up or the timeout; with `for_writing` also until the socket
    /// takes packets again. Returns whether there is something to receive.
    fn wait(&self, timeout: Duration, for_writing: bool) -> io::Result<bool>;
    fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)>;
    fn send(&self, packet: &[u8], to: SocketAddr) -> io::Result<usize>;

    fn now_ms(&self) -> u64 {
        self.now_us() / 1000
    }
}

/// Microseconds on the monotonic clock. On macOS it also runs while the computer sleeps, so that
/// a peer's consent expires during sleep.
pub fn monotonic_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is valid for writes. The call cannot fail for this clock.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1000
}

/// Interrupts [`Os::wait`] from any thread.
pub struct Waker {
    sender: UnixStream,
    receiver: UnixStream,
}

impl Waker {
    pub fn new() -> io::Result<Self> {
        let (sender, receiver) = UnixStream::pair()?;
        sender.set_nonblocking(true)?;
        receiver.set_nonblocking(true)?;
        Ok(Self { sender, receiver })
    }

    pub fn wake(&self) {
        // A full pipe means that a wake-up is already on its way.
        let _ = (&self.sender).write(&[1]);
    }

    fn drain(&self) {
        let mut buf = [0; 64];
        while matches!((&self.receiver).read(&mut buf), Ok(1..)) {}
    }
}

pub struct System {
    socket: UdpSocket,
    is_dual_stack: bool,
    local_port: u16,
    waker: Arc<Waker>,
}

impl System {
    /// Binds a UDP port of the system's choice, for IPv6 and IPv4 where possible.
    pub fn open(waker: Arc<Waker>) -> io::Result<Self> {
        let (socket, is_dual_stack) = match dual_stack_socket() {
            Ok(socket) => (socket, true),
            Err(_) => (UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?, false),
        };
        socket.set_nonblocking(true)?;
        for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            // The system may cap these; smaller buffers still work.
            let _ = set_option(&socket, libc::SOL_SOCKET, option, SOCKET_BUFFER);
        }
        Ok(Self {
            local_port: socket.local_addr()?.port(),
            socket,
            is_dual_stack,
            waker,
        })
    }
}

impl Os for System {
    fn now_us(&self) -> u64 {
        monotonic_us()
    }

    fn unix_us(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_micros() as u64)
    }

    fn random(&self, out: &mut [u8]) -> Result<()> {
        crypto::random_bytes(out)
    }

    fn local_port(&self) -> u16 {
        self.local_port
    }

    fn is_dual_stack(&self) -> bool {
        self.is_dual_stack
    }

    fn wait(&self, timeout: Duration, for_writing: bool) -> io::Result<bool> {
        let fds = [self.socket.as_raw_fd(), self.waker.receiver.as_raw_fd()];
        let is_whole_ms = timeout.subsec_nanos().is_multiple_of(1_000_000);
        let ready = if is_whole_ms {
            poll_readable(fds, timeout, for_writing)
        } else if fds.iter().all(|fd| (*fd as usize) < libc::FD_SETSIZE) {
            select_readable(fds, timeout)
        } else {
            // Only `select` waits for less than a millisecond, but not on high descriptors.
            poll_readable(fds, Duration::from_millis(1), for_writing)
        };
        let [readable, woken] = match ready {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(false),
            ready => ready?,
        };
        if woken {
            self.waker.drain();
        }
        Ok(readable)
    }

    fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.socket.recv_from(buf)
    }

    fn send(&self, packet: &[u8], to: SocketAddr) -> io::Result<usize> {
        self.socket.send_to(packet, to)
    }
}

/// Like `UdpSocket::bind("[::]:0")`, but sure to accept IPv4 too, whatever the system's default.
fn dual_stack_socket() -> io::Result<UdpSocket> {
    // SAFETY: no pointers involved.
    let fd = check(unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) })?;
    // SAFETY: `fd` was just opened and nothing else owns it.
    let socket = unsafe { UdpSocket::from_raw_fd(fd) };
    // SAFETY: no pointers involved.
    check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    set_option(&socket, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 0)?;

    // SAFETY: zeros are a valid `sockaddr_in6`: any address, any port.
    let mut address: libc::sockaddr_in6 = unsafe { mem::zeroed() };
    address.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    // SAFETY: the pointer and the length describe `address`, which outlives the call.
    check(unsafe {
        libc::bind(
            fd,
            (&raw const address).cast(),
            size_of_val(&address) as libc::socklen_t,
        )
    })?;
    Ok(socket)
}

fn set_option(
    socket: &UdpSocket,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: the pointer and the length describe `value`, which outlives the call.
    check(unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            name,
            (&raw const value).cast(),
            size_of_val(&value) as libc::socklen_t,
        )
    })?;
    Ok(())
}

/// Which of `fds` can be read, at a resolution of 1 ms. Also returns when the first can be
/// written, if `for_writing`.
fn poll_readable(fds: [RawFd; 2], timeout: Duration, for_writing: bool) -> io::Result<[bool; 2]> {
    let mut polled = fds.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    if for_writing {
        polled[0].events |= libc::POLLOUT;
    }
    let timeout_ms = timeout.as_millis().clamp(1, 1000) as libc::c_int;
    // SAFETY: the pointer and the count describe `polled`, which outlives the call.
    check(unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as _, timeout_ms) })?;
    Ok(polled.map(|fd| fd.revents & libc::POLLIN != 0))
}

/// Which of `fds` can be read, at a resolution of 1 µs. Each must be below `FD_SETSIZE`.
fn select_readable(fds: [RawFd; 2], timeout: Duration) -> io::Result<[bool; 2]> {
    let mut timeout = libc::timeval {
        tv_sec: timeout.as_secs() as _,
        tv_usec: timeout.subsec_micros() as _,
    };
    // SAFETY: zeros are a valid, empty `fd_set`.
    let mut readable: libc::fd_set = unsafe { mem::zeroed() };
    for fd in fds {
        // SAFETY: `fd` is below FD_SETSIZE, as the caller promises.
        unsafe { libc::FD_SET(fd, &mut readable) };
    }
    // SAFETY: the pointers are to locals that outlive the call; null sets are allowed.
    check(unsafe {
        libc::select(
            fds[0].max(fds[1]) + 1,
            &mut readable,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut timeout,
        )
    })?;
    // SAFETY: as for FD_SET.
    Ok(fds.map(|fd| unsafe { libc::FD_ISSET(fd, &readable) }))
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    const PAUSES: [Duration; 2] = [Duration::from_millis(200), Duration::from_micros(200_500)];

    fn open() -> (System, Arc<Waker>) {
        let waker = Arc::new(Waker::new().unwrap());
        (System::open(waker.clone()).unwrap(), waker)
    }

    #[test]
    fn receives_from_both_ip_versions() {
        let (system, _waker) = open();
        assert!(system.is_dual_stack());
        assert_ne!(system.local_port(), 0);
        for (loopback, seen_as) in [("127.0.0.1:0", "[::ffff:127.0.0.1]"), ("[::1]:0", "[::1]")] {
            let peer = UdpSocket::bind(loopback).unwrap();
            let own: SocketAddr = (peer.local_addr().unwrap().ip(), system.local_port()).into();
            peer.send_to(b"hello", own).unwrap();
            assert!(system.wait(Duration::from_secs(1), false).unwrap());
            let mut buf = [0; 16];
            let (len, from) = system.receive(&mut buf).unwrap();
            assert_eq!(&buf[..len], b"hello");
            assert_eq!(
                from.to_string(),
                format!("{seen_as}:{}", peer.local_addr().unwrap().port())
            );
            assert_eq!(system.send(b"hi", from).unwrap(), 2);
            assert_eq!(peer.recv(&mut buf).unwrap(), 2);
            assert_eq!(
                system.receive(&mut buf).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn a_wake_up_or_the_timeout_ends_a_wait() {
        let (system, waker) = open();
        for pause in PAUSES {
            waker.wake();
            waker.wake();
            let start = Instant::now();
            assert!(!system.wait(pause, false).unwrap());
            assert!(start.elapsed() < Duration::from_millis(150));
            assert!(!system.wait(pause, false).unwrap());
            assert!(start.elapsed() >= Duration::from_millis(199));
        }
        // An idle socket can be written at once.
        let start = Instant::now();
        assert!(!system.wait(PAUSES[0], true).unwrap());
        assert!(start.elapsed() < Duration::from_millis(150));
    }

    #[test]
    fn a_flood_of_wake_ups_does_not_block() {
        let (system, waker) = open();
        (0..100_000).for_each(|_| waker.wake());
        assert!(!system.wait(Duration::from_millis(15), false).unwrap());
        let start = Instant::now();
        assert!(!system.wait(Duration::from_millis(15), false).unwrap());
        assert!(start.elapsed() >= Duration::from_millis(14));
    }

    #[test]
    fn the_clock_moves_forward() {
        let before = monotonic_us();
        std::thread::sleep(Duration::from_millis(2));
        assert!(before > 0 && monotonic_us() >= before + 2000);
    }
}
