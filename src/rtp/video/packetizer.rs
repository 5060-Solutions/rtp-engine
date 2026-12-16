use super::{
    MAX_FRAME_BYTES, MAX_NALS, MAX_PACKETS, MAX_PAYLOAD, START, VideoError, check_pt, valid_nal,
};
use crate::rtp::RtpPacket;

/// A packetizer for one H.264 SSRC and negotiated packetization mode 1.
/// Small units are sent directly. Large ones are fragmented with FU-A.
/// The resulting packets are ready for pacing and optional SRTP protection.
#[derive(Debug)]
pub struct H264Packetizer {
    payload_type: u8,
    ssrc: u32,
    sequence: u16,
    budget: usize,
}

impl H264Packetizer {
    /// Choose a random initial sequence number and SSRC. The payload budget
    /// excludes the RTP header, extensions, SRTP tag and network headers.
    pub fn new(
        payload_type: u8,
        ssrc: u32,
        sequence: u16,
        max_payload: usize,
    ) -> Result<Self, VideoError> {
        check_pt(payload_type)?;
        if !(3..=MAX_PAYLOAD).contains(&max_payload) {
            return Err(VideoError::PayloadSize);
        }
        Ok(Self {
            payload_type,
            ssrc,
            sequence,
            budget: max_payload,
        })
    }

    /// Packetize one complete picture from raw NAL units without length fields
    /// or start codes. All packets carry the capture timestamp. Exactly one,
    /// the final packet, has its marker bit set. Errors consume no sequence numbers.
    pub fn packetize(
        &mut self,
        timestamp: u32,
        nals: &[&[u8]],
    ) -> Result<Vec<RtpPacket>, VideoError> {
        if nals.is_empty() {
            return Err(VideoError::InvalidNal);
        }
        if nals.len() > MAX_NALS {
            return Err(VideoError::FrameTooLarge);
        }
        let mut count = 0;
        let mut bytes = 0;
        for &nal in nals {
            if nal.len() < 2 || !valid_nal(nal[0]) {
                return Err(VideoError::InvalidNal);
            }
            if nal.len() > MAX_FRAME_BYTES {
                return Err(VideoError::FrameTooLarge);
            }
            bytes += START.len() + nal.len();
            count += if nal.len() <= self.budget {
                1
            } else {
                (nal.len() - 1).div_ceil(self.budget - 2)
            };
            if bytes > MAX_FRAME_BYTES || count > MAX_PACKETS {
                return Err(VideoError::FrameTooLarge);
            }
        }
        let mut packets = Vec::with_capacity(count);
        let mut emit = |payload| {
            let mut packet = RtpPacket::simple(
                self.payload_type,
                self.sequence,
                timestamp,
                self.ssrc,
                payload,
            );
            packet.header.marker = packets.len() + 1 == count;
            self.sequence = self.sequence.wrapping_add(1);
            packets.push(packet);
        };
        for &nal in nals {
            if nal.len() <= self.budget {
                emit(nal.to_vec());
                continue;
            }
            let fragments = nal[1..].chunks(self.budget - 2);
            let total = fragments.len();
            for (i, part) in fragments.enumerate() {
                let mut payload = Vec::with_capacity(part.len() + 2);
                let mut flags = nal[0] & 31;
                if i == 0 {
                    flags |= 0x80;
                }
                if i + 1 == total {
                    flags |= 0x40;
                }
                payload.extend_from_slice(&[(nal[0] & 0xe0) | 0x1c, flags]);
                payload.extend_from_slice(part);
                emit(payload);
            }
        }
        Ok(packets)
    }

    /// Packetize one Annex B access unit with three- or four-byte start codes.
    /// AVCC length prefixes must be removed by the caller.
    pub fn packetize_annex_b(
        &mut self,
        timestamp: u32,
        data: &[u8],
    ) -> Result<Vec<RtpPacket>, VideoError> {
        if data.len() > MAX_FRAME_BYTES {
            return Err(VideoError::FrameTooLarge);
        }
        let mut nals = Vec::new();
        let mut start = None;
        let mut zeros = 0;
        for (i, byte) in data.iter().copied().enumerate() {
            match byte {
                0 => zeros += 1,
                1 if zeros >= 2 => {
                    if let Some(from) = start {
                        if nals.len() >= MAX_NALS {
                            return Err(VideoError::FrameTooLarge);
                        }
                        nals.push(&data[from..i - zeros]);
                    }
                    start = Some(i + 1);
                    zeros = 0;
                }
                _ if start.is_none() => return Err(VideoError::InvalidNal),
                _ => zeros = 0,
            }
        }
        let from = start.ok_or(VideoError::InvalidNal)?;
        nals.push(&data[from..data.len() - zeros]);
        self.packetize(timestamp, &nals)
    }
}
