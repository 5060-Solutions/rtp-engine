//! H.264 non-interleaved mode ([RFC 6184]) and VP8 ([RFC 7741]) over RTP.
//!
//! Each endpoint provides a negotiated dynamic payload type, a separate
//! video SSRC and a monotonic clock. Feed the receiver authenticated RTP
//! **after** removing SRTP protection. The caller owns pacing, sockets,
//! compression, camera permissions and rendering.
//!
//! [RFC 7741]: https://www.rfc-editor.org/rfc/rfc7741
//! [RFC 6184]: https://www.rfc-editor.org/rfc/rfc6184

mod feedback;
mod h264;
mod receiver;
mod vp8;

pub use feedback::{SenderClock, contains_pli};
pub use h264::{H264Frame, H264Packetizer};
pub use receiver::{H264Receiver, VideoStats, Vp8Receiver};
pub use vp8::{Vp8Frame, Vp8Packetizer};

use std::time::Duration;

/// H.264 and VP8 use a 90 kHz RTP clock independent of the camera frame rate.
pub const CLOCK_RATE: u32 = 90_000;

/// Maximum picture size, including Annex B start codes for H.264.
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_PACKETS: usize = 4096;
const MAX_NALS: usize = 1024;
const MAX_PAYLOAD: usize = 65_507 - 12;
const START: [u8; 4] = [0, 0, 0, 1];

/// Derive an RTP timestamp from a capture offset measured from a common
/// origin. Round once per frame to avoid accumulating fractional frame error.
/// The 32-bit counter wraps naturally. Choose a random initial timestamp.
pub fn video_timestamp(initial: u32, elapsed: Duration) -> u32 {
    let ticks = (elapsed.as_nanos() * u128::from(CLOCK_RATE) + 500_000_000) / 1_000_000_000;
    initial.wrapping_add(ticks as u32)
}

/// Configuration and packetization errors. Network receive errors are
/// accounted for in [`VideoStats`] so one bad packet cannot hide a good frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VideoError {
    /// A dynamic payload type from 96 to 127 is required.
    #[error("video requires a dynamic payload type in 96..=127")]
    PayloadType,
    /// Payload budget excludes RTP, transport and security headers.
    #[error("invalid RTP payload size")]
    PayloadSize,
    /// The input must contain complete elementary-stream NAL units.
    #[error("invalid H.264 NAL unit or access unit")]
    InvalidNal,
    /// A VP8 picture must have a complete, valid uncompressed frame header.
    #[error("invalid VP8 frame header or first partition length")]
    InvalidVp8,
    /// Per-picture memory or packet limits were exceeded.
    #[error("video frame exceeds its size or packet limit")]
    FrameTooLarge,
}

fn valid_nal(header: u8) -> bool {
    header & 0x80 == 0 && (1..=23).contains(&(header & 31))
}

fn check_pt(pt: u8) -> Result<(), VideoError> {
    if (96..=127).contains(&pt) {
        Ok(())
    } else {
        Err(VideoError::PayloadType)
    }
}
