//! Raw Opus RTP payload contract, including cross-decoding with libopus.
#![cfg(feature = "opus")]

use kodecs_opus::packet;
use rtp_engine::codec::{AudioDecoder, AudioEncoder, RustOpusDecoder, RustOpusEncoder};

fn speech(n: usize, len: usize) -> Vec<i16> {
    (n * len..(n + 1) * len)
        .map(|i| {
            let t = i as f64 / 48000.;
            let p = std::f64::consts::TAU * 173. * t + 0.5 * (40. * t).sin();
            (10000. * p.sin() + 4800. * (3. * p).sin() + 3100. * (7. * p).sin()) as i16
        })
        .collect()
}

#[test]
fn mode_and_duration_follow_the_packet_on_the_wire() {
    for len in [120, 240, 480, 960, 1920, 2880] {
        let mut enc = RustOpusEncoder::wideband_speech().unwrap();
        let mut dec = RustOpusDecoder::new().unwrap();
        #[cfg(feature = "opus-libopus")]
        let mut reference = rtp_engine::codec::OpusDecoder::new().unwrap();
        for n in 0..4 {
            let mut buf = vec![42];
            assert_eq!(enc.encode(&speech(n, len), &mut buf), len);
            assert_eq!(buf[0], 42);
            let p = &buf[1..];
            assert_eq!(packet::samples(p, 48000).unwrap(), len);
            // Decode the TOC independently of the encoder (RFC 6716, table 2).
            let config = p[0] >> 3;
            if len < 480 {
                assert!(config >= 16, "expected CELT");
            } else {
                assert!(config < 12, "expected SILK");
            }
            let mut out = vec![123];
            dec.decode(p, &mut out);
            assert_eq!(out[0], 123);
            assert_eq!(out.len(), 1 + len);
            #[cfg(feature = "opus-libopus")]
            {
                let mut decoded = Vec::new();
                reference.decode(p, &mut decoded);
                assert_eq!(decoded.len(), len);
            }
        }
    }
}

#[test]
fn reject_invalid_inputs_without_overwriting_prior_output() {
    for rate in [0, 5999, 510001, u32::MAX] {
        assert!(RustOpusEncoder::with_bitrate(rate).is_err());
    }
    let mut enc = RustOpusEncoder::new().unwrap();
    assert!(enc.set_opus_complexity(11).is_err());
    enc.set_opus_packet_loss(0).unwrap();
    enc.set_opus_packet_loss(100).unwrap();
    assert!(enc.set_opus_packet_loss(101).is_err());
    let mut bytes = vec![9];
    assert_eq!(enc.encode(&[1; 959], &mut bytes), 0);
    assert_eq!(bytes, [9]);
    let mut dec = RustOpusDecoder::new().unwrap();
    let mut out = vec![321];
    for packet in [&[][..], &[3], &[3, 0], &[3, 63]] {
        dec.decode(packet, &mut out);
    }
    dec.conceal_loss(0, None, &mut out);
    dec.conceal_loss(119, None, &mut out);
    assert_eq!(out, [321]);
}

#[cfg(feature = "opus-libopus")]
#[test]
fn decode_each_others_packets_with_loss() {
    use rtp_engine::codec::{OpusDecoder, OpusEncoder};
    fn check(
        mut encoder: impl AudioEncoder,
        mut receiver: impl AudioDecoder,
        mut plc: impl AudioDecoder,
        rate: u32,
    ) {
        let packets: Vec<_> = (0..36)
            .map(|n| {
                let mut p = Vec::new();
                assert_eq!(encoder.encode(&speech(n, 960), &mut p), 960);
                p
            })
            .collect();
        let recovery = packets
            .iter()
            .enumerate()
            .skip(5)
            // RFC 6716 §4.2.3, one mono 20 ms SILK or hybrid frame.
            .find(|(_, p)| {
                p.len() > 1 && p[0] >> 3 < 16 && p[0].trailing_zeros() >= 3 && p[1] & 64 != 0
            })
            .map(|(i, _)| i);
        // At 16 kb/s both backends may spend the budget on the primary audio.
        if rate >= 24_000 {
            assert!(recovery.is_some(), "no redundancy at {rate}");
        }
        let next = recovery.unwrap_or(11);
        for (i, p) in packets.iter().enumerate() {
            if i + 1 == next {
                continue;
            }
            if i == next {
                let mut a = vec![];
                let mut b = vec![];
                receiver.conceal_loss(960, Some(p), &mut a);
                plc.conceal_loss(960, None, &mut b);
                assert_eq!((a.len(), b.len()), (960, 960));
                if recovery.is_some() {
                    assert_ne!(a, b, "FEC produced only PLC at {rate}");
                }
            }
            let mut pcm = vec![];
            receiver.decode(p, &mut pcm);
            plc.decode(p, &mut Vec::new());
            assert_eq!(pcm.len(), 960);
            assert!(pcm.iter().any(|v| v.unsigned_abs() > 100));
        }
    }
    for rate in [16000, 24000, 32000] {
        check(
            RustOpusEncoder::with_bitrate(rate).unwrap(),
            OpusDecoder::new().unwrap(),
            OpusDecoder::new().unwrap(),
            rate,
        );
        check(
            OpusEncoder::with_bitrate(rate).unwrap(),
            RustOpusDecoder::new().unwrap(),
            RustOpusDecoder::new().unwrap(),
            rate,
        );
    }
}
