//! Offers that change what a running session does, and what gets chosen from an offer.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use remota_rtc::{AUDIO_MAX_PAYLOAD, VideoCodec};

use crate::client::{AUDIO_PT, Call, H264, H265, IPV4, Offer, Slice, config, field, new_engine};

const HOST_IPS: fn() -> Vec<String> = || vec!["127.0.0.1".into()];

/// A valid Opus packet of `size` bytes, nearly all of it padding.
fn padded_opus(size: usize) -> Vec<u8> {
    let mut packet = vec![0xFF, 0x41];
    let mut padding = size - 4;
    while padding > 255 {
        packet.push(255);
        padding -= 255;
    }
    packet.extend([(padding - 1) as u8, 0xFF, 0xFE]);
    packet.resize(size, 0);
    packet
}

#[test]
fn audio_can_be_added_and_removed() {
    let mut call = Call::connect(|_| {});
    assert!(!call.engine.stats().audio_enabled);
    assert_eq!(call.engine.send_audio_packet(&padded_opus(100), 0), Ok(()));

    let offer = Offer {
        audio: Some("recvonly"),
        ..call.offer.clone()
    };
    let answer = call
        .engine
        .renegotiate_offer(&offer.to_sdp(), &HOST_IPS())
        .unwrap();
    assert!(field(&answer, "m=audio ").ends_with(" UDP/TLS/RTP/SAVPF 111"));
    assert!(answer.contains("a=rtpmap:111 opus/48000/2\r\n"));
    // The same session, one version further.
    let origin = |sdp: &str| field(sdp, "o=").split(' ').nth(2).unwrap().parse::<u32>();
    assert_eq!(origin(&answer), origin(&call.answer).map(|n| n + 1));
    for prefix in [
        "a=ice-ufrag:",
        "a=ice-pwd:",
        "a=fingerprint:",
        "a=ssrc-group:FID ",
    ] {
        assert_eq!(field(&answer, prefix), field(&call.answer, prefix));
    }
    let stats = call.engine.stats();
    assert!(stats.audio_enabled && stats.audio_stereo);
    assert_eq!(stats.negotiated_audio_pt, AUDIO_PT);

    let sizes = [32, 32, 482, 640, 1024, AUDIO_MAX_PAYLOAD];
    for (size, i) in sizes.into_iter().zip(1..) {
        let opus = padded_opus(size);
        call.engine.send_audio_packet(&opus, i * 960).unwrap();
        let packet = call.browser.receive_rtp(1).remove(0);
        assert_eq!((packet.pt, packet.timestamp), (AUDIO_PT, i * 960));
        assert_eq!(packet.payload, opus);
        assert_eq!(packet.marker, i == 1);
    }
    for size in [0, AUDIO_MAX_PAYLOAD + 1] {
        let refused = call
            .engine
            .send_audio_packet(&vec![1; size], 0)
            .unwrap_err();
        assert_eq!(refused.0, "audio packet is empty or too long");
    }
    let sent = sizes.len() as u64;
    let stats = call.stats_when("the statistics", |stats| stats.audio_packets_sent >= sent);
    assert!(stats.audio_bytes_sent > 0);
    // Audio does not disturb the video stream.
    let slice = Slice::new(true, 64, 3);
    assert_eq!(call.engine.send_video_frame(&slice.frame(1)), Ok(2));
    call.browser.receive_rtp(2);

    let offer = Offer {
        audio: Some("inactive"),
        ..call.offer.clone()
    };
    let answer = call
        .engine
        .renegotiate_offer(&offer.to_sdp(), &HOST_IPS())
        .unwrap();
    assert!(answer.contains("a=inactive\r\n"));
    let stats = call.engine.stats();
    assert!(!stats.audio_enabled && !stats.audio_stereo);
    assert_eq!(call.engine.send_audio_packet(&padded_opus(32), 0), Ok(()));
    thread::sleep(Duration::from_millis(30));
    assert_eq!(call.engine.stats().audio_packets_sent, sent);
    assert!(call.engine.stats().connected);
}

#[test]
fn an_offer_for_other_video_is_refused_and_changes_nothing() {
    let mut call = Call::connect(|offer| offer.audio = Some("recvonly"));
    let refusal = |offer: &str, host_ips: &[String]| {
        call.engine
            .renegotiate_offer(offer, host_ips)
            .unwrap_err()
            .0
    };
    let moved = Offer {
        video: vec![(120, H264.1, H264.2)],
        audio: None,
        ..call.offer.clone()
    };
    assert_eq!(refusal(&moved.to_sdp(), &HOST_IPS()), "rc=-4");
    assert_eq!(refusal("v=0\r\n", &HOST_IPS()), "rc=-3");
    assert_eq!(refusal(&call.offer.to_sdp(), &[]), "rc=-1");
    let second = call.engine.handle_offer(&call.offer.to_sdp(), &HOST_IPS());
    assert_eq!(second.unwrap_err().0, "rc=-2");

    assert!(call.engine.stats().audio_enabled);
    let slice = Slice::new(true, 64, 3);
    assert_eq!(call.engine.send_video_frame(&slice.frame(1)), Ok(2));
    call.browser.receive_rtp(2);
}

#[test]
fn main10_is_chosen_where_it_is_offered() {
    const MAIN10: &str = "level-id=120;profile-id=2;tier-flag=0;tx-mode=SRST";
    let h264 = (H264.0, H264.1, H264.2);
    let main = (114, "H265", H265.2);
    for (video, profile) in [
        (vec![main, (116, "H265", MAIN10), h264], 2),
        (vec![main, h264], 1),
    ] {
        let engine = new_engine(&config(), &Arc::default());
        engine.set_preferred_codec(Some("H265"));
        engine.set_prefer_h265_main10(true);
        let offer = Offer {
            video,
            ..Offer::new(&["AB"; 32].join(":"))
        };
        let answer = engine.handle_offer(&offer.to_sdp(), &HOST_IPS()).unwrap();
        assert!(answer.contains(&format!("profile-id={profile}")));
        let stats = engine.stats();
        assert_eq!(stats.negotiated_codec, VideoCodec::H265);
        assert_eq!(stats.negotiated_h265_profile_id, profile);
    }
}

#[test]
fn a_refused_first_offer_can_be_followed_by_a_good_one() {
    let call = Call::start(IPV4, |_| {});
    let engine = new_engine(&config(), &Arc::default());
    let sdp = call.offer.to_sdp();
    let refusal = |offer: &str, ips: &[String]| engine.handle_offer(offer, ips).unwrap_err().0;
    assert_eq!(refusal(&sdp, &[]), "rc=-1");
    assert_eq!(refusal("not SDP", &HOST_IPS()), "rc=-3");
    let early = engine.renegotiate_offer(&sdp, &HOST_IPS());
    assert_eq!(early.unwrap_err().0, "rc=-2");
    assert!(engine.handle_offer(&sdp, &HOST_IPS()).is_ok());
}
