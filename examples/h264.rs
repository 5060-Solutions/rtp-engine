//! Demonstrate H.264 fragmentation, reordering, loss and refresh using
//! synthetic NAL bytes. The example does not need a camera or a decoder.
//!
//! Run with `cargo run --no-default-features --features video --example h264`.

use rtp_engine::rtp::video::{
    H264Packetizer, H264Receiver, VideoError, contains_pli, video_timestamp,
};
use std::time::Duration;

fn main() -> Result<(), VideoError> {
    // Fixed values make the demonstration reproducible. Use the negotiated
    // payload type and random starting values on a real call.
    let ssrc = 0x5060_abcd;
    let mut tx = H264Packetizer::new(102, ssrc, 65_534, 1_100)?;
    let mut rx = H264Receiver::new(102, ssrc)?;
    let mut slice = vec![0x55; 3_000];
    slice[0] = 0x65; // IDR slice
    let start = Duration::ZERO;
    let mut first = tx.packetize(9_000, &[&slice])?;
    assert_eq!(first.len(), 3);
    first.swap(1, 2);
    for p in first {
        for frame in rx.push_rtp(&p.to_bytes(), start) {
            assert_eq!(&frame.annex_b[4..], slice.as_slice());
            println!(
                "Reassembled {} bytes across sequence wrap.",
                frame.annex_b.len()
            );
        }
    }
    assert_eq!(rx.stats().frames, 1);

    // Lose the middle fragment of the next picture.
    let next = Duration::from_millis(40);
    slice[0] = 0x41;
    let packets = tx.packetize(video_timestamp(9_000, next), &[&slice])?;
    rx.push(&packets[0], next);
    rx.push(&packets[2], next);
    let now = Duration::from_millis(71);
    assert_eq!(rx.poll(now), []);
    assert_eq!(rx.stats().lost_packets, 1);

    // This loopback assumes PLI was negotiated. In a call this is RTCP
    // feedback to the far-end encoder, protected by SRTCP where applicable.
    let pli = rx.take_pli(0x5050, now).expect("refresh due");
    assert!(contains_pli(&pli, ssrc));
    println!("Missing fragment. Requested a keyframe.");

    let refresh = Duration::from_millis(80);
    slice[0] = 0x65;
    for packet in tx.packetize(video_timestamp(9_000, refresh), &[&slice])? {
        for frame in rx.push(&packet, refresh) {
            assert!(frame.is_idr);
            println!("Resumed at RTP timestamp {}.", frame.timestamp);
        }
    }
    assert_eq!(rx.stats().frames, 2);
    assert!(!rx.needs_keyframe());
    Ok(())
}
