use std::sync::atomic::AtomicUsize;

use objc2::rc::{Retained, Weak};
use objc2::runtime::NSObject;
use parking_lot::MutexGuard;
use remota_core::pacer::INITIAL_BYTES_PER_SEC;
use remota_rtc::RtcError;

use super::super::opus::CHANNELS;
use super::super::shared::ThreadSafe;
use super::super::sound::PcmSink;
use super::super::testing::{FakeLink, FakeLinks, eventually, offer};
use super::*;

/// Remembers what the session hears, and can be held up.
#[derive(Default)]
struct Listener {
    heard: Mutex<Vec<String>>,
    busy: Mutex<()>,
}

impl Listener {
    fn hear(&self, what: String) {
        self.heard.lock().push(what);
        drop(self.busy.lock());
    }

    fn heard(&self, what: &str) -> usize {
        self.heard
            .lock()
            .iter()
            .filter(|heard| *heard == what)
            .count()
    }
}

impl TransportEvents for Listener {
    fn connected(&self) {
        self.hear("connected".into());
    }

    fn disconnected(&self) {
        self.hear("disconnected".into());
    }

    fn message(&self, data: &[u8]) {
        self.hear(format!("message {}", data.len()));
    }

    fn keyframe_requested(&self) {
        self.hear("keyframe".into());
    }
}

struct Fixture {
    transport: Arc<Transport>,
    link: Arc<FakeLink>,
    listener: Arc<Listener>,
    pacer: Arc<TransferPacer>,
}

fn fixture_with_sound(sound: Option<SoundSource>) -> Fixture {
    let (links, pacer) = (FakeLinks::default(), Arc::<TransferPacer>::default());
    let listener = Arc::<Listener>::default();
    let transport = Transport::new(&links.factory(), sound, pacer.clone()).unwrap();
    let events: Arc<dyn TransportEvents> = listener.clone();
    transport.set_events(Arc::downgrade(&events));
    Fixture {
        transport,
        link: links.last(),
        listener,
        pacer,
    }
}

fn fixture() -> Fixture {
    fixture_with_sound(None)
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.transport.close();
    }
}

#[test]
fn an_engine_that_cannot_start_is_an_error() {
    let broken: LinkFactory = Box::new(|_| Err(RtcError("no socket".into())));
    let error = Transport::new(&broken, None, Arc::default()).err().unwrap();
    assert_eq!(
        (error.message.as_str(), error.status),
        ("Failed to initialize RemotaRTC engine.", 500)
    );
}

#[test]
fn negotiation_prepares_the_link_and_names_what_goes_wrong() {
    let f = fixture();
    let error = f
        .transport
        .negotiate(
            &OfferRequest {
                host_ips: vec![],
                ..offer()
            },
            |_| (),
        )
        .unwrap_err();
    assert_eq!(
        error.message,
        "No host IP available for RemotaRTC negotiation."
    );
    assert!(f.link.calls.lock().is_empty());

    *f.link.offer_error.lock() = Some("no candidates".into());
    let error = f
        .transport
        .negotiate(&offer(), |_| panic!("not negotiated"))
        .unwrap_err();
    assert_eq!(
        error.message,
        "RemotaRTC failed to negotiate SDP offer (no candidates)."
    );

    *f.link.offer_error.lock() = None;
    f.link.calls.lock().clear();
    let over_tailnet = OfferRequest {
        direct: false,
        max_bitrate_mbps: Some(80),
        ..offer()
    };
    let mut limits = None;
    let answer = f
        .transport
        .negotiate(&over_tailnet, |negotiated| limits = Some(negotiated))
        .unwrap();
    assert_eq!(answer, "answer to offer");
    assert_eq!(limits.unwrap().max_blocks_per_frame, 36864);
    let expected = [
        "codec H264",
        "tailscale-only true",
        "limits 300000 50000000",
        "offer offer",
    ];
    assert_eq!(f.link.calls.lock()[..], expected);

    f.transport.close();
    assert_eq!(
        f.transport.negotiate(&offer(), |_| ()).unwrap_err().message,
        "Session closed."
    );
}

#[test]
fn closing_during_negotiation_ends_it() {
    let f = fixture();
    let error = f
        .transport
        .negotiate(&offer(), |_| f.transport.close())
        .unwrap_err();
    assert_eq!(error.message, "Session closed.");
}

#[test]
fn hevc_is_used_when_wanted_and_supported() {
    let wants = |codec: Option<&str>, preferred: Option<&str>| {
        let (codec, preferred_codec) = (codec.map(Into::into), preferred.map(Into::into));
        wants_hevc(&OfferRequest {
            codec,
            preferred_codec,
            ..offer()
        })
    };
    assert_eq!(wants(Some(" hevc "), None), hevc_supported());
    assert_eq!(wants(Some("H265"), Some("H264")), hevc_supported());
    assert_eq!(wants(None, Some("h265")), hevc_supported());
    assert_eq!(wants(Some("auto"), Some("HEVC")), hevc_supported());
    assert!(!wants(None, None));
    assert!(!wants(Some("H264"), Some("H265")));
    assert!(!wants(Some("av1"), Some("H265")));
}

#[test]
fn a_connection_is_reported_once_the_answer_is_done() {
    let f = fixture();
    let (link, listener) = (f.link.clone(), f.listener.clone());
    f.transport
        .negotiate(&offer(), move |_| {
            link.connect();
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(listener.heard("connected"), 0);
        })
        .unwrap();
    eventually("connected", || f.listener.heard("connected") == 1);
    assert_eq!(f.transport.summary()["connectionState"], "connected");

    let late = fixture();
    late.transport.negotiate(&offer(), |_| ()).unwrap();
    assert_eq!(late.transport.summary()["connectionState"], "connecting");
    assert_eq!(late.transport.summary()["iceState"], "checking");
    late.link.connect();
    eventually("connected", || late.listener.heard("connected") == 1);
}

#[test]
fn events_arrive_in_order_until_the_transport_closes() {
    let f = fixture();
    f.transport.negotiate(&offer(), |_| ()).unwrap();
    f.link.connect();
    f.link.events.on_datachannel_open("control");
    for length in 0..5 {
        f.link.events.on_datachannel_message(&vec![0; length]);
    }
    f.link.events.on_disconnected();
    eventually("disconnected", || f.listener.heard("disconnected") == 1);
    let expected = [
        "connected",
        "message 0",
        "message 1",
        "message 2",
        "message 3",
        "message 4",
        "disconnected",
    ];
    assert_eq!(f.listener.heard.lock()[..], expected);

    f.transport.close();
    f.link.events.on_datachannel_message(b"late");
    f.link.events.on_request_keyframe();
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(f.listener.heard.lock().len(), 7);
}

#[test]
fn keyframe_requests_reach_the_session_at_most_every_150_ms() {
    let f = fixture();
    f.link.events.on_request_keyframe();
    f.link.events.on_request_keyframe();
    assert_eq!(f.listener.heard("keyframe"), 1);
}

#[test]
fn a_flood_of_messages_is_dropped() {
    let f = fixture();
    let busy: MutexGuard<'_, ()> = f.listener.busy.lock();
    for _ in 0..MAX_PENDING_MESSAGES + 50 {
        f.link.events.on_datachannel_message(b"x");
    }
    assert_eq!(f.transport.pending.lock().messages, MAX_PENDING_MESSAGES);
    drop(busy);
    eventually("all delivered", || f.transport.pending.lock().messages == 0);
    assert_eq!(f.listener.heard("message 1"), MAX_PENDING_MESSAGES);

    let busy = f.listener.busy.lock();
    let half = vec![0; MAX_PENDING_BYTES / 2];
    for _ in 0..3 {
        f.link.events.on_datachannel_message(&half);
    }
    assert_eq!(f.transport.pending.lock().bytes, MAX_PENDING_BYTES);
    drop(busy);
    eventually("all delivered", || f.transport.pending.lock().bytes == 0);
    assert_eq!(f.listener.heard(&format!("message {}", half.len())), 2);
}

#[test]
fn updates_need_a_negotiated_session() {
    let f = fixture();
    assert!(!f.transport.update(Some(5), true, Some(30)));
    f.transport.negotiate(&offer(), |_| ()).unwrap();
    f.link.calls.lock().clear();
    assert!(f.transport.update(Some(5), false, Some(30)));
    assert!(f.link.calls.lock().is_empty());
    assert!(f.transport.update(Some(5), true, None));
    assert!(f.transport.update(None, true, Some(0)));
    assert_eq!(
        f.link.calls.lock()[..],
        ["limits 300000 5000000", "limits 300000 25000000"]
    );
    f.transport.close();
    assert!(!f.transport.update(Some(5), true, None));
}

#[test]
fn the_link_and_the_encoder_agree_on_the_last_limit() {
    let f = fixture();
    f.transport.negotiate(&offer(), |_| ()).unwrap();
    for round in 0..3000 {
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for mbps in [5, 10] {
                let (transport, start) = (&f.transport, &start);
                scope.spawn(move || {
                    start.wait();
                    assert!(transport.update(Some(mbps), true, None));
                });
            }
        });
        let cap = f.transport.video.bitrate_cap_bps();
        let last = f.link.calls.lock().last().unwrap().clone();
        assert_eq!(last, format!("limits 300000 {cap}"), "round {round}");
    }
}

#[test]
fn a_silent_viewer_is_lost() {
    let second = 1_000_000_000;
    let start = 100 * second;
    let mut liveness = Liveness::new(start);
    let waiting = Stats::default();
    assert!(!liveness.is_lost(&waiting, false, start, start + 14 * second));
    assert!(liveness.is_lost(&waiting, false, start, start + 15 * second));
    assert!(!liveness.is_lost(&waiting, true, start, start + 60 * second));

    // Without any receiver reports, silence proves nothing.
    let mut stats = Stats {
        connected: true,
        ..Default::default()
    };
    assert!(!liveness.heard_from_peer(&stats));
    assert!(!liveness.is_lost(&stats, true, start, start + 60 * second));
    stats.pli_count = 1;
    assert!(liveness.heard_from_peer(&stats));
    assert!(!liveness.is_lost(&stats, true, start, start + 60 * second));
    stats.rtcp_rr_received = 1;
    assert!(liveness.heard_from_peer(&stats));
    assert!(!liveness.heard_from_peer(&stats));
    assert!(!liveness.is_lost(&stats, true, start, start + 7 * second));
    assert!(liveness.is_lost(&stats, true, start, start + 7 * second + second / 2));
}

#[test]
fn the_watchdog_notices_a_viewer_that_vanished() {
    let f = fixture();
    f.transport.negotiate(&offer(), |_| ()).unwrap();
    f.link.connect();
    f.link.stats.lock().rtcp_rr_received = 1;
    let connected = Instant::now();
    eventually("disconnected", || f.listener.heard("disconnected") == 1);
    let silence = connected.elapsed().as_secs_f64();
    assert!((7.5..12.0).contains(&silence), "{silence}");
    assert!(!f.transport.is_closed(), "closing is up to the session");
}

#[derive(Default)]
struct Microphone {
    sink: Mutex<Option<PcmSink>>,
    starts: AtomicUsize,
    stops: Arc<AtomicUsize>,
}

struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Microphone {
    fn source(self: &Arc<Self>) -> SoundSource {
        let microphone = self.clone();
        Arc::new(move |sink| {
            *microphone.sink.lock() = Some(sink);
            microphone.starts.fetch_add(1, Ordering::SeqCst);
            Box::new(Running(microphone.stops.clone()))
        })
    }

    fn play(&self, packets: usize) {
        let sink = self.sink.lock().clone().unwrap();
        sink(&vec![100; packets * FRAMES_PER_PACKET * CHANNELS]);
    }

    fn counts(&self) -> (usize, usize) {
        (
            self.starts.load(Ordering::SeqCst),
            self.stops.load(Ordering::SeqCst),
        )
    }
}

#[test]
fn sound_follows_the_negotiation_and_keeps_its_clock() {
    // The clock starts with the process, and this test looks back in time.
    now_ns();
    std::thread::sleep(Duration::from_millis(600));
    let microphone = Arc::<Microphone>::default();
    let f = fixture_with_sound(Some(microphone.source()));
    assert_eq!(f.transport.renegotiate_sound("sdp").unwrap(), None);
    f.transport.negotiate(&offer(), |_| ()).unwrap();
    assert_eq!(microphone.counts(), (0, 0));

    f.link.stats.lock().audio_enabled = true;
    assert_eq!(
        f.transport.renegotiate_sound("sdp").unwrap().unwrap(),
        "answer to sdp"
    );
    f.transport.renegotiate_sound("sdp").unwrap();
    assert_eq!(microphone.counts(), (1, 0));
    microphone.play(3);
    let timestamps = || {
        f.link
            .sound
            .lock()
            .iter()
            .map(|(_, timestamp)| *timestamp)
            .collect::<Vec<_>>()
    };
    assert_eq!(timestamps(), [0, 960, 1920]);

    // Half a second of silence moves the clock along, a short hiccup does not.
    f.transport.sound.lock().last_packet_ns = now_ns() - 500_000_000;
    microphone.play(1);
    let jumped = timestamps()[3];
    assert!(
        (2880 + 24_000..2880 + 24_000 + 4_800).contains(&jumped),
        "{jumped}"
    );
    f.transport.sound.lock().last_packet_ns = now_ns() - 50_000_000;
    microphone.play(1);
    assert_eq!(timestamps()[4], jumped + 960);

    f.link.stats.lock().audio_enabled = false;
    f.transport.renegotiate_sound("sdp").unwrap();
    assert_eq!(microphone.counts(), (1, 1));
    microphone.play(1);
    assert_eq!(timestamps().len(), 5);

    // Any pause counts when sound is turned on again.
    f.transport.sound.lock().last_packet_ns = now_ns() - 50_000_000;
    f.link.stats.lock().audio_enabled = true;
    f.transport.renegotiate_sound("sdp").unwrap();
    microphone.play(1);
    assert!(timestamps()[5] >= jumped + 1920 + 2_400);

    *f.link.offer_error.lock() = Some("bad".into());
    let error = f.transport.renegotiate_sound("sdp").unwrap_err();
    assert_eq!(
        error.message,
        "RemotaRTC failed to renegotiate audio offer (bad)."
    );
    f.transport.close();
    assert_eq!(microphone.counts(), (2, 2));
}

#[test]
fn closing_twice_is_harmless_and_leaves_nothing_behind() {
    let f = fixture();
    f.pacer.note_congestion();
    assert_eq!(f.pacer.current_cap(), INITIAL_BYTES_PER_SEC);
    f.transport.close();
    f.transport.close();
    assert_eq!(
        f.pacer.current_cap(),
        0,
        "no session is left to make room for"
    );
    assert_eq!(f.link.calls.lock()[..], ["close"]);
    assert_eq!(
        f.transport.summary(),
        json!({ "connectionState": "closed", "iceState": "closed" })
    );
    assert_eq!(f.transport.stats(), json!({}));
    f.transport.send_text("late");
    f.transport.send_binary(b"late");
    assert_eq!(f.link.calls.lock().len(), 1);

    let weak = Arc::downgrade(&f.transport);
    drop(f);
    eventually("the session thread let go", || weak.upgrade().is_none());
}

#[test]
fn durations_become_samples() {
    assert_eq!(samples_in(20_000_000), 960);
    assert_eq!(samples_in(1_020_833), 48);
    assert_eq!(samples_in(100_000_000_000_000), (4_800_000_000u64) as u32);
}

#[test]
fn sound_obeys_the_last_of_several_offers() {
    for round in 0..300 {
        let microphone = Arc::<Microphone>::default();
        let f = fixture_with_sound(Some(microphone.source()));
        f.transport.negotiate(&offer(), |_| ()).unwrap();
        std::thread::scope(|scope| {
            for sdp in ["sound on", "sound off"] {
                let transport = &f.transport;
                scope.spawn(move || transport.renegotiate_sound(sdp).unwrap());
            }
        });
        let (starts, stops) = microphone.counts();
        let wanted = f.link.stats.lock().audio_enabled;
        assert_eq!(starts > stops, wanted, "round {round}");
    }
}

/// Hands every message to the system's autorelease pool, as AppKit calls do.
#[derive(Default)]
struct Litterer(Mutex<Vec<ThreadSafe<Weak<NSObject>>>>);

impl TransportEvents for Litterer {
    fn connected(&self) {}
    fn disconnected(&self) {}
    fn keyframe_requested(&self) {}

    fn message(&self, _data: &[u8]) {
        let object = NSObject::new();
        // SAFETY: weak references may be read and dropped on any thread.
        let weak = unsafe { ThreadSafe::new(Weak::from_retained(&object)) };
        self.0.lock().push(weak);
        let _ = Retained::autorelease_ptr(object);
    }
}

#[test]
fn a_long_session_does_not_pile_up_system_objects() {
    let links = FakeLinks::default();
    let transport = Transport::new(&links.factory(), None, Arc::default()).unwrap();
    let listener = Arc::<Litterer>::default();
    let events: Arc<dyn TransportEvents> = listener.clone();
    transport.set_events(Arc::downgrade(&events));
    for _ in 0..3 {
        links.last().events.on_datachannel_message(b"x");
    }
    eventually("all delivered", || transport.pending.lock().messages == 0);
    let left = listener
        .0
        .lock()
        .iter()
        .filter(|o| o.load().is_some())
        .count();
    transport.close();
    assert_eq!(left, 0);
}
