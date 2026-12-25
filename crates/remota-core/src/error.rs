use std::fmt;

pub type Result<T, E = PlatformError> = std::result::Result<T, E>;

/// An error that already knows the HTTP status (and optional machine-readable code) it maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformError {
    pub message: String,
    pub status: u16,
    pub code: Option<&'static str>,
}

impl PlatformError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self {
            message: message.into(),
            status,
            code: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(message, 500)
    }

    /// Raised when this host is itself being controlled by the device asking to be controlled.
    pub fn reverse_control_active() -> Self {
        Self {
            message: "Another device is already controlling this host.".into(),
            status: 409,
            code: Some("reverse-control"),
        }
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PlatformError {}

impl From<std::io::Error> for PlatformError {
    fn from(error: std::io::Error) -> Self {
        Self::internal(error.to_string())
    }
}
