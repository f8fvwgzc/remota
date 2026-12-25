//! Replays sessions of the original C engine: the same packets, calls and socket errors at the
//! same times must give the same packets, events and state, byte for byte.
//!
//! In a recording, `>` marks what went in. `wait` is one turn of the I/O loop, with a digest of
//! the state it starts from. DTLS is scripted by the datagrams themselves; see [`ScriptedDtls`].

use std::collections::VecDeque;
use std::fmt::Write;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use zeroize::Zeroizing;

use super::ice::normalize;
use super::os::Os;
use super::session::{Backlog, SecureChannel, Session};
use super::shared::Shared;
use super::{Accepted, Engine, Local, Ssrcs, Stage};
use crate::dtls::{DtlsError, Progress};
use crate::rtp::golden::{assert_same_lines, bytes_of, fnv, num};
use crate::srtp::SrtpKeys;
use crate::{Config, Events, Result, VideoCodec, VideoFrame};

/// Set it to replay other recordings than the ones kept here.
const DIR_VARIABLE: &str = "REMOTA_RTC_ENGINE_TRACES";
/// Set it when a replay fails, together with the same option of the recorder, to see the state
/// instead of its digest.
const VERBOSE_VARIABLE: &str = "REMOTA_RTC_ENGINE_VERBOSE";

#[test]
fn matches_the_recorded_original() {
    let dir = std::env::var(DIR_VARIABLE)
        .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/engine").to_owned());
    let mut count = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "trace") {
            replay_file(&path);
            count += 1;
        }
    }
    assert!(count > 0);
}

fn replay_file(path: &Path) {
    eprintln!("{}", path.display());
    let expected = std::fs::read_to_string(path).unwrap();
    assert_same_lines(&replay(&expected), &expected);
}

/// The world around one session.
#[derive(Default)]
struct World(Mutex<State>);

#[derive(Default)]
struct State {
    out: String,
    now_us: u64,
    random: u64,
    random_mode: u8,
    socket_error: i32,
    socket_errors: u32,
    incoming: VecDeque<(SocketAddr, Vec<u8>)>,
    is_dual_stack: bool,
    next_tick: i32,
    stop_on: String,
}

impl World {
    fn log(&self, line: &str) {
        let mut state = self.0.lock();
        state.out.push_str(line);
        state.out.push('\n');
    }
}

fn show(addr: SocketAddr) -> SocketAddr {
    (addr.ip().to_canonical(), addr.port()).into()
}

struct FakeOs(Arc<World>);

impl Os for FakeOs {
    fn now_us(&self) -> u64 {
        self.0.0.lock().now_us
    }

    fn unix_us(&self) -> u64 {
        1_700_000_000_123_456 + self.now_us()
    }

    fn random(&self, out: &mut [u8]) -> Result<()> {
        let mut state = self.0.0.lock();
        let mode = std::mem::take(&mut state.random_mode);
        if mode == 2 {
            return Err(crate::RtcError("scripted".into()));
        }
        for byte in out {
            state.random = state
                .random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *byte = if mode == 1 {
                0
            } else {
                (state.random >> 56) as u8
            };
        }
        Ok(())
    }

    fn local_port(&self) -> u16 {
        40_000
    }

    fn is_dual_stack(&self) -> bool {
        self.0.0.lock().is_dual_stack
    }

    fn wait(&self, _: Duration, _: bool) -> io::Result<bool> {
        unreachable!("the replay is the loop")
    }

    fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut state = self.0.0.lock();
        let (from, packet) = state
            .incoming
            .pop_front()
            .ok_or(io::ErrorKind::WouldBlock)?;
        let len = packet.len().min(buf.len());
        buf[..len].copy_from_slice(&packet[..len]);
        Ok((len, from))
    }

    fn send(&self, packet: &[u8], to: SocketAddr) -> io::Result<usize> {
        let mut state = self.0.0.lock();
        state.now_us += 7;
        let (to, len) = (show(to), packet.len());
        if state.socket_errors > 0 {
            state.socket_errors -= 1;
            writeln!(state.out, "no {to} {len}").unwrap();
            return Err(io::Error::from_raw_os_error(state.socket_error));
        }
        writeln!(state.out, "tx {to} {len} {:016x}", fnv(packet)).unwrap();
        Ok(len)
    }
}

/// Byte 13 of a datagram says what it does (1 connects, 3 fails), byte 14 how many datagrams
/// answer it, and byte 15 how many messages it carries.
struct ScriptedDtls {
    world: Arc<World>,
    is_client: bool,
    is_connected: bool,
    has_failed: bool,
    has_ended: bool,
    waiting: VecDeque<Vec<u8>>,
    messages: usize,
    made: usize,
    ticks: u32,
}

impl ScriptedDtls {
    fn emit(&mut self, kind: u8, len: usize) {
        if self.waiting.len() >= 32 {
            self.waiting.pop_front();
        }
        let [.., high, low] = self.made.to_be_bytes();
        let mut datagram = vec![kind, 254, 253, high, low];
        datagram.resize(len, 0x55);
        self.waiting.push_back(datagram);
        self.made += 1;
    }

    fn connect(&mut self) -> Progress {
        self.is_connected = true;
        let key = |first: u8| Zeroizing::new(std::array::from_fn(|i| first + i as u8));
        Progress::Connected(SrtpKeys {
            local: key(1),
            remote: key(101),
        })
    }
}

impl SecureChannel for ScriptedDtls {
    fn feed(&mut self, datagram: &[u8]) -> std::result::Result<Progress, DtlsError> {
        if self.has_failed {
            return Err(DtlsError::NotRunning);
        }
        let (code, answers, messages) = match datagram {
            [
                _,
                _,
                _,
                _,
                _,
                _,
                _,
                _,
                _,
                _,
                _,
                _,
                _,
                code,
                answers,
                messages,
                ..,
            ] => (*code, *answers, *messages),
            _ => (0, 0, 0),
        };
        for _ in 0..answers {
            self.emit(22, 40 + self.made % 50);
        }
        if self.is_connected {
            self.messages += usize::from(messages);
            self.has_ended |= code == 3;
            return Ok(Progress::AppData);
        }
        match code {
            1 => {
                self.messages += usize::from(messages);
                Ok(self.connect())
            }
            3 => {
                self.has_failed = true;
                Err(DtlsError::Handshake)
            }
            _ => Ok(Progress::Pending),
        }
    }

    fn tick(&mut self) -> std::result::Result<Progress, DtlsError> {
        if self.is_client && self.ticks.is_multiple_of(10) {
            self.emit(22, 60);
        }
        self.ticks += 1;
        let next = std::mem::take(&mut self.world.0.lock().next_tick);
        match next {
            0 => Ok(Progress::Pending),
            1 => Ok(self.connect()),
            _ => {
                self.has_failed = true;
                Err(DtlsError::Handshake)
            }
        }
    }

    fn flush(&mut self, mut send: impl FnMut(&[u8]) -> bool) -> bool {
        while let Some(datagram) = self.waiting.front() {
            if !send(datagram) {
                return false;
            }
            self.waiting.pop_front();
        }
        true
    }

    fn read(&mut self) -> std::result::Result<Option<Vec<u8>>, DtlsError> {
        if !self.is_connected() {
            return Err(DtlsError::NotRunning);
        }
        if self.messages > 0 {
            self.messages -= 1;
            return Ok(Some(vec![0; 30]));
        }
        if self.has_ended {
            self.has_failed = true;
            return Err(DtlsError::PeerClosed);
        }
        Ok(None)
    }

    fn has_pending_rx(&self) -> bool {
        self.messages > 0 || self.has_ended
    }

    fn write(&mut self, message: &[u8]) -> std::result::Result<usize, DtlsError> {
        if !self.is_connected() {
            return Err(DtlsError::NotRunning);
        }
        if !self.waiting.is_empty() {
            return Ok(0);
        }
        let len = message.len();
        self.world.log(&format!("app {len}"));
        self.emit(23, if len < 250 { len + 37 } else { 300 });
        Ok(len)
    }

    fn is_connected(&self) -> bool {
        self.is_connected && !self.has_failed
    }
}

struct LoggedEvents {
    world: Arc<World>,
    shared: OnceLock<Weak<Shared>>,
}

impl LoggedEvents {
    fn log(&self, name: &str, value: usize) {
        self.world.log(&format!("ev {name} {value}"));
        if self.world.0.lock().stop_on == name {
            let shared = self.shared.get().and_then(Weak::upgrade).unwrap();
            shared.stop.store(true, Ordering::Release);
        }
    }
}

impl Events for LoggedEvents {
    fn on_connected(&self) {
        self.log("connected", 0);
    }

    fn on_disconnected(&self) {
        self.log("disconnected", 0);
    }

    fn on_request_keyframe(&self) {
        self.log("keyframe", 0);
    }

    fn on_target_bitrate(&self, bitrate_bps: u32) {
        self.log("bitrate", bitrate_bps as usize);
    }

    fn on_datachannel_open(&self, label: &str) {
        self.log("open", label.len());
    }

    fn on_datachannel_message(&self, data: &[u8]) {
        self.log("message", data.len());
    }
}

struct Replay {
    world: Arc<World>,
    engine: Engine,
    session: Option<Session<FakeOs, ScriptedDtls>>,
}

fn replay(script: &str) -> String {
    let mut inputs = script.lines().filter(|line| line.starts_with('>'));
    let mut command = || {
        let line = inputs.next().expect("the recording goes on");
        let words: Vec<&str> = line[2..].splitn(8, ' ').collect();
        (line, words)
    };
    let world = Arc::new(World::default());
    let (line, open) = command();
    world.log(line);
    let mut replay = Replay::open(Arc::clone(&world), &open[1..]);

    // Up to and including the offer.
    while replay.session.is_none() {
        let (line, words) = command();
        world.log(line);
        replay.run(line, &words);
    }
    let shared = Arc::clone(&replay.engine.shared);
    let mut backlog = Backlog::None;
    while !shared.is_stopped() {
        replay.log_state(backlog);
        loop {
            let (line, words) = command();
            world.log(line);
            replay.run(line, &words);
            if matches!(words[0], "go" | "stop") {
                break;
            }
        }
        let session = replay.session.as_mut().unwrap();
        let has_packets = !world.0.lock().incoming.is_empty();
        if has_packets {
            session.receive();
        }
        if !shared.is_stopped() {
            backlog = session.step();
        }
    }
    world.log(&format!("wait 0 0 {}", replay.describe()));
    std::mem::take(&mut world.0.lock().out)
}

impl Replay {
    fn open(world: Arc<World>, args: &[&str]) -> Self {
        {
            let mut state = world.0.lock();
            state.now_us = 10_000_000;
            state.random = 42;
            state.is_dual_stack = args[4] == "1";
            state.stop_on = args[5].to_owned();
        }
        let config = Config {
            max_bitrate_bps: num(args[0]),
            min_bitrate_bps: num(args[1]),
            mtu: num(args[2]),
            tailscale_only: args[3] == "1",
        };
        let events = Arc::new(LoggedEvents {
            world: Arc::clone(&world),
            shared: OnceLock::new(),
        });
        let engine = Engine::new(config, Arc::clone(&events) as Arc<dyn Events>).unwrap();
        events.shared.set(Arc::downgrade(&engine.shared)).unwrap();
        Self {
            world,
            engine,
            session: None,
        }
    }

    fn run(&mut self, line: &str, words: &[&str]) {
        let engine = &self.engine;
        let result = |result: Result<usize>| match result {
            Ok(value) => format!("rc {value}"),
            Err(error) => format!("rc {}", original_code(&error.0)),
        };
        match words {
            ["id", ufrag, pwd, tie_breaker, video, rtx, audio] => {
                self.engine.local = Local {
                    port: 40_000,
                    ufrag: (*ufrag).into(),
                    pwd: (*pwd).into(),
                    fingerprint: "AA:BB".into(),
                    tie_breaker: num(tie_breaker),
                    ssrcs: Ssrcs {
                        video: num(video),
                        rtx: num(rtx),
                        audio: num(audio),
                    },
                    max_payload: self.engine.local.max_payload,
                };
            }
            ["codec", name] => engine.set_preferred_codec(Some(name)),
            ["offer", ..] => self.start(&sdp_of(line)),
            ["reoffer", ..] => {
                let answer = engine.renegotiate_offer(&sdp_of(line), &host_ips());
                self.log_answer(answer);
            }
            ["rx", from, data] => {
                let mut state = self.world.0.lock();
                let mut from = from.parse().unwrap();
                if state.is_dual_stack {
                    from = normalize(from, true).unwrap();
                }
                let data = if *data == "-" { vec![] } else { bytes_of(data) };
                state.incoming.push_back((from, data));
            }
            ["go", us] => self.world.0.lock().now_us += num::<u64>(us),
            ["stop"] => engine.shared.stop.store(true, Ordering::Release),
            ["tick", code] => self.world.0.lock().next_tick = num(code),
            ["random", mode] => self.world.0.lock().random_mode = num(mode),
            ["sock", kind, count] => {
                let mut state = self.world.0.lock();
                state.socket_errors = num(count);
                state.socket_error = match *kind {
                    "again" => libc::EAGAIN,
                    "nobufs" => libc::ENOBUFS,
                    "intr" => libc::EINTR,
                    _ => libc::EHOSTUNREACH,
                };
            }
            ["limits", min, max] => engine.set_bitrate_limits(num(min), num(max)),
            ["tailscale", enabled] => engine.set_tailscale_only(*enabled == "1"),
            ["audio", len, timestamp, seed] => {
                let packet = filled(num(len), num(seed));
                let sent = engine.send_audio_packet(&packet, num(timestamp));
                self.world.log(&result(sent.map(|()| 0)));
            }
            ["message", len] => {
                let sent = engine.send_datachannel_binary(&vec![0; num(len)]);
                self.world.log(&result(sent.map(|()| 0)));
            }
            ["video", h265, avcc, key, timestamp, seed, sets, nals] => {
                let now_ms = self.world.0.lock().now_us / 1000;
                let (seed, is_h265) = (num(seed), *h265 == "1");
                let data = access_unit(is_h265, *avcc == "1", *key == "1", seed, nals);
                let set = |i: u32, len: usize| match *sets {
                    "1" => filled(len, seed + i),
                    _ => vec![],
                };
                let vps = if is_h265 { set(0, 24) } else { vec![] };
                let frame = VideoFrame {
                    codec: if is_h265 {
                        VideoCodec::H265
                    } else {
                        VideoCodec::H264
                    },
                    data: &data,
                    is_avcc: *avcc == "1",
                    rtp_timestamp_90khz: num(timestamp),
                    is_keyframe: *key == "1",
                    vps: &vps,
                    sps: &set(1, 20),
                    pps: &set(2, 6),
                };
                let sent = engine.shared.send_video(&frame, now_ms);
                self.world.log(&result(sent));
            }
            _ => panic!("unknown input: {line}"),
        }
    }

    fn start(&mut self, sdp: &str) {
        let mut negotiation = self.engine.negotiation.lock();
        let accepted = self.engine.accept(&negotiation, sdp, &host_ips());
        let Accepted {
            offer,
            role,
            sctp,
            answer,
        } = accepted.unwrap();
        negotiation.stage = Stage::Started {
            offer: Box::new(offer.clone()),
            role,
        };
        drop(negotiation);
        let dtls = ScriptedDtls {
            world: Arc::clone(&self.world),
            is_client: role == crate::dtls::Role::Client,
            is_connected: false,
            has_failed: false,
            has_ended: false,
            waiting: VecDeque::new(),
            messages: 0,
            made: 0,
            ticks: 0,
        };
        let os = FakeOs(Arc::clone(&self.world));
        self.session = Some(self.engine.session(os, (dtls, role), sctp, &offer));
        self.log_answer(Ok(answer));
    }

    fn log_answer(&self, answer: Result<String>) {
        self.world.log(&match answer {
            Ok(answer) => format!("answer {:016x}", fnv(answer.as_bytes())),
            Err(error) => format!("answer {error}"),
        });
    }

    fn log_state(&self, backlog: Backlog) {
        self.world.log(&format!(
            "wait {} {} {}",
            backlog.timeout().as_micros(),
            u8::from(backlog == Backlog::Blocked),
            self.describe()
        ));
    }

    fn describe(&self) -> String {
        let session = self.session.as_ref().unwrap();
        let shared = &self.engine.shared;
        let stats = shared.stats();
        let (bwe, flag) = (&session.path.bwe, u8::from);
        let is_set = |flag: &std::sync::atomic::AtomicBool| u8::from(flag.load(Ordering::Acquire));
        let state = [
            format!("at={}", self.world.0.lock().now_us),
            format!("{:016x}", stats.rtt_ms.to_bits()),
            format!("{:016x}", bwe.qdelay_ms.to_bits()),
            format!("bwe={},{},{}", bwe.target_bps, bwe.min_bps, bwe.max_bps)
                + &format!(",{}", stats.available_outgoing_bitrate_bps)
                + &format!(",{}", stats.target_bitrate_bps),
            format!("video={}", shared.video.lock().seq),
            format!("media={}", session.media.describe()),
            format!("ice={}", session.ice.describe()),
            format!("up={},{}", flag(stats.connected), flag(stats.ice_connected))
                + &format!(",{}", flag(stats.dtls_connected)),
            format!("kf={}", is_set(&shared.keyframe_pending))
                + &format!(",{}", is_set(&shared.frame_too_large)),
            format!("slab={},{}", shared.slab.used(), stats.slab_drops),
            format!("sent={},{}", stats.packets_sent, stats.bytes_sent)
                + &format!(",{},{}", stats.frames_sent, stats.keyframes_sent),
            format!("fb={},{}", stats.pli_count, stats.fir_count)
                + &format!(",{},{}", stats.nack_count, stats.rtcp_rr_received),
            format!("rtx={}", stats.retransmitted_packets_sent)
                + &format!(",{}", stats.retransmitted_bytes_sent),
            format!("sr={}", stats.rtcp_sr_sent),
            format!(
                "audio={},{}",
                stats.audio_packets_sent, stats.audio_bytes_sent
            ) + &format!(",{}", stats.negotiated_audio_pt)
                + &format!(
                    ",{},{}",
                    flag(stats.audio_enabled),
                    flag(stats.audio_stereo)
                ),
        ]
        .join(" ");
        if std::env::var_os(VERBOSE_VARIABLE).is_some() {
            state
        } else {
            format!("{:016x}", fnv(state.as_bytes()))
        }
    }
}

fn original_code(error: &str) -> i32 {
    match error {
        "audio send queue is full" | "not connected" | "data channel is not open" => -2,
        "data channel send queue is full" => -3,
        _ => -1,
    }
}

fn sdp_of(line: &str) -> String {
    let (_, sdp) = line[2..].split_once(' ').unwrap();
    sdp.replace('|', "\r\n")
}

fn host_ips() -> [String; 2] {
    ["100.64.0.1".into(), "192.168.1.2".into()]
}

fn filled(len: usize, seed: u32) -> Vec<u8> {
    (0..len)
        .map(|i| (1 + (seed as usize + i * 31) % 250) as u8)
        .collect()
}

fn access_unit(is_h265: bool, is_avcc: bool, is_key: bool, seed: u32, nals: &str) -> Vec<u8> {
    let header: &[u8] = match (is_h265, is_key) {
        (false, true) => &[0x65],
        (false, false) => &[0x41],
        (true, true) => &[0x26, 1],
        (true, false) => &[0x02, 1],
    };
    let mut out = Vec::new();
    for (i, len) in nals.split(',').filter(|len| *len != "-").enumerate() {
        let mut nal = filled(num(len), seed + i as u32);
        for (byte, value) in nal.iter_mut().zip(header) {
            *byte = *value;
        }
        let prefix = if is_avcc { nal.len() as u32 } else { 1 };
        out.extend(prefix.to_be_bytes());
        out.extend(nal);
    }
    out
}
