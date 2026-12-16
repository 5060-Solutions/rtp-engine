//! The same executable source exercises the published crate and this checkout.
//! Allocation counters are compiled only into the separate counting binaries.
#[cfg(feature = "current")]
use checkout as engine;
#[cfg(feature = "baseline")]
use published as engine;

use engine::{
    codec::{CodecType, create_decoder},
    rtp::{
        RtpView,
        video::{H264Packetizer, Vp8Packetizer},
    },
    srtp::SrtpContext,
    stream::{SrtpPair, StreamConfig, StreamCore},
};
use std::hint::black_box;
use std::io::{self, Write};
use std::time::Instant;

#[cfg(feature = "count")]
#[global_allocator]
static ALLOC: &stats_alloc::StatsAlloc<std::alloc::System> = &stats_alloc::INSTRUMENTED_SYSTEM;

const RING: usize = 128;

fn measure(count: usize, mut run: impl FnMut(usize, &mut Vec<u8>, bool)) {
    let mut check = Vec::new();
    if count == 0 {
        for i in 0..RING * 3 {
            run(i % RING, &mut check, true);
        }
        io::stdout().write_all(&check).unwrap();
        return;
    }
    for i in 0..RING * 3 {
        run(i % RING, &mut check, false);
    }
    #[cfg(feature = "count")]
    let region = stats_alloc::Region::new(ALLOC);
    let start = Instant::now();
    for i in 0..count {
        run(i % RING, &mut check, false);
    }
    let elapsed = start.elapsed();
    #[cfg(feature = "count")]
    {
        let stats = region.change();
        let _ = elapsed;
        println!("{}", stats.allocations + stats.reallocations);
    }
    #[cfg(not(feature = "count"))]
    println!("{}", elapsed.as_nanos());
}

fn audio(codec: CodecType, dtx: bool, secure: bool, count: usize, level: Option<u8>) {
    let samples = codec.pcm_samples_per_packet();
    let mut rng: u32 = 0x12345678;
    let frames: Vec<Vec<i16>> = (0..RING)
        .map(|i| {
            (0..samples)
                .map(|j| {
                    let t = (i * samples + j) as f64 / f64::from(codec.pcm_rate());
                    rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    if dtx && i >= 32 {
                        return 0;
                    }
                    let noise = f64::from((rng >> 16) as i16);
                    let wave = (t * 1101.0).sin() * 16000.0 + (t * 3417.0).sin() * 7000.0;
                    (wave * (0.6 + 0.4 * (t * 23.0).sin()) + noise * 0.04) as i16
                })
                .collect()
        })
        .collect();
    let mut cfg = StreamConfig::new(codec, "127.0.0.1:9000".parse().unwrap());
    cfg.dtx = dtx;
    // Fixed test material allows two isolated contexts to process the same packets.
    let context = || SrtpContext::new(&[17; 16], &[94; 14]).unwrap();
    let pair = secure.then(|| SrtpPair {
        inbound: context(),
        outbound: context(),
    });
    let mut stream = StreamCore::new(cfg, pair).unwrap();
    if let Some(complexity) = level {
        #[cfg(feature = "current")]
        stream.set_opus_complexity(complexity).unwrap();
        #[cfg(feature = "baseline")]
        panic!("No complexity selector in the baseline ({complexity})");
    }
    let mut receiver = context();
    let mut decoder = create_decoder(codec).unwrap();
    let mut decoded = Vec::with_capacity(samples);
    let mut seq = None;
    let mut start = None;
    #[cfg(feature = "reuse")]
    let mut batch = engine::stream::DatagramBatch::default();
    measure(count, |i, check, verify| {
        let pcm = black_box(&frames[i]);
        #[cfg(not(feature = "reuse"))]
        let mut packets = stream.packetize(pcm).unwrap();
        #[cfg(feature = "reuse")]
        let packets = stream.packetize_into(pcm, &mut batch).unwrap();
        if verify {
            check.push(packets.len() as u8);
        }
        for packet in &mut *packets {
            let plain = if secure {
                receiver.unprotect_rtp_in_place(packet).unwrap()
            } else {
                &packet[..]
            };
            let view = RtpView::parse(black_box(plain)).unwrap();
            decoded.clear();
            decoder.decode(view.payload, &mut decoded);
            black_box((
                &decoded,
                view.payload,
                view.marker,
                view.sequence,
                view.timestamp,
            ));
            if verify {
                assert_eq!(view.payload_type, codec.payload_type());
                if !dtx {
                    assert_eq!(decoded.len(), samples);
                }
                check.push(u8::from(view.marker));
                check.extend_from_slice(
                    &view
                        .sequence
                        .wrapping_sub(*seq.get_or_insert(view.sequence))
                        .to_be_bytes(),
                );
                check.extend_from_slice(
                    &view
                        .timestamp
                        .wrapping_sub(*start.get_or_insert(view.timestamp))
                        .to_be_bytes(),
                );
                check.extend_from_slice(&(view.payload.len() as u32).to_be_bytes());
                check.extend_from_slice(view.payload);
                check.extend_from_slice(&(decoded.len() as u32).to_be_bytes());
                for x in &decoded {
                    check.extend_from_slice(&x.to_le_bytes());
                }
            }
        }
    });
}

fn video(vp8: bool, count: usize) {
    let mut h = H264Packetizer::new(102, 0x1234, 65500, 1150).unwrap();
    let mut v = Vp8Packetizer::new(96, 0x1234, 65500, 1150).unwrap();
    let frames: Vec<_> = (0..RING)
        .map(|i| {
            let mut data = vec![0x55; if i % 32 == 0 { 32768 } else { 4096 }];
            for (j, x) in data.iter_mut().enumerate() {
                *x = ((i * 29 + j * 71) % 256) as u8;
            }
            if vp8 {
                data[..10].copy_from_slice(&[0x30, 0, 0, 0x9d, 1, 0x2a, 0x80, 2, 0x68, 1]);
                if i % 32 != 0 {
                    data[0] |= 1;
                }
            } else {
                data[..5].copy_from_slice(&[0, 0, 0, 1, if i % 32 == 0 { 0x65 } else { 0x41 }]);
            }
            data
        })
        .collect();
    let mut scratch = [0; 1200];
    let mut first_id = None;
    let mut ts = 0xffff_f000u32;
    #[cfg(feature = "reuse")]
    let mut batch = engine::rtp::video::VideoBatch::default();
    measure(count, |i, check, verify| {
        let frame = black_box(&frames[i]);
        #[cfg(not(feature = "reuse"))]
        let packets = if vp8 {
            v.packetize(ts, frame)
        } else {
            h.packetize_annex_b(ts, frame)
        }
        .unwrap();
        #[cfg(feature = "reuse")]
        let packets = if vp8 {
            v.packetize_into(ts, frame, &mut batch)
        } else {
            h.packetize_annex_b_into(ts, frame, &mut batch)
        }
        .unwrap();
        for packet in &*packets {
            let n = packet.write_to(&mut scratch).unwrap();
            black_box(&scratch[..n]);
            if verify {
                if vp8 {
                    // The start ID is random. Preserve the 15-bit offset and extension bit.
                    let id = u16::from_be_bytes([scratch[14], scratch[15]]);
                    let rel = id.wrapping_sub(*first_id.get_or_insert(id)) | 0x8000;
                    scratch[14..16].copy_from_slice(&rel.to_be_bytes());
                }
                check.extend_from_slice(&(n as u16).to_be_bytes());
                check.extend_from_slice(&scratch[..n]);
            }
        }
        ts = ts.wrapping_add(3750);
    });
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let count = args[2].parse().unwrap();
    let name = args[1].trim_end_matches("-srtp");
    let codec = match name {
        "h264" | "vp8" => return video(name == "vp8", count),
        "pcmu" => CodecType::Pcmu,
        "pcma" => CodecType::Pcma,
        "g722" => CodecType::G722,
        "g729" | "g729-dtx" => CodecType::G729,
        "opus" | "opus-5" | "opus-0" => CodecType::Opus,
        _ => panic!("unknown case"),
    };
    let level = name.strip_prefix("opus-").map(|n| n.parse().unwrap());
    audio(
        codec,
        name == "g729-dtx",
        args[1].ends_with("-srtp"),
        count,
        level,
    );
}
