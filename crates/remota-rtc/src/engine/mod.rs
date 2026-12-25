//! One session: negotiation here, everything on the network in [`session`].

#[cfg(test)]
mod golden;
mod ice;
mod media;
mod os;
mod path;
mod session;
mod shared;
#[cfg(test)]
mod tests;

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use parking_lot::Mutex;

use crate::bwe::Bwe;
use crate::crypto::random_bytes;
use crate::dtls::{Dtls, Role};
use crate::rtp::RtpSender;
use crate::sctp::{self, Association};
use crate::sdp::{MAX_CANDIDATES, Offer, Setup, VideoOffer, parse_offer};
use crate::sdp_answer::{AnswerParams, generate_answer};
use crate::stun::is_tailscale_ip;
use crate::{AUDIO_MAX_PAYLOAD, Config, Events, Result, RtcError, Stats, VideoCodec, VideoFrame};
use ice::{Ice, Identity, normalize};
use media::{Media, RtxStream};
use os::{Os, System, Waker};
use path::Path;
use session::{SecureChannel, Session};
use shared::{AudioFormat, Limits, Shared};

const DEFAULT_MTU: u16 = 1200;
const DEFAULT_MAX_BPS: u32 = 25_000_000;
const DEFAULT_MIN_BPS: u32 = 300_000;
const MAX_PAYLOAD: u16 = 1180;
const MAX_ANSWER: usize = 16_384;
/// The first answer; `generate_answer` wants a higher number for each later one.
const FIRST_SDP_VERSION: u32 = 2;

/// Why an offer was refused. The numbers are the original's and appear in its messages.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    NoHostAddress = -1,
    WrongState = -2,
    BadOffer = -3,
    Mismatch = -4,
    NoAnswer = -5,
    NoThread = -6,
}

impl Refusal {
    fn because(self, reason: impl fmt::Display) -> RtcError {
        let code = self as i32;
        log::warn!("WebRTC offer refused ({code}): {reason}");
        RtcError(format!("rc={code}"))
    }
}

/// One peer connection. Dropping it closes it.
pub struct Engine {
    shared: Arc<Shared>,
    local: Local,
    negotiation: Mutex<Negotiation>,
}

/// What this side puts into its answers.
struct Local {
    port: u16,
    ufrag: String,
    pwd: String,
    fingerprint: String,
    tie_breaker: u64,
    ssrcs: Ssrcs,
    max_payload: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ssrcs {
    video: u32,
    rtx: u32,
    audio: u32,
}

struct Negotiation {
    preferred_codec: Option<String>,
    prefer_main10: bool,
    sdp_version: u32,
    stage: Stage,
    thread: Option<JoinHandle<()>>,
}

enum Stage {
    /// Waiting for the first offer.
    Ready(Box<(System, Dtls)>),
    Started {
        offer: Box<Offer>,
        role: Role,
    },
    Closed,
}

struct Accepted {
    offer: Offer,
    role: Role,
    sctp: Option<Association>,
    answer: String,
}

impl Engine {
    /// Binds a UDP socket and creates a fresh DTLS certificate. For every 0 in `config` a
    /// default is used.
    pub fn new(config: Config, events: Arc<dyn Events>) -> Result<Self> {
        let or_default = |value: u32, default| if value == 0 { default } else { value };
        let limits = Limits {
            min_bps: or_default(config.min_bitrate_bps, DEFAULT_MIN_BPS),
            max_bps: or_default(config.max_bitrate_bps, DEFAULT_MAX_BPS),
            changed: false,
        };
        let mtu = or_default(config.mtu.into(), DEFAULT_MTU.into()) as u16;

        let dtls = Dtls::new()?;
        let failed = |e| RtcError(format!("UDP socket could not be opened: {e}"));
        let waker = Arc::new(Waker::new().map_err(failed)?);
        let system = System::open(Arc::clone(&waker)).map_err(failed)?;

        let ssrcs = Ssrcs::choose([random_u32()?, random_u32()?, random_u32()?]);
        let mut tie_breaker = [0; 8];
        random_bytes(&mut tie_breaker)?;
        let local = Local {
            port: system.local_port(),
            ufrag: random_text::<8>()?,
            pwd: random_text::<24>()?,
            fingerprint: dtls.fingerprint().to_owned(),
            tie_breaker: u64::from_ne_bytes(tie_breaker),
            ssrcs,
            max_payload: if mtu > 40 {
                (mtu - 20).min(MAX_PAYLOAD)
            } else {
                MAX_PAYLOAD
            },
        };
        let video = RtpSender::new(ssrcs.video, 0, local.max_payload);
        let shared = Shared::new(events, waker, limits, config.tailscale_only, video);
        Ok(Self {
            shared: Arc::new(shared),
            local,
            negotiation: Mutex::new(Negotiation {
                preferred_codec: None,
                prefer_main10: false,
                sdp_version: FIRST_SDP_VERSION,
                stage: Stage::Ready(Box::new((system, dtls))),
                thread: None,
            }),
        })
    }

    /// `"H265"`, `"HEVC"` or `"H264"`. Call before [`Self::handle_offer`].
    pub fn set_preferred_codec(&self, codec: Option<&str>) {
        self.negotiation.lock().preferred_codec =
            codec.filter(|codec| !codec.is_empty()).map(str::to_owned);
    }

    pub fn set_prefer_h265_main10(&self, enabled: bool) {
        self.negotiation.lock().prefer_main10 = enabled;
    }

    pub fn set_tailscale_only(&self, enabled: bool) {
        self.shared.tailscale_only.store(enabled, Ordering::Release);
    }

    /// 0 keeps the current limit.
    pub fn set_bitrate_limits(&self, min_bps: u32, max_bps: u32) {
        self.shared.set_limits(min_bps, max_bps);
    }

    /// Answers the first offer and starts the I/O thread.
    pub fn handle_offer(&self, offer_sdp: &str, host_ips: &[String]) -> Result<String> {
        let mut negotiation = self.negotiation.lock();
        let Accepted {
            offer,
            role,
            sctp,
            answer,
        } = self.accept(&negotiation, offer_sdp, host_ips)?;

        let offer = Box::new(offer);
        let started = Stage::Started {
            offer: offer.clone(),
            role,
        };
        let Stage::Ready(ready) = std::mem::replace(&mut negotiation.stage, started) else {
            // INFALLIBLE: checked by `accept`, under the same lock.
            return Err(Refusal::WrongState.because("not waiting for a first offer"));
        };
        let (system, mut dtls) = *ready;
        dtls.start(role, &offer.remote_fingerprint, Instant::now());
        let mut session = self.session(system, (dtls, role), sctp, &offer);
        let thread = thread::Builder::new()
            .name("remota-rtc".into())
            .spawn(move || {
                raise_thread_priority();
                session.run();
            })
            .map_err(|e| Refusal::NoThread.because(e))?;
        negotiation.thread = Some(thread);
        Ok(answer)
    }

    /// Everything about a first offer that may fail.
    fn accept(
        &self,
        negotiation: &Negotiation,
        offer_sdp: &str,
        host_ips: &[String],
    ) -> Result<Accepted> {
        if host_ips.is_empty() {
            return Err(Refusal::NoHostAddress.because("no host address"));
        }
        if !matches!(negotiation.stage, Stage::Ready(_)) {
            return Err(Refusal::WrongState.because("not waiting for a first offer"));
        }
        let offer = parse_offer(offer_sdp, negotiation.first_preference())
            .map_err(|e| Refusal::BadOffer.because(e))?;
        let role = match offer.remote_setup {
            Setup::Passive => Role::Client,
            Setup::ActPass | Setup::Active => Role::Server,
        };
        let sctp = offer
            .application
            .as_ref()
            .map(|application| {
                Association::new(sctp::Config {
                    local_port: application.sctp_port,
                    remote_port: application.sctp_port,
                    is_client: role == Role::Client,
                })
            })
            .transpose()
            .map_err(|e| Refusal::Mismatch.because(e))?;
        let answer = self.answer(&offer, role, sctp.is_some(), negotiation, host_ips)?;
        Ok(Accepted {
            offer,
            role,
            sctp,
            answer,
        })
    }

    /// Puts what `offer` settled into effect, and into a session that is ready to run.
    fn session<O: Os, C: SecureChannel>(
        &self,
        os: O,
        dtls: (C, Role),
        sctp: Option<Association>,
        offer: &Offer,
    ) -> Session<O, C> {
        self.apply_directions(offer);
        *self.shared.video.lock() = self.video_sender(&offer.video);
        let limits = {
            let mut limits = self.shared.limits.lock();
            limits.changed = false;
            *limits
        };
        let bwe = Bwe::new(limits.min_bps, limits.max_bps);
        self.publish_negotiated(&offer.video, bwe.target_bps);
        if let Some(sctp) = &sctp {
            self.shared.data_channel.get_or_init(|| sctp.channel());
        }
        let candidates = self.usable_candidates(offer, os.is_dual_stack());
        let ice = Ice::new(self.identity(offer), candidates);
        let shared = Arc::clone(&self.shared);
        Session::new(
            os,
            shared,
            dtls,
            sctp,
            ice,
            Path::new(bwe),
            self.media(offer),
        )
    }

    /// Answers a later offer (for example, to add audio) without resetting the connection.
    pub fn renegotiate_offer(&self, offer_sdp: &str, host_ips: &[String]) -> Result<String> {
        if host_ips.is_empty() {
            return Err(Refusal::NoHostAddress.because("no host address"));
        }
        let mut negotiation = self.negotiation.lock();
        let (Stage::Started { offer: first, role }, false) =
            (&negotiation.stage, self.shared.is_stopped())
        else {
            return Err(Refusal::WrongState.because("there is no session"));
        };
        let role = *role;
        let offer = parse_offer(offer_sdp, Some(codec_name(&first.video)))
            .map_err(|e| Refusal::BadOffer.because(e))?;
        let offer = Offer {
            video: keep_video(&first.video, &offer.video)
                .ok_or_else(|| Refusal::Mismatch.because("the video changed"))?,
            ..offer
        };
        negotiation.sdp_version += 1;
        let has_channel = offer.application.is_some() && self.shared.data_channel.get().is_some();
        let answer = self.answer(&offer, role, has_channel, &negotiation, host_ips)?;
        self.apply_directions(&offer);
        Ok(answer)
    }

    pub fn send_datachannel_text(&self, text: &str) -> Result<()> {
        self.shared
            .send_message(text.len(), |channel| channel.send_text(text))
    }

    pub fn send_datachannel_binary(&self, data: &[u8]) -> Result<()> {
        self.shared
            .send_message(data.len(), |channel| channel.send_binary(data))
    }

    /// Queues one Opus packet. Does nothing while there is no connection or the peer wants no
    /// audio.
    pub fn send_audio_packet(&self, opus: &[u8], rtp_timestamp_48khz: u32) -> Result<()> {
        self.shared.send_audio(opus, rtp_timestamp_48khz)
    }

    /// Returns how many RTP packets were queued: 0 while there is no connection or the peer
    /// wants no video.
    pub fn send_video_frame(&self, frame: &VideoFrame<'_>) -> Result<usize> {
        self.shared.send_video(frame, os::monotonic_us() / 1000)
    }

    pub fn stats(&self) -> Stats {
        self.shared.stats()
    }

    pub fn local_port(&self) -> u16 {
        self.local.port
    }

    /// Stops the I/O thread and closes the socket. Safe to call twice.
    ///
    /// From an event, this returns before the thread has stopped.
    pub fn close(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.waker.wake();
        let thread = {
            let mut negotiation = self.negotiation.lock();
            negotiation.stage = Stage::Closed;
            negotiation.thread.take()
        };
        if let Some(thread) = thread.filter(|t| t.thread().id() != thread::current().id())
            && thread.join().is_err()
        {
            log::error!("the WebRTC thread panicked");
        }
    }

    fn answer(
        &self,
        offer: &Offer,
        role: Role,
        accept_application: bool,
        negotiation: &Negotiation,
        host_ips: &[String],
    ) -> Result<String> {
        let params = AnswerParams {
            offer,
            local_ufrag: &self.local.ufrag,
            local_pwd: &self.local.pwd,
            local_fingerprint: &self.local.fingerprint,
            is_dtls_server: role == Role::Server,
            video_ssrc: self.local.ssrcs.video,
            rtx_ssrc: self.local.ssrcs.rtx,
            audio_ssrc: self.local.ssrcs.audio,
            accept_audio: offer.audio_send_enabled(),
            accept_application,
            sdp_version: negotiation.sdp_version,
            local_port: self.local.port,
            host_ips,
        };
        generate_answer(&params, MAX_ANSWER).map_err(|e| Refusal::NoAnswer.because(e))
    }

    /// Starts or stops each kind of media as the peer wishes.
    fn apply_directions(&self, offer: &Offer) {
        if let Some(application) = &offer.application {
            self.shared
                .max_message
                .store(application.max_message_size as usize, Ordering::Release);
        }
        self.shared
            .video_enabled
            .store(offer.video_send_enabled(), Ordering::Release);
        self.shared.audio.lock().format = offer
            .audio
            .as_ref()
            .filter(|_| offer.audio_send_enabled())
            .and_then(|audio| {
                Some(AudioFormat {
                    pt: audio.pt?,
                    stereo: audio.stereo,
                })
            });
    }

    fn usable_candidates(&self, offer: &Offer, is_dual_stack: bool) -> Vec<SocketAddr> {
        let tailscale_only = self.shared.is_tailscale_only();
        offer
            .candidates
            .iter()
            .filter(|addr| !tailscale_only || is_tailscale_ip(addr.ip()))
            .filter_map(|addr| normalize(*addr, is_dual_stack))
            .take(MAX_CANDIDATES)
            .collect()
    }

    fn identity(&self, offer: &Offer) -> Identity {
        Identity {
            local_ufrag: self.local.ufrag.clone(),
            local_pwd: self.local.pwd.clone(),
            remote_ufrag: offer.remote_ufrag.clone(),
            remote_pwd: offer.remote_pwd.clone(),
            tie_breaker: self.local.tie_breaker,
        }
    }

    fn video_sender(&self, video: &VideoOffer) -> RtpSender {
        let mut sender = RtpSender::new(self.local.ssrcs.video, video.pt, self.local.max_payload);
        sender.set_playout_delay_ext(video.playout_delay_ext_id.unwrap_or(0));
        sender.set_twcc_ext(video.twcc_ext_id.unwrap_or(0));
        sender
    }

    fn media(&self, offer: &Offer) -> Media {
        let Ssrcs { video, rtx, audio } = self.local.ssrcs;
        let rtx = offer.video.rtx_pt.map(|pt| RtxStream {
            pt,
            ssrc: rtx,
            seq: 1,
        });
        Media::new(
            video,
            rtx,
            RtpSender::new(audio, 0, AUDIO_MAX_PAYLOAD as u16),
        )
    }

    fn publish_negotiated(&self, video: &VideoOffer, target_bps: u32) {
        let mut stats = self.shared.stats.lock();
        stats.negotiated_codec = video.codec;
        stats.negotiated_video_pt = video.pt;
        stats.negotiated_rtx_pt = video.rtx_pt.unwrap_or(0);
        stats.negotiated_twcc_ext_id = video.twcc_ext_id.unwrap_or(0);
        stats.negotiated_profile_level_id = video.h264_profile_level_id.clone();
        stats.negotiated_fmtp = video.fmtp.clone();
        stats.negotiated_h265_profile_id = video.h265_profile_id.into();
        stats.available_outgoing_bitrate_bps = target_bps;
        stats.target_bitrate_bps = target_bps;
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close();
    }
}

impl Negotiation {
    fn first_preference(&self) -> Option<&str> {
        let codec = self.preferred_codec.as_deref()?;
        let is_h265 = codec.eq_ignore_ascii_case("H265") || codec.eq_ignore_ascii_case("HEVC");
        Some(if self.prefer_main10 && is_h265 {
            "H265-MAIN10"
        } else {
            codec
        })
    }
}

impl Ssrcs {
    /// Makes three random numbers different from each other and from 0.
    fn choose([video, rtx, audio]: [u32; 3]) -> Self {
        let video = if video == 0 { 0x5441_494C } else { video };
        let is_taken = |ssrc: u32, taken: &[u32]| ssrc == 0 || taken.contains(&ssrc);
        let first_free = |options: [u32; 3], taken: &[u32]| {
            let [first, second, last] = options;
            [first, second]
                .into_iter()
                .find(|ssrc| !is_taken(*ssrc, taken))
                .unwrap_or(last)
        };
        let rtx = first_free([rtx, video ^ 0xA5A5_5A5A, 0x5254_5801], &[video]);
        let audio = first_free([audio, video ^ 0x4155_4449, 0x4155_4401], &[video, rtx]);
        Self { video, rtx, audio }
    }
}

/// The preference that makes [`parse_offer`] choose the codec already in use.
fn codec_name(video: &VideoOffer) -> &'static str {
    match (video.codec, video.h265_profile_id) {
        (VideoCodec::H264, _) => "H264",
        (VideoCodec::H265, 2) => "H265-MAIN10",
        (VideoCodec::H265, _) => "H265",
    }
}

/// The offered video with everything the running stream depends on left as it was. `None` if the
/// offer needs a different stream.
fn keep_video(first: &VideoOffer, offered: &VideoOffer) -> Option<VideoOffer> {
    let is_same_stream = offered.mid == first.mid
        && offered.codec == first.codec
        && offered.pt == first.pt
        && (first.rtx_pt.is_none() || offered.rtx_pt == first.rtx_pt);
    is_same_stream.then(|| VideoOffer {
        section: offered.section,
        rtx_pt: offered.rtx_pt,
        rtcp_mux: offered.rtcp_mux,
        ..first.clone()
    })
}

fn random_u32() -> Result<u32> {
    let mut bytes = [0; 4];
    random_bytes(&mut bytes)?;
    Ok(u32::from_ne_bytes(bytes))
}

fn random_text<const LEN: usize>() -> Result<String> {
    const CHARS: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = [0; LEN];
    random_bytes(&mut bytes)?;
    Ok(bytes
        .iter()
        .map(|byte| char::from(CHARS[usize::from(*byte) % CHARS.len()]))
        .collect())
}

/// Keeps the pacing even while the encoder is busy.
fn raise_thread_priority() {
    #[cfg(target_os = "macos")]
    // SAFETY: no pointers involved; it only affects the calling thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}
