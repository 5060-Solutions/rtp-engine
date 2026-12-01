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
//! scale rather than wrapping into noise. The audio threads never wait for the
//! control side: `mix_into` skips a frame rather than block on
//! a `play` that is swapping the tone in, and allocates nothing.
//! The waveform is rendered on the control side, once per call to `play`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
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

/// One tone being played: its rendered cycle and how far through it the
/// audio side has got.
#[derive(Debug, Default)]
struct TonePlayer {
    cycle: Vec<i16>,
    position: usize,
    repeat: bool,
}

impl TonePlayer {
    /// Add the tone into `pcm`, saturating at full scale. Returns `false` once
    /// a tone that does not repeat has run out.
    fn mix(&mut self, pcm: &mut [i16]) -> bool {
        for out in pcm.iter_mut() {
            if self.position == self.cycle.len() {
                if !self.repeat {
                    return false;
                }
                self.position = 0;
            }
            *out = out.saturating_add(self.cycle[self.position]);
            self.position += 1;
        }
        true
    }
}

/// The tone slot shared between the control side, which plays and stops
/// tones, and the audio threads, which mix them in.
///
/// Created once per session. It does nothing until a tone is played.
#[derive(Debug, Default)]
pub(crate) struct ToneInjector {
    /// Whether a tone is playing. The audio side reads this first, so a
    /// session that never plays a tone pays one relaxed load per frame.
    active: AtomicBool,
    player: Mutex<Option<TonePlayer>>,
}

impl ToneInjector {
    /// An empty slot: no tone is playing.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Start `spec` at the PCM rate `rate`, replacing any tone playing now.
    /// Renders the waveform here, on the caller's thread.
    pub(crate) fn play(&self, spec: ToneSpec, rate: u32) -> Result<()> {
        let player = TonePlayer {
            cycle: render_cycle(&spec, rate)?,
            position: 0,
            repeat: spec.repeat_every.is_some(),
        };
        let replaced = {
            let mut slot = lock(&self.player);
            let replaced = slot.replace(player);
            self.active.store(true, Ordering::Release);
            replaced
        };
        // Freed here, on the caller's thread, rather than under the lock.
        drop(replaced);
        Ok(())
    }

    /// Stop the tone playing, if one is.
    pub(crate) fn stop(&self) {
        let replaced = {
            let mut slot = lock(&self.player);
            self.active.store(false, Ordering::Release);
            slot.take()
        };
        drop(replaced);
    }

    /// Whether a tone is playing right now.
    #[must_use]
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Add the playing tone, if any, into `pcm`, saturating at full scale.
    ///
    /// Called from the audio threads. Does not allocate, and does not wait: if
    /// the control side holds the slot at that moment, this frame goes out
    /// without the tone. A tone that does not repeat is marked finished once it
    /// has run out.
    pub(crate) fn mix_into(&self, pcm: &mut [i16]) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.player.try_lock() else {
            return;
        };
        let still_playing = slot.as_mut().is_some_and(|player| player.mix(pcm));
        if !still_playing {
            self.active.store(false, Ordering::Release);
        }
    }
}

/// Lock the slot from the control side. A poisoned lock still holds a valid
/// tone, so the value is used as it is.
fn lock(slot: &Mutex<Option<TonePlayer>>) -> MutexGuard<'_, Option<TonePlayer>> {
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

    #[test]
    fn mixing_saturates_at_full_scale() {
        let mut player = TonePlayer {
            cycle: vec![100, -100],
            position: 0,
            repeat: false,
        };
        let mut pcm = [i16::MAX - 10, i16::MIN + 10];
        assert!(player.mix(&mut pcm));
        assert_eq!(pcm, [i16::MAX, i16::MIN]);
    }

    #[test]
    fn mixing_adds_the_tone_onto_the_frame() {
        let mut player = TonePlayer {
            cycle: vec![7, -7, 3],
            position: 0,
            repeat: false,
        };
        // The tone is three samples long, so it runs out inside this frame:
        // the fourth sample is left as it was, and the tone reports finished.
        let mut pcm = [1, 2, 3, 4];
        assert!(!player.mix(&mut pcm));
        assert_eq!(pcm, [8, -5, 6, 4]);
    }

    #[test]
    fn an_idle_slot_leaves_the_frame_alone() {
        let injector = ToneInjector::new();
        let mut pcm = [5i16; 160];
        injector.mix_into(&mut pcm);
        assert!(pcm.iter().all(|s| *s == 5));
        assert!(!injector.is_active());
    }

    #[test]
    fn a_tone_plays_once_then_the_slot_goes_idle() {
        let injector = ToneInjector::new();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(20), -15.0),
                EIGHT_K,
            )
            .unwrap();
        assert!(injector.is_active());
        let mut first = [0i16; 160];
        injector.mix_into(&mut first);
        assert!(first.iter().any(|s| *s != 0));
        let mut second = [0i16; 160];
        injector.mix_into(&mut second);
        assert!(second.iter().all(|s| *s == 0));
        assert!(!injector.is_active());
    }

    #[test]
    fn a_repeating_tone_restarts_each_interval() {
        let injector = ToneInjector::new();
        let spec = ToneSpec::new(1000.0, Duration::from_millis(20), -15.0)
            .repeating(Duration::from_millis(100));
        injector.play(spec, EIGHT_K).unwrap();
        let cycle = render_cycle(&spec, EIGHT_K).unwrap();
        let mut pcm = vec![0i16; 1600];
        injector.mix_into(&mut pcm);
        for (n, sample) in pcm.iter().enumerate() {
            assert_eq!(*sample, cycle[n % 800], "sample {n}");
        }
        assert!(injector.is_active());
    }

    #[test]
    fn stop_ends_the_tone_at_once() {
        let injector = ToneInjector::new();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0)
                    .repeating(Duration::from_secs(1)),
                EIGHT_K,
            )
            .unwrap();
        injector.stop();
        let mut pcm = [0i16; 160];
        injector.mix_into(&mut pcm);
        assert!(pcm.iter().all(|s| *s == 0));
        assert!(!injector.is_active());
    }

    #[test]
    fn playing_again_replaces_the_tone() {
        let injector = ToneInjector::new();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                EIGHT_K,
            )
            .unwrap();
        injector
            .play(
                ToneSpec::new(500.0, Duration::from_millis(20), -15.0),
                EIGHT_K,
            )
            .unwrap();
        let mut pcm = vec![0i16; 320];
        injector.mix_into(&mut pcm);
        assert!(pcm[160..].iter().all(|s| *s == 0), "the new tone is 20 ms");
    }

    #[test]
    fn the_audio_side_skips_rather_than_wait_for_the_control_side() {
        let injector = ToneInjector::new();
        injector
            .play(
                ToneSpec::new(1000.0, Duration::from_millis(200), -15.0),
                EIGHT_K,
            )
            .unwrap();
        let held = injector.player.lock().unwrap();
        let mut pcm = [0i16; 160];
        injector.mix_into(&mut pcm);
        drop(held);
        assert!(pcm.iter().all(|s| *s == 0));
        assert!(
            injector.is_active(),
            "a skipped frame does not end the tone"
        );
    }

    #[test]
    fn an_invalid_spec_leaves_the_slot_unchanged() {
        let injector = ToneInjector::new();
        assert!(
            injector
                .play(
                    ToneSpec::new(0.0, Duration::from_millis(20), -15.0),
                    EIGHT_K
                )
                .is_err()
        );
        assert!(!injector.is_active());
    }
}
