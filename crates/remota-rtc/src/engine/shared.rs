//! What the I/O thread shares with the threads that call [`Engine`](crate::Engine), and the
//! sending half of the public interface.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;

use super::os::Waker;
use crate::rtp::{PacketSink, PacketizeError, RtpSender};
use crate::sctp::{DataChannel, SendError};
use crate::slab::{SLAB_SLOTS, SLOT_SIZE, Slab, WriteSlot};
use crate::{
    AUDIO_MAX_PAYLOAD, DATACHANNEL_MAX_MESSAGE, Events, Result, RtcError, Stats, VideoFrame,
};

const AUDIO_QUEUE: usize = 64;
/// Kept free in each slot for the SRTP trailer.
const SLOT_RESERVE: usize = 32;
pub const MAX_PACKET: usize = SLOT_SIZE - SLOT_RESERVE;

pub struct Shared {
    pub events: Arc<dyn Events>,
    pub waker: Arc<Waker>,
    pub stop: AtomicBool,
    pub tailscale_only: AtomicBool,
    pub ice_connected: AtomicBool,
    /// Whether the DTLS handshake is done and the connection is alive.
    pub connected: AtomicBool,
    pub video_enabled: AtomicBool,
    pub audio: Mutex<Audio>,
    pub video: Mutex<RtpSender>,
    pub slab: Slab,
    /// A frame was lost before it was sent, so that the encoder must start over once there is
    /// room.
    pub keyframe_pending: AtomicBool,
    /// A frame came that would not fit even into an empty slab.
    pub frame_too_large: AtomicBool,
    pub limits: Mutex<Limits>,
    pub data_channel: OnceLock<DataChannel>,
    pub max_message: AtomicUsize,
    pub stats: Mutex<Stats>,
}

#[derive(Default)]
pub struct Audio {
    /// `None` while the peer wants no audio.
    pub format: Option<AudioFormat>,
    pub queue: VecDeque<AudioPacket>,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioFormat {
    pub pt: u8,
    pub stereo: bool,
}

pub struct AudioPacket {
    pub opus: Vec<u8>,
    pub rtp_timestamp: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub min_bps: u32,
    pub max_bps: u32,
    /// Set until the I/O thread has seen the change.
    pub changed: bool,
}

impl Shared {
    pub fn new(
        events: Arc<dyn Events>,
        waker: Arc<Waker>,
        limits: Limits,
        tailscale_only: bool,
        video: RtpSender,
    ) -> Self {
        Self {
            events,
            waker,
            stop: AtomicBool::new(false),
            tailscale_only: AtomicBool::new(tailscale_only),
            ice_connected: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            video_enabled: AtomicBool::new(false),
            audio: Mutex::default(),
            video: Mutex::new(video),
            slab: Slab::new(),
            keyframe_pending: AtomicBool::new(false),
            frame_too_large: AtomicBool::new(false),
            limits: Mutex::new(limits),
            data_channel: OnceLock::new(),
            max_message: AtomicUsize::new(DATACHANNEL_MAX_MESSAGE),
            stats: Mutex::default(),
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn is_ice_connected(&self) -> bool {
        self.ice_connected.load(Ordering::Acquire)
    }

    pub fn is_tailscale_only(&self) -> bool {
        self.tailscale_only.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> Stats {
        let mut stats = self.stats.lock().clone();
        stats.connected = self.is_connected();
        stats.dtls_connected = stats.connected;
        stats.ice_connected = self.is_ice_connected();
        stats.slab_drops = self.slab.drops();
        if let Some(format) = self.audio.lock().format {
            stats.audio_enabled = true;
            stats.negotiated_audio_pt = format.pt;
            stats.audio_stereo = format.stereo;
        }
        if let Some(channel) = self.data_channel.get() {
            stats.sctp_connected = channel.is_established();
            stats.datachannel_open = channel.is_open();
        }
        stats
    }

    pub fn set_limits(&self, min_bps: u32, max_bps: u32) {
        let mut limits = self.limits.lock();
        if min_bps > 0 {
            limits.min_bps = min_bps;
        }
        if max_bps > 0 {
            limits.max_bps = max_bps;
        }
        limits.changed = true;
        drop(limits);
        self.waker.wake();
    }

    pub fn send_audio(&self, opus: &[u8], rtp_timestamp: u32) -> Result<()> {
        if opus.is_empty() || opus.len() > AUDIO_MAX_PAYLOAD {
            return Err(error("audio packet is empty or too long"));
        }
        if !self.is_connected() {
            return Ok(());
        }
        let mut audio = self.audio.lock();
        if audio.format.is_none() {
            return Ok(());
        }
        if audio.queue.len() >= AUDIO_QUEUE {
            return Err(error("audio send queue is full"));
        }
        audio.queue.push_back(AudioPacket {
            opus: opus.to_vec(),
            rtp_timestamp,
        });
        drop(audio);
        self.waker.wake();
        Ok(())
    }

    /// Queues a whole frame or, if there is no room for all of it, nothing.
    pub fn send_video(&self, frame: &VideoFrame<'_>, now_ms: u64) -> Result<usize> {
        if frame.data.is_empty() {
            return Err(error("video frame is empty"));
        }
        if !self.is_connected() || !self.video_enabled.load(Ordering::Acquire) {
            return Ok(0);
        }

        let mut sender = self.video.lock();
        let needed = sender.packet_count(frame);
        if needed > SLAB_SLOTS.saturating_sub(self.slab.used()) {
            drop(sender);
            self.slab.add_drops(1);
            if needed > SLAB_SLOTS {
                self.frame_too_large.store(true, Ordering::Release);
            }
            self.lose_frame();
            return Err(error("video send queue is full"));
        }
        if frame.is_keyframe {
            self.keyframe_pending.store(false, Ordering::Release);
        }
        let mut sink = SlabSink {
            shared: self,
            slot: None,
            hdr_len: sender.header_len() as u8,
            twcc_offset: sender.twcc_offset(),
            now_ms,
            queued: 0,
        };
        let result = sender.packetize(frame, &mut sink);
        let queued = sink.queued;
        if matches!(result, Ok(1..)) {
            sender.last_rtp_mono_ms = now_ms;
        }
        drop(sender);

        let Ok(packets) = result else {
            self.lose_frame();
            return Err(error("video frame could not be queued"));
        };
        if queued > 0 {
            let mut stats = self.stats.lock();
            stats.frames_sent += 1;
            stats.keyframes_sent += u64::from(frame.is_keyframe);
            drop(stats);
            self.waker.wake();
        }
        Ok(packets)
    }

    fn lose_frame(&self) {
        self.keyframe_pending.store(true, Ordering::Release);
        self.waker.wake();
    }

    /// Lets `send` queue a message of `len` bytes, if it may be sent now.
    pub fn send_message(
        &self,
        len: usize,
        send: impl FnOnce(&DataChannel) -> std::result::Result<(), SendError>,
    ) -> Result<()> {
        let channel = self
            .data_channel
            .get()
            .ok_or_else(|| error("no data channel was negotiated"))?;
        if len > self.max_message.load(Ordering::Acquire) {
            return Err(SendError::TooLong.into());
        }
        if !self.is_connected() {
            return Err(error("not connected"));
        }
        send(channel)?;
        self.waker.wake();
        Ok(())
    }
}

fn error(text: &str) -> RtcError {
    RtcError(text.to_owned())
}

impl From<SendError> for RtcError {
    fn from(error: SendError) -> Self {
        Self(error.to_string())
    }
}

/// Puts one frame's packets on the slab.
struct SlabSink<'a> {
    shared: &'a Shared,
    slot: Option<WriteSlot<'a>>,
    hdr_len: u8,
    twcc_offset: u8,
    now_ms: u64,
    queued: usize,
}

impl PacketSink for SlabSink<'_> {
    fn acquire(&mut self) -> Option<&mut [u8]> {
        self.slot = self.shared.slab.acquire_write();
        Some(&mut self.slot.as_mut()?.buf()[..MAX_PACKET])
    }

    fn commit(&mut self, len: usize) -> std::result::Result<(), PacketizeError> {
        let slot = self.slot.take().ok_or(PacketizeError)?;
        if len == 0 || len > MAX_PACKET {
            return Err(PacketizeError);
        }
        slot.commit(len as u16, self.hdr_len, self.twcc_offset, self.now_ms);
        self.queued += 1;
        // Often enough for the I/O thread to start early on a long frame.
        if self.queued == 1 || self.queued.is_multiple_of(32) {
            self.shared.waker.wake();
        }
        Ok(())
    }
}
