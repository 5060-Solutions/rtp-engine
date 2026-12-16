use super::{
    MAX_FRAME_BYTES, MAX_NALS, MAX_PACKETS, MAX_PAYLOAD, START, VideoError, check_pt, feedback,
    valid_nal,
};
use crate::rtp::{RtpHeader, RtpPacket, parse_rtp};
use std::time::Duration;

const WINDOW: u16 = 32;
const REORDER: Duration = Duration::from_millis(30);
const STALE: Duration = Duration::from_millis(250);
const PLI_INTERVAL: Duration = Duration::from_millis(500);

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

/// Counters for one source, reset when a new receiver is created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoStats {
    /// Complete pictures emitted.
    pub frames: u64,
    /// Sequence numbers missing when the reorder window closed.
    pub lost_packets: u64,
    /// Late or duplicate packets discarded.
    pub late_packets: u64,
    /// Malformed RTP or unsupported H.264 packetization.
    pub invalid_packets: u64,
    /// Datagrams with a different SSRC or payload type.
    pub other_stream: u64,
    /// Damaged or dependent pictures skipped, excluding entirely missing frames.
    pub dropped_frames: u64,
    /// Picture Loss Indications returned to the caller.
    pub plis: u64,
}

#[derive(Default)]
struct Picture {
    timestamp: u32,
    started: Duration,
    bytes: Vec<u8>,
    fragment: Option<(u8, usize)>,
    packets: usize,
    nals: usize,
    idr: bool,
    slice: bool,
}

impl Picture {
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
    fn push(&mut self, payload: &[u8]) -> Option<()> {
        self.packets += 1;
        let first = *payload.first()?;
        if self.packets > MAX_PACKETS || first & 0x80 != 0 {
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
}

struct Pending {
    sequence: u16,
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
    arrived: Duration,
}

/// Non-blocking receiver for one negotiated H.264 stream. Single NAL, STAP-A
/// and FU-A packets are supported. In-order packets are processed immediately.
/// Gaps wait at most 32 packets or 30 ms given regular [`Self::poll`] calls.
/// No task, socket, device or decoder is started by this type.
pub struct H264Receiver {
    pt: u8,
    ssrc: u32,
    next: Option<u16>,
    pending: Vec<Pending>,
    current: Option<Picture>,
    discarded: Option<u32>,
    waiting_for_idr: bool,
    last_pli: Option<Duration>,
    stats: VideoStats,
}

impl H264Receiver {
    /// Start at a stream boundary, waiting for an IDR. Construct a fresh
    /// receiver after an SSRC switch or a sender sequence reset.
    pub fn new(payload_type: u8, ssrc: u32) -> Result<Self, VideoError> {
        check_pt(payload_type)?;
        Ok(Self {
            pt: payload_type,
            ssrc,
            next: None,
            pending: Vec::new(),
            current: None,
            discarded: None,
            waiting_for_idr: true,
            last_pli: None,
            stats: VideoStats::default(),
        })
    }

    /// Receive a decrypted RTP datagram. Supply elapsed time from the same
    /// monotonic origin to all methods. One arrival may release several pictures.
    pub fn push_rtp(&mut self, data: &[u8], now: Duration) -> Vec<H264Frame> {
        if data.len() <= 65_507
            && let Some((header, payload)) = parse_rtp(data)
        {
            return self.receive(&header, payload, now);
        }
        self.stats.invalid_packets += 1;
        Vec::new()
    }

    /// Receive a parsed RTP packet, including padding when its header says so.
    pub fn push(&mut self, packet: &RtpPacket, now: Duration) -> Vec<H264Frame> {
        self.receive(&packet.header, &packet.payload, now)
    }

    fn receive(&mut self, h: &RtpHeader, mut payload: &[u8], now: Duration) -> Vec<H264Frame> {
        if h.ssrc != self.ssrc || h.payload_type != self.pt {
            self.stats.other_stream += 1;
            return Vec::new();
        }
        if h.version != 2 || payload.len() > MAX_PAYLOAD || payload.is_empty() {
            self.stats.invalid_packets += 1;
            return Vec::new();
        }
        if h.padding {
            let n = usize::from(payload[payload.len() - 1]);
            if n == 0 || n >= payload.len() {
                self.stats.invalid_packets += 1;
                return Vec::new();
            }
            payload = &payload[..payload.len() - n];
        }
        let next = *self.next.get_or_insert(h.sequence);
        let distance = h.sequence.wrapping_sub(next);
        let mut frames = Vec::new();
        self.expire(now);
        if distance == 0 {
            self.next = Some(next.wrapping_add(1));
            self.consume(h.timestamp, h.marker, payload, now, &mut frames);
        } else if distance >= 0x8000 || self.pending.iter().any(|p| p.sequence == h.sequence) {
            self.stats.late_packets += 1;
        } else {
            self.pending.push(Pending {
                sequence: h.sequence,
                timestamp: h.timestamp,
                marker: h.marker,
                payload: payload.to_vec(),
                arrived: now,
            });
        }
        self.drain(now, &mut frames);
        frames
    }

    /// Drive gap and partial-frame timeouts while traffic is quiet.
    pub fn poll(&mut self, now: Duration) -> Vec<H264Frame> {
        let mut frames = Vec::new();
        self.expire(now);
        self.drain(now, &mut frames);
        frames
    }

    fn drain(&mut self, now: Duration, frames: &mut Vec<H264Frame>) {
        while let Some(next) = self.next {
            let Some((i, packet)) = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, p)| p.sequence.wrapping_sub(next))
            else {
                break;
            };
            let gap = packet.sequence.wrapping_sub(next);
            if gap > 0 {
                if !self.pending.iter().any(|p| {
                    p.sequence.wrapping_sub(next) >= WINDOW
                        || now.saturating_sub(p.arrived) >= REORDER
                }) {
                    break;
                }
                self.stats.lost_packets += u64::from(gap);
                // A missing fragment taints its picture. With no active
                // picture the missing packet could be the next one's start.
                let damaged = self
                    .current
                    .as_ref()
                    .map_or(packet.timestamp, |p| p.timestamp);
                self.drop_picture(damaged);
            }
            let packet = self.pending.swap_remove(i);
            self.next = Some(packet.sequence.wrapping_add(1));
            self.consume(
                packet.timestamp,
                packet.marker,
                &packet.payload,
                now,
                frames,
            );
        }
    }

    fn expire(&mut self, now: Duration) {
        if let Some(p) = &self.current
            && now.saturating_sub(p.started) >= STALE
        {
            self.drop_picture(p.timestamp);
        }
    }

    fn drop_picture(&mut self, timestamp: u32) {
        if self.discarded != Some(timestamp) {
            self.stats.dropped_frames += 1;
        }
        self.discarded = Some(timestamp);
        self.current = None;
        self.waiting_for_idr = true;
    }

    fn consume(
        &mut self,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        now: Duration,
        frames: &mut Vec<H264Frame>,
    ) {
        if self.discarded == Some(timestamp) {
            return;
        }
        if let Some(current) = &self.current
            && current.timestamp != timestamp
        {
            self.drop_picture(current.timestamp);
        }
        self.discarded = None;
        let picture = self.current.get_or_insert_with(|| Picture {
            timestamp,
            started: now,
            ..Picture::default()
        });
        if picture.push(payload).is_none() || (marker && picture.fragment.is_some()) {
            self.stats.invalid_packets += 1;
            self.drop_picture(timestamp);
            return;
        }
        if !marker {
            return;
        }
        let Some(picture) = self.current.take() else {
            return;
        };
        if !picture.slice || (self.waiting_for_idr && !picture.idr) {
            self.drop_picture(timestamp);
            return;
        }
        self.waiting_for_idr = false;
        self.stats.frames += 1;
        frames.push(H264Frame {
            timestamp,
            annex_b: picture.bytes,
            is_idr: picture.idr,
        });
    }

    /// Whether the decoder needs a refresh before dependent frames are safe.
    pub fn needs_keyframe(&self) -> bool {
        self.waiting_for_idr
    }

    /// Signal an external decoder failure. Skip dependent frames until an IDR.
    pub fn request_keyframe(&mut self) {
        self.waiting_for_idr = true;
    }

    /// Return a rate-limited RTCP Picture Loss Indication (RFC 4585).
    /// Call only if PLI feedback was negotiated. Add to a scheduled compound
    /// RTCP packet unless reduced-size RTCP is in use. Apply SRTCP afterwards.
    pub fn take_pli(&mut self, reporter_ssrc: u32, now: Duration) -> Option<[u8; 12]> {
        if !self.waiting_for_idr
            || self
                .last_pli
                .is_some_and(|t| now.saturating_sub(t) < PLI_INTERVAL)
        {
            return None;
        }
        self.last_pli = Some(now);
        self.stats.plis += 1;
        Some(feedback::pli(reporter_ssrc, self.ssrc))
    }

    /// Snapshot cumulative transport counters.
    pub fn stats(&self) -> VideoStats {
        self.stats
    }
}
