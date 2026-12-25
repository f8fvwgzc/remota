//! One client connection: reads requests, streams their bodies and writes the responses.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use remota_core::PlatformError;
use remota_core::http::{FileBody, HostResponse};

use crate::http::{self, BodyLength, FramingError, MALFORMED, RequestHead};
use crate::listener::Shared;

const READ_SIZE: usize = 65536;
const MAX_HEAD: usize = 32768;
const MAX_CHUNK_LINE: usize = 256;
const MAX_TRAILERS: usize = 8192;
const LINGER: Duration = Duration::from_secs(2);
const MAX_LINGER_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub enum BodyError {
    Framing(FramingError),
    TooLarge,
    Io(io::Error),
}

impl From<FramingError> for BodyError {
    fn from(error: FramingError) -> Self {
        Self::Framing(error)
    }
}

impl From<io::Error> for BodyError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<BodyError> for PlatformError {
    fn from(error: BodyError) -> Self {
        match error {
            BodyError::Framing(FramingError(status)) => {
                Self::new("Invalid HTTP request body.", status)
            }
            BodyError::TooLarge => Self::new("Request body too large.", 413),
            BodyError::Io(error) => error.into(),
        }
    }
}

/// How much of the current request's body is still to come.
#[derive(Default)]
struct BodyState {
    /// Bytes left in the body, or in the current chunk when `chunked`.
    remaining: u64,
    chunked: bool,
    complete: bool,
    failed: bool,
    expect_continue: bool,
}

/// Bytes received but not used yet. They survive from one request to the next.
#[derive(Default)]
struct ReadBuffer {
    data: Vec<u8>,
    start: usize,
}

impl ReadBuffer {
    fn unread(&self) -> &[u8] {
        &self.data[self.start..]
    }

    fn fill(&mut self, mut stream: &TcpStream) -> io::Result<usize> {
        let used = self.data.len();
        self.data.resize(used + READ_SIZE, 0);
        let result = loop {
            match stream.read(&mut self.data[used..]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                result => break result,
            }
        };
        self.data.truncate(used + result.as_ref().unwrap_or(&0));
        result
    }

    fn discard(&mut self, count: usize) {
        self.start += count;
        if self.start == self.data.len() {
            self.data.clear();
            self.start = 0;
        } else if self.start >= READ_SIZE {
            self.data.drain(..self.start);
            self.start = 0;
        }
    }

    fn take(&mut self, count: usize) -> Vec<u8> {
        if self.start == 0 && count == self.data.len() {
            return std::mem::take(&mut self.data);
        }
        let bytes = self.unread()[..count].to_vec();
        self.discard(count);
        bytes
    }
}

pub struct Connection {
    stream: Arc<TcpStream>,
    id: u64,
    peer: SocketAddr,
    server_port: u16,
    shared: Arc<Shared>,
    buffer: ReadBuffer,
    eof: bool,
    body: BodyState,
}

/// A parsed request whose body is still on the wire.
pub struct Request<'a> {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    /// Names are lowercase.
    pub headers: HashMap<String, String>,
    pub client_ip: String,
    pub client_port: u16,
    /// The port this connection was accepted on.
    pub server_port: u16,
    body: BodyLength,
    connection: &'a mut Connection,
}

impl fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.method, self.path)
    }
}

impl Request<'_> {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// `None` at the end of the body.
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, BodyError> {
        let chunk = self.connection.next_chunk();
        self.connection.body.failed |= chunk.is_err();
        chunk
    }

    pub fn read_body(&mut self, max: usize) -> Result<Vec<u8>, BodyError> {
        if matches!(self.body, BodyLength::Known(length) if length > max as u64) {
            return Err(BodyError::TooLarge);
        }
        let mut data = Vec::new();
        while let Some(chunk) = self.next_chunk()? {
            if chunk.len() > max - data.len() {
                return Err(BodyError::TooLarge);
            }
            data.extend(chunk);
        }
        Ok(data)
    }

    /// Call once the client has sent a valid code or cookie.
    pub fn mark_signed_in(&self) {
        self.connection.shared.mark_signed_in(self.connection.id);
    }

    /// Waits until `bytes` more may be transferred without hurting a live video session.
    pub fn pace(&self, bytes: usize) -> io::Result<()> {
        self.connection.shared.pace(bytes)
    }
}

impl Connection {
    pub fn new(
        stream: Arc<TcpStream>,
        id: u64,
        peer: SocketAddr,
        server_port: u16,
        shared: Arc<Shared>,
    ) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(shared.timeout))?;
        stream.set_write_timeout(Some(shared.timeout))?;
        Ok(Self {
            stream,
            id,
            peer,
            server_port,
            shared,
            buffer: ReadBuffer::default(),
            eof: false,
            body: BodyState::default(),
        })
    }

    /// Answers requests until the client leaves, an error makes the stream unusable, or the
    /// server stops.
    pub fn serve(mut self) {
        let shared = self.shared.clone();
        loop {
            let head = match self.read_head() {
                Ok(head) => head,
                Err(error) => return self.refuse(&error),
            };
            let is_head = head.method == "HEAD";
            let wants_close = head.wants_close();
            let mut response = (shared.handler)(&mut self.begin(head));
            let close = !self.body.complete || self.body.failed || wants_close;
            let sent = self.send(&mut response, is_head, close).is_ok();
            drop(response);
            if sent && !self.body.complete {
                self.linger();
            }
            if close || !sent {
                return;
            }
        }
    }

    fn begin(&mut self, head: RequestHead) -> Request<'_> {
        let (remaining, chunked) = match head.body {
            BodyLength::Known(length) => (length, false),
            BodyLength::Chunked => (0, true),
        };
        self.body = BodyState {
            remaining,
            chunked,
            complete: !chunked && remaining == 0,
            failed: false,
            expect_continue: head.expects_continue(),
        };
        Request {
            method: head.method,
            path: head.path,
            query: head.query,
            headers: head.headers,
            client_ip: self.peer.ip().to_string(),
            client_port: self.peer.port(),
            server_port: self.server_port,
            body: head.body,
            connection: self,
        }
    }

    /// Answers a request that could not be read, unless the client simply left.
    fn refuse(&mut self, error: &BodyError) {
        if self.eof && self.buffer.unread().is_empty() {
            return;
        }
        let status = match error {
            BodyError::Framing(FramingError(status)) => *status,
            _ => 400,
        };
        if self
            .send(
                &mut HostResponse::error("Invalid HTTP request.", status),
                false,
                true,
            )
            .is_ok()
        {
            self.linger();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Reading

    fn receive(&mut self) -> Result<(), BodyError> {
        if self.eof {
            return Err(MALFORMED.into());
        }
        match self.buffer.fill(&self.stream) {
            Ok(0) => {
                self.eof = true;
                if self.buffer.unread().is_empty() {
                    Err(MALFORMED.into())
                } else {
                    Ok(())
                }
            }
            Ok(_) => Ok(()),
            Err(error) => {
                // A timed-out client gets no answer, so make later writes fail as well.
                let _ = self.stream.shutdown(Shutdown::Both);
                Err(error.into())
            }
        }
    }

    /// Reads up to and including `delimiter`, and returns what came before it. Fails with
    /// `status` when that takes more than `limit` bytes.
    fn read_until(
        &mut self,
        delimiter: &[u8],
        limit: usize,
        status: u16,
    ) -> Result<Vec<u8>, BodyError> {
        let mut searched = 0;
        loop {
            let unread = self.buffer.unread();
            let found = unread[searched..]
                .windows(delimiter.len())
                .position(|w| w == delimiter);
            if let Some(end) = found.map(|offset| searched + offset) {
                if end + delimiter.len() > limit {
                    return Err(FramingError(status).into());
                }
                let block = unread[..end].to_vec();
                self.buffer.discard(end + delimiter.len());
                return Ok(block);
            }
            if unread.len() >= limit {
                return Err(FramingError(status).into());
            }
            searched = unread.len().saturating_sub(delimiter.len() - 1);
            self.receive()?;
        }
    }

    fn read_head(&mut self) -> Result<RequestHead, BodyError> {
        let block = self.read_until(b"\r\n\r\n", MAX_HEAD, 431)?;
        Ok(RequestHead::parse(&block)?)
    }

    fn read_line(&mut self, limit: usize) -> Result<Vec<u8>, BodyError> {
        self.read_until(b"\r\n", limit, 400)
    }

    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, BodyError> {
        if std::mem::take(&mut self.body.expect_continue) {
            (&*self.stream).write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        if self.body.complete {
            return Ok(None);
        }
        if self.body.chunked && self.body.remaining == 0 {
            self.body.remaining = http::parse_chunk_size(&self.read_line(MAX_CHUNK_LINE)?)?;
            if self.body.remaining == 0 {
                self.skip_trailers()?;
                self.body.complete = true;
                return Ok(None);
            }
        }
        while self.buffer.unread().is_empty() {
            self.receive()?;
        }
        let available = self.buffer.unread().len();
        let size = usize::try_from(self.body.remaining).map_or(available, |r| r.min(available));
        let data = self.buffer.take(size);
        self.body.remaining -= size as u64;
        if self.body.remaining == 0 {
            if self.body.chunked {
                self.end_chunk()?;
            } else {
                self.body.complete = true;
            }
        }
        Ok(Some(data))
    }

    fn end_chunk(&mut self) -> Result<(), BodyError> {
        while self.buffer.unread().len() < 2 {
            self.receive()?;
        }
        if self.buffer.take(2) == b"\r\n" {
            Ok(())
        } else {
            Err(MALFORMED.into())
        }
    }

    fn skip_trailers(&mut self) -> Result<(), BodyError> {
        let mut total = 0;
        loop {
            let trailer = self.read_line(MAX_TRAILERS)?;
            total += trailer.len() + 2;
            if total > MAX_TRAILERS {
                return Err(MALFORMED.into());
            }
            if trailer.is_empty() {
                return Ok(());
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Writing

    fn send(&self, response: &mut HostResponse, is_head: bool, close: bool) -> io::Result<()> {
        let mut out = http::response_head(response, close);
        if !is_head && response.file.is_none() {
            out.append(&mut response.body);
        }
        (&*self.stream).write_all(&out)?;
        match &mut response.file {
            Some(file) if !is_head => self.send_file(file),
            _ => Ok(()),
        }
    }

    fn send_file(&self, body: &mut FileBody) -> io::Result<()> {
        let mut block = vec![0; READ_SIZE];
        let mut remaining = body.len;
        while remaining > 0 {
            let wanted = usize::try_from(remaining).map_or(READ_SIZE, |r| r.min(READ_SIZE));
            let count = match body.file.read(&mut block[..wanted]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                // The file shrank, so the promised length can no longer be met.
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.shared.pace(count)?;
            (&*self.stream).write_all(&block[..count])?;
            remaining -= count as u64;
        }
        Ok(())
    }

    /// Ends our side and briefly drains what the client is still sending, so that closing does
    /// not reset the connection before the client has read the response (RFC 9112, section 9.6).
    fn linger(&mut self) {
        if self.stream.shutdown(Shutdown::Write).is_err() || self.eof {
            return;
        }
        let deadline = Instant::now() + LINGER;
        let mut block = vec![0; READ_SIZE];
        let mut drained = 0;
        while drained < MAX_LINGER_BYTES {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.stream.set_read_timeout(Some(left)).is_err() {
                return;
            }
            match (&*self.stream).read(&mut block) {
                Ok(count) if count > 0 => drained += count,
                _ => return,
            }
        }
    }
}
