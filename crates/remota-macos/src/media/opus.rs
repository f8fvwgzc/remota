//! 48 kHz stereo sound to Opus, 20 ms at a time, with the system's own encoder.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_audio_toolbox::*;
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    kAudioFormatLinearPCM, kAudioFormatOpus, kLinearPCMFormatFlagIsPacked,
    kLinearPCMFormatFlagIsSignedInteger,
};
use remota_rtc::AUDIO_MAX_PAYLOAD;

pub(super) const SAMPLE_RATE: f64 = 48_000.0;
pub(super) const CHANNELS: usize = 2;
pub(super) const FRAMES_PER_PACKET: usize = 960;
const BITRATE_BPS: u32 = 128_000;
const BYTES_PER_FRAME: u32 = (CHANNELS * size_of::<i16>()) as u32;
/// What the input callback returns once a packet's worth of sound is used up ("nomo").
const NO_MORE_AUDIO: i32 = 0x6e6f_6d6f;
const PARAM_ERROR: i32 = -50;

pub(super) struct OpusEncoder {
    converter: AudioConverterRef,
    pcm: Vec<i16>,
    packet: Vec<u8>,
}

// SAFETY: a converter may move between threads as long as only one uses it at a time, which
// `&mut self` ensures.
unsafe impl Send for OpusEncoder {}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: created by `new` and disposed of only here.
        unsafe { AudioConverterDispose(self.converter) };
    }
}

impl OpusEncoder {
    pub(super) fn new() -> Option<Self> {
        let mut input = AudioStreamBasicDescription {
            mSampleRate: SAMPLE_RATE,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked,
            mBytesPerPacket: BYTES_PER_FRAME,
            mFramesPerPacket: 1,
            mBytesPerFrame: BYTES_PER_FRAME,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: i16::BITS,
            mReserved: 0,
        };
        let mut output = AudioStreamBasicDescription {
            mSampleRate: SAMPLE_RATE,
            mFormatID: kAudioFormatOpus,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: FRAMES_PER_PACKET as u32,
            mBytesPerFrame: 0,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        let mut converter = ptr::null_mut();
        // SAFETY: all three pointers outlive the call.
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&mut input),
                NonNull::from(&mut output),
                NonNull::from(&mut converter),
            )
        };
        if status != 0 || converter.is_null() {
            return None;
        }
        let mut encoder = Self {
            converter,
            pcm: Vec::with_capacity(FRAMES_PER_PACKET * CHANNELS),
            packet: Vec::new(),
        };
        encoder.set(
            kAudioCodecPropertyPacketSizeLimitForVBR,
            AUDIO_MAX_PAYLOAD as u32 * 8,
        )?;
        encoder.set(kAudioConverterEncodeBitRate, BITRATE_BPS)?;
        encoder.packet = vec![0; encoder.max_packet_size()?];
        Some(encoder)
    }

    fn set(&self, property: AudioConverterPropertyID, mut value: u32) -> Option<()> {
        let value = NonNull::from(&mut value).cast();
        // SAFETY: `value` points to the four bytes announced, for the duration of the call.
        let status = unsafe { AudioConverterSetProperty(self.converter, property, 4, value) };
        (status == 0).then_some(())
    }

    fn max_packet_size(&self) -> Option<usize> {
        let (mut size, mut value) = (4u32, 0u32);
        // SAFETY: `value` has room for the four bytes announced in `size`.
        let status = unsafe {
            AudioConverterGetProperty(
                self.converter,
                kAudioConverterPropertyMaximumOutputPacketSize,
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast(),
            )
        };
        (status == 0 && value > 0).then_some(value as usize)
    }

    /// Takes interleaved samples in pieces of any size and hands out each finished packet.
    pub(super) fn push(&mut self, mut samples: &[i16], mut on_packet: impl FnMut(&[u8])) {
        const PACKET_SAMPLES: usize = FRAMES_PER_PACKET * CHANNELS;
        samples = &samples[..samples.len() / CHANNELS * CHANNELS];
        while !samples.is_empty() {
            let (now, later) = samples.split_at(samples.len().min(PACKET_SAMPLES - self.pcm.len()));
            self.pcm.extend_from_slice(now);
            samples = later;
            if self.pcm.len() == PACKET_SAMPLES {
                if let Some(packet) = self.encode() {
                    on_packet(packet);
                }
                self.pcm.clear();
            }
        }
    }

    fn encode(&mut self) -> Option<&[u8]> {
        let mut source = PacketSource {
            samples: self.pcm.as_mut_ptr(),
            frames_left: FRAMES_PER_PACKET,
        };
        let mut packets = 1;
        let mut description = AudioStreamPacketDescription {
            mStartOffset: 0,
            mVariableFramesInPacket: 0,
            mDataByteSize: 0,
        };
        let mut output = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: CHANNELS as u32,
                mDataByteSize: self.packet.len() as u32,
                mData: self.packet.as_mut_ptr().cast(),
            }],
        };
        // SAFETY: `source`, the output buffer and the out-parameters outlive the call, which uses
        // `provide_samples` only while it runs.
        let status = unsafe {
            AudioConverterFillComplexBuffer(
                self.converter,
                Some(provide_samples),
                (&raw mut source).cast(),
                NonNull::from(&mut packets),
                NonNull::from(&mut output),
                &mut description,
            )
        };
        let length = description.mDataByteSize as usize;
        let encoded = (status == 0 || status == NO_MORE_AUDIO) && packets > 0;
        (encoded && (1..=AUDIO_MAX_PAYLOAD).contains(&length))
            .then(|| self.packet.get(..length))
            .flatten()
    }
}

struct PacketSource {
    samples: *mut i16,
    frames_left: usize,
}

/// The converter's input callback.
unsafe extern "C-unwind" fn provide_samples(
    _converter: AudioConverterRef,
    packets: NonNull<u32>,
    data: NonNull<AudioBufferList>,
    _descriptions: *mut *mut AudioStreamPacketDescription,
    source: *mut c_void,
) -> i32 {
    // SAFETY: `encode` passes a `PacketSource` that outlives the conversion; the converter passes
    // valid pointers for the rest.
    unsafe {
        let Some(source) = source.cast::<PacketSource>().as_mut() else {
            return PARAM_ERROR;
        };
        let frames = source.frames_left.min(packets.read() as usize);
        packets.write(frames as u32);
        if frames == 0 {
            return NO_MORE_AUDIO;
        }
        (*data.as_ptr()).mNumberBuffers = 1;
        (*data.as_ptr()).mBuffers[0] = AudioBuffer {
            mNumberChannels: CHANNELS as u32,
            mDataByteSize: frames as u32 * BYTES_PER_FRAME,
            mData: source.samples.cast(),
        };
        source.samples = source.samples.add(frames * CHANNELS);
        source.frames_left -= frames;
    }
    0
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;

    /// One 20 ms frame of the original's audio contract test: tones, noise, silence and clicks.
    fn contract_frame(frame: usize, random: &mut u64) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(FRAMES_PER_PACKET * CHANNELS);
        for i in 0..FRAMES_PER_PACKET {
            let t = (frame * FRAMES_PER_PACKET + i) as f64 / SAMPLE_RATE;
            for channel in 0..CHANNELS {
                *random ^= *random << 13;
                *random ^= *random >> 7;
                *random ^= *random << 17;
                let noise = f64::from(*random as i16) / 32768.0;
                let frequency = 210.0 + channel as f64 * 123.0 + t * 170.0;
                let tone: f64 = (1..=8)
                    .map(f64::from)
                    .map(|h| (TAU * frequency * h * t).sin() / h)
                    .sum();
                let impulse = if i < 4 && frame % 3 == 0 { 0.8 } else { 0.0 };
                let signal = match (frame / 100) % 6 {
                    0 => (TAU * [440.0, 660.0][channel] * t).sin() * 0.8,
                    1 if frame % 10 < 5 => 0.0,
                    1 => noise * 0.7,
                    2 => tone * 0.35,
                    3 => noise * 0.8,
                    4 => impulse,
                    _ => noise * 0.2 + tone * 0.2 + impulse,
                };
                pcm.push((signal.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
        }
        pcm
    }

    #[test]
    fn every_20_ms_of_stereo_sound_becomes_one_packet_that_fits() {
        let mut encoder = OpusEncoder::new().unwrap();
        encoder.push(&[0; FRAMES_PER_PACKET * CHANNELS], |_| {});
        let mut random = 0x7620_408e_1234_abcd;
        let (mut count, mut largest) = (0, 0);
        for frame in 0..600 {
            encoder.push(&contract_frame(frame, &mut random), |packet| {
                count += 1;
                largest = largest.max(packet.len());
            });
        }
        assert_eq!(count, 600);
        assert!(
            largest <= AUDIO_MAX_PAYLOAD && largest + 22 <= 1240,
            "{largest}"
        );
    }

    #[test]
    fn pieces_of_any_size_add_up_to_packets() {
        let mut encoder = OpusEncoder::new().unwrap();
        let mut count = 0;
        for _ in 0..FRAMES_PER_PACKET {
            encoder.push(&[100; 6], |_| count += 1);
        }
        assert_eq!(count, 3);
        encoder.push(&[], |_| count += 1);
        encoder.push(&[1], |_| count += 1);
        assert_eq!(count, 3);
    }
}
