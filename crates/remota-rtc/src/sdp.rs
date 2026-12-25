//! Reads a browser's SDP offer into the few choices the engine makes from it.
//!
//! The length limits are part of the behaviour: values longer than their limit are cut, not
//! rejected, except for ICE credentials.

use std::error::Error;
use std::fmt;
use std::net::{IpAddr, SocketAddr};

use crate::{DATACHANNEL_MAX_MESSAGE, VideoCodec};

pub const MAX_CANDIDATES: usize = 16;
const MAX_SECTIONS: usize = 8;
const MAX_LINE: usize = 1023;
const MAX_ICE_CREDENTIAL: usize = 256;
const MAX_FMTP: usize = 127;
const MAX_FINGERPRINT: usize = 127;
const MAX_TOKEN: usize = 31;
const PAYLOAD_TYPES: usize = 128;
const DEFAULT_SCTP_PORT: u16 = 5000;
/// RFC 8841 section 6.1: what an offer without `a=max-message-size` means.
const DEFAULT_MAX_MESSAGE_SIZE: u32 = 65_536;

pub const PLAYOUT_DELAY_URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";
pub const TWCC_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdpError {
    /// Malformed, or without the video, credentials, fingerprint or codec a session needs.
    InvalidOffer,
    NoHostAddress,
    AnswerTooLong,
}

impl fmt::Display for SdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidOffer => "the SDP offer is invalid or has no usable video",
            Self::NoHostAddress => "no host address to answer with",
            Self::AnswerTooLong => "the SDP answer is too long",
        })
    }
}

impl Error for SdpError {}

/// The peer's DTLS role, from `a=setup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Setup {
    #[default]
    ActPass,
    Active,
    Passive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    SendRecv,
    RecvOnly,
    SendOnly,
    Inactive,
}

impl Direction {
    pub fn peer_receives(self) -> bool {
        matches!(self, Self::SendRecv | Self::RecvOnly)
    }
}

/// One `m=` line, kept so that the answer can mirror it in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSection {
    pub kind: String,
    pub proto: String,
    pub first_fmt: String,
    pub mid: String,
    pub port: u16,
    pub bundle_only: bool,
    pub direction: Direction,
}

/// The `a=rtcp-fb` messages the peer offered for the chosen payload type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Feedback {
    pub nack: bool,
    pub nack_pli: bool,
    pub ccm_fir: bool,
    pub transport_cc: bool,
}

impl Feedback {
    fn add(&mut self, name: &[u8]) {
        let name = name.trim_ascii_start();
        if name.eq_ignore_ascii_case(b"nack") {
            self.nack = true;
        } else if name.eq_ignore_ascii_case(b"nack pli") {
            self.nack_pli = true;
        } else if name.eq_ignore_ascii_case(b"ccm fir") {
            self.ccm_fir = true;
        } else if name.eq_ignore_ascii_case(b"transport-cc") {
            self.transport_cc = true;
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            nack: self.nack || other.nack,
            nack_pli: self.nack_pli || other.nack_pli,
            ccm_fir: self.ccm_fir || other.ccm_fir,
            transport_cc: self.transport_cc || other.transport_cc,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoOffer {
    /// Index into [`Offer::sections`].
    pub section: usize,
    pub mid: String,
    pub codec: VideoCodec,
    pub pt: u8,
    pub rtx_pt: Option<u8>,
    /// Empty unless the codec is H.264.
    pub h264_profile_level_id: String,
    /// 0 unless the codec is H.265.
    pub h265_profile_id: u8,
    pub fmtp: String,
    pub rtcp_mux: bool,
    pub feedback: Feedback,
    pub playout_delay_ext_id: Option<u8>,
    pub twcc_ext_id: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOffer {
    /// Index into [`Offer::sections`].
    pub section: usize,
    pub mid: String,
    /// The payload type of `opus/48000/2`, if it was offered.
    pub pt: Option<u8>,
    pub stereo: bool,
    pub fmtp: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationOffer {
    /// Index into [`Offer::sections`].
    pub section: usize,
    pub mid: String,
    pub sctp_port: u16,
    pub max_message_size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub remote_ufrag: String,
    pub remote_pwd: String,
    /// SHA-256, uppercase hex with colons.
    pub remote_fingerprint: String,
    pub remote_setup: Setup,
    pub video: VideoOffer,
    pub audio: Option<AudioOffer>,
    pub application: Option<ApplicationOffer>,
    pub sections: Vec<MediaSection>,
    pub bundle_mids: Vec<String>,
    /// UDP host candidates, in offer order.
    pub candidates: Vec<SocketAddr>,
}

impl Offer {
    pub fn video_send_enabled(&self) -> bool {
        self.peer_receives(self.video.section)
    }

    /// Whether the peer offered Opus and is willing to receive it.
    pub fn audio_send_enabled(&self) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|a| a.pt.is_some() && self.peer_receives(a.section))
    }

    fn peer_receives(&self, section: usize) -> bool {
        self.sections
            .get(section)
            .is_some_and(|s| s.direction.peer_receives())
    }
}

/// Parses an offer and picks one video payload type.
///
/// `preferred_codec` is `H265`/`HEVC`, optionally with a `-MAIN10` suffix; anything else means
/// H.264. Either codec is used when the preferred one was not offered.
pub fn parse_offer(sdp: &str, preferred_codec: Option<&str>) -> Result<Offer, SdpError> {
    let Layout {
        lines,
        sections,
        bundle_mids,
    } = Layout::read(sdp)?;
    let active = |s: &MediaSection| {
        // RFC 8843 section 7.2: port 0 rejects a section unless it is bundle-only.
        s.port > 0 || (s.bundle_only && !s.mid.is_empty() && bundle_mids.contains(&s.mid))
    };
    let first = |kind: &str| sections.iter().position(|s| s.kind == kind && active(s));
    let video_section = first("video").ok_or(SdpError::InvalidOffer)?;
    let audio_section = first("audio");
    let application_section = sections.iter().position(|s| {
        s.kind == "application"
            && active(s)
            && s.proto.eq_ignore_ascii_case("UDP/DTLS/SCTP")
            && s.first_fmt.eq_ignore_ascii_case("webrtc-datachannel")
    });

    let mut transport = Transport::default();
    let mut video = VideoAttributes::default();
    let mut audio = AudioAttributes::default();
    let mut application = ApplicationAttributes::default();
    for line in &lines {
        let in_video = line.section == Some(video_section);
        if transport.read(line, in_video)? || line.section.is_none() {
            continue;
        }
        if line.section == audio_section {
            audio.read(line.text);
        } else if line.section == application_section {
            application.read(line.text);
        } else if in_video {
            video.read(line.text);
        }
    }
    if transport.ufrag.is_empty() || transport.pwd.is_empty() || transport.fingerprint.is_empty() {
        return Err(SdpError::InvalidOffer);
    }

    let mid = |section: usize, default: &str| match sections[section].mid.as_str() {
        "" => default.to_owned(),
        mid => mid.to_owned(),
    };
    Ok(Offer {
        remote_ufrag: transport.ufrag,
        remote_pwd: transport.pwd,
        remote_fingerprint: transport.fingerprint,
        remote_setup: transport.setup,
        video: video.select(video_section, mid(video_section, "0"), preferred_codec)?,
        audio: audio_section.map(|s| audio.select(s, mid(s, "1"))),
        application: application_section.map(|s| ApplicationOffer {
            section: s,
            mid: mid(s, "2"),
            sctp_port: application.sctp_port,
            max_message_size: application.max_message_size,
        }),
        candidates: transport
            .candidates
            .into_iter()
            .map(|(_, addr)| addr)
            .collect(),
        sections,
        bundle_mids,
    })
}

/// The non-empty `;`-separated parts of an `a=fmtp` value, without surrounding blanks.
pub fn fmtp_tokens(fmtp: &str) -> impl Iterator<Item = &str> {
    fmtp.split(';')
        .map(|t| t.trim_matches([' ', '\t']))
        .filter(|t| !t.is_empty())
}

struct Line<'a> {
    /// Without the line ending and trailing blanks.
    full: &'a [u8],
    /// `full`, cut at [`MAX_LINE`].
    text: &'a [u8],
    /// The `m=` section the line belongs to; `None` at session level and after a bad `m=` line.
    section: Option<usize>,
}

struct Layout<'a> {
    lines: Vec<Line<'a>>,
    sections: Vec<MediaSection>,
    bundle_mids: Vec<String>,
}

impl<'a> Layout<'a> {
    fn read(sdp: &'a str) -> Result<Self, SdpError> {
        // The original took a C string, so a NUL ends the offer.
        let sdp = sdp.split('\0').next().unwrap_or_default().as_bytes();
        let mut layout = Self {
            lines: Vec::new(),
            sections: Vec::new(),
            bundle_mids: Vec::new(),
        };
        let mut session_direction = Direction::default();
        let mut section = None;
        for raw in sdp.split_inclusive(|&b| b == b'\n') {
            let raw = match raw.strip_suffix(b"\n") {
                Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
                None => raw,
            };
            if raw.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
                return Err(SdpError::InvalidOffer);
            }
            let full = trim_end(raw);
            let text = cut(full, MAX_LINE);
            if let Some(media) = text.strip_prefix(b"m=") {
                section = layout.add_section(media, session_direction);
            } else if let Some(index) = section {
                layout.sections[index].read(text);
            } else if let Some(mids) = text.strip_prefix(b"a=group:BUNDLE ") {
                layout.add_bundle_mids(mids);
            } else if let Some(direction) = parse_direction(text) {
                session_direction = direction;
            }
            layout.lines.push(Line {
                full,
                text,
                section,
            });
        }
        Ok(layout)
    }

    fn add_section(&mut self, media: &[u8], direction: Direction) -> Option<usize> {
        if self.sections.len() >= MAX_SECTIONS {
            return None;
        }
        let mut scan = Scanner(media);
        let kind = scan.word(15)?;
        let port = scan.uint()?;
        let proto = scan.word(MAX_TOKEN)?;
        let first_fmt = scan.word(MAX_TOKEN)?;
        self.sections.push(MediaSection {
            kind: text(kind),
            proto: text(proto),
            first_fmt: text(first_fmt),
            mid: String::new(),
            port: u16::try_from(port).unwrap_or(u16::MAX),
            bundle_only: false,
            direction,
        });
        Some(self.sections.len() - 1)
    }

    fn add_bundle_mids(&mut self, mids: &[u8]) {
        let room = MAX_SECTIONS - self.bundle_mids.len();
        let mids = mids.split(|&b| is_blank(b)).filter(|m| !m.is_empty());
        self.bundle_mids
            .extend(mids.take(room).map(|m| text(cut(m, MAX_TOKEN))));
    }
}

impl MediaSection {
    fn read(&mut self, line: &[u8]) {
        if let Some(mid) = line.strip_prefix(b"a=mid:") {
            self.mid = text(cut(mid, MAX_TOKEN));
        } else if line == b"a=bundle-only" {
            self.bundle_only = true;
        } else if let Some(direction) = parse_direction(line) {
            self.direction = direction;
        }
    }
}

fn parse_direction(line: &[u8]) -> Option<Direction> {
    match line {
        b"a=sendrecv" => Some(Direction::SendRecv),
        b"a=recvonly" => Some(Direction::RecvOnly),
        b"a=sendonly" => Some(Direction::SendOnly),
        b"a=inactive" => Some(Direction::Inactive),
        _ => None,
    }
}

/// Attributes that apply to the whole bundle. The first value wins, unless the video section
/// has its own.
#[derive(Default)]
struct Transport<'a> {
    ufrag: String,
    pwd: String,
    fingerprint: String,
    setup: Setup,
    /// With the address as written, which is how duplicates are told apart.
    candidates: Vec<(&'a [u8], SocketAddr)>,
}

impl<'a> Transport<'a> {
    /// Returns whether `line` was a transport attribute.
    fn read(&mut self, line: &Line<'a>, in_video: bool) -> Result<bool, SdpError> {
        if line.text.starts_with(b"a=ice-ufrag:") {
            if self.ufrag.is_empty() || in_video {
                self.ufrag = ice_credential(&line.full[b"a=ice-ufrag:".len()..])?;
            }
        } else if line.text.starts_with(b"a=ice-pwd:") {
            if self.pwd.is_empty() || in_video {
                self.pwd = ice_credential(&line.full[b"a=ice-pwd:".len()..])?;
            }
        } else if let Some(fingerprint) = line
            .text
            .strip_prefix(b"a=fingerprint:sha-256 ")
            .or_else(|| line.text.strip_prefix(b"a=fingerprint:SHA-256 "))
        {
            if self.fingerprint.is_empty() || in_video {
                self.fingerprint = text(cut(fingerprint, MAX_FINGERPRINT)).to_ascii_uppercase();
            }
        } else if let Some(setup) = line.text.strip_prefix(b"a=setup:") {
            if line.section.is_none() || in_video {
                self.setup = parse_setup(setup);
            }
        } else if let Some(candidate) = line.text.strip_prefix(b"a=candidate:") {
            self.add_candidate(candidate);
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn add_candidate(&mut self, line: &'a [u8]) {
        let Some((ip_text, addr)) = parse_candidate(line) else {
            return;
        };
        let known = |(text, a): &(&[u8], SocketAddr)| *text == ip_text && a.port() == addr.port();
        if self.candidates.len() < MAX_CANDIDATES && !self.candidates.iter().any(known) {
            self.candidates.push((ip_text, addr));
        }
    }
}

fn ice_credential(value: &[u8]) -> Result<String, SdpError> {
    match value.len() {
        1..=MAX_ICE_CREDENTIAL => Ok(text(value)),
        _ => Err(SdpError::InvalidOffer),
    }
}

fn parse_setup(value: &[u8]) -> Setup {
    if value.eq_ignore_ascii_case(b"active") {
        Setup::Active
    } else if value.eq_ignore_ascii_case(b"passive") {
        Setup::Passive
    } else {
        Setup::ActPass
    }
}

/// `<foundation> <component> <transport> <priority> <address> <port> typ <type> ...`
fn parse_candidate(line: &[u8]) -> Option<(&[u8], SocketAddr)> {
    let mut scan = Scanner(line);
    scan.word(63)?;
    let component = scan.uint()?;
    let transport = scan.word(15)?;
    scan.uint()?;
    let ip = scan.word(63)?;
    let port = u16::try_from(scan.uint()?).ok()?;
    scan.word(15)?;
    scan.word(MAX_TOKEN)?;
    if component != 1 || !transport.eq_ignore_ascii_case(b"udp") || port == 0 {
        return None;
    }
    let addr: IpAddr = std::str::from_utf8(ip).ok()?.parse().ok()?;
    Some((ip, SocketAddr::new(addr, port)))
}

/// What the video section says about one payload type.
#[derive(Clone, Default)]
struct PayloadType<'a> {
    h264: bool,
    h265: bool,
    rtx: bool,
    /// The payload type an RTX one repairs.
    apt: Option<u8>,
    packetization_mode: u8,
    profile_level_id: String,
    h265_profile_id: u8,
    h265_level_id: u8,
    h265_max_recv_level_id: u8,
    fmtp: &'a [u8],
    feedback: Feedback,
}

impl<'a> PayloadType<'a> {
    fn set_codec(&mut self, name: &[u8]) {
        if name.eq_ignore_ascii_case(b"H264/90000") {
            self.h264 = true;
        } else if name.eq_ignore_ascii_case(b"H265/90000")
            || name.eq_ignore_ascii_case(b"HEVC/90000")
        {
            self.h265 = true;
        } else if name.eq_ignore_ascii_case(b"rtx/90000") {
            self.rtx = true;
        }
    }

    fn read_fmtp(&mut self, params: &'a [u8]) {
        self.fmtp = cut(params, MAX_FMTP);
        for token in params.split(|&b| b == b';') {
            let start = token.iter().position(|&b| b != b' ').unwrap_or(token.len());
            self.read_param(&token[start..]);
        }
    }

    fn read_param(&mut self, token: &[u8]) {
        if let Some(value) = param(token, b"packetization-mode=") {
            self.packetization_mode = bounded(value, 2).unwrap_or(self.packetization_mode);
        } else if let Some(value) = param(token, b"profile-level-id=") {
            self.profile_level_id = text(cut(trim_end(value), 15)).to_ascii_lowercase();
        } else if let Some(value) = param(token, b"apt=") {
            self.apt = bounded(value, 127).or(self.apt);
        } else if let Some(value) = param(token, b"profile-id=") {
            self.h265_profile_id = bounded(value, 31).unwrap_or(self.h265_profile_id);
        } else if let Some(value) = param(token, b"level-id=") {
            self.h265_level_id = level(value).unwrap_or(self.h265_level_id);
        } else if let Some(value) = param(token, b"max-recv-level-id=") {
            self.h265_max_recv_level_id = level(value).unwrap_or(self.h265_max_recv_level_id);
        }
    }

    /// High beats Main, Main beats Constrained Baseline, and the level breaks ties.
    fn h264_score(&self) -> u32 {
        let id = self.profile_level_id.as_bytes();
        let profile = match id {
            [b'6', b'4', b'0', b'0' | b'c', ..] => 500,
            [b'4', b'd', b'0' | b'4', b'0', ..] => 300,
            [b'4', b'2', b'e', b'0', ..] => 200,
            [] => 0,
            _ => 100,
        };
        let level = match id {
            [_, _, _, _, level @ ..] if level.len() == 2 => {
                parse_c_integer(level, 16).map_or(0, |(level, _)| level as u8)
            }
            _ => 0,
        };
        profile + u32::from(level)
    }

    fn h265_score(&self, prefer_main10: bool) -> u32 {
        let profile = match (prefer_main10, self.h265_profile_id) {
            (true, 2) | (false, 1) => 500,
            (true, 1) | (false, 0) => 200,
            (true, 0) => 100,
            _ => 0,
        };
        let level = match self.h265_max_recv_level_id {
            0 => self.h265_level_id,
            level => level,
        };
        profile + u32::from(level)
    }
}

struct VideoAttributes<'a> {
    payload_types: Vec<PayloadType<'a>>,
    /// From `a=rtcp-fb:*`.
    any_feedback: Feedback,
    rtcp_mux: bool,
    playout_delay_ext_id: Option<u8>,
    twcc_ext_id: Option<u8>,
}

impl Default for VideoAttributes<'_> {
    fn default() -> Self {
        Self {
            payload_types: vec![PayloadType::default(); PAYLOAD_TYPES],
            any_feedback: Feedback::default(),
            rtcp_mux: false,
            playout_delay_ext_id: None,
            twcc_ext_id: None,
        }
    }
}

impl<'a> VideoAttributes<'a> {
    fn read(&mut self, line: &'a [u8]) {
        if line == b"a=rtcp-mux" {
            self.rtcp_mux = true;
        } else if let Some(value) = line.strip_prefix(b"a=extmap:") {
            self.read_extmap(value);
        } else if let Some(value) = line.strip_prefix(b"a=rtpmap:") {
            if let Some((pt, name)) = parse_rtpmap(value) {
                self.payload_types[pt].set_codec(name);
            }
        } else if let Some(value) = line.strip_prefix(b"a=fmtp:") {
            if let Some((pt, params)) = parse_payload_attribute(value) {
                self.payload_types[pt].read_fmtp(params);
            }
        } else if let Some(value) = line.strip_prefix(b"a=rtcp-fb:") {
            if let Some(name) = value.strip_prefix(b"* ") {
                self.any_feedback.add(name);
            } else if let Some((pt, name)) = parse_payload_attribute(value) {
                self.payload_types[pt].feedback.add(name);
            }
        }
    }

    fn read_extmap(&mut self, value: &[u8]) {
        let mut scan = Scanner(value);
        let (Some(id), Some(uri)) = (scan.word(MAX_TOKEN), scan.word(127)) else {
            return;
        };
        // The ID may carry a direction, as in `7/sendonly`.
        let Some((id @ 1..=14, b"" | [b'/', ..])) = parse_c_integer(id, 10) else {
            return;
        };
        if uri == PLAYOUT_DELAY_URI.as_bytes() {
            self.playout_delay_ext_id = Some(id as u8);
        } else if uri == TWCC_URI.as_bytes() {
            self.twcc_ext_id = Some(id as u8);
        }
    }

    fn select(
        self,
        section: usize,
        mid: String,
        preferred_codec: Option<&str>,
    ) -> Result<VideoOffer, SdpError> {
        let prefers = |names: [&str; 2]| {
            preferred_codec.is_some_and(|p| names.iter().any(|n| p.eq_ignore_ascii_case(n)))
        };
        let prefer_main10 = prefers(["H265-MAIN10", "HEVC-MAIN10"]);
        let prefer_h265 = prefer_main10 || prefers(["H265", "HEVC"]);

        // Only packetization-mode=1 can carry the fragmented NAL units the engine sends.
        let h264 = self
            .best(|p| (p.h264 && p.packetization_mode == 1).then(|| p.h264_score()))
            .map(|pt| (VideoCodec::H264, pt));
        let h265 = self
            .best(|p| p.h265.then(|| p.h265_score(prefer_main10)))
            .map(|pt| (VideoCodec::H265, pt));
        let choice = if prefer_h265 {
            h265.or(h264)
        } else {
            h264.or(h265)
        };
        let (codec, pt) = choice.ok_or(SdpError::InvalidOffer)?;

        let rtx_pt = self
            .payload_types
            .iter()
            .position(|p| p.rtx && p.apt == Some(pt));
        let chosen = &self.payload_types[usize::from(pt)];
        let (h264_profile_level_id, h265_profile_id) = match codec {
            VideoCodec::H264 if chosen.profile_level_id.is_empty() => ("42e01f".to_owned(), 0),
            VideoCodec::H264 => (chosen.profile_level_id.clone(), 0),
            VideoCodec::H265 => (String::new(), chosen.h265_profile_id),
        };
        Ok(VideoOffer {
            section,
            mid,
            codec,
            pt,
            rtx_pt: rtx_pt.map(|pt| pt as u8).filter(|&pt| pt > 0),
            h264_profile_level_id,
            h265_profile_id,
            fmtp: text(chosen.fmtp),
            rtcp_mux: self.rtcp_mux,
            feedback: chosen.feedback.union(self.any_feedback),
            playout_delay_ext_id: self.playout_delay_ext_id,
            twcc_ext_id: self.twcc_ext_id,
        })
    }

    /// The payload type with the highest score; the lowest number wins a tie.
    fn best(&self, score: impl Fn(&PayloadType<'_>) -> Option<u32>) -> Option<u8> {
        let mut best: Option<(u8, u32)> = None;
        for (pt, payload_type) in (0u8..).zip(&self.payload_types) {
            if let Some(score) = score(payload_type)
                && best.is_none_or(|(_, highest)| score > highest)
            {
                best = Some((pt, score));
            }
        }
        best.map(|(pt, _)| pt)
    }
}

struct AudioAttributes<'a> {
    opus_pt: Option<usize>,
    fmtp: [&'a [u8]; PAYLOAD_TYPES],
}

impl Default for AudioAttributes<'_> {
    fn default() -> Self {
        Self {
            opus_pt: None,
            fmtp: [b""; PAYLOAD_TYPES],
        }
    }
}

impl<'a> AudioAttributes<'a> {
    fn read(&mut self, line: &'a [u8]) {
        if let Some(value) = line.strip_prefix(b"a=rtpmap:") {
            if let Some((pt, name)) = parse_rtpmap(value)
                && name.eq_ignore_ascii_case(b"opus/48000/2")
            {
                self.opus_pt.get_or_insert(pt);
            }
        } else if let Some(value) = line.strip_prefix(b"a=fmtp:")
            && let Some((pt, params)) = parse_payload_attribute(value)
        {
            self.fmtp[pt] = cut(params, MAX_FMTP);
        }
    }

    fn select(self, section: usize, mid: String) -> AudioOffer {
        let fmtp = self
            .opus_pt
            .map(|pt| text(self.fmtp[pt]))
            .unwrap_or_default();
        let stereo = fmtp_tokens(&fmtp).any(|t| {
            t.eq_ignore_ascii_case("stereo=1") || t.eq_ignore_ascii_case("sprop-stereo=1")
        });
        // Payload type 0 is PCMU's; the original treats it as "no Opus".
        let pt = self.opus_pt.map(|pt| pt as u8).filter(|&pt| pt > 0);
        AudioOffer {
            section,
            mid,
            pt,
            stereo,
            fmtp,
        }
    }
}

struct ApplicationAttributes {
    sctp_port: u16,
    max_message_size: u32,
}

impl Default for ApplicationAttributes {
    fn default() -> Self {
        Self {
            sctp_port: DEFAULT_SCTP_PORT,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        }
    }
}

impl ApplicationAttributes {
    fn read(&mut self, line: &[u8]) {
        if let Some(value) = line.strip_prefix(b"a=sctp-port:") {
            if let Some(port @ 1..=0xffff) = Scanner(value).uint() {
                self.sctp_port = port as u16;
            }
        } else if let Some(value) = line.strip_prefix(b"a=max-message-size:")
            && let Some((size, b"")) = parse_c_integer(value, 10)
        {
            // 0 means unlimited.
            const LIMIT: u64 = DATACHANNEL_MAX_MESSAGE as u64;
            self.max_message_size = if size == 0 { LIMIT } else { size.min(LIMIT) } as u32;
        }
    }
}

/// `<payload type> <encoding>`
fn parse_rtpmap(value: &[u8]) -> Option<(usize, &[u8])> {
    let mut scan = Scanner(value);
    let pt = payload_type(scan.uint()?)?;
    Some((pt, scan.word(63)?))
}

/// `<payload type> <anything>`, split at the first space.
fn parse_payload_attribute(value: &[u8]) -> Option<(usize, &[u8])> {
    let space = value.iter().position(|&b| b == b' ')?;
    Some((payload_type(Scanner(value).uint()?)?, &value[space + 1..]))
}

fn payload_type(pt: u32) -> Option<usize> {
    usize::try_from(pt).ok().filter(|&pt| pt < PAYLOAD_TYPES)
}

/// The value of a `name=value` token, if there is one.
fn param<'a>(token: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let (head, value) = token.split_at_checked(name.len())?;
    (head.eq_ignore_ascii_case(name) && !value.is_empty()).then_some(value)
}

fn bounded(value: &[u8], max: u8) -> Option<u8> {
    let value = value.trim_ascii();
    decimal(value).filter(|&v| value.len() < 32 && v <= max)
}

/// An H.265 level: 1 to 255, with blanks allowed only at the end.
fn level(value: &[u8]) -> Option<u8> {
    decimal(trim_end(value)).filter(|&v| v > 0)
}

fn decimal(digits: &[u8]) -> Option<u8> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u8, |value, b| {
        let digit = b.is_ascii_digit().then(|| b - b'0')?;
        value.checked_mul(10)?.checked_add(digit)
    })
}

fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

fn trim_end(s: &[u8]) -> &[u8] {
    let len = s.iter().rposition(|&b| !is_blank(b)).map_or(0, |i| i + 1);
    &s[..len]
}

fn cut(s: &[u8], max: usize) -> &[u8] {
    &s[..s.len().min(max)]
}

/// Cutting may split a character, which then becomes U+FFFD.
fn text(s: &[u8]) -> String {
    String::from_utf8_lossy(s).into_owned()
}

/// Reads fields the way `sscanf` does: leading blanks are skipped, and a word that reaches its
/// limit leaves the rest for the next field.
struct Scanner<'a>(&'a [u8]);

impl<'a> Scanner<'a> {
    fn word(&mut self, max: usize) -> Option<&'a [u8]> {
        let rest = self.0.trim_ascii_start();
        let len = rest.iter().take(max).take_while(|&&b| !is_blank(b)).count();
        let (word, rest) = rest.split_at(len);
        self.0 = rest;
        (!word.is_empty()).then_some(word)
    }

    /// `%u`: keeps the low 32 bits.
    fn uint(&mut self) -> Option<u32> {
        let (value, rest) = parse_c_integer(self.0, 10)?;
        self.0 = rest;
        Some(value as u32)
    }
}

/// `strtoul`: blanks and a sign may come first, a negative number wraps around, and one that is
/// too large becomes the maximum. Returns the unread rest, or `None` without any digits.
fn parse_c_integer(s: &[u8], radix: u32) -> Option<(u64, &[u8])> {
    let s = s.trim_ascii_start();
    let (negative, s) = match s {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, s),
    };
    let len = s
        .iter()
        .take_while(|&&b| char::from(b).is_digit(radix))
        .count();
    let (digits, rest) = s.split_at(len);
    if digits.is_empty() {
        return None;
    }
    let value = digits
        .iter()
        .filter_map(|&b| char::from(b).to_digit(radix))
        .try_fold(0u64, |value, digit| {
            value
                .checked_mul(u64::from(radix))?
                .checked_add(u64::from(digit))
        });
    let value = match value {
        Some(value) if negative => value.wrapping_neg(),
        Some(value) => value,
        None => u64::MAX,
    };
    Some((value, rest))
}

#[cfg(test)]
mod tests;
