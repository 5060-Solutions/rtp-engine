//! Read-only audio taps: a copy of a session's PCM, for live captions and
//! other listeners that must never slow the call down.
//!
//! A session has two taps, one per [`AudioTapSource`]:
//!
//! - [`AudioTapSource::Remote`] is the far end's audio as decoded, after the
//!   jitter buffer: one frame per 20 ms playout tick, including concealed and
//!   silent frames, as the speaker plays them. A tick with nothing to decode
//!   (the sender paused and the codec has no comfort noise) yields a frame of
//!   zeros, so a listener's clock keeps time through pauses.
//! - [`AudioTapSource::Microphone`] is the local audio after echo
//!   cancellation, noise suppression and resampling to the codec rate, as
//!   the far end hears it. Frames are not produced while the microphone is
//!   muted.
//!
//! Frames are `i16` mono at the codec's PCM rate (8 kHz for G.711 and G.729,
//! 16 kHz for G.722, 48 kHz for Opus), and every frame carries its rate. A consumer that wants
//! another rate, such as 16 kHz for Whisper, resamples it on its own side.
//!
//! The audio threads never block on a listener. A frame goes into a bounded
//! queue with a non-blocking send; when the queue is full, the frame is
//! dropped and counted. Each frame carries an index that counts every frame
//! produced for its source, so a listener can see exactly where a gap is.
//!
//! With no subscriber, publishing costs one atomic load and nothing else: no
//! copy, no lock and no allocation.
//!
//! # Getting 16 kHz for Whisper
//!
//! Each source arrives at the codec's PCM rate, which is 8 kHz for G.711 and
//! G.729, 16 kHz for G.722 (whose RTP clock is 8 kHz, but whose audio is not)
//! and 48 kHz for Opus; both [`AudioTapSource`]s use the same rate on a
//! given call. [`AudioTapResampler`] converts frames to any target rate, 16 kHz
//! for speech recognition:
//!
//! ```ignore
//! let mut rx = session.subscribe_audio_tap(AudioTapSource::Remote, 64);
//! let mut to_16k = AudioTapResampler::new(16_000);
//! while let Some(frame) = rx.recv().await {
//!     let pcm16k: Vec<i16> = to_16k.process(&frame);
//!     // feed pcm16k to the recognizer
//! }
//! ```
//!
//! Use one resampler per source: it carries filter state from frame to frame.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use crate::resample::{StreamResampler, f32_to_i16, i16_to_f32};
use tokio::sync::mpsc::{self, error::TryRecvError, error::TrySendError};

/// Which of a session's two audio streams to tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTapSource {
    /// The remote party's audio, decoded after the jitter buffer.
    Remote,
    /// The local microphone, after processing and resampling to the codec rate.
    Microphone,
}

/// 20 ms of PCM from one side of a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTapFrame {
    /// Counts every frame produced for this source while a listener was
    /// subscribed, delivered or not; it continues across a resubscription. A
    /// jump in the index is a frame the listener missed.
    pub index: u64,
    /// The sample rate of [`samples`](Self::samples) in Hz.
    pub sample_rate: u32,
    /// Mono samples, one packet's worth at `sample_rate`.
    pub samples: Vec<i16>,
}

/// The listener's end of a tap subscription.
///
/// Dropping it ends the subscription. The session notices on its next frame
/// and stops producing copies for this source.
#[derive(Debug)]
pub struct AudioTapReceiver {
    rx: mpsc::Receiver<AudioTapFrame>,
    dropped: Arc<AtomicU64>,
}

impl AudioTapReceiver {
    /// Wait for the next frame. Returns `None` once the subscription has
    /// ended, either by unsubscribing or because the session stopped.
    pub async fn recv(&mut self) -> Option<AudioTapFrame> {
        self.rx.recv().await
    }

    /// Take the next frame if one is already queued, without waiting.
    ///
    /// # Errors
    /// [`TryRecvError::Empty`] when nothing is queued yet, and
    /// [`TryRecvError::Disconnected`] once the subscription has ended.
    pub fn try_recv(&mut self) -> Result<AudioTapFrame, TryRecvError> {
        self.rx.try_recv()
    }

    /// Frames this source has dropped instead of delivering, since the
    /// session started. Counts drops for every subscriber of the source,
    /// not only this one.
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Converts tap frames to one fixed sample rate, such as 16 kHz for speech
/// recognition.
///
/// Keep one per source: it holds filter state across frames, so the output
/// is continuous. It rebuilds itself if a frame arrives at a different rate
/// than the last one. Frames already at the target rate pass through unchanged.
#[derive(Debug)]
pub struct AudioTapResampler {
    target_rate: u32,
    /// The converter for the current input rate, and the rate it was built for.
    /// Created on the first frame, since the rate is only known from frames.
    inner: Option<(u32, StreamResampler)>,
}

impl AudioTapResampler {
    /// A resampler producing audio at `target_rate` Hz.
    #[must_use]
    pub fn new(target_rate: u32) -> Self {
        Self {
            target_rate,
            inner: None,
        }
    }

    /// Resample one frame. The output is mono `i16` at the target rate. It can
    /// be a sample shorter or longer than an exact ratio suggests, and the
    /// rest follows on the next call.
    pub fn process(&mut self, frame: &AudioTapFrame) -> Vec<i16> {
        if frame.sample_rate == self.target_rate {
            self.inner = None;
            return frame.samples.clone();
        }
        let rebuild = self
            .inner
            .as_ref()
            .is_none_or(|(rate, _)| *rate != frame.sample_rate);
        if rebuild {
            let chunk = frame.samples.len().max(1);
            self.inner = Some((
                frame.sample_rate,
                StreamResampler::new(frame.sample_rate, self.target_rate, chunk),
            ));
        }
        match self.inner.as_mut() {
            Some((_, resampler)) => f32_to_i16(&resampler.process(&i16_to_f32(&frame.samples))),
            None => Vec::new(),
        }
    }
}

/// Runs an audio thread's body and closes `tap` when it returns, errors or
/// panics, so a listener's `recv` ends instead of waiting on a thread that is
/// gone.
pub(crate) fn run_closing_tap(tap: &Arc<AudioTap>, body: impl FnOnce()) {
    struct CloseOnDrop<'a>(&'a AudioTap);
    impl Drop for CloseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _guard = CloseOnDrop(tap);
    body();
}

/// One tap, shared by a session's audio thread (which publishes) and its
/// control side (which subscribes and unsubscribes).
#[derive(Debug)]
pub(crate) struct AudioTap {
    /// Set once the audio thread feeding this tap has ended. A later
    /// subscriber gets a stream that is already over. Guarded by `slot`.
    closed: AtomicBool,
    /// Set while a subscriber exists. The publisher reads it first and does
    /// nothing else when it is clear.
    active: AtomicBool,
    /// The subscriber's queue. The publisher only ever `try_lock`s it, so the
    /// control side can hold it for a moment without stalling the audio thread
    /// (a frame that loses that race is counted as dropped).
    slot: Mutex<Option<mpsc::Sender<AudioTapFrame>>>,
    /// Frames produced while a subscriber existed. Doubles as the index.
    produced: AtomicU64,
    /// Frames not delivered, shared with every receiver of this source.
    dropped: Arc<AtomicU64>,
}

impl AudioTap {
    pub(crate) fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            active: AtomicBool::new(false),
            slot: Mutex::new(None),
            produced: AtomicU64::new(0),
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Start delivering frames to a new subscriber, replacing any earlier one.
    /// The queue holds `capacity` frames (at least one), each 20 ms of audio.
    pub(crate) fn subscribe(&self, capacity: usize) -> AudioTapReceiver {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::Acquire) {
            // Nothing will ever be published: `tx` drops here and the
            // receiver reports the end of the stream at once.
            drop(tx);
        } else {
            *slot = Some(tx);
            self.active.store(true, Ordering::Release);
        }
        AudioTapReceiver {
            rx,
            dropped: Arc::clone(&self.dropped),
        }
    }

    /// Stop delivering. The receiver drains what is already queued, then
    /// reports the end of the stream.
    pub(crate) fn unsubscribe(&self) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
        self.active.store(false, Ordering::Release);
    }

    /// End the tap for good: the audio thread feeding it has stopped. The
    /// current listener's stream ends and any later subscription is already
    /// over.
    pub(crate) fn close(&self) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.closed.store(true, Ordering::Release);
        *slot = None;
        self.active.store(false, Ordering::Release);
    }

    /// Publish a frame of silence, `len` samples long. Allocates only when a
    /// subscriber exists.
    pub(crate) fn publish_silence(&self, sample_rate: u32, len: usize) {
        self.publish_with(sample_rate, || vec![0; len]);
    }

    /// Publish one packet's worth of samples. Copies them only if a subscriber
    /// exists.
    pub(crate) fn publish(&self, sample_rate: u32, samples: &[i16]) {
        self.publish_with(sample_rate, || samples.to_vec());
    }

    /// Publish a frame built by `make`, which runs only when a subscriber
    /// exists. Never blocks: a full queue, or a subscriber lock that is busy,
    /// drops the frame and counts it.
    pub(crate) fn publish_with(&self, sample_rate: u32, make: impl FnOnce() -> Vec<i16>) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let samples = make();
        let mut slot = match self.slot.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.produced.fetch_add(1, Ordering::Relaxed);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let Some(tx) = slot.as_ref() else {
            return;
        };
        let index = self.produced.fetch_add(1, Ordering::Relaxed);
        let frame = AudioTapFrame {
            index,
            sample_rate,
            samples,
        };
        match tx.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Closed(_)) => {
                // The listener dropped its receiver without unsubscribing.
                // Stop producing copies for it.
                self.dropped.fetch_add(1, Ordering::Relaxed);
                *slot = None;
                self.active.store(false, Ordering::Release);
            }
        }
    }

    /// Frames produced for subscribers so far.
    #[cfg(test)]
    pub(crate) fn produced(&self) -> u64 {
        self.produced.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    fn frame_of(value: i16, len: usize) -> Vec<i16> {
        vec![value; len]
    }

    #[tokio::test]
    async fn frames_arrive_in_order_with_their_format() {
        let tap = AudioTap::new();
        let mut rx = tap.subscribe(8);
        tap.publish(16_000, &frame_of(1, 320));
        tap.publish(16_000, &frame_of(2, 320));
        tap.publish(16_000, &frame_of(3, 320));

        for expected in 1..=3_i16 {
            let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("recv timed out")
                .expect("a frame");
            assert_eq!(frame.sample_rate, 16_000);
            assert_eq!(frame.samples, frame_of(expected, 320));
            assert_eq!(frame.index, u64::try_from(expected - 1).unwrap());
        }
        assert_eq!(rx.dropped_frames(), 0);
    }

    #[test]
    fn a_slow_listener_drops_frames_instead_of_blocking_the_publisher() {
        let tap = AudioTap::new();
        let mut rx = tap.subscribe(2);
        // Ten frames with nobody reading: the publisher must return every time,
        // and the two that fit in the queue are the first two.
        for i in 0..10_i16 {
            tap.publish(8_000, &frame_of(i, 160));
        }

        assert_eq!(rx.dropped_frames(), 8);
        let first = rx.try_recv().expect("first queued frame");
        let second = rx.try_recv().expect("second queued frame");
        assert_eq!((first.index, first.samples[0]), (0, 0));
        assert_eq!((second.index, second.samples[0]), (1, 1));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn the_index_shows_where_frames_were_dropped() {
        let tap = AudioTap::new();
        let mut rx = tap.subscribe(1);
        tap.publish(8_000, &frame_of(0, 160)); // index 0, queued
        tap.publish(8_000, &frame_of(1, 160)); // index 1, dropped
        tap.publish(8_000, &frame_of(2, 160)); // index 2, dropped
        assert_eq!(rx.try_recv().expect("queued").index, 0);

        tap.publish(8_000, &frame_of(3, 160)); // index 3, queued
        let next = rx.try_recv().expect("queued after the drops");
        assert_eq!(
            next.index, 3,
            "indices 1 and 2 are the gap the listener sees"
        );
        assert_eq!(rx.dropped_frames(), 2);
    }

    #[test]
    fn unsubscribe_stops_delivery_and_ends_the_stream() {
        let tap = AudioTap::new();
        let mut rx = tap.subscribe(8);
        tap.publish(8_000, &frame_of(7, 160));
        tap.unsubscribe();
        tap.publish(8_000, &frame_of(8, 160));

        // The frame queued before unsubscribing is still delivered, then the
        // stream ends. The frame published after it is never seen.
        assert_eq!(rx.try_recv().expect("queued frame").samples[0], 7);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
        assert_eq!(tap.produced(), 1, "nothing is produced once unsubscribed");
    }

    #[test]
    fn subscribing_again_replaces_the_earlier_listener() {
        let tap = AudioTap::new();
        let mut old = tap.subscribe(4);
        let mut new = tap.subscribe(4);
        tap.publish(8_000, &frame_of(5, 160));

        assert!(matches!(old.try_recv(), Err(TryRecvError::Disconnected)));
        assert_eq!(
            new.try_recv().expect("frame for the new listener").samples[0],
            5
        );
    }

    #[test]
    fn a_dropped_receiver_stops_production_on_the_next_frame() {
        let tap = AudioTap::new();
        let rx = tap.subscribe(4);
        drop(rx);
        tap.publish(8_000, &frame_of(1, 160));
        assert_eq!(tap.produced(), 1);

        let calls = Cell::new(0);
        tap.publish_with(8_000, || {
            calls.set(calls.get() + 1);
            frame_of(2, 160)
        });
        assert_eq!(
            calls.get(),
            0,
            "the tap went quiet after the receiver closed"
        );
    }

    #[test]
    fn with_no_subscriber_there_is_no_work() {
        let tap = AudioTap::new();
        let calls = Cell::new(0);
        for _ in 0..100 {
            tap.publish_with(8_000, || {
                calls.set(calls.get() + 1);
                frame_of(0, 160)
            });
        }
        assert_eq!(calls.get(), 0, "no frame is built without a listener");
        assert_eq!(tap.produced(), 0);
    }

    #[test]
    fn a_busy_subscriber_slot_drops_the_frame_instead_of_waiting() {
        let tap = AudioTap::new();
        let mut rx = tap.subscribe(4);
        // The control side holds the slot, as it does while (un)subscribing.
        let held = tap.slot.lock().unwrap();
        let started = std::time::Instant::now();
        tap.publish(8_000, &frame_of(1, 160));
        assert!(started.elapsed() < Duration::from_secs(1), "publish waited");
        drop(held);

        assert_eq!(rx.dropped_frames(), 1);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        tap.publish(8_000, &frame_of(2, 160));
        assert_eq!(rx.try_recv().expect("next frame").index, 1);
    }

    #[test]
    fn a_silent_tick_publishes_a_frame_of_zeros() {
        let tap = AudioTap::new();
        let mut rx = tap.subscribe(4);
        tap.publish_silence(16_000, 320);
        let frame = rx.try_recv().expect("a silent frame");
        assert_eq!(frame.sample_rate, 16_000);
        assert_eq!(frame.samples, frame_of(0, 320));
    }

    #[test]
    fn an_exiting_audio_thread_closes_the_tap() {
        let tap = Arc::new(AudioTap::new());
        let mut rx = tap.subscribe(4);
        let thread_tap = Arc::clone(&tap);
        // The body fails and returns, as a device error would end the thread.
        std::thread::spawn(move || run_closing_tap(&thread_tap, || {}))
            .join()
            .unwrap();
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
        // A listener arriving afterwards gets a stream that is already over.
        let mut late = tap.subscribe(4);
        assert!(matches!(late.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn a_panicking_audio_thread_closes_the_tap() {
        let tap = Arc::new(AudioTap::new());
        let mut rx = tap.subscribe(4);
        let thread_tap = Arc::clone(&tap);
        let result = std::thread::spawn(move || {
            run_closing_tap(&thread_tap, || panic!("device vanished"));
        })
        .join();
        assert!(result.is_err());
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn a_real_publisher_races_subscribe_unsubscribe_drop_and_close() {
        use std::sync::atomic::AtomicBool;
        let tap = Arc::new(AudioTap::new());
        let stop = Arc::new(AtomicBool::new(false));
        let publisher = {
            let (tap, stop) = (Arc::clone(&tap), Arc::clone(&stop));
            std::thread::spawn(move || {
                let pcm = [3_i16; 160];
                while !stop.load(Ordering::Relaxed) {
                    tap.publish(8_000, &pcm);
                    tap.publish_silence(8_000, 160);
                }
            })
        };

        for round in 0..300 {
            let mut rx = tap.subscribe(1 + round % 3);
            let mut last: Option<u64> = None;
            for _ in 0..5 {
                while let Ok(frame) = rx.try_recv() {
                    assert!(last.is_none_or(|l| frame.index > l), "index went back");
                    assert_eq!(frame.samples.len(), 160);
                    last = Some(frame.index);
                }
                std::thread::yield_now();
            }
            match round % 3 {
                0 => tap.unsubscribe(),
                1 => drop(rx),
                _ => {
                    let replacement = tap.subscribe(2);
                    drop(replacement);
                }
            }
        }

        tap.close();
        let mut rx = tap.subscribe(2);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
        stop.store(true, Ordering::Relaxed);
        publisher.join().expect("publisher panicked");
        let produced = tap.produced();
        tap.publish(8_000, &[1; 160]);
        assert_eq!(tap.produced(), produced, "closed tap produces nothing");
    }

    #[tokio::test]
    async fn the_stream_ends_when_the_tap_is_closed_under_a_waiting_listener() {
        let tap = Arc::new(AudioTap::new());
        let mut rx = tap.subscribe(4);
        let closer = Arc::clone(&tap);
        let waiting = tokio::spawn(async move { rx.recv().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        closer.unsubscribe();
        let ended = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("recv never returned")
            .expect("task panicked");
        assert!(ended.is_none());
    }

    fn sine_frame(rate: u32, index: u64) -> AudioTapFrame {
        let len = (rate / 50) as usize;
        let start = index as usize * len;
        let samples = (0..len)
            .map(|i| {
                let t = (start + i) as f32 / rate as f32;
                (f32::sin(2.0 * std::f32::consts::PI * 440.0 * t) * 8000.0) as i16
            })
            .collect();
        AudioTapFrame {
            index,
            sample_rate: rate,
            samples,
        }
    }

    #[test]
    fn the_resampler_brings_each_codec_rate_to_16_khz() {
        for rate in [8_000_u32, 48_000] {
            let mut resampler = AudioTapResampler::new(16_000);
            let mut total = 0;
            for index in 0..50 {
                total += resampler.process(&sine_frame(rate, index)).len();
            }
            // One second of input is about one second at 16 kHz; allow the
            // filter's priming delay.
            assert!(
                (15_000..=16_100).contains(&total),
                "{rate} Hz gave {total} samples for 1 s"
            );
        }
    }

    #[test]
    fn the_resampler_keeps_the_tone_when_converting() {
        let mut resampler = AudioTapResampler::new(16_000);
        let mut out = Vec::new();
        for index in 0..50 {
            out.extend(resampler.process(&sine_frame(48_000, index)));
        }
        assert!(out.len() > 14_000, "got {} samples", out.len());
        let peak = out
            .iter()
            .skip(1600)
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        assert!((6_000..=10_000).contains(&peak), "peak {peak}");
    }

    #[test]
    fn the_resampler_passes_frames_at_the_target_rate_through() {
        let mut resampler = AudioTapResampler::new(16_000);
        let frame = sine_frame(16_000, 0);
        assert_eq!(resampler.process(&frame), frame.samples);
    }

    #[test]
    fn the_resampler_follows_a_change_of_input_rate() {
        let mut resampler = AudioTapResampler::new(16_000);
        for index in 0..5 {
            resampler.process(&sine_frame(8_000, index));
        }
        let mut total = 0;
        for index in 0..10 {
            total += resampler.process(&sine_frame(48_000, index)).len();
        }
        assert!((3_000..=3_300).contains(&total), "got {total}");
    }
}
