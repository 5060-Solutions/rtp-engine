//! Rust backend for mono Opus RTP payloads.
#![forbid(unsafe_code)]

use super::{
    AudioDecoder, AudioEncoder, BITRATE_BPS, CodecType, EXPECTED_LOSS_PERCENT, Error,
    MAX_DECODED_SAMPLES, OPUS_RATE, Result, validate_bitrate,
};
use opura::{
    Bandwidth,
    celt::input::InputRate,
    encoder::{
        EncodeOptions, PacketSize,
        control::{Application, Controls, Fec, Signal},
    },
    silk::{decoder::PcmChannels, resampler::OutputRate},
};

/// Rust Opus encoder. Uses the same 48 kHz PCM and RTP clock as libopus.
pub struct RustOpusEncoder {
    inner: Box<opura::encoder::OpusEncoder>,
    options: EncodeOptions,
}

impl RustOpusEncoder {
    /// Start with the engine's voice settings and adaptive Opus mode selection.
    pub fn new() -> Result<Self> {
        Self::with_bitrate(BITRATE_BPS)
    }

    /// Set a target in bits per second. Actual packet sizes can vary.
    pub fn with_bitrate(bps: u32) -> Result<Self> {
        validate_bitrate(bps)?;
        let inner =
            opura::encoder::OpusEncoder::with_application(InputRate::Khz48, 1, Application::Voip)
                .map_err(|e| Error::codec(format!("Rust Opus encoder: {e}")))?;
        let options = EncodeOptions {
            bitrate: bps,
            controls: Controls {
                application: Application::Voip,
                signal: Signal::Voice,
                complexity: 10,
                fec: Fec::Enabled,
                loss_percent: EXPECTED_LOSS_PERCENT,
                ..Default::default()
            },
            ..Default::default()
        };
        Ok(Self {
            inner: Box::new(inner),
            options,
        })
    }

    /// Wideband speech profile for SILK inside Opus. The RTP clock remains
    /// 48 kHz. Short frames below 10 ms require CELT and are still allowed.
    pub fn wideband_speech() -> Result<Self> {
        let mut encoder = Self::with_bitrate(16_000)?;
        encoder.options.controls.max_bandwidth = Bandwidth::Wideband;
        Ok(encoder)
    }
}

impl AudioEncoder for RustOpusEncoder {
    fn encode(&mut self, pcm: &[i16], output: &mut Vec<u8>) -> usize {
        let size = match pcm.len() {
            120 => PacketSize::Ms2_5,
            240 => PacketSize::Ms5,
            480 => PacketSize::Ms10,
            960 => PacketSize::Ms20,
            1920 => PacketSize::Ms40,
            2880 => PacketSize::Ms60,
            _ => return 0,
        };
        let limit = if pcm.len() <= 960 { 1276 } else { 4000 };
        match self.inner.encode_packet(size, pcm, limit, self.options) {
            Ok(packet) => {
                output.extend_from_slice(packet.as_bytes());
                pcm.len()
            }
            Err(e) => {
                log::error!("Rust Opus encode: {e}");
                0
            }
        }
    }

    fn set_opus_complexity(&mut self, level: u8) -> Result<()> {
        if level > 10 {
            return Err(Error::invalid_parameter("Opus complexity must be 0..=10"));
        }
        self.options.controls.complexity = level;
        Ok(())
    }

    fn payload_type(&self) -> u8 {
        111
    }
    fn codec_type(&self) -> CodecType {
        CodecType::Opus
    }
}

/// Rust Opus decoder for SILK, hybrid and CELT packets.
pub struct RustOpusDecoder {
    inner: Box<opura::decoder::OpusDecoder>,
}

impl RustOpusDecoder {
    /// Decode to 48 kHz mono.
    pub fn new() -> Result<Self> {
        let inner = opura::decoder::OpusDecoder::new(OutputRate::Khz48, PcmChannels::Mono)
            .map_err(|e| Error::codec(format!("Rust Opus decoder: {e}")))?;
        Ok(Self {
            inner: Box::new(inner),
        })
    }
}

impl AudioDecoder for RustOpusDecoder {
    fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) {
        let Ok(parsed) = opura::Packet::parse(packet) else {
            return;
        };
        let frame = usize::from(parsed.duration_samples());
        if !(1..=MAX_DECODED_SAMPLES).contains(&frame) {
            return;
        }
        let start = out.len();
        out.resize(start + frame, 0);
        match self.inner.decode_into(packet, &mut out[start..]) {
            Ok(n) => out.truncate(start + n),
            Err(e) => {
                out.truncate(start);
                log::error!("Rust Opus decode: {e}");
            }
        }
    }

    fn conceal_loss(&mut self, samples: usize, next: Option<&[u8]>, out: &mut Vec<i16>) {
        let n = samples.min(MAX_DECODED_SAMPLES);
        if n == 0 || !n.is_multiple_of(120) {
            return;
        }
        let duration = n as u16;
        let recovered = next
            .filter(|p| !p.is_empty())
            .and_then(|p| self.inner.decode_fec(p, duration).ok());
        if let Some(audio) = recovered.or_else(|| self.inner.conceal_samples(duration).ok()) {
            out.extend_from_slice(audio.samples());
        }
    }

    fn codec_type(&self) -> CodecType {
        CodecType::Opus
    }
}

impl std::fmt::Debug for RustOpusEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustOpusEncoder")
            .field("rate", &OPUS_RATE)
            .field("bitrate_bps", &self.options.bitrate)
            .finish()
    }
}

impl std::fmt::Debug for RustOpusDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustOpusDecoder")
            .field("rate", &OPUS_RATE)
            .finish()
    }
}
