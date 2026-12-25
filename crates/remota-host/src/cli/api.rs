//! One request at a time to the running app, over loopback HTTP.

use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use remota_core::brand;
use remota_core::settings::LocalKeyStore;
use serde_json::Value;

const MAX_HEAD: u64 = 64 * 1024;
const MAX_BODY: u64 = 16 * 1024 * 1024;

pub struct LocalApi<'a> {
    pub address: SocketAddr,
    pub key: &'a LocalKeyStore,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Response {
        status: u16,
        body: Vec<u8>,
    },
    /// Nothing listens on the port.
    NotRunning,
    Failed(String),
}

impl Reply {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Response { status: 200, .. })
    }

    /// The body, when it is a JSON object.
    pub fn json(&self) -> Option<Value> {
        let Self::Response { body, .. } = self else {
            return None;
        };
        serde_json::from_slice(body).ok().filter(Value::is_object)
    }

    pub fn ok_json(&self) -> Option<Value> {
        if self.is_ok() { self.json() } else { None }
    }
}

impl LocalApi<'_> {
    /// `timeout` is how long the app may stay silent.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Reply {
        let stream = match TcpStream::connect_timeout(&self.address, timeout) {
            Ok(stream) => stream,
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => return Reply::NotRunning,
            Err(error) => return failure(&error),
        };
        let head = self.request_head(method, path, body.is_some());
        exchange(stream, &head, body, timeout).unwrap_or_else(|error| failure(&error))
    }

    fn request_head(&self, method: &str, path: &str, is_json: bool) -> String {
        let address = self.address;
        let mut head =
            format!("{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
        if let Some(key) = self.key.read() {
            head += &format!("{}: {key}\r\n", brand::LOCAL_KEY_HEADER);
        }
        if method != "GET" {
            head += &format!("Origin: http://{address}\r\n");
        }
        if is_json {
            head += "Content-Type: application/json\r\n";
        }
        head
    }
}

fn exchange(
    mut stream: TcpStream,
    head: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> io::Result<Reply> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let body = body.map(Value::to_string).unwrap_or_default();
    stream.write_all(format!("{head}Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes())?;
    read_response(BufReader::new(stream))
}

fn read_response(mut stream: impl BufRead) -> io::Result<Reply> {
    let mut head = (&mut stream).take(MAX_HEAD);
    let status = parse_status(&read_line(&mut head)?).ok_or(ErrorKind::InvalidData)?;
    let mut length = None;
    loop {
        let line = read_line(&mut head)?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(
                value
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| ErrorKind::InvalidData)?,
            );
        }
    }
    if length.is_some_and(|length| length > MAX_BODY) {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut body = Vec::new();
    let read = stream
        .take(length.unwrap_or(MAX_BODY))
        .read_to_end(&mut body)?;
    if length.is_some_and(|length| length != read as u64) {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(Reply::Response { status, body })
}

/// One header line without its line break. A line cut short by the end of the stream is an error.
fn read_line(head: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    head.read_line(&mut line)?;
    let text = line.strip_suffix('\n').ok_or(ErrorKind::UnexpectedEof)?;
    Ok(text.strip_suffix('\r').unwrap_or(text).to_owned())
}

fn parse_status(line: &str) -> Option<u16> {
    line.strip_prefix("HTTP/1.")?
        .split(' ')
        .nth(1)?
        .parse()
        .ok()
}

fn failure(error: &io::Error) -> Reply {
    Reply::Failed(match error.kind() {
        // A socket timeout is reported as `WouldBlock` on Unix.
        ErrorKind::WouldBlock | ErrorKind::TimedOut => "The request timed out.".into(),
        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe => {
            "The network connection was lost.".into()
        }
        _ => "Could not reach local Remota host.".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> io::Result<Reply> {
        read_response(text.as_bytes())
    }

    #[test]
    fn responses_are_framed_by_length_or_by_the_end() {
        let reply = |status, body: &str| Reply::Response {
            status,
            body: body.into(),
        };
        let framed = "HTTP/1.1 200 OK\r\nX: y\r\ncontent-length: 2\r\n\r\n{}extra";
        assert_eq!(read(framed).unwrap(), reply(200, "{}"));
        assert_eq!(
            read("HTTP/1.1 404 Not Found\r\n\r\nabc").unwrap(),
            reply(404, "abc")
        );
        assert_eq!(read("HTTP/1.0 204\n\n").unwrap(), reply(204, ""));
    }

    #[test]
    fn broken_responses_are_errors() {
        for (text, kind) in [
            ("", ErrorKind::UnexpectedEof),
            ("HTTP/1.1 200 OK\r\nX: y", ErrorKind::UnexpectedEof),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc",
                ErrorKind::UnexpectedEof,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: many\r\n\r\n",
                ErrorKind::InvalidData,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n",
                ErrorKind::InvalidData,
            ),
            ("SSH-2.0-OpenSSH\r\n\r\n", ErrorKind::InvalidData),
            ("HTTP/1.1 abc\r\n\r\n", ErrorKind::InvalidData),
        ] {
            assert_eq!(read(text).unwrap_err().kind(), kind, "{text:?}");
        }
        let endless = format!("HTTP/1.1 200 OK\r\n{}", "X: y\r\n".repeat(20_000));
        assert_eq!(read(&endless).unwrap_err().kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn only_objects_count_as_json() {
        let reply = |body: &str| Reply::Response {
            status: 200,
            body: body.into(),
        };
        assert!(reply("{\"a\":1}").ok_json().is_some());
        assert!(reply("[1]").ok_json().is_none());
        assert!(reply("nope").ok_json().is_none());
        assert!(
            Reply::Response {
                status: 500,
                body: "{}".into()
            }
            .ok_json()
            .is_none()
        );
        assert!(Reply::NotRunning.json().is_none());
    }
}
