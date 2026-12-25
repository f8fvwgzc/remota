//! Reading Wake-on-LAN targets. Sending and relaying the packets belongs to `TailnetHost`.

use std::net::Ipv4Addr;

pub const INVALID_MAC: &str = "Invalid MAC address. Expected XX:XX:XX:XX:XX:XX.";

/// `XX:XX:XX:XX:XX:XX` in upper case. The all-zero and broadcast addresses are refused.
pub fn normalize_mac(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let well_formed = bytes.len() == 17
        && bytes.iter().enumerate().all(|(i, b)| {
            if i % 3 == 2 {
                *b == b':'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    let mac = well_formed.then(|| raw.to_ascii_uppercase())?;
    (mac != "00:00:00:00:00:00" && mac != "FF:FF:FF:FF:FF:FF").then_some(mac)
}

pub fn is_valid_broadcast(ip: &str) -> bool {
    ip.parse::<Ipv4Addr>()
        .is_ok_and(|ip| !ip.is_unspecified() && !ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macs_are_strict() {
        assert_eq!(
            normalize_mac("aa:bb:cc:dd:ee:01").as_deref(),
            Some("AA:BB:CC:DD:EE:01")
        );
        for bad in [
            "AA-BB-CC-DD-EE-01",
            "AABBCCDDEE01",
            "AA:BB:CC:DD:EE",
            "AA:BB:CC:DD:EE:0G",
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "AA:BB:CC:DD:EE:é",
            "",
        ] {
            assert_eq!(normalize_mac(bad), None, "{bad}");
        }
    }

    #[test]
    fn broadcast_addresses_are_checked() {
        for good in ["192.168.1.255", "255.255.255.255", "10.0.0.1"] {
            assert!(is_valid_broadcast(good), "{good}");
        }
        for bad in [
            "0.0.0.0",
            "127.0.0.1",
            "192.168.1",
            "192.168.001.255",
            "::1",
            "",
            "host",
        ] {
            assert!(!is_valid_broadcast(bad), "{bad}");
        }
    }
}
