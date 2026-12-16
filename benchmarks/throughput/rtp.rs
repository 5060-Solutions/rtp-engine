//! One benchmark process for one batch. No I/O or clock reads in timed loops.
use rtp_engine::{
    codec::{AudioDecoder, AudioEncoder, PcmuDecoder, PcmuEncoder},
    rtp::{RtpHeader, RtpPacket, RtpView, parse_rtp},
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
    if args.get(4).is_some_and(|mode| mode == "reuse") {
        run::<true>(&args);
    } else {
        run::<false>(&args);
    }
}

fn run<const REUSE: bool>(args: &[String]) {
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
        let mut scratch = [0u8; 1212];
        let mut payload_buf = Vec::with_capacity(SAMPLES);
        let pt = if size == SAMPLES { 0 } else { 96 };
        let start = Instant::now();
        for i in 0..n {
            let k = i & (RING - 1);
            let encoded;
            let wire = if mode == Mode::Parse {
                frames[k]
            } else {
                let marker = k % 16 == 0;
                let wire = if REUSE {
                    // Mirror the C sender: one contiguous source ring, one
                    // scratch payload for the encoder and one output packet.
                    let payload = if mode == Mode::Voice {
                        payload_buf.clear();
                        encoder.encode(&pcm[k], &mut payload_buf);
                        &payload_buf[..]
                    } else {
                        &frames[k][12..]
                    };
                    let mut header = RtpHeader::new(pt, seq, ts, SSRC);
                    header.marker = marker;
                    let n = header.write_packet(payload, &mut scratch).unwrap();
                    black_box(&scratch[..n])
                } else {
                    let packet = &mut packets[k];
                    packet.header.sequence = seq;
                    packet.header.timestamp = ts;
                    packet.header.marker = marker;
                    if mode == Mode::Voice {
                        packet.payload.clear();
                        encoder.encode(&pcm[k], &mut packet.payload);
                    }
                    encoded = packet.to_bytes();
                    black_box(encoded.as_slice())
                };
                seq = seq.wrapping_add(1);
                ts = ts.wrapping_add(step);
                wire
            };
            if verify {
                result.extend_from_slice(wire);
            }
            if mode == Mode::Send {
                sum += u64::from(wire[3]) + u64::from(wire[7]) + u64::from(wire[wire.len() - 1]);
                continue;
            }
            let (sequence, timestamp, ssrc, pt, marker, payload) = if REUSE {
                let h = RtpView::parse(black_box(wire)).unwrap();
                if verify {
                    result.extend_from_slice(h.header_bytes());
                    result.extend_from_slice(h.payload);
                }
                (
                    h.sequence,
                    h.timestamp,
                    h.ssrc,
                    h.payload_type,
                    h.marker,
                    h.payload,
                )
            } else {
                let (h, payload) = parse_rtp(black_box(wire)).unwrap();
                if verify {
                    result.extend_from_slice(&h.to_bytes());
                    result.extend_from_slice(payload);
                }
                (
                    h.sequence,
                    h.timestamp,
                    h.ssrc,
                    h.payload_type,
                    h.marker,
                    payload,
                )
            };
            sum += u64::from(sequence)
                + u64::from(timestamp)
                + u64::from(ssrc)
                + u64::from(pt)
                + u64::from(marker)
                + payload.len() as u64
                + u64::from(payload[0])
                + u64::from(payload[payload.len() - 1]);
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
