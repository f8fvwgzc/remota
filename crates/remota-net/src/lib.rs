//! Remota's HTTP server, LAN ("Direct") access and Bonjour advertising.

mod auth;
mod bonjour;
mod connection;
mod files;
mod http;
pub mod interfaces;
mod listener;
mod server;
mod site;
mod target;
#[cfg(test)]
mod tests;
mod wake;
mod web;

pub use server::{ProxyVerifier, Server, ServerConfig};
