//! Packetize and reassemble one VP8 keyframe without opening a camera.
//! Run with `cargo run --no-default-features --features video --example vp8`.

use rtp_engine::rtp::video::{VideoError, Vp8Packetizer, Vp8Receiver};
use std::time::Duration;

// A black 16x16 keyframe. Generated with FFmpeg and libvpx, then stripped
// of the IVF container's 32-byte file header and 12-byte frame header.
const KEYFRAME: &[u8] = &[
    0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85, 0x88,
    0x99, 0x84, 0x88, 0x02, 0x02, 0x00, 0x0c, 0x0d, 0x60, 0x00, 0xfe, 0xff, 0xab, 0x50, 0x80,
];

fn main() -> Result<(), VideoError> {
    // A deliberately small RTP payload budget makes even this image span
    // multiple packets. A production budget must account for the path MTU.
    let mut tx = Vp8Packetizer::new(103, 42, 65_534, 16)?;
    let mut rx = Vp8Receiver::new(103, 42)?;
    let mut packets = tx.packetize(90_000, KEYFRAME)?;
    packets.swap(1, 2);

    let mut frames = Vec::new();
    for (i, p) in packets.iter().enumerate() {
        let elapsed = Duration::from_millis(i as u64);
        frames.extend(rx.push_rtp(&p.to_bytes(), elapsed));
    }
    assert_eq!(frames.len(), 1);
    assert!(frames[0].is_keyframe);
    assert_eq!(frames[0].data, KEYFRAME);
    println!(
        "Reassembled a {}-byte VP8 keyframe from {} packets.",
        frames[0].data.len(),
        packets.len()
    );
    Ok(())
}
