use super::h264::{H264Frame, H264Picture};
use super::vp8::{Vp8Frame, Vp8Picture};
use super::{MAX_PACKETS, MAX_PAYLOAD, VideoError, check_pt, feedback};
use crate::rtp::{RtpHeader, RtpPacket, RtpView};
use std::time::Duration;

const WINDOW: u16 = 32;
const REORDER: Duration = Duration::from_millis(30);
const STALE: Duration = Duration::from_millis(250);
const PLI_INTERVAL: Duration = Duration::from_millis(500);

/// Counters for one source, reset when a new receiver is created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoStats {
    /// Complete pictures emitted.
    pub frames: u64,
    /// Sequence numbers missing when the reorder window closed.
    pub lost_packets: u64,
    /// Late or duplicate packets discarded.
    pub late_packets: u64,
    /// Malformed RTP or unsupported video packetization.
    pub invalid_packets: u64,
    /// Datagrams with a different SSRC or payload type.
    pub other_stream: u64,
    /// Damaged or dependent pictures skipped, excluding entirely missing frames.
    pub dropped_frames: u64,
    /// Picture Loss Indications returned to the caller.
    pub plis: u64,
}

// Payload-specific work remains in the codec modules. RTP ordering, memory
// and time limits, stream selection, statistics and PLI policy are shared.
pub(super) trait Assembly: Default {
    type Frame;
    fn append_payload(&mut self, payload: &[u8]) -> Option<()>;
    fn finish(self, timestamp: u32) -> Option<(Self::Frame, bool)>;

    // Some formats have an explicit start-of-picture bit, allowing an
    // intact refresh immediately after a gap to be accepted.
    fn starts_picture(_payload: &[u8]) -> bool {
        false
    }
}

struct Picture<A> {
    timestamp: u32,
    started: Duration,
    packets: usize,
    assembly: A,
}

struct Pending {
    sequence: u16,
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
    arrived: Duration,
}

struct Receiver<A> {
    pt: u8,
    ssrc: u32,
    next: Option<u16>,
    pending: Vec<Pending>,
    current: Option<Picture<A>>,
    discarded: Option<u32>,
    waiting_for_keyframe: bool,
    last_pli: Option<Duration>,
    stats: VideoStats,
}

impl<A: Assembly> Receiver<A> {
    fn new(payload_type: u8, ssrc: u32) -> Result<Self, VideoError> {
        check_pt(payload_type)?;
        Ok(Self {
            pt: payload_type,
            ssrc,
            next: None,
            pending: Vec::new(),
            current: None,
            discarded: None,
            waiting_for_keyframe: true,
            last_pli: None,
            stats: VideoStats::default(),
        })
    }

    fn push_rtp(&mut self, data: &[u8], now: Duration) -> Vec<A::Frame> {
        if data.len() <= 65_507
            && let Some(view) = RtpView::parse(data)
        {
            // The assembler uses only the fixed fields. Keep extensions
            // and CSRCs borrowed and let the view validate padding once.
            let mut header =
                RtpHeader::new(view.payload_type, view.sequence, view.timestamp, view.ssrc);
            header.marker = view.marker;
            return self.receive(&header, view.payload, now);
        }
        self.stats.invalid_packets += 1;
        Vec::new()
    }

    fn receive(&mut self, h: &RtpHeader, mut payload: &[u8], now: Duration) -> Vec<A::Frame> {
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
    fn poll(&mut self, now: Duration) -> Vec<A::Frame> {
        let mut frames = Vec::new();
        self.expire(now);
        self.drain(now, &mut frames);
        frames
    }

    fn drain(&mut self, now: Duration, frames: &mut Vec<A::Frame>) {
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
                if let Some(current) = &self.current {
                    self.drop_picture(current.timestamp);
                } else if A::starts_picture(&packet.payload) {
                    self.waiting_for_keyframe = true;
                } else {
                    self.drop_picture(packet.timestamp);
                }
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
        self.waiting_for_keyframe = true;
    }

    fn consume(
        &mut self,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        now: Duration,
        frames: &mut Vec<A::Frame>,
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
            packets: 0,
            assembly: A::default(),
        });
        picture.packets += 1;
        if picture.packets > MAX_PACKETS || picture.assembly.append_payload(payload).is_none() {
            self.stats.invalid_packets += 1;
            self.drop_picture(timestamp);
            return;
        }
        if !marker {
            return;
        }
        let Some((frame, keyframe)) = self
            .current
            .take()
            .and_then(|p| p.assembly.finish(timestamp))
        else {
            self.stats.invalid_packets += 1;
            self.drop_picture(timestamp);
            return;
        };
        if self.waiting_for_keyframe && !keyframe {
            self.drop_picture(timestamp);
            return;
        }
        self.waiting_for_keyframe = false;
        self.stats.frames += 1;
        frames.push(frame);
    }

    fn take_pli(&mut self, reporter_ssrc: u32, now: Duration) -> Option<[u8; 12]> {
        if !self.waiting_for_keyframe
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
}

// The public types expose the same operations with different output frames.
// Keep codec internals out of the public API and off the heap.
macro_rules! receiver {
    ($name:ident, $assembly:ty, $frame:ty, $summary:literal) => {
        #[doc=$summary]
        ///
        /// In-order packets are processed immediately. Gaps wait at most
        /// 32 packets or 30 ms given regular [`Self::poll`] calls. This
        /// type starts no task, socket, device or decoder.
        pub struct $name(Receiver<$assembly>);

        impl $name {
            /// Wait for a keyframe at startup. Construct a fresh receiver
            /// after an SSRC switch or a sender sequence reset.
            pub fn new(payload_type: u8, ssrc: u32) -> Result<Self, VideoError> {
                Receiver::new(payload_type, ssrc).map(Self)
            }

            /// Accept a decrypted RTP datagram. Use elapsed time from the
            /// same monotonic origin for all methods. A single arrival may
            /// release several pictures from the reorder buffer.
            pub fn push_rtp(&mut self, data: &[u8], now: Duration) -> Vec<$frame> {
                self.0.push_rtp(data, now)
            }

            /// Accept a parsed RTP packet, including any padding.
            pub fn push(&mut self, packet: &RtpPacket, now: Duration) -> Vec<$frame> {
                self.0.receive(&packet.header, &packet.payload, now)
            }

            /// Drive gap and partial-frame timeouts while traffic is quiet.
            pub fn poll(&mut self, now: Duration) -> Vec<$frame> {
                self.0.poll(now)
            }

            /// Whether the decoder needs a refresh before dependent frames are safe.
            pub fn needs_keyframe(&self) -> bool {
                self.0.waiting_for_keyframe
            }

            /// Signal a decoder failure. Skip dependent frames until a keyframe.
            pub fn request_keyframe(&mut self) {
                self.0.waiting_for_keyframe = true;
            }

            /// Return a rate-limited RTCP Picture Loss Indication (RFC 4585).
            /// Use only if negotiated. Include the PLI in compound RTCP unless
            /// reduced-size RTCP is enabled. Apply SRTCP afterwards.
            pub fn take_pli(&mut self, reporter_ssrc: u32, now: Duration) -> Option<[u8; 12]> {
                self.0.take_pli(reporter_ssrc, now)
            }

            /// Snapshot cumulative transport counters.
            pub fn stats(&self) -> VideoStats {
                self.0.stats
            }
        }
    };
}

receiver!(
    H264Receiver,
    H264Picture,
    H264Frame,
    "Receive one H.264 stream in non-interleaved mode (single NAL, STAP-A and FU-A)."
);
receiver!(
    Vp8Receiver,
    Vp8Picture,
    Vp8Frame,
    "Receive one VP8 stream and strip its RFC 7741 payload descriptors."
);
