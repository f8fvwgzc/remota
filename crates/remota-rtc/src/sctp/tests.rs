//! The original's `test_sctp.c`.

use std::collections::VecDeque;

use super::crc32c::crc32c;
use super::wire::{self, BEGIN, END, PPID_DCEP, PPID_STRING, UNORDERED, be16, be32};
use super::*;
use crate::DATACHANNEL_MAX_MESSAGE;

const WHOLE: u8 = BEGIN | END;

/// An association with the packets it sent and what it reported.
struct Endpoint {
    sctp: Association,
    wire: VecDeque<Vec<u8>>,
    drop_every: usize,
    sent: usize,
    dropped: usize,
    labels: Vec<String>,
    messages: Vec<Vec<u8>>,
}

impl Endpoint {
    fn new(is_client: bool) -> Self {
        Self {
            sctp: Association::new(Config {
                is_client,
                ..Config::default()
            })
            .unwrap(),
            wire: VecDeque::new(),
            drop_every: 0,
            sent: 0,
            dropped: 0,
            labels: Vec::new(),
            messages: Vec::new(),
        }
    }

    fn collect(&mut self) {
        while let Some(packet) = self.sctp.poll_packet() {
            self.sent += 1;
            if self.drop_every > 0 && self.sent.is_multiple_of(self.drop_every) {
                self.dropped += 1;
            } else {
                self.wire.push_back(packet);
            }
        }
        while let Some(event) = self.sctp.poll_event() {
            match event {
                Event::Open { label, .. } => self.labels.push(label),
                Event::Message { data, .. } => self.messages.push(data),
                Event::Closed => {}
            }
        }
    }

    fn feed(&mut self, packet: &[u8], now_ms: u64) -> Result<(), PacketError> {
        let result = self.sctp.handle_packet(packet, now_ms);
        self.collect();
        result
    }

    fn tick(&mut self, now_ms: u64) {
        self.sctp.tick(now_ms);
        self.collect();
    }

    fn send_message(&mut self, stream_id: u16, ppid: u32, data: &[u8], now_ms: u64) {
        self.sctp
            .send_message(stream_id, ppid, data, now_ms)
            .unwrap();
        self.collect();
    }

    fn send_text(&self, text: &str) {
        self.sctp.channel().send_text(text).unwrap();
    }

    fn established(&self) -> bool {
        self.sctp.channel().is_established()
    }

    fn last_message(&self) -> &[u8] {
        self.messages.last().unwrap()
    }

    /// Completes the handshake for a made-up peer and returns the association's tag.
    fn handshake(&mut self, peer_vtag: u32, peer_init_tsn: u32, now_ms: u64) -> u32 {
        let (vtag, cookie) = self.request_cookie(peer_vtag, peer_init_tsn, now_ms);
        self.feed(&cookie_echo(vtag, &cookie), now_ms + 5).unwrap();
        assert!(self.established());
        self.wire.clear();
        vtag
    }

    fn request_cookie(&mut self, vtag: u32, init_tsn: u32, now_ms: u64) -> (u32, Vec<u8>) {
        let init = wire::chunk(
            wire::INIT,
            0,
            &[
                &vtag.to_be_bytes(),
                &262_144u32.to_be_bytes(),
                &[0, 64, 0, 64],
                &init_tsn.to_be_bytes(),
            ],
        );
        self.feed(&packet(0, &init), now_ms).unwrap();
        assert_eq!(self.wire.len(), 1);
        let ack = self.wire.pop_front().unwrap();
        assert_eq!(ack[12], wire::INIT_ACK);
        let vtag = be32(&ack, 16).unwrap();
        assert_ne!(vtag, 0);
        (vtag, ack[36..84].to_vec())
    }
}

fn packet(vtag: u32, chunk: &[u8]) -> Vec<u8> {
    wire::packet(5000, 5000, vtag, chunk)
}

fn cookie_echo(vtag: u32, cookie: &[u8]) -> Vec<u8> {
    packet(vtag, &wire::chunk(wire::COOKIE_ECHO, 0, &[cookie]))
}

fn data(vtag: u32, tsn: u32, stream_id: u16, ssn: u16, flags: u8, payload: &[u8]) -> Vec<u8> {
    let chunk = wire::chunk(
        wire::DATA,
        flags,
        &[
            &tsn.to_be_bytes(),
            &stream_id.to_be_bytes(),
            &ssn.to_be_bytes(),
            &PPID_STRING.to_be_bytes(),
            payload,
        ],
    );
    packet(vtag, &chunk)
}

fn sack(vtag: u32, cum_tsn: u32, rwnd: u32, gaps: &[(u16, u16)]) -> Vec<u8> {
    let blocks: Vec<u8> = gaps
        .iter()
        .flat_map(|(first, last)| [first.to_be_bytes(), last.to_be_bytes()].concat())
        .collect();
    let chunk = wire::chunk(
        wire::SACK,
        0,
        &[
            &cum_tsn.to_be_bytes(),
            &rwnd.to_be_bytes(),
            &(gaps.len() as u16).to_be_bytes(),
            &[0, 0],
            &blocks,
        ],
    );
    packet(vtag, &chunk)
}

fn forward_tsn(vtag: u32, cum_tsn: u32, streams: &[(u16, u16)]) -> Vec<u8> {
    let pairs: Vec<u8> = streams
        .iter()
        .flat_map(|(stream_id, ssn)| [stream_id.to_be_bytes(), ssn.to_be_bytes()].concat())
        .collect();
    let chunk = wire::chunk(wire::FORWARD_TSN, 0, &[&cum_tsn.to_be_bytes(), &pairs]);
    packet(vtag, &chunk)
}

fn dcep_open(channel_type: u8, label: &str) -> Vec<u8> {
    let mut message = vec![0; 12];
    message[0] = wire::DCEP_OPEN;
    message[1] = channel_type;
    message[9] = label.len() as u8;
    message.extend_from_slice(label.as_bytes());
    message
}

fn tsn_of(packet: &[u8]) -> u32 {
    be32(packet, 16).unwrap()
}

/// Carries packets both ways, and lets time pass whenever the line is quiet.
fn pump(a: &mut Endpoint, b: &mut Endpoint, now_ms: &mut u64, steps: usize) {
    for _ in 0..steps {
        let mut progressed = false;
        while let Some(packet) = a.wire.pop_front() {
            b.feed(&packet, *now_ms).unwrap();
            progressed = true;
        }
        while let Some(packet) = b.wire.pop_front() {
            a.feed(&packet, *now_ms).unwrap();
            progressed = true;
        }
        if !progressed {
            *now_ms += 25;
        }
        a.tick(*now_ms);
        b.tick(*now_ms);
    }
}

fn connected_pair(now_ms: &mut u64) -> (Endpoint, Endpoint) {
    let (mut client, mut server) = (Endpoint::new(true), Endpoint::new(false));
    client.sctp.start(*now_ms);
    client.collect();
    pump(&mut client, &mut server, now_ms, 10);
    assert!(client.established());
    assert!(server.established());
    (client, server)
}

#[test]
fn crc32c_matches_the_standard_vector() {
    assert_eq!(crc32c(&[b"123456789"]), 0xE306_9283);
    assert_eq!(crc32c(&[b"1234", b"", b"56789"]), 0xE306_9283);
    assert_eq!(crc32c(&[]), 0);
}

#[test]
fn malformed_packets_are_refused() {
    let mut server = Endpoint::new(false);
    assert_eq!(server.feed(&[], 1000), Err(PacketError::TooShort));
    assert_eq!(server.feed(&[0; 8], 1000), Err(PacketError::TooShort));

    let mut bad_crc = [0; 32];
    bad_crc[12] = wire::INIT;
    bad_crc[15] = 20;
    assert_eq!(server.feed(&bad_crc, 1000), Err(PacketError::BadChecksum));

    // A chunk length below the chunk header, and one beyond the packet.
    for length in [2u16, 256] {
        let [hi, lo] = length.to_be_bytes();
        assert_eq!(
            server.feed(&packet(0, &[wire::INIT, 0, hi, lo]), 1000),
            Err(PacketError::BadChunkLength)
        );
    }
}

#[test]
fn messages_cross_a_clean_and_a_lossy_line() {
    let mut now_ms = 1000;
    let (mut client, mut server) = connected_pair(&mut now_ms);

    client.send_message(0, PPID_DCEP, &dcep_open(0, "input"), now_ms);
    pump(&mut client, &mut server, &mut now_ms, 10);
    assert_eq!(server.labels, ["input"]);
    assert!(server.sctp.channel().is_open());
    assert!(client.sctp.channel().is_open());

    let mouse = r#"{"type":"mouse-move","x":100}"#;
    client.send_text(mouse);
    pump(&mut client, &mut server, &mut now_ms, 10);
    assert_eq!(server.messages, [mouse.as_bytes()]);

    let cursor = r#"{"type":"cursor","shape":"pointer"}"#;
    server.send_text(cursor);
    pump(&mut client, &mut server, &mut now_ms, 10);
    server.send_text("");
    pump(&mut client, &mut server, &mut now_ms, 10);
    assert_eq!(client.messages, [cursor.as_bytes(), b""]);

    let big: String = (0..81_920u32)
        .map(|i| char::from(b'A' + (i % 26) as u8))
        .collect();
    for (drop_every, steps) in [(0, 40), (7, 200)] {
        client.messages.clear();
        server.drop_every = drop_every;
        server.send_text(&big);
        server.send_text("ORDER_SENTINEL");
        pump(&mut client, &mut server, &mut now_ms, steps);
        assert_eq!(client.messages.len(), 2);
        assert!(client.messages[0] == big.as_bytes());
        assert_eq!(client.messages[1], b"ORDER_SENTINEL");
    }
    assert!(server.dropped >= 5);

    let too_long = vec![0; DATACHANNEL_MAX_MESSAGE + 1];
    assert_eq!(
        server.sctp.channel().send_binary(&too_long),
        Err(SendError::TooLong)
    );
}

#[test]
fn cookie_echo_is_checked() {
    let mut server = Endpoint::new(false);
    let t0 = 100_000;
    let (vtag, cookie) = server.request_cookie(0x1234_5678, 1000, t0);
    assert!(!server.established());

    let refuse = |server: &mut Endpoint, packet: &[u8], now_ms| {
        assert_eq!(server.feed(packet, now_ms), Err(PacketError::Rejected));
        assert!(!server.established());
    };
    refuse(&mut server, &cookie_echo(vtag ^ 1, &cookie), t0 + 10);
    // The peer's window, then the signature.
    for (at, bit) in [(20, 0x01), (40, 0x80)] {
        let mut tampered = cookie.clone();
        tampered[at] ^= bit;
        refuse(&mut server, &cookie_echo(vtag, &tampered), t0 + 10);
    }
    let echo = cookie_echo(vtag, &cookie);
    refuse(&mut server, &echo, t0 + 60_001);
    refuse(&mut server, &echo, t0 - 1);

    assert_eq!(server.feed(&echo, t0 + 59_999), Ok(()));
    assert!(server.established());

    let shutdown = packet(vtag, &wire::chunk(wire::SHUTDOWN, 0, &[&[0; 4]]));
    assert_eq!(server.feed(&shutdown, t0 + 59_999), Ok(()));
    refuse(&mut server, &echo, t0 + 59_999);
}

#[test]
fn tsns_wrap_and_mismatched_fragments_are_dropped() {
    let now_ms = 5000;
    let mut server = Endpoint::new(false);
    let vtag = server.handshake(0xCAFE_BABE, 0xFFFF_FFFE, now_ms);

    let texts = [b"M0", b"M1", b"M2", b"M3", b"M4"];
    for i in [1, 3, 4, 0, 2] {
        let tsn = 0xFFFF_FFFEu32.wrapping_add(i);
        let packet = data(vtag, tsn, 0, i as u16, WHOLE, texts[i as usize]);
        server.feed(&packet, now_ms).unwrap();
    }
    assert_eq!(server.messages, texts);
    let duplicate = data(vtag, 0xFFFF_FFFE, 0, 0, WHOLE, b"DUP");
    server.feed(&duplicate, now_ms).unwrap();
    assert_eq!(server.messages.len(), 5);

    let fragments: [(u16, u16, u8, &[u8]); 7] = [
        // The wrong stream, which also resets the message in progress.
        (0, 10, BEGIN, b"AAA"),
        (1, 10, END, b"BBB"),
        (0, 10, END, b"CCC"),
        // The wrong stream sequence number.
        (0, 11, BEGIN, b"DDD"),
        (0, 12, END, b"EEE"),
        (0, 13, BEGIN, b"HELLO_"),
        (0, 13, END, b"WORLD"),
    ];
    for (tsn, (stream_id, ssn, flags, payload)) in (3..).zip(fragments) {
        assert_eq!(server.messages.len(), 5);
        server
            .feed(&data(vtag, tsn, stream_id, ssn, flags, payload), now_ms)
            .unwrap();
    }
    assert_eq!(server.messages.len(), 6);
    assert_eq!(server.last_message(), b"HELLO_WORLD");

    // A SACK that claims five gap blocks and has none.
    let cut_short = wire::chunk(
        wire::SACK,
        0,
        &[&[0, 0, 0, 0], &262_144u32.to_be_bytes(), &[0, 5, 0, 0]],
    );
    server.feed(&packet(vtag, &cut_short), now_ms).unwrap();
}

#[test]
fn only_small_heartbeats_are_answered() {
    let now_ms = 5000;
    let mut server = Endpoint::new(false);
    let vtag = server.handshake(0xCAFE_BABE, 1, now_ms);
    for (chunk_len, answers) in [(1188, 0), (1384, 0), (16, 1)] {
        let heartbeat = wire::chunk(wire::HEARTBEAT, 0, &[&vec![0x41; chunk_len - 4]]);
        server.feed(&packet(vtag, &heartbeat), now_ms).unwrap();
        assert_eq!(server.wire.len(), answers);
    }
    assert_eq!(server.wire[0][12], wire::HEARTBEAT_ACK);
}

#[test]
fn data_waits_while_the_transport_is_blocked() {
    let mut now_ms = 2000;
    let (mut client, mut server) = connected_pair(&mut now_ms);
    client.send_message(0, PPID_DCEP, &dcep_open(0, "input"), now_ms);
    pump(&mut client, &mut server, &mut now_ms, 10);
    server.wire.clear();

    server.sctp.set_writable(false);
    server.send_text("WANT_WRITE_RETRY_PAYLOAD");
    for _ in 0..3 {
        server.tick(now_ms);
        assert!(server.wire.is_empty());
    }
    // It goes out as soon as the transport recovers, long before the retransmission timeout.
    server.sctp.set_writable(true);
    server.tick(now_ms);
    assert_eq!(server.wire.len(), 1);
    let packet = server.wire.pop_front().unwrap();
    client.feed(&packet, now_ms).unwrap();
    assert_eq!(client.messages, [b"WANT_WRITE_RETRY_PAYLOAD"]);
}

#[test]
fn a_gap_ack_that_is_taken_back_is_retransmitted() {
    let now_ms = 10_000;
    let mut server = Endpoint::new(false);
    let vtag = server.handshake(0x1122_3344, 100, now_ms);

    server.send_message(0, PPID_STRING, &[b'X'; 2560], now_ms);
    let tsns: Vec<u32> = server.wire.drain(..).map(|p| tsn_of(&p)).collect();
    let first = tsns[0];
    assert_eq!(tsns, [first, first.wrapping_add(1), first.wrapping_add(2)]);

    server
        .feed(&sack(vtag, first, 262_144, &[(2, 2)]), now_ms + 10)
        .unwrap();
    server
        .feed(&sack(vtag, first, 262_144, &[]), now_ms + 20)
        .unwrap();
    server.wire.clear();
    server.tick(now_ms + 250);
    let resent: Vec<u32> = server.wire.iter().map(|p| tsn_of(p)).collect();
    assert_eq!(resent, tsns[1..]);
}

#[test]
fn a_closed_window_is_probed_with_one_packet() {
    let now_ms = 20_000;
    let mut server = Endpoint::new(false);
    let vtag = server.handshake(0x5566_7788, 200, now_ms);

    server.send_message(0, PPID_STRING, b"probe-setup\0", now_ms);
    assert_eq!(server.wire.len(), 1);
    let first = tsn_of(&server.wire.pop_front().unwrap());
    server
        .feed(&sack(vtag, first, 0, &[]), now_ms + 10)
        .unwrap();

    server.send_message(0, PPID_STRING, &[b'Z'; 5000], now_ms + 20);
    assert_eq!(server.wire.len(), 1);
    server.tick(now_ms + 50);
    assert_eq!(server.wire.len(), 1);

    let probe = tsn_of(&server.wire.pop_front().unwrap());
    server
        .feed(&sack(vtag, probe, 65_536, &[]), now_ms + 60)
        .unwrap();
    assert_eq!(server.wire.len(), 4);
}

#[test]
fn the_handshake_advertises_forward_tsn() {
    let (mut client, mut server) = (Endpoint::new(true), Endpoint::new(false));
    client.sctp.start(30_000);
    client.collect();
    assert_eq!(client.wire.len(), 1);
    let init = client.wire.pop_front().unwrap();
    assert_eq!(init[12], wire::INIT);
    server.feed(&init, 30_000).unwrap();
    let init_ack = server.wire.pop_front().unwrap();
    assert_eq!(init_ack[12], wire::INIT_ACK);
    for (packet, min_len) in [(init, 24), (init_ack, 76)] {
        assert!(be16(&packet, 14).unwrap() >= min_len);
        let mut params = &packet[32..];
        let found = std::iter::from_fn(|| {
            let param = wire::Item::split(params)?;
            params = param.rest?;
            Some((u16::from_be_bytes(param.kind), param.value.len()))
        })
        .any(|param| param == (wire::PARAM_FORWARD_TSN_SUPPORTED, 0));
        assert!(found);
    }
}

#[test]
fn answers_go_to_the_input_channel_whichever_opens_first() {
    let mut now_ms = 30_000;
    let input = (0, dcep_open(0, "input"));
    let mouse = (2, dcep_open(0x81, "mouse"));
    for channels in [[&input, &mouse], [&mouse, &input]] {
        let (mut client, mut server) = connected_pair(&mut now_ms);
        for (i, (stream_id, open)) in channels.into_iter().enumerate() {
            client.send_message(*stream_id, PPID_DCEP, open, now_ms);
            pump(&mut client, &mut server, &mut now_ms, 10);
            assert_eq!(server.labels.len(), i + 1);
            let input_is_open = server.labels.iter().any(|label| label == "input");
            assert_eq!(server.sctp.channel().is_open(), input_is_open);
            if !input_is_open {
                assert_eq!(
                    server.sctp.channel().send_text("early"),
                    Err(SendError::NotOpen)
                );
            }
        }
        server.wire.clear();
        server.send_text("cursor");
        server.tick(now_ms);
        assert_eq!(server.wire.len(), 1);
        assert_eq!(server.wire[0][12], wire::DATA);
        assert_eq!(be16(&server.wire[0], 20), Some(0));
    }
}

#[test]
fn whole_messages_overtake_a_gap_and_forward_tsn_closes_it() {
    let now_ms = 30_000;
    let mut s = Endpoint::new(false);
    let vtag = s.handshake(0xABCD_1234, 500, now_ms);
    let unordered = WHOLE | UNORDERED;

    // Chunk 500 is missing. An unordered message passes it, once.
    let early = data(vtag, 501, 2, 0, unordered, b"MOVE_1");
    s.feed(&early, now_ms).unwrap();
    s.feed(&early, now_ms).unwrap();
    assert_eq!(s.messages, [b"MOVE_1"]);
    // So does the next ordered message of another stream, but not the one after a missing one.
    s.feed(&data(vtag, 502, 0, 0, WHOLE, b"CLICK_0"), now_ms)
        .unwrap();
    assert_eq!(s.last_message(), b"CLICK_0");
    s.feed(&data(vtag, 504, 0, 2, WHOLE, b"CLICK_2"), now_ms)
        .unwrap();
    assert_eq!(s.messages.len(), 2);
    // The late chunk is delivered without repeating the others.
    s.feed(&data(vtag, 500, 2, 0, unordered, b"MOVE_0"), now_ms)
        .unwrap();
    assert_eq!(s.messages.len(), 3);
    assert_eq!(s.last_message(), b"MOVE_0");

    // The peer gives up 503, which releases 504.
    s.wire.clear();
    s.feed(&forward_tsn(vtag, 503, &[(0, 1)]), now_ms).unwrap();
    assert_eq!(s.messages.len(), 4);
    assert_eq!(s.last_message(), b"CLICK_2");
    assert_eq!(s.wire.len(), 1);
    assert_eq!(s.wire[0][12], wire::SACK);
    assert_eq!(tsn_of(&s.wire[0]), 504);

    s.feed(&data(vtag, 506, 0, 3, WHOLE, b"CLICK_3"), now_ms)
        .unwrap();
    assert_eq!(s.messages.len(), 5);
    assert_eq!(s.last_message(), b"CLICK_3");
    s.wire.clear();
    s.feed(&forward_tsn(vtag, 505, &[]), now_ms).unwrap();
    assert_eq!(s.messages.len(), 5);
    assert_eq!(s.wire.len(), 1);
    assert_eq!(tsn_of(&s.wire[0]), 506);
}

#[test]
fn a_far_forward_tsn_still_delivers_a_complete_message() {
    let now_ms = 40_000;
    let mut s = Endpoint::new(false);
    let vtag = s.handshake(0x1357_2468, 500, now_ms);
    // These three wrap around the end of the reordering buffer.
    let parts: [(u32, u8, &[u8]); 3] = [
        (511, BEGIN, b"PART1_"),
        (512, 0, b"PART2_"),
        (513, END, b"PART3"),
    ];
    for (tsn, flags, payload) in parts {
        s.feed(&data(vtag, tsn, 0, 0, flags, payload), now_ms)
            .unwrap();
    }
    assert!(s.messages.is_empty());
    s.wire.clear();
    s.feed(&forward_tsn(vtag, 650, &[]), now_ms).unwrap();
    assert_eq!(s.messages, [b"PART1_PART2_PART3"]);
    assert_eq!(s.wire.len(), 1);
    assert_eq!(tsn_of(&s.wire[0]), 650);
}

#[test]
fn an_abandoned_message_is_not_delivered_cut_short() {
    let now_ms = 40_000;
    let mut s = Endpoint::new(false);
    let vtag = s.handshake(0x2468_1357, 500, now_ms);
    s.feed(&data(vtag, 501, 0, 0, BEGIN, b"BEGIN"), now_ms)
        .unwrap();
    s.feed(&data(vtag, 503, 0, 0, END, b"END"), now_ms).unwrap();
    s.feed(&forward_tsn(vtag, 503, &[(0, 0)]), now_ms).unwrap();
    assert!(s.messages.is_empty());
    s.feed(&data(vtag, 504, 0, 1, WHOLE, b"AFTER"), now_ms)
        .unwrap();
    assert_eq!(s.messages, [b"AFTER"]);
}

#[test]
fn an_ordered_stream_does_not_wait_for_another_one() {
    let now_ms = 40_000;
    // The first message arrives before or after the missing chunk of the mouse stream.
    for (first_tsn, mouse_tsn) in [(501, 500), (500, 501)] {
        let mut s = Endpoint::new(false);
        let vtag = s.handshake(0x9988_7766, 500, now_ms);
        s.feed(&data(vtag, 502, 0, 1, WHOLE, b"SSN_1"), now_ms)
            .unwrap();
        assert!(s.messages.is_empty());
        s.feed(&data(vtag, first_tsn, 0, 0, WHOLE, b"SSN_0"), now_ms)
            .unwrap();
        assert_eq!(s.messages, [b"SSN_0", b"SSN_1"]);
        let mouse = data(vtag, mouse_tsn, 2, 0, WHOLE | UNORDERED, b"MOUSE");
        s.feed(&mouse, now_ms).unwrap();
        assert_eq!(s.messages, [b"SSN_0", b"SSN_1", b"MOUSE"]);
    }
}

/// Not in the original, whose caller polled: the deadlines, and the end of the association.
#[test]
fn timeouts_and_closing_are_reported() {
    let mut client = Endpoint::new(true);
    assert_eq!(client.sctp.next_timeout(), None);
    client.sctp.start(1000);
    client.collect();
    for at in [1200, 1600, 2400, 3400, 4400] {
        assert_eq!(client.sctp.next_timeout(), Some(at));
        client.wire.clear();
        client.tick(at - 1);
        assert!(client.wire.is_empty());
        client.tick(at);
        assert_eq!(client.wire.len(), 1);
    }

    let mut server = Endpoint::new(false);
    let vtag = server.handshake(7, 500, 1000);
    assert_eq!(server.sctp.next_timeout(), None);
    server
        .feed(&data(vtag, 500, 0, 0, WHOLE, b"x"), 2000)
        .unwrap();
    assert_eq!(server.sctp.next_timeout(), Some(2020));
    server.tick(2020);
    assert_eq!(server.wire.len(), 1);
    assert_eq!(server.sctp.next_timeout(), None);
    server.send_message(0, PPID_STRING, b"y", 3000);
    assert_eq!(server.sctp.next_timeout(), Some(3200));

    let abort = packet(0, &wire::chunk(wire::ABORT, 0, &[]));
    server.sctp.handle_packet(&abort, 3100).unwrap();
    server.sctp.handle_packet(&abort, 3100).unwrap();
    assert_eq!(server.sctp.poll_event(), Some(Event::Closed));
    assert_eq!(server.sctp.poll_event(), None);
    assert_eq!(server.sctp.next_timeout(), None);
    assert!(!server.established());
}

/// Not in the original: what bounds the packets of a caller that stops taking them.
#[test]
fn waiting_packets_are_bounded() {
    let mut server = Endpoint::new(false);
    let vtag = server.handshake(7, 500, 1000);
    let heartbeat = packet(vtag, &wire::chunk(wire::HEARTBEAT, 0, &[&[1; 8]]));
    for _ in 0..2 * MAX_WAITING_PACKETS {
        server.sctp.handle_packet(&heartbeat, 1000).unwrap();
    }
    server.collect();
    assert_eq!(server.wire.len(), MAX_WAITING_PACKETS);
}

#[test]
fn the_send_queue_is_bounded() {
    let mut now_ms = 1000;
    let (mut client, mut server) = connected_pair(&mut now_ms);
    client.send_message(0, PPID_DCEP, &dcep_open(0, "input"), now_ms);
    pump(&mut client, &mut server, &mut now_ms, 10);
    let channel = server.sctp.channel();
    for _ in 0..32 {
        channel.send_text("").unwrap();
    }
    assert_eq!(channel.send_text(""), Err(SendError::QueueFull));
    server.tick(now_ms);
    let half = vec![0; DATACHANNEL_MAX_MESSAGE];
    channel.send_binary(&half).unwrap();
    channel.send_binary(&half).unwrap();
    assert_eq!(channel.send_binary(&[0]), Err(SendError::QueueFull));
}
