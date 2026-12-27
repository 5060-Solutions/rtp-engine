use super::{
    AudioDecoder, AudioEncoder, BITRATE_BPS, CodecType, EXPECTED_LOSS_PERCENT, Error,
    MAX_DECODED_SAMPLES, OPUS_RATE, Result, VALID_FRAME_LENGTHS, validate_bitrate,
};

/// Opus encoder: 48 kHz mono in, Opus packets out.
pub struct OpusEncoder {
    encoder: opusic_c::Encoder,
    bitrate_bps: u32,
}

impl OpusEncoder {
    /// Create a new Opus encoder.
    pub fn new() -> Result<Self> {
        Self::with_bitrate(BITRATE_BPS)
    }

    /// Set a target in bits per second. Actual packet sizes can vary.
    pub fn with_bitrate(bitrate_bps: u32) -> Result<Self> {
        validate_bitrate(bitrate_bps)?;
        let mut encoder = opusic_c::Encoder::new(
            opusic_c::Channels::Mono,
            opusic_c::SampleRate::Hz48000,
            opusic_c::Application::Voip,
        )
        .map_err(|e| Error::codec(format!("Opus encoder init: {:?}", e)))?;

        encoder
            .set_bitrate(opusic_c::Bitrate::Value(bitrate_bps))
            .map_err(|e| Error::codec(format!("Opus set bitrate: {:?}", e)))?;
        encoder
            .set_signal(opusic_c::Signal::Voice)
            .map_err(|e| Error::codec(format!("Opus set signal: {:?}", e)))?;
        encoder
            .set_inband_fec(opusic_c::InbandFec::Mode1)
            .map_err(|e| Error::codec(format!("Opus set FEC: {:?}", e)))?;
        encoder
            .set_packet_loss(EXPECTED_LOSS_PERCENT)
            .map_err(|e| Error::codec(format!("Opus set loss: {:?}", e)))?;

        Ok(Self {
            encoder,
            bitrate_bps,
        })
    }
}

impl AudioEncoder for OpusEncoder {
    /// Encode one Opus frame of 48 kHz PCM.
    ///
    /// `pcm` must be exactly one of the frame lengths Opus accepts (960 for
    /// the 20 ms packets the session sends). Any other length is refused —
    /// nothing is written and 0 is returned — because libopus would reject
    /// it and the alternative, encoding a prefix and dropping the rest,
    /// desynchronises the RTP timestamp from the audio.
    fn encode(&mut self, pcm: &[i16], output: &mut Vec<u8>) -> usize {
        if !VALID_FRAME_LENGTHS.contains(&pcm.len()) {
            if !pcm.is_empty() {
                log::warn!(
                    "Opus encode: {} samples is not a valid 48 kHz frame length, dropped",
                    pcm.len()
                );
            }
            return 0;
        }

        let mut encoded = [0u8; 4000];
        match self
            .encoder
            // opusic-c represents opus_int16 as u16. Signed and unsigned
            // words have the same layout. Borrow the original PCM storage.
            .encode_to_slice(bytemuck::cast_slice(pcm), &mut encoded)
        {
            Ok(len) => {
                output.extend_from_slice(&encoded[..len]);
                pcm.len()
            }
            Err(e) => {
                log::error!("Opus encode error: {:?}", e);
                0
            }
        }
    }

    fn set_opus_packet_loss(&mut self, percent: u8) -> Result<()> {
        if percent > 100 {
            return Err(Error::invalid_parameter("Opus loss must be 0..=100"));
        }
        self.encoder
            .set_packet_loss(percent)
            .map_err(|e| Error::codec(format!("Opus loss: {e:?}")))
    }

    fn set_opus_complexity(&mut self, level: u8) -> Result<()> {
        if level > 10 {
            return Err(Error::invalid_parameter("Opus complexity must be 0..=10"));
        }
        self.encoder
            .set_complexity(level)
            .map_err(|e| Error::codec(format!("Opus complexity: {e:?}")))
    }

    fn payload_type(&self) -> u8 {
        111
    }

    fn codec_type(&self) -> CodecType {
        CodecType::Opus
    }
}

impl std::fmt::Debug for OpusEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusEncoder")
            .field("rate", &OPUS_RATE)
            .field("bitrate_bps", &self.bitrate_bps)
            .finish()
    }
}

/// Opus decoder: Opus packets in, 48 kHz mono PCM out.
pub struct OpusDecoder {
    decoder: opusic_c::Decoder,
}

impl OpusDecoder {
    /// Create a new Opus decoder.
    pub fn new() -> Result<Self> {
        let decoder =
            opusic_c::Decoder::new(opusic_c::Channels::Mono, opusic_c::SampleRate::Hz48000)
                .map_err(|e| Error::codec(format!("Opus decoder init: {:?}", e)))?;

        Ok(Self { decoder })
    }

    /// Run the decoder once and append what it produced.
    ///
    /// `packet` is `None` for packet-loss concealment, in which case `frame`
    /// is how many samples to synthesise. With `fec` set, `packet` is the
    /// packet *after* the lost one and libopus decodes the redundant copy of
    /// the lost frame that it carries, falling back to PLC if there is none.
    fn run(&mut self, packet: Option<&[u8]>, frame: usize, fec: bool, output: &mut Vec<i16>) {
        let start = output.len();
        let frame = frame.min(MAX_DECODED_SAMPLES);
        // An empty packet is a lost one to libopus: it conceals `frame` samples.
        let packet = packet.unwrap_or(&[]);

        output.resize(start + frame, 0);
        let storage = bytemuck::cast_slice_mut(&mut output[start..]);
        match self.decoder.decode_to_slice(packet, storage, fec) {
            Ok(samples) => output.truncate(start + samples),
            Err(e) => {
                output.truncate(start);
                log::error!("Opus decode error: {:?}", e);
            }
        }
    }
}

impl AudioDecoder for OpusDecoder {
    fn decode(&mut self, encoded: &[u8], output: &mut Vec<i16>) {
        if encoded.is_empty() {
            return;
        }
        // Size normal packets to their actual duration. For FEC and PLC
        // the caller supplies the duration of the missing frame instead.
        match self.decoder.get_nb_samples(encoded) {
            Ok(samples) if samples > 0 && samples <= MAX_DECODED_SAMPLES => {
                self.run(Some(encoded), samples, false, output);
            }
            _ => log::error!("Invalid Opus packet duration"),
        }
    }

    /// Fill in a lost packet: from the FEC data in the next packet when it
    /// is already here, otherwise from the decoder's own concealment, which
    /// extrapolates the last good frame instead of dropping to silence.
    fn conceal_loss(&mut self, samples: usize, next_packet: Option<&[u8]>, output: &mut Vec<i16>) {
        match next_packet {
            Some(next) if !next.is_empty() => self.run(Some(next), samples, true, output),
            _ => self.run(None, samples, false, output),
        }
    }

    fn codec_type(&self) -> CodecType {
        CodecType::Opus
    }
}

impl std::fmt::Debug for OpusDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusDecoder")
            .field("rate", &OPUS_RATE)
            .finish()
    }
}
