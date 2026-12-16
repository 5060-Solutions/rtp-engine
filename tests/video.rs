//! Transport tests. The small synthetic NAL payloads exercise packetization,
//! reassembly, timing and encryption without a camera or a software codec.
#![cfg(feature = "video")]
use proptest::prelude::*;
use rtp_engine::rtp::video::{
    H264Packetizer, H264Receiver, MAX_FRAME_BYTES, SenderClock, VideoError, contains_pli,
    video_timestamp,
};
use rtp_engine::rtp::{RtpPacket, build_rtcp_rr, build_rtcp_sr};
use std::{num::NonZeroU32, time::Duration};

const SSRC: u32 = 0xabcd_1234;
const PT: u8 = 102;
const IDR: &[u8] = &[0x65, 0x55, 2];
const P: &[u8] = &[0x41, 3];

fn packet(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> RtpPacket {
    let mut p = RtpPacket::simple(PT, seq, ts, SSRC, payload.to_vec());
    p.header.marker = marker;
    p
}
fn receiver() -> H264Receiver {
    H264Receiver::new(PT, SSRC).unwrap()
}
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn mixed_start_codes_packetize_with_one_marker_and_wrap() {
    let mut tx = H264Packetizer::new(PT, SSRC, 65534, 5).unwrap();
    let nals = [
        0, 0, 1, 0x67, 42, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 1, 2, 3, 4, 5, 6, 7,
    ];
    let packets = tx.packetize_annex_b(91, &nals).unwrap();
    assert_eq!(packets.len(), 5);
    assert_eq!(packets[0].payload, [0x67, 42]);
    assert_eq!(packets[2].payload, [0x7c, 0x85, 1, 2, 3]);
    assert_eq!(packets[3].payload, [0x7c, 0x05, 4, 5, 6]);
    assert_eq!(packets[4].payload, [0x7c, 0x45, 7]);
    let mut rx = receiver();
    let mut frames = Vec::new();
    for (i, p) in packets.iter().enumerate() {
        assert_eq!(p.header.timestamp, 91);
        assert_eq!(p.header.sequence, 65534u16.wrapping_add(i as u16));
        assert_eq!(p.header.marker, i == 4);
        frames.extend(rx.push_rtp(&p.to_bytes(), ms(0)));
    }
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].timestamp, 91);
    assert!(frames[0].is_idr);
    assert_eq!(
        frames[0].annex_b,
        [
            0, 0, 0, 1, 0x67, 42, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 1, 2, 3, 4, 5, 6, 7
        ]
    );
    assert_eq!(tx.packetize(92, &[P]).unwrap()[0].header.sequence, 3);
}

#[test]
fn sender_limits_are_atomic() {
    assert!(H264Packetizer::new(95, 1, 2, 1000).is_err());
    assert!(H264Receiver::new(128, 1).is_err());
    for n in [0, 1, 2, 65_507, usize::MAX] {
        assert!(H264Packetizer::new(PT, 1, 2, n).is_err());
    }
    let mut tx = H264Packetizer::new(PT, SSRC, 17, 3).unwrap();
    for bad in [&[][..], &[0x65], &[0x80, 1], &[28, 1], &[24, 1], &[0, 1]] {
        assert!(matches!(
            tx.packetize(0, &[IDR, bad]),
            Err(VideoError::InvalidNal)
        ));
    }
    for bad in [
        &[][..],
        &[0, 0, 1],
        &[0, 0, 1, 0, 0, 1],
        &[1, 2, 0, 0, 1, 0x65, 1],
        &[0, 0, 0, 3, 0x65, 1, 2],
    ] {
        assert!(tx.packetize_annex_b(0, bad).is_err());
    }
    assert!(tx.packetize(0, &[&vec![1; 4099]]).is_err());
    assert!(tx.packetize(0, &[&vec![1; MAX_FRAME_BYTES]]).is_err());
    assert!(tx.packetize(0, &vec![P; 1025]).is_err());
    assert_eq!(tx.packetize(0, &[IDR]).unwrap()[0].header.sequence, 17);
}

#[test]
fn stap_then_fragmented_idr_and_padding() {
    let mut rx = receiver();
    let stap = packet(75, 500, false, &[0x78, 0, 2, 0x67, 33, 0, 2, 0x68, 44]);
    assert_eq!(rx.push(&stap, ms(0)), []);
    rx.push(&packet(76, 500, false, &[0x7c, 0x85, 33]), ms(0));
    rx.push(&packet(77, 500, false, &[0x7c, 0x05]), ms(0));
    let mut last = packet(78, 500, true, &[0x7c, 0x45, 44, 0, 0, 3]);
    last.header.padding = true;
    last.header.csrc.push(91);
    last.header.extension = true;
    last.header.extension_data = Some(vec![0xbe, 0xde, 0, 1, 1, 2, 3, 4]);
    let frames = rx.push_rtp(&last.to_bytes(), ms(1));
    assert_eq!(
        frames[0].annex_b,
        [
            0, 0, 0, 1, 0x67, 33, 0, 0, 0, 1, 0x68, 44, 0, 0, 0, 1, 0x65, 33, 44
        ]
    );
}

#[test]
fn reordering_duplicates_and_a_late_packet_across_the_wrap() {
    let mut rx = receiver();
    let start = packet(65534, 1, false, &[0x7c, 0x85, 2]);
    let middle = packet(65535, 1, false, &[0x7c, 0x05, 3]);
    let end = packet(0, 1, true, &[0x7c, 0x45, 4]);
    rx.push(&start, ms(0));
    rx.push(&end, ms(2));
    rx.push(&end, ms(3));
    assert_eq!(rx.push(&packet(1, 2, true, P), ms(4)), []);
    let frames = rx.push(&middle, ms(6));
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].annex_b, [0, 0, 0, 1, 0x65, 2, 3, 4]);
    assert!(!frames[1].is_idr);
    assert_eq!(rx.push(&start, ms(7)), []);
    assert_eq!(rx.stats().late_packets, 2);
    assert_eq!(rx.stats().lost_packets, 0);
    assert!(!rx.needs_keyframe());
}

#[test]
fn gap_timeout_discards_a_damaged_picture_and_all_dependents_until_idr() {
    let mut rx = receiver();
    assert_eq!(rx.push(&packet(0, 0, true, IDR), ms(0)).len(), 1);
    rx.push(&packet(1, 1, false, &[0x7c, 0x81, 2]), ms(1));
    rx.push(&packet(3, 1, true, &[0x7c, 0x41, 4]), ms(2));
    assert_eq!(rx.poll(ms(31)), []);
    assert!(!rx.needs_keyframe());
    assert_eq!(rx.poll(ms(32)), []);
    assert!(rx.needs_keyframe());
    assert_eq!(rx.stats().lost_packets, 1);
    assert_eq!(rx.push(&packet(2, 1, false, &[0x7c, 1, 3]), ms(35)), []);
    assert_eq!(rx.push(&packet(4, 2, true, P), ms(40)), []);
    assert_eq!(rx.stats().dropped_frames, 2);
    assert_eq!(rx.push(&packet(5, 3, true, IDR), ms(50)).len(), 1);
    assert_eq!(rx.stats().frames, 2);
    assert!(!rx.needs_keyframe());
}

#[test]
fn missing_marker_and_stale_fragments_do_not_leak_into_the_next_picture() {
    let mut rx = receiver();
    rx.push(&packet(1, 10, false, IDR), ms(0));
    assert_eq!(rx.push(&packet(2, 11, true, P), ms(1)), []);
    rx.push(&packet(3, 12, false, &[0x7c, 0x85, 2]), ms(2));
    rx.poll(ms(252));
    assert_eq!(rx.push(&packet(4, 12, true, &[0x7c, 0x45, 9]), ms(253)), []);
    let frames = rx.push(&packet(5, 13, true, IDR), ms(255));
    assert_eq!(frames[0].annex_b, [0, 0, 0, 1, 0x65, 0x55, 2]);
    assert_eq!(rx.stats().dropped_frames, 3);
}

#[test]
fn bounded_reorder_buffer_advances_even_without_a_timer() {
    let mut rx = receiver();
    rx.push(&packet(0, 0, true, IDR), ms(0));
    for i in 2..=33u16 {
        rx.push(&packet(i, u32::from(i), true, P), ms(1));
    }
    assert_eq!(rx.stats().lost_packets, 1);
    assert_eq!(rx.stats().dropped_frames, 32);
    assert_eq!(rx.push(&packet(34, 34, true, IDR), ms(2)).len(), 1);
}

#[test]
fn wrong_source_or_payload_type_cannot_affect_the_reorder_window() {
    let mut rx = receiver();
    rx.push(&packet(23, 0, true, IDR), ms(0));
    let mut p = packet(1599, 2, true, P);
    p.header.ssrc += 1;
    rx.push(&p, ms(2));
    p.header.ssrc = SSRC;
    p.header.payload_type = 111;
    rx.push_rtp(&p.to_bytes(), ms(3));
    assert_eq!(rx.push(&packet(24, 1, true, P), ms(4)).len(), 1);
    assert_eq!(rx.stats().other_stream, 2);
    assert_eq!(rx.stats().lost_packets, 0);
}

#[test]
fn invalid_aggregates_and_fu_sequences_fail_closed() {
    let cases: &[&[u8]] = &[
        &[0],
        &[0x80, 1],
        &[24],
        &[24, 0],
        &[24, 0, 0],
        &[24, 0, 5, 1, 2],
        &[24, 0, 2, 24, 2],
        &[25, 1],
        &[28],
        &[28, 0xc1, 1],
        &[28, 0x41, 2],
        &[28, 0x85, 2],
    ];
    for &payload in cases {
        let mut rx = receiver();
        assert_eq!(rx.push(&packet(1, 1, true, payload), ms(0)), []);
        assert_eq!(rx.stats().invalid_packets, 1, "{payload:?}");
        assert_eq!(rx.push(&packet(2, 2, true, IDR), ms(2)).len(), 1);
    }
    for bad in [&[1, 2, 3], &[28, 0x45, 4], &[28, 0x81, 2]] {
        let mut rx = receiver();
        rx.push(&packet(1, 0, false, &[28, 0x81, 5]), ms(0));
        assert_eq!(rx.push(&packet(2, 0, true, bad), ms(1)), []);
        assert_eq!(rx.stats().invalid_packets, 1);
    }
}

#[test]
fn oversize_frame_and_bad_rtp_padding_are_discarded() {
    let mut rx = receiver();
    let mut invalid = packet(0, 0, true, &[0x65, 0]);
    invalid.header.padding = true;
    rx.push(&invalid, ms(0));
    invalid.payload[1] = 3;
    rx.push(&invalid, ms(0));
    rx.push_rtp(&[0x80, 102], ms(0));
    let mut p = packet(0, 0, false, &vec![0x65; 60_000]);
    for i in 0..40 {
        p.header.sequence = i;
        assert_eq!(rx.push(&p, ms(0)), []);
    }
    assert_eq!(rx.stats().invalid_packets, 4);
    assert_eq!(rx.stats().dropped_frames, 1);
    assert!(rx.needs_keyframe());
    assert_eq!(rx.push(&packet(40, 1, true, IDR), ms(1)).len(), 1);
}

#[test]
fn empty_intermediate_fragments_are_legal_but_a_header_alone_is_not_a_slice() {
    let mut rx = receiver();
    rx.push(&packet(10, 22, false, &[0x7c, 0x85]), ms(0));
    assert_eq!(rx.push(&packet(11, 22, true, &[0x7c, 0x45]), ms(1)), []);
    assert_eq!(rx.stats().invalid_packets, 1);
    rx.push(&packet(12, 23, false, &[0x7c, 0x85]), ms(2));
    rx.push(&packet(13, 23, false, &[0x7c, 0x05, 9]), ms(3));
    let frames = rx.push(&packet(14, 23, true, &[0x7c, 0x45]), ms(4));
    assert_eq!(frames[0].annex_b, [0, 0, 0, 1, 0x65, 9]);
}

#[test]
fn pli_requires_a_refresh_and_is_throttled_even_after_repeated_requests() {
    let mut rx = receiver();
    let pli = rx.take_pli(0x12345678, ms(0)).unwrap();
    assert_eq!(
        pli,
        [
            0x81, 206, 0, 2, 0x12, 0x34, 0x56, 0x78, 0xab, 0xcd, 0x12, 0x34
        ]
    );
    assert!(contains_pli(&pli, SSRC));
    assert!(!contains_pli(&pli, 0x12345678));
    rx.push(&packet(1, 10, true, IDR), ms(10));
    assert!(rx.take_pli(1, ms(20)).is_none());
    rx.request_keyframe();
    assert!(rx.take_pli(1, ms(499)).is_none());
    assert!(rx.take_pli(1, ms(500)).is_some());
    assert_eq!(rx.push(&packet(2, 20, true, P), ms(501)), []);
    rx.push(&packet(3, 30, true, IDR), ms(502));
    assert!(rx.take_pli(1, ms(1100)).is_none());
    assert_eq!(rx.stats().plis, 2);
}

#[test]
fn validated_rtcp_handles_padding_and_rejects_truncated_compounds() {
    let mut rx = receiver();
    let mut pli = rx.take_pli(21, ms(0)).unwrap().to_vec();
    let mut compound = build_rtcp_rr(21, SSRC, 0, 0, 1, 1);
    compound.extend_from_slice(&pli);
    assert!(contains_pli(&compound, SSRC));
    for i in 0..compound.len() {
        assert!(!contains_pli(&compound[..i], SSRC));
    }
    compound.extend_from_slice(&[0x80, 200, 0, 6]);
    assert!(!contains_pli(&compound, SSRC));
    pli[0] |= 0x20;
    pli[3] = 3;
    pli.extend_from_slice(&[0, 0, 0, 4]);
    assert!(contains_pli(&pli, SSRC));
    for byte in [0, 1, 3, 13, 16, 255] {
        pli[15] = byte;
        assert!(!contains_pli(&pli, SSRC));
    }
    pli[15] = 4;
    pli.extend_from_slice(&build_rtcp_sr(21, 1, 2, 3));
    assert!(!contains_pli(&pli, SSRC));
}

#[test]
fn sender_reports_align_audio_and_video_across_timestamp_wrap() {
    let mut video = build_rtcp_sr(SSRC, 3, 400, u32::MAX - 10);
    let mut audio = build_rtcp_sr(42, 5, 600, 50_000);
    let epoch: u64 = 0xe1ba_7210_8000_0000;
    for p in [&mut video, &mut audio] {
        p[8..16].copy_from_slice(&epoch.to_be_bytes());
    }
    let mut compound = audio;
    compound.extend_from_slice(&video);
    let v = SenderClock::from_rtcp(&compound, SSRC).unwrap();
    let a = SenderClock::from_rtcp(&compound, 42).unwrap();
    assert_eq!(v.timestamp, u32::MAX - 10);
    let video_rate = NonZeroU32::new(90_000).unwrap();
    let opus_rate = NonZeroU32::new(48_000).unwrap();
    assert_eq!(
        v.ntp_at(video_timestamp(v.timestamp, ms(250)), video_rate),
        a.ntp_at(62_000, opus_rate)
    );
    assert_eq!(
        v.ntp_at(v.timestamp - 90_000, video_rate),
        epoch - (1 << 32)
    );
    assert_eq!(video_timestamp(0, Duration::from_nanos(41_666_667)), 3750);
    assert_eq!(
        video_timestamp(7, Duration::from_secs(86_400)),
        7u32.wrapping_add((86_400_u64 * 90_000) as u32)
    );
    assert!(SenderClock::from_rtcp(&compound, 999).is_none());
    assert!(SenderClock::from_rtcp(&compound[..compound.len() - 1], 42).is_none());
    video[8..16].fill(0);
    assert!(SenderClock::from_rtcp(&video, SSRC).is_none());
}

#[cfg(feature = "srtp")]
#[test]
fn video_and_keyframe_requests_survive_srtp_and_srtcp() {
    use rtp_engine::SrtpContext;
    let (mut protect, key) = SrtpContext::generate().unwrap();
    let mut unprotect = SrtpContext::from_base64(&key).unwrap();
    let mut tx = H264Packetizer::new(PT, SSRC, 65_534, 320).unwrap();
    let mut rx = receiver();
    let nal = vec![0x65; 2400];
    let mut frames = Vec::new();
    for p in tx.packetize(10, &[&nal]).unwrap() {
        let wire = protect.protect_rtp(&p.to_bytes()).unwrap();
        let plain = unprotect.unprotect_rtp(&wire).unwrap();
        assert!(unprotect.unprotect_rtp(&wire).is_err());
        frames.extend(rx.push_rtp(&plain, ms(0)));
    }
    assert_eq!(frames.len(), 1);
    assert_eq!(&frames[0].annex_b[4..], &nal);
    rx.request_keyframe();
    let (mut reverse, key) = SrtpContext::generate().unwrap();
    let mut reader = SrtpContext::from_base64(&key).unwrap();
    let mut feedback = build_rtcp_rr(42, SSRC, 0, 0, 5, 2);
    feedback.extend_from_slice(&rx.take_pli(42, ms(1)).unwrap());
    let wire = reverse.protect_rtcp(&feedback).unwrap();
    let plain = reader.unprotect_rtcp(&wire).unwrap();
    assert!(contains_pli(&plain, SSRC));
}

#[cfg(feature = "srtp")]
#[test]
fn canceled_picture_can_skip_zero_before_a_protected_keyframe() {
    use rtp_engine::SrtpContext;
    let (mut protect, key) = SrtpContext::generate().unwrap();
    let mut unprotect = SrtpContext::from_base64(&key).unwrap();
    let mut tx = H264Packetizer::new(PT, SSRC, 65_534, 320).unwrap();
    let mut rx = receiver();
    let canceled = tx.packetize(1, &[&[0x65; 2400]]).unwrap();
    assert!(canceled.iter().any(|p| p.header.sequence == 0));
    // Only the first fragment leaves the sender. The rest of the batch
    // was abandoned when the camera stopped sharing.
    let wire = protect.protect_rtp(&canceled[0].to_bytes()).unwrap();
    let plain = unprotect.unprotect_rtp(&wire).unwrap();
    assert_eq!(rx.push_rtp(&plain, ms(0)), []);

    let mut frames = Vec::new();
    for packet in tx.packetize(4501, &[IDR]).unwrap() {
        let mut wire = packet.to_bytes();
        protect.protect_rtp_in_place(&mut wire).unwrap();
        let plain = unprotect.unprotect_rtp_in_place(&mut wire).unwrap();
        frames.extend(rx.push_rtp(plain, ms(50)));
    }
    frames.extend(rx.poll(ms(90)));
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].timestamp, 4501);
    assert_eq!(&frames[0].annex_b[4..], IDR);
}

proptest! {
    #[test]
    fn random_slices_round_trip_with_reordering(seq in any::<u16>(), ts in any::<u32>(), budget in 5usize..1400, body in proptest::collection::vec(any::<u8>(),1..7000)) {
        let mut nal=vec![0x65];
        nal.extend_from_slice(&body);
        let mut tx=H264Packetizer::new(PT,SSRC,seq,budget).unwrap();
        let mut rx=receiver();
        let mut packets=tx.packetize(ts,&[&nal]).unwrap();
        for chunk in packets[1..].chunks_mut(2) {chunk.reverse();}
        let mut frames=Vec::new();
        for p in packets{
            prop_assert!(p.payload.len()<=budget);
            frames.extend(rx.push_rtp(&p.to_bytes(),ms(0)));
        }
        prop_assert_eq!(frames.len(),1);
        prop_assert_eq!(frames[0].timestamp,ts);
        prop_assert_eq!(&frames[0].annex_b[4..],nal.as_slice());
        prop_assert_eq!(rx.stats().lost_packets,0);
    }

    #[test]
    fn arbitrary_wire_input_is_bounded(data in proptest::collection::vec(any::<u8>(),0..512)) {
        let mut rx=receiver();
        let mut frames=rx.push_rtp(&data,ms(0));
        for (i,kind) in [0x78,0x7c].iter().enumerate() {
            let mut payload=vec![*kind];
            payload.extend_from_slice(&data);
            frames.extend(rx.push(&packet(i as u16, i as u32, true, &payload),ms(1)));
        }
        frames.extend(rx.poll(ms(300)));
        prop_assert!(frames.iter().all(|p|p.is_idr && p.annex_b.len()<=MAX_FRAME_BYTES));
        let _=contains_pli(&data,SSRC);
        let _=SenderClock::from_rtcp(&data,SSRC);
        let _=H264Packetizer::new(PT,SSRC,1,1200).unwrap().packetize_annex_b(1,&data);
    }
}

#[test]
fn annex_b_batch_excludes_old_fragments_and_preserves_escaped_bytes() {
    use rtp_engine::rtp::video::VideoBatch;
    let mut tx = H264Packetizer::new(PT, SSRC, 65534, 10).unwrap();
    let mut batch = VideoBatch::default();
    let mut large = vec![0, 0, 0, 1, 0x65];
    large.extend_from_slice(&[0x77; 21]);
    let first = tx.packetize_annex_b_into(1000, &large, &mut batch).unwrap();
    assert_eq!(first.len(), 3);
    assert_eq!(first[2].header.sequence, 0);
    let ptr = first[0].payload.as_ptr();
    for bad in [
        &[1, 0, 0, 1, 0x65, 2][..],
        &[0, 0, 1, 0, 0, 1, 0x41, 3],
        &[0, 0, 1, 0x65, 0, 0, 1],
    ] {
        assert!(tx.packetize_annex_b_into(1100, bad, &mut batch).is_err());
    }
    let next = tx
        .packetize_annex_b_into(1200, &[0, 0, 1, 0x41, 0, 0, 3, 1, 0x41, 0, 0], &mut batch)
        .unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(ptr, next[0].payload.as_ptr());
    assert_eq!(next[0].payload, [0x41, 0, 0, 3, 1, 0x41]);
    assert_eq!(next[0].header.sequence, 1);
    assert!(next[0].header.marker);
    let last = tx.packetize_into(1300, &[IDR, P], &mut batch).unwrap();
    assert_eq!(last.len(), 2);
    assert!(!last[0].header.marker && last[1].header.marker);
    assert_eq!(last[0].payload, IDR);
    assert_eq!(last[1].payload, P);
}
