//! Writes the SDP answer to an [`Offer`]: one video stream, optional audio and data channel, and
//! this host's addresses as ICE candidates.

use std::fmt::{self, Write};
use std::net::Ipv6Addr;

use remota_core::brand;

use crate::VideoCodec;
use crate::sdp::{
    AudioOffer, Direction, MediaSection, Offer, PLAYOUT_DELAY_URI, SdpError, TWCC_URI, VideoOffer,
    fmtp_tokens,
};

const CNAME: &str = brand::SERVICE_ID;
const VIDEO_MSID: &str = "desktop-video screen";
const AUDIO_MSID: &str = "desktop-audio system-audio";
const DEFAULT_OPUS_FMTP: &str = "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1";
/// Type preference 126 (host) and the highest local preference; each further address is lower.
const FIRST_CANDIDATE_PRIORITY: u32 = 2_122_260_223;
/// Port 9 (discard) marks a section whose real address is not known yet.
const PLACEHOLDER_PORT: u16 = 9;
const MIN_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy)]
pub struct AnswerParams<'a> {
    pub offer: &'a Offer,
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    /// SHA-256, hex with colons.
    pub local_fingerprint: &'a str,
    pub is_dtls_server: bool,
    pub video_ssrc: u32,
    /// 0 leaves RTX out.
    pub rtx_ssrc: u32,
    /// 0 refuses audio.
    pub audio_ssrc: u32,
    pub accept_audio: bool,
    pub accept_application: bool,
    /// Must grow with every answer in a session; the first is 2.
    pub sdp_version: u32,
    /// 0 if there is no socket yet.
    pub local_port: u16,
    /// The first is also the connection address.
    pub host_ips: &'a [String],
}

/// Returns the answer, which is always shorter than `capacity` bytes.
pub fn generate_answer(params: &AnswerParams<'_>, capacity: usize) -> Result<String, SdpError> {
    let primary_ip = params.host_ips.first().ok_or(SdpError::NoHostAddress)?;
    let mut writer = Writer {
        params,
        out: String::new(),
        primary_ip,
        port: match params.local_port {
            0 => PLACEHOLDER_PORT,
            port => port,
        },
        wrote_candidates: false,
    };
    writer.session();
    for (index, section) in params.offer.sections.iter().enumerate() {
        writer.section(index, section);
    }
    if capacity < MIN_CAPACITY || writer.out.len() >= capacity {
        return Err(SdpError::AnswerTooLong);
    }
    Ok(writer.out)
}

/// How the answer treats one offered section.
enum Reply<'a> {
    Video(&'a VideoOffer),
    Audio(&'a AudioOffer, u8),
    /// The peer does not want audio now; the section stays in the bundle for later.
    InactiveAudio(&'a AudioOffer),
    Application {
        mid: &'a str,
        sctp_port: u16,
    },
    Rejected,
}

impl Reply<'_> {
    fn mid(&self) -> Option<&str> {
        match self {
            Self::Video(video) => Some(&video.mid),
            Self::Audio(audio, _) | Self::InactiveAudio(audio) => Some(&audio.mid),
            Self::Application { mid, .. } => Some(mid),
            Self::Rejected => None,
        }
    }
}

impl<'a> AnswerParams<'a> {
    fn reply(&self, index: usize) -> Reply<'a> {
        let offer = self.offer;
        if index == offer.video.section {
            return Reply::Video(&offer.video);
        }
        if let Some(audio) = offer.audio.as_ref().filter(|a| a.section == index) {
            return self.audio_reply(audio);
        }
        match &offer.application {
            Some(app) if app.section == index && self.accept_application => Reply::Application {
                mid: &app.mid,
                sctp_port: app.sctp_port,
            },
            _ => Reply::Rejected,
        }
    }

    fn audio_reply(&self, audio: &'a AudioOffer) -> Reply<'a> {
        let direction = self.offer.sections.get(audio.section).map(|s| s.direction);
        match (direction, audio.pt) {
            (Some(Direction::Inactive | Direction::SendOnly), _) => Reply::InactiveAudio(audio),
            (Some(_), Some(pt)) if self.accept_audio && self.audio_ssrc != 0 => {
                Reply::Audio(audio, pt)
            }
            _ => Reply::Rejected,
        }
    }

    /// The accepted mids in the offer's own order (RFC 8843 section 7.3.1), then any it left out.
    fn bundle_mids(&self) -> String {
        let replies: Vec<_> = (0..self.offer.sections.len())
            .map(|i| self.reply(i))
            .collect();
        let mut accepted: Vec<&str> = replies.iter().filter_map(Reply::mid).collect();
        let mut ordered = Vec::with_capacity(accepted.len());
        for mid in &self.offer.bundle_mids {
            if let Some(position) = accepted.iter().position(|a| a == mid) {
                ordered.push(accepted.remove(position));
            }
        }
        ordered.append(&mut accepted);
        ordered.join(" ")
    }
}

struct Writer<'a> {
    params: &'a AnswerParams<'a>,
    out: String,
    primary_ip: &'a str,
    port: u16,
    wrote_candidates: bool,
}

impl Writer<'_> {
    fn line(&mut self, line: fmt::Arguments<'_>) {
        // INFALLIBLE: writing to a String cannot fail.
        let _ = self.out.write_fmt(line);
        self.out.push_str("\r\n");
    }

    fn session(&mut self) {
        let version = self.params.sdp_version.max(2);
        let bundle_mids = self.params.bundle_mids();
        self.line(format_args!("v=0"));
        self.line(format_args!("o=- 4219847261 {version} IN IP4 127.0.0.1"));
        self.line(format_args!("s=-"));
        self.line(format_args!("t=0 0"));
        self.line(format_args!("a=group:BUNDLE {bundle_mids}"));
        self.line(format_args!("a=extmap-allow-mixed"));
        self.line(format_args!(
            "a=msid-semantic: WMS desktop-video desktop-audio"
        ));
    }

    fn section(&mut self, index: usize, section: &MediaSection) {
        match self.params.reply(index) {
            Reply::Video(video) => self.video(video, section.direction),
            Reply::Audio(audio, pt) => self.audio(audio, pt),
            Reply::InactiveAudio(audio) => self.inactive_audio(audio, section),
            Reply::Application { mid, sctp_port } => self.application(mid, sctp_port),
            Reply::Rejected => self.rejected(index, section),
        }
    }

    fn video(&mut self, video: &VideoOffer, direction: Direction) {
        let (port, pt, ssrc) = (self.port, video.pt, self.params.video_ssrc);
        let rtx = video.rtx_pt.filter(|_| self.params.rtx_ssrc != 0);
        match rtx {
            Some(rtx_pt) => {
                self.line(format_args!(
                    "m=video {port} UDP/TLS/RTP/SAVPF {pt} {rtx_pt}"
                ));
            }
            None => self.line(format_args!("m=video {port} UDP/TLS/RTP/SAVPF {pt}")),
        }
        self.transport(&video.mid, true);
        let direction = if direction.peer_receives() {
            "sendonly"
        } else {
            "inactive"
        };
        self.line(format_args!("a={direction}"));
        self.line(format_args!("a=msid:{VIDEO_MSID}"));
        self.line(format_args!("a=rtcp-mux"));
        self.line(format_args!("a=rtcp-rsize"));
        self.video_codec(video, rtx.is_some());
        if let Some(rtx_pt) = rtx {
            let rtx_ssrc = self.params.rtx_ssrc;
            self.line(format_args!("a=rtpmap:{rtx_pt} rtx/90000"));
            self.line(format_args!("a=fmtp:{rtx_pt} apt={pt}"));
            self.line(format_args!("a=ssrc-group:FID {ssrc} {rtx_ssrc}"));
            self.ssrc(ssrc, VIDEO_MSID);
            self.ssrc(rtx_ssrc, VIDEO_MSID);
        } else {
            self.ssrc(ssrc, VIDEO_MSID);
        }
        for (id, uri) in [
            (video.playout_delay_ext_id, PLAYOUT_DELAY_URI),
            (video.twcc_ext_id, TWCC_URI),
        ] {
            if let Some(id) = id {
                self.line(format_args!("a=extmap:{id} {uri}"));
            }
        }
        self.candidates();
    }

    fn video_codec(&mut self, video: &VideoOffer, has_rtx: bool) {
        let (pt, feedback) = (video.pt, video.feedback);
        let codec = match video.codec {
            VideoCodec::H264 => "H264",
            VideoCodec::H265 => "H265",
        };
        self.line(format_args!("a=rtpmap:{pt} {codec}/90000"));
        for (offered, name) in [
            (feedback.ccm_fir, "ccm fir"),
            (feedback.nack_pli, "nack pli"),
            // Lost packets are only ever repaired over RTX.
            (feedback.nack && has_rtx, "nack"),
            (feedback.transport_cc, "transport-cc"),
        ] {
            if offered {
                self.line(format_args!("a=rtcp-fb:{pt} {name}"));
            }
        }
        let fmtp = match video.codec {
            VideoCodec::H264 => format!(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={}",
                video.h264_profile_level_id
            ),
            VideoCodec::H265 => h265_fmtp(&video.fmtp),
        };
        if !fmtp.is_empty() {
            self.line(format_args!("a=fmtp:{pt} {fmtp}"));
        }
    }

    fn audio(&mut self, audio: &AudioOffer, pt: u8) {
        let (port, fmtp) = (self.port, opus_fmtp(&audio.fmtp));
        self.line(format_args!("m=audio {port} UDP/TLS/RTP/SAVPF {pt}"));
        self.transport(&audio.mid, true);
        self.line(format_args!("a=sendonly"));
        self.line(format_args!("a=msid:{AUDIO_MSID}"));
        self.line(format_args!("a=rtcp-mux"));
        self.line(format_args!("a=rtpmap:{pt} opus/48000/2"));
        self.line(format_args!("a=fmtp:{pt} {fmtp}"));
        self.ssrc(self.params.audio_ssrc, AUDIO_MSID);
        self.candidates();
    }

    fn inactive_audio(&mut self, audio: &AudioOffer, section: &MediaSection) {
        let (port, proto) = (self.port, &section.proto);
        match audio.pt {
            Some(pt) => self.line(format_args!("m=audio {port} {proto} {pt}")),
            None => self.line(format_args!("m=audio {port} {proto} {}", section.first_fmt)),
        }
        self.transport(&audio.mid, true);
        self.line(format_args!("a=inactive"));
        self.line(format_args!("a=rtcp-mux"));
        if let Some(pt) = audio.pt {
            self.line(format_args!("a=rtpmap:{pt} opus/48000/2"));
        }
        self.candidates();
    }

    fn application(&mut self, mid: &str, sctp_port: u16) {
        let port = self.port;
        self.line(format_args!(
            "m=application {port} UDP/DTLS/SCTP webrtc-datachannel"
        ));
        self.transport(mid, false);
        self.line(format_args!("a=sctp-port:{sctp_port}"));
        self.line(format_args!(
            "a=max-message-size:{}",
            crate::DATACHANNEL_MAX_MESSAGE
        ));
        self.candidates();
    }

    fn rejected(&mut self, index: usize, section: &MediaSection) {
        let MediaSection {
            kind,
            proto,
            first_fmt,
            mid,
            ..
        } = section;
        self.line(format_args!("m={kind} 0 {proto} {first_fmt}"));
        self.line(format_args!("c=IN IP4 0.0.0.0"));
        if mid.is_empty() {
            self.line(format_args!("a=mid:{index}"));
        } else {
            self.line(format_args!("a=mid:{mid}"));
        }
        self.line(format_args!("a=inactive"));
    }

    fn transport(&mut self, mid: &str, has_rtcp: bool) {
        let AnswerParams {
            local_ufrag,
            local_pwd,
            local_fingerprint,
            ..
        } = *self.params;
        let (ip, port) = (self.primary_ip, self.port);
        let family = if ip.parse::<Ipv6Addr>().is_ok() {
            "IP6"
        } else {
            "IP4"
        };
        let setup = if self.params.is_dtls_server {
            "passive"
        } else {
            "active"
        };
        self.line(format_args!("c=IN {family} {ip}"));
        if has_rtcp {
            self.line(format_args!("a=rtcp:{port} IN {family} {ip}"));
        }
        self.line(format_args!("a=ice-ufrag:{local_ufrag}"));
        self.line(format_args!("a=ice-pwd:{local_pwd}"));
        self.line(format_args!("a=ice-options:trickle"));
        self.line(format_args!("a=fingerprint:sha-256 {local_fingerprint}"));
        self.line(format_args!("a=setup:{setup}"));
        self.line(format_args!("a=mid:{mid}"));
    }

    fn ssrc(&mut self, ssrc: u32, msid: &str) {
        self.line(format_args!("a=ssrc:{ssrc} cname:{CNAME}"));
        self.line(format_args!("a=ssrc:{ssrc} msid:{msid}"));
    }

    /// Bundled sections share one transport, so only the first accepted one lists it.
    fn candidates(&mut self) {
        if !self.wrote_candidates {
            self.wrote_candidates = true;
            let port = self.port;
            for (i, ip) in self
                .params
                .host_ips
                .iter()
                .enumerate()
                .filter(|(_, ip)| !ip.is_empty())
            {
                let foundation = i + 1;
                let priority = FIRST_CANDIDATE_PRIORITY.wrapping_sub((i as u32).wrapping_mul(256));
                self.line(format_args!(
                    "a=candidate:{foundation} 1 udp {priority} {ip} {port} typ host generation 0"
                ));
            }
        }
        self.line(format_args!("a=end-of-candidates"));
    }
}

/// Echoes the offered parameters, but promises that NAL units are sent in decoding order.
fn h265_fmtp(offered: &str) -> String {
    let tokens: Vec<&str> = fmtp_tokens(offered)
        .map(|t| {
            if has_name(t, "sprop-max-don-diff=") {
                "sprop-max-don-diff=0"
            } else {
                t
            }
        })
        .collect();
    tokens.join(";")
}

/// Echoes the offered parameters and announces a stereo stream. A browser that asked for
/// `stereo=0` keeps it.
fn opus_fmtp(offered: &str) -> String {
    let (mut has_stereo, mut has_sprop_stereo) = (false, false);
    let mut tokens = Vec::new();
    for token in fmtp_tokens(offered) {
        if has_name(token, "sprop-stereo=") {
            if !std::mem::replace(&mut has_sprop_stereo, true) {
                tokens.push("sprop-stereo=1");
            }
        } else if !has_name(token, "stereo=") || !std::mem::replace(&mut has_stereo, true) {
            tokens.push(token);
        }
    }
    if tokens.is_empty() {
        return DEFAULT_OPUS_FMTP.to_owned();
    }
    if !has_stereo {
        tokens.push("stereo=1");
    }
    if !has_sprop_stereo {
        tokens.push("sprop-stereo=1");
    }
    tokens.join(";")
}

fn has_name(token: &str, name: &str) -> bool {
    token
        .as_bytes()
        .get(..name.len())
        .is_some_and(|t| t.eq_ignore_ascii_case(name.as_bytes()))
}
