//! VP8 payload format for RTP, RFC 7741 sections 4.2 and 4.3.

use super::{MAX_FRAME_BYTES, MAX_PACKETS, MAX_PAYLOAD, VideoError, check_pt, receiver::Assembly};
use super::{Output, VideoBatch};
use crate::rtp::{RtpHeader, RtpPacket};

// X and I, followed by the long form of the picture identifier.
const DESCRIPTOR_LEN: usize = 4;
const FRAME_TAG: usize = 3;
const PICTURE_MASK: u16 = 0x7fff;

/// One complete encoded VP8 picture. Pass `data` directly to a VP8
/// decoder. There is no RTP descriptor or IVF file header in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vp8Frame {
    /// Capture time on this stream's 90 kHz RTP clock.
    pub timestamp: u32,
    /// The original VP8 bitstream, including the uncompressed frame tag.
    pub data: Vec<u8>,
    /// True for an independently decodable VP8 keyframe.
    pub is_keyframe: bool,
    /// Optional 7-bit or 15-bit PictureID from the payload descriptor.
    pub picture_id: Option<u16>,
}

/// Packetize complete, encoded VP8 pictures according to RFC 7741.
///
/// Each packet includes a 15-bit PictureID. The sender uses PID 0 for all
/// fragments, the single-partition signaling allowed by RFC 7741 section 4.2.
/// The application owns the encoder, packet pacing and any SRTP protection.
#[derive(Debug)]
pub struct Vp8Packetizer {
    payload_type: u8,
    ssrc: u32,
    sequence: u16,
    picture_id: u16,
    capacity: usize,
}

impl Vp8Packetizer {
    /// Choose a random SSRC and initial sequence number. The payload budget
    /// includes the four-byte VP8 descriptor and must fit the three-byte
    /// frame tag. Allow separately for headers, extensions and any SRTP tag.
    pub fn new(
        payload_type: u8,
        ssrc: u32,
        sequence: u16,
        max_payload: usize,
    ) -> Result<Self, VideoError> {
        check_pt(payload_type)?;
        if !(DESCRIPTOR_LEN + FRAME_TAG..=MAX_PAYLOAD).contains(&max_payload) {
            return Err(VideoError::PayloadSize);
        }
        Ok(Self {
            payload_type,
            ssrc,
            sequence,
            picture_id: rand::random::<u16>() & PICTURE_MASK,
            capacity: max_payload - DESCRIPTOR_LEN,
        })
    }

    /// Split one raw VP8 picture. The final packet carries the RTP marker.
    /// A failed call consumes neither sequence numbers nor a PictureID.
    pub fn packetize(
        &mut self,
        timestamp: u32,
        frame: &[u8],
    ) -> Result<Vec<RtpPacket>, VideoError> {
        let mut batch = VideoBatch::default();
        self.packetize_into(timestamp, frame, &mut batch)?;
        Ok(batch.packets)
    }

    /// As [`Self::packetize`], borrowing the packets from a reusable batch.
    pub fn packetize_into<'a>(
        &mut self,
        timestamp: u32,
        frame: &[u8],
        batch: &'a mut VideoBatch,
    ) -> Result<&'a [RtpPacket], VideoError> {
        let count = frame.len().div_ceil(self.capacity);
        if frame.len() > MAX_FRAME_BYTES || count > MAX_PACKETS {
            return Err(VideoError::FrameTooLarge);
        }
        inspect_frame(frame).ok_or(VideoError::InvalidVp8)?;
        let id = (self.picture_id | 0x8000).to_be_bytes();
        batch.prepare();
        let mut out = Output {
            packets: &mut batch.packets,
            retained: &mut batch.retained,
        };
        out.packets
            .reserve_exact(count.saturating_sub(out.packets.len()));
        for (i, chunk) in frame.chunks(self.capacity).enumerate() {
            // Extended control, start of partition only on the first packet.
            let descriptor = [if i == 0 { 0x90 } else { 0x80 }, 0x80, id[0], id[1]];
            let mut header = RtpHeader::new(self.payload_type, self.sequence, timestamp, self.ssrc);
            header.marker = i + 1 == count;
            out.write(i, header, &descriptor, chunk);
            self.sequence = self.sequence.wrapping_add(1);
        }
        self.picture_id = (self.picture_id + 1) & PICTURE_MASK;
        Ok(&batch.packets[..count])
    }
}

// Validate the fixed frame header and the size of the first partition.
// Entropy-coded content and decoder limits remain the decoder's job.
fn inspect_frame(frame: &[u8]) -> Option<bool> {
    let [a, b, c, ..] = *frame else {
        return None;
    };
    if a & 0x08 != 0 {
        return None;
    } // Bitstream versions 4..7 are reserved.
    let is_keyframe = a & 1 == 0;
    let first = (u32::from_le_bytes([a, b, c, 0]) >> 5) as usize;
    let header = if is_keyframe {
        if frame.get(3..6)? != [0x9d, 0x01, 0x2a] {
            return None;
        }
        let dimensions = frame.get(6..10)?;
        for pair in dimensions.as_chunks::<2>().0 {
            // The upper two bits are a scaling code.
            let pixels = u16::from_le_bytes(*pair) & 0x3fff;
            if pixels == 0 {
                return None;
            }
        }
        10
    } else {
        FRAME_TAG
    };
    (first > 0 && first <= frame.len() - header).then_some(is_keyframe)
}

struct Fragment<'a> {
    start: bool,
    partition: u8,
    picture_id: Option<u16>,
    bytes: &'a [u8],
}

impl<'a> Fragment<'a> {
    fn parse(payload: &'a [u8]) -> Option<Self> {
        let (&flags, mut bytes) = payload.split_first()?;
        let mut picture_id = None;
        if flags & 0x80 != 0 {
            let (&ext, fields) = bytes.split_first()?;
            bytes = fields;
            // I, L, T and K. Reserved bits are ignored by receivers.
            if ext & 0x80 != 0 {
                let (&id, rest) = bytes.split_first()?;
                bytes = rest;
                picture_id = Some(if id & 0x80 == 0 {
                    u16::from(id)
                } else {
                    let (&low, rest) = bytes.split_first()?;
                    bytes = rest;
                    u16::from_be_bytes([id, low]) & PICTURE_MASK
                });
            }
            if ext & 0x40 != 0 {
                // TL0PICIDX requires TID.
                if ext & 0x20 == 0 {
                    return None;
                }
                bytes = bytes.get(1..)?;
            }
            // TID/Y and KEYIDX share a single octet even when both are set.
            if ext & 0x30 != 0 {
                bytes = bytes.get(1..)?;
            }
        }
        if bytes.is_empty() {
            return None;
        }
        Some(Self {
            start: flags & 0x10 != 0,
            partition: flags & 0x07,
            picture_id,
            bytes,
        })
    }

    fn first(&self) -> bool {
        self.start && self.partition == 0
    }
}

#[derive(Default)]
pub(super) struct Vp8Picture {
    bytes: Vec<u8>,
    picture_id: Option<u16>,
    partition: u8,
}

impl Assembly for Vp8Picture {
    type Frame = Vp8Frame;
    fn starts_picture(payload: &[u8]) -> bool {
        Fragment::parse(payload).is_some_and(|f| f.first())
    }
    fn append_payload(&mut self, payload: &[u8]) -> Option<()> {
        let fragment = Fragment::parse(payload)?;
        if self.bytes.is_empty() {
            if !fragment.first() || fragment.bytes.len() < FRAME_TAG {
                return None;
            }
        } else if fragment.partition < self.partition
            || (fragment.partition == self.partition && fragment.start)
        {
            return None;
        }
        if let Some(id) = fragment.picture_id
            && *self.picture_id.get_or_insert(id) != id
        {
            return None;
        }
        if fragment.bytes.len() > MAX_FRAME_BYTES - self.bytes.len() {
            return None;
        }
        self.partition = fragment.partition;
        self.bytes.extend_from_slice(fragment.bytes);
        Some(())
    }

    fn finish(self, timestamp: u32) -> Option<(Vp8Frame, bool)> {
        let is_keyframe = inspect_frame(&self.bytes)?;
        Some((
            Vp8Frame {
                timestamp,
                data: self.bytes,
                is_keyframe,
                picture_id: self.picture_id,
            },
            is_keyframe,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_id_wraps_once_per_picture() {
        let mut tx = Vp8Packetizer::new(97, 123, 42, 7).unwrap();
        tx.picture_id = PICTURE_MASK;
        let inter = [0x31, 0, 0, 1, 2, 3, 4];
        let packets = tx.packetize(0, &inter).unwrap();
        assert_eq!(packets.len(), 3);
        for p in packets {
            assert_eq!(&p.payload[2..4], &[0xff, 0xff]);
        }
        assert!(tx.packetize(0, &[]).is_err());
        let next = tx.packetize(3000, &inter).unwrap();
        assert_eq!(&next[0].payload[2..4], &[0x80, 0x00]);
        assert_eq!(next[0].header.sequence, 45);
    }
}
