//! Feeds pictures to the encoder and its output to the peer connection, and decides how fast,
//! how sharp and when to start over with a keyframe.

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use objc2_core_foundation::{CFBoolean, CFRetained};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMSampleAttachmentKey_NotSync,
    kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, kCVImageBufferColorPrimaries_P3_D65,
    kCVImageBufferColorPrimariesKey,
};
use objc2_video_toolbox::VTEncodeInfoFlags;
use parking_lot::Mutex;
use remota_core::clock::now_ns;
use remota_core::pacer::{self, TransferPacer};
use remota_rtc::{VideoCodec, VideoFrame};

use super::encoder::{
    BitrateMode, Encoder, EncoderOutput, EncoderSettings, FrameTiming, PictureFormat,
};
use super::limits::Profile;
use super::link::{MAX_BITRATE_BPS, MIN_BITRATE_BPS, RtcLink};
use super::shared::{Image, sample_attachment};

pub(super) const INITIAL_BITRATE_BPS: i64 = 4_000_000;
const MS: u64 = 1_000_000;
const MIN_KEYFRAME_REQUEST_INTERVAL_NS: u64 = 150 * MS;
const MAX_KEYFRAME_REQUEST_INTERVAL_MS: u64 = 400;
const HEVC_MAX_PTS_STEP_NS: i64 = 500_000_000;
const STILL_MAX_FRAME_NS: i64 = 250_000_000;

/// Where captured pictures go.
pub(super) trait PictureSink: Send + Sync {
    fn push(&self, image: &Image, timestamp_ns: i64, force_keyframe: bool);
    /// Says that the picture stopped moving and is only being sharpened.
    fn set_still(&self, still: bool);
}

struct RateState {
    pending_keyframe: bool,
    keyframe_drops: u32,
    last_keyframe_request_ns: u64,
    rtt_ms: f64,
    target_bps: i64,
    cap_bps: i64,
    pending_bps: Option<i64>,
}

struct EncodeState {
    closed: bool,
    encoder: Option<Arc<Encoder>>,
    codec: VideoCodec,
    profile: Profile,
    target_fps: i64,
    applied_fps: i64,
    still: bool,
    applied_still: bool,
    last_input_ns: i64,
    last_pts_ns: i64,
}

#[derive(Debug, Clone, Default)]
struct VideoStats {
    width: i64,
    height: i64,
    frames_encoded: u64,
    total_encode_ns: u64,
    first_frame_ns: u64,
    last_frame_ns: u64,
    encoder_name: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct VideoSnapshot {
    pub width: i64,
    pub height: i64,
    pub frames_encoded: u64,
    pub fps: f64,
    pub total_encode_seconds: f64,
    pub avg_encode_ms: f64,
    pub encoder_name: &'static str,
}

impl VideoStats {
    fn snapshot(&self) -> VideoSnapshot {
        let elapsed = self.last_frame_ns.saturating_sub(self.first_frame_ns) as f64 / 1e9;
        let frames = self.frames_encoded as f64;
        VideoSnapshot {
            width: self.width,
            height: self.height,
            frames_encoded: self.frames_encoded,
            fps: if elapsed > 0.05 {
                frames / elapsed
            } else {
                0.0
            },
            total_encode_seconds: self.total_encode_ns as f64 / 1e9,
            avg_encode_ms: if frames > 0.0 {
                self.total_encode_ns as f64 / 1e6 / frames
            } else {
                0.0
            },
            encoder_name: self.encoder_name,
        }
    }
}

pub(super) struct NegotiatedVideo {
    pub codec: VideoCodec,
    pub profile: Profile,
    pub encoder_name: &'static str,
    pub fps: i64,
    pub cap_bps: i64,
}

struct FramePlan {
    encoder: Arc<Encoder>,
    keyframe: bool,
    still: bool,
    timing: FrameTiming,
    expected_fps: Option<i64>,
}

/// What travels with a picture through the encoder.
struct InFlight {
    keyframe: bool,
    started_ns: u64,
    rtp_timestamp: u32,
}

pub(super) struct VideoPipeline {
    this: Weak<Self>,
    link: Arc<dyn RtcLink>,
    pacer: Arc<TransferPacer>,
    closed: AtomicBool,
    // Lock order: `encode`, then `rate`, then `stats`.
    encode: Mutex<EncodeState>,
    rate: Mutex<RateState>,
    stats: Mutex<VideoStats>,
    /// Joins scattered encoder output; its lock also keeps frames in order.
    scratch: Mutex<Vec<u8>>,
    on_frame_dropped: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl VideoPipeline {
    pub(super) fn new(link: Arc<dyn RtcLink>, pacer: Arc<TransferPacer>) -> Arc<Self> {
        let encode = EncodeState {
            closed: false,
            encoder: None,
            codec: VideoCodec::H264,
            profile: super::limits::h264_profile_and_limits("").0,
            target_fps: 30,
            applied_fps: 30,
            still: false,
            applied_still: false,
            last_input_ns: 0,
            last_pts_ns: 0,
        };
        let rate = RateState {
            pending_keyframe: false,
            keyframe_drops: 0,
            last_keyframe_request_ns: 0,
            rtt_ms: 0.0,
            target_bps: INITIAL_BITRATE_BPS,
            cap_bps: MAX_BITRATE_BPS.into(),
            pending_bps: None,
        };
        let stats = VideoStats {
            encoder_name: "VideoToolbox Low Latency",
            ..Default::default()
        };
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            link,
            pacer,
            closed: AtomicBool::new(false),
            encode: Mutex::new(encode),
            rate: Mutex::new(rate),
            stats: Mutex::new(stats),
            scratch: Mutex::default(),
            on_frame_dropped: OnceLock::new(),
        })
    }

    /// `callback` runs on an encoder thread, possibly from inside [`PictureSink::push`].
    pub(super) fn on_frame_dropped(&self, callback: impl Fn() + Send + Sync + 'static) {
        // Set once, by the session that owns the pipeline.
        let _ = self.on_frame_dropped.set(Box::new(callback));
    }

    pub(super) fn configure(&self, video: &NegotiatedVideo) {
        {
            let mut rate = self.rate.lock();
            rate.cap_bps = video.cap_bps;
            rate.target_bps = video.cap_bps.min(INITIAL_BITRATE_BPS);
            rate.pending_bps = None;
            rate.pending_keyframe = true;
        }
        {
            let mut encode = self.encode.lock();
            encode.codec = video.codec;
            encode.profile = video.profile;
            encode.target_fps = video.fps.max(1);
        }
        self.stats.lock().encoder_name = video.encoder_name;
    }

    pub(super) fn set_fps(&self, fps: i64) {
        self.encode.lock().target_fps = fps;
    }

    pub(super) fn set_bitrate_cap(&self, cap_bps: i64) {
        let mut rate = self.rate.lock();
        rate.cap_bps = cap_bps;
        if rate.pending_bps.unwrap_or(rate.target_bps) > cap_bps {
            rate.pending_bps = Some(cap_bps);
        }
        rate.target_bps = rate.target_bps.min(cap_bps);
    }

    #[cfg(test)]
    pub(super) fn bitrate_cap_bps(&self) -> i64 {
        self.rate.lock().cap_bps
    }

    /// Takes the congestion controller's estimate of what the network carries.
    pub(super) fn set_target_bitrate(&self, bps: i64) {
        if bps <= 0 {
            return;
        }
        let dropped = {
            let mut rate = self.rate.lock();
            let previous = rate.target_bps.min(rate.cap_bps);
            let target = bps.max(MIN_BITRATE_BPS.into()).min(rate.cap_bps);
            rate.target_bps = target;
            rate.pending_bps = Some(target);
            pacer::bitrate_dropped(previous, target)
        };
        if dropped {
            self.pacer.note_congestion();
        }
    }

    pub(super) fn set_rtt_ms(&self, rtt_ms: f64) {
        if rtt_ms > 0.0 {
            self.rate.lock().rtt_ms = rtt_ms;
        }
    }

    pub(super) fn arm_keyframe(&self) {
        self.rate.lock().pending_keyframe = true;
    }

    /// Records the viewer's request for a keyframe. False when it repeats one that is still on
    /// its way.
    pub(super) fn keyframe_requested(&self, now_ns: u64) -> bool {
        let mut rate = self.rate.lock();
        let round_trip_ms = (rate.rtt_ms.max(0.0) * 1.5) as u64;
        let interval = MIN_KEYFRAME_REQUEST_INTERVAL_NS
            .max(round_trip_ms.min(MAX_KEYFRAME_REQUEST_INTERVAL_MS) * MS);
        let last = rate.last_keyframe_request_ns;
        if last != 0 && now_ns.wrapping_sub(last) < interval {
            return false;
        }
        rate.pending_keyframe = true;
        rate.last_keyframe_request_ns = now_ns;
        true
    }

    pub(super) fn snapshot(&self) -> VideoSnapshot {
        self.stats.lock().snapshot()
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let encoder = {
            let mut encode = self.encode.lock();
            encode.closed = true;
            encode.encoder.take()
        };
        drop(encoder);
    }

    fn notify_frame_dropped(&self) {
        if let Some(callback) = self.on_frame_dropped.get()
            && !self.closed.load(Ordering::SeqCst)
        {
            callback();
        }
    }

    /// Settles everything about the next picture under the lock. The second value is an encoder
    /// that no longer fits, for the caller to drop outside the lock.
    fn plan(
        &self,
        format: PictureFormat,
        timestamp_ns: i64,
        force: bool,
    ) -> (Option<FramePlan>, Option<Arc<Encoder>>) {
        let mut state = self.encode.lock();
        if state.closed {
            return (None, None);
        }
        let retired = self.fit_encoder(&mut state, format);
        let (keyframe, keyframe_dropped, target_bps) = {
            let mut rate = self.rate.lock();
            let keyframe = std::mem::take(&mut rate.pending_keyframe) || force;
            (keyframe, rate.keyframe_drops > 0, rate.target_bps)
        };
        let Some(encoder) = state.encoder.clone() else {
            return (None, retired);
        };

        let holding = state.still && !keyframe;
        let timing = state.next_timing(timestamp_ns, holding);
        let (fps, still) = Cadence {
            fps: state.target_fps.max(1),
            still: state.still,
            keyframe,
            keyframe_dropped,
            target_bps,
            is_4k: format.is_4k(),
        }
        .resolve();
        let expected_fps = (fps != state.applied_fps).then_some(fps);
        if expected_fps.is_some() || still != state.applied_still {
            let mut rate = self.rate.lock();
            rate.pending_bps = rate.pending_bps.or(Some(rate.target_bps));
        }
        state.applied_fps = fps;
        state.applied_still = still;
        (
            Some(FramePlan {
                encoder,
                keyframe,
                still,
                timing,
                expected_fps,
            }),
            retired,
        )
    }

    /// Makes sure the current encoder matches the picture, if one can be created at all.
    fn fit_encoder(&self, state: &mut EncodeState, format: PictureFormat) -> Option<Arc<Encoder>> {
        if state
            .encoder
            .as_ref()
            .is_some_and(|encoder| encoder.format == format)
        {
            return None;
        }
        let retired = state.encoder.take();
        let settings = EncoderSettings {
            codec: state.codec,
            profile: state.profile,
            fps: state.target_fps.max(1),
            target_bps: self.rate.lock().target_bps,
        };
        if let Some(encoder) = Encoder::new(format, &settings) {
            state.encoder = Some(Arc::new(encoder));
            state.last_input_ns = 0;
            state.last_pts_ns = 0;
            state.applied_fps = settings.fps;
            state.applied_still = false;
            let mut stats = self.stats.lock();
            stats.width = format.width.into();
            stats.height = format.height.into();
        }
        retired
    }

    fn apply_rate(&self, plan: &FramePlan) {
        let (pending, cap_bps) = {
            let mut rate = self.rate.lock();
            (rate.pending_bps.take(), rate.cap_bps)
        };
        if let Some(target_bps) = pending {
            let mode = BitrateMode {
                target_bps,
                cap_bps,
                still: plan.still,
                keyframe: plan.keyframe,
            };
            plan.encoder.set_bitrate(&mode);
        }
        if let Some(fps) = plan.expected_fps {
            plan.encoder.set_expected_fps(fps);
        }
    }

    fn handle_output(&self, output: &EncoderOutput, frame: &InFlight) {
        if output.status == 0 && output.flags.contains(VTEncodeInfoFlags::FrameDropped) {
            if frame.keyframe {
                let mut rate = self.rate.lock();
                rate.pending_keyframe = true;
                rate.keyframe_drops += 1;
            }
            self.notify_frame_dropped();
            return;
        }
        // SAFETY: VideoToolbox passes null or a sample that lives until the handler returns.
        match unsafe { output.sample.as_ref() } {
            Some(sample) if output.status == 0 => {
                let encode_ns = now_ns().saturating_sub(frame.started_ns);
                self.send_sample(sample, frame.rtp_timestamp, encode_ns);
            }
            _ => self.arm_keyframe(),
        }
    }

    fn send_sample(&self, sample: &CMSampleBuffer, rtp_timestamp: u32, encode_ns: u64) {
        // SAFETY: plain getters on a live sample.
        let (Some(block), Some(format)) =
            (unsafe { (sample.data_buffer(), sample.format_description()) })
        else {
            return;
        };
        let is_keyframe = is_keyframe(sample);
        // SAFETY: a plain getter on a live format description.
        let is_hevc = unsafe { format.media_sub_type() } == kCMVideoCodecType_HEVC;
        let sets = match is_keyframe {
            true => ParameterSets::read(&format, is_hevc),
            false => ParameterSets::default(),
        };
        let mut scratch = self.scratch.lock();
        let Some(data) = block_bytes(&block, &mut scratch) else {
            return;
        };
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let sent = self.link.send_video(&VideoFrame {
            codec: if is_hevc {
                VideoCodec::H265
            } else {
                VideoCodec::H264
            },
            data,
            is_avcc: true,
            rtp_timestamp_90khz: rtp_timestamp,
            is_keyframe,
            vps: sets.vps,
            sps: sets.sps,
            pps: sets.pps,
        });
        drop(scratch);
        match sent {
            // Not connected yet: the viewer has to start with a keyframe once it is.
            Ok(0) => self.arm_keyframe(),
            Ok(_) => self.count_frame(is_keyframe, encode_ns),
            Err(_) => {}
        }
    }

    fn count_frame(&self, is_keyframe: bool, encode_ns: u64) {
        if is_keyframe {
            self.rate.lock().keyframe_drops = 0;
        }
        let now = now_ns();
        let mut stats = self.stats.lock();
        if stats.first_frame_ns == 0 {
            stats.first_frame_ns = now;
        }
        stats.last_frame_ns = now;
        stats.total_encode_ns += encode_ns;
        stats.frames_encoded += 1;
    }
}

impl PictureSink for VideoPipeline {
    fn push(&self, image: &Image, timestamp_ns: i64, force_keyframe: bool) {
        let size = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
        let (Ok(width @ 1..), Ok(height @ 1..)) = (i32::try_from(size.0), i32::try_from(size.1))
        else {
            return;
        };
        let format = PictureFormat {
            width,
            height,
            wide_gamut: is_wide_gamut(image),
        };
        let (plan, retired) = self.plan(format, timestamp_ns, force_keyframe);
        drop(retired);
        let Some(plan) = plan else { return };
        self.apply_rate(&plan);
        let frame = InFlight {
            keyframe: plan.keyframe,
            started_ns: now_ns(),
            rtp_timestamp: rtp_timestamp_90khz(timestamp_ns),
        };
        let pipeline = self.this.clone();
        let accepted = plan
            .encoder
            .encode(image, &plan.timing, plan.keyframe, move |output| {
                if let Some(pipeline) = pipeline.upgrade() {
                    pipeline.handle_output(&output, &frame);
                }
            });
        if !accepted && plan.keyframe {
            self.arm_keyframe();
        }
    }

    fn set_still(&self, still: bool) {
        self.encode.lock().still = still;
    }
}

impl EncodeState {
    fn next_timing(&mut self, timestamp_ns: i64, still: bool) -> FrameTiming {
        let min_ns = 1_000_000_000 / self.target_fps.max(1);
        let max_ns = if still {
            min_ns.max(STILL_MAX_FRAME_NS)
        } else {
            min_ns * 2
        };
        let elapsed = timestamp_ns - self.last_input_ns;
        let duration_ns = match self.last_input_ns > 0 && elapsed > 0 {
            true => elapsed.max(min_ns).min(max_ns),
            false => min_ns,
        };
        let is_hevc = self.codec == VideoCodec::H265;
        let pts_ns = next_pts_ns(
            timestamp_ns,
            self.last_input_ns,
            self.last_pts_ns,
            min_ns,
            is_hevc,
        );
        self.last_pts_ns = pts_ns;
        self.last_input_ns = self.last_input_ns.max(timestamp_ns);
        FrameTiming {
            pts_ns,
            duration_ns,
        }
    }
}

/// HEVC rate control misbehaves after long gaps, so its timestamps advance by a bounded step.
fn next_pts_ns(
    timestamp_ns: i64,
    last_input_ns: i64,
    last_pts_ns: i64,
    min_ns: i64,
    is_hevc: bool,
) -> i64 {
    if !is_hevc || last_pts_ns <= 0 {
        return timestamp_ns;
    }
    let step = match last_input_ns > 0 && timestamp_ns > last_input_ns {
        true => timestamp_ns - last_input_ns,
        false => min_ns,
    };
    last_pts_ns.wrapping_add(step.clamp(1_000_000, HEVC_MAX_PTS_STEP_NS))
}

/// The frame rate to announce to the encoder. A lower rate makes it spend more bits per picture.
struct Cadence {
    fps: i64,
    still: bool,
    keyframe: bool,
    keyframe_dropped: bool,
    target_bps: i64,
    is_4k: bool,
}

impl Cadence {
    fn resolve(&self) -> (i64, bool) {
        if self.keyframe {
            let hard = self.still || self.keyframe_dropped || self.target_bps < 1_500_000;
            let fps = if self.target_bps < 2_000_000 { 6 } else { 12 };
            return if hard {
                (self.fps.min(fps), true)
            } else {
                (self.fps, false)
            };
        }
        if !self.still {
            return (self.fps, false);
        }
        let fps = match (self.is_4k, self.target_bps) {
            (true, ..1_500_000) => 4,
            (true, ..3_000_000) => 5,
            (true, ..6_000_000) => 6,
            (false, ..1_200_000) => 3,
            (false, ..2_000_000) => 5,
            (false, ..4_000_000) => 6,
            _ => self.fps,
        };
        (self.fps.min(fps), true)
    }
}

fn rtp_timestamp_90khz(timestamp_ns: i64) -> u32 {
    if timestamp_ns > 0 {
        ((timestamp_ns as u64).wrapping_mul(90) / 1_000_000) as u32
    } else {
        0
    }
}

fn is_wide_gamut(image: &Image) -> bool {
    // SAFETY: reads an attachment of a live buffer; the constants belong to the linked framework.
    unsafe {
        image
            .attachment(kCVImageBufferColorPrimariesKey, ptr::null_mut())
            .is_some_and(|primaries| *primaries == **kCVImageBufferColorPrimaries_P3_D65)
    }
}

fn is_keyframe(sample: &CMSampleBuffer) -> bool {
    // SAFETY: a constant of the linked framework.
    let not_sync = sample_attachment(sample, unsafe { kCMSampleAttachmentKey_NotSync });
    let not_sync: Option<CFRetained<CFBoolean>> = not_sync.and_then(|value| value.downcast().ok());
    !not_sync.is_some_and(|value| value.as_bool())
}

/// The bytes of an access unit, copied to `scratch` only when they are not in one piece.
fn block_bytes<'a>(block: &'a CMBlockBuffer, scratch: &'a mut Vec<u8>) -> Option<&'a [u8]> {
    let (mut contiguous, mut total, mut data) = (0, 0, ptr::null_mut());
    // SAFETY: the out-pointers outlive the call.
    let status = unsafe { block.data_pointer(0, &mut contiguous, &mut total, &mut data) };
    if status == 0 && !data.is_null() && contiguous == total && total > 0 {
        // SAFETY: CoreMedia guarantees `total` readable bytes at `data` while `block` lives.
        return Some(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), total) });
    }
    // SAFETY: a plain getter on a live object.
    let length = unsafe { block.data_length() };
    scratch.resize(length, 0);
    let destination = ptr::NonNull::new(scratch.as_mut_ptr())?.cast();
    // SAFETY: `scratch` holds exactly `length` writable bytes.
    let status = unsafe { block.copy_data_bytes(0, length, destination) };
    (length > 0 && status == 0).then_some(scratch)
}

#[derive(Default)]
struct ParameterSets<'a> {
    vps: &'a [u8],
    sps: &'a [u8],
    pps: &'a [u8],
}

impl<'a> ParameterSets<'a> {
    fn read(format: &'a CMFormatDescription, is_hevc: bool) -> Self {
        let mut sets = Self::default();
        if !is_hevc {
            sets.sps = parameter_set(format, false, 0).unwrap_or_default();
            sets.pps = parameter_set(format, false, 1).unwrap_or_default();
            return sets;
        }
        for set in (0..8).map_while(|index| parameter_set(format, true, index)) {
            let slot = match set {
                [first, _, ..] => match (first >> 1) & 0x3f {
                    32 => &mut sets.vps,
                    33 => &mut sets.sps,
                    34 => &mut sets.pps,
                    _ => continue,
                },
                _ => continue,
            };
            if slot.is_empty() {
                *slot = set;
            }
        }
        sets
    }
}

fn parameter_set(format: &CMFormatDescription, is_hevc: bool, index: usize) -> Option<&[u8]> {
    let read = match is_hevc {
        true => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
        false => CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    };
    let (mut data, mut length) = (ptr::null(), 0);
    // SAFETY: the out-pointers outlive the call, and null means "not wanted".
    let status = unsafe {
        read(
            format,
            index,
            &mut data,
            &mut length,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if status != 0 || data.is_null() {
        return None;
    }
    // SAFETY: CoreMedia guarantees `length` bytes at `data` for as long as `format` lives.
    Some(unsafe { std::slice::from_raw_parts(data, length) })
}

#[cfg(test)]
pub(super) mod tests;
