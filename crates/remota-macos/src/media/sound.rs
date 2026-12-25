//! The system's sound, captured with ScreenCaptureKit.

use std::sync::Arc;
use std::{ptr, slice};

use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved,
    kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime,
};
use objc2_screen_capture_kit::{
    SCStream, SCStreamConfiguration, SCStreamOutput, SCStreamOutputType,
};
use parking_lot::Mutex;
use remota_core::{PlatformError, Result};

use super::opus::{CHANNELS, SAMPLE_RATE};
use super::screen_kit::{add_output, any_display_filter, remove_output, start, stop};
use super::shared::{ThreadSafe, spawn};

/// Receives interleaved 48 kHz stereo samples.
pub(super) type PcmSink = Arc<dyn Fn(&[i16]) + Send + Sync>;

/// Starts capturing sound. Dropping the result stops it.
pub(super) type SoundSource = Arc<dyn Fn(PcmSink) -> Box<dyn Send> + Send + Sync>;

pub(super) fn system_sound() -> SoundSource {
    Arc::new(|sink| Box::new(SystemSound::start(sink)))
}

#[derive(Default)]
struct Shared {
    cancelled: bool,
    stream: Option<SoundStream>,
}

struct SystemSound(Arc<Mutex<Shared>>);

impl SystemSound {
    fn start(sink: PcmSink) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let state = shared.clone();
        spawn("remota-sound", move || {
            if let Err(error) = run(&state, sink) {
                log::warn!("System sound is unavailable: {error}");
            }
        });
        Self(shared)
    }
}

impl Drop for SystemSound {
    fn drop(&mut self) {
        let stream = {
            let mut shared = self.0.lock();
            shared.cancelled = true;
            shared.stream.take()
        };
        if let Some(stream) = stream {
            // Stopping waits for the system, which the thread that hangs up should not.
            spawn("remota-stop-sound", move || stream.stop());
        }
    }
}

fn run(shared: &Mutex<Shared>, sink: PcmSink) -> Result<()> {
    let filter = any_display_filter()?
        .ok_or_else(|| PlatformError::internal("No display available for system audio capture."))?;
    if shared.lock().cancelled {
        return Ok(());
    }
    // SAFETY: a plain initializer without a delegate.
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration(),
            None,
        )
    };
    let output = SoundOutput::new(sink);
    let attributes =
        DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, DispatchQoS::UserInitiated, 0);
    let queue = DispatchQueue::new("Remota.system-audio", Some(&attributes));
    add_output(
        &stream,
        ProtocolObject::from_ref(&*output),
        SCStreamOutputType::Audio,
        &queue,
    )?;
    // SAFETY: ScreenCaptureKit streams may be used from any thread, and the output object only
    // holds a `Send + Sync` sink and a locked buffer.
    let stream = unsafe {
        SoundStream {
            stream: ThreadSafe::new(stream),
            output: ThreadSafe::new(output),
        }
    };
    if shared.lock().cancelled {
        stream.detach();
        return Ok(());
    }
    start(&stream.stream)?;
    let mut shared = shared.lock();
    if shared.cancelled {
        drop(shared);
        stream.stop();
    } else {
        shared.stream = Some(stream);
    }
    Ok(())
}

fn configuration() -> Retained<SCStreamConfiguration> {
    // SAFETY: plain setters on an object nobody else has yet.
    unsafe {
        let config = SCStreamConfiguration::new();
        // The stream has to carry pictures too, so keep them as small and rare as possible.
        config.setWidth(2);
        config.setHeight(2);
        config.setMinimumFrameInterval(CMTime::new(1, 1));
        config.setCapturesAudio(true);
        config.setExcludesCurrentProcessAudio(true);
        config.setSampleRate(SAMPLE_RATE as isize);
        config.setChannelCount(CHANNELS as isize);
        config
    }
}

struct SoundStream {
    stream: ThreadSafe<Retained<SCStream>>,
    output: ThreadSafe<Retained<SoundOutput>>,
}

impl SoundStream {
    fn detach(&self) {
        remove_output(
            &self.stream,
            ProtocolObject::from_ref(&**self.output),
            SCStreamOutputType::Audio,
        );
    }

    fn stop(&self) {
        stop(&self.stream);
        self.detach();
    }
}

struct SoundIvars {
    sink: PcmSink,
    samples: Mutex<Vec<i16>>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `SoundOutput` does not implement
    // `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "RemotaSoundOutput"]
    #[ivars = SoundIvars]
    struct SoundOutput;

    unsafe impl NSObjectProtocol for SoundOutput {}

    unsafe impl SCStreamOutput for SoundOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Audio {
                let mut samples = self.ivars().samples.lock();
                samples.clear();
                if read_samples(sample, &mut samples).is_some() {
                    (self.ivars().sink)(&samples);
                }
            }
        }
    }
);

impl SoundOutput {
    fn new(sink: PcmSink) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SoundIvars {
            sink,
            samples: Mutex::default(),
        });
        // SAFETY: `NSObject`'s `init` has this signature.
        unsafe { msg_send![super(this), init] }
    }
}

/// [`AudioBufferList`] with room for the two buffers of planar stereo.
#[repr(C)]
struct StereoBufferList {
    count: u32,
    buffers: [AudioBuffer; 2],
}

/// Appends the sample's sound to `out` as interleaved 16-bit stereo. `None` when it is not 32-bit
/// float stereo at 48 kHz.
fn read_samples(sample: &CMSampleBuffer, out: &mut Vec<i16>) -> Option<()> {
    // SAFETY: plain getters on a live sample; the format description outlives the reference into it.
    let (frames, format) = unsafe {
        if !sample.is_valid() {
            return None;
        }
        let description = sample.format_description()?;
        let format = CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref()?;
        (usize::try_from(sample.num_samples()).ok()?, *format)
    };
    if frames == 0
        || format.mFormatID != kAudioFormatLinearPCM
        || format.mBitsPerChannel != u32::BITS
        || format.mFormatFlags & kAudioFormatFlagIsFloat == 0
        || format.mSampleRate != SAMPLE_RATE
        || format.mChannelsPerFrame as usize != CHANNELS
    {
        return None;
    }
    let (list, _memory) = buffer_list(sample)?;
    let planar = format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
    let buffers = list.buffers.get(..list.count as usize)?;
    match (planar, buffers) {
        (true, [left, right]) => {
            let (left, right) = (floats(left, frames)?, floats(right, frames)?);
            out.extend(
                left.iter()
                    .zip(right)
                    .flat_map(|(l, r)| [to_i16(*l), to_i16(*r)]),
            );
        }
        (false, [both]) => out.extend(floats(both, frames * CHANNELS)?.iter().map(|v| to_i16(*v))),
        _ => return None,
    }
    Some(())
}

/// Where the sample's sound is, and the object that keeps it there.
fn buffer_list(sample: &CMSampleBuffer) -> Option<(StereoBufferList, CFRetained<CMBlockBuffer>)> {
    let empty = AudioBuffer {
        mNumberChannels: 0,
        mDataByteSize: 0,
        mData: ptr::null_mut(),
    };
    let mut list = StereoBufferList {
        count: 0,
        buffers: [empty; 2],
    };
    let mut size = 0;
    let mut block: *mut CMBlockBuffer = ptr::null_mut();
    // SAFETY: the first call only reports the size; the second insists on exactly that size, which
    // fits into `list`, and hands over a new reference on success.
    unsafe {
        let mut fill = |size_out, list_out, size| {
            sample.audio_buffer_list_with_retained_block_buffer(
                size_out, list_out, size, None, None, 0, &mut block,
            )
        };
        fill(&mut size, ptr::null_mut(), 0);
        if size == 0 || size > size_of::<StereoBufferList>() {
            return None;
        }
        let status = fill(
            ptr::null_mut(),
            (&raw mut list).cast::<AudioBufferList>(),
            size,
        );
        let block = CFRetained::from_raw(ptr::NonNull::new(block)?);
        (status == 0).then_some((list, block))
    }
}

fn floats(buffer: &AudioBuffer, count: usize) -> Option<&[f32]> {
    if buffer.mData.is_null() || (buffer.mDataByteSize as usize) < count * size_of::<f32>() {
        return None;
    }
    // SAFETY: CoreMedia guarantees `mDataByteSize` readable bytes, aligned for the float samples
    // the format announces.
    Some(unsafe { slice::from_raw_parts(buffer.mData.cast(), count) })
}

fn to_i16(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2_core_audio_types::AudioStreamBasicDescription;
    use objc2_core_media::{CMAudioFormatDescriptionCreate, kCMTimeInvalid, kCMTimeZero};

    use super::*;

    fn sample(channels: u32, planar: bool, planes: &mut [Vec<f32>]) -> CFRetained<CMSampleBuffer> {
        let frames = if planar {
            planes[0].len()
        } else {
            planes[0].len() / channels as usize
        };
        let bytes = if planar { 4 } else { 4 * channels };
        let mut format = AudioStreamBasicDescription {
            mSampleRate: SAMPLE_RATE,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat
                | objc2_core_audio_types::kAudioFormatFlagIsPacked
                | if planar {
                    kAudioFormatFlagIsNonInterleaved
                } else {
                    0
                },
            mBytesPerPacket: bytes,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytes,
            mChannelsPerFrame: channels,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let mut list = StereoBufferList {
            count: planes.len() as u32,
            buffers: [AudioBuffer {
                mNumberChannels: 0,
                mDataByteSize: 0,
                mData: ptr::null_mut(),
            }; 2],
        };
        for (buffer, plane) in list.buffers.iter_mut().zip(planes) {
            *buffer = AudioBuffer {
                mNumberChannels: if planar { 1 } else { channels },
                mDataByteSize: (plane.len() * 4) as u32,
                mData: plane.as_mut_ptr().cast::<c_void>(),
            };
        }
        // SAFETY: every pointer is valid for the call it is passed to, and CoreMedia copies the
        // samples into its own block buffer.
        unsafe {
            let mut description = ptr::null();
            let status = CMAudioFormatDescriptionCreate(
                None,
                NonNull::from(&mut format),
                0,
                ptr::null(),
                0,
                ptr::null(),
                None,
                NonNull::from(&mut description),
            );
            assert_eq!(status, 0);
            let description = CFRetained::from_raw(NonNull::new(description.cast_mut()).unwrap());
            let timing = objc2_core_media::CMSampleTimingInfo {
                duration: CMTime::new(1, 48_000),
                presentationTimeStamp: kCMTimeZero,
                decodeTimeStamp: kCMTimeInvalid,
            };
            let mut sample = ptr::null_mut();
            let status = CMSampleBuffer::create(
                None,
                None,
                false,
                None,
                ptr::null_mut(),
                Some(&description),
                frames as isize,
                1,
                &timing,
                0,
                ptr::null(),
                NonNull::from(&mut sample),
            );
            assert_eq!(status, 0);
            let sample = CFRetained::from_raw(NonNull::new(sample).unwrap());
            let list = NonNull::from(&mut list).cast();
            assert_eq!(
                sample.set_data_buffer_from_audio_buffer_list(None, None, 0, list),
                0
            );
            sample
        }
    }

    #[test]
    fn planar_and_interleaved_stereo_become_the_same_samples() {
        let expected = [0, 32767, 16383, -16383, 32767, -32767];
        for (planar, mut planes) in [
            (true, vec![vec![0.0, 0.5, 2.0], vec![1.0, -0.5, -7.0]]),
            (false, vec![vec![0.0, 1.0, 0.5, -0.5, 2.0, -7.0]]),
        ] {
            let mut out = Vec::new();
            read_samples(&sample(2, planar, &mut planes), &mut out).unwrap();
            assert_eq!(out, expected, "planar: {planar}");
        }
    }

    #[test]
    fn mono_is_refused() {
        let mut out = Vec::new();
        assert!(read_samples(&sample(1, false, &mut [vec![0.0; 4]]), &mut out).is_none());
    }
}
