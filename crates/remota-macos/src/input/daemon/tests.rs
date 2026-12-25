use std::io::Write;
use std::os::unix::process::CommandExt;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use serde_json::json;

use super::super::client::{PrivilegedInputClient, forward_line};
use super::super::frame::build;
use super::super::test_support::TempDir;
use super::*;

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
enum Event {
    Release(String),
    Input(String, DisplayId, Vec<u8>),
    ReleaseAll,
}

struct FakeHandler {
    console_user: Arc<Mutex<uid_t>>,
    events: Sender<Event>,
    release_takes: Duration,
}

impl ClientHandler for FakeHandler {
    fn is_authorized(&mut self, peer: uid_t) -> bool {
        peer == *self.console_user.lock()
    }

    fn release(&mut self, session: &str) {
        self.events.send(Event::Release(session.into())).unwrap();
    }

    fn input(&mut self, session: String, display: DisplayId, frame: &[u8]) {
        let event = Event::Input(session, display, frame.into());
        self.events.send(event).unwrap();
    }

    fn release_all(&mut self) {
        thread::sleep(self.release_takes);
        self.events.send(Event::ReleaseAll).unwrap();
    }
}

/// `process_client_stream` for user 501 on its own thread, with the client's end of the socket.
struct Served {
    client: UnixStream,
    server_fd: RawFd,
    console_user: Arc<Mutex<uid_t>>,
    active: Arc<ActiveClients>,
    workers: Workers,
    events: Receiver<Event>,
}

impl Served {
    fn start(release_takes: Duration) -> Self {
        let (server, client) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        let (tx, events) = mpsc::channel();
        let served = Self {
            client,
            server_fd: server.as_raw_fd(),
            console_user: Arc::new(Mutex::new(501)),
            active: Arc::default(),
            workers: Workers::default(),
            events,
        };
        let mut handler = FakeHandler {
            console_user: served.console_user.clone(),
            events: tx,
            release_takes,
        };
        let (active, working) = (served.active.clone(), served.workers.start());
        thread::spawn(move || {
            process_client_stream(server, 501, &active, &mut handler);
            drop(working);
        });
        served
    }

    fn send(&self, line: &str) {
        (&self.client).write_all(line.as_bytes()).unwrap();
    }

    fn next(&self) -> Event {
        self.events.recv_timeout(TIMEOUT).unwrap()
    }

    #[track_caller]
    fn assert_closed(&self) {
        let mut byte = [0];
        assert_eq!((&self.client).read(&mut byte).unwrap(), 0);
        assert!(self.events.recv_timeout(TIMEOUT).is_err(), "no more events");
    }
}

fn key_line(code: &str) -> String {
    forward_line("s1", 1, &build::key(true, 0, false, code)).unwrap()
}

fn key_event(code: &str) -> Event {
    Event::Input("s1".into(), 1, build::key(true, 0, false, code))
}

#[test]
fn user_switch_ends_the_stream_at_the_next_line() {
    let served = Served::start(Duration::ZERO);
    served.send(&key_line("KeyA"));
    assert_eq!(served.next(), key_event("KeyA"));
    *served.console_user.lock() = 502;
    served.send(&key_line("KeyB"));
    assert_eq!(served.next(), Event::ReleaseAll);
    served.assert_closed();
}

#[test]
fn user_switch_disconnects_an_idle_client() {
    let served = Served::start(Duration::ZERO);
    served.send(&key_line("ShiftLeft"));
    assert_eq!(served.next(), key_event("ShiftLeft"));
    let unchanged = served.active.revoke_unauthorized(|uid| uid == 501);
    assert!(unchanged.is_empty());
    let revoked = served.active.revoke_unauthorized(|uid| uid == 502);
    assert_eq!(revoked, [served.server_fd]);
    assert_eq!(served.next(), Event::ReleaseAll);
    served.assert_closed();
}

#[test]
fn unauthorized_client_is_dropped_at_once() {
    let (server, mut client) = UnixStream::pair().unwrap();
    client.write_all(key_line("KeyA").as_bytes()).unwrap();
    let (tx, events) = mpsc::channel();
    let mut handler = FakeHandler {
        console_user: Arc::new(Mutex::new(501)),
        events: tx,
        release_takes: Duration::ZERO,
    };
    process_client_stream(server, 502, &ActiveClients::default(), &mut handler);
    drop(handler);
    assert_eq!(events.iter().collect::<Vec<_>>(), [Event::ReleaseAll]);
}

#[test]
fn drain_waits_until_clients_released_everything() {
    let dir = TempDir::new("drain");
    let socket = dir.path().join("input.sock");
    let _listener = UnixListener::bind(&socket).unwrap();
    let pause = Duration::from_millis(150);
    let served = Served::start(pause);
    served.send(&key_line("ShiftLeft"));
    assert_eq!(served.next(), key_event("ShiftLeft"));

    let started = Instant::now();
    drain(&socket, &served.active, &served.workers);
    assert!(started.elapsed() >= pause);
    assert_eq!(served.events.try_recv(), Ok(Event::ReleaseAll));
    assert!(!socket.exists());

    // A client accepted just before is cut off too.
    let (late, mut peer) = UnixStream::pair().unwrap();
    served.active.register(&Arc::new(late), 501);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[test]
fn large_text_frame_fits_in_a_line() {
    let served = Served::start(Duration::ZERO);
    let frame = build::text(&"a".repeat(50_000));
    let line = forward_line("s-large", 1, &frame).unwrap();
    assert!(line.len() > 65_536);
    served.send(&line);
    assert_eq!(served.next(), Event::Input("s-large".into(), 1, frame));
}

#[test]
fn endless_line_ends_the_stream() {
    let served = Served::start(Duration::ZERO);
    let writer = served.client.try_clone().unwrap();
    // Fails once the daemon has hung up.
    let _ = (&writer).write_all(&vec![b' '; MAX_LINE_BUFFER + 1]);
    assert_eq!(served.next(), Event::ReleaseAll);
}

#[test]
fn bad_lines_are_skipped() {
    let served = Served::start(Duration::ZERO);
    served.send("\nnot json\n[]\n{\"action\":\"release\"}\n");
    served.send("{\"action\":\"release\",\"session\":\"s1\"}\n");
    assert_eq!(served.next(), Event::Release("s1".into()));
}

#[test]
fn requests_are_parsed_strictly() {
    let parse = |value: Value| Request::parse(value.to_string().as_bytes());
    let frame = build::key(true, 0, false, "KeyA");
    let input = |session: &str, display| {
        Some(Request::Input {
            session: session.into(),
            display,
            frame: frame.clone(),
        })
    };
    let payload = "BQAABEtleUE=";
    assert_eq!(
        parse(json!({"session": "s", "display": 3, "payloadB64": payload})),
        input("s", 3)
    );
    assert_eq!(
        parse(json!({"session": "", "display": 3, "payloadB64": payload})),
        input("display-3", 3)
    );
    assert_eq!(
        parse(json!({"display": -1, "payloadB64": payload})),
        input("display-4294967295", u32::MAX)
    );
    for refused in [
        json!({"session": "s", "payloadB64": payload}),
        json!({"session": "s", "display": "3", "payloadB64": payload}),
        json!({"session": "s", "display": 3}),
        json!({"session": "s", "display": 3, "payloadB64": "BQAABEtleUE"}),
        json!({"session": "s", "display": 3, "payloadB64": "BQAA BEtleUE="}),
        json!({"session": "s", "display": 3, "payloadB64": "e30="}),
        json!({"action": "release", "session": ""}),
    ] {
        assert_eq!(parse(refused.clone()), None, "{refused}");
    }
}

#[test]
fn replaced_executable_is_detected_and_verified() {
    let dir = TempDir::new("identity");
    let contents = dir.path().join("Remota.app/Contents");
    let executable = contents.join("MacOS/remota");
    fs::create_dir_all(contents.join("MacOS")).unwrap();
    fs::write(&executable, "v1").unwrap();
    let write_plist = |version: &str| {
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
             <key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"
        );
        fs::write(contents.join("Info.plist"), plist).unwrap();
    };
    write_plist("2.4.0");
    let startup = BinaryIdentity::capture(&executable).unwrap();
    assert_eq!(startup.bundle_version.as_deref(), Some("2.4.0"));
    assert!(!is_binary_replaced(&startup, &executable, |_| panic!(
        "an unchanged file needs no check"
    )));

    let staged = contents.join("MacOS/remota.new");
    fs::write(&staged, "v2").unwrap();
    fs::rename(&staged, &executable).unwrap();
    assert!(is_binary_replaced(&startup, &executable, |_| true));
    assert!(!is_binary_replaced(&startup, &executable, |_| false));

    let replaced = BinaryIdentity::capture(&executable).unwrap();
    write_plist("2.4.1");
    assert!(is_binary_replaced(&replaced, &executable, |_| true));

    fs::remove_file(&executable).unwrap();
    assert!(!is_binary_replaced(&startup, &executable, |_| true));
    assert_eq!(BinaryIdentity::capture(Path::new("")), None);
}

#[test]
fn peers_are_identified_by_their_socket() {
    let (ours, _theirs) = UnixStream::pair().unwrap();
    // SAFETY: takes no arguments and cannot fail.
    let me = unsafe { libc::geteuid() };
    assert_eq!(peer_uid(&ours), Some(me));
    let token = peer_token(&ours).unwrap();
    assert_eq!((token[1], token[5]), (me, process::id()));

    // This program is its own peer here. The linker signs it on Apple silicon only.
    if let Some(own) = code_signing::own_requirement() {
        assert!(code_signing::process_satisfies(&token, own));
        let allowed = console_user::is_authorized(me, None);
        assert_eq!(authenticated_peer(&ours), allowed.then_some(me));
    }
}

#[test]
fn another_program_is_refused() {
    let Some(own) = code_signing::own_requirement() else {
        return;
    };
    assert!(!code_signing::file_satisfies(
        Path::new("/usr/bin/true"),
        Some(own)
    ));

    let dir = TempDir::new("peer");
    let socket = dir.path().join("input.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut other = process::Command::new("/usr/bin/nc")
        .arg("-U")
        .arg(&socket)
        .stdin(process::Stdio::piped())
        .spawn()
        .unwrap();
    let (stream, _) = listener.accept().unwrap();
    assert_eq!(peer_token(&stream).unwrap()[5], other.id());
    assert_eq!(authenticated_peer(&stream), None);
    other.kill().unwrap();
    other.wait().unwrap();
}

const HOLD_ENV: &str = "REMOTA_TEST_HOLD";

/// Not a test of its own: what `inherited_connection_is_refused` runs. It lives until its input
/// ends.
#[test]
fn hold_inherited_connection() {
    if std::env::var_os(HOLD_ENV).is_some() {
        let _ = io::stdin().read(&mut [0]);
    }
}

/// Any program can connect, write what it likes and then become a genuine Remota, whose signature
/// says nothing about what is already in the socket.
#[test]
fn inherited_connection_is_refused() {
    let Some(own) = code_signing::own_requirement() else {
        return;
    };
    let (ours, theirs) = UnixStream::pair().unwrap();
    let fd = theirs.as_raw_fd();
    let mut command = process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "input::daemon::tests::hold_inherited_connection"])
        .env(HOLD_ENV, "1")
        .stdin(process::Stdio::piped())
        .stdout(process::Stdio::null());
    // SAFETY: only calls functions that are safe between fork and exec, on a descriptor the
    // child inherits.
    unsafe {
        command.pre_exec(move || {
            let kept = libc::fcntl(fd, libc::F_SETFD, 0) == 0;
            let sent = libc::write(fd, b"x".as_ptr().cast(), 1) == 1;
            if kept && sent {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    let mut genuine = command.spawn().unwrap();
    drop(theirs);

    let token = peer_token(&ours).unwrap();
    let signed = code_signing::process_satisfies(&token, own);
    let accepted = authenticated_peer(&ours);
    drop(genuine.stdin.take());
    genuine.wait().unwrap();
    assert_eq!(token[5], genuine.id());
    assert!(signed, "the signature alone cannot tell");
    assert_eq!(accepted, None);
}

#[test]
fn only_a_few_connections_wait() {
    let dir = TempDir::new("backlog");
    let socket = dir.path().join("input.sock");
    let _listener = listen(dir.path(), &socket).unwrap();
    let waiting: Vec<_> = (0..50)
        .map_while(|_| UnixStream::connect(&socket).ok())
        .collect();
    assert!(
        (BACKLOG as usize..=2 * BACKLOG as usize).contains(&waiting.len()),
        "{}",
        waiting.len()
    );
}

#[test]
fn a_signed_peer_is_served_until_the_daemon_drains() {
    let dir = TempDir::new("daemon");
    let socket = dir.path().join("input.sock");
    let listener = listen(dir.path(), &socket).unwrap();
    let executable = std::env::current_exe().unwrap();
    let (awake, wakes) = mpsc::channel();
    let daemon = Arc::new(Daemon {
        startup: BinaryIdentity::capture(&executable),
        executable,
        socket: socket.clone(),
        active: ActiveClients::default(),
        workers: Workers::default(),
        refreshing: AtomicBool::new(false),
        wake_display: Box::new(move |interval| awake.send(interval).unwrap()),
    });
    thread::spawn({
        let daemon = daemon.clone();
        move || daemon.accept(&listener)
    });

    let (ours, _theirs) = UnixStream::pair().unwrap();
    let trusted = authenticated_peer(&ours).is_some();
    let client = PrivilegedInputClient::new(socket);
    // A valid frame for a key macOS does not have: nothing is posted to the real desktop.
    let harmless = build::key(true, 0, false, "Unidentified");
    client.forward("s1", 0, &harmless);
    if trusted {
        assert_eq!(wakes.recv_timeout(TIMEOUT), Ok(WAKE_INTERVAL));
    } else {
        assert!(wakes.recv_timeout(Duration::from_millis(200)).is_err());
    }
    drain(&daemon.socket, &daemon.active, &daemon.workers);
    assert!(daemon.active.0.lock().clients.is_empty());
}

#[test]
fn socket_is_replaced_and_open_to_every_user() {
    let dir = TempDir::new("listen");
    let folder = dir.path().join("run");
    let socket = folder.join("input.sock");
    fs::create_dir(&folder).unwrap();
    fs::write(&socket, "left over").unwrap();
    let _listener = listen(&folder, &socket).unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&folder), mode(&socket)), (0o755, 0o666));
    UnixStream::connect(&socket).unwrap();
}
