use super::receiver::Assembly;
use super::{
    MAX_FRAME_BYTES, MAX_NALS, MAX_PACKETS, MAX_PAYLOAD, START, VideoError, check_pt, valid_nal,
};
use super::{Output, VideoBatch};
use crate::rtp::{RtpHeader, RtpPacket};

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
        let mut batch = VideoBatch::default();
        self.packetize_into(timestamp, nals, &mut batch)?;
        Ok(batch.packets)
    }

    /// As [`Self::packetize`], borrowing the result from a reusable batch.
    pub fn packetize_into<'a>(
        &mut self,
        timestamp: u32,
        nals: &[&[u8]],
        batch: &'a mut VideoBatch,
    ) -> Result<&'a [RtpPacket], VideoError> {
        batch.prepare();
        let out = Output {
            packets: &mut batch.packets,
            retained: &mut batch.retained,
        };
        let count = self.write_units(timestamp, nals.iter().copied(), out)?;
        Ok(&batch.packets[..count])
    }

    fn write_units<'a>(
        &mut self,
        timestamp: u32,
        nals: impl ExactSizeIterator<Item = &'a [u8]> + Clone,
        mut out: Output<'_>,
    ) -> Result<usize, VideoError> {
        if nals.len() == 0 {
            return Err(VideoError::InvalidNal);
        }
        if nals.len() > MAX_NALS {
            return Err(VideoError::FrameTooLarge);
        }
        let mut count = 0;
        let mut bytes = 0;
        for nal in nals.clone() {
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
        out.packets
            .reserve_exact(count.saturating_sub(out.packets.len()));
        let mut index = 0;
        let mut emit = |prefix: &[u8], body: &[u8]| {
            let mut header = RtpHeader::new(self.payload_type, self.sequence, timestamp, self.ssrc);
            header.marker = index + 1 == count;
            out.write(index, header, prefix, body);
            index += 1;
            self.sequence = self.sequence.wrapping_add(1);
        };
        for nal in nals {
            if nal.len() <= self.budget {
                emit(&[], nal);
                continue;
            }
            let fragments = nal[1..].chunks(self.budget - 2);
            let total = fragments.len();
            for (i, part) in fragments.enumerate() {
                let mut flags = nal[0] & 31;
                if i == 0 {
                    flags |= 0x80;
                }
                if i + 1 == total {
                    flags |= 0x40;
                }
                emit(&[(nal[0] & 0xe0) | 0x1c, flags], part);
            }
        }
        Ok(count)
    }

    /// Packetize one Annex B access unit with three- or four-byte start codes.
    /// AVCC length prefixes must be removed by the caller.
    pub fn packetize_annex_b(
        &mut self,
        timestamp: u32,
        data: &[u8],
    ) -> Result<Vec<RtpPacket>, VideoError> {
        let mut batch = VideoBatch::default();
        self.packetize_annex_b_into(timestamp, data, &mut batch)?;
        Ok(batch.packets)
    }

    /// As [`Self::packetize_annex_b`], retaining packet and NAL storage.
    /// The input is needed only during this call.
    pub fn packetize_annex_b_into<'a>(
        &mut self,
        timestamp: u32,
        data: &[u8],
        batch: &'a mut VideoBatch,
    ) -> Result<&'a [RtpPacket], VideoError> {
        if data.len() > MAX_FRAME_BYTES {
            return Err(VideoError::FrameTooLarge);
        }
        batch.prepare();
        let ranges = &mut batch.ranges;
        ranges.clear();
        let first = data
            .iter()
            .position(|&x| x != 0)
            .ok_or(VideoError::InvalidNal)?;
        if first < 2 || data[first] != 1 {
            return Err(VideoError::InvalidNal);
        }
        let mut from = first + 1;
        // Skip arbitrary coded bytes in bulk. Only 00 00 01 ends a unit.
        // An emulation prevention byte in 00 00 03 01 stays in the payload.
        for i in memchr::memchr_iter(1, data).filter(|&i| i > first) {
            if i < from + 2 || data[i - 2..i] != [0, 0] {
                continue;
            }
            if ranges.len() >= MAX_NALS - 1 {
                return Err(VideoError::FrameTooLarge);
            }
            ranges.push(unit_range(data, from, i - 2));
            from = i + 1;
        }
        ranges.push(unit_range(data, from, data.len()));
        let nals = ranges.iter().map(|range| &data[range.clone()]);
        let out = Output {
            packets: &mut batch.packets,
            retained: &mut batch.retained,
        };
        let count = self.write_units(timestamp, nals, out)?;
        Ok(&batch.packets[..count])
    }
}

// Zero bytes before a start code or the end of the access unit are padding.
fn unit_range(data: &[u8], from: usize, mut end: usize) -> std::ops::Range<usize> {
    while end > from && data[end - 1] == 0 {
        end -= 1;
    }
    from..end
}

/// One complete access unit, ready for a decoder. Codec setup (SPS/PPS)
/// must arrive in-band or be supplied by the negotiated session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H264Frame {
    /// Capture time in 90 kHz ticks on this stream's RTP clock.
    pub timestamp: u32,
    /// NAL units with four-byte Annex B start codes.
    pub annex_b: Vec<u8>,
    /// The picture contains an instantaneous decoder refresh (IDR) slice.
    pub is_idr: bool,
}

#[derive(Default)]
pub(super) struct H264Picture {
    bytes: Vec<u8>,
    fragment: Option<(u8, usize)>,
    nals: usize,
    idr: bool,
    slice: bool,
}

impl H264Picture {
    fn append(&mut self, data: &[u8]) -> Option<()> {
        if data.len() > MAX_FRAME_BYTES - self.bytes.len() {
            return None;
        }
        self.bytes.extend_from_slice(data);
        Some(())
    }
    fn start(&mut self, header: u8) -> Option<()> {
        if self.fragment.is_some() || !valid_nal(header) || self.nals >= MAX_NALS {
            return None;
        }
        self.nals += 1;
        self.idr |= header & 31 == 5;
        self.slice |= (1..=5).contains(&(header & 31));
        self.append(&START)?;
        self.append(&[header])
    }
    fn whole(&mut self, nal: &[u8]) -> Option<()> {
        if nal.len() < 2 {
            return None;
        }
        self.start(nal[0])?;
        self.append(&nal[1..])
    }
}

impl Assembly for H264Picture {
    type Frame = H264Frame;

    fn append_payload(&mut self, payload: &[u8]) -> Option<()> {
        let first = *payload.first()?;
        if first & 0x80 != 0 {
            return None;
        }
        match first & 31 {
            1..=23 => self.whole(payload),
            24 if payload.len() > 1 => {
                // STAP-A carries a 16-bit length before each complete NAL.
                let mut rest = &payload[1..];
                while !rest.is_empty() {
                    let n = usize::from(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?));
                    self.whole(rest.get(2..2 + n)?)?;
                    rest = &rest[2 + n..];
                }
                Some(())
            }
            28 if payload.len() >= 2 => {
                // FU-A may carry an empty fragment (RFC 6184 section 5.8).
                let start = payload[1] & 128 != 0;
                let end = payload[1] & 64 != 0;
                let header = (first & 0xe0) | (payload[1] & 31);
                if start && end {
                    return None;
                }
                if start {
                    self.start(header)?;
                    self.fragment = Some((header, self.bytes.len()));
                } else if self.fragment.map(|f| f.0) != Some(header) {
                    return None;
                }
                self.append(&payload[2..])?;
                if end {
                    // Empty fragments are legal, but a complete NAL cannot
                    // consist of just its header.
                    if self.bytes.len() == self.fragment.take()?.1 {
                        return None;
                    }
                }
                Some(())
            }
            _ => None,
        }
    }

    fn finish(self, timestamp: u32) -> Option<(H264Frame, bool)> {
        if self.fragment.is_some() || !self.slice {
            return None;
        }
        Some((
            H264Frame {
                timestamp,
                annex_b: self.bytes,
                is_idr: self.idr,
            },
            self.idr,
        ))
    }
}
