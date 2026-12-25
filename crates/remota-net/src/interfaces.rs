//! This computer's IPv4 addresses, and the links that lead to it on the local network.

use std::cmp::Reverse;
use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::ptr;

use remota_core::direct::DirectNetworkConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectInterface {
    /// BSD name, such as `en0`.
    pub name: String,
    pub address: String,
    /// `LAN · 192.168.1.5`
    pub label: String,
}

#[derive(Default)]
struct Interfaces {
    active: Vec<DirectInterface>,
    link_local: Vec<DirectInterface>,
}

/// Interfaces another device could reach, most likely first.
pub fn interfaces() -> Vec<DirectInterface> {
    enumerate().active
}

/// The address of ours that a client should send media to.
pub fn resolve_host_ip(host_header: Option<&str>, client_ip: Option<&str>) -> Option<String> {
    let Interfaces { active, link_local } = enumerate();
    choose_host_ip(host_header, client_ip, &active, &link_local).map(str::to_owned)
}

/// The link that signs a device in when opened.
pub fn share_url(ip: &str, port: u16, token: &str) -> String {
    if DirectNetworkConfig::is_short_token(token) {
        format!("http://{ip}:{port}/t/{token}")
    } else {
        format!("http://{ip}:{port}/?token={token}")
    }
}

/// [`share_url`] in capitals where possible, which makes for a smaller QR code.
pub fn qr_url(ip: &str, port: u16, token: &str) -> String {
    if DirectNetworkConfig::is_short_token(token) {
        format!("HTTP://{ip}:{port}/T/{token}")
    } else {
        share_url(ip, port, token)
    }
}

pub fn base_url(ip: &str, port: u16) -> String {
    format!("http://{ip}:{port}")
}

pub fn is_link_local(ip: &str) -> bool {
    ip.starts_with("169.254.")
}

/// Loopback, link-local and the 198.18/15 range that proxies use for virtual interfaces.
pub fn is_excluded(ip: &str) -> bool {
    is_link_local(ip)
        || ["127.", "198.18.", "198.19."]
            .iter()
            .any(|prefix| ip.starts_with(prefix))
}

fn octets(ip: &str) -> Option<[u8; 4]> {
    let parts = ip
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok());
    parts.collect::<Option<Vec<u8>>>()?.try_into().ok()
}

fn strip_port(authority: &str) -> &str {
    if let Some(inner) = authority.strip_prefix('[') {
        return inner
            .split_once(']')
            .map_or(authority, |(address, _)| address);
    }
    authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
}

/// Turns `::ffff:1.2.3.4` into `1.2.3.4`.
fn normalize_mapped(raw: &str) -> &str {
    let value = raw.trim();
    let value = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value);
    match value.split_at_checked(7) {
        Some((prefix, tail))
            if prefix.eq_ignore_ascii_case("::ffff:") && octets(tail).is_some() =>
        {
            tail
        }
        _ => value,
    }
}

fn choose_host_ip<'a>(
    host_header: Option<&str>,
    client_ip: Option<&str>,
    active: &'a [DirectInterface],
    link_local: &'a [DirectInterface],
) -> Option<&'a str> {
    let find = |pool: &'a [DirectInterface], matches: &dyn Fn(&str) -> bool| {
        pool.iter()
            .map(|item| item.address.as_str())
            .find(|address| matches(address))
    };
    if let Some(host) = host_header.map(|header| normalize_mapped(strip_port(header))) {
        let named = find(active, &|address| address == host).or_else(|| {
            find(link_local, &|address| {
                address == host && is_link_local(host)
            })
        });
        if named.is_some() {
            return named;
        }
    }
    if let Some([a, b, c, _]) = client_ip.and_then(|ip| octets(normalize_mapped(ip))) {
        let pool = if (a, b) == (169, 254) {
            link_local
        } else {
            active
        };
        let near = find(pool, &|address| {
            address.starts_with(&format!("{a}.{b}.{c}."))
        })
        .or_else(|| find(pool, &|address| address.starts_with(&format!("{a}.{b}."))));
        if near.is_some() {
            return near;
        }
    }
    active.first().map(|item| item.address.as_str())
}

fn classify(ip: Ipv4Addr, name: &str) -> &str {
    let is_tunnel = ["utun", "wg", "zt"]
        .iter()
        .any(|prefix| name.starts_with(prefix));
    match ip.octets() {
        [100, 64..=127, ..] => "VPN",
        _ if is_tunnel => "VPN",
        [192, 168, ..] => "LAN",
        [10, ..] | [172, 16..=31, ..] if name.starts_with("en") => "LAN",
        [10, ..] | [172, 16..=31, ..] => "Private",
        _ => name,
    }
}

fn rank(item: &DirectInterface) -> u8 {
    match &item.label {
        label if label.starts_with("LAN") && item.name.starts_with("en") => 0,
        label if label.starts_with("LAN") => 1,
        label if label.starts_with("VPN") => 2,
        label if label.starts_with("Private") => 3,
        _ => 4,
    }
}

fn enumerate() -> Interfaces {
    arrange(running_ipv4())
}

fn arrange(found: Vec<(String, Ipv4Addr)>) -> Interfaces {
    let mut result = Interfaces::default();
    let mut seen = Vec::new();
    for (name, ip) in found {
        let address = ip.to_string();
        let pool = match address.as_str() {
            text if is_link_local(text) => &mut result.link_local,
            text if is_excluded(text) => continue,
            _ => &mut result.active,
        };
        if seen.contains(&ip) {
            continue;
        }
        seen.push(ip);
        let label = format!("{} · {address}", classify(ip, &name));
        pool.push(DirectInterface {
            name,
            address,
            label,
        });
    }
    let order = |item: &DirectInterface| (item.name.clone(), item.address.clone());
    result.active.sort_by_key(|item| (rank(item), order(item)));
    result
        .link_local
        .sort_by_key(|item| (Reverse(item.name.starts_with("en")), order(item)));
    result
}

/// Every IPv4 address of an interface that is up, running and not loopback.
fn running_ipv4() -> Vec<(String, Ipv4Addr)> {
    let mut list = ptr::null_mut();
    // SAFETY: `list` is a valid place for the result.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut next = list.cast_const();
    // SAFETY: the list and everything it points to stay valid until `freeifaddrs` below.
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        let flags = entry.ifa_flags as libc::c_int;
        let running = libc::IFF_UP | libc::IFF_RUNNING;
        // SAFETY: as above; the address may be null.
        let Some(address) = (unsafe { entry.ifa_addr.as_ref() }) else {
            continue;
        };
        if flags & running != running
            || flags & libc::IFF_LOOPBACK != 0
            || i32::from(address.sa_family) != libc::AF_INET
        {
            continue;
        }
        // SAFETY: an AF_INET address is a `sockaddr_in`; it is read without assuming alignment.
        let ipv4 = unsafe { entry.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned() };
        // SAFETY: the name is a NUL-terminated string owned by the list.
        let name = unsafe { CStr::from_ptr(entry.ifa_name) };
        let ip = Ipv4Addr::from(u32::from_be(ipv4.sin_addr.s_addr));
        found.push((name.to_string_lossy().into_owned(), ip));
    }
    // SAFETY: `list` came from `getifaddrs` and is not used again.
    unsafe { libc::freeifaddrs(list) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(name: &str, address: &str) -> DirectInterface {
        DirectInterface {
            name: name.into(),
            address: address.into(),
            label: format!("{name} · {address}"),
        }
    }

    #[test]
    fn links() {
        let ip = "192.168.100.100";
        assert_eq!(
            share_url(ip, 7444, "A3K9M7"),
            "http://192.168.100.100:7444/t/A3K9M7"
        );
        assert_eq!(
            qr_url(ip, 7444, "A3K9M7"),
            "HTTP://192.168.100.100:7444/T/A3K9M7"
        );
        assert_eq!(base_url(ip, 7444), "http://192.168.100.100:7444");
        let legacy = "0123456789abcdef0123456789abcdef";
        let long = format!("http://192.168.1.42:7444/?token={legacy}");
        assert_eq!(share_url("192.168.1.42", 7444, legacy), long);
        assert_eq!(qr_url("192.168.1.42", 7444, legacy), long);
    }

    #[test]
    fn excluded_addresses() {
        for ip in [
            "127.0.0.1",
            "169.254.10.20",
            "198.18.0.1",
            "198.18.0.2",
            "198.19.0.1",
            "198.19.255.254",
        ] {
            assert!(is_excluded(ip), "{ip}");
        }
        for ip in [
            "198.17.255.254",
            "198.20.0.1",
            "198.180.1.1",
            "192.168.1.42",
            "10.0.0.5",
            "172.16.0.5",
            "100.64.0.1",
        ] {
            assert!(!is_excluded(ip), "{ip}");
        }
    }

    #[test]
    fn host_ip_uses_link_local_only_for_link_local_clients() {
        let lan = [interface("en0", "192.168.1.20")];
        let local = [
            interface("en5", "169.254.10.20"),
            interface("en6", "169.254.88.5"),
        ];
        let none: [DirectInterface; 0] = [];
        let check = |host, client, active, link_local, expected| {
            assert_eq!(
                choose_host_ip(Some(host), Some(client), active, link_local),
                expected,
                "{host} from {client}"
            );
        };
        // A link-local Host header that is one of our addresses.
        check(
            "169.254.10.20:7444",
            "169.254.42.9",
            &lan,
            &local,
            Some("169.254.10.20"),
        );
        check(
            "[::ffff:169.254.10.20]:7444",
            "::ffff:169.254.42.9",
            &lan,
            &local,
            Some("169.254.10.20"),
        );
        check(
            "169.254.88.5:7444",
            "169.254.42.9",
            &lan,
            &local,
            Some("169.254.88.5"),
        );
        check(
            "169.254.10.20:7444",
            "169.254.42.9",
            &none,
            &local,
            Some("169.254.10.20"),
        );
        // A link-local client: the closest link-local interface, /24 before /16.
        check(
            "mac.local:7444",
            "169.254.88.99",
            &lan,
            &local,
            Some("169.254.88.5"),
        );
        check(
            "mac.local:7444",
            "::ffff:169.254.88.99",
            &lan,
            &local,
            Some("169.254.88.5"),
        );
        check(
            "mac.local:7444",
            "169.254.42.9",
            &lan,
            &local,
            Some("169.254.10.20"),
        );
        check(
            "mac.local:7444",
            "169.254.42.9",
            &none,
            &local,
            Some("169.254.10.20"),
        );
        // A link-local Host header that is not ours.
        check(
            "169.254.99.99:7444",
            "192.168.1.55",
            &lan,
            &local,
            Some("192.168.1.20"),
        );
        check("169.254.99.99:7444", "192.168.1.55", &none, &local, None);
        check(
            "169.254.10.20:7444",
            "192.168.1.55",
            &lan,
            &none,
            Some("192.168.1.20"),
        );
        // Other clients never get a link-local address.
        check(
            "192.168.1.20:7444",
            "192.168.1.55",
            &lan,
            &local,
            Some("192.168.1.20"),
        );
        check("mac.local:7444", "192.168.1.55", &none, &local, None);
    }

    #[test]
    fn malformed_addresses_fall_back_to_the_first_interface() {
        let lan = [
            interface("en0", "192.168.1.20"),
            interface("en1", "10.0.0.2"),
        ];
        for client in [
            "",
            "10.0.0",
            "10.0.0.256",
            "10.0.0.1.1",
            "::1",
            "::ffff:x",
            "ééééé",
        ] {
            assert_eq!(
                choose_host_ip(None, Some(client), &lan, &[]),
                Some("192.168.1.20")
            );
        }
        assert_eq!(
            choose_host_ip(None, Some("10.0.9.9"), &lan, &[]),
            Some("10.0.0.2")
        );
        assert_eq!(
            (strip_port("[::1"), strip_port("[::1]:80"), strip_port("h")),
            ("[::1", "::1", "h")
        );
    }

    #[test]
    fn lan_comes_first_and_duplicates_are_dropped() {
        let ip = |text: &str| text.parse::<Ipv4Addr>().unwrap();
        let found = [
            ("utun3", "100.100.1.1"),
            ("bridge0", "192.168.64.1"),
            ("en1", "10.0.0.5"),
            ("en0", "192.168.1.5"),
            ("en7", "169.254.2.2"),
            ("bridge1", "169.254.1.1"),
            ("feth0", "10.1.1.1"),
            ("en8", "8.8.8.8"),
            ("utun4", "198.18.0.1"),
            ("en9", "192.168.1.5"),
        ]
        .map(|(name, address)| (name.to_owned(), ip(address)));
        let Interfaces { active, link_local } = arrange(found.into());
        let labels: Vec<_> = active.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "LAN · 192.168.1.5",
                "LAN · 10.0.0.5",
                "LAN · 192.168.64.1",
                "VPN · 100.100.1.1",
                "Private · 10.1.1.1",
                "en8 · 8.8.8.8",
            ]
        );
        let names: Vec<_> = link_local.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["en7", "bridge1"]);
    }

    #[test]
    fn this_computers_interfaces_are_usable() {
        for item in interfaces() {
            assert!(item.address.parse::<Ipv4Addr>().is_ok() && !is_excluded(&item.address));
        }
    }
}
