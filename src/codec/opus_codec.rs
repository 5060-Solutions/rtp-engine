//! Opus codec implementation.
//!
//! Opus runs at 48 kHz, and so does this codec: the encoder takes 48 kHz PCM
//! and the decoder produces it. The media path resamples between the device
//! rate and 48 kHz, so Opus carries full-band audio rather than being
//! squeezed through the 8 kHz the telephone codecs use.
//!
//! VoIP defaults to a 32 kbit/s target with in-band FEC requested. SILK and
//! hybrid packets may include recovery data for the preceding frame.
//!
//! The default `opus` backend uses kodecs-opus. With `opus-libopus`,
//! `opusic-c` / `opusic-sys` build the reference library
//! (1.6) from source on every platform. It was `audiopus`, whose bundled copy
//! predated what CMake 4 will configure and which linked whatever system
//! libopus a platform had where one was installed.

use super::{AudioDecoder, AudioEncoder, CodecType};
use crate::error::{Error, Result};

/// The sample rate Opus works at, which is also its RTP clock.
const OPUS_RATE: u32 = 48_000;

/// Default target bitrate for mono speech.
const BITRATE_BPS: u32 = 32_000;

fn validate_bitrate(bps: u32) -> Result<()> {
    if !(6_000..=510_000).contains(&bps) {
        return Err(Error::invalid_parameter(
            "Opus bitrate must be 6000..=510000",
        ));
    }
    Ok(())
}

/// Expected loss for the encoder's adaptive FEC decision.
const EXPECTED_LOSS_PERCENT: u8 = 10;

/// Largest frame Opus can return for one packet: 120 ms at 48 kHz.
const MAX_DECODED_SAMPLES: usize = 5760;

/// Frame lengths Opus accepts at 48 kHz: 2.5, 5, 10, 20, 40 and 60 ms.
#[cfg(feature = "opus-libopus")]
const VALID_FRAME_LENGTHS: [usize; 6] = [120, 240, 480, 960, 1920, 2880];

#[cfg(feature = "opus-libopus")]
mod reference;
#[cfg(feature = "opus-libopus")]
pub use reference::{OpusDecoder, OpusEncoder};

#[cfg(feature = "opus")]
mod native;
#[cfg(feature = "opus")]
pub use native::{RustOpusDecoder, RustOpusEncoder};
// Cargo features are additive. An explicit libopus request overrides the default.
#[cfg(all(feature = "opus", not(feature = "opus-libopus")))]
pub use native::{RustOpusDecoder as OpusDecoder, RustOpusEncoder as OpusEncoder};

#[cfg(test)]
mod tests {
    use super::*;

    /// One 20 ms frame of a 440 Hz tone at 48 kHz, 960 samples.
    fn tone_frame(offset: usize) -> Vec<i16> {
        (offset..offset + 960)
            .map(|i| {
                let t = i as f64 / f64::from(OPUS_RATE);
                (f64::sin(2.0 * std::f64::consts::PI * 440.0 * t) * 16000.0) as i16
            })
            .collect()
    }

    /// libopus is the bundled 1.6 build, not whatever a system package had.
    #[test]
    #[cfg(feature = "opus-libopus")]
    fn libopus_is_1_6() {
        let v = opusic_c::version();
        assert!(v.contains("1.6"), "libopus {v}");
    }

    #[test]
    fn test_opus_encoder_creation() {
        let encoder = OpusEncoder::new();
        assert!(encoder.is_ok());
    }

    #[test]
    fn test_opus_decoder_creation() {
        let decoder = OpusDecoder::new();
        assert!(decoder.is_ok());
    }

    /// A 960-sample frame in gives a 960-sample frame back: no resampling
    /// happens inside the codec any more.
    #[test]
    fn test_opus_roundtrip() {
        let mut encoder = OpusEncoder::new().unwrap();
        let mut decoder = OpusDecoder::new().unwrap();

        let input = tone_frame(0);
        let mut encoded = Vec::new();
        let consumed = encoder.encode(&input, &mut encoded);
        assert_eq!(consumed, 960);
        assert_ne!(encoded, [] as [u8; 0]);

        let mut decoded = Vec::new();
        decoder.decode(&encoded, &mut decoded);
        assert_eq!(decoded.len(), 960);
    }

    /// The codec agrees with `CodecType` on its rate and packet size.
    #[test]
    fn opus_frame_matches_codec_type_packet_size() {
        assert_eq!(CodecType::Opus.pcm_rate(), OPUS_RATE);
        assert_eq!(CodecType::Opus.pcm_samples_per_packet(), 960);
    }

    /// An input that is not a whole Opus frame is refused — nothing written,
    /// nothing consumed, no panic — rather than handed to libopus, which
    /// would reject it, or trimmed, which would skew the timestamp.
    #[test]
    fn encode_refuses_a_non_frame_length_without_panicking() {
        let mut encoder = OpusEncoder::new().unwrap();
        for len in [1usize, 160, 959, 961, 1000] {
            let input = vec![0i16; len];
            let mut encoded = Vec::new();
            let consumed = encoder.encode(&input, &mut encoded);
            assert_eq!(consumed, 0, "{} samples should be refused", len);
            assert!(encoded.is_empty(), "{} samples should write nothing", len);
        }
        // Empty input is simply nothing to do.
        let mut encoded = Vec::new();
        assert_eq!(encoder.encode(&[], &mut encoded), 0);
        assert_eq!(encoded, [] as [u8; 0]);
    }

    /// Packet-loss concealment produces a full frame of audio, and after a
    /// run of real frames it is not silence: the decoder extrapolates.
    #[test]
    fn conceal_loss_without_fec_extrapolates_a_frame() {
        let mut encoder = OpusEncoder::new().unwrap();
        let mut decoder = OpusDecoder::new().unwrap();

        for n in 0..10 {
            let mut encoded = Vec::new();
            encoder.encode(&tone_frame(n * 960), &mut encoded);
            let mut decoded = Vec::new();
            decoder.decode(&encoded, &mut decoded);
        }

        let mut concealed = Vec::new();
        decoder.conceal_loss(960, None, &mut concealed);
        assert_eq!(concealed.len(), 960);
        assert!(
            concealed.iter().any(|&s| s != 0),
            "PLC after a tone should not be silence"
        );
    }

    /// With the next packet in hand, the lost frame is rebuilt from its
    /// in-band FEC copy, and still yields exactly one frame.
    #[test]
    fn conceal_loss_with_fec_recovers_a_frame_from_the_next_packet() {
        let mut encoder = OpusEncoder::new().unwrap();
        let mut decoder = OpusDecoder::new().unwrap();

        let mut packets = Vec::new();
        for n in 0..12 {
            let mut encoded = Vec::new();
            encoder.encode(&tone_frame(n * 960), &mut encoded);
            packets.push(encoded);
        }
        for pkt in &packets[..10] {
            let mut decoded = Vec::new();
            decoder.decode(pkt, &mut decoded);
        }

        // Packet 10 is lost; packet 11 has arrived.
        let mut recovered = Vec::new();
        decoder.conceal_loss(960, Some(&packets[11]), &mut recovered);
        assert_eq!(recovered.len(), 960);
        assert!(recovered.iter().any(|&s| s != 0));

        // The stream then continues with the packet that carried the FEC.
        let mut next = Vec::new();
        decoder.decode(&packets[11], &mut next);
        assert_eq!(next.len(), 960);
    }
}
