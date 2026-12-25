//! A separate HTTP client: only sockets and HTTP/1.1 wire bytes.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpStream};
use std::os::fd::AsRawFd;
use std::time::Duration;

use serde_json::Value;

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }

    pub fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or_default().to_owned()
    }

    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub struct Client {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl Client {
    pub fn try_connect(port: u16) -> io::Result<Self> {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
        let timeout = Some(Duration::from_secs(10));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        Ok(Self {
            stream,
            buffer: Vec::new(),
        })
    }

    pub fn connect(port: u16) -> Self {
        Self::try_connect(port).unwrap()
    }

    pub fn write(&mut self, data: impl AsRef<[u8]>) {
        self.stream.write_all(data.as_ref()).unwrap();
    }

    pub fn write_chunk(&mut self, data: &[u8]) {
        self.write(format!("{:x}\r\n", data.len()));
        self.write(data);
        self.write("\r\n");
    }

    pub fn finish_writing(&self) {
        self.stream.shutdown(Shutdown::Write).unwrap();
    }

    /// Closes with a TCP reset instead of an orderly end.
    pub fn reset(self) {
        let option = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the descriptor is open, and the option is valid for the size given.
        let result = unsafe {
            libc::setsockopt(
                self.stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const option).cast(),
                size_of_val(&option) as libc::socklen_t,
            )
        };
        assert_eq!(result, 0);
    }

    pub fn is_readable_within(&mut self, wait: Duration) -> bool {
        let previous = self.stream.read_timeout().unwrap();
        self.stream.set_read_timeout(Some(wait)).unwrap();
        let received = self.receive();
        self.stream.set_read_timeout(previous).unwrap();
        received.is_ok()
    }

    fn receive(&mut self) -> io::Result<()> {
        let mut bytes = [0; 65536];
        match self.stream.read(&mut bytes)? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            count => {
                self.buffer.extend(&bytes[..count]);
                Ok(())
            }
        }
    }

    fn take(&mut self, count: usize) -> io::Result<Vec<u8>> {
        while self.buffer.len() < count {
            self.receive()?;
        }
        Ok(self.buffer.drain(..count).collect())
    }

    fn line(&mut self) -> io::Result<String> {
        loop {
            if let Some(end) = self.buffer.windows(2).position(|pair| pair == b"\r\n") {
                let line = self.take(end + 2)?;
                return String::from_utf8(line[..end].to_vec()).map_err(|_| invalid("line"));
            }
            self.receive()?;
        }
    }

    pub fn try_response(&mut self, is_head: bool) -> io::Result<Reply> {
        let status_line = self.line()?;
        let status = status_line
            .strip_prefix("HTTP/1.1 ")
            .and_then(|rest| rest.get(..3));
        let status = status
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| invalid(&status_line))?;
        let mut headers = HashMap::new();
        loop {
            let line = self.line()?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(": ").ok_or_else(|| invalid(&line))?;
            headers.insert(name.to_lowercase(), value.to_owned());
        }
        let body = if is_head || status < 200 {
            Vec::new()
        } else {
            let length = headers.get("content-length").and_then(|v| v.parse().ok());
            self.take(length.ok_or_else(|| invalid("no content-length"))?)?
        };
        Ok(Reply {
            status,
            headers,
            body,
        })
    }

    pub fn response(&mut self) -> Reply {
        self.try_response(false).unwrap()
    }
}

/// One request on a connection of its own.
pub struct Call {
    port: u16,
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Call {
    pub fn new(port: u16, method: &str, path: &str) -> Self {
        Self {
            port,
            method: method.into(),
            path: path.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
        .header("Host", &format!("127.0.0.1:{port}"))
        .header("Content-Length", "0")
    }

    pub fn without(mut self, name: &str) -> Self {
        self.headers
            .retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        self
    }

    /// Adds a header, replacing one of the same name.
    pub fn header(self, name: &str, value: &str) -> Self {
        let mut call = self.without(name);
        call.headers.push((name.into(), value.into()));
        call
    }

    pub fn body(self, body: impl Into<Vec<u8>>) -> Self {
        let body = body.into();
        let mut call = self.header("Content-Length", &body.len().to_string());
        call.body = body;
        call
    }

    pub fn send(self) -> Reply {
        let mut client = Client::connect(self.port);
        let headers: String = self
            .headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        client.write(format!(
            "{} {} HTTP/1.1\r\n{headers}\r\n",
            self.method, self.path
        ));
        client.write(&self.body);
        client.try_response(self.method == "HEAD").unwrap()
    }
}
