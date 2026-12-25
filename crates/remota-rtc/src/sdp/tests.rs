//! The original's `test_sdp.c`, and a replay of what the original did with generated offers.
//!
//! `tests/golden/sdp-stun` was recorded from the original C (tailremote commit f35f252, macOS, C
//! locale) and chosen to reach every branch that input can reach.

use serde_json::{Value, json};

use super::*;
use crate::sdp_answer::{AnswerParams, generate_answer};

const VIDEO_HEAD: &str = "\
v=0
o=- 777 3 IN IP4 127.0.0.1
s=-
t=0 0
a=group:BUNDLE 0 1 2
m=video 9 UDP/TLS/RTP/SAVPF 104
c=IN IP4 0.0.0.0
a=ice-ufrag:m3uf
a=ice-pwd:m3password12345678901234
a=fingerprint:sha-256 AA:BB:CC
a=setup:actpass
a=mid:0
a=recvonly
a=rtcp-mux
a=rtpmap:104 H264/90000
a=fmtp:104 packetization-mode=1;profile-level-id=640032
";

const SAMPLE_OFFER: &str = "\
v=0
o=- 123456789 2 IN IP4 127.0.0.1
s=-
t=0 0
a=group:BUNDLE 0 1
m=video 9 UDP/TLS/RTP/SAVPF 96 102 104
c=IN IP4 0.0.0.0
a=rtcp:9 IN IP4 0.0.0.0
a=candidate:1 1 udp 2122260223 127.0.0.1 54321 typ host generation 0
a=candidate:2 1 tcp 1518280447 127.0.0.1 9 typ host tcptype active
a=ice-ufrag:remufrag
a=ice-pwd:remotepassword1234567890
a=fingerprint:sha-256 11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00
a=setup:actpass
a=mid:0
a=recvonly
a=rtcp-mux
a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay
a=rtpmap:96 VP8/90000
a=rtpmap:102 H264/90000
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f
a=rtpmap:104 H264/90000
a=fmtp:104 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032
m=application 9 UDP/DTLS/SCTP webrtc-datachannel
c=IN IP4 0.0.0.0
a=mid:1
a=sctp-port:5000
";

const ALL_FEEDBACK_BUT_FIR: Feedback = Feedback {
    nack: true,
    nack_pli: true,
    ccm_fir: false,
    transport_cc: true,
};

fn parse(lines: &str) -> Result<Offer, SdpError> {
    parse_for(lines, None)
}

fn parse_for(lines: &str, codec: Option<&str>) -> Result<Offer, SdpError> {
    parse_offer(&lines.replace('\n', "\r\n"), codec)
}

/// A bare video section with everything a session needs, followed by `lines`.
fn video(lines: &str) -> String {
    format!(
        "v=0\nm=video 9 UDP/TLS/RTP/SAVPF 102\n\
         a=ice-ufrag:u\na=ice-pwd:p\na=fingerprint:sha-256 AA\n{lines}"
    )
}

fn params<'a>(offer: &'a Offer, host_ips: &'a [String]) -> AnswerParams<'a> {
    AnswerParams {
        offer,
        local_ufrag: "locufrag",
        local_pwd: "localpassword123456789012",
        local_fingerprint: "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99",
        is_dtls_server: true,
        video_ssrc: 0x1111_2222,
        rtx_ssrc: 0,
        audio_ssrc: 0x5555_6666,
        accept_audio: true,
        accept_application: true,
        sdp_version: 3,
        local_port: 40123,
        host_ips,
    }
}

fn answer(offer: &Offer, change: impl FnOnce(&mut AnswerParams<'_>)) -> String {
    let host_ips = ["127.0.0.1".to_owned()];
    let mut params = params(offer, &host_ips);
    change(&mut params);
    generate_answer(&params, 4096).unwrap()
}

#[track_caller]
fn assert_lines(answer: &str, lines: &[&str]) {
    for line in lines {
        assert!(
            answer.contains(&format!("{line}\r\n")),
            "missing {line:?} in\n{answer}"
        );
    }
}

#[test]
fn answers_a_browser_offer() {
    let offer = parse(SAMPLE_OFFER).unwrap();
    assert_eq!(offer.remote_ufrag, "remufrag");
    assert_eq!(offer.remote_pwd, "remotepassword1234567890");
    assert_eq!(offer.remote_setup, Setup::ActPass);
    assert_eq!(offer.video.mid, "0");
    assert!(offer.video.rtcp_mux);
    assert_eq!(offer.video.playout_delay_ext_id, Some(5));
    // High is preferred over Constrained Baseline.
    assert_eq!(offer.video.pt, 104);
    assert_eq!(offer.video.h264_profile_level_id, "640032");
    assert_eq!(offer.sections.len(), 2);
    assert_eq!(offer.candidates, ["127.0.0.1:54321".parse().unwrap()]);

    let answer = answer(&offer, |p| {
        p.accept_application = false;
        p.sdp_version = 0;
    });
    assert_lines(
        &answer,
        &[
            "o=- 4219847261 2 IN IP4 127.0.0.1",
            "a=group:BUNDLE 0",
            "m=video 40123 UDP/TLS/RTP/SAVPF 104",
            "a=setup:passive",
            "a=sendonly",
            "a=rtcp-mux",
            "a=rtpmap:104 H264/90000",
            "a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay",
            "a=candidate:1 1 udp 2122260223 127.0.0.1 40123 typ host generation 0",
            "m=application 0 UDP/DTLS/SCTP webrtc-datachannel",
        ],
    );
}

#[test]
fn rejects_offers_without_the_essentials() {
    let h264 = "a=rtpmap:96 H264/90000\na=fmtp:96 packetization-mode=1\n";
    for lines in [
        String::new(),
        "v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 111\na=ice-ufrag:u\na=ice-pwd:p\na=fingerprint:sha-256 AA\n".into(),
        format!("v=0\nm=video 9 UDP/TLS/RTP/SAVPF 96\na=ice-pwd:p\na=fingerprint:sha-256 AA\n{h264}"),
        format!("v=0\nm=video 9 UDP/TLS/RTP/SAVPF 96\na=ice-ufrag:u\na=fingerprint:sha-256 AA\n{h264}"),
        format!("v=0\nm=video 9 UDP/TLS/RTP/SAVPF 96\na=ice-ufrag:u\na=ice-pwd:p\n{h264}"),
        // Payload type over 127, and a codec name that only starts like H.264's.
        video(
            "a=rtpmap:128 H264/90000\na=fmtp:128 packetization-mode=1\n\
             a=rtpmap:102 H264/900000\na=fmtp:102 packetization-mode=1\n",
        ),
        // Only packetization mode 1 is usable.
        video("a=rtpmap:102 H264/90000\na=fmtp:102 packetization-mode=0;profile-level-id=42e01f\n"),
        video("a=rtpmap:102 H264/90000\n"),
        video("a=rtpmap:102 H264/90000\na=fmtp:102 packetization-mode=99999999999999\n"),
        // Control characters could smuggle in another line.
        video("a=mid:0\ra=ice-ufrag:evil\na=rtpmap:102 H264/90000\na=fmtp:102 packetization-mode=1\n"),
        video("a=mid:0\u{1}x\na=rtpmap:102 H264/90000\na=fmtp:102 packetization-mode=1\n"),
    ] {
        assert_eq!(parse(&lines), Err(SdpError::InvalidOffer), "{lines}");
    }
}

#[test]
fn tolerates_odd_lines() {
    let h264 = "a=rtpmap:102 H264/90000\na=fmtp:102 packetization-mode=1;profile-level-id=42e01f\n";
    let uri = PLAYOUT_DELAY_URI;

    let offer = parse(
        &video(&format!("a=extmap:0 {uri}\na=extmap:15 {uri}\n{h264}")).replacen(
            "v=0\n",
            "v=0\nm=broken\n",
            1,
        ),
    )
    .unwrap();
    assert_eq!(offer.sections.len(), 1);
    assert_eq!(offer.video.playout_delay_ext_id, None);

    let offer = parse(&video(&format!("a=extmap:7/sendonly {uri}\n{h264}"))).unwrap();
    assert_eq!(offer.video.playout_delay_ext_id, Some(7));

    // Parameters may come before the codec they belong to.
    let offer = parse(&video(
        "a=fmtp:104 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032\n\
         a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=640034\n\
         a=rtpmap:104 H264/90000\na=rtpmap:102 H264/90000\n",
    ))
    .unwrap();
    assert_eq!(
        (offer.video.pt, offer.video.h264_profile_level_id.as_str()),
        (104, "640032")
    );
}

#[test]
fn refuses_an_answer_that_does_not_fit() {
    let offer = parse(SAMPLE_OFFER).unwrap();
    let host_ips = ["127.0.0.1".to_owned()];
    let params = params(&offer, &host_ips);
    let len = generate_answer(&params, 4096).unwrap().len();
    for capacity in [100, 300, len] {
        assert_eq!(
            generate_answer(&params, capacity),
            Err(SdpError::AnswerTooLong)
        );
    }
    assert_eq!(generate_answer(&params, len + 1).unwrap().len(), len);
    let no_ips = AnswerParams {
        host_ips: &[],
        ..params
    };
    assert_eq!(generate_answer(&no_ips, 4096), Err(SdpError::NoHostAddress));
}

#[test]
fn ice_credentials_may_be_256_characters() {
    let offer = |ufrag: usize, pwd: usize| {
        let (ufrag, pwd) = ("u".repeat(ufrag), "p".repeat(pwd));
        parse(&format!(
            "v=0\nm=video 9 UDP/TLS/RTP/SAVPF 102\na=ice-ufrag:{ufrag}\na=ice-pwd:{pwd}\n\
             a=fingerprint:sha-256 AA\na=rtpmap:102 H264/90000\n\
             a=fmtp:102 packetization-mode=1;profile-level-id=42e01f\n"
        ))
    };
    let longest = offer(256, 256).unwrap();
    assert_eq!(
        (longest.remote_ufrag.len(), longest.remote_pwd.len()),
        (256, 256)
    );
    assert!(offer(257, 256).is_err());
    assert!(offer(256, 257).is_err());
}

#[test]
fn negotiates_h265_with_rtx_and_feedback() {
    let hevc = video(
        "a=mid:0\na=rtcp-mux\n\
         a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\n\
         a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay\n\
         a=rtpmap:102 H264/90000\na=rtcp-fb:102 nack\n\
         a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032\n\
         a=rtpmap:103 rtx/90000\na=fmtp:103 apt=102\n\
         a=rtpmap:108 H265/90000\na=rtcp-fb:108 nack\na=rtcp-fb:108 nack pli\n\
         a=rtcp-fb:108 transport-cc\n\
         a=fmtp:108 level-id=153;profile-id=1;tier-flag=0;tx-mode=SRST\n\
         a=rtpmap:109 rtx/90000\na=fmtp:109 apt=108\n",
    );
    let offer = parse_for(&hevc, Some("H265")).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert_eq!((offer.video.pt, offer.video.rtx_pt), (108, Some(109)));
    assert_eq!(
        (offer.video.twcc_ext_id, offer.video.playout_delay_ext_id),
        (Some(3), Some(5))
    );
    assert_eq!(offer.video.feedback, ALL_FEEDBACK_BUT_FIR);

    let with_rtx = answer(&offer, |p| p.rtx_ssrc = 0x3333_4444);
    assert_lines(
        &with_rtx,
        &[
            "m=video 40123 UDP/TLS/RTP/SAVPF 108 109",
            "a=rtpmap:108 H265/90000",
            "a=rtpmap:109 rtx/90000",
            "a=fmtp:109 apt=108",
            "a=rtcp-fb:108 nack",
            "a=rtcp-fb:108 transport-cc",
            "a=ssrc-group:FID 286335522 858997828",
            "a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
        ],
    );

    // Without RTX nothing could be resent, so plain NACK is not offered back.
    let without_rtx = answer(&offer, |_| ());
    assert!(!without_rtx.contains("a=rtcp-fb:108 nack\r\n"));
    assert_lines(&without_rtx, &["a=rtcp-fb:108 nack pli"]);

    let fallback = parse_for(SAMPLE_OFFER, Some("H265")).unwrap();
    assert_eq!(
        (fallback.video.codec, fallback.video.pt),
        (VideoCodec::H264, 104)
    );
}

#[test]
fn prefers_the_highest_h265_level() {
    let offer = parse_for(
        &video(
            "a=rtpmap:108 H265/90000\na=fmtp:108 level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST\n\
             a=rtpmap:110 H265/90000\na=fmtp:110 level-id=153;profile-id=1;tier-flag=0;tx-mode=SRST\n\
             a=rtpmap:111 H265/90000\n\
             a=fmtp:111 level-id=99999999999999999999;max-recv-level-id=186abc;profile-id=1;tx-mode=SRST\n\
             a=rtpmap:112 H265/90000\na=fmtp:112 level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST\n",
        ),
        Some("H265"),
    )
    .unwrap();
    assert_eq!((offer.video.codec, offer.video.pt), (VideoCodec::H265, 110));

    let bad_numbers = parse_for(
        &video(
            "a=rtpmap:114 H265/90000\na=fmtp:114 profile-id=99999999999999\n\
             a=rtpmap:115 rtx/90000\na=fmtp:115 apt=128\n",
        ),
        Some("H265"),
    )
    .unwrap();
    assert_eq!(
        (bad_numbers.video.h265_profile_id, bad_numbers.video.rtx_pt),
        (0, None)
    );
}

#[test]
fn wildcard_feedback_applies_and_decoding_order_is_promised() {
    let offer = parse_for(
        &video(
            "a=rtcp-fb:* nack\na=rtcp-fb:* nack pli\na=rtcp-fb:* transport-cc\n\
             a=rtpmap:108 H265/90000\n\
             a=fmtp:108 level-id=153;profile-id=1;sprop-max-don-diff=32767;tx-mode=SRST\n\
             a=rtpmap:109 rtx/90000\na=fmtp:109 apt=108\n",
        ),
        Some("H265"),
    )
    .unwrap();
    assert_eq!((offer.video.pt, offer.video.rtx_pt), (108, Some(109)));
    assert_eq!(offer.video.feedback, ALL_FEEDBACK_BUT_FIR);
    assert_lines(
        &answer(&offer, |p| p.rtx_ssrc = 1),
        &[
            "a=rtcp-fb:108 nack",
            "a=rtcp-fb:108 nack pli",
            "a=rtcp-fb:108 transport-cc",
            "a=fmtp:108 level-id=153;profile-id=1;sprop-max-don-diff=0;tx-mode=SRST",
        ],
    );
}

#[test]
fn h265_main10_is_used_only_when_asked_for() {
    let sdr = "a=rtpmap:114 H265/90000\na=fmtp:114 level-id=120;profile-id=1;tier-flag=0;tx-mode=SRST\n\
               a=rtpmap:115 rtx/90000\na=fmtp:115 apt=114\n\
               a=rtpmap:104 H264/90000\na=fmtp:104 packetization-mode=1;profile-level-id=640032\n";
    let both = format!(
        "{sdr}a=rtpmap:116 H265/90000\na=fmtp:116 level-id=120;profile-id=2;tier-flag=0;tx-mode=SRST\n\
         a=rtpmap:117 rtx/90000\na=fmtp:117 apt=116\n"
    );
    let choice = |lines: &str, codec| {
        let video = parse_for(&video(lines), Some(codec)).unwrap().video;
        (video.codec, video.pt, video.rtx_pt, video.h265_profile_id)
    };
    assert_eq!(choice(&both, "H265"), (VideoCodec::H265, 114, Some(115), 1));
    assert_eq!(
        choice(&both, "H265-MAIN10"),
        (VideoCodec::H265, 116, Some(117), 2)
    );
    assert_eq!(
        choice(sdr, "H265-MAIN10"),
        (VideoCodec::H265, 114, Some(115), 1)
    );

    let offer = parse_for(&video(&both), Some("H265-MAIN10")).unwrap();
    assert_lines(
        &answer(&offer, |p| p.rtx_ssrc = 1),
        &[
            "a=rtpmap:116 H265/90000",
            "a=fmtp:116 level-id=120;profile-id=2;tier-flag=0;tx-mode=SRST",
            "a=fmtp:117 apt=116",
        ],
    );
}

#[test]
fn bundles_video_data_and_audio() {
    let offer = parse(&format!(
        "{VIDEO_HEAD}\
         m=application 9 UDP/DTLS/SCTP webrtc-datachannel\nc=IN IP4 0.0.0.0\na=mid:1\n\
         a=sctp-port:5000\na=max-message-size:262144\n\
         m=audio 9 UDP/TLS/RTP/SAVPF 111\nc=IN IP4 0.0.0.0\na=mid:2\na=recvonly\na=rtcp-mux\n\
         a=rtpmap:111 opus/48000/2\na=fmtp:111 minptime=10;useinbandfec=1;stereo=1\n"
    ))
    .unwrap();
    let application = offer.application.as_ref().unwrap();
    assert_eq!(
        (application.mid.as_str(), application.sctp_port),
        ("1", 5000)
    );
    let audio = offer.audio.as_ref().unwrap();
    assert_eq!(
        (audio.mid.as_str(), audio.pt, audio.stereo),
        ("2", Some(111), true)
    );

    assert_lines(
        &answer(&offer, |_| ()),
        &[
            "o=- 4219847261 3 IN IP4 127.0.0.1",
            "a=group:BUNDLE 0 1 2",
            "a=msid-semantic: WMS desktop-video desktop-audio",
            "a=msid:desktop-video screen",
            "a=msid:desktop-audio system-audio",
            "m=application 40123 UDP/DTLS/SCTP webrtc-datachannel",
            "a=sctp-port:5000",
            "a=max-message-size:262144",
            "m=audio 40123 UDP/TLS/RTP/SAVPF 111",
            "a=rtpmap:111 opus/48000/2",
            "a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1",
            "a=ssrc:1431660134 cname:remota",
        ],
    );
}

#[test]
fn audio_the_peer_does_not_want_stays_inactive() {
    let offer = parse(&format!(
        "{VIDEO_HEAD}m=audio 9 UDP/TLS/RTP/SAVPF 111\nc=IN IP4 0.0.0.0\na=mid:1\na=inactive\n\
         a=rtcp-mux\na=rtpmap:111 opus/48000/2\n"
    ))
    .unwrap();
    assert!(!offer.audio_send_enabled());
    assert_eq!(offer.audio.as_ref().unwrap().section, 1);
    let answer = answer(&offer, |p| {
        p.accept_audio = false;
        p.local_port = 0;
    });
    assert_lines(&answer, &["a=group:BUNDLE 0 1"]);
    let (_, audio) = answer
        .split_once("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n")
        .unwrap();
    assert!(audio.contains("a=inactive\r\n"));
    assert!(!audio.contains("a=sendonly\r\n"));
    assert!(!audio.contains("a=ssrc:"));
}

#[test]
fn bundle_only_sections_are_active_despite_port_zero() {
    let offer = parse(&format!(
        "{VIDEO_HEAD}m=audio 0 UDP/TLS/RTP/SAVPF 111\na=mid:1\na=bundle-only\na=recvonly\n\
         a=rtpmap:111 opus/48000/2\n\
         m=application 0 UDP/DTLS/SCTP webrtc-datachannel\na=mid:2\na=bundle-only\na=sctp-port:5000\n"
    ))
    .unwrap();
    assert!(offer.audio_send_enabled());
    assert_eq!(
        offer.audio.as_ref().map(|a| (a.section, a.pt)),
        Some((1, Some(111)))
    );
    let application = offer.application.as_ref().unwrap();
    assert_eq!((application.section, application.sctp_port), (2, 5000));
    assert_eq!(application.max_message_size, 65_536);
    let answer = answer(&offer, |p| p.local_port = 9);
    assert_lines(
        &answer,
        &[
            "a=group:BUNDLE 0 1 2",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111",
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel",
        ],
    );
    assert!(!answer.contains("a=bundle-only"));
}

#[test]
fn a_stopped_audio_section_keeps_its_own_mid() {
    let offer = parse(&format!(
        "{}m=audio 0 UDP/TLS/RTP/SAVPF 111\na=mid:1\na=inactive\n\
         m=audio 9 UDP/TLS/RTP/SAVPF 111\na=mid:2\na=recvonly\na=rtpmap:111 opus/48000/2\n",
        VIDEO_HEAD.replace("BUNDLE 0 1 2", "BUNDLE 0 2")
    ))
    .unwrap();
    let audio = offer.audio.as_ref().unwrap();
    assert_eq!((audio.section, audio.mid.as_str()), (2, "2"));
    let answer = answer(&offer, |_| ());
    assert_lines(&answer, &["a=group:BUNDLE 0 2"]);
    let (_, rest) = answer
        .split_once("m=audio 0 UDP/TLS/RTP/SAVPF 111\r\n")
        .unwrap();
    let (stopped, live) = rest
        .split_once("m=audio 40123 UDP/TLS/RTP/SAVPF 111\r\n")
        .unwrap();
    assert!(stopped.contains("a=mid:1\r\n"));
    assert!(live.contains("a=mid:2\r\n"));
    assert_eq!(answer.matches("a=mid:2\r\n").count(), 1);
}

#[test]
fn reads_the_peers_message_size() {
    for (offered, expected) in [("4096", 4096), ("0", 262_144), ("999999", 262_144)] {
        let offer = parse(&format!(
            "{VIDEO_HEAD}m=application 9 UDP/DTLS/SCTP webrtc-datachannel\na=mid:1\n\
             a=max-message-size:{offered}\n"
        ))
        .unwrap();
        assert_eq!(offer.application.unwrap().max_message_size, expected);
    }
}

#[test]
fn keeps_the_offers_bundle_order() {
    let (session, video) = VIDEO_HEAD.split_once("m=video").unwrap();
    let offer = parse(&format!(
        "{}m=audio 0 UDP/TLS/RTP/SAVPF 111\na=mid:a\na=bundle-only\na=recvonly\n\
         a=rtpmap:111 opus/48000/2\nm=video{}",
        session.replace("0 1 2", "v a"),
        video.replace("a=mid:0", "a=mid:v")
    ))
    .unwrap();
    assert_eq!((offer.video.section, offer.video.mid.as_str()), (1, "v"));
    let audio = offer.audio.as_ref().unwrap();
    assert_eq!((audio.section, audio.mid.as_str()), (0, "a"));
    assert_lines(
        &answer(&offer, |_| ()),
        &[
            "a=group:BUNDLE v a",
            "m=audio 40123 UDP/TLS/RTP/SAVPF 111",
            "m=video 40123 UDP/TLS/RTP/SAVPF 104",
            "a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1",
        ],
    );
}

#[test]
fn opus_parameters_and_direction() {
    let audio = |fmtp: &str| {
        let offer = parse(&format!(
            "{VIDEO_HEAD}m=audio 9 UDP/TLS/RTP/SAVPF 111\na=mid:1\na=sendrecv\n\
             a=rtpmap:111 opus/48000/2\na=fmtp:111 {fmtp}\n"
        ));
        offer.unwrap()
    };
    let mut offer = audio("minptime=10;useinbandfec=1");
    assert!(offer.audio_send_enabled());
    let stereo = "a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1";
    assert_lines(&answer(&offer, |_| ()), &[stereo]);

    // The browser's own stereo=0 is kept; what we send is still announced as stereo.
    offer.audio.as_mut().unwrap().fmtp =
        " minptime=10 ; stereo=0 ; sprop-stereo=0 ; useinbandfec=1 ; ".to_owned();
    let mono = "a=fmtp:111 minptime=10;stereo=0;sprop-stereo=1;useinbandfec=1";
    assert_lines(&answer(&offer, |_| ()), &[mono]);

    let mut offer = audio("minptime=10; stereo=1 \t; useinbandfec=1");
    assert!(offer.audio.as_ref().unwrap().stereo);
    for (direction, enabled) in [
        (Direction::SendRecv, true),
        (Direction::Inactive, false),
        (Direction::SendOnly, false),
        (Direction::RecvOnly, true),
    ] {
        offer.sections[1].direction = direction;
        assert_eq!(offer.audio_send_enabled(), enabled, "{direction:?}");
    }
}

#[test]
fn numbers_read_like_strtoul() {
    for (text, expected) in [
        ("102 x", Some((102, " x"))),
        (" +5/a", Some((5, "/a"))),
        ("-1", Some((u64::MAX, ""))),
        ("-18446744073709551611", Some((5, ""))),
        ("18446744073709551616", Some((u64::MAX, ""))),
        ("-99999999999999999999", Some((u64::MAX, ""))),
        ("0x10", Some((0, "x10"))),
        ("- 5", None),
        ("", None),
    ] {
        let expected = expected.map(|(value, rest)| (value, rest.as_bytes()));
        assert_eq!(parse_c_integer(text.as_bytes(), 10), expected, "{text:?}");
    }
}

/// Each line holds an offer, what the original's parser made of it, and its answers to it.
#[test]
fn replays_the_original() {
    let recording = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/sdp-stun/sdp.jsonl"
    ));
    assert!(!recording.is_empty());
    for (number, line) in recording.lines().enumerate() {
        let case: Value = serde_json::from_str(line).unwrap();
        let sdp = case["sdp"].as_str().unwrap();
        let offer = parse_offer(sdp, case["codec"].as_str());
        let context = format!("line {} {:?} {sdp:?}", number + 1, case["codec"]);
        let expected = &case["offer"];
        let Ok(offer) = offer else {
            assert!(expected.is_null(), "rejected: {context}");
            continue;
        };
        assert_eq!(
            recorded_form(&offer),
            without_candidates(expected),
            "{context}"
        );
        assert_eq!(offer.candidates, recorded_candidates(expected), "{context}");
        for answer in case["answers"].as_array().unwrap() {
            let expected = answer[1]
                .as_str()
                .map(|a| a.replace("cname:tailrtc", "cname:remota"));
            assert_eq!(
                replay_answer(&offer, &answer[0]).ok(),
                expected,
                "{context} {}",
                answer[0]
            );
        }
    }
}

fn recorded_form(offer: &Offer) -> Value {
    let (v, fb) = (&offer.video, offer.video.feedback);
    json!({
        "ufrag": offer.remote_ufrag,
        "pwd": offer.remote_pwd,
        "fingerprint": offer.remote_fingerprint,
        "setup": offer.remote_setup as u8,
        "video": [
            v.section, v.mid, v.codec as u8, v.pt, v.rtx_pt.unwrap_or(0), v.h264_profile_level_id,
            v.h265_profile_id, v.fmtp, u8::from(v.rtcp_mux), u8::from(fb.nack),
            u8::from(fb.nack_pli), u8::from(fb.ccm_fir), u8::from(fb.transport_cc),
            v.playout_delay_ext_id.unwrap_or(0), v.twcc_ext_id.unwrap_or(0),
        ],
        "audio": offer.audio.as_ref().map(|a| json!([
            a.section, a.mid, a.pt.unwrap_or(0), u8::from(a.stereo), a.fmtp,
            u8::from(offer.audio_send_enabled()),
        ])),
        "application": offer.application.as_ref().map(|a| {
            json!([a.section, a.mid, a.sctp_port, a.max_message_size])
        }),
        "sections": offer.sections.iter().map(|s| json!([
            s.kind, s.proto, s.first_fmt, s.mid, s.port, u8::from(s.bundle_only), s.direction as u8,
        ])).collect::<Vec<_>>(),
        "bundle": offer.bundle_mids,
    })
}

fn without_candidates(recorded: &Value) -> Value {
    let mut recorded = recorded.clone();
    if let Some(fields) = recorded.as_object_mut() {
        fields.remove("candidates");
    }
    recorded
}

fn recorded_candidates(recorded: &Value) -> Vec<SocketAddr> {
    let candidates = recorded["candidates"].as_array().unwrap();
    candidates
        .iter()
        .map(|c| {
            let port = u16::try_from(c[1].as_u64().unwrap()).unwrap();
            SocketAddr::new(c[0].as_str().unwrap().parse().unwrap(), port)
        })
        .collect()
}

fn replay_answer(offer: &Offer, recorded: &Value) -> Result<String, SdpError> {
    let text = |name: &str| recorded[name].as_str().unwrap();
    let number = |name: &str| u32::try_from(recorded[name].as_u64().unwrap()).unwrap();
    let host_ips: Vec<String> = serde_json::from_value(recorded["ips"].clone()).unwrap();
    let params = AnswerParams {
        offer,
        local_ufrag: text("ufrag"),
        local_pwd: text("pwd"),
        local_fingerprint: text("fp"),
        is_dtls_server: number("server") != 0,
        video_ssrc: number("video_ssrc"),
        rtx_ssrc: number("rtx_ssrc"),
        audio_ssrc: number("audio_ssrc"),
        accept_audio: number("audio") != 0,
        accept_application: number("app") != 0,
        sdp_version: number("version"),
        local_port: u16::try_from(number("port")).unwrap(),
        host_ips: &host_ips,
    };
    // "tailrtc" is one byte longer than "remota", which matters at the capacity limit.
    let shortened = generate_answer(&params, usize::MAX)?
        .matches("cname:")
        .count();
    generate_answer(&params, (number("cap") as usize).saturating_sub(shortened))
}
