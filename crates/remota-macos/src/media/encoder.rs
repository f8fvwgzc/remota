//! One VideoToolbox compression session.

use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{CMSampleBuffer, CMTime, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimaries_P3_D65,
    kCVImageBufferTransferFunction_sRGB, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::*;
use remota_rtc::VideoCodec;

use super::limits::Profile;
use super::shared::{Image, NANOS_PER_SECOND, ThreadSafe};

/// Pictures larger than this get the 4K treatment.
const QHD_PIXELS: i64 = 2560 * 1440;
const FULL_HD_PIXELS: i64 = 1920 * 1080;
const MIN_ENCODER_BPS: i64 = 300_000;
const MAX_KEYFRAME_INTERVAL_FRAMES: i32 = 7200;
const MAX_KEYFRAME_INTERVAL_SECONDS: i32 = 240;
const RATE_LIMIT_WINDOW_SECONDS: f64 = 0.5;
const SOFTWARE_ENCODER_ENV: &str = "REMOTA_ALLOW_SW_ENCODER";

/// What the encoder has to be rebuilt for when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PictureFormat {
    pub width: i32,
    pub height: i32,
    pub wide_gamut: bool,
}

impl PictureFormat {
    pub(super) fn pixels(&self) -> i64 {
        i64::from(self.width) * i64::from(self.height)
    }

    pub(super) fn is_4k(&self) -> bool {
        self.pixels() > QHD_PIXELS
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct EncoderSettings {
    pub codec: VideoCodec,
    pub profile: Profile,
    pub fps: i64,
    pub target_bps: i64,
}

/// How the bits of the next pictures should be spent.
#[derive(Debug, Clone, Copy)]
pub(super) struct BitrateMode {
    pub target_bps: i64,
    pub cap_bps: i64,
    /// The picture stopped moving, so it may use more bits to become sharp.
    pub still: bool,
    pub keyframe: bool,
}

impl BitrateMode {
    fn encoder_bps(&self, pixels: i64) -> i64 {
        let bps = match (self.still, self.keyframe) {
            (true, false) => self
                .target_bps
                .max(still_floor_bps(pixels))
                .min(self.cap_bps),
            (true, true) => self.target_bps,
            // Leaves room for RTP overhead and retransmissions.
            (false, _) => (self.target_bps as f64 * 0.80) as i64,
        };
        bps.max(MIN_ENCODER_BPS)
    }
}

fn still_floor_bps(pixels: i64) -> i64 {
    match pixels {
        p if p > QHD_PIXELS => 5_000_000,
        p if p > FULL_HD_PIXELS => 3_500_000,
        _ => 2_500_000,
    }
}

pub(super) struct FrameTiming {
    pub pts_ns: i64,
    pub duration_ns: i64,
}

/// What VideoToolbox reports for one picture. `sample` is null when there is no output.
pub(super) struct EncoderOutput {
    pub status: i32,
    pub flags: VTEncodeInfoFlags,
    pub sample: *mut CMSampleBuffer,
}

pub(super) struct Encoder {
    session: ThreadSafe<CFRetained<VTCompressionSession>>,
    pub format: PictureFormat,
    /// Low-latency rate control obeys the average bitrate on its own.
    pub low_latency: bool,
    retired: Arc<AtomicBool>,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Invalidating finishes the pictures still inside, which nobody wants any more.
        self.retired.store(true, Ordering::SeqCst);
        // SAFETY: may be called on any thread, and again on a session that is already invalid.
        unsafe { self.session.invalidate() };
    }
}

impl Encoder {
    pub(super) fn new(format: PictureFormat, settings: &EncoderSettings) -> Option<Self> {
        let is_hevc = settings.codec == VideoCodec::H265;
        let (session, low_latency) = create_session(format, is_hevc)?;
        // SAFETY: VideoToolbox sessions are thread-safe reference-counted objects.
        let session = unsafe { ThreadSafe::new(session) };
        let encoder = Self {
            session,
            format,
            low_latency,
            retired: Arc::default(),
        };
        encoder.configure(settings, is_hevc);
        Some(encoder)
    }

    fn configure(&self, settings: &EncoderSettings, is_hevc: bool) {
        let yes: &CFType = CFBoolean::new(true);
        let no: &CFType = CFBoolean::new(false);
        // SAFETY: constants of the linked frameworks.
        unsafe {
            let primaries = match self.format.wide_gamut {
                true => kCVImageBufferColorPrimaries_P3_D65,
                false => kCVImageBufferColorPrimaries_ITU_R_709_2,
            };
            self.set(kVTCompressionPropertyKey_RealTime, yes);
            self.set(kVTCompressionPropertyKey_AllowFrameReordering, no);
            self.set(kVTCompressionPropertyKey_ProfileLevel, settings.profile.0);
            self.set(kVTCompressionPropertyKey_ColorPrimaries, primaries);
            self.set(
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_sRGB,
            );
            self.set(
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );
            self.set_expected_fps(settings.fps);
            let interval = CFNumber::new_i32(MAX_KEYFRAME_INTERVAL_FRAMES);
            self.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &interval);
            let seconds = CFNumber::new_i32(MAX_KEYFRAME_INTERVAL_SECONDS);
            self.set(
                kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                &seconds,
            );
            let target_bps = settings.target_bps;
            self.set_bitrate(&BitrateMode {
                target_bps,
                cap_bps: target_bps,
                still: false,
                keyframe: false,
            });
            let delay = CFNumber::new_i32((is_hevc && self.format.is_4k()).into());
            self.set(kVTCompressionPropertyKey_MaxFrameDelayCount, &delay);
            self.set(
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                yes,
            );
            self.set(
                kVTCompressionPropertyKey_MaxAllowedFrameQP,
                &CFNumber::new_i32(51),
            );
            self.session.prepare_to_encode_frames();
        }
    }

    /// Encoders reject properties they do not support, which is fine for all of ours.
    fn set(&self, key: &CFString, value: &CFType) {
        let session: &VTCompressionSession = &self.session;
        // SAFETY: the callers pass values of the type each key documents.
        let status = unsafe { VTSessionSetProperty(session, key, Some(value)) };
        if status != 0 {
            log::debug!("Encoder property {key} was refused ({status})");
        }
    }

    pub(super) fn set_expected_fps(&self, fps: i64) {
        // SAFETY: a constant of the linked framework.
        self.set(
            unsafe { kVTCompressionPropertyKey_ExpectedFrameRate },
            &CFNumber::new_i64(fps),
        );
    }

    pub(super) fn set_bitrate(&self, mode: &BitrateMode) {
        let bps = mode.encoder_bps(self.format.pixels());
        // SAFETY: a constant of the linked framework.
        self.set(
            unsafe { kVTCompressionPropertyKey_AverageBitRate },
            &CFNumber::new_i64(bps),
        );
        if self.low_latency {
            return;
        }
        let burst = if mode.still { 2.0 } else { 1.5 };
        let bytes = ((bps as f64 / 8.0 * burst * RATE_LIMIT_WINDOW_SECONDS) as i64).max(30_000);
        let limits = CFArray::from_retained_objects(&[
            CFNumber::new_i64(bytes),
            CFNumber::new_f64(RATE_LIMIT_WINDOW_SECONDS),
        ]);
        // SAFETY: a constant of the linked framework.
        self.set(
            unsafe { kVTCompressionPropertyKey_DataRateLimits },
            limits.as_ref(),
        );
    }

    /// Returns false when VideoToolbox refused the picture, in which case `on_output` never runs.
    /// Nor does it once the encoder is dropped. It may run before this returns, on this thread.
    pub(super) fn encode(
        &self,
        image: &Image,
        timing: &FrameTiming,
        keyframe: bool,
        on_output: impl Fn(EncoderOutput) + Send + Sync + 'static,
    ) -> bool {
        let retired = self.retired.clone();
        let block = RcBlock::new(move |status, flags, sample| {
            if !retired.load(Ordering::SeqCst) {
                on_output(EncoderOutput {
                    status,
                    flags,
                    sample,
                });
            }
        });
        let options = keyframe.then(|| {
            let yes: &CFType = CFBoolean::new(true);
            // SAFETY: a constant of the linked framework.
            CFDictionary::from_slices(&[unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }], &[yes])
        });
        // SAFETY: the picture and the options are valid objects, and VideoToolbox copies the block,
        // which may run on any thread.
        let status = unsafe {
            self.session.encode_frame_with_output_handler(
                image,
                CMTime::new(timing.pts_ns, NANOS_PER_SECOND),
                CMTime::new(timing.duration_ns, NANOS_PER_SECOND),
                options.as_ref().map(|o| o.as_opaque()),
                ptr::null_mut(),
                RcBlock::as_ptr(&block),
            )
        };
        status == 0
    }

    /// Waits for every picture handed to [`Self::encode`] so far.
    #[cfg(test)]
    pub(super) fn finish(&self) {
        // SAFETY: a constant of the linked framework, and a plain call on a live session.
        unsafe {
            self.session
                .complete_frames(objc2_core_media::kCMTimePositiveInfinity)
        };
    }

    /// The average bitrate the encoder says it aims for.
    #[cfg(test)]
    pub(super) fn bitrate_bps(&self) -> i64 {
        let mut value: *const CFNumber = ptr::null();
        // SAFETY: the property is a number, and `value` receives a new reference to it.
        unsafe {
            let key = kVTCompressionPropertyKey_AverageBitRate;
            let status = VTSessionCopyProperty(&self.session, key, None, (&raw mut value).cast());
            assert_eq!(status, 0);
            CFRetained::from_raw(NonNull::new(value.cast_mut()).unwrap())
                .as_i64()
                .unwrap()
        }
    }
}

/// Tries low-latency H.264, then the plain hardware encoder, then (only when asked to by the
/// environment) a software one. The flag says whether low-latency rate control is on.
fn create_session(
    format: PictureFormat,
    is_hevc: bool,
) -> Option<(CFRetained<VTCompressionSession>, bool)> {
    let yes: &CFType = CFBoolean::new(true);
    // SAFETY: constants of the linked framework.
    let (require_hardware, low_latency) = unsafe {
        (
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
            kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
        )
    };
    let hardware = CFDictionary::from_slices(&[require_hardware], &[yes]);
    if !is_hevc {
        let spec = CFDictionary::from_slices(&[require_hardware, low_latency], &[yes, yes]);
        if let Some(session) = try_create(format, is_hevc, Some(spec.as_opaque())) {
            return Some((session, true));
        }
    }
    let session = try_create(format, is_hevc, Some(hardware.as_opaque())).or_else(|| {
        let allowed = std::env::var(SOFTWARE_ENCODER_ENV).is_ok_and(|value| value == "1");
        allowed.then(|| try_create(format, is_hevc, None)).flatten()
    });
    Some((session?, false))
}

fn try_create(
    format: PictureFormat,
    is_hevc: bool,
    specification: Option<&CFDictionary>,
) -> Option<CFRetained<VTCompressionSession>> {
    let pixel_format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
    let surface = CFDictionary::<CFString, CFType>::empty();
    let values: [&CFType; 2] = [&pixel_format, surface.as_ref()];
    // SAFETY: constants of the linked framework.
    let keys = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferIOSurfacePropertiesKey,
        ]
    };
    let attributes = CFDictionary::from_slices(&keys, &values);
    let codec = if is_hevc {
        kCMVideoCodecType_HEVC
    } else {
        kCMVideoCodecType_H264
    };
    let mut session = ptr::null_mut();
    // SAFETY: both dictionaries hold the types their keys document, no callback is installed
    // because every picture brings its own, and `session` outlives the call.
    let status = unsafe {
        VTCompressionSession::create(
            None,
            format.width,
            format.height,
            codec,
            specification,
            Some(attributes.as_opaque()),
            None,
            None,
            ptr::null_mut(),
            NonNull::from(&mut session),
        )
    };
    // SAFETY: a non-null result is a new session this function owns.
    let session = NonNull::new(session).map(|session| unsafe { CFRetained::from_raw(session) });
    if status != 0 {
        log::warn!(
            "No {}x{} encoder (HEVC: {is_hevc}): {status}",
            format.width,
            format.height
        );
        return None;
    }
    session
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_pictures_leave_headroom_and_still_ones_get_a_floor() {
        let mode = |target_bps, still, keyframe| BitrateMode {
            target_bps,
            cap_bps: 4_000_000,
            still,
            keyframe,
        };
        let small = FULL_HD_PIXELS;
        assert_eq!(mode(4_000_000, false, false).encoder_bps(small), 3_200_000);
        assert_eq!(mode(4_000_000, false, true).encoder_bps(small), 3_200_000);
        assert_eq!(mode(300_000, false, false).encoder_bps(small), 300_000);
        assert_eq!(mode(1_000_000, true, false).encoder_bps(small), 2_500_000);
        assert_eq!(
            mode(1_000_000, true, false).encoder_bps(small + 1),
            3_500_000
        );
        assert_eq!(
            mode(1_000_000, true, false).encoder_bps(QHD_PIXELS + 1),
            4_000_000
        );
        assert_eq!(mode(1_000_000, true, true).encoder_bps(small), 1_000_000);
    }
}
