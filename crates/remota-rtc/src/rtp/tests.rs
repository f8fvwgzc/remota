//! Port of `test_rtp_packetizer.c`, without its session tests.

use super::*;
use crate::slab::{SLAB_SLOTS, SLOT_SIZE};

struct Capture {
    buf: [u8; SLOT_SIZE - 32],
    packets: Vec<Vec<u8>>,
    room: usize,
}

impl Capture {
    fn new() -> Self {
        Self {
            buf: [0; SLOT_SIZE - 32],
            packets: Vec::new(),
            room: usize::MAX,
        }
    }
}

impl PacketSink for Capture {
    fn acquire(&mut self) -> Option<&mut [u8]> {
        (self.packets.len() < self.room).then_some(&mut self.buf[..])
    }

    fn commit(&mut self, len: usize) -> Result<(), PacketizeError> {
        self.packets.push(self.buf[..len].to_vec());
        Ok(())
    }
}

fn packetize(sender: &mut RtpSender, frame: &VideoFrame<'_>) -> Vec<Vec<u8>> {
    let mut capture = Capture::new();
    let expected = sender.packet_count(frame);
    let count = sender.packetize(frame, &mut capture).expect("room");
    assert_eq!(count, capture.packets.len());
    assert_eq!(count, expected as usize);
    capture.packets
}

fn avcc(nals: &[&[u8]]) -> Vec<u8> {
    let with_len = |nal: &&[u8]| [&(nal.len() as u32).to_be_bytes()[..], nal].concat();
    nals.iter().flat_map(with_len).collect()
}

/// `header`, then `len - header.len()` counting bytes.
fn nal(header: &[u8], len: usize) -> Vec<u8> {
    let body = (header.len()..len).map(|i| i as u8);
    header.iter().copied().chain(body).collect()
}

fn h264(data: &[u8], is_avcc: bool, rtp_timestamp_90khz: u32) -> VideoFrame<'_> {
    VideoFrame {
        codec: VideoCodec::H264,
        data,
        is_avcc,
        rtp_timestamp_90khz,
        ..Default::default()
    }
}

fn h265(data: &[u8], rtp_timestamp_90khz: u32) -> VideoFrame<'_> {
    VideoFrame {
        codec: VideoCodec::H265,
        ..h264(data, true, rtp_timestamp_90khz)
    }
}

fn has_marker(packet: &[u8]) -> bool {
    packet[1] & 0x80 != 0
}

#[test]
fn h264_keyframe_is_stap_a_and_fu_a() {
    let mut sender = RtpSender::new(0xAABB_CCDD, 104, 1180);
    let data = avcc(&[&nal(&[0x65], 3000)]);
    let mut sps = [0x42; 16];
    sps[0] = 0x47;
    let mut pps = [0x24; 8];
    pps[0] = 0x28;
    let frame = VideoFrame {
        is_keyframe: true,
        sps: &sps,
        pps: &pps,
        ..h264(&data, true, 90_000)
    };
    let packets = packetize(&mut sender, &frame);
    assert_eq!(packets.len(), 4);
    assert!(!has_marker(&packets[0]));
    assert_eq!(packets[0][1] & 0x7F, 104);
    // The higher of both NRI values.
    assert_eq!(packets[0][12], 0x40 | 24);
    assert_eq!((packets[1][12] & 0x1F, packets[1][13]), (28, 0x80 | 5));
    assert!(!has_marker(&packets[2]));
    assert_eq!(packets[2][13], 5);
    assert!(has_marker(&packets[3]));
    assert_eq!(packets[3][13], 0x40 | 5);
}

#[test]
fn avcc_lengths_that_look_like_start_codes() {
    let mut sender = RtpSender::new(0xAABB_CCDD, 104, 1180);
    // 00 00 01 2C
    let packets = packetize(
        &mut sender,
        &h264(&avcc(&[&nal(&[0x41], 300)]), true, 91_000),
    );
    assert_eq!(packets.len(), 1);
    assert_eq!((packets[0].len(), packets[0][12]), (12 + 300, 0x41));

    // 00 00 00 01
    let data = avcc(&[&[0x09], &nal(&[0x41], 10)]);
    let packets = packetize(&mut sender, &h264(&data, true, 92_000));
    assert_eq!(packets.len(), 2);
    assert_eq!((packets[0].len(), packets[0][12]), (12 + 1, 0x09));
    assert!(!has_marker(&packets[0]));
    assert_eq!((packets[1].len(), packets[1][12]), (12 + 10, 0x41));
    assert!(has_marker(&packets[1]));
}

#[test]
fn malformed_avcc_makes_no_packets() {
    let mut sender = RtpSender::new(1, 104, 1180);
    for data in [
        [0xFF, 0xFF, 0xFF, 0xFF, 0x41, 0, 0, 0],
        [0, 0, 1, 0, 0x41, 0, 0, 0],
    ] {
        assert!(packetize(&mut sender, &h264(&data, true, 0)).is_empty());
    }
    let empty = h264(&[], true, 0);
    assert_eq!(
        sender.packetize(&empty, &mut Capture::new()),
        Err(PacketizeError)
    );
}

#[test]
fn only_the_last_of_100_nals_has_the_marker() {
    let mut sender = RtpSender::new(1, 104, 1180);
    let nals: Vec<_> = (0..100).map(|i| [0x41, i, 0xAA, 0xBB]).collect();
    let nals: Vec<_> = nals.iter().map(|nal| &nal[..]).collect();
    let packets = packetize(&mut sender, &h264(&avcc(&nals), true, 93_000));
    assert_eq!(packets.len(), 100);
    assert!(!packets[..99].iter().any(|packet| has_marker(packet)));
    assert!(has_marker(&packets[99]));
}

#[test]
fn annex_b_with_playout_delay_and_sender_report() {
    let mut sender = RtpSender::new(0xAABB_CCDD, 104, 1180);
    sender.set_playout_delay_ext(5);
    let data = [&[0, 0, 0, 1][..], &nal(&[0x41], 200)].concat();
    let packets = packetize(&mut sender, &h264(&data, false, 94_000));
    assert_eq!(packets.len(), 1);
    let packet = &packets[0];
    assert_eq!((packet[0], packet.len()), (0x90, 20 + 200));
    assert!(has_marker(packet));
    assert_eq!(
        packet[12..21],
        [0xBE, 0xDE, 0, 1, 5 << 4 | 2, 0, 0, 0, 0x41]
    );

    sender.last_rtp_mono_ms = 10_000;
    let report = sender
        .sender_report(90_000, 1_700_000_000_000_000, 10_500)
        .expect("a clock rate");
    assert_eq!(report[1], 200);
    assert_eq!(report[16..20], (94_000u32 + 500 * 90).to_be_bytes());
    assert_eq!(sender.sender_report(0, 0, 0), None);
}

const NOW_US: u64 = 1_700_000_000_000_000;

#[test]
fn pli_and_fir_for_this_stream_only() {
    let mut last_fir = None;
    let truncated = parse_rtcp(&[0x81, 206, 0, 2, 0, 0], 0xAABB_CCDD, NOW_US, &mut last_fir);
    assert_eq!(truncated, RtcpEvents::default());

    let feedback = |ssrc: [u8; 4], fir_seq: u8| {
        [
            [0x81, 206, 0, 2],
            [0, 0, 0, 1],
            ssrc,
            [0x84, 206, 0, 4],
            [0, 0, 0, 1],
            ssrc,
            ssrc,
            [fir_seq, 0, 0, 0],
        ]
        .concat()
    };
    let wrong = feedback([0x11, 0x22, 0x33, 0x44], 1);
    let events = parse_rtcp(&wrong, 0xAABB_CCDD, NOW_US, &mut last_fir);
    assert!(!events.got_pli && !events.got_fir);

    let first = feedback([0xAA, 0xBB, 0xCC, 0xDD], 1);
    let events = parse_rtcp(&first, 0xAABB_CCDD, NOW_US, &mut last_fir);
    assert!(events.got_pli && events.got_fir);

    let repeated = parse_rtcp(&first[12..], 0xAABB_CCDD, NOW_US, &mut last_fir);
    assert!(!repeated.got_fir);

    let next = feedback([0xAA, 0xBB, 0xCC, 0xDD], 2);
    assert!(parse_rtcp(&next[12..], 0xAABB_CCDD, NOW_US, &mut last_fir).got_fir);
}

fn hevc_sender() -> RtpSender {
    let mut sender = RtpSender::new(0xCAFE_BABE, 108, 1180);
    sender.set_playout_delay_ext(5);
    sender.set_twcc_ext(3);
    sender
}

#[test]
fn h265_keyframe_is_ap_and_fu_and_can_be_resent() {
    let mut sender = hevc_sender();
    assert_eq!((sender.header_len(), sender.twcc_offset()), (24, 21));
    let idr = nal(&[19 << 1, 1], 2600);
    let data = avcc(&[&idr]);
    let frame = VideoFrame {
        is_keyframe: true,
        vps: &[0x40, 1, 0x0C, 1, 0xFF, 0xFF, 1, 0x60, 0, 0, 3, 0],
        sps: &[0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0x90],
        pps: &[0x44, 1, 0xC1, 0x72, 0xB4, 0x62, 0x40, 0],
        ..h265(&data, 180_000)
    };
    let packets = packetize(&mut sender, &frame);
    assert_eq!(packets.len(), 4);
    assert_eq!(packets[0][0], 0x90);
    assert_eq!(packets[0][12..17], [0xBE, 0xDE, 0, 2, 5 << 4 | 2]);
    assert_eq!((packets[0][20], packets[0][23]), (3 << 4 | 1, 0));
    assert_eq!(packets[0][24..26], [48 << 1, 1]);
    assert!(!has_marker(&packets[0]));

    for (packet, fu_header) in packets[1..].iter().zip([0x80 | 19, 19, 0x40 | 19]) {
        assert_eq!(packet[24..27], [49 << 1, 1, fu_header]);
    }
    assert!(!has_marker(&packets[2]) && has_marker(&packets[3]));
    let body: Vec<_> = packets[1..]
        .iter()
        .flat_map(|p| &p[27..])
        .copied()
        .collect();
    assert_eq!(body, idr[2..]);

    let rtx = Rtx {
        pt: 109,
        ssrc: 0xDEAD_BEEF,
        seq: 42,
        twcc_offset: 21,
        twcc_seq: 0x1234,
    };
    let original = &packets[1];
    let mut out = [0; SLOT_SIZE];
    let len = rtx.build(original, 24, &mut out).expect("room");
    assert_eq!(len, original.len() + 2);
    assert_eq!(out[1] & 0x7F, 109);
    assert_eq!(out[2..4], [0, 42]);
    assert_eq!(out[8..12], [0xDE, 0xAD, 0xBE, 0xEF]);
    assert_eq!(out[21..23], [0x12, 0x34]);
    assert_eq!(out[24..26], original[2..4]);
    assert_eq!(out[26..len], original[24..]);

    assert_eq!(rtx.build(original, 24, &mut out[..len - 1]), None);
    assert_eq!(rtx.build(original, 8, &mut out), None);
    assert_eq!(rtx.build(original, original.len() + 1, &mut out), None);
}

#[test]
fn nack_ids_wrap_and_are_capped() {
    let nack = |entries: &[[u8; 4]]| {
        let words = entries.len() as u8 + 2;
        let head = [
            [0x81, 205, 0, words],
            [0, 0, 0, 1],
            [0xCA, 0xFE, 0xBA, 0xBE],
        ];
        let packet = [&head, entries].concat().concat();
        let events = parse_rtcp(&packet, 0xCAFE_BABE, NOW_US, &mut None);
        assert!(events.got_nack);
        events.nack_seqs
    };
    assert_eq!(nack(&[[0x01, 0xF4, 0, 5]]), [500, 501, 503]);
    assert_eq!(nack(&[[0xFF, 0xFF, 0, 5]]), [0xFFFF, 0, 2]);
    let many: Vec<_> = (0..20).map(|i| [0, (i * 5) as u8, 0xFF, 0xFF]).collect();
    assert_eq!(nack(&many).len(), 256);
}

#[test]
fn tiny_h265_nals_and_oversized_parameter_sets() {
    let mut sender = hevc_sender();
    let packets = packetize(&mut sender, &h265(&avcc(&[&[0x46], &[2, 1]]), 181_000));
    assert_eq!(packets.len(), 2);
    assert_eq!(packets[0].len(), 24 + 1);
    assert!(!has_marker(&packets[0]));
    assert_eq!(packets[1].len(), 24 + 2);
    assert!(has_marker(&packets[1]));

    let data = avcc(&[&nal(&[19 << 1, 1], 16)]);
    let frame = VideoFrame {
        is_keyframe: true,
        vps: &nal(&[0x40, 1], 500),
        sps: &nal(&[0x42, 1], 500),
        pps: &nal(&[0x44, 1], 500),
        ..h265(&data, 182_000)
    };
    let packets = packetize(&mut sender, &frame);
    assert_eq!(packets.len(), 4);
    for (packet, first) in packets.iter().zip([0x40, 0x42, 0x44]) {
        assert_eq!((packet.len(), packet[24]), (24 + 500, first));
    }
    assert_eq!(packets[3].len(), 24 + 16);
    assert!(has_marker(&packets[3]));
}

#[test]
fn packet_count_is_known_before_sending() {
    let mut sender = RtpSender::new(0x1122_3344, 96, 1180);
    let nals: Vec<_> = (0..10).map(|_| nal(&[0x41], 1200)).collect();
    let data: Vec<_> = nals
        .iter()
        .flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat())
        .collect();
    let frame = h264(&data, false, 90_000);
    assert_eq!(sender.packet_count(&frame), 20);

    let mut capture = Capture::new();
    capture.room = 19;
    assert_eq!(sender.packetize(&frame, &mut capture), Err(PacketizeError));
    assert_eq!((capture.packets.len(), sender.seq), (19, 20));

    let huge = avcc(&[&vec![0x65; (SLAB_SLOTS as usize + 10) * 1180]]);
    let frame = VideoFrame {
        is_keyframe: true,
        ..h264(&huge, true, 180_000)
    };
    assert!(sender.packet_count(&frame) > SLAB_SLOTS);
}

#[test]
fn playout_delay_follows_rtt() {
    let mut sender = RtpSender::new(0x1234_5678, 104, 1180);
    sender.set_playout_delay_ext(5);
    let data = [0, 0, 0, 1, 0x41, 0x5A];
    // 17 ms and a missing RTT keep the previous value.
    for (rtt_ms, max_10ms) in [(1.5, 0), (8.0, 2), (17.0, 2), (45.0, 10), (0.0, 10)] {
        sender.update_playout_delay(rtt_ms);
        let packets = packetize(&mut sender, &h264(&data, false, 90_000));
        assert_eq!(packets[0][16..20], [5 << 4 | 2, 0, 0, max_10ms]);
    }
}
