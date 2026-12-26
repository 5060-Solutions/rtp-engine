//! The headless per-call media stream: real sockets for the round trips,
//! the sans-IO core for everything that needs exact control.
#![cfg(feature = "stream")]

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use rtp_engine::CodecType;
use rtp_engine::jitter::JitterMode;
use rtp_engine::rtp::RtpHeader;
use rtp_engine::srtp::SrtpContext;
use rtp_engine::stream::{
    Dropped, FrameKind, MediaStream, SrtpPair, StreamConfig, StreamCore, StreamEvent,
};
use tokio::net::UdpSocket;

const PEER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 4000);
const ELSEWHERE: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(10, 9, 9, 9)), 4000);

fn tone(samples: usize, rate: u32, hz: f32, start: usize) -> Vec<i16> {
    (start..start + samples)
        .map(|n| {
            let t = n as f32 / rate as f32;
            (8000.0 * (2.0 * std::f32::consts::PI * hz * t).sin()) as i16
        })
        .collect()
}

fn rtp(pt: u8, seq: u16, ts: u32, ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let mut packet = RtpHeader::new(pt, seq, ts, ssrc).to_bytes();
    packet.extend_from_slice(payload);
    packet
}

/// A pair of SRTP directions with fresh keys, as SDES would give both ends.
fn srtp_pairs() -> (SrtpPair, SrtpPair) {
    let (a_out, a_key) = SrtpContext::generate().unwrap();
    let (b_out, b_key) = SrtpContext::generate().unwrap();
    let a = SrtpPair {
        inbound: SrtpContext::from_base64(&b_key).unwrap(),
        outbound: a_out,
    };
    let b = SrtpPair {
        inbound: SrtpContext::from_base64(&a_key).unwrap(),
        outbound: b_out,
    };
    (a, b)
}

async fn socket() -> UdpSocket {
    UdpSocket::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0))
        .await
        .unwrap()
}

/// Two streams over loopback UDP with SRTP: what one sends, the other
/// decodes, in order, as audio rather than concealment.
async fn round_trip(codec: CodecType, srtp: bool) {
    let (a_socket, b_socket) = (socket().await, socket().await);
    let (a_addr, b_addr) = (
        a_socket.local_addr().unwrap(),
        b_socket.local_addr().unwrap(),
    );
    let (a_keys, b_keys) = if srtp {
        let (a, b) = srtp_pairs();
        (Some(a), Some(b))
    } else {
        (None, None)
    };
    let mut a = MediaStream::new(a_socket, StreamConfig::new(codec, b_addr), a_keys).unwrap();
    let mut b = MediaStream::new(b_socket, StreamConfig::new(codec, a_addr), b_keys).unwrap();

    let samples = codec.pcm_samples_per_packet();
    let sender = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        for n in 0..50 {
            ticker.tick().await;
            a.send_frame(&tone(samples, codec.pcm_rate(), 440.0, n * samples))
                .await
                .unwrap();
        }
        a
    });

    let mut received = 0;
    let mut energy = 0.0_f64;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while received < 40 && tokio::time::Instant::now() < deadline {
        let event = tokio::time::timeout(Duration::from_secs(1), b.recv_frame())
            .await
            .unwrap()
            .unwrap();
        if let StreamEvent::Frame(frame) = event {
            assert_eq!(frame.pcm.len(), samples, "20 ms at the codec's PCM rate");
            if frame.kind == FrameKind::Received {
                received += 1;
                energy += frame.pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
            }
        }
    }
    let a = sender.await.unwrap();
    assert!(received >= 40, "only {received} frames arrived");
    assert!(energy > 0.0, "the tone came through");
    assert_eq!(a.stats().packets_sent, 50);
    let stats = b.stats();
    assert_eq!(stats.dropped_unauthenticated, 0);
    assert_eq!(stats.latched, Some(a_addr));
}

#[tokio::test]
async fn stream_round_trip_pcmu_srtp() {
    round_trip(CodecType::Pcmu, true).await;
}

#[tokio::test]
async fn stream_round_trip_g722() {
    round_trip(CodecType::G722, false).await;
}

#[cfg(any(feature = "opus-libopus", feature = "opus"))]
#[tokio::test]
async fn stream_round_trip_opus_srtp() {
    round_trip(CodecType::Opus, true).await;
}

/// A digit queued on one side arrives on the other once, over SRTP, and
/// audio resumes after it.
#[tokio::test]
async fn dtmf_zero_round_trip() {
    let (a_socket, b_socket) = (socket().await, socket().await);
    let (a_addr, b_addr) = (
        a_socket.local_addr().unwrap(),
        b_socket.local_addr().unwrap(),
    );
    let (a_keys, b_keys) = srtp_pairs();
    let codec = CodecType::Pcmu;
    let mut a = MediaStream::new(a_socket, StreamConfig::new(codec, b_addr), Some(a_keys)).unwrap();
    let mut b = MediaStream::new(b_socket, StreamConfig::new(codec, a_addr), Some(b_keys)).unwrap();

    a.send_dtmf('0').unwrap();
    for n in 0..15 {
        a.send_frame(&tone(160, 8000, 300.0, n * 160))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut digits = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(100), b.recv_frame()).await {
            Ok(Ok(StreamEvent::Dtmf(event))) => digits.push(event.digit),
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(e)) => panic!("{e}"),
        }
    }
    assert_eq!(digits, vec!['0']);
}

#[test]
fn send_dtmf_refuses_a_non_digit() {
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), None).unwrap();
    assert!(core.queue_dtmf('x').is_err());
    for digit in ['0', '9', '*', '#', 'A', 'd'] {
        assert!(core.queue_dtmf(digit).is_ok(), "{digit}");
    }
}

/// RFC 4733 §2.5.1.4: the end packet is sent three times, and every packet
/// of one event shares its timestamp. One press is one digit.
#[test]
fn rfc4733_event_decoded_once_with_end_bit_repeats() {
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), None).unwrap();
    let now = Instant::now();
    let mut digits = Vec::new();
    for (seq, (end, duration)) in [
        (false, 160u16),
        (false, 320),
        (true, 480),
        (true, 480),
        (true, 480),
    ]
    .into_iter()
    .enumerate()
    {
        let flags = if end { 0x8A } else { 10 };
        let payload = [0u8, flags, (duration >> 8) as u8, duration as u8];
        let packet = rtp(101, 100 + seq as u16, 8000, 7, &payload);
        if let Ok(Some(event)) = core.ingest(&packet, PEER, now) {
            digits.push(event.digit);
        }
    }
    // A second press of the same digit is a new event (a new timestamp).
    let packet = rtp(101, 105, 9600, 7, &[0, 0x8A, 0, 160]);
    if let Ok(Some(event)) = core.ingest(&packet, PEER, now) {
        digits.push(event.digit);
    }
    assert_eq!(digits, vec!['0', '0']);
}

/// A telephone-event payload type equal to the audio one would turn every
/// audio packet into a digit: refused.
#[test]
fn dtmf_on_the_audio_payload_type_is_refused() {
    let mut config = StreamConfig::new(CodecType::Pcmu, PEER);
    config.dtmf_payload_type = Some(0);
    assert!(StreamCore::new(config, None).is_err());
}

/// A late end packet of an earlier digit is not that digit pressed again:
/// events older than the newest one seen are ignored (RFC 4733 timestamps
/// only move forward within a stream).
#[test]
fn a_stale_event_is_not_a_new_press() {
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), None).unwrap();
    let now = Instant::now();
    let event = |seq: u16, ts: u32, digit: u8, end: bool| {
        let flags = if end { 0x8A } else { 0x0A };
        rtp(101, seq, ts, 7, &[digit, flags, 0x01, 0xE0])
    };
    let mut digits = Vec::new();
    for packet in [
        event(1, 1000, 1, false),
        event(2, 1000, 1, true),
        event(3, 2000, 2, false),
        event(4, 1000, 1, true),
    ] {
        if let Ok(Some(e)) = core.ingest(&packet, PEER, now) {
            digits.push(e.digit);
        }
    }
    assert_eq!(digits, vec!['1', '2']);

    // Timestamps wrap: an event just past u32::MAX is newer, not older.
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), None).unwrap();
    let mut digits = Vec::new();
    for packet in [event(5, u32::MAX - 100, 3, false), event(6, 50, 4, false)] {
        if let Ok(Some(e)) = core.ingest(&packet, PEER, now) {
            digits.push(e.digit);
        }
    }
    assert_eq!(digits, vec!['3', '4']);
}

/// Packets that fail SRTP authentication are dropped and counted, never
/// played, and never latch the stream to their source.
#[test]
fn srtp_auth_failure_packets_dropped() {
    let (_, b_keys) = srtp_pairs();
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), Some(b_keys)).unwrap();
    let (mut forger, _) = SrtpContext::generate().unwrap();
    let forged = forger
        .protect_rtp(&rtp(0, 1, 160, 9, &[0xFF; 160]))
        .unwrap();
    assert_eq!(
        core.ingest(&forged, ELSEWHERE, Instant::now()),
        Err(Dropped::Unauthenticated)
    );
    let stats = core.stats();
    assert_eq!(stats.dropped_unauthenticated, 1);
    assert_eq!(stats.latched, None);
    assert_eq!(stats.jitter.packets_received, 0);
}

#[test]
fn srtp_replayed_packet_dropped() {
    let (a_keys, b_keys) = srtp_pairs();
    let mut sender = a_keys.outbound;
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), Some(b_keys)).unwrap();
    let packet = sender
        .protect_rtp(&rtp(0, 1, 160, 9, &[0xFF; 160]))
        .unwrap();
    let now = Instant::now();
    assert_eq!(core.ingest(&packet, PEER, now), Ok(None));
    assert_eq!(core.ingest(&packet, PEER, now), Err(Dropped::Replayed));
    assert_eq!(core.stats().dropped_replayed, 1);
}

/// Symmetric RTP: the stream answers where the media really comes from, but
/// only learns that from a packet it can trust: plain RTP from the host the
/// SDP named, or any packet that authenticated under SRTP. Once latched,
/// nothing else gets in.
#[test]
fn rtp_from_unexpected_source_ignored_after_latch() {
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), None).unwrap();
    let now = Instant::now();
    let nat_port = SocketAddr::new(PEER.ip(), 31_000);
    assert_eq!(
        core.ingest(&rtp(0, 1, 160, 9, &[0; 160]), nat_port, now),
        Ok(None)
    );
    assert_eq!(core.stats().latched, Some(nat_port));
    assert_eq!(
        core.ingest(&rtp(0, 2, 320, 9, &[0; 160]), PEER, now),
        Err(Dropped::UnexpectedSource),
        "once latched, even the SDP address is someone else"
    );
    assert_eq!(core.destination(), nat_port);
}

#[test]
fn latch_only_to_sdp_host_or_first_authenticated_srtp() {
    let now = Instant::now();
    let mut plain = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), None).unwrap();
    assert_eq!(
        plain.ingest(&rtp(0, 1, 160, 9, &[0; 160]), ELSEWHERE, now),
        Err(Dropped::UnexpectedSource),
        "plain RTP from a host the SDP did not name"
    );
    assert_eq!(plain.stats().latched, None);
    assert_eq!(plain.destination(), PEER);

    let (a_keys, b_keys) = srtp_pairs();
    let mut sender = a_keys.outbound;
    let mut secure =
        StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), Some(b_keys)).unwrap();
    let packet = sender.protect_rtp(&rtp(0, 1, 160, 9, &[0; 160])).unwrap();
    assert_eq!(secure.ingest(&packet, ELSEWHERE, now), Ok(None));
    assert_eq!(
        secure.stats().latched,
        Some(ELSEWHERE),
        "authenticated, so trusted"
    );
}

/// A new SSRC is a new stream: the old one's buffered packets and sequence
/// numbers must not hold it up or be mixed into it.
#[test]
fn ssrc_change_resets_the_buffer() {
    let mut config = StreamConfig::new(CodecType::Pcmu, PEER);
    config.jitter = JitterMode::Fixed { delay_ms: 0 };
    let mut core = StreamCore::new(config, None).unwrap();
    let t0 = Instant::now();
    for seq in 0..5u16 {
        core.ingest(
            &rtp(0, seq, u32::from(seq) * 160, 1, &[0x10; 160]),
            PEER,
            t0,
        )
        .unwrap();
    }
    core.ingest(&rtp(0, 40_000, 7, 2, &[0x20; 160]), PEER, t0)
        .unwrap();
    assert_eq!(core.stats().ssrc_changes, 1);
    let events = core.playout(t0 + Duration::from_millis(20));
    let frame = events
        .iter()
        .find_map(|e| match e {
            StreamEvent::Frame(f) => Some(f),
            _ => None,
        })
        .unwrap();
    assert_eq!(frame.kind, FrameKind::Received);
    let mut expected = Vec::new();
    rtp_engine::codec::create_decoder(CodecType::Pcmu)
        .unwrap()
        .decode(&[0x20; 160], &mut expected);
    assert_eq!(frame.pcm, expected, "the new source's audio, not the old");
}

/// No RTP at all is reported, repeatedly, so the caller can hang up a dead
/// call; and a pause in a live stream plays as silence at the same cadence.
#[test]
fn silence_and_timeouts_are_reported() {
    let mut config = StreamConfig::new(CodecType::Pcmu, PEER);
    config.rtp_timeout = Duration::from_millis(500);
    let mut core = StreamCore::new(config, None).unwrap();
    let t0 = Instant::now();
    // The clock starts at the stream's first tick.
    assert_eq!(core.playout(t0), vec![]);
    assert_eq!(core.playout(t0 + Duration::from_millis(100)), vec![]);
    let timeouts = |events: &[StreamEvent]| {
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Timeout { .. }))
            .count()
    };
    assert_eq!(timeouts(&core.playout(t0 + Duration::from_millis(500))), 1);
    assert_eq!(timeouts(&core.playout(t0 + Duration::from_millis(520))), 0);
    assert_eq!(timeouts(&core.playout(t0 + Duration::from_millis(1000))), 1);

    let t1 = t0 + Duration::from_secs(2);
    core.ingest(&rtp(0, 1, 160, 3, &[0xFF; 160]), PEER, t1)
        .unwrap();
    let kinds: Vec<FrameKind> = (1..10)
        .flat_map(|n| core.playout(t1 + Duration::from_millis(40 + n * 20)))
        .filter_map(|e| match e {
            StreamEvent::Frame(f) => Some(f.kind),
            _ => None,
        })
        .collect();
    assert_eq!(kinds[0], FrameKind::Received);
    assert!(
        kinds[1..].iter().all(|k| *k == FrameKind::Silence),
        "{kinds:?}"
    );
}

/// The agent's jitter targets are the defaults: target 40, min 20, max 120.
#[test]
fn jitter_targets_40_20_120() {
    let config = StreamConfig::new(CodecType::Pcmu, PEER);
    assert_eq!(
        config.jitter,
        JitterMode::Adaptive {
            target_ms: 40,
            min_ms: 20,
            max_ms: 120
        }
    );
    let core = StreamCore::new(config, None).unwrap();
    assert_eq!(core.stats().jitter.current_delay_ms, 40);
}

/// Outgoing packets carry the negotiated payload type, a continuous
/// sequence and the codec's RTP clock, SRTP-protected when keyed.
#[test]
fn packetize_numbers_and_clocks_the_stream() {
    let mut config = StreamConfig::new(CodecType::G722, PEER);
    config.payload_type = 9;
    let mut core = StreamCore::new(config, None).unwrap();
    let first = core.packetize(&[0; 320]).unwrap().remove(0);
    let second = core.packetize(&[0; 320]).unwrap().remove(0);
    let (h1, h2) = (
        RtpHeader::parse(&first).unwrap(),
        RtpHeader::parse(&second).unwrap(),
    );
    assert_eq!(h1.payload_type, 9);
    assert!(h1.marker, "the first packet of a talkspurt is marked");
    assert_eq!(h2.sequence, h1.sequence.wrapping_add(1));
    assert_eq!(
        h2.timestamp,
        h1.timestamp.wrapping_add(160),
        "8000 Hz clock"
    );
    assert_eq!(first.len(), 12 + 160);
    assert!(core.packetize(&[0; 100]).is_err(), "a frame must be 20 ms");
}

/// A low background hiss: what DTX's comfort noise models.
fn hiss(samples: usize, seed: &mut u32) -> Vec<i16> {
    (0..samples)
        .map(|_| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 17;
            *seed ^= *seed << 5;
            (*seed % 400) as i16 - 200
        })
        .collect()
}

/// Talk, pause, talk: 1 s of tone, 2 s of hiss, 1 s of tone, 20 ms at a
/// time.
fn talk_pause_talk() -> Vec<Vec<i16>> {
    let mut seed = 1;
    let mut frames = Vec::new();
    for n in 0..200 {
        frames.push(if (50..150).contains(&n) {
            hiss(160, &mut seed)
        } else {
            tone(160, 8000, 440.0, n * 160)
        });
    }
    frames
}

/// G.729 with DTX goes quiet in a pause: a SID or nothing instead of 20
/// bytes every 20 ms. The RTP clock keeps running through the gap and the
/// next talkspurt is marked, its sequence carrying straight on.
#[test]
fn g729_dtx_sends_nothing_in_a_pause() {
    let mut config = StreamConfig::new(CodecType::G729, PEER);
    config.dtx = true;
    let mut core = StreamCore::new(config, None).unwrap();
    let mut sent = Vec::new();
    for (n, frame) in talk_pause_talk().iter().enumerate() {
        for d in core.packetize(frame).unwrap() {
            sent.push((n, RtpHeader::parse(&d).unwrap(), d.len() - 12));
        }
    }
    // The VAD holds speech for a few hundred ms into the pause while it
    // settles on the noise floor; past that, DTX.
    let in_pause = |n: usize| (70..150).contains(&n);
    let pause: Vec<_> = sent.iter().filter(|(n, ..)| in_pause(*n)).collect();
    assert!(
        pause.len() < 20,
        "{} packets in 1.6 s of pause",
        pause.len()
    );
    assert!(
        pause.iter().all(|(_, _, len)| *len == 2),
        "only SIDs in a pause: {:?}",
        pause.iter().map(|(n, _, l)| (*n, *l)).collect::<Vec<_>>()
    );

    let (first_n, first, _) = &sent[0];
    for pair in sent.windows(2) {
        assert_eq!(pair[1].1.sequence, pair[0].1.sequence.wrapping_add(1));
    }
    let resumed = sent
        .iter()
        .find(|(n, _, len)| *n >= 150 && *len >= 10)
        .unwrap();
    assert!(resumed.1.marker, "a talkspurt after DTX is marked");
    let (first_n, elapsed) = (*first_n, resumed.1.timestamp.wrapping_sub(first.timestamp));
    assert!(
        elapsed == (resumed.0 - first_n) as u32 * 160
            || elapsed == (resumed.0 - first_n) as u32 * 160 + 80,
        "RTP clock ran through the pause: {elapsed}"
    );
    assert!(
        sent.iter()
            .filter(|(n, ..)| *n < 50)
            .all(|(_, _, len)| *len == 20)
    );
}

/// A DTX sender's pause plays out as its comfort noise, not as zeros, and
/// speech after it decodes normally.
#[test]
fn g729_dtx_pause_plays_comfort_noise() {
    let mut a_config = StreamConfig::new(CodecType::G729, PEER);
    a_config.dtx = true;
    let mut a = StreamCore::new(a_config, None).unwrap();
    let mut b = StreamCore::new(StreamConfig::new(CodecType::G729, PEER), None).unwrap();

    let t0 = Instant::now();
    let mut played = Vec::new();
    for (n, frame) in talk_pause_talk().iter().enumerate() {
        let now = t0 + Duration::from_millis(20 * n as u64);
        for d in a.packetize(frame).unwrap() {
            b.ingest(&d, PEER, now).unwrap();
        }
        for e in b.playout(now) {
            if let StreamEvent::Frame(f) = e {
                played.push((n, f));
            }
        }
    }
    let rms = |pcm: &[i16]| {
        (pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt()
    };
    let pause: Vec<_> = played
        .iter()
        .filter(|(n, _)| (80..140).contains(n))
        .collect();
    assert!(
        pause.iter().any(|(_, f)| f.kind == FrameKind::Silence),
        "the pause is a pause"
    );
    assert!(
        pause.iter().all(|(_, f)| rms(&f.pcm) > 10.0),
        "comfort noise, not zeros: {:?}",
        pause
            .iter()
            .map(|(_, f)| rms(&f.pcm) as i32)
            .collect::<Vec<_>>()
    );
    let after: Vec<_> = played.iter().filter(|(n, _)| *n >= 170).collect();
    assert!(
        after
            .iter()
            .all(|(_, f)| f.kind == FrameKind::Received && rms(&f.pcm) > 1000.0)
    );
}

mod fuzz {
    use super::*;
    use proptest::prelude::*;

    fn core(srtp: bool, codec: usize) -> StreamCore {
        let keys = srtp.then(|| srtp_pairs().1);
        let codecs = CodecType::all();
        let codec = codecs[codec % codecs.len()];
        StreamCore::new(StreamConfig::new(codec, PEER), keys).unwrap()
    }

    fn core_payload_type(codec: usize) -> u8 {
        let codecs = CodecType::all();
        codecs[codec % codecs.len()].payload_type()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// Arbitrary datagrams never panic the stream, plain or SRTP, and
        /// playout carries on afterwards.
        #[test]
        fn arbitrary_datagrams_never_panic(
            datagrams in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..300), 1..20),
            srtp in any::<bool>(),
            codec in any::<usize>(),
        ) {
            let mut core = core(srtp, codec);
            let t0 = Instant::now();
            for (n, datagram) in datagrams.iter().enumerate() {
                let _ = core.ingest(datagram, PEER, t0 + Duration::from_millis(n as u64 * 20));
                let _ = core.playout(t0 + Duration::from_millis(n as u64 * 20 + 10));
            }
            prop_assert!(core.stats().jitter.buffer_depth <= 50);
        }

        /// Valid packets with mutated headers (version, CSRC count,
        /// extension and padding bits, lengths) never panic either.
        #[test]
        fn mutated_rtp_headers_never_panic(
            first in any::<u8>(),
            pt in any::<u8>(),
            seq in any::<u16>(),
            payload in proptest::collection::vec(any::<u8>(), 0..200),
            cut in 0usize..240,
            codec in any::<usize>(),
        ) {
            let mut core = core(false, codec);
            // Mostly on the audio payload type, so the decoder runs.
            let pt = if pt % 4 == 0 { pt & 0x7F } else { core_payload_type(codec) };
            let mut packet = rtp(pt, seq, 0, 1, &payload);
            packet[0] = 0x80 | (first & 0x3F);
            packet.truncate(cut.max(1));
            let now = Instant::now();
            let _ = core.ingest(&packet, PEER, now);
            let _ = core.playout(now + Duration::from_millis(100));
        }
    }
}

#[test]
fn reused_srtp_slots_never_repeat_old_dtmf_or_authentication_tags() {
    use rtp_engine::{rtp::RtpView, stream::DatagramBatch};
    let mut config = StreamConfig::new(CodecType::Pcma, PEER);
    config.dtmf_packets = 2;
    let (sender, mut receiver) = srtp_pairs();
    let mut stream = StreamCore::new(config, Some(sender)).unwrap();
    let mut batch = DatagramBatch::default();
    let mut pointer = None;
    let mut previous = None;
    for n in 0..16 {
        if n % 4 == 1 {
            stream.queue_dtmf('8').unwrap();
        }
        let out = stream.packetize_into(&[700; 160], &mut batch).unwrap();
        assert_eq!(out.len(), if n % 4 == 2 { 3 } else { 1 });
        assert_eq!(out[0].as_ptr(), *pointer.get_or_insert(out[0].as_ptr()));
        for wire in out {
            let data = receiver.inbound.unprotect_rtp_in_place(wire).unwrap();
            let view = RtpView::parse(data).unwrap();
            if let Some(seq) = previous {
                assert_eq!(view.sequence, seq);
            }
            previous = Some(view.sequence.wrapping_add(1));
            if matches!(n % 4, 1 | 2) {
                assert_eq!(view.payload_type, 101);
                assert_eq!(view.payload.len(), 4);
                assert_eq!(view.payload[0], 8);
            } else {
                assert_eq!(view.payload_type, 8);
                assert_eq!(view.payload.len(), 160);
            }
        }
    }
}

#[test]
fn reused_annex_b_suppression_matches_each_owned_packet() {
    use rtp_engine::{rtp::RtpView, stream::DatagramBatch};
    let mut cfg = StreamConfig::new(CodecType::G729, PEER);
    cfg.dtx = true;
    let mut a = StreamCore::new(cfg.clone(), None).unwrap();
    let mut b = StreamCore::new(cfg, None).unwrap();
    let mut batch = DatagramBatch::default();
    let mut base = None;
    let mut silent = 0;
    for pcm in talk_pause_talk() {
        let owned = a.packetize(&pcm).unwrap();
        let out = b.packetize_into(&pcm, &mut batch).unwrap();
        assert_eq!(owned.len(), out.len());
        if out.is_empty() {
            silent += 1;
        }
        for (x, y) in owned.iter().zip(out) {
            let (x, y) = (RtpView::parse(x).unwrap(), RtpView::parse(y).unwrap());
            let diff = (
                x.sequence.wrapping_sub(y.sequence),
                x.timestamp.wrapping_sub(y.timestamp),
            );
            assert_eq!(diff, *base.get_or_insert(diff));
            assert_eq!((x.marker, x.payload), (y.marker, y.payload));
        }
    }
    assert!(silent > 40);
}

#[cfg(any(feature = "opus-libopus", feature = "opus"))]
#[test]
fn opus_complexity_is_explicit_and_does_not_reset_the_clock() {
    use rtp_engine::{codec::create_decoder, rtp::RtpView, stream::DatagramBatch};
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Opus, PEER), None).unwrap();
    let mut decoder = create_decoder(CodecType::Opus).unwrap();
    let mut batch = DatagramBatch::default();
    let mut previous = None;
    let mut samples = Vec::new();
    for level in 0..=10 {
        core.set_opus_complexity(level).unwrap();
        assert!(core.set_opus_complexity(11).is_err());
        let packets = core
            .packetize_into(
                &tone(960, 48000, 440., usize::from(level) * 960),
                &mut batch,
            )
            .unwrap();
        let view = RtpView::parse(&packets[0]).unwrap();
        if let Some(t) = previous {
            assert_eq!(view.timestamp, t);
        }
        previous = Some(view.timestamp.wrapping_add(960));
        decoder.decode(view.payload, &mut samples);
        assert_eq!(samples.len(), (usize::from(level) + 1) * 960);
    }
    let mut other = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), None).unwrap();
    assert!(other.set_opus_complexity(5).is_err());
}

#[test]
fn in_place_ingest_authenticates_before_decryption_and_counts_wire_bytes() {
    let (a_keys, b_keys) = srtp_pairs();
    let mut sender = a_keys.outbound;
    let mut core = StreamCore::new(StreamConfig::new(CodecType::Pcmu, PEER), Some(b_keys)).unwrap();
    let now = Instant::now();
    let plain = rtp(0, 2, 320, 9, &[0x73; 160]);
    let encrypted = sender.protect_rtp(&plain).unwrap();
    let mut forged = encrypted.clone();
    forged[14] ^= 0x12;
    let unchanged = forged.clone();
    assert_eq!(
        core.ingest_in_place(&mut forged, ELSEWHERE, now),
        Err(Dropped::Unauthenticated)
    );
    assert_eq!(forged, unchanged);
    assert_eq!(core.stats().latched, None);

    let mut received = encrypted.clone();
    assert_eq!(core.ingest_in_place(&mut received, PEER, now), Ok(None));
    assert_eq!(&received[..plain.len()], plain);
    assert_eq!(core.stats().bytes_received, encrypted.len() as u64);
    let mut replay = encrypted.clone();
    assert_eq!(
        core.ingest_in_place(&mut replay, PEER, now),
        Err(Dropped::Replayed)
    );
    assert_eq!(replay, encrypted);
    assert_eq!(core.stats().jitter.packets_received, 1);
    assert_eq!(core.stats().dropped_replayed, 1);
    assert_eq!(core.stats().dropped_unauthenticated, 1);
}

#[cfg(any(feature = "opus", feature = "opus-libopus"))]
#[test]
fn opus_srtp_keeps_playout_cadence_through_reordering_and_burst_loss() {
    let (a, b) = srtp_pairs();
    let mut config = StreamConfig::new(CodecType::Opus, PEER);
    config.jitter = JitterMode::Fixed { delay_ms: 60 };
    let mut tx = StreamCore::new(config.clone(), Some(a)).unwrap();
    let mut rx = StreamCore::new(config, Some(b)).unwrap();
    let packets: Vec<_> = (0..60)
        .map(|n| {
            tx.packetize(&tone(960, 48_000, 220., n * 960))
                .unwrap()
                .remove(0)
        })
        .collect();
    let start = Instant::now();
    for tick in 0..63 {
        let now = start + Duration::from_millis(tick * 20);
        // Swap two adjacent arrivals, lose one packet and then a three-frame burst.
        let index = match tick {
            6 => 7,
            7 => 6,
            n => n,
        };
        if index < 60 && !matches!(index, 13 | 30..=32) {
            rx.ingest(&packets[index as usize], PEER, now).unwrap();
        }
        let frames: Vec<_> = rx
            .playout(now)
            .into_iter()
            .filter_map(|event| match event {
                StreamEvent::Frame(f) => Some(f),
                _ => None,
            })
            .collect();
        if tick < 3 {
            assert_eq!(frames.len(), 0);
            continue;
        }
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.pcm.len(), 960);
        let lost = matches!(tick - 3, 13 | 30..=32);
        assert_eq!(
            frame.kind,
            if lost {
                FrameKind::Concealed
            } else {
                FrameKind::Received
            }
        );
        assert!(frame.pcm.iter().any(|x| x.unsigned_abs() > 10));
    }
    assert_eq!(rx.stats().jitter.packets_lost, 4);
}

#[test]
fn reusable_playout_keeps_pcm_capacity_and_event_order() {
    let mut cfg = StreamConfig::new(CodecType::Pcmu, PEER);
    cfg.jitter = JitterMode::Fixed { delay_ms: 40 };
    cfg.rtp_timeout = Duration::from_millis(80);
    let mut owned = StreamCore::new(cfg.clone(), None).unwrap();
    let mut reuse = StreamCore::new(cfg, None).unwrap();
    let start = Instant::now();
    let mut pcm = vec![123; 160];
    let ptr = pcm.as_ptr();
    let mut saw_both = false;
    for tick in 0_u16..18 {
        let now = start + Duration::from_millis(u64::from(tick) * 20);
        if matches!(tick, 1 | 2 | 4 | 5 | 6 | 7) {
            let packet = rtp(0, tick, u32::from(tick) * 160, 3, &[tick as u8; 160]);
            owned.ingest(&packet, PEER, now).unwrap();
            reuse.ingest(&packet, PEER, now).unwrap();
        }
        let events = owned.playout(now);
        let (timeout, kind) = reuse.playout_into(now, &mut pcm);
        let mut iter = events.iter();
        if let Some(silent_for) = timeout {
            assert_eq!(iter.next(), Some(&StreamEvent::Timeout { silent_for }));
            saw_both |= kind.is_some();
        }
        match kind {
            Some(kind) => {
                let Some(StreamEvent::Frame(frame)) = iter.next() else {
                    panic!("missing audio")
                };
                assert_eq!((frame.kind, &frame.pcm), (kind, &pcm));
            }
            None => assert_eq!(pcm, [] as [i16; 0]),
        }
        assert!(iter.next().is_none());
        assert_eq!(pcm.as_ptr(), ptr);
    }
    assert!(saw_both);
}
