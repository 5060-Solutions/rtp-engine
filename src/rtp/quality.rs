//! Receive-side call quality: packet loss and interarrival jitter measured
//! per packet from the RTP headers (RFC 3550 A.1, A.3, A.8), with a recent
//! window and the time since the last packet.
//!
//! Unlike the plain counters in [`super::RtpCounters`], a sequence jump that
//! the elapsed time cannot explain (the far end restarting its stream, a
//! relay re-bridging under the same SSRC, a new SSRC) starts a new segment
//! rather than counting thousands of packets as lost.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A jump forward of more than this many sequence numbers, or back by more
/// than [`MAX_MISORDER`], is a restarted stream rather than loss (RFC 3550 A.1).
const MAX_DROPOUT: i32 = 3000;
const MAX_MISORDER: i32 = 100;

/// A gap this long between packets (a hold, a network move) starts the
/// jitter estimate afresh instead of reading the gap as jitter.
const JITTER_RESET_GAP: Duration = Duration::from_secs(2);

/// How far back "recent" loss looks.
const RECENT_WINDOW: Duration = Duration::from_secs(10);

/// The packet interval the engine uses (20 ms frames, every codec).
const FRAME_MS: u64 = 20;

/// What [`RxQuality::snapshot`] reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RxQualitySnapshot {
    /// Packets the sequence numbers say were sent, over the whole call.
    pub packets_expected: u64,
    /// Of those, how many never arrived.
    pub packets_lost: u64,
    /// Packets expected over the last ten seconds or so.
    pub recent_expected: u64,
    /// Of those, how many never arrived.
    pub recent_lost: u64,
    /// RFC 3550 interarrival jitter of the audio packets, in milliseconds.
    pub jitter_ms: f64,
    /// How long ago the last packet arrived; `None` before the first.
    pub ms_since_last_packet: Option<u64>,
    /// How long the session has been receiving.
    pub ms_since_start: u64,
}

impl RxQualitySnapshot {
    /// Loss over the whole call, in percent.
    pub fn loss_percent(&self) -> f64 {
        percent(self.packets_lost, self.packets_expected)
    }

    /// Loss over the recent window, in percent.
    pub fn recent_loss_percent(&self) -> f64 {
        percent(self.recent_lost, self.recent_expected)
    }
}

fn percent(lost: u64, expected: u64) -> f64 {
    if expected == 0 {
        0.0
    } else {
        lost as f64 * 100.0 / expected as f64
    }
}

#[derive(Debug)]
struct Segment {
    ssrc: u32,
    base: i64,
    max: i64,
    received: u64,
}

impl Segment {
    fn expected(&self) -> u64 {
        u64::try_from(self.max - self.base + 1).unwrap_or(0)
    }

    fn lost(&self) -> u64 {
        self.expected().saturating_sub(self.received)
    }
}

/// The receive-side tracker of one media session, fed by its RX loop.
#[derive(Debug)]
pub struct RxQuality {
    started: Instant,
    /// The current stream segment: reset on a new SSRC or a sequence jump,
    /// with its totals carried into `carried_*`.
    segment: Option<Segment>,
    carried_expected: u64,
    carried_lost: u64,
    /// RFC 3550 interarrival jitter, in RTP timestamp units.
    jitter: f64,
    prev_transit: Option<i64>,
    clock_rate: u32,
    last_arrival: Option<Instant>,
    /// (when, expected, lost) once a second, for the recent loss.
    checkpoints: VecDeque<(Instant, u64, u64)>,
}

impl RxQuality {
    /// A tracker that starts counting at `now`.
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            segment: None,
            carried_expected: 0,
            carried_lost: 0,
            jitter: 0.0,
            prev_transit: None,
            clock_rate: 8000,
            last_arrival: None,
            checkpoints: VecDeque::new(),
        }
    }

    /// One packet that authenticated and parsed, on a stream whose RTP clock
    /// is `clock_rate`. `audio` is false for anything but the call's audio
    /// payload type (a telephone-event packet): it counts for loss (same
    /// sequence space) but not for jitter, since its timestamp stays put for
    /// the whole digit.
    pub fn on_packet(
        &mut self,
        ssrc: u32,
        seq: u16,
        timestamp: u32,
        clock_rate: u32,
        audio: bool,
        now: Instant,
    ) {
        let since_last = self
            .last_arrival
            .map(|last| now.saturating_duration_since(last));
        let gap = since_last.is_some_and(|d| d > JITTER_RESET_GAP);
        self.last_arrival = Some(now);
        // The most packets that can have gone missing since the last one
        // arrived: twice what the elapsed time allows, plus some slack for a
        // delayed burst. A bigger forward jump is the far end restarting or
        // switching source under the same SSRC, not loss.
        let plausible_gap = since_last.map_or(0, |d| {
            i32::try_from(d.as_millis() as u64 * 2 / FRAME_MS + 10).unwrap_or(i32::MAX)
        });

        let restart = match &self.segment {
            None => true,
            Some(s) if s.ssrc != ssrc => true,
            Some(s) => {
                let delta = i32::from(seq.wrapping_sub(s.max as u16) as i16);
                !(-MAX_MISORDER..=MAX_DROPOUT).contains(&delta) || delta - 1 > plausible_gap
            }
        };
        if restart {
            self.carry();
            self.segment = Some(Segment {
                ssrc,
                base: i64::from(seq),
                max: i64::from(seq),
                received: 1,
            });
            self.prev_transit = None;
        } else if let Some(s) = self.segment.as_mut() {
            let delta = i64::from(seq.wrapping_sub(s.max as u16) as i16);
            let ext = s.max + delta;
            if ext > s.max {
                s.max = ext;
            } else if ext < s.base {
                s.base = ext;
            }
            s.received += 1;
        }

        if gap || clock_rate != self.clock_rate {
            self.prev_transit = None;
        }
        self.clock_rate = clock_rate.max(1);
        if audio {
            self.update_jitter(timestamp, now);
        }
        self.checkpoint(now);
    }

    fn carry(&mut self) {
        if let Some(s) = self.segment.take() {
            self.carried_expected += s.expected();
            self.carried_lost += s.lost();
        }
    }

    fn update_jitter(&mut self, timestamp: u32, now: Instant) {
        let arrival =
            now.saturating_duration_since(self.started).as_secs_f64() * f64::from(self.clock_rate);
        // Arrival in timestamp units minus the RTP timestamp, kept to 32 bits
        // as RFC 3550 A.8 does, so a timestamp wrap is not a jump.
        let transit = i64::from((arrival as u64 as u32).wrapping_sub(timestamp) as i32);
        if let Some(prev) = self.prev_transit {
            let d = i64::from((transit - prev) as i32).unsigned_abs() as f64;
            self.jitter += (d - self.jitter) / 16.0;
        }
        self.prev_transit = Some(transit);
    }

    fn totals(&self) -> (u64, u64) {
        let (e, l) = self
            .segment
            .as_ref()
            .map_or((0, 0), |s| (s.expected(), s.lost()));
        (self.carried_expected + e, self.carried_lost + l)
    }

    fn checkpoint(&mut self, now: Instant) {
        let due = self
            .checkpoints
            .back()
            .is_none_or(|(at, _, _)| now.saturating_duration_since(*at) >= Duration::from_secs(1));
        if due {
            let (e, l) = self.totals();
            self.checkpoints.push_back((now, e, l));
            while self.checkpoints.len() > 1
                && self
                    .checkpoints
                    .get(1)
                    .is_some_and(|(at, _, _)| now.saturating_duration_since(*at) >= RECENT_WINDOW)
            {
                self.checkpoints.pop_front();
            }
        }
    }

    /// The figures as of `now`.
    pub fn snapshot(&self, now: Instant) -> RxQualitySnapshot {
        let (expected, lost) = self.totals();
        let (recent_expected, recent_lost) = match self.checkpoints.front() {
            Some((at, e, l)) if now.saturating_duration_since(*at) <= RECENT_WINDOW * 2 => {
                (expected.saturating_sub(*e), lost.saturating_sub(*l))
            }
            _ => (0, 0),
        };
        RxQualitySnapshot {
            packets_expected: expected,
            packets_lost: lost,
            recent_expected,
            recent_lost,
            jitter_ms: self.jitter * 1000.0 / f64::from(self.clock_rate),
            ms_since_last_packet: self
                .last_arrival
                .map(|t| now.saturating_duration_since(t).as_millis() as u64),
            ms_since_start: now.saturating_duration_since(self.started).as_millis() as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS20: Duration = Duration::from_millis(20);

    /// `n` packets 20 ms apart from `seq`, PCMU timing, skipping `drop`.
    fn feed(q: &mut RxQuality, t0: Instant, seq: u16, n: u16, drop: &[u16]) -> Instant {
        let mut t = t0;
        for i in 0..n {
            let s = seq.wrapping_add(i);
            if !drop.contains(&i) {
                q.on_packet(7, s, u32::from(s) * 160, 8000, true, t);
            }
            t += MS20;
        }
        t
    }

    #[test]
    fn no_loss_no_jitter_on_a_steady_stream() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let t = feed(&mut q, t0, 100, 500, &[]);
        let s = q.snapshot(t);
        assert_eq!(s.packets_expected, 500);
        assert_eq!(s.packets_lost, 0);
        assert!(s.jitter_ms < 0.5, "{}", s.jitter_ms);
    }

    #[test]
    fn gaps_in_the_sequence_are_loss() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let t = feed(&mut q, t0, 0, 200, &[10, 11, 50, 198]);
        let s = q.snapshot(t);
        assert_eq!(s.packets_expected, 200);
        assert_eq!(s.packets_lost, 4);
        assert!((s.loss_percent() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn loss_is_counted_across_the_sequence_wrap() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let t = feed(&mut q, t0, 65_500, 100, &[40]);
        let s = q.snapshot(t);
        assert_eq!((s.packets_expected, s.packets_lost), (100, 1));
    }

    #[test]
    fn a_reordered_packet_is_not_loss() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        for (i, seq) in [1u16, 2, 4, 3, 5].into_iter().enumerate() {
            q.on_packet(
                7,
                seq,
                u32::from(seq) * 160,
                8000,
                true,
                t0 + MS20 * i as u32,
            );
        }
        let s = q.snapshot(t0 + MS20 * 5);
        assert_eq!((s.packets_expected, s.packets_lost), (5, 0));
    }

    #[test]
    fn a_new_ssrc_starts_a_new_segment_instead_of_a_huge_gap() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let mut t = feed(&mut q, t0, 10, 100, &[5]);
        for i in 0..100u16 {
            q.on_packet(9, 40_000 + i, u32::from(i) * 160, 8000, true, t);
            t += MS20;
        }
        let s = q.snapshot(t);
        assert_eq!((s.packets_expected, s.packets_lost), (200, 1));
    }

    #[test]
    fn a_stray_packet_far_ahead_is_not_loss() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let t = feed(&mut q, t0, 100, 50, &[]);
        q.on_packet(7, 2150, 2150 * 160, 8000, true, t);
        let t = feed(&mut q, t + MS20, 150, 50, &[]);
        assert_eq!(q.snapshot(t).packets_lost, 0);
    }

    /// A relay re-bridges: same SSRC, the sequence jumps by 1500 at once.
    #[test]
    fn a_source_switch_under_the_same_ssrc_is_not_loss() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let t = feed(&mut q, t0, 0, 100, &[]);
        let t = feed(&mut q, t, 1600, 100, &[]);
        let s = q.snapshot(t);
        assert_eq!((s.packets_expected, s.packets_lost), (200, 0));
    }

    /// 1000 packets in a row lost (20 s of nothing), then the stream resumes:
    /// the elapsed time explains the jump, so it is loss.
    #[test]
    fn a_long_outage_is_still_counted_as_loss() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let drop: Vec<u16> = (100..1100).collect();
        let t = feed(&mut q, t0, 0, 1200, &drop);
        let s = q.snapshot(t);
        assert_eq!((s.packets_expected, s.packets_lost), (1200, 1000));
    }

    #[test]
    fn uneven_arrival_is_jitter_on_the_codec_clock() {
        for (clock, step) in [(8000u32, 160u32), (48_000, 960)] {
            let t0 = Instant::now();
            let mut q = RxQuality::new(t0);
            // Every other packet arrives 10 ms late.
            for i in 0..400u16 {
                let late = if i % 2 == 1 {
                    Duration::from_millis(10)
                } else {
                    Duration::ZERO
                };
                q.on_packet(
                    7,
                    i,
                    u32::from(i) * step,
                    clock,
                    true,
                    t0 + MS20 * u32::from(i) + late,
                );
            }
            let s = q.snapshot(t0 + Duration::from_secs(9));
            assert!((s.jitter_ms - 10.0).abs() < 0.5, "{clock}: {}", s.jitter_ms);
        }
    }

    #[test]
    fn telephone_events_count_for_loss_but_not_jitter() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let t = feed(&mut q, t0, 0, 50, &[]);
        for i in 0..5u16 {
            q.on_packet(7, 50 + i, 50 * 160, 8000, false, t + MS20 * u32::from(i));
        }
        let t = feed(&mut q, t + MS20 * 5, 55, 50, &[]);
        let s = q.snapshot(t);
        assert_eq!((s.packets_expected, s.packets_lost), (105, 0));
        assert!(s.jitter_ms < 0.5, "{}", s.jitter_ms);
    }

    #[test]
    fn recent_loss_forgets_an_old_bad_patch() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let bad: Vec<u16> = (0..500).filter(|i| i % 10 == 5).collect();
        let t = feed(&mut q, t0, 0, 500, &bad);
        let t = feed(&mut q, t, 500, 1000, &[]);
        let s = q.snapshot(t);
        assert_eq!(s.packets_lost, 50);
        assert!(s.recent_expected >= 450, "{}", s.recent_expected);
        assert_eq!(s.recent_lost, 0);
    }

    #[test]
    fn recent_loss_sees_a_bad_patch_now() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        let t = feed(&mut q, t0, 0, 1000, &[]);
        let bad: Vec<u16> = (0..500).filter(|i| i % 20 == 0).collect();
        let t = feed(&mut q, t, 1000, 500, &bad);
        let s = q.snapshot(t);
        assert!(
            (s.recent_loss_percent() - 5.0).abs() < 1.0,
            "{}",
            s.recent_loss_percent()
        );
        assert!(s.loss_percent() < 2.0);
    }

    #[test]
    fn time_since_the_last_packet_is_reported() {
        let t0 = Instant::now();
        let mut q = RxQuality::new(t0);
        assert_eq!(q.snapshot(t0).ms_since_last_packet, None);
        let t = feed(&mut q, t0, 0, 10, &[]);
        let s = q.snapshot(t + Duration::from_millis(500));
        assert_eq!(s.ms_since_last_packet, Some(520));
        assert_eq!(s.ms_since_start, 700);
    }
}
