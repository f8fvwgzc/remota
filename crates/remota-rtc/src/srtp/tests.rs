use aes::Aes128;
use aes::cipher::{KeyInit, StreamCipher};
use zeroize::Zeroizing;

use super::*;
use crate::crypto::{hex, hmac_sha1};

/// The key derivation example of RFC 3711 appendix B.3.
const MASTER: &str = "e1f97a0d3e018be0d64fa32c06de41390ec675ad498afeebb6960b3aabe6";
const CIPHER_KEY: &str = "c61e7a93744f39ee10734afe3ff7a087";
const AUTH_KEY: &str = "cebe321f6ff7716b6fd4ab49af256a156d38baa4";
const CIPHER_SALT: &str = "30cbbc08863d8c85d49db34a9ae1";

fn array<const N: usize>(text: &str) -> [u8; N] {
    hex(text).try_into().expect("length")
}

fn cipher(key: &str) -> Aes128 {
    Aes128::new(&array::<16>(key).into())
}

/// A session that can read what it wrote itself.
fn session(master: &str) -> Srtp {
    let key = Zeroizing::new(array(master));
    Srtp::new(&SrtpKeys {
        local: key.clone(),
        remote: key,
    })
}

fn rtp(ssrc: u32, seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, 0xE8];
    packet.extend(seq.to_be_bytes());
    packet.extend(90_000u32.to_be_bytes());
    packet.extend(ssrc.to_be_bytes());
    packet.extend(payload);
    packet
}

fn sender_report(ssrc: u32, fill: u8) -> Vec<u8> {
    let mut packet = vec![0x80, 200, 0, 6];
    packet.extend(ssrc.to_be_bytes());
    packet.extend((8..28).map(|i| fill.wrapping_add(i)));
    packet
}

type Protect = fn(&Srtp, &mut [u8], usize) -> Result<usize>;
type Unprotect = fn(&Srtp, &mut [u8]) -> Result<usize>;

fn protect(op: Protect, session: &Srtp, packet: &[u8]) -> Result<Vec<u8>> {
    let mut buf = packet.to_vec();
    buf.resize(packet.len() + RTCP_TRAILER_LEN, 0);
    let len = op(session, &mut buf, packet.len())?;
    buf.truncate(len);
    Ok(buf)
}

fn unprotect(op: Unprotect, session: &Srtp, packet: &[u8]) -> Result<Vec<u8>> {
    let mut buf = packet.to_vec();
    match op(session, &mut buf) {
        Ok(len) => buf.truncate(len),
        Err(e) => {
            assert_eq!(buf, packet, "a rejected packet was changed");
            return Err(e);
        }
    }
    Ok(buf)
}

fn protect_rtp(session: &Srtp, packet: &[u8]) -> Result<Vec<u8>> {
    protect(Srtp::protect_rtp, session, packet)
}

fn unprotect_rtp(session: &Srtp, packet: &[u8]) -> Result<Vec<u8>> {
    unprotect(Srtp::unprotect_rtp, session, packet)
}

fn protect_rtcp(session: &Srtp, packet: &[u8]) -> Result<Vec<u8>> {
    protect(Srtp::protect_rtcp, session, packet)
}

fn unprotect_rtcp(session: &Srtp, packet: &[u8]) -> Result<Vec<u8>> {
    unprotect(Srtp::unprotect_rtcp, session, packet)
}

fn flipped(packet: &[u8], at: usize) -> Vec<u8> {
    let mut packet = packet.to_vec();
    packet[at] ^= 1;
    packet
}

/// Every operation in `srtp.txt` gives what the C code gave.
#[test]
fn matches_the_recorded_original() {
    let recording = include_str!("../../tests/golden/dtls-srtp/srtp.txt");
    let mut current = None;
    let mut replayed = 0;
    for line in recording.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<&str> = line.split(' ').collect();
        let [name, spare, packet, expected] = fields[..] else {
            current = Some(session(line.strip_prefix("key ").expect("a key line")));
            continue;
        };
        let session = current.as_ref().expect("a key line comes first");
        let packet = if packet == "empty" {
            vec![]
        } else {
            hex(packet)
        };
        let mut buf = packet.clone();
        buf.resize(packet.len() + spare.parse::<usize>().expect("number"), 0xEE);
        let before = buf.clone();

        let result = match name {
            "protect_rtp" => session.protect_rtp(&mut buf, packet.len()),
            "protect_rtcp" => session.protect_rtcp(&mut buf, packet.len()),
            "unprotect_rtp" => session.unprotect_rtp(&mut buf),
            "unprotect_rtcp" => session.unprotect_rtcp(&mut buf),
            _ => panic!("unknown operation {name}"),
        };
        match result {
            Ok(len) => assert_eq!(buf[..len], hex(expected), "{line}"),
            Err(SrtpError) => {
                assert_eq!(expected, "-", "{line}");
                assert_eq!(buf, before, "{line}");
            }
        }
        replayed += 1;
    }
    assert_eq!(replayed, 780);
}

#[test]
fn key_stream_matches_rfc_3711_b2() {
    let salt = array("f0f1f2f3f4f5f6f7f8f9fafbfcfd");
    let mut blocks = [0; 48];
    key_stream(
        &cipher("2b7e151628aed2a6abf7158809cf4f3c"),
        counter_block(&salt),
    )
    .apply_keystream(&mut blocks);
    let expected = "e03ead0935c95e80e166b16dd92b4eb4\
                    d23513162b02d0f72a43a2fe4a5f97ab\
                    41e95b3bb0a2e8dd477901e4fca894c0";
    assert_eq!(blocks[..], hex(expected));
}

#[test]
fn derived_keys_match_rfc_3711_b3() {
    let (prf, salt) = (cipher(&MASTER[..32]), array(&MASTER[32..]));
    assert_eq!(kdf::<16>(&prf, &salt, 0)[..], hex(CIPHER_KEY));
    assert_eq!(kdf::<20>(&prf, &salt, 1)[..], hex(AUTH_KEY));
    assert_eq!(kdf::<14>(&prf, &salt, 2)[..], hex(CIPHER_SALT));
}

/// Encrypts and signs one packet by hand from the RFC's session keys.
#[test]
fn packet_matches_keys_from_rfc_3711_b3() {
    let mut packet = rtp(0xCAFE_BABE, 0x1234, &[0xAB; 16]);
    let protected = protect_rtp(&session(MASTER), &packet).expect("protect");

    let mut iv = [0; 16];
    iv[..14].copy_from_slice(&hex(CIPHER_SALT));
    xor(&mut iv[4..], &[0xCA, 0xFE, 0xBA, 0xBE]);
    xor(&mut iv[12..], &[0x12, 0x34]);
    key_stream(&cipher(CIPHER_KEY), iv).apply_keystream(&mut packet[12..]);
    let mut signed = packet.clone();
    signed.extend([0; 4]);
    packet.extend(&hmac_sha1(&hex(AUTH_KEY), &signed)[..10]);

    assert_eq!(protected, packet);
    let plain = unprotect_rtp(&session(MASTER), &protected).expect("unprotect");
    assert_eq!(plain, rtp(0xCAFE_BABE, 0x1234, &[0xAB; 16]));
}

/// The reference packet of Cisco's libsrtp, which browsers use.
#[test]
fn packet_matches_libsrtp() {
    let plain = hex("800f1234decafbadcafebabeabababababababababababababababab");
    let protected = protect_rtp(&session(MASTER), &plain).expect("protect");
    let expected = "800f1234decafbadcafebabe4e55dc4ce79978d88ca4d215949d2402b78d6acc99ea179b8dbb";
    assert_eq!(protected, hex(expected));
}

#[test]
fn key_stream_does_not_depend_on_chunk_sizes() {
    let aes = cipher("112233445566778899aabbccddeeff10");
    let iv = array("a0a1a2a3a4a5a6a7a8a9aaabacadaeaf");
    let plain: Vec<u8> = (0..4096usize).map(|i| (i * 73 + 19) as u8).collect();

    let mut whole = plain.clone();
    key_stream(&aes, iv).apply_keystream(&mut whole);
    let mut chunked = plain;
    let mut stream = key_stream(&aes, iv);
    let (first, rest) = chunked.split_at_mut(7);
    let (second, third) = rest.split_at_mut(1600);
    for chunk in [first, second, third] {
        stream.apply_keystream(chunk);
    }
    assert_eq!(whole, chunked);
}

#[test]
fn rtp_round_trip_tamper_and_replay() {
    let (tx, rx) = (session(MASTER), session(MASTER));
    let plain = rtp(0x1234_5678, 1, b"Hello SRTP!");
    let protected = protect_rtp(&tx, &plain).expect("protect");
    assert_eq!(protected.len(), plain.len() + RTP_TRAILER_LEN);
    assert_eq!(protected[..12], plain[..12]);
    assert_ne!(protected[12..plain.len()], plain[12..]);

    // The header, the payload and the tag.
    for at in [5, 12, protected.len() - 1] {
        assert!(unprotect_rtp(&rx, &flipped(&protected, at)).is_err());
    }
    assert_eq!(unprotect_rtp(&rx, &protected), Ok(plain));
    assert_eq!(unprotect_rtp(&rx, &protected), Err(SrtpError));
}

#[test]
fn csrcs_and_extension_stay_readable() {
    let (tx, rx) = (session(MASTER), session(MASTER));
    let mut plain = rtp(0x1122_3344, 42, &hex("aabbcc00aabbcc01"));
    plain[0] = 0x92;
    plain.extend(hex("bede00021200052100010000"));
    assert_eq!(plain.len(), 32);
    plain.extend(b"CSRC + RFC 8285 extension payload!");

    let protected = protect_rtp(&tx, &plain).expect("protect");
    assert_eq!(protected[..32], plain[..32]);
    assert_ne!(protected[32..plain.len()], plain[32..]);
    assert_eq!(unprotect_rtp(&rx, &protected), Ok(plain));

    let header_only = rtp(0x1122_3344, 43, &[]);
    let protected = protect_rtp(&tx, &header_only).expect("protect");
    assert_eq!(protected.len(), 22);
    assert_eq!(unprotect_rtp(&rx, &protected), Ok(header_only));
}

#[test]
fn malformed_packets_are_rejected() {
    let session = session(MASTER);
    let mut packet = [0; 24];
    // Version 1; 15 CSRCs in 24 bytes; an extension of 32 words in 24 bytes.
    for (first, extension_words) in [(0x40, 0), (0x8F, 0), (0x90, 0x20)] {
        packet[0] = first;
        packet[15] = extension_words;
        assert_eq!(protect_rtp(&session, &packet), Err(SrtpError));
    }
    for len in 0..40 {
        assert!(unprotect_rtp(&session, &vec![0x80; len]).is_err());
        assert!(unprotect_rtcp(&session, &vec![0x80; len]).is_err());
    }
}

#[test]
fn trailer_needs_room() {
    let session = session(MASTER);
    let (rtp, rtcp) = (rtp(1, 1, b"x"), sender_report(1, 0));
    let mut buf = rtp.clone();
    buf.extend([0; RTP_TRAILER_LEN]);
    let end = buf.len();
    assert!(session.protect_rtp(&mut buf[..end - 1], rtp.len()).is_err());
    assert_eq!(session.protect_rtp(&mut buf, rtp.len()), Ok(end));
    assert!(session.protect_rtp(&mut buf, end + 1).is_err());

    let mut buf = rtcp.clone();
    buf.extend([0; RTCP_TRAILER_LEN]);
    let end = buf.len();
    assert!(
        session
            .protect_rtcp(&mut buf[..end - 1], rtcp.len())
            .is_err()
    );
    assert_eq!(session.protect_rtcp(&mut buf, rtcp.len()), Ok(end));
}

#[test]
fn sequence_numbers_wrap() {
    let (tx, rx) = (session(MASTER), session(MASTER));
    let packets = [65533, 65534, 65535, 0, 1].map(|seq| rtp(0x2233_4455, seq, &[7; 16]));
    let protected = packets
        .each_ref()
        .map(|p| protect_rtp(&tx, p).expect("protect"));
    for i in [1, 2, 3, 4, 0] {
        assert_eq!(
            unprotect_rtp(&rx, &protected[i]).as_ref(),
            Ok(&packets[i]),
            "{i}"
        );
    }
    // Sequence number 0 belongs to the second round, which a new receiver cannot know.
    assert!(unprotect_rtp(&session(MASTER), &protected[3]).is_err());
}

#[test]
fn rtp_replay_window_is_64_packets() {
    let (tx, rx) = (session(MASTER), session(MASTER));
    let packets: Vec<_> = (99..=163).map(|seq| rtp(3, seq, &[seq as u8; 8])).collect();
    let protected: Vec<_> = packets
        .iter()
        .map(|p| protect_rtp(&tx, p).expect("protect"))
        .collect();
    let receive = |seq: usize| unprotect_rtp(&rx, &protected[seq - 99]);

    assert_eq!(receive(163).as_ref(), Ok(&packets[64]));
    assert!(receive(163).is_err());
    assert!(receive(99).is_err(), "too old");
    assert_eq!(receive(100).as_ref(), Ok(&packets[1]));
    assert!(receive(100).is_err());
    for seq in [130, 162, 101] {
        assert_eq!(receive(seq).as_ref(), Ok(&packets[seq - 99]));
    }
}

#[test]
fn rtcp_tamper_and_replay_window() {
    let (tx, rx) = (session(MASTER), session(MASTER));
    let packets: Vec<_> = (0..66).map(|i| sender_report(5, i)).collect();
    let protected: Vec<_> = packets
        .iter()
        .map(|p| protect_rtcp(&tx, p).expect("protect"))
        .collect();
    for (i, (protected, plain)) in protected.iter().zip(&packets).enumerate() {
        assert_eq!(protected.len(), plain.len() + RTCP_TRAILER_LEN);
        assert_eq!(protected[..8], plain[..8]);
        assert_ne!(protected[8..28], plain[8..]);
        assert_eq!(protected[28..32], (ENCRYPTED | i as u32).to_be_bytes());
    }

    // The header, the report, the index and the tag.
    for at in [1, 10, 31, 41] {
        assert!(unprotect_rtcp(&rx, &flipped(&protected[0], at)).is_err());
    }
    let receive = |i: usize| unprotect_rtcp(&rx, &protected[i]);
    assert_eq!(receive(65).as_ref(), Ok(&packets[65]));
    assert!(receive(65).is_err());
    assert!(receive(1).is_err(), "too old");
    assert_eq!(receive(2).as_ref(), Ok(&packets[2]));
    assert!(receive(2).is_err());
}

#[test]
fn a_sequence_number_is_never_encrypted_twice() {
    let tx = session(MASTER);
    assert!(protect_rtp(&tx, &rtp(0xDEAD_BEEF, 42, b"first")).is_ok());
    assert!(protect_rtp(&tx, &rtp(0xDEAD_BEEF, 42, b"second")).is_err());
}

#[test]
fn unencrypted_rtcp_is_refused() {
    let (tx, rx) = (session(MASTER), session(MASTER));
    let (prf, salt) = (cipher(&MASTER[..32]), array(&MASTER[32..]));
    let auth_key = kdf::<20>(&prf, &salt, LABEL_RTCP + 1);

    let mut packet = sender_report(6, 0);
    packet.extend(1u32.to_be_bytes());
    let tag = hmac_sha1(&*auth_key, &packet);
    packet.extend(&tag[..10]);
    assert_eq!(unprotect_rtcp(&rx, &packet), Err(SrtpError));

    let plain = sender_report(6, 0);
    let protected = protect_rtcp(&tx, &plain).expect("protect");
    assert_eq!(unprotect_rtcp(&rx, &protected), Ok(plain));
}

#[test]
fn each_direction_tracks_16_ssrcs() {
    let (tx, other_tx, rx) = (session(MASTER), session(MASTER), session(MASTER));
    for ssrc in 0..16 {
        let sent = protect_rtp(&tx, &rtp(ssrc, 1, b"x")).expect("protect");
        assert!(unprotect_rtp(&rx, &sent).is_ok());
        let sent = protect_rtcp(&tx, &sender_report(ssrc, 0)).expect("protect");
        assert!(unprotect_rtcp(&rx, &sent).is_ok());
    }
    assert!(protect_rtp(&tx, &rtp(16, 1, b"x")).is_err());
    assert!(protect_rtcp(&tx, &sender_report(16, 0)).is_err());

    let sent = protect_rtp(&other_tx, &rtp(16, 1, b"x")).expect("protect");
    assert!(unprotect_rtp(&rx, &sent).is_err());
    let sent = protect_rtcp(&other_tx, &sender_report(16, 0)).expect("protect");
    assert!(unprotect_rtcp(&rx, &sent).is_err());
    assert!(protect_rtp(&tx, &rtp(15, 2, b"x")).is_ok());
}
