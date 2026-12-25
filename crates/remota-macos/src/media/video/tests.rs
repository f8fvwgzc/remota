use std::ptr::NonNull;
use std::sync::atomic::AtomicUsize;
use std::thread::sleep;
use std::time::Duration;

use block2::RcBlock;
use objc2_core_foundation::{CFDictionary, CFNumber, CFString, CFType};
use objc2_core_media::{
    CMSampleTimingInfo, CMTime, CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, CMVideoFormatDescriptionGetDimensions,
    kCMTimeInvalid,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionSession};

use remota_core::pacer::INITIAL_BYTES_PER_SEC;

use super::super::limits::h264_profile_and_limits;
use super::super::pattern::Painter;
use super::super::shared::{host_time_ns, image};
use super::super::testing::{FakeLink, SentFrame, eventually};
use super::super::transport::hevc_supported;
use super::*;

const SIZE: (i64, i64) = (640, 360);
const FRAME: Duration = Duration::from_millis(16);

struct Fixture {
    link: Arc<FakeLink>,
    pipeline: Arc<VideoPipeline>,
    painter: Painter,
    drops: Arc<AtomicUsize>,
    pushed: Vec<(u32, usize)>,
}

fn fixture(codec: VideoCodec, size: (i64, i64)) -> Fixture {
    let link = FakeLink::silent();
    let pipeline = VideoPipeline::new(link.clone(), Arc::default());
    let profile = match codec {
        VideoCodec::H265 => Profile::hevc_main(),
        VideoCodec::H264 => h264_profile_and_limits("640033").0,
    };
    pipeline.configure(&NegotiatedVideo {
        codec,
        profile,
        encoder_name: "test",
        fps: 60,
        cap_bps: 8_000_000,
    });
    let drops = Arc::new(AtomicUsize::new(0));
    let count = drops.clone();
    pipeline.on_frame_dropped(move || {
        count.fetch_add(1, Ordering::SeqCst);
    });
    Fixture {
        link,
        pipeline,
        painter: Painter::new(size).unwrap(),
        drops,
        pushed: Vec::new(),
    }
}

impl Fixture {
    /// Encodes `count` pictures in real time.
    fn stream(&mut self, count: usize, keyframe: bool) {
        for index in 0..count {
            let frame = self.pushed.len();
            let now = host_time_ns();
            self.pipeline.push(
                &self.painter.paint(frame).unwrap(),
                now,
                keyframe && index == 0,
            );
            self.pushed.push((rtp_timestamp_90khz(now), frame));
            sleep(FRAME);
        }
    }

    fn encoder(&self) -> Arc<Encoder> {
        self.pipeline.encode.lock().encoder.clone().unwrap()
    }

    /// Everything sent so far, after the encoder is done with it.
    fn sent(&self) -> Vec<SentFrame> {
        self.encoder().finish();
        self.link.frames.lock().clone()
    }

    fn keyframes(&self) -> Vec<usize> {
        let sent = self.sent();
        (0..sent.len())
            .filter(|index| sent[*index].is_keyframe)
            .collect()
    }
}

/// The NAL unit types of an access unit, which must consist of length-prefixed units exactly.
fn nal_types(frame: &SentFrame) -> Vec<u8> {
    let mut data = &frame.data[..];
    let mut types = Vec::new();
    while !data.is_empty() {
        let (length, rest) = data.split_first_chunk::<4>().unwrap();
        let (unit, rest) = rest.split_at(u32::from_be_bytes(*length) as usize);
        types.push(match frame.codec {
            VideoCodec::H264 => unit[0] & 0x1f,
            VideoCodec::H265 => unit[0] >> 1 & 0x3f,
        });
        data = rest;
    }
    types
}

/// Rebuilds the stream description from nothing but the parameter sets, as a decoder does.
fn description(frame: &SentFrame) -> CFRetained<CMFormatDescription> {
    let sets: Vec<&[u8]> = match frame.codec {
        VideoCodec::H264 => vec![&frame.sps, &frame.pps],
        VideoCodec::H265 => vec![&frame.vps, &frame.sps, &frame.pps],
    };
    let mut pointers: Vec<NonNull<u8>> = sets.iter().map(|set| NonNull::from(&set[0])).collect();
    let mut sizes: Vec<usize> = sets.iter().map(|set| set.len()).collect();
    let (pointers, sizes) = (
        NonNull::from(&mut pointers[..]).cast(),
        NonNull::from(&mut sizes[..]).cast(),
    );
    let mut format = ptr::null();
    let out = NonNull::from(&mut format);
    // SAFETY: the arrays hold as many valid entries as announced and outlive the call, which hands
    // over a new reference.
    unsafe {
        let status = match frame.codec {
            VideoCodec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                sets.len(),
                pointers,
                sizes,
                4,
                out,
            ),
            VideoCodec::H265 => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                sets.len(),
                pointers,
                sizes,
                4,
                None,
                out,
            ),
        };
        assert_eq!(status, 0, "invalid parameter sets");
        CFRetained::from_raw(NonNull::new(format.cast_mut()).unwrap())
    }
}

fn sample(frame: &SentFrame, format: &CMFormatDescription) -> CFRetained<CMSampleBuffer> {
    let length = frame.data.len();
    let mut block = ptr::null_mut();
    let mut sample = ptr::null_mut();
    // SAFETY: the block allocates `length` bytes of its own before they are copied in; every
    // pointer outlives the call it is passed to.
    unsafe {
        let assure_memory = 1;
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            length,
            None,
            ptr::null(),
            0,
            length,
            assure_memory,
            NonNull::from(&mut block),
        );
        assert_eq!(status, 0);
        let block = CFRetained::from_raw(NonNull::new(block).unwrap());
        assert_eq!(
            CMBlockBuffer::replace_data_bytes(
                NonNull::from(&frame.data[0]).cast(),
                &block,
                0,
                length
            ),
            0
        );
        let timing = CMSampleTimingInfo {
            duration: kCMTimeInvalid,
            presentationTimeStamp: CMTime::new(frame.rtp_timestamp.into(), 90_000),
            decodeTimeStamp: kCMTimeInvalid,
        };
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            1,
            &timing,
            1,
            &length,
            NonNull::from(&mut sample),
        );
        assert_eq!(status, 0);
        CFRetained::from_raw(NonNull::new(sample).unwrap())
    }
}

/// Decodes a stream that starts with a keyframe. Every frame must decode.
fn decode(frames: &[SentFrame]) -> Vec<Image> {
    let format = description(&frames[0]);
    let pixel_format = CFNumber::new_i64(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange.into());
    // SAFETY: a constant of the linked framework.
    let key = unsafe { kCVPixelBufferPixelFormatTypeKey };
    let attributes =
        CFDictionary::<CFString, CFType>::from_slices(&[key], &[pixel_format.as_ref()]);
    let mut session = ptr::null_mut();
    // SAFETY: the attributes have the documented types, and the call hands over a new reference.
    let session = unsafe {
        let out = NonNull::from(&mut session);
        let status = VTDecompressionSession::create(
            None,
            &format,
            None,
            Some(attributes.as_opaque()),
            ptr::null(),
            out,
        );
        assert_eq!(status, 0);
        CFRetained::from_raw(NonNull::new(session).unwrap())
    };
    let pictures: Arc<Mutex<Vec<Image>>> = Arc::default();
    for frame in frames {
        let output = pictures.clone();
        let handler = RcBlock::new(
            move |status: i32,
                  _: VTDecodeInfoFlags,
                  picture: *mut CVImageBuffer,
                  _: CMTime,
                  _: CMTime| {
                assert_eq!(status, 0);
                // SAFETY: a successful decode comes with a picture that lives until this returns.
                let picture = unsafe { CFRetained::retain(NonNull::new(picture).unwrap()) };
                output.lock().push(image(picture));
            },
        );
        // SAFETY: a plain call. Without flags it returns after the handler ran.
        let status = unsafe {
            session.decode_frame_with_output_handler(
                &sample(frame, &format),
                VTDecodeFrameFlags(0),
                ptr::null_mut(),
                RcBlock::as_ptr(&handler),
            )
        };
        assert_eq!(status, 0);
    }
    // SAFETY: a plain call.
    unsafe { session.invalidate() };
    let decoded = pictures.lock().clone();
    assert_eq!(decoded.len(), frames.len());
    decoded
}

pub(in crate::media) fn luma(picture: &Image) -> Vec<u8> {
    let (width, height) = (
        CVPixelBufferGetWidth(picture),
        CVPixelBufferGetHeight(picture),
    );
    let mut pixels = Vec::with_capacity(width * height);
    // SAFETY: the plane is only read while the buffer is locked, `width` bytes per row.
    unsafe {
        assert_eq!(
            CVPixelBufferLockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly),
            0
        );
        let base = CVPixelBufferGetBaseAddressOfPlane(picture, 0).cast::<u8>();
        let stride = CVPixelBufferGetBytesPerRowOfPlane(picture, 0);
        for row in 0..height {
            pixels.extend_from_slice(std::slice::from_raw_parts(base.add(row * stride), width));
        }
        CVPixelBufferUnlockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly);
    }
    pixels
}

/// Mean difference per pixel, on a scale of 0 to 255.
fn difference(a: &Image, b: &Image) -> f64 {
    let (a, b) = (luma(a), luma(b));
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(&b)
        .map(|(a, b)| f64::from(a.abs_diff(*b)))
        .sum::<f64>()
        / a.len() as f64
}

fn encodes_a_decodable_stream(codec: VideoCodec) {
    let mut f = fixture(codec, SIZE);
    f.stream(30, false);
    let sent = f.sent();
    let drops = f.drops.load(Ordering::SeqCst);
    assert_eq!(sent.len() + drops, 30);
    assert!(sent.len() >= 25, "{drops} frames dropped");
    assert_eq!(f.keyframes(), [0]);

    let idr = if codec == VideoCodec::H264 {
        5..=5
    } else {
        16..=21
    };
    assert!(
        nal_types(&sent[0]).iter().any(|kind| idr.contains(kind)),
        "{:?}",
        nal_types(&sent[0])
    );
    assert_eq!(sent[0].vps.is_empty(), codec == VideoCodec::H264);
    // SAFETY: a plain getter.
    let size = unsafe { CMVideoFormatDescriptionGetDimensions(&description(&sent[0])) };
    assert_eq!((size.width.into(), size.height.into()), SIZE);
    for frame in &sent[1..] {
        assert_eq!(frame.codec, codec);
        assert!(!nal_types(frame).iter().any(|kind| idr.contains(kind)));
        assert!(frame.vps.is_empty() && frame.sps.is_empty() && frame.pps.is_empty());
    }

    for (frame, decoded) in sent.iter().zip(decode(&sent)) {
        let (_, number) = f
            .pushed
            .iter()
            .find(|(timestamp, _)| *timestamp == frame.rtp_timestamp)
            .unwrap();
        let error = difference(&decoded, &f.painter.paint(*number).unwrap());
        assert!(error < 5.0, "frame {number} differs by {error}");
    }
    let stats = f.pipeline.snapshot();
    assert_eq!((stats.width, stats.height), SIZE);
    assert_eq!(stats.frames_encoded, sent.len() as u64);
    assert!((30.0..90.0).contains(&stats.fps), "{stats:?}");
    assert!(
        stats.avg_encode_ms > 0.0 && stats.avg_encode_ms < 200.0,
        "{stats:?}"
    );
}

#[test]
fn h264_stream_decodes_to_the_original_pictures() {
    encodes_a_decodable_stream(VideoCodec::H264);
}

#[test]
fn hevc_stream_decodes_to_the_original_pictures() {
    if hevc_supported() {
        encodes_a_decodable_stream(VideoCodec::H265);
    }
}

#[test]
fn keyframes_come_when_asked_for_and_only_then() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        if codec == VideoCodec::H265 && !hevc_supported() {
            continue;
        }
        let mut f = fixture(codec, SIZE);
        f.stream(10, false);
        assert_eq!(f.keyframes(), [0]);
        f.stream(5, true);
        assert_eq!(f.keyframes().len(), 2);
        assert!(f.pipeline.keyframe_requested(now_ns()));
        f.stream(5, false);
        let keyframes = f.keyframes();
        assert_eq!(keyframes.len(), 3);
        // The stream can be entered at each of them.
        let sent = f.sent();
        for start in keyframes {
            assert_eq!(decode(&sent[start..start + 1]).len(), 1);
        }
    }
}

#[test]
fn bitrate_changes_reach_the_encoder() {
    let mut f = fixture(VideoCodec::H264, SIZE);
    f.stream(2, false);
    let encoder = f.encoder();
    assert_eq!(encoder.bitrate_bps(), 3_200_000);
    f.pipeline.set_target_bitrate(2_000_000);
    f.stream(1, false);
    assert_eq!(encoder.bitrate_bps(), 1_600_000);
    f.pipeline.set_target_bitrate(50_000_000);
    f.stream(1, false);
    assert_eq!(encoder.bitrate_bps(), 6_400_000);
    f.pipeline.set_bitrate_cap(1_000_000);
    f.stream(1, false);
    assert_eq!(encoder.bitrate_bps(), 800_000);
    // A still picture may use everything up to the cap.
    f.pipeline.set_target_bitrate(500_000);
    f.pipeline.set_still(true);
    f.stream(1, false);
    assert_eq!(encoder.bitrate_bps(), 1_000_000);
    assert!(
        Arc::ptr_eq(&encoder, &f.encoder()),
        "no new session was needed"
    );
}

#[test]
fn every_picture_is_either_sent_or_reported_as_dropped() {
    // Far too little bitrate for pictures this large, so the encoder has to skip some.
    let mut f = fixture(VideoCodec::H264, (3840, 2160));
    f.pipeline.set_target_bitrate(300_000);
    f.stream(40, true);
    let sent = f.sent();
    let drops = f.drops.load(Ordering::SeqCst);
    eprintln!(
        "{} sent, {drops} dropped, low latency: {}",
        sent.len(),
        f.encoder().low_latency
    );
    assert_eq!(sent.len() + drops, 40);
    decode(&sent);
}

#[test]
fn a_new_picture_size_gets_a_new_encoder_and_a_keyframe() {
    let mut f = fixture(VideoCodec::H264, SIZE);
    f.stream(5, false);
    f.sent();
    f.painter = Painter::new((1280, 720)).unwrap();
    f.stream(5, false);
    let sent = f.sent();
    let first = sent.iter().rposition(|frame| frame.is_keyframe).unwrap();
    assert!(first > 0);
    assert_eq!(CVPixelBufferGetWidth(&decode(&sent[first..])[0]), 1280);
    assert_eq!(f.pipeline.snapshot().width, 1280);
}

#[test]
fn frames_nobody_receives_do_not_count_and_the_next_one_is_a_keyframe() {
    let mut f = fixture(VideoCodec::H264, SIZE);
    f.link.refuses_frames.store(true, Ordering::SeqCst);
    f.stream(3, false);
    assert!(f.sent().is_empty());
    assert_eq!(f.pipeline.snapshot().frames_encoded, 0);
    f.link.refuses_frames.store(false, Ordering::SeqCst);
    f.stream(3, false);
    assert!(f.sent()[0].is_keyframe);
}

#[test]
fn closing_ends_everything_at_once() {
    let mut f = fixture(VideoCodec::H264, (1920, 1080));
    f.stream(5, false);
    let picture = f.painter.paint(0).unwrap();
    for _ in 0..5 {
        f.pipeline.push(&picture, host_time_ns(), false);
    }
    f.pipeline.close();
    let count = f.link.frames.lock().len();
    f.pipeline.push(&picture, host_time_ns(), true);
    assert!(f.pipeline.encode.lock().encoder.is_none());
    sleep(Duration::from_millis(100));
    assert_eq!(f.link.frames.lock().len(), count);
    let weak = Arc::downgrade(&f.pipeline);
    drop(f.pipeline);
    eventually("the pipeline is gone", || weak.upgrade().is_none());
}

#[test]
fn repeated_keyframe_requests_are_ignored_for_a_round_trip() {
    let pipeline = VideoPipeline::new(FakeLink::silent(), Arc::default());
    let start = 1_000 * MS;
    assert!(pipeline.keyframe_requested(start));
    assert!(!pipeline.keyframe_requested(start + 149 * MS));
    assert!(pipeline.keyframe_requested(start + 150 * MS));
    pipeline.set_rtt_ms(200.0);
    assert!(!pipeline.keyframe_requested(start + 449 * MS));
    assert!(pipeline.keyframe_requested(start + 450 * MS));
    pipeline.set_rtt_ms(9_000.0);
    pipeline.set_rtt_ms(0.0);
    assert!(!pipeline.keyframe_requested(start + 849 * MS));
    assert!(pipeline.keyframe_requested(start + 850 * MS));
}

#[test]
fn congestion_slows_transfers_down() {
    let pacer = Arc::new(TransferPacer::default());
    pacer.session_started();
    let pipeline = VideoPipeline::new(FakeLink::silent(), pacer.clone());
    pipeline.set_target_bitrate(3_900_000);
    assert_eq!(pacer.current_cap(), 0, "a small change is not congestion");
    pipeline.set_target_bitrate(1_000_000);
    assert_eq!(pacer.current_cap(), INITIAL_BYTES_PER_SEC);
}

#[test]
fn still_pictures_get_fewer_frames_with_more_bits() {
    let cadence = Cadence {
        fps: 60,
        still: false,
        keyframe: false,
        keyframe_dropped: false,
        target_bps: 1_000_000,
        is_4k: false,
    };
    assert_eq!(cadence.resolve(), (60, false));
    assert_eq!(
        Cadence {
            still: true,
            ..cadence
        }
        .resolve(),
        (3, true)
    );
    assert_eq!(
        Cadence {
            still: true,
            is_4k: true,
            ..cadence
        }
        .resolve(),
        (4, true)
    );
    assert_eq!(
        Cadence {
            still: true,
            target_bps: 5_000_000,
            ..cadence
        }
        .resolve(),
        (60, true)
    );
    assert_eq!(
        Cadence {
            still: true,
            is_4k: true,
            target_bps: 5_000_000,
            ..cadence
        }
        .resolve(),
        (6, true)
    );
    assert_eq!(
        Cadence {
            keyframe: true,
            ..cadence
        }
        .resolve(),
        (6, true)
    );
    assert_eq!(
        Cadence {
            keyframe: true,
            target_bps: 5_000_000,
            ..cadence
        }
        .resolve(),
        (60, false)
    );
    let dropped = Cadence {
        keyframe: true,
        keyframe_dropped: true,
        target_bps: 5_000_000,
        ..cadence
    };
    assert_eq!(dropped.resolve(), (12, true));
    assert_eq!(
        Cadence {
            fps: 2,
            still: true,
            ..cadence
        }
        .resolve(),
        (2, true)
    );
}

#[test]
fn hevc_timestamps_advance_in_bounded_steps() {
    let second = 1_000_000_000;
    let min = second / 60;
    assert_eq!(
        next_pts_ns(50 * second, 10 * second, 10 * second, min, false),
        50 * second
    );
    assert_eq!(next_pts_ns(50 * second, 0, 0, min, true), 50 * second);
    assert_eq!(
        next_pts_ns(50 * second, 10 * second, 10 * second, min, true),
        10 * second + second / 2
    );
    assert_eq!(
        next_pts_ns(10 * second + min, 10 * second, 3 * second, min, true),
        3 * second + min
    );
    assert_eq!(
        next_pts_ns(9 * second, 10 * second, 10 * second, min, true),
        10 * second + min
    );
    assert_eq!(
        next_pts_ns(10 * second + 1, 10 * second, 10 * second, min, true),
        10 * second + 1_000_000
    );
}

#[test]
fn rtp_timestamps_wrap_at_32_bits() {
    assert_eq!(rtp_timestamp_90khz(1_000_000_000), 90_000);
    assert_eq!(rtp_timestamp_90khz(-5), 0);
    let day_ns = 86_400_000_000_000;
    assert_eq!(rtp_timestamp_90khz(day_ns), (86_400u64 * 90_000) as u32);
}

#[test]
fn a_replaced_encoder_reports_nothing_any_more() {
    if !hevc_supported() {
        return;
    }
    let format = PictureFormat {
        width: 3840,
        height: 2160,
        wide_gamut: false,
    };
    let settings = EncoderSettings {
        codec: VideoCodec::H265,
        profile: Profile::hevc_main(),
        fps: 60,
        target_bps: 8_000_000,
    };
    let encoder = Encoder::new(format, &settings).unwrap();
    let painter = Painter::new((3840, 2160)).unwrap();
    let (gone, late) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    for n in 0..6 {
        let timing = FrameTiming {
            pts_ns: 1_000_000_000 + n * 16_000_000,
            duration_ns: 16_000_000,
        };
        let (gone, late) = (gone.clone(), late.clone());
        let picture = painter.paint(n as usize).unwrap();
        assert!(encoder.encode(&picture, &timing, n == 0, move |_| {
            if gone.load(Ordering::SeqCst) {
                late.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    gone.store(true, Ordering::SeqCst);
    // The system finishes the pictures it still has before this returns.
    drop(encoder);
    // One may have been on its way at that very moment.
    let late = late.load(Ordering::SeqCst);
    assert!(late <= 1, "{late} late reports");
}
