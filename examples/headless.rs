//! Send generated, encrypted audio over loopback. No account or devices.
//!
//! Run with `cargo run --no-default-features --features stream --example headless`.
//! Add `,opus` or `,opus-libopus` to the feature list to exercise Opus instead of G.722.

use rtp_engine::{
    CodecType, SrtpContext,
    stream::{FrameKind, MediaStream, SrtpPair, StreamConfig, StreamEvent},
};
use std::{error::Error, f32::consts::TAU, time::Duration};
use tokio::{net::UdpSocket, time};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(any(feature = "opus-libopus", feature = "opus"))]
    let codec = CodecType::Opus;
    #[cfg(not(any(feature = "opus-libopus", feature = "opus")))]
    let codec = CodecType::G722;

    let a = UdpSocket::bind("127.0.0.1:0").await?;
    let b = UdpSocket::bind("127.0.0.1:0").await?;
    let (first, second) = (a.local_addr()?, b.local_addr()?);

    // Real endpoints exchange key material over authenticated, confidential
    // signaling. Never log either key or reuse a key in both directions.
    let (a_out, a_key) = SrtpContext::generate()?;
    let (b_out, b_key) = SrtpContext::generate()?;
    let a_keys = SrtpPair {
        inbound: SrtpContext::from_base64(&b_key)?,
        outbound: a_out,
    };
    let b_keys = SrtpPair {
        inbound: SrtpContext::from_base64(&a_key)?,
        outbound: b_out,
    };
    let mut sender = MediaStream::new(a, StreamConfig::new(codec, second), Some(a_keys))?;
    let mut receiver = MediaStream::new(b, StreamConfig::new(codec, first), Some(b_keys))?;

    let samples = codec.pcm_samples_per_packet();
    let send = async {
        let mut pacer = time::interval(Duration::from_millis(20));
        let mut frame = vec![0_i16; samples];
        for n in 0..25 {
            pacer.tick().await;
            for (i, sample) in frame.iter_mut().enumerate() {
                let t = (n * samples + i) as f32 / codec.pcm_rate() as f32;
                *sample = (8000.0 * (TAU * 440.0 * t).sin()) as i16;
            }
            sender.send_frame(&frame).await?;
        }
        Ok::<_, rtp_engine::Error>(())
    };
    let listen = async {
        let mut received = 0;
        let mut peak = 0;
        while received < 20 {
            if let StreamEvent::Frame(frame) = receiver.recv_frame().await?
                && frame.kind == FrameKind::Received
            {
                assert_eq!(frame.pcm.len(), samples);
                received += 1;
                peak = peak.max(
                    frame
                        .pcm
                        .iter()
                        .map(|x| x.unsigned_abs())
                        .max()
                        .unwrap_or(0),
                );
            }
        }
        Ok::<_, rtp_engine::Error>((received, peak))
    };
    let ((), (count, peak)) = time::timeout(Duration::from_secs(4), async {
        tokio::try_join!(send, listen)
    })
    .await??;
    assert!(peak > 0);
    println!(
        "{} over SRTP · {count} frames decoded · {samples} samples per frame · peak {peak}",
        codec.name()
    );
    Ok(())
}
