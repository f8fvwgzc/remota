//! A small WebRTC engine that sends one desktop to one browser: host ICE, DTLS-SRTP, RTP/RTCP
//! with NACK/RTX and transport-wide congestion control, and one SCTP data channel.
//!
//! Every [`Engine`] method takes `&self` and may be called from any thread. [`Events`] are
//! delivered on the engine's I/O thread and must return quickly. They may call back into the
//! engine, but must not keep it alive: an engine that owns its events, which own the engine, is
//! never dropped, and runs until [`Engine::close`].

mod bwe;
mod crypto;
mod dtls;
mod engine;
mod rtp;
mod sctp;
mod sdp;
mod sdp_answer;
mod slab;
mod srtp;
mod stun;

use std::fmt;

pub use engine::Engine;

/// The protocol layers, for the loopback client in this crate's own tests.
#[cfg(feature = "internals")]
#[doc(hidden)]
pub mod internals {
    pub use crate::crypto::{hmac_sha1, random_bytes};
    pub use crate::dtls::{Dtls, DtlsError, Progress, Role};
    pub use crate::sctp::{Association, Config as SctpConfig, DataChannel, Event};
    pub use crate::srtp::{RTCP_TRAILER_LEN, Srtp, SrtpKeys};
    pub use crate::stun::{
        Credentials, PacketKind, StunMessage, Transaction, classify_packet, handle_packet,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoCodec {
    #[default]
    H264,
    H265,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub max_bitrate_bps: u32,
    pub min_bitrate_bps: u32,
    pub mtu: u16,
    /// Refuse every peer address outside Tailscale's ranges.
    pub tailscale_only: bool,
}

pub trait Events: Send + Sync {
    fn on_connected(&self);
    fn on_disconnected(&self);
    fn on_request_keyframe(&self);
    fn on_target_bitrate(&self, bitrate_bps: u32);
    fn on_datachannel_open(&self, label: &str);
    fn on_datachannel_message(&self, data: &[u8]);
}

/// One encoded access unit. Parameter sets are empty when the encoder did not supply them.
#[derive(Debug, Clone, Copy, Default)]
pub struct VideoFrame<'a> {
    pub codec: VideoCodec,
    pub data: &'a [u8],
    /// 4-byte big-endian length prefixes (AVCC/HVCC) rather than Annex B start codes.
    pub is_avcc: bool,
    pub rtp_timestamp_90khz: u32,
    pub is_keyframe: bool,
    pub vps: &'a [u8],
    pub sps: &'a [u8],
    pub pps: &'a [u8],
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub connected: bool,
    pub ice_connected: bool,
    pub dtls_connected: bool,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub frames_sent: u64,
    pub keyframes_sent: u64,
    pub pli_count: u64,
    pub fir_count: u64,
    pub nack_count: u64,
    pub retransmitted_packets_sent: u64,
    pub retransmitted_bytes_sent: u64,
    pub rtcp_sr_sent: u64,
    pub rtcp_rr_received: u64,
    pub slab_drops: u64,
    pub audio_packets_sent: u64,
    pub audio_bytes_sent: u64,
    pub rtt_ms: f64,
    pub available_outgoing_bitrate_bps: u32,
    pub target_bitrate_bps: u32,
    pub negotiated_codec: VideoCodec,
    pub negotiated_video_pt: u8,
    pub negotiated_rtx_pt: u8,
    pub negotiated_twcc_ext_id: u8,
    pub negotiated_audio_pt: u8,
    pub audio_enabled: bool,
    pub audio_stereo: bool,
    pub sctp_connected: bool,
    pub datachannel_open: bool,
    pub negotiated_profile_level_id: String,
    pub negotiated_fmtp: String,
    pub negotiated_h265_profile_id: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcError(pub String);

impl fmt::Display for RtcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RtcError {}

pub type Result<T> = std::result::Result<T, RtcError>;

/// Largest Opus packet [`Engine::send_audio_packet`] accepts.
pub const AUDIO_MAX_PAYLOAD: usize = 1200;
/// Largest data channel message, in either direction.
pub const DATACHANNEL_MAX_MESSAGE: usize = 262_144;
