//! The part of the WebRTC engine a session uses, behind a trait so tests can stand in for it.

use std::sync::Arc;

use remota_rtc::{Config, Engine, Events, Result, Stats, VideoFrame};

pub(super) const MAX_BITRATE_BPS: u32 = 25_000_000;
pub(super) const MIN_BITRATE_BPS: u32 = 300_000;
const MTU: u16 = 1200;

pub(super) trait RtcLink: Send + Sync {
    fn set_preferred_codec(&self, codec: &str);
    fn set_tailscale_only(&self, enabled: bool);
    fn set_bitrate_limits(&self, min_bps: u32, max_bps: u32);
    fn handle_offer(&self, sdp: &str, host_ips: &[String]) -> Result<String>;
    fn renegotiate_offer(&self, sdp: &str, host_ips: &[String]) -> Result<String>;
    fn send_text(&self, text: &str) -> Result<()>;
    fn send_binary(&self, data: &[u8]) -> Result<()>;
    fn send_audio(&self, opus: &[u8], rtp_timestamp: u32) -> Result<()>;
    fn send_video(&self, frame: &VideoFrame<'_>) -> Result<usize>;
    fn stats(&self) -> Stats;
    /// Never called from one of the link's own events.
    fn close(&self);
}

pub(super) type LinkFactory =
    Box<dyn Fn(Arc<dyn Events>) -> Result<Arc<dyn RtcLink>> + Send + Sync>;

pub(super) fn engine_factory() -> LinkFactory {
    Box::new(|events| {
        let config = Config {
            max_bitrate_bps: MAX_BITRATE_BPS,
            min_bitrate_bps: MIN_BITRATE_BPS,
            mtu: MTU,
            tailscale_only: true,
        };
        Ok(Arc::new(Engine::new(config, events)?))
    })
}

impl RtcLink for Engine {
    fn set_preferred_codec(&self, codec: &str) {
        self.set_preferred_codec(Some(codec));
    }

    fn set_tailscale_only(&self, enabled: bool) {
        self.set_tailscale_only(enabled);
    }

    fn set_bitrate_limits(&self, min_bps: u32, max_bps: u32) {
        self.set_bitrate_limits(min_bps, max_bps);
    }

    fn handle_offer(&self, sdp: &str, host_ips: &[String]) -> Result<String> {
        self.handle_offer(sdp, host_ips)
    }

    fn renegotiate_offer(&self, sdp: &str, host_ips: &[String]) -> Result<String> {
        self.renegotiate_offer(sdp, host_ips)
    }

    fn send_text(&self, text: &str) -> Result<()> {
        self.send_datachannel_text(text)
    }

    fn send_binary(&self, data: &[u8]) -> Result<()> {
        self.send_datachannel_binary(data)
    }

    fn send_audio(&self, opus: &[u8], rtp_timestamp: u32) -> Result<()> {
        self.send_audio_packet(opus, rtp_timestamp)
    }

    fn send_video(&self, frame: &VideoFrame<'_>) -> Result<usize> {
        self.send_video_frame(frame)
    }

    fn stats(&self) -> Stats {
        self.stats()
    }

    fn close(&self) {
        self.close();
    }
}
