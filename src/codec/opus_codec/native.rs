//! Rust backend for mono Opus RTP payloads.
#![forbid(unsafe_code)]

use super::{
    AudioDecoder, AudioEncoder, BITRATE_BPS, CodecType, EXPECTED_LOSS_PERCENT, Error,
    MAX_DECODED_SAMPLES, OPUS_RATE, Result, validate_bitrate,
};
use kodecs_opus::{Application, Bandwidth, Decoder, Encoder, InbandFec, Mapping, Signal, packet};

fn codec_error(e: kodecs_opus::Error) -> Error {
    Error::codec(format!("Opus: {e}"))
}

/// Rust Opus encoder. Uses the same 48 kHz PCM and RTP clock as libopus.
pub struct RustOpusEncoder {
    inner: Box<Encoder>,
}

impl RustOpusEncoder {
    /// Start with the engine's voice settings and adaptive Opus mode selection.
    pub fn new() -> Result<Self> {
        Self::with_bitrate(BITRATE_BPS)
    }

    /// Set a target in bits per second. Actual packet sizes can vary.
    pub fn with_bitrate(bps: u32) -> Result<Self> {
        validate_bitrate(bps)?;
        let mut inner = Encoder::new(OPUS_RATE, 1, Application::Voip).map_err(codec_error)?;
        inner.set_bitrate(bps).map_err(codec_error)?;
        inner.set_signal(Signal::Voice).map_err(codec_error)?;
        inner.set_complexity(10).map_err(codec_error)?;
        inner.set_inband_fec(InbandFec::On);
        inner
            .set_packet_loss_perc(EXPECTED_LOSS_PERCENT)
            .map_err(codec_error)?;
        Ok(Self {
            inner: Box::new(inner),
        })
    }

    /// Wideband speech profile for SILK inside Opus. The RTP clock remains
    /// 48 kHz. Short frames below 10 ms require CELT and are still allowed.
    pub fn wideband_speech() -> Result<Self> {
        let mut encoder = Self::with_bitrate(16_000)?;
        encoder.inner.set_max_bandwidth(Bandwidth::Wide);
        Ok(encoder)
    }
}

impl AudioEncoder for RustOpusEncoder {
    fn encode(&mut self, pcm: &[i16], output: &mut Vec<u8>) -> usize {
        if !matches!(pcm.len(), 120 | 240 | 480 | 960 | 1920 | 2880) {
            return 0;
        }
        let mut packet = [0; 4000];
        match self.inner.encode(pcm, &mut packet) {
            Ok(n) => {
                output.extend_from_slice(&packet[..n]);
                pcm.len()
            }
            Err(e) => {
                log::error!("Opus encode: {e}");
                0
            }
        }
    }

    fn set_opus_packet_loss(&mut self, percent: u8) -> Result<()> {
        if percent > 100 {
            return Err(Error::invalid_parameter("Opus loss must be 0..=100"));
        }
        self.inner
            .set_packet_loss_perc(percent)
            .map_err(codec_error)
    }

    fn set_opus_complexity(&mut self, level: u8) -> Result<()> {
        self.inner.set_complexity(level).map_err(codec_error)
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
    inner: Box<Decoder>,
}

impl RustOpusDecoder {
    /// Decode to 48 kHz mono.
    pub fn new() -> Result<Self> {
        let inner = Decoder::new(OPUS_RATE, &Mapping::family0(1).map_err(codec_error)?)
            .map_err(codec_error)?;
        Ok(Self {
            inner: Box::new(inner),
        })
    }
}

impl AudioDecoder for RustOpusDecoder {
    fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) {
        let Ok(frame) = packet::samples(packet, OPUS_RATE) else {
            return;
        };
        if !(1..=MAX_DECODED_SAMPLES).contains(&frame) {
            return;
        }
        let start = out.len();
        out.resize(start + frame, 0);
        match self.inner.decode(packet, &mut out[start..]) {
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
        let start = out.len();
        out.resize(start + n, 0);
        let dst = &mut out[start..];
        let result = if let Some(p) = next.filter(|p| !p.is_empty()) {
            self.inner
                .decode_fec(p, dst)
                .or_else(|_| self.inner.decode(&[], dst))
        } else {
            self.inner.decode(&[], dst)
        };
        out.truncate(start + result.unwrap_or(0));
    }

    fn codec_type(&self) -> CodecType {
        CodecType::Opus
    }
}

impl std::fmt::Debug for RustOpusEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustOpusEncoder")
            .field("rate", &OPUS_RATE)
            .field("bitrate_bps", &self.inner.bitrate())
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
