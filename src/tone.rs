#![cfg_attr(not(feature = "device"), allow(dead_code))]
//! Short tones mixed into a live call.
//!
//! A softphone sometimes has to put a tone into the call itself: the beep a
//! recording consent rule calls for, heard by both parties when recording
//! starts. The tone is added to the outgoing audio after microphone
//! processing and before encoding, so echo cancellation and noise suppression
//! cannot remove it, and to the local playback, so the user hears it too.
//!
//! Mixing is a saturating add of 16-bit PCM, so a loud frame clips at full
//! scale rather than wrapping into noise.
//!
//! # Threading
//!
//! The control side (`ToneInjector::play` and `stop`) renders
//! the waveform once, on the caller's thread, and publishes it as a node at
//! the end of a singly linked list. Each audio path owns a `ToneConsumer`
//! that follows the list to the newest node with one atomic load per frame.
//! A consumer never takes a lock, never waits for the control side and never
//! allocates, so a tone is never dropped from a frame and a session that plays
//! no tone pays one atomic load per frame.
//!
//! A path that is not producing frames (the microphone callback while muted,
//! the keepalive loop while unmuted) calls `ToneConsumer::keep_up` on its own
//! tick, so that it does not hold an old step alive.
//!
//! A tone that is stopped or replaced is faded out over 5 ms from where each
//! path was in it, rather than cut mid-waveform.
//!
//! Each path has its own playback position, so the paths do not take slices
//! of one another's tone. The outgoing path is read by two threads, the
//! microphone callback and the keepalive loop, of which only one produces a
//! given frame (mute decides which). They are clones of one consumer and share
//! its position, so the tone carries on without a gap or a repeat when the
//! microphone is muted or unmuted in the middle of it. The local playout has
//! its own consumer and its own position.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crate::error::{Error, Result};

/// The longest fade at each end of a tone, so it starts and stops without a
/// click. Shorter tones fade over a quarter of their length instead.
const RAMP: Duration = Duration::from_millis(5);

/// A tone to put into a call.
///
/// ```
/// use std::time::Duration;
/// use rtp_engine::tone::ToneSpec;
///
/// // A recording consent beep: 1400 Hz for 200 ms at -15 dBFS, repeated
/// // every 15 seconds for as long as the call is recorded.
/// let beep = ToneSpec::new(1400.0, Duration::from_millis(200), -15.0)
///     .repeating(Duration::from_secs(15));
/// # let _ = beep;
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToneSpec {
    /// Frequency in hertz. Must be above zero and below half the sample rate
    /// of the codec, so 4 kHz for the 8 kHz codecs.
    pub frequency_hz: f32,
    /// How long the tone sounds, from its first sample to its last. Rounded to
    /// whole samples at the codec's rate. Must be at least one sample.
    pub duration: Duration,
    /// Peak level in dBFS, where 0 is full scale. Must be finite and at most
    /// 0. A sine at -15 dBFS peaks at about 5 800 of 32 767.
    pub level_dbfs: f32,
    /// If set, the tone starts again at this interval, from the start of the
    /// previous one, until the tone is stopped. Must be at least `duration`.
    /// Unset, the tone plays once.
    pub repeat_every: Option<Duration>,
}

impl ToneSpec {
    /// A tone that plays once: `frequency_hz` for `duration` at `level_dbfs`.
    #[must_use]
    pub fn new(frequency_hz: f32, duration: Duration, level_dbfs: f32) -> Self {
        Self {
            frequency_hz,
            duration,
            level_dbfs,
            repeat_every: None,
        }
    }

    /// The same tone, started again every `interval` until stopped.
    #[must_use]
    pub fn repeating(mut self, interval: Duration) -> Self {
        self.repeat_every = Some(interval);
        self
    }

    /// Check the spec against the sample rate it will be rendered at.
    fn validate(&self, rate: u32) -> Result<()> {
        if !(self.frequency_hz > 0.0 && self.frequency_hz < rate as f32 / 2.0) {
            return Err(Error::invalid_parameter(format!(
                "tone frequency {} Hz is outside (0, {}) at {rate} Hz",
                self.frequency_hz,
                rate / 2
            )));
        }
        if self.duration.is_zero() || tone_samples(self.duration, rate) == 0 {
            return Err(Error::invalid_parameter(
                "tone duration must be at least one sample",
            ));
        }
        if !(self.level_dbfs.is_finite() && self.level_dbfs <= 0.0) {
            return Err(Error::invalid_parameter(format!(
                "tone level {} dBFS must be finite and at most 0",
                self.level_dbfs
            )));
        }
        if let Some(interval) = self.repeat_every
            && interval < self.duration
        {
            return Err(Error::invalid_parameter(
                "tone repeat interval must be at least the tone duration",
            ));
        }
        Ok(())
    }
}

/// Whole samples in `duration` at `rate`.
fn tone_samples(duration: Duration, rate: u32) -> usize {
    (duration.as_secs_f64() * f64::from(rate)).round() as usize
}

/// Render one cycle of `spec` at `rate`: the tone, then silence out to the
/// repeat interval. Without a repeat the cycle is the tone alone.
fn render_cycle(spec: &ToneSpec, rate: u32) -> Result<Vec<i16>> {
    spec.validate(rate)?;
    let tone_len = tone_samples(spec.duration, rate);
    let cycle_len = spec
        .repeat_every
        .map_or(tone_len, |interval| tone_samples(interval, rate));
    let peak = 10f64.powf(f64::from(spec.level_dbfs) / 20.0) * f64::from(i16::MAX);
    let ramp = tone_samples(RAMP, rate).min(tone_len / 4);
    let step = std::f64::consts::TAU * f64::from(spec.frequency_hz) / f64::from(rate);

    let mut cycle = vec![0i16; cycle_len];
    for (n, out) in cycle.iter_mut().take(tone_len).enumerate() {
        let edge = if ramp == 0 {
            1.0
        } else {
            let from_start = (n as f64 / ramp as f64).min(1.0);
            let from_end = ((tone_len - 1 - n) as f64 / ramp as f64).min(1.0);
            // Raised cosine: 0 at the very first and last sample, 1 once the
            // ramp is complete.
            let fade = from_start.min(from_end);
            0.5 - 0.5 * (std::f64::consts::PI * fade).cos()
        };
        let sample = peak * edge * (step * n as f64).sin();
        *out = sample.round() as i16;
    }
    Ok(cycle)
}

/// A rendered tone: one cycle of samples, and whether it starts over.
#[derive(Debug)]
struct Tone {
    cycle: Vec<i16>,
    repeat: bool,
    /// The rate it was rendered at, which sets how many samples 5 ms is when
    /// it is faded out.
    rate: u32,
}

/// One step of what is playing: a tone, or silence after a stop. Steps form a
/// singly linked list that only grows at the end.
#[derive(Debug)]
struct Node {
    /// Which step this is, counting from the idle first node. Wraps at 2^24,
    /// which is only compared for equality.
    seq: u32,
    tone: Option<Arc<Tone>>,
    /// The tone this step stopped or replaced, if one was playing. A path that
    /// was partway through it fades it out over `RAMP` instead of cutting it.
    fade_from: Option<Arc<Tone>>,
    next: OnceLock<Arc<Node>>,
}

/// Bits of a cursor holding the position; the rest hold the step's `seq`.
const POSITION_BITS: u32 = 40;
const POSITION_MASK: u64 = (1 << POSITION_BITS) - 1;
const SEQ_MASK: u32 = (1 << (64 - POSITION_BITS)) - 1;

fn pack(seq: u32, position: usize) -> u64 {
    (u64::from(seq) << POSITION_BITS) | (position as u64 & POSITION_MASK)
}

/// The `seq` of the step before `seq`.
fn previous(seq: u32) -> u32 {
    seq.wrapping_sub(1) & SEQ_MASK
}

fn unpack(cursor: u64) -> (u32, usize) {
    (
        (cursor >> POSITION_BITS) as u32,
        (cursor & POSITION_MASK) as usize,
    )
}

/// The ends of the list, held by the control side.
#[derive(Debug)]
struct Control {
    /// The oldest step still kept alive. Steps behind every consumer are
    /// released from here, so a consumer never frees one on the audio thread.
    head: Arc<Node>,
    tail: Arc<Node>,
}

impl Control {
    /// Let go of steps no consumer holds any more. A step has one owner
    /// (this head) only once every consumer has moved past it, and none can
    /// reach it again since only the step before it, already released, points
    /// to it.
    fn prune(&mut self) {
        while Arc::strong_count(&self.head) == 1 {
            let Some(next) = self.head.next.get().cloned() else {
                break;
            };
            self.head = next;
        }
    }
}

/// The tone shared between the control side, which plays and stops tones, and
/// the audio paths, which each mix it in through a `ToneConsumer`.
///
/// Created once per session. It does nothing until a tone is played.
#[derive(Debug)]
pub(crate) struct ToneInjector {
    control: Mutex<Control>,
}

impl Default for ToneInjector {
    fn default() -> Self {
        let idle = Arc::new(Node {
            seq: 0,
            tone: None,
            fade_from: None,
            next: OnceLock::new(),
        });
        Self {
            control: Mutex::new(Control {
                head: idle.clone(),
                tail: idle,
            }),
        }
    }
}

impl ToneInjector {
    /// An empty injector: no tone is playing.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A new audio path, with its own playback position. Clone the consumer
    /// to share that position between threads that take turns. Create
    /// consumers before the audio threads start.
    #[must_use]
    pub(crate) fn consumer(&self) -> ToneConsumer {
        let control = lock(&self.control);
        let node = control.tail.clone();
        ToneConsumer {
            cursor: Arc::new(AtomicU64::new(pack(node.seq, 0))),
            node,
        }
    }

    /// Start `spec` at the PCM rate `rate`, replacing any tone playing now.
    /// Every path starts it from the beginning at its next frame. Renders the
    /// waveform here, on the caller's thread.
    pub(crate) fn play(&self, spec: ToneSpec, rate: u32) -> Result<()> {
        let tone = Tone {
            cycle: render_cycle(&spec, rate)?,
            repeat: spec.repeat_every.is_some(),
            rate,
        };
        self.publish(Some(tone));
        Ok(())
    }

    /// Stop the tone playing, if one is.
    pub(crate) fn stop(&self) {
        self.publish(None);
    }

    fn publish(&self, tone: Option<Tone>) {
        let mut control = lock(&self.control);
        if tone.is_none() && control.tail.tone.is_none() {
            return;
        }
        let node = Arc::new(Node {
            seq: control.tail.seq.wrapping_add(1) & SEQ_MASK,
            tone: tone.map(Arc::new),
            fade_from: control.tail.tone.clone(),
            next: OnceLock::new(),
        });
        // Only this side sets `next`, and only on the tail, once.
        let _ = control.tail.next.set(node.clone());
        control.tail = node;
        control.prune();
    }

    /// How many steps are alive. For tests.
    #[cfg(test)]
    fn steps_alive(&self) -> usize {
        let control = lock(&self.control);
        let mut count = 1;
        let mut node = control.head.clone();
        while let Some(next) = node.next.get().cloned() {
            count += 1;
            node = next;
        }
        count
    }
}

/// One audio path's view of the tone, with its own playback position.
///
/// Cloning gives another handle on the same position, for threads that take
/// turns producing the same stream.
#[derive(Debug, Clone)]
pub(crate) struct ToneConsumer {
    node: Arc<Node>,
    /// The step being played and how far through its cycle it is, shared by
    /// the clones.
    cursor: Arc<AtomicU64>,
}

impl ToneConsumer {
    /// Move to the newest step. Clones and drops `Arc`s only; the control
    /// side keeps every step alive until this has moved on.
    fn follow(&mut self) {
        while let Some(next) = self.node.next.get().cloned() {
            self.node = next;
        }
    }

    /// The tone this path was partway through when the step it is now on
    /// stopped or replaced it, if its fade-out has not been played yet.
    fn fade_pending(&self, at: u32, position: usize) -> Option<&Tone> {
        if at == self.node.seq || at != previous(self.node.seq) {
            return None;
        }
        self.node
            .fade_from
            .as_deref()
            .filter(|old| old.repeat || position < old.cycle.len())
    }

    /// Whether a tone, or the fade-out of one, is playing on this path right
    /// now.
    #[must_use]
    pub(crate) fn is_active(&mut self) -> bool {
        self.follow();
        let (at, position) = unpack(self.cursor.load(Ordering::Acquire));
        if self.fade_pending(at, position).is_some() {
            return true;
        }
        let Some(tone) = &self.node.tone else {
            return false;
        };
        tone.repeat || at != self.node.seq || position < tone.cycle.len()
    }

    /// Add this path's next stretch of the tone, if one is playing, into
    /// `pcm`, saturating at full scale, and move the position on. When the
    /// tone was stopped or replaced, the first stretch also carries the old
    /// tone's 5 ms fade-out, cut short if `pcm` is shorter than that. Returns
    /// whether any tone was added.
    ///
    /// Called from the audio threads. Does not allocate and does not wait.
    pub(crate) fn mix_into(&mut self, pcm: &mut [i16]) -> bool {
        self.follow();
        let seq = self.node.seq;
        // Claim the stretch first, then mix it: a clone on another thread
        // that claims in the meantime gets the stretch after it.
        let (start, fade_at) = loop {
            let current = self.cursor.load(Ordering::Acquire);
            let (at, position) = unpack(current);
            let fresh = at != seq;
            let start = if fresh { 0 } else { position };
            let end = match &self.node.tone {
                Some(tone) => {
                    let len = tone.cycle.len();
                    if !tone.repeat && start >= len {
                        return false;
                    }
                    if tone.repeat {
                        (start + pcm.len()) % len
                    } else {
                        (start + pcm.len()).min(len)
                    }
                }
                // Nothing to play: the first claim only moves past the old
                // tone's fade-out.
                None if fresh => 0,
                None => return false,
            };
            let fade_at = self.fade_pending(at, position).map(|_| position);
            let claimed = pack(seq, end);
            if self
                .cursor
                .compare_exchange(current, claimed, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break (start, fade_at);
            }
        };
        let mut carried = false;
        if let (Some(old), Some(from)) = (self.node.fade_from.as_deref(), fade_at) {
            carried |= fade_out(old, from, pcm);
        }
        if let Some(tone) = &self.node.tone {
            let len = tone.cycle.len();
            let mut index = start;
            for out in pcm.iter_mut() {
                if index == len {
                    if !tone.repeat {
                        break;
                    }
                    index = 0;
                }
                let sample = tone.cycle[index];
                carried |= sample != 0;
                *out = out.saturating_add(sample);
                index += 1;
            }
        }
        carried
    }

    /// Follow the list without mixing. The path that is not producing frames
    /// calls this on its own tick (the microphone callback while muted, the
    /// keepalive loop while unmuted), so that it does not hold an old step
    /// alive and keep the control side from releasing it.
    pub(crate) fn keep_up(&mut self) {
        self.follow();
    }
}

/// Add `old`'s next 5 ms from `position`, falling away to nothing, into `pcm`.
/// Returns whether anything was added.
fn fade_out(old: &Tone, position: usize, pcm: &mut [i16]) -> bool {
    let len = old.cycle.len();
    let fade = tone_samples(RAMP, old.rate).max(1);
    let mut carried = false;
    let mut index = position;
    for (n, out) in pcm.iter_mut().take(fade).enumerate() {
        if index >= len {
            if !old.repeat {
                break;
            }
            index = 0;
        }
        let gain = 0.5 + 0.5 * (std::f64::consts::PI * n as f64 / fade as f64).cos();
        let sample = (f64::from(old.cycle[index]) * gain).round() as i16;
        carried |= sample != 0;
        *out = out.saturating_add(sample);
        index += 1;
    }
    carried
}

/// Lock the control side. A poisoned lock still holds a valid list, so the
/// value is used as it is.
fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EIGHT_K: u32 = 8000;
    const FORTY_EIGHT_K: u32 = 48000;

    /// Power of `samples` at `hz`, by the Goertzel recurrence.
    fn power_at(samples: &[i16], rate: u32, hz: f64) -> f64 {
        let coeff = 2.0 * (std::f64::consts::TAU * hz / f64::from(rate)).cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for &x in samples {
            let s0 = f64::from(x) + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        s1 * s1 + s2 * s2 - coeff * s1 * s2
    }

    #[test]
    fn the_tone_is_at_the_requested_frequency() {
        let cycle = render_cycle(
            &ToneSpec::new(1400.0, Duration::from_millis(200), -15.0),
            EIGHT_K,
        )
        .unwrap();
        let at = power_at(&cycle, EIGHT_K, 1400.0);
        assert!(at > 1000.0 * power_at(&cycle, EIGHT_K, 2800.0));
        assert!(at > 1000.0 * power_at(&cycle, EIGHT_K, 700.0));
    }

    #[test]
    fn the_level_is_the_peak_in_dbfs() {
        // 1000 Hz at 8 kHz has a sample at exactly the sine's peak every 8
        // samples, so the peak is the level and nothing else.
        let cycle = render_cycle(
            &ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
            EIGHT_K,
        )
        .unwrap();
        let peak = cycle.iter().map(|s| i32::from(*s).abs()).max().unwrap();
        let expected = 10f64.powf(-15.0 / 20.0) * 32767.0;
        assert!(
            (f64::from(peak) - expected).abs() < expected * 0.01,
            "peak {peak}, expected about {expected:.0}"
        );
    }

    #[test]
    fn duration_sets_the_length_at_the_codec_rate() {
        let narrow = render_cycle(
            &ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
            EIGHT_K,
        )
        .unwrap();
        assert_eq!(narrow.len(), 1600);
        let wide = render_cycle(
            &ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
            FORTY_EIGHT_K,
        )
        .unwrap();
        assert_eq!(wide.len(), 9600);
    }

    #[test]
    fn the_tone_starts_and_ends_quietly() {
        let cycle = render_cycle(
            &ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
            EIGHT_K,
        )
        .unwrap();
        assert_eq!(cycle[0], 0, "the fade-in starts from silence");
        let last = i32::from(*cycle.last().unwrap()).abs();
        assert!(last < 100, "the fade-out ends near silence, got {last}");
    }

    #[test]
    fn a_repeating_tone_is_silent_between_starts() {
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0)
            .repeating(Duration::from_secs(1));
        let cycle = render_cycle(&spec, EIGHT_K).unwrap();
        assert_eq!(cycle.len(), 8000);
        assert!(cycle[..1600].iter().any(|s| *s != 0));
        assert!(cycle[1600..].iter().all(|s| *s == 0));
    }

    #[test]
    fn bad_specs_are_refused() {
        let ok = || ToneSpec::new(1400.0, Duration::from_millis(200), -15.0);
        let refused = [
            ToneSpec {
                frequency_hz: 0.0,
                ..ok()
            },
            ToneSpec {
                frequency_hz: -5.0,
                ..ok()
            },
            ToneSpec {
                frequency_hz: 4000.0,
                ..ok()
            },
            ToneSpec {
                duration: Duration::ZERO,
                ..ok()
            },
            ToneSpec {
                level_dbfs: 1.0,
                ..ok()
            },
            ToneSpec {
                level_dbfs: f32::NAN,
                ..ok()
            },
            ok().repeating(Duration::from_millis(100)),
        ];
        for spec in refused {
            assert!(render_cycle(&spec, EIGHT_K).is_err(), "{spec:?}");
        }
        assert!(render_cycle(&ok(), EIGHT_K).is_ok());
    }

    /// Everything the consumer mixes over `frames` frames of silence.
    fn heard(consumer: &mut ToneConsumer, frames: usize, frame: usize) -> Vec<i16> {
        let mut all = Vec::with_capacity(frames * frame);
        for _ in 0..frames {
            let mut pcm = vec![0i16; frame];
            consumer.mix_into(&mut pcm);
            all.extend_from_slice(&pcm);
        }
        all
    }

    fn fixed(cycle: Vec<i16>, repeat: bool) -> Tone {
        Tone {
            cycle,
            repeat,
            rate: EIGHT_K,
        }
    }

    #[test]
    fn mixing_saturates_at_full_scale() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector.publish(Some(fixed(vec![100, -100], false)));
        let mut pcm = [i16::MAX - 10, i16::MIN + 10];
        consumer.mix_into(&mut pcm);
        assert_eq!(pcm, [i16::MAX, i16::MIN]);
    }

    #[test]
    fn mixing_adds_the_tone_onto_the_frame() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector.publish(Some(fixed(vec![7, -7, 3], false)));
        // The tone is three samples long, so it runs out inside this frame:
        // the fourth sample is left as it was, and the tone is then finished.
        let mut pcm = [1, 2, 3, 4];
        consumer.mix_into(&mut pcm);
        assert_eq!(pcm, [8, -5, 6, 4]);
        assert!(!consumer.is_active());
    }

    #[test]
    fn an_idle_consumer_leaves_the_frame_alone() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        let mut pcm = [5i16; 160];
        consumer.mix_into(&mut pcm);
        assert!(pcm.iter().all(|s| *s == 5));
        assert!(!consumer.is_active());
    }

    #[test]
    fn a_tone_plays_once_then_the_path_goes_idle() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(20), -15.0),
                EIGHT_K,
            )
            .unwrap();
        assert!(consumer.is_active());
        let mut first = [0i16; 160];
        consumer.mix_into(&mut first);
        assert!(first.iter().any(|s| *s != 0));
        assert!(!consumer.is_active());
        let mut second = [0i16; 160];
        consumer.mix_into(&mut second);
        assert!(second.iter().all(|s| *s == 0));
    }

    #[test]
    fn a_repeating_tone_restarts_each_interval() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(20), -15.0)
            .repeating(Duration::from_millis(100));
        injector.play(spec, EIGHT_K).unwrap();
        let cycle = render_cycle(&spec, EIGHT_K).unwrap();
        // Frames that do not divide the cycle, so wrapping falls mid-frame.
        let pcm = heard(&mut consumer, 20, 160);
        for (n, sample) in pcm.iter().enumerate() {
            assert_eq!(*sample, cycle[n % 800], "sample {n}");
        }
        assert!(consumer.is_active());
    }

    #[test]
    fn a_repeating_tone_wraps_mid_frame() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector.publish(Some(fixed(vec![1, 2, 3], true)));
        let pcm = heard(&mut consumer, 4, 5);
        assert_eq!(
            pcm,
            [1, 2, 3, 1, 2, 3, 1, 2, 3, 1, 2, 3, 1, 2, 3, 1, 2, 3, 1, 2]
        );
    }

    #[test]
    fn stop_ends_the_tone_at_once() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0)
                    .repeating(Duration::from_secs(1)),
                EIGHT_K,
            )
            .unwrap();
        injector.stop();
        let mut pcm = [0i16; 160];
        consumer.mix_into(&mut pcm);
        assert!(pcm.iter().all(|s| *s == 0));
        assert!(!consumer.is_active());
    }

    #[test]
    fn stopping_mid_tone_cuts_every_path_at_its_next_frame() {
        let injector = ToneInjector::new();
        let (mut a, mut b) = (injector.consumer(), injector.consumer());
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                EIGHT_K,
            )
            .unwrap();
        assert!(heard(&mut a, 2, 160).iter().any(|s| *s != 0));
        assert!(heard(&mut b, 1, 160).iter().any(|s| *s != 0));
        injector.stop();
        // Each path fades out over 5 ms (40 samples at 8 kHz), then is silent.
        let (tail_a, tail_b) = (heard(&mut a, 3, 160), heard(&mut b, 3, 160));
        assert!(tail_a[..40].iter().any(|s| *s != 0));
        assert!(tail_b[..40].iter().any(|s| *s != 0));
        assert!(tail_a[40..].iter().all(|s| *s == 0));
        assert!(tail_b[40..].iter().all(|s| *s == 0));
    }

    #[test]
    fn a_path_that_missed_a_whole_tone_hears_nothing_of_it() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                EIGHT_K,
            )
            .unwrap();
        injector.stop();
        assert!(heard(&mut consumer, 10, 160).iter().all(|s| *s == 0));
    }

    #[test]
    fn playing_again_replaces_the_tone() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                EIGHT_K,
            )
            .unwrap();
        heard(&mut consumer, 3, 160);
        let spec = ToneSpec::new(500.0, Duration::from_millis(20), -15.0);
        injector.play(spec, EIGHT_K).unwrap();
        // The new tone starts from its first sample, whatever the old one's
        // position was, and is 20 ms long. The old tone fades out under its
        // first 5 ms and is gone after that.
        let pcm = heard(&mut consumer, 2, 160);
        let new = render_cycle(&spec, EIGHT_K).unwrap();
        assert_eq!(pcm[40..160], new[40..]);
        assert_ne!(pcm[..40], new[..40], "the old tone fades out under it");
        assert!(pcm[160..].iter().all(|s| *s == 0));
    }

    /// The transmit side and the local playout both mix from one injector.
    /// Each must hear the whole tone, frame after frame, from the same start.
    #[test]
    fn two_consumers_each_hear_the_whole_tone() {
        let injector = ToneInjector::new();
        let (mut outgoing, mut local) = (injector.consumer(), injector.consumer());
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0);
        injector.play(spec, EIGHT_K).unwrap();
        let cycle = render_cycle(&spec, EIGHT_K).unwrap();
        let (mut out, mut loc) = (Vec::new(), Vec::new());
        for _ in 0..10 {
            let mut a = [0i16; 160];
            let mut b = [0i16; 160];
            outgoing.mix_into(&mut a);
            local.mix_into(&mut b);
            out.extend_from_slice(&a);
            loc.extend_from_slice(&b);
        }
        assert!(out == cycle, "outgoing path heard a different tone");
        assert!(loc == cycle, "local playout heard a different tone");
    }

    /// Microphone and keepalive take turns on the outgoing stream. Muting and
    /// unmuting in the middle of the tone must not skip or repeat a sample.
    #[test]
    fn muting_and_unmuting_mid_tone_keeps_the_outgoing_tone_continuous() {
        let injector = ToneInjector::new();
        let mut microphone = injector.consumer();
        let mut keepalive = microphone.clone();
        let mut local = injector.consumer();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0);
        injector.play(spec, EIGHT_K).unwrap();
        let cycle = render_cycle(&spec, EIGHT_K).unwrap();
        let (mut out, mut loc) = (Vec::new(), Vec::new());
        // Microphone for 2 frames, muted (keepalive) for 3, microphone again.
        for frame in 0..10 {
            let sender = if (2..5).contains(&frame) {
                &mut keepalive
            } else {
                &mut microphone
            };
            out.extend(heard(sender, 1, 160));
            loc.extend(heard(&mut local, 1, 160));
        }
        assert!(out == cycle, "outgoing tone has a gap or a repeat");
        assert!(loc == cycle, "local playout tone was disturbed");
    }

    /// The audio side must not wait for, or lose a frame to, the control side.
    #[test]
    fn the_audio_side_does_not_wait_for_the_control_side() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0);
        injector.play(spec, EIGHT_K).unwrap();
        let cycle = render_cycle(&spec, EIGHT_K).unwrap();
        // Hold the control side's lock for the whole tone, as a `play` that
        // was taking its time would. A `try_lock` consumer would drop frames.
        let held = lock(&injector.control);
        let pcm = heard(&mut consumer, 10, 160);
        drop(held);
        assert!(pcm == cycle, "a frame was lost to the control lock");
    }

    #[test]
    fn playing_and_stopping_with_no_audio_paths_left_is_harmless() {
        let injector = ToneInjector::new();
        let consumer = injector.consumer();
        let clone = consumer.clone();
        drop(consumer);
        drop(clone);
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0);
        injector.play(spec, EIGHT_K).unwrap();
        injector.stop();
        injector.stop();
        injector.play(spec, EIGHT_K).unwrap();
        assert_eq!(injector.steps_alive(), 1, "nothing is kept for no one");
    }

    #[test]
    fn steps_no_path_needs_are_released() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(20), -15.0);
        for _ in 0..1000 {
            injector.play(spec, EIGHT_K).unwrap();
            heard(&mut consumer, 1, 160);
        }
        assert!(injector.steps_alive() <= 2, "{}", injector.steps_alive());
    }

    #[test]
    fn a_stopped_tone_is_not_stacked_up_by_repeated_stops() {
        let injector = ToneInjector::new();
        let _consumer = injector.consumer();
        for _ in 0..100 {
            injector.stop();
        }
        assert_eq!(injector.steps_alive(), 1);
    }

    #[test]
    fn an_invalid_spec_leaves_the_tone_unchanged() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        assert!(
            injector
                .play(
                    ToneSpec::new(0.0, Duration::from_millis(20), -15.0),
                    EIGHT_K
                )
                .is_err()
        );
        assert!(!consumer.is_active());
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0);
        injector.play(spec, EIGHT_K).unwrap();
        heard(&mut consumer, 1, 160);
        assert!(
            injector
                .play(
                    ToneSpec::new(0.0, Duration::from_millis(20), -15.0),
                    EIGHT_K
                )
                .is_err()
        );
        assert!(consumer.is_active(), "the playing tone carries on");
    }

    /// The audio path that is not producing frames (the microphone while
    /// muted, the keepalive while unmuted) keeps up with the list, so it does
    /// not hold published steps alive.
    #[test]
    fn an_idle_clone_does_not_pin_steps() {
        let injector = ToneInjector::new();
        let mut microphone = injector.consumer();
        let mut keepalive = microphone.clone();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(20), -15.0);
        for _ in 0..1000 {
            injector.play(spec, EIGHT_K).unwrap();
            heard(&mut microphone, 1, 160);
            keepalive.keep_up();
        }
        assert!(injector.steps_alive() <= 3, "{}", injector.steps_alive());
        // The idle clone has not lost the tone: it carries on from the shared
        // position when it takes over.
        injector.play(spec, EIGHT_K).unwrap();
        keepalive.keep_up();
        assert!(heard(&mut keepalive, 1, 160).iter().any(|s| *s != 0));
    }

    /// Cutting a tone mid-waveform fades it over 5 ms from where it was, so
    /// there is no click.
    #[test]
    fn stopping_fades_the_tone_out_over_five_milliseconds() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(200), -15.0);
        injector.play(spec, EIGHT_K).unwrap();
        let cycle = render_cycle(&spec, EIGHT_K).unwrap();
        heard(&mut consumer, 2, 160);
        injector.stop();
        assert!(consumer.is_active(), "the fade is still to be played");
        let tail = heard(&mut consumer, 1, 160);
        assert_eq!(tail[0], cycle[320], "continues from where the tone was");
        for (n, sample) in tail[..40].iter().enumerate() {
            assert!(i32::from(*sample).abs() <= i32::from(cycle[320 + n]).abs());
        }
        assert!(i32::from(tail[39]).abs() < 300, "ends near silence");
        assert!(tail[40..].iter().all(|s| *s == 0));
        assert!(!consumer.is_active());
    }

    /// The two clones of an outgoing path share the fade: it is played once.
    #[test]
    fn a_fade_is_played_once_across_clones() {
        let injector = ToneInjector::new();
        let mut a = injector.consumer();
        let mut b = a.clone();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                EIGHT_K,
            )
            .unwrap();
        heard(&mut a, 2, 160);
        injector.stop();
        assert!(heard(&mut b, 1, 160).iter().any(|s| *s != 0));
        assert!(heard(&mut a, 1, 160).iter().all(|s| *s == 0));
    }

    #[test]
    fn a_finished_tone_has_no_fade_to_play() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(20), -15.0),
                EIGHT_K,
            )
            .unwrap();
        heard(&mut consumer, 2, 160);
        injector.stop();
        assert!(!consumer.is_active());
        assert!(heard(&mut consumer, 1, 160).iter().all(|s| *s == 0));
    }

    #[test]
    fn mixing_reports_whether_a_tone_was_added() {
        let injector = ToneInjector::new();
        let mut consumer = injector.consumer();
        let mut pcm = [0i16; 160];
        assert!(!consumer.mix_into(&mut pcm));
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                EIGHT_K,
            )
            .unwrap();
        assert!(consumer.mix_into(&mut pcm));
    }

    /// Two threads claiming stretches of one position, as the microphone and
    /// keepalive threads could at a mute toggle, never get the same stretch.
    #[test]
    fn threads_sharing_a_position_never_mix_the_same_stretch() {
        let injector = ToneInjector::new();
        let a = injector.consumer();
        let b = a.clone();
        let cycle: Vec<i16> = (1..=i16::MAX).take(20_000).collect();
        injector.publish(Some(fixed(cycle.clone(), false)));
        let run = |mut consumer: ToneConsumer| {
            std::thread::spawn(move || {
                let mut got = Vec::new();
                loop {
                    let mut pcm = [0i16; 7];
                    consumer.mix_into(&mut pcm);
                    if pcm[0] == 0 {
                        return got;
                    }
                    got.extend(pcm.iter().copied().filter(|s| *s != 0));
                }
            })
        };
        let (ta, tb) = (run(a), run(b));
        let mut all = ta.join().unwrap();
        all.extend(tb.join().unwrap());
        all.sort_unstable();
        assert_eq!(all, cycle, "every sample exactly once");
    }
}
