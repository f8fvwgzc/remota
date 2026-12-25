//! Video on its way to the browser, and the browser's feedback about it.

use std::collections::BTreeMap;
use std::thread;
use std::time::Duration;

use remota_rtc::internals::PacketKind;
use remota_rtc::{VideoCodec, VideoFrame};

use crate::client::{Call, Endpoint, H265, IPV4, PPS, RTX_PT, Rtp, SPS, Slice, VIDEO_PT, wait_for};

/// Puts the NAL units of consecutive packets back together.
fn nal_units(codec: VideoCodec, packets: &[Rtp]) -> Vec<Vec<u8>> {
    let mut units: Vec<Vec<u8>> = vec![];
    for packet in packets {
        let payload = &packet.payload[..];
        let (kind, header_len) = match codec {
            VideoCodec::H264 => (payload[0] & 0x1F, 1),
            VideoCodec::H265 => (payload[0] >> 1 & 0x3F, 2),
        };
        let body = &payload[header_len..];
        match (codec, kind) {
            (VideoCodec::H264, 24) | (VideoCodec::H265, 48) => {
                let mut rest = body;
                while let Some((len, tail)) = rest.split_first_chunk::<2>() {
                    let (unit, tail) = tail.split_at(u16::from_be_bytes(*len).into());
                    units.push(unit.to_vec());
                    rest = tail;
                }
            }
            (VideoCodec::H264, 28) | (VideoCodec::H265, 49) => {
                let (fragment, body) = (body[0], &body[1..]);
                if fragment & 0x80 != 0 {
                    units.push(match codec {
                        VideoCodec::H264 => vec![payload[0] & 0xE0 | fragment & 0x1F],
                        VideoCodec::H265 => {
                            vec![payload[0] & 0x81 | (fragment & 0x3F) << 1, payload[1]]
                        }
                    });
                }
                units.last_mut().unwrap().extend(body);
            }
            _ => units.push(payload.to_vec()),
        }
    }
    units
}

#[test]
fn the_browsers_feedback_is_acted_on() {
    let mut call = Call::connect(|_| {});
    let (video_ssrc, rtx_ssrc) = call.video_ssrcs();
    assert!(video_ssrc != 0 && rtx_ssrc != 0 && video_ssrc != rtx_ssrc);

    // Neither an oversized datagram nor a stranger's alert ends the session.
    call.browser.endpoint.send(&[0x16; 1700]);
    Endpoint::new(IPV4, call.engine.local_port()).send(&[0x15; 64]);

    call.browser.send_pli(video_ssrc);
    wait_for("the keyframe request", || {
        call.events.keyframe_requests() == 1
    });
    let stats = call.engine.stats();
    assert!(stats.connected);
    assert_eq!(stats.pli_count, 1);
    assert_eq!(call.events.disconnected(), 0);

    let slice = Slice::new(true, 64, 0xAB);
    assert_eq!(call.engine.send_video_frame(&slice.frame(90_000)), Ok(2));
    let packets = call.browser.receive_rtp(2);
    assert!(
        packets
            .iter()
            .all(|p| p.pt == VIDEO_PT && p.ssrc == video_ssrc && p.timestamp == 90_000)
    );
    assert_eq!(packets.each_marker(), [false, true]);
    assert_eq!(
        nal_units(VideoCodec::H264, &packets),
        [&SPS[..], &PPS, slice.nal()]
    );
    let stats = call.stats_when("the statistics", |stats| stats.packets_sent >= 2);
    assert_eq!(stats.packets_sent, 2);
    assert_eq!((stats.frames_sent, stats.keyframes_sent), (1, 1));
    assert!(stats.bytes_sent > 0);

    call.browser.send_nack(video_ssrc, &[packets[0].seq]);
    let [resent] = &call.browser.receive_rtp(1)[..] else {
        unreachable!()
    };
    assert_eq!((resent.pt, resent.ssrc), (RTX_PT, rtx_ssrc));
    let original = resent.clone().into_original();
    assert_eq!(original.seq, packets[0].seq);
    assert_eq!(original.payload, packets[0].payload);
    let stats = call.stats_when("the statistics", |stats| {
        stats.retransmitted_packets_sent > 0
    });
    assert_eq!(stats.retransmitted_packets_sent, 1);
    assert!(stats.nack_count >= 1 && stats.retransmitted_bytes_sent > 0);

    // Reports follow twice a second once there is something to report.
    call.browser
        .run_until("a sender report", |browser| browser.sender_reports > 0);
    assert!(call.engine.stats().rtcp_sr_sent > 0);
}

trait Markers {
    fn each_marker(&self) -> Vec<bool>;
}

impl Markers for Vec<Rtp> {
    fn each_marker(&self) -> Vec<bool> {
        self.iter().map(|packet| packet.marker).collect()
    }
}

#[test]
fn feedback_that_was_not_encrypted_is_ignored() {
    let call = Call::connect(|_| {});
    let (video_ssrc, _) = call.video_ssrcs();
    let mut pli = vec![0x81, 206, 0, 2, 0, 0, 0, 1];
    pli.extend(video_ssrc.to_be_bytes());
    call.browser.endpoint.send(&pli);
    pli.extend([0; 14]);
    call.browser.endpoint.send(&pli);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(call.engine.stats().pli_count, 0);
    assert_eq!(call.events.keyframe_requests(), 0);
}

#[test]
fn h265_frames_arrive_intact() {
    let mut call = Call::connect(|offer| offer.video = vec![H265]);
    let nal = |kind: u8, len: usize| -> Vec<u8> {
        [kind << 1, 1]
            .into_iter()
            .chain((2..len).map(|i| (i % 251) as u8 | 1))
            .collect()
    };
    let (vps, sps, pps) = (nal(32, 24), nal(33, 40), nal(34, 8));
    // One that has to be split, and one that has not.
    let slices = [nal(19, 5000), nal(19, 300)];
    let annex_b: Vec<u8> = slices
        .iter()
        .flat_map(|slice| [&[0, 0, 0, 1], &slice[..]].concat())
        .collect();
    let frame = VideoFrame {
        codec: VideoCodec::H265,
        data: &annex_b,
        is_avcc: false,
        rtp_timestamp_90khz: 3000,
        is_keyframe: true,
        vps: &vps,
        sps: &sps,
        pps: &pps,
    };
    let count = call.engine.send_video_frame(&frame).unwrap();
    let packets = call.browser.receive_rtp(count);
    let [first, second] = slices;
    assert_eq!(
        nal_units(VideoCodec::H265, &packets),
        [vps, sps, pps, first, second]
    );
    assert_eq!(call.engine.stats().negotiated_codec, VideoCodec::H265);
}

/// Loses one packet in ten, resent ones included, and still gets every frame.
#[test]
fn lost_packets_are_resent_until_they_arrive() {
    const FRAMES: u32 = 100;
    let mut call = Call::connect(|_| {});
    let (video_ssrc, _) = call.video_ssrcs();
    let (mut random, mut is_first) = (1_u32, true);
    call.browser.loses = Box::new(move || {
        random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        // Without the first packet it would be unknown where the stream starts.
        !std::mem::take(&mut is_first) && (random >> 16) % 10 == 0
    });

    let slices: Vec<_> = (0..FRAMES)
        .map(|i| Slice::new(i == 0, 4000, i as u8))
        .collect();
    let mut received = BTreeMap::new();
    let mut first_seq = None;
    // Asks for what is missing before the last packet that came, and returns how much came.
    let mut work = |call: &mut Call| {
        call.browser.run_for(Duration::from_millis(10));
        for packet in call.browser.rtp.drain(..) {
            let first = *first_seq.get_or_insert(packet.seq);
            let packet = match packet.pt {
                RTX_PT => packet.into_original(),
                _ => packet,
            };
            received.insert(packet.seq.wrapping_sub(first), packet);
        }
        let end = received.last_key_value().map_or(0, |(i, _)| *i);
        let missing: Vec<u16> = (0..end)
            .filter(|i| !received.contains_key(i))
            .map(|i| first_seq.unwrap().wrapping_add(i))
            .collect();
        if !missing.is_empty() {
            call.browser.send_nack(video_ssrc, &missing);
        }
        received.len()
    };
    let mut sent = 0;
    for (slice, i) in slices.iter().zip(1..) {
        if i == FRAMES {
            // Nobody would miss the last packet if it got lost.
            call.browser.loses = Box::new(|| false);
        }
        let frame = slice.frame(i * 3000);
        sent += call.engine.send_video_frame(&frame).unwrap();
        work(&mut call);
    }
    let mut rounds = 0;
    while work(&mut call) < sent {
        rounds += 1;
        assert!(rounds < 500, "some packets never arrived");
    }

    assert_eq!(received.len(), sent);
    let packets: Vec<_> = received.into_values().collect();
    let units = nal_units(VideoCodec::H264, &packets);
    assert_eq!(units[..2], [&SPS[..], &PPS]);
    assert!(units[2..].iter().eq(slices.iter().map(Slice::nal)));
    let stats = call.engine.stats();
    assert!(call.browser.lost > sent / 20);
    assert!(stats.nack_count > 0 && stats.retransmitted_packets_sent > 0);
    assert_eq!(stats.slab_drops, 0);
    assert_eq!(call.events.keyframe_requests(), 0);
}

#[test]
fn a_nack_for_a_forgotten_packet_asks_for_a_keyframe() {
    let mut call = Call::connect(|_| {});
    let (video_ssrc, _) = call.video_ssrcs();
    let keyframe = Slice::new(true, 64, 0xAB);
    assert_eq!(call.engine.send_video_frame(&keyframe.frame(90_000)), Ok(2));
    let first_seq = call.browser.receive_rtp(2)[0].seq;

    // As many packets as the history holds, and a few more.
    let slice = Slice::new(false, 32, 0xCD);
    for i in 1..=2060 {
        let sent = call
            .engine
            .send_video_frame(&slice.frame(90_000 + i * 1500));
        assert_eq!(sent, Ok(1));
        if i % 32 == 0 {
            call.browser.run_for(Duration::from_millis(1));
        }
    }
    call.stats_when("the packets", |stats| stats.packets_sent >= 2062);
    assert_eq!(call.events.keyframe_requests(), 0);

    call.browser.send_nack(video_ssrc, &[first_seq]);
    wait_for("the keyframe request", || {
        call.events.keyframe_requests() == 1
    });
    assert_eq!(call.engine.stats().retransmitted_packets_sent, 0);
}

#[test]
fn nothing_is_sent_before_the_connection() {
    let call = Call::start(IPV4, |offer| offer.audio = Some("recvonly"));
    let slice = Slice::new(true, 64, 1);
    assert_eq!(call.engine.send_video_frame(&slice.frame(1)), Ok(0));
    assert_eq!(call.engine.send_audio_packet(&[1; 20], 960), Ok(()));
    call.nominate(1);
    // Nothing but checks, which come every 5 seconds or so by now.
    assert_eq!(call.engine.send_video_frame(&slice.frame(1)), Ok(0));
    let deadline = std::time::Instant::now() + Duration::from_millis(100);
    while std::time::Instant::now() < deadline {
        if let Some(packet) = call.browser.endpoint.receive() {
            let kind = remota_rtc::internals::classify_packet(&packet);
            assert_eq!(kind, PacketKind::Stun);
        }
    }
    assert_eq!(call.engine.stats().packets_sent, 0);
}
