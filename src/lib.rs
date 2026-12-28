//! # rtp-engine
//!
//! Real-time audio, H.264 and VP8 transport over RTP and RTCP. Applications
//! supply signaling, negotiated media parameters, routing and key exchange.
//!
//! - Use [`MediaSession`] with the `device` feature for microphone and
//!   speaker audio. Reserve a port pair with [`RtpSockets`] before signaling.
//! - Enable `stream` for a headless `stream::MediaStream` on a Tokio task or
//!   `stream::StreamCore` with your own clock and packet I/O.
//! - Enable `video` for H.264 and VP8 packetization and reassembly
//!   in `rtp::video`.
//!   The caller supplies the camera, encoder, decoder and display.
//! - Work with [`codec`], [`rtp`], [`jitter`] and [`resample`] independently
//!   in any build. For encrypted media, enable `srtp` and supply directional keys.
//!
//! ## One packet, two clocks
//!
//! G.722 audio uses a 16 kHz PCM rate and an 8 kHz RTP clock. Derive
//! each quantity from the codec to keep the stream on time.
//!
//! ```
//! use rtp_engine::CodecType;
//!
//! let codec = CodecType::G722;
//! assert_eq!(codec.pcm_samples_per_packet(), 320);
//! assert_eq!(codec.rtp_ticks_per_packet(), 160);
//! ```
//!
//! The defaults include CPAL devices, SRTP support and Rust Opus.
//! The optional `opus-libopus` backend requires CMake. Desktop echo cancellation is opt-in via `audio-proc` or experimental `sonora-aec`.
//! For feature combinations, native dependencies and runnable local examples,
//! see the [project guide](https://github.com/5060-Solutions/rtp-engine#quick-start).

#![warn(missing_docs)]
#![warn(rustdoc::missing_crate_level_docs)]

pub mod audio_proc;
#[cfg(feature = "device")]
mod audio_tap;
pub mod codec;
pub mod error;
pub mod jitter;
pub mod ports;
pub mod rtp;
pub mod stun;
pub mod tone;

#[cfg(feature = "srtp")]
pub mod srtp;

#[cfg(feature = "device")]
pub mod device;

#[cfg(feature = "stream")]
pub mod stream;

#[cfg(feature = "device")]
pub use device::{
    AudioDevice, AudioDevices, list_all_devices, list_input_devices, list_output_devices,
};

pub mod recorder;
pub mod resample;
mod session;
#[cfg(any(feature = "device", test))]
mod tx_health;

// Re-exports for convenience
#[cfg(feature = "device")]
pub use audio_tap::{AudioTapFrame, AudioTapReceiver, AudioTapResampler, AudioTapSource};
pub use codec::CodecType;
pub use error::{Error, Result};
pub use jitter::{JitterBuffer, JitterConfig, JitterMode, JitterStats};
pub use ports::RtpSockets;
pub use recorder::{CallRecorder, RecorderHandle, generate_recording_filename};
pub use resample::{f32_to_i16, i16_to_f32, resample_linear, resample_linear_i16};
pub use rtp::{RemoteReport, RtpStats, RxDiagnostics, RxQualitySnapshot, TxHealth};
pub use session::MediaSession;
pub use stun::{
    DEFAULT_STUN_SERVERS, StunResult, discover as stun_discover, discover_public_address,
};
pub use tone::ToneSpec;

#[cfg(feature = "srtp")]
pub use srtp::SrtpContext;

// Exercise the README snippets without duplicating the guide in rustdoc.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_examples {}
