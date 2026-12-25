//! The queue between encoder and network, after the original's tests/test_rtp_packetizer.c.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use zeroize::Zeroizing;

use super::os::Os;
use super::session::{Backlog, SecureChannel, Session};
use super::{Engine, Ssrcs};
use crate::dtls::{DtlsError, Progress, Role};
use crate::sdp::parse_offer;
use crate::slab::SLAB_SLOTS;
use crate::srtp::{Srtp, SrtpKeys};
use crate::{Config, Events, Result, VideoFrame};

const OFFER: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\n\
    m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 127.0.0.1\r\na=ice-ufrag:peer\r\n\
    a=ice-pwd:peerpassword123456789012\r\na=fingerprint:sha-256 AB:CD\r\na=setup:active\r\n\
    a=mid:0\r\na=recvonly\r\na=rtcp-mux\r\na=rtpmap:96 H264/90000\r\n\
    a=fmtp:96 packetization-mode=1;profile-level-id=640032\r\n";

#[derive(Default)]
struct Counter {
    disconnected: AtomicUsize,
    keyframes: AtomicUsize,
    bitrates: Mutex<Vec<u32>>,
}

impl Events for Counter {
    fn on_connected(&self) {}
    fn on_disconnected(&self) {
        self.disconnected.fetch_add(1, Ordering::Relaxed);
    }
    fn on_request_keyframe(&self) {
        self.keyframes.fetch_add(1, Ordering::Relaxed);
    }
    fn on_target_bitrate(&self, bitrate_bps: u32) {
        self.bitrates.lock().push(bitrate_bps);
    }
    fn on_datachannel_open(&self, _: &str) {}
    fn on_datachannel_message(&self, _: &[u8]) {}
}

/// Takes every packet, but cannot wait for one. Its clock, in microseconds, stands still.
struct StillOs(Arc<AtomicU64>);

impl Os for StillOs {
    fn now_us(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    fn unix_us(&self) -> u64 {
        self.now_us()
    }
    fn random(&self, _: &mut [u8]) -> Result<()> {
        Ok(())
    }
    fn local_port(&self) -> u16 {
        1
    }
    fn is_dual_stack(&self) -> bool {
        false
    }
    fn wait(&self, _: Duration, _: bool) -> io::Result<bool> {
        Err(io::ErrorKind::OutOfMemory.into())
    }
    fn receive(&self, _: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        Err(io::ErrorKind::WouldBlock.into())
    }
    fn send(&self, packet: &[u8], _: SocketAddr) -> io::Result<usize> {
        Ok(packet.len())
    }
}

struct IdleDtls;

impl SecureChannel for IdleDtls {
    fn feed(&mut self, _: &[u8]) -> std::result::Result<Progress, DtlsError> {
        Ok(Progress::Pending)
    }
    fn tick(&mut self) -> std::result::Result<Progress, DtlsError> {
        Ok(Progress::Pending)
    }
    fn flush(&mut self, _: impl FnMut(&[u8]) -> bool) -> bool {
        true
    }
    fn read(&mut self) -> std::result::Result<Option<Vec<u8>>, DtlsError> {
        Ok(None)
    }
    fn has_pending_rx(&self) -> bool {
        false
    }
    fn write(&mut self, message: &[u8]) -> std::result::Result<usize, DtlsError> {
        Ok(message.len())
    }
    fn is_connected(&self) -> bool {
        true
    }
}

/// A connected session with a target of 20 Mbit/s that only moves when told to.
struct Rig {
    engine: Engine,
    session: Session<StillOs, IdleDtls>,
    events: Arc<Counter>,
    clock_us: Arc<AtomicU64>,
}

impl Rig {
    fn new() -> Self {
        let events = Arc::new(Counter::default());
        let config = Config {
            max_bitrate_bps: 0,
            min_bitrate_bps: 0,
            mtu: 0,
            tailscale_only: false,
        };
        let engine = Engine::new(config, Arc::clone(&events) as Arc<dyn Events>).unwrap();
        let clock_us = Arc::new(AtomicU64::new(10_000_000));
        let offer = parse_offer(OFFER, None).unwrap();
        let os = StillOs(Arc::clone(&clock_us));
        let mut session = engine.session(os, (IdleDtls, Role::Server), None, &offer);

        session.srtp = Some(Srtp::new(&SrtpKeys {
            local: Zeroizing::new([1; _]),
            remote: Zeroizing::new([2; _]),
        }));
        session.ice.active = Some("127.0.0.1:9".parse().unwrap());
        engine.shared.connected.store(true, Ordering::Release);
        let bwe = &mut session.path.bwe;
        bwe.target_bps = 20_000_000;
        bwe.delay_target_bps = 20_000_000;
        bwe.loss_target_bps = 20_000_000;
        Self {
            engine,
            session,
            events,
            clock_us,
        }
    }

    fn now_ms(&self) -> u64 {
        self.clock_us.load(Ordering::Relaxed) / 1000
    }

    fn pass_ms(&self, ms: u64) {
        self.clock_us.fetch_add(ms * 1000, Ordering::Relaxed);
    }

    fn send(&self, data: &[u8], is_keyframe: bool, now_ms: u64) -> Result<usize> {
        let frame = VideoFrame {
            data,
            is_keyframe,
            rtp_timestamp_90khz: 90_000,
            ..VideoFrame::default()
        };
        self.engine.shared.send_video(&frame, now_ms)
    }

    fn keyframes(&self) -> usize {
        self.events.keyframes.load(Ordering::Relaxed)
    }

    fn is_keyframe_pending(&self) -> bool {
        self.engine.shared.keyframe_pending.load(Ordering::Acquire)
    }

    fn lose_frame(&self) {
        self.engine
            .shared
            .keyframe_pending
            .store(true, Ordering::Release);
    }
}

fn annex_b(header: u8, len: usize) -> Vec<u8> {
    let mut nal = vec![0, 0, 0, 1, header];
    nal.resize(4 + len, 0x10);
    nal
}

#[test]
fn a_frame_is_queued_whole_or_not_at_all() {
    let rig = Rig::new();
    let slab = &rig.engine.shared.slab;
    // Two packets for each NAL unit.
    let frame = annex_b(0x41, 1200).repeat(10);

    let fill = |count: u32| {
        for _ in 0..count {
            slab.acquire_write().unwrap().commit(12, 12, 0, 1000);
        }
    };
    fill(SLAB_SLOTS - 19);
    let seq = rig.engine.shared.video.lock().seq;
    let refused = rig.send(&frame, false, 1000).unwrap_err();
    assert_eq!(refused.0, "video send queue is full");
    assert_eq!(slab.used(), SLAB_SLOTS - 19);
    assert_eq!(rig.engine.shared.video.lock().seq, seq);
    assert!(rig.is_keyframe_pending());
    assert_eq!(rig.engine.stats().slab_drops, 1);

    slab.peek().unwrap().release();
    assert_eq!(rig.send(&frame, false, 1000), Ok(20));
    assert_eq!(slab.used(), SLAB_SLOTS);
}

#[test]
fn a_frame_too_large_for_the_queue_lowers_the_bitrate() {
    let mut rig = Rig::new();
    let frame = annex_b(0x65, (SLAB_SLOTS as usize + 10) * 1180);
    assert!(rig.send(&frame, true, rig.now_ms()).is_err());
    let shared = Arc::clone(&rig.engine.shared);
    assert_eq!(shared.slab.used(), 0);
    assert!(shared.frame_too_large.load(Ordering::Acquire) && rig.is_keyframe_pending());

    assert_eq!(rig.session.send_video_packets(), Backlog::None);
    assert_eq!(*rig.events.bitrates.lock(), [15_000_000]);
    assert_eq!(rig.session.path.bwe.target_bps, 15_000_000);
    assert_eq!(rig.engine.stats().target_bitrate_bps, 15_000_000);
    assert_eq!(rig.keyframes(), 1);
    assert!(!shared.frame_too_large.load(Ordering::Acquire) && !rig.is_keyframe_pending());
}

#[test]
fn a_keyframe_request_waits_for_its_turn() {
    let mut rig = Rig::new();
    rig.lose_frame();
    rig.session.send_video_packets();
    assert_eq!(rig.keyframes(), 1);

    rig.lose_frame();
    rig.pass_ms(299);
    rig.session.send_video_packets();
    assert_eq!(rig.keyframes(), 1);
    assert!(rig.is_keyframe_pending());

    rig.pass_ms(1);
    rig.session.send_video_packets();
    assert_eq!(rig.keyframes(), 2);
    assert!(!rig.is_keyframe_pending());
}

#[test]
fn old_packets_are_dropped_for_a_new_keyframe() {
    let mut rig = Rig::new();
    rig.lose_frame();
    rig.session.send_video_packets();
    assert_eq!(rig.keyframes(), 1);

    // On a path in trouble only the first of these fit into one burst.
    rig.session.path.note_impairment(10_000_000);
    let slice = annex_b(0x41, 1000);
    for _ in 0..100 {
        assert_eq!(rig.send(&slice, false, rig.now_ms() - 400), Ok(1));
    }
    assert_eq!(rig.session.send_video_packets(), Backlog::None);
    let stats = rig.engine.stats();
    assert!((1..100).contains(&stats.packets_sent));
    assert_eq!(stats.packets_sent + stats.slab_drops, 100);
    assert_eq!(rig.engine.shared.slab.used(), 0);
    assert_eq!(rig.keyframes(), 1);
    assert!(rig.is_keyframe_pending());

    rig.pass_ms(300);
    rig.session.send_video_packets();
    assert_eq!(rig.keyframes(), 2);
    assert!(!rig.is_keyframe_pending());
}

/// The original says nothing either, but still calls itself connected, which is how its host
/// notices the silence.
#[test]
fn a_session_that_can_no_longer_wait_is_over() {
    let mut rig = Rig::new();
    rig.session.run();
    let stats = rig.engine.stats();
    assert!(!stats.connected && !stats.ice_connected);
    assert_eq!(rig.events.disconnected.load(Ordering::Relaxed), 1);
}

#[test]
fn ssrcs_are_never_zero_and_never_equal() {
    let choose = |video, rtx, audio| {
        let Ssrcs { video, rtx, audio } = Ssrcs::choose([video, rtx, audio]);
        [video, rtx, audio]
    };
    assert_eq!(choose(1, 2, 3), [1, 2, 3]);
    assert_eq!(
        choose(0, 0, 0),
        [
            0x5441_494C,
            0x5441_494C ^ 0xA5A5_5A5A,
            0x5441_494C ^ 0x4155_4449
        ]
    );
    assert_eq!(choose(7, 7, 7), [7, 7 ^ 0xA5A5_5A5A, 7 ^ 0x4155_4449]);
    assert_eq!(choose(7, 9, 9), [7, 9, 7 ^ 0x4155_4449]);
    // Where the first substitute is 0 or taken too.
    assert_eq!(choose(0xA5A5_5A5A, 0, 1), [0xA5A5_5A5A, 0x5254_5801, 1]);
    assert_eq!(choose(0x4155_4449, 1, 0), [0x4155_4449, 1, 0x4155_4401]);
}
