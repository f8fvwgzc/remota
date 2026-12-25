//! Which address the engine sends to while the browser tries several.

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use remota_rtc::Config;
use remota_rtc::internals::{Dtls, PacketKind, Role};

use crate::client::{
    Call, Endpoint, IPV4, Login, Offer, Recorder, Slice, config, field, new_engine, wait_for,
};

const IPV6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

/// The browser does DTLS from an address of the same kind as `ip`, and answers no checks unless
/// told to.
fn start(ip: IpAddr, setup: &'static str) -> Call {
    let mut call = Call::start(ip, |offer| {
        offer.setup = setup;
        offer.candidates.clear();
    });
    call.browser.answers_checks = false;
    call
}

fn endpoint(call: &Call, ip: IpAddr) -> Endpoint {
    Endpoint::new(ip, call.engine.local_port())
}

fn nominate(call: &Call, endpoint: &Endpoint, tag: u8) {
    endpoint.send(&call.browser.login.check(tag, true));
}

/// Answers the check that a nomination provokes.
fn verify(call: &Call, endpoint: &Endpoint) {
    endpoint.answer(&endpoint.receive_check(), &call.browser.login);
}

fn assert_video_arrives(call: &mut Call, timestamp: u32) {
    let slice = Slice::new(true, 64, 0xAB);
    assert_eq!(call.engine.send_video_frame(&slice.frame(timestamp)), Ok(2));
    for packet in call.browser.receive_rtp(2) {
        assert_eq!(packet.timestamp, timestamp);
    }
}

#[test]
fn dtls_decides_between_the_two_address_families() {
    // IPv6 first, then IPv4 competes, and the other way round.
    for (first, second) in [(IPV6, IPV4), (IPV4, IPV6)] {
        let mut call = start(first, "active");
        let rival = endpoint(&call, second);
        call.nominate(0x10);
        // The hello is out before the rival proves itself.
        call.browser.tick();
        nominate(&call, &rival, 0x20);
        verify(&call, &rival);
        call.finish_handshake();
        assert_video_arrives(&mut call, 90_000);
    }

    // DTLS comes from the address that was nominated second.
    let mut call = start(IPV6, "active");
    let first = endpoint(&call, IPV4);
    nominate(&call, &first, 0x10);
    wait_for("ICE", || call.engine.stats().ice_connected);
    call.nominate(0x20);
    verify(&call, &call.browser.endpoint);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn dtls_decides_between_three_addresses() {
    let mut call = start(IPV6, "active");
    let (first, last) = (endpoint(&call, IPV4), endpoint(&call, IPV4));
    nominate(&call, &first, 0x30);
    wait_for("ICE", || call.engine.stats().ice_connected);
    call.nominate(0x40);
    verify(&call, &call.browser.endpoint);
    nominate(&call, &last, 0x50);
    verify(&call, &last);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn a_hello_before_verification_only_costs_time() {
    let mut call = start(IPV6, "active");
    let first = endpoint(&call, IPV4);
    nominate(&call, &first, 0x60);
    wait_for("ICE", || call.engine.stats().ice_connected);
    call.nominate(0x70);
    let check = call.browser.endpoint.receive_check();

    call.browser.tick();
    // Nominating the first address again must not make it final.
    nominate(&call, &first, 0x61);
    call.browser.endpoint.answer(&check, &call.browser.login);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn as_dtls_client_the_engine_finds_the_address_that_answers() {
    let mut call = start(IPV6, "passive");
    assert_eq!(field(&call.answer, "a=setup:"), "active");
    let first = endpoint(&call, IPV4);
    nominate(&call, &first, 0x80);
    wait_for("ICE", || call.engine.stats().ice_connected);
    call.nominate(0x90);
    verify(&call, &call.browser.endpoint);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn a_connected_session_moves_only_for_a_new_nomination() {
    let mut call = start(IPV6, "active");
    let mut other = endpoint(&call, IPV4);
    call.nominate(0xA0);
    nominate(&call, &other, 0xB0);
    let check = other.receive_check();
    call.finish_handshake();

    // The late answer belongs to a nomination from before the connection.
    other.answer(&check, &call.browser.login);
    thread::sleep(Duration::from_millis(30));
    assert_video_arrives(&mut call, 90_000);

    nominate(&call, &other, 0xB1);
    verify(&call, &other);
    thread::sleep(Duration::from_millis(30));
    std::mem::swap(&mut call.browser.endpoint, &mut other);
    assert_video_arrives(&mut call, 180_000);
}

#[test]
fn dtls_from_unproven_addresses_is_dropped() {
    let mut call = start(IPV6, "active");
    let (unverified, stranger) = (endpoint(&call, IPV4), endpoint(&call, IPV4));
    call.nominate(0xC0);
    nominate(&call, &unverified, 0xC1);
    let fatal_alert = [0x15, 0xFE, 0xFD, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2, 2, 0x28];
    unverified.send(&fatal_alert);
    stranger.send(&fatal_alert);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn eight_rivals_do_not_push_out_an_unanswered_check() {
    let mut call = start(IPV6, "active");
    let first = endpoint(&call, IPV4);
    let rivals: Vec<_> = (0..7).map(|_| endpoint(&call, IPV4)).collect();
    nominate(&call, &first, 0xD0);
    wait_for("ICE", || call.engine.stats().ice_connected);
    call.nominate(0xE0);
    for (rival, tag) in rivals.iter().zip(0xE1..) {
        nominate(&call, rival, tag);
    }

    // By the fifth check, 44 are waiting for an answer. The first one still counts.
    let check = call.browser.endpoint.receive_check();
    for _ in 0..4 {
        call.browser.endpoint.receive_check();
    }
    call.browser.endpoint.answer(&check, &call.browser.login);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn a_late_hello_from_elsewhere_does_not_disturb_a_handshake() {
    let mut call = start(IPV6, "active");
    let other = endpoint(&call, IPV4);
    let mut other_dtls = Dtls::new().unwrap();
    let fingerprint = field(&call.answer, "a=fingerprint:sha-256 ");
    other_dtls.start(Role::Client, fingerprint, Instant::now());

    call.nominate(0xF0);
    nominate(&call, &other, 0xF1);
    verify(&call, &other);
    call.browser.tick();
    let flight = call.browser.endpoint.receive_kind(PacketKind::Dtls);
    assert!(other_dtls.tick(Instant::now()).is_ok());
    other.flush(&mut other_dtls);
    thread::sleep(Duration::from_millis(20));
    call.browser.handle(flight);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn a_candidate_in_the_offer_is_enough() {
    for ip in [IPV4, IPV6] {
        let mut call = Call::start(ip, |_| {});
        let engine = Arc::clone(&call.engine);
        call.browser
            .run_until("ICE", |_| engine.stats().ice_connected);
        call.finish_handshake();
        assert_video_arrives(&mut call, 90_000);
    }
}

#[test]
fn a_session_runs_over_ipv6_alone() {
    let mut call = Call::start(IPV6, |_| {});
    let endpoint = &call.browser.endpoint;
    endpoint.send(&call.browser.login.check(0xA1, false));

    // The engine's own checks may come first.
    let response = loop {
        let packet = endpoint.receive_kind(PacketKind::Stun);
        if packet.starts_with(&[1, 1]) {
            break packet;
        }
    };
    let id: Vec<u8> = (0xA1..=0xAC).collect();
    assert_eq!(response[8..20], id);
    // XOR-MAPPED-ADDRESS with an IPv6 address.
    assert_eq!(response[20..26], [0, 0x20, 0, 20, 0, 2]);
    let mask: Vec<u8> = [0x21, 0x12, 0xA4, 0x42].into_iter().chain(id).collect();
    let unmasked =
        |bytes: &[u8]| -> Vec<u8> { bytes.iter().zip(&mask).map(|(a, b)| a ^ b).collect() };
    assert_eq!(
        unmasked(&response[26..28]),
        endpoint.addr().port().to_be_bytes()
    );
    assert_eq!(unmasked(&response[28..44]), Ipv6Addr::LOCALHOST.octets());

    wait_for("ICE", || call.engine.stats().ice_connected);
    call.finish_handshake();
    assert_video_arrives(&mut call, 90_000);
}

#[test]
fn tailscale_only_ignores_every_other_address() {
    let events = Arc::new(Recorder::default());
    let config = Config {
        tailscale_only: true,
        ..config()
    };
    let engine = new_engine(&config, &events);
    let endpoints = [IPV4, IPV6].map(|ip| Endpoint::new(ip, engine.local_port()));

    let dtls = Dtls::new().unwrap();
    let mut offer = Offer::new(dtls.fingerprint());
    offer.candidates = endpoints.iter().map(Endpoint::addr).collect();
    for unreachable in ["192.168.1.50:55555", "[fd00::1]:55556"] {
        offer.candidates.push(unreachable.parse().unwrap());
    }
    let host_ips = ["100.64.0.1".to_owned(), "fd7a:115c:a1e0::1".to_owned()];
    let answer = engine.handle_offer(&offer.to_sdp(), &host_ips).unwrap();
    let login = Login {
        ufrag: offer.ufrag,
        pwd: offer.pwd,
        engine_ufrag: field(&answer, "a=ice-ufrag:").to_owned(),
        engine_pwd: field(&answer, "a=ice-pwd:").to_owned(),
    };

    // More than two rounds of checks, had there been any.
    thread::sleep(Duration::from_millis(120));
    for (endpoint, tag) in endpoints.iter().zip(1..) {
        assert_eq!(endpoint.receive(), None);
        endpoint.send(&login.check(tag, true));
    }
    thread::sleep(Duration::from_millis(120));
    for endpoint in &endpoints {
        assert_eq!(endpoint.receive(), None);
    }
    let stats = engine.stats();
    assert!(!stats.ice_connected && !stats.dtls_connected && !stats.connected);
    assert_eq!(events.connected(), 0);

    // The same checks are answered once the filter is off, so it was the filter.
    engine.set_tailscale_only(false);
    endpoints[0].send(&login.check(1, true));
    assert!(
        endpoints[0]
            .receive_kind(PacketKind::Stun)
            .starts_with(&[1, 1])
    );
    wait_for("ICE", || engine.stats().ice_connected);
}
