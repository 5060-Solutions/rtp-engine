//! One consumer owns sequence assignment, SRTP protection and the UDP write.
//! Microphone callbacks never wait for socket readiness or spawn per-packet tasks.

use super::{Arc, AtomicBool, Ordering, RtpCounters, SocketAddr, UdpSocket};
use std::sync::Mutex;
use tokio::sync::mpsc;

// A device callback can contain multiple audio frames. Allow a burst plus
// the three end reports of a telephone event. Never wait to fill the queue.
const BURST: usize = 8;

#[derive(Clone)]
pub(super) struct Sender {
    packets: mpsc::Sender<Vec<u8>>,
    writer: tokio::task::AbortHandle,
}

impl Sender {
    pub(super) fn stop(&self) {
        // Wake an idle writer even if the caller retains a stopped session.
        self.writer.abort();
    }

    pub(super) async fn telephone_event(&self, packet: Vec<u8>) -> bool {
        // The digit task can wait for a slot without delaying capture.
        self.packets.send(packet).await.is_ok()
    }

    #[cfg(any(feature = "device", test))]
    pub(super) fn enqueue(&self, packet: Vec<u8>) -> bool {
        // Discard on overload instead of blocking the device or building up
        // an unbounded delay. Dropped packets consume no sequence numbers.
        self.packets.try_send(packet).is_ok()
    }
}

/// Protected by the same lock for microphone capture and keepalive. No
/// producer can insert silence between deciding to hand over and enqueueing
/// the first live frame.
#[cfg(feature = "device")]
pub(super) struct Audio {
    pub packetizer: super::TxEncoder,
    pub sender: Sender,
    pub ts: Arc<super::AtomicU32>,
    pub stride: u32,
    pub payload_type: Arc<std::sync::atomic::AtomicU8>,
    pub ssrc: u32,
    pub dtx: Arc<AtomicBool>,
    pub mic_started: bool,
}

#[cfg(feature = "device")]
impl Audio {
    pub(super) fn capture(&mut self, pcm: &[i16]) -> u64 {
        let count = self.queue(pcm);
        self.mic_started |= count > 0;
        count
    }

    pub(super) fn punch(&mut self, silence: &[i16]) -> bool {
        if self.mic_started {
            return false;
        }
        self.queue(silence);
        true
    }

    pub(super) fn queue(&mut self, pcm: &[i16]) -> u64 {
        let pt = self.payload_type.load(Ordering::Relaxed);
        self.packetizer
            .encoder
            .set_dtx(self.dtx.load(Ordering::Relaxed));
        let mut queued = 0;
        for packet in self
            .packetizer
            .packets(pcm, &self.ts, self.stride, pt, self.ssrc)
        {
            if self.sender.enqueue(packet) {
                queued += 1;
            }
        }
        queued
    }
}

pub(super) struct Writer {
    pub socket: Arc<UdpSocket>,
    pub remote: SocketAddr,
    pub learned: Arc<Mutex<Option<SocketAddr>>>,
    pub running: Arc<AtomicBool>,
    pub counters: RtpCounters,
    #[cfg(feature = "srtp")]
    pub srtp: Option<super::SharedSrtp>,
}

impl Writer {
    pub(super) fn start(self, initial_sequence: u16) -> Sender {
        let (tx, rx) = mpsc::channel(BURST);
        let writer = tokio::spawn(self.run(rx, initial_sequence));
        Sender {
            packets: tx,
            writer: writer.abort_handle(),
        }
    }

    async fn run(self, mut pending: mpsc::Receiver<Vec<u8>>, mut next: u16) {
        while let Some(mut packet) = pending.recv().await {
            if !self.running.load(Ordering::Relaxed) {
                break;
            }
            // All producers use an RTP header with a placeholder sequence.
            // Consume the number even if a subsequent UDP send fails. SRTP
            // must never reuse a packet index after sealing a packet.
            number(&mut packet, &mut next);
            #[cfg(feature = "srtp")]
            let Some(packet) = super::protect_for_send(self.srtp.as_ref(), packet, super::seal_rtp)
            else {
                continue;
            };
            let dest = self
                .learned
                .lock()
                .ok()
                .and_then(|g| *g)
                .unwrap_or(self.remote);
            if self.socket.send_to(&packet, dest).await.is_ok() {
                self.counters.record_sent(packet.len() as u64);
            }
        }
    }
}

pub(super) fn number(packet: &mut [u8], next: &mut u16) {
    packet[2..4].copy_from_slice(&next.to_be_bytes());
    *next = next.wrapping_add(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtp::RtpHeader;
    use tokio::time::{Duration, timeout};

    fn audio(timestamp: u32) -> Vec<u8> {
        RtpHeader::new(111, 0, timestamp, 42).packet_bytes(&[0xf8, 0xff, 0xfe])
    }

    async fn endpoints() -> (Writer, UdpSocket) {
        let out = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let writer = Writer {
            socket: Arc::new(out),
            remote: peer.local_addr().unwrap(),
            learned: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(true)),
            counters: RtpCounters::new("opus"),
            #[cfg(feature = "srtp")]
            srtp: None,
        };
        (writer, peer)
    }

    async fn receive(peer: &UdpSocket) -> Vec<u8> {
        let mut buf = [0; 256];
        let n = timeout(Duration::from_secs(3), peer.recv(&mut buf))
            .await
            .expect("missing RTP packet")
            .unwrap();
        buf[..n].to_vec()
    }

    #[tokio::test]
    async fn callback_burst_and_keepalive_use_one_ordered_sequence() {
        let (writer, peer) = endpoints().await;
        let counters = writer.counters.clone();
        let microphone = writer.start(65533);
        let startup = microphone.clone();
        // Enqueue before yielding to the sole writer. No timer drives it.
        for i in 0..BURST {
            let source = if i % 3 == 0 { &startup } else { &microphone };
            assert!(source.enqueue(audio(i as u32 * 960)));
        }
        assert!(
            !microphone.enqueue(audio(99_000)),
            "a full queue cannot block the callback"
        );
        for i in 0..BURST {
            let received = receive(&peer).await;
            let h = RtpHeader::parse(&received).unwrap();
            assert_eq!(h.sequence, 65533u16.wrapping_add(i as u16));
            assert_eq!(h.timestamp, i as u32 * 960);
            assert_eq!(h.ssrc, 42);
        }
        // A dropped burst consumes neither a sequence number nor wire stats.
        assert!(microphone.enqueue(audio(100_000)));
        let h = RtpHeader::parse(&receive(&peer).await).unwrap();
        assert_eq!(h.sequence, 65533u16.wrapping_add(BURST as u16));
        assert_eq!(h.timestamp, 100_000);
        assert_eq!(counters.snapshot().packets_sent, BURST as u64 + 1);
    }

    #[cfg(all(feature = "device", feature = "g711"))]
    #[tokio::test]
    async fn live_audio_replaces_startup_silence_but_preserves_muted_keepalive() {
        use super::super::TxEncoder;
        use crate::codec::{CodecType, create_encoder};
        use std::sync::atomic::{AtomicU8, AtomicU32};

        let (writer, peer) = endpoints().await;
        let mut audio = Audio {
            packetizer: TxEncoder {
                encoder: create_encoder(CodecType::Pcmu).unwrap(),
                scratch: Vec::new(),
                audio_end: None,
            },
            sender: writer.start(17),
            ts: Arc::new(AtomicU32::new(0)),
            stride: 160,
            payload_type: Arc::new(AtomicU8::new(0)),
            ssrc: 42,
            dtx: Arc::new(AtomicBool::new(false)),
            mic_started: false,
        };
        let silence = [0; 160];
        assert!(audio.punch(&silence));
        assert_eq!(audio.capture(&[1000; 160]), 1);
        assert!(!audio.punch(&silence));
        assert_eq!(audio.capture(&[1000; 160]), 1);
        assert_eq!(audio.queue(&silence), 1);
        assert_eq!(audio.ts.load(Ordering::Relaxed), 640);
        for (i, silent) in [true, false, false, true].into_iter().enumerate() {
            let bytes = receive(&peer).await;
            let h = RtpHeader::parse(&bytes).unwrap();
            assert_eq!(h.sequence, 17 + i as u16);
            assert_eq!(h.timestamp, 160 * i as u32);
            assert_eq!(bytes[12..].iter().all(|&x| x == 0xff), silent);
        }
    }

    #[tokio::test]
    async fn stop_discards_queued_audio_and_closes_the_writer() {
        let (writer, peer) = endpoints().await;
        let running = writer.running.clone();
        let counters = writer.counters.clone();
        let tx = writer.start(17);
        assert!(tx.enqueue(audio(0)));
        running.store(false, Ordering::Relaxed);
        timeout(Duration::from_secs(3), tx.packets.closed())
            .await
            .unwrap();
        assert!(!tx.enqueue(audio(960)));
        assert_eq!(counters.snapshot().packets_sent, 0);
        assert_eq!(
            peer.try_recv(&mut [0; 32]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn stopping_an_idle_writer_releases_the_socket() {
        let (writer, _peer) = endpoints().await;
        let socket = Arc::downgrade(&writer.socket);
        let sender = writer.start(9);
        tokio::task::yield_now().await;
        sender.stop();
        timeout(Duration::from_secs(3), sender.packets.closed())
            .await
            .unwrap();
        assert!(socket.upgrade().is_none());
    }

    #[tokio::test]
    async fn digits_wait_for_space_after_a_full_audio_burst() {
        let (writer, peer) = endpoints().await;
        let sender = writer.start(0);
        for i in 0..BURST {
            assert!(sender.enqueue(audio(i as u32 * 960)));
        }
        let end = super::super::telephone_event_packet(101, 0, 0, 42, 5, 10, false, true, 640);
        assert!(sender.telephone_event(end).await);
        for i in 0..=BURST {
            let h = RtpHeader::parse(&receive(&peer).await).unwrap();
            assert_eq!(h.sequence, i as u16);
            assert_eq!(h.payload_type, if i == BURST { 101 } else { 111 });
        }
    }

    #[tokio::test]
    async fn the_writer_follows_the_learned_media_address() {
        let (writer, first) = endpoints().await;
        let learned = writer.learned.clone();
        let sender = writer.start(9);
        assert!(sender.enqueue(audio(0)));
        assert_eq!(
            RtpHeader::parse(&receive(&first).await).unwrap().sequence,
            9
        );
        let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        *learned.lock().unwrap() = Some(second.local_addr().unwrap());
        assert!(sender.enqueue(audio(960)));
        assert_eq!(
            RtpHeader::parse(&receive(&second).await).unwrap().sequence,
            10
        );
    }

    #[cfg(feature = "srtp")]
    #[tokio::test]
    async fn audio_and_telephone_events_share_protection_through_wrap() {
        let (mut writer, peer) = endpoints().await;
        let (tx, key) = crate::srtp::SrtpContext::generate().unwrap();
        let mut rx = crate::srtp::SrtpContext::from_base64(&key).unwrap();
        writer.srtp = Some(Arc::new(Mutex::new(tx)));
        let mic = writer.start(u16::MAX - 1);
        let digits = mic.clone();
        assert!(mic.enqueue(audio(0)));
        assert!(
            digits
                .telephone_event(super::super::telephone_event_packet(
                    101, 0, 160, 42, 5, 10, true, false, 160,
                ))
                .await
        );
        assert!(mic.enqueue(audio(960)));
        for (seq, pt, ts) in [(65534, 111, 0), (65535, 101, 160), (0, 111, 960)] {
            let encrypted = receive(&peer).await;
            let plain = rx.unprotect_rtp(&encrypted).unwrap();
            let h = RtpHeader::parse(&plain).unwrap();
            assert_eq!((h.sequence, h.payload_type, h.timestamp), (seq, pt, ts));
        }
    }
}
