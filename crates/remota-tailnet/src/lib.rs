//! Tailscale and local network access: publishing this host on the tailnet, recognising Tailscale's
//! proxy, finding other Remota hosts, waking sleeping ones, and drawing QR codes for joining.

mod access;
mod cli;
mod code_signature;
mod discovery;
mod names;
mod node;
mod peer_cache;
mod peer_http;
mod process;
mod proxy_peer;
pub mod qr;
mod recovery;
mod service;
mod sockets;
#[cfg(test)]
mod testing;
mod wake;
mod wol;

pub use access::AccessError;
pub use cli::{CommandRunner, DEFAULT_CANDIDATES, SystemRunner, TailscaleCli};
pub use discovery::{OnPartial, RecentPeers};
pub use names::{compare_names, parse_rfc3339, peer_display_name};
pub use node::{active_network_path, network_path, node_url};
pub use peer_http::{Curl, PeerRequest, PeerResponse, PeerTransport, Post};
pub use process::CommandOutput;
pub use proxy_peer::is_trusted_loopback_proxy;
pub use recovery::{RecoveryController, RecoveryTiming};
pub use service::{Tailnet, TailnetEvents};
pub use wol::{LanAccess, SystemLan, is_valid_broadcast, normalize_mac};
