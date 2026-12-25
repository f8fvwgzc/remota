//! One peer connection with its encoders: negotiation, sound, the data channel and noticing when
//! the viewer is gone.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;
use objc2_core_media::kCMVideoCodecType_HEVC;
use objc2_video_toolbox::VTIsHardwareDecodeSupported;
use parking_lot::Mutex;
use remota_core::clock::now_ns;
use remota_core::pacer::TransferPacer;
use remota_core::traits::OfferRequest;
use remota_core::{PlatformError, Result};
use remota_rtc::{Events, Stats, VideoCodec};
use serde_json::{Value, json};

use super::capture::session_closed;
use super::limits::{CaptureLimits, Profile, h264_profile_and_limits, hevc_limits};
use super::link::{LinkFactory, MIN_BITRATE_BPS, RtcLink};
use super::opus::{FRAMES_PER_PACKET, OpusEncoder};
use super::sound::SoundSource;
use super::video::{NegotiatedVideo, VideoPipeline};

const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_MESSAGES: usize = 256;
const LIVENESS_POLL: Duration = Duration::from_secs(1);
const INACTIVITY_TIMEOUT_NS: u64 = 7_500_000_000;
const HANDSHAKE_TIMEOUT_NS: u64 = 15_000_000_000;
/// Silence longer than this moves the sound's timestamps ahead instead of delaying later sound.
const MAX_SOUND_GAP_NS: u64 = 100_000_000;
const DEFAULT_MAX_MBPS: i64 = 25;

/// What a session hears from its transport.
pub(super) trait TransportEvents: Send + Sync {
    // On the session's own thread, one at a time:
    fn connected(&self);
    fn disconnected(&self);
    fn message(&self, data: &[u8]);
    // On an engine or encoder thread, which must not be held up:
    fn keyframe_requested(&self);
}

/// Work for the session's thread.
enum Signal {
    Connected,
    Negotiated,
    Disconnected,
    ChannelOpen { cost: usize },
    Message(Vec<u8>),
    Closed,
}

#[derive(Default)]
struct Phase {
    negotiated: bool,
    connected: bool,
    /// Connected before the answer was finished; the session hears about it afterwards.
    connected_early: bool,
    host_ips: Vec<String>,
}

#[derive(Default)]
struct Pending {
    messages: usize,
    bytes: usize,
}

#[derive(Default)]
struct SoundState {
    encoder: Option<OpusEncoder>,
    rtp_timestamp: u32,
    last_packet_ns: u64,
}

pub(super) struct Transport {
    this: Weak<Self>,
    link: Arc<dyn RtcLink>,
    pub video: Arc<VideoPipeline>,
    pacer: Arc<TransferPacer>,
    closed: AtomicBool,
    phase: Mutex<Phase>,
    /// Held while the viewer changes something that takes several steps, so that two requests at
    /// once cannot leave half of each behind.
    changing: Mutex<()>,
    pending: Mutex<Pending>,
    last_inbound_ns: AtomicU64,
    sound: Mutex<SoundState>,
    sound_source: Option<SoundSource>,
    /// Keeps the system's sound coming. Dropping it stops the capture.
    sound_capture: Mutex<Option<Box<dyn Send>>>,
    signals: Sender<Signal>,
    events: OnceLock<Weak<dyn TransportEvents>>,
}

/// Passes the engine's events on without keeping the transport alive.
#[derive(Default)]
struct EventBridge(OnceLock<Weak<Transport>>);

impl EventBridge {
    fn with(&self, action: impl FnOnce(&Transport)) {
        if let Some(transport) = self.0.get().and_then(Weak::upgrade)
            && !transport.is_closed()
        {
            action(&transport);
        }
    }
}

impl Events for EventBridge {
    fn on_connected(&self) {
        self.with(|transport| transport.signal(Signal::Connected));
    }

    fn on_disconnected(&self) {
        self.with(|transport| transport.signal(Signal::Disconnected));
    }

    fn on_request_keyframe(&self) {
        self.with(|transport| {
            if transport.video.keyframe_requested(now_ns())
                && let Some(events) = transport.events()
            {
                events.keyframe_requested();
            }
        });
    }

    fn on_target_bitrate(&self, bitrate_bps: u32) {
        self.with(|transport| {
            transport.video.set_rtt_ms(transport.link.stats().rtt_ms);
            transport.video.set_target_bitrate(bitrate_bps.into());
        });
    }

    fn on_datachannel_open(&self, label: &str) {
        self.with(|transport| {
            if transport.reserve(label.len()) {
                transport.signal(Signal::ChannelOpen { cost: label.len() });
            }
        });
    }

    fn on_datachannel_message(&self, data: &[u8]) {
        self.with(|transport| {
            if transport.reserve(data.len()) {
                transport.signal(Signal::Message(data.to_vec()));
            }
        });
    }
}

pub(super) fn hevc_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    // SAFETY: a plain query.
    *SUPPORTED.get_or_init(|| unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC) })
}

/// The viewer's choice, where "auto" follows what the viewer decodes best.
fn wants_hevc(offer: &OfferRequest) -> bool {
    let is_hevc = |codec: &str| matches!(codec, "H265" | "HEVC");
    let normalized = |codec: &Option<String>, default: &str| {
        codec.as_deref().unwrap_or(default).trim().to_uppercase()
    };
    let requested = normalized(&offer.codec, "auto");
    let preferred = normalized(&offer.preferred_codec, "H264");
    (is_hevc(&requested) || requested == "AUTO" && is_hevc(&preferred)) && hevc_supported()
}

fn bitrate_cap_bps(max_mbps: Option<i64>) -> i64 {
    max_mbps.unwrap_or(DEFAULT_MAX_MBPS).clamp(1, 50) * 1_000_000
}

fn negotiated_video(stats: &Stats, offer: &OfferRequest) -> (NegotiatedVideo, CaptureLimits) {
    let codec = stats.negotiated_codec;
    let ((profile, limits), encoder_name) = match codec {
        VideoCodec::H265 => (
            (
                Profile::hevc_main(),
                hevc_limits(&stats.negotiated_fmtp, offer.hevc_level),
            ),
            "VideoToolbox HEVC",
        ),
        VideoCodec::H264 => (
            h264_profile_and_limits(&stats.negotiated_profile_level_id),
            "VideoToolbox Low Latency",
        ),
    };
    let (fps, cap_bps) = (offer.fps.into(), bitrate_cap_bps(offer.max_bitrate_mbps));
    (
        NegotiatedVideo {
            codec,
            profile,
            encoder_name,
            fps,
            cap_bps,
        },
        limits,
    )
}

impl Transport {
    pub(super) fn new(
        create_link: &LinkFactory,
        sound_source: Option<SoundSource>,
        pacer: Arc<TransferPacer>,
    ) -> Result<Arc<Self>> {
        let bridge = Arc::new(EventBridge::default());
        let link = create_link(bridge.clone()).map_err(|error| {
            log::error!("WebRTC engine: {error}");
            PlatformError::internal("Failed to initialize RemotaRTC engine.")
        })?;
        let (signals, inbox) = mpsc::channel();
        let transport = Arc::new_cyclic(|this| Self {
            this: this.clone(),
            video: VideoPipeline::new(link.clone(), pacer.clone()),
            link,
            pacer,
            closed: AtomicBool::new(false),
            phase: Mutex::default(),
            changing: Mutex::default(),
            pending: Mutex::default(),
            last_inbound_ns: AtomicU64::new(0),
            sound: Mutex::default(),
            sound_source,
            sound_capture: Mutex::default(),
            signals,
            events: OnceLock::new(),
        });
        // Nobody else has the bridge yet, so this is its first and only transport.
        let _ = bridge.0.set(Arc::downgrade(&transport));
        transport.pacer.session_started();
        let weak = Arc::downgrade(&transport);
        std::thread::Builder::new()
            .name("remota-session".into())
            .spawn(move || run(&weak, &inbox))
            .inspect_err(|_| transport.close())?;
        Ok(transport)
    }

    pub(super) fn set_events(&self, events: Weak<dyn TransportEvents>) {
        // Set once, by the session that owns the transport.
        let _ = self.events.set(events);
    }

    fn events(&self) -> Option<Arc<dyn TransportEvents>> {
        self.events.get()?.upgrade()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn signal(&self, signal: Signal) {
        // The thread is gone only once the transport is closed.
        let _ = self.signals.send(signal);
    }

    fn note_inbound(&self) {
        self.last_inbound_ns.fetch_max(now_ns(), Ordering::Relaxed);
    }

    /// Bounds what a flooding viewer can make us queue.
    fn reserve(&self, bytes: usize) -> bool {
        let mut pending = self.pending.lock();
        let cost = bytes.max(1);
        if pending.messages + 1 > MAX_PENDING_MESSAGES || pending.bytes + cost > MAX_PENDING_BYTES {
            log::warn!("Dropping a data channel message ({bytes} bytes): too many are waiting");
            return false;
        }
        pending.messages += 1;
        pending.bytes += cost;
        true
    }

    fn release(&self, bytes: usize) {
        let mut pending = self.pending.lock();
        pending.messages = pending.messages.saturating_sub(1);
        pending.bytes = pending.bytes.saturating_sub(bytes.max(1));
    }

    // -----------------------------------------------------------------------------------------
    // Negotiation

    /// Answers the viewer's offer. `on_negotiated` runs once the codec is known, before the
    /// session can hear that the viewer connected.
    pub(super) fn negotiate(
        &self,
        offer: &OfferRequest,
        on_negotiated: impl FnOnce(CaptureLimits),
    ) -> Result<String> {
        if self.is_closed() {
            return Err(session_closed());
        }
        if offer.host_ips.is_empty() {
            return Err(PlatformError::internal(
                "No host IP available for RemotaRTC negotiation.",
            ));
        }
        self.link
            .set_preferred_codec(if wants_hevc(offer) { "H265" } else { "H264" });
        self.link.set_tailscale_only(!offer.direct);
        self.link.set_bitrate_limits(
            MIN_BITRATE_BPS,
            bitrate_cap_bps(offer.max_bitrate_mbps) as u32,
        );
        let answer = self
            .link
            .handle_offer(&offer.sdp, &offer.host_ips)
            .map_err(|error| {
                PlatformError::internal(format!(
                    "RemotaRTC failed to negotiate SDP offer ({error})."
                ))
            })?;
        let stats = self.link.stats();
        let (video, limits) = negotiated_video(&stats, offer);
        self.video.configure(&video);
        on_negotiated(limits);
        if self.is_closed() {
            return Err(session_closed());
        }
        if stats.audio_enabled {
            self.enable_sound();
        }
        {
            let mut phase = self.phase.lock();
            phase.host_ips.clone_from(&offer.host_ips);
            phase.negotiated = true;
        }
        self.signal(Signal::Negotiated);
        Ok(answer)
    }

    /// Answers a later offer that turns sound on or off. `None` when the session is gone.
    pub(super) fn renegotiate_sound(&self, sdp: &str) -> Result<Option<String>> {
        let host_ips = {
            let phase = self.phase.lock();
            if self.is_closed() || !phase.negotiated || phase.host_ips.is_empty() {
                return Ok(None);
            }
            phase.host_ips.clone()
        };
        let _turn = self.changing.lock();
        let answer = self
            .link
            .renegotiate_offer(sdp, &host_ips)
            .map_err(|error| {
                PlatformError::internal(format!(
                    "RemotaRTC failed to renegotiate audio offer ({error})."
                ))
            })?;
        if self.link.stats().audio_enabled {
            self.enable_sound();
        } else {
            self.disable_sound();
        }
        Ok(Some(answer))
    }

    /// False when the session is gone.
    pub(super) fn update(
        &self,
        max_mbps: Option<i64>,
        update_bitrate: bool,
        fps: Option<i64>,
    ) -> bool {
        if self.is_closed() || !self.phase.lock().negotiated {
            return false;
        }
        if let Some(fps) = fps.filter(|fps| *fps > 0) {
            self.video.set_fps(fps);
        }
        if update_bitrate {
            let cap_bps = bitrate_cap_bps(max_mbps);
            let _turn = self.changing.lock();
            self.video.set_bitrate_cap(cap_bps);
            self.link
                .set_bitrate_limits(MIN_BITRATE_BPS, cap_bps as u32);
        }
        true
    }

    // -----------------------------------------------------------------------------------------
    // Data channel and statistics

    pub(super) fn send_text(&self, text: &str) {
        if !self.is_closed()
            && let Err(error) = self.link.send_text(text)
        {
            log::debug!("Data channel: {error}");
        }
    }

    pub(super) fn send_binary(&self, data: &[u8]) {
        if !self.is_closed()
            && let Err(error) = self.link.send_binary(data)
        {
            log::debug!("Data channel: {error}");
        }
    }

    /// This session's part of `GET /api/status`.
    pub(super) fn summary(&self) -> Value {
        if self.is_closed() {
            return json!({ "connectionState": "closed", "iceState": "closed" });
        }
        let stats = self.link.stats();
        self.video.set_rtt_ms(stats.rtt_ms);
        let video = self.video.snapshot();
        let mut summary = json!({
            "connectionState": if stats.connected { "connected" } else { "connecting" },
            "iceState": if stats.ice_connected { "connected" } else { "checking" },
            "encoder": video.encoder_name,
            "framesEncoded": video.frames_encoded,
            "fps": video.fps,
        });
        for (key, size) in [("width", video.width), ("height", video.height)] {
            if size > 0 {
                summary[key] = size.into();
            }
        }
        summary
    }

    pub(super) fn stats(&self) -> Value {
        if self.is_closed() {
            return json!({});
        }
        self.video.set_rtt_ms(self.link.stats().rtt_ms);
        let video = self.video.snapshot();
        json!({
            "encoderImplementation": video.encoder_name,
            "powerEfficientEncoder": true,
            "framesPerSecond": video.fps,
            "frameWidth": video.width,
            "frameHeight": video.height,
            "framesEncoded": video.frames_encoded,
            "totalEncodeTime": video.total_encode_seconds,
            "avgEncodeMs": video.avg_encode_ms,
            "qualityLimitationReason": "none",
        })
    }

    // -----------------------------------------------------------------------------------------
    // Sound

    fn enable_sound(&self) {
        {
            let mut sound = self.sound.lock();
            if sound.encoder.is_none() {
                sound.skip_silence(now_ns(), 0);
                sound.encoder = OpusEncoder::new();
            }
        }
        let Some(source) = &self.sound_source else {
            return;
        };
        let mut capture = self.sound_capture.lock();
        if capture.is_none() && !self.is_closed() {
            let transport = self.this.clone();
            *capture = Some(source(Arc::new(move |samples| {
                if let Some(transport) = transport.upgrade() {
                    transport.push_sound(samples);
                }
            })));
        }
    }

    fn disable_sound(&self) {
        let capture = self.sound_capture.lock().take();
        drop(capture);
        self.sound.lock().encoder = None;
    }

    pub(super) fn push_sound(&self, samples: &[i16]) {
        let mut sound = self.sound.lock();
        if self.is_closed() {
            return;
        }
        let now = now_ns();
        let Some(mut encoder) = sound.encoder.take() else {
            return;
        };
        sound.skip_silence(now, MAX_SOUND_GAP_NS);
        encoder.push(samples, |packet| {
            let timestamp = sound.rtp_timestamp;
            sound.rtp_timestamp = timestamp.wrapping_add(FRAMES_PER_PACKET as u32);
            sound.last_packet_ns = now;
            if let Err(error) = self.link.send_audio(packet, timestamp) {
                log::trace!("Sound packet: {error}");
            }
        });
        sound.encoder = Some(encoder);
    }

    // -----------------------------------------------------------------------------------------

    /// Ends the connection. Never call it from an engine or encoder callback.
    pub(super) fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.pacer.session_ended();
        *self.phase.lock() = Phase::default();
        self.disable_sound();
        self.video.close();
        self.link.close();
        self.signal(Signal::Closed);
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.close();
    }
}

impl SoundState {
    /// Moves the timestamps over a gap longer than `tolerated_ns`.
    fn skip_silence(&mut self, now: u64, tolerated_ns: u64) {
        let gap = now.saturating_sub(self.last_packet_ns);
        if self.last_packet_ns != 0 && gap > tolerated_ns {
            self.rtp_timestamp = self.rtp_timestamp.wrapping_add(samples_in(gap));
            self.last_packet_ns = now;
        }
    }
}

fn samples_in(ns: u64) -> u32 {
    (ns / 1_000_000 * 48 + ns % 1_000_000 * 48 / 1_000_000) as u32
}

// ---------------------------------------------------------------------------------------------
// The session's thread

fn run(transport: &Weak<Transport>, inbox: &Receiver<Signal>) {
    // The viewer's input passes through here.
    // SAFETY: only affects the calling thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
    };
    let mut liveness: Option<Liveness> = None;
    loop {
        let signal = match &liveness {
            None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(liveness) => {
                inbox.recv_timeout(liveness.next_poll.saturating_duration_since(Instant::now()))
            }
        };
        // The thread lives as long as the session. Without a pool of its own for each signal, it
        // would keep everything the system autoreleases until then.
        let goes_on = autoreleasepool(|_| {
            let transport = transport.upgrade();
            transport
                .filter(|transport| !transport.is_closed())
                .is_some_and(|transport| transport.receive(signal, &mut liveness))
        });
        if !goes_on {
            return;
        }
    }
}

impl Transport {
    /// Returns false when no more signals will come.
    fn receive(
        &self,
        signal: std::result::Result<Signal, RecvTimeoutError>,
        liveness: &mut Option<Liveness>,
    ) -> bool {
        let events = self.events();
        let lost = match signal {
            Ok(signal) => self.handle(signal, events.as_deref(), liveness),
            Err(RecvTimeoutError::Timeout) => liveness
                .as_mut()
                .is_some_and(|liveness| liveness.poll(self)),
            Err(RecvTimeoutError::Disconnected) => return false,
        };
        if lost {
            *liveness = None;
            self.lost(events.as_deref());
        }
        true
    }

    /// Returns true when the viewer is gone.
    fn handle(
        &self,
        signal: Signal,
        events: Option<&dyn TransportEvents>,
        liveness: &mut Option<Liveness>,
    ) -> bool {
        match signal {
            Signal::Connected => {
                self.note_inbound();
                self.video.arm_keyframe();
                let ready = {
                    let mut phase = self.phase.lock();
                    phase.connected = true;
                    phase.connected_early = !phase.negotiated;
                    phase.negotiated
                };
                if let Some(events) = events.filter(|_| ready) {
                    events.connected();
                }
            }
            Signal::Negotiated => {
                self.note_inbound();
                *liveness = Some(Liveness::new(now_ns()));
                let was_early = std::mem::take(&mut self.phase.lock().connected_early);
                if let Some(events) = events.filter(|_| was_early) {
                    events.connected();
                }
            }
            Signal::ChannelOpen { cost } => {
                self.note_inbound();
                self.release(cost);
            }
            Signal::Message(data) => {
                self.note_inbound();
                if let Some(events) = events {
                    events.message(&data);
                }
                self.release(data.len());
            }
            Signal::Disconnected => return true,
            Signal::Closed => {}
        }
        false
    }

    fn lost(&self, events: Option<&dyn TransportEvents>) {
        {
            let mut phase = self.phase.lock();
            phase.connected = false;
            phase.connected_early = false;
        }
        if let Some(events) = events {
            events.disconnected();
        }
    }
}

/// Notices a viewer that vanished without saying goodbye.
struct Liveness {
    next_poll: Instant,
    started_ns: u64,
    receiver_reports: u64,
    feedback: u64,
    /// Some viewers never send RTCP; their silence means nothing.
    peer_reports: bool,
}

impl Liveness {
    fn new(now: u64) -> Self {
        Self {
            next_poll: Instant::now() + LIVENESS_POLL,
            started_ns: now,
            receiver_reports: 0,
            feedback: 0,
            peer_reports: false,
        }
    }

    fn poll(&mut self, transport: &Transport) -> bool {
        self.next_poll = Instant::now() + LIVENESS_POLL;
        let stats = transport.link.stats();
        let connected = transport.phase.lock().connected;
        if stats.connected && self.heard_from_peer(&stats) {
            transport.note_inbound();
            return false;
        }
        self.is_lost(
            &stats,
            connected,
            transport.last_inbound_ns.load(Ordering::Relaxed),
            now_ns(),
        )
    }

    fn heard_from_peer(&mut self, stats: &Stats) -> bool {
        let feedback = stats
            .pli_count
            .wrapping_add(stats.fir_count)
            .wrapping_add(stats.nack_count);
        if stats.rtcp_rr_received == self.receiver_reports && feedback == self.feedback {
            return false;
        }
        self.peer_reports |= stats.rtcp_rr_received > 0;
        self.receiver_reports = stats.rtcp_rr_received;
        self.feedback = feedback;
        true
    }

    fn is_lost(&self, stats: &Stats, connected: bool, last_inbound_ns: u64, now: u64) -> bool {
        if !stats.connected {
            return !connected && now.saturating_sub(self.started_ns) >= HANDSHAKE_TIMEOUT_NS;
        }
        self.peer_reports && now.saturating_sub(last_inbound_ns) >= INACTIVITY_TIMEOUT_NS
    }
}

#[cfg(test)]
mod tests;
