//! Sends input frames to the root daemon, one JSON object per line.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::LazyLock;

use objc2::rc::autoreleasepool;
use objc2_foundation::{NSData, NSDataBase64EncodingOptions};
use parking_lot::Mutex;
use remota_core::traits::DisplayId;
use serde_json::{Value, json};

use super::frame::InputFrame;
use super::service;

pub struct PrivilegedInputClient {
    socket: PathBuf,
    connection: Mutex<Option<UnixStream>>,
}

impl PrivilegedInputClient {
    pub fn shared() -> &'static Self {
        static SHARED: LazyLock<PrivilegedInputClient> =
            LazyLock::new(|| PrivilegedInputClient::new(service::socket_path()));
        &SHARED
    }

    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            connection: Mutex::new(None),
        }
    }

    /// False when the daemon did not take the frame.
    pub fn forward(&self, session: &str, display: DisplayId, data: &[u8]) -> bool {
        forward_line(session, display, data).is_some_and(|line| self.send(&line, true))
    }

    /// Releases what `session` holds in the daemon. A lost connection already did that.
    pub fn release(&self, session: &str) {
        self.send(
            &line(&json!({"session": session, "action": "release"})),
            false,
        );
    }

    /// Tries twice, because the daemon may have restarted since the last frame.
    fn send(&self, line: &str, connect: bool) -> bool {
        let mut connection = self.connection.lock();
        let mut new_connections = 2;
        if let Some(mut stream) = connection.take() {
            if stream.write_all(line.as_bytes()).is_ok() {
                *connection = Some(stream);
                return true;
            }
            new_connections = 1;
        }
        if !connect {
            return false;
        }
        for _ in 0..new_connections {
            // The Rust runtime ignores `SIGPIPE`, so a lost daemon is just a failed write.
            let Ok(mut stream) = UnixStream::connect(&self.socket) else {
                return false;
            };
            if stream.write_all(line.as_bytes()).is_ok() {
                *connection = Some(stream);
                return true;
            }
        }
        false
    }
}

/// JSON escapes every control character, so the only newline is the one that ends the line.
fn line(envelope: &Value) -> String {
    format!("{envelope}\n")
}

/// `None` when `data` is not a valid input frame.
pub fn forward_line(session: &str, display: DisplayId, data: &[u8]) -> Option<String> {
    InputFrame::decode(data)?;
    Some(line(&json!({
        "session": session,
        "display": display,
        "payloadB64": base64(data),
    })))
}

fn base64(data: &[u8]) -> String {
    autoreleasepool(|_| {
        NSData::with_bytes(data)
            .base64EncodedStringWithOptions(NSDataBase64EncodingOptions(0))
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::super::frame::build;
    use super::super::test_support::TempDir;
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn assert_carries(line: &str, session: &str, display: u32, payload: &[u8]) {
        let body = line.strip_suffix('\n').expect("a line");
        assert!(!body.contains(['\n', '\r']), "{body:?}");
        let envelope: Value = serde_json::from_str(body).unwrap();
        assert_eq!(envelope["session"], session);
        assert_eq!(envelope["display"], display);
        assert_eq!(envelope.get("payload"), None);
        assert_eq!(envelope["payloadB64"], base64(payload));
    }

    #[test]
    fn forward_line_carries_every_kind_of_frame() {
        let frames = [
            build::mouse_move(0x05, 0x8000, 0x4000, 101),
            build::button(true, 0x08, 0, 0x4000, 0xC000, 102),
            build::button(false, 0, 0, 0x6000, 0xC000, 104),
            build::wheel(0x02, 3, 0x8000, 0x4000, -12.5, 3.25),
            build::key(true, 0x09, true, "KeyA"),
            build::key(false, 0, false, "Enter"),
            build::text("hello 世界"),
            build::magnify(0, Some((0x8000, 0x4000)), 0.0),
        ];
        for frame in frames {
            let line = forward_line("s1", 1, &frame).unwrap();
            assert_carries(&line, "s1", 1, &frame);
        }
    }

    #[test]
    fn forward_line_rejects_what_is_not_a_frame() {
        let rejected: [&[u8]; 5] = [
            b"",
            &[0x09, 0x00],
            &[0x05, 0x00, 0x00, 0x04, 0x4B],
            br#"{"type":"key","action":"down","code":"KeyA"}"#,
            b"{\"type\":\"key\"}\n{\"session\":\"victim\",\"action\":\"release\"}",
        ];
        for data in rejected {
            assert_eq!(forward_line("s1", 1, data), None);
        }
    }

    #[test]
    fn forward_line_escapes_newlines() {
        let session = "s1\"\n{\"action\":\"release\"}";
        let payload = build::text("line1\nline2\rline3");
        let line = forward_line(session, 7, &payload).unwrap();
        assert_carries(&line, session, 7, &payload);
    }

    /// Closes the daemon's end and waits until the client can tell: a program that another test
    /// starts at that moment may have inherited the socket and keeps it open for a while.
    fn hang_up(stream: UnixStream, client: &PrivilegedInputClient) {
        let connection = client.connection.lock();
        let mut client = connection.as_ref().unwrap();
        // macOS refuses to set it once the other end is closed.
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        drop(stream);
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
    }

    /// Accepts one client on another thread and reads its first line. The connection stays open.
    fn accept_line(listener: UnixListener) -> mpsc::Receiver<(String, UnixStream, UnixListener)> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            tx.send((line, stream, listener)).unwrap();
        });
        rx
    }

    #[test]
    fn client_reconnects_after_the_daemon_restarts() {
        let dir = TempDir::new("client");
        let socket = dir.path().join("input.sock");
        let client = PrivilegedInputClient::new(socket.clone());
        let key = |code| build::key(true, 0, false, code);

        let first = accept_line(UnixListener::bind(&socket).unwrap());
        assert!(client.forward("s1", 1, &key("KeyA")));
        let (line, stream, listener) = first.recv_timeout(TIMEOUT).unwrap();
        assert_carries(&line, "s1", 1, &key("KeyA"));
        hang_up(stream, &client);
        drop(listener);
        fs::remove_file(&socket).unwrap();

        assert!(!client.forward("s1", 1, &key("KeyB")), "nobody listens");

        let second = accept_line(UnixListener::bind(&socket).unwrap());
        assert!(client.forward("s1", 1, &key("KeyC")));
        let (line, stream, listener) = second.recv_timeout(TIMEOUT).unwrap();
        assert_carries(&line, "s1", 1, &key("KeyC"));
        hang_up(stream, &client);

        let third = accept_line(listener);
        assert!(client.forward("s1", 1, &key("KeyD")), "retries at once");
        let (line, ..) = third.recv_timeout(TIMEOUT).unwrap();
        assert_carries(&line, "s1", 1, &key("KeyD"));
    }

    #[test]
    fn release_never_connects() {
        let dir = TempDir::new("release");
        let socket = dir.path().join("input.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let client = PrivilegedInputClient::new(socket);
        client.release("s1");
        assert!(listener.accept().is_err());

        assert!(client.forward("s1", 1, &build::key(true, 0, false, "KeyA")));
        client.release("s1");
        let (stream, _) = listener.accept().unwrap();
        stream.set_nonblocking(false).unwrap();
        let mut lines = BufReader::new(stream).lines();
        lines.next().unwrap().unwrap();
        let release: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(release, json!({"session": "s1", "action": "release"}));
    }
}
