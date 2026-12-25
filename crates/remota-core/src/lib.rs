//! Types, traits and small shared services every other Remota crate builds on.
//!
//! Platform crates implement the traits in [`traits`]; the portable crates only ever see the
//! traits, so a Linux or Windows host can be added without touching them.

pub mod brand;
pub mod clock;
pub mod control_frame;
pub mod direct;
pub mod error;
pub mod http;
pub mod json;
pub mod pacer;
pub mod peers;
pub mod settings;
pub mod traits;

pub use error::{PlatformError, Result};
