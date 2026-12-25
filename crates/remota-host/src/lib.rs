//! The host controller behind the HTTP API, and the `remota` command line.
//!
//! Everything here is portable: the operating system is reached only through the traits in
//! [`remota_core::traits`] and the small seams [`direct::DirectAddresses`] and [`cli::CliPlatform`].

pub mod cli;
mod controller;
pub mod direct;
mod display_changes;
pub mod status_cache;
mod text;
pub mod troubleshoot;
pub mod updater;
mod wol;

#[cfg(test)]
mod fakes;

pub use controller::{ApplyDirect, DirectChange, HostController, HostServices, SystemStatus};
