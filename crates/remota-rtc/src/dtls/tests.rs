use dimpl::ProtocolVersion;

use super::*;
use crate::crypto::hex;
use crate::srtp::Srtp;

const WRONG_FINGERPRINT: &str = "00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:\
                                 00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00";
const TICK: Duration = Duration::from_millis(25);
const HANDSHAKE_ROUNDS: usize = 8;
const RECORD_HEADER_LEN: usize = 13;
const HANDSHAKE_HEADER_LEN: usize = 12;

struct End {
    dtls: Dtls,
    keys: Option<SrtpKeys>,
    error: Option<DtlsError>,
}

impl End {
    fn new() -> Self {
        Self {
            dtls: Dtls::new().expect("certificate"),
            keys: None,
            error: None,
        }
    }

    fn feed(&mut self, datagram: &[u8], now: Instant) -> Result<bool> {
        let result = self.dtls.feed_packet(datagram, now);
        self.note(result)
    }

    fn tick(&mut self, now: Instant) -> Result<bool> {
        let result = self.dtls.tick(now);
        self.note(result)
    }

    /// Keeps the outcome. Returns whether there is something to read.
    fn note(&mut self, result: Result<Progress>) -> Result<bool> {
        match result {
            Ok(Progress::Connected(keys)) => {
                assert!(self.keys.replace(keys).is_none(), "connected twice");
                Ok(false)
            }
            Ok(progress) => Ok(matches!(progress, Progress::AppData)),
            Err(e) => {
                self.error = Some(e);
                Err(e)
            }
        }
    }

    fn sent(&mut self) -> Vec<Vec<u8>> {
        let mut sent = vec![];
        assert!(self.dtls.flush_tx(|datagram| {
            sent.push(datagram.to_vec());
            true
        }));
        sent
    }

    /// Sends one message, which has to become one datagram.
    fn write(&mut self, message: &[u8]) -> Vec<u8> {
        assert_eq!(self.dtls.write_app_data(message), Ok(message.len()));
        let [datagram] = &self.sent()[..] else {
            panic!("expected one datagram");
        };
        datagram.clone()
    }
}

struct Pair {
    client: End,
    server: End,
    now: Instant,
}

impl Pair {
    fn new() -> Self {
        let (client, server) = (End::new(), End::new());
        let expected = [client.dtls.fingerprint(), server.dtls.fingerprint()].map(str::to_owned);
        Self::start(client, server, &expected[0], &expected[1])
    }

    fn start(mut client: End, mut server: End, from_client: &str, from_server: &str) -> Self {
        let now = Instant::now();
        client.dtls.start(Role::Client, from_server, now);
        server.dtls.start(Role::Server, from_client, now);
        Self {
            client,
            server,
            now,
        }
    }

    fn connected() -> Self {
        let mut pair = Self::new();
        pair.client.tick(pair.now).expect("client hello");
        pair.finish();
        pair
    }

    /// Carries datagrams back and forth until nobody has anything left to say.
    fn exchange(&mut self) {
        for _ in 0..HANDSHAKE_ROUNDS {
            for datagram in self.client.sent() {
                let _ = self.server.feed(&datagram, self.now);
            }
            for datagram in self.server.sent() {
                let _ = self.client.feed(&datagram, self.now);
            }
        }
    }

    fn finish(&mut self) {
        self.exchange();
        assert_eq!((self.client.error, self.server.error), (None, None));
        assert!(self.client.dtls.is_connected() && self.server.dtls.is_connected());
        let (client, server) = (self.client_keys(), self.server_keys());
        assert_eq!(client.local, server.remote);
        assert_eq!(client.remote, server.local);
        assert_ne!(client.local, client.remote);
    }

    fn end_and_peer(&mut self, role: Role) -> (&mut End, &mut End) {
        match role {
            Role::Client => (&mut self.client, &mut self.server),
            Role::Server => (&mut self.server, &mut self.client),
        }
    }

    fn client_keys(&self) -> &SrtpKeys {
        self.client.keys.as_ref().expect("client keys")
    }

    fn server_keys(&self) -> &SrtpKeys {
        self.server.keys.as_ref().expect("server keys")
    }
}

#[test]
fn handshake_agrees_on_keys_that_work_for_srtp() {
    let pair = Pair::connected();
    let tx = Srtp::new(pair.server_keys());
    let rx = Srtp::new(pair.client_keys());

    let plain = hex("80e800010000000012345678aabbccdd");
    let mut rtp = plain.clone();
    rtp.resize(plain.len() + 10, 0);
    assert_eq!(tx.protect_rtp(&mut rtp, plain.len()), Ok(plain.len() + 10));
    assert_eq!(rx.unprotect_rtp(&mut rtp), Ok(plain.len()));
    assert_eq!(rtp[..plain.len()], plain);

    let plain = hex("80c8000112345678aabbccdd");
    let mut rtcp = plain.clone();
    rtcp.resize(plain.len() + 14, 0);
    assert_eq!(
        tx.protect_rtcp(&mut rtcp, plain.len()),
        Ok(plain.len() + 14)
    );
    assert_eq!(rx.unprotect_rtcp(&mut rtcp), Ok(plain.len()));
    assert_eq!(rtcp[..plain.len()], plain);
}

#[test]
fn messages_go_both_ways() {
    let mut pair = Pair::connected();
    let now = pair.now;
    let longest = [0x5A; MAX_APP_DATA];
    for message in [&b"x"[..], &longest] {
        let datagram = pair.server.write(message);
        assert_eq!(datagram.len(), message.len() + RECORD_OVERHEAD);
        assert_eq!(pair.client.feed(&datagram, now), Ok(true));
        assert!(pair.client.dtls.has_pending_rx());
        let received = pair.client.dtls.read_app_data();
        assert_eq!(received, Ok(Some(message.to_vec())));
        assert!(!pair.client.dtls.has_pending_rx());
        assert_eq!(pair.client.dtls.read_app_data(), Ok(None));

        // A replayed datagram delivers nothing.
        assert_eq!(pair.client.feed(&datagram, now), Ok(true));
        assert_eq!(pair.client.dtls.read_app_data(), Ok(None));

        let datagram = pair.client.write(message);
        assert_eq!(pair.server.feed(&datagram, now), Ok(true));
        let received = pair.server.dtls.read_app_data();
        assert_eq!(received, Ok(Some(message.to_vec())));
    }
}

#[test]
fn wrong_sizes_do_not_end_the_connection() {
    let mut pair = Pair::connected();
    let (server, now) = (&mut pair.server, pair.now);
    assert_eq!(server.feed(&[0x16; 2100], now), Ok(false));
    assert_eq!(server.feed(&[], now), Ok(false));
    for len in [0, MAX_APP_DATA + 1, 1200, 5000] {
        let result = server.dtls.write_app_data(&vec![0x5A; len]);
        assert_eq!(result, Err(DtlsError::MessageSize));
    }
    assert!(server.dtls.is_connected());

    let datagram = server.write(b"after an oversized write");
    assert_eq!(pair.client.feed(&datagram, now), Ok(true));
    let received = pair.client.dtls.read_app_data();
    assert_eq!(received, Ok(Some(b"after an oversized write".to_vec())));
}

/// Runs a handshake in which one side expects the wrong certificate. That side must not
/// release keys, nor anything the peer sends.
fn assert_rejected(role: Role, expected: &str) {
    let (client, server) = (End::new(), End::new());
    let real = [client.dtls.fingerprint(), server.dtls.fingerprint()].map(str::to_owned);
    let (from_client, from_server) = match role {
        Role::Server => (expected, &*real[1]),
        Role::Client => (&*real[0], expected),
    };
    let mut pair = Pair::start(client, server, from_client, from_server);
    pair.client.tick(pair.now).expect("client hello");
    pair.exchange();

    let now = pair.now;
    let (victim, peer) = pair.end_and_peer(role);
    assert_eq!(victim.error, Some(DtlsError::FingerprintMismatch));
    assert!(victim.keys.is_none());
    assert!(!victim.dtls.is_connected());

    if peer.dtls.is_connected() {
        let datagram = peer.write(b"let me in");
        assert_eq!(victim.feed(&datagram, now), Err(DtlsError::NotRunning));
    }
    assert!(!victim.dtls.has_pending_rx());
    assert_eq!(victim.dtls.read_app_data(), Err(DtlsError::NotRunning));
    let sent = victim.dtls.write_app_data(b"hello?");
    assert_eq!(sent, Err(DtlsError::NotRunning));
    assert_eq!(victim.tick(now + FIRST_RETRY * 2), Ok(false));
    assert!(victim.keys.is_none());
}

#[test]
fn certificate_must_match_the_fingerprint() {
    for role in [Role::Server, Role::Client] {
        assert_rejected(role, WRONG_FINGERPRINT);
        assert_rejected(role, "");
        assert_rejected(role, "AB:CD");
    }
}

#[test]
fn fingerprint_case_does_not_matter() {
    let (client, server) = (End::new(), End::new());
    let from_client = client.dtls.fingerprint().to_lowercase();
    // Whatever follows a complete fingerprint is ignored, as in the original.
    let from_server = format!("{} ", server.dtls.fingerprint());
    let mut pair = Pair::start(client, server, &from_client, &from_server);
    pair.client.tick(pair.now).expect("client hello");
    pair.finish();
}

/// Cuts a one-record ClientHello into two fragments, each in a record of its own.
fn cut_client_hello(record: &[u8]) -> [Vec<u8>; 2] {
    let (headers, body) = record.split_at(RECORD_HEADER_LEN + HANDSHAKE_HEADER_LEN);
    let middle = body.len() / 2;
    let fragment = |record_seq: u8, offset: usize, part: &[u8]| {
        let mut out = headers.to_vec();
        out[10] = record_seq;
        out[11..13].copy_from_slice(&((HANDSHAKE_HEADER_LEN + part.len()) as u16).to_be_bytes());
        out[19..22].copy_from_slice(&(offset as u32).to_be_bytes()[1..]);
        out[22..25].copy_from_slice(&(part.len() as u32).to_be_bytes()[1..]);
        out.extend(part);
        out
    };
    let (first, second) = body.split_at(middle);
    [fragment(0, 0, first), fragment(1, middle, second)]
}

/// Delivers a ClientHello as `arrange` lays out its fragments, then finishes the handshake.
fn connect_with_fragments(arrange: impl Fn([Vec<u8>; 2]) -> Vec<Vec<u8>>) {
    let mut pair = Pair::new();
    pair.client.tick(pair.now).expect("client hello");
    let hello = pair.client.sent();
    let datagrams = arrange(cut_client_hello(&hello[0]));
    let (last, earlier) = datagrams.split_last().expect("a datagram");
    for datagram in earlier {
        assert_eq!(pair.server.feed(datagram, pair.now), Ok(false));
        assert_eq!(pair.server.sent(), Vec::<Vec<u8>>::new());
    }
    assert_eq!(pair.server.feed(last, pair.now), Ok(false));

    for datagram in pair.server.sent() {
        pair.client.feed(&datagram, pair.now).expect("flight 4");
    }
    // The second fragment used up a record number.
    for mut datagram in pair.client.sent() {
        renumber_plain_records(&mut datagram);
        pair.server.feed(&datagram, pair.now).expect("flight 5");
    }
    pair.finish();
}

fn renumber_plain_records(mut datagram: &mut [u8]) {
    while let Some((header, rest)) = datagram.split_first_chunk_mut::<RECORD_HEADER_LEN>() {
        if header[3..5] == [0, 0] {
            header[10] += 1;
        }
        let len = u16::from_be_bytes([header[11], header[12]]);
        datagram = &mut rest[usize::from(len)..];
    }
}

#[test]
fn fragmented_client_hello_is_reassembled() {
    connect_with_fragments(|[first, second]| vec![second.clone(), second, first]);
    connect_with_fragments(|[first, second]| vec![[first, second].concat()]);
}

#[test]
fn lost_client_hello_is_repeated() {
    let mut pair = Pair::new();
    pair.client.tick(pair.now).expect("client hello");
    assert_eq!(pair.client.sent().len(), 1);
    pair.now += Duration::from_millis(100);
    pair.client.tick(pair.now).expect("too early");
    assert!(pair.client.sent().is_empty());
    pair.now += FIRST_RETRY * 2;
    pair.client.tick(pair.now).expect("retry");
    pair.finish();
}

/// Loses each flight of the handshake in turn, first copy only.
#[test]
fn any_lost_flight_is_repeated() {
    for lost in 0..4 {
        let mut pair = Pair::new();
        let mut flights = 0;
        for _ in 0..200 {
            pair.now += TICK;
            let now = pair.now;
            for sender in [Role::Client, Role::Server] {
                let (from, to) = pair.end_and_peer(sender);
                from.tick(now).expect("tick");
                let sent = from.sent();
                if sent.is_empty() {
                    continue;
                }
                flights += 1;
                if flights != lost + 1 {
                    for datagram in sent {
                        to.feed(&datagram, now).expect("feed");
                    }
                }
            }
        }
        assert!(flights > lost, "flight {lost} was never sent");
        assert!(pair.client.dtls.is_connected(), "flight {lost}");
        assert!(pair.server.dtls.is_connected(), "flight {lost}");
    }
}

#[test]
fn an_idle_connection_stays_up() {
    let mut pair = Pair::connected();
    pair.now += Duration::from_secs(24 * 3600);
    let now = pair.now;
    for sender in [Role::Client, Role::Server] {
        let (from, to) = pair.end_and_peer(sender);
        assert_eq!(from.tick(now), Ok(false));
        let datagram = from.write(b"still here");
        assert_eq!(to.feed(&datagram, now), Ok(true));
        let received = to.dtls.read_app_data();
        assert_eq!(received, Ok(Some(b"still here".to_vec())));
        assert!(to.sent().is_empty());
    }
}

/// Seven copies with doubling pauses, 32 seconds in all, give or take the engine's jitter.
#[test]
fn unanswered_handshake_fails() {
    let mut pair = Pair::new();
    let start = pair.now;
    pair.client.tick(start).expect("client hello");
    let hello = pair.client.sent();
    pair.server.feed(&hello[0], start).expect("client hello");
    assert!(!pair.server.sent().is_empty());

    for end in [&mut pair.client, &mut pair.server] {
        let mut copies = 1;
        let mut now = start;
        while end.error.is_none() {
            now += TICK;
            let _ = end.tick(now);
            copies += usize::from(!end.sent().is_empty());
            assert!(now < start + Duration::from_secs(45));
        }
        assert_eq!(copies, 1 + RETRIES);
        assert_eq!(end.error, Some(DtlsError::Handshake));
        assert!(now > start + Duration::from_secs(20));
        assert_eq!(end.tick(now), Ok(false));
        let result = end.feed(&hello[0], now);
        assert_eq!(result, Err(DtlsError::NotRunning));
    }
}

#[test]
fn server_waits_for_the_client_hello_without_limit() {
    let mut pair = Pair::new();
    for _ in 0..3600 {
        pair.now += Duration::from_secs(1);
        assert_eq!(pair.server.tick(pair.now), Ok(false));
    }
    assert!(pair.server.sent().is_empty());
}

#[test]
fn close_notify_ends_the_connection_after_the_last_message() {
    for closer in [Role::Client, Role::Server] {
        let mut pair = Pair::connected();
        let now = pair.now;
        let (from, to) = pair.end_and_peer(closer);
        let last = from.write(b"goodbye");
        assert_eq!(from.dtls.close_notify(), Ok(()));
        let close = from.sent();
        assert_eq!(close.len(), 1);

        assert_eq!(to.feed(&last, now), Ok(true));
        assert_eq!(to.feed(&close[0], now), Ok(true));
        assert!(to.sent().is_empty(), "the original does not answer");
        assert!(to.dtls.has_pending_rx());
        assert_eq!(to.dtls.read_app_data(), Ok(Some(b"goodbye".to_vec())));
        assert_eq!(to.dtls.read_app_data(), Err(DtlsError::PeerClosed));
        assert!(!to.dtls.is_connected());
        assert_eq!(to.dtls.read_app_data(), Err(DtlsError::NotRunning));
    }
}

#[test]
fn a_blocked_socket_holds_back_writes() {
    let mut pair = Pair::connected();
    let server = &mut pair.server.dtls;
    assert_eq!(server.write_app_data(b"first"), Ok(5));
    assert!(!server.flush_tx(|_| false));
    assert_eq!(server.write_app_data(b"second"), Ok(0));
    // Being blocked goes before the length check, but not before the check for an empty one.
    assert_eq!(server.write_app_data(&[0; 1200]), Ok(0));
    assert_eq!(server.write_app_data(&[]), Err(DtlsError::MessageSize));

    let mut sent = pair.server.sent();
    assert_eq!(sent.len(), 1);
    sent.push(pair.server.write(b"second"));
    for datagram in sent {
        assert_eq!(pair.client.feed(&datagram, pair.now), Ok(true));
    }
    let client = &mut pair.client.dtls;
    assert_eq!(client.read_app_data(), Ok(Some(b"first".to_vec())));
    assert_eq!(client.read_app_data(), Ok(Some(b"second".to_vec())));
}

#[test]
fn unread_messages_are_limited_to_the_newest_32() {
    let mut pair = Pair::connected();
    for i in 0..40 {
        let datagram = pair.client.write(&[i]);
        assert_eq!(pair.server.feed(&datagram, pair.now), Ok(true));
    }
    for i in 8..40 {
        assert_eq!(pair.server.dtls.read_app_data(), Ok(Some(vec![i])));
    }
    assert_eq!(pair.server.dtls.read_app_data(), Ok(None));
}

#[test]
fn nothing_runs_before_start() {
    let mut end = End::new();
    let now = Instant::now();
    assert_eq!(end.tick(now), Ok(false));
    assert_eq!(end.feed(b"x", now), Err(DtlsError::NotRunning));
    assert!(end.sent().is_empty());
    assert!(!end.dtls.has_pending_rx());
    assert_eq!(end.dtls.read_app_data(), Err(DtlsError::NotRunning));
    assert_eq!(end.dtls.write_app_data(b"x"), Err(DtlsError::NotRunning));
    assert_eq!(end.dtls.close_notify(), Err(DtlsError::NotRunning));

    end.dtls.start(Role::Server, WRONG_FINGERPRINT, now);
    let sent = end.dtls.write_app_data(b"x");
    assert_eq!(sent, Err(DtlsError::NotRunning));
}

#[test]
fn start_can_be_called_again() {
    let old = Pair::connected();
    let old_keys = old.server_keys().local.clone();
    let expected = [
        old.client.dtls.fingerprint().to_owned(),
        old.server.dtls.fingerprint().to_owned(),
    ];
    let [client, server] = [old.client, old.server].map(|end| End { keys: None, ..end });
    let mut pair = Pair::start(client, server, &expected[0], &expected[1]);
    assert!(!pair.server.dtls.is_connected());
    pair.client.tick(pair.now).expect("client hello");
    pair.finish();
    assert_ne!(pair.server_keys().local, old_keys);
}

#[test]
fn forged_datagrams_do_not_end_a_connection() {
    let mut pair = Pair::new();
    pair.client.tick(pair.now).expect("client hello");
    let hello = pair.client.sent().remove(0);
    pair.server.feed(&hello, pair.now).expect("client hello");
    pair.finish();
    let now = pair.now;

    let genuine = pair.client.write(b"genuine");
    let mut forged: Vec<_> = (0..genuine.len())
        .map(|at| {
            let mut datagram = genuine.clone();
            datagram[at] ^= 0x41;
            datagram
        })
        .collect();
    forged.extend((1..genuine.len()).map(|len| genuine[..len].to_vec()));
    // A fatal alert and a close-notify without encryption, and an old hello.
    forged.push(hex("15fefd000000000000002000020228"));
    forged.push(hex("15fefd000000000000002100020100"));
    forged.push(hello);
    for datagram in forged {
        assert_eq!(pair.server.feed(&datagram, now), Ok(true));
        assert_eq!(pair.server.dtls.read_app_data(), Ok(None), "{datagram:x?}");
    }

    assert_eq!(pair.server.feed(&genuine, now), Ok(true));
    let received = pair.server.dtls.read_app_data();
    assert_eq!(received, Ok(Some(b"genuine".to_vec())));
}

/// Noise and damaged handshakes must neither panic nor connect to the wrong peer.
#[test]
fn damaged_datagrams_are_survived() {
    let mut random = 0x1234_5678_9ABC_DEF1_u64;
    let mut below = |limit: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        (random % limit as u64) as usize
    };
    for round in 0..150 {
        let mut pair = Pair::new();
        pair.client.tick(pair.now).expect("client hello");
        for _ in 0..3 {
            for original in pair.client.sent() {
                let mut datagram = original.clone();
                match round % 4 {
                    0 => datagram.truncate(below(original.len())),
                    1 => datagram[below(original.len())] ^= 1 << below(8),
                    2 => datagram = (0..below(200)).map(|_| below(256) as u8).collect(),
                    _ => datagram[13 + below(12)] = below(256) as u8,
                }
                let _ = pair.server.feed(&datagram, pair.now);
                let _ = pair.server.feed(&original, pair.now);
            }
            for datagram in pair.server.sent() {
                let _ = pair.client.feed(&datagram, pair.now);
            }
        }
        if let (Some(client), Some(server)) = (&pair.client.keys, &pair.server.keys) {
            assert_eq!(client.local, server.remote);
        }
    }
}

/// A `dimpl` client with settings of its own, as a browser would have.
struct Foreign {
    engine: dimpl::Dtls,
    fingerprint: String,
    connected: bool,
    received: Vec<u8>,
}

impl Foreign {
    fn new(
        config: Config,
        versions: fn(Arc<Config>, DtlsCertificate, Instant) -> dimpl::Dtls,
    ) -> Self {
        let certificate = certificate::generate(config.crypto_provider()).expect("certificate");
        let fingerprint = certificate::fingerprint(&certificate.certificate);
        let mut engine = versions(Arc::new(config), certificate, Instant::now());
        engine.set_active(true);
        Self {
            engine,
            fingerprint,
            connected: false,
            received: vec![],
        }
    }

    fn sent(&mut self) -> Vec<Vec<u8>> {
        let mut sent = vec![];
        let mut buf = vec![0; 2048];
        loop {
            match self.engine.poll_output(&mut buf) {
                Output::Packet(datagram) => sent.push(datagram.to_vec()),
                Output::Connected => self.connected = true,
                Output::ApplicationData(data) => self.received.extend(data),
                Output::Timeout(_) => return sent,
                _ => {}
            }
        }
    }

    /// Lets this client connect to our server.
    fn connect(&mut self) -> Result<End> {
        let now = Instant::now();
        let mut server = End::new();
        server.dtls.start(Role::Server, &self.fingerprint, now);
        self.engine.handle_timeout(now).expect("client hello");
        for _ in 0..HANDSHAKE_ROUNDS {
            for datagram in self.sent() {
                let _ = server.feed(&datagram, now);
            }
            for datagram in server.sent() {
                let _ = self.engine.handle_packet(&datagram);
            }
        }
        match server.error {
            Some(e) => Err(e),
            None => Ok(server),
        }
    }
}

#[test]
fn clients_with_more_to_offer_connect() {
    for versions in [dimpl::Dtls::new_12, dimpl::Dtls::new_auto] {
        let config = Config::builder().build().expect("config");
        let mut client = Foreign::new(config, versions);
        let mut server = client.connect().expect("handshake");
        assert!(client.connected && server.keys.is_some());
        assert_eq!(
            client.engine.protocol_version(),
            Some(ProtocolVersion::DTLS1_2)
        );
        let datagram = server.write(b"hello");
        client.engine.handle_packet(&datagram).expect("datagram");
        client.sent();
        assert_eq!(client.received, b"hello");
    }
}

#[test]
fn clients_without_our_srtp_profile_get_no_keys() {
    for profiles in [&[][..], &[SrtpProfile::AEAD_AES_128_GCM]] {
        let config = Config::builder()
            .srtp_profiles(profiles)
            .build()
            .expect("config");
        let result = Foreign::new(config, dimpl::Dtls::new_12).connect();
        let error = result.map(|_| ()).expect_err("no common profile");
        assert_eq!(error, DtlsError::NoSrtpProfile);
    }
}

#[test]
fn clients_without_our_cipher_suite_or_version_do_not_connect() {
    let config = Config::builder()
        .dtls12_cipher_suites(&[Dtls12CipherSuite::ECDHE_ECDSA_AES256_GCM_SHA384])
        .build()
        .expect("config");
    let result = Foreign::new(config, dimpl::Dtls::new_12).connect();
    let error = result.map(|_| ()).expect_err("no common suite");
    assert_eq!(error, DtlsError::Handshake);

    // This one knows none of our suites either. The engine drops its hello without an error.
    let config = Config::builder().build().expect("config");
    let mut client = Foreign::new(config, dimpl::Dtls::new_13);
    let server = client.connect().expect("no error yet");
    assert!(!client.connected && !server.dtls.is_connected());
    assert!(server.keys.is_none());
}

#[test]
fn certificate_matches_the_recorded_original() {
    let recording = include_str!("../../tests/golden/dtls-srtp/certificate.txt");
    for line in recording.lines().filter(|line| !line.starts_with('#')) {
        let (der, expected) = line.split_once(' ').expect("two fields");
        let der = hex(der);
        assert_eq!(certificate::fingerprint(&der), expected);

        // The outer header, then the signed part up to the signature's algorithm.
        let signed = &der[4..4 + 3 + usize::from(der[6])];
        let serial = signed[10..18].try_into().expect("8 bytes");
        let public_key = &signed[signed.len() - 65..];
        assert_eq!(
            certificate::to_be_signed("TailRTC", serial, public_key),
            signed
        );
    }
}

#[test]
fn certificates_are_fresh_and_fingerprinted() {
    let (a, b) = (End::new().dtls, End::new().dtls);
    assert_eq!(a.fingerprint().len(), FINGERPRINT_LEN);
    assert_ne!(a.fingerprint(), b.fingerprint());
    let name = remota_core::brand::APP_NAME.as_bytes();
    let der = &a.certificate.certificate;
    assert_eq!(der.windows(name.len()).filter(|w| *w == name).count(), 2);
}

#[test]
fn reassembly_matches_the_recorded_original() {
    let recording = include_str!("../../tests/golden/dtls-srtp/client_hello.txt");
    let mut reassembler = Reassembler::default();
    for line in recording.lines().filter(|line| !line.starts_with('#')) {
        let Some((datagram, expected)) = line.split_once(' ') else {
            assert_eq!(line, "start");
            reassembler = Reassembler::default();
            continue;
        };
        let expected = match expected {
            "pass" => Reassembly::NotAFragment,
            "keep" => Reassembly::Consumed,
            record => Reassembly::Complete(hex(record)),
        };
        assert_eq!(reassembler.push(&hex(datagram)), expected, "{line}");
    }
}

#[test]
fn can_move_to_the_io_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<Dtls>();
}

/// Runs a handshake in which `victim` gets what `deliver` makes of each of its peer's flights.
fn handshake_with(victim: Role, deliver: impl Fn(usize, Vec<Vec<u8>>) -> Vec<Vec<u8>>) -> Pair {
    let mut pair = Pair::new();
    let now = pair.now;
    pair.client.tick(now).expect("client hello");
    for flight in 0..3 {
        for from in [Role::Client, Role::Server] {
            let (sender, receiver) = pair.end_and_peer(from);
            let mut datagrams = sender.sent();
            if from != victim {
                datagrams = deliver(flight, datagrams);
            }
            for datagram in datagrams {
                let _ = receiver.feed(&datagram, now);
            }
        }
    }
    pair
}

fn is_plain_handshake(record: &[u8]) -> bool {
    record[0] == 22 && record[3..5] == [0, 0]
}

/// Gives each record a datagram of its own, as some peers do.
fn split_records(datagrams: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut out = vec![];
    for datagram in datagrams {
        let mut rest = &datagram[..];
        while !rest.is_empty() {
            let len = u16::from_be_bytes([rest[11], rest[12]]);
            let (record, tail) = rest.split_at(RECORD_HEADER_LEN + usize::from(len));
            out.push(record.to_vec());
            rest = tail;
        }
    }
    out
}

/// Cuts every plaintext message into fragments of up to `max_len` bytes.
fn cut_messages(datagrams: &[Vec<u8>], max_len: usize) -> Vec<Vec<u8>> {
    let mut out = vec![];
    for record in split_records(datagrams) {
        let message = &record[RECORD_HEADER_LEN..];
        if !is_plain_handshake(&record) || message.len() <= HANDSHAKE_HEADER_LEN + max_len {
            out.push(record);
            continue;
        }
        let body = &message[HANDSHAKE_HEADER_LEN..];
        let seq = u16::from_be_bytes([message[4], message[5]]);
        for (i, part) in body.chunks(max_len).enumerate() {
            out.push(fragment(message[0], seq, body.len(), i * max_len, part));
        }
    }
    out
}

/// A plaintext record that holds one fragment of a message of `total` bytes.
fn fragment(kind: u8, message_seq: u16, total: usize, offset: usize, bytes: &[u8]) -> Vec<u8> {
    let u24 = |value: usize| (value as u32).to_be_bytes()[1..].to_vec();
    let mut out = hex("16fefd0000000000000000");
    out.extend(((HANDSHAKE_HEADER_LEN + bytes.len()) as u16).to_be_bytes());
    out.push(kind);
    out.extend(u24(total));
    out.extend(message_seq.to_be_bytes());
    out.extend(u24(offset));
    out.extend(u24(bytes.len()));
    out.extend(bytes);
    out
}

/// The original takes a whole message over any part of it that came before.
#[test]
fn a_forged_record_does_not_stall_the_handshake() {
    const CLIENT_HELLO: u8 = 1;
    const CERTIFICATE: u8 = 11;
    const CLIENT_KEY_EXCHANGE: u8 = 16;
    const FINISHED: u8 = 20;
    let mut stalled = vec![];
    // Who is attacked, before which of the peer's flights, and the message it waits for by then.
    for (victim, flight, next) in [
        (Role::Client, 0, 0),
        (Role::Client, 1, 5),
        (Role::Server, 1, 1),
    ] {
        for (name, forged) in [
            ("empty record", hex("16fefd00000000000000000000")),
            (
                "next message",
                fragment(FINISHED, next + 1, 12, 0, &[9; 12]),
            ),
            (
                "part of the next",
                fragment(CLIENT_KEY_EXCHANGE, next + 1, 66, 10, &[9; 12]),
            ),
            (
                "part of this one",
                fragment(CERTIFICATE, next, 500, 100, &[9; 12]),
            ),
            (
                "part of a hello",
                fragment(CLIENT_HELLO, next, 400, 10, &[9; 40]),
            ),
        ] {
            for split in [false, true] {
                // This one gets the better of the original, too.
                if split && name == "next message" && next < 5 {
                    continue;
                }
                let pair = handshake_with(victim, |at, mut datagrams| {
                    if split {
                        datagrams = split_records(&datagrams);
                    }
                    if at == flight {
                        datagrams.insert(0, forged.clone());
                    }
                    datagrams
                });
                if pair.client.keys.is_none() || pair.server.keys.is_none() {
                    stalled.push((victim, flight, name, split));
                }
            }
        }
    }
    assert_eq!(stalled, []);
}

/// Peers cut a flight smaller when they repeat it, and the first copy may have arrived in part.
#[test]
fn a_repeated_flight_may_be_cut_differently() {
    for victim in [Role::Client, Role::Server] {
        let mut pair = handshake_with(victim, |_, datagrams| {
            let first = cut_messages(&datagrams, 60);
            let first = first.iter().filter(|r| is_plain_handshake(r)).step_by(2);
            let mut arriving: Vec<_> = first.cloned().collect();
            arriving.extend(cut_messages(&datagrams, 45));
            arriving
        });
        pair.finish();
    }
}

#[test]
fn a_flight_may_arrive_in_any_order() {
    for victim in [Role::Client, Role::Server] {
        for max_len in [50, 5000] {
            let mut pair = handshake_with(victim, |_, datagrams| {
                let mut records = cut_messages(&datagrams, max_len);
                let plain = records.iter().take_while(|r| is_plain_handshake(r)).count();
                records[..plain].reverse();
                records
            });
            pair.finish();
        }
    }
}

#[test]
fn messages_are_kept_within_limits_until_their_turn() {
    let mut sequencer = Sequencer::default();
    let whole = |seq: u16| fragment(20, seq, 3, 0, &[seq as u8; 3]);
    for early in [
        whole(8),
        // Too far ahead, too long, and past its own end.
        whole(9),
        whole(u16::MAX),
        fragment(20, 1, 16_373, 0, &[0; 4]),
        fragment(20, 1, 0xFF_FFFF, 0xFF_FFFF, &[]),
        fragment(20, 1, 3, 1, &[0; 3]),
    ] {
        assert_eq!(sequencer.push(&early), Vec::<Vec<u8>>::new());
    }
    for seq in 0..7 {
        assert_eq!(sequencer.push(&whole(seq)), [whole(seq)]);
    }
    assert_eq!(sequencer.push(&whole(7)), [whole(7), whole(8)]);
    // Sent again, and the next one at last.
    assert_eq!(sequencer.push(&whole(2)), [whole(2)]);
    assert_eq!(sequencer.push(&whole(9)), [whole(9)]);
}
