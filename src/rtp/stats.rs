//! RTP/RTCP statistics tracking.
//!
//! Implements RFC 3550 extended sequence number tracking with proper
//! rollover handling for 16-bit sequence numbers.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::quality::{RxQuality, RxQualitySnapshot};

/// What became of everything the RTP socket received.
///
/// `packets_received` in [`RtpStats`] counts only packets that made it
/// through SRTP. These say why the rest did not, and whether the audio that
/// did decode carried any sound, so a call with no far-end audio shows which
/// step lost it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RxDiagnostics {
    /// Every datagram read from the RTP socket, before SRTP.
    pub datagrams: u64,
    /// Dropped: did not authenticate (wrong key or suite, or not SRTP).
    pub srtp_auth_failures: u64,
    /// Dropped: authenticated but already received or too old.
    pub srtp_replays: u64,
    /// Not the negotiated audio payload type: DTMF, comfort noise, or audio
    /// on a payload type this session does not expect.
    pub other_payload_type: u64,
    /// The payload type of the last such packet.
    pub last_other_payload_type: Option<u8>,
    /// Audio packets the decoder turned into samples.
    pub decoded_frames: u64,
    /// Of those, frames that were digital silence: the far end is sending
    /// packets, but no sound in them.
    pub silent_frames: u64,
    /// Audio packets the decoder could not decode.
    pub decode_failures: u64,
    /// Where the last datagram came from.
    pub last_source: Option<SocketAddr>,
}

/// How the sending side is keeping up: whether this machine runs the media
/// threads on time and gets every microphone sample.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TxHealth {
    /// 20 ms send slots whose timer thread woke 10 ms or more after the slot
    /// was due: the machine could not schedule the thread on time (it is
    /// busy or throttled), not the network. Counted on the fixed 20 ms grid
    /// the keepalive sender runs on, muted or not.
    pub late_sends: u64,
    /// 20 ms frames of microphone audio the capture device skipped: its
    /// timestamps jumped ahead of the samples it had delivered, so the
    /// audio thread did not read the device in time (an overrun).
    pub mic_gaps: u64,
}

/// What the far end last reported about our stream in an RTCP report block,
/// and the round trip worked out from it.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteReport {
    /// Loss of our packets since its previous report, in percent.
    pub fraction_lost_percent: f64,
    /// Our packets lost over the whole call, as it counts them.
    pub cumulative_lost: i64,
    /// Interarrival jitter of our packets, in milliseconds.
    pub jitter_ms: f64,
    /// Round-trip time, when the block echoed one of our SRs.
    pub rtt_ms: Option<f64>,
    /// How long ago the report arrived.
    pub age_ms: u64,
}

#[derive(Debug, Clone)]
struct StoredReport {
    report: RemoteReport,
    at: Instant,
}

/// Whether the `n`th occurrence of a failure is worth a log line: the first,
/// the 50th, and every 500th. A peer on the wrong key fails every packet.
#[cfg(any(feature = "device", test))]
pub(crate) fn log_milestone(n: u64) -> bool {
    n == 1 || n == 50 || (n > 0 && n.is_multiple_of(500))
}

/// RTP/RTCP statistics snapshot.
#[derive(Debug, Clone, Default)]
pub struct RtpStats {
    /// Total RTP packets sent.
    pub packets_sent: u64,
    /// Total RTP packets received.
    pub packets_received: u64,
    /// Total payload bytes sent.
    pub bytes_sent: u64,
    /// Total payload bytes received.
    pub bytes_received: u64,
    /// Estimated packets lost.
    pub packets_lost: u64,
    /// Interarrival jitter in milliseconds.
    pub jitter_ms: f64,
    /// Codec name.
    pub codec_name: String,
    /// Extended highest sequence number (includes rollover cycles).
    pub extended_highest_seq: u32,
    /// Number of sequence number rollovers.
    pub seq_cycles: u16,
    /// What became of everything received.
    pub rx: RxDiagnostics,
    /// Loss (with stream restarts not counted as loss), recent loss, jitter
    /// and the time since the last packet, measured per packet.
    pub quality: RxQualitySnapshot,
    /// How the sending side is keeping up.
    pub tx: TxHealth,
    /// The far end's last RTCP report on our stream; `None` until one comes.
    pub remote: Option<RemoteReport>,
}

/// Thread-safe counters for tracking RTP statistics.
#[derive(Clone)]
pub struct RtpCounters {
    /// Packets sent.
    pub packets_sent: Arc<AtomicU64>,
    /// Packets received.
    pub packets_received: Arc<AtomicU64>,
    /// Bytes sent.
    pub bytes_sent: Arc<AtomicU64>,
    /// Bytes received.
    pub bytes_received: Arc<AtomicU64>,
    /// Packets lost.
    pub packets_lost: Arc<AtomicU64>,
    /// Jitter in microseconds.
    pub jitter_us: Arc<AtomicU64>,
    /// Codec name.
    pub codec_name: String,
    /// Extended highest sequence number (upper 16 bits = cycles, lower 16 = seq).
    pub highest_seq: Arc<AtomicU32>,
    /// Expected packets based on sequence numbers.
    pub expected_packets: Arc<AtomicU64>,
    /// Whether we've received the first packet (to initialize tracking).
    initialized: Arc<AtomicBool>,
    /// Base (first) sequence number received.
    base_seq: Arc<AtomicU32>,
    rx_datagrams: Arc<AtomicU64>,
    rx_srtp_auth_failures: Arc<AtomicU64>,
    rx_srtp_replays: Arc<AtomicU64>,
    rx_other_payload_type: Arc<AtomicU64>,
    /// The last other payload type plus one; zero for none.
    rx_last_other_payload_type: Arc<AtomicU32>,
    rx_decoded_frames: Arc<AtomicU64>,
    rx_silent_frames: Arc<AtomicU64>,
    rx_decode_failures: Arc<AtomicU64>,
    rx_last_source: Arc<Mutex<Option<SocketAddr>>>,
    rx_quality: Arc<Mutex<RxQuality>>,
    late_sends: Arc<AtomicU64>,
    mic_gaps: Arc<AtomicU64>,
    remote_report: Arc<Mutex<Option<StoredReport>>>,
}

impl RtpCounters {
    /// Create a new set of counters.
    pub fn new(codec_name: &str) -> Self {
        Self {
            packets_sent: Arc::new(AtomicU64::new(0)),
            packets_received: Arc::new(AtomicU64::new(0)),
            bytes_sent: Arc::new(AtomicU64::new(0)),
            bytes_received: Arc::new(AtomicU64::new(0)),
            packets_lost: Arc::new(AtomicU64::new(0)),
            jitter_us: Arc::new(AtomicU64::new(0)),
            codec_name: codec_name.to_string(),
            highest_seq: Arc::new(AtomicU32::new(0)),
            expected_packets: Arc::new(AtomicU64::new(0)),
            initialized: Arc::new(AtomicBool::new(false)),
            base_seq: Arc::new(AtomicU32::new(0)),
            rx_datagrams: Arc::new(AtomicU64::new(0)),
            rx_srtp_auth_failures: Arc::new(AtomicU64::new(0)),
            rx_srtp_replays: Arc::new(AtomicU64::new(0)),
            rx_other_payload_type: Arc::new(AtomicU64::new(0)),
            rx_last_other_payload_type: Arc::new(AtomicU32::new(0)),
            rx_decoded_frames: Arc::new(AtomicU64::new(0)),
            rx_silent_frames: Arc::new(AtomicU64::new(0)),
            rx_decode_failures: Arc::new(AtomicU64::new(0)),
            rx_last_source: Arc::new(Mutex::new(None)),
            rx_quality: Arc::new(Mutex::new(RxQuality::new(Instant::now()))),
            late_sends: Arc::new(AtomicU64::new(0)),
            mic_gaps: Arc::new(AtomicU64::new(0)),
            remote_report: Arc::new(Mutex::new(None)),
        }
    }

    /// A packet that got through SRTP, for the per-packet quality figures:
    /// see [`RxQuality::on_packet`].
    pub fn record_quality(
        &self,
        ssrc: u32,
        seq: u16,
        timestamp: u32,
        clock_rate: u32,
        audio: bool,
    ) {
        if let Ok(mut q) = self.rx_quality.lock() {
            q.on_packet(ssrc, seq, timestamp, clock_rate, audio, Instant::now());
        }
    }

    /// A 20 ms send slot whose thread woke late.
    pub fn record_late_send(&self) {
        self.late_sends.fetch_add(1, Ordering::Relaxed);
    }

    /// `frames` 20 ms frames of microphone audio the device skipped.
    pub fn record_mic_gaps(&self, frames: u64) {
        self.mic_gaps.fetch_add(frames, Ordering::Relaxed);
    }

    /// The far end's latest report on our stream.
    pub fn record_remote_report(&self, report: RemoteReport) {
        if let Ok(mut r) = self.remote_report.lock() {
            *r = Some(StoredReport {
                report,
                at: Instant::now(),
            });
        }
    }

    /// Sample the peer's feedback without waiting on the RTCP thread.
    /// Retain the previous setting on contention. After three missing
    /// report intervals, restore the conservative startup estimate.
    #[cfg(feature = "device")]
    pub(crate) fn opus_loss_hint(&self) -> Option<u8> {
        let guard = self.remote_report.try_lock().ok()?;
        Some(
            guard
                .as_ref()
                .filter(|r| r.at.elapsed().as_secs() < 15)
                .map_or(10, |r| {
                    r.report.fraction_lost_percent.ceil().clamp(0., 30.) as u8
                }),
        )
    }

    /// The sending side's counters.
    pub fn tx_health(&self) -> TxHealth {
        TxHealth {
            late_sends: self.late_sends.load(Ordering::Relaxed),
            mic_gaps: self.mic_gaps.load(Ordering::Relaxed),
        }
    }

    /// The per-packet receive quality as of now.
    pub fn rx_quality(&self) -> RxQualitySnapshot {
        self.rx_quality
            .lock()
            .map_or_default(|q| q.snapshot(Instant::now()))
    }

    /// The far end's latest report, with its age as of now.
    pub fn remote_report(&self) -> Option<RemoteReport> {
        let stored = self.remote_report.lock().ok()?.clone()?;
        Some(RemoteReport {
            age_ms: stored.at.elapsed().as_millis() as u64,
            ..stored.report
        })
    }

    /// What became of everything received so far.
    pub fn rx_diagnostics(&self) -> RxDiagnostics {
        let last_pt = self.rx_last_other_payload_type.load(Ordering::Relaxed);
        RxDiagnostics {
            datagrams: self.rx_datagrams.load(Ordering::Relaxed),
            srtp_auth_failures: self.rx_srtp_auth_failures.load(Ordering::Relaxed),
            srtp_replays: self.rx_srtp_replays.load(Ordering::Relaxed),
            other_payload_type: self.rx_other_payload_type.load(Ordering::Relaxed),
            last_other_payload_type: last_pt.checked_sub(1).and_then(|pt| u8::try_from(pt).ok()),
            decoded_frames: self.rx_decoded_frames.load(Ordering::Relaxed),
            silent_frames: self.rx_silent_frames.load(Ordering::Relaxed),
            decode_failures: self.rx_decode_failures.load(Ordering::Relaxed),
            last_source: self.rx_last_source.lock().ok().and_then(|s| *s),
        }
    }

    /// A datagram arrived on the RTP socket from `from`, before SRTP.
    pub fn record_datagram(&self, from: SocketAddr) {
        self.rx_datagrams.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.rx_last_source.lock() {
            *last = Some(from);
        }
    }

    /// A datagram failed SRTP authentication. Returns how many have.
    pub fn record_srtp_auth_failure(&self) -> u64 {
        self.rx_srtp_auth_failures.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A datagram was an SRTP replay. Returns how many have been.
    pub fn record_srtp_replay(&self) -> u64 {
        self.rx_srtp_replays.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A packet carried payload type `pt`, not the audio one. Returns how
    /// many have.
    pub fn record_other_payload_type(&self, pt: u8) -> u64 {
        self.rx_last_other_payload_type
            .store(u32::from(pt) + 1, Ordering::Relaxed);
        self.rx_other_payload_type.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// An audio packet decoded to `pcm`.
    pub fn record_decoded(&self, pcm: &[i16]) {
        self.rx_decoded_frames.fetch_add(1, Ordering::Relaxed);
        if pcm.iter().all(|s| *s == 0) {
            self.rx_silent_frames.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// An audio packet did not decode. Returns how many have not.
    pub fn record_decode_failure(&self) -> u64 {
        self.rx_decode_failures.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Take a snapshot of the current statistics.
    pub fn snapshot(&self) -> RtpStats {
        let received = self.packets_received.load(Ordering::Relaxed);
        let expected = self.expected_packets.load(Ordering::Relaxed);
        let lost = expected.saturating_sub(received);
        self.packets_lost.store(lost, Ordering::Relaxed);
        let highest = self.highest_seq.load(Ordering::Relaxed);

        RtpStats {
            packets_sent: self.packets_sent.load(Ordering::Relaxed),
            packets_received: received,
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            packets_lost: lost,
            jitter_ms: self.jitter_us.load(Ordering::Relaxed) as f64 / 1000.0,
            codec_name: self.codec_name.clone(),
            extended_highest_seq: highest,
            seq_cycles: (highest >> 16) as u16,
            rx: self.rx_diagnostics(),
            quality: self.rx_quality(),
            tx: self.tx_health(),
            remote: self.remote_report(),
        }
    }

    /// Record a sent packet.
    pub fn record_sent(&self, bytes: u64) {
        self.packets_sent.fetch_add(1, Ordering::Relaxed);
        self.bytes_sent.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Record a received packet with proper sequence rollover handling.
    ///
    /// This implements RFC 3550 Appendix A.1 extended sequence number algorithm.
    pub fn record_received(&self, bytes: u64, seq: u16) {
        self.packets_received.fetch_add(1, Ordering::Relaxed);
        self.bytes_received.fetch_add(bytes, Ordering::Relaxed);

        if !self.initialized.swap(true, Ordering::Relaxed) {
            // First packet - initialize tracking
            self.base_seq.store(seq as u32, Ordering::Relaxed);
            self.highest_seq.store(seq as u32, Ordering::Relaxed);
            self.expected_packets.store(1, Ordering::Relaxed);
            return;
        }

        let prev_extended = self.highest_seq.load(Ordering::Relaxed);
        let prev_seq = (prev_extended & 0xFFFF) as u16;
        let cycles = prev_extended >> 16;

        // RFC 3550: detect rollover by checking if sequence wrapped
        let new_cycles = if seq < prev_seq && (prev_seq.wrapping_sub(seq)) > 0x8000 {
            // Sequence wrapped forward (65535 -> 0)
            cycles.wrapping_add(1)
        } else if seq > prev_seq && (seq.wrapping_sub(prev_seq)) > 0x8000 {
            // Late/reordered packet from before rollover
            cycles.wrapping_sub(1)
        } else {
            cycles
        };

        let new_extended = (new_cycles << 16) | (seq as u32);

        // Update if this is a higher extended sequence number
        if new_extended > prev_extended || (new_cycles > cycles) {
            self.highest_seq.store(new_extended, Ordering::Relaxed);

            // Update expected packets count
            let base = self.base_seq.load(Ordering::Relaxed);
            let expected = new_extended.wrapping_sub(base).wrapping_add(1) as u64;
            self.expected_packets.store(expected, Ordering::Relaxed);
        }
    }

    /// Update jitter calculation (RFC 3550 algorithm).
    pub fn update_jitter(&self, transit_diff_us: u64) {
        let prev_jitter = self.jitter_us.load(Ordering::Relaxed) as f64;
        let d = transit_diff_us as f64;
        let new_jitter = prev_jitter + (d - prev_jitter) / 16.0;
        self.jitter_us.store(new_jitter as u64, Ordering::Relaxed);
    }

    /// Reset all counters.
    pub fn reset(&self) {
        self.packets_sent.store(0, Ordering::Relaxed);
        self.packets_received.store(0, Ordering::Relaxed);
        self.bytes_sent.store(0, Ordering::Relaxed);
        self.bytes_received.store(0, Ordering::Relaxed);
        self.packets_lost.store(0, Ordering::Relaxed);
        self.jitter_us.store(0, Ordering::Relaxed);
        self.highest_seq.store(0, Ordering::Relaxed);
        self.expected_packets.store(0, Ordering::Relaxed);
        self.initialized.store(false, Ordering::Relaxed);
        self.base_seq.store(0, Ordering::Relaxed);
        for counter in [
            &self.rx_datagrams,
            &self.rx_srtp_auth_failures,
            &self.rx_srtp_replays,
            &self.rx_other_payload_type,
            &self.rx_decoded_frames,
            &self.rx_silent_frames,
            &self.rx_decode_failures,
        ] {
            counter.store(0, Ordering::Relaxed);
        }
        self.rx_last_other_payload_type.store(0, Ordering::Relaxed);
        if let Ok(mut last) = self.rx_last_source.lock() {
            *last = None;
        }
        if let Ok(mut q) = self.rx_quality.lock() {
            *q = RxQuality::new(Instant::now());
        }
        self.late_sends.store(0, Ordering::Relaxed);
        self.mic_gaps.store(0, Ordering::Relaxed);
        if let Ok(mut r) = self.remote_report.lock() {
            *r = None;
        }
    }

    /// Get the extended highest sequence number (cycles << 16 | seq).
    pub fn extended_highest_seq(&self) -> u32 {
        self.highest_seq.load(Ordering::Relaxed)
    }

    /// Get the number of sequence cycles (rollovers).
    pub fn seq_cycles(&self) -> u16 {
        (self.highest_seq.load(Ordering::Relaxed) >> 16) as u16
    }
}

impl Default for RtpCounters {
    fn default() -> Self {
        Self::new("unknown")
    }
}

impl std::fmt::Debug for RtpCounters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpCounters")
            .field("codec", &self.codec_name)
            .field("sent", &self.packets_sent.load(Ordering::Relaxed))
            .field("received", &self.packets_received.load(Ordering::Relaxed))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "device")]
    #[test]
    fn opus_feedback_is_bounded_nonblocking_and_expires() {
        let c = RtpCounters::new("opus");
        assert_eq!(c.opus_loss_hint(), Some(10));
        for (loss, hint) in [(0., 0), (1.2, 2), (99., 30)] {
            c.record_remote_report(RemoteReport {
                fraction_lost_percent: loss,
                cumulative_lost: 0,
                jitter_ms: 0.,
                rtt_ms: None,
                age_ms: 0,
            });
            assert_eq!(c.opus_loss_hint(), Some(hint));
        }
        let mut guard = c.remote_report.lock().unwrap();
        assert_eq!(c.opus_loss_hint(), None);
        guard.as_mut().unwrap().at -= std::time::Duration::from_secs(16);
        drop(guard);
        assert_eq!(c.opus_loss_hint(), Some(10));
    }

    /// The per-packet quality, the send side's counters and the far end's
    /// report all reach the snapshot, and a reset clears them.
    #[test]
    fn health_figures_reach_the_snapshot() {
        let counters = RtpCounters::new("PCMU");
        for seq in [1u16, 2, 4] {
            counters.record_quality(5, seq, u32::from(seq) * 160, 8000, true);
        }
        counters.record_late_send();
        counters.record_mic_gaps(3);
        counters.record_remote_report(RemoteReport {
            fraction_lost_percent: 1.0,
            cumulative_lost: 2,
            jitter_ms: 3.0,
            rtt_ms: Some(40.0),
            age_ms: 0,
        });
        let s = counters.snapshot();
        assert_eq!((s.quality.packets_expected, s.quality.packets_lost), (4, 1));
        assert!(s.quality.ms_since_last_packet.is_some());
        assert_eq!(
            s.tx,
            TxHealth {
                late_sends: 1,
                mic_gaps: 3
            }
        );
        assert_eq!(s.remote.as_ref().and_then(|r| r.rtt_ms), Some(40.0));

        counters.reset();
        let s = counters.snapshot();
        assert_eq!(s.quality.packets_expected, 0);
        assert_eq!(s.tx, TxHealth::default());
        assert!(s.remote.is_none());
    }

    #[test]
    fn test_counters_basic() {
        let counters = RtpCounters::new("PCMU");

        counters.record_sent(172);
        counters.record_sent(172);
        counters.record_received(172, 1);
        counters.record_received(172, 2);

        let stats = counters.snapshot();
        assert_eq!(stats.packets_sent, 2);
        assert_eq!(stats.packets_received, 2);
        assert_eq!(stats.bytes_sent, 344);
        assert_eq!(stats.bytes_received, 344);
        assert_eq!(stats.codec_name, "PCMU");
    }

    #[test]
    fn test_jitter_calculation() {
        let counters = RtpCounters::new("PCMU");

        // Simulate varying transit times
        counters.update_jitter(1000);
        counters.update_jitter(2000);
        counters.update_jitter(500);

        let stats = counters.snapshot();
        assert!(stats.jitter_ms > 0.0);
    }

    #[test]
    fn test_reset() {
        let counters = RtpCounters::new("PCMU");

        counters.record_sent(100);
        counters.record_received(100, 1);
        counters.reset();

        let stats = counters.snapshot();
        assert_eq!(stats.packets_sent, 0);
        assert_eq!(stats.packets_received, 0);
    }

    #[test]
    fn test_sequence_rollover_forward() {
        let counters = RtpCounters::new("PCMU");

        // Start near the rollover point
        counters.record_received(100, 65534);
        assert_eq!(counters.seq_cycles(), 0);
        assert_eq!(counters.extended_highest_seq(), 65534);

        counters.record_received(100, 65535);
        assert_eq!(counters.seq_cycles(), 0);
        assert_eq!(counters.extended_highest_seq(), 65535);

        // Rollover: 65535 -> 0
        counters.record_received(100, 0);
        assert_eq!(counters.seq_cycles(), 1);
        assert_eq!(counters.extended_highest_seq(), 1 << 16); // cycle 1, seq 0

        counters.record_received(100, 1);
        assert_eq!(counters.seq_cycles(), 1);
        assert_eq!(counters.extended_highest_seq(), (1 << 16) | 1);

        // Continue normally in cycle 1
        counters.record_received(100, 2);
        counters.record_received(100, 3);
        assert_eq!(counters.seq_cycles(), 1);
        assert_eq!(counters.extended_highest_seq(), (1 << 16) | 3);
    }

    #[test]
    fn test_second_rollover_sequential() {
        let counters = RtpCounters::new("PCMU");

        // Start in cycle 0 near rollover
        counters.record_received(100, 65534);
        counters.record_received(100, 65535);
        counters.record_received(100, 0); // -> cycle 1
        assert_eq!(counters.seq_cycles(), 1);

        // Progress sequentially through cycle 1
        // (In real RTP, packets arrive sequentially)
        for seq in 1u16..=65535 {
            counters.record_received(100, seq);
        }
        // Now rollover again
        counters.record_received(100, 0); // -> cycle 2
        assert_eq!(counters.seq_cycles(), 2);
        assert_eq!(counters.extended_highest_seq(), 2 << 16); // cycle 2, seq 0
    }

    #[test]
    fn test_small_gap_near_rollover() {
        let counters = RtpCounters::new("PCMU");

        // Test small gaps (realistic packet loss) near rollover
        counters.record_received(100, 65530);
        counters.record_received(100, 65531);
        // Skip 65532 (lost)
        counters.record_received(100, 65533);
        counters.record_received(100, 65534);
        counters.record_received(100, 65535);
        // Rollover
        counters.record_received(100, 0);
        assert_eq!(counters.seq_cycles(), 1);
        // Skip 1 (lost)
        counters.record_received(100, 2);
        counters.record_received(100, 3);

        assert_eq!(counters.seq_cycles(), 1);
        assert_eq!(counters.extended_highest_seq(), (1 << 16) | 3);
    }

    #[test]
    fn test_sequence_reorder_near_rollover() {
        let counters = RtpCounters::new("PCMU");

        // Receive packet 65534
        counters.record_received(100, 65534);
        assert_eq!(counters.seq_cycles(), 0);

        // Receive packet 0 (rollover)
        counters.record_received(100, 0);
        assert_eq!(counters.seq_cycles(), 1);

        // Late arrival of 65535 from before rollover
        // Should not increment cycles further
        counters.record_received(100, 65535);
        assert_eq!(counters.seq_cycles(), 1);

        // Continue normally
        counters.record_received(100, 1);
        counters.record_received(100, 2);
        assert_eq!(counters.extended_highest_seq(), (1 << 16) | 2);
    }

    #[test]
    fn test_expected_packets_with_rollover() {
        let counters = RtpCounters::new("PCMU");

        // Start at 65530
        counters.record_received(100, 65530);

        // Go to 5 (across rollover)
        for seq in 65531..=65535 {
            counters.record_received(100, seq);
        }
        for seq in 0..=5 {
            counters.record_received(100, seq);
        }

        let stats = counters.snapshot();
        // Expected: 65530 to 65535 (6) + 0 to 5 (6) = 12 packets
        // But we also count from base_seq to highest, so:
        // base = 65530, highest = (1 << 16) | 5 = 65541
        // expected = 65541 - 65530 + 1 = 12
        assert_eq!(stats.packets_received, 12);
        assert_eq!(stats.extended_highest_seq, (1 << 16) | 5);
    }

    #[test]
    fn test_multiple_rollovers() {
        let counters = RtpCounters::new("PCMU");

        counters.record_received(100, 0);

        // Simulate 3 full cycles
        for cycle in 0..3 {
            for seq in 1..=65535u16 {
                counters.record_received(100, seq);
            }
            counters.record_received(100, 0);
            assert_eq!(
                counters.seq_cycles(),
                cycle + 1,
                "After cycle {}, expected {} cycles",
                cycle,
                cycle + 1
            );
        }

        assert_eq!(counters.seq_cycles(), 3);
    }

    #[test]
    fn test_packet_loss_calculation() {
        let counters = RtpCounters::new("PCMU");

        // Receive packets 0, 1, 2, 5, 6 (missing 3, 4)
        counters.record_received(100, 0);
        counters.record_received(100, 1);
        counters.record_received(100, 2);
        counters.record_received(100, 5);
        counters.record_received(100, 6);

        let stats = counters.snapshot();
        assert_eq!(stats.packets_received, 5);
        // Expected: 0 to 6 = 7 packets
        // Lost: 7 - 5 = 2
        assert_eq!(stats.packets_lost, 2);
    }

    /// What happened to everything that arrived, so a call with no far-end
    /// audio says why: nothing came, it did not authenticate, it was on
    /// another payload type, it did not decode, or it decoded to silence.
    #[test]
    fn rx_diagnostics_count_every_way_a_datagram_can_end() {
        let counters = RtpCounters::new("opus");
        let relay: std::net::SocketAddr = "203.0.113.5:10004".parse().unwrap();
        for _ in 0..3 {
            counters.record_datagram(relay);
        }
        counters.record_srtp_auth_failure();
        counters.record_srtp_replay();
        counters.record_other_payload_type(96);
        counters.record_decoded(&[0; 960]);
        counters.record_decoded(&[0, 12, -40]);
        counters.record_decode_failure();

        let rx = counters.snapshot().rx;
        assert_eq!(
            rx,
            RxDiagnostics {
                datagrams: 3,
                srtp_auth_failures: 1,
                srtp_replays: 1,
                other_payload_type: 1,
                last_other_payload_type: Some(96),
                decoded_frames: 2,
                silent_frames: 1,
                decode_failures: 1,
                last_source: Some(relay),
            }
        );
    }

    /// The first failure, and then only now and again, is worth a log line:
    /// a peer on the wrong key fails every packet, 50 a second.
    #[test]
    fn failures_are_logged_first_and_then_sparingly() {
        let logged: Vec<u64> = (1..=2_000).filter(|n| log_milestone(*n)).collect();
        assert_eq!(logged, vec![1, 50, 500, 1000, 1500, 2000]);
    }
}
