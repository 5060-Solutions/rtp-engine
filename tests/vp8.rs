//! RFC 7741 descriptor and transport checks. These fixtures cover the
//! uncompressed VP8 header. The FFmpeg integration test covers decoded video.
#![cfg(feature = "video")]

use proptest::prelude::*;
use rtp_engine::rtp::{
    RtpPacket,
    video::{MAX_FRAME_BYTES, VideoError, Vp8Packetizer, Vp8Receiver, contains_pli},
};
use std::time::Duration;

const PT: u8 = 103;
const SSRC: u32 = 0xdead_beef;
const KEY: &[u8] = &[
    0x30, 0, 0, 0x9d, 0x01, 0x2a, 0x80, 0x02, 0x68, 0x01, 0x55, 6, 7,
];
const DELTA: &[u8] = &[0x31, 0, 0, 1, 2, 3, 4];

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn receiver() -> Vp8Receiver {
    Vp8Receiver::new(PT, SSRC).unwrap()
}
fn packet(seq: u16, ts: u32, marker: bool, descriptor: &[u8], data: &[u8]) -> RtpPacket {
    let mut p = RtpPacket::simple(PT, seq, ts, SSRC, [descriptor, data].concat());
    p.header.marker = marker;
    p
}

#[test]
fn accepts_optional_fields_and_both_picture_id_widths() {
    // The reserved bits on the first and second octets must be ignored.
    let cases: &[(&[u8], Option<u16>)] = &[
        (&[0x10], None),
        (&[0x58], None),
        (&[0x90, 0x0f], None),
        (&[0x90, 0x80, 0x7f], Some(127)),
        (&[0x90, 0x80, 0x80, 128], Some(128)),
        (&[0x90, 0xf0, 0xff, 0xff, 3, 0x62], Some(32767)),
        (&[0x90, 0x60, 255, 0x40], None),
        (&[0x90, 0x10, 0xff], None),
        (&[0x90, 0x20, 0xc0], None),
        (&[0x90, 0x30, 0xc1], None),
        (&[0x10], None),
    ];
    let mut rx = receiver();
    for (i, &(desc, expected)) in cases.iter().enumerate() {
        let p = packet(i as u16, i as u32, true, desc, KEY);
        let frames = rx.push_rtp(&p.to_bytes(), ms(0));
        assert_eq!(frames.len(), 1, "descriptor {desc:?}");
        assert!(frames[0].is_keyframe);
        assert_eq!(frames[0].picture_id, expected);
        assert_eq!(frames[0].data, KEY);
    }
}

#[test]
fn accepts_a_partition_boundary_and_padded_tail_across_rollover() {
    let mut rx = receiver();
    let first = packet(65534, u32::MAX, false, &[0x90, 0x80, 4], &KEY[..10]);
    let middle = packet(65535, u32::MAX, false, &[0x91, 0x80, 4], &KEY[10..11]);
    let mut last = packet(0, u32::MAX, true, &[0x81, 0x80, 4], &KEY[11..]);
    last.header.padding = true;
    last.payload.extend_from_slice(&[0, 0, 3]);
    assert_eq!(rx.push(&first, ms(0)), []);
    assert_eq!(rx.push_rtp(&last.to_bytes(), ms(1)), []);
    assert_eq!(rx.push(&last, ms(2)), []);
    let frames = rx.push(&middle, ms(3));
    assert_eq!(frames[0].data, KEY);
    assert_eq!(frames[0].timestamp, u32::MAX);
    assert_eq!(rx.stats().late_packets, 1);
    assert_eq!(rx.stats().lost_packets, 0);
    let frames = rx.push(&packet(1, 3749, true, &[0x30], DELTA), ms(40));
    assert_eq!(frames[0].data, DELTA);
    assert!(!frames[0].is_keyframe);
}

#[test]
fn truncated_extensions_and_wrong_starts_are_rejected() {
    let invalid: &[&[u8]] = &[
        &[0x90],
        &[0x90, 0x80],
        &[0x90, 0x80, 0x80],
        &[0x90, 0x40, 0, 0, 0, 0, 0],
        &[0x90, 0x60],
        &[0x90, 0x60, 1],
        &[0x90, 0x30],
        &[0x90, 0x10],
        &[0x90, 0xf0, 0x80, 1, 0xff],
        &[0x90, 0x80, 5],
        &[0x10],
        &[0x10, 0x30, 0],
    ];
    for &bad in invalid {
        let mut rx = receiver();
        assert_eq!(rx.push(&packet(1, 0, true, bad, &[]), ms(0)), []);
        assert_eq!(rx.stats().invalid_packets, 1, "{bad:?}");
        assert_eq!(rx.push(&packet(2, 1, true, &[0x10], KEY), ms(1)).len(), 1);
    }
    for bad in [&[0][..], &[0x11], &[0x90, 0x40, 7]] {
        let mut rx = receiver();
        assert_eq!(rx.push(&packet(1, 0, true, bad, KEY), ms(0)), []);
        assert_eq!(rx.stats().invalid_packets, 1);
    }
}

#[test]
fn conflicting_picture_ids_restarted_and_backward_partitions_are_rejected() {
    for bad in [&[0x80, 0x80, 5][..], &[0x10], &[0x11], &[0x00]] {
        let mut rx = receiver();
        rx.push(&packet(0, 0, false, &[0x90, 0x80, 1], &KEY[..10]), ms(0));
        rx.push(&packet(1, 0, false, &[0x11], &KEY[10..11]), ms(1));
        assert_eq!(rx.push(&packet(2, 0, true, bad, &KEY[11..]), ms(2)), []);
        assert_eq!(rx.stats().invalid_packets, 1);
        assert!(rx.needs_keyframe());
    }
}

#[test]
fn sender_and_receiver_reject_invalid_tags_sync_dimensions_and_lengths() {
    let mut tx = Vp8Packetizer::new(PT, SSRC, 42, 1200).unwrap();
    for bad in [0, 1, 6, 65_496, usize::MAX] {
        assert!(matches!(
            Vp8Packetizer::new(PT, SSRC, 42, bad),
            Err(VideoError::PayloadSize)
        ));
    }
    assert!(Vp8Packetizer::new(95, SSRC, 1, 1200).is_err());
    assert!(Vp8Receiver::new(128, SSRC).is_err());
    for (i, value) in [
        (0, 0x38),
        (0, 0x10),
        (2, 255),
        (3, 0),
        (4, 0),
        (5, 0),
        (6, 0),
        (8, 0),
    ] {
        let mut invalid = KEY.to_vec();
        invalid[i] = value;
        if i == 6 || i == 8 {
            invalid[i + 1] = 0xc0;
        }
        assert!(matches!(
            tx.packetize(0, &invalid),
            Err(VideoError::InvalidVp8)
        ));
        let mut rx = receiver();
        assert_eq!(rx.push(&packet(1, 30, true, &[0x10], &invalid), ms(0)), []);
        assert_eq!(rx.stats().invalid_packets, 1);
    }
    for n in 0..=10 {
        assert!(tx.packetize(0, &KEY[..n]).is_err());
    }
    assert_eq!(tx.packetize(0, KEY).unwrap()[0].header.sequence, 42);
}

#[test]
fn a_complete_refresh_immediately_after_a_missing_picture_is_usable() {
    let mut rx = receiver();
    assert_eq!(rx.push(&packet(1, 1, true, &[0x10], KEY), ms(0)).len(), 1);
    assert_eq!(rx.push(&packet(3, 3, true, &[0x10], KEY), ms(40)), []);
    let frames = rx.poll(ms(70));
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].timestamp, 3);
    assert_eq!(rx.stats().lost_packets, 1);
    assert_eq!(rx.stats().dropped_frames, 0);
    assert!(!rx.needs_keyframe());
}

#[test]
fn missing_middle_fragment_blocks_deltas_until_a_refresh() {
    let mut rx = receiver();
    assert_eq!(rx.push(&packet(0, 0, true, &[0x10], KEY), ms(0)).len(), 1);
    rx.push(&packet(1, 1, false, &[0x10], &DELTA[..3]), ms(1));
    rx.push(&packet(3, 1, true, &[0], &DELTA[4..]), ms(2));
    assert_eq!(rx.poll(ms(31)), []);
    assert!(!rx.needs_keyframe());
    assert_eq!(rx.poll(ms(32)), []);
    let pli = rx.take_pli(37, ms(32)).unwrap();
    assert!(contains_pli(&pli, SSRC));
    assert!(rx.take_pli(37, ms(33)).is_none());
    assert_eq!(rx.push(&packet(4, 2, true, &[0x10], DELTA), ms(42)), []);
    assert_eq!(rx.push(&packet(5, 3, true, &[0x10], KEY), ms(83)).len(), 1);
    assert_eq!(rx.stats().lost_packets, 1);
    assert_eq!(rx.stats().dropped_frames, 2);
}

#[test]
fn size_and_fragment_caps_apply_before_sending_and_during_assembly() {
    let mut tx = Vp8Packetizer::new(PT, SSRC, 1, 7).unwrap();
    let mut big = KEY.to_vec();
    big.resize(3 * 4096 + 1, 0x55);
    assert!(matches!(
        tx.packetize(0, &big),
        Err(VideoError::FrameTooLarge)
    ));
    big.resize(MAX_FRAME_BYTES + 1, 0x55);
    let mut large_tx = Vp8Packetizer::new(PT, SSRC, 1, 1200).unwrap();
    assert!(matches!(
        large_tx.packetize(0, &big),
        Err(VideoError::FrameTooLarge)
    ));
    let mut rx = receiver();
    let mut p = packet(1, 1, false, &[0x10], &big[..60_000]);
    rx.push(&p, ms(0));
    p.payload[0] = 0;
    for n in 2..=36 {
        p.header.sequence = n;
        assert_eq!(rx.push(&p, ms(1)), []);
    }
    assert_eq!(rx.stats().invalid_packets, 1);
    assert_eq!(rx.stats().dropped_frames, 1);
    assert_eq!(rx.push(&packet(37, 2, true, &[0x10], KEY), ms(2)).len(), 1);
}

#[cfg(feature = "srtp")]
#[test]
fn protected_vp8_fragments_survive_wrap_and_reject_replay() {
    use rtp_engine::SrtpContext;
    let (mut outbound, key) = SrtpContext::generate().unwrap();
    let mut inbound = SrtpContext::from_base64(&key).unwrap();
    let mut tx = Vp8Packetizer::new(PT, SSRC, u16::MAX - 1, 7).unwrap();
    let mut rx = receiver();
    let mut frames = Vec::new();
    for packet in tx.packetize(9, KEY).unwrap() {
        let encrypted = outbound.protect_rtp(&packet.to_bytes()).unwrap();
        let data = inbound.unprotect_rtp(&encrypted).unwrap();
        assert!(inbound.unprotect_rtp(&encrypted).is_err());
        frames.extend(rx.push_rtp(&data, ms(0)));
    }
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, KEY);
}

#[cfg(feature = "srtp")]
#[test]
fn canceled_picture_can_skip_zero_before_a_protected_keyframe() {
    use rtp_engine::SrtpContext;
    let (mut protect, key) = SrtpContext::generate().unwrap();
    let mut unprotect = SrtpContext::from_base64(&key).unwrap();
    let mut tx = Vp8Packetizer::new(PT, SSRC, 65_534, 7).unwrap();
    let mut rx = receiver();
    let canceled = tx.packetize(1, KEY).unwrap();
    assert!(canceled.iter().any(|p| p.header.sequence == 0));
    // Only the first fragment leaves the sender. The rest of the batch
    // was abandoned when the camera stopped sharing.
    let wire = protect.protect_rtp(&canceled[0].to_bytes()).unwrap();
    let plain = unprotect.unprotect_rtp(&wire).unwrap();
    assert_eq!(rx.push_rtp(&plain, ms(0)), []);

    let mut frames = Vec::new();
    for packet in tx.packetize(4501, KEY).unwrap() {
        let mut wire = packet.to_bytes();
        protect.protect_rtp_in_place(&mut wire).unwrap();
        let plain = unprotect.unprotect_rtp_in_place(&mut wire).unwrap();
        frames.extend(rx.push_rtp(plain, ms(50)));
    }
    frames.extend(rx.poll(ms(90)));
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].timestamp, 4501);
    assert_eq!(frames[0].data, KEY);
}

proptest! {
    #[test]
    fn random_frame_lengths_and_odd_even_swaps(seq in any::<u16>(),ts in any::<u32>(),budget in 7usize..1400,extra in proptest::collection::vec(any::<u8>(),0..5000)){
        let mut frame=KEY.to_vec();
        frame.extend_from_slice(&extra);
        let mut tx=Vp8Packetizer::new(PT,SSRC,seq,budget).unwrap();
        let mut packets=tx.packetize(ts,&frame).unwrap();
        let id=u16::from_be_bytes([packets[0].payload[2],packets[0].payload[3]])&0x7fff;
        for (i,p) in packets.iter().enumerate(){
            prop_assert_eq!(p.header.sequence,seq.wrapping_add(i as u16));
            prop_assert_eq!(p.header.marker,i+1==packets.len());
            prop_assert!(p.payload.len()<=budget);
            prop_assert_eq!(p.payload[0],if i==0 {0x90} else {0x80});
        }
        for pair in packets[1..].chunks_mut(2){pair.reverse();}
        let mut rx=receiver();
        let mut received=Vec::new();
        for p in packets{received.extend(rx.push_rtp(&p.to_bytes(),ms(0)));}
        prop_assert_eq!(received.len(),1);
        prop_assert_eq!(received[0].picture_id,Some(id));
        prop_assert_eq!(received[0].timestamp,ts);
        prop_assert_eq!(&received[0].data,&frame);
        prop_assert_eq!(rx.stats().lost_packets,0);
    }

    #[test]
    fn arbitrary_descriptor_and_body_are_bounded(payload in proptest::collection::vec(any::<u8>(),0..600)) {
        let mut rx=receiver();
        let frames=rx.push(&packet(1,0,true,&[],&payload),ms(0));
        prop_assert!(frames.iter().all(|f|f.is_keyframe && f.data.len()<=payload.len()));
        let _=Vp8Packetizer::new(PT,SSRC,17,500).unwrap().packetize(0,&payload);
    }
}

#[test]
fn reused_vp8_batch_advances_picture_id_only_after_success() {
    use rtp_engine::rtp::video::VideoBatch;
    let mut tx = Vp8Packetizer::new(PT, SSRC, 65535, 11).unwrap();
    let mut batch = VideoBatch::default();
    let first = tx.packetize_into(1, KEY, &mut batch).unwrap();
    assert_eq!(first.len(), 2);
    let ptr = first[0].payload.as_ptr();
    let picture = |p: &RtpPacket| u16::from_be_bytes([p.payload[2], p.payload[3]]) & 0x7fff;
    let id = picture(&first[0]);
    assert_eq!(picture(&first[1]), id);
    assert!(tx.packetize_into(2, &[], &mut batch).is_err());
    let p = tx.packetize_into(3, DELTA, &mut batch).unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].payload.as_ptr(), ptr);
    assert_eq!(p[0].header.sequence, 1);
    assert_eq!(picture(&p[0]), (id + 1) & 0x7fff);
    assert_eq!(&p[0].payload[4..], DELTA);
    assert!(p[0].header.marker);
}
