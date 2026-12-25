//! Wakes a computer directly when it is on our LAN, or through an online host on its LAN.

use std::time::Duration;

use remota_core::json::{self as object};
use remota_core::peers::{DesktopPeer, LanInterface, WakeResult};
use remota_core::{PlatformError, Result, brand};
use serde_json::json;

use crate::peer_cache::url_host;
use crate::peer_http::{PeerRequest, PeerTransport, Post};
use crate::wol::{is_valid_broadcast, shares_subnet};

const RELAY_TIMEOUT: Duration = Duration::from_secs(5);

/// Takes the MAC and the broadcast address.
type SendLocal<'a> = &'a dyn Fn(&str, Option<&str>) -> Result<()>;
/// Takes the peer's URL first, and returns the name of whoever sent the packet.
type SendRelay<'a> = &'a dyn Fn(&str, &str, Option<&str>) -> Result<String>;

pub(crate) struct WakeRoutes<'a> {
    pub local_name: &'a str,
    pub local_lans: &'a [LanInterface],
    pub online_peers: &'a [DesktopPeer],
    pub send_local: SendLocal<'a>,
    pub send_relay: SendRelay<'a>,
}

impl WakeRoutes<'_> {
    /// Tries each interface of one computer until a packet is sent.
    pub fn wake(&self, interfaces: &[LanInterface], broadcast: Option<&str>) -> Result<WakeResult> {
        if interfaces.is_empty() {
            return Err(PlatformError::new(
                "No cached LAN interfaces available for Wake-on-LAN.",
                404,
            ));
        }
        let broadcast = broadcast.filter(|b| !b.is_empty());
        if broadcast.is_some_and(|b| !is_valid_broadcast(b)) {
            return Err(PlatformError::new("Invalid broadcast IPv4 address.", 400));
        }
        let broadcast_for = |target: &'_ LanInterface| {
            broadcast
                .or(Some(target.broadcast.as_str()).filter(|b| !b.is_empty()))
                .map(str::to_owned)
        };

        let is_local = |target: &&LanInterface| {
            (target.subnet.is_empty() && target.ip.is_empty())
                || shares_subnet(self.local_lans, target)
        };
        if let Some(target) = interfaces.iter().find(is_local) {
            (self.send_local)(&target.mac, broadcast_for(target).as_deref())?;
            return Ok(WakeResult {
                mac: target.mac.clone(),
                via: self.local_name.into(),
                relayed: false,
            });
        }

        let mut last_error = None;
        for target in interfaces {
            for peer in self
                .online_peers
                .iter()
                .filter(|p| p.available && shares_subnet(&p.lan, target))
            {
                let Some(url) = &peer.url else { continue };
                match (self.send_relay)(url, &target.mac, broadcast_for(target).as_deref()) {
                    Ok(via) => {
                        let via = if via.is_empty() {
                            peer.name.clone()
                        } else {
                            via
                        };
                        return Ok(WakeResult {
                            mac: target.mac.clone(),
                            via,
                            relayed: true,
                        });
                    }
                    Err(error) => last_error = Some(error),
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            let places: Vec<_> =
                interfaces.iter().map(|i| if i.subnet.is_empty() { &*i.ip } else { &*i.subnet }).collect();
            PlatformError::new(
                format!(
                    "Not on {} and no online {} peer on that LAN is available to relay Wake-on-LAN.",
                    places.join(", "),
                    brand::APP_NAME
                ),
                409,
            )
        }))
    }
}

/// Asks another host to send the packet on its LAN.
pub(crate) fn relay_wake(
    transport: &dyn PeerTransport,
    peer_url: &str,
    mac: &str,
    broadcast: Option<&str>,
) -> Result<String> {
    let mut payload = json!({ "mac": mac });
    if let Some(broadcast) = broadcast.filter(|b| !b.is_empty()) {
        payload["broadcast"] = broadcast.into();
    }
    let response = transport.send(&PeerRequest {
        url: format!("{peer_url}/api/wake"),
        timeout: RELAY_TIMEOUT,
        post: Some(Post {
            origin: peer_url.to_owned(),
            body: payload.to_string().into_bytes(),
        }),
    })?;
    let answer = object::decode(&response.body).unwrap_or_default();
    if response.status != 200 {
        let message = object::string(&answer, "error").map_or_else(
            || format!("Relay host returned HTTP {}.", response.status),
            str::to_owned,
        );
        return Err(PlatformError::new(message, 502));
    }
    let via = object::string(&answer, "via").filter(|via| !via.is_empty());
    Ok(via
        .or_else(|| url_host(peer_url))
        .unwrap_or("peer")
        .to_owned())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::testing::FakeTransport;

    fn lan(mac: &str, network: &str) -> LanInterface {
        LanInterface {
            name: "en0".into(),
            mac: mac.into(),
            ip: format!("{network}.10"),
            broadcast: format!("{network}.255"),
            subnet: format!("{network}.0/24"),
        }
    }

    fn mini() -> DesktopPeer {
        DesktopPeer {
            id: "node-mini".into(),
            name: "Mac mini".into(),
            available: true,
            url: Some("https://mac-mini.tailnet.ts.net:7443".into()),
            lan: vec![lan("CC:11:22:33:44:55", "192.168.1")],
            ..Default::default()
        }
    }

    type Sent = (String, Option<String>);

    /// Wakes from `here` and reports the outcome with every local and relayed send.
    fn wake(
        here: &str,
        peers: &[DesktopPeer],
        targets: &[LanInterface],
        broadcast: Option<&str>,
        relay_answer: Result<String>,
    ) -> (Result<WakeResult>, Vec<Sent>, Vec<(String, Sent)>) {
        let (local, relayed) = (RefCell::new(vec![]), RefCell::new(vec![]));
        let sent =
            |mac: &str, broadcast: Option<&str>| (mac.to_owned(), broadcast.map(str::to_owned));
        let result = WakeRoutes {
            local_name: "MacBook Pro",
            local_lans: &[lan("AA:11:22:33:44:55", here)],
            online_peers: peers,
            send_local: &|mac, broadcast| {
                local.borrow_mut().push(sent(mac, broadcast));
                Ok(())
            },
            send_relay: &|url, mac, broadcast| {
                relayed
                    .borrow_mut()
                    .push((url.to_owned(), sent(mac, broadcast)));
                relay_answer.clone()
            },
        }
        .wake(targets, broadcast);
        (result, local.into_inner(), relayed.into_inner())
    }

    const MAC: &str = "12:34:56:78:9A:BC";

    fn result(mac: &str, via: &str, relayed: bool) -> WakeResult {
        WakeResult {
            mac: mac.into(),
            via: via.into(),
            relayed,
        }
    }

    #[test]
    fn same_subnet_sends_locally() {
        let (outcome, local, relayed) = wake(
            "192.168.1",
            &[mini()],
            &[lan(MAC, "192.168.1")],
            Some("192.168.1.255"),
            Ok("Mac mini".into()),
        );
        assert_eq!(outcome, Ok(result(MAC, "MacBook Pro", false)));
        assert_eq!(local, [(MAC.to_owned(), Some("192.168.1.255".to_owned()))]);
        assert_eq!(relayed, []);
    }

    #[test]
    fn other_subnets_go_through_an_online_peer_there() {
        let targets = [lan(MAC, "192.168.1")];
        let (outcome, local, relayed) =
            wake("10.99.0", &[mini()], &targets, None, Ok("Studio".into()));
        assert_eq!(outcome, Ok(result(MAC, "Studio", true)));
        assert_eq!(local, []);
        let sent = (MAC.to_owned(), Some("192.168.1.255".to_owned()));
        assert_eq!(
            relayed,
            [("https://mac-mini.tailnet.ts.net:7443".to_owned(), sent)]
        );
        let (outcome, ..) = wake("10.99.0", &[mini()], &targets, None, Ok(String::new()));
        assert_eq!(outcome, Ok(result(MAC, "Mac mini", true)));
    }

    #[test]
    fn no_way_to_the_lan_is_a_conflict() {
        let targets = [
            lan(MAC, "192.168.1"),
            LanInterface {
                subnet: String::new(),
                ..lan(MAC, "192.168.7")
            },
        ];
        let offline = DesktopPeer {
            available: false,
            ..mini()
        };
        let (outcome, local, relayed) =
            wake("10.99.0", &[offline], &targets, None, Ok(String::new()));
        let error = outcome.unwrap_err();
        assert_eq!(error.status, 409);
        assert_eq!(
            error.message,
            "Not on 192.168.1.0/24, 192.168.7.10 and no online Remota peer on that LAN is available to relay Wake-on-LAN."
        );
        assert!(local.is_empty() && relayed.is_empty());
    }

    #[test]
    fn a_failing_relay_is_followed_by_the_next_and_then_reported() {
        let failure = PlatformError::new("Relay host returned HTTP 403.", 502);
        let targets = [lan(MAC, "192.168.1")];
        let (outcome, _, relayed) = wake(
            "10.99.0",
            &[mini(), mini()],
            &targets,
            None,
            Err(failure.clone()),
        );
        assert_eq!((outcome, relayed.len()), (Err(failure), 2));
    }

    #[test]
    fn a_second_interface_is_used_when_it_is_the_reachable_one() {
        let targets = [
            lan("11:22:33:44:55:01", "10.0.0"),
            lan("11:22:33:44:55:02", "192.168.2"),
        ];
        let (outcome, local, relayed) = wake("192.168.2", &[], &targets, None, Ok(String::new()));
        assert_eq!(
            outcome,
            Ok(result("11:22:33:44:55:02", "MacBook Pro", false))
        );
        assert_eq!(
            local,
            [(
                "11:22:33:44:55:02".to_owned(),
                Some("192.168.2.255".to_owned())
            )]
        );
        assert_eq!(relayed, []);
    }

    #[test]
    fn an_interface_without_any_address_is_tried_locally() {
        let bare = LanInterface {
            mac: MAC.into(),
            ..Default::default()
        };
        let (outcome, local, _) = wake("192.168.2", &[], &[bare], None, Ok(String::new()));
        assert_eq!(
            (outcome, local),
            (
                Ok(result(MAC, "MacBook Pro", false)),
                vec![(MAC.to_owned(), None)]
            )
        );
    }

    #[test]
    fn bad_input_is_refused() {
        let status = |targets: &[LanInterface], broadcast| {
            wake("192.168.1", &[], targets, broadcast, Ok(String::new()))
                .0
                .unwrap_err()
                .status
        };
        assert_eq!(status(&[], None), 404);
        assert_eq!(status(&[lan(MAC, "192.168.1")], Some("127.0.0.1")), 400);
    }

    #[test]
    fn relays_speak_the_peers_wake_api() {
        let url = "https://mini.ts.net:7443";
        let relay = |status: u16, body: &str| {
            let transport = FakeTransport::answering(vec![Ok((status, body.to_owned()))]);
            let result = relay_wake(&transport, url, MAC, Some("192.168.1.255"));
            (result, transport.requests())
        };
        let (via, requests) = relay(200, r#"{"ok":true,"via":"Mac mini"}"#);
        assert_eq!(via.unwrap(), "Mac mini");
        assert_eq!(requests[0].url, "https://mini.ts.net:7443/api/wake");
        assert_eq!(requests[0].timeout, Duration::from_secs(5));
        let post = requests[0].post.as_ref().unwrap();
        assert_eq!(post.origin, url);
        assert_eq!(
            post.body,
            br#"{"broadcast":"192.168.1.255","mac":"12:34:56:78:9A:BC"}"#
        );
        assert_eq!(relay(200, "{}").0.unwrap(), "mini.ts.net");
        assert_eq!(
            relay(403, r#"{"error":"No."}"#).0.unwrap_err(),
            PlatformError::new("No.", 502)
        );
        assert_eq!(
            relay(500, "").0.unwrap_err().message,
            "Relay host returned HTTP 500."
        );
    }
}
