//! Stand-ins for the network, the screen and the viewer's input, shared by the media tests.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use remota_core::traits::{DisplayId, OfferRequest};
use remota_core::{PlatformError, Result};
use remota_rtc::{Events, RtcError, Stats, VideoCodec, VideoFrame};

use super::InputSession;
use super::capture::{
    CaptureStream, Screen, ScreenSource, StreamConfig, StreamEvent, StreamEvents,
};
use super::link::{LinkFactory, RtcLink};
use super::pattern::Painter;
use super::shared::Image;

/// Waits for something that happens on another thread.
pub(super) fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn picture() -> Image {
    Painter::new((64, 64)).unwrap().paint(0).unwrap()
}

pub(super) fn offer() -> OfferRequest {
    OfferRequest {
        sdp: "offer".into(),
        display: 1,
        fps: 60,
        host_ips: vec!["127.0.0.1".into()],
        direct: true,
        owner_client_ip: Some("203.0.113.5".into()),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(super) struct SentFrame {
    pub codec: VideoCodec,
    pub data: Vec<u8>,
    pub rtp_timestamp: u32,
    pub is_keyframe: bool,
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

pub(super) struct FakeLink {
    pub events: Arc<dyn Events>,
    pub stats: Mutex<Stats>,
    /// Everything but media, in order.
    pub calls: Mutex<Vec<String>>,
    pub frames: Mutex<Vec<SentFrame>>,
    /// Length and timestamp of each packet.
    pub sound: Mutex<Vec<(usize, u32)>>,
    /// Pretend the viewer is not there yet.
    pub refuses_frames: AtomicBool,
    pub offer_error: Mutex<Option<String>>,
}

impl FakeLink {
    pub(super) fn new(events: Arc<dyn Events>) -> Arc<Self> {
        let stats = Stats {
            negotiated_profile_level_id: "640033".into(),
            ..Default::default()
        };
        Arc::new(Self {
            events,
            stats: Mutex::new(stats),
            calls: Mutex::default(),
            frames: Mutex::default(),
            sound: Mutex::default(),
            refuses_frames: AtomicBool::new(false),
            offer_error: Mutex::default(),
        })
    }

    /// A link nobody listens to.
    pub(super) fn silent() -> Arc<Self> {
        Self::new(Arc::new(NoEvents))
    }

    pub(super) fn connect(&self) {
        {
            let mut stats = self.stats.lock();
            (stats.connected, stats.ice_connected) = (true, true);
        }
        self.events.on_connected();
    }

    pub(super) fn called(&self, call: &str) -> bool {
        self.calls.lock().iter().any(|made| made == call)
    }

    fn call(&self, call: String) {
        self.calls.lock().push(call);
    }

    fn answer(&self, call: &str, sdp: &str) -> remota_rtc::Result<String> {
        self.call(format!("{call} {sdp}"));
        match self.offer_error.lock().clone() {
            Some(error) => Err(RtcError(error)),
            None => Ok(format!("answer to {sdp}")),
        }
    }
}

impl RtcLink for FakeLink {
    fn set_preferred_codec(&self, codec: &str) {
        self.call(format!("codec {codec}"));
        let hevc = codec == "H265";
        self.stats.lock().negotiated_codec = if hevc {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        };
    }

    fn set_tailscale_only(&self, enabled: bool) {
        self.call(format!("tailscale-only {enabled}"));
    }

    fn set_bitrate_limits(&self, min_bps: u32, max_bps: u32) {
        self.call(format!("limits {min_bps} {max_bps}"));
    }

    fn handle_offer(&self, sdp: &str, _host_ips: &[String]) -> remota_rtc::Result<String> {
        self.answer("offer", sdp)
    }

    fn renegotiate_offer(&self, sdp: &str, _host_ips: &[String]) -> remota_rtc::Result<String> {
        match sdp {
            "sound on" => self.stats.lock().audio_enabled = true,
            "sound off" => self.stats.lock().audio_enabled = false,
            _ => {}
        }
        self.answer("renegotiate", sdp)
    }

    fn send_text(&self, text: &str) -> remota_rtc::Result<()> {
        self.call(format!("text {text}"));
        Ok(())
    }

    fn send_binary(&self, data: &[u8]) -> remota_rtc::Result<()> {
        self.call(format!("binary {data:?}"));
        Ok(())
    }

    fn send_audio(&self, opus: &[u8], rtp_timestamp: u32) -> remota_rtc::Result<()> {
        self.sound.lock().push((opus.len(), rtp_timestamp));
        Ok(())
    }

    fn send_video(&self, frame: &VideoFrame<'_>) -> remota_rtc::Result<usize> {
        assert!(frame.is_avcc);
        if self.refuses_frames.load(Ordering::SeqCst) {
            return Ok(0);
        }
        self.frames.lock().push(SentFrame {
            codec: frame.codec,
            data: frame.data.into(),
            rtp_timestamp: frame.rtp_timestamp_90khz,
            is_keyframe: frame.is_keyframe,
            vps: frame.vps.into(),
            sps: frame.sps.into(),
            pps: frame.pps.into(),
        });
        Ok(1)
    }

    fn stats(&self) -> Stats {
        self.stats.lock().clone()
    }

    fn close(&self) {
        self.call("close".into());
    }
}

struct NoEvents;

impl Events for NoEvents {
    fn on_connected(&self) {}
    fn on_disconnected(&self) {}
    fn on_request_keyframe(&self) {}
    fn on_target_bitrate(&self, _bitrate_bps: u32) {}
    fn on_datachannel_open(&self, _label: &str) {}
    fn on_datachannel_message(&self, _data: &[u8]) {}
}

/// Every link made so far.
#[derive(Clone, Default)]
pub(super) struct FakeLinks(pub Arc<Mutex<Vec<Arc<FakeLink>>>>);

impl FakeLinks {
    pub(super) fn factory(&self) -> LinkFactory {
        let links = self.0.clone();
        Box::new(move |events| {
            let link = FakeLink::new(events);
            links.lock().push(link.clone());
            Ok(link)
        })
    }

    pub(super) fn last(&self) -> Arc<FakeLink> {
        self.0.lock().last().unwrap().clone()
    }
}

// ---------------------------------------------------------------------------------------------

/// A display's size and whether it shows wide colours.
type FakeDisplay = ((i64, i64), bool);

#[derive(Default)]
pub(super) struct FakeScreens {
    pub displays: Mutex<HashMap<DisplayId, FakeDisplay>>,
    pub streams: Mutex<Vec<Arc<FakeStream>>>,
    pub starts_to_fail: AtomicUsize,
}

impl FakeScreens {
    pub(super) fn new() -> Arc<Self> {
        let screens = Self::default();
        *screens.displays.lock() =
            HashMap::from([(1, ((1920, 1080), false)), (2, ((2560, 1440), true))]);
        Arc::new(screens)
    }

    pub(super) fn stream(&self) -> Arc<FakeStream> {
        self.streams.lock().last().unwrap().clone()
    }

    pub(super) fn stream_count(&self) -> usize {
        self.streams.lock().len()
    }
}

impl ScreenSource for FakeScreens {
    fn find(&self, display: DisplayId) -> Result<Option<Screen>> {
        let found = self.displays.lock().get(&display).copied();
        Ok(found.map(|(pixel_size, wide_gamut)| Screen {
            pixel_size,
            wide_gamut,
            filter: None,
        }))
    }

    fn open(
        &self,
        screen: &Screen,
        config: &StreamConfig,
        events: StreamEvents,
    ) -> Result<Arc<dyn CaptureStream>> {
        let failing = |left: usize| left.checked_sub(1);
        let stream = Arc::new(FakeStream {
            events,
            log: Mutex::new(vec![format!(
                "open {} {}",
                screen.pixel_size.0,
                describe(config)
            )]),
            start_fails: self
                .starts_to_fail
                .try_update(Ordering::SeqCst, Ordering::SeqCst, failing)
                .is_ok(),
            config_fails: AtomicBool::new(false),
            screen_fails: AtomicBool::new(false),
        });
        self.streams.lock().push(stream.clone());
        Ok(stream)
    }
}

fn describe(config: &StreamConfig) -> String {
    let StreamConfig {
        size: (width, height),
        fps,
        show_cursor,
        wide_gamut,
    } = config;
    format!("{width}x{height}@{fps} cursor={show_cursor} wide={wide_gamut}")
}

pub(super) struct FakeStream {
    pub events: StreamEvents,
    pub log: Mutex<Vec<String>>,
    start_fails: bool,
    pub config_fails: AtomicBool,
    pub screen_fails: AtomicBool,
}

impl FakeStream {
    pub(super) fn send(&self, event: StreamEvent) {
        self.events.queue.exec_sync(|| self.events.deliver(event));
    }

    pub(super) fn send_picture(&self, timestamp_ms: i64) {
        self.send(StreamEvent::Picture {
            image: picture(),
            timestamp_ns: timestamp_ms * 1_000_000,
        });
    }

    pub(super) fn did(&self, what: &str) -> bool {
        self.log.lock().iter().any(|done| done == what)
    }

    fn try_to(&self, what: String, fails: bool) -> Result<()> {
        self.log.lock().push(if fails {
            format!("failed {what}")
        } else {
            what.clone()
        });
        if fails {
            Err(PlatformError::internal(format!("could not {what}")))
        } else {
            Ok(())
        }
    }
}

impl CaptureStream for FakeStream {
    fn start(&self) -> Result<()> {
        self.try_to("start".into(), self.start_fails)
    }

    fn stop(&self) {
        self.log.lock().push("stop".into());
    }

    fn detach(&self) {
        self.log.lock().push("detach".into());
    }

    fn set_config(&self, config: &StreamConfig) -> Result<()> {
        self.try_to(
            format!("config {}", describe(config)),
            self.config_fails.load(Ordering::SeqCst),
        )
    }

    fn set_screen(&self, screen: &Screen) -> Result<()> {
        self.try_to(
            format!("screen {}", screen.pixel_size.0),
            self.screen_fails.load(Ordering::SeqCst),
        )
    }
}

// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub(super) struct FakeInput(pub Mutex<Vec<String>>);

impl FakeInput {
    pub(super) fn did(&self, what: &str) -> bool {
        self.0.lock().iter().any(|done| done == what)
    }
}

impl InputSession for FakeInput {
    fn handle(&self, data: &[u8]) {
        self.0.lock().push(format!("handle {data:?}"));
    }

    fn set_display(&self, id: DisplayId) {
        self.0.lock().push(format!("display {id}"));
    }

    fn release_held(&self) {
        self.0.lock().push("release".into());
    }
}
