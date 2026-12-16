//! One benchmark process for one batch. No I/O or clock reads in timed loops.
use rtp_engine::{
    codec::{AudioDecoder, AudioEncoder, PcmuDecoder, PcmuEncoder},
    rtp::{RtpPacket, parse_rtp},
};
use std::hint::black_box;
use std::io::{self, Read, Write};
use std::time::Instant;

const RING: usize = 64;
const SAMPLES: usize = 160;
const SSRC: u32 = 0x1234_5678;
const SEQ: u16 = 65_504;
const TS: u32 = 0xffff_f000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Send,
    Parse,
    Voice,
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let mode = match args[1].as_str() {
        "send" => Mode::Send,
        "parse" => Mode::Parse,
        "voice" => Mode::Voice,
        _ => panic!("unknown case"),
    };
    let size: usize = args[2].parse().unwrap();
    let count: usize = args[3].parse().unwrap();
    let verify = count == 0;
    let width = if mode == Mode::Voice {
        SAMPLES * 2
    } else {
        size + 12
    };
    let mut data = vec![0; RING * width];
    io::stdin().read_exact(&mut data).unwrap();
    let frames: Vec<_> = data.chunks_exact(width).collect();
    let mut packets: Vec<_> = frames
        .iter()
        .map(|buf| {
            if mode == Mode::Voice {
                RtpPacket::simple(0, 0, 0, SSRC, Vec::with_capacity(SAMPLES))
            } else {
                RtpPacket::parse(buf).unwrap()
            }
        })
        .collect();
    let pcm: Vec<_> = if mode == Mode::Voice {
        frames
            .iter()
            .map(|buf| {
                buf.chunks_exact(2)
                    .map(|s| i16::from_le_bytes([s[0], s[1]]))
                    .collect::<Vec<_>>()
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut encoder = PcmuEncoder::new();
    let mut decoder = PcmuDecoder::new();
    let mut decoded = Vec::with_capacity(SAMPLES);
    let step = if size == 160 { 160 } else { 3000 };
    let mut result = Vec::new();
    let mut trial = |n: usize| {
        let (mut seq, mut ts) = (SEQ, TS);
        let mut sum: u64 = 0;
        let start = Instant::now();
        for i in 0..n {
            let k = i & (RING - 1);
            let encoded;
            let wire = if mode == Mode::Parse {
                frames[k]
            } else {
                let packet = &mut packets[k];
                packet.header.sequence = seq;
                packet.header.timestamp = ts;
                packet.header.marker = k % 16 == 0;
                seq = seq.wrapping_add(1);
                ts = ts.wrapping_add(step);
                if mode == Mode::Voice {
                    packet.payload.clear();
                    encoder.encode(&pcm[k], &mut packet.payload);
                }
                encoded = packet.to_bytes();
                black_box(encoded.as_slice())
            };
            if verify {
                result.extend_from_slice(wire);
            }
            if mode == Mode::Send {
                sum += u64::from(wire[3]) + u64::from(wire[7]) + u64::from(wire[wire.len() - 1]);
                continue;
            }
            let (h, payload) = parse_rtp(black_box(wire)).unwrap();
            sum += u64::from(h.sequence)
                + u64::from(h.timestamp)
                + u64::from(h.ssrc)
                + u64::from(h.payload_type)
                + u64::from(h.marker)
                + payload.len() as u64
                + u64::from(payload[0])
                + u64::from(payload[payload.len() - 1]);
            if verify {
                result.extend_from_slice(&h.to_bytes());
                result.extend_from_slice(payload);
            }
            if mode == Mode::Voice {
                decoded.clear();
                decoder.decode(payload, &mut decoded);
                black_box(decoded.as_slice());
                if verify {
                    for sample in &decoded {
                        result.extend_from_slice(&sample.to_le_bytes());
                    }
                }
            }
        }
        (start.elapsed().as_nanos(), sum)
    };
    if verify {
        trial(RING);
        io::stdout().write_all(&result).unwrap();
    } else {
        black_box(trial(count / 8));
        let (elapsed, sum) = trial(count);
        println!("{elapsed} {sum}");
    }
}
