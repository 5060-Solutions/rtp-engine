//! Rust backend for mono Opus RTP payloads.
use super::{
    AudioDecoder, AudioEncoder, BITRATE_BPS, CodecType, EXPECTED_LOSS_PERCENT, Error,
    MAX_DECODED_SAMPLES, OPUS_RATE, Result, VALID_FRAME_LENGTHS, validate_bitrate,
};
use opus1::{Application, Bandwidth, Bitrate, Channels, InbandFec, SampleRate, Signal};

/// Rust Opus encoder. Uses the same 48 kHz PCM and RTP clock as libopus.
pub struct RustOpusEncoder {
    inner: Box<opus1::OpusEncoder>,
}

impl RustOpusEncoder {
    /// Start with the engine's voice settings and adaptive Opus mode selection.
    pub fn new() -> Result<Self> {
        Self::with_bitrate(BITRATE_BPS)
    }

    /// Set a target in bits per second. Actual packet sizes can vary.
    pub fn with_bitrate(bps: u32) -> Result<Self> {
        validate_bitrate(bps)?;
        let mut inner = Box::new(
            opus1::OpusEncoder::new(SampleRate::Hz48000, Channels::Mono, Application::Voip)
                .map_err(|e| Error::codec(format!("Rust Opus encoder: {e}")))?,
        );
        inner
            .set_bitrate(Bitrate::BitsPerSecond(bps.try_into().map_err(|_| {
                Error::invalid_parameter("Opus bitrate cannot be zero")
            })?));
        inner.set_signal(Signal::Voice);
        inner
            .set_complexity(10)
            .map_err(|e| Error::codec(format!("Rust Opus complexity: {e}")))?;
        inner.set_inband_fec(InbandFec::On);
        inner
            .set_packet_loss_perc(EXPECTED_LOSS_PERCENT)
            .map_err(|e| Error::codec(format!("Rust Opus packet loss: {e}")))?;
        Ok(Self { inner })
    }

    /// Wideband speech profile for SILK inside Opus. The RTP clock remains
    /// 48 kHz. Short frames below 10 ms require CELT and are still allowed.
    pub fn wideband_speech() -> Result<Self> {
        let mut encoder = Self::with_bitrate(16_000)?;
        encoder.inner.set_max_bandwidth(Bandwidth::Wideband);
        Ok(encoder)
    }
}

impl AudioEncoder for RustOpusEncoder {
    fn encode(&mut self, pcm: &[i16], output: &mut Vec<u8>) -> usize {
        if !VALID_FRAME_LENGTHS.contains(&pcm.len()) {
            return 0;
        }
        let mut packet = [0; 4000];
        match self.inner.encode_i16(pcm, pcm.len(), &mut packet) {
            Ok(n) => {
                output.extend_from_slice(&packet[..n]);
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
        self.inner
            .set_complexity(level)
            .map_err(|e| Error::codec(format!("Rust Opus complexity: {e}")))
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
    inner: Box<opus1::OpusDecoder>,
}

impl RustOpusDecoder {
    /// Decode to 48 kHz mono.
    pub fn new() -> Result<Self> {
        let inner = opus1::OpusDecoder::new(SampleRate::Hz48000, Channels::Mono)
            .map_err(|e| Error::codec(format!("Rust Opus decoder: {e}")))?;
        Ok(Self {
            inner: Box::new(inner),
        })
    }

    fn run(&mut self, packet: &[u8], frame: usize, fec: bool, out: &mut Vec<i16>) {
        let start = out.len();
        out.resize(start + frame, 0);
        let result = if fec {
            self.inner.decode_fec_i16(packet, frame, &mut out[start..])
        } else {
            self.inner.decode_i16(packet, frame, &mut out[start..])
        };
        match result {
            Ok(n) => out.truncate(start + n),
            Err(e) => {
                out.truncate(start);
                log::error!("Rust Opus decode: {e}");
            }
        }
    }
}

impl AudioDecoder for RustOpusDecoder {
    fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) {
        if let Ok(n @ 1..=MAX_DECODED_SAMPLES) = self.inner.nb_samples(packet) {
            self.run(packet, n, false, out);
        }
    }

    fn conceal_loss(&mut self, samples: usize, next: Option<&[u8]>, out: &mut Vec<i16>) {
        let n = samples.min(MAX_DECODED_SAMPLES);
        if n == 0 || !n.is_multiple_of(120) {
            return;
        }
        let packet = next.unwrap_or_default();
        self.run(packet, n, !packet.is_empty(), out);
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
