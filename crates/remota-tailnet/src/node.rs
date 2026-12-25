//! Reading devices out of `tailscale status --json`.

use remota_core::brand;
use remota_core::json::{self as object, Object};
use remota_core::peers::TailNode;
use serde_json::Value;

/// `None` unless the row has an id, a DNS name, an OS and an online flag.
pub fn parse_node(row: &Object) -> Option<TailNode> {
    let text = |key| object::string(row, key).map(str::to_owned);
    Some(TailNode {
        id: text("ID")?,
        dns_name: text("DNSName")?,
        os: text("OS")?,
        online: object::bool(row, "Online")?,
        host_name: text("HostName"),
        active: object::bool(row, "Active"),
        tailscale_ips: string_list(row, "TailscaleIPs"),
        cur_addr: text("CurAddr"),
        relay: text("Relay"),
        last_seen: text("LastSeen"),
    })
}

/// `None` when the field is missing or holds anything but strings.
pub(crate) fn string_list(row: &Object, key: &str) -> Option<Vec<String>> {
    row.get(key)?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn object_field<'a>(row: &'a Object, key: &str) -> Option<&'a Object> {
    row.get(key).and_then(Value::as_object)
}

/// Remote desktops run on these; phones and appliances are never probed.
pub(crate) fn is_desktop(node: &TailNode) -> bool {
    matches!(node.os.as_str(), "macOS" | "windows" | "linux")
}

pub(crate) fn trimmed_dns_name(node: &TailNode) -> &str {
    node.dns_name.trim_matches('.')
}

/// `https://<name>.ts.net:7443`, or `None` when the name is missing or not a plain host name.
pub fn node_url(node: &TailNode) -> Option<String> {
    let host = trimmed_dns_name(node);
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
    (!host.is_empty() && host.bytes().all(plain))
        .then(|| format!("https://{host}:{}", brand::REMOTE_PORT))
}

fn filled(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// `direct` or `relay:<region>`.
pub fn network_path(node: &TailNode) -> Option<String> {
    if filled(node.cur_addr.as_deref()).is_some() {
        return Some("direct".into());
    }
    filled(node.relay.as_deref()).map(|relay| format!("relay:{relay}"))
}

/// Like [`network_path`], but a relay counts only while traffic is flowing: Tailscale reports a
/// home relay for idle peers too.
pub fn active_network_path(node: &TailNode) -> Option<String> {
    network_path(node).filter(|path| path == "direct" || node.active == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(text: &str) -> Option<TailNode> {
        parse_node(&object::decode(text.as_bytes()).unwrap())
    }

    #[test]
    fn needs_every_required_field_with_the_right_type() {
        let good = node(
            r#"{"ID":"1","DNSName":"a.ts.net.","OS":"linux","Online":true,"TailscaleIPs":["1",2]}"#,
        );
        assert_eq!(good.unwrap().tailscale_ips, None);
        for bad in [
            r#"{"DNSName":"a.","OS":"linux","Online":true}"#,
            r#"{"ID":1,"DNSName":"a.","OS":"linux","Online":true}"#,
            r#"{"ID":"1","DNSName":"a.","OS":"linux","Online":1}"#,
        ] {
            assert_eq!(node(bad), None, "{bad}");
        }
    }

    #[test]
    fn urls_come_only_from_plain_host_names() {
        let url = |name: &str| {
            node_url(&TailNode {
                dns_name: name.into(),
                ..Default::default()
            })
        };
        assert_eq!(
            url("mac.tail1.ts.net.").as_deref(),
            Some("https://mac.tail1.ts.net:7443")
        );
        for bad in [
            "",
            "...",
            "a b",
            "evil.com/x",
            "u@evil.com",
            "a:1",
            "a\nb",
            "[::1]",
            "x{1,2}",
        ] {
            assert_eq!(url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn paths_prefer_a_direct_address_and_ignore_idle_relays() {
        let with = |cur: &str, relay: &str, active| TailNode {
            cur_addr: Some(cur.into()),
            relay: Some(relay.into()),
            active,
            ..Default::default()
        };
        let direct = with("1.2.3.4:41641", "fra", None);
        assert_eq!(network_path(&direct).as_deref(), Some("direct"));
        assert_eq!(active_network_path(&direct).as_deref(), Some("direct"));
        let idle = with(" ", "fra", Some(false));
        assert_eq!(
            (network_path(&idle).as_deref(), active_network_path(&idle)),
            (Some("relay:fra"), None)
        );
        assert_eq!(
            active_network_path(&with("", "fra", Some(true))).as_deref(),
            Some("relay:fra")
        );
        assert_eq!(network_path(&with("", " ", Some(true))), None);
    }
}
