//! The original's `test_stun.c`, and a replay of what the original did with generated packets.

use serde_json::Value;

use super::*;

const LOCAL: Credentials<'static> = Credentials {
    local_ufrag: "locufrag",
    local_pwd: "localpassword123456789012",
    remote_ufrag: "peerufrg",
    remote_pwd: "remotepassword1234567890",
};
const ID: TransactionId = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
const SENT_ID: TransactionId = [11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22];
const TIE_BREAKER: u64 = 0x0102_0304_0506_0708;

/// The same session as the peer sees it.
fn peer_of(c: Credentials<'_>) -> Credentials<'_> {
    Credentials {
        local_ufrag: c.remote_ufrag,
        local_pwd: c.remote_pwd,
        remote_ufrag: c.local_ufrag,
        remote_pwd: c.local_pwd,
    }
}

fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

fn peer_addr() -> SocketAddr {
    addr("127.0.0.1:51234")
}

fn sent(id: TransactionId, dest: SocketAddr) -> [Option<Transaction>; 1] {
    [Some(Transaction {
        id,
        dest,
        sent_us: 0,
    })]
}

fn receive(packet: &[u8]) -> Result<StunMessage, StunError> {
    receive_from(packet, peer_addr())
}

fn receive_from(packet: &[u8], from: SocketAddr) -> Result<StunMessage, StunError> {
    handle_packet(packet, from, &LOCAL, &sent(SENT_ID, peer_addr()))
}

fn request() -> Vec<u8> {
    build_binding_request(&peer_of(LOCAL), TIE_BREAKER, &ID).unwrap()
}

/// `request()` without its 8-byte fingerprint.
fn unfinished_request() -> Vec<u8> {
    let mut message = request();
    message.truncate(message.len() - 8);
    message
}

fn push_integrity(message: &mut Vec<u8>, pwd: &str, integrity: Integrity) {
    let digest = integrity.digest(message, pwd);
    push_attribute(message, integrity.attribute(), &digest);
}

fn push_fingerprint(message: &mut Vec<u8>) {
    set_length(message, 8);
    let value = fingerprint(message);
    push_attribute(message, ATTR_FINGERPRINT, &value);
}

fn finish(mut message: Vec<u8>) -> Vec<u8> {
    set_length(&mut message, 0);
    message
}

fn response_to(id: TransactionId, pwd: &str, integrity: &[Integrity]) -> Vec<u8> {
    let mut message = new_message(BINDING_RESPONSE, &id);
    for &integrity in integrity {
        push_integrity(&mut message, pwd, integrity);
    }
    push_fingerprint(&mut message);
    message
}

fn error_response(code: u16, pwd: Option<&str>) -> Vec<u8> {
    let mut message = new_message(BINDING_ERROR_RESPONSE, &SENT_ID);
    push_attribute(
        &mut message,
        ATTR_ERROR_CODE,
        &[0, 0, (code / 100) as u8, (code % 100) as u8],
    );
    if let Some(pwd) = pwd {
        push_integrity(&mut message, pwd, Integrity::Sha1);
    }
    push_fingerprint(&mut message);
    message
}

/// The response the engine would send back, and whether the peer nominated the pair.
#[track_caller]
fn accepted(result: Result<StunMessage, StunError>) -> (Vec<u8>, bool) {
    match result {
        Ok(StunMessage::BindingRequest {
            use_candidate,
            response,
        }) => (response, use_candidate),
        other => panic!("not an accepted request: {other:?}"),
    }
}

#[test]
fn classifies_packets() {
    for (packet, kind) in [
        ([0x00, 0x01], PacketKind::Stun),
        ([0x16, 0xFE], PacketKind::Dtls),
        ([0x80, 0x60], PacketKind::Rtp),
        // Payload type 72 without and 104 with the marker bit look close to RTCP but are not.
        ([0x80, 0x48], PacketKind::Rtp),
        ([0x80, 0xE8], PacketKind::Rtp),
        ([0x80, 0xC8], PacketKind::Rtcp),
        ([0x80, 0xC0], PacketKind::Rtcp),
        ([0x80, 0xDF], PacketKind::Rtcp),
        ([0x40, 0x00], PacketKind::Unknown),
    ] {
        assert_eq!(classify_packet(&packet), kind, "{packet:02x?}");
    }
    assert_eq!(classify_packet(&[0x00]), PacketKind::Unknown);
}

#[test]
fn answers_a_valid_request() {
    let request = request();
    assert_eq!(classify_packet(&request), PacketKind::Stun);
    let (response, use_candidate) = accepted(receive(&request));
    assert!(!use_candidate);
    assert_eq!(response.len(), 64);
    assert_eq!(response[..2], [0x01, 0x01]);
    assert_eq!(response[8..20], ID);
    // XOR-MAPPED-ADDRESS decodes back to 127.0.0.1:51234.
    assert_eq!(response[20..26], [0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
    let port = u16::from_be_bytes([response[26], response[27]]) ^ 0x2112;
    assert_eq!(port, 51234);
    let ip: Vec<u8> = response[28..32]
        .iter()
        .zip([0x21, 0x12, 0xA4, 0x42])
        .map(|(a, b)| a ^ b)
        .collect();
    assert_eq!(ip, [127, 0, 0, 1]);
    assert_eq!(response[60..], fingerprint(&response[..56]));
}

#[test]
fn rejects_malformed_and_unauthenticated_requests() {
    let valid = request();
    assert_eq!(receive(&valid[..19]), Err(StunError::Malformed));
    let mut truncated = valid[..24].to_vec();
    truncated[2..4].copy_from_slice(&[0, 100]);
    assert_eq!(receive(&truncated), Err(StunError::Malformed));
    truncated[2..4].copy_from_slice(&[0, 2]);
    assert_eq!(receive(&truncated), Err(StunError::Malformed));

    let bare = new_message(BINDING_REQUEST, &ID);
    assert_eq!(receive(&bare), Err(StunError::BadIntegrity));

    let mut unsigned = bare.clone();
    push_attribute(&mut unsigned, ATTR_USERNAME, b"locufrag:peerufrg");
    assert_eq!(
        receive(&finish(unsigned.clone())),
        Err(StunError::BadIntegrity)
    );

    push_attribute(&mut unsigned, ATTR_MESSAGE_INTEGRITY, &[0; 16]);
    assert_eq!(receive(&finish(unsigned)), Err(StunError::BadIntegrity));

    let stranger = Credentials {
        local_ufrag: "wrongufr",
        ..peer_of(LOCAL)
    };
    let wrong_user = build_binding_request(&stranger, TIE_BREAKER, &ID).unwrap();
    assert_eq!(receive(&wrong_user), Err(StunError::WrongUsername));

    let mut bad_fingerprint = valid.clone();
    *bad_fingerprint.last_mut().unwrap() ^= 1;
    assert_eq!(receive(&bad_fingerprint), Err(StunError::BadFingerprint));

    let mut bad_integrity = valid.clone();
    bad_integrity[valid.len() - 12] ^= 0xFF;
    assert_eq!(receive(&bad_integrity), Err(StunError::BadIntegrity));
}

#[test]
fn a_nomination_after_the_integrity_is_ignored() {
    let mut late = unfinished_request();
    push_attribute(&mut late, ATTR_USE_CANDIDATE, &[]);
    let (response, use_candidate) = accepted(receive(&finish(late)));
    assert_eq!((response.len(), use_candidate), (64, false));

    let mut signed = new_message(BINDING_REQUEST, &ID);
    push_attribute(&mut signed, ATTR_USERNAME, b"locufrag:peerufrg");
    push_attribute(&mut signed, ATTR_USE_CANDIDATE, &[]);
    sign(&mut signed, LOCAL.local_pwd, Integrity::Sha1);
    assert!(accepted(receive(&signed)).1);
}

#[test]
fn accepts_only_authentic_responses_to_our_requests() {
    let sha1 = [Integrity::Sha1];
    let valid = response_to(SENT_ID, LOCAL.remote_pwd, &sha1);
    assert_eq!(
        receive(&valid),
        Ok(StunMessage::BindingResponse { transaction: 0 })
    );
    let elsewhere = addr("127.0.0.1:59999");
    assert_eq!(
        receive_from(&valid, elsewhere),
        Err(StunError::UnknownTransaction)
    );
    let unknown = response_to([99; 12], LOCAL.remote_pwd, &sha1);
    assert_eq!(receive(&unknown), Err(StunError::UnknownTransaction));
    let unsigned = response_to(SENT_ID, LOCAL.remote_pwd, &[]);
    assert_eq!(receive(&unsigned), Err(StunError::BadFingerprint));
    let forged = response_to(SENT_ID, "wrongpassword12345678901", &sha1);
    assert_eq!(receive(&forged), Err(StunError::BadIntegrity));
}

#[test]
fn an_all_zero_transaction_never_matches() {
    let response = response_to([0; 12], LOCAL.remote_pwd, &[Integrity::Sha1]);
    let expected = sent([0; 12], peer_addr());
    let result = handle_packet(&response, peer_addr(), &LOCAL, &expected);
    assert_eq!(result, Err(StunError::UnknownTransaction));
}

#[test]
fn sha256_integrity_is_verified_and_echoed() {
    let mut both = unfinished_request();
    push_integrity(&mut both, LOCAL.local_pwd, Integrity::Sha256);
    let digest_at = both.len() - 32;
    push_fingerprint(&mut both);
    assert_eq!(accepted(receive(&both)).0.len(), 76);

    // A valid SHA-1 does not excuse a wrong SHA-256.
    let mut tampered = both[..both.len() - 8].to_vec();
    tampered[digest_at] ^= 0x80;
    push_fingerprint(&mut tampered);
    assert_eq!(receive(&tampered), Err(StunError::BadIntegrity));

    *both.last_mut().unwrap() ^= 1;
    assert_eq!(receive(&both), Err(StunError::BadFingerprint));

    let mut only = new_message(BINDING_REQUEST, &ID);
    push_attribute(&mut only, ATTR_USERNAME, b"locufrag:peerufrg");
    sign(&mut only, LOCAL.local_pwd, Integrity::Sha256);
    let (response, _) = accepted(receive(&only));
    assert_eq!(response.len(), 76);
    // The peer accepts the echoed response.
    let result = handle_packet(
        &response,
        peer_addr(),
        &peer_of(LOCAL),
        &sent(ID, peer_addr()),
    );
    assert_eq!(result, Ok(StunMessage::BindingResponse { transaction: 0 }));

    only.truncate(only.len() - 8);
    *only.last_mut().unwrap() ^= 1;
    push_fingerprint(&mut only);
    assert_eq!(receive(&only), Err(StunError::BadIntegrity));

    let mut response = response_to(
        SENT_ID,
        LOCAL.remote_pwd,
        &[Integrity::Sha1, Integrity::Sha256],
    );
    assert_eq!(
        receive(&response),
        Ok(StunMessage::BindingResponse { transaction: 0 })
    );
    response.truncate(response.len() - 8);
    *response.last_mut().unwrap() ^= 0x40;
    push_fingerprint(&mut response);
    assert_eq!(receive(&response), Err(StunError::BadIntegrity));
}

#[test]
fn only_an_authentic_403_revokes_consent() {
    let revoked = error_response(403, Some(LOCAL.remote_pwd));
    assert_eq!(
        receive(&revoked),
        Ok(StunMessage::BindingError {
            transaction: 0,
            code: 403
        })
    );
    let elsewhere = addr("127.0.0.1:59999");
    assert_eq!(
        receive_from(&revoked, elsewhere),
        Err(StunError::UnknownTransaction)
    );
    assert_eq!(
        receive(&error_response(403, None)),
        Err(StunError::BadFingerprint)
    );
    let forged = error_response(403, Some("wrongpassword12345678901"));
    assert_eq!(receive(&forged), Err(StunError::BadIntegrity));
    assert_eq!(
        receive(&error_response(700, Some(LOCAL.remote_pwd))),
        Err(StunError::Malformed)
    );
}

#[test]
fn credentials_may_be_256_characters() {
    let [lu, lp, ru, rp] = ["L", "P", "R", "Q"].map(|c| c.repeat(256));
    let local = Credentials {
        local_ufrag: &lu,
        local_pwd: &lp,
        remote_ufrag: &ru,
        remote_pwd: &rp,
    };
    let request = build_binding_request(&peer_of(local), TIE_BREAKER, &ID).unwrap();
    assert!(request.len() > 512);
    let (response, _) = accepted(handle_packet(&request, peer_addr(), &local, &[]));
    assert_eq!(response.len(), 64);
}

#[test]
fn maps_ipv6_and_ipv4_mapped_addresses() {
    let from = addr("[fd7a:115c:a1e0::1234:5678]:54321");
    let (response, _) = accepted(receive_from(&request(), from));
    assert_eq!(response.len(), 76);
    assert_eq!(response[20..26], [0x00, 0x20, 0x00, 20, 0x00, 0x02]);
    assert_eq!(
        u16::from_be_bytes([response[26], response[27]]) ^ 0x2112,
        54321
    );
    let mask = [0x21, 0x12, 0xA4, 0x42].into_iter().chain(ID);
    let ip: Vec<u8> = response[28..44]
        .iter()
        .zip(mask)
        .map(|(a, b)| a ^ b)
        .collect();
    let IpAddr::V6(expected) = from.ip() else {
        unreachable!()
    };
    assert_eq!(ip, expected.octets());
    assert_eq!(response[72..], fingerprint(&response[..68]));

    let sha256 = build_binding_response(&ID, from, LOCAL.local_pwd, Integrity::Sha256).unwrap();
    assert_eq!(sha256.len(), 88);
    let result = handle_packet(&sha256, from, &peer_of(LOCAL), &sent(ID, from));
    assert_eq!(result, Ok(StunMessage::BindingResponse { transaction: 0 }));

    let mapped = addr("[::ffff:100.64.1.2]:41234");
    let plain = addr("100.64.1.2:41234");
    let respond = |to| build_binding_response(&ID, to, LOCAL.local_pwd, Integrity::Sha1);
    assert_eq!(respond(mapped).unwrap().len(), 64);
    assert_eq!(respond(mapped), respond(plain));
    assert_eq!(
        build_binding_response(&ID, plain, "", Integrity::Sha1),
        None
    );

    assert!(same_address(plain, mapped));
    assert!(!same_address(plain, from));
}

#[test]
fn recognises_tailscale_addresses() {
    for (ip, expected) in [
        ("100.64.0.0", true),
        ("100.127.255.255", true),
        ("100.63.255.255", false),
        ("100.128.0.0", false),
        ("192.168.1.2", false),
        ("::ffff:100.101.102.103", true),
        ("::ffff:10.0.0.1", false),
        ("::100.64.0.1", false),
        ("fd7a:115c:a1e0::1", true),
        ("fd7a:115c:a1e0:ffff::1", true),
        ("fd7a:115c:a1e1::1", false),
        ("fe80::1", false),
    ] {
        assert_eq!(is_tailscale_ip(ip.parse().unwrap()), expected, "{ip}");
    }
}

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex_id(value: &Value) -> TransactionId {
    unhex(value.as_str().unwrap()).try_into().unwrap()
}

/// `[ip, port, scope]`
fn recorded_addr(value: &Value) -> SocketAddr {
    let ip = value[0].as_str().unwrap().parse().unwrap();
    let port = u16::try_from(value[1].as_u64().unwrap()).unwrap();
    let mut addr = SocketAddr::new(ip, port);
    if let SocketAddr::V6(v6) = &mut addr {
        v6.set_scope_id(u32::try_from(value[2].as_u64().unwrap()).unwrap());
    }
    addr
}

/// The original's return value and output parameters: status or response length, is-request,
/// use-candidate, is-response, matched transaction, error code, response.
fn recorded_form(result: Result<StunMessage, StunError>) -> Value {
    let status = |code: i32| serde_json::json!([code, 0, 0, 0, -1, 0, ""]);
    match result {
        Err(StunError::Malformed) => status(-1),
        Err(StunError::WrongUsername) => status(-2),
        Err(StunError::BadIntegrity) => status(-3),
        Err(StunError::BadFingerprint) => status(-4),
        Err(StunError::UnknownTransaction) => status(-5),
        Ok(StunMessage::Ignored) => status(0),
        Ok(StunMessage::BindingRequest {
            use_candidate,
            response,
        }) => serde_json::json!([
            response.len(),
            1,
            u8::from(use_candidate),
            0,
            -1,
            0,
            hex(&response)
        ]),
        Ok(StunMessage::BindingResponse { transaction }) => {
            serde_json::json!([0, 0, 0, 1, transaction, 0, ""])
        }
        Ok(StunMessage::BindingError { transaction, code }) => {
            serde_json::json!([0, 0, 0, 0, transaction, code, ""])
        }
    }
}

#[test]
fn replays_the_original_packet_handling() {
    let recording = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/sdp-stun/stun.jsonl"
    ));
    assert!(!recording.is_empty());
    for line in recording.lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let credential = |i: usize| case["credentials"][i].as_str().unwrap();
        let credentials = Credentials {
            local_ufrag: credential(0),
            local_pwd: credential(1),
            remote_ufrag: credential(2),
            remote_pwd: credential(3),
        };
        let expected: Vec<_> = case["expected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                t.is_array().then(|| Transaction {
                    id: unhex_id(&t[0]),
                    dest: recorded_addr(&t[1]),
                    sent_us: 0,
                })
            })
            .collect();
        let packet = unhex(case["packet"].as_str().unwrap());
        let result = handle_packet(
            &packet,
            recorded_addr(&case["from"]),
            &credentials,
            &expected,
        );
        assert_eq!(recorded_form(result), case["result"], "{line}");
    }
}

#[test]
fn replays_the_original_helpers() {
    let recording = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/sdp-stun/misc.jsonl"
    ));
    assert!(!recording.is_empty());
    for line in recording.lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let (args, expected) = (&case[1], &case[2]);
        let text = |i: usize| args[i].as_str().unwrap();
        let actual: Value = match case[0].as_str().unwrap() {
            "request" => {
                let credentials = Credentials {
                    remote_ufrag: text(0),
                    local_ufrag: text(1),
                    remote_pwd: text(2),
                    local_pwd: "",
                };
                let tie_breaker = text(3).parse().unwrap();
                let id = unhex_id(&args[4]);
                build_binding_request(&credentials, tie_breaker, &id)
                    .map(|m| hex(&m))
                    .into()
            }
            "response" => {
                let integrity = if args[3] == 1 {
                    Integrity::Sha256
                } else {
                    Integrity::Sha1
                };
                let (id, mapped) = (unhex_id(&args[0]), recorded_addr(&args[1]));
                build_binding_response(&id, mapped, text(2), integrity)
                    .map(|m| hex(&m))
                    .into()
            }
            "same" => u8::from(same_address(
                recorded_addr(&args[0]),
                recorded_addr(&args[1]),
            ))
            .into(),
            "tailscale" => {
                u8::from(is_tailscale_ip(args.as_str().unwrap().parse().unwrap())).into()
            }
            "classify" => match classify_packet(&unhex(args.as_str().unwrap())) {
                PacketKind::Unknown => 0,
                PacketKind::Stun => 1,
                PacketKind::Dtls => 2,
                PacketKind::Rtp => 3,
                PacketKind::Rtcp => 4,
            }
            .into(),
            other => panic!("unknown record {other}"),
        };
        assert_eq!(&actual, expected, "{line}");
    }
}
