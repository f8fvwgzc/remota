//! The hub window: status, sharing cards, peers and permissions.

pub mod alert;
mod components;
mod controls;
mod footer;
mod host;
mod hub;
mod hub_view;
pub mod lang;
mod model;
mod port_editor;
pub mod qr;
#[doc(hidden)]
pub mod screen;
mod share_cards;
mod state;
mod strings;
mod theme;
mod troubleshoot;

#[cfg(test)]
extern crate self as remota_ui;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

pub use host::*;
pub use hub::Hub;
pub use lang::t;
pub use troubleshoot::{RECONNECTING_ERROR, STARTUP_ERROR, TUN_REQUIRED_ERROR};
