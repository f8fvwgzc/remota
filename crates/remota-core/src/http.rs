//! Request and response values passed between the HTTP server and the host controller.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{Map, Value};

/// An API request after the server has authenticated it and read its body.
#[derive(Debug, Clone, Default)]
pub struct HostRequest {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    /// Made by this user's own CLI or app over loopback, with the local key.
    pub local: bool,
    /// Arrived on the LAN / VPN listener rather than through Tailscale Serve.
    pub direct: bool,
    pub direct_token: Option<String>,
    pub client_ip: Option<String>,
    pub host_header: Option<String>,
    pub query: HashMap<String, String>,
}

/// A regular file streamed as a response body.
#[derive(Debug)]
pub struct FileBody {
    pub file: File,
    pub len: u64,
}

impl FileBody {
    /// Opens without blocking on FIFOs and refuses anything that is not a regular file.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(Self {
            file,
            len: meta.len(),
        })
    }
}

#[derive(Debug, Default)]
pub struct HostResponse {
    pub status: u16,
    /// Keys are lowercase.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    pub file: Option<FileBody>,
}

impl HostResponse {
    /// A response with the no-store and anti-framing headers every page and API answer carries.
    pub fn new(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        let headers = [
            ("content-type", content_type),
            ("cache-control", "no-store"),
            ("x-frame-options", "DENY"),
            ("x-content-type-options", "nosniff"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        Self {
            status,
            headers,
            body,
            file: None,
        }
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.insert(name.to_ascii_lowercase(), value.into());
        self
    }

    pub fn json(value: &Value) -> Self {
        Self::json_status(value, 200)
    }

    pub fn json_status(value: &Value, status: u16) -> Self {
        Self::new(status, "application/json", value.to_string().into_bytes())
    }

    pub fn error(message: &str, status: u16) -> Self {
        Self::error_with(message, status, None, false)
    }

    pub fn error_with(message: &str, status: u16, code: Option<&str>, auth_required: bool) -> Self {
        let mut fields = Map::new();
        fields.insert("error".into(), message.into());
        if let Some(code) = code {
            fields.insert("code".into(), code.into());
        }
        if auth_required {
            fields.insert("authRequired".into(), true.into());
        }
        Self::json_status(&Value::Object(fields), status)
    }
}

impl From<crate::PlatformError> for HostResponse {
    fn from(error: crate::PlatformError) -> Self {
        Self::error_with(&error.message, error.status, error.code, false)
    }
}

/// Answers API requests. Called concurrently from the server's connection threads.
pub trait HostHandler: Send + Sync {
    fn handle(&self, request: HostRequest) -> HostResponse;
}
