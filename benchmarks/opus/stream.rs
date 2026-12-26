//! In-memory secure RTP, with real codecs and a simulated 20 ms clock.
#![forbid(unsafe_code)]
use rtp_engine::{
    CodecType, SrtpContext,
    jitter::JitterMode,
    stream::{DatagramBatch, SrtpPair, StreamConfig, StreamCore},
};
use std::time::{Duration, Instant};
#[global_allocator]
static ALLOC: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;
fn main() {
    let data = std::fs::read(
        std::env::args_os()
            .nth(1)
            .expect("provide a raw 48 kHz mono s16le file"),
    )
    .unwrap();
    let frames: Vec<[i16; 960]> = data
        .as_chunks::<1920>()
        .0
        .iter()
        .map(|s| std::array::from_fn(|i| i16::from_le_bytes([s[2 * i], s[2 * i + 1]])))
        .collect();
    assert!(frames.len() >= 100, "provide at least two seconds of audio");
    for loss in [0, 10] {
        let addr = "127.0.0.1:4000".parse().unwrap();
        let mut cfg = StreamConfig::new(CodecType::Opus, addr);
        cfg.jitter = JitterMode::Fixed { delay_ms: 60 };
        let (a, key_a) = SrtpContext::generate().unwrap();
        let (b, key_b) = SrtpContext::generate().unwrap();
        let mut tx = StreamCore::new(
            cfg.clone(),
            Some(SrtpPair {
                outbound: a,
                inbound: SrtpContext::from_base64(&key_b).unwrap(),
            }),
        )
        .unwrap();
        let mut rx = StreamCore::new(
            cfg,
            Some(SrtpPair {
                outbound: b,
                inbound: SrtpContext::from_base64(&key_a).unwrap(),
            }),
        )
        .unwrap();
        let mut decoded = Vec::new();
        let mut batch = DatagramBatch::default();
        let start = Instant::now();
        let mut times = [[0u64; 1000]; 3];
        let mut alloc = [0; 3];
        for i in 0..1100 {
            let now = start + Duration::from_millis(20 * i as u64);
            let frame = &frames[(i + frames.len() - 100) % frames.len()];
            let region = stats_alloc::Region::new(ALLOC);
            let t = Instant::now();
            let pkt = &mut tx.packetize_into(frame, &mut batch).unwrap()[0];
            let end = Instant::now();
            let first = region.change();
            let t2 = Instant::now();
            if loss == 0 || i % loss != 5 {
                rx.ingest_in_place(pkt, addr, now).unwrap();
            }
            let end2 = Instant::now();
            let second = region.change();
            let t3 = Instant::now();
            let (_, kind) = rx.playout_into(now, &mut decoded);
            let end3 = Instant::now();
            let third = region.change();
            if i >= 100 {
                assert!(kind.is_some() && decoded.len() == 960);
                for (j, dt) in [end - t, end2 - t2, end3 - t3].iter().enumerate() {
                    times[j][i - 100] = dt.as_nanos() as u64;
                }
                for (j, s) in [first, second - first, third - second].iter().enumerate() {
                    alloc[j] += s.allocations + s.reallocations;
                }
            }
        }
        println!(
            "loss interval {loss} (0 disables loss), send/ingest/playout ns median/p95 {:?}, allocations {:?}",
            times.map(|mut x| {
                x.sort_unstable();
                (x[500], x[950])
            }),
            alloc
        );
    }
}
