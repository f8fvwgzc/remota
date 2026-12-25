//! The browser's side of a session, on the loopback interface and built from the crate's own
//! protocol layers.

use std::collections::VecDeque;
use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use remota_rtc::internals::{
    Association, Credentials, Dtls, DtlsError, Event, PacketKind, Progress, RTCP_TRAILER_LEN, Role,
    SctpConfig, Srtp, StunMessage, classify_packet, handle_packet, hmac_sha1,
};
use remota_rtc::{Config, Engine, Events, Stats, VideoCodec, VideoFrame};

pub const IPV4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub const VIDEO_PT: u8 = 104;
pub const RTX_PT: u8 = 105;
pub const AUDIO_PT: u8 = 111;

/// Far more than anything here takes, even on a busy machine.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long to wait for a packet before looking at the timers again.
const POLL: Duration = Duration::from_millis(2);
const MAX_DATAGRAM: usize = 2048;
const PPID_DCEP: u32 = 50;

/// Waits until `done`, and panics if that takes too long.
pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(POLL);
    }
}

/// Remembers what the engine reported.
#[derive(Default)]
pub struct Recorder {
    connected: AtomicUsize,
    disconnected: AtomicUsize,
    keyframe_requests: AtomicUsize,
    pub labels: Mutex<Vec<String>>,
    pub messages: Mutex<Vec<Vec<u8>>>,
    /// Runs inside `on_connected`.
    pub when_connected: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs inside `on_disconnected`.
    pub when_disconnected: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Recorder {
    pub fn connected(&self) -> usize {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn disconnected(&self) -> usize {
        self.disconnected.load(Ordering::SeqCst)
    }

    pub fn keyframe_requests(&self) -> usize {
        self.keyframe_requests.load(Ordering::SeqCst)
    }
}

impl Events for Recorder {
    fn on_connected(&self) {
        self.connected.fetch_add(1, Ordering::SeqCst);
        if let Some(action) = self.when_connected.lock().take() {
            action();
        }
    }

    fn on_disconnected(&self) {
        self.disconnected.fetch_add(1, Ordering::SeqCst);
        if let Some(action) = self.when_disconnected.lock().take() {
            action();
        }
    }

    fn on_request_keyframe(&self) {
        self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
    }

    fn on_target_bitrate(&self, _: u32) {}

    fn on_datachannel_open(&self, label: &str) {
        self.labels.lock().push(label.to_owned());
    }

    fn on_datachannel_message(&self, data: &[u8]) {
        self.messages.lock().push(data.to_vec());
    }
}

/// What the browser puts into its offer.
#[derive(Clone)]
pub struct Offer {
    pub setup: &'static str,
    /// The payload type, codec and format of each video format.
    pub video: Vec<(u8, &'static str, &'static str)>,
    pub candidates: Vec<SocketAddr>,
    pub ufrag: String,
    pub pwd: String,
    pub fingerprint: String,
    /// Offers a data channel that takes messages of at most this size.
    pub max_message_size: Option<usize>,
    /// Offers audio with this direction.
    pub audio: Option<&'static str>,
}

pub const H264: (u8, &str, &str) = (
    VIDEO_PT,
    "H264",
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032",
);
pub const H265: (u8, &str, &str) = (
    VIDEO_PT,
    "H265",
    "level-id=120;profile-id=1;tier-flag=0;tx-mode=SRST",
);

impl Offer {
    pub fn new(fingerprint: &str) -> Self {
        Self {
            setup: "active",
            video: vec![H264],
            candidates: vec![],
            ufrag: "peerufrg".into(),
            pwd: "peerpassword123456789012".into(),
            fingerprint: fingerprint.into(),
            max_message_size: None,
            audio: None,
        }
    }

    /// Every video format gets a retransmission stream with the next payload type.
    pub fn to_sdp(&self) -> String {
        let mut sdp =
            String::from("v=0\no=- 1001 2 IN IP4 127.0.0.1\ns=-\nt=0 0\na=group:BUNDLE 0");
        if self.max_message_size.is_some() {
            sdp += " 1";
        }
        if self.audio.is_some() {
            sdp += " 2";
        }
        sdp += "\nm=video 9 UDP/TLS/RTP/SAVPF";
        for (pt, ..) in &self.video {
            write!(sdp, " {pt} {}", pt + 1).unwrap();
        }
        sdp += "\nc=IN IP4 127.0.0.1\n";
        for (i, addr) in self.candidates.iter().enumerate() {
            let (ip, port) = (addr.ip(), addr.port());
            writeln!(
                sdp,
                "a=candidate:{i} 1 udp 2122260223 {ip} {port} typ host generation 0"
            )
            .unwrap();
        }
        writeln!(sdp, "a=ice-ufrag:{}\na=ice-pwd:{}", self.ufrag, self.pwd).unwrap();
        writeln!(sdp, "a=fingerprint:sha-256 {}", self.fingerprint).unwrap();
        writeln!(sdp, "a=setup:{}", self.setup).unwrap();
        sdp += "a=mid:0\na=recvonly\na=rtcp-mux\n";
        sdp += "a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\n";
        for (pt, codec, format) in &self.video {
            let rtx = pt + 1;
            writeln!(sdp, "a=rtpmap:{pt} {codec}/90000\na=fmtp:{pt} {format}").unwrap();
            for feedback in ["nack", "nack pli", "transport-cc"] {
                writeln!(sdp, "a=rtcp-fb:{pt} {feedback}").unwrap();
            }
            writeln!(sdp, "a=rtpmap:{rtx} rtx/90000\na=fmtp:{rtx} apt={pt}").unwrap();
        }
        if let Some(size) = self.max_message_size {
            sdp +=
                "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\nc=IN IP4 127.0.0.1\na=mid:1\n";
            writeln!(sdp, "a=sctp-port:5000\na=max-message-size:{size}").unwrap();
        }
        if let Some(direction) = self.audio {
            writeln!(sdp, "m=audio 9 UDP/TLS/RTP/SAVPF {AUDIO_PT}").unwrap();
            writeln!(sdp, "c=IN IP4 127.0.0.1\na=mid:2\na={direction}").unwrap();
            writeln!(sdp, "a=rtcp-mux\na=rtpmap:{AUDIO_PT} opus/48000/2").unwrap();
            writeln!(sdp, "a=fmtp:{AUDIO_PT} minptime=10;useinbandfec=1;stereo=1").unwrap();
        }
        sdp.replace('\n', "\r\n")
    }
}

/// The value of the first line of `sdp` that starts with `prefix`.
pub fn field<'a>(sdp: &'a str, prefix: &str) -> &'a str {
    sdp.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix} in the answer"))
}

/// The ICE credentials of both sides.
#[derive(Clone)]
pub struct Login {
    pub ufrag: String,
    pub pwd: String,
    pub engine_ufrag: String,
    pub engine_pwd: String,
}

impl Login {
    fn credentials(&self) -> Credentials<'_> {
        Credentials {
            local_ufrag: &self.ufrag,
            local_pwd: &self.pwd,
            remote_ufrag: &self.engine_ufrag,
            remote_pwd: &self.engine_pwd,
        }
    }

    /// A connectivity check as a controlling agent sends it.
    pub fn check(&self, tag: u8, use_candidate: bool) -> Vec<u8> {
        let mut message = vec![0, 1, 0, 0, 0x21, 0x12, 0xA4, 0x42];
        message.extend((0..12).map(|i| tag.wrapping_add(i)));
        let user = format!("{}:{}", self.engine_ufrag, self.ufrag);
        attribute(&mut message, 0x0006, user.as_bytes());
        attribute(&mut message, 0x0024, &0x6E00_01FF_u32.to_be_bytes());
        attribute(
            &mut message,
            0x802A,
            &(0x1122_3344 + u64::from(tag)).to_be_bytes(),
        );
        if use_candidate {
            attribute(&mut message, 0x0025, &[]);
        }
        set_stun_len(&mut message, 24);
        let integrity = hmac_sha1(self.engine_pwd.as_bytes(), &message);
        attribute(&mut message, 0x0008, &integrity);
        set_stun_len(&mut message, 8);
        let fingerprint = crc32fast::hash(&message) ^ 0x5354_554E;
        attribute(&mut message, 0x8028, &fingerprint.to_be_bytes());
        message
    }
}

fn attribute(message: &mut Vec<u8>, kind: u16, value: &[u8]) {
    message.extend(kind.to_be_bytes());
    message.extend((value.len() as u16).to_be_bytes());
    message.extend(value);
    message.resize(message.len().next_multiple_of(4), 0);
}

/// Counts what is there after the header, and `more` bytes to come.
fn set_stun_len(message: &mut [u8], more: usize) {
    let len = (message.len() - 20 + more) as u16;
    message[2..4].copy_from_slice(&len.to_be_bytes());
}

/// The ports of all endpoints so far. The system may give an engine, whose socket is for every
/// address, the port of a socket that is for a loopback address only. That one, probably another
/// test's, would then get the packets meant for the engine.
static ENDPOINT_PORTS: Mutex<Vec<u16>> = Mutex::new(vec![]);

pub fn new_engine(config: &Config, events: &Arc<Recorder>) -> Engine {
    let ports = ENDPOINT_PORTS.lock();
    loop {
        let events = Arc::clone(events) as Arc<dyn Events>;
        let engine = Engine::new(config.clone(), events).unwrap();
        if !ports.contains(&engine.local_port()) {
            return engine;
        }
    }
}

/// One of the browser's addresses.
pub struct Endpoint {
    socket: UdpSocket,
    engine: SocketAddr,
}

impl Endpoint {
    pub fn new(ip: IpAddr, engine_port: u16) -> Self {
        let mut ports = ENDPOINT_PORTS.lock();
        let socket = UdpSocket::bind((ip, 0)).unwrap();
        ports.push(socket.local_addr().unwrap().port());
        // From now on it hears nobody else.
        let engine = SocketAddr::from((ip, engine_port));
        socket.connect(engine).unwrap();
        socket.set_read_timeout(Some(POLL)).unwrap();
        Self { socket, engine }
    }

    pub fn addr(&self) -> SocketAddr {
        self.socket.local_addr().unwrap()
    }

    pub fn send(&self, packet: &[u8]) {
        assert_eq!(self.socket.send(packet).unwrap(), packet.len());
    }

    /// The next packet, unless none comes within a moment.
    pub fn receive(&self) -> Option<Vec<u8>> {
        let mut buf = [0; MAX_DATAGRAM];
        let len = self.socket.recv(&mut buf).ok()?;
        Some(buf[..len].to_vec())
    }

    pub fn receive_kind(&self, kind: PacketKind) -> Vec<u8> {
        let mut found = None;
        wait_for("a packet", || {
            found = self
                .receive()
                .filter(|packet| classify_packet(packet) == kind);
            found.is_some()
        });
        found.unwrap()
    }

    /// Waits for a connectivity check from the engine.
    pub fn receive_check(&self) -> Vec<u8> {
        loop {
            let packet = self.receive_kind(PacketKind::Stun);
            if packet.starts_with(&[0, 1]) {
                return packet;
            }
        }
    }

    /// Answers a check from the engine. Anything else is left alone.
    pub fn answer(&self, packet: &[u8], login: &Login) {
        let message = handle_packet(packet, self.engine, &login.credentials(), &[]);
        if let Ok(StunMessage::BindingRequest { response, .. }) = message {
            self.send(&response);
        }
    }

    pub fn flush(&self, dtls: &mut Dtls) {
        assert!(dtls.flush_tx(|datagram| {
            self.send(datagram);
            true
        }));
    }
}

#[derive(Debug, Clone)]
pub struct Rtp {
    pub pt: u8,
    pub marker: bool,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

impl Rtp {
    fn parse(packet: &[u8]) -> Self {
        let be16 = |at: usize| u16::from_be_bytes([packet[at], packet[at + 1]]);
        let be32 = |at: usize| u32::from(be16(at)) << 16 | u32::from(be16(at + 2));
        let extensions = match packet[0] & 0x10 {
            0 => 0,
            _ => 4 + 4 * usize::from(be16(14)),
        };
        Self {
            pt: packet[1] & 0x7F,
            marker: packet[1] & 0x80 != 0,
            seq: be16(2),
            timestamp: be32(4),
            ssrc: be32(8),
            payload: packet[12 + extensions..].to_vec(),
        }
    }

    /// The lost packet that this one, from the retransmission stream, brings back.
    pub fn into_original(mut self) -> Self {
        assert_eq!(self.pt, RTX_PT);
        let payload = self.payload.split_off(2);
        Self {
            pt: VIDEO_PT,
            seq: u16::from_be_bytes([self.payload[0], self.payload[1]]),
            payload,
            ..self
        }
    }
}

pub struct Browser {
    pub endpoint: Endpoint,
    pub dtls: Dtls,
    pub login: Login,
    /// Whether to answer the engine's connectivity checks.
    pub answers_checks: bool,
    pub error: Option<DtlsError>,
    pub srtp: Option<Srtp>,
    pub sctp: Option<Association>,
    pub rtp: VecDeque<Rtp>,
    pub sender_reports: usize,
    pub messages: Vec<Vec<u8>>,
    /// Decides which RTP packets get lost on the way.
    pub loses: Box<dyn FnMut() -> bool>,
    pub lost: usize,
    started: Instant,
}

impl Browser {
    /// Works until `done`, and panics if that takes too long.
    pub fn run_until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.step();
        }
    }

    pub fn run_for(&mut self, time: Duration) {
        let deadline = Instant::now() + time;
        while Instant::now() < deadline {
            self.step();
        }
    }

    fn step(&mut self) {
        while let Some(packet) = self.endpoint.receive() {
            self.handle(packet);
        }
        self.tick();
        let now_ms = self.now_ms();
        if let Some(sctp) = &mut self.sctp {
            sctp.tick(now_ms);
        }
        self.pump_sctp();
    }

    /// Says hello, or repeats what was lost.
    pub fn tick(&mut self) {
        let progress = self.dtls.tick(Instant::now());
        self.endpoint.flush(&mut self.dtls);
        self.handle_progress(progress);
    }

    pub fn handle(&mut self, mut packet: Vec<u8>) {
        match classify_packet(&packet) {
            PacketKind::Stun if self.answers_checks => self.endpoint.answer(&packet, &self.login),
            PacketKind::Stun => {}
            PacketKind::Dtls => {
                let progress = self.dtls.feed_packet(&packet, Instant::now());
                self.endpoint.flush(&mut self.dtls);
                self.handle_progress(progress);
            }
            PacketKind::Rtp => {
                if (self.loses)() {
                    self.lost += 1;
                    return;
                }
                let srtp = self.srtp.as_ref().unwrap();
                let len = srtp.unprotect_rtp(&mut packet).unwrap();
                self.rtp.push_back(Rtp::parse(&packet[..len]));
            }
            PacketKind::Rtcp => {
                let srtp = self.srtp.as_ref().unwrap();
                srtp.unprotect_rtcp(&mut packet).unwrap();
                assert_eq!(packet[1], 200);
                self.sender_reports += 1;
            }
            PacketKind::Unknown => panic!("the engine sent {packet:?}"),
        }
    }

    fn handle_progress(&mut self, progress: Result<Progress, DtlsError>) {
        match progress {
            Ok(Progress::Pending) => {}
            Ok(Progress::Connected(keys)) => self.srtp = Some(Srtp::new(&keys)),
            Ok(Progress::AppData) => {
                let now_ms = self.now_ms();
                while let Some(message) = self.dtls.read_app_data().unwrap() {
                    let sctp = self.sctp.as_mut().unwrap();
                    sctp.handle_packet(&message, now_ms).unwrap();
                }
                self.pump_sctp();
            }
            Err(DtlsError::NotRunning) => {}
            Err(e) => self.error = Some(e),
        }
    }

    fn pump_sctp(&mut self) {
        let Some(sctp) = &mut self.sctp else { return };
        while let Some(packet) = sctp.poll_packet() {
            assert_eq!(self.dtls.write_app_data(&packet), Ok(packet.len()));
            self.endpoint.flush(&mut self.dtls);
        }
        while let Some(event) = sctp.poll_event() {
            match event {
                Event::Message { data, .. } => self.messages.push(data),
                event => panic!("unexpected {event:?}"),
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Opens a data channel on stream 0.
    pub fn open_channel(&mut self, label: &str) {
        let mut sctp = Association::new(SctpConfig {
            local_port: 5000,
            remote_port: 5000,
            is_client: true,
        })
        .unwrap();
        sctp.start(self.now_ms());
        let channel = sctp.channel();
        self.sctp = Some(sctp);
        self.run_until("SCTP", |_| channel.is_established());

        let mut open = vec![3, 0, 0, 0, 0, 0, 0, 0, 0, label.len() as u8, 0, 0];
        open.extend(label.as_bytes());
        let now_ms = self.now_ms();
        let sctp = self.sctp.as_mut().unwrap();
        sctp.send_message(0, PPID_DCEP, &open, now_ms).unwrap();
        self.run_until("the data channel", |_| channel.is_open());
    }

    /// Sends feedback of the kind `format`/`kind` about the stream `ssrc`.
    pub fn send_feedback(&self, format: u8, kind: u8, ssrc: u32, details: &[u8]) {
        let words = 2 + details.len() / 4;
        let mut packet = vec![0x80 | format, kind, 0, words as u8, 0, 0, 0, 1];
        packet.extend(ssrc.to_be_bytes());
        packet.extend(details);
        let len = packet.len();
        packet.resize(len + RTCP_TRAILER_LEN, 0);
        let srtp = self.srtp.as_ref().unwrap();
        let len = srtp.protect_rtcp(&mut packet, len).unwrap();
        self.endpoint.send(&packet[..len]);
    }

    pub fn send_pli(&self, ssrc: u32) {
        self.send_feedback(1, 206, ssrc, &[]);
    }

    pub fn send_nack(&self, ssrc: u32, lost: &[u16]) {
        let items: Vec<u8> = lost
            .iter()
            .flat_map(|seq| [(seq >> 8) as u8, *seq as u8, 0, 0])
            .collect();
        self.send_feedback(1, 205, ssrc, &items);
    }

    /// The next `count` RTP packets.
    pub fn receive_rtp(&mut self, count: usize) -> Vec<Rtp> {
        self.run_until("RTP", |browser| browser.rtp.len() >= count);
        self.rtp.drain(..count).collect()
    }
}

/// An engine and the browser that called it.
pub struct Call {
    pub engine: Arc<Engine>,
    pub events: Arc<Recorder>,
    pub offer: Offer,
    pub answer: String,
    pub browser: Browser,
}

pub fn config() -> Config {
    Config {
        max_bitrate_bps: 10_000_000,
        min_bitrate_bps: 0,
        mtu: 1200,
        tailscale_only: false,
    }
}

impl Call {
    /// Exchanges offer and answer, after `change` has had its way with the offer. The browser
    /// calls from an endpoint at `ip`, which is the only candidate in the offer.
    pub fn start(ip: IpAddr, change: impl FnOnce(&mut Offer)) -> Self {
        let events = Arc::new(Recorder::default());
        let engine = new_engine(&config(), &events);
        let mut dtls = Dtls::new().unwrap();
        let endpoint = Endpoint::new(ip, engine.local_port());
        let mut offer = Offer::new(dtls.fingerprint());
        offer.candidates.push(endpoint.addr());
        change(&mut offer);

        let host_ips = ["127.0.0.1".to_owned(), "::1".to_owned()];
        let answer = engine.handle_offer(&offer.to_sdp(), &host_ips).unwrap();
        let role = match offer.setup {
            "passive" => Role::Server,
            _ => Role::Client,
        };
        let fingerprint = field(&answer, "a=fingerprint:sha-256 ");
        dtls.start(role, fingerprint, Instant::now());
        let browser = Browser {
            endpoint,
            dtls,
            login: Login {
                ufrag: offer.ufrag.clone(),
                pwd: offer.pwd.clone(),
                engine_ufrag: field(&answer, "a=ice-ufrag:").to_owned(),
                engine_pwd: field(&answer, "a=ice-pwd:").to_owned(),
            },
            answers_checks: true,
            error: None,
            srtp: None,
            sctp: None,
            rtp: VecDeque::new(),
            sender_reports: 0,
            messages: vec![],
            loses: Box::new(|| false),
            lost: 0,
            started: Instant::now(),
        };
        Self {
            engine: Arc::new(engine),
            events,
            offer,
            answer,
            browser,
        }
    }

    pub fn connect(change: impl FnOnce(&mut Offer)) -> Self {
        let mut call = Self::start(IPV4, change);
        call.nominate(1);
        call.finish_handshake();
        call
    }

    /// Makes the browser's own endpoint the first that the engine hears from.
    pub fn nominate(&self, tag: u8) {
        let browser = &self.browser;
        browser.endpoint.send(&browser.login.check(tag, true));
        wait_for("ICE", || self.engine.stats().ice_connected);
    }

    pub fn finish_handshake(&mut self) {
        let events = &self.events;
        self.browser.run_until("the connection", |browser| {
            browser.srtp.is_some() && events.connected() == 1
        });
        assert_eq!(self.browser.error, None);
        assert_eq!(events.disconnected(), 0);
    }

    /// The SSRCs of the video stream and its retransmissions.
    pub fn video_ssrcs(&self) -> (u32, u32) {
        let group = field(&self.answer, "a=ssrc-group:FID ");
        let (video, rtx) = group.split_once(' ').unwrap();
        (video.parse().unwrap(), rtx.parse().unwrap())
    }

    /// Waits until the engine's statistics are as wanted. They may lag behind the packets.
    pub fn stats_when(&self, what: &str, is_wanted: impl Fn(&Stats) -> bool) -> Stats {
        wait_for(what, || is_wanted(&self.engine.stats()));
        self.engine.stats()
    }
}

pub const SPS: [u8; 8] = [0x67, 0x64, 0x00, 0x32, 0xAC, 0xD9, 0x40, 0x50];
pub const PPS: [u8; 4] = [0x68, 0xEB, 0xEC, 0xB2];

/// An H.264 frame of one slice, with length prefixes.
pub struct Slice {
    data: Vec<u8>,
    is_keyframe: bool,
}

impl Slice {
    pub fn new(is_keyframe: bool, len: usize, fill: u8) -> Self {
        let mut data = (len as u32).to_be_bytes().to_vec();
        data.push(if is_keyframe { 0x65 } else { 0x41 });
        data.resize(4 + len, fill);
        Self { data, is_keyframe }
    }

    pub fn nal(&self) -> &[u8] {
        &self.data[4..]
    }

    pub fn frame(&self, timestamp: u32) -> VideoFrame<'_> {
        let (sps, pps): (&[u8], &[u8]) = match self.is_keyframe {
            true => (&SPS, &PPS),
            false => (&[], &[]),
        };
        VideoFrame {
            codec: VideoCodec::H264,
            data: &self.data,
            is_avcc: true,
            rtp_timestamp_90khz: timestamp,
            is_keyframe: self.is_keyframe,
            vps: &[],
            sps,
            pps,
        }
    }
}
