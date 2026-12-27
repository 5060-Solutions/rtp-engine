//! A headless media stream for one call: PCM frames in and out over a socket
//! the caller owns, with no audio device and no threads.
//!
//! [`MediaSession`](crate::MediaSession) is built for a softphone: it opens
//! the microphone and speaker and runs a thread for each. A server answering
//! many calls has neither, and wants every call on its own async task. This
//! is that shape:
//!
//! - [`MediaStream::recv_frame`] waits for the next event: 20 ms of decoded
//!   PCM at the codec's own rate (every 20 ms once audio has started, as
//!   received, concealed or silence), a DTMF digit, or a report that no RTP
//!   has arrived for a while.
//! - [`MediaStream::send_frame`] encodes and sends 20 ms of PCM, or the next
//!   packet of a queued DTMF digit in its place.
//! - [`MediaStream::rtcp_tick`] sends a sender report; [`MediaStream::stats`]
//!   reports counters.
//!
//! All the packet handling lives in [`StreamCore`], which does no I/O and
//! takes the time as a parameter, so it can be tested and fuzzed exactly.
//!
//! # Trust
//!
//! The stream sends to the address the SDP named until it learns where the
//! media really comes from (symmetric RTP), but it only learns that from a
//! packet it can trust: under SRTP, any packet that authenticated; without
//! SRTP, a packet from the host the SDP named. After that, packets from
//! anywhere else are dropped. SRTP packets that fail authentication or are
//! replays are dropped and counted, and change nothing.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use crate::codec::{
    AudioDecoder, AudioEncoder, CodecType, create_decoder, create_encoder_with_dtx,
};
use crate::error::{Error, Result};
use crate::jitter::{JitterBuffer, JitterConfig, JitterMode, JitterStats};
use crate::rtp::{RtpHeader, build_rtcp_sr};
use crate::srtp::SrtpContext;

/// The SRTP contexts for one call: one to decrypt what arrives (keyed from the
/// peer's `a=crypto`), one to encrypt what is sent (keyed from ours).
pub struct SrtpPair {
    /// Unprotects incoming packets.
    pub inbound: SrtpContext,
    /// Protects outgoing packets.
    pub outbound: SrtpContext,
}

impl std::fmt::Debug for SrtpPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SrtpPair").finish_non_exhaustive()
    }
}

/// How a stream is set up, from the negotiated SDP.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// The audio codec.
    pub codec: CodecType,
    /// The payload type the audio is carried on, in both directions. Defaults
    /// to the codec's conventional number; set it for a dynamic payload type.
    pub payload_type: u8,
    /// The telephone-event payload type (RFC 4733), if negotiated.
    pub dtmf_payload_type: Option<u8>,
    /// The telephone-event clock rate. 8000 almost everywhere.
    pub dtmf_clock_rate: u32,
    /// Where the SDP said to send media.
    pub remote: SocketAddr,
    /// Jitter buffer behaviour. Defaults to adaptive at 40 ms, between 20 and
    /// 120: the far end of a server's call is usually a PBX one hop away, and
    /// every millisecond here is added to the response time.
    pub jitter: JitterMode,
    /// The most packets the jitter buffer holds.
    pub max_packets: usize,
    /// How long without any RTP before [`StreamEvent::Timeout`].
    pub rtp_timeout: Duration,
    /// How many 20 ms packets one DTMF digit lasts.
    pub dtmf_packets: u16,
    /// Discontinuous transmission, for codecs that have it (G.729 Annex B):
    /// during silence send a comfort-noise update only when the noise
    /// changes, and nothing otherwise. Off by default; only turn it on for
    /// a peer that negotiated it (`annexb=yes` for G.729). Receiving a
    /// DTX stream needs nothing set.
    pub dtx: bool,
}

impl StreamConfig {
    /// Defaults for `codec` sending to `remote`: the codec's own payload type,
    /// telephone-event on 101 at 8000 Hz, a 40/20/120 ms adaptive jitter
    /// buffer of at most 50 packets, a 5 s RTP timeout and 100 ms digits.
    #[must_use]
    pub fn new(codec: CodecType, remote: SocketAddr) -> Self {
        Self {
            codec,
            payload_type: codec.payload_type(),
            dtmf_payload_type: Some(101),
            dtmf_clock_rate: 8000,
            remote,
            jitter: JitterMode::Adaptive {
                target_ms: 40,
                min_ms: 20,
                max_ms: 120,
            },
            max_packets: 50,
            rtp_timeout: Duration::from_secs(5),
            dtmf_packets: 5,
            dtx: false,
        }
    }
}

/// What a 20 ms frame of received audio is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// Decoded from a packet that arrived.
    Received,
    /// Rebuilt for a lost packet: by the codec (Opus FEC or extrapolation) or
    /// as silence.
    Concealed,
    /// Nothing to play: the sender paused (silence suppression) or the
    /// network stalled. The codec's comfort noise when the sender paused
    /// with one (G.729 Annex B), zeros otherwise, so the frame clock keeps
    /// running.
    Silence,
}

/// 20 ms of received audio at the codec's PCM rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    /// Mono samples, [`CodecType::pcm_samples_per_packet`] of them.
    pub pcm: Vec<i16>,
    /// Where they came from.
    pub kind: FrameKind,
}

/// A DTMF digit received as an RFC 4733 telephone-event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfEvent {
    /// `0`-`9`, `*`, `#` or `A`-`D`.
    pub digit: char,
    /// The RFC 4733 event code (0-15).
    pub event: u8,
}

/// What [`MediaStream::recv_frame`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// The next 20 ms of audio.
    Frame(AudioFrame),
    /// A digit, reported once per press, as its first packet arrives.
    Dtmf(DtmfEvent),
    /// No RTP has arrived for this long. Repeats every
    /// [`StreamConfig::rtp_timeout`] while the silence lasts.
    Timeout {
        /// Time since the last packet, or since the stream started.
        silent_for: Duration,
    },
}

/// Why an incoming datagram was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// Not a well-formed RTP packet.
    Malformed,
    /// SRTP authentication failed: wrong key, tampered, or forged.
    Unauthenticated,
    /// SRTP replay: already received, or older than the replay window.
    Replayed,
    /// From an address this stream does not trust (see the module docs).
    UnexpectedSource,
    /// A payload type that is neither the audio nor telephone-event (comfort
    /// noise, say), or RTCP multiplexed on the RTP port.
    OtherPayload,
}

/// Counters for one stream.
#[derive(Debug, Clone, Default)]
pub struct StreamStats {
    /// RTP packets accepted.
    pub packets_received: u64,
    /// RTP packets sent, DTMF included.
    pub packets_sent: u64,
    /// Bytes of accepted datagrams.
    pub bytes_received: u64,
    /// Bytes sent.
    pub bytes_sent: u64,
    /// Datagrams dropped as malformed.
    pub dropped_malformed: u64,
    /// Datagrams that failed SRTP authentication.
    pub dropped_unauthenticated: u64,
    /// Datagrams dropped as SRTP replays.
    pub dropped_replayed: u64,
    /// Datagrams from an untrusted source.
    pub dropped_source: u64,
    /// Datagrams of another payload type.
    pub dropped_payload: u64,
    /// Times the remote SSRC changed.
    pub ssrc_changes: u64,
    /// The address media is coming from, once learned.
    pub latched: Option<SocketAddr>,
    /// The jitter buffer's own counters.
    pub jitter: JitterStats,
}

/// A digit being sent: its event code, the event's RTP timestamp, and how
/// many packets have gone out.
#[derive(Debug, Clone, Copy)]
struct DtmfSend {
    event: u8,
    timestamp: u32,
    sent: u16,
}

/// Receive capacity and maximum retained payload buffer size.
const SOCKET_BUFFER_BYTES: usize = 2048;
/// The RFC 4733 end-of-event bit, in the second payload byte.
const END_BIT: u8 = 0x80;
/// The volume DTMF is sent at: -10 dBm0 (RFC 4733 §2.3.4).
const DTMF_VOLUME: u8 = 0x0A;

/// The RFC 4733 event code for a DTMF digit.
fn dtmf_event_code(digit: char) -> Option<u8> {
    match digit.to_ascii_uppercase() {
        d @ '0'..='9' => Some(d as u8 - b'0'),
        '*' => Some(10),
        '#' => Some(11),
        d @ 'A'..='D' => Some(d as u8 - b'A' + 12),
        _ => None,
    }
}

/// The digit for an RFC 4733 event code, for DTMF events (0-15).
fn dtmf_digit(event: u8) -> Option<char> {
    match event {
        0..=9 => Some(char::from(b'0' + event)),
        10 => Some('*'),
        11 => Some('#'),
        12..=15 => Some(char::from(b'A' + event - 12)),
        _ => None,
    }
}

/// Reusable storage for one audio frame, including split talkspurts and
/// repeated end-of-digit packets. Keep one batch per sending stream.
#[derive(Default)]
pub struct DatagramBatch {
    slots: Vec<Vec<u8>>,
    used: usize,
}

impl DatagramBatch {
    fn next(&mut self) -> &mut Vec<u8> {
        if self.used == self.slots.len() {
            self.slots.push(Vec::new());
        }
        self.used += 1;
        &mut self.slots[self.used - 1]
    }
}

enum Datagram<'a> {
    Shared(&'a [u8]),
    Exclusive(&'a mut [u8]),
}

impl Datagram<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Shared(bytes) => bytes,
            Self::Exclusive(bytes) => bytes,
        }
    }
}

/// The packet handling of one stream, without I/O or a clock of its own.
pub struct StreamCore {
    config: StreamConfig,
    srtp: Option<SrtpPair>,
    encoder: Box<dyn AudioEncoder>,
    encoded: Vec<crate::codec::EncodedPacket>,
    decoder: Box<dyn AudioDecoder>,
    jitter: JitterBuffer,
    stats: StreamStats,
    remote_ssrc: Option<u32>,
    last_dtmf_timestamp: Option<u32>,
    started: Option<Instant>,
    last_packet: Option<Instant>,
    last_timeout: Option<Instant>,
    playing: bool,
    // A second slot keeps the pool warm across a single missing packet.
    spare_payloads: [Vec<u8>; 2],
    ssrc: u32,
    seq: u16,
    timestamp: u32,
    marker: bool,
    /// The RTP timestamp just past the last audio packet sent. A packet
    /// that does not start here follows a DTX gap and starts a talkspurt.
    audio_end: Option<u32>,
    dtmf: VecDeque<u8>,
    dtmf_sending: Option<DtmfSend>,
}

impl std::fmt::Debug for StreamCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamCore")
            .field("codec", &self.config.codec)
            .field("remote", &self.config.remote)
            .field("latched", &self.stats.latched)
            .field("srtp", &self.srtp.is_some())
            .finish_non_exhaustive()
    }
}

impl StreamCore {
    /// Set up a stream. SRTP is used in both directions when `srtp` is given.
    ///
    /// Refuses a telephone-event payload type equal to the audio one, which
    /// would turn every audio packet into a digit.
    pub fn new(config: StreamConfig, srtp: Option<SrtpPair>) -> Result<Self> {
        if config.dtmf_payload_type == Some(config.payload_type) {
            return Err(Error::invalid_parameter(
                "telephone-event and audio share a payload type",
            ));
        }
        let jitter = JitterBuffer::new(JitterConfig {
            mode: config.jitter,
            clock_rate: config.codec.clock_rate(),
            max_packets: config.max_packets,
        });
        Ok(Self {
            encoded: Vec::new(),
            encoder: create_encoder_with_dtx(config.codec, config.dtx)?,
            decoder: create_decoder(config.codec)?,
            jitter,
            srtp,
            stats: StreamStats::default(),
            remote_ssrc: None,
            last_dtmf_timestamp: None,
            started: None,
            last_packet: None,
            last_timeout: None,
            playing: false,
            spare_payloads: Default::default(),
            ssrc: rand::random(),
            seq: rand::random(),
            timestamp: rand::random(),
            marker: true,
            audio_end: None,
            dtmf: VecDeque::new(),
            dtmf_sending: None,
            config,
        })
    }

    /// Where outgoing packets go: the learned source once there is one,
    /// otherwise the SDP address.
    #[must_use]
    pub fn destination(&self) -> SocketAddr {
        self.stats.latched.unwrap_or(self.config.remote)
    }

    /// Counters so far.
    #[must_use]
    pub fn stats(&self) -> StreamStats {
        let mut stats = self.stats.clone();
        stats.jitter = self.jitter.stats();
        stats
    }

    /// The SSRC this stream sends with.
    #[must_use]
    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// Take one incoming datagram from `from`, arrived at `now`.
    ///
    /// Audio goes to the jitter buffer, to come out of [`Self::playout`].
    /// A telephone-event packet that starts a new digit returns it. Anything
    /// else is dropped, counted, and changes no state.
    pub fn ingest(
        &mut self,
        datagram: &[u8],
        from: SocketAddr,
        now: Instant,
    ) -> std::result::Result<Option<DtmfEvent>, Dropped> {
        self.receive(Datagram::Shared(datagram), from, now)
    }

    /// Like [`Self::ingest`], with exclusive access to the socket buffer.
    /// An SRTP stream decrypts authenticated packets in that buffer, even
    /// if a later payload check rejects the packet. Treat the buffer as
    /// plaintext after this call. The jitter buffer owns its queued payload.
    pub fn ingest_in_place(
        &mut self,
        datagram: &mut [u8],
        from: SocketAddr,
        now: Instant,
    ) -> std::result::Result<Option<DtmfEvent>, Dropped> {
        self.receive(Datagram::Exclusive(datagram), from, now)
    }

    fn receive(
        &mut self,
        datagram: Datagram<'_>,
        from: SocketAddr,
        now: Instant,
    ) -> std::result::Result<Option<DtmfEvent>, Dropped> {
        self.started.get_or_insert(now);
        let result = self.admit(datagram, from, now);
        match result {
            Err(Dropped::Malformed) => self.stats.dropped_malformed += 1,
            Err(Dropped::Unauthenticated) => self.stats.dropped_unauthenticated += 1,
            Err(Dropped::Replayed) => self.stats.dropped_replayed += 1,
            Err(Dropped::UnexpectedSource) => self.stats.dropped_source += 1,
            Err(Dropped::OtherPayload) => self.stats.dropped_payload += 1,
            Ok(_) => {}
        }
        result
    }

    fn admit(
        &mut self,
        wire: Datagram<'_>,
        from: SocketAddr,
        now: Instant,
    ) -> std::result::Result<Option<DtmfEvent>, Dropped> {
        let datagram = wire.bytes();
        let received = datagram.len();
        if received < 12 || datagram[0] >> 6 != 2 {
            return Err(Dropped::Malformed);
        }
        // RTCP multiplexed on the RTP port (RFC 5761): packet types 200-204
        // land on 72-76 in the RTP payload type field.
        if (72..=76).contains(&(datagram[1] & 0x7F)) {
            return Err(Dropped::OtherPayload);
        }
        match self.stats.latched {
            Some(latched) if latched != from => return Err(Dropped::UnexpectedSource),
            None if self.srtp.is_none() && from.ip() != self.config.remote.ip() => {
                return Err(Dropped::UnexpectedSource);
            }
            _ => {}
        }

        let clear;
        let map_error = |e| match e {
            Error::SrtpReplay => Dropped::Replayed,
            _ => Dropped::Unauthenticated,
        };
        let packet = match (self.srtp.as_mut(), wire) {
            (Some(srtp), Datagram::Exclusive(bytes)) => srtp
                .inbound
                .unprotect_rtp_in_place(bytes)
                .map_err(map_error)?,
            (Some(srtp), Datagram::Shared(bytes)) => {
                clear = srtp.inbound.unprotect_rtp(bytes).map_err(map_error)?;
                clear.as_slice()
            }
            (None, Datagram::Shared(bytes)) => bytes,
            (None, Datagram::Exclusive(bytes)) => &*bytes,
        };

        let header = crate::rtp::RtpView::parse(packet).ok_or(Dropped::Malformed)?;
        let payload = header.payload;

        let is_audio = header.payload_type == self.config.payload_type;
        let is_dtmf = Some(header.payload_type) == self.config.dtmf_payload_type;
        if !is_audio && !is_dtmf {
            return Err(Dropped::OtherPayload);
        }
        if is_dtmf && payload.len() < 4 {
            return Err(Dropped::Malformed);
        }

        // Trusted from here on.
        if self.stats.latched.is_none() {
            log::debug!("Media stream: latched to {from}");
            self.stats.latched = Some(from);
        }
        if self.remote_ssrc.is_some_and(|ssrc| ssrc != header.ssrc) {
            log::debug!("Media stream: remote SSRC changed to {}", header.ssrc);
            self.jitter.reset();
            self.decoder = create_decoder(self.config.codec).map_err(|_| Dropped::Malformed)?;
            self.last_dtmf_timestamp = None;
            self.playing = false;
            self.stats.ssrc_changes += 1;
        }
        self.remote_ssrc = Some(header.ssrc);
        self.last_packet = Some(now);
        self.stats.packets_received += 1;
        self.stats.bytes_received += received as u64;

        if is_dtmf {
            // One press is one event timestamp; its updates and the three
            // end packets repeat it (RFC 4733 §2.5.1). Event timestamps only
            // move forward, so a late packet of an earlier event (not newer
            // than the last one, allowing for wrap) is not a new press.
            if let Some(last) = self.last_dtmf_timestamp
                && header.timestamp.wrapping_sub(last) as i32 <= 0
            {
                return Ok(None);
            }
            let Some(digit) = dtmf_digit(payload[0]) else {
                return Ok(None);
            };
            self.last_dtmf_timestamp = Some(header.timestamp);
            return Ok(Some(DtmfEvent {
                digit,
                event: payload[0],
            }));
        }

        let mut owned = std::mem::take(&mut self.spare_payloads[0]);
        self.spare_payloads.swap(0, 1);
        // Leave room for variable-rate frames without retaining oversized packets.
        if payload.len() > owned.capacity() && payload.len() <= SOCKET_BUFFER_BYTES {
            owned.reserve_exact(payload.len().next_power_of_two());
        }
        owned.extend_from_slice(payload);
        self.jitter
            .push_at(header.sequence, header.timestamp, owned, now);
        Ok(None)
    }

    /// The events due at a 20 ms playout tick at `now`: a [`StreamEvent::Timeout`]
    /// when RTP has been missing long enough, and once audio has started, the
    /// next frame.
    pub fn playout(&mut self, now: Instant) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let mut pcm = Vec::new();
        let (timeout, frame) = self.playout_into(now, &mut pcm);
        if let Some(silent_for) = timeout {
            events.push(StreamEvent::Timeout { silent_for });
        }
        if let Some(kind) = frame {
            events.push(StreamEvent::Frame(AudioFrame { pcm, kind }));
        }
        events
    }

    /// Advance one tick using the caller's reusable PCM storage.
    /// Returns the optional timeout duration and optional frame kind, in event order.
    /// The buffer is cleared even before playout starts. A frame always has one
    /// packet of samples, including after a loss or a change of packet duration.
    pub fn playout_into(
        &mut self,
        now: Instant,
        pcm: &mut Vec<i16>,
    ) -> (Option<Duration>, Option<FrameKind>) {
        pcm.clear();
        let start = *self.started.get_or_insert(now);
        let since = self.last_packet.unwrap_or(start);
        let reported = self.last_timeout.map_or(since, |t| t.max(since));
        let timeout = if now.saturating_duration_since(reported) >= self.config.rtp_timeout {
            self.last_timeout = Some(now);
            Some(now.saturating_duration_since(since))
        } else {
            None
        };
        let samples = self.config.codec.pcm_samples_per_packet();
        let kind = if let Some(mut packet) = self.jitter.pop_at(now) {
            self.playing = true;
            pcm.reserve(samples);
            if packet.payload.is_empty() {
                let next = self.jitter.peek_next().map(|p| p.payload.as_slice());
                self.decoder.conceal_loss(samples, next, pcm);
                FrameKind::Concealed
            } else {
                self.decoder.decode(&packet.payload, pcm);
                // Keep only a normal socket-sized buffer, never a jumbo datagram.
                if packet.payload.capacity() <= SOCKET_BUFFER_BYTES {
                    packet.payload.clear();
                    if self.spare_payloads[0].capacity() == 0 {
                        self.spare_payloads[0] = packet.payload;
                    } else if self.spare_payloads[1].capacity() == 0 {
                        self.spare_payloads[1] = packet.payload;
                    }
                }
                FrameKind::Received
            }
        } else if self.playing {
            pcm.reserve(samples);
            self.decoder.comfort_noise(samples, pcm);
            FrameKind::Silence
        } else {
            return (timeout, None);
        };
        pcm.resize(samples, 0);
        (timeout, Some(kind))
    }

    /// Queue a DTMF digit to be sent as RFC 4733 events in place of the next
    /// audio frames.
    pub fn queue_dtmf(&mut self, digit: char) -> Result<()> {
        let event = dtmf_event_code(digit)
            .ok_or_else(|| Error::invalid_parameter(format!("not a DTMF digit: {digit:?}")))?;
        if self.config.dtmf_payload_type.is_none() {
            return Err(Error::invalid_parameter(
                "no telephone-event payload type was negotiated",
            ));
        }
        self.dtmf.push_back(event);
        Ok(())
    }

    /// Set Opus encoding complexity for the next frame. Lower levels
    /// may trade quality for CPU time. The negotiated clock and bitrate,
    /// FEC configuration and encoder history are preserved. This returns
    /// an error for levels above 10 or a stream using a different codec.
    #[cfg(any(feature = "opus-libopus", feature = "opus"))]
    pub fn set_opus_complexity(&mut self, level: u8) -> Result<()> {
        self.encoder.set_opus_complexity(level)
    }

    /// Set the expected outbound loss (0–100 percent) from peer feedback.
    pub fn set_opus_packet_loss(&mut self, percent: u8) -> Result<()> {
        self.encoder.set_opus_packet_loss(percent)
    }

    /// Build the datagrams for the next 20 ms: the audio `pcm` encoded, or,
    /// while a digit is being sent, its telephone-event packet instead (the
    /// last one three times, RFC 4733 §2.5.1.4). `pcm` must be exactly one
    /// packet's worth at the codec's rate. With [`StreamConfig::dtx`] a
    /// silent frame may produce no datagram, and a talkspurt boundary two.
    pub fn packetize(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>> {
        let mut batch = DatagramBatch::default();
        self.packetize_into(pcm, &mut batch)?;
        Ok(batch.slots)
    }

    /// As [`Self::packetize`], reusing the output buffers from the previous
    /// frame. Send only the returned slice. It can be empty during silence.
    ///
    /// ```
    /// use rtp_engine::{codec::CodecType, stream::{DatagramBatch, StreamConfig, StreamCore}};
    /// let cfg = StreamConfig::new(CodecType::Pcmu, "127.0.0.1:9000".parse()?);
    /// let mut tx = StreamCore::new(cfg, None)?;
    /// let mut batch = DatagramBatch::default();
    /// for samples in [[0; 160], [42; 160]] {
    ///     for datagram in tx.packetize_into(&samples, &mut batch)? {
    ///         assert_eq!(datagram.len(), 172);
    ///     }
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn packetize_into<'a>(
        &mut self,
        pcm: &[i16],
        batch: &'a mut DatagramBatch,
    ) -> Result<&'a mut [Vec<u8>]> {
        let samples = self.config.codec.pcm_samples_per_packet();
        if pcm.len() != samples {
            return Err(Error::invalid_parameter(format!(
                "a frame is {samples} samples for {}, got {}",
                self.config.codec,
                pcm.len()
            )));
        }
        let ticks = self.config.codec.rtp_ticks_per_packet();
        batch.used = 0;

        if self.dtmf_sending.is_none()
            && let Some(event) = self.dtmf.pop_front()
        {
            self.dtmf_sending = Some(DtmfSend {
                event,
                timestamp: self.dtmf_timestamp(),
                sent: 0,
            });
        }

        let mut finish = |header: RtpHeader, payload: &[u8]| -> Result<()> {
            let wire = batch.next();
            let extra = if self.srtp.is_some() {
                crate::srtp::AUTH_TAG_LEN
            } else {
                0
            };
            header.replace_packet(payload, extra, wire);
            if let Some(srtp) = self.srtp.as_mut() {
                srtp.outbound.protect_rtp_in_place(wire)?;
            }
            self.stats.packets_sent += 1;
            self.stats.bytes_sent += wire.len() as u64;
            Ok(())
        };

        if let (Some(mut send), Some(pt)) = (self.dtmf_sending, self.config.dtmf_payload_type) {
            send.sent += 1;
            let per_packet = self.config.dtmf_clock_rate * CodecType::PACKET_DURATION_MS / 1000;
            let duration = (u32::from(send.sent) * per_packet).min(u32::from(u16::MAX)) as u16;
            let end = send.sent >= self.config.dtmf_packets.max(1);
            let flags = if end {
                END_BIT | DTMF_VOLUME
            } else {
                DTMF_VOLUME
            };
            let [hi, lo] = duration.to_be_bytes();
            let payload = [send.event, flags, hi, lo];
            for _ in 0..if end { 3 } else { 1 } {
                let mut header = RtpHeader::new(pt, self.seq, send.timestamp, self.ssrc);
                if send.sent == 1 {
                    header = header.with_marker();
                }
                self.seq = self.seq.wrapping_add(1);
                finish(header, &payload)?;
            }
            self.dtmf_sending = (!end).then_some(send);
            // Audio after the digit starts a new talkspurt.
            self.marker = true;
        } else {
            // Usually one packet. With DTX: none in silence, or the audio
            // split where the codec's packet format needs it.
            let packets = self.encoder.encode_packets_into(pcm, &mut self.encoded);
            for packet in packets {
                let ts = self.timestamp.wrapping_add(packet.offset);
                let mut header = RtpHeader::new(self.config.payload_type, self.seq, ts, self.ssrc);
                let after_gap = self.audio_end.is_some_and(|end| end != ts);
                if self.marker || after_gap {
                    header = header.with_marker();
                    self.marker = false;
                }
                self.seq = self.seq.wrapping_add(1);
                finish(header, &packet.payload)?;
                self.audio_end = Some(ts.wrapping_add(packet.duration));
            }
        }
        self.timestamp = self.timestamp.wrapping_add(ticks);
        Ok(&mut batch.slots[..batch.used])
    }

    /// The current audio timestamp on the telephone-event clock.
    fn dtmf_timestamp(&self) -> u32 {
        let audio = self.config.codec.clock_rate();
        let event = self.config.dtmf_clock_rate;
        if audio == event || audio == 0 {
            self.timestamp
        } else {
            (u64::from(self.timestamp) * u64::from(event) / u64::from(audio)) as u32
        }
    }

    /// An RTCP sender report for the stream so far, SRTCP-protected when
    /// keyed.
    pub fn sender_report(&mut self) -> Result<Vec<u8>> {
        let report = build_rtcp_sr(
            self.ssrc,
            self.stats.packets_sent as u32,
            self.stats.bytes_sent as u32,
            self.timestamp,
        );
        match self.srtp.as_mut() {
            Some(srtp) => srtp.outbound.protect_rtcp(&report),
            None => Ok(report),
        }
    }
}

/// The most RTCP datagrams one [`MediaStream::rtcp_tick`] discards.
const RTCP_DRAIN_LIMIT: usize = 64;

/// Whether a receive error is the ICMP echo of an earlier send to a closed
/// port, which some platforms report on the next receive. Not fatal: the peer
/// may simply not be listening yet.
fn is_transient(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionRefused
    )
}

/// A headless media stream over a UDP socket the caller provides.
///
/// Runs entirely on the task that drives it: [`Self::recv_frame`] and
/// [`Self::send_frame`] are meant to be called from one `select!` loop.
pub struct MediaStream {
    socket: UdpSocket,
    rtcp: Option<UdpSocket>,
    core: StreamCore,
    outgoing: DatagramBatch,
    ticker: tokio::time::Interval,
    pending: Option<StreamEvent>,
    buf: Vec<u8>,
}

impl std::fmt::Debug for MediaStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaStream")
            .field("local", &self.socket.local_addr().ok())
            .field("core", &self.core)
            .finish_non_exhaustive()
    }
}

impl MediaStream {
    /// A stream on `socket` (already bound to the local RTP port), configured
    /// from the negotiated SDP. SRTP is used when `srtp` is given.
    pub fn new(socket: UdpSocket, config: StreamConfig, srtp: Option<SrtpPair>) -> Result<Self> {
        let mut ticker = tokio::time::interval(Duration::from_millis(u64::from(
            CodecType::PACKET_DURATION_MS,
        )));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Ok(Self {
            socket,
            rtcp: None,
            outgoing: DatagramBatch::default(),
            core: StreamCore::new(config, srtp)?,
            ticker,
            pending: None,
            buf: vec![0; SOCKET_BUFFER_BYTES],
        })
    }

    /// Send RTCP from `rtcp` (bound to the RTP port + 1) on [`Self::rtcp_tick`].
    #[must_use]
    pub fn with_rtcp(mut self, rtcp: UdpSocket) -> Self {
        self.rtcp = Some(rtcp);
        self
    }

    /// The local RTP address.
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    /// Wait for the next event: a frame every 20 ms once audio has started, a
    /// digit as soon as it arrives, or a timeout report.
    ///
    /// Cancel-safe: dropping the future loses nothing already received.
    pub async fn recv_frame(&mut self) -> Result<StreamEvent> {
        loop {
            if let Some(event) = self.pending.take() {
                return Ok(event);
            }
            tokio::select! {
                received = self.socket.recv_from(&mut self.buf) => match received {
                    Ok((len, from)) => {
                        let now = tokio::time::Instant::now().into_std();
                        if let Ok(Some(digit)) = self.core.ingest_in_place(&mut self.buf[..len], from, now) {
                            return Ok(StreamEvent::Dtmf(digit));
                        }
                    }
                    Err(e) if is_transient(&e) => {}
                    Err(e) => return Err(e.into()),
                },
                _ = self.ticker.tick() => {
                    let now = tokio::time::Instant::now().into_std();
                    let mut pcm = Vec::new();
                    let (timeout, frame) = self.core.playout_into(now, &mut pcm);
                    // A tick produces at most one frame. Report a simultaneous
                    // timeout first and keep the frame for the next call.
                    self.pending = frame.map(|kind| StreamEvent::Frame(AudioFrame { pcm, kind }));
                    if let Some(silent_for) = timeout {
                        return Ok(StreamEvent::Timeout { silent_for });
                    }
                }
            }
        }
    }

    /// Encode and send 20 ms of PCM at the codec's rate, or the next packet of
    /// a queued digit in its place.
    pub async fn send_frame(&mut self, pcm: &[i16]) -> Result<()> {
        let destination = self.core.destination();
        for datagram in self.core.packetize_into(pcm, &mut self.outgoing)? {
            self.socket.send_to(datagram, destination).await?;
        }
        Ok(())
    }

    /// Queue a DTMF digit (`0`-`9`, `*`, `#`, `A`-`D`). It goes out as RFC 4733
    /// events over the next few [`Self::send_frame`] calls, replacing their
    /// audio.
    pub fn send_dtmf(&mut self, digit: char) -> Result<()> {
        self.core.queue_dtmf(digit)
    }

    /// Send an RTCP sender report, if an RTCP socket was given, to the RTP
    /// destination's port + 1; and discard whatever RTCP has arrived.
    pub async fn rtcp_tick(&mut self) -> Result<()> {
        let Some(rtcp) = self.rtcp.as_ref() else {
            return Ok(());
        };
        // Bounded: try_recv is outside tokio's cooperative budget, and a flood
        // on the RTCP port must not pin the runtime.
        let mut scratch = [0u8; 1500];
        for _ in 0..RTCP_DRAIN_LIMIT {
            if rtcp.try_recv_from(&mut scratch).is_err() {
                break;
            }
        }
        let rtp = self.core.destination();
        let destination = SocketAddr::new(rtp.ip(), rtp.port().wrapping_add(1));
        let report = self.core.sender_report()?;
        match rtcp.send_to(&report, destination).await {
            Err(e) if !is_transient(&e) => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Counters so far.
    #[must_use]
    pub fn stats(&self) -> StreamStats {
        self.core.stats()
    }

    /// The packet handling underneath, for callers that need it directly.
    pub fn core_mut(&mut self) -> &mut StreamCore {
        &mut self.core
    }
}
