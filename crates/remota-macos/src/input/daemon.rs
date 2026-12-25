//! The root daemon (`remota --daemon`). It posts input for validly signed Remota processes of root
//! or the console user, which macOS would not deliver from an ordinary process.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Read};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use dispatch2::DispatchQueue;
use libc::uid_t;
use objc2::AnyThread;
use objc2::rc::autoreleasepool;
use objc2_core_foundation::CFRunLoop;
use objc2_foundation::{
    NSData, NSDataBase64DecodingOptions, NSMutableDictionary, NSString, ns_string,
};
use parking_lot::{Condvar, Mutex};
use remota_core::brand;
use remota_core::traits::DisplayId;
use serde_json::Value;

use super::code_signing::{self, AuditToken, PID, UID};
use super::console_user::{self, ConsoleUser};
use super::frame::InputFrame;
use super::peer_socket;
use super::service;
use super::session::InputSession;

const REFRESH_INTERVAL: Duration = Duration::from_secs(5);
/// How often input may count as user activity.
const WAKE_INTERVAL: Duration = Duration::from_secs(1);
const MAX_LINE_BUFFER: usize = 128 * 1024;
/// Connections that may wait to be accepted.
const BACKLOG: libc::c_int = 4;

type WakeDisplay = dyn Fn(Duration) + Send + Sync;

/// Serves input requests until the executable is replaced. Call on the main thread, as root, from
/// the launchd job.
///
/// `wake_display` is called before each frame with the shortest time between two wake-ups.
pub fn run(wake_display: impl Fn(Duration) + Send + Sync + 'static) -> ! {
    let executable = std::env::current_exe().unwrap_or_default();
    let daemon = Arc::new(Daemon {
        startup: BinaryIdentity::capture(&executable),
        executable,
        socket: service::socket_path(),
        active: ActiveClients::default(),
        workers: Workers::default(),
        refreshing: AtomicBool::new(false),
        wake_display: Box::new(wake_display),
    });
    // Read now: once the executable is replaced, it would describe the new one.
    if code_signing::own_requirement().is_none() {
        log::warn!(
            "{} daemon: not signed, so every client is refused",
            brand::APP_NAME
        );
    }
    let listener = match listen(&service::socket_directory(), &daemon.socket) {
        Ok(listener) => listener,
        Err(error) => {
            log::error!("{} daemon: bind/listen failed ({error})", brand::APP_NAME);
            process::exit(1);
        }
    };
    log::info!(
        "{} daemon: listening on {}",
        brand::APP_NAME,
        daemon.socket.display()
    );

    watch_console_user(&daemon);
    let started = spawn_interactive("daemon-refresh", {
        let daemon = daemon.clone();
        move || daemon.refresh_when_replaced()
    })
    .and_then(|()| spawn_interactive("daemon-accept", move || daemon.accept(&listener)));
    if let Err(error) = started {
        log::error!(
            "{} daemon: cannot start a thread ({error})",
            brand::APP_NAME
        );
        process::exit(1);
    }
    CFRunLoop::run();
    process::exit(0);
}

/// Anyone may connect; [`authenticated_peer`] decides who is served.
fn listen(directory: &Path, socket: &Path) -> io::Result<UnixListener> {
    // Failing to create or change either shows up as a failure to bind.
    let _ = DirBuilder::new().mode(0o755).create(directory);
    let _ = fs::set_permissions(directory, Permissions::from_mode(0o755));
    let _ = fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    // SAFETY: only changes the limit that `bind` set, on a descriptor that is open.
    if unsafe { libc::listen(listener.as_raw_fd(), BACKLOG) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = fs::set_permissions(socket, Permissions::from_mode(0o666));
    Ok(listener)
}

/// Cuts off clients as soon as their user is no longer at the screen, not just at their next frame.
fn watch_console_user(daemon: &Arc<Daemon>) {
    let name = format!("{}.daemon.console-monitor", brand::BUNDLE_ID);
    let queue = DispatchQueue::new(&name, None);
    let daemon = daemon.clone();
    let watching = ConsoleUser::watch(&name, &queue, move |console| {
        daemon
            .active
            .revoke_unauthorized(|uid| console_user::is_authorized(uid, Some(console)));
    });
    if !watching {
        log::warn!("{} daemon: cannot watch for user switches", brand::APP_NAME);
    }
}

fn spawn_interactive(name: &str, work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let thread = thread::Builder::new().name(name.into());
    thread
        .spawn(move || {
            let class = libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE;
            // SAFETY: changes only the priority of this thread.
            unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
            work();
        })
        .map(drop)
}

struct Daemon {
    startup: Option<BinaryIdentity>,
    executable: PathBuf,
    socket: PathBuf,
    active: ActiveClients,
    workers: Workers,
    refreshing: AtomicBool,
    wake_display: Box<WakeDisplay>,
}

impl Daemon {
    fn accept(self: Arc<Self>, listener: &UnixListener) {
        loop {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.raw_os_error() == Some(libc::EINVAL) => return,
                Err(_) => continue,
            };
            if self.is_replaced() {
                self.refresh(Some(stream));
                return;
            }
            let Some(peer) = authenticated_peer(&stream) else {
                continue;
            };
            let working = self.workers.start();
            let daemon = self.clone();
            let started = spawn_interactive("daemon-client", move || {
                daemon.serve(stream, peer);
                drop(working);
            });
            if let Err(error) = started {
                log::error!(
                    "{} daemon: cannot serve a client ({error})",
                    brand::APP_NAME
                );
            }
        }
    }

    fn serve(&self, stream: UnixStream, peer: uid_t) {
        let console = (peer != 0)
            .then(|| ConsoleUser::connect(&format!("{}.daemon", brand::BUNDLE_ID)))
            .flatten();
        let mut client = InputClient {
            console,
            sessions: HashMap::new(),
            wake_display: &*self.wake_display,
        };
        process_client_stream(stream, peer, &self.active, &mut client);
    }

    fn refresh_when_replaced(&self) {
        loop {
            thread::sleep(REFRESH_INTERVAL);
            if self.is_replaced() {
                return self.refresh(None);
            }
        }
    }

    fn is_replaced(&self) -> bool {
        self.startup.as_ref().is_some_and(|startup| {
            is_binary_replaced(startup, &self.executable, |path| {
                code_signing::file_satisfies(path, code_signing::own_requirement())
            })
        })
    }

    /// Exits, so that launchd starts the new executable. `incoming` is refused; it can reconnect.
    fn refresh(&self, incoming: Option<UnixStream>) {
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        log::info!(
            "{} daemon: executable replaced on disk, exiting for respawn",
            brand::APP_NAME
        );
        drop(incoming);
        drain(&self.socket, &self.active, &self.workers);
        process::exit(0);
    }
}

/// Stops taking clients, then waits until every client has released what it held.
fn drain(socket: &Path, active: &ActiveClients, workers: &Workers) {
    let _ = fs::remove_file(socket);
    active.stop_and_revoke_all();
    workers.wait();
}

/// Which build of the executable is on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BinaryIdentity {
    device: u64,
    inode: u64,
    bundle_version: Option<String>,
}

impl BinaryIdentity {
    fn capture(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            bundle_version: bundle_version(path),
        })
    }
}

/// `CFBundleShortVersionString` of the app bundle around `Contents/MacOS/<executable>`.
fn bundle_version(executable: &Path) -> Option<String> {
    let plist = executable.parent()?.parent()?.join("Info.plist");
    autoreleasepool(|_| {
        let plist = NSString::from_str(plist.to_str()?);
        // SAFETY: only reads the file; the key and value types are checked below.
        let info =
            unsafe { NSMutableDictionary::<NSString>::dictionaryWithContentsOfFile(&plist) }?;
        let version = info.objectForKey(ns_string!("CFBundleShortVersionString"))?;
        Some(version.downcast_ref::<NSString>()?.to_string())
    })
}

/// Only a new executable that `verify` accepts counts: anything else must not stop the daemon.
fn is_binary_replaced(
    startup: &BinaryIdentity,
    executable: &Path,
    verify: impl FnOnce(&Path) -> bool,
) -> bool {
    BinaryIdentity::capture(executable).is_some_and(|now| now != *startup) && verify(executable)
}

/// Clients being served, so they can be cut off from other threads.
#[derive(Default)]
struct ActiveClients(Mutex<ActiveState>);

#[derive(Default)]
struct ActiveState {
    clients: HashMap<RawFd, (Arc<UnixStream>, uid_t)>,
    stopped: bool,
}

impl ActiveClients {
    fn register(&self, stream: &Arc<UnixStream>, peer: uid_t) {
        let mut state = self.0.lock();
        if state.stopped {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        state
            .clients
            .insert(stream.as_raw_fd(), (stream.clone(), peer));
    }

    fn unregister(&self, stream: &UnixStream) {
        self.0.lock().clients.remove(&stream.as_raw_fd());
    }

    /// Disconnects every client whose user `is_authorized` refuses, and returns them.
    fn revoke_unauthorized(&self, is_authorized: impl Fn(uid_t) -> bool) -> Vec<RawFd> {
        self.0.lock().revoke(|peer| !is_authorized(peer))
    }

    /// Disconnects everyone, now and from now on.
    fn stop_and_revoke_all(&self) {
        let mut state = self.0.lock();
        state.stopped = true;
        state.revoke(|_| true);
    }
}

impl ActiveState {
    fn revoke(&mut self, refused: impl Fn(uid_t) -> bool) -> Vec<RawFd> {
        self.clients
            .extract_if(|_, (_, peer)| refused(*peer))
            .map(|(fd, (stream, _))| {
                let _ = stream.shutdown(Shutdown::Both);
                fd
            })
            .collect()
    }
}

/// Counts the threads serving clients.
#[derive(Default)]
struct Workers(Arc<(Mutex<usize>, Condvar)>);

/// One serving thread; it is done when this is dropped.
struct Working(Arc<(Mutex<usize>, Condvar)>);

impl Workers {
    fn start(&self) -> Working {
        *self.0.0.lock() += 1;
        Working(self.0.clone())
    }

    fn wait(&self) {
        let (count, done) = &*self.0;
        done.wait_while(&mut count.lock(), |count| *count > 0);
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        let (count, done) = &*self.0;
        *count.lock() -= 1;
        done.notify_all();
    }
}

/// The user of a client that is a validly signed Remota process, of root or the console user, and
/// that opened the connection itself.
fn authenticated_peer(stream: &UnixStream) -> Option<uid_t> {
    let requirement = code_signing::own_requirement()?;
    let token = peer_token(stream)?;
    let peer = peer_uid(stream).filter(|&uid| uid == token[UID])?;
    (console_user::is_authorized(peer, None)
        && code_signing::process_satisfies(&token, requirement)
        && peer_socket::opened_by(stream, token[PID])
        // Still the same process running the same program, so the descriptors were its own.
        && peer_token(stream) == Some(token))
    .then_some(peer)
}

fn peer_token(stream: &UnixStream) -> Option<AuditToken> {
    let mut token = AuditToken::default();
    let size = size_of::<AuditToken>() as libc::socklen_t;
    let mut length = size;
    // SAFETY: the pointers are valid for the call, and `length` is the size of `token`.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERTOKEN,
            (&raw mut token).cast(),
            &mut length,
        )
    };
    (status == 0 && length == size).then_some(token)
}

fn peer_uid(stream: &UnixStream) -> Option<uid_t> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the pointers are valid for the call.
    let status = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    (status == 0).then_some(uid)
}

#[derive(Debug, PartialEq)]
enum Request {
    Release(String),
    Input {
        session: String,
        display: DisplayId,
        frame: Vec<u8>,
    },
}

impl Request {
    /// `None` for lines the daemon ignores.
    fn parse(line: &[u8]) -> Option<Self> {
        let Value::Object(object) = serde_json::from_slice(line).ok()? else {
            return None;
        };
        let text = |key| object.get(key).and_then(Value::as_str);
        let session = text("session").filter(|session| !session.is_empty());
        if text("action") == Some("release")
            && let Some(session) = session
        {
            return Some(Self::Release(session.into()));
        }
        let display = display_id(object.get("display")?)?;
        let frame = decode_base64(text("payloadB64")?)?;
        InputFrame::decode(&frame)?;
        Some(Self::Input {
            session: session.map_or_else(|| format!("display-{display}"), str::to_owned),
            display,
            frame,
        })
    }
}

/// Truncates like `NSNumber.uint32Value`.
fn display_id(value: &Value) -> Option<DisplayId> {
    match value {
        Value::Bool(value) => Some((*value).into()),
        Value::Number(number) => number
            .as_u64()
            .map(|n| n as u32)
            .or_else(|| number.as_i64().map(|n| n as u32))
            .or_else(|| number.as_f64().map(|n| n as i64 as u32)),
        _ => None,
    }
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    autoreleasepool(|_| {
        NSData::initWithBase64EncodedString_options(
            NSData::alloc(),
            &NSString::from_str(text),
            NSDataBase64DecodingOptions(0),
        )
        .map(|data| data.to_vec())
    })
}

/// What one client's requests act on.
trait ClientHandler {
    fn is_authorized(&mut self, peer: uid_t) -> bool;
    fn release(&mut self, session: &str);
    fn input(&mut self, session: String, display: DisplayId, frame: &[u8]);
    fn release_all(&mut self);
}

/// Serves one client until it disconnects, sends too long a line, or its user is no longer
/// authorized, which is checked again for every line. Always ends with `release_all`.
fn process_client_stream(
    stream: UnixStream,
    peer: uid_t,
    active: &ActiveClients,
    handler: &mut dyn ClientHandler,
) {
    let stream = Arc::new(stream);
    // Registered before the first check, so a user switch in between is not missed.
    active.register(&stream, peer);
    if handler.is_authorized(peer) {
        serve_lines(&stream, peer, handler);
    }
    handler.release_all();
    active.unregister(&stream);
}

fn serve_lines(mut stream: &UnixStream, peer: uid_t, handler: &mut dyn ClientHandler) {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    while let Ok(count @ 1..) = stream.read(&mut chunk) {
        if buffer.len() + count > MAX_LINE_BUFFER {
            log::warn!(
                "{} daemon: client exceeded max line buffer ({MAX_LINE_BUFFER} bytes)",
                brand::APP_NAME
            );
            return;
        }
        buffer.extend_from_slice(&chunk[..count]);
        while let Some(newline) = buffer.iter().position(|&byte| byte == b'\n') {
            if !handler.is_authorized(peer) {
                return;
            }
            let request = Request::parse(&buffer[..newline]);
            buffer.drain(..=newline);
            match request {
                Some(Request::Release(session)) => handler.release(&session),
                Some(Request::Input {
                    session,
                    display,
                    frame,
                }) => {
                    handler.input(session, display, &frame);
                }
                None => {}
            }
        }
    }
}

struct InputClient<'a> {
    /// `None` for root, which is always authorized.
    console: Option<ConsoleUser>,
    sessions: HashMap<String, InputSession>,
    wake_display: &'a WakeDisplay,
}

impl ClientHandler for InputClient<'_> {
    fn is_authorized(&mut self, peer: uid_t) -> bool {
        console_user::is_authorized(peer, self.console.as_ref())
    }

    fn release(&mut self, session: &str) {
        if let Some(session) = self.sessions.remove(session) {
            session.release_held();
        }
    }

    fn input(&mut self, session: String, display: DisplayId, frame: &[u8]) {
        (self.wake_display)(WAKE_INTERVAL);
        self.sessions
            .entry(session)
            .or_insert_with(|| InputSession::new(display))
            .handle_direct(frame);
    }

    fn release_all(&mut self) {
        for (_, session) in self.sessions.drain() {
            session.release_held();
        }
    }
}

#[cfg(test)]
mod tests;
