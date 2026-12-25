//! Addresses and links for LAN / VPN ("Direct") mode.

use std::net::Ipv4Addr;

use remota_core::direct::DirectNetworkConfig;

/// One IPv4 address of this computer that other devices may reach it at.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirectInterface {
    pub name: String,
    pub address: String,
    /// Such as `LAN · 192.168.1.10`.
    pub label: String,
}

/// This computer's own addresses. Asked again for every request, because they change.
pub trait DirectAddresses: Send + Sync {
    /// Best address first; loopback and link-local addresses are left out.
    fn interfaces(&self) -> Vec<DirectInterface>;
    /// The address a viewer should be sent media from: the one it already connected to, else one
    /// on its own network.
    fn resolve_host_ip(&self, host_header: Option<&str>, client_ip: Option<&str>)
    -> Option<String>;
}

pub fn base_url(ip: &str, port: u16) -> String {
    format!("http://{ip}:{port}")
}

/// A link that signs the viewer in with the access code.
pub fn share_url(ip: &str, port: u16, token: &str) -> String {
    if DirectNetworkConfig::is_short_token(token) {
        format!("http://{ip}:{port}/t/{token}")
    } else {
        format!("http://{ip}:{port}/?token={token}")
    }
}

/// The share link in upper case where possible, which makes a smaller QR code.
pub fn qr_url(ip: &str, port: u16, token: &str) -> String {
    if DirectNetworkConfig::is_short_token(token) {
        format!("HTTP://{ip}:{port}/T/{token}")
    } else {
        share_url(ip, port, token)
    }
}

/// Strips brackets and the `::ffff:` prefix of an IPv4 address that arrived over IPv6.
fn normalize_mapped_ipv4(raw: &str) -> &str {
    let value = raw.trim();
    let value = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value);
    match value.split_at_checked(7) {
        Some((prefix, tail))
            if prefix.eq_ignore_ascii_case("::ffff:") && tail.parse::<Ipv4Addr>().is_ok() =>
        {
            tail
        }
        _ => value,
    }
}

/// One spelling per client address, so a session's owner is recognised however it connects.
pub fn normalize_client_ip(raw: &str) -> Option<String> {
    let normalized = normalize_mapped_ipv4(raw).to_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_depend_on_the_kind_of_token() {
        assert_eq!(base_url("10.0.0.2", 7444), "http://10.0.0.2:7444");
        assert_eq!(
            share_url("10.0.0.2", 7444, "A3K9M7"),
            "http://10.0.0.2:7444/t/A3K9M7"
        );
        assert_eq!(
            qr_url("10.0.0.2", 7444, "A3K9M7"),
            "HTTP://10.0.0.2:7444/T/A3K9M7"
        );
        assert_eq!(
            share_url("10.0.0.2", 7444, "long-token"),
            "http://10.0.0.2:7444/?token=long-token"
        );
        assert_eq!(
            qr_url("10.0.0.2", 7444, "long-token"),
            "http://10.0.0.2:7444/?token=long-token"
        );
    }

    #[test]
    fn client_addresses_have_one_spelling() {
        for (raw, expected) in [
            ("203.0.113.5", "203.0.113.5"),
            ("::ffff:203.0.113.5", "203.0.113.5"),
            (" [::FFFF:203.0.113.5] ", "203.0.113.5"),
            ("[FD7A::1]", "fd7a::1"),
            ("::ffff:not.an.ip.addr", "::ffff:not.an.ip.addr"),
            ("::ffff:999.0.0.1", "::ffff:999.0.0.1"),
            ("::fff€", "::fff€"),
        ] {
            assert_eq!(normalize_client_ip(raw).as_deref(), Some(expected), "{raw}");
        }
        assert_eq!(normalize_client_ip("  "), None);
    }
}
