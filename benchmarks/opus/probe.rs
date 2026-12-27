//! Compare the same mono RTP workload in separate single-backend binaries.
use rtp_engine::codec::{AudioDecoder, AudioEncoder, OpusDecoder, OpusEncoder};
use std::{hint::black_box, time::Instant};

#[cfg(all(feature = "native", feature = "reference"))]
compile_error!("Choose one backend per build");

#[cfg(feature = "count")]
#[global_allocator]
static ALLOC: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

const N: usize = 1000;
fn frame(n: usize) -> [i16; 960] {
    std::array::from_fn(|i| {
        let t = (n * 960 + i) as f64 / 48000.;
        let p = std::f64::consts::TAU * 173. * t + 0.5 * (40. * t).sin();
        ((10000. * p.sin() + 4800. * (3. * p).sin() + 3100. * (7. * p).sin())
            * (0.7 + 0.3 * (17. * t).sin())) as i16
    })
}
fn latency(mut times: Vec<u64>) -> (u64, u64) {
    times.sort_unstable();
    (times[N / 2], times[N * 95 / 100])
}
// Estimate codec delay on a subsample, then measure the full aligned signal.
// This is a waveform regression metric, not a perceptual quality score.
fn fidelity(source: &[i16], decoded: &[i16]) -> (usize, f64) {
    let correlation = |delay: usize, stride: usize| {
        let (mut xx, mut yy, mut xy) = (0., 0., 0.);
        for (&x, &y) in source.iter().zip(&decoded[delay..]).step_by(stride) {
            let (x, y) = (f64::from(x), f64::from(y));
            xx += x * x;
            yy += y * y;
            xy += x * y;
        }
        (xy * xy / (xx * yy)).clamp(0., 1.)
    };
    let (delay, _) = (0..=960)
        .map(|d| (d, correlation(d, 64)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    let r2 = correlation(delay, 1);
    (delay, 10. * (r2 / (1. - r2)).log10())
}

fn main() {
    let input: Vec<_> = if let Some(path) = std::env::args_os().nth(1) {
        let bytes = std::fs::read(path).unwrap();
        let frames: Vec<[i16; 960]> = bytes
            .as_chunks::<1920>()
            .0
            .iter()
            .map(|b| std::array::from_fn(|i| i16::from_le_bytes([b[2 * i], b[2 * i + 1]])))
            .collect();
        assert!(!frames.is_empty(), "expected 48 kHz mono s16le PCM");
        (0..N + 100)
            .map(|i| frames[(i + frames.len() - 100 % frames.len()) % frames.len()])
            .collect()
    } else {
        (0..N + 100).map(frame).collect()
    };
    let mut dump = std::env::var_os("OPUS_DUMP")
        .map(|path| std::io::BufWriter::new(std::fs::File::create(path).unwrap()));
    for rate in [16000, 24000, 32000] {
        let mut encoder = OpusEncoder::with_bitrate(rate).unwrap();
        let level = std::env::var("OPUS_COMPLEXITY").map_or(10, |s| s.parse().unwrap());
        encoder.set_opus_complexity(level).unwrap();
        let mut decoder = OpusDecoder::new().unwrap();
        let mut packet = Vec::with_capacity(4000);
        let mut pcm = Vec::with_capacity(5760);
        let mut enc = Vec::with_capacity(N);
        let mut dec = Vec::with_capacity(N);
        let mut output = Vec::with_capacity(N * 960);
        let mut modes = [0; 3];
        let mut bytes = 0;
        let mut redundancy = 0;
        for (i, f) in input.iter().enumerate() {
            packet.clear();
            pcm.clear();
            let t = Instant::now();
            let consumed = encoder.encode(black_box(f), &mut packet);
            let elapsed = t.elapsed().as_nanos() as u64;
            assert_eq!(consumed, 960);
            let t = Instant::now();
            decoder.decode(black_box(&packet), &mut pcm);
            let decoded = t.elapsed().as_nanos() as u64;
            assert_eq!(black_box(&pcm).len(), 960);
            if i >= 100 {
                if let Some(file) = &mut dump {
                    use std::io::Write;
                    file.write_all(&(packet.len() as u32).to_le_bytes())
                        .unwrap();
                    file.write_all(&packet).unwrap();
                }
                output.extend_from_slice(&pcm);
                enc.push(elapsed);
                dec.push(decoded);
                bytes += packet.len();
                let config = packet[0] >> 3;
                modes[match config {
                    0..=11 => 0,
                    12..=15 => 1,
                    _ => 2,
                }] += 1;
                // RFC 6716 section 4.2.3, one 20 ms mono SILK or hybrid frame.
                if config < 16 && packet[0] & 7 == 0 && packet.len() > 1 && packet[1] & 64 != 0 {
                    redundancy += 1;
                }
            }
        }
        println!(
            "{rate} bps: encode ns (median,p95) {:?}, decode {:?}, actual bps {}, SILK/hybrid/CELT {modes:?}, FEC {redundancy}",
            latency(enc),
            latency(dec),
            bytes * 400 / N
        );
        let (delay, score) = fidelity(input[100..].as_flattened(), &output);
        println!("delay {delay} samples, SI-SDR {score:.2} dB");
        #[cfg(feature = "count")]
        {
            let region = stats_alloc::Region::new(ALLOC);
            for f in &input[..N] {
                packet.clear();
                pcm.clear();
                assert_eq!(encoder.encode(f, &mut packet), 960);
                decoder.decode(&packet, &mut pcm);
                assert_eq!(pcm.len(), 960);
            }
            let stats = region.change();
            println!(
                "Rust allocations + reallocations in {N} pairs: {}, allocated bytes {}",
                stats.allocations + stats.reallocations,
                stats.bytes_allocated
            );
        }
    }
    if let Some(mut file) = dump {
        use std::io::Write;
        file.flush().unwrap();
    }
}
