//! Keeping the send side on time, and noticing when the machine cannot.
//!
//! [`FramePacer`] runs a loop on a fixed 20 ms grid and reports how late
//! each wake-up was; [`CaptureContinuity`] spots samples a capture device
//! skipped from the timestamps it gives each callback.

use std::time::Duration;

/// A send slot missed by this much means the machine could not run the send
/// thread on time: it is busy (or throttled), not the network.
///
/// Windows wakes timers on its system tick, 15.6 ms unless a process asks
/// for finer, so an idle Windows machine routinely wakes up to a tick late:
/// there the threshold sits past one tick.
#[cfg(not(windows))]
pub(crate) const LATE_SEND: Duration = Duration::from_millis(10);
#[cfg(windows)]
pub(crate) const LATE_SEND: Duration = Duration::from_millis(25);

/// The packet interval: one frame of audio.
pub(crate) const FRAME: Duration = Duration::from_millis(20);

/// Paces a loop on a fixed grid: slot `n` is due `n` periods after the
/// first, however long the work between waits takes.
///
/// The keepalive sender used to sleep 20 ms and then build and send its
/// packet, so each cycle took 20 ms plus the work and the stream ran slower
/// than its RTP timestamps said: the far end's jitter buffer ran dry.
#[derive(Debug)]
pub(crate) struct FramePacer {
    period: Duration,
    next: tokio::time::Instant,
}

impl FramePacer {
    /// After a stall of this many periods the grid is moved to now rather
    /// than sending a burst to catch up.
    const MAX_LAG_PERIODS: u32 = 5;

    /// A pacer whose first slot is now.
    pub(crate) fn new(period: Duration) -> Self {
        Self {
            period,
            next: tokio::time::Instant::now(),
        }
    }

    /// Sleep until the next slot is due, then schedule the one after it.
    ///
    /// Returns how late the wake-up was: the scheduler's overshoot past a
    /// slot this call actually slept for. When the loop arrives past its
    /// slot by less than a period, it is zero: that lateness was set by the
    /// previous frame's work. Arriving a whole period or more past it means
    /// a slot went by with the thread not running at all, which is counted:
    /// a machine that keeps the thread constantly behind never sleeps, and
    /// would otherwise never show a late wake-up.
    pub(crate) async fn wait(&mut self) -> Duration {
        let due = self.next;
        let entered = tokio::time::Instant::now();
        tokio::time::sleep_until(due).await;
        let late = if entered >= due {
            let behind = entered.saturating_duration_since(due);
            if behind >= self.period {
                behind
            } else {
                Duration::ZERO
            }
        } else {
            tokio::time::Instant::now().saturating_duration_since(due)
        };
        self.next += self.period;
        let now = tokio::time::Instant::now();
        if now > self.next + self.period * Self::MAX_LAG_PERIODS {
            self.next = now + self.period;
        }
        late
    }
}

/// Follows a capture stream's timestamps and counts the audio it skipped.
///
/// Each callback's first sample should have been captured exactly where the
/// previous callback's samples ended. When the device overruns (the audio
/// thread did not read it in time) it drops samples, and the next capture
/// timestamp lands that much later.
#[derive(Debug, Default)]
pub(crate) struct CaptureContinuity {
    next_expected: Option<Duration>,
}

impl CaptureContinuity {
    /// Timestamps can wobble by a few milliseconds from one callback to the
    /// next; a jump smaller than this is not a gap.
    const TOLERANCE: Duration = Duration::from_millis(10);

    /// A jump beyond this is the stream's clock restarting, not a gap.
    const RESTART: Duration = Duration::from_secs(10);

    /// A callback whose first sample was captured at `capture` (on the
    /// stream's own clock) and that carried `len` of audio. Returns the
    /// whole 20 ms frames skipped before it, rounded up.
    pub(crate) fn on_callback(&mut self, capture: Duration, len: Duration) -> u64 {
        let skipped = self
            .next_expected
            .and_then(|expected| capture.checked_sub(expected))
            .filter(|gap| *gap >= Self::TOLERANCE && *gap < Self::RESTART);
        self.next_expected = Some(capture + len);
        skipped.map_or(0, |gap| gap.as_micros().div_ceil(FRAME.as_micros()) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Encode and send take time. Ten virtual seconds must still make 500
    /// frames: the grid does not slip by the work.
    #[tokio::test(start_paused = true)]
    async fn the_grid_holds_whatever_the_work_takes() {
        for work in [ms(0), ms(5), ms(15)] {
            let start = tokio::time::Instant::now();
            let mut pacer = FramePacer::new(FRAME);
            let mut frames = 0u32;
            while tokio::time::Instant::now() - start < Duration::from_secs(10) {
                pacer.wait().await;
                tokio::time::sleep(work).await;
                frames += 1;
            }
            assert!((499..=501).contains(&frames), "{work:?}: {frames}");
        }
    }

    /// The old sleep-then-work loop with 5 ms of work made 400 frames in ten
    /// seconds, not 500: what the grid fixes.
    #[tokio::test(start_paused = true)]
    async fn sleep_then_work_falls_behind() {
        let start = tokio::time::Instant::now();
        let mut frames = 0u32;
        while tokio::time::Instant::now() - start < Duration::from_secs(10) {
            tokio::time::sleep(FRAME).await;
            tokio::time::sleep(ms(5)).await;
            frames += 1;
        }
        assert!(frames <= 400, "{frames}");
    }

    /// A wake-up the system runs after its slot reports how late it was, so
    /// the stats can tell a busy machine from a bad network.
    #[tokio::test(start_paused = true)]
    async fn a_late_wake_up_reports_its_lateness() {
        let mut pacer = FramePacer::new(FRAME);
        assert_eq!(pacer.wait().await, Duration::ZERO);
        // The pacer sleeps for the 20 ms slot, but the thread does not run
        // until 50 ms: at 19 ms the clock jumps 31 ms.
        let stall = tokio::spawn(async {
            tokio::time::sleep(ms(19)).await;
            tokio::time::advance(ms(31)).await;
        });
        let late = pacer.wait().await;
        stall.await.unwrap();
        assert_eq!(late, ms(30));
        assert!(late >= LATE_SEND);
        assert_eq!(pacer.wait().await, Duration::ZERO);
    }

    /// Reaching the slot late because the previous frame's work ran past it
    /// is not a late wake-up.
    #[tokio::test(start_paused = true)]
    async fn arriving_after_the_slot_is_not_a_late_wake_up() {
        let mut pacer = FramePacer::new(FRAME);
        assert_eq!(pacer.wait().await, Duration::ZERO);
        tokio::time::sleep(ms(35)).await;
        assert_eq!(pacer.wait().await, Duration::ZERO);
    }

    /// A thread that misses a whole slot is late, even though it never
    /// slept past one.
    #[tokio::test(start_paused = true)]
    async fn a_missed_slot_is_late() {
        let mut pacer = FramePacer::new(FRAME);
        pacer.wait().await;
        tokio::time::sleep(ms(45)).await;
        assert_eq!(pacer.wait().await, ms(25));
    }

    /// After a long stall the grid moves to now instead of bursting a
    /// second of packets to catch up.
    #[tokio::test(start_paused = true)]
    async fn a_long_stall_does_not_burst() {
        let mut pacer = FramePacer::new(FRAME);
        pacer.wait().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        pacer.wait().await;
        let before = tokio::time::Instant::now();
        pacer.wait().await;
        assert!(tokio::time::Instant::now() - before >= ms(19));
    }

    #[test]
    fn contiguous_callbacks_have_no_gaps() {
        let mut c = CaptureContinuity::default();
        let mut t = ms(1000);
        for len in [ms(10), ms(10), ms(21), ms(5), ms(32)] {
            assert_eq!(c.on_callback(t, len), 0);
            t += len;
        }
        // A few milliseconds of timestamp wobble either way is not a gap.
        assert_eq!(c.on_callback(t + ms(4), ms(10)), 0);
        assert_eq!(c.on_callback(t + ms(11), ms(10)), 0);
    }

    #[test]
    fn skipped_samples_are_counted_in_frames() {
        let mut c = CaptureContinuity::default();
        assert_eq!(c.on_callback(ms(0), ms(10)), 0);
        // 30 ms went missing: two frames, rounded up.
        assert_eq!(c.on_callback(ms(40), ms(10)), 2);
        // 100 ms: five.
        assert_eq!(c.on_callback(ms(150), ms(10)), 5);
    }

    #[test]
    fn a_clock_restart_is_not_a_gap() {
        let mut c = CaptureContinuity::default();
        c.on_callback(ms(0), ms(10));
        assert_eq!(c.on_callback(Duration::from_secs(60), ms(10)), 0);
        assert_eq!(c.on_callback(ms(5), ms(10)), 0);
    }
}
