//! The duplex voice processor: echo cancellation and noise suppression.
//!
//! Echo cancellation is inherently a two-stream problem. The canceller needs the
//! microphone signal (near end) *and* the signal being played out of the speaker
//! (far end, the "render" reference) so it can subtract the latter from the
//! former. Those two live in different threads with different device clocks, so
//! the shared state here is what joins them.
//!
//! # Shape
//!
//! One [`VoiceProcessor`] per call, shared by both audio threads. Each thread
//! takes a handle — [`CapturePath`] for the microphone, [`RenderPath`] for the
//! speaker — and each handle owns its own [`FrameAccumulator`], because the two
//! device callbacks arrive at unrelated sizes and must be re-framed
//! independently.
//!
//! # Why this is opt-in
//!
//! The experimental `sonora-aec` feature uses Sonora when `audio-proc` is absent.
//! Both are desktop-only. WebRTC wins when both are enabled.
//!
//! The WebRTC backend is opt-in for two reasons:
//!
//! 1. It pulls in a C++ library that builds from source and needs `meson`,
//!    `ninja` and a C++ toolchain present. That is a fine ask for a desktop
//!    build and an unreasonable one for a library consumer who only wants RTP.
//!
//!    Windows needs two things beyond that, both learned the hard way:
//!    build from a Visual Studio developer prompt so meson finds `cl.exe`
//!    rather than mingw's `g++` (abseil does not compile against mingw's
//!    `windows.foundation.h`), and set `CXXFLAGS=/std:c++20`, because WebRTC
//!    uses designated initializers that MSVC rejects under the C++17 the
//!    vendored `meson.build` asks for. GCC and Clang accept them as an
//!    extension, so only Windows trips on it.
//! 2. Mobile must not enable it. Android's `VOICE_COMMUNICATION` source and
//!    iOS's `.voiceChat` mode already apply the platform's own AEC, tuned to
//!    that specific hardware. A second canceller stacked on a tuned one sounds
//!    worse than either alone — the two adapt against each other.
//!
//! With both features off, every type here still exists and every call still
//! compiles; the processor simply reports itself disabled and audio passes
//! through untouched. Callers have one code path either way.

use std::sync::{Arc, RwLock};

use super::frame::FrameAccumulator;

/// How aggressively to suppress background noise.
///
/// Mirrors the underlying library's levels rather than re-exporting them, so
/// this type exists whether or not the `audio-proc` feature is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NoiseLevel {
    /// Least suppression, least speech distortion.
    Low,
    /// The sane default for a headset or handset.
    #[default]
    Moderate,
    /// For a noisy room, at some cost to voice quality.
    High,
    /// Maximum suppression. Audibly processes the voice.
    VeryHigh,
}

/// What the voice processor should do to the capture stream.
///
/// [`Default`] is everything off, matching the crate's default feature set —
/// enabling processing is always an explicit decision by the host application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VoiceProcessorConfig {
    /// Subtract the speaker signal from the microphone signal.
    pub echo_cancellation: bool,
    /// Attenuate steady background noise.
    pub noise_suppression: bool,
    /// How hard [`Self::noise_suppression`] works. Ignored when it is off.
    pub noise_level: NoiseLevel,
    /// Bring a quiet or loud microphone toward a usable level.
    pub gain_control: bool,
    /// With [`Self::gain_control`] on: `None` adapts the gain to the level,
    /// `Some(db)` applies a fixed digital gain of `db` dB (0 to 90) with a
    /// limiter. A fixed gain suits a phone line, whose level is already
    /// normalised by the network and on which an adaptive gain audibly pumps.
    pub fixed_gain_db: Option<u8>,
}

impl VoiceProcessorConfig {
    /// The settings a desktop softphone wants: cancel echo, suppress noise,
    /// normalise level.
    #[must_use]
    pub fn desktop_default() -> Self {
        Self {
            echo_cancellation: true,
            noise_suppression: true,
            noise_level: NoiseLevel::Moderate,
            gain_control: true,
            fixed_gain_db: None,
        }
    }

    /// The sample rate [`Self::telephony_agent`] is meant to run at: wideband
    /// speech, which is what speech recognition wants and what a narrowband
    /// call resamples up to.
    pub const TELEPHONY_RATE: u32 = 16_000;

    /// The settings for a headless agent answering phone calls: cancel the
    /// echo of its own speech coming back on the line (a speakerphone, or a
    /// hybrid on an analogue leg), suppress noise moderately, and apply a
    /// gentle fixed gain of 3 dB. Run it at [`Self::TELEPHONY_RATE`].
    #[must_use]
    pub fn telephony_agent() -> Self {
        Self {
            echo_cancellation: true,
            noise_suppression: true,
            noise_level: NoiseLevel::Moderate,
            gain_control: true,
            fixed_gain_db: Some(3),
        }
    }

    /// Whether anything is enabled at all.
    #[must_use]
    pub const fn is_any_enabled(&self) -> bool {
        self.echo_cancellation || self.noise_suppression || self.gain_control
    }
}

/// Everything off — the value a process starts with.
const ALL_OFF: VoiceProcessorConfig = VoiceProcessorConfig {
    echo_cancellation: false,
    noise_suppression: false,
    noise_level: NoiseLevel::Moderate,
    gain_control: false,
    fixed_gain_db: None,
};

/// The echo canceller's own measure of how it is doing.
///
/// Every field is `None` when processing is off or has not produced an
/// estimate yet.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VoiceStats {
    /// Echo return loss: how much quieter the echo is than the speaker signal,
    /// in dB.
    pub echo_return_loss_db: Option<f64>,
    /// Echo return loss enhancement: how much the canceller removed from the
    /// echo, in dB.
    pub echo_return_loss_enhancement_db: Option<f64>,
    /// The canceller's estimate of the speaker-to-microphone delay.
    pub delay_ms: Option<u32>,
}

/// The configuration new sessions pick up when none is given.
///
/// Process-wide because that is what it models: a user's preference in the
/// application's audio settings, which applies to every call they make, not a
/// property of any one call. Threading it through every session constructor
/// would put the same value in every call site and let them disagree.
static DEFAULT_CONFIG: RwLock<VoiceProcessorConfig> = RwLock::new(ALL_OFF);

/// Set the voice processing every later session will use.
///
/// Call this when the user changes the setting. Sessions already running keep
/// the configuration they started with — changing it mid-call would drop the
/// canceller's adapted state and produce a burst of echo.
pub fn set_default_config(config: VoiceProcessorConfig) {
    let mut slot = DEFAULT_CONFIG
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = config;
    log::info!("Voice processing default set to {config:?}");
}

/// The configuration new sessions will pick up.
#[must_use]
pub fn default_config() -> VoiceProcessorConfig {
    *DEFAULT_CONFIG
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether this build can do voice processing at all.
///
/// False when the crate was compiled without either audio processor, in which
/// case [`set_default_config`] will accept a configuration and quietly do
/// nothing with it. A host with a settings screen should ask this before
/// offering the user a switch — a control that claims to cancel echo and does
/// not is worse than no control.
#[must_use]
pub const fn is_available() -> bool {
    cfg!(any(feature = "audio-proc", feature = "sonora-aec"))
}

/// Which half of the duplex path a handle carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Capture,
    Render,
}

// Sonora needs a single processing context. Only capture touches the DSP.
// Bound the render queue and the work per callback even if one device stalls.
#[cfg(all(feature = "sonora-aec", any(test, not(feature = "audio-proc"))))]
struct RustAudio {
    render_tx: std::sync::mpsc::SyncSender<[f32; 480]>,
    capture: std::sync::Mutex<(
        sonora::AudioProcessing,
        std::sync::mpsc::Receiver<[f32; 480]>,
    )>,
}

#[cfg(all(feature = "sonora-aec", any(test, not(feature = "audio-proc"))))]
impl RustAudio {
    fn new(rate: u32, c: VoiceProcessorConfig) -> Self {
        use sonora::config::{
            Config, FixedDigital, GainController2, NoiseSuppression, NoiseSuppressionLevel,
        };
        let level = match c.noise_level {
            NoiseLevel::Low => NoiseSuppressionLevel::Low,
            NoiseLevel::Moderate => NoiseSuppressionLevel::Moderate,
            NoiseLevel::High => NoiseSuppressionLevel::High,
            NoiseLevel::VeryHigh => NoiseSuppressionLevel::VeryHigh,
        };
        let config = Config {
            high_pass_filter: c.echo_cancellation.then(Default::default),
            echo_canceller: c.echo_cancellation.then(Default::default),
            noise_suppression: c.noise_suppression.then_some(NoiseSuppression {
                level,
                ..Default::default()
            }),
            gain_controller2: c.gain_control.then(|| GainController2 {
                input_volume_controller: false,
                adaptive_digital: c.fixed_gain_db.is_none().then(Default::default),
                fixed_digital: FixedDigital {
                    gain_db: f32::from(c.fixed_gain_db.unwrap_or(0).min(90)),
                },
            }),
            ..Default::default()
        };
        let mono = sonora::StreamConfig::new(rate, 1);
        // Match the capture high-pass filter on the render reference.
        // Leaving it unfiltered impaired convergence on narrowband tones.
        let mut aec = sonora::config::EchoCanceller3Config::default();
        aec.filter.high_pass_filter_echo_reference = true;
        let dsp = sonora::AudioProcessing::builder()
            .echo_canceller3_config(aec)
            .capture_config(mono)
            .render_config(mono)
            .config(config)
            .build();
        let (render_tx, rx) = std::sync::mpsc::sync_channel(8);
        Self {
            render_tx,
            capture: std::sync::Mutex::new((dsp, rx)),
        }
    }

    fn render(&self, frame: &[f32]) {
        let mut samples = [0.; 480];
        samples[..frame.len()].copy_from_slice(frame);
        let _ = self.render_tx.try_send(samples);
    }

    fn process(&self, frame: &mut [f32]) -> Result<(), sonora::Error> {
        let Ok(mut guard) = self.capture.try_lock() else {
            return Ok(());
        };
        let (dsp, rx) = &mut *guard;
        let mut output = [0.; 480];
        let out = &mut output[..frame.len()];
        for render in rx.try_iter().take(8) {
            dsp.process_render_f32(&[&render[..frame.len()]], &mut [out])?;
        }
        dsp.process_capture_f32(&[frame], &mut [out])?;
        frame.copy_from_slice(out);
        Ok(())
    }
}

/// The processor's lifecycle.
///
/// It starts in `Negotiating` because neither audio thread has opened its
/// device yet — the sample rate is not known until `cpal` reports it, and the
/// canceller needs a single rate for both streams.
enum State {
    /// Waiting for both threads to report their device rate.
    Negotiating {
        capture: Option<u32>,
        render: Option<u32>,
    },
    /// Both rates agreed and the backend is running.
    #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
    Active {
        rate: u32,
        #[cfg(feature = "audio-proc")]
        backend: webrtc_audio_processing::Processor,
        #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
        backend: Box<RustAudio>,
    },
    /// Off for the rest of the call: not compiled in, not configured, the two
    /// devices disagreed on a rate, or the backend refused to start.
    Disabled,
}

/// Shared echo canceller and noise suppressor for one call.
///
/// Create one, hand [`Self::capture_path`] to the microphone thread and
/// [`Self::render_path`] to the speaker thread. Order does not matter: whichever
/// arrives second completes the negotiation, and until then audio passes
/// through unprocessed.
pub struct VoiceProcessor {
    state: RwLock<State>,
    config: VoiceProcessorConfig,
}

impl std::fmt::Debug for VoiceProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceProcessor")
            .field("config", &self.config)
            .field("active", &self.is_active())
            .finish()
    }
}

impl VoiceProcessor {
    /// Create a processor for one call.
    ///
    /// Returns a disabled processor — one that copies audio through untouched —
    /// if `config` enables nothing or the build includes neither processor.
    /// This is the default configuration.
    #[must_use]
    pub fn new(config: VoiceProcessorConfig) -> Arc<Self> {
        let compiled_in = is_available();
        let state = if config.is_any_enabled() && compiled_in {
            State::Negotiating {
                capture: None,
                render: None,
            }
        } else {
            if config.is_any_enabled() && !compiled_in {
                log::warn!(
                    "Voice processing was requested but rtp-engine was built \
                     without an audio processor; audio will pass through \
                     unprocessed"
                );
            }
            State::Disabled
        };
        Arc::new(Self {
            state: RwLock::new(state),
            config,
        })
    }

    /// A processor built from the process-wide default set by
    /// [`set_default_config`].
    #[must_use]
    pub fn from_default() -> Arc<Self> {
        Self::new(default_config())
    }

    /// A processor that does nothing, for callers that do not want any.
    #[must_use]
    pub fn disabled() -> Arc<Self> {
        Self::new(ALL_OFF)
    }

    /// What this processor was asked to do.
    #[must_use]
    pub const fn config(&self) -> VoiceProcessorConfig {
        self.config
    }

    /// Whether the backend is running and actually processing audio.
    ///
    /// False until both audio threads have opened their devices, and false for
    /// the rest of the call if negotiation failed. Worth surfacing in a UI: a
    /// user who enabled echo cancellation should be able to tell that it did
    /// not start.
    #[must_use]
    pub fn is_active(&self) -> bool {
        #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
        {
            matches!(&*self.read_state(), State::Active { .. })
        }
        #[cfg(not(any(feature = "audio-proc", feature = "sonora-aec")))]
        {
            false
        }
    }

    /// The canceller's current echo statistics.
    #[must_use]
    pub fn stats(&self) -> VoiceStats {
        #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
        if let State::Active { backend, .. } = &*self.read_state() {
            let Ok(processor) = backend.capture.try_lock() else {
                return VoiceStats::default();
            };
            let stats = processor.0.statistics();
            return VoiceStats {
                echo_return_loss_db: stats.echo_return_loss,
                echo_return_loss_enhancement_db: stats.echo_return_loss_enhancement,
                delay_ms: stats.delay_ms.and_then(|ms| ms.try_into().ok()),
            };
        }
        #[cfg(feature = "audio-proc")]
        if let State::Active { backend, .. } = &*self.read_state() {
            let stats = backend.get_stats();
            return VoiceStats {
                echo_return_loss_db: stats.echo_return_loss,
                echo_return_loss_enhancement_db: stats.echo_return_loss_enhancement,
                delay_ms: stats.delay_ms,
            };
        }
        VoiceStats::default()
    }

    /// Take the microphone-side handle, reporting the capture device's rate.
    pub fn capture_path(self: &Arc<Self>, device_rate: u32) -> CapturePath {
        self.attach(Side::Capture, device_rate);
        CapturePath {
            shared: Arc::clone(self),
            accumulator: FrameAccumulator::new(device_rate),
            device_rate,
            scratch: Vec::new(),
        }
    }

    /// Take the speaker-side handle, reporting the playback device's rate.
    pub fn render_path(self: &Arc<Self>, device_rate: u32) -> RenderPath {
        self.attach(Side::Render, device_rate);
        RenderPath {
            shared: Arc::clone(self),
            accumulator: FrameAccumulator::new(device_rate),
            device_rate,
        }
    }

    /// Read the state, ignoring poisoning.
    ///
    /// A panic in an audio callback would poison this lock and silently kill
    /// processing for the rest of the call. Recovering the guard keeps audio
    /// flowing, which matters more here than propagating the panic.
    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record one side's device rate and start the backend once both are known.
    fn attach(&self, side: Side, rate: u32) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        match &mut *state {
            State::Negotiating { capture, render } => {
                match side {
                    Side::Capture => *capture = Some(rate),
                    Side::Render => *render = Some(rate),
                }
                let (Some(capture_rate), Some(render_rate)) = (*capture, *render) else {
                    // Still waiting on the other thread to open its device.
                    return;
                };
                *state = Self::negotiate(capture_rate, render_rate, self.config);
            }

            // A stream restarted mid-call — a device change, say. Drop the
            // adapted echo estimate, which describes a path that no longer
            // exists, but keep the backend if the rate still matches.
            #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
            State::Active {
                rate: active,
                backend,
            } => {
                if *active == rate {
                    #[cfg(feature = "audio-proc")]
                    backend.reinitialize();
                    #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
                    {
                        **backend = RustAudio::new(rate, self.config);
                    }
                    log::info!(
                        "Voice processing: {side:?} stream restarted at {rate} Hz, echo estimate reset"
                    );
                } else {
                    log::warn!(
                        "Voice processing: {side:?} stream restarted at {rate} Hz but the \
                         other stream runs at {active} Hz; disabling"
                    );
                    *state = State::Disabled;
                }
            }

            State::Disabled => {}
        }
    }

    /// Decide whether the two device rates can support processing, and if so
    /// build the backend.
    fn negotiate(capture_rate: u32, render_rate: u32, config: VoiceProcessorConfig) -> State {
        if capture_rate != render_rate {
            log::warn!(
                "Voice processing needs one sample rate for both streams, but the \
                 microphone runs at {capture_rate} Hz and the speaker at {render_rate} Hz; \
                 disabling. Select devices that share a rate to enable it."
            );
            return State::Disabled;
        }

        // The accumulator refuses rates the backend cannot accept — notably
        // 44_100. Ask it first so the two never disagree about what is legal.
        if FrameAccumulator::new(capture_rate).is_none() {
            log::warn!(
                "Voice processing does not support {capture_rate} Hz devices \
                 (needs 8/16/32/48 kHz); disabling"
            );
            return State::Disabled;
        }

        Self::build_backend(capture_rate, config)
    }

    #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
    fn build_backend(rate: u32, config: VoiceProcessorConfig) -> State {
        let backend = Box::new(RustAudio::new(rate, config));
        log::info!(
            "Voice processing active at {rate} Hz (aec={}, ns={}, agc={})",
            config.echo_cancellation,
            config.noise_suppression,
            config.gain_control
        );
        State::Active { rate, backend }
    }

    #[cfg(feature = "audio-proc")]
    fn build_backend(rate: u32, config: VoiceProcessorConfig) -> State {
        use webrtc_audio_processing::{
            Processor,
            config::{
                Config, EchoCanceller, GainController, GainController1, HighPassFilter,
                NoiseSuppression, NoiseSuppressionLevel,
            },
        };

        let backend = match Processor::new(rate) {
            Ok(p) => p,
            Err(e) => {
                log::warn!("Voice processing failed to start at {rate} Hz: {e}; disabling");
                return State::Disabled;
            }
        };

        let level = match config.noise_level {
            NoiseLevel::Low => NoiseSuppressionLevel::Low,
            NoiseLevel::Moderate => NoiseSuppressionLevel::Moderate,
            NoiseLevel::High => NoiseSuppressionLevel::High,
            NoiseLevel::VeryHigh => NoiseSuppressionLevel::VeryHigh,
        };

        backend.set_config(Config {
            // Strongly recommended alongside echo cancellation: DC and rumble
            // below the voice band make the adaptive filter converge worse.
            high_pass_filter: config.echo_cancellation.then(HighPassFilter::default),
            // No stream delay supplied: AEC3 estimates it. We cannot supply a
            // useful one anyway, because the render reference is taken at the
            // device callback and the true delay is the hardware's, which cpal
            // does not report consistently across backends.
            echo_canceller: config.echo_cancellation.then_some(EchoCanceller::Full {
                stream_delay_ms: None,
            }),
            noise_suppression: config.noise_suppression.then_some(NoiseSuppression {
                level,
                analyze_linear_aec_output: false,
            }),
            // Digital-only. AdaptiveAnalog would require us to drive the OS
            // mixer's capture level, which this crate does not touch.
            gain_controller: config.gain_control.then(|| {
                GainController::GainController1(match config.fixed_gain_db {
                    None => GainController1 {
                        mode: webrtc_audio_processing::config::GainControllerMode::AdaptiveDigital,
                        ..GainController1::default()
                    },
                    Some(db) => GainController1 {
                        mode: webrtc_audio_processing::config::GainControllerMode::FixedDigital,
                        compression_gain_db: db.min(90),
                        enable_limiter: true,
                        ..GainController1::default()
                    },
                })
            }),
            ..Config::default()
        });

        log::info!(
            "Voice processing active at {rate} Hz (aec={}, ns={}, agc={})",
            config.echo_cancellation,
            config.noise_suppression,
            config.gain_control
        );
        State::Active { rate, backend }
    }

    #[cfg(not(any(feature = "audio-proc", feature = "sonora-aec")))]
    fn build_backend(_rate: u32, _config: VoiceProcessorConfig) -> State {
        State::Disabled
    }
}

/// The microphone side of the processor.
///
/// Not [`Sync`]: it holds per-stream framing state and belongs to exactly one
/// audio callback.
#[derive(Debug)]
pub struct CapturePath {
    shared: Arc<VoiceProcessor>,
    /// `None` when the device rate cannot be framed, which also means the
    /// shared state is `Disabled`.
    accumulator: Option<FrameAccumulator>,
    device_rate: u32,
    scratch: Vec<f32>,
}

impl CapturePath {
    /// The sample rate this path was opened at.
    #[must_use]
    pub const fn device_rate(&self) -> u32 {
        self.device_rate
    }

    /// Run the microphone buffer through the processor.
    ///
    /// Returns the processed audio, which is *not* the same length as `input`:
    /// up to one 10 ms frame is held back to complete the next frame, so early
    /// calls may return less than they were given and later ones more. That is
    /// the only latency this adds — under 10 ms.
    ///
    /// When processing is disabled the input is returned unchanged, with no
    /// copy and no held-back samples.
    pub fn process<'a>(&'a mut self, input: &'a [f32]) -> &'a [f32] {
        let state = self.shared.read_state();

        #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
        if let State::Active { rate, backend } = &*state {
            // The rate is fixed at negotiation, but a device that reopened at a
            // different rate would make the backend panic on frame size rather
            // than return an error. Refuse instead.
            if *rate != self.device_rate {
                return input;
            }
            let Some(accumulator) = self.accumulator.as_mut() else {
                return input;
            };

            self.scratch.clear();
            accumulator.push(input, &mut self.scratch, |frame| {
                #[cfg(feature = "audio-proc")]
                let result = backend.process_capture_frame(std::iter::once(&mut *frame));
                #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
                let result = backend.process(frame);
                if let Err(e) = result {
                    // Leave the frame as-is: unprocessed voice beats dropped
                    // voice. Logged at debug because a persistent failure would
                    // otherwise flood at 100 lines a second.
                    log::debug!("Voice processing: capture frame failed: {e}");
                }
            });
            drop(state);
            return &self.scratch;
        }

        drop(state);
        input
    }

    /// Discard the partial frame, for a stream restart.
    pub fn reset(&mut self) {
        if let Some(accumulator) = self.accumulator.as_mut() {
            accumulator.reset();
        }
        self.scratch.clear();
    }
}

/// The speaker side of the processor.
///
/// This never modifies what is played. It only shows the canceller what is
/// about to come out of the speaker so it can recognise the echo of it in the
/// microphone.
#[derive(Debug)]
pub struct RenderPath {
    shared: Arc<VoiceProcessor>,
    accumulator: Option<FrameAccumulator>,
    device_rate: u32,
}

impl RenderPath {
    /// The sample rate this path was opened at.
    #[must_use]
    pub const fn device_rate(&self) -> u32 {
        self.device_rate
    }

    /// Show the canceller the samples being handed to the speaker.
    ///
    /// Call this on **every** output callback, including the ones that write
    /// silence while the jitter buffer refills. The canceller tracks the delay
    /// between this stream and the microphone; a gap in the reference looks
    /// like the delay changed and forces it to re-converge, which is audible as
    /// a burst of echo.
    ///
    /// Built without either audio processor there is no canceller to tell, so
    /// both the lock guard and the samples go unused — hence the attribute.
    #[cfg_attr(
        not(any(feature = "audio-proc", feature = "sonora-aec")),
        allow(unused_variables)
    )]
    pub fn analyze(&mut self, played: &[f32]) {
        let state = self.shared.read_state();

        #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
        if let State::Active { rate, backend } = &*state {
            if *rate != self.device_rate {
                return;
            }
            let Some(accumulator) = self.accumulator.as_mut() else {
                return;
            };

            accumulator.analyze(played, |frame| {
                #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
                backend.render(frame);
                #[cfg(feature = "audio-proc")]
                if let Err(e) = backend.analyze_render_frame(std::iter::once(frame)) {
                    log::debug!("Voice processing: render frame failed: {e}");
                }
            });
        }

        drop(state);
    }

    /// Discard the partial frame, for a stream restart.
    pub fn reset(&mut self) {
        if let Some(accumulator) = self.accumulator.as_mut() {
            accumulator.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NoiseLevel, VoiceProcessor, VoiceProcessorConfig};

    #[test]
    fn a_default_config_enables_nothing() {
        let config = VoiceProcessorConfig::default();
        assert!(!config.is_any_enabled());
        assert!(!config.echo_cancellation);
        assert_eq!(config.noise_level, NoiseLevel::Moderate);
    }

    #[test]
    fn the_desktop_preset_turns_on_the_things_the_softphone_advertises() {
        let config = VoiceProcessorConfig::desktop_default();
        assert!(config.echo_cancellation, "the marketing copy claims AEC");
        assert!(config.noise_suppression, "the marketing copy claims NS");
        assert!(config.is_any_enabled());
    }

    #[test]
    fn a_disabled_processor_never_reports_active() {
        let vp = VoiceProcessor::disabled();
        assert!(!vp.is_active());
        // Attaching both sides must not bring a disabled processor to life.
        let _capture = vp.capture_path(48_000);
        let _render = vp.render_path(48_000);
        assert!(!vp.is_active());
    }

    #[test]
    fn a_disabled_processor_passes_capture_audio_through_untouched() {
        let vp = VoiceProcessor::disabled();
        let mut capture = vp.capture_path(48_000);
        let input: Vec<f32> = (0..1000).map(|i| (i as f32) / 1000.0).collect();
        let out = capture.process(&input);
        assert_eq!(out.len(), input.len(), "nothing may be held back when off");
        assert_eq!(out, input.as_slice(), "samples must be unmodified");
    }

    #[test]
    fn render_analysis_is_harmless_when_disabled() {
        let vp = VoiceProcessor::disabled();
        let mut render = vp.render_path(48_000);
        render.analyze(&[0.5; 480]);
        render.analyze(&[]);
        render.reset();
        assert!(!vp.is_active());
    }

    #[test]
    fn mismatched_device_rates_disable_processing_rather_than_guess() {
        let vp = VoiceProcessor::new(VoiceProcessorConfig::desktop_default());
        let _capture = vp.capture_path(48_000);
        let _render = vp.render_path(16_000);
        assert!(
            !vp.is_active(),
            "two rates cannot share one canceller; it must refuse"
        );
    }

    #[test]
    fn an_unsupported_shared_rate_disables_processing() {
        let vp = VoiceProcessor::new(VoiceProcessorConfig::desktop_default());
        // 44.1 kHz frames evenly at 10 ms but the backend cannot accept it.
        let _capture = vp.capture_path(44_100);
        let _render = vp.render_path(44_100);
        assert!(!vp.is_active());
    }

    #[test]
    fn one_side_alone_does_not_start_processing() {
        let vp = VoiceProcessor::new(VoiceProcessorConfig::desktop_default());
        let mut capture = vp.capture_path(48_000);
        assert!(
            !vp.is_active(),
            "echo cancellation needs the render side too"
        );
        // And capture still works, unprocessed, while waiting.
        let input = [0.25_f32; 960];
        assert_eq!(capture.process(&input), input.as_slice());
    }

    /// Only meaningful with the backend compiled in; asserts the whole
    /// negotiation reaches `Active` for a realistic device pair.
    #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
    #[test]
    fn matching_supported_rates_start_the_backend() {
        let vp = VoiceProcessor::new(VoiceProcessorConfig::desktop_default());
        let _capture = vp.capture_path(48_000);
        let _render = vp.render_path(48_000);
        assert!(vp.is_active(), "48 kHz on both sides must negotiate");
    }

    /// The property that makes this safe to wire into a live call: whatever the
    /// processor does to the samples, it must not lose or invent any beyond the
    /// single frame it is allowed to hold back.
    #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
    #[test]
    fn capture_conserves_samples_within_one_frame() {
        let vp = VoiceProcessor::new(VoiceProcessorConfig::desktop_default());
        let mut capture = vp.capture_path(48_000);
        let mut render = vp.render_path(48_000);
        assert!(vp.is_active());

        let mut fed = 0_usize;
        let mut emitted = 0_usize;
        for chunk in [128_usize, 480, 1024, 17, 960] {
            render.analyze(&vec![0.0; chunk]);
            let input = vec![0.1_f32; chunk];
            emitted += capture.process(&input).len();
            fed += chunk;
            assert!(
                fed - emitted < 480,
                "more than one 10 ms frame is being held back"
            );
        }
    }

    /// Drive an echo-cancelling processor with a microphone signal that is a
    /// scaled copy of the speaker signal — pure echo, no near-end speech — and
    /// report (input energy, output energy) measured after convergence.
    ///
    /// `feed_reference` controls whether the canceller is actually shown the
    /// speaker signal. Passing `false` keeps every other part of the path
    /// identical — same backend, same framing, same buffers — and removes only
    /// the canceller's ability to do its job, which is what makes it a usable
    /// control.
    #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
    fn echo_energy(feed_reference: bool) -> (f64, f64) {
        let vp = VoiceProcessor::new(VoiceProcessorConfig {
            echo_cancellation: true,
            noise_suppression: false,
            noise_level: NoiseLevel::Moderate,
            gain_control: false,
            fixed_gain_db: None,
        });
        let mut capture = vp.capture_path(16_000);
        let mut render = vp.render_path(16_000);
        assert!(vp.is_active());

        let frame = 160_usize;
        let mut phase = 0.0_f32;
        let (mut energy_in, mut energy_out) = (0.0_f64, 0.0_f64);
        // AEC3 needs a few hundred ms to converge; measure only the tail.
        let (total_frames, measure_from) = (200, 150);

        for n in 0..total_frames {
            let far: Vec<f32> = (0..frame)
                .map(|_| {
                    phase += 0.15;
                    phase.sin() * 0.5
                })
                .collect();
            let near: Vec<f32> = far.iter().map(|s| s * 0.5).collect();

            if feed_reference {
                render.analyze(&far);
            } else {
                // The speaker is silent as far as the canceller knows, so the
                // tone in the microphone is near-end speech, not echo.
                render.analyze(&vec![0.0; frame]);
            }
            let out = capture.process(&near);

            if n >= measure_from {
                let energy =
                    |s: &[f32]| s.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>();
                energy_in += energy(&near);
                energy_out += energy(out);
            }
        }
        (energy_in, energy_out)
    }

    /// Echo cancellation must actually cancel.
    #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
    #[test]
    fn the_canceller_attenuates_a_synthetic_echo() {
        let (energy_in, energy_out) = echo_energy(true);
        assert!(energy_in > 0.0, "the test signal must carry energy");
        assert!(
            energy_out < energy_in * 0.5,
            "echo energy should drop by at least half after convergence \
             (in={energy_in:.4}, out={energy_out:.4})"
        );
    }

    #[cfg(feature = "sonora-aec")]
    #[test]
    fn sonora_capture_passes_through_during_stats_contention() {
        let backend = super::RustAudio::new(
            16000,
            VoiceProcessorConfig {
                echo_cancellation: true,
                ..Default::default()
            },
        );
        let stats_guard = backend.capture.lock().unwrap();
        let mut frame = [0.125; 160];
        backend.render(&frame);
        backend.process(&mut frame).unwrap();
        assert_eq!(frame.map(f32::to_bits), [0.125_f32.to_bits(); 160]);
        drop(stats_guard);
        backend.process(&mut frame).unwrap();
        assert!(frame.iter().all(|sample| sample.is_finite()));
    }

    #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
    #[test]
    fn render_backlog_is_cleared_on_restart() {
        let vp = VoiceProcessor::new(VoiceProcessorConfig {
            echo_cancellation: true,
            ..Default::default()
        });
        let _capture = vp.capture_path(48000);
        let mut render = vp.render_path(48000);
        for _ in 0..12 {
            render.analyze(&[0.25; 480]);
        }
        let pending = || {
            let state = vp.read_state();
            let super::State::Active { backend, .. } = &*state else {
                panic!("processor inactive")
            };
            backend.capture.lock().unwrap().1.try_iter().count()
        };
        assert_eq!(pending(), 8);
        render.analyze(&[0.25; 480]);
        let _render = vp.render_path(48000);
        assert_eq!(pending(), 0);
    }

    #[cfg(all(feature = "sonora-aec", not(feature = "audio-proc")))]
    #[test]
    fn delayed_broadband_echo_at_device_rates() {
        for rate in [16000, 48000] {
            for delay in [0, 4, 10] {
                let vp = VoiceProcessor::new(VoiceProcessorConfig {
                    echo_cancellation: true,
                    ..Default::default()
                });
                let mut capture = vp.capture_path(rate);
                let mut render = vp.render_path(rate);
                let len = rate as usize / 100;
                let mut history = std::collections::VecDeque::from(vec![vec![0.; len]; delay]);
                let mut seed = 1234u32;
                let mut input = 0.;
                let mut output = 0.;
                for n in 0..400 {
                    let far = (0..len)
                        .map(|_| {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            seed as i32 as f32 / i32::MAX as f32 * 0.4
                        })
                        .collect::<Vec<_>>();
                    render.analyze(&far);
                    history.push_back(far);
                    let mut near = history.pop_front().unwrap();
                    for v in &mut near {
                        *v *= 0.5;
                    }
                    let out = capture.process(&near);
                    assert_eq!(out.len(), len);
                    if n >= 300 {
                        let energy =
                            |x: &[f32]| x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
                        input += energy(&near);
                        output += energy(out);
                    }
                }
                assert!(
                    output < input * 0.5,
                    "{rate} Hz, {delay} frames: {output}/{input}"
                );
            }
        }
    }

    /// The control for [`the_canceller_attenuates_a_synthetic_echo`]. Without
    /// it, that test would still pass if the capture path were dropping or
    /// zeroing audio for some unrelated reason — this pins the attenuation on
    /// the canceller having seen the reference signal, which is the thing the
    /// [`RenderPath`](super::RenderPath) wiring exists to deliver.
    #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
    #[test]
    fn with_no_reference_signal_the_voice_survives() {
        let (energy_in, energy_out) = echo_energy(false);
        assert!(energy_in > 0.0);
        assert!(
            energy_out > energy_in * 0.7,
            "a canceller with a silent reference has no echo to remove and \
             must leave near-end speech alone (in={energy_in:.4}, out={energy_out:.4})"
        );
    }

    /// The voice agent's preset: cancel the echo of its own speech, suppress
    /// noise moderately, and apply a gentle fixed gain rather than an adaptive
    /// one that would pump on a phone line's level changes.
    #[test]
    fn the_telephony_agent_preset() {
        let config = VoiceProcessorConfig::telephony_agent();
        assert!(config.echo_cancellation);
        assert!(config.noise_suppression);
        assert_eq!(config.noise_level, NoiseLevel::Moderate);
        assert!(config.gain_control);
        assert_eq!(config.fixed_gain_db, Some(3));
        assert_eq!(VoiceProcessorConfig::TELEPHONY_RATE, 16_000);
    }

    #[test]
    fn a_disabled_processor_reports_no_echo_statistics() {
        let vp = VoiceProcessor::disabled();
        assert_eq!(vp.stats(), super::VoiceStats::default());
    }

    /// Two calls in one process must not share canceller state: one call's
    /// echo path adapting, or its audio, must not leak into the other.
    /// Interleaves both calls frame by frame, as concurrent calls would be.
    #[cfg(any(feature = "audio-proc", feature = "sonora-aec"))]
    #[test]
    fn two_processors_have_independent_state() {
        let echo_only = VoiceProcessorConfig {
            echo_cancellation: true,
            noise_suppression: false,
            noise_level: NoiseLevel::Moderate,
            gain_control: false,
            fixed_gain_db: None,
        };
        let a = VoiceProcessor::new(echo_only);
        let b = VoiceProcessor::new(echo_only);
        let (mut a_capture, mut a_render) = (a.capture_path(16_000), a.render_path(16_000));
        let (mut b_capture, mut b_render) = (b.capture_path(16_000), b.render_path(16_000));
        assert!(a.is_active() && b.is_active());

        let frame = 160_usize;
        let (mut phase_a, mut phase_b) = (0.0_f32, 0.0_f32);
        let (mut a_in, mut a_out, mut b_in, mut b_out) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
        let energy = |s: &[f32]| s.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>();
        // AEC3 needs a few hundred ms to converge, and on a pure tone drifts
        // after a few seconds; measure the same window as `echo_energy`.
        for n in 0..200 {
            // Call A: the microphone hears only the echo of A's speaker.
            let far: Vec<f32> = (0..frame)
                .map(|_| {
                    phase_a += 0.15;
                    phase_a.sin() * 0.5
                })
                .collect();
            let near_a: Vec<f32> = far.iter().map(|s| s * 0.5).collect();
            a_render.analyze(&far);
            let out_a = a_capture.process(&near_a).to_vec();

            // Call B: a silent speaker and a talking caller, at a different
            // pitch. If B shared A's state it would cancel B's caller as echo.
            let near_b: Vec<f32> = (0..frame)
                .map(|_| {
                    phase_b += 0.11;
                    phase_b.sin() * 0.25
                })
                .collect();
            b_render.analyze(&vec![0.0; frame]);
            let out_b = b_capture.process(&near_b).to_vec();

            if n >= 150 {
                a_in += energy(&near_a);
                a_out += energy(&out_a);
                b_in += energy(&near_b);
                b_out += energy(&out_b);
            }
        }
        assert!(
            a_out < a_in * 0.5,
            "A cancels its own echo (in={a_in:.3}, out={a_out:.3})"
        );
        assert!(
            b_out > b_in * 0.7,
            "B's caller survives (in={b_in:.3}, out={b_out:.3})"
        );
        assert!(a.stats().echo_return_loss_enhancement_db.is_some());
    }
}
