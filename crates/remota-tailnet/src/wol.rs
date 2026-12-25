//! Wake-on-LAN packets, IPv4 subnets and this machine's LAN interfaces.

use std::ffi::CStr;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::ptr;

use remota_core::json::{self as object, Object};
use remota_core::peers::LanInterface;
use remota_core::{PlatformError, Result};
use serde_json::Value;

use crate::names::insertion_sort_by;
use crate::process::error_text;

const WOL_PORT: u16 = 9;
const LIMITED_BROADCAST: &str = "255.255.255.255";

// ---------------------------------------------------------------------------------------------
// MAC addresses and the magic packet

/// Accepts only `XX:XX:XX:XX:XX:XX`, and neither the all-zero nor the broadcast address.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let bytes: &[u8; 17] = text.as_bytes().try_into().ok()?;
    let mut mac = [0u8; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        if i > 0 && bytes[i * 3 - 1] != b':' {
            return None;
        }
        let nibble = |at: usize| char::from(bytes[at]).to_digit(16);
        *byte = (nibble(i * 3)? * 16 + nibble(i * 3 + 1)?) as u8;
    }
    is_real_mac(&mac).then_some(mac)
}

fn is_real_mac(mac: &[u8; 6]) -> bool {
    *mac != [0x00; 6] && *mac != [0xFF; 6]
}

fn format_mac(mac: &[u8; 6]) -> String {
    mac.map(|b| format!("{b:02X}")).join(":")
}

pub fn normalize_mac(text: &str) -> Option<String> {
    parse_mac(text).map(|mac| format_mac(&mac))
}

pub(crate) fn invalid_mac() -> PlatformError {
    PlatformError::new("Invalid MAC address. Expected XX:XX:XX:XX:XX:XX.", 400)
}

/// Six `FF` bytes, then the address sixteen times.
fn magic_packet(mac: &str) -> Option<Vec<u8>> {
    Some([[0xFF; 6].as_slice(), &parse_mac(mac)?.repeat(16)].concat())
}

// ---------------------------------------------------------------------------------------------
// Addresses and subnets

fn parse_ipv4(text: &str) -> Option<u32> {
    text.parse::<Ipv4Addr>().ok().map(u32::from)
}

fn format_ipv4(address: u32) -> String {
    Ipv4Addr::from(address).to_string()
}

pub fn is_valid_broadcast(address: &str) -> bool {
    parse_ipv4(address).is_some_and(|a| a != 0 && a >> 24 != 127)
}

fn is_allowed_broadcast(address: &str, lans: &[LanInterface]) -> bool {
    is_valid_broadcast(address)
        && (address == LIMITED_BROADCAST || lans.iter().any(|lan| lan.broadcast == address))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Subnet {
    network: u32,
    prefix: u32,
}

impl Subnet {
    fn mask(prefix: u32) -> Option<u32> {
        (1..=30)
            .contains(&prefix)
            .then(|| u32::MAX << (32 - prefix))
    }

    fn of(address: u32, mask: u32) -> Option<Self> {
        let prefix = mask.count_ones();
        (Self::mask(prefix)? == mask).then_some(Self {
            network: address & mask,
            prefix,
        })
    }

    fn parse(cidr: &str) -> Option<Self> {
        let (address, prefix) = cidr.split_once('/')?;
        let prefix = prefix.parse().ok()?;
        Some(Self {
            network: parse_ipv4(address)? & Self::mask(prefix)?,
            prefix,
        })
    }

    fn broadcast(self) -> u32 {
        self.network | (u32::MAX >> self.prefix)
    }

    fn contains(self, address: &str) -> bool {
        parse_ipv4(address).is_some_and(|a| a & !(u32::MAX >> self.prefix) == self.network)
    }

    fn cidr(self) -> String {
        format!("{}/{}", format_ipv4(self.network), self.prefix)
    }
}

/// One of `interfaces` is on the LAN that `target` was last seen on.
pub fn shares_subnet(interfaces: &[LanInterface], target: &LanInterface) -> bool {
    let target_subnet = Subnet::parse(&target.subnet);
    interfaces.iter().any(|lan| {
        let subnet = Subnet::parse(&lan.subnet);
        let same_subnet =
            target_subnet.is_some_and(|target| subnet == Some(target) || target.contains(&lan.ip));
        same_subnet || subnet.is_some_and(|subnet| subnet.contains(&target.ip))
    })
}

/// Reads an interface another host sent or the settings remembered; `None` if anything is off.
pub fn parse_lan_interface(row: &Object) -> Option<LanInterface> {
    let text = |key| object::string(row, key).unwrap_or_default().to_owned();
    let lan = LanInterface {
        name: text("name"),
        mac: normalize_mac(object::string(row, "mac")?)?,
        ip: text("ip"),
        broadcast: text("broadcast"),
        subnet: text("subnet"),
    };
    let valid = parse_ipv4(&lan.ip).is_some()
        && is_valid_broadcast(&lan.broadcast)
        && (lan.subnet.is_empty() || Subnet::parse(&lan.subnet).is_some());
    valid.then_some(lan)
}

/// The valid rows of a list; a list holding anything but objects counts as empty.
pub(crate) fn parse_lan_list(list: Option<&Value>) -> Vec<LanInterface> {
    let rows = list
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(Value::as_object);
    let rows = rows.collect::<Option<Vec<_>>>().unwrap_or_default();
    rows.into_iter().filter_map(parse_lan_interface).collect()
}

// ---------------------------------------------------------------------------------------------
// This machine's interfaces

/// Reads the LAN and sends to it. Tests replace it, so they never broadcast.
pub trait LanAccess: Send + Sync {
    fn interfaces(&self) -> Vec<LanInterface>;
    /// Sends one UDP packet to the discard port of each address.
    fn broadcast(&self, packet: &[u8], targets: &[Ipv4Addr]) -> Result<()>;
}

pub struct SystemLan;

impl LanAccess for SystemLan {
    fn interfaces(&self) -> Vec<LanInterface> {
        lan_interfaces(&read_addresses())
    }

    fn broadcast(&self, packet: &[u8], targets: &[Ipv4Addr]) -> Result<()> {
        let failed = |what: &str, error: &io::Error| {
            PlatformError::internal(format!("Could not {what}: {}", error_text(error)))
        };
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .map_err(|e| failed("create UDP socket", &e))?;
        socket
            .set_broadcast(true)
            .map_err(|e| failed("enable UDP broadcast", &e))?;
        let mut sent = false;
        let mut last_error = None;
        for target in targets {
            match socket.send_to(packet, (*target, WOL_PORT)) {
                Ok(count) if count == packet.len() => sent = true,
                Ok(_) => {}
                Err(error) => last_error = Some(error),
            }
        }
        match last_error {
            _ if sent => Ok(()),
            Some(error) => Err(failed("send Wake-on-LAN packet", &error)),
            None => Err(PlatformError::internal(
                "Could not send Wake-on-LAN packet: UDP send failed",
            )),
        }
    }
}

/// Broadcasts to `broadcast` if given, else to every LAN, and always to 255.255.255.255.
///
/// `broadcast` must belong to one of our LANs, so a caller cannot aim packets anywhere else.
pub(crate) fn send_magic_packet(
    lan: &dyn LanAccess,
    mac: &str,
    broadcast: Option<&str>,
) -> Result<()> {
    let packet = magic_packet(mac).ok_or_else(invalid_mac)?;
    let lans = lan.interfaces();
    let mut targets: Vec<&str> = match broadcast.filter(|b| !b.is_empty()) {
        Some(broadcast) if !is_allowed_broadcast(broadcast, &lans) => {
            return Err(PlatformError::new(
                "Broadcast address must match a local LAN broadcast address or 255.255.255.255.",
                400,
            ));
        }
        Some(broadcast) => vec![broadcast],
        None => lans.iter().map(|lan| lan.broadcast.as_str()).collect(),
    };
    targets.push(LIMITED_BROADCAST);
    let mut addresses = vec![];
    for address in targets.into_iter().filter_map(|target| target.parse().ok()) {
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    lan.broadcast(&packet, &addresses)
}

#[derive(Debug, Clone)]
enum Address {
    Mac([u8; 6]),
    Ipv4 { address: u32, mask: u32 },
}

#[derive(Debug, Clone)]
struct InterfaceAddress {
    name: String,
    flags: i32,
    address: Address,
}

/// Loopback, tunnels, bridges and Apple's peer-to-peer links never lead to a sleeping computer.
const EXCLUDED_PREFIXES: [&str; 17] = [
    "lo", "utun", "awdl", "llw", "anpi", "bridge", "wg", "zt", "tun", "tap", "gif", "stf", "ipsec",
    "ppp", "feth", "vmenet", "ap",
];

/// Ethernet and Wi-Fi first, private addresses before public ones.
fn lan_interfaces(all: &[InterfaceAddress]) -> Vec<LanInterface> {
    let usable = |i: &&InterfaceAddress| {
        !EXCLUDED_PREFIXES
            .iter()
            .any(|prefix| i.name.starts_with(prefix))
    };
    let mac_of = |name: &str| {
        all.iter()
            .rev()
            .filter(usable)
            .filter(|i| i.name == name)
            .find_map(|i| match i.address {
                Address::Mac(mac) if is_real_mac(&mac) && mac[0] & 1 == 0 => Some(format_mac(&mac)),
                _ => None,
            })
    };
    let mut ranked: Vec<(i32, LanInterface)> = vec![];
    for interface in all.iter().filter(usable) {
        let up = libc::IFF_UP | libc::IFF_RUNNING;
        let excluded = libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT;
        if interface.flags & (up | excluded) != up {
            continue;
        }
        let Address::Ipv4 { address, mask } = interface.address else {
            continue;
        };
        let (Some(mac), Some(subnet)) = (mac_of(&interface.name), Subnet::of(address, mask)) else {
            continue;
        };
        let ip = format_ipv4(address);
        if !is_lan_address(address)
            || ranked
                .iter()
                .any(|(_, seen)| seen.mac == mac && seen.ip == ip)
        {
            continue;
        }
        let rank = if interface.name.starts_with("en") {
            0
        } else {
            2
        };
        let rank = rank + i32::from(!Ipv4Addr::from(address).is_private());
        let (broadcast, subnet) = (format_ipv4(subnet.broadcast()), subnet.cidr());
        ranked.push((
            rank,
            LanInterface {
                name: interface.name.clone(),
                mac,
                ip,
                broadcast,
                subnet,
            },
        ));
    }
    insertion_sort_by(&mut ranked, |(a_rank, a), (b_rank, b)| {
        (a_rank, &a.name, &a.ip) < (b_rank, &b.name, &b.ip)
    });
    ranked.into_iter().map(|(_, lan)| lan).collect()
}

/// Not "this network", loopback, link-local, carrier-grade NAT (Tailscale) or benchmarking.
fn is_lan_address(address: u32) -> bool {
    !matches!(
        address.to_be_bytes(),
        [0 | 127, ..] | [169, 254, ..] | [100, 64..=127, ..] | [198, 18 | 19, ..]
    )
}

fn read_addresses() -> Vec<InterfaceAddress> {
    let mut first: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `first` is a live local that receives the head of the list.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return vec![];
    }
    let mut addresses = vec![];
    let mut next = first;
    // SAFETY: `next` walks the list getifaddrs built, which stays allocated until freeifaddrs.
    while let Some(entry) = unsafe { next.as_ref() } {
        next = entry.ifa_next;
        // SAFETY: `entry` is a valid list node.
        if let Some(address) = unsafe { read_address(entry) } {
            // SAFETY: getifaddrs names every entry with a NUL-terminated string.
            let name = unsafe { CStr::from_ptr(entry.ifa_name) }
                .to_string_lossy()
                .into_owned();
            addresses.push(InterfaceAddress {
                name,
                flags: entry.ifa_flags as i32,
                address,
            });
        }
    }
    // SAFETY: `first` came from getifaddrs and is freed once; nothing borrowed from it is kept.
    unsafe { libc::freeifaddrs(first) };
    addresses
}

/// Reads a link-level or IPv4 socket address, the latter with its mask.
///
/// # Safety
/// `entry` must come from `getifaddrs` and not have been freed.
unsafe fn read_address(entry: &libc::ifaddrs) -> Option<Address> {
    // SAFETY: both are null or socket addresses that live as long as `entry`.
    let (address, mask) = unsafe {
        (
            copy_address(entry.ifa_addr)?,
            copy_address(entry.ifa_netmask),
        )
    };
    match i32::from(address[1]) {
        libc::AF_LINK => parse_link_address(&address).map(Address::Mac),
        libc::AF_INET => {
            let mask = mask.filter(|mask| i32::from(mask[1]) == libc::AF_INET)?;
            Some(Address::Ipv4 {
                address: parse_inet_address(&address),
                mask: parse_inet_address(&mask),
            })
        }
        _ => None,
    }
}

/// The bytes of a socket address, which start with its length and family.
type RawAddress = [u8; size_of::<libc::sockaddr_dl>()];

/// # Safety
/// `address` must be null or point to a live socket address.
unsafe fn copy_address(address: *const libc::sockaddr) -> Option<RawAddress> {
    if address.is_null() {
        return None;
    }
    let address = address.cast::<u8>();
    let mut copy = RawAddress::default();
    // SAFETY: the first byte says how many follow; netmasks may be stored shortened, without their
    // trailing zeros. The copy never exceeds that length or the destination.
    unsafe {
        ptr::copy_nonoverlapping(
            address,
            copy.as_mut_ptr(),
            usize::from(*address).min(copy.len()),
        )
    };
    Some(copy)
}

/// `sockaddr_in`: length, family, port (2 bytes), address.
fn parse_inet_address(raw: &RawAddress) -> u32 {
    u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]])
}

/// `sockaddr_dl`: length, family, index (2 bytes), type, then the lengths of the name, the address
/// and the selector, and the name followed by the address.
fn parse_link_address(raw: &RawAddress) -> Option<[u8; 6]> {
    let (name_len, address_len) = (usize::from(raw[5]), raw[6]);
    let address = raw[8..].get(name_len..)?.first_chunk()?;
    (address_len == 6).then_some(*address)
}

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;

    use super::*;

    pub(super) fn lan(mac: &str, ip: &str, broadcast: &str, subnet: &str) -> LanInterface {
        LanInterface {
            name: "en0".into(),
            mac: mac.into(),
            ip: ip.into(),
            broadcast: broadcast.into(),
            subnet: subnet.into(),
        }
    }

    #[test]
    fn magic_packet_is_102_bytes() {
        let packet = magic_packet("aa:bb:cc:11:22:33").unwrap();
        assert_eq!(packet.len(), 102);
        assert_eq!(packet[..6], [0xFF; 6]);
        let (macs, rest) = packet[6..].as_chunks::<6>();
        assert!(rest.is_empty() && macs.len() == 16);
        assert!(
            macs.iter()
                .all(|mac| *mac == [0xAA, 0xBB, 0xCC, 0x11, 0x22, 0x33])
        );
        assert_eq!(magic_packet("invalid"), None);
    }

    #[test]
    fn mac_parsing_is_strict() {
        assert_eq!(
            normalize_mac("00:11:22:aa:bb:cc").as_deref(),
            Some("00:11:22:AA:BB:CC")
        );
        assert_eq!(
            parse_mac("DE:AD:BE:EF:01:23"),
            Some([0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x23])
        );
        for bad in [
            "AA-BB-CC-DD-EE-FF",
            "AABBCCDDEEFF",
            "AA:BB:CC:DD:EE",
            "AA:BB:CC:DD:EE:FF:00",
            "GG:11:22:33:44:55",
            "00:00:00:00:00:00",
            "FF:FF:FF:FF:FF:FF",
            "ff:ff:ff:ff:ff:ff",
            " AA:BB:CC:DD:EE:FF",
            "+1:22:33:44:55:66",
            "é:11:22:33:44:555",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }

    #[test]
    fn subnets_compute_and_match() {
        let of =
            |ip: &str, mask: &str| Subnet::of(parse_ipv4(ip).unwrap(), parse_ipv4(mask).unwrap());
        let home = of("192.168.1.42", "255.255.255.0").unwrap();
        assert_eq!(
            (home.cidr().as_str(), format_ipv4(home.broadcast()).as_str()),
            ("192.168.1.0/24", "192.168.1.255")
        );
        let half = of("10.0.4.130", "255.255.255.128").unwrap();
        assert_eq!(
            (half.cidr().as_str(), format_ipv4(half.broadcast()).as_str()),
            ("10.0.4.128/25", "10.0.4.255")
        );
        for mask in [
            "255.255.255.255",
            "255.255.255.254",
            "0.0.0.0",
            "255.0.255.0",
        ] {
            assert_eq!(of("192.168.1.42", mask), None, "{mask}");
        }
        assert!(home.contains("192.168.1.99") && !home.contains("192.168.2.99"));
        assert_eq!(
            Subnet::parse("192.168.1.0/24"),
            Subnet::parse("192.168.1.50/24")
        );
        assert_ne!(
            Subnet::parse("192.168.1.0/24"),
            Subnet::parse("192.168.1.0/16")
        );
        for bad in [
            "192.168.1.0",
            "192.168.1.0/0",
            "192.168.1.0/31",
            "192.168.1.0/24/1",
            "01.2.3.4/24",
            "/24",
        ] {
            assert_eq!(Subnet::parse(bad), None, "{bad}");
        }
        for (address, valid) in [
            ("192.168.1.255", true),
            ("255.255.255.255", true),
            ("127.0.0.1", false),
            ("0.0.0.0", false),
            ("not-an-ip", false),
        ] {
            assert_eq!(is_valid_broadcast(address), valid, "{address}");
        }
    }

    #[test]
    fn hosts_match_by_subnet_or_by_address() {
        let here = [lan(
            "AA:11:22:33:44:55",
            "192.168.1.10",
            "192.168.1.255",
            "192.168.1.0/24",
        )];
        let there = |ip: &str, subnet: &str| shares_subnet(&here, &lan("", ip, "", subnet));
        assert!(there("", "192.168.1.0/24"));
        assert!(there("", "192.168.0.0/16"));
        assert!(there("192.168.1.77", ""));
        assert!(!there("192.168.2.77", "192.168.2.0/24"));
        assert!(!there("", ""));
        let unknown_subnet = [lan("", "192.168.1.10", "", "")];
        assert!(shares_subnet(
            &unknown_subnet,
            &lan("", "", "", "192.168.1.0/24")
        ));
        assert!(!shares_subnet(
            &unknown_subnet,
            &lan("", "192.168.1.10", "", "")
        ));
    }

    #[test]
    fn only_our_own_broadcast_addresses_are_allowed() {
        let lans = [lan(
            "AA:11:22:33:44:55",
            "192.168.1.10",
            "192.168.1.255",
            "192.168.1.0/24",
        )];
        for (address, allowed) in [
            ("192.168.1.255", true),
            ("255.255.255.255", true),
            ("8.8.8.8", false),
            ("192.168.1.42", false),
            ("10.0.0.255", false),
        ] {
            assert_eq!(is_allowed_broadcast(address, &lans), allowed, "{address}");
        }
    }

    #[derive(Default)]
    struct FakeLan {
        lans: Vec<LanInterface>,
        sent: Mutex<Vec<(usize, Vec<String>)>>,
    }

    impl LanAccess for FakeLan {
        fn interfaces(&self) -> Vec<LanInterface> {
            self.lans.clone()
        }
        fn broadcast(&self, packet: &[u8], targets: &[Ipv4Addr]) -> Result<()> {
            self.sent.lock().push((
                packet.len(),
                targets.iter().map(ToString::to_string).collect(),
            ));
            Ok(())
        }
    }

    #[test]
    fn packets_go_to_the_right_broadcast_addresses() {
        let fake = FakeLan {
            lans: vec![
                lan(
                    "AA:11:22:33:44:55",
                    "192.168.1.10",
                    "192.168.1.255",
                    "192.168.1.0/24",
                ),
                lan(
                    "AA:11:22:33:44:56",
                    "192.168.1.11",
                    "192.168.1.255",
                    "192.168.1.0/24",
                ),
                lan("AA:11:22:33:44:57", "10.0.0.2", "10.0.0.255", "10.0.0.0/24"),
            ],
            ..Default::default()
        };
        let mac = "12:34:56:78:9A:BC";
        send_magic_packet(&fake, mac, None).unwrap();
        send_magic_packet(&fake, mac, Some("")).unwrap();
        send_magic_packet(&fake, mac, Some("10.0.0.255")).unwrap();
        send_magic_packet(&fake, mac, Some("255.255.255.255")).unwrap();
        let everywhere = ["192.168.1.255", "10.0.0.255", "255.255.255.255"]
            .map(str::to_owned)
            .to_vec();
        let one = ["10.0.0.255", "255.255.255.255"]
            .map(str::to_owned)
            .to_vec();
        let limited = vec!["255.255.255.255".to_owned()];
        assert_eq!(
            *fake.sent.lock(),
            [
                (102, everywhere.clone()),
                (102, everywhere),
                (102, one),
                (102, limited)
            ]
        );
        for (mac, broadcast) in [
            ("AA-BB-CC-DD-EE-01", None),
            (mac, Some("127.0.0.1")),
            (mac, Some("8.8.8.8")),
        ] {
            assert_eq!(
                send_magic_packet(&fake, mac, broadcast).unwrap_err().status,
                400
            );
        }
        assert_eq!(fake.sent.lock().len(), 4);
    }

    #[test]
    fn rows_with_anything_invalid_are_dropped() {
        let list = |text: &str| parse_lan_list(Some(&serde_json::from_str(text).unwrap()));
        let good = r#"{"mac":"aa:bb:cc:dd:ee:01","ip":"192.168.1.2","broadcast":"192.168.1.255","subnet":"192.168.1.0/24"}"#;
        assert_eq!(list(&format!("[{good}]"))[0].mac, "AA:BB:CC:DD:EE:01");
        assert_eq!(list(&format!("[{good},1]")), []);
        for (from, to) in [
            ("cc:dd", "ccdd"),
            ("168.1.2\"", "168.1\""),
            ("168.1.255", "168.1.256"),
            ("0/24", "0/40"),
        ] {
            assert_eq!(list(&format!("[{}]", good.replace(from, to))), [], "{to}");
        }
        assert_eq!(
            list(&good.replace(",\"subnet\":\"192.168.1.0/24\"", "")),
            []
        );
        assert_eq!(
            list(&format!(
                "[{}]",
                good.replace(",\"subnet\":\"192.168.1.0/24\"", "")
            ))
            .len(),
            1
        );
    }

    fn entries(
        name: &str,
        flags: i32,
        mac: [u8; 6],
        ip: &str,
        mask: &str,
    ) -> [InterfaceAddress; 2] {
        let entry = |address| InterfaceAddress {
            name: name.into(),
            flags,
            address,
        };
        let address = parse_ipv4(ip).unwrap();
        let mask = parse_ipv4(mask).unwrap();
        [
            entry(Address::Mac(mac)),
            entry(Address::Ipv4 { address, mask }),
        ]
    }

    #[test]
    fn interfaces_are_filtered_and_ranked() {
        const UP: i32 = libc::IFF_UP | libc::IFF_RUNNING;
        const MASK: &str = "255.255.255.0";
        let mac = |last| [0x02, 0, 0, 0, 0, last];
        let all = [
            entries("vlan0", UP, mac(1), "10.1.0.2", MASK),
            entries("en5", UP, mac(2), "8.8.4.4", MASK),
            entries("en1", UP, mac(3), "192.168.1.9", MASK),
            entries("en0", UP, mac(4), "172.16.0.9", MASK),
            entries("en0", UP, mac(4), "172.16.0.9", MASK),
            entries("en2", libc::IFF_UP, mac(5), "10.0.0.5", MASK),
            entries("utun3", UP, mac(6), "10.0.0.6", MASK),
            entries("en3", UP | libc::IFF_POINTOPOINT, mac(7), "10.0.0.7", MASK),
            entries("en4", UP, [1, 0, 0, 0, 0, 8], "10.0.0.8", MASK),
            entries("en6", UP, mac(9), "169.254.0.9", MASK),
            entries("en7", UP, mac(10), "100.100.0.1", MASK),
            entries("en8", UP, mac(11), "10.0.0.11", "255.255.255.255"),
            entries("en9", UP, mac(12), "198.18.0.1", MASK),
        ]
        .concat();
        let found = lan_interfaces(&all);
        let names: Vec<_> = found.iter().map(|lan| lan.name.as_str()).collect();
        assert_eq!(names, ["en0", "en1", "en5", "vlan0"]);
        assert_eq!(
            found[1],
            LanInterface {
                name: "en1".into(),
                ..lan(
                    "02:00:00:00:00:03",
                    "192.168.1.9",
                    "192.168.1.255",
                    "192.168.1.0/24"
                )
            }
        );
    }

    #[test]
    fn socket_addresses_are_decoded() {
        let mut link = RawAddress::default();
        link[..17].copy_from_slice(b"\x14\x12\x04\x00\x06\x03\x06\x00en0\x02\x00\x00\x00\x00\x09");
        assert_eq!(parse_link_address(&link), Some([2, 0, 0, 0, 0, 9]));
        let changed = |at: usize, to: u8| {
            let mut link = link;
            link[at] = to;
            parse_link_address(&link)
        };
        assert_eq!(
            [changed(5, 7), changed(5, 255), changed(6, 0), changed(6, 8)],
            [None; 4]
        );

        // A /24 mask as the kernel shortens it, followed by unrelated memory.
        let mask = *b"\x07\x02\x00\x00\xff\xff\xff\xaa\xaa\xaa";
        // SAFETY: the buffer holds the seven bytes that its first byte announces.
        let copy = unsafe { copy_address(mask.as_ptr().cast()) }.unwrap();
        assert_eq!(parse_inet_address(&copy), 0xFFFF_FF00);
        // SAFETY: null is allowed.
        assert_eq!(unsafe { copy_address(ptr::null()) }, None);
    }

    #[test]
    fn real_interfaces_are_well_formed() {
        for lan in SystemLan.interfaces() {
            assert!(
                parse_mac(&lan.mac).is_some()
                    && Subnet::parse(&lan.subnet).unwrap().contains(&lan.ip)
            );
            assert!(is_valid_broadcast(&lan.broadcast));
        }
    }
}
